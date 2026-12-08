# spindle-agent

Mac のミュージック.app を、spindle サーバの計画どおりに同期する小さなコマンドです。spindle の「端末」タブで選んだ曲とプレイリストを、`~/Music/spindle` とミュージック.app の「spindle」フォルダへ写します。そのあと Finder で iPhone を同期すれば、選んだプレイリストが iPhone に入ります。

ファイルが正で、サーバの状態はキャッシュです。エージェントは自分が置いた曲（state に記録したもの）だけを触り、管理外のファイルやプレイリストには手を出しません。

## 動作環境

- macOS（Apple Silicon、arm64）
- ミュージック.app
- spindle サーバに届く LAN。`https://` が基本です。LAN 内で https にできないときだけ `--insecure-http` を付けます

署名・公証はしていません。導入のときに隔離属性を外します（下記）。

## 導入

GitHub の Release から `spindle-agent-<版>-aarch64-apple-darwin.tar.gz` と `.sha256` を落とします。

```sh
shasum -a 256 -c spindle-agent-*-aarch64-apple-darwin.tar.gz.sha256
tar xzf spindle-agent-*-aarch64-apple-darwin.tar.gz
cd spindle-agent-*-aarch64-apple-darwin
xattr -d com.apple.quarantine spindle-agent
mkdir -p ~/.local/bin && cp spindle-agent ~/.local/bin/
```

`~/.local/bin` が PATH に無ければ、フルパスで呼ぶか PATH に足してください。

## 前提

- ミュージック > 設定 > ファイル の「ファイルを［ミュージック］フォルダにコピー」を**オフ**にする。ON のままだと、ミュージック.app が曲を複製してしまい、spindle が置いた 1 ファイルと対応しなくなります。この設定は外から読めないため、エージェントは `add` の後で複製に気づいて止まります
- ミュージックの「メディアフォルダの場所」を `~/Music/spindle` にも、それを含むフォルダ（`~/Music` など）にもしない。メディアフォルダの中の曲は、削除するとファイルまで消え、コピー設定が ON でも複製されません。エージェントは pair と sync の最初に、root とその祖先のフォルダを検査して止まります
- 初回の操作でミュージック.app への「オートメーション」の許可を求められたら許可する。pair の最初に読み取りだけの操作をして、ここで許可を済ませます

## 使い方

1. spindle の端末タブで「iPhone（Mac 経由）」の端末の「pair コードを発行」を押す。発行すると、その Mac が今持っているトークンは使えなくなります（pair し直すまで sync できません）。同期の計画が途中の間は押せません
2. ペアリングする

   ```sh
   spindle-agent pair https://spindle.example.com <コード>
   ```

   LAN 内の http のサーバなら `--insecure-http` を付けます。トークンは Keychain に保存されます。コードは 1 回限りなので、エージェントはコードを使う前に、トークンを保存できるか（Keychain に書けるか）を確かめます。`SPINDLE_AGENT_SECRETS=file` で pair したら、以後の `sync` などにも同じ指定を付けてください（指定が違うとトークンを見つけられません）
3. 同期する

   ```sh
   spindle-agent sync
   ```

   サーバの計画と差分を表示します。確認すると、`~/Music/spindle` に曲を置き、ミュージック.app の「spindle」フォルダにプレイリストを作ります

   実行中は標準エラーに進捗を 1 行で出します（`[12/92] 85.3 MB / 634.8 MB  12.4 MB/s  残り 0:42  受信中: …`）。端末でなければ 10 秒か 10 件ごとに 1 行ずつ出し、終わると要約を 1 行出します。同じ進捗は spindle の端末タブにも出ます。サーバへの送信に失敗しても同期は止まらず（間隔を空けて送り直し、続けて失敗すればその回は送るのをやめます）、古いサーバでは送らないだけです
4. Finder で iPhone を同期し、ミュージックの「spindle」フォルダのプレイリストを選ぶ

選曲を変えたときは、端末タブで変えてからもう一度 `sync` します。

### LAN 外から（Cloudflare Access）

LAN 外から `https://spindle.example.com` のような公開 URL へつなぐと、サーバの手前の Cloudflare Access がログインを求めます。エージェントは Access のログインを自分では行わず、`cloudflared` が持つトークンを借ります。LAN 外では最初に一度、次を実行してください。

```sh
cloudflared access login https://spindle.example.com
```

ブラウザが開くので Google でログインします。そのあとは `spindle-agent sync` などがそのまま通ります（トークンは `cloudflared` が保管し、期限が切れたらもう一度ログインします）。ログイン前に実行すると、次のように案内して止まります。

```
spindle への接続に Cloudflare Access のログインが必要です。cloudflared access login https://spindle.example.com でログインしてから、もう一度実行してください
```

- 家の LAN から直接つなぐときは Access を通らないので、`cloudflared` もログインも要りません
- `cloudflared` が PATH に無いときは、環境変数 `SPINDLE_AGENT_CLOUDFLARED` にフルパスを指定します
- Access のトークンは https のときだけ付けます。リダイレクトは追いません（判断は [D-119](../docs/decisions/D-119.md)）

### サーバの DB を失った後（`pair --adopt`）

spindle の DB を失って作り直したとき（端末の登録が消え、Library を走査し直したとき）は、この Mac の `~/Music/spindle` とミュージック.app の track を残したまま、新しい登録へ引き継げます。

1. 端末タブで「iPhone（Mac 経由）」の端末を新しく作り、「pair コードを発行」を押す
2. 引き継ぐ

   ```sh
   spindle-agent pair --adopt https://spindle.example.com <コード>
   ```

   前の登録の state（`~/Library/Application Support/spindle-agent`）と root の `.spindle-device` がそのまま要ります。コードを使う前に、前の登録があること・root の印が一致すること・途中の操作が残っていないことを確かめます。サーバの行を前の登録と同じ端末として扱わせ、state の曲を Library の `rel_path` で、プレイリストを名前で新しい id へ付け替えます
3. いつもどおり `sync` する。中身が同じ曲は受け取り直さず、ミュージック.app の track（再生回数など）もそのまま使います。プレイリストは同じ名前のまま中身を入れ直します

新しい Library で見つからなかった曲・プレイリストは管理外になります。ファイルもミュージック.app の track も消しませんが、以後エージェントは触りません（要らなければ手で消してください）。途中で止まっても、次の `sync` か `pair --adopt` のやり直しが続きを行います。DB を失っていない（端末タブに今の Mac の登録が残っている）ときは `--adopt` を付けずに pair します

### ローカル画面（`spindle-agent ui`）

```sh
spindle-agent ui [--port <N>] [--no-open]
```

この Mac の中だけで動く画面を開きます。サーバ（spindle）の画面ではありません。見分けがつくように、上の帯を琥珀色にして常に「Mac（ローカル）」「サーバではありません」と出します。

- 起動すると `127.0.0.1` の 47821 番で待ち受け、既定のブラウザで開きます。47821 が使われていれば空いているポートで開き、その旨を表示します（そのときはライブラリ列の開閉状態を引き継ぎません）。`--port <N>` なら N 番だけを使い、使われていれば止まります。`--no-open` ならブラウザを開かず、開く URL を表示します
- URL には起動ごとの乱数が付いていて、開いたブラウザだけが操作できます。止めるには Ctrl-C。起動し直したら、前に開いたタブは使えないので新しい URL を開いてください
- 今の画面で使えるのは右の列の「ライブラリ」だけです。サーバのライブラリの写し（アルバム・曲目・品番・JAN とサムネイル）を Mac に置き、アーティスト・アルバム・曲名・品番・JAN で検索します。見出しにはいつ取得した写しかを出します（「サーバのライブラリの写し（2026/12/08 01:20 時点）」）
- 写しは「ライブラリを更新」を押したときだけサーバから取ります。自動では取りません。画像は手元に無いものだけを取ります（サーバの中身が変わっていなくても、前に取れなかった画像は取り直します）
- LAN 外から使っていて Cloudflare Access のログインが要るときは「Cloudflare へのログインが必要です」のダイアログが出ます。「Cloudflare にログイン」を押すとブラウザでログインが開き（`cloudflared access login` と同じ）、済めば自動で更新をやり直します
- ライブラリの列は ✕ で畳めます（右端に細い「ライブラリ」の帯が残り、押すと開きます）。開閉はブラウザが覚えます（ポートごとに覚えるので、ポートが変わると開いた状態に戻ります）
- 左の「取り込んだ盤」と真ん中は CD の取り込みです（下の「CD を取り込む」）。再生はしません

#### CD を取り込む

USB の光学ドライブをつないで `spindle-agent ui` を開き、音楽 CD を入れると、自動で取り込みが始まります。事前に次を入れてください。

```sh
brew install libcdio-paranoia flac
```

- 取り込みはサーバと同じ方法です（`cd-paranoia` で吸い出して AccurateRip・CTDB と照合し、合わなければ吸い直し、CTDB で直せれば直し、`flac --verify` まで通します）。結果は Mac の state の `rips/` に「未送信」の盤として溜まります（送信は別の段です）。取り込み中は Mac をスリープさせません
- 待つ間に、MusicBrainz の候補を選ぶ・品番や JAN を打つ・曲名やアーティストを直す、ができます。直した内容は、欄の入力を確定する（Enter を押す・ほかの欄へ移る）と 1 秒で自動で保存されます（入力中の文字は確定するまで保存されません。タブを閉じるときは、保存していない変更をその場で送ります）
- 結論は盤ごとに出ます。「✓ 照合 OK — 返却して大丈夫です」が出たら返却して構いません。「一部不一致」は一部の曲が DB と合いません。「DB に無い（照合できない）」は DB に登録が無く、「未照合（通信に失敗）」は回線が落ちて照会できませんでした。後の 2 つは OK ではありません
- 取り込みが終わると（結論が OK でなくても）トレイが出ます。失敗したとき・取り消したときは出ません（すぐ「取り込み直す」を押せるように）
- 取り込み済みの盤を入れ直しても、自動では吸い直しません。「この盤は取り込み済みです」と出るので、必要なら「もう一度取り込む」を押します。失敗・中断した盤を入れ直したときは、自動で新しく取り込みます。取り込み直しはいつも新しい盤として作り、前の取り込みは残ります
- 盤を抜いた後でも「照合し直す」で、保存した内容を AccurateRip・CTDB に問い合わせ直します（CTDB で直せれば FLAC を作り直します）。回線が落ちていて照会できないときは、今の結論のまま変えません
- 空き容量が 4 GiB 未満だと始めません（作業用の領域に使います）。`cd-paranoia` や `flac` が見つからないときも始めず、入れ方を表示します
- Mac に保存される FLAC にはタグ（曲名など）を書きません。サーバへ送った後、サーバが書きます。Mac に溜まった FLAC をほかのプレイヤーで開いても曲名は出ません
- 取り込み中に `spindle-agent ui` が止まったり Mac が再起動したりしたら、その盤は「中断」になります（作業用の領域は消えますが、下書きは残ります）。盤を入れて「取り込み直す」を押してください
- ドライブの読み取りオフセットは AccurateRip のドライブ表から決め、照合で見つかった値は学習して state の `cd/offsets.json` に覚えます。吸い出しの設定（FLAC の圧縮レベルなど）はサーバの値で、「ライブラリを更新」を押したときに写します（一度も更新していなければサーバの既定値）

環境変数 `SPINDLE_AGENT_CD_PARANOIA` / `SPINDLE_AGENT_FLAC` で、それぞれのコマンドのパスを指定できます（無ければ PATH から探します）。

まだ確かめていないこと: 新しい画面の実ブラウザでの操作と、実機のドライブで `spindle-agent ui` から取り込む通しです（吸い出しの中核は実機で確かめ、取り込みの段はフェイクで確かめました）。

### その他のコマンド

```
spindle-agent pair --adopt <URL> <コード> [--insecure-http]
spindle-agent status
spindle-agent resolve <op_id> (--delete-track <persistent_id> | --no-copy-created)
spindle-agent abandon
spindle-agent drive [--eject]
```

- `pair --adopt`: サーバの DB を失った後、この Mac の保存先を新しい登録へ引き継ぎます（上記）
- `status`: 登録状況と、保留中の操作を表示します
- `resolve`: 保留した追加の操作を解決します。`sync` が表示した候補を見て、`--delete-track` でその曲を spindle の複製として消すか、複製は作られなかったときに `--no-copy-created` で add の意図を捨てます
- `abandon`: 開いている計画を破棄します。保留中の操作が無いときだけ送れます
- `drive`: Mac の光学ドライブの状態・型番・AccurateRip の表のオフセット・TOC・MusicBrainz Disc ID・ISRC・MCN を表示します（確認用）。`--eject` で排出します

## 置き場所

| もの | 場所 |
|---|---|
| state | `~/Library/Application Support/spindle-agent` |
| トークン | Keychain（サービス `spindle-agent`、アカウント `token`） |
| root（曲の置き場） | `~/Music/spindle`（起動時にシンボリックリンクを解いたパスにする） |
| ライブラリの写し | state の `catalog.json` と `thumbs/<sha256>.webp`（消しても次の「ライブラリを更新」で戻る） |
| 取り込んだ盤（未送信） | state の `rips/<盤の id>/`（`disc.json`・`draft.json`・成果物の世代 `a<N>/`・作業用 `tmp/`）。消すと送る前の取り込みが失われます |
| 学習したオフセット・吸い出しの設定 | state の `cd/offsets.json`・`cd/rip-settings.json` |

root の下に `.spindle-device` と、バッチ中だけ `.moving/` ができます。root の中を手で並べ替えないでください。

ミュージック.app は曲の場所をシンボリックリンクを解いたパスで持つので、エージェントも root（とまだ無い部分の手前の、在る祖先）をシンボリックリンクを解いて扱います。`~/Music` や `~/Music/spindle` 自体がリンクでも構いません。root の**中**のリンクは辿りません（下記）。起動した後で root やその途中のフォルダがリンクに差し替えられたときは止まります。

## 困ったとき

- **コピー設定が ON で止まった**: 設定 > ファイル で「ファイルを［ミュージック］フォルダにコピー」を切り、`sync` し直します。できてしまった複製の track は、通常の削除経路でエージェントが消してから止まります。メディアフォルダ側に残った複製ファイルは、ミュージック.app で確認して消してください
- **重複で止まった**（「管理外と衝突」、または移動の行き先に管理外のファイルがある）: エージェントは管理外のファイルを上書きしません。該当のファイルを別の場所へ移してから `sync` し直します。追加の途中で止まったときは `sync` が候補を表示するので、案内に従って `resolve` します
- **「上書きしない rename」に対応していないと言われた**: `~/Music/spindle` が一部のネットワーク共有などの、上書きしない rename に対応しないファイルシステムにあります。管理外のファイルを上書きしないことを保証できないので止まります。Mac の内蔵ディスクなどのローカルのボリューム（APFS）へ移してください
- **symlink で止まった**: root の下のシンボリックリンクは辿りません。`~/Music/spindle` の中のリンクを実体に置き換えるか外してください
- **メディアフォルダで止まった**: ミュージックのメディアフォルダが `~/Music/spindle` か、それを含むフォルダ（`~/Music` など）になっています。ミュージック > 設定 > ファイル の「ミュージックメディアフォルダの場所」を `~/Music/spindle` を含まない別のフォルダに変えてから、やり直します
- **ssh 越しで Keychain が使えない**（`User interaction is not allowed`）: ssh のセッションではログイン Keychain に触れません。Mac の Terminal.app で実行するか、環境変数 `SPINDLE_AGENT_SECRETS=file` を付けてトークンを state のディレクトリのファイル（0600）に置きます。pair はコードを使う前にこれを確かめて止まるので、同じコードでやり直せます。`SPINDLE_AGENT_SECRETS=file` は pair の後も毎回付けてください
- **「トークンがありません」で止まった**: pair をまだしていないか、pair のときと `SPINDLE_AGENT_SECRETS` の指定が違います。同じ指定で実行するか、pair し直します
- **ミュージック.app が応答しない**: `osascript` は 1 回 120 秒で打ち切ります（プレイリストの中身の入れ替えだけは曲数に応じて延ばします。1 曲あたり 100 ms）。ミュージック.app を起動して落ち着いてから `sync` し直します。途中で止まっても、次の `sync` が回復して続きを行います
- **「Cloudflare Access のログインが必要です」で止まった**: LAN 外から接続していて、サーバの手前の Cloudflare Access に止められています。表示された `cloudflared access login <URL>` を実行してログインし、もう一度実行します。`cloudflared` が無い、または見つからないと言われたら、インストールするか `SPINDLE_AGENT_CLOUDFLARED` にパスを指定します。ログイン済みでも止まるときは、期限切れの可能性があるので同じコマンドでログインし直します

環境変数 `SPINDLE_AGENT_STATE_DIR` / `SPINDLE_AGENT_ROOT` で state と root の場所を変えられます（試験用）。
