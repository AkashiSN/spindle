# 7.13 ライブラリのダウンロード（形式を選んで zip に）

PC のブラウザで、ライブラリ画面で選んだ曲を**動画編集の素材などとして手元に落とす**。形式を FLAC / AAC / Opus / MP3 / WAV から
選び、選んだ曲を 1 つの zip にまとめてジョブで作り、できたらブラウザに落とす（[D-118](../../decisions/D-118.md)）。
`/api/stream/:id` は再生用で、ファイルとして保存する導線にはしない。操作は右パネルの操作タブ「書き出し > ダウンロード」
（[§12.3](../12-ui/03-bulk-edit.md)）だけで、専用の画面・上部バーの知らせ・スマホ版（[§12.7](../12-ui/07-mobile.md)）には出さない。

```
③ 確かめる   形式・ビットレート → POST /api/downloads/preview（集合を固めて内訳・注意・見込みサイズ）
④ 実行       POST /api/downloads → download ジョブが [download].dir に <job_id>.zip を作る
受け取り     タブが見えていれば自動で GET /api/downloads/:job_id/file。見えていなければ「最近のダウンロード」の [ダウンロード]
片付け       retention_hours を過ぎた zip を GC と次の download ジョブが消す。利用者は [削除]（DELETE /api/downloads/:job_id）でも消せる
```

モジュールは `src/domain/download.rs`（形式・扱いの判定・見込みサイズ・zip の中の名前。純粋）、`src/media/export.rs`（ffmpeg の
引数と変換）、`src/jobs/handlers/download.rs`（ジョブと置き場 `DownloadStore`）、`src/db/downloads.rs`（行とジョブの読み出し）、
API は `src/api/downloads.rs`（[§9](../09-http-api.md)）、画面は `components/DownloadSection.tsx` / `hooks/useDownloads.ts` /
`lib/download.ts`。

## 作らないもの

- 音量の調整（ReplayGain の焼き込み）。編集ソフトで合わせる前提で、音量は原本のまま
- zip の中のフォルダ構造（平らに並べる）
- 変換後のファイルへのアートワークの埋め込み（原本のまま入れる曲は原本どおり入っている）
- Derived（`opus` / `aac` 系統）の流用。常に Library の原本から作る
- 1 曲だけのときに zip にしない返し方（1 曲でも zip）

Library・Derived・DB のトラック行には一切触れない。作るのは `[download].dir` の下の一時ファイルだけ。

## 形式と扱い

選べる形式は **FLAC / AAC / Opus / MP3 / WAV の 5 つで、選択の中身に関係なく常に全部選べる**。曲ごとの扱いは原本の
`tracks.codec`（`Codec::parse`）と選んだ形式で決まる（`domain::download::action_for`）。

| 原本 → 選んだ形式 | 扱い | 注意 |
|---|---|---|
| 同じ形式（flac → FLAC、opus → Opus、aac → AAC、mp3 → MP3、wav → WAV） | **原本のバイト列をそのまま**入れる | なし |
| 可逆 → 何でも | 変換する | なし |
| 非可逆 → FLAC / WAV | 変換する（劣化しない。大きくなるだけ） | なし |
| **非可逆 → 別の非可逆**（例: Opus → MP3） | 変換する | 「k 曲は非可逆からの再変換で音質が落ちます」 |

- ALAC（`.m4a`）→ AAC は同じ形式ではない（変換する）。ogg（Vorbis）→ Opus も変換で、非可逆どうしなので注意に数える
- 非可逆 → 非可逆の変換は [D-8](../../decisions/D-008.md) の例外。利用者が件数つきの注意を見たうえで選び、手元に落とすだけの
  一時ファイルなので、D-8 が守る「Library・Derived・配布ビューに劣化した写しが入らないこと」を壊さない（[D-118](../../decisions/D-118.md)）
- `tracks.codec` を解釈できない曲は、preview では変換に数えて見込み 0、ジョブでは「形式が分からない」で飛ばす

### 変換の中身

すべて ffmpeg 1 パス（`media::export`）。原本は Library の root から開いて `fstat` を行と照合し、stdin（`-i /dev/stdin`）で渡す
（[§7.6](06-derived.md) のエンコードと同じ流儀）。出力は置き場の中間ファイル `spindle-download-<16hex>.<ext>` に書き、zip に入れてから
消す。

| 形式 | エンコーダ（拡張子） | 既定 | 選べるビットレート | 補足 |
|---|---|---|---|---|
| FLAC | `flac`（`.flac`） | — | なし | 可逆原本で 16bit を超えるものは **24bit**（32bit の原本も 24bit に収める）、それ以外は 16bit。サンプルレートは保つ |
| AAC | ffmpeg 内蔵 `aac`（`.m4a`） | 256k | 128 / 192 / 256 / 320k | 48 kHz 超は 48 kHz に（[D-75](../../decisions/D-075.md) と同じ） |
| Opus | `libopus`（`.opus`） | 160k | 96 / 128 / 160 / 192 / 256k | 常に 48 kHz。Derived の opusenc の経路は使わない（中間 WAV が要らない） |
| MP3 | `libmp3lame`（`.mp3`。CBR） | 320k | 128 / 192 / 256 / 320k | 48 kHz 超は 48 kHz に。**3ch 以上は 2ch にダウンミックス**（MP3 の制約） |
| WAV | `pcm_s16le` / `pcm_s24le` / `pcm_s32le`（`.wav`） | — | なし | 可逆原本はビット深度（32bit まで）とサンプルレートを保つ。非可逆原本は 16bit |

- FLAC を 24bit に収めるのは、32bit FLAC は ffmpeg で `-strict experimental` が要り、読める機器・ソフトが限られるため。動画編集の
  素材として 24bit で実質の劣化は無い。WAV は 32bit をそのまま書く
- ビットレートは AAC / Opus / MP3 のときだけ 1 つ選べる（画面は畳んだ「詳細設定」）。サーバも許可リストで検査し
  （`resolve_bitrate`）、外れた値や FLAC / WAV への指定は 400
- **タグ**: 基本タグは `-map_metadata 0` で原本から引き継ぐ（Opus / Ogg はタグが音声ストリーム側にあるので、ストリーム側からも
  写す）。ReplayGain 系（`REPLAYGAIN_*` / `R128_*`。大小文字を問わない）はすべて落とす（基準が形式で違い、取り違えると音量が
  狂う）。既知のキーは ffmpeg に空値を指定して落とし、書き出した後に lofty で読み直して、残った前置きの一致するキー
  （`REPLAYGAIN_TRACK_MINMAX` などの未知のキー・小文字のキー）を消す（`media::export::strip_replaygain`）。読み直せない出力は
  「変換に失敗した」としてその曲を飛ばす。
  `-map 0:a:0` なので埋め込み画像は落ちる。WAV のタグは付けば良い程度
- 原本のまま入れる曲は、タグ・ReplayGain・埋め込み画像を含めて原本どおり
- コンテナの ffmpeg（Debian 版）に `libopus` / `libmp3lame` / `aac` / `flac` / `pcm_s24le` が入っている。追加の依存は無い

## preview と投入

選択は他の一括操作と同じ `SelectionBody`（`{ids}` か `{filter, exclude_ids}`）。`POST /api/downloads/preview` が選択を解決して
スナップショットに固め（[D-33](../../decisions/D-033.md) の `selection_token`。TTL 15 分）、その集合の内訳を返す。

- **token は集合だけを固め、内訳は形式ごとに計算し直す**。形式・ビットレートを変えたら preview を引き直す（画面は自動で引き直す）
- token のスナップショットには `ops = {"kind":"download"}` を入れる。投入で種類の違う token（一括編集・リネームなどの preview の
  token）を渡すと 409 `preview_stale`（他の操作の token を取り違えて使わない）
- 内訳: `total`（固めた曲数）、`copy` / `transcode` / `lossy_to_lossy`（変換のうち非可逆 → 別の非可逆）、`missing`
  （`missing_since` が立っている曲と、行が消えた曲。ジョブには入れない）、`estimated_bytes`。内訳と見込みは見つからない曲を除いて数える
- 投入（`POST /api/downloads`）は token を消費しない（同じ preview から形式を変えて何度でも作れる）。token の集合から見つからない
  曲を除き、1 曲も残らなければ 409 `no_changes`、上限を超えれば 422 `over_limit`（理由の message 付き）。通れば曲の id の列
  （重複を除き順序を保つ）を payload に持つ `download` ジョブを入れて 202 `{job_id}`。フィルタのまま持たないのは、走るまでに
  集合が変わらないようにするため

### 上限と見込みサイズ

上限は `[download]`（[§13](../13-config.md)）で、preview の `over_limit`（`"tracks"` / `"bytes"`。曲数を先に見る）と投入の 422 で
効く。

- `max_tracks`（既定 100）: 1 回の曲数（見つかる曲で数える）
- `max_bytes`（既定 50 GiB）: 1 回の見込みサイズ（WAV でライブラリ全体を選ぶのを止める）

見込みサイズ（`estimate_bytes`）は上限と空き容量の判定にだけ使う。同じ形式は `size`、WAV は
`duration × サンプルレート × ch × バイト深度`（非可逆原本は 16bit で数える）、FLAC はその 6 割、AAC / Opus / MP3 は
`duration × ビットレート`。サンプルレート・ch・ビット深度が行に無ければ 44.1 kHz・2ch・16bit で数える。

## ジョブ `download`

- 並列 1、CPU 系の共通予算を取る（変換が CPU を使う。[§8](../08-jobs.md)）。`max_attempts` 1（失敗の多くはディスクや原本の問題で、
  再試行しても変わらない。利用者がもう一度押せばよい）。dedup キーは `download:<32hex の乱数>`（同じ選択を 2 回押せば 2 つできる。
  意図した重複を止めない）
- payload `{ track_ids: [...], format, bitrate?, label? }`（`bitrate` は AAC / Opus / MP3 のときだけ。指定が無ければ既定値で
  埋めてある。`label` は下の「組の名前」）。ジョブ画面の対象は `<組の名前> · MP3 320k · 40 曲` の形（`label` の無いジョブは
  `MP3 320k · 40 曲`）

### 組の名前

「最近のダウンロード」で組を見分けるため、投入のときに見つかる曲（選択の順）から名前を決めて payload の `label` に持つ
（`domain::download::download_label`）。決めた後にタグを直しても名前は変わらない（投入したときの選択の名前）。

- アルバム（`album_id`）が 1 つだけ: `アルバム — アルバムアーティスト`（アーティストが空ならアルバムだけ、アルバム名が空なら
  `名前のないアルバム`）
- それ以外: 先頭の曲のアルバム名（アルバムに属さなければ曲名。曲名が空ならファイル名から拡張子を除いたもの）に、残りを
  `ほか N アルバム` / `ほか N 曲` / `ほか N アルバムと M 曲` で添える。アルバムに属さない曲は 1 曲ずつ数える
- `jobs.type` の CHECK に `download` を足すマイグレーション `0007_download_job.sql`（`jobs` を作り直す。`0006_upload_job.sql` と同じ形）

処理:

1. 置き場（`[download].dir`）を作り、このジョブの古い `<job_id>.zip.part` と、期限切れの zip（下の「片付け」）を消す。
   期限切れの掃除はついでなので、失敗しても警告に留めてジョブを続ける（このジョブの `.part` を消せなければ失敗）
2. 行を読み直し、見込みサイズと置き場の空き（`statvfs` の `f_bavail`）を比べる。足りなければ `Fatal`「空き容量が足りません
   （必要 N / 空き M）」。変換中の中間ファイル 1 本分は見込みに入れない
3. `<job_id>.zip.part` に zip を書く。**全エントリ Stored**（音声は圧縮が効かない）、4 GiB 超に備えて **zip64**
4. 曲ごとに原本を root から開いて `fstat` を行と照合し、同じ形式ならそのままコピー、違えば変換して入れる。コピーは読み終えた
   後にもう一度照合し、読んでいる間に変わっていたらそのエントリを取り消す
5. 1 曲ごとに `progress(done, total)`（取り消しもここで効く。コピーは 1 ファイルの途中では止まらない）
6. 終わったら zip を閉じ、`<job_id>.zip.part` を `<job_id>.zip` へ rename して `DoneWith` で終える

**飛ばす曲**: 次の曲は飛ばして note に残し、ジョブ全体は失敗させない。全曲を飛ばしても空の zip で完了する（失敗にすると理由が
`last_error` の 1 行に潰れる）。

| 理由（note の表記） | どういうとき |
|---|---|
| 見つからない | `missing_since` が立っている、行が消えた（パスが分からないので `track <id>` で残す）、開けない（無い・symlink） |
| ファイルが変わっていた | `fstat` が行と合わない（照合は `(inode, size, mtime, ctime)`。dev は見ない。[D-62](../../decisions/D-062.md)） |
| 形式が分からない | `tracks.codec` を解釈できない |
| 変換に失敗した | ffmpeg が 0 以外で終わった・時間切れになった（壊れた原本など。理由はログ）。取り消しは飛ばさずジョブごと止める |

曲ではなく環境の失敗はどの曲でも同じなので、飛ばさずにジョブを `Fatal` で失敗させる（`.part` と中間ファイルはガードが消す）:
ffmpeg を起動できない（「<ffmpeg のパス> を起動できない: …」）、書き出し先に書けない（「書き出し先に書けない: …」）。

note は 1 行目が `MP3 320k · 40 曲 · 1.2 GB`（形式・入れた曲数・zip の大きさ）、続けて `飛ばした: <rel_path>（<理由>）` を
最大 20 行、それ以上は `…ほか N 曲`。飛ばした曲も zip の中の名前の番号を消費する（`(2)` が欠番になることがある）。

- **zip の中の名前**: `rel_path` のファイル名の拡張子を選んだ形式のものに替えて平らに並べる。名前がぶつかったら（比較は
  `path_key`。大小文字・正規化の違いもぶつかりとみなす）`名前 (2).flac` のように番号を付ける
- **冪等・再開**: 途中で止まったら（再起動・取り消し・失敗）`.part` と中間ファイルはガードが消し、再開時は最初から作り直す
  （zip の追記再開は割に合わない）。SIGKILL などでガードが走らなかった残りは、起動時（ワーカーを起こす前）に置き場の `*.part` と
  `spindle-download-*` を消す。1 件消せなくても警告を出して残りを続け、置き場を一覧できないときは起動しない
- ファイルを排他ロックしない（不変条件 5）。読むだけなので `track_locks` も取らない。原本が書き換わっていたら照合で外れるので飛ばす

## 置き場

zip と中間ファイルはコンテナの `/tmp` の下（`[download].dir`。既定 `/tmp/spindle-downloads`）に置き、`/data` には置かない。本番の
`/tmp` はコンテナの書き込み層（`ssd/ix-apps`）で、定期スナップショットの対象外（2026-12-05 に確認。数十 GB の zip が、消した後も
スナップショットに残るのを避ける）。空きは `ssd` プールを他のアプリと分け合う。再デプロイでコンテナが作り直されると消えるが、
一時ファイルなので困らない（消えたものは一覧で「期限切れ」になる）。置き場は起動時に作り、作れなければ起動しない。

起動時の掃除と GC は置き場のファイル（`*.part`・`spindle-download-*`・`<数字>.zip`・`<数字>.received`）を物理削除するので、置き場の設定を誤って
ユーザのファイルを消さないよう、何も消す前に置き場を検査し、外れたら起動しない（[§13](../13-config.md)）:

- 絶対パスであること
- `[paths]` の 6 ルート（`library` `derived` `archive` `inbox` `playlists` `data`）のどれとも同じでなく、入れ子（置き場がルートの
  中・ルートが置き場の中）にもならないこと。字面で比べ（設定の検証）、作った後に canonicalize したパスで比べ（symlink の別名）、
  さらに置き場とルートそれぞれの祖先（自身を含む）の (dev, inode) を突き合わせる（bind mount の別名）

**検査が見抜けない形が 1 つある**: ルートの中のサブディレクトリ（例: `/library/downloads`）を置き場へ bind mount すると、パスも
祖先の (dev, inode) も別になり、検査を通る。このとき掃除と GC はそのサブディレクトリ直下（下の階層には降りない）の `*.part`・
`spindle-download-*`・`<数字>.zip`・`<数字>.received` を消し得る。Library などに置くのは音声ファイルなので名前は普通一致しないが、置き場へ
ルートの一部を bind mount しない（管理者の約束。[運用手順](../../admin-guide/operations.md)）。同じファイルシステムなら拒否する
（`st_dev` の一致）案は、全部を 1 つのディスクに置く環境で起動できなくなるので採らない（ユーザ判断。[D-118](../../decisions/D-118.md)）
管理者は置き場がスナップショットの対象外であることを確かめる（[運用手順](../../admin-guide/operations.md)）。

## 受け取り

- `GET /api/downloads` は待ち・実行中と、`retention_hours` 以内に終わった download ジョブを新しい順に返す。`available` は
  「完了・期限内・zip がある」、`label` は組の名前、`received` は下の受け取り済みの印があるか（`available` のときだけ true）
- `GET /api/downloads/:job_id/file` は zip を
  `Content-Disposition: attachment; filename*=UTF-8''<組の名前> (<形式> <ビットレート>k).zip`
  （例 `アルバム — アーティスト (MP3 320k).zip`。FLAC / WAV はビットレートなし。`domain::download::zip_file_name`）で返す。
  組の名前の `/ \ : * ? " < > |` と制御文字は `_` にし、80 文字で切り、末尾の空白とドットは落とす。`label` の無いジョブと、
  切った結果が空のときは `spindle-<形式>-<job_id>.zip`（形式は `flac` / `aac` / `opus` / `mp3` / `wav`）。Range・HEAD に対応（大きい zip の
  再開のため）。download 以外のジョブ・期限切れ・zip が無ければ 404、未完了は 409 `not_ready`。zip は `O_NOFOLLOW` で開き、
  通常ファイルのときだけ返す（`<id>.zip` が symlink なら 404。一覧の `available` も false）
- 応答に `X-Accel-Buffering: no` を付ける（nginx が数 GB を一度ディスクに溜めない。既定の `proxy_max_temp_file_size` 1 GiB で
  詰まる。`/api/events` と同じ手）。zip はジョブで作り終えてから静的に返すので、Cloudflare の「最初の応答まで 100 秒」には
  当たらない。**外（Cloudflare Tunnel → Nginx Proxy Manager）からも落とせる**
- 認証は他の `/api/*` と同じセッション Cookie。GET に CSRF 検査は無いので `<a href download>` で落とせる。trusted CIDR の素通しには
  入れない
- 取り消しは既存のジョブの API（`/api/jobs/:id/cancel`）を使う

### 受け取り済み

ブラウザが zip を最後まで保存できたかは、ページからもサーバからも分からない（`<a href download>` で始めた後はページから見えず、
外からの経路は Cloudflare と NPM を通る）。サーバに分かるのは「最後のバイトまで送り出した」ところまでなので、それを**目安**として
出す。

- `/file` の応答が最後のバイトを含み（Range なし、または終わりがファイルの末尾の Range。途中から再開したものでもよい）、本文を
  エラーも切断も無く最後まで読み出したら、置き場に空のファイル `<job_id>.received` を置く。HEAD・途中までの Range・途中で
  切れた応答では置かない。置けなくても警告に留め、配信には響かせない
- 一覧の行は「受け取り済み」と出る。zip は消さず、期限まで何度でも落とせる（受け取ったら自動で消す案は採らない。送り出せても
  手元の保存が失敗していたら作り直しになる。D-118 追記）

### 削除

`DELETE /api/downloads/:job_id` は、終わった（完了・失敗・取り消し）ダウンロードのジョブ行を消し、置き場のこのジョブのファイル
（`<id>.zip`・`<id>.zip.part`・`<id>.received`）を消す。204。

- 行を先に消す（終端のときだけ消える `DELETE`。`DELETE /api/jobs/:id` と同じ）。待ち・実行中は 409 `not_terminal`（画面は先に
  [取り消し]）、download 以外のジョブ・無いものは 404。行を消した後なら、走り出したジョブのファイルを消すことは無い
- ファイルを消せなかったときも 204（行は消えている）。残ったファイルは期限切れの掃除が消す
- ジョブ画面の履歴からも消える。確かめのダイアログは出さない（消えるのは作り直せる一時ファイル）

### 自動ダウンロード

このタブで準備を始めたダウンロードの `done` を初めて見たとき、`document.visibilityState === 'visible'` なら、そのまま取得を
始める（`<a href download>` をクリックする。`lib/download` の `settleAutoDownload`）。見ていなければ何もせず、戻ってきたら
「最近のダウンロード」の [ダウンロード] を押す。見ていなかったことは覚えておき、直後の一覧の引き直しや、タブが見えるように
なってからの引き直しでも自動では落とさない。

- 「このタブで始めた」は画面のメモリで持つ。リロードや別のタブで始めたものは自動では落とさない（二重に落ちるのを避ける）。
  同じジョブを 2 度は落とさない
- SSE の `job` イベントは App が画面に関わらず渡すので、ライブラリ以外の画面を見ていてもタブが見えていれば落とす
- SSE を取りこぼしたときは、一覧を引き直したときに `done` で `available` のものを見つけて同じ判定をする

## 片付け

できた zip は Library から作り直せる一時ファイルなので、論理削除の決まり（`missing_since` → GC）の対象外（端末の写しと同じ考え方。
[D-95](../../decisions/D-095.md)）。保持は `[download].retention_hours`（既定 24 時間）。

- **GC**（1 日 1 回）が、置き場の `<id>.zip` のうち mtime から保持時間を過ぎ、待ち・実行中の download ジョブのものでないものを消す。
  1 件消せなくても警告を出して残りを続ける（置き場を一覧できないときだけ全体の失敗）。失敗は警告に留め、GC ジョブは失敗させない。結果は gc の note に `期限切れのダウンロード N 件 · <大きさ>`。`GET /api/gc/preview`
  （dry-run）には出ない
- GC だけだと期限から最大 1 日残るので、**新しい `download` ジョブを始めるときにも**同じ関数で期限切れを消す（失敗してもジョブは
  続ける）
- どちらの掃除も、zip の無くなった受け取り済みの印 `<id>.received`（待ち・実行中のジョブのものを除く）を消す（数には入れない）。
  起動時の掃除は印を消さない（zip と同じく期限まで残す）
- 期限を過ぎたものは消えるまでの間も `/file` が 404 を返すので落とせない
- ジョブ行は今までどおり GC が `[gc].jobs_done_days` で消す

## 不変条件との関係

- ファイルが正: 読むだけ。Library・Derived・DB のトラック行に書かない
- 物理削除: 消すのは spindle が作った一時ファイル（zip と中間ファイル）だけで、ユーザデータではない
- ファイルを排他ロックしない（照合で外れたら飛ばす）
- ジョブは冪等（最初から作り直す。起動時の掃除で残りを消す）
- 非可逆 → 非可逆の変換は、手元に落とす一時ファイルに限り注意つきで行う（[D-118](../../decisions/D-118.md)。Library・Derived・配布ビューには入らない）
