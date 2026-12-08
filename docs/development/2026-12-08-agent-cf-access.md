# エージェントの通信の Cloudflare Access 対応 Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** `spindle-agent` の `/api/agent/*` への通信が、出先（`musics.akashisn.info` が Cloudflare に解決され Access の
Google ログインがかかる）でも、`cloudflared access login` 済みなら通るようにする。

**Architecture:** `agent/src/access.rs` に「Access の応答かの判定」と「`cloudflared access token` でトークンを得る」
処理を置き、`HttpServer` の送信の共通部（`send` と pair の送信）が、Access の応答を受けたら一度だけトークンを付けて
送り直す。Access の応答は spindle に届く前に Cloudflare が返したものなので、送り直しは冪等でない要求でも安全。
トークンが無い・付けても弾かれたら、`cloudflared access login <origin>` を案内して止める（CLI は自分でログインを起動しない）。

**Tech Stack:** Rust（`agent` クレート、reqwest blocking）、外部コマンド `cloudflared`

**Spec:** `docs/development/2026-12-08-mac-rip-design.md`（§5「送信」の Cloudflare Access と資格情報の境界）。
計画の分け方は同設計の計画 1。

## Global Constraints

- 非テストコードで `unwrap()` / `expect()` / `panic!()` を使わない（CLAUDE.md）
- 外部プロセスはタイムアウトと終了コード検査を伴い、stderr は握り潰さず出す。`sh -c` は使わず引数配列で起動する（CLAUDE.md）
- トークン（Bearer も `cf-access-token` も）をログ・エラー文・画面に出さない
- リダイレクトは追わない（`agent/src/server.rs:139-140` の `Policy::none()` を保つ）。任意の `Location` へ資格情報を送らない
- `cf-access-token` は pair した URL（`HttpServer` の `base`）の origin が `https` のときだけ付ける
- spindle の 401（Access の印が無いもの）は今までどおり「pair し直し」（`agent/src/server.rs:171-178`）
- LAN 内（Access の応答が来ない）では `cloudflared` を一度も起動しない。既存の `sync` の挙動を変えない
- ユーザ向け文字列は日本語
- 実際の Access の応答（確認済み 2026-12-08）: `HTTP/2 302`、`location: https://sylc.cloudflareaccess.com/cdn-cgi/access/login/musics.akashisn.info?...`、
  `www-authenticate: Cloudflare-Access resource_metadata="..."`
- 通る条件: `cargo fmt --check`、`cargo clippy -p spindle-agent --features fake --all-targets -- -D warnings`、
  `cargo test -p spindle-agent --features fake`

## Review Focus

1. Access 以外の 302（Nginx Proxy Manager の http→https 等）で `cloudflared` を起動したり追ったりしない → 今までどおり `unexpected` のエラー（Task 2 の `non_access_redirect_is_not_retried`）
2. 曲の取得（`fetch`、Range 付き GET）の途中で Access に弾かれても、一度だけトークンを付けて取り直す（Task 2 の `fetch_retries_through_access`）
3. 長い sync の途中でトークンが切れた（付けたのに弾かれた）→ 送り直さずログインを案内して止める（Task 2 の `challenge_after_token_stops`）
4. 家の LAN（Access が来ない）では `cloudflared` を呼ばない（Task 2 の `no_challenge_never_asks_cloudflared`）
5. トークンがエラー文に混ざらない（Task 2 の各 Stop の検査で `jwt-secret` を含まないことを見る）

---

### Task 1: `access` モジュール（判定・origin・cloudflared）

**Files:**
- Create: `agent/src/access.rs`
- Create: `agent/src/proc.rs`（`music/jxa.rs` のプロセス待ちの補助を移す）
- Modify: `agent/src/music/jxa.rs`（補助を `crate::proc` から使う）
- Modify: `agent/src/lib.rs`（`pub mod access; pub(crate) mod proc;`）
- Test: `agent/tests/access.rs`

**Interfaces:**
- Produces（Task 2 が使う）:
  - `pub const ACCESS_TOKEN_HEADER: &str = "cf-access-token";`
  - `pub fn is_access_challenge(status: reqwest::StatusCode, headers: &reqwest::header::HeaderMap) -> bool`
  - `pub fn may_send_access_token(base: &reqwest::Url) -> bool`
  - `pub fn app_origin(base: &reqwest::Url) -> String`
  - `pub fn login_stop(app: &str) -> crate::Error`（`Error::AccessLogin { app }` を返す。`agent/src/lib.rs` の `Error` に
    `#[error("spindle は Cloudflare Access の後ろにあります。cloudflared access login {app} でログインしてから、もう一度実行してください")] AccessLogin { app: String }`
    を足す。計画 3 のローカル画面がこの変種で「ログインが要る」を見分ける。CLI の `main` は `Stop` と同じく終了コード 1 で文言を出す）
  - `pub trait AccessTokens: Send + Sync { fn token(&self, app: &str) -> crate::Result<Option<String>>; }`
  - `pub struct Cloudflared { program: PathBuf, timeout: Duration }`、`impl Cloudflared { pub fn new(program: PathBuf, timeout: Duration) -> Self; pub fn from_env() -> Self }`、`impl AccessTokens for Cloudflared`
- `proc.rs`: `pub(crate) fn wait_until(child: &mut Child, timeout: Duration) -> Result<Option<ExitStatus>>` と、`jxa.rs` の
  `drain` / `drain_shared` / `snapshot` / `join_output` / `with_stderr` を中身を変えずに移す（`jxa.rs` の既存テストが通ること）

- [ ] **Step 1: 失敗するテストを書く**（`agent/tests/access.rs`。`#![cfg(feature = "fake")]` は不要、`spindle_agent::access::*` を使う）

```rust
#[test]
fn challenge_by_access_location_or_www_authenticate() {
    let mut h = HeaderMap::new();
    h.insert(LOCATION, "https://sylc.cloudflareaccess.com/cdn-cgi/access/login/musics.akashisn.info?kid=x".parse().unwrap());
    assert!(is_access_challenge(StatusCode::FOUND, &h));
    let mut h = HeaderMap::new();
    h.insert(WWW_AUTHENTICATE, "Cloudflare-Access resource_metadata=\"https://x/.well-known/y\"".parse().unwrap());
    assert!(is_access_challenge(StatusCode::FORBIDDEN, &h));
    let mut h = HeaderMap::new();
    h.insert(LOCATION, "https://musics.akashisn.info/".parse().unwrap());
    assert!(!is_access_challenge(StatusCode::FOUND, &h));
    // 似た名前の別ドメインは Access ではない
    let mut h = HeaderMap::new();
    h.insert(LOCATION, "https://evil-cloudflareaccess.com/".parse().unwrap());
    assert!(!is_access_challenge(StatusCode::FOUND, &h));
    assert!(!is_access_challenge(StatusCode::UNAUTHORIZED, &HeaderMap::new()));
}

#[test]
fn access_token_only_over_https_and_origin_drops_path() {
    assert!(may_send_access_token(&Url::parse("https://nas/spindle/").unwrap()));
    assert!(!may_send_access_token(&Url::parse("http://nas:8080/").unwrap()));
    assert_eq!(app_origin(&Url::parse("https://nas/spindle/").unwrap()), "https://nas");
    assert_eq!(app_origin(&Url::parse("https://nas:8443/").unwrap()), "https://nas:8443");
}

#[test]
fn login_stop_names_the_command() {
    let e = login_stop("https://musics.akashisn.info");
    assert!(matches!(&e, Error::AccessLogin { app } if app == "https://musics.akashisn.info"));
    assert!(e.to_string().contains("cloudflared access login https://musics.akashisn.info"));
}

// 偽の cloudflared（tempdir に置いた #!/bin/sh スクリプト。引数をファイルへ書き出す）で確かめる
#[test]
fn cloudflared_token_runs_access_token_with_app_and_reads_stdout() { /* stdout "jwt-secret\n", exit 0 → Some("jwt-secret")。引数が ["access","token","-app=https://nas"] */ }
#[test]
fn cloudflared_without_token_is_none() { /* exit 1、stderr "Unable to find token" → Ok(None) */ }
#[test]
fn cloudflared_missing_is_stop_with_install_hint() { /* 存在しないパス → Err(Stop) に "cloudflared が見つかりません" */ }
#[test]
fn cloudflared_timeout_is_error() { /* sleep 5 のスクリプト、timeout 200ms → Err(Server)、文言に "cloudflared" */ }
```

- [ ] **Step 2: 失敗を確かめる**

Run: `cargo test -p spindle-agent --test access`
Expected: FAIL（`access` モジュールが無い）

- [ ] **Step 3: `proc.rs` へ補助を移し、`access.rs` を実装する**

- `is_access_challenge`: `status` が 3xx で `Location` を URL として解釈でき、host が `cloudflareaccess.com` で終わり直前が `.`
  （＝そのサブドメイン）なら真。または `WWW-Authenticate` が大小文字を無視して `Cloudflare-Access` で始まれば状態コードに関わらず真
- `app_origin`: `scheme://host[:port]`（既定ポートは書かない。`Url::origin().ascii_serialization()` で足りる）
- `login_stop(app)` の文言（固定）: `spindle は Cloudflare Access の後ろにあります。cloudflared access login {app} でログインしてから、もう一度実行してください`
- `Cloudflared::from_env()`: `SPINDLE_AGENT_CLOUDFLARED` があればそのパス、無ければ `cloudflared`（PATH から）。タイムアウト 15 秒
- `Cloudflared::token(app)`: `Command::new(program).args(["access", "token", &format!("-app={app}")])`、stdin は null。
  起動が `NotFound` なら `Error::Stop("spindle は Cloudflare Access の後ろにありますが、cloudflared が見つかりません（{program}）。cloudflared を入れてから cloudflared access login {app} を実行してください")`。
  タイムアウトは kill して `Error::Server("cloudflared が応答しない（N 秒）: <stderr>")`。終了コード 0 で stdout を trim して空でなければ
  `Some`、それ以外の終了は stderr を `eprintln!("cloudflared の stderr: …")` に出して `Ok(None)`。stdout（トークン）はどこにも出さない

- [ ] **Step 4: 通ることを確かめる**

Run: `cargo test -p spindle-agent --test access && cargo test -p spindle-agent --features fake`
Expected: PASS（`jxa.rs` 側の既存テストも通る）

- [ ] **Step 5: コミット**

```bash
git add agent/src/access.rs agent/src/proc.rs agent/src/music/jxa.rs agent/src/lib.rs agent/tests/access.rs
git commit -m "エージェントに Cloudflare Access の判定と cloudflared のトークン取得を足す"
```

### Task 2: `HttpServer` の送信が Access を通る

**Files:**
- Modify: `agent/src/server.rs`（`HttpServer` のフィールド、`new`、`send`、`pair`）
- Test: `agent/tests/server.rs`（`mock_seq` を足し、テストを足す）

**Interfaces:**
- Consumes: Task 1 の `access::*`
- Produces:
  - `HttpServer` に `access: Box<dyn AccessTokens>` と `access_token: Mutex<Option<String>>` を足す。`HttpServer::new(url, insecure_http, token)` の
    シグネチャは変えず、既定で `Cloudflared::from_env()` を使う
  - `pub fn with_access(self, a: Box<dyn AccessTokens>) -> Self`（差し替え。テストと後の計画 3 の画面が使う）
  - `#[cfg(any(test, feature = "fake"))] pub fn allow_access_over_http_for_tests(self) -> Self`（テストの mock は http なので、https 限定の規則をテストだけ外す）
  - 内部 `fn exchange(&self, b: RequestBuilder) -> Result<Response>`: 送信の共通部。`send` は `exchange` の後に今の 401 の処理をする。
    `pair` も `.send()` の直呼びをやめて `exchange` を通す

- [ ] **Step 1: 失敗するテストを書く**（`agent/tests/server.rs`）

`mock_seq(responses: Vec<(&'static str /*status*/, Vec<(&'static str, String)> /*headers*/, &'static str /*body*/)>) -> (String, JoinHandle<Vec<String>>)`
を足す（`mock_once` と同じ読み方で、応答の数だけ順に accept し、受けた要求を返す）。偽の `AccessTokens` は呼ばれた回数と `app` を記録し、
決めた値を返す。Access の 302 は Location `https://sylc.cloudflareaccess.com/cdn-cgi/access/login/x` と
`www-authenticate: Cloudflare-Access resource_metadata="x"` を付ける。

```rust
#[test]
fn manifest_retries_once_with_access_token_after_challenge() {
    // [Access 302, 200 manifest] / 偽の token = Some("jwt-secret")
    // → Ok。要求は 2 本。1 本目に cf-access-token が無く、2 本目に "cf-access-token: jwt-secret" と "authorization: bearer tok"。
    //   token は 1 回だけ、app は mock の origin（"http://127.0.0.1:<port>"）で呼ばれる
}
#[test]
fn challenge_without_token_stops_with_login_hint() {
    // [Access 302] / token = None → Err(AccessLogin { app })、app は "http://127.0.0.1:<port>"、要求は 1 本
}
#[test]
fn challenge_after_token_stops() {
    // [Access 302, Access 302] / token = Some("jwt-secret") → Err(AccessLogin { .. })、to_string() が "jwt-secret" を含まない。要求は 2 本
}
#[test]
fn access_token_is_reused_for_later_requests() {
    // [Access 302, 200, 200] で manifest を 2 回 → token は 1 回だけ、3 本目にも cf-access-token
}
#[test]
fn no_challenge_never_asks_cloudflared() {
    // [200] → Ok、token は 0 回、cf-access-token は付かない
}
#[test]
fn non_access_redirect_is_not_retried() {
    // [302 Location https://musics.akashisn.info/] → Err(Server)（今の unexpected）、token は 0 回、要求は 1 本
}
#[test]
fn plain_401_still_asks_to_pair_again() {
    // [401（www-authenticate なし）] → Err(Stop(m))、m に "pair し直して"
}
#[test]
fn pair_goes_through_access_without_bearer() {
    // [Access 302, 200 PairResponse] / トークン無しの HttpServer → Ok、2 本目に cf-access-token があり authorization が無い
}
#[test]
fn fetch_retries_through_access() {
    // [Access 302, 200 本文 "aaa"] で fetch(1, "t", 3, 0) → Fetch::Complete、out == b"aaa"
}
#[test]
fn access_token_is_not_sent_over_http_by_default() {
    // allow_access_over_http_for_tests を付けない http の HttpServer で [Access 302] → token は呼ばれず Err(AccessLogin { .. })
}
```

- [ ] **Step 2: 失敗を確かめる**

Run: `cargo test -p spindle-agent --features fake --test server`
Expected: FAIL（`with_access` などが無い）

- [ ] **Step 3: `exchange` を実装し、`send` と `pair` をそれに通す**

```text
exchange(b):
  付けてよい = may_send_access_token(base) || テスト用の許可
  retry = b.try_clone()
  キャッシュのトークンがあり付けてよいなら、b に cf-access-token を付ける（attached = true）
  res = b.send()（エラーは今と同じく without_url）
  is_access_challenge でなければ res を返す
  付けてよくない、または attached なら → Err(login_stop(app_origin(base)))
  t = access.token(app_origin(base))?（None → Err(login_stop)）
  キャッシュに t を入れる
  retry（None なら Err(login_stop)）に cf-access-token: t を付けて 1 回だけ送る
  それも challenge なら Err(login_stop)、でなければ返す
```

`send` は `exchange` の結果に今の 401 → Stop の処理を続ける（challenge は `exchange` の中で先に判定されるので、Access の 401/403 が
「pair し直し」に化けない）。

- [ ] **Step 4: 通ることを確かめる**

Run: `cargo test -p spindle-agent --features fake && cargo clippy -p spindle-agent --features fake --all-targets -- -D warnings`
Expected: PASS、警告なし

- [ ] **Step 5: コミット**

```bash
git add agent/src/server.rs agent/tests/server.rs
git commit -m "エージェントの通信が Cloudflare Access の後ろでも通るようにする"
```

### Task 3: 文書（README・仕様・判断）と実機確認

**Files:**
- Modify: `agent/README.md`（「出先から（Cloudflare Access）」の節と「困ったとき」）
- Modify: `docs/spec/07-pipeline/11-device-delivery.md`（230 行目「iPhone（Mac の spindle-agent）」の節に Access の扱いを 1 段落）
- Create: `docs/decisions/D-119.md`、Modify: `docs/decisions/README.md`（一覧に足す）
- Modify: `docs/development/2026-12-08-mac-rip-design.md`（「D-119」と書いた Mac 側の削除の例外を「次の番号」に直す）

- [ ] **Step 1: README に書く**: 出先では `cloudflared access login https://musics.akashisn.info` を先に実行する。`cloudflared` は
  `SPINDLE_AGENT_CLOUDFLARED` で場所を変えられる。家の LAN では要らない。「困ったとき」に「Cloudflare Access の後ろにあります、で止まった」を足す
- [ ] **Step 2: D-119 を書く**: 決定（302 + `*.cloudflareaccess.com` / `WWW-Authenticate: Cloudflare-Access` で判定し、`cloudflared access token` の
  トークンを付けて一度だけ送り直す。Access の応答は spindle に届いていないので非冪等の要求でも安全）、却下した案（サービストークン:
  Cloudflare 側の設定が増える／人が画面の前にいる前提で不要。CLI が自分で `cloudflared access login` を起動: ブラウザが開く副作用を
  CLI の途中で起こさない。リダイレクトを追う: Authorization の漏洩）
- [ ] **Step 3: 実機で確かめる**（出先の回線か、DNS の書き換えを外した状態で。利用者の Google ログインが要る）

```bash
cargo build -p spindle-agent --release
./target/release/spindle-agent status
./target/release/spindle-agent sync          # → 「cloudflared access login https://musics.akashisn.info でログインしてから…」で止まる
cloudflared access login https://musics.akashisn.info
./target/release/spindle-agent sync          # → 差分が表示される（y/N で N を選んで終える）
```

Expected: 1 回目はログインの案内で止まり、ログイン後は差分の表示まで進む

- [ ] **Step 4: コミット**

```bash
git add agent/README.md docs/spec/07-pipeline/11-device-delivery.md docs/decisions/D-119.md docs/decisions/README.md docs/development/2026-12-08-mac-rip-design.md
git commit -m "エージェントの Cloudflare Access 対応を文書にする"
```
