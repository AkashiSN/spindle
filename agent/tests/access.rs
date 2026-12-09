use std::path::Path;
use std::time::Duration;

use reqwest::header::{HeaderMap, LOCATION, WWW_AUTHENTICATE};
use reqwest::{StatusCode, Url};
use spindle_agent::access::*;
use spindle_agent::Error;

#[test]
fn challenge_by_access_location_or_www_authenticate() {
    let mut h = HeaderMap::new();
    h.insert(
        LOCATION,
        "https://sylc.cloudflareaccess.com/cdn-cgi/access/login/musics.akashisn.info?kid=x"
            .parse()
            .unwrap(),
    );
    assert!(is_access_challenge(StatusCode::FOUND, &h));
    let mut h = HeaderMap::new();
    h.insert(
        WWW_AUTHENTICATE,
        "Cloudflare-Access resource_metadata=\"https://x/.well-known/y\""
            .parse()
            .unwrap(),
    );
    assert!(is_access_challenge(StatusCode::FORBIDDEN, &h));
    let mut h = HeaderMap::new();
    h.insert(LOCATION, "https://musics.akashisn.info/".parse().unwrap());
    assert!(!is_access_challenge(StatusCode::FOUND, &h));
    // 似た名前の別ドメインは Access ではない
    let mut h = HeaderMap::new();
    h.insert(
        LOCATION,
        "https://evil-cloudflareaccess.com/".parse().unwrap(),
    );
    assert!(!is_access_challenge(StatusCode::FOUND, &h));
    assert!(!is_access_challenge(
        StatusCode::UNAUTHORIZED,
        &HeaderMap::new()
    ));
}

#[test]
fn access_token_only_over_https_and_origin_drops_path() {
    assert!(may_send_access_token(
        &Url::parse("https://nas/spindle/").unwrap()
    ));
    assert!(!may_send_access_token(
        &Url::parse("http://nas:8080/").unwrap()
    ));
    assert_eq!(
        app_origin(&Url::parse("https://nas/spindle/").unwrap()),
        "https://nas"
    );
    assert_eq!(
        app_origin(&Url::parse("https://nas:8443/").unwrap()),
        "https://nas:8443"
    );
}

#[test]
fn login_stop_names_the_command() {
    let e = login_stop("https://musics.akashisn.info");
    assert!(matches!(&e, Error::AccessLogin { app } if app == "https://musics.akashisn.info"));
    assert!(e
        .to_string()
        .contains("cloudflared access login https://musics.akashisn.info"));
}

/// 偽の cloudflared（#!/bin/sh スクリプト）を置く
fn fake(dir: &Path, body: &str) -> std::path::PathBuf {
    let p = dir.join("cloudflared");
    write_executable(&p, &format!("#!/bin/sh\n{body}\n"));
    p
}

#[test]
fn cloudflared_token_runs_access_token_with_app_and_reads_stdout() {
    let dir = tempfile::tempdir().unwrap();
    let args = dir.path().join("args");
    let prog = fake(
        dir.path(),
        &format!(
            "for a in \"$@\"; do echo \"$a\" >> '{}'; done\necho jwt-secret",
            args.display()
        ),
    );
    let c = Cloudflared::new(prog, Duration::from_secs(5));
    assert_eq!(
        c.token("https://nas").unwrap().as_deref(),
        Some("jwt-secret")
    );
    assert_eq!(
        std::fs::read_to_string(&args).unwrap(),
        "access\ntoken\n-app=https://nas\n"
    );
}

#[test]
fn cloudflared_without_token_is_none() {
    let dir = tempfile::tempdir().unwrap();
    let prog = fake(dir.path(), "echo 'Unable to find token' >&2\nexit 1");
    let c = Cloudflared::new(prog, Duration::from_secs(5));
    assert_eq!(c.token("https://nas").unwrap(), None);
}

#[test]
fn cloudflared_missing_is_tool_missing_with_install_hint() {
    let dir = tempfile::tempdir().unwrap();
    let c = Cloudflared::new(dir.path().join("nonexistent"), Duration::from_secs(5));
    let e = c.token("https://nas").unwrap_err();
    assert!(
        matches!(&e, Error::AccessToolMissing { app, .. } if app == "https://nas"),
        "{e:?}"
    );
    assert!(
        e.to_string().contains("cloudflared が見つかりません"),
        "{e}"
    );
}

#[test]
fn cloudflared_timeout_is_error() {
    let dir = tempfile::tempdir().unwrap();
    let prog = fake(dir.path(), "sleep 5");
    let c = Cloudflared::new(prog, Duration::from_millis(200));
    let e = c.token("https://nas").unwrap_err();
    assert!(matches!(&e, Error::Stop(_)), "{e:?}");
    assert!(e.to_string().contains("cloudflared"), "{e}");
}

#[test]
fn login_failure_redacts_token_in_stderr() {
    let dir = tempfile::tempdir().unwrap();
    let prog = fake(
        dir.path(),
        "echo 'Please open https://x.cloudflareaccess.com/cli?token=SECRETVALUE&a=b' >&2\nexit 1",
    );
    let e = login(&prog, "https://nas", Duration::from_secs(5)).unwrap_err();
    let msg = e.to_string();
    assert!(!msg.contains("SECRETVALUE"), "{msg}");
    assert!(msg.contains("token=<伏せ字>"), "{msg}");
    assert!(msg.contains("&a=b"), "{msg}");
}

/// 実行するスクリプトを子のプロセス（sh）に書かせる。試験は並列に走るので、このプロセスが書き込みの fd を
/// 持っている間に別の試験が fork すると、その子が exec するまでの間こちらの exec が ETXTBSY で落ちる
fn write_executable(path: &std::path::Path, content: &str) {
    use std::io::Write;
    let mut child = std::process::Command::new("/bin/sh")
        .args(["-c", "cat > \"$1\" && chmod 755 \"$1\"", "sh"])
        .arg(path)
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(content.as_bytes())
        .unwrap();
    assert!(child.wait().unwrap().success(), "{}", path.display());
}
