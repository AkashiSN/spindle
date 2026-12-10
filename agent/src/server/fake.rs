//! 偽の spindle サーバ（試験用）。差分は「desired」と「最後に受け入れた報告（current）」から本体と同じ
//! 規則で作る: 追加 / 更新（同じパス）/ 更新 + 移動 / 移動 / 削除（desired にも hold にも無い current）。
//! hold は `held` に入れた track_id（既存の写しに触らない）。プレイリストは名前（= dest_path）で同じ規則

use std::collections::BTreeMap;
use std::io::Write;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use agent_proto::*;
use sha2::{Digest, Sha256};
use spindle_cd::sendproto::{
    BeginRequest, ChunkResponse, DraftState, DraftUpdate, DraftUpdated, FileProgress, FileVerify,
    LibraryAudio, LibraryAudioRequest, PublishRequest, RipManifest, RipStatus, ServerRipState,
    SERVER_CHUNK_MAX,
};

use crate::progress::ProgressSent;
use crate::server::{CatalogFetch, Confirmed, Fetch, Reported, Server, NOT_ADOPTABLE_PAIR_STOP};
use crate::{Error, Result};

#[derive(Default)]
struct World {
    device_uuid: String,
    generation: i64,
    pending_reevaluation: bool,
    desired: BTreeMap<i64, (ManifestItem, Vec<u8>)>,
    held: BTreeMap<i64, String>,
    playlists: BTreeMap<i64, ManifestPlaylist>,
    current: Vec<ReportTrack>,
    current_playlists: Vec<ReportPlaylist>,
    open: Option<Plan>,
    next_plan: i64,
    next_op: u64,
    reports: Vec<ReportRequest>,
    abandons: Vec<AbandonRequest>,
    /// track_id → 412 を返す回数
    fetch_changed: BTreeMap<i64, u32>,
    /// track_id → この回数だけ、半分まで書いて切る
    fetch_cut: BTreeMap<i64, u32>,
    fetch_log: Vec<(i64, u64)>,
    /// report をこの回数だけ通信エラーにする（受け付けない）
    report_fail: u32,
    /// pair が呼ばれた回数（ワンタイムコードを使った回数）
    pair_calls: u32,
    /// 直近の pair に渡された adopt_uuid
    last_pair_adopt_uuid: Option<String>,
    /// adopt_uuid 付きの pair を 409 not_adoptable 相当で断る
    adopt_refused: bool,
    adopt_calls: Vec<AdoptRequest>,
    /// adopt をこの回数だけ通信エラーにする
    adopt_fail: u32,
    /// progress に届いた要求（受け付けた・断った・失敗させたものすべて）
    progress_log: Vec<ProgressRequest>,
    /// 受け付けた（`Ok` を返した）progress の数
    progress_accepted: usize,
    /// progress を 404（古いサーバ）で断る
    progress_not_found: bool,
    /// progress をこの回数だけ通信エラーにする
    progress_fail: u32,
    /// トークンを持たない（CLI の pair が作るサーバ）。`use_token` まで、トークンの要る呼び出しを断る
    anonymous: bool,
    catalog: Option<CatalogResponse>,
    /// 画像の sha256 → 本体
    artwork: BTreeMap<String, Vec<u8>>,
    /// catalog をこの回数だけ通信エラーにする
    catalog_fail: u32,
    /// artwork をこの回数だけ通信エラーにする
    artwork_fail: u32,
    /// 吸い出しの設定。None なら 404（古いサーバ）
    rip_settings: Option<RipSettings>,
    /// rip_settings をこの回数だけ通信エラーにする
    rip_settings_fail: u32,
    rips: RipWorld,
}

/// 受け手（Mac の取り込みの受け口）の偽物。本物（`src/import/macrip`）と同じ規則で動く
#[derive(Default)]
struct RipWorld {
    rips: BTreeMap<String, FakeRip>,
    /// `rip_chunk` を呼ばれた回数（失敗させたものも数える。1 始まりの番号づけに使う）
    chunk_calls: u32,
    /// この番号（1 始まり）のチャンクを 1 回だけ回線の失敗にする
    cut_chunk_at: Option<u32>,
    /// この番号以降のチャンクを `AccessLogin` にする（`restore_access` まで）
    expire_access_at: Option<u32>,
    /// 次の新規の公開の応答だけ失う
    lose_publish_response: bool,
    /// 次に照合される、この名前のファイルを失敗にする（1 回）
    verify_fail_once: Vec<String>,
    /// この名前のファイルを、あと n 回の問い合わせの間 Verifying にしておく
    verify_delay: BTreeMap<String, u32>,
    /// 一括の問い合わせの 1 要求あたりの件数（分割の確認用）
    status_batches: Vec<usize>,
    /// 公開を受理した回数
    publishes: u32,
    /// すべての rip_* を `AccessLogin` にする（`restore_access` まで。本物の Access は要求を問わず断る）
    expire_access_all: bool,
    /// `rip_begin` を呼ばれた回数
    begin_calls: u32,
    /// 受け取ったチャンク（rip_id, ファイル名, offset, 長さ）。断ったものは入れない
    chunk_log: Vec<(String, String, u64, usize)>,
    /// この番号（1 始まり）のチャンクは受け取ってから応答だけ失う（`Error::Network`。1 回だけ）
    lose_chunk_response_at: Option<u32>,
    /// 次のこの回数のチャンクを、受け取らずに今の受け取り済みの位置の 409 offset で断る
    refuse_offset: u32,
    /// 次の `rip_status` の応答を、処理を終えてから止める（`FakePause::release` まで）
    pause_status: Option<FakePause>,
    /// 次の `rip_draft` の応答を、処理を終えてから止める（`FakePause::release` まで）
    pause_draft: Option<FakePause>,
    /// 次のこの回数の `rip_draft` を、受け取らずに今の版の 409 draft_conflict で断る
    draft_conflicts: u32,
    /// Library に音声が揃っている盤の rip_id（受信記録が無い begin を 409 already_placed で断る。本物の D-124）
    library_has: Vec<String>,
    /// Library の実ファイルでの確かめの答え（PCM MD5 → Verified / Unconfirmed。無ければ Absent）
    library_audio: BTreeMap<String, LibraryAudio>,
    /// `library_audio` をこの回数だけ回線の失敗にする
    library_audio_fail: u32,
    /// `library_audio` に届いた要求（失敗させたものも含む）
    library_audio_calls: Vec<LibraryAudioRequest>,
}

/// 応答を遅らせる関門（試験用）。サーバ側の処理は済ませ、世界の鍵を離してから止まる
#[derive(Clone, Default)]
pub struct FakePause(Arc<(Mutex<(bool, bool)>, Condvar)>);

impl FakePause {
    /// 応答がここに届くまで待つ（`timeout` で諦めたら false）
    pub fn wait_reached(&self, timeout: Duration) -> bool {
        let (m, cv) = &*self.0;
        let g = m.lock().unwrap_or_else(PoisonError::into_inner);
        let (g, _) = cv
            .wait_timeout_while(g, timeout, |(reached, _)| !*reached)
            .unwrap_or_else(PoisonError::into_inner);
        g.0
    }

    /// 止めた応答を返させる
    pub fn release(&self) {
        let (m, cv) = &*self.0;
        m.lock().unwrap_or_else(PoisonError::into_inner).1 = true;
        cv.notify_all();
    }

    /// 止まる側: 届いたことを知らせ、`release` まで待つ（試験の差し込み口からも使える）
    pub fn arrive_and_wait(&self) {
        let (m, cv) = &*self.0;
        let mut g = m.lock().unwrap_or_else(PoisonError::into_inner);
        g.0 = true;
        cv.notify_all();
        while !g.1 {
            g = cv.wait(g).unwrap_or_else(PoisonError::into_inner);
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum FakeFileState {
    Receiving,
    Complete,
    Verifying,
    Verified,
    Failed(String),
}

impl FakeFileState {
    fn verify(&self) -> FileVerify {
        match self {
            Self::Receiving | Self::Complete => FileVerify::Pending,
            Self::Verifying => FileVerify::Verifying,
            Self::Verified => FileVerify::Verified,
            Self::Failed(r) => FileVerify::Failed { reason: r.clone() },
        }
    }
}

struct FakeFile {
    total: u64,
    bytes: Vec<u8>,
    state: FakeFileState,
}

struct FakeRip {
    /// `set_rip_state` が受信記録なしの rip_id に作る殻では None
    manifest: Option<RipManifest>,
    generation: u32,
    files: BTreeMap<String, FakeFile>,
    state: ServerRipState,
    published: Option<PublishRequest>,
    draft: Option<(u64, String)>,
    server_edited: bool,
    seq: u64,
}

fn rip_err(status: u16, code: &str) -> Error {
    Error::Rip {
        status,
        code: code.to_owned(),
        message: None,
        received: None,
        rev: None,
    }
}

impl FakeRip {
    fn new(m: &RipManifest, generation: u32, seq: u64) -> Self {
        Self {
            manifest: Some(m.clone()),
            generation,
            files: m
                .files
                .iter()
                .map(|f| {
                    (
                        f.name.clone(),
                        FakeFile {
                            total: f.size,
                            bytes: Vec::new(),
                            state: FakeFileState::Receiving,
                        },
                    )
                })
                .collect(),
            state: ServerRipState::Receiving,
            published: None,
            draft: None,
            server_edited: false,
            seq,
        }
    }

    /// 受信中の再開。sha256 / size が変わったファイルは空の Receiving に戻し、マニフェストを新しい方にする
    /// （本物の `resume`。変わっていないファイルの受け取り済みはそのまま）
    fn resume(&mut self, m: &RipManifest) {
        let changed: Vec<String> = m
            .files
            .iter()
            .filter(|f| {
                self.manifest
                    .as_ref()
                    .and_then(|o| o.files.iter().find(|o| o.name == f.name))
                    .is_none_or(|o| o.sha256 != f.sha256 || o.size != f.size)
            })
            .map(|f| f.name.clone())
            .collect();
        if changed.is_empty() {
            return;
        }
        for f in &m.files {
            if changed.contains(&f.name) {
                self.files.insert(
                    f.name.clone(),
                    FakeFile {
                        total: f.size,
                        bytes: Vec::new(),
                        state: FakeFileState::Receiving,
                    },
                );
            }
        }
        self.manifest = Some(m.clone());
        self.seq += 1;
    }

    /// 照合を 1 回の問い合わせぶん進める（遅延の間は Verifying、終われば sha256 を見る）
    fn advance(&mut self, w: &mut RipWorldFaults) {
        let Some(m) = self.manifest.as_ref() else {
            return;
        };
        for mf in &m.files {
            let Some(f) = self.files.get_mut(&mf.name) else {
                continue;
            };
            if !matches!(f.state, FakeFileState::Complete | FakeFileState::Verifying) {
                continue;
            }
            if let Some(d) = w.delay.get_mut(&mf.name).filter(|d| **d > 0) {
                *d -= 1;
                f.state = FakeFileState::Verifying;
                continue;
            }
            let reason = if let Some(i) = w.fail_once.iter().position(|n| *n == mf.name) {
                w.fail_once.remove(i);
                Some("照合に失敗（偽）".to_owned())
            } else if sha256_hex(&f.bytes) != mf.sha256 {
                Some("sha256 が一致しない".to_owned())
            } else {
                None
            };
            match reason {
                // 本物と同じく、失敗はファイルを捨てて received を 0 に戻す
                Some(r) => {
                    f.bytes.clear();
                    f.state = FakeFileState::Failed(r);
                }
                None => f.state = FakeFileState::Verified,
            }
        }
    }

    fn status(&self, rip_id: &str) -> RipStatus {
        let files = self
            .manifest
            .as_ref()
            .map(|m| {
                m.files
                    .iter()
                    .filter_map(|mf| {
                        let f = self.files.get(&mf.name)?;
                        Some(FileProgress {
                            name: mf.name.clone(),
                            total: f.total,
                            received: f.bytes.len() as u64,
                            verify: f.state.verify(),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        RipStatus {
            rip_id: rip_id.to_owned(),
            state: self.state,
            generation: (self.generation > 0).then_some(self.generation),
            files,
            inbox: None,
            draft: self.draft.as_ref().map(|(rev, sha)| DraftState {
                rev: *rev,
                sha256: sha.clone(),
                server_edited: self.server_edited,
            }),
            can_resend: matches!(self.state, ServerRipState::Discarded),
            seq: self.seq,
        }
    }
}

/// `advance` に渡す、照合の障害注入の取り出し
struct RipWorldFaults {
    fail_once: Vec<String>,
    delay: BTreeMap<String, u32>,
}

impl RipWorld {
    /// `expire_access_all` の間は Access のログインを求める
    fn access(&self) -> Result<()> {
        if self.expire_access_all {
            return Err(Error::AccessLogin {
                app: "https://spindle.fake".to_owned(),
            });
        }
        Ok(())
    }

    /// 障害注入を `advance` の間だけ取り出す（rips を借りたまま触れるように）
    fn faults(&mut self) -> RipWorldFaults {
        RipWorldFaults {
            fail_once: std::mem::take(&mut self.verify_fail_once),
            delay: std::mem::take(&mut self.verify_delay),
        }
    }

    fn restore(&mut self, f: RipWorldFaults) {
        self.verify_fail_once = f.fail_once;
        self.verify_delay = f.delay;
    }

    /// 照合を進めてから状態を返す。受信記録が無ければ `Unknown`
    fn status(&mut self, rip_id: &str) -> RipStatus {
        let mut f = self.faults();
        let s = match self.rips.get_mut(rip_id) {
            Some(rip) => {
                rip.advance(&mut f);
                rip.status(rip_id)
            }
            None => RipStatus {
                rip_id: rip_id.to_owned(),
                state: ServerRipState::Unknown,
                generation: None,
                files: Vec::new(),
                inbox: None,
                draft: None,
                can_resend: true,
                seq: 0,
            },
        };
        self.restore(f);
        s
    }
}

#[derive(Clone, Default)]
pub struct FakeServer(Arc<Mutex<World>>);

impl FakeServer {
    fn w(&self) -> MutexGuard<'_, World> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

pub fn sha256_hex(b: &[u8]) -> String {
    Sha256::digest(b)
        .iter()
        .map(|x| format!("{x:02x}"))
        .collect()
}

impl FakeServer {
    pub fn new(device_uuid: &str) -> Self {
        let s = Self::default();
        {
            let mut w = s.w();
            w.device_uuid = device_uuid.to_owned();
            w.generation = 1;
            w.next_plan = 1;
        }
        s
    }

    /// 曲を desired に入れる（トークンは中身とパスから作る）
    pub fn put_track(&self, track_id: i64, dest_path: &str, bytes: &[u8]) -> ManifestItem {
        let sha = sha256_hex(bytes);
        let item = ManifestItem {
            track_id,
            dest_path: dest_path.to_owned(),
            token: sha256_hex(format!("tok:{track_id}:{sha}").as_bytes()),
            size: bytes.len() as u64,
            sha256: sha,
            rel_path: dest_path.to_owned(),
            source: "master".to_owned(),
        };
        let mut w = self.w();
        w.held.remove(&track_id);
        w.desired.insert(track_id, (item.clone(), bytes.to_vec()));
        item
    }

    /// `put_track` の後で、Library の `rel_path` と送る元の種類を指定する
    pub fn set_origin(&self, track_id: i64, rel_path: &str, source: &str) {
        if let Some((item, _)) = self.w().desired.get_mut(&track_id) {
            item.rel_path = rel_path.to_owned();
            item.source = source.to_owned();
        }
    }

    pub fn remove_track(&self, track_id: i64) {
        self.w().desired.remove(&track_id);
    }

    pub fn hold(&self, track_id: i64, reason: &str) {
        let mut w = self.w();
        w.desired.remove(&track_id);
        w.held.insert(track_id, reason.to_owned());
    }

    pub fn put_playlist(&self, playlist_id: i64, name: &str, tracks: &[i64]) {
        let token = sha256_hex(format!("pl:{playlist_id}:{name}:{tracks:?}").as_bytes());
        self.w().playlists.insert(
            playlist_id,
            ManifestPlaylist {
                playlist_id,
                name: name.to_owned(),
                token,
                tracks: tracks.to_vec(),
            },
        );
    }

    pub fn remove_playlist(&self, playlist_id: i64) {
        self.w().playlists.remove(&playlist_id);
    }

    pub fn set_pending_reevaluation(&self, v: bool) {
        self.w().pending_reevaluation = v;
    }

    pub fn bump_generation(&self) {
        self.w().generation += 1;
    }

    pub fn fail_fetch_changed(&self, track_id: i64, times: u32) {
        self.w().fetch_changed.insert(track_id, times);
    }

    pub fn cut_fetch(&self, track_id: i64, times: u32) {
        self.w().fetch_cut.insert(track_id, times);
    }

    pub fn fail_report(&self, times: u32) {
        self.w().report_fail = times;
    }

    pub fn fetch_log(&self) -> Vec<(i64, u64)> {
        self.w().fetch_log.clone()
    }

    /// pair（ワンタイムコードの消費）が呼ばれた回数
    pub fn pair_calls(&self) -> u32 {
        self.w().pair_calls
    }

    /// 直近の pair に渡された adopt_uuid
    pub fn last_pair_adopt_uuid(&self) -> Option<String> {
        self.w().last_pair_adopt_uuid.clone()
    }

    /// adopt_uuid 付きの pair を断る（409 `not_adoptable` 相当）
    pub fn set_adopt_refused(&self, v: bool) {
        self.w().adopt_refused = v;
    }

    /// トークン無しのサーバにする（CLI の pair と同じ）。adopt は `use_token` の後でないと断る
    pub fn set_anonymous(&self) {
        self.w().anonymous = true;
    }

    /// adopt をこの回数だけ通信エラーにする
    pub fn fail_adopt(&self, times: u32) {
        self.w().adopt_fail = times;
    }

    /// adopt に届いた要求（成功・失敗とも記録する）
    pub fn adopt_calls(&self) -> Vec<AdoptRequest> {
        self.w().adopt_calls.clone()
    }

    /// 目録を置く（etag は内容から作る）
    pub fn set_catalog(&self, c: CatalogResponse) {
        self.w().catalog = Some(c);
    }

    pub fn set_artwork(&self, hash: &str, bytes: &[u8]) {
        self.w().artwork.insert(hash.to_owned(), bytes.to_vec());
    }

    /// artwork をこの回数だけ通信エラーにする
    pub fn fail_artwork(&self, times: u32) {
        self.w().artwork_fail = times;
    }

    pub fn set_rip_settings(&self, s: RipSettings) {
        self.w().rip_settings = Some(s);
    }

    /// rip_settings をこの回数だけ通信エラーにする
    pub fn fail_rip_settings(&self, times: u32) {
        self.w().rip_settings_fail = times;
    }

    /// catalog をこの回数だけ通信エラーにする
    pub fn fail_catalog(&self, times: u32) {
        self.w().catalog_fail = times;
    }

    /// progress に届いた要求（断った・失敗させたものも含む）
    pub fn progress_log(&self) -> Vec<ProgressRequest> {
        self.w().progress_log.clone()
    }

    /// 受け付けた progress の数
    pub fn progress_accepted(&self) -> usize {
        self.w().progress_accepted
    }

    /// progress を 404（ルートが無い古いサーバ）で断る
    pub fn set_progress_not_found(&self, v: bool) {
        self.w().progress_not_found = v;
    }

    /// progress をこの回数だけ通信エラーにする
    pub fn fail_progress(&self, times: u32) {
        self.w().progress_fail = times;
    }

    pub fn reports(&self) -> Vec<ReportRequest> {
        self.w().reports.clone()
    }

    pub fn abandons(&self) -> Vec<AbandonRequest> {
        self.w().abandons.clone()
    }

    pub fn current(&self) -> Vec<ReportTrack> {
        self.w().current.clone()
    }

    pub fn open(&self) -> Option<Plan> {
        self.w().open.clone()
    }

    /// 現在の差分（本体の差分と同じ分類）
    pub fn diff(&self) -> DiffView {
        let w = self.w();
        let mut items = Vec::new();
        let cur: BTreeMap<i64, &ReportTrack> = w.current.iter().map(|c| (c.track_id, c)).collect();
        for (id, (d, _)) in &w.desired {
            let base = ItemOp {
                op: OpKind::Add,
                track_id: *id,
                from: None,
                to: Some(d.dest_path.clone()),
                token: Some(d.token.clone()),
                size: d.size,
                sha256: Some(d.sha256.clone()),
            };
            match cur.get(id) {
                None => items.push(base),
                Some(c) if c.token == d.token && c.dest_path == d.dest_path => {}
                Some(c) => {
                    let op = match (c.token == d.token, c.dest_path == d.dest_path) {
                        (false, true) => OpKind::Update,
                        (true, false) => OpKind::Move,
                        _ => OpKind::UpdateMove,
                    };
                    items.push(ItemOp {
                        op,
                        from: Some(c.dest_path.clone()),
                        ..base
                    });
                }
            }
        }
        for c in &w.current {
            if !w.desired.contains_key(&c.track_id) && !w.held.contains_key(&c.track_id) {
                items.push(ItemOp {
                    op: OpKind::Delete,
                    track_id: c.track_id,
                    from: Some(c.dest_path.clone()),
                    to: None,
                    token: None,
                    size: c.size,
                    sha256: None,
                });
            }
        }
        items.sort_by_key(|o| (o.op, o.track_id));
        let held = w
            .held
            .iter()
            .map(|(id, r)| Held {
                track_id: *id,
                reason: r.clone(),
                waiting: true,
                has_copy: cur.contains_key(id),
            })
            .collect();
        let curp: BTreeMap<i64, &ReportPlaylist> = w
            .current_playlists
            .iter()
            .map(|c| (c.playlist_id, c))
            .collect();
        let mut playlists = Vec::new();
        for (id, p) in &w.playlists {
            match curp.get(id) {
                None => playlists.push(PlaylistOp {
                    op: PlaylistOpKind::Add,
                    playlist_id: *id,
                    from: None,
                    to: Some(p.name.clone()),
                    token: Some(p.token.clone()),
                }),
                Some(c) if c.token == p.token && c.name == p.name => {}
                Some(c) => playlists.push(PlaylistOp {
                    op: PlaylistOpKind::Update,
                    playlist_id: *id,
                    from: Some(c.name.clone()),
                    to: Some(p.name.clone()),
                    token: Some(p.token.clone()),
                }),
            }
        }
        for c in &w.current_playlists {
            if !w.playlists.contains_key(&c.playlist_id) {
                playlists.push(PlaylistOp {
                    op: PlaylistOpKind::Delete,
                    playlist_id: c.playlist_id,
                    from: Some(c.name.clone()),
                    to: None,
                    token: None,
                });
            }
        }
        DiffView {
            items,
            held,
            playlists,
            playlist_errors: vec![],
        }
    }

    fn plan_token(&self, diff: &DiffView) -> String {
        let w = self.w();
        let body = format!("{}:{diff:?}", w.generation);
        sha256_hex(body.as_bytes())
    }

    /// 報告で current を置き換えたのと同じことを、試験の前提として直接行う
    pub fn set_current(&self, tracks: Vec<ReportTrack>, playlists: Vec<ReportPlaylist>) {
        let mut w = self.w();
        w.current = tracks;
        w.current_playlists = playlists;
    }

    // ---- Mac の取り込みの受け手（rip_*）と障害注入 ----

    /// n 回目（1 始まり）の `rip_chunk` を、何も受け取らずに `Error::Network` にする（1 回だけ）
    pub fn cut_chunk_after(&self, n: u32) {
        self.w().rips.cut_chunk_at = Some(n);
    }

    /// n 回目（1 始まり）の `rip_chunk` から `Error::AccessLogin` にする（`restore_access` まで）
    pub fn expire_access_after_chunks(&self, n: u32) {
        self.w().rips.expire_access_at = Some(n);
    }

    /// ログインし直した状態に戻す
    pub fn restore_access(&self) {
        self.w().rips.expire_access_at = None;
        self.w().rips.expire_access_all = false;
    }

    /// 次にそのファイルを照合するとき 1 回だけ失敗にする（状態は Failed、received は 0 に戻る）
    pub fn verify_fail_once(&self, name: &str) {
        self.w().rips.verify_fail_once.push(name.to_owned());
    }

    /// そのファイルを、`polls` 回の問い合わせの間 Verifying にしておく
    pub fn verify_delay(&self, name: &str, polls: u32) {
        self.w().rips.verify_delay.insert(name.to_owned(), polls);
    }

    /// 次の公開は行うが、その応答だけ `Error::Network` にする（1 回だけ）
    pub fn lose_publish_response(&self) {
        self.w().rips.lose_publish_response = true;
    }

    /// 受信記録の状態を直接決める（無ければ殻を作る）
    pub fn set_rip_state(&self, rip_id: &str, state: ServerRipState) {
        let mut w = self.w();
        let rip = w
            .rips
            .rips
            .entry(rip_id.to_owned())
            .or_insert_with(|| FakeRip {
                manifest: None,
                generation: 0,
                files: BTreeMap::new(),
                state,
                published: None,
                draft: None,
                server_edited: false,
                seq: 0,
            });
        rip.state = state;
        rip.seq += 1;
    }

    /// サーバで人が下書きを直した状態にする
    pub fn set_server_edited(&self, rip_id: &str) {
        if let Some(r) = self.w().rips.rips.get_mut(rip_id) {
            r.server_edited = true;
            r.seq += 1;
        }
    }

    /// Mac の前の送り直しが届き、応答だけ失われた状態を作る（版とハッシュを置く）
    pub fn set_draft(&self, rip_id: &str, rev: u64, sha256: &str) {
        if let Some(r) = self.w().rips.rips.get_mut(rip_id) {
            r.draft = Some((rev, sha256.to_owned()));
            r.seq += 1;
        }
    }

    /// 受け取ったバイト（今の世代のそのファイル）
    pub fn rip_received(&self, rip_id: &str, name: &str) -> Option<Vec<u8>> {
        let w = self.w();
        Some(w.rips.rips.get(rip_id)?.files.get(name)?.bytes.clone())
    }

    /// 公開された内容
    pub fn rip_published(&self, rip_id: &str) -> Option<PublishRequest> {
        self.w().rips.rips.get(rip_id)?.published.clone()
    }

    /// 公開を受理した回数
    /// すべての rip_*（begin・チャンク・公開・状態・下書き）を `Error::AccessLogin` にする（`restore_access` まで）
    pub fn expire_access_all(&self) {
        self.w().rips.expire_access_all = true;
    }

    /// n 回目（1 始まり）の `rip_chunk` は受け取ってから応答だけ `Error::Network` にする（1 回だけ）
    pub fn lose_chunk_response_at(&self, n: u32) {
        self.w().rips.lose_chunk_response_at = Some(n);
    }

    /// 次の `times` 回のチャンクを、受け取らずに今の受け取り済みの位置の 409 offset で断る
    pub fn refuse_offset(&self, times: u32) {
        self.w().rips.refuse_offset = times;
    }

    /// この rip_id の盤の音声が Library に揃っているものとする（受信記録が無い begin を 409 already_placed で断る）
    pub fn set_library_has(&self, rip_id: &str) {
        self.w().rips.library_has.push(rip_id.to_owned());
    }

    /// [`Self::set_library_has`] を取り消す（Library 側で盤を外した模擬）
    pub fn clear_library_has(&self, rip_id: &str) {
        self.w().rips.library_has.retain(|r| r != rip_id);
    }

    /// 受信記録を消す（サーバの整理（GC）の模擬。以後の問い合わせは Unknown）
    pub fn forget_rip(&self, rip_id: &str) {
        self.w().rips.rips.remove(rip_id);
    }

    /// 次の `rip_status` の応答を止める（処理は済ませてから止まる）
    pub fn pause_next_status(&self) -> FakePause {
        let p = FakePause::default();
        self.w().rips.pause_status = Some(p.clone());
        p
    }

    /// 次の `rip_draft` の応答を止める（処理は済ませてから止まる）
    pub fn pause_next_draft(&self) -> FakePause {
        let p = FakePause::default();
        self.w().rips.pause_draft = Some(p.clone());
        p
    }

    /// 次の `times` 回の `rip_draft` を、受け取らずに今の版の 409 draft_conflict で断る
    pub fn refuse_draft(&self, times: u32) {
        self.w().rips.draft_conflicts = times;
    }

    /// サーバが持っている Mac の下書きの版とハッシュ
    pub fn rip_draft_state(&self, rip_id: &str) -> Option<(u64, String)> {
        self.w().rips.rips.get(rip_id)?.draft.clone()
    }

    /// `rip_begin` を呼ばれた回数
    pub fn rip_begin_calls(&self) -> u32 {
        self.w().rips.begin_calls
    }

    /// 受け取ったチャンク（rip_id, ファイル名, offset, 長さ）を受け取った順に
    pub fn rip_chunk_log(&self) -> Vec<(String, String, u64, usize)> {
        self.w().rips.chunk_log.clone()
    }

    pub fn rip_publish_count(&self) -> u32 {
        self.w().rips.publishes
    }

    /// `rip_chunk` を呼ばれた回数
    pub fn rip_chunk_calls(&self) -> u32 {
        self.w().rips.chunk_calls
    }

    /// 一括の問い合わせの各要求の件数（200 件ずつに分けたかの確認用）
    pub fn rip_status_batches(&self) -> Vec<usize> {
        self.w().rips.status_batches.clone()
    }

    /// Library の実ファイルでの確かめの答えを MD5 ごとに登録する（`Absent` は登録を消す）
    pub fn set_library_audio(&self, md5s: &[String], v: LibraryAudio) {
        let mut w = self.w();
        for m in md5s {
            match v {
                LibraryAudio::Absent => {
                    w.rips.library_audio.remove(m);
                }
                _ => {
                    w.rips.library_audio.insert(m.clone(), v);
                }
            }
        }
    }

    /// `library_audio` をこの回数だけ回線の失敗にする
    pub fn fail_library_audio(&self, times: u32) {
        self.w().rips.library_audio_fail = times;
    }

    /// `library_audio` に届いた要求（失敗させたものも含む）
    pub fn library_audio_calls(&self) -> Vec<LibraryAudioRequest> {
        self.w().rips.library_audio_calls.clone()
    }
}

impl Server for FakeServer {
    fn pair(&self, _code: &str, adopt_uuid: Option<&str>) -> Result<PairResponse> {
        let mut w = self.w();
        w.pair_calls += 1;
        w.last_pair_adopt_uuid = adopt_uuid.map(str::to_owned);
        if let Some(u) = adopt_uuid {
            if w.adopt_refused {
                return Err(Error::Stop(NOT_ADOPTABLE_PAIR_STOP.to_owned()));
            }
            w.device_uuid = u.to_owned();
        }
        Ok(PairResponse {
            device_uuid: w.device_uuid.clone(),
            device_name: "iPhone".to_owned(),
            token: "fake.token".to_owned(),
        })
    }

    /// 試験用の簡易規則: 曲は送られた `rel_path` と desired の `rel_path` の完全一致で付け替え、
    /// プレイリストは名前の完全一致。一致が無ければ `to` は `None`
    fn adopt(&self, r: &AdoptRequest) -> Result<AdoptResponse> {
        let mut w = self.w();
        if w.anonymous {
            // 本物の HttpServer はトークンが無ければ送らずに止める
            return Err(Error::Stop("トークンがありません（偽）".to_owned()));
        }
        w.adopt_calls.push(r.clone());
        if w.adopt_fail > 0 {
            w.adopt_fail -= 1;
            return Err(Error::Server("引き継ぎの送信に失敗（偽）".to_owned()));
        }
        let tracks = r
            .tracks
            .iter()
            .map(|t| IdMap {
                from: t.track_id,
                to: w
                    .desired
                    .values()
                    .find(|(i, _)| i.rel_path == t.rel_path)
                    .map(|(i, _)| i.track_id),
            })
            .collect();
        let playlists = r
            .playlists
            .iter()
            .map(|p| IdMap {
                from: p.playlist_id,
                to: w
                    .playlists
                    .values()
                    .find(|q| q.name == p.name)
                    .map(|q| q.playlist_id),
            })
            .collect();
        Ok(AdoptResponse { tracks, playlists })
    }

    fn use_token(&self, _token: &str) -> Result<()> {
        self.w().anonymous = false;
        Ok(())
    }

    fn manifest(&self) -> Result<ManifestResponse> {
        let diff = self.diff();
        let plan_token = self.plan_token(&diff);
        let w = self.w();
        Ok(ManifestResponse {
            device_uuid: w.device_uuid.clone(),
            device_name: "iPhone".to_owned(),
            generation: w.generation,
            plan_token,
            pending_reevaluation: w.pending_reevaluation,
            items: w.desired.values().map(|(i, _)| i.clone()).collect(),
            playlists: w.playlists.values().cloned().collect(),
            diff,
        })
    }

    fn fetch(
        &self,
        track_id: i64,
        token: &str,
        _size: u64,
        offset: u64,
        out: &mut dyn Write,
    ) -> Result<Fetch> {
        let mut w = self.w();
        w.fetch_log.push((track_id, offset));
        if let Some(n) = w.fetch_changed.get_mut(&track_id) {
            if *n > 0 {
                *n -= 1;
                return Ok(Fetch::Changed);
            }
        }
        let Some((item, bytes)) = w.desired.get(&track_id).cloned() else {
            return Ok(Fetch::Gone);
        };
        if item.token != token {
            return Ok(Fetch::Changed);
        }
        let rest = bytes.get(offset as usize..).unwrap_or_default();
        let cut = match w.fetch_cut.get_mut(&track_id) {
            Some(n) if *n > 0 => {
                *n -= 1;
                true
            }
            _ => false,
        };
        // 書いている間に（進捗の送信などで）呼び戻されても借用が重ならないよう、書く前に放す
        drop(w);
        if cut {
            out.write_all(&rest[..rest.len() / 2])?;
            return Err(Error::Server("受信が切れた（偽）".to_owned()));
        }
        out.write_all(rest)?;
        Ok(Fetch::Complete)
    }

    fn confirm(&self, plan_token: &str) -> Result<Confirmed> {
        if self.w().pending_reevaluation {
            return Ok(Confirmed::PendingReevaluation);
        }
        if let Some(open) = self.open() {
            return Ok(if open.plan_token == plan_token {
                Confirmed::Plan(open)
            } else {
                Confirmed::OpenPlanExists
            });
        }
        let diff = self.diff();
        let now = self.plan_token(&diff);
        if now != plan_token {
            return Ok(Confirmed::Changed { plan_token: now });
        }
        let mut w = self.w();
        let mut next = || {
            w.next_op += 1;
            format!("{:032x}", w.next_op)
        };
        let items: Vec<PlanItem> = diff
            .items
            .iter()
            .map(|o| PlanItem {
                op_id: next(),
                op: o.op,
                track_id: o.track_id,
                from: o.from.clone(),
                to: o.to.clone(),
                token: o.token.clone(),
                size: o.size,
                sha256: o.sha256.clone(),
            })
            .collect();
        let playlists: Vec<PlanPlaylist> = diff
            .playlists
            .iter()
            .map(|p| PlanPlaylist {
                op_id: next(),
                op: p.op,
                playlist_id: p.playlist_id,
                from: p.from.clone(),
                to: p.to.clone(),
                token: p.token.clone(),
            })
            .collect();
        let plan = Plan {
            plan_id: w.next_plan,
            generation: w.generation,
            plan_token: now,
            items,
            playlists,
        };
        w.next_plan += 1;
        w.open = Some(plan.clone());
        Ok(Confirmed::Plan(plan))
    }

    fn open_plan(&self) -> Result<Option<Plan>> {
        Ok(self.open())
    }

    fn report(&self, r: &ReportRequest) -> Result<Reported> {
        let mut w = self.w();
        if w.report_fail > 0 {
            w.report_fail -= 1;
            return Err(Error::Server("報告の送信に失敗（偽）".to_owned()));
        }
        w.reports.push(r.clone());
        if w.open.as_ref().map(|p| p.plan_id) != Some(r.plan_id) {
            return Ok(Reported::Closed);
        }
        if r.generation != w.generation {
            return Ok(Reported::GenerationMismatch);
        }
        w.current = r.state.tracks.clone();
        w.current_playlists = r.state.playlists.clone();
        w.open = None;
        Ok(Reported::Ok)
    }

    fn abandon(&self, plan_id: i64, a: &AbandonRequest) -> Result<Reported> {
        let mut w = self.w();
        w.abandons.push(a.clone());
        if w.open.as_ref().map(|p| p.plan_id) != Some(plan_id) {
            return Ok(Reported::Closed);
        }
        w.current = a.report.state.tracks.clone();
        w.current_playlists = a.report.state.playlists.clone();
        w.open = None;
        Ok(Reported::Ok)
    }

    /// 本体と同じく、open な計画でなければ 404、generation が違えば 409（どちらも `Stop`）
    fn progress(&self, plan_id: i64, r: &ProgressRequest) -> Result<ProgressSent> {
        let mut w = self.w();
        w.progress_log.push(r.clone());
        if w.progress_fail > 0 {
            w.progress_fail -= 1;
            return Err(Error::Server("進捗の送信に失敗（偽）".to_owned()));
        }
        if w.progress_not_found || w.open.as_ref().map(|p| p.plan_id) != Some(plan_id) {
            return Ok(ProgressSent::Stop);
        }
        if r.generation != w.generation {
            return Ok(ProgressSent::Stop);
        }
        w.progress_accepted += 1;
        Ok(ProgressSent::Ok)
    }

    fn catalog(&self, etag: Option<&str>) -> Result<CatalogFetch> {
        let mut w = self.w();
        if w.catalog_fail > 0 {
            w.catalog_fail -= 1;
            return Err(Error::Server("目録の取得に失敗（偽）".to_owned()));
        }
        let Some(c) = w.catalog.clone() else {
            return Err(Error::Server("目録が無い（偽）".to_owned()));
        };
        let body = serde_json::to_vec(&c.albums).map_err(|e| Error::Server(e.to_string()))?;
        let new = sha256_hex(&body);
        if etag == Some(new.as_str()) {
            return Ok(CatalogFetch::NotModified);
        }
        Ok(CatalogFetch::Fresh {
            etag: Some(new),
            body: c,
        })
    }

    fn rip_settings(&self) -> Result<Option<RipSettings>> {
        let mut w = self.w();
        if w.rip_settings_fail > 0 {
            w.rip_settings_fail -= 1;
            return Err(Error::Server("吸い出しの設定の取得に失敗（偽）".to_owned()));
        }
        Ok(w.rip_settings)
    }

    fn artwork(&self, hash: &str, out: &mut dyn Write) -> Result<bool> {
        let mut w = self.w();
        if w.artwork_fail > 0 {
            w.artwork_fail -= 1;
            return Err(Error::Server("画像の取得に失敗（偽）".to_owned()));
        }
        match w.artwork.get(hash) {
            Some(b) => {
                out.write_all(b)?;
                Ok(true)
            }
            None => Ok(false),
        }
    }

    fn rip_begin(&self, r: &BeginRequest) -> Result<RipStatus> {
        let mut w = self.w();
        w.rips.access()?;
        w.rips.begin_calls += 1;
        let id = r.manifest.rip_id.clone();
        let rips = &mut w.rips;
        let fresh = rips.rips.get(&id).is_none_or(|rip| rip.manifest.is_none());
        if fresh && rips.library_has.contains(&id) {
            return Err(Error::Rip {
                status: 409,
                code: "already_placed".to_owned(),
                message: Some(
                    "同じ音声の盤がもう Library にあります（サーバで取り込み済みなど）".to_owned(),
                ),
                received: None,
                rev: None,
            });
        }
        match rips.rips.get_mut(&id) {
            // 殻（受信記録の中身が無い）は新しく作る
            Some(rip) if rip.manifest.is_none() => {
                *rip = FakeRip::new(&r.manifest, 1, rip.seq + 1);
            }
            None => {
                rips.rips
                    .insert(id.clone(), FakeRip::new(&r.manifest, 1, 1));
            }
            Some(rip) => {
                if rip
                    .manifest
                    .as_ref()
                    .is_some_and(|m| m.content_sha256 != r.manifest.content_sha256)
                {
                    return Err(rip_err(409, "rip_content_mismatch"));
                }
                // 本物の `decide_begin`: 受信中は再開、公開済みは resend の有無と状態で決まる
                match (rip.state, r.resend) {
                    (ServerRipState::Receiving, _) => rip.resume(&r.manifest),
                    (_, false) => {}
                    (ServerRipState::PendingApproval | ServerRipState::Approved, true) => {
                        return Err(rip_err(409, "still_in_inbox"));
                    }
                    (ServerRipState::Placed, true) => return Err(rip_err(409, "already_placed")),
                    (ServerRipState::Unconfirmed, true) => return Err(rip_err(409, "uncertain")),
                    (ServerRipState::Discarded | ServerRipState::Unknown, true) => {
                        *rip = FakeRip::new(&r.manifest, rip.generation + 1, rip.seq + 1);
                    }
                }
            }
        }
        Ok(rips.status(&id))
    }

    fn rip_chunk(
        &self,
        rip_id: &str,
        generation: u32,
        name: &str,
        offset: u64,
        bytes: &[u8],
    ) -> Result<ChunkResponse> {
        let mut w = self.w();
        let rips = &mut w.rips;
        rips.chunk_calls += 1;
        let n = rips.chunk_calls;
        if rips.expire_access_all || rips.expire_access_at.is_some_and(|at| n >= at) {
            return Err(Error::AccessLogin {
                app: "https://spindle.fake".to_owned(),
            });
        }
        if rips.cut_chunk_at == Some(n) {
            rips.cut_chunk_at = None;
            return Err(Error::Network("チャンクの送信が切れた（偽）".to_owned()));
        }
        let rip = rips
            .rips
            .get_mut(rip_id)
            .ok_or_else(|| rip_err(409, "generation"))?;
        if rip.generation != generation || rip.state != ServerRipState::Receiving {
            return Err(rip_err(409, "generation"));
        }
        let Some(f) = rip.files.get_mut(name) else {
            return Err(rip_err(400, "bad_request"));
        };
        if bytes.len() > SERVER_CHUNK_MAX {
            return Err(rip_err(413, "too_large"));
        }
        if offset.saturating_add(bytes.len() as u64) > f.total {
            return Err(rip_err(400, "bad_request"));
        }
        let offset_err = |received: u64| Error::Rip {
            status: 409,
            code: "offset".to_owned(),
            message: None,
            received: Some(received),
            rev: None,
        };
        match f.state {
            FakeFileState::Complete | FakeFileState::Verifying | FakeFileState::Verified => {
                if bytes.is_empty() && offset == f.total {
                    return Ok(ChunkResponse {
                        received: f.total,
                        complete: true,
                        verify: f.state.verify(),
                    });
                }
                return Err(offset_err(f.total));
            }
            FakeFileState::Receiving | FakeFileState::Failed(_) => {}
        }
        if rips.refuse_offset > 0 {
            rips.refuse_offset -= 1;
            return Err(offset_err(f.bytes.len() as u64));
        }
        if offset == 0 {
            // 0 からの送り直しは .part を作り直す（空の本文でも）
            f.bytes.clear();
        } else if f.bytes.len() as u64 != offset {
            return Err(offset_err(f.bytes.len() as u64));
        }
        f.bytes.extend_from_slice(bytes);
        rips.chunk_log
            .push((rip_id.to_owned(), name.to_owned(), offset, bytes.len()));
        f.state = if f.bytes.len() as u64 == f.total {
            FakeFileState::Complete
        } else {
            FakeFileState::Receiving
        };
        rip.seq += 1;
        if rips.lose_chunk_response_at == Some(n) {
            rips.lose_chunk_response_at = None;
            return Err(Error::Network("チャンクの応答が失われた（偽）".to_owned()));
        }
        Ok(ChunkResponse {
            received: f.bytes.len() as u64,
            complete: f.state == FakeFileState::Complete,
            verify: FileVerify::Pending,
        })
    }

    fn rip_publish(&self, rip_id: &str, r: &PublishRequest) -> Result<RipStatus> {
        let mut w = self.w();
        w.rips.access()?;
        let rips = &mut w.rips;
        let mut faults = rips.faults();
        let res = match rips.rips.get_mut(rip_id) {
            None => Err(rip_err(409, "generation")),
            Some(rip) if rip.generation != r.generation => Err(rip_err(409, "generation")),
            // 公開済みの再送は既存の状態を返す（冪等）
            Some(rip) if rip.state != ServerRipState::Receiving => Ok((rip.status(rip_id), false)),
            Some(rip) => {
                rip.advance(&mut faults);
                if rip
                    .files
                    .values()
                    .all(|f| f.state == FakeFileState::Verified)
                {
                    rip.state = ServerRipState::PendingApproval;
                    rip.published = Some(r.clone());
                    rip.draft = Some((1, r.draft_sha256.clone()));
                    rip.seq += 1;
                    Ok((rip.status(rip_id), true))
                } else {
                    Err(rip_err(409, "not_complete"))
                }
            }
        };
        rips.restore(faults);
        let (s, newly) = res?;
        if newly {
            rips.publishes += 1;
            if std::mem::take(&mut rips.lose_publish_response) {
                return Err(Error::Network("公開の応答が失われた（偽）".to_owned()));
            }
        }
        Ok(s)
    }

    fn rip_status(&self, rip_ids: &[String]) -> Result<Vec<RipStatus>> {
        let mut w = self.w();
        w.rips.access()?;
        let mut out = Vec::with_capacity(rip_ids.len());
        for ids in rip_ids.chunks(crate::server::STATUS_BATCH) {
            w.rips.status_batches.push(ids.len());
            for id in ids {
                out.push(w.rips.status(id));
            }
        }
        let pause = w.rips.pause_status.take();
        drop(w);
        if let Some(p) = pause {
            p.arrive_and_wait();
        }
        Ok(out)
    }

    /// 本物（`library_audio::decide`）と同じ順の規則: 重複 → Unconfirmed、登録の無い MD5 → Absent、
    /// Unconfirmed の MD5 がある → Unconfirmed、それ以外 → Verified
    fn library_audio(&self, req: &LibraryAudioRequest) -> Result<LibraryAudio> {
        let mut w = self.w();
        w.rips.library_audio_calls.push(req.clone());
        if w.rips.library_audio_fail > 0 {
            w.rips.library_audio_fail -= 1;
            return Err(Error::Network("Library の確かめが切れた（偽）".to_owned()));
        }
        w.rips.access()?;
        let mut seen = std::collections::BTreeSet::new();
        if !req.pcm_md5s.iter().all(|m| seen.insert(m)) {
            return Ok(LibraryAudio::Unconfirmed);
        }
        let got: Vec<Option<LibraryAudio>> = req
            .pcm_md5s
            .iter()
            .map(|m| w.rips.library_audio.get(m).copied())
            .collect();
        if got.iter().any(Option::is_none) {
            return Ok(LibraryAudio::Absent);
        }
        if got.contains(&Some(LibraryAudio::Unconfirmed)) {
            return Ok(LibraryAudio::Unconfirmed);
        }
        Ok(LibraryAudio::Verified)
    }

    fn rip_draft(&self, rip_id: &str, u: &DraftUpdate) -> Result<DraftUpdated> {
        let mut w = self.w();
        w.rips.access()?;
        let res = Self::draft_locked(&mut w, rip_id, u);
        let pause = w.rips.pause_draft.take();
        drop(w);
        if let Some(p) = pause {
            p.arrive_and_wait();
        }
        res
    }
}

impl FakeServer {
    fn draft_locked(w: &mut World, rip_id: &str, u: &DraftUpdate) -> Result<DraftUpdated> {
        let forced = w.rips.draft_conflicts > 0;
        if forced {
            w.rips.draft_conflicts -= 1;
        }
        let Some(rip) = w
            .rips
            .rips
            .get_mut(rip_id)
            .filter(|r| r.published.is_some())
        else {
            return Err(rip_err(409, "not_published"));
        };
        if rip.server_edited {
            return Err(rip_err(409, "server_edited"));
        }
        if rip.state != ServerRipState::PendingApproval {
            return Err(rip_err(409, "not_pending"));
        }
        let (rev, sha) = rip.draft.clone().unwrap_or_default();
        if sha == u.draft_sha256 && !forced {
            return Ok(DraftUpdated { rev });
        }
        if rev != u.base_rev || forced {
            return Err(Error::Rip {
                status: 409,
                code: "draft_conflict".to_owned(),
                message: None,
                received: None,
                rev: Some(rev),
            });
        }
        rip.draft = Some((rev + 1, u.draft_sha256.clone()));
        rip.seq += 1;
        Ok(DraftUpdated { rev: rev + 1 })
    }
}
