# 15. Rust モジュール構成

```
src/
├── main.rs
├── config.rs            config.toml の読み込みと検証（D-34）
├── logging.rs           tracing の初期化
├── db/
│   ├── mod.rs           コネクション管理（write 単一 / read プール）
│   ├── migrations.rs    リポジトリ直下 db/migrations/*.sql の埋め込みと適用
│   ├── tracks.rs        一覧（キーセット）・検索・selection 解決・アルバム一覧（D-39）
│   ├── archive.rs       archived_files 台帳（退避・復元・GC の根拠）
│   ├── categories.rs    統制語彙（canonical key で一意）
│   ├── inbox.rs         inbox_items / inbox_files（承認キューの状態機械。D-68）
│   ├── subscriptions.rs playlist_subscriptions（再生リストの購読。追記先の CAS 束ねと同期の latch。D-78）
│   ├── devices.rs       端末の表（§6）: マニフェストの入力の読み取りと全端末のスナップショット、計画の確定・終端、
│   │                    キャッシュの全置換、pair コードとトークン、source_hash の投入（§7.11、D-95 / D-99）
│   ├── stages.rs        Inbox の承認済みの件の段（配置 → RG → 系統 → 端末。§12.6）
│   ├── downloads.rs     ダウンロードの行（fstat の照合用）と download ジョブの一覧（§7.13）
│   ├── playlists.rs  jobs.rs  history.rs
├── domain/
│   ├── identity.rs      inode / audio_md5 による同一性解決
│   ├── filter.rs        一覧のフィルタ（JSON）/ ソート / カーソルの検証
│   ├── selection.rs     selection の 2 形、preview のスナップショット store（D-33）
│   ├── pathgen.rs       テンプレート展開・正規化・衝突回避
│   ├── tags.rs          lofty ラッパ、正規化、多値処理、Derived への書き出し（Opus の VorbisComments / MP4 の ilst + フリーフォーム）
│   ├── replaygain.rs    ebur128、フォーマット別変換
│   ├── download.rs      ダウンロードの純粋関数（形式・ビットレートの許可リスト・コピー / 変換の判定・見込みサイズ・zip の中の名前。§7.13、D-118）
│   ├── device.rs        端末への配信の純粋関数（選曲・送る元・パスの検査と衝突・desired / hold / remove・トークン・
│   │                    差分・plan_token・曲ごとの状態・見積もり。§7.11、D-95）
│   └── category.rs      統制語彙、GENRE 写像
├── edit/
│   ├── mod.rs           編集バッチの coordinator（記録・DB 先行更新・反映・overlay 解消・
│   │                    キャンセル・起動時リカバリ。D-24 / D-41）
│   ├── rename.rs        一括リネームの計画・記録・2 phase 反映・album の追随（D-43）
│   ├── normalize.rs     ロスレス → FLAC 正規化の計画・記録・反映・Archive 退避（D-46）
│   ├── md5fill.rs       FLAC の MD5 補填（md5 op。D-59）
│   ├── picture.rs       埋め込み画像の差し替え（`PICTURE` の tags op。画像の読み出し・退避。D-60）
│   └── revert.rs        巻き戻し（対象集合・現在値の比較・逆バッチの記録。D-44）
├── media/
│   ├── fingerprint.rs   STREAMINFO MD5 / デコード PCM MD5 / パケット列ハッシュ
│   ├── decode.rs        symphonia / ffmpeg フォールバック
│   ├── hires.rs         偽ハイレゾ検出の解析（PcmSink: FFT の累積とサンプル OR → 計測値（cutoff / cliff / 実効ビット）→ 判定。§7.10、D-71）
│   ├── encode.rs        flac（ffmpeg デコード → flac -8）/ opus（ffmpeg デコード → opusenc）/ aac（ffmpeg 1 パス。RG 焼き込み・48 kHz 上限）
│   ├── export.rs        ダウンロードの変換（ffmpeg 1 パス。基本タグを引き継ぎ RG 系を落とす。§7.13）
│   └── artwork.rs       同梱 / 埋め込み画像の選択、判別、ハッシュアドレスのキャッシュ（P1-3）
├── cd/                  CD 取り込みのうち本体（DB・Inbox・ジョブ）に依存する部分。共通部分は `spindle-cd`（下記）にあり、
│   │                    既存の `spindle::cd::…` のパスはここで再公開する（D-120）
│   ├── mod.rs           `spindle-cd` の再公開
│   ├── rip.rs           吸い出しのつなぎ込み: DbOffsetStore（学習したオフセットを DB の `drive_offsets` に置く OffsetStore）と
│   │                    rip_disc（メタデータの検証 → `spindle-cd` の rip_core → place_disc → 進捗）
│   └── place.rs         配置（分割 MD5 → flac → pathgen::plan → library 排他 → tmp + RENAME_NOREPLACE →
│                        1 トランザクション登録 → rg / transcode。MD5 で冪等。D-67）
├── import/
│   ├── scanner.rs
│   ├── placement.rs     CD / Inbox 共通の配置（tmp + RENAME_NOREPLACE、album の解決と登録トランザクションでの
│   │                    リリースキー再検証、行の登録 / 採用。D-67 / D-68）
│   ├── inbox.rs         Inbox の走査（取り込み = ディレクトリ）、タグからの下書き、承認の検証、承認済みの配置
│   │                    （補正をタグに書いて pathgen::plan の宛先へ。source_type = download。D-68）
│   ├── upload/          ブラウザからのアップロード（§7.12、D-116）: manifest.rs（upload.json とアップロードごとの鍵）、
│   │                    receive.rs（チャンク・実体合わせ）、budget.rs、unpack.rs（zip の世代展開）、group.rs（件への分け方。
│   │                    純粋）、view.rs（③ の表示・状態・読み取りの覚え）、publish.rs（凍結と段階的な公開）、reconcile.rs（照合）
│   ├── macrip/          Mac から送る盤の受け口（§7.11、D-124 / D-125）: receipt.rs（受信記録 rip.json と rip_id ごとの鍵）、
│   │                    begin.rs（マニフェストの検証と再送の状態機械。純粋）、receive.rs（begin・チャンク・触れたときの復旧）、
│   │                    verify.rs（sha256 と全デコードの照合）、verifier.rs（照合係。要求の外で 1 つずつ）、publish.rs（タグ・
│   │                    サイドカーを組み立てて CD/… へ 1 回の rename）、status.rs（状態の問い合わせと却下の記録）、draft.rs
│   │                    （Mac の下書きの重ねと版つきの更新）、library_audio.rs（Mac の後始末のための Library の実ファイルの
│   │                    音声の確認。判定は純粋。D-126）
│   └── ytmusic/         metadata.rs（メタデータプラグインのプロトコル v1 と呼び出し。D-69）、
│                        downloader.rs（yt-dlp の dump / download、remux、タグ、Archive、Inbox への配置と
│                        spindle-inbox.json。D-70）、sidecar.rs（spindle-inbox.json の読み書き。Inbox と共有）、
│                        playlist.rs（再生リストの列挙の解釈と番号揃えの計画。純粋。D-78）
├── device/              端末への配信の実行側（§7.11。判定は domain::device、キャッシュは db::devices）
│   ├── remote.rs        DeviceFs（端末の root 配下の操作。試験は偽の端末 FS）
│   ├── adb.rs           adb による DeviceFs（shell v2 だけ、引数配列。ボリュームの探索）
│   ├── quote.rs         端末側のシェルへ渡すパスの検査と単引用符クォート（1 か所だけ）
│   ├── ondevice.rs  journal.rs  store.rs
│   │                    端末側の正本（manifest.json）・ジャーナル（NDJSON）・耐久化の順序
│   ├── recover.rs       接続のたびの回復（DB は見ない）
│   ├── plan.rs          確定した計画と、開始済みの計画の再開（実行する部分集合）
│   ├── sync.rs          計画の実行（削除 → パス変更のバッチ → 更新 → 追加 → プレイリスト）
│   ├── verify.rs        内容の検証（全曲の sha256sum）
│   ├── track.rs  runtime.rs
│   │                    `adb track-devices` の解析と常駐監視、端末ごとのロック・空き容量（D-98）
│   ├── credential.rs    エージェントのワンタイムコードとトークン（`<selector>.<secret>`。D-99）
│   └── report.rs        エージェントの報告の検証と正準ダイジェスト（D-99）
├── jobs/
│   ├── queue.rs  worker.rs  recovery.rs  scheduler.rs（backup / gc の周期投入。inbox は handlers/inbox.rs、
│   │                        購読の dispatcher は handlers/playlist_sync.rs）
│   └── handlers/        種別ごと（playlist_sync.rs = 購読の同期: 列挙 → 追記先 → 揃え → 投入。D-78。
│                        device.rs = device_scan / device_sync / device_verify、source_hash.rs。§7.11。
│                        upload.rs = zip の展開 / Inbox への公開。§7.12。download.rs = 選んだ曲の zip と置き場。§7.13）
├── gc/
│   ├── mod.rs           物理削除の唯一の経路。plan（判定・dry-run）と execute_*（A〜H の 8 区分。D-56 / D-90 / D-116 / D-124）
│   ├── upload.rs        区分 G: アップロードのステージング（§7.12、D-116）
│   └── macrip.rs        区分 H: Mac から送る盤の受信記録（§7.11、D-124）
├── playlist/
│   ├── dsl.rs           pest 文法 → AST
│   ├── compile.rs       AST → パラメータ化 SQL
│   ├── fb2k.rs          AST → foobar クエリ + ソートパターン
│   └── export.rs        m3u8 / pls / パスマッピング
├── api/
│   ├── mod.rs  tracks.rs  albums.rs  categories.rs  selection.rs  batch.rs  rename.rs  normalize.rs
│   │   history.rs  stream.rs  cd.rs  inbox.rs  events.rs  ytmusic.rs  subscriptions.rs  upload.rs
│   │   downloads.rs（§7.13）
│   ├── auth.rs          argon2id / セッション Cookie / CSRF / trusted_cidrs のミドルウェア
│   ├── devices.rs       端末 API（UI 向け。`/api/devices*`）
│   ├── agent.rs         エージェント API（`/api/agent/*`）と Bearer のミドルウェア（auth::guard の外。D-99）
│   ├── agent_rips.rs    Mac の取り込みの受け口 `/api/agent/rips/*` と `/api/agent/library/audio`（§7.11、D-124 / D-126）
│   ├── state.rs  error.rs   AppState、`{ "error": code }` 応答
└── web/                 SPA を rust-embed で同梱

agent-proto/             ワークスペースのクレート。本体とエージェントが共有する `/api/agent/*` のワイヤ型
                         （serde だけに依存する。D-99）
agent/                   ワークスペースのクレート `spindle-agent`（Mac の CLI。§7.11、D-100 / D-101）。本体には依存しない
├── src/main.rs          CLI（pair / sync / status / resolve / abandon）
├── src/sync.rs          各コマンドの段取り（state のディレクトリの lock を取り、state.json を読んでエンジンを呼ぶ）
├── src/pair.rs          pair と冪等な初期化（`.spindle-device`、「spindle」フォルダ）
├── src/adopt.rs         `pair --adopt`（DB 全損後の引き継ぎ）と、途中で落ちたときの続き（D-104）
├── src/state.rs  ctx.rs state.json（エージェントの実状態の正本）と耐久化
├── src/rips/            Mac での CD 取り込み（§7.11、D-123）
│   ├── store.rs         ステージング（`<state_dir>/rips/<id>/`）。disc.json・draft.json・成果物の世代 `a<N>/`・`tmp/`。確定は 1 回の耐久書き込み、盤ごとの鍵
│   ├── pipeline.rs      1 枚の取り込み（`rip_core` → エンコード → 世代の確定）と同梱ファイル・サイドカーの書き出し
│   ├── manager.rs       ドライブの見張り（1 秒）と自動開始・取り込み直し・取り消し・排出・再照合の入口。空き容量・外部コマンドの判断
│   ├── recheck.rs       ディスクなしの再照合（`OfflineDrive` + 保存 PCM を `rip_core` へ。反映は世代の切り替え）
│   ├── offsets.rs       学習オフセットの置き場（`cd/offsets.json`。`OffsetStore` の Mac 版）
│   ├── settings.rs      サーバから写した吸い出しの設定と削除待ちの保持期間（`cd/rip-settings.json`）
│   ├── trash.rs         削除待ちの置き場（`<state_dir>/trash/<id>-<epoch>/`）。移す（rename）・一覧・戻す・保持期間を過ぎた掃除（D-126）
│   └── events.rs        ローカル画面へ流す出来事（`LocalEvent`: drive / disc / draft_saved / progress / send / send_changed / trash_changed。broadcast）
├── src/send/            Mac の取り込みの送信（§7.11、D-124 / D-125）: state.rs（`disc.json` の `send` と状態の反映の規則。純粋）、
│                        manifest.rs（送信のマニフェストと公開の要求）、queue.rs（1 枚ずつの待ち行列・盤ごとの通信の鍵）、
│                        status.rs（状態の問い合わせと下書きの送り直し）、cleanup.rs（Library に揃った盤の確認と削除待ちへの
│                        移し・「Mac からも消す」。D-126）
├── src/ui/              ローカル画面の axum（D-121）: mod.rs（ルート・入口・Cookie）、guard.rs、api.rs（ライブラリ）、
│                        rips_api.rs（盤・下書き・照会・取り込みの操作）、send_api.rs（送信の操作）、trash_api.rs（削除待ちの一覧・戻す・
│                        Mac からも消すと、保持期間を過ぎた削除待ちの掃除のタスク）、events.rs（SSE と進捗の控え）、assets.rs
├── src/tools.rs         外部コマンド（cd-paranoia / flac / cloudflared）の検出と入れ方の案内
├── src/sleep.rs         取り込み中のスリープ抑止（IOPMAssertion。macOS のみ）
├── src/recover.rs  rediscover.rs  plan.rs  exec.rs  batch.rs  playlist.rs
│                        回復・再発見・再開の照合・実行・パス変更のバッチ・プレイリストの入れ替え
├── src/local.rs  pathkey.rs   ローカルの root（`~/Music/spindle`）と canonical_key
├── src/failpoint.rs     試験の中断点（state の保存・ミュージック.app の操作・配置の前後で落とす。本番は何もしない）
├── src/music.rs + music/ ミュージック.app の trait と JXA 実装（`osascript -l JavaScript`）・偽実装
├── src/music/music.js   バイナリに埋め込む JXA（要求は argv の JSON、応答は 1 行の JSON）
├── src/server.rs + server/   `/api/agent/*` のクライアント（reqwest blocking）・偽実装
├── src/secrets.rs + secrets/ トークンの保管（Keychain / ファイル）
├── tests/               エンジンの試験（偽のミュージック.app・サーバ、中断点からの回復。実機の JXA・Keychain は #[ignore]）
└── README.md            導入・前提・困ったとき

spindle-cd/              ワークスペースのクレート。CD 取り込みの共通部分（本体と、今後は Mac のエージェントも同じコードを使う）。
                         axum / rusqlite に依存しない。照会と吸い出しは async（tokio）のまま（D-120）
├── src/lib.rs           TrackLayout（サンプル単位のトラック列）、照会用 HTTP クライアント、BoxFuture
├── src/device.rs        Drive トレイト、DriveMonitor とポーラ。ioctl（CDROM_DRIVE_STATUS / READ TOC / LOCKDOOR + EJECT）と
│                        SG_IO READ SUB-CHANNEL（ISRC / MCN）の LinuxDrive は Linux だけ（cfg）
├── src/toc.rs           TOC の検証、各種 DiscID 算出、サンプル数からの再構成（§7.3）
├── src/rip.rs           吸い出しの中核 rip_core: TOC の再確認 → オフセットの決定 → 照会 → 試行（cd-paranoia の読み取り・CRC・
│                        AccurateRip / CTDB の照合・ずれの適用・吸い直し・CTDB の修復）→ RipReport。学習したオフセットの
│                        読み書きは OffsetStore（trait。本体は DbOffsetStore）
├── src/accuraterip.rs   ARv1/v2 CRC、DB の照会（dBAR-*.bin）
├── src/driveoffsets.rs  AccurateRip のドライブ別オフセット表（DriveOffsets.bin）
├── src/ctdb.rs          CRC32、照会（lookup2.php）、パリティファイルの取得
├── src/repair.rs        CTDB の修復（GF(2^16) RS: シンドローム表、オフセット探索、復号、適用。D-66）
├── src/crctable.rs      1 回流して任意オフセットのトラック CRC を出す表（累積和と CRC32 combine）
├── src/verify.rs        DB の応答との照合（オフセット探索、トラックごとの一致、`tracks.verification` の写像）
├── src/musicbrainz.rs   ws/2/discid の照会（UA、1 req/s、503 の再試行）と候補（リリース × medium）
├── src/coverart.rs      Cover Art Archive のジャケット
├── src/metadata.rs      確定フォームの DiscMetadata（検証、タグ写像 + TRACKTOTAL / MUSICBRAINZ_DISCID。D-65 / D-67）
├── src/riplog.rs        RipReport と rip.log / disc.cue / disc.toc の描画、同梱ファイルの名前（D-67）
├── src/record.rs        照合の記録の型（読み書きは本体の `db::verify`）
├── src/process.rs  temp.rs
│                        外部プロセスの実行（ExternalCommand。プロセスグループ・タイムアウト・終了コード）と一時ファイルのガード
├── src/encode.rs        raw PCM の `flac` エンコード（`flac -<N> --verify`）と STREAMINFO の MD5 の照合。サーバ（`cd::place`）と Mac の agent が共有（タグは書かない）
├── src/flacinfo.rs      FLAC の STREAMINFO の読み取り（デコード不要）。サーバ（`media::fingerprint`）と共有
├── src/sidecar.rs       サイドカー `spindle-inbox.json` の CD の吸い出しの記録（`RipEntry` / `RipSidecar`）。サーバ（Inbox の配置）と Mac（送信）が同じ形
├── src/sendproto.rs     Mac の取り込みの送信の型（マニフェスト・begin / 公開 / 下書きの要求・状態 `RipStatus`・チャンクの大きさ・中身のハッシュ）。サーバと Mac が共有（D-124）
├── src/lookupapi.rs     照会 API（`POST /api/cd/lookup`）の入出力と入力の検証・エラー文。サーバのハンドラと Mac の agent が共有
├── src/endpoints.rs     照会先（AccurateRip・MusicBrainz）の既定値と UA。サーバの設定と Mac が同じ値を使う
├── src/verdict.rs       盤の照合の結論（`DiscVerdict`: Ok / PartialMismatch / NotInDb / Unverified）とトラックごとの内訳。照会の失敗を「DB に無い」にしない（D-123）
├── src/fake.rs          試験用の偽物（機能 `fake`）: 偽の Drive・DiscReader・RipLookup・OffsetStore と TOC / CRC 表の組み立て。`spindle-cd` と `spindle-agent` の試験が共有
├── src/macdrive.rs + macdrive/   Mac の光学ドライブ（`MacDrive`。macOS のみ。IOKit + ioctl。D-122）と、IOKit の生の値を読む純粋関数
├── src/net.rs  offset.rs  time.rs  companion.rs
│                        設定値の型（net.rs: AddressFamily、offset.rs: DriveOffset）、UNIX epoch 秒（time.rs）、
│                        同梱カバー画像の名前（companion.rs）
└── tests/               rip_core.rs（吸い出しの中核を偽の Drive と OffsetStore で通す）、support/（その偽物）
```
