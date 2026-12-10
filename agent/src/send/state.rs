//! 盤ごとの送信の状態（disc.json の `send`）と、サーバの答えを反映する規則（純粋関数）。
//! 送信の経路・送る前の下見・状態の更新（Task 12 の `refresh_status`）のすべてがここの
//! [`apply_status`] / [`apply_draft`] だけを通す

use serde::{Deserialize, Serialize};
use spindle_cd::sendproto::{LibraryAudio, RipStatus, ServerRipState};

use crate::rips::store::DiscRecord;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SendPhase {
    /// 待ち行列に積まれている
    Queued,
    /// begin・チャンク・照合待ち
    Sending,
    /// 公開の要求を送っている
    Publishing,
    /// サーバに届いた（以後の状態は `last_status`）
    Sent,
    /// 止めた・ログイン待ち（続きから送れる）
    Paused,
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FailureKind {
    Network,
    AccessLogin,
    VerifyMismatch,
    NoSpace,
    Conflict,
    /// サーバが同じ盤を持っていると断った（409 `already_placed`、または下見・送り始めの検査で承認済み・
    /// 配置済みと分かった）。続きから送っても同じ理由で断られるので、画面は「続きから送る」を出さず、
    /// 「すべて選ぶ」にも入れない（Library 側を直した後に明示の操作で試し直す）
    AlreadyPlaced,
    Server,
    NotPaired,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SendFailure {
    pub kind: FailureKind,
    pub message: String,
}

/// 成果物のファイルの sha256 の控え（大きさと mtime が同じなら計算し直さない）
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileHash {
    pub name: String,
    pub size: u64,
    pub mtime_ns: i64,
    pub sha256: String,
}

/// Library の実ファイルで確かめられなかった答え（計画 6。`absent` / `unconfirmed` のときだけ書く。
/// 画面に「Mac に残しています」の理由を出す）
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LibraryCheck {
    pub audio: LibraryAudio,
    pub checked_at: i64,
}

/// **サーバが持っていると答えた**下書きの版とハッシュ（サーバの世代に結びつく）
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfirmedDraft {
    pub generation: u32,
    pub rev: u64,
    pub sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SendState {
    /// この状態が結びつく取り込みの id（`DiscRecord::rip_id` と違えば古い状態。[`current_send`]）
    pub rip_id: String,
    /// サーバの世代（begin の答え）
    pub generation: Option<u32>,
    pub phase: SendPhase,
    pub failure: Option<SendFailure>,
    /// 破棄された件を新しい件として送り直す（begin の `resend`）
    pub resend: bool,
    /// 最後に反映したサーバの状態
    pub last_status: Option<RipStatus>,
    pub checked_at: Option<i64>,
    /// 最後に確かめた状態が承認済み・配置済みの後でサーバの受信記録が無くなった（整理された）時刻
    pub record_gone_at: Option<i64>,
    /// 公開の要求を送る前に書く「送ろうとした下書き」。届いた証拠にはしない
    pub publish_draft_sha256: Option<String>,
    pub confirmed_draft: Option<ConfirmedDraft>,
    pub hashes: Vec<FileHash>,
    /// 最後に反映した状態の [`status_order`]
    #[serde(default)]
    pub last_order: Option<(u32, u64, u8)>,
    /// 最後に Library の実ファイルで確かめて、確かめられなかった答え（[`LibraryCheck`]）
    #[serde(default)]
    pub library_check: Option<LibraryCheck>,
}

impl SendState {
    /// 新しい送信の状態（待ち行列に積んだところ）
    pub fn new(rip_id: &str, resend: bool) -> Self {
        Self {
            rip_id: rip_id.to_owned(),
            generation: None,
            phase: SendPhase::Queued,
            failure: None,
            resend,
            last_status: None,
            checked_at: None,
            record_gone_at: None,
            publish_draft_sha256: None,
            confirmed_draft: None,
            hashes: Vec::new(),
            last_order: None,
            library_check: None,
        }
    }

    /// 一度でも公開された（かもしれない）: 最後に確かめた状態が受信中より先（承認待ち・承認済み・配置済み・
    /// 破棄・確かめられない）か、サーバが持っていると答えた下書きがあるか、公開の要求を送ろうとした
    /// （`publish_draft_sha256`。応答を失って公開済みかもしれない）。積んだだけ・begin の前や受信中で止まった盤は
    /// サーバに何も公開されていないので偽（候補の選び直し・照合し直しを断る理由が無い。D-124）
    pub fn published_once(&self) -> bool {
        self.confirmed_draft.is_some()
            || self.publish_draft_sha256.is_some()
            || self.last_status.as_ref().is_some_and(|s| {
                matches!(
                    s.state,
                    ServerRipState::PendingApproval
                        | ServerRipState::Approved
                        | ServerRipState::Placed
                        | ServerRipState::Discarded
                        | ServerRipState::Unconfirmed
                )
            })
    }

    /// 最後に確かめた状態が承認済み・配置済み（送り直すと同じ盤がもう一度 Inbox に入る）
    pub fn placed_or_approved(&self) -> bool {
        self.last_status
            .as_ref()
            .is_some_and(|s| matches!(s.state, ServerRipState::Placed | ServerRipState::Approved))
    }
}

/// 今の取り込み（`rip_id`）の送信の状態。再照合の修復で `rip_id` が変わった後の古い状態は無いものとする
pub fn current_send(r: &DiscRecord) -> Option<&SendState> {
    r.send.as_ref().filter(|s| s.rip_id == r.rip_id)
}

fn stage(s: ServerRipState) -> u8 {
    match s {
        ServerRipState::Receiving => 0,
        ServerRipState::PendingApproval
        | ServerRipState::Discarded
        | ServerRipState::Unconfirmed
        | ServerRipState::Unknown => 1,
        ServerRipState::Approved => 2,
        ServerRipState::Placed => 3,
    }
}

/// 状態の新しさ: （世代（無ければ 0）, seq, 段）
pub fn status_order(s: &RipStatus) -> (u32, u64, u8) {
    (s.generation.unwrap_or(0), s.seq, stage(s.state))
}

/// サーバの答えを反映する。反映したら true（遅れて届いた古い応答は捨てて false）。
///
/// - `Unknown`（受信記録が無い）: 最後の状態が承認済み・配置済みならそれを保って `record_gone_at` を入れる
///   （記録の整理の後に「送り直す」を出さない）。それ以外は反映する（`last_order` は保つ。受信記録が
///   作り直された後の世代と seq は 1 から数え直すが、begin の答えは [`apply_begin`] が控えを消してから反映する）
/// - それ以外: `status_order(s) < last_order` なら捨てる。同じ seq の中で段が下がる正規の遷移（配置の
///   失敗で approved → failed）も捨てられるが、残るのは送れない側（Approved）なので安全側
pub fn apply_status(st: &mut SendState, s: &RipStatus, now: i64) -> bool {
    if s.state == ServerRipState::Unknown {
        if st.placed_or_approved() {
            if st.record_gone_at.is_none() {
                st.record_gone_at = Some(now);
            }
            st.checked_at = Some(now);
            return false;
        }
        st.last_status = Some(s.clone());
        st.checked_at = Some(now);
        st.record_gone_at = None;
        return true;
    }
    let order = status_order(s);
    if st.last_order.is_some_and(|last| order < last) {
        return false;
    }
    st.last_status = Some(s.clone());
    st.last_order = Some(order);
    st.checked_at = Some(now);
    st.record_gone_at = None;
    true
}

/// begin の答えを反映する。begin は盤の鍵の中で同期的に返る正の答えなので、順序の控えを消してから
/// 反映する（サーバの整理の後は受信記録が作り直され、世代と seq が 1 から始まる）
pub fn apply_begin(st: &mut SendState, s: &RipStatus, now: i64) {
    st.last_order = None;
    apply_status(st, s, now);
}

/// サーバが持っていると答えた下書きを反映する。無い・世代が新しい → 置き換える（世代が変われば rev は
/// 1 から数え直すので比べない）。同じ世代で rev が大きい → 置き換える。それ以外は何もしない
pub fn apply_draft(st: &mut SendState, generation: u32, rev: u64, sha256: &str) {
    let replace = match &st.confirmed_draft {
        None => true,
        Some(c) => generation > c.generation || (generation == c.generation && rev > c.rev),
    };
    if replace {
        st.confirmed_draft = Some(ConfirmedDraft {
            generation,
            rev,
            sha256: sha256.to_owned(),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn status(state: ServerRipState, generation: u32, seq: u64) -> RipStatus {
        RipStatus {
            rip_id: "r".into(),
            state,
            generation: Some(generation),
            files: Vec::new(),
            inbox: None,
            draft: None,
            can_resend: false,
            seq,
        }
    }

    #[test]
    fn begin_resets_order_after_server_gc() {
        let mut st = SendState::new("r", false);
        assert!(apply_status(
            &mut st,
            &status(ServerRipState::Receiving, 3, 40),
            1
        ));
        // 受信記録が整理されて作り直された（世代 1・seq 1）。begin の答えは必ず反映する
        apply_begin(&mut st, &status(ServerRipState::Receiving, 1, 1), 2);
        assert_eq!(st.last_order, Some((1, 1, 0)));
    }

    #[test]
    fn unknown_keeps_placed() {
        let mut st = SendState::new("r", false);
        apply_status(&mut st, &status(ServerRipState::Placed, 1, 5), 1);
        let mut u = status(ServerRipState::Unknown, 0, 0);
        u.generation = None;
        assert!(!apply_status(&mut st, &u, 9));
        assert_eq!(
            st.last_status.as_ref().unwrap().state,
            ServerRipState::Placed
        );
        assert_eq!(st.record_gone_at, Some(9));
        // 承認待ちの後の Unknown は反映し、順序の控えを消す
        let mut st = SendState::new("r", false);
        apply_status(&mut st, &status(ServerRipState::PendingApproval, 2, 5), 1);
        assert!(apply_status(&mut st, &u, 9));
        assert_eq!(st.last_order, Some((2, 5, 1)));
        assert_eq!(st.record_gone_at, None);
    }
}
