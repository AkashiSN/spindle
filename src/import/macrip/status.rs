//! 送った盤の状態の問い合わせと、却下の記録（計画 5 Task 5。設計 §6）。
//!
//! 状態はファイルを正として決める: 受信記録（`rip.json`）→ 公開先の Inbox の行 → 無ければ Inbox の
//! ディレクトリ → Library の active なトラックの `audio_md5`。DB を失っても、受信記録と Inbox のファイルから
//! 分かること（受信中・Inbox にある・却下を記録済み）は同じ答えを返し、DB が無いと分からないこと
//! （Library に配置済みか）は [`Placement::Unconfirmed`] と答えて破棄と取り違えない。
//!
//! 却下はサーバの DB の外（受信記録の `Generation.rejected_at`）にも残す（[`note_rejection`]）。
//!
//! ```text
//! 書く順序（rip_id の鍵の中。鍵 → DB の順）:
//!   却下・破棄の要求: DB の遷移 → 成功したら rejected_at を入れる
//!   再開:             rejected_at を消す → DB の遷移
//!   破棄の取り消し:   受信記録に触れない（行は rejected に戻るだけ）
//! どちらも途中で止まれば、行が rejected のときだけ状態の問い合わせが入れ直す（補い。同じ鍵の中）
//! ```
//!
//! こうして「rejected_at がある ⇔ 最後に確定した操作が却下」は DB の全損のとき以外は崩れない。

use std::collections::BTreeSet;

use spindle_cd::sendproto::{DraftState, InboxRef, RipManifest, RipStatus, ServerRipState};

use super::begin::Placement;
use super::receipt::{
    with_receipt_guard, Generation, MacRipError, MacRipLocks, Receipt, ReceiptGuard,
};
use super::receive::file_progress;
use crate::db::inbox::{self as dbinbox, Item, ItemState};
use crate::domain::relpath::{canonical_key, RelPath};
use crate::fsroot::{FileKind, FsError, RootDir};
use crate::import::sidecar::{MacEntry, Sidecar};

/// 公開済みの世代を引いた結果（Mac の下書きの更新 [`super::draft`] も同じ規則で引く）
pub(super) struct Resolved {
    pub(super) placement: Placement,
    /// 公開先（Inbox 相対）
    pub(super) rel_dir: String,
    /// 信じてよい公開先の Inbox の行
    pub(super) row: Option<Item>,
    /// 信じてよい公開先のディレクトリがあるか
    pub(super) dir_exists: bool,
    /// 公開先のサイドカーの `mac`（自分の rip_id と世代のものだけ）
    pub(super) mac: Option<MacEntry>,
}

fn bad(msg: impl Into<String>) -> MacRipError {
    MacRipError::BadRequest(msg.into())
}

/// ディレクトリがあるか（無い・ディレクトリでなければ `false`）
fn dir_exists(inbox: &RootDir, rel: &RelPath) -> Result<bool, MacRipError> {
    match inbox.stat(rel) {
        Ok(st) => Ok(st.kind == FileKind::Dir),
        Err(FsError::NotFound) => Ok(false),
        Err(e) => Err(e.into()),
    }
}

/// 公開先のサイドカーの `mac` が世代 `g` の自分の公開なら返す（無い・読めない・別の件なら `None`）
fn own_mac(inbox: &RootDir, rel_dir: &RelPath, g: &Generation) -> Option<MacEntry> {
    match Sidecar::read(inbox, rel_dir) {
        Ok(s) => s
            .and_then(|s| s.mac)
            .filter(|m| m.rip_id == g.manifest.rip_id && m.generation == g.generation),
        Err(e) => {
            tracing::warn!(dir = %rel_dir.as_str(), error = %e, "公開先のサイドカーを読めない");
            None
        }
    }
}

/// マニフェストの PCM の MD5（重複は 1 つにまとめる。バインドする値の列。比べる数はファイル数）
fn manifest_md5s(m: &RipManifest) -> Result<Vec<[u8; 16]>, MacRipError> {
    let mut set = BTreeSet::new();
    for f in &m.files {
        let s = f.pcm_md5.as_bytes();
        if s.len() != 32 {
            return Err(bad(format!("{} の pcm_md5 が不正", f.name)));
        }
        let mut out = [0u8; 16];
        for (i, pair) in s.chunks(2).enumerate() {
            let hi = (pair[0] as char).to_digit(16);
            let lo = (pair[1] as char).to_digit(16);
            match (hi, lo) {
                (Some(h), Some(l)) => out[i] = (h * 16 + l) as u8,
                _ => return Err(bad(format!("{} の pcm_md5 が不正", f.name))),
            }
        }
        set.insert(out);
    }
    Ok(set.into_iter().collect())
}

/// Library の active なトラックに、マニフェストのファイル数と同じ数の異なる `audio_md5` があるか。
/// 同じ PCM のトラックを含む盤は数が足りず、ここでは決めない（Unconfirmed。送り直しも断る安全側）
///
/// begin も受信記録が無い（世代が無い）ときにこれで二重の送信を断る（受信記録の GC の後・SMB でのリネームの後に
/// 同じ盤をもう一度 Inbox に入れない。D-124）
pub fn library_has_manifest(
    conn: &rusqlite::Connection,
    m: &RipManifest,
) -> Result<bool, MacRipError> {
    let md5s = manifest_md5s(m)?;
    if md5s.is_empty() {
        return Ok(false);
    }
    Ok(dbinbox::active_md5_count(conn, &md5s)? == m.files.len())
}

pub(super) fn resolve(
    conn: &rusqlite::Connection,
    inbox: &RootDir,
    g: &Generation,
) -> Result<Resolved, MacRipError> {
    let p = g.published.as_ref().ok_or(MacRipError::NotPublished)?;
    let rel = RelPath::parse(&p.rel_dir)?;
    let mac = own_mac(inbox, &rel, g);
    // 公開先が自分のものと確かめられていない世代では、サイドカーが自分のものと合うときだけ行・ディレクトリを信じる
    let trusted = p.target_confirmed || mac.is_some();
    let (row, dir) = if trusted {
        (
            dbinbox::find_by_dir_key(conn, &canonical_key(rel.as_str()))?,
            dir_exists(inbox, &rel)?,
        )
    } else {
        (None, false)
    };
    let rejected = g.rejected_at.is_some();
    let placement = match row.as_ref().map(|r| r.state) {
        // 行を rejected_at より優先する（再開の後にしか起きない）
        Some(ItemState::Approved | ItemState::Placing) => Placement::Approved,
        Some(ItemState::Placed) => Placement::Placed,
        Some(ItemState::Rejected) => Placement::Discarded,
        // DB を失って走査が行を pending で作り直した（DB が生きていれば書く順序によりこの組み合わせは起きない）
        Some(ItemState::Pending | ItemState::Failed) if rejected => Placement::Discarded,
        Some(ItemState::Pending | ItemState::Failed) => Placement::Pending,
        // 行が無くディレクトリが Inbox にある: 走査の前（却下を記録していれば破棄）。まだ Inbox にあるので
        // Library に同じ音声があっても配置済みではない
        None if dir && rejected => Placement::Discarded,
        None if dir => Placement::Pending,
        // 行もディレクトリも無い: Library の証拠を rejected_at より先に見る（DB を失った後の走査で
        // 作り直された行が承認・配置され、行が期限で消えた盤を破棄と読まない）
        None if library_has_manifest(conn, &g.manifest)? => Placement::Placed,
        None if rejected => Placement::Discarded,
        None => Placement::Unconfirmed,
    };
    Ok(Resolved {
        placement,
        rel_dir: p.rel_dir.clone(),
        row,
        dir_exists: dir,
        mac,
    })
}

/// 公開済みの世代 `g` の今の状態（begin の再送の判定に使う。受信記録の鍵の中で呼ぶ）。
/// 公開していない世代なら [`MacRipError::NotPublished`]
pub fn published_state(
    conn: &rusqlite::Connection,
    inbox: &RootDir,
    g: &Generation,
) -> Result<Placement, MacRipError> {
    Ok(resolve(conn, inbox, g)?.placement)
}

/// 状態の問い合わせの応答を作る（読むだけ。受信記録は書かない）。`receipt` は鍵の中で読んだもの。
/// 受信中のファイルの進み具合は [`super::repair_files`] の後の受信記録で答える
pub fn rip_status(
    conn: &rusqlite::Connection,
    inbox: &RootDir,
    rip_id: &str,
    receipt: Option<&Receipt>,
) -> Result<RipStatus, MacRipError> {
    let mut s = RipStatus {
        rip_id: rip_id.to_string(),
        state: ServerRipState::Unknown,
        generation: None,
        files: Vec::new(),
        inbox: None,
        draft: None,
        can_resend: true,
        seq: 0,
    };
    let Some(r) = receipt else {
        return Ok(s);
    };
    s.seq = r.seq;
    let Some(g) = r.latest() else {
        // 世代の無い受信記録（作りかけ）。begin が世代 1 から始める
        s.state = ServerRipState::Receiving;
        s.can_resend = false;
        return Ok(s);
    };
    s.generation = Some(g.generation);
    s.files = file_progress(inbox, g)?;
    if g.published.is_none() {
        s.state = ServerRipState::Receiving;
        s.can_resend = g.abandoned_at.is_some();
        return Ok(s);
    }
    let res = resolve(conn, inbox, g)?;
    let inbox_ref = match &res.row {
        Some(row) => Some(InboxRef {
            rel_dir: res.rel_dir.clone(),
            item_id: Some(row.id),
            item_state: Some(row.state.as_str().to_string()),
            discard_requested_at: row.discard_requested_at,
        }),
        None if res.dir_exists => Some(InboxRef {
            rel_dir: res.rel_dir.clone(),
            item_id: None,
            item_state: None,
            discard_requested_at: None,
        }),
        None => None,
    };
    let (state, can_resend) = match res.placement {
        Placement::Pending => (ServerRipState::PendingApproval, false),
        Placement::Approved => (ServerRipState::Approved, false),
        Placement::Placed => (ServerRipState::Placed, false),
        Placement::Discarded => (ServerRipState::Discarded, true),
        Placement::Unconfirmed => (ServerRipState::Unconfirmed, false),
    };
    s.state = state;
    s.can_resend = can_resend;
    if state == ServerRipState::PendingApproval {
        s.draft = res.mac.as_ref().map(|m| DraftState {
            rev: m.draft_rev,
            sha256: m.draft_sha256.clone(),
            server_edited: res.row.as_ref().is_some_and(|row| row.draft.is_some()),
        });
    }
    s.inbox = inbox_ref;
    Ok(s)
}

/// rip_id ごとの鍵を取り、その証しを `f` に渡す。却下・再開の一連（受信記録の更新 + DB の遷移）と、
/// 状態の問い合わせの「DB の行を読む → rejected_at を補う」はこの鍵の中で行う。鍵の中で DB を待つ
/// （DB のトランザクションの中から鍵を取らない）。std の Mutex なので `spawn_blocking` の中で呼ぶ
pub fn with_rejection_lock<T>(
    locks: &MacRipLocks,
    rip_id: &str,
    f: impl FnOnce(&ReceiptGuard<'_>) -> Result<T, MacRipError>,
) -> Result<T, MacRipError> {
    with_receipt_guard(locks, rip_id, f)
}

/// 鍵を持った呼び出し側から、受信記録の世代 `generation` の `rejected_at` を入れる（`rejected`）/ 消す。
/// 値が変わらなくても必ず書いて `seq` を上げる（承認済みからの再開のように `rejected_at` が元から無い遷移でも、
/// agent がそれより前の応答を捨てられるように）。受信記録が無ければ何もしない（GC の後）。
/// 世代が無ければ `rejected_at` には触れず `seq` だけ上げる
pub fn note_rejection_locked(
    inbox: &RootDir,
    guard: &ReceiptGuard<'_>,
    generation: u32,
    rejected: bool,
    now: i64,
) -> Result<(), MacRipError> {
    set_rejected_at(inbox, guard, generation, now, |at| {
        if rejected {
            // 前の却下の時刻は保つ（同じ却下の記録のし直し）
            at.get_or_insert(now);
        } else {
            *at = None;
        }
    })
    .map(|_| ())
}

/// 鍵の中で世代 `generation` の `rejected_at` を `f` で変え、必ず書いて `seq` を上げる。
/// 変える前の値を返す（受信記録・世代が無ければ `None`。そのとき世代には触れない）
fn set_rejected_at(
    inbox: &RootDir,
    guard: &ReceiptGuard<'_>,
    generation: u32,
    now: i64,
    f: impl FnOnce(&mut Option<i64>),
) -> Result<Option<i64>, MacRipError> {
    let rip_id = guard.rip_id().to_string();
    guard.update(inbox, true, |cur| {
        let Some(r) = cur.as_mut() else {
            tracing::warn!(rip_id, generation, "却下を記録する受信記録が無い");
            return Ok(None);
        };
        r.updated_at = now;
        match r
            .generations
            .iter_mut()
            .find(|g| g.generation == generation)
        {
            Some(g) => {
                let before = g.rejected_at;
                f(&mut g.rejected_at);
                g.updated_at = now;
                Ok(before)
            }
            None => {
                tracing::warn!(rip_id, generation, "却下を記録する世代が受信記録に無い");
                Ok(None)
            }
        }
    })
}

/// [`note_rejection_locked`] を、鍵を自分で取って行う
pub fn note_rejection(
    inbox: &RootDir,
    locks: &MacRipLocks,
    rip_id: &str,
    generation: u32,
    rejected: bool,
    now: i64,
) -> Result<(), MacRipError> {
    with_rejection_lock(locks, rip_id, |guard| {
        note_rejection_locked(inbox, guard, generation, rejected, now)
    })
}

/// 却下・破棄の要求（`rejected`）または再開の DB の遷移を、受信記録の記録と決まった順序で鍵の中で行う。
/// `transition` は DB の遷移（CAS）を行い、結果と「遷移したか」を返す（`Handle::block_on` で DB を待つ）。
///
/// - 却下・破棄の要求: 遷移 → 遷移したら `rejected_at` を入れる
/// - 再開: `rejected_at` を消す → 遷移。遷移しなかった（CAS が外れた・件が無い・DB の失敗）なら、鍵を持ったまま
///   消す前の値に戻す（戻す前に止まっても、行が rejected なら問い合わせが補う）
///
/// 遷移してよいか（今の状態）は `transition` の CAS が鍵の中で決める。呼び出し側は鍵の前に状態で絞らない
/// （鍵の前に読んだ状態で受信記録を飛ばすと、鍵の外の CAS と鍵の中の却下が行き違う）
pub fn transition_with_rejection<T>(
    inbox: &RootDir,
    locks: &MacRipLocks,
    rip_id: &str,
    generation: u32,
    rejected: bool,
    now: i64,
    transition: impl FnOnce() -> Result<(T, bool), MacRipError>,
) -> Result<T, MacRipError> {
    with_rejection_lock(locks, rip_id, |guard| {
        if rejected {
            let (out, moved) = transition()?;
            if moved {
                note_rejection_locked(inbox, guard, generation, true, now)?;
            }
            Ok(out)
        } else {
            let before = set_rejected_at(inbox, guard, generation, now, |at| *at = None)?;
            let restore = || -> Result<(), MacRipError> {
                if before.is_some() {
                    set_rejected_at(inbox, guard, generation, now, |at| *at = before)?;
                }
                Ok(())
            };
            match transition() {
                Ok((out, true)) => Ok(out),
                Ok((out, false)) => {
                    restore()?;
                    Ok(out)
                }
                Err(e) => {
                    if let Err(r) = restore() {
                        tracing::warn!(rip_id, generation, error = %r, "再開の失敗の後に rejected_at を戻せない（問い合わせが補う）");
                    }
                    Err(e)
                }
            }
        }
    })
}

/// 鍵の中で受信記録を読み、`status` で応答を作る。公開先の行が rejected なのに最新の世代に `rejected_at` が
/// 無ければ（却下の記録の前・再開の途中で止まった）入れ直し、応答の `seq` を書いた後のものにする。
/// 補いは鍵の中で読み直した行だけで行う（鍵の外で読んだ古い行では書かない）
pub fn status_with_backfill(
    inbox: &RootDir,
    guard: &ReceiptGuard<'_>,
    now: i64,
    status: &dyn Fn(Option<&Receipt>) -> Result<RipStatus, MacRipError>,
) -> Result<RipStatus, MacRipError> {
    let receipt = guard.read(inbox)?;
    let mut s = status(receipt.as_ref())?;
    let row_rejected = s
        .inbox
        .as_ref()
        .and_then(|i| i.item_state.as_deref())
        .is_some_and(|st| st == ItemState::Rejected.as_str());
    let missing = receipt
        .as_ref()
        .and_then(Receipt::latest)
        .filter(|g| Some(g.generation) == s.generation && g.published.is_some())
        .filter(|g| g.rejected_at.is_none())
        .map(|g| g.generation);
    if let (true, Some(generation)) = (row_rejected, missing) {
        note_rejection_locked(inbox, guard, generation, true, now)?;
        if let Some(r) = guard.read(inbox)? {
            s.seq = r.seq;
        }
    }
    Ok(s)
}

/// [`status_with_backfill`] を、鍵を自分で取って行う
pub fn query_status(
    inbox: &RootDir,
    locks: &MacRipLocks,
    rip_id: &str,
    now: i64,
    status: &dyn Fn(Option<&Receipt>) -> Result<RipStatus, MacRipError>,
) -> Result<RipStatus, MacRipError> {
    with_rejection_lock(locks, rip_id, |guard| {
        status_with_backfill(inbox, guard, now, status)
    })
}
