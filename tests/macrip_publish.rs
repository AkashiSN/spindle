//! 照合を通った Mac の取り込みの世代を Inbox の `CD/…` へ公開する（`import::macrip::publish`。
//! 計画 5 Task 4）。一時ディレクトリの Inbox に本物の `RootDir` で書いて確かめる。
//! 照合そのもの（全デコード）は Task 3 の試験が見るので、ここではチャンクで受け取った後に状態を
//! Verified にして公開の手順だけを見る

#![cfg(target_os = "linux")]

use std::path::PathBuf;
use std::sync::OnceLock;

use sha2::{Digest, Sha256};
use spindle::cd::metadata::{DiscMetadata, DiscTrackMetadata, MetadataSource};
use spindle::cd::riplog::{OffsetSource, RipOrigin, RipReport, TrackCrcs, TrackRead};
use spindle::cd::toc::Toc;
use spindle::config::UploadConfig;
use spindle::domain::relpath::RelPath;
use spindle::fsroot::RootDir;
use spindle::import::macrip::{
    begin_with, generation_dir, mac_inbox_dir, publish_generation, read_receipt, receive_chunk,
    with_receipt, BeginOutcome, FileState, MacRipError, MacRipLocks, Placement, PublishOutcome,
    PublishStep,
};
use spindle::import::sidecar::{RipEntry, RipEntryExt as _, Sidecar};
use spindle_cd::sendproto::{
    content_sha256, draft_sha256, BeginRequest, Companions, ManifestFile, PublishRequest,
    RipManifest,
};

const RIP: &str = "0123456789abcdef0123456789abcdef";
const DEV: &str = "device-a";
const NOW: i64 = 1_700_000_000;
/// DiscID が `Pmj4hPdkGckCxpSFFMoexmR6r1s-` になる 2 トラックの TOC
const TOC: &str = "0:20144:40290";
const DIR: &str = "CD/アーティスト - アルバム [Pmj4hPdkGckCxpSFFMoexmR6r1s-]";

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

// ------------------------------------------------------------------ 準備

struct Env {
    dir: tempfile::TempDir,
    inbox: RootDir,
    locks: MacRipLocks,
}

fn env() -> Env {
    let dir = tempfile::tempdir().unwrap();
    let inbox = RootDir::open(dir.path()).unwrap();
    Env {
        dir,
        inbox,
        locks: MacRipLocks::default(),
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// 短い本物の FLAC を 2 本（中身の長さは TOC と違う。照合はこの試験の対象外）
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

/// 中身が FLAC でない 2 ファイル（タグを書く前に止まる試験用）
fn fake_bytes() -> Vec<Vec<u8>> {
    vec![vec![1u8; 1000], vec![2u8; 1500]]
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
            pcm_md5: format!("{i:032x}"),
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

fn request() -> PublishRequest {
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

impl Env {
    fn path(&self, rel: &str) -> PathBuf {
        self.dir.path().join(rel)
    }

    /// begin → 全ファイルをチャンクで受け取る（`verified` なら照合済みにする）
    fn receive(&self, bytes: &[Vec<u8>], verified: bool) {
        let m = manifest(bytes);
        let out = self.begin(bytes, Placement::Discarded).unwrap();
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
        if verified {
            with_receipt(&self.inbox, &self.locks, RIP, |cur| {
                for f in &mut cur.as_mut().unwrap().latest_mut().unwrap().files {
                    f.state = FileState::Verified;
                }
                Ok(())
            })
            .unwrap();
        }
    }

    /// begin（`resend: false`）。最新の世代が公開済みなら `placement` を答える
    fn begin(&self, bytes: &[Vec<u8>], placement: Placement) -> Result<BeginOutcome, MacRipError> {
        begin_with(
            &self.inbox,
            &self.locks,
            &UploadConfig::default(),
            DEV,
            &BeginRequest {
                manifest: manifest(bytes),
                resend: false,
            },
            &move |_| Ok(placement),
            &|_| Ok(false),
            NOW,
            &|| Ok(u64::MAX),
        )
    }

    fn published(&self) -> spindle::import::macrip::Published {
        let r = read_receipt(&self.inbox, RIP).unwrap().unwrap();
        let g = r.latest().unwrap();
        assert_eq!(g.publishing_to, None);
        g.published.clone().unwrap()
    }

    fn publish(
        &self,
        req: &PublishRequest,
        fault: &dyn Fn(PublishStep) -> bool,
    ) -> Result<PublishOutcome, MacRipError> {
        publish_generation(
            &self.inbox,
            &self.locks,
            RIP,
            DEV,
            req,
            NOW,
            &|_| Ok(false),
            fault,
        )
    }

    fn cd_entries(&self) -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(self.path("CD"))
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        v.sort();
        v
    }
}

/// 受け取って照合済みにした世代 1 を公開する
fn publish_ok(e: &Env) -> RelPath {
    e.receive(flacs(), true);
    match e.publish(&request(), &|_| false).unwrap() {
        PublishOutcome::Published { rel_dir } => rel_dir,
        other => panic!("公開でない: {other:?}"),
    }
}

/// デコードした PCM（LE i16）の MD5 とフレーム数
fn pcm_of(file: std::fs::File) -> (String, u64) {
    use md5::{Digest as _, Md5};
    let mut md5 = Md5::new();
    let frames = spindle::media::fingerprint::decode_s16(file, Some("flac"), |samples| {
        for x in samples {
            md5.update(x.to_le_bytes());
        }
        Ok(())
    })
    .unwrap();
    (hex(&md5.finalize()[..]), frames)
}

/// 公開した FLAC の音声が、タグを書く前の元のファイルと同じか
fn assert_audio_unchanged(e: &Env, rel: &RelPath) {
    let tmp = tempfile::tempdir().unwrap();
    for (i, orig) in flacs().iter().enumerate() {
        let name = format!("{:02}.flac", i + 1);
        let p = tmp.path().join(&name);
        std::fs::write(&p, orig).unwrap();
        let want = pcm_of(std::fs::File::open(&p).unwrap());
        let got = pcm_of(e.inbox.open_file(&rel.join(&name).unwrap()).unwrap());
        assert_eq!(got, want, "{name} の音声が変わった");
        assert_eq!(got.1, 44_100);
    }
}

fn tag(inbox: &RootDir, rel: &RelPath, name: &str, key: &str) -> String {
    let f = inbox.open_file(&rel.join(name).unwrap()).unwrap();
    let t = spindle::domain::tags::read_transfer_tags(f, Some("flac")).unwrap();
    t.items
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(key))
        .map(|(_, v)| v.clone())
        .unwrap_or_default()
}

// ------------------------------------------------------------------ 試験

#[test]
fn publish_places_like_server_rip() {
    require_flac!();
    let e = env();
    let rel = publish_ok(&e);
    let inbox = &e.inbox;
    assert_eq!(rel.as_str(), DIR);
    let side = Sidecar::read(inbox, &rel).unwrap().unwrap();
    let mac = side.mac.as_ref().unwrap();
    assert_eq!(mac.draft_rev, 1);
    assert_eq!(mac.rip_id, RIP);
    assert_eq!(mac.generation, 1);
    assert_eq!(mac.device_uuid, DEV);
    assert_eq!(mac.draft, draft());
    assert_eq!(mac.draft_sha256, draft_sha256(&draft()));
    assert_eq!(side.category.as_deref(), Some("Pops"));
    assert!(side.rip.unwrap().check().is_ok());
    assert_eq!(tag(inbox, &rel, "01.flac", "TITLE"), "曲 1");
    assert_eq!(tag(inbox, &rel, "02.flac", "TITLE"), "曲 2");
    assert_eq!(tag(inbox, &rel, "01.flac", "ALBUMARTIST"), "アーティスト");
    assert_eq!(
        tag(inbox, &rel, "01.flac", "MUSICBRAINZ_DISCID"),
        "Pmj4hPdkGckCxpSFFMoexmR6r1s-"
    );
    assert!(inbox.stat(&rel.join("rip.log").unwrap()).is_ok());
    assert!(inbox.stat(&rel.join("disc.cue").unwrap()).is_ok());
    assert!(inbox.stat(&rel.join("disc.toc").unwrap()).is_ok());
    assert_eq!(
        std::fs::read_to_string(e.path(DIR).join("rip.log")).unwrap(),
        "Mac で取り込んだログ\n"
    );
    assert!(inbox.stat(&generation_dir(RIP, 1).unwrap()).is_err()); // g1 ごと移った
    assert_audio_unchanged(&e, &rel);
    assert!(e.published().target_confirmed);
    // 公開先に tmp を持ち込まない
    let names: Vec<String> = std::fs::read_dir(e.path(DIR))
        .unwrap()
        .map(|x| x.unwrap().file_name().into_string().unwrap())
        .collect();
    assert!(names.iter().all(|n| !n.starts_with('.')), "{names:?}");
    // 受信記録に公開先が残る
    let r = read_receipt(inbox, RIP).unwrap().unwrap();
    let g = r.latest().unwrap();
    assert_eq!(g.published.as_ref().unwrap().rel_dir, DIR);
    assert_eq!(g.publishing_to, None);
    // 同じ要求の再送は既存を返す
    assert_eq!(
        e.publish(&request(), &|_| false).unwrap(),
        PublishOutcome::AlreadyPublished { rel_dir: rel }
    );
}

#[test]
fn publish_retry_after_crash_returns_existing() {
    require_flac!();
    let e = env();
    e.receive(flacs(), true);
    let r = e.publish(&request(), &|s| s == PublishStep::AfterRename);
    assert!(r.is_err());
    let rec = read_receipt(&e.inbox, RIP).unwrap().unwrap();
    assert_eq!(rec.latest().unwrap().publishing_to.as_deref(), Some(DIR));
    assert!(rec.latest().unwrap().published.is_none());

    let rel = RelPath::parse(DIR).unwrap();
    assert_eq!(
        e.publish(&request(), &|_| false).unwrap(),
        PublishOutcome::AlreadyPublished {
            rel_dir: rel.clone()
        }
    );
    assert_eq!(e.cd_entries().len(), 1, "CD/ の下は 1 件だけ");
    assert!(
        e.published().target_confirmed,
        "公開先は自分の公開と確かめた"
    );
    let rec = read_receipt(&e.inbox, RIP).unwrap().unwrap();
    let g = rec.latest().unwrap();
    assert_eq!(g.published.as_ref().unwrap().rel_dir, DIR);
    assert_eq!(g.publishing_to, None);
    // その後も既存を返す
    assert_eq!(
        e.publish(&request(), &|_| false).unwrap(),
        PublishOutcome::AlreadyPublished { rel_dir: rel }
    );
}

#[test]
fn publish_retry_after_crash_during_assembly_publishes() {
    require_flac!();
    let e = env();
    e.receive(flacs(), true);
    assert!(e
        .publish(&request(), &|s| s == PublishStep::AfterTags)
        .is_err());
    assert!(e.inbox.stat(&generation_dir(RIP, 1).unwrap()).is_ok());
    let rel = match e.publish(&request(), &|_| false).unwrap() {
        PublishOutcome::Published { rel_dir } => rel_dir,
        other => panic!("公開でない: {other:?}"),
    };
    assert_eq!(rel.as_str(), DIR);
    assert_eq!(tag(&e.inbox, &rel, "01.flac", "TITLE"), "曲 1");
    assert_audio_unchanged(&e, &rel);
    // 書き直しても値は 1 つ
    let f = e.inbox.open_file(&rel.join("01.flac").unwrap()).unwrap();
    let t = spindle::domain::tags::read_transfer_tags(f, Some("flac")).unwrap();
    assert_eq!(t.items.iter().filter(|(k, _)| k == "TITLE").count(), 1);
}

#[test]
fn publish_before_all_verified_is_not_complete() {
    let e = env();
    e.receive(&fake_bytes(), false);
    // 01 だけ照合済み
    with_receipt(&e.inbox, &e.locks, RIP, |cur| {
        cur.as_mut().unwrap().latest_mut().unwrap().files[0].state = FileState::Verified;
        Ok(())
    })
    .unwrap();
    assert!(matches!(
        e.publish(&request(), &|_| false),
        Err(MacRipError::NotComplete)
    ));
    assert!(!e.path("CD").exists());
    assert!(e.inbox.stat(&generation_dir(RIP, 1).unwrap()).is_ok());
    let rec = read_receipt(&e.inbox, RIP).unwrap().unwrap();
    assert!(rec.latest().unwrap().publishing_to.is_none());
}

/// 揃った `.part` が rename 前に残っていた（復旧で Complete になる）→ NotComplete でも復旧の結果は書く
#[test]
fn not_complete_still_saves_repair() {
    let e = env();
    e.receive(&fake_bytes(), true);
    // 01 の NN.flac を .part に戻して、受信記録は Verified のまま（復旧の規則で Complete になる）
    let g = e.path(generation_dir(RIP, 1).unwrap().as_str());
    std::fs::rename(g.join("01.flac"), g.join("01.flac.part")).unwrap();
    assert!(matches!(
        e.publish(&request(), &|_| false),
        Err(MacRipError::NotComplete)
    ));
    assert!(g.join("01.flac").exists());
    let rec = read_receipt(&e.inbox, RIP).unwrap().unwrap();
    assert_eq!(rec.latest().unwrap().files[0].state, FileState::Complete);
}

#[test]
fn publish_name_collision_gets_suffix() {
    require_flac!();
    let e = env();
    std::fs::create_dir_all(e.path(DIR)).unwrap();
    let rel = publish_ok(&e);
    assert_eq!(rel.as_str(), format!("{DIR} (2)"));
    assert_eq!(tag(&e.inbox, &rel, "01.flac", "TITLE"), "曲 1");
    assert_eq!(
        std::fs::read_dir(e.path(DIR)).unwrap().count(),
        0,
        "先にあった件には触れない"
    );
}

#[test]
fn publish_skips_name_with_remaining_inbox_row() {
    require_flac!();
    let e = env();
    e.receive(flacs(), true);
    // DIR はディレクトリが無いが Inbox の行が残っている（配置済みで 24 時間残る行など）
    let asked = std::sync::Mutex::new(Vec::new());
    let occupied = |to: &RelPath| {
        asked.lock().unwrap().push(to.as_str().to_string());
        Ok(to.as_str() == DIR)
    };
    let out = publish_generation(
        &e.inbox,
        &e.locks,
        RIP,
        DEV,
        &request(),
        NOW,
        &occupied,
        &|_| false,
    )
    .unwrap();
    let want = format!("{DIR} (2)");
    assert_eq!(
        out,
        PublishOutcome::Published {
            rel_dir: RelPath::parse(&want).unwrap()
        }
    );
    assert!(!e.path(DIR).exists(), "行の残る名前は使わない");
    assert_eq!(*asked.lock().unwrap(), vec![DIR.to_string(), want]);
}

#[test]
fn publish_gives_up_after_nine_collisions() {
    require_flac!();
    let e = env();
    let toc = Toc::parse(TOC).unwrap();
    let meta = draft().with_placeholder_titles();
    for attempt in 1..=9 {
        let rel = mac_inbox_dir(&toc, &meta, attempt).unwrap();
        std::fs::create_dir_all(e.path(rel.as_str())).unwrap();
    }
    e.receive(flacs(), true);
    match e.publish(&request(), &|_| false) {
        Err(MacRipError::BadRequest(m)) => assert!(m.contains("9 件"), "{m}"),
        other => panic!("BadRequest でない: {other:?}"),
    }
    let rec = read_receipt(&e.inbox, RIP).unwrap().unwrap();
    assert!(rec.latest().unwrap().publishing_to.is_none());
    assert!(e.inbox.stat(&generation_dir(RIP, 1).unwrap()).is_ok());
}

#[test]
fn mac_inbox_dir_suffixes() {
    let toc = Toc::parse(TOC).unwrap();
    let meta = draft().with_placeholder_titles();
    assert_eq!(mac_inbox_dir(&toc, &meta, 1).unwrap().as_str(), DIR);
    assert_eq!(
        mac_inbox_dir(&toc, &meta, 9).unwrap().as_str(),
        format!("{DIR} (9)")
    );
    assert!(mac_inbox_dir(&toc, &meta, 0).is_err());
    assert!(mac_inbox_dir(&toc, &meta, 10).is_err());
    let mut empty = draft();
    empty.album.clear();
    empty.album_artist.clear();
    assert_eq!(
        mac_inbox_dir(&toc, &empty.with_placeholder_titles(), 2)
            .unwrap()
            .as_str(),
        "CD/[Pmj4hPdkGckCxpSFFMoexmR6r1s-] (2)"
    );
}

#[test]
fn publish_rejects_entry_without_mac_origin() {
    let e = env();
    e.receive(&fake_bytes(), true);
    let mut req = request();
    req.rip.report.origin = None;
    assert!(matches!(
        e.publish(&req, &|_| false),
        Err(MacRipError::BadRequest(_))
    ));
    assert!(!e.path("CD").exists());
    let rec = read_receipt(&e.inbox, RIP).unwrap().unwrap();
    assert!(rec.latest().unwrap().publishing_to.is_none());
}

#[test]
fn publish_rejects_files_not_matching_manifest() {
    let e = env();
    e.receive(&fake_bytes(), true);
    let mut req = request();
    req.rip.files = vec!["02.flac".into(), "01.flac".into()];
    assert!(matches!(
        e.publish(&req, &|_| false),
        Err(MacRipError::BadRequest(_))
    ));
    // ほかの不一致: ログの名前・TOC・下書きのハッシュ・世代・端末
    let mut req = request();
    req.rip.log = "rip1.log".into();
    assert!(matches!(
        e.publish(&req, &|_| false),
        Err(MacRipError::BadRequest(_))
    ));
    let mut req = request();
    req.draft_sha256 = "0".repeat(64);
    assert!(matches!(
        e.publish(&req, &|_| false),
        Err(MacRipError::BadRequest(_))
    ));
    let mut req = request();
    req.generation = 2;
    assert!(matches!(
        e.publish(&req, &|_| false),
        Err(MacRipError::Generation)
    ));
    assert!(matches!(
        publish_generation(
            &e.inbox,
            &e.locks,
            RIP,
            "device-b",
            &request(),
            NOW,
            &|_| Ok(false),
            &|_| false
        ),
        Err(MacRipError::Owner)
    ));
    assert!(!e.path("CD").exists());
}

#[test]
fn server_sidecar_without_mac_still_parses() {
    let json = br#"{"version":1,"category":"Pops","files":{}}"#;
    let s = Sidecar::parse(json).unwrap();
    assert_eq!(s.mac, None);
    assert_eq!(s.category.as_deref(), Some("Pops"));
    let out = String::from_utf8(s.to_json()).unwrap();
    assert!(!out.contains("\"mac\""), "{out}");
}

/// rename の後・記録の前に落ち、やり直しまでに公開先が消えていた（人が承認・配置した、DB を失って
/// 行も無いなど。公開は DB を見ないので同じ）→ 公開済みとして記録し（確かめられなかった印）、既存を返す。
/// begin（resend: false）も続き（受信中）ではなく既存を返す
#[test]
fn retry_after_crash_with_target_removed_records_unconfirmed() {
    require_flac!();
    // 公開先だけを消す・親の CD/ ごと消す
    for whole_cd in [false, true] {
        let e = env();
        e.receive(flacs(), true);
        assert!(e
            .publish(&request(), &|s| s == PublishStep::AfterRename)
            .is_err());
        if whole_cd {
            std::fs::remove_dir_all(e.path("CD")).unwrap();
        } else {
            std::fs::remove_dir_all(e.path(DIR)).unwrap();
        }
        assert_eq!(
            e.publish(&request(), &|_| false).unwrap(),
            PublishOutcome::AlreadyPublished {
                rel_dir: RelPath::parse(DIR).unwrap()
            },
            "whole_cd = {whole_cd}"
        );
        let p = e.published();
        assert_eq!(p.rel_dir, DIR);
        assert!(!p.target_confirmed);
        assert_eq!(
            e.begin(flacs(), Placement::Unconfirmed).unwrap(),
            BeginOutcome::Existing
        );
        if whole_cd {
            assert!(!e.path("CD").exists(), "作り直さない");
        } else {
            assert!(e.cd_entries().is_empty(), "作り直さない");
        }
    }
}

/// 公開先が別の件（サイドカーの mac が別の取り込み・mac の無いサーバの取り込み）に置き換わっていた
#[test]
fn retry_after_crash_with_target_replaced_records_unconfirmed() {
    require_flac!();
    for other_mac in [true, false] {
        let e = env();
        e.receive(flacs(), true);
        assert!(e
            .publish(&request(), &|s| s == PublishStep::AfterRename)
            .is_err());
        let rel = RelPath::parse(DIR).unwrap();
        let mut side = Sidecar::read(&e.inbox, &rel).unwrap().unwrap();
        std::fs::remove_dir_all(e.path(DIR)).unwrap();
        std::fs::create_dir_all(e.path(DIR)).unwrap();
        if other_mac {
            side.mac.as_mut().unwrap().rip_id = "fedcba9876543210fedcba9876543210".into();
        } else {
            side.mac = None;
        }
        side.write(&e.inbox, &rel).unwrap();
        assert_eq!(
            e.publish(&request(), &|_| false).unwrap(),
            PublishOutcome::AlreadyPublished {
                rel_dir: rel.clone()
            }
        );
        assert!(!e.published().target_confirmed);
        assert_eq!(
            e.begin(flacs(), Placement::Unconfirmed).unwrap(),
            BeginOutcome::Existing
        );
        // 置き換わった件には触れない
        let names: Vec<_> = std::fs::read_dir(e.path(DIR)).unwrap().collect();
        assert_eq!(names.len(), 1);
    }
}

/// 9 件の衝突で公開できなかった組み立てを、ディスク番号を直した下書きで公開し直す → 同梱ファイルは 1 組だけ
#[test]
fn republish_after_disc_number_change_leaves_one_companion_set() {
    require_flac!();
    let e = env();
    let toc = Toc::parse(TOC).unwrap();
    let meta = draft().with_placeholder_titles();
    for attempt in 1..=9 {
        let rel = mac_inbox_dir(&toc, &meta, attempt).unwrap();
        std::fs::create_dir_all(e.path(rel.as_str())).unwrap();
    }
    e.receive(flacs(), true);
    assert!(matches!(
        e.publish(&request(), &|_| false),
        Err(MacRipError::BadRequest(_))
    ));
    let gdir = e.path(generation_dir(RIP, 1).unwrap().as_str());
    assert!(gdir.join("disc.cue").exists(), "前の組み立てが残っている");
    std::fs::remove_dir(e.path(DIR)).unwrap();

    let mut req = request();
    req.draft.disc_no = 2;
    req.draft.disc_count = 2;
    req.draft_sha256 = draft_sha256(&req.draft);
    req.rip.log = "rip2.log".into();
    let rel = match e.publish(&req, &|_| false).unwrap() {
        PublishOutcome::Published { rel_dir } => rel_dir,
        other => panic!("公開でない: {other:?}"),
    };
    assert_eq!(rel.as_str(), DIR);
    let mut names: Vec<String> = std::fs::read_dir(e.path(DIR))
        .unwrap()
        .map(|x| x.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    assert_eq!(
        names,
        [
            "01.flac",
            "02.flac",
            "disc2.cue",
            "disc2.toc",
            "rip2.log",
            "spindle-inbox.json"
        ]
    );
    assert_eq!(tag(&e.inbox, &rel, "01.flac", "DISCNUMBER"), "2");
    assert_audio_unchanged(&e, &rel);
}

/// 破棄扱いの世代は、公開の途中（publishing_to がある）でも公開しない
#[test]
fn abandoned_generation_is_not_published_even_while_publishing() {
    let e = env();
    e.receive(&fake_bytes(), true);
    with_receipt(&e.inbox, &e.locks, RIP, |cur| {
        let g = cur.as_mut().unwrap().latest_mut().unwrap();
        g.abandoned_at = Some(NOW);
        g.publishing_to = Some(DIR.into());
        Ok(())
    })
    .unwrap();
    assert!(matches!(
        e.publish(&request(), &|_| false),
        Err(MacRipError::Generation)
    ));
    assert!(!e.path("CD").exists());
}
