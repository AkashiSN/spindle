//! ローカル画面の HTTP（`spindle-agent ui`）の安全: 入口の乱数、セッション Cookie、Host の許可リスト、CSRF、ヘッダ

use std::sync::Arc;

#[cfg(feature = "fake")]
use agent_proto::{CatalogAlbum, CatalogResponse};
use axum::body::Body;
use axum::http::{header, Method, Request, Response, StatusCode};
use spindle_agent::catalog::CatalogStore;
#[cfg(feature = "fake")]
use spindle_agent::server::fake::FakeServer;
use spindle_agent::server::Server;
use spindle_agent::state::{ServerInfo, State, StateFile};
use spindle_agent::sync::Paths;
use spindle_agent::ui::{router, UiState};
use spindle_agent::Error;
use tower::ServiceExt;

const PORT: u16 = 48765;

struct Env {
    _dir: tempfile::TempDir,
    state: Arc<UiState>,
}

type Factory = Box<dyn Fn() -> spindle_agent::Result<Box<dyn Server>> + Send + Sync>;

fn no_server() -> Factory {
    Box::new(|| Err(Error::Stop("サーバに繋がない試験".to_owned())))
}

fn env() -> Env {
    env_with(no_server(), "cloudflared".into())
}

fn env_with(server_factory: Factory, cloudflared: std::path::PathBuf) -> Env {
    let dir = tempfile::tempdir().unwrap();
    let state_dir = dir.path().join("state");
    let root = dir.path().join("root");
    std::fs::create_dir_all(&state_dir).unwrap();
    std::fs::create_dir_all(&root).unwrap();
    let store = Arc::new(spindle_agent::rips::store::StagingStore::new(&state_dir));
    let events = spindle_agent::rips::events::EventBus::new();
    let (trash, cleanup) = spindle_agent::ui::new_cleanup(&state_dir, &store, &events, None);
    let send = spindle_agent::ui::new_send_queue(
        &store,
        Arc::new(no_server()),
        &events,
        None,
        Vec::new(),
        None,
    );
    let state = Arc::new(UiState {
        port: PORT,
        session: "ab".repeat(32),
        catalog: CatalogStore::new(&state_dir),
        store,
        rips: None,
        events,
        send,
        trash,
        cleanup,
        musicbrainz: None,
        coverart: None,
        tools: spindle_agent::tools::detect(),
        settings: Arc::new(spindle_agent::rips::settings::RipSettingsStore::new(
            &state_dir,
        )),
        progress: Arc::default(),
        paths: Paths { state_dir, root },
        refresh_lock: Arc::default(),
        login_lock: Arc::default(),
        server_factory,
        cloudflared,
    });
    Env { _dir: dir, state }
}

fn host() -> String {
    format!("127.0.0.1:{PORT}")
}

fn cookie(e: &Env) -> String {
    format!("spindle_agent_{PORT}={}", e.state.session)
}

fn get(uri: &str) -> axum::http::request::Builder {
    Request::builder().method(Method::GET).uri(uri)
}

async fn send(e: &Env, req: Request<Body>) -> Response<Body> {
    router(e.state.clone()).oneshot(req).await.unwrap()
}

async fn json(res: Response<Body>) -> serde_json::Value {
    let b = axum::body::to_bytes(res.into_body(), 1 << 20)
        .await
        .unwrap();
    serde_json::from_slice(&b).unwrap()
}

#[tokio::test]
async fn launch_url_sets_cookie_and_redirects() {
    let e = env();
    let req = get(&format!("/?k={}", e.state.session))
        .header(header::HOST, host())
        .body(Body::empty())
        .unwrap();
    let res = send(&e, req).await;
    assert_eq!(res.status(), StatusCode::FOUND);
    assert_eq!(res.headers().get(header::LOCATION).unwrap(), "/");
    let sc = res
        .headers()
        .get(header::SET_COOKIE)
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    assert!(
        sc.starts_with(&format!("spindle_agent_{PORT}={};", e.state.session)),
        "{sc}"
    );
    assert!(sc.contains("HttpOnly"), "{sc}");
    assert!(sc.contains("SameSite=Strict"), "{sc}");
    assert!(sc.contains("Path=/"), "{sc}");
    assert!(!sc.contains("Secure"), "{sc}");
    // 渡された Cookie で API に入れる
    let req = get("/api/local/status")
        .header(header::HOST, host())
        .header(header::COOKIE, sc.split(';').next().unwrap())
        .body(Body::empty())
        .unwrap();
    assert_eq!(send(&e, req).await.status(), StatusCode::OK);
}

#[tokio::test]
async fn launch_url_with_wrong_key_is_forbidden() {
    let e = env();
    for k in ["cd".repeat(32), String::new(), "ab".repeat(31)] {
        let req = get(&format!("/?k={k}"))
            .header(header::HOST, host())
            .body(Body::empty())
            .unwrap();
        let res = send(&e, req).await;
        assert_eq!(res.status(), StatusCode::FORBIDDEN, "k={k}");
        assert!(res.headers().get(header::SET_COOKIE).is_none());
    }
    // 正しい乱数でも Host が違えば入れない（DNS rebinding）
    let req = get(&format!("/?k={}", e.state.session))
        .header(header::HOST, format!("evil.example:{PORT}"))
        .body(Body::empty())
        .unwrap();
    let res = send(&e, req).await;
    assert_eq!(res.status(), StatusCode::FORBIDDEN);
    assert!(res.headers().get(header::SET_COOKIE).is_none());
}

#[tokio::test]
async fn api_requires_session_cookie() {
    let e = env();
    // Cookie なし
    let req = get("/api/local/status")
        .header(header::HOST, host())
        .body(Body::empty())
        .unwrap();
    let res = send(&e, req).await;
    assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(json(res).await["error"], "session");
    // 違う値・別のポートの Cookie
    for c in [
        format!("spindle_agent_{PORT}={}", "cd".repeat(32)),
        format!("spindle_agent_1={}", e.state.session),
        format!("xspindle_agent_{PORT}={}", e.state.session),
    ] {
        let req = get("/api/local/status")
            .header(header::HOST, host())
            .header(header::COOKIE, c.clone())
            .body(Body::empty())
            .unwrap();
        assert_eq!(
            send(&e, req).await.status(),
            StatusCode::UNAUTHORIZED,
            "{c}"
        );
    }
    // 存在しない経路も Cookie なしでは 401（経路の有無を漏らさない）
    let req = get("/api/local/nope")
        .header(header::HOST, host())
        .body(Body::empty())
        .unwrap();
    assert_eq!(send(&e, req).await.status(), StatusCode::UNAUTHORIZED);
    // 正しい Cookie（他の Cookie と並んでいても）
    let req = get("/api/local/status")
        .header(header::HOST, format!("localhost:{PORT}"))
        .header(header::COOKIE, format!("a=1; {}; b=2", cookie(&e)))
        .body(Body::empty())
        .unwrap();
    let res = send(&e, req).await;
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(
        res.headers().get(header::CACHE_CONTROL).unwrap(),
        "no-store"
    );
    let v = json(res).await;
    assert!(v["server_url"].is_null(), "{v}");
    assert!(v["device_name"].is_null(), "{v}");
    assert!(v["catalog_fetched_at"].is_null(), "{v}");
    assert!(v["tools"]["cloudflared"].is_boolean(), "{v}");
}

#[tokio::test]
async fn status_reports_paired_server() {
    let e = env();
    let st = State {
        server: Some(ServerInfo {
            url: "https://spindle.example".into(),
            insecure_http: false,
            device_uuid: "u".into(),
            device_name: "Mac".into(),
        }),
        ..State::default()
    };
    StateFile::new(&e.state.paths.state_dir).save(&st).unwrap();
    let req = get("/api/local/status")
        .header(header::HOST, host())
        .header(header::COOKIE, cookie(&e))
        .body(Body::empty())
        .unwrap();
    let res = send(&e, req).await;
    assert_eq!(res.status(), StatusCode::OK);
    let v = json(res).await;
    assert_eq!(v["server_url"], "https://spindle.example");
    assert_eq!(v["device_name"], "Mac");
}

#[tokio::test]
async fn unknown_host_is_rejected() {
    let e = env();
    for h in [
        format!("evil.example:{PORT}"),
        "127.0.0.1:1".to_owned(),
        "127.0.0.1".to_owned(),
        format!("127.0.0.1:{PORT}.evil.example"),
        format!("[::1]:{PORT}"),
    ] {
        let req = get("/api/local/status")
            .header(header::HOST, h.clone())
            .header(header::COOKIE, cookie(&e))
            .body(Body::empty())
            .unwrap();
        let res = send(&e, req).await;
        assert_eq!(res.status(), StatusCode::FORBIDDEN, "{h}");
        assert_eq!(json(res).await["error"], "host", "{h}");
        // 静的な入口も同じ
        let req = get("/")
            .header(header::HOST, h.clone())
            .body(Body::empty())
            .unwrap();
        assert_eq!(send(&e, req).await.status(), StatusCode::FORBIDDEN, "{h}");
    }
    // Host が無い
    let req = get("/api/local/status")
        .header(header::COOKIE, cookie(&e))
        .body(Body::empty())
        .unwrap();
    assert_eq!(send(&e, req).await.status(), StatusCode::FORBIDDEN);
}

fn post(e: &Env, extra: &[(&str, &str)]) -> Request<Body> {
    let mut b = Request::builder()
        .method(Method::POST)
        .uri("/api/local/catalog/refresh")
        .header(header::HOST, host())
        .header(header::COOKIE, cookie(e));
    for (k, v) in extra {
        b = b.header(*k, *v);
    }
    b.body(Body::empty()).unwrap()
}

#[tokio::test]
async fn foreign_origin_post_is_rejected() {
    let e = env();
    let other_port = format!("http://127.0.0.1:{}", PORT + 1);
    let https_own = format!("https://127.0.0.1:{PORT}");
    for origin in [
        "https://evil.example",
        "null",
        other_port.as_str(),
        https_own.as_str(),
    ] {
        let res = send(&e, post(&e, &[("origin", origin)])).await;
        assert_eq!(res.status(), StatusCode::FORBIDDEN, "{origin}");
        assert_eq!(json(res).await["error"], "csrf", "{origin}");
    }
    // Origin が違えば Sec-Fetch-Site が same-origin でも拒否
    let res = send(
        &e,
        post(
            &e,
            &[
                ("origin", "https://evil.example"),
                ("sec-fetch-site", "same-origin"),
            ],
        ),
    )
    .await;
    assert_eq!(res.status(), StatusCode::FORBIDDEN);
    // Origin も Sec-Fetch-Site も無い
    let res = send(&e, post(&e, &[])).await;
    assert_eq!(res.status(), StatusCode::FORBIDDEN);
    assert_eq!(json(res).await["error"], "csrf");
    // Sec-Fetch-Site が cross-site / same-site
    for s in ["cross-site", "same-site"] {
        let res = send(&e, post(&e, &[("sec-fetch-site", s)])).await;
        assert_eq!(res.status(), StatusCode::FORBIDDEN, "{s}");
    }
    // Cookie が無ければ CSRF より先に 401
    let req = Request::builder()
        .method(Method::POST)
        .uri("/api/local/catalog/refresh")
        .header(header::HOST, host())
        .header("origin", format!("http://127.0.0.1:{PORT}"))
        .body(Body::empty())
        .unwrap();
    assert_eq!(send(&e, req).await.status(), StatusCode::UNAUTHORIZED);
}

#[cfg(feature = "fake")]
#[tokio::test]
async fn same_origin_post_passes_guard() {
    // 偽のサーバ（ペア済み）で更新が通る
    let e = env_with(
        fake_factory(vec![album(1, None)], vec![]),
        "cloudflared".into(),
    );
    pair(&e);
    let own = format!("http://127.0.0.1:{PORT}");
    let own_localhost = format!("http://localhost:{PORT}");
    let passes = |res: &Response<Body>| res.status() == StatusCode::OK;
    let res = send(&e, post(&e, &[("origin", own.as_str())])).await;
    assert!(passes(&res), "{}", res.status());
    for s in ["same-origin", "none"] {
        let res = send(&e, post(&e, &[("sec-fetch-site", s)])).await;
        assert!(passes(&res), "{s}: {}", res.status());
    }
    // localhost で開いたときは localhost の origin が自分
    let mut req = post(&e, &[("origin", own_localhost.as_str())]);
    req.headers_mut()
        .insert(header::HOST, format!("localhost:{PORT}").parse().unwrap());
    let res = send(&e, req).await;
    assert!(passes(&res), "{}", res.status());
    // 127.0.0.1 で開いて origin が localhost なら別の origin
    let res = send(&e, post(&e, &[("origin", own_localhost.as_str())])).await;
    assert_eq!(res.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn responses_have_no_cors_and_no_referrer() {
    let e = env();
    let reqs = vec![
        get("/api/local/status")
            .header(header::HOST, host())
            .header(header::COOKIE, cookie(&e))
            .header("origin", "https://evil.example")
            .body(Body::empty())
            .unwrap(),
        get("/api/local/status")
            .header(header::HOST, host())
            .body(Body::empty())
            .unwrap(),
        get(&format!("/?k={}", e.state.session))
            .header(header::HOST, host())
            .body(Body::empty())
            .unwrap(),
        get("/")
            .header(header::HOST, host())
            .body(Body::empty())
            .unwrap(),
        get("/")
            .header(header::HOST, "evil.example")
            .body(Body::empty())
            .unwrap(),
        Request::builder()
            .method(Method::OPTIONS)
            .uri("/api/local/status")
            .header(header::HOST, host())
            .header("origin", "https://evil.example")
            .header("access-control-request-method", "POST")
            .body(Body::empty())
            .unwrap(),
    ];
    for req in reqs {
        let uri = req.uri().clone();
        let res = send(&e, req).await;
        let h = res.headers();
        assert!(
            !h.keys().any(|k| k.as_str().starts_with("access-control-")),
            "{uri}: {h:?}"
        );
        assert_eq!(h.get("referrer-policy").unwrap(), "no-referrer", "{uri}");
        assert_eq!(h.get("x-content-type-options").unwrap(), "nosniff", "{uri}");
        assert_eq!(h.get("x-frame-options").unwrap(), "DENY", "{uri}");
        assert_eq!(
            h.get("content-security-policy").unwrap(),
            "frame-ancestors 'none'",
            "{uri}"
        );
    }
}

#[tokio::test]
async fn static_entry_without_bundle_is_a_placeholder() {
    let e = env();
    // SPA が同梱されていなくても落ちない（Task 5 で中身が入る）
    let req = get("/")
        .header(header::HOST, host())
        .body(Body::empty())
        .unwrap();
    let res = send(&e, req).await;
    assert!(
        res.status() == StatusCode::OK || res.status() == StatusCode::NOT_FOUND,
        "{}",
        res.status()
    );
}

fn pair(e: &Env) {
    let st = State {
        server: Some(ServerInfo {
            url: "https://spindle.example".into(),
            insecure_http: false,
            device_uuid: "u".into(),
            device_name: "Mac".into(),
        }),
        ..State::default()
    };
    StateFile::new(&e.state.paths.state_dir).save(&st).unwrap();
}

fn h(c: char) -> String {
    c.to_string().repeat(64)
}

#[cfg(feature = "fake")]
fn album(id: i64, art: Option<String>) -> CatalogAlbum {
    CatalogAlbum {
        id,
        category: "music".into(),
        albumartist: "A".into(),
        album: format!("Album{id}"),
        date: None,
        catalog_numbers: vec![],
        barcodes: vec![],
        artwork: art,
        tracks: vec![],
    }
}

/// 呼ばれるたびに偽のサーバを作る（呼び出しごとに新しい状態から始める）
#[cfg(feature = "fake")]
fn fake_factory(albums: Vec<CatalogAlbum>, arts: Vec<(String, Vec<u8>)>) -> Factory {
    Box::new(move || {
        let s = FakeServer::new("u");
        s.set_catalog(CatalogResponse {
            generated_at: 1,
            albums: albums.clone(),
        });
        for (k, v) in &arts {
            s.set_artwork(k, v);
        }
        Ok(Box::new(s) as Box<dyn Server>)
    })
}

fn authed(method: Method, uri: &str) -> axum::http::request::Builder {
    Request::builder()
        .method(method)
        .uri(uri)
        .header(header::HOST, host())
        .header(
            header::COOKIE,
            format!("spindle_agent_{PORT}={}", "ab".repeat(32)),
        )
        .header("sec-fetch-site", "same-origin")
}

fn post_to(uri: &str) -> Request<Body> {
    authed(Method::POST, uri).body(Body::empty()).unwrap()
}

fn get_authed(uri: &str) -> Request<Body> {
    authed(Method::GET, uri).body(Body::empty()).unwrap()
}

#[tokio::test]
async fn catalog_is_empty_before_first_refresh() {
    let e = env();
    let res = send(&e, get_authed("/api/local/catalog")).await;
    assert_eq!(res.status(), StatusCode::OK);
    let v = json(res).await;
    assert!(v["fetched_at"].is_null(), "{v}");
    assert_eq!(v["albums"], serde_json::json!([]));
}

#[cfg(feature = "fake")]
#[tokio::test]
async fn refresh_then_catalog_and_artwork_are_served() {
    let e = env_with(
        fake_factory(
            vec![album(1, Some(h('a')))],
            vec![(h('a'), b"WEBP".to_vec())],
        ),
        "cloudflared".into(),
    );
    pair(&e);
    let res = send(&e, post_to("/api/local/catalog/refresh")).await;
    assert_eq!(res.status(), StatusCode::OK);
    let v = json(res).await;
    assert_eq!(v["changed"], true);
    assert_eq!(v["albums"], 1);
    assert_eq!(v["thumbs_fetched"], 1);
    assert_eq!(v["thumbs_failed"], 0);

    let res = send(&e, get_authed("/api/local/catalog")).await;
    let v = json(res).await;
    assert!(v["fetched_at"].is_i64(), "{v}");
    assert_eq!(v["albums"].as_array().unwrap().len(), 1);
    assert_eq!(v["albums"][0]["artwork"], h('a'));

    let res = send(&e, get_authed(&format!("/api/local/artwork/{}", h('a')))).await;
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(
        res.headers().get(header::CONTENT_TYPE).unwrap(),
        "image/webp"
    );
    assert_eq!(
        res.headers().get(header::CACHE_CONTROL).unwrap(),
        "private, max-age=31536000, immutable"
    );
    let b = axum::body::to_bytes(res.into_body(), 1 << 20)
        .await
        .unwrap();
    assert_eq!(&b[..], b"WEBP");
    // 取っていない画像は 404
    let res = send(&e, get_authed(&format!("/api/local/artwork/{}", h('b')))).await;
    assert_eq!(res.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn refresh_reports_access_login() {
    let e = env_with(
        Box::new(|| {
            Err(Error::AccessLogin {
                app: "https://spindle.example".to_owned(),
            })
        }),
        "cloudflared".into(),
    );
    pair(&e);
    let res = send(&e, post_to("/api/local/catalog/refresh")).await;
    assert_eq!(res.status(), StatusCode::CONFLICT);
    let v = json(res).await;
    assert_eq!(v["error"], "access_login");
    assert_eq!(v["app"], "https://spindle.example");
}

#[tokio::test]
async fn refresh_reports_access_tool_missing() {
    let e = env_with(
        Box::new(|| {
            Err(Error::AccessToolMissing {
                app: "https://spindle.example".to_owned(),
                program: "cloudflared".to_owned(),
            })
        }),
        "cloudflared".into(),
    );
    pair(&e);
    let res = send(&e, post_to("/api/local/catalog/refresh")).await;
    assert_eq!(res.status(), StatusCode::CONFLICT);
    let v = json(res).await;
    assert_eq!(v["error"], "access_login");
    assert_eq!(v["app"], "https://spindle.example");
    assert_eq!(v["tool_missing"], true);
}

#[tokio::test]
async fn catalog_unreadable_json_is_reported() {
    let e = env();
    std::fs::write(e.state.paths.state_dir.join("catalog.json"), b"{ broken").unwrap();
    let res = send(&e, get_authed("/api/local/catalog")).await;
    assert_eq!(res.status(), StatusCode::OK);
    let v = json(res).await;
    assert_eq!(v["unreadable"], true);
    assert!(v["fetched_at"].is_null());
    assert_eq!(v["albums"].as_array().unwrap().len(), 0);
}

#[tokio::test]
async fn refresh_without_pairing_is_not_paired() {
    let e = env();
    let res = send(&e, post_to("/api/local/catalog/refresh")).await;
    assert_eq!(res.status(), StatusCode::CONFLICT);
    assert_eq!(json(res).await["error"], "not_paired");
    let res = send(&e, post_to("/api/local/access/login")).await;
    assert_eq!(res.status(), StatusCode::CONFLICT);
    assert_eq!(json(res).await["error"], "not_paired");
}

#[tokio::test]
async fn refresh_server_failure_is_bad_gateway() {
    let e = env();
    pair(&e);
    let res = send(&e, post_to("/api/local/catalog/refresh")).await;
    assert_eq!(res.status(), StatusCode::BAD_GATEWAY);
    assert_eq!(json(res).await["error"], "server");
}

#[tokio::test]
async fn concurrent_refresh_is_busy() {
    let e = env();
    pair(&e);
    let _held = e.state.refresh_lock.lock().await;
    let res = send(&e, post_to("/api/local/catalog/refresh")).await;
    assert_eq!(res.status(), StatusCode::CONFLICT);
    assert_eq!(json(res).await["error"], "busy");
}

#[tokio::test]
async fn artwork_rejects_traversal() {
    let e = env();
    std::fs::write(e.state.paths.state_dir.join("catalog.json"), b"{}").unwrap();
    for p in [
        "..%2Fcatalog.json",
        "..%2f..%2fcatalog.json",
        "abc",
        &format!("{}.webp", h('a')),
        &format!("{}%2F..", h('a')),
    ] {
        let res = send(&e, get_authed(&format!("/api/local/artwork/{p}"))).await;
        assert_eq!(res.status(), StatusCode::NOT_FOUND, "{p}");
    }
}

#[cfg(unix)]
fn script(dir: &std::path::Path, body: &str) -> std::path::PathBuf {
    let p = dir.join("cloudflared");
    write_executable(&p, &format!("#!/bin/sh\n{body}\n"));
    p
}

#[cfg(unix)]
#[tokio::test]
async fn access_login_runs_cloudflared_and_checks_exit_code() {
    let tools = tempfile::tempdir().unwrap();
    let log = tools.path().join("args");
    let ok = script(
        tools.path(),
        &format!("echo \"$@\" > {}; echo SECRET_TOKEN", log.display()),
    );
    let e = env_with(no_server(), ok);
    pair(&e);
    let res = send(&e, post_to("/api/local/access/login")).await;
    assert_eq!(res.status(), StatusCode::OK);
    let b = axum::body::to_bytes(res.into_body(), 1 << 20)
        .await
        .unwrap();
    assert!(!String::from_utf8_lossy(&b).contains("SECRET_TOKEN"));
    assert_eq!(
        std::fs::read_to_string(&log).unwrap().trim(),
        "access login https://spindle.example"
    );

    let ng = script(tools.path(), "echo boom >&2; exit 3");
    let e = env_with(no_server(), ng);
    pair(&e);
    let res = send(&e, post_to("/api/local/access/login")).await;
    assert_eq!(res.status(), StatusCode::BAD_GATEWAY);
    let v = json(res).await;
    assert_eq!(v["error"], "server");
    assert!(v["message"].as_str().unwrap().contains("boom"), "{v}");
}

/// 要求の future を落としても、blocking の仕事が終わるまで次の要求は busy
async fn post_status(st: &Arc<UiState>, uri: &str) -> StatusCode {
    router(st.clone())
        .oneshot(post_to(uri))
        .await
        .unwrap()
        .status()
}

async fn eventually_ok(st: &Arc<UiState>, uri: &str) {
    for _ in 0..100 {
        if post_status(st, uri).await == StatusCode::OK {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    panic!("{uri} が通らない");
}

#[cfg(feature = "fake")]
#[tokio::test]
async fn refresh_stays_exclusive_after_request_cancel() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc;
    use std::sync::Mutex;
    let (tx, rx) = mpsc::channel::<()>();
    let rx = Mutex::new(rx);
    let entered = Arc::new(AtomicBool::new(false));
    let entered2 = entered.clone();
    let inner = fake_factory(vec![album(1, None)], vec![]);
    let e = env_with(
        Box::new(move || {
            entered2.store(true, Ordering::SeqCst);
            // 最初の 1 回だけ待つ。放す側が drop されたら素通り
            let _ = rx.lock().map(|r| r.recv());
            inner()
        }),
        "cloudflared".into(),
    );
    pair(&e);
    let st = e.state.clone();
    let first = tokio::spawn({
        let st = st.clone();
        async move { post_status(&st, "/api/local/catalog/refresh").await }
    });
    while !entered.load(Ordering::SeqCst) {
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    first.abort();
    let _ = first.await;
    assert_eq!(
        post_status(&st, "/api/local/catalog/refresh").await,
        StatusCode::CONFLICT
    );
    tx.send(()).unwrap();
    drop(tx);
    eventually_ok(&st, "/api/local/catalog/refresh").await;
}

#[cfg(unix)]
#[tokio::test]
async fn access_login_is_exclusive_even_after_request_cancel() {
    let tools = tempfile::tempdir().unwrap();
    let flag = tools.path().join("go");
    let prog = script(
        tools.path(),
        &format!(
            "touch {s}; while [ ! -f {f} ]; do sleep 0.05; done",
            s = tools.path().join("started").display(),
            f = flag.display()
        ),
    );
    let e = env_with(no_server(), prog);
    pair(&e);
    let st = e.state.clone();
    let first = tokio::spawn({
        let st = st.clone();
        async move { post_status(&st, "/api/local/access/login").await }
    });
    while !tools.path().join("started").exists() {
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    first.abort();
    let _ = first.await;
    assert_eq!(
        post_status(&st, "/api/local/access/login").await,
        StatusCode::CONFLICT
    );
    std::fs::write(&flag, b"").unwrap();
    eventually_ok(&st, "/api/local/access/login").await;
}

#[cfg(unix)]
/// 実行するスクリプトを子のプロセス（sh）に書かせる。試験は並列に走るので、このプロセスが書き込みの fd を
/// 持っている間に別の試験が fork すると、その子が exec するまでの間こちらの exec が ETXTBSY で落ちる
fn write_executable(path: &std::path::Path, content: &str) {
    use std::io::Write;
    let mut child = std::process::Command::new("/bin/sh")
        .args(["-c", "cat > \"$1\" && chmod 755 \"$1\"", "sh"])
        .arg(path)
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(content.as_bytes())
        .unwrap();
    assert!(child.wait().unwrap().success(), "{}", path.display());
}
