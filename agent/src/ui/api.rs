//! ローカル画面の API のうち、目録・サムネイル・更新・Access のログイン。
//! どれも `guard` の内側（セッション Cookie と、POST は CSRF の検査を通ったもの）にある

use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::extract::{Path, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Serialize;

use super::{error, UiState};
use crate::access;
use crate::catalog::{self, RefreshSummary};
use crate::state::StateFile;
use crate::{Error, Result};

/// `cloudflared access login`（ブラウザでの認証を待つ）の上限
const LOGIN_TIMEOUT: Duration = Duration::from_secs(300);

const ARTWORK_CACHE_CONTROL: &str = "private, max-age=31536000, immutable";

#[derive(Serialize)]
struct CatalogBody {
    fetched_at: Option<i64>,
    albums: Vec<agent_proto::CatalogAlbum>,
    /// catalog.json を読めない（壊れている）。更新で取り直せる
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    unreadable: bool,
}

#[derive(Serialize)]
struct RefreshBody {
    changed: bool,
    albums: usize,
    thumbs_fetched: usize,
    thumbs_failed: usize,
    rip_settings: bool,
}

impl From<RefreshSummary> for RefreshBody {
    fn from(s: RefreshSummary) -> Self {
        Self {
            changed: s.changed,
            albums: s.albums,
            thumbs_fetched: s.thumbs_fetched,
            thumbs_failed: s.thumbs_failed,
            rip_settings: s.rip_settings_updated,
        }
    }
}

/// 呼び出しの結果。`NotPaired` は state.json に spindle の相手がいない
enum Outcome<T> {
    Done(T),
    NotPaired,
}

fn busy() -> Response {
    error(
        StatusCode::CONFLICT,
        "busy",
        Some("別の操作が進行中です".to_owned()),
    )
}

fn not_paired() -> Response {
    error(
        StatusCode::CONFLICT,
        "not_paired",
        Some("spindle と pair していません。spindle-agent pair を実行してください".to_owned()),
    )
}

fn finish<T: IntoResponse>(
    r: std::result::Result<Result<Outcome<T>>, tokio::task::JoinError>,
) -> Response {
    match r {
        Ok(Ok(Outcome::Done(v))) => v.into_response(),
        Ok(Ok(Outcome::NotPaired)) => not_paired(),
        Ok(Err(e)) => map_error(&e),
        Err(e) => error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            Some(e.to_string()),
        ),
    }
}

/// `Error` の文をそのまま画面に出す。トークンそのものは持たないが、cloudflared の stderr に
/// ログイン用の転送 URL（`token=` を含む）が載ることがある。`access.rs` で `token=<伏せ字>` に
/// 置き換えてあり、表示先も Cookie で守った本人の画面だけ
pub(crate) fn map_error(e: &Error) -> Response {
    match e {
        Error::AccessLogin { app } => (
            StatusCode::CONFLICT,
            Json(serde_json::json!({
                "error": "access_login",
                "app": app,
                "message": e.to_string(),
            })),
        )
            .into_response(),
        Error::AccessToolMissing { app, .. } => (
            StatusCode::CONFLICT,
            Json(serde_json::json!({
                "error": "access_login",
                "app": app,
                "tool_missing": true,
                "message": e.to_string(),
            })),
        )
            .into_response(),
        // Mac の取り込みの受け口の断り: 409（版・状態の食い違い）は画面が扱えるよう状態・code・文を
        // そのまま返す。それ以外（400・413・5xx など）は上流の失敗として 502 にし、code と文は渡す
        // （上流の 401 / 403 / 404 を画面のセッション切れ・経路なしと取り違えさせない）
        Error::Rip {
            status,
            code,
            message,
            ..
        } => {
            let st = if *status == 409 {
                StatusCode::CONFLICT
            } else {
                StatusCode::BAD_GATEWAY
            };
            error(
                st,
                code,
                Some(message.clone().unwrap_or_else(|| e.to_string())),
            )
        }
        Error::Server(_) | Error::Network(_) | Error::Stop(_) => {
            error(StatusCode::BAD_GATEWAY, "server", Some(e.to_string()))
        }
        _ => error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            Some(e.to_string()),
        ),
    }
}

/// `GET /api/local/catalog`: 手元の目録（無ければ `fetched_at: null`・空）
pub async fn catalog(State(s): State<Arc<UiState>>) -> Response {
    let res = tokio::task::spawn_blocking(move || -> Result<Outcome<Json<CatalogBody>>> {
        Ok(Outcome::Done(Json(match s.catalog.load() {
            Ok(Some(c)) => CatalogBody {
                fetched_at: Some(c.fetched_at),
                albums: c.catalog.albums,
                unreadable: false,
            },
            Ok(None) => CatalogBody {
                fetched_at: None,
                albums: Vec::new(),
                unreadable: false,
            },
            Err(Error::State(m)) => {
                eprintln!("警告: {m}");
                CatalogBody {
                    fetched_at: None,
                    albums: Vec::new(),
                    unreadable: true,
                }
            }
            Err(e) => return Err(e),
        })))
    })
    .await;
    finish(res)
}

/// `GET /api/local/artwork/{hash}`: サムネイル。64 桁の 16 進以外・無いものは 404
pub async fn artwork(State(s): State<Arc<UiState>>, Path(hash): Path<String>) -> Response {
    let Some(path) = s.catalog.thumb_path(&hash) else {
        return error(StatusCode::NOT_FOUND, "not_found", None);
    };
    let read = tokio::task::spawn_blocking(move || std::fs::read(path)).await;
    let read = match read {
        Ok(r) => r,
        Err(e) => {
            return error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal",
                Some(e.to_string()),
            )
        }
    };
    match read {
        // 名前が中身のハッシュなので変わらない
        Ok(bytes) => (
            [
                (header::CONTENT_TYPE, "image/webp"),
                (header::CACHE_CONTROL, ARTWORK_CACHE_CONTROL),
            ],
            bytes,
        )
            .into_response(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            error(StatusCode::NOT_FOUND, "not_found", None)
        }
        Err(e) => error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            Some(e.to_string()),
        ),
    }
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
}

/// `POST /api/local/catalog/refresh`: 目録と画像を取り直す。同時に 1 つまで
pub async fn refresh(State(s): State<Arc<UiState>>) -> Response {
    let Ok(guard) = s.refresh_lock.clone().try_lock_owned() else {
        return busy();
    };
    let s2 = s.clone();
    let res = tokio::task::spawn_blocking(move || -> Result<Outcome<Json<RefreshBody>>> {
        // 要求が取り消されて handler が落ちても、この仕事が終わるまで guard を持つ
        let _guard = guard;
        if StateFile::new(&s2.paths.state_dir).load()?.server.is_none() {
            return Ok(Outcome::NotPaired);
        }
        // 毎回作る（Access のトークンの控えを持ち越さない。ログイン直後の更新が新しいトークンを拾う）
        let server = (s2.server_factory)()?;
        let summary = catalog::refresh(&s2.catalog, &s2.settings, server.as_ref(), now())?;
        Ok(Outcome::Done(Json(summary.into())))
    })
    .await;
    finish(res)
}

/// `POST /api/local/access/login`: `cloudflared access login <app>`（ブラウザが開く）。成功したら 200
pub async fn access_login(State(s): State<Arc<UiState>>) -> Response {
    let Ok(guard) = s.login_lock.clone().try_lock_owned() else {
        return busy();
    };
    let res = tokio::task::spawn_blocking(move || -> Result<Outcome<Json<serde_json::Value>>> {
        let _guard = guard;
        let Some(info) = StateFile::new(&s.paths.state_dir).load()?.server else {
            return Ok(Outcome::NotPaired);
        };
        let url = reqwest::Url::parse(&info.url)
            .map_err(|e| Error::Stop(format!("保存された URL が不正です（{e}）")))?;
        let app = access::app_origin(&url);
        access::login(&s.cloudflared, &app, LOGIN_TIMEOUT)?;
        Ok(Outcome::Done(Json(serde_json::json!({ "ok": true }))))
    })
    .await;
    finish(res)
}
