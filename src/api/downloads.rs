//! ライブラリのダウンロード（選んだ曲を指定の形式で zip にまとめる）の API。
//!
//! - `POST /api/downloads/preview { selection, format, bitrate?, cover? }`: selection を解決して固定し
//!   `selection_token` を返す。内訳（そのまま / 変換 / 非可逆からの再変換 / 見つからない）と
//!   見込みサイズ、上限を超えるかを返す。token は集合だけを固め、内訳は形式ごとに計算し直す
//! - `POST /api/downloads { selection_token, format, bitrate?, cover? }`: token の集合（消費しない）から
//!   見つからない曲を除き、上限を検査して `download` ジョブを入れる。202 `{job_id}`
//! - `GET /api/downloads`: 期限内のダウンロード（ジョブ）の一覧
//! - `GET /api/downloads/{job_id}/file`: できた zip を返す（Range 対応。nginx に溜めさせない
//!   `X-Accel-Buffering: no`）。未完了は 409 `not_ready`、期限切れ・無しは 404。最後のバイトまで
//!   送り出したら受け取り済みの印を置く。zip の名前は組の名前と形式（`<組> (MP3 320k).zip`）
//! - `DELETE /api/downloads/{job_id}`: 終わったダウンロードの行とファイルを消す（[`remove`]）
//!
//! `AppState::downloads` が無ければすべて 503

use std::collections::HashSet;
use std::sync::Arc;

use std::pin::Pin;
use std::task::{Context, Poll};

use axum::body::{Body, Bytes};
use axum::extract::rejection::JsonRejection;
use axum::extract::{Path, State};
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::{Deserialize, Serialize};

use crate::db::downloads::{self as dbdl, DownloadRow};
use crate::db::jobs::{self as dbjobs, Job, JobState, JobType};
use crate::db::now_epoch;
use crate::domain::download::{
    action_for, cover_allowance, download_label, estimate_bytes, resolve_bitrate, zip_file_name,
    Action, Format, SizeInput,
};
use crate::domain::selection::SelectionBody;
use crate::domain::tags::Codec;
use crate::jobs::handlers::download::{
    new_download_job, DownloadPayload, DownloadStore, ZipVersion,
};

use super::error::{error_response, error_response_with_message, ApiError};
use super::playlists::percent_encode;
use super::selection::{self, SelectionError};
use super::stream::{parse_range, range_not_satisfiable, ranged_body, Unsatisfiable};
use super::AppState;

/// スナップショットの `ops` に入れる目印（一括編集などの token を取り違えない）
fn download_marker() -> serde_json::Value {
    serde_json::json!({ "kind": "download" })
}

fn bad_request(msg: impl Into<String>) -> Response {
    error_response_with_message(StatusCode::BAD_REQUEST, "bad_request", msg)
}

fn store_of(state: &AppState) -> Result<Arc<DownloadStore>, Box<Response>> {
    state.downloads.clone().ok_or_else(|| {
        Box::new(error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            "downloads_unavailable",
        ))
    })
}

#[derive(Debug, Deserialize)]
pub struct PreviewBody {
    pub selection: SelectionBody,
    pub format: Format,
    #[serde(default)]
    pub bitrate: Option<u32>,
    /// 変換した曲にカバー画像を埋めるか（見込みサイズに足す）
    #[serde(default)]
    pub cover: bool,
}

#[derive(Debug, Serialize)]
pub struct PreviewResponse {
    pub selection_token: String,
    /// 固めた集合の曲数（見つからない曲を含む）
    pub total: usize,
    pub copy: usize,
    pub transcode: usize,
    /// 変換のうち、非可逆 → 別の非可逆（音質が落ちる）
    pub lossy_to_lossy: usize,
    /// `missing_since` が立っている・行が消えた曲（ジョブには入れない）
    pub missing: usize,
    pub estimated_bytes: u64,
    pub max_tracks: u32,
    pub max_bytes: u64,
    /// `"tracks"` / `"bytes"`。超えていなければ null
    pub over_limit: Option<&'static str>,
}

#[derive(Debug, Deserialize)]
pub struct CreateBody {
    pub selection_token: String,
    pub format: Format,
    #[serde(default)]
    pub bitrate: Option<u32>,
    /// 変換した曲にカバー画像を埋めるか
    #[serde(default)]
    pub cover: bool,
}

#[derive(Debug, Serialize)]
pub struct CreateResponse {
    pub job_id: i64,
}

/// 見つかる曲の内訳と見込みサイズ
#[derive(Debug, Default)]
struct Tally {
    tracks: usize,
    copy: usize,
    transcode: usize,
    lossy_to_lossy: usize,
    bytes: u64,
}

/// `rows` は見つかる曲だけ。形式が分からない曲は変換に数え、見込みは 0（ジョブが飛ばす）
fn tally(rows: &[DownloadRow], format: Format, bitrate: Option<u32>, cover: bool) -> Tally {
    let mut t = Tally::default();
    for r in rows {
        t.tracks += 1;
        let Some(codec) = Codec::parse(&r.codec) else {
            t.transcode += 1;
            continue;
        };
        match action_for(codec, format) {
            Action::Copy => t.copy += 1,
            Action::Transcode { lossy_to_lossy } => {
                t.transcode += 1;
                if lossy_to_lossy {
                    t.lossy_to_lossy += 1;
                }
            }
        }
        let input = SizeInput {
            codec,
            size: r.size,
            duration_ms: r.duration_ms,
            sample_rate: r.sample_rate,
            channels: r.channels,
            bit_depth: r.bit_depth,
        };
        t.bytes = t
            .bytes
            .saturating_add(estimate_bytes(&input, format, bitrate))
            .saturating_add(cover_allowance(codec, format, cover));
    }
    t
}

/// 上限を超えるか。曲数を先に見る
fn over_limit(state: &AppState, t: &Tally) -> Option<&'static str> {
    let cfg = &state.config.download;
    if t.tracks > cfg.max_tracks as usize {
        Some("tracks")
    } else if t.bytes > cfg.max_bytes {
        Some("bytes")
    } else {
        None
    }
}

pub async fn preview(
    State(state): State<AppState>,
    body: Result<Json<PreviewBody>, JsonRejection>,
) -> Result<Response, ApiError> {
    if let Err(r) = store_of(&state) {
        return Ok(*r);
    }
    let Json(body) = match body {
        Ok(b) => b,
        Err(e) => return Ok(bad_request(e.body_text())),
    };
    let bitrate = match resolve_bitrate(body.format, body.bitrate) {
        Ok(b) => b,
        Err(e) => return Ok(bad_request(e.to_string())),
    };
    let (token, snapshot) =
        match selection::snapshot(&state, body.selection, download_marker()).await {
            Ok(s) => s,
            Err(SelectionError::Filter(e)) => return Ok(bad_request(e.to_string())),
            Err(SelectionError::Api(e)) => return Err(e),
        };
    let ids: Vec<i64> = snapshot.rows.iter().map(|r| r.id).collect();
    let total = ids.len();
    let rows = state.db.read(move |c| dbdl::load_rows(c, &ids)).await?;
    let found: Vec<DownloadRow> = rows.into_iter().filter(|r| !r.missing).collect();
    let t = tally(&found, body.format, bitrate, body.cover);
    Ok(Json(PreviewResponse {
        selection_token: token,
        total,
        copy: t.copy,
        transcode: t.transcode,
        lossy_to_lossy: t.lossy_to_lossy,
        missing: total.saturating_sub(found.len()),
        estimated_bytes: t.bytes,
        max_tracks: state.config.download.max_tracks,
        max_bytes: state.config.download.max_bytes,
        over_limit: over_limit(&state, &t),
    })
    .into_response())
}

pub async fn create(
    State(state): State<AppState>,
    body: Result<Json<CreateBody>, JsonRejection>,
) -> Result<Response, ApiError> {
    if let Err(r) = store_of(&state) {
        return Ok(*r);
    }
    let Json(body) = match body {
        Ok(b) => b,
        Err(e) => return Ok(bad_request(e.body_text())),
    };
    let bitrate = match resolve_bitrate(body.format, body.bitrate) {
        Ok(b) => b,
        Err(e) => return Ok(bad_request(e.to_string())),
    };
    // 消費しない（同じ preview から形式を変えて何度でも作れる）
    let Some(snapshot) = selection::lookup(&state.selection, &body.selection_token) else {
        return Ok(error_response(StatusCode::CONFLICT, "preview_stale"));
    };
    if snapshot.ops != download_marker() {
        return Ok(error_response(StatusCode::CONFLICT, "preview_stale"));
    }
    let ids: Vec<i64> = snapshot.rows.iter().map(|r| r.id).collect();
    let rows = state.db.read(move |c| dbdl::load_rows(c, &ids)).await?;
    let found: Vec<DownloadRow> = rows.into_iter().filter(|r| !r.missing).collect();
    if found.is_empty() {
        return Ok(error_response(StatusCode::CONFLICT, "no_changes"));
    }
    let t = tally(&found, body.format, bitrate, body.cover);
    if let Some(what) = over_limit(&state, &t) {
        let cfg = &state.config.download;
        let msg = match what {
            "tracks" => format!(
                "1 回に選べるのは {} 曲までです（{} 曲）",
                cfg.max_tracks, t.tracks
            ),
            _ => format!(
                "見込みサイズが上限を超えます（{} / 上限 {} バイト）",
                t.bytes, cfg.max_bytes
            ),
        };
        return Ok(error_response_with_message(
            StatusCode::UNPROCESSABLE_ENTITY,
            "over_limit",
            msg,
        ));
    }
    // 同じ曲が 2 回入っていても 1 つにする（順序は保つ）
    let mut seen = HashSet::new();
    let track_ids: Vec<i64> = found
        .iter()
        .map(|r| r.id)
        .filter(|id| seen.insert(*id))
        .collect();
    let label_ids = track_ids.clone();
    let label_rows = state
        .db
        .read(move |c| dbdl::label_rows(c, &label_ids))
        .await?;
    let tracks: Vec<_> = label_rows.iter().map(|r| r.as_label_track()).collect();
    let job = new_download_job(&DownloadPayload {
        track_ids,
        format: body.format,
        bitrate,
        label: download_label(&tracks),
        cover: body.cover,
    });
    let id = state
        .db
        .write(move |c| dbjobs::enqueue(c, &job, now_epoch()))
        .await?
        .id();
    state.jobs.notify_enqueued(&[id]).await;
    Ok((StatusCode::ACCEPTED, Json(CreateResponse { job_id: id })).into_response())
}

#[derive(Debug, Serialize)]
pub struct ListItem {
    pub job_id: i64,
    pub state: &'static str,
    pub done: Option<i64>,
    pub total: Option<i64>,
    pub format: Option<Format>,
    pub bitrate: Option<u32>,
    /// 組の名前（この項を足す前のジョブは null）
    pub label: Option<String>,
    pub tracks: usize,
    pub created_at: i64,
    pub finished_at: Option<i64>,
    /// 完了したものの zip を置いておく期限
    pub expires_at: Option<i64>,
    /// `<job_id>.zip` の大きさ。無ければ null
    pub bytes: Option<u64>,
    /// 完了・期限内・zip がある
    pub available: bool,
    /// `/file` が最後のバイトまで送り出したことがある（目安。ブラウザが保存し終えたかは分からない）
    pub received: bool,
    /// 失敗の理由
    pub error: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct ListResponse {
    /// サーバの今（epoch 秒）。画面が完了時刻を自分の時計に直すのに使う
    pub now: i64,
    pub items: Vec<ListItem>,
}

fn retention_secs(state: &AppState) -> i64 {
    i64::from(state.config.download.retention_hours) * 3600
}

/// 完了したジョブの zip の期限
fn expires_at(job: &Job, retention: i64) -> Option<i64> {
    match job.state {
        JobState::Done => job.finished_at.map(|f| f.saturating_add(retention)),
        _ => None,
    }
}

/// `<job_id>.zip` の大きさ（通常ファイルのときだけ）
fn zip_size(store: &DownloadStore, job_id: i64) -> Option<u64> {
    std::fs::symlink_metadata(store.zip_path(job_id))
        .ok()
        .filter(|m| m.is_file())
        .map(|m| m.len())
}

pub async fn list(State(state): State<AppState>) -> Result<Response, ApiError> {
    let store = match store_of(&state) {
        Ok(s) => s,
        Err(r) => return Ok(*r),
    };
    let now = now_epoch();
    let retention = retention_secs(&state);
    let jobs = state
        .db
        .read(move |c| dbdl::list_jobs(c, now - retention))
        .await?;
    let items = tokio::task::spawn_blocking(move || {
        jobs.into_iter()
            .map(|job| {
                let payload: Option<DownloadPayload> =
                    serde_json::from_value(job.payload.clone()).ok();
                let expires = expires_at(&job, retention);
                let bytes = zip_size(&store, job.id);
                let available = job.state == JobState::Done
                    && expires.is_some_and(|e| now < e)
                    && bytes.is_some();
                ListItem {
                    job_id: job.id,
                    state: job.state.as_str(),
                    done: job.done,
                    total: job.total,
                    format: payload.as_ref().map(|p| p.format),
                    bitrate: payload.as_ref().and_then(|p| p.bitrate),
                    label: payload.as_ref().and_then(|p| p.label.clone()),
                    tracks: payload.as_ref().map_or(0, |p| p.track_ids.len()),
                    created_at: job.created_at,
                    finished_at: job.finished_at,
                    expires_at: expires,
                    bytes,
                    available,
                    received: available && store.is_received(job.id),
                    error: match job.state {
                        JobState::Failed => job.last_error,
                        _ => None,
                    },
                }
            })
            .collect::<Vec<_>>()
    })
    .await
    .map_err(|e| ApiError::Internal(format!("一覧のタスクが異常終了: {e}")))?;
    Ok(Json(ListResponse { now, items }).into_response())
}

/// `DELETE /api/downloads/{job_id}`: 終わった（完了・失敗・取り消し）ダウンロードを消す。ジョブ行と
/// 置き場のファイル（zip・作成中・受け取り済みの印）を消す。待ち・実行中は 409 `not_terminal`、
/// download 以外・無いものは 404。ファイルを消せなかったときも行は消えている（残りは期限切れの掃除が消す。作りかけは起動時の掃除も消す）
pub async fn remove(
    State(state): State<AppState>,
    Path(job_id): Path<i64>,
) -> Result<Response, ApiError> {
    let store = match store_of(&state) {
        Ok(s) => s,
        Err(r) => return Ok(*r),
    };
    // 種別の確認・行の削除・ファイルの削除を書き込みのコネクションを握ったまま行う。jobs.id は
    // AUTOINCREMENT でないので、行を消した後に手を離すと、同じ id の新しいジョブが投入されて
    // そのファイルを消しうる（投入・再試行・状態の遷移はどれもこのコネクションを通る）
    let outcome = state
        .db
        .write(move |c| {
            let is_download = dbjobs::get(c, job_id)?.is_some_and(|j| j.job_type == JobType::Download);
            if !is_download {
                return Ok(dbjobs::DeleteOutcome::NotFound);
            }
            let outcome = dbjobs::delete_terminal(c, job_id)?;
            if outcome == dbjobs::DeleteOutcome::Deleted {
                // 置き場はコンテナの /tmp で、小さな unlink が 3 つだけ
                if let Err(e) = store.remove_job_files(job_id) {
                    tracing::warn!(job_id, error = %e, "ダウンロードのファイルを消せない（期限切れの掃除・起動時の掃除に任せる）");
                }
            }
            Ok(outcome)
        })
        .await?;
    match outcome {
        dbjobs::DeleteOutcome::Deleted => {}
        dbjobs::DeleteOutcome::NotFound => {
            return Ok(error_response(StatusCode::NOT_FOUND, "not_found"))
        }
        dbjobs::DeleteOutcome::NotTerminal => {
            return Ok(error_response(StatusCode::CONFLICT, "not_terminal"))
        }
    }
    Ok(StatusCode::NO_CONTENT.into_response())
}

pub async fn file(
    State(state): State<AppState>,
    Path(job_id): Path<i64>,
    method: Method,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let store = match store_of(&state) {
        Ok(s) => s,
        Err(r) => return Ok(*r),
    };
    let job = state.db.read(move |c| dbjobs::get(c, job_id)).await?;
    let Some(job) = job.filter(|j| j.job_type == JobType::Download) else {
        return Ok(error_response(StatusCode::NOT_FOUND, "not_found"));
    };
    if job.state != JobState::Done {
        return Ok(error_response(StatusCode::CONFLICT, "not_ready"));
    }
    let now = now_epoch();
    if expires_at(&job, retention_secs(&state)).is_none_or(|e| now >= e) {
        return Ok(error_response(StatusCode::NOT_FOUND, "not_found"));
    }
    let payload = serde_json::from_value::<DownloadPayload>(job.payload.clone())
        .map_err(|e| ApiError::Internal(format!("download の payload が読めない: {e}")))?;
    let format = payload.format;
    // 置き場のパスはジョブ id だけから作る（利用者の文字列を混ぜない）
    let path = store.zip_path(job_id);
    let opened = tokio::task::spawn_blocking(
        move || -> std::io::Result<Option<(std::fs::File, u64, ZipVersion)>> {
            use std::os::unix::fs::OpenOptionsExt as _;
            // シンボリックリンクはたどらない（一覧の zip_size と同じく通常ファイルだけを配る）
            let file = match std::fs::File::options()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW)
                .open(&path)
            {
                Ok(f) => f,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
                Err(e) if e.raw_os_error() == Some(libc::ELOOP) => return Ok(None),
                Err(e) => return Err(e),
            };
            let md = file.metadata()?;
            Ok(md.is_file().then(|| (file, md.len(), ZipVersion::of(&md))))
        },
    )
    .await
    .map_err(|e| ApiError::Internal(format!("open タスクが異常終了: {e}")))?
    .map_err(|e| ApiError::Internal(format!("zip を開けない: {e}")))?;
    let Some((file, size, version)) = opened else {
        return Ok(error_response(StatusCode::NOT_FOUND, "not_found"));
    };

    // ETag は zip の実体ごとに変わるように inode と ctime（ナノ秒）を入れる（jobs.id は再利用され、inode も
    // 使い回されうるので、id・完了時刻・サイズ・inode だけでは別の zip と一致しうる）
    let ZipVersion {
        ino,
        ctime,
        ctime_nsec,
    } = version;
    let etag_str = format!("\"download-{job_id}-{size}-{ino}-{ctime}.{ctime_nsec:09}\"");
    let etag = HeaderValue::from_str(&etag_str).map_err(|e| ApiError::Internal(e.to_string()))?;
    // If-Range が今の ETag と一致しない（または日付）なら Range を無視して全体を返す。中断した取得を
    // 別の zip の続きで再開させない（RFC 9110 §13.1.5。Last-Modified は出さないので日付は常に不一致）
    let range_header = headers
        .get(header::RANGE)
        .and_then(|v| v.to_str().ok())
        .filter(|_| if_range_matches(headers.get(header::IF_RANGE), &etag_str));
    let range = match parse_range(range_header, size) {
        Ok(r) => r,
        Err(Unsatisfiable) => return range_not_satisfiable(size),
    };
    let head = method == Method::HEAD;
    // 最後のバイトまで含む応答か（途中から再開した Range でもよい）
    let reaches_end = !head && size > 0 && range.is_none_or(|(_, end)| end + 1 == size);
    let res = ranged_body(file, size, range, etag, "application/zip", head)?;
    let db = Arc::clone(&state.db);
    let mut res = if reaches_end {
        res.map(|body| {
            Body::from_stream(NotifyOnEnd::new(
                body.into_data_stream(),
                size - range.map_or(0, |(start, _)| start),
                Box::new(move || {
                    // 確かめて置くまでを書き込みのコネクションを握ったまま行う。削除（同じく握ったまま行と
                    // ファイルを消す）と同じ id の新しいジョブの投入の間に割り込まないので、送っている間に
                    // 消された zip の印を同じ id の別のジョブに付けない。失敗しても配信には響かせない
                    tokio::spawn(async move {
                        let res = db
                            .write(move |_| {
                                if let Err(e) = store.mark_received_if_same(job_id, version) {
                                    tracing::warn!(job_id, error = %e, "受け取り済みの印を置けない");
                                }
                                Ok(())
                            })
                            .await;
                        if let Err(e) = res {
                            tracing::warn!(job_id, error = %e, "受け取り済みの印を置けない");
                        }
                    });
                }),
            ))
        })
    } else {
        res
    };
    let name =
        zip_file_name(payload.label.as_deref(), format, payload.bitrate).unwrap_or_else(|| {
            let fmt = serde_json::to_value(format)
                .ok()
                .and_then(|v| v.as_str().map(str::to_owned))
                .unwrap_or_default();
            format!("spindle-{fmt}-{job_id}.zip")
        });
    let disposition = format!("attachment; filename*=UTF-8''{}", percent_encode(&name));
    let h = res.headers_mut();
    h.insert(
        header::CONTENT_DISPOSITION,
        HeaderValue::from_str(&disposition).map_err(|e| ApiError::Internal(e.to_string()))?,
    );
    // nginx（Nginx Proxy Manager）に数 GB を一度ディスクへ溜めさせない
    h.insert("x-accel-buffering", HeaderValue::from_static("no"));
    Ok(res)
}

/// `If-Range` が無いか、強い ETag として `etag` と一致すれば true（Range を使ってよい）
fn if_range_matches(if_range: Option<&HeaderValue>, etag: &str) -> bool {
    match if_range {
        None => true,
        Some(v) => v.to_str().is_ok_and(|v| v.trim() == etag),
    }
}

/// 本文の最後のバイトまでを送り出したら（エラーも切断も無く `expected` バイトを渡したら）一度だけ
/// `on_end` を呼ぶ。途中で drop された（切断）・読み出しのエラーで終わったときは呼ばない。
///
/// 末尾（`None`）では判定しない。hyper は Content-Length 分を書き終えると本文のストリームを末尾まで
/// 読まずに捨てるので、`None` は本物の接続では返らない
struct NotifyOnEnd<S> {
    inner: S,
    remaining: u64,
    on_end: Option<Box<dyn FnOnce() + Send>>,
}

impl<S> NotifyOnEnd<S> {
    fn new(inner: S, expected: u64, on_end: Box<dyn FnOnce() + Send>) -> Self {
        Self {
            inner,
            remaining: expected,
            on_end: Some(on_end),
        }
    }
}

impl<S> futures_core::Stream for NotifyOnEnd<S>
where
    S: futures_core::Stream<Item = Result<Bytes, axum::Error>> + Unpin,
{
    type Item = Result<Bytes, axum::Error>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let item = std::task::ready!(Pin::new(&mut self.inner).poll_next(cx));
        match &item {
            Some(Ok(chunk)) => {
                let n = u64::try_from(chunk.len()).unwrap_or(u64::MAX);
                self.remaining = self.remaining.saturating_sub(n);
                if self.remaining == 0 {
                    if let Some(f) = self.on_end.take() {
                        f();
                    }
                }
            }
            Some(Err(_)) => self.on_end = None,
            None => {}
        }
        Poll::Ready(item)
    }
}
