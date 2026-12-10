//! 1 枚の取り込みのパイプライン（rip_core → エンコード → 同梱ファイル → サイドカー → 結論 → 確定）
#![cfg(feature = "fake")]

use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::Arc;

use agent_proto::RipSettings;
use spindle_agent::rips::events::{EventBus, LocalEvent};
use spindle_agent::rips::pipeline::{
    assemble_generation, rip_disc, PipelineEnv, PipelineError, PipelineParts,
};
use spindle_agent::rips::settings::RipSettingsStore;
use spindle_agent::rips::store::{DiscId, NewDisc, RipState, StagingStore};
use spindle_cd::device::DiscIds;
use spindle_cd::fake::{self, FakeDrive, FakeLookup, FakeReader, MemStore};
use spindle_cd::require_flac;
use spindle_cd::rip::{DiscReader, RipCoreEnv, RipError, RipPhase};
use spindle_cd::riplog::{RipOrigin, TrackRead};
use spindle_cd::sidecar::RipSidecar;
use spindle_cd::toc::Toc;
use spindle_cd::verdict::DiscVerdict;
use spindle_cd::BoxFuture;
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;

struct Setup {
    _dir: TempDir,
    env: PipelineEnv,
    core: RipCoreEnv,
    id: DiscId,
    reader: Arc<FakeReader>,
}

fn truth() -> Vec<i16> {
    fake::truth()
}

/// 正しいデータと違う PCM（照会の項は作れるが、吸ったデータとは合わない）
fn other_pcm() -> Vec<i16> {
    truth().iter().map(|s| s.wrapping_add(1)).collect()
}

fn setup_with(
    lookup: FakeLookup,
    settings: RipSettings,
    reader: Arc<dyn DiscReader>,
    fake_reader: Arc<FakeReader>,
    drive_toc: Toc,
) -> Setup {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(StagingStore::new(dir.path()));
    let r = store
        .create(NewDisc {
            toc: fake::toc().unwrap(),
            ids: DiscIds {
                isrcs: vec![Some("JPABC0000001".into()), None, None],
                mcn: Some("4988000000000".into()),
            },
            drive_model: Some(fake::DRIVE.into()),
            host: "test-mac".into(),
            now: 100,
        })
        .unwrap();
    let env = PipelineEnv {
        store,
        flac: PathBuf::from("flac"),
        settings,
        host: "test-mac".into(),
        events: EventBus::new(),
    };
    let core = env.core_env(
        &r.id,
        reader,
        Arc::new(FakeDrive { toc: drive_toc }),
        Arc::new(lookup),
        Arc::new(MemStore::default()),
        PathBuf::from("/dev/fake"),
    );
    Setup {
        _dir: dir,
        env,
        core,
        id: r.id,
        reader: fake_reader,
    }
}

fn setup(lookup: FakeLookup) -> Setup {
    let reader = Arc::new(FakeReader::new(vec![fake::bytes(&truth())]));
    setup_with(
        lookup,
        RipSettings::default(),
        reader.clone(),
        reader,
        fake::toc().unwrap(),
    )
}

fn read_json<T: serde::de::DeserializeOwned>(p: PathBuf) -> T {
    serde_json::from_slice(&std::fs::read(&p).unwrap()).unwrap()
}

fn read_to_string(p: PathBuf) -> String {
    std::fs::read_to_string(p).unwrap()
}

fn is_empty_dir(p: PathBuf) -> bool {
    std::fs::read_dir(p).unwrap().next().is_none()
}

/// 盤のディレクトリの下にある .flac（どの世代・外した世代も含む）
fn flacs_under(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for e in std::fs::read_dir(dir).unwrap() {
        let p = e.unwrap().path();
        if p.is_dir() {
            out.extend(flacs_under(&p));
        } else if p.extension().is_some_and(|x| x == "flac") {
            out.push(p);
        }
    }
    out
}

#[tokio::test]
async fn rip_disc_produces_verified_staging() {
    require_flac!();
    let s = setup(FakeLookup::verifying(&truth()).unwrap());
    let (env, id) = (&s.env, &s.id);
    let r = rip_disc(env, &s.core, id, CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(r.state, RipState::Done);
    assert_eq!(r.error, None);
    assert_eq!(r.artifacts, 1);
    assert_eq!(r.verdict.as_ref().unwrap().verdict, DiscVerdict::Ok);
    let names: Vec<_> = r.tracks.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(names, ["01.flac", "02.flac", "03.flac"]);
    let samples: Vec<_> = r.tracks.iter().map(|t| t.samples).collect();
    assert_eq!(
        samples,
        [750 * fake::SECTOR, 600 * fake::SECTOR, 900 * fake::SECTOR]
    );
    assert!(r.tracks.iter().all(|t| t.pcm_md5.len() == 32 && t.size > 0));
    // ファイルが正: disc.json を読み直しても同じ
    assert_eq!(env.store.load(id).unwrap(), r);

    let dir = env.store.artifact_dir(id, r.artifacts);
    let side: RipSidecar = read_json(dir.join("spindle-inbox.json"));
    assert!(matches!(
        &side.rip.report.origin,
        Some(RipOrigin::Mac { host, drive }) if host == "test-mac" && drive.as_deref() == Some(fake::DRIVE)
    ));
    assert_eq!(side.rip.files, ["01.flac", "02.flac", "03.flac"]);
    assert_eq!(side.rip.log, "rip.log");
    assert_eq!(side.rip.toc, fake::toc().unwrap().ctdb_toc());
    assert_eq!(side.rip.mcn.as_deref(), Some("4988000000000"));
    assert_eq!(side.rip.isrcs[0].as_deref(), Some("JPABC0000001"));
    assert_eq!(side.rip.report.encoder, "flac -8 --verify");
    let log = read_to_string(dir.join("rip.log"));
    assert!(log.contains("取り込み: Mac で取り込み"), "{log}");
    assert!(dir.join("disc.cue").is_file());
    assert!(dir.join("disc.toc").is_file());
    // タイトルの空欄は Track NN で描く（サーバと同じ）
    assert!(read_to_string(dir.join("disc.cue")).contains("Track 01"));
    let tmp = env.store.tmp_dir(id);
    assert!(!tmp.exists() || is_empty_dir(tmp));
}

#[tokio::test]
async fn rip_disc_uses_server_retry_count() {
    let reader = Arc::new(FakeReader::new(vec![fake::bytes(&truth())]));
    let s = setup_with(
        FakeLookup::verifying(&other_pcm()).unwrap(),
        RipSettings {
            retry_on_mismatch: 2,
            trash_retention_days: 7,
            flac_compression: 5,
        },
        reader.clone(),
        reader,
        fake::toc().unwrap(),
    );
    assert_eq!(s.core.encoder_label, "flac -5 --verify");
    assert_eq!(s.core.retries, 2);
    assert_eq!(s.core.tmp_dir, s.env.store.tmp_dir(&s.id));
    // flac が無ければエンコードで失敗するが、吸い出しの回数は変わらない
    let res = rip_disc(&s.env, &s.core, &s.id, CancellationToken::new()).await;
    assert_eq!(s.reader.calls.load(Ordering::SeqCst), 3);
    if let Ok(r) = res {
        assert_eq!(
            r.verdict.unwrap().verdict,
            DiscVerdict::PartialMismatch,
            "照合が通らない盤は OK にしない"
        );
    }
}

#[tokio::test]
async fn core_env_clamps_compression_like_server() {
    let reader = Arc::new(FakeReader::new(vec![fake::bytes(&truth())]));
    let s = setup_with(
        FakeLookup::failing(),
        RipSettings {
            retry_on_mismatch: 0,
            trash_retention_days: 7,
            flac_compression: 12,
        },
        reader.clone(),
        reader,
        fake::toc().unwrap(),
    );
    assert_eq!(s.core.encoder_label, "flac -8 --verify");
    assert_eq!(s.core.retries, 0);
}

#[tokio::test]
async fn pipeline_parts_reload_settings_each_time() {
    let dir = tempfile::tempdir().unwrap();
    let settings = Arc::new(RipSettingsStore::new(dir.path()));
    let parts = PipelineParts {
        store: Arc::new(StagingStore::new(dir.path())),
        flac: PathBuf::from("flac"),
        settings: Arc::clone(&settings),
        host: "h".into(),
        events: EventBus::new(),
    };
    assert_eq!(parts.env().unwrap().settings, RipSettings::default());
    let s = RipSettings {
        flac_compression: 3,
        retry_on_mismatch: 1,
        trash_retention_days: 7,
    };
    settings.save(&s, 1).unwrap();
    assert_eq!(parts.env().unwrap().settings, s);
}

#[tokio::test]
async fn rip_disc_unverified_when_lookups_fail() {
    require_flac!();
    let s = setup(FakeLookup::failing());
    let r = rip_disc(&s.env, &s.core, &s.id, CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(r.state, RipState::Done);
    assert_eq!(r.verdict.unwrap().verdict, DiscVerdict::Unverified);
    assert_eq!(s.reader.calls.load(Ordering::SeqCst), 1);
}

/// 読み終えたところで取り消す読み手
struct CancellingReader {
    inner: Arc<FakeReader>,
    token: CancellationToken,
}

impl DiscReader for CancellingReader {
    fn read<'a>(
        &'a self,
        toc: &'a Toc,
        out: &'a Path,
        progress: &'a (dyn Fn(u64, u64) + Send + Sync),
        token: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<Vec<TrackRead>, RipError>> {
        Box::pin(async move {
            let r = self.inner.read(toc, out, progress, token).await;
            self.token.cancel();
            r
        })
    }
}

#[tokio::test]
async fn rip_disc_cancel_marks_cancelled_and_leaves_no_flac() {
    let token = CancellationToken::new();
    let inner = Arc::new(FakeReader::new(vec![fake::bytes(&truth())]));
    let reader = Arc::new(CancellingReader {
        inner: inner.clone(),
        token: token.clone(),
    });
    let s = setup_with(
        FakeLookup::verifying(&truth()).unwrap(),
        RipSettings::default(),
        reader,
        inner,
        fake::toc().unwrap(),
    );
    let err = rip_disc(&s.env, &s.core, &s.id, token).await.unwrap_err();
    assert!(matches!(err, PipelineError::Cancelled), "{err:?}");
    let r = s.env.store.load(&s.id).unwrap();
    assert_eq!(r.state, RipState::Cancelled);
    assert_eq!(r.error.as_deref(), Some("取り込みを取り消しました"));
    assert_eq!(r.artifacts, 0);
    assert!(r.verdict.is_none());
    assert!(flacs_under(&s.env.store.disc_dir(&s.id)).is_empty());
    assert!(is_empty_dir(s.env.store.tmp_dir(&s.id)));
}

#[tokio::test]
async fn assemble_cancelled_before_encoding_writes_no_flac() {
    let s = setup(FakeLookup::failing());
    let r = s.env.store.load(&s.id).unwrap();
    let (g, dir) = s.env.store.begin_generation(&r).unwrap();
    let pcm = s.env.store.tmp_dir(&s.id).join("x.pcm");
    std::fs::write(&pcm, fake::bytes(&truth())).unwrap();
    let token = CancellationToken::new();
    token.cancel();
    let report = spindle_cd::riplog::RipReport {
        drive: None,
        device: String::new(),
        read_offset: 0,
        offset_source: spindle_cd::riplog::OffsetSource::Unknown,
        started_at: 0,
        finished_at: 0,
        attempts: 1,
        attempt_slips: vec![0],
        encoder: "flac -8 --verify".into(),
        reads: Vec::new(),
        crcs: Vec::new(),
        ctdb: None,
        accuraterip: None,
        repaired_words: None,
        origin: None,
        lookup_failures: Vec::new(),
    };
    let draft = s.env.store.load_draft(&s.id).unwrap();
    let toc = fake::toc().unwrap();
    let err = assemble_generation(&s.env, &s.id, g, &pcm, &toc, &report, &draft, &token)
        .await
        .unwrap_err();
    assert!(matches!(err, PipelineError::Cancelled), "{err:?}");
    assert!(is_empty_dir(dir));
}

#[tokio::test]
async fn rip_disc_emits_progress_events() {
    require_flac!();
    let s = setup(FakeLookup::verifying(&truth()).unwrap());
    let mut rx = s.env.events.subscribe();
    rip_disc(&s.env, &s.core, &s.id, CancellationToken::new())
        .await
        .unwrap();
    let mut read = 0;
    let mut encode = Vec::new();
    while let Ok(ev) = rx.try_recv() {
        let LocalEvent::Progress { disc, progress } = ev else {
            continue;
        };
        assert_eq!(disc, s.id);
        match progress.phase {
            RipPhase::Read => read += 1,
            RipPhase::Encode => encode.push((progress.track_no, progress.done, progress.total)),
            _ => {}
        }
    }
    assert!(read > 0, "Read の進捗が流れていない");
    // 最初の 0 曲の報告（サーバと同じ）と、終えたトラックごとの報告
    assert_eq!(
        encode,
        [
            (Some(1), 0, 3),
            (Some(1), 1, 3),
            (Some(2), 2, 3),
            (Some(3), 3, 3)
        ]
    );
}

#[tokio::test]
async fn disc_changed_marks_failed_with_message() {
    let reader = Arc::new(FakeReader::new(vec![fake::bytes(&truth())]));
    let other = Toc::from_audio_sample_counts([750 * fake::SECTOR, 1500 * fake::SECTOR]).unwrap();
    let s = setup_with(
        FakeLookup::verifying(&truth()).unwrap(),
        RipSettings::default(),
        reader.clone(),
        reader,
        other,
    );
    let err = rip_disc(&s.env, &s.core, &s.id, CancellationToken::new())
        .await
        .unwrap_err();
    assert!(matches!(err, PipelineError::Core(_)), "{err:?}");
    let r = s.env.store.load(&s.id).unwrap();
    assert_eq!(r.state, RipState::Failed);
    assert_eq!(
        r.error.as_deref(),
        Some("ドライブの盤が取り込みを始めた盤と違います")
    );
    assert_eq!(r.artifacts, 0);
    assert!(r.verdict.is_none());
    assert_eq!(s.reader.calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn encode_failure_marks_failed_and_sets_aside_uncommitted_generation() {
    let reader = Arc::new(FakeReader::new(vec![fake::bytes(&truth())]));
    let mut s = setup_with(
        FakeLookup::verifying(&truth()).unwrap(),
        RipSettings::default(),
        reader.clone(),
        reader,
        fake::toc().unwrap(),
    );
    s.env.flac = s._dir.path().join("no-such-flac");
    let err = rip_disc(&s.env, &s.core, &s.id, CancellationToken::new())
        .await
        .unwrap_err();
    assert!(matches!(err, PipelineError::Encode(_)), "{err:?}");
    let r = s.env.store.load(&s.id).unwrap();
    assert_eq!(r.state, RipState::Failed);
    assert!(r.error.unwrap().starts_with("FLAC にできません"));
    assert_eq!(r.artifacts, 0);
    assert!(!s.env.store.artifact_dir(&s.id, 1).exists());
    let aside: Vec<_> = std::fs::read_dir(s.env.store.disc_dir(&s.id))
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with("abandoned-a1-"))
        .collect();
    assert_eq!(aside.len(), 1, "確定しなかった世代は消さずに外す");
    assert!(is_empty_dir(s.env.store.tmp_dir(&s.id)));
    // 下書きは残る
    s.env.store.load_draft(&s.id).unwrap();
}

/// 読み取りの進捗をセクタごとに（間を空けずに）大量に呼ぶ読み手
struct ChattyReader {
    inner: Arc<FakeReader>,
}

impl DiscReader for ChattyReader {
    fn read<'a>(
        &'a self,
        toc: &'a Toc,
        out: &'a Path,
        progress: &'a (dyn Fn(u64, u64) + Send + Sync),
        token: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<Vec<TrackRead>, RipError>> {
        Box::pin(async move {
            let total = toc.track_layout()?.total_samples() / fake::SECTOR;
            for done in 1..total {
                progress(done, total);
            }
            // 内側の FakeReader が total/2 と total を足す（最後の報告は done == total）
            self.inner.read(toc, out, progress, token).await
        })
    }
}

#[tokio::test]
async fn read_progress_is_throttled_but_keeps_first_and_last() {
    let inner = Arc::new(FakeReader::new(vec![fake::bytes(&truth())]));
    let reader = Arc::new(ChattyReader {
        inner: inner.clone(),
    });
    let s = setup_with(
        FakeLookup::failing(),
        RipSettings::default(),
        reader,
        inner,
        fake::toc().unwrap(),
    );
    let total = fake::toc().unwrap().track_layout().unwrap().total_samples() / fake::SECTOR;
    assert!(total > 256 * 2, "読み取りの呼び出しが容量より多いこと");
    let mut rx = s.env.events.subscribe();
    // flac の有無に依らず読み取りの進捗は流れ終わっている
    let _ = rip_disc(&s.env, &s.core, &s.id, CancellationToken::new()).await;
    let mut reads = Vec::new();
    loop {
        match rx.try_recv() {
            Ok(LocalEvent::Progress { progress, .. }) if progress.phase == RipPhase::Read => {
                reads.push(progress.done)
            }
            Ok(_) => {}
            Err(tokio::sync::broadcast::error::TryRecvError::Empty) => break,
            Err(e) => panic!("受け手が遅れて取りこぼした: {e:?}"),
        }
    }
    assert!(reads.len() <= 10, "間引かれていない: {} 件", reads.len());
    assert_eq!(reads.first(), Some(&1), "最初の報告は流す");
    assert_eq!(reads.last(), Some(&total), "終わり（done >= total）は流す");
}

#[tokio::test]
async fn rip_disc_refuses_already_ripped_disc() {
    let s = setup(FakeLookup::verifying(&truth()).unwrap());
    s.env
        .store
        .update(&s.id, |r| {
            r.state = RipState::Done;
            Ok(())
        })
        .unwrap();
    let before = s.env.store.load(&s.id).unwrap();
    let err = rip_disc(&s.env, &s.core, &s.id, CancellationToken::new())
        .await
        .unwrap_err();
    assert!(matches!(err, PipelineError::AlreadyRipped), "{err:?}");
    assert_eq!(
        s.env.store.load(&s.id).unwrap(),
        before,
        "取り込み済みの盤に触れない"
    );
    assert_eq!(s.reader.calls.load(Ordering::SeqCst), 0);
}
