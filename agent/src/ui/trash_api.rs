//! 取り込んだ盤の削除待ちのローカル API（一覧・戻す・サーバで破棄された盤を Mac からも消す）と、
//! 保持期間を過ぎた削除待ちの掃除。どれも `guard` の内側（セッション Cookie と、POST は CSRF の検査を通ったもの）にある

use std::sync::Arc;
use std::time::Duration;

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Serialize;
use spindle_cd::time::now_epoch;
use spindle_cd::verdict::VerdictSummary;

use super::{error, UiState};
use crate::rips::events::{EventBus, LocalEvent};
use crate::rips::settings::RipSettingsStore;
use crate::rips::store::DiscId;
use crate::rips::trash::{purge_at, TrashError, TrashKey, TrashListed, TrashReason, TrashStore};
use crate::send::cleanup::ManualTrash;

/// 保持期間を過ぎた削除待ちを掃除する間隔
pub const TRASH_PURGE_INTERVAL: Duration = Duration::from_secs(3600);

fn default_retention_days() -> u32 {
    agent_proto::RipSettings::default().trash_retention_days
}

/// 保持期間（設定の `trash_retention_days`。読めなければ既定）を過ぎた削除待ちを物理削除する。
/// 消したものがあれば `TrashChanged` を流す。戻り値は消した数（失敗は警告して 0）
pub fn purge_trash(
    trash: &TrashStore,
    settings: &RipSettingsStore,
    events: &EventBus,
    now: i64,
) -> usize {
    let days = settings
        .load()
        .map(|s| s.settings.trash_retention_days)
        .unwrap_or_else(|e| {
            eprintln!("警告: 吸い出しの設定を読めません（{e}）");
            default_retention_days()
        });
    match trash.purge_expired(now, days) {
        Ok(gone) => {
            if !gone.is_empty() {
                events.send(LocalEvent::TrashChanged);
            }
            gone.len()
        }
        Err(e) => {
            eprintln!("警告: 削除待ちを掃除できません（{e}）");
            0
        }
    }
}

fn internal(msg: String) -> Response {
    error(StatusCode::INTERNAL_SERVER_ERROR, "internal", Some(msg))
}

async fn blocking(f: impl FnOnce() -> Response + Send + 'static) -> Response {
    match tokio::task::spawn_blocking(f).await {
        Ok(r) => r,
        Err(e) => internal(e.to_string()),
    }
}

fn retention_days(s: &UiState) -> u32 {
    s.settings
        .load()
        .map(|v| v.settings.trash_retention_days)
        .unwrap_or_else(|_| default_retention_days())
}

#[derive(Serialize)]
struct ItemView {
    key: String,
    id: DiscId,
    rip_id: String,
    reason: TrashReason,
    trashed_at: i64,
    purge_at: i64,
    album: String,
    album_artist: String,
    track_count: usize,
    bytes: u64,
    verdict: Option<VerdictSummary>,
}

#[derive(Serialize)]
struct BrokenView {
    dir: String,
    reason: String,
    /// 名前の時刻から（名前が削除待ちのものでなければ null）
    purge_at: Option<i64>,
}

/// `GET /api/local/trash` → 200 `{ retention_days, items, broken }`
pub async fn list(State(s): State<Arc<UiState>>) -> Response {
    blocking(move || {
        let days = retention_days(&s);
        let listed = match s.trash.list() {
            Ok(l) => l,
            Err(e) => return internal(e.to_string()),
        };
        let mut items = Vec::new();
        let mut broken = Vec::new();
        for l in listed {
            match l {
                TrashListed::Ok { key, note } => items.push(ItemView {
                    key: key.to_string(),
                    id: note.id,
                    rip_id: note.rip_id,
                    reason: note.reason,
                    trashed_at: note.trashed_at,
                    purge_at: purge_at(note.trashed_at, days),
                    album: note.album,
                    album_artist: note.album_artist,
                    track_count: note.track_count,
                    bytes: note.bytes,
                    verdict: note.verdict,
                }),
                TrashListed::Broken { key, dir, reason } => broken.push(BrokenView {
                    dir,
                    reason,
                    purge_at: key.map(|k| purge_at(k.epoch(), days)),
                }),
            }
        }
        Json(serde_json::json!({
            "retention_days": days,
            "items": items,
            "broken": broken,
        }))
        .into_response()
    })
    .await
}

fn not_found() -> Response {
    error(StatusCode::NOT_FOUND, "not_found", None)
}

/// `POST /api/local/trash/{key}/restore` → 200 `{ id }` / 404 not_found / 409 restore_conflict
pub async fn restore(State(s): State<Arc<UiState>>, Path(raw): Path<String>) -> Response {
    blocking(move || {
        let Some(key) = TrashKey::parse(&raw) else {
            return not_found();
        };
        match s.trash.restore(&s.store, &key) {
            Ok(id) => {
                // 戻した盤には、前回の「Library で確かめられない」の理由を残さない
                // （戻した盤は自動では確かめ直さないので、古い理由が居座る）
                if let Err(e) = s.store.update(&id, |r| {
                    if let Some(st) = r.send.as_mut() {
                        st.library_check = None;
                    }
                    Ok(())
                }) {
                    eprintln!("警告: 盤 {id} の古い確かめの結果を消せません（{e}）");
                }
                s.events.send(LocalEvent::TrashChanged);
                Json(serde_json::json!({ "id": id })).into_response()
            }
            Err(TrashError::NotFound) => not_found(),
            Err(TrashError::Conflict) => error(
                StatusCode::CONFLICT,
                "restore_conflict",
                Some("同じ盤がステージングにあるため戻せません".to_owned()),
            ),
            Err(e) => internal(e.to_string()),
        }
    })
    .await
}

/// `POST /api/local/discs/{id}/trash` → 200 `{ key, purge_at }` / 404 / 409 not_discarded・busy
pub async fn trash_disc(State(s): State<Arc<UiState>>, Path(raw): Path<String>) -> Response {
    blocking(move || {
        let Some(id) = DiscId::parse(&raw) else {
            return not_found();
        };
        let now = now_epoch();
        let locks = s.send.locks();
        match s
            .cleanup
            .trash_discarded(&locks, &|d| s.send.holds(d), &id, now)
        {
            Ok(key) => Json(serde_json::json!({
                "key": key.to_string(),
                "purge_at": purge_at(now, retention_days(&s)),
            }))
            .into_response(),
            Err(ManualTrash::NotFound) => not_found(),
            Err(ManualTrash::NotDiscarded) => error(
                StatusCode::CONFLICT,
                "not_discarded",
                Some("サーバで破棄された盤だけ Mac から消せます".to_owned()),
            ),
            Err(ManualTrash::Busy) => error(
                StatusCode::CONFLICT,
                "busy",
                Some("送信中・取り込み中の盤は消せません".to_owned()),
            ),
            Err(ManualTrash::Io(e)) => internal(e.to_string()),
        }
    })
    .await
}
