//! Mac のステージング（`<state_dir>/rips/<id>/`）。**ファイルが正**（不変条件 1）で、メモリの状態は
//! 起動時にここから作り直す。
//!
//! ```text
//! <state_dir>/rips/<disc id 16 桁の 16 進>/
//!   disc.json   盤の状態（正）。DiscRecord。artifacts = 今の成果物の世代番号（0 = まだ無い）
//!   draft.json  下書き（disc.json と別。吸い出し中の書き込みと下書きの保存がぶつからない）
//!   a<N>/       成果物の世代 N（一式で 1 単位。書いた後に中身を変えない）
//!   tmp/        作業用（PCM・エンコード途中）。成果物は決して置かない
//! ```
//!
//! 成果物は世代で切り替える: 新しい世代 `a<N+1>/` に一式を書いて fsync し、disc.json の
//! `artifacts` を書き換える 1 回の [`write_durable`] が唯一の確定点。前の世代と確定しなかった世代は
//! 消さない（確定しなかった世代は `abandoned-a<M>-<epoch>/` へ外す）。このモジュールは成果物を
//! unlink しない（消すのは `tmp/` だけ）。
//!
//! disc.json を書くのは `create` / `update` / `commit_generation` / `recover` だけで、どれも同じ
//! 盤ごとの鍵（プロセス内の Mutex。ファイルの排他ロックは使わない。不変条件 5）を取る

use std::collections::HashMap;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use serde::{Deserialize, Serialize};
use spindle_cd::device::DiscIds;
use spindle_cd::metadata::{DiscMetadata, DiscTrackMetadata, MetadataSource};
use spindle_cd::time::now_epoch;
use spindle_cd::toc::Toc;
use spindle_cd::verdict::VerdictSummary;

use crate::send::state::{SendPhase, SendState};
use crate::state::write_durable;
use crate::{Error, Result};

const ROOT: &str = "rips";
const DISC_FILE: &str = "disc.json";
const DRAFT_FILE: &str = "draft.json";
const TMP_DIR: &str = "tmp";

/// disc.json の版
pub const RECORD_VERSION: u32 = 1;
/// draft.json の版
pub const DRAFT_VERSION: u32 = 1;
/// 起動時に取り込み途中だった盤に付ける誤りの文
pub const INTERRUPTED_MESSAGE: &str =
    "取り込みが中断されました。盤を入れて「取り込み直す」を押してください";

/// 盤の id（16 桁の小文字 16 進）。パスの部品にする前に必ずこの型で検証する
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct DiscId(String);

impl DiscId {
    /// 乱数で新しい id を作る
    pub fn new() -> Result<DiscId> {
        random_hex(8).map(DiscId)
    }

    /// 16 桁の小文字 16 進だけを受ける（`../x` などパスになりうる値は None）
    pub fn parse(s: &str) -> Option<DiscId> {
        let ok = s.len() == 16 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
        ok.then(|| DiscId(s.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for DiscId {
    type Error = String;
    fn try_from(s: String) -> std::result::Result<Self, Self::Error> {
        DiscId::parse(&s).ok_or_else(|| format!("盤の id ではありません: {s:?}"))
    }
}

impl From<DiscId> for String {
    fn from(id: DiscId) -> String {
        id.0
    }
}

impl std::fmt::Display for DiscId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// 送信の id（`DiscRecord::rip_id`）にする 32 桁の 16 進の乱数。完成した FLAC の中身が変わるたびに振り直す
pub fn new_rip_id() -> Result<String> {
    random_hex(16)
}

fn random_hex(bytes: usize) -> Result<String> {
    let mut raw = vec![0u8; bytes];
    getrandom::fill(&mut raw).map_err(|e| Error::Io(std::io::Error::other(e.to_string())))?;
    Ok(raw.iter().map(|b| format!("{b:02x}")).collect())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RipState {
    Reading,
    Encoding,
    Done,
    Failed,
    Interrupted,
    Cancelled,
}

/// 完成したトラック（今の世代 `a<N>/` の中のファイル）
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrackFile {
    /// `a<N>/` の中のファイル名（サーバの track_file_names と同じ。`NN.flac`）
    pub name: String,
    /// TOC のトラック番号
    pub number: u8,
    /// 16 進 32 桁
    pub pcm_md5: String,
    pub samples: u64,
    pub size: u64,
}

/// 盤の状態（disc.json。正）
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscRecord {
    pub version: u32,
    pub id: DiscId,
    /// 32 桁の 16 進の乱数。完成した FLAC の中身が変わるたびに振り直す（計画 5 の送信の id）
    pub rip_id: String,
    pub created_at: i64,
    pub updated_at: i64,
    pub host: String,
    pub drive_model: Option<String>,
    /// CTDB 形式の TOC（[`Toc::ctdb_toc`]）
    pub toc: String,
    pub ids: DiscIds,
    pub state: RipState,
    pub error: Option<String>,
    pub tracks: Vec<TrackFile>,
    pub verdict: Option<VerdictSummary>,
    /// 今の成果物の世代番号（0 = まだ無い）
    pub artifacts: u32,
    /// サーバへの送信の状態（計画 5。`rip_id` に結びつく。[`crate::send::state::current_send`]）
    #[serde(default)]
    pub send: Option<SendState>,
    /// 利用者が削除待ちから戻した取り込み（この `rip_id` の間は自動で削除待ちに移さない）
    #[serde(default)]
    pub keep_rip_id: Option<String>,
}

/// 利用者が打った品番 / JAN（候補に無い値の手入力）
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TypedIds {
    pub catno: String,
    pub barcode: String,
}

/// 下書き（draft.json）
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DraftFile {
    pub version: u32,
    pub metadata: DiscMetadata,
    /// 候補を写した直後の値（画面の「直した欄」の比較元）
    pub base: DiscMetadata,
    pub typed: TypedIds,
    pub rev: u64,
    pub updated_at: i64,
}

pub struct NewDisc {
    pub toc: Toc,
    pub ids: DiscIds,
    pub drive_model: Option<String>,
    pub host: String,
    pub now: i64,
}

/// 一覧の 1 件。読めない盤は消さずに理由つきで出す
// 一覧は盤の数（数十〜数百）しか作らないので Box にしない（`Ok(DiscRecord)` のまま照合できる形を優先）
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Listed {
    Ok(DiscRecord),
    Broken { dir: String, reason: String },
}

/// `commit_generation` の障害注入点（本番は `&|_| false`）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommitStep {
    /// 新しい世代の一式を書いて fsync した直後
    AfterAssemble,
    /// disc.json を書く直前
    BeforeCommit,
    /// disc.json を書いた直後
    AfterCommit,
}

/// ファイルごとのプロセス内の鍵。同じ state_dir に StagingStore が複数あっても同じ鍵を取るよう、
/// プロセス全体で 1 つの表に置く（ファイルの排他ロックは使わない。不変条件 5）。
/// `write_durable` の tmp 名（`.<name>.tmp`）が固定なので、同じファイルの書き手は必ずこの鍵を取る。
/// 鍵は**書かれたとおりのパス**（正規化しない）。state_dir は 1 通りの書き方で渡すこと
/// （symlink や `..` を挟んだ別の書き方は別の鍵になる）
pub(crate) fn file_lock(path: &Path) -> Arc<Mutex<()>> {
    static LOCKS: OnceLock<Mutex<HashMap<PathBuf, Arc<Mutex<()>>>>> = OnceLock::new();
    let map = LOCKS.get_or_init(Default::default);
    let mut g = map.lock().unwrap_or_else(|e| e.into_inner());
    g.entry(path.to_path_buf()).or_default().clone()
}

fn invalid(msg: String) -> Error {
    Error::Io(std::io::Error::new(ErrorKind::InvalidData, msg))
}

pub(crate) fn sync_dir(dir: &Path) -> Result<()> {
    std::fs::File::open(dir)?.sync_all()?;
    Ok(())
}

/// `a<N>` の N（正規の書き方のときだけ。`a01` などは別のディレクトリとして扱わない）
fn generation_of(name: &str) -> Option<u32> {
    let g: u32 = name.strip_prefix('a')?.parse().ok()?;
    (format!("a{g}") == name).then_some(g)
}

/// TOC の音声トラックの数だけ空の行を持つ下書き（`disc_no = 1`・`disc_count = 1`）
fn empty_metadata(toc: &Toc) -> DiscMetadata {
    DiscMetadata {
        source: MetadataSource::Manual,
        release_id: None,
        release_group_id: None,
        album: String::new(),
        album_artist: String::new(),
        date: None,
        label: None,
        catalog_number: None,
        barcode: None,
        disc_no: 1,
        disc_count: 1,
        category: None,
        tracks: toc
            .audio_tracks()
            .map(|t| DiscTrackMetadata {
                number: t.number,
                title: String::new(),
                artist: String::new(),
                mb: None,
            })
            .collect(),
    }
}

pub struct StagingStore {
    root: PathBuf,
}

impl StagingStore {
    pub fn new(state_dir: &Path) -> Self {
        Self {
            root: state_dir.join(ROOT),
        }
    }

    /// ステージングの置き場（`<state_dir>/rips`）。まだ無いこともある
    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn disc_dir(&self, id: &DiscId) -> PathBuf {
        self.root.join(id.as_str())
    }

    pub fn tmp_dir(&self, id: &DiscId) -> PathBuf {
        self.disc_dir(id).join(TMP_DIR)
    }

    pub fn artifact_dir(&self, id: &DiscId, generation: u32) -> PathBuf {
        self.disc_dir(id).join(format!("a{generation}"))
    }

    fn record_path(&self, id: &DiscId) -> PathBuf {
        self.disc_dir(id).join(DISC_FILE)
    }

    fn draft_path(&self, id: &DiscId) -> PathBuf {
        self.disc_dir(id).join(DRAFT_FILE)
    }

    /// `disc.json` の鍵 → `draft.json` の鍵の順に取って `f` を呼ぶ（盤のディレクトリごと動かす操作用）。
    /// 逆順（draft → disc）に入れ子にしないこと。今は `update` / `update_draft` / `save_draft` が
    /// それぞれ 1 つしか取らず、2 つ持つのはここだけ
    pub(crate) fn with_disc_locks<T>(
        &self,
        id: &DiscId,
        f: impl FnOnce() -> Result<T>,
    ) -> Result<T> {
        let l1 = file_lock(&self.record_path(id));
        let _g1 = l1.lock().unwrap_or_else(|e| e.into_inner());
        let l2 = file_lock(&self.draft_path(id));
        let _g2 = l2.lock().unwrap_or_else(|e| e.into_inner());
        f()
    }

    /// 新しい盤を作る（空の下書きも書く）。状態は `Reading`
    pub fn create(&self, n: NewDisc) -> Result<DiscRecord> {
        std::fs::create_dir_all(&self.root)?;
        let (id, dir) = loop {
            let id = DiscId::new()?;
            let dir = self.disc_dir(&id);
            match std::fs::create_dir(&dir) {
                Ok(()) => break (id, dir),
                Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e.into()),
            }
        };
        std::fs::create_dir(dir.join(TMP_DIR))?;
        let meta = empty_metadata(&n.toc);
        self.save_draft(
            &id,
            &DraftFile {
                version: DRAFT_VERSION,
                metadata: meta.clone(),
                base: meta,
                typed: TypedIds::default(),
                rev: 0,
                updated_at: n.now,
            },
        )?;
        let r = DiscRecord {
            version: RECORD_VERSION,
            id: id.clone(),
            rip_id: new_rip_id()?,
            created_at: n.now,
            updated_at: n.now,
            host: n.host,
            drive_model: n.drive_model,
            toc: n.toc.ctdb_toc(),
            ids: n.ids,
            state: RipState::Reading,
            error: None,
            tracks: Vec::new(),
            verdict: None,
            artifacts: 0,
            send: None,
            keep_rip_id: None,
        };
        {
            let lock = file_lock(&self.record_path(&id));
            let _g = lock.lock().unwrap_or_else(|e| e.into_inner());
            self.write_record(&r)?;
        }
        sync_dir(&self.root)?;
        Ok(r)
    }

    pub fn load(&self, id: &DiscId) -> Result<DiscRecord> {
        let path = self.record_path(id);
        let bytes = std::fs::read(&path)
            .map_err(|e| invalid(format!("{} を読めません: {e}", path.display())))?;
        let r: DiscRecord = serde_json::from_slice(&bytes)
            .map_err(|e| invalid(format!("{} が壊れています: {e}", path.display())))?;
        if r.version != RECORD_VERSION {
            return Err(invalid(format!(
                "{} は知らない版です（{}）",
                path.display(),
                r.version
            )));
        }
        if r.id != *id {
            return Err(invalid(format!(
                "{} の id（{}）がディレクトリ名と合いません",
                path.display(),
                r.id
            )));
        }
        Ok(r)
    }

    /// 鍵を持った状態で呼ぶこと
    fn write_record(&self, r: &DiscRecord) -> Result<()> {
        let bytes = serde_json::to_vec_pretty(r)
            .map_err(|e| invalid(format!("{DISC_FILE} を書けない: {e}")))?;
        write_durable(&self.disc_dir(&r.id), DISC_FILE, &bytes)
    }

    /// 盤ごとの鍵の中で load → `f` → 書き込み。`f` が Err なら書かない
    pub fn update(
        &self,
        id: &DiscId,
        f: impl FnOnce(&mut DiscRecord) -> Result<()>,
    ) -> Result<DiscRecord> {
        let lock = file_lock(&self.record_path(id));
        let _g = lock.lock().unwrap_or_else(|e| e.into_inner());
        let mut r = self.load(id)?;
        let artifacts = r.artifacts;
        f(&mut r)?;
        if r.id != *id || r.version != RECORD_VERSION {
            return Err(invalid(format!("{id} の id / 版は書き換えられません")));
        }
        // 成果物の世代を切り替えるのは commit_generation だけ（唯一の確定点）
        if r.artifacts != artifacts {
            return Err(invalid(format!(
                "{id} の成果物の世代は update では変えられません（commit_generation で確定する）"
            )));
        }
        self.write_record(&r)?;
        Ok(r)
    }

    /// 盤の一覧（新しい順。読めない盤は後ろに `Broken` で並べ、ディレクトリには触れない）
    pub fn list(&self) -> Result<Vec<Listed>> {
        let rd = match std::fs::read_dir(&self.root) {
            Ok(rd) => rd,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e.into()),
        };
        let mut ok = Vec::new();
        let mut broken = Vec::new();
        for entry in rd {
            let entry = entry?;
            if !entry.file_type()?.is_dir() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') {
                continue;
            }
            let Some(id) = DiscId::parse(&name) else {
                broken.push(Listed::Broken {
                    dir: name,
                    reason: "盤の id（16 桁の 16 進）の名前ではありません".into(),
                });
                continue;
            };
            match self.load(&id) {
                Ok(r) => ok.push(r),
                Err(e) => broken.push(Listed::Broken {
                    dir: name,
                    reason: e.to_string(),
                }),
            }
        }
        ok.sort_by(|a, b| {
            (b.created_at, b.updated_at, &b.id).cmp(&(a.created_at, a.updated_at, &a.id))
        });
        broken.sort_by(|a, b| match (a, b) {
            (Listed::Broken { dir: x, .. }, Listed::Broken { dir: y, .. }) => x.cmp(y),
            _ => std::cmp::Ordering::Equal,
        });
        Ok(ok.into_iter().map(Listed::Ok).chain(broken).collect())
    }

    /// 次の成果物の世代 `a<artifacts+1>/` を空で作って返す（確定していない残りがあれば外してから）
    pub fn begin_generation(&self, r: &DiscRecord) -> Result<(u32, PathBuf)> {
        let lock = file_lock(&self.record_path(&r.id));
        let _g = lock.lock().unwrap_or_else(|e| e.into_inner());
        let cur = self.load(&r.id)?;
        let generation = cur
            .artifacts
            .checked_add(1)
            .ok_or_else(|| invalid(format!("{} の世代番号が尽きました", r.id)))?;
        let dir = self.artifact_dir(&r.id, generation);
        if std::fs::symlink_metadata(&dir).is_ok() {
            self.abandon(&r.id, generation)?;
        }
        std::fs::create_dir(&dir)?;
        sync_dir(&self.disc_dir(&r.id))?;
        Ok((generation, dir))
    }

    /// 新しい世代を確定する。世代の全ファイルを fsync し、`r.tracks` のファイルがそろっていることを
    /// 確かめ、disc.json を 1 回の [`write_durable`] で書く（唯一の確定点）。
    ///
    /// disc.json へは今のファイルを読み直したうえで、`r` の `rip_id`・`tracks`・`verdict`・`state`・
    /// `error`・`updated_at` と `artifacts = generation` だけを写す（ほかの欄はほかの書き手の値を
    /// 消さない）。成功したら `r` は書いた内容になる
    pub fn commit_generation(
        &self,
        r: &mut DiscRecord,
        generation: u32,
        fault: &dyn Fn(CommitStep) -> bool,
    ) -> Result<()> {
        let dir = self.artifact_dir(&r.id, generation);
        // 世代の中身はファイルだけ（平ら）。全部 fsync してからディレクトリも fsync
        for entry in std::fs::read_dir(&dir)? {
            let entry = entry?;
            let ft = entry.file_type()?;
            if !ft.is_file() {
                return Err(invalid(format!(
                    "{} にファイル以外のもの（{}）があります",
                    dir.display(),
                    entry.file_name().to_string_lossy()
                )));
            }
            std::fs::File::open(entry.path())?.sync_all()?;
        }
        sync_dir(&dir)?;
        for t in &r.tracks {
            let plain = Path::new(&t.name).file_name().and_then(|n| n.to_str()) == Some(&t.name);
            if !plain || !dir.join(&t.name).is_file() {
                return Err(invalid(format!(
                    "{} に {} がありません",
                    dir.display(),
                    t.name
                )));
            }
        }
        if fault(CommitStep::AfterAssemble) {
            return Err(Error::Crash("AfterAssemble".into()));
        }
        let lock = file_lock(&self.record_path(&r.id));
        let _g = lock.lock().unwrap_or_else(|e| e.into_inner());
        let mut cur = self.load(&r.id)?;
        if Some(generation) != cur.artifacts.checked_add(1) {
            return Err(invalid(format!(
                "{} で確定できるのは a{} だけです（a{generation} を渡された）",
                r.id,
                cur.artifacts.saturating_add(1)
            )));
        }
        cur.rip_id = r.rip_id.clone();
        cur.tracks = r.tracks.clone();
        cur.verdict = r.verdict.clone();
        cur.state = r.state;
        cur.error = r.error.clone();
        cur.updated_at = r.updated_at;
        cur.artifacts = generation;
        if fault(CommitStep::BeforeCommit) {
            return Err(Error::Crash("BeforeCommit".into()));
        }
        self.write_record(&cur)?;
        *r = cur;
        if fault(CommitStep::AfterCommit) {
            return Err(Error::Crash("AfterCommit".into()));
        }
        Ok(())
    }

    /// 確定していない世代 `a<g>/` を `abandoned-a<g>-<epoch>/` へ外す（消さない）。鍵を持って呼ぶこと
    fn abandon(&self, id: &DiscId, generation: u32) -> Result<()> {
        let disc = self.disc_dir(id);
        let from = self.artifact_dir(id, generation);
        let base = format!("abandoned-a{generation}-{}", now_epoch());
        let mut to = disc.join(&base);
        let mut n = 2u32;
        while std::fs::symlink_metadata(&to).is_ok() {
            to = disc.join(format!("{base}-{n}"));
            n += 1;
        }
        std::fs::rename(&from, &to)?;
        sync_dir(&disc)?;
        eprintln!(
            "警告: 確定していない成果物 {} を {} へ外しました",
            from.display(),
            to.display()
        );
        Ok(())
    }

    /// 盤のディレクトリにある成果物の世代の番号（昇順）
    fn generations(&self, id: &DiscId) -> Result<Vec<u32>> {
        let mut out = Vec::new();
        for entry in std::fs::read_dir(self.disc_dir(id))? {
            let entry = entry?;
            if !entry.file_type()?.is_dir() {
                continue;
            }
            if let Some(g) = entry.file_name().to_str().and_then(generation_of) {
                out.push(g);
            }
        }
        out.sort_unstable();
        Ok(out)
    }

    /// 作業用の `tmp/` を空にする（起動時と各実行の終わり）。消すのは `tmp/` の中だけで、中の
    /// symlink は辿らない（成果物の世代に及ばない）
    pub fn clear_tmp(&self, id: &DiscId) -> Result<()> {
        let tmp = self.tmp_dir(id);
        match std::fs::symlink_metadata(&tmp) {
            Ok(m) if m.is_dir() => std::fs::remove_dir_all(&tmp)?,
            Ok(_) => std::fs::remove_file(&tmp)?,
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        std::fs::create_dir(&tmp)?;
        Ok(())
    }

    pub fn load_draft(&self, id: &DiscId) -> Result<DraftFile> {
        let path = self.draft_path(id);
        let bytes = std::fs::read(&path)
            .map_err(|e| invalid(format!("{} を読めません: {e}", path.display())))?;
        let d: DraftFile = serde_json::from_slice(&bytes)
            .map_err(|e| invalid(format!("{} が壊れています: {e}", path.display())))?;
        if d.version != DRAFT_VERSION {
            return Err(invalid(format!(
                "{} は知らない版です（{}）",
                path.display(),
                d.version
            )));
        }
        Ok(d)
    }

    /// 下書きを書く（disc.json とは別の鍵。吸い出し中の書き込みとぶつからない）
    pub fn save_draft(&self, id: &DiscId, d: &DraftFile) -> Result<()> {
        let bytes = serde_json::to_vec_pretty(d)
            .map_err(|e| invalid(format!("{DRAFT_FILE} を書けない: {e}")))?;
        let lock = file_lock(&self.draft_path(id));
        let _g = lock.lock().unwrap_or_else(|e| e.into_inner());
        write_durable(&self.disc_dir(id), DRAFT_FILE, &bytes)
    }

    /// 下書きの鍵の中で load → `f` → 書き込み（同時の保存が同じ rev を 2 回振らない）。`f` が Err なら書かない
    pub fn update_draft(
        &self,
        id: &DiscId,
        f: impl FnOnce(&mut DraftFile) -> Result<()>,
    ) -> Result<DraftFile> {
        let lock = file_lock(&self.draft_path(id));
        let _g = lock.lock().unwrap_or_else(|e| e.into_inner());
        let mut d = self.load_draft(id)?;
        f(&mut d)?;
        d.version = DRAFT_VERSION;
        let bytes = serde_json::to_vec_pretty(&d)
            .map_err(|e| invalid(format!("{DRAFT_FILE} を書けない: {e}")))?;
        write_durable(&self.disc_dir(id), DRAFT_FILE, &bytes)?;
        Ok(d)
    }

    /// 起動時の回復（取り込みを動かす前に 1 回だけ呼ぶ）。`Reading` / `Encoding` の盤を `Interrupted`
    /// にし、確定していない世代 `a<M>/`（M > artifacts）を外し、全盤の `tmp/` を空にする。
    /// 返り値は直した盤（状態か世代を直したもの）。状態は `Done` のままで確定していない世代だけを
    /// 外した盤も入る（「中断」の通知には `state == Interrupted` で絞ること）。
    /// 読めない盤は `tmp/` の掃除だけして残す。1 枚の失敗は警告にしてほかの盤の回復を続ける
    pub fn recover(&self) -> Result<Vec<DiscId>> {
        let rd = match std::fs::read_dir(&self.root) {
            Ok(rd) => rd,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e.into()),
        };
        let mut ids = Vec::new();
        for entry in rd {
            let entry = entry?;
            if !entry.file_type()?.is_dir() {
                continue;
            }
            if let Some(id) = entry.file_name().to_str().and_then(DiscId::parse) {
                ids.push(id);
            }
        }
        ids.sort();
        let mut fixed = Vec::new();
        for id in ids {
            // 1 枚の失敗でほかの盤の回復を止めない（警告を出して次へ）
            if let Err(e) = self.clear_tmp(&id) {
                eprintln!("警告: 盤 {id} の作業用ファイルを消せません（{e}）");
            }
            match self.recover_disc(&id) {
                Ok(true) => fixed.push(id),
                Ok(false) => {}
                Err(e) => eprintln!("警告: 盤 {id} を回復できないので飛ばします（{e}）"),
            }
        }
        Ok(fixed)
    }

    /// 確定していない世代 `a<M>/`（M > artifacts）を外す（recover と同じ規則。消さない）。
    /// 取り込みが失敗・取り消しで終わったときに呼ぶ。外したら true
    pub fn abandon_uncommitted(&self, id: &DiscId) -> Result<bool> {
        let lock = file_lock(&self.record_path(id));
        let _g = lock.lock().unwrap_or_else(|e| e.into_inner());
        let r = self.load(id)?;
        self.abandon_above(id, r.artifacts)
    }

    /// `artifacts` より新しい世代を外す。1 つ外せなくても残りは試みる。鍵を持って呼ぶこと
    fn abandon_above(&self, id: &DiscId, artifacts: u32) -> Result<bool> {
        let mut changed = false;
        for g in self.generations(id)?.into_iter().filter(|&g| g > artifacts) {
            match self.abandon(id, g) {
                Ok(()) => changed = true,
                Err(e) => eprintln!("警告: 盤 {id} の確定していない a{g} を外せません（{e}）"),
            }
        }
        Ok(changed)
    }

    /// 1 枚の回復。世代を外せなくても状態の直しは試みる。直したら true
    fn recover_disc(&self, id: &DiscId) -> Result<bool> {
        let lock = file_lock(&self.record_path(id));
        let _g = lock.lock().unwrap_or_else(|e| e.into_inner());
        let mut r = self.load(id)?;
        let mut changed = match self.abandon_above(id, r.artifacts) {
            Ok(c) => c,
            Err(e) => {
                eprintln!("警告: 盤 {id} の成果物の世代を数えられません（{e}）");
                false
            }
        };
        let mut dirty = false;
        if matches!(r.state, RipState::Reading | RipState::Encoding) {
            r.state = RipState::Interrupted;
            r.error = Some(INTERRUPTED_MESSAGE.into());
            r.updated_at = now_epoch();
            dirty = true;
        }
        // 送信の途中で止まった盤は「続きから送る」を待つ（勝手に送り始めない）
        if let Some(st) = r.send.as_mut().filter(|s| {
            matches!(
                s.phase,
                SendPhase::Queued | SendPhase::Sending | SendPhase::Publishing
            )
        }) {
            st.phase = SendPhase::Paused;
            dirty = true;
        }
        if dirty {
            self.write_record(&r)?;
            changed = true;
        }
        Ok(changed)
    }

    /// 同じ CTDB 形式の TOC の盤のうち `Done` の一番新しいもの（失敗・中断・取り消しは数えない）
    pub fn find_by_toc(&self, ctdb_toc: &str) -> Result<Option<DiscRecord>> {
        Ok(self
            .list()?
            .into_iter()
            .filter_map(|l| match l {
                Listed::Ok(r) if r.state == RipState::Done && r.toc == ctdb_toc => Some(r),
                _ => None,
            })
            .max_by(|a, b| {
                (a.created_at, a.updated_at, &a.id).cmp(&(b.created_at, b.updated_at, &b.id))
            }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn toc() -> Toc {
        Toc::parse("1 3 30150 150 10150 20150").unwrap()
    }

    fn new_disc(now: i64) -> NewDisc {
        NewDisc {
            toc: toc(),
            ids: DiscIds::default(),
            drive_model: Some("TEST DRIVE".into()),
            host: "mac".into(),
            now,
        }
    }

    fn store() -> (TempDir, StagingStore) {
        let d = tempfile::tempdir().unwrap();
        let s = StagingStore::new(d.path());
        (d, s)
    }

    fn disc_in_state(state: RipState) -> (TempDir, StagingStore, DiscId) {
        let (d, s) = store();
        let r = s.create(new_disc(100)).unwrap();
        s.update(&r.id, |r| {
            r.state = state;
            Ok(())
        })
        .unwrap();
        (d, s, r.id)
    }

    fn save_draft_title(s: &StagingStore, id: &DiscId, title: &str) {
        let mut d = s.load_draft(id).unwrap();
        d.metadata.tracks[0].title = title.into();
        d.rev += 1;
        s.save_draft(id, &d).unwrap();
    }

    fn track(n: u8) -> TrackFile {
        TrackFile {
            name: format!("{n:02}.flac"),
            number: n,
            pcm_md5: "0".repeat(32),
            samples: 1000,
            size: 10,
        }
    }

    /// 世代を 1 つ組み立てて確定する（各ファイルの中身は `tag` から作る）
    fn commit_gen(s: &StagingStore, id: &DiscId, tag: &str) -> DiscRecord {
        let mut r = s.load(id).unwrap();
        let (g, dir) = s.begin_generation(&r).unwrap();
        write_set(&dir, tag);
        r.tracks = (1..=3).map(track).collect();
        r.rip_id = new_rip_id().unwrap();
        r.state = RipState::Done;
        s.commit_generation(&mut r, g, &|_| false).unwrap();
        r
    }

    fn set_files() -> Vec<String> {
        let mut v: Vec<String> = (1..=3).map(|n| format!("{n:02}.flac")).collect();
        v.extend(["rip.log", "disc.cue", "disc.toc", "spindle-inbox.json"].map(String::from));
        v
    }

    fn write_set(dir: &Path, tag: &str) {
        for f in set_files() {
            std::fs::write(dir.join(&f), format!("{tag}:{f}")).unwrap();
        }
    }

    fn assert_set(dir: &Path, tag: &str) {
        for f in set_files() {
            assert_eq!(
                std::fs::read_to_string(dir.join(&f)).unwrap(),
                format!("{tag}:{f}"),
                "{}",
                dir.join(&f).display()
            );
        }
    }

    fn abandoned(s: &StagingStore, id: &DiscId, g: u32) -> Vec<PathBuf> {
        let prefix = format!("abandoned-a{g}-");
        std::fs::read_dir(s.disc_dir(id))
            .unwrap()
            .map(|e| e.unwrap())
            .filter(|e| e.file_name().to_string_lossy().starts_with(&prefix))
            .map(|e| e.path())
            .collect()
    }

    #[test]
    fn create_then_load_roundtrip() {
        let (_d, s) = store();
        let r = s.create(new_disc(100)).unwrap();
        assert_eq!(s.load(&r.id).unwrap(), r);
        assert_eq!(r.state, RipState::Reading);
        assert_eq!(r.artifacts, 0);
        assert_eq!(r.toc, toc().ctdb_toc());
        assert_eq!(r.rip_id.len(), 32);
        let draft = s.load_draft(&r.id).unwrap();
        assert_eq!(draft.metadata.tracks.len(), 3);
        assert_eq!(
            draft
                .metadata
                .tracks
                .iter()
                .map(|t| t.number)
                .collect::<Vec<_>>(),
            vec![1, 2, 3]
        );
        assert!(draft.metadata.tracks.iter().all(|t| t.title.is_empty()));
        assert_eq!((draft.metadata.disc_no, draft.metadata.disc_count), (1, 1));
        assert_eq!(draft.base, draft.metadata);
        assert!(s.tmp_dir(&r.id).is_dir());
    }

    #[test]
    fn recover_marks_reading_as_interrupted_and_clears_tmp() {
        let (_d, store, id) = disc_in_state(RipState::Reading);
        std::fs::write(store.tmp_dir(&id).join("x.pcm"), b"pcm").unwrap();
        save_draft_title(&store, &id, "直した曲名");
        assert_eq!(store.recover().unwrap(), vec![id.clone()]);
        let r = store.load(&id).unwrap();
        assert_eq!(r.state, RipState::Interrupted);
        assert_eq!(r.error.as_deref(), Some(INTERRUPTED_MESSAGE));
        assert!(!store.tmp_dir(&id).join("x.pcm").exists());
        assert!(store.tmp_dir(&id).is_dir());
        assert_eq!(
            store.load_draft(&id).unwrap().metadata.tracks[0].title,
            "直した曲名"
        );
    }

    #[test]
    fn recover_marks_encoding_as_interrupted() {
        let (_d, store, id) = disc_in_state(RipState::Encoding);
        assert_eq!(store.recover().unwrap(), vec![id.clone()]);
        assert_eq!(store.load(&id).unwrap().state, RipState::Interrupted);
    }

    #[test]
    fn recover_leaves_done_discs_untouched() {
        let (_d, s, id) = disc_in_state(RipState::Reading);
        commit_gen(&s, &id, "one");
        let before = std::fs::read(s.disc_dir(&id).join(DISC_FILE)).unwrap();
        assert_eq!(s.recover().unwrap(), Vec::<DiscId>::new());
        assert_eq!(
            std::fs::read(s.disc_dir(&id).join(DISC_FILE)).unwrap(),
            before
        );
        assert_set(&s.artifact_dir(&id, 1), "one");
    }

    #[test]
    fn crash_before_commit_keeps_old_generation() {
        for step in [CommitStep::AfterAssemble, CommitStep::BeforeCommit] {
            let (_d, s, id) = disc_in_state(RipState::Reading);
            let old = commit_gen(&s, &id, "one");
            let mut r = s.load(&id).unwrap();
            let (g, dir) = s.begin_generation(&r).unwrap();
            assert_eq!(g, 2);
            write_set(&dir, "two");
            r.tracks = (1..=3).map(track).collect();
            r.rip_id = new_rip_id().unwrap();
            assert!(matches!(
                s.commit_generation(&mut r, g, &|x| x == step),
                Err(Error::Crash(_))
            ));
            assert_eq!(s.recover().unwrap(), vec![id.clone()], "{step:?}");
            let now = s.load(&id).unwrap();
            assert_eq!(now.artifacts, 1, "{step:?}");
            assert_eq!(now.rip_id, old.rip_id, "{step:?}");
            assert_set(&s.artifact_dir(&id, 1), "one");
            assert!(!s.artifact_dir(&id, 2).exists(), "{step:?}");
            let ab = abandoned(&s, &id, 2);
            assert_eq!(ab.len(), 1, "{step:?}");
            assert_set(&ab[0], "two");
        }
    }

    #[test]
    fn crash_after_commit_keeps_new_generation() {
        let (_d, s, id) = disc_in_state(RipState::Reading);
        commit_gen(&s, &id, "one");
        let mut r = s.load(&id).unwrap();
        let (g, dir) = s.begin_generation(&r).unwrap();
        write_set(&dir, "two");
        r.tracks = (1..=3).map(track).collect();
        let new_id = new_rip_id().unwrap();
        r.rip_id = new_id.clone();
        assert!(matches!(
            s.commit_generation(&mut r, g, &|x| x == CommitStep::AfterCommit),
            Err(Error::Crash(_))
        ));
        assert_eq!(s.recover().unwrap(), Vec::<DiscId>::new());
        let now = s.load(&id).unwrap();
        assert_eq!(now.artifacts, 2);
        assert_eq!(now.rip_id, new_id);
        assert_set(&s.artifact_dir(&id, 2), "two");
        assert_set(&s.artifact_dir(&id, 1), "one");
        assert!(abandoned(&s, &id, 2).is_empty());
    }

    #[test]
    fn begin_generation_moves_leftover_aside() {
        let (_d, s, id) = disc_in_state(RipState::Reading);
        let r = s.load(&id).unwrap();
        let (_, dir) = s.begin_generation(&r).unwrap();
        write_set(&dir, "left");
        let (g, dir) = s.begin_generation(&r).unwrap();
        assert_eq!(g, 1);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
        let ab = abandoned(&s, &id, 1);
        assert_eq!(ab.len(), 1);
        assert_set(&ab[0], "left");
    }

    #[test]
    fn commit_rejects_missing_track_file() {
        let (_d, s, id) = disc_in_state(RipState::Reading);
        let mut r = s.load(&id).unwrap();
        let (g, dir) = s.begin_generation(&r).unwrap();
        std::fs::write(dir.join("01.flac"), b"x").unwrap();
        r.tracks = (1..=2).map(track).collect();
        assert!(s.commit_generation(&mut r, g, &|_| false).is_err());
        assert_eq!(s.load(&id).unwrap().artifacts, 0);
    }

    #[test]
    fn tmp_cleanup_never_touches_artifact_generations() {
        let (_d, s, id) = disc_in_state(RipState::Reading);
        commit_gen(&s, &id, "one");
        let tmp = s.tmp_dir(&id);
        std::fs::write(tmp.join("x.pcm"), b"pcm").unwrap();
        std::fs::create_dir(tmp.join("sub")).unwrap();
        std::fs::write(tmp.join("sub").join("y.flac"), b"enc").unwrap();
        // tmp の中から成果物を指す symlink があっても辿らない
        std::os::unix::fs::symlink(s.artifact_dir(&id, 1), tmp.join("link")).unwrap();
        std::os::unix::fs::symlink(s.artifact_dir(&id, 1).join("01.flac"), tmp.join("f")).unwrap();
        s.clear_tmp(&id).unwrap();
        assert_eq!(std::fs::read_dir(&tmp).unwrap().count(), 0);
        assert_set(&s.artifact_dir(&id, 1), "one");
        std::fs::write(tmp.join("x.pcm"), b"pcm").unwrap();
        s.recover().unwrap();
        assert_eq!(std::fs::read_dir(&tmp).unwrap().count(), 0);
        assert_set(&s.artifact_dir(&id, 1), "one");
        assert_eq!(s.load(&id).unwrap().artifacts, 1);
    }

    #[test]
    fn list_reports_broken_dir_with_reason_and_keeps_it() {
        let (_d, s) = store();
        let good = s.create(new_disc(100)).unwrap();
        let bad = s.create(new_disc(200)).unwrap();
        std::fs::write(s.disc_dir(&bad.id).join(DISC_FILE), b"{broken").unwrap();
        let got = s.list().unwrap();
        assert_eq!(got.len(), 2);
        assert_eq!(got[0], Listed::Ok(good));
        match &got[1] {
            Listed::Broken { dir, reason } => {
                assert_eq!(dir, bad.id.as_str());
                assert!(reason.contains("disc.json"), "{reason}");
            }
            other => panic!("{other:?}"),
        }
        assert!(s.disc_dir(&bad.id).is_dir());
        // 回復も読めない盤を消さない
        s.recover().unwrap();
        assert!(s.disc_dir(&bad.id).join(DISC_FILE).exists());
    }

    #[test]
    fn list_orders_newest_first() {
        let (_d, s) = store();
        let a = s.create(new_disc(100)).unwrap();
        let b = s.create(new_disc(300)).unwrap();
        let c = s.create(new_disc(200)).unwrap();
        let ids: Vec<DiscId> = s
            .list()
            .unwrap()
            .into_iter()
            .map(|l| match l {
                Listed::Ok(r) => r.id,
                other => panic!("{other:?}"),
            })
            .collect();
        assert_eq!(ids, vec![b.id, c.id, a.id]);
    }

    #[test]
    fn find_by_toc_returns_newest_done_only() {
        let (_d, s) = store();
        let ctdb = toc().ctdb_toc();
        let set = |now: i64, state: RipState| {
            let r = s.create(new_disc(now)).unwrap();
            s.update(&r.id, |r| {
                r.state = state;
                Ok(())
            })
            .unwrap()
        };
        let failed_only = set(500, RipState::Failed);
        assert_eq!(s.find_by_toc(&ctdb).unwrap(), None);
        let old_done = set(100, RipState::Done);
        set(300, RipState::Interrupted);
        set(400, RipState::Cancelled);
        assert_eq!(
            s.find_by_toc(&ctdb).unwrap().map(|r| r.id),
            Some(old_done.id.clone())
        );
        let newer_done = set(200, RipState::Done);
        assert_eq!(
            s.find_by_toc(&ctdb).unwrap().map(|r| r.id),
            Some(newer_done.id)
        );
        assert_eq!(s.find_by_toc("0:1:2").unwrap(), None);
        let _ = failed_only;
    }

    #[test]
    fn concurrent_updates_do_not_lose_fields() {
        let (_d, s, id) = disc_in_state(RipState::Reading);
        let s = Arc::new(s);
        let t1 = {
            let (s, id) = (s.clone(), id.clone());
            std::thread::spawn(move || {
                for i in 0..100 {
                    s.update(&id, |r| {
                        r.error = Some(format!("e{i}"));
                        Ok(())
                    })
                    .unwrap();
                }
            })
        };
        let t2 = {
            let (s, id) = (s.clone(), id.clone());
            std::thread::spawn(move || {
                for i in 0..100 {
                    s.update(&id, |r| {
                        r.host = format!("h{i}");
                        Ok(())
                    })
                    .unwrap();
                }
            })
        };
        t1.join().unwrap();
        t2.join().unwrap();
        let r = s.load(&id).unwrap();
        assert_eq!(r.error.as_deref(), Some("e99"));
        assert_eq!(r.host, "h99");
    }

    #[test]
    fn update_error_does_not_write() {
        let (_d, s, id) = disc_in_state(RipState::Reading);
        let before = s.load(&id).unwrap();
        assert!(s
            .update(&id, |r| {
                r.host = "changed".into();
                Err(Error::Stop("no".into()))
            })
            .is_err());
        assert_eq!(s.load(&id).unwrap(), before);
    }

    #[test]
    fn update_cannot_change_artifacts() {
        let (_d, s, id) = disc_in_state(RipState::Reading);
        let before = s.load(&id).unwrap();
        let got = s.update(&id, |r| {
            r.artifacts = 1;
            Ok(())
        });
        assert!(got.is_err());
        assert_eq!(s.load(&id).unwrap(), before);
    }

    #[test]
    fn recover_continues_past_a_failing_disc() {
        use std::os::unix::fs::PermissionsExt;
        let (_d, s) = store();
        let ok = s.create(new_disc(100)).unwrap();
        // tmp の中身を消せない盤（状態の直しはできる）
        let stuck_tmp = s.create(new_disc(200)).unwrap();
        let tmp = s.tmp_dir(&stuck_tmp.id);
        std::fs::write(tmp.join("x.pcm"), b"pcm").unwrap();
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o555)).unwrap();
        // ディレクトリごと読めない盤
        let locked = s.create(new_disc(300)).unwrap();
        let locked_dir = s.disc_dir(&locked.id);
        std::fs::set_permissions(&locked_dir, std::fs::Permissions::from_mode(0o000)).unwrap();

        let got = s.recover();

        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::set_permissions(&locked_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut got = got.unwrap();
        got.sort();
        let mut want = vec![ok.id.clone(), stuck_tmp.id.clone()];
        want.sort();
        assert_eq!(got, want);
        assert_eq!(s.load(&ok.id).unwrap().state, RipState::Interrupted);
        assert_eq!(s.load(&stuck_tmp.id).unwrap().state, RipState::Interrupted);
        assert_eq!(s.load(&locked.id).unwrap().state, RipState::Reading);
        assert!(locked_dir.join(DISC_FILE).exists());
    }

    #[test]
    fn disc_id_rejects_path_like_values() {
        assert!(DiscId::parse("../x").is_none());
        assert!(DiscId::parse("..%2f0123456789ab").is_none());
        assert!(DiscId::parse("0123456789ABCDEF").is_none());
        assert!(DiscId::parse("0123456789abcde").is_none());
        assert!(DiscId::parse("0123456789abcdef0").is_none());
        assert!(DiscId::parse("0123456789abcdef").is_some());
        let id = DiscId::new().unwrap();
        assert_eq!(DiscId::parse(id.as_str()), Some(id));
        assert!(serde_json::from_str::<DiscId>("\"../etc/passwd\"").is_err());
    }
}
