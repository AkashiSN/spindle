//! ドライブの見張りと自動開始（RipManager）
#![cfg(feature = "fake")]

use std::path::{Path, PathBuf};
use std::sync::Arc;

use spindle_agent::rips::events::{EventBus, LocalEvent};
use spindle_agent::rips::manager::{
    FreeBytes, ManagerConfig, ManagerError, RipManager, MIN_FREE_BYTES,
};
use spindle_agent::rips::pipeline::PipelineParts;
use spindle_agent::rips::settings::RipSettingsStore;
use spindle_agent::rips::store::{DiscId, NewDisc, RipState, StagingStore};
use spindle_agent::tools::{Tool, ToolInfo, ToolReport};
use spindle_cd::device::{DiscIds, DriveState};
use spindle_cd::fake::{self, FakeLookup, FakeReader, MemStore, ScriptedDrive};
use spindle_cd::require_flac;
use spindle_cd::rip::{DiscReader, RipError};
use spindle_cd::riplog::TrackRead;
use spindle_cd::toc::Toc;
use spindle_cd::BoxFuture;
use tempfile::TempDir;
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

struct Rig {
    _dir: TempDir,
    m: Arc<RipManager>,
    drive: Arc<ScriptedDrive>,
    store: Arc<StagingStore>,
    events: EventBus,
}

struct Opts {
    tocs: Vec<Toc>,
    reader: Arc<dyn DiscReader>,
    free: u64,
    flac_tool: bool,
}

fn toc() -> Toc {
    fake::toc().unwrap()
}

fn other_toc() -> Toc {
    Toc::from_audio_sample_counts([750 * fake::SECTOR, 1500 * fake::SECTOR]).unwrap()
}

fn now() -> i64 {
    1_000
}

fn opts() -> Opts {
    Opts {
        tocs: vec![toc()],
        reader: Arc::new(FakeReader::new(vec![fake::bytes(&fake::truth())])),
        free: 100 << 30,
        flac_tool: true,
    }
}

fn info(tool: Tool, ok: bool) -> ToolInfo {
    ToolInfo {
        tool,
        path: ok.then(|| PathBuf::from("/x")),
        problem: None,
    }
}

fn rig(o: Opts) -> Rig {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(StagingStore::new(dir.path()));
    let events = EventBus::new();
    let drive = Arc::new(ScriptedDrive::new(DriveState::DiscOk, o.tocs));
    let reader = o.reader;
    let free = o.free;
    let free_bytes: FreeBytes = Arc::new(move |_p: &Path| Ok(free));
    let m = RipManager::new(ManagerConfig {
        drive: drive.clone(),
        device_path: Arc::new(|| Ok(PathBuf::from("/dev/fake"))),
        reader: Arc::new(move |_d: &Path| Arc::clone(&reader)),
        lookup: Arc::new(FakeLookup::verifying(&fake::truth()).unwrap()),
        table: None,
        offsets: Arc::new(MemStore::default()),
        pipeline: PipelineParts {
            store: Arc::clone(&store),
            flac: PathBuf::from("flac"),
            settings: Arc::new(RipSettingsStore::new(dir.path())),
            host: "test-mac".into(),
            events: events.clone(),
        },
        tools: ToolReport {
            cd_paranoia: info(Tool::CdParanoia, true),
            flac: info(Tool::Flac, o.flac_tool),
            cloudflared: info(Tool::Cloudflared, false),
        },
        free_bytes,
    });
    Rig {
        _dir: dir,
        m,
        drive,
        store,
        events,
    }
}

fn store_disc_count(r: &Rig) -> usize {
    r.store.list().unwrap().len()
}

/// ステージングに `toc` の盤を `state` で作る（吸わずに直に）
fn make_disc(store: &StagingStore, toc: &Toc, state: RipState) -> DiscId {
    let r = store
        .create(NewDisc {
            toc: toc.clone(),
            ids: DiscIds::default(),
            drive_model: Some(fake::DRIVE.into()),
            host: "test-mac".into(),
            now: 10,
        })
        .unwrap();
    store
        .update(&r.id, |r| {
            r.state = state;
            Ok(())
        })
        .unwrap();
    r.id
}

fn drain(rx: &mut broadcast::Receiver<LocalEvent>) -> Vec<LocalEvent> {
    let mut out = Vec::new();
    while let Ok(e) = rx.try_recv() {
        out.push(e);
    }
    out
}

fn disc_states(events: &[LocalEvent], id: &DiscId) -> Vec<RipState> {
    events
        .iter()
        .filter_map(|e| match e {
            LocalEvent::Disc(s) if s.id == *id => Some(s.state),
            _ => None,
        })
        .collect()
}

/// 呼ばれると `RipError` を返す（読み取りの途中で盤が抜かれた）
struct RemovedReader;

impl DiscReader for RemovedReader {
    fn read<'a>(
        &'a self,
        toc: &'a Toc,
        _out: &'a Path,
        progress: &'a (dyn Fn(u64, u64) + Send + Sync),
        _token: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<Vec<TrackRead>, RipError>> {
        Box::pin(async move {
            let total = toc.track_layout()?.total_samples() / fake::SECTOR;
            progress(total / 3, total);
            Err(RipError::Io(std::io::Error::other(
                "メディアが取り出された",
            )))
        })
    }
}

/// 取り消されるまで読み終えない
struct HangingReader;

impl DiscReader for HangingReader {
    fn read<'a>(
        &'a self,
        _toc: &'a Toc,
        _out: &'a Path,
        _progress: &'a (dyn Fn(u64, u64) + Send + Sync),
        token: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<Vec<TrackRead>, RipError>> {
        Box::pin(async move {
            token.cancelled().await;
            Err(RipError::Cancelled)
        })
    }
}

#[tokio::test]
async fn inserted_disc_starts_rip_automatically() {
    require_flac!();
    let r = rig(opts());
    let mut rx = r.events.subscribe();
    r.m.tick(now()).await;
    let v = r.m.drive_view();
    let id = v.ripping.clone().expect("取り込みが始まっていない");
    assert_eq!(r.m.busy_disc(), Some(id.clone()));
    assert_eq!(v.state, DriveState::DiscOk);
    assert_eq!(v.tracks.len(), 3);
    assert!(v.blocked.is_none());
    r.m.wait_idle().await;
    let rec = r.store.load(&id).unwrap();
    assert_eq!(rec.state, RipState::Done);
    assert_eq!(rec.host, "test-mac");
    assert_eq!(rec.drive_model.as_deref(), Some(fake::DRIVE));
    assert_eq!(r.drive.eject_calls(), 1);
    assert_eq!(r.m.busy_disc(), None);
    let v = r.m.drive_view();
    assert!(v.ripping.is_none());
    // ScriptedDrive は排出しても盤が残るので、その盤は取り込み済みとして出る
    assert_eq!(v.known_disc, Some(id.clone()));
    let evs = drain(&mut rx);
    assert_eq!(disc_states(&evs, &id), [RipState::Reading, RipState::Done]);
    assert!(matches!(evs.last(), Some(LocalEvent::Drive(d)) if d.ripping.is_none()));
    // 同じ盤のまま回しても吸い直さない
    r.m.tick(now()).await;
    assert!(r.m.drive_view().ripping.is_none());
    assert_eq!(store_disc_count(&r), 1);
}

#[tokio::test]
async fn reinserted_disc_does_not_start_new_rip() {
    let r = rig(opts());
    let done = make_disc(&r.store, &toc(), RipState::Done);
    r.m.tick(now()).await;
    let v = r.m.drive_view();
    assert!(v.ripping.is_none());
    assert_eq!(v.known_disc, Some(done));
    assert!(v.blocked.is_none());
    assert_eq!(store_disc_count(&r), 1);
    assert_eq!(r.drive.eject_calls(), 0);
}

#[tokio::test]
async fn missing_tools_disable_auto_rip() {
    let r = rig(Opts {
        flac_tool: false,
        ..opts()
    });
    r.m.tick(now()).await;
    let v = r.m.drive_view();
    let b = v.blocked.unwrap();
    assert!(b.contains("brew install flac"), "{b}");
    assert!(v.ripping.is_none());
    assert_eq!(store_disc_count(&r), 0);
}

#[tokio::test]
async fn insufficient_space_refuses_rip() {
    let r = rig(Opts {
        free: 1 << 30,
        ..opts()
    });
    r.m.tick(now()).await;
    let b = r.m.drive_view().blocked.unwrap();
    assert!(b.contains("空き容量"), "{b}");
    assert!(b.contains("いま 1.0 GB"), "{b}");
    assert_eq!(store_disc_count(&r), 0);
    // ちょうど 4 GiB なら始める
    let r = rig(Opts {
        free: MIN_FREE_BYTES,
        ..opts()
    });
    r.m.tick(now()).await;
    assert!(r.m.drive_view().ripping.is_some());
    r.m.wait_idle().await;
}

#[tokio::test]
async fn disc_swapped_mid_rip_marks_failed() {
    // 検出（1 回目の read_toc）の後、rip_core の開始時（2 回目）に別の盤
    let r = rig(Opts {
        tocs: vec![toc(), other_toc()],
        ..opts()
    });
    let mut rx = r.events.subscribe();
    r.m.tick(now()).await;
    let id = r.m.busy_disc().expect("取り込みが始まっていない");
    r.m.wait_idle().await;
    let rec = r.store.load(&id).unwrap();
    assert_eq!(rec.state, RipState::Failed);
    assert!(rec.verdict.is_none());
    assert_eq!(rec.artifacts, 0);
    assert_eq!(r.drive.eject_calls(), 0);
    assert_eq!(
        disc_states(&drain(&mut rx), &id),
        [RipState::Reading, RipState::Failed]
    );
    let v = r.m.drive_view();
    assert!(v.ripping.is_none());
    assert!(v.known_disc.is_none(), "失敗した盤は取り込み済みとしない");
    // 失敗した盤が入ったままでも、毎秒やり直さない
    r.m.tick(now()).await;
    assert!(r.m.busy_disc().is_none());
    assert_eq!(store_disc_count(&r), 1);
}

#[tokio::test]
async fn disc_removed_during_read_marks_failed() {
    let r = rig(Opts {
        reader: Arc::new(RemovedReader),
        ..opts()
    });
    let mut rx = r.events.subscribe();
    r.m.tick(now()).await;
    let id = r.m.busy_disc().expect("取り込みが始まっていない");
    r.m.wait_idle().await;
    let rec = r.store.load(&id).unwrap();
    assert_eq!(rec.state, RipState::Failed);
    assert!(rec.error.unwrap().contains("吸い出しに失敗しました"));
    assert!(rec.verdict.is_none());
    assert_eq!(rec.artifacts, 0);
    assert_eq!(r.drive.eject_calls(), 0);
    assert_eq!(
        disc_states(&drain(&mut rx), &id),
        [RipState::Reading, RipState::Failed]
    );
}

#[tokio::test]
async fn reinserted_failed_disc_starts_new_rip() {
    let r = rig(opts());
    let failed = make_disc(&r.store, &toc(), RipState::Failed);
    let cancelled = make_disc(&r.store, &toc(), RipState::Cancelled);
    r.m.tick(now()).await;
    let v = r.m.drive_view();
    assert!(v.known_disc.is_none());
    let id = v.ripping.expect("取り込みが始まっていない");
    assert_ne!(id, failed);
    assert_ne!(id, cancelled);
    assert_eq!(store_disc_count(&r), 3);
    r.m.wait_idle().await;
    // 前の盤には触れない
    assert_eq!(r.store.load(&failed).unwrap().state, RipState::Failed);
    assert_eq!(r.store.load(&cancelled).unwrap().state, RipState::Cancelled);
}

#[tokio::test]
async fn busy_disc_reports_ripping_disc() {
    let r = rig(Opts {
        reader: Arc::new(HangingReader),
        ..opts()
    });
    assert_eq!(r.m.busy_disc(), None);
    r.m.tick(now()).await;
    let id = r.m.busy_disc().expect("取り込みが始まっていない");
    assert_eq!(r.m.drive_view().ripping, Some(id.clone()));
    // 吸い出し中は rerip・eject を断る
    assert!(matches!(r.m.rerip(&id).await, Err(ManagerError::Busy)));
    assert!(matches!(r.m.eject().await, Err(ManagerError::Busy)));
    r.m.cancel(&id).unwrap();
    r.m.wait_idle().await;
    assert_eq!(r.m.busy_disc(), None);
    assert_eq!(r.store.load(&id).unwrap().state, RipState::Cancelled);
    assert_eq!(r.drive.eject_calls(), 0, "取り消しでは排出しない");
}

#[tokio::test]
async fn same_toc_is_judged_once() {
    let r = rig(Opts {
        free: 1 << 30,
        ..opts()
    });
    let mut rx = r.events.subscribe();
    for _ in 0..3 {
        r.m.tick(now()).await;
    }
    assert_eq!(store_disc_count(&r), 0);
    let drives = drain(&mut rx)
        .into_iter()
        .filter(|e| matches!(e, LocalEvent::Drive(_)))
        .count();
    assert_eq!(drives, 1, "状態が変わったときだけ流す");
    // 抜くと忘れ、入れ直すとまた判断する
    r.drive.set_state(DriveState::NoDisc);
    r.m.tick(now()).await;
    let v = r.m.drive_view();
    assert_eq!(v.state, DriveState::NoDisc);
    assert!(v.blocked.is_none() && v.tracks.is_empty());
    r.drive.set_state(DriveState::DiscOk);
    r.m.tick(now()).await;
    assert!(r.m.drive_view().blocked.unwrap().contains("空き容量"));
    assert_eq!(
        drain(&mut rx)
            .into_iter()
            .filter(|e| matches!(e, LocalEvent::Drive(_)))
            .count(),
        2
    );
}

#[tokio::test]
async fn not_audio_disc_is_blocked() {
    let r = rig(Opts {
        tocs: Vec::new(),
        ..opts()
    });
    r.m.tick(now()).await;
    let v = r.m.drive_view();
    assert_eq!(v.state, DriveState::DiscOk);
    assert_eq!(v.blocked.as_deref(), Some("音楽 CD ではありません"));
    assert_eq!(store_disc_count(&r), 0);
}

#[tokio::test]
async fn rerip_creates_new_disc_and_keeps_old() {
    require_flac!();
    let r = rig(opts());
    r.m.tick(now()).await;
    let first = r.m.busy_disc().unwrap();
    r.m.wait_idle().await;
    let before = r.store.load(&first).unwrap();
    assert_eq!(before.state, RipState::Done);
    let second = r.m.rerip(&first).await.unwrap();
    assert_ne!(second, first);
    assert_eq!(r.m.busy_disc(), Some(second.clone()));
    r.m.wait_idle().await;
    assert_eq!(r.store.load(&second).unwrap().state, RipState::Done);
    assert_eq!(r.store.load(&first).unwrap(), before, "前の取り込みは残す");
    assert_eq!(store_disc_count(&r), 2);
    assert_eq!(r.drive.eject_calls(), 2);
    assert_eq!(r.m.drive_view().known_disc, Some(second));
}

#[tokio::test]
async fn rerip_with_different_disc_is_refused() {
    let r = rig(Opts {
        flac_tool: false,
        ..opts()
    });
    let other = make_disc(&r.store, &other_toc(), RipState::Done);
    r.m.tick(now()).await;
    assert!(matches!(
        r.m.rerip(&other).await,
        Err(ManagerError::DifferentDisc)
    ));
    let missing = DiscId::parse("0123456789abcdef").unwrap();
    assert!(matches!(
        r.m.rerip(&missing).await,
        Err(ManagerError::NotFound)
    ));
    // 同じ盤でも道具が無ければ理由つきで断る
    let same = make_disc(&r.store, &toc(), RipState::Failed);
    match r.m.rerip(&same).await {
        Err(ManagerError::Blocked(m)) => assert!(m.contains("brew install flac"), "{m}"),
        other => panic!("{other:?}"),
    }
    r.drive.set_state(DriveState::NoDisc);
    r.m.tick(now()).await;
    assert!(matches!(r.m.rerip(&other).await, Err(ManagerError::NoDisc)));
    assert_eq!(store_disc_count(&r), 2);
}

#[tokio::test]
async fn cancel_without_rip_is_not_ripping() {
    let r = rig(opts());
    let id = DiscId::parse("0123456789abcdef").unwrap();
    assert!(matches!(r.m.cancel(&id), Err(ManagerError::NotRipping)));
}

#[tokio::test]
async fn offset_shown_like_server() {
    let r = rig(Opts {
        flac_tool: false,
        ..opts()
    });
    r.m.tick(now()).await;
    let v = r.m.drive_view();
    assert_eq!(v.model.as_deref(), Some(fake::DRIVE));
    // 学習も表も無ければ 0（不明）
    assert_eq!(v.offset, Some(0));
    assert_eq!(
        v.offset_source,
        Some(spindle_cd::riplog::OffsetSource::Unknown)
    );
}

/// 実機のドライブを読むだけ（排出しない: 道具を無いことにして取り込みを始めない）
#[cfg(target_os = "macos")]
#[tokio::test]
#[ignore]
async fn real_drive_view_read_only() {
    use spindle_cd::device::Drive;
    use spindle_cd::macdrive::MacDrive;

    /// 排出を必ず断るドライブ
    struct NoEject(MacDrive);
    impl Drive for NoEject {
        fn status(&self) -> Result<DriveState, spindle_cd::device::DriveError> {
            self.0.status()
        }
        fn read_toc(&self) -> Result<Toc, spindle_cd::device::DriveError> {
            self.0.read_toc()
        }
        fn read_ids(&self, toc: &Toc) -> Result<DiscIds, spindle_cd::device::DriveError> {
            self.0.read_ids(toc)
        }
        fn eject(&self) -> Result<(), spindle_cd::device::DriveError> {
            panic!("試験で排出しない")
        }
        fn model(&self) -> Result<Option<String>, spindle_cd::device::DriveError> {
            self.0.model()
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(StagingStore::new(dir.path()));
    let m = RipManager::new(ManagerConfig {
        drive: Arc::new(NoEject(MacDrive::new())),
        device_path: Arc::new(|| MacDrive::new().device_path()),
        reader: Arc::new(|_d: &Path| -> Arc<dyn DiscReader> { Arc::new(HangingReader) }),
        lookup: Arc::new(FakeLookup::failing()),
        table: None,
        offsets: Arc::new(MemStore::default()),
        pipeline: PipelineParts {
            store: Arc::clone(&store),
            flac: PathBuf::from("flac"),
            settings: Arc::new(RipSettingsStore::new(dir.path())),
            host: spindle_agent::rips::manager::host_name(),
            events: EventBus::new(),
        },
        tools: ToolReport {
            cd_paranoia: info(Tool::CdParanoia, false),
            flac: info(Tool::Flac, false),
            cloudflared: info(Tool::Cloudflared, false),
        },
        free_bytes: Arc::new(spindle_agent::rips::manager::statvfs_free_bytes),
    });
    m.tick(now()).await;
    let v = m.drive_view();
    eprintln!("{v:#?}");
    assert!(m.busy_disc().is_none());
    assert_eq!(store.list().unwrap().len(), 0);
}
