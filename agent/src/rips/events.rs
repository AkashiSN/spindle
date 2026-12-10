//! ローカル画面へ流す取り込みの出来事（SSE の元）。`tokio::sync::broadcast` で配り、受け手が
//! いなくても・遅れていても送り手は止まらない（遅れた受け手は古いものを落とす）

use serde::Serialize;
use spindle_cd::device::DriveState;
use spindle_cd::lookupapi::TocTrackInfo;
use spindle_cd::rip::RipProgress;
use spindle_cd::riplog::OffsetSource;
use spindle_cd::sendproto::{draft_sha256, LibraryAudio, ServerRipState};
use spindle_cd::verdict::DiscVerdict;
use tokio::sync::broadcast;

use super::store::{DiscId, DiscRecord, DraftFile, RipState};
use crate::send::queue::SendView;
use crate::send::state::{current_send, SendFailure, SendPhase};

/// 配る出来事の容量（受け手ごとに溜められる数）
const CAPACITY: usize = 256;

/// ドライブの今の様子（画面の帯）
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DriveView {
    pub state: DriveState,
    pub model: Option<String>,
    pub offset: Option<i32>,
    pub offset_source: Option<OffsetSource>,
    pub error: Option<String>,
    /// 入っている盤の TOC の音声トラック
    pub tracks: Vec<TocTrackInfo>,
    /// 入っている盤がステージングで取り込み済み（`Done`）ならその盤
    pub known_disc: Option<DiscId>,
    /// いま吸い出している盤
    pub ripping: Option<DiscId>,
    /// 自動で取り込みを始めない理由（空き容量・道具が無い等）
    pub blocked: Option<String>,
}

/// 一覧の 1 件（左の「取り込んだ盤」）
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DiscSummary {
    pub id: DiscId,
    pub rip_id: String,
    pub created_at: i64,
    pub state: RipState,
    pub error: Option<String>,
    pub verdict: Option<DiscVerdict>,
    pub album: String,
    pub album_artist: String,
    pub track_count: usize,
    /// 完成した FLAC の合計バイト数
    pub bytes: u64,
    /// サーバへの送信の状態（今の取り込みを送ったことが無ければ null）
    pub send: Option<SendSummary>,
}

/// 盤の送信の要約（disc.json の `send` から作る。送信中の盤の刻々の値は `SendView`）
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SendSummary {
    pub phase: SendPhase,
    pub failure: Option<SendFailure>,
    /// 最後に反映したサーバでの状態
    pub server_state: Option<ServerRipState>,
    /// サーバが受け取り済みと最後に答えたバイト数
    pub bytes_sent: u64,
    pub bytes_total: u64,
    /// 今の下書きがサーバの持っている下書きと違う（サーバが持っていると答えた下書きが無ければ真）
    pub draft_dirty: bool,
    pub server_edited: bool,
    pub can_resend: bool,
    /// 最後に確かめた状態が承認済み・配置済みの後でサーバの受信記録が整理された
    pub record_gone: bool,
    /// 一度でも公開された（[`crate::send::state::SendState::published_once`]）。真なら候補を選び直せず、
    /// 破棄・記録無しと確かめるまで照合し直せない
    pub published: bool,
    /// 最後に Library の実ファイルで確かめられなかった答え（`absent` / `unconfirmed`。計画 6）。
    /// 画面は「Library の実ファイルで確かめられないため、Mac に残しています」などを出す
    pub library_check: Option<LibraryAudio>,
}

fn send_summary_of(r: &DiscRecord, d: &DraftFile) -> Option<SendSummary> {
    let st = current_send(r)?;
    let last = st.last_status.as_ref();
    let record_gone = st.record_gone_at.is_some();
    let sha = draft_sha256(&d.metadata);
    Some(SendSummary {
        phase: st.phase,
        failure: st.failure.clone(),
        server_state: last.map(|s| s.state),
        bytes_sent: last.map_or(0, |s| s.files.iter().map(|f| f.received).sum()),
        bytes_total: r.tracks.iter().map(|t| t.size).sum(),
        draft_dirty: st.confirmed_draft.as_ref().is_none_or(|c| c.sha256 != sha),
        server_edited: last
            .and_then(|s| s.draft.as_ref())
            .is_some_and(|d| d.server_edited),
        can_resend: !record_gone && last.is_some_and(|s| s.can_resend),
        record_gone,
        published: st.published_once(),
        library_check: st.library_check.as_ref().map(|c| c.audio),
    })
}

pub fn summary_of(r: &DiscRecord, d: &DraftFile) -> DiscSummary {
    DiscSummary {
        id: r.id.clone(),
        rip_id: r.rip_id.clone(),
        created_at: r.created_at,
        state: r.state,
        error: r.error.clone(),
        verdict: r.verdict.as_ref().map(|v| v.verdict),
        album: d.metadata.album.clone(),
        album_artist: d.metadata.album_artist.clone(),
        track_count: d.metadata.tracks.len(),
        bytes: r.tracks.iter().map(|t| t.size).sum(),
        send: send_summary_of(r, d),
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum LocalEvent {
    Drive(DriveView),
    Disc(DiscSummary),
    /// 下書きを保存した（状態を持たない。受け手は一覧の 1 件・詳細を取り直す。Disc を流すと
    /// 吸い出しの Done 通知との順序が逆転しうるので、下書きの保存は Disc を流さない）
    DraftSaved {
        id: DiscId,
        rev: u64,
    },
    Progress {
        disc: DiscId,
        progress: RipProgress,
    },
    /// 送信の待ち行列の進み具合（待ち行列のタスクだけが流す）
    Send(SendView),
    /// 盤の送信の状態が変わった（状態を持たない。受け手はその盤を取り直す。送信の経路は Disc を流さない）
    SendChanged {
        id: DiscId,
    },
    /// 盤を削除待ちへ移した・削除待ちが変わった（状態を持たない。受け手は一覧と削除待ちを取り直す）
    TrashChanged,
}

#[derive(Clone)]
pub struct EventBus {
    tx: broadcast::Sender<LocalEvent>,
}

impl Default for EventBus {
    fn default() -> Self {
        Self::new()
    }
}

impl EventBus {
    pub fn new() -> Self {
        let (tx, _) = broadcast::channel(CAPACITY);
        Self { tx }
    }

    /// 受け手がいなくても誤りにしない
    pub fn send(&self, e: LocalEvent) {
        let _ = self.tx.send(e);
    }

    pub fn subscribe(&self) -> broadcast::Receiver<LocalEvent> {
        self.tx.subscribe()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use spindle_cd::rip::RipPhase;

    #[test]
    fn send_without_receivers_is_ok_and_subscribers_get_events() {
        let bus = EventBus::new();
        bus.send(LocalEvent::Disc(sample_summary()));
        let mut rx = bus.subscribe();
        let id = DiscId::parse("0123456789abcdef").unwrap();
        bus.send(LocalEvent::Progress {
            disc: id.clone(),
            progress: RipProgress {
                phase: RipPhase::Encode,
                attempt: 1,
                disc_no: 1,
                track_no: Some(2),
                done: 2,
                total: 3,
            },
        });
        let got = rx.try_recv().unwrap();
        let v = serde_json::to_value(&got).unwrap();
        assert_eq!(v["type"], "progress");
        assert_eq!(v["disc"], "0123456789abcdef");
        assert_eq!(v["progress"]["phase"], "encode");
        assert_eq!(v["progress"]["track_no"], 2);
    }

    #[test]
    fn drive_and_disc_events_are_tagged() {
        let view = DriveView {
            state: DriveState::DiscOk,
            model: Some("X".into()),
            offset: Some(6),
            offset_source: Some(OffsetSource::Learned),
            error: None,
            tracks: Vec::new(),
            known_disc: None,
            ripping: None,
            blocked: Some("空きが足りません".into()),
        };
        let v = serde_json::to_value(LocalEvent::Drive(view)).unwrap();
        assert_eq!(v["type"], "drive");
        assert_eq!(v["state"], "disc_ok");
        assert_eq!(v["offset_source"], "learned");
        let v = serde_json::to_value(LocalEvent::Disc(sample_summary())).unwrap();
        assert_eq!(v["type"], "disc");
        assert_eq!(v["state"], "done");
        assert_eq!(v["verdict"], serde_json::Value::Null);
    }

    fn sample_summary() -> DiscSummary {
        DiscSummary {
            id: DiscId::parse("0123456789abcdef").unwrap(),
            rip_id: "r".into(),
            created_at: 1,
            state: RipState::Done,
            error: None,
            verdict: None,
            album: "A".into(),
            album_artist: "B".into(),
            track_count: 3,
            bytes: 10,
            send: None,
        }
    }
}
