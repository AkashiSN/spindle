# 計画 4: Mac での CD 取り込み Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** `spindle-agent ui` を開いた Mac に USB ドライブで CD を入れると、すぐにサーバと同じコード・同じ既定値で吸い出し・照合・再リップ・CTDB 修復・`flac --verify` まで進み、Mac のステージングに「未送信」の盤として溜まる。待つ間に MusicBrainz の候補選び・品番 / JAN の手入力・下書きの修正ができ、照合の結論（「✓ 照合 OK — 返却して大丈夫です」など）を返却前に見届けられる。

**Architecture:** 品質の中核はすでに `spindle-cd` にある `rip_core`（D-120）をそのまま使い、サーバ側にしか無かったエンコード（`flac` + STREAMINFO の MD5 照合）・サイドカーの `RipEntry`・照会 API の入出力を `spindle-cd` へ移して両者で共有する（サーバの振る舞いは変えない）。agent は `rips/` モジュールに、ファイルが正のステージング（`<state_dir>/rips/<id>/`）、学習オフセットのファイル保存、ドライブのポーリングと自動開始（`DriveMonitor` + `MacDrive`）、パイプライン、ディスクなしの再照合を持つ。ローカル画面（D-121 の axum とガード）に盤・下書き・照会・SSE の API を足し、`web/src/local/` に 3 列の作業台の左と真ん中を作る。

**Tech Stack:** Rust（`spindle-cd`・`spindle-agent`・本体の小さな整理）、tokio / axum（SSE は `axum::response::sse`）、`tokio-util`（`CancellationToken`）、IOKit の `IOPMAssertion`（FFI、macOS のみ）、React + TypeScript（`web/local` 入口）、vitest。

**Spec:** `docs/development/2026-12-08-mac-rip-design.md`（「利用者が決めたこと」「画面」§1・§2・§3、「設計者の判断で決めたこと」「作り手に任せること」）。前提の判断: [D-119](../decisions/D-119.md)・[D-120](../decisions/D-120.md)・[D-121](../decisions/D-121.md)・[D-122](../decisions/D-122.md)。この計画が作る判断の記録は **D-123** だけ（計画 5 は D-124・D-125 を使う）。

## 利用者に確認したいこと

設計者の判断（利用者の確認待ち）のうち、この計画で採ったもの:

1. **`flac_compression` などの値はサーバから写して Mac の state に持つ（無ければサーバの既定値）**。取りに行くのは「ライブラリを更新」を押したときだけ（D-121 の「利用者の操作でだけ取る」に揃える）。まだ一度も取っていなければ既定値（`flac_compression = 8`・`retry_on_mismatch = 2`）で吸う
2. **「取り込み時に方式が複数あれば照合の良い方を送る」は入れない**。D-122 で読み取りは `cd-paranoia` の 1 方式に決まったため（2 つ目の方式が無い）

設計が触れていない・計画で決めた、利用者に見える振る舞い:

3. **Mac のステージングの FLAC にはタグを書かない**（サーバが公開のときに下書きから書く。計画 5）。Mac の本体（`lofty`）を agent に持ち込まず、送信までに何度直しても FLAC を書き換えないため。Mac のステージングの FLAC をほかのプレイヤーで開くと曲名が出ない
4. **取り込み済み（`Done`）の盤を入れ直しても自動では吸い直さない**。帯に「この盤は取り込み済みです（<日時>）」と「もう一度取り込む」を出す。前回が失敗・中断・取り消しで終わった盤を入れ直したときは、自動で新しい盤として取り込みを始める。「もう一度取り込む」と「取り込み直す」はいつも**新しい盤**として作り、前の取り込みは残す（送る前に消えないこと、の要件を守る）
5. **Mac の空き容量が 4 GiB 未満なら取り込みを始めない**（作業用の PCM が最大 4 本 × 約 850 MB できるため）
6. **取り込みが終わったら（結論が OK でなくても）排出する。失敗（読めない・盤が替わった・取り消し）のときは排出しない**（すぐ「取り込み直す」を押せるように）
7. **Mac の画面でも MusicBrainz の候補のジャケット画像を出す**（利用者が決めた。2026-12-08）。サーバの `/api/cd/cover/{release_id}` と同じく、エージェントが Cover Art Archive から取って返す（`spindle_cd::coverart::CoverArtClient::front`。MBID の検査・404 / 503 の写像・`Cache-Control: private, max-age=600` もサーバと同じ）。取るのは画面に出た候補の分だけ（`loading="lazy"`）
8. **category の選択肢はライブラリの写し（目録）にある category の一覧**（Mac はサーバの統制語彙を持たない。確定はサーバの承認）
9. **下書きは入力をやめて 1 秒で自動で保存する**（保存ボタンを置かない。待ち時間に直した内容を失わないため）

## Global Constraints

- CLAUDE.md の規約: 非テストコードで `unwrap()` / `expect()` / `panic!()` を使わない。外部プロセスは必ずタイムアウトと終了コード検査、stderr はログか失敗の文に出す。`sh -c` は使わず引数配列、パスは `--` の後（`ExternalCommand` の `PathStyle::DoubleDash`）。パスは `Path` / `PathBuf`。時刻は UNIX epoch 秒（`i64`）。ユーザ向け文字列・コメントは日本語
- 不変条件 1（ファイルが正）: Mac のステージングの状態の正は各盤のディレクトリのファイル（`disc.json`・`draft.json`・`spindle-inbox.json`・FLAC）。メモリの状態は起動時にファイルから作り直せること
- 禁止事項: 送る前の Mac の取り込みを消さない。この計画のコードは完成した盤のファイルを unlink しない（消してよいのは自分の作業用 `tmp/` だけ。成果物は世代 `a<N>/` ごとに作り、disc.json の 1 回の書き込みで切り替える。前の世代と確定しなかった世代は消さずに残す / 外す）
- 品質の同等性（設計「してはいけないこと」）: 照合の段・再リップ・修復・`flac --verify` は `spindle_cd::rip::rip_core` と共有のエンコードで通し、Mac 用に判定を書き直さない。既定値は `retry_on_mismatch = 2`、`prefer_ctdb = true`（`rip_core` が CTDB を優先する。D-13）、`flac -<flac_compression> --verify`（サーバと同じ引数列）
- 照合の結論が OK でないのに OK に見える表示をしない。「DB に無い」と「未照合（通信に失敗）」は OK と見た目を変える
- 画面の文言（設計で固定）: 帯「Mac（ローカル）」「サーバではありません」・琥珀色。左の見出し「取り込んだ盤」。結論「✓ 照合 OK — 返却して大丈夫です」「一部不一致」「DB に無い（照合できない）」「未照合（通信に失敗）」。一覧の印「照合 OK」「未照合」「DB に無い」。ライブラリの見出しは既存（「ライブラリ　サーバのライブラリの写し（<取得日時> 時点）」）。入れ方の案内は `brew install libcdio-paranoia` / `brew install flac`
- ローカル画面の安全（D-121）: 新しい `/api/local/*` は読み取り・SSE を含めてすべて既存の `ui::guard::guard`（セッション Cookie・Host の許可リスト・変更の CSRF）の内側に置く
- 小さな通信（MusicBrainz・AccurateRip・CTDB）だけをその場で行う。サーバへの通信はこの計画では「ライブラリを更新」に載せる設定の取得だけ
- macOS 専用のコード（`MacDrive` の配線・`IOPMAssertion`）は `#[cfg(target_os = "macos")]` で囲む。Linux の CI（`cargo clippy --workspace --all-targets -- -D warnings`・`cargo test --workspace`）が通ること。パイプラインとマネージャは `Drive` / `DiscReader` / `RipLookup` / `OffsetStore` の trait で受け、Linux でもフェイクで試験できる形にする
- `flac` が要る試験は既存の `require_flac!`（`tests/cd_place.rs`）と同じく、無ければ `eprintln!` して skip。ドライブ・ネットワークが要る試験は `#[ignore]`
- 依存は `cargo add` で入れる。`db/migrations` は触らない（この計画にスキーマ変更は無い）
- 検証: macOS で `cargo clippy -p spindle-cd -p spindle-agent --all-targets --features spindle-agent/fake,spindle-cd/fake -- -D warnings`、`cargo test -p spindle-cd --features fake`、`cargo test -p spindle-agent --features fake`、`cd web && npx vitest run && npm run lint && npm run build`。本体（サーバ）の変更は Linux の Docker で `cargo clippy --workspace --all-targets -- -D warnings` と該当の `cargo test --test ...`（コントローラが実行）
- コミットは `git -c commit.gpgsign=false commit`。コミットメッセージ・コード・文書に `https://claude.ai/` の URL を書かない

## Review Focus

1. 照会の通信が失敗した盤（CTDB が落ち、AccurateRip は 404）を「DB に無い」や「照合 OK」と見せてしまう → 「未照合（通信に失敗）」になる（Task 2 `verdict_lookup_failure_is_unverified_not_not_in_db`）
2. 検出から吸い出し開始までの間に別の盤に替わる・読み取りの途中で盤が抜かれる → 盤は「失敗」になり、FLAC が完成扱いで残らず（`artifacts == 0`）、結論は出ず、排出もしない（Task 8 `disc_swapped_mid_rip_marks_failed`・`disc_removed_during_read_marks_failed`。`rip_core` が盤の入れ替えを見るのは開始時だけで、読み取り中の抜き取りは読み取りの誤りとして出る）
3. 取り込み中・再照合の差し替え中に `spindle-agent ui` が落ちる・Mac が再起動する → 次の起動で「中断」になり、作業用の PCM は消え、下書きは残り、成果物は確定した世代だけを指す（新旧が混ざらない）（Task 5 `recover_marks_reading_as_interrupted_and_clears_tmp`・`crash_before_commit_keeps_old_generation`、Task 10 `recheck_crash_at_each_step_recovers`）
4. 取り込み済みの盤をうっかり入れ直す → 自動で吸い直さず、前の取り込みは上書きされない（Task 8 `reinserted_disc_does_not_start_new_rip`。`flac` が無い環境でも必ず走る）
5. Mac の空き容量が足りない → 吸い始める前に止まり、帯に理由が出る（Task 8 `insufficient_space_refuses_rip`）

---

### Task 1: エンコードと STREAMINFO の読み取りを `spindle-cd` へ移す

**Files:**
- Create: `spindle-cd/src/encode.rs`、`spindle-cd/src/flacinfo.rs`
- Modify: `spindle-cd/src/lib.rs`（`pub mod encode; pub mod flacinfo;`）、`spindle-cd/Cargo.toml`（`cargo add -p spindle-cd md-5`）
- Modify: `src/cd/place.rs`（`pcm_md5s` を削除して `pub use spindle_cd::encode::pcm_md5s;`、`encode_tracks` の中の `flac` 起動と MD5 照合を共有関数に置き換える。タグ書きは本体に残す）
- Modify: `src/media/fingerprint.rs`（`flac_streaminfo` / `flac_streaminfo_md5` / `FlacStreamInfo` を `spindle_cd::flacinfo` へ委譲。`flac_streaminfo_md5_at` など他の公開関数の名前と型は変えない）
- Test: `spindle-cd/src/encode.rs`・`spindle-cd/src/flacinfo.rs` の `#[cfg(test)] mod tests`、既存の `tests/cd_place.rs`・`tests/fingerprint.rs`（変更なしで通ること。`tests/cd_place.rs:268` の長さの試験はそのまま残り、再エクスポートを試す形になる）

**Interfaces:**
- Produces:
  - `pub const ENCODE_TIMEOUT: Duration`（1800 秒。今の `place.rs` の値）
  - `pub fn pcm_md5s(pcm: &Path, layout: &TrackLayout) -> std::io::Result<Vec<[u8; 16]>>`（本体から移すだけ。挙動同じ）
  - `pub fn track_file_names(toc: &Toc) -> Vec<String>`（`NN.flac`。本体の `src/cd/place.rs` から移し、本体は `pub use` で同じ名前のまま）
  - `pub struct RawEncode<'a> { pub flac: &'a Path, pub compression: u8, pub pcm: &'a Path, pub skip: u64, pub until: u64, pub out: &'a Path }`
  - `pub fn raw_encode_command(e: &RawEncode<'_>) -> ExternalCommand`（引数列はサーバの今の列と一字一句同じ: `-<min(compression,8)> --verify --silent --force-raw-format --endian=little --sign=signed --channels=2 --bps=16 --sample-rate=44100 --skip=<skip> --until=<until> -o <out> -- <pcm>`、タイムアウト `ENCODE_TIMEOUT`）
  - `pub async fn encode_raw_track(e: RawEncode<'_>, token: &CancellationToken) -> Result<(), EncodeError>`
  - `pub fn verify_streaminfo_md5(path: &Path, expected: [u8; 16]) -> Result<(), EncodeError>`（MD5 が未設定か違えば `Md5Mismatch`）
  - `pub enum EncodeError { Process(ProcessError), Md5Mismatch, Io(std::io::Error), Cancelled }`（thiserror、日本語の文）
  - `flacinfo`: `pub struct FlacStreamInfo { pub sample_rate: u32, pub channels: u32, pub bits_per_sample: u32, pub total_samples: u64, pub md5: [u8; 16], pub md5_offset: u64 }`、`pub fn flac_streaminfo<R: Read + Seek>(r: R) -> Result<FlacStreamInfo, FlacInfoError>`、`pub fn flac_streaminfo_md5<R: Read + Seek>(r: R) -> Result<Option<[u8; 16]>, FlacInfoError>`（先頭の ID3v2 を読み飛ばす。今の本体と同じ）

- [ ] **Step 1: 失敗するテストを書く**

```rust
#[test]
fn encode_args_match_server() {
    let e = RawEncode { flac: Path::new("flac"), compression: 9, pcm: Path::new("/t/a.pcm"),
                        skip: 0, until: 588, out: Path::new("/t/o.flac") };
    assert_eq!(raw_encode_command(&e).arg_list(), [
        "-8", "--verify", "--silent", "--force-raw-format", "--endian=little", "--sign=signed",
        "--channels=2", "--bps=16", "--sample-rate=44100", "--skip=0", "--until=588",
        "-o", "/t/o.flac", "--", "/t/a.pcm"]);
}

#[test]
fn pcm_md5s_rejects_wrong_length() { /* 長さが total_samples*4 でなければ InvalidData（本体の tests/cd_place.rs の試験を写す。本体側は残す） */ }

#[tokio::test]
async fn encode_then_verify_md5_roundtrip() {
    if !flac_available() { eprintln!("flac が無いので skip"); return; }  // このテストモジュールの private な補助（`flac --version` が通るか）。Task 2 で require_flac! に置き換えて消す
    // 2 トラックの擬似 PCM を encode_raw_track で 1 本ずつ作り、verify_streaminfo_md5 が pcm_md5s の値で Ok、
    // 1 バイト違う期待値で Err(EncodeError::Md5Mismatch)
}
```

- [ ] **Step 2: `cargo test -p spindle-cd encode` が「未定義」で落ちることを確かめる**
- [ ] **Step 3: `encode.rs` / `flacinfo.rs` を実装し、`src/cd/place.rs` の `encode_tracks` を `encode_raw_track` + `verify_streaminfo_md5` に置き換える**（`Md5Mismatch` は今と同じ `PlaceError::Md5Mismatch { number }` に写す。`Cancelled` は `PlaceError::Cancelled`）
- [ ] **Step 4: 通す** — macOS: `cargo test -p spindle-cd`。Linux（Docker）: `cargo test --test cd_place --test cd_rip_job --test fingerprint` が変更なしで PASS
- [ ] **Step 5: コミット** — `git add spindle-cd src/cd/place.rs src/media/fingerprint.rs Cargo.lock && git -c commit.gpgsign=false commit -m "spindle-cd: FLAC のエンコードと STREAMINFO の読み取りを共有する"`

---

### Task 2: 吸い出しの記録に「取り込んだ機器」と照会の失敗を残し、盤の結論を決める

**Files:**
- Modify: `spindle-cd/src/riplog.rs`（`RipReport` に 2 つの欄、`render_log` に 1 行）
- Modify: `spindle-cd/src/rip.rs`（`rip_core_inner` の CTDB / AccurateRip の照会失敗を `lookup_failures` に積む）
- Create: `spindle-cd/src/verdict.rs`、`spindle-cd/src/fake.rs`（`#[cfg(feature = "fake")]`）
- Modify: `spindle-cd/Cargo.toml`（`[features] fake = []`、`[dev-dependencies] spindle-cd = { path = ".", features = ["fake"] }`。機能を付けない `cargo test -p spindle-cd` / `cargo clippy -p spindle-cd --all-targets`（CI の agent-macos の手順）でも試験が fake を使えるようにするため）、`spindle-cd/tests/support/mod.rs`（中身を `spindle_cd::fake` へ移し、`pub use spindle_cd::fake::*;` だけにする）、`agent/Cargo.toml`（`[features] fake = ["spindle-cd/fake"]`）、`spindle-cd/src/encode.rs`（Task 1 の `flac_available()` を `require_flac!` に置き換えて消す）
- Modify（条件つき）: `.github/workflows/ci.yml`（cargo が自分自身への dev-dependency を受け付けなかったときだけ、257-258 行の `cargo clippy -p spindle-cd --all-targets` / `cargo test -p spindle-cd` に `--features fake` を足し、上の dev-dependency はやめる）
- Modify: `RipReport` を構造体リテラルで作っている箇所（`src/` と `tests/` の該当箇所。`origin: None, lookup_failures: Vec::new()` を足す）
- Test: `spindle-cd/src/verdict.rs` の tests、`spindle-cd/tests/rip_core.rs`

**Interfaces:**
- Produces:
  - `#[serde(tag = "kind", rename_all = "snake_case")] pub enum RipOrigin { Mac { host: String, drive: Option<String> } }`
  - `#[serde(rename_all = "snake_case")] pub enum LookupKind { Ctdb, Accuraterip }`、`pub struct LookupFailure { pub kind: LookupKind, pub error: String }`
  - `RipReport` に `#[serde(default, skip_serializing_if = "Option::is_none")] pub origin: Option<RipOrigin>` と `#[serde(default, skip_serializing_if = "Vec::is_empty")] pub lookup_failures: Vec<LookupFailure>`（既存のサイドカーはそのまま読める）
  - `render_log`: `origin` が `Some(Mac { host, drive })` のときだけ「日時」の次に `取り込み: Mac で取り込み（<host> / <drive。無ければ (不明)>）` の 1 行。`None`（サーバ）の rip.log は一字も変えない。照会の失敗の理由は rip.log に出さない（今の「照会せず」のまま。サーバの rip.log を変えない）
  - `verdict.rs`:
    - `#[serde(rename_all = "snake_case")] pub enum DiscVerdict { Ok, PartialMismatch, NotInDb, Unverified }`
    - `pub struct MethodTrack { pub matched: bool, pub confidence: u32 }`
    - `pub struct TrackCheck { pub number: u8, pub ctdb: Option<MethodTrack>, pub accuraterip: Option<MethodTrack>, pub ok: bool }`
    - `pub struct VerdictSummary { pub verdict: DiscVerdict, pub tracks: Vec<TrackCheck>, pub failed_lookups: Vec<LookupKind> }`（Serialize / Deserialize）
    - `pub fn disc_verdict(toc: &Toc, report: &RipReport) -> VerdictSummary`
  - `fake`（feature `fake`）: 今の `spindle-cd/tests/support/mod.rs` の `FakeDrive` / `FakeReader` / `FakeLookup` / `MemStore` と補助関数（`toc()`・`truth()`・`table()`・`delayed()` ほか）を名前を変えずに移す。移すときにライブラリのコードとして書き直す: `unwrap()` / `expect()` を使わない（`lock().unwrap_or_else(PoisonError::into_inner)`、失敗しうる組み立ては `Result` を返し、`toc()` は定数から作る失敗しうる補助を試験側が unwrap する。既存の agent の偽物 `server/fake.rs` / `music/fake.rs` と同じく 0 件）。`flac` が無ければ skip する `#[macro_export] macro_rules! require_flac`（本体の `tests/cd_place.rs` と同じ動き）もここに置き、spindle-cd と agent の試験で使う。足すもの: `FakeLookup::verifying(pcm: &[i16]) -> FakeLookup`（その PCM から作った CTDB と AccurateRip の項を持つ）、`FakeLookup::failing() -> FakeLookup`（`ctdb: None, ar: None`。照会は `Status(503)`）、`pub struct ScriptedDrive`（Mutex で持つ TOC の列と状態を試験から差し替えられ、`read_toc` は列を順に返す。`fn set_state(&self, DriveState)`・`fn push_toc(&self, Toc)`・`fn eject_calls(&self) -> usize`）。既存の `FakeDrive` は変えない（`rip_core.rs` を触らない）。照会の失敗の設定欄は足さない（`None` が既に 503）

結論の規則（`disc_verdict`。設計 §2「OK の条件」）:

```text
トラック i が ok  ⇔ CTDB が Some かつ offset == 0 かつ tracks[i].matched、または AccurateRip が同じ条件
Ok               ⇔ 全トラック ok（flac --verify まで終わった盤にだけ出す。呼び出し側の責務）
PartialMismatch  ⇔ Ok でなく、どちらかの手法が Some で outcome != NotFound（候補があって合わない）
Unverified       ⇔ 上のどれでもなく、lookup_failures が空でない または どちらかの手法が None（照会できなかった）
NotInDb          ⇔ それ以外（両方の手法が照会でき、どちらも NotFound）
failed_lookups   = lookup_failures の kind（重複なし）。古い記録で手法が None なら、その手法も入れる
```

- [ ] **Step 1: 失敗するテストを書く**

```rust
#[test]
fn verdict_lookup_failure_is_unverified_not_not_in_db() {
    // CTDB は照会に失敗（ctdb: None、lookup_failures に Ctdb）、AccurateRip は 404（Some(NotFound)）
    let s = disc_verdict(&toc(), &report(None, Some(not_found()), vec![failure(LookupKind::Ctdb)]));
    assert_eq!(s.verdict, DiscVerdict::Unverified);
    assert_eq!(s.failed_lookups, vec![LookupKind::Ctdb]);
}
#[test] fn verdict_ok_when_every_track_matches_some_method_at_offset_zero() { /* CTDB は 1・2 曲目、AR は 3 曲目だけ一致 → Ok */ }
#[test] fn verdict_ok_ignores_failed_other_method() { /* CTDB 全一致・AR 失敗 → Ok、failed_lookups = [Accuraterip] */ }
#[test] fn verdict_match_at_nonzero_offset_is_not_ok() { /* matched でも offset != 0 → PartialMismatch */ }
#[test] fn verdict_both_not_found_is_not_in_db() { /* 両方 Some(NotFound)・失敗なし → NotInDb */ }
#[test] fn verdict_old_report_without_failures_treats_none_as_unverified() { /* ctdb None・ar None・lookup_failures 空 → Unverified、failed_lookups = [Ctdb, Accuraterip] */ }
#[test] fn render_log_prints_mac_origin_only_when_present() {
    assert!(render_log(..., &mac_report).contains("取り込み: Mac で取り込み（mbp / PIONEER BD-RW   BDR-UD02）"));
    assert!(!render_log(..., &server_report).contains("取り込み:"));
}
```

`spindle-cd/tests/rip_core.rs` に `rip_core_records_lookup_failures`（`FakeLookup { ctdb: None, .. }`（照会は 503）→ `report.ctdb == None`、`report.lookup_failures == [LookupFailure { kind: Ctdb, .. }]`、`error` に `503` を含む）。

- [ ] **Step 2: 落ちることを確かめる** — `cargo test -p spindle-cd --features fake verdict` と `cargo test -p spindle-cd --features fake rip_core_records`（filter は 1 回に 1 つ）。続けて機能なしの `cargo test -p spindle-cd` と `cargo clippy -p spindle-cd --all-targets -- -D warnings` が自分自身への dev-dependency を受け付けることを確かめる（受け付けなければ Files の条件つきの ci.yml の変更に切り替える）
- [ ] **Step 3: 実装する**（`rip_core_inner` の照会の `Err` 分岐で `crate::error_chain(&e)` を `LookupFailure` に入れ、最後の `RipReport` に載せる。`origin` は `None` のまま。呼び出し側が入れる）
- [ ] **Step 4: 通す** — macOS: `cargo test -p spindle-cd --features fake`、`cargo test -p spindle-cd`（機能なし）、`cargo test -p spindle-agent --features fake --no-run`（agent の fake が spindle-cd の fake を有効にする）。Linux（Docker）: `cargo test --test cd_rip_job --test cd_riplog --test cd_place`
- [ ] **Step 5: コミット** — `git -c commit.gpgsign=false commit -m "spindle-cd: 取り込んだ機器と照会の失敗を記録し、盤の結論を決める"`

---

### Task 3: サイドカーの `RipEntry`・照会 API の入出力・照会先の既定値を `spindle-cd` で共有する

**Files:**
- Create: `spindle-cd/src/sidecar.rs`、`spindle-cd/src/lookupapi.rs`、`spindle-cd/src/endpoints.rs`
- Modify: `spindle-cd/src/musicbrainz.rs`（`pub fn is_mbid(s: &str) -> bool` を本体から移す）、`src/api/cd.rs:518` と `src/import/inbox.rs:148` の `is_mbid`（spindle-cd のものを再エクスポートして使う）
- Modify: `src/import/sidecar.rs`（`RipEntry` を `pub use spindle_cd::sidecar::RipEntry;` にし、`check` / `index_of` を拡張 trait `RipEntryExt` へ。`RipEntryError` は本体に残す）、`RipEntry::check` / `index_of` を呼ぶ箇所（`src/import/inbox.rs` ほか）に `use crate::import::sidecar::RipEntryExt;`
- Modify: `src/api/cd.rs`（`LookupBody` / `LookupResponse` / `TocTrackInfo` / `toc_tracks` と入力の検証を `spindle_cd::lookupapi` へ移し、ハンドラは呼ぶだけ）、`src/config.rs`（`default_musicbrainz_url` / `default_accuraterip_url` / `default_ctdb_url` / `default_cover_art_url` が `spindle_cd::endpoints` の定数を返す）
- Test: `tests/mac_sidecar.rs`（新規。本体側）、既存の `tests/cd_lookup_api.rs`・`tests/cd_status_api.rs`（変更なしで通ること）、`spindle-cd/src/lookupapi.rs` の tests

**Interfaces:**
- Produces:
  - `spindle_cd::sidecar::RipEntry`（フィールド・serde は今の本体と同じ: `toc`・`metadata`・`files`・`isrcs`・`mcn`・`log`・`report`）、`pub const SIDECAR_NAME: &str = "spindle-inbox.json"`、`pub const SIDECAR_VERSION: u32 = 1`
  - `pub struct RipSidecar { pub version: u32, pub category: Option<String>, pub rip: RipEntry }`（Mac が書く形。本体の `Sidecar` がそのまま読めること）
  - 本体: `pub trait RipEntryExt { fn check(&self) -> Result<Toc, RipEntryError>; fn index_of(&self, name: &str) -> Option<usize>; }`（中身は今の `impl RipEntry` のまま。`canonical_key` は本体のものを使い続ける）
  - `lookupapi`: `LookupBody`（Deserialize。今の欄そのまま）、`LookupResponse`（Serialize だけ。spindle-cd の `ReleaseCandidate` などに Deserialize を足さない。agent の試験は `serde_json::Value` で読む）、`TocTrackInfo`（Serialize + Deserialize）、`pub struct LookupInputs { pub isrcs: Vec<String>, pub mcn: Option<String>, pub catno: Option<String>, pub release: Option<String> }`、`pub fn lookup_inputs(body: &LookupBody, toc: &Toc) -> Result<LookupInputs, String>`（エラーの文は今のハンドラと一字一句同じ。`mcn` は盤の MCN が先、無ければ手入力の JAN）、`pub fn disc_query<'a>(toc: &'a Toc, inputs: &'a LookupInputs, body: &LookupBody) -> DiscQuery<'a>`、`pub fn lookup_response(toc: &Toc, r: DiscLookup) -> LookupResponse`、`pub fn toc_tracks(toc: &Toc) -> Vec<TocTrackInfo>`
  - `endpoints`: `pub const DEFAULT_MUSICBRAINZ_URL: &str = "https://musicbrainz.org/ws/2/"`、`DEFAULT_ACCURATERIP_URL = "http://www.accuraterip.com/accuraterip/"`、`DEFAULT_CTDB_URL = "http://db.cuetools.net/lookup2.php"`、`DEFAULT_COVER_ART_URL = "https://coverartarchive.org/"`（本体の `default_cover_art_url` が返す値）、`pub fn agent_user_agent(version: &str) -> String`（`spindle-agent/<版> ( https://github.com/AkashiSN/spindle )`。今の `agent/src/main.rs::drive_offset` の UA と同じ）

- [ ] **Step 1: 失敗するテストを書く**

```rust
// tests/mac_sidecar.rs（本体）
#[test]
fn rip_sidecar_parses_as_server_sidecar() {
    let entry = sample_rip_entry_with_mac_origin();  // report.origin = Some(Mac { host: "mbp", drive: Some(..) })
    let bytes = serde_json::to_vec(&RipSidecar { version: 1, category: Some("JPOP".into()), rip: entry.clone() }).unwrap();
    let s = Sidecar::parse(&bytes).unwrap();
    assert_eq!(s.rip.as_ref(), Some(&entry));
    assert_eq!(s.category.as_deref(), Some("JPOP"));
    assert!(s.rip.unwrap().check().is_ok());
}
// spindle-cd/src/lookupapi.rs
#[test] fn lookup_inputs_prefers_disc_mcn_over_typed_barcode() { /* mcn と barcode の両方 → inputs.mcn は盤の値 */ }
#[test] fn lookup_inputs_rejects_bad_isrc_with_server_message() { /* "ISRC の形が不正: \"X\"（英数字 12 文字）" */ }
```

- [ ] **Step 2: 落ちることを確かめる**（Linux（Docker）: `cargo test --test mac_sidecar`、macOS: `cargo test -p spindle-cd lookupapi`）
- [ ] **Step 3: 移して本体を呼び出しに置き換える**
- [ ] **Step 4: 通す** — Linux（Docker）: `cargo test --test mac_sidecar --test cd_lookup_api --test cd_status_api --test cd_place` と `cargo test --lib import::`（inbox の bind_rip の既存テスト）。macOS: `cargo test -p spindle-cd`
- [ ] **Step 5: コミット** — `git -c commit.gpgsign=false commit -m "spindle-cd: サイドカーの吸い出しの記録と照会 API の入出力を共有する"`

---

### Task 4: 吸い出しの設定をサーバから写す（`GET /api/agent/rip-settings`）

**Files:**
- Modify: `agent-proto/src/lib.rs`（`RipSettings`）、`src/api/agent.rs`（`.route("/rip-settings", get(rip_settings))`）
- Create: `agent/src/rips/mod.rs`、`agent/src/rips/settings.rs`
- Modify: `agent/src/lib.rs`（`pub mod rips;`）、`agent/src/server.rs`（`Server::rip_settings`）、`agent/src/server/fake.rs`、`agent/src/catalog.rs`（`refresh` に `&RipSettingsStore` を足し、最後に設定も取る）、`agent/src/main.rs`（CLI からの `refresh` の呼び出しがあれば合わせる）、`agent/src/ui/api.rs`（`RefreshBody` に `rip_settings: bool`）
- Test: `tests/agent_api.rs`（本体）、`agent/tests/catalog.rs`、`agent/src/rips/settings.rs` の tests

**Interfaces:**
- Produces:
  - `agent_proto::RipSettings { pub flac_compression: u8, pub retry_on_mismatch: u32 }`、`impl Default`（8・2。サーバの既定値と同じ）
  - サーバ: `GET /api/agent/rip-settings` → 200 `RipSettings`（`config.encode.flac_compression`・`config.rip.retry_on_mismatch`）。Bearer（既存の `agent::guard`）
  - `trait Server` に `fn rip_settings(&self) -> Result<Option<RipSettings>>`（404 は `Ok(None)` = 古いサーバ。Access の扱いは既存の `send`）
  - `agent::rips::settings::RipSettingsStore::new(state_dir: &Path)`、`fn load(&self) -> Result<StoredRipSettings>`（無い・読めなければ既定値と `fetched_at: None`。読めないときは警告を出す）、`fn save(&self, s: &RipSettings, now: i64) -> Result<()>`。ファイルは `<state_dir>/cd/rip-settings.json`、書き込みは `state::write_durable`
  - `pub struct StoredRipSettings { pub fetched_at: Option<i64>, pub settings: RipSettings }`
  - `catalog::refresh(store: &CatalogStore, settings: &RipSettingsStore, server: &dyn Server, now: i64) -> Result<RefreshSummary>`（引数を 1 つ足す。呼び出し側の `ui/api.rs::refresh` と CLI を直す）: 目録の取得に成功したら `rip_settings()` も取り、`Some` なら保存。設定の取得の失敗は目録の更新を失敗にしない（`RefreshSummary.rip_settings_updated: bool`）

- [ ] **Step 1: 失敗するテストを書く** — `tests/agent_api.rs::rip_settings_returns_server_values`（設定 `flac_compression = 5`・`retry_on_mismatch = 3` → JSON がその値、Bearer 無しは 401）。`agent/tests/catalog.rs::refresh_saves_rip_settings`（FakeServer に設定 → refresh 後 `RipSettingsStore::load` が同じ値と `fetched_at = Some(now)`）、`refresh_keeps_defaults_when_server_lacks_settings`（`Ok(None)` → 既定値のまま、refresh は成功）。`settings.rs::corrupt_file_falls_back_to_defaults`
- [ ] **Step 2: 落ちることを確かめる**（Linux: `cargo test --test agent_api rip_settings`、macOS: `cargo test -p spindle-agent --features fake catalog`）
- [ ] **Step 3: 実装する**
- [ ] **Step 4: 通す**（同じコマンド）
- [ ] **Step 5: コミット** — `git -c commit.gpgsign=false commit -m "agent: 吸い出しの設定をライブラリの更新と一緒にサーバから写す"`

---

### Task 5: Mac のステージング（ファイルが正）と学習オフセットの置き場

**Files:**
- Create: `agent/src/rips/store.rs`、`agent/src/rips/offsets.rs`
- Modify: `agent/src/rips/mod.rs`（`pub mod store; pub mod offsets;`）
- Modify: `agent/Cargo.toml`（`cargo add -p spindle-agent tokio-util`、tokio に `time` `fs` を足す）、`agent/src/state.rs`（`write_durable` を `pub(crate)` のまま `rips` から使う）
- Test: 各ファイルの `#[cfg(test)] mod tests`

**ステージングの形**（計画での判断: 置き場は `<state_dir>/rips`。state のディレクトリは既に `SPINDLE_AGENT_STATE_DIR` で変えられる）:

```text
<state_dir>/rips/<disc id 16 桁の 16 進>/
  disc.json            盤の状態（正）。DiscRecord。artifacts = 今の成果物の世代番号（0 = まだ無い）
  draft.json           下書き。DraftFile（disc.json と別のファイル: 吸い出し中の書き込みと下書きの保存がぶつからない）
  a<N>/                成果物の世代 N（一式で 1 単位。中身は書いた後に変えない）
    NN.flac            完成したトラック（タグなし。TOC の番号。サーバの track_file_names と同じ名前）
    rip.log disc.cue disc.toc
    spindle-inbox.json RipSidecar（吸い出しの記録 + 取り込んだ機器）
  tmp/                 作業用（PCM・エンコード途中）。起動時と各実行の終わりに消す。成果物は決して置かない
<state_dir>/cd/offsets.json   学習したオフセット（型番ごと）
```

**成果物の世代の切り替え**（計画での判断: ファイルを 1 本ずつ入れ替えると途中で止まったときに新旧が混ざるので、世代で切り替える）:

```text
組み立て: 新しい世代 a<N+1>/ に一式（FLAC・rip.log・disc.cue・disc.toc・spindle-inbox.json）を書いて fsync する。
          FLAC が変わらないとき（修復なしの再照合）は a<N>/ の FLAC を a<N+1>/ へ hard link する（中身を書き換えない）
確定:     disc.json を artifacts = N+1・tracks・rip_id・verdict に書き換える 1 回の write_durable（tmp + rename + fsync）が唯一の確定点。
          ここより前に止まれば旧世代のまま、後なら新世代
前の世代: a<N>/ は消さない（Library に入るまで残す。消すのは計画 6）
recover:  disc.json の artifacts より大きい番号の a<M>/ は確定していない組み立ての残り → abandoned-a<M>-<epoch>/ へ rename して外す
          （消さない。確定した世代と旧世代には触れない）。tmp/ の掃除は成果物の世代に及ばない
```

**Interfaces:**
- Produces:
  - `pub struct DiscId(String)`（16 桁の小文字 16 進。`DiscId::new() -> Result<DiscId>`、`DiscId::parse(&str) -> Option<DiscId>`。パスの部品にする前に必ず検証）
  - `pub enum RipState { Reading, Encoding, Done, Failed, Interrupted, Cancelled }`（serde snake_case）
  - `pub struct TrackFile { pub name: String, pub number: u8, pub pcm_md5: String, pub samples: u64, pub size: u64 }`（`pcm_md5` は 16 進 32 桁）
  - `pub struct DiscRecord { pub version: u32, pub id: DiscId, pub rip_id: String, pub created_at: i64, pub updated_at: i64, pub host: String, pub drive_model: Option<String>, pub toc: String, pub ids: DiscIds, pub state: RipState, pub error: Option<String>, pub tracks: Vec<TrackFile>, pub verdict: Option<VerdictSummary>, pub artifacts: u32 }`。`rip_id` は 32 桁の 16 進の乱数で、**完成した FLAC の中身が変わるたびに振り直す**（計画 5 の送信の id。中身と結びつける）
  - `pub struct TypedIds { pub catno: String, pub barcode: String }`、`pub struct DraftFile { pub version: u32, pub metadata: DiscMetadata, pub base: DiscMetadata, pub typed: TypedIds, pub rev: u64, pub updated_at: i64 }`（`base` は候補を写した直後の値。画面の「直した欄」の比較元）
  - `pub struct StagingStore`、`impl StagingStore { pub fn new(state_dir: &Path) -> Self; pub fn create(&self, n: NewDisc) -> Result<DiscRecord>; pub fn load(&self, id: &DiscId) -> Result<DiscRecord>; pub fn update(&self, id: &DiscId, f: impl FnOnce(&mut DiscRecord) -> Result<()>) -> Result<DiscRecord>; pub fn list(&self) -> Result<Vec<Listed>>; pub fn disc_dir(&self, id: &DiscId) -> PathBuf; pub fn tmp_dir(&self, id: &DiscId) -> PathBuf; pub fn artifact_dir(&self, id: &DiscId, generation: u32) -> PathBuf; pub fn begin_generation(&self, r: &DiscRecord) -> Result<(u32, PathBuf)>; pub fn commit_generation(&self, r: &mut DiscRecord, generation: u32, fault: &dyn Fn(CommitStep) -> bool) -> Result<()>; pub fn load_draft(&self, id: &DiscId) -> Result<DraftFile>; pub fn save_draft(&self, id: &DiscId, d: &DraftFile) -> Result<()>; pub fn recover(&self) -> Result<Vec<DiscId>>; pub fn find_by_toc(&self, ctdb_toc: &str) -> Result<Option<DiscRecord>> }`
  - `pub struct NewDisc { pub toc: Toc, pub ids: DiscIds, pub drive_model: Option<String>, pub host: String, pub now: i64 }`（`create` は空の下書き（TOC の曲数の空行、`disc_no = 1`・`disc_count = 1`）も書く）
  - `pub enum Listed { Ok(DiscRecord), Broken { dir: String, reason: String } }`（読めない盤は消さずに一覧に理由つきで出す）
  - `begin_generation`: `a<artifacts+1>/` を作って返す（既にあれば上の recover と同じく外してから作る）。`commit_generation`: 新世代の全ファイルを fsync 済みと確かめ、`artifacts` を書き換えた disc.json を 1 回の `write_durable` で書く（確定点）
  - `pub enum CommitStep { AfterAssemble, BeforeCommit, AfterCommit }`（障害注入。本番は `&|_| false`）
  - `recover`: `Reading` / `Encoding` の盤を `Interrupted`（`error` = 「取り込みが中断されました。盤を入れて「取り込み直す」を押してください」）にし、確定していない世代 `a<M>/`（M > artifacts）を `abandoned-a<M>-<epoch>/` へ外し、全盤の `tmp/` を消す。返り値は直した盤
  - `find_by_toc`: 同じ CTDB 形式の TOC の盤のうち、`Done` の一番新しいもの（失敗・中断・取り消しの盤は数えない）
  - `update`: プロセス内の盤ごとの Mutex（`HashMap<DiscId, Arc<Mutex<()>>>`。ファイルの排他ロックは使わない。不変条件 5）の中で load → `f` → `write_durable`。disc.json を書くのは `create` / `update` / `commit_generation` / `recover` だけで、どれも同じ盤ごとの鍵を取る（計画 5 の送信の状態の書き込みと、吸い出し・再照合の確定が互いの更新を消さない）。`save` は置かない
  - `offsets.rs`: `pub struct FileOffsetStore`、`FileOffsetStore::new(state_dir: &Path)`、`impl spindle_cd::rip::OffsetStore`（`learned` / `learn`。同じ型番は置き換え、`{ "<型番>": { "offset", "method", "confidence", "learned_at" } }`。読めないファイルは `OffsetStoreError`（D-120 の 4: 吸い出しを止める。文に `offsets.json` のパスと「消すと AccurateRip の表からやり直します」を含める））。blocking の I/O は `spawn_blocking`

- [ ] **Step 1: 失敗するテストを書く**

```rust
#[test] fn create_then_load_roundtrip() { /* create → load が同じ DiscRecord、draft.json は空行が TOC の曲数 */ }
#[test]
fn recover_marks_reading_as_interrupted_and_clears_tmp() {
    let (store, id) = disc_in_state(RipState::Reading);
    std::fs::write(store.tmp_dir(&id).join("x.pcm"), b"pcm").unwrap();
    save_draft_title(&store, &id, "直した曲名");
    assert_eq!(store.recover().unwrap(), vec![id.clone()]);
    assert_eq!(store.load(&id).unwrap().state, RipState::Interrupted);
    assert!(!store.tmp_dir(&id).join("x.pcm").exists());
    assert_eq!(store.load_draft(&id).unwrap().metadata.tracks[0].title, "直した曲名");
}
#[test] fn recover_leaves_done_discs_untouched() { /* Done の a<N>/ と disc.json は変わらない */ }
#[test]
fn crash_before_commit_keeps_old_generation() {
    // a1 が確定済み。begin_generation → 新しいファイルを途中まで置く（AfterAssemble / BeforeCommit の各点で止める）→ recover
    // → disc.json.artifacts == 1、a1 の全ファイルが元のまま、a2 は abandoned-a2-* に外れている（消えていない）
}
#[test]
fn crash_after_commit_keeps_new_generation() {
    // AfterCommit で止める → recover → artifacts == 2、a2 の全ファイルがそろっている、a1 も残る
}
#[test] fn tmp_cleanup_never_touches_artifact_generations() { }
#[test] fn list_reports_broken_dir_with_reason_and_keeps_it() { /* 壊れた disc.json → Listed::Broken、ディレクトリは残る */ }
#[test] fn find_by_toc_returns_newest_done_only() { /* 同じ TOC で Done（古い）と Failed（新しい）→ Done の方。Failed だけなら None */ }
#[test] fn concurrent_updates_do_not_lose_fields() { /* 2 スレッドが別の欄を update で 100 回ずつ書く → 両方の欄が最後の値 */ }
#[test] fn disc_id_rejects_path_like_values() { assert!(DiscId::parse("../x").is_none()); }
#[tokio::test] async fn learn_then_learned_and_same_model_replaced() { }
#[tokio::test] async fn corrupt_offsets_file_is_error() { /* learned が Err、文に offsets.json */ }
```

- [ ] **Step 2: `cargo test -p spindle-agent --features fake rips::` が落ちることを確かめる**
- [ ] **Step 3: 実装する**
- [ ] **Step 4: 通す**（同じコマンド）
- [ ] **Step 5: コミット** — `git -c commit.gpgsign=false commit -m "agent: Mac のステージングと学習オフセットをファイルで持つ"`

---

### Task 6: 外部コマンドの検出と入れ方の案内、スリープの抑止

**Files:**
- Create: `agent/src/tools.rs`、`agent/src/sleep.rs`
- Modify: `agent/src/lib.rs`、`agent/src/ui/mod.rs`（`cloudflared_available` / `is_executable` を `tools` へ移して呼ぶ。`/api/local/status` の既存の `tools.cloudflared` は残す）、`agent/Cargo.toml`（macOS の依存に `core-foundation`）
- Test: 各ファイルの tests

**Interfaces:**
- Produces:
  - `pub enum Tool { CdParanoia, Flac, Cloudflared }`、`impl Tool { pub fn program(self) -> &'static str; pub fn env_var(self) -> &'static str; pub fn install_hint(self) -> &'static str }`。環境変数は `SPINDLE_AGENT_CD_PARANOIA` / `SPINDLE_AGENT_FLAC` / `SPINDLE_AGENT_CLOUDFLARED`（既存）。案内は `brew install libcdio-paranoia` / `brew install flac` / cloudflared は既存の画面の案内のまま
  - `pub struct ToolInfo { pub tool: Tool, pub path: Option<PathBuf>, pub problem: Option<String> }`（環境変数のファイルが実行できなければ `path: None`、`problem` = 「SPINDLE_AGENT_FLAC のファイルを実行できません（<パス>）」）
  - `pub fn locate_with(tool: Tool, env: &dyn Fn(&str) -> Option<OsString>, path_var: Option<OsString>) -> ToolInfo`、`pub fn locate(tool: Tool) -> ToolInfo`
  - `pub struct ToolReport { pub cd_paranoia: ToolInfo, pub flac: ToolInfo, pub cloudflared: ToolInfo }`、`pub fn detect() -> ToolReport`、`impl ToolReport { pub fn can_rip(&self) -> bool }`（cd-paranoia と flac の両方）
  - `sleep.rs`（計画での判断: `caffeinate` を起動せず IOKit の `IOPMAssertionCreateWithName` を使う。外部プロセスのタイムアウトと寿命の管理が要らず、プロセスが落ちれば OS が解く）: `pub struct PowerAssertion`、`pub fn hold(reason: &str) -> Result<PowerAssertion>`、`Drop` で `IOPMAssertionRelease`。種類は `PreventUserIdleSystemSleep`。macOS 以外は何もしない同名の型

- [ ] **Step 1: 失敗するテストを書く** — `locate_prefers_env_override`、`locate_finds_on_path`（tempdir に実行ビットつきのファイル）、`locate_reports_non_executable_override`、`can_rip_needs_both_paranoia_and_flac`、`install_hints_are_brew_commands`（`Tool::CdParanoia.install_hint() == "brew install libcdio-paranoia"`、`Tool::Flac.install_hint() == "brew install flac"`）。macOS のみ `#[cfg(target_os = "macos")] power_assertion_hold_and_release`（`hold("spindle-agent の試験")` が Ok、drop で落ちない）
- [ ] **Step 2: 落ちることを確かめる** — `cargo test -p spindle-agent --features fake tools` と `cargo test -p spindle-agent --features fake sleep`（filter は 1 回に 1 つ）
- [ ] **Step 3: 実装する**（FFI は `#[link(name = "IOKit", kind = "framework")]`、文字列は既存の `core-foundation` を agent の macOS 依存に足して CFString を作る）
- [ ] **Step 4: 通す**（同じコマンド。Linux で no-op がビルドされることは CI の clippy で見る）
- [ ] **Step 5: コミット** — `git -c commit.gpgsign=false commit -m "agent: 外部コマンドを探して入れ方を案内し、取り込み中はスリープを止める"`

---

### Task 7: 1 枚の取り込みのパイプライン

**Files:**
- Create: `agent/src/rips/pipeline.rs`、`agent/src/rips/events.rs`
- Modify: `agent/src/rips/mod.rs`（`pub mod pipeline; pub mod events;`）
- Test: `agent/tests/rip_pipeline.rs`

**Interfaces:**
- Consumes: `spindle_cd::rip::{rip_core, RipCoreEnv, RipOutcome, RipProgress, ProgressFn}`、Task 1 の `encode_raw_track` / `verify_streaminfo_md5` / `pcm_md5s`、Task 2 の `RipOrigin` / `disc_verdict`、Task 3 の `RipSidecar` / `RipEntry`、`spindle_cd::riplog::{render_log, render_cue, render_toc, companion_names}`、Task 1 の `track_file_names`、Task 5 の `StagingStore`
- Produces:
  - `events.rs`: `pub struct DriveView { pub state: DriveState, pub model: Option<String>, pub offset: Option<i32>, pub offset_source: Option<OffsetSource>, pub error: Option<String>, pub tracks: Vec<TocTrackInfo>, pub known_disc: Option<DiscId>, pub ripping: Option<DiscId>, pub blocked: Option<String> }`（全欄をここで定義する。`blocked` は自動開始しない理由。値を埋めるのは Task 8）、`#[serde(tag = "type", rename_all = "snake_case")] pub enum LocalEvent { Drive(DriveView), Disc(DiscSummary), Progress { disc: DiscId, progress: RipProgress } }`、`#[derive(Clone)] pub struct EventBus`（`tokio::sync::broadcast`、容量 256）、`EventBus::new()`、`fn send(&self, e: LocalEvent)`（受け手がいなくても誤りにしない）、`fn subscribe(&self) -> broadcast::Receiver<LocalEvent>`
  - `pub struct DiscSummary { pub id: DiscId, pub rip_id: String, pub created_at: i64, pub state: RipState, pub error: Option<String>, pub verdict: Option<DiscVerdict>, pub album: String, pub album_artist: String, pub track_count: usize, pub bytes: u64 }`、`pub fn summary_of(r: &DiscRecord, d: &DraftFile) -> DiscSummary`
  - `pub struct PipelineEnv { pub store: Arc<StagingStore>, pub flac: PathBuf, pub settings: RipSettings, pub host: String, pub events: EventBus }`
  - `pub struct PipelineParts { pub store: Arc<StagingStore>, pub flac: PathBuf, pub settings: Arc<RipSettingsStore>, pub host: String, pub events: EventBus }`、`impl PipelineParts { pub fn env(&self) -> Result<PipelineEnv> }`（設定を読み直して作る。吸い出しのたびに呼ぶ）
  - `impl PipelineEnv { pub fn core_env(&self, id: &DiscId, reader: Arc<dyn DiscReader>, drive: Arc<dyn Drive>, lookup: Arc<dyn RipLookup>, offsets: Arc<dyn OffsetStore>, device: PathBuf) -> RipCoreEnv }`（設定から `retries = settings.retry_on_mismatch`、`encoder_label = "flac -<min(c,8)> --verify"`（サーバと同じ文字列）、`tmp_dir = store.tmp_dir(id)`、`drive_offset = Auto` を入れる。Task 8 もこれで作る）
  - `pub async fn assemble_generation(env: &PipelineEnv, id: &DiscId, generation: u32, pcm: &Path, toc: &Toc, report: &RipReport, draft: &DraftFile, token: &CancellationToken) -> Result<Vec<TrackFile>, PipelineError>`（`a<generation>/` に FLAC（エンコード・MD5 の照合・Encode の進捗）・rip.log・disc.cue・disc.toc・spindle-inbox.json を書く。Task 10 の修復・オフセット検出の経路も呼ぶ）
  - `pub async fn rip_disc(env: &PipelineEnv, core: &RipCoreEnv, id: &DiscId, token: CancellationToken) -> Result<DiscRecord, PipelineError>`
  - `pub enum PipelineError { Core(RipCoreError), Encode(EncodeError), Store(crate::Error), NotDone, Cancelled }`（`NotDone` は Task 10 の再照合が Done でない盤に使う）（文は日本語。`DiscChanged` は「ドライブの盤が取り込みを始めた盤と違います」）

手順（`rip_disc`）:

```text
1. disc.json を Reading に（update）。RipCoreEnv は呼び出し側が env.core_env で作る
2. rip_core(core, &toc, draft.metadata.disc_no, progress → events.Progress, token)
3. report.origin = Some(RipOrigin::Mac { host, drive: report.drive.clone() })
4. Encoding に。begin_generation で a<1>/ を作り assemble_generation: pcm_md5s → トラックごとに tmp/NN.flac へ encode_raw_track →
   verify_streaminfo_md5 → a<1>/NN.flac へ rename → RipProgress { phase: Encode, track_no: <終えたトラック>, done: <終えた曲数>, total: <曲数> } を流す
   （rip_core は Read / Verify / Repair しか出さないので Encode はパイプラインが出す。サーバと同じく track_no は終えたトラック。lib/cdRip.ts がそう読む）
5. 同梱ファイル: 今の下書き（with_placeholder_titles）で render_log / render_cue / render_toc（states は track_state の写像。
   サーバの place_disc と同じ "not_attempted" の既定）→ a<1>/ に rip.log / disc.cue / disc.toc
6. a<1>/spindle-inbox.json = RipSidecar { version: 1, category: draft.metadata.category, rip: RipEntry { toc: ctdb_toc,
   metadata: draft.metadata, files, isrcs, mcn, log: "rip.log", report } }
   同梱ファイルの名前はステージングでは常に rip.log / disc.cue / disc.toc（計画での判断: ステージングは内部の置き場で、disc_no は取り込みの後にも
   変わりうる。サーバへの公開の名前は計画 5 の build_publish が companion_names で描き直す。D-123 に記す）
7. commit_generation（tracks（pcm_md5・samples・size）・verdict = disc_verdict・state = Done を同じ 1 回の書き込みで）。tmp を消す
失敗・取り消し: disc.json を Failed / Cancelled（error に文）にし、tmp を消し、確定していない a<1>/ を recover と同じ規則で外す
（この実行の前に完成していたファイルは無い: 取り込み直しは新しい盤として作るため）
```

- [ ] **Step 1: 失敗するテストを書く**（`spindle_cd::fake` の `FakeDrive` / `FakeReader` / `FakeLookup` / `MemStore` を使う。`flac` が要る試験は `require_flac!` で skip）

```rust
#[tokio::test]
async fn rip_disc_produces_verified_staging() {
    require_flac!();
    let (env, core, id) = setup(FakeLookup::verifying(&truth()));
    let r = rip_disc(&env, &core, &id, CancellationToken::new()).await.unwrap();
    assert_eq!(r.state, RipState::Done);
    assert_eq!(r.verdict.unwrap().verdict, DiscVerdict::Ok);
    let names: Vec<_> = r.tracks.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(names, ["01.flac", "02.flac", "03.flac"]);
    let side: RipSidecar = read_json(env.store.artifact_dir(&id, r.artifacts).join("spindle-inbox.json"));
    assert!(matches!(side.rip.report.origin, Some(RipOrigin::Mac { .. })));
    assert!(read_to_string(env.store.artifact_dir(&id, r.artifacts).join("rip.log")).contains("取り込み: Mac で取り込み"));
    assert!(!env.store.tmp_dir(&id).exists() || is_empty_dir(env.store.tmp_dir(&id)));
}
#[tokio::test] async fn rip_disc_uses_server_retry_count() { /* PipelineEnv を RipSettings { retry_on_mismatch: 2, flac_compression: 5 } から作り、core_env で RipCoreEnv を作る。照合が通らない FakeLookup → FakeReader.calls == 3、core.encoder_label == "flac -5 --verify" */ }
#[tokio::test] async fn rip_disc_unverified_when_lookups_fail() { require_flac!(); /* CTDB 503・AR 503 → Done、verdict Unverified、FakeReader.calls == 1 */ }
#[tokio::test] async fn rip_disc_cancel_marks_cancelled_and_leaves_no_flac() { }
#[tokio::test] async fn rip_disc_emits_progress_events() { require_flac!(); /* Read の Progress と、トラックごとの Encode の Progress（track_no = 終えたトラック、done = 1..=3、total = 3）が bus に流れる */ }
```

- [ ] **Step 2: 落ちることを確かめる** — `cargo test -p spindle-agent --features fake --test rip_pipeline`
- [ ] **Step 3: 実装する**
- [ ] **Step 4: 通す**（同じコマンド。Linux の CI でも走る）
- [ ] **Step 5: コミット** — `git -c commit.gpgsign=false commit -m "agent: 1 枚の取り込みをサーバと同じ中核で通し、ステージングに置く"`

---

### Task 8: ドライブの見張りと自動開始（`RipManager`）

**Files:**
- Create: `agent/src/rips/manager.rs`
- Modify: `agent/src/rips/mod.rs`（`pub mod manager;`）、`agent/Cargo.toml`（rustix に `system` の機能を足す。ホスト名に使う）
- Test: `agent/tests/rip_manager.rs`

**Interfaces:**
- Consumes: `spindle_cd::device::{Drive, DriveMonitor, DriveState}`（ポーリングと ISRC / MCN の読み取りは既存の `DriveMonitor::poll` が TOC と一緒に行う）、`spindle_cd::rip::{DiscReader, RipLookup, OffsetStore, choose_offset}`、`DriveOffsetTable::peek`、Task 5〜7
- Produces:
  - `pub const MIN_FREE_BYTES: u64 = 4 << 30`、`pub const POLL_INTERVAL: Duration = Duration::from_secs(1)`
  - `pub type ReaderFactory = Arc<dyn Fn(&Path) -> Arc<dyn DiscReader> + Send + Sync>`（本番は `ParanoiaReader { program: cd-paranoia, device }`）
  - `pub type DevicePath = Arc<dyn Fn() -> Result<PathBuf, DriveError> + Send + Sync>`（本番は `MacDrive::device_path`）
  - `pub type FreeBytes = Arc<dyn Fn(&Path) -> std::io::Result<u64> + Send + Sync>`（本番は `rustix::fs::statvfs` の `f_bavail * f_frsize`）
  - `pub struct ManagerConfig { pub drive: Arc<dyn Drive>, pub device_path: DevicePath, pub reader: ReaderFactory, pub lookup: Arc<dyn RipLookup>, pub table: Option<Arc<DriveOffsetTable>>, pub offsets: Arc<dyn OffsetStore>, pub pipeline: PipelineParts, pub tools: ToolReport, pub free_bytes: FreeBytes }`（`PipelineParts` は Task 7）
  - `DriveView` は Task 7 の `events.rs` のもの。ここでは値を埋めるだけ（`blocked` は自動開始しない理由: 外部コマンドが無い・空き容量が足りない・音楽 CD でない）
  - RipCoreEnv は Task 7 の `PipelineEnv::core_env` で作る
  - `impl RipManager { pub fn new(cfg: ManagerConfig) -> Arc<Self>; pub fn spawn(self: &Arc<Self>, shutdown: CancellationToken) -> JoinHandle<()>; pub async fn tick(&self, now: i64); pub fn drive_view(&self) -> DriveView; pub async fn rerip(&self, from: &DiscId) -> Result<DiscId, ManagerError>; pub fn cancel(&self, id: &DiscId) -> Result<(), ManagerError>; pub async fn eject(&self) -> Result<(), ManagerError>; pub fn busy_disc(&self) -> Option<DiscId>; pub async fn wait_idle(&self) }`（`busy_disc` は吸い出し中か再照合中（Task 10）の盤。計画 5 の送信が `SendError::Busy` に使う）（`tick` は 1 周回。試験は `spawn` を使わず `tick` を直接呼ぶ）
  - `pub enum ManagerError { Busy, NoDisc, DifferentDisc, Blocked(String), NotFound, NotRipping, NotDone, Store(crate::Error), Drive(DriveError) }`（`NotRipping` は吸い出し中でない盤の `cancel`、`NotDone` は Task 10）
  - ホスト名（計画での判断）: `rustix::system::uname().nodename()` から末尾の `.local` を落としたもの

自動開始の規則（`tick`）:

```text
DriveMonitor::poll → DiscOk かつ TOC あり かつ「前の周回で扱った TOC」と違うときだけ判断する（同じ盤で毎秒やり直さない）
  吸い出し中               → 何もしない
  tools.can_rip() が偽     → blocked = 「cd-paranoia / flac が見つかりません（brew install …）」
  find_by_toc が Some（同じ TOC の Done の盤）→ known_disc = その盤（自動では吸わない。失敗・中断・取り消しの盤は数えないので、そういう盤の入れ直しは下の「それ以外」で新しい盤として始まる）
  free_bytes < MIN_FREE_BYTES → blocked = 「Mac の空き容量が足りません（4 GiB 以上必要です。いま <n> GB）」
  それ以外                 → store.create（TOC・ISRC・MCN・型番・ホスト名）→ PowerAssertion を持って rip_disc をタスクで走らせる
                             → Done なら eject_and_poll、それ以外は排出しない
DiscOk で TOC が読めない（DVD など）→ blocked = 「音楽 CD ではありません」
rerip: 今の盤の TOC が from の TOC と同じときだけ、新しい盤として create して走らせる（違えば DifferentDisc、盤が無ければ NoDisc）
offset の表示: learned（FileOffsetStore）→ 表（table.peek）→ 0 を choose_offset で決める（サーバの /api/cd/status と同じ）
状態が変わるたびに LocalEvent::Drive / Disc を流す
```

- [ ] **Step 1: 失敗するテストを書く**（Task 2 の `ScriptedDrive` で TOC と状態を試験から差し替え、`eject_calls()` で排出を数える）

```rust
#[tokio::test] async fn inserted_disc_starts_rip_automatically() { require_flac!(); /* tick → ripping = Some、wait_idle → Done・排出が 1 回 */ }
#[tokio::test]
async fn reinserted_disc_does_not_start_new_rip() {
    // require_flac! は使わない: Done の盤は StagingStore で直に作る（create → update で state = Done）
    let m = manager_with_done_disc_of(&toc());   // 同じ TOC の Done の盤がステージングにある
    m.tick(now()).await;
    let v = m.drive_view();
    assert!(v.ripping.is_none());
    assert!(v.known_disc.is_some());
    assert_eq!(store_disc_count(&m), 1);
}
#[tokio::test] async fn missing_tools_disable_auto_rip() { /* tools に flac 無し → blocked に "brew install flac"、盤は作られない */ }
#[tokio::test]
async fn insufficient_space_refuses_rip() {
    let m = manager_with_free_bytes(1 << 30);
    m.tick(now()).await;
    assert!(m.drive_view().blocked.unwrap().contains("空き容量"));
    assert_eq!(store_disc_count(&m), 0);
}
#[tokio::test]
async fn disc_swapped_mid_rip_marks_failed() {
    // ScriptedDrive の read_toc が 2 回目から別の TOC を返す（検出の後・rip_core の開始時の DiscChanged）
    let id = run_one_rip_with_swapped_disc().await;
    let r = store.load(&id).unwrap();
    assert_eq!(r.state, RipState::Failed);
    assert!(r.verdict.is_none());
    assert_eq!(r.artifacts, 0);                                   // 確定した成果物が無い
    assert_eq!(drive.eject_calls(), 0);
}
#[tokio::test] async fn disc_removed_during_read_marks_failed() { /* FakeReader が読み取りの途中で RipError を返す → Failed、artifacts == 0、eject_calls == 0 */ }
#[tokio::test] async fn reinserted_failed_disc_starts_new_rip() { /* 同じ TOC の Failed の盤だけ → known_disc は None、新しい盤が作られ吸い出しが始まる */ }
#[tokio::test] async fn busy_disc_reports_ripping_disc() { }
#[tokio::test] async fn same_toc_is_judged_once() { /* blocked のまま tick を 3 回 → create は 0 回、Drive イベントは状態が変わったときだけ */ }
#[tokio::test] async fn rerip_creates_new_disc_and_keeps_old() { require_flac!(); }
#[tokio::test] async fn rerip_with_different_disc_is_refused() { }
#[tokio::test] async fn cancel_without_rip_is_not_ripping() { /* Err(ManagerError::NotRipping) */ }
```

- [ ] **Step 2: 落ちることを確かめる** — `cargo test -p spindle-agent --features fake --test rip_manager`
- [ ] **Step 3: 実装する**
- [ ] **Step 4: 通す**（同じコマンド）
- [ ] **Step 5: コミット** — `git -c commit.gpgsign=false commit -m "agent: 盤を入れたらすぐ取り込みを始め、取り込み済みの盤は吸い直さない"`

---

### Task 9: ローカル画面の API と SSE

**Files:**
- Create: `agent/src/ui/rips_api.rs`、`agent/src/ui/events.rs`
- Modify: `agent/src/ui/mod.rs`（`UiState` に `store: Arc<StagingStore>`・`rips: Option<Arc<RipManager>>`・`events: EventBus`・`musicbrainz: Option<Arc<MusicBrainzClient>>`・`coverart: Option<Arc<CoverArtClient>>`（Cover Art Archive の既定の URL・`agent_user_agent`）・`tools: ToolReport`・`settings: Arc<RipSettingsStore>`。ルートを足す。`run_ui` で `StagingStore::recover` → マネージャの `spawn`）、`agent/src/main.rs`（`Command::Ui`: macOS は `MacDrive` / `ParanoiaReader` / `HttpLookup`（Task 3 の既定の URL・`agent_user_agent`）/ `MusicBrainzClient::new(DEFAULT_MUSICBRAINZ_URL, &agent_user_agent(..), Duration::from_secs(1))`（規約の 1 req/s）/ `FileOffsetStore` / `DriveOffsetTable`（`<state_dir>/cd/DriveOffsets.bin`。D-122）で `RipManager` を作る。macOS 以外は `rips: None`）
- Modify: `agent/tests/ui.rs`（`UiState` の欄が増え `run_ui` の引数が変わるので `env_with` の構造体リテラルだけを直す。試験そのものは変えない）、`agent/Cargo.toml`（SSE のストリームの変換に `tokio-stream`（`sync` の機能）か `futures-util`）
- Test: `agent/tests/ui_rips.rs`（`agent/tests/ui.rs` の `env()` / `cookie()` / `post()` の補助を同じ形で使う）

**Interfaces:**
- Produces（すべて `guard::guard` の内側。変更は CSRF を通ったものだけ）:

```text
GET  /api/local/status            既存の欄 + drive: DriveView | null（rips: None なら null）
                                  + cd_tools: { cd_paranoia: ToolView, flac: ToolView }（ToolView = { found, hint, problem }）
                                  + rip_settings: { flac_compression, retry_on_mismatch, fetched_at }
                                  + cd_unavailable: string | null（「CD 取り込みは Mac だけで使えます」など）
GET  /api/local/events            SSE。event 名は LocalEvent の type（drive / disc / progress）、data は JSON。15 秒ごとに keep-alive
GET  /api/local/discs             { discs: DiscSummary[], broken: { dir, reason }[] }（取り込み中 → 新しい順）
GET  /api/local/discs/{id}        DiscDetail = { summary, tracks: TocTrackInfo[], ids: DiscIds, draft: DraftFile,
                                    verdict: VerdictSummary | null, report: { read_offset, offset_source, attempts,
                                    repaired_words, lookup_failures, drive } | null, progress: RipProgress | null }
PUT  /api/local/discs/{id}/draft  { metadata: DiscMetadata, base?: DiscMetadata, typed: TypedIds } → 200 DraftFile（rev+1）。
                                  metadata.validate(&toc) が通らなければ 400 bad_request（文はその誤り）
GET  /api/local/cd/cover/{release_id} → 200 画像（サーバの cd::cover と同じ写像: MBID でなければ 400 bad_request、
                                  無ければ 404 not_found、上流（Cover Art Archive）の失敗は 502 lookup_failed、クライアントが無ければ 503 coverart_unavailable。
                                  MBID の検査は spindle_cd::musicbrainz::is_mbid）
POST /api/local/cd/lookup         body は LookupBody → 200 LookupResponse。502 lookup_failed（error_chain の文）、
                                  503 musicbrainz_unavailable（サーバの /api/cd/lookup と同じ写像。lookupapi を共有）
POST /api/local/discs/{id}/rerip  → 202 { id }。409 busy / no_disc / different_disc / blocked
POST /api/local/discs/{id}/cancel → 202。409 not_ripping（ManagerError::NotRipping）
POST /api/local/drive/eject       → 200。409 busy（吸い出し中）
```

  - `DiscId` の欄はパスから `DiscId::parse` し、読めなければ 404

- [ ] **Step 1: 失敗するテストを書く** — `discs_api_requires_session`（Cookie 無しの GET /api/local/discs・/events は 401）、`draft_put_requires_csrf`（`Origin` 違いは 403）、`draft_put_validates_against_toc`（トラック数が違う metadata は 400）、`draft_put_bumps_rev_and_keeps_disc_json`（disc.json の updated_at は変わらない）、`lookup_failure_maps_to_502_lookup_failed`（MB の URL を閉じたポートにする）、`events_stream_emits_disc_updates`（`EventBus::send(Disc)` → SSE の本文に `event: disc`）、`status_reports_missing_tools_with_hints`（cd_tools.flac.hint == "brew install flac"）、`status_without_rip_manager_reports_unavailable`、`cover_rejects_non_mbid_with_400`（`/api/local/cd/cover/not-an-mbid` は 400 bad_request）、`cover_upstream_failure_is_502`（Cover Art Archive の URL を閉じたポートにする）、`cancel_without_rip_is_409_not_ripping`
- [ ] **Step 2: 落ちることを確かめる** — `cargo test -p spindle-agent --features fake --test ui_rips`
- [ ] **Step 3: 実装する**
- [ ] **Step 4: 通す** — 同じコマンドと既存の `--test ui`（`env_with` を直したうえで、試験は全部 PASS）
- [ ] **Step 5: コミット** — `git -c commit.gpgsign=false commit -m "agent: ローカル画面に盤・下書き・照会・SSE の API を足す"`

---

### Task 10: ディスクなしの再照合

設計 §2「ディスクなしの再照合」を入れる（計画での判断: `rip_core` を、ドライブの代わりに保存済みの FLAC をデコードした PCM を読む部品で回せば、照合・CTDB 修復を同じコードで通せるので、この版に収まる）。

**Files:**
- Create: `agent/src/rips/recheck.rs`
- Modify: `agent/src/rips/mod.rs`（`pub mod recheck;`）、`agent/src/ui/rips_api.rs`（`POST /api/local/discs/{id}/recheck`。`Busy` → 409 busy、`NotDone` → 409 not_done）、`agent/src/rips/manager.rs`（`RipManager::recheck`。吸い出しと同じ「同時に 1 つ」の枠を取り、取られていれば `Busy`。`busy_disc` は再照合中の盤も返す）
- Test: `agent/tests/rip_recheck.rs`、`agent/tests/ui_rips.rs`（再照合の 409 の写像）

**Interfaces:**
- Produces:
  - `pub struct OfflineDrive { pub toc: Toc, pub model: Option<String> }`、`impl Drive`（`status` = `DiscOk`、`read_toc` = 保存した TOC、`read_ids` = 空、`eject` = Ok、`model` = 保存した型番）
  - `pub struct StagedPcmReader { pub flac: PathBuf, pub files: Vec<PathBuf> }`、`impl DiscReader`（各 FLAC を `flac -d --force-raw-format --endian=little --sign=signed -o <tmp> -- <file>` でデコードし、順に `out` へ連結。タイムアウト `ENCODE_TIMEOUT`。`TrackRead` は全部 0）
  - `pub fn merge_recheck(original: &RipReport, fresh: RipReport) -> RipReport`（元の記録から `drive`・`device`・`read_offset`・`offset_source`・`started_at`・`attempts`・`attempt_slips`・`reads`・`encoder`・`origin` を残し（`encoder` は、音声を作り直したときは実際の encoder、hard link のときは元の encoder。作り直しの判断は `recheck` が行い、merge の後で差し替える）、`crcs`・`ctdb`・`accuraterip`・`lookup_failures`・`finished_at` を新しい方に、`repaired_words` は新しい方が Some ならそれ、無ければ元のもの。新しい方の `offset_source` が `Detected` なら `read_offset` = 元の `read_offset` + 新しい方の `read_offset`、`offset_source = Detected`）
  - `pub enum RecheckOutcome { Unchanged(VerdictSummary), Updated(VerdictSummary), Repaired { verdict: VerdictSummary, rip_id: String } }`（オフセットを検出して PCM を動かした場合も `Repaired`）
  - `pub enum RecheckStep { AfterFirstFlac, Commit(CommitStep) }`（障害注入）
  - `pub async fn recheck(env: &PipelineEnv, lookup: Arc<dyn RipLookup>, id: &DiscId, token: CancellationToken) -> Result<RecheckOutcome, PipelineError>`（本番。`recheck_with(.., &|_| false)` を呼ぶ）、`pub async fn recheck_with(env: &PipelineEnv, lookup: Arc<dyn RipLookup>, id: &DiscId, token: CancellationToken, fault: &dyn Fn(RecheckStep) -> bool) -> Result<RecheckOutcome, PipelineError>`（Done でなければ `PipelineError::NotDone`）
  - `impl RipManager { pub async fn recheck(&self, id: &DiscId) -> Result<RecheckOutcome, ManagerError> }`（`PipelineError::NotDone` → `ManagerError::NotDone`）

手順:

```text
Done の盤だけ（それ以外は NotDone → 409 not_done）。RipCoreEnv は env.core_env で作ってから下の欄を差し替える（device・tmp_dir・encoder_label もそこで入る）。RipCoreEnv { reader: StagedPcmReader, drive: OfflineDrive, lookup, offsets: 何もしない OffsetStore（下の理由で読み書きされない。学習値を書き換えない）,
  drive_offset: DriveOffset::Samples(0)（オフセットは適用済み。Manual なので学習も表の参照もしない）, retries: 0 } で rip_core
（RipManager::recheck は枠を取る前に吸い出しと同じ空き容量を確かめる。MIN_FREE_BYTES 未満なら Blocked → 409 blocked）
音声が変わらず、今の記録に結果がある手法の照会が今回は失敗した（結果が None・lookup_failures に載った）: 確定しない。
  PipelineError::LookupFailed → 502 lookup_failed（「照会に失敗したため照合し直せませんでした。回線を確かめてもう一度押してください」）。今の世代のまま
どちらの結果も Task 5 の世代の切り替えで反映する（ファイルを 1 本ずつ入れ替えない）:
修復なし・オフセット検出なし: begin_generation → a<N>/ の FLAC を a<N+1>/ へ hard link、merge_recheck した report で rip.log / disc.cue / disc.toc /
  spindle-inbox.json を a<N+1>/ に書く → commit_generation（verdict だけ変わる。rip_id・tracks は同じ）→ Updated（結論が同じなら Unchanged）
修復あり（fresh.repaired_words が Some）または オフセット検出（fresh.offset_source == Detected。rip_core は Samples(0) でも残差を探して PCM を
  動かすので、元の FLAC は照合した音声ではない）: begin_generation → 返った PCM で assemble_generation（a<N+1>/ に FLAC・同梱ファイル・
  サイドカー。最初の FLAC を置いた直後が RecheckStep::AfterFirstFlac）→ commit_generation（tracks を作り直し、rip_id を振り直す: 中身が変わったため）→ Repaired。
  a<N>/ は残す（消さない。Library に入るまで残す）
```

- [ ] **Step 1: 失敗するテストを書く**

```rust
#[tokio::test]
async fn recheck_after_lookup_failure_becomes_ok() {
    require_flac!();
    let (env, id) = done_disc_with(FakeLookup::failing());        // 吸い出し時は CTDB・AR とも 503 → Unverified
    let before = env.store.load(&id).unwrap();
    let out = recheck(&env, Arc::new(FakeLookup::verifying(&truth())), &id, CancellationToken::new()).await.unwrap();
    assert!(matches!(out, RecheckOutcome::Updated(ref v) if v.verdict == DiscVerdict::Ok));
    let after = env.store.load(&id).unwrap();
    assert_eq!(after.rip_id, before.rip_id);                     // 中身は同じ
    assert_eq!(after.tracks, before.tracks);
}
#[tokio::test] async fn recheck_needs_no_drive() { /* RipManager::recheck を ScriptedDrive（NoDisc）のマネージャで呼んで動く */ }
#[tokio::test] async fn recheck_detected_offset_reencodes() { require_flac!(); /* delayed(truth, d) を照会失敗で吸った盤 → 照合できる照会で再照合 → Repaired、artifacts が 2 に、rip_id が変わる、report.read_offset が元 + d・offset_source Detected、verdict Ok */ }
#[tokio::test] async fn recheck_repair_switches_generation() { require_flac!(); /* 1 サンプル壊した FLAC + 修復できる syndromes → Repaired、artifacts が 2 に、a1/01.flac は元のまま残る、rip_id が変わる */ }
#[tokio::test] async fn recheck_crash_at_each_step_recovers() { require_flac!(); /* recheck_with で RecheckStep::AfterFirstFlac と Commit(CommitStep) の各点で止める → recover → 止めた点が確定前なら artifacts == 1 で a1 が完全・rip_id 不変、確定後なら artifacts == 2 で a2 が完全。どちらも FLAC が欠けた・新旧が混ざった世代を指さない */ }
#[test] fn merge_recheck_keeps_read_facts() { }
#[tokio::test] async fn recheck_refused_while_ripping() { /* 吸い出し中に RipManager::recheck → Err(ManagerError::Busy)（HTTP の写像はこの Task で agent/tests/ui_rips.rs に recheck_busy_is_409 と recheck_not_done_is_409 を足して見る） */ }
#[tokio::test] async fn recheck_of_not_done_disc_is_not_done() { }
```

- [ ] **Step 2: 落ちることを確かめる** — `cargo test -p spindle-agent --features fake --test rip_recheck`
- [ ] **Step 3: 実装する**
- [ ] **Step 4: 通す**（同じコマンド）
- [ ] **Step 5: コミット** — `git -c commit.gpgsign=false commit -m "agent: 盤を抜いた後でも保存した取り込みを照合し直し、必要なら CTDB で直す"`

---

### Task 11: 画面の純粋なロジック（Web）

**Files:**
- Modify: `web/src/hooks/useCdLookup.ts`（`useCdLookup(endpoint = '/api/cd/lookup')`。PC 版の呼び出しは引数なしのまま）、`web/src/components/CdCandidates.tsx`（`coverBase?: string`、既定 `/api/cd/cover`。画像の URL は `${coverBase}/${releaseId}`。PC 版は変わらない）
- Modify: `web/src/local/api.ts`（Task 9 の型と呼び出し: `getDiscs`・`getDisc`・`putDraft`・`rerip`・`cancelRip`・`eject`・`recheck`、`LocalStatus` に drive / cd_tools / rip_settings / cd_unavailable）
- Create: `web/src/local/lib/discs.ts`・`discs.test.ts`、`web/src/local/lib/draft.ts`・`draft.test.ts`
- Modify: `web/src/lib/inbox.ts`（`applyTracklist` の行の突き合わせと警告の組み立てを共有の `export function matchTracklistRows(rows: Map<number, number[]>, parsed: ParsedTrack[], label: string): { assign: Array<[number, ParsedTrack]>; warnings: string[] }` に切り出し、`applyTracklist` はそれを呼ぶ。警告の文はここ 1 か所）、`web/src/lib/inbox.test.ts`（既存の試験が変わらず通ること）

**Interfaces:**
- Produces:
  - `discs.ts`: `export type DiscVerdict = 'ok' | 'partial_mismatch' | 'not_in_db' | 'unverified'`、`export function verdictHeadline(v: DiscVerdict): { text: string; tone: 'ok' | 'warn' | 'bad' }`（文言は Global Constraints の固定の文）、`export function verdictMark(v: DiscVerdict | null): string`（一覧の印: `照合 OK` / `一部不一致` / `DB に無い` / `未照合`。null は空）、`export function discSections(discs: DiscSummary[]): { ripping: DiscSummary[]; unsent: DiscSummary[]; failed: DiscSummary[] }`（計画 5 で「送信済み」を足す）、`export function ripProgressText(p: RipProgress, tracks: number): string`（既存の `ripStatusLabel` を使う）、`export function lookupFailureNote(kinds: string[]): string | null`（例「CTDB に届きませんでした。回線のよいところで「照合し直す」を押してください」）
  - `export const EDGE_NOTE = '照合が及ぶのは各トラックの先頭・末尾の端を除く範囲です（AccurateRip / CTDB の仕組み）'`
  - `draft.ts`: `export function discDraftFromMetadata(m: DiscMetadata, toc: TocTrackInfo[]): DiscDraft`、`export function metadataFromDiscDraft(d: DiscDraft): DiscMetadata`（`finalizeDraft` は使わない。前後の空白を落とし、任意の欄（date・label・catalog_number・barcode・category）の `''` を null にするだけで、曲名・アーティストの空はそのまま `''` に保つ。仮の曲名やアーティストの補いは描くときに `with_placeholder_titles` / `track_artist` が行う）、`export function changedFields(base: DiscMetadata, d: DiscMetadata): Set<string>`（キーは `album`・`album_artist`・`date`・`label`・`catalog_number`・`barcode`・`disc_no`・`category`・`tracks.<i>.title`・`tracks.<i>.artist`）、`export function applyTracklistToDisc(d: DiscDraft, parsed: ParsedTrack[]): { draft: DiscDraft; warnings: string[] }`（`matchTracklistRows` を呼ぶ。警告の文を写さない）、`export type CopyTarget = { field: 'album_artist' | 'album' } | { field: 'title' | 'artist'; index: number }`、`export function copyNotation(d: DiscDraft, t: CopyTarget, value: string): DiscDraft`、`export function categoriesFromCatalog(albums: CatalogAlbum[]): string[]`（重複なし・昇順）

- [ ] **Step 1: 失敗するテストを書く** — `verdictHeadline('ok').text === '✓ 照合 OK — 返却して大丈夫です'`、`verdictHeadline('unverified').text === '未照合（通信に失敗）'` と tone が `ok` でない、`discSections` が Reading / Encoding を ripping に、Done を unsent に、Failed / Interrupted / Cancelled を failed に分ける、`changedFields` が曲名 1 つの変更で `tracks.1.title` だけ、`applyTracklistToDisc` が行数違いで既存と同じ警告、`copyNotation` が `{ field: 'artist', index: 2 }` で 3 曲目だけを変える、`metadataFromDiscDraft` が空の曲名を `''` のまま返す（`Track 01` にしない）・空のアーティストをアルバムアーティストで埋めない
- [ ] **Step 2: 落ちることを確かめる** — `cd web && npx vitest run src/local/lib`
- [ ] **Step 3: 実装する**
- [ ] **Step 4: 通す** — `cd web && npx vitest run && npm run lint`
- [ ] **Step 5: コミット** — `git -c commit.gpgsign=false commit -m "web: Mac の取り込み画面の結論・一覧・下書きのロジック"`

---

### Task 12: 3 列の作業台の左と真ん中（Web）

**Files:**
- Create: `web/src/local/useLocalEvents.ts`、`web/src/local/useDiscs.ts`、`web/src/local/DiscList.tsx`、`web/src/local/DiscDetail.tsx`、`web/src/local/DraftForm.tsx`
- Modify: `web/src/local/App.tsx`（帯に「ドライブ: <型番>」と、吸い出し中なら要約。左に `DiscList`、真ん中に `DiscDetail`。外部コマンドが無いときの案内）、`web/src/local/CatalogView.tsx`（`search?: { text: string; seq: number }` で外から検索語を入れて開く、`copyTarget?: CopyTarget | null` と `onCopy?: (value: string) => void` で「表記を写す」）、`web/src/local/AlbumDetail.tsx`（トラックの行に「表記を写す」）、`web/src/local/local.css`

**画面の振る舞い**（設計「画面」に揃え、決めていなかった場面は計画で決める）:

- 左「取り込んだ盤」: 先頭に取り込み中（● と `ripProgressText`）、次に「未送信」、次に「うまく取り込めなかった盤」（Failed / Interrupted / Cancelled。理由と「取り込み直す」）。盤ごとに `verdictMark` と容量（`bytes`）。読めない盤のディレクトリは末尾に名前と理由だけ出す
- 真ん中: 選んだ盤。上に照合の結論（`verdictHeadline`、`EDGE_NOTE` を小さく、`lookupFailureNote` があれば「照合し直す」）、トラックごとの照合（番号・長さ・CTDB / AccurateRip の一致と信頼度・ok）、その下に候補（`CdCandidates` を `coverBase="/api/local/cd/cover"` で。`useCdLookup('/api/local/cd/lookup')`。盤から読んだ ISRC / MCN と、品番・JAN の欄（サーバの CD 画面と同じ D-94 の扱い））、下書きのフォーム。ほかの盤を開いている間も、取り込み中の盤の進み具合を上に小さく出す
- 盤を初めて開いたとき、下書きが空なら一度だけ自動で照会する（サーバの CD 画面と同じ）。候補を選ぶと `base` と `metadata` を候補で置き換える（直した欄があれば「直した内容を候補で置き換えますか」と確かめる）
- `DraftForm`: アルバムの欄（アルバムアーティスト・アルバム・日付・レーベル・品番・JAN・ディスク番号 / 枚数・category（`categoriesFromCatalog`））と曲の表（番号・長さ・タイトル・アーティスト。空はアルバムアーティスト）。行の選択・ダブルクリック / Enter / F2 で編集・Esc で取り消しは `InboxAlbumProps` と同じ操作（`editSession` を使う）。`changedFields` の欄は色を変える。「トラックリストを貼り付け」（`parseTracklist` → `applyTracklistToDisc`、警告を出す）。各欄の 🔍 で右のライブラリをその値で検索した状態で開き、`copyTarget` を渡す（「表記を写す」は album 系の欄ならアルバムの値、曲の欄なら選んだ曲の値を写す）。入力をやめて 1 秒で `putDraft`（「保存しました」を小さく出す。失敗は欄の上に赤で）
- SSE（`useLocalEvents`）で drive / disc / progress を受けて一覧と詳細を更新する。`EventSource` は 401 を見せないので、`onerror` で `apiFetch('/api/local/status')` を 1 回呼び（401 なら既存の `onUnauthorized` が知らせる）、3 秒後に繋ぎ直す
- ドライブ無し・音楽 CD でない・外部コマンド無し・空き容量不足は帯の下に `DriveView.blocked` / `cd_unavailable` の文を 1 行（外部コマンドは `brew install …` をコードの体裁で）。目録の閲覧はどの場合も使える

- [ ] **Step 1: 純粋でない部分は vitest で見ない（Task 11 で見た）。`npm run build` が通る形で書く**
- [ ] **Step 2: 実装する**
- [ ] **Step 3: 通す** — `cd web && npx vitest run && npm run lint && npm run build`
- [ ] **Step 4: 実機で確かめる（macOS・手動）** — `cargo run -p spindle-agent -- ui` → 盤を入れて読み取りが自動で始まる・候補を選ぶ・曲名を直すと色が変わり保存される・🔍 → 「表記を写す」・終わると結論と排出。結果を PR の説明に書く
- [ ] **Step 5: コミット** — `git -c commit.gpgsign=false commit -m "web: Mac の取り込み画面（取り込んだ盤・結論・下書き）"`

---

### Task 13: 仕様と判断の記録へ移す

**Files:**
- Create: `docs/decisions/D-123.md`
- Modify: `docs/decisions/README.md`（一覧に D-123）、`docs/spec/07-pipeline/11-device-delivery.md`（「ローカル画面」に Mac での取り込み: ステージングの形・状態・自動開始の規則・結論の規則・再照合・外部コマンド・スリープ・API）、`docs/spec/07-pipeline/02-cd-rip.md`（Mac の取り込みは同じ中核を通すことと §7.11 への参照）、`docs/spec/09-http-api.md`（`GET /api/agent/rip-settings`）、`docs/spec/15-rust-modules.md`（`spindle-cd` の `encode` / `flacinfo` / `sidecar` / `lookupapi` / `endpoints` / `verdict` / `fake`、agent の `rips/` / `tools` / `sleep`）、`agent/README.md`（依存ツール `brew install libcdio-paranoia flac`・`spindle-agent ui` での取り込みの流れ・環境変数）、`docs/development/README.md`（置いてあるものの表から消す行があれば）
- Delete: `docs/development/2026-12-08-mac-rip-local.md`（設計書は計画 5・6 が済むまで残す）

D-123 の要点: Mac の取り込みは `rip_core` と共有のエンコードを通す（品質の同等性）／ステージングはファイルが正（形・状態・`rip_id` は中身と結びつけ振り直す）／FLAC はタグなし（理由）／取り込み済みの盤は自動で吸い直さず、取り込み直しは新しい盤／結論の 4 区分の規則と「照会の失敗」の記録（rip.log は変えない）／ステージングの同梱ファイルの名前は固定（rip.log / disc.cue / disc.toc。公開の名前は送信時に companion_names で描き直す）／再照合でオフセットを検出したら修復と同じく作り直し rip_id を振り直す／disc.json の更新は盤ごとの鍵の中の update だけ／学習オフセットは Mac の state（D-120 の 4 に従い読めなければ止める）／空き容量 4 GiB／成果物の世代 `a<N>/` と disc.json の 1 回の書き込みでの切り替え（途中で止まっても新旧が混ざらない。recover の規則）／ディスクなしの再照合（`OfflineDrive` + 保存 PCM で `rip_core`、反映は世代の切り替え）／却下: Mac 用に判定を書き直す・`caffeinate` の起動・取り込み直しで上書き。

- [ ] **Step 1: 書く**（利用者に見える操作の変化は `agent/README.md` に）
- [ ] **Step 2: 確かめる** — 文書内のリンク（`D-123.md`・§ の参照）が実在するファイルを指すこと（`grep -o '([^)]*\.md)' …` で目で追う）
- [ ] **Step 3: コミット** — `git -c commit.gpgsign=false commit -m "D-123: Mac での CD 取り込みを仕様と判断の記録へ移す"`
