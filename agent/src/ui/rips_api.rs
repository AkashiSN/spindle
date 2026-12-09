//! ローカル画面の CD 取り込みの API（盤の一覧・詳細・下書き・照会・ジャケット・取り込み直し・再照合・
//! 取り消し・排出）。
//! どれも `guard` の内側（セッション Cookie と、変更は CSRF の検査を通ったもの）にある。
//! 照会とジャケットの写像はサーバの `/api/cd/lookup`・`/api/cd/cover/{release_id}` と同じ

use std::sync::Arc;

use axum::extract::rejection::JsonRejection;
use axum::extract::{Path, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::{Deserialize, Serialize};
use spindle_cd::device::DiscIds;
use spindle_cd::lookupapi::{
    disc_query, lookup_inputs, lookup_response, toc_tracks, LookupBody, TocTrackInfo,
};
use spindle_cd::metadata::DiscMetadata;
use spindle_cd::musicbrainz::is_mbid;
use spindle_cd::rip::RipProgress;
use spindle_cd::riplog::{LookupFailure, OffsetSource, RipReport};
use spindle_cd::sendproto::ServerRipState;
use spindle_cd::sidecar::{RipSidecar, SIDECAR_NAME};
use spindle_cd::time::now_epoch;
use spindle_cd::toc::Toc;
use spindle_cd::verdict::VerdictSummary;
use spindle_cd::LookupError;

use super::{error, UiState};
use crate::rips::events::{summary_of, DiscSummary, EventBus, LocalEvent};
use crate::rips::manager::{ManagerError, RipManager};
use crate::rips::store::{DiscId, DiscRecord, DraftFile, Listed, RipState, StagingStore, TypedIds};
use crate::send::state::current_send;

/// 取り込みの機能が無い（Mac 以外・ドライブを扱えない）ときの 503
fn cd_unavailable(s: &UiState) -> Response {
    error(
        StatusCode::SERVICE_UNAVAILABLE,
        "cd_unavailable",
        Some(super::cd_unavailable_message(s).unwrap_or_default()),
    )
}

fn not_found() -> Response {
    error(StatusCode::NOT_FOUND, "not_found", None)
}

fn internal(msg: String) -> Response {
    error(StatusCode::INTERNAL_SERVER_ERROR, "internal", Some(msg))
}

fn bad_request(msg: String) -> Response {
    error(StatusCode::BAD_REQUEST, "bad_request", Some(msg))
}

fn manager_error(e: &ManagerError) -> Response {
    let (status, code) = match e {
        ManagerError::Busy => (StatusCode::CONFLICT, "busy"),
        ManagerError::NoDisc => (StatusCode::CONFLICT, "no_disc"),
        ManagerError::DifferentDisc => (StatusCode::CONFLICT, "different_disc"),
        ManagerError::Blocked(_) => (StatusCode::CONFLICT, "blocked"),
        ManagerError::NotRipping => (StatusCode::CONFLICT, "not_ripping"),
        ManagerError::NotDone => (StatusCode::CONFLICT, "not_done"),
        ManagerError::NotFound => (StatusCode::NOT_FOUND, "not_found"),
        ManagerError::Store(_) => (StatusCode::INTERNAL_SERVER_ERROR, "internal"),
        ManagerError::Drive(_) => (StatusCode::INTERNAL_SERVER_ERROR, "drive"),
        ManagerError::Recheck(_) => (StatusCode::INTERNAL_SERVER_ERROR, "recheck_failed"),
        ManagerError::LookupFailed => (StatusCode::BAD_GATEWAY, "lookup_failed"),
        ManagerError::Refused { code, .. } => (StatusCode::CONFLICT, *code),
    };
    error(status, code, Some(e.to_string()))
}

/// 同期のファイル操作を blocking のスレッドで回す（中で作った応答をそのまま返す）
async fn blocking(f: impl FnOnce() -> Response + Send + 'static) -> Response {
    match tokio::task::spawn_blocking(f).await {
        Ok(r) => r,
        Err(e) => internal(e.to_string()),
    }
}

fn rips(s: &UiState) -> Option<Arc<RipManager>> {
    s.rips.as_ref().map(Arc::clone)
}

/// パスの id。読めない・その盤のディレクトリが無ければ None（404）
fn existing_disc(s: &UiState, raw: &str) -> Option<DiscId> {
    let id = DiscId::parse(raw)?;
    s.store.disc_dir(&id).is_dir().then_some(id)
}

// ------------------------------------------------------------ 一覧・詳細

#[derive(Serialize)]
struct BrokenView {
    dir: String,
    reason: String,
}

#[derive(Serialize)]
struct DiscsBody {
    discs: Vec<DiscSummary>,
    broken: Vec<BrokenView>,
}

/// `GET /api/local/discs`: 取り込み中の盤 → 新しい順。読めない盤は `broken` に理由つきで
pub async fn discs(State(s): State<Arc<UiState>>) -> Response {
    let busy = s.rips.as_ref().and_then(|m| m.busy_disc());
    blocking(move || {
        let listed = match s.store.list() {
            Ok(l) => l,
            Err(e) => return internal(e.to_string()),
        };
        let mut discs = Vec::new();
        let mut broken = Vec::new();
        for l in listed {
            match l {
                Listed::Ok(r) => match s.store.load_draft(&r.id) {
                    Ok(d) => discs.push(summary_of(&r, &d)),
                    Err(e) => broken.push(BrokenView {
                        dir: r.id.to_string(),
                        reason: e.to_string(),
                    }),
                },
                Listed::Broken { dir, reason } => broken.push(BrokenView { dir, reason }),
            }
        }
        // store.list は新しい順。取り込み中を先頭へ（安定な並べ替えで新しい順は保つ）
        discs.sort_by_key(|d| {
            let ripping = busy.as_ref() == Some(&d.id)
                || matches!(d.state, RipState::Reading | RipState::Encoding);
            !ripping
        });
        Json(DiscsBody { discs, broken }).into_response()
    })
    .await
}

#[derive(Serialize)]
struct ReportView {
    read_offset: i32,
    offset_source: OffsetSource,
    attempts: u32,
    repaired_words: Option<u64>,
    lookup_failures: Vec<LookupFailure>,
    drive: Option<String>,
}

impl From<RipReport> for ReportView {
    fn from(r: RipReport) -> Self {
        Self {
            read_offset: r.read_offset,
            offset_source: r.offset_source,
            attempts: r.attempts,
            repaired_words: r.repaired_words,
            lookup_failures: r.lookup_failures,
            drive: r.drive,
        }
    }
}

#[derive(Serialize)]
struct DiscDetail {
    summary: DiscSummary,
    /// 盤の TOC（CTDB 形式）。画面が `POST /api/local/cd/lookup` にそのまま渡す
    toc: String,
    tracks: Vec<TocTrackInfo>,
    ids: DiscIds,
    draft: DraftFile,
    verdict: Option<VerdictSummary>,
    report: Option<ReportView>,
    progress: Option<RipProgress>,
}

/// 今の成果物の世代のサイドカーの吸い出しの記録（まだ無い・読めなければ None）
fn read_report(s: &UiState, r: &DiscRecord) -> Option<ReportView> {
    if r.artifacts == 0 {
        return None;
    }
    let path = s.store.artifact_dir(&r.id, r.artifacts).join(SIDECAR_NAME);
    let parsed = std::fs::read(&path)
        .map_err(|e| e.to_string())
        .and_then(|b| serde_json::from_slice::<RipSidecar>(&b).map_err(|e| e.to_string()));
    match parsed {
        Ok(side) => Some(side.rip.report.into()),
        Err(e) => {
            eprintln!("警告: {} を読めません（{e}）", path.display());
            None
        }
    }
}

/// `GET /api/local/discs/{id}`
pub async fn disc(State(s): State<Arc<UiState>>, Path(raw): Path<String>) -> Response {
    blocking(move || {
        let Some(id) = existing_disc(&s, &raw) else {
            return not_found();
        };
        let record = match s.store.load(&id) {
            Ok(r) => r,
            Err(e) => return internal(e.to_string()),
        };
        let draft = match s.store.load_draft(&id) {
            Ok(d) => d,
            Err(e) => return internal(e.to_string()),
        };
        let tracks = match Toc::parse(&record.toc) {
            Ok(t) => toc_tracks(&t),
            Err(e) => return internal(format!("盤 {id} の TOC を読めません: {e}")),
        };
        let progress = matches!(record.state, RipState::Reading | RipState::Encoding)
            .then(|| s.progress.get(&id))
            .flatten();
        Json(DiscDetail {
            summary: summary_of(&record, &draft),
            toc: record.toc.clone(),
            tracks,
            ids: record.ids.clone(),
            report: read_report(&s, &record),
            verdict: record.verdict.clone(),
            draft,
            progress,
        })
        .into_response()
    })
    .await
}

// ------------------------------------------------------------ 下書き

#[derive(Deserialize)]
pub struct DraftBody {
    metadata: DiscMetadata,
    #[serde(default)]
    base: Option<DiscMetadata>,
    typed: TypedIds,
    /// 画面の編集が始まった下書きの rev。あれば今の rev と同じときだけ保存する（違えば 409 draft_conflict）。
    /// 無ければ前と同じく無条件に保存する
    #[serde(default)]
    base_rev: Option<u64>,
}

/// 下書きの保存の結果
enum SaveOutcome {
    Saved(Box<DraftFile>),
    /// `base_rev` が今の rev と違う（ほかの画面が先に保存した）。下書きは変えていない
    Conflict,
    /// 送った盤で `base`（候補）を変えようとした。下書きは変えていない
    BaseChanged,
}

const DRAFT_CONFLICT_MESSAGE: &str = "ほかの画面で下書きが保存されました。読み込み直しました";
const SERVER_OWNED_MESSAGE: &str =
    "サーバで承認済みのため Mac では直せません（Library の一括編集で直してください）";
const SENT_CANDIDATE_MESSAGE: &str =
    "サーバへ送った盤は MusicBrainz の候補を選び直せません（文字の修正だけできます）";
const SENT_RECHECK_MESSAGE: &str =
    "サーバへ送った盤は照合し直せません（サーバで破棄された後なら照合し直せます）";

/// 最後に確かめたサーバでの状態が承認済み・配置済み（Mac の下書きはもう効かない）
fn server_owned(r: &DiscRecord) -> bool {
    current_send(r)
        .and_then(|s| s.last_status.as_ref())
        .is_some_and(|s| matches!(s.state, ServerRipState::Approved | ServerRipState::Placed))
}

fn sent_refusal() -> ManagerError {
    ManagerError::Refused {
        code: "sent",
        message: SENT_RECHECK_MESSAGE.to_owned(),
    }
}

/// 照合し直してよいか（disc.json の送信の状態で見る）。盤が無ければ通す（後で not_found）。
/// disc.json を読めなければ断る（送った盤を確かめずに通さない）
fn recheck_gate(store: &StagingStore, id: &DiscId) -> Result<(), ManagerError> {
    if !store.disc_dir(id).is_dir() {
        return Ok(());
    }
    let r = store.load(id).map_err(ManagerError::Store)?;
    if recheck_refused(&r) {
        return Err(sent_refusal());
    }
    Ok(())
}

/// 送ったものと中身が食い違わないよう、照合し直しを断る盤（一度でも公開され、サーバで破棄されたか
/// 記録が無いと確かめていない）。公開の前（積んだだけ・begin の前や受信中で止まった）は断らない
fn recheck_refused(r: &DiscRecord) -> bool {
    current_send(r).is_some_and(|s| {
        s.published_once()
            && !s.last_status.as_ref().is_some_and(|l| {
                matches!(l.state, ServerRipState::Discarded | ServerRipState::Unknown)
            })
    })
}

/// `PUT /api/local/discs/{id}/draft`: 盤の TOC と合う下書きだけを受け、rev を 1 つ上げて保存する
/// （disc.json には触れない）。保存したら一覧の 1 件を流す
pub async fn put_draft(
    State(s): State<Arc<UiState>>,
    Path(raw): Path<String>,
    body: std::result::Result<Json<DraftBody>, JsonRejection>,
) -> Response {
    let Json(body) = match body {
        Ok(b) => b,
        Err(e) => return bad_request(e.body_text()),
    };
    blocking(move || {
        let Some(id) = existing_disc(&s, &raw) else {
            return not_found();
        };
        let record = match s.store.load(&id) {
            Ok(r) => r,
            Err(e) => return internal(e.to_string()),
        };
        let toc = match Toc::parse(&record.toc) {
            Ok(t) => t,
            Err(e) => return internal(format!("盤 {id} の TOC を読めません: {e}")),
        };
        if let Err(e) = body.metadata.validate(&toc) {
            return bad_request(e.to_string());
        }
        // disc.json で見る（下書きの鍵の前）
        if server_owned(&record) {
            return error(
                StatusCode::CONFLICT,
                "server_owned",
                Some(SERVER_OWNED_MESSAGE.to_owned()),
            );
        }
        // 候補を選び直せないのは一度でも公開された盤だけ（公開の前はサーバに何も届いていない）
        let sent = current_send(&record).is_some_and(|st| st.published_once());
        match save_draft(&s.store, &s.events, &id, body, sent, &|| {}) {
            Ok(SaveOutcome::Saved(d)) => Json(*d).into_response(),
            Ok(SaveOutcome::Conflict) => error(
                StatusCode::CONFLICT,
                "draft_conflict",
                Some(DRAFT_CONFLICT_MESSAGE.to_owned()),
            ),
            Ok(SaveOutcome::BaseChanged) => error(
                StatusCode::CONFLICT,
                "sent",
                Some(SENT_CANDIDATE_MESSAGE.to_owned()),
            ),
            Err(e) => internal(e.to_string()),
        }
    })
    .await
}

/// 下書きを rev+1 で保存し、状態を持たない `DraftSaved` を流す。`base_rev` の照合は下書きのロックの内側で行う
/// （食い違えば書かずに `Conflict`）。一覧の 1 件（`Disc`）は流さない
/// （保存側で作ると吸い出しの Done 通知と順序が逆転しうる。受け手が取り直す）。
/// `sent`（一度でも公開された盤）なら、今の `base` と違う `base` は書かずに `BaseChanged`（同じ `base` は通す）。
/// `after_save` は保存と通知の間の試験用の差し込み口（本番は何もしない）
fn save_draft(
    store: &StagingStore,
    events: &EventBus,
    id: &DiscId,
    body: DraftBody,
    sent: bool,
    after_save: &dyn Fn(),
) -> crate::Result<SaveOutcome> {
    let mut conflict = false;
    let mut base_changed = false;
    let res = store.update_draft(id, |d| {
        if body.base_rev.is_some_and(|b| b != d.rev) {
            conflict = true;
            // update_draft は f が Err を返すと書かずに戻る
            return Err(crate::Error::Io(std::io::Error::other("draft_conflict")));
        }
        if sent && body.base.as_ref().is_some_and(|b| *b != d.base) {
            base_changed = true;
            return Err(crate::Error::Io(std::io::Error::other("sent")));
        }
        d.metadata = body.metadata;
        if let Some(base) = body.base {
            d.base = base;
        }
        d.typed = body.typed;
        d.rev = d.rev.saturating_add(1);
        d.updated_at = now_epoch();
        Ok(())
    });
    if conflict {
        return Ok(SaveOutcome::Conflict);
    }
    if base_changed {
        return Ok(SaveOutcome::BaseChanged);
    }
    let d = res?;
    after_save();
    events.send(LocalEvent::DraftSaved {
        id: id.clone(),
        rev: d.rev,
    });
    Ok(SaveOutcome::Saved(Box::new(d)))
}

// ------------------------------------------------------------ 照会・ジャケット

/// `POST /api/local/cd/lookup`（サーバの `/api/cd/lookup` と同じ写像）
pub async fn lookup(
    State(s): State<Arc<UiState>>,
    body: std::result::Result<Json<LookupBody>, JsonRejection>,
) -> Response {
    let Json(body) = match body {
        Ok(b) => b,
        Err(e) => return bad_request(e.body_text()),
    };
    let toc = match Toc::parse(&body.toc) {
        Ok(t) => t,
        Err(e) => return bad_request(format!("TOC: {e}")),
    };
    let Some(client) = s.musicbrainz.as_ref() else {
        return error(
            StatusCode::SERVICE_UNAVAILABLE,
            "musicbrainz_unavailable",
            None,
        );
    };
    let inputs = match lookup_inputs(&body, &toc) {
        Ok(i) => i,
        Err(msg) => return bad_request(msg),
    };
    let query = disc_query(&toc, &inputs, &body);
    match client.lookup(&query).await {
        Ok(r) => Json(lookup_response(&toc, r)).into_response(),
        // 再試行しても 503（負荷制限）: 一時的で、間を置けば通る
        Err(LookupError::Status(503)) => error(
            StatusCode::SERVICE_UNAVAILABLE,
            "musicbrainz_unavailable",
            Some("MusicBrainz が負荷制限中（503）。しばらく待って再試行".to_owned()),
        ),
        Err(e) => {
            let detail = spindle_cd::error_chain(&e);
            eprintln!("警告: MusicBrainz の照会に失敗しました（{detail}）");
            error(StatusCode::BAD_GATEWAY, "lookup_failed", Some(detail))
        }
    }
}

/// `GET /api/local/cd/cover/{release_id}`: Cover Art Archive の front 画像を中継する
/// （サーバの `/api/cd/cover/{release_id}` と同じ写像）
pub async fn cover(State(s): State<Arc<UiState>>, Path(release_id): Path<String>) -> Response {
    if !is_mbid(&release_id) {
        return bad_request("リリース id は MusicBrainz の MBID（8-4-4-4-12）".to_owned());
    }
    let Some(client) = s.coverart.as_ref() else {
        return error(
            StatusCode::SERVICE_UNAVAILABLE,
            "coverart_unavailable",
            None,
        );
    };
    match client.front(&release_id).await {
        Ok(None) => not_found(),
        Ok(Some((content_type, bytes))) => (
            [
                (header::CONTENT_TYPE, content_type),
                // 同じ盤を選び直すたびに取りに行かない。長くは持たない（差し替えがある）
                (header::CACHE_CONTROL, "private, max-age=600".to_owned()),
            ],
            bytes,
        )
            .into_response(),
        Err(e) => {
            let detail = spindle_cd::error_chain(&e);
            eprintln!("警告: ジャケットの取得に失敗しました（{release_id}: {detail}）");
            error(StatusCode::BAD_GATEWAY, "lookup_failed", Some(detail))
        }
    }
}

// ------------------------------------------------------------ 取り込みの操作

/// `POST /api/local/discs/{id}/rerip` → 202 `{ id }`（新しい盤）
pub async fn rerip(State(s): State<Arc<UiState>>, Path(raw): Path<String>) -> Response {
    let Some(m) = rips(&s) else {
        return cd_unavailable(&s);
    };
    let Some(id) = DiscId::parse(&raw) else {
        return not_found();
    };
    match m.rerip(&id).await {
        Ok(new) => (StatusCode::ACCEPTED, Json(serde_json::json!({ "id": new }))).into_response(),
        Err(e) => manager_error(&e),
    }
}

/// `POST /api/local/discs/{id}/recheck` → 200 `{ outcome, ... }`（盤なしで照合し直す。終わるまで待つ）。
/// 吸い出し中・再照合中は 409 busy、取り込みが終わっていない盤は 409 not_done、空き容量が足りなければ
/// 409 blocked、照会に失敗したら 502 lookup_failed（今の照合の結果のまま）。サーバへ送った盤は、
/// サーバで破棄された（記録が無い）と確かめるまで 409 sent（送ったものと中身が食い違わないため）
pub async fn recheck(State(s): State<Arc<UiState>>, Path(raw): Path<String>) -> Response {
    let Some(id) = DiscId::parse(&raw) else {
        return match rips(&s) {
            Some(_) => not_found(),
            None => cd_unavailable(&s),
        };
    };
    // 先に 1 回見る（取り込みの機能が無くても送った盤は sent で断る。確かめられなければ断る）
    let pre = {
        let (store, id) = (Arc::clone(&s.store), id.clone());
        tokio::task::spawn_blocking(move || recheck_gate(&store, &id))
            .await
            .unwrap_or_else(|e| {
                Err(ManagerError::Store(
                    std::io::Error::other(e.to_string()).into(),
                ))
            })
    };
    if let Err(e) = pre {
        return manager_error(&e);
    }
    let Some(m) = rips(&s) else {
        return cd_unavailable(&s);
    };
    // 本当の判定は枠を取った後（送信と互いに締め出す。`RipManager::recheck_admitted`）
    let (store, locks, gate_id) = (Arc::clone(&s.store), s.send.locks(), id.clone());
    let admit = move || {
        let lock = locks.get(&gate_id);
        let _g = match lock.try_lock() {
            Ok(g) => g,
            Err(std::sync::TryLockError::Poisoned(p)) => p.into_inner(),
            // 送信（または下書きの送り直し・状態の問い合わせ）がその盤の鍵を持っている
            Err(std::sync::TryLockError::WouldBlock) => return Err(sent_refusal()),
        };
        recheck_gate(&store, &gate_id)
    };
    match m.recheck_admitted(&id, admit).await {
        Ok(out) => Json(out).into_response(),
        Err(e) => manager_error(&e),
    }
}

/// `POST /api/local/discs/{id}/cancel` → 202
pub async fn cancel(State(s): State<Arc<UiState>>, Path(raw): Path<String>) -> Response {
    let Some(m) = rips(&s) else {
        return cd_unavailable(&s);
    };
    let Some(id) = DiscId::parse(&raw) else {
        return not_found();
    };
    match m.cancel(&id) {
        Ok(()) => (StatusCode::ACCEPTED, Json(serde_json::json!({}))).into_response(),
        Err(e) => manager_error(&e),
    }
}

/// `POST /api/local/drive/eject` → 200（吸い出し中は 409 busy）
pub async fn eject(State(s): State<Arc<UiState>>) -> Response {
    let Some(m) = rips(&s) else {
        return cd_unavailable(&s);
    };
    match m.eject().await {
        Ok(()) => Json(serde_json::json!({ "ok": true })).into_response(),
        Err(e) => manager_error(&e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rips::store::NewDisc;

    #[test]
    fn draft_save_emits_only_draft_saved_and_done_stays_last() {
        let dir = tempfile::tempdir().unwrap();
        let store = StagingStore::new(dir.path());
        let toc = Toc::parse("1 3 30150 150 10150 20150").unwrap();
        let r = store
            .create(NewDisc {
                toc,
                ids: DiscIds::default(),
                drive_model: None,
                host: "test-mac".into(),
                now: 10,
            })
            .unwrap();
        store
            .update(&r.id, |r| {
                r.state = RipState::Reading;
                Ok(())
            })
            .unwrap();
        let mut metadata = store.load_draft(&r.id).unwrap().metadata;
        metadata.album = "新しい名前".into();
        let body = DraftBody {
            metadata,
            base: None,
            typed: TypedIds::default(),
            base_rev: None,
        };
        let events = EventBus::new();
        let mut rx = events.subscribe();
        // 保存と通知の間に吸い出しが Done を確定して通知した
        let d = save_draft(&store, &events, &r.id, body, false, &|| {
            let rec = store
                .update(&r.id, |r| {
                    r.state = RipState::Done;
                    Ok(())
                })
                .unwrap();
            let dr = store.load_draft(&r.id).unwrap();
            events.send(LocalEvent::Disc(summary_of(&rec, &dr)));
        })
        .unwrap();
        let SaveOutcome::Saved(d) = d else {
            panic!("base_rev が無いのに衝突した");
        };
        let mut disc_states = Vec::new();
        let mut saved = Vec::new();
        while let Ok(e) = rx.try_recv() {
            match e {
                LocalEvent::Disc(s) => disc_states.push(s.state),
                LocalEvent::DraftSaved { id, rev } => saved.push((id, rev)),
                _ => {}
            }
        }
        // 保存は Disc を流さない。Disc の最後は pipeline の Done のまま
        assert_eq!(disc_states, vec![RipState::Done]);
        assert_eq!(saved, vec![(r.id.clone(), 1)]);
        assert_eq!(d.rev, 1);
    }
}
