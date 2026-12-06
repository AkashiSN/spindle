//! `download` ジョブ（選んだ曲を指定の形式で zip にまとめる）。並列 1、`max_attempts` 1。
//! payload は [`DownloadPayload`]（投入時に解決した曲の id の列・形式・ビットレート）。
//!
//! 流れ:
//! 1. 置き場（`[download].dir`）を用意し、このジョブの古い `<job_id>.zip.part` と、保持期間を過ぎた
//!    `<id>.zip`（待ち・実行中のジョブのものを除く）を消す。期限切れの掃除の失敗は警告に留める
//! 2. 行を読み直し、見込みサイズと置き場の空きを比べる。足りなければ `Fatal`
//! 3. `<job_id>.zip.part` に `ZipWriter` で書く（全エントリ Stored・zip64）。曲ごとに原本を
//!    root から開いて fstat を行と照合し、同じ形式ならそのまま、違えば ffmpeg で置き場の
//!    `spindle-download-<16hex>.<ext>` に変換してから入れる。見つからない（行が消えた曲を
//!    含む）・変わっていた・形式が分からない・変換に失敗した曲は飛ばして note に残す（ジョブは
//!    失敗させない。全曲飛ばしても空の zip で完了する）。ffmpeg を起動できない・書き出し先に書けないといった
//!    環境の失敗はどの曲でも同じなので、ジョブを `Fatal` で失敗させる
//!    カバー画像を入れる指定（`cover`）なら、変換する曲（WAV を除く）に長辺 768 の JPEG を 1 枚埋める
//!    （トラックの画像、無ければアルバムの画像。Derived と同じキャッシュを使う）。そのまま入れる曲は触らない
//! 4. 1 曲ごとに `progress`（取り消しもここで効く）。終わったら `.part` を `<job_id>.zip` へ rename
//!
//! 冪等: 途中で止まったら `.part` と中間ファイルはガードが消し、再開時は最初から作り直す。
//! SIGKILL などでガードが走らなかった残りは起動時に [`DownloadStore::sweep_dir`] が消す。
//! ファイルはロックしない（読むだけ。原本が書き換わっていたら照合で外れるので飛ばす）

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use lofty::picture::{MimeType, Picture, PictureType};
use serde::{Deserialize, Serialize};
use zip::write::FullFileOptions;
use zip::{CompressionMethod, ZipWriter};

use crate::db::downloads::{self as dbdl, DownloadRow};
use crate::db::now_epoch;
use crate::db::Db;
use crate::domain::download::{
    action_for, cover_allowance, entry_names, estimate_bytes, resolve_bitrate, Action, Format,
    SizeInput,
};
use crate::domain::relpath::RelPath;
use crate::domain::tags::Codec;
use crate::fsroot::{self, FsError, RootDir};
use crate::jobs::handlers::thumbnail::cover_bytes;
use crate::jobs::note::{human_bytes, NOTE_LIST_MAX};
use crate::jobs::process::ProcessError;
use crate::jobs::{
    BoxFuture, Handler, HandlerResult, JobContext, JobError, JobType, NewJob, Outcome, TempGuard,
};
use crate::media::artwork::{ArtworkStore, ThumbFormat};
use crate::media::encode::EncodeError;
use crate::media::export::{ExportEncoder, ExportSpec};

const DEDUP_PREFIX: &str = "download:";
/// 変換の中間ファイルの名前の前置き
const TMP_PREFIX: &str = "spindle-download-";
/// 作成中の zip の接尾辞
const PART_SUFFIX: &str = ".part";
/// 受け取り済みの印の接尾辞（`<job_id>.received`）
const RECEIVED_SUFFIX: &str = ".received";

/// 飛ばした理由
const MISSING: &str = "見つからない";
const CHANGED: &str = "ファイルが変わっていた";
const UNKNOWN_CODEC: &str = "形式が分からない";
const ENCODE_FAILED: &str = "変換に失敗した";

/// 変換した曲に埋めるカバー画像の長辺（Derived と同じ。`thumbs/<hex>/768.jpg` を共有する）
const COVER_SIZE: u32 = 768;

/// ジョブの payload
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DownloadPayload {
    pub track_ids: Vec<i64>,
    pub format: Format,
    /// kbps（flac / wav は無し。非可逆で無ければ既定値）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bitrate: Option<u32>,
    /// 組の名前（投入時に選択の中身から決める。一覧と zip の名前に使う）。この項を足す前のジョブは無し
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// 変換した曲にカバー画像を埋めるか。この項を足す前のジョブは埋めない
    #[serde(default)]
    pub cover: bool,
}

/// ダウンロードジョブ。dedup_key は毎回の乱数（同じ選択を 2 回押せば 2 つできる）
pub fn new_download_job(p: &DownloadPayload) -> NewJob {
    let payload = serde_json::to_value(p).unwrap_or_default();
    NewJob::new(JobType::Download, payload)
        .dedup_key(format!("{DEDUP_PREFIX}{}", random_hex(16)))
        .max_attempts(1)
}

/// `n` バイトの乱数の 16 進表記。乱数が取れなければ時刻とプロセス番号で代える（重複除けにだけ使う）
fn random_hex(n: usize) -> String {
    let mut raw = vec![0u8; n];
    if let Err(e) = getrandom::fill(&mut raw) {
        tracing::warn!(error = %e, "乱数を取れないので時刻で代える");
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let seed = nanos ^ (u128::from(std::process::id()) << 96);
        for (i, b) in raw.iter_mut().enumerate() {
            *b = (seed >> ((i % 16) * 8)) as u8;
        }
    }
    raw.iter().map(|b| format!("{b:02x}")).collect()
}

/// zip のエントリの指定。音声は圧縮が効かないので Stored、4 GiB 超に備えて zip64。
///
/// 更新日時は原本の mtime（`mtime_secs`、UNIX 秒。変換したものも原本の日時）。zip の本来の日時（DOS
/// 時刻）は時差を持たないので、このプロセスのローカル時刻（`TZ`）で書き、UTC の拡張タイムスタンプ
/// （0x5455）も添える（多くの展開ツールはこちらを優先する）。DOS 時刻で表せない日時（1980 年より前など）は
/// DOS 時刻だけ既定（1980-01-01）のままにする
pub fn entry_options(mtime_secs: i64) -> FullFileOptions<'static, 'static> {
    let mut opts = FullFileOptions::default()
        .compression_method(CompressionMethod::Stored)
        .large_file(true);
    if let Some(dt) = local_offset(mtime_secs).and_then(|off| dos_datetime(mtime_secs, off)) {
        opts = opts.last_modified_time(dt);
    }
    if let Ok(t) = u32::try_from(mtime_secs) {
        // flags = 1（更新日時だけ）+ u32 LE
        let mut data = vec![0x01];
        data.extend_from_slice(&t.to_le_bytes());
        if let Err(e) = opts.add_extra_field(EXTENDED_TIMESTAMP, data, false) {
            tracing::warn!(error = %e, "zip に拡張タイムスタンプを書けない");
        }
    }
    opts
}

/// zip の拡張タイムスタンプ（Info-ZIP の "UT"）の見出し id
const EXTENDED_TIMESTAMP: u16 = 0x5455;

/// UNIX 秒 `secs` を、UTC からの時差 `offset_secs` の地方時の DOS 時刻にする。表せなければ None
pub fn dos_datetime(secs: i64, offset_secs: i64) -> Option<zip::DateTime> {
    let local = secs.checked_add(offset_secs)?;
    let (y, m, d) = super::backup::civil_from_days(local.div_euclid(86_400));
    let sod = local.rem_euclid(86_400);
    let small = |v: i64| u8::try_from(v).ok();
    zip::DateTime::from_date_and_time(
        u16::try_from(y).ok()?,
        small(m)?,
        small(d)?,
        small(sod / 3600)?,
        small(sod % 3600 / 60)?,
        small(sod % 60)?,
    )
    .ok()
}

/// その時点のこのプロセスのローカル時刻の UTC からの時差（秒）。`TZ` が無ければ /etc/localtime
fn local_offset(secs: i64) -> Option<i64> {
    let t = libc::time_t::try_from(secs).ok()?;
    // SAFETY: tm は C の構造体でゼロ初期化が有効な値。localtime_r は渡した t と tm だけを読み書きし、
    // 失敗すると NULL を返す（そのときは tm を使わない）
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    let r = unsafe { libc::localtime_r(&t, &mut tm) };
    if r.is_null() {
        return None;
    }
    Some(tm.tm_gmtoff)
}

/// zip の実体の見分け（inode と ctime）。`jobs.id` は再利用され、消した zip の inode もファイルシステムが
/// 使い回しうるので、inode だけでは別の zip と一致しうる。zip は rename で置くので作り直せば ctime（ナノ秒）が変わる
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ZipVersion {
    pub ino: u64,
    pub ctime: i64,
    pub ctime_nsec: i64,
}

impl ZipVersion {
    pub fn of(md: &std::fs::Metadata) -> Self {
        use std::os::unix::fs::MetadataExt as _;
        Self {
            ino: md.ino(),
            ctime: md.ctime(),
            ctime_nsec: md.ctime_nsec(),
        }
    }
}

/// zip の置き場（`[download].dir`）。完成 `<job_id>.zip`、作成中 `<job_id>.zip.part`、
/// 変換の中間 `spindle-download-<16hex>.<ext>`
#[derive(Debug, Clone)]
pub struct DownloadStore {
    dir: PathBuf,
}

impl DownloadStore {
    pub fn new(dir: PathBuf) -> Self {
        Self { dir }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn zip_path(&self, job_id: i64) -> PathBuf {
        self.dir.join(format!("{job_id}.zip"))
    }

    pub fn part_path(&self, job_id: i64) -> PathBuf {
        self.dir.join(format!("{job_id}.zip{PART_SUFFIX}"))
    }

    /// 受け取り済みの印（`/file` が最後のバイトまで送り出したら置く空のファイル）
    pub fn received_path(&self, job_id: i64) -> PathBuf {
        self.dir.join(format!("{job_id}{RECEIVED_SUFFIX}"))
    }

    /// 受け取り済みの印を置く（既にあればそのまま）
    pub fn mark_received(&self, job_id: i64) -> io::Result<()> {
        use std::os::unix::fs::OpenOptionsExt as _;
        File::options()
            .write(true)
            .create(true)
            .truncate(false)
            .custom_flags(libc::O_NOFOLLOW)
            .open(self.received_path(job_id))
            .map(drop)
    }

    /// `<job_id>.zip` が `version` の通常ファイルのままなら受け取り済みの印を置く。送っている間に
    /// zip が消された・別のものに変わったときは置かない（Ok）
    pub fn mark_received_if_same(&self, job_id: i64, version: ZipVersion) -> io::Result<()> {
        match std::fs::symlink_metadata(self.zip_path(job_id)) {
            Ok(m) if m.is_file() && ZipVersion::of(&m) == version => self.mark_received(job_id),
            Ok(_) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e),
        }
    }

    /// 受け取り済みの印があるか（通常ファイルのときだけ）
    pub fn is_received(&self, job_id: i64) -> bool {
        std::fs::symlink_metadata(self.received_path(job_id)).is_ok_and(|m| m.is_file())
    }

    /// このジョブの置き場のファイル（zip・作成中・受け取り済みの印）を消す（利用者の削除）。
    /// 消した zip のバイト数。どれかが消せなければ Err（残りも試す）
    pub fn remove_job_files(&self, job_id: i64) -> io::Result<u64> {
        let zip = self.zip_path(job_id);
        let bytes = std::fs::symlink_metadata(&zip)
            .ok()
            .filter(|m| m.is_file())
            .map_or(0, |m| m.len());
        let mut first_err = None;
        for p in [zip, self.part_path(job_id), self.received_path(job_id)] {
            if let Err(e) = remove_if_exists(&p) {
                tracing::warn!(path = %p.display(), error = %e, "ダウンロードのファイルを消せない");
                first_err.get_or_insert(e);
            }
        }
        match first_err {
            Some(e) => Err(e),
            None => Ok(bytes),
        }
    }

    fn tmp_path(&self, ext: &str) -> PathBuf {
        self.dir
            .join(format!("{TMP_PREFIX}{}.{ext}", random_hex(8)))
    }

    /// 置き場の通常ファイルを名前つきで列挙する。置き場が無ければ空
    fn files(&self) -> io::Result<Vec<(String, std::fs::Metadata, PathBuf)>> {
        let rd = match std::fs::read_dir(&self.dir) {
            Ok(rd) => rd,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e),
        };
        let mut out = Vec::new();
        for entry in rd {
            let entry = entry?;
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            let md = match std::fs::symlink_metadata(entry.path()) {
                Ok(md) => md,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e),
            };
            if md.is_file() {
                out.push((name, md, entry.path()));
            }
        }
        Ok(out)
    }

    /// 起動時の掃除。作成中（`*.part`）と変換の中間（`spindle-download-*`）を消す。消した数。
    /// 1 件消せなくても警告を出して残りを続ける（置き場を一覧できないときだけ Err。起動を止める）
    pub fn sweep_dir(&self) -> io::Result<usize> {
        self.sweep_dir_with(remove_if_exists)
    }

    fn sweep_dir_with(&self, remove: impl Fn(&Path) -> io::Result<bool>) -> io::Result<usize> {
        let mut n = 0;
        for (name, _, path) in self.files()? {
            if !(name.ends_with(PART_SUFFIX) || name.starts_with(TMP_PREFIX)) {
                continue;
            }
            match remove(&path) {
                Ok(true) => n += 1,
                Ok(false) => {}
                Err(e) => {
                    tracing::warn!(path = %path.display(), error = %e, "ダウンロードの置き場の残りを消せない");
                }
            }
        }
        Ok(n)
    }

    /// `<id>.zip` のうち、mtime が `finished_before`（UNIX 秒）より古く、`live_job_ids`
    /// （待ち・実行中）に無いものを消す。消した数とバイト数。同じ条件の `<id>.zip.part`（数えない）と、
    /// zip の無くなった `<id>.received`（数えない）も消す。
    /// 1 件消せなくても警告を出して残りを続ける（置き場を一覧できないときだけ Err）
    pub fn remove_expired(
        &self,
        finished_before: i64,
        live_job_ids: &HashSet<i64>,
    ) -> io::Result<(usize, u64)> {
        self.remove_expired_with(finished_before, live_job_ids, remove_if_exists)
    }

    fn remove_expired_with(
        &self,
        finished_before: i64,
        live_job_ids: &HashSet<i64>,
        remove: impl Fn(&Path) -> io::Result<bool>,
    ) -> io::Result<(usize, u64)> {
        let (mut n, mut bytes) = (0, 0u64);
        let mut markers = Vec::new();
        for (name, md, path) in self.files()? {
            if let Some(id) = name
                .strip_suffix(RECEIVED_SUFFIX)
                .and_then(|s| s.parse::<i64>().ok())
            {
                markers.push((id, path));
                continue;
            }
            // `<id>.zip` は数える。`<id>.zip.part` は作りかけの残り（ガードが走らなかった・削除で消し損ねた）で、
            // 同じ条件で消すが数えない
            let (id, counted) = if let Some(id) = name
                .strip_suffix(".zip")
                .and_then(|s| s.parse::<i64>().ok())
            {
                (id, true)
            } else if let Some(id) = name
                .strip_suffix(PART_SUFFIX)
                .and_then(|s| s.strip_suffix(".zip"))
                .and_then(|s| s.parse::<i64>().ok())
            {
                (id, false)
            } else {
                continue;
            };
            if live_job_ids.contains(&id) {
                continue;
            }
            let mtime = match md.modified() {
                Ok(t) => t
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs() as i64)
                    .unwrap_or(0),
                Err(e) => {
                    tracing::warn!(path = %path.display(), error = %e, "ダウンロードの zip の時刻を読めない");
                    continue;
                }
            };
            if mtime >= finished_before {
                continue;
            }
            match remove(&path) {
                Ok(true) if counted => {
                    n += 1;
                    bytes += md.len();
                }
                Ok(_) => {}
                Err(e) => {
                    tracing::warn!(path = %path.display(), error = %e, "期限切れのダウンロードを消せない");
                }
            }
        }
        // zip の無くなった受け取り済みの印（数えない）
        for (id, path) in markers {
            if live_job_ids.contains(&id) || self.zip_path(id).exists() {
                continue;
            }
            if let Err(e) = remove(&path) {
                tracing::warn!(path = %path.display(), error = %e, "受け取り済みの印を消せない");
            }
        }
        Ok((n, bytes))
    }
}

/// 消せたら true、既に無ければ false
fn remove_if_exists(path: &Path) -> io::Result<bool> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

/// 置き場の空き容量の取得（テストで差し替える）
pub type FreeBytes = Arc<dyn Fn(&Path) -> io::Result<u64> + Send + Sync>;

/// テストが割り込むためのフック（`"encoded"` = 1 曲の変換が済んで zip に入れる直前）。本番では使わない
pub type TestHook = Arc<dyn Fn(&'static str, i64) -> BoxFuture<'static, ()> + Send + Sync>;

/// 非特権ユーザが使える空き容量（バイト）
fn statvfs_free(dir: &Path) -> io::Result<u64> {
    let st = rustix::fs::statvfs(dir).map_err(io::Error::from)?;
    Ok(st.f_bavail.saturating_mul(st.f_frsize))
}

#[derive(Clone)]
pub struct DownloadHandler {
    library: Arc<RootDir>,
    store: Arc<DownloadStore>,
    encoder: ExportEncoder,
    artwork: Arc<ArtworkStore>,
    db: Arc<Db>,
    retention_secs: i64,
    free_bytes: FreeBytes,
    test_hook: Option<TestHook>,
}

impl DownloadHandler {
    pub fn new(
        library: Arc<RootDir>,
        store: Arc<DownloadStore>,
        encoder: ExportEncoder,
        artwork: Arc<ArtworkStore>,
        db: Arc<Db>,
        retention_secs: i64,
    ) -> Self {
        Self {
            library,
            store,
            encoder,
            artwork,
            db,
            retention_secs,
            free_bytes: Arc::new(statvfs_free),
            test_hook: None,
        }
    }

    /// 空き容量の取得を差し替える
    pub fn with_free_bytes(mut self, f: FreeBytes) -> Self {
        self.free_bytes = f;
        self
    }

    #[doc(hidden)]
    pub fn with_test_hook(mut self, hook: TestHook) -> Self {
        self.test_hook = Some(hook);
        self
    }

    async fn hook(&self, point: &'static str, job_id: i64) {
        if let Some(h) = &self.test_hook {
            h(point, job_id).await;
        }
    }
}

impl Handler for DownloadHandler {
    fn run(&self, ctx: JobContext) -> BoxFuture<'static, HandlerResult> {
        let this = self.clone();
        Box::pin(async move { this.run_inner(ctx).await })
    }
}

fn failed(msg: impl Into<String>) -> JobError {
    JobError::Failed(anyhow::anyhow!(msg.into()))
}

fn fatal(msg: impl Into<String>) -> JobError {
    JobError::Fatal(anyhow::anyhow!(msg.into()))
}

fn join_failed(e: tokio::task::JoinError) -> JobError {
    failed(format!("作業タスクが異常終了: {e}"))
}

fn zip_failed(e: zip::result::ZipError) -> JobError {
    failed(format!("zip を書けない: {e}"))
}

/// 1 曲ぶんの予定
struct Item {
    row: DownloadRow,
    /// zip の中の名前
    name: String,
    /// 形式。飛ばすと決まっていれば理由
    codec: Result<Codec, &'static str>,
}

/// zip と、この曲を飛ばした理由（入れたら None）
type Step = (ZipWriter<File>, Option<&'static str>);

impl DownloadHandler {
    async fn run_inner(&self, ctx: JobContext) -> HandlerResult {
        let job_id = ctx.job.id;
        let p: DownloadPayload = serde_json::from_value(ctx.job.payload.clone())
            .map_err(|e| fatal(format!("payload が不正: {e}")))?;
        let bitrate = resolve_bitrate(p.format, p.bitrate).map_err(|e| fatal(e.to_string()))?;
        self.prepare_dir(job_id).await?;

        let ids = p.track_ids.clone();
        let rows = self.db.read(move |c| dbdl::load_rows(c, &ids)).await?;
        // 投入後に行ごと消えた曲（load_rows は落とす）。パスが分からないので id で残す
        let present: HashSet<i64> = rows.iter().map(|r| r.id).collect();
        let absent: Vec<String> = p
            .track_ids
            .iter()
            .filter(|id| !present.contains(id))
            .map(|id| format!("track {id}"))
            .collect();
        let names = {
            let rels: Vec<&str> = rows.iter().map(|r| r.rel_path.as_str()).collect();
            entry_names(&rels, p.format)
        };
        let items: Vec<Item> = rows
            .into_iter()
            .zip(names)
            .map(|(row, name)| {
                let codec = if row.missing {
                    Err(MISSING)
                } else {
                    Codec::parse(&row.codec).ok_or(UNKNOWN_CODEC)
                };
                Item { row, name, codec }
            })
            .collect();
        self.check_space(&items, p.format, bitrate, p.cover)?;

        // 作成中の zip。どの抜け方（取り消し・失敗・shutdown）でもガードが消す
        let part = TempGuard::new(self.store.part_path(job_id));
        let mut zip = ZipWriter::new(File::create(part.path())?);
        let total = (absent.len() + items.len()) as i64;
        let mut written = 0usize;
        let mut skipped: Vec<(&str, &'static str)> = Vec::new();
        for label in &absent {
            tracing::info!(job_id, track = %label, "ダウンロードの曲の行が無いので飛ばした");
            skipped.push((label.as_str(), MISSING));
        }
        let base = absent.len() as i64;
        if base > 0 {
            ctx.progress(base, total).await?;
        }
        // アートワーク id ごとの画像（同じアルバムの曲で作り直さない）
        let mut covers: HashMap<i64, Option<Picture>> = HashMap::new();
        for (i, item) in items.iter().enumerate() {
            let cover = if p.cover {
                self.cover_for(&ctx, &mut covers, item, p.format).await?
            } else {
                None
            };
            let (z, skip) = self
                .add_one(&ctx, zip, item, p.format, bitrate, cover)
                .await?;
            zip = z;
            match skip {
                None => written += 1,
                Some(reason) => {
                    tracing::info!(job_id, rel_path = %item.row.rel_path, reason, "ダウンロードで曲を飛ばした");
                    skipped.push((item.row.rel_path.as_str(), reason));
                }
            }
            ctx.progress(base + i as i64 + 1, total).await?;
        }

        let zip_path = self.store.zip_path(job_id);
        let size = tokio::task::spawn_blocking(move || -> Result<u64, JobError> {
            let file = zip.finish().map_err(zip_failed)?;
            // 完了を記録した後に電源が落ちても欠けた zip が残らないよう、中身と rename を永続化してから終える
            file.sync_all()?;
            let size = file.metadata()?.len();
            drop(file);
            std::fs::rename(part.path(), &zip_path)?;
            let _ = part.keep();
            // ディレクトリの fsync は読めない置き場（書き込みだけ許す権限）では開けないので、失敗しても警告に留める
            if let Some(dir) = zip_path.parent() {
                if let Err(e) = File::open(dir).and_then(|d| d.sync_all()) {
                    tracing::warn!(dir = %dir.display(), error = %e, "ダウンロードの置き場を fsync できない");
                }
            }
            Ok(size)
        })
        .await
        .map_err(join_failed)??;
        Ok(Outcome::DoneWith(result_note(
            p.format, bitrate, written, size, &skipped,
        )))
    }

    /// 置き場を用意し、このジョブの id の古いファイル（zip・`.part`・受け取り済みの印）と期限切れの zip を消す
    async fn prepare_dir(&self, job_id: i64) -> Result<(), JobError> {
        let live: HashSet<i64> = self.db.read(dbdl::live_job_ids).await?;
        let store = Arc::clone(&self.store);
        let finished_before = now_epoch() - self.retention_secs;
        tokio::task::spawn_blocking(move || -> Result<(), JobError> {
            std::fs::create_dir_all(store.dir())?;
            // この id の古いファイルを全部消す。jobs.id は再利用されるので、前に同じ id だった
            // ジョブの zip・受け取り済みの印が（GC が消し損ねて）残っていると、新しいジョブが
            // 「受け取り済み」を引き継ぐ。このジョブが動いている間は同じ id の別のジョブは無い
            store.remove_job_files(job_id)?;
            // 期限切れの掃除はついで。失敗してもこのジョブは続ける（GC でも消す）
            match store.remove_expired(finished_before, &live) {
                Ok((0, _)) => {}
                Ok((n, bytes)) => tracing::info!(n, bytes, "期限切れのダウンロードを消した"),
                Err(e) => {
                    tracing::warn!(job_id, error = %e, "期限切れのダウンロードを掃除できない")
                }
            }
            Ok(())
        })
        .await
        .map_err(join_failed)?
    }

    /// 見込みサイズと置き場の空きを比べる。足りなければ `Fatal`
    fn check_space(
        &self,
        items: &[Item],
        format: Format,
        bitrate: Option<u32>,
        cover: bool,
    ) -> Result<(), JobError> {
        let need = items
            .iter()
            .filter_map(|it| {
                let codec = it.codec.ok()?;
                let r = &it.row;
                Some(
                    estimate_bytes(
                        &SizeInput {
                            codec,
                            size: r.size,
                            duration_ms: r.duration_ms,
                            sample_rate: r.sample_rate,
                            channels: r.channels,
                            bit_depth: r.bit_depth,
                        },
                        format,
                        bitrate,
                    )
                    .saturating_add(cover_allowance(codec, format, cover)),
                )
            })
            .fold(0u64, u64::saturating_add);
        let free = (self.free_bytes)(self.store.dir())
            .map_err(|e| failed(format!("空き容量を取得できない: {e}")))?;
        if need > free {
            return Err(fatal(format!(
                "空き容量が足りません（必要 {} / 空き {}）",
                human_bytes(need),
                human_bytes(free)
            )));
        }
        Ok(())
    }

    /// この曲に埋めるカバー画像（変換する曲で、埋められる形式のときだけ）。`cache` はアートワーク id ごとの結果。
    /// 画像を作れなかったら画像なしで続ける（取り消しだけは止める）
    async fn cover_for(
        &self,
        ctx: &JobContext,
        cache: &mut HashMap<i64, Option<Picture>>,
        item: &Item,
        format: Format,
    ) -> Result<Option<Picture>, JobError> {
        let Ok(codec) = item.codec else {
            return Ok(None);
        };
        if cover_allowance(codec, format, true) == 0 {
            return Ok(None);
        }
        let Some(id) = item.row.artwork_id else {
            return Ok(None);
        };
        if let Some(hit) = cache.get(&id) {
            return Ok(hit.clone());
        }
        let picture = match cover_bytes(
            &self.db,
            &self.artwork,
            self.encoder.ffmpeg(),
            id,
            COVER_SIZE,
            ThumbFormat::Jpeg,
            ctx.job.id,
            &ctx.cancel_token(),
        )
        .await
        {
            Ok(bytes) => bytes.map(|b| {
                Picture::unchecked(b)
                    .pic_type(PictureType::CoverFront)
                    .mime_type(MimeType::Jpeg)
                    .build()
            }),
            Err(JobError::Cancelled) => return Err(JobError::Cancelled),
            Err(e) => {
                tracing::warn!(job_id = ctx.job.id, artwork_id = id, error = %e, "カバー画像を作れないので画像なしで入れる");
                None
            }
        };
        cache.insert(id, picture.clone());
        Ok(picture)
    }

    /// 原本を開いて fstat を行と照合する。見つからない・変わっていたら理由
    async fn open_source(&self, row: &DownloadRow) -> Result<Result<File, &'static str>, JobError> {
        let Ok(rel) = RelPath::parse(&row.rel_path) else {
            return Ok(Err(MISSING));
        };
        let library = Arc::clone(&self.library);
        let row = row.clone();
        tokio::task::spawn_blocking(move || match library.open_file(&rel) {
            Ok(file) => {
                let st = fsroot::fstat(&file)
                    .map_err(|e| failed(format!("stat できない: {}: {e}", row.rel_path)))?;
                Ok(if row.matches(&st) {
                    Ok(file)
                } else {
                    Err(CHANGED)
                })
            }
            Err(FsError::NotFound | FsError::Symlink) => Ok(Err(MISSING)),
            Err(e) => Err(failed(format!("開けない: {}: {e}", row.rel_path))),
        })
        .await
        .map_err(join_failed)?
    }

    /// 1 曲を zip に入れる。`zip` は所有権ごと受け取って返す（await をまたいで借りない）
    async fn add_one(
        &self,
        ctx: &JobContext,
        zip: ZipWriter<File>,
        item: &Item,
        format: Format,
        bitrate: Option<u32>,
        cover: Option<Picture>,
    ) -> Result<Step, JobError> {
        let codec = match item.codec {
            Ok(c) => c,
            Err(reason) => return Ok((zip, Some(reason))),
        };
        let file = match self.open_source(&item.row).await? {
            Ok(f) => f,
            Err(reason) => return Ok((zip, Some(reason))),
        };
        let row = item.row.clone();
        let name = item.name.clone();
        // 原本の mtime（開いた FD と行が一致することは still_matches で確かめる）
        let mtime_secs = row.mtime_ns.div_euclid(1_000_000_000);
        match action_for(codec, format) {
            Action::Copy => tokio::task::spawn_blocking(move || -> Result<Step, JobError> {
                let (mut zip, mut src) = (zip, file);
                zip.start_file(name, entry_options(mtime_secs))
                    .map_err(zip_failed)?;
                io::copy(&mut src, &mut zip)?;
                // 読んでいる間に書き換わっていたら入れたものを取り消して飛ばす
                if !still_matches(&row, &src)? {
                    zip.abort_file().map_err(zip_failed)?;
                    return Ok((zip, Some(CHANGED)));
                }
                Ok((zip, None))
            })
            .await
            .map_err(join_failed)?,
            Action::Transcode { .. } => {
                let tmp = TempGuard::new(self.store.tmp_path(format.ext()));
                let spec = ExportSpec {
                    format,
                    bitrate,
                    source_lossless: codec.lossless(),
                    sample_rate: row.sample_rate,
                    channels: row.channels,
                    bit_depth: row.bit_depth,
                };
                let token = ctx.cancel_token();
                match self
                    .encoder
                    .encode(file.try_clone()?, &spec, tmp.path(), cover, &token)
                    .await
                {
                    Ok(()) => {}
                    Err(e) if e.is_cancelled() => return Err(JobError::Cancelled),
                    Err(e) => {
                        // 環境の失敗（ffmpeg を起動できない・置き場に書けない）はどの曲でも同じなので
                        // ジョブを失敗させる（`.part` と中間ファイルはガードが消す）
                        if let Some(msg) = environment_failure(&e) {
                            return Err(fatal(msg));
                        }
                        // 壊れた原本などは曲ごとに飛ばす（中間ファイルは tmp のガードが消す）
                        tracing::warn!(
                            job_id = ctx.job.id,
                            track_id = row.id,
                            rel_path = %row.rel_path,
                            error = %e,
                            "ダウンロードの変換に失敗したので飛ばす"
                        );
                        return Ok((zip, Some(ENCODE_FAILED)));
                    }
                }
                self.hook("encoded", ctx.job.id).await;
                ctx.check_cancel().await?;
                // 変換中に原本が変わっていないか（同じ FD を fstat）
                if !still_matches(&row, &file)? {
                    return Ok((zip, Some(CHANGED)));
                }
                tokio::task::spawn_blocking(move || -> Result<Step, JobError> {
                    let mut zip = zip;
                    let mut out = File::open(tmp.path())?;
                    zip.start_file(name, entry_options(mtime_secs))
                        .map_err(zip_failed)?;
                    io::copy(&mut out, &mut zip)?;
                    drop(tmp);
                    Ok((zip, None))
                })
                .await
                .map_err(join_failed)?
            }
        }
    }
}

/// 変換の失敗が曲ではなく環境のせいなら、ジョブを失敗させる理由。
/// ffmpeg の異常終了・タイムアウト（壊れた原本など）は `None`（その曲だけ飛ばす）
fn environment_failure(e: &EncodeError) -> Option<String> {
    match e {
        EncodeError::Process(ProcessError::Spawn { program, source }) => {
            Some(format!("{program} を起動できない: {source}"))
        }
        EncodeError::Io(source) => Some(format!("書き出し先に書けない: {source}")),
        EncodeError::TmpDir { path, source } => Some(format!(
            "書き出し先に書けない: {}: {source}",
            path.display()
        )),
        _ => None,
    }
}

/// 開いた FD がまだ行と一致するか
fn still_matches(row: &DownloadRow, file: &File) -> Result<bool, JobError> {
    let st =
        fsroot::fstat(file).map_err(|e| failed(format!("stat できない: {}: {e}", row.rel_path)))?;
    Ok(row.matches(&st))
}

/// 結果の note。1 行目「MP3 320k · 40 曲 · 1.2 GB」、飛ばした曲があれば 2 行目以降に 1 曲ずつ
fn result_note(
    format: Format,
    bitrate: Option<u32>,
    written: usize,
    size: u64,
    skipped: &[(&str, &str)],
) -> String {
    let label = match bitrate {
        Some(b) => format!("{} {b}k", format.label()),
        None => format.label().to_owned(),
    };
    let mut lines = vec![format!("{label} · {written} 曲 · {}", human_bytes(size))];
    for (rel, reason) in skipped.iter().take(NOTE_LIST_MAX) {
        lines.push(format!("飛ばした: {rel}（{reason}）"));
    }
    if skipped.len() > NOTE_LIST_MAX {
        lines.push(format!("…ほか {} 曲", skipped.len() - NOTE_LIST_MAX));
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn note_lists_skipped() {
        let note = result_note(
            Format::Mp3,
            Some(320),
            40,
            1_288_490_189,
            &[("A/1.flac", MISSING), ("A/2.flac", CHANGED)],
        );
        assert_eq!(
            note,
            "MP3 320k · 40 曲 · 1.2 GB\n飛ばした: A/1.flac（見つからない）\n飛ばした: A/2.flac（ファイルが変わっていた）"
        );
        assert_eq!(
            result_note(Format::Flac, None, 0, 22, &[]),
            "FLAC · 0 曲 · 22 B"
        );
    }

    #[test]
    fn note_caps_skipped_list() {
        let many: Vec<(&str, &str)> = (0..NOTE_LIST_MAX + 3).map(|_| ("x", MISSING)).collect();
        let note = result_note(Format::Wav, None, 0, 0, &many);
        assert_eq!(note.lines().count(), NOTE_LIST_MAX + 2);
        assert!(note.ends_with("…ほか 3 曲"));
    }

    #[test]
    fn remove_expired_continues_past_failure() {
        let dir = tempfile::tempdir().unwrap();
        let store = DownloadStore::new(dir.path().to_path_buf());
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(7200);
        for name in ["1.zip", "2.zip", "3.zip"] {
            let p = dir.path().join(name);
            std::fs::write(&p, b"abcd").unwrap();
            File::options()
                .write(true)
                .open(&p)
                .unwrap()
                .set_modified(old)
                .unwrap();
        }
        let cutoff = now_epoch() - 3600;
        // 2.zip だけ消せない
        let res = store.remove_expired_with(cutoff, &HashSet::new(), |p| {
            if p.ends_with("2.zip") {
                Err(io::Error::from(io::ErrorKind::PermissionDenied))
            } else {
                remove_if_exists(p)
            }
        });
        assert_eq!(res.unwrap(), (2, 8));
        assert!(dir.path().join("2.zip").exists());
        assert!(!dir.path().join("1.zip").exists());
        assert!(!dir.path().join("3.zip").exists());
    }

    #[test]
    fn sweep_dir_continues_past_failure() {
        let dir = tempfile::tempdir().unwrap();
        let store = DownloadStore::new(dir.path().to_path_buf());
        for name in [
            "1.zip.part",
            "2.zip.part",
            "spindle-download-0011223344556677.mp3",
            "3.zip",
        ] {
            std::fs::write(dir.path().join(name), b"x").unwrap();
        }
        // 2.zip.part だけ消せない
        let n = store
            .sweep_dir_with(|p| {
                if p.ends_with("2.zip.part") {
                    Err(io::Error::from(io::ErrorKind::PermissionDenied))
                } else {
                    remove_if_exists(p)
                }
            })
            .unwrap();
        assert_eq!(n, 2);
        assert!(!dir.path().join("1.zip.part").exists());
        assert!(dir.path().join("2.zip.part").exists());
        assert!(!dir
            .path()
            .join("spindle-download-0011223344556677.mp3")
            .exists());
        assert!(dir.path().join("3.zip").exists(), "完成した zip は残す");
    }

    #[test]
    fn sweep_dir_fails_when_dir_unreadable() {
        let dir = tempfile::tempdir().unwrap();
        // ディレクトリでなくファイルを置き場に指す → 一覧できない
        let file = dir.path().join("not-a-dir");
        std::fs::write(&file, b"x").unwrap();
        let store = DownloadStore::new(file);
        assert!(store.sweep_dir().is_err());
    }

    #[test]
    fn random_hex_has_requested_length() {
        let a = random_hex(16);
        assert_eq!(a.len(), 32);
        assert_ne!(a, random_hex(16));
    }
    #[test]
    fn received_marker_roundtrip_and_removed_with_job_files() {
        let dir = tempfile::tempdir().unwrap();
        let store = DownloadStore::new(dir.path().to_path_buf());
        std::fs::write(store.zip_path(5), b"abcdef").unwrap();
        std::fs::write(store.part_path(5), b"x").unwrap();
        assert!(!store.is_received(5));
        store.mark_received(5).unwrap();
        store.mark_received(5).unwrap(); // 2 回目もよい
        assert!(store.is_received(5));
        assert_eq!(store.remove_job_files(5).unwrap(), 6);
        assert!(!store.zip_path(5).exists());
        assert!(!store.part_path(5).exists());
        assert!(!store.is_received(5));
        // 何も無くてもよい
        assert_eq!(store.remove_job_files(5).unwrap(), 0);
    }

    #[test]
    fn mark_received_if_same_checks_inode() {
        let dir = tempfile::tempdir().unwrap();
        let store = DownloadStore::new(dir.path().to_path_buf());
        let version =
            |s: &DownloadStore| ZipVersion::of(&std::fs::metadata(s.zip_path(1)).unwrap());
        std::fs::write(store.zip_path(1), b"a").unwrap();
        let old = version(&store);
        // 消えた・作り直された zip には置かない
        std::fs::remove_file(store.zip_path(1)).unwrap();
        store.mark_received_if_same(1, old).unwrap();
        assert!(!store.is_received(1));
        std::fs::write(store.zip_path(1), b"b").unwrap();
        let cur = version(&store);
        for other in [
            ZipVersion {
                ino: cur.ino.wrapping_add(1),
                ..cur
            },
            // inode が使い回されても ctime が違えば別の zip
            ZipVersion {
                ctime_nsec: cur.ctime_nsec ^ 1,
                ..cur
            },
        ] {
            store.mark_received_if_same(1, other).unwrap();
            assert!(!store.is_received(1));
        }
        store.mark_received_if_same(1, cur).unwrap();
        assert!(store.is_received(1));
    }

    #[test]
    fn remove_expired_drops_orphan_markers() {
        let dir = tempfile::tempdir().unwrap();
        let store = DownloadStore::new(dir.path().to_path_buf());
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(7200);
        // 1: 期限切れの zip と印 → 両方消える。2: 期限内の zip と印 → 残る。3: zip の無い印 → 消える
        for id in [1, 2] {
            std::fs::write(store.zip_path(id), b"ab").unwrap();
            store.mark_received(id).unwrap();
        }
        File::options()
            .write(true)
            .open(store.zip_path(1))
            .unwrap()
            .set_modified(old)
            .unwrap();
        store.mark_received(3).unwrap();
        // 4: 古い作りかけ → 消える（数えない）。5: 新しい作りかけ → 残る。6: 古いが待ち・実行中 → 残る
        for id in [4, 5, 6] {
            std::fs::write(store.part_path(id), b"xyz").unwrap();
        }
        for id in [4, 6] {
            File::options()
                .write(true)
                .open(store.part_path(id))
                .unwrap()
                .set_modified(old)
                .unwrap();
        }
        let res = store.remove_expired(now_epoch() - 3600, &HashSet::from([6]));
        assert_eq!(res.unwrap(), (1, 2));
        assert!(!store.part_path(4).exists());
        assert!(store.part_path(5).exists());
        assert!(store.part_path(6).exists());
        assert!(!store.zip_path(1).exists() && !store.is_received(1));
        assert!(store.zip_path(2).exists() && store.is_received(2));
        assert!(!store.is_received(3));
    }
}
