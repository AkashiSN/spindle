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
}

/// rip_id ごとの鍵。`AppState`・ジョブ・GC で 1 つを共有する（clone は同じ表を指す）。
/// std の Mutex なので `spawn_blocking` の中で取る
#[derive(Debug, Clone, Default)]
pub struct MacRipLocks(Arc<Mutex<HashMap<String, Arc<Mutex<()>>>>>);

impl MacRipLocks {
    /// 表の項の数（テスト用: 不正な id で表が太らないことを確かめる）
    #[doc(hidden)]
    pub fn entries(&self) -> usize {
        lock(&self.0).len()
    }

    fn entry(&self, rip_id: &str) -> Arc<Mutex<()>> {
        let mut map = lock(&self.0);
        map.entry(rip_id.to_string()).or_default().clone()
    }
}

/// 毒された mutex も中身は `()` か表なので、そのまま使う（鍵の目的は直列化だけ）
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

/// tmp + fsync + rename で書く（呼び出し側が鍵を持つ）。ディレクトリが無ければ作る
fn write_receipt(inbox: &RootDir, r: &Receipt) -> Result<(), MacRipError> {
    let dir = receipt_dir(&r.rip_id)?;
    let created = match inbox.stat(&dir) {
        Ok(_) => false,
        Err(FsError::NotFound) => {
            inbox.create_dir_all(&dir)?;
            true
        }
        Err(e) => return Err(e.into()),
    };
    let bytes = serde_json::to_vec_pretty(r)?;
    let (tmp, mut file) = inbox.create_tmp(Some(&dir))?;
    file.write_all(&bytes)?;
    file.sync_all()?;
    drop(file);
    inbox.replace_file(&tmp, &receipt_path(&r.rip_id)?)?;
    if created {
        // 新しく作ったディレクトリのエントリを Inbox の側でも永続化する
        inbox.fsync_dir(None)?;
    }
    Ok(())
}

/// 鍵の中で受信記録を読み、`f` で変え、変わっていれば `seq` を 1 上げて書く。`f` が Err なら書かない。
/// `updated_at` は進めない（進めるのは `f` の役目）。`f` が付けた `seq` は無視する。
/// 受信記録を消す（`Some` → `None`）ことはしない（消すのは GC だけ）
pub fn with_receipt<T>(
    inbox: &RootDir,
    locks: &MacRipLocks,
    rip_id: &str,
    f: impl FnOnce(&mut Option<Receipt>) -> Result<T, MacRipError>,
) -> Result<T, MacRipError> {
    // 不正な id で鍵の表に項を作らない
    check_rip_id(rip_id)?;
    let entry = locks.entry(rip_id);
    let _guard = lock(&entry);
    let before = read_receipt(inbox, rip_id)?;
    let mut cur = before.clone();
    let out = f(&mut cur)?;
    match (&before, cur) {
        (Some(_), None) => Err(MacRipError::BadRequest(
            "受信記録は with_receipt では消さない".into(),
        )),
        (_, None) => Ok(out),
        (before, Some(mut r)) => {
            if r.rip_id != rip_id {
                return Err(MacRipError::BadRequest(format!(
                    "受信記録の rip_id {:?} が鍵と合わない",
                    r.rip_id
                )));
            }
            let prev_seq = before.as_ref().map_or(0, |b| b.seq);
            r.seq = prev_seq;
            if before.as_ref() != Some(&r) {
                r.seq = prev_seq.saturating_add(1);
                write_receipt(inbox, &r)?;
            }
            Ok(out)
        }
    }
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
}
