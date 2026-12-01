//! Inbox の件の再判定（`inbox_rejudge` ジョブの本体）。承認前（pending）の件の YouTube 由来の曲を
//! メタデータプラグインに問い合わせ直し、タグ・ファイル名・置き場所・サイドカーを初回の取り込みと
//! 同じ形に書き直す。
//!
//! ```text
//! 件     pending でなければ NotPending。下書き（inbox_items.draft）を消す
//! 対象   サイドカーに source = youtube の項がある音声ファイル（名前順）。項の名前のファイルが無ければ、
//!        項を持たないファイルのうち SOURCE_URL が項の url と同じもの（前回の途中で名前を変えた後に落ちた）。
//!        それも無い項は消す（前回の移動で宛先の項を書いて元を消した後、元の項を消す前に落ちた残り）
//! 1 曲   Item（項の item か yt-dlp の dump）→ judge → 件がまだ pending か → タグ → 宛先（移動の規則）→
//!        新しい名前 → tmp に写してタグ → RENAME_NOREPLACE（同名は SOURCE_URL が同じときだけ自分の
//!        成果物）→ サイドカー → 元を unlink
//! 仕上げ ディレクトリ（新しく作った親を含む）を fsync して inbox ジョブを投入。途中で止まっても、
//!        書いた曲があれば投入する
//! ```
//!
//! 曲ごとに独立に失敗させ（理由はサイドカーの項の `rejudge_error`）、他の曲は続ける。どこで落ちても、
//! もう一度で同じ応答から同じ状態に収束する（冪等）。行はキャッシュで、走査が作り直す（D-68）

use std::collections::{HashMap, HashSet};

use tokio_util::sync::CancellationToken;

use crate::db::inbox::{self as dbinbox, ItemState};
use crate::domain::relpath::{canonical_key, RelPath};
use crate::domain::tags::{write_tag_changes, Codec, TagChange};
use crate::fsroot::{copy_attrs, FileKind, FsError, RootDir};
use crate::import::sidecar::{FileEntry, Sidecar, SidecarError};
use crate::import::ytmusic::downloader::{
    dump_video, inbox_dir, inbox_file_name_for, is_own_product, judge, plugin_tag_keys,
    subscription_target, tag_changes_for, DownloadError, DownloaderEnv, SUBDIR, UNMATCHED_DIR,
};
use crate::import::ytmusic::metadata::SOURCE_URL_KEY;
use crate::import::ytmusic::{Item, Track};

/// 再判定の結果
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RejudgeReport {
    /// 対象の曲数
    pub total: usize,
    /// 判定し直して書いた曲数（移せなかった曲を含む）
    pub rejudged: usize,
    /// (元のファイル名, 移動先の rel_path)
    pub moved: Vec<(String, RelPath)>,
    /// (ファイル名, 理由)
    pub failed: Vec<(String, String)>,
    /// (ファイル名, 移動先の件の state)
    pub not_moved: Vec<(String, String)>,
    /// ファイルが無いので消したサイドカーの項（前回の移動の途中で落ちた残り）
    pub dropped: Vec<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum RejudgeError {
    /// 件が無い・pending でない（途中で外れたら、それまでの曲は書いたまま止める）
    #[error("{0}")]
    NotPending(String),
    #[error(transparent)]
    Download(#[from] DownloadError),
}

impl From<crate::db::DbError> for RejudgeError {
    fn from(e: crate::db::DbError) -> Self {
        RejudgeError::Download(e.into())
    }
}

impl From<FsError> for RejudgeError {
    fn from(e: FsError) -> Self {
        RejudgeError::Download(e.into())
    }
}

/// 件 `item_id` を判定し直す。`progress` には曲を 1 つ終えるたびに (done, total) を送る
pub async fn rejudge_item(
    env: &DownloaderEnv,
    item_id: i64,
    token: &CancellationToken,
    progress: &tokio::sync::watch::Sender<(usize, usize)>,
) -> Result<RejudgeReport, RejudgeError> {
    let item = ensure_pending(env, item_id).await?;
    // 補正の下書きは提案でタグより勝つので、判定結果で置き換えるために消す（ユーザの判断）
    if !env
        .db
        .write(move |c| dbinbox::clear_pending_draft(c, item_id))
        .await?
    {
        return Err(RejudgeError::NotPending(format!(
            "件 {item_id} が承認前でなくなった"
        )));
    }
    let dir = RelPath::parse(&item.rel_dir)
        .map_err(|e| DownloadError::Fatal(format!("件のディレクトリが不正: {e}")))?;
    let (targets, stale) = targets(&env.inbox, &dir)?;
    let total = targets.len();
    progress.send_replace((0, total));
    let mut report = RejudgeReport {
        total,
        ..RejudgeReport::default()
    };
    if !stale.is_empty() {
        report.dropped = drop_stale_entries(env, &dir, &stale)
            .await
            .map_err(sidecar_failed)?;
    }
    let mut touched: Vec<Option<RelPath>> = vec![Some(dir.clone())];
    let result = rejudge_targets(
        env,
        item_id,
        &dir,
        targets,
        token,
        progress,
        &mut report,
        &mut touched,
    )
    .await;
    // 途中で止まっても（キャンセル・件が承認された等）、書き換えた曲があれば走査に見せる（行はキャッシュ）
    let wrote = report.rejudged > 0 || !report.failed.is_empty() || !report.dropped.is_empty();
    if result.is_ok() || wrote {
        if let Err(e) = finish(env, &touched).await {
            if result.is_ok() {
                return Err(e);
            }
            tracing::warn!(item_id, error = %e, "止まった再判定の仕上げに失敗した");
        }
    }
    result?;
    tracing::info!(
        item_id,
        total,
        rejudged = report.rejudged,
        moved = report.moved.len(),
        failed = report.failed.len(),
        "Inbox の件を判定し直した"
    );
    Ok(report)
}

/// 対象の曲を順に判定し直す。止まる（キャンセル・件が pending でなくなった・サイドカーを書けない）と
/// それまでの曲は書いたまま Err。書いた曲は `report` に、fsync するディレクトリは `touched` に積む
#[allow(clippy::too_many_arguments)]
async fn rejudge_targets(
    env: &DownloaderEnv,
    item_id: i64,
    dir: &RelPath,
    targets: Vec<Target>,
    token: &CancellationToken,
    progress: &tokio::sync::watch::Sender<(usize, usize)>,
    report: &mut RejudgeReport,
    touched: &mut Vec<Option<RelPath>>,
) -> Result<(), RejudgeError> {
    let total = targets.len();
    for (i, target) in targets.into_iter().enumerate() {
        if token.is_cancelled() {
            return Err(DownloadError::Cancelled.into());
        }
        // 待っている間に人が承認した等。続けると走査が承認を pending に戻してしまう
        ensure_pending(env, item_id).await?;
        let Target {
            entry_name,
            file_name,
            mut entry,
        } = target;
        match rejudge_track(
            env,
            item_id,
            dir,
            &file_name,
            &entry_name,
            &mut entry,
            token,
            touched,
        )
        .await
        {
            Ok(done) => {
                report.rejudged += 1;
                if let Some(to) = done.moved {
                    touch(touched, to.parent());
                    report.moved.push((file_name, to));
                } else if let Some(state) = done.not_moved {
                    report.not_moved.push((file_name, state));
                }
            }
            Err(TrackError::Abort(e)) => return Err(e),
            Err(TrackError::Failed(reason)) => {
                tracing::warn!(item_id, file = %file_name, reason, "再判定できない");
                entry.rejudge_error = Some(reason.clone());
                report.failed.push((file_name, reason));
                update_sidecar(env, dir, None, None, Some((&entry_name, entry)))
                    .await
                    .map_err(sidecar_failed)?;
            }
        }
        progress.send_replace((i + 1, total));
    }
    Ok(())
}

/// 仕上げ: 書いたディレクトリ（`None` は root）を fsync して inbox の走査を投入する
async fn finish(env: &DownloaderEnv, touched: &[Option<RelPath>]) -> Result<(), RejudgeError> {
    for d in touched {
        env.inbox.fsync_dir(d.as_ref())?;
    }
    env.jobs
        .enqueue(crate::jobs::handlers::inbox::new_inbox_job())
        .await
        .map_err(DownloadError::from)?;
    Ok(())
}

/// fsync するディレクトリに足す（同じものは 1 つ）
fn touch(touched: &mut Vec<Option<RelPath>>, d: Option<RelPath>) {
    let key = d.as_ref().map(RelPath::key);
    if !touched.iter().any(|t| t.as_ref().map(RelPath::key) == key) {
        touched.push(d);
    }
}

/// `dir` とその祖先のうち、まだ無いディレクトリ（浅い順）
fn missing_dirs(root: &RootDir, dir: &RelPath) -> Vec<RelPath> {
    let mut out = Vec::new();
    let mut prefix: Option<RelPath> = None;
    for name in dir.components() {
        let p = match &prefix {
            Some(p) => p.join(name),
            None => RelPath::parse(name),
        };
        let Ok(p) = p else {
            break;
        };
        if root.stat(&p).is_err() {
            out.push(p.clone());
        }
        prefix = Some(p);
    }
    out
}

/// 件を読み、pending でなければ NotPending
async fn ensure_pending(env: &DownloaderEnv, item_id: i64) -> Result<dbinbox::Item, RejudgeError> {
    match env.db.read(move |c| dbinbox::get(c, item_id)).await? {
        None => Err(RejudgeError::NotPending(format!("件 {item_id} が無い"))),
        Some(it) if it.state != ItemState::Pending => Err(RejudgeError::NotPending(format!(
            "件 {item_id} が承認前でない（{}）",
            it.state.as_str()
        ))),
        Some(it) => Ok(it),
    }
}

/// 再判定する曲 1 つ
struct Target {
    /// サイドカーの項の名前
    entry_name: String,
    /// 実際のファイル名（ふつうは項の名前と同じ）
    file_name: String,
    entry: FileEntry,
}

/// 件のディレクトリの対象の曲（項の名前順）と、ファイルが見つからない項の名前
fn targets(root: &RootDir, dir: &RelPath) -> Result<(Vec<Target>, Vec<String>), RejudgeError> {
    let Some(sidecar) = Sidecar::read(root, dir).map_err(sidecar_failed)? else {
        return Ok((Vec::new(), Vec::new()));
    };
    let audio: Vec<String> = root
        .read_dir(Some(dir))?
        .into_iter()
        .filter(|e| e.kind == FileKind::File)
        .filter_map(|e| e.name.into_string().ok())
        .filter(|n| {
            !n.starts_with('.')
                && n.rsplit_once('.')
                    .and_then(|(_, ext)| Codec::from_extension(ext))
                    .is_some()
        })
        .collect();
    let by_key: HashMap<String, &String> = audio.iter().map(|n| (canonical_key(n), n)).collect();
    let entry_keys: HashSet<String> = sidecar.files.keys().map(|n| canonical_key(n)).collect();
    let mut claimed: HashSet<String> = HashSet::new();
    let mut out = Vec::new();
    let mut stale = Vec::new();
    for (name, entry) in &sidecar.files {
        if entry.source != "youtube" {
            continue;
        }
        let file = match by_key.get(&canonical_key(name)) {
            Some(f) => Some((*f).clone()),
            // 前回の途中（新しい名前に置いて元を消した後、サイドカーの前）に落ちた
            None => entry.url.as_deref().and_then(|url| {
                audio
                    .iter()
                    .filter(|f| {
                        let k = canonical_key(f);
                        !entry_keys.contains(&k) && !claimed.contains(&k)
                    })
                    .find(|f| dir.join(f).is_ok_and(|r| is_own_product(root, &r, url)))
                    .cloned()
            }),
        };
        let Some(file_name) = file else {
            stale.push(name.clone());
            continue;
        };
        claimed.insert(canonical_key(&file_name));
        out.push(Target {
            entry_name: name.clone(),
            file_name,
            entry: entry.clone(),
        });
    }
    Ok((out, stale))
}

/// ファイルが無い項（`names`）をサイドカーから消し、消した名前を返す。ytdl はファイルを置いてから項を
/// 足すので、ファイルの無い項は前回の移動の途中（宛先の項を書いて元を消した後、元の項を消す前）に
/// 落ちた残りか、人が消したファイルの項。どちらも消してよい（宛先の項は先に書いてある）。鍵の中で
/// ファイルがまだ無いことを確かめ直す
async fn drop_stale_entries(
    env: &DownloaderEnv,
    dir: &RelPath,
    names: &[String],
) -> Result<Vec<String>, SidecarError> {
    let (dir, names) = (dir.clone(), names.to_vec());
    env.with_sidecar_lock(move |inbox| {
        let Some(mut s) = Sidecar::read(inbox, &dir)? else {
            return Ok(Vec::new());
        };
        let mut dropped = Vec::new();
        for name in &names {
            let missing = dir
                .join(name)
                .is_ok_and(|r| matches!(inbox.stat(&r), Err(FsError::NotFound)));
            if missing && s.files.remove(name).is_some() {
                tracing::info!(dir = %dir, name, "サイドカーの項のファイルが無いので項を消す");
                dropped.push(name.clone());
            }
        }
        if !dropped.is_empty() {
            s.write(inbox, &dir)?;
        }
        Ok(dropped)
    })
    .await
}

/// 1 曲の成功
struct TrackDone {
    /// 別の件へ移した先
    moved: Option<RelPath>,
    /// 移すはずが移せなかった（移動先の件の state）
    not_moved: Option<String>,
}

enum TrackError {
    /// その曲だけの失敗（他の曲は続ける）
    Failed(String),
    /// ジョブごと止める（キャンセル）
    Abort(RejudgeError),
}

impl From<DownloadError> for TrackError {
    fn from(e: DownloadError) -> Self {
        match e {
            DownloadError::Cancelled => TrackError::Abort(DownloadError::Cancelled.into()),
            other => TrackError::Failed(other.to_string()),
        }
    }
}

impl From<FsError> for TrackError {
    fn from(e: FsError) -> Self {
        TrackError::Failed(e.to_string())
    }
}

impl From<crate::db::DbError> for TrackError {
    fn from(e: crate::db::DbError) -> Self {
        TrackError::Failed(e.to_string())
    }
}

impl From<SidecarError> for TrackError {
    fn from(e: SidecarError) -> Self {
        TrackError::Failed(format!("spindle-inbox.json を更新できない: {e}"))
    }
}

/// 1 曲を判定し直して書く。`entry` は yt-dlp で取り直した `item` を書き足したもの（失敗の記録に使う）
#[allow(clippy::too_many_arguments)]
async fn rejudge_track(
    env: &DownloaderEnv,
    item_id: i64,
    dir: &RelPath,
    file_name: &str,
    entry_name: &str,
    entry: &mut FileEntry,
    token: &CancellationToken,
    touched: &mut Vec<Option<RelPath>>,
) -> Result<TrackDone, TrackError> {
    let current = dir
        .join(file_name)
        .map_err(|e| TrackError::Failed(e.to_string()))?;
    // 1. Item（既存の曲には無いので、初回の手順 1 と同じ引数で取り直す）
    let item: Item = match &entry.item {
        Some(i) => i.clone(),
        None => {
            let url = entry
                .url
                .clone()
                .ok_or_else(|| TrackError::Failed("サイドカーの項に URL が無い".into()))?;
            let item = dump_video(env, &url, token).await?.item();
            entry.item = Some(item.clone());
            item
        }
    };
    // 2. 購読（消えていれば None）と判定
    let subscription = match entry.subscription_id {
        Some(id) => env.db.read(move |c| subscription_target(c, id)).await?,
        None => None,
    };
    let judged = judge(env, &item, subscription.as_ref(), token).await?;
    // yt-dlp・プラグインを待つ間に人が承認した等。書く前に確かめ直す（曲の前の確認だけでは遅い）
    ensure_pending(env, item_id)
        .await
        .map_err(TrackError::Abort)?;
    let from_subscription = entry.subscription_id.is_some();
    let ok = judged.verdict == "ok";
    // 3. / 4. タグを書くか。skip（購読でない）と「購読が消えて ok でない」は触らない
    let rewrite =
        subscription.is_some() || !(judged.verdict == "skip" || (from_subscription && !ok));
    let track = judged.track.as_ref().filter(|_| rewrite);
    let changes = if rewrite {
        rejudge_tag_changes(track, &item.title, entry.plugin_tags.as_deref())
    } else {
        Vec::new()
    };
    let plugin_tags = if !rewrite {
        entry.plugin_tags.clone()
    } else {
        track.filter(|_| ok).map(plugin_tag_keys)
    };
    // 移動の規則: 判定（ok か否か）と今の置き場所（受け皿か件のディレクトリか）が食い違うときだけ移す。
    // 置き場所はサイドカーの前回の判定でなく実際のディレクトリで見る（移せなかった曲を次で移せる）。
    // 購読由来は移さない。ok のまま宛先だけ違っても移さない
    let mut not_moved = None;
    let mut dest = dir.clone();
    if rewrite && !from_subscription && ok == in_unmatched_dir(dir) {
        let channel = entry.channel.as_deref().unwrap_or(&item.channel);
        let d = inbox_dir(track, channel).map_err(TrackError::Failed)?;
        if d.key() != dir.key() {
            let key = d.key();
            match env
                .db
                .read(move |c| dbinbox::find_by_dir_key(c, &key))
                .await?
            {
                Some(it) if it.state != ItemState::Pending => {
                    not_moved = Some(it.state.as_str().to_owned());
                }
                _ => dest = d,
            }
        }
    }
    let moved = dest.key() != dir.key();
    // 5. 新しい名前（タグを触らないなら名前も変えない）
    let new_name = match (rewrite, track) {
        (true, Some(t)) => inbox_file_name_for(&item, &t.title),
        (true, None) => inbox_file_name_for(&item, &item.title),
        (false, _) => file_name.to_owned(),
    };
    let target = dest
        .join(&new_name)
        .map_err(|e| TrackError::Failed(e.to_string()))?;
    // 大文字小文字・正規化だけの違いは同じファイル（置き換える）
    let in_place = target.key() == current.key();
    let final_rel = if in_place { current.clone() } else { target };
    if !(changes.is_empty() && in_place) {
        if moved {
            // 新しく作ったディレクトリは、その項を持つ親も fsync する
            let created = missing_dirs(&env.inbox, &dest);
            env.inbox.create_dir_all(&dest)?;
            for c in created {
                touch(touched, c.parent());
            }
        }
        let url = entry.url.as_deref().or(item.url.as_deref()).unwrap_or("");
        place(&env.inbox, &current, &dest, &final_rel, &changes, url)?;
    }
    // 6. サイドカー（件の category は判定の値。無くなったら消す。語彙に無ければ足す）。タグを触らない
    //    判定（skip 等）では category も触らない
    let category = track.and_then(|t| t.category.clone());
    let set_category = rewrite.then_some(category.as_deref());
    if let Some(cat) = category.clone() {
        env.db
            .write(move |c| crate::db::categories::ensure(c, &cat).map(|_| ()))
            .await?;
    }
    let new_entry = FileEntry {
        verdict: judged.verdict.clone(),
        message: judged.message.clone(),
        plugin_version: judged.plugin_version.clone(),
        judged_at: Some(crate::db::now_epoch()),
        plugin_tags,
        item: Some(item),
        rejudge_error: None,
        ..entry.clone()
    };
    let final_name = final_rel.file_name().to_owned();
    if moved {
        // 宛先の項を先に書く（元を消した後に落ちても、宛先は自分の成果物として揃っている）
        update_sidecar(
            env,
            &dest,
            set_category,
            None,
            Some((&final_name, new_entry)),
        )
        .await?;
        unlink_if_exists(&env.inbox, &current)?;
        update_sidecar(env, dir, None, Some(entry_name), None).await?;
    } else {
        // 元を先に消す（サイドカーの前に落ちても、次の実行が SOURCE_URL で新しい名前を拾う）
        if !in_place {
            unlink_if_exists(&env.inbox, &current)?;
        }
        update_sidecar(
            env,
            dir,
            set_category,
            Some(entry_name),
            Some((&final_name, new_entry)),
        )
        .await?;
    }
    tracing::info!(from = %current, to = %final_rel, verdict = judged.verdict, "判定し直した");
    Ok(TrackDone {
        moved: moved.then_some(final_rel),
        not_moved,
    })
}

/// `dir` が判定できなかったものの受け皿（`youtube/_unmatched/...`）か
fn in_unmatched_dir(dir: &RelPath) -> bool {
    let mut c = dir.components().map(canonical_key);
    c.next() == Some(canonical_key(SUBDIR)) && c.next() == Some(canonical_key(UNMATCHED_DIR))
}

/// 再判定で書くタグ: TITLE / ARTIST / ALBUM / ALBUMARTIST / DATE（今回無ければ削除）+ 応答の追加タグ +
/// 前回書いた追加タグ（`recorded`）のうち今回無いもの（削除）。SOURCE_URL / TRACKNUMBER / PICTURE は
/// 触らない。`track` が None なら TITLE を動画タイトルに戻す（初回の未判定と同じ形）
fn rejudge_tag_changes(
    track: Option<&Track>,
    video_title: &str,
    recorded: Option<&[String]>,
) -> Vec<TagChange> {
    let mut changes: Vec<TagChange> = tag_changes_for(track, video_title, "", None)
        .into_iter()
        .filter(|c| c.key != SOURCE_URL_KEY)
        .collect();
    let removed = ["TITLE", "ARTIST", "ALBUM", "ALBUMARTIST", "DATE"]
        .into_iter()
        .map(str::to_owned)
        .chain(recorded.unwrap_or_default().iter().cloned());
    for key in removed {
        if !changes.iter().any(|c| c.key.eq_ignore_ascii_case(&key)) {
            changes.push(TagChange { key, values: None });
        }
    }
    changes
}

/// `current` を `dest` の tmp へ写してタグを書き、`final_rel` に置く。`final_rel` が `current` なら
/// 置き換え、違えば `RENAME_NOREPLACE`（同名があれば SOURCE_URL が `url` のときだけ自分の成果物 =
/// 前回の途中として置き換える）。元のファイルは消さない
fn place(
    root: &RootDir,
    current: &RelPath,
    dest: &RelPath,
    final_rel: &RelPath,
    changes: &[TagChange],
    url: &str,
) -> Result<(), TrackError> {
    let mut from = root.open_file(current)?;
    // 移動先の親が空になって片付けられる途中でも作り直して tmp を作る（§7.8 の空になった親の片付け）
    let (tmp_rel, mut tmp) = root.create_tmp_in(dest)?;
    let ext = current.file_name().rsplit_once('.').map(|(_, e)| e);
    let written = (|| -> Result<(), String> {
        std::io::copy(&mut from, &mut tmp).map_err(|e| e.to_string())?;
        copy_attrs(&from, &tmp).map_err(|e| e.to_string())?;
        write_tag_changes(&mut tmp, ext, changes, None)
            .map_err(|e| format!("タグを書けない: {e}"))?;
        tmp.sync_all().map_err(|e| e.to_string())
    })();
    let placed = written.and_then(|()| {
        if final_rel.key() == current.key() {
            return root
                .replace_file(&tmp_rel, final_rel)
                .map_err(|e| e.to_string());
        }
        match root.rename_noreplace(&tmp_rel, final_rel) {
            Ok(()) => Ok(()),
            Err(FsError::Exists) if !url.is_empty() && is_own_product(root, final_rel, url) => {
                tracing::info!(path = %final_rel, "前回の途中で置いた自分の成果物を置き換える");
                root.replace_file(&tmp_rel, final_rel)
                    .map_err(|e| e.to_string())
            }
            Err(FsError::Exists) => Err(format!(
                "移動先に同名で別の内容のファイルがある: {final_rel}"
            )),
            Err(e) => Err(e.to_string()),
        }
    });
    if let Err(e) = placed {
        let _ = root.unlink(&tmp_rel);
        return Err(TrackError::Failed(e));
    }
    Ok(())
}

fn unlink_if_exists(root: &RootDir, rel: &RelPath) -> Result<(), FsError> {
    match root.unlink(rel) {
        Ok(()) | Err(FsError::NotFound) => Ok(()),
        Err(e) => Err(e),
    }
}

/// `dir` のサイドカーを読んで、`remove` の項を消し、`insert` の項を足して書く。`category` が `Some` なら
/// 件の category もその値（`None` なら消す）にし、`None` なら触らない。読んでから書くまでサイドカーの
/// 鍵を持つ（並んで走る ytdl の項を消さない）
async fn update_sidecar(
    env: &DownloaderEnv,
    dir: &RelPath,
    category: Option<Option<&str>>,
    remove: Option<&str>,
    insert: Option<(&str, FileEntry)>,
) -> Result<(), SidecarError> {
    let dir = dir.clone();
    let category = category.map(|c| c.map(str::to_owned));
    let remove = remove.map(str::to_owned);
    let insert = insert.map(|(n, e)| (n.to_owned(), e));
    env.with_sidecar_lock(move |inbox| {
        let mut s = Sidecar::read(inbox, &dir)?.unwrap_or_default();
        if let Some(c) = category {
            s.category = c;
        }
        if let Some(name) = remove {
            s.files.remove(&name);
        }
        if let Some((name, entry)) = insert {
            s.files.insert(name, entry);
        }
        s.write(inbox, &dir)
    })
    .await
}

fn sidecar_failed(e: SidecarError) -> RejudgeError {
    DownloadError::Failed(anyhow::anyhow!("spindle-inbox.json を扱えない: {e}")).into()
}
