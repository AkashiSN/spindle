//! Mac の取り込みの受け口 `/api/agent/rips/*`（計画 5 Task 6）。Bearer・端末の結びつき・誤りの写像・
//! 照合係との連携・公開の後の inbox ジョブの投入を、本物のルータで確かめる。
//! 照合は試験用の関数（sha256 だけを見る・止められる）に差し替える（全デコードは Task 3 の試験が見る）

#![cfg(target_os = "linux")]

mod agent_support;
use agent_support::*;

use std::io::Read as _;
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::Duration;

use axum::body::Body;
use http_body_util::BodyExt;
use sha2::{Digest, Sha256};
use spindle::cd::metadata::{DiscMetadata, DiscTrackMetadata, MetadataSource};
use spindle::cd::riplog::{OffsetSource, RipOrigin, RipReport, TrackCrcs, TrackRead};
use spindle::cd::toc::Toc;
use spindle::db::inbox as dbinbox;
use spindle::domain::relpath::canonical_key;
use spindle::fsroot::RootDir;
use spindle::import::macrip::{
    read_receipt, receive_chunk, FileState, MacRipLocks, VerifyFailure, VerifyFn,
};
use spindle::import::sidecar::{RipEntry, SIDECAR_NAME};
use spindle_cd::sendproto::{
    content_sha256, draft_sha256, BeginRequest, Companions, ManifestFile, PublishRequest,
    RipManifest,
};
use tower::ServiceExt;

const RIP: &str = "0123456789abcdef0123456789abcdef";
const RIP2: &str = "fedcba9876543210fedcba9876543210";
const RIP3: &str = "00112233445566778899aabbccddeeff";
const NOW: i64 = 1_700_000_000;
/// DiscID が `Pmj4hPdkGckCxpSFFMoexmR6r1s-` になる 2 トラックの TOC
const TOC: &str = "0:20144:40290";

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

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// 短い本物の FLAC を 2 本（公開でタグを書くため。中身の長さは TOC と違う）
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

/// 中身が FLAC でない 2 ファイル（公開まで行かない試験用）
fn fake_bytes() -> Vec<Vec<u8>> {
    vec![vec![1u8; 1000], vec![2u8; 1500]]
}

fn manifest(rip_id: &str, bytes: &[Vec<u8>]) -> RipManifest {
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
        rip_id: rip_id.into(),
        toc: TOC.into(),
        content_sha256: content_sha256(TOC, &files),
        files,
    }
}

fn begin_body(rip_id: &str, bytes: &[Vec<u8>]) -> Value {
    serde_json::to_value(BeginRequest {
        manifest: manifest(rip_id, bytes),
        resend: false,
    })
    .unwrap()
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

fn publish_body() -> Value {
    let d = draft();
    serde_json::to_value(PublishRequest {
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
    })
    .unwrap()
}

fn draft_body() -> Value {
    let d = draft();
    json!({ "base_rev": 1, "draft_sha256": draft_sha256(&d), "draft": d })
}

/// sha256 だけを見る照合
fn sha_check(mut f: std::fs::File, m: &ManifestFile) -> Result<(), VerifyFailure> {
    let mut b = Vec::new();
    f.read_to_end(&mut b)
        .map_err(|e| VerifyFailure::Io(e.to_string()))?;
    if hex(&Sha256::digest(&b)) == m.sha256 {
        Ok(())
    } else {
        Err(VerifyFailure::Sha256)
    }
}

fn sha_verify() -> VerifyFn {
    Arc::new(sha_check)
}

/// 開くまで照合を止める門
#[derive(Clone, Default)]
struct Gate(Arc<(Mutex<bool>, Condvar)>);

impl Gate {
    fn open(&self) {
        *self.0 .0.lock().unwrap() = true;
        self.0 .1.notify_all();
    }

    fn verify(&self) -> VerifyFn {
        let g = self.clone();
        Arc::new(move |f: std::fs::File, m: &ManifestFile| {
            let (lock, cv) = &*g.0;
            let mut open = lock.lock().unwrap();
            while !*open {
                open = cv.wait(open).unwrap();
            }
            drop(open);
            sha_check(f, m)
        })
    }
}

impl App {
    fn inbox_path(&self, rel: &str) -> PathBuf {
        self.inbox.as_ref().unwrap().join(rel)
    }

    async fn idle(&self) {
        tokio::time::timeout(
            Duration::from_secs(30),
            self.verifier.as_ref().unwrap().wait_idle(),
        )
        .await
        .expect("照合係が止まらない");
    }

    /// 本文をバイト列で PUT する（チャンク）
    async fn put_bytes(&self, token: &str, uri: &str, bytes: Vec<u8>) -> (StatusCode, Value) {
        self.send_raw(token, Method::PUT, uri, "application/octet-stream", bytes)
            .await
    }

    /// 任意の本文と Content-Type で送る（壊れた JSON など）
    async fn send_raw(
        &self,
        token: &str,
        method: Method,
        uri: &str,
        content_type: &str,
        bytes: Vec<u8>,
    ) -> (StatusCode, Value) {
        let r = req(method, uri)
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .header(header::CONTENT_TYPE, content_type)
            .body(Body::from(bytes))
            .unwrap();
        let res = self.router.clone().oneshot(r).await.unwrap();
        let status = res.status();
        let body = res.into_body().collect().await.unwrap().to_bytes();
        (status, serde_json::from_slice(&body).unwrap_or(Value::Null))
    }

    async fn chunk(
        &self,
        token: &str,
        rip_id: &str,
        name: &str,
        offset: u64,
        bytes: Vec<u8>,
    ) -> (StatusCode, Value) {
        self.put_bytes(
            token,
            &format!("/api/agent/rips/{rip_id}/g/1/files/{name}?offset={offset}"),
            bytes,
        )
        .await
    }

    async fn begin_rip(&self, token: &str, rip_id: &str, bytes: &[Vec<u8>]) -> Value {
        let (st, v) = self
            .agent_call(
                Some(token),
                Method::POST,
                "/api/agent/rips",
                Some(begin_body(rip_id, bytes)),
            )
            .await;
        assert_eq!(st, StatusCode::OK, "{v}");
        v
    }

    async fn status(&self, token: &str, rip_id: &str) -> (StatusCode, Value) {
        self.agent_call(
            Some(token),
            Method::GET,
            &format!("/api/agent/rips/{rip_id}"),
            None,
        )
        .await
    }

    /// begin → 全ファイル → 照合 → 公開。公開先（Inbox 相対）を返す
    async fn send_all(&self, token: &str, rip_id: &str) -> String {
        let bytes = flacs();
        self.begin_rip(token, rip_id, bytes).await;
        for (i, b) in bytes.iter().enumerate() {
            let (st, v) = self
                .chunk(token, rip_id, &format!("{:02}.flac", i + 1), 0, b.clone())
                .await;
            assert_eq!(st, StatusCode::OK, "{v}");
            assert_eq!(v["complete"], true);
        }
        self.idle().await;
        let (st, v) = self
            .agent_call(
                Some(token),
                Method::POST,
                &format!("/api/agent/rips/{rip_id}/publish"),
                Some(publish_body()),
            )
            .await;
        assert_eq!(st, StatusCode::OK, "{v}");
        assert_eq!(v["state"], "pending_approval", "{v}");
        v["inbox"]["rel_dir"].as_str().unwrap().to_string()
    }
}

/// Mac 経由の端末を pair して Bearer を返す
async fn device(app: &App, name: &str) -> String {
    let id = app.create_iphone(name).await;
    app.pair(id).await
}

// ------------------------------------------------------------------ 試験

#[tokio::test(flavor = "multi_thread")]
async fn rips_require_bearer() {
    let app = App::with_macrip(sha_verify()).await;
    let (st, _) = app
        .agent_call(None, Method::GET, &format!("/api/agent/rips/{RIP}"), None)
        .await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);
    let (st, _) = app
        .agent_call(
            None,
            Method::POST,
            "/api/agent/rips",
            Some(begin_body(RIP, &fake_bytes())),
        )
        .await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);
    // Cookie（UI のセッション）でも開かない
    let (st, _) = app
        .call(Method::GET, &format!("/api/agent/rips/{RIP}"), None)
        .await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);
    assert!(
        !app.inbox_path(&format!(".spindle-macrip-{RIP}")).exists(),
        "何も作らない"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn full_send_creates_inbox_item_and_enqueues_inbox_job() {
    require_flac!();
    let app = App::with_macrip(sha_verify()).await;
    let token = device(&app, "Mac").await;
    let (st, v) = app.status(&token, RIP).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(v["state"], "unknown", "記録が無くても 200");

    let v = app.begin_rip(&token, RIP, flacs()).await;
    assert_eq!(v["state"], "receiving", "{v}");
    assert_eq!(v["generation"], 1);

    let rel_dir = app.send_all(&token, RIP).await;
    assert!(rel_dir.starts_with("CD/"), "{rel_dir}");
    assert!(app.inbox_path(&rel_dir).join(SIDECAR_NAME).is_file());

    let (st, v) = app.status(&token, RIP).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(v["state"], "pending_approval", "{v}");
    assert_eq!(v["can_resend"], false);

    let queued: i64 = app
        .db
        .read(|c| {
            Ok(c.query_row(
                "SELECT COUNT(*) FROM jobs WHERE type = 'inbox' AND state = 'queued'",
                [],
                |r| r.get(0),
            )?)
        })
        .await
        .unwrap();
    assert_eq!(queued, 1, "公開の後に inbox ジョブを投入する");

    // 応答が失われた後の同じ公開の再送も同じ答え（Inbox に 2 件作らない）
    let (st, v) = app
        .agent_call(
            Some(&token),
            Method::POST,
            &format!("/api/agent/rips/{RIP}/publish"),
            Some(publish_body()),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(v["inbox"]["rel_dir"], rel_dir.as_str());
    assert_eq!(std::fs::read_dir(app.inbox_path("CD")).unwrap().count(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn other_device_cannot_touch_any_route() {
    require_flac!();
    let app = App::with_macrip(sha_verify()).await;
    let a = device(&app, "Mac A").await;
    let b = device(&app, "Mac B").await;

    // A: RIP は公開済み、RIP2 は受信中（01.flac の先頭 100 バイト）
    let rel_dir = app.send_all(&a, RIP).await;
    app.begin_rip(&a, RIP2, flacs()).await;
    let head = flacs()[0][..100].to_vec();
    let (st, _) = app.chunk(&a, RIP2, "01.flac", 0, head.clone()).await;
    assert_eq!(st, StatusCode::OK);

    let part = app.inbox_path(&format!(".spindle-macrip-{RIP2}/g1/01.flac.part"));
    let sidecar = app.inbox_path(&rel_dir).join(SIDECAR_NAME);
    let receipt1 = app.inbox_path(&format!(".spindle-macrip-{RIP}/rip.json"));
    let receipt2 = app.inbox_path(&format!(".spindle-macrip-{RIP2}/rip.json"));
    let before = (
        std::fs::read(&part).unwrap(),
        std::fs::read(&sidecar).unwrap(),
        std::fs::read(&receipt1).unwrap(),
        std::fs::read(&receipt2).unwrap(),
    );

    let forbidden = |st: StatusCode, v: &Value, what: &str| {
        assert_eq!(st, StatusCode::FORBIDDEN, "{what}: {v}");
        assert_eq!(v["error"], "rip_owner", "{what}: {v}");
    };
    let (st, v) = app
        .agent_call(
            Some(&b),
            Method::POST,
            "/api/agent/rips",
            Some(begin_body(RIP2, flacs())),
        )
        .await;
    forbidden(st, &v, "begin");
    let (st, v) = app
        .agent_call(
            Some(&b),
            Method::POST,
            "/api/agent/rips",
            Some(begin_body(RIP, flacs())),
        )
        .await;
    forbidden(st, &v, "公開済みの件の begin");
    let (st, v) = app.status(&b, RIP2).await;
    forbidden(st, &v, "GET");
    let (st, v) = app.status(&b, RIP).await;
    forbidden(st, &v, "公開済みの件の GET");
    let (st, v) = app
        .agent_call(
            Some(&b),
            Method::POST,
            "/api/agent/rips/status",
            Some(json!({ "rip_ids": [RIP3, RIP2] })),
        )
        .await;
    forbidden(st, &v, "一括の問い合わせ");
    for id in [RIP, RIP2] {
        let (st, v) = app
            .agent_call(
                Some(&b),
                Method::POST,
                &format!("/api/agent/rips/{id}/publish"),
                Some(publish_body()),
            )
            .await;
        forbidden(st, &v, "publish");
    }
    let (st, v) = app
        .chunk(&b, RIP2, "01.flac", 0, flacs()[0][..50].to_vec())
        .await;
    forbidden(st, &v, "チャンク");
    for id in [RIP, RIP2] {
        let (st, v) = app
            .agent_call(
                Some(&b),
                Method::PUT,
                &format!("/api/agent/rips/{id}/draft"),
                Some(draft_body()),
            )
            .await;
        forbidden(st, &v, "下書き");
    }

    let after = (
        std::fs::read(&part).unwrap(),
        std::fs::read(&sidecar).unwrap(),
        std::fs::read(&receipt1).unwrap(),
        std::fs::read(&receipt2).unwrap(),
    );
    assert_eq!(after.0, head, "受信中のファイルの大きさと中身は変わらない");
    assert!(before == after, "受信記録・サイドカーは変わらない");
    assert!(
        !app.inbox_path(&format!(".spindle-macrip-{RIP3}")).exists(),
        "一括の他の件にも書かない"
    );

    // A は自分の件を引ける
    let (st, v) = app
        .agent_call(
            Some(&a),
            Method::POST,
            "/api/agent/rips/status",
            Some(json!({ "rip_ids": [RIP, RIP2, RIP3] })),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    let states: Vec<&str> = v["rips"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["state"].as_str().unwrap())
        .collect();
    assert_eq!(states, ["pending_approval", "receiving", "unknown"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn offset_error_carries_received() {
    let app = App::with_macrip(sha_verify()).await;
    let token = device(&app, "Mac").await;
    let bytes = fake_bytes();
    app.begin_rip(&token, RIP, &bytes).await;
    let (st, v) = app
        .chunk(&token, RIP, "01.flac", 0, bytes[0][..100].to_vec())
        .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(v["received"], 100);
    let (st, v) = app
        .chunk(&token, RIP, "01.flac", 50, bytes[0][50..150].to_vec())
        .await;
    assert_eq!(st, StatusCode::CONFLICT, "{v}");
    assert_eq!(v["error"], "offset");
    assert_eq!(v["received"], 100);
    assert!(v["message"].is_string());

    // 古い世代・受信記録の無い rip_id へのチャンクは同じ 409 generation
    let (st, v) = app
        .put_bytes(
            &token,
            &format!("/api/agent/rips/{RIP}/g/2/files/01.flac?offset=0"),
            vec![1],
        )
        .await;
    assert_eq!(st, StatusCode::CONFLICT);
    assert_eq!(v["error"], "generation");
    let stale = v["message"].clone();
    let (st, v) = app.chunk(&token, RIP2, "01.flac", 0, vec![1]).await;
    assert_eq!(st, StatusCode::CONFLICT);
    assert_eq!(v["error"], "generation");
    assert_eq!(v["message"], stale);
}

#[tokio::test(flavor = "multi_thread")]
async fn verify_failure_shows_in_status() {
    let app = App::with_macrip(sha_verify()).await;
    let token = device(&app, "Mac").await;
    let bytes = fake_bytes();
    app.begin_rip(&token, RIP, &bytes).await;
    let mut broken = bytes[0].clone();
    broken[10] ^= 0xff;
    let (st, v) = app.chunk(&token, RIP, "01.flac", 0, broken).await;
    assert_eq!(st, StatusCode::OK, "照合の失敗は誤りの応答にしない: {v}");
    assert_eq!(v["complete"], true);
    app.idle().await;
    let (st, v) = app.status(&token, RIP).await;
    assert_eq!(st, StatusCode::OK);
    let f = &v["files"][0];
    assert!(f["verify"]["failed"]["reason"].is_string(), "{v}");
    assert_eq!(f["received"], 0, "0 から送り直せる");
    assert_eq!(v["files"][1]["verify"], "pending");

    // 揃っていない世代の公開は 409 not_complete
    let (st, v) = app
        .agent_call(
            Some(&token),
            Method::POST,
            &format!("/api/agent/rips/{RIP}/publish"),
            Some(publish_body()),
        )
        .await;
    assert_eq!(st, StatusCode::CONFLICT, "{v}");
    assert_eq!(v["error"], "not_complete");
}

#[tokio::test(flavor = "multi_thread")]
async fn last_chunk_returns_before_verification_finishes() {
    let gate = Gate::default();
    let app = App::with_macrip(gate.verify()).await;
    let token = device(&app, "Mac").await;
    let bytes = fake_bytes();
    app.begin_rip(&token, RIP, &bytes).await;
    let (st, v) = tokio::time::timeout(
        Duration::from_secs(10),
        app.chunk(&token, RIP, "01.flac", 0, bytes[0].clone()),
    )
    .await
    .expect("最後のチャンクが照合を待っている");
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(v["complete"], true);
    assert_eq!(v["verify"], "pending");

    // 照合が止まっている間の問い合わせもすぐ返り、まだ通っていない
    let (st, v) = tokio::time::timeout(Duration::from_secs(10), app.status(&token, RIP))
        .await
        .expect("問い合わせが照合を待っている");
    assert_eq!(st, StatusCode::OK);
    let verify = v["files"][0]["verify"].as_str().unwrap();
    assert!(matches!(verify, "pending" | "verifying"), "{v}");

    gate.open();
    app.idle().await;
    let (_, v) = app.status(&token, RIP).await;
    assert_eq!(v["files"][0]["verify"], "verified", "{v}");
}

#[tokio::test(flavor = "multi_thread")]
async fn status_batch_rejects_more_than_200() {
    let app = App::with_macrip(sha_verify()).await;
    let token = device(&app, "Mac").await;
    let ids: Vec<String> = (0..201u32).map(|i| format!("{i:032x}")).collect();
    let (st, v) = app
        .agent_call(
            Some(&token),
            Method::POST,
            "/api/agent/rips/status",
            Some(json!({ "rip_ids": ids })),
        )
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{v}");
    assert_eq!(v["error"], "bad_request");
    let (st, v) = app
        .agent_call(
            Some(&token),
            Method::POST,
            "/api/agent/rips/status",
            Some(json!({ "rip_ids": &ids[..200] })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(v["rips"].as_array().unwrap().len(), 200);
}

#[tokio::test(flavor = "multi_thread")]
async fn chunk_body_over_limit_is_413() {
    let app = App::with_macrip(sha_verify()).await;
    let token = device(&app, "Mac").await;
    app.begin_rip(&token, RIP, &fake_bytes()).await;
    let (st, v) = app
        .chunk(&token, RIP, "01.flac", 0, vec![0u8; (32 << 20) + 1])
        .await;
    assert_eq!(st, StatusCode::PAYLOAD_TOO_LARGE, "{v}");
    assert_eq!(v["error"], "too_large");
    // 本文の上限（40 MiB）を超えるものは読む前に 413
    let (st, v) = app
        .chunk(&token, RIP, "01.flac", 0, vec![0u8; (40 << 20) + 1])
        .await;
    assert_eq!(st, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(v["error"], "too_large", "本文の上限の 413 も JSON: {v}");
    assert!(v["message"].is_string());
    let part = app.inbox_path(&format!(".spindle-macrip-{RIP}/g1/01.flac.part"));
    assert!(std::fs::metadata(&part).map_or(0, |m| m.len()) == 0);
}

/// 取り出しの失敗（壊れた JSON・世代が数でない・offset が無い・不正な rip_id）も `{ error, message }` の 400
#[tokio::test(flavor = "multi_thread")]
async fn extractor_rejections_are_json() {
    let app = App::with_macrip(sha_verify()).await;
    let token = device(&app, "Mac").await;
    app.begin_rip(&token, RIP, &fake_bytes()).await;
    let bad = |st: StatusCode, v: &Value, what: &str| {
        assert_eq!(st, StatusCode::BAD_REQUEST, "{what}: {v}");
        assert_eq!(v["error"], "bad_request", "{what}: {v}");
        assert!(v["message"].is_string(), "{what}: {v}");
    };
    let broken = b"{not json".to_vec();
    for (method, uri) in [
        (Method::POST, "/api/agent/rips".to_string()),
        (Method::POST, "/api/agent/rips/status".to_string()),
        (Method::POST, format!("/api/agent/rips/{RIP}/publish")),
        (Method::PUT, format!("/api/agent/rips/{RIP}/draft")),
    ] {
        let (st, v) = app
            .send_raw(&token, method, &uri, "application/json", broken.clone())
            .await;
        bad(st, &v, &uri);
    }
    let (st, v) = app
        .put_bytes(
            &token,
            &format!("/api/agent/rips/{RIP}/g/x/files/01.flac?offset=0"),
            vec![1],
        )
        .await;
    bad(st, &v, "世代が数でない");
    let (st, v) = app
        .put_bytes(
            &token,
            &format!("/api/agent/rips/{RIP}/g/1/files/01.flac"),
            vec![1],
        )
        .await;
    bad(st, &v, "offset が無い");
    let (st, v) = app.status(&token, "not-a-rip-id").await;
    bad(st, &v, "不正な rip_id");
}

/// 公開の本文の上限（8 MiB）を超えたら JSON の 413 too_large
#[tokio::test(flavor = "multi_thread")]
async fn publish_body_over_limit_is_413() {
    let app = App::with_macrip(sha_verify()).await;
    let token = device(&app, "Mac").await;
    let mut body = publish_body();
    body["companions"]["log"] = Value::String("x".repeat((8 << 20) + 1));
    let (st, v) = app
        .agent_call(
            Some(&token),
            Method::POST,
            &format!("/api/agent/rips/{RIP}/publish"),
            Some(body),
        )
        .await;
    assert_eq!(st, StatusCode::PAYLOAD_TOO_LARGE, "{v}");
    assert_eq!(v["error"], "too_large");
    assert!(v["message"].is_string());
}

/// 照合係に積まれないまま Complete で残ったファイル（積んだ札が失われた）は、公開の not_complete の後の一巡で
/// 積み直され、照合を通る（問い合わせを挟まずに確かめる）
#[tokio::test(flavor = "multi_thread")]
async fn complete_file_is_resubmitted_after_publish_not_complete() {
    let app = App::with_macrip(sha_verify()).await;
    let token = device(&app, "Mac").await;
    let bytes = fake_bytes();
    app.begin_rip(&token, RIP, &bytes).await;
    // API を通さずに受け取る（札を照合係に渡さない）。要求は並ばないので別の鍵の表でよい
    let inbox = RootDir::open(app.inbox.as_ref().unwrap()).unwrap();
    let locks = MacRipLocks::default();
    let dev = read_receipt(&inbox, RIP).unwrap().unwrap().device_uuid;
    for (i, b) in bytes.iter().enumerate() {
        let (resp, ticket) = receive_chunk(
            &inbox,
            &locks,
            &dev,
            RIP,
            1,
            &format!("{:02}.flac", i + 1),
            0,
            b,
            NOW,
            &|_| false,
        )
        .unwrap();
        assert!(resp.complete && ticket.is_some());
    }
    app.idle().await;
    let states = || {
        read_receipt(&inbox, RIP)
            .unwrap()
            .unwrap()
            .latest()
            .unwrap()
            .files
            .iter()
            .map(|f| f.state.clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(
        states(),
        [FileState::Complete, FileState::Complete],
        "まだ誰も積んでいない"
    );

    let (st, v) = app
        .agent_call(
            Some(&token),
            Method::POST,
            &format!("/api/agent/rips/{RIP}/publish"),
            Some(publish_body()),
        )
        .await;
    assert_eq!(st, StatusCode::CONFLICT, "{v}");
    assert_eq!(v["error"], "not_complete");
    app.idle().await;
    assert_eq!(states(), [FileState::Verified, FileState::Verified]);
}

/// `PUT /api/agent/rips/{rip_id}/draft` の結果の写像（Task 7。規則そのものは tests/macrip_draft.rs）
#[tokio::test(flavor = "multi_thread")]
async fn draft_route_maps_outcomes() {
    require_flac!();
    let app = App::with_macrip(sha_verify()).await;
    let token = device(&app, "Mac").await;
    let put = |id: &str, body: Value| {
        let (app, token, uri) = (&app, token.clone(), format!("/api/agent/rips/{id}/draft"));
        async move {
            app.agent_call(Some(&token), Method::PUT, &uri, Some(body))
                .await
        }
    };
    let body = |base: u64, d: &DiscMetadata| json!({ "base_rev": base, "draft_sha256": draft_sha256(d), "draft": d });
    // 受信記録が無い・公開前は not_published
    let (st, v) = put(RIP, draft_body()).await;
    assert_eq!(st, StatusCode::CONFLICT, "{v}");
    assert_eq!(v["error"], "not_published");
    app.begin_rip(&token, RIP2, &fake_bytes()).await;
    let (st, v) = put(RIP2, draft_body()).await;
    assert_eq!(st, StatusCode::CONFLICT, "{v}");
    assert_eq!(v["error"], "not_published");

    app.send_all(&token, RIP).await;
    let mut d = draft();
    d.tracks[0].title = "新しい曲名".into();
    let (st, v) = put(RIP, body(1, &d)).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(v, json!({ "rev": 2 }));
    // 同じ内容の再送も 200
    let (st, v) = put(RIP, body(1, &d)).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(v, json!({ "rev": 2 }));
    // 古い版からの別の内容は 409 draft_conflict（今の版を本文に）
    let mut stale = d.clone();
    stale.album = "古い版から".into();
    let (st, v) = put(RIP, body(1, &stale)).await;
    assert_eq!(st, StatusCode::CONFLICT, "{v}");
    assert_eq!(v["error"], "draft_conflict");
    assert_eq!(v["rev"], 2);
    assert!(v["message"].is_string());
    // 検証が通らない下書きは 400
    let mut bad = d.clone();
    bad.tracks.pop();
    let (st, v) = put(RIP, body(2, &bad)).await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{v}");
    assert_eq!(v["error"], "bad_request");
    let (st, v) = app.status(&token, RIP).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(v["draft"]["rev"], 2, "{v}");
    assert_eq!(v["draft"]["sha256"], draft_sha256(&d));
    assert_eq!(v["draft"]["server_edited"], false);
}

/// 送った盤の公開先の名前（`draft()` と TOC から決まる）
const DIR: &str = "CD/アーティスト - アルバム [Pmj4hPdkGckCxpSFFMoexmR6r1s-]";

#[tokio::test(flavor = "multi_thread")]
async fn publish_avoids_name_of_remaining_placed_row() {
    require_flac!();
    let app = App::with_macrip(sha_verify()).await;
    let token = device(&app, "Mac").await;
    // 前の件（別の rip_id）は配置済み: ディレクトリは消え、行だけが 24 時間残っている
    let old = app
        .db
        .write(|c| {
            let id = dbinbox::insert_item(c, DIR, &canonical_key(DIR), NOW)?;
            dbinbox::set_state(c, id, dbinbox::ItemState::Placed, None, NOW)?;
            Ok(id)
        })
        .await
        .unwrap();
    assert!(!app.inbox_path(DIR).exists());

    // 同じ盤の名前の新しい rip は、行の残る名前を避けて ` (2)` に置かれ、承認待ちと答える
    let rel_dir = app.send_all(&token, RIP).await;
    assert_eq!(rel_dir, format!("{DIR} (2)"));
    assert!(!app.inbox_path(DIR).exists());
    let (st, v) = app.status(&token, RIP).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(v["state"], "pending_approval", "{v}");
    assert_eq!(v["inbox"]["rel_dir"], rel_dir.as_str());
    assert_eq!(v["inbox"]["item_id"], Value::Null, "走査の前は行が無い");

    // 走査の後も同じ件（新しい行）を答え、前の件の行は配置済みのまま
    let inbox = Arc::new(RootDir::open(app.inbox.as_ref().unwrap()).unwrap());
    spindle::import::inbox::scan_inbox(&app.db, &inbox, NOW + 10)
        .await
        .unwrap();
    let (st, v) = app.status(&token, RIP).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(v["state"], "pending_approval", "{v}");
    assert_eq!(v["inbox"]["rel_dir"], rel_dir.as_str());
    assert_eq!(v["inbox"]["item_state"], "pending");
    assert_ne!(v["inbox"]["item_id"], json!(old));
    let state = app
        .db
        .read(move |c| Ok(dbinbox::get(c, old)?.map(|i| i.state)))
        .await
        .unwrap();
    assert_eq!(state, Some(dbinbox::ItemState::Placed));
}

#[tokio::test(flavor = "multi_thread")]
async fn begin_without_receipt_is_refused_when_library_has_the_audio() {
    let app = App::with_macrip(sha_verify()).await;
    let token = device(&app, "Mac").await;
    // Library に盤の全トラックの PCM の MD5 が active で揃っている（受信記録は GC で消えた・無い）
    let m = manifest(RIP, &fake_bytes());
    let md5s: Vec<Vec<u8>> = m
        .files
        .iter()
        .map(|f| {
            (0..16)
                .map(|i| u8::from_str_radix(&f.pcm_md5[i * 2..i * 2 + 2], 16).unwrap())
                .collect()
        })
        .collect();
    let insert = |md5s: Vec<Vec<u8>>, missing: Option<i64>| {
        app.db.write(move |c| {
            c.execute("DELETE FROM tracks", [])?;
            for (n, md5) in md5s.iter().enumerate() {
                let rel = format!("A/B/{n:02}.flac");
                c.execute(
                    "INSERT INTO tracks (rel_path, rel_path_key, size, mtime_ns, ctime_ns, codec, lossless, seen_at, audio_md5, missing_since)
                     VALUES (?1, ?2, 1, 0, 0, 'flac', 1, ?3, ?4, ?5)",
                    rusqlite::params![rel, canonical_key(&rel), NOW, md5, missing.filter(|_| n == 0)],
                )?;
            }
            Ok(())
        })
    };
    insert(md5s.clone(), None).await.unwrap();

    let begin = |resend: bool| {
        let body = serde_json::to_value(BeginRequest {
            manifest: m.clone(),
            resend,
        })
        .unwrap();
        app.agent_call(Some(&token), Method::POST, "/api/agent/rips", Some(body))
    };
    for resend in [false, true] {
        let (st, v) = begin(resend).await;
        assert_eq!(st, StatusCode::CONFLICT, "resend={resend}: {v}");
        assert_eq!(v["error"], "already_placed", "{v}");
        // 一度も送っていない盤（サーバで取り込み済み）でも出るので、「前に送った件」とは言わない
        assert_eq!(
            v["message"], "同じ音声の盤がもう Library にあります（サーバで取り込み済みなど）",
            "{v}"
        );
        assert!(
            !app.inbox_path(&format!(".spindle-macrip-{RIP}")).exists(),
            "何も作らない"
        );
    }

    // 1 トラックが Library から消えて（論理削除）揃っていなければ受ける
    insert(md5s, Some(NOW)).await.unwrap();
    let (st, v) = begin(false).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(v["state"], "receiving", "{v}");
}
