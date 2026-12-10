//! ローカル画面の盤・下書き・照会・SSE の API（`/api/local/discs` など）

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{header, Method, Request, Response, StatusCode};
use spindle_agent::catalog::CatalogStore;
use spindle_agent::rips::events::{summary_of, EventBus, LocalEvent};
use spindle_agent::rips::manager::RipManager;
use spindle_agent::rips::settings::RipSettingsStore;
use spindle_agent::rips::store::{DiscId, NewDisc, StagingStore};
use spindle_agent::server::Server;
use spindle_agent::sync::Paths;
use spindle_agent::tools::{Tool, ToolInfo, ToolReport};
use spindle_agent::ui::{new_cleanup, new_send_queue, router, ServerFactory, UiState};
use spindle_agent::Error;
use spindle_cd::coverart::CoverArtClient;
use spindle_cd::device::DiscIds;
use spindle_cd::musicbrainz::MusicBrainzClient;
use spindle_cd::toc::Toc;
use tokio_stream::StreamExt;
use tower::ServiceExt;

const PORT: u16 = 48766;
/// 誰も待ち受けていないポート（上流の失敗の代わり）
const CLOSED: &str = "http://127.0.0.1:1/";

struct Env {
    _dir: tempfile::TempDir,
    state: Arc<UiState>,
}

struct Opts {
    tools: ToolReport,
    musicbrainz: Option<Arc<MusicBrainzClient>>,
    coverart: Option<Arc<CoverArtClient>>,
    rips: Option<Arc<RipManager>>,
}

fn info(tool: Tool, ok: bool) -> ToolInfo {
    ToolInfo {
        tool,
        path: ok.then(|| PathBuf::from("/x")),
        problem: None,
    }
}

fn tools(paranoia: bool, flac: bool) -> ToolReport {
    ToolReport {
        cd_paranoia: info(Tool::CdParanoia, paranoia),
        flac: info(Tool::Flac, flac),
        cloudflared: info(Tool::Cloudflared, false),
    }
}

fn no_server() -> ServerFactory {
    Box::new(|| -> spindle_agent::Result<Box<dyn Server>> {
        Err(Error::Stop("サーバに繋がない試験".to_owned()))
    })
}

fn opts() -> Opts {
    Opts {
        tools: tools(true, true),
        musicbrainz: None,
        coverart: None,
        rips: None,
    }
}

fn env() -> Env {
    env_with(opts())
}

fn env_with(o: Opts) -> Env {
    let dir = tempfile::tempdir().unwrap();
    let state_dir = dir.path().join("state");
    let root = dir.path().join("root");
    std::fs::create_dir_all(&state_dir).unwrap();
    std::fs::create_dir_all(&root).unwrap();
    let paths = Paths {
        state_dir: state_dir.clone(),
        root,
    };
    let store = Arc::new(StagingStore::new(&state_dir));
    let events = EventBus::new();
    let (trash, cleanup) = new_cleanup(&state_dir, &store, &events, o.rips.as_ref());
    let send = new_send_queue(
        &store,
        Arc::new(no_server()),
        &events,
        o.rips.as_ref(),
        Vec::new(),
        None,
    );
    let state = Arc::new(UiState {
        port: PORT,
        session: "cd".repeat(32),
        catalog: CatalogStore::new(&state_dir),
        paths,
        refresh_lock: Arc::default(),
        login_lock: Arc::default(),
        server_factory: Box::new(|| -> spindle_agent::Result<Box<dyn Server>> {
            Err(Error::Stop("サーバに繋がない試験".to_owned()))
        }),
        cloudflared: "cloudflared".into(),
        store,
        rips: o.rips,
        events,
        musicbrainz: o.musicbrainz,
        coverart: o.coverart,
        tools: o.tools,
        settings: Arc::new(RipSettingsStore::new(&state_dir)),
        progress: Arc::default(),
        send,
        trash,
        cleanup,
    });
    Env { _dir: dir, state }
}

fn host() -> String {
    format!("127.0.0.1:{PORT}")
}

fn cookie(e: &Env) -> String {
    format!("spindle_agent_{PORT}={}", e.state.session)
}

fn own_origin() -> String {
    format!("http://127.0.0.1:{PORT}")
}

fn get(e: &Env, uri: &str) -> Request<Body> {
    Request::builder()
        .method(Method::GET)
        .uri(uri)
        .header(header::HOST, host())
        .header(header::COOKIE, cookie(e))
        .body(Body::empty())
        .unwrap()
}

fn send_json(e: &Env, method: Method, uri: &str, body: &serde_json::Value) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(uri)
        .header(header::HOST, host())
        .header(header::COOKIE, cookie(e))
        .header("origin", own_origin())
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(serde_json::to_vec(body).unwrap()))
        .unwrap()
}

fn post(e: &Env, uri: &str) -> Request<Body> {
    Request::builder()
        .method(Method::POST)
        .uri(uri)
        .header(header::HOST, host())
        .header(header::COOKIE, cookie(e))
        .header("origin", own_origin())
        .body(Body::empty())
        .unwrap()
}

async fn send(e: &Env, req: Request<Body>) -> Response<Body> {
    router(e.state.clone()).oneshot(req).await.unwrap()
}

async fn json(res: Response<Body>) -> serde_json::Value {
    let b = axum::body::to_bytes(res.into_body(), 1 << 20)
        .await
        .unwrap();
    serde_json::from_slice(&b).unwrap_or_else(|err| panic!("{err}: {b:?}"))
}

fn toc() -> Toc {
    Toc::parse("1 3 30150 150 10150 20150").unwrap()
}

fn make_disc(e: &Env) -> DiscId {
    e.state
        .store
        .create(NewDisc {
            toc: toc(),
            ids: DiscIds::default(),
            drive_model: Some("TEST DRIVE".into()),
            host: "test-mac".into(),
            now: 10,
        })
        .unwrap()
        .id
}

fn metadata_json(tracks: u8) -> serde_json::Value {
    serde_json::json!({
        "source": "manual",
        "release_id": null,
        "release_group_id": null,
        "album": "アルバム",
        "album_artist": "歌手",
        "date": null,
        "label": null,
        "catalog_number": null,
        "barcode": null,
        "disc_no": 1,
        "disc_count": 1,
        "category": null,
        "tracks": (1..=tracks).map(|n| serde_json::json!({
            "number": n, "title": format!("曲 {n}"), "artist": "歌手", "mb": null
        })).collect::<Vec<_>>(),
    })
}

#[tokio::test]
async fn discs_api_requires_session() {
    let e = env();
    for uri in ["/api/local/discs", "/api/local/events"] {
        let req = Request::builder()
            .method(Method::GET)
            .uri(uri)
            .header(header::HOST, host())
            .body(Body::empty())
            .unwrap();
        let res = send(&e, req).await;
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED, "{uri}");
    }
    let res = send(&e, get(&e, "/api/local/discs")).await;
    assert_eq!(res.status(), StatusCode::OK);
    let v = json(res).await;
    assert_eq!(v["discs"], serde_json::json!([]));
    assert_eq!(v["broken"], serde_json::json!([]));
}

#[tokio::test]
async fn draft_put_requires_csrf() {
    let e = env();
    let id = make_disc(&e);
    let body = serde_json::json!({ "metadata": metadata_json(3), "typed": { "catno": "", "barcode": "" } });
    let req = Request::builder()
        .method(Method::PUT)
        .uri(format!("/api/local/discs/{id}/draft"))
        .header(header::HOST, host())
        .header(header::COOKIE, cookie(&e))
        .header("origin", "https://evil.example")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(serde_json::to_vec(&body).unwrap()))
        .unwrap();
    let res = send(&e, req).await;
    assert_eq!(res.status(), StatusCode::FORBIDDEN);
    assert_eq!(json(res).await["error"], "csrf");
    assert_eq!(e.state.store.load_draft(&id).unwrap().rev, 0);
}

#[tokio::test]
async fn draft_put_validates_against_toc() {
    let e = env();
    let id = make_disc(&e);
    let body = serde_json::json!({ "metadata": metadata_json(2), "typed": { "catno": "", "barcode": "" } });
    let res = send(
        &e,
        send_json(
            &e,
            Method::PUT,
            &format!("/api/local/discs/{id}/draft"),
            &body,
        ),
    )
    .await;
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    let v = json(res).await;
    assert_eq!(v["error"], "bad_request");
    assert!(v["message"].as_str().is_some_and(|m| !m.is_empty()), "{v}");
    assert_eq!(e.state.store.load_draft(&id).unwrap().rev, 0);
}

#[tokio::test]
async fn draft_put_bumps_rev_and_keeps_disc_json() {
    let e = env();
    let id = make_disc(&e);
    let before = e.state.store.load(&id).unwrap();
    let rev0 = e.state.store.load_draft(&id).unwrap().rev;
    let mut rx = e.state.events.subscribe();
    let body = serde_json::json!({
        "metadata": metadata_json(3),
        "typed": { "catno": "ABCD-1234", "barcode": "" }
    });
    let res = send(
        &e,
        send_json(
            &e,
            Method::PUT,
            &format!("/api/local/discs/{id}/draft"),
            &body,
        ),
    )
    .await;
    assert_eq!(res.status(), StatusCode::OK);
    let v = json(res).await;
    assert_eq!(v["rev"], rev0 + 1);
    assert_eq!(v["metadata"]["album"], "アルバム");
    assert_eq!(v["typed"]["catno"], "ABCD-1234");
    let d = e.state.store.load_draft(&id).unwrap();
    assert_eq!(d.rev, rev0 + 1);
    assert_eq!(d.metadata.tracks[1].title, "曲 2");
    let after = e.state.store.load(&id).unwrap();
    assert_eq!(after.updated_at, before.updated_at);
    assert_eq!(after, before);
    // 状態を持たない draft_saved だけを流す（Disc は流さない）
    match rx.try_recv().unwrap() {
        LocalEvent::DraftSaved { id: got, rev } => {
            assert_eq!(got, id);
            assert_eq!(rev, rev0 + 1);
        }
        other => panic!("{other:?}"),
    }
    assert!(rx.try_recv().is_err());
    // 2 回目でさらに 1 つ上がる
    let res = send(
        &e,
        send_json(
            &e,
            Method::PUT,
            &format!("/api/local/discs/{id}/draft"),
            &body,
        ),
    )
    .await;
    assert_eq!(json(res).await["rev"], rev0 + 2);
    // 詳細に出る
    let res = send(&e, get(&e, &format!("/api/local/discs/{id}"))).await;
    assert_eq!(res.status(), StatusCode::OK);
    let v = json(res).await;
    assert_eq!(v["summary"]["album"], "アルバム");
    assert_eq!(v["tracks"].as_array().unwrap().len(), 3);
    // 画面が照会に渡す TOC（そのまま読み直せる形）
    let toc_text = v["toc"].as_str().expect("toc は文字列");
    assert_eq!(Toc::parse(toc_text).unwrap().audio_tracks().count(), 3);
    assert_eq!(v["draft"]["rev"], rev0 + 2);
    assert!(v["report"].is_null(), "{v}");
    assert!(v["progress"].is_null(), "{v}");
}

#[tokio::test]
async fn draft_put_base_rev_precondition() {
    let e = env();
    let id = make_disc(&e);
    let uri = format!("/api/local/discs/{id}/draft");
    let rev0 = e.state.store.load_draft(&id).unwrap().rev;
    // 今の rev と同じ base_rev なら保存して rev+1
    let body = serde_json::json!({
        "metadata": metadata_json(3),
        "typed": { "catno": "", "barcode": "" },
        "base_rev": rev0,
    });
    let res = send(&e, send_json(&e, Method::PUT, &uri, &body)).await;
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(json(res).await["rev"], rev0 + 1);
    let saved = e.state.store.load_draft(&id).unwrap();
    // 古い rev からの保存は 409 draft_conflict で、下書きは変わらず、通知も流さない
    let mut rx = e.state.events.subscribe();
    let mut stale = metadata_json(3);
    stale["album"] = serde_json::json!("古い画面の名前");
    let body = serde_json::json!({
        "metadata": stale,
        "typed": { "catno": "", "barcode": "" },
        "base_rev": rev0,
    });
    let res = send(&e, send_json(&e, Method::PUT, &uri, &body)).await;
    assert_eq!(res.status(), StatusCode::CONFLICT);
    let v = json(res).await;
    assert_eq!(v["error"], "draft_conflict");
    assert_eq!(
        v["message"],
        "ほかの画面で下書きが保存されました。読み込み直しました"
    );
    assert_eq!(e.state.store.load_draft(&id).unwrap(), saved);
    assert!(rx.try_recv().is_err());
}

#[tokio::test]
async fn unknown_or_malformed_disc_is_404() {
    let e = env();
    for uri in [
        "/api/local/discs/0123456789abcdef",
        "/api/local/discs/not-an-id",
    ] {
        let res = send(&e, get(&e, uri)).await;
        assert_eq!(res.status(), StatusCode::NOT_FOUND, "{uri}");
    }
}

#[tokio::test]
async fn lookup_failure_maps_to_502_lookup_failed() {
    let mut o = opts();
    o.musicbrainz = Some(Arc::new(
        MusicBrainzClient::new(CLOSED, "spindle-agent-test/0", Duration::from_millis(1)).unwrap(),
    ));
    let e = env_with(o);
    let body = serde_json::json!({ "toc": "1 3 30150 150 10150 20150" });
    let res = send(
        &e,
        send_json(&e, Method::POST, "/api/local/cd/lookup", &body),
    )
    .await;
    assert_eq!(res.status(), StatusCode::BAD_GATEWAY);
    let v = json(res).await;
    assert_eq!(v["error"], "lookup_failed");
    assert!(v["message"].as_str().is_some_and(|m| !m.is_empty()), "{v}");

    // クライアントが無ければ 503
    let e = env();
    let res = send(
        &e,
        send_json(&e, Method::POST, "/api/local/cd/lookup", &body),
    )
    .await;
    assert_eq!(res.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(json(res).await["error"], "musicbrainz_unavailable");
}

#[tokio::test]
async fn events_stream_emits_disc_updates() {
    let e = env();
    let id = make_disc(&e);
    let res = send(&e, get(&e, "/api/local/events")).await;
    assert_eq!(res.status(), StatusCode::OK);
    assert!(res
        .headers()
        .get(header::CONTENT_TYPE)
        .unwrap()
        .to_str()
        .unwrap()
        .starts_with("text/event-stream"));
    let r = e.state.store.load(&id).unwrap();
    let d = e.state.store.load_draft(&id).unwrap();
    e.state.events.send(LocalEvent::Disc(summary_of(&r, &d)));
    let mut stream = res.into_body().into_data_stream();
    let mut seen = String::new();
    let found = tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(chunk) = stream.next().await {
            seen.push_str(&String::from_utf8_lossy(&chunk.unwrap()));
            if seen.contains("event: disc") && seen.contains(id.as_str()) {
                return true;
            }
        }
        false
    })
    .await;
    assert_eq!(found, Ok(true), "{seen}");
}

#[tokio::test]
async fn slow_events_client_gets_resync_after_lag() {
    let e = env();
    let id = make_disc(&e);
    let res = send(&e, get(&e, "/api/local/events")).await;
    assert_eq!(res.status(), StatusCode::OK);
    let r = e.state.store.load(&id).unwrap();
    let d = e.state.store.load_draft(&id).unwrap();
    // 本文を読まない間に容量（256）を超えて流す
    for _ in 0..300 {
        e.state.events.send(LocalEvent::Disc(summary_of(&r, &d)));
    }
    let mut stream = res.into_body().into_data_stream();
    let mut seen = String::new();
    let found = tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(chunk) = stream.next().await {
            seen.push_str(&String::from_utf8_lossy(&chunk.unwrap()));
            if seen.contains("event: resync") && seen.contains("event: disc") {
                return true;
            }
        }
        false
    })
    .await;
    assert_eq!(found, Ok(true), "{seen}");
    assert!(seen.contains("event: resync\ndata: {}"), "{seen}");
}

#[tokio::test]
async fn status_reports_missing_tools_with_hints() {
    let mut o = opts();
    o.tools = tools(true, false);
    let e = env_with(o);
    let res = send(&e, get(&e, "/api/local/status")).await;
    assert_eq!(res.status(), StatusCode::OK);
    let v = json(res).await;
    assert_eq!(v["cd_tools"]["flac"]["found"], false, "{v}");
    assert_eq!(v["cd_tools"]["flac"]["hint"], "brew install flac", "{v}");
    assert_eq!(v["cd_tools"]["cd_paranoia"]["found"], true, "{v}");
    assert_eq!(v["rip_settings"]["flac_compression"], 8, "{v}");
    assert_eq!(v["rip_settings"]["retry_on_mismatch"], 2, "{v}");
    assert!(v["rip_settings"]["fetched_at"].is_null(), "{v}");
    // 既存の欄はそのまま
    assert!(v["tools"]["cloudflared"].is_boolean(), "{v}");
}

#[tokio::test]
async fn status_without_rip_manager_reports_unavailable() {
    let e = env();
    let res = send(&e, get(&e, "/api/local/status")).await;
    let v = json(res).await;
    assert!(v["drive"].is_null(), "{v}");
    assert!(
        v["cd_unavailable"].as_str().is_some_and(|m| !m.is_empty()),
        "{v}"
    );
    // 取り込み・排出の操作は 503
    let res = send(&e, post(&e, "/api/local/drive/eject")).await;
    assert_eq!(res.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(json(res).await["error"], "cd_unavailable");
}

#[tokio::test]
async fn cover_rejects_non_mbid_with_400() {
    let e = env();
    let res = send(&e, get(&e, "/api/local/cd/cover/not-an-mbid")).await;
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    assert_eq!(json(res).await["error"], "bad_request");
    // クライアントが無ければ 503
    let res = send(
        &e,
        get(
            &e,
            "/api/local/cd/cover/5b11f4ce-a62d-471e-81fc-a69a8278c7da",
        ),
    )
    .await;
    assert_eq!(res.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(json(res).await["error"], "coverart_unavailable");
}

#[tokio::test]
async fn cover_upstream_failure_is_502() {
    let mut o = opts();
    o.coverart = Some(Arc::new(
        CoverArtClient::new(CLOSED, "spindle-agent-test/0").unwrap(),
    ));
    let e = env_with(o);
    let res = send(
        &e,
        get(
            &e,
            "/api/local/cd/cover/5b11f4ce-a62d-471e-81fc-a69a8278c7da",
        ),
    )
    .await;
    assert_eq!(res.status(), StatusCode::BAD_GATEWAY);
    assert_eq!(json(res).await["error"], "lookup_failed");
}

#[cfg(feature = "fake")]
fn fake_manager(paths: &Paths, store: Arc<StagingStore>, events: EventBus) -> Arc<RipManager> {
    use spindle_cd::fake::{self, FakeReader};
    fake_manager_with(
        paths,
        store,
        events,
        Arc::new(FakeReader::new(vec![fake::bytes(&fake::truth())])),
    )
}

#[cfg(feature = "fake")]
fn fake_manager_with(
    paths: &Paths,
    store: Arc<StagingStore>,
    events: EventBus,
    reader: Arc<dyn spindle_cd::rip::DiscReader>,
) -> Arc<RipManager> {
    use spindle_agent::rips::manager::ManagerConfig;
    use spindle_agent::rips::pipeline::PipelineParts;
    use spindle_cd::device::DriveState;
    use spindle_cd::fake::{self, FakeLookup, MemStore, ScriptedDrive};
    RipManager::new(ManagerConfig {
        drive: Arc::new(ScriptedDrive::new(
            DriveState::DiscOk,
            vec![fake::toc().unwrap()],
        )),
        device_path: Arc::new(|| Ok(PathBuf::from("/dev/fake"))),
        reader: Arc::new(move |_d: &std::path::Path| Arc::clone(&reader)),
        lookup: Arc::new(FakeLookup::verifying(&fake::truth()).unwrap()),
        table: None,
        offsets: Arc::new(MemStore::default()),
        pipeline: PipelineParts {
            store,
            flac: PathBuf::from("flac"),
            settings: Arc::new(RipSettingsStore::new(&paths.state_dir)),
            host: "test-mac".into(),
            events,
        },
        tools: tools(true, true),
        free_bytes: Arc::new(|_p: &std::path::Path| Ok(100 << 30)),
        // tick を回さないので取り込みは始まらない
    })
}

#[cfg(feature = "fake")]
#[tokio::test]
async fn cancel_without_rip_is_409_not_ripping() {
    let e = env();
    let m = fake_manager(
        &e.state.paths,
        Arc::clone(&e.state.store),
        e.state.events.clone(),
    );
    let state = Arc::new(UiState {
        port: e.state.port,
        session: e.state.session.clone(),
        catalog: CatalogStore::new(&e.state.paths.state_dir),
        paths: e.state.paths.clone(),
        refresh_lock: Arc::default(),
        login_lock: Arc::default(),
        server_factory: Box::new(|| -> spindle_agent::Result<Box<dyn Server>> {
            Err(Error::Stop("サーバに繋がない試験".to_owned()))
        }),
        cloudflared: "cloudflared".into(),
        store: Arc::clone(&e.state.store),
        rips: Some(m),
        events: e.state.events.clone(),
        musicbrainz: None,
        coverart: None,
        tools: tools(true, true),
        settings: Arc::new(RipSettingsStore::new(&e.state.paths.state_dir)),
        progress: Arc::default(),
        send: Arc::clone(&e.state.send),
        trash: Arc::clone(&e.state.trash),
        cleanup: Arc::clone(&e.state.cleanup),
    });
    let e = Env {
        _dir: e._dir,
        state,
    };
    let id = make_disc(&e);
    let res = send(&e, post(&e, &format!("/api/local/discs/{id}/cancel"))).await;
    assert_eq!(res.status(), StatusCode::CONFLICT);
    assert_eq!(json(res).await["error"], "not_ripping");
    // マネージャがあれば status の drive は null でなく、cd_unavailable は null
    let res = send(&e, get(&e, "/api/local/status")).await;
    let v = json(res).await;
    assert!(v["drive"].is_object(), "{v}");
    assert!(v["cd_unavailable"].is_null(), "{v}");
}

/// マネージャつきの画面
#[cfg(feature = "fake")]
fn env_with_manager(reader: Arc<dyn spindle_cd::rip::DiscReader>) -> (Env, Arc<RipManager>) {
    let e = env();
    let m = fake_manager_with(
        &e.state.paths,
        Arc::clone(&e.state.store),
        e.state.events.clone(),
        reader,
    );
    let state = Arc::new(UiState {
        port: e.state.port,
        session: e.state.session.clone(),
        catalog: CatalogStore::new(&e.state.paths.state_dir),
        paths: e.state.paths.clone(),
        refresh_lock: Arc::default(),
        login_lock: Arc::default(),
        server_factory: Box::new(|| -> spindle_agent::Result<Box<dyn Server>> {
            Err(Error::Stop("サーバに繋がない試験".to_owned()))
        }),
        cloudflared: "cloudflared".into(),
        store: Arc::clone(&e.state.store),
        rips: Some(Arc::clone(&m)),
        events: e.state.events.clone(),
        musicbrainz: None,
        coverart: None,
        tools: tools(true, true),
        settings: Arc::new(RipSettingsStore::new(&e.state.paths.state_dir)),
        progress: Arc::default(),
        send: Arc::clone(&e.state.send),
        trash: Arc::clone(&e.state.trash),
        cleanup: Arc::clone(&e.state.cleanup),
    });
    (
        Env {
            _dir: e._dir,
            state,
        },
        m,
    )
}

/// 取り消されるまで読み終えない
#[cfg(feature = "fake")]
struct HangingReader;

#[cfg(feature = "fake")]
impl spindle_cd::rip::DiscReader for HangingReader {
    fn read<'a>(
        &'a self,
        _toc: &'a Toc,
        _out: &'a std::path::Path,
        _progress: &'a (dyn Fn(u64, u64) + Send + Sync),
        token: &'a tokio_util::sync::CancellationToken,
    ) -> spindle_cd::BoxFuture<
        'a,
        Result<Vec<spindle_cd::riplog::TrackRead>, spindle_cd::rip::RipError>,
    > {
        Box::pin(async move {
            token.cancelled().await;
            Err(spindle_cd::rip::RipError::Cancelled)
        })
    }
}

#[cfg(feature = "fake")]
#[tokio::test]
async fn recheck_not_done_is_409() {
    let (e, _m) = env_with_manager(Arc::new(HangingReader));
    // 作ったばかりの盤は Reading（取り込みが終わっていない）
    let id = make_disc(&e);
    let res = send(&e, post(&e, &format!("/api/local/discs/{id}/recheck"))).await;
    assert_eq!(res.status(), StatusCode::CONFLICT);
    assert_eq!(json(res).await["error"], "not_done");
    // 無い盤は 404
    let res = send(&e, post(&e, "/api/local/discs/0123456789abcdef/recheck")).await;
    assert_eq!(res.status(), StatusCode::NOT_FOUND);
}

#[cfg(feature = "fake")]
#[tokio::test]
async fn recheck_busy_is_409() {
    let (e, m) = env_with_manager(Arc::new(HangingReader));
    let id = make_disc(&e);
    // ドライブの盤（fake::toc）の取り込みが始まり、読み取りで止まる
    m.tick(1_000).await;
    let ripping = m.busy_disc().expect("取り込みが始まっていない");
    assert_ne!(ripping, id);
    let res = send(&e, post(&e, &format!("/api/local/discs/{id}/recheck"))).await;
    assert_eq!(res.status(), StatusCode::CONFLICT);
    assert_eq!(json(res).await["error"], "busy");
    m.cancel(&ripping).unwrap();
    m.wait_idle().await;
}

#[tokio::test]
async fn recheck_without_rip_manager_is_503() {
    let e = env();
    let id = make_disc(&e);
    let res = send(&e, post(&e, &format!("/api/local/discs/{id}/recheck"))).await;
    assert_eq!(res.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(json(res).await["error"], "cd_unavailable");
}

#[cfg(feature = "fake")]
#[tokio::test]
async fn recheck_success_body() {
    use spindle_agent::rips::pipeline::{rip_disc, PipelineEnv};
    use spindle_cd::fake::{self, FakeDrive, FakeLookup, FakeReader, MemStore};
    spindle_cd::require_flac!();
    let (e, m) = env_with_manager(Arc::new(HangingReader));
    // 照会に失敗した取り込み済みの盤（画面のマネージャの照会は照合できる）
    let env = PipelineEnv {
        store: Arc::clone(&e.state.store),
        flac: PathBuf::from("flac"),
        settings: agent_proto::RipSettings::default(),
        host: "test-mac".into(),
        events: EventBus::new(),
    };
    let r = env
        .store
        .create(NewDisc {
            toc: fake::toc().unwrap(),
            ids: DiscIds::default(),
            drive_model: Some(fake::DRIVE.into()),
            host: "test-mac".into(),
            now: 10,
        })
        .unwrap();
    let core = env.core_env(
        &r.id,
        Arc::new(FakeReader::new(vec![fake::bytes(&fake::truth())])),
        Arc::new(FakeDrive {
            toc: fake::toc().unwrap(),
        }),
        Arc::new(FakeLookup::failing()),
        Arc::new(MemStore::default()),
        PathBuf::from("/dev/fake"),
    );
    rip_disc(
        &env,
        &core,
        &r.id,
        tokio_util::sync::CancellationToken::new(),
    )
    .await
    .unwrap();
    let res = send(&e, post(&e, &format!("/api/local/discs/{}/recheck", r.id))).await;
    assert_eq!(res.status(), StatusCode::OK);
    let v = json(res).await;
    assert_eq!(v["outcome"], "updated", "{v}");
    assert_eq!(v["verdict"], "ok", "{v}");
    assert_eq!(v["tracks"].as_array().map(Vec::len), Some(3), "{v}");
    assert!(v["failed_lookups"].as_array().unwrap().is_empty(), "{v}");
    assert!(v.get("rip_id").is_none(), "{v}");
    m.wait_idle().await;
}
