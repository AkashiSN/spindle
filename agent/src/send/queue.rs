//! 送信の待ち行列。利用者が選んだ盤を 1 枚ずつ順に、途切れても続きから送る。
//!
//! ```text
//! 最初の 1 枚の前に rip_status（待ち行列の全 rip_id）で下見（AccessLogin なら止まって小窓を出せる）
//! 1 枚: 盤の鍵（SendLocks）→ disc.json と下書きを読み直す → rip_begin
//!   Receiving → ファイルごとに受け取り済みの位置から AGENT_CHUNK ずつ rip_chunk → 照合を問い合わせで待つ
//!             → 公開（送ろうとした下書きを先に disc.json へ）→ Sent
//!   公開済み（承認待ち・承認済み・配置済み・破棄・確かめられない）→ Sent（状態は last_status）
//! ```
//!
//! disc.json の `send` は必ず `StagingStore::update` の中で、そのとき書かれている状態に変更を当てて
//! 書く（吸い出し・再照合の確定や状態の更新と互いに消し合わない）。書いたら `SendChanged` を流す。
//! 進み具合の `Send(SendView)` は待ち行列のタスク（とその中の 1 枚の処理）だけが流す

use std::collections::{HashMap, VecDeque};
use std::io::{Read, Seek, SeekFrom};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use serde::Serialize;
use spindle_cd::sendproto::{
    draft_sha256, BeginRequest, FileVerify, ManifestFile, RipManifest, RipStatus, ServerRipState,
    AGENT_CHUNK,
};
use spindle_cd::time::now_epoch;
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use super::cleanup::Cleanup;
use super::manifest::{build_manifest, build_publish};
use super::state::{
    apply_begin, apply_draft, apply_status, current_send, FailureKind, SendFailure, SendPhase,
    SendState,
};
use crate::rips::events::{EventBus, LocalEvent};
use crate::rips::store::{DiscId, Listed, RipState, StagingStore};
use crate::server::Server;
use crate::ui::ServerFactory;
use crate::{Error, Result};

/// 照合を待つ問い合わせの間隔
pub const VERIFY_POLL: Duration = Duration::from_secs(2);
/// 速度の移動平均の窓
const SPEED_WINDOW: Duration = Duration::from_secs(10);
/// 進み具合の出来事の最短の間隔（相の変わり目は必ず流す）
const VIEW_INTERVAL: Duration = Duration::from_secs(1);
/// 受け取り済みの位置の食い違いを、進まないまま続けて直す上限
const OFFSET_RETRIES: u32 = 3;
/// 受け取り → 照合の往復の上限（照合の後に受け取り済みが減っていたら送り直す）
const TRANSFER_ROUNDS: u32 = 5;

pub const PLACED_MESSAGE: &str = "サーバで承認済み・配置済みのため送れません";
pub const NETWORK_MESSAGE: &str = "回線が切れました";
pub const ACCESS_MESSAGE: &str = "Cloudflare へのログインが必要です";
pub const STOPPED_MESSAGE: &str = "送信を止めました（続きから送れます）";
const BUSY_MESSAGE: &str = "取り込み中・照合し直し中の盤は送れません";
const NOT_DONE_MESSAGE: &str = "取り込みが終わっていない盤です";

pub struct SendConfig {
    pub store: Arc<StagingStore>,
    pub server: Arc<ServerFactory>,
    pub events: EventBus,
    /// 吸い出し中か再照合中の盤（本番は `RipManager::busy_disc`）
    pub busy: Arc<dyn Fn() -> Option<DiscId> + Send + Sync>,
    /// 回線の失敗のやり直しの間隔（本番は 2・5・10 秒、試験は空）
    pub retry_delays: Vec<Duration>,
    /// 一巡の後に Library で確かめて削除待ちへ移す（計画 6。None なら確かめない）
    pub cleanup: Option<Arc<Cleanup>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum SendError {
    #[error("取り込みが終わっていない盤です")]
    NotDone,
    #[error("取り込み中・照合し直し中の盤は送れません")]
    Busy,
    #[error("盤が見つかりません")]
    NotFound,
    #[error("サーバで承認済み・配置済みのため送れません")]
    AlreadyPlaced,
}

/// 待ち行列の進み具合（画面の帯）。速度は整数のバイト/秒（`LocalEvent` の Eq を保つ）
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct SendView {
    pub active: Option<DiscId>,
    pub queued: Vec<DiscId>,
    pub done_in_run: usize,
    pub total_in_run: usize,
    pub bytes_sent: u64,
    pub bytes_total: u64,
    pub bytes_per_sec: Option<u64>,
    pub eta_secs: Option<u64>,
    pub blocked: Option<FailureKind>,
}

/// 盤ごとの通信の鍵。1 枚の送信と下書きの送り直し（Task 12）はどちらもこれを持ったまま行う
#[derive(Clone, Default)]
pub struct SendLocks(Arc<Mutex<HashMap<DiscId, Arc<Mutex<()>>>>>);

impl SendLocks {
    pub fn get(&self, id: &DiscId) -> Arc<Mutex<()>> {
        let mut m = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        Arc::clone(m.entry(id.clone()).or_default())
    }
}

#[derive(Default)]
struct Inner {
    queue: VecDeque<DiscId>,
    active: Option<DiscId>,
    /// 止める要求を受けた（送っている）盤
    stopping: Option<DiscId>,
    blocked: Option<FailureKind>,
    /// 待ち行列のタスクが 1 回の実行（下見から待ち行列が空になるまで）の中にいる
    working: bool,
    done_in_run: usize,
    total_in_run: usize,
    bytes_sent: u64,
    bytes_total: u64,
    /// この実行で盤ごとに送った分に数えたバイト数（サーバの受け取り済みの合計。同じ分を二重に数えない）
    credited: HashMap<DiscId, u64>,
    /// （終わった時刻, バイト数, かかった時間）
    samples: VecDeque<(Instant, u64, Duration)>,
    last_emit: Option<Instant>,
}

impl Inner {
    fn idle(&self) -> bool {
        !self.working && self.active.is_none() && (self.queue.is_empty() || self.blocked.is_some())
    }

    fn contains(&self, id: &DiscId) -> bool {
        self.active.as_ref() == Some(id) || self.queue.contains(id)
    }

    /// 盤を待ち行列の後ろへ足す（何も動いていなければ新しい実行として数え直す）
    fn push(&mut self, id: DiscId, bytes: u64) {
        if !self.working && self.active.is_none() && self.queue.is_empty() {
            self.done_in_run = 0;
            self.total_in_run = 0;
            self.bytes_sent = 0;
            self.bytes_total = 0;
            self.credited.clear();
            self.samples.clear();
        }
        self.queue.push_back(id);
        self.total_in_run += 1;
        self.bytes_total = self.bytes_total.saturating_add(bytes);
    }

    fn speed(&self, now: Instant) -> Option<u64> {
        let (bytes, time) = self
            .samples
            .iter()
            .filter(|(at, _, _)| now.duration_since(*at) <= SPEED_WINDOW)
            .fold((0u64, Duration::ZERO), |(b, t), (_, n, d)| (b + n, t + *d));
        let ms = time.as_millis() as u64;
        (ms > 0).then(|| bytes.saturating_mul(1000) / ms)
    }

    fn view(&self) -> SendView {
        let now = Instant::now();
        let bytes_sent = self.bytes_sent.min(self.bytes_total);
        let bytes_per_sec = self.active.as_ref().and(self.speed(now));
        let eta_secs = bytes_per_sec
            .filter(|s| *s > 0)
            .map(|s| (self.bytes_total - bytes_sent).div_ceil(s));
        SendView {
            active: self.active.clone(),
            queued: self.queue.iter().cloned().collect(),
            done_in_run: self.done_in_run,
            total_in_run: self.total_in_run,
            bytes_sent,
            bytes_total: self.bytes_total,
            bytes_per_sec,
            eta_secs,
            blocked: self.blocked,
        }
    }
}

/// 1 枚の送信の終わり方
#[derive(Debug, Clone, PartialEq, Eq)]
enum Outcome {
    Sent,
    /// 止めた（続きから送れる）
    Paused,
    Failed,
    /// Access のログインが要る。盤は Paused、待ち行列全体を止める
    AccessLogin,
    /// pair し直しが要る。待ち行列全体を止める
    NotPaired,
    /// 送っている間に盤の取り込みが変わった（送信の状態を書けない）
    Abandoned,
}

/// 1 枚の処理の途中の止まり方（`?` で上へ返す）
enum Halt {
    Paused,
    Fail(SendFailure),
    AccessLogin,
    NotPaired(String),
    Abandoned,
}

impl From<Error> for Halt {
    fn from(e: Error) -> Self {
        classify(e)
    }
}

impl From<std::io::Error> for Halt {
    fn from(e: std::io::Error) -> Self {
        classify(Error::Io(e))
    }
}

/// 受け取り中の 1 枚の送信に要るもの
struct Job<'a> {
    id: &'a DiscId,
    rip_id: &'a str,
    generation: u32,
    manifest: &'a RipManifest,
    /// マニフェストを作った成果物の世代（`a<N>/`。世代は書いた後に中身を変えず、消さない）
    artifacts: u32,
    shutdown: &'a CancellationToken,
    server: &'a dyn Server,
}

/// 照合待ちの結果
enum Verified {
    All(RipStatus),
    Incomplete(RipStatus),
    Published(RipStatus),
}

fn failure(kind: FailureKind, message: impl Into<String>) -> Halt {
    Halt::Fail(SendFailure {
        kind,
        message: message.into(),
    })
}

/// 通信の誤り（やり直しの後）を送信の失敗に写す
fn classify(e: Error) -> Halt {
    match e {
        Error::Network(_) => failure(FailureKind::Network, NETWORK_MESSAGE),
        Error::AccessLogin { .. } | Error::AccessToolMissing { .. } => Halt::AccessLogin,
        Error::Stop(m) => Halt::NotPaired(m),
        Error::Rip {
            status, ref code, ..
        } if status == 507 || code == "no_space" => failure(FailureKind::NoSpace, e.to_string()),
        Error::Rip {
            status: 409,
            ref code,
            ref message,
            ..
        } if code == "already_placed" => failure(
            FailureKind::AlreadyPlaced,
            message.clone().unwrap_or_else(|| e.to_string()),
        ),
        Error::Rip {
            status: 409,
            ref message,
            ..
        } => {
            let m = message.clone().unwrap_or_else(|| e.to_string());
            failure(FailureKind::Conflict, m)
        }
        e => failure(FailureKind::Server, e.to_string()),
    }
}

pub struct SendQueue {
    cfg: SendConfig,
    inner: Mutex<Inner>,
    locks: SendLocks,
    /// 待ち行列のタスクを起こす
    wake: Notify,
    /// 待ち行列が止まったかもしれない（`wait_idle`）
    idle: Notify,
}

impl SendQueue {
    pub fn new(cfg: SendConfig) -> Arc<Self> {
        Arc::new(Self {
            cfg,
            inner: Mutex::new(Inner::default()),
            locks: SendLocks::default(),
            wake: Notify::new(),
            idle: Notify::new(),
        })
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn locks(&self) -> SendLocks {
        self.locks.clone()
    }

    pub fn view(&self) -> SendView {
        self.lock().view()
    }

    /// 盤が待ち行列にある・送っている
    pub fn holds(&self, id: &DiscId) -> bool {
        self.lock().contains(id)
    }

    /// 待ち行列が空になる（または止まって動けなくなる）まで待つ
    pub async fn wait_idle(&self) {
        loop {
            let n = self.idle.notified();
            tokio::pin!(n);
            n.as_mut().enable();
            if self.lock().idle() {
                return;
            }
            n.await;
        }
    }

    fn changed(&self) {
        self.wake.notify_one();
        self.idle.notify_waiters();
    }

    /// 進み具合を流す（`force` でなければ 1 秒に 1 回まで）
    fn emit_view(&self, force: bool) {
        let view = {
            let mut g = self.lock();
            let now = Instant::now();
            if !force
                && g.last_emit
                    .is_some_and(|t| now.duration_since(t) < VIEW_INTERVAL)
            {
                return;
            }
            g.last_emit = Some(now);
            g.view()
        };
        self.cfg.events.send(LocalEvent::Send(view));
    }

    fn send_changed(&self, id: &DiscId) {
        self.cfg
            .events
            .send(LocalEvent::SendChanged { id: id.clone() });
    }

    /// 盤を送れるか確かめる（積む前と続きから送る前）。返り値は送る大きさ
    fn check(&self, id: &DiscId) -> std::result::Result<u64, SendError> {
        let r = self.cfg.store.load(id).map_err(|_| SendError::NotFound)?;
        if r.state != RipState::Done || r.artifacts == 0 {
            return Err(SendError::NotDone);
        }
        if (self.cfg.busy)().as_ref() == Some(id) {
            return Err(SendError::Busy);
        }
        if current_send(&r).is_some_and(SendState::placed_or_approved) {
            return Err(SendError::AlreadyPlaced);
        }
        Ok(r.tracks.iter().map(|t| t.size).sum())
    }

    /// 盤の送信の状態を Queued にする（今の取り込みの状態が無ければ作る）。`resend` が None なら前の値を保つ
    fn mark_queued(&self, id: &DiscId, resend: Option<bool>) -> Result<()> {
        self.cfg.store.update(id, |r| {
            let mut st = current_send(r)
                .cloned()
                .unwrap_or_else(|| SendState::new(&r.rip_id, false));
            st.phase = SendPhase::Queued;
            st.failure = None;
            if let Some(v) = resend {
                st.resend = v;
            }
            r.send = Some(st);
            Ok(())
        })?;
        self.send_changed(id);
        Ok(())
    }

    /// 選んだ盤を待ち行列の後ろへ積む。1 枚でも送れない盤があれば何も積まない
    pub fn enqueue(&self, ids: &[DiscId], resend: bool) -> std::result::Result<(), SendError> {
        let mut sizes = Vec::with_capacity(ids.len());
        for id in ids {
            sizes.push(self.check(id)?);
        }
        for (id, bytes) in ids.iter().zip(sizes) {
            if self.lock().contains(id) {
                continue;
            }
            if let Err(e) = self.mark_queued(id, Some(resend)) {
                eprintln!("警告: 盤 {id} を送信の待ち行列に積めません（{e}）");
                continue;
            }
            let mut g = self.lock();
            // 利用者の操作から始め直す（止まった理由は下見・送信でもう一度分かる）
            g.blocked = None;
            g.push(id.clone(), bytes);
        }
        self.changed();
        Ok(())
    }

    /// 送信を止める: 送っている盤は今のチャンクが返ったところで Paused、積まれた盤は Paused
    pub fn stop(&self) {
        let queued: Vec<DiscId> = {
            let mut g = self.lock();
            g.stopping = g.active.clone();
            g.blocked = None;
            g.queue.drain(..).collect()
        };
        for id in &queued {
            let res = self.cfg.store.update(id, |r| {
                let rip_id = r.rip_id.clone();
                if let Some(st) = r.send.as_mut().filter(|s| s.rip_id == rip_id) {
                    if st.phase == SendPhase::Queued {
                        st.phase = SendPhase::Paused;
                    }
                }
                Ok(())
            });
            match res {
                Ok(_) => self.send_changed(id),
                Err(e) => eprintln!("警告: 盤 {id} の送信を止めた記録を書けません（{e}）"),
            }
        }
        self.changed();
    }

    /// 続きから送る。`None` は止まった待ち行列と止めた（Paused）盤のすべて（送れない盤は飛ばす）、`Some` は選んだ盤
    /// （1 枚でも送れない盤があれば何もしない）
    pub fn resume(&self, ids: Option<&[DiscId]>) -> std::result::Result<(), SendError> {
        let picked: Vec<(DiscId, u64)> = match ids {
            Some(ids) => {
                let mut out = Vec::with_capacity(ids.len());
                for id in ids {
                    out.push((id.clone(), self.check(id)?));
                }
                out
            }
            None => self.resumable(),
        };
        {
            let mut g = self.lock();
            g.blocked = None;
            g.stopping = None;
        }
        // 止まった待ち行列に残っていた盤（ログイン待ちで止まった盤を含む）を Queued に戻す
        let waiting: Vec<DiscId> = self.lock().queue.iter().cloned().collect();
        for id in &waiting {
            if let Err(e) = self.mark_queued(id, None) {
                eprintln!("警告: 盤 {id} の送信の状態を書けません（{e}）");
            }
        }
        for (id, bytes) in picked {
            if self.lock().contains(&id) {
                continue;
            }
            if let Err(e) = self.mark_queued(&id, None) {
                eprintln!("警告: 盤 {id} を送信の待ち行列に積めません（{e}）");
                continue;
            }
            self.lock().push(id, bytes);
        }
        self.changed();
        Ok(())
    }

    /// 止めた盤（Paused。古い順）のうち、今送れるもの。失敗した盤は選んで続ける（`resume(Some)`）
    fn resumable(&self) -> Vec<(DiscId, u64)> {
        let listed = match self.cfg.store.list() {
            Ok(l) => l,
            Err(e) => {
                eprintln!("警告: 盤の一覧を読めません（{e}）");
                return Vec::new();
            }
        };
        let mut out = Vec::new();
        for l in listed.into_iter().rev() {
            let Listed::Ok(r) = l else { continue };
            let stopped = current_send(&r).is_some_and(|s| s.phase == SendPhase::Paused);
            if !stopped {
                continue;
            }
            if let Ok(bytes) = self.check(&r.id) {
                out.push((r.id, bytes));
            }
        }
        out
    }

    /// 待ち行列のタスクを起こす（`shutdown` で止まる）
    pub fn spawn(self: &Arc<Self>, shutdown: CancellationToken) -> JoinHandle<()> {
        let me = Arc::clone(self);
        tokio::spawn(async move { me.run_loop(shutdown).await })
    }

    async fn run_loop(self: Arc<Self>, shutdown: CancellationToken) {
        loop {
            loop {
                {
                    let g = self.lock();
                    if !g.queue.is_empty() && g.blocked.is_none() {
                        break;
                    }
                }
                self.emit_view(true);
                tokio::select! {
                    _ = shutdown.cancelled() => return,
                    _ = self.wake.notified() => {}
                }
            }
            self.lock().working = true;
            self.run_batch(&shutdown).await;
            self.sweep_after_batch().await;
            self.lock().working = false;
            self.emit_view(true);
            self.changed();
            if shutdown.is_cancelled() {
                return;
            }
        }
    }

    /// 一巡の後に、配置済み・`already_placed` の盤を Library の実ファイルで確かめて削除待ちへ移す
    /// （送れた盤・断られた盤のどちらも同じ判定にかかる。`working` の間に行うので `wait_idle` はこれを待つ）
    async fn sweep_after_batch(self: &Arc<Self>) {
        let Some(cleanup) = self.cfg.cleanup.clone() else {
            return;
        };
        let me = Arc::clone(self);
        let res = tokio::task::spawn_blocking(move || {
            let server = (me.cfg.server)()?;
            cleanup.sweep(&*server, &me.locks, &|id| me.holds(id), now_epoch())
        })
        .await;
        match res {
            Ok(Ok(out)) => {
                if let Some(e) = out.stopped {
                    eprintln!("警告: Library での確かめを打ち切りました（{e}）");
                }
            }
            Ok(Err(e)) => eprintln!("警告: Library での確かめに失敗しました（{e}）"),
            Err(e) => eprintln!("警告: Library での確かめのタスクが異常終了しました（{e}）"),
        }
    }

    /// 下見から、待ち行列が空になる（止まる）まで
    async fn run_batch(self: &Arc<Self>, shutdown: &CancellationToken) {
        let _power = match crate::sleep::hold("spindle-agent: 取り込みを送信中") {
            Ok(p) => Some(p),
            Err(e) => {
                eprintln!("警告: {e}");
                None
            }
        };
        let me = Arc::clone(self);
        let pre = tokio::task::spawn_blocking(move || me.preflight()).await;
        match pre {
            Ok(Some(kind)) => {
                self.lock().blocked = Some(kind);
                return;
            }
            Ok(None) => {}
            Err(e) => eprintln!("警告: 送信の下見のタスクが異常終了しました（{e}）"),
        }
        loop {
            if shutdown.is_cancelled() {
                return;
            }
            let id = {
                let mut g = self.lock();
                if g.blocked.is_some() {
                    return;
                }
                let Some(id) = g.queue.pop_front() else {
                    return;
                };
                g.active = Some(id.clone());
                id
            };
            self.emit_view(true);
            let (me, disc, token) = (Arc::clone(self), id.clone(), shutdown.clone());
            let outcome = tokio::task::spawn_blocking(move || me.send_one(&disc, &token))
                .await
                .unwrap_or_else(|e| {
                    eprintln!("警告: 盤 {id} の送信のタスクが異常終了しました（{e}）");
                    Outcome::Failed
                });
            {
                let mut g = self.lock();
                g.active = None;
                if g.stopping.as_ref() == Some(&id) {
                    g.stopping = None;
                }
                match outcome {
                    Outcome::Sent => g.done_in_run += 1,
                    Outcome::AccessLogin => {
                        g.queue.push_front(id.clone());
                        g.blocked = Some(FailureKind::AccessLogin);
                    }
                    Outcome::NotPaired => g.blocked = Some(FailureKind::NotPaired),
                    Outcome::Paused | Outcome::Failed | Outcome::Abandoned => {}
                }
            }
            self.emit_view(true);
            self.changed();
        }
    }

    /// 送る前の下見。待ち行列の全 rip_id の状態を問い合わせて反映し、承認済み・配置済みの盤を外す。
    /// 待ち行列全体を止める理由があれば返す
    fn preflight(&self) -> Option<FailureKind> {
        let queued: Vec<DiscId> = self.lock().queue.iter().cloned().collect();
        let mut pairs = Vec::new();
        for id in &queued {
            if let Ok(r) = self.cfg.store.load(id) {
                pairs.push((id.clone(), r.rip_id));
            }
        }
        if pairs.is_empty() {
            return None;
        }
        let rip_ids: Vec<String> = pairs.iter().map(|(_, r)| r.clone()).collect();
        let statuses = match (self.cfg.server)().and_then(|s| s.rip_status(&rip_ids)) {
            Ok(s) => s,
            Err(Error::AccessLogin { .. } | Error::AccessToolMissing { .. }) => {
                return Some(FailureKind::AccessLogin)
            }
            Err(Error::Stop(m)) => {
                eprintln!("警告: 送信を始められません（{m}）");
                return Some(FailureKind::NotPaired);
            }
            Err(e) => {
                // 回線などの失敗は送信の本番で同じ規則（やり直し・失敗の写し）にかける
                eprintln!("警告: 送信の下見に失敗しました（{e}）");
                return None;
            }
        };
        let now = now_epoch();
        for (id, rip_id) in pairs {
            let Some(s) = statuses.iter().find(|s| s.rip_id == rip_id) else {
                continue;
            };
            let mut refused = false;
            let res = self.cfg.store.update(&id, |r| {
                if r.rip_id != rip_id {
                    return Ok(());
                }
                if let Some(st) = r.send.as_mut().filter(|st| st.rip_id == rip_id) {
                    apply_status(st, s, now);
                    if st.placed_or_approved() {
                        refused = true;
                        st.phase = SendPhase::Failed;
                        st.failure = Some(SendFailure {
                            kind: FailureKind::AlreadyPlaced,
                            message: PLACED_MESSAGE.into(),
                        });
                    }
                }
                Ok(())
            });
            match res {
                Ok(_) => self.send_changed(&id),
                Err(e) => eprintln!("警告: 盤 {id} の状態を書けません（{e}）"),
            }
            if refused {
                self.lock().queue.retain(|q| *q != id);
            }
        }
        None
    }

    fn stopped(&self, id: &DiscId, shutdown: &CancellationToken) -> bool {
        shutdown.is_cancelled() || self.lock().stopping.as_ref() == Some(id)
    }

    /// 盤の送った分を `bytes`（サーバの受け取り済みの合計）にする。差分だけを実行の合計へ足し引きする
    fn set_credit(&self, id: &DiscId, bytes: u64) {
        let mut g = self.lock();
        let old = g.credited.insert(id.clone(), bytes).unwrap_or(0);
        g.bytes_sent = g.bytes_sent.saturating_sub(old).saturating_add(bytes);
    }

    /// ファイルごとの受け取り済みの位置から、盤の送った分を数え直す
    fn report(&self, id: &DiscId, received: &HashMap<String, u64>) {
        self.set_credit(id, received.values().sum());
    }

    /// 送信の状態に変更を当てて書く（盤の取り込みが `rip_id` のままのときだけ）
    fn mutate(
        &self,
        id: &DiscId,
        rip_id: &str,
        f: impl FnOnce(&mut SendState),
    ) -> std::result::Result<SendState, Halt> {
        let mut out = None;
        let mut gone = false;
        let res = self.cfg.store.update(id, |r| {
            if r.rip_id != rip_id {
                gone = true;
                return Err(Error::State(format!("盤 {id} の取り込みが変わりました")));
            }
            let Some(st) = r.send.as_mut().filter(|s| s.rip_id == rip_id) else {
                gone = true;
                return Err(Error::State(format!("盤 {id} の送信の状態がありません")));
            };
            f(st);
            out = Some(st.clone());
            Ok(())
        });
        match (res, out) {
            (Ok(_), Some(st)) => {
                self.send_changed(id);
                Ok(st)
            }
            // 送っている間に取り込みが変わった: この送信の状態はもう無いので書かずに打ち切る
            (Err(e), _) if gone => {
                eprintln!("警告: 盤 {id} の送信を打ち切ります（{e}）");
                Err(Halt::Abandoned)
            }
            // 書けなかった（I/O など）: 失敗として上へ返す（呼び出し側がもう一度 Failed を書いてみる）
            (Err(e), _) => {
                eprintln!("警告: 盤 {id} の送信の状態を書けません（{e}）");
                Err(failure(
                    FailureKind::Server,
                    format!("送信の状態を書けません: {e}"),
                ))
            }
            (Ok(_), None) => Err(Halt::Abandoned),
        }
    }

    /// 1 枚を送る（blocking。盤の鍵を持ったまま）
    fn send_one(&self, id: &DiscId, shutdown: &CancellationToken) -> Outcome {
        let lock = self.locks.get(id);
        let _g = lock.lock().unwrap_or_else(PoisonError::into_inner);
        let mut rip_id = None;
        let halt = match self.send_locked(id, shutdown, &mut rip_id) {
            Ok(()) => return Outcome::Sent,
            Err(h) => h,
        };
        let Some(rip_id) = rip_id else {
            return Outcome::Abandoned;
        };
        let (phase, fail, outcome) = match halt {
            Halt::Paused => (SendPhase::Paused, None, Outcome::Paused),
            Halt::Fail(f) => (SendPhase::Failed, Some(f), Outcome::Failed),
            Halt::AccessLogin => (
                SendPhase::Paused,
                Some(SendFailure {
                    kind: FailureKind::AccessLogin,
                    message: ACCESS_MESSAGE.into(),
                }),
                Outcome::AccessLogin,
            ),
            Halt::NotPaired(m) => (
                SendPhase::Failed,
                Some(SendFailure {
                    kind: FailureKind::NotPaired,
                    message: m,
                }),
                Outcome::NotPaired,
            ),
            Halt::Abandoned => return Outcome::Abandoned,
        };
        match self.mutate(id, &rip_id, |st| {
            st.phase = phase;
            st.failure = fail;
        }) {
            Ok(_) => outcome,
            Err(_) => Outcome::Abandoned,
        }
    }

    fn send_locked(
        &self,
        id: &DiscId,
        shutdown: &CancellationToken,
        rip_id_out: &mut Option<String>,
    ) -> std::result::Result<(), Halt> {
        let store = &self.cfg.store;
        // 取り込みが終わっていて、吸い出し・再照合の最中でない盤だけ。disc.json と下書きは読み直す
        let r = store.load(id).map_err(|e| {
            eprintln!("警告: 盤 {id} を読めません（{e}）");
            Halt::Abandoned
        })?;
        let rip_id = r.rip_id.clone();
        // 今の取り込みの送信の状態を用意する（rip_id が変わっていれば作り直す）
        let resend = r.send.as_ref().is_some_and(|s| s.resend);
        let mut st = match current_send(&r) {
            Some(s) => s.clone(),
            None => {
                let fresh = SendState::new(&rip_id, resend);
                store
                    .update(id, |cur| {
                        if cur.rip_id != rip_id {
                            return Err(Error::State(format!("盤 {id} の取り込みが変わりました")));
                        }
                        cur.send = Some(fresh.clone());
                        Ok(())
                    })
                    .map_err(|_| Halt::Abandoned)?;
                fresh
            }
        };
        *rip_id_out = Some(rip_id.clone());
        if (self.cfg.busy)().as_ref() == Some(id) {
            return Err(failure(FailureKind::Conflict, BUSY_MESSAGE));
        }
        if r.state != RipState::Done || r.artifacts == 0 {
            return Err(failure(FailureKind::Conflict, NOT_DONE_MESSAGE));
        }
        if st.placed_or_approved() {
            return Err(failure(FailureKind::AlreadyPlaced, PLACED_MESSAGE));
        }
        let disc_total: u64 = r.tracks.iter().map(|t| t.size).sum();

        let (manifest, hashes) = build_manifest(store, &r, &st.hashes)?;
        st = self.mutate(id, &rip_id, |s| {
            s.hashes = hashes;
            s.phase = SendPhase::Sending;
            s.failure = None;
        })?;
        self.emit_view(true);

        let server = (self.cfg.server)()?;
        let begin = BeginRequest {
            manifest: manifest.clone(),
            resend: st.resend,
        };
        let s = self.retry(id, shutdown, || server.rip_begin(&begin))?;
        let now = now_epoch();
        st = self.mutate(id, &rip_id, |st| {
            // 新しい世代（破棄の後の送り直し）・受け取り中の世代（まだ何も公開していない。受信記録が
            // 整理されて作り直されると世代番号は前と同じ 1 になりうる）: 前の下書きの控えは使わない
            if s.generation != st.generation || s.state == ServerRipState::Receiving {
                st.confirmed_draft = None;
                st.publish_draft_sha256 = None;
            }
            st.generation = s.generation;
            // 送り直しの指示は begin に答えが返った時点で使い終わる（応答を失った後の続きは既存を返させる）
            st.resend = false;
            apply_begin(st, &s, now);
        })?;
        let mut received: HashMap<String, u64> = HashMap::new();
        let status = match s.state {
            ServerRipState::Receiving => {
                let Some(generation) = st.generation else {
                    return Err(failure(
                        FailureKind::Server,
                        "サーバが受信の世代を返しませんでした",
                    ));
                };
                let job = Job {
                    id,
                    rip_id: &rip_id,
                    generation,
                    manifest: &manifest,
                    artifacts: r.artifacts,
                    shutdown,
                    server: &*server,
                };
                self.transfer(&job, s, &mut received)?
            }
            ServerRipState::Unknown => {
                return Err(failure(
                    FailureKind::Server,
                    "サーバが受信記録を作りませんでした",
                ))
            }
            // 公開済み（承認待ち・承認済み・配置済み・破棄・確かめられない）: 状態は last_status に反映済み
            _ => s,
        };
        self.finish_sent(id, &rip_id, &status)?;
        self.set_credit(id, disc_total);
        Ok(())
    }

    /// 受け取り中の件: 残りのチャンクを送り、照合を待って公開する。返り値は公開の後の状態
    fn transfer(
        &self,
        job: &Job<'_>,
        begun: RipStatus,
        received: &mut HashMap<String, u64>,
    ) -> std::result::Result<RipStatus, Halt> {
        let mut status = begun;
        for _ in 0..TRANSFER_ROUNDS {
            // 受け取り済みの分は送った分に数える（前に数えた分とは差分だけ）
            received.clear();
            for f in &status.files {
                received.insert(f.name.clone(), f.received.min(f.total));
            }
            self.report(job.id, received);
            for mf in &job.manifest.files {
                let p = status.files.iter().find(|f| f.name == mf.name);
                let at = p.map_or(0, |f| f.received);
                let verify = p.map_or(FileVerify::Pending, |f| f.verify.clone());
                self.upload_file(job, mf, at, &verify, received)?;
            }
            match self.wait_verified(job)? {
                Verified::All(s) => return self.publish(job, s),
                // 照合の後に受け取り済みが減っていた（サーバが作り直した）: 残りを送り直す
                Verified::Incomplete(s) => status = s,
                // ほかの経路で公開済みになった
                Verified::Published(s) => return Ok(s),
            }
        }
        Err(failure(FailureKind::Server, "サーバの受け取りが揃いません"))
    }

    /// 1 ファイルの残りを `received` から送る
    fn upload_file(
        &self,
        job: &Job<'_>,
        mf: &ManifestFile,
        received: u64,
        verify: &FileVerify,
        progress: &mut HashMap<String, u64>,
    ) -> std::result::Result<(), Halt> {
        let id = job.id;
        if mf.size == 0 {
            // 空のファイルは offset 0 の空の要求でしか揃わない（切り詰める中身も無いので安全）
            if received == 0 && *verify == FileVerify::Pending {
                if self.stopped(id, job.shutdown) {
                    return Err(Halt::Paused);
                }
                self.retry(id, job.shutdown, || {
                    job.server
                        .rip_chunk(job.rip_id, job.generation, &mf.name, 0, &[])
                })?;
            }
            return Ok(());
        }
        if received >= mf.size {
            return Ok(());
        }
        let path = self
            .cfg
            .store
            .artifact_dir(id, job.artifacts)
            .join(&mf.name);
        let mut file = std::fs::File::open(&path)?;
        let mut buf = vec![0u8; AGENT_CHUNK];
        let mut pos = received;
        let mut misses = 0u32;
        while pos < mf.size {
            if self.stopped(id, job.shutdown) {
                return Err(Halt::Paused);
            }
            let n = (mf.size - pos).min(AGENT_CHUNK as u64) as usize;
            file.seek(SeekFrom::Start(pos))?;
            file.read_exact(&mut buf[..n])?;
            let started = Instant::now();
            let res = self.retry(id, job.shutdown, || {
                match job
                    .server
                    .rip_chunk(job.rip_id, job.generation, &mf.name, pos, &buf[..n])
                {
                    // 受け取り済みの位置の食い違いはやり直しの外で扱う
                    Err(Error::Rip {
                        status: 409,
                        ref code,
                        received: Some(at),
                        ..
                    }) if code == "offset" => Ok(Err(at)),
                    other => other.map(Ok),
                }
            })?;
            let next = match res {
                Ok(resp) => {
                    misses = 0;
                    let mut g = self.lock();
                    g.samples
                        .push_back((Instant::now(), n as u64, started.elapsed()));
                    let now = Instant::now();
                    while g
                        .samples
                        .front()
                        .is_some_and(|(at, _, _)| now.duration_since(*at) > SPEED_WINDOW)
                    {
                        g.samples.pop_front();
                    }
                    resp.received
                }
                Err(at) => {
                    misses += 1;
                    if misses > OFFSET_RETRIES || at > mf.size {
                        return Err(failure(
                            FailureKind::Server,
                            format!("{} の受け取り済みの位置が定まりません", mf.name),
                        ));
                    }
                    at
                }
            };
            pos = next;
            progress.insert(mf.name.clone(), pos.min(mf.size));
            self.report(id, progress);
            self.emit_view(false);
        }
        Ok(())
    }

    /// 全ファイルの照合を問い合わせで待つ（最初はすぐ、以後 `VERIFY_POLL` おき）
    fn wait_verified(&self, job: &Job<'_>) -> std::result::Result<Verified, Halt> {
        let ids = [job.rip_id.to_owned()];
        loop {
            let list = self.retry(job.id, job.shutdown, || job.server.rip_status(&ids))?;
            let Some(s) = list.into_iter().find(|s| s.rip_id == job.rip_id) else {
                return Err(failure(
                    FailureKind::Server,
                    "サーバが状態を返しませんでした",
                ));
            };
            let now = now_epoch();
            self.mutate(job.id, job.rip_id, |st| {
                apply_status(st, &s, now);
            })?;
            if s.state == ServerRipState::Unknown {
                return Err(failure(
                    FailureKind::Server,
                    "送っている間にサーバの受信記録が無くなりました。もう一度送ってください",
                ));
            }
            if s.state != ServerRipState::Receiving {
                return Ok(Verified::Published(s));
            }
            if s.generation != Some(job.generation) {
                return Err(failure(
                    FailureKind::Conflict,
                    "サーバで受信の世代が変わりました",
                ));
            }
            if let Some(f) = job.manifest.files.iter().find(|mf| {
                s.files
                    .iter()
                    .any(|f| f.name == mf.name && matches!(f.verify, FileVerify::Failed { .. }))
            }) {
                return Err(failure(
                    FailureKind::VerifyMismatch,
                    format!("サーバでの照合が一致しませんでした（{}）", f.name),
                ));
            }
            let verified = job.manifest.files.iter().all(|mf| {
                s.files
                    .iter()
                    .any(|f| f.name == mf.name && f.verify == FileVerify::Verified)
            });
            if verified {
                return Ok(Verified::All(s));
            }
            let incomplete = job.manifest.files.iter().any(|mf| {
                s.files
                    .iter()
                    .find(|f| f.name == mf.name)
                    .is_none_or(|f| f.received < mf.size)
            });
            if incomplete {
                return Ok(Verified::Incomplete(s));
            }
            if self.pause_for(job.id, job.shutdown, VERIFY_POLL) {
                return Err(Halt::Paused);
            }
        }
    }

    /// 公開する。送ろうとした下書きのハッシュを先に disc.json へ書く（届いた証拠にはしない）
    fn publish(&self, job: &Job<'_>, _verified: RipStatus) -> std::result::Result<RipStatus, Halt> {
        if self.stopped(job.id, job.shutdown) {
            return Err(Halt::Paused);
        }
        let store = &self.cfg.store;
        let r = store.load(job.id)?;
        let d = store.load_draft(job.id)?;
        let req = build_publish(store, &r, &d, job.generation)?;
        let sha = draft_sha256(&d.metadata);
        self.mutate(job.id, job.rip_id, |st| {
            st.phase = SendPhase::Publishing;
            st.publish_draft_sha256 = Some(sha);
        })?;
        self.emit_view(true);
        let s = self.retry(job.id, job.shutdown, || {
            job.server.rip_publish(job.rip_id, &req)
        })?;
        Ok(s)
    }

    /// Sent にする。応答の下書きがあれば `apply_draft`（無ければ控えはそのまま）
    fn finish_sent(
        &self,
        id: &DiscId,
        rip_id: &str,
        s: &RipStatus,
    ) -> std::result::Result<(), Halt> {
        let now = now_epoch();
        self.mutate(id, rip_id, |st| {
            apply_status(st, s, now);
            if let (Some(g), Some(d)) = (s.generation, s.draft.as_ref()) {
                apply_draft(st, g, d.rev, &d.sha256);
            }
            st.phase = SendPhase::Sent;
            st.failure = None;
        })?;
        Ok(())
    }

    /// 回線の失敗だけを `retry_delays` の間隔でやり直す
    fn retry<T>(
        &self,
        id: &DiscId,
        shutdown: &CancellationToken,
        mut f: impl FnMut() -> Result<T>,
    ) -> std::result::Result<T, Halt> {
        let mut delays = self.cfg.retry_delays.iter();
        loop {
            match f() {
                Ok(v) => return Ok(v),
                Err(Error::Network(m)) => {
                    match delays.next() {
                        Some(d) => {
                            eprintln!("警告: 盤 {id} の送信で回線が切れました（{m}）。{d:?} 後にやり直します");
                            if self.pause_for(id, shutdown, *d) {
                                return Err(Halt::Paused);
                            }
                        }
                        None => return Err(classify(Error::Network(m))),
                    }
                }
                Err(e) => return Err(classify(e)),
            }
        }
    }

    /// `d` だけ待つ。途中で止められたら true
    fn pause_for(&self, id: &DiscId, shutdown: &CancellationToken, d: Duration) -> bool {
        let until = Instant::now() + d;
        loop {
            if self.stopped(id, shutdown) {
                return true;
            }
            let now = Instant::now();
            if now >= until {
                return false;
            }
            std::thread::sleep((until - now).min(Duration::from_millis(100)));
        }
    }
}
