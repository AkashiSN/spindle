//! spindle-agent の CLI。引数の誤りは終了コード 2、`Error` は「エラー: …」を stderr に出して 1。
//! macOS ではミュージック.app を JXA（`JxaMusic`）で操作し、トークンは Keychain に置く。
//! それ以外の OS では `UnsupportedMusic`（全操作が失敗する）とファイルのトークン。
//! `SPINDLE_AGENT_SECRETS=file` なら macOS でもトークンをファイルに置く（試験と、Keychain が使えないときの逃げ道）

use std::cell::RefCell;
use std::io::{BufRead, IsTerminal, Write};
use std::process::ExitCode;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use agent_proto::ManifestResponse;
use spindle_agent::ctx::Ui;
use spindle_agent::failpoint::Failpoints;
#[cfg(target_os = "macos")]
use spindle_agent::music::jxa::{JxaMusic, ProcessOsascript};
#[cfg(not(target_os = "macos"))]
use spindle_agent::music::UnsupportedMusic;
use spindle_agent::progress::{render_line, Progress, ProgressSent, ProgressSink, ProgressView};
use spindle_agent::recover::Resolution;
use spindle_agent::rips::events::EventBus;
use spindle_agent::rips::manager::RipManager;
use spindle_agent::rips::settings::RipSettingsStore;
use spindle_agent::rips::store::StagingStore;
#[cfg(target_os = "macos")]
use spindle_agent::secrets::keychain::{KeychainSecrets, ACCOUNT, SERVICE};
use spindle_agent::secrets::{FileSecrets, Secrets};
use spindle_agent::server::{HttpServer, Server};
use spindle_agent::state::StateFile;
use spindle_agent::sync::{self, Paths, SyncOutcome};
use spindle_agent::ui::UiServices;
use spindle_agent::{Error, Result};

const USAGE: &str = "使い方:
  spindle-agent pair <URL> <コード> [--insecure-http] [--adopt]
  spindle-agent sync
  spindle-agent status
  spindle-agent resolve <op_id> (--delete-track <persistent_id> | --no-copy-created)
  spindle-agent abandon
  spindle-agent ui [--port <N>] [--no-open]
  spindle-agent drive [--eject]";

enum Command {
    Pair {
        url: String,
        code: String,
        insecure_http: bool,
        adopt: bool,
    },
    Sync,
    Status,
    Resolve {
        op_id: String,
        choice: Resolution,
    },
    Abandon,
    Ui {
        port: Option<u16>,
        open: bool,
    },
    Drive {
        eject: bool,
    },
}

fn parse(args: &[String]) -> Option<Command> {
    let rest: Vec<&str> = args.iter().map(String::as_str).collect();
    match rest.as_slice() {
        ["pair", tail @ ..] => {
            let insecure_http = tail.contains(&"--insecure-http");
            let adopt = tail.contains(&"--adopt");
            let pos: Vec<&str> = tail
                .iter()
                .copied()
                .filter(|a| *a != "--insecure-http" && *a != "--adopt")
                .collect();
            if pos.iter().any(|a| a.starts_with("--")) {
                return None;
            }
            match pos.as_slice() {
                [url, code] => Some(Command::Pair {
                    url: (*url).to_owned(),
                    code: (*code).to_owned(),
                    insecure_http,
                    adopt,
                }),
                _ => None,
            }
        }
        ["sync"] => Some(Command::Sync),
        ["status"] => Some(Command::Status),
        ["abandon"] => Some(Command::Abandon),
        ["ui", tail @ ..] => parse_ui(tail),
        ["drive"] => Some(Command::Drive { eject: false }),
        ["drive", "--eject"] => Some(Command::Drive { eject: true }),
        ["resolve", op_id, "--delete-track", pid] => Some(Command::Resolve {
            op_id: (*op_id).to_owned(),
            choice: Resolution::DeleteTrack((*pid).to_owned()),
        }),
        ["resolve", op_id, "--no-copy-created"] => Some(Command::Resolve {
            op_id: (*op_id).to_owned(),
            choice: Resolution::NoCopyCreated,
        }),
        _ => None,
    }
}

/// `ui [--port <N>] [--no-open]`（順不同・重複は誤り。ポートは 1〜65535）
fn parse_ui(tail: &[&str]) -> Option<Command> {
    let mut port = None;
    let mut open = true;
    let mut it = tail.iter();
    while let Some(a) = it.next() {
        match *a {
            "--port" if port.is_none() => {
                port = Some(it.next()?.parse::<u16>().ok().filter(|p| *p != 0)?);
            }
            "--no-open" if open => open = false,
            _ => return None,
        }
    }
    Some(Command::Ui { port, open })
}

/// TTY でないときに 1 行出す間隔（時間）
const PLAIN_EVERY: Duration = Duration::from_secs(10);
/// TTY でないときに 1 行出す間隔（件数）
const PLAIN_EVERY_ITEMS: u64 = 10;
/// 端末の幅が取れないときの桁数
const DEFAULT_WIDTH: usize = 80;
/// TTY でないときの行は省かない
const PLAIN_WIDTH: usize = 4096;

/// 標準エラーの進捗の行。`StdUi` と進捗の sink が共有し、メッセージの前に行を消す
struct TermLine {
    tty: bool,
    /// 上書きする行が今出ている
    shown: bool,
    /// TTY でないときに最後に出した（時刻, 件数）
    last_plain: Option<(Instant, u64)>,
}

impl TermLine {
    fn new() -> Self {
        Self {
            tty: std::io::stderr().is_terminal(),
            shown: false,
            last_plain: None,
        }
    }

    fn clear(&mut self) {
        if self.shown {
            let mut e = std::io::stderr();
            let _ = write!(e, "\r\x1b[2K");
            let _ = e.flush();
            self.shown = false;
        }
    }

    fn draw(&mut self, v: &ProgressView) {
        let mut e = std::io::stderr();
        if self.tty {
            // 最後の桁まで書くと折り返す端末があるので 1 桁残す
            let line = render_line(v, term_width().saturating_sub(1));
            let _ = write!(e, "\r\x1b[2K{line}");
            let _ = e.flush();
            self.shown = true;
        } else {
            let now = Instant::now();
            if plain_due(self.last_plain, now, v.done) {
                self.last_plain = Some((now, v.done));
                let _ = writeln!(e, "{}", render_line(v, PLAIN_WIDTH));
            }
        }
    }
}

/// TTY でないとき、前に出してから 10 秒経ったか 10 件進んだら出す（最初の 1 回は出す）
fn plain_due(last: Option<(Instant, u64)>, now: Instant, done: u64) -> bool {
    match last {
        None => true,
        Some((t, d)) => {
            now.saturating_duration_since(t) >= PLAIN_EVERY
                || done >= d.saturating_add(PLAIN_EVERY_ITEMS)
        }
    }
}

/// 標準エラーの端末の桁数。取れなければ `COLUMNS`、それも無ければ 80
fn term_width() -> usize {
    if let Ok(ws) = rustix::termios::tcgetwinsize(std::io::stderr()) {
        if ws.ws_col > 0 {
            return usize::from(ws.ws_col);
        }
    }
    std::env::var("COLUMNS")
        .ok()
        .and_then(|c| c.trim().parse::<usize>().ok())
        .filter(|w| *w > 0)
        .unwrap_or(DEFAULT_WIDTH)
}

/// 進捗を標準エラーへ描く sink
struct CliSink(Rc<RefCell<TermLine>>);

impl ProgressSink for CliSink {
    fn draw(&mut self, v: &ProgressView) {
        if let Ok(mut t) = self.0.try_borrow_mut() {
            t.draw(v);
        }
    }

    fn clear(&mut self) {
        if let Ok(mut t) = self.0.try_borrow_mut() {
            t.clear();
        }
    }

    fn summary(&mut self, line: &str) {
        self.clear();
        println!("{line}");
    }
}

/// 標準入出力の Ui。出す前に進捗の行を消す（次の更新で描き直される）
struct StdUi {
    term: Rc<RefCell<TermLine>>,
}

impl StdUi {
    fn clear_line(&self) {
        if let Ok(mut t) = self.term.try_borrow_mut() {
            t.clear();
        }
    }
}

impl Ui for StdUi {
    fn info(&mut self, msg: &str) {
        self.clear_line();
        println!("{msg}");
    }

    fn confirm(&mut self, m: &ManifestResponse) -> bool {
        self.clear_line();
        println!("{}", sync::render_diff(m));
        print!("反映しますか？ [y/N] ");
        let _ = std::io::stdout().flush();
        let mut line = String::new();
        if std::io::stdin().lock().read_line(&mut line).is_err() {
            return false;
        }
        matches!(line.trim(), "y" | "Y" | "yes")
    }
}

/// sync の進捗。時計は起動からの単調な経過。
/// 心拍のスレッドを添え、項目が長く掛かっても 2 秒ごとに spindle へ送り続ける（D-108）。
/// 心拍は同じ基準の時計を使い、返り値のスレッドを落とすと止まる
fn cli_progress(
    term: &Rc<RefCell<TermLine>>,
    server: &Arc<HttpServer>,
) -> (Progress, Option<spindle_agent::progress::HeartbeatThread>) {
    let t0 = Instant::now();
    let p = Progress::new(
        Box::new(CliSink(term.clone())),
        Box::new(move || t0.elapsed()),
    );
    let server = server.clone();
    let hb = p.heartbeat().map(|h| {
        h.spawn(
            move || t0.elapsed(),
            // 送信の失敗は同期を止めない（エンジンの送信と同じく `Failed` として数える）
            move |id, r| server.progress(id, r).unwrap_or(ProgressSent::Failed),
        )
    });
    (p, hb)
}

#[cfg(target_os = "macos")]
fn open_music() -> JxaMusic<ProcessOsascript> {
    JxaMusic::new(ProcessOsascript::new())
}

#[cfg(not(target_os = "macos"))]
fn open_music() -> UnsupportedMusic {
    UnsupportedMusic
}

/// トークンの置き場。macOS は Keychain、それ以外（と `SPINDLE_AGENT_SECRETS=file`）はファイル
fn open_secrets(paths: &Paths) -> Box<dyn Secrets> {
    #[cfg(target_os = "macos")]
    if std::env::var("SPINDLE_AGENT_SECRETS").as_deref() != Ok("file") {
        return Box::new(KeychainSecrets::new(SERVICE, ACCOUNT));
    }
    Box::new(FileSecrets::new(&paths.state_dir))
}

/// pair 済みの state の URL とトークンで spindle に繋ぐ。読むのは URL・insecure_http・トークンだけなので
/// ロックは取らない（state を扱う段取りは各コマンドがロックを取ってから読み直す）
fn paired_server(paths: &Paths) -> Result<HttpServer> {
    let state = StateFile::new(&paths.state_dir).load()?;
    let Some(info) = state.server else {
        return Err(Error::Stop(
            "pair されていません。spindle-agent pair <URL> <コード> を実行してください".to_owned(),
        ));
    };
    let token = open_secrets(paths).get()?;
    HttpServer::new(&info.url, info.insecure_http, token)
}

/// `drive [--eject]`: Mac の光学ドライブの状態を出す（確認用）か、排出する
#[cfg(target_os = "macos")]
fn drive_cmd(paths: &Paths, eject: bool) -> Result<()> {
    use spindle_cd::device::Drive;
    use spindle_cd::macdrive::MacDrive;

    let drive = MacDrive::new();
    if eject {
        drive.eject().map_err(|e| Error::Stop(e.to_string()))?;
        println!("排出しました");
        return Ok(());
    }
    let offset = match drive.model().map_err(|e| Error::Stop(e.to_string()))? {
        Some(model) => drive_offset(paths, &model),
        None => None,
    };
    let text =
        spindle_agent::drive::report(&drive, offset).map_err(|e| Error::Stop(e.to_string()))?;
    print!("{text}");
    Ok(())
}

/// AccurateRip の表から型番のオフセットを引く。ネットワークなどで取れなければ None（止めない）
#[cfg(target_os = "macos")]
fn drive_offset(paths: &Paths, model: &str) -> Option<i32> {
    use spindle_cd::driveoffsets::{DriveOffsetTable, TABLE_NAME};

    use spindle_cd::endpoints::DEFAULT_ACCURATERIP_URL;

    let dir = paths.state_dir.join("cd");
    std::fs::create_dir_all(&dir).ok()?;
    let table =
        DriveOffsetTable::new(DEFAULT_ACCURATERIP_URL, &user_agent(), dir.join(TABLE_NAME)).ok()?;
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .ok()?;
    rt.block_on(table.lookup(model)).map(|e| e.offset)
}

/// 照会に付ける UA（`spindle-agent/<版> ( … )`）
fn user_agent() -> String {
    spindle_cd::endpoints::agent_user_agent(env!("CARGO_PKG_VERSION"))
}

/// `ui` の取り込み・照会の部品。照会のクライアントを作れなければ警告を出して None（画面は開く）
fn ui_services(paths: &Paths) -> UiServices {
    use spindle_cd::coverart::CoverArtClient;
    use spindle_cd::endpoints::{DEFAULT_COVER_ART_URL, DEFAULT_MUSICBRAINZ_URL};
    use spindle_cd::musicbrainz::MusicBrainzClient;

    let ua = user_agent();
    let store = Arc::new(StagingStore::new(&paths.state_dir));
    let events = EventBus::new();
    let settings = Arc::new(RipSettingsStore::new(&paths.state_dir));
    let tools = spindle_agent::tools::detect();
    // MusicBrainz の規約の 1 req/s
    let musicbrainz =
        match MusicBrainzClient::new(DEFAULT_MUSICBRAINZ_URL, &ua, Duration::from_secs(1)) {
            Ok(c) => Some(Arc::new(c)),
            Err(e) => {
                eprintln!("警告: MusicBrainz のクライアントを作れません（{e}）");
                None
            }
        };
    let coverart = match CoverArtClient::new(DEFAULT_COVER_ART_URL, &ua) {
        Ok(c) => Some(Arc::new(c)),
        Err(e) => {
            eprintln!("警告: Cover Art Archive のクライアントを作れません（{e}）");
            None
        }
    };
    let (rips, drive_table) = match rip_manager(paths, &ua, &store, &events, &settings, &tools) {
        Ok(Some((m, t))) => (Some(m), Some(t)),
        Ok(None) => (None, None),
        Err(e) => {
            eprintln!("警告: CD 取り込みを準備できません（{e}）");
            (None, None)
        }
    };
    UiServices {
        store,
        events,
        settings,
        rips,
        musicbrainz,
        coverart,
        tools,
        drive_table,
    }
}

type Rips = Option<(
    Arc<RipManager>,
    Arc<spindle_cd::driveoffsets::DriveOffsetTable>,
)>;

/// Mac の光学ドライブの取り込みの見張り（`cd-paranoia` で読み、サーバと同じ照会先で照合する）
#[cfg(target_os = "macos")]
fn rip_manager(
    paths: &Paths,
    ua: &str,
    store: &Arc<StagingStore>,
    events: &EventBus,
    settings: &Arc<RipSettingsStore>,
    tools: &spindle_agent::tools::ToolReport,
) -> Result<Rips> {
    use std::path::PathBuf;

    use spindle_agent::rips::manager::{
        host_name, paranoia_reader, statvfs_free_bytes, ManagerConfig,
    };
    use spindle_agent::rips::offsets::FileOffsetStore;
    use spindle_agent::rips::pipeline::PipelineParts;
    use spindle_cd::accuraterip::AccurateRipClient;
    use spindle_cd::ctdb::CtdbClient;
    use spindle_cd::driveoffsets::{DriveOffsetTable, TABLE_NAME};
    use spindle_cd::endpoints::{DEFAULT_ACCURATERIP_URL, DEFAULT_CTDB_URL};
    use spindle_cd::macdrive::MacDrive;
    use spindle_cd::rip::HttpLookup;

    let stop = |what: &str, e: &dyn std::fmt::Display| Error::Stop(format!("{what}: {e}"));
    let dir = paths.state_dir.join("cd");
    std::fs::create_dir_all(&dir)?;
    // D-122: AccurateRip のドライブ表は <state_dir>/cd/DriveOffsets.bin
    let table = Arc::new(
        DriveOffsetTable::new(DEFAULT_ACCURATERIP_URL, ua, dir.join(TABLE_NAME))
            .map_err(|e| stop("AccurateRip のドライブ表", &e))?,
    );
    let lookup = HttpLookup {
        ctdb: CtdbClient::new(DEFAULT_CTDB_URL, ua).map_err(|e| stop("CTDB", &e))?,
        accuraterip: AccurateRipClient::new(DEFAULT_ACCURATERIP_URL, ua)
            .map_err(|e| stop("AccurateRip", &e))?,
        drives: Arc::clone(&table),
    };
    let drive = MacDrive::new();
    let program = |i: &spindle_agent::tools::ToolInfo| {
        i.path
            .clone()
            .unwrap_or_else(|| PathBuf::from(i.tool.program()))
    };
    let m = RipManager::new(ManagerConfig {
        drive: Arc::new(drive),
        device_path: Arc::new(move || drive.device_path()),
        reader: paranoia_reader(program(&tools.cd_paranoia)),
        lookup: Arc::new(lookup),
        table: Some(Arc::clone(&table)),
        offsets: Arc::new(FileOffsetStore::new(&paths.state_dir)),
        pipeline: PipelineParts {
            store: Arc::clone(store),
            flac: program(&tools.flac),
            settings: Arc::clone(settings),
            host: host_name(),
            events: events.clone(),
        },
        tools: tools.clone(),
        free_bytes: Arc::new(statvfs_free_bytes),
    });
    Ok(Some((m, table)))
}

/// Mac 以外は取り込まない（状態は「CD 取り込みは Mac だけで使えます」）
#[cfg(not(target_os = "macos"))]
fn rip_manager(
    _paths: &Paths,
    _ua: &str,
    _store: &Arc<StagingStore>,
    _events: &EventBus,
    _settings: &Arc<RipSettingsStore>,
    _tools: &spindle_agent::tools::ToolReport,
) -> Result<Rips> {
    Ok(None)
}

#[cfg(not(target_os = "macos"))]
fn drive_cmd(_paths: &Paths, _eject: bool) -> Result<()> {
    Err(Error::Stop("drive は Mac だけで使えます".to_owned()))
}

fn run(cmd: Command) -> Result<()> {
    let paths = Paths::from_env()?;
    let music = open_music();
    let fp = Failpoints::none();
    let term = Rc::new(RefCell::new(TermLine::new()));
    let mut ui = StdUi { term: term.clone() };
    match cmd {
        Command::Pair {
            url,
            code,
            insecure_http,
            adopt,
        } => {
            let server = HttpServer::new(&url, insecure_http, None)?;
            let secrets = open_secrets(&paths);
            sync::pair_cmd(
                &music,
                &server,
                secrets.as_ref(),
                &paths,
                &fp,
                &mut ui,
                &url,
                insecure_http,
                &code,
                adopt,
            )
        }
        Command::Sync => {
            let server = Arc::new(paired_server(&paths)?);
            let (progress, _heartbeat) = cli_progress(&term, &server);
            match sync::sync(&music, &*server, &paths, &fp, &mut ui, progress)? {
                SyncOutcome::NothingToDo | SyncOutcome::PendingReevaluation => {}
                SyncOutcome::Declined => ui.info("反映しませんでした"),
                SyncOutcome::Applied {
                    executed,
                    dropped,
                    errors,
                } => ui.info(&format!(
                    "反映しました（実行 {executed} 件、見送り {dropped} 件、エラー {errors} 件）"
                )),
            }
            Ok(())
        }
        Command::Status => {
            ui.info(&sync::status(&paths)?);
            Ok(())
        }
        Command::Resolve { op_id, choice } => {
            let server = paired_server(&paths)?;
            sync::resolve_cmd(&music, &server, &paths, &fp, &mut ui, &op_id, choice)
        }
        Command::Abandon => {
            let server = paired_server(&paths)?;
            sync::abandon(&music, &server, &paths, &fp, &mut ui)
        }
        Command::Drive { eject } => drive_cmd(&paths, eject),
        Command::Ui { port, open } => {
            let p = paths.clone();
            spindle_agent::ui::run_ui(
                &paths,
                port,
                open,
                Box::new(move || Ok(Box::new(paired_server(&p)?) as Box<dyn Server>)),
                ui_services(&paths),
            )
        }
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(cmd) = parse(&args) else {
        eprintln!("{USAGE}");
        return ExitCode::from(2);
    };
    match run(cmd) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("エラー: {e}");
            ExitCode::from(1)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_lines_every_ten_seconds_or_items() {
        let t0 = Instant::now();
        assert!(plain_due(None, t0, 0));
        let last = Some((t0, 3));
        assert!(!plain_due(last, t0 + Duration::from_secs(9), 12));
        assert!(plain_due(last, t0 + Duration::from_secs(10), 3));
        assert!(plain_due(last, t0 + Duration::from_secs(1), 13));
    }

    fn ui(args: &[&str]) -> Option<(Option<u16>, bool)> {
        let args: Vec<String> = args.iter().map(|a| (*a).to_owned()).collect();
        match parse(&args)? {
            Command::Ui { port, open } => Some((port, open)),
            _ => None,
        }
    }

    #[test]
    fn parses_ui_options() {
        assert_eq!(ui(&["ui"]), Some((None, true)));
        assert_eq!(ui(&["ui", "--no-open"]), Some((None, false)));
        assert_eq!(ui(&["ui", "--port", "8123"]), Some((Some(8123), true)));
        assert_eq!(
            ui(&["ui", "--no-open", "--port", "8123"]),
            Some((Some(8123), false))
        );
        assert_eq!(ui(&["ui", "--port"]), None);
        assert_eq!(ui(&["ui", "--port", "0"]), None);
        assert_eq!(ui(&["ui", "--port", "70000"]), None);
        assert_eq!(ui(&["ui", "--port", "1", "--port", "2"]), None);
        assert_eq!(ui(&["ui", "--no-open", "--no-open"]), None);
        assert_eq!(ui(&["ui", "x"]), None);
    }

    fn drive(args: &[&str]) -> Option<bool> {
        let args: Vec<String> = args.iter().map(|a| (*a).to_owned()).collect();
        match parse(&args)? {
            Command::Drive { eject } => Some(eject),
            _ => None,
        }
    }

    #[test]
    fn parses_drive_options() {
        assert_eq!(drive(&["drive"]), Some(false));
        assert_eq!(drive(&["drive", "--eject"]), Some(true));
        assert_eq!(drive(&["drive", "--bogus"]), None);
    }
}
