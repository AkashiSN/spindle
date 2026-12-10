//! `spindle-agent ui`: Mac のブラウザで開くローカル画面（127.0.0.1 だけで待ち受ける HTTP）。
//! 起動ごとに 32 バイトの乱数を作り、`http://127.0.0.1:<port>/?k=<乱数>` をブラウザで開く。入口はその乱数を
//! セッション Cookie に置き換えて `/` へ 302 する（URL から乱数を消す）。`/api` の下はすべてその Cookie を求める。
//! 検査の詳細は `guard`。tokio のランタイムはここでだけ作る（`sync` などのコマンドは同期のまま）

pub mod api;
pub mod assets;
pub mod events;
pub mod guard;
pub mod rips_api;
pub mod send_api;
pub mod trash_api;

pub use trash_api::{purge_trash, TRASH_PURGE_INTERVAL};

use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

use axum::extract::{Query, State};
use axum::http::{header, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::{middleware, Json, Router};
use serde::{Deserialize, Serialize};
use spindle_cd::coverart::CoverArtClient;
use spindle_cd::driveoffsets::DriveOffsetTable;
use spindle_cd::musicbrainz::MusicBrainzClient;
use tokio_util::sync::CancellationToken;

use crate::catalog::CatalogStore;
use crate::proc::{drain_shared, snapshot, wait_until};
use crate::rips::events::{DriveView, EventBus};
use crate::rips::manager::RipManager;
use crate::rips::settings::RipSettingsStore;
use crate::rips::store::{DiscId, RipState, StagingStore};
use crate::rips::trash::TrashStore;
use crate::send::cleanup::Cleanup;
use crate::send::queue::{SendConfig, SendQueue};
use crate::server::Server;
use crate::state::StateFile;
use crate::sync::Paths;
use crate::tools::{ToolInfo, ToolReport};
use crate::{Error, Result};

/// ブラウザを開く `open` の上限
const OPEN_TIMEOUT: Duration = Duration::from_secs(15);

/// 送信の回線の失敗のやり直しの間隔（1 チャンクにつき 3 回まで）
pub const SEND_RETRY_DELAYS: [Duration; 3] = [
    Duration::from_secs(2),
    Duration::from_secs(5),
    Duration::from_secs(10),
];

/// spindle へ繋ぐ `Server` を作る。呼ばれるたびに作り直す（Access のトークンの控えを持ち越さない）。
/// 試験は偽のサーバを返す
pub type ServerFactory = Box<dyn Fn() -> Result<Box<dyn Server>> + Send + Sync>;

pub struct UiState {
    pub port: u16,
    /// 起動ごとの 32 バイトの乱数（16 進 64 桁）。入口の `k` とセッション Cookie の値
    pub session: String,
    pub paths: Paths,
    pub catalog: CatalogStore,
    /// 目録の更新を同時に 1 つまでにする。取った guard は blocking の処理の中へ持ち込む（要求が取り消されても、処理が終わるまで離さない）
    pub refresh_lock: Arc<tokio::sync::Mutex<()>>,
    /// `cloudflared access login` を同時に 1 つまでにする（同上）
    pub login_lock: Arc<tokio::sync::Mutex<()>>,
    pub server_factory: ServerFactory,
    /// `cloudflared access login` に使う実行ファイル
    pub cloudflared: PathBuf,
    /// Mac のステージング（取り込んだ盤）
    pub store: Arc<StagingStore>,
    /// 取り込みの見張り。Mac 以外（ドライブを扱えない）なら None
    pub rips: Option<Arc<RipManager>>,
    pub events: EventBus,
    pub musicbrainz: Option<Arc<MusicBrainzClient>>,
    pub coverart: Option<Arc<CoverArtClient>>,
    /// 起動時に調べた外部コマンド（cd-paranoia / flac）
    pub tools: ToolReport,
    pub settings: Arc<RipSettingsStore>,
    /// 盤ごとの最後の進捗（`run_ui` が出来事から更新する）
    pub progress: Arc<events::ProgressBoard>,
    /// 送信の待ち行列（`run_ui` がタスクを回す）
    pub send: Arc<SendQueue>,
    /// 取り込んだ盤の削除待ち
    pub trash: Arc<TrashStore>,
    /// Library に揃った盤の確認と「Mac からも消す」
    pub cleanup: Arc<Cleanup>,
}

/// 吸い出し中・再照合中の盤を返す関数（`rips` が無ければ常に無し）
fn busy_fn(rips: Option<&Arc<RipManager>>) -> Arc<dyn Fn() -> Option<DiscId> + Send + Sync> {
    match rips {
        Some(m) => {
            let m = Arc::clone(m);
            Arc::new(move || m.busy_disc())
        }
        None => Arc::new(|| None),
    }
}

/// 削除待ちの置き場と、Library での確認・掃除の部品を作る
pub fn new_cleanup(
    state_dir: &Path,
    store: &Arc<StagingStore>,
    events: &EventBus,
    rips: Option<&Arc<RipManager>>,
) -> (Arc<TrashStore>, Arc<Cleanup>) {
    let trash = Arc::new(TrashStore::new(state_dir));
    let cleanup = Arc::new(Cleanup::new(
        Arc::clone(store),
        Arc::clone(&trash),
        events.clone(),
        busy_fn(rips),
    ));
    (trash, cleanup)
}

/// 送信の待ち行列を作る。吸い出し中・再照合中の盤は `rips` があれば `busy_disc`、無ければ常に無し。
/// `cleanup` があれば、一巡の後に Library に揃った盤を確かめて削除待ちへ移す
pub fn new_send_queue(
    store: &Arc<StagingStore>,
    server: Arc<ServerFactory>,
    events: &EventBus,
    rips: Option<&Arc<RipManager>>,
    retry_delays: Vec<Duration>,
    cleanup: Option<Arc<Cleanup>>,
) -> Arc<SendQueue> {
    SendQueue::new(SendConfig {
        store: Arc::clone(store),
        server,
        events: events.clone(),
        busy: busy_fn(rips),
        retry_delays,
        cleanup,
    })
}

/// `run_ui` に渡す取り込み・照会の部品（`main` が OS に合わせて作る）
pub struct UiServices {
    pub store: Arc<StagingStore>,
    pub events: EventBus,
    pub settings: Arc<RipSettingsStore>,
    /// `store`・`events`・`settings` を共有して作ったマネージャ。Mac 以外は None
    pub rips: Option<Arc<RipManager>>,
    pub musicbrainz: Option<Arc<MusicBrainzClient>>,
    pub coverart: Option<Arc<CoverArtClient>>,
    pub tools: ToolReport,
    /// AccurateRip のドライブ表（`rips` に渡したもの）。起動時に読み、常駐中も期限を見て取り直す
    pub drive_table: Option<Arc<DriveOffsetTable>>,
}

pub fn router(state: Arc<UiState>) -> Router {
    Router::new()
        .route("/", get(entry))
        .route("/api/local/status", get(status))
        .route("/api/local/catalog", get(api::catalog))
        .route("/api/local/artwork/{hash}", get(api::artwork))
        .route("/api/local/catalog/refresh", post(api::refresh))
        .route("/api/local/access/login", post(api::access_login))
        .route("/api/local/events", get(events::events))
        .route("/api/local/discs", get(rips_api::discs))
        .route("/api/local/discs/{id}", get(rips_api::disc))
        .route("/api/local/discs/{id}/draft", put(rips_api::put_draft))
        .route(
            "/api/local/discs/{id}/draft/send",
            post(send_api::draft_send),
        )
        .route("/api/local/send", get(send_api::view).post(send_api::send))
        .route("/api/local/send/stop", post(send_api::stop))
        .route("/api/local/send/resume", post(send_api::resume))
        .route("/api/local/send/refresh", post(send_api::refresh))
        .route("/api/local/trash", get(trash_api::list))
        .route("/api/local/trash/{key}/restore", post(trash_api::restore))
        .route("/api/local/discs/{id}/trash", post(trash_api::trash_disc))
        .route("/api/local/discs/{id}/rerip", post(rips_api::rerip))
        .route("/api/local/discs/{id}/recheck", post(rips_api::recheck))
        .route("/api/local/discs/{id}/cancel", post(rips_api::cancel))
        .route("/api/local/drive/eject", post(rips_api::eject))
        .route("/api/local/cd/lookup", post(rips_api::lookup))
        .route("/api/local/cd/cover/{release_id}", get(rips_api::cover))
        .fallback(fallback)
        .layer(middleware::from_fn_with_state(state.clone(), guard::guard))
        .layer(middleware::from_fn(guard::security_headers))
        .with_state(state)
}

#[derive(Deserialize)]
struct Launch {
    k: Option<String>,
}

/// `GET /?k=<乱数>` → 一致すれば Cookie を付けて `/` へ 302、違えば 403。`k` が無ければ SPA
async fn entry(State(s): State<Arc<UiState>>, Query(q): Query<Launch>, uri: Uri) -> Response {
    let Some(k) = q.k else {
        return assets::serve(uri).await;
    };
    if !guard::ct_eq(k.as_bytes(), s.session.as_bytes()) {
        return (
            StatusCode::FORBIDDEN,
            [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
            "この URL は使えません。spindle-agent ui を起動し直してください",
        )
            .into_response();
    }
    (
        StatusCode::FOUND,
        [
            (header::LOCATION, "/".to_owned()),
            (
                header::SET_COOKIE,
                guard::set_cookie_value(s.port, &s.session),
            ),
        ],
    )
        .into_response()
}

/// `/api` の下の知らない経路は JSON の 404、それ以外は SPA
async fn fallback(uri: Uri) -> Response {
    let path = uri.path();
    if path == "/api" || path.starts_with("/api/") {
        return error(StatusCode::NOT_FOUND, "not_found", None);
    }
    assets::serve(uri).await
}

fn error(status: StatusCode, code: &str, message: Option<String>) -> Response {
    let mut v = serde_json::json!({ "error": code });
    if let Some(m) = message {
        v["message"] = serde_json::Value::String(m);
    }
    (status, Json(v)).into_response()
}

#[derive(Debug, Serialize)]
pub struct StatusResponse {
    pub server_url: Option<String>,
    pub device_name: Option<String>,
    pub catalog_fetched_at: Option<i64>,
    pub tools: Tools,
    /// ドライブの帯（取り込みの見張りが無ければ null）
    pub drive: Option<DriveView>,
    pub cd_tools: CdTools,
    pub rip_settings: RipSettingsView,
    /// CD 取り込みを使えない理由（使えれば null）
    pub cd_unavailable: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct Tools {
    pub cloudflared: bool,
}

#[derive(Debug, Serialize)]
pub struct CdTools {
    pub cd_paranoia: ToolView,
    pub flac: ToolView,
}

#[derive(Debug, Serialize)]
pub struct ToolView {
    pub found: bool,
    /// 入れ方の案内（見つからないときだけ。`brew install flac` など）
    pub hint: Option<String>,
    /// 環境変数のファイルを実行できないなどの説明
    pub problem: Option<String>,
}

impl From<&ToolInfo> for ToolView {
    fn from(i: &ToolInfo) -> Self {
        Self {
            found: i.available(),
            hint: (!i.available()).then(|| i.tool.install_hint().to_owned()),
            problem: i.problem.clone(),
        }
    }
}

#[derive(Debug, Serialize)]
pub struct RipSettingsView {
    pub flac_compression: u8,
    pub retry_on_mismatch: u32,
    /// 削除待ちを物理削除するまでの日数
    pub trash_retention_days: u32,
    /// サーバから写した時刻（まだなら null。既定値で吸う）
    pub fetched_at: Option<i64>,
}

/// CD 取り込みを使えない理由（取り込みの見張りがあれば None）
pub fn cd_unavailable_message(s: &UiState) -> Option<String> {
    if s.rips.is_some() {
        return None;
    }
    #[cfg(target_os = "macos")]
    let msg = "CD ドライブを扱えないため、CD 取り込みは使えません";
    #[cfg(not(target_os = "macos"))]
    let msg = "CD 取り込みは Mac だけで使えます";
    Some(msg.to_owned())
}

/// `GET /api/local/status`: ペアの相手（state.json）・手元の目録の取得時刻・cloudflared の有無
async fn status(State(s): State<Arc<UiState>>) -> Response {
    let res = tokio::task::spawn_blocking(move || -> Result<StatusResponse> {
        let state = StateFile::new(&s.paths.state_dir).load()?;
        let fetched_at = s.catalog.load()?.map(|c| c.fetched_at);
        let rip = s.settings.load()?;
        Ok(StatusResponse {
            server_url: state.server.as_ref().map(|i| i.url.clone()),
            device_name: state.server.as_ref().map(|i| i.device_name.clone()),
            catalog_fetched_at: fetched_at,
            tools: Tools {
                cloudflared: crate::tools::locate(crate::tools::Tool::Cloudflared).available(),
            },
            drive: s.rips.as_ref().map(|m| m.drive_view()),
            cd_tools: CdTools {
                cd_paranoia: (&s.tools.cd_paranoia).into(),
                flac: (&s.tools.flac).into(),
            },
            rip_settings: RipSettingsView {
                flac_compression: rip.settings.flac_compression,
                retry_on_mismatch: rip.settings.retry_on_mismatch,
                trash_retention_days: rip.settings.trash_retention_days,
                fetched_at: rip.fetched_at,
            },
            cd_unavailable: cd_unavailable_message(&s),
        })
    })
    .await;
    match res {
        Ok(Ok(v)) => Json(v).into_response(),
        Ok(Err(e)) => error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            Some(e.to_string()),
        ),
        Err(e) => error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            Some(e.to_string()),
        ),
    }
}

/// 32 バイトの乱数の 16 進
fn new_session() -> Result<String> {
    let mut raw = [0u8; 32];
    getrandom::fill(&mut raw).map_err(|e| Error::Io(std::io::Error::other(e.to_string())))?;
    Ok(raw.iter().map(|b| format!("{b:02x}")).collect())
}

/// `ui` の多重起動の防止（`<state_dir>/ui.lock` の flock。`sync` の `lock` とは別。落ちれば OS が解放する）
struct UiLock {
    _file: std::fs::File,
}

fn ui_lock(state_dir: &Path) -> Result<UiLock> {
    std::fs::create_dir_all(state_dir)?;
    let f = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(state_dir.join("ui.lock"))?;
    match rustix::fs::flock(&f, rustix::fs::FlockOperation::NonBlockingLockExclusive) {
        Ok(()) => Ok(UiLock { _file: f }),
        Err(rustix::io::Errno::WOULDBLOCK) => Err(Error::Stop(
            "spindle-agent ui は既に起動しています".to_owned(),
        )),
        Err(e) => Err(Error::Io(e.into())),
    }
}

/// `ui` の既定のポート。画面の状態（ライブラリの開閉）はブラウザがオリジン（ポートを含む）ごとに覚えるので、
/// 起動のたびに変わらないよう固定する
pub const DEFAULT_PORT: u16 = 47821;

/// 127.0.0.1 で待ち受ける。`requested` があればそのポートだけ（使われていれば誤り）。無ければ `DEFAULT_PORT`、
/// それが使われていれば OS が選ぶ空きポートに倒す。戻り値の bool は倒したかどうか
pub async fn bind_ui_listener(requested: Option<u16>) -> Result<(tokio::net::TcpListener, bool)> {
    if let Some(p) = requested {
        return match tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, p)).await {
            Ok(l) => Ok((l, false)),
            Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => Err(Error::Stop(format!(
                "ポート {p} は既に使われています。別の --port を指定するか、--port を外してください"
            ))),
            Err(e) => Err(e.into()),
        };
    }
    match tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, DEFAULT_PORT)).await {
        Ok(l) => Ok((l, false)),
        Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => {
            let l = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
            Ok((l, true))
        }
        Err(e) => Err(e.into()),
    }
}

/// `spindle-agent ui`。127.0.0.1 の `port`（無ければ `DEFAULT_PORT`、使われていれば空いているポート）で待ち受け、`open` ならブラウザで開く。
/// `open` でないときと、ブラウザを開けなかったときは URL を標準出力に出す。Ctrl-C で止まるまで戻らない。
/// 待ち受ける前にステージングを回復し（前の起動で取り込み途中だった盤は「中断」）、それから取り込みの見張りを回す
pub fn run_ui(
    paths: &Paths,
    port: Option<u16>,
    open: bool,
    server_factory: ServerFactory,
    services: UiServices,
) -> Result<()> {
    let _lock = ui_lock(&paths.state_dir)?;
    // 見張りより前に 1 回だけ（ロックを取った後: 別の ui が吸っている盤を「中断」にしない）
    // 回復に失敗しても画面は開く（目録は見られる）。盤ごとの失敗は recover の中で警告になる
    let recovered = services.store.recover().unwrap_or_else(|e| {
        eprintln!("警告: 取り込んだ盤の回復に失敗しました（{e}）");
        Vec::new()
    });
    for id in recovered {
        if services
            .store
            .load(&id)
            .is_ok_and(|r| r.state == RipState::Interrupted)
        {
            eprintln!("盤 {id} の取り込みは前回の起動で中断されました");
        }
    }
    let session = new_session()?;
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    let paths = paths.clone();
    rt.block_on(async move {
        let (listener, fell_back) = bind_ui_listener(port).await?;
        let port = listener.local_addr()?.port();
        if fell_back {
            eprintln!(
                "既定のポート {DEFAULT_PORT} が使われているので、空いているポート {port} で開きます。\
                 ライブラリ列の開閉状態は今回は引き継がれません（ブラウザはポートごとに覚えるため）"
            );
        }
        let url = format!("http://127.0.0.1:{port}/?k={session}");
        let shutdown = CancellationToken::new();
        let progress = Arc::new(events::ProgressBoard::default());
        let _tracker =
            events::spawn_progress_tracker(&services.events, Arc::clone(&progress), shutdown.clone());
        let _refresher = services.drive_table.as_ref().map(|t| {
            spindle_cd::driveoffsets::spawn_refresher(
                Arc::clone(t),
                spindle_cd::driveoffsets::REFRESH_INTERVAL,
                shutdown.clone(),
            )
        });
        let _watcher = services.rips.as_ref().map(|m| m.spawn(shutdown.clone()));
        // 送信の待ち行列と画面の要求は同じ作り方のサーバを使う（呼ぶたびに作り直す）
        let shared = Arc::new(server_factory);
        let (trash, cleanup) = new_cleanup(
            &paths.state_dir,
            &services.store,
            &services.events,
            services.rips.as_ref(),
        );
        let send = new_send_queue(
            &services.store,
            Arc::clone(&shared),
            &services.events,
            services.rips.as_ref(),
            SEND_RETRY_DELAYS.to_vec(),
            Some(Arc::clone(&cleanup)),
        );
        let _sender = send.spawn(shutdown.clone());
        // 保持期間を過ぎた削除待ちの掃除（待ち受けの前に 1 回、その後は一定間隔。`shutdown` で止まる）
        {
            let (t, s, ev) = (
                Arc::clone(&trash),
                Arc::clone(&services.settings),
                services.events.clone(),
            );
            let first = {
                let (t, s, ev) = (Arc::clone(&t), Arc::clone(&s), ev.clone());
                tokio::task::spawn_blocking(move || {
                    purge_trash(&t, &s, &ev, spindle_cd::time::now_epoch())
                })
            };
            if let Err(e) = first.await {
                eprintln!("警告: 削除待ちの掃除のタスクが異常終了しました（{e}）");
            }
            let stop = shutdown.clone();
            tokio::spawn(async move {
                loop {
                    tokio::select! {
                        () = stop.cancelled() => return,
                        () = tokio::time::sleep(TRASH_PURGE_INTERVAL) => {}
                    }
                    let (t, s, ev) = (Arc::clone(&t), Arc::clone(&s), ev.clone());
                    let r = tokio::task::spawn_blocking(move || {
                        purge_trash(&t, &s, &ev, spindle_cd::time::now_epoch())
                    })
                    .await;
                    if let Err(e) = r {
                        eprintln!("警告: 削除待ちの掃除のタスクが異常終了しました（{e}）");
                    }
                }
            });
        }
        let server_factory: ServerFactory = Box::new(move || shared());
        let state = Arc::new(UiState {
            port,
            session,
            catalog: CatalogStore::new(&paths.state_dir),
            paths,
            refresh_lock: Arc::default(),
            login_lock: Arc::default(),
            server_factory,
            cloudflared: crate::access::program_from_env(),
            store: services.store,
            rips: services.rips,
            events: services.events,
            musicbrainz: services.musicbrainz,
            coverart: services.coverart,
            tools: services.tools,
            settings: services.settings,
            progress,
            send,
            trash,
            cleanup,
        });
        if open {
            let u = url.clone();
            match tokio::task::spawn_blocking(move || open_browser(Path::new("/usr/bin/open"), &u))
                .await
            {
                Ok(Ok(())) => println!(
                    "ブラウザでローカル画面を開きました（127.0.0.1:{port}）。止めるには Ctrl-C"
                ),
                Ok(Err(e)) => {
                    eprintln!("ブラウザを開けませんでした: {e}");
                    println!("次の URL をブラウザで開いてください: {url}");
                }
                Err(e) => {
                    eprintln!("ブラウザを開けませんでした: {e}");
                    println!("次の URL をブラウザで開いてください: {url}");
                }
            }
        } else {
            println!("次の URL をブラウザで開いてください（止めるには Ctrl-C）: {url}");
        }
        let served = axum::serve(listener, router(state)).await;
        shutdown.cancel();
        served?;
        Ok(())
    })
}

/// `program <url>`（macOS の `open`）でブラウザを開く。上限 `OPEN_TIMEOUT`、終了コードを見て、stderr は出す
fn open_browser(program: &Path, url: &str) -> Result<()> {
    let program: PathBuf = program.to_owned();
    let mut child = Command::new(&program)
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| Error::Stop(format!("{} を起動できない: {e}", program.display())))?;
    let (err, reader) = drain_shared(child.stderr.take());
    let status = match wait_until(&mut child, OPEN_TIMEOUT) {
        Ok(Some(st)) => st,
        Ok(None) => {
            let _ = child.kill();
            let _ = child.wait();
            return Err(Error::Stop(format!(
                "{} が {} 秒で終わらない: {}",
                program.display(),
                OPEN_TIMEOUT.as_secs(),
                snapshot(&err)
            )));
        }
        Err(e) => {
            let _ = child.kill();
            let _ = child.wait();
            return Err(e);
        }
    };
    let _ = reader.join();
    let stderr = snapshot(&err);
    if !stderr.is_empty() {
        eprintln!("{} の stderr: {stderr}", program.display());
    }
    if !status.success() {
        return Err(Error::Stop(format!(
            "{} が失敗した（{status}）",
            program.display()
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_is_64_hex_and_differs() {
        let a = new_session().unwrap();
        let b = new_session().unwrap();
        assert_eq!(a.len(), 64);
        assert!(a.bytes().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(a, b);
    }

    #[test]
    fn second_ui_lock_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let _a = ui_lock(dir.path()).unwrap();
        match ui_lock(dir.path()) {
            Err(Error::Stop(m)) => assert!(m.contains("既に起動"), "{m}"),
            Err(e) => panic!("{e}"),
            Ok(_) => panic!("二重に取れた"),
        }
    }

    #[test]
    fn default_port_in_use_falls_back_and_explicit_port_does_not() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        // 既定のポートを先に塞ぐ（他のプロセスが既に使っていれば、それでも塞がっている）
        let _held = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, DEFAULT_PORT));
        rt.block_on(async {
            let (l, fell_back) = bind_ui_listener(None).await.unwrap();
            assert!(fell_back);
            assert_ne!(l.local_addr().unwrap().port(), DEFAULT_PORT);
            match bind_ui_listener(Some(DEFAULT_PORT)).await {
                Err(Error::Stop(m)) => assert!(m.contains("既に使われています"), "{m}"),
                Err(e) => panic!("{e}"),
                Ok(_) => panic!("使われているポートで待ち受けた"),
            }
        });
    }

    #[test]
    fn open_browser_checks_exit_code() {
        assert!(open_browser(Path::new("true"), "http://127.0.0.1:1/").is_ok());
        assert!(open_browser(Path::new("false"), "http://127.0.0.1:1/").is_err());
        assert!(open_browser(Path::new("/nonexistent/open"), "http://127.0.0.1:1/").is_err());
    }
}
