//! 送った盤のサーバでの状態の問い合わせと、下書きの送り直し（計画 5 Task 12）。
//!
//! どちらも盤の通信の鍵（[`SendLocks`]）を持ったまま問い合わせ・反映する（送信の経路・ほかのタブの
//! 同じ操作と重ならない）。disc.json の `send` への反映は必ず `StagingStore::update` の中で、
//! Task 11 の [`apply_status`] / [`apply_draft`] だけを通す（遅れて届いた古い答えでは戻さない）

use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use spindle_cd::sendproto::{draft_sha256, DraftUpdate, RipStatus};

use super::queue::SendLocks;
use super::state::{apply_draft, apply_status, current_send, SendPhase, SendState};
use crate::rips::events::{EventBus, LocalEvent};
use crate::rips::store::{DiscId, Listed, StagingStore};
use crate::server::Server;
use crate::{Error, Result};

/// 送信中でない盤の鍵が空くのを待つときの見直しの間隔
const LOCK_POLL: Duration = Duration::from_millis(20);

/// 状態の問い合わせの結果
#[derive(Debug)]
pub enum RefreshOutcome {
    /// 反映した（書き換えた）盤の数
    Updated(usize),
    /// Cloudflare Access のログインが要る（何も書いていない）。元の誤りを持つ（画面への 409 に使う）
    AccessLogin(Error),
}

/// 下書きの送り直しの結果
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DraftSent {
    Sent {
        rev: u64,
    },
    /// サーバで人が下書きを直した（Mac の下書きでは上書きしない）
    ServerEdited,
    /// 承認待ちでない（承認済み・配置済み・破棄）
    NotPending,
    /// まだ送っていない（サーバに公開した件が無い）
    NotSent,
    /// その盤を今送っている（送り終えてから送り直す。送信の間ずっと待たせない）
    Busy,
}

/// 送り直しを 1 回やり直してもサーバの版と食い違ったときの code（画面の下書きの保存の `draft_conflict` と別）
pub const SERVER_DRAFT_CONFLICT: &str = "server_draft_conflict";

/// 送ったことのある盤（begin の答えか、サーバの状態を 1 度でも反映した盤）
fn ever_sent(st: &SendState) -> bool {
    st.generation.is_some() || st.last_status.is_some()
}

/// 送信の経路が今その盤を送っている（鍵を待たずに問い合わせから外す）
fn sending(store: &StagingStore, id: &DiscId) -> bool {
    store.load(id).is_ok_and(|r| {
        current_send(&r)
            .is_some_and(|s| matches!(s.phase, SendPhase::Sending | SendPhase::Publishing))
    })
}

/// 盤の鍵を取る。送信中で取れなければ None。送信中でなければ空くまで待つ（ほかの問い合わせ・下書きの
/// 送り直しと直列にする）
pub(crate) fn lock_unless_sending<'a>(
    store: &StagingStore,
    id: &DiscId,
    m: &'a Mutex<()>,
) -> Option<MutexGuard<'a, ()>> {
    loop {
        match m.try_lock() {
            Ok(g) => return Some(g),
            Err(std::sync::TryLockError::Poisoned(p)) => return Some(p.into_inner()),
            Err(std::sync::TryLockError::WouldBlock) => {
                if sending(store, id) {
                    return None;
                }
                std::thread::sleep(LOCK_POLL);
            }
        }
    }
}

/// 1 枚の盤にサーバの答えを反映する。書き換えたら `SendChanged` を流して true。
/// 盤の取り込みが `rip_id` でなくなっていれば何もしない。状態が古ければ（[`apply_status`] が捨てたら）
/// 下書きの答えも反映しない（新しい世代の begin で控えを消した後に、前の世代の下書きを戻さない）
pub fn apply_refresh(
    store: &StagingStore,
    events: &EventBus,
    id: &DiscId,
    rip_id: &str,
    s: &RipStatus,
    now: i64,
) -> Result<bool> {
    let mut changed = false;
    store.update(id, |r| {
        if r.rip_id != rip_id {
            return Ok(());
        }
        let Some(st) = r.send.as_mut().filter(|st| st.rip_id == rip_id) else {
            return Ok(());
        };
        let before = st.clone();
        if apply_status(st, s, now) {
            if let (Some(g), Some(d)) = (s.generation, s.draft.as_ref()) {
                apply_draft(st, g, d.rev, &d.sha256);
            }
        }
        changed = *st != before;
        Ok(())
    })?;
    if changed {
        events.send(LocalEvent::SendChanged { id: id.clone() });
    }
    Ok(changed)
}

/// 送ったことのある盤の状態をまとめて問い合わせて反映する。問い合わせから反映まで各盤の鍵を持つ
/// （DiscId の順に取る。送信中で鍵が取れない盤は外す。その盤の状態は送信の経路が反映する）
pub fn refresh_status(
    store: &StagingStore,
    server: &dyn Server,
    locks: &SendLocks,
    events: &EventBus,
    now: i64,
) -> Result<RefreshOutcome> {
    let mut targets: Vec<(DiscId, String)> = Vec::new();
    for l in store.list()? {
        let Listed::Ok(r) = l else { continue };
        if current_send(&r).is_some_and(ever_sent) {
            targets.push((r.id.clone(), r.rip_id.clone()));
        }
    }
    targets.sort_by(|a, b| a.0.cmp(&b.0));
    let mutexes: Vec<Arc<Mutex<()>>> = targets.iter().map(|(id, _)| locks.get(id)).collect();
    let mut held = Vec::new();
    let mut pairs = Vec::new();
    for ((id, _), m) in targets.iter().zip(&mutexes) {
        let Some(g) = lock_unless_sending(store, id, m) else {
            continue;
        };
        // 鍵を取ってから読み直す（待っている間に送られて rip_id・状態が変わっていることがある）
        match store.load(id) {
            Ok(r) if current_send(&r).is_some_and(ever_sent) => {
                held.push(g);
                pairs.push((id.clone(), r.rip_id));
            }
            Ok(_) => {}
            Err(e) => eprintln!("警告: 盤 {id} を読めません（{e}）"),
        }
    }
    if pairs.is_empty() {
        return Ok(RefreshOutcome::Updated(0));
    }
    let rip_ids: Vec<String> = pairs.iter().map(|(_, r)| r.clone()).collect();
    let statuses = match server.rip_status(&rip_ids) {
        Ok(s) => s,
        Err(e @ (Error::AccessLogin { .. } | Error::AccessToolMissing { .. })) => {
            return Ok(RefreshOutcome::AccessLogin(e))
        }
        Err(e) => return Err(e),
    };
    let mut updated = 0;
    for (id, rip_id) in &pairs {
        let Some(s) = statuses.iter().find(|s| s.rip_id == *rip_id) else {
            continue;
        };
        match apply_refresh(store, events, id, rip_id, s, now) {
            Ok(true) => updated += 1,
            Ok(false) => {}
            Err(e) => eprintln!("警告: 盤 {id} の状態を書けません（{e}）"),
        }
    }
    drop(held);
    Ok(RefreshOutcome::Updated(updated))
}

/// 承認待ちの件へ、今の下書きを送り直す（その盤の鍵を持ったまま。複数のタブ・重複した要求が重ならない）。
///
/// 鍵を取った後に disc.json と draft.json を読み直し、その時点の最新の下書きを送る。`base_rev` は
/// サーバが持っていると答えた版。`draft_conflict` は「前の送り直しの応答が失われた」ことを意味するので
/// （サーバの人の編集は `server_edited`）、下書きを読み直して本文の `rev` を基点に 1 回だけ送り直す
pub fn send_draft(
    store: &StagingStore,
    server: &dyn Server,
    locks: &SendLocks,
    id: &DiscId,
) -> Result<DraftSent> {
    let lock = locks.get(id);
    let Some(_g) = lock_unless_sending(store, id, &lock) else {
        return Ok(DraftSent::Busy);
    };
    let r = store.load(id)?;
    let Some(st) = current_send(&r) else {
        return Ok(DraftSent::NotSent);
    };
    let Some(generation) = st.generation else {
        return Ok(DraftSent::NotSent);
    };
    let rip_id = r.rip_id.clone();
    let mut base_rev = st
        .confirmed_draft
        .as_ref()
        .filter(|c| c.generation == generation)
        .map_or(0, |c| c.rev);
    let mut retried = false;
    loop {
        // 送るのは常にその時点の最新の下書き
        let d = store.load_draft(id)?;
        let sha = draft_sha256(&d.metadata);
        let u = DraftUpdate {
            base_rev,
            draft: d.metadata,
            draft_sha256: sha.clone(),
        };
        match server.rip_draft(&rip_id, &u) {
            Ok(done) => {
                store.update(id, |r| {
                    if r.rip_id != rip_id {
                        return Ok(());
                    }
                    if let Some(st) = r
                        .send
                        .as_mut()
                        .filter(|st| st.rip_id == rip_id && st.generation == Some(generation))
                    {
                        apply_draft(st, generation, done.rev, &sha);
                    }
                    Ok(())
                })?;
                return Ok(DraftSent::Sent { rev: done.rev });
            }
            Err(Error::Rip {
                status: 409,
                ref code,
                ..
            }) if code == "server_edited" => return Ok(DraftSent::ServerEdited),
            Err(Error::Rip {
                status: 409,
                ref code,
                ..
            }) if code == "not_pending" => return Ok(DraftSent::NotPending),
            Err(Error::Rip {
                status: 409,
                ref code,
                ..
            }) if code == "not_published" => return Ok(DraftSent::NotSent),
            Err(Error::Rip {
                status: 409,
                ref code,
                rev: Some(rev),
                ..
            }) if code == "draft_conflict" && !retried => {
                retried = true;
                base_rev = rev;
            }
            Err(Error::Rip {
                status: 409,
                ref code,
                message,
                received,
                rev,
            }) if code == "draft_conflict" => {
                return Err(Error::Rip {
                    status: 409,
                    code: SERVER_DRAFT_CONFLICT.to_owned(),
                    message: Some(message.unwrap_or_else(|| {
                        "サーバの下書きの版と食い違いました。状態を更新してからもう一度送ってください"
                            .to_owned()
                    })),
                    received,
                    rev,
                });
            }
            Err(e) => return Err(e),
        }
    }
}
