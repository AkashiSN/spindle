//! ディスクなしの再照合（設計 §2）。盤を抜いた後でも、保存した FLAC をデコードした PCM を
//! ドライブの代わりに [`rip_core`] へ流し、照会（AccurateRip・CTDB）・照合・CTDB 修復を吸い出しと同じ
//! コードで通し直す。
//!
//! ```text
//! Done の盤だけ（それ以外は NotDone）
//! rip_core（読み手 = StagedPcmReader、ドライブ = OfflineDrive、オフセット = Samples(0)・吸い直し 0）
//! 修復なし・オフセット検出なし: a<N+1>/ に a<N>/ の FLAC を hard link し、記録を直した同梱ファイルと
//!   サイドカーを書いて確定（rip_id・tracks は同じ。結論だけ変わる）→ Updated / Unchanged
//! 修復あり・オフセット検出あり: 返った PCM で a<N+1>/ を作り直して確定（中身が変わったので rip_id を
//!   振り直す）→ Repaired
//! どちらも確定は StagingStore::commit_generation の 1 回だけ。a<N>/ は消さない
//! ```
//!
//! 音声が同じで、今の記録に結果がある照会が今回は失敗したときは確定しない（`LookupFailed`。通信が
//! 落ちただけで照合 OK の盤を「未照合」に落とさない）。記録の `encoder` は、作り直したときは実際の
//! エンコードの設定、hard link のときは元のまま。
//!
//! 盤の状態（`Done`）は変えない。失敗したら作業用の `tmp/` を消し、確定しなかった世代を外すだけで、
//! 前の世代のまま残る

use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::Serialize;
use spindle_cd::device::{DiscIds, Drive, DriveError, DriveState};
use spindle_cd::encode::ENCODE_TIMEOUT;
use spindle_cd::offset::DriveOffset;
use spindle_cd::process::{ExternalCommand, PathStyle, ProcessError};
use spindle_cd::rip::{
    rip_core, DiscReader, OffsetMethod, OffsetStore, OffsetStoreError, ProgressFn, RipError,
    RipLookup, RipOutcome, RipProgress,
};
use spindle_cd::riplog::{LookupKind, OffsetSource, RipReport, TrackRead};
use spindle_cd::sidecar::{RipSidecar, SIDECAR_NAME};
use spindle_cd::temp::TempGuard;
use spindle_cd::time::now_epoch;
use spindle_cd::toc::Toc;
use spindle_cd::verdict::{disc_verdict, VerdictSummary};
use spindle_cd::BoxFuture;
use tokio_util::sync::CancellationToken;

use super::events::LocalEvent;
use super::pipeline::{
    assemble_generation_with, blocking, write_companions, PipelineEnv, PipelineError,
    ProgressThrottle,
};
use super::store::{new_rip_id, CommitStep, DiscId, RipState};
use crate::Error;

/// 何も覚えていない・何も覚えないオフセットの置き場（再照合は `Samples(0)` の手動なので、rip_core は
/// 読みも学習もしない。万一呼ばれても学習値を書き換えない）
struct NoOffsets;

impl OffsetStore for NoOffsets {
    fn learned<'a>(
        &'a self,
        _drive_model: &'a str,
    ) -> BoxFuture<'a, Result<Option<i32>, OffsetStoreError>> {
        Box::pin(async { Ok(None) })
    }
    fn learn<'a>(
        &'a self,
        _drive_model: &'a str,
        _offset: i32,
        _method: OffsetMethod,
        _confidence: u32,
    ) -> BoxFuture<'a, Result<(), OffsetStoreError>> {
        Box::pin(async { Ok(()) })
    }
}

/// 照会のどれかが失敗した結果で、今の記録の照合を上書きしてしまうか（音声が同じとき）。今の記録に
/// 結果がある手法が、今回は照会に失敗した（結果が無い・照会の失敗に載った）なら true
fn lost_lookup(current: &RipReport, fresh: &RipReport) -> bool {
    let failed = |kind: LookupKind| fresh.lookup_failures.iter().any(|f| f.kind == kind);
    (current.ctdb.is_some() && (fresh.ctdb.is_none() || failed(LookupKind::Ctdb)))
        || (current.accuraterip.is_some()
            && (fresh.accuraterip.is_none() || failed(LookupKind::Accuraterip)))
}

/// 盤の代わりのドライブ（保存した TOC と型番を返すだけ。排出は何もしない）
pub struct OfflineDrive {
    pub toc: Toc,
    pub model: Option<String>,
}

impl Drive for OfflineDrive {
    fn status(&self) -> Result<DriveState, DriveError> {
        Ok(DriveState::DiscOk)
    }
    fn read_toc(&self) -> Result<Toc, DriveError> {
        Ok(self.toc.clone())
    }
    fn read_ids(&self, _toc: &Toc) -> Result<DiscIds, DriveError> {
        Ok(DiscIds::default())
    }
    fn eject(&self) -> Result<(), DriveError> {
        Ok(())
    }
    fn model(&self) -> Result<Option<String>, DriveError> {
        Ok(self.model.clone())
    }
}

/// 保存した FLAC（音声トラック順）をデコードして、盤を吸ったのと同じ raw PCM（16 bit LE・2ch）を書く読み手
pub struct StagedPcmReader {
    /// `flac` の実行ファイル
    pub flac: PathBuf,
    /// 音声トラック順の FLAC
    pub files: Vec<PathBuf>,
}

impl StagedPcmReader {
    async fn read_all(
        &self,
        toc: &Toc,
        out: &Path,
        progress: &(dyn Fn(u64, u64) + Send + Sync),
        token: &CancellationToken,
    ) -> Result<Vec<TrackRead>, RipError> {
        let layout = toc.track_layout()?;
        if self.files.len() != layout.track_count() {
            return Err(RipError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!(
                    "保存した FLAC の数（{}）が TOC の音声トラックの数（{}）と合いません",
                    self.files.len(),
                    layout.track_count()
                ),
            )));
        }
        let total_bytes = layout.total_samples() * 4;
        let total_sectors = layout.total_samples() / SECTOR_SAMPLES;
        let dir = out
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."));
        {
            let out = out.to_path_buf();
            on_blocking(move || std::fs::File::create(&out).map(drop)).await?;
        }
        let mut done = 0u64;
        for (i, file) in self.files.iter().enumerate() {
            if token.is_cancelled() {
                return Err(RipError::Cancelled);
            }
            let guard = TempGuard::new(dir.join(format!("recheck-decode-{i:02}.raw")));
            match std::fs::remove_file(guard.path()) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
            ExternalCommand::new(&self.flac)
                .path_style(PathStyle::DoubleDash)
                .args([
                    "-d",
                    "--force-raw-format",
                    "--endian=little",
                    "--sign=signed",
                ])
                .arg("-o")
                .arg(guard.path())
                .path_arg(file)
                .timeout(ENCODE_TIMEOUT)
                .run(token)
                .await
                .map_err(|e| match e {
                    ProcessError::Cancelled => RipError::Cancelled,
                    other => RipError::Process(other),
                })?;
            let (part, dst) = (guard.path().to_path_buf(), out.to_path_buf());
            done += on_blocking(move || {
                let mut w = std::fs::OpenOptions::new().append(true).open(&dst)?;
                let n = std::io::copy(&mut std::fs::File::open(&part)?, &mut w)?;
                w.sync_all()?;
                Ok(n)
            })
            .await?;
            drop(guard);
            progress(
                (done / 4 / SECTOR_SAMPLES).min(total_sectors),
                total_sectors,
            );
        }
        if done != total_bytes {
            return Err(RipError::Length {
                expected: total_bytes,
                actual: done,
            });
        }
        Ok(vec![TrackRead::default(); self.files.len()])
    }
}

/// 同期のファイル操作を blocking のスレッドで回す（読み手の誤りの型で返す）
async fn on_blocking<T: Send + 'static>(
    f: impl FnOnce() -> std::io::Result<T> + Send + 'static,
) -> std::io::Result<T> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| std::io::Error::other(format!("ファイル操作のタスクが異常終了: {e}")))?
}

/// 1 セクタのサンプル数
const SECTOR_SAMPLES: u64 = 588;

impl DiscReader for StagedPcmReader {
    fn read<'a>(
        &'a self,
        toc: &'a Toc,
        out: &'a Path,
        progress: &'a (dyn Fn(u64, u64) + Send + Sync),
        token: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<Vec<TrackRead>, RipError>> {
        Box::pin(self.read_all(toc, out, progress, token))
    }
}

/// 元の吸い出しの記録に再照合の結果を重ねる。読み取りの事実（ドライブ・試行・読み取り統計など）は
/// 元のまま、照合の結果（CRC・照会・照会の失敗・終了時刻）は新しい方。再照合でずれを見つけたら
/// （新しい方が `Detected`）、適用済みのオフセットに足す
pub fn merge_recheck(original: &RipReport, fresh: RipReport) -> RipReport {
    let (read_offset, offset_source) = if fresh.offset_source == OffsetSource::Detected {
        (
            original.read_offset.saturating_add(fresh.read_offset),
            OffsetSource::Detected,
        )
    } else {
        (original.read_offset, original.offset_source)
    };
    RipReport {
        drive: original.drive.clone(),
        device: original.device.clone(),
        read_offset,
        offset_source,
        started_at: original.started_at,
        finished_at: fresh.finished_at,
        attempts: original.attempts,
        attempt_slips: original.attempt_slips.clone(),
        encoder: original.encoder.clone(),
        reads: original.reads.clone(),
        crcs: fresh.crcs,
        ctdb: fresh.ctdb,
        accuraterip: fresh.accuraterip,
        repaired_words: fresh.repaired_words.or(original.repaired_words),
        origin: original.origin.clone(),
        lookup_failures: fresh.lookup_failures,
    }
}

/// 再照合の結果
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum RecheckOutcome {
    /// 音声は同じで、結論も前と同じ
    Unchanged(VerdictSummary),
    /// 音声は同じで、結論が変わった
    Updated(VerdictSummary),
    /// CTDB で直した・ずれを当てたので FLAC を作り直した（rip_id は新しい値）
    Repaired {
        verdict: VerdictSummary,
        rip_id: String,
    },
}

/// 再照合の障害注入点（本番は `&|_| false`）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecheckStep {
    /// 作り直す世代に最初の FLAC を置いた直後
    AfterFirstFlac,
    /// 確定（`commit_generation`）の中
    Commit(CommitStep),
}

/// 障害注入の答えを先に引いておいたもの（`fault` を await の向こうへ持ち越さない）
#[derive(Clone, Copy, Default)]
struct Faults {
    after_first_flac: bool,
    after_assemble: bool,
    before_commit: bool,
    after_commit: bool,
}

impl Faults {
    fn of(fault: &dyn Fn(RecheckStep) -> bool) -> Self {
        Self {
            after_first_flac: fault(RecheckStep::AfterFirstFlac),
            after_assemble: fault(RecheckStep::Commit(CommitStep::AfterAssemble)),
            before_commit: fault(RecheckStep::Commit(CommitStep::BeforeCommit)),
            after_commit: fault(RecheckStep::Commit(CommitStep::AfterCommit)),
        }
    }

    fn commit(&self, step: CommitStep) -> bool {
        match step {
            CommitStep::AfterAssemble => self.after_assemble,
            CommitStep::BeforeCommit => self.before_commit,
            CommitStep::AfterCommit => self.after_commit,
        }
    }
}

/// 取り込み済みの盤を、盤なしで照合し直す（モジュールの説明を見よ）
pub async fn recheck(
    env: &PipelineEnv,
    lookup: Arc<dyn RipLookup>,
    id: &DiscId,
    token: CancellationToken,
) -> Result<RecheckOutcome, PipelineError> {
    recheck_with(env, lookup, id, token, &|_| false).await
}

/// [`recheck`] に障害注入点をつけたもの。`fault` は呼び出しの時点で各点について 1 回ずつ引く
pub fn recheck_with<'a>(
    env: &'a PipelineEnv,
    lookup: Arc<dyn RipLookup>,
    id: &'a DiscId,
    token: CancellationToken,
    fault: &dyn Fn(RecheckStep) -> bool,
) -> impl Future<Output = Result<RecheckOutcome, PipelineError>> + Send + 'a {
    let faults = Faults::of(fault);
    async move {
        let res = run(env, lookup, id, &token, faults).await;
        match &res {
            Ok(_) | Err(PipelineError::NotDone) => {}
            // 障害注入はプロセスが落ちたのと同じに扱う（後始末は次の起動の recover）
            Err(PipelineError::Store(Error::Crash(_))) => {}
            Err(e) => {
                eprintln!("盤 {id} の再照合が終わりませんでした: {e}");
                cleanup(env, id).await;
            }
        }
        res
    }
}

async fn run(
    env: &PipelineEnv,
    lookup: Arc<dyn RipLookup>,
    id: &DiscId,
    token: &CancellationToken,
    faults: Faults,
) -> Result<RecheckOutcome, PipelineError> {
    let record = {
        let (store, id) = (Arc::clone(&env.store), id.clone());
        blocking(move || Ok(store.load(&id)?)).await?
    };
    if record.state != RipState::Done || record.artifacts == 0 {
        return Err(PipelineError::NotDone);
    }
    let toc = Toc::parse(&record.toc)
        .map_err(|e| Error::State(format!("盤 {id} の TOC を読めません: {e}")))?;
    let current = env.store.artifact_dir(id, record.artifacts);
    let original = {
        let path = current.join(SIDECAR_NAME);
        blocking(move || {
            let bytes = std::fs::read(&path)?;
            let side: RipSidecar = serde_json::from_slice(&bytes)
                .map_err(|e| Error::State(format!("{} が壊れています: {e}", path.display())))?;
            Ok(side.rip.report)
        })
        .await?
    };
    let files: Vec<PathBuf> = record
        .tracks
        .iter()
        .map(|t| current.join(&t.name))
        .collect();
    let mut core = env.core_env(
        id,
        Arc::new(StagedPcmReader {
            flac: env.flac.clone(),
            files,
        }),
        Arc::new(OfflineDrive {
            toc: toc.clone(),
            model: original
                .drive
                .clone()
                .or_else(|| record.drive_model.clone()),
        }),
        lookup,
        // Samples(0)（手動）なので読みも学習もしない
        Arc::new(NoOffsets),
        PathBuf::from(&original.device),
    );
    // 保存した FLAC はオフセットを適用済み。手動の 0 なので学習も表の参照もしない
    core.drive_offset = DriveOffset::Samples(0);
    core.retries = 0;

    let disc_no = {
        let (store, id) = (Arc::clone(&env.store), id.clone());
        blocking(move || Ok(store.load_draft(&id)?.metadata.disc_no)).await?
    };
    let (events, disc) = (env.events.clone(), id.clone());
    let throttle = ProgressThrottle::default();
    let progress: ProgressFn = Arc::new(move |p: RipProgress| {
        if throttle.due(&p) {
            events.send(LocalEvent::Progress {
                disc: disc.clone(),
                progress: p,
            })
        }
    });
    let RipOutcome { pcm, report: fresh } =
        rip_core(&core, &toc, disc_no, progress, token.clone()).await?;
    // 直した・ずれを当てた PCM は保存した FLAC と違う（照合した音声で作り直す）
    let changed = fresh.repaired_words.is_some() || fresh.offset_source == OffsetSource::Detected;
    // 音声が同じなのに照会が落ちた: 照合できていた盤を「未照合」で上書きしない（今の世代のまま）
    if !changed && lost_lookup(&original, &fresh) {
        return Err(PipelineError::LookupFailed);
    }
    // 作り直すときは今回のエンコードの設定（hard link のときは元のまま）
    let encoder = changed.then(|| fresh.encoder.clone());
    let mut report = merge_recheck(&original, fresh);
    if let Some(encoder) = encoder {
        report.encoder = encoder;
    }
    let verdict = disc_verdict(&toc, &report);

    let (g, dir) = {
        let (store, r) = (Arc::clone(&env.store), record.clone());
        blocking(move || Ok(store.begin_generation(&r)?)).await?
    };
    let draft = {
        let (store, id) = (Arc::clone(&env.store), id.clone());
        blocking(move || Ok(store.load_draft(&id)?)).await?
    };
    let mut next = record.clone();
    if changed {
        next.tracks = assemble_generation_with(
            env,
            id,
            g,
            pcm.path(),
            &toc,
            &report,
            &draft,
            token,
            faults.after_first_flac,
        )
        .await?;
        next.rip_id = new_rip_id()?;
    } else {
        let (src, dst, names) = (
            current.clone(),
            dir.clone(),
            record
                .tracks
                .iter()
                .map(|t| t.name.clone())
                .collect::<Vec<_>>(),
        );
        blocking(move || {
            for name in names {
                std::fs::hard_link(src.join(&name), dst.join(&name))?;
            }
            Ok(())
        })
        .await?;
        write_companions(env, id, &dir, &toc, &report, &draft).await?;
    }
    drop(pcm);
    if token.is_cancelled() {
        return Err(PipelineError::Cancelled);
    }
    next.verdict = Some(verdict.clone());
    next.state = RipState::Done;
    next.error = None;
    next.updated_at = now_epoch();
    let store = Arc::clone(&env.store);
    let (next, store) = blocking(move || {
        store.commit_generation(&mut next, g, &|s| faults.commit(s))?;
        Ok((next, store))
    })
    .await?;
    let tmp_id = id.clone();
    if let Err(e) = blocking(move || Ok(store.clear_tmp(&tmp_id)?)).await {
        eprintln!("警告: 盤 {id} の作業用ファイルを消せません（{e}）");
    }
    Ok(if changed {
        RecheckOutcome::Repaired {
            verdict,
            rip_id: next.rip_id,
        }
    } else if record.verdict.as_ref() == Some(&verdict) {
        RecheckOutcome::Unchanged(verdict)
    } else {
        RecheckOutcome::Updated(verdict)
    })
}

/// 失敗・取り消しの後始末: tmp/ を消し、確定していない世代を外す（盤の状態は Done のまま）
async fn cleanup(env: &PipelineEnv, id: &DiscId) {
    let (store, id_c) = (Arc::clone(&env.store), id.clone());
    let res = blocking(move || {
        if let Err(e) = store.clear_tmp(&id_c) {
            eprintln!("警告: 盤 {id_c} の作業用ファイルを消せません（{e}）");
        }
        if let Err(e) = store.abandon_uncommitted(&id_c) {
            eprintln!("警告: 盤 {id_c} の確定していない成果物を外せません（{e}）");
        }
        Ok(())
    })
    .await;
    if let Err(e) = res {
        eprintln!("警告: 盤 {id} の再照合の後始末に失敗しました（{e}）");
    }
}
