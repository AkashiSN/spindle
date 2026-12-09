//! ドライブの見張りと取り込みの自動開始。
//!
//! ```text
//! tick（1 周回）: DriveMonitor::poll → 盤が DiscOk で音楽 CD の TOC があり、前の周回で扱った TOC と
//!   違うときだけ判断する（同じ盤で毎秒やり直さない）
//!   吸い出し中               → 何もしない
//!   外部コマンドが無い       → blocked（入れ方の案内）
//!   同じ TOC の Done の盤がある → known_disc（自動では吸わない。失敗・中断・取り消しの盤は数えない）
//!   空き容量が MIN_FREE_BYTES 未満 → blocked
//!   それ以外                 → 新しい盤を作り、スリープを止めて rip_disc をタスクで走らせる
//!                              → Done なら排出、失敗・取り消しは排出しない（すぐ取り込み直せるように）
//! 盤が抜かれたら扱った TOC を忘れる（入れ直せばまた判断する）。吸い出し中に盤が無いと見えても
//! 忘れず、終わった後の周回で盤が無いのを見たときに忘れる
//! ```
//!
//! 状態が変わるたびに `LocalEvent::Drive`（帯）と `LocalEvent::Disc`（盤の作成・終わり）を流す。
//! メモリに持つのは見張りの状態だけで、盤の状態の正はステージングのファイル（不変条件 1）

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::Duration;

use spindle_cd::device::{Drive, DriveError, DriveMonitor, DriveState, DriveStatus};
use spindle_cd::driveoffsets::DriveOffsetTable;
use spindle_cd::lookupapi::toc_tracks;
use spindle_cd::offset::DriveOffset;
use spindle_cd::rip::{choose_offset, DiscReader, OffsetStore, ParanoiaReader, RipLookup};
use spindle_cd::riplog::OffsetSource;
use spindle_cd::time::now_epoch;
use spindle_cd::toc::Toc;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use super::events::{summary_of, DriveView, LocalEvent};
use super::pipeline::{rip_disc, PipelineEnv, PipelineError, PipelineParts};
use super::recheck::{recheck, RecheckOutcome};
use super::store::{DiscId, NewDisc, StagingStore};
use crate::tools::{ToolInfo, ToolReport};

/// 取り込みを始めるのに要る Mac の空き容量（作業用の PCM が最大 4 本 × 約 850 MB できる）
pub const MIN_FREE_BYTES: u64 = 4 << 30;
/// ドライブを見る間隔
pub const POLL_INTERVAL: Duration = Duration::from_secs(1);

/// デバイスのパスから読み手を作る（本番は `ParanoiaReader`。[`paranoia_reader`]）
pub type ReaderFactory = Arc<dyn Fn(&Path) -> Arc<dyn DiscReader> + Send + Sync>;
/// 今の盤の生デバイス（本番は `MacDrive::device_path`）
pub type DevicePath = Arc<dyn Fn() -> Result<PathBuf, DriveError> + Send + Sync>;
/// そのパスのファイルシステムの空き（本番は [`statvfs_free_bytes`]）
pub type FreeBytes = Arc<dyn Fn(&Path) -> std::io::Result<u64> + Send + Sync>;

const NOT_AUDIO: &str = "音楽 CD ではありません";
const POWER_REASON: &str = "spindle-agent が CD を取り込んでいます";
const RECHECK_POWER_REASON: &str = "spindle-agent が取り込んだ CD を照合し直しています";

pub struct ManagerConfig {
    pub drive: Arc<dyn Drive>,
    pub device_path: DevicePath,
    pub reader: ReaderFactory,
    pub lookup: Arc<dyn RipLookup>,
    pub table: Option<Arc<DriveOffsetTable>>,
    pub offsets: Arc<dyn OffsetStore>,
    pub pipeline: PipelineParts,
    pub tools: ToolReport,
    pub free_bytes: FreeBytes,
}

#[derive(Debug, thiserror::Error)]
pub enum ManagerError {
    #[error("取り込み中です")]
    Busy,
    #[error("ドライブに盤が入っていません")]
    NoDisc,
    #[error("ドライブの盤がその盤と違います")]
    DifferentDisc,
    #[error("{0}")]
    Blocked(String),
    #[error("その盤はありません")]
    NotFound,
    #[error("その盤は取り込み中ではありません")]
    NotRipping,
    #[error("その盤は取り込みが終わっていません")]
    NotDone,
    #[error("ステージングを扱えません: {0}")]
    Store(crate::Error),
    #[error("ドライブを扱えません: {0}")]
    Drive(DriveError),
    #[error("照合し直せません: {0}")]
    Recheck(PipelineError),
    #[error("照会に失敗したため照合し直せませんでした。回線を確かめてもう一度押してください")]
    LookupFailed,
    /// 照合し直しの前の確かめ（[`RipManager::recheck_admitted`] の `admit`）が断った。`code` は画面へ返す code
    #[error("{message}")]
    Refused { code: &'static str, message: String },
}

impl From<crate::Error> for ManagerError {
    fn from(e: crate::Error) -> Self {
        ManagerError::Store(e)
    }
}

struct Running {
    id: DiscId,
    /// 吸っている盤の TOC（CTDB 形式）
    toc: String,
    token: CancellationToken,
    /// 吸い出しの間に盤が抜かれた・別の盤を見た。終わっても自動では排出しない
    disturbed: bool,
}

/// 取り込みを始められなかった理由。`Retry` は読み取り側の一時的な誤りで次の周回でやり直し、
/// `Hold` は盤を入れ直すか利用者がやり直すまで同じ盤では試さない（create の途中の失敗で
/// 壊れた盤のディレクトリを毎秒作らないため）
enum StartError {
    Retry(ManagerError),
    Hold(ManagerError),
}

impl From<StartError> for ManagerError {
    fn from(e: StartError) -> Self {
        match e {
            StartError::Retry(e) | StartError::Hold(e) => e,
        }
    }
}

struct Inner {
    /// 前の周回で判断を済ませた盤の TOC（CTDB 形式）。盤が抜かれたら None
    handled: Option<String>,
    blocked: Option<String>,
    known_disc: Option<DiscId>,
    ripping: Option<Running>,
    /// 再照合中の盤（吸い出しと同じ「同時に 1 つ」の枠。盤の入れ替えは見ない）
    rechecking: Option<DiscId>,
    offset: Option<(i32, OffsetSource)>,
    /// 最後に流した帯（同じなら流さない）
    view: DriveView,
}

pub struct RipManager {
    cfg: ManagerConfig,
    monitor: Arc<DriveMonitor>,
    inner: Mutex<Inner>,
    /// tick・rerip・eject を直列にする（同じ盤を 2 回始めない）
    op: tokio::sync::Mutex<()>,
    /// 取り込みのタスク（wait_idle が全部待つ。rerip が前の終わり際を落とさないよう積む）
    tasks: Mutex<Vec<JoinHandle<()>>>,
    me: Weak<RipManager>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

fn joined(e: tokio::task::JoinError) -> std::io::Error {
    std::io::Error::other(format!("ファイル操作のタスクが異常終了: {e}"))
}

/// 外部コマンドが無いときの帯の文（入れ方の案内つき）
fn tools_message(t: &ToolReport) -> String {
    let missing: Vec<&ToolInfo> = [&t.cd_paranoia, &t.flac]
        .into_iter()
        .filter(|i| !i.available())
        .collect();
    let names: Vec<&str> = missing.iter().map(|i| i.tool.program()).collect();
    let hints: Vec<&str> = missing.iter().map(|i| i.tool.install_hint()).collect();
    let mut msg = format!(
        "{} が見つかりません（{}）",
        names.join(" / "),
        hints.join(" / ")
    );
    for p in missing.iter().filter_map(|i| i.problem.as_deref()) {
        msg.push('。');
        msg.push_str(p);
    }
    msg
}

fn space_message(free: u64) -> String {
    format!(
        "Mac の空き容量が足りません（4 GiB 以上必要です。いま {:.1} GB）",
        free as f64 / (1u64 << 30) as f64
    )
}

/// DiscOk で音声トラックのある TOC
fn audio_toc(s: &DriveStatus) -> Option<&Toc> {
    match (s.state, &s.toc) {
        (DriveState::DiscOk, Some(t)) if t.audio_tracks().next().is_some() => Some(t),
        _ => None,
    }
}

impl RipManager {
    pub fn new(cfg: ManagerConfig) -> Arc<Self> {
        Arc::new_cyclic(|me| RipManager {
            cfg,
            monitor: Arc::new(DriveMonitor::default()),
            inner: Mutex::new(Inner {
                handled: None,
                blocked: None,
                known_disc: None,
                ripping: None,
                rechecking: None,
                offset: None,
                view: DriveView {
                    state: DriveState::Unknown,
                    model: None,
                    offset: None,
                    offset_source: None,
                    error: None,
                    tracks: Vec::new(),
                    known_disc: None,
                    ripping: None,
                    blocked: None,
                },
            }),
            op: tokio::sync::Mutex::new(()),
            tasks: Mutex::new(Vec::new()),
            me: me.clone(),
        })
    }

    /// [`POLL_INTERVAL`] ごとに [`tick`](Self::tick) を回す。`shutdown` で見張りを止める
    /// （走っている取り込みは取り消さない。プロセスが終われば次の起動の回復で「中断」になる）
    pub fn spawn(self: &Arc<Self>, shutdown: CancellationToken) -> JoinHandle<()> {
        let me = Arc::clone(self);
        tokio::spawn(async move {
            loop {
                me.tick(now_epoch()).await;
                tokio::select! {
                    _ = shutdown.cancelled() => break,
                    _ = tokio::time::sleep(POLL_INTERVAL) => {}
                }
            }
        })
    }

    /// 1 周回（ドライブを見て、要れば取り込みを始め、帯を流す）
    pub async fn tick(&self, now: i64) {
        let _op = self.op.lock().await;
        let (drive, monitor) = (Arc::clone(&self.cfg.drive), Arc::clone(&self.monitor));
        if let Err(e) = tokio::task::spawn_blocking(move || monitor.poll(drive.as_ref(), now)).await
        {
            eprintln!("警告: CD ドライブの見張りのタスクが異常終了しました（{e}）");
        }
        let snap = self.monitor.snapshot();
        self.refresh_offset(&snap).await;
        self.judge(&snap, now).await;
        self.publish();
    }

    pub fn drive_view(&self) -> DriveView {
        lock(&self.inner).view.clone()
    }

    /// 吸い出し中・再照合中の盤（計画 5 の送信が `Busy` を返すのに使う）
    pub fn busy_disc(&self) -> Option<DiscId> {
        let inner = lock(&self.inner);
        inner
            .ripping
            .as_ref()
            .map(|r| r.id.clone())
            .or_else(|| inner.rechecking.clone())
    }

    /// 取り込み済みの盤を盤なしで照合し直す（[`recheck`]）。吸い出しと同じ「同時に 1 つ」の枠を取り、
    /// 取られていれば `Busy`。照合し直しはタスクで走らせるので、呼び出し側（HTTP の要求）が途中で
    /// 切れても止まらない（`wait_idle` が待つ）
    pub async fn recheck(&self, id: &DiscId) -> Result<RecheckOutcome, ManagerError> {
        self.recheck_admitted(id, || Ok(())).await
    }

    /// [`recheck`](Self::recheck) と同じだが、枠（`busy_disc` がこの盤を返す状態）を取った**後**、ほかの
    /// 確かめより前に `admit` を blocking のスレッドで呼ぶ。`admit` が Err なら枠を離してそれを返す。
    /// 送信（計画 5）はその盤の鍵を取ってから `busy_disc` を見るので、`admit` がその盤の鍵を `try_lock` して
    /// 送信の状態を見れば、照合し直しと送り始めのどちらが先でも、もう一方は必ず断られる
    pub async fn recheck_admitted(
        &self,
        id: &DiscId,
        admit: impl FnOnce() -> Result<(), ManagerError> + Send + 'static,
    ) -> Result<RecheckOutcome, ManagerError> {
        let me = self.me.upgrade().ok_or(ManagerError::Busy)?;
        {
            // tick・rerip と同じ鍵の中で枠を取る（取った後に吸い出しが始まらない）
            let _op = self.op.lock().await;
            let mut inner = lock(&self.inner);
            if inner.ripping.is_some() || inner.rechecking.is_some() {
                return Err(ManagerError::Busy);
            }
            inner.rechecking = Some(id.clone());
        }
        // ここから先の早い戻り（断り・誤り）は slot が落ちて枠を離す
        let slot = RecheckSlot(Arc::clone(&me));
        tokio::task::spawn_blocking(admit)
            .await
            .map_err(|e| ManagerError::Store(joined(e).into()))??;
        let store = Arc::clone(&self.cfg.pipeline.store);
        let exists = {
            let (store, id) = (Arc::clone(&store), id.clone());
            tokio::task::spawn_blocking(move || store.disc_dir(&id).is_dir())
                .await
                .map_err(|e| ManagerError::Store(joined(e).into()))?
        };
        if !exists {
            return Err(ManagerError::NotFound);
        }
        // 吸い出しと同じ空き容量の確認（作り直しで作業用の PCM と FLAC の一式ができる）
        let free = self
            .free_bytes(&store)
            .await
            .map_err(|e| ManagerError::Blocked(format!("Mac の空き容量を調べられません（{e}）")))?;
        if free < MIN_FREE_BYTES {
            return Err(ManagerError::Blocked(space_message(free)));
        }
        let env = self.cfg.pipeline.env()?;
        let (tx, rx) = tokio::sync::oneshot::channel();
        let lookup = Arc::clone(&self.cfg.lookup);
        let task_id = id.clone();
        let handle = tokio::spawn(async move {
            let res = {
                let _power = crate::sleep::hold(RECHECK_POWER_REASON)
                    .map_err(|e| eprintln!("警告: {e}（スリープを止めずに照合し直します）"))
                    .ok();
                recheck(&env, lookup, &task_id, CancellationToken::new()).await
            };
            emit_disc(&env, &task_id).await;
            drop(slot);
            // 受け手（HTTP の要求）が先に切れていれば捨てる
            let _ = tx.send(res);
        });
        {
            let mut tasks = lock(&self.tasks);
            tasks.retain(|h| !h.is_finished());
            tasks.push(handle);
        }
        let res = rx.await.map_err(|_| {
            ManagerError::Store(
                std::io::Error::other("照合し直しのタスクが異常終了しました").into(),
            )
        })?;
        res.map_err(|e| match e {
            PipelineError::NotDone => ManagerError::NotDone,
            PipelineError::LookupFailed => ManagerError::LookupFailed,
            other => ManagerError::Recheck(other),
        })
    }

    /// 今の盤を新しい盤としてもう一度取り込む（`from` は残す）。今の盤の TOC が `from` と同じときだけ
    pub async fn rerip(&self, from: &DiscId) -> Result<DiscId, ManagerError> {
        let _op = self.op.lock().await;
        {
            let inner = lock(&self.inner);
            if inner.ripping.is_some() || inner.rechecking.is_some() {
                return Err(ManagerError::Busy);
            }
        }
        let store = Arc::clone(&self.cfg.pipeline.store);
        let old = {
            let (store, from) = (Arc::clone(&store), from.clone());
            tokio::task::spawn_blocking(move || {
                store.disc_dir(&from).is_dir().then(|| store.load(&from))
            })
            .await
            .map_err(|e| ManagerError::Store(joined(e).into()))?
            .ok_or(ManagerError::NotFound)??
        };
        let snap = self.monitor.snapshot();
        let toc = audio_toc(&snap).ok_or(ManagerError::NoDisc)?.clone();
        let ctdb = toc.ctdb_toc();
        if ctdb != old.toc {
            return Err(ManagerError::DifferentDisc);
        }
        if !self.cfg.tools.can_rip() {
            return Err(ManagerError::Blocked(tools_message(&self.cfg.tools)));
        }
        let free = self
            .free_bytes(&store)
            .await
            .map_err(|e| ManagerError::Blocked(format!("Mac の空き容量を調べられません（{e}）")))?;
        if free < MIN_FREE_BYTES {
            return Err(ManagerError::Blocked(space_message(free)));
        }
        let id = self
            .start(toc, &snap, now_epoch())
            .await
            .map_err(ManagerError::from)?;
        lock(&self.inner).handled = Some(ctdb);
        self.publish();
        Ok(id)
    }

    /// 吸い出し中の盤を取り消す（盤は「取り消し」になり、排出しない）
    pub fn cancel(&self, id: &DiscId) -> Result<(), ManagerError> {
        match &lock(&self.inner).ripping {
            Some(r) if r.id == *id => {
                r.token.cancel();
                Ok(())
            }
            _ => Err(ManagerError::NotRipping),
        }
    }

    /// 利用者の操作でトレイを開ける（吸い出し中は断る）
    pub async fn eject(&self) -> Result<(), ManagerError> {
        let _op = self.op.lock().await;
        if lock(&self.inner).ripping.is_some() {
            return Err(ManagerError::Busy);
        }
        let now = now_epoch();
        let (drive, monitor) = (Arc::clone(&self.cfg.drive), Arc::clone(&self.monitor));
        let res = tokio::task::spawn_blocking(move || monitor.eject_and_poll(drive.as_ref(), now))
            .await
            .map_err(|e| ManagerError::Store(joined(e).into()))?;
        let snap = self.monitor.snapshot();
        self.judge(&snap, now).await;
        self.publish();
        res.map_err(ManagerError::Drive)
    }

    /// 走っている取り込みが終わるまで待つ
    pub async fn wait_idle(&self) {
        loop {
            let h = lock(&self.tasks).pop();
            match h {
                Some(h) => {
                    if let Err(e) = h.await {
                        eprintln!("警告: 取り込みのタスクが異常終了しました（{e}）");
                    }
                }
                None => break,
            }
        }
    }

    // ------------------------------------------------------------ 内側

    async fn free_bytes(&self, store: &StagingStore) -> std::io::Result<u64> {
        let (f, root) = (Arc::clone(&self.cfg.free_bytes), store.root().to_path_buf());
        tokio::task::spawn_blocking(move || f(&root))
            .await
            .map_err(joined)?
    }

    /// 帯に出すオフセット（サーバの /api/cd/status と同じ: 学習 → 表 → 0）
    async fn refresh_offset(&self, snap: &DriveStatus) {
        let offset = match &snap.model {
            Some(model) => {
                // 学習値のファイルが読めないときは出さない（吸い出しがその理由で止まる）
                match self.cfg.offsets.learned(model).await {
                    Ok(learned) => {
                        let table = self
                            .cfg
                            .table
                            .as_ref()
                            .and_then(|t| t.peek(model))
                            .map(|e| e.offset);
                        Some(choose_offset(DriveOffset::Auto, learned, table))
                    }
                    Err(_) => None,
                }
            }
            None => None,
        };
        lock(&self.inner).offset = offset;
    }

    /// 盤を見て、要れば取り込みを始める（モジュールの説明の規則）
    async fn judge(&self, snap: &DriveStatus, now: i64) {
        let toc = match audio_toc(snap) {
            Some(t) => t.clone(),
            None => return self.forget_disc(snap),
        };
        let ctdb = toc.ctdb_toc();
        {
            let mut inner = lock(&self.inner);
            if let Some(r) = inner.ripping.as_mut() {
                if r.toc != ctdb {
                    r.disturbed = true;
                }
                return;
            }
            // 再照合中は始めない（扱った TOC にもしない。終われば次の周回で判断する）
            if inner.rechecking.is_some() {
                return;
            }
            if inner.handled.as_deref() == Some(ctdb.as_str()) {
                return;
            }
            inner.handled = Some(ctdb.clone());
            inner.blocked = None;
            inner.known_disc = None;
        }
        if !self.cfg.tools.can_rip() {
            lock(&self.inner).blocked = Some(tools_message(&self.cfg.tools));
            return;
        }
        let store = Arc::clone(&self.cfg.pipeline.store);
        let found = {
            let (store, ctdb) = (Arc::clone(&store), ctdb.clone());
            tokio::task::spawn_blocking(move || store.find_by_toc(&ctdb)).await
        };
        match found {
            Ok(Ok(Some(done))) => {
                lock(&self.inner).known_disc = Some(done.id);
                return;
            }
            Ok(Ok(None)) => {}
            // 読めなければ次の周回でやり直す
            Ok(Err(e)) => return self.retry_later(format!("取り込んだ盤を読めません（{e}）")),
            Err(e) => return self.retry_later(format!("取り込んだ盤を読めません（{e}）")),
        }
        match self.free_bytes(&store).await {
            Ok(free) if free < MIN_FREE_BYTES => {
                lock(&self.inner).blocked = Some(space_message(free));
                return;
            }
            Ok(_) => {}
            Err(e) => return self.retry_later(format!("Mac の空き容量を調べられません（{e}）")),
        }
        match self.start(toc, snap, now).await {
            Ok(_) => {}
            Err(StartError::Retry(e)) => {
                self.retry_later(format!("取り込みを始められません（{e}）"))
            }
            Err(StartError::Hold(e)) => {
                lock(&self.inner).blocked = Some(format!(
                    "取り込みを始められません（{e}）。盤を入れ直すとやり直します"
                ));
            }
        }
    }

    /// 音楽 CD の TOC が無い（盤が無い・読めない）ときの状態: 扱った TOC を忘れ（入れ直せばまた
    /// 判断する）、吸い出し中なら盤が抜かれたと覚える。吸い出し中は扱った TOC を残す（読み取り中に
    /// ドライブが一瞬 NotReady を返しただけで忘れると、取り消し・失敗で終わった直後の周回で同じ盤を
    /// また吸い始めてしまう）。終わった後に盤が無いのを見た周回で忘れる
    fn forget_disc(&self, snap: &DriveStatus) {
        let mut inner = lock(&self.inner);
        inner.known_disc = None;
        match inner.ripping.as_mut() {
            Some(r) => r.disturbed = true,
            None => inner.handled = None,
        }
        // DiscOk で TOC が読めない・音声トラックが無い（DVD・データ CD など）
        inner.blocked = (snap.state == DriveState::DiscOk && inner.ripping.is_none())
            .then(|| NOT_AUDIO.to_owned());
    }

    /// 帯に理由を出し、同じ盤を次の周回でもう一度判断する
    fn retry_later(&self, msg: String) {
        let mut inner = lock(&self.inner);
        inner.handled = None;
        inner.blocked = Some(msg);
    }

    /// 新しい盤を作って取り込みのタスクを始める
    async fn start(&self, toc: Toc, snap: &DriveStatus, now: i64) -> Result<DiscId, StartError> {
        use StartError::{Hold, Retry};
        let me = self.me.upgrade().ok_or(Hold(ManagerError::Busy))?;
        let env = self
            .cfg
            .pipeline
            .env()
            .map_err(|e| Retry(ManagerError::Store(e)))?;
        let device = {
            let f = Arc::clone(&self.cfg.device_path);
            tokio::task::spawn_blocking(move || f())
                .await
                .map_err(|e| Retry(ManagerError::Store(joined(e).into())))?
                .map_err(|e| Retry(ManagerError::Drive(e)))?
        };
        let ctdb = toc.ctdb_toc();
        let record = {
            let store = Arc::clone(&env.store);
            let n = NewDisc {
                toc,
                ids: snap.ids.clone(),
                drive_model: snap.model.clone(),
                host: env.host.clone(),
                now,
            };
            tokio::task::spawn_blocking(move || store.create(n))
                .await
                .map_err(|e| Hold(ManagerError::Store(joined(e).into())))?
                .map_err(|e| Hold(ManagerError::Store(e)))?
        };
        let id = record.id.clone();
        let reader = (self.cfg.reader)(&device);
        let core = env.core_env(
            &id,
            reader,
            Arc::clone(&self.cfg.drive),
            Arc::clone(&self.cfg.lookup),
            Arc::clone(&self.cfg.offsets),
            device,
        );
        let token = CancellationToken::new();
        {
            let mut inner = lock(&self.inner);
            inner.ripping = Some(Running {
                id: id.clone(),
                toc: ctdb,
                token: token.clone(),
                disturbed: false,
            });
            inner.known_disc = None;
            inner.blocked = None;
        }
        emit_disc(&env, &id).await;
        let task_id = id.clone();
        let handle = tokio::spawn(async move { me.run(env, core, task_id, token).await });
        let mut tasks = lock(&self.tasks);
        tasks.retain(|h| !h.is_finished());
        tasks.push(handle);
        drop(tasks);
        self.publish();
        Ok(id)
    }

    /// 取り込みのタスクの本体: スリープを止めて吸い、Done なら排出する
    async fn run(
        self: Arc<Self>,
        env: PipelineEnv,
        core: spindle_cd::rip::RipCoreEnv,
        id: DiscId,
        token: CancellationToken,
    ) {
        let done = {
            let _power = crate::sleep::hold(POWER_REASON)
                .map_err(|e| eprintln!("警告: {e}（スリープを止めずに取り込みます）"))
                .ok();
            match rip_disc(&env, &core, &id, token).await {
                Ok(r) => Some(r),
                Err(e) => {
                    eprintln!("盤 {id} の取り込みが終わりませんでした: {e}");
                    None
                }
            }
        };
        if let Some(r) = &done {
            let disturbed = lock(&self.inner)
                .ripping
                .as_ref()
                .is_some_and(|x| x.id == id && x.disturbed);
            if disturbed {
                eprintln!("盤 {id} の取り込みの間に盤が入れ替わったので、排出しません");
            } else {
                self.eject_if_same(&r.toc).await;
            }
            let snap = self.monitor.snapshot();
            match audio_toc(&snap) {
                // 排出した（盤が無い）: 扱った TOC を忘れ、同じ盤を入れ直せば「取り込み済み」と出す
                // （まだ吸い出し中の扱いなので forget_disc は扱った TOC を残す。ここで忘れる）
                None => {
                    self.forget_disc(&snap);
                    lock(&self.inner).handled = None;
                }
                // 排出しなかった・できなかった盤が残っていれば、それは取り込み済みの盤
                Some(t) if t.ctdb_toc() == r.toc => {
                    lock(&self.inner).known_disc = Some(id.clone());
                }
                Some(_) => {}
            }
        }
        emit_disc(&env, &id).await;
        // 照合でオフセットを学習していれば帯の値も変わる
        let snap = self.monitor.snapshot();
        self.refresh_offset(&snap).await;
        // 吸い出し中を外すのは最後（ここから先に await は無い）
        {
            let mut inner = lock(&self.inner);
            if inner.ripping.as_ref().is_some_and(|r| r.id == id) {
                inner.ripping = None;
            }
        }
        self.publish();
    }

    /// いまドライブの盤を読み直し、`toc` の盤のときだけ排出する（取り込んだ盤でない盤を出さない）
    async fn eject_if_same(&self, toc: &str) {
        let (drive, monitor, want) = (
            Arc::clone(&self.cfg.drive),
            Arc::clone(&self.monitor),
            toc.to_owned(),
        );
        let res = tokio::task::spawn_blocking(move || {
            // 違う盤・読めない盤なら、見張りが使い回している TOC も捨てて読み直す（そのままだと
            // snapshot が取り込んだ盤のままで、替わった盤を自動で取り込めない）
            match drive.read_toc() {
                Ok(t) if t.ctdb_toc() == want => {}
                Ok(_) => {
                    monitor.invalidate_toc_and_poll(drive.as_ref(), now_epoch());
                    return Ok(false);
                }
                Err(e) => {
                    monitor.invalidate_toc_and_poll(drive.as_ref(), now_epoch());
                    return Err(e);
                }
            }
            monitor.eject_and_poll(drive.as_ref(), now_epoch())?;
            Ok(true)
        })
        .await;
        match res {
            Ok(Ok(true)) => {}
            Ok(Ok(false)) => eprintln!("ドライブの盤が取り込んだ盤と違うので、排出しません"),
            Ok(Err(e)) => eprintln!("警告: 取り込みの後の排出に失敗しました（{e}）"),
            Err(e) => eprintln!("警告: 排出のタスクが異常終了しました（{e}）"),
        }
    }

    /// 今の状態から帯を作り、変わっていれば流す
    fn publish(&self) {
        let snap = self.monitor.snapshot();
        let mut inner = lock(&self.inner);
        let view = DriveView {
            state: snap.state,
            model: snap.model.clone(),
            offset: inner.offset.map(|o| o.0),
            offset_source: inner.offset.map(|o| o.1),
            error: snap.error.clone(),
            tracks: snap.toc.as_ref().map(toc_tracks).unwrap_or_default(),
            known_disc: inner.known_disc.clone(),
            ripping: inner.ripping.as_ref().map(|r| r.id.clone()),
            blocked: inner.blocked.clone(),
        };
        if view != inner.view {
            inner.view = view.clone();
            self.cfg.pipeline.events.send(LocalEvent::Drive(view));
        }
    }
}

/// 再照合の枠。落としたら（タスクが終わった・異常終了した）枠を空けて帯を流し直す
struct RecheckSlot(Arc<RipManager>);

impl Drop for RecheckSlot {
    fn drop(&mut self) {
        lock(&self.0.inner).rechecking = None;
        self.0.publish();
    }
}

/// 盤の一覧の 1 件を流す（読めなければ警告だけ）
async fn emit_disc(env: &PipelineEnv, id: &DiscId) {
    let (store, id_c) = (Arc::clone(&env.store), id.clone());
    let res = tokio::task::spawn_blocking(move || {
        let r = store.load(&id_c)?;
        let d = store.load_draft(&id_c)?;
        Ok::<_, crate::Error>(summary_of(&r, &d))
    })
    .await;
    match res {
        Ok(Ok(s)) => env.events.send(LocalEvent::Disc(s)),
        Ok(Err(e)) => eprintln!("警告: 盤 {id} を読めません（{e}）"),
        Err(e) => eprintln!("警告: 盤 {id} を読むタスクが異常終了しました（{e}）"),
    }
}

/// 本番の読み手（`cd-paranoia`）
pub fn paranoia_reader(program: PathBuf) -> ReaderFactory {
    Arc::new(move |device: &Path| -> Arc<dyn DiscReader> {
        Arc::new(ParanoiaReader {
            program: program.clone(),
            device: device.to_path_buf(),
        })
    })
}

/// `path` のファイルシステムの利用者が使える空き（`f_bavail * f_frsize`）。`path` がまだ無ければ
/// 一番近い既存の親で測る
pub fn statvfs_free_bytes(path: &Path) -> std::io::Result<u64> {
    let existing = path
        .ancestors()
        .find(|p| !p.as_os_str().is_empty() && p.exists())
        .unwrap_or(Path::new("/"));
    let s = rustix::fs::statvfs(existing)?;
    Ok(s.f_bavail.saturating_mul(s.f_frsize))
}

/// rip.log・サイドカーに書く Mac の名前（`uname` の nodename から末尾の `.local` を落とす）
pub fn host_name() -> String {
    let u = rustix::system::uname();
    let name = u.nodename().to_string_lossy();
    name.strip_suffix(".local").unwrap_or(&name).to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::Tool;

    fn info(tool: Tool, ok: bool) -> ToolInfo {
        ToolInfo {
            tool,
            path: ok.then(|| PathBuf::from("/x")),
            problem: None,
        }
    }

    #[test]
    fn tools_message_lists_missing_with_hints() {
        let r = |p, f| ToolReport {
            cd_paranoia: info(Tool::CdParanoia, p),
            flac: info(Tool::Flac, f),
            cloudflared: info(Tool::Cloudflared, false),
        };
        assert_eq!(
            tools_message(&r(true, false)),
            "flac が見つかりません（brew install flac）"
        );
        assert_eq!(
            tools_message(&r(false, false)),
            "cd-paranoia / flac が見つかりません（brew install libcdio-paranoia / brew install flac）"
        );
    }

    #[test]
    fn space_message_shows_gb() {
        assert_eq!(
            space_message(1 << 30),
            "Mac の空き容量が足りません（4 GiB 以上必要です。いま 1.0 GB）"
        );
    }

    #[test]
    fn host_name_has_no_local_suffix() {
        let h = host_name();
        assert!(!h.ends_with(".local"), "{h}");
    }

    #[test]
    fn statvfs_measures_nearest_existing_parent() {
        let d = tempfile::tempdir().unwrap();
        let n = statvfs_free_bytes(&d.path().join("no/such/dir")).unwrap();
        assert!(n > 0);
    }
}
