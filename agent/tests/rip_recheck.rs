//! ディスクなしの再照合（保存した FLAC をデコードして rip_core に流し直す）
#![cfg(feature = "fake")]

use std::path::{Path, PathBuf};
use std::sync::Arc;

use agent_proto::RipSettings;
use spindle_agent::rips::events::EventBus;
use spindle_agent::rips::manager::{FreeBytes, ManagerConfig, ManagerError, RipManager};
use spindle_agent::rips::pipeline::{rip_disc, PipelineEnv, PipelineError, PipelineParts};
use spindle_agent::rips::recheck::{
    merge_recheck, recheck, recheck_with, RecheckOutcome, RecheckStep,
};
use spindle_agent::rips::settings::RipSettingsStore;
use spindle_agent::rips::store::{CommitStep, DiscId, DiscRecord, NewDisc, RipState, StagingStore};
use spindle_agent::tools::{Tool, ToolInfo, ToolReport};
use spindle_cd::accuraterip::ArDiscEntry;
use spindle_cd::ctdb::CtdbEntry;
use spindle_cd::device::{DiscIds, DriveState};
use spindle_cd::driveoffsets::DriveEntry;
use spindle_cd::fake::{self, FakeDrive, FakeLookup, FakeReader, MemStore, ScriptedDrive};
use spindle_cd::flacinfo::flac_streaminfo_md5;
use spindle_cd::repair::DbSyndromes;
use spindle_cd::require_flac;
use spindle_cd::rip::{DiscReader, RipError, RipLookup};
use spindle_cd::riplog::{
    LookupFailure, LookupKind, OffsetSource, RipOrigin, RipReport, TrackCrcs, TrackRead,
};
use spindle_cd::sidecar::RipSidecar;
use spindle_cd::toc::Toc;
use spindle_cd::verdict::DiscVerdict;
use spindle_cd::BoxFuture;
use spindle_cd::LookupError;
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;

struct Done {
    dir: TempDir,
    env: PipelineEnv,
    id: DiscId,
}

fn truth() -> Vec<i16> {
    fake::truth()
}

fn new_env(dir: &Path) -> PipelineEnv {
    PipelineEnv {
        store: Arc::new(StagingStore::new(dir)),
        flac: PathBuf::from("flac"),
        settings: RipSettings::default(),
        host: "test-mac".into(),
        events: EventBus::new(),
    }
}

/// `pcm` を吸って `lookup` で照合した取り込み済みの盤
async fn done_disc(pcm: &[i16], lookup: FakeLookup) -> Done {
    let dir = tempfile::tempdir().unwrap();
    let env = new_env(dir.path());
    let r = env
        .store
        .create(NewDisc {
            toc: fake::toc().unwrap(),
            ids: DiscIds::default(),
            drive_model: Some(fake::DRIVE.into()),
            host: "test-mac".into(),
            now: 100,
        })
        .unwrap();
    let core = env.core_env(
        &r.id,
        Arc::new(FakeReader::new(vec![fake::bytes(pcm)])),
        Arc::new(FakeDrive {
            toc: fake::toc().unwrap(),
        }),
        Arc::new(lookup),
        Arc::new(MemStore::default()),
        PathBuf::from("/dev/fake"),
    );
    let done = rip_disc(&env, &core, &r.id, CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(done.state, RipState::Done);
    assert_eq!(done.artifacts, 1);
    Done { dir, env, id: r.id }
}

async fn done_disc_with(lookup: FakeLookup) -> Done {
    done_disc(&truth(), lookup).await
}

/// 1 か所を壊した PCM（CTDB のパリティで直せる）
fn scratched(pcm: &[i16], at: usize) -> Vec<i16> {
    let mut v = pcm.to_vec();
    v[at] = v[at].wrapping_add(1234);
    v
}

fn repairing() -> FakeLookup {
    FakeLookup {
        syndromes: Some(fake::db_syndromes(&truth()).unwrap()),
        ..FakeLookup::verifying(&truth()).unwrap()
    }
}

fn verifying() -> Arc<FakeLookup> {
    Arc::new(FakeLookup::verifying(&truth()).unwrap())
}

fn sidecar(store: &StagingStore, id: &DiscId, g: u32) -> RipSidecar {
    let p = store.artifact_dir(id, g).join("spindle-inbox.json");
    serde_json::from_slice(&std::fs::read(p).unwrap()).unwrap()
}

fn hex(b: &[u8; 16]) -> String {
    b.iter().map(|v| format!("{v:02x}")).collect()
}

/// disc.json が指す世代が一式そろっていて、FLAC の中身が tracks の MD5 と合う
fn assert_complete(store: &StagingStore, r: &DiscRecord) {
    let dir = store.artifact_dir(&r.id, r.artifacts);
    assert_eq!(r.tracks.len(), 3);
    for t in &r.tracks {
        let f = std::fs::File::open(dir.join(&t.name)).unwrap();
        let md5 = flac_streaminfo_md5(f).unwrap().unwrap();
        assert_eq!(hex(&md5), t.pcm_md5, "{}", t.name);
    }
    for name in ["rip.log", "disc.cue", "disc.toc", "spindle-inbox.json"] {
        assert!(dir.join(name).is_file(), "{name}");
    }
}

#[tokio::test]
async fn recheck_after_lookup_failure_becomes_ok() {
    require_flac!();
    // 吸い出し時は CTDB・AR とも 503 → Unverified
    let d = done_disc_with(FakeLookup::failing()).await;
    let (env, id) = (&d.env, &d.id);
    let before = env.store.load(id).unwrap();
    assert_eq!(
        before.verdict.as_ref().unwrap().verdict,
        DiscVerdict::Unverified
    );
    let out = recheck(env, verifying(), id, CancellationToken::new())
        .await
        .unwrap();
    assert!(matches!(out, RecheckOutcome::Updated(ref v) if v.verdict == DiscVerdict::Ok));
    let after = env.store.load(id).unwrap();
    // 中身は同じ
    assert_eq!(after.rip_id, before.rip_id);
    assert_eq!(after.tracks, before.tracks);
    assert_eq!(after.state, RipState::Done);
    assert_eq!(after.artifacts, 2);
    assert_eq!(after.verdict.as_ref().unwrap().verdict, DiscVerdict::Ok);
    assert_complete(&env.store, &after);
    // FLAC は hard link（同じ inode）。前の世代も残る
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let a = std::fs::metadata(env.store.artifact_dir(id, 1).join("01.flac")).unwrap();
        let b = std::fs::metadata(env.store.artifact_dir(id, 2).join("01.flac")).unwrap();
        assert_eq!(a.ino(), b.ino());
    }
    // 記録: 照会の失敗は消え、読み取りの事実は元のまま
    let old = sidecar(&env.store, id, 1).rip.report;
    let new = sidecar(&env.store, id, 2).rip.report;
    assert!(new.lookup_failures.is_empty());
    assert!(!old.lookup_failures.is_empty());
    assert_eq!(new.started_at, old.started_at);
    assert_eq!(new.device, "/dev/fake");
    assert_eq!(new.drive.as_deref(), Some(fake::DRIVE));
    assert_eq!(
        (new.read_offset, new.offset_source),
        (old.read_offset, old.offset_source)
    );
    assert!(matches!(new.origin, Some(RipOrigin::Mac { .. })));
    // hard link のときは元の encoder
    assert_eq!(new.encoder, old.encoder);
    let tmp = env.store.tmp_dir(id);
    assert!(!tmp.exists() || std::fs::read_dir(tmp).unwrap().next().is_none());

    // もう一度照合し直しても結論は同じ → Unchanged（世代は進む）
    let out = recheck(env, verifying(), id, CancellationToken::new())
        .await
        .unwrap();
    assert!(matches!(out, RecheckOutcome::Unchanged(ref v) if v.verdict == DiscVerdict::Ok));
    let again = env.store.load(id).unwrap();
    assert_eq!(again.artifacts, 3);
    assert_eq!(again.rip_id, before.rip_id);
}

#[tokio::test]
async fn recheck_detected_offset_reencodes() {
    require_flac!();
    let d = done_disc(&fake::delayed(&truth(), 6), FakeLookup::failing()).await;
    let (env, id) = (&d.env, &d.id);
    let before = env.store.load(id).unwrap();
    let old = sidecar(&env.store, id, 1).rip.report;
    let out = recheck(env, verifying(), id, CancellationToken::new())
        .await
        .unwrap();
    let RecheckOutcome::Repaired { verdict, rip_id } = out else {
        panic!("Repaired でない: {out:?}");
    };
    assert_eq!(verdict.verdict, DiscVerdict::Ok);
    let after = env.store.load(id).unwrap();
    assert_eq!(after.artifacts, 2);
    assert_ne!(after.rip_id, before.rip_id);
    assert_eq!(after.rip_id, rip_id);
    assert_ne!(after.tracks, before.tracks);
    assert_complete(&env.store, &after);
    let report = sidecar(&env.store, id, 2).rip.report;
    assert_eq!(report.read_offset, old.read_offset + 6);
    assert_eq!(report.offset_source, OffsetSource::Detected);
    // 前の世代は残る
    assert!(env.store.artifact_dir(id, 1).join("01.flac").is_file());
}

#[tokio::test]
async fn recheck_repair_switches_generation() {
    require_flac!();
    let at = (750 * fake::SECTOR as usize + 1000) * 2;
    let d = done_disc(&scratched(&truth(), at), FakeLookup::failing()).await;
    let (env, id) = (&d.env, &d.id);
    let before = env.store.load(id).unwrap();
    let a1 = env.store.artifact_dir(id, 1);
    let old_bytes: Vec<Vec<u8>> = before
        .tracks
        .iter()
        .map(|t| std::fs::read(a1.join(&t.name)).unwrap())
        .collect();
    let out = recheck(env, Arc::new(repairing()), id, CancellationToken::new())
        .await
        .unwrap();
    assert!(
        matches!(out, RecheckOutcome::Repaired { ref verdict, .. } if verdict.verdict == DiscVerdict::Ok),
        "{out:?}"
    );
    let after = env.store.load(id).unwrap();
    assert_eq!(after.artifacts, 2);
    assert_ne!(after.rip_id, before.rip_id);
    assert_complete(&env.store, &after);
    // 壊れていた 2 曲目だけ中身が変わる
    assert_eq!(after.tracks[0].pcm_md5, before.tracks[0].pcm_md5);
    assert_ne!(after.tracks[1].pcm_md5, before.tracks[1].pcm_md5);
    // a1 は元のまま残る
    for (t, bytes) in before.tracks.iter().zip(&old_bytes) {
        assert_eq!(&std::fs::read(a1.join(&t.name)).unwrap(), bytes);
    }
    let report = sidecar(&env.store, id, 2).rip.report;
    assert!(report.repaired_words.is_some());
}

#[tokio::test]
async fn recheck_crash_at_each_step_recovers() {
    require_flac!();
    let commits = [
        CommitStep::AfterAssemble,
        CommitStep::BeforeCommit,
        CommitStep::AfterCommit,
    ];
    // 作り直す経路（ずれを検出）: 全部の点。hard link の経路: 確定の点
    let mut cases: Vec<(bool, RecheckStep)> = vec![(true, RecheckStep::AfterFirstFlac)];
    for c in commits {
        cases.push((true, RecheckStep::Commit(c)));
        cases.push((false, RecheckStep::Commit(c)));
    }
    for (reencode, step) in cases {
        let pcm = if reencode {
            fake::delayed(&truth(), 6)
        } else {
            truth()
        };
        let d = done_disc(&pcm, FakeLookup::failing()).await;
        let (env, id) = (&d.env, &d.id);
        let before = env.store.load(id).unwrap();
        let res = recheck_with(env, verifying(), id, CancellationToken::new(), &|s| {
            s == step
        })
        .await;
        assert!(res.is_err(), "{step:?} で止まらない");
        // 次の起動
        let store = StagingStore::new(d.dir.path());
        store.recover().unwrap();
        let now = store.load(id).unwrap();
        assert_eq!(now.state, RipState::Done, "{step:?}");
        let committed = step == RecheckStep::Commit(CommitStep::AfterCommit);
        if committed {
            assert_eq!(now.artifacts, 2, "{step:?}");
            assert_eq!(now.verdict.as_ref().unwrap().verdict, DiscVerdict::Ok);
            if reencode {
                assert_ne!(now.rip_id, before.rip_id);
            } else {
                assert_eq!(now.rip_id, before.rip_id);
            }
        } else {
            assert_eq!(now.artifacts, 1, "{step:?}");
            assert_eq!(now.rip_id, before.rip_id, "{step:?}");
            assert_eq!(now.tracks, before.tracks, "{step:?}");
            assert_eq!(now.verdict, before.verdict, "{step:?}");
            // 確定しなかった a2 は外れている（消さない）
            assert!(!store.artifact_dir(id, 2).exists(), "{step:?}");
        }
        assert_complete(&store, &now);
    }
}

fn report(read_offset: i32, source: OffsetSource) -> RipReport {
    RipReport {
        drive: Some("DRIVE A".into()),
        device: "/dev/disk9".into(),
        read_offset,
        offset_source: source,
        started_at: 10,
        finished_at: 20,
        attempts: 3,
        attempt_slips: vec![1, 0, 2],
        encoder: "flac -8 --verify".into(),
        reads: vec![
            TrackRead {
                rereads: 4,
                c2_errors: 1,
                slips: 2,
            };
            3
        ],
        crcs: vec![TrackCrcs::default(); 3],
        ctdb: None,
        accuraterip: None,
        repaired_words: Some(5),
        origin: Some(RipOrigin::Mac {
            host: "mac".into(),
            drive: Some("DRIVE A".into()),
        }),
        lookup_failures: vec![LookupFailure {
            kind: LookupKind::Ctdb,
            error: "503".into(),
        }],
    }
}

#[test]
fn merge_recheck_keeps_read_facts() {
    let original = report(667, OffsetSource::Table);
    let fresh = RipReport {
        drive: Some("OTHER".into()),
        device: "/dev/other".into(),
        read_offset: 0,
        offset_source: OffsetSource::Manual,
        started_at: 100,
        finished_at: 200,
        attempts: 1,
        attempt_slips: vec![0],
        encoder: "flac -5 --verify".into(),
        reads: vec![TrackRead::default(); 3],
        crcs: vec![
            TrackCrcs {
                ar_v1: 1,
                ar_v2: 2,
                ctdb: 3
            };
            3
        ],
        ctdb: None,
        accuraterip: None,
        repaired_words: None,
        origin: None,
        lookup_failures: Vec::new(),
    };
    let m = merge_recheck(&original, fresh.clone());
    // 読み取りの事実は元のまま
    assert_eq!(m.drive, original.drive);
    assert_eq!(m.device, original.device);
    assert_eq!((m.read_offset, m.offset_source), (667, OffsetSource::Table));
    assert_eq!(m.started_at, 10);
    assert_eq!(m.attempts, 3);
    assert_eq!(m.attempt_slips, original.attempt_slips);
    assert_eq!(m.reads, original.reads);
    assert_eq!(m.encoder, original.encoder);
    assert_eq!(m.origin, original.origin);
    // 照合の結果は新しい方
    assert_eq!(m.crcs, fresh.crcs);
    assert_eq!(m.finished_at, 200);
    assert!(m.lookup_failures.is_empty());
    // 修復: 新しい方が無ければ元のもの、あれば新しい方
    assert_eq!(m.repaired_words, Some(5));
    let m = merge_recheck(
        &original,
        RipReport {
            repaired_words: Some(9),
            ..fresh.clone()
        },
    );
    assert_eq!(m.repaired_words, Some(9));
    // 検出したずれは適用済みのオフセットに足す
    let m = merge_recheck(
        &original,
        RipReport {
            read_offset: -6,
            offset_source: OffsetSource::Detected,
            ..fresh
        },
    );
    assert_eq!(
        (m.read_offset, m.offset_source),
        (661, OffsetSource::Detected)
    );
}

// ------------------------------------------------------------ マネージャ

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

fn info(tool: Tool, ok: bool) -> ToolInfo {
    ToolInfo {
        tool,
        path: ok.then(|| PathBuf::from("/x")),
        problem: None,
    }
}

fn manager(
    dir: &Path,
    store: Arc<StagingStore>,
    drive: Arc<ScriptedDrive>,
    reader: Arc<dyn DiscReader>,
) -> Arc<RipManager> {
    manager_with(dir, store, drive, reader, verifying(), 100 << 30)
}

fn manager_with(
    dir: &Path,
    store: Arc<StagingStore>,
    drive: Arc<ScriptedDrive>,
    reader: Arc<dyn DiscReader>,
    lookup: Arc<dyn RipLookup>,
    free: u64,
) -> Arc<RipManager> {
    let free: FreeBytes = Arc::new(move |_p: &Path| Ok(free));
    RipManager::new(ManagerConfig {
        drive,
        device_path: Arc::new(|| Ok(PathBuf::from("/dev/fake"))),
        reader: Arc::new(move |_d: &Path| Arc::clone(&reader)),
        lookup,
        table: None,
        offsets: Arc::new(MemStore::default()),
        pipeline: PipelineParts {
            store,
            flac: PathBuf::from("flac"),
            settings: Arc::new(RipSettingsStore::new(dir)),
            host: "test-mac".into(),
            events: EventBus::new(),
        },
        tools: ToolReport {
            cd_paranoia: info(Tool::CdParanoia, true),
            flac: info(Tool::Flac, true),
            cloudflared: info(Tool::Cloudflared, false),
        },
        free_bytes: free,
    })
}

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

#[tokio::test]
async fn recheck_needs_no_drive() {
    require_flac!();
    let d = done_disc_with(FakeLookup::failing()).await;
    let drive = Arc::new(ScriptedDrive::new(DriveState::NoDisc, Vec::new()));
    let m = manager(
        d.dir.path(),
        Arc::clone(&d.env.store),
        Arc::clone(&drive),
        Arc::new(FakeReader::new(vec![fake::bytes(&truth())])),
    );
    m.tick(1_000).await;
    let out = m.recheck(&d.id).await.unwrap();
    assert!(matches!(out, RecheckOutcome::Updated(ref v) if v.verdict == DiscVerdict::Ok));
    assert_eq!(m.busy_disc(), None);
    assert_eq!(drive.eject_calls(), 0);
    m.wait_idle().await;
    assert_eq!(d.env.store.load(&d.id).unwrap().artifacts, 2);
}

#[tokio::test]
async fn recheck_refused_while_ripping() {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(StagingStore::new(dir.path()));
    // 吸っている盤とは別の、取り込み済みの盤
    let other = Toc::from_audio_sample_counts([750 * fake::SECTOR, 1500 * fake::SECTOR]).unwrap();
    let done = make_disc(&store, &other, RipState::Done);
    let drive = Arc::new(ScriptedDrive::new(
        DriveState::DiscOk,
        vec![fake::toc().unwrap()],
    ));
    let m = manager(
        dir.path(),
        Arc::clone(&store),
        drive,
        Arc::new(HangingReader),
    );
    m.tick(1_000).await;
    let ripping = m.busy_disc().expect("取り込みが始まっていない");
    assert!(matches!(m.recheck(&done).await, Err(ManagerError::Busy)));
    // 枠は吸い出しのまま
    assert_eq!(m.busy_disc(), Some(ripping.clone()));
    m.cancel(&ripping).unwrap();
    m.wait_idle().await;
    assert_eq!(m.busy_disc(), None);
}

#[tokio::test]
async fn recheck_of_not_done_disc_is_not_done() {
    let dir = tempfile::tempdir().unwrap();
    let env = new_env(dir.path());
    for state in [RipState::Failed, RipState::Interrupted, RipState::Reading] {
        let id = make_disc(&env.store, &fake::toc().unwrap(), state);
        let res = recheck(&env, verifying(), &id, CancellationToken::new()).await;
        assert!(matches!(res, Err(PipelineError::NotDone)), "{state:?}");
        // 状態には触れない
        assert_eq!(env.store.load(&id).unwrap().state, state);
    }
    let drive = Arc::new(ScriptedDrive::new(DriveState::NoDisc, Vec::new()));
    let m = manager(
        dir.path(),
        Arc::clone(&env.store),
        drive,
        Arc::new(HangingReader),
    );
    let id = make_disc(&env.store, &fake::toc().unwrap(), RipState::Failed);
    assert!(matches!(m.recheck(&id).await, Err(ManagerError::NotDone)));
    assert_eq!(m.busy_disc(), None);
    // 無い盤は NotFound
    let missing = DiscId::parse("0123456789abcdef").unwrap();
    assert!(matches!(
        m.recheck(&missing).await,
        Err(ManagerError::NotFound)
    ));
}

#[tokio::test]
async fn recheck_reencode_records_actual_encoder() {
    require_flac!();
    // -8（既定）で吸った盤を、-5 に変えてから修復つきで照合し直す
    let at = (750 * fake::SECTOR as usize + 1000) * 2;
    let d = done_disc(&scratched(&truth(), at), FakeLookup::failing()).await;
    assert_eq!(
        sidecar(&d.env.store, &d.id, 1).rip.report.encoder,
        "flac -8 --verify"
    );
    let env = PipelineEnv {
        settings: RipSettings {
            flac_compression: 5,
            ..RipSettings::default()
        },
        ..new_env(d.dir.path())
    };
    let out = recheck(&env, Arc::new(repairing()), &d.id, CancellationToken::new())
        .await
        .unwrap();
    assert!(matches!(out, RecheckOutcome::Repaired { .. }), "{out:?}");
    let report = sidecar(&env.store, &d.id, 2).rip.report;
    assert_eq!(report.encoder, "flac -5 --verify");
    let log = std::fs::read_to_string(env.store.artifact_dir(&d.id, 2).join("rip.log")).unwrap();
    assert!(log.contains("エンコーダ: flac -5 --verify"), "{log}");
}

#[tokio::test]
async fn recheck_lookup_outage_keeps_verified() {
    require_flac!();
    let d = done_disc_with(FakeLookup::verifying(&truth()).unwrap()).await;
    let (env, id) = (&d.env, &d.id);
    let before = env.store.load(id).unwrap();
    assert_eq!(before.verdict.as_ref().unwrap().verdict, DiscVerdict::Ok);
    let res = recheck(
        env,
        Arc::new(FakeLookup::failing()),
        id,
        CancellationToken::new(),
    )
    .await;
    assert!(matches!(res, Err(PipelineError::LookupFailed)), "{res:?}");
    let after = env.store.load(id).unwrap();
    assert_eq!(after, before);
    assert_eq!(after.verdict.as_ref().unwrap().verdict, DiscVerdict::Ok);
    assert!(!env.store.artifact_dir(id, 2).exists());
    let tmp = env.store.tmp_dir(id);
    assert!(!tmp.exists() || std::fs::read_dir(tmp).unwrap().next().is_none());
    // 片方だけ落ちても確定しない（今の記録には AccurateRip の結果がある）
    let half = FakeLookup {
        ar: None,
        ..FakeLookup::verifying(&truth()).unwrap()
    };
    let res = recheck(env, Arc::new(half), id, CancellationToken::new()).await;
    assert!(matches!(res, Err(PipelineError::LookupFailed)), "{res:?}");
    assert_eq!(env.store.load(id).unwrap(), before);
}

/// `release` が取り消されるまで照会を返さない（再照合が枠を持ったままになる）
struct GatedLookup {
    release: CancellationToken,
    inner: FakeLookup,
}

impl RipLookup for GatedLookup {
    fn ctdb<'a>(&'a self, toc: &'a Toc) -> BoxFuture<'a, Result<Vec<CtdbEntry>, LookupError>> {
        Box::pin(async move {
            self.release.cancelled().await;
            self.inner.ctdb(toc).await
        })
    }
    fn accuraterip<'a>(
        &'a self,
        toc: &'a Toc,
    ) -> BoxFuture<'a, Result<Vec<ArDiscEntry>, LookupError>> {
        self.inner.accuraterip(toc)
    }
    fn syndromes<'a>(
        &'a self,
        entry: &'a CtdbEntry,
        npar: usize,
    ) -> BoxFuture<'a, Result<DbSyndromes, LookupError>> {
        self.inner.syndromes(entry, npar)
    }
    fn table_offset<'a>(&'a self, model: &'a str) -> BoxFuture<'a, Option<DriveEntry>> {
        self.inner.table_offset(model)
    }
}

#[tokio::test]
async fn recheck_holds_slot_against_second_recheck_and_auto_rip() {
    require_flac!();
    let d = done_disc_with(FakeLookup::failing()).await;
    let release = CancellationToken::new();
    // ドライブには取り込んでいない別の盤（枠が空いていれば自動で吸い始める）
    let other = Toc::from_audio_sample_counts([750 * fake::SECTOR, 1500 * fake::SECTOR]).unwrap();
    let drive = Arc::new(ScriptedDrive::new(DriveState::DiscOk, vec![other]));
    let m = manager_with(
        d.dir.path(),
        Arc::clone(&d.env.store),
        drive,
        Arc::new(HangingReader),
        Arc::new(GatedLookup {
            release: release.clone(),
            inner: FakeLookup::verifying(&truth()).unwrap(),
        }),
        100 << 30,
    );
    let first = {
        let (m, id) = (Arc::clone(&m), d.id.clone());
        tokio::spawn(async move { m.recheck(&id).await })
    };
    // 枠を取るまで待つ
    for _ in 0..500 {
        if m.busy_disc().is_some() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert_eq!(m.busy_disc(), Some(d.id.clone()));
    // 2 つ目の再照合は Busy
    assert!(matches!(m.recheck(&d.id).await, Err(ManagerError::Busy)));
    // 盤が入っていても自動では吸い始めない
    m.tick(1_000).await;
    assert!(m.drive_view().ripping.is_none());
    assert_eq!(d.env.store.list().unwrap().len(), 1);
    release.cancel();
    let out = first.await.unwrap().unwrap();
    assert!(matches!(out, RecheckOutcome::Updated(_)), "{out:?}");
    assert_eq!(m.busy_disc(), None);
    // 枠が空いたら、次の周回で吸い始める
    m.tick(1_001).await;
    let ripping = m.drive_view().ripping.expect("取り込みが始まっていない");
    m.cancel(&ripping).unwrap();
    m.wait_idle().await;
}

#[tokio::test]
async fn recheck_refused_without_free_space() {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(StagingStore::new(dir.path()));
    let id = make_disc(&store, &fake::toc().unwrap(), RipState::Done);
    let m = manager_with(
        dir.path(),
        Arc::clone(&store),
        Arc::new(ScriptedDrive::new(DriveState::NoDisc, Vec::new())),
        Arc::new(HangingReader),
        verifying(),
        1 << 30,
    );
    match m.recheck(&id).await {
        Err(ManagerError::Blocked(msg)) => assert!(msg.contains("空き容量"), "{msg}"),
        other => panic!("Blocked でない: {other:?}"),
    }
    assert_eq!(m.busy_disc(), None);
}
