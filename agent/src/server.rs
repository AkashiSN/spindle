//! spindle の `/api/agent/*`（D-99）。本物は reqwest の blocking クライアント。
//! トークンはログ・エラーに出さない。401 はトークンの失効として pair のやり直しを案内する

use std::io::{Read, Write};
use std::sync::Mutex;
use std::time::Duration;

use agent_proto::{
    AbandonRequest, AdoptRequest, AdoptResponse, CatalogResponse, ConfirmRequest, ErrorBody,
    ManifestResponse, PairRequest, PairResponse, Plan, ProgressRequest, ReportRequest, RipSettings,
};
use reqwest::blocking::{Client, RequestBuilder, Response};
use reqwest::header::{
    AUTHORIZATION, CONTENT_RANGE, CONTENT_TYPE, ETAG, IF_MATCH, IF_NONE_MATCH, RANGE,
};
use reqwest::StatusCode;
use spindle_cd::sendproto::{
    BeginRequest, ChunkResponse, DraftUpdate, DraftUpdated, LibraryAudio, LibraryAudioRequest,
    LibraryAudioResponse, PublishRequest, RipStatus, StatusBatchRequest, StatusBatchResponse,
};

use crate::access::{
    app_origin, is_access_challenge, login_stop, may_send_access_token, AccessTokens, Cloudflared,
    ACCESS_TOKEN_HEADER,
};
use crate::progress::ProgressSent;
use crate::{Error, Result};

#[cfg(any(test, feature = "fake"))]
pub mod fake;

/// 曲 1 本の取得の上限（止まった接続がいつまでも残らないように）
const FETCH_TIMEOUT: Duration = Duration::from_secs(2 * 60 * 60);
/// チャンク 1 要求の上限（弱い回線で 8 MiB を送る時間を見込む）
pub const CHUNK_TIMEOUT: Duration = Duration::from_secs(600);
/// 公開 1 要求の上限。サーバは rip の鍵の中で全部の FLAC を複写してタグを書いてから答える（数百 MB）ので、
/// API 呼び出しの既定の 60 秒では応答の前に切れうる（切れても再送は冪等だが、毎回やり直しになる）
pub const PUBLISH_TIMEOUT: Duration = Duration::from_secs(600);
/// 状態の一括の問い合わせの 1 要求あたりの件数（サーバの上限）
pub const STATUS_BATCH: usize = 200;
/// 進捗の送信の上限（遅いときは捨てて次の機会に送る）
const PROGRESS_TIMEOUT: Duration = Duration::from_secs(5);
/// サムネイル 1 枚の取得の上限
const ARTWORK_TIMEOUT: Duration = Duration::from_secs(30);

/// pair の 409 `not_adoptable`（行の差し替えを断られた）
pub const NOT_ADOPTABLE_PAIR_STOP: &str = "この端末の行には引き継げません（行が既に使われているか、前の登録が別の行に残っています）。この Mac の登録が spindle の端末タブに残っている（DB を失っていない）なら、--adopt を付けずに spindle-agent pair してください。そうでなければ、端末タブで新しい iPhone 端末を作り、そのコードで pair --adopt し直してください";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fetch {
    /// 本体のストリームが通信エラーなく終わった。サイズと sha256 は呼び出し側が確かめる
    Complete,
    /// 412（版が変わった・送る元が変わった）
    Changed,
    /// 404（もう desired に無い）
    Gone,
}

/// 目録の取得の結果
#[derive(Debug, Clone, PartialEq)]
pub enum CatalogFetch {
    /// 304（手元の etag のまま）
    NotModified,
    /// 200。`etag` は引用符を外した値（ヘッダが無ければ None）
    Fresh {
        etag: Option<String>,
        body: CatalogResponse,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub enum Confirmed {
    Plan(Plan),
    Changed { plan_token: String },
    OpenPlanExists,
    PendingReevaluation,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reported {
    Ok,
    Closed,
    GenerationMismatch,
    NoPlan,
    Invalid(String),
}

pub trait Server {
    /// `adopt_uuid` は DB 全損後の引き継ぎ用（旧 state の device_uuid へ行の uuid を差し替える）
    fn pair(&self, code: &str, adopt_uuid: Option<&str>) -> Result<PairResponse>;
    /// 旧 state の曲・プレイリストの id を、再構築後の Library の id へ付け替える
    fn adopt(&self, r: &AdoptRequest) -> Result<AdoptResponse>;
    /// pair の応答のトークンを、以後の呼び出し（`pair --adopt` に続く `adopt`）に使う
    fn use_token(&self, token: &str) -> Result<()>;
    fn manifest(&self) -> Result<ManifestResponse>;
    /// `size` は期待する総サイズ。再開（206）の `Content-Range` の総サイズと照合する
    fn fetch(
        &self,
        track_id: i64,
        token: &str,
        size: u64,
        offset: u64,
        out: &mut dyn Write,
    ) -> Result<Fetch>;
    fn confirm(&self, plan_token: &str) -> Result<Confirmed>;
    fn open_plan(&self) -> Result<Option<Plan>>;
    fn report(&self, r: &ReportRequest) -> Result<Reported>;
    fn abandon(&self, plan_id: i64, a: &AbandonRequest) -> Result<Reported>;
    /// 実行中の計画の進捗を送る。404（計画が無い・古いサーバ）と 409 は `Stop`。
    /// 通信エラーと 5xx は `Err`（呼び出し側は捨てて続ける）
    fn progress(&self, plan_id: i64, r: &ProgressRequest) -> Result<ProgressSent>;
    /// ライブラリの目録。`etag`（引用符なし）が手元と同じなら `NotModified`
    fn catalog(&self, etag: Option<&str>) -> Result<CatalogFetch>;
    /// サムネイル（webp）を `out` へ書く。サーバに無ければ（404）`false`
    fn artwork(&self, hash: &str, out: &mut dyn Write) -> Result<bool>;
    /// 吸い出しの設定（`GET /api/agent/rip-settings`）。404（この API を持たない古いサーバ）は `None`
    fn rip_settings(&self) -> Result<Option<RipSettings>>;

    /// Mac の取り込みの送信を始める・続ける（`POST /api/agent/rips`）
    fn rip_begin(&self, r: &BeginRequest) -> Result<RipStatus>;
    /// 1 チャンクを送る（`PUT /api/agent/rips/{id}/g/{generation}/files/{name}?offset=N`）。
    /// 空の本文を `offset == 0` で送ってはならない（サーバの `.part` を空にする）
    fn rip_chunk(
        &self,
        rip_id: &str,
        generation: u32,
        name: &str,
        offset: u64,
        bytes: &[u8],
    ) -> Result<ChunkResponse>;
    fn rip_publish(&self, rip_id: &str, r: &PublishRequest) -> Result<RipStatus>;
    /// 200 件ずつに分けて問い合わせ、入力の順に返す
    fn rip_status(&self, rip_ids: &[String]) -> Result<Vec<RipStatus>>;
    fn rip_draft(&self, rip_id: &str, u: &DraftUpdate) -> Result<DraftUpdated>;
    /// 盤の全トラックの PCM MD5 を Library の実ファイルで確かめる（`POST /api/agent/library/audio`。計画 6）
    fn library_audio(&self, req: &LibraryAudioRequest) -> Result<LibraryAudio>;
}

/// `Content-Range: bytes <start>-<end>/<total>` の開始が `offset` なら総サイズを返す
pub fn check_content_range(header: &str, offset: u64) -> Option<u64> {
    let rest = header.trim().strip_prefix("bytes ")?;
    let (range, total) = rest.split_once('/')?;
    let (start, end) = range.split_once('-')?;
    let (start, end, total): (u64, u64, u64) =
        (start.parse().ok()?, end.parse().ok()?, total.parse().ok()?);
    (start == offset && start <= end && end < total).then_some(total)
}

/// 再開の 206 の `Content-Range` が、開始位置 `offset` と期待する総サイズ `size` の両方に合うか
pub fn check_resume_range(header: &str, offset: u64, size: u64) -> bool {
    check_content_range(header, offset) == Some(size)
}

/// 基底 URL のパスを `/` で終わらせる。`Url::join` は最後の `/` の後ろを置き換えるので、
/// `https://nas/spindle` のままだと `api/...` が `https://nas/api/...` になってしまう
pub fn normalize_base(mut u: reqwest::Url) -> reqwest::Url {
    if !u.path().ends_with('/') {
        let p = format!("{}/", u.path());
        u.set_path(&p);
    }
    u
}

pub struct HttpServer {
    base: reqwest::Url,
    /// pair はトークン無しで作り、`use_token` で後から入れる
    token: Mutex<Option<String>>,
    client: Client,
    /// Cloudflare Access のトークンの取得元（既定は cloudflared）
    access: Box<dyn AccessTokens>,
    /// 取得済みの Access トークン。Access の認証要求を受けたときだけ取りに行く
    access_token: Mutex<Option<String>>,
    /// テストの mock は http なので、https 限定の規則を外す
    access_over_http: bool,
}

impl HttpServer {
    /// `https://` だけを受け付ける。`insecure_http` なら `http://` も通し、毎回警告する
    pub fn new(url: &str, insecure_http: bool, token: Option<String>) -> Result<Self> {
        let base =
            reqwest::Url::parse(url).map_err(|e| Error::Stop(format!("URL が不正です（{e}）")))?;
        match base.scheme() {
            "https" => {}
            "http" if insecure_http => {
                eprintln!("警告: 平文の HTTP で spindle に接続します（--insecure-http）。トークンが盗聴されえます");
            }
            "http" => return Err(Error::Stop(
                "HTTPS の URL を指定してください（平文 HTTP は --insecure-http を付けたときだけ）"
                    .to_owned(),
            )),
            other => return Err(Error::Stop(format!("使えないスキームです（{other}）"))),
        }
        let _ = rustls::crypto::ring::default_provider().install_default();
        let client = Client::builder()
            .user_agent(concat!("spindle-agent/", env!("CARGO_PKG_VERSION")))
            .connect_timeout(Duration::from_secs(10))
            // blocking の ClientBuilder に read_timeout は無い。API 呼び出しは全体 60 秒、
            // 曲の取得（fetch）だけ要求ごとに長い上限を付け、TCP keepalive で死んだ接続も切る
            .timeout(Duration::from_secs(60))
            .tcp_keepalive(Duration::from_secs(30))
            // リダイレクトは追わない（Authorization を別の宛先へ送らない。HTTPS から HTTP へも落ちない）
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| Error::Server(e.to_string()))?;
        Ok(Self {
            base: normalize_base(base),
            token: Mutex::new(token),
            client,
            access: Box::new(Cloudflared::from_env()),
            access_token: Mutex::new(None),
            access_over_http: false,
        })
    }

    /// Access のトークンの取得元を差し替える
    pub fn with_access(mut self, a: Box<dyn AccessTokens>) -> Self {
        self.access = a;
        self
    }

    /// テスト用: http の相手にも Access のトークンを送る
    #[cfg(any(test, feature = "fake"))]
    pub fn allow_access_over_http_for_tests(mut self) -> Self {
        self.access_over_http = true;
        self
    }

    fn url(&self, path: &str) -> Result<reqwest::Url> {
        self.base
            .join(path)
            .map_err(|e| Error::Server(format!("URL を組み立てられない: {e}")))
    }

    /// `api/agent/rips/{rip_id}/<rest…>`（rip_id は 1 区間として符号化する）
    fn rip_url(&self, rip_id: &str, rest: &[&str]) -> Result<reqwest::Url> {
        let mut url = self.url("api/agent/rips")?;
        url.path_segments_mut()
            .map_err(|()| Error::Server("URL を組み立てられない".to_owned()))?
            .push(rip_id)
            .extend(rest);
        Ok(url)
    }

    fn auth(
        &self,
        b: reqwest::blocking::RequestBuilder,
    ) -> Result<reqwest::blocking::RequestBuilder> {
        let t = self
            .token
            .lock()
            .map_err(|_| Error::Server("トークンを読めない".to_owned()))?
            .clone();
        let t = t.ok_or_else(|| {
            Error::Stop("トークンがありません。spindle-agent pair を実行してください（pair のときと同じ SPINDLE_AGENT_SECRETS の指定で実行しているかも確かめてください）".to_owned())
        })?;
        Ok(b.header(AUTHORIZATION, format!("Bearer {t}")))
    }

    fn cached_access_token(&self) -> Result<Option<String>> {
        Ok(self
            .access_token
            .lock()
            .map_err(|_| Error::Server("Access トークンを読めない".to_owned()))?
            .clone())
    }

    /// 送信の共通部。Access の認証要求（Cloudflare が spindle の前で返す）だけを、
    /// トークンを付けて 1 回だけ再送する。spindle に届く前の応答なので POST でも安全。
    /// トークンはエラーに出さない
    fn exchange(&self, b: RequestBuilder) -> Result<Response> {
        let may = self.access_over_http || may_send_access_token(&self.base);
        let app = app_origin(&self.base);
        let retry = b.try_clone();
        let mut attached = false;
        let mut b = b;
        if may {
            if let Some(t) = self.cached_access_token()? {
                b = b.header(ACCESS_TOKEN_HEADER, t);
                attached = true;
            }
        }
        let res = b
            .send()
            .map_err(|e| Error::Network(e.without_url().to_string()))?;
        if !is_access_challenge(res.status(), res.headers()) {
            return Ok(res);
        }
        if !may {
            return Err(login_stop(&app));
        }
        // 付けたトークンが弾かれた（期限切れ）: 捨てて 1 回だけ取り直す。同じ値なら進めない
        let old = if attached {
            self.access_token
                .lock()
                .map_err(|_| Error::Server("Access トークンを書けない".to_owned()))?
                .take()
        } else {
            None
        };
        let Some(t) = self.access.token(&app)? else {
            return Err(login_stop(&app));
        };
        if old.as_deref() == Some(t.as_str()) {
            return Err(login_stop(&app));
        }
        *self
            .access_token
            .lock()
            .map_err(|_| Error::Server("Access トークンを書けない".to_owned()))? = Some(t.clone());
        let Some(retry) = retry else {
            return Err(login_stop(&app));
        };
        let res = retry
            .header(ACCESS_TOKEN_HEADER, t)
            .send()
            .map_err(|e| Error::Network(e.without_url().to_string()))?;
        if is_access_challenge(res.status(), res.headers()) {
            return Err(login_stop(&app));
        }
        Ok(res)
    }

    fn send(&self, b: RequestBuilder) -> Result<Response> {
        let res = self.exchange(b)?;
        if res.status() == StatusCode::UNAUTHORIZED {
            return Err(Error::Stop(
                "spindle に認証されませんでした。端末タブでペアリングコードを発行し、spindle-agent pair し直してください".to_owned(),
            ));
        }
        Ok(res)
    }
}

fn error_body(res: Response) -> ErrorBody {
    let status = res.status();
    res.json::<ErrorBody>().unwrap_or(ErrorBody {
        error: status.as_str().to_owned(),
        message: None,
        plan_token: None,
    })
}

fn unexpected(res: Response) -> Error {
    let status = res.status();
    let b = error_body(res);
    Error::Server(format!(
        "{status}: {}{}",
        b.error,
        b.message.map(|m| format!("（{m}）")).unwrap_or_default()
    ))
}

/// Mac の取り込みの受け口の応答。200 は本文を読み、それ以外で本文に `error` があれば `Error::Rip`
/// （`offset` の `received`・`draft_conflict` の `rev` つき）。無ければ他の経路と同じ `Error::Server`
fn rip_json<T: serde::de::DeserializeOwned>(res: Response) -> Result<T> {
    let status = res.status();
    // 本文の読み取りの途中で切れたのは回線の失敗（公開は済んだが応答だけ失った、など。やり直せる）
    let bytes = res
        .bytes()
        .map_err(|e| Error::Network(format!("応答の受信が切れた: {}", e.without_url())))?;
    if status == StatusCode::OK {
        return serde_json::from_slice(&bytes)
            .map_err(|e| Error::Server(format!("応答を読めない: {e}")));
    }
    let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap_or_default();
    let Some(code) = v.get("error").and_then(|e| e.as_str()) else {
        return Err(Error::Server(format!("{status}")));
    };
    Err(Error::Rip {
        status: status.as_u16(),
        code: code.to_owned(),
        message: v.get("message").and_then(|m| m.as_str()).map(str::to_owned),
        received: v.get("received").and_then(serde_json::Value::as_u64),
        rev: v.get("rev").and_then(serde_json::Value::as_u64),
    })
}

fn json<T: serde::de::DeserializeOwned>(res: Response) -> Result<T> {
    res.json::<T>()
        .map_err(|e| Error::Server(format!("応答を読めない: {e}")))
}

impl Server for HttpServer {
    fn pair(&self, code: &str, adopt_uuid: Option<&str>) -> Result<PairResponse> {
        let res = self.exchange(self.client.post(self.url("api/agent/pair")?).json(
            &PairRequest {
                code: code.to_owned(),
                adopt_uuid: adopt_uuid.map(str::to_owned),
            },
        ))?;
        match res.status() {
            StatusCode::OK => json(res),
            StatusCode::UNAUTHORIZED => Err(Error::Stop(
                "ペアリングコードが違うか、期限切れか、使用済みです。端末タブで発行し直してください".to_owned(),
            )),
            StatusCode::CONFLICT => {
                let b = error_body(res);
                Err(if b.error == "not_adoptable" {
                    Error::Stop(NOT_ADOPTABLE_PAIR_STOP.to_owned())
                } else {
                    Error::Server(format!("409: {}", b.error))
                })
            }
            _ => Err(unexpected(res)),
        }
    }

    fn adopt(&self, r: &AdoptRequest) -> Result<AdoptResponse> {
        let res = self.send(
            self.auth(self.client.post(self.url("api/agent/adopt")?))?
                .json(r),
        )?;
        match res.status() {
            StatusCode::OK => json(res),
            StatusCode::CONFLICT => {
                let b = error_body(res);
                Err(match b.error.as_str() {
                    "library_busy" => Error::Stop(
                        "サーバのライブラリのスキャン中。終わってから sync し直してください"
                            .to_owned(),
                    ),
                    "open_plan" => Error::Stop(
                        "サーバに途中の計画があります。端末タブで計画を片付けてから pair --adopt し直してください"
                            .to_owned(),
                    ),
                    "not_adoptable" => Error::Stop(
                        "この端末の行は既に同期の報告を受けているため、引き継げません。spindle の端末タブでこの端末を削除し、新しい iPhone 端末を作ってから spindle-agent pair --adopt <URL> <コード> し直してください"
                            .to_owned(),
                    ),
                    other => Error::Server(format!("409: {other}")),
                })
            }
            _ => Err(unexpected(res)),
        }
    }

    fn use_token(&self, token: &str) -> Result<()> {
        *self
            .token
            .lock()
            .map_err(|_| Error::Server("トークンを書けない".to_owned()))? = Some(token.to_owned());
        Ok(())
    }

    fn manifest(&self) -> Result<ManifestResponse> {
        let res = self.send(self.auth(self.client.get(self.url("api/agent/manifest")?))?)?;
        match res.status() {
            StatusCode::OK => json(res),
            _ => Err(unexpected(res)),
        }
    }

    fn fetch(
        &self,
        track_id: i64,
        token: &str,
        size: u64,
        offset: u64,
        out: &mut dyn Write,
    ) -> Result<Fetch> {
        let mut b = self
            .auth(
                self.client
                    .get(self.url(&format!("api/agent/files/{track_id}"))?),
            )?
            .header(IF_MATCH, format!("\"{token}\""))
            .timeout(FETCH_TIMEOUT);
        if offset > 0 {
            b = b.header(RANGE, format!("bytes={offset}-"));
        }
        let mut res = self.send(b)?;
        match res.status() {
            StatusCode::OK if offset == 0 => {}
            StatusCode::PARTIAL_CONTENT if offset > 0 => {
                let ok = res
                    .headers()
                    .get(CONTENT_RANGE)
                    .and_then(|v| v.to_str().ok())
                    .is_some_and(|v| check_resume_range(v, offset, size));
                if !ok {
                    return Err(Error::Server(
                        "206 の Content-Range が手元と合わない".to_owned(),
                    ));
                }
            }
            StatusCode::PRECONDITION_FAILED => return Ok(Fetch::Changed),
            StatusCode::NOT_FOUND => return Ok(Fetch::Gone),
            _ => return Err(unexpected(res)),
        }
        let mut buf = vec![0u8; 1 << 16];
        loop {
            let n = res
                .read(&mut buf)
                .map_err(|e| Error::Server(format!("受信が切れた: {e}")))?;
            if n == 0 {
                return Ok(Fetch::Complete);
            }
            out.write_all(&buf[..n])?;
        }
    }

    fn confirm(&self, plan_token: &str) -> Result<Confirmed> {
        let res = self.send(
            self.auth(self.client.post(self.url("api/agent/plans")?))?
                .json(&ConfirmRequest {
                    plan_token: plan_token.to_owned(),
                }),
        )?;
        match res.status() {
            StatusCode::OK | StatusCode::CREATED => Ok(Confirmed::Plan(json(res)?)),
            StatusCode::CONFLICT => {
                let b = error_body(res);
                Ok(match b.error.as_str() {
                    "plan_changed" => Confirmed::Changed {
                        plan_token: b.plan_token.unwrap_or_default(),
                    },
                    "open_plan_exists" => Confirmed::OpenPlanExists,
                    "pending_reevaluation" => Confirmed::PendingReevaluation,
                    other => return Err(Error::Server(format!("409: {other}"))),
                })
            }
            _ => Err(unexpected(res)),
        }
    }

    fn open_plan(&self) -> Result<Option<Plan>> {
        let res = self.send(self.auth(self.client.get(self.url("api/agent/plans/open")?))?)?;
        match res.status() {
            StatusCode::OK => Ok(Some(json(res)?)),
            StatusCode::NOT_FOUND => Ok(None),
            _ => Err(unexpected(res)),
        }
    }

    fn report(&self, r: &ReportRequest) -> Result<Reported> {
        let res = self.send(
            self.auth(self.client.post(self.url("api/agent/report")?))?
                .json(r),
        )?;
        reported(res)
    }

    fn abandon(&self, plan_id: i64, a: &AbandonRequest) -> Result<Reported> {
        let res = self.send(
            self.auth(
                self.client
                    .post(self.url(&format!("api/agent/plans/{plan_id}/abandon"))?),
            )?
            .json(a),
        )?;
        reported(res)
    }

    fn progress(&self, plan_id: i64, r: &ProgressRequest) -> Result<ProgressSent> {
        let res = self.send(
            self.auth(
                self.client
                    .post(self.url(&format!("api/agent/plans/{plan_id}/progress"))?),
            )?
            .timeout(PROGRESS_TIMEOUT)
            .json(r),
        )?;
        progress_sent(res.status()).ok_or_else(|| unexpected(res))
    }

    fn catalog(&self, etag: Option<&str>) -> Result<CatalogFetch> {
        let mut b = self.auth(self.client.get(self.url("api/agent/catalog")?))?;
        if let Some(e) = etag {
            b = b.header(IF_NONE_MATCH, format!("\"{e}\""));
        }
        let res = self.send(b)?;
        match res.status() {
            StatusCode::NOT_MODIFIED => Ok(CatalogFetch::NotModified),
            StatusCode::OK => {
                let etag = res
                    .headers()
                    .get(ETAG)
                    .and_then(|v| v.to_str().ok())
                    .map(|v| {
                        v.trim()
                            .trim_start_matches("W/")
                            .trim_matches('"')
                            .to_owned()
                    })
                    .filter(|e| !e.is_empty());
                Ok(CatalogFetch::Fresh {
                    etag,
                    body: json(res)?,
                })
            }
            _ => Err(unexpected(res)),
        }
    }

    fn rip_settings(&self) -> Result<Option<RipSettings>> {
        let res = self.send(self.auth(self.client.get(self.url("api/agent/rip-settings")?))?)?;
        match res.status() {
            StatusCode::OK => Ok(Some(json(res)?)),
            StatusCode::NOT_FOUND => Ok(None),
            _ => Err(unexpected(res)),
        }
    }

    fn rip_begin(&self, r: &BeginRequest) -> Result<RipStatus> {
        let res = self.send(
            self.auth(self.client.post(self.url("api/agent/rips")?))?
                .json(r),
        )?;
        rip_json(res)
    }

    fn rip_chunk(
        &self,
        rip_id: &str,
        generation: u32,
        name: &str,
        offset: u64,
        bytes: &[u8],
    ) -> Result<ChunkResponse> {
        let mut url = self.url("api/agent/rips")?;
        url.path_segments_mut()
            .map_err(|()| Error::Server("URL を組み立てられない".to_owned()))?
            .push(rip_id)
            .push("g")
            .push(&generation.to_string())
            .push("files")
            .push(name);
        url.query_pairs_mut()
            .append_pair("offset", &offset.to_string());
        let res = self.send(
            self.auth(self.client.put(url))?
                .timeout(CHUNK_TIMEOUT)
                .header(CONTENT_TYPE, "application/octet-stream")
                .body(bytes.to_vec()),
        )?;
        rip_json(res)
    }

    fn rip_publish(&self, rip_id: &str, r: &PublishRequest) -> Result<RipStatus> {
        let res = self.send(
            self.auth(self.client.post(self.rip_url(rip_id, &["publish"])?))?
                .timeout(PUBLISH_TIMEOUT)
                .json(r),
        )?;
        rip_json(res)
    }

    fn rip_status(&self, rip_ids: &[String]) -> Result<Vec<RipStatus>> {
        let mut out = Vec::with_capacity(rip_ids.len());
        for ids in rip_ids.chunks(STATUS_BATCH) {
            let res = self.send(
                self.auth(self.client.post(self.url("api/agent/rips/status")?))?
                    .json(&StatusBatchRequest {
                        rip_ids: ids.to_vec(),
                    }),
            )?;
            let b: StatusBatchResponse = rip_json(res)?;
            out.extend(b.rips);
        }
        Ok(out)
    }

    fn rip_draft(&self, rip_id: &str, u: &DraftUpdate) -> Result<DraftUpdated> {
        let res = self.send(
            self.auth(self.client.put(self.rip_url(rip_id, &["draft"])?))?
                .json(u),
        )?;
        rip_json(res)
    }

    fn library_audio(&self, req: &LibraryAudioRequest) -> Result<LibraryAudio> {
        let res = self.send(
            self.auth(self.client.post(self.url("api/agent/library/audio")?))?
                .json(req),
        )?;
        let b: LibraryAudioResponse = rip_json(res)?;
        Ok(b.audio)
    }

    fn artwork(&self, hash: &str, out: &mut dyn Write) -> Result<bool> {
        let mut res = self.send(
            self.auth(
                self.client
                    .get(self.url(&format!("api/agent/artwork/{hash}"))?),
            )?
            .timeout(ARTWORK_TIMEOUT),
        )?;
        match res.status() {
            StatusCode::OK => {}
            StatusCode::NOT_FOUND => return Ok(false),
            _ => return Err(unexpected(res)),
        }
        let mut buf = vec![0u8; 1 << 16];
        loop {
            let n = res
                .read(&mut buf)
                .map_err(|e| Error::Server(format!("受信が切れた: {e}")))?;
            if n == 0 {
                return Ok(true);
            }
            out.write_all(&buf[..n])?;
        }
    }
}

/// 進捗の送信の応答。分類できないもの（5xx など）は None
pub fn progress_sent(status: StatusCode) -> Option<ProgressSent> {
    match status {
        s if s.is_success() => Some(ProgressSent::Ok),
        StatusCode::NOT_FOUND | StatusCode::CONFLICT => Some(ProgressSent::Stop),
        _ => None,
    }
}

/// report / abandon の応答。409 は `plan_closed` と `generation_mismatch` だけを区別し、
/// それ以外（`plan_unreadable` など）はエラーにする
fn reported(res: Response) -> Result<Reported> {
    match res.status() {
        StatusCode::OK => Ok(Reported::Ok),
        StatusCode::NOT_FOUND => Ok(Reported::NoPlan),
        StatusCode::BAD_REQUEST => {
            let b = error_body(res);
            Ok(Reported::Invalid(b.message.unwrap_or(b.error)))
        }
        StatusCode::CONFLICT => {
            let b = error_body(res);
            Ok(match b.error.as_str() {
                "generation_mismatch" => Reported::GenerationMismatch,
                "plan_closed" => Reported::Closed,
                other => return Err(Error::Server(format!("409: {other}"))),
            })
        }
        _ => Err(unexpected(res)),
    }
}
