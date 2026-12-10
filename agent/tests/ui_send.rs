#![cfg(feature = "fake")]
//! ローカル画面の送信の API・状態の問い合わせ・下書きの送り直し（計画 5 Task 12）。
//! 偽の受け手（`FakeServer`）へ、ステージングの Done の盤を送ってから確かめる

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{header, Method, Request, Response, StatusCode};
use spindle_agent::catalog::CatalogStore;
use spindle_agent::rips::events::EventBus;
use spindle_agent::rips::manager::{FreeBytes, ManagerConfig, RipManager};
use spindle_agent::rips::pipeline::PipelineParts;
use spindle_agent::rips::settings::RipSettingsStore;
use spindle_agent::rips::store::{DiscId, NewDisc, RipState, StagingStore, TrackFile};
use spindle_agent::send::state::{
    apply_status, current_send, FailureKind, SendFailure, SendPhase, SendState,
};
use spindle_agent::send::status::{
    apply_refresh, refresh_status, send_draft, DraftSent, RefreshOutcome,
};
use spindle_agent::server::fake::{FakePause, FakeServer};
use spindle_agent::server::Server;
use spindle_agent::sync::Paths;
use spindle_agent::tools::{Tool, ToolInfo, ToolReport};
use spindle_agent::ui::{new_cleanup, new_send_queue, router, ServerFactory, UiState};
use spindle_cd::device::DiscIds;
use spindle_cd::fake;
use spindle_cd::riplog::{OffsetSource, RipOrigin, RipReport, TrackCrcs, TrackRead};
use spindle_cd::sendproto::{draft_sha256, RipStatus, ServerRipState};
use spindle_cd::sidecar::{RipEntry, RipSidecar, SIDECAR_NAME, SIDECAR_VERSION};
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;

const PORT: u16 = 48767;
const NAMES: [&str; 3] = ["01.flac", "02.flac", "03.flac"];
/// fake::toc() の音声トラックのセクタ数
const SECTORS: [u64; 3] = [750, 600, 900];
const SMALL: [usize; 3] = [1000, 2000, 3000];

struct Env {
    _dir: tempfile::TempDir,
    state: Arc<UiState>,
    server: FakeServer,
    shutdown: CancellationToken,
}

impl Drop for Env {
    fn drop(&mut self) {
        self.shutdown.cancel();
    }
}

fn info(tool: Tool) -> ToolInfo {
    ToolInfo {
        tool,
        path: Some(PathBuf::from("/x")),
        problem: None,
    }
}

fn env() -> Env {
    env_with(|_, _, _| None)
}

fn env_with(
    make_rips: impl FnOnce(&Paths, Arc<StagingStore>, EventBus) -> Option<Arc<RipManager>>,
) -> Env {
    let dir = tempfile::tempdir().unwrap();
    let state_dir = dir.path().join("state");
    let root = dir.path().join("root");
    std::fs::create_dir_all(&state_dir).unwrap();
    std::fs::create_dir_all(&root).unwrap();
    let server = FakeServer::new("u");
    let factory = |s: FakeServer| -> ServerFactory {
        Box::new(move || Ok(Box::new(s.clone()) as Box<dyn Server>))
    };
    let store = Arc::new(StagingStore::new(&state_dir));
    let events = EventBus::new();
    let paths = Paths {
        state_dir: state_dir.clone(),
        root,
    };
    let rips = make_rips(&paths, Arc::clone(&store), events.clone());
    let (trash, cleanup) = new_cleanup(&state_dir, &store, &events, rips.as_ref());
    let send = new_send_queue(
        &store,
        Arc::new(factory(server.clone())),
        &events,
        rips.as_ref(),
        Vec::new(),
        None,
    );
    let shutdown = CancellationToken::new();
    send.spawn(shutdown.clone());
    let state = Arc::new(UiState {
        port: PORT,
        session: "ef".repeat(32),
        catalog: CatalogStore::new(&state_dir),
        paths,
        refresh_lock: Arc::default(),
        login_lock: Arc::default(),
        server_factory: factory(server.clone()),
        cloudflared: "cloudflared".into(),
        store,
        rips,
        events,
        musicbrainz: None,
        coverart: None,
        tools: ToolReport {
            cd_paranoia: info(Tool::CdParanoia),
            flac: info(Tool::Flac),
            cloudflared: info(Tool::Cloudflared),
        },
        settings: Arc::new(RipSettingsStore::new(&state_dir)),
        progress: Arc::default(),
        send,
        trash,
        cleanup,
    });
    Env {
        _dir: dir,
        state,
        server,
        shutdown,
    }
}

fn host() -> String {
    format!("127.0.0.1:{PORT}")
}

fn cookie(e: &Env) -> String {
    format!("spindle_agent_{PORT}={}", e.state.session)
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
        .header("origin", format!("http://127.0.0.1:{PORT}"))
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
        .header("origin", format!("http://127.0.0.1:{PORT}"))
        .body(Body::empty())
        .unwrap()
}

async fn call(e: &Env, req: Request<Body>) -> Response<Body> {
    router(e.state.clone()).oneshot(req).await.unwrap()
}

async fn json(res: Response<Body>) -> serde_json::Value {
    let b = axum::body::to_bytes(res.into_body(), 1 << 20)
        .await
        .unwrap();
    serde_json::from_slice(&b).unwrap_or_else(|err| panic!("{err}: {b:?}"))
}

fn report() -> RipReport {
    RipReport {
        drive: Some("PIONEER BD-RW BDR-UD02".into()),
        device: "disk4".into(),
        read_offset: 667,
        offset_source: OffsetSource::Learned,
        started_at: 1,
        finished_at: 2,
        attempts: 1,
        attempt_slips: Vec::new(),
        encoder: "flac -8 --verify".into(),
        reads: vec![TrackRead::default(); 3],
        crcs: (0..3u32)
            .map(|i| TrackCrcs {
                ar_v1: 1 + i,
                ar_v2: 11 + i,
                ctdb: 100 + i,
            })
            .collect(),
        ctdb: None,
        accuraterip: None,
        repaired_words: None,
        origin: Some(RipOrigin::Mac {
            host: "mbp".into(),
            drive: None,
        }),
        lookup_failures: Vec::new(),
    }
}

/// 取り込み済み（Done・成果物の世代 1）の盤
fn done_disc(store: &StagingStore, sizes: [usize; 3]) -> DiscId {
    let r = store
        .create(NewDisc {
            toc: fake::toc().unwrap(),
            ids: DiscIds {
                isrcs: vec![None; 3],
                mcn: None,
            },
            drive_model: None,
            host: "mbp".into(),
            now: 100,
        })
        .unwrap();
    let seed = r.id.as_str().bytes().fold(0u8, |a, b| a.wrapping_add(b));
    let (g, dir) = store.begin_generation(&r).unwrap();
    let mut tracks = Vec::new();
    for (i, (name, size)) in NAMES.iter().zip(sizes).enumerate() {
        let body: Vec<u8> = (0..size)
            .map(|k| {
                (k as u8)
                    .wrapping_mul(31)
                    .wrapping_add(seed)
                    .wrapping_add(i as u8)
            })
            .collect();
        std::fs::write(dir.join(name), &body).unwrap();
        tracks.push(TrackFile {
            name: (*name).into(),
            number: i as u8 + 1,
            pcm_md5: format!("{:032x}", i + 1),
            samples: SECTORS[i] * fake::SECTOR,
            size: size as u64,
        });
    }
    let draft = store.load_draft(&r.id).unwrap();
    let side = RipSidecar {
        version: SIDECAR_VERSION,
        category: None,
        rip: RipEntry {
            toc: r.toc.clone(),
            metadata: draft.metadata,
            files: NAMES.iter().map(|n| (*n).to_owned()).collect(),
            isrcs: vec![None; 3],
            mcn: None,
            log: "rip.log".into(),
            report: report(),
        },
    };
    std::fs::write(
        dir.join(SIDECAR_NAME),
        serde_json::to_vec_pretty(&side).unwrap(),
    )
    .unwrap();
    let mut rec = r.clone();
    rec.tracks = tracks;
    rec.state = RipState::Done;
    store.commit_generation(&mut rec, g, &|_| false).unwrap();
    r.id
}

fn status(state: ServerRipState, generation: u32, seq: u64) -> RipStatus {
    RipStatus {
        rip_id: "r".into(),
        state,
        generation: Some(generation),
        files: Vec::new(),
        inbox: None,
        draft: None,
        can_resend: matches!(state, ServerRipState::Discarded),
        seq,
    }
}

/// 盤の送信の状態を直接書く（試験の前提）
fn put_send(store: &StagingStore, id: &DiscId, f: impl FnOnce(&mut SendState)) {
    store
        .update(id, |r| {
            let mut st = current_send(r)
                .cloned()
                .unwrap_or_else(|| SendState::new(&r.rip_id, false));
            f(&mut st);
            r.send = Some(st);
            Ok(())
        })
        .unwrap();
}

/// 送信の状態をサーバの状態 `state` にする（世代 1）
fn put_server_state(store: &StagingStore, id: &DiscId, state: ServerRipState) {
    put_send(store, id, |st| {
        st.generation = Some(1);
        apply_status(st, &status(state, 1, 5), 1);
    });
}

impl Env {
    fn store(&self) -> &StagingStore {
        &self.state.store
    }

    fn send_of(&self, id: &DiscId) -> SendState {
        let r = self.store().load(id).unwrap();
        current_send(&r).cloned().expect("送信の状態が無い")
    }

    fn rip_id(&self, id: &DiscId) -> String {
        self.store().load(id).unwrap().rip_id
    }

    async fn idle(&self) {
        tokio::time::timeout(Duration::from_secs(60), self.state.send.wait_idle())
            .await
            .expect("待ち行列が止まらない");
    }

    /// 盤を最後まで送る（承認待ちになる）
    async fn sent_disc(&self) -> DiscId {
        let id = done_disc(self.store(), SMALL);
        self.state
            .send
            .enqueue(std::slice::from_ref(&id), false)
            .unwrap();
        self.idle().await;
        let st = self.send_of(&id);
        assert_eq!(
            st.last_status.as_ref().unwrap().state,
            ServerRipState::PendingApproval
        );
        id
    }

    /// 下書きのアルバム名を変えて保存する（rev+1）。返り値は新しい下書きのハッシュ
    fn edit(&self, id: &DiscId, album: &str) -> String {
        let d = self
            .store()
            .update_draft(id, |d| {
                d.metadata.album = album.into();
                d.rev += 1;
                Ok(())
            })
            .unwrap();
        draft_sha256(&d.metadata)
    }

    fn refresh(&self) -> RefreshOutcome {
        refresh_status(
            self.store(),
            &self.server,
            &self.state.send.locks(),
            &self.state.events,
            1_000,
        )
        .unwrap()
    }

    async fn summary(&self, id: &DiscId) -> serde_json::Value {
        let res = call(self, get(self, &format!("/api/local/discs/{id}"))).await;
        assert_eq!(res.status(), StatusCode::OK);
        json(res).await["summary"].clone()
    }

    async fn put_draft(&self, id: &DiscId, body: serde_json::Value) -> Response<Body> {
        let uri = format!("/api/local/discs/{id}/draft");
        call(self, send_json(self, Method::PUT, &uri, &body)).await
    }
}

fn typed() -> serde_json::Value {
    serde_json::json!({ "catno": "", "barcode": "" })
}

#[tokio::test]
async fn send_requires_csrf_and_session() {
    let e = env();
    let id = done_disc(e.store(), SMALL);
    let draft_send = format!("/api/local/discs/{id}/draft/send");
    let posts = [
        "/api/local/send",
        "/api/local/send/stop",
        "/api/local/send/resume",
        "/api/local/send/refresh",
        draft_send.as_str(),
    ];
    // セッションの Cookie が無ければ 401
    for uri in posts.iter().copied().chain(["/api/local/send"]) {
        for method in [Method::GET, Method::POST] {
            let req = Request::builder()
                .method(method.clone())
                .uri(uri)
                .header(header::HOST, host())
                .header("origin", format!("http://127.0.0.1:{PORT}"))
                .body(Body::empty())
                .unwrap();
            let res = call(&e, req).await;
            assert_eq!(res.status(), StatusCode::UNAUTHORIZED, "{method} {uri}");
        }
    }
    // 他サイトからの変更は 403 csrf（何も積まない）
    for uri in posts {
        let req = Request::builder()
            .method(Method::POST)
            .uri(uri)
            .header(header::HOST, host())
            .header(header::COOKIE, cookie(&e))
            .header("origin", "https://evil.example")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                serde_json::to_vec(&serde_json::json!({ "ids": [id] })).unwrap(),
            ))
            .unwrap();
        let res = call(&e, req).await;
        assert_eq!(res.status(), StatusCode::FORBIDDEN, "{uri}");
        assert_eq!(json(res).await["error"], "csrf");
    }
    assert!(e.store().load(&id).unwrap().send.is_none());
    assert_eq!(e.server.rip_begin_calls(), 0);
    // 正しい要求は通る
    let res = call(&e, get(&e, "/api/local/send")).await;
    assert_eq!(res.status(), StatusCode::OK);
    let v = json(res).await;
    assert_eq!(v["queued"], serde_json::json!([]));
    let res = call(
        &e,
        send_json(
            &e,
            Method::POST,
            "/api/local/send",
            &serde_json::json!({ "ids": [id] }),
        ),
    )
    .await;
    assert_eq!(res.status(), StatusCode::ACCEPTED);
    e.idle().await;
    assert_eq!(e.server.rip_begin_calls(), 1);
}

#[tokio::test]
async fn send_refresh_quiet_reports_access_login_without_409() {
    let e = env();
    let _id = e.sent_disc().await;
    e.server.expire_access_all();
    let res = call(
        &e,
        send_json(
            &e,
            Method::POST,
            "/api/local/send/refresh",
            &serde_json::json!({ "quiet": true }),
        ),
    )
    .await;
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(json(res).await, serde_json::json!({ "access_login": true }));
    let res = call(
        &e,
        send_json(
            &e,
            Method::POST,
            "/api/local/send/refresh",
            &serde_json::json!({ "quiet": false }),
        ),
    )
    .await;
    assert_eq!(res.status(), StatusCode::CONFLICT);
    assert_eq!(json(res).await["error"], "access_login");
    // ログインの後は反映できる（本文なしも quiet: false）
    e.server.restore_access();
    let res = call(&e, post(&e, "/api/local/send/refresh")).await;
    assert_eq!(res.status(), StatusCode::OK);
    assert!(json(res).await["updated"].is_u64());
}

#[tokio::test]
async fn draft_send_after_server_edit_reports_server_edited() {
    let e = env();
    let id = e.sent_disc().await;
    let rip = e.rip_id(&id);
    let before = e.server.rip_draft_state(&rip);
    e.edit(&id, "Mac で直した");
    e.server.set_server_edited(&rip);
    let res = call(&e, post(&e, &format!("/api/local/discs/{id}/draft/send"))).await;
    assert_eq!(res.status(), StatusCode::CONFLICT);
    assert_eq!(json(res).await["error"], "server_edited");
    assert_eq!(e.server.rip_draft_state(&rip), before);
    // 状態を問い合わせれば要約にも出る
    e.refresh();
    let s = e.summary(&id).await;
    assert_eq!(s["send"]["server_edited"], true);
    assert_eq!(s["send"]["draft_dirty"], true);
}

#[tokio::test]
async fn delayed_refresh_does_not_erase_placed() {
    let e = env();
    let id = e.sent_disc().await;
    let rip = e.rip_id(&id);
    // 遅れて届く応答（承認待ち）を控えておく
    let stale = e.server.rip_status(std::slice::from_ref(&rip)).unwrap()[0].clone();
    assert_eq!(stale.state, ServerRipState::PendingApproval);

    // refresh A の応答をサーバで止め、その間にサーバで配置済みになる。refresh B は鍵で A を待つ
    let pause = e.server.pause_next_status();
    let run = |e: &Env| {
        let (state, server) = (Arc::clone(&e.state), e.server.clone());
        std::thread::spawn(move || {
            refresh_status(
                &state.store,
                &server,
                &state.send.locks(),
                &state.events,
                2_000,
            )
            .unwrap()
        })
    };
    let a = run(&e);
    assert!(pause.wait_reached(Duration::from_secs(10)));
    e.server.set_rip_state(&rip, ServerRipState::Placed);
    let batches = e.server.rip_status_batches().len();
    let b = run(&e);
    std::thread::sleep(Duration::from_millis(300));
    assert!(!b.is_finished(), "refresh B が A の鍵を待たなかった");
    assert_eq!(
        e.server.rip_status_batches().len(),
        batches,
        "refresh B が A の反映の前に問い合わせた"
    );
    pause.release();
    assert!(matches!(a.join().unwrap(), RefreshOutcome::Updated(1)));
    assert!(matches!(b.join().unwrap(), RefreshOutcome::Updated(1)));
    assert_eq!(
        e.send_of(&id).last_status.unwrap().state,
        ServerRipState::Placed
    );

    // 遅れて届いた古い応答（承認待ち）は捨てる
    assert!(!apply_refresh(e.store(), &e.state.events, &id, &rip, &stale, 3_000).unwrap());
    assert_eq!(
        e.send_of(&id).last_status.unwrap().state,
        ServerRipState::Placed
    );

    // 受信記録が整理された（Unknown）: 配置済みのまま、送り直せない。begin も呼ばない
    e.server.forget_rip(&rip);
    e.refresh();
    let st = e.send_of(&id);
    assert_eq!(st.last_status.unwrap().state, ServerRipState::Placed);
    assert!(st.record_gone_at.is_some());
    let begins = e.server.rip_begin_calls();
    for resend in [false, true] {
        let res = call(
            &e,
            send_json(
                &e,
                Method::POST,
                "/api/local/send",
                &serde_json::json!({ "ids": [id], "resend": resend }),
            ),
        )
        .await;
        assert_eq!(res.status(), StatusCode::CONFLICT);
        assert_eq!(json(res).await["error"], "already_placed");
    }
    e.idle().await;
    assert_eq!(e.server.rip_begin_calls(), begins);
}

#[tokio::test]
async fn resend_after_discard_resets_confirmed_draft() {
    let e = env();
    let id = e.sent_disc().await;
    let rip = e.rip_id(&id);
    // 世代 1 で rev 5 を確かめた
    let sha = draft_sha256(&e.store().load_draft(&id).unwrap().metadata);
    e.server.set_draft(&rip, 5, &sha);
    e.refresh();
    let c = e.send_of(&id).confirmed_draft.unwrap();
    assert_eq!((c.generation, c.rev), (1, 5));
    let stale = e.server.rip_status(std::slice::from_ref(&rip)).unwrap()[0].clone();
    // サーバで破棄 → 送り直す（直した下書きで新しい件）
    e.server.set_rip_state(&rip, ServerRipState::Discarded);
    e.refresh();
    let s = e.summary(&id).await;
    assert_eq!(s["send"]["can_resend"], true);
    let new_sha = e.edit(&id, "送り直しの下書き");
    let res = call(
        &e,
        send_json(
            &e,
            Method::POST,
            "/api/local/send",
            &serde_json::json!({ "ids": [id], "resend": true }),
        ),
    )
    .await;
    assert_eq!(res.status(), StatusCode::ACCEPTED);
    e.idle().await;
    let st = e.send_of(&id);
    assert_eq!(st.generation, Some(2));
    let c = st.confirmed_draft.unwrap();
    assert_eq!(
        (c.generation, c.rev, c.sha256.as_str()),
        (2, 1, new_sha.as_str())
    );
    let s = e.summary(&id).await;
    assert_eq!(s["send"]["draft_dirty"], false);
    assert_eq!(s["send"]["server_state"], "pending_approval");
    // 遅れて届いた世代 1 の答えは反映しない
    assert!(!apply_refresh(e.store(), &e.state.events, &id, &rip, &stale, 5_000).unwrap());
    let c = e.send_of(&id).confirmed_draft.unwrap();
    assert_eq!((c.generation, c.rev), (2, 1));
    assert_eq!(e.summary(&id).await["send"]["draft_dirty"], false);
}

#[tokio::test]
async fn concurrent_draft_sends_do_not_resurrect_older_draft() {
    let e = env();
    let id = e.sent_disc().await;
    let rip = e.rip_id(&id);
    let sha_a = e.edit(&id, "A");
    // 1 本目（A を読んで送る）の応答をサーバで止める
    let pause = e.server.pause_next_draft();
    let run = |e: &Env| {
        let (state, server, id) = (Arc::clone(&e.state), e.server.clone(), id.clone());
        std::thread::spawn(move || {
            send_draft(&state.store, &server, &state.send.locks(), &id).unwrap()
        })
    };
    let first = run(&e);
    assert!(pause.wait_reached(Duration::from_secs(10)));
    assert_eq!(e.server.rip_draft_state(&rip), Some((2, sha_a.clone())));
    // その間に B を保存して 2 本目
    let sha_b = e.edit(&id, "B");
    let second = run(&e);
    std::thread::sleep(Duration::from_millis(300));
    assert!(!second.is_finished(), "2 本目が 1 本目の鍵を待たなかった");
    assert_eq!(e.server.rip_draft_state(&rip), Some((2, sha_a)));
    pause.release();
    assert_eq!(first.join().unwrap(), DraftSent::Sent { rev: 2 });
    assert_eq!(second.join().unwrap(), DraftSent::Sent { rev: 3 });
    assert_eq!(e.server.rip_draft_state(&rip), Some((3, sha_b.clone())));
    let c = e.send_of(&id).confirmed_draft.unwrap();
    assert_eq!((c.rev, c.sha256), (3, sha_b));
    assert_eq!(e.summary(&id).await["send"]["draft_dirty"], false);
}

#[tokio::test]
async fn draft_send_recovers_from_lost_response_conflict() {
    let e = env();
    let id = e.sent_disc().await;
    let rip = e.rip_id(&id);
    assert_eq!(e.send_of(&id).confirmed_draft.unwrap().rev, 1);
    // 前の送り直しは届いたが応答を失った（サーバは rev 2）
    e.server.set_draft(&rip, 2, &"ab".repeat(32));
    let sha = e.edit(&id, "直した");
    let res = call(&e, post(&e, &format!("/api/local/discs/{id}/draft/send"))).await;
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(json(res).await, serde_json::json!({ "rev": 3 }));
    assert_eq!(e.server.rip_draft_state(&rip), Some((3, sha.clone())));
    let c = e.send_of(&id).confirmed_draft.unwrap();
    assert_eq!((c.rev, c.sha256), (3, sha));
}

#[tokio::test]
async fn draft_put_refused_after_approval() {
    let e = env();
    for state in [ServerRipState::Approved, ServerRipState::Placed] {
        let id = done_disc(e.store(), SMALL);
        put_server_state(e.store(), &id, state);
        let d = e.store().load_draft(&id).unwrap();
        let mut m = d.metadata.clone();
        m.album = "直したい".into();
        let res = e
            .put_draft(&id, serde_json::json!({ "metadata": m, "typed": typed() }))
            .await;
        assert_eq!(res.status(), StatusCode::CONFLICT, "{state:?}");
        let v = json(res).await;
        assert_eq!(v["error"], "server_owned");
        assert!(v["message"]
            .as_str()
            .unwrap()
            .contains("Library の一括編集"));
        assert_eq!(e.store().load_draft(&id).unwrap(), d);
    }
    // 承認待ちなら直せる
    let id = done_disc(e.store(), SMALL);
    put_server_state(e.store(), &id, ServerRipState::PendingApproval);
    let mut m = e.store().load_draft(&id).unwrap().metadata;
    m.album = "直した".into();
    let res = e
        .put_draft(&id, serde_json::json!({ "metadata": m, "typed": typed() }))
        .await;
    assert_eq!(res.status(), StatusCode::OK);
}

#[tokio::test]
async fn candidate_change_refused_after_send() {
    let e = env();
    let id = done_disc(e.store(), SMALL);
    put_server_state(e.store(), &id, ServerRipState::PendingApproval);
    let d = e.store().load_draft(&id).unwrap();
    let mut other = d.base.clone();
    other.album = "別の候補".into();
    let res = e
        .put_draft(
            &id,
            serde_json::json!({ "metadata": other, "base": other, "typed": typed() }),
        )
        .await;
    assert_eq!(res.status(), StatusCode::CONFLICT);
    assert_eq!(json(res).await["error"], "sent");
    assert_eq!(e.store().load_draft(&id).unwrap(), d);
    // 同じ base の PUT（文字の修正）は通る
    let mut m = d.metadata.clone();
    m.album = "文字の修正".into();
    let res = e
        .put_draft(
            &id,
            serde_json::json!({ "metadata": m, "base": d.base, "typed": typed() }),
        )
        .await;
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(
        e.store().load_draft(&id).unwrap().metadata.album,
        "文字の修正"
    );
    assert_eq!(e.summary(&id).await["send"]["published"], true);
    // 送っていない盤は候補を選び直せる
    let fresh = done_disc(e.store(), SMALL);
    let res = e
        .put_draft(
            &fresh,
            serde_json::json!({ "metadata": other, "base": other, "typed": typed() }),
        )
        .await;
    assert_eq!(res.status(), StatusCode::OK);
    // 積んだが begin の前に失敗した盤（世代も状態も無い）・受信中で止まった盤も、まだ公開していないので選び直せる
    for receiving in [false, true] {
        let id = done_disc(e.store(), SMALL);
        put_send(e.store(), &id, |st| {
            st.phase = SendPhase::Failed;
            st.failure = Some(SendFailure {
                kind: FailureKind::Network,
                message: "回線".into(),
            });
        });
        if receiving {
            put_server_state(e.store(), &id, ServerRipState::Receiving);
        }
        assert_eq!(e.summary(&id).await["send"]["published"], false);
        let res = e
            .put_draft(
                &id,
                serde_json::json!({ "metadata": other, "base": other, "typed": typed() }),
            )
            .await;
        assert_eq!(res.status(), StatusCode::OK, "receiving={receiving}");
        assert_eq!(e.store().load_draft(&id).unwrap().base.album, "別の候補");
    }
}

#[tokio::test]
async fn recheck_refused_after_send_unless_discarded() {
    let e = env();
    let recheck = |id: &DiscId| post(&e, &format!("/api/local/discs/{id}/recheck"));
    // 公開の要求を送ろうとした（応答を失って公開済みかもしれない）
    let id = done_disc(e.store(), SMALL);
    put_server_state(e.store(), &id, ServerRipState::Receiving);
    put_send(e.store(), &id, |st| {
        st.publish_draft_sha256 = Some("x".into())
    });
    let res = call(&e, recheck(&id)).await;
    assert_eq!(res.status(), StatusCode::CONFLICT);
    assert_eq!(json(res).await["error"], "sent");
    for state in [
        ServerRipState::PendingApproval,
        ServerRipState::Approved,
        ServerRipState::Placed,
        ServerRipState::Unconfirmed,
    ] {
        let id = done_disc(e.store(), SMALL);
        put_server_state(e.store(), &id, state);
        let res = call(&e, recheck(&id)).await;
        assert_eq!(res.status(), StatusCode::CONFLICT, "{state:?}");
        assert_eq!(json(res).await["error"], "sent", "{state:?}");
    }
    // 破棄・記録なし・送っていない盤、公開の前（積んだだけ・begin の前に失敗した・受信中で止まった）は
    // 断らない（この画面は取り込みの機能が無いので 503）
    let failed_before_begin = done_disc(e.store(), SMALL);
    put_send(e.store(), &failed_before_begin, |st| {
        st.phase = SendPhase::Failed;
        st.failure = Some(SendFailure {
            kind: FailureKind::Network,
            message: "回線".into(),
        });
    });
    assert_eq!(e.send_of(&failed_before_begin).generation, None);
    for (id, state) in [
        (None, Some(ServerRipState::Discarded)),
        (None, Some(ServerRipState::Unknown)),
        (None, Some(ServerRipState::Receiving)),
        (None, None),
        (Some(failed_before_begin), None),
    ] {
        let id = id.unwrap_or_else(|| done_disc(e.store(), SMALL));
        if let Some(state) = state {
            put_server_state(e.store(), &id, state);
        }
        let res = call(&e, recheck(&id)).await;
        assert_eq!(res.status(), StatusCode::SERVICE_UNAVAILABLE, "{state:?}");
        assert_eq!(json(res).await["error"], "cd_unavailable");
    }
}

#[tokio::test]
async fn placed_disc_is_not_downgraded_when_server_record_is_gone() {
    let e = env();
    for state in [ServerRipState::Placed, ServerRipState::Approved] {
        let id = done_disc(e.store(), SMALL);
        put_server_state(e.store(), &id, state);
        // 偽のサーバには受信記録が無い（Unknown）
        let res = call(
            &e,
            send_json(
                &e,
                Method::POST,
                "/api/local/send/refresh",
                &serde_json::json!({ "quiet": false }),
            ),
        )
        .await;
        assert_eq!(res.status(), StatusCode::OK);
        let st = e.send_of(&id);
        assert_eq!(st.last_status.as_ref().unwrap().state, state);
        assert!(st.record_gone_at.is_some());
        let s = e.summary(&id).await;
        assert_eq!(s["send"]["record_gone"], true, "{state:?}");
        assert_eq!(s["send"]["can_resend"], false, "{state:?}");
        for resend in [true, false] {
            let res = call(
                &e,
                send_json(
                    &e,
                    Method::POST,
                    "/api/local/send",
                    &serde_json::json!({ "ids": [id], "resend": resend }),
                ),
            )
            .await;
            assert_eq!(res.status(), StatusCode::CONFLICT);
            assert_eq!(json(res).await["error"], "already_placed");
        }
    }
    assert_eq!(e.server.rip_begin_calls(), 0);
    // 破棄の後の Unknown は書き換え、送り直せる
    let id = done_disc(e.store(), SMALL);
    put_server_state(e.store(), &id, ServerRipState::Discarded);
    e.refresh();
    let st = e.send_of(&id);
    assert_eq!(
        st.last_status.as_ref().unwrap().state,
        ServerRipState::Unknown
    );
    let s = e.summary(&id).await;
    assert_eq!(s["send"]["server_state"], "unknown");
    assert_eq!(s["send"]["can_resend"], true);
    assert_eq!(s["send"]["record_gone"], false);
}

#[tokio::test]
async fn disc_summary_marks_draft_dirty_after_edit() {
    let e = env();
    // 送っていない盤は send が null
    let fresh = done_disc(e.store(), SMALL);
    assert!(e.summary(&fresh).await["send"].is_null());

    let id = e.sent_disc().await;
    let s = e.summary(&id).await;
    assert_eq!(s["send"]["phase"], "sent");
    assert_eq!(s["send"]["server_state"], "pending_approval");
    assert_eq!(s["send"]["draft_dirty"], false);
    assert_eq!(s["send"]["bytes_total"], 6000);
    assert_eq!(s["send"]["bytes_sent"], 6000);
    // 画面から直す → 未送信の修正
    let d = e.store().load_draft(&id).unwrap();
    let mut m = d.metadata.clone();
    m.album = "直した".into();
    let res = e
        .put_draft(
            &id,
            serde_json::json!({ "metadata": m, "base": d.base, "typed": typed(), "base_rev": d.rev }),
        )
        .await;
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(e.summary(&id).await["send"]["draft_dirty"], true);
    // 一覧にも同じ要約
    let res = call(&e, get(&e, "/api/local/discs")).await;
    let v = json(res).await;
    let listed = v["discs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["id"] == id.as_str())
        .unwrap()
        .clone();
    assert_eq!(listed["send"]["draft_dirty"], true);
    // 送り直せば揃う
    let res = call(&e, post(&e, &format!("/api/local/discs/{id}/draft/send"))).await;
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(json(res).await["rev"], 2);
    assert_eq!(e.summary(&id).await["send"]["draft_dirty"], false);
}

#[tokio::test]
async fn draft_send_before_send_is_not_sent() {
    let e = env();
    let id = done_disc(e.store(), SMALL);
    let res = call(&e, post(&e, &format!("/api/local/discs/{id}/draft/send"))).await;
    assert_eq!(res.status(), StatusCode::CONFLICT);
    assert_eq!(json(res).await["error"], "not_sent");
}

#[tokio::test]
async fn stale_refresh_after_new_generation_begin_does_not_restore_draft() {
    let e = env();
    let id = done_disc(e.store(), SMALL);
    let rip = e.rip_id(&id);
    // 世代 2 の begin が答えた直後（受け取り中。前の世代の下書きの控えは消してある）
    put_send(e.store(), &id, |st| {
        st.generation = Some(2);
        apply_status(st, &status(ServerRipState::Receiving, 2, 1), 1);
        st.confirmed_draft = None;
    });
    // 遅れて届いた世代 1 の承認待ち（下書き rev 5）
    let mut stale = status(ServerRipState::PendingApproval, 1, 40);
    stale.draft = Some(spindle_cd::sendproto::DraftState {
        rev: 5,
        sha256: "cd".repeat(32),
        server_edited: false,
    });
    assert!(!apply_refresh(e.store(), &e.state.events, &id, &rip, &stale, 2).unwrap());
    let st = e.send_of(&id);
    assert_eq!(st.confirmed_draft, None);
    assert_eq!(st.last_status.unwrap().state, ServerRipState::Receiving);
}

/// 取り込みの見張りつきの画面。空き容量の問い合わせ（照合し直しの、送信の判定の後の段）の 1 回目を `gate` で止める
fn env_with_manager(gate: FakePause) -> Env {
    use spindle_cd::device::DriveState;
    use spindle_cd::fake::{FakeLookup, FakeReader, MemStore, ScriptedDrive};
    env_with(move |paths, store, events| {
        let armed = Arc::new(AtomicBool::new(true));
        let free_bytes: FreeBytes = Arc::new(move |_p: &std::path::Path| {
            if armed.swap(false, Ordering::SeqCst) {
                gate.arrive_and_wait();
            }
            Ok(100 << 30)
        });
        let reader: Arc<dyn spindle_cd::rip::DiscReader> =
            Arc::new(FakeReader::new(vec![fake::bytes(&fake::truth())]));
        Some(RipManager::new(ManagerConfig {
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
            tools: ToolReport {
                cd_paranoia: info(Tool::CdParanoia),
                flac: info(Tool::Flac),
                cloudflared: info(Tool::Cloudflared),
            },
            free_bytes,
            // tick を回さないので取り込みは始まらない
        }))
    })
}

// 送信が盤の鍵を持っている様子を、試験の側で鍵を握って作る（API は blocking のスレッドで try_lock する）
#[allow(clippy::await_holding_lock)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn recheck_and_send_start_exclude_each_other() {
    // 照合し直しが先: 枠を取り、送信の判定を通った後で止まっている間に送り始める → 送信が断られる
    let gate = FakePause::default();
    let e = env_with_manager(gate.clone());
    let m = Arc::clone(e.state.rips.as_ref().unwrap());
    let id = done_disc(e.store(), SMALL);
    let req = post(&e, &format!("/api/local/discs/{id}/recheck"));
    let router = router(e.state.clone());
    let recheck = tokio::spawn(async move { router.oneshot(req).await.unwrap() });
    let g = gate.clone();
    assert!(
        tokio::task::spawn_blocking(move || g.wait_reached(Duration::from_secs(10)))
            .await
            .unwrap()
    );
    assert_eq!(m.busy_disc(), Some(id.clone()));
    let res = call(
        &e,
        send_json(
            &e,
            Method::POST,
            "/api/local/send",
            &serde_json::json!({ "ids": [id] }),
        ),
    )
    .await;
    assert_eq!(res.status(), StatusCode::CONFLICT);
    assert_eq!(json(res).await["error"], "busy");
    // 待ち行列へ直接積んでも同じく断る（送り始めの直前の見直しは Task 11 の busy_disc_is_refused）
    let other = e.state.send.enqueue(std::slice::from_ref(&id), false);
    assert!(other.is_err());
    gate.release();
    let res = recheck.await.unwrap();
    // 照合し直しは送信の判定で断られずに進んだ（中身は偽の FLAC なので結果は問わない）
    assert_ne!(res.status(), StatusCode::CONFLICT);
    m.wait_idle().await;
    e.idle().await;
    assert_eq!(e.server.rip_begin_calls(), 0);
    assert!(e.store().load(&id).unwrap().send.is_none());

    // 送信が先: 送信がその盤の鍵を持っている間の照合し直しは、枠を取った後の判定で 409 sent。枠は離す
    let id = done_disc(e.store(), SMALL);
    let locks = e.state.send.locks();
    let lock = locks.get(&id);
    let held = lock.lock().unwrap();
    let res = call(&e, post(&e, &format!("/api/local/discs/{id}/recheck"))).await;
    assert_eq!(res.status(), StatusCode::CONFLICT);
    assert_eq!(json(res).await["error"], "sent");
    assert_eq!(m.busy_disc(), None);
    drop(held);
}

#[tokio::test]
async fn recheck_refused_when_disc_json_unreadable() {
    let e = env();
    let id = done_disc(e.store(), SMALL);
    std::fs::write(e.store().disc_dir(&id).join("disc.json"), b"{").unwrap();
    let res = call(&e, post(&e, &format!("/api/local/discs/{id}/recheck"))).await;
    assert_eq!(res.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(json(res).await["error"], "internal");
}

// 送信が盤の鍵を持っている様子を、試験の側で鍵を握って作る（API は blocking のスレッドで try_lock する）
#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn draft_send_while_sending_is_busy_without_waiting() {
    let e = env();
    let id = e.sent_disc().await;
    put_send(e.store(), &id, |st| st.phase = SendPhase::Sending);
    let locks = e.state.send.locks();
    let lock = locks.get(&id);
    let held = lock.lock().unwrap();
    let res = tokio::time::timeout(
        Duration::from_secs(5),
        call(&e, post(&e, &format!("/api/local/discs/{id}/draft/send"))),
    )
    .await
    .expect("送信の終わりを待った");
    assert_eq!(res.status(), StatusCode::CONFLICT);
    assert_eq!(json(res).await["error"], "busy");
    drop(held);
}

#[tokio::test]
async fn draft_send_second_conflict_is_server_draft_conflict() {
    let e = env();
    let id = e.sent_disc().await;
    e.edit(&id, "直した");
    e.server.refuse_draft(2);
    let res = call(&e, post(&e, &format!("/api/local/discs/{id}/draft/send"))).await;
    assert_eq!(res.status(), StatusCode::CONFLICT);
    let v = json(res).await;
    assert_eq!(v["error"], "server_draft_conflict", "{v}");
    assert_eq!(e.send_of(&id).confirmed_draft.unwrap().rev, 1);
}

/// サーバが同じ音声の盤を持っていると断った盤（409 already_placed）は、失敗の種類 `already_placed` で画面へ出る
/// （画面はこれで「続きから送る」を出さない）。Library 側を直した後は、選んで続ける操作で送れる
#[tokio::test]
async fn already_placed_refusal_is_reported_as_its_own_kind() {
    let e = env();
    let id = done_disc(e.store(), SMALL);
    e.server.set_library_has(&e.rip_id(&id));
    let res = call(
        &e,
        send_json(
            &e,
            Method::POST,
            "/api/local/send",
            &serde_json::json!({ "ids": [id] }),
        ),
    )
    .await;
    assert_eq!(res.status(), StatusCode::ACCEPTED);
    e.idle().await;
    let s = e.summary(&id).await;
    assert_eq!(s["send"]["phase"], "failed", "{s}");
    assert_eq!(s["send"]["failure"]["kind"], "already_placed", "{s}");
    assert_eq!(
        s["send"]["failure"]["message"],
        "同じ音声の盤がもう Library にあります（サーバで取り込み済みなど）"
    );

    e.server.clear_library_has(&e.rip_id(&id));
    let res = call(
        &e,
        send_json(
            &e,
            Method::POST,
            "/api/local/send/resume",
            &serde_json::json!({ "ids": [id] }),
        ),
    )
    .await;
    assert_eq!(res.status(), StatusCode::ACCEPTED);
    e.idle().await;
    let s = e.summary(&id).await;
    assert_eq!(s["send"]["phase"], "sent", "{s}");
    assert_eq!(s["send"]["failure"], serde_json::Value::Null, "{s}");
}
