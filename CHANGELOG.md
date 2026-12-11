# 変更履歴

リリースごとの主な変更。形式は [Keep a Changelog](https://keepachangelog.com/ja/1.1.0/) に倣い、版は
[Semantic Versioning](https://semver.org/lang/ja/) に従う（1.0 までは minor で機能を足す）。リリース候補（`-rc.N`）は載せない。
各版のイメージと差分は [GitHub Releases](https://github.com/AkashiSN/spindle/releases) にある。括弧の D-n は
[設計判断](docs/decisions/README.md)、P-n は [タスクの履歴](docs/development/tasks-history.md) の番号。

## [Unreleased]

## [0.11.0] - 2026-12-11

### Added

- Mac の取り込みの後始末。送った盤が Library に配置され、サーバが Library の実ファイルに同じ音声があると確かめると、
  Mac のステージングの盤を「削除待ち」に移し、保持期間（サーバの `[gc].retention_days` の写し。既定 7 日）の後に消す。
  サーバが「同じ音声の盤がもう Library にあります」と断った盤も同じ。期間中は一覧の「Mac から消す予定」から「戻す」で
  戻せる。サーバで破棄された盤は自動では消さず、「Mac からも消す」を選んだときだけ削除待ちに移す（D-126）
- 盤の全トラックの音声が Library の実ファイルにあるかを確かめる `POST /api/agent/library/audio`。
  `GET /api/agent/rip-settings` は保持期間の `trash_retention_days` も返す

## [0.10.0] - 2026-12-09

### Added

- 出先の Mac で CD を取り込み、後でサーバの Inbox へ送る `spindle-agent ui`。Mac のブラウザにローカル画面
  （琥珀色の帯で「Mac（ローカル）」と出る）を開き、入れた盤をサーバと同じ `spindle-cd` のコードで吸い出して
  AccurateRip / CTDB で照合する。MusicBrainz の候補とジャケットで下書きを整え、選んだ盤を送ると Inbox に
  「CD・Mac で取り込み」として出て、承認すれば Library に配置される（D-120〜D-125）
- 送信は途切れても続きから再開でき、サーバで全デコードして照合してから Inbox の `CD/` に公開する。送った盤の
  サーバでの状態（承認待ち・配置済みなど）を Mac の画面に出し、下書きを直して送り直せる。承認は Mac から送った
  下書きの版と突き合わせる（`POST /api/inbox/:id/approve?draft_rev=N`）
- ローカル画面の右に、サーバのライブラリの写し（`GET /api/agent/catalog` と 256px のサムネイル）を置き、
  オフラインでも検索できる
- `spindle-agent drive [--eject]` で、Mac に繋いだ CD ドライブの状態・オフセット・TOC・Disc ID・ISRC を表示する
- エージェントが LAN 外でも Cloudflare Access の後ろのサーバへつながる。`cloudflared` のトークンを借り、無ければ
  ログインを案内する（ローカル画面ではログインの小窓を出す）（D-119）

### Fixed

- Library から外したアルバム（消えた扱いの行が残っている）と同じ音声を同じパスへ配置すると、
  `UNIQUE constraint failed: tracks.rel_path_key` で失敗していた。同じ音声なら消えた行を生き返らせ
  （再生回数・プレイリストの登録が残る）、違う音声なら理由を出して断る（D-067）

### Changed

- CD の取り込みの中核（TOC・CRC・AccurateRip / CTDB・rip ログ・MusicBrainz・吸い出し）を `spindle-cd` クレートへ
  切り出した。サーバの振る舞いは変わらない（D-120）

## [0.9.0] - 2026-12-06

### Added

- ライブラリで選んだ曲を、形式（FLAC / AAC / Opus / MP3 / WAV）を選んで zip でダウンロードする操作（操作タブ「書き出し」）。
  原本と同じ形式はそのまま入れ、変換はジョブで行い、できたらタブを見ていれば自動で落とす。非可逆から別の非可逆への変換は
  件数つきで注意を出す。設定に `[download]` を足した。ジョブ種別 `download` のためのマイグレーションがある（D-118）
- 「最近のダウンロード」の行は組の名前（「アルバム — アーティスト」「先頭 ほか N アルバム」）と作った時刻で見分けられ、zip の
  名前にも組の名前が付く。終わった行は [削除] で zip ごと消せ、サーバが最後まで送り出したものは「受け取り済み」と出る
- ダウンロードで「カバー画像を入れる」（既定オン）を選ぶと、変換した曲に長辺 768px に縮めたカバー画像を 1 枚埋める（WAV を除く）

### Changed

- 同梱の yt-dlp を 2026.12.06 に上げた

## [0.8.0] - 2026-12-05

### Changed

- 左のツリーを複数選択にし、選択をアルバム画面と共有する。アルバム画面はクリックで選ぶだけになり（ダブルクリック・Enter・
  「ライブラリで開く」で移る）、ツリーを押しても画面が移らない（D-117）

## [0.7.1] - 2026-12-01

### Fixed

- Inbox の件を配置・削除した後に、空になったアーティストのフォルダ（`youtube/<アーティスト>` や `upload/<アーティスト>`）が残っていた。
  空になった親も消す（最上位の `youtube` / `upload` / `CD` は残す）

### Changed

- 依存を更新した。zip 9.9、vite 8.4、oxlint 1.96 ほか patch 更新。CI の docker/setup-buildx-action を v4 に上げた

## [0.7.0] - 2026-11-25

### Added

- 購入音源をブラウザから送る「アップロード」画面。zip・音声ファイル・フォルダを受け、タグでアルバムごとの件に分け、
  ライブラリとの重複などを確かめてから Inbox に置く。設定に `[upload]` を足した。ジョブ種別 `upload` のためのマイグレーションがある（D-116）
- Inbox の承認画面に、アップロードの出どころ（日時と元の名前）と同梱ファイルを出す

### Changed

- 配置・一括リネーム・却下した件の削除で一緒に扱う同梱ファイルに、PDF と画像（jpg / jpeg / png / webp）を足した（D-116）

## [0.6.1] - 2026-11-24

### Changed

- 同梱の yt-dlp を 2026.11.23 に上げた
- 依存を更新した。rusqlite 0.43（同梱の SQLite も新しくなる）、Web のビルドを Node 26 と TypeScript 7 に移した
- ドキュメントを読者別（`docs/user-guide/` `docs/admin-guide/` `docs/spec/` `docs/decisions/`）に再編し、
  仕様は章ごと、設計判断は 1 判断 1 ファイルに分けた。README・CONTRIBUTING・CHANGELOG・LICENSE を足した

## [0.6.0] - 2026-10-19

### Added

- スマホ用の画面 `/m/`。ライブラリを眺める・探す・試し聴きする・プレイリストを作る・YouTube の購読を同期する（D-115）

## [0.5.0] - 2026-10-18

### Added

- Inbox の YouTube 由来の件を、メタデータプラグインで再判定する。判定したプラグインの版を記録する（D-114）

### Fixed

- adb サイドカーの鍵の待ちで tokio のワーカーを塞がない

## [0.4.4] - 2026-10-17

### Added

- Android の同期の進捗を端末タブに出す（D-109）
- MP3 の写像できないキーを ID3v2 の TXXX に読み書きする（D-110）
- Inbox の承認に種類と除外の列、タグのキーに前方一致の候補（D-113）

### Changed

- Derived のジョブは行った処理を結果列に出す（D-111）
- Derived のバッジを O（opus）と A（aac）に分ける（D-112）
- スマートプレイリストのルールの編集中は position のソートを既定にする

## [0.4.3] - 2026-10-16

### Added

- `spindle-agent sync` の進捗を Mac の端末と端末タブに出す（D-108）
- プレイリストの行に同期の状況を出す

### Fixed

- Mac の同期中に「同期が途中です」と強制破棄を出さない

## [0.4.2] - 2026-10-15

### Fixed

- 選曲の見積もりで、送る元のハッシュが無い曲を推定して容量に足す（D-107）
- SSE の応答に `X-Accel-Buffering: no` を付け、nginx 越しでもイベントが届くようにする

## [0.4.1] - 2026-10-15

### Added

- リリース候補（`vX.Y.Z-rc.N`）のイメージを出せるようにする

### Fixed

- 記録画面をスクロールできるようにする

## [0.4.0] - 2026-10-15

### Added

- 「記録」画面（編集履歴・退避ファイル・ログ）と、ジョブの結果の表示

## [0.3.1] - 2026-10-14

### Fixed

- CTDB の 404 を登録なしとして扱う

## [0.3.0] - 2026-10-14

### Added

- DB を失った後に、Android の保存先を新しい登録へ引き継ぐ（P5-7）
- DB を失った後に、Mac の保存先を引き継ぐ `spindle-agent pair --adopt`（P5-8）
- 印のついたプレイリストの削除の規則と、終端した同期の計画の GC（P5-6）

### Fixed

- GC が `tracks` の最大 id の行を消さない（id の再利用を防ぐ）

## [0.2.0] - 2026-10-02

### Added

- 端末への配信（D-95）。端末タブで端末ごとに選曲し、Android へは USB の ADB で直接（adb サイドカー）、
  iPhone へは Mac の `spindle-agent` がミュージック.app を経由して同期する（P5-1〜P5-5）
- ReplayGain を解析後に自動でタグへ書き、Derived はその後に作る
- 遡及照合の結果を操作タブとプロパティに出す

## [0.1.3] - 2026-09-26

### Fixed

- Inbox で配置済みの件が「手置き」「変更 N 件」と出るのを直す

## [0.1.2] - 2026-09-26

### Added

- CD の取り込みで品番（と JAN）を手で入れて版を識別し、照会とタグに使う（D-94）

### Fixed

- compose に `init: true` を足し、取り消しで kill した孫プロセスのゾンビを回収させる

## [0.1.1] - 2026-09-26

### Fixed

- ALAC のプロセス内デコードの範囲を ffmpeg の edit list の扱いに揃える（D-89）
- リバースプロキシ越しでのログインの CSRF 判定（`trusted_proxies`）を運用手順に書く

## [0.1.0] - 2026-09-26

最初のリリース。P0〜P4 の主要機能。

### Added

- ライブラリの走査と同一性解決（`(dev, inode)` → `audio_md5` → `rel_path`）、論理削除と GC（P0、P1-11）
- foobar2000 風の 3 ペイン UI、トラック一覧の絞り込み・並べ替え、一括タグ編集・リネーム・バッチ単位の巻き戻し（P0）
- ReplayGain の解析と書き込み、ロスレスの FLAC 正規化、FLAC 健全性チェック（P1）
- Derived（Opus / AAC）の生成と追随、Range 再生（P1-9、P1-10）
- 手動・スマートプレイリスト（foobar2000 風の DSL）、m3u8 の書き出し・取り込み（P1-6〜P1-8）
- CD 取り込み: TOC と DiscID、MusicBrainz 照会、吸い出し、AccurateRip / CTDB 照合、遡及照合、Inbox 経由の配置（P2）
- YouTube（ytmusic）統合: 再生リストの購読と同期、タイトル解析、Inbox への取り込み（P3、P4）
- 認証（argon2id、CSRF 検査）、DB の自動バックアップ、GHCR へのイメージ配布（P0、P4-12）

[Unreleased]: https://github.com/AkashiSN/spindle/compare/v0.10.0...HEAD
[0.10.0]: https://github.com/AkashiSN/spindle/compare/v0.9.0...v0.10.0
[0.9.0]: https://github.com/AkashiSN/spindle/compare/v0.8.0...v0.9.0
[0.8.0]: https://github.com/AkashiSN/spindle/compare/v0.7.1...v0.8.0
[0.7.1]: https://github.com/AkashiSN/spindle/compare/v0.7.0...v0.7.1
[0.7.0]: https://github.com/AkashiSN/spindle/compare/v0.6.1...v0.7.0
[0.6.1]: https://github.com/AkashiSN/spindle/compare/v0.6.0...v0.6.1
[0.6.0]: https://github.com/AkashiSN/spindle/compare/v0.5.0...v0.6.0
[0.5.0]: https://github.com/AkashiSN/spindle/compare/v0.4.4...v0.5.0
[0.4.4]: https://github.com/AkashiSN/spindle/compare/v0.4.3...v0.4.4
[0.4.3]: https://github.com/AkashiSN/spindle/compare/v0.4.2...v0.4.3
[0.4.2]: https://github.com/AkashiSN/spindle/compare/v0.4.1...v0.4.2
[0.4.1]: https://github.com/AkashiSN/spindle/compare/v0.4.0...v0.4.1
[0.4.0]: https://github.com/AkashiSN/spindle/compare/v0.3.1...v0.4.0
[0.3.1]: https://github.com/AkashiSN/spindle/compare/v0.3.0...v0.3.1
[0.3.0]: https://github.com/AkashiSN/spindle/compare/v0.2.0...v0.3.0
[0.2.0]: https://github.com/AkashiSN/spindle/compare/v0.1.3...v0.2.0
[0.1.3]: https://github.com/AkashiSN/spindle/compare/v0.1.2...v0.1.3
[0.1.2]: https://github.com/AkashiSN/spindle/compare/v0.1.1...v0.1.2
[0.1.1]: https://github.com/AkashiSN/spindle/compare/v0.1.0...v0.1.1
[0.1.0]: https://github.com/AkashiSN/spindle/releases/tag/v0.1.0
