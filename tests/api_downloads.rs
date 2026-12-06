//! ライブラリのダウンロードの API（`/api/downloads/*`）。曲の行とジョブの行は直接入れ、
//! ワーカーは起こさない（zip は手で置く）

use std::net::SocketAddr;
use std::sync::Arc;

use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{header, HeaderMap, Method, Request, StatusCode};
use axum::Router;
use http_body_util::BodyExt;
use rusqlite::{params, Connection};
use serde_json::{json, Value};
use tower::ServiceExt;

use spindle::api::{self, auth, AppState};
use spindle::config::Config;
use spindle::db::{now_epoch, Db};
use spindle::domain::selection::{SelectionBody, Snapshot};
use spindle::jobs::handlers::download::DownloadStore;

const EXAMPLE: &str = include_str!("../deploy/config.example.toml");
const LAN: &str = "192.168.1.23:50000";

struct App {
    state: AppState,
    router: Router,
    dir: tempfile::TempDir,
    store: Arc<DownloadStore>,
}

impl App {
    async fn new() -> Self {
        Self::build(true).await
    }

    async fn build(with_store: bool) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(Db::open(&dir.path().join("spindle.db")).unwrap());
        let config = Arc::new(Config::parse(EXAMPLE).unwrap());
        let mode = auth::bootstrap(&db, Some("correct horse".to_owned()))
            .await
            .unwrap();
        let store_dir = dir.path().join("downloads");
        std::fs::create_dir(&store_dir).unwrap();
        let store = Arc::new(DownloadStore::new(store_dir));
        let mut state = AppState::new(config, db, mode);
        if with_store {
            state = state.with_downloads(Arc::clone(&store));
        }
        Self {
            router: api::router(state.clone()),
            state,
            dir,
            store,
        }
    }

    fn conn(&self) -> Connection {
        Connection::open(self.dir.path().join("spindle.db")).unwrap()
    }

    /// 曲の行を入れる。`codec` は flac / opus など。返り値は id
    fn add_track(&self, n: i64, codec: &str, missing: bool) -> i64 {
        let lossless = matches!(codec, "flac" | "wav" | "alac");
        let rel = format!("A/{n:04}.{codec}");
        let conn = self.conn();
        conn.execute(
            "INSERT INTO tracks (rel_path, rel_path_key, dev, inode, size, mtime_ns, ctime_ns,
                                 codec, lossless, sample_rate, channels, bit_depth, duration_ms,
                                 audio_version, tag_version, seen_at, missing_since)
             VALUES (?1, ?1, 7, ?2, 1000000, 5, 6, ?3, ?4, 44100, 2, 16, 60000, 1, 1, 0, ?5)",
            params![
                rel,
                n + 100,
                codec,
                lossless,
                if missing { Some(9) } else { None }
            ],
        )
        .unwrap();
        conn.last_insert_rowid()
    }

    /// download ジョブの行を直接入れる（終端か queued だけ。running は作らない）
    fn add_job(&self, state: &str, finished_at: Option<i64>, error: Option<&str>) -> i64 {
        let conn = self.conn();
        conn.execute(
            "INSERT INTO jobs (type, payload, state, created_at, finished_at, last_error, total, done)
             VALUES ('download', ?1, ?2, ?3, ?4, ?5, 3, 3)",
            params![
                json!({"track_ids": [1, 2, 3], "format": "mp3", "bitrate": 320}).to_string(),
                state,
                now_epoch() - 100,
                finished_at,
                error
            ],
        )
        .unwrap();
        conn.last_insert_rowid()
    }

    async fn cookie(&self) -> String {
        let r = req(Method::POST, "/api/auth/login")
            .header(header::CONTENT_TYPE, "application/json")
            .header("sec-fetch-site", "same-origin")
            .body(Body::from(r#"{"password":"correct horse"}"#))
            .unwrap();
        let res = self.router.clone().oneshot(r).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let set = res
            .headers()
            .get(header::SET_COOKIE)
            .unwrap()
            .to_str()
            .unwrap();
        set.split(';').next().unwrap().to_string()
    }

    async fn post(&self, c: &str, uri: &str, body: Value) -> (StatusCode, Value) {
        let r = req(Method::POST, uri)
            .header(header::COOKIE, c)
            .header(header::CONTENT_TYPE, "application/json")
            .header("sec-fetch-site", "same-origin")
            .body(Body::from(body.to_string()))
            .unwrap();
        let res = self.router.clone().oneshot(r).await.unwrap();
        let status = res.status();
        let bytes = res.into_body().collect().await.unwrap().to_bytes();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    async fn get(
        &self,
        c: &str,
        uri: &str,
        range: Option<&str>,
    ) -> (StatusCode, HeaderMap, Vec<u8>) {
        let mut b = req(Method::GET, uri).header(header::COOKIE, c);
        if let Some(r) = range {
            b = b.header(header::RANGE, r);
        }
        let res = self
            .router
            .clone()
            .oneshot(b.body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = res.status();
        let headers = res.headers().clone();
        let bytes = res.into_body().collect().await.unwrap().to_bytes();
        (status, headers, bytes.to_vec())
    }
}

impl App {
    /// 任意のヘッダを付けた GET
    async fn get_with(
        &self,
        c: &str,
        uri: &str,
        extra: &[(&str, &str)],
    ) -> (StatusCode, HeaderMap, Vec<u8>) {
        let mut b = req(Method::GET, uri).header(header::COOKIE, c);
        for (k, v) in extra {
            b = b.header(*k, *v);
        }
        let res = self
            .router
            .clone()
            .oneshot(b.body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = res.status();
        let headers = res.headers().clone();
        let bytes = res.into_body().collect().await.unwrap().to_bytes();
        (status, headers, bytes.to_vec())
    }
}

fn req(method: Method, uri: &str) -> axum::http::request::Builder {
    let peer: SocketAddr = LAN.parse().unwrap();
    let mut b = Request::builder().method(method).uri(uri);
    b.extensions_mut().unwrap().insert(ConnectInfo(peer));
    b
}

#[tokio::test]
async fn preview_counts_and_token() {
    let app = App::new().await;
    let c = app.cookie().await;
    let a = app.add_track(1, "flac", false);
    let b = app.add_track(2, "flac", false);
    let o = app.add_track(3, "opus", false);
    let m = app.add_track(4, "flac", true);
    let (st, v) = app
        .post(
            &c,
            "/api/downloads/preview",
            json!({"selection": {"ids": [a, b, o, m]}, "format": "mp3"}),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert!(v["selection_token"].as_str().is_some_and(|s| !s.is_empty()));
    assert_eq!(v["total"], 4);
    assert_eq!(v["copy"], 0);
    assert_eq!(v["transcode"], 3);
    assert_eq!(v["lossy_to_lossy"], 1);
    assert_eq!(v["missing"], 1);
    // 60 秒 × 320 kbps / 8 × 3 曲
    assert_eq!(v["estimated_bytes"], 60 * 320 * 1000 / 8 * 3);
    assert_eq!(v["max_tracks"], 100);
    assert_eq!(v["max_bytes"], 53_687_091_200u64);
    assert_eq!(v["over_limit"], Value::Null);

    // FLAC なら FLAC 2 曲はそのまま、Opus は可逆への変換
    let (st, v) = app
        .post(
            &c,
            "/api/downloads/preview",
            json!({"selection": {"ids": [a, b, o]}, "format": "flac"}),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(v["copy"], 2);
    assert_eq!(v["transcode"], 1);
    assert_eq!(v["lossy_to_lossy"], 0);

    // 同じ preview の token から何度でも作れて、missing の曲は除かれる
    let token = v["selection_token"].as_str().unwrap().to_owned();
    let (st, _) = app
        .post(
            &c,
            "/api/downloads/preview",
            json!({"selection": {"ids": [a, m]}, "format": "aac", "bitrate": 192}),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    for _ in 0..2 {
        let (st, v) = app
            .post(
                &c,
                "/api/downloads",
                json!({"selection_token": token, "format": "opus"}),
            )
            .await;
        assert_eq!(st, StatusCode::ACCEPTED, "{v}");
        let id = v["job_id"].as_i64().unwrap();
        let payload: String = app
            .conn()
            .query_row("SELECT payload FROM jobs WHERE id = ?1", [id], |r| r.get(0))
            .unwrap();
        let p: Value = serde_json::from_str(&payload).unwrap();
        assert_eq!(p["track_ids"], json!([a, b, o]));
        assert_eq!(p["format"], "opus");
        assert_eq!(p["bitrate"], 160);
    }
}

#[tokio::test]
async fn cover_adds_to_estimate_and_payload() {
    let app = App::new().await;
    let c = app.cookie().await;
    let a = app.add_track(1, "flac", false);
    let o = app.add_track(2, "opus", false);
    let (st, v) = app
        .post(
            &c,
            "/api/downloads/preview",
            json!({"selection": {"ids": [a, o]}, "format": "opus", "cover": true}),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    let (_, without) = app
        .post(
            &c,
            "/api/downloads/preview",
            json!({"selection": {"ids": [a, o]}, "format": "opus"}),
        )
        .await;
    // 変換する FLAC 1 曲にだけ画像の見込み（200 KiB）を足す（Opus はそのまま入れるので足さない）
    assert_eq!(
        v["estimated_bytes"].as_u64().unwrap() - without["estimated_bytes"].as_u64().unwrap(),
        200 * 1024
    );
    let token = v["selection_token"].as_str().unwrap().to_owned();
    for (body, want) in [
        (
            json!({"selection_token": token, "format": "mp3", "cover": true}),
            true,
        ),
        (json!({"selection_token": token, "format": "mp3"}), false),
    ] {
        let (st, v) = app.post(&c, "/api/downloads", body).await;
        assert_eq!(st, StatusCode::ACCEPTED, "{v}");
        let id = v["job_id"].as_i64().unwrap();
        let payload: String = app
            .conn()
            .query_row("SELECT payload FROM jobs WHERE id = ?1", [id], |r| r.get(0))
            .unwrap();
        let p: Value = serde_json::from_str(&payload).unwrap();
        assert_eq!(p["cover"], want);
    }
}

#[tokio::test]
async fn create_rejects_missing_only_selection() {
    let app = App::new().await;
    let c = app.cookie().await;
    let m = app.add_track(1, "flac", true);
    let (_, v) = app
        .post(
            &c,
            "/api/downloads/preview",
            json!({"selection": {"ids": [m]}, "format": "flac"}),
        )
        .await;
    let token = v["selection_token"].as_str().unwrap().to_owned();
    let (st, v) = app
        .post(
            &c,
            "/api/downloads",
            json!({"selection_token": token, "format": "flac"}),
        )
        .await;
    assert_eq!(st, StatusCode::CONFLICT);
    assert_eq!(v["error"], "no_changes");
}

#[tokio::test]
async fn preview_over_limit_tracks() {
    let app = App::new().await;
    let c = app.cookie().await;
    let ids: Vec<i64> = (0..101).map(|n| app.add_track(n, "flac", false)).collect();
    let (st, v) = app
        .post(
            &c,
            "/api/downloads/preview",
            json!({"selection": {"ids": ids}, "format": "flac"}),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(v["over_limit"], "tracks");
    let token = v["selection_token"].as_str().unwrap().to_owned();
    let (st, v) = app
        .post(
            &c,
            "/api/downloads",
            json!({"selection_token": token, "format": "flac"}),
        )
        .await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(v["error"], "over_limit");
}

#[tokio::test]
async fn create_rejects_stale_token() {
    let app = App::new().await;
    let c = app.cookie().await;
    let (st, v) = app
        .post(
            &c,
            "/api/downloads",
            json!({"selection_token": "nope", "format": "flac"}),
        )
        .await;
    assert_eq!(st, StatusCode::CONFLICT);
    assert_eq!(v["error"], "preview_stale");

    // 別の操作（一括編集など）の token は使えない
    let a = app.add_track(1, "flac", false);
    let rows = spindle::api::selection::resolve(&app.state, SelectionBody::Ids { ids: vec![a] })
        .await
        .unwrap();
    let token = app
        .state
        .selection
        .insert(Snapshot {
            rows,
            ops: json!({"normalize": true}),
        })
        .unwrap();
    let (st, v) = app
        .post(
            &c,
            "/api/downloads",
            json!({"selection_token": token, "format": "flac"}),
        )
        .await;
    assert_eq!(st, StatusCode::CONFLICT);
    assert_eq!(v["error"], "preview_stale");
}

#[tokio::test]
async fn create_rejects_bad_bitrate() {
    let app = App::new().await;
    let c = app.cookie().await;
    let (st, v) = app
        .post(
            &c,
            "/api/downloads",
            json!({"selection_token": "x", "format": "flac", "bitrate": 320}),
        )
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(v["error"], "bad_request");
    let (st, _) = app
        .post(
            &c,
            "/api/downloads",
            json!({"selection_token": "x", "format": "mp3", "bitrate": 100}),
        )
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    let (st, _) = app
        .post(
            &c,
            "/api/downloads/preview",
            json!({"selection": {"ids": [1]}, "format": "opus", "bitrate": 320}),
        )
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    let (st, _) = app
        .post(
            &c,
            "/api/downloads/preview",
            json!({"selection": {"ids": [1]}, "format": "ogg"}),
        )
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn list_ignores_part_and_expired() {
    let app = App::new().await;
    let c = app.cookie().await;
    let now = now_epoch();
    let ready = app.add_job("done", Some(now - 60), None);
    std::fs::write(app.store.zip_path(ready), b"0123456789abcdef").unwrap();
    // 作成中の .part しか無い（zip がまだ無い）
    let partial = app.add_job("done", Some(now - 60), None);
    std::fs::write(app.store.part_path(partial), b"xx").unwrap();
    // 保持期間（24 時間）を過ぎた
    let expired = app.add_job("done", Some(now - 25 * 3600), None);
    std::fs::write(app.store.zip_path(expired), b"zz").unwrap();
    let failed = app.add_job("failed", Some(now - 10), Some("空き容量が足りません"));
    let queued = app.add_job("queued", None, None);

    let (st, _, body) = app.get(&c, "/api/downloads", None).await;
    assert_eq!(st, StatusCode::OK);
    let v: Value = serde_json::from_slice(&body).unwrap();
    let items = v["items"].as_array().unwrap();
    let ids: Vec<i64> = items
        .iter()
        .map(|i| i["job_id"].as_i64().unwrap())
        .collect();
    assert!(!ids.contains(&expired), "{v}");
    assert_eq!(ids.len(), 4, "{v}");
    let item = |id: i64| items.iter().find(|i| i["job_id"] == id).unwrap();

    let r = item(ready);
    assert_eq!(r["state"], "done");
    assert_eq!(r["available"], true);
    assert_eq!(r["bytes"], 16);
    assert_eq!(r["format"], "mp3");
    assert_eq!(r["bitrate"], 320);
    assert_eq!(r["tracks"], 3);
    assert_eq!(r["done"], 3);
    assert_eq!(r["total"], 3);
    assert_eq!(r["finished_at"], now - 60);
    assert_eq!(r["expires_at"], now - 60 + 24 * 3600);
    assert_eq!(r["error"], Value::Null);

    let p = item(partial);
    assert_eq!(p["available"], false);
    assert_eq!(p["bytes"], Value::Null);

    let f = item(failed);
    assert_eq!(f["state"], "failed");
    assert_eq!(f["available"], false);
    assert_eq!(f["error"], "空き容量が足りません");
    assert_eq!(f["expires_at"], Value::Null);

    let q = item(queued);
    assert_eq!(q["state"], "queued");
    assert_eq!(q["available"], false);
    assert_eq!(q["finished_at"], Value::Null);
}

#[tokio::test]
async fn file_not_ready_and_expired() {
    let app = App::new().await;
    let c = app.cookie().await;
    let now = now_epoch();
    let queued = app.add_job("queued", None, None);
    let (st, _, body) = app
        .get(&c, &format!("/api/downloads/{queued}/file"), None)
        .await;
    assert_eq!(st, StatusCode::CONFLICT);
    let v: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["error"], "not_ready");

    let expired = app.add_job("done", Some(now - 25 * 3600), None);
    std::fs::write(app.store.zip_path(expired), b"zz").unwrap();
    let (st, _, body) = app
        .get(&c, &format!("/api/downloads/{expired}/file"), None)
        .await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    let v: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["error"], "not_found");

    // zip が消えている・ジョブが無い
    let gone = app.add_job("done", Some(now - 60), None);
    let (st, _, _) = app
        .get(&c, &format!("/api/downloads/{gone}/file"), None)
        .await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    let (st, _, _) = app.get(&c, "/api/downloads/99999/file", None).await;
    assert_eq!(st, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn file_supports_range() {
    let app = App::new().await;
    let c = app.cookie().await;
    let id = app.add_job("done", Some(now_epoch() - 60), None);
    let data: Vec<u8> = (0..100u8).collect();
    std::fs::write(app.store.zip_path(id), &data).unwrap();
    let uri = format!("/api/downloads/{id}/file");

    let (st, h, body) = app.get(&c, &uri, Some("bytes=0-9")).await;
    assert_eq!(st, StatusCode::PARTIAL_CONTENT);
    assert_eq!(body, &data[..10]);
    assert_eq!(h[header::CONTENT_RANGE], "bytes 0-9/100");
    assert_eq!(h[header::CONTENT_TYPE], "application/zip");
    assert_eq!(h[header::ACCEPT_RANGES], "bytes");
    assert_eq!(h["x-accel-buffering"], "no");
    assert_eq!(
        h[header::CONTENT_DISPOSITION],
        format!("attachment; filename*=UTF-8''spindle-mp3-{id}.zip").as_str()
    );

    let (st, h, body) = app.get(&c, &uri, None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body, data);
    assert_eq!(h["x-accel-buffering"], "no");
}

#[tokio::test]
async fn unavailable_without_store() {
    let app = App::build(false).await;
    let c = app.cookie().await;
    let (st, _, _) = app.get(&c, "/api/downloads", None).await;
    assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE);
    let (st, _) = app
        .post(
            &c,
            "/api/downloads/preview",
            json!({"selection": {"ids": [1]}, "format": "flac"}),
        )
        .await;
    assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE);
}

#[tokio::test]
async fn file_rejects_symlink() {
    let app = App::new().await;
    let c = app.cookie().await;
    let id = app.add_job("done", Some(now_epoch() - 60), None);
    // 置き場の外のファイルを指すシンボリックリンク。たどらずに無いものとして扱う
    let target = app.dir.path().join("secret.bin");
    std::fs::write(&target, b"do not serve").unwrap();
    std::os::unix::fs::symlink(&target, app.store.zip_path(id)).unwrap();

    let (st, _, body) = app
        .get(&c, &format!("/api/downloads/{id}/file"), None)
        .await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    let v: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["error"], "not_found");

    let (st, _, body) = app.get(&c, "/api/downloads", None).await;
    assert_eq!(st, StatusCode::OK);
    let v: Value = serde_json::from_slice(&body).unwrap();
    let item = v["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["job_id"] == id)
        .unwrap();
    assert_eq!(item["available"], false, "{v}");
    assert_eq!(item["bytes"], Value::Null, "{v}");
}

#[tokio::test]
async fn file_rejects_other_job_types() {
    let app = App::new().await;
    let c = app.cookie().await;
    // 終わった scan ジョブ。同じ id の zip が置き場にあっても配らない
    let conn = app.conn();
    conn.execute(
        "INSERT INTO jobs (type, payload, state, created_at, finished_at)
         VALUES ('scan', '{}', 'done', ?1, ?1)",
        params![now_epoch() - 60],
    )
    .unwrap();
    let id = conn.last_insert_rowid();
    std::fs::write(app.store.zip_path(id), b"zz").unwrap();
    let (st, _, body) = app
        .get(&c, &format!("/api/downloads/{id}/file"), None)
        .await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    let v: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["error"], "not_found");
}

impl App {
    async fn delete(&self, c: &str, uri: &str) -> (StatusCode, Value) {
        let r = req(Method::DELETE, uri)
            .header(header::COOKIE, c)
            .header("sec-fetch-site", "same-origin")
            .body(Body::empty())
            .unwrap();
        let res = self.router.clone().oneshot(r).await.unwrap();
        let status = res.status();
        let bytes = res.into_body().collect().await.unwrap().to_bytes();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    async fn list_item(&self, c: &str, id: i64) -> Value {
        let (st, _, body) = self.get(c, "/api/downloads", None).await;
        assert_eq!(st, StatusCode::OK);
        let v: Value = serde_json::from_slice(&body).unwrap();
        v["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|i| i["job_id"] == id)
            .cloned()
            .unwrap_or(Value::Null)
    }
}

/// 受け取り済みの印は spawn_blocking で置くので、少し待つ
async fn wait_received(store: &DownloadStore, id: i64) -> bool {
    for _ in 0..100 {
        if store.is_received(id) {
            return true;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    false
}

#[tokio::test]
async fn create_sets_label_from_selection() {
    let app = App::new().await;
    let c = app.cookie().await;
    let a = app.add_track(1, "flac", false);
    let b = app.add_track(2, "flac", false);
    let conn = app.conn();
    conn.execute(
        "INSERT INTO albums (id, rel_dir, rel_dir_key, album, albumartist) VALUES (7, 'A', 'a', 'Alb', 'Art')",
        [],
    )
    .unwrap();
    conn.execute(
        "UPDATE tracks SET album_id = 7, album = 'Alb', albumartist = 'Art' WHERE id IN (?1, ?2)",
        params![a, b],
    )
    .unwrap();
    let (st, v) = app
        .post(
            &c,
            "/api/downloads/preview",
            json!({"selection": {"ids": [a, b]}, "format": "mp3"}),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    let token = v["selection_token"].as_str().unwrap().to_owned();
    let (st, v) = app
        .post(
            &c,
            "/api/downloads",
            json!({"selection_token": token, "format": "mp3"}),
        )
        .await;
    assert_eq!(st, StatusCode::ACCEPTED, "{v}");
    let id = v["job_id"].as_i64().unwrap();
    let item = app.list_item(&c, id).await;
    assert_eq!(item["label"], "Alb — Art", "{item}");
    assert_eq!(item["received"], false);
}

#[tokio::test]
async fn file_names_zip_by_label() {
    let app = App::new().await;
    let c = app.cookie().await;
    let conn = app.conn();
    conn.execute(
        "INSERT INTO jobs (type, payload, state, created_at, finished_at)
         VALUES ('download', ?1, 'done', ?2, ?2)",
        params![
            json!({"track_ids": [1], "format": "aac", "bitrate": 256, "label": "A/B ほか 2 アルバム"})
                .to_string(),
            now_epoch() - 60
        ],
    )
    .unwrap();
    let id = conn.last_insert_rowid();
    std::fs::write(app.store.zip_path(id), b"zz").unwrap();
    let (st, h, _) = app
        .get(&c, &format!("/api/downloads/{id}/file"), None)
        .await;
    assert_eq!(st, StatusCode::OK);
    let d = h[header::CONTENT_DISPOSITION].to_str().unwrap();
    let encoded = d.strip_prefix("attachment; filename*=UTF-8''").unwrap();
    let name = percent_decode(encoded);
    assert_eq!(name, "A_B ほか 2 アルバム (AAC 256k).zip");
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' {
            out.push(u8::from_str_radix(&s[i + 1..i + 3], 16).unwrap());
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8(out).unwrap()
}

#[tokio::test]
async fn file_marks_received_only_when_reaching_end() {
    let app = App::new().await;
    let c = app.cookie().await;
    let id = app.add_job("done", Some(now_epoch() - 60), None);
    let data: Vec<u8> = (0..100u8).collect();
    std::fs::write(app.store.zip_path(id), &data).unwrap();
    let uri = format!("/api/downloads/{id}/file");

    // 途中までの Range と HEAD では印を置かない
    let (st, _, _) = app.get(&c, &uri, Some("bytes=0-9")).await;
    assert_eq!(st, StatusCode::PARTIAL_CONTENT);
    let r = req(Method::HEAD, &uri)
        .header(header::COOKIE, &c)
        .body(Body::empty())
        .unwrap();
    let res = app.router.clone().oneshot(r).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let _ = res.into_body().collect().await;
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert!(!app.store.is_received(id));
    assert_eq!(app.list_item(&c, id).await["received"], false);

    // 途中から最後までの Range（再開）なら置く
    let (st, _, body) = app.get(&c, &uri, Some("bytes=90-")).await;
    assert_eq!(st, StatusCode::PARTIAL_CONTENT);
    assert_eq!(body, &data[90..]);
    assert!(wait_received(&app.store, id).await);
    assert_eq!(app.list_item(&c, id).await["received"], true);
}

#[tokio::test]
async fn file_marks_received_on_full_get() {
    let app = App::new().await;
    let c = app.cookie().await;
    let id = app.add_job("done", Some(now_epoch() - 60), None);
    std::fs::write(app.store.zip_path(id), b"0123456789").unwrap();
    let (st, _, _) = app
        .get(&c, &format!("/api/downloads/{id}/file"), None)
        .await;
    assert_eq!(st, StatusCode::OK);
    assert!(wait_received(&app.store, id).await);
}

/// 本物の hyper 越しに全体を受け取ると印が付く。hyper は Content-Length 分を書き終えると本文の
/// ストリームを末尾（None）まで読まずに捨てるので、oneshot で collect するテストでは見抜けない。
/// 接続は keep-alive のまま開けておく（切断で終わったのではないことを確かめる）
#[tokio::test]
async fn file_marks_received_over_real_http_keepalive() {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    let app = App::new().await;
    let c = app.cookie().await;
    let id = app.add_job("done", Some(now_epoch() - 60), None);
    let body: Vec<u8> = (0..200_000u32).map(|i| (i % 251) as u8).collect();
    std::fs::write(app.store.zip_path(id), &body).unwrap();

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let router = app.router.clone();
    tokio::spawn(async move {
        axum::serve(
            listener,
            router.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .unwrap();
    });

    let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
    let req =
        format!("GET /api/downloads/{id}/file HTTP/1.1\r\nHost: {addr}\r\nCookie: {c}\r\n\r\n");
    s.write_all(req.as_bytes()).await.unwrap();
    let mut buf = Vec::new();
    let mut chunk = vec![0u8; 65536];
    let head_end = loop {
        let n = s.read(&mut chunk).await.unwrap();
        assert!(n > 0, "応答の途中で切れた");
        buf.extend_from_slice(&chunk[..n]);
        if let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break p + 4;
        }
    };
    let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    while buf.len() - head_end < body.len() {
        let n = s.read(&mut chunk).await.unwrap();
        assert!(n > 0, "本文の途中で切れた");
        buf.extend_from_slice(&chunk[..n]);
    }
    assert_eq!(&buf[head_end..], &body[..]);
    assert!(wait_received(&app.store, id).await);
    drop(s);
}

#[tokio::test]
async fn delete_removes_row_and_files() {
    let app = App::new().await;
    let c = app.cookie().await;
    let now = now_epoch();
    let done = app.add_job("done", Some(now - 60), None);
    std::fs::write(app.store.zip_path(done), b"zz").unwrap();
    app.store.mark_received(done).unwrap();
    let (st, _) = app.delete(&c, &format!("/api/downloads/{done}")).await;
    assert_eq!(st, StatusCode::NO_CONTENT);
    assert!(!app.store.zip_path(done).exists());
    assert!(!app.store.is_received(done));
    assert_eq!(app.list_item(&c, done).await, Value::Null);
    let n: i64 = app
        .conn()
        .query_row("SELECT count(*) FROM jobs WHERE id = ?1", [done], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(n, 0);
    // 2 回目は無い
    let (st, v) = app.delete(&c, &format!("/api/downloads/{done}")).await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    assert_eq!(v["error"], "not_found");

    // 失敗・取り消しも消せる
    let failed = app.add_job("failed", Some(now - 10), Some("x"));
    let (st, _) = app.delete(&c, &format!("/api/downloads/{failed}")).await;
    assert_eq!(st, StatusCode::NO_CONTENT);
    let cancelled = app.add_job("cancelled", Some(now - 10), None);
    let (st, _) = app.delete(&c, &format!("/api/downloads/{cancelled}")).await;
    assert_eq!(st, StatusCode::NO_CONTENT);
}

#[tokio::test]
async fn delete_rejects_live_and_other_types() {
    let app = App::new().await;
    let c = app.cookie().await;
    let queued = app.add_job("queued", None, None);
    std::fs::write(app.store.part_path(queued), b"x").unwrap();
    let (st, v) = app.delete(&c, &format!("/api/downloads/{queued}")).await;
    assert_eq!(st, StatusCode::CONFLICT);
    assert_eq!(v["error"], "not_terminal");
    assert!(
        app.store.part_path(queued).exists(),
        "作成中のものは消さない"
    );

    let conn = app.conn();
    conn.execute(
        "INSERT INTO jobs (type, payload, state, created_at, finished_at)
         VALUES ('scan', '{}', 'done', ?1, ?1)",
        params![now_epoch() - 60],
    )
    .unwrap();
    let scan = conn.last_insert_rowid();
    let (st, _) = app.delete(&c, &format!("/api/downloads/{scan}")).await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    let n: i64 = conn
        .query_row("SELECT count(*) FROM jobs WHERE id = ?1", [scan], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(n, 1, "別種別のジョブは消さない");
    let (st, _) = app.delete(&c, "/api/downloads/99999").await;
    assert_eq!(st, StatusCode::NOT_FOUND);
}

/// If-Range が今の ETag と一致するときだけ Range を使う。zip が別の実体に替わったら（id の再利用など）
/// 古い ETag での再開は全体を返す
#[tokio::test]
async fn file_honors_if_range() {
    let app = App::new().await;
    let c = app.cookie().await;
    let id = app.add_job("done", Some(now_epoch() - 60), None);
    let path = app.store.zip_path(id);
    std::fs::write(&path, b"0123456789").unwrap();
    let uri = format!("/api/downloads/{id}/file");
    let (st, h, _) = app.get(&c, &uri, None).await;
    assert_eq!(st, StatusCode::OK);
    let etag = h[header::ETAG].to_str().unwrap().to_owned();

    let (st, _, body) = app
        .get_with(&c, &uri, &[("range", "bytes=5-"), ("if-range", &etag)])
        .await;
    assert_eq!(st, StatusCode::PARTIAL_CONTENT);
    assert_eq!(body, b"56789");

    for other in ["\"download-other\"", "Sun, 06 Dec 2026 00:00:00 GMT"] {
        let (st, _, body) = app
            .get_with(&c, &uri, &[("range", "bytes=5-"), ("if-range", other)])
            .await;
        assert_eq!(st, StatusCode::OK, "{other}");
        assert_eq!(body, b"0123456789");
    }
    let weak = format!("W/{etag}");
    let (st, _, _) = app
        .get_with(&c, &uri, &[("range", "bytes=5-"), ("if-range", &weak)])
        .await;
    assert_eq!(st, StatusCode::OK, "弱い ETag は一致とみなさない");

    // 同じ大きさの別の zip に替わる（inode が変わる）と ETag も変わり、古い ETag の再開は全体を返す
    let tmp = path.with_extension("new");
    std::fs::write(&tmp, b"abcdefghij").unwrap();
    std::fs::rename(&tmp, &path).unwrap();
    let (st, h, body) = app
        .get_with(&c, &uri, &[("range", "bytes=5-"), ("if-range", &etag)])
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body, b"abcdefghij");
    assert_ne!(h[header::ETAG].to_str().unwrap(), etag);
}
