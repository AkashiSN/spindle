//! 照合を通った世代を Inbox の `CD/…` へ公開する（計画 5 Task 4。設計 §5）。
//!
//! サーバの吸い出し（[`crate::cd::place::place_disc`]）と同じ考え方で、隠しディレクトリ（世代のディレクトリ
//! `g<N>`）で全部を組み立ててから 1 回の rename で公開する。走査は `.` で始まるディレクトリを見ないので、
//! 件はタグ・同梱ファイル・サイドカーが揃った状態で現れる。
//!
//! ```text
//! 鍵の中で:
//!  0. 世代が公開済み → AlreadyPublished（冪等）。破棄扱い（abandoned_at）→ Generation。
//!     publishing_to があり g<N> が無い（rename の後・記録の前に落ちた）→ published を記録して AlreadyPublished。
//!     その場所のサイドカーの mac が自分（rip_id と世代）なら target_confirmed: true、確かめられなければ false
//!  1. 検査: 世代、repair_files の後で全部 Verified（でなければ NotComplete。復旧の結果は書く）、
//!     RipEntry の形、TOC・ファイル名・ログの名前がマニフェストと合う、Mac 由来、下書きの検証とハッシュ
//!  2. g<N> の中で: タグ（tmp に複写して書いてから置き換える）→ 前の組み立ての同梱ファイルで今の名前と違う
//!     もの（disc_no・disc_count が変わった）を消す → 同梱ファイル → サイドカー → fsync
//!  3. CD を作る → attempt = 1..=9: その名前の Inbox の DB の行が残っていれば次（`occupied`）→
//!     publishing_to を書く → rename_noreplace（Exists なら次）→
//!     親・受信記録のディレクトリ・Inbox 直下の fsync → published を記録
//! ```
//!
//! tmp はどれも受信記録のディレクトリ（`g<N>` の親）に作る。途中で落ちても `g<N>` に tmp が残らず、
//! 公開の rename で `CD/…` へ持ち込まない（残った `.spindle-tmp-*` は GC が片付ける）。
//! inbox ジョブの投入は API 層が [`PublishOutcome`] の後に行う（どちらの結果でも投入する）

use std::io::Write as _;

use spindle_cd::riplog::{companion_names, is_rip_text_name, RipOrigin};
use spindle_cd::sendproto::{draft_sha256, PublishRequest};

use super::receipt::{
    generation_dir, receipt_dir, with_receipt_staged, Generation, MacRipError, MacRipLocks,
    Published,
};
use super::receive::{check_verified, final_path, repair_files};
use crate::cd::metadata::DiscMetadata;
use crate::cd::place::{inbox_dir, INBOX_CD_DIR};
use crate::cd::toc::Toc;
use crate::domain::relpath::{canonical_key, RelPath};
use crate::domain::tags::{write_flac_tags, TransferTags};
use crate::fsroot::{FileKind, FsError, RootDir};
use crate::import::sidecar::{MacEntry, RipEntryExt as _, Sidecar};

/// 公開先の名前がぶつかったときに試す回数（1 は ` (n)` なし、2〜9 は ` (n)` を付ける）
pub const MAX_ATTEMPTS: u32 = 9;

/// 公開の結果。どちらでも API 層は inbox ジョブを投入する
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PublishOutcome {
    /// この要求で公開した
    Published { rel_dir: RelPath },
    /// 前の要求で公開済み（応答が失われた・rename の後で落ちた再実行）。何も書き換えない
    AlreadyPublished { rel_dir: RelPath },
}

/// [`publish_generation`] の障害注入の位置（テスト用。本番は `&|_| false`）。注入した所で Err を返す
/// （その時点で落ちたのと同じ。それまでに永続化した `publishing_to` は残る）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PublishStep {
    /// タグを書いた後（同梱ファイル・サイドカーの前）
    AfterTags,
    /// 公開の rename の後、published を記録する前
    AfterRename,
}

fn fault_error() -> MacRipError {
    MacRipError::Io(std::io::Error::other("fault"))
}

fn bad(msg: impl Into<String>) -> MacRipError {
    MacRipError::BadRequest(msg.into())
}

/// 公開先（Inbox 相対）。`attempt == 1` は [`inbox_dir`] のまま、2〜9 は最後の要素に ` (<attempt>)` を付ける。
/// `meta` は [`crate::cd::place::place_disc`] と同じく `with_placeholder_titles()` を通したもの
pub fn mac_inbox_dir(toc: &Toc, meta: &DiscMetadata, attempt: u32) -> Result<RelPath, MacRipError> {
    let base = inbox_dir(toc, meta).map_err(|e| bad(e.to_string()))?;
    match attempt {
        1 => Ok(base),
        2..=MAX_ATTEMPTS => {
            let parent = base
                .parent()
                .ok_or_else(|| bad(format!("{} の親が無い", base.as_str())))?;
            Ok(parent.join(&format!("{} ({attempt})", base.file_name()))?)
        }
        _ => Err(bad(format!("公開先の試行の番号が範囲外: {attempt}"))),
    }
}

/// `bytes` を tmp（受信記録のディレクトリ）に書いて fsync し、`dst` を置き換える（何度やっても同じ結果）
fn write_replace(
    inbox: &RootDir,
    tmp_dir: &RelPath,
    dst: &RelPath,
    fill: impl FnOnce(&mut std::fs::File) -> Result<(), MacRipError>,
) -> Result<(), MacRipError> {
    let (tmp, mut file) = inbox.create_tmp(Some(tmp_dir))?;
    let written = (|| -> Result<(), MacRipError> {
        fill(&mut file)?;
        file.sync_all()?;
        inbox.replace_file(&tmp, dst)?;
        Ok(())
    })();
    drop(file);
    if let Err(e) = written {
        match inbox.unlink(&tmp) {
            Ok(()) | Err(FsError::NotFound) => {}
            Err(u) => tracing::warn!("公開の tmp {} を消せない（GC に任せる）: {u}", tmp.as_str()),
        }
        return Err(e);
    }
    Ok(())
}

/// ディレクトリがあるか（無ければ `false`。ディレクトリでない物があれば Err）
fn dir_exists(inbox: &RootDir, rel: &RelPath) -> Result<bool, MacRipError> {
    match inbox.stat(rel) {
        Ok(st) if st.kind == FileKind::Dir => Ok(true),
        Ok(_) => Err(bad(format!("{} がディレクトリでない", rel.as_str()))),
        Err(FsError::NotFound) => Ok(false),
        Err(e) => Err(e.into()),
    }
}

/// 公開の検査（手順 1 の、ファイルの状態以外）。TOC を返す
fn check_request(g: &Generation, req: &PublishRequest) -> Result<Toc, MacRipError> {
    req.rip
        .check()
        .map_err(|e| bad(format!("吸い出しの記録が不正: {e}")))?;
    if req.rip.toc != g.manifest.toc {
        return Err(bad("吸い出しの記録の TOC が送信のマニフェストと合わない"));
    }
    let names: Vec<&str> = g.manifest.files.iter().map(|f| f.name.as_str()).collect();
    if req
        .rip
        .files
        .iter()
        .map(String::as_str)
        .ne(names.iter().copied())
    {
        return Err(bad(
            "吸い出しの記録のファイル名が送信のマニフェストと合わない",
        ));
    }
    let log = companion_names(req.draft.disc_no, req.draft.disc_count).log;
    if req.rip.log != log {
        return Err(bad(format!(
            "吸い出しの記録のログの名前 {:?} が {log:?} でない",
            req.rip.log
        )));
    }
    if !matches!(req.rip.report.origin, Some(RipOrigin::Mac { .. })) {
        return Err(bad("吸い出しの記録が Mac の取り込みのものでない"));
    }
    let toc = Toc::parse(&g.manifest.toc).map_err(|e| bad(format!("TOC を読めない: {e}")))?;
    req.draft
        .validate(&toc)
        .map_err(|e| bad(format!("下書きが不正: {e}")))?;
    if draft_sha256(&req.draft) != req.draft_sha256 {
        return Err(bad("下書きのハッシュが中身と合わない"));
    }
    Ok(toc)
}

/// 手順 2: 世代のディレクトリでタグ・同梱ファイル・サイドカーを書く（何度やっても同じ結果）
fn assemble(
    inbox: &RootDir,
    g: &Generation,
    device_uuid: &str,
    req: &PublishRequest,
    toc: &Toc,
    fault: &dyn Fn(PublishStep) -> bool,
) -> Result<(), MacRipError> {
    let rip_id = g.manifest.rip_id.as_str();
    let tmp_dir = receipt_dir(rip_id)?;
    let gdir = generation_dir(rip_id, g.generation)?;
    let meta = req.draft.with_placeholder_titles();
    for (i, mf) in g.manifest.files.iter().enumerate() {
        let fin = final_path(rip_id, g.generation, &mf.name)?;
        let tags = TransferTags {
            items: meta.tags_for(toc, i),
            pictures: Vec::new(),
        };
        // 照合済みの音声を書きかけで壊さないよう、複写した tmp にタグを書いてから置き換える
        write_replace(inbox, &tmp_dir, &fin, |tmp| {
            let mut src = inbox.open_file(&fin)?;
            std::io::copy(&mut src, tmp)?;
            write_flac_tags(tmp, &tags).map_err(|e| {
                MacRipError::Io(std::io::Error::other(format!(
                    "{} にタグを書けない: {e}",
                    mf.name
                )))
            })
        })?;
    }
    if fault(PublishStep::AfterTags) {
        return Err(fault_error());
    }
    let names = companion_names(req.draft.disc_no, req.draft.disc_count);
    remove_stale_companions(inbox, &gdir, &[&names.cue, &names.toc, &names.log])?;
    for (name, body) in [
        (&names.cue, &req.companions.cue),
        (&names.toc, &req.companions.toc),
        (&names.log, &req.companions.log),
    ] {
        write_replace(inbox, &tmp_dir, &gdir.join(name)?, |f| {
            f.write_all(body.as_bytes())?;
            Ok(())
        })?;
    }
    let mut sidecar = Sidecar::default();
    sidecar.category = req
        .draft
        .category
        .as_deref()
        .map(str::trim)
        .filter(|c| !c.is_empty())
        .map(str::to_owned);
    sidecar.rip = Some(req.rip.clone());
    sidecar.mac = Some(MacEntry {
        rip_id: rip_id.to_string(),
        generation: g.generation,
        device_uuid: device_uuid.to_string(),
        draft: req.draft.clone(),
        draft_rev: 1,
        draft_sha256: req.draft_sha256.clone(),
    });
    let json = sidecar.to_json();
    write_replace(
        inbox,
        &tmp_dir,
        &gdir.join(spindle_cd::sidecar::SIDECAR_NAME)?,
        |f| {
            f.write_all(&json)?;
            Ok(())
        },
    )?;
    inbox.fsync_dir(Some(&gdir))?;
    Ok(())
}

/// 前の組み立て（9 件の衝突で公開できなかった・途中で落ちた）が `g<N>` に書いた同梱ファイルのうち、今の名前
/// （`keep`）と違うものを消す（disc_no・disc_count が変わると `disc.cue` と `disc2.cue` が並んでしまう）。
/// `g<N>` に同梱ファイルの名前（`rip*.log` / `disc*.cue` / `disc*.toc`）で置くのはこのモジュールだけ。
/// 照合済みの `NN.flac` とサイドカー（置き換える）には触れない
fn remove_stale_companions(
    inbox: &RootDir,
    gdir: &RelPath,
    keep: &[&String],
) -> Result<(), MacRipError> {
    let keep: Vec<String> = keep.iter().map(|n| canonical_key(n)).collect();
    let mut removed = false;
    for e in inbox.read_dir(Some(gdir))? {
        let Some(name) = e.name.to_str() else {
            continue;
        };
        if e.kind != FileKind::File
            || !is_rip_text_name(name)
            || keep.contains(&canonical_key(name))
        {
            continue;
        }
        match inbox.unlink(&gdir.join(name)?) {
            Ok(()) | Err(FsError::NotFound) => removed = true,
            Err(err) => return Err(err.into()),
        }
    }
    if removed {
        inbox.fsync_dir(Some(gdir))?;
    }
    Ok(())
}

/// 公開の rename の後のディレクトリの永続化（公開先の親・受信記録のディレクトリ・Inbox 直下）。
/// `parent_may_be_gone`（記録の前に落ちた再実行）なら、公開先の親（`CD/`）が人の操作で移動・削除されて
/// 無くても止めない（同期するものが無いだけ。受信記録のディレクトリと Inbox 直下は必ず同期する）
fn sync_after_rename(
    inbox: &RootDir,
    rip_id: &str,
    to: &RelPath,
    parent_may_be_gone: bool,
) -> Result<(), MacRipError> {
    if let Some(parent) = to.parent() {
        match inbox.fsync_dir(Some(&parent)) {
            Ok(()) => {}
            Err(FsError::NotFound) if parent_may_be_gone => {}
            Err(e) => return Err(e.into()),
        }
    }
    inbox.fsync_dir(Some(&receipt_dir(rip_id)?))?;
    inbox.fsync_dir(None)?;
    Ok(())
}

/// `rel_dir` のサイドカーが世代 `generation` の自分の公開か（読めない・無い・別の件なら `false`）
fn is_own_publication(inbox: &RootDir, rel_dir: &RelPath, rip_id: &str, generation: u32) -> bool {
    match Sidecar::read(inbox, rel_dir) {
        Ok(Some(s)) => s
            .mac
            .is_some_and(|m| m.rip_id == rip_id && m.generation == generation),
        Ok(None) => false,
        Err(e) => {
            tracing::warn!(dir = %rel_dir.as_str(), error = %e, "公開先のサイドカーを読めない");
            false
        }
    }
}

/// 照合を通った世代を公開する（モジュールの説明を見よ）。`device_uuid` は鍵の中で受信記録と照合し、
/// 違えば [`MacRipError::Owner`]。受信記録が無い・世代が最新でない・破棄扱い（`abandoned_at`。公開の途中でも）
/// なら [`MacRipError::Generation`]。全部が照合を通っていなければ [`MacRipError::NotComplete`]
/// （そのときも復旧の結果は書く。積むべき照合の札は次の状態の問い合わせで積み直る）。
///
/// `occupied` は公開先の候補に Inbox の DB の行（状態を問わない。配置済みで 24 時間残る行を含む）があるかを
/// 答える（API 層は鍵の中で DB を引く。鍵 → DB の順）。行が残る名前はディレクトリが無くても使わず
/// ` (n)` へ進む。状態の問い合わせは公開先の `rel_dir_key` で行を引くので、前の件の行を新しい rip の状態として
/// 読まないため（D-124）
#[allow(clippy::too_many_arguments)]
pub fn publish_generation(
    inbox: &RootDir,
    locks: &MacRipLocks,
    rip_id: &str,
    device_uuid: &str,
    req: &PublishRequest,
    now: i64,
    occupied: &dyn Fn(&RelPath) -> Result<bool, MacRipError>,
    fault: &dyn Fn(PublishStep) -> bool,
) -> Result<PublishOutcome, MacRipError> {
    let inner = with_receipt_staged(inbox, locks, rip_id, |cur, saver| {
        let r = cur.as_mut().ok_or(MacRipError::Generation)?;
        if r.device_uuid != device_uuid {
            return Err(MacRipError::Owner);
        }
        let gi = r
            .generations
            .iter()
            .enumerate()
            .max_by_key(|(_, g)| g.generation)
            .map(|(i, _)| i)
            .ok_or(MacRipError::Generation)?;
        let generation = r.generations[gi].generation;
        if generation != req.generation {
            return Err(MacRipError::Generation);
        }
        let gdir = generation_dir(rip_id, generation)?;

        // 0. 公開済み（冪等）
        if let Some(p) = &r.generations[gi].published {
            return Ok(Ok(PublishOutcome::AlreadyPublished {
                rel_dir: RelPath::parse(&p.rel_dir)?,
            }));
        }
        if r.generations[gi].abandoned_at.is_some() {
            return Err(MacRipError::Generation);
        }
        if let Some(to) = r.generations[gi].publishing_to.clone() {
            if !dir_exists(inbox, &gdir)? {
                // g<N> を動かすのは公開の rename だけなので、公開は済んでいる（記録の前に落ちた再実行）。
                // 公開先が消えた・別の件に置き換わっていても、ここで止めると受信中に見え、破棄扱いから
                // 新しい世代（二重の公開）に進みうる。公開済みとして記録し、確かめられたかを残す
                let rel_dir = RelPath::parse(&to)?;
                let confirmed = is_own_publication(inbox, &rel_dir, rip_id, generation);
                if !confirmed {
                    tracing::warn!(
                        rip_id,
                        generation,
                        dir = %to,
                        "公開の rename の後に記録が無く、公開先が自分の公開と確かめられない（公開済みとして記録する）"
                    );
                }
                sync_after_rename(inbox, rip_id, &rel_dir, true)?;
                let g = &mut r.generations[gi];
                g.published = Some(Published {
                    rel_dir: to,
                    published_at: now,
                    target_confirmed: confirmed,
                });
                g.publishing_to = None;
                g.updated_at = now;
                r.updated_at = now;
                return Ok(Ok(PublishOutcome::AlreadyPublished { rel_dir }));
            }
        }

        // 1. 検査（NotComplete は内側の Result で返し、復旧の結果を書く）
        repair_files(inbox, &mut r.generations[gi])?;
        if let Err(e) = check_verified(&r.generations[gi]) {
            return Ok(Err(e));
        }
        let toc = check_request(&r.generations[gi], req)?;

        // 2. 世代のディレクトリで組み立てる
        assemble(inbox, &r.generations[gi], device_uuid, req, &toc, fault)?;

        // 3. CD/… へ 1 回の rename
        let meta = req.draft.with_placeholder_titles();
        inbox.create_dir_all(&RelPath::parse(INBOX_CD_DIR)?)?;
        let mut published_to = None;
        for attempt in 1..=MAX_ATTEMPTS {
            let to = mac_inbox_dir(&toc, &meta, attempt)?;
            if occupied(&to)? {
                continue;
            }
            r.generations[gi].publishing_to = Some(to.as_str().to_string());
            r.updated_at = now;
            saver.save(r)?;
            match inbox.rename_noreplace(&gdir, &to) {
                Ok(()) => {
                    published_to = Some(to);
                    break;
                }
                Err(FsError::Exists) => continue,
                Err(e) => return Err(e.into()),
            }
        }
        let Some(to) = published_to else {
            // rename はしていない。受け取り済み・照合済みの状態に戻す（Inbox を片付ければ公開し直せる）
            r.generations[gi].publishing_to = None;
            return Ok(Err(bad(format!(
                "Inbox に同じ名前の取り込みが {MAX_ATTEMPTS} 件あります"
            ))));
        };
        if fault(PublishStep::AfterRename) {
            return Err(fault_error());
        }
        sync_after_rename(inbox, rip_id, &to, false)?;
        let g = &mut r.generations[gi];
        g.published = Some(Published {
            rel_dir: to.as_str().to_string(),
            published_at: now,
            target_confirmed: true,
        });
        g.publishing_to = None;
        g.updated_at = now;
        tracing::info!(rip_id, generation, dir = %to.as_str(), "Mac の取り込みを Inbox に置いた");
        Ok(Ok(PublishOutcome::Published { rel_dir: to }))
    })?;
    inner
}
