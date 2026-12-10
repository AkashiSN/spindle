#![cfg(feature = "fake")]
//! 計画 6 Task 4: 削除待ちのローカル API・状態の問い合わせの後の自動の確認・保持期間の掃除。
//! 偽の受け手（`FakeServer`）を相手に、ステージングの Done の盤を直接 Placed / Discarded にして確かめる

use std::path::PathBuf;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Method, Request, Response, StatusCode};
use spindle_agent::catalog::CatalogStore;
use spindle_agent::rips::events::{EventBus, LocalEvent};
use spindle_agent::rips::manager::RipManager;
use spindle_agent::rips::settings::RipSettingsStore;
use spindle_agent::rips::store::{DiscId, NewDisc, RipState, StagingStore, TrackFile};
use spindle_agent::send::state::{apply_status, current_send, LibraryCheck, SendState};
use spindle_agent::server::fake::FakeServer;
use spindle_agent::server::Server;
use spindle_agent::sync::Paths;
use spindle_agent::tools::{Tool, ToolInfo, ToolReport};
use spindle_agent::ui::{new_cleanup, new_send_queue, purge_trash, router, ServerFactory, UiState};
use spindle_cd::device::DiscIds;
use spindle_cd::fake;
use spindle_cd::riplog::{OffsetSource, RipOrigin, RipReport, TrackCrcs, TrackRead};
use spindle_cd::sendproto::{LibraryAudio, RipStatus, ServerRipState};
use spindle_cd::sidecar::{RipEntry, RipSidecar, SIDECAR_NAME, SIDECAR_VERSION};
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;

const PORT: u16 = 48768;
const NAMES: [&str; 3] = ["01.flac", "02.flac", "03.flac"];
/// fake::toc() の音声トラックのセクタ数
const SECTORS: [u64; 3] = [750, 600, 900];
const SMALL: [usize; 3] = [1000, 2000, 3000];
const DAY: i64 = 86_400;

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
        Some(Arc::clone(&cleanup)),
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
        st.phase = spindle_agent::send::state::SendPhase::Sent;
        apply_status(st, &status(state, 1, 0), 1);
    });
}

impl Env {
    fn store(&self) -> &StagingStore {
        &self.state.store
    }

    fn rip_id(&self, id: &DiscId) -> String {
        self.store().load(id).unwrap().rip_id
    }

    fn md5s(&self, id: &DiscId) -> Vec<String> {
        self.store()
            .load(id)
            .unwrap()
            .tracks
            .iter()
            .map(|t| t.pcm_md5.clone())
            .collect()
    }

    /// サーバで Placed になり、Library に同じ音声がある盤（ローカルは承認済みまで進んだ状態）
    fn placed_disc(&self) -> DiscId {
        let id = done_disc(self.store(), SMALL);
        // 偽のサーバの殻は世代 0・seq 1 で答えるので、手元の控えはそれより古くしておく
        put_send(self.store(), &id, |st| {
            st.generation = Some(0);
            st.phase = spindle_agent::send::state::SendPhase::Sent;
            apply_status(st, &status(ServerRipState::Approved, 0, 0), 1);
        });
        self.server
            .set_rip_state(&self.rip_id(&id), ServerRipState::Placed);
        self.server
            .set_library_audio(&self.md5s(&id), LibraryAudio::Verified);
        id
    }

    /// サーバで破棄された盤（ローカルもそう記録済み）
    fn discarded_disc(&self) -> DiscId {
        let id = done_disc(self.store(), SMALL);
        put_server_state(self.store(), &id, ServerRipState::Discarded);
        id
    }

    async fn disc_ids(&self) -> Vec<String> {
        let v = json(call(self, get(self, "/api/local/discs")).await).await;
        v.as_array()
            .or_else(|| v["discs"].as_array())
            .unwrap_or_else(|| panic!("{v}"))
            .iter()
            .map(|d| d["id"].as_str().unwrap().to_owned())
            .collect()
    }

    async fn trash_list(&self) -> serde_json::Value {
        let res = call(self, get(self, "/api/local/trash")).await;
        assert_eq!(res.status(), StatusCode::OK);
        json(res).await
    }
}

#[tokio::test]
async fn trash_list_reports_purge_at_from_retention() {
    let e = env();
    let id = e.discarded_disc();
    let mut s = e.state.settings.load().unwrap().settings;
    s.trash_retention_days = 3;
    e.state.settings.save(&s, 1).unwrap();
    let res = call(&e, post(&e, &format!("/api/local/discs/{id}/trash"))).await;
    assert_eq!(res.status(), StatusCode::OK);
    let t = json(res).await;
    let v = e.trash_list().await;
    assert_eq!(v["retention_days"], 3);
    let items = v["items"].as_array().unwrap();
    assert_eq!(items.len(), 1);
    let it = &items[0];
    assert_eq!(it["key"], t["key"]);
    assert_eq!(it["id"], id.as_str());
    assert_eq!(it["reason"], "discarded");
    assert_eq!(it["track_count"], 3);
    assert_eq!(
        it["purge_at"].as_i64().unwrap(),
        it["trashed_at"].as_i64().unwrap() + 3 * DAY
    );
    assert_eq!(t["purge_at"], it["purge_at"]);
    assert_eq!(v["broken"], serde_json::json!([]));
}

#[tokio::test]
async fn refresh_moves_verified_placed_disc() {
    let e = env();
    let id = e.placed_disc();
    let mut rx = e.state.events.subscribe();
    let res = call(&e, post(&e, "/api/local/send/refresh")).await;
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(
        json(res).await,
        serde_json::json!({ "updated": 1, "trashed": 1 })
    );
    assert!(!e.disc_ids().await.contains(&id.to_string()));
    let v = e.trash_list().await;
    assert_eq!(v["items"].as_array().unwrap().len(), 1);
    assert_eq!(v["items"][0]["reason"], "placed");
    let mut saw = false;
    while let Ok(ev) = rx.try_recv() {
        saw |= matches!(ev, LocalEvent::TrashChanged);
    }
    assert!(saw, "trash_changed が流れない");
}

#[tokio::test]
async fn refresh_quiet_with_access_login_does_not_sweep() {
    let e = env();
    let id = e.placed_disc();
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
    assert!(e.server.library_audio_calls().is_empty());
    assert!(e.disc_ids().await.contains(&id.to_string()));
}

#[tokio::test]
async fn refresh_keeps_200_when_sweep_cannot_reach_library() {
    let e = env();
    let id = e.placed_disc();
    e.server.fail_library_audio(1);
    let res = call(&e, post(&e, "/api/local/send/refresh")).await;
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(
        json(res).await,
        serde_json::json!({ "updated": 1, "trashed": 0 })
    );
    assert!(e.disc_ids().await.contains(&id.to_string()));
}

#[tokio::test]
async fn trash_discarded_then_restore_round_trip() {
    let e = env();
    let id = e.discarded_disc();
    let rip_id = e.rip_id(&id);
    let res = call(&e, post(&e, &format!("/api/local/discs/{id}/trash"))).await;
    assert_eq!(res.status(), StatusCode::OK);
    let t = json(res).await;
    assert!(t["purge_at"].as_i64().unwrap() > 0);
    assert!(!e.disc_ids().await.contains(&id.to_string()));
    let key = t["key"].as_str().unwrap().to_owned();
    let mut rx = e.state.events.subscribe();
    let res = call(&e, post(&e, &format!("/api/local/trash/{key}/restore"))).await;
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(json(res).await, serde_json::json!({ "id": id.as_str() }));
    assert!(e.disc_ids().await.contains(&id.to_string()));
    assert_eq!(
        e.store().load(&id).unwrap().keep_rip_id.as_deref(),
        Some(rip_id.as_str())
    );
    assert_eq!(e.trash_list().await["items"], serde_json::json!([]));
    let mut saw_trash = false;
    let mut saw_disc = false;
    while let Ok(ev) = rx.try_recv() {
        saw_trash |= matches!(ev, LocalEvent::TrashChanged);
        saw_disc |= matches!(ev, LocalEvent::Disc(_));
    }
    assert!(saw_trash);
    assert!(!saw_disc, "戻したときは disc を流さない");
}

#[tokio::test]
async fn restore_clears_stale_library_check() {
    let e = env();
    let id = e.discarded_disc();
    put_send(e.store(), &id, |st| {
        st.library_check = Some(LibraryCheck {
            audio: LibraryAudio::Unconfirmed,
            checked_at: 5,
        });
    });
    let t = json(call(&e, post(&e, &format!("/api/local/discs/{id}/trash"))).await).await;
    let key = t["key"].as_str().unwrap().to_owned();
    let res = call(&e, post(&e, &format!("/api/local/trash/{key}/restore"))).await;
    assert_eq!(res.status(), StatusCode::OK);
    let r = e.store().load(&id).unwrap();
    assert!(current_send(&r).unwrap().library_check.is_none());
}

#[tokio::test]
async fn trash_rejects_not_discarded() {
    let e = env();
    let id = e.placed_disc();
    put_server_state(e.store(), &id, ServerRipState::Placed);
    let res = call(&e, post(&e, &format!("/api/local/discs/{id}/trash"))).await;
    assert_eq!(res.status(), StatusCode::CONFLICT);
    assert_eq!(json(res).await["error"], "not_discarded");
    assert!(e.disc_ids().await.contains(&id.to_string()));
}

#[tokio::test]
async fn trash_unknown_disc_is_404() {
    let e = env();
    let res = call(&e, post(&e, "/api/local/discs/0123456789abcdef/trash")).await;
    assert_eq!(res.status(), StatusCode::NOT_FOUND);
    let res = call(&e, post(&e, "/api/local/discs/zz/trash")).await;
    assert_eq!(res.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn trash_requires_csrf() {
    let e = env();
    let id = e.discarded_disc();
    let req = Request::builder()
        .method(Method::POST)
        .uri(format!("/api/local/discs/{id}/trash"))
        .header(header::HOST, host())
        .header(header::COOKIE, cookie(&e))
        .body(Body::empty())
        .unwrap();
    let res = call(&e, req).await;
    assert_eq!(res.status(), StatusCode::FORBIDDEN);
    assert!(e.disc_ids().await.contains(&id.to_string()));
}

#[tokio::test]
async fn restore_conflict_is_409() {
    let e = env();
    let id = e.discarded_disc();
    let t = json(call(&e, post(&e, &format!("/api/local/discs/{id}/trash"))).await).await;
    let key = t["key"].as_str().unwrap().to_owned();
    // 同じ ID の盤が rips/ に先に現れた
    std::fs::create_dir_all(e.store().disc_dir(&id)).unwrap();
    let res = call(&e, post(&e, &format!("/api/local/trash/{key}/restore"))).await;
    assert_eq!(res.status(), StatusCode::CONFLICT);
    let v = json(res).await;
    assert_eq!(v["error"], "restore_conflict");
    assert!(v["message"].as_str().unwrap().contains("ステージング"));
    assert_eq!(e.trash_list().await["items"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn restore_bad_key_is_404() {
    let e = env();
    for key in ["..%2Fx", "nope", "0123456789abcdef-1"] {
        let res = call(&e, post(&e, &format!("/api/local/trash/{key}/restore"))).await;
        assert_eq!(res.status(), StatusCode::NOT_FOUND, "{key}");
    }
}

#[tokio::test]
async fn put_draft_after_trash_is_404() {
    let e = env();
    let id = e.discarded_disc();
    let d = e.store().load_draft(&id).unwrap();
    call(&e, post(&e, &format!("/api/local/discs/{id}/trash"))).await;
    let res = call(
        &e,
        send_json(
            &e,
            Method::PUT,
            &format!("/api/local/discs/{id}/draft"),
            &serde_json::json!({
                "metadata": d.metadata,
                "base": d.base,
                "typed": { "catno": "", "barcode": "" },
            }),
        ),
    )
    .await;
    assert_eq!(res.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn status_reports_trash_retention_days() {
    let e = env();
    let v = json(call(&e, get(&e, "/api/local/status")).await).await;
    assert_eq!(v["rip_settings"]["trash_retention_days"], 7);
}

#[tokio::test]
async fn purge_trash_removes_expired_and_emits_event() {
    let e = env();
    let id = e.discarded_disc();
    let res = call(&e, post(&e, &format!("/api/local/discs/{id}/trash"))).await;
    assert_eq!(res.status(), StatusCode::OK);
    let trashed_at = e.trash_list().await["items"][0]["trashed_at"]
        .as_i64()
        .unwrap();
    let mut rx = e.state.events.subscribe();
    let (t, s, ev) = (&e.state.trash, &e.state.settings, &e.state.events);
    // 期限の前は何も消さない
    assert_eq!(purge_trash(t, s, ev, trashed_at + 6 * DAY), 0);
    assert!(rx.try_recv().is_err());
    assert_eq!(purge_trash(t, s, ev, trashed_at + 7 * DAY), 1);
    assert!(matches!(rx.try_recv(), Ok(LocalEvent::TrashChanged)));
    assert_eq!(e.trash_list().await["items"], serde_json::json!([]));
}
