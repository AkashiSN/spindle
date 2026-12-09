//! `POST /api/agent/library/audio`（計画 6 Task 1）: Mac の盤の PCM MD5 を Library の実ファイルで確かめる。
//! DB の行は走査のキャッシュなので、行があってもファイルが無い・違うなら `unconfirmed`、行が無ければ `absent`

#![cfg(target_os = "linux")]

mod agent_support;
use agent_support::*;

use std::path::Path;

use rusqlite::params;
use spindle::domain::relpath::canonical_key;
use spindle::media::fingerprint::flac_streaminfo_md5;
use spindle_cd::sendproto::LIBRARY_AUDIO_MAX;

const URI: &str = "/api/agent/library/audio";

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

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// `seed` で中身の変わる短い本物の FLAC を `path` に作り、その STREAMINFO の MD5 を返す
fn make_flac(path: &Path, seed: u32) -> [u8; 16] {
    let raw = path.with_extension("raw");
    let pcm: Vec<u8> = (0..44_100u32)
        .flat_map(|k| {
            let v = (((k * (seed + 1)) % 200) as i16 - 100) * 50;
            let b = v.to_le_bytes();
            [b[0], b[1], b[0], b[1]]
        })
        .collect();
    std::fs::write(&raw, pcm).unwrap();
    let st = std::process::Command::new("flac")
        .args([
            "--silent",
            "--force",
            "--force-raw-format",
            "--endian=little",
            "--sign=signed",
            "--channels=2",
            "--bps=16",
            "--sample-rate=44100",
            "-o",
        ])
        .arg(path)
        .arg("--")
        .arg(&raw)
        .status()
        .unwrap();
    assert!(st.success());
    std::fs::remove_file(&raw).unwrap();
    flac_streaminfo_md5(std::fs::File::open(path).unwrap())
        .unwrap()
        .unwrap()
}

/// Library の行（`audio_md5`・`rel_path`・`missing_since`）だけを入れる
async fn insert_row(app: &App, rel: &str, md5: [u8; 16], missing_since: Option<i64>) {
    let rel = rel.to_owned();
    app.db
        .write(move |c| {
            c.execute(
                "INSERT INTO tracks (rel_path, rel_path_key, size, mtime_ns, ctime_ns, codec, lossless, seen_at, audio_md5, missing_since)
                 VALUES (?1, ?2, 1, 0, 0, 'flac', 1, 0, ?3, ?4)",
                params![rel, canonical_key(&rel), md5.to_vec(), missing_since],
            )?;
            Ok(())
        })
        .await
        .unwrap();
}

async fn setup() -> (App, String) {
    let app = App::with_roots().await;
    let id = app.create_iphone("iPhone").await;
    let token = app.pair(id).await;
    (app, token)
}

async fn call(app: &App, token: &str, md5s: &[[u8; 16]]) -> (StatusCode, Value) {
    let list: Vec<String> = md5s.iter().map(|m| hex(m)).collect();
    app.agent_call(
        Some(token),
        Method::POST,
        URI,
        Some(json!({ "pcm_md5s": list })),
    )
    .await
}

/// Library に 2 本の FLAC を作って行も入れる。期待する MD5 を返す
async fn seed_two(app: &App) -> [[u8; 16]; 2] {
    let lib = app.roots.as_ref().unwrap().library.clone();
    std::fs::create_dir_all(lib.join("A/B")).unwrap();
    let m1 = make_flac(&lib.join("A/B/01.flac"), 1);
    let m2 = make_flac(&lib.join("A/B/02.flac"), 2);
    insert_row(app, "A/B/01.flac", m1, None).await;
    insert_row(app, "A/B/02.flac", m2, None).await;
    [m1, m2]
}

#[tokio::test]
async fn library_audio_requires_bearer() {
    let app = App::with_roots().await;
    let (st, _) = app
        .agent_call(
            None,
            Method::POST,
            URI,
            Some(json!({"pcm_md5s": ["00".repeat(16)]})),
        )
        .await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn verified_with_real_flac_in_library() {
    require_flac!();
    let (app, token) = setup().await;
    let md5s = seed_two(&app).await;
    let (st, v) = call(&app, &token, &md5s).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(v, json!({"audio": "verified"}));
}

#[tokio::test]
async fn unconfirmed_when_library_file_deleted_but_row_active() {
    require_flac!();
    let (app, token) = setup().await;
    let md5s = seed_two(&app).await;
    std::fs::remove_file(app.roots.as_ref().unwrap().library.join("A/B/02.flac")).unwrap();
    let (st, v) = call(&app, &token, &md5s).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(v, json!({"audio": "unconfirmed"}));
}

#[tokio::test]
async fn unconfirmed_when_file_streaminfo_differs_from_row() {
    require_flac!();
    let (app, token) = setup().await;
    let lib = app.roots.as_ref().unwrap().library.clone();
    std::fs::create_dir_all(lib.join("A")).unwrap();
    let real = make_flac(&lib.join("A/01.flac"), 1);
    // 行は別の MD5 を主張しているが、ファイルの STREAMINFO は real
    let claimed = [0xabu8; 16];
    assert_ne!(real, claimed);
    insert_row(&app, "A/01.flac", claimed, None).await;
    let (st, v) = call(&app, &token, &[claimed]).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(v, json!({"audio": "unconfirmed"}));
}

#[tokio::test]
async fn absent_when_row_missing_since_set() {
    require_flac!();
    let (app, token) = setup().await;
    let lib = app.roots.as_ref().unwrap().library.clone();
    std::fs::create_dir_all(lib.join("A")).unwrap();
    let m = make_flac(&lib.join("A/01.flac"), 1);
    insert_row(&app, "A/01.flac", m, Some(1_700_000_000)).await;
    let (st, v) = call(&app, &token, &[m]).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(v, json!({"audio": "absent"}));
}

#[tokio::test]
async fn absent_after_db_loss() {
    require_flac!();
    let (app, token) = setup().await;
    let lib = app.roots.as_ref().unwrap().library.clone();
    std::fs::create_dir_all(lib.join("A")).unwrap();
    // ファイルはあるが tracks が空
    let m = make_flac(&lib.join("A/01.flac"), 1);
    let (st, v) = call(&app, &token, &[m]).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(v, json!({"audio": "absent"}));
}

#[tokio::test]
async fn symlinked_library_file_is_not_followed() {
    require_flac!();
    let (app, token) = setup().await;
    let lib = app.roots.as_ref().unwrap().library.clone();
    std::fs::create_dir_all(lib.join("A")).unwrap();
    let outside = tempfile::tempdir().unwrap();
    let m = make_flac(&outside.path().join("x.flac"), 1);
    std::os::unix::fs::symlink(outside.path().join("x.flac"), lib.join("A/01.flac")).unwrap();
    insert_row(&app, "A/01.flac", m, None).await;
    let (st, v) = call(&app, &token, &[m]).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(v, json!({"audio": "unconfirmed"}));
}

#[tokio::test]
async fn duplicate_md5_in_request_is_unconfirmed() {
    require_flac!();
    let (app, token) = setup().await;
    let md5s = seed_two(&app).await;
    let (st, v) = call(&app, &token, &[md5s[0], md5s[0]]).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(v, json!({"audio": "unconfirmed"}));
}

#[tokio::test]
async fn bad_request_on_empty_or_over_max() {
    let (app, token) = setup().await;
    let (st, v) = call(&app, &token, &[]).await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{v}");
    assert_eq!(v["error"], "bad_request");
    let many: Vec<[u8; 16]> = (0..=LIBRARY_AUDIO_MAX as u8).map(|i| [i; 16]).collect();
    assert_eq!(many.len(), LIBRARY_AUDIO_MAX + 1);
    let (st, v) = call(&app, &token, &many).await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{v}");
    assert_eq!(v["error"], "bad_request");
    let (st, _) = app
        .agent_call(
            Some(&token),
            Method::POST,
            URI,
            Some(json!({"pcm_md5s": ["zz".repeat(16)]})),
        )
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn rip_settings_reports_trash_retention_days() {
    let app = App::with_config("[gc]\nretention_days = 3\n").await;
    let id = app.create_iphone("iPhone").await;
    let token = app.pair(id).await;
    let (st, v) = app
        .agent_call(Some(&token), Method::GET, "/api/agent/rip-settings", None)
        .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(v["trash_retention_days"], 3);
}
