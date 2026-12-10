//! Library に揃った盤を確かめて削除待ちへ移す（計画 6 Task 3）。
//!
//! - 自動: 配置済み・begin の `already_placed` の盤だけを、サーバの `POST /api/agent/library/audio` で
//!   Library の実ファイルとの音声一致まで確かめ、`verified` のときだけ [`TrashStore::move_disc`] で移す
//! - 人の操作: サーバで破棄された盤を「Mac からも消す」（サーバへは問い合わせない。期間中は戻せる）
//!
//! 確かめられないときは消さない: 回線の失敗・Access のログイン待ち・`absent`・`unconfirmed`・
//! 送信中や待ち行列にある盤・取り込み中の盤・戻した取り込み（`keep_rip_id`）はどれも `rips/` に残す。
//! 盤ごとに通信の鍵（[`SendLocks`]）を持ったまま問い合わせ・移す（送信の経路・状態の問い合わせと重ならない）

use std::sync::Arc;

use spindle_cd::sendproto::{LibraryAudio, LibraryAudioRequest, ServerRipState, LIBRARY_AUDIO_MAX};

use super::queue::SendLocks;
use super::state::{current_send, FailureKind, LibraryCheck, SendPhase};
use super::status::lock_unless_sending;
use crate::rips::events::{EventBus, LocalEvent};
use crate::rips::store::{DiscId, DiscRecord, Listed, RipState, StagingStore};
use crate::rips::trash::{TrashError, TrashKey, TrashReason, TrashStore};
use crate::server::Server;
use crate::{Error, Result};

/// 送信の経路が持っている相（積まれた・送っている・公開している）
fn in_flight(p: SendPhase) -> bool {
    matches!(
        p,
        SendPhase::Queued | SendPhase::Sending | SendPhase::Publishing
    )
}

/// 自動で削除待ちに移してよい盤なら、その理由（配置済み、または begin が already_placed で断った
/// 受信記録の無い盤）。承認済み・承認待ち・破棄・確かめられない・記録無し・
/// 送信中・取り込みが終わっていない・戻した取り込み（`keep_rip_id == rip_id`）は `None`
pub fn auto_trash_reason(r: &DiscRecord) -> Option<TrashReason> {
    if r.state != RipState::Done || r.artifacts == 0 {
        return None;
    }
    if r.keep_rip_id.as_deref() == Some(r.rip_id.as_str()) {
        return None;
    }
    let st = current_send(r)?;
    if in_flight(st.phase) {
        return None;
    }
    if st
        .last_status
        .as_ref()
        .is_some_and(|s| s.state == ServerRipState::Placed)
    {
        return Some(TrashReason::Placed);
    }
    // AlreadyPlaced は、下見・送り始めの検査が承認済み・配置済みの盤にも付ける。begin の 409
    // already_placed（受信記録が無い盤。D-124）と分けるため、最後に確かめた状態が無いか Unknown の
    // ときだけ数える（承認済みの盤を移さない）
    let no_record = st
        .last_status
        .as_ref()
        .is_none_or(|s| s.state == ServerRipState::Unknown);
    if no_record
        && st
            .failure
            .as_ref()
            .is_some_and(|f| f.kind == FailureKind::AlreadyPlaced)
    {
        return Some(TrashReason::AlreadyPlaced);
    }
    None
}

/// 「Mac からも消す」を出してよい盤（最後に確かめた状態がサーバで破棄。送信中でない）
pub fn can_trash_discarded(r: &DiscRecord) -> bool {
    r.state == RipState::Done
        && current_send(r).is_some_and(|st| {
            !in_flight(st.phase)
                && st
                    .last_status
                    .as_ref()
                    .is_some_and(|s| s.state == ServerRipState::Discarded)
        })
}

/// 自動の確認の結果
#[derive(Debug)]
pub struct SweepOutcome {
    /// 削除待ちへ移した盤の数
    pub moved: usize,
    /// 回線の失敗・Access のログイン待ち・止める誤りで打ち切った（後の盤は問い合わせていない）
    pub stopped: Option<Error>,
}

/// 「Mac からも消す」を断った理由
#[derive(Debug)]
pub enum ManualTrash {
    NotFound,
    /// 最後に確かめた状態がサーバで破棄でない
    NotDiscarded,
    /// 送信中・待ち行列にある・取り込み中・照合し直し中
    Busy,
    Io(Error),
}

pub struct Cleanup {
    store: Arc<StagingStore>,
    trash: Arc<TrashStore>,
    events: EventBus,
    /// 吸い出し中か再照合中の盤（本番は `RipManager::busy_disc`）
    busy: Arc<dyn Fn() -> Option<DiscId> + Send + Sync>,
}

/// 確認を打ち切る誤り（回線・Access・止める）。どれも何も書かない
fn stops_sweep(e: &Error) -> bool {
    matches!(
        e,
        Error::Network(_)
            | Error::AccessLogin { .. }
            | Error::AccessToolMissing { .. }
            | Error::Stop(_)
    )
}

impl Cleanup {
    pub fn new(
        store: Arc<StagingStore>,
        trash: Arc<TrashStore>,
        events: EventBus,
        busy: Arc<dyn Fn() -> Option<DiscId> + Send + Sync>,
    ) -> Self {
        Self {
            store,
            trash,
            events,
            busy,
        }
    }

    fn is_busy(&self, id: &DiscId) -> bool {
        (self.busy)().as_ref() == Some(id)
    }

    /// 自動で移してよい盤を DiscId の順に 1 枚ずつ Library の実ファイルで確かめ、`verified` なら移す。
    /// `held` は送信の待ち行列にある・送っている盤（[`super::queue::SendQueue::holds`]）
    pub fn sweep(
        &self,
        server: &dyn Server,
        locks: &SendLocks,
        held: &dyn Fn(&DiscId) -> bool,
        now: i64,
    ) -> Result<SweepOutcome> {
        let mut targets: Vec<DiscId> = Vec::new();
        for l in self.store.list()? {
            let Listed::Ok(r) = l else { continue };
            if auto_trash_reason(&r).is_some() {
                targets.push(r.id);
            }
        }
        targets.sort();
        let mut moved = 0;
        for id in &targets {
            let m = locks.get(id);
            let Some(_g) = lock_unless_sending(&self.store, id, &m) else {
                continue;
            };
            if held(id) || self.is_busy(id) {
                continue;
            }
            // 鍵を取ってから読み直す（待っている間に送られて状態が変わっていることがある）
            let r = match self.store.load(id) {
                Ok(r) => r,
                Err(e) => {
                    eprintln!("警告: 盤 {id} を読めません（{e}）");
                    continue;
                }
            };
            let Some(reason) = auto_trash_reason(&r) else {
                continue;
            };
            if r.tracks.is_empty() || r.tracks.len() > LIBRARY_AUDIO_MAX {
                continue;
            }
            let req = LibraryAudioRequest {
                pcm_md5s: r.tracks.iter().map(|t| t.pcm_md5.clone()).collect(),
            };
            match server.library_audio(&req) {
                Ok(LibraryAudio::Verified) => {
                    let rip_id = r.rip_id.clone();
                    let res = self.trash.move_disc(&self.store, id, reason, now, |cur| {
                        if cur.rip_id != rip_id || auto_trash_reason(cur) != Some(reason) {
                            return Err("確かめた後に盤の状態が変わりました".to_owned());
                        }
                        if held(id) || self.is_busy(id) {
                            return Err("盤を送信中・取り込み中です".to_owned());
                        }
                        Ok(())
                    });
                    match res {
                        Ok(_) => {
                            moved += 1;
                            self.events.send(LocalEvent::TrashChanged);
                        }
                        Err(TrashError::Refused(_) | TrashError::NotFound) => {}
                        Err(e) => eprintln!("警告: 盤 {id} を削除待ちに移せません（{e}）"),
                    }
                }
                Ok(audio) => {
                    let rip_id = r.rip_id.clone();
                    let res = self.store.update(id, |cur| {
                        if cur.rip_id != rip_id {
                            return Ok(());
                        }
                        if let Some(st) = cur.send.as_mut().filter(|st| st.rip_id == rip_id) {
                            st.library_check = Some(LibraryCheck {
                                audio,
                                checked_at: now,
                            });
                        }
                        Ok(())
                    });
                    match res {
                        Ok(_) => self.events.send(LocalEvent::SendChanged { id: id.clone() }),
                        Err(e) => eprintln!("警告: 盤 {id} の確かめの結果を書けません（{e}）"),
                    }
                }
                Err(e) if stops_sweep(&e) => {
                    return Ok(SweepOutcome {
                        moved,
                        stopped: Some(e),
                    })
                }
                Err(e) => eprintln!("警告: 盤 {id} を Library で確かめられません（{e}）"),
            }
        }
        Ok(SweepOutcome {
            moved,
            stopped: None,
        })
    }

    /// サーバで破棄された盤を削除待ちへ移す（人の操作。サーバへは問い合わせない）
    pub fn trash_discarded(
        &self,
        locks: &SendLocks,
        held: &dyn Fn(&DiscId) -> bool,
        id: &DiscId,
        now: i64,
    ) -> std::result::Result<TrashKey, ManualTrash> {
        let m = locks.get(id);
        let Some(_g) = lock_unless_sending(&self.store, id, &m) else {
            return Err(ManualTrash::Busy);
        };
        if held(id) || self.is_busy(id) {
            return Err(ManualTrash::Busy);
        }
        let mut not_discarded = false;
        let res = self
            .trash
            .move_disc(&self.store, id, TrashReason::Discarded, now, |cur| {
                if !can_trash_discarded(cur) {
                    not_discarded = true;
                    return Err("サーバで破棄された盤ではありません".to_owned());
                }
                Ok(())
            });
        match res {
            Ok(key) => {
                self.events.send(LocalEvent::TrashChanged);
                Ok(key)
            }
            Err(TrashError::NotFound) => Err(ManualTrash::NotFound),
            Err(TrashError::Refused(_)) if not_discarded => Err(ManualTrash::NotDiscarded),
            Err(TrashError::Refused(m)) => Err(ManualTrash::Io(Error::Server(m))),
            Err(TrashError::Conflict) => Err(ManualTrash::Busy),
            Err(TrashError::Io(e)) => Err(ManualTrash::Io(e)),
        }
    }
}
