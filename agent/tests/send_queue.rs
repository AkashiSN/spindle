#![cfg(feature = "fake")]
//! 送信の待ち行列（計画 5 Task 11）。偽の受け手（`FakeServer`）へ、ステージングの Done の盤を 1 枚ずつ送る。
//! 盤は `StagingStore` の世代の規則どおりに作る（中身は FakeServer が sha256 だけを照合するので任意のバイト列）

use std::sync::{Arc, Mutex};
use std::time::Duration;

use spindle_agent::rips::events::{EventBus, LocalEvent};
use spindle_agent::rips::store::{DiscId, NewDisc, RipState, StagingStore, TrackFile};
use spindle_agent::send::queue::{
    SendConfig, SendError, SendQueue, ACCESS_MESSAGE, NETWORK_MESSAGE, PLACED_MESSAGE,
};
use spindle_agent::send::state::{
    apply_draft, apply_status, current_send, status_order, ConfirmedDraft, FailureKind, SendPhase,
    SendState,
};
use spindle_agent::server::fake::FakeServer;
use spindle_agent::server::Server;
use spindle_agent::ui::ServerFactory;
use spindle_cd::device::DiscIds;
use spindle_cd::fake;
use spindle_cd::riplog::{OffsetSource, RipOrigin, RipReport, TrackCrcs, TrackRead};
use spindle_cd::sendproto::{draft_sha256, RipStatus, ServerRipState, AGENT_CHUNK};
use spindle_cd::sidecar::{RipEntry, RipSidecar, SIDECAR_NAME, SIDECAR_VERSION};
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;

const NAMES: [&str; 3] = ["01.flac", "02.flac", "03.flac"];
/// fake::toc() の音声トラックのセクタ数
const SECTORS: [u64; 3] = [750, 600, 900];

struct T {
    _dir: TempDir,
    store: Arc<StagingStore>,
    server: FakeServer,
    events: EventBus,
    busy: Arc<Mutex<Option<DiscId>>>,
    queue: Arc<SendQueue>,
    shutdown: CancellationToken,
}

impl Drop for T {
    fn drop(&mut self) {
        self.shutdown.cancel();
    }
}

fn env(retry_delays: Vec<Duration>) -> T {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(StagingStore::new(dir.path()));
    let server = FakeServer::new("u");
    let s = server.clone();
    let factory: ServerFactory = Box::new(move || Ok(Box::new(s.clone()) as Box<dyn Server>));
    let events = EventBus::new();
    let busy: Arc<Mutex<Option<DiscId>>> = Arc::default();
    let b = Arc::clone(&busy);
    let queue = SendQueue::new(SendConfig {
        store: Arc::clone(&store),
        server: Arc::new(factory),
        events: events.clone(),
        busy: Arc::new(move || b.lock().unwrap().clone()),
        retry_delays,
        cleanup: None,
    });
    T {
        _dir: dir,
        store,
        server,
        events,
        busy,
        queue,
        shutdown: CancellationToken::new(),
    }
}

impl T {
    fn start(&self) {
        self.queue.spawn(self.shutdown.clone());
    }

    async fn idle(&self) {
        tokio::time::timeout(Duration::from_secs(60), self.queue.wait_idle())
            .await
            .expect("待ち行列が止まらない");
    }

    fn send_of(&self, id: &DiscId) -> SendState {
        let r = self.store.load(id).unwrap();
        current_send(&r).cloned().expect("送信の状態が無い")
    }

    fn rip_id(&self, id: &DiscId) -> String {
        self.store.load(id).unwrap().rip_id
    }

    /// 盤のファイルの中身
    fn body(&self, id: &DiscId, name: &str) -> Vec<u8> {
        let r = self.store.load(id).unwrap();
        std::fs::read(self.store.artifact_dir(id, r.artifacts).join(name)).unwrap()
    }

    fn assert_received_all(&self, id: &DiscId) {
        let rip = self.rip_id(id);
        for n in NAMES {
            assert_eq!(
                self.server.rip_received(&rip, n).as_deref(),
                Some(self.body(id, n).as_slice()),
                "{n} の受け取りがファイルと一致しない"
            );
        }
    }

    fn set_title(&self, id: &DiscId, album: &str) -> String {
        let d = self
            .store
            .update_draft(id, |d| {
                d.metadata.album = album.into();
                d.rev += 1;
                Ok(())
            })
            .unwrap();
        draft_sha256(&d.metadata)
    }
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

/// 取り込み済み（Done・成果物の世代 1）の盤。ファイルの大きさは `sizes`（中身は盤ごとに違う）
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

const SMALL: [usize; 3] = [1000, 2000, 3000];

fn status(state: ServerRipState, generation: u32, seq: u64) -> RipStatus {
    RipStatus {
        rip_id: "r".into(),
        state,
        generation: Some(generation),
        files: Vec::new(),
        inbox: None,
        draft: None,
        can_resend: false,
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

#[tokio::test]
async fn sends_one_disc_at_a_time_in_order() {
    let t = env(vec![]);
    let a = done_disc(&t.store, SMALL);
    let b = done_disc(&t.store, [10, 20, 30]);
    t.start();
    t.queue.enqueue(&[a.clone(), b.clone()], false).unwrap();
    t.idle().await;
    for id in [&a, &b] {
        let st = t.send_of(id);
        assert_eq!(st.phase, SendPhase::Sent);
        assert_eq!(
            st.last_status.as_ref().unwrap().state,
            ServerRipState::PendingApproval
        );
        t.assert_received_all(id);
    }
    // 受け取り順は盤ごとにまとまる（1 枚目を全部送ってから 2 枚目）
    let order: Vec<String> = t.server.rip_chunk_log().into_iter().map(|c| c.0).collect();
    let (ra, rb) = (t.rip_id(&a), t.rip_id(&b));
    assert_eq!(
        order,
        [ra.clone(), ra.clone(), ra, rb.clone(), rb.clone(), rb]
    );
    assert_eq!(t.server.rip_publish_count(), 2);
    let v = t.queue.view();
    assert_eq!(v.done_in_run, 2);
    assert_eq!(v.total_in_run, 2);
    assert_eq!(v.bytes_sent, v.bytes_total);
    assert_eq!(v.bytes_total, 6060);
    assert!(v.active.is_none() && v.queued.is_empty());
}

#[tokio::test]
async fn resume_after_cut_continues_from_server_offset() {
    let t = env(vec![]);
    // 01.flac は 3 チャンク。2 回目のチャンク（01.flac の 8 MiB から）で切れる
    let id = done_disc(&t.store, [2 * AGENT_CHUNK + 123, 500, 600]);
    t.server.cut_chunk_after(2);
    t.start();
    t.queue.enqueue(std::slice::from_ref(&id), false).unwrap();
    t.idle().await;
    let st = t.send_of(&id);
    assert_eq!(st.phase, SendPhase::Failed);
    let f = st.failure.unwrap();
    assert_eq!(f.kind, FailureKind::Network);
    assert_eq!(f.message, NETWORK_MESSAGE);

    // 失敗した盤は「すべて続きから」には入らない（選んで続ける）
    t.queue.resume(None).unwrap();
    t.idle().await;
    assert_eq!(t.send_of(&id).phase, SendPhase::Failed);
    assert_eq!(t.server.rip_begin_calls(), 1);

    t.queue.resume(Some(std::slice::from_ref(&id))).unwrap();
    t.idle().await;
    assert_eq!(t.send_of(&id).phase, SendPhase::Sent);
    t.assert_received_all(&id);
    // 重複も欠落も無い: 受け取ったチャンクは (名前, 位置) が一意で、01.flac は 0・8M・16M
    let log = t.server.rip_chunk_log();
    let mut keys: Vec<(String, u64)> = log.iter().map(|c| (c.1.clone(), c.2)).collect();
    let n = keys.len();
    keys.sort();
    keys.dedup();
    assert_eq!(keys.len(), n, "{log:?}");
    let first: Vec<u64> = log
        .iter()
        .filter(|c| c.1 == "01.flac")
        .map(|c| c.2)
        .collect();
    let chunk = AGENT_CHUNK as u64;
    assert_eq!(first, [0, chunk, 2 * chunk]);
    assert_eq!(n, 5);
    assert_eq!(t.server.rip_chunk_calls(), 6);
}

#[tokio::test]
async fn access_expiry_mid_send_pauses_queue() {
    let t = env(vec![]);
    let a = done_disc(&t.store, SMALL);
    let b = done_disc(&t.store, SMALL);
    t.server.expire_access_after_chunks(3);
    t.start();
    t.queue.enqueue(&[a.clone(), b.clone()], false).unwrap();
    t.idle().await;
    let sa = t.send_of(&a);
    assert_eq!(sa.phase, SendPhase::Paused);
    let f = sa.failure.unwrap();
    assert_eq!(f.kind, FailureKind::AccessLogin);
    assert_eq!(f.message, ACCESS_MESSAGE);
    assert_eq!(t.send_of(&b).phase, SendPhase::Queued);
    let v = t.queue.view();
    assert_eq!(v.blocked, Some(FailureKind::AccessLogin));
    assert_eq!(v.queued, [a.clone(), b.clone()]);
    assert!(v.active.is_none());
    // 1 枚目の 01・02 の分だけ送った
    assert_eq!((v.bytes_sent, v.bytes_total), (3000, 12000));
    assert_eq!((v.done_in_run, v.total_in_run), (0, 2));

    t.server.restore_access();
    t.queue.resume(None).unwrap();
    t.idle().await;
    for id in [&a, &b] {
        assert_eq!(t.send_of(id).phase, SendPhase::Sent);
        assert_eq!(t.send_of(id).failure, None);
        t.assert_received_all(id);
    }
    // 1 枚目は続きから（01・02 は送り直さない）
    let ra = t.rip_id(&a);
    let names: Vec<String> = t
        .server
        .rip_chunk_log()
        .into_iter()
        .filter(|c| c.0 == ra)
        .map(|c| c.1)
        .collect();
    assert_eq!(names, NAMES);
    let v = t.queue.view();
    assert_eq!(v.blocked, None);
    // 続きからの begin が返す受け取り済みを二重に数えない
    assert_eq!((v.bytes_sent, v.bytes_total), (12000, 12000));
    assert_eq!((v.done_in_run, v.total_in_run), (2, 2));
}

#[tokio::test]
async fn preflight_access_login_blocks_before_any_bytes() {
    let t = env(vec![]);
    let a = done_disc(&t.store, SMALL);
    let b = done_disc(&t.store, SMALL);
    t.server.expire_access_all();
    t.start();
    t.queue.enqueue(&[a.clone(), b.clone()], false).unwrap();
    t.idle().await;
    assert_eq!(t.queue.view().blocked, Some(FailureKind::AccessLogin));
    assert_eq!(t.server.rip_begin_calls(), 0);
    assert_eq!(t.server.rip_chunk_calls(), 0);
    assert_eq!(t.send_of(&a).phase, SendPhase::Queued);
    assert_eq!(t.send_of(&b).phase, SendPhase::Queued);

    t.server.restore_access();
    t.queue.resume(None).unwrap();
    t.idle().await;
    assert_eq!(t.send_of(&a).phase, SendPhase::Sent);
    assert_eq!(t.send_of(&b).phase, SendPhase::Sent);
}

#[tokio::test]
async fn verify_mismatch_marks_failed_and_resend_restarts_file() {
    let t = env(vec![]);
    let id = done_disc(&t.store, SMALL);
    t.server.verify_fail_once("01.flac");
    t.start();
    t.queue.enqueue(std::slice::from_ref(&id), false).unwrap();
    t.idle().await;
    let st = t.send_of(&id);
    assert_eq!(st.phase, SendPhase::Failed);
    let f = st.failure.unwrap();
    assert_eq!(f.kind, FailureKind::VerifyMismatch);
    assert_eq!(f.message, "サーバでの照合が一致しませんでした（01.flac）");
    assert_eq!(t.server.rip_publish_count(), 0);

    t.queue.resume(Some(std::slice::from_ref(&id))).unwrap();
    t.idle().await;
    assert_eq!(t.send_of(&id).phase, SendPhase::Sent);
    t.assert_received_all(&id);
    // 01.flac だけが 0 から全部もう一度送られる
    let sent: Vec<(String, u64, usize)> = t
        .server
        .rip_chunk_log()
        .into_iter()
        .map(|c| (c.1, c.2, c.3))
        .collect();
    assert_eq!(
        sent,
        [
            ("01.flac".into(), 0, 1000),
            ("02.flac".into(), 0, 2000),
            ("03.flac".into(), 0, 3000),
            ("01.flac".into(), 0, 1000),
        ]
    );
}

#[tokio::test]
async fn waits_for_server_verification_by_polling() {
    let t = env(vec![]);
    let id = done_disc(&t.store, SMALL);
    t.server.verify_delay("01.flac", 3);
    t.start();
    t.queue.enqueue(std::slice::from_ref(&id), false).unwrap();
    t.idle().await;
    assert_eq!(t.send_of(&id).phase, SendPhase::Sent);
    assert_eq!(t.server.rip_publish_count(), 1);
    // 下見 1 回 + 照合中の 3 回 + 照合済みの 1 回。チャンクの要求は増えない
    assert!(t.server.rip_status_batches().len() >= 4);
    assert_eq!(t.server.rip_chunk_calls(), 3);
}

#[tokio::test]
async fn lost_publish_response_keeps_later_edit_dirty() {
    let t = env(vec![]);
    let id = done_disc(&t.store, SMALL);
    let sha_a = t.set_title(&id, "A");
    t.server.lose_publish_response();
    t.start();
    t.queue.enqueue(std::slice::from_ref(&id), false).unwrap();
    t.idle().await;
    let st = t.send_of(&id);
    assert_eq!(st.phase, SendPhase::Failed);
    assert_eq!(st.failure.unwrap().kind, FailureKind::Network);
    assert_eq!(st.publish_draft_sha256.as_deref(), Some(sha_a.as_str()));
    assert_eq!(st.confirmed_draft, None);

    let sha_b = t.set_title(&id, "B");
    t.queue.resume(Some(std::slice::from_ref(&id))).unwrap();
    t.idle().await;
    let st = t.send_of(&id);
    assert_eq!(st.phase, SendPhase::Sent);
    // 届いたのは A（応答の status.draft）。B はまだ届いていない（未送信の編集のまま）
    let c = st.confirmed_draft.unwrap();
    assert_eq!(c.sha256, sha_a);
    assert_ne!(c.sha256, sha_b);
    assert_eq!(t.server.rip_publish_count(), 1);
    let pubd = t.server.rip_published(&t.rip_id(&id)).unwrap();
    assert_eq!(pubd.draft_sha256, sha_a);
}

#[tokio::test]
async fn stop_pauses_and_resume_continues() {
    let t = env(vec![]);
    let a = done_disc(&t.store, SMALL);
    let b = done_disc(&t.store, SMALL);
    // 1 枚目を照合待ちに留める（問い合わせは 2 秒おき）
    t.server.verify_delay("01.flac", 100);
    t.start();
    t.queue.enqueue(&[a.clone(), b.clone()], false).unwrap();
    tokio::time::timeout(Duration::from_secs(30), async {
        while t.server.rip_chunk_calls() < 3 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    t.queue.stop();
    t.idle().await;
    assert_eq!(t.send_of(&a).phase, SendPhase::Paused);
    assert_eq!(t.send_of(&a).failure, None);
    assert_eq!(t.send_of(&b).phase, SendPhase::Paused);
    assert_eq!(t.server.rip_publish_count(), 0);
    assert!(t.queue.view().queued.is_empty());

    t.server.verify_delay("01.flac", 0);
    t.queue.resume(None).unwrap();
    t.idle().await;
    assert_eq!(t.send_of(&a).phase, SendPhase::Sent);
    assert_eq!(t.send_of(&b).phase, SendPhase::Sent);
    // 1 枚目は送り直さない（3 + 3 チャンク）
    assert_eq!(t.server.rip_chunk_calls(), 6);
}

#[tokio::test]
async fn lost_publish_response_resend_marks_sent() {
    let t = env(vec![Duration::from_millis(10)]);
    let id = done_disc(&t.store, SMALL);
    let sha = t.set_title(&id, "A");
    t.server.lose_publish_response();
    t.start();
    t.queue.enqueue(std::slice::from_ref(&id), false).unwrap();
    t.idle().await;
    let st = t.send_of(&id);
    assert_eq!(st.phase, SendPhase::Sent);
    assert_eq!(t.server.rip_publish_count(), 1);
    assert_eq!(
        st.confirmed_draft,
        Some(ConfirmedDraft {
            generation: 1,
            rev: 1,
            sha256: sha,
        })
    );
}

#[tokio::test]
async fn not_done_disc_cannot_be_enqueued() {
    let t = env(vec![]);
    let r = t
        .store
        .create(NewDisc {
            toc: fake::toc().unwrap(),
            ids: DiscIds {
                isrcs: vec![None; 3],
                mcn: None,
            },
            drive_model: None,
            host: "mbp".into(),
            now: 1,
        })
        .unwrap();
    assert_eq!(
        t.queue.enqueue(std::slice::from_ref(&r.id), false),
        Err(SendError::NotDone)
    );
    let missing = DiscId::parse("00000000000000ff").unwrap();
    assert_eq!(t.queue.enqueue(&[missing], false), Err(SendError::NotFound));
    // 1 枚でも送れない盤があれば何も積まない
    let ok = done_disc(&t.store, SMALL);
    assert_eq!(
        t.queue.enqueue(&[ok.clone(), r.id.clone()], false),
        Err(SendError::NotDone)
    );
    assert!(t.queue.view().queued.is_empty());
    assert!(t.store.load(&ok).unwrap().send.is_none());
}

#[test]
fn recover_turns_sending_into_paused() {
    let dir = tempfile::tempdir().unwrap();
    let store = StagingStore::new(dir.path());
    let phases = [
        (SendPhase::Queued, SendPhase::Paused),
        (SendPhase::Sending, SendPhase::Paused),
        (SendPhase::Publishing, SendPhase::Paused),
        (SendPhase::Sent, SendPhase::Sent),
        (SendPhase::Failed, SendPhase::Failed),
    ];
    let ids: Vec<DiscId> = phases
        .iter()
        .map(|(from, _)| {
            let id = done_disc(&store, SMALL);
            put_send(&store, &id, |s| s.phase = *from);
            id
        })
        .collect();
    store.recover().unwrap();
    for (id, (_, want)) in ids.iter().zip(phases) {
        let r = store.load(id).unwrap();
        assert_eq!(current_send(&r).unwrap().phase, want);
        assert_eq!(r.state, RipState::Done);
    }
}

#[tokio::test]
async fn busy_disc_is_refused() {
    let t = env(vec![]);
    let id = done_disc(&t.store, SMALL);
    *t.busy.lock().unwrap() = Some(id.clone());
    assert_eq!(
        t.queue.enqueue(std::slice::from_ref(&id), false),
        Err(SendError::Busy)
    );
    assert_eq!(
        t.queue.resume(Some(std::slice::from_ref(&id))),
        Err(SendError::Busy)
    );
    // 積んだ後に吸い出し（再照合）が始まった盤は送り始めない
    *t.busy.lock().unwrap() = None;
    t.queue.enqueue(std::slice::from_ref(&id), false).unwrap();
    *t.busy.lock().unwrap() = Some(id.clone());
    t.start();
    t.idle().await;
    let st = t.send_of(&id);
    assert_eq!(st.phase, SendPhase::Failed);
    assert_eq!(st.failure.unwrap().kind, FailureKind::Conflict);
    assert_eq!(t.server.rip_begin_calls(), 0);
}

#[tokio::test]
async fn send_state_survives_concurrent_commit() {
    let t = env(vec![]);
    let id = done_disc(&t.store, SMALL);
    put_send(&t.store, &id, |_| {});
    let (s1, id1) = (Arc::clone(&t.store), id.clone());
    let writer = std::thread::spawn(move || {
        for i in 0..200i64 {
            s1.update(&id1, |r| {
                let rip_id = r.rip_id.clone();
                let st = r.send.as_mut().filter(|s| s.rip_id == rip_id).unwrap();
                st.checked_at = Some(i);
                Ok(())
            })
            .unwrap();
        }
    });
    let (s2, id2) = (Arc::clone(&t.store), id.clone());
    let committer = std::thread::spawn(move || {
        let r = s2.load(&id2).unwrap();
        let (g, dir) = s2.begin_generation(&r).unwrap();
        let old = s2.artifact_dir(&id2, r.artifacts);
        for n in NAMES.iter().chain([&SIDECAR_NAME]) {
            std::fs::copy(old.join(n), dir.join(n)).unwrap();
        }
        let mut rec = r.clone();
        rec.updated_at = 999;
        s2.commit_generation(&mut rec, g, &|_| false).unwrap();
    });
    writer.join().unwrap();
    committer.join().unwrap();
    let r = t.store.load(&id).unwrap();
    assert_eq!(r.artifacts, 2);
    assert_eq!(r.updated_at, 999);
    assert_eq!(current_send(&r).unwrap().checked_at, Some(199));
}

#[tokio::test]
async fn stale_send_state_after_rip_id_change_is_reset() {
    let t = env(vec![]);
    let id = done_disc(&t.store, SMALL);
    let old = "f".repeat(32);
    t.store
        .update(&id, |r| {
            let mut st = SendState::new(&old, false);
            st.phase = SendPhase::Sent;
            st.last_status = Some(status(ServerRipState::Placed, 1, 9));
            st.last_order = Some((1, 9, 3));
            r.send = Some(st);
            Ok(())
        })
        .unwrap();
    assert!(current_send(&t.store.load(&id).unwrap()).is_none());
    t.start();
    t.queue.enqueue(std::slice::from_ref(&id), false).unwrap();
    t.idle().await;
    let st = t.send_of(&id);
    assert_eq!(st.rip_id, t.rip_id(&id));
    assert_eq!(st.phase, SendPhase::Sent);
    t.assert_received_all(&id);
    assert!(t
        .server
        .rip_chunk_log()
        .iter()
        .all(|c| c.0 == t.rip_id(&id) && c.2 == 0));
}

#[tokio::test]
async fn placed_disc_is_refused_even_without_refresh() {
    for state in [ServerRipState::Placed, ServerRipState::Approved] {
        let t = env(vec![]);
        let id = done_disc(&t.store, SMALL);
        // 最後に確かめた状態が配置済み（承認済み）。サーバの受信記録は消えている（Unknown）
        put_send(&t.store, &id, |s| {
            s.phase = SendPhase::Sent;
            s.last_status = Some(status(state, 1, 9));
            s.last_order = Some((1, 9, 3));
        });
        t.start();
        assert_eq!(
            t.queue.enqueue(std::slice::from_ref(&id), true),
            Err(SendError::AlreadyPlaced)
        );
        assert_eq!(
            t.queue.resume(Some(std::slice::from_ref(&id))),
            Err(SendError::AlreadyPlaced)
        );
        t.queue.resume(None).unwrap();
        t.idle().await;
        assert_eq!(t.server.rip_begin_calls(), 0);

        // 積まれた後に承認済み・配置済みを知った盤も（下見で Unknown）begin を呼ばない
        let t = env(vec![]);
        let id = done_disc(&t.store, SMALL);
        t.queue.enqueue(std::slice::from_ref(&id), true).unwrap();
        put_send(&t.store, &id, |s| {
            s.last_status = Some(status(state, 1, 9));
            s.last_order = Some((1, 9, 3));
        });
        t.start();
        t.idle().await;
        assert_eq!(t.server.rip_begin_calls(), 0);
        assert!(t.server.rip_received(&t.rip_id(&id), "01.flac").is_none());
        let st = t.send_of(&id);
        assert_eq!(st.phase, SendPhase::Failed);
        let f = st.failure.unwrap();
        assert_eq!(f.kind, FailureKind::AlreadyPlaced);
        assert_eq!(f.message, PLACED_MESSAGE);
        assert_eq!(st.last_status.unwrap().state, state);
        assert!(st.record_gone_at.is_some());
        assert!(t.queue.view().queued.is_empty());
    }
}

#[test]
fn status_order_discards_older_and_accepts_reopen() {
    let mut st = SendState::new("r", false);
    assert!(apply_status(
        &mut st,
        &status(ServerRipState::Placed, 1, 5),
        1
    ));
    // 遅れて届いた古い応答は捨てる
    assert!(!apply_status(
        &mut st,
        &status(ServerRipState::PendingApproval, 1, 4),
        2
    ));
    assert_eq!(
        st.last_status.as_ref().unwrap().state,
        ServerRipState::Placed
    );
    // 再開（サーバが seq を上げる）は反映
    assert!(apply_status(
        &mut st,
        &status(ServerRipState::PendingApproval, 1, 6),
        3
    ));
    assert_eq!(
        st.last_status.as_ref().unwrap().state,
        ServerRipState::PendingApproval
    );
    // 新しい世代の受け取り中は（seq が小さくても）反映
    assert!(apply_status(
        &mut st,
        &status(ServerRipState::Receiving, 2, 1),
        4
    ));
    assert_eq!(
        st.last_order,
        Some(status_order(&status(ServerRipState::Receiving, 2, 1)))
    );
}

#[test]
fn same_seq_stage_rises_are_accepted() {
    let mut st = SendState::new("r", false);
    for s in [
        ServerRipState::PendingApproval,
        ServerRipState::Approved,
        ServerRipState::Placed,
    ] {
        assert!(apply_status(&mut st, &status(s, 1, 7), 1), "{s:?}");
        assert_eq!(st.last_status.as_ref().unwrap().state, s);
    }
}

#[test]
fn same_seq_stage_drop_is_discarded_on_safe_side() {
    // 配置の失敗（approved → failed）は同じ seq で段が下がる。捨てられて Approved（送れない側）が残る
    let mut st = SendState::new("r", false);
    assert!(apply_status(
        &mut st,
        &status(ServerRipState::Approved, 1, 7),
        1
    ));
    assert!(!apply_status(
        &mut st,
        &status(ServerRipState::PendingApproval, 1, 7),
        2
    ));
    assert_eq!(
        st.last_status.as_ref().unwrap().state,
        ServerRipState::Approved
    );
    assert!(st.placed_or_approved());
}

#[test]
fn apply_draft_is_scoped_to_generation() {
    let mut st = SendState::new("r", false);
    apply_draft(&mut st, 1, 5, "g1r5");
    apply_draft(&mut st, 2, 1, "g2r1");
    assert_eq!(st.confirmed_draft.as_ref().unwrap().sha256, "g2r1");
    // 遅れた古い世代は何もしない
    apply_draft(&mut st, 1, 6, "g1r6");
    assert_eq!(st.confirmed_draft.as_ref().unwrap().sha256, "g2r1");
    // 同じ世代で rev が同じ・小さいものも何もしない
    apply_draft(&mut st, 2, 1, "other");
    assert_eq!(st.confirmed_draft.as_ref().unwrap().sha256, "g2r1");
    apply_draft(&mut st, 2, 2, "g2r2");
    assert_eq!(
        st.confirmed_draft,
        Some(ConfirmedDraft {
            generation: 2,
            rev: 2,
            sha256: "g2r2".into()
        })
    );
}

#[tokio::test]
async fn send_emits_send_changed_not_disc() {
    let t = env(vec![]);
    let id = done_disc(&t.store, SMALL);
    let mut rx = t.events.subscribe();
    t.start();
    t.queue.enqueue(std::slice::from_ref(&id), false).unwrap();
    t.idle().await;
    let mut got = Vec::new();
    while let Ok(e) = rx.try_recv() {
        got.push(e);
    }
    assert!(!got.iter().any(|e| matches!(e, LocalEvent::Disc(_))));
    assert!(got
        .iter()
        .any(|e| matches!(e, LocalEvent::SendChanged { id: x } if *x == id)));
    assert!(got.iter().any(|e| matches!(e, LocalEvent::Send(_))));
    // 最後の進み具合は送り終えた姿
    let last = got
        .iter()
        .rev()
        .find_map(|e| match e {
            LocalEvent::Send(v) => Some(v.clone()),
            _ => None,
        })
        .unwrap();
    assert!(last.active.is_none());
    assert_eq!(last.done_in_run, 1);
}

#[tokio::test]
async fn zero_length_file_is_sent_once_with_empty_chunk() {
    let t = env(vec![]);
    let id = done_disc(&t.store, [1000, 0, 3000]);
    t.start();
    t.queue.enqueue(std::slice::from_ref(&id), false).unwrap();
    t.idle().await;
    assert_eq!(t.send_of(&id).phase, SendPhase::Sent);
    let empties: Vec<_> = t
        .server
        .rip_chunk_log()
        .into_iter()
        .filter(|c| c.3 == 0)
        .collect();
    assert_eq!(empties.len(), 1);
    assert_eq!(empties[0].1, "02.flac");
}

#[tokio::test]
async fn discarded_resend_starts_new_generation() {
    let t = env(vec![]);
    let id = done_disc(&t.store, SMALL);
    t.start();
    t.queue.enqueue(std::slice::from_ref(&id), false).unwrap();
    t.idle().await;
    assert!(t.send_of(&id).confirmed_draft.is_some());
    let rip = t.rip_id(&id);
    t.server.set_rip_state(&rip, ServerRipState::Discarded);
    // resend: false は既存（破棄）を返す → Sent のまま last_status に Discarded
    t.queue.enqueue(std::slice::from_ref(&id), false).unwrap();
    t.idle().await;
    let st = t.send_of(&id);
    assert_eq!(st.phase, SendPhase::Sent);
    assert_eq!(st.last_status.unwrap().state, ServerRipState::Discarded);
    // 送り直す → 新しい世代を 0 から送る
    t.queue.enqueue(std::slice::from_ref(&id), true).unwrap();
    t.idle().await;
    let st = t.send_of(&id);
    assert_eq!(st.phase, SendPhase::Sent);
    assert_eq!(st.generation, Some(2));
    assert_eq!(st.confirmed_draft.as_ref().unwrap().generation, 2);
    assert_eq!(t.server.rip_publish_count(), 2);
}

/// 計画 4 の `rip_disc` で作った本物の成果物を送る（同梱ファイルは今の下書きと `companion_names` で描き直す）
#[tokio::test]
async fn ripped_disc_is_sent_with_redrawn_companions() {
    use agent_proto::RipSettings;
    use spindle_agent::rips::pipeline::{rip_disc, PipelineEnv};
    use spindle_cd::fake::{FakeDrive, FakeLookup, FakeReader, MemStore};
    spindle_cd::require_flac!();
    let t = env(vec![]);
    let r = t
        .store
        .create(NewDisc {
            toc: fake::toc().unwrap(),
            ids: DiscIds {
                isrcs: vec![Some("JPABC0000001".into()), None, None],
                mcn: None,
            },
            drive_model: Some(fake::DRIVE.into()),
            host: "mbp".into(),
            now: 100,
        })
        .unwrap();
    let penv = PipelineEnv {
        store: Arc::clone(&t.store),
        flac: std::path::PathBuf::from("flac"),
        settings: RipSettings::default(),
        host: "mbp".into(),
        events: EventBus::new(),
    };
    let reader = Arc::new(FakeReader::new(vec![fake::bytes(&fake::truth())]));
    let core = penv.core_env(
        &r.id,
        reader,
        Arc::new(FakeDrive {
            toc: fake::toc().unwrap(),
        }),
        Arc::new(FakeLookup::verifying(&fake::truth()).unwrap()),
        Arc::new(MemStore::default()),
        std::path::PathBuf::from("/dev/fake"),
    );
    rip_disc(&penv, &core, &r.id, CancellationToken::new())
        .await
        .unwrap();
    // 2 枚組の 2 枚目に直す（ステージングの同梱ファイルは rip.log のまま。送るときに描き直す）
    let d = t
        .store
        .update_draft(&r.id, |d| {
            d.metadata.album = "アルバム".into();
            d.metadata.disc_no = 2;
            d.metadata.disc_count = 2;
            d.rev += 1;
            Ok(())
        })
        .unwrap();
    t.start();
    t.queue.enqueue(std::slice::from_ref(&r.id), false).unwrap();
    t.idle().await;
    assert_eq!(t.send_of(&r.id).phase, SendPhase::Sent);
    t.assert_received_all(&r.id);
    let p = t.server.rip_published(&t.rip_id(&r.id)).unwrap();
    assert_eq!(p.rip.log, "rip2.log");
    assert_eq!(p.rip.files, NAMES);
    assert_eq!(p.rip.metadata, d.metadata);
    assert_eq!(p.draft, d.metadata);
    assert_eq!(p.draft_sha256, draft_sha256(&d.metadata));
    assert_eq!(p.rip.isrcs[0].as_deref(), Some("JPABC0000001"));
    assert!(
        p.companions.cue.contains("Track 01"),
        "{}",
        p.companions.cue
    );
    assert!(p.companions.toc.contains("アルバム"));
    assert!(p.companions.log.contains("取り込み: Mac で取り込み"));
    // ステージングのファイルは書き換えない
    let dir = t.store.artifact_dir(&r.id, 1);
    assert!(!std::fs::read_to_string(dir.join("disc.toc"))
        .unwrap()
        .contains("アルバム"));
}

/// 送り直しの後、受信記録が整理（GC）されて世代 1 で作り直されても、前の下書きの控えを持ち越さない
#[tokio::test]
async fn gc_recreated_receipt_resets_confirmed_draft() {
    let t = env(vec![]);
    let id = done_disc(&t.store, SMALL);
    let sha_a = t.set_title(&id, "A");
    t.start();
    t.queue.enqueue(std::slice::from_ref(&id), false).unwrap();
    t.idle().await;
    let rip = t.rip_id(&id);
    // 世代 1 の rev 5 まで A が届いた後で破棄された
    t.server.set_draft(&rip, 5, &sha_a);
    t.server.set_rip_state(&rip, ServerRipState::Discarded);
    t.queue.enqueue(std::slice::from_ref(&id), false).unwrap();
    t.idle().await;
    let st = t.send_of(&id);
    assert_eq!(
        st.last_status.as_ref().unwrap().state,
        ServerRipState::Discarded
    );
    assert_eq!(
        st.confirmed_draft,
        Some(ConfirmedDraft {
            generation: 1,
            rev: 5,
            sha256: sha_a.clone(),
        })
    );
    // サーバが受信記録を整理した → B で送り直す（世代 1・rev 1 から数え直す）
    t.server.forget_rip(&rip);
    let sha_b = t.set_title(&id, "B");
    t.queue.enqueue(std::slice::from_ref(&id), true).unwrap();
    t.idle().await;
    let st = t.send_of(&id);
    assert_eq!(st.phase, SendPhase::Sent);
    assert_eq!(st.generation, Some(1));
    assert_eq!(
        st.confirmed_draft,
        Some(ConfirmedDraft {
            generation: 1,
            rev: 1,
            sha256: sha_b.clone(),
        })
    );
    assert_eq!(st.publish_draft_sha256.as_deref(), Some(sha_b.as_str()));
    assert!(!st.resend);
}

/// 送り直しの公開の応答を失っても、続きは既存（承認待ち）を返させて Sent にする（resend を持ち越さない）
#[tokio::test]
async fn lost_publish_after_resend_resumes_as_sent() {
    let t = env(vec![]);
    let id = done_disc(&t.store, SMALL);
    t.start();
    t.queue.enqueue(std::slice::from_ref(&id), false).unwrap();
    t.idle().await;
    let rip = t.rip_id(&id);
    t.server.set_rip_state(&rip, ServerRipState::Discarded);
    t.server.lose_publish_response();
    t.queue.enqueue(std::slice::from_ref(&id), true).unwrap();
    t.idle().await;
    let st = t.send_of(&id);
    assert_eq!(st.phase, SendPhase::Failed);
    assert_eq!(st.failure.unwrap().kind, FailureKind::Network);
    assert_eq!(st.generation, Some(2));
    assert!(!st.resend);
    assert_eq!(t.server.rip_publish_count(), 2);

    t.queue.resume(Some(std::slice::from_ref(&id))).unwrap();
    t.idle().await;
    let st = t.send_of(&id);
    assert_eq!(st.phase, SendPhase::Sent);
    assert_eq!(
        st.last_status.as_ref().unwrap().state,
        ServerRipState::PendingApproval
    );
    assert_eq!(st.confirmed_draft.as_ref().unwrap().generation, 2);
    // 世代 2 の公開は 1 回だけ（合計は世代 1 と 2 の 2 回）
    assert_eq!(t.server.rip_publish_count(), 2);
}

/// サーバはチャンクを受け取ったが応答が失われた: やり直しで 409 offset を受け、その位置から続ける
#[tokio::test]
async fn lost_chunk_response_continues_from_reported_offset() {
    let t = env(vec![Duration::from_millis(1)]);
    let id = done_disc(&t.store, [AGENT_CHUNK + 500, 600, 700]);
    // 2 回目（01.flac の 8 MiB から）を受け取ってから応答を失う
    t.server.lose_chunk_response_at(2);
    t.start();
    t.queue.enqueue(std::slice::from_ref(&id), false).unwrap();
    t.idle().await;
    assert_eq!(t.send_of(&id).phase, SendPhase::Sent);
    t.assert_received_all(&id);
    // 受け取りは 01.flac の 0・8M、02、03 の 4 回だけ（やり直しは 409 で断られ、何も足さない）
    let log = t.server.rip_chunk_log();
    assert_eq!(log.len(), 4, "{log:?}");
    assert_eq!(t.server.rip_chunk_calls(), 5);
    let v = t.queue.view();
    assert_eq!(v.bytes_sent, v.bytes_total);
}

/// 受け取り済みの位置が進まないまま 409 offset が続くと、上限で Failed(Server) にする
#[tokio::test]
async fn offset_refusals_are_bounded() {
    let t = env(vec![]);
    let id = done_disc(&t.store, SMALL);
    t.server.refuse_offset(3);
    t.start();
    t.queue.enqueue(std::slice::from_ref(&id), false).unwrap();
    t.idle().await;
    assert_eq!(t.send_of(&id).phase, SendPhase::Sent);
    t.assert_received_all(&id);

    let t = env(vec![]);
    let id = done_disc(&t.store, SMALL);
    t.server.refuse_offset(4);
    t.start();
    t.queue.enqueue(std::slice::from_ref(&id), false).unwrap();
    t.idle().await;
    let st = t.send_of(&id);
    assert_eq!(st.phase, SendPhase::Failed);
    let f = st.failure.unwrap();
    assert_eq!(f.kind, FailureKind::Server);
    assert!(f.message.contains("01.flac"), "{}", f.message);
    assert_eq!(t.server.rip_chunk_calls(), 4);
}

/// 照合を待っている間にサーバの受信記録が無くなった → Sent ではなく Failed(Server)
#[tokio::test]
async fn record_gone_while_verifying_fails() {
    let t = env(vec![]);
    let id = done_disc(&t.store, SMALL);
    t.server.verify_delay("01.flac", 100);
    t.start();
    t.queue.enqueue(std::slice::from_ref(&id), false).unwrap();
    tokio::time::timeout(Duration::from_secs(30), async {
        while t.server.rip_chunk_calls() < 3 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    t.server.forget_rip(&t.rip_id(&id));
    t.idle().await;
    let st = t.send_of(&id);
    assert_eq!(st.phase, SendPhase::Failed);
    assert_eq!(st.failure.unwrap().kind, FailureKind::Server);
    assert_eq!(t.server.rip_publish_count(), 0);
}

#[tokio::test]
async fn begin_refused_as_already_placed_fails_as_already_placed() {
    let t = env(vec![]);
    let id = done_disc(&t.store, SMALL);
    // 受信記録は無いが、サーバの Library に同じ音声が揃っている（受信記録の GC の後など）
    t.server.set_library_has(&t.rip_id(&id));
    t.start();
    t.queue.enqueue(std::slice::from_ref(&id), false).unwrap();
    t.idle().await;
    let st = t.send_of(&id);
    assert_eq!(st.phase, SendPhase::Failed);
    let f = st.failure.unwrap();
    // 続きから送っても同じ理由で断られる失敗として区別する（画面は「続きから送る」を出さない）
    assert_eq!(f.kind, FailureKind::AlreadyPlaced);
    assert_eq!(
        f.message,
        "同じ音声の盤がもう Library にあります（サーバで取り込み済みなど）"
    );
    assert_eq!(st.generation, None);
    assert!(t.server.rip_chunk_log().is_empty());
    assert_eq!(t.server.rip_publish_count(), 0);

    // Library 側を直した（盤を外した）後は、選んで続ける（明示の操作）と送れる
    t.server.clear_library_has(&t.rip_id(&id));
    t.queue.resume(Some(std::slice::from_ref(&id))).unwrap();
    t.idle().await;
    let st = t.send_of(&id);
    assert_eq!(st.phase, SendPhase::Sent, "{:?}", st.failure);
    assert_eq!(st.failure, None);
}
