//! Mac の取り込みの送信の通し（計画 5 Task 14）。agent の吸い出し（フェイクのドライブと照会で本物の
//! `rip_disc` と `flac`）→ ローカル画面の API（待ち行列・下書きの保存と送り直し・状態の問い合わせ）→ agent の
//! `HttpServer`（平文 HTTP）→ 小さな中継 → 本物のサーバの Router（127.0.0.1 の TCP。照合は本番の全デコード）。
//!
//! 中継は要求を 1 つずつ区切って運び、指定した要求を 1 回だけ本文の途中で切る（回線が切れた）か、本文の
//! 1 バイトを変える（転送中に壊れた）。待ち行列のやり直しの間隔は空にして、切れたら盤が Failed(Network) に
//! なるようにし、画面と同じ API で続きから送る

#![cfg(target_os = "linux")]

mod agent_support;
use agent_support::*;

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agent_proto::RipSettings;
use axum::body::Body;
use axum::http::{Request, Response};
use spindle::fsroot::RootDir;
use spindle_agent::catalog::CatalogStore;
use spindle_agent::rips::events::EventBus;
use spindle_agent::rips::pipeline::{rip_disc, PipelineEnv};
use spindle_agent::rips::settings::RipSettingsStore;
use spindle_agent::rips::store::{DiscId, NewDisc, RipState, StagingStore};
use spindle_agent::send::state::{current_send, FailureKind, SendPhase, SendState};
use spindle_agent::server::{HttpServer, Server};
use spindle_agent::sync::Paths;
use spindle_agent::tools::{Tool, ToolInfo, ToolReport};
use spindle_agent::ui::{
    new_cleanup, new_send_queue, router as local_router, ServerFactory, UiState,
};
use spindle_cd::device::DiscIds;
use spindle_cd::fake::{self, FakeDrive, FakeLookup, FakeReader, MemStore};
use spindle_cd::sendproto::ServerRipState;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;

/// ローカル画面の Host・Cookie・Origin に使うポート（実際には待ち受けない。Router を直接呼ぶ）
const PORT: u16 = 48799;
const NAMES: [&str; 3] = ["01.flac", "02.flac", "03.flac"];

macro_rules! require_flac {
    () => {
        if std::process::Command::new("flac")
            .arg("--version")
            .output()
            .is_err()
        {
            eprintln!("flac が無いので skip");
            return;
        }
    };
}

// ------------------------------------------------------------------ 中継

/// 中継の仕掛けと記録
#[derive(Default)]
struct RelayLog {
    /// 要求の対象（`PUT /api/...?offset=0`）にこの 2 つを含む要求を、1 回だけ本文の途中で切る
    cut: Option<(String, String)>,
    /// 同じく、1 回だけ本文の真ん中の 1 バイトを変える
    flip: Option<(String, String)>,
    /// 最後まで運んだ要求の対象（方法つき）
    forwarded: Vec<String>,
    /// 途中で切った要求の対象
    cut_done: Vec<String>,
    /// 1 バイトを変えて運んだ要求の対象
    flipped: Vec<String>,
}

impl RelayLog {
    /// 最後まで運んだ PUT のうち、`rip_id` の `name` へのもの（`?offset=…` つき）
    fn puts(&self, rip_id: &str, name: &str) -> Vec<String> {
        let path = format!("/api/agent/rips/{rip_id}/g/");
        let file = format!("/files/{name}?");
        self.forwarded
            .iter()
            .filter(|t| t.starts_with("PUT ") && t.contains(&path) && t.contains(&file))
            .cloned()
            .collect()
    }
}

fn hits(target: &str, pat: &Option<(String, String)>) -> bool {
    pat.as_ref()
        .is_some_and(|(a, b)| target.contains(a.as_str()) && target.contains(b.as_str()))
}

/// `upstream` の前に中継を立て、その URL と記録を返す
async fn relay(upstream: SocketAddr) -> (String, Arc<Mutex<RelayLog>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let log: Arc<Mutex<RelayLog>> = Arc::default();
    let l = Arc::clone(&log);
    tokio::spawn(async move {
        loop {
            let Ok((client, _)) = listener.accept().await else {
                return;
            };
            tokio::spawn(pipe(client, upstream, Arc::clone(&l)));
        }
    });
    (format!("http://{addr}/"), log)
}

enum Action {
    Pass,
    Cut,
    Flip,
}

/// 1 本の接続を運ぶ。要求は HTTP/1.1 の頭と `Content-Length` の本文で 1 つずつ区切る（agent は応答を待ってから
/// 次の要求を出すので、要求の間に応答が挟まる）。応答はそのまま写す
async fn pipe(client: TcpStream, upstream: SocketAddr, log: Arc<Mutex<RelayLog>>) {
    let Ok(server) = TcpStream::connect(upstream).await else {
        return;
    };
    let (cr, mut cw) = client.into_split();
    let (mut sr, mut sw) = server.into_split();
    let back = tokio::spawn(async move {
        let _ = tokio::io::copy(&mut sr, &mut cw).await;
    });
    let mut cr = BufReader::new(cr);
    loop {
        let mut head = Vec::new();
        loop {
            let mut line = Vec::new();
            match cr.read_until(b'\n', &mut line).await {
                Ok(0) | Err(_) => return,
                Ok(_) => {}
            }
            head.extend_from_slice(&line);
            if line == b"\r\n" {
                break;
            }
        }
        let text = String::from_utf8_lossy(&head).into_owned();
        assert!(
            !text.to_ascii_lowercase().contains("transfer-encoding"),
            "中継は Content-Length の本文だけを扱う: {text}"
        );
        let first = text.lines().next().unwrap_or_default();
        // 「PUT /path?q HTTP/1.1」→「PUT /path?q」
        let target = first.rsplit_once(' ').map_or(first, |(t, _)| t).to_owned();
        let len: usize = text
            .lines()
            .find_map(|l| {
                let (k, v) = l.split_once(':')?;
                k.trim()
                    .eq_ignore_ascii_case("content-length")
                    .then(|| v.trim().parse().ok())?
            })
            .unwrap_or(0);
        let mut body = vec![0u8; len];
        if cr.read_exact(&mut body).await.is_err() {
            return;
        }
        let action = {
            let mut g = log.lock().unwrap();
            if hits(&target, &g.cut) {
                g.cut = None;
                Action::Cut
            } else if hits(&target, &g.flip) && len > 0 {
                g.flip = None;
                Action::Flip
            } else {
                Action::Pass
            }
        };
        match action {
            Action::Cut => {
                // 頭と本文の半分だけを送って両側を切る。サーバの応答（本文が足りない誤り）は agent へ返さない
                back.abort();
                let _ = sw.write_all(&head).await;
                let _ = sw.write_all(&body[..len / 2]).await;
                log.lock().unwrap().cut_done.push(target);
                return;
            }
            Action::Flip => {
                body[len / 2] ^= 0xff;
                log.lock().unwrap().flipped.push(target.clone());
            }
            Action::Pass => {}
        }
        if sw.write_all(&head).await.is_err() || sw.write_all(&body).await.is_err() {
            return;
        }
        log.lock().unwrap().forwarded.push(target);
    }
}

// ------------------------------------------------------------------ サーバ

async fn serve(app: &App) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let router = app.router.clone();
    tokio::spawn(async move {
        axum::serve(
            listener,
            router.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .unwrap();
    });
    addr
}

impl App {
    /// 受け取った件を Inbox ジョブの走査で行にする（本番は公開の後に投入された `inbox` ジョブが行う）
    async fn scan(&self) {
        let inbox = Arc::new(RootDir::open(self.inbox.as_ref().unwrap()).unwrap());
        spindle::import::inbox::scan_inbox(&self.db, &inbox, spindle::db::now_epoch())
            .await
            .unwrap();
    }

    /// `GET /api/inbox` の件のうち、Mac から送ったもの
    async fn mac_items(&self) -> Vec<Value> {
        let (st, v) = self.call(Method::GET, "/api/inbox", None).await;
        assert_eq!(st, StatusCode::OK, "{v}");
        v["items"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|i| !i["mac_rip"].is_null())
            .cloned()
            .collect()
    }

    /// 照合係が手元の照合を終えるまで待つ
    async fn verifier_idle(&self) {
        tokio::time::timeout(
            Duration::from_secs(60),
            self.verifier.as_ref().unwrap().wait_idle(),
        )
        .await
        .expect("照合係が止まらない");
    }

    /// サーバの受信の状態（agent の Bearer で）
    async fn rip_status(&self, token: &str, rip_id: &str) -> Value {
        let (st, v) = self
            .agent_call(
                Some(token),
                Method::GET,
                &format!("/api/agent/rips/{rip_id}"),
                None,
            )
            .await;
        assert_eq!(st, StatusCode::OK, "{v}");
        v
    }
}

/// 件の `n` 曲目のタグ `key` の値
fn tag(item: &Value, n: usize, key: &str) -> Option<String> {
    item["tracks"][n]["tags"]
        .as_array()?
        .iter()
        .find(|kv| kv[0] == key)
        .and_then(|kv| kv[1].as_str().map(str::to_owned))
}

fn titles(item: &Value) -> Vec<Option<String>> {
    (0..3).map(|n| tag(item, n, "TITLE")).collect()
}

// ------------------------------------------------------------------ agent

struct Agent {
    _dir: tempfile::TempDir,
    state: Arc<UiState>,
    shutdown: CancellationToken,
}

impl Drop for Agent {
    fn drop(&mut self) {
        self.shutdown.cancel();
    }
}

fn tool(tool: Tool) -> ToolInfo {
    ToolInfo {
        tool,
        path: Some(PathBuf::from("/x")),
        problem: None,
    }
}

/// pair 済みの agent の画面の状態。サーバへは `url`（中継）を平文 HTTP で、`token` の Bearer で繋ぐ
fn agent(url: &str, token: &str) -> Agent {
    let dir = tempfile::tempdir().unwrap();
    let state_dir = dir.path().join("state");
    let root = dir.path().join("root");
    std::fs::create_dir_all(&state_dir).unwrap();
    std::fs::create_dir_all(&root).unwrap();
    let factory = || -> ServerFactory {
        let (url, token) = (url.to_owned(), token.to_owned());
        Box::new(move || {
            Ok(Box::new(HttpServer::new(&url, true, Some(token.clone()))?) as Box<dyn Server>)
        })
    };
    let store = Arc::new(StagingStore::new(&state_dir));
    let events = EventBus::new();
    // 回線の失敗を自動でやり直さない（切れたら Failed(Network) で止まり、「続きから送る」で続ける）
    let (trash, cleanup) = new_cleanup(&state_dir, &store, &events, None);
    let send = new_send_queue(
        &store,
        Arc::new(factory()),
        &events,
        None,
        Vec::new(),
        Some(Arc::clone(&cleanup)),
    );
    let shutdown = CancellationToken::new();
    send.spawn(shutdown.clone());
    let state = Arc::new(UiState {
        port: PORT,
        session: "ab".repeat(32),
        catalog: CatalogStore::new(&state_dir),
        paths: Paths {
            state_dir: state_dir.clone(),
            root,
        },
        refresh_lock: Arc::default(),
        login_lock: Arc::default(),
        server_factory: factory(),
        cloudflared: "cloudflared".into(),
        store,
        rips: None,
        events,
        musicbrainz: None,
        coverart: None,
        tools: ToolReport {
            cd_paranoia: tool(Tool::CdParanoia),
            flac: tool(Tool::Flac),
            cloudflared: tool(Tool::Cloudflared),
        },
        settings: Arc::new(RipSettingsStore::new(&state_dir)),
        progress: Arc::default(),
        send,
        trash,
        cleanup,
    });
    Agent {
        _dir: dir,
        state,
        shutdown,
    }
}

impl Agent {
    fn store(&self) -> &Arc<StagingStore> {
        &self.state.store
    }

    fn send_of(&self, id: &DiscId) -> SendState {
        let r = self.store().load(id).unwrap();
        current_send(&r).cloned().expect("送信の状態が無い")
    }

    fn rip_id(&self, id: &DiscId) -> String {
        self.store().load(id).unwrap().rip_id
    }

    async fn idle(&self) {
        tokio::time::timeout(Duration::from_secs(120), self.state.send.wait_idle())
            .await
            .expect("待ち行列が止まらない");
    }

    /// フェイクのドライブと照会で 1 枚吸い、Done の盤にする（本物の `rip_disc` と `flac`）
    async fn rip(&self) -> DiscId {
        let r = self
            .store()
            .create(NewDisc {
                toc: fake::toc().unwrap(),
                ids: DiscIds {
                    isrcs: vec![None; 3],
                    mcn: None,
                },
                drive_model: Some(fake::DRIVE.into()),
                host: "e2e-mac".into(),
                now: spindle::db::now_epoch(),
            })
            .unwrap();
        let env = PipelineEnv {
            store: Arc::clone(self.store()),
            flac: PathBuf::from("flac"),
            settings: RipSettings::default(),
            host: "e2e-mac".into(),
            events: self.state.events.clone(),
        };
        let truth = fake::truth();
        let core = env.core_env(
            &r.id,
            Arc::new(FakeReader::new(vec![fake::bytes(&truth)])),
            Arc::new(FakeDrive {
                toc: fake::toc().unwrap(),
            }),
            Arc::new(FakeLookup::verifying(&truth).unwrap()),
            Arc::new(MemStore::default()),
            PathBuf::from("/dev/fake"),
        );
        let done = rip_disc(&env, &core, &r.id, CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(done.state, RipState::Done);
        let names: Vec<&str> = done.tracks.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, NAMES);
        r.id
    }

    async fn call(&self, req: Request<Body>) -> Response<Body> {
        local_router(Arc::clone(&self.state))
            .oneshot(req)
            .await
            .unwrap()
    }

    fn request(&self, method: Method, uri: &str, body: Option<&Value>) -> Request<Body> {
        let mut b = Request::builder()
            .method(method)
            .uri(uri)
            .header(header::HOST, format!("127.0.0.1:{PORT}"))
            .header(
                header::COOKIE,
                format!("spindle_agent_{PORT}={}", self.state.session),
            )
            .header("origin", format!("http://127.0.0.1:{PORT}"));
        let body = match body {
            Some(v) => {
                b = b.header(header::CONTENT_TYPE, "application/json");
                Body::from(serde_json::to_vec(v).unwrap())
            }
            None => Body::empty(),
        };
        b.body(body).unwrap()
    }

    /// ローカル画面の API を呼び、(状態, JSON) を返す
    async fn api(&self, method: Method, uri: &str, body: Option<Value>) -> (StatusCode, Value) {
        let res = self.call(self.request(method, uri, body.as_ref())).await;
        let st = res.status();
        let b = axum::body::to_bytes(res.into_body(), 1 << 20)
            .await
            .unwrap();
        (st, serde_json::from_slice(&b).unwrap_or(Value::Null))
    }

    /// 画面の下書きの保存（`PUT /api/local/discs/{id}/draft`）。`edit` で今の下書きを直して送る
    async fn put_draft(
        &self,
        id: &DiscId,
        edit: impl FnOnce(&mut spindle_cd::metadata::DiscMetadata),
    ) -> (StatusCode, Value) {
        let d = self.store().load_draft(id).unwrap();
        let mut m = d.metadata.clone();
        edit(&mut m);
        let body = json!({ "metadata": m, "typed": d.typed, "base_rev": d.rev });
        self.api(
            Method::PUT,
            &format!("/api/local/discs/{id}/draft"),
            Some(body),
        )
        .await
    }

    /// 選んだ盤を送る（「選んだものを送信」・「送り直す」）
    async fn send(&self, id: &DiscId, resend: bool) {
        let (st, v) = self
            .api(
                Method::POST,
                "/api/local/send",
                Some(json!({ "ids": [id], "resend": resend })),
            )
            .await;
        assert_eq!(st, StatusCode::ACCEPTED, "{v}");
        self.idle().await;
    }

    /// 選んだ盤を続きから送る（「続きから送る」）
    async fn resume(&self, id: &DiscId) {
        let (st, v) = self
            .api(
                Method::POST,
                "/api/local/send/resume",
                Some(json!({ "ids": [id] })),
            )
            .await;
        assert_eq!(st, StatusCode::ACCEPTED, "{v}");
        self.idle().await;
    }
}

fn set_titles(m: &mut spindle_cd::metadata::DiscMetadata, prefix: &str) {
    m.album = format!("{prefix}のアルバム");
    m.album_artist = "通しのアーティスト".into();
    for t in &mut m.tracks {
        t.title = format!("{prefix} {}", t.number);
    }
}

// ------------------------------------------------------------------ 試験

#[tokio::test(flavor = "multi_thread")]
async fn mac_rip_round_trip() {
    require_flac!();
    let app = App::with_macrip(Arc::new(spindle::import::macrip::verify_file)).await;
    let dev = app.create_iphone("Mac").await;
    let token = app.pair(dev).await;
    let upstream = serve(&app).await;
    let (url, relay) = relay(upstream).await;
    let a = agent(&url, &token);

    // ---------------------------------------------------------- 1 枚目: 回線が 1 回切れても続きから届く
    let disc1 = a.rip().await;
    let (st, v) = a.put_draft(&disc1, |m| set_titles(m, "一枚目")).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    let rip1 = a.rip_id(&disc1);
    relay.lock().unwrap().cut = Some((format!("/{rip1}/g/"), "/files/02.flac?".into()));

    a.send(&disc1, false).await;
    let s = a.send_of(&disc1);
    assert_eq!(s.phase, SendPhase::Failed, "{s:?}");
    assert_eq!(
        s.failure.as_ref().unwrap().kind,
        FailureKind::Network,
        "{s:?}"
    );
    assert_eq!(
        relay.lock().unwrap().cut_done.len(),
        1,
        "02.flac の途中で切った"
    );
    // サーバの受け取り済みは 01.flac だけ（切れたチャンクは書かれていない）
    let v = app.rip_status(&token, &rip1).await;
    assert_eq!(v["state"], "receiving", "{v}");
    let size1 = a.store().load(&disc1).unwrap().tracks[0].size;
    assert_eq!(v["files"][0]["received"], size1, "{v}");
    assert_eq!(v["files"][1]["received"], 0, "{v}");

    a.resume(&disc1).await;
    let s = a.send_of(&disc1);
    assert_eq!(s.phase, SendPhase::Sent, "{s:?}");
    assert_eq!(
        s.last_status.as_ref().unwrap().state,
        ServerRipState::PendingApproval,
        "{s:?}"
    );
    {
        // 続きは 02.flac から（01.flac を二重に送らない）。どのファイルも最後まで届いたのは 1 回
        let g = relay.lock().unwrap();
        for n in NAMES {
            assert_eq!(g.puts(&rip1, n).len(), 1, "{n}: {:?}", g.forwarded);
        }
    }

    // サーバの Inbox に Mac の件が 1 件、タグの曲名は下書きの値
    app.scan().await;
    let items = app.mac_items().await;
    assert_eq!(items.len(), 1, "{items:?}");
    let item = &items[0];
    assert_eq!(item["mac_rip"]["host"], "e2e-mac", "{item}");
    assert_eq!(item["mac_rip"]["draft_rev"], 1, "{item}");
    assert_eq!(
        titles(item),
        ["一枚目 1", "一枚目 2", "一枚目 3"].map(|t| Some(t.to_owned())),
        "{item}"
    );
    let item_id = item["id"].as_i64().unwrap();

    // Mac で曲名を直して「下書きを送り直す」→ サーバの提案の曲名が変わる
    let (st, v) = a
        .put_draft(&disc1, |m| m.tracks[0].title = "直した一曲目".into())
        .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    let (st, v) = a
        .api(
            Method::POST,
            &format!("/api/local/discs/{disc1}/draft/send"),
            None,
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(v["rev"], 2, "{v}");
    let items = app.mac_items().await;
    let item = items.iter().find(|i| i["id"] == item_id).unwrap();
    assert_eq!(item["mac_rip"]["draft_rev"], 2, "{item}");
    assert_eq!(
        item["proposal"]["tracks"][0]["title"], "直した一曲目",
        "{item}"
    );
    assert_eq!(item["proposal"]["tracks"][1]["title"], "一枚目 2", "{item}");

    // サーバで承認（画面が見ている下書きの版つき）
    let (st, v) = app
        .call(
            Method::POST,
            &format!("/api/inbox/{item_id}/approve?draft_rev=2"),
            Some(item["proposal"].clone()),
        )
        .await;
    assert_eq!(st, StatusCode::ACCEPTED, "{v}");

    // Mac の「状態を更新」で承認済みになり、以後 Mac の下書きは直せない
    let (st, v) = a
        .api(Method::POST, "/api/local/send/refresh", Some(json!({})))
        .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    let s = a.send_of(&disc1);
    assert_eq!(
        s.last_status.as_ref().unwrap().state,
        ServerRipState::Approved,
        "{s:?}"
    );
    let before = a.store().load_draft(&disc1).unwrap();
    let (st, v) = a
        .put_draft(&disc1, |m| m.album = "承認の後の編集".into())
        .await;
    assert_eq!(st, StatusCode::CONFLICT, "{v}");
    assert_eq!(v["error"], "server_owned", "{v}");
    assert_eq!(a.store().load_draft(&disc1).unwrap(), before);

    // ---------------------------------------------------------- 2 枚目: 転送中に壊れたら照合で止まり、送り直せる
    let disc2 = a.rip().await;
    let (st, v) = a.put_draft(&disc2, |m| set_titles(m, "二枚目")).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    let rip2 = a.rip_id(&disc2);
    relay.lock().unwrap().flip = Some((format!("/{rip2}/g/"), "/files/01.flac?".into()));

    a.send(&disc2, false).await;
    let s = a.send_of(&disc2);
    assert_eq!(s.phase, SendPhase::Failed, "{s:?}");
    assert_eq!(
        s.failure.as_ref().unwrap().kind,
        FailureKind::VerifyMismatch,
        "{s:?}"
    );
    assert_eq!(relay.lock().unwrap().flipped.len(), 1);
    // サーバは 01.flac の照合の失敗を出し、受け取り済みを 0 に戻している（公開していない）。
    // agent は 1 本の失敗で止まるので、残りの照合が終わるのを待ってから見る
    app.verifier_idle().await;
    let v = app.rip_status(&token, &rip2).await;
    assert_eq!(v["state"], "receiving", "{v}");
    assert!(v["files"][0]["verify"]["failed"].is_object(), "{v}");
    assert_eq!(v["files"][0]["received"], 0, "{v}");
    assert_eq!(v["files"][1]["verify"], "verified", "{v}");
    assert_eq!(v["files"][2]["verify"], "verified", "{v}");
    // Inbox を走査し直しても増えない（公開のディレクトリが作られていない）
    app.scan().await;
    assert_eq!(
        app.mac_items().await.len(),
        1,
        "壊れた件は Inbox に入らない"
    );

    // 「送り直す」: begin → 01.flac だけを 0 から送り直し → 照合が通って公開
    a.send(&disc2, true).await;
    let s = a.send_of(&disc2);
    assert_eq!(s.phase, SendPhase::Sent, "{s:?}");
    assert_eq!(
        s.last_status.as_ref().unwrap().state,
        ServerRipState::PendingApproval,
        "{s:?}"
    );
    assert_eq!(s.generation, Some(1), "同じ世代のまま続ける: {s:?}");
    {
        let g = relay.lock().unwrap();
        // 01.flac は 1 回目（1 バイトを変えた）と送り直しの 2 回、どちらも 0 から
        let first = g.puts(&rip2, "01.flac");
        assert_eq!(first.len(), 2, "{:?}", g.forwarded);
        assert!(first.iter().all(|t| t.ends_with("?offset=0")), "{first:?}");
        assert!(g.flipped[0].ends_with("?offset=0"), "{:?}", g.flipped);
        assert_eq!(g.puts(&rip2, "02.flac").len(), 1, "{:?}", g.forwarded);
        assert_eq!(g.puts(&rip2, "03.flac").len(), 1, "{:?}", g.forwarded);
    }
    let v = app.rip_status(&token, &rip2).await;
    assert_eq!(v["state"], "pending_approval", "{v}");

    app.scan().await;
    let items = app.mac_items().await;
    assert_eq!(items.len(), 2, "{items:?}");
    let item2 = items.iter().find(|i| i["id"] != item_id).unwrap();
    assert_eq!(
        titles(item2),
        ["二枚目 1", "二枚目 2", "二枚目 3"].map(|t| Some(t.to_owned())),
        "{item2}"
    );
}
