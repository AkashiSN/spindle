//! Inbox の承認キュー（SPEC §7.8 / §9、D-68、P2-10）。
//! `GET /api/inbox`（件と下書き・警告）、`POST /api/inbox/scan`、`POST /api/inbox/:id/approve`
//! （検証して approved にし、inbox ジョブを投入）、`/reject`、`/reopen`、`/discard`・`/undiscard`
//! （却下した件の破棄待ちとその取り消し。消すのは GC。D-90）

use axum::extract::rejection::QueryRejection;
use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::{Deserialize, Serialize};

use crate::cd::riplog::{is_companion_name, is_rip_text_name, RipOrigin};
use crate::db::inbox::{self as dbinbox, FileRow, Item, ItemState};
use crate::db::now_epoch;
use crate::db::scans;
use crate::db::stages::{stages, Stage};
use crate::domain::relpath::RelPath;
use crate::fsroot::{FileKind, RootDir};
use crate::import::inbox::{
    destination, embedded_picture, propose, Destination, InboxDraft, RipLookup, SameTitle,
};
use crate::import::macrip::{transition_with_rejection, MacRipError};
use crate::import::sidecar::{FileEntry, Sidecar, UploadEntry};
use crate::jobs::handlers::inbox::new_inbox_job;
use crate::jobs::handlers::inbox_rejudge::{new_inbox_rejudge_job, rejudge_active};
use crate::jobs::EnqueueResult;

use super::error::{error_response, error_response_with_message, ApiError};
use super::AppState;

#[derive(Serialize)]
pub struct TrackView {
    #[serde(flatten)]
    pub file: FileRow,
    /// サイドカーの項（ダウンローダが置いた件。D-70）
    pub source: Option<FileEntry>,
    /// 追記先の album にある同名の行（P4-19。警告のみで承認は止めない）
    pub same_title: Vec<SameTitle>,
}

#[derive(Serialize)]
pub struct ItemView {
    #[serde(flatten)]
    pub item: Item,
    pub tracks: Vec<TrackView>,
    pub proposal: InboxDraft,
    pub warnings: Vec<String>,
    /// 追記先の既存 album（D-70）
    pub destination: Option<Destination>,
    /// CD の件の照会の材料（P4-21）。CD でない件は null
    pub rip: Option<RipLookup>,
    /// 承認済み以降の件の段（配置 → RG → 系統 → 端末。可視化 B）。それ以前の件は出さない
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stages: Option<Vec<Stage>>,
    /// 件のディレクトリにある吸い出しのテキスト（`rip*.log` / `disc*.cue` / `disc*.toc`。D-106）
    pub rip_files: Vec<String>,
    /// ブラウザからのアップロードの記録（アップロードで置いた件だけ。承認画面の出どころ。SPEC §12.6「Inbox」）
    pub upload: Option<UploadEntry>,
    /// 件のディレクトリ直下の同梱ファイル（ブックレット PDF・画像・吸い出しの記録）。承認でアルバムのフォルダへ一緒に移る
    pub companions: Vec<String>,
    /// Mac で取り込んで送った件の出どころと下書きの版（計画 5。承認画面の「Mac で取り込み」と承認の版）
    pub mac_rip: Option<MacRipView>,
}

/// Mac から送った件（サイドカーの `rip.report.origin` と `mac`）
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MacRipView {
    pub host: String,
    pub drive: Option<String>,
    /// 実効の下書きの版（`approve?draft_rev=` に渡す）
    pub draft_rev: u64,
}

impl MacRipView {
    fn of(s: &Sidecar) -> Option<Self> {
        let mac = s.mac.as_ref()?;
        match s.rip.as_ref()?.report.origin.as_ref()? {
            RipOrigin::Mac { host, drive } => Some(Self {
                host: host.clone(),
                drive: drive.clone(),
                draft_rev: mac.draft_rev,
            }),
        }
    }
}

#[derive(Serialize)]
pub struct ItemList {
    pub items: Vec<ItemView>,
    /// 件のトラックが参照する購読の直近の同期（承認画面が「同期が番号を空けた経緯」を出す。P4-22）
    pub subscriptions: Vec<SubscriptionSync>,
    /// 周期監視の状態（P4-18）
    pub watch: WatchView,
    /// 破棄待ちの件を GC が消すまでの日数（`[gc].retention_days`。D-90）
    pub discard_retention_days: u32,
    /// YouTube 機能（`[ytmusic].enabled`）。無効なら画面は再判定のボタンを出さない（D-114）
    pub ytmusic_enabled: bool,
}

/// 購読の直近の同期の要約（`last_result` から。P4-22）
#[derive(Serialize)]
pub struct SubscriptionSync {
    pub id: i64,
    pub album: String,
    /// 直近の同期の時刻。まだ同期していなければ null
    pub synced_at: Option<i64>,
    /// 番号を揃えた（tags バッチに載せた）行数と、名前を変えた行数
    pub moved: u64,
    pub renamed: u64,
    pub tags_batch_id: Option<i64>,
    pub rename_batch_id: Option<i64>,
}

impl SubscriptionSync {
    fn of(s: &crate::db::subscriptions::Subscription) -> Self {
        let result = s.last_result.as_ref();
        let align = result.and_then(|r| r.get("align"));
        let num = |k: &str| {
            align
                .and_then(|a| a.get(k))
                .and_then(|v| v.as_u64())
                .unwrap_or(0)
        };
        let batch = |k: &str| {
            align
                .and_then(|a| a.get(k))
                .and_then(|b| b.get("batch_id"))
                .and_then(|v| v.as_i64())
        };
        Self {
            id: s.id,
            album: s.album.clone(),
            synced_at: result
                .and_then(|r| r.get("synced_at"))
                .and_then(|v| v.as_i64())
                .or(s.last_synced_at),
            moved: num("moved"),
            renamed: num("renamed"),
            tags_batch_id: batch("tags"),
            rename_batch_id: batch("rename"),
        }
    }
}

/// 周期監視（`[inbox].poll_interval_secs`）の状態。画面が「最後に確認: HH:MM:SS」を出す
#[derive(Serialize)]
pub struct WatchView {
    /// 最後に Inbox を確認した時刻。監視が無い / まだ一度も確認していなければ null
    pub checked_at: Option<i64>,
    pub poll_interval_secs: u32,
}

#[derive(Serialize)]
pub struct Accepted {
    pub job_id: i64,
}

fn unavailable(state: &AppState) -> Option<Response> {
    state
        .inbox
        .is_none()
        .then(|| error_response(StatusCode::SERVICE_UNAVAILABLE, "inbox_unavailable"))
}

#[derive(Debug, Serialize)]
pub struct SummaryResponse {
    /// 承認待ち（上部バーの赤い件数）。DB が返す型に合わせて i64
    pub pending: i64,
    /// 失敗（赤点）
    pub failed: i64,
}

/// 上部バーのバッジ用の要約（P4-20）。一覧は下書き / 失敗理由まで読むので、
/// 60 秒ごとに叩くこの経路では固定 SQL の集計だけを使う
pub async fn summary(State(state): State<AppState>) -> Result<Response, ApiError> {
    if let Some(r) = unavailable(&state) {
        return Ok(r);
    }
    let counts = state.db.read(dbinbox::count_by_state).await?;
    let count_of = |name: &str| {
        counts
            .iter()
            .find(|(s, _)| s == name)
            .map(|(_, n)| *n)
            .unwrap_or(0)
    };
    Ok(Json(SummaryResponse {
        pending: count_of(ItemState::Pending.as_str()),
        failed: count_of(ItemState::Failed.as_str()),
    })
    .into_response())
}

pub async fn list(State(state): State<AppState>) -> Result<Response, ApiError> {
    if let Some(r) = unavailable(&state) {
        return Ok(r);
    }
    let Some(inbox) = state.inbox.clone() else {
        return Ok(error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            "inbox_unavailable",
        ));
    };
    let layout = state.config.layout.clone();
    let after_propose = state.macrip.as_ref().and_then(|m| m.after_propose.clone());
    // 段の表示だけに使う（少し古くてよい）
    let snap = state.db.device_snapshot_for_display().await?;
    let (items, subscriptions) = state
        .db
        .read(move |c| {
            // 表示名（`scans::load_categories` は照合用の canonical key を返す）
            let categories: Vec<(i64, String)> = crate::db::categories::list(c)?
                .into_iter()
                .map(|cat| (cat.id, cat.name))
                .collect();
            let genre_map = scans::load_genre_map(c)?;
            let mut out = Vec::new();
            for item in dbinbox::list(c)? {
                let files = dbinbox::files(c, item.id)?;
                let p = match propose(c, &inbox, &layout, &item, &files, &categories, &genre_map) {
                    Ok(p) => p,
                    Err(e) => return Ok(Err(e.to_string())),
                };
                if let Some(hook) = &after_propose {
                    hook();
                }
                let mut same = p.same_titles.into_iter();
                let tracks = files
                    .into_iter()
                    .zip(p.sources)
                    .map(|(file, source)| TrackView {
                        file,
                        source,
                        same_title: same.next().unwrap_or_default(),
                    })
                    .collect();
                let stages = if matches!(
                    item.state,
                    ItemState::Approved | ItemState::Placing | ItemState::Placed
                ) {
                    let ids = dbinbox::placed_tracks(c, item.id)?;
                    Some(stages(c, item.state, &ids, &snap)?)
                } else {
                    None
                };
                let rip_files = rip_files(&inbox, &item.rel_dir);
                // 提案と同じ 1 回の読みから（読み直すと Mac の更新が間に入り、版と中身が食い違う）
                let mac_rip = p.sidecar.as_ref().and_then(MacRipView::of);
                let upload = p.sidecar.and_then(|s| s.upload);
                let companions = companions(&inbox, &item.rel_dir);
                out.push(ItemView {
                    item,
                    tracks,
                    proposal: p.draft,
                    warnings: p.warnings,
                    destination: p.destination,
                    rip: p.lookup,
                    stages,
                    rip_files,
                    upload,
                    companions,
                    mac_rip,
                });
            }
            // 件が参照する購読だけ（購読の表は小さいので 1 回で読んで絞る。件ごとに引かない）
            let referenced: std::collections::HashSet<i64> = out
                .iter()
                .flat_map(|v| v.tracks.iter())
                .filter_map(|t| t.source.as_ref().and_then(|s| s.subscription_id))
                .collect();
            let subs = if referenced.is_empty() {
                Vec::new()
            } else {
                crate::db::subscriptions::list(c)?
                    .iter()
                    .filter(|s| referenced.contains(&s.id))
                    .map(SubscriptionSync::of)
                    .collect()
            };
            Ok(Ok((out, subs)))
        })
        .await?
        .map_err(ApiError::Internal)?;
    let checked_at = state
        .inbox_watch
        .as_ref()
        .map(|w| w.checked_at())
        .filter(|t| *t > 0);
    Ok(Json(ItemList {
        items,
        subscriptions,
        watch: WatchView {
            checked_at,
            poll_interval_secs: state.config.inbox.poll_interval_secs,
        },
        discard_retention_days: state.config.gc.retention_days,
        ytmusic_enabled: state.config.ytmusic.enabled,
    })
    .into_response())
}

pub async fn scan(State(state): State<AppState>) -> Result<Response, ApiError> {
    if let Some(r) = unavailable(&state) {
        return Ok(r);
    }
    Ok(match state.jobs.enqueue(new_inbox_job()).await? {
        EnqueueResult::Inserted(job_id) => {
            (StatusCode::ACCEPTED, Json(Accepted { job_id })).into_response()
        }
        EnqueueResult::Duplicate(_) => error_response(StatusCode::CONFLICT, "duplicate"),
    })
}

/// `POST /api/inbox/{id}/approve?draft_rev=N` の問い合わせ（N は承認画面が下書きを作った時点の Mac の下書きの版）
#[derive(Debug, Default, Deserialize)]
pub struct ApproveQuery {
    #[serde(default)]
    pub draft_rev: Option<u64>,
}

/// 承認の 409 `draft_conflict` の文言
pub const DRAFT_CONFLICT_MESSAGE: &str =
    "Mac から新しい下書きが届きました。画面を読み込み直してから承認してください";

/// 承認のときに読んだ件のサイドカーの Mac の下書きの版
enum MacRev {
    /// 読めて、Mac から送った件でない（サイドカーが無い・`mac` が無い）
    None,
    /// Mac から送った件の今の版
    Rev(u64),
    /// サイドカーが読めない（壊れている）
    Unreadable,
}

fn mac_draft_rev(inbox: &RootDir, rel_dir: &str) -> MacRev {
    let Some(dir) = RelPath::parse(rel_dir).ok().filter(|_| !rel_dir.is_empty()) else {
        return MacRev::None;
    };
    match Sidecar::read(inbox, &dir) {
        Ok(s) => match s.and_then(|s| s.mac) {
            Some(m) => MacRev::Rev(m.draft_rev),
            None => MacRev::None,
        },
        Err(e) => {
            tracing::warn!(dir = %rel_dir, error = %e, "承認の版の確認でサイドカーを読めない");
            MacRev::Unreadable
        }
    }
}

pub async fn approve(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    q: Result<Query<ApproveQuery>, QueryRejection>,
    Json(draft): Json<InboxDraft>,
) -> Result<Response, ApiError> {
    let q = match q {
        Ok(Query(q)) => q,
        Err(e) => {
            return Ok(error_response_with_message(
                StatusCode::BAD_REQUEST,
                "bad_request",
                e.body_text(),
            ))
        }
    };
    let Some(inbox) = state.inbox.clone() else {
        return Ok(error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            "inbox_unavailable",
        ));
    };
    let value = serde_json::to_value(&draft)
        .map_err(|e| ApiError::Internal(format!("下書きを JSON にできない: {e}")))?;
    let layout = state.config.layout.clone();
    let ytmusic = state.config.ytmusic.enabled;
    // 状態の検査・下書きの検証・保存・遷移を 1 トランザクションで行い、遷移は CAS
    // （読んでから書くまでに worker / 走査 / 別の API が動かした件を上書きしない）
    let outcome = state
        .db
        .transaction(move |c| {
            let Some(item) = dbinbox::get(c, id)? else {
                return Ok(Approve::NotFound);
            };
            if ytmusic && rejudge_active(c, id)? {
                return Ok(Approve::Rejudging);
            }
            if !matches!(item.state, ItemState::Pending | ItemState::Failed) {
                return Ok(Approve::State);
            }
            // Mac から送った件は、画面が見ていた版が今の版であること（D-125）。Mac の下書きの更新は
            // 同じ書き込みのコネクションのトランザクションの中でサイドカーを書くので、この読みとは行き違わない
            // 読めないサイドカー: 版を付けた承認（Mac の件を見ていた画面）は確かめられないので止める。版の無い承認は
            // 他の経路の件と同じく止めない
            match mac_draft_rev(&inbox, &item.rel_dir) {
                MacRev::Rev(rev) if q.draft_rev != Some(rev) => return Ok(Approve::DraftConflict),
                MacRev::Unreadable if q.draft_rev.is_some() => return Ok(Approve::DraftConflict),
                _ => {}
            }
            let files = dbinbox::files(c, id)?;
            let names: Vec<String> = files.iter().map(|f| f.rel_path.clone()).collect();
            if let Err(e) = draft.validate(&names) {
                return Ok(Approve::Bad(e.to_string()));
            }
            // 差し替える画像が置いてあること（アップロードから時間が経って GC された等。D-86）
            if let Some(p) = crate::import::inbox::missing_pictures(c, &draft)?.first() {
                return Ok(Approve::Bad(format!(
                    "画像が見つからない（{p}）。画像を選び直す"
                )));
            }
            // 追記先の active なトラックと番号が重ならないこと（配置で failed になる前に直させる。D-70）
            let dest = match destination(c, &layout, &draft, &files) {
                Ok(d) => d,
                Err(e) => return Ok(Approve::Bad(e.to_string())),
            };
            if let Some(d) = dest {
                if let Some(t) = draft
                    .tracks
                    .iter()
                    .find(|t| d.numbers.contains(&(t.disc_no, t.track_no)))
                {
                    return Ok(Approve::Bad(format!(
                        "宛先の album に同じ番号のトラックがある: disc {} track {}",
                        t.disc_no, t.track_no
                    )));
                }
            }
            dbinbox::set_draft(c, id, &value)?;
            let moved = dbinbox::transition(
                c,
                id,
                &[ItemState::Pending, ItemState::Failed],
                ItemState::Approved,
                None,
                now_epoch(),
            )?;
            Ok(if moved { Approve::Ok } else { Approve::State })
        })
        .await?;
    match outcome {
        Approve::NotFound => return Ok(error_response(StatusCode::NOT_FOUND, "not_found")),
        Approve::State => return Ok(error_response(StatusCode::CONFLICT, "state")),
        Approve::Rejudging => return Ok(rejudging("承認")),
        Approve::DraftConflict => {
            return Ok(error_response_with_message(
                StatusCode::CONFLICT,
                "draft_conflict",
                DRAFT_CONFLICT_MESSAGE,
            ))
        }
        Approve::Bad(msg) => {
            return Ok(error_response_with_message(
                StatusCode::BAD_REQUEST,
                "bad_request",
                msg,
            ))
        }
        Approve::Ok => {}
    }
    let job_id = state.jobs.enqueue(new_inbox_job()).await?.id();
    Ok((StatusCode::ACCEPTED, Json(Accepted { job_id })).into_response())
}

/// `POST /api/inbox/{id}/rejudge`: pending の件の YouTube 由来の曲を、今のプラグイン・ルールで
/// 判定し直すジョブを投入する。YouTube 機能が無効なら 404（ハンドラが登録されない）
pub async fn rejudge(
    State(state): State<AppState>,
    Path(id): Path<i64>,
) -> Result<Response, ApiError> {
    if !state.config.ytmusic.enabled {
        return Ok(error_response(StatusCode::NOT_FOUND, "not_found"));
    }
    let Some(inbox) = state.inbox.clone() else {
        return Ok(error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            "inbox_unavailable",
        ));
    };
    let Some(item) = state.db.read(move |c| dbinbox::get(c, id)).await? else {
        return Ok(error_response(StatusCode::NOT_FOUND, "not_found"));
    };
    if item.state != ItemState::Pending {
        return Ok(error_response(StatusCode::CONFLICT, "state"));
    }
    // サイドカーの読みはファイル I/O。YouTube 由来の曲が 1 つも無い件（手置き・CD）は対象外
    let from_youtube = tokio::task::spawn_blocking(move || {
        let sidecar = match RelPath::parse(&item.rel_dir) {
            Ok(dir) if !item.rel_dir.is_empty() => {
                crate::import::sidecar::Sidecar::read(&inbox, &dir)
            }
            _ => return false,
        };
        sidecar
            .ok()
            .flatten()
            .is_some_and(|s| s.files.values().any(|f| f.source == "youtube"))
    })
    .await
    .map_err(|e| ApiError::Internal(format!("サイドカーの読み込みが異常終了: {e}")))?;
    if !from_youtube {
        return Ok(error_response(StatusCode::CONFLICT, "state"));
    }
    Ok(match state.jobs.enqueue(new_inbox_rejudge_job(id)).await? {
        EnqueueResult::Inserted(job_id) => {
            (StatusCode::ACCEPTED, Json(Accepted { job_id })).into_response()
        }
        EnqueueResult::Duplicate(_) => error_response(StatusCode::CONFLICT, "duplicate"),
    })
}

enum Approve {
    NotFound,
    State,
    /// 件の再判定ジョブが queued / running
    Rejudging,
    /// Mac の下書きの版が承認画面の版と違う（無い）
    DraftConflict,
    Bad(String),
    Ok,
}

#[derive(Debug, Serialize)]
pub struct PreviewResponse {
    /// 置くディレクトリ（Library 相対）。決められなければ null
    pub rel_dir: Option<String>,
    pub paths: Vec<String>,
    /// 決められない理由（下書きの問題・宛先の衝突）
    pub error: Option<String>,
}

/// `POST /api/inbox/:id/preview`（D-86）: 下書きで配置したときの置き場所の見込み。決められないときも
/// 200 で `error` に理由を入れる（承認画面の ④ に出す）
pub async fn preview(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Json(draft): Json<InboxDraft>,
) -> Result<Response, ApiError> {
    if let Some(r) = unavailable(&state) {
        return Ok(r);
    }
    let layout = state.config.layout.clone();
    let out = state
        .db
        .read(move |c| {
            let Some(item) = dbinbox::get(c, id)? else {
                return Ok(None);
            };
            let files = dbinbox::files(c, id)?;
            Ok(Some(
                match crate::import::inbox::preview(c, &layout, &item, &draft, &files) {
                    Ok(p) => PreviewResponse {
                        rel_dir: Some(p.rel_dir),
                        paths: p.paths,
                        error: None,
                    },
                    Err(e) => PreviewResponse {
                        rel_dir: None,
                        paths: Vec::new(),
                        error: Some(e.to_string()),
                    },
                },
            ))
        })
        .await?;
    Ok(match out {
        Some(p) => Json(p).into_response(),
        None => error_response(StatusCode::NOT_FOUND, "not_found"),
    })
}

/// 409 rejudging: 件の再判定ジョブが queued / running の間は `action`（承認・却下・再開）できない。
/// YouTube 機能が無効ならハンドラが登録されず待ちのジョブは走らないので、見ない（件を塞ぎ続けない）
fn rejudging(action: &str) -> Response {
    error_response_with_message(
        StatusCode::CONFLICT,
        "rejudging",
        format!("再判定の実行中は{action}できない。終わるまで待つ"),
    )
}

enum Transition {
    Done,
    State,
    Rejudging,
    NotFound,
}

/// 件が Mac の取り込み（サイドカーに `mac` がある）なら、その rip_id と世代。受け口が無い・件が無いなら `None`。
/// 今の状態では遷移しない件でも返す（遷移してよいかは鍵の中の CAS が決める。鍵の前の状態で絞ると、
/// 鍵の外の CAS が鍵の中の却下と行き違う）
async fn mac_rip_of(state: &AppState, id: i64) -> Result<Option<(String, u32)>, ApiError> {
    let (Some(_), Some(inbox)) = (state.macrip.as_ref(), state.inbox.clone()) else {
        return Ok(None);
    };
    // 鍵の前に読むのは件の rel_dir とサイドカーの mac（rip_id と世代）だけ。どちらも公開で決まり、件の
    // 状態遷移では変わらない（mac を持たない件が後から持つことも無い）ので、鍵の前に読んでも行き違わない
    let Some(item) = state.db.read(move |c| dbinbox::get(c, id)).await? else {
        return Ok(None);
    };
    tokio::task::spawn_blocking(move || {
        let dir = RelPath::parse(&item.rel_dir).ok()?;
        match Sidecar::read(&inbox, &dir) {
            Ok(s) => s.and_then(|s| s.mac).map(|m| (m.rip_id, m.generation)),
            Err(e) => {
                tracing::warn!(dir = %item.rel_dir, error = %e, "件のサイドカーを読めない（受信記録には触れない）");
                None
            }
        }
    })
    .await
    .map_err(|e| ApiError::Internal(format!("サイドカーの読み込みが異常終了: {e}")))
}

/// 件が Mac の取り込みなら、DB の遷移 `cas` を rip_id の鍵の中で受信記録の却下の記録と決まった順序で行う
/// （[`transition_with_rejection`]。`rejected` は却下・破棄の要求、偽は再開）。そうでなければ `cas` だけを行う
async fn with_mac_record<T, F, Fut>(
    state: &AppState,
    mac: Option<(String, u32)>,
    rejected: bool,
    moved: fn(&T) -> bool,
    cas: F,
) -> Result<T, ApiError>
where
    T: Send + 'static,
    F: FnOnce() -> Fut + Send + 'static,
    Fut: std::future::Future<Output = Result<T, crate::db::DbError>>,
{
    let (Some((rip_id, generation)), Some(mr), Some(inbox)) =
        (mac, state.macrip.clone(), state.inbox.clone())
    else {
        return Ok(cas().await?);
    };
    if let Some(hook) = &mr.before_lock {
        hook();
    }
    let handle = tokio::runtime::Handle::current();
    tokio::task::spawn_blocking(move || {
        transition_with_rejection(
            &inbox,
            &mr.locks,
            &rip_id,
            generation,
            rejected,
            now_epoch(),
            || {
                let out = handle.block_on(cas())?;
                let m = moved(&out);
                Ok((out, m))
            },
        )
    })
    .await
    .map_err(|e| ApiError::Internal(format!("却下の記録が異常終了: {e}")))?
    .map_err(|e| match e {
        MacRipError::Db(e) => ApiError::Db(*e),
        e => ApiError::Internal(format!("受信記録に却下を記録できない: {e}")),
    })
}

async fn transition(
    state: &AppState,
    id: i64,
    from: &[ItemState],
    to: ItemState,
    action: &'static str,
) -> Result<Response, ApiError> {
    if let Some(r) = unavailable(state) {
        return Ok(r);
    }
    // Mac の取り込みの件の却下・再開は受信記録にも残す（件と rip_id を知るための読みは鍵の前でよい。
    // 遷移そのものは鍵の中の CAS。CAS が外れたら却下は記録せず、再開は消した rejected_at を戻す）
    let record = match to {
        ItemState::Rejected => Some(true),
        ItemState::Pending => Some(false),
        _ => None,
    };
    let mac = match record {
        Some(_) => mac_rip_of(state, id).await?,
        None => None,
    };
    // 遷移は CAS（今の状態が `from` のどれかのときだけ）。外れたら 404 か 409 を状態で分ける。
    // 件の再判定が queued / running なら動かさない（同じトランザクションで見るので投入と競合しない）
    let from = from.to_vec();
    let ytmusic = state.config.ytmusic.enabled;
    let db = state.db.clone();
    let cas = move || async move {
        db.transaction(move |c| {
            if dbinbox::get(c, id)?.is_none() {
                return Ok(Transition::NotFound);
            }
            if ytmusic && rejudge_active(c, id)? {
                return Ok(Transition::Rejudging);
            }
            Ok(
                if dbinbox::transition(c, id, &from, to, None, now_epoch())? {
                    Transition::Done
                } else {
                    Transition::State
                },
            )
        })
        .await
    };
    let moved = with_mac_record(
        state,
        mac,
        record.unwrap_or(false),
        |t: &Transition| matches!(t, Transition::Done),
        cas,
    )
    .await?;
    Ok(match moved {
        Transition::Done => StatusCode::NO_CONTENT.into_response(),
        Transition::State => error_response(StatusCode::CONFLICT, "state"),
        Transition::Rejudging => rejudging(action),
        Transition::NotFound => error_response(StatusCode::NOT_FOUND, "not_found"),
    })
}

pub async fn reject(
    State(state): State<AppState>,
    Path(id): Path<i64>,
) -> Result<Response, ApiError> {
    transition(
        &state,
        id,
        &[ItemState::Pending, ItemState::Failed, ItemState::Approved],
        ItemState::Rejected,
        "却下",
    )
    .await
}

pub async fn reopen(
    State(state): State<AppState>,
    Path(id): Path<i64>,
) -> Result<Response, ApiError> {
    transition(
        &state,
        id,
        &[ItemState::Approved, ItemState::Rejected, ItemState::Failed],
        ItemState::Pending,
        "再開",
    )
    .await
}

/// `POST /api/inbox/:id/discard`（D-90）: 却下した件を破棄待ちにする。ファイルはまだ消さない
/// （GC が `[gc].retention_days` 経過後に消す）。rejected で破棄待ちでない件だけ
pub async fn discard(
    State(state): State<AppState>,
    Path(id): Path<i64>,
) -> Result<Response, ApiError> {
    discard_cas(&state, id, true).await
}

/// `POST /api/inbox/:id/undiscard`（D-90）: 破棄待ちを解いて rejected に戻す
pub async fn undiscard(
    State(state): State<AppState>,
    Path(id): Path<i64>,
) -> Result<Response, ApiError> {
    discard_cas(&state, id, false).await
}

async fn discard_cas(state: &AppState, id: i64, request: bool) -> Result<Response, ApiError> {
    if let Some(r) = unavailable(state) {
        return Ok(r);
    }
    // 破棄の要求は Mac の取り込みの件なら受信記録にも却下を残す（遷移の後）。破棄の取り消しは行を rejected に
    // 戻すだけなので受信記録に触れない（rejected_at を消すと「最後に確定した操作が却下 ⇔ rejected_at」が崩れる）
    let mac = if request {
        mac_rip_of(state, id).await?
    } else {
        None
    };
    let db = state.db.clone();
    let cas = move || async move {
        db.transaction(move |c| {
            let done = if request {
                dbinbox::request_discard(c, id, now_epoch())?
            } else {
                dbinbox::cancel_discard(c, id, None)?
            };
            if done {
                return Ok(Some(true));
            }
            Ok(dbinbox::get(c, id)?.map(|_| false))
        })
        .await
    };
    let moved = with_mac_record(state, mac, true, |m: &Option<bool>| *m == Some(true), cas).await?;
    Ok(match moved {
        Some(true) => StatusCode::NO_CONTENT.into_response(),
        Some(false) => error_response(StatusCode::CONFLICT, "state"),
        None => error_response(StatusCode::NOT_FOUND, "not_found"),
    })
}

/// `GET /api/inbox/{id}/files/{name}`: 承認前の CD 取り込みの吸い出しログ・cue・toc を読む（D-106）。
/// 名前は [`is_rip_text_name`] だけ。Inbox の root から件の `rel_dir` を `openat2` で辿る
pub async fn file(
    State(state): State<AppState>,
    Path((id, name)): Path<(i64, String)>,
) -> Result<Response, ApiError> {
    let Some(inbox) = state.inbox.clone() else {
        return Ok(error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            "inbox_unavailable",
        ));
    };
    if !is_rip_text_name(&name) {
        return Ok(super::logs::not_found());
    }
    let Some(item) = state.db.read(move |c| dbinbox::get(c, id)).await? else {
        return Ok(super::logs::not_found());
    };
    let Some(rel) = RelPath::parse(&item.rel_dir)
        .ok()
        .and_then(|d| d.join(&name).ok())
    else {
        return Ok(super::logs::not_found());
    };
    Ok(super::logs::text_response(
        super::logs::read_text_capped(inbox, rel).await?,
    ))
}

/// 件のディレクトリ直下の同梱ファイルの名前（`is_companion_name`。読めなければ空）
fn companions(inbox: &RootDir, rel_dir: &str) -> Vec<String> {
    let Ok(dir) = RelPath::parse(rel_dir) else {
        return Vec::new();
    };
    let mut names: Vec<String> = inbox
        .read_dir(Some(&dir))
        .unwrap_or_default()
        .into_iter()
        .filter(|e| e.kind == FileKind::File)
        .filter_map(|e| e.name.into_string().ok())
        .filter(|n| is_companion_name(n))
        .collect();
    names.sort();
    names
}

/// 件のディレクトリに置かれている吸い出しのテキストの名前（読めなければ空）
fn rip_files(inbox: &RootDir, rel_dir: &str) -> Vec<String> {
    let Ok(dir) = RelPath::parse(rel_dir) else {
        return Vec::new();
    };
    let mut names: Vec<String> = inbox
        .read_dir(Some(&dir))
        .unwrap_or_default()
        .into_iter()
        .filter(|e| e.kind == FileKind::File)
        .filter_map(|e| e.name.into_string().ok())
        .filter(|n| is_rip_text_name(n))
        .collect();
    names.sort();
    names
}

/// `GET /api/inbox/:id/artwork/:hash`（SPEC §7.8、P4-4）。件のファイルのうち `PICTURE` の sha256 が
/// `hash` のものを開き、一致する埋め込み画像を原寸で返す（MIME は sniff）。ハッシュアドレスなので
/// `immutable` + ETag。304 は**実体の照合の後**（件に無い・ファイルが消えた・画像が変わっていれば
/// If-None-Match が一致しても 404）。件の状態は見ない。セッション必須
pub async fn artwork(
    State(state): State<AppState>,
    Path((id, hash)): Path<(i64, String)>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let Some(inbox) = state.inbox.clone() else {
        return Ok(error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            "inbox_unavailable",
        ));
    };
    if hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Ok(error_response(StatusCode::NOT_FOUND, "not_found"));
    }
    let hash = hash.to_ascii_lowercase();
    let files = state
        .db
        .read(move |c| {
            if dbinbox::get(c, id)?.is_none() {
                return Ok(None);
            }
            Ok(Some(dbinbox::files(c, id)?))
        })
        .await?;
    let Some(files) = files else {
        return Ok(error_response(StatusCode::NOT_FOUND, "not_found"));
    };
    let lookup = hash.clone();
    let found = tokio::task::spawn_blocking(move || embedded_picture(&inbox, &files, &lookup))
        .await
        .map_err(|e| ApiError::Internal(e.to_string()))?
        .map_err(|e| ApiError::Internal(e.to_string()))?;
    let Some((mime, bytes)) = found else {
        return Ok(error_response(StatusCode::NOT_FOUND, "not_found"));
    };
    let etag = format!("\"{hash}-orig\"");
    if headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.split(',').any(|t| t.trim() == etag))
    {
        return Ok(StatusCode::NOT_MODIFIED.into_response());
    }
    let mut res = (StatusCode::OK, bytes).into_response();
    let h = res.headers_mut();
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static(mime));
    h.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("public, max-age=31536000, immutable"),
    );
    if let Ok(v) = HeaderValue::from_str(&etag) {
        h.insert(header::ETAG, v);
    }
    Ok(res)
}
