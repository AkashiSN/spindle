//! 取り込んだ盤の削除待ち（計画 6）
//!
//! `<state_dir>/rips/<id>/` を rename で `<state_dir>/trash/<id>-<trashed_at>[-<n>]/` へ移し、
//! 利用者が戻すか、保持期間（`trash_retention_days`）を過ぎて掃除されるまで置く。
//! 物理削除は [`TrashStore::purge_expired`] だけ（保持期間を過ぎた削除待ちの掃除）。
//!
//! 止まっても盤を失わない順序:
//! - 移す: `trash.json` を盤のディレクトリへ書く → rename → fsync。`trash.json` を書いた後・
//!   rename の前に止まっても盤は `rips/` に残る（余った `trash.json` は次の移しが書き直す）。
//!   確定点は rename 1 回（途中の姿が無い）
//! - 戻す: 削除待ちの `disc.json` に `keep_rip_id` を書く → rename → `trash.json` を消す。
//!   `keep_rip_id` を書いた後で止まっても盤は削除待ちに残るだけ。rename の後で止まっても
//!   盤は `rips/` にあり、余った `trash.json` は無害

use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use spindle_cd::verdict::VerdictSummary;

use super::store::{file_lock, sync_dir, DiscId, DiscRecord, StagingStore, RECORD_VERSION};
use crate::state::write_durable;
use crate::{Error, Result};

const TRASH_DIR: &str = "trash";
const NOTE_FILE: &str = "trash.json";
const DISC_FILE: &str = "disc.json";
/// trash.json の版
pub const TRASH_NOTE_VERSION: u32 = 1;
const DAY: i64 = 86_400;

/// 削除待ちに移した理由
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TrashReason {
    /// サーバへ送り、Library に置かれた
    Placed,
    /// サーバに同じ盤が既に置かれていた
    AlreadyPlaced,
    /// 利用者が捨てた
    Discarded,
}

/// trash.json（移した時点の盤の要約。一覧に出す）
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrashNote {
    pub version: u32,
    pub id: DiscId,
    pub rip_id: String,
    pub reason: TrashReason,
    pub trashed_at: i64,
    pub album: String,
    pub album_artist: String,
    pub track_count: usize,
    pub bytes: u64,
    pub verdict: Option<VerdictSummary>,
}

/// 削除待ちのディレクトリ名（`<16 桁の 16 進>-<epoch>[-<1〜99 の 2 桁まで>]`）。
/// パスの部品にする前に必ずこの型で検証する
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct TrashKey {
    name: String,
    id: DiscId,
    epoch: i64,
}

impl TrashKey {
    pub fn parse(s: &str) -> Option<TrashKey> {
        let mut it = s.split('-');
        let id = DiscId::parse(it.next()?)?;
        let epoch = it.next()?;
        let n = it.next();
        if it.next().is_some() {
            return None;
        }
        if epoch.is_empty() || epoch.len() > 19 || !epoch.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let epoch: i64 = epoch.parse().ok()?;
        if let Some(n) = n {
            let ok = match n.as_bytes() {
                [a] => (b'1'..=b'9').contains(a),
                [a, c] => (b'1'..=b'9').contains(a) && c.is_ascii_digit(),
                _ => false,
            };
            if !ok {
                return None;
            }
        }
        Some(TrashKey {
            name: s.to_owned(),
            id,
            epoch,
        })
    }

    pub fn as_str(&self) -> &str {
        &self.name
    }

    pub fn disc_id(&self) -> DiscId {
        self.id.clone()
    }

    /// 名前に入れた移した時刻
    pub fn epoch(&self) -> i64 {
        self.epoch
    }
}

impl std::fmt::Display for TrashKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.name)
    }
}

/// 一覧の 1 件。読めない項目は消さずに理由つきで出す
// 一覧は盤の数しか作らないので Box にしない
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrashListed {
    Ok {
        key: TrashKey,
        note: TrashNote,
    },
    Broken {
        key: Option<TrashKey>,
        dir: String,
        reason: String,
    },
}

#[derive(Debug, thiserror::Error)]
pub enum TrashError {
    #[error("見つかりません")]
    NotFound,
    #[error("{0}")]
    Refused(String),
    #[error("同じ盤が取り込み一覧に既にあります")]
    Conflict,
    #[error(transparent)]
    Io(Error),
}

impl From<Error> for TrashError {
    fn from(e: Error) -> Self {
        TrashError::Io(e)
    }
}

impl From<std::io::Error> for TrashError {
    fn from(e: std::io::Error) -> Self {
        TrashError::Io(e.into())
    }
}

/// 削除待ちを消してよくなる時刻（保持日数 0 は 1 日として扱う）
pub fn purge_at(trashed_at: i64, retention_days: u32) -> i64 {
    trashed_at.saturating_add(i64::from(retention_days.max(1)).saturating_mul(DAY))
}

fn invalid(msg: String) -> Error {
    Error::Io(std::io::Error::new(ErrorKind::InvalidData, msg))
}

/// symlink ではない実ディレクトリか（無ければ false）
fn is_real_dir(p: &Path) -> bool {
    std::fs::symlink_metadata(p)
        .map(|m| m.is_dir())
        .unwrap_or(false)
}

fn exists_nofollow(p: &Path) -> std::io::Result<bool> {
    match std::fs::symlink_metadata(p) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

/// ディレクトリの下の通常ファイルの大きさの合計（symlink はたどらない。`trash.json` は数えない）
fn dir_bytes(dir: &Path) -> std::io::Result<u64> {
    let tmp_note = format!(".{NOTE_FILE}.tmp");
    let mut sum = 0u64;
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let ft = entry.file_type()?;
        if ft.is_dir() {
            sum = sum.saturating_add(dir_bytes(&entry.path())?);
        } else if ft.is_file() {
            let name = entry.file_name();
            if name == NOTE_FILE || name.to_string_lossy() == tmp_note {
                continue;
            }
            sum = sum.saturating_add(entry.metadata()?.len());
        }
    }
    Ok(sum)
}

pub struct TrashStore {
    root: PathBuf,
}

impl TrashStore {
    pub fn new(state_dir: &Path) -> Self {
        Self {
            root: state_dir.join(TRASH_DIR),
        }
    }

    /// 削除待ちの置き場（`<state_dir>/trash`）。まだ無いこともある
    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn key_dir(&self, key: &TrashKey) -> PathBuf {
        self.root.join(key.as_str())
    }

    /// 盤を削除待ちへ移す。`allow` が `Err` なら何も書かず `Refused`（盤の鍵の中で呼ばれる）
    pub fn move_disc(
        &self,
        store: &StagingStore,
        id: &DiscId,
        reason: TrashReason,
        now: i64,
        allow: impl FnOnce(&DiscRecord) -> std::result::Result<(), String>,
    ) -> std::result::Result<TrashKey, TrashError> {
        if now < 0 {
            return Err(TrashError::Io(invalid(format!("時刻が負です（{now}）"))));
        }
        store.with_disc_locks(id, || {
            let dir = store.disc_dir(id);
            if !is_real_dir(&dir) {
                return Ok(Err(TrashError::NotFound));
            }
            let r = store.load(id)?;
            if let Err(m) = allow(&r) {
                return Ok(Err(TrashError::Refused(m)));
            }
            let (album, album_artist) = match store.load_draft(id) {
                Ok(d) => (d.metadata.album, d.metadata.album_artist),
                Err(_) => (String::new(), String::new()),
            };
            let note = TrashNote {
                version: TRASH_NOTE_VERSION,
                id: id.clone(),
                rip_id: r.rip_id.clone(),
                reason,
                trashed_at: now,
                album,
                album_artist,
                track_count: r.tracks.len(),
                bytes: dir_bytes(&dir)?,
                verdict: r.verdict.clone(),
            };
            let bytes = serde_json::to_vec_pretty(&note)
                .map_err(|e| invalid(format!("{NOTE_FILE} を書けない: {e}")))?;
            // 1. 要約を盤のディレクトリへ（ここで止まっても盤は rips/ に残る）
            write_durable(&dir, NOTE_FILE, &bytes)?;
            std::fs::create_dir_all(&self.root)?;
            let mut name = format!("{id}-{now}");
            let mut n = 2;
            while exists_nofollow(&self.root.join(&name))? {
                if n > 99 {
                    return Err(invalid(format!("{id} の削除待ちの名前が尽きました")));
                }
                name = format!("{id}-{now}-{n}");
                n += 1;
            }
            let key = TrashKey::parse(&name)
                .ok_or_else(|| invalid(format!("削除待ちの名前が不正です（{name}）")))?;
            // 2. 確定点: rename 1 回
            std::fs::rename(&dir, self.root.join(&name))?;
            sync_dir(store.root())?;
            sync_dir(&self.root)?;
            if let Some(parent) = self.root.parent() {
                // trash/ を作ったときの親側の記録（無害なので失敗は無視）
                let _ = sync_dir(parent);
            }
            Ok(Ok(key))
        })?
    }

    /// 削除待ちの一覧（新しい順。読めない項目は後ろに `Broken` で並べ、触らない）
    pub fn list(&self) -> Result<Vec<TrashListed>> {
        let rd = match std::fs::read_dir(&self.root) {
            Ok(rd) => rd,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e.into()),
        };
        let mut ok: Vec<(TrashKey, TrashNote)> = Vec::new();
        let mut broken: Vec<TrashListed> = Vec::new();
        for entry in rd {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') || !is_real_dir(&entry.path()) {
                continue;
            }
            let Some(key) = TrashKey::parse(&name) else {
                broken.push(TrashListed::Broken {
                    key: None,
                    dir: name,
                    reason: "削除待ちの名前ではありません".into(),
                });
                continue;
            };
            match self.read_note(&key) {
                Ok(note) => ok.push((key, note)),
                Err(e) => broken.push(TrashListed::Broken {
                    key: Some(key),
                    dir: name,
                    reason: e.to_string(),
                }),
            }
        }
        ok.sort_by(|a, b| (b.1.trashed_at, b.0.as_str()).cmp(&(a.1.trashed_at, a.0.as_str())));
        broken.sort_by(|a, b| match (a, b) {
            (TrashListed::Broken { dir: x, .. }, TrashListed::Broken { dir: y, .. }) => x.cmp(y),
            _ => std::cmp::Ordering::Equal,
        });
        Ok(ok
            .into_iter()
            .map(|(key, note)| TrashListed::Ok { key, note })
            .chain(broken)
            .collect())
    }

    fn read_note(&self, key: &TrashKey) -> Result<TrashNote> {
        let path = self.key_dir(key).join(NOTE_FILE);
        let bytes = std::fs::read(&path)
            .map_err(|e| invalid(format!("{} を読めません: {e}", path.display())))?;
        let n: TrashNote = serde_json::from_slice(&bytes)
            .map_err(|e| invalid(format!("{} が壊れています: {e}", path.display())))?;
        if n.version != TRASH_NOTE_VERSION {
            return Err(invalid(format!(
                "{} は知らない版です（{}）",
                path.display(),
                n.version
            )));
        }
        if n.id != key.disc_id() {
            return Err(invalid(format!(
                "{} の id がディレクトリ名と合いません",
                path.display()
            )));
        }
        Ok(n)
    }

    /// 削除待ちから戻す。`rips/<id>/` が既にあれば `Conflict`（どちらも触らない）
    pub fn restore(
        &self,
        store: &StagingStore,
        key: &TrashKey,
    ) -> std::result::Result<DiscId, TrashError> {
        self.restore_hooked(store, key, || {})
    }

    /// [`Self::restore`] に、掃除と共通の鍵を取る直前に呼ぶ `before_lock` を足したもの
    /// （競合の試験用。本番は `restore` を使う）
    pub fn restore_hooked(
        &self,
        store: &StagingStore,
        key: &TrashKey,
        before_lock: impl FnOnce(),
    ) -> std::result::Result<DiscId, TrashError> {
        let id = key.disc_id();
        let src = self.key_dir(key);
        let dst = store.disc_dir(&id);
        store.with_disc_locks(&id, || {
            if !is_real_dir(&src) {
                return Ok(Err(TrashError::NotFound));
            }
            if exists_nofollow(&dst)? {
                return Ok(Err(TrashError::Conflict));
            }
            // 掃除（purge_expired）と同じ鍵を rename まで持ち続ける（掃除が一部を消した盤を戻さない）。
            // 鍵の順は rips/<id> の 2 つ → この鍵。掃除はこの鍵だけ
            let rec_path = src.join(DISC_FILE);
            let lock = file_lock(&rec_path);
            before_lock();
            let _g = lock.lock().unwrap_or_else(|e| e.into_inner());
            if !is_real_dir(&src) {
                return Ok(Err(TrashError::NotFound));
            }
            // 戻した取り込みは自動で再び削除待ちに移さない印を付ける（読めなければ付けずに続ける）
            {
                let parsed = std::fs::read(&rec_path)
                    .ok()
                    .and_then(|b| serde_json::from_slice::<DiscRecord>(&b).ok())
                    .filter(|r| r.version == RECORD_VERSION && r.id == id);
                if let Some(mut r) = parsed {
                    r.keep_rip_id = Some(r.rip_id.clone());
                    if let Ok(b) = serde_json::to_vec_pretty(&r) {
                        write_durable(&src, DISC_FILE, &b)?;
                    }
                }
            }
            std::fs::create_dir_all(store.root())?;
            std::fs::rename(&src, &dst)?;
            match std::fs::remove_file(dst.join(NOTE_FILE)) {
                Ok(()) => {}
                Err(e) if e.kind() == ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
            sync_dir(&dst)?;
            sync_dir(store.root())?;
            sync_dir(&self.root)?;
            Ok(Ok(id.clone()))
        })?
    }

    /// 保持期間を過ぎた削除待ちを物理削除する（このアプリで物理削除する唯一の場所）。
    /// 期限は `trash.json` の `trashed_at`、読めなければ名前の時刻。実ディレクトリでない項目
    /// （symlink を含む）と `TrashKey` でない名前は消さない。1 件の失敗は警告して続ける
    pub fn purge_expired(&self, now: i64, retention_days: u32) -> Result<Vec<TrashKey>> {
        self.purge_expired_hooked(now, retention_days, |_| {})
    }

    /// [`Self::purge_expired`] に、削除の直前（期限の再確認の後）に呼ぶ `before_remove` を足したもの
    /// （競合の試験用。本番は `purge_expired` を使う）
    pub fn purge_expired_hooked(
        &self,
        now: i64,
        retention_days: u32,
        mut before_remove: impl FnMut(&TrashKey),
    ) -> Result<Vec<TrashKey>> {
        let rd = match std::fs::read_dir(&self.root) {
            Ok(rd) => rd,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e.into()),
        };
        let mut gone = Vec::new();
        for entry in rd {
            let entry = match entry {
                Ok(e) => e,
                Err(e) => {
                    eprintln!("警告: 削除待ちの一覧を読めません（{e}）");
                    continue;
                }
            };
            let name = entry.file_name().to_string_lossy().into_owned();
            let Some(key) = TrashKey::parse(&name) else {
                continue;
            };
            let path = entry.path();
            if !is_real_dir(&path) {
                continue;
            }
            // restore と同じ鍵の中で期限を確かめ直して消す（復元と削除を直列にする）
            let lock = file_lock(&path.join(DISC_FILE));
            let _g = lock.lock().unwrap_or_else(|e| e.into_inner());
            if !is_real_dir(&path) {
                continue;
            }
            let trashed_at = self
                .read_note(&key)
                .map(|n| n.trashed_at)
                .unwrap_or_else(|_| key.epoch());
            if now < purge_at(trashed_at, retention_days) {
                continue;
            }
            before_remove(&key);
            match std::fs::remove_dir_all(&path) {
                Ok(()) => gone.push(key),
                Err(e) => eprintln!("警告: 削除待ち {name} を消せません（{e}）"),
            }
        }
        if !gone.is_empty() {
            if let Err(e) = sync_dir(&self.root) {
                eprintln!("警告: trash/ を fsync できません（{e}）");
            }
        }
        gone.sort();
        Ok(gone)
    }
}
