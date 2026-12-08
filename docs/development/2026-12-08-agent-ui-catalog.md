# エージェントのローカル画面の土台と目録 Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** `spindle-agent ui` で Mac のブラウザにローカル画面を開き、サーバから写したライブラリの目録（曲目情報と小さな
ジャケット）をオフラインでも検索・閲覧できるようにする。後の計画（Mac での取り込み・送信）はこの画面に足していく。

**Architecture:** サーバに `GET /api/agent/catalog`（Bearer、ETag で変わらなければ 304）と `GET /api/agent/artwork/{hash}`
（縮小画像）を足す。エージェントは axum + tokio で `127.0.0.1` に待ち受け、`rust-embed` で同梱した SPA（`web/src/local/`、
別ビルド `web/dist-local/`）と、起動ごとのセッション Cookie で守ったローカル API（`/api/local/*`）を出す。目録は
`<state_dir>/catalog.json` と `<state_dir>/thumbs/<hash>.webp` に置き、利用者が「ライブラリを更新」したときだけサーバから取る。

**Tech Stack:** Rust（axum・tokio・rust-embed を agent に足す）、React + Vite（PC 版・スマホ版と別の入口と出力）

**Spec:** `docs/development/2026-12-08-mac-rip-design.md`（§1「Mac 側の起動と画面」、§4「目録」）。計画の分け方は同設計の計画 3。
計画 1（`docs/development/2026-12-08-agent-cf-access.md`）の `HttpServer::with_access` / `access::login_stop` を前提にする。

## Global Constraints

- 待ち受けは loopback（`127.0.0.1`）だけ。静的な入口（SPA のファイル）を除く**すべての** `/api/local/*` は起動ごとのセッション Cookie を求める
- **Host の許可リスト**: `127.0.0.1:<port>` と `localhost:<port>` 以外の Host は 403（DNS rebinding 対策。CSRF とは別に必ず行う）
- 変更の要求（POST/PUT/PATCH/DELETE）は CSRF をサーバと同じ規則で検査する: `Origin` があれば自分の origin と完全一致、
  無ければ `Sec-Fetch-Site` が `same-origin` か `none`、どちらも無ければ拒否。Host を CSRF の代わりに使わない（CLAUDE.md）
- CORS のヘッダは出さない。全応答に `Referrer-Policy: no-referrer`
- Cookie: 名前 `spindle_agent_<port>`、`HttpOnly; SameSite=Strict; Path=/`（`Secure` は http の localhost なので付けない）
- 目録の取得は利用者の操作（「ライブラリを更新」）でだけ行う。自動では取らない（弱い回線を勝手に使わない）
- Mac の画面は**一目でサーバと見分けがつく**: 見出しの帯の色をサーバの画面と別にし、常に「Mac（ローカル）」と出す。目録の画面には
  「ライブラリ　サーバの写し（<取得日時> 時点）」を常に出す
- PC 版（`web/src/components` などと `web/dist/` の出力）を変えない。`web/scripts/pc-dist-hash.sh` の値が変更前後で同じ（D-115 の方式）
- 論理削除済み（`missing_since IS NOT NULL`）のアルバム・トラックは目録に出さない
- 非テストコードで `unwrap()` / `expect()` / `panic!()` を使わない。外部プロセス（`open`、`cloudflared`）はタイムアウトと終了コード検査を伴う
- ユーザ向け文字列は日本語
- 通る条件: `cargo fmt --check`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo test --workspace`、
  `cargo clippy -p spindle-agent --features fake --all-targets -- -D warnings`、`cargo test -p spindle-agent --features fake`、
  `cd web && npx vitest run && npm run lint && npm run build`

## 判断（この計画で決める。次の番号の `docs/decisions/D-NNN.md` に記録する）

- **品番・JAN のアルバム単位の値**: 専用の列は無く、トラックのタグ（`track_tags` の `CATALOGNUMBER` / `BARCODE`）にしかない。
  目録ではアルバムの active なトラックの値の**重複を除いた一覧**（`Vec<String>`、昇順）を出す。1 つに決めない（盤ごとに違う複数枚組がある）
- **差分の取り方**: 永続する版の番号が無いので、目録の本文の sha256 を ETag にし、`If-None-Match` が一致すれば 304。変わったときは全体を
  送る（数千曲で数 MB。gzip されればさらに小さい）。行単位の差分は作らない（YAGNI）
- **縮小画像**: 256px の webp を内容のハッシュで Mac に置き、「ライブラリを更新」のときに**手元に無いハッシュだけ**取る
- **ローカルの HTTP サーバ**: axum + tokio（サーバと同じ。計画 2 の判断「agent に tokio を入れる」と同じ前提）

## Review Focus

1. 別のサイト（ブラウザの別タブ）から `localhost` への POST・GET が通る → Task 3 の `foreign_origin_post_is_rejected` と `api_requires_session_cookie`
2. DNS rebinding（Host が `evil.example:<port>`）で読める → Task 3 の `unknown_host_is_rejected`
3. 出先で「ライブラリを更新」したら Access に弾かれる → ローカル API が `409 { error: "access_login", app }` を返し、画面がログインのボタンを出す（Task 4 の `refresh_reports_access_login`）
4. 取得の途中で切れた・壊れた応答で手元の目録が壊れる → 書き込みは tmp + rename、失敗したら前の目録のまま（Task 4 の `failed_refresh_keeps_previous_catalog`）
5. 品番の表記ゆれ（全角・小文字・ハイフン）で検索に当たらない → 画面の検索は NFKC + casefold で比べ、品番は英数字以外を無視して比べる（Task 5 の `filterCatalog` のテスト）

---

### Task 1: ワイヤ型とサーバの目録 API

**Files:**
- Modify: `agent-proto/src/lib.rs`（型を足す）
- Create: `src/db/catalog.rs`（目録の問い合わせ）、Modify: `src/db/mod.rs`
- Modify: `src/api/agent.rs`（`/catalog` と `/artwork/{hash}` の経路とハンドラ）
- Test: `tests/agent_api.rs`

**Interfaces:**
- Produces（agent-proto）:

```rust
pub struct CatalogResponse { pub generated_at: i64, pub albums: Vec<CatalogAlbum> }
pub struct CatalogAlbum {
    pub id: i64,
    pub category: String,
    pub albumartist: String,
    pub album: String,
    pub date: Option<String>,
    pub catalog_numbers: Vec<String>,
    pub barcodes: Vec<String>,
    /// 画像の sha256（16 進）。無ければ None
    pub artwork: Option<String>,
    pub tracks: Vec<CatalogTrack>,
}
pub struct CatalogTrack { pub disc_no: Option<i64>, pub track_no: Option<i64>, pub title: String, pub artist: String, pub duration_ms: Option<i64> }
```

- `src/db/catalog.rs`: `pub fn catalog(conn: &Connection) -> Result<Vec<CatalogAlbum>>`。`albums` と `tracks` を `missing_since IS NULL` で絞り、
  `categories.name`、`artwork.sha256`（hex）、`track_tags` の `CATALOGNUMBER` / `BARCODE` を集める。並びはカテゴリの `sort_key`、
  アルバムアーティスト、アルバム、ディスク番号、トラック番号。値は必ずバインドパラメータ（CLAUDE.md）
- ハンドラ: `async fn catalog(State<AppState>, Extension<AgentDevice>, headers) -> Result<Response, ApiError>`。本文を作って sha256 を ETag
  （`"<hex>"`）にし、`If-None-Match` が一致すれば 304（本文なし）。`async fn artwork(State<AppState>, Extension<AgentDevice>, Path<String>)`:
  `ArtworkStore::thumb_path(&hash, 256)` があればそれを、無ければ 404（原画像は返さない。容量を抑える）。hash は 64 桁の 16 進以外 400

- [ ] **Step 1: 失敗するテストを書く**（`tests/agent_api.rs`。`App::new()`、`create_iphone`、`pair`、`seed_track`、`agent_call` を使う）

```rust
#[tokio::test]
async fn catalog_lists_active_albums_with_catalog_numbers() {
    // 同じアルバムに 2 曲（CATALOGNUMBER "VICL-1" と "VICL-2"、BARCODE "4988"）、別のアルバムを 1 枚 missing_since にする
    // → 200。albums は 1 件。catalog_numbers == ["VICL-1","VICL-2"]、barcodes == ["4988"]、tracks は 2 件で track_no 順
}
#[tokio::test]
async fn catalog_is_304_when_etag_matches() {
    // 1 回目の ETag を If-None-Match に付けて 2 回目 → 304、本文は空。曲を足して 3 回目 → 200 で ETag が変わる
}
#[tokio::test]
async fn catalog_requires_bearer() { /* トークン無し → 401 */ }
#[tokio::test]
async fn agent_artwork_serves_only_thumbnails() {
    // サムネイルのある hash → 200 image/webp。サムネイルの無い hash → 404。"zz" → 400。トークン無し → 401
}
```

- [ ] **Step 2: 失敗を確かめる**

Run: `cargo test --test agent_api catalog`
Expected: FAIL（404 か型が無い）

- [ ] **Step 3: 型・問い合わせ・ハンドラを実装し、`router` に `.route("/catalog", get(catalog)).route("/artwork/{hash}", get(artwork))` を足す**
- [ ] **Step 4: 通ることを確かめる**

Run: `cargo test --test agent_api && cargo clippy --workspace --all-targets -- -D warnings`
Expected: PASS

- [ ] **Step 5: コミット**: `git commit -m "エージェント向けにライブラリの目録と縮小画像の API を足す"`

### Task 2: エージェントのクライアントと目録の置き場

**Files:**
- Modify: `agent/src/server.rs`（`Server` trait に 2 つ足し、`HttpServer` と `server/fake.rs` に実装）
- Create: `agent/src/catalog.rs`（置き場と更新）
- Modify: `agent/src/lib.rs`
- Test: `agent/tests/catalog.rs`

**Interfaces:**
- `Server` に足す:
  - `fn catalog(&self, etag: Option<&str>) -> Result<CatalogFetch>`、`pub enum CatalogFetch { NotModified, Fresh { etag: String, body: CatalogResponse } }`
  - `fn artwork(&self, hash: &str, out: &mut dyn Write) -> Result<bool>`（404 なら `false`）
- `agent/src/catalog.rs`:

```rust
pub struct CatalogStore { dir: PathBuf }               // <state_dir>
pub struct StoredCatalog { pub fetched_at: i64, pub etag: String, pub catalog: CatalogResponse }
impl CatalogStore {
    pub fn new(state_dir: &Path) -> Self;
    pub fn load(&self) -> Result<Option<StoredCatalog>>;           // catalog.json。無ければ None
    pub fn thumb_path(&self, hash: &str) -> Option<PathBuf>;       // 64 桁 16 進でなければ None。thumbs/<hash>.webp
}
pub struct RefreshSummary { pub changed: bool, pub albums: usize, pub thumbs_fetched: usize }
pub fn refresh(store: &CatalogStore, server: &dyn Server, now: i64) -> Result<RefreshSummary>;
```

  `refresh`: 保存済みの etag で `catalog` → `NotModified` なら `fetched_at` だけ更新。`Fresh` なら `state::write_durable` で `catalog.json` を
  書き換え、目録が参照する画像のうち `thumbs/` に無いものだけ `artwork` で取る（`.tmp` に書いて rename）。画像の取得の失敗は数えて
  続ける（目録の更新は成功扱い）。目録の取得自体の失敗は前の `catalog.json` を残して `Err`

- [ ] **Step 1: 失敗するテストを書く**（偽のサーバ `server/fake.rs` に目録と画像を持たせる）

```rust
#[test] fn refresh_saves_catalog_and_fetches_missing_thumbs() { /* 画像 2 枚 → thumbs_fetched == 2、もう一度 refresh（NotModified）→ changed == false、thumbs_fetched == 0 */ }
#[test] fn refresh_fetches_only_new_thumbs_after_change() { /* 画像を 1 枚足して Fresh → thumbs_fetched == 1 */ }
#[test] fn failed_refresh_keeps_previous_catalog() { /* 偽のサーバが Err → Err、load() は前の目録のまま */ }
#[test] fn thumb_path_rejects_non_hex() { /* "../x" や 63 桁 → None */ }
```

- [ ] **Step 2: 失敗を確かめる**: `cargo test -p spindle-agent --features fake --test catalog` → FAIL
- [ ] **Step 3: 実装する**（`HttpServer::catalog` は `send` を通すので計画 1 の Access の扱いがそのまま効く）
- [ ] **Step 4: 通ることを確かめる**: `cargo test -p spindle-agent --features fake` → PASS
- [ ] **Step 5: コミット**: `git commit -m "エージェントに目録の取得と置き場を足す"`

### Task 3: `spindle-agent ui` とローカル HTTP の安全

**Files:**
- Modify: `agent/Cargo.toml`（`axum`、`tokio`（`rt-multi-thread`, `macros`, `net`）、`rust-embed`、`mime_guess` を `cargo add`。dev に `tower`（`util`））
- Create: `agent/src/ui/mod.rs`（起動）、`agent/src/ui/guard.rs`（Host・セッション・CSRF）、`agent/src/ui/assets.rs`（同梱）
- Modify: `agent/src/main.rs`（`USAGE` と `parse` に `ui [--port <N>] [--no-open]`、`Command::Ui { port: Option<u16>, open: bool }`）
- Test: `agent/tests/ui.rs`

**Interfaces:**
- `pub struct UiState { pub port: u16, pub session: String /* 32 バイトの乱数の hex */, pub paths: Paths, pub catalog: CatalogStore, pub refresh_lock: tokio::sync::Mutex<()> }`
- `pub fn router(state: Arc<UiState>) -> axum::Router`（テストは `tower::ServiceExt::oneshot` で叩く）
- `pub fn run_ui(paths: &Paths, port: Option<u16>, open: bool) -> Result<()>`: `<state_dir>/ui.lock` を `rustix::fs::flock` で取り（取れなければ
  `Error::Stop("spindle-agent ui は既に起動しています")`）、`127.0.0.1:<port or 0>` に bind、`http://127.0.0.1:<port>/?k=<session>` を `open` で開く
  （`--no-open` なら標準出力に URL を出す）。tokio のランタイムは `run_ui` の中だけで作る（`sync` などの既存のコマンドは同期のまま）
- 入口: `GET /?k=<session>` → 一致すれば Cookie を付けて `302 Location: /`（URL から乱数を消す）。不一致は 403
- `guard`（`/api/local/*` すべてに掛ける）: ① Host が `127.0.0.1:<port>` / `localhost:<port>` 以外 → 403 `host` ② Cookie が無い・違う（定数時間比較）
  → 401 `session` ③ 変更の要求は CSRF（Global Constraints の規則）→ 403 `csrf`。静的ファイルも ① の Host 検査は掛ける
- 全応答に `Referrer-Policy: no-referrer`、`X-Content-Type-Options: nosniff`、`Cache-Control: no-store`（API）

- [ ] **Step 1: 失敗するテストを書く**

```rust
#[tokio::test] async fn launch_url_sets_cookie_and_redirects() { /* GET /?k=<正> → 302 Location "/"、Set-Cookie に "spindle_agent_<port>=" と HttpOnly と SameSite=Strict */ }
#[tokio::test] async fn launch_url_with_wrong_key_is_forbidden() { /* → 403、Set-Cookie なし */ }
#[tokio::test] async fn api_requires_session_cookie() { /* GET /api/local/status を Cookie なし → 401、正しい Cookie → 200 */ }
#[tokio::test] async fn unknown_host_is_rejected() { /* Host: evil.example:<port> + 正しい Cookie → 403 */ }
#[tokio::test] async fn foreign_origin_post_is_rejected() { /* POST /api/local/catalog/refresh、Origin: https://evil.example → 403 csrf。Origin も Sec-Fetch-Site も無し → 403 */ }
#[tokio::test] async fn same_origin_post_passes_guard() { /* Origin: http://127.0.0.1:<port> → guard を通る（偽のサーバで 200） */ }
#[tokio::test] async fn responses_have_no_cors_and_no_referrer() { /* Access-Control-Allow-Origin が無い、Referrer-Policy: no-referrer */ }
```

- [ ] **Step 2: 失敗を確かめる**: `cargo test -p spindle-agent --features fake --test ui` → FAIL
- [ ] **Step 3: 実装する**（`/api/local/status` はこの Task で: `{ server_url, device_name, catalog_fetched_at, tools: { cloudflared: bool } }`）
- [ ] **Step 4: 通ることを確かめる**: `cargo test -p spindle-agent --features fake && cargo clippy -p spindle-agent --features fake --all-targets -- -D warnings` → PASS
- [ ] **Step 5: コミット**: `git commit -m "spindle-agent ui でローカル画面を開けるようにする"`

### Task 4: ローカル API（目録・縮小画像・更新・Access のログイン）

**Files:**
- Create: `agent/src/ui/api.rs`
- Modify: `agent/src/access.rs`（ログインの起動を足す）
- Test: `agent/tests/ui.rs`

**Interfaces:**
- `GET /api/local/catalog` → `{ fetched_at: i64 | null, albums: CatalogAlbum[] }`（手元に無ければ `fetched_at: null, albums: []`）
- `GET /api/local/artwork/{hash}` → `thumbs/<hash>.webp`（`image/webp`）か 404
- `POST /api/local/catalog/refresh` → `200 RefreshSummary`。`refresh_lock` で同時に 1 本（取れなければ 409 `busy`）。`catalog::refresh` は
  `spawn_blocking` で回す。`Error::Stop` のうち Access のログインが要るもの → `409 { error: "access_login", app }`
  （判定は計画 1 で足した `Error::AccessLogin { app }` の変種で行う）
- `POST /api/local/access/login` → `access::login(app)` を `spawn_blocking`。`pub fn login(program: &Path, app: &str, timeout: Duration) -> Result<()>`
  は `cloudflared access login <app>` を起動して終わりを待つ（タイムアウト 5 分、終了コード検査、stderr を出す）。成功したら 200
- `HttpServer` は `paired_server` 相当で作る（計画 1 の `Cloudflared::from_env()` が既定で付く）。ペアしていなければ `409 { error: "not_paired" }`

- [ ] **Step 1: 失敗するテストを書く**

```rust
#[tokio::test] async fn catalog_is_empty_before_first_refresh() { /* fetched_at null, albums [] */ }
#[tokio::test] async fn refresh_then_catalog_and_artwork_are_served() { /* 偽のサーバで refresh → catalog に 1 件、artwork/<hash> が 200 image/webp */ }
#[tokio::test] async fn refresh_reports_access_login() { /* 偽のサーバが Error::AccessLogin { app } → 409 {"error":"access_login","app":…} */ }
#[tokio::test] async fn concurrent_refresh_is_busy() { /* refresh_lock を握った状態で POST → 409 busy */ }
#[tokio::test] async fn artwork_rejects_traversal() { /* /api/local/artwork/..%2Fcatalog.json → 404 */ }
```

  （ローカル API が偽のサーバを使えるよう、`UiState` に `server_factory: Box<dyn Fn() -> Result<Box<dyn Server>> + Send + Sync>` を持たせ、テストは偽を返す）

- [ ] **Step 2: 失敗を確かめる**: `cargo test -p spindle-agent --features fake --test ui` → FAIL
- [ ] **Step 3: 実装する**
- [ ] **Step 4: 通ることを確かめる**: `cargo test -p spindle-agent --features fake` → PASS
- [ ] **Step 5: コミット**: `git commit -m "ローカル画面の目録・更新・Access のログインの API を足す"`

### Task 5: ローカル画面（SPA）と同梱・CI

**Files:**
- Create: `web/local/index.html`、`web/local/entry.ts`、`web/vite.local.config.ts`（`root: 'local'`、`base: '/'`、`outDir: '../dist-local'`、`emptyOutDir: true`）
- Create: `web/src/local/main.tsx`、`App.tsx`、`api.ts`、`CatalogView.tsx`、`AlbumDetail.tsx`、`local.css`、`lib/filterCatalog.ts`
- Modify: `web/package.json`（`build` の末尾に `&& vite build --config vite.local.config.ts`、`dev:local` を足す）
- Modify: `agent/src/ui/assets.rs`（`#[derive(Embed)] #[folder = "../web/dist-local/"]`）
- Modify: `.github/workflows/ci.yml`（`web` ジョブで `web/dist-local` も artifact にし、`agent-macos` に `needs: [web]` と artifact の取得を足してから build）
- Test: `web/src/local/lib/filterCatalog.test.ts`

**Interfaces:**
- `export function filterCatalog(albums: CatalogAlbum[], query: string): CatalogAlbum[]`: 空白で区切った語がすべて当たるアルバム。
  比べる対象はアルバムアーティスト・アルバム・各トラックのタイトルとアーティスト・品番・JAN。比べ方は NFKC + 小文字。品番と JAN は
  両側から英数字以外を除いてから比べる
- 画面は設計書「画面（利用者とモックアップで決めた）」の **3 列の作業台**の骨組みを作る。この計画で中身を入れるのは右の列だけ:
  - 上の帯: 琥珀色（`#b45309`。色の値は `local.css` に持ち、PC 版の CSS を import しない）に「Mac（ローカル）」「サーバではありません」
  - 左の列「取り込んだ盤」と真ん中の列: 枠だけ置き、「まだ取り込んだ盤はありません」と出す（中身は計画 4・5）
  - 右の列「ライブラリ」: 見出し「ライブラリ　サーバの写し（<取得日時> 時点）」（未取得なら「まだ取得していません」）、検索欄、
    「ライブラリを更新」（409 `access_login` なら「Cloudflare へのログインが必要です」の小窓と「Cloudflare にログイン」ボタン →
    `/api/local/access/login` → 終わったら更新をやり直す）、アルバムの一覧（縮小画像・アルバム・アーティスト・年・品番）と、押すと
    曲目を出す詳細。**畳める**: 起動時は開いた状態、開閉は `localStorage` に覚える。畳むと右端に細い「ライブラリ」の帯が残る
  - 画面の文言では「目録」と言わず「ライブラリ」と言う（API・型の名前は catalog のまま）
  - 再生はしない。`api.ts` は `web/src/api/client.ts` を import してよいが PC の components は import しない

- [ ] **Step 1: 失敗するテストを書く**

```ts
test('全角・大文字の品番でも当たる', () => {
  expect(filterCatalog([album({ catalog_numbers: ['VICL-12345'] })], 'ｖｉｃｌ１２３４５')).toHaveLength(1)
})
test('複数語はすべて当たるものだけ', () => {
  const a = album({ albumartist: 'Aimer', album: 'Walpurgis' }); const b = album({ albumartist: 'Aimer', album: 'Dawn' })
  expect(filterCatalog([a, b], 'aimer dawn')).toEqual([b])
})
test('曲名でも当たる', () => { /* tracks に title 'Ref:rain' → 'ref:rain' で 1 件 */ })
test('空の検索は全件', () => { /* 2 件 → 2 件 */ })
```

- [ ] **Step 2: 失敗を確かめる**: `cd web && npx vitest run src/local` → FAIL
- [ ] **Step 3: 実装する**
- [ ] **Step 4: 確かめる**

Run: `cd web && bash scripts/pc-dist-hash.sh > /tmp/before.txt`（このタスクの変更前に取っておく）→ 変更後 `npm run build && bash scripts/pc-dist-hash.sh | diff /tmp/before.txt -`
Expected: 差分なし（PC 版の出力が変わらない）。`npx vitest run && npm run lint` が PASS、`web/dist-local/index.html` ができる

Run: `cargo build -p spindle-agent --release && ./target/release/spindle-agent ui`
Expected: ブラウザが開き、「Mac（ローカル）」の帯と、まだ取得していないライブラリが出る。「ライブラリを更新」でアルバムが入り、検索で絞れる。ライブラリを畳んで開き直しても状態が残る（家の LAN で確かめる）

- [ ] **Step 5: 文書**: `agent/README.md` に `spindle-agent ui` の節、`docs/spec/` の該当章（§9 HTTP API に `/api/agent/catalog`・`/api/agent/artwork/{hash}`、
  §7.11 の iPhone（Mac）の節にローカル画面）、判断（品番の集約・ETag・縮小画像・axum）を次の番号の `docs/decisions/D-NNN.md` に
- [ ] **Step 6: コミット**: `git commit -m "Mac のローカル画面で目録を検索・閲覧できるようにする"`
