//! 受信記録 `<Inbox>/.spindle-macrip-<rip_id>/rip.json` と rip_id ごとの鍵（計画 5 Task 2）。
//!
//! ```text
//! <Inbox>/.spindle-macrip-<rip_id>/
//!   rip.json   Receipt（正）
//!   g<N>/      世代 N の受け取り中のファイル（NN.flac.part → 揃ったら NN.flac）。
//!              公開でこのディレクトリごと CD/… へ rename する
//! ```
//!
//! - 読み書きは必ず [`with_receipt`] の鍵の中で行う（同時の begin・チャンク・公開・GC が更新を失わない）。
//!   これはファイルの排他ロックではない（不変条件 5。spindle だけの隠しディレクトリ）
//! - 書き込みは tmp + fsync + rename（[`RootDir::create_tmp`] → [`RootDir::replace_file`]）
//! - 書くたびに `seq` を 1 上げる。状態の問い合わせの応答に載せ、agent が古い応答を捨てる順序づけに使う

use std::cell::RefCell;
use std::collections::HashMap;
use std::io::{Read, Write};
use std::sync::{Arc, Mutex, MutexGuard};

use serde::{Deserialize, Serialize};
use spindle_cd::sendproto::{is_rip_id, RipManifest};

use crate::domain::relpath::{RelPath, RelPathError};
use crate::fsroot::{FileKind, FsError, RootDir};

/// 受信記録のディレクトリ名の前置き（`.spindle-macrip-<rip_id>`）
pub const RECEIPT_PREFIX: &str = ".spindle-macrip-";
/// 受信記録のファイル名
pub const RECEIPT_NAME: &str = "rip.json";
/// 受信記録の形式の版
pub const RECEIPT_VERSION: u32 = 1;

#[derive(Debug, thiserror::Error)]
pub enum MacRipError {
    #[error("要求が不正: {0}")]
    BadRequest(String),
    /// 受信記録が別の端末のもの
    #[error("別の端末が送った取り込みには触れない")]
    Owner,
    /// 同じ rip_id で中身（content_sha256）が違う
    #[error("同じ取り込みの ID で中身が違う")]
    ContentMismatch,
    #[error("前に送った件がまだ Inbox にある")]
    StillInInbox,
    #[error("前に送った件はもう Library に配置済み")]
    AlreadyPlaced,
    /// 受信記録の無い盤の PCM の MD5 が全部 Library にある（Mac から一度も送っていない盤でも出る）。
    /// 応答の code は [`MacRipError::AlreadyPlaced`] と同じ `already_placed`
    #[error("同じ音声の盤がもう Library にあります（サーバで取り込み済みなど）")]
    LibraryHasAudio,
    /// 要求の世代が今の世代と合わない
    #[error("世代が合わない")]
    Generation,
    #[error("送信位置が合わない（受け取り済み {received} バイト）")]
    Offset { received: u64 },
    #[error("上限を超える: {0}")]
    TooLarge(String),
    #[error("空き容量が足りない")]
    NoSpace,
    #[error("まだ全部のファイルが揃って照合を通っていない")]
    NotComplete,
    /// 前に送った件がどうなったかサーバで確かめられない（DB の作り直し前など）。破棄とはみなさない
    #[error("前に送った件の状態をサーバで確かめられない")]
    Uncertain,
    #[error("まだ公開していない")]
    NotPublished,
    #[error(transparent)]
    Fs(#[from] FsError),
    #[error("I/O エラー: {0}")]
    Io(#[from] std::io::Error),
    #[error("受信記録が読めない: {0}")]
    Json(#[from] serde_json::Error),
    /// 状態の算出・却下の記録と遷移の途中の DB の失敗（大きいので箱に入れる）
    #[error(transparent)]
    Db(Box<crate::db::DbError>),
}

impl From<crate::db::DbError> for MacRipError {
    fn from(e: crate::db::DbError) -> Self {
        MacRipError::Db(Box::new(e))
    }
}

impl From<RelPathError> for MacRipError {
    fn from(e: RelPathError) -> Self {
        MacRipError::BadRequest(e.to_string())
    }
}

/// 受信記録（`rip.json`）。状態の正
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Receipt {
    pub version: u32,
    pub rip_id: String,
    /// 送った端末（`devices.uuid`）。別の端末の要求は [`MacRipError::Owner`]
    pub device_uuid: String,
    pub content_sha256: String,
    pub created_at: i64,
    pub updated_at: i64,
    /// 世代の番号の昇順
    pub generations: Vec<Generation>,
    /// 受信記録を GC が消す予定に入れた時刻（公開した件が Inbox から消えた時刻など）
    pub gone_at: Option<i64>,
    /// [`with_receipt`] が書くたびに 1 つ上げる単調な版
    #[serde(default)]
    pub seq: u64,
}

impl Receipt {
    /// 最新の世代（番号が最大のもの）
    pub fn latest(&self) -> Option<&Generation> {
        self.generations.iter().max_by_key(|g| g.generation)
    }

    /// 最新の世代（可変）
    pub fn latest_mut(&mut self) -> Option<&mut Generation> {
        self.generations.iter_mut().max_by_key(|g| g.generation)
    }
}

/// 1 つのファイルの受け取りの状態。遷移と復旧の規則は Task 3
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileState {
    Receiving,
    Complete,
    Verifying,
    Verified,
    Resetting { reason: String },
    Failed { reason: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileRecord {
    pub name: String,
    pub state: FileState,
}

/// 1 回の送信（世代）。破棄の後の送り直しで次の世代を作る
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Generation {
    pub generation: u32,
    pub created_at: i64,
    pub updated_at: i64,
    pub manifest: RipManifest,
    pub files: Vec<FileRecord>,
    /// 公開の途中（rename 先を決めた後）。公開し終えたら `published` に移る
    pub publishing_to: Option<String>,
    pub published: Option<Published>,
    /// 公開した件がサーバで却下・破棄要求されたことの記録（Task 5）。再開で消す
    pub rejected_at: Option<i64>,
    /// 受信途中のまま放置されて破棄扱いにした時刻（途中のファイルは GC が消す）
    pub abandoned_at: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Published {
    /// Inbox からの相対の公開先（`CD/…`）
    pub rel_dir: String,
    pub published_at: i64,
    /// 公開先のサイドカーが自分の公開（`mac` の rip_id と世代）だと確かめて記録したか。rename の後・記録の前に
    /// 落ち、やり直しの時には公開先が消えていた・別の件に置き換わっていたときは `false`（世代のディレクトリを
    /// 動かすのは公開の rename だけなので公開は済んでいるが、その場所の今の件は自分のものと限らない）。
    /// `false` の rel_dir にある Inbox の行は、サイドカーが自分のものと合うときだけ信じる（Task 5）。
    /// これより前の記録には無い（確かめて記録したものとして `true`）
    #[serde(default = "default_true")]
    pub target_confirmed: bool,
}

fn default_true() -> bool {
    true
}

/// rip_id ごとの鍵。`AppState`・ジョブ・GC で 1 つを共有する（clone は同じ表を指す）。
/// std の Mutex なので `spawn_blocking` の中で取る
#[derive(Debug, Clone, Default)]
pub struct MacRipLocks(Arc<Mutex<HashMap<String, Arc<Mutex<LockState>>>>>);

/// 鍵の項が持つプロセス内の状態
#[derive(Debug, Default)]
struct LockState {
    /// 受信記録の書き込みが tmp を作った後で失敗し、見えている `rip.json` の永続化が確かめられていない。
    /// 立っている間は、次の [`with_receipt`] が中身の変化の有無によらず書き直し、永続化できるまで Ok を返さない。
    /// プロセスの再起動で消える（そのときはディスクに残ったものが正）
    unsynced: bool,
}

impl MacRipLocks {
    /// 表の項の数（テスト用: 不正な id で表が太らないことを確かめる）
    #[doc(hidden)]
    pub fn entries(&self) -> usize {
        lock(&self.0).len()
    }

    /// 永続化を確かめられていない印が立っているか（テスト用）
    #[doc(hidden)]
    pub fn is_unsynced(&self, rip_id: &str) -> bool {
        lock(&self.0).get(rip_id).is_some_and(|e| lock(e).unsynced)
    }

    fn entry(&self, rip_id: &str) -> Arc<Mutex<LockState>> {
        let mut map = lock(&self.0);
        map.entry(rip_id.to_string()).or_default().clone()
    }
}

/// 鍵の項を取り、その状態を `f` に渡す（不正な id では表に項を作らない）
fn with_lock_state<T>(
    locks: &MacRipLocks,
    rip_id: &str,
    f: impl FnOnce(&mut LockState) -> Result<T, MacRipError>,
) -> Result<T, MacRipError> {
    check_rip_id(rip_id)?;
    let entry = locks.entry(rip_id);
    let mut guard = lock(&entry);
    f(&mut guard)
}

/// 毒された mutex も中身は小さな状態か表なので、そのまま使う（鍵の主な目的は直列化）
fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn check_rip_id(rip_id: &str) -> Result<(), MacRipError> {
    if is_rip_id(rip_id) {
        Ok(())
    } else {
        Err(MacRipError::BadRequest(format!(
            "取り込みの ID が不正: {rip_id:?}"
        )))
    }
}

/// 受信記録のディレクトリ（Inbox からの相対）。[`is_rip_id`] を通したものだけ
pub fn receipt_dir(rip_id: &str) -> Result<RelPath, MacRipError> {
    check_rip_id(rip_id)?;
    Ok(RelPath::parse(&format!("{RECEIPT_PREFIX}{rip_id}"))?)
}

/// 世代 `g` の受け取り中のファイルのディレクトリ（`g<N>`）
pub fn generation_dir(rip_id: &str, g: u32) -> Result<RelPath, MacRipError> {
    Ok(receipt_dir(rip_id)?.join(&format!("g{g}"))?)
}

fn receipt_path(rip_id: &str) -> Result<RelPath, MacRipError> {
    Ok(receipt_dir(rip_id)?.join(RECEIPT_NAME)?)
}

fn json_error(msg: String) -> MacRipError {
    MacRipError::Json(<serde_json::Error as serde::de::Error>::custom(msg))
}

/// 版だけを先に読む（新しい版の形が今の [`Receipt`] に合わなくても版の違いとして報せる）
#[derive(Deserialize)]
struct VersionProbe {
    version: Option<u32>,
}

/// 受信記録を読む。ディレクトリか `rip.json` が無ければ `None`（初回・GC の後・ディレクトリを作った直後の停止）。
/// 鍵の外で使うのは表示だけ
pub fn read_receipt(inbox: &RootDir, rip_id: &str) -> Result<Option<Receipt>, MacRipError> {
    let dir = receipt_dir(rip_id)?;
    match inbox.stat(&dir) {
        Ok(st) if st.kind == FileKind::Dir => {}
        Ok(_) => {
            return Err(MacRipError::BadRequest(format!(
                "{} がディレクトリでない",
                dir.as_str()
            )))
        }
        Err(FsError::NotFound) => return Ok(None),
        Err(e) => return Err(e.into()),
    }
    let mut file = match inbox.open_file(&receipt_path(rip_id)?) {
        Ok(f) => f,
        Err(FsError::NotFound) => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let mut buf = Vec::new();
    file.read_to_end(&mut buf)?;
    let probe: VersionProbe = serde_json::from_slice(&buf)?;
    if let Some(v) = probe.version.filter(|v| *v != RECEIPT_VERSION) {
        return Err(json_error(format!("対応しない受信記録の版 {v}")));
    }
    let r: Receipt = serde_json::from_slice(&buf)?;
    if r.rip_id != rip_id {
        return Err(json_error(format!(
            "受信記録の rip_id {:?} がディレクトリと合わない",
            r.rip_id
        )));
    }
    Ok(Some(r))
}

/// [`write_receipt`] の途中の段階。試験で故障を差し込む・段階を記録するためのもの
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WriteStep {
    /// 受信記録のディレクトリがある（作った直後を含む）
    DirReady,
    /// Inbox の root と受信記録のディレクトリを fsync した（`rip.json` が無かったときだけ。rename の前）
    ParentSynced,
    /// tmp に書いて fsync した（rename の前）
    TmpWritten,
    /// rename が済んだ（`rip.json` が見える）。受信記録のディレクトリの fsync の前
    Renamed,
    /// rename の後で受信記録のディレクトリを fsync した（永続化を確かめた）
    DirSynced,
}

type Hook<'a> = &'a dyn Fn(WriteStep) -> Result<(), MacRipError>;

fn no_hook(_: WriteStep) -> Result<(), MacRipError> {
    Ok(())
}

/// tmp + fsync + rename で書く（呼び出し側が鍵を持つ）。ディレクトリが無ければ作る。
/// `fresh`（書く前に `rip.json` が無かった）なら、**`rip.json` を rename で見せる前に** Inbox の root と
/// 受信記録のディレクトリを fsync し、受信記録のディレクトリのエントリを永続化しておく。こうすると
/// rename の後の fsync で失敗して `rip.json` が見えたままエラーになっても、親の永続化は済んでいて、
/// やり直しの状態（`fresh` が偽になる）に頼らない。ディレクトリだけ残って `rip.json` が無いときも
/// `fresh` なので、やり直しでも root を同期してから見せる。rename の後は毎回受信記録のディレクトリを
/// fsync し、それが済むまで Ok を返さない（rename と fsync の間の失敗の扱いは [`with_receipt`]）。
/// 失敗したら tmp を消す（消せなければ残す。`.spindle-tmp-*` は GC が片付ける）
fn write_receipt(
    inbox: &RootDir,
    r: &Receipt,
    fresh: bool,
    hook: Hook<'_>,
) -> Result<(), MacRipError> {
    let dir = receipt_dir(&r.rip_id)?;
    inbox.create_dir_all(&dir)?;
    hook(WriteStep::DirReady)?;
    if fresh {
        inbox.fsync_dir(None)?;
        inbox.fsync_dir(Some(&dir))?;
        hook(WriteStep::ParentSynced)?;
    }
    let bytes = serde_json::to_vec_pretty(r)?;
    let (tmp, mut file) = inbox.create_tmp(Some(&dir))?;
    let written = (|| -> Result<(), MacRipError> {
        file.write_all(&bytes)?;
        file.sync_all()?;
        hook(WriteStep::TmpWritten)?;
        inbox.rename_replace(&tmp, &receipt_path(&r.rip_id)?)?;
        hook(WriteStep::Renamed)?;
        inbox.fsync_dir(Some(&dir))?;
        hook(WriteStep::DirSynced)?;
        Ok(())
    })();
    drop(file);
    if let Err(e) = written {
        match inbox.unlink(&tmp) {
            Ok(()) | Err(FsError::NotFound) => {}
            Err(u) => tracing::warn!(
                "受信記録の tmp {} を消せない（GC に任せる）: {u}",
                tmp.as_str()
            ),
        }
        return Err(e);
    }
    Ok(())
}

/// rip_id ごとの鍵だけを取って `f` を走らせる（受信記録は読み書きしない）。受信記録が読めない・無いときにも
/// 同じ鍵で直列化したい処理（却下の記録・壊れた受信記録の GC など）が使う。不正な id では鍵の表に項を作らない
pub fn with_macrip_lock<T>(
    locks: &MacRipLocks,
    rip_id: &str,
    f: impl FnOnce() -> Result<T, MacRipError>,
) -> Result<T, MacRipError> {
    with_lock_state(locks, rip_id, |_| f())
}

/// 鍵の中で受信記録を読み、`f` で変え、変わっていれば `seq` を 1 上げて書く。`f` が Err なら書かない。
/// `updated_at` は進めない（進めるのは `f` の役目）。`f` が付けた `seq` は無視する。
/// 受信記録を消す（`Some` → `None`）ことはしない（消すのは GC だけ）。
///
/// 前の書き込みが tmp を作った後で失敗していたら（rename の後・ディレクトリの fsync の前の失敗を含む。
/// 見えている `rip.json` の永続化が確かめられていない）、中身が変わっていなくても書き直し、
/// 永続化できるまで Ok を返さない。同じ値でのやり直しを永続化なしの成功にしない
pub fn with_receipt<T>(
    inbox: &RootDir,
    locks: &MacRipLocks,
    rip_id: &str,
    f: impl FnOnce(&mut Option<Receipt>) -> Result<T, MacRipError>,
) -> Result<T, MacRipError> {
    with_receipt_impl(inbox, locks, rip_id, false, &no_hook, |r, _| f(r))
}

/// [`with_receipt`] と同じだが、`f` の後に受信記録があれば中身が変わっていなくても書き、`seq` を 1 上げる
/// （同じ秒・同じ値の書き込みでも、状態の問い合わせの順序づけを進めたいとき）
pub fn with_receipt_forced<T>(
    inbox: &RootDir,
    locks: &MacRipLocks,
    rip_id: &str,
    f: impl FnOnce(&mut Option<Receipt>) -> Result<T, MacRipError>,
) -> Result<T, MacRipError> {
    with_receipt_impl(inbox, locks, rip_id, true, &no_hook, |r, _| f(r))
}

/// [`with_receipt_staged`] の `f` が、鍵を持ったまま途中の状態を永続化するための書き手。
/// 最後に永続化した受信記録を覚えていて、`seq` と「変わっていなければ書かない」の判定はそれと比べる
pub struct ReceiptSaver<'a> {
    inbox: &'a RootDir,
    rip_id: &'a str,
    state: &'a mut LockState,
    hook: Hook<'a>,
    /// 最後に永続化を確かめた受信記録（鍵を取った時点では読んだもの）
    persisted: Option<Receipt>,
}

impl ReceiptSaver<'_> {
    /// `r` を今すぐ永続化する（変わっていなければ書かない。`seq` は 1 上げて `r` にも反映する）。
    /// 失敗の扱いは [`with_receipt`] と同じ（永続化を確かめられなかった印を立てる）
    pub fn save(&mut self, r: &mut Receipt) -> Result<(), MacRipError> {
        self.persist(r, false)
    }

    fn persist(&mut self, r: &mut Receipt, force: bool) -> Result<(), MacRipError> {
        if r.rip_id != self.rip_id {
            return Err(MacRipError::BadRequest(format!(
                "受信記録の rip_id {:?} が鍵と合わない",
                r.rip_id
            )));
        }
        let prev_seq = self.persisted.as_ref().map_or(0, |b| b.seq);
        r.seq = prev_seq;
        if force || self.state.unsynced || self.persisted.as_ref() != Some(r) {
            r.seq = prev_seq.saturating_add(1);
            if let Err(e) = write_receipt(self.inbox, r, self.persisted.is_none(), self.hook) {
                self.state.unsynced = true;
                return Err(e);
            }
            self.state.unsynced = false;
            self.persisted = Some(r.clone());
        }
        Ok(())
    }
}

/// [`with_receipt`] と同じだが、`f` に [`ReceiptSaver`] を渡し、鍵を持ったまま途中の状態を何度でも
/// 永続化できる（照合の失敗の戻し: Resetting を書いてからファイルを戻し、Failed を書く、を 1 つの鍵の中で
/// 行う）。`f` が Err を返しても、それまでに `save` したものは残る（`f` の後の書き込みだけをしない）
pub fn with_receipt_staged<T>(
    inbox: &RootDir,
    locks: &MacRipLocks,
    rip_id: &str,
    f: impl FnOnce(&mut Option<Receipt>, &mut ReceiptSaver<'_>) -> Result<T, MacRipError>,
) -> Result<T, MacRipError> {
    with_receipt_impl(inbox, locks, rip_id, false, &no_hook, f)
}

fn with_receipt_impl<T>(
    inbox: &RootDir,
    locks: &MacRipLocks,
    rip_id: &str,
    force: bool,
    hook: Hook<'_>,
    f: impl FnOnce(&mut Option<Receipt>, &mut ReceiptSaver<'_>) -> Result<T, MacRipError>,
) -> Result<T, MacRipError> {
    with_lock_state(locks, rip_id, |state| {
        update_locked(inbox, rip_id, state, force, hook, f)
    })
}

/// 鍵を持った状態で受信記録を読み、`f` で変えて書く（[`with_receipt_impl`] と [`ReceiptGuard::update`] の中身）
fn update_locked<T>(
    inbox: &RootDir,
    rip_id: &str,
    state: &mut LockState,
    force: bool,
    hook: Hook<'_>,
    f: impl FnOnce(&mut Option<Receipt>, &mut ReceiptSaver<'_>) -> Result<T, MacRipError>,
) -> Result<T, MacRipError> {
    let before = read_receipt(inbox, rip_id)?;
    let mut saver = ReceiptSaver {
        inbox,
        rip_id,
        state,
        hook,
        persisted: before.clone(),
    };
    let mut cur = before;
    let out = f(&mut cur, &mut saver)?;
    match cur {
        None if saver.persisted.is_some() => Err(MacRipError::BadRequest(
            "受信記録は with_receipt では消さない".into(),
        )),
        None => Ok(out),
        Some(mut r) => {
            saver.persist(&mut r, force)?;
            Ok(out)
        }
    }
}

/// rip_id の鍵を持っていることの証し（[`with_receipt_guard`] が `f` に渡す）。鍵を持ったまま、受信記録の
/// 読み書きと DB の操作（鍵 → DB の順序）を 1 つの直列化の単位にしたいとき（却下・再開の記録と遷移、
/// 状態の問い合わせの補い）に使う
pub struct ReceiptGuard<'a> {
    rip_id: &'a str,
    state: RefCell<&'a mut LockState>,
}

impl ReceiptGuard<'_> {
    pub fn rip_id(&self) -> &str {
        self.rip_id
    }

    /// 鍵の中で受信記録を読む
    pub fn read(&self, inbox: &RootDir) -> Result<Option<Receipt>, MacRipError> {
        read_receipt(inbox, self.rip_id)
    }

    /// 鍵の中で [`with_receipt`]（`force` なら [`with_receipt_forced`]）と同じ更新をする。
    /// `f` の中から同じ証しで入れ子に呼ぶと Err
    pub fn update<T>(
        &self,
        inbox: &RootDir,
        force: bool,
        f: impl FnOnce(&mut Option<Receipt>) -> Result<T, MacRipError>,
    ) -> Result<T, MacRipError> {
        let mut state = self
            .state
            .try_borrow_mut()
            .map_err(|_| MacRipError::BadRequest("受信記録の更新を入れ子にはできない".into()))?;
        update_locked(inbox, self.rip_id, &mut state, force, &no_hook, |r, _| f(r))
    }
}

/// rip_id ごとの鍵を取り、その証し（[`ReceiptGuard`]）を `f` に渡す。不正な id では鍵の表に項を作らない
pub fn with_receipt_guard<T>(
    locks: &MacRipLocks,
    rip_id: &str,
    f: impl FnOnce(&ReceiptGuard<'_>) -> Result<T, MacRipError>,
) -> Result<T, MacRipError> {
    with_lock_state(locks, rip_id, |state| {
        let guard = ReceiptGuard {
            rip_id,
            state: RefCell::new(state),
        };
        f(&guard)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn receipt_dir_accepts_only_rip_ids() {
        let id = "0123456789abcdef0123456789abcdef";
        assert_eq!(
            receipt_dir(id).unwrap().as_str(),
            ".spindle-macrip-0123456789abcdef0123456789abcdef"
        );
        assert_eq!(
            generation_dir(id, 3).unwrap().as_str(),
            ".spindle-macrip-0123456789abcdef0123456789abcdef/g3"
        );
        for bad in ["", "../x", "0123456789ABCDEF0123456789ABCDEF", "abc"] {
            assert!(matches!(receipt_dir(bad), Err(MacRipError::BadRequest(_))));
        }
    }

    #[test]
    fn file_state_round_trips() {
        let rec = FileRecord {
            name: "01.flac".into(),
            state: FileState::Failed {
                reason: "PCM の MD5 が合わない".into(),
            },
        };
        let s = serde_json::to_string(&rec).unwrap();
        let back: FileRecord = serde_json::from_str(&s).unwrap();
        assert_eq!(back, rec);
    }

    #[test]
    fn macrip_lock_rejects_bad_ids_without_growing_table() {
        let locks = MacRipLocks::default();
        let r = with_macrip_lock(&locks, "../x", || Ok(()));
        assert!(matches!(r, Err(MacRipError::BadRequest(_))));
        assert_eq!(locks.entries(), 0);
        with_macrip_lock(&locks, "0123456789abcdef0123456789abcdef", || Ok(())).unwrap();
        assert_eq!(locks.entries(), 1);
    }

    /// mkdir の後で書き込みが失敗 → tmp は消え、やり直し（ディレクトリは既にある）でも Inbox の root を fsync する
    #[cfg(target_os = "linux")]
    #[test]
    fn retry_after_failure_past_mkdir_still_syncs_parent_and_leaves_no_tmp() {
        use std::cell::RefCell;

        const RIP: &str = "0123456789abcdef0123456789abcdef";
        let dir = tempfile::tempdir().unwrap();
        let inbox = RootDir::open(dir.path()).unwrap();
        let locks = MacRipLocks::default();
        let new = || Receipt {
            version: RECEIPT_VERSION,
            rip_id: RIP.into(),
            device_uuid: "device-a".into(),
            content_sha256: "0".repeat(64),
            created_at: 1,
            updated_at: 1,
            generations: Vec::new(),
            gone_at: None,
            seq: 0,
        };

        // 1 回目: tmp に書いた後（rename の前）で落ちる
        let fail = |s: WriteStep| match s {
            WriteStep::TmpWritten => Err(MacRipError::NoSpace),
            _ => Ok(()),
        };
        let r = with_receipt_impl(&inbox, &locks, RIP, false, &fail, |r, _| {
            *r = Some(new());
            Ok(())
        });
        assert!(matches!(r, Err(MacRipError::NoSpace)));
        let rdir = dir.path().join(receipt_dir(RIP).unwrap().as_str());
        assert!(rdir.is_dir(), "mkdir は済んでいる");
        assert_eq!(
            std::fs::read_dir(&rdir).unwrap().count(),
            0,
            "tmp を残さない"
        );
        assert!(read_receipt(&inbox, RIP).unwrap().is_none());

        // やり直し: ディレクトリはあるが rip.json が無いので root を fsync する
        let steps = RefCell::new(Vec::new());
        let record = |s: WriteStep| {
            steps.borrow_mut().push(s);
            Ok(())
        };
        with_receipt_impl(&inbox, &locks, RIP, false, &record, |r, _| {
            *r = Some(new());
            Ok(())
        })
        .unwrap();
        assert_eq!(
            *steps.borrow(),
            vec![
                WriteStep::DirReady,
                WriteStep::ParentSynced,
                WriteStep::TmpWritten,
                WriteStep::Renamed,
                WriteStep::DirSynced
            ]
        );
        assert_eq!(read_receipt(&inbox, RIP).unwrap().unwrap().seq, 1);
        assert!(!locks.is_unsynced(RIP));

        // 既にある受信記録の更新では root を fsync しない
        steps.borrow_mut().clear();
        with_receipt_impl(&inbox, &locks, RIP, false, &record, |r, _| {
            r.as_mut().unwrap().updated_at = 2;
            Ok(())
        })
        .unwrap();
        assert_eq!(
            *steps.borrow(),
            vec![
                WriteStep::DirReady,
                WriteStep::TmpWritten,
                WriteStep::Renamed,
                WriteStep::DirSynced
            ]
        );
    }

    /// rename の後の fsync で失敗（`rip.json` は見えたままエラー）→ やり直し。親（Inbox の root）の同期は
    /// 最初の試行で rename より前に済んでいて、やり直しの状態（`fresh` が偽）に頼らない
    #[cfg(target_os = "linux")]
    #[test]
    fn failure_after_rename_does_not_lose_parent_sync() {
        use std::cell::RefCell;

        const RIP: &str = "0123456789abcdef0123456789abcdef";
        let dir = tempfile::tempdir().unwrap();
        let inbox = RootDir::open(dir.path()).unwrap();
        let locks = MacRipLocks::default();
        let new = || Receipt {
            version: RECEIPT_VERSION,
            rip_id: RIP.into(),
            device_uuid: "device-a".into(),
            content_sha256: "0".repeat(64),
            created_at: 1,
            updated_at: 1,
            generations: Vec::new(),
            gone_at: None,
            seq: 0,
        };

        let steps = RefCell::new(Vec::new());
        // rename の後・受信記録のディレクトリの fsync の前で失敗する
        let fail_after_rename = |s: WriteStep| {
            steps.borrow_mut().push(s);
            match s {
                WriteStep::Renamed => Err(MacRipError::Io(std::io::Error::other("fsync 失敗"))),
                _ => Ok(()),
            }
        };
        let record = |s: WriteStep| {
            steps.borrow_mut().push(s);
            Ok(())
        };

        // 1 回目（新規）: rename の後で失敗
        let r = with_receipt_impl(&inbox, &locks, RIP, false, &fail_after_rename, |r, _| {
            *r = Some(new());
            Ok(())
        });
        assert!(matches!(r, Err(MacRipError::Io(_))));
        // root の同期は rip.json を見せる（Renamed）より前。ディレクトリの fsync には届いていない
        assert_eq!(
            *steps.borrow(),
            vec![
                WriteStep::DirReady,
                WriteStep::ParentSynced,
                WriteStep::TmpWritten,
                WriteStep::Renamed
            ]
        );
        assert!(locks.is_unsynced(RIP));
        // rip.json は見えている（tmp は rename 済みなので残らない）
        let seen = read_receipt(&inbox, RIP).unwrap().unwrap();
        assert_eq!(seen.seq, 1);
        let rdir = dir.path().join(receipt_dir(RIP).unwrap().as_str());
        assert_eq!(std::fs::read_dir(&rdir).unwrap().count(), 1);

        // やり直し（まったく同じ値。f は何も変えない）が再び rename の後で失敗 → Err のまま、印も残る
        steps.borrow_mut().clear();
        let r = with_receipt_impl(
            &inbox,
            &locks,
            RIP,
            false,
            &fail_after_rename,
            |_, _| Ok(()),
        );
        assert!(matches!(r, Err(MacRipError::Io(_))));
        assert!(steps.borrow().contains(&WriteStep::Renamed));
        assert!(locks.is_unsynced(RIP));

        // やり直し（同じ値）: 差分が無くても書き直し、ディレクトリの fsync まで済んでから Ok
        steps.borrow_mut().clear();
        with_receipt_impl(&inbox, &locks, RIP, false, &record, |_, _| Ok(())).unwrap();
        assert_eq!(
            *steps.borrow(),
            vec![
                WriteStep::DirReady,
                WriteStep::TmpWritten,
                WriteStep::Renamed,
                WriteStep::DirSynced
            ]
        );
        assert!(!locks.is_unsynced(RIP));
        let after = read_receipt(&inbox, RIP).unwrap().unwrap();
        assert_eq!(
            Receipt {
                seq: 1,
                ..after.clone()
            },
            seen,
            "中身は同じ"
        );
        assert!(after.seq > seen.seq);

        // 印が消えた後の同じ値の呼び出しは、今までどおり書かない
        steps.borrow_mut().clear();
        with_receipt_impl(&inbox, &locks, RIP, false, &record, |_, _| Ok(())).unwrap();
        assert!(steps.borrow().is_empty());
        assert_eq!(read_receipt(&inbox, RIP).unwrap().unwrap().seq, after.seq);
    }
}
