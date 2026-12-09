//! 送った盤の状態の問い合わせと却下の記録（`import::macrip::status`、Inbox の API の却下・再開・破棄。
//! 計画 5 Task 5）。状態はファイル（受信記録・Inbox のディレクトリ）を正とし、DB を失っても同じ答えか
//! 「確かめられない」を返すことを確かめる。公開済みの状態は多くの試験で受信記録と公開先を直接作る
//! （公開の手順そのものは tests/macrip_publish.rs）

#![cfg(target_os = "linux")]

use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex, OnceLock};
use std::time::Duration;

use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{header, Method, Request, StatusCode};
use axum::Router;
use http_body_util::BodyExt;
use rusqlite::Connection;
use sha2::{Digest, Sha256};
use tower::ServiceExt;

use spindle::api::{self, auth, AppState};
use spindle::cd::metadata::{DiscMetadata, DiscTrackMetadata, MetadataSource};
use spindle::cd::riplog::{OffsetSource, RipOrigin, RipReport, TrackCrcs, TrackRead};
use spindle::cd::toc::Toc;
use spindle::config::{Config, UploadConfig};
use spindle::db::inbox::{self as dbinbox, ItemState};
use spindle::db::{open_memory_connection, Db};
use spindle::domain::relpath::{canonical_key, RelPath};
use spindle::fsroot::RootDir;
use spindle::import::macrip::{
    begin_with, note_rejection, note_rejection_locked, publish_generation, published_state,
    query_status, read_receipt, receive_chunk, rip_status, transition_with_rejection, with_receipt,
    with_rejection_lock, BeginOutcome, FileRecord, FileState, Generation, MacRipError, MacRipLocks,
    Placement, PublishOutcome, Published, Receipt, RECEIPT_VERSION,
};
use spindle::import::sidecar::{MacEntry, RipEntry, Sidecar};
use spindle_cd::sendproto::{
    content_sha256, draft_sha256, BeginRequest, Companions, ManifestFile, PublishRequest,
    RipManifest, RipStatus, ServerRipState,
};

const RIP: &str = "0123456789abcdef0123456789abcdef";
const OTHER_RIP: &str = "fedcba9876543210fedcba9876543210";
const DEV: &str = "device-a";
const NOW: i64 = 1_700_000_000;
/// DiscID が `Pmj4hPdkGckCxpSFFMoexmR6r1s-` になる 2 トラックの TOC
const TOC: &str = "0:20144:40290";
const DIR: &str = "CD/アーティスト - アルバム [Pmj4hPdkGckCxpSFFMoexmR6r1s-]";
const EXAMPLE: &str = include_str!("../deploy/config.example.toml");
const LAN: &str = "192.168.1.23:50000";

macro_rules! require_flac {
    () => {
        if std::process::Command::new("flac")
            .arg("--version")
            .output()
            .is_err()
        {
            eprintln!("flac が無いので skip");
            return;
        }
    };
}

// ------------------------------------------------------------------ 材料

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// トラック i の PCM の MD5（偽の値。Library の `audio_md5` と突き合わせる）
fn pcm_md5(i: usize) -> [u8; 16] {
    let mut m = [0u8; 16];
    m[15] = i as u8 + 1;
    m
}

fn manifest(bytes: &[Vec<u8>]) -> RipManifest {
    let toc = Toc::parse(TOC).unwrap();
    let files: Vec<ManifestFile> = toc
        .audio_track_sectors()
        .iter()
        .zip(bytes)
        .enumerate()
        .map(|(i, ((_, len), b))| ManifestFile {
            name: format!("{:02}.flac", i + 1),
            size: b.len() as u64,
            sha256: hex(&Sha256::digest(b)),
            pcm_md5: hex(&pcm_md5(i)),
            samples: u64::from(*len) * 588,
        })
        .collect();
    RipManifest {
        rip_id: RIP.into(),
        toc: TOC.into(),
        content_sha256: content_sha256(TOC, &files),
        files,
    }
}

/// 中身が FLAC でない 2 ファイル（公開の手順を通さない試験用）
fn fake_bytes() -> Vec<Vec<u8>> {
    vec![vec![1u8; 1000], vec![2u8; 1500]]
}

/// 短い本物の FLAC を 2 本（走査と公開を通す試験用）
fn flacs() -> &'static [Vec<u8>] {
    static CELL: OnceLock<Vec<Vec<u8>>> = OnceLock::new();
    CELL.get_or_init(|| {
        let dir = tempfile::tempdir().unwrap();
        (0..2u32)
            .map(|i| {
                let raw = dir.path().join(format!("{i}.raw"));
                let pcm: Vec<u8> = (0..44_100u32)
                    .flat_map(|k| {
                        let v = (((k * (i + 1)) % 200) as i16 - 100) * 50;
                        let b = v.to_le_bytes();
                        [b[0], b[1], b[0], b[1]]
                    })
                    .collect();
                std::fs::write(&raw, pcm).unwrap();
                let out = dir.path().join(format!("{i}.flac"));
                let st = std::process::Command::new("flac")
                    .args([
                        "--silent",
                        "--force-raw-format",
                        "--endian=little",
                        "--sign=signed",
                        "--channels=2",
                        "--bps=16",
                        "--sample-rate=44100",
                        "-o",
                    ])
                    .arg(&out)
                    .arg("--")
                    .arg(&raw)
                    .status()
                    .unwrap();
                assert!(st.success());
                std::fs::read(&out).unwrap()
            })
            .collect()
    })
}

fn draft() -> DiscMetadata {
    DiscMetadata {
        source: MetadataSource::Manual,
        release_id: None,
        release_group_id: None,
        album: "アルバム".into(),
        album_artist: "アーティスト".into(),
        date: Some("2024".into()),
        label: None,
        catalog_number: None,
        barcode: None,
        disc_no: 1,
        disc_count: 1,
        category: Some("Pops".into()),
        tracks: (1..=2u8)
            .map(|n| DiscTrackMetadata {
                number: n,
                title: format!("曲 {n}"),
                artist: String::new(),
                mb: None,
            })
            .collect(),
    }
}

fn report() -> RipReport {
    RipReport {
        drive: Some("PIONEER BD-RW BDR-UD02".into()),
        device: "disk4".into(),
        read_offset: 667,
        offset_source: OffsetSource::Learned,
        started_at: NOW - 600,
        finished_at: NOW - 60,
        attempts: 1,
        attempt_slips: Vec::new(),
        encoder: "flac".into(),
        reads: vec![TrackRead::default(); 2],
        crcs: (0..2u32)
            .map(|i| TrackCrcs {
                ar_v1: 1 + i,
                ar_v2: 11 + i,
                ctdb: 100 + i,
            })
            .collect(),
        ctdb: None,
        accuraterip: None,
        repaired_words: None,
        origin: Some(RipOrigin::Mac {
            host: "mac".into(),
            drive: Some("BDR-UD02".into()),
        }),
        lookup_failures: Vec::new(),
    }
}

fn publish_request(generation: u32) -> PublishRequest {
    let d = draft();
    PublishRequest {
        generation,
        rip: RipEntry {
            toc: TOC.into(),
            metadata: d.clone(),
            files: vec!["01.flac".into(), "02.flac".into()],
            isrcs: vec![None, None],
            mcn: None,
            log: "rip.log".into(),
            report: report(),
        },
        draft_sha256: draft_sha256(&d),
        draft: d,
        companions: Companions {
            log: "Mac で取り込んだログ\n".into(),
            cue: "FILE \"01.flac\" WAVE\n".into(),
            toc: "CD_DA\n".into(),
        },
    }
}

fn mac_entry(rip_id: &str) -> MacEntry {
    let d = draft();
    MacEntry {
        rip_id: rip_id.into(),
        generation: 1,
        device_uuid: DEV.into(),
        draft_sha256: draft_sha256(&d),
        draft: d,
        draft_rev: 1,
    }
}

// ------------------------------------------------------------------ 準備

struct Env {
    dir: tempfile::TempDir,
    inbox: Arc<RootDir>,
    locks: MacRipLocks,
}

fn env() -> Env {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("Inbox")).unwrap();
    let inbox = Arc::new(RootDir::open(&dir.path().join("Inbox")).unwrap());
    Env {
        dir,
        inbox,
        locks: MacRipLocks::default(),
    }
}

impl Env {
    /// 世代 1 を公開済みにした受信記録を作る（`target_confirmed`・`rejected_at` を指定）。
    /// `sidecar` が Some なら公開先のディレクトリを作り、その rip_id の `mac` を持つサイドカーを置く
    fn seed(&self, target_confirmed: bool, rejected_at: Option<i64>, sidecar: Option<&str>) {
        self.seed_with(
            manifest(&fake_bytes()),
            target_confirmed,
            rejected_at,
            sidecar,
        );
    }

    /// [`Env::seed`] のマニフェストを指定する版
    fn seed_with(
        &self,
        m: RipManifest,
        target_confirmed: bool,
        rejected_at: Option<i64>,
        sidecar: Option<&str>,
    ) {
        with_receipt(&self.inbox, &self.locks, RIP, |cur| {
            *cur = Some(Receipt {
                version: RECEIPT_VERSION,
                rip_id: RIP.into(),
                device_uuid: DEV.into(),
                content_sha256: m.content_sha256.clone(),
                created_at: NOW,
                updated_at: NOW,
                generations: vec![Generation {
                    generation: 1,
                    created_at: NOW,
                    updated_at: NOW,
                    files: m
                        .files
                        .iter()
                        .map(|f| FileRecord {
                            name: f.name.clone(),
                            state: FileState::Verified,
                        })
                        .collect(),
                    manifest: m.clone(),
                    publishing_to: None,
                    published: Some(Published {
                        rel_dir: DIR.into(),
                        published_at: NOW,
                        target_confirmed,
                    }),
                    rejected_at,
                    abandoned_at: None,
                }],
                gone_at: None,
                seq: 0,
            });
            Ok(())
        })
        .unwrap();
        if let Some(rip) = sidecar {
            self.make_dir(rip);
        }
    }

    /// 公開先のディレクトリと、`rip` の `mac` を持つサイドカーを置く
    fn make_dir(&self, rip: &str) {
        let dir = RelPath::parse(DIR).unwrap();
        self.inbox.create_dir_all(&dir).unwrap();
        let mut s = Sidecar::default();
        s.mac = Some(mac_entry(rip));
        s.write(&self.inbox, &dir).unwrap();
    }

    fn remove_dir(&self) {
        std::fs::remove_dir_all(self.dir.path().join("Inbox").join(DIR)).unwrap();
    }

    fn receipt(&self) -> Receipt {
        read_receipt(&self.inbox, RIP).unwrap().unwrap()
    }

    fn rejected_at(&self) -> Option<i64> {
        self.receipt().latest().unwrap().rejected_at
    }

    fn status(&self, conn: &Connection) -> RipStatus {
        let r = read_receipt(&self.inbox, RIP).unwrap();
        rip_status(conn, &self.inbox, RIP, r.as_ref()).unwrap()
    }

    fn placement(&self, conn: &Connection) -> Placement {
        published_state(conn, &self.inbox, self.receipt().latest().unwrap()).unwrap()
    }
}

/// 公開先の Inbox の行を作る
fn insert_row(conn: &Connection, state: ItemState) -> i64 {
    let id = dbinbox::insert_item(conn, DIR, &canonical_key(DIR), NOW).unwrap();
    dbinbox::set_state(conn, id, state, None, NOW).unwrap();
    id
}

/// Library の active なトラック（`audio_md5` だけが意味を持つ）
fn insert_track(conn: &Connection, n: usize, md5: [u8; 16], missing_since: Option<i64>) {
    let rel = format!("A/B/{n:02}.flac");
    conn.execute(
        "INSERT INTO tracks (rel_path, rel_path_key, size, mtime_ns, ctime_ns, codec, lossless, seen_at, audio_md5, missing_since)
         VALUES (?1, ?2, 1, 0, 0, 'flac', 1, ?3, ?4, ?5)",
        rusqlite::params![rel, canonical_key(&rel), NOW, md5.to_vec(), missing_since],
    )
    .unwrap();
}

// ------------------------------------------------------------------ 状態の規則

#[test]
fn status_unknown_without_receipt() {
    let e = env();
    let conn = open_memory_connection().unwrap();
    let s = e.status(&conn);
    assert_eq!(s.state, ServerRipState::Unknown);
    assert!(s.can_resend);
    assert_eq!(s.seq, 0);
    assert_eq!(s.generation, None);
    assert_eq!(s.inbox, None);
    assert_eq!(s.rip_id, RIP);
}

#[test]
fn status_pending_after_publish_before_scan() {
    let e = env();
    e.seed(true, None, Some(RIP));
    let conn = open_memory_connection().unwrap();
    let s = e.status(&conn);
    assert_eq!(s.state, ServerRipState::PendingApproval);
    assert!(!s.can_resend);
    assert_eq!(s.generation, Some(1));
    assert_eq!(s.seq, e.receipt().seq);
    let inbox = s.inbox.unwrap();
    assert_eq!(inbox.rel_dir, DIR);
    assert_eq!(inbox.item_id, None);
    let d = s.draft.unwrap();
    assert_eq!(d.rev, 1);
    assert_eq!(d.sha256, draft_sha256(&draft()));
    assert!(!d.server_edited);
    assert_eq!(e.placement(&conn), Placement::Pending);
    // 公開済みの世代のファイルは揃って照合済み
    assert!(s.files.iter().all(|f| f.received == f.total));
}

#[test]
fn status_follows_inbox_row_states() {
    let e = env();
    e.seed(true, None, Some(RIP));
    let conn = open_memory_connection().unwrap();
    let id = insert_row(&conn, ItemState::Pending);
    let s = e.status(&conn);
    assert_eq!(s.state, ServerRipState::PendingApproval);
    assert_eq!(s.inbox.as_ref().unwrap().item_id, Some(id));
    assert_eq!(
        s.inbox.as_ref().unwrap().item_state.as_deref(),
        Some("pending")
    );

    for (state, want, resend, placement) in [
        (
            ItemState::Approved,
            ServerRipState::Approved,
            false,
            Placement::Approved,
        ),
        (
            ItemState::Placing,
            ServerRipState::Approved,
            false,
            Placement::Approved,
        ),
        (
            ItemState::Placed,
            ServerRipState::Placed,
            false,
            Placement::Placed,
        ),
        (
            ItemState::Failed,
            ServerRipState::PendingApproval,
            false,
            Placement::Pending,
        ),
        (
            ItemState::Rejected,
            ServerRipState::Discarded,
            true,
            Placement::Discarded,
        ),
    ] {
        dbinbox::set_state(&conn, id, state, None, NOW).unwrap();
        let s = e.status(&conn);
        assert_eq!(s.state, want, "{state:?}");
        assert_eq!(s.can_resend, resend, "{state:?}");
        assert_eq!(
            s.inbox.as_ref().unwrap().item_state.as_deref(),
            Some(state.as_str())
        );
        assert_eq!(e.placement(&conn), placement, "{state:?}");
        // 下書きは承認待ちのときだけ
        assert_eq!(s.draft.is_some(), want == ServerRipState::PendingApproval);
    }

    // 再開の後（rejected_at が残っていても）承認済み・配置済みの行が勝つ
    with_receipt(&e.inbox, &e.locks, RIP, |cur| {
        cur.as_mut().unwrap().latest_mut().unwrap().rejected_at = Some(NOW);
        Ok(())
    })
    .unwrap();
    dbinbox::set_state(&conn, id, ItemState::Approved, None, NOW).unwrap();
    assert_eq!(e.status(&conn).state, ServerRipState::Approved);
    dbinbox::set_state(&conn, id, ItemState::Placed, None, NOW).unwrap();
    assert_eq!(e.status(&conn).state, ServerRipState::Placed);
}

#[test]
fn status_placed_after_row_expiry_uses_library_md5() {
    let e = env();
    e.seed(true, None, Some(RIP));
    let conn = open_memory_connection().unwrap();
    // 配置された後、行は期限で消え、ディレクトリも Library へ移った
    e.remove_dir();
    assert_eq!(e.status(&conn).state, ServerRipState::Unconfirmed);
    // 1 トラックだけ・論理削除済みのものは数えない
    insert_track(&conn, 1, pcm_md5(0), None);
    insert_track(&conn, 2, pcm_md5(1), Some(NOW));
    assert_eq!(e.status(&conn).state, ServerRipState::Unconfirmed);
    assert_eq!(
        dbinbox::active_md5_count(&conn, &[pcm_md5(0), pcm_md5(1)]).unwrap(),
        1
    );
    insert_track(&conn, 3, pcm_md5(1), None);
    // 同じ音声が 2 か所にあっても異なる値の数で数える
    insert_track(&conn, 4, pcm_md5(1), None);
    assert_eq!(
        dbinbox::active_md5_count(&conn, &[pcm_md5(0), pcm_md5(1)]).unwrap(),
        2
    );
    let s = e.status(&conn);
    assert_eq!(s.state, ServerRipState::Placed);
    assert!(!s.can_resend);
    assert_eq!(s.inbox, None);
    assert_eq!(e.placement(&conn), Placement::Placed);
}

#[test]
fn status_survives_db_loss() {
    let e = env();
    e.seed(true, None, Some(RIP));
    let before = e.receipt();
    // DB を失った: マイグレーションだけの新しい DB
    let conn = open_memory_connection().unwrap();
    let s = e.status(&conn);
    assert_eq!(s.state, ServerRipState::PendingApproval);
    assert_eq!(e.placement(&conn), Placement::Pending);

    // ディレクトリも無く Library の行も無い: 確かめられない（破棄にしない）
    e.remove_dir();
    let s = e.status(&conn);
    assert_eq!(s.state, ServerRipState::Unconfirmed);
    assert!(!s.can_resend);
    assert_eq!(e.placement(&conn), Placement::Unconfirmed);
    assert_eq!(e.receipt(), before, "受信記録はそのまま");

    // 却下を記録した受信記録なら破棄
    let e2 = env();
    e2.seed(true, Some(NOW), None);
    let s = e2.status(&conn);
    assert_eq!(s.state, ServerRipState::Discarded);
    assert!(s.can_resend);
    assert_eq!(e2.placement(&conn), Placement::Discarded);
}

#[test]
fn status_discard_pending_is_discarded_with_timestamp() {
    let e = env();
    e.seed(true, None, Some(RIP));
    let conn = open_memory_connection().unwrap();
    let id = insert_row(&conn, ItemState::Rejected);
    assert!(dbinbox::request_discard(&conn, id, NOW + 5).unwrap());
    let s = e.status(&conn);
    assert_eq!(s.state, ServerRipState::Discarded);
    assert!(s.can_resend);
    assert_eq!(
        s.inbox.as_ref().unwrap().discard_requested_at,
        Some(NOW + 5)
    );

    // 問い合わせ（鍵の中）は rejected の行を見て受信記録に rejected_at を補う。seq は書いた後のもの
    assert_eq!(e.rejected_at(), None);
    let seq0 = e.receipt().seq;
    let conn = Mutex::new(conn);
    let s = query_status(&e.inbox, &e.locks, RIP, NOW + 6, &|r| {
        rip_status(&conn.lock().unwrap(), &e.inbox, RIP, r)
    })
    .unwrap();
    assert_eq!(s.state, ServerRipState::Discarded);
    assert_eq!(e.rejected_at(), Some(NOW + 6));
    assert!(s.seq > seq0);
    assert_eq!(s.seq, e.receipt().seq);
    // 補いは 1 回だけ（既に入っていれば書かない）
    let s2 = query_status(&e.inbox, &e.locks, RIP, NOW + 7, &|r| {
        rip_status(&conn.lock().unwrap(), &e.inbox, RIP, r)
    })
    .unwrap();
    assert_eq!(s2.seq, s.seq);
    assert_eq!(e.rejected_at(), Some(NOW + 6));
}

#[test]
fn server_edited_when_row_has_saved_draft() {
    let e = env();
    e.seed(true, None, Some(RIP));
    let conn = open_memory_connection().unwrap();
    let id = insert_row(&conn, ItemState::Pending);
    assert!(!e.status(&conn).draft.unwrap().server_edited);
    dbinbox::set_draft(&conn, id, &serde_json::json!({ "album": "直した" })).unwrap();
    let d = e.status(&conn).draft.unwrap();
    assert!(d.server_edited);
    assert_eq!(d.rev, 1);
}

/// 公開先を自分のものと確かめられなかった世代（target_confirmed: false）は、公開先のサイドカーが自分の
/// rip_id と世代のときだけ行・ディレクトリを信じる。合わなければ Library と rejected_at で決め、
/// 決まらなければ Unconfirmed（Receiving や Discarded にしない）
#[test]
fn unconfirmed_target_trusts_row_only_with_own_sidecar() {
    let conn = open_memory_connection().unwrap();
    // 別の件に置き換わっていた: 行もディレクトリもあるが信じない
    let e = env();
    e.seed(false, None, Some(OTHER_RIP));
    insert_row(&conn, ItemState::Pending);
    let s = e.status(&conn);
    assert_eq!(s.state, ServerRipState::Unconfirmed);
    assert!(!s.can_resend);
    assert_eq!(s.inbox, None);
    assert_eq!(s.draft, None);
    assert_eq!(e.placement(&conn), Placement::Unconfirmed);
    // 行が rejected でも、他の件の却下を自分の破棄にしない
    let id = dbinbox::find_by_dir_key(&conn, &canonical_key(DIR))
        .unwrap()
        .unwrap()
        .id;
    dbinbox::set_state(&conn, id, ItemState::Rejected, None, NOW).unwrap();
    assert_eq!(e.status(&conn).state, ServerRipState::Unconfirmed);
    let conn_m = Mutex::new(conn);
    query_status(&e.inbox, &e.locks, RIP, NOW, &|r| {
        rip_status(&conn_m.lock().unwrap(), &e.inbox, RIP, r)
    })
    .unwrap();
    assert_eq!(e.rejected_at(), None, "他の件の行では補わない");
    let conn = conn_m.into_inner().unwrap();
    // Library に全トラック → Placed
    insert_track(&conn, 1, pcm_md5(0), None);
    insert_track(&conn, 2, pcm_md5(1), None);
    assert_eq!(e.status(&conn).state, ServerRipState::Placed);

    // 却下を記録していれば Discarded
    let e2 = env();
    e2.seed(false, Some(NOW), Some(OTHER_RIP));
    let conn2 = open_memory_connection().unwrap();
    assert_eq!(e2.status(&conn2).state, ServerRipState::Discarded);

    // サイドカーが自分のものなら行を信じる
    let e3 = env();
    e3.seed(false, None, Some(RIP));
    let conn3 = open_memory_connection().unwrap();
    assert_eq!(e3.status(&conn3).state, ServerRipState::PendingApproval);
    insert_row(&conn3, ItemState::Approved);
    assert_eq!(e3.status(&conn3).state, ServerRipState::Approved);

    // 公開先が消えていて何も分からない
    let e4 = env();
    e4.seed(false, None, None);
    let conn4 = open_memory_connection().unwrap();
    assert_eq!(e4.status(&conn4).state, ServerRipState::Unconfirmed);
}

// ------------------------------------------------------------------ 却下の記録の順序

/// 再開の「rejected_at を消す」と「DB を pending にする」の間に状態の問い合わせを走らせても、問い合わせは
/// 同じ鍵で再開が終わるまで待つ。補いで rejected_at を入れ直さず、状態は PendingApproval
#[test]
fn reopen_and_status_backfill_do_not_interleave() {
    let e = env();
    e.seed(true, None, Some(RIP));
    let conn = open_memory_connection().unwrap();
    let id = insert_row(&conn, ItemState::Rejected);
    note_rejection(&e.inbox, &e.locks, RIP, 1, true, NOW).unwrap();
    assert_eq!(e.rejected_at(), Some(NOW));
    let conn = Mutex::new(conn);
    let reopened = AtomicBool::new(false);

    let (tx, rx) = mpsc::channel();
    std::thread::scope(|s| {
        let reopen = s.spawn(|| {
            transition_with_rejection(&e.inbox, &e.locks, RIP, 1, false, NOW + 1, || {
                // 再開は DB の遷移の前に消す
                assert_eq!(e.rejected_at(), None);
                tx.send(()).unwrap();
                // 障害注入の待ち: この間に問い合わせが走る
                std::thread::sleep(Duration::from_millis(300));
                let moved = dbinbox::transition(
                    &conn.lock().unwrap(),
                    id,
                    &[ItemState::Approved, ItemState::Rejected, ItemState::Failed],
                    ItemState::Pending,
                    None,
                    NOW + 1,
                )?;
                reopened.store(true, Ordering::SeqCst);
                Ok(((), moved))
            })
        });
        rx.recv().unwrap();
        let query = s.spawn(|| {
            query_status(&e.inbox, &e.locks, RIP, NOW + 2, &|r| {
                assert!(reopened.load(Ordering::SeqCst), "再開が終わるまで待つ");
                rip_status(&conn.lock().unwrap(), &e.inbox, RIP, r)
            })
        });
        reopen.join().unwrap().unwrap();
        let st = query.join().unwrap().unwrap();
        assert_eq!(st.state, ServerRipState::PendingApproval);
    });
    assert_eq!(e.rejected_at(), None);

    // 送り直しは Inbox にまだある
    let conn = conn.into_inner().unwrap();
    let r = begin_with(
        &e.inbox,
        &e.locks,
        &UploadConfig::default(),
        DEV,
        &BeginRequest {
            manifest: manifest(&fake_bytes()),
            resend: true,
        },
        &|g| published_state(&conn, &e.inbox, g),
        &|_| Ok(false),
        NOW + 3,
        &|| Ok(u64::MAX),
    );
    assert!(matches!(r, Err(MacRipError::StillInInbox)), "{r:?}");
}

/// 却下してディレクトリは残したまま DB を失う → 走査の前（行なし）も後（行が pending で作り直される）も
/// Discarded。`resend: true` で新しい世代が ` (2)` 付きで公開できる
#[tokio::test(flavor = "multi_thread")]
async fn rejected_dir_kept_survives_db_loss_before_and_after_scan() {
    require_flac!();
    let e = env();
    let bytes = flacs();
    receive_all(&e, bytes, 1, false);
    let out = publish_generation(
        &e.inbox,
        &e.locks,
        RIP,
        DEV,
        &publish_request(1),
        NOW,
        &|_| Ok(false),
        &|_| false,
    )
    .unwrap();
    assert_eq!(
        out,
        PublishOutcome::Published {
            rel_dir: RelPath::parse(DIR).unwrap()
        }
    );

    // 走査で行ができ、却下する（DB の遷移の後に受信記録へ）
    let db1 = Db::open(&e.dir.path().join("a.db")).unwrap();
    spindle::import::inbox::scan_inbox(&db1, &e.inbox, NOW)
        .await
        .unwrap();
    let id = db1
        .read(|c| dbinbox::find_by_dir_key(c, &canonical_key(DIR)))
        .await
        .unwrap()
        .unwrap()
        .id;
    let moved = db1
        .transaction(move |c| {
            dbinbox::transition(c, id, &[ItemState::Pending], ItemState::Rejected, None, NOW)
        })
        .await
        .unwrap();
    assert!(moved);
    note_rejection(&e.inbox, &e.locks, RIP, 1, true, NOW).unwrap();

    // DB を失う
    let db2 = Arc::new(Db::open(&e.dir.path().join("b.db")).unwrap());
    let status = |db: Arc<Db>| {
        let inbox = e.inbox.clone();
        let r = read_receipt(&inbox, RIP).unwrap();
        async move {
            db.read(move |c| Ok(rip_status(c, &inbox, RIP, r.as_ref())))
                .await
                .unwrap()
                .unwrap()
        }
    };
    let s = status(db2.clone()).await;
    assert_eq!(s.state, ServerRipState::Discarded, "走査の前");
    assert!(s.can_resend);
    spindle::import::inbox::scan_inbox(&db2, &e.inbox, NOW + 10)
        .await
        .unwrap();
    let row = db2
        .read(|c| dbinbox::find_by_dir_key(c, &canonical_key(DIR)))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        row.state,
        ItemState::Pending,
        "走査が行を pending で作り直す"
    );
    let s = status(db2.clone()).await;
    assert_eq!(s.state, ServerRipState::Discarded, "走査の後");

    // 送り直し: 鍵の中で published_state を DB で引く（API と同じ形）→ 新しい世代
    let inbox = e.inbox.clone();
    let locks = e.locks.clone();
    let db = db2.clone();
    let out = tokio::task::spawn_blocking(move || {
        let handle = tokio::runtime::Handle::current();
        begin_with(
            &inbox,
            &locks,
            &UploadConfig::default(),
            DEV,
            &BeginRequest {
                manifest: manifest(flacs()),
                resend: true,
            },
            &|g| {
                let g = g.clone();
                let inbox = inbox.clone();
                handle
                    .block_on(db.read(move |c| Ok(published_state(c, &inbox, &g))))
                    .map_err(MacRipError::from)?
            },
            &|_| Ok(false),
            NOW + 20,
            &|| Ok(u64::MAX),
        )
    })
    .await
    .unwrap()
    .unwrap();
    assert_eq!(out, BeginOutcome::Receiving { generation: 2 });
    receive_all(&e, bytes, 2, true);
    let out = publish_generation(
        &e.inbox,
        &e.locks,
        RIP,
        DEV,
        &publish_request(2),
        NOW + 30,
        &|_| Ok(false),
        &|_| false,
    )
    .unwrap();
    assert_eq!(
        out,
        PublishOutcome::Published {
            rel_dir: RelPath::parse(&format!("{DIR} (2)")).unwrap()
        }
    );
    assert!(
        e.dir.path().join("Inbox").join(DIR).is_dir(),
        "前の却下の件は残る"
    );
}

/// 世代 `generation` の全ファイルを受け取り、照合済みにする（`begun` なら begin 済み）
fn receive_all(e: &Env, bytes: &[Vec<u8>], generation: u32, begun: bool) {
    let m = manifest(bytes);
    if !begun {
        let out = begin_with(
            &e.inbox,
            &e.locks,
            &UploadConfig::default(),
            DEV,
            &BeginRequest {
                manifest: m.clone(),
                resend: false,
            },
            &|_| Ok(Placement::Discarded),
            &|_| Ok(false),
            NOW,
            &|| Ok(u64::MAX),
        )
        .unwrap();
        assert_eq!(out, BeginOutcome::Receiving { generation });
    }
    for (f, b) in m.files.iter().zip(bytes) {
        let (resp, _) = receive_chunk(
            &e.inbox,
            &e.locks,
            DEV,
            RIP,
            generation,
            &f.name,
            0,
            b,
            NOW,
            &|_| false,
        )
        .unwrap();
        assert!(resp.complete);
    }
    with_receipt(&e.inbox, &e.locks, RIP, |cur| {
        for f in &mut cur.as_mut().unwrap().latest_mut().unwrap().files {
            f.state = FileState::Verified;
        }
        Ok(())
    })
    .unwrap();
}

// ------------------------------------------------------------------ Inbox の API

struct App {
    router: Router,
    db: Arc<Db>,
    env: Env,
    cookie: String,
}

impl App {
    async fn new() -> Self {
        Self::with_hook(None).await
    }

    /// `hook` があれば、Inbox の却下・再開・破棄の要求が鍵の前の読みを終えた所で呼ばせる
    async fn with_hook(hook: Option<spindle::api::BeforeLockHook>) -> Self {
        let env = env();
        let db = Arc::new(Db::open(&env.dir.path().join("spindle.db")).unwrap());
        let config = Arc::new(Config::parse(EXAMPLE).unwrap());
        let mode = auth::bootstrap(&db, Some("correct horse".to_owned()))
            .await
            .unwrap();
        let state = AppState::new(config, db.clone(), mode)
            .with_inbox(env.inbox.clone())
            .with_macrip(
                env.locks.clone(),
                UploadConfig::default(),
                spindle::import::macrip::MacRipVerifier::new(
                    env.inbox.clone(),
                    env.locks.clone(),
                    Arc::new(spindle::import::macrip::verify_file),
                ),
            );
        let state = match hook {
            Some(h) => state.with_macrip_before_lock(h),
            None => state,
        };
        let mut app = Self {
            router: api::router(state),
            db,
            env,
            cookie: String::new(),
        };
        app.cookie = app.login().await;
        app
    }

    async fn login(&self) -> String {
        let r = req(Method::POST, "/api/auth/login")
            .header(header::CONTENT_TYPE, "application/json")
            .header("sec-fetch-site", "same-origin")
            .body(Body::from(r#"{"password":"correct horse"}"#))
            .unwrap();
        let res = self.router.clone().oneshot(r).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let set = res
            .headers()
            .get(header::SET_COOKIE)
            .unwrap()
            .to_str()
            .unwrap();
        set.split(';').next().unwrap().to_string()
    }

    async fn post(&self, uri: &str) -> StatusCode {
        let r = req(Method::POST, uri)
            .header(header::COOKIE, &self.cookie)
            .header(header::CONTENT_TYPE, "application/json")
            .header("sec-fetch-site", "same-origin")
            .body(Body::from("{}"))
            .unwrap();
        let res = self.router.clone().oneshot(r).await.unwrap();
        let status = res.status();
        let _ = res.into_body().collect().await.unwrap();
        status
    }

    /// 公開済みの件（受信記録・公開先・Inbox の行）を作る
    async fn seed(&self, state: ItemState) -> i64 {
        self.env.seed(true, None, Some(RIP));
        self.db
            .write(move |c| Ok(insert_row(c, state)))
            .await
            .unwrap()
    }

    async fn status(&self) -> RipStatus {
        let inbox = self.env.inbox.clone();
        let r = read_receipt(&inbox, RIP).unwrap();
        self.db
            .read(move |c| Ok(rip_status(c, &inbox, RIP, r.as_ref())))
            .await
            .unwrap()
            .unwrap()
    }
}

fn req(method: Method, uri: &str) -> axum::http::request::Builder {
    let addr: SocketAddr = LAN.parse().unwrap();
    Request::builder()
        .method(method)
        .uri(uri)
        .extension(ConnectInfo(addr))
}

#[tokio::test]
async fn reject_and_reopen_record_rejection_in_receipt() {
    let app = App::new().await;
    let id = app.seed(ItemState::Pending).await;
    assert_eq!(app.env.rejected_at(), None);

    assert_eq!(
        app.post(&format!("/api/inbox/{id}/reject")).await,
        StatusCode::NO_CONTENT
    );
    let at = app.env.rejected_at();
    assert!(at.is_some(), "却下で rejected_at が入る");
    assert_eq!(app.status().await.state, ServerRipState::Discarded);

    // 却下済みの件の却下は 409 で、受信記録に触れない
    let seq = app.env.receipt().seq;
    assert_eq!(
        app.post(&format!("/api/inbox/{id}/reject")).await,
        StatusCode::CONFLICT
    );
    assert_eq!(app.env.receipt().seq, seq);

    assert_eq!(
        app.post(&format!("/api/inbox/{id}/reopen")).await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(app.env.rejected_at(), None, "再開で消える");
    assert_eq!(app.status().await.state, ServerRipState::PendingApproval);
}

#[tokio::test]
async fn rejection_and_reopen_bump_seq() {
    let app = App::new().await;
    let id = app.seed(ItemState::Approved).await;
    let mut seq = app.status().await.seq;

    // 承認済みからの再開: rejected_at は元から無いが seq は上がる
    assert_eq!(
        app.post(&format!("/api/inbox/{id}/reopen")).await,
        StatusCode::NO_CONTENT
    );
    let s = app.status().await;
    assert_eq!(s.state, ServerRipState::PendingApproval);
    assert!(s.seq > seq, "承認済みからの再開");
    seq = s.seq;

    for (path, want) in [
        ("reject", ServerRipState::Discarded),
        ("discard", ServerRipState::Discarded),
        ("undiscard", ServerRipState::Discarded),
        ("reopen", ServerRipState::PendingApproval),
        ("reject", ServerRipState::Discarded),
        ("reopen", ServerRipState::PendingApproval),
    ] {
        assert_eq!(
            app.post(&format!("/api/inbox/{id}/{path}")).await,
            StatusCode::NO_CONTENT,
            "{path}"
        );
        let s = app.status().await;
        assert_eq!(s.state, want, "{path}");
        if path == "undiscard" {
            assert_eq!(s.seq, seq, "破棄の取り消しは受信記録に触れない");
        } else {
            assert!(s.seq > seq, "{path} で seq が上がる");
        }
        seq = s.seq;
    }
}

#[tokio::test]
async fn undiscard_keeps_rejected_at() {
    let app = App::new().await;
    let id = app.seed(ItemState::Pending).await;
    assert_eq!(
        app.post(&format!("/api/inbox/{id}/reject")).await,
        StatusCode::NO_CONTENT
    );
    let at = app.env.rejected_at();
    assert!(at.is_some());
    assert_eq!(
        app.post(&format!("/api/inbox/{id}/discard")).await,
        StatusCode::NO_CONTENT
    );
    let s = app.status().await;
    assert_eq!(s.state, ServerRipState::Discarded);
    assert!(s.inbox.unwrap().discard_requested_at.is_some());
    assert_eq!(
        app.post(&format!("/api/inbox/{id}/undiscard")).await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(app.env.rejected_at(), at, "rejected_at は残る");
    let s = app.status().await;
    assert_eq!(s.state, ServerRipState::Discarded);
    assert_eq!(s.inbox.unwrap().discard_requested_at, None);
}

/// 受け口が無い（`with_macrip` していない）なら、Mac の件でも却下は受信記録に触れない
#[tokio::test]
async fn reject_without_macrip_state_leaves_receipt() {
    let env = env();
    let db = Arc::new(Db::open(&env.dir.path().join("spindle.db")).unwrap());
    let config = Arc::new(Config::parse(EXAMPLE).unwrap());
    let mode = auth::bootstrap(&db, Some("correct horse".to_owned()))
        .await
        .unwrap();
    let state = AppState::new(config, db.clone(), mode).with_inbox(env.inbox.clone());
    let mut app = App {
        router: api::router(state),
        db,
        env,
        cookie: String::new(),
    };
    app.cookie = app.login().await;
    let id = app.seed(ItemState::Pending).await;
    let seq = app.env.receipt().seq;
    assert_eq!(
        app.post(&format!("/api/inbox/{id}/reject")).await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(app.env.rejected_at(), None);
    assert_eq!(app.env.receipt().seq, seq);
}

// ------------------------------------------------------------------ 修正 1 回目

/// 同じ PCM のトラックを含む盤は、Library にその音声があってもファイル数に足りないので Placed にしない
/// （Unconfirmed。送り直しも断る安全側）
#[test]
fn placed_requires_one_distinct_md5_per_file() {
    let e = env();
    let mut m = manifest(&fake_bytes());
    m.files[1].pcm_md5 = m.files[0].pcm_md5.clone();
    m.content_sha256 = content_sha256(&m.toc, &m.files);
    e.seed_with(m, true, None, None);
    let conn = open_memory_connection().unwrap();
    insert_track(&conn, 1, pcm_md5(0), None);
    insert_track(&conn, 2, pcm_md5(0), None);
    let s = e.status(&conn);
    assert_eq!(s.state, ServerRipState::Unconfirmed);
    assert!(!s.can_resend);
    assert_eq!(e.placement(&conn), Placement::Unconfirmed);
}

/// 行もディレクトリも無いとき、Library の証拠を rejected_at より先に見る（DB を失った後の走査で
/// 作り直された行を承認・配置し、行が期限で消えた盤を破棄と読まない）。ディレクトリがまだ Inbox にあれば
/// 配置済みではないので rejected_at で破棄
#[test]
fn library_evidence_wins_over_rejected_at_without_row() {
    let e = env();
    e.seed(true, Some(NOW), None);
    let conn = open_memory_connection().unwrap();
    assert_eq!(e.status(&conn).state, ServerRipState::Discarded);
    insert_track(&conn, 1, pcm_md5(0), None);
    insert_track(&conn, 2, pcm_md5(1), None);
    let s = e.status(&conn);
    assert_eq!(s.state, ServerRipState::Placed);
    assert!(!s.can_resend);
    assert_eq!(e.placement(&conn), Placement::Placed);

    e.make_dir(RIP);
    let s = e.status(&conn);
    assert_eq!(s.state, ServerRipState::Discarded, "まだ Inbox にある");
    assert!(s.can_resend);
}

/// 再開で rejected_at を消した後に遷移しなかった（CAS が外れた・DB の失敗）なら、鍵の中で元の値に戻す
#[test]
fn failed_reopen_restores_rejected_at() {
    let e = env();
    e.seed(true, None, Some(RIP));
    note_rejection(&e.inbox, &e.locks, RIP, 1, true, NOW).unwrap();
    let seq = e.receipt().seq;

    let out = transition_with_rejection(&e.inbox, &e.locks, RIP, 1, false, NOW + 1, || {
        assert_eq!(e.rejected_at(), None, "遷移の前に消す");
        Ok(("state", false))
    })
    .unwrap();
    assert_eq!(out, "state");
    assert_eq!(e.rejected_at(), Some(NOW), "元の時刻に戻す");
    assert!(e.receipt().seq > seq);

    let r: Result<(), MacRipError> =
        transition_with_rejection(&e.inbox, &e.locks, RIP, 1, false, NOW + 2, || {
            Err(MacRipError::Io(std::io::Error::other("DB の失敗")))
        });
    assert!(matches!(r, Err(MacRipError::Io(_))));
    assert_eq!(e.rejected_at(), Some(NOW));

    // 元から無ければ戻すものも無い（遷移しなくても seq は上がる）
    let e2 = env();
    e2.seed(true, None, Some(RIP));
    let seq = e2.receipt().seq;
    transition_with_rejection(&e2.inbox, &e2.locks, RIP, 1, false, NOW, || Ok(((), false)))
        .unwrap();
    assert_eq!(e2.rejected_at(), None);
    assert!(e2.receipt().seq > seq);
}

/// 再開の要求が鍵の前に件を読んだ（pending）後、鍵の中で却下が確定する → 再開は鍵を待ち、鍵の中の CAS で
/// rejected → pending に遷移し、受信記録の rejected_at を消して seq を上げる（DB と受信記録が食い違わない）
#[tokio::test(flavor = "multi_thread")]
async fn reopen_racing_with_reject_stays_consistent() {
    let pre_read = Arc::new(tokio::sync::Notify::new());
    let hook = {
        let n = pre_read.clone();
        Arc::new(move || n.notify_one()) as spindle::api::BeforeLockHook
    };
    let app = Arc::new(App::with_hook(Some(hook)).await);
    let id = app.seed(ItemState::Pending).await;
    let handle = tokio::runtime::Handle::current();
    let (locked_tx, locked_rx) = mpsc::channel::<()>();
    let (go_tx, go_rx) = mpsc::channel::<()>();

    // 却下 B: 鍵を取ったまま、再開 A の要求が鍵の前の読みを終えるのを待ってから、鍵の中で確定する。
    // 確定した直後の seq を返す
    let b = {
        let app = app.clone();
        std::thread::spawn(move || {
            with_rejection_lock(&app.env.locks, RIP, |guard| {
                locked_tx.send(()).unwrap();
                go_rx.recv().unwrap();
                let db = app.db.clone();
                let moved = handle
                    .block_on(db.transaction(move |c| {
                        dbinbox::transition(
                            c,
                            id,
                            &[ItemState::Pending],
                            ItemState::Rejected,
                            None,
                            NOW,
                        )
                    }))
                    .unwrap();
                assert!(moved);
                note_rejection_locked(&app.env.inbox, guard, 1, true, NOW)?;
                Ok(guard.read(&app.env.inbox)?.unwrap().seq)
            })
            .unwrap()
        })
    };
    locked_rx.recv().unwrap();
    let a = {
        let app = app.clone();
        tokio::spawn(async move { app.post(&format!("/api/inbox/{id}/reopen")).await })
    };
    // A が鍵の前の読み（件は pending）を終え、鍵を取りに行く所まで進んだのを待つ（鍵は B が持っている）
    pre_read.notified().await;
    assert!(!a.is_finished(), "再開は鍵を待つ");
    go_tx.send(()).unwrap();
    let rejected_seq = tokio::task::spawn_blocking(move || b.join().unwrap())
        .await
        .unwrap();
    assert_eq!(a.await.unwrap(), StatusCode::NO_CONTENT);
    let row = app
        .db
        .read(move |c| dbinbox::get(c, id))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.state, ItemState::Pending);
    assert_eq!(app.env.rejected_at(), None, "再開が確定したので消えている");
    let s = app.status().await;
    assert_eq!(s.state, ServerRipState::PendingApproval);
    assert!(!s.can_resend);
    assert!(s.seq > rejected_seq, "再開で seq が上がる");
}
