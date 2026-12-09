//! Mac の取り込みの受け口 `/api/agent/rips/*`（計画 5 Task 6。設計 §5・§6）。
//!
//! 認証は `/api/agent/*` の Bearer（[`super::agent::guard`]。`transport = 'agent'`（iPhone（Mac 経由））の
//! 端末のトークンだけ）。受信記録は要求の端末（`AgentDevice.uuid`）に結びつけ、どの経路でも別の端末の
//! 受信記録なら何も書かずに 403 `rip_owner`。
//!
//! ```text
//! 鍵の順序: rip_id の鍵 → DB（鍵の中で db.read を Handle::block_on で待つ。DB の中から鍵を取らない）
//! 状態の問い合わせ（単体・一括・begin と公開の応答）:
//!   鍵の中で 受信記録の端末を確かめる → repair_files を書く → status_with_backfill（閉包の中でも端末を
//!   確かめてから DB を読む）→ 鍵の外で repair_files の札を全部照合係に積む
//! 公開: publish_generation（重い複写を含むので spawn_blocking）→ 公開したら（済みでも）inbox ジョブを
//!   投入し、状態の問い合わせと同じ一巡で答える。not_complete のときも一巡を通して札を積み直す
//! ```

use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::rejection::{BytesRejection, JsonRejection, PathRejection, QueryRejection};
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use serde::{Deserialize, Serialize};
use spindle_cd::sendproto::{
    BeginRequest, DraftUpdate, DraftUpdated, LibraryAudio, LibraryAudioRequest,
    LibraryAudioResponse, PublishRequest, RipStatus, StatusBatchRequest, StatusBatchResponse,
};

use super::agent::AgentDevice;
use super::error::{error_response, error_response_with_message, ApiError};
use super::state::MacRipState;
use super::AppState;
use crate::db::inbox as dbinbox;
use crate::db::now_epoch;
use crate::domain::relpath::{canonical_key, RelPath};
use crate::fsroot::RootDir;
use crate::import::macrip::{
    begin as begin_rip, decide_library_audio, library_file_md5, library_has_manifest,
    parse_pcm_md5s, publish_generation, published_state, receive_chunk, repair_files, rip_status,
    status_with_backfill, update_mac_draft, with_receipt_guard, with_rejection_lock, DraftOutcome,
    LibraryRow, MacRipError, Receipt, VerifyTicket,
};
use crate::jobs::handlers::inbox::new_inbox_job;

/// `POST /api/agent/rips/status` の 1 回の要求で問い合わせられる件数の上限
pub const STATUS_BATCH_MAX: usize = 200;

/// `POST /api/agent/rips/{rip_id}/publish` の本文の上限（ログ・CUE・TOC の本文と下書きを含む）
pub const PUBLISH_BODY_LIMIT: usize = 8 << 20;

/// 受け口の失敗の応答（`Response` は大きいので箱に入れて `?` で返す）
pub struct Fail(Box<Response>);

impl From<Response> for Fail {
    fn from(r: Response) -> Self {
        Fail(Box::new(r))
    }
}

impl From<MacRipError> for Fail {
    fn from(e: MacRipError) -> Self {
        rip_error(e).into()
    }
}

impl IntoResponse for Fail {
    fn into_response(self) -> Response {
        *self.0
    }
}

/// ハンドラが使う root と状態
#[derive(Clone)]
struct Ctx {
    inbox: Arc<RootDir>,
    mr: Arc<MacRipState>,
}

fn ctx(state: &AppState) -> Result<Ctx, Fail> {
    match (&state.inbox, &state.macrip) {
        (Some(inbox), Some(mr)) => Ok(Ctx {
            inbox: Arc::clone(inbox),
            mr: Arc::clone(mr),
        }),
        _ => Err(error_response(StatusCode::SERVICE_UNAVAILABLE, "inbox_unavailable").into()),
    }
}

#[derive(Serialize)]
struct OffsetBody {
    error: &'static str,
    message: String,
    received: u64,
}

/// 受け口の失敗を応答へ（本文は `{ error, message }`。`offset` は `received` も持つ）
fn rip_error(e: MacRipError) -> Response {
    let msg = e.to_string();
    let (status, code) = match e {
        MacRipError::BadRequest(_) => (StatusCode::BAD_REQUEST, "bad_request"),
        MacRipError::Owner => (StatusCode::FORBIDDEN, "rip_owner"),
        MacRipError::ContentMismatch => (StatusCode::CONFLICT, "rip_content_mismatch"),
        MacRipError::StillInInbox => (StatusCode::CONFLICT, "still_in_inbox"),
        MacRipError::AlreadyPlaced | MacRipError::LibraryHasAudio => {
            (StatusCode::CONFLICT, "already_placed")
        }
        // 受信記録が無い世代へのチャンクも、古い世代と同じ応答（receive_chunk が Generation で返す）
        MacRipError::Generation => (StatusCode::CONFLICT, "generation"),
        MacRipError::Offset { received } => {
            return (
                StatusCode::CONFLICT,
                Json(OffsetBody {
                    error: "offset",
                    message: msg,
                    received,
                }),
            )
                .into_response();
        }
        MacRipError::NotComplete => (StatusCode::CONFLICT, "not_complete"),
        MacRipError::NotPublished => (StatusCode::CONFLICT, "not_published"),
        MacRipError::Uncertain => {
            return error_response_with_message(
                StatusCode::CONFLICT,
                "uncertain",
                "サーバで確かめられないので送り直せません",
            );
        }
        MacRipError::TooLarge(_) => (StatusCode::PAYLOAD_TOO_LARGE, "too_large"),
        MacRipError::NoSpace => (StatusCode::INSUFFICIENT_STORAGE, "no_space"),
        MacRipError::Db(_) | MacRipError::Fs(_) | MacRipError::Io(_) | MacRipError::Json(_) => {
            tracing::error!(error = %msg, "Mac の取り込みの受け口の内部エラー");
            return error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal");
        }
    };
    error_response_with_message(status, code, msg)
}

/// ブロッキングのスレッドで `f` を走らせる（rip_id の鍵・ファイル・デコード。鍵の中の DB は block_on で待つ）
async fn blocking<T: Send + 'static>(
    f: impl FnOnce(&tokio::runtime::Handle) -> Result<T, MacRipError> + Send + 'static,
) -> Result<T, Fail> {
    let handle = tokio::runtime::Handle::current();
    match tokio::task::spawn_blocking(move || f(&handle)).await {
        Ok(r) => Ok(r?),
        Err(e) => Err(
            ApiError::Internal(format!("Mac の取り込みの処理が異常終了: {e}"))
                .into_response()
                .into(),
        ),
    }
}

/// 受信記録が別の端末のものなら [`MacRipError::Owner`]
fn check_owner(r: Option<&Receipt>, device_uuid: &str) -> Result<(), MacRipError> {
    match r {
        Some(r) if r.device_uuid != device_uuid => Err(MacRipError::Owner),
        _ => Ok(()),
    }
}

/// 状態の問い合わせの一巡（rip_id の鍵の中。ブロッキングのスレッドで呼ぶ）。端末を確かめてから
/// `repair_files` の結果を書き、`status_with_backfill` で答える。積むべき照合の札も返す（呼び出し側が積む）
fn status_locked(
    state: &AppState,
    cx: &Ctx,
    handle: &tokio::runtime::Handle,
    device_uuid: &str,
    rip_id: &str,
) -> Result<(RipStatus, Vec<VerifyTicket>), MacRipError> {
    let inbox = &cx.inbox;
    with_rejection_lock(&cx.mr.locks, rip_id, |guard| {
        // 照合の前に何も書かない（他の端末の取り込みを見せない・触れない）
        check_owner(guard.read(inbox)?.as_ref(), device_uuid)?;
        let tickets = guard.update(inbox, false, |cur| {
            check_owner(cur.as_ref(), device_uuid)?;
            match cur.as_mut().and_then(Receipt::latest_mut) {
                Some(g) => repair_files(inbox, g),
                None => Ok(Vec::new()),
            }
        })?;
        let status = |r: Option<&Receipt>| -> Result<RipStatus, MacRipError> {
            // DB に触れる前に確かめる
            check_owner(r, device_uuid)?;
            let (db, inbox, rip_id, r) = (
                Arc::clone(&state.db),
                Arc::clone(inbox),
                rip_id.to_string(),
                r.cloned(),
            );
            handle.block_on(db.read(move |c| Ok(rip_status(c, &inbox, &rip_id, r.as_ref()))))?
        };
        let s = status_with_backfill(inbox, guard, now_epoch(), &status)?;
        Ok((s, tickets))
    })
}

/// 照合の札を全部積む（同じ札はまとめられ、済んだものは状態を見て捨てられる）
fn submit_all(cx: &Ctx, tickets: Vec<VerifyTicket>) {
    for t in tickets {
        cx.mr.verifier.submit(t);
    }
}

/// 状態の問い合わせの一巡を走らせ、札を積んで応答を返す
async fn status_of(
    state: &AppState,
    cx: &Ctx,
    device_uuid: String,
    rip_id: String,
) -> Result<RipStatus, Fail> {
    let (st, c) = (state.clone(), cx.clone());
    let (s, tickets) = blocking(move |h| status_locked(&st, &c, h, &device_uuid, &rip_id)).await?;
    submit_all(cx, tickets);
    Ok(s)
}

/// 取り出しの失敗も `{ error, message }` で答える（agent はどの誤りの本文も JSON として読む）。
/// 本文の上限を超えたものは 413 `too_large`、それ以外は 400 `bad_request`
fn rejection(status: StatusCode, text: String) -> Fail {
    if status == StatusCode::PAYLOAD_TOO_LARGE {
        error_response_with_message(StatusCode::PAYLOAD_TOO_LARGE, "too_large", text).into()
    } else {
        error_response_with_message(StatusCode::BAD_REQUEST, "bad_request", text).into()
    }
}

fn json_body<T>(r: Result<Json<T>, JsonRejection>) -> Result<T, Fail> {
    r.map(|Json(v)| v)
        .map_err(|e| rejection(e.status(), e.body_text()))
}

fn path_of<T>(r: Result<Path<T>, PathRejection>) -> Result<T, Fail> {
    r.map(|Path(v)| v)
        .map_err(|e| rejection(StatusCode::BAD_REQUEST, e.body_text()))
}

fn query_of<T>(r: Result<Query<T>, QueryRejection>) -> Result<T, Fail> {
    r.map(|Query(v)| v)
        .map_err(|e| rejection(StatusCode::BAD_REQUEST, e.body_text()))
}

/// `POST /api/agent/rips`: 送信を始める・続ける（世代を作る・続きの世代を返す・公開済みの件を返す）。
/// 応答は状態の問い合わせと同じ（`receiving` か既存の状態）
pub async fn begin(
    State(state): State<AppState>,
    Extension(dev): Extension<AgentDevice>,
    req: Result<Json<BeginRequest>, JsonRejection>,
) -> Result<Response, Fail> {
    let cx = ctx(&state)?;
    let req = json_body(req)?;
    let rip_id = req.manifest.rip_id.clone();
    let (st, c, uuid) = (state.clone(), cx.clone(), dev.uuid.clone());
    blocking(move |h| {
        let inbox = &c.inbox;
        // 公開済みの世代の今の状態は鍵の中で DB から引く（鍵の外で算出しない）
        let placement = |g: &crate::import::macrip::Generation| {
            let (db, inbox, g) = (Arc::clone(&st.db), Arc::clone(inbox), g.clone());
            h.block_on(db.read(move |conn| Ok(published_state(conn, &inbox, &g))))?
        };
        // 受信記録が無い（世代 1 を作る）ときの、Library に同じ音声が揃っているかも鍵の中で引く
        let library = |m: &spindle_cd::sendproto::RipManifest| {
            let (db, m) = (Arc::clone(&st.db), m.clone());
            h.block_on(db.read(move |conn| Ok(library_has_manifest(conn, &m))))?
        };
        begin_rip(
            inbox,
            &c.mr.locks,
            &c.mr.cfg,
            &uuid,
            &req,
            &placement,
            &library,
            now_epoch(),
        )
    })
    .await?;
    let s = status_of(&state, &cx, dev.uuid, rip_id).await?;
    Ok(Json(s).into_response())
}

#[derive(Deserialize)]
pub struct ChunkQuery {
    pub offset: u64,
}

/// `PUT /api/agent/rips/{rip_id}/g/{generation}/files/{name}?offset=N`: 1 チャンクを受け取る。
/// ファイルが揃ったら照合係に積み、照合を待たずに答える（`verify: pending`）
pub async fn chunk(
    State(state): State<AppState>,
    Extension(dev): Extension<AgentDevice>,
    path: Result<Path<(String, u32, String)>, PathRejection>,
    q: Result<Query<ChunkQuery>, QueryRejection>,
    body: Result<Bytes, BytesRejection>,
) -> Result<Response, Fail> {
    let cx = ctx(&state)?;
    let (rip_id, generation, name) = path_of(path)?;
    let q = query_of(q)?;
    let body = body.map_err(|e| rejection(e.status(), e.body_text()))?;
    let c = cx.clone();
    let (resp, ticket) = blocking(move |_| {
        receive_chunk(
            &c.inbox,
            &c.mr.locks,
            &dev.uuid,
            &rip_id,
            generation,
            &name,
            q.offset,
            &body,
            now_epoch(),
            &|_| false,
        )
    })
    .await?;
    if let Some(t) = ticket {
        cx.mr.verifier.submit(t);
    }
    Ok(Json(resp).into_response())
}

/// `POST /api/agent/rips/{rip_id}/publish`: 照合を通った世代を Inbox に公開し、inbox ジョブを投入する
pub async fn publish(
    State(state): State<AppState>,
    Extension(dev): Extension<AgentDevice>,
    rip_id: Result<Path<String>, PathRejection>,
    req: Result<Json<PublishRequest>, JsonRejection>,
) -> Result<Response, Fail> {
    let cx = ctx(&state)?;
    let rip_id = path_of(rip_id)?;
    let req = json_body(req)?;
    let (st, c, uuid, id) = (state.clone(), cx.clone(), dev.uuid.clone(), rip_id.clone());
    let res = blocking(move |h| {
        // 公開先の候補に Inbox の行（配置済みで残る行を含む）があるかを鍵の中で引く（鍵 → DB）
        let occupied = |to: &RelPath| {
            let (db, key) = (Arc::clone(&st.db), canonical_key(to.as_str()));
            h.block_on(db.read(move |conn| Ok(dbinbox::find_by_dir_key(conn, &key)?.is_some())))
                .map_err(MacRipError::from)
        };
        // NotComplete は内側の Result で受ける（その後の一巡で照合の札を積み直す）
        match publish_generation(
            &c.inbox,
            &c.mr.locks,
            &id,
            &uuid,
            &req,
            now_epoch(),
            &occupied,
            &|_| false,
        ) {
            Ok(out) => Ok(Ok(out)),
            Err(MacRipError::NotComplete) => Ok(Err(MacRipError::NotComplete)),
            Err(e) => Err(e),
        }
    })
    .await?;
    match res {
        Ok(out) => {
            tracing::debug!(rip_id = %rip_id, ?out, "Mac の取り込みの公開");
            // 公開した・公開済みのどちらでも投入する（active な同じジョブがあればまとめられる）
            if let Err(e) = state.jobs.enqueue(new_inbox_job()).await {
                // Inbox の周期監視が拾う
                tracing::warn!(rip_id = %rip_id, error = %e, "公開の後に inbox ジョブを投入できない");
            }
            let s = status_of(&state, &cx, dev.uuid, rip_id).await?;
            Ok(Json(s).into_response())
        }
        Err(e) => {
            // 止まった照合を積み直す（repair_files の札は publish の中では返らない）
            if let Err(f) = status_of(&state, &cx, dev.uuid, rip_id.clone()).await {
                tracing::warn!(
                    rip_id = %rip_id,
                    status = %f.0.status(),
                    "公開の検査の後の状態の一巡が失敗"
                );
            }
            Err(e.into())
        }
    }
}

/// `GET /api/agent/rips/{rip_id}`: 送った盤の状態（受信記録が無ければ 200 `unknown`）
pub async fn status_one(
    State(state): State<AppState>,
    Extension(dev): Extension<AgentDevice>,
    rip_id: Result<Path<String>, PathRejection>,
) -> Result<Response, Fail> {
    let cx = ctx(&state)?;
    let rip_id = path_of(rip_id)?;
    let s = status_of(&state, &cx, dev.uuid, rip_id).await?;
    Ok(Json(s).into_response())
}

/// `POST /api/agent/rips/status`: まとめて問い合わせる（[`STATUS_BATCH_MAX`] 件まで）。
/// 他の端末の rip_id を 1 つでも含めば一括ごと 403 `rip_owner`（先に全部の端末を確かめ、どれにも書かない）
pub async fn status_batch(
    State(state): State<AppState>,
    Extension(dev): Extension<AgentDevice>,
    req: Result<Json<StatusBatchRequest>, JsonRejection>,
) -> Result<Response, Fail> {
    let cx = ctx(&state)?;
    let req = json_body(req)?;
    if req.rip_ids.len() > STATUS_BATCH_MAX {
        return Err(MacRipError::BadRequest(format!(
            "一度に問い合わせられるのは {STATUS_BATCH_MAX} 件まで"
        ))
        .into());
    }
    let (st, c, uuid) = (state.clone(), cx.clone(), dev.uuid.clone());
    let (rips, tickets) = blocking(move |h| {
        // 1 巡目: どれにも書かずに端末だけを確かめる（それぞれの鍵の中で読む）
        for id in &req.rip_ids {
            with_receipt_guard(&c.mr.locks, id, |guard| {
                check_owner(guard.read(&c.inbox)?.as_ref(), &uuid)
            })?;
        }
        // 2 巡目: 単体と同じ一巡（鍵の中でもう一度確かめる。間に別の端末が作っていれば一括ごと 403）
        let mut rips = Vec::with_capacity(req.rip_ids.len());
        let mut tickets = Vec::new();
        for id in &req.rip_ids {
            let (s, t) = status_locked(&st, &c, h, &uuid, id)?;
            rips.push(s);
            tickets.extend(t);
        }
        Ok((rips, tickets))
    })
    .await?;
    submit_all(&cx, tickets);
    Ok(Json(StatusBatchResponse { rips }).into_response())
}

/// `POST /api/agent/library/audio`: Mac の盤の全トラックの PCM MD5 が Library の実ファイルで確かめられるか
/// （計画 6。Mac の後始末の前に agent が呼ぶ）。DB の行だけでは確かめたことにせず、行が指すファイルの
/// STREAMINFO の MD5 を読んで合わせる。重複する MD5 を含む要求は DB を引かずに `unconfirmed`
pub async fn library_audio(
    State(state): State<AppState>,
    Extension(dev): Extension<AgentDevice>,
    req: Result<Json<LibraryAudioRequest>, JsonRejection>,
) -> Result<Response, Fail> {
    let Some(library) = state.library.clone() else {
        return Err(error_response(StatusCode::SERVICE_UNAVAILABLE, "library_unavailable").into());
    };
    let req = json_body(req)?;
    let md5s = parse_pcm_md5s(&req.pcm_md5s)?;
    let n = md5s.len();
    let mut uniq = md5s.clone();
    uniq.sort_unstable();
    uniq.dedup();
    let audio = if uniq.len() != n {
        LibraryAudio::Unconfirmed
    } else {
        let rows = state
            .db
            .read(move |conn| crate::db::tracks::active_rel_paths_by_audio_md5(conn, &uniq))
            .await
            .map_err(MacRipError::from)?;
        let rows: Vec<LibraryRow> = rows
            .into_iter()
            .map(|(md5, rel_path)| LibraryRow { md5, rel_path })
            .collect();
        let joined = tokio::task::spawn_blocking(move || {
            decide_library_audio(&md5s, &rows, &mut |p| library_file_md5(&library, p))
        })
        .await;
        match joined {
            Ok(a) => a,
            Err(e) => {
                return Err(ApiError::Internal(format!("Library の確認が異常終了: {e}"))
                    .into_response()
                    .into())
            }
        }
    };
    tracing::info!(device = %dev.name, files = n, result = ?audio, "Library の音声の確認");
    Ok(Json(LibraryAudioResponse { audio }).into_response())
}

#[derive(Serialize)]
struct ConflictBody {
    error: &'static str,
    message: &'static str,
    rev: u64,
}

/// `PUT /api/agent/rips/{rip_id}/draft`: 送った後の Mac の下書きの更新（D-125）。rip_id の鍵の中で受信記録を読み、
/// 端末を確かめ（403 `rip_owner`。何も書かない）、鍵を持ったまま `db.transaction` の中で
/// [`update_mac_draft`]（承認と同じ直列化）。Updated / Same → 200 `{ rev }`、Conflict → 409 `draft_conflict`
/// （本文に今の `rev`）、ServerEdited → 409 `server_edited`、NotPending → 409 `not_pending`、
/// 受信記録が無い・公開前 → 409 `not_published`
pub async fn draft(
    State(state): State<AppState>,
    Extension(dev): Extension<AgentDevice>,
    rip_id: Result<Path<String>, PathRejection>,
    upd: Result<Json<DraftUpdate>, JsonRejection>,
) -> Result<Response, Fail> {
    let cx = ctx(&state)?;
    let rip_id = path_of(rip_id)?;
    let upd = json_body(upd)?;
    let (st, c) = (state.clone(), cx.clone());
    let outcome = blocking(move |h| {
        with_receipt_guard(&c.mr.locks, &rip_id, |guard| {
            let r = guard.read(&c.inbox)?;
            check_owner(r.as_ref(), &dev.uuid)?;
            let Some(r) = r else {
                return Ok(DraftOutcome::NotPublished);
            };
            let (db, inbox) = (Arc::clone(&st.db), Arc::clone(&c.inbox));
            // update_mac_draft は受信記録の seq を上げない（サイドカーの mac の版だけを進める）。agent は
            // apply_status の seq の比較が厳密な `<`（同じ seq の応答も受け入れる）であることに頼って、
            // 同じ seq のままの状態の問い合わせから下書きの版の更新を取り込む
            h.block_on(
                db.transaction(move |conn| Ok(update_mac_draft(conn, &inbox, &dev.uuid, &r, &upd))),
            )?
        })
    })
    .await?;
    Ok(match outcome {
        DraftOutcome::Updated { rev } | DraftOutcome::Same { rev } => {
            Json(DraftUpdated { rev }).into_response()
        }
        DraftOutcome::Conflict { rev } => (
            StatusCode::CONFLICT,
            Json(ConflictBody {
                error: "draft_conflict",
                message: "サーバの下書きが Mac の知っている版より新しい",
                rev,
            }),
        )
            .into_response(),
        DraftOutcome::ServerEdited => {
            error_response_with_message(StatusCode::CONFLICT, "server_edited", "サーバで編集済み")
        }
        DraftOutcome::NotPending => error_response_with_message(
            StatusCode::CONFLICT,
            "not_pending",
            "サーバの件が承認待ちでないので下書きを変えられない",
        ),
        DraftOutcome::NotPublished => {
            error_response_with_message(StatusCode::CONFLICT, "not_published", "まだ公開していない")
        }
    })
}
