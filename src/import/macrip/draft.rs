//! Mac の下書き: 提案への重ねと、送った後の更新（計画 5 Task 7。設計 §3、D-125）。
//!
//! ```text
//! 件の実効の下書きは 1 つ: DB の保存済みの下書き（承認で入る inbox_items.draft）があればそれ（merge_saved）、
//!   無くサイドカーに mac があれば「提案 + mac.draft の重ね」（apply_mac_draft）、どちらも無ければ提案
//! 版 = サイドカーの mac.draft_rev。DB の下書きがあるときは「サーバで編集済み」（Mac からは変えられない）
//! Mac からの更新（update_mac_draft）は受信記録の鍵を持ったまま db.transaction の中で（承認と同じ直列化）:
//!   受信記録・サイドカーの device_uuid が要求の端末と違う → Owner（何も書かない）
//!   最新の世代が公開済みでない → NotPublished
//!   件の行に DB の下書きがある → ServerEdited
//!   承認待ちでない（行が pending / failed でない・却下を記録済み・行もディレクトリも無い）→ NotPending
//!     （行が無くても公開先のディレクトリとサイドカーの mac があれば、公開直後・走査の前の承認待ち）
//!   mac.draft_sha256 == 要求の draft_sha256 → Same（応答が失われた後の同じ内容の再送）
//!   mac.draft_rev != base_rev → Conflict（今の版）
//!   ハッシュが中身と合わない・draft.validate(toc) が通らない → BadRequest
//!   それ以外 → サイドカーの mac を { draft, draft_rev + 1, draft_sha256 } にして書く → Updated
//! ```

use spindle_cd::sendproto::{draft_sha256, DraftUpdate};

use super::begin::Placement;
use super::receipt::{MacRipError, Receipt};
use super::status::resolve;
use crate::cd::toc::Toc;
use crate::domain::relpath::{canonical_key, RelPath};
use crate::fsroot::{FsError, RootDir};
use crate::import::inbox::InboxDraft;
use crate::import::sidecar::{MacEntry, RipEntry, Sidecar, SidecarError};

/// Mac の下書きの更新の結果（API: Updated / Same → 200 `{ rev }`、Conflict → 409 `draft_conflict`
/// （本文に `rev`）、ServerEdited → 409 `server_edited`、NotPending → 409 `not_pending`、
/// NotPublished → 409 `not_published`）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DraftOutcome {
    /// 書いた。新しい版
    Updated { rev: u64 },
    /// 同じ内容が届いていた（冪等の再送）。今の版
    Same { rev: u64 },
    /// 要求の基点の版が今の版と違う。今の版
    Conflict { rev: u64 },
    /// サーバで下書きを保存済み（承認した）。Mac からは変えられない
    ServerEdited,
    /// 承認待ちでない（却下・配置済み・行もディレクトリも無い）
    NotPending,
    /// 最新の世代がまだ公開されていない
    NotPublished,
}

/// 空白だけの値を落とす
fn non_empty(v: Option<&str>) -> Option<String> {
    v.map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

/// 提案（`draft`）に Mac の下書き（`mac.draft`）を重ねる。トラックは `entry.files[i]`（`NN.flac`）と
/// 下書きのトラックの basename で結ぶ（`mac.draft.tracks[i]` と同じ順）。`picture` には触れない
/// （CAA の画像の初期値を消さない）。category が語彙に無ければ警告に載せて提案のまま
pub fn apply_mac_draft(
    draft: &mut InboxDraft,
    entry: &RipEntry,
    mac: &MacEntry,
    categories: &[(i64, String)],
    warnings: &mut Vec<String>,
) {
    let m = &mac.draft;
    draft.albumartist = m.album_artist.clone();
    draft.album = m.album.clone();
    draft.date = m.date.clone();
    if m.release_id.is_some() {
        draft.release_id = m.release_id.clone();
    }
    if m.release_group_id.is_some() {
        draft.release_group_id = m.release_group_id.clone();
    }
    if let Some(name) = m.category.as_deref() {
        let key = canonical_key(name);
        match categories.iter().find(|(_, n)| canonical_key(n) == key) {
            Some((_, n)) => draft.category = Some(n.clone()),
            None => warnings.push(format!("Mac の下書きの category が語彙に無い: {name}")),
        }
    }
    let album_tags = [
        ("LABEL", non_empty(m.label.as_deref())),
        ("CATALOGNUMBER", non_empty(m.catalog_number.as_deref())),
        ("BARCODE", non_empty(m.barcode.as_deref())),
    ];
    for (i, file) in entry.files.iter().enumerate() {
        let Some(mt) = m.tracks.get(i) else {
            continue;
        };
        let key = canonical_key(file);
        let Some(t) = draft.tracks.iter_mut().find(|t| {
            let base = t.rel_path.rsplit('/').next().unwrap_or(&t.rel_path);
            canonical_key(base) == key
        }) else {
            continue;
        };
        let title = mt.title.trim();
        if !title.is_empty() {
            t.title = title.to_owned();
        }
        let artist = mt.artist.trim();
        t.artist = if artist.is_empty() || artist == m.album_artist.trim() {
            String::new()
        } else {
            artist.to_owned()
        };
        t.keep_artists = Some(false);
        t.disc_no = u32::from(m.disc_no);
        for (k, v) in &album_tags {
            t.tags.insert((*k).to_owned(), v.clone().map(|v| vec![v]));
        }
    }
}

fn sidecar_error(e: SidecarError) -> MacRipError {
    match e {
        SidecarError::Fs(e) => MacRipError::Fs(e),
        SidecarError::Io(e) => MacRipError::Io(e),
        SidecarError::Json(e) => MacRipError::Json(e),
        e @ SidecarError::Version(_) => MacRipError::Io(std::io::Error::other(e.to_string())),
    }
}

/// 送った後の Mac の下書きの更新。`receipt` は呼び出し側が rip_id の鍵の中で読んだもの、`conn` は
/// 鍵を持ったまま入った `db.transaction` の中のコネクション（承認と同じ直列化。承認は同じトランザクションの
/// 中でサイドカーの版を見る）。規則はモジュールの説明のとおり
pub fn update_mac_draft(
    conn: &rusqlite::Connection,
    inbox: &RootDir,
    device_uuid: &str,
    receipt: &Receipt,
    upd: &DraftUpdate,
) -> Result<DraftOutcome, MacRipError> {
    if receipt.device_uuid != device_uuid {
        return Err(MacRipError::Owner);
    }
    let Some(g) = receipt.latest().filter(|g| g.published.is_some()) else {
        return Ok(DraftOutcome::NotPublished);
    };
    let res = resolve(conn, inbox, g)?;
    if res
        .mac
        .as_ref()
        .is_some_and(|m| m.device_uuid != device_uuid)
    {
        return Err(MacRipError::Owner);
    }
    if res.row.as_ref().is_some_and(|r| r.draft.is_some()) {
        return Ok(DraftOutcome::ServerEdited);
    }
    // Pending は「行が pending / failed で却下の記録なし」か「行が無く公開先のディレクトリがあり却下の記録なし」
    if res.placement != Placement::Pending {
        return Ok(DraftOutcome::NotPending);
    }
    let Some(mac) = res.mac else {
        return Ok(DraftOutcome::NotPending);
    };
    if mac.draft_sha256 == upd.draft_sha256 {
        return Ok(DraftOutcome::Same { rev: mac.draft_rev });
    }
    if mac.draft_rev != upd.base_rev {
        return Ok(DraftOutcome::Conflict { rev: mac.draft_rev });
    }
    if draft_sha256(&upd.draft) != upd.draft_sha256 {
        return Err(MacRipError::BadRequest(
            "下書きのハッシュが中身と合わない".into(),
        ));
    }
    let toc = Toc::parse(&g.manifest.toc)
        .map_err(|e| MacRipError::BadRequest(format!("TOC を読めない: {e}")))?;
    upd.draft
        .validate(&toc)
        .map_err(|e| MacRipError::BadRequest(format!("下書きが不正: {e}")))?;
    let rel = RelPath::parse(&res.rel_dir)?;
    // resolve は読めないサイドカーを「無い」と読むが、ここは書き戻すので壊れていれば止める
    let mut sidecar = Sidecar::read(inbox, &rel)
        .map_err(sidecar_error)?
        .ok_or(MacRipError::Fs(FsError::NotFound))?;
    if sidecar.mac.as_ref() != Some(&mac) {
        // 同じ鍵・同じトランザクションの中なので起きないはず（起きたら書かずに止める）
        return Err(MacRipError::Io(std::io::Error::other(
            "サイドカーの mac が読み直しで変わった",
        )));
    }
    let rev = mac.draft_rev + 1;
    // 件の category はサイドカーの category と mac.draft.category の両方に持つので揃える（公開と同じ）
    sidecar.category = non_empty(upd.draft.category.as_deref());
    sidecar.mac = Some(MacEntry {
        draft: upd.draft.clone(),
        draft_rev: rev,
        draft_sha256: upd.draft_sha256.clone(),
        ..mac
    });
    sidecar.write(inbox, &rel).map_err(sidecar_error)?;
    Ok(DraftOutcome::Updated { rev })
}
