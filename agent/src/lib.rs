//! spindle-agent: spindle の端末（iPhone）の写しを Mac のミュージック.app へ反映する
//! （SPEC §7.11「iPhone（Mac の spindle-agent）」、D-95・D-99・D-100）。
//! 外界は `Music`（ミュージック.app）・`Server`（spindle の `/api/agent/*`）・`Secrets`（トークン）の
//! trait に閉じ込め、ローカルの root と state.json は本物のファイルシステムで扱う

pub mod access;
pub mod adopt;
pub mod batch;
pub mod catalog;
pub mod ctx;
pub mod drive;
pub mod exec;
pub mod failpoint;
pub mod local;
pub mod music;
pub mod pair;
pub mod pathkey;
pub mod plan;
pub mod playlist;
pub(crate) mod proc;
pub mod progress;
pub mod recover;
pub mod rediscover;
pub mod rips;
pub mod secrets;
pub mod send;
pub mod server;
pub mod sleep;
pub mod state;
pub mod sync;
pub mod tools;
pub mod ui;

/// エージェントのエラー。`Stop` はユーザへの案内付きで止めるもの（終了コード 1）
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("ミュージック.app の操作に失敗: {0}")]
    Music(String),
    #[error("spindle との通信に失敗: {0}")]
    Server(String),
    /// 回線の失敗（接続できない・途中で切れた・時間切れ）。送信の待ち行列はこれだけを自動でやり直す
    #[error("spindle との通信に失敗: {0}")]
    Network(String),
    /// spindle が `{ "error": … }` つきの 4xx / 5xx で断った（Mac の取り込みの受け口）。
    /// `received` は `offset` の受け取り済みの位置、`rev` は `draft_conflict` のサーバの版
    #[error("spindle が受け付けませんでした（{status} {code}）{}", .message.as_deref().map(|m| format!(": {m}")).unwrap_or_default())]
    Rip {
        status: u16,
        code: String,
        message: Option<String>,
        received: Option<u64>,
        rev: Option<u64>,
    },
    #[error("ファイル操作に失敗: {0}")]
    Io(#[from] std::io::Error),
    #[error("state.json を扱えない: {0}")]
    State(String),
    #[error("{0}")]
    Stop(String),
    /// Cloudflare Access のログインが要る。`app` は `cloudflared access login` に渡すオリジン
    #[error("spindle への接続に Cloudflare Access のログインが必要です。cloudflared access login {app} でログインしてから、もう一度実行してください")]
    AccessLogin { app: String },
    /// cloudflared が無い（PATH にも `SPINDLE_AGENT_CLOUDFLARED` にも）。`app` はログインに渡すオリジン
    #[error("spindle への接続に Cloudflare Access のログインが必要ですが、cloudflared が見つかりません（{program}）。cloudflared をインストールしてから cloudflared access login {app} を実行してください")]
    AccessToolMissing { app: String, program: String },
    /// 試験の中断点（`Failpoints`）。本番では起きない
    #[error("試験の中断点: {0}")]
    Crash(String),
}

pub type Result<T> = std::result::Result<T, Error>;
