//! `config.toml` の読み込みと検証（SPEC §13）。
//!
//! 構造は `deploy/config.example.toml` と一致させる。未知のキーは typo とみなして拒否し、
//! 値の妥当性は [`Config::parse`] で、ルートディレクトリの存在は [`Config::load`] で検証する。
//! 起動時にここで落ちるのは正しい挙動（fail-fast）。

use std::net::SocketAddr;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use ipnet::IpNet;
use serde::Deserialize;

/// 設定の読み込み・検証エラー
#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("設定ファイル {path} を読めない: {source}")]
    Read {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("設定ファイルの構文または型が不正: {0}")]
    Parse(#[from] toml::de::Error),
    #[error("設定値が不正: {0}")]
    Invalid(String),
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// 読み込んだ TOML の原文（設定画面 `GET /api/config` が返す。SPEC §12.6）。秘密は config に無い
    #[serde(skip)]
    pub source: String,
    /// 読み込んだファイルのパス（`parse` だけなら None）
    #[serde(skip)]
    pub source_path: Option<PathBuf>,
    #[serde(default)]
    pub server: ServerConfig,
    pub paths: PathsConfig,
    pub layout: LayoutConfig,
    pub rip: RipConfig,
    pub encode: EncodeConfig,
    pub replaygain: ReplayGainConfig,
    pub normalize: NormalizeConfig,
    pub scan: ScanConfig,
    pub gc: GcConfig,
    pub auth: AuthConfig,
    pub backup: BackupConfig,
    pub export: ExportConfig,
    pub musicbrainz: MusicBrainzConfig,
    /// 遡及照合 / リップ検証の照会先（P2-9）。省略時は公式サーバ
    #[serde(default)]
    pub verify: VerifyConfig,
    /// Inbox の検出（P2-10、D-68）。省略時は 60 秒
    #[serde(default)]
    pub inbox: InboxConfig,
    /// ブラウザからのアップロード。省略時は既定値
    #[serde(default)]
    pub upload: UploadConfig,
    /// ライブラリのダウンロード（選んだ曲を zip にまとめる）。省略時は既定値
    #[serde(default)]
    pub download: DownloadConfig,
    /// 偽ハイレゾ検出（P3-5、D-71）。省略時は既定値
    #[serde(default)]
    pub hires: HiresConfig,
    pub ytmusic: YtmusicConfig,
    pub bin: BinConfig,
    /// 端末への配信（P5-3b）。省略時は ADB 同期が無効
    #[serde(default)]
    pub devices: DevicesConfig,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServerConfig {
    /// 待ち受けアドレス。コンテナ内では既定の `0.0.0.0:8080` で良い
    #[serde(default = "default_listen")]
    pub listen: SocketAddr,
}

fn default_listen() -> SocketAddr {
    SocketAddr::from(([0, 0, 0, 0], 8080))
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            listen: default_listen(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PathsConfig {
    pub library: PathBuf,
    pub derived: PathBuf,
    pub archive: PathBuf,
    pub inbox: PathBuf,
    pub playlists: PathBuf,
    pub data: PathBuf,
}

impl PathsConfig {
    /// `(設定キー, パス)` の一覧。検証とログ出力で使う
    fn entries(&self) -> [(&'static str, &Path); 6] {
        [
            ("paths.library", &self.library),
            ("paths.derived", &self.derived),
            ("paths.archive", &self.archive),
            ("paths.inbox", &self.inbox),
            ("paths.playlists", &self.playlists),
            ("paths.data", &self.data),
        ]
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LayoutConfig {
    pub multi_disc: String,
    pub single_disc: String,
    pub unsorted: String,
}

/// ドライブのリードオフセット。`"auto"` か整数（サンプル数）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DriveOffset {
    Auto,
    Samples(i32),
}

impl<'de> Deserialize<'de> for DriveOffset {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Raw {
            Int(i32),
            Str(String),
        }
        match Raw::deserialize(deserializer) {
            // 照合の探索範囲（`cd::crctable::MAX_OFFSET`）の外は当てられない（D-83）
            Ok(Raw::Int(n))
                if n.unsigned_abs() <= crate::cd::crctable::MAX_OFFSET.unsigned_abs() =>
            {
                Ok(DriveOffset::Samples(n))
            }
            Ok(Raw::Int(n)) => Err(serde::de::Error::custom(format!(
                "drive_offset は ±{} サンプルの範囲: {n}",
                crate::cd::crctable::MAX_OFFSET
            ))),
            Ok(Raw::Str(s)) if s == "auto" => Ok(DriveOffset::Auto),
            Ok(Raw::Str(s)) => Err(serde::de::Error::custom(format!(
                "drive_offset は \"auto\" または整数（サンプル数）: {s:?}"
            ))),
            Err(_) => Err(serde::de::Error::custom(
                "drive_offset は \"auto\" または整数（サンプル数）",
            )),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RipConfig {
    pub device: PathBuf,
    pub drive_offset: DriveOffset,
    pub retry_on_mismatch: u32,
    pub prefer_ctdb: bool,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EncodeConfig {
    pub flac_compression: u8,
    /// Derived の系統ごとの設定（SPEC §7.6、D-75）。省略時は opus が on / 256k
    #[serde(default)]
    pub derived: DerivedConfig,
}

/// `[encode.derived.<variant>]`
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DerivedConfig {
    #[serde(default)]
    pub opus: OpusVariantConfig,
    #[serde(default)]
    pub aac: AacVariantConfig,
}

/// `[encode.derived.opus]`（`opusenc --vbr --music --bitrate <bitrate>`。D-9 追記）
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OpusVariantConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_opus_bitrate")]
    pub bitrate: u32,
}

impl Default for OpusVariantConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            bitrate: default_opus_bitrate(),
        }
    }
}

fn default_opus_bitrate() -> u32 {
    256
}

/// `[encode.derived.aac]`（ffmpeg 内蔵 `aac -b:a <bitrate>k`。Apple 向け。D-75）。節を省略したときは
/// **off**（既存の config のまま新版を起動しても aac は始まらない。RG 全件解析 → 有効化の順序を崩さない）
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AacVariantConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_aac_bitrate")]
    pub bitrate: u32,
    /// 非可逆原本（opus / ogg / mp3 / aac）も AAC へ（D-8 の例外）
    #[serde(default = "default_true")]
    pub lossy_sources: bool,
    /// 多値フィールドを 1 値に結合する区切り
    #[serde(default = "default_multi_value_separator")]
    pub multi_value_separator: String,
}

impl Default for AacVariantConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            bitrate: default_aac_bitrate(),
            lossy_sources: true,
            multi_value_separator: default_multi_value_separator(),
        }
    }
}

fn default_aac_bitrate() -> u32 {
    256
}

fn default_multi_value_separator() -> String {
    " & ".to_owned()
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReplayGainConfig {
    pub reference_lufs: f64,
    pub write_tags: bool,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NormalizeConfig {
    pub wav_to_flac: bool,
    pub flac_verify_on_import: bool,
    pub flac_fix_missing_md5: bool,
    pub flac_recompress_all: bool,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScanConfig {
    pub deep_interval_days: u32,
}

/// Inbox のポーリング（inotify はコンテナ越しに不安定なので周期投入。D-68）
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InboxConfig {
    /// 検出間隔（秒）。0 で自動なし（UI / API の手動だけ）
    #[serde(default = "default_inbox_poll")]
    pub poll_interval_secs: u32,
}

fn default_inbox_poll() -> u32 {
    60
}

impl Default for InboxConfig {
    fn default() -> Self {
        Self {
            poll_interval_secs: default_inbox_poll(),
        }
    }
}

/// ブラウザからのアップロードの上限と放置期限
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UploadConfig {
    /// 1 ファイルの宣言サイズの上限（バイト）
    #[serde(default = "default_upload_max_file")]
    pub max_file_bytes: u64,
    /// 1 アップロード全体の上限（バイト。宣言サイズ + 展開した量 + GC 待ち）
    #[serde(default = "default_upload_max_total")]
    pub max_upload_bytes: u64,
    /// 1 つの zip のエントリ数の上限
    #[serde(default = "default_upload_max_zip_entries")]
    pub max_zip_entries: u64,
    /// 公開も破棄もされず最後の操作からこの日数たったアップロードを GC が破棄扱いにする
    #[serde(default = "default_upload_stale_days")]
    pub stale_days: u32,
}

fn default_upload_max_file() -> u64 {
    8 << 30
}

fn default_upload_max_total() -> u64 {
    32 << 30
}

fn default_upload_max_zip_entries() -> u64 {
    10_000
}

fn default_upload_stale_days() -> u32 {
    30
}

/// ライブラリのダウンロード（形式を指定して zip にまとめる）の上限と置き場
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DownloadConfig {
    /// 1 回に選べる曲数の上限
    #[serde(default = "default_download_max_tracks")]
    pub max_tracks: u32,
    /// 1 回の zip の見積もりサイズの上限（バイト）
    #[serde(default = "default_download_max_bytes")]
    pub max_bytes: u64,
    /// 完成した zip を残す時間（時間）
    #[serde(default = "default_download_retention_hours")]
    pub retention_hours: u32,
    /// zip と変換の中間ファイルの置き場
    #[serde(default = "default_download_dir")]
    pub dir: PathBuf,
}

fn default_download_max_tracks() -> u32 {
    100
}

fn default_download_max_bytes() -> u64 {
    50 << 30
}

fn default_download_retention_hours() -> u32 {
    24
}

fn default_download_dir() -> PathBuf {
    PathBuf::from("/tmp/spindle-downloads")
}

impl Default for DownloadConfig {
    fn default() -> Self {
        Self {
            max_tracks: default_download_max_tracks(),
            max_bytes: default_download_max_bytes(),
            retention_hours: default_download_retention_hours(),
            dir: default_download_dir(),
        }
    }
}

impl Default for UploadConfig {
    fn default() -> Self {
        Self {
            max_file_bytes: default_upload_max_file(),
            max_upload_bytes: default_upload_max_total(),
            max_zip_entries: default_upload_max_zip_entries(),
            stale_days: default_upload_stale_days(),
        }
    }
}

/// 偽ハイレゾ検出のしきい値と自動投入（SPEC §7.10、D-71）
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HiresConfig {
    /// スキャン完了時に未検査の対象（可逆かつ >48 kHz または >16 bit）を自動投入する
    #[serde(default = "default_true")]
    pub check_on_import: bool,
    /// カットオフ周波数（Hz）がこれ以下なら「上げただけ」の疑い
    #[serde(default = "default_hires_cutoff")]
    pub cutoff_hz: u32,
    /// カットオフ前後 1 kHz の落差（dB）がこれ以上なら SRC の崖とみなす
    #[serde(default = "default_hires_cliff")]
    pub cliff_db: f64,
    /// カットオフがこれ以下なら崖に関わらず「上げただけ」（44.1 kHz の Nyquist + 余裕。>48 kHz の
    /// ファイルで 22.5 kHz 以上が空なのは録音として成立しない。D-71 追記）
    #[serde(default = "default_hires_hard_cutoff")]
    pub hard_cutoff_hz: u32,
}

fn default_true() -> bool {
    true
}

fn default_hires_cutoff() -> u32 {
    25_000
}

fn default_hires_cliff() -> f64 {
    10.0
}

fn default_hires_hard_cutoff() -> u32 {
    22_500
}

impl Default for HiresConfig {
    fn default() -> Self {
        Self {
            check_on_import: true,
            cutoff_hz: default_hires_cutoff(),
            cliff_db: default_hires_cliff(),
            hard_cutoff_hz: default_hires_hard_cutoff(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GcConfig {
    pub retention_days: u32,
    /// 終端のジョブ行（done / cancelled）を消すまでの日数。0 で消さない（P4-18）
    #[serde(default = "default_gc_jobs_done_days")]
    pub jobs_done_days: u32,
    /// failed のジョブ行を消すまでの日数。0 で消さない
    #[serde(default = "default_gc_jobs_failed_days")]
    pub jobs_failed_days: u32,
}

fn default_gc_jobs_done_days() -> u32 {
    7
}

fn default_gc_jobs_failed_days() -> u32 {
    30
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AuthConfig {
    pub session_days: u32,
    pub trusted_cidrs: Vec<IpNet>,
    pub trusted_proxies: Vec<IpNet>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BackupConfig {
    pub interval_hours: u32,
    pub retention_generations: u32,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExportConfig {
    pub autoexport_debounce_sec: u32,
    pub fb2k_prefix: String,
}

/// AccurateRip / CTDB の照会先。UA は `[musicbrainz].user_agent` を共用する
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VerifyConfig {
    /// `dBAR-*.bin` を置いている場所（末尾 `/`）
    #[serde(default = "default_accuraterip_url")]
    pub accuraterip_url: String,
    /// CTDB の `lookup2.php`
    #[serde(default = "default_ctdb_url")]
    pub ctdb_url: String,
}

fn default_accuraterip_url() -> String {
    "http://www.accuraterip.com/accuraterip/".to_owned()
}

fn default_ctdb_url() -> String {
    "http://db.cuetools.net/lookup2.php".to_owned()
}

impl Default for VerifyConfig {
    fn default() -> Self {
        Self {
            accuraterip_url: default_accuraterip_url(),
            ctdb_url: default_ctdb_url(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MusicBrainzConfig {
    pub user_agent: String,
    pub rate_limit_per_sec: u32,
    /// `ws/2/` のベース URL（末尾 `/`）。テストと自前ミラー用に差し替え可
    #[serde(default = "default_musicbrainz_url")]
    pub url: String,
    /// 接続に使う IP のバージョン。片方の経路が塞がれている環境で選ぶ（D-64 追記 2。
    /// MetaBrainz のエッジがこの回線の IPv4 を落とすため実機は `ipv6`）
    #[serde(default)]
    pub address_family: AddressFamily,
    /// Cover Art Archive のベース URL（末尾 `/`）。テストと自前ミラー用に差し替え可（D-82）
    #[serde(default = "default_cover_art_url")]
    pub cover_art_url: String,
}

/// 接続に使う IP のバージョン
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AddressFamily {
    /// 解決した順（OS まかせ）
    #[default]
    Auto,
    #[serde(rename = "ipv6")]
    V6,
    #[serde(rename = "ipv4")]
    V4,
}

fn default_musicbrainz_url() -> String {
    "https://musicbrainz.org/ws/2/".to_owned()
}

fn default_cover_art_url() -> String {
    "https://coverartarchive.org/".to_owned()
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct YtmusicConfig {
    pub enabled: bool,
    /// メタデータプラグイン（D-69。引数配列。`sh -c` は使わない）。`enabled` なら必須
    #[serde(default)]
    pub metadata_command: Vec<String>,
    #[serde(default = "default_metadata_timeout")]
    pub metadata_timeout_secs: u32,
    /// yt-dlp のダウンロード 1 件の上限秒（D-70）
    #[serde(default = "default_download_timeout")]
    pub download_timeout_secs: u32,
    /// yt-dlp に毎回付ける追加引数（P4-13）。ブロック時の `--extractor-args` / `--cookies` の口。
    /// `sh -c` は使わないので配列。UA / Referer は付けない（YouTube の抽出は player client の偽装で
    /// innertube を叩くので、ブラウザ UA を上書きすると食い違って弾かれる）
    #[serde(default)]
    pub ytdlp_args: Vec<String>,
    /// 再生リストの購読を定期的に同期する間隔（時間）。0 なら手動と承認の後続だけ（P4-16、D-78）
    #[serde(default)]
    pub sync_interval_hours: u32,
}

fn default_metadata_timeout() -> u32 {
    30
}

fn default_download_timeout() -> u32 {
    900
}

fn default_adb() -> String {
    "adb".into()
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BinConfig {
    pub ffmpeg: String,
    pub flac: String,
    pub opusenc: String,
    pub cdparanoia: String,
    pub cdrdao: String,
    pub ytdlp: String,
    /// adb クライアント（platform-tools r37.0.1 を同梱。P5-3b、D-98）。無い既存の設定でも起動できるよう既定を持つ
    #[serde(default = "default_adb")]
    pub adb: String,
}

impl BinConfig {
    fn entries(&self) -> [(&'static str, &str); 6] {
        [
            ("bin.ffmpeg", &self.ffmpeg),
            ("bin.flac", &self.flac),
            ("bin.opusenc", &self.opusenc),
            ("bin.cdparanoia", &self.cdparanoia),
            ("bin.cdrdao", &self.cdrdao),
            ("bin.ytdlp", &self.ytdlp),
        ]
    }
}

/// 端末への配信（P5-3b、D-98）
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct DevicesConfig {
    /// adb サーバの `ADB_SERVER_SOCKET`（サイドカーのソケット `localfilesystem:/run/adb/adb.sock`）。
    /// 空なら ADB 同期を無効化する
    pub adb_server: String,
    /// adb の 1 回で終わるコマンドのタイムアウト（秒）
    pub adb_timeout_secs: u32,
    /// 1 曲の転送のタイムアウト（秒）
    pub adb_transfer_timeout_secs: u32,
}

impl Default for DevicesConfig {
    fn default() -> Self {
        Self {
            adb_server: String::new(),
            adb_timeout_secs: 60,
            adb_transfer_timeout_secs: 3600,
        }
    }
}

impl DevicesConfig {
    pub fn adb_enabled(&self) -> bool {
        !self.adb_server.trim().is_empty()
    }
}

impl Config {
    /// yt-dlp の起動引数列（プログラム + `[ytmusic].ytdlp_args`）。dump / download の両方に付く
    pub fn ytdlp_command(&self) -> Vec<String> {
        let mut v = Vec::with_capacity(1 + self.ytmusic.ytdlp_args.len());
        v.push(self.bin.ytdlp.clone());
        v.extend(self.ytmusic.ytdlp_args.iter().cloned());
        v
    }

    /// adb の子に渡す HOME（`$HOME/.android` を作れないと adb が abort する。D-98）
    pub fn adb_home(&self) -> PathBuf {
        self.paths.data.join("adb")
    }

    /// TOML 文字列を解析し、値の妥当性を検証する。ファイルシステムは見ない
    pub fn parse(text: &str) -> Result<Config, ConfigError> {
        let mut cfg: Config = toml::from_str(text)?;
        cfg.validate_values()?;
        cfg.source = text.to_owned();
        Ok(cfg)
    }

    /// ファイルから読み込み、値の検証に加えて `[paths]` の各ルートが存在することを確認する。
    /// マウント忘れで空の Library を走査すると全曲が missing になるため、ここで落とす
    pub fn load(path: &Path) -> Result<Config, ConfigError> {
        let text = std::fs::read_to_string(path).map_err(|source| ConfigError::Read {
            path: path.to_path_buf(),
            source,
        })?;
        let mut cfg = Config::parse(&text)?;
        cfg.validate_roots_exist()?;
        cfg.source_path = Some(path.to_path_buf());
        Ok(cfg)
    }

    fn validate_values(&self) -> Result<(), ConfigError> {
        let invalid = |msg: String| Err(ConfigError::Invalid(msg));

        // [paths]: 絶対パスで、互いに重複せず、入れ子にもならない
        // （Derived が Library の中にあるとスキャナが Derived を原本として拾う）
        let entries = self.paths.entries();
        for (i, (key, path)) in entries.iter().enumerate() {
            if !path.is_absolute() {
                return invalid(format!(
                    "{key} は絶対パスでなければならない: {}",
                    path.display()
                ));
            }
            for (other_key, other) in &entries[..i] {
                if path == other {
                    return invalid(format!(
                        "{key} と {other_key} が同じディレクトリを指している: {}",
                        path.display()
                    ));
                }
                if path.starts_with(other) || other.starts_with(path) {
                    return invalid(format!(
                        "{key} ({}) と {other_key} ({}) が入れ子になっている",
                        path.display(),
                        other.display()
                    ));
                }
            }
        }

        // [download].dir: 起動時の掃除と GC が `*.part` などを物理削除するので、絶対パスで、
        // 管理下のルートと同じ・入れ子にならないこと（symlink / bind mount は validate_download_dir）
        let dl = &self.download.dir;
        if !dl.is_absolute() {
            return invalid(format!(
                "download.dir は絶対パスでなければならない: {}",
                dl.display()
            ));
        }
        for (key, path) in &entries {
            if dl.starts_with(path) || path.starts_with(dl) {
                return invalid(format!(
                    "download.dir ({}) と {key} ({}) が同じか入れ子になっている（置き場の掃除がユーザのファイルを消し得る）",
                    dl.display(),
                    path.display()
                ));
            }
        }

        // [download]: 0 は「何も選べない / すぐ消える」になるので受け付けない
        for (key, zero) in [
            ("download.max_tracks", self.download.max_tracks == 0),
            ("download.max_bytes", self.download.max_bytes == 0),
            (
                "download.retention_hours",
                self.download.retention_hours == 0,
            ),
        ] {
            if zero {
                return invalid(format!("{key} は 1 以上でなければならない"));
            }
        }

        // [layout]: ルート相対の `/` 区切り。プレースホルダは `domain::pathgen::Template` の規則
        for (key, tpl) in [
            ("layout.multi_disc", &self.layout.multi_disc),
            ("layout.single_disc", &self.layout.single_disc),
            ("layout.unsorted", &self.layout.unsorted),
        ] {
            if tpl.is_empty() || tpl.starts_with('/') || tpl.contains('\\') {
                return invalid(format!(
                    "{key} はルート相対の `/` 区切りでなければならない: {tpl:?}"
                ));
            }
            if tpl
                .split('/')
                .any(|c| c.is_empty() || c == "." || c == "..")
            {
                return invalid(format!(
                    "{key} に空・`.`・`..` のコンポーネントがある: {tpl:?}"
                ));
            }
            if let Err(e) = crate::domain::pathgen::Template::parse(tpl) {
                return invalid(format!("{key} のテンプレートが不正: {e}: {tpl:?}"));
            }
        }

        // [encode]
        if self.encode.derived.opus.bitrate == 0 {
            return invalid("encode.derived.opus.bitrate は 1 以上".into());
        }
        if self.encode.derived.aac.bitrate == 0 {
            return invalid("encode.derived.aac.bitrate は 1 以上".into());
        }
        if self.encode.derived.aac.multi_value_separator.is_empty() {
            return invalid("encode.derived.aac.multi_value_separator は空にできない".into());
        }
        if self.encode.flac_compression > 8 {
            return invalid(format!(
                "encode.flac_compression は 0..=8: {}",
                self.encode.flac_compression
            ));
        }

        // [replaygain]: 内部表現は -18 LUFS 基準。正の値・NaN・無限大は意味を持たない
        let lufs = self.replaygain.reference_lufs;
        if !lufs.is_finite() || lufs >= 0.0 {
            return invalid(format!(
                "replaygain.reference_lufs は有限の負の値: {}",
                self.replaygain.reference_lufs
            ));
        }

        // [normalize]: 一括再エンコードは禁止事項（D-11）
        if self.normalize.flac_recompress_all {
            return invalid("normalize.flac_recompress_all は false 固定（D-11）".into());
        }

        // [gc]
        if self.gc.retention_days == 0 {
            return invalid("gc.retention_days は 1 以上".into());
        }

        // [auth]
        if self.auth.session_days == 0 {
            return invalid("auth.session_days は 1 以上".into());
        }

        // [backup]
        if self.backup.interval_hours == 0 {
            return invalid("backup.interval_hours は 1 以上".into());
        }
        if self.backup.retention_generations == 0 {
            return invalid("backup.retention_generations は 1 以上".into());
        }

        // [musicbrainz]: UA 必須・1req/s
        if self.musicbrainz.user_agent.trim().is_empty() {
            return invalid("musicbrainz.user_agent は空にできない".into());
        }
        if self.musicbrainz.rate_limit_per_sec != 1 {
            return invalid(format!(
                "musicbrainz.rate_limit_per_sec は 1 固定（MusicBrainz の規約）: {}",
                self.musicbrainz.rate_limit_per_sec
            ));
        }

        // [bin]
        if self.bin.adb.trim().is_empty() || self.bin.adb != self.bin.adb.trim() {
            return invalid("bin.adb は空にできない（前後の空白も不可）".into());
        }
        for (key, value) in self.bin.entries() {
            if value.trim().is_empty() {
                return invalid(format!("{key} は空にできない"));
            }
        }
        // [devices]
        if !self.devices.adb_server.is_empty() {
            if self.devices.adb_server != self.devices.adb_server.trim() {
                return invalid("devices.adb_server に前後の空白がない（無視されない）".into());
            }
            let ok = if let Some(p) = self.devices.adb_server.strip_prefix("localfilesystem:") {
                p.starts_with('/') && p.len() > 1
            } else if let Some(hp) = self.devices.adb_server.strip_prefix("tcp:") {
                !hp.is_empty()
            } else {
                false
            };
            if !ok {
                return invalid(format!(
                    "devices.adb_server は localfilesystem:/絶対パス か tcp:ホスト:ポート: {:?}",
                    self.devices.adb_server
                ));
            }
        }
        if self.devices.adb_timeout_secs == 0 || self.devices.adb_transfer_timeout_secs == 0 {
            return invalid(
                "devices.adb_timeout_secs / adb_transfer_timeout_secs は 1 以上".into(),
            );
        }

        // [ytmusic]: 有効ならプラグインのコマンドが要る
        if self.ytmusic.enabled {
            match self.ytmusic.metadata_command.first() {
                None => {
                    return invalid(
                        "ytmusic.metadata_command が空（ytmusic.enabled のときは必須）".into(),
                    )
                }
                Some(p) if p.trim().is_empty() => {
                    return invalid("ytmusic.metadata_command の先頭（プログラム）が空".into())
                }
                Some(_) => {}
            }
            if self.ytmusic.metadata_timeout_secs == 0 {
                return invalid("ytmusic.metadata_timeout_secs は 1 以上".into());
            }
            if self.ytmusic.download_timeout_secs == 0 {
                return invalid("ytmusic.download_timeout_secs は 1 以上".into());
            }
        }
        if self.ytmusic.ytdlp_args.iter().any(|a| a.trim().is_empty()) {
            return invalid("ytmusic.ytdlp_args に空の要素がある".into());
        }

        // [hires]
        if self.hires.cutoff_hz == 0 {
            return invalid("hires.cutoff_hz は 1 以上".into());
        }
        if !self.hires.cliff_db.is_finite() || self.hires.cliff_db < 0.0 {
            return invalid("hires.cliff_db は 0 以上の有限値".into());
        }
        if self.hires.hard_cutoff_hz > self.hires.cutoff_hz {
            return invalid("hires.hard_cutoff_hz は hires.cutoff_hz 以下".into());
        }

        Ok(())
    }

    /// 起動時診断（D-70）: `[bin]` の各プログラムと、`[ytmusic].enabled` なら `metadata_command[0]` が
    /// 実行できるかを確かめ、できないものを人間向けの文字列で返す。無くても起動は通す（ジョブが
    /// 使うときに失敗する）ので、呼び出し側は警告を出すだけ
    pub fn probe_executables(&self) -> Vec<String> {
        let mut candidates: Vec<(String, &str)> = self
            .bin
            .entries()
            .into_iter()
            .map(|(k, v)| (k.to_owned(), v))
            .collect();
        if self.ytmusic.enabled {
            if let Some(program) = self.ytmusic.metadata_command.first() {
                candidates.push(("ytmusic.metadata_command".to_owned(), program.as_str()));
            }
        }
        candidates
            .into_iter()
            .filter(|(_, program)| !executable_exists(program))
            .map(|(key, program)| format!("{key} が実行できない: {program}"))
            .collect()
    }

    /// `[download].dir`（作成済みであること）が管理下のルートと実体で重ならないかを確かめる。
    /// 起動時の掃除より前に呼ぶ。字面の検査（`validate_values`）に加え、canonicalize した
    /// パスで入れ子を、祖先を含む (dev, inode) の一致で bind mount の別名を見る
    pub fn validate_download_dir(&self) -> Result<(), ConfigError> {
        let dl = &self.download.dir;
        let canonical = |key: &str, path: &Path| {
            std::fs::canonicalize(path).map_err(|e| {
                ConfigError::Invalid(format!("{key} を解決できない: {}: {e}", path.display()))
            })
        };
        let dl_canonical = canonical("download.dir", dl)?;
        if !std::fs::metadata(&dl_canonical).is_ok_and(|m| m.is_dir()) {
            return Err(ConfigError::Invalid(format!(
                "download.dir がディレクトリでない: {}",
                dl.display()
            )));
        }
        let dl_chain = ancestor_idents(&dl_canonical);
        for (key, path) in self.paths.entries() {
            let root_canonical = canonical(key, path)?;
            let root_chain = ancestor_idents(&root_canonical);
            let nested_by_path = dl_canonical.starts_with(&root_canonical)
                || root_canonical.starts_with(&dl_canonical);
            // bind mount: 片方の祖先（自身を含む）に、もう片方の実体がいる
            let nested_by_ident = match (dl_chain.first(), root_chain.first()) {
                (Some(dl_id), Some(root_id)) => {
                    dl_chain.contains(root_id) || root_chain.contains(dl_id)
                }
                _ => false,
            };
            if nested_by_path || nested_by_ident {
                return Err(ConfigError::Invalid(format!(
                    "download.dir ({}) と {key} ({}) が同じか入れ子になっている（symlink または bind mount。置き場の掃除がユーザのファイルを消し得る）",
                    dl_canonical.display(),
                    root_canonical.display()
                )));
            }
        }
        Ok(())
    }

    fn validate_roots_exist(&self) -> Result<(), ConfigError> {
        // 字面が違っても symlink で同じ実体・入れ子になり得るので、canonicalize したパスと
        // (dev, inode) の両方で比べる。bind mount は canonicalize では見えない（D-34 の保証範囲外）
        let mut seen: Vec<(&str, PathBuf, (u64, u64))> = Vec::new();
        for (key, path) in self.paths.entries() {
            let meta = match std::fs::metadata(path) {
                Ok(meta) if meta.is_dir() => meta,
                _ => {
                    return Err(ConfigError::Invalid(format!(
                        "{key} がディレクトリとして存在しない: {}",
                        path.display()
                    )));
                }
            };
            let canonical = std::fs::canonicalize(path).map_err(|e| {
                ConfigError::Invalid(format!("{key} を解決できない: {}: {e}", path.display()))
            })?;
            let ident = (meta.dev(), meta.ino());
            for (other_key, other_canonical, other_ident) in &seen {
                if *other_ident == ident {
                    return Err(ConfigError::Invalid(format!(
                        "{key} と {other_key} が同じディレクトリを指している（symlink または bind mount）: {}",
                        path.display()
                    )));
                }
                if canonical.starts_with(other_canonical) || other_canonical.starts_with(&canonical)
                {
                    return Err(ConfigError::Invalid(format!(
                        "{key} ({}) と {other_key} ({}) が symlink 解決後に入れ子になっている",
                        canonical.display(),
                        other_canonical.display()
                    )));
                }
            }
            seen.push((key, canonical, ident));
        }
        Ok(())
    }
}

/// `path`（canonicalize 済み）と祖先それぞれの (dev, inode)。先頭が `path` 自身。stat できない祖先は飛ばす
fn ancestor_idents(path: &Path) -> Vec<(u64, u64)> {
    path.ancestors()
        .filter_map(|p| std::fs::metadata(p).ok())
        .map(|m| (m.dev(), m.ino()))
        .collect()
}

/// `program` が実行できるか。`/` を含めばそのパス、含まなければ PATH を順に見る（`Command` と同じ規則）
fn executable_exists(program: &str) -> bool {
    use std::os::unix::fs::PermissionsExt as _;
    let is_exec = |p: &Path| {
        std::fs::metadata(p)
            .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
            .unwrap_or(false)
    };
    if program.contains('/') {
        return is_exec(Path::new(program));
    }
    std::env::var_os("PATH")
        .map(|paths| std::env::split_paths(&paths).any(|dir| is_exec(&dir.join(program))))
        .unwrap_or(false)
}
