//! ハンドラとミドルウェアが共有する状態

use std::sync::Arc;

use crate::config::{Config, UploadConfig};
use crate::db::Db;
use crate::domain::selection::SelectionStore;
use crate::edit::Editor;
use crate::fsroot::RootDir;
use crate::gc::GcRoots;
use crate::import::macrip::{MacRipLocks, MacRipVerifier};
use crate::import::upload::{StagedReadCache, UploadLocks};
use crate::jobs::handlers::download::DownloadStore;
use crate::jobs::Jobs;
use crate::media::artwork::ArtworkStore;
use crate::playlist::autoexport::ReevalFlag;
use tokio_util::sync::CancellationToken;

use super::auth;

#[derive(Clone)]
pub struct AppState {
    pub config: Arc<Config>,
    pub db: Arc<Db>,
    pub auth: Arc<auth::Shared>,
    pub jobs: Arc<Jobs>,
    /// エージェントが送る同期の進捗（メモリだけ）
    pub sync_progress: Arc<crate::device::progress::ProgressStore>,
    /// preview が固定した selection（token → スナップショット。D-33）
    pub selection: Arc<SelectionStore>,
    /// プロセス停止の合図。シグナルハンドラが倒し、HTTP サーバ・ワーカー・SSE が同時に見る
    pub shutdown: CancellationToken,
    /// 編集バッチの coordinator（P0-9）。ライブラリ root を要するので `with_editor` で後から載せる。
    /// 無いと一括編集の API は 503
    pub editor: Option<Arc<Editor>>,
    /// アートワークのキャッシュ（P1-3）。無いと `/api/artwork` は 503
    pub artwork: Option<Arc<ArtworkStore>>,
    /// 起動時診断で取った yt-dlp の版（`/health` が出す。P4-12）。取れなければ None
    pub ytdlp_version: Option<Arc<str>>,
    /// 再生用の root（P1-9）。無いと `/api/stream` は 503
    pub library: Option<Arc<RootDir>>,
    pub derived: Option<Arc<RootDir>>,
    /// プレイリストの書き出し先・取り込み元（P1-6）。無いと export の POST と import は 503
    pub playlists: Option<Arc<RootDir>>,
    /// GC が触る root（P1-11）。無いと `/api/gc/preview` は 503
    pub gc: Option<Arc<GcRoots>>,
    /// Inbox の root（P2-10）。無いと `/api/inbox` は 503
    pub inbox: Option<Arc<RootDir>>,
    /// Inbox の周期監視の状態（最後に確認した時刻。P4-18）。監視が無ければ None
    pub inbox_watch: Option<Arc<crate::jobs::handlers::inbox::WatchStatus>>,
    /// スマートプレイリストの再評価待ち（D-54）。ハンドラが無ければ None
    pub reeval: Option<Arc<ReevalFlag>>,
    /// オンザフライ変換の上限に足す猶予（トラック長 + これ。P1-9）
    pub transcode_grace: std::time::Duration,
    /// MusicBrainz の照会（P2-3）。無いと `/api/cd/lookup` は 503
    pub musicbrainz: Option<Arc<crate::cd::musicbrainz::MusicBrainzClient>>,
    /// 候補のジャケット（D-82、P4-20）。無いと `/api/cd/cover/:id` は 503
    pub coverart: Option<Arc<crate::cd::coverart::CoverArtClient>>,
    /// AccurateRip のドライブ表（CD 画面がディスクを入れる前からオフセットを出す。D-83 追記）
    pub drive_offsets: Option<Arc<crate::cd::driveoffsets::DriveOffsetTable>>,
    /// CD ドライブ（P2-1）。ポーラが `DriveMonitor` を更新し、`/api/cd/status` が読む。
    /// eject はドライブを直接叩く。無いと `/api/cd/status` / `eject` は 503
    pub cd: Option<CdDrive>,
    /// adb の実行時の状態（P5-3b）。無い（`[devices].adb_server` が空）と Android の端末の API は 503
    pub adb: Option<Arc<crate::device::runtime::AdbRuntime>>,
    /// 起動時の診断で取った adb（platform-tools）の版。Android の同期が無効・probe 失敗なら None（/health の `adb`）
    pub adb_version: Option<Arc<str>>,
    /// 照合ログの置き場（`[paths].data/verify`。D-63、D-106）。無いと照合ログの本文は 503
    pub verify_logs: Option<Arc<RootDir>>,
    /// ブラウザからのアップロード（鍵・上限・読み取りの覚え）。`inbox` と両方無いと `/api/uploads` は 503
    pub uploads: Option<Arc<UploadsState>>,
    /// ライブラリのダウンロードの zip の置き場（main が download ジョブと共有する 1 つ）。
    /// 無いと `/api/downloads*` は 503
    pub downloads: Option<Arc<DownloadStore>>,
    /// Mac の取り込みの受け口（鍵・上限）。無ければ Inbox の却下・再開は受信記録に触れない
    pub macrip: Option<Arc<MacRipState>>,
}

/// アップロードの API が共有するもの
pub struct UploadsState {
    /// main が作った 1 つの鍵の表の clone（upload ジョブ・GC と同じ表を指す。別に作らない）
    pub locks: UploadLocks,
    pub cfg: UploadConfig,
    /// ③ の表示のタグと指紋の覚え（画面が 2 秒ごとに取り直しても読み直さない）
    pub cache: StagedReadCache,
}

/// Mac の取り込みの受け口が共有するもの（計画 5）
pub struct MacRipState {
    /// main が作った 1 つの鍵の表の clone（GC と同じ表を指す。別に作らない）
    pub locks: MacRipLocks,
    pub cfg: UploadConfig,
    /// 照合係（main が作った 1 つ。起動時の一巡もこれで回す）
    pub verifier: MacRipVerifier,
    /// 試験用: Inbox の却下・再開・破棄の要求が、鍵の前の読み（件と mac）を終えて rip_id の鍵を取りに行く直前に
    /// 呼ぶ。本番は None
    #[doc(hidden)]
    pub before_lock: Option<BeforeLockHook>,
    /// 試験用: `GET /api/inbox` が件の提案を作った直後（サイドカーを読んだ後）に呼ぶ。本番は None
    #[doc(hidden)]
    pub after_propose: Option<BeforeLockHook>,
}

/// [`MacRipState::before_lock`] の型
pub type BeforeLockHook = Arc<dyn Fn() + Send + Sync>;

/// ドライブとその監視状態の組
#[derive(Clone)]
pub struct CdDrive {
    pub drive: Arc<dyn crate::cd::device::Drive>,
    pub monitor: Arc<crate::cd::device::DriveMonitor>,
}

impl AppState {
    pub fn new(config: Arc<Config>, db: Arc<Db>, mode: auth::Mode) -> Self {
        let jobs = Jobs::new(Arc::clone(&db));
        Self {
            config,
            db,
            auth: Arc::new(auth::Shared::new(mode)),
            jobs,
            sync_progress: Arc::default(),
            selection: Arc::new(SelectionStore::default()),
            shutdown: CancellationToken::new(),
            editor: None,
            artwork: None,
            ytdlp_version: None,
            library: None,
            derived: None,
            playlists: None,
            gc: None,
            inbox: None,
            inbox_watch: None,
            reeval: None,
            transcode_grace: super::stream::TRANSCODE_GRACE,
            musicbrainz: None,
            coverart: None,
            drive_offsets: None,
            cd: None,
            adb: None,
            adb_version: None,
            verify_logs: None,
            uploads: None,
            downloads: None,
            macrip: None,
        }
    }

    /// Mac の取り込みの受け口を有効にする。`locks` は GC と共有する 1 つの表の clone、`verifier` は同じ表で
    /// 作った照合係を渡す
    pub fn with_macrip(
        mut self,
        locks: MacRipLocks,
        cfg: UploadConfig,
        verifier: MacRipVerifier,
    ) -> Self {
        self.macrip = Some(Arc::new(MacRipState {
            locks,
            cfg,
            verifier,
            before_lock: None,
            after_propose: None,
        }));
        self
    }

    /// 試験用: [`MacRipState::before_lock`] を差す（[`AppState::with_macrip`] の後に呼ぶ。無ければ何もしない）
    #[doc(hidden)]
    pub fn with_macrip_before_lock(mut self, hook: BeforeLockHook) -> Self {
        if let Some(m) = self.macrip.take() {
            self.macrip = Some(Arc::new(MacRipState {
                locks: m.locks.clone(),
                cfg: m.cfg.clone(),
                verifier: m.verifier.clone(),
                before_lock: Some(hook),
                after_propose: m.after_propose.clone(),
            }));
        }
        self
    }

    /// 試験用: [`MacRipState::after_propose`] を差す（[`AppState::with_macrip`] の後に呼ぶ。無ければ何もしない）
    #[doc(hidden)]
    pub fn with_macrip_after_propose(mut self, hook: BeforeLockHook) -> Self {
        if let Some(m) = self.macrip.take() {
            self.macrip = Some(Arc::new(MacRipState {
                locks: m.locks.clone(),
                cfg: m.cfg.clone(),
                verifier: m.verifier.clone(),
                before_lock: m.before_lock.clone(),
                after_propose: Some(hook),
            }));
        }
        self
    }

    /// アップロードの API を有効にする。`locks` は upload ジョブと共有する 1 つの表の clone を渡す
    pub fn with_uploads(mut self, locks: UploadLocks, cfg: UploadConfig) -> Self {
        self.uploads = Some(Arc::new(UploadsState {
            locks,
            cfg,
            cache: StagedReadCache::default(),
        }));
        self
    }

    pub fn with_downloads(mut self, store: Arc<DownloadStore>) -> Self {
        self.downloads = Some(store);
        self
    }

    pub fn with_verify_logs(mut self, dir: Arc<RootDir>) -> Self {
        self.verify_logs = Some(dir);
        self
    }

    pub fn with_cd(
        mut self,
        drive: Arc<dyn crate::cd::device::Drive>,
        monitor: Arc<crate::cd::device::DriveMonitor>,
    ) -> Self {
        self.cd = Some(CdDrive { drive, monitor });
        self
    }

    pub fn with_adb(mut self, rt: Arc<crate::device::runtime::AdbRuntime>) -> Self {
        self.adb = Some(rt);
        self
    }

    pub fn with_adb_version(mut self, version: String) -> Self {
        self.adb_version = Some(Arc::from(version));
        self
    }

    pub fn with_musicbrainz(
        mut self,
        client: Arc<crate::cd::musicbrainz::MusicBrainzClient>,
    ) -> Self {
        self.musicbrainz = Some(client);
        self
    }

    pub fn with_drive_offsets(
        mut self,
        table: Arc<crate::cd::driveoffsets::DriveOffsetTable>,
    ) -> Self {
        self.drive_offsets = Some(table);
        self
    }

    pub fn with_coverart(mut self, client: Arc<crate::cd::coverart::CoverArtClient>) -> Self {
        self.coverart = Some(client);
        self
    }

    #[doc(hidden)]
    pub fn with_transcode_grace(mut self, grace: std::time::Duration) -> Self {
        self.transcode_grace = grace;
        self
    }

    pub fn with_roots(mut self, library: Arc<RootDir>, derived: Arc<RootDir>) -> Self {
        self.library = Some(library);
        self.derived = Some(derived);
        self
    }

    pub fn with_playlists(mut self, playlists: Arc<RootDir>) -> Self {
        self.playlists = Some(playlists);
        self
    }

    pub fn with_gc(mut self, roots: Arc<GcRoots>) -> Self {
        self.gc = Some(roots);
        self
    }

    pub fn with_inbox(mut self, inbox: Arc<RootDir>) -> Self {
        self.inbox = Some(inbox);
        self
    }

    pub fn with_inbox_watch(
        mut self,
        watch: Arc<crate::jobs::handlers::inbox::WatchStatus>,
    ) -> Self {
        self.inbox_watch = Some(watch);
        self
    }

    pub fn with_artwork(mut self, store: Arc<ArtworkStore>) -> Self {
        self.artwork = Some(store);
        self
    }

    pub fn with_ytdlp_version(mut self, version: Option<String>) -> Self {
        self.ytdlp_version = version.map(Arc::from);
        self
    }

    pub fn with_editor(mut self, editor: Arc<Editor>) -> Self {
        self.editor = Some(editor);
        self
    }

    pub fn with_reeval(mut self, flag: Arc<ReevalFlag>) -> Self {
        self.reeval = Some(flag);
        self
    }

    pub fn reeval_pending(&self) -> bool {
        self.reeval
            .as_ref()
            .map(|f| f.is_pending())
            .unwrap_or(false)
    }
}
