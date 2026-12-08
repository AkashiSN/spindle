# 計画 5: Mac の取り込みの送信とサーバの受け口 Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Mac のステージングに溜まった盤を、利用者が選んで「選んだものを送信」を押したときだけ、1 枚ずつ・途切れても続きから、LAN でも Cloudflare Access の向こうでもサーバへ送り、サーバでは全部デコードして照合してから、サーバで吸った盤と同じ形の「CD 由来の取り込み」として Inbox に入れる。Mac で直した下書きはその件の下書きとして最初から入り、承認前なら送り直せ、サーバで人が直した後は上書きしない。Mac の画面は盤ごとにサーバでの状態（受信中／Inbox で承認待ち／Library に配置済み／破棄）を出す。

**この計画に入れないもの（計画 6）:** 配置後の Mac のステージングの削除、「Mac からも消す」（論理削除 + 7 日）、Library に残る配置の証跡の記録。この計画の状態の問い合わせは画面に出すためだけのもので、**Mac のファイルは何も消さない**。

**Architecture:** サーバは `/api/agent/rips/...`（Bearer。既存の `agent::guard` は `transport = 'agent'`（iPhone（Mac 経由））の端末のトークンしか通さない）を足す。状態の正は Inbox 直下の隠しディレクトリ `.spindle-macrip-<rip_id>/` の受信記録 `rip.json`（ファイル）で、DB に表を作らない（不変条件 1。アップロード D-116 と同じ考え方）。チャンクは `.part` の実際の大きさが正（アップロードと同じ）。ファイルが揃うたびに sha256 と全デコード（PCM の MD5・サンプル数・形式・TOC の長さ）で照合し、全部が通ったら世代のディレクトリでタグとサイドカーを書いてから `CD/…` へ 1 回の rename で公開し、`inbox` ジョブを投入する。Mac の下書きはサイドカーの `mac` に版つきで持ち、提案を作るときに重ねる。承認画面の承認はその版を確かめる。agent は送信の待ち行列（1 枚ずつ）と、盤ごとの送信の状態（`disc.json` の `send`）を持ち、画面に進み具合・速度・残り時間・失敗の理由と次の操作を出す。

**Tech Stack:** Rust（本体・`spindle-cd`・`spindle-agent`）、axum、rusqlite（既存の `Db::read` / `Db::transaction`）、symphonia（本体の `decode_s16`）、`sha2`、reqwest blocking（agent の既存の `HttpServer`）、React + TypeScript、vitest。

**Spec:** `docs/development/2026-12-08-mac-rip-design.md`（「利用者が決めたこと」「画面」の送信、§3 下書き、§5 送信、§6 の状態の問い合わせ、「設計者の判断で決めたこと」）。前提: 計画 4（仕様は [§7.11](../spec/07-pipeline/11-device-delivery.md)（`docs/spec/07-pipeline/11-device-delivery.md`）「Mac での CD 取り込み」、判断は [D-123](../decisions/D-123.md)（`docs/decisions/D-123.md`）。`StagingStore` / `DiscRecord` / `DraftFile` / `RipSidecar` / `RipEntry` / `RipOrigin` / `track_file_names` / `EventBus`）、[D-116](../decisions/D-116.md)、[D-119](../decisions/D-119.md)、[D-121](../decisions/D-121.md)。この計画が作る判断の記録は **D-124**（送信と受け口）と **D-125**（実効の下書きと版）。

## 利用者に確認したいこと

設計者の判断（利用者の確認待ち）のうち、この計画で採ったもの:

1. **Mac の下書きのサーバ側の置き場はサイドカー**（`spindle-inbox.json` の `mac`）。提案を作るときに重ね、DB の保存済みの下書き（承認で入る `inbox_items.draft`）があればそちらが勝つ。送り直しの 409 は版とハッシュで判定し、下書きのトラックは `NN.flac` で結びつける
2. **届いた FLAC は送信のマニフェストの期待値（トラックごとの PCM の MD5・サンプル数）に対して全部デコードして照合する**
3. **rip を送れるトークンは Mac 経由の端末の pair で得たものに限る**。既存の `agent::guard` が `transport = 'agent'` の端末しか通さないので、それで満たす（追加の検査は置かない）
4. **「Library に配置済み」の判定は Inbox の行に頼らない**。この計画では「受信記録の公開先 → Inbox の行 → 無ければ Library の active なトラックの `audio_md5` が全トラック分あるか」で出し、どれでも決まらなければ（DB の作り直し前など）「サーバで確かめられません」と出す（破棄とはみなさない）。表示のためだけで、何も消さない。消す判断に使う確かな証跡は計画 6 で作る

設計が触れていない・計画で決めた、利用者に見える振る舞い:

5. **サーバの承認画面にも 1 つだけ変化が入る**: 承認画面を開いている間に Mac から下書きが届いたら、承認は 409 で止まり「Mac から新しい下書きが届きました。画面を読み込み直してから承認してください」と出る（設計 §3 の「承認画面の保存も版を見る」を満たすため。設計の「Mac で取り込み」の表示のほかは変えない、の例外）
6. **公開先の名前がぶつかったら ` (2)`〜` (9)` を付ける**（同じ盤をサーバでも吸った・破棄待ちの前の世代が残っている、など）
7. **送った後の下書きの修正は「下書きを送り直す」を押したときに送る**（自動では送らない。出先で不意に Cloudflare のログインを求めないため）
8. **送った後は MusicBrainz の候補を選び直せない**（トラックの MusicBrainz ID は最初の送信でタグに入り、承認画面でも直せない鍵のため。文字の修正だけ）
9. **却下（破棄の要求をしていない）も「サーバで破棄」として扱い、「送り直す」で新しい件を作れる**。前の却下の件はサーバの既存の規則（D-90）のまま残る
10. **サーバの受信記録の保持**: 公開した件が Inbox から消えてから `[gc].retention_days`（既定 7 日）で消す。受信途中のまま `[upload].stale_days`（既定 30 日）動きが無いものは破棄扱いにし、さらに `[gc].retention_days` 後に消す（サーバ側の途中のファイルだけ。Mac の取り込みは残る）。消えた後の問い合わせは「サーバに記録がありません」
11. **1 チャンクは 8 MiB**（32 MiB 以下の範囲で、弱い回線での 1 要求の時間を短くする）。回線の失敗は 1 チャンクにつき 2・5・10 秒おいて 3 回まで自動でやり直し、それでも駄目なら止めて「続きから送る」を出す
12. **画面を開いたときの状態の問い合わせは黙って行う**（Access のログインが要っても小窓を出さず「状態を確かめるにはログインが必要です」とだけ出す）。「状態を更新」ボタンでも問い合わせる

実行前の点検で見つかった、利用者の判断待ち（計画には反映していない。計画のままで進める）:

13. **controller が決定（朝に利用者確認）**: agent は最後に確かめた状態が配置済み・承認済みの盤を「サーバに記録がありません」に下げず、その状態のまま「（サーバの記録は整理済み）」を添えて出し、送り直しを出さない（Task 11・12・13）。元の懸念: 10 の受信記録の GC の後は問い合わせが「サーバに記録がありません」（`can_resend: true`）になるので、計画 6 で Mac のステージングが消えるまでの間、Library に配置済みの盤にも「送り直す」が出る（押すと同じ盤がもう一度 Inbox に入る）。代案: agent は前回の状態が配置済み・承認済みなら「記録がありません」に下げない／配置済みの世代の受信記録は消さない
14. **controller が決定（朝に利用者確認）**: 設計 §5 の「全部を送る」は、モックアップの決定どおりボタンは「選んだものを送信」だけにし、未送信の節の見出しに「すべて選ぶ」のチェックを置く（全部を送るのは 2 回の操作。Task 13）

## Global Constraints

- CLAUDE.md の規約（計画 4 と同じ）: `unwrap` / `expect` / `panic!` を非テストで使わない。外部プロセスはタイムアウト・終了コード・stderr。ファイルは root の dirfd から（本体は `RootDir` の `open_*` / `rename_noreplace` / `create_dir_all`）。`String` で結合しない。時刻は epoch 秒。ユーザ向けの文は日本語
- 不変条件 1: 受信の状態の正は `.spindle-macrip-<rip_id>/rip.json` と `.part` の実際の大きさ。DB を消しても、受信記録と Inbox のファイルから分かること（受信中・照合・公開先・Inbox にある・却下を記録済み）は同じ答えを返す。DB が無いと分からないこと（Library に配置済みか）は「確かめられません」（`Unconfirmed`）と答え、破棄と取り違えない（再送の状態機械は `Unconfirmed` で新しい世代を作らない）。「配置済み」の判定は合意済みの簡易な表示用（Library の active な `audio_md5`）で、消す判断には使わない。DB のスキーマは変えない（`db/migrations` は触らない）
- 不変条件 5: ファイルを排他ロックしない。直列化はプロセス内の鍵（rip_id ごと）と DB の単一の書き込みコネクション
- 不変条件 6 / 冪等: begin・チャンク・公開・下書きの更新は、同じ要求の再送で同じ結果になること。共通層は冪等でない要求を無条件に再実行しない（D-119）
- 禁止事項: Mac のファイルを消さない（この計画の agent のコードは staging のファイルを unlink しない）。サーバは受信記録のディレクトリの中の自分のファイル以外を消さない（公開済みの件・Library に触らない）
- 生 SQL を組み立てない（`audio_md5 IN (…)` もバインドパラメータの個数を作って渡す）
- 受信の検証（設計 §5）: ヘッダの比較だけで済ませない。sha256（転送の破損）と、全デコードした PCM の MD5・サンプル数・44.1kHz / 16bit / 2ch・TOC のトラック長（音声の同一性）を両方見る
- 送信は必ず利用者の操作から始める。1 枚ずつ順に送る。送信中も取り込みと編集は続けられる。取り込み中・送信中はスリープを抑止（計画 4 の `sleep::hold`）
- Cloudflare Access（D-119）: `cf-access-token` は pair した https の origin にだけ付け、ログ・画面に出さない。リダイレクトは追わない。チャンクの途中で切れたら受け取り済みの位置を問い合わせてから続ける
- 画面の文言（設計で固定）: 「選んだものを送信」「Cloudflare へのログインが必要です」「Cloudflare にログイン」「送信を止める」「続きから送る」「ログインして続ける」「送り直す」「サーバで編集済み」、サーバの Inbox の「Mac で取り込み（<ホスト名> / <ドライブ>）」
- 本文の上限: チャンクの経路だけ `DefaultBodyLimit::max(40 << 20)`（サーバの既存のアップロードと同じ `upload::CHUNK_LIMIT`）。サーバは 1 チャンク 32 MiB を超えたら 413
- 検証: macOS で `cargo clippy -p spindle-cd -p spindle-agent --all-targets --features spindle-agent/fake,spindle-cd/fake -- -D warnings`、`cargo test -p spindle-cd --features fake`、`cargo test -p spindle-agent --features fake`、`cd web && npx vitest run && npm run lint && npm run build`。本体は Linux の Docker で `cargo clippy --workspace --all-targets -- -D warnings` と該当の `cargo test --test …`（コントローラが実行）。`flac` が要る試験は `require_flac!` で skip
- コミットは `git -c commit.gpgsign=false commit`。`https://claude.ai/` の URL を書かない

## Review Focus

1. 公開の rename の後で応答が失われ、Mac が同じ id・同じ中身で送り直す → Inbox に 2 件できず、既存の件を返す（Task 4 `publish_retry_after_crash_returns_existing`、Task 2 `begin_same_content_after_publish_returns_existing`）
2. チャンクの途中で回線が切れる・同じチャンクが二重に届く → サーバの `.part` の大きさが正で、agent はサーバの返す位置から続け、バイトが重複も欠落もしない（Task 3 `chunk_offset_mismatch_reports_received`、Task 11 `resume_after_cut_continues_from_server_offset`）
3. 転送中に壊れた・違う音声のファイル、照合の途中の停止・遅い照合・失敗の戻しの途中の停止 → 公開されず、状態に照合の失敗と `received == 0` が出てそのファイルだけ 0 から送り直せる。止まった照合・戻しは触れたときに進め、要求は 100 秒を待たない（Task 3 `corrupt_file_is_rejected_before_publish`・`crash_after_rename_before_state_is_reverified`・`crash_during_failure_reset_recovers_to_failed`・`slow_verification_does_not_block_the_request`、Task 14 の照合失敗からの送り直し）
4. 下書きの行き違い: サーバで承認した後の Mac の送り直し・古い承認画面での承認（一覧が取り直されても編集の基点の版で承認する）・公開の応答が失われた後の Mac の編集 → どれも上書きせず、届いていない編集は未送信のまま（Task 7 `mac_draft_after_server_edit_is_conflict`・`approve_with_stale_draft_rev_is_conflict`、Task 9 `held_rev_is_not_advanced_by_refresh_while_editing`、Task 11 `lost_publish_response_keeps_later_edit_dirty`）
5. 送っている途中で Access のログインが切れる → その盤で止まって「ログインして続ける」、後ろの盤は待ち行列に残り、ログインの後は続きから進む（Task 11 `access_expiry_mid_send_pauses_queue`）

加えて、どのレビュー点にも共通の前提として: 別の端末のトークンでは既知の rip_id のファイル・下書きに触れない（Task 6 `other_device_cannot_touch_any_route`）、DB の作り直し前の件を「破棄」と取り違えて新しい世代を作らず、逆に却下を記録した件は DB を失っても・走査で行が作り直されても「破棄」のまま（Task 2 `resend_when_unconfirmed_is_uncertain`、Task 5 `status_survives_db_loss`・`rejected_dir_kept_survives_db_loss_before_and_after_scan`）

---

### Task 1: 送信の型（`spindle-cd::sendproto`）

**Files:**
- Create: `spindle-cd/src/sendproto.rs`
- Modify: `spindle-cd/src/lib.rs`、`spindle-cd/Cargo.toml`（`cargo add -p spindle-cd sha2`）
- Test: `spindle-cd/src/sendproto.rs` の tests

**Interfaces:**
- Produces（serde は snake_case。サーバと agent が同じ型を使う。agent の `DiscRecord`・`DiscSummary` が `PartialEq, Eq` を derive するので、どの型も `Debug, Clone, PartialEq, Eq, Serialize, Deserialize` を derive し、f64 を持たない）:
  - `pub const SERVER_CHUNK_MAX: usize = 32 << 20`、`pub const AGENT_CHUNK: usize = 8 << 20`
  - `pub fn is_rip_id(s: &str) -> bool`（32 桁の小文字 16 進）
  - `pub struct ManifestFile { pub name: String, pub size: u64, pub sha256: String, pub pcm_md5: String, pub samples: u64 }`
  - `pub struct RipManifest { pub rip_id: String, pub toc: String, pub content_sha256: String, pub files: Vec<ManifestFile> }`
  - `pub fn content_sha256(toc: &str, files: &[ManifestFile]) -> String`（`toc` + 改行 + ファイルごとに `<name>:<pcm_md5>:<samples>` + 改行 の sha256。sha256・size は含めない: 中身の同一性は音声で決める）
  - `pub struct BeginRequest { pub manifest: RipManifest, #[serde(default)] pub resend: bool }`
  - `pub enum ServerRipState { Receiving, PendingApproval, Approved, Placed, Discarded, Unconfirmed, Unknown }`（`Unconfirmed` = 受信記録はあるが、Inbox から消え Library で確かめられない。`Unknown` = 受信記録が無い）
  - `pub enum FileVerify { Pending, Verifying, Verified, Failed { reason: String } }`
  - `pub struct FileProgress { pub name: String, pub total: u64, pub received: u64, pub verify: FileVerify }`
  - `pub struct InboxRef { pub rel_dir: String, pub item_id: Option<i64>, pub item_state: Option<String>, pub discard_requested_at: Option<i64> }`
  - `pub struct DraftState { pub rev: u64, pub sha256: String, pub server_edited: bool }`（`sha256` はサーバが持っている Mac の下書きのハッシュ。Mac はこれだけを「届いた」とみなす）
  - `pub struct RipStatus { pub rip_id: String, pub state: ServerRipState, pub generation: Option<u32>, pub files: Vec<FileProgress>, pub inbox: Option<InboxRef>, pub draft: Option<DraftState>, pub can_resend: bool, pub seq: u64 }`（`seq` は受信記録の `Receipt.seq`（受信記録が無ければ 0）。agent が古い応答を捨てる順序づけに使う。Task 11 の `status_order`）
  - `pub struct ChunkResponse { pub received: u64, pub complete: bool, pub verify: FileVerify }`
  - `pub struct Companions { pub log: String, pub cue: String, pub toc: String }`（本文）
  - `pub struct PublishRequest { pub generation: u32, pub rip: RipEntry, pub draft: DiscMetadata, pub draft_sha256: String, pub companions: Companions }`（件の category は `draft.category`。別の欄で二重に持たない）
  - `pub struct DraftUpdate { pub base_rev: u64, pub draft: DiscMetadata, pub draft_sha256: String }`、`pub struct DraftUpdated { pub rev: u64 }`
  - `pub struct StatusBatchRequest { pub rip_ids: Vec<String> }`（200 件まで）、`pub struct StatusBatchResponse { pub rips: Vec<RipStatus> }`
  - `pub fn draft_sha256(d: &DiscMetadata) -> String`（`serde_json::to_vec` の sha256。欄の順は構造体で決まる）

- [ ] **Step 1: 失敗するテストを書く** — `content_hash_ignores_sha256_and_size`（sha256・size だけ違う 2 つで同じ値）、`content_hash_changes_with_pcm_md5`、`is_rip_id_accepts_only_32_lower_hex`（`"../x"`・大文字・31 桁は偽）、`rip_status_roundtrips_json`（`"state":"pending_approval"`・`"seq":3`・`"verify":{"failed":{"reason":…}}`）
- [ ] **Step 2: 落ちることを確かめる** — `cargo test -p spindle-cd sendproto`
- [ ] **Step 3: 実装する**
- [ ] **Step 4: 通す**（同じコマンド）
- [ ] **Step 5: コミット** — `git -c commit.gpgsign=false commit -m "spindle-cd: Mac の取り込みの送信の型"`

---

### Task 2: 受信記録と再送の状態機械（サーバ）

**Files:**
- Create: `src/import/macrip/mod.rs`、`src/import/macrip/receipt.rs`、`src/import/macrip/begin.rs`
- Modify: `src/import/mod.rs`（`pub mod macrip;`）
- Test: `src/import/macrip/begin.rs` の tests（状態機械は純粋関数で全部の行を見る）、`tests/macrip_receipt.rs`

**受信記録の形:**

```text
<Inbox>/.spindle-macrip-<rip_id>/
  rip.json          Receipt（正）
  g<N>/             世代 N の受け取り中のファイル（NN.flac.part → 揃ったら NN.flac）。公開でこのディレクトリごと CD/… へ rename
```

**Interfaces:**
- Produces:
  - `pub const RECEIPT_PREFIX: &str = ".spindle-macrip-"`、`pub const RECEIPT_NAME: &str = "rip.json"`
  - `pub struct Receipt { pub version: u32, pub rip_id: String, pub device_uuid: String, pub content_sha256: String, pub created_at: i64, pub updated_at: i64, pub generations: Vec<Generation>, pub gone_at: Option<i64>, #[serde(default)] pub seq: u64 }`（`seq` は `with_receipt` が書くたびに 1 つ上げる単調な版。却下・再開の記録（Task 5）・begin・公開・ファイルの状態の変化のどれでも上がる）
  - `pub enum FileState { Receiving, Complete, Verifying, Verified, Resetting { reason: String }, Failed { reason: String } }`、`pub struct FileRecord { pub name: String, pub state: FileState }`（型はここ `receipt.rs` で定義する。遷移と復旧の規則は Task 3）
  - `pub struct Generation { pub generation: u32, pub created_at: i64, pub updated_at: i64, pub manifest: RipManifest, pub files: Vec<FileRecord>, pub publishing_to: Option<String>, pub published: Option<Published>, pub rejected_at: Option<i64>, pub abandoned_at: Option<i64> }`（`rejected_at` は公開した件がサーバで却下・破棄要求されたことの記録（Task 5）。再開で消す）、`pub struct Published { pub rel_dir: String, pub published_at: i64 }`
  - `#[derive(Clone, Default)] pub struct MacRipLocks`（rip_id ごとの `Arc<Mutex<()>>` の表。`UploadLocks` と同じ作り。std の Mutex なので `spawn_blocking` の中で取る）
  - `pub fn receipt_dir(rip_id: &str) -> Result<RelPath, MacRipError>`（`is_rip_id` を通したものだけ）、`pub fn generation_dir(rip_id: &str, g: u32) -> Result<RelPath, MacRipError>`
  - `pub fn read_receipt(inbox: &RootDir, rip_id: &str) -> Result<Option<Receipt>, MacRipError>`、`pub fn with_receipt<T>(inbox: &RootDir, locks: &MacRipLocks, rip_id: &str, f: impl FnOnce(&mut Option<Receipt>) -> Result<T, MacRipError>) -> Result<T, MacRipError>`（鍵の中で読み、変われば `seq` を 1 上げて tmp + rename + fsync で書く）
  - `pub enum MacRipError`（thiserror。`BadRequest(String)`・`Owner`・`ContentMismatch`・`StillInInbox`・`AlreadyPlaced`・`Generation`・`Offset { received: u64 }`・`TooLarge(String)`・`NoSpace`・`NotComplete`・`Uncertain`・`NotPublished`・`Fs(FsError)`・`Io`・`Json`）。API の写像は Task 6
  - `pub enum Placement { Pending, Approved, Placed, Discarded, Unconfirmed }`（最新の公開済みの世代の今の状態。Task 5 の `published_state` が作る）
  - `pub fn validate_manifest(m: &RipManifest, cfg: &UploadConfig) -> Result<Toc, MacRipError>`（`is_rip_id`、TOC が読める、ファイル数 = 音声トラック数、名前 = `spindle_cd::encode::track_file_names`、`samples[i]` = TOC のトラック長、`content_sha256` を計算し直して一致、1 ファイル ≤ `max_file_bytes`、合計 ≤ `max_upload_bytes`、sha256 / pcm_md5 が 16 進）
  - `pub enum BeginDecision { Create, Resume { generation: u32 }, Existing, NewGeneration { generation: u32 } }`
  - `pub fn decide_begin(existing: Option<&Receipt>, req: &BeginRequest, device_uuid: &str, placement: Option<Placement>) -> Result<BeginDecision, MacRipError>`（純粋関数。`placement` は呼び出し側（Task 3 の `begin`）が**受信記録の鍵の中で**、最新の世代が公開済みのときだけ算出して渡す。鍵の外で算出すると、算出と鍵の間に再開（rejected → pending）が入ったとき古い `Discarded` で新しい世代を作り、Inbox に同じ盤が 2 件できる）

再送の状態機械（`decide_begin`。設計 §5 codex 指摘 5）:

| 受信記録 | 要求 | 結果 |
|---|---|---|
| 無い（初回・受信記録の GC の後） | どれでも | `Create`（世代 1） |
| `device_uuid` が違う | どれでも | `Err(Owner)`（403） |
| `content_sha256` が違う | どれでも | `Err(ContentMismatch)`（409） |
| 最新の世代が受信中（未公開・破棄扱いでない） | どれでも | `Resume` |
| 最新の世代が受信中で破棄扱い（`abandoned_at`） | どれでも | `NewGeneration`（途中のファイルは GC が消す） |
| 公開済み・`Pending` / `Approved` | `resend: false` / `true` | `Existing` / `Err(StillInInbox)` |
| 公開済み・`Placed` | `false` / `true` | `Existing` / `Err(AlreadyPlaced)` |
| 公開済み・`Discarded` | `false` / `true` | `Existing`（`can_resend: true`）/ `NewGeneration` |
| 公開済み・`Unconfirmed` | `false` / `true` | `Existing`（`can_resend: false`）/ `Err(Uncertain)`（409。新しい世代を作らない） |

Inbox の行の 24 時間後の消滅・DB の全損では `placement` が Task 5 の規則で決まるので、同じ表に乗る。破棄待ち（猶予中でファイルがある）は `Discarded`。DB が無く Library で確かめられないものは `Unconfirmed` で、破棄として扱わない。

- [ ] **Step 1: 失敗するテストを書く** — 表の各行に 1 つ（`begin_without_receipt_creates_generation_1`・`begin_from_other_device_is_owner_error`・`begin_with_different_content_is_rejected`・`begin_while_receiving_resumes`・`begin_same_content_after_publish_returns_existing`・`resend_while_pending_is_still_in_inbox`・`resend_after_placed_is_rejected`・`resend_after_discard_starts_new_generation`・`resend_when_unconfirmed_is_uncertain`・`begin_after_abandoned_receiving_starts_new_generation`）と、`validate_manifest_rejects_samples_not_matching_toc`・`validate_manifest_rejects_wrong_content_hash`・`validate_manifest_rejects_names_not_track_file_names`。`tests/macrip_receipt.rs::with_receipt_writes_atomically_and_survives_reread`（書くたびに `seq` が 1 上がり、変えない呼び出しでは上がらない）
- [ ] **Step 2: 落ちることを確かめる** — Linux（Docker）: `cargo test --lib import::macrip` と `cargo test --test macrip_receipt`
- [ ] **Step 3: 実装する**
- [ ] **Step 4: 通す**（同じコマンド）
- [ ] **Step 5: コミット** — `git -c commit.gpgsign=false commit -m "macrip: 受信記録と再送の状態機械"`

---

### Task 3: チャンクの受け取りと、揃ったファイルの全デコード照合（サーバ。照合は裏で進める）

**照合を要求の外へ出す**（計画での判断。全デコードは長い 1 トラックや遅い NAS では Cloudflare の 1 要求 100 秒を超えうる）: 最後のチャンクの要求は「受け取った・照合を待つ」とだけ短く返す。照合は API プロセスの中の照合係（`MacRipVerifier`。同時に 1 つ）が裏で行い、結果を受信記録に書く。Mac は状態の問い合わせで照合の終わりを待つ。照合の状態は受信記録に永続化するので、再起動しても応答が失われても同じ答えになる。

**Files:**
- Create: `src/import/macrip/receive.rs`、`src/import/macrip/verify.rs`、`src/import/macrip/verifier.rs`
- Test: `tests/macrip_receive.rs`
- （照合係を 1 つ作って API と共有し、起動時に `sweep` する `src/main.rs` の配線は Task 6。置き場の `MacRipState` がそこでそろうため）

**ファイルの状態**（`Generation.files` に永続化する）:

```text
Receiving  NN.flac.part がある（大きさは .part が正）
Complete   NN.flac に rename 済みで、照合はまだ（照合係に積む）
Verifying  照合係が処理中（受信記録に書いてから始める）
Verified   照合が通った（公開の条件）
Resetting  照合が通らず、ファイルを戻している途中（reason を持つ）。照合係は ① Resetting を書く → ② NN.flac を NN.flac.part に rename →
           ③ .part を長さ 0 に切り詰めて sync → ④ Failed を書く、の順で進める（①を先に永続化するので、どこで止まっても戻し途中と分かる）
Failed     照合が通らなかった（reason を持つ）。.part は長さ 0 → Mac は 0 から送り直す
遷移: Receiving →(最後の追記)→ Complete →(照合係)→ Verifying → Verified | Resetting → Failed →(offset 0 の PUT)→ Receiving
復旧（触れたとき = チャンク・状態の問い合わせ・公開の検査、と起動時の一巡）:
  .part の大きさ == size で NN.flac が無い（追記の後・rename の前に止まった）→ rename して Complete
  NN.flac があるのに状態が Receiving（rename の後・状態を書く前に止まった）→ Complete
  Complete、または Verifying なのに照合係がそのファイルを処理していない（再起動で失われた）→ 照合係に積み直す
  Resetting（②〜④の途中で止まった）→ NN.flac があれば .part へ rename、.part を長さ 0 に切り詰めて sync、Failed を書く（何度やっても同じ結果）
  Complete / Verifying なのに NN.flac が無い（想定外の配置）→ .part の大きさ == size なら rename して Complete、それ以外は Receiving（.part の実際の大きさ）
  状態の問い合わせ・チャンク・公開は、必ず先にこの復旧を通してから file_progress で答える
```

**Interfaces:**
- Consumes: Task 2、`crate::media::fingerprint::{decode_s16, flac_streaminfo}`、`RootDir::{create_truncate, open_append, rename_noreplace, free_bytes}`
- Produces:
  - （`FileState` / `FileRecord` の型は Task 2 の `receipt.rs`。ここは遷移と復旧）
  - `pub fn begin(inbox: &RootDir, locks: &MacRipLocks, cfg: &UploadConfig, device_uuid: &str, req: &BeginRequest, placement: &dyn Fn(&Generation) -> Result<Placement, MacRipError>, now: i64) -> Result<BeginOutcome, MacRipError>`（`validate_manifest` → 鍵の中で、最新の世代が公開済みのときだけ `placement` を呼び（API 層は `db.read` を `Handle::block_on` で待つ閉包を渡す。鍵 → DB の順序）→ `decide_begin` → 世代を作る。`Create` / `Resume` / `NewGeneration` のときは空き容量を見る: `free_bytes` が「残りのバイト数 + 256 MiB」未満なら `NoSpace`）。`pub enum BeginOutcome { Receiving { generation: u32 }, Existing }`
  - `pub fn receive_chunk(inbox: &RootDir, locks: &MacRipLocks, device_uuid: &str, rip_id: &str, generation: u32, name: &str, offset: u64, bytes: &[u8], now: i64, fault: &dyn Fn(ChunkStep) -> bool) -> Result<(ChunkResponse, Option<VerifyTicket>), MacRipError>`（鍵の中で最初に `receipt.device_uuid == device_uuid` を確かめ、違えば何も書かずに `Owner`。ファイルが Complete になったら `VerifyTicket` を返し、API 層が照合係に渡す）
  - `pub fn repair_files(inbox: &RootDir, g: &mut Generation) -> Result<Vec<VerifyTicket>, MacRipError>`（上の復旧規則。鍵の中で呼ぶ）
  - `pub fn file_progress(inbox: &RootDir, g: &Generation) -> Result<Vec<FileProgress>, MacRipError>`（Receiving と Failed は .part の実際の大きさ（無ければ 0。Failed は通常 0）。Complete / Verifying / Verified は `received = size`（公開でタグを書くと大きさが変わるので大きさは見ない）。`repair_files` の後に呼ぶので Resetting は答えに出ない）
  - `pub enum ChunkStep { AfterAppend, AfterRename }`（障害注入。本番は `&|_| false`）
  - `pub enum ResetStep { AfterResettingSaved, AfterRename, AfterTruncate, AfterFailedSaved }`（照合係の失敗側の障害注入。`MacRipVerifier::with_fault` で渡す）
  - `verify.rs`: `pub fn verify_file(file: std::fs::File, expect: &ManifestFile) -> Result<(), VerifyFailure>`、`pub enum VerifyFailure { Sha256, Format(String), Samples { expected: u64, got: u64 }, PcmMd5, Decode(String) }`（文は日本語。例「PCM の MD5 が Mac の取り込みと一致しません」）
  - `verifier.rs`:
    - `pub struct VerifyTicket { pub rip_id: String, pub generation: u32, pub name: String }`
    - `pub type VerifyFn = Arc<dyn Fn(std::fs::File, &ManifestFile) -> Result<(), VerifyFailure> + Send + Sync>`（本番は `verify_file`、試験は止められる偽物）
    - `#[derive(Clone)] pub struct MacRipVerifier`、`MacRipVerifier::new(inbox: Arc<RootDir>, locks: MacRipLocks, verify: VerifyFn) -> Self`
    - `fn submit(&self, t: VerifyTicket)`（同じ札は 1 つにまとめる）、`fn is_active(&self, t: &VerifyTicket) -> bool`、`pub async fn sweep(&self)`（起動時の一巡）
    - 処理: 鍵の中で Verifying を書く → 鍵の外で照合（`spawn_blocking`）→ 鍵の中で読み直し、世代とファイルの状態が Verifying のままなら、通れば Verified、通らなければ上の ①〜④（Resetting → rename → 切り詰め → Failed）を同じ鍵の中で行う（その間に offset 0 で送り直されていたら結果を捨てる）

受け取りの規則（アップロードの `receive_chunk` と同じ考え方）:

```text
受信記録の device_uuid が要求の端末と違う → Owner（403。ファイルに触れない）
世代が最新でない・公開済み → Generation（409）。名前がマニフェストに無い → BadRequest
bytes.len() > SERVER_CHUNK_MAX → TooLarge（413）。offset + len > size → BadRequest
.part の実際の大きさが正: offset == 0 なら create_truncate（Failed なら Receiving に戻る）、それ以外は open_append して大きさ != offset なら Offset { received: 大きさ }
追記 → sync_all。大きさ == size なら NN.flac.part → NN.flac（rename_noreplace + 親の fsync）→ Complete を書く → 応答 { received: size, complete: true, verify: pending }
Complete 以降への offset == size の空の要求は今の状態を返す（確かめ）。中身のある要求は Offset { received: size }
verify_file: sha256（ストリームで）→ flac_streaminfo が 44100 Hz・2 ch・16 bit・total_samples == expect.samples →
  decode_s16 で全部デコードし、LE の i16 バイト列の MD5 == expect.pcm_md5、フレーム数 == expect.samples
空き容量・クォータの不足は NoSpace（507）
```

- [ ] **Step 1: 失敗するテストを書く**（FLAC は `require_flac!` で擬似 PCM から作る。期待値は `spindle_cd::encode::pcm_md5s`。照合係には止められる偽の `VerifyFn` を渡せる）

```rust
#[test] fn chunks_complete_then_verifier_marks_verified() { /* 2 ファイルを 3 チャンクずつ → 最後の応答は complete・verify pending、照合係を回すと両方 Verified */ }
#[test]
fn chunk_offset_mismatch_reports_received() {
    // 1 MiB 受け取った後、ずれた位置（2 MiB）で送る → Offset { received: 1 MiB }、.part は 1 MiB のまま
    // 同じ 1 MiB 目からのチャンクを 2 回送る → 2 回目は Offset { received: 2 MiB }（重複しない）
}
#[test]
fn corrupt_file_is_rejected_before_publish() {
    // 最後のチャンクの 1 バイトを変える → 照合の後 Failed（sha256 の理由）、file_progress の received == 0・verify failed（size ではない）
    // → offset 0 から正しいバイト列を送り直す → Verified
    // sha256 は合うが中身が別の音声（マニフェストの pcm_md5 を別の値で作る）→ Failed（PcmMd5）。どちらも公開は NotComplete
}
#[test] fn wrong_format_is_rejected() { /* 48kHz で作った FLAC → Failed（Format） */ }
#[test] fn crash_after_append_before_rename_is_completed_on_next_touch() { /* fault(AfterAppend) → 状態の問い合わせで Complete → 照合係で Verified */ }
#[test] fn crash_after_rename_before_state_is_reverified() { /* fault(AfterRename): NN.flac はあるが状態は Receiving → 触れると Complete → Verified。公開の NotComplete が解ける */ }
#[tokio::test]
async fn slow_verification_does_not_block_the_request() {
    // VerifyFn を 100 秒超に当たる遅さにする（試験が解放するまで戻らない）→ 最後のチャンクの応答はすぐ返り verify pending、
    // 状態の問い合わせは Verifying を返し続ける。応答を捨てて最後のチャンクを空で送り直す → 同じ状態。解放 → Verified
}
#[test]
fn crash_during_failure_reset_recovers_to_failed() {
    // ResetStep の 4 点（Resetting 保存直後・rename 直後・切り詰め直後・Failed 保存直後）それぞれで止める → 新しい鍵で repair_files
    // → どれも Failed、NN.flac は無く .part は長さ 0、file_progress の received == 0。続けて offset 0 の PUT が通る
}
#[test] fn missing_final_file_while_verifying_falls_back_to_receiving() { }
#[tokio::test] async fn restart_during_verification_requeues() { /* Verifying を書いた所で照合係を捨て、新しい照合係で sweep → Verified */ }
#[test] fn resend_during_verification_discards_stale_result() { /* Verifying 中に offset 0 で送り直す → 古い照合の結果は書かれない */ }
#[test] fn other_device_cannot_write_chunks() { /* 別の device_uuid で offset 0 の PUT → Owner、.part の中身と大きさは変わらない */ }
#[test] fn begin_refuses_when_inbox_lacks_space() { /* free_bytes を差し替えられる形の begin_with で NoSpace */ }
#[test] fn begin_evaluates_placement_inside_lock() { /* placement の閉包が呼ばれている間、同じ rip_id の with_receipt は待たされる（別スレッドで確かめる）。受信中の世代では閉包を呼ばない */ }
#[test] fn oversized_chunk_is_too_large() { }
```

- [ ] **Step 2: 落ちることを確かめる** — Linux（Docker）: `cargo test --test macrip_receive`
- [ ] **Step 3: 実装する**（空き容量は試験で差し替えられるよう `begin_with(.., free_bytes: &dyn Fn() -> Result<u64, FsError>)` を中に持ち、`begin` は `inbox.free_bytes()` で呼ぶ）
- [ ] **Step 4: 通す**（同じコマンド）
- [ ] **Step 5: コミット** — `git -c commit.gpgsign=false commit -m "macrip: チャンクを受け取り、揃ったファイルを裏で全部デコードして照合する"`

---

### Task 4: 公開（Inbox の `CD/…` へ、サーバの取り込みと同じ形で）

**Files:**
- Create: `src/import/macrip/publish.rs`
- Modify: `src/import/sidecar.rs`（`Sidecar` に `#[serde(default, skip_serializing_if = "Option::is_none")] pub mac: Option<MacEntry>`）
- Test: `tests/macrip_publish.rs`

**Interfaces:**
- Consumes: Task 2・3、`crate::cd::place::inbox_dir`（`Result<RelPath, PlaceError>`）、`spindle_cd::encode::track_file_names`、`crate::domain::tags::{write_flac_tags, TransferTags}`、`spindle_cd::riplog::companion_names`、`RipEntryExt::check`、`new_inbox_job`
- Produces:
  - `pub struct MacEntry { pub rip_id: String, pub generation: u32, pub device_uuid: String, pub draft: DiscMetadata, pub draft_rev: u64, pub draft_sha256: String }`（`Sidecar` に合わせ `Debug, Clone, PartialEq, Eq, Serialize, Deserialize`）
  - `pub fn mac_inbox_dir(toc: &Toc, meta: &DiscMetadata, attempt: u32) -> Result<RelPath, MacRipError>`（`attempt == 1` は `inbox_dir` のまま、2〜9 は最後の要素に ` (<attempt>)`。`meta` は `place_disc` と同じく `with_placeholder_titles()` を通したもの）
  - `pub fn publish_generation(inbox: &RootDir, locks: &MacRipLocks, rip_id: &str, device_uuid: &str /* 鍵の中で受信記録と照合。違えば Owner */, req: &PublishRequest, now: i64, fault: &dyn Fn(PublishStep) -> bool) -> Result<PublishOutcome, MacRipError>`、`pub enum PublishOutcome { Published { rel_dir: RelPath }, AlreadyPublished { rel_dir: RelPath } }`、`pub enum PublishStep { AfterTags, AfterRename }`
  - API 層が `PublishOutcome` の後に `jobs.enqueue(new_inbox_job())` を呼ぶ（`Duplicate` も成功）

公開の手順（`place_disc` の「隠しディレクトリで組み立ててから 1 回の rename」と同じ考え方）:

```text
鍵の中で:
 0. 世代が公開済みなら AlreadyPublished（冪等）。publishing_to があり g<N> が無く、その場所のサイドカーの mac.rip_id と generation が
    自分なら published を記録して AlreadyPublished（rename の後・記録の前に落ちた再実行）
 1. 検査: 世代 == req.generation、`repair_files` の後で全ファイルが Verified（でなければ NotComplete）、req.rip.check() が通る、req.rip.toc == manifest.toc、
    req.rip.files == マニフェストの名前、req.rip.log == companion_names(draft.disc_no, draft.disc_count).log、
    req.rip.report.origin が Some(RipOrigin::Mac)、req.draft.validate(toc)、draft_sha256(req.draft) == req.draft_sha256
 2. g<N> の中で: 各 NN.flac に draft.with_placeholder_titles().tags_for(toc, i) を write_flac_tags（同じ値を書き直しても同じ）→ sync
    同梱ファイル（companion_names の名前で cue / toc / log の本文）→ サイドカー Sidecar { category: req.draft.category, rip: Some(req.rip),
    mac: Some(MacEntry { draft: req.draft, draft_rev: 1, draft_sha256, .. }), ..Default::default() }（Sidecar::write）→ fsync_dir
 3. create_dir_all(CD)（rename の宛先の親）→ attempt = 1..=9: publishing_to = mac_inbox_dir(.., attempt) を rip.json に書く → rename_noreplace(g<N>, それ)。Exists なら次の attempt
    （9 まで駄目なら BadRequest「Inbox に同じ名前の取り込みが 9 件あります」）→ 親と Inbox 直下の fsync → published を記録
```

- [ ] **Step 1: 失敗するテストを書く**

```rust
#[test]
fn publish_places_like_server_rip() {
    require_flac!();
    let rel = publish_ok();  // Task 3 の受け取りまで済ませた世代 1
    assert_eq!(rel.as_str(), "CD/アーティスト - アルバム [Pmj4hPdkGckCxpSFFMoexmR6r1s-]");
    let side = Sidecar::read(&inbox, &rel).unwrap().unwrap();
    assert_eq!(side.mac.as_ref().unwrap().draft_rev, 1);
    assert!(side.rip.unwrap().check().is_ok());
    assert_eq!(tag(&inbox, &rel, "01.flac", "TITLE"), "曲 1");
    assert!(inbox.stat(&rel.join("rip.log").unwrap()).is_ok());
    assert!(inbox.stat(&generation_dir(RIP, 1).unwrap()).is_err());       // g1 ごと移った
}
#[test]
fn publish_retry_after_crash_returns_existing() {
    require_flac!();
    // fault(AfterRename) で rename の後・記録の前に落とす → 同じ要求でもう一度 → AlreadyPublished、CD/ の下は 1 件だけ
}
#[test] fn publish_before_all_verified_is_not_complete() { }
#[test] fn publish_name_collision_gets_suffix() { require_flac!(); /* 同名の CD/… を先に作る → " (2)" */ }
#[test] fn publish_rejects_entry_without_mac_origin() { }
#[test] fn publish_rejects_files_not_matching_manifest() { }
#[test] fn server_sidecar_without_mac_still_parses() { /* 既存のサイドカーの JSON → mac: None */ }
```

- [ ] **Step 2: 落ちることを確かめる** — Linux（Docker）: `cargo test --test macrip_publish`
- [ ] **Step 3: 実装する**
- [ ] **Step 4: 通す** — 同じコマンドと `cargo test --test cd_place --test inbox_sidecar`（サイドカーの既存の振る舞い）
- [ ] **Step 5: コミット** — `git -c commit.gpgsign=false commit -m "macrip: 照合した盤をサーバの取り込みと同じ形で Inbox に公開する"`

---

### Task 5: 状態の問い合わせ（ファイルが正）

**Files:**
- Create: `src/import/macrip/status.rs`
- Modify: `src/db/inbox.rs`（`pub fn active_md5_count(conn: &Connection, md5s: &[[u8; 16]]) -> Result<usize>`。`?` を個数分並べたバインドで、`missing_since IS NULL` の active なトラックの異なる `audio_md5` の数）、`src/api/inbox.rs`（件のサイドカーに `mac` があれば、`reject` / `discard` / `reopen` を `with_rejection_lock` の中で行う: 却下・破棄の要求は DB の遷移が成功した後に `note_rejection(.., true)`、再開は DB の遷移の前に `note_rejection(.., false)`。**破棄の取り消し（`undiscard`）は行を rejected に戻すだけなので受信記録に触れない**（`rejected_at` を消すと「最後に確定した操作が却下 ⇔ rejected_at」が崩れる）。件の `rel_dir` と `mac.rip_id` を知るための DB とサイドカーの読みは鍵の前に行ってよく、遷移そのものは鍵の中の CAS）、`src/api/state.rs`（`AppState` に `macrip: Option<Arc<MacRipState>>`、`pub struct MacRipState { pub locks: MacRipLocks, pub cfg: UploadConfig }`、`AppState::new` は None、`pub fn with_macrip(self, locks: MacRipLocks, cfg: UploadConfig) -> Self`（`with_uploads` と同じ形）。Task 6 が照合係を足し main で配線する。`macrip` が None なら却下・再開は今のまま受信記録に触れない）
- Test: `tests/macrip_status.rs`

**Interfaces:**
- Produces:
  - `pub fn published_state(conn: &Connection, inbox: &RootDir, g: &Generation) -> Result<Placement, MacRipError>`
  - `pub fn rip_status(conn: &Connection, inbox: &RootDir, rip_id: &str, receipt: Option<&Receipt>) -> Result<RipStatus, MacRipError>`
  - `pub fn note_rejection(inbox: &RootDir, locks: &MacRipLocks, rip_id: &str, generation: u32, rejected: bool, now: i64) -> Result<(), MacRipError>`（受信記録の `Generation.rejected_at` を入れる / 消す。値が変わらなくても必ず書いて `seq` を上げる（承認済みからの再開のように `rejected_at` が元から無い遷移でも、agent が「それより前の応答」を捨てられるように）。却下を DB の外（ファイル）に残し、DB を失っても・Inbox から件が消えた後でも「破棄」と言えるようにする）。**書く順序**: 却下・破棄の要求は DB の遷移が成功した**後**に入れ、再開・破棄の取り消しは DB の遷移の**前**に消す。どちらも途中で止まれば、行が rejected のときだけ状態の問い合わせが入れ直す（補い）。こうして「rejected_at がある ⇔ 最後に確定した操作が却下」が DB の全損のとき以外は崩れない
  - **直列化**: 却下・再開の一連（受信記録の更新 + DB の遷移）と、状態の問い合わせの「DB の行を読む → rejected_at を補う」は、rip_id ごとの同じ鍵（`MacRipLocks`）の中で行う。`note_rejection` は鍵を自分で取らず、鍵を持った呼び出し側から呼ぶ形にする（`note_rejection_locked(inbox, guard: &ReceiptGuard, ..)`）。`pub fn with_rejection_lock<T>(locks: &MacRipLocks, rip_id: &str, f: impl FnOnce(&ReceiptGuard) -> Result<T, MacRipError>) -> Result<T, MacRipError>`
  - **鍵の順序**: 先に rip_id の鍵、その中で DB（`db.transaction` / `db.read`。単一の書き込みコネクションを待つ）。DB のトランザクションの中から rip_id の鍵を取らない（逆順を作らない）。下書きの更新（Task 7）・公開（Task 4）も同じ順序。std の Mutex なので鍵を持つ処理は `spawn_blocking` の中で、DB の呼び出しは `Handle::block_on` で待つ
  - 問い合わせ側の補いは、鍵の中で読み直した行が rejected のときだけ行う（鍵の外で読んだ古い行では書かない）

規則:

```text
受信記録が無い                      → Unknown（can_resend: true。Mac は「サーバに記録がありません」）
最新の世代が受信中                  → Receiving（files = file_progress、破棄扱いなら can_resend: true）
最新の世代が公開済み: Inbox の行を find_by_dir_key(canonical_key(rel_dir)) で引く
  approved / placing                → Approved（rejected_at より行を優先。再開の後にしか起きない）
  placed                            → Placed（同上）
  rejected（破棄待ちを含む）          → Discarded（inbox.discard_requested_at を載せる。can_resend: true。rejected_at が無ければ入れる）
  pending / failed で rejected_at がある → Discarded（can_resend: true。DB を失って走査が行を pending で作り直した場合。
                                       上の書く順序により、DB が生きていればこの組み合わせは起きない）
  pending / failed                  → PendingApproval
  行が無い: rejected_at がある        → Discarded（ディレクトリの有無を問わない。can_resend: true）
            ディレクトリが Inbox にある → PendingApproval（走査の前。server_edited: false）
            無い: active_md5_count(マニフェストの pcm_md5) == ファイル数 → Placed
                  それ以外 → Unconfirmed（can_resend: false。DB の作り直し前・配置済みか破棄かをファイルから確かめられない）
draft（PendingApproval のとき）= { rev: サイドカーの mac.draft_rev, sha256: mac.draft_sha256, server_edited: 行の draft が Some }
```

- **`published.target_confirmed == false`**（Task 4: 公開の rename の後・記録の前に落ち、やり直しのときに公開先が消えていた・別の件に置き換わっていた）の世代では、`rel_dir` の Inbox の行・ディレクトリを、そのサイドカーの `mac` の rip_id と世代が自分と合うときだけ信じる。合わなければ行もディレクトリも無いものとして、Library の `audio_md5`（Placed）・`rejected_at`（Discarded）で決め、どれでも決まらなければ Unconfirmed。Receiving には戻さず、新しい世代を作る根拠にしない

- [ ] **Step 1: 失敗するテストを書く** — `status_unknown_without_receipt`、`status_pending_after_publish_before_scan`、`status_follows_inbox_row_states`（pending → approved → placed → rejected を行で作る）、`status_placed_after_row_expiry_uses_library_md5`（行を消し・ディレクトリを消し・tracks に同じ `audio_md5` の active 行 → Placed）、`status_survives_db_loss`（新しい `:memory:` DB にマイグレーションだけ → 公開済みでディレクトリがあれば PendingApproval、無く Library の行も無ければ Unconfirmed（Discarded にしない）、`rejected_at` のある受信記録なら Discarded。受信記録はそのまま）、`reject_and_reopen_record_rejection_in_receipt`（API の却下 → `rejected_at` が入る、再開 → 消える。再開は DB の遷移の前に消す）、`rejection_and_reopen_bump_seq`（却下・再開（承認済みからを含む）のたびに状態の `seq` が上がる）、`undiscard_keeps_rejected_at`（却下 → 破棄の要求 → 取り消し → `rejected_at` は残り、状態は Discarded のまま）、`reopen_and_status_backfill_do_not_interleave`（再開の「rejected_at を消す」と「DB を pending にする」の間で状態の問い合わせを走らせる（再開側に障害注入の待ちを入れ、別スレッドで問い合わせ）→ 問い合わせは再開が終わるまで待ち、終わった後の受信記録に rejected_at は無く、状態は PendingApproval。`resend: true` は StillInInbox）、`rejected_dir_kept_survives_db_loss_before_and_after_scan`（却下してディレクトリは残したまま新しい DB → 走査の前（行なし）も後（行が pending で作り直される）も Discarded、`resend: true` で新しい世代が ` (2)` 付きで公開できる）、`status_discard_pending_is_discarded_with_timestamp`、`server_edited_when_row_has_saved_draft`
- [ ] **Step 2: 落ちることを確かめる** — Linux（Docker）: `cargo test --test macrip_status`
- [ ] **Step 3: 実装する**
- [ ] **Step 4: 通す**（同じコマンド）
- [ ] **Step 5: コミット** — `git -c commit.gpgsign=false commit -m "macrip: 送った盤の状態をファイルと Inbox と Library から答える"`

---

### Task 6: `/api/agent/rips/...` の経路

**Files:**
- Create: `src/api/agent_rips.rs`
- Modify: `src/api/agent.rs`（`router` にルートを足す）、`src/api/state.rs`（Task 5 の `MacRipState` に `pub verifier: MacRipVerifier` を足し、`with_macrip` も受ける。`inbox` か `macrip` が無ければ 503 `inbox_unavailable`）、`src/main.rs`（`MacRipLocks` を 1 つ作り API と GC（Task 8）で共有。Task 3 の照合係を 1 つ作って `MacRipState` に置き、起動時に `verifier.sweep()` を 1 回回す）
- Test: `tests/agent_rips_api.rs`（`tests/agent_api.rs` の pair と Bearer の補助を使う）

**Interfaces:**
- Consumes: Task 2〜5、`Extension<AgentDevice>`（`uuid` で端末に結びつける）
- Produces:

```text
POST /api/agent/rips                                    BeginRequest → 200 RipStatus（Receiving / 既存の状態）
PUT  /api/agent/rips/{rip_id}/g/{generation}/files/{name}?offset=N   本文はバイト列 → 200 ChunkResponse
                                                        （DefaultBodyLimit::max(upload::CHUNK_LIMIT)）
POST /api/agent/rips/{rip_id}/publish                   PublishRequest → 200 RipStatus（PendingApproval）。公開の後に inbox ジョブを投入
GET  /api/agent/rips/{rip_id}                           → 200 RipStatus（記録が無くても 200 Unknown）
POST /api/agent/rips/status                             StatusBatchRequest → 200 StatusBatchResponse（201 件以上は 400。他の端末の rip_id を
                                                        1 つでも含めば一括ごと 403 rip_owner。受信記録が無いものは Unknown。
                                                        repair_files は通すので受信記録を書きうる）
PUT  /api/agent/rips/{rip_id}/draft                     DraftUpdate → 200 DraftUpdated（Task 7）
```

  - 誤りの写像（本文は既存の `error_response_with_message` の形 `{ error, message }`）: `BadRequest` 400 `bad_request`・`Owner` 403 `rip_owner`・`ContentMismatch` 409 `rip_content_mismatch`・`StillInInbox` 409 `still_in_inbox`・`AlreadyPlaced` 409 `already_placed`・`Generation` 409 `generation`・`Offset` 409 `offset`（本文に `received`）・`NotComplete` 409 `not_complete`・`NotPublished` 409 `not_published`・`Uncertain` 409 `uncertain`（「サーバで確かめられないので送り直せません」）・`TooLarge` 413 `too_large`・`NoSpace` 507 `no_space`。照合の失敗は誤りの応答にせず、状態の `files[].verify` に `failed` で出す
  - **すべての経路**（begin・チャンク・公開・問い合わせ・下書き）で、受信記録の `device_uuid` が要求の端末（`AgentDevice.uuid`）と違えば 403 `rip_owner`。照合は書き込みと同じ鍵（`with_receipt`）またはトランザクションの中で行い、照合の前に何も書かない（問い合わせも他の端末の取り込みを見せない）
  - チャンクの応答が `Some(VerifyTicket)` なら照合係（Task 3）に渡す。状態の問い合わせ・公開は先に `repair_files` を通し、出た札を照合係に渡す
  - begin は Task 3 の `begin` に、鍵の中で `published_state`（Task 5）を `db.read` で引く閉包を渡す（鍵の外で算出しない）
  - `PUT …/draft` の写像は Task 7（`draft_conflict` 409（本文に `rev`）・`server_edited` 409・`not_pending` 409）
  - blocking の処理（鍵・ファイル・デコード）は `spawn_blocking`。状態の算出は `db.read` の中

- [ ] **Step 1: 失敗するテストを書く** — `rips_require_bearer`（無しは 401）、`full_send_creates_inbox_item_and_enqueues_inbox_job`（begin → チャンク → publish → GET が PendingApproval、`jobs` に inbox が queued）、`other_device_cannot_touch_any_route`（別の端末の Bearer で begin（同じ rip_id）・GET・`POST /status`（自分の rip_id と混ぜて）・publish・`PUT …/files/01.flac?offset=0`・`PUT …/draft` → どれも 403 rip_owner、受信中のファイルの大きさと中身・サイドカーの mac は変わらない）、`offset_error_carries_received`、`verify_failure_shows_in_status`（壊れたファイル → チャンクは 200、問い合わせの `files[0].verify` が failed）、`last_chunk_returns_before_verification_finishes`（照合係を止めた状態で最後のチャンク → すぐ 200・pending）、`status_batch_rejects_more_than_200`、`chunk_body_over_limit_is_413`
- [ ] **Step 2: 落ちることを確かめる** — Linux（Docker）: `cargo test --test agent_rips_api`
- [ ] **Step 3: 実装する**
- [ ] **Step 4: 通す** — 同じコマンドと `cargo test --test agent_api`
- [ ] **Step 5: コミット** — `git -c commit.gpgsign=false commit -m "api: Mac の取り込みを受け取る /api/agent/rips を足す"`

---

### Task 7: 実効の下書きを 1 つにし、版で行き違いを止める（サーバ）

**Files:**
- Create: `src/import/macrip/draft.rs`
- Modify: `src/import/inbox.rs`（`propose` で `apply_mac_draft` を重ねる。位置は CAA の画像の初期値の後・`item.draft` の `merge_saved` の前（保存済みの下書きが勝つ））、`src/api/inbox.rs`（`approve` に `Query<ApproveQuery>`、`ItemView` に `mac_rip`）、`src/api/agent_rips.rs`（`PUT …/draft`）
- Test: `tests/macrip_draft.rs`、既存の `tests/inbox_api.rs` 系（変更なしで通ること）

**実効の下書きの規則**（設計 §3 codex 指摘 3。D-125）:

```text
件の実効の下書きは 1 つ: DB の保存済みの下書き（承認で入る inbox_items.draft）があればそれ（今の merge_saved のまま）、
  無くサイドカーに mac があれば「提案 + mac.draft の重ね」、どちらも無ければ提案
版 = サイドカーの mac.draft_rev（Mac 由来の件だけ）。DB の下書きがあるときは「サーバで編集済み」（Mac からは変えられない）
Mac からの更新（PUT …/draft）は受信記録の鍵を持ったまま db.transaction の中で（承認と同じ直列化）:
  受信記録・サイドカーの device_uuid が要求の端末と違う → Owner（403。何も書かない）
  受信記録の最新の世代が公開済みでない → NotPublished（409）
  件の行が Some で draft が Some → server_edited（409「サーバで編集済み」）
  件の行が Some で state が pending / failed でない → not_pending（409）
  件の行が無い: 公開先のディレクトリとサイドカーの mac があれば（公開直後・走査の前）pending で DB の下書き無しとして下へ進む。
                無ければ not_pending（409）
  サイドカーの mac.draft_sha256 == 要求の draft_sha256 → 200 { rev: 今の版 }（応答が失われた後の同じ内容の再送。冪等）
  mac.draft_rev != base_rev → 409 draft_conflict（本文に今の rev）
  draft.validate(toc) が通らない → 400
  それ以外 → サイドカーの mac を { draft, draft_rev: +1, draft_sha256 } にして Sidecar::write → 200 { rev }
承認（POST /api/inbox/{id}/approve?draft_rev=N）: 同じトランザクションの中でサイドカーを読み、mac があって
  draft_rev が無い・違えば 409 draft_conflict「Mac から新しい下書きが届きました。画面を読み込み直してから承認してください」。
  mac の無い件は今のまま（draft_rev を見ない）
```

**Interfaces:**
- Produces:
  - `pub fn apply_mac_draft(draft: &mut InboxDraft, entry: &RipEntry, mac: &MacEntry, categories: &[(i64, String)], warnings: &mut Vec<String>)`（トラックは `entry.files[i]`（`NN.flac`）と basename で結ぶ。写す欄: `albumartist`・`album`・`date`・`release_id` / `release_group_id`（Some のとき）・`category`（語彙にあれば。無ければ警告「Mac の下書きの category が語彙に無い: <名前>」）・各トラックの `title`（空なら今の値のまま）・`artist`（アルバムアーティストと同じか空なら空 = アルバムアーティスト、`keep_artists = Some(false)`）・`disc_no`・`tags` の `LABEL` / `CATALOGNUMBER` / `BARCODE`（値があれば `Some(vec![値])`、無ければ `None`）。`picture` には触れない（CAA の画像を消さない））
  - `pub enum DraftOutcome { Updated { rev: u64 }, Same { rev: u64 }, Conflict { rev: u64 }, ServerEdited, NotPending, NotPublished }`（API: Updated / Same → 200 `{ rev }`、Conflict → 409 `draft_conflict`（本文に `rev`）、ServerEdited → 409 `server_edited`、NotPending → 409 `not_pending`、NotPublished → 409 `not_published`）
  - `pub fn update_mac_draft(conn: &rusqlite::Connection, inbox: &RootDir, device_uuid: &str, receipt: &Receipt, upd: &DraftUpdate) -> Result<DraftOutcome, MacRipError>`（最初に `receipt.device_uuid == device_uuid`（違えば `Owner`、何も書かない）とサイドカーの `mac.device_uuid` も同じであることを確かめる。受信記録は呼び出し側が鍵の中で読んで渡し、鍵を持ったまま `db.transaction` に入る）
  - `ApproveQuery { #[serde(default)] draft_rev: Option<u64> }`、`Approve::DraftConflict` → 409 `draft_conflict`
  - `ItemView.mac_rip: Option<MacRipView>`、`pub struct MacRipView { pub host: String, pub drive: Option<String>, pub draft_rev: u64 }`（サイドカーの `rip.report.origin` と `mac`。`GET /api/inbox`）

- [ ] **Step 1: 失敗するテストを書く**

```rust
#[test] fn mac_draft_overlays_proposal() { /* 公開直後に mac.draft の曲名を変えたサイドカー → propose の draft のタイトルが mac の値、picture は CAA のまま */ }
#[test] fn saved_db_draft_wins_over_mac_draft() { }
#[test] fn mac_draft_update_bumps_rev() { /* base 1 → Updated { rev: 2 }、サイドカーの mac.draft_rev == 2 */ }
#[test] fn same_draft_resend_is_idempotent() { /* 同じ sha256 で base 1 のまま再送 → Same { rev: 2 } */ }
#[test] fn stale_base_rev_is_conflict() { /* Conflict { rev } の rev は今の版 */ }
#[test] fn update_before_scan_is_accepted() { /* 公開直後で Inbox の行がまだ無い → Updated { rev: 2 }（server_edited にしない）。ディレクトリも無ければ NotPending */ }
#[test] fn update_after_reject_is_not_pending() { /* 行が rejected で draft が None → NotPending */ }
#[test] fn other_device_draft_update_is_owner_and_changes_nothing() { /* 別の device_uuid → Owner、サイドカーの mac は同じバイト列のまま */ }
#[test]
fn mac_draft_after_server_edit_is_conflict() {
    // 承認（DB に draft が入り approved）の後に Mac が送る → ServerEdited。approved から pending に戻った件も DB の draft があるので ServerEdited
}
#[test]
fn approve_with_stale_draft_rev_is_conflict() {
    // 画面が rev 1 を見ている間に Mac が rev 2 を送る → approve?draft_rev=1 は 409 draft_conflict、件は pending のまま
    // approve?draft_rev=2 は 202
}
#[test] fn approve_of_non_mac_item_ignores_draft_rev() { }
#[test] fn inbox_list_shows_mac_origin() { /* GET /api/inbox の mac_rip = { host: "mbp", drive: "PIONEER BD-RW   BDR-UD02", draft_rev: 1 } */ }
```

- [ ] **Step 2: 落ちることを確かめる** — Linux（Docker）: `cargo test --test macrip_draft`
- [ ] **Step 3: 実装する**
- [ ] **Step 4: 通す** — 同じコマンドと Inbox の既存の試験 `cargo test --test inbox_api --test inbox_draft --test inbox_sidecar`
- [ ] **Step 5: コミット** — `git -c commit.gpgsign=false commit -m "inbox: Mac の下書きを版つきで重ね、承認と行き違わないようにする"`

---

### Task 8: 受信記録の GC（サーバ）

**Files:**
- Create: `src/gc/macrip.rs`
- Modify: `src/gc/mod.rs`（計画と実行に足す。アップロードの GC（`src/gc/upload.rs`）と同じく、計画時の根拠を持ち、消す直前に鍵を取って読み直し、変わっていれば何もしない。`GcRoots` に `pub macrips: Option<GcMacRips>`（`pub struct GcMacRips { pub locks: MacRipLocks, pub cfg: UploadConfig }`。`GcUploads` と同じ形）、`Plan.macrips: Vec<PlannedMacRip>`、`Summary.macrips: Counts`、`Preview` の区分、`plan` / `execute_all` / `log_summary` に足す。`inbox` か `macrips` が無ければ飛ばす）、`src/main.rs`（`GcRoots` に Task 6 の `MacRipLocks` の clone を渡す）、`GcRoots` を組み立てている既存の試験（`tests/gc*.rs`）に `macrips: None`
- Test: `tests/gc_macrip.rs`

**Interfaces:**
- Produces: `pub enum MacRipGcReason { MarkStale { generation: u32 }, Abandoned { generation: u32 }, MarkGone, Gone, Broken }`、`pub struct PlannedMacRip { pub dir: String, pub reason: MacRipGcReason, pub basis: MacRipBasis, pub bytes: u64 }`、`pub fn plan_macrips(inbox: &RootDir, cfg: &UploadConfig, retention_days: u32, now: i64) -> Result<Vec<PlannedMacRip>, GcError>`、実行は `pub fn apply_macrip(inbox: &RootDir, locks: &MacRipLocks, p: &PlannedMacRip, now: i64) -> Result<(), GcError>`

規則:

```text
MarkStale   最新の世代が受信中で updated_at から [upload].stale_days → abandoned_at を入れるだけ
            （publishing_to のある世代は対象外。公開の rename が済んでいるかもしれず、破棄扱いにすると
             次の begin が新しい世代を作って二重に公開しうる。続きは公開の要求が進める）
Abandoned   abandoned_at から [gc].retention_days → g<N> を消して世代を外す（世代が残らなければ受信記録ごと消す）
MarkGone    最新の世代が公開済みで、その rel_dir が Inbox に無い → gone_at を入れるだけ（戻ってきたら gone_at を消す）
Gone        gone_at から [gc].retention_days → 受信記録のディレクトリを消す
Broken      rip.json が無い・壊れている受信記録で、ディレクトリの mtime から [gc].retention_days → ディレクトリを消す
消すのは .spindle-macrip-<rip_id>/ の下だけ
```

- [ ] **Step 1: 失敗するテストを書く** — 各理由に 1 つ（`stale_receiving_is_marked_then_removed_after_retention`・`published_receipt_removed_after_dir_gone_and_retention`・`returning_dir_clears_gone_at`・`broken_receipt_removed_after_retention`・`changed_receipt_between_plan_and_apply_is_skipped`）
- [ ] **Step 2: 落ちることを確かめる** — Linux（Docker）: `cargo test --test gc_macrip`
- [ ] **Step 3: 実装する**
- [ ] **Step 4: 通す** — 同じコマンドと既存の `cargo test --test gc --test gc_upload`
- [ ] **Step 5: コミット** — `git -c commit.gpgsign=false commit -m "gc: Mac の取り込みの受信記録を片付ける"`

---

### Task 9: サーバの Inbox の「Mac で取り込み」と、承認の版（Web）

**Files:**
- Modify: `web/src/lib/inbox.ts`（`InboxItem.mac_rip?: MacRipInfo | null`、`export type MacRipInfo = { host: string; drive: string | null; draft_rev: number }`、`export function macRipLabel(m: MacRipInfo | null | undefined): string | null`、下の「編集の基点」の型と関数）、`web/src/lib/inbox.test.ts`、`web/src/hooks/useInbox.ts`（`approve(id, draft, query = '')` → `/api/inbox/${id}/approve${query}`。呼び出し側が `approveQuery(held)` を渡す）、`web/src/components/InboxView.tsx`（出どころの表示の横に `macRipLabel`。今の `draft` / `base` の state を `HeldDraft` 1 つに置き換え、`base !== fresh` のときは `heldOnRefresh`、件のファイルが変わった（今の `filesKey` の分岐）ときは `heldReload` にする。承認には `approveQuery(held)` を渡す（`item.mac_rip?.draft_rev` は渡さない）。409 `draft_conflict` は既存の `submitError` に本文の message をそのまま出し、「読み込み直す」で `heldReload` する）

**編集の基点**（承認の版は、画面の下書きを作った時点の版でなければならない。一覧の取り直しで item だけが新しい版になっても、利用者が持っている編集はその前の版から作ったもの）:

```text
export type HeldDraft = { draft: InboxDraft; base: InboxDraft; baseRev: number | null }
export function heldFrom(item: InboxItem): HeldDraft                       // draftFrom(item) と item.mac_rip?.draft_rev を一緒に取る
export function heldOnRefresh(held: HeldDraft, item: InboxItem): HeldDraft // 既存の refreshedDraft(held.base, held.draft, fresh) が
    // 新しい下書きを返したとき（利用者が直していない）だけ draft・base・baseRev を一緒に進める。直していれば held をそのまま返す
export function heldReload(item: InboxItem): HeldDraft                     // 明示の読み込み直し（編集を捨てる）
export function approveQuery(held: HeldDraft): string                      // baseRev が null なら ''、あれば `?draft_rev=<baseRev>`
```

- [ ] **Step 1: 失敗するテストを書く** — `macRipLabel({ host: 'mbp', drive: 'PIONEER BD-RW   BDR-UD02', draft_rev: 1 }) === 'Mac で取り込み（mbp / PIONEER BD-RW   BDR-UD02）'`、drive が null なら `（mbp / 不明）`、null / undefined は null。`held_rev_is_not_advanced_by_refresh_while_editing`: rev 1 の item から `heldFrom` → 曲名を直す → Mac が rev 2 を送った item で `heldOnRefresh` → `baseRev === 1` のまま・編集は残る → `approveQuery(held) === '?draft_rev=1'`（サーバはこれを 409 にする。Task 7 の `approve_with_stale_draft_rev_is_conflict` と対）。`held_follows_refresh_when_not_editing`: 直していなければ rev 2 の下書きと `baseRev === 2` に進む。`reload_takes_latest_rev`
- [ ] **Step 2: 落ちることを確かめる** — `cd web && npx vitest run src/lib/inbox.test.ts`
- [ ] **Step 3: 実装する**（ほかの表示は変えない）
- [ ] **Step 4: 通す** — `cd web && npx vitest run && npm run lint && npm run build`
- [ ] **Step 5: コミット** — `git -c commit.gpgsign=false commit -m "web: サーバの Inbox に「Mac で取り込み」を出し、承認で下書きの版を送る"`

---

### Task 10: agent の送信の通信（`Server` trait）

**Files:**
- Modify: `agent/src/lib.rs`（`Error::Network(String)`（文は今の `Error::Server` と同じ「spindle との通信に失敗: …」）と `Error::Rip { status: u16, code: String, message: Option<String>, received: Option<u64>, rev: Option<u64> }`）、`agent/src/server.rs`（`exchange` の送信の失敗を `Error::Network` に。既存で `Error::Server(_)` を見ている箇所（`exec.rs` の取得のやり直し、`ui/api.rs::map_error`）は `Error::Network(_)` も同じ扱いにする）、`agent/src/server/fake.rs`
- Test: `agent/tests/server.rs`（既存の HTTP の偽物に足す）、`agent/tests/fake_rips.rs`

**Interfaces:**
- Produces（`trait Server` に追加。どれも既存の `send`（Access の 1 回だけの再送・401 の扱い）を通す）:
  - `fn rip_begin(&self, r: &BeginRequest) -> Result<RipStatus>`
  - `fn rip_chunk(&self, rip_id: &str, generation: u32, name: &str, offset: u64, bytes: &[u8]) -> Result<ChunkResponse>`（この要求だけ `timeout(Duration::from_secs(600))`）
  - `fn rip_publish(&self, rip_id: &str, r: &PublishRequest) -> Result<RipStatus>`
  - `fn rip_status(&self, rip_ids: &[String]) -> Result<Vec<RipStatus>>`（200 件ずつに分けて `POST /api/agent/rips/status`）
  - `fn rip_draft(&self, rip_id: &str, u: &DraftUpdate) -> Result<DraftUpdated>`
  - 4xx / 5xx のうち本文に `error` があるものは `Error::Rip`（`offset` の `received`、`draft_conflict` の `rev` を載せる。`Error::Rip` は `{ status, code, message, received: Option<u64>, rev: Option<u64> }`）
  - `FakeServer`: 上の 5 つを持つ受け手（受け取ったバイト・公開・状態・下書きの版を覚える）と、障害注入 `cut_chunk_after(n)`（n 回目のチャンクで `Error::Network`）・`expire_access_after_chunks(n)`（n 回目から `Error::AccessLogin`）・`verify_fail_once(name)`（そのファイルの状態を Failed にし、received を 0 に戻す。本物のサーバと同じ）・`verify_delay(polls)`（そのファイルを n 回の問い合わせの間 Verifying にしておく）・`lose_publish_response()`（公開は行い、応答だけ `Error::Network` にする）・`set_rip_state(rip_id, ServerRipState)`・`set_server_edited(rip_id)`・`set_draft(rip_id, rev, sha256)`（Mac の前の送り直しが届いて応答だけ失われた状態を作る。`rip_draft` は本物と同じく `base_rev` が違えば 409 `draft_conflict { rev }`、同じハッシュなら 200）

- [ ] **Step 1: 失敗するテストを書く** — `rip_chunk_sends_offset_and_long_timeout`（偽の HTTP が `?offset=` と本文の長さを受ける）、`offset_conflict_maps_to_rip_error_with_received`、`connect_failure_is_network_error`（閉じたポート → `Error::Network`、文は「spindle との通信に失敗」で始まる）、`draft_conflict_carries_rev`、`access_challenge_on_chunk_is_access_login`（既存の Access の偽物で）、`rip_status_splits_batches_of_200`
- [ ] **Step 2: 落ちることを確かめる** — `cargo test -p spindle-agent --features fake --test server --test fake_rips`
- [ ] **Step 3: 実装する**
- [ ] **Step 4: 通す** — 同じコマンドと `cargo test -p spindle-agent --features fake`（既存の sync の試験が変わらず PASS）
- [ ] **Step 5: コミット** — `git -c commit.gpgsign=false commit -m "agent: Mac の取り込みを送る通信と、回線の失敗の区別"`

---

### Task 11: 送信の待ち行列（agent）

**Files:**
- Create: `agent/src/send/mod.rs`、`agent/src/send/state.rs`、`agent/src/send/manifest.rs`、`agent/src/send/queue.rs`
- Modify: `agent/src/rips/store.rs`（`DiscRecord` に `#[serde(default)] pub send: Option<SendState>`（`RECORD_VERSION` は 1 のまま）。`recover`（`recover_disc`）は `Queued` / `Sending` / `Publishing` を `Paused` にする）、`agent/src/rips/events.rs`（`LocalEvent` に `Send(SendView)` と `SendChanged { id: DiscId }`）、`agent/src/ui/events.rs`（`event_of` の網羅の match に event 名 `send`・`send_changed`）、`agent/src/lib.rs`（`pub mod send;`）
- Test: `agent/tests/send_queue.rs`

**Interfaces:**
- Consumes: Task 10、計画 4 の `StagingStore`（disc.json の書き込みは必ず `StagingStore::update`（盤ごとの鍵の中の読み・変更・書き）で行い、吸い出し・再照合の確定と互いの更新を消さない）/ `RipManager::busy_disc()`（吸い出し中か再照合中の盤）/ `DiscRecord` / `DraftFile` / `EventBus` / `sleep::hold` / `RipSidecar`、`spindle_cd::riplog::{render_log, render_cue, render_toc, companion_names}`
- Produces:
  - `state.rs`: `pub enum SendPhase { Queued, Sending, Publishing, Sent, Paused, Failed }`、`pub enum FailureKind { Network, AccessLogin, VerifyMismatch, NoSpace, Conflict, Server, NotPaired }`、`pub struct SendFailure { pub kind: FailureKind, pub message: String }`、`pub struct FileHash { pub name: String, pub size: u64, pub mtime_ns: i64, pub sha256: String }`、`pub struct SendState { pub rip_id: String, pub generation: Option<u32>, pub phase: SendPhase, pub failure: Option<SendFailure>, pub resend: bool, pub last_status: Option<RipStatus>, pub checked_at: Option<i64>, pub record_gone_at: Option<i64>, pub publish_draft_sha256: Option<String>, pub confirmed_draft: Option<ConfirmedDraft>, pub hashes: Vec<FileHash> }`、`pub struct ConfirmedDraft { pub generation: u32, pub rev: u64, pub sha256: String }`（**サーバが持っていると答えた**下書きの版とハッシュだけ。`SendState` ごと `rip_id` に結びつき（`current_send`）、さらにサーバの世代に結びつける。`publish_draft_sha256` は公開の要求を送る前に永続化する「送ろうとした下書き」で、届いた証拠にはしない）。`SendState` に `pub last_order: Option<(u32, u64, u8)>`（最後に反映した状態の `status_order`）。どれも `Debug, Clone, PartialEq, Eq, Serialize, Deserialize`（`DiscRecord` が Eq）。
  - 状態の反映の規則（`state.rs` の純粋関数。送信の経路・下見・Task 12 の `refresh_status` のすべてがこれだけを通す）: `pub fn status_order(s: &RipStatus) -> (u32, u64, u8)` = （`generation`（無ければ 0）, `seq`, 状態の段（Receiving 0 < PendingApproval 1 < Approved 2 < Placed 3。Discarded / Unconfirmed は 1））。`pub fn apply_status(st: &mut SendState, s: &RipStatus, now: i64) -> bool`: `Unknown` は F26 の規則（`last_status` が Placed / Approved なら保って `record_gone_at`、それ以外は反映）。それ以外は `status_order(s) < last_order` なら捨てる（遅れて届いた古い応答。正規の再開・却下はサーバが `seq` を上げるので新しい側になる）。反映したら `last_status`・`last_order`・`checked_at` を書き `record_gone_at` を消す。同じ `seq` の中で段が下がる正規の遷移（配置の失敗で approved → failed）は捨てられるが、残るのは送れない側（Approved）なので安全側。`pub fn apply_draft(st: &mut SendState, generation: u32, rev: u64, sha256: &str)`: `confirmed_draft` が無い・世代が古い → 置き換える（世代が変われば rev は 1 から数え直すので rev は比べない）、同じ世代で rev が大きい → 置き換える、それ以外（古い世代・同じ世代で rev が同じか小さい）→ 何もしない
  - `pub fn current_send(r: &DiscRecord) -> Option<&SendState>`（`send.rip_id == r.rip_id` のときだけ Some。再照合の修復で `rip_id` が変わった後の古い送信の状態は無いものとして扱い、enqueue で作り直す）
  - `manifest.rs`: `pub fn build_manifest(store: &StagingStore, r: &DiscRecord, cached: &[FileHash]) -> Result<(RipManifest, Vec<FileHash>)>`（sha256 は大きさと mtime が同じなら覚えた値を使う）、`pub fn build_publish(store: &StagingStore, r: &DiscRecord, d: &DraftFile, generation: u32) -> Result<PublishRequest>`（今の成果物の世代 `a<artifacts>/` の spindle-inbox.json の記録と今の下書きから、同梱ファイルの本文をメモリの上で描いて要求に載せる。ステージングのファイルは書き換えない（計画 4 の世代の規則を崩さない）。`RipEntry.metadata = d.metadata`、`log = companion_names(disc_no, disc_count).log`）
  - `queue.rs`: `pub struct SendView { pub active: Option<DiscId>, pub queued: Vec<DiscId>, pub done_in_run: usize, pub total_in_run: usize, pub bytes_sent: u64, pub bytes_total: u64, pub bytes_per_sec: Option<u64>, pub eta_secs: Option<u64>, pub blocked: Option<FailureKind> }`（速度は整数のバイト/秒。`LocalEvent` は `PartialEq, Eq` を derive しているので、`Send(SendView)` に載る型も f64 を持たず Eq を保つ）、`pub struct SendLocks`（盤ごとの `Arc<std::sync::Mutex<()>>` の表。`SendQueue::locks() -> SendLocks` で Task 12 の `send_draft` と共有する。1 枚の送信（begin → チャンク → 照合待ち → 公開）と下書きの送り直しは、どちらも盤の鍵を持ったまま行い、同じ盤の通信を重ねない）、`pub struct SendQueue`、`impl SendQueue { pub fn new(cfg: SendConfig) -> Arc<Self>; pub fn spawn(self: &Arc<Self>, shutdown: CancellationToken) -> JoinHandle<()>; pub fn enqueue(&self, ids: &[DiscId], resend: bool) -> Result<(), SendError>; pub fn stop(&self); pub fn resume(&self, ids: Option<&[DiscId]>) -> Result<(), SendError>; pub fn view(&self) -> SendView; pub async fn wait_idle(&self) }`、`pub struct SendConfig { pub store: Arc<StagingStore>, pub server: Arc<ServerFactory>, pub events: EventBus, pub busy: Arc<dyn Fn() -> Option<DiscId> + Send + Sync>, pub retry_delays: Vec<Duration> }`（`ServerFactory` は `agent::ui` の `Box<dyn Fn() -> Result<Box<dyn Server>> + Send + Sync>`。`busy` は本番は `RipManager::busy_disc`（配線は Task 12）。`retry_delays` は本番は 2・5・10 秒、試験は空。`Server` は blocking で `Send` とは限らないので、1 枚分の通信は `spawn_blocking` の中で factory から作って使う）
  - 出来事: 盤ごとの送信の状態が変わったら（`StagingStore::update` で `send` を書いた後）状態を持たない `LocalEvent::SendChanged { id }` を流す（受け手はその盤を取り直す。計画 4 の `DraftSaved` と同じ理由で、送信の経路は `LocalEvent::Disc` を流さない: 複数の書き手の Disc は順序が逆転しうる）。待ち行列の進み具合は `LocalEvent::Send(SendView)` を待ち行列のタスクだけが流す（1 秒に 1 回まで。相の変わり目は必ず流す）
  - `pub enum SendError { NotDone, Busy, NotFound, AlreadyPlaced }`（`current_send` の最後に確かめた状態（`last_status.state`）が `Placed` / `Approved` の盤は、`record_gone_at` の有無にかかわらず、`enqueue` と `resume` で `resend` を問わず `AlreadyPlaced`（サーバの受信記録が整理済みだと begin が新しい件を作り、Library にある盤がもう一度 Inbox に入るため）。サーバで再開・却下されて状態が変わった盤は、「状態を更新」（Task 12 の `refresh_status`）で `last_status` が新しくなってから送れる。取り込みが終わっていない盤は `NotDone`、`busy()` が返す盤（吸い出し / 再照合中）は `Busy`。送り始めの直前にも `busy()` を見直す）

1 枚の送り方:

```text
最初の 1 枚の前に rip_status（待ち行列の全 rip_id）で下見: AccessLogin なら blocked = AccessLogin で止まる（データを送る前に小窓を出せる）。
  下見の答えは Task 12 の `refresh_status` と同じ規則で盤ごとに `last_status` に反映し（Unknown でも Placed / Approved を下げず `record_gone_at` を入れる）、
  反映後に `last_status` が Placed / Approved の盤は begin を呼ばず待ち行列から外して `SendFailure { kind: Conflict, message: "サーバで承認済み・配置済みのため送れません" }`
  （送り始めの直前にも同じ検査をする）
1 枚の送信は、その盤の `SendLocks` の鍵を取ってから disc.json と下書きを読み直して始める
PowerAssertion を待ち行列が動いている間だけ持つ
rip_begin(BeginRequest { manifest, resend }):
  Receiving   → ファイルごとに received から AGENT_CHUNK ずつ rip_chunk。速度は直近 10 秒の移動平均、残り = 残りのバイト / 速度
                Error::Rip(offset, received) → その位置から続ける
                Error::Network → retry_delays の間隔でやり直し、尽きたら Failed(Network)「回線が切れました」
                Error::AccessLogin → Paused + Failed(AccessLogin)、待ち行列全体を blocked = AccessLogin で止める（後ろの盤は Queued のまま）
                Error::Rip(no_space) → Failed(NoSpace)
  最後のチャンクの後: rip_status を 2 秒おきに問い合わせて照合を待つ（画面は「サーバで照合中」。要求は短く、待つのは agent の側）。
                failed のファイルがあれば Failed(VerifyMismatch)「サーバでの照合が一致しませんでした（<file>）」
  全ファイル Verified → Publishing: publish_draft_sha256 = draft_sha256(今の下書き) を disc.json に書いてから rip_publish(build_publish)
                → 応答の status を apply_status、status.draft を apply_draft(status.generation, ..) → Sent
                → 応答が失われた（Network）: 次の begin が既存を返す。そのときも confirmed_draft は**応答の status.draft の値を apply_draft で**反映する（今の下書きでも
                  publish_draft_sha256 でもない）
  既存（PendingApproval / Approved / Placed）→ Sent。status.draft があれば apply_draft（無ければ confirmed_draft はそのまま）
  begin が新しい世代を返した（破棄の後の送り直し）→ SendState.generation を新しい世代にし、confirmed_draft と publish_draft_sha256 を None にする
  Discarded（resend: false）→ Sent のまま last_status に Discarded（画面が「送り直す」を出す）
  Unconfirmed（resend: false）→ Sent のまま last_status に Unconfirmed（送り直しは出さない）
誤りの写像（上に書いたもの以外）: Error::Rip の 409（offset 以外。still_in_inbox・already_placed・uncertain・rip_content_mismatch など）→ Failed(Conflict)、
  本文の message をそのまま。507 → Failed(NoSpace)。403 などほかの Error::Rip・Error::Server → Failed(Server)。
  Error::Stop（401 = pair し直し・トークンが無い）→ Failed(NotPaired) で待ち行列全体を止める
止める（stop）: 今のチャンクが返ったところで Paused（「送信を止めました（続きから送れます）」）。Queued は Paused に
各段で disc.json の send を StagingStore::update で書き、LocalEvent::SendChanged / Send を流す
```

- [ ] **Step 1: 失敗するテストを書く**（`FakeServer` と計画 4 の `rip_disc` で作った Done の盤。`flac` が要るものは `require_flac!`）

```rust
#[tokio::test] async fn sends_one_disc_at_a_time_in_order() { /* 2 枚 → FakeServer の受け取り順が盤ごとにまとまる */ }
#[tokio::test]
async fn resume_after_cut_continues_from_server_offset() {
    // cut_chunk_after(2)・retry_delays 空 → Failed(Network)。resume → 受け取りのバイト列がファイルと完全に一致し、重複の送信が無い
}
#[tokio::test]
async fn access_expiry_mid_send_pauses_queue() {
    // 2 枚。1 枚目の 3 チャンク目から AccessLogin → 1 枚目 Paused + Failed(AccessLogin)、2 枚目 Queued、view.blocked == Some(AccessLogin)
    // FakeServer の期限を戻して resume(None) → 1 枚目は続きから、2 枚目まで Sent
}
#[tokio::test] async fn preflight_access_login_blocks_before_any_bytes() { }
#[tokio::test] async fn verify_mismatch_marks_failed_and_resend_restarts_file() { /* verify_fail_once("01.flac") は received を 0 に戻す → 送り直すと 01.flac が 0 から全部もう一度送られる → Verified */ }
#[tokio::test] async fn waits_for_server_verification_by_polling() { /* verify_delay(3) → 公開は 3 回の問い合わせの後、チャンクの要求は増えない */ }
#[tokio::test]
async fn lost_publish_response_keeps_later_edit_dirty() {
    // 下書き A で公開 → lose_publish_response → 下書きを B に直す → 続きから送る → begin が既存を返す
    // → confirmed_draft.sha256 == sha(A)、summary の draft_dirty == true（B はまだ届いていない）。公開は 1 回
}
#[tokio::test] async fn stop_pauses_and_resume_continues() { }
#[tokio::test] async fn lost_publish_response_resend_marks_sent() { /* FakeServer は公開済みを返す → Sent、公開は 1 回、confirmed_draft は応答の値 */ }
#[tokio::test] async fn not_done_disc_cannot_be_enqueued() { }
#[test] fn recover_turns_sending_into_paused() { }
#[tokio::test] async fn busy_disc_is_refused() { /* busy が盤を返す → enqueue は Err(SendError::Busy) */ }
#[tokio::test] async fn send_state_survives_concurrent_commit() { /* 送信の update と、別スレッドの commit_generation 相当の update が重なっても send と artifacts の両方が残る */ }
#[tokio::test] async fn stale_send_state_after_rip_id_change_is_reset() { /* send.rip_id と r.rip_id が違う盤 → current_send は None、enqueue は新しい rip_id で作り直して 0 から送る */ }
#[tokio::test] async fn placed_disc_is_refused_even_without_refresh() { /* last_status = Placed（record_gone_at = None）、FakeServer の受信記録は消えている（Unknown）。refresh を挟まず enqueue(resend: true) と resume → どちらも Err(AlreadyPlaced)。待ち行列に積まれた後に Placed を知った場合も（下見で Unknown）begin を呼ばない。FakeServer の begin の呼び出しは 0 回・何も作られない。Approved でも同じ */ }
#[test] fn status_order_discards_older_and_accepts_reopen() { /* seq 5 の Placed の後に seq 4 の PendingApproval → 捨てる。seq 6 の PendingApproval（再開）→ 反映。新しい世代の Receiving → 反映 */ }
#[test] fn apply_draft_is_scoped_to_generation() { /* 世代 1 の rev 5 の後に世代 2 の rev 1 → 置き換わる。続けて遅れた世代 1 の rev 6 → 何もしない。同じ世代の rev 1 → 何もしない */ }
#[tokio::test] async fn send_emits_send_changed_not_disc() { /* 1 枚送る間に流れる出来事に LocalEvent::Disc が無く、SendChanged と Send がある */ }
```

- [ ] **Step 2: 落ちることを確かめる** — `cargo test -p spindle-agent --features fake --test send_queue`
- [ ] **Step 3: 実装する**
- [ ] **Step 4: 通す**（同じコマンド）
- [ ] **Step 5: コミット** — `git -c commit.gpgsign=false commit -m "agent: 選んだ盤を 1 枚ずつ、途切れても続きから送る"`

---

### Task 12: 状態の問い合わせ・下書きの送り直し・ローカルの API（agent）

**Files:**
- Create: `agent/src/send/status.rs`、`agent/src/ui/send_api.rs`
- Modify: `agent/src/ui/mod.rs`（`UiState` に `send: Arc<SendQueue>`、ルート。`run_ui` で受け取った `server_factory` を `Arc` に包み、SendQueue の `SendConfig.server` と、包み直した Box の `UiState.server_factory` で共有する（既存の呼び出し `(s.server_factory)()` は変えない）。`busy` は `services.rips` があれば `busy_disc`、無ければ常に None。`SendQueue::spawn(shutdown.clone())` を見張りと並べて回す）、`agent/src/ui/rips_api.rs`（下書きの PUT と再照合の制限）、`agent/src/rips/events.rs`（`DiscSummary.send: Option<SendSummary>`。`summary_of` が `current_send` から作る。詳細は `DiscDetail.summary` で同じものを返す）、`UiState` を組み立てる既存の試験（`agent/tests/ui.rs` の `env_with`、`agent/tests/ui_rips.rs` の 3 箇所）に `send` を足す
- Test: `agent/tests/ui_send.rs`

**Interfaces:**
- Produces:
  - `pub struct SendSummary { pub phase: SendPhase, pub failure: Option<SendFailure>, pub server_state: Option<ServerRipState>, pub bytes_sent: u64, pub bytes_total: u64, pub draft_dirty: bool, pub server_edited: bool, pub can_resend: bool, pub record_gone: bool }`（`current_send(r)` が None なら要約も None。`draft_dirty` = 今の下書きの `draft_sha256` != `confirmed_draft.sha256`（`confirmed_draft` が無ければ真）。`bytes_total` は `r.tracks[].size` の合計、`bytes_sent` は `last_status.files[].received` の合計（送信中の盤の刻々の値は `SendView`）。`server_edited` / `can_resend` は `last_status` から。`record_gone: bool` = `record_gone_at.is_some()`、真のとき `can_resend` は偽）
  - `status.rs`: `pub fn refresh_status(store: &StagingStore, server: &dyn Server, now: i64) -> Result<RefreshOutcome>`（送ったことのある盤の `rip_id` をまとめて問い合わせ、Task 11 の `apply_status` / `apply_draft` だけで `StagingStore::update` の中で反映する。問い合わせから反映までその盤の `SendLocks` の鍵を持つ（複数の盤は DiscId の順に取り、送信中で鍵が取れない盤は問い合わせから外す。その盤の状態は送信の経路が反映する）。`locks: &SendLocks` を引数に足す）、`pub enum RefreshOutcome { Updated(usize), AccessLogin }`、`pub fn send_draft(store: &StagingStore, server: &dyn Server, locks: &SendLocks, id: &DiscId) -> Result<DraftSent>`（その盤の `SendLocks` の鍵を持ったまま行う（複数のタブ・重複した POST が重ならない）。鍵を取った**後に** draft.json と disc.json を読み直し、その時点の最新の下書きを送る。`draft_conflict` の送り直しの前にも下書きを読み直し、送るのは常にその時点の最新の内容（古い内容で新しい版を作らない）。`confirmed_draft` の更新は `apply_draft(今の世代, 応答の rev, 送った sha256)` だけで行う（古い応答・古い世代で戻さない））、`pub enum DraftSent { Sent { rev: u64 }, ServerEdited, NotPending }`（`base_rev` は `confirmed_draft.rev`。成功したら `apply_draft(今の世代, 応答の rev, 送った sha256)`。`server_edited` の 409 は `ServerEdited`、`not_pending` は `NotPending`。`draft_conflict` は、mac の下書きを書けるのがこの端末だけなので「前の送り直しの応答が失われた」ことを意味する（サーバの人の編集は DB の下書き = `server_edited` になる）: 本文の `rev` を基点に 1 回だけ送り直し、それでも `draft_conflict` なら誤りとして返す）。`refresh_status` の Unknown の扱い（Placed / Approved を保って `record_gone_at`）と古い応答の棄却は `apply_status` の規則のとおり。`status.draft` があれば `apply_draft(status.generation, ..)` で反映し（古い世代・古い rev では戻さない）、書き換えた盤ごとに `LocalEvent::SendChanged` を流す
  - 局所の経路（`guard` の内側）:

```text
POST /api/local/send                     { ids: DiscId[], resend?: bool } → 202。409 not_done / busy / already_placed
POST /api/local/send/stop                → 202
POST /api/local/send/resume              { ids?: DiscId[] } → 202。409 already_placed（last_status が Placed / Approved の盤を含むとき）
GET  /api/local/send                     → SendView
POST /api/local/send/refresh             { quiet: bool } → 200 { updated } / 200 { access_login: true }（quiet のときは Access の
                                         誤りを 409 にせず、この形で返す。quiet でなければ既存の map_error の access_login 409）
POST /api/local/discs/{id}/draft/send    → 200 { rev } / 409 server_edited / not_pending / not_sent（`send_draft` に `s.send.locks()` を渡す）
```

  - 下書きの PUT（`rips_api::put_draft` / `save_draft`）の制限: `current_send` の `last_status.state` が `Approved` / `Placed` なら 409 `server_owned`（「サーバで承認済みのため Mac では直せません（Library の一括編集で直してください）」。disc.json で見るので下書きの鍵の前）。送信の状態がある盤で `base` を変える PUT（候補の選び直し）は 409 `sent`。画面は毎回 `base` を送るので、判定は `update_draft` の閉包の中で `body.base` が Some かつ今の `d.base` と違うときだけ（同じ `base` の PUT は通す）。どちらも `draft_conflict` とは別の code
  - 再照合（`rips_api::recheck`、`POST /api/local/discs/{id}/recheck`）の制限: `current_send` があり、`last_status` が `Discarded` / `Unknown` でなければ 409 `sent`（`last_status` が None の送信途中・`Unconfirmed` も 409）（送ったものと中身が食い違わないため。修復で中身が変わったら `rip_id` が変わるので、破棄の後は新しい取り込みとして送れる）。検査と送り始めの競合は SendQueue の送り始めの直前の `busy()` の見直しで覆う

- [ ] **Step 1: 失敗するテストを書く** — `send_requires_csrf_and_session`、`send_refresh_quiet_reports_access_login_without_409`、`draft_send_after_server_edit_reports_server_edited`、`delayed_refresh_does_not_erase_placed`（refresh A が seq 4 の PendingApproval を受けて遅れ、その間に refresh B が seq 5 の Placed を反映 → A の応答は捨てられ Placed のまま。さらに FakeServer の受信記録を消して下見 Unknown → begin を呼ばず AlreadyPlaced。A と B を並行に走らせたときは鍵で直列化されることも確かめる）、`resend_after_discard_resets_confirmed_draft`（世代 1 で rev 5 を確かめた盤を破棄の後に送り直す → 世代 2 の公開の rev 1 が confirmed になり `draft_dirty` は偽。遅れて届いた世代 1 の refresh は反映しない）、`concurrent_draft_sends_do_not_resurrect_older_draft`（下書き A を読んだ send_draft が FakeServer で遅れている間に B を保存して 2 本目の send_draft → 2 本目は 1 本目が終わるまで鍵で待ち、鍵を取ってから B を読む。到着が逆になるよう FakeServer で 1 本目の応答を遅らせても、サーバの最後の下書きは B、`confirmed_draft.rev` は減らない）、`draft_send_recovers_from_lost_response_conflict`（`set_draft(rip, 2, 別のハッシュ)`・Mac の confirmed は rev 1 → 409 draft_conflict { rev: 2 } → base 2 で送り直して Sent { rev: 3 }）、`draft_put_refused_after_approval`、`candidate_change_refused_after_send`（同じ `base` の PUT は通る）、`recheck_refused_after_send_unless_discarded`、`placed_disc_is_not_downgraded_when_server_record_is_gone`（`last_status` が Placed の盤で FakeServer が Unknown を返す → `last_status` は Placed のまま、要約は `record_gone: true`・`can_resend: false`、`POST /api/local/send`（`resend: true` でも）は 409 `already_placed`。Approved でも同じ。Discarded の盤で Unknown なら Unknown に書き換え `can_resend: true`）、`disc_summary_marks_draft_dirty_after_edit`
- [ ] **Step 2: 落ちることを確かめる** — `cargo test -p spindle-agent --features fake --test ui_send`
- [ ] **Step 3: 実装する**
- [ ] **Step 4: 通す** — 同じコマンドと `--test ui_rips --test ui`
- [ ] **Step 5: コミット** — `git -c commit.gpgsign=false commit -m "agent: 送った盤の状態の問い合わせと下書きの送り直し"`

---

### Task 13: 送信の画面（Web、ローカル）

**Files:**
- Create: `web/src/local/lib/send.ts`・`send.test.ts`、`web/src/local/AccessLoginDialog.tsx`、`web/src/local/SendPanel.tsx`
- Modify: `web/src/local/api.ts`（Task 12 の呼び出しと型。`DiscSummary.send`、`LocalEvent` に `{ type: 'send' } & SendView` と `{ type: 'send_changed'; id: string }`）、`web/src/local/useLocalEvents.ts`（`onSend(v: SendView)`・`onSendChanged(id)` の受け手と event 名 `send`・`send_changed`）、`web/src/local/useDiscs.ts`（`send_changed` は `draft_saved` と同じくその盤を取り直す。`SendView` を持ち、最初と resync・繋がったときに `GET /api/local/send` を取り直す）、`web/src/local/lib/discs.ts`（`discSections` に `sent` を足す: `done` で `send?.phase === 'sent'` の盤。送信途中・止めた・失敗の盤は `unsent` に残して状態を出す）、`web/src/local/DiscList.tsx`（未送信にチェックと「選んだものを送信」。未送信の節の見出しに「すべて選ぶ」のチェック（`selectAllState`。一部なら indeterminate、押すと選べる盤を全部選ぶ／全部外す）。全部を送るのは「すべて選ぶ」→「選んだものを送信」の 2 回。送信済みの節は `sendStateLabel`）、`web/src/local/DiscDetail.tsx`（送信の状態・失敗の理由と次の操作・「下書きを送り直す」・「サーバで編集済み」・承認後は下書きを読み取りだけ（読み取りだけの間は自動保存の列（`saveQueue`）に積まない）・送信後は候補を隠す。PUT の 409 `server_owned` / `sent` は `draft_conflict` と別に扱い、競合の保管（`conflictStore`）に入れず、盤を取り直して理由を出す）、`web/src/local/App.tsx`（帯に送信の要約と「送信を止める」、画面を開いたときに `send/refresh { quiet: true }`、「状態を更新」。小窓のログインは既存の `lib/accessLogin.ts`（`isAccessLogin`・`isToolMissing`・`showInstallGuide`）と `accessLogin()` を使い回す）

**Interfaces:**
- Produces（`send.ts`）:
  - `export function serverStateLabel(s: ServerRipState): string` — `receiving` 「サーバで受信中」、`pending_approval` 「サーバの Inbox で承認待ち」、`approved` 「サーバで承認済み（配置待ち）」、`placed` 「Library に配置済み」、`discarded` 「サーバで破棄」、`unconfirmed` 「サーバで確かめられません（配置済みか破棄かが分かりません）」、`unknown` 「サーバに記録がありません」。`export function sendStateLabel(s: SendSummary): string | null` — `record_gone` なら `serverStateLabel` に「（サーバの記録は整理済み）」を添える（例「Library に配置済み（サーバの記録は整理済み）」）、ほかは `serverStateLabel`
  - `export function failureView(f: SendFailure): { text: string; action: '続きから送る' | 'ログインして続ける' | '送り直す' | null }` — `network` → 「回線が切れました」/「続きから送る」、`access_login` → 「ログインの期限が切れました」/「ログインして続ける」、`verify_mismatch` → 「サーバでの照合が一致しませんでした」/「送り直す」（照合を待つ間は失敗ではなく、帯と盤に「サーバで照合中」）、`no_space` → 「サーバの空き容量が足りません」/「続きから送る」、`server` / `conflict` → 本文の message /「続きから送る」、`not_paired` → 「spindle と pair していません」/ null
  - `export function formatSpeed(bps: number | null): string`（`SendView.bytes_per_sec` は整数のバイト/秒）（例「1.2 MB/秒」。null は「—」）、`export function formatEta(secs: number | null): string`（「残り 約 3 分」「残り 1 分未満」）、`export function bandSendSummary(v: SendView): string | null`（例「送信中 2/5 枚 · 1.2 MB/秒 · 残り 約 3 分」。動いていなければ null）、`export function selectableForSend(d: DiscSummary): boolean`（Done で、送信の状態が無い・Paused・Failed・`can_resend`。`record_gone` なら偽）、`export function selectAllState(discs: DiscSummary[], selected: ReadonlySet<string>): 'none' | 'some' | 'all'`（未送信の節の選べる盤だけで数える。選べる盤が無ければ 'none'）

画面の流れ（設計「画面」の送信）:

- 一覧で未送信の盤にチェック →「選んだものを送信」→ 下見で Access が要れば小窓「Cloudflare へのログインが必要です」と「Cloudflare にログイン」（既存の `POST /api/local/access/login`。cloudflared が無ければ既存の入れ方の案内）→ ログインが済めば自動で `send/resume` を呼んで送信を始める。家の LAN では小窓は出ない
- 帯と一覧に進み具合・速度・残り時間。「送信を止める」で止めても次は続きから。送信中も取り込みと編集は続けられる
- 盤ごとの失敗は `failureView` の文とボタン（「続きから送る」→ `send/resume { ids: [id] }`、「ログインして続ける」→ 小窓 → resume、「送り直す」→ `send { ids: [id], resend: true }`）。Mac のファイルは消えない旨を小さく出す
- 送信済みの節は `serverStateLabel`。「サーバで破棄」には「送り直す」。`draft_dirty` かつ承認待ちかつ `server_edited` でなければ「下書きを送り直す」。`server_edited` なら「サーバで編集済み」（Mac の下書きは送れない）

- [ ] **Step 1: 失敗するテストを書く** — 各関数の文言と境界（`formatEta(59) === '残り 1 分未満'`、`bandSendSummary` が blocked のとき「ログインが必要です」を含む、`selectableForSend` が Reading の盤で偽、Discarded で `can_resend` なら真、`record_gone` なら偽、`sendStateLabel` の「（サーバの記録は整理済み）」、`selectAllState` が none / some / all と選べない盤を数えないこと）、`discs.test.ts` に `discSections` の `sent`（phase `sent` だけ、`paused` / `failed` は `unsent`）
- [ ] **Step 2: 落ちることを確かめる** — `cd web && npx vitest run src/local/lib/send.test.ts`
- [ ] **Step 3: 実装する**
- [ ] **Step 4: 通す** — `cd web && npx vitest run && npm run lint && npm run build`
- [ ] **Step 5: コミット** — `git -c commit.gpgsign=false commit -m "web: Mac の画面から選んだ盤を送り、サーバでの状態を出す"`

---

### Task 14: 通しの試験（agent → 本物のサーバの経路）

**Files:**
- Create: `tests/agent_rip_e2e.rs`（`tests/agent_support` の pair の補助を使い、本体の Router を 127.0.0.1 の TCP で立て、agent の `HttpServer`（`--insecure-http` 相当）で送る。`flac` が要るので `require_flac!`）

- [ ] **Step 1: 試験を書く** — `mac_rip_round_trip`: agent の `StagingStore` に計画 4 の `rip_disc`（フェイクのドライブと照会）で Done の盤を作る → `SendQueue` で送る → サーバの `GET /api/inbox` に `mac_rip` つきの件が 1 件、タグの TITLE が下書きの値 → Mac で曲名を直して `send_draft` → `GET /api/inbox` の提案の曲名が変わる → サーバで承認（`draft_rev` つき）→ `refresh_status` が `Approved` → Mac の下書きの PUT が 409 `server_owned`。途中で 1 回チャンクを落とす（サーバの前に置く小さな中継で 1 回だけ接続を切る）。もう 1 枚で照合の失敗から戻る道も通す: 中継が 1 回だけ 01.flac の 1 バイトを変える → 照合が Failed → agent の「送り直す」（begin → 問い合わせの `received == 0` から 01.flac を 0 から送る）→ Verified → 公開まで進む
- [ ] **Step 2: 通す** — Linux（Docker）: `cargo test --test agent_rip_e2e`
- [ ] **Step 3: コミット** — `git -c commit.gpgsign=false commit -m "test: Mac の取り込みの送信を本物のサーバの経路で通す"`

---

### Task 15: 仕様と判断の記録へ移す

**Files:**
- Create: `docs/decisions/D-124.md`、`docs/decisions/D-125.md`
- Modify: `docs/decisions/README.md`、`docs/spec/07-pipeline/11-device-delivery.md`（送信: 待ち行列・状態・Access・失敗と次の操作。「Mac での CD 取り込み」の API の表に `/api/local/send*`・`/draft/send`・下書きの PUT の 409 `server_owned` / `sent`・再照合の 409 `sent`、SSE の event 名に `send`・`send_changed`）、`docs/spec/05-library-layout.md`（Inbox 直下の `.spindle-macrip-<rip_id>/`。`.spindle-upload-<id>/` の行の隣）、`docs/spec/06-data-model.md` の GC の段落（受信記録の GC の区分。`GET /api/gc/preview` の区分も）、`docs/spec/07-pipeline/08-inbox.md`（Mac 由来の件: サイドカーの `mac`・下書きの重ね方・版・承認の `draft_rev`・「Mac で取り込み」の表示）、`docs/spec/09-http-api.md`（`/api/agent/rips/*`・`POST /api/inbox/:id/approve?draft_rev`・`GET /api/inbox` の `mac_rip`）、`docs/spec/12-ui/06-other-screens.md` の Inbox の節（出どころの表示と承認の 409）、`docs/spec/15-rust-modules.md`（`import/macrip/`・`gc/macrip.rs`・`spindle-cd::sendproto`・agent の `send/`）、`docs/spec/13-config.md`（受信が `[upload]` の上限と `[gc].retention_days` を使うこと）、`agent/README.md`（送信の操作）
- Delete: `docs/development/2026-12-08-mac-rip-send.md`（設計書は計画 6 が済むまで残す）

D-124 の要点: 受け口はアップロードの「タグで件に分ける」経路に乗せず 1 盤 = 1 件で公開／状態の正は受信記録のファイル（DB に表を作らない）／再送の状態機械の表／中身の id は音声（PCM の MD5・サンプル数）と TOC で決め、端末の uuid に結ぶ／sha256 と全デコードの役割分担／公開はタグ・サイドカーまで組み立ててから 1 回の rename・名前の衝突は ` (n)`／チャンク 8 MiB・自動のやり直し 3 回／受信記録の GC の規則／照合は要求の外（照合係・受信記録に永続化したファイルの状態・触れたときの復旧）／所有端末の検査を全経路で／照合の失敗の戻し（Resetting を先に永続化）／却下の記録を受信記録に残し（書く順序）、行が無い・作り直された pending の行より優先、確かめられないものは `Unconfirmed`（新しい世代を作らない）／「Library に配置済み」の表示の判定（計画 6 の証跡までは表示だけ）／却下: アップロードのマニフェストへの相乗り・DB の表・要求の中での全デコード（Cloudflare の 100 秒の上限）。
D-125 の要点: 実効の下書きは 1 つ（DB の保存済み > サイドカーの mac > 提案）、版はサイドカーの `mac.draft_rev`、Mac の更新と承認は同じトランザクションの直列化の中で版を確かめる、同じ内容の再送は成功、承認画面は編集の基点の版で承認する（一覧の取り直しで基点を進めない）、承認画面の 409 の文言、Mac はサーバが答えた下書きのハッシュだけを届いたとみなす、送信後は候補を選び直さない理由／却下: DB の列での版（DB を消すと失われ、ファイルが正の原則に反する）・承認画面での自動マージ。

- [ ] **Step 1: 書く**
- [ ] **Step 2: 確かめる** — 文書のリンクが実在するファイルを指すこと
- [ ] **Step 3: コミット** — `git -c commit.gpgsign=false commit -m "D-124・D-125: Mac の取り込みの送信と下書きの版を仕様と判断の記録へ移す"`
