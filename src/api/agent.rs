//! エージェント API（`/api/agent/*`、仕様「認証と境界」、D-99）。
//! セッション Cookie・CSRF・trusted_cidrs のどれでも通らない。コードとトークンはログに出さない

use agent_proto::{
    AbandonRequest, AdoptRequest, AdoptResponse, CatalogResponse, ConfirmRequest, DiffView, Held,
    IdMap, ItemOp, ManifestItem, ManifestPlaylist, ManifestResponse, PairRequest, PairResponse,
    Plan, PlaylistError, PlaylistOp, ProgressRequest, ReportRequest, PROGRESS_CURRENT_MAX,
};
use axum::extract::rejection::JsonRejection;
use std::collections::{HashMap, HashSet};

use axum::extract::{DefaultBodyLimit, Path, Request, State};
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::{Extension, Json, Router};

use super::agent_rips;
use super::auth::{self, verify_bytes};
use super::devices;
use super::error::{error_response, error_response_with_message, ApiError};
use super::stream::{parse_range, range_not_satisfiable, ranged_body, Unsatisfiable};
use super::AppState;
use crate::db::devices::{self as dbdev, AdoptSwap, Confirm, PairReserve, PlanEnd};
use crate::db::{now_epoch, DbError};
use crate::device::adopt::{self, IdRemap};
use crate::device::credential::{
    self, PAIR_SECRET_BYTES, PAIR_SELECTOR_BYTES, TOKEN_SECRET_BYTES, TOKEN_SELECTOR_BYTES,
};
use crate::device::ondevice::managed_path_ok;
use crate::device::plan::StoredPlan;
use crate::device::progress::DeviceProgressEvent;
use crate::device::recover::STALE_TOKEN;
use crate::device::report;
use crate::device::sync::{RootSources, SourceEntry, SourceError, Sources as _};
use crate::domain::device::{
    delivery_token, DesiredItem, DeviceItem, Hold, OpKind, PlaylistOpKind, PlaylistState,
    SourceHash, SourceKind, ADOPTED_TOKEN,
};
use crate::domain::relpath::canonical_key;
use crate::domain::relpath::RelPath;

/// 報告（`/report`・`/plans/{id}/abandon`）の本文の上限
pub const REPORT_BODY_LIMIT: usize = 64 * 1024 * 1024;

/// 進捗（`/plans/{id}/progress`）の本文の上限
pub const PROGRESS_BODY_LIMIT: usize = 4 * 1024;

/// Bearer で確定した端末。ハンドラは `Extension<AgentDevice>` で受け取る
#[derive(Debug, Clone)]
pub struct AgentDevice {
    pub id: i64,
    pub uuid: String,
    pub name: String,
}

/// `/api/agent/*`（pair を除く）の Router。`guard` を route_layer で載せる
pub fn router(state: AppState) -> Router<AppState> {
    Router::new()
        .route("/manifest", get(manifest))
        .route("/files/{track_id}", get(file))
        .route("/catalog", get(catalog))
        .route("/rip-settings", get(rip_settings))
        .route("/artwork/{hash}", get(artwork))
        .route("/plans", post(confirm))
        .route("/plans/open", get(open_plan))
        .route(
            "/plans/{id}/abandon",
            post(abandon).layer(DefaultBodyLimit::max(REPORT_BODY_LIMIT)),
        )
        .route(
            "/plans/{id}/progress",
            post(progress).layer(DefaultBodyLimit::max(PROGRESS_BODY_LIMIT)),
        )
        .route(
            "/report",
            post(report).layer(DefaultBodyLimit::max(REPORT_BODY_LIMIT)),
        )
        .route(
            "/adopt",
            post(adopt_state).layer(DefaultBodyLimit::max(REPORT_BODY_LIMIT)),
        )
        // Mac の取り込みの受け口（計画 5）
        .route("/library/audio", post(agent_rips::library_audio))
        .route("/rips", post(agent_rips::begin))
        .route("/rips/status", post(agent_rips::status_batch))
        .route("/rips/{rip_id}", get(agent_rips::status_one))
        .route(
            "/rips/{rip_id}/g/{generation}/files/{name}",
            put(agent_rips::chunk).layer(DefaultBodyLimit::max(super::upload::CHUNK_LIMIT)),
        )
        .route(
            "/rips/{rip_id}/publish",
            post(agent_rips::publish).layer(DefaultBodyLimit::max(agent_rips::PUBLISH_BODY_LIMIT)),
        )
        .route("/rips/{rip_id}/draft", put(agent_rips::draft))
        .fallback(not_found)
        .route_layer(middleware::from_fn_with_state(state, guard))
}

/// ロックモード（パスワード未設定）なら 503。pair を含むエージェントの全経路で使う
fn locked(state: &AppState) -> Option<Response> {
    (state.auth.mode == auth::Mode::Locked)
        .then(|| error_response(StatusCode::SERVICE_UNAVAILABLE, "locked"))
}

/// `pair` だけに載せる層。pair は Bearer を要らないが、ロックモードでは閉じる
pub async fn locked_guard(State(state): State<AppState>, req: Request, next: Next) -> Response {
    if let Some(r) = locked(&state) {
        return r;
    }
    next.run(req).await
}

/// `/api/agent/*`（pair を除く）の認証。`Authorization: Bearer <selector>.<secret>` だけを見る。
/// セッション Cookie・CSRF・trusted_cidrs は見ない
pub async fn guard(State(state): State<AppState>, mut req: Request, next: Next) -> Response {
    if let Some(r) = locked(&state) {
        return r;
    }
    let Some(text) = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(str::trim)
    else {
        return unauthorized();
    };
    let Some((selector, secret)) =
        credential::split(text, TOKEN_SELECTOR_BYTES, TOKEN_SECRET_BYTES)
    else {
        return unauthorized();
    };
    let found = match state
        .db
        .read(move |c| dbdev::agent_by_selector(c, &selector))
        .await
    {
        Ok(f) => f,
        Err(e) => return ApiError::from(e).into_response(),
    };
    let Some(a) = found else {
        return unauthorized();
    };
    if !credential::ct_eq(
        credential::token_hash(&secret).as_bytes(),
        a.secret_hash.as_bytes(),
    ) {
        tracing::warn!(
            device_id = a.device_id,
            "エージェントのトークンが一致しない"
        );
        return unauthorized();
    }
    req.extensions_mut().insert(AgentDevice {
        id: a.device_id,
        uuid: a.uuid,
        name: a.name,
    });
    next.run(req).await
}

fn unauthorized() -> Response {
    let mut r = error_response(StatusCode::UNAUTHORIZED, "unauthenticated");
    r.headers_mut()
        .insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
    r
}

async fn not_found() -> Response {
    error_response(StatusCode::NOT_FOUND, "not_found")
}

pub(crate) fn to_proto_op(k: OpKind) -> agent_proto::OpKind {
    match k {
        OpKind::Delete => agent_proto::OpKind::Delete,
        OpKind::Move => agent_proto::OpKind::Move,
        OpKind::UpdateMove => agent_proto::OpKind::UpdateMove,
        OpKind::Update => agent_proto::OpKind::Update,
        OpKind::Add => agent_proto::OpKind::Add,
    }
}

pub(crate) fn to_proto_pl_op(k: PlaylistOpKind) -> agent_proto::PlaylistOpKind {
    match k {
        PlaylistOpKind::Add => agent_proto::PlaylistOpKind::Add,
        PlaylistOpKind::Update => agent_proto::PlaylistOpKind::Update,
        PlaylistOpKind::Delete => agent_proto::PlaylistOpKind::Delete,
    }
}

/// `GET /api/agent/manifest`: 端末の desired・プレイリスト・差分（UI の差分と同じスナップショットから作る）
async fn manifest(
    State(state): State<AppState>,
    Extension(dev): Extension<AgentDevice>,
) -> Result<Response, ApiError> {
    let snap = state.db.device_snapshot().await?;
    let Some(d) = snap.get(dev.id) else {
        return Ok(error_response(StatusCode::NOT_FOUND, "not_found"));
    };
    let id = dev.id;
    let evals = state
        .db
        .read(move |c| dbdev::smart_evaluations(c, id))
        .await?;
    let pending =
        state.reeval_pending() && devices::waits_for_reevaluation(d.device.selection, &evals);
    let c = &d.computed;
    // agent のプレイリストの中身は `[[track_id, path], …]` の JSON（render_playlist）。id だけを並べる
    let playlists = c
        .playlists
        .iter()
        .map(|p| {
            let entries: Vec<(i64, String)> = serde_json::from_slice(&p.body)
                .map_err(|e| ApiError::Internal(format!("プレイリストの中身を読めない: {e}")))?;
            Ok(ManifestPlaylist {
                playlist_id: p.playlist_id,
                name: p.name.clone(),
                token: p.token.clone(),
                tracks: entries.into_iter().map(|(id, _)| id).collect(),
            })
        })
        .collect::<Result<Vec<_>, ApiError>>()?;
    let body = ManifestResponse {
        device_uuid: d.device.uuid.clone(),
        device_name: d.device.name.clone(),
        generation: c.generation,
        plan_token: c.plan_token.clone(),
        pending_reevaluation: pending,
        items: c
            .desired
            .iter()
            .map(|x| ManifestItem {
                track_id: x.track_id,
                dest_path: x.dest_path.clone(),
                token: x.token.clone(),
                size: x.size,
                sha256: x.sha256.clone(),
                rel_path: x.rel_path.clone(),
                source: x.source.kind.as_str().to_owned(),
            })
            .collect(),
        playlists,
        diff: DiffView {
            items: c
                .diff
                .items
                .iter()
                .map(|o| ItemOp {
                    op: to_proto_op(o.kind),
                    track_id: o.track_id,
                    from: o.from.clone(),
                    to: o.to.clone(),
                    token: o.token.clone(),
                    size: o.size,
                    sha256: o.sha256.clone(),
                })
                .collect(),
            held: c
                .diff
                .held
                .iter()
                .map(|h| Held {
                    track_id: h.track_id,
                    reason: h.hold.reason().to_owned(),
                    waiting: matches!(h.hold, Hold::Wait(_)),
                    has_copy: h.has_copy,
                })
                .collect(),
            playlists: c
                .diff
                .playlists
                .iter()
                .map(|p| PlaylistOp {
                    op: to_proto_pl_op(p.kind),
                    playlist_id: p.playlist_id,
                    from: p.from.clone(),
                    to: p.to.clone(),
                    token: p.token.clone(),
                })
                .collect(),
            playlist_errors: c
                .diff
                .playlist_errors
                .iter()
                .map(|(id, r)| PlaylistError {
                    playlist_id: *id,
                    reason: (*r).to_owned(),
                })
                .collect(),
        },
    };
    devices::enqueue_hashes(&state, &snap).await?;
    Ok(Json(body).into_response())
}

/// `If-Match` の値から配信トークン（`"<64 桁の小文字 16 進>"` の中身）を取り出す。
/// 弱い ETag・`*`・並記・それ以外の形は None（412）
fn strong_token(v: &str) -> Option<&str> {
    let inner = v.trim().strip_prefix('"')?.strip_suffix('"')?;
    (inner.len() == 64
        && inner
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)))
    .then_some(inner)
}

fn precondition_failed() -> Response {
    error_response(StatusCode::PRECONDITION_FAILED, "precondition_failed")
}

/// 端末の desired から曲を引き、記録したハッシュと合わせた結果
enum Resolved {
    Found(Box<DesiredItem>, SourceHash),
    /// 端末の desired に無い（別端末の曲もここ）
    NotDesired,
    /// ハッシュの行が無い・送る元の意味が変わった
    NoHash,
}

async fn resolve_source(
    state: &AppState,
    device_id: i64,
    track_id: i64,
    fresh: bool,
) -> Result<Resolved, ApiError> {
    let snap = if fresh {
        state.db.device_snapshot().await?
    } else {
        state.db.device_snapshot_for_display().await?
    };
    let Some(item) = snap
        .get(device_id)
        .and_then(|d| d.computed.desired.iter().find(|x| x.track_id == track_id))
        .cloned()
    else {
        return Ok(Resolved::NotDesired);
    };
    let kind = item.source.kind;
    let hash = state
        .db
        .read(move |c| dbdev::source_hash(c, track_id, kind))
        .await?;
    Ok(match hash {
        Some(h) if h.semantic == item.source.semantic => Resolved::Found(Box::new(item), h),
        _ => Resolved::NoHash,
    })
}

/// `GET /api/agent/files/{track_id}`: 配信トークンを強い `If-Match` で確かめてから、送る元を Range 対応で返す。
/// 送る元は開いた FD の identity を `source_hashes` と照合する（違えば行を忘れて 412 `source_changed`）
async fn file(
    State(state): State<AppState>,
    Extension(dev): Extension<AgentDevice>,
    Path(track_id): Path<i64>,
    method: Method,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let (Some(library), Some(derived)) = (state.library.clone(), state.derived.clone()) else {
        return Ok(error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            "files_unavailable",
        ));
    };
    let mut if_match = headers.get_all(header::IF_MATCH).iter();
    let Some(first) = if_match.next() else {
        return Ok(error_response(
            StatusCode::PRECONDITION_REQUIRED,
            "if_match_required",
        ));
    };
    if if_match.next().is_some() {
        return Ok(precondition_failed());
    }
    let Some(wanted) = first
        .to_str()
        .ok()
        .and_then(strong_token)
        .map(str::to_owned)
    else {
        return Ok(precondition_failed());
    };

    // 表示用のスナップショット（最大 2 秒古い）で引き、外れたときだけ最新で引き直す。
    // 最新の manifest の直後なら表示用で当たる。古さで 404 / 412 を返さないために引き直す
    let mut resolved = resolve_source(&state, dev.id, track_id, false).await?;
    if !matches!(resolved, Resolved::Found(..)) {
        resolved = resolve_source(&state, dev.id, track_id, true).await?;
    }
    let (item, hash) = match resolved {
        Resolved::Found(item, hash) => (item, hash),
        Resolved::NotDesired => return Ok(error_response(StatusCode::NOT_FOUND, "not_found")),
        Resolved::NoHash => return Ok(precondition_failed()),
    };
    let kind = item.source.kind;
    let token = delivery_token(&hash.semantic, &hash.sha256);
    if !credential::ct_eq(wanted.as_bytes(), token.as_bytes()) {
        return Ok(precondition_failed());
    }

    let rel_path = RelPath::parse(&item.source.root_rel_path)
        .map_err(|e| ApiError::Internal(format!("送る元のパスが不正（{e}）")))?;
    let size = hash.size;
    let entry = SourceEntry {
        kind,
        rel_path,
        hash,
    };
    let opened = tokio::task::spawn_blocking(move || {
        RootSources::new(library, derived, HashMap::from([(track_id, entry)])).open(track_id)
    })
    .await
    .map_err(|e| ApiError::Internal(format!("open タスクが異常終了: {e}")))?;
    let file = match opened {
        Ok(f) => f,
        Err(e @ (SourceError::Changed | SourceError::Missing)) => {
            tracing::warn!(device_id = dev.id, track_id, error = %e, "送る元が配信トークンの時点から変わった");
            state
                .db
                .write(move |c| dbdev::forget_source_hash(c, track_id, kind))
                .await?;
            return Ok(error_response(
                StatusCode::PRECONDITION_FAILED,
                "source_changed",
            ));
        }
        Err(SourceError::Other(e)) => return Err(ApiError::Internal(e)),
    };

    let range = match parse_range(
        headers.get(header::RANGE).and_then(|v| v.to_str().ok()),
        size,
    ) {
        Ok(r) => r,
        Err(Unsatisfiable) => return range_not_satisfiable(size),
    };
    let etag = HeaderValue::from_str(&format!("\"{token}\""))
        .map_err(|e| ApiError::Internal(e.to_string()))?;
    ranged_body(
        file,
        size,
        range,
        etag,
        "application/octet-stream",
        method == Method::HEAD,
    )
}

fn conflict(code: &'static str, msg: &str) -> Response {
    error_response_with_message(StatusCode::CONFLICT, code, msg)
}

fn plan_unreadable() -> Response {
    conflict(
        "plan_unreadable",
        "計画を読めない。破棄してから差分を取り直してください",
    )
}

fn plan_closed() -> Response {
    conflict("plan_closed", "計画は既に閉じている")
}

/// 保存した計画をエージェントへ返す形にする
fn to_proto_plan(plan_id: i64, p: &StoredPlan) -> Plan {
    Plan {
        plan_id,
        generation: p.generation,
        plan_token: p.plan_token.clone(),
        items: p
            .items
            .iter()
            .map(|i| agent_proto::PlanItem {
                op_id: i.op_id.clone(),
                op: to_proto_op(i.op),
                track_id: i.track_id,
                from: i.from.clone(),
                to: i.to.clone(),
                token: i.token.clone(),
                size: i.size,
                sha256: i.sha256.clone(),
            })
            .collect(),
        playlists: p
            .playlists
            .iter()
            .map(|x| agent_proto::PlanPlaylist {
                op_id: x.op_id.clone(),
                op: to_proto_pl_op(x.op),
                playlist_id: x.playlist_id,
                from: x.from.clone(),
                to: x.to.clone(),
                token: x.token.clone(),
            })
            .collect(),
    }
}

enum ConfirmResult {
    Created(Plan),
    Existing(Plan),
    OpenPlanExists,
    Mismatch(String),
    NotFound,
    Unreadable,
}

/// `POST /api/agent/plans`: 計画を確定する（ジョブは投入しない。実行はエージェント）
async fn confirm(
    State(state): State<AppState>,
    Extension(dev): Extension<AgentDevice>,
    body: Result<Json<ConfirmRequest>, JsonRejection>,
) -> Result<Response, ApiError> {
    let Ok(Json(body)) = body else {
        return Ok(bad_request("本文が不正"));
    };
    let id = dev.id;
    if state.reeval_pending() {
        let (device, evals) = state
            .db
            .read(move |c| Ok((dbdev::get(c, id)?, dbdev::smart_evaluations(c, id)?)))
            .await?;
        let Some(device) = device else {
            return Ok(error_response(StatusCode::NOT_FOUND, "not_found"));
        };
        if devices::waits_for_reevaluation(device.selection, &evals) {
            return Ok(conflict(
                "pending_reevaluation",
                "スマートプレイリストの再評価が終わるまで待ってください",
            ));
        }
    }
    let token = body.plan_token;
    let res = state
        .db
        .write(move |c| {
            let tx = c.transaction()?;
            let r = match dbdev::confirm_plan(&tx, id, &token, now_epoch()) {
                Ok(Confirm::Created(o)) => ConfirmResult::Created(to_proto_plan(o.id, &o.plan)),
                Ok(Confirm::Existing(o)) => ConfirmResult::Existing(to_proto_plan(o.id, &o.plan)),
                Ok(Confirm::OpenPlanExists(_)) => ConfirmResult::OpenPlanExists,
                Ok(Confirm::Mismatch { plan_token }) => ConfirmResult::Mismatch(plan_token),
                Ok(Confirm::NotFound) => ConfirmResult::NotFound,
                Err(DbError::Internal(msg)) => {
                    tracing::warn!(device_id = id, error = %msg, "計画を確定できない");
                    ConfirmResult::Unreadable
                }
                Err(e) => return Err(e),
            };
            tx.commit()?;
            Ok(r)
        })
        .await?;
    Ok(match res {
        ConfirmResult::Created(p) => (StatusCode::CREATED, Json(p)).into_response(),
        ConfirmResult::Existing(p) => Json(p).into_response(),
        ConfirmResult::OpenPlanExists => conflict(
            "open_plan_exists",
            "別の計画が途中にある。再開するか破棄してから",
        ),
        ConfirmResult::Mismatch(plan_token) => (
            StatusCode::CONFLICT,
            Json(serde_json::json!({
                "error": "plan_changed",
                "message": "計画が変わった。差分を取り直してください",
                "plan_token": plan_token,
            })),
        )
            .into_response(),
        ConfirmResult::NotFound => error_response(StatusCode::NOT_FOUND, "not_found"),
        ConfirmResult::Unreadable => plan_unreadable(),
    })
}

/// `GET /api/agent/catalog`: ライブラリの目録。ETag は albums の JSON の sha256
/// （`generated_at` は含めない。変わらない目録に 304 を返すため）
async fn catalog(
    State(state): State<AppState>,
    Extension(_dev): Extension<AgentDevice>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    use sha2::{Digest, Sha256};
    let albums = state.db.read(crate::db::catalog::catalog).await?;
    let albums_json = serde_json::to_vec(&albums).map_err(|e| ApiError::Internal(e.to_string()))?;
    let hex: String = Sha256::digest(&albums_json)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let etag = format!("\"{hex}\"");
    let mut res = if headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.split(',').any(|t| t.trim() == etag))
    {
        StatusCode::NOT_MODIFIED.into_response()
    } else {
        Json(CatalogResponse {
            generated_at: now_epoch(),
            albums,
        })
        .into_response()
    };
    if let Ok(v) = HeaderValue::from_str(&etag) {
        res.headers_mut().insert(header::ETAG, v);
    }
    Ok(res)
}

/// `GET /api/agent/rip-settings`: Mac での吸い出しに使う設定（エンコードの圧縮レベルと再読み取りの回数）
async fn rip_settings(
    State(state): State<AppState>,
    Extension(_dev): Extension<AgentDevice>,
) -> Json<agent_proto::RipSettings> {
    Json(agent_proto::RipSettings {
        flac_compression: state.config.encode.flac_compression,
        retry_on_mismatch: state.config.rip.retry_on_mismatch,
        trash_retention_days: state.config.gc.retention_days,
    })
}

/// `GET /api/agent/artwork/{hash}`: 256px のサムネイルだけ返す（原画像は返さない）
async fn artwork(
    State(state): State<AppState>,
    Extension(_dev): Extension<AgentDevice>,
    Path(hash): Path<String>,
) -> Result<Response, ApiError> {
    if hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Ok(error_response(StatusCode::BAD_REQUEST, "bad_request"));
    }
    let Some(store) = state.artwork.clone() else {
        return Ok(error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            "artwork_unavailable",
        ));
    };
    let mut sha = [0u8; 32];
    for (i, b) in sha.iter_mut().enumerate() {
        *b = u8::from_str_radix(&hash[i * 2..i * 2 + 2], 16)
            .map_err(|e| ApiError::Internal(e.to_string()))?;
    }
    let bytes = match tokio::fs::read(store.thumb_path(&sha, 256)).await {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(error_response(StatusCode::NOT_FOUND, "not_found"));
        }
        Err(e) => return Err(ApiError::Internal(e.to_string())),
    };
    let mut res = (StatusCode::OK, bytes).into_response();
    let h = res.headers_mut();
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static("image/webp"));
    h.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("public, max-age=31536000, immutable"),
    );
    Ok(res)
}

/// `GET /api/agent/plans/open`: 端末の open な計画（再開用）
async fn open_plan(
    State(state): State<AppState>,
    Extension(dev): Extension<AgentDevice>,
) -> Result<Response, ApiError> {
    let id = dev.id;
    let res = state.db.read(move |c| dbdev::open_plan(c, id)).await;
    Ok(match res {
        Ok(Some(o)) => Json(to_proto_plan(o.id, &o.plan)).into_response(),
        Ok(None) => {
            error_response_with_message(StatusCode::NOT_FOUND, "no_open_plan", "途中の計画が無い")
        }
        Err(DbError::Internal(msg)) => {
            tracing::warn!(device_id = id, error = %msg, "計画を読めない");
            plan_unreadable()
        }
        Err(e) => return Err(e.into()),
    })
}

/// `POST /api/agent/plans/{id}/abandon`: 端末の実状態を反映して計画を破棄する
async fn abandon(
    State(state): State<AppState>,
    Extension(dev): Extension<AgentDevice>,
    Path(plan_id): Path<i64>,
    body: Result<Json<AbandonRequest>, JsonRejection>,
) -> Result<Response, ApiError> {
    let Ok(Json(body)) = body else {
        return Ok(bad_request("本文が不正"));
    };
    if body.report.plan_id != plan_id {
        return Ok(bad_request("パスと本文の計画が違う"));
    }
    if body.pending_ops.saturating_add(body.pending_batches) > 0 {
        return Ok(conflict(
            "pending_work",
            "端末に未完了の操作が残っている。完了させてから破棄してください",
        ));
    }
    finish(&state, &dev, body.report, PlanEnd::Abandoned).await
}

/// `POST /api/agent/report`: 計画の完了を報告する（端末の実状態を反映して計画を閉じる）
async fn report(
    State(state): State<AppState>,
    Extension(dev): Extension<AgentDevice>,
    body: Result<Json<ReportRequest>, JsonRejection>,
) -> Result<Response, ApiError> {
    let Ok(Json(body)) = body else {
        return Ok(bad_request("本文が不正"));
    };
    finish(&state, &dev, body, PlanEnd::Completed).await
}

/// 端末の進捗を消し、消えていれば `progress: null` を SSE に流す
pub fn clear_progress(state: &AppState, device_id: i64) {
    publish_cleared(state, device_id, state.sync_progress.clear(device_id));
}

/// 保持しているのがその計画の進捗のときだけ消す
fn clear_progress_of(state: &AppState, device_id: i64, plan_id: i64) {
    publish_cleared(
        state,
        device_id,
        state.sync_progress.clear_plan(device_id, plan_id),
    );
}

fn publish_cleared(state: &AppState, device_id: i64, cleared: bool) {
    if cleared {
        state
            .jobs
            .publish(crate::jobs::Event::DeviceProgress(DeviceProgressEvent {
                device_id,
                progress: None,
            }));
    }
}

enum ProgressCheck {
    Ok,
    NoPlan,
    Closed,
    GenerationMismatch,
}

/// `POST /api/agent/plans/{id}/progress`: 同期の進捗を受ける（メモリだけに置く。DB は読むだけ）。
/// 受け取れたら 204。計画が無い・閉じた・別の端末のものは 404、世代が違えば 409。
/// エージェントはどちらでも送るのを止める
async fn progress(
    State(state): State<AppState>,
    Extension(dev): Extension<AgentDevice>,
    Path(plan_id): Path<i64>,
    body: Result<Json<ProgressRequest>, JsonRejection>,
) -> Result<Response, ApiError> {
    let Ok(Json(req)) = body else {
        return Ok(invalid_progress("本文が不正"));
    };
    if req.done > req.total {
        return Ok(invalid_progress("done が total を超えている"));
    }
    if req.bytes_done > req.bytes_total {
        return Ok(invalid_progress("bytes_done が bytes_total を超えている"));
    }
    if req
        .current
        .as_ref()
        .is_some_and(|c| c.len() > PROGRESS_CURRENT_MAX)
    {
        return Ok(invalid_progress("current が長すぎる"));
    }
    let device_id = dev.id;
    let generation = req.generation;
    let check = state
        .db
        .read(move |c| {
            let Some(row) = dbdev::plan_row(c, plan_id)? else {
                return Ok(ProgressCheck::NoPlan);
            };
            if row.device_id != device_id {
                return Ok(ProgressCheck::NoPlan);
            }
            if row.state != "open" || dbdev::open_plan_id(c, device_id)? != Some(plan_id) {
                return Ok(ProgressCheck::Closed);
            }
            let Some(device) = dbdev::get(c, device_id)? else {
                return Ok(ProgressCheck::NoPlan);
            };
            Ok(if device.generation == generation {
                ProgressCheck::Ok
            } else {
                ProgressCheck::GenerationMismatch
            })
        })
        .await?;
    match check {
        ProgressCheck::Ok => {
            let now = now_epoch();
            state.sync_progress.put(device_id, plan_id, req, now);
            state
                .jobs
                .publish(crate::jobs::Event::DeviceProgress(DeviceProgressEvent {
                    device_id,
                    progress: state.sync_progress.view(device_id, now),
                }));
            // 検査と put の間に計画が閉じていたら、閉じた側の消去を追い越している。
            // 公開の後で確かめ直し、閉じていれば消して null を流す（UI が最後に見るのは null）
            let still = state
                .db
                .read(move |c| dbdev::open_plan_id(c, device_id))
                .await?;
            // 消したときだけ null を流す。新しい計画の進捗が既に入っていれば残し、それを消す null も流さない
            publish_cleared(
                &state,
                device_id,
                state
                    .sync_progress
                    .clear_if_closed(device_id, plan_id, still),
            );
            Ok(StatusCode::NO_CONTENT.into_response())
        }
        ProgressCheck::NoPlan | ProgressCheck::Closed => {
            clear_progress_of(&state, device_id, plan_id);
            Ok(error_response_with_message(
                StatusCode::NOT_FOUND,
                "no_plan",
                "開いている計画が無い",
            ))
        }
        ProgressCheck::GenerationMismatch => Ok(conflict(
            "generation_mismatch",
            "端末の世代が変わった。差分を取り直してください",
        )),
    }
}

fn invalid_progress(msg: &str) -> Response {
    error_response_with_message(StatusCode::BAD_REQUEST, "invalid", msg)
}

enum Finish {
    Done {
        tracks: usize,
        errors: usize,
    },
    /// 同じ報告の再送（既に反映済み）
    Resent,
    NoPlan,
    Closed,
    GenerationMismatch,
    Unreadable,
    Invalid(Vec<String>),
}

/// 報告と破棄の共通部分。検証・反映・終端を 1 つの書き込みトランザクションで行う
async fn finish(
    state: &AppState,
    dev: &AgentDevice,
    req: ReportRequest,
    end: PlanEnd,
) -> Result<Response, ApiError> {
    let digest = report::digest(&req);
    let device_id = dev.id;
    let plan_id = req.plan_id;
    let res = state
        .db
        .write(move |c| {
            let tx = c.transaction()?;
            let Some(row) = dbdev::plan_row(&tx, req.plan_id)? else {
                return Ok(Finish::NoPlan);
            };
            if row.device_id != device_id {
                return Ok(Finish::NoPlan);
            }
            if row.state != "open" {
                let resent = end == PlanEnd::Completed
                    && row.state == "completed"
                    && row.report_digest.as_deref() == Some(digest.as_str());
                return Ok(if resent {
                    Finish::Resent
                } else {
                    Finish::Closed
                });
            }
            if dbdev::open_plan_id(&tx, device_id)? != Some(req.plan_id) {
                return Ok(Finish::Closed);
            }
            let Some(device) = dbdev::get(&tx, device_id)? else {
                return Ok(Finish::NoPlan);
            };
            if device.generation != req.generation {
                return Ok(Finish::GenerationMismatch);
            }
            let plan = match serde_json::from_str::<StoredPlan>(&row.plan_json) {
                Ok(p) => p,
                Err(e) => {
                    tracing::warn!(device_id, plan_id = row.id, error = %e, "計画を読めない");
                    return Ok(Finish::Unreadable);
                }
            };
            let Some(computed) = dbdev::compute_within(&tx, device_id)? else {
                return Ok(Finish::NoPlan);
            };
            let current = dbdev::items(&tx, device_id)?;
            let current_playlists = dbdev::playlist_states(&tx, device_id)?;
            let basis = report::Basis {
                desired: &computed.desired,
                desired_playlists: &computed.playlists,
                current: &current,
                current_playlists: &current_playlists,
                plan: &plan,
            };
            let accepted = match report::validate(&req, &basis) {
                Ok(a) => a,
                Err(reasons) => return Ok(Finish::Invalid(reasons)),
            };
            let now = now_epoch();
            let completed = end == PlanEnd::Completed;
            dbdev::apply_device_state(
                &tx,
                device_id,
                &accepted.items,
                &accepted.playlists,
                Some(&accepted.errors),
                completed,
                now,
            )?;
            let d = completed.then_some(digest.as_str());
            if !dbdev::close_plan(&tx, req.plan_id, end, d, now)? {
                // 巻き戻す（tx を commit せずに落とす）
                return Ok(Finish::Closed);
            }
            tx.commit()?;
            Ok(Finish::Done {
                tracks: accepted.items.len(),
                errors: accepted.errors.len(),
            })
        })
        .await?;
    Ok(match res {
        Finish::Done { tracks, errors } => {
            clear_progress_of(state, device_id, plan_id);
            match end {
                PlanEnd::Completed => {
                    tracing::info!(device_id, tracks, errors, "エージェントの報告を反映した")
                }
                PlanEnd::Abandoned => tracing::info!(
                    device_id,
                    tracks,
                    errors,
                    "エージェントの計画の破棄を反映した"
                ),
            }
            Json(serde_json::json!({})).into_response()
        }
        Finish::Resent => {
            clear_progress_of(state, device_id, plan_id);
            Json(serde_json::json!({})).into_response()
        }
        Finish::NoPlan => {
            error_response_with_message(StatusCode::NOT_FOUND, "no_plan", "計画が無い")
        }
        Finish::Closed => {
            clear_progress_of(state, device_id, plan_id);
            plan_closed()
        }
        Finish::GenerationMismatch => conflict(
            "generation_mismatch",
            "端末の世代が変わった。差分を取り直してください",
        ),
        Finish::Unreadable => plan_unreadable(),
        Finish::Invalid(reasons) => error_response_with_message(
            StatusCode::BAD_REQUEST,
            "invalid_report",
            reasons.join("; "),
        ),
    })
}

fn bad_request(msg: impl Into<String>) -> Response {
    error_response_with_message(StatusCode::BAD_REQUEST, "bad_request", msg)
}

fn invalid_code() -> Response {
    error_response(StatusCode::UNAUTHORIZED, "invalid_code")
}

enum Paired {
    Done(Box<dbdev::Device>, Option<AdoptSwap>),
    NotAdoptable,
    Invalid,
}

/// `POST /api/agent/pair`: ワンタイムコードを消費してトークンを返す。`adopt_uuid` があれば、同じ
/// トランザクションで行の uuid を前の登録の uuid へ差し替える（P5-8）
pub async fn pair(
    State(state): State<AppState>,
    body: Result<Json<PairRequest>, JsonRejection>,
) -> Result<Response, ApiError> {
    let Ok(Json(body)) = body else {
        return Ok(bad_request("本文が不正"));
    };
    // 形の不正はコードに触る（試行を数える）前に断る
    if body
        .adopt_uuid
        .as_deref()
        .is_some_and(|u| !adopt::is_device_uuid(u))
    {
        return Ok(bad_request("adopt_uuid の形が不正"));
    }
    let adopt_uuid = body.adopt_uuid;
    let Some((selector, secret)) =
        credential::split(body.code.trim(), PAIR_SELECTOR_BYTES, PAIR_SECRET_BYTES)
    else {
        return Ok(invalid_code());
    };
    let now = now_epoch();
    let sel = selector.clone();
    let reserved = state
        .db
        .write(move |c| dbdev::reserve_pair_attempt(c, &sel, now))
        .await?;
    let PairReserve::Reserved {
        device_id,
        code_hash,
    } = reserved
    else {
        return Ok(invalid_code());
    };
    let h = code_hash.clone();
    let ok = tokio::task::spawn_blocking(move || verify_bytes(&secret, &h))
        .await
        .map_err(DbError::from)?;
    if !ok {
        let sel = selector.clone();
        state
            .db
            .write(move |c| dbdev::fail_pair_attempt(c, device_id, &sel))
            .await?;
        tracing::warn!(device_id, "pair のコードが一致しない");
        return Ok(invalid_code());
    }
    let token = credential::issue(TOKEN_SELECTOR_BYTES, TOKEN_SECRET_BYTES)
        .map_err(|e| ApiError::Internal(e.to_string()))?;
    let token_secret = credential::base32_decode(&token.secret)
        .ok_or_else(|| ApiError::Internal("トークンを作れない".into()))?;
    let (th, tsel) = (
        credential::token_hash(&token_secret),
        token.selector.clone(),
    );
    let consumed = state
        .db
        .write(move |c| {
            let tx = c.transaction()?;
            let now = now_epoch();
            let mut swap = None;
            if let Some(u) = &adopt_uuid {
                let r = dbdev::adopt_swap_uuid(&tx, device_id, u, now)?;
                if r == AdoptSwap::NotAllowed {
                    // コードは消費せず、予約した試行の枠も返す（コードは正しかった）
                    dbdev::refund_pair_attempt(&tx, device_id, &selector, &code_hash)?;
                    tx.commit()?;
                    return Ok(Paired::NotAdoptable);
                }
                swap = Some(r);
            }
            if !dbdev::consume_pair_code(&tx, device_id, &selector, &code_hash, &tsel, &th, now)? {
                // 差し替えも巻き戻す（tx を commit せずに落とす）
                return Ok(Paired::Invalid);
            }
            let Some(d) = dbdev::get(&tx, device_id)? else {
                return Ok(Paired::Invalid);
            };
            tx.commit()?;
            Ok(Paired::Done(Box::new(d), swap))
        })
        .await?;
    let d = match consumed {
        Paired::Done(d, swap) => {
            if let Some(swap) = swap {
                tracing::info!(
                    device_id,
                    ?swap,
                    "pair で端末の uuid を前の登録へ差し替えた"
                );
            }
            d
        }
        Paired::NotAdoptable => {
            tracing::warn!(device_id, "pair の引き継ぎを断った（端末の状態が既にある）");
            return Ok(conflict(
                "not_adoptable",
                "この端末は既に同期の状態を持つか、前の登録が別の端末として残っている。引き継げない",
            ));
        }
        Paired::Invalid => return Ok(invalid_code()),
    };
    tracing::info!(device_id, "エージェントを pair した");
    Ok(Json(PairResponse {
        device_uuid: d.uuid,
        device_name: d.name,
        token: token.text(),
    })
    .into_response())
}

// ---------------------------------------------------------------- 引き継ぎ（P5-8）

/// 引き継ぎの本文を検証する（報告と同じ水準）。外れれば理由
fn validate_adopt(r: &AdoptRequest) -> Result<(), String> {
    if r.tracks.len() > report::MAX_TRACKS {
        return Err(format!(
            "曲の件数が上限（{}）を超えています",
            report::MAX_TRACKS
        ));
    }
    if r.playlists.len() > report::MAX_PLAYLISTS {
        return Err(format!(
            "プレイリストの件数が上限（{}）を超えています",
            report::MAX_PLAYLISTS
        ));
    }
    let mut ids = HashSet::new();
    let mut keys = HashSet::new();
    for t in &r.tracks {
        if !managed_path_ok(&t.path) {
            return Err(format!("曲 {} のパスが不正です（{}）", t.track_id, t.path));
        }
        if !managed_path_ok(&t.rel_path) {
            return Err(format!(
                "曲 {} の rel_path が不正です（{}）",
                t.track_id, t.rel_path
            ));
        }
        if SourceKind::parse(&t.source).is_none() {
            return Err(format!(
                "曲 {} の送る元の種類が不明です（{}）",
                t.track_id, t.source
            ));
        }
        // 空は中身を失った曲（STALE。次の差分で置き直す）にだけ許す。それ以外は小文字 16 進 64 桁
        let sha_ok = if t.sha256.is_empty() {
            t.stale
        } else {
            is_sha256_hex(&t.sha256)
        };
        if !sha_ok {
            return Err(format!("曲 {} の sha256 が不正です", t.track_id));
        }
        if i64::try_from(t.size).is_err() {
            return Err(format!(
                "曲 {} の大きさが不正です（{}）",
                t.track_id, t.size
            ));
        }
        if !ids.insert(t.track_id) {
            return Err(format!("曲 {} が重複しています", t.track_id));
        }
        if !keys.insert(canonical_key(&t.path)) {
            return Err(format!(
                "曲 {} のパスが他の曲と衝突しています（{}）",
                t.track_id, t.path
            ));
        }
    }
    let mut pl_ids = HashSet::new();
    for p in &r.playlists {
        if p.name.is_empty() {
            return Err(format!("プレイリスト {} の名前が空です", p.playlist_id));
        }
        if !pl_ids.insert(p.playlist_id) {
            return Err(format!("プレイリスト {} が重複しています", p.playlist_id));
        }
    }
    Ok(())
}

/// 小文字 16 進 64 桁（sha256 の表記）
fn is_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

enum Adopted {
    Done,
    OpenPlan,
    Reported,
    NotFound,
}

/// `POST /api/agent/adopt`: DB 全損後に、エージェントの state の id を今の行へ付け替え、付け替えた状態を
/// 端末のキャッシュへ直接書く（D-103 の 7 の置き換え。報告の検証は送る元のハッシュが無いと通らない）。
/// 冪等: 同じ入力は同じ結果になる
async fn adopt_state(
    State(state): State<AppState>,
    Extension(dev): Extension<AgentDevice>,
    body: Result<Json<AdoptRequest>, JsonRejection>,
) -> Result<Response, ApiError> {
    let Ok(Json(body)) = body else {
        return Ok(bad_request("本文が不正"));
    };
    if let Err(msg) = validate_adopt(&body) {
        return Ok(bad_request(msg));
    }
    let Some((tracks, playlists)) = state.db.read(dbdev::adopt_snapshot).await? else {
        return Ok(devices::library_busy());
    };
    let item_keys: Vec<(i64, &str)> = body
        .tracks
        .iter()
        .map(|t| (t.track_id, t.rel_path.as_str()))
        .collect();
    let pl_keys: Vec<(i64, &str)> = body
        .playlists
        .iter()
        .map(|p| (p.playlist_id, p.name.as_str()))
        .collect();
    let IdRemap {
        tracks: track_map,
        playlists: pl_map,
    } = adopt::remap_ids(&item_keys, &pl_keys, &tracks, &playlists);

    let items: Vec<DeviceItem> = body
        .tracks
        .iter()
        .filter_map(|t| {
            track_map.get(&t.track_id).map(|to| DeviceItem {
                track_id: *to,
                dest_path: t.path.clone(),
                token: if t.stale { STALE_TOKEN } else { ADOPTED_TOKEN }.to_owned(),
                size: t.size,
                sha256: t.sha256.clone(),
            })
        })
        .collect();
    let pls: Vec<PlaylistState> = body
        .playlists
        .iter()
        .filter_map(|p| {
            pl_map.get(&p.playlist_id).map(|to| PlaylistState {
                playlist_id: *to,
                dest_path: p.name.clone(),
                token: STALE_TOKEN.to_owned(),
            })
        })
        .collect();
    let marks: Vec<i64> = pls.iter().map(|p| p.playlist_id).collect();
    let (n_items, n_pls) = (items.len(), pls.len());
    let device_id = dev.id;
    let res = state
        .db
        .write(move |c| {
            let tx = c.transaction()?;
            let Some(d) = dbdev::get(&tx, device_id)? else {
                return Ok(Adopted::NotFound);
            };
            if dbdev::open_plan_id(&tx, device_id)?.is_some() {
                return Ok(Adopted::OpenPlan);
            }
            if d.last_synced_at.is_some() {
                return Ok(Adopted::Reported);
            }
            dbdev::apply_agent_adopt(&tx, device_id, &items, &pls, &marks)?;
            tx.commit()?;
            Ok(Adopted::Done)
        })
        .await?;
    match res {
        Adopted::Done => {}
        Adopted::OpenPlan => {
            return Ok(conflict(
                "open_plan",
                "途中の計画がある。破棄してから引き継いでください",
            ))
        }
        Adopted::Reported => {
            return Ok(conflict(
                "not_adoptable",
                "この端末は既に報告を受けている。引き継げない",
            ))
        }
        Adopted::NotFound => return Ok(error_response(StatusCode::NOT_FOUND, "not_found")),
    }
    tracing::info!(
        device_id,
        tracks = n_items,
        tracks_dropped = body.tracks.len() - n_items,
        playlists = n_pls,
        playlists_dropped = body.playlists.len() - n_pls,
        "エージェントの状態を引き継いだ"
    );
    Ok(Json(AdoptResponse {
        tracks: body
            .tracks
            .iter()
            .map(|t| IdMap {
                from: t.track_id,
                to: track_map.get(&t.track_id).copied(),
            })
            .collect(),
        playlists: body
            .playlists
            .iter()
            .map(|p| IdMap {
                from: p.playlist_id,
                to: pl_map.get(&p.playlist_id).copied(),
            })
            .collect(),
    })
    .into_response())
}
