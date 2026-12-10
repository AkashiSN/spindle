#![cfg(feature = "fake")]
//! 計画 6 Task 3: Library の実ファイルで確かめた盤を削除待ちへ移す（自動）・破棄された盤を人の操作で移す。
//! 「確かめられないときは消さない」（回線の失敗・unconfirmed・absent・送信中や取り込み中・keep_rip_id）を押さえる

use std::sync::{Arc, Mutex};
use std::time::Duration;

use spindle_agent::rips::events::{EventBus, LocalEvent};
use spindle_agent::rips::store::{DiscId, DiscRecord, NewDisc, RipState, StagingStore, TrackFile};
use spindle_agent::rips::trash::{TrashListed, TrashReason, TrashStore};
use spindle_agent::send::cleanup::{auto_trash_reason, can_trash_discarded, Cleanup, ManualTrash};
use spindle_agent::send::queue::{SendConfig, SendLocks, SendQueue};
use spindle_agent::send::state::{current_send, FailureKind, SendFailure, SendPhase, SendState};
use spindle_agent::server::fake::FakeServer;
use spindle_agent::server::Server;
use spindle_agent::ui::ServerFactory;
use spindle_cd::device::DiscIds;
use spindle_cd::fake;
use spindle_cd::riplog::{OffsetSource, RipOrigin, RipReport, TrackCrcs, TrackRead};
use spindle_cd::sendproto::{LibraryAudio, RipStatus, ServerRipState};
use spindle_cd::sidecar::{RipEntry, RipSidecar, SIDECAR_NAME, SIDECAR_VERSION};
use tempfile::TempDir;
use tokio::sync::broadcast::Receiver;
use tokio_util::sync::CancellationToken;

const NAMES: [&str; 3] = ["01.flac", "02.flac", "03.flac"];
const SECTORS: [u64; 3] = [750, 600, 900];
const NOW: i64 = 1_000_000;

struct T {
    _dir: TempDir,
    store: Arc<StagingStore>,
    trash: Arc<TrashStore>,
    server: FakeServer,
    events: EventBus,
    busy: Arc<Mutex<Option<DiscId>>>,
    cleanup: Arc<Cleanup>,
    locks: SendLocks,
}

fn env() -> T {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(StagingStore::new(dir.path()));
    let trash = Arc::new(TrashStore::new(dir.path()));
    let events = EventBus::new();
    let busy: Arc<Mutex<Option<DiscId>>> = Arc::default();
    let b = Arc::clone(&busy);
    let cleanup = Arc::new(Cleanup::new(
        Arc::clone(&store),
        Arc::clone(&trash),
        events.clone(),
        Arc::new(move || b.lock().unwrap().clone()),
    ));
    T {
        _dir: dir,
        store,
        trash,
        server: FakeServer::new("u"),
        events,
        busy,
        cleanup,
        locks: SendLocks::default(),
    }
}

impl T {
    fn sweep(&self, held: &dyn Fn(&DiscId) -> bool) -> spindle_agent::send::cleanup::SweepOutcome {
        self.cleanup
            .sweep(&self.server, &self.locks, held, NOW)
            .unwrap()
    }

    fn md5s(&self, id: &DiscId) -> Vec<String> {
        self.store
            .load(id)
            .unwrap()
            .tracks
            .iter()
            .map(|t| t.pcm_md5.clone())
            .collect()
    }

    fn trashed(&self) -> Vec<(DiscId, TrashReason)> {
        self.trash
            .list()
            .unwrap()
            .into_iter()
            .filter_map(|l| match l {
                TrashListed::Ok { note, .. } => Some((note.id, note.reason)),
                TrashListed::Broken { .. } => None,
            })
            .collect()
    }

    fn library_check(&self, id: &DiscId) -> Option<LibraryAudio> {
        let r = self.store.load(id).unwrap();
        current_send(&r)
            .and_then(|s| s.library_check.as_ref())
            .map(|c| c.audio)
    }
}

fn no_hold(_: &DiscId) -> bool {
    false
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

/// 取り込み済み（Done・成果物の世代 1）の盤。PCM MD5 は盤ごとに違う
fn done_disc(store: &StagingStore) -> DiscId {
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
    for (i, name) in NAMES.iter().enumerate() {
        let body: Vec<u8> = (0..(1000 * (i + 1)))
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
            pcm_md5: format!("{}{:016x}", r.id.as_str(), i + 1),
            samples: SECTORS[i] * fake::SECTOR,
            size: body.len() as u64,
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

fn status(rip_id: &str, state: ServerRipState) -> RipStatus {
    RipStatus {
        rip_id: rip_id.into(),
        state,
        generation: Some(1),
        files: Vec::new(),
        inbox: None,
        draft: None,
        can_resend: false,
        seq: 1,
    }
}

/// 送り終えてサーバの状態が `state` の盤にする
fn put_state(store: &StagingStore, id: &DiscId, state: ServerRipState) {
    store
        .update(id, |r| {
            let mut st = SendState::new(&r.rip_id, false);
            st.phase = SendPhase::Sent;
            st.generation = Some(1);
            st.last_status = Some(status(&r.rip_id, state));
            r.send = Some(st);
            Ok(())
        })
        .unwrap();
}

fn placed_disc(store: &StagingStore) -> DiscId {
    let id = done_disc(store);
    put_state(store, &id, ServerRipState::Placed);
    id
}

fn got_trash_changed(rx: &mut Receiver<LocalEvent>) -> bool {
    while let Ok(e) = rx.try_recv() {
        if e == LocalEvent::TrashChanged {
            return true;
        }
    }
    false
}

#[test]
fn auto_trash_reason_rules() {
    let t = env();
    let id = done_disc(&t.store);
    let base = t.store.load(&id).unwrap();
    let with = |f: &dyn Fn(&mut DiscRecord)| {
        let mut r = base.clone();
        let mut st = SendState::new(&r.rip_id, false);
        st.phase = SendPhase::Sent;
        r.send = Some(st);
        f(&mut r);
        r
    };
    let set_state = |state: ServerRipState| {
        move |r: &mut DiscRecord| {
            let rip = r.rip_id.clone();
            r.send.as_mut().unwrap().last_status = Some(status(&rip, state));
        }
    };

    // 配置済み → Placed
    assert_eq!(
        auto_trash_reason(&with(&set_state(ServerRipState::Placed))),
        Some(TrashReason::Placed)
    );
    // begin が already_placed で断った（last_status 無し）→ AlreadyPlaced
    let ap = |r: &mut DiscRecord| {
        let st = r.send.as_mut().unwrap();
        st.phase = SendPhase::Failed;
        st.failure = Some(SendFailure {
            kind: FailureKind::AlreadyPlaced,
            message: "x".into(),
        });
    };
    assert_eq!(
        auto_trash_reason(&with(&ap)),
        Some(TrashReason::AlreadyPlaced)
    );
    // 下見で Unknown を反映した後に already_placed で断られた盤も同じ
    assert_eq!(
        auto_trash_reason(&with(&|r| {
            set_state(ServerRipState::Unknown)(r);
            ap(r);
        })),
        Some(TrashReason::AlreadyPlaced)
    );
    // 下見・送り始めの検査が承認済みに付けた AlreadyPlaced は begin の already_placed ではない（移さない）
    assert_eq!(
        auto_trash_reason(&with(&|r| {
            set_state(ServerRipState::Approved)(r);
            ap(r);
        })),
        None
    );
    // 承認済み・承認待ち・破棄・確かめられない・記録無しは移さない
    for s in [
        ServerRipState::Approved,
        ServerRipState::PendingApproval,
        ServerRipState::Discarded,
        ServerRipState::Unconfirmed,
        ServerRipState::Unknown,
        ServerRipState::Receiving,
    ] {
        assert_eq!(auto_trash_reason(&with(&set_state(s))), None, "{s:?}");
    }
    // 送信中・積まれた盤は移さない
    for p in [SendPhase::Sending, SendPhase::Queued, SendPhase::Publishing] {
        assert_eq!(
            auto_trash_reason(&with(&|r| {
                set_state(ServerRipState::Placed)(r);
                r.send.as_mut().unwrap().phase = p;
            })),
            None,
            "{p:?}"
        );
        assert_eq!(
            auto_trash_reason(&with(&|r| {
                ap(r);
                r.send.as_mut().unwrap().phase = p;
            })),
            None,
            "{p:?}"
        );
    }
    // 戻した取り込み（keep_rip_id == rip_id）は移さない。古い rip_id の印なら移す
    assert_eq!(
        auto_trash_reason(&with(&|r| {
            set_state(ServerRipState::Placed)(r);
            r.keep_rip_id = Some(r.rip_id.clone());
        })),
        None
    );
    assert_eq!(
        auto_trash_reason(&with(&|r| {
            set_state(ServerRipState::Placed)(r);
            r.keep_rip_id = Some("f".repeat(32));
        })),
        Some(TrashReason::Placed)
    );
    // 取り込みが終わっていない盤は移さない
    assert_eq!(
        auto_trash_reason(&with(&|r| {
            set_state(ServerRipState::Placed)(r);
            r.state = RipState::Failed;
        })),
        None
    );
    // 送信の状態が古い取り込みのもの（照合し直しで rip_id が変わった）は移さない
    assert_eq!(
        auto_trash_reason(&with(&|r| {
            set_state(ServerRipState::Placed)(r);
            r.send.as_mut().unwrap().rip_id = "e".repeat(32);
        })),
        None
    );
    // 送信の状態が無い盤は移さない
    let mut none = base.clone();
    none.send = None;
    assert_eq!(auto_trash_reason(&none), None);
}

#[test]
fn can_trash_discarded_rules() {
    let t = env();
    let id = done_disc(&t.store);
    put_state(&t.store, &id, ServerRipState::Discarded);
    let r = t.store.load(&id).unwrap();
    assert!(can_trash_discarded(&r));
    let mut q = r.clone();
    q.send.as_mut().unwrap().phase = SendPhase::Queued;
    assert!(!can_trash_discarded(&q));
    let mut f = r.clone();
    f.state = RipState::Failed;
    assert!(!can_trash_discarded(&f));
    let mut old = r.clone();
    old.send.as_mut().unwrap().rip_id = "e".repeat(32);
    assert!(!can_trash_discarded(&old));
    put_state(&t.store, &id, ServerRipState::Placed);
    assert!(!can_trash_discarded(&t.store.load(&id).unwrap()));
}

#[test]
fn sweep_moves_placed_disc_when_server_verifies() {
    let t = env();
    let id = placed_disc(&t.store);
    t.server
        .set_library_audio(&t.md5s(&id), LibraryAudio::Verified);
    let md5s = t.md5s(&id);
    let mut rx = t.events.subscribe();
    let out = t.sweep(&no_hold);
    assert_eq!(out.moved, 1);
    assert!(out.stopped.is_none());
    let calls = t.server.library_audio_calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].pcm_md5s, md5s);
    assert!(t.store.load(&id).is_err());
    assert_eq!(t.trashed(), vec![(id, TrashReason::Placed)]);
    assert!(got_trash_changed(&mut rx));
}

#[test]
fn sweep_keeps_disc_when_unconfirmed_or_absent() {
    let t = env();
    let a = placed_disc(&t.store);
    let b = placed_disc(&t.store);
    // a: 1 本だけ実ファイルで確かめられない。b: 何も登録しない（Library に無い）
    let ma = t.md5s(&a);
    t.server.set_library_audio(&ma, LibraryAudio::Verified);
    t.server
        .set_library_audio(&ma[1..2], LibraryAudio::Unconfirmed);
    let out = t.sweep(&no_hold);
    assert_eq!(out.moved, 0);
    assert!(out.stopped.is_none());
    assert_eq!(t.server.library_audio_calls().len(), 2);
    assert!(t.store.load(&a).is_ok());
    assert!(t.store.load(&b).is_ok());
    assert_eq!(t.library_check(&a), Some(LibraryAudio::Unconfirmed));
    assert_eq!(t.library_check(&b), Some(LibraryAudio::Absent));
    assert!(t.trashed().is_empty());
}

#[test]
fn sweep_keeps_disc_with_duplicate_md5() {
    let t = env();
    let id = placed_disc(&t.store);
    // 同じ PCM のトラックを 2 本含む盤（無音のトラックなど）
    t.store
        .update(&id, |r| {
            r.tracks[2].pcm_md5 = r.tracks[0].pcm_md5.clone();
            Ok(())
        })
        .unwrap();
    t.server
        .set_library_audio(&t.md5s(&id), LibraryAudio::Verified);
    let out = t.sweep(&no_hold);
    assert_eq!(out.moved, 0);
    assert!(t.store.load(&id).is_ok());
    assert_eq!(t.library_check(&id), Some(LibraryAudio::Unconfirmed));
}

#[test]
fn sweep_keeps_disc_on_network_error_and_stops() {
    let t = env();
    let a = placed_disc(&t.store);
    let b = placed_disc(&t.store);
    t.server
        .set_library_audio(&t.md5s(&a), LibraryAudio::Verified);
    t.server
        .set_library_audio(&t.md5s(&b), LibraryAudio::Verified);
    t.server.fail_library_audio(1);
    let out = t.sweep(&no_hold);
    assert_eq!(out.moved, 0);
    assert!(out.stopped.is_some());
    assert_eq!(t.server.library_audio_calls().len(), 1);
    assert!(t.store.load(&a).is_ok());
    assert!(t.store.load(&b).is_ok());
    // 何も書かない
    assert_eq!(t.library_check(&a), None);
    assert_eq!(t.library_check(&b), None);
}

#[test]
fn sweep_skips_disc_held_by_queue_or_busy() {
    let t = env();
    let a = placed_disc(&t.store);
    let b = placed_disc(&t.store);
    t.server
        .set_library_audio(&t.md5s(&a), LibraryAudio::Verified);
    t.server
        .set_library_audio(&t.md5s(&b), LibraryAudio::Verified);
    *t.busy.lock().unwrap() = Some(b.clone());
    let held_a = a.clone();
    let out = t.sweep(&move |id: &DiscId| *id == held_a);
    assert_eq!(out.moved, 0);
    assert!(t.server.library_audio_calls().is_empty());
    assert!(t.store.load(&a).is_ok());
    assert!(t.store.load(&b).is_ok());
}

#[test]
fn discarded_is_never_auto_trashed() {
    let t = env();
    let id = done_disc(&t.store);
    put_state(&t.store, &id, ServerRipState::Discarded);
    t.server
        .set_library_audio(&t.md5s(&id), LibraryAudio::Verified);
    let out = t.sweep(&no_hold);
    assert_eq!(out.moved, 0);
    assert!(t.server.library_audio_calls().is_empty());
    assert!(t.store.load(&id).is_ok());
}

#[test]
fn trash_discarded_requires_discarded_state() {
    let t = env();
    let p = placed_disc(&t.store);
    let d = done_disc(&t.store);
    put_state(&t.store, &d, ServerRipState::Discarded);
    assert!(matches!(
        t.cleanup.trash_discarded(&t.locks, &no_hold, &p, NOW),
        Err(ManualTrash::NotDiscarded)
    ));
    assert!(t.store.load(&p).is_ok());
    let mut rx = t.events.subscribe();
    let key = t
        .cleanup
        .trash_discarded(&t.locks, &no_hold, &d, NOW)
        .unwrap();
    assert_eq!(key.disc_id(), d);
    assert!(t.store.load(&d).is_err());
    assert_eq!(t.trashed(), vec![(d, TrashReason::Discarded)]);
    assert!(t.server.library_audio_calls().is_empty());
    assert!(got_trash_changed(&mut rx));
    // 無い盤
    let missing = DiscId::parse("00000000000000ff").unwrap();
    assert!(matches!(
        t.cleanup.trash_discarded(&t.locks, &no_hold, &missing, NOW),
        Err(ManualTrash::NotFound)
    ));
}

#[test]
fn trash_discarded_refuses_busy_or_queued_disc() {
    let t = env();
    let d = done_disc(&t.store);
    put_state(&t.store, &d, ServerRipState::Discarded);
    *t.busy.lock().unwrap() = Some(d.clone());
    assert!(matches!(
        t.cleanup.trash_discarded(&t.locks, &no_hold, &d, NOW),
        Err(ManualTrash::Busy)
    ));
    *t.busy.lock().unwrap() = None;
    assert!(matches!(
        t.cleanup
            .trash_discarded(&t.locks, &|_: &DiscId| true, &d, NOW),
        Err(ManualTrash::Busy)
    ));
    assert!(t.store.load(&d).is_ok());
}

#[test]
fn restored_disc_is_not_auto_trashed_again() {
    let t = env();
    let id = placed_disc(&t.store);
    t.server
        .set_library_audio(&t.md5s(&id), LibraryAudio::Verified);
    assert_eq!(t.sweep(&no_hold).moved, 1);
    let key = match t.trash.list().unwrap().remove(0) {
        TrashListed::Ok { key, .. } => key,
        other => panic!("{other:?}"),
    };
    t.trash.restore(&t.store, &key).unwrap();
    let out = t.sweep(&no_hold);
    assert_eq!(out.moved, 0);
    assert_eq!(t.server.library_audio_calls().len(), 1);
    assert!(t.store.load(&id).is_ok());
}

/// Library で確かめる部品つきの待ち行列で `id` を送り、一巡（と確認）が終わるまで待つ
async fn run_queue(t: &T, id: &DiscId) -> Arc<SendQueue> {
    let s = t.server.clone();
    let factory: ServerFactory = Box::new(move || Ok(Box::new(s.clone()) as Box<dyn Server>));
    let b = Arc::clone(&t.busy);
    let queue = SendQueue::new(SendConfig {
        store: Arc::clone(&t.store),
        server: Arc::new(factory),
        events: t.events.clone(),
        busy: Arc::new(move || b.lock().unwrap().clone()),
        retry_delays: vec![],
        cleanup: Some(Arc::clone(&t.cleanup)),
    });
    let shutdown = CancellationToken::new();
    queue.spawn(shutdown.clone());
    queue.enqueue(std::slice::from_ref(id), false).unwrap();
    tokio::time::timeout(Duration::from_secs(60), queue.wait_idle())
        .await
        .expect("待ち行列が止まらない");
    shutdown.cancel();
    queue
}

#[tokio::test]
async fn approved_refused_by_preflight_is_not_trashed() {
    let t = env();
    let id = done_disc(&t.store);
    let rip_id = t.store.load(&id).unwrap().rip_id;
    // ローカルでは未承認のまま。下見でサーバが承認済みと答える。Library には同じ音声がある
    t.server.set_rip_state(&rip_id, ServerRipState::Approved);
    t.server
        .set_library_audio(&t.md5s(&id), LibraryAudio::Verified);
    run_queue(&t, &id).await;
    let r = t.store.load(&id).expect("承認済みの盤が rips/ から消えた");
    let st = current_send(&r).unwrap();
    assert_eq!(
        st.failure.as_ref().unwrap().kind,
        FailureKind::AlreadyPlaced
    );
    assert_eq!(
        st.last_status.as_ref().unwrap().state,
        ServerRipState::Approved
    );
    assert!(t.trashed().is_empty());
    assert!(t.server.library_audio_calls().is_empty());
}

#[tokio::test]
async fn already_placed_after_begin_is_trashed_after_batch() {
    let t = env();
    let id = done_disc(&t.store);
    let rip_id = t.store.load(&id).unwrap().rip_id;
    t.server.set_library_has(&rip_id);
    t.server
        .set_library_audio(&t.md5s(&id), LibraryAudio::Verified);
    let queue = run_queue(&t, &id).await;
    assert!(t.store.load(&id).is_err(), "盤が rips/ に残っている");
    assert_eq!(t.trashed(), vec![(id, TrashReason::AlreadyPlaced)]);
    assert!(!queue.holds(&t.trashed()[0].0));
}
