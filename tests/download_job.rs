//! ジョブ種別 `download`（マイグレーション 0007）と対象の表示

use spindle::db::jobs::{self as dbjobs, JobType, NewJob};
use spindle::db::open_memory_connection;

#[test]
fn download_job_type_roundtrips() {
    assert_eq!(JobType::Download.as_str(), "download");
    assert_eq!("download".parse::<JobType>().unwrap(), JobType::Download);
    assert!(JobType::Download.cpu_bound());
    assert_eq!(JobType::Download.concurrency(8), 1);
    assert!(JobType::ALL.contains(&JobType::Download));

    let conn = open_memory_connection().unwrap();
    let payload = serde_json::json!({"format":"mp3","bitrate":320,"track_ids":[1,2]});
    let id = dbjobs::enqueue(
        &conn,
        &NewJob::new(JobType::Download, payload),
        1_700_000_000,
    )
    .unwrap()
    .id();
    assert_eq!(
        dbjobs::get(&conn, id).unwrap().unwrap().job_type,
        JobType::Download
    );
}

#[test]
fn subject_of_download() {
    let p = serde_json::json!({"format":"mp3","bitrate":320,"track_ids":[1,2,3]});
    assert_eq!(
        dbjobs::subject_of(JobType::Download, &p, None, None, None).as_deref(),
        Some("MP3 320k · 3 曲")
    );
    let p = serde_json::json!({"format":"flac","track_ids":[1]});
    assert_eq!(
        dbjobs::subject_of(JobType::Download, &p, None, None, None).as_deref(),
        Some("FLAC · 1 曲")
    );
    let p = serde_json::json!({"format":"bogus","track_ids":[1]});
    assert_eq!(
        dbjobs::subject_of(JobType::Download, &p, None, None, None),
        None
    );
    let p = serde_json::json!({});
    assert_eq!(
        dbjobs::subject_of(JobType::Download, &p, None, None, None),
        None
    );
}
