//! ローカル画面の HTTP（`spindle-agent ui`）の安全: 入口の乱数、セッション Cookie、Host の許可リスト、CSRF、ヘッダ

use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Method, Request, Response, StatusCode};
use spindle_agent::catalog::CatalogStore;
use spindle_agent::state::{ServerInfo, State, StateFile};
use spindle_agent::sync::Paths;
use spindle_agent::ui::{router, UiState};
use tower::ServiceExt;

const PORT: u16 = 48765;

struct Env {
    _dir: tempfile::TempDir,
    state: Arc<UiState>,
}

fn env() -> Env {
    let dir = tempfile::tempdir().unwrap();
    let state_dir = dir.path().join("state");
    let root = dir.path().join("root");
    std::fs::create_dir_all(&state_dir).unwrap();
    std::fs::create_dir_all(&root).unwrap();
    let state = Arc::new(UiState {
        port: PORT,
        session: "ab".repeat(32),
        catalog: CatalogStore::new(&state_dir),
        paths: Paths { state_dir, root },
        refresh_lock: tokio::sync::Mutex::new(()),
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

#[tokio::test]
async fn same_origin_post_passes_guard() {
    let e = env();
    // 経路の実装は Task 4。ここでは guard を通った（401 / 403 でない）ことだけを見る
    let own = format!("http://127.0.0.1:{PORT}");
    let own_localhost = format!("http://localhost:{PORT}");
    let passes = |res: &Response<Body>| {
        !matches!(
            res.status(),
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN
        )
    };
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
