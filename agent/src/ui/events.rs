//! `GET /api/local/events`（SSE）と、盤ごとの最後の進捗の控え（`GET /api/local/discs/{id}` の `progress`）。
//! event 名は `LocalEvent` の type（drive / disc / draft_saved / progress / send / send_changed / trash_changed）、data はその JSON。15 秒ごとに keep-alive。
//! 受け手が遅れて落とした出来事は飛ばす（画面は一覧・詳細を取り直せば追いつく）

use std::collections::HashMap;
use std::convert::Infallible;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use axum::extract::State;
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use spindle_cd::rip::RipProgress;
use tokio::sync::broadcast::error::RecvError;
use tokio::task::JoinHandle;
use tokio_stream::wrappers::errors::BroadcastStreamRecvError;
use tokio_stream::wrappers::BroadcastStream;
use tokio_stream::StreamExt;
use tokio_util::sync::CancellationToken;

use super::UiState;
use crate::rips::events::{EventBus, LocalEvent};
use crate::rips::store::{DiscId, RipState};

/// SSE の keep-alive の間隔
pub const KEEP_ALIVE: Duration = Duration::from_secs(15);
/// 受け手が遅れて出来事を落としたときに流す event 名（data は `{}`）
pub const RESYNC: &str = "resync";

/// 盤ごとの最後の進捗（取り込み中の盤だけ。終わった盤の分は消す）
#[derive(Default)]
pub struct ProgressBoard {
    last: Mutex<HashMap<DiscId, RipProgress>>,
}

impl ProgressBoard {
    pub fn get(&self, id: &DiscId) -> Option<RipProgress> {
        self.last
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(id)
            .cloned()
    }

    /// 出来事を 1 つ反映する
    pub fn apply(&self, e: &LocalEvent) {
        let mut last = self.last.lock().unwrap_or_else(PoisonError::into_inner);
        match e {
            LocalEvent::Progress { disc, progress } => {
                last.insert(disc.clone(), progress.clone());
            }
            LocalEvent::Disc(s) if !matches!(s.state, RipState::Reading | RipState::Encoding) => {
                last.remove(&s.id);
            }
            _ => {}
        }
    }
}

/// `events` を聞いて `board` に反映し続ける（`shutdown` で止まる）
pub fn spawn_progress_tracker(
    events: &EventBus,
    board: Arc<ProgressBoard>,
    shutdown: CancellationToken,
) -> JoinHandle<()> {
    let mut rx = events.subscribe();
    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = shutdown.cancelled() => return,
                r = rx.recv() => match r {
                    Ok(e) => board.apply(&e),
                    Err(RecvError::Lagged(_)) => {}
                    Err(RecvError::Closed) => return,
                },
            }
        }
    })
}

fn event_of(e: &LocalEvent) -> Option<Event> {
    let name = match e {
        LocalEvent::Drive(_) => "drive",
        LocalEvent::Disc(_) => "disc",
        LocalEvent::DraftSaved { .. } => "draft_saved",
        LocalEvent::Progress { .. } => "progress",
        LocalEvent::Send(_) => "send",
        LocalEvent::SendChanged { .. } => "send_changed",
        LocalEvent::TrashChanged => "trash_changed",
    };
    match Event::default().event(name).json_data(e) {
        Ok(ev) => Some(ev),
        Err(err) => {
            eprintln!("警告: 画面へ流す出来事を JSON にできません（{err}）");
            None
        }
    }
}

/// `GET /api/local/events`: 繋いだ時点のドライブの帯を先に 1 つ流し、以後の出来事を流す。
/// 遅れて落とした分があれば `resync` を 1 つ流して続ける
pub async fn events(State(s): State<Arc<UiState>>) -> Response {
    // 帯より先に購読する（その間の出来事を落とさない）
    let rx = s.events.subscribe();
    let first = s
        .rips
        .as_ref()
        .and_then(|m| event_of(&LocalEvent::Drive(m.drive_view())));
    // 遅れて出来事を落としたら `resync` を流す（画面は一覧と開いている盤を取り直す。Done を見落とさない）
    let live = BroadcastStream::new(rx).filter_map(|r| match r {
        Ok(e) => event_of(&e),
        Err(BroadcastStreamRecvError::Lagged(n)) => {
            eprintln!("警告: 画面への出来事を {n} 件落としたので resync を流します");
            Some(Event::default().event(RESYNC).data("{}"))
        }
    });
    let stream = tokio_stream::iter(first)
        .chain(live)
        .map(Ok::<_, Infallible>);
    Sse::new(stream)
        .keep_alive(KeepAlive::new().interval(KEEP_ALIVE))
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rips::events::DiscSummary;
    use spindle_cd::rip::RipPhase;

    fn id() -> DiscId {
        DiscId::parse("0123456789abcdef").unwrap()
    }

    fn progress() -> RipProgress {
        RipProgress {
            phase: RipPhase::Read,
            attempt: 1,
            disc_no: 1,
            track_no: Some(1),
            done: 1,
            total: 10,
        }
    }

    fn summary(state: RipState) -> DiscSummary {
        DiscSummary {
            id: id(),
            rip_id: "r".into(),
            created_at: 1,
            state,
            error: None,
            verdict: None,
            album: String::new(),
            album_artist: String::new(),
            track_count: 1,
            bytes: 0,
            send: None,
        }
    }

    #[test]
    fn board_keeps_last_progress_until_disc_finishes() {
        let b = ProgressBoard::default();
        b.apply(&LocalEvent::Progress {
            disc: id(),
            progress: progress(),
        });
        assert_eq!(b.get(&id()), Some(progress()));
        b.apply(&LocalEvent::Disc(summary(RipState::Encoding)));
        assert!(b.get(&id()).is_some());
        b.apply(&LocalEvent::Disc(summary(RipState::Done)));
        assert!(b.get(&id()).is_none());
    }
}
