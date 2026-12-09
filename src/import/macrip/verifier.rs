//! 照合係（計画 5 Task 3）。揃ったファイルの照合を要求の外で、API プロセスの中で同時に 1 つずつ行う。
//!
//! 全デコードは長い 1 トラックや遅い NAS では Cloudflare の 1 要求 100 秒を超えうるので、最後のチャンクの
//! 要求は「受け取った・照合を待つ」とだけ返し、照合はここで進める。状態は受信記録に永続化するので、
//! 再起動しても応答が失われても同じ答えになる:
//!
//! 1. 鍵の中で、ファイルが Complete（または積み直された Verifying）なら Verifying を書く
//! 2. 鍵の外で照合（`spawn_blocking`）
//! 3. 鍵の中で読み直し、世代とファイルの状態が Verifying のまま（マニフェストも同じ）なら、通れば Verified、
//!    通らなければ同じ鍵の中で ① Resetting を書く → ② `NN.flac` を `.part` へ rename → ③ `.part` を長さ 0 に
//!    切り詰めて sync → ④ Failed を書く。その間に送り直し（begin でのマニフェストの差し替え）があって状態が
//!    変わっていたら結果を捨てる
//!
//! どこで止まっても、次に触れたとき（[`super::repair_files`]）か起動時の [`MacRipVerifier::sweep`] で進む

use std::collections::{HashMap, VecDeque};
use std::fs::File;
use std::sync::{Arc, Mutex, MutexGuard};

use spindle_cd::sendproto::{is_rip_id, ManifestFile};
use tokio::sync::Notify;

use super::receipt::{
    with_receipt, with_receipt_staged, FileState, Generation, MacRipError, MacRipLocks, Receipt,
    RECEIPT_PREFIX,
};
use super::receive::{
    final_path, is_open, rename_final_back, repair_files, repair_one, truncate_part,
};
use super::verify::VerifyFailure;
use crate::fsroot::{FileKind, RootDir};

/// 照合の依頼（どの世代のどのファイルか）
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct VerifyTicket {
    pub rip_id: String,
    pub generation: u32,
    pub name: String,
}

/// 照合の関数（本番は [`super::verify_file`]、試験は止められる偽物）
pub type VerifyFn = Arc<dyn Fn(File, &ManifestFile) -> Result<(), VerifyFailure> + Send + Sync>;

/// 照合係の失敗側（戻し）の障害注入の位置（[`MacRipVerifier::with_fault`]）。注入した所でその照合を
/// 打ち切る（その時点で落ちたのと同じ）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResetStep {
    /// ① Resetting を書いた直後
    AfterResettingSaved,
    /// ② `NN.flac` を `.part` へ rename した直後
    AfterRename,
    /// ③ `.part` を長さ 0 にして sync した直後
    AfterTruncate,
    /// ④ Failed を書いた直後
    AfterFailedSaved,
}

/// 同じ札で照合が続けて完了しなかったら照合の失敗にする回数
pub const MAX_STRIKES: u32 = 3;

/// 続けて完了しなかった照合の記録
struct Strikes {
    count: u32,
    entry: ManifestFile,
}

/// 完了しなかった照合の試行。`entry` はその試行が対象にしたマニフェストのエントリ（分かる前に失敗したら None）
struct Aborted {
    entry: Option<ManifestFile>,
    error: MacRipError,
}

impl Aborted {
    fn new(entry: Option<ManifestFile>, error: MacRipError) -> Self {
        Self { entry, error }
    }
}

type ResetFault = Arc<dyn Fn(ResetStep) -> bool + Send + Sync>;

#[derive(Default)]
struct Queue {
    pending: VecDeque<VerifyTicket>,
    active: Option<VerifyTicket>,
    /// 処理の task が動いている
    running: bool,
}

struct Inner {
    inbox: Arc<RootDir>,
    locks: MacRipLocks,
    verify: VerifyFn,
    fault: Option<ResetFault>,
    queue: Mutex<Queue>,
    /// 札ごとの、照合が続けて完了しなかった（I/O・task の失敗・panic）回数と、その試行のマニフェストの
    /// エントリ。エントリが変わったら（begin での差し替え）数え直す。プロセスの中だけ
    strikes: Mutex<HashMap<VerifyTicket, Strikes>>,
    /// 待ち行列が空になって処理の task が止まったときに起こす
    idle: Notify,
}

/// 照合係。`AppState` で 1 つを共有する（clone は同じ待ち行列を指す）
#[derive(Clone)]
pub struct MacRipVerifier {
    inner: Arc<Inner>,
}

impl std::fmt::Debug for MacRipVerifier {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MacRipVerifier").finish_non_exhaustive()
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn join_error(e: tokio::task::JoinError) -> MacRipError {
    MacRipError::Io(std::io::Error::other(format!("照合の task が失敗: {e}")))
}

fn fault_error() -> MacRipError {
    MacRipError::Io(std::io::Error::other("fault"))
}

impl MacRipVerifier {
    pub fn new(inbox: Arc<RootDir>, locks: MacRipLocks, verify: VerifyFn) -> Self {
        Self {
            inner: Arc::new(Inner {
                inbox,
                locks,
                verify,
                fault: None,
                queue: Mutex::new(Queue::default()),
                strikes: Mutex::new(HashMap::new()),
                idle: Notify::new(),
            }),
        }
    }

    /// 失敗側の障害注入を付けた照合係を作る（試験用。[`Self::new`] の直後に呼ぶ。待ち行列は新しくなる）
    pub fn with_fault(self, fault: impl Fn(ResetStep) -> bool + Send + Sync + 'static) -> Self {
        Self {
            inner: Arc::new(Inner {
                inbox: self.inner.inbox.clone(),
                locks: self.inner.locks.clone(),
                verify: self.inner.verify.clone(),
                fault: Some(Arc::new(fault)),
                queue: Mutex::new(Queue::default()),
                strikes: Mutex::new(HashMap::new()),
                idle: Notify::new(),
            }),
        }
    }

    /// 照合を積む。待ち行列にある同じ札は 1 つにまとめる。処理中の札と同じものは積む（処理中の結果が
    /// 送り直しで捨てられたとき、その後に揃ったファイルを照合するため。済んだものは状態を見て捨てる）。
    /// tokio の実行時の中で呼ぶ（無ければ積むだけで、次に実行時の中で積む・待つときに動き出す）
    pub fn submit(&self, t: VerifyTicket) {
        let mut q = lock(&self.inner.queue);
        if !q.pending.contains(&t) {
            q.pending.push_back(t);
        }
        self.kick(&mut q);
    }

    /// 札 `t` を今処理しているか
    pub fn is_active(&self, t: &VerifyTicket) -> bool {
        lock(&self.inner.queue).active.as_ref() == Some(t)
    }

    /// 待ち行列が空で、処理中のものも無くなるまで待つ
    pub async fn wait_idle(&self) {
        loop {
            let notified = self.inner.idle.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let mut q = lock(&self.inner.queue);
                if !q.running && q.pending.is_empty() {
                    return;
                }
                self.kick(&mut q);
            }
            notified.await;
        }
    }

    /// 起動時の一巡: Inbox 直下の受信記録ごとに、最新の世代へ [`repair_files`] を当て、照合を積み直す
    /// （Complete と、再起動で処理が失われた Verifying）。止まっていた戻し（Resetting）もここで済む
    pub async fn sweep(&self) {
        let inner = self.inner.clone();
        match tokio::task::spawn_blocking(move || sweep_blocking(&inner)).await {
            Ok(tickets) => {
                for t in tickets {
                    self.submit(t);
                }
            }
            Err(e) => tracing::warn!("Mac の取り込みの起動時の一巡が失敗: {e}"),
        }
    }

    /// 処理の task が止まっていて積んだものがあれば動かす
    fn kick(&self, q: &mut Queue) {
        if q.running || q.pending.is_empty() {
            return;
        }
        match tokio::runtime::Handle::try_current() {
            Ok(h) => {
                q.running = true;
                let me = self.clone();
                h.spawn(async move { me.run().await });
            }
            Err(_) => tracing::debug!("照合係を動かす実行時が無い（次に積む・待つときに動かす）"),
        }
    }

    async fn run(self) {
        loop {
            let t = {
                let mut q = lock(&self.inner.queue);
                match q.pending.pop_front() {
                    Some(t) => {
                        q.active = Some(t.clone());
                        t
                    }
                    None => {
                        q.running = false;
                        q.active = None;
                        drop(q);
                        self.inner.idle.notify_waiters();
                        return;
                    }
                }
            };
            match self.process(&t).await {
                Ok(()) => {
                    lock(&self.inner.strikes).remove(&t);
                }
                Err(a) => self.strike(&t, a).await,
            }
            lock(&self.inner.queue).active = None;
        }
    }

    /// 照合が完了しなかった（I/O・task の失敗・panic）。状態は受信記録に残っている（Verifying / Resetting）
    /// ので、次に触れたときに積み直る・戻しが進む。ただし同じ札・同じマニフェストのエントリで [`MAX_STRIKES`] 回
    /// 続いたら、いつまでも Verifying のままにしないよう、照合の失敗（Decode）として通常の戻し（Resetting → Failed）を
    /// 行う。戻しは受信記録のエントリがその試行のものと一致するときだけ（begin で差し替えられた新しいファイルには
    /// 当てない）。エントリが分からない試行（前段の前で失敗）は数えるだけで、戻しには使わない
    async fn strike(&self, t: &VerifyTicket, a: Aborted) {
        let e = a.error;
        tracing::warn!(
            "Mac の取り込み {} 世代 {} の {} の照合を中断: {e}",
            t.rip_id,
            t.generation,
            t.name
        );
        let Some(entry) = a.entry else {
            return;
        };
        let n = {
            let mut s = lock(&self.inner.strikes);
            let st = s.entry(t.clone()).or_insert_with(|| Strikes {
                count: 0,
                entry: entry.clone(),
            });
            if st.entry != entry {
                *st = Strikes {
                    count: 0,
                    entry: entry.clone(),
                };
            }
            st.count += 1;
            st.count
        };
        if n < MAX_STRIKES {
            return;
        }
        lock(&self.inner.strikes).remove(t);
        let failure = VerifyFailure::Decode(format!(
            "照合が {MAX_STRIKES} 回続けて完了しませんでした（最後: {e}）"
        ));
        let inner = self.inner.clone();
        let tt = t.clone();
        let r =
            tokio::task::spawn_blocking(move || finish(&inner, &tt, &entry, true, Err(failure)))
                .await;
        match r.map_err(join_error).and_then(|r| r) {
            Ok(()) => {}
            Err(e) => tracing::warn!(
                "Mac の取り込み {} 世代 {} の {} を照合の失敗にできない（次に触れたときに戻しが進む）: {e}",
                t.rip_id,
                t.generation,
                t.name
            ),
        }
    }

    /// 札の、照合が続けて完了しなかった回数（試験用）
    #[doc(hidden)]
    pub fn strikes(&self, t: &VerifyTicket) -> u32 {
        lock(&self.inner.strikes).get(t).map_or(0, |s| s.count)
    }

    async fn process(&self, t: &VerifyTicket) -> Result<(), Aborted> {
        let inner = self.inner.clone();
        let tt = t.clone();
        let started = tokio::task::spawn_blocking(move || start(&inner, &tt))
            .await
            .map_err(|e| Aborted::new(None, join_error(e)))??;
        let Some((file, mf)) = started else {
            return Ok(());
        };
        let verify = self.inner.verify.clone();
        let expect = mf.clone();
        let result = match tokio::task::spawn_blocking(move || verify(file, &expect)).await {
            Ok(r) => r,
            Err(e) => return Err(Aborted::new(Some(mf), join_error(e))),
        };
        if let Err(VerifyFailure::Io(msg)) = &result {
            // 読み取りの一時的な失敗はファイルの不良ではない。戻さず Verifying のまま残す（積み直しで照合し直す）
            let e = MacRipError::Io(std::io::Error::other(msg.clone()));
            return Err(Aborted::new(Some(mf), e));
        }
        let inner = self.inner.clone();
        let tt = t.clone();
        let entry = mf.clone();
        match tokio::task::spawn_blocking(move || finish(&inner, &tt, &entry, false, result)).await
        {
            Ok(Ok(())) => Ok(()),
            Ok(Err(e)) => Err(Aborted::new(Some(mf), e)),
            Err(e) => Err(Aborted::new(Some(mf), join_error(e))),
        }
    }
}

/// 札の世代が最新で受け取り中ならその位置
fn target_generation(r: &Receipt, generation: u32) -> Option<usize> {
    let (i, g) = r
        .generations
        .iter()
        .enumerate()
        .max_by_key(|(_, g)| g.generation)?;
    (g.generation == generation && is_open(g)).then_some(i)
}

fn record_position(g: &Generation, name: &str) -> Option<usize> {
    g.files.iter().position(|f| f.name == name)
}

/// 照合の前段（鍵の中）: 復旧の規則を当て、Complete / Verifying なら Verifying を書いて `NN.flac` を開く。
/// 照合しなくてよい（状態が変わった・世代が古い）なら `None`
/// 失敗したときも、対象にしたマニフェストのエントリが分かっていれば添える
fn start(inner: &Inner, t: &VerifyTicket) -> Result<Option<(File, ManifestFile)>, Aborted> {
    let inbox = inner.inbox.as_ref();
    let mut seen: Option<ManifestFile> = None;
    with_receipt(inbox, &inner.locks, &t.rip_id, |cur| {
        let Some(r) = cur.as_mut() else {
            return Ok(None);
        };
        let Some(gi) = target_generation(r, t.generation) else {
            return Ok(None);
        };
        let g = &mut r.generations[gi];
        let Some(mf) = g.manifest.files.iter().find(|f| f.name == t.name).cloned() else {
            return Ok(None);
        };
        let Some(i) = record_position(g, &t.name) else {
            return Ok(None);
        };
        seen = Some(mf.clone());
        let state = repair_one(inbox, &t.rip_id, t.generation, &mf, &g.files[i].state)?;
        let go = matches!(state, FileState::Complete | FileState::Verifying);
        g.files[i].state = state;
        if !go {
            return Ok(None);
        }
        let file = inbox.open_file(&final_path(&t.rip_id, t.generation, &t.name)?)?;
        g.files[i].state = FileState::Verifying;
        Ok(Some((file, mf)))
    })
    .map_err(|e| Aborted::new(seen.take(), e))
}

/// 照合の後段（鍵の中）: 受信記録のエントリが試行の `mf` と同じで、状態が Verifying のままなら結果を書く。
/// 通らなければ ①〜④ で空の `.part` へ戻す。`forced`（続けて完了しなかったための失敗）は、Verifying を
/// 書く前に止まり続けた Complete にも当てる
fn finish(
    inner: &Inner,
    t: &VerifyTicket,
    mf: &ManifestFile,
    forced: bool,
    result: Result<(), VerifyFailure>,
) -> Result<(), MacRipError> {
    let inbox = inner.inbox.as_ref();
    let fault = |s: ResetStep| inner.fault.as_ref().is_some_and(|f| f(s));
    with_receipt_staged(inbox, &inner.locks, &t.rip_id, |cur, saver| {
        let Some(r) = cur.as_mut() else {
            return Ok(());
        };
        let Some(gi) = target_generation(r, t.generation) else {
            return Ok(());
        };
        let g = &r.generations[gi];
        let entry = g.manifest.files.iter().find(|f| f.name == t.name);
        if entry != Some(mf) {
            return Ok(());
        }
        let Some(i) = record_position(g, &t.name) else {
            return Ok(());
        };
        let applies = match &g.files[i].state {
            FileState::Verifying => true,
            FileState::Complete => forced,
            _ => false,
        };
        if !applies {
            // 照合の間に送り直された（または別の処理が先に進めた）。古い結果は捨てる
            return Ok(());
        }
        let reason = match result {
            Ok(()) => {
                r.generations[gi].files[i].state = FileState::Verified;
                return Ok(());
            }
            Err(f) => f.to_string(),
        };
        tracing::warn!(
            "Mac の取り込み {} 世代 {} の {} の照合が通らない: {reason}",
            t.rip_id,
            t.generation,
            t.name
        );
        // ① 戻し途中を先に永続化する（どこで止まっても戻し途中と分かる）
        r.generations[gi].files[i].state = FileState::Resetting {
            reason: reason.clone(),
        };
        saver.save(r)?;
        if fault(ResetStep::AfterResettingSaved) {
            return Err(fault_error());
        }
        // ② NN.flac → NN.flac.part
        rename_final_back(inbox, &t.rip_id, t.generation, &t.name)?;
        if fault(ResetStep::AfterRename) {
            return Err(fault_error());
        }
        // ③ .part を長さ 0 に
        truncate_part(inbox, &t.rip_id, t.generation, &t.name)?;
        if fault(ResetStep::AfterTruncate) {
            return Err(fault_error());
        }
        // ④ Failed
        r.generations[gi].files[i].state = FileState::Failed { reason };
        saver.save(r)?;
        if fault(ResetStep::AfterFailedSaved) {
            return Err(fault_error());
        }
        Ok(())
    })
}

fn sweep_blocking(inner: &Inner) -> Vec<VerifyTicket> {
    let inbox = inner.inbox.as_ref();
    let entries = match inbox.read_dir(None) {
        Ok(e) => e,
        Err(e) => {
            tracing::warn!("Inbox を一覧できない（Mac の取り込みの一巡を飛ばす）: {e}");
            return Vec::new();
        }
    };
    let mut tickets = Vec::new();
    for e in entries {
        if e.kind != FileKind::Dir {
            continue;
        }
        let Some(rip_id) = e
            .name
            .to_str()
            .and_then(|n| n.strip_prefix(RECEIPT_PREFIX))
            .filter(|id| is_rip_id(id))
        else {
            continue;
        };
        let r = with_receipt(inbox, &inner.locks, rip_id, |cur| {
            match cur.as_mut().and_then(Receipt::latest_mut) {
                Some(g) => repair_files(inbox, g),
                None => Ok(Vec::new()),
            }
        });
        match r {
            Ok(ts) => tickets.extend(ts),
            Err(e) => tracing::warn!("Mac の取り込み {rip_id} の復旧が失敗: {e}"),
        }
    }
    tickets
}
