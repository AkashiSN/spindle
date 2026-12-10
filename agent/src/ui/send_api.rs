//! ローカル画面の送信の API（待ち行列への積み・止める・続きから・進み具合・状態の問い合わせ・下書きの送り直し）。
//! どれも `guard` の内側（セッション Cookie と、POST は CSRF の検査を通ったもの）にある

use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::rejection::JsonRejection;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Deserialize;
use spindle_cd::time::now_epoch;

use super::api::map_error;
use super::{error, UiState};
use crate::rips::store::DiscId;
use crate::send::queue::SendError;
use crate::send::status::{refresh_status, send_draft, DraftSent, RefreshOutcome};

fn internal(msg: String) -> Response {
    error(StatusCode::INTERNAL_SERVER_ERROR, "internal", Some(msg))
}

fn bad_request(msg: String) -> Response {
    error(StatusCode::BAD_REQUEST, "bad_request", Some(msg))
}

fn accepted() -> Response {
    (StatusCode::ACCEPTED, Json(serde_json::json!({}))).into_response()
}

fn send_error(e: SendError) -> Response {
    let (status, code) = match e {
        SendError::NotDone => (StatusCode::CONFLICT, "not_done"),
        SendError::Busy => (StatusCode::CONFLICT, "busy"),
        SendError::AlreadyPlaced => (StatusCode::CONFLICT, "already_placed"),
        SendError::NotFound => (StatusCode::NOT_FOUND, "not_found"),
    };
    error(status, code, Some(e.to_string()))
}

async fn blocking(f: impl FnOnce() -> Response + Send + 'static) -> Response {
    match tokio::task::spawn_blocking(f).await {
        Ok(r) => r,
        Err(e) => internal(e.to_string()),
    }
}

#[derive(Deserialize)]
pub struct SendBody {
    ids: Vec<DiscId>,
    #[serde(default)]
    resend: bool,
}

/// `POST /api/local/send` → 202。1 枚でも送れない盤があれば何も積まずに 409（not_done / busy / already_placed）
pub async fn send(
    State(s): State<Arc<UiState>>,
    body: std::result::Result<Json<SendBody>, JsonRejection>,
) -> Response {
    let Json(body) = match body {
        Ok(b) => b,
        Err(e) => return bad_request(e.body_text()),
    };
    blocking(move || match s.send.enqueue(&body.ids, body.resend) {
        Ok(()) => accepted(),
        Err(e) => send_error(e),
    })
    .await
}

/// `POST /api/local/send/stop` → 202
pub async fn stop(State(s): State<Arc<UiState>>) -> Response {
    blocking(move || {
        s.send.stop();
        accepted()
    })
    .await
}

#[derive(Deserialize, Default)]
pub struct ResumeBody {
    #[serde(default)]
    ids: Option<Vec<DiscId>>,
}

/// 本文が空なら既定値、あれば JSON として読む
fn optional_json<T: serde::de::DeserializeOwned + Default>(
    b: &Bytes,
) -> std::result::Result<T, String> {
    if b.iter().all(u8::is_ascii_whitespace) {
        return Ok(T::default());
    }
    serde_json::from_slice(b).map_err(|e| e.to_string())
}

/// `POST /api/local/send/resume` `{ ids? }` → 202。`ids` が無ければ止まった待ち行列と止めた盤のすべて
pub async fn resume(State(s): State<Arc<UiState>>, body: Bytes) -> Response {
    let body: ResumeBody = match optional_json(&body) {
        Ok(b) => b,
        Err(m) => return bad_request(m),
    };
    blocking(move || match s.send.resume(body.ids.as_deref()) {
        Ok(()) => accepted(),
        Err(e) => send_error(e),
    })
    .await
}

/// `GET /api/local/send` → 待ち行列の進み具合
pub async fn view(State(s): State<Arc<UiState>>) -> Response {
    Json(s.send.view()).into_response()
}

#[derive(Deserialize, Default)]
pub struct RefreshBody {
    #[serde(default)]
    quiet: bool,
}

/// `POST /api/local/send/refresh` `{ quiet }` → 200 `{ updated, trashed }`。状態を反映できたら続けて、Library に揃った
/// 盤を確かめて削除待ちへ移す（`sweep` の誤りは警告だけで 200 のまま）。Access のログインが要るとき、`quiet` なら
/// 200 `{ access_login: true }`（画面を開いたときの黙った問い合わせ。`sweep` しない）、でなければ 409 access_login
pub async fn refresh(State(s): State<Arc<UiState>>, body: Bytes) -> Response {
    let body: RefreshBody = match optional_json(&body) {
        Ok(b) => b,
        Err(m) => return bad_request(m),
    };
    blocking(move || {
        let server = match (s.server_factory)() {
            Ok(v) => v,
            Err(e) => return map_error(&e),
        };
        let locks = s.send.locks();
        let outcome = refresh_status(&s.store, server.as_ref(), &locks, &s.events, now_epoch());
        match outcome {
            Ok(RefreshOutcome::Updated(n)) => {
                let trashed = match s.cleanup.sweep(
                    server.as_ref(),
                    &locks,
                    &|id| s.send.holds(id),
                    now_epoch(),
                ) {
                    Ok(out) => {
                        if let Some(e) = out.stopped {
                            eprintln!("警告: Library での確かめを打ち切りました（{e}）");
                        }
                        out.moved
                    }
                    Err(e) => {
                        eprintln!("警告: Library での確かめに失敗しました（{e}）");
                        0
                    }
                };
                Json(serde_json::json!({ "updated": n, "trashed": trashed })).into_response()
            }
            Ok(RefreshOutcome::AccessLogin(_)) if body.quiet => {
                Json(serde_json::json!({ "access_login": true })).into_response()
            }
            Ok(RefreshOutcome::AccessLogin(e)) => map_error(&e),
            Err(e) => map_error(&e),
        }
    })
    .await
}

/// `POST /api/local/discs/{id}/draft/send` → 200 `{ rev }` / 409 server_edited / not_pending / not_sent
pub async fn draft_send(State(s): State<Arc<UiState>>, Path(raw): Path<String>) -> Response {
    blocking(move || {
        let Some(id) = DiscId::parse(&raw).filter(|id| s.store.disc_dir(id).is_dir()) else {
            return error(StatusCode::NOT_FOUND, "not_found", None);
        };
        let res = (s.server_factory)()
            .and_then(|server| send_draft(&s.store, server.as_ref(), &s.send.locks(), &id));
        let conflict =
            |code: &str, msg: &str| error(StatusCode::CONFLICT, code, Some(msg.to_owned()));
        match res {
            Ok(DraftSent::Sent { rev }) => {
                s.events
                    .send(crate::rips::events::LocalEvent::SendChanged { id });
                Json(serde_json::json!({ "rev": rev })).into_response()
            }
            Ok(DraftSent::ServerEdited) => conflict(
                "server_edited",
                "サーバで編集済みのため、Mac の下書きでは上書きしません",
            ),
            Ok(DraftSent::NotPending) => conflict(
                "not_pending",
                "サーバで承認待ちではないため、下書きを送れません",
            ),
            Ok(DraftSent::NotSent) => conflict("not_sent", "まだサーバへ送っていない盤です"),
            Ok(DraftSent::Busy) => conflict(
                "busy",
                "この盤を送信中です。送り終えてから下書きを送ってください",
            ),
            Err(e) => map_error(&e),
        }
    })
    .await
}
