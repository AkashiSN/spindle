//! Mac の下書き: 実効の下書きは 1 つ、版で行き違いを止める（`import::macrip::draft`、`/api/inbox` の承認の版、
//! `/api/inbox` の `mac_rip`。計画 5 Task 7、D-125）。更新の規則の試験は受信記録と公開先を直接作り、
//! 提案・承認・一覧の試験は本物の FLAC を公開して走査する（`flac` が無ければ skip）

#![cfg(target_os = "linux")]

use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{header, Method, Request, StatusCode};
use axum::Router;
use http_body_util::BodyExt;
use rusqlite::Connection;
use serde_json::Value;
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
use spindle::import::inbox::propose;
use spindle::import::macrip::{
    begin_with, publish_generation, read_receipt, receive_chunk, update_mac_draft, with_receipt,
    BeginOutcome, DraftOutcome, FileRecord, FileState, Generation, MacRipError, MacRipLocks,
    Placement, PublishOutcome, Published, Receipt, RECEIPT_VERSION,
};
use spindle::import::sidecar::{MacEntry, RipEntry, Sidecar};
use spindle_cd::sendproto::{
    content_sha256, draft_sha256, BeginRequest, Companions, DraftUpdate, ManifestFile,
    PublishRequest, RipManifest,
};

const RIP: &str = "0123456789abcdef0123456789abcdef";
const DEV: &str = "device-a";
const OTHER_DEV: &str = "device-b";
const NOW: i64 = 1_700_000_000;
/// DiscID が `Pmj4hPdkGckCxpSFFMoexmR6r1s-` になる 2 トラックの TOC
const TOC: &str = "0:20144:40290";
const DIR: &str = "CD/アーティスト - アルバム [Pmj4hPdkGckCxpSFFMoexmR6r1s-]";
const EXAMPLE: &str = include_str!("../deploy/config.example.toml");
const LAN: &str = "192.168.1.23:50000";
const DRIVE: &str = "PIONEER BD-RW   BDR-UD02";
const CAA: &str = "image/jpeg:0000000000000000000000000000000000000000000000000000000000000001";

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
            pcm_md5: format!("{:032x}", i + 1),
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
        category: None,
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

/// Mac で直した下書き（1 曲目の曲名・2 曲目のアーティスト・レーベル・品番）
fn edited() -> DiscMetadata {
    let mut d = draft();
    d.tracks[0].title = "新しい曲名".into();
    d.tracks[1].artist = "ゲスト".into();
    d.label = Some("レーベル".into());
    d.catalog_number = Some("ABCD-1234".into());
    d
}

fn upd(base_rev: u64, d: DiscMetadata) -> DraftUpdate {
    DraftUpdate {
        base_rev,
        draft_sha256: draft_sha256(&d),
        draft: d,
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
            host: "mbp".into(),
            drive: Some(DRIVE.into()),
        }),
        lookup_failures: Vec::new(),
    }
}

fn publish_request() -> PublishRequest {
    let d = draft();
    PublishRequest {
        generation: 1,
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
    /// 世代 1 の受信記録を作る（`published` なら公開済み）。`sidecar` なら公開先のディレクトリと `mac` を持つ
    /// サイドカーを置く
    fn seed(&self, published: bool, sidecar: bool) {
        let m = manifest(&fake_bytes());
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
                    published: published.then(|| Published {
                        rel_dir: DIR.into(),
                        published_at: NOW,
                        target_confirmed: true,
                    }),
                    rejected_at: None,
                    abandoned_at: None,
                }],
                gone_at: None,
                seq: 0,
            });
            Ok(())
        })
        .unwrap();
        if sidecar {
            let dir = RelPath::parse(DIR).unwrap();
            self.inbox.create_dir_all(&dir).unwrap();
            let d = draft();
            let mut s = Sidecar::default();
            s.mac = Some(MacEntry {
                rip_id: RIP.into(),
                generation: 1,
                device_uuid: DEV.into(),
                draft_sha256: draft_sha256(&d),
                draft: d,
                draft_rev: 1,
            });
            s.write(&self.inbox, &dir).unwrap();
        }
    }

    fn receipt(&self) -> Receipt {
        read_receipt(&self.inbox, RIP).unwrap().unwrap()
    }

    fn sidecar_path(&self) -> std::path::PathBuf {
        self.dir
            .path()
            .join("Inbox")
            .join(DIR)
            .join("spindle-inbox.json")
    }

    fn mac(&self) -> MacEntry {
        Sidecar::read(&self.inbox, &RelPath::parse(DIR).unwrap())
            .unwrap()
            .unwrap()
            .mac
            .unwrap()
    }

    fn update(
        &self,
        conn: &Connection,
        dev: &str,
        u: &DraftUpdate,
    ) -> Result<DraftOutcome, MacRipError> {
        update_mac_draft(conn, &self.inbox, dev, &self.receipt(), u)
    }

    /// 世代 1 の全ファイルを受け取り照合済みにしてから公開する（本物の FLAC）
    fn publish(&self, req: &PublishRequest) {
        let bytes = flacs();
        let m = manifest(bytes);
        let out = begin_with(
            &self.inbox,
            &self.locks,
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
        assert_eq!(out, BeginOutcome::Receiving { generation: 1 });
        for (f, b) in m.files.iter().zip(bytes) {
            let (resp, _) = receive_chunk(
                &self.inbox,
                &self.locks,
                DEV,
                RIP,
                1,
                &f.name,
                0,
                b,
                NOW,
                &|_| false,
            )
            .unwrap();
            assert!(resp.complete);
        }
        with_receipt(&self.inbox, &self.locks, RIP, |cur| {
            for f in &mut cur.as_mut().unwrap().latest_mut().unwrap().files {
                f.state = FileState::Verified;
            }
            Ok(())
        })
        .unwrap();
        let out = publish_generation(
            &self.inbox,
            &self.locks,
            RIP,
            DEV,
            req,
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
    }
}

/// 公開先の Inbox の行を作る
fn insert_row(conn: &Connection, state: ItemState) -> i64 {
    let id = dbinbox::insert_item(conn, DIR, &canonical_key(DIR), NOW).unwrap();
    dbinbox::set_state(conn, id, state, None, NOW).unwrap();
    id
}

// ------------------------------------------------------------------ Mac からの更新の規則

#[test]
fn mac_draft_update_bumps_rev() {
    let e = env();
    e.seed(true, true);
    let conn = open_memory_connection().unwrap();
    insert_row(&conn, ItemState::Pending);
    let out = e.update(&conn, DEV, &upd(1, edited())).unwrap();
    assert_eq!(out, DraftOutcome::Updated { rev: 2 });
    let mac = e.mac();
    assert_eq!(mac.draft_rev, 2);
    assert_eq!(mac.draft, edited());
    assert_eq!(mac.draft_sha256, draft_sha256(&edited()));
    assert_eq!(mac.rip_id, RIP);
    assert_eq!(mac.device_uuid, DEV);
    // 次の版から続けられる
    let mut d = edited();
    d.album = "別のアルバム名".into();
    assert_eq!(
        e.update(&conn, DEV, &upd(2, d)).unwrap(),
        DraftOutcome::Updated { rev: 3 }
    );
}

#[test]
fn same_draft_resend_is_idempotent() {
    let e = env();
    e.seed(true, true);
    let conn = open_memory_connection().unwrap();
    assert_eq!(
        e.update(&conn, DEV, &upd(1, edited())).unwrap(),
        DraftOutcome::Updated { rev: 2 }
    );
    let before = std::fs::read(e.sidecar_path()).unwrap();
    // 応答が失われ、同じ内容を base 1 のまま送り直す
    assert_eq!(
        e.update(&conn, DEV, &upd(1, edited())).unwrap(),
        DraftOutcome::Same { rev: 2 }
    );
    assert_eq!(std::fs::read(e.sidecar_path()).unwrap(), before, "書かない");
    // 公開のときの下書きそのもの（rev 1）を送り直しても同じ
    let e2 = env();
    e2.seed(true, true);
    assert_eq!(
        e2.update(&conn, DEV, &upd(1, draft())).unwrap(),
        DraftOutcome::Same { rev: 1 }
    );
}

#[test]
fn stale_base_rev_is_conflict() {
    let e = env();
    e.seed(true, true);
    let conn = open_memory_connection().unwrap();
    assert_eq!(
        e.update(&conn, DEV, &upd(1, edited())).unwrap(),
        DraftOutcome::Updated { rev: 2 }
    );
    let mut d = edited();
    d.album = "古い画面からの編集".into();
    let before = std::fs::read(e.sidecar_path()).unwrap();
    assert_eq!(
        e.update(&conn, DEV, &upd(1, d.clone())).unwrap(),
        DraftOutcome::Conflict { rev: 2 }
    );
    assert_eq!(
        e.update(&conn, DEV, &upd(7, d)).unwrap(),
        DraftOutcome::Conflict { rev: 2 }
    );
    assert_eq!(std::fs::read(e.sidecar_path()).unwrap(), before);
}

#[test]
fn invalid_draft_is_bad_request() {
    let e = env();
    e.seed(true, true);
    let conn = open_memory_connection().unwrap();
    let before = std::fs::read(e.sidecar_path()).unwrap();
    // トラック数が TOC と合わない
    let mut d = edited();
    d.tracks.pop();
    assert!(matches!(
        e.update(&conn, DEV, &upd(1, d)),
        Err(MacRipError::BadRequest(_))
    ));
    // ハッシュが中身と合わない
    let mut u = upd(1, edited());
    u.draft_sha256 = "0".repeat(64);
    assert!(matches!(
        e.update(&conn, DEV, &u),
        Err(MacRipError::BadRequest(_))
    ));
    assert_eq!(std::fs::read(e.sidecar_path()).unwrap(), before);
}

#[test]
fn update_before_scan_is_accepted() {
    let e = env();
    e.seed(true, true);
    // 公開直後で Inbox の行がまだ無い（走査の前）
    let conn = open_memory_connection().unwrap();
    assert_eq!(
        e.update(&conn, DEV, &upd(1, edited())).unwrap(),
        DraftOutcome::Updated { rev: 2 }
    );
    // ディレクトリも無い（配置された・消えた）: 承認待ちでない
    let e2 = env();
    e2.seed(true, false);
    assert_eq!(
        e2.update(&conn, DEV, &upd(1, edited())).unwrap(),
        DraftOutcome::NotPending
    );
}

#[test]
fn update_before_publish_is_not_published() {
    let e = env();
    e.seed(false, false);
    let conn = open_memory_connection().unwrap();
    assert_eq!(
        e.update(&conn, DEV, &upd(1, edited())).unwrap(),
        DraftOutcome::NotPublished
    );
}

#[test]
fn update_after_reject_is_not_pending() {
    let e = env();
    e.seed(true, true);
    let conn = open_memory_connection().unwrap();
    let id = insert_row(&conn, ItemState::Rejected);
    let before = std::fs::read(e.sidecar_path()).unwrap();
    assert_eq!(
        e.update(&conn, DEV, &upd(1, edited())).unwrap(),
        DraftOutcome::NotPending
    );
    // 却下を受信記録に記録した件は、DB を失って行が pending で作り直されても承認待ちでない
    dbinbox::set_state(&conn, id, ItemState::Pending, None, NOW).unwrap();
    with_receipt(&e.inbox, &e.locks, RIP, |cur| {
        cur.as_mut().unwrap().latest_mut().unwrap().rejected_at = Some(NOW);
        Ok(())
    })
    .unwrap();
    assert_eq!(
        e.update(&conn, DEV, &upd(1, edited())).unwrap(),
        DraftOutcome::NotPending
    );
    assert_eq!(std::fs::read(e.sidecar_path()).unwrap(), before);
}

#[test]
fn other_device_draft_update_is_owner_and_changes_nothing() {
    let e = env();
    e.seed(true, true);
    let conn = open_memory_connection().unwrap();
    let before = std::fs::read(e.sidecar_path()).unwrap();
    let receipt_before = e.receipt();
    assert!(matches!(
        e.update(&conn, OTHER_DEV, &upd(1, edited())),
        Err(MacRipError::Owner)
    ));
    // 受信記録は自分のものでも、サイドカーの mac が別の端末なら Owner
    let mut s = Sidecar::read(&e.inbox, &RelPath::parse(DIR).unwrap())
        .unwrap()
        .unwrap();
    s.mac.as_mut().unwrap().device_uuid = OTHER_DEV.into();
    s.write(&e.inbox, &RelPath::parse(DIR).unwrap()).unwrap();
    let other = std::fs::read(e.sidecar_path()).unwrap();
    assert!(matches!(
        e.update(&conn, DEV, &upd(1, edited())),
        Err(MacRipError::Owner)
    ));
    assert_eq!(std::fs::read(e.sidecar_path()).unwrap(), other);
    assert_ne!(other, before);
    assert_eq!(e.receipt(), receipt_before);
}

#[test]
fn mac_draft_after_server_edit_is_conflict() {
    let e = env();
    e.seed(true, true);
    let conn = open_memory_connection().unwrap();
    let id = insert_row(&conn, ItemState::Pending);
    // 承認: DB に下書きが入り approved
    dbinbox::set_draft(&conn, id, &serde_json::json!({ "album": "サーバで直した" })).unwrap();
    dbinbox::set_state(&conn, id, ItemState::Approved, None, NOW).unwrap();
    let before = std::fs::read(e.sidecar_path()).unwrap();
    assert_eq!(
        e.update(&conn, DEV, &upd(1, edited())).unwrap(),
        DraftOutcome::ServerEdited
    );
    // approved から pending に戻った（配置の失敗・ファイルが増えた）件も DB の下書きがあるので同じ
    for state in [ItemState::Pending, ItemState::Failed, ItemState::Placed] {
        dbinbox::set_state(&conn, id, state, None, NOW).unwrap();
        assert_eq!(
            e.update(&conn, DEV, &upd(1, edited())).unwrap(),
            DraftOutcome::ServerEdited,
            "{state:?}"
        );
    }
    assert_eq!(std::fs::read(e.sidecar_path()).unwrap(), before);
    assert_eq!(e.mac().draft_rev, 1);
}

// ------------------------------------------------------------------ 提案への重ね

/// 公開して走査し、件を返す
async fn published_item(e: &Env, db: &Db) -> dbinbox::Item {
    e.publish(&publish_request());
    spindle::import::inbox::scan_inbox(db, &e.inbox, NOW)
        .await
        .unwrap();
    db.read(|c| dbinbox::find_by_dir_key(c, &canonical_key(DIR)))
        .await
        .unwrap()
        .unwrap()
}

/// Mac の下書きを更新する（鍵の中で受信記録を読み、db.transaction の中で。API と同じ形）
async fn update_in_tx(e: &Env, db: &Db, u: DraftUpdate) -> DraftOutcome {
    let (inbox, r) = (e.inbox.clone(), e.receipt());
    db.transaction(move |c| Ok(update_mac_draft(c, &inbox, DEV, &r, &u)))
        .await
        .unwrap()
        .unwrap()
}

async fn proposal_of(e: &Env, db: &Db, item: dbinbox::Item) -> spindle::import::inbox::Proposed {
    let inbox = e.inbox.clone();
    let layout = Config::parse(EXAMPLE).unwrap().layout;
    db.read(move |c| {
        let files = dbinbox::files(c, item.id)?;
        Ok(propose(c, &inbox, &layout, &item, &files, &[], &[]).unwrap())
    })
    .await
    .unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn mac_draft_overlays_proposal() {
    require_flac!();
    let e = env();
    let db = Db::open(&e.dir.path().join("a.db")).unwrap();
    let item = published_item(&e, &db).await;
    assert_eq!(
        update_in_tx(&e, &db, upd(1, edited())).await,
        DraftOutcome::Updated { rev: 2 }
    );
    // CAA の画像の初期値がある件
    let mut item = item;
    item.caa_picture = Some(CAA.into());
    let p = proposal_of(&e, &db, item).await;
    let d = &p.draft;
    assert_eq!(d.tracks.len(), 2);
    assert!(d.tracks[0].rel_path.ends_with("/01.flac"));
    assert_eq!(
        d.tracks[0].title, "新しい曲名",
        "タグ（公開時の曲名）でなく Mac の値"
    );
    assert_eq!(d.tracks[1].title, "曲 2");
    assert_eq!(d.tracks[0].artist, "");
    assert_eq!(d.tracks[1].artist, "ゲスト");
    assert!(d.tracks.iter().all(|t| t.keep_artists == Some(false)));
    assert!(
        d.tracks.iter().all(|t| t.picture.as_deref() == Some(CAA)),
        "CAA の画像は消さない"
    );
    assert_eq!(d.albumartist, "アーティスト");
    assert_eq!(d.album, "アルバム");
    assert_eq!(d.date.as_deref(), Some("2024"));
    let t = &d.tracks[0].tags;
    assert_eq!(t.get("LABEL"), Some(&Some(vec!["レーベル".to_string()])));
    assert_eq!(
        t.get("CATALOGNUMBER"),
        Some(&Some(vec!["ABCD-1234".to_string()]))
    );
    assert_eq!(t.get("BARCODE"), Some(&None));
    assert!(d
        .validate(
            &d.tracks
                .iter()
                .map(|t| t.rel_path.clone())
                .collect::<Vec<_>>()
        )
        .is_ok());
}

#[tokio::test(flavor = "multi_thread")]
async fn saved_db_draft_wins_over_mac_draft() {
    require_flac!();
    let e = env();
    let db = Db::open(&e.dir.path().join("a.db")).unwrap();
    let item = published_item(&e, &db).await;
    assert_eq!(
        update_in_tx(&e, &db, upd(1, edited())).await,
        DraftOutcome::Updated { rev: 2 }
    );
    let mut saved = proposal_of(&e, &db, item.clone()).await.draft;
    saved.tracks[0].title = "サーバで直した曲名".into();
    saved.album = "サーバで直したアルバム".into();
    let value = serde_json::to_value(&saved).unwrap();
    let id = item.id;
    db.write(move |c| dbinbox::set_draft(c, id, &value))
        .await
        .unwrap();
    let item = db
        .read(move |c| dbinbox::get(c, id))
        .await
        .unwrap()
        .unwrap();
    let p = proposal_of(&e, &db, item).await;
    assert_eq!(p.draft.tracks[0].title, "サーバで直した曲名");
    assert_eq!(p.draft.album, "サーバで直したアルバム");
    // 以後の Mac の更新は受け付けない
    let mut d = edited();
    d.album = "Mac の新しい編集".into();
    assert_eq!(
        update_in_tx(&e, &db, upd(2, d)).await,
        DraftOutcome::ServerEdited
    );
}

// ------------------------------------------------------------------ Inbox の API

struct App {
    router: Router,
    db: Arc<Db>,
    env: Env,
    cookie: String,
}

fn req(method: Method, uri: &str) -> axum::http::request::Builder {
    let addr: SocketAddr = LAN.parse().unwrap();
    Request::builder()
        .method(method)
        .uri(uri)
        .extension(ConnectInfo(addr))
}

impl App {
    async fn new() -> Self {
        Self::new_with(env(), None).await
    }

    /// `after_propose` があれば、`GET /api/inbox` が件の提案を作った直後に呼ばせる
    async fn new_with(env: Env, after_propose: Option<spindle::api::BeforeLockHook>) -> Self {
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
        let state = match after_propose {
            Some(h) => state.with_macrip_after_propose(h),
            None => state,
        };
        let mut app = Self {
            router: api::router(state),
            db,
            env,
            cookie: String::new(),
        };
        let (st, _, set) = app
            .send(
                Method::POST,
                "/api/auth/login",
                Some(serde_json::json!({ "password": "correct horse" })),
            )
            .await;
        assert_eq!(st, StatusCode::OK);
        app.cookie = set.unwrap().split(';').next().unwrap().to_string();
        app
    }

    async fn send(
        &self,
        method: Method,
        uri: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value, Option<String>) {
        let r = req(method, uri)
            .header(header::COOKIE, &self.cookie)
            .header(header::CONTENT_TYPE, "application/json")
            .header("sec-fetch-site", "same-origin")
            .body(Body::from(body.map(|b| b.to_string()).unwrap_or_default()))
            .unwrap();
        let res = self.router.clone().oneshot(r).await.unwrap();
        let status = res.status();
        let set = res
            .headers()
            .get(header::SET_COOKIE)
            .map(|v| v.to_str().unwrap().to_string());
        let bytes = res.into_body().collect().await.unwrap().to_bytes();
        let v = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        (status, v, set)
    }

    async fn list(&self) -> Value {
        let (st, v, _) = self.send(Method::GET, "/api/inbox", None).await;
        assert_eq!(st, StatusCode::OK, "{v}");
        v
    }

    async fn approve(&self, id: i64, query: &str, draft: &Value) -> (StatusCode, Value) {
        let (st, v, _) = self
            .send(
                Method::POST,
                &format!("/api/inbox/{id}/approve{query}"),
                Some(draft.clone()),
            )
            .await;
        (st, v)
    }

    async fn state(&self, id: i64) -> ItemState {
        self.db
            .read(move |c| dbinbox::get(c, id))
            .await
            .unwrap()
            .unwrap()
            .state
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn approve_with_stale_draft_rev_is_conflict() {
    require_flac!();
    let app = App::new().await;
    let item = published_item(&app.env, &app.db).await;
    // 画面は rev 1 の下書きを見ている
    let v = app.list().await;
    let shown = v["items"][0]["proposal"].clone();
    assert_eq!(v["items"][0]["mac_rip"]["draft_rev"], 1);
    // その間に Mac が rev 2 を送る
    assert_eq!(
        update_in_tx(&app.env, &app.db, upd(1, edited())).await,
        DraftOutcome::Updated { rev: 2 }
    );
    let (st, body) = app.approve(item.id, "?draft_rev=1", &shown).await;
    assert_eq!(st, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"], "draft_conflict");
    assert_eq!(
        body["message"],
        "Mac から新しい下書きが届きました。画面を読み込み直してから承認してください"
    );
    // 版を付けない承認も止める
    let (st, body) = app.approve(item.id, "", &shown).await;
    assert_eq!(st, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"], "draft_conflict");
    assert_eq!(app.state(item.id).await, ItemState::Pending);
    let id = item.id;
    assert!(app
        .db
        .read(move |c| dbinbox::get(c, id))
        .await
        .unwrap()
        .unwrap()
        .draft
        .is_none());

    // 読み込み直した画面（rev 2）からの承認は通る
    let v = app.list().await;
    assert_eq!(v["items"][0]["mac_rip"]["draft_rev"], 2);
    let fresh = v["items"][0]["proposal"].clone();
    assert_eq!(fresh["tracks"][0]["title"], "新しい曲名");
    let (st, body) = app.approve(item.id, "?draft_rev=2", &fresh).await;
    assert_eq!(st, StatusCode::ACCEPTED, "{body}");
    assert_eq!(app.state(item.id).await, ItemState::Approved);
    // 承認の後の Mac の送り直しは上書きしない
    let mut d = edited();
    d.album = "承認の後の編集".into();
    assert_eq!(
        update_in_tx(&app.env, &app.db, upd(2, d)).await,
        DraftOutcome::ServerEdited
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn approve_of_non_mac_item_ignores_draft_rev() {
    require_flac!();
    let app = App::new().await;
    let item = published_item(&app.env, &app.db).await;
    // サイドカーから mac を外す（Mac から送っていない CD の件と同じ形）
    let dir = RelPath::parse(DIR).unwrap();
    let mut s = Sidecar::read(&app.env.inbox, &dir).unwrap().unwrap();
    s.mac = None;
    s.write(&app.env.inbox, &dir).unwrap();
    let v = app.list().await;
    assert!(v["items"][0]["mac_rip"].is_null());
    let shown = v["items"][0]["proposal"].clone();
    let (st, body) = app.approve(item.id, "?draft_rev=99", &shown).await;
    assert_eq!(st, StatusCode::ACCEPTED, "{body}");
    assert_eq!(app.state(item.id).await, ItemState::Approved);
}

#[tokio::test(flavor = "multi_thread")]
async fn inbox_list_shows_mac_origin() {
    require_flac!();
    let app = App::new().await;
    published_item(&app.env, &app.db).await;
    let v = app.list().await;
    assert_eq!(
        v["items"][0]["mac_rip"],
        serde_json::json!({ "host": "mbp", "drive": DRIVE, "draft_rev": 1 })
    );
}

/// 一覧の提案（版 1 の中身）を作った直後に Mac が版 2 を書いても、一覧の版は中身と同じ 1 回の読みから出す
/// （版 2 と版 1 の中身を組み合わせて返すと、その画面からの approve?draft_rev=2 が Mac の更新を上書きする）
#[tokio::test(flavor = "multi_thread")]
async fn list_rev_matches_proposal_when_mac_writes_between() {
    require_flac!();
    let e = env();
    let armed = Arc::new(AtomicBool::new(false));
    let result: Arc<Mutex<Option<DraftOutcome>>> = Arc::default();
    let hook = {
        let (inbox, armed, result) = (e.inbox.clone(), armed.clone(), result.clone());
        Arc::new(move || {
            if !armed.swap(false, Ordering::SeqCst) {
                return;
            }
            // Mac の更新（行の無い DB でも公開先のディレクトリと mac で承認待ちと読む）
            let r = read_receipt(&inbox, RIP).unwrap().unwrap();
            let conn = open_memory_connection().unwrap();
            let out = update_mac_draft(&conn, &inbox, DEV, &r, &upd(1, edited()));
            *result.lock().unwrap() = out.ok();
        }) as spindle::api::BeforeLockHook
    };
    let app = App::new_with(e, Some(hook)).await;
    let item = published_item(&app.env, &app.db).await;
    armed.store(true, Ordering::SeqCst);
    let v = app.list().await;
    assert_eq!(
        *result.lock().unwrap(),
        Some(DraftOutcome::Updated { rev: 2 })
    );
    let shown = v["items"][0]["proposal"].clone();
    assert_eq!(shown["tracks"][0]["title"], "曲 1", "提案は版 1 の中身");
    assert_eq!(v["items"][0]["mac_rip"]["draft_rev"], 1, "版も同じ読みの 1");
    let (st, body) = app.approve(item.id, "?draft_rev=1", &shown).await;
    assert_eq!(st, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"], "draft_conflict");
    assert_eq!(app.state(item.id).await, ItemState::Pending);
    let v = app.list().await;
    assert_eq!(v["items"][0]["mac_rip"]["draft_rev"], 2);
    assert_eq!(
        v["items"][0]["proposal"]["tracks"][0]["title"],
        "新しい曲名"
    );
}

/// 読めないサイドカー: 版を付けた承認は 409 で何も書かない。版の無い承認は今までどおり通す
#[tokio::test(flavor = "multi_thread")]
async fn approve_with_unreadable_sidecar_and_draft_rev_is_conflict() {
    require_flac!();
    let app = App::new().await;
    let item = published_item(&app.env, &app.db).await;
    let shown = app.list().await["items"][0]["proposal"].clone();
    std::fs::write(app.env.sidecar_path(), b"{ broken").unwrap();
    let (st, body) = app.approve(item.id, "?draft_rev=1", &shown).await;
    assert_eq!(st, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"], "draft_conflict");
    let id = item.id;
    let row = app
        .db
        .read(move |c| dbinbox::get(c, id))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.state, ItemState::Pending);
    assert!(row.draft.is_none(), "DB は変わらない");
    let (st, body) = app.approve(item.id, "", &shown).await;
    assert_eq!(st, StatusCode::ACCEPTED, "{body}");
}

#[tokio::test(flavor = "multi_thread")]
async fn approve_with_malformed_draft_rev_is_json_bad_request() {
    require_flac!();
    let app = App::new().await;
    let item = published_item(&app.env, &app.db).await;
    let shown = app.list().await["items"][0]["proposal"].clone();
    let (st, body) = app.approve(item.id, "?draft_rev=abc", &shown).await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["error"], "bad_request");
    assert!(body["message"].is_string());
    assert_eq!(app.state(item.id).await, ItemState::Pending);
}

/// 承認と Mac の更新を同時に始める: どちらか一方だけが勝ち、もう一方を上書きしない
#[tokio::test(flavor = "multi_thread")]
async fn approve_and_mac_update_race_has_one_winner() {
    require_flac!();
    let (mut approved, mut updated) = (0, 0);
    // 半分はそのまま同時に（Mac が先に着きやすい）、半分は Mac の更新を 1〜4 ms 遅らせて（承認が先に着きやすい）始め、
    // どちらが先に書き込みのコネクションに着いても確かめる
    for i in 0..16u64 {
        let app = App::new().await;
        let item = published_item(&app.env, &app.db).await;
        let shown = app.list().await["items"][0]["proposal"].clone();
        let ((st, body), out) = tokio::join!(app.approve(item.id, "?draft_rev=1", &shown), async {
            if i % 2 == 1 {
                tokio::time::sleep(std::time::Duration::from_millis(1 + i / 2 % 4)).await;
            }
            update_in_tx(&app.env, &app.db, upd(1, edited())).await
        });
        let id = item.id;
        let row = app
            .db
            .read(move |c| dbinbox::get(c, id))
            .await
            .unwrap()
            .unwrap();
        let mac = app.env.mac();
        match (st, out) {
            (StatusCode::ACCEPTED, DraftOutcome::ServerEdited) => {
                approved += 1;
                assert_eq!(row.state, ItemState::Approved);
                assert_eq!(row.draft.as_ref().unwrap(), &shown);
                assert_eq!(mac.draft_rev, 1, "承認の後に Mac の版は進まない");
                assert_eq!(mac.draft, draft());
            }
            (StatusCode::CONFLICT, DraftOutcome::Updated { rev: 2 }) => {
                updated += 1;
                assert_eq!(body["error"], "draft_conflict");
                assert_eq!(row.state, ItemState::Pending);
                assert!(row.draft.is_none());
                assert_eq!(mac.draft_rev, 2);
                assert_eq!(mac.draft, edited());
            }
            other => panic!("両方勝つ・両方負ける組み合わせ: {other:?} {body}"),
        }
    }
    eprintln!("承認が勝った {approved} 回、Mac が勝った {updated} 回");
}
