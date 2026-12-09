//! Mac の取り込みのチャンクの受け取り・ファイルの状態の復旧・裏での照合（`import::macrip::{receive, verify,
//! verifier}`。計画 5 Task 3）。一時ディレクトリの Inbox に本物の `RootDir` で書いて確かめる

#![cfg(target_os = "linux")]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};
use spindle::config::UploadConfig;
use spindle::fsroot::RootDir;
use spindle::import::macrip::{
    begin, begin_with, check_verified, file_progress, read_receipt, receipt_dir, receive_chunk,
    repair_files, with_receipt, BeginOutcome, ChunkStep, FileState, MacRipError, MacRipLocks,
    MacRipVerifier, Placement, Published, ResetStep, VerifyFailure, VerifyFn, VerifyTicket,
    MAX_STRIKES, SPACE_MARGIN,
};
use spindle_cd::sendproto::{
    content_sha256, BeginRequest, ChunkResponse, FileProgress, FileVerify, ManifestFile,
    RipManifest, SERVER_CHUNK_MAX,
};

const RIP: &str = "0123456789abcdef0123456789abcdef";
const RIP2: &str = "fedcba9876543210fedcba9876543210";
const DEV: &str = "device-a";
const NOW: i64 = 1_700_000_000;
const MIB: usize = 1 << 20;
/// 偽のファイルの TOC（トラック 1 = 20000 セクタ、トラック 2 = 25000 セクタ）
const FAKE_TOC: &str = "0:20000:45000";
/// 本物の FLAC を作る TOC（トラック 1 = 300 セクタ、トラック 2 = 400 セクタ）
const REAL_TOC: &str = "0:300:700";

macro_rules! require_flac {
    () => {
        if std::process::Command::new("flac")
            .arg("--version")
            .output()
            .is_err()
        {
            eprintln!("flac が無いので skip");
            return;
        }
    };
}

// ------------------------------------------------------------------ 準備

struct Env {
    dir: tempfile::TempDir,
    inbox: Arc<RootDir>,
    locks: MacRipLocks,
}

fn env() -> Env {
    let dir = tempfile::tempdir().unwrap();
    let inbox = Arc::new(RootDir::open(dir.path()).unwrap());
    Env {
        dir,
        inbox,
        locks: MacRipLocks::default(),
    }
}

impl Env {
    fn gen_path(&self, rip_id: &str, generation: u32) -> PathBuf {
        self.dir
            .path()
            .join(receipt_dir(rip_id).unwrap().as_str())
            .join(format!("g{generation}"))
    }

    fn part(&self, rip_id: &str, name: &str) -> PathBuf {
        self.gen_path(rip_id, 1).join(format!("{name}.part"))
    }

    fn fin(&self, rip_id: &str, name: &str) -> PathBuf {
        self.gen_path(rip_id, 1).join(name)
    }

    fn verifier(&self, verify: VerifyFn) -> MacRipVerifier {
        MacRipVerifier::new(self.inbox.clone(), self.locks.clone(), verify)
    }

    fn begin(&self, m: &RipManifest) -> Result<BeginOutcome, MacRipError> {
        begin_with(
            &self.inbox,
            &self.locks,
            &UploadConfig::default(),
            DEV,
            &BeginRequest {
                manifest: m.clone(),
                resend: false,
            },
            &|_| Ok(Placement::Discarded),
            &|_| Ok(false),
            NOW,
            &|| Ok(u64::MAX),
        )
    }

    #[allow(clippy::type_complexity)]
    fn chunk(
        &self,
        rip_id: &str,
        name: &str,
        offset: usize,
        bytes: &[u8],
    ) -> Result<(ChunkResponse, Option<VerifyTicket>), MacRipError> {
        self.chunk_by(DEV, rip_id, name, offset, bytes, &|_| false)
    }

    #[allow(clippy::type_complexity)]
    fn chunk_by(
        &self,
        device: &str,
        rip_id: &str,
        name: &str,
        offset: usize,
        bytes: &[u8],
        fault: &dyn Fn(ChunkStep) -> bool,
    ) -> Result<(ChunkResponse, Option<VerifyTicket>), MacRipError> {
        receive_chunk(
            &self.inbox,
            &self.locks,
            device,
            rip_id,
            1,
            name,
            offset as u64,
            bytes,
            NOW,
            fault,
        )
    }

    /// `bytes` を `n` 個のチャンクに分けて送る。最後の応答と札を返す
    fn send_in(
        &self,
        rip_id: &str,
        name: &str,
        bytes: &[u8],
        n: usize,
    ) -> (ChunkResponse, Option<VerifyTicket>) {
        let step = bytes.len().div_ceil(n);
        let mut last = None;
        let mut off = 0;
        while off < bytes.len() {
            let end = (off + step).min(bytes.len());
            last = Some(self.chunk(rip_id, name, off, &bytes[off..end]).unwrap());
            off = end;
        }
        last.unwrap()
    }

    /// 状態の問い合わせ（鍵の中で復旧 → 進み具合）。積むべき札は照合係に渡す
    fn status(&self, rip_id: &str, v: Option<&MacRipVerifier>) -> Vec<FileProgress> {
        let (p, tickets) = with_receipt(&self.inbox, &self.locks, rip_id, |cur| {
            let g = cur.as_mut().unwrap().latest_mut().unwrap();
            let t = repair_files(&self.inbox, g)?;
            Ok((file_progress(&self.inbox, g)?, t))
        })
        .unwrap();
        if let Some(v) = v {
            for t in tickets {
                v.submit(t);
            }
        }
        p
    }

    /// 公開の検査（復旧してから全部 Verified か）。NotComplete でも復旧の結果は書く（ファイルの rename と
    /// 受信記録が食い違ったままにしない）
    fn publish_check(&self, rip_id: &str) -> Result<(), MacRipError> {
        with_receipt(&self.inbox, &self.locks, rip_id, |cur| {
            let g = cur.as_mut().unwrap().latest_mut().unwrap();
            repair_files(&self.inbox, g)?;
            Ok(check_verified(g))
        })?
    }

    fn state(&self, rip_id: &str, name: &str) -> FileState {
        let r = read_receipt(&self.inbox, rip_id).unwrap().unwrap();
        let g = r.latest().unwrap();
        g.files
            .iter()
            .find(|f| f.name == name)
            .unwrap()
            .state
            .clone()
    }

    fn set_state(&self, rip_id: &str, name: &str, s: FileState) {
        with_receipt(&self.inbox, &self.locks, rip_id, |cur| {
            let g = cur.as_mut().unwrap().latest_mut().unwrap();
            g.files.iter_mut().find(|f| f.name == name).unwrap().state = s;
            Ok(())
        })
        .unwrap();
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn sha256(bytes: &[u8]) -> String {
    hex(&Sha256::digest(bytes))
}

/// 決まった擬似乱数のバイト列
fn noise(len: usize, seed: u32) -> Vec<u8> {
    let mut x = seed.wrapping_mul(2_654_435_761).wrapping_add(1);
    (0..len)
        .map(|_| {
            x = x.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            (x >> 16) as u8
        })
        .collect()
}

fn manifest_of(rip_id: &str, toc: &str, files: Vec<ManifestFile>) -> RipManifest {
    RipManifest {
        rip_id: rip_id.into(),
        toc: toc.into(),
        content_sha256: content_sha256(toc, &files),
        files,
    }
}

/// 偽の 2 ファイル（中身は FLAC でない。照合は偽の VerifyFn で行う）
fn fake(rip_id: &str, sizes: [usize; 2]) -> (RipManifest, Vec<Vec<u8>>) {
    let bytes = vec![noise(sizes[0], 1), noise(sizes[1], 2)];
    let files = vec![
        ManifestFile {
            name: "01.flac".into(),
            size: sizes[0] as u64,
            sha256: sha256(&bytes[0]),
            pcm_md5: "b".repeat(32),
            samples: 20_000 * 588,
        },
        ManifestFile {
            name: "02.flac".into(),
            size: sizes[1] as u64,
            sha256: sha256(&bytes[1]),
            pcm_md5: "d".repeat(32),
            samples: 25_000 * 588,
        },
    ];
    (manifest_of(rip_id, FAKE_TOC, files), bytes)
}

/// 擬似 PCM から本物の FLAC を 2 ファイル作る。期待値の PCM の MD5 は `spindle_cd::encode::pcm_md5s`
fn real(rip_id: &str, sample_rate: u32) -> (RipManifest, Vec<Vec<u8>>, Vec<String>) {
    let toc = spindle_cd::toc::Toc::parse(REAL_TOC).unwrap();
    let layout = toc.track_layout().unwrap();
    let pcm = noise(layout.total_samples() as usize * 4, 7);
    let dir = tempfile::tempdir().unwrap();
    let disc = dir.path().join("disc.pcm");
    std::fs::write(&disc, &pcm).unwrap();
    let md5s: Vec<String> = spindle_cd::encode::pcm_md5s(&disc, &layout)
        .unwrap()
        .iter()
        .map(|m| hex(m))
        .collect();
    let mut files = Vec::new();
    let mut flacs = Vec::new();
    let mut start = 0usize;
    for (i, &n) in layout.lengths().iter().enumerate() {
        let end = start + n as usize * 4;
        let raw = dir.path().join(format!("{i}.raw"));
        std::fs::write(&raw, &pcm[start..end]).unwrap();
        let out = dir.path().join(format!("{i}.flac"));
        encode_flac(&raw, &out, sample_rate);
        let bytes = std::fs::read(&out).unwrap();
        files.push(ManifestFile {
            name: format!("{:02}.flac", i + 1),
            size: bytes.len() as u64,
            sha256: sha256(&bytes),
            pcm_md5: md5s[i].clone(),
            samples: n,
        });
        flacs.push(bytes);
        start = end;
    }
    (manifest_of(rip_id, REAL_TOC, files), flacs, md5s)
}

fn encode_flac(raw: &Path, out: &Path, sample_rate: u32) {
    let st = std::process::Command::new("flac")
        .args([
            "--silent",
            "--force-raw-format",
            "--endian=little",
            "--sign=signed",
            "--channels=2",
            "--bps=16",
        ])
        .arg(format!("--sample-rate={sample_rate}"))
        .arg("-o")
        .arg(out)
        .arg("--")
        .arg(raw)
        .status()
        .unwrap();
    assert!(st.success());
}

fn real_verify() -> VerifyFn {
    Arc::new(spindle::import::macrip::verify_file)
}

fn ok_verify() -> VerifyFn {
    Arc::new(|_, _| Ok(()))
}

fn fail_verify() -> VerifyFn {
    Arc::new(|_, _| Err(VerifyFailure::PcmMd5))
}

/// 試験が開けるまで戻らない照合（100 秒を超える遅い照合の代わり）
#[derive(Default)]
struct Gate {
    open: Mutex<bool>,
    opened: Condvar,
    started: Mutex<usize>,
    started_cv: Condvar,
}

impl Gate {
    fn verify(self: &Arc<Self>, result: Result<(), VerifyFailure>) -> VerifyFn {
        let gate = self.clone();
        Arc::new(move |_, _| {
            {
                let mut s = gate.started.lock().unwrap();
                *s += 1;
                gate.started_cv.notify_all();
            }
            let mut open = gate.open.lock().unwrap();
            let deadline = Instant::now() + Duration::from_secs(60);
            while !*open {
                assert!(Instant::now() < deadline, "門が開かない");
                open = gate
                    .opened
                    .wait_timeout(open, Duration::from_millis(100))
                    .unwrap()
                    .0;
            }
            result.clone()
        })
    }

    fn release(&self) {
        *self.open.lock().unwrap() = true;
        self.opened.notify_all();
    }

    fn wait_started(&self, n: usize) {
        let mut s = self.started.lock().unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        while *s < n {
            assert!(Instant::now() < deadline, "照合が始まらない");
            s = self
                .started_cv
                .wait_timeout(s, Duration::from_millis(100))
                .unwrap()
                .0;
        }
    }
}

async fn idle(v: &MacRipVerifier) {
    tokio::time::timeout(Duration::from_secs(60), v.wait_idle())
        .await
        .expect("照合係が止まらない");
}

fn failed_reason(p: &FileProgress) -> String {
    match &p.verify {
        FileVerify::Failed { reason } => reason.clone(),
        other => panic!("照合の失敗でない: {other:?}"),
    }
}

// ------------------------------------------------------------------ 試験

#[tokio::test(flavor = "multi_thread")]
async fn chunks_complete_then_verifier_marks_verified() {
    require_flac!();
    let e = env();
    let (m, flacs, _) = real(RIP, 44_100);
    assert_eq!(
        e.begin(&m).unwrap(),
        BeginOutcome::Receiving { generation: 1 }
    );
    let v = e.verifier(real_verify());
    for (f, bytes) in m.files.iter().zip(&flacs) {
        let (resp, ticket) = e.send_in(RIP, &f.name, bytes, 3);
        assert_eq!(
            resp,
            ChunkResponse {
                received: f.size,
                complete: true,
                verify: FileVerify::Pending
            }
        );
        assert_eq!(e.state(RIP, &f.name), FileState::Complete);
        v.submit(ticket.expect("揃ったら札を返す"));
    }
    idle(&v).await;
    let p = e.status(RIP, Some(&v));
    for (f, got) in m.files.iter().zip(&p) {
        assert_eq!(got.verify, FileVerify::Verified, "{}", f.name);
        assert_eq!(got.received, f.size);
    }
    e.publish_check(RIP).unwrap();
}

#[test]
fn chunk_offset_mismatch_reports_received() {
    let e = env();
    let (m, bytes) = fake(RIP, [3 * MIB, 3 * MIB]);
    e.begin(&m).unwrap();
    let b = &bytes[0];
    let (r, t) = e.chunk(RIP, "01.flac", 0, &b[..MIB]).unwrap();
    assert_eq!((r.received, r.complete, t), (MIB as u64, false, None));

    // ずれた位置（2 MiB）→ 受け取り済みの位置を返し、.part は 1 MiB のまま
    let err = e
        .chunk(RIP, "01.flac", 2 * MIB, &b[2 * MIB..3 * MIB])
        .unwrap_err();
    assert!(matches!(err, MacRipError::Offset { received } if received == MIB as u64));
    assert_eq!(
        std::fs::metadata(e.part(RIP, "01.flac")).unwrap().len(),
        MIB as u64
    );

    // 同じ 1 MiB 目からのチャンクを 2 回 → 2 回目は Offset { received: 2 MiB }（重複しない）
    let (r, _) = e.chunk(RIP, "01.flac", MIB, &b[MIB..2 * MIB]).unwrap();
    assert_eq!(r.received, 2 * MIB as u64);
    let err = e.chunk(RIP, "01.flac", MIB, &b[MIB..2 * MIB]).unwrap_err();
    assert!(matches!(err, MacRipError::Offset { received } if received == 2 * MIB as u64));
    assert_eq!(std::fs::read(e.part(RIP, "01.flac")).unwrap(), b[..2 * MIB]);

    // 進み具合も .part の実際の大きさ
    let p = e.status(RIP, None);
    assert_eq!(p[0].received, 2 * MIB as u64);
    assert_eq!(p[0].verify, FileVerify::Pending);
    assert_eq!(p[1].received, 0);

    // offset + len > size は BadRequest、名前がマニフェストに無いのも BadRequest
    assert!(matches!(
        e.chunk(RIP, "01.flac", 2 * MIB, &noise(MIB + 1, 3)),
        Err(MacRipError::BadRequest(_))
    ));
    assert!(matches!(
        e.chunk(RIP, "03.flac", 0, b"x"),
        Err(MacRipError::BadRequest(_))
    ));
}

#[tokio::test(flavor = "multi_thread")]
async fn corrupt_file_is_rejected_before_publish() {
    require_flac!();
    let e = env();
    let (m, flacs, md5s) = real(RIP, 44_100);
    e.begin(&m).unwrap();
    let v = e.verifier(real_verify());

    // 01 の最後のチャンクの 1 バイトを変える
    let mut broken = flacs[0].clone();
    let last = broken.len() - 1;
    broken[last] ^= 0x01;
    let (_, t) = e.send_in(RIP, "01.flac", &broken, 3);
    v.submit(t.unwrap());
    let (_, t) = e.send_in(RIP, "02.flac", &flacs[1], 3);
    v.submit(t.unwrap());
    idle(&v).await;

    let p = e.status(RIP, Some(&v));
    assert!(failed_reason(&p[0]).contains("sha256"), "{:?}", p[0]);
    assert_eq!(p[0].received, 0, "照合の失敗は size ではなく 0 から");
    assert_eq!(p[1].verify, FileVerify::Verified);
    assert!(!e.fin(RIP, "01.flac").exists());
    assert_eq!(std::fs::metadata(e.part(RIP, "01.flac")).unwrap().len(), 0);
    assert!(matches!(
        e.publish_check(RIP),
        Err(MacRipError::NotComplete)
    ));

    // 0 から正しいバイト列を送り直す → Verified
    let (_, t) = e.send_in(RIP, "01.flac", &flacs[0], 2);
    assert_eq!(e.state(RIP, "01.flac"), FileState::Complete);
    v.submit(t.unwrap());
    idle(&v).await;
    assert_eq!(e.status(RIP, None)[0].verify, FileVerify::Verified);
    e.publish_check(RIP).unwrap();

    // sha256 は合うが中身が別の音声（マニフェストの pcm_md5 を別の値で作る）→ PcmMd5
    let mut files = m.files.clone();
    files[0].pcm_md5 = md5s[1].clone();
    let m2 = manifest_of(RIP2, REAL_TOC, files);
    e.begin(&m2).unwrap();
    for (f, bytes) in m2.files.iter().zip(&flacs) {
        let (_, t) = e.send_in(RIP2, &f.name, bytes, 1);
        v.submit(t.unwrap());
    }
    idle(&v).await;
    let p = e.status(RIP2, None);
    assert_eq!(failed_reason(&p[0]), VerifyFailure::PcmMd5.to_string());
    assert_eq!(p[0].received, 0);
    assert!(matches!(
        e.publish_check(RIP2),
        Err(MacRipError::NotComplete)
    ));
}

#[tokio::test(flavor = "multi_thread")]
async fn wrong_format_is_rejected() {
    require_flac!();
    let e = env();
    let (m, flacs, _) = real(RIP, 48_000);
    e.begin(&m).unwrap();
    let v = e.verifier(real_verify());
    let (_, t) = e.send_in(RIP, "01.flac", &flacs[0], 1);
    v.submit(t.unwrap());
    idle(&v).await;
    let p = e.status(RIP, None);
    let reason = failed_reason(&p[0]);
    assert!(
        reason.contains("形式") && reason.contains("48000"),
        "{reason}"
    );
    assert_eq!(p[0].received, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn crash_after_append_before_rename_is_completed_on_next_touch() {
    let e = env();
    let (m, bytes) = fake(RIP, [1000, 2000]);
    e.begin(&m).unwrap();
    let r = e.chunk_by(DEV, RIP, "01.flac", 0, &bytes[0], &|s| {
        s == ChunkStep::AfterAppend
    });
    assert!(r.is_err());
    assert_eq!(e.state(RIP, "01.flac"), FileState::Receiving);
    assert_eq!(
        std::fs::metadata(e.part(RIP, "01.flac")).unwrap().len(),
        1000
    );
    assert!(!e.fin(RIP, "01.flac").exists());

    // 状態の問い合わせで rename して Complete → 照合係で Verified
    let v = e.verifier(ok_verify());
    let p = e.status(RIP, Some(&v));
    assert_eq!((p[0].received, &p[0].verify), (1000, &FileVerify::Pending));
    assert!(e.fin(RIP, "01.flac").exists());
    idle(&v).await;
    assert_eq!(e.state(RIP, "01.flac"), FileState::Verified);
}

#[tokio::test(flavor = "multi_thread")]
async fn crash_after_rename_before_state_is_reverified() {
    let e = env();
    let (m, bytes) = fake(RIP, [1000, 2000]);
    e.begin(&m).unwrap();
    let v = e.verifier(ok_verify());
    let (_, t) = e.chunk(RIP, "02.flac", 0, &bytes[1]).unwrap();
    v.submit(t.unwrap());
    let r = e.chunk_by(DEV, RIP, "01.flac", 0, &bytes[0], &|s| {
        s == ChunkStep::AfterRename
    });
    assert!(r.is_err());
    assert!(e.fin(RIP, "01.flac").exists());
    assert_eq!(e.state(RIP, "01.flac"), FileState::Receiving);
    idle(&v).await;
    assert!(matches!(
        e.publish_check(RIP),
        Err(MacRipError::NotComplete)
    ));

    // 触れると Complete → 照合係で Verified → 公開の NotComplete が解ける
    let p = e.status(RIP, Some(&v));
    assert_eq!(p[0].received, 1000);
    idle(&v).await;
    assert_eq!(e.state(RIP, "01.flac"), FileState::Verified);
    e.publish_check(RIP).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn slow_verification_does_not_block_the_request() {
    let e = Arc::new(env());
    let (m, bytes) = fake(RIP, [3000, 2000]);
    e.begin(&m).unwrap();
    let gate = Arc::new(Gate::default());
    let v = e.verifier(gate.verify(Ok(())));

    e.chunk(RIP, "01.flac", 0, &bytes[0][..1000]).unwrap();
    // 最後のチャンクの応答はすぐ返る（照合を待たない）
    let started = Instant::now();
    let (resp, t) = e.chunk(RIP, "01.flac", 1000, &bytes[0][1000..]).unwrap();
    assert!(started.elapsed() < Duration::from_secs(5));
    assert_eq!(
        resp,
        ChunkResponse {
            received: 3000,
            complete: true,
            verify: FileVerify::Pending
        }
    );
    v.submit(t.unwrap());
    let g = gate.clone();
    tokio::task::spawn_blocking(move || g.wait_started(1))
        .await
        .unwrap();

    // 照合の間、状態の問い合わせは Verifying を返し続ける
    for _ in 0..3 {
        let p = e.status(RIP, Some(&v));
        assert_eq!(
            (p[0].received, &p[0].verify),
            (3000, &FileVerify::Verifying)
        );
    }
    // 応答を捨てて最後のチャンクを空で送り直す → 同じ状態
    let (resp, t) = e.chunk(RIP, "01.flac", 3000, &[]).unwrap();
    assert_eq!(
        resp,
        ChunkResponse {
            received: 3000,
            complete: true,
            verify: FileVerify::Verifying
        }
    );
    v.submit(t.unwrap());
    // 中身のある送り直しは受け取り済みの位置
    assert!(matches!(
        e.chunk(RIP, "01.flac", 0, &bytes[0][..10]),
        Err(MacRipError::Offset { received: 3000 })
    ));
    assert_eq!(e.state(RIP, "01.flac"), FileState::Verifying);

    gate.release();
    idle(&v).await;
    assert_eq!(e.state(RIP, "01.flac"), FileState::Verified);
    assert_eq!(e.status(RIP, None)[0].verify, FileVerify::Verified);
}

#[tokio::test(flavor = "multi_thread")]
async fn crash_during_failure_reset_recovers_to_failed() {
    for step in [
        ResetStep::AfterResettingSaved,
        ResetStep::AfterRename,
        ResetStep::AfterTruncate,
        ResetStep::AfterFailedSaved,
    ] {
        let e = env();
        let (m, bytes) = fake(RIP, [1000, 2000]);
        e.begin(&m).unwrap();
        let v = e.verifier(fail_verify()).with_fault(move |s| s == step);
        let (_, t) = e.chunk(RIP, "01.flac", 0, &bytes[0]).unwrap();
        v.submit(t.unwrap());
        idle(&v).await;
        let mid = e.state(RIP, "01.flac");
        if step == ResetStep::AfterFailedSaved {
            assert!(matches!(mid, FileState::Failed { .. }), "{step:?}: {mid:?}");
        } else {
            assert!(
                matches!(mid, FileState::Resetting { .. }),
                "{step:?}: {mid:?}"
            );
        }

        // 新しい鍵（再起動の代わり）で復旧 → どれも Failed、NN.flac は無く .part は長さ 0
        let e = Env {
            locks: MacRipLocks::default(),
            ..e
        };
        let p = e.status(RIP, None);
        let reason = failed_reason(&p[0]);
        assert_eq!(reason, VerifyFailure::PcmMd5.to_string(), "{step:?}");
        assert_eq!(p[0].received, 0, "{step:?}");
        assert!(matches!(e.state(RIP, "01.flac"), FileState::Failed { .. }));
        assert!(!e.fin(RIP, "01.flac").exists(), "{step:?}");
        assert_eq!(
            std::fs::metadata(e.part(RIP, "01.flac")).unwrap().len(),
            0,
            "{step:?}"
        );
        // 続けて offset 0 の PUT が通る（Failed → Receiving）
        let (r, _) = e.chunk(RIP, "01.flac", 0, &bytes[0][..400]).unwrap();
        assert_eq!(r.received, 400);
        assert_eq!(e.state(RIP, "01.flac"), FileState::Receiving);
        // 0 以外から始めると受け取り済みの位置
        assert!(matches!(
            e.chunk(RIP, "01.flac", 800, &bytes[0][800..]),
            Err(MacRipError::Offset { received: 400 })
        ));
    }
}

#[test]
fn missing_final_file_while_verifying_falls_back_to_receiving() {
    let e = env();
    let (m, bytes) = fake(RIP, [1000, 2000]);
    e.begin(&m).unwrap();
    e.chunk(RIP, "01.flac", 0, &bytes[0]).unwrap();
    e.chunk(RIP, "02.flac", 0, &bytes[1]).unwrap();
    e.set_state(RIP, "01.flac", FileState::Verifying);
    e.set_state(RIP, "02.flac", FileState::Verifying);

    // 01: NN.flac が消えた（.part も無い）→ Receiving・0
    std::fs::remove_file(e.fin(RIP, "01.flac")).unwrap();
    // 02: NN.flac が .part に戻っている（大きさは揃っている）→ rename して Complete
    std::fs::rename(e.fin(RIP, "02.flac"), e.part(RIP, "02.flac")).unwrap();

    let p = e.status(RIP, None);
    assert_eq!((p[0].received, &p[0].verify), (0, &FileVerify::Pending));
    assert_eq!(e.state(RIP, "01.flac"), FileState::Receiving);
    assert_eq!(p[1].received, 2000);
    assert_eq!(e.state(RIP, "02.flac"), FileState::Complete);
    assert!(e.fin(RIP, "02.flac").exists());
    // 01 は 0 から送り直せる
    let (r, t) = e.chunk(RIP, "01.flac", 0, &bytes[0]).unwrap();
    assert!(r.complete && t.is_some());
}

#[tokio::test(flavor = "multi_thread")]
async fn restart_during_verification_requeues() {
    let e = env();
    let (m, bytes) = fake(RIP, [1000, 2000]);
    e.begin(&m).unwrap();
    let gate = Arc::new(Gate::default());
    // 古い照合係の結果は「通らない」。書かれてしまえば Failed になる
    let old = e.verifier(gate.verify(Err(VerifyFailure::PcmMd5)));
    let (_, t) = e.chunk(RIP, "01.flac", 0, &bytes[0]).unwrap();
    old.submit(t.unwrap());
    let g = gate.clone();
    tokio::task::spawn_blocking(move || g.wait_started(1))
        .await
        .unwrap();
    assert_eq!(e.state(RIP, "01.flac"), FileState::Verifying);

    // 照合係を捨てて（再起動）新しい照合係で起動時の一巡 → Verified
    let new = e.verifier(ok_verify());
    new.sweep().await;
    idle(&new).await;
    assert_eq!(e.state(RIP, "01.flac"), FileState::Verified);

    // 古い照合が後から終わっても結果は捨てられる
    gate.release();
    idle(&old).await;
    assert_eq!(e.state(RIP, "01.flac"), FileState::Verified);
}

#[tokio::test(flavor = "multi_thread")]
async fn resend_during_verification_discards_stale_result() {
    let e = env();
    let (m, bytes) = fake(RIP, [1000, 2000]);
    e.begin(&m).unwrap();
    let gate = Arc::new(Gate::default());
    let v = e.verifier(gate.verify(Ok(())));
    let (_, t) = e.chunk(RIP, "01.flac", 0, &bytes[0]).unwrap();
    v.submit(t.unwrap());
    let g = gate.clone();
    tokio::task::spawn_blocking(move || g.wait_started(1))
        .await
        .unwrap();
    assert_eq!(e.state(RIP, "01.flac"), FileState::Verifying);

    // Mac がエンコードし直して送り直す: 同じ音声（content_sha256 は同じ）で sha256・大きさが違う
    let new01 = noise(1500, 9);
    let mut files = m.files.clone();
    files[0].size = 1500;
    files[0].sha256 = sha256(&new01);
    let m2 = manifest_of(RIP, FAKE_TOC, files);
    assert_eq!(m2.content_sha256, m.content_sha256);
    assert_eq!(
        e.begin(&m2).unwrap(),
        BeginOutcome::Receiving { generation: 1 }
    );
    assert_eq!(e.state(RIP, "01.flac"), FileState::Receiving);
    let (r, _) = e.chunk(RIP, "01.flac", 0, &new01[..500]).unwrap();
    assert_eq!(r.received, 500);

    // 古い照合（通る）の結果は書かれない
    gate.release();
    idle(&v).await;
    assert_eq!(e.state(RIP, "01.flac"), FileState::Receiving);
    assert_eq!(std::fs::read(e.part(RIP, "01.flac")).unwrap(), new01[..500]);

    // 残りを送ると新しいファイルとして照合される
    let (r, t) = e.chunk(RIP, "01.flac", 500, &new01[500..]).unwrap();
    assert!(r.complete);
    v.submit(t.unwrap());
    idle(&v).await;
    assert_eq!(e.state(RIP, "01.flac"), FileState::Verified);
    let p = e.status(RIP, None);
    assert_eq!((p[0].total, p[0].received), (1500, 1500));
}

/// Task 2 からの持ち越しの判断: Resume で要求のファイルの sha256 / size が受信記録のものと違えば、
/// そのファイルのマニフェストを置き換えて空の `.part` から受け取り直す。変わっていないファイルは触らない
#[test]
fn resume_with_changed_file_hash_replaces_manifest_and_resets_part() {
    let e = env();
    let (m, bytes) = fake(RIP, [3000, 2000]);
    e.begin(&m).unwrap();
    e.chunk(RIP, "01.flac", 0, &bytes[0][..1000]).unwrap();
    e.chunk(RIP, "02.flac", 0, &bytes[1]).unwrap();
    assert_eq!(e.state(RIP, "02.flac"), FileState::Complete);

    // 同じマニフェストの begin は何も変えない
    e.begin(&m).unwrap();
    assert_eq!(
        std::fs::metadata(e.part(RIP, "01.flac")).unwrap().len(),
        1000
    );

    // 01（受信中）の sha256 だけ変わる → 01 は 0 から、02 はそのまま
    let mut files = m.files.clone();
    files[0].sha256 = "e".repeat(64);
    let m2 = manifest_of(RIP, FAKE_TOC, files.clone());
    e.begin(&m2).unwrap();
    assert_eq!(std::fs::metadata(e.part(RIP, "01.flac")).unwrap().len(), 0);
    assert_eq!(e.state(RIP, "02.flac"), FileState::Complete);
    assert!(e.fin(RIP, "02.flac").exists());
    let r = read_receipt(&e.inbox, RIP).unwrap().unwrap();
    assert_eq!(r.latest().unwrap().manifest, m2);
    // 古い位置からの継ぎ足しは受け付けない
    assert!(matches!(
        e.chunk(RIP, "01.flac", 1000, &bytes[0][1000..2000]),
        Err(MacRipError::Offset { received: 0 })
    ));

    // 02（揃っている）の大きさが変わる → NN.flac を戻して空の .part、Receiving
    files[1].size = 2100;
    let m3 = manifest_of(RIP, FAKE_TOC, files);
    e.begin(&m3).unwrap();
    assert!(!e.fin(RIP, "02.flac").exists());
    assert_eq!(std::fs::metadata(e.part(RIP, "02.flac")).unwrap().len(), 0);
    assert_eq!(e.state(RIP, "02.flac"), FileState::Receiving);
    let p = e.status(RIP, None);
    assert_eq!((p[1].total, p[1].received), (2100, 0));
}

#[test]
fn other_device_cannot_write_chunks() {
    let e = env();
    let (m, bytes) = fake(RIP, [3000, 2000]);
    e.begin(&m).unwrap();
    e.chunk(RIP, "01.flac", 0, &bytes[0][..1000]).unwrap();
    let seq = read_receipt(&e.inbox, RIP).unwrap().unwrap().seq;

    for (off, data) in [(0usize, &bytes[0][..10]), (1000, &bytes[0][1000..])] {
        let r = e.chunk_by("device-b", RIP, "01.flac", off, data, &|_| false);
        assert!(matches!(r, Err(MacRipError::Owner)), "{r:?}");
    }
    assert_eq!(
        std::fs::read(e.part(RIP, "01.flac")).unwrap(),
        bytes[0][..1000]
    );
    assert_eq!(read_receipt(&e.inbox, RIP).unwrap().unwrap().seq, seq);
    // begin も別の端末は Owner
    let r = begin_with(
        &e.inbox,
        &e.locks,
        &UploadConfig::default(),
        "device-b",
        &BeginRequest {
            manifest: m,
            resend: false,
        },
        &|_| panic!("別の端末の要求で placement を呼ばない"),
        &|_| Ok(false),
        NOW,
        &|| Ok(u64::MAX),
    );
    assert!(matches!(r, Err(MacRipError::Owner)));
}

#[test]
fn begin_refuses_when_inbox_lacks_space() {
    let e = env();
    let (m, bytes) = fake(RIP, [3000, 2000]);
    let req = BeginRequest {
        manifest: m.clone(),
        resend: false,
    };
    let call = |free: u64| {
        begin_with(
            &e.inbox,
            &e.locks,
            &UploadConfig::default(),
            DEV,
            &req,
            &|_| Ok(Placement::Discarded),
            &|_| Ok(false),
            NOW,
            &move || Ok(free),
        )
    };
    // 残り 5000 バイト + 256 MiB に 1 バイト足りない → NoSpace、何も作らない
    assert!(matches!(
        call(5000 + SPACE_MARGIN - 1),
        Err(MacRipError::NoSpace)
    ));
    assert!(read_receipt(&e.inbox, RIP).unwrap().is_none());
    assert!(!e.gen_path(RIP, 1).exists());
    assert_eq!(
        call(5000 + SPACE_MARGIN).unwrap(),
        BeginOutcome::Receiving { generation: 1 }
    );

    // 続き: 残りは受け取り済みを引いた分
    e.chunk(RIP, "01.flac", 0, &bytes[0][..1000]).unwrap();
    e.chunk(RIP, "02.flac", 0, &bytes[1]).unwrap();
    assert!(matches!(
        call(2000 + SPACE_MARGIN - 1),
        Err(MacRipError::NoSpace)
    ));
    assert_eq!(
        call(2000 + SPACE_MARGIN).unwrap(),
        BeginOutcome::Receiving { generation: 1 }
    );

    // 本番の begin は Inbox の空き容量で判定する（一時ディレクトリには足りる）
    let real = begin(
        &e.inbox,
        &e.locks,
        &UploadConfig::default(),
        DEV,
        &req,
        &|_| Ok(Placement::Discarded),
        &|_| Ok(false),
        NOW,
    );
    if e.inbox.free_bytes().unwrap() >= 2000 + SPACE_MARGIN {
        assert_eq!(real.unwrap(), BeginOutcome::Receiving { generation: 1 });
    } else {
        assert!(matches!(real, Err(MacRipError::NoSpace)));
    }
}

#[test]
fn begin_evaluates_placement_inside_lock() {
    let e = env();
    let (m, _) = fake(RIP, [3000, 2000]);
    let req = BeginRequest {
        manifest: m.clone(),
        resend: false,
    };

    // 受信中の世代では閉包を呼ばない
    let called = AtomicBool::new(false);
    let placement_flag = |_: &spindle::import::macrip::Generation| {
        called.store(true, Ordering::SeqCst);
        Ok(Placement::Pending)
    };
    let run =
        |p: &dyn Fn(&spindle::import::macrip::Generation) -> Result<Placement, MacRipError>| {
            begin_with(
                &e.inbox,
                &e.locks,
                &UploadConfig::default(),
                DEV,
                &req,
                p,
                &|_| Ok(false),
                NOW,
                &|| Ok(u64::MAX),
            )
        };
    run(&placement_flag).unwrap();
    run(&placement_flag).unwrap();
    assert!(!called.load(Ordering::SeqCst));

    // 公開済みにする
    with_receipt(&e.inbox, &e.locks, RIP, |cur| {
        let g = cur.as_mut().unwrap().latest_mut().unwrap();
        g.published = Some(Published {
            rel_dir: "CD/Artist - Album".into(),
            published_at: NOW,
            target_confirmed: true,
        });
        Ok(())
    })
    .unwrap();

    // 閉包が呼ばれている間、同じ rip_id の with_receipt は待たされる
    let acquired = Arc::new(AtomicUsize::new(0));
    let handle = Mutex::new(None);
    let inside = |_: &spindle::import::macrip::Generation| {
        let inbox = e.inbox.clone();
        let locks = e.locks.clone();
        let acq = acquired.clone();
        *handle.lock().unwrap() = Some(std::thread::spawn(move || {
            with_receipt(&inbox, &locks, RIP, |_| {
                acq.store(1, Ordering::SeqCst);
                Ok(())
            })
            .unwrap();
        }));
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(acquired.load(Ordering::SeqCst), 0, "鍵の中で呼ばれていない");
        Ok(Placement::Pending)
    };
    assert_eq!(run(&inside).unwrap(), BeginOutcome::Existing);
    handle.lock().unwrap().take().unwrap().join().unwrap();
    assert_eq!(acquired.load(Ordering::SeqCst), 1);
}

#[test]
fn oversized_chunk_is_too_large() {
    let e = env();
    let (m, _) = fake(RIP, [3000, 2000]);
    e.begin(&m).unwrap();
    let big = vec![0u8; SERVER_CHUNK_MAX + 1];
    assert!(matches!(
        e.chunk(RIP, "01.flac", 0, &big),
        Err(MacRipError::TooLarge(_))
    ));
    assert!(!e.part(RIP, "01.flac").exists());
}

#[test]
fn chunk_for_unknown_or_old_generation_is_rejected() {
    let e = env();
    let (m, bytes) = fake(RIP, [3000, 2000]);
    // 受信記録が無い
    assert!(matches!(
        e.chunk(RIP, "01.flac", 0, &bytes[0][..10]),
        Err(MacRipError::Generation)
    ));
    e.begin(&m).unwrap();
    let r = receive_chunk(
        &e.inbox,
        &e.locks,
        DEV,
        RIP,
        2,
        "01.flac",
        0,
        &bytes[0][..10],
        NOW,
        &|_| false,
    );
    assert!(matches!(r, Err(MacRipError::Generation)));
}

// ------------------------------------------------------------------ 照合係の堅牢化（Task 3 のレビュー）

/// 切り替えられる偽の照合: 0 = 通る、1 = 通らない（PcmMd5）、2 = 読み取りの一時的な失敗、3 = panic
fn switch_verify(mode: &Arc<AtomicUsize>) -> VerifyFn {
    let mode = mode.clone();
    Arc::new(move |_, _| match mode.load(Ordering::SeqCst) {
        0 => Ok(()),
        1 => Err(VerifyFailure::PcmMd5),
        2 => Err(VerifyFailure::Io("一時的な読み取りの失敗".into())),
        _ => panic!("照合の panic（試験）"),
    })
}

fn ticket01() -> VerifyTicket {
    VerifyTicket {
        rip_id: RIP.into(),
        generation: 1,
        name: "01.flac".into(),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn transient_read_error_keeps_file_verifying() {
    let e = env();
    let (m, bytes) = fake(RIP, [1000, 2000]);
    e.begin(&m).unwrap();
    let mode = Arc::new(AtomicUsize::new(2));
    let v = e.verifier(switch_verify(&mode));
    let (_, t) = e.chunk(RIP, "01.flac", 0, &bytes[0]).unwrap();
    v.submit(t.unwrap());
    idle(&v).await;
    // 戻さない: Verifying のまま、NN.flac はそのまま
    assert_eq!(e.state(RIP, "01.flac"), FileState::Verifying);
    assert_eq!(
        std::fs::metadata(e.fin(RIP, "01.flac")).unwrap().len(),
        1000
    );
    assert!(!e.part(RIP, "01.flac").exists());
    assert_eq!(v.strikes(&ticket01()), 1);
    let p = e.status(RIP, None);
    assert_eq!(
        (p[0].received, &p[0].verify),
        (1000, &FileVerify::Verifying)
    );

    // 読めるようになれば、次に触れたときの積み直しで Verified
    mode.store(0, Ordering::SeqCst);
    e.status(RIP, Some(&v));
    idle(&v).await;
    assert_eq!(e.state(RIP, "01.flac"), FileState::Verified);
    assert_eq!(v.strikes(&ticket01()), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn repeated_verifier_panic_turns_into_failed() {
    let e = env();
    let (m, bytes) = fake(RIP, [1000, 2000]);
    e.begin(&m).unwrap();
    let mode = Arc::new(AtomicUsize::new(3));
    let v = e.verifier(switch_verify(&mode));
    let (_, t) = e.chunk(RIP, "01.flac", 0, &bytes[0]).unwrap();
    v.submit(t.unwrap());
    idle(&v).await;
    for n in 1..MAX_STRIKES {
        assert_eq!(e.state(RIP, "01.flac"), FileState::Verifying, "{n} 回目");
        assert_eq!(v.strikes(&ticket01()), n);
        e.status(RIP, Some(&v));
        idle(&v).await;
    }
    // MAX_STRIKES 回続いたら、通常の戻しで Failed（Decode）
    let p = e.status(RIP, None);
    let reason = failed_reason(&p[0]);
    assert!(
        reason.contains("デコードできません") && reason.contains("回続けて"),
        "{reason}"
    );
    assert_eq!(p[0].received, 0);
    assert!(!e.fin(RIP, "01.flac").exists());
    assert_eq!(std::fs::metadata(e.part(RIP, "01.flac")).unwrap().len(), 0);
    assert_eq!(v.strikes(&ticket01()), 0);
    // 0 から送り直せる
    let (r, _) = e.chunk(RIP, "01.flac", 0, &bytes[0][..400]).unwrap();
    assert_eq!(r.received, 400);
}

/// 広げた復旧の規則 1: Failed から送り直した最後のチャンクが追記の後・rename の後で止まった
/// → 触れると Complete → Verified
#[tokio::test(flavor = "multi_thread")]
async fn failed_then_resent_chunk_crash_recovers_to_verified() {
    for step in [ChunkStep::AfterAppend, ChunkStep::AfterRename] {
        let e = env();
        let (m, bytes) = fake(RIP, [1000, 2000]);
        e.begin(&m).unwrap();
        let mode = Arc::new(AtomicUsize::new(1));
        let v = e.verifier(switch_verify(&mode));
        let (_, t) = e.chunk(RIP, "01.flac", 0, &bytes[0]).unwrap();
        v.submit(t.unwrap());
        idle(&v).await;
        assert!(matches!(e.state(RIP, "01.flac"), FileState::Failed { .. }));

        // 1 チャンク（= 最後のチャンク）で送り直し、途中で止まる → 状態は Failed のまま
        mode.store(0, Ordering::SeqCst);
        let r = e.chunk_by(DEV, RIP, "01.flac", 0, &bytes[0], &|s| s == step);
        assert!(r.is_err(), "{step:?}");
        assert!(
            matches!(e.state(RIP, "01.flac"), FileState::Failed { .. }),
            "{step:?}"
        );

        let p = e.status(RIP, Some(&v));
        assert_eq!(
            (p[0].received, &p[0].verify),
            (1000, &FileVerify::Pending),
            "{step:?}"
        );
        assert!(e.fin(RIP, "01.flac").exists());
        idle(&v).await;
        assert_eq!(e.state(RIP, "01.flac"), FileState::Verified, "{step:?}");
    }
}

/// 広げた復旧の規則 2: Verified なのに NN.flac が無い → 揃った .part なら照合し直し、
/// 無い・足りない .part なら Receiving
#[tokio::test(flavor = "multi_thread")]
async fn verified_without_final_file_is_reverified_or_received_again() {
    for case in ["full_part", "missing", "partial_part"] {
        let e = env();
        let (m, bytes) = fake(RIP, [1000, 2000]);
        e.begin(&m).unwrap();
        let v = e.verifier(ok_verify());
        let (_, t) = e.chunk(RIP, "01.flac", 0, &bytes[0]).unwrap();
        v.submit(t.unwrap());
        idle(&v).await;
        assert_eq!(e.state(RIP, "01.flac"), FileState::Verified);

        match case {
            "full_part" => std::fs::rename(e.fin(RIP, "01.flac"), e.part(RIP, "01.flac")).unwrap(),
            "missing" => std::fs::remove_file(e.fin(RIP, "01.flac")).unwrap(),
            _ => {
                std::fs::remove_file(e.fin(RIP, "01.flac")).unwrap();
                std::fs::write(e.part(RIP, "01.flac"), &bytes[0][..300]).unwrap();
            }
        }
        // 公開の検査も復旧を通してから答える（照合係には積まないので、ここでは決まって NotComplete）
        assert!(matches!(
            e.publish_check(RIP),
            Err(MacRipError::NotComplete)
        ));
        let p = e.status(RIP, Some(&v));
        match case {
            "full_part" => {
                assert_eq!((p[0].received, &p[0].verify), (1000, &FileVerify::Pending));
                idle(&v).await;
                assert_eq!(e.state(RIP, "01.flac"), FileState::Verified);
                assert!(e.fin(RIP, "01.flac").exists());
            }
            "missing" => {
                assert_eq!((p[0].received, &p[0].verify), (0, &FileVerify::Pending));
                assert_eq!(e.state(RIP, "01.flac"), FileState::Receiving);
            }
            _ => {
                assert_eq!((p[0].received, &p[0].verify), (300, &FileVerify::Pending));
                assert_eq!(e.state(RIP, "01.flac"), FileState::Receiving);
                let (r, t) = e.chunk(RIP, "01.flac", 300, &bytes[0][300..]).unwrap();
                assert!(r.complete && t.is_some());
            }
        }
    }
}

/// 続けて完了しなかった照合の 3 回目が、begin での差し替えの後で終わっても、差し替えた新しいファイル
/// （Complete）を照合の失敗にしない（戻しは試行と同じマニフェストのエントリにだけ当てる）
#[tokio::test(flavor = "multi_thread")]
async fn third_aborted_attempt_does_not_fail_replaced_file() {
    let e = env();
    let (m, bytes) = fake(RIP, [1000, 2000]);
    e.begin(&m).unwrap();
    let gate = Arc::new(Gate::default());
    let calls = Arc::new(AtomicUsize::new(0));
    let verify: VerifyFn = {
        let gate = gate.clone();
        let calls = calls.clone();
        Arc::new(move |_, _| {
            let n = calls.fetch_add(1, Ordering::SeqCst) + 1;
            match n {
                1 | 2 => Err(VerifyFailure::Io("一時的な読み取りの失敗".into())),
                3 => {
                    // 3 回目は試験が開けるまで止まり、開いたら I/O の失敗で終わる
                    {
                        let mut s = gate.started.lock().unwrap();
                        *s += 1;
                        gate.started_cv.notify_all();
                    }
                    let mut open = gate.open.lock().unwrap();
                    while !*open {
                        open = gate
                            .opened
                            .wait_timeout(open, Duration::from_millis(100))
                            .unwrap()
                            .0;
                    }
                    Err(VerifyFailure::Io("一時的な読み取りの失敗".into()))
                }
                _ => Ok(()),
            }
        })
    };
    let v = e.verifier(verify);
    let (_, t) = e.chunk(RIP, "01.flac", 0, &bytes[0]).unwrap();
    v.submit(t.unwrap());
    idle(&v).await;
    e.status(RIP, Some(&v));
    idle(&v).await;
    assert_eq!(v.strikes(&ticket01()), MAX_STRIKES - 1);
    e.status(RIP, Some(&v));
    let g = gate.clone();
    tokio::task::spawn_blocking(move || g.wait_started(1))
        .await
        .unwrap();

    // 3 回目の照合の間に、Mac がエンコードし直したファイルで begin → 送り終えて Complete
    let new01 = noise(1500, 11);
    let mut files = m.files.clone();
    files[0].size = 1500;
    files[0].sha256 = sha256(&new01);
    let m2 = manifest_of(RIP, FAKE_TOC, files);
    e.begin(&m2).unwrap();
    let (r, t) = e.chunk(RIP, "01.flac", 0, &new01).unwrap();
    assert!(r.complete);
    assert_eq!(e.state(RIP, "01.flac"), FileState::Complete);
    v.submit(t.unwrap());

    // 古い 3 回目が I/O の失敗で終わる → 新しいファイルは戻されず、続けて照合されて Verified
    gate.release();
    idle(&v).await;
    assert_eq!(e.state(RIP, "01.flac"), FileState::Verified);
    assert_eq!(std::fs::read(e.fin(RIP, "01.flac")).unwrap(), new01);
    assert_eq!(v.strikes(&ticket01()), 0);
    assert_eq!(calls.load(Ordering::SeqCst), 4);
}

#[test]
fn begin_first_generation_refused_when_library_has_all_audio() {
    let e = env();
    let (m, _) = fake(RIP, [1000, 1500]);
    let asked = AtomicUsize::new(0);
    let call = |resend: bool, has: bool| {
        begin_with(
            &e.inbox,
            &e.locks,
            &UploadConfig::default(),
            DEV,
            &BeginRequest {
                manifest: m.clone(),
                resend,
            },
            &|_| panic!("公開済みの世代が無いので placement を呼ばない"),
            &|got: &RipManifest| {
                asked.fetch_add(1, Ordering::SeqCst);
                assert_eq!(got.content_sha256, m.content_sha256);
                Ok(has)
            },
            NOW,
            &|| Ok(u64::MAX),
        )
    };
    // 受信記録が無い: Library に揃っていれば resend を問わず LibraryHasAudio、何も作らない
    for resend in [false, true] {
        assert!(matches!(
            call(resend, true),
            Err(MacRipError::LibraryHasAudio)
        ));
        assert!(read_receipt(&e.inbox, RIP).unwrap().is_none());
    }
    // 世代の無い受信記録（作りかけ）も同じ
    with_receipt(&e.inbox, &e.locks, RIP, |cur| {
        *cur = Some(spindle::import::macrip::Receipt {
            version: spindle::import::macrip::RECEIPT_VERSION,
            rip_id: RIP.into(),
            device_uuid: DEV.into(),
            content_sha256: m.content_sha256.clone(),
            created_at: NOW,
            updated_at: NOW,
            generations: Vec::new(),
            gone_at: None,
            seq: 0,
        });
        Ok(())
    })
    .unwrap();
    assert!(matches!(
        call(false, true),
        Err(MacRipError::LibraryHasAudio)
    ));
    assert!(read_receipt(&e.inbox, RIP)
        .unwrap()
        .unwrap()
        .generations
        .is_empty());
    // 揃っていなければ世代 1 を作る。受信中の世代の続きでは Library を見ない
    assert_eq!(
        call(false, false).unwrap(),
        BeginOutcome::Receiving { generation: 1 }
    );
    let n = asked.load(Ordering::SeqCst);
    assert_eq!(
        call(false, true).unwrap(),
        BeginOutcome::Receiving { generation: 1 }
    );
    assert_eq!(asked.load(Ordering::SeqCst), n);
}
