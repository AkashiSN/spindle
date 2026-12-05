# ライブラリの選択のダウンロード Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** ライブラリ画面の操作タブから、選択した曲を形式（FLAC / AAC / Opus / MP3 / WAV）を選んで zip でダウンロードできるようにする。

**Architecture:** preview で選択を `selection_token` に固め、`download` ジョブが曲ごとに原本コピーか ffmpeg 変換をして `[download].dir` に zip を作る。画面は SSE でジョブを追い、このタブで始めたものが done になったときタブが見えていれば自動で `/api/downloads/{id}/file` を開く。期限切れの zip は GC と次の download ジョブが消す。

**Tech Stack:** Rust（axum / rusqlite / tokio / `zip` 9.x / lofty）、ffmpeg（`flac` / `aac` / `libopus` / `libmp3lame` / `pcm_*`）、React + TypeScript（vitest / oxlint）

**Spec:** `docs/development/2026-12-05-library-download-design.md`（必ず併せて読む）

## Global Constraints

- 形式は `flac` / `aac` / `opus` / `mp3` / `wav` の 5 つ。常に全部選べる
- 同じ形式の判定は `tracks.codec` と完全一致（`flac`→flac、`aac`→aac、`opus`→opus、`mp3`→mp3、`wav`→wav）。`alac`→aac、`ogg`→opus は変換
- 非可逆 → 別の非可逆の曲数を preview で `lossy_to_lossy` として返し、画面は「k 曲は非可逆からの再変換で音質が落ちます」と出す
- ビットレート（kbps）: aac 既定 256 / 許可 128,192,256,320。opus 既定 160 / 96,128,160,192,256。mp3 既定 320 / 128,192,256,320（CBR）。flac / wav はビットレート無し（送られたら 400）
- 変換: AAC・MP3 は 48 kHz 超を 48000 に、Opus は常に 48000。MP3 は 3ch 以上を `-ac 2`。可逆原本 → FLAC / WAV はビット深度・サンプルレートを保つ。非可逆原本 → FLAC / WAV は 16bit
- 変換したファイルに基本タグ（TITLE / ARTIST / ALBUM / ALBUMARTIST / TRACKNUMBER / DISCNUMBER / DATE / GENRE）を載せ、`REPLAYGAIN_*` / `R128_*` は載せない。音量は変えない（`-af volume` を使わない）
- `[download]` 既定: `max_tracks = 100`、`max_bytes = 53687091200`（50 GiB）、`retention_hours = 24`、`dir = "/tmp/spindle-downloads"`
- zip のエントリはすべて Stored、zip64 有効。中の名前は `rel_path` のファイル名（拡張子は形式のもの: flac / m4a / opus / mp3 / wav）を平らに並べ、`path_key`（`src/domain/pathgen.rs:610`）で衝突したら `名前 (2).ext`、`(3)`…。zip のファイル名は `spindle-<format>-<job_id>.zip`
- 置き場の中のファイル: 完成 `<job_id>.zip`、作成中 `<job_id>.zip.part`、変換の中間 `spindle-download-<16hex>.<ext>`
- 非テストコードで `unwrap` / `expect` / `panic!` を使わない。外部プロセスは `ExternalCommand`（タイムアウト・終了コード・stderr）。ffmpeg の入力は既存どおり `-i /dev/stdin` + `.stdin_file(file)`
- エラー応答の形は既存（`error_response` / `error_response_with_message`）。token 切れは 409 `preview_stale`、上限超過は 422 `over_limit`
- ユーザ向け文言・コメントは日本語

## Review Focus

- **原本が preview の後に書き換わる・消える**（foobar2000 がタグを書いた、リネームされた）: 照合が外れた曲は飛ばして note に名前を残し、他の曲は zip に入る → Task 5 のテスト `skips_changed_and_missing_tracks`
- **同じファイル名の曲**（別アルバムの `01 - Intro.flac`、大文字小文字違い）: 上書きされず `(2)` が付く → Task 1 のテスト `entry_names_dedupe_casefold`
- **4 GiB を超える zip / WAV**（ハイレゾ長尺）: zip64 で壊れない → Task 5 のテスト `zip_entries_use_large_file`（オプションが立っていることを確かめる単体）
- **取り消し・再起動で中途半端な zip が「準備完了」に出る**: `.part` は一覧に出ず、起動時と再実行で消える → Task 5 `cancel_removes_part` と Task 6 `list_ignores_part_and_expired`
- **大きい zip を外から Range で途中から取り直す**: 206 と正しい `Content-Range` → Task 6 `file_supports_range`

---

## File Structure

| ファイル | 役割 |
|---|---|
| `db/migrations/0007_download_job.sql`（新規） | `jobs.type` の CHECK に `download` を足す（0006 と同じ作り直し） |
| `src/db/migrations.rs` | `FOREIGN_KEYS_OFF` に 7 |
| `src/db/jobs.rs` | `JobType::Download`（ALL / as_str / cpu_bound / concurrency 1 / subject_of） |
| `src/config.rs` | `DownloadConfig` と検証 |
| `src/domain/download.rs`（新規） | 純粋ロジック: 形式・ビットレート・コピー/変換の判定・見込みサイズ・zip 内の名前 |
| `src/db/downloads.rs`（新規） | 対象行の読み出し（codec・長さ・照合用の stat 列）と download ジョブの一覧 |
| `src/media/export.rs`（新規） | ffmpeg の引数組み立てと実行（`ExportEncoder`） |
| `src/jobs/handlers/download.rs`（新規） | `DownloadHandler`、zip 作成、置き場の掃除（起動時・期限切れ） |
| `src/api/downloads.rs`（新規） | preview / create / list / file |
| `src/api/mod.rs`, `src/api/state.rs`, `src/main.rs` | ルート・状態・ハンドラ登録・起動時の掃除 |
| `src/jobs/handlers/gc.rs`, `src/jobs/note.rs` | GC で期限切れの zip を消し、note に件数 |
| `web/src/lib/download.ts`（新規） | 純粋ロジック: ビットレートの選択肢・自動ダウンロードの判定・表示文言 |
| `web/src/hooks/useDownloads.ts`（新規） | preview / 投入 / 一覧 / SSE 追従 / 自動ダウンロード |
| `web/src/components/OperationsPanel.tsx`, `web/src/components/DownloadSection.tsx`（新規） | 「書き出し」群と ③④ の中身 |
| `web/src/lib/jobs.ts`, `web/src/App.tsx`, `web/src/api/types.ts` | ジョブ名、`onJob` の配線、型 |
| docs 一式 | 仕様・D-117・手順書（Task 9） |

---

### Task 1: 純粋ロジック（形式・判定・見込み・名前）

**Files:**
- Create: `src/domain/download.rs`（`src/domain/mod.rs` に `pub mod download;`）
- Test: 同ファイルの `#[cfg(test)] mod tests`

**Interfaces:**
- Produces:
  - `pub enum Format { Flac, Aac, Opus, Mp3, Wav }`（serde `rename_all = "lowercase"`）、`Format::ext(self) -> &'static str`（flac / m4a / opus / mp3 / wav）、`Format::lossy(self) -> bool`、`Format::label(self) -> &'static str`（"FLAC" / "AAC" / "Opus" / "MP3" / "WAV"）
  - `pub fn resolve_bitrate(format: Format, requested: Option<u32>) -> Result<Option<u32>, BitrateError>`（flac/wav は `None` のみ可、他は既定値か許可リスト内）
  - `pub enum Action { Copy, Transcode { lossy_to_lossy: bool } }`、`pub fn action_for(codec: Codec, target: Format) -> Action`（`Codec` は `src/domain/tags.rs` の既存型。`Codec::lossless()` を使う）
  - `pub struct SizeInput { pub codec: Codec, pub size: u64, pub duration_ms: i64, pub sample_rate: Option<u32>, pub channels: Option<u32>, pub bit_depth: Option<u32> }`、`pub fn estimate_bytes(row: &SizeInput, target: Format, bitrate: Option<u32>) -> u64`
  - `pub fn entry_names(rel_paths: &[&str], target: Format) -> Vec<String>`（入力順を保つ）

- [ ] **Step 1: 失敗するテストを書く**

```rust
#[test] fn copy_only_for_same_codec() {
    assert_eq!(action_for(Codec::Flac, Format::Flac), Action::Copy);
    assert_eq!(action_for(Codec::Alac, Format::Aac), Action::Transcode { lossy_to_lossy: false });
    assert_eq!(action_for(Codec::Opus, Format::Mp3), Action::Transcode { lossy_to_lossy: true });
    assert_eq!(action_for(Codec::Ogg, Format::Opus), Action::Transcode { lossy_to_lossy: true });
    assert_eq!(action_for(Codec::Mp3, Format::Wav), Action::Transcode { lossy_to_lossy: false });
    assert_eq!(action_for(Codec::Wav, Format::Wav), Action::Copy);
}
#[test] fn bitrate_defaults_and_whitelist() {
    assert_eq!(resolve_bitrate(Format::Aac, None).unwrap(), Some(256));
    assert_eq!(resolve_bitrate(Format::Opus, None).unwrap(), Some(160));
    assert_eq!(resolve_bitrate(Format::Mp3, None).unwrap(), Some(320));
    assert_eq!(resolve_bitrate(Format::Mp3, Some(192)).unwrap(), Some(192));
    assert!(resolve_bitrate(Format::Mp3, Some(200)).is_err());
    assert_eq!(resolve_bitrate(Format::Flac, None).unwrap(), None);
    assert!(resolve_bitrate(Format::Wav, Some(320)).is_err());
}
#[test] fn estimate_copy_uses_size_and_wav_uses_pcm() {
    let r = SizeInput { codec: Codec::Flac, size: 30_000_000, duration_ms: 180_000,
        sample_rate: Some(44_100), channels: Some(2), bit_depth: Some(16) };
    assert_eq!(estimate_bytes(&r, Format::Flac, None), 30_000_000);
    assert_eq!(estimate_bytes(&r, Format::Wav, None), 180 * 44_100 * 2 * 2);
    assert_eq!(estimate_bytes(&r, Format::Mp3, Some(320)), 180 * 320_000 / 8);
}
#[test] fn entry_names_dedupe_casefold() {
    let n = entry_names(&["A/01 - Intro.flac", "B/01 - intro.FLAC", "C/01 - Intro.opus"], Format::Mp3);
    assert_eq!(n, vec!["01 - Intro.mp3", "01 - intro (2).mp3", "01 - Intro (3).mp3"]);
}
```

- [ ] **Step 2: 失敗を確かめる** — Run: `cargo test --lib domain::download` / Expected: コンパイルエラー（未定義）

- [ ] **Step 3: 実装する** — 見込み: Copy は `size`。WAV は `秒 × sr × ch × (bit_depth/8)`（非可逆原本・不明は 16bit、sr 不明は 44100、ch 不明は 2）。FLAC 変換は同じ PCM 量の 0.6 倍（`* 6 / 10`）。非可逆は `秒 × bitrate × 1000 / 8`。名前の衝突判定は `path_key`、番号は拡張子の前

- [ ] **Step 4: 通ることを確かめる** — Run: `cargo test --lib domain::download` / Expected: PASS

- [ ] **Step 5: Commit** — `git commit -m "ダウンロードの形式判定と zip 内の名前を足す"`

---

### Task 2: ジョブ種別・マイグレーション・設定

**Files:**
- Create: `db/migrations/0007_download_job.sql`
- Modify: `src/db/migrations.rs`（`FOREIGN_KEYS_OFF` = `&[2, 4, 5, 6, 7]`）、`src/db/jobs.rs`、`src/config.rs`、`deploy/config.example.toml`、`web/src/lib/jobs.ts`
- Test: `src/db/jobs.rs` / `src/config.rs` の既存テストモジュール

**Interfaces:**
- Produces: `JobType::Download`（`as_str` = `"download"`、`cpu_bound` = true、`concurrency` = 1）。`Config.download: DownloadConfig { max_tracks: u32, max_bytes: u64, retention_hours: u32, dir: PathBuf }`（`#[serde(default)]`、`deny_unknown_fields`）

- [ ] **Step 1: 失敗するテストを書く**
  - `download_job_type_roundtrips`: `:memory:` に全マイグレーションを流し、`NewJob::new(JobType::Download, json!({"format":"mp3","bitrate":320,"track_ids":[1,2]}))` を `enqueue` して読み戻すと `JobType::Download`
  - `subject_of_download`: payload `{"format":"mp3","bitrate":320,"track_ids":[1,2,3]}` → subject `"MP3 320k · 3 曲"`、`{"format":"flac","track_ids":[1]}` → `"FLAC · 1 曲"`
  - `download_config_defaults`: `[download]` を省いた設定で `max_tracks == 100`、`max_bytes == 50 << 30`、`retention_hours == 24`、`dir == "/tmp/spindle-downloads"`
  - `download_config_rejects_zero`: `max_tracks = 0` / `retention_hours = 0` は検証エラー

- [ ] **Step 2: 失敗を確かめる** — Run: `cargo test --lib db::jobs config` / Expected: FAIL

- [ ] **Step 3: 実装する** — マイグレーションは `0006_upload_job.sql` を写して CHECK に `'download'` を足す（インデックス 4 本も作り直す）。`JobType::ALL` は `[JobType; 24]`。subject の整形は Task 1 の `Format::label` を使う。`web/src/lib/jobs.ts` の `jobTypeLabel` に `download: 'ダウンロード'` を足す

- [ ] **Step 4: 通ることを確かめる** — Run: `cargo test` / Expected: PASS（既存のマイグレーション・ジョブのテストも通る）

- [ ] **Step 5: Commit** — `git commit -m "download ジョブ種別と [download] 設定を足す"`

---

### Task 3: 対象行の読み出しとジョブ一覧（DB）

**Files:**
- Create: `src/db/downloads.rs`（`src/db/mod.rs` に追加）
- Test: 同ファイル

**Interfaces:**
- Produces:
  - `pub struct DownloadRow { pub id: i64, pub rel_path: String, pub codec: String, pub size: u64, pub duration_ms: i64, pub sample_rate: Option<u32>, pub channels: Option<u32>, pub bit_depth: Option<u32>, pub missing: bool, /* 照合用 */ pub dev: i64, pub inode: i64, pub mtime_ns: i64, pub ctime_ns: i64 }` と `DownloadRow::matches(&self, st: &fsroot::Stat) -> bool`（dev は見ない。D-62。stream.rs の `StreamRow::matches` と同じ判定）
  - `pub fn load_rows(conn: &Connection, ids: &[i64]) -> Result<Vec<DownloadRow>>`（入力順を保つ。存在しない id は落とす）
  - `pub fn list_jobs(conn: &Connection, finished_since: i64) -> Result<Vec<Job>>`（`type = 'download'` で、queued / running か `finished_at >= finished_since`。新しい順）

- [ ] **Step 1: 失敗するテスト** — `load_rows_keeps_order_and_flags_missing`（3 行入れて `[3,1,99,2]` を引くと id 順 `[3,1,2]`、`missing_since` を立てた行は `missing == true`）、`list_jobs_filters_type_and_age`（download の done 2 件（新旧）・running 1 件・別種別 1 件 → 期限内 done と running の 2 件）
- [ ] **Step 2:** Run: `cargo test --lib db::downloads` / Expected: FAIL
- [ ] **Step 3:** 実装（`json_each` で id を渡す。生 SQL の文字列連結はしない）
- [ ] **Step 4:** Run: `cargo test --lib db::downloads` / Expected: PASS
- [ ] **Step 5:** `git commit -m "ダウンロード対象の行とジョブ一覧を引く"`

---

### Task 4: ffmpeg での変換（`ExportEncoder`）

**Files:**
- Create: `src/media/export.rs`（`src/media/mod.rs` に追加）
- Test: `tests/export_encode.rs`（ffmpeg を使う。既存の `tests/opus_encode.rs` と同じ扱いで、ffmpeg が無ければ skip する既存の仕組みに合わせる）

**Interfaces:**
- Consumes: Task 1 の `Format`
- Produces:
  - `pub struct ExportSpec { pub format: Format, pub bitrate: Option<u32>, pub source_lossless: bool, pub sample_rate: Option<u32>, pub channels: Option<u32>, pub bit_depth: Option<u32> }`
  - `pub fn ffmpeg_args(spec: &ExportSpec) -> Vec<String>`（入力 `-i /dev/stdin` から出力形式指定まで。出力パスは含めない）
  - `pub struct ExportEncoder { ffmpeg: PathBuf }`、`pub async fn encode(&self, source: File, spec: &ExportSpec, out: &Path, token: &CancellationToken) -> Result<(), EncodeError>`（`EncodeError` は `media::encode` の既存型）

- [ ] **Step 1: 失敗するテスト**
  - 単体（`src/media/export.rs`）: `args_mp3_downmix_and_resample`（96 kHz・6ch・320 → `-ar 48000`、`-ac 2`、`-c:a libmp3lame`、`-b:a 320k` を含む）、`args_opus_always_48k`、`args_wav_keeps_24bit`（可逆 24bit → `pcm_s24le`）、`args_wav_lossy_is_16bit`（非可逆 → `pcm_s16le`）、`args_never_use_volume_filter`（どの形式でも `-af` を含まない）
  - 結合（`tests/export_encode.rs`）: `flac_to_each_format_keeps_tags_drops_rg` — テスト用 FLAC（TITLE・ARTIST・`REPLAYGAIN_TRACK_GAIN` 付き）を aac / opus / mp3 / flac へ変換し、lofty で読むと TITLE と ARTIST があり、`REPLAYGAIN_TRACK_GAIN` / `R128_TRACK_GAIN` が無い。`opus_to_flac_is_16bit`（出力の bit depth が 16）
- [ ] **Step 2:** Run: `cargo test --lib media::export && cargo test --test export_encode` / Expected: FAIL
- [ ] **Step 3:** 実装。タグは `-map_metadata 0`（Opus/Ogg 入力はストリーム側にあるので `0:s:a:0` も見る）に、RG のキーを `-metadata KEY=` で空にして落とす方法か、出力後に lofty で書く方法のどちらか（テストが通るほう）。タイムアウトは `encode.rs` の `STEP_TIMEOUT`
- [ ] **Step 4:** Run: 同上 / Expected: PASS
- [ ] **Step 5:** `git commit -m "書き出し用の ffmpeg 変換を足す"`

---

### Task 5: `download` ジョブ

**Files:**
- Create: `src/jobs/handlers/download.rs`（`handlers/mod.rs` に追加）
- Modify: `src/main.rs`（ハンドラ登録、起動時に `sweep_dir`）
- Test: `tests/download_job.rs`

**Interfaces:**
- Consumes: Task 1〜4
- Produces:
  - `pub struct DownloadPayload { pub track_ids: Vec<i64>, pub format: Format, pub bitrate: Option<u32> }`（serde）
  - `pub fn new_download_job(p: &DownloadPayload) -> NewJob`（dedup_key `download:<32hex 乱数>`、`max_attempts(1)`）
  - `pub struct DownloadStore { dir: PathBuf }`、`DownloadStore::zip_path(&self, job_id: i64) -> PathBuf`、`DownloadStore::part_path(&self, job_id: i64) -> PathBuf`、`pub fn sweep_dir(&self) -> std::io::Result<usize>`（`*.part` と `spindle-download-*` を消す）、`pub fn remove_expired(&self, finished_before: i64, live_job_ids: &HashSet<i64>) -> std::io::Result<(usize, u64)>`（`<id>.zip` のうち mtime が `finished_before` より古く、queued/running の id でないものを消す。件数とバイト）
  - `pub struct DownloadHandler { library: Arc<RootDir>, store: Arc<DownloadStore>, encoder: ExportEncoder, db: Arc<Db>, retention_secs: i64 }`
  - note の 1 行目: `"MP3 320k · 40 曲 · 1.2 GB"`（飛ばした曲があれば 2 行目以降に `飛ばした: <rel_path>（見つからない|ファイルが変わっていた）`）

- [ ] **Step 1: 失敗するテスト**（DB は `:memory:` + マイグレーション。ジョブは本物のハンドラで回す。CLAUDE.md「テストで jobs 行を直接 running にしない」）
  - `builds_zip_with_copy_and_transcode`: FLAC 1 曲 + Opus 1 曲を `mp3` で → zip に `.mp3` が 2 つ。`flac` で → FLAC の曲はバイト一致、Opus の曲は `.flac`
  - `skips_changed_and_missing_tracks`: 1 曲を `missing_since`、1 曲を投入後に書き換え（mtime 変更）→ zip には残り 1 曲、note に 2 曲の理由
  - `zip_entries_use_large_file`: エントリのオプション組み立て関数（`fn entry_options() -> SimpleFileOptions`）が Stored かつ large_file
  - `cancel_removes_part`: 取り消しで `Cancelled`、`.part` と中間ファイルが残らない
  - `start_removes_expired_zips`: 置き場に期限切れの `<id>.zip` を置いてジョブを回すと消える。期限内と実行中の id のものは残る
  - `sweep_dir_removes_leftovers`
  - `fails_when_space_short`: 空きの取得を差し替えられるようにして（`free_bytes` を引数の関数で渡す）、見込みより少なければ `Fatal` で「空き容量が足りません」
- [ ] **Step 2:** Run: `cargo test --test download_job` / Expected: FAIL
- [ ] **Step 3:** 実装。流れは設計書「ジョブ `download`」。`ZipWriter<File>` は `spawn_blocking` に所有権ごと渡して返す（awaits をまたいで保持しない）。原本の開き方と照合は `TranscodeHandler::open_library`（`transcode.rs:372`）と同じ。変換の中間は置き場に `spindle-download-<16hex>.<ext>` で作り、`TempGuard` で消す。1 曲ごとに `ctx.progress(done, total)?`。開始時に `remove_expired` を呼ぶ。完了で `.part` → `.zip` を rename
- [ ] **Step 4:** Run: `cargo test --test download_job && cargo clippy -- -D warnings` / Expected: PASS
- [ ] **Step 5:** `git commit -m "download ジョブで zip を作る"`

---

### Task 6: API

**Files:**
- Create: `src/api/downloads.rs`
- Modify: `src/api/mod.rs`（4 ルート）、`src/api/state.rs`（`downloads: Option<Arc<DownloadStore>>`。無ければ 503）、`src/main.rs`
- Test: `tests/api_downloads.rs`（既存の API テストのハーネスに合わせる）

**Interfaces:**
- Consumes: Task 1〜5、`api::selection::{snapshot, lookup}`
- Produces（JSON の形。Task 7 が使う）:
  - `POST /api/downloads/preview` `{selection, format, bitrate?}` → 200 `{selection_token, total, copy, transcode, lossy_to_lossy, missing, estimated_bytes, max_tracks, max_bytes, over_limit: null | "tracks" | "bytes"}`
  - `POST /api/downloads` `{selection_token, format, bitrate?}` → 202 `{job_id}`。token 切れ 409 `preview_stale`、上限超過 422 `over_limit`、対象 0 曲 409 `no_changes`。token は `lookup`（消費しない。同じ preview から何度でも）
  - `GET /api/downloads` → `{items: [{job_id, state, done, total, format, bitrate, tracks, created_at, finished_at, expires_at, bytes, available, error}]}`（`available` = done かつ期限内かつ `<id>.zip` がある。`error` は failed の `last_error`）
  - `GET /api/downloads/{job_id}/file` → 200 / 206、`Content-Type: application/zip`、`Content-Disposition: attachment; filename*=UTF-8''spindle-<format>-<job_id>.zip`、`X-Accel-Buffering: no`、`Accept-Ranges: bytes`。未完了 409 `not_ready`、期限切れ・無し 404

- [ ] **Step 1: 失敗するテスト** — `preview_counts_and_token`（FLAC 2・Opus 1 を mp3 → copy 0 / transcode 3 / lossy_to_lossy 1）、`preview_over_limit_tracks`（101 曲 → `"tracks"`）、`create_rejects_stale_token`（409）、`create_rejects_bad_bitrate`（400）、`list_ignores_part_and_expired`、`file_not_ready_and_expired`（409 / 404）、`file_supports_range`（`Range: bytes=0-9` → 206、`Content-Range: bytes 0-9/<size>`、ヘッダ 3 つ）
- [ ] **Step 2:** Run: `cargo test --test api_downloads` / Expected: FAIL
- [ ] **Step 3:** 実装。Range は `stream.rs` の `parse_range` / `ranged_body` / `range_not_satisfiable`、`percent_encode` は `playlists.rs` のものを再利用（必要なら `pub(crate)` にする）。missing の曲は preview で `missing` に数えて token の集合からは外さず、create 時に除く
- [ ] **Step 4:** Run: `cargo test && cargo clippy -- -D warnings` / Expected: PASS
- [ ] **Step 5:** `git commit -m "ダウンロードの API を足す"`

---

### Task 7: 画面

**Files:**
- Create: `web/src/lib/download.ts`、`web/src/lib/download.test.ts`、`web/src/hooks/useDownloads.ts`、`web/src/components/DownloadSection.tsx`
- Modify: `web/src/components/OperationsPanel.tsx`（`OpId` に `'download'`、`GROUPS` に `{ title: '書き出し', ops: [{ id: 'download', label: 'ダウンロード', nature: 'job', desc: '選択を形式を選んで zip で落とす' }] }`、switch に case）、`web/src/App.tsx`（`onJob` に `downloads.onJob(e)`）、`web/src/api/types.ts`

**Interfaces:**
- Consumes: Task 6 の JSON
- Produces（`download.ts`）:
  - `export const BITRATES: Record<'aac'|'opus'|'mp3', { def: number; options: number[] }>`（Global Constraints の値）
  - `export function shouldAutoDownload(e: { id: number; state: string }, startedHere: ReadonlySet<number>, visible: boolean, alreadyFetched: ReadonlySet<number>): boolean`
  - `export function previewWarning(p: { lossy_to_lossy: number }): string | null`（`"5 曲は非可逆からの再変換で音質が落ちます"`）
  - `export function itemLabel(i: { format: string; bitrate: number | null; tracks: number }): string`（`"MP3 320k · 40 曲"`）

- [ ] **Step 1: 失敗するテスト**（vitest）— `shouldAutoDownload`: done・このタブ・visible・未取得 → true、どれか 1 つ欠ければ false。`previewWarning` 0 件で null。`itemLabel` の FLAC は `"FLAC · 8 曲"`
- [ ] **Step 2:** Run: `cd web && npx vitest run src/lib/download.test.ts` / Expected: FAIL
- [ ] **Step 3:** 実装。③: 形式のラジオ、`<details>` の「詳細設定」にビットレートの `<select>`（aac/opus/mp3 のみ）、preview の内訳・見込みサイズ・警告・見つからない件数・上限超過の理由。選択・形式・ビットレートが変わったら preview を引き直す。④: [ダウンロードを準備]（上限超過・preview 未取得・`preview_stale` のときは止めて理由）、その下に「最近のダウンロード」（`GET /api/downloads`。準備中は `done / total` と [取り消し]（`/api/jobs/{id}/cancel`）、準備完了は大きさ・期限・[ダウンロード]、失敗は理由）。自動ダウンロードは `<a href="/api/downloads/{id}/file" download>` を作ってクリック。`visibilitychange` で visible になったときは何もしない（設計: 見ていなければボタン）。SSE の終端で一覧を引き直す
- [ ] **Step 4:** Run: `cd web && npx vitest run && npm run lint && npm run build` / Expected: PASS
- [ ] **Step 5:** `git commit -m "操作タブにダウンロードを足す"`

---

### Task 8: GC で期限切れの zip を消す

**Files:**
- Modify: `src/jobs/handlers/gc.rs`（`GcHandler` に `downloads: Option<(Arc<DownloadStore>, i64 /*retention_secs*/)>` を `with_downloads` で渡し、ジョブ行の掃除の前に `remove_expired`）、`src/jobs/note.rs`（`gc_note` に「期限切れのダウンロード N 件 · X MB」の行。0 件なら出さない）、`src/main.rs`
- Test: `src/jobs/note.rs` の既存テスト、`tests/` の GC ハンドラのテスト

- [ ] **Step 1: 失敗するテスト** — `gc_note_includes_downloads`、`gc_removes_expired_download_zips`（期限切れ 1・期限内 1 → 1 件消える）
- [ ] **Step 2:** Run: `cargo test gc` / Expected: FAIL
- [ ] **Step 3:** 実装（queued/running の download ジョブの id を DB から引いて `live_job_ids` に渡す）
- [ ] **Step 4:** Run: `cargo test && cargo clippy -- -D warnings` / Expected: PASS
- [ ] **Step 5:** `git commit -m "GC で期限切れのダウンロードを消す"`

---

### Task 9: 仕様・判断・手順書へ移す

**Files:**
- Create: `docs/decisions/D-117.md`、`docs/spec/07-pipeline/13-download.md`
- Modify: `docs/decisions/README.md`、`docs/spec/README.md`（目次）、`docs/spec/07-pipeline/README.md`、`docs/spec/08-jobs.md`、`docs/spec/09-http-api.md`、`docs/spec/12-ui/03-bulk-edit.md`、`docs/spec/13-config.md`、GC の記述（`docs/spec/` 内で GC の区分を列挙している節）、`docs/admin-guide/operations.md`（「外から https で使う」にダウンロードの段落: `X-Accel-Buffering: no` を付けていること、ヘッダを捨てるプロキシでは `proxy_buffering off;`、Range を通すこと、置き場がスナップショット対象外であることの確認）、`docs/user-guide/`（操作手順）、`CLAUDE.md`（禁止事項「非可逆 → 非可逆の再エンコード」に D-117 の例外 1 行）、`CHANGELOG.md`（Unreleased）
- Delete: `docs/development/2026-12-05-library-download-design.md`、この計画書

- [ ] **Step 1:** 設計書の各節を上の反映先へ移す（D-117 には「決定・理由（D-8 が守るものを壊さない）・置き場（/tmp、スナップショット対象外を 2026-12-05 に確認）・上限 100 曲はユーザ判断」）
- [ ] **Step 2:** Run: `cargo test && cargo clippy -- -D warnings && cargo fmt --check && (cd web && npx vitest run && npm run lint)` / Expected: PASS
- [ ] **Step 3:** `git commit -m "ダウンロードの仕様と D-117 を書く"`
