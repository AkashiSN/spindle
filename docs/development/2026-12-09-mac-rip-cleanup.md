# 計画 6: Mac 側の後始末 Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Library に同じ音声が実ファイルで揃ったとサーバで確かめた盤と、人が「Mac からも消す」を選んだサーバで破棄済みの盤を、Mac のステージングから「削除待ち」へ移し、保持期間の後に消す（期間中は戻せる）。

**Architecture:** サーバに `POST /api/agent/library/audio` を足し、盤の全トラックの PCM MD5 について Library の active な行の実ファイルを fsroot で開いて音声ハッシュを計算し直し、`verified` / `absent` / `unconfirmed` を返す（受信記録に依らないので、送っていない盤にも使える）。agent は状態の問い合わせの後と送信の一巡の後に、配置済み・`already_placed` の盤だけをこの API で確かめ、`verified` なら `<state_dir>/rips/<id>/` を `<state_dir>/trash/<id>-<epoch>/` へ rename する。物理削除は保持期間の後の掃除だけが行う。

**Tech Stack:** Rust（axum・rusqlite・tokio。サーバ・`spindle-cd`・`agent-proto`・`spindle-agent`）、React + TypeScript（`web/src/local`）、vitest。

**Spec:** `docs/development/2026-12-08-mac-rip-design.md`「### 6. Mac 側の後始末」と「設計者の判断で決めたこと」、および利用者の決定（2026-12-09。下の「利用者の決定」。**設計書と違う所はこちらが正**）。

### 利用者の決定（2026-12-09）

1. 消してよい証拠は**音声の一致**で判定する。取り込み id のタグや記録は Library に書かない。盤の全トラックの PCM MD5 について、Library の active なトラック（`audio_md5` 一致）の**実ファイルが存在し、ファイルから読んだ音声ハッシュも一致する**ことまで確かめる。同じ PCM のトラックを含む盤（MD5 の重複）は決めない（消さない）。分からない・届かない・DB を失った場合は消さない
2. サーバで配置済みと確かめられた盤は自動で「削除待ち」に移し、保持期間（既定 7 日）の後に消す。期間中は「戻す」ができる。一覧に「Mac から消す予定（残り n 日・戻す）」を出す
3. 送っていない盤でも、begin が 409 `already_placed` で断った盤（`FailureKind::AlreadyPlaced`）は、1 の判定を通れば同じく削除待ちに移す
4. サーバで破棄された盤は自動では消さない。「Mac からも消す」で削除待ちに移し、保持期間の後に消す
5. 消す単位は `<state_dir>/rips/<id>/` の盤一式。削除待ちへは rename（論理削除）。物理削除は保持期間の後だけ。CLAUDE.md の物理削除の禁止の新しい明示の例外として D-126 を足す

### 設計書と違う決定

- **配置の証跡**: 設計 §6 は「取り込み id → 全トラックの音声ハッシュ」の記録を Library に残すとしていた。利用者の決定 1 で**記録を作らない**。Library の実ファイルの音声だけで判定する（DB を作り直しても走査で `audio_md5` が戻るので判定できる。記録は SMB のリネーム・外部の編集に追随させる仕組みが要り、壊れても気づけない）
- **配置済みの盤**: 設計 §6 は「Library に配置済みになったら消す」（即時）。利用者の決定 2 で**削除待ち → 保持期間の後**に変える。破棄済みの「Mac からも消す」と同じ仕組みに揃う
- **送っていない盤**: 設計は送った盤だけを対象にしていた。利用者の決定 3 で begin の `already_placed` の盤も対象にする。そのため確認の API は状態の問い合わせ（受信記録が要る）と別にする
- **照合で採らなかった方式の成果物**（設計 §6 の最後）: 盤一式（`a<N>/` の全世代・`abandoned-*`）をまとめて移すので、個別の扱いは要らない

### 計画者の判断（利用者の確認待ち）

- **A. 保持期間はサーバの `[gc].retention_days` を写す**。`GET /api/agent/rip-settings` に `trash_retention_days` を足し、`cd/rip-settings.json` に持つ（「ライブラリを更新」のとき取る。無ければ 7）。期間は掃除の時点の値で `trashed_at` から数える（移した時点で固定しない）。理由: 「サーバの GC と同じ」を 1 か所の設定で保つ。agent の定数にしない
- **B. 「戻す」と再び自動で移さない**。戻すと `disc.json` に `keep_rip_id`（その時の `rip_id`）を書き、同じ `rip_id` の間は自動では削除待ちに移さない（戻した直後の黙った状態の問い合わせでまた移る、を防ぐ）。「Mac からも消す」は人の操作なので妨げない。照合し直しで `rip_id` が変われば外れる
- **C. 削除待ちの盤は「取り込み済みの盤」に数えない**。同じ盤を入れ直すと自動で吸い出しが始まる（`find_by_toc` は `rips/` だけを見る）。Library にある盤は目録で「ライブラリにあります」と分かるため
- **D. 自動の確認はサーバへの通信が既にある時機だけ**: 状態の問い合わせ（画面を開いたときの黙った問い合わせを含む）の後と、送信の待ち行列の一巡の後。起動時には通信しない（起動時は削除待ちの掃除だけ）
- **E. 確認は 1 盤 1 要求、MD5 は 99 個まで**（CD のトラック数の上限）。WAV / AIFF / ALAC の Library の行はデコードして確かめる（走査が `audio_md5` を求めたのと同じ関数）。非可逆の行は確かめられない扱い
- **F. 「Mac からも消す」は最後に確かめた状態が「サーバで破棄」の盤だけ**（「サーバに記録がありません」「確かめられません」・取り込みに失敗した盤には出さない）
- **G. 確かめられなかった理由を盤に残す**: `absent` / `unconfirmed` のときは `send.library_check` に書き、画面に「Library の実ファイルで確かめられないため、Mac に残しています」などを出す（黙って残ると、なぜ消えないか分からない）

## Global Constraints

- CLAUDE.md の不変条件・禁止事項。特に「ファイルが正」「パスは識別子ではない」「ファイルを排他ロックしない」「生 SQL 文字列の組み立ての禁止（値はバインド）」「物理削除の禁止（例外は D-95 と、この計画の D-126 だけ）」
- サーバのファイルは root の dirfd から `openat2(RESOLVE_BENEATH | RESOLVE_NO_SYMLINKS)`（`RootDir::open_file`）で開く。パス文字列を結合して開かない
- サーバのハンドラのブロッキング処理（ファイル・デコード）は `spawn_blocking`。DB は `state.db.read`
- 非テストコードで `unwrap()` / `expect()` / `panic!()` を使わない
- agent の盤の書き込みは `StagingStore` の盤ごとの鍵（プロセス内の Mutex）の中。ファイルの排他ロックは使わない
- 削除待ちへは rename だけ（`<state_dir>/rips` と `<state_dir>/trash` は同じファイルシステム）。物理削除（`remove_dir_all`）は保持期間を過ぎた削除待ちの掃除だけが行う
- 迷ったら消さない: 回線の失敗・Access のログイン待ち・`absent`・`unconfirmed`・読めない `disc.json` は、どれも盤を `rips/` に残す
- 文言は日本語。画面の既存の言い回し（「サーバで破棄」「Library に配置済み」「送り直す」）に合わせる
- 保持期間の既定は 7 日（`[gc].retention_days` の既定と同じ）。1 未満の値は 1 として扱う
- 確認の API の MD5 の上限は 99（`LIBRARY_AUDIO_MAX`）

## Review Focus

- **SMB でリネームされ走査がまだの Library のファイル**（行の `rel_path` が古い）: ファイルが無いので `unconfirmed`、盤は残る。Task 1 の `unconfirmed_when_library_file_deleted_but_row_active` が押さえる
- **同じ PCM のトラックを含む盤**（無音のトラックが 2 本など）: 何が Library にあっても消さない。Task 1 の `duplicate_md5_in_request_is_unconfirmed`（ファイルを読まずに決める）と Task 3 の fake の重複の扱い
- **「戻す」の直後に画面が黙って状態を問い合わせる**: また削除待ちに移してはならない。Task 3 の `restored_disc_is_not_auto_trashed_again`
- **下書きの編集中にその盤が削除待ちに移る**: 下書きの保存は 404 で断られ、agent は落ちない。画面は選択を外す。Task 4 の `put_draft_after_trash_is_404`
- **削除待ちの置き場に symlink や壊れた `trash.json` がある**: symlink の先は消さない。`trash.json` が読めなくても名前の時刻で期限を判断する。Task 2 の `purge_skips_symlink_entries` / `purge_uses_key_epoch_when_note_broken`

---

## ファイルの地図

| ファイル | 役割 |
|---|---|
| `spindle-cd/src/sendproto.rs` | 確認の API の型（`LibraryAudioRequest` / `LibraryAudio` / `LibraryAudioResponse`・`LIBRARY_AUDIO_MAX`） |
| `agent-proto/src/lib.rs` | `RipSettings.trash_retention_days` |
| `src/import/macrip/library_audio.rs`（新規） | MD5 の読み取り・判定の純粋関数・Library のファイルの音声ハッシュ |
| `src/db/tracks.rs` | active な行の `(audio_md5, rel_path)` を MD5 で引く |
| `src/import/scanner.rs` | `lossless_md5` を `pub(crate)` にする（同じ関数で確かめる） |
| `src/api/agent_rips.rs`・`src/api/agent.rs` | ハンドラとルート、`rip-settings` の値 |
| `agent/src/rips/trash.rs`（新規） | 削除待ちの置き場（移す・一覧・戻す・掃除） |
| `agent/src/rips/store.rs` | `keep_rip_id`、盤の 2 つの鍵を取る口 |
| `agent/src/send/cleanup.rs`（新規） | 自動で移す盤の判定・サーバでの確認・「Mac からも消す」 |
| `agent/src/send/state.rs`・`agent/src/send/queue.rs`・`agent/src/send/status.rs` | `library_check`、一巡の後の確認、鍵の口の公開 |
| `agent/src/server.rs`・`agent/src/server/fake.rs` | `Server::library_audio` |
| `agent/src/ui/trash_api.rs`（新規）・`agent/src/ui/mod.rs`・`agent/src/ui/send_api.rs`・`agent/src/rips/events.rs` | ローカル API・掃除のタスク・SSE |
| `web/src/local/lib/trash.ts`（新規）ほか `web/src/local/*` | 文言と判定の純関数、一覧・送信の操作 |

---

### Task 1: サーバの確認の API（`POST /api/agent/library/audio`）と保持期間の写し

**Files:**
- Modify: `spindle-cd/src/sendproto.rs`
- Modify: `agent-proto/src/lib.rs`（`RipSettings`）、`agent/src/rips/settings.rs` の試験の構造体リテラル
- Create: `src/import/macrip/library_audio.rs`、Modify: `src/import/macrip/mod.rs`（`pub mod library_audio;` と再輸出）
- Modify: `src/import/macrip/status.rs`（`manifest_md5s` の 16 進の読み取りを `library_audio::parse_md5_hex` に寄せる）
- Modify: `src/db/tracks.rs`、`src/import/scanner.rs`
- Modify: `src/api/agent_rips.rs`、`src/api/agent.rs`
- Create: `tests/agent_library_audio.rs`（`#![cfg(target_os = "linux")]`）

**Interfaces:**
- Produces（`spindle_cd::sendproto`）:
  - `pub const LIBRARY_AUDIO_MAX: usize = 99;`
  - `pub struct LibraryAudioRequest { pub pcm_md5s: Vec<String> }` — 1 ファイル 1 要素（重複を畳まない。要素数がファイル数）。16 進 32 桁
  - `#[serde(rename_all = "snake_case")] pub enum LibraryAudio { Verified, Absent, Unconfirmed }`
  - `pub struct LibraryAudioResponse { pub audio: LibraryAudio }`
- Produces（`agent_proto::RipSettings`）: `#[serde(default = "default_trash_retention_days")] pub trash_retention_days: u32`（既定 7。`Default` も 7）
- Produces（サーバ内）:
  - `library_audio::parse_md5_hex(s: &str) -> Option<[u8; 16]>`
  - `library_audio::parse_pcm_md5s(list: &[String]) -> Result<Vec<[u8; 16]>, MacRipError>` — 順と重複を保つ。空・`LIBRARY_AUDIO_MAX` 超・不正な 16 進は `BadRequest`
  - `pub struct LibraryRow { pub md5: [u8; 16], pub rel_path: String }`
  - `library_audio::decide(md5s: &[[u8; 16]], rows: &[LibraryRow], file_md5: &mut dyn FnMut(&str) -> Option<[u8; 16]>) -> LibraryAudio`
  - `library_audio::library_file_md5(library: &RootDir, rel_path: &str) -> Option<[u8; 16]>`
  - `db::tracks::active_rel_paths_by_audio_md5(conn: &Connection, md5s: &[[u8; 16]]) -> Result<Vec<([u8; 16], String)>>`
  - `scanner::lossless_md5`（`pub(crate)` にするだけ。拡張子から `Codec::from_extension` で codec を決めて呼ぶ）

`decide` の規則（この順。CLAUDE.md の同一性解決に当たるので単体試験必須）:
1. `md5s` に重複がある → `Unconfirmed`（`file_md5` を呼ばない）
2. どれか 1 つでも active な行が無い MD5 がある → `Absent`（`file_md5` を呼ばない）
3. MD5 ごとに、その MD5 の行を `rel_path_key` の順に `file_md5` で読み、`Some(m)` で `m == md5` の行が 1 つあれば確かめた。どれも合わなければ（無い・読めない・違う・`None`）→ `Unconfirmed`（そこで打ち切る）
4. 全部確かめた → `Verified`

`library_file_md5`: `RelPath::parse` に失敗・`open_file` の失敗（無い・symlink・外へ出る）・可逆でない・STREAMINFO 未設定 → `None`。ファイルは読むだけ（ロックしない）。

ハンドラ `pub async fn library_audio(State, Extension(dev), Result<Json<LibraryAudioRequest>, JsonRejection>) -> Result<Response, Fail>`: `state.library` が無ければ 503 `library_unavailable`。読み取り → 重複なら DB を引かずに `unconfirmed` → `state.db.read` で行を引く（`IN (?1, …)` はバインド。重複を除いた MD5 を渡す）→ `spawn_blocking` で `decide` と `library_file_md5` → 200 `{ audio }`。結果は `tracing::info!`（端末名・ファイル数・結果）。ルートは `src/api/agent.rs` の `/api/agent` の Router に `.route("/library/audio", post(agent_rips::library_audio))`（同じ Bearer の guard の内側）。

`rip_settings` は `trash_retention_days: state.config.gc.retention_days` を返す。

- [ ] **Step 1: 単体試験を書く（`src/import/macrip/library_audio.rs` の `#[cfg(test)]`。macOS でも走る）**

```rust
#[test] fn verified_when_every_md5_has_matching_file()      // 2 MD5・各 1 行・file_md5 が一致 → Verified
#[test] fn absent_when_any_md5_has_no_row()                  // assert_eq!(decide(..), Absent); 呼ばれた回数 == 0
#[test] fn unconfirmed_when_file_missing_or_different()      // file_md5 が None → Unconfirmed、別の値 → Unconfirmed
#[test] fn duplicate_md5_in_request_is_unconfirmed()          // [a, a] → Unconfirmed; 呼ばれた回数 == 0
#[test] fn second_copy_confirms_when_first_is_missing()       // 同じ MD5 の 2 行、1 行目 None・2 行目一致 → Verified
#[test] fn parse_rejects_bad_hex_empty_and_over_max()         // "zz.."・"ABC"（長さ違い）・空・100 個 → Err(BadRequest); [a, a] は Ok(len 2)
```

- [ ] **Step 2: 失敗を確かめる** — Run: `cargo test -p spindle --lib library_audio` / Expected: コンパイルエラー（未定義）

- [ ] **Step 3: `sendproto` の型・`parse_*`・`decide`・`library_file_md5`・DB の関数を実装し、`status.rs` の 16 進の読み取りを寄せる**

- [ ] **Step 4: 単体試験が通る** — Run: `cargo test -p spindle --lib library_audio` / Expected: 6 passed

- [ ] **Step 5: 結合試験を書く（`tests/agent_library_audio.rs`）**

FLAC は `tests/macrip_status.rs` の `flacs()` と同じく `flac` コマンドで作り、`spindle::media::fingerprint::flac_streaminfo_md5` で期待値を取る。行は `tests/macrip_status.rs:356` の `insert_track` にならって `tracks` に直接入れる（`audio_md5`・`rel_path`・`missing_since`）。App は `App::with_roots()`、端末は `create_iphone` + `pair`。

```rust
#[tokio::test] async fn library_audio_requires_bearer()                   // 401
#[tokio::test] async fn verified_with_real_flac_in_library()             // 2 ファイル → 200 {"audio":"verified"}
#[tokio::test] async fn unconfirmed_when_library_file_deleted_but_row_active()
#[tokio::test] async fn unconfirmed_when_file_streaminfo_differs_from_row()
#[tokio::test] async fn absent_when_row_missing_since_set()              // 論理削除の行は数えない
#[tokio::test] async fn absent_after_db_loss()                           // tracks が空（ファイルはある）→ absent
#[tokio::test] async fn symlinked_library_file_is_not_followed()         // 行のパスが Library の外の FLAC への symlink → unconfirmed
#[tokio::test] async fn bad_request_on_empty_or_over_max()               // [] と 100 個 → 400 bad_request
#[tokio::test] async fn rip_settings_reports_trash_retention_days()      // with_config("[gc]\nretention_days = 3") → 3
```

- [ ] **Step 6: Linux で通す**（下の「Linux での試験」）。Run: `linux-test.sh HEAD --test agent_library_audio --test macrip_status --test agent_rips_api` / Expected: `FMT_EXIT=0` `CLIPPY_EXIT=0` `TEST_EXIT=0`、`failed=0`

- [ ] **Step 7: macOS で通す** — Run: `cargo fmt --check && cargo clippy --workspace --all-targets -- -D warnings && cargo test -p spindle-agent --features fake rips::settings` / Expected: 成功（`RipSettings` のリテラルを直した後）

- [ ] **Step 8: Commit** — `git commit -m "サーバ: Library の実ファイルで盤の音声を確かめる API を足す"`

---

### Task 2: agent の削除待ちの置き場（`TrashStore`）

**Files:**
- Create: `agent/src/rips/trash.rs`、Modify: `agent/src/rips/mod.rs`
- Modify: `agent/src/rips/store.rs`（`keep_rip_id`・鍵の口・`rips/` の fsync の口）
- Create: `agent/tests/rip_trash.rs`

**Interfaces:**
- Consumes: `StagingStore`・`DiscRecord`・`DiscId`・`write_durable`
- Produces（`agent/src/rips/store.rs`）:
  - `DiscRecord` に `#[serde(default)] pub keep_rip_id: Option<String>` — 利用者が削除待ちから戻した取り込み。この `rip_id` の間は自動で削除待ちに移さない（`RECORD_VERSION` は 1 のまま）
  - `pub(crate) fn with_disc_locks<T>(&self, id: &DiscId, f: impl FnOnce() -> Result<T>) -> Result<T>` — `disc.json` の鍵 → `draft.json` の鍵の順に取って `f` を呼ぶ（この順の逆に入れ子にする所が無いことを実装時に確かめる）
- Produces（`agent/src/rips/trash.rs`）:
  - `#[serde(rename_all = "snake_case")] pub enum TrashReason { Placed, AlreadyPlaced, Discarded }`
  - `pub struct TrashNote { pub version: u32, pub id: DiscId, pub rip_id: String, pub reason: TrashReason, pub trashed_at: i64, pub album: String, pub album_artist: String, pub track_count: usize, pub bytes: u64, pub verdict: Option<VerdictSummary> }`（`TRASH_NOTE_VERSION = 1`）
  - `pub struct TrashKey(String)` + `TrashKey::parse(&str) -> Option<TrashKey>`（`^[0-9a-f]{16}-[0-9]{1,19}(-[1-9][0-9]?)?$`）・`disc_id()`・`epoch()`
  - `pub enum TrashListed { Ok { key: TrashKey, note: TrashNote }, Broken { key: Option<TrashKey>, dir: String, reason: String } }`
  - `pub enum TrashError { NotFound, Refused(String), Conflict, Io(Error) }`
  - `pub struct TrashStore` / `TrashStore::new(state_dir: &Path)`
  - `move_disc(&self, store: &StagingStore, id: &DiscId, reason: TrashReason, now: i64, allow: impl FnOnce(&DiscRecord) -> std::result::Result<(), String>) -> std::result::Result<TrashKey, TrashError>`
  - `list(&self) -> Result<Vec<TrashListed>>`（新しい順）
  - `restore(&self, store: &StagingStore, key: &TrashKey) -> std::result::Result<DiscId, TrashError>`
  - `purge_expired(&self, now: i64, retention_days: u32) -> Result<Vec<TrashKey>>`
  - `pub fn purge_at(trashed_at: i64, retention_days: u32) -> i64`（`trashed_at + max(1, days) * 86_400`）

置き場:

```text
<state_dir>/trash/<disc id>-<trashed_at>[-<n>]/   盤のディレクトリを rename したもの（disc.json・draft.json・a<N>/・abandoned-*・tmp/）
  trash.json   TrashNote（rename の前に盤のディレクトリへ書く）
```

`move_disc` の手順（`with_disc_locks` の中）: `load`（無ければ `NotFound`）→ `allow(&r)`（`Err(m)` は `Refused(m)`。何も書かない）→ `trash.json` を盤のディレクトリへ `write_durable` → `trash/` を作る → 名前を決める（あれば `-2`〜`-99`）→ `rename(rips/<id>, trash/<key>)` → `rips/` と `trash/` を fsync。`trash.json` を書いた後・rename の前に止まっても、盤は `rips/` に残り（`list` は知らないファイルを無視する）、次の `move_disc` が書き直す。

`restore`: `trash/<key>` が無ければ `NotFound`、`rips/<id>` があれば `Conflict`（どちらも触らない）→ 削除待ちの `disc.json` が読めれば `keep_rip_id = Some(rip_id)` を書く（そのパスの鍵の中で `write_durable`。読めなければ書かずに続ける）→ rename で戻す → `trash.json` を消す（無ければ無視）→ 両方を fsync。

`purge_expired`: 期限は `trash.json` の `trashed_at`、読めなければ名前の時刻。`symlink_metadata` がディレクトリでない（symlink を含む）項目と、名前が `TrashKey` でない項目は消さない。1 件の失敗は警告して続ける。

- [ ] **Step 1: 試験を書く（`agent/tests/rip_trash.rs`）**

```rust
#[test] fn move_then_list_shows_note_and_disc_is_gone_from_store()  // store.list() に id が無い; list の note.reason == Placed, album・bytes が disc と一致
#[test] fn move_includes_all_generations_and_abandoned_dirs()      // a1/・a2/・abandoned-a3-1/・draft.json が trash/<key>/ の下にある
#[test] fn move_refused_by_guard_leaves_disc_in_place()            // Err(Refused); rips/<id>/ はそのまま、trash.json も無い
#[test] fn restore_puts_disc_back_with_keep_rip_id()               // store.load(id).keep_rip_id == Some(rip_id); trash は空; trash.json が残らない
#[test] fn restore_conflict_when_id_exists()                        // Err(Conflict); 両方残る
#[test] fn purge_removes_only_expired()                             // 7 日: trashed_at = now - 7*86400 は消える、now - 7*86400 + 1 は残る
#[test] fn purge_uses_key_epoch_when_note_broken()                  // trash.json を壊しても名前の時刻で消える; list では Broken
#[test] fn purge_skips_symlink_entries()                            // trash/<key> が外のディレクトリへの symlink → 消さず、外の中身も残る
#[test] fn bad_keys_are_rejected()                                  // "../x"・大文字・"0123456789abcdef" だけ → None
#[test] fn stale_note_before_rename_does_not_break_store()          // 盤のディレクトリに trash.json を置いても store.list は Ok、move_disc は成功
```

- [ ] **Step 2: 失敗を確かめる** — Run: `cargo test -p spindle-agent --features fake --test rip_trash` / Expected: コンパイルエラー

- [ ] **Step 3: `trash.rs` と `store.rs` の変更を実装する**

- [ ] **Step 4: 通す** — Run: `cargo test -p spindle-agent --features fake --test rip_trash && cargo test -p spindle-agent --features fake rips::store` / Expected: 全部 PASS

- [ ] **Step 5: Commit** — `git commit -m "agent: 取り込んだ盤の削除待ちの置き場を足す"`

---

### Task 3: agent の自動の確認と「Mac からも消す」（`cleanup`）

**Files:**
- Create: `agent/src/send/cleanup.rs`、Modify: `agent/src/send/mod.rs`
- Modify: `agent/src/server.rs`（trait と HTTP の実装）、`agent/src/server/fake.rs`
- Modify: `agent/src/send/state.rs`（`library_check`）、`agent/src/send/status.rs`（`lock_unless_sending` を `pub(crate)`）
- Modify: `agent/src/send/queue.rs`（`SendConfig.cleanup`・`holds`・一巡の後の確認）
- Modify: `agent/src/rips/events.rs`（`LocalEvent::TrashChanged`、画面の `SendSummary` に `library_check: Option<LibraryAudio>`）
- Create: `agent/tests/send_cleanup.rs`（`#![cfg(feature = "fake")]`）

**Interfaces:**
- Consumes: Task 1 の `LibraryAudioRequest` / `LibraryAudio` / `LibraryAudioResponse`、Task 2 の `TrashStore` / `TrashReason` / `TrashKey` / `TrashError`
- Produces:
  - `Server::library_audio(&self, req: &LibraryAudioRequest) -> Result<LibraryAudio>` — `POST api/agent/library/audio`（既存の `send`・`auth`・`rip_json` を通す。Access の扱いは共通層のまま）
  - fake: `set_library_audio(&self, md5s: &[String], v: LibraryAudio)`（MD5 ごとの答えを登録）・`fail_library_audio(&self, times: u32)`（回線の失敗）・`library_audio_calls(&self) -> Vec<LibraryAudioRequest>`。答えは本物の規則に揃える: 重複 → unconfirmed、登録の無い MD5 → absent、unconfirmed の MD5 がある → unconfirmed、それ以外 → verified
  - `SendState` に `#[serde(default)] pub library_check: Option<LibraryCheck>`、`pub struct LibraryCheck { pub audio: LibraryAudio, pub checked_at: i64 }`（`absent` / `unconfirmed` のときだけ書く）
  - `LocalEvent::TrashChanged`（状態を持たない。SSE の event 名 `trash_changed`。受け手は一覧と削除待ちを取り直す）
  - `pub fn auto_trash_reason(r: &DiscRecord) -> Option<TrashReason>`
  - `pub fn can_trash_discarded(r: &DiscRecord) -> bool`
  - `pub struct Cleanup { store: Arc<StagingStore>, trash: Arc<TrashStore>, events: EventBus, busy: Arc<dyn Fn() -> Option<DiscId> + Send + Sync> }` と `Cleanup::new(..)`
  - `Cleanup::sweep(&self, server: &dyn Server, locks: &SendLocks, held: &dyn Fn(&DiscId) -> bool, now: i64) -> Result<SweepOutcome>`、`pub struct SweepOutcome { pub moved: usize, pub stopped: Option<Error> }`
  - `Cleanup::trash_discarded(&self, locks: &SendLocks, held: &dyn Fn(&DiscId) -> bool, id: &DiscId, now: i64) -> std::result::Result<TrashKey, ManualTrash>`、`pub enum ManualTrash { NotFound, NotDiscarded, Busy, Io(Error) }`
  - `SendQueue::holds(&self, id: &DiscId) -> bool`（待ち行列にある・送っている）
  - `SendConfig` に `pub cleanup: Option<Arc<Cleanup>>`

`auto_trash_reason` の規則（単体試験必須）: `state == Done` かつ `artifacts > 0` かつ `current_send(r)` がある かつ相が `Queued` / `Sending` / `Publishing` でない かつ `keep_rip_id != Some(rip_id)` のとき、`last_status.state == Placed` なら `Placed`、そうでなく `failure.kind == AlreadyPlaced` なら `AlreadyPlaced`。それ以外は `None`（承認済み・承認待ち・破棄・確かめられない・記録無しは移さない）。

`can_trash_discarded`: `state == Done` かつ `current_send` の `last_status.state == Discarded` かつ相が `Queued` / `Sending` / `Publishing` でない。

`sweep` の手順: `store.list()` から `auto_trash_reason` が `Some` の盤を DiscId の順に → 盤ごとに `lock_unless_sending`（送信中なら飛ばす）・`held(id)`・`busy() == Some(id)` なら飛ばす → 読み直して理由を求め直す → `LibraryAudioRequest { pcm_md5s: r.tracks の pcm_md5 をトラックの順に }` で問い合わせる →
- `Verified`: `trash.move_disc(.., reason, now, allow)`。`allow` は鍵の中の `DiscRecord` で `auto_trash_reason == Some(reason)` と `busy() != Some(id)` を確かめ直す。移したら `TrashChanged` を流す
- `Absent` / `Unconfirmed`: `store.update` で `send.library_check` を書く（`rip_id` が同じときだけ）。`SendChanged` を流す
- `Error::Network` / `AccessLogin` / `AccessToolMissing` / `Stop`: 何も書かず、`stopped` に入れて打ち切る（後の盤も問い合わせない）
- それ以外の誤り: 警告してその盤を飛ばす

`trash_discarded`: 鍵（送信中なら `Busy`）・`held` / `busy` なら `Busy` → `move_disc(.., Discarded, ..)`、`allow` は `can_trash_discarded`（偽なら `NotDiscarded`）。サーバへは問い合わせない（決定 4。期間中は戻せる）。

`SendQueue`: `run_loop` で `run_batch` が戻った後、`cleanup` があれば `spawn_blocking` で `sweep`（`held` は `holds`、サーバは `(cfg.server)()`）。送れた盤・断られた盤のどちらも、配置済み・`already_placed` なら同じ判定にかかる。

- [ ] **Step 1: 試験を書く（`agent/tests/send_cleanup.rs`）**

```rust
#[test] fn auto_trash_reason_rules()
// 表で: Placed → Some(Placed); failure AlreadyPlaced（last_status 無し）→ Some(AlreadyPlaced);
// Approved・PendingApproval・Discarded・Unconfirmed・Unknown → None; 相 Sending・Queued → None;
// keep_rip_id == rip_id → None; keep_rip_id が古い rip_id → Some; state Failed → None; send.rip_id が古い → None
#[test] fn sweep_moves_placed_disc_when_server_verifies()
// library_audio_calls()[0].pcm_md5s == tracks の pcm_md5（順も）; store.load(id) は Err; trash の reason == Placed; TrashChanged を受ける
#[test] fn sweep_keeps_disc_when_unconfirmed_or_absent()
// 盤は残る; send.library_check.audio == Unconfirmed（別の盤で Absent）
#[test] fn sweep_keeps_disc_on_network_error_and_stops()
// 2 枚とも残る; library_audio_calls().len() == 1; outcome.stopped.is_some()
#[test] fn sweep_skips_disc_held_by_queue_or_busy()
// held が真・busy が同じ id → 問い合わせ 0 回、盤は残る
#[test] fn already_placed_after_begin_is_trashed_after_batch()
// fake.set_library_has(rip_id) + set_library_audio(verified); enqueue → wait_idle → trash の reason == AlreadyPlaced
#[test] fn discarded_is_never_auto_trashed()
// last_status Discarded・Library に音声あり → sweep で問い合わせ 0 回、盤は残る
#[test] fn trash_discarded_requires_discarded_state()
// Placed の盤 → Err(NotDiscarded); Discarded の盤 → Ok、reason == Discarded、サーバへの問い合わせ 0 回
#[test] fn restored_disc_is_not_auto_trashed_again()
// sweep で移す → restore → sweep → 問い合わせ 0 回、盤は rips/ にある
```

- [ ] **Step 2: 失敗を確かめる** — Run: `cargo test -p spindle-agent --features fake --test send_cleanup` / Expected: コンパイルエラー

- [ ] **Step 3: trait・fake・`cleanup.rs`・`state.rs`・`queue.rs`・`events.rs` を実装する**（`SendConfig` を作っている既存の試験とその他の呼び出しに `cleanup: None` を足す）

- [ ] **Step 4: 通す** — Run: `cargo test -p spindle-agent --features fake --test send_cleanup --test send_queue --test ui_send` / Expected: 全部 PASS

- [ ] **Step 5: Commit** — `git commit -m "agent: Library に揃った盤を確かめて削除待ちに移す"`

---

### Task 4: ローカル API・掃除のタスク・SSE

**Files:**
- Create: `agent/src/ui/trash_api.rs`
- Modify: `agent/src/ui/mod.rs`（`UiState.trash`・`UiState.cleanup`・ルート・`run_ui` の掃除）、`agent/src/ui/send_api.rs`（`refresh` の後の `sweep`）、`agent/src/ui/api.rs` か `mod.rs` の `status`（`RipSettingsView` に `trash_retention_days`）、`agent/src/ui/events.rs`（SSE に `trash_changed`）
- Create: `agent/tests/ui_trash.rs`（`#![cfg(feature = "fake")]`。`agent/tests/ui_send.rs` の `env()`・`done_disc()`・`put_server_state()` の作りにならう）

**Interfaces:**
- Consumes: Task 2・3 の全部
- Produces:
  - `pub const TRASH_PURGE_INTERVAL: Duration = Duration::from_secs(3600);`
  - `pub fn purge_trash(trash: &TrashStore, settings: &RipSettingsStore, events: &EventBus, now: i64) -> usize` — `settings.load()` の `trash_retention_days` で `purge_expired`、消したら `TrashChanged`。`run_ui` は待ち受けの前に 1 回と、`TRASH_PURGE_INTERVAL` ごとに（`shutdown` で止まる）`spawn_blocking` で呼ぶ
  - ローカル API（すべて既存の `guard` の内側。POST は CSRF の検査を通る）:

| 経路 | 応答 |
|---|---|
| `GET /api/local/trash` | 200 `{ retention_days, items: [{ key, id, rip_id, reason, trashed_at, purge_at, album, album_artist, track_count, bytes, verdict }], broken: [{ dir, reason, purge_at }] }`（`purge_at` は名前の時刻から。分からなければ null） |
| `POST /api/local/trash/{key}/restore` | 200 `{ id }` / 404 `not_found`（key が不正・無い）/ 409 `restore_conflict`「同じ盤がステージングにあるため戻せません」 |
| `POST /api/local/discs/{id}/trash` | 200 `{ key, purge_at }` / 404 `not_found` / 409 `not_discarded`「サーバで破棄された盤だけ Mac から消せます」/ 409 `busy`「送信中・取り込み中の盤は消せません」 |
| `POST /api/local/send/refresh`（変更） | 状態を反映できたら続けて `sweep`。200 `{ updated, trashed }`。`sweep` の誤り・`stopped` は警告だけで 200 のまま。Access のログインが要るときは今のまま（`sweep` しない） |

`held` は `s.send.holds`、`busy` は `s.rips` の `busy_disc`（無ければ常に None）。成功した移動・戻す・掃除は `TrashChanged` を流す。戻したときは `Disc` を流さない（画面は `trash_changed` で一覧を取り直す）。

- [ ] **Step 1: 試験を書く（`agent/tests/ui_trash.rs`）**

```rust
#[tokio::test] async fn trash_list_reports_purge_at_from_retention()    // settings.save(trash_retention_days = 3) → purge_at == trashed_at + 3*86400; retention_days == 3
#[tokio::test] async fn refresh_moves_verified_placed_disc()            // fake: set_rip_state(Placed) + set_library_audio(verified) → {"updated":1,"trashed":1}; GET /discs に無い; GET /trash に 1 件
#[tokio::test] async fn refresh_quiet_with_access_login_does_not_sweep() // {"access_login":true}; library_audio_calls() が空; 盤は残る
#[tokio::test] async fn trash_discarded_then_restore_round_trip()       // POST trash → 200; POST restore → 200 {id}; GET /discs に戻る; disc.json の keep_rip_id == rip_id
#[tokio::test] async fn trash_rejects_not_discarded()                   // Placed の盤 → 409 not_discarded
#[tokio::test] async fn trash_requires_csrf()                           // Origin なしの POST → 既存の guard と同じ拒否
#[tokio::test] async fn restore_conflict_is_409()
#[tokio::test] async fn restore_bad_key_is_404()                        // "../x"・存在しない key
#[tokio::test] async fn put_draft_after_trash_is_404()                  // 移した後の PUT /discs/{id}/draft → 404
#[tokio::test] async fn purge_trash_removes_expired_and_emits_event()   // purge_trash(.., now) == 1; TrashChanged を受ける
```

- [ ] **Step 2: 失敗を確かめる** — Run: `cargo test -p spindle-agent --features fake --test ui_trash` / Expected: コンパイルエラー

- [ ] **Step 3: 実装する**

- [ ] **Step 4: 通す** — Run: `cargo fmt --check && cargo clippy --workspace --all-targets -- -D warnings && cargo test -p spindle-agent --features fake` / Expected: 全部 PASS

- [ ] **Step 5: Commit** — `git commit -m "agent: 削除待ちの一覧・戻す・Mac からも消すのローカル API を足す"`

---

### Task 5: web（一覧の「Mac から消す予定」・「戻す」・「Mac からも消す」）

**Files:**
- Create: `web/src/local/lib/trash.ts`、`web/src/local/lib/trash.test.ts`
- Modify: `web/src/local/api.ts`（型と呼び出し・`LocalEvent` に `{ type: 'trash_changed' }`・`SendSummary.library_check`・`RipSettingsView.trash_retention_days`）
- Modify: `web/src/local/useDiscs.ts`・`web/src/local/useLocalEvents.ts`（削除待ちも取る。`trash_changed` と `resync` で一覧と削除待ちを取り直す。開いている盤が無くなったら選択を外す）
- Modify: `web/src/local/DiscList.tsx`（「送信済み」の下に節「Mac から消す予定」）、`web/src/local/SendPanel.tsx`（破棄の盤に「Mac からも消す」）、`web/src/local/DiscDetail.tsx`（確かめられなかった理由の一行）

**Interfaces:**
- Consumes: Task 4 の API
- Produces（`api.ts`）: `type TrashReason = 'placed' | 'already_placed' | 'discarded'`、`interface TrashItem { key; id; rip_id; reason; trashed_at; purge_at; album; album_artist; track_count; bytes; verdict }`、`interface TrashList { retention_days; items; broken }`、`getTrash(signal?)`、`restoreTrash(key): Promise<{ id: string }>`、`trashDisc(id): Promise<{ key: string; purge_at: number }>`
- Produces（`lib/trash.ts`）:
  - `trashReasonLabel(r: TrashReason): string` — `placed` →「Library に配置済み」、`already_placed` →「同じ音声の盤が Library にあります」、`discarded` →「サーバで破棄（Mac からも消す）」
  - `daysLeft(purgeAt: number, nowSec: number): number` — `max(0, ceil((purgeAt - now) / 86400))`
  - `trashLine(purgeAt: number, nowSec: number): string` —「Mac から消す予定（残り 3 日）」、0 日なら「Mac から消す予定（まもなく消えます）」
  - `canTrashFromMac(s: SendSummary | null): boolean` — `server_state === 'discarded'` かつ相が `queued` / `sending` / `publishing` でない
  - `libraryCheckNote(s: SendSummary | null): string | null` — `absent` →「Library に同じ音声が見つからないため、Mac に残しています」、`unconfirmed` →「Library の実ファイルで確かめられないため、Mac に残しています」。`server_state === 'placed'` か失敗が `already_placed` のときだけ出す
  - `trashConfirm(days: number): string` —「この盤を Mac の削除待ちに移します。<days> 日後に消えます（それまでは「戻す」で戻せます）」

一覧の節の 1 行: アルバム / アルバムアーティスト、`trashLine`、`trashReasonLabel`、「戻す」ボタン（押している間は「戻しています…」。409 は本文の文を出す）。読めない項目は理由だけ出す（戻すボタンは出す）。「Mac からも消す」は `window.confirm(trashConfirm(retention_days))` の後に呼ぶ（既存の `REPLACE_CONFIRM` と同じ作り）。

- [ ] **Step 1: 試験を書く（`web/src/local/lib/trash.test.ts`）**

```ts
test('trashReasonLabel') // 3 種の文言が上のとおり
test('daysLeft rounds up and floors at 0') // purgeAt - now = 86400*2 + 1 → 3; = 0 → 0; 負 → 0
test('trashLine') // 3 日 →「Mac から消す予定（残り 3 日）」; 0 →「Mac から消す予定（まもなく消えます）」
test('canTrashFromMac only for discarded and idle') // discarded+sent → true; discarded+queued → false; placed → false; null → false
test('libraryCheckNote') // placed+unconfirmed → 文; placed+null → null; pending_approval+unconfirmed → null; already_placed の失敗+absent → 文
test('trashConfirm') // trashConfirm(7) に「7 日後に消えます」を含む
```

- [ ] **Step 2: 失敗を確かめる** — Run: `cd web && npx vitest run src/local/lib/trash.test.ts` / Expected: FAIL（モジュールが無い）

- [ ] **Step 3: `trash.ts`・`api.ts`・画面を実装する**

- [ ] **Step 4: 通す** — Run: `cd web && npx vitest run && npm run lint && npm run build` / Expected: 全部成功

- [ ] **Step 5: Commit** — `git commit -m "web: Mac から消す予定の盤の一覧と戻す・Mac からも消すを出す"`

---

### Task 6: 文書（D-126・CLAUDE.md・仕様・README・利用者向け・CHANGELOG）

**Files:**
- Create: `docs/decisions/D-126.md`、Modify: `docs/decisions/README.md`（一覧の末尾に `| [D-126](D-126.md) | Mac の取り込みは、Library の実ファイルに同じ音声があると確かめた盤と人が選んだ破棄済みの盤だけを削除待ちに移し、保持期間の後に消す |`）
- Modify: `CLAUDE.md`（禁止事項の「ユーザデータの物理削除」の例外の段落の後に 1 項）
- Modify: `docs/spec/07-pipeline/11-device-delivery.md`（Mac での CD 取り込み: ステージングの図に `trash/`、「サーバでの状態の表示」の「消すのは計画 6」を新しい項「Mac 側の後始末」への参照に、受け口の段に確認の API、ローカル API の表に 3 行、「不変条件との関係（明示する例外）」に D-126 の項）
- Modify: `docs/spec/09-http-api.md`（`POST /api/agent/library/audio` の行、`rip-settings` の応答に `trash_retention_days`）
- Modify: `docs/spec/15-rust-modules.md`（`import/macrip/library_audio.rs`・`agent/src/rips/trash.rs`・`agent/src/send/cleanup.rs`・`agent/src/ui/trash_api.rs`）
- Modify: `docs/decisions/D-124.md`（「計画 6」を指す 2 か所に「→ D-126」を添える。決定の本文は変えない）
- Modify: `agent/README.md`（「取り込んだ盤をサーバへ送る」の最後の項「Library に配置済み…消えません」を置き換え、「置き場所」の表に削除待ちの行）
- Modify: `docs/user-guide/README.md`（381〜385 行の「Mac から送った件」の段の最後に、配置済み・破棄の後の Mac 側の扱いを 1 文）
- Modify: `CHANGELOG.md`（`## [Unreleased]` の下に `### Added`）

D-126 に書くこと（決定・理由・却下・実装の要点）:
- 決定: 利用者の決定 1〜5 と計画者の判断 A〜G（利用者が確認した形で）
- 理由: 返却済みのレンタル盤では Mac の取り込みが唯一の写しになり得る。DB の行や Inbox の行（24 時間で消える・DB を失う）では、Library に音声が実在することを示せない。実ファイルの音声を読み直せば、DB を作り直しても・SMB でリネームされても誤って消さない（分からなければ残る）
- 却下: 取り込み id → 音声ハッシュの記録を Library に残す（設計 §6 の案。外部の編集・リネームに追随させる仕組みが要り、壊れても気づけない）、配置済みで即時に消す（誤判定を取り返せない）、DB の `audio_md5` だけで判定する（行が古い・ファイルが無いことを見落とす）、agent の定数の保持期間（設定が 2 か所になる）
- 不変条件の例外: D-95 の例外（端末の写し・Mac の `~/Music/spindle`）に並ぶ。対象は「Library に同じ音声があるとサーバで確かめた複製」と「人が選んだ破棄済みの盤（保持期間つき）」の 2 つだけ

CLAUDE.md に足す 1 項（文言）:

```markdown
  - 明示の例外: Mac のステージング（`<state_dir>/rips/<id>/`）の盤は、Library に同じ音声があるとサーバが実ファイルで
    確かめた複製と、人が「Mac からも消す」を選んだサーバで破棄済みの盤に限り、削除待ちへ rename し、保持期間
    （既定 7 日。`[gc].retention_days` の写し）の後に消す。D-126。
```

CHANGELOG（`### Added`）: Mac の取り込みの後始末（Library に揃った盤の削除待ち・保持期間・戻す・「Mac からも消す」）と、`POST /api/agent/library/audio`。

- [ ] **Step 1: 上の文書を書く**
- [ ] **Step 2: リンクを確かめる** — Run: `grep -rn "計画 6" docs agent/README.md` / Expected: 歴史の記述（D-124 の「→ D-126」付き）以外に残らない。`grep -n "D-126" docs/decisions/README.md CLAUDE.md docs/spec/07-pipeline/11-device-delivery.md` / Expected: それぞれ 1 か所以上
- [ ] **Step 3: Commit** — `git commit -m "Mac の取り込みの後始末の判断（D-126）と仕様・使い方を書く"`

---

### Task 7: 設計書の要点を移して消す・全体の検証

**Files:**
- Delete: `docs/development/2026-12-08-mac-rip-design.md`、`docs/development/2026-12-09-mac-rip-cleanup.md`（この計画）
- Modify: `docs/decisions/D-122.md`・`D-123.md`・`D-124.md`・`D-125.md`（設計書のパスへの言及を「設計書（実装後に §7.11 と D-122〜D-126 へ移して消した）」に置き換える）
- Modify: 必要に応じて `docs/spec/07-pipeline/11-device-delivery.md`・`docs/decisions/D-122.md`・`D-126.md`

設計書の節ごとに、まだ spec / decisions に無い要点だけを移す（重複して書かない）:
- 「何のためか」「目標」「目標にしないこと」（Mac で承認しない・再生しない・`~/Music/spindle` を目録に使わない・ネイティブアプリにしない・自動送信しない・Homebrew の tap を作らない・写真を残さない）→ spec の「Mac での CD 取り込み」の冒頭
- 「してはいけないこと」（品質を落とさない・見分けにくくしない・送り終える前に消さない・取り込み中に大きな通信をしない）→ 同じ冒頭に「動いても失敗とみなすもの」として
- 「利用者が決めたこと」「画面」→ 既に spec の画面の段と D-121〜D-125 にあるかを確かめ、無いもの（URL を 2 本持たない・Access はその場の Google ログイン・品番を主な手がかりにする等）を足す
- 「進め方の制約」の「フェーズ 0 で品質が揃わなかったとき」の方針と「まだ確かめていない」→ D-122 に無ければ足す
- §6 と「設計者の判断で決めたこと」→ D-126（配置の証跡の案は「却下」に）。「Mac の下書きの置き場」「届いた FLAC の照合」「`flac_compression` の写し」「rip を送れるトークン」は D-124 / D-125 / spec にあることを確かめる
- §7 配布 → spec の「配布」と `agent/README.md` にあることを確かめる

- [ ] **Step 1: 節ごとに照らして移す**
- [ ] **Step 2: 設計書と計画を消し、リンクを直す** — Run: `grep -rn "2026-12-08-mac-rip-design\|2026-12-09-mac-rip-cleanup" --include=*.md . | grep -v node_modules` / Expected: 出力なし
- [ ] **Step 3: macOS で全体を通す** — Run: `cargo fmt --check && cargo clippy --workspace --all-targets -- -D warnings && cargo test -p spindle-agent --features fake && (cd web && npx vitest run && npm run lint && npm run build)` / Expected: 全部成功
- [ ] **Step 4: Linux でサーバの試験を全部通す** — Run: `linux-test.sh HEAD` / Expected: `FMT_EXIT=0` `CLIPPY_EXIT=0` `TEST_EXIT=0`、`failed=0`
- [ ] **Step 5: Commit** — `git commit -m "Mac の取り込みの設計書の残りを仕様と判断の記録へ移して消す"`

---

## Linux での試験

サーバの多くの試験（`tests/agent_*`・`tests/macrip_*`、fsroot を使うもの）は `#![cfg(target_os = "linux")]` で、macOS ではコンパイルされるだけで走らない。`/private/tmp/claude-501/-Users-snishi-Project-src-github-com-AkashiSN-spindle/346f11b4-0c66-4e0c-a9c0-e1d976426ec8/scratchpad/linux-test.sh` を使う（scratchpad なので消えていることがある。そのときは同じ手順を作り直す）。

- 使い方: `linux-test.sh <rev> [cargo test の引数（既定: --workspace）]`
- **`git archive <rev>` で中身を取るので、コミットしたものしか試せない**（作業ツリーの未コミットの変更・新しいファイルは入らない）。各タスクのコミットの後に `HEAD` で走らせる（長い作業の途中は署名なしでコミットしてよい）
- Docker の `rust:1-bookworm`（arm64）で ffmpeg・flac・opus-tools を入れ、`cargo fmt --check`・`cargo clippy -j 2 --workspace --all-targets --locked -- -D warnings`・`cargo test -j 2 --locked --no-fail-fast <引数>` を順に走らせる。`web/dist` と `web/dist-local` が無ければ仮の `index.html` を置く
- 出力: `FMT_EXIT=` `CLIPPY_EXIT=` `TEST_EXIT=`、clippy の誤りの先頭 5 行、`passed=N failed=M`、落ちた試験の名前。全文は scratchpad の `arm64-src-macdrive/{fmt,clippy,test}.log`
- 例: `linux-test.sh HEAD --test agent_library_audio --test macrip_status`（その試験だけ）、`linux-test.sh HEAD`（全部）
