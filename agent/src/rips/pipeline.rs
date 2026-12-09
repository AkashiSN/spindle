//! 1 枚の取り込みのパイプライン。品質の中核はサーバと同じ [`rip_core`]（D-120）で、エンコードも
//! サーバと同じ引数列（[`encode_raw_track`]）と STREAMINFO の MD5 照合で通す。
//!
//! ```text
//! disc.json を Reading → rip_core（読み取り・照合・吸い直し・修復）→ Encoding
//!   → a<N>/ に NN.flac・rip.log・disc.cue・disc.toc・spindle-inbox.json（assemble_generation）
//!   → commit_generation（tracks・verdict・state = Done を 1 回の書き込みで）→ tmp/ を消す
//! 失敗・取り消し: disc.json を Failed / Cancelled（error に文）にし、tmp/ を消し、確定していない
//!   a<N>/ を外す（消さない）
//! ```
//!
//! 同梱ファイルの名前はステージングでは常に `rip.log` / `disc.cue` / `disc.toc`。ステージングは内部の
//! 置き場で、`disc_no` は取り込みの後にも変わりうる。サーバへ送るときの名前は計画 5 が
//! `companion_names` で描き直す（D-123）。FLAC にタグは書かない（サーバが公開のときに書く）

use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use agent_proto::RipSettings;
use spindle_cd::device::Drive;
use spindle_cd::encode::{
    encode_raw_track, pcm_md5s, track_file_names, verify_streaminfo_md5, EncodeError, RawEncode,
};
use spindle_cd::offset::DriveOffset;
use spindle_cd::rip::{
    rip_core, DiscReader, OffsetStore, ProgressFn, RipCoreEnv, RipCoreError, RipLookup, RipOutcome,
    RipPhase, RipProgress,
};
use spindle_cd::riplog::{render_cue, render_log, render_toc, RipOrigin, RipReport};
use spindle_cd::sidecar::{RipEntry, RipSidecar, SIDECAR_NAME, SIDECAR_VERSION};
use spindle_cd::temp::TempGuard;
use spindle_cd::time::now_epoch;
use spindle_cd::toc::Toc;
use spindle_cd::verdict::disc_verdict;
use spindle_cd::verify::track_state;
use tokio_util::sync::CancellationToken;

use super::events::{summary_of, EventBus, LocalEvent};
use super::settings::RipSettingsStore;
use super::store::{DiscId, DiscRecord, DraftFile, RipState, StagingStore, TrackFile};
use crate::{Error, Result};

/// ステージングの同梱ファイルの名前（disc_no に依らず固定。D-123）
pub const LOG_NAME: &str = "rip.log";
pub const CUE_NAME: &str = "disc.cue";
pub const TOC_NAME: &str = "disc.toc";

#[derive(Debug, thiserror::Error)]
pub enum PipelineError {
    #[error("{}", core_message(.0))]
    Core(RipCoreError),
    #[error("FLAC にできません: {0}")]
    Encode(EncodeError),
    #[error("ステージングを扱えません: {0}")]
    Store(Error),
    #[error("取り込みが終わっていない盤です")]
    NotDone,
    /// 再照合で照会に失敗した（今の照合の結果を上書きしない）
    #[error("照会に失敗したため照合し直せませんでした。回線を確かめてもう一度押してください")]
    LookupFailed,
    #[error("取り込みを取り消しました")]
    Cancelled,
    /// 取り込み済み（`Done` か成果物がある）の盤を吸い直そうとした。取り込み直しはいつも新しい盤として作る
    #[error("この盤は取り込み済みです。取り込み直すときは新しい盤として作ってください")]
    AlreadyRipped,
}

fn core_message(e: &RipCoreError) -> String {
    match e {
        RipCoreError::DiscChanged { .. } => "ドライブの盤が取り込みを始めた盤と違います".into(),
        other => format!("吸い出しに失敗しました: {}", spindle_cd::error_chain(other)),
    }
}

impl From<RipCoreError> for PipelineError {
    fn from(e: RipCoreError) -> Self {
        match e {
            RipCoreError::Cancelled => PipelineError::Cancelled,
            RipCoreError::Read(spindle_cd::rip::RipError::Cancelled) => PipelineError::Cancelled,
            other => PipelineError::Core(other),
        }
    }
}

impl From<EncodeError> for PipelineError {
    fn from(e: EncodeError) -> Self {
        match e {
            EncodeError::Cancelled => PipelineError::Cancelled,
            other => PipelineError::Encode(other),
        }
    }
}

impl From<Error> for PipelineError {
    fn from(e: Error) -> Self {
        PipelineError::Store(e)
    }
}

impl From<std::io::Error> for PipelineError {
    fn from(e: std::io::Error) -> Self {
        PipelineError::Store(Error::Io(e))
    }
}

/// 1 回の取り込みの環境（設定は吸い出しのたびに [`PipelineParts::env`] で読み直す）
pub struct PipelineEnv {
    pub store: Arc<StagingStore>,
    /// `flac` の実行ファイル
    pub flac: PathBuf,
    pub settings: RipSettings,
    /// rip.log・サイドカーに書く Mac の名前
    pub host: String,
    pub events: EventBus,
}

/// [`PipelineEnv`] の材料（長く持つもの）
pub struct PipelineParts {
    pub store: Arc<StagingStore>,
    pub flac: PathBuf,
    pub settings: Arc<RipSettingsStore>,
    pub host: String,
    pub events: EventBus,
}

impl PipelineParts {
    /// 設定を読み直して環境を作る（吸い出しのたびに呼ぶ）
    pub fn env(&self) -> Result<PipelineEnv> {
        Ok(PipelineEnv {
            store: Arc::clone(&self.store),
            flac: self.flac.clone(),
            settings: self.settings.load()?.settings,
            host: self.host.clone(),
            events: self.events.clone(),
        })
    }
}

impl PipelineEnv {
    /// サーバ（`cd::rip::rip_disc`）と同じ値で吸い出しの中核の環境を作る
    pub fn core_env(
        &self,
        id: &DiscId,
        reader: Arc<dyn DiscReader>,
        drive: Arc<dyn Drive>,
        lookup: Arc<dyn RipLookup>,
        offsets: Arc<dyn OffsetStore>,
        device: PathBuf,
    ) -> RipCoreEnv {
        RipCoreEnv {
            reader,
            lookup,
            drive,
            offsets,
            drive_offset: DriveOffset::Auto,
            retries: self.settings.retry_on_mismatch,
            device,
            tmp_dir: self.store.tmp_dir(id),
            encoder_label: format!("flac -{} --verify", self.settings.flac_compression.min(8)),
        }
    }
}

/// 同じ相の中で進捗を流す最短の間隔（サーバの `jobs::handlers::rip` と同じ。読み取りはセクタごとに来る）
const PROGRESS_INTERVAL: Duration = Duration::from_millis(250);

/// 進捗の間引き（サーバと同じ規則）: 相か回が替わったとき・間隔が空いたとき・終わり（done >= total）は流す
#[derive(Default)]
pub(crate) struct ProgressThrottle {
    last: Mutex<Option<(RipPhase, u32, Instant)>>,
}

impl ProgressThrottle {
    pub(crate) fn due(&self, p: &RipProgress) -> bool {
        let mut last = self.last.lock().unwrap_or_else(PoisonError::into_inner);
        let finished = p.total > 0 && p.done >= p.total;
        let due = match &*last {
            Some((phase, attempt, at)) => {
                *phase != p.phase || *attempt != p.attempt || at.elapsed() >= PROGRESS_INTERVAL
            }
            None => true,
        };
        if due || finished {
            *last = Some((p.phase, p.attempt, Instant::now()));
        }
        due || finished
    }
}

/// 同期のファイル操作を blocking のスレッドで回す
pub(crate) async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> std::result::Result<T, PipelineError> + Send + 'static,
) -> std::result::Result<T, PipelineError> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| std::io::Error::other(format!("ファイル操作のタスクが異常終了: {e}")))?
}

fn hex(b: &[u8; 16]) -> String {
    b.iter().map(|v| format!("{v:02x}")).collect()
}

/// 新しい世代 `a<generation>/`（[`StagingStore::begin_generation`] で作った空のディレクトリ）に
/// FLAC（エンコード・STREAMINFO の MD5 の照合・Encode の進捗）・rip.log・disc.cue・disc.toc・
/// spindle-inbox.json を書く。確定（commit_generation）は呼び出し側
#[allow(clippy::too_many_arguments)]
pub async fn assemble_generation(
    env: &PipelineEnv,
    id: &DiscId,
    generation: u32,
    pcm: &Path,
    toc: &Toc,
    report: &RipReport,
    draft: &DraftFile,
    token: &CancellationToken,
) -> std::result::Result<Vec<TrackFile>, PipelineError> {
    assemble_generation_with(env, id, generation, pcm, toc, report, draft, token, false).await
}

/// [`assemble_generation`] の本体。`crash_after_first_flac` は障害注入（最初の FLAC を世代に置いた
/// 直後に `Error::Crash` で止める。本番は false）
#[allow(clippy::too_many_arguments)]
pub(crate) async fn assemble_generation_with(
    env: &PipelineEnv,
    id: &DiscId,
    generation: u32,
    pcm: &Path,
    toc: &Toc,
    report: &RipReport,
    draft: &DraftFile,
    token: &CancellationToken,
    crash_after_first_flac: bool,
) -> std::result::Result<Vec<TrackFile>, PipelineError> {
    let dir = env.store.artifact_dir(id, generation);
    let tmp = env.store.tmp_dir(id);
    let layout = toc
        .track_layout()
        .map_err(|e| std::io::Error::new(ErrorKind::InvalidData, e.to_string()))?;
    let md5s = {
        let (pcm, layout) = (pcm.to_path_buf(), layout.clone());
        blocking(move || Ok(pcm_md5s(&pcm, &layout)?)).await?
    };
    let files = track_file_names(toc);
    let numbers: Vec<u8> = toc.audio_tracks().map(|t| t.number).collect();
    let (disc_no, attempt) = (draft.metadata.disc_no, report.attempts);
    let total = files.len() as u64;
    std::fs::create_dir_all(&tmp)?;
    env.events.send(LocalEvent::Progress {
        disc: id.clone(),
        progress: RipProgress {
            phase: RipPhase::Encode,
            attempt,
            disc_no,
            track_no: numbers.first().copied(),
            done: 0,
            total,
        },
    });

    let mut tracks = Vec::with_capacity(files.len());
    let mut skip = 0u64;
    for (i, &len) in layout.lengths().iter().enumerate() {
        if token.is_cancelled() {
            return Err(PipelineError::Cancelled);
        }
        let (Some(name), Some(&number), Some(&md5)) = (files.get(i), numbers.get(i), md5s.get(i))
        else {
            return Err(std::io::Error::new(
                ErrorKind::InvalidData,
                "TOC のトラック数とレイアウトが合いません",
            )
            .into());
        };
        let until = skip + len;
        let guard = TempGuard::new(tmp.join(name));
        match std::fs::remove_file(guard.path()) {
            Ok(()) => {}
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        encode_raw_track(
            RawEncode {
                flac: &env.flac,
                compression: env.settings.flac_compression,
                pcm,
                skip,
                until,
                out: guard.path(),
            },
            token,
        )
        .await?;
        skip = until;
        let (src, dst) = (guard.path().to_path_buf(), dir.join(name));
        let size = blocking(move || {
            verify_streaminfo_md5(&src, md5)?;
            let size = std::fs::metadata(&src)?.len();
            std::fs::rename(&src, &dst)?;
            Ok(size)
        })
        .await?;
        // 名前を移したので guard が消すものは無い
        let _ = guard.keep();
        tracks.push(TrackFile {
            name: name.clone(),
            number,
            pcm_md5: hex(&md5),
            samples: len,
            size,
        });
        if crash_after_first_flac && tracks.len() == 1 {
            return Err(Error::Crash("AfterFirstFlac".into()).into());
        }
        env.events.send(LocalEvent::Progress {
            disc: id.clone(),
            progress: RipProgress {
                phase: RipPhase::Encode,
                attempt,
                disc_no,
                track_no: Some(number),
                done: tracks.len() as u64,
                total,
            },
        });
    }
    if token.is_cancelled() {
        return Err(PipelineError::Cancelled);
    }
    write_companions(env, id, &dir, toc, report, draft).await?;
    Ok(tracks)
}

/// 世代のディレクトリ `dir` に rip.log・disc.cue・disc.toc・spindle-inbox.json を書く（FLAC の名前は
/// TOC から。サーバの place_disc と同じ描き方）
pub(crate) async fn write_companions(
    env: &PipelineEnv,
    id: &DiscId,
    dir: &Path,
    toc: &Toc,
    report: &RipReport,
    draft: &DraftFile,
) -> std::result::Result<(), PipelineError> {
    let record = env.store.load(id)?;
    let files = track_file_names(toc);
    let dir = dir.to_path_buf();
    // 同梱ファイル（サーバの place_disc と同じ描き方。タイトルの空欄は Track NN）
    let meta = draft.metadata.with_placeholder_titles();
    let states: Vec<&str> = (0..files.len())
        .map(|i| {
            track_state(report.ctdb.as_ref(), report.accuraterip.as_ref(), i)
                .map(|s| s.as_str())
                .unwrap_or("not_attempted")
        })
        .collect();
    let companions = [
        (LOG_NAME, render_log(toc, &meta, &files, report, &states)),
        (CUE_NAME, render_cue(toc, &meta, &files)),
        (TOC_NAME, render_toc(toc, &meta, &files)),
    ];
    let sidecar = RipSidecar {
        version: SIDECAR_VERSION,
        category: draft
            .metadata
            .category
            .as_deref()
            .map(str::trim)
            .filter(|c| !c.is_empty())
            .map(str::to_owned),
        rip: RipEntry {
            toc: toc.ctdb_toc(),
            metadata: draft.metadata.clone(),
            files: files.clone(),
            isrcs: record.ids.isrcs.clone(),
            mcn: record.ids.mcn.clone(),
            log: LOG_NAME.into(),
            report: report.clone(),
        },
    };
    let side = serde_json::to_vec_pretty(&sidecar)
        .map_err(|e| Error::State(format!("{SIDECAR_NAME} を書けない: {e}")))?;
    blocking(move || {
        for (name, body) in companions {
            std::fs::write(dir.join(name), body)?;
        }
        std::fs::write(dir.join(SIDECAR_NAME), side)?;
        Ok(())
    })
    .await
}

/// 盤を吸い、照合し、FLAC にしてステージングの新しい世代として確定する（モジュールの説明を見よ）。
/// `core` は呼び出し側が [`PipelineEnv::core_env`] で作る
pub async fn rip_disc(
    env: &PipelineEnv,
    core: &RipCoreEnv,
    id: &DiscId,
    token: CancellationToken,
) -> std::result::Result<DiscRecord, PipelineError> {
    let res = run(env, core, id, &token).await;
    match &res {
        // 取り込み済みの盤には触れない（Failed にすると前の取り込みの状態を消してしまう）
        Err(PipelineError::AlreadyRipped) | Ok(_) => {}
        Err(e) => fail(env, id, e).await,
    }
    res
}

async fn run(
    env: &PipelineEnv,
    core: &RipCoreEnv,
    id: &DiscId,
    token: &CancellationToken,
) -> std::result::Result<DiscRecord, PipelineError> {
    let mut refused = false;
    let record = env
        .store
        .update(id, |r| {
            if r.state == RipState::Done || r.artifacts != 0 {
                refused = true;
                return Err(Error::State(format!("盤 {id} は取り込み済みです")));
            }
            r.state = RipState::Reading;
            r.error = None;
            r.updated_at = now_epoch();
            Ok(())
        })
        .map_err(|e| {
            if refused {
                PipelineError::AlreadyRipped
            } else {
                e.into()
            }
        })?;
    let toc = Toc::parse(&record.toc)
        .map_err(|e| Error::State(format!("盤 {id} の TOC を読めません: {e}")))?;
    let disc_no = env.store.load_draft(id)?.metadata.disc_no;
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
    let RipOutcome { pcm, mut report } =
        rip_core(core, &toc, disc_no, progress, token.clone()).await?;
    report.origin = Some(RipOrigin::Mac {
        host: env.host.clone(),
        drive: report.drive.clone(),
    });

    let record = env.store.update(id, |r| {
        r.state = RipState::Encoding;
        r.updated_at = now_epoch();
        Ok(())
    })?;
    let (g, _) = {
        let (store, r) = (Arc::clone(&env.store), record.clone());
        blocking(move || Ok(store.begin_generation(&r)?)).await?
    };
    // 吸い出しの間に直した下書きで同梱ファイルを描く
    let draft = env.store.load_draft(id)?;
    // 読み取り → エンコードの移りを画面の見出しへ届ける
    env.events
        .send(LocalEvent::Disc(summary_of(&record, &draft)));
    // 下書きの保存の API（Task 9）は TOC と合わない下書きを拒むので、ここで合わないのは壊れた
    // draft.json だけ。読み終えた盤を捨てるほうが損が大きいので、警告を出して続ける
    if let Err(e) = draft.metadata.validate(&toc) {
        eprintln!(
            "警告: 盤 {id} の下書きが TOC と合いません（{e}）。そのまま同梱ファイルを描きます"
        );
    }
    let tracks = assemble_generation(env, id, g, pcm.path(), &toc, &report, &draft, token).await?;
    drop(pcm);
    if token.is_cancelled() {
        return Err(PipelineError::Cancelled);
    }

    let mut done = record;
    done.tracks = tracks;
    done.verdict = Some(disc_verdict(&toc, &report));
    done.state = RipState::Done;
    done.error = None;
    done.updated_at = now_epoch();
    let store = Arc::clone(&env.store);
    // 唯一の確定点。まれに disc.json を durable に書いた後で誤りが返ることがある（ディレクトリの
    // fsync 等）。その場合も何も消さない: 失敗の後始末は state を書き換えるだけで、確定済みの世代は外さない
    let (done, store) = blocking(move || {
        store.commit_generation(&mut done, g, &|_| false)?;
        Ok((done, store))
    })
    .await?;
    let tmp_id = id.clone();
    if let Err(e) = blocking(move || Ok(store.clear_tmp(&tmp_id)?)).await {
        eprintln!("警告: 盤 {id} の作業用ファイルを消せません（{e}）");
    }
    Ok(done)
}

/// 失敗・取り消しの後始末: disc.json を Failed / Cancelled にし、tmp/ を消し、確定していない世代を外す。
/// どれかが失敗しても残りは試みる（警告だけ）
async fn fail(env: &PipelineEnv, id: &DiscId, e: &PipelineError) {
    let state = match e {
        PipelineError::Cancelled => RipState::Cancelled,
        _ => RipState::Failed,
    };
    let message = e.to_string();
    let (store, id_c) = (Arc::clone(&env.store), id.clone());
    let res = blocking(move || {
        if let Err(e) = store.clear_tmp(&id_c) {
            eprintln!("警告: 盤 {id_c} の作業用ファイルを消せません（{e}）");
        }
        if let Err(e) = store.abandon_uncommitted(&id_c) {
            eprintln!("警告: 盤 {id_c} の確定していない成果物を外せません（{e}）");
        }
        store.update(&id_c, |r| {
            r.state = state;
            r.error = Some(message);
            r.updated_at = now_epoch();
            Ok(())
        })?;
        Ok(())
    })
    .await;
    if let Err(err) = res {
        eprintln!("警告: 盤 {id} の失敗を記録できません（{err}）");
    }
}
