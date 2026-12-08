//! Cloudflare Access の後ろにある spindle へ届くための補助。
//! Access の応答の判定、トークンを送ってよい相手の判定、`cloudflared access token` の呼び出し

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use reqwest::header::{HeaderMap, LOCATION, WWW_AUTHENTICATE};
use reqwest::{StatusCode, Url};

use crate::proc::{drain, drain_shared, join_output, snapshot, wait_until, with_stderr};
use crate::{Error, Result};

/// Access のトークンを載せるヘッダ名
pub const ACCESS_TOKEN_HEADER: &str = "cf-access-token";

const ACCESS_DOMAIN: &str = "cloudflareaccess.com";

/// Access の認証要求（ログインへの転送、または `WWW-Authenticate: Cloudflare-Access`）か
pub fn is_access_challenge(status: StatusCode, headers: &HeaderMap) -> bool {
    let www = headers
        .get(WWW_AUTHENTICATE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| {
            v.trim_start()
                .get(..17)
                .is_some_and(|p| p.eq_ignore_ascii_case("Cloudflare-Access"))
        });
    if www {
        return true;
    }
    if !status.is_redirection() {
        return false;
    }
    headers
        .get(LOCATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| Url::parse(v).ok())
        .and_then(|u| u.host_str().map(str::to_ascii_lowercase))
        .is_some_and(|h| {
            h.strip_suffix(ACCESS_DOMAIN)
                .is_some_and(|rest| rest.ends_with('.'))
        })
}

/// トークンを送ってよいのは https の相手だけ（平文で漏らさない）
pub fn may_send_access_token(base: &Url) -> bool {
    base.scheme() == "https"
}

/// `cloudflared access token -app=` に渡すオリジン（`scheme://host[:port]`。パスは落とす）
pub fn app_origin(base: &Url) -> String {
    base.origin().ascii_serialization()
}

/// ログインが要るときの止め方
pub fn login_stop(app: &str) -> Error {
    Error::AccessLogin {
        app: app.to_owned(),
    }
}

/// `SPINDLE_AGENT_CLOUDFLARED` があればそのパス、無ければ PATH の `cloudflared`
pub fn program_from_env() -> PathBuf {
    std::env::var_os("SPINDLE_AGENT_CLOUDFLARED")
        .filter(|v| !v.is_empty())
        .map_or_else(|| PathBuf::from("cloudflared"), PathBuf::from)
}

/// stderr に載りうるログイン用の転送 URL の `token=<値>` を `token=<伏せた>` に置き換える
/// （値は空白・`&`・引用符・括弧・`#` まで）
pub fn redact_tokens(s: &str) -> String {
    const KEY: &str = "token=";
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find(KEY) {
        let end = i + KEY.len();
        out.push_str(&rest[..end]);
        let tail = &rest[end..];
        let stop = tail
            .find(|c: char| c.is_whitespace() || matches!(c, '&' | '"' | '\'' | ')' | '>' | '#'))
            .unwrap_or(tail.len());
        if stop > 0 {
            out.push_str("<伏せた>");
        }
        rest = &tail[stop..];
    }
    out.push_str(rest);
    out
}

/// Access のトークンの取得元
pub trait AccessTokens: Send + Sync {
    /// `app` のトークン。ログイン済みでなければ `None`
    fn token(&self, app: &str) -> Result<Option<String>>;
}

/// `cloudflared access token` を呼ぶ実装
pub struct Cloudflared {
    program: PathBuf,
    timeout: Duration,
}

impl Cloudflared {
    pub fn new(program: PathBuf, timeout: Duration) -> Self {
        Self { program, timeout }
    }

    /// `SPINDLE_AGENT_CLOUDFLARED` があればそのパス、無ければ PATH の `cloudflared`。上限 15 秒
    pub fn from_env() -> Self {
        Self::new(program_from_env(), Duration::from_secs(15))
    }
}

impl AccessTokens for Cloudflared {
    fn token(&self, app: &str) -> Result<Option<String>> {
        let mut child = Command::new(&self.program)
            .args(["access", "token", &format!("-app={app}")])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| {
                if e.kind() == std::io::ErrorKind::NotFound {
                    Error::AccessToolMissing {
                        app: app.to_owned(),
                        program: self.program.display().to_string(),
                    }
                } else {
                    Error::Stop(format!(
                        "cloudflared を起動できない（{}）: {e}",
                        self.program.display()
                    ))
                }
            })?;
        let out = drain(child.stdout.take());
        let (err, err_reader) = drain_shared(child.stderr.take());

        let status = match wait_until(&mut child, self.timeout) {
            Ok(Some(status)) => status,
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(Error::Stop(with_stderr(
                    format!("cloudflared が応答しない（{} 秒）", self.timeout.as_secs()),
                    &redact_tokens(&snapshot(&err)),
                )));
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(Error::Stop(with_stderr(
                    format!("cloudflared の終了を待てない: {e}"),
                    &redact_tokens(&snapshot(&err)),
                )));
            }
        };
        let stdout = join_output(out);
        let _ = err_reader.join();
        let stderr = redact_tokens(&snapshot(&err));
        if status.success() {
            let token = stdout.trim();
            if !token.is_empty() {
                return Ok(Some(token.to_owned()));
            }
        }
        // stdout（トークン）は出さない。stderr だけ残す
        if !stderr.is_empty() {
            eprintln!("cloudflared の stderr: {stderr}");
        }
        Ok(None)
    }
}

/// `cloudflared access login <app>` を起動して終わりを待つ（ブラウザでのログインを含むので上限は呼び出し側が決める）。
/// stdout にはトークンが出うるので捨てる。stderr は残し、終了コードを検査する
pub fn login(program: &Path, app: &str, timeout: Duration) -> Result<()> {
    let mut child = Command::new(program)
        .args(["access", "login", app])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| {
            Error::Stop(format!(
                "cloudflared を起動できない（{}）: {e}",
                program.display()
            ))
        })?;
    let (err, err_reader) = drain_shared(child.stderr.take());
    let status = match wait_until(&mut child, timeout) {
        Ok(Some(status)) => status,
        Ok(None) => {
            let _ = child.kill();
            let _ = child.wait();
            return Err(Error::Stop(with_stderr(
                format!(
                    "cloudflared access login が {} 秒で終わらない",
                    timeout.as_secs()
                ),
                &redact_tokens(&snapshot(&err)),
            )));
        }
        Err(e) => {
            let _ = child.kill();
            let _ = child.wait();
            return Err(e);
        }
    };
    let _ = err_reader.join();
    let stderr = redact_tokens(&snapshot(&err));
    if !stderr.is_empty() {
        eprintln!("cloudflared の stderr: {stderr}");
    }
    if !status.success() {
        return Err(Error::Stop(with_stderr(
            format!("cloudflared access login が失敗した（{status}）"),
            &stderr,
        )));
    }
    Ok(())
}
