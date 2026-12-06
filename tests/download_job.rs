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
    let p = serde_json::json!({"format":"wav","track_ids":[1,2],"label":"Alb — Art"});
    assert_eq!(
        dbjobs::subject_of(JobType::Download, &p, None, None, None).as_deref(),
        Some("Alb — Art · WAV · 2 曲")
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

// ---- ジョブ本体（本物のハンドラをワーカーで回す。ffmpeg が無ければ skip）

#[cfg(target_os = "linux")]
mod common;

#[cfg(target_os = "linux")]
mod job {
    use std::collections::HashSet;
    use std::io::Read as _;
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    use rusqlite::Connection;
    use tokio_util::sync::CancellationToken;

    use super::common;
    use spindle::db::Db;
    use spindle::domain::download::Format;
    use spindle::fsroot::RootDir;
    use spindle::import::scanner::{ScanKind, Scanner};
    use spindle::jobs::handlers::download::{
        dos_datetime, entry_options, new_download_job, DownloadHandler, DownloadPayload,
        DownloadStore, TestHook,
    };
    use spindle::jobs::{EnqueueResult, JobState, JobType, Jobs, NewJob, Registry};
    use spindle::media::artwork::ArtworkStore;
    use spindle::media::export::ExportEncoder;

    macro_rules! require_ffmpeg {
        () => {
            if common::ffmpeg().is_none() {
                eprintln!("ffmpeg が無いので skip");
                return;
            }
        };
    }

    const RETENTION: i64 = 24 * 3600;

    struct Env {
        dir: tempfile::TempDir,
        db_path: PathBuf,
        db: Arc<Db>,
        jobs: Arc<Jobs>,
        scanner: Arc<Scanner>,
        library: Arc<RootDir>,
        store: Arc<DownloadStore>,
        artwork: Arc<ArtworkStore>,
        shutdown: CancellationToken,
    }

    impl Env {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            for d in ["Library", "downloads", "thumbs"] {
                std::fs::create_dir(dir.path().join(d)).unwrap();
            }
            let db_path = dir.path().join("spindle.db");
            let db = Arc::new(Db::open(&db_path).unwrap());
            let library = Arc::new(RootDir::open(&dir.path().join("Library")).unwrap());
            let jobs = Jobs::new(db.clone());
            let artwork = Arc::new(ArtworkStore::new(dir.path().join("thumbs")));
            let scanner = Arc::new(
                Scanner::new(db.clone(), library.clone(), 2).with_artwork(artwork.clone()),
            );
            let store = Arc::new(DownloadStore::new(dir.path().join("downloads")));
            Self {
                dir,
                db_path,
                db,
                jobs,
                scanner,
                library,
                store,
                artwork,
                shutdown: CancellationToken::new(),
            }
        }

        fn handler(&self) -> DownloadHandler {
            DownloadHandler::new(
                self.library.clone(),
                self.store.clone(),
                ExportEncoder::new("ffmpeg"),
                self.artwork.clone(),
                self.db.clone(),
                RETENTION,
            )
        }

        fn start_with(&self, handler: DownloadHandler) {
            let mut reg = Registry::new();
            reg.register(JobType::Download, Arc::new(handler));
            self.jobs.start(reg, self.shutdown.clone());
        }

        fn start(&self) {
            self.start_with(self.handler());
        }

        fn lib(&self) -> PathBuf {
            self.dir.path().join("Library")
        }

        fn downloads(&self) -> PathBuf {
            self.dir.path().join("downloads")
        }

        fn add(&self, rel: &str, seed: u32) -> PathBuf {
            let p = self.lib().join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            let ext = rel.rsplit_once('.').unwrap().1;
            let name = p.file_name().unwrap().to_str().unwrap().to_owned();
            let made = common::make_audio(p.parent().unwrap(), &name, ext, seed).unwrap();
            common::set_basic_tags(&made, "t", "Artist", "Album", "AlbumArtist", 1, 1);
            made
        }

        async fn scan(&self) {
            self.scanner
                .run(
                    ScanKind::Incremental,
                    Arc::new(|_, _, _| {}),
                    CancellationToken::new(),
                )
                .await
                .unwrap();
        }

        fn conn(&self) -> Connection {
            Connection::open(&self.db_path).unwrap()
        }

        fn track_id(&self, rel: &str) -> i64 {
            self.conn()
                .query_row("SELECT id FROM tracks WHERE rel_path = ?1", [rel], |r| {
                    r.get(0)
                })
                .unwrap()
        }

        async fn enqueue(&self, job: NewJob) -> i64 {
            match self.jobs.enqueue(job).await.unwrap() {
                EnqueueResult::Inserted(j) | EnqueueResult::Duplicate(j) => j,
            }
        }

        async fn download(&self, ids: Vec<i64>, format: Format, bitrate: Option<u32>) -> i64 {
            self.download_cover(ids, format, bitrate, false).await
        }

        async fn download_cover(
            &self,
            ids: Vec<i64>,
            format: Format,
            bitrate: Option<u32>,
            cover: bool,
        ) -> i64 {
            self.enqueue(new_download_job(&DownloadPayload {
                track_ids: ids,
                format,
                bitrate,
                label: None,
                cover,
            }))
            .await
        }

        /// アルバムのフォルダに cover.png（1200×1200。ffmpeg で生成）を置く
        fn add_cover(&self, dir: &str) {
            let p = self.lib().join(dir).join("cover.png");
            let st = std::process::Command::new("ffmpeg")
                .args(["-hide_banner", "-loglevel", "error", "-y", "-f", "lavfi"])
                .args(["-i", "color=c=red:s=1200x1200", "-frames:v", "1"])
                .arg(&p)
                .status()
                .unwrap();
            assert!(st.success());
        }

        async fn wait_job(&self, id: i64) -> JobState {
            let deadline = std::time::Instant::now() + Duration::from_secs(120);
            while std::time::Instant::now() < deadline {
                let s: String = self
                    .conn()
                    .query_row("SELECT state FROM jobs WHERE id = ?1", [id], |r| r.get(0))
                    .unwrap();
                let st: JobState = s.parse().unwrap();
                if st.is_terminal() {
                    return st;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            panic!("job {id} が終端にならない");
        }

        fn col(&self, id: i64, col: &str) -> Option<String> {
            self.conn()
                .query_row(
                    &format!("SELECT {col} FROM jobs WHERE id = ?1"),
                    [id],
                    |r| r.get(0),
                )
                .unwrap()
        }

        /// zip のエントリ名と中身（すべて Stored であること）
        fn entries(&self, job: i64) -> Vec<(String, Vec<u8>)> {
            let f = std::fs::File::open(self.store.zip_path(job)).unwrap();
            let mut z = zip::ZipArchive::new(f).unwrap();
            let mut out = Vec::new();
            for i in 0..z.len() {
                let mut e = z.by_index(i).unwrap();
                assert_eq!(e.compression(), zip::CompressionMethod::Stored);
                let mut buf = Vec::new();
                e.read_to_end(&mut buf).unwrap();
                out.push((e.name().unwrap().into_owned(), buf));
            }
            out
        }

        fn download_files(&self) -> Vec<String> {
            list_dir(&self.downloads())
        }
    }

    impl Drop for Env {
        fn drop(&mut self) {
            self.shutdown.cancel();
        }
    }

    fn list_dir(dir: &Path) -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        v.sort();
        v
    }

    fn set_mtime(p: &Path, t: SystemTime) {
        let f = std::fs::File::options().write(true).open(p).unwrap();
        f.set_modified(t).unwrap();
    }

    #[tokio::test]
    async fn builds_zip_with_copy_and_transcode() {
        require_ffmpeg!();
        let env = Env::new();
        let flac = env.add("A/01 one.flac", 1);
        env.add("B/02 two.opus", 2);
        env.scan().await;
        env.start();
        let ids = vec![env.track_id("A/01 one.flac"), env.track_id("B/02 two.opus")];

        let job = env.download(ids.clone(), Format::Mp3, Some(320)).await;
        assert_eq!(
            env.wait_job(job).await,
            JobState::Done,
            "{:?}",
            env.col(job, "last_error")
        );
        let names: Vec<String> = env.entries(job).into_iter().map(|(n, _)| n).collect();
        assert_eq!(names, vec!["01 one.mp3", "02 two.mp3"]);
        let note = env.col(job, "note").unwrap();
        assert!(note.starts_with("MP3 320k · 2 曲 · "), "{note}");

        let job2 = env.download(ids, Format::Flac, None).await;
        assert_eq!(
            env.wait_job(job2).await,
            JobState::Done,
            "{:?}",
            env.col(job2, "last_error")
        );
        let entries = env.entries(job2);
        assert_eq!(entries[0].0, "01 one.flac");
        assert_eq!(
            entries[0].1,
            std::fs::read(&flac).unwrap(),
            "同じ形式はバイト一致"
        );
        assert_eq!(entries[1].0, "02 two.flac");
        assert_eq!(&entries[1].1[..4], b"fLaC");
        assert!(env.col(job2, "note").unwrap().starts_with("FLAC · 2 曲 · "));
        // 置き場には完成した zip だけ
        assert_eq!(
            env.download_files(),
            vec![format!("{job}.zip"), format!("{job2}.zip")]
        );
    }

    /// zip の 1 エントリの埋め込み画像（拡張子 `ext` として読む）
    fn pictures_of(env: &Env, bytes: &[u8], ext: &str) -> Vec<lofty::picture::Picture> {
        let p = env.dir.path().join(format!("entry.{ext}"));
        std::fs::write(&p, bytes).unwrap();
        let (_, pics) = spindle::domain::tags::read_audio_file_with_pictures(
            std::fs::File::open(&p).unwrap(),
            Some(ext),
        )
        .unwrap();
        pics
    }

    #[tokio::test]
    async fn embeds_resized_cover_into_transcoded_tracks_only() {
        require_ffmpeg!();
        let env = Env::new();
        let flac = env.add("A/01.flac", 1);
        let opus = env.add("A/02.opus", 2);
        env.add_cover("A");
        env.scan().await;
        env.start();
        let ids = vec![env.track_id("A/01.flac"), env.track_id("A/02.opus")];

        for format in [Format::Opus, Format::Mp3, Format::Aac, Format::Flac] {
            let job = env.download_cover(ids.clone(), format, None, true).await;
            assert_eq!(
                env.wait_job(job).await,
                JobState::Done,
                "{:?}",
                env.col(job, "last_error")
            );
            let ext = format.ext();
            for (name, bytes) in env.entries(job) {
                // そのまま入れる曲は原本のバイト列のまま
                let copied = match (format, name.as_str()) {
                    (Format::Opus, "02.opus") => Some(&opus),
                    (Format::Flac, "01.flac") => Some(&flac),
                    _ => None,
                };
                if let Some(orig) = copied {
                    assert_eq!(bytes, std::fs::read(orig).unwrap());
                    continue;
                }
                let pics = pictures_of(&env, &bytes, ext);
                assert_eq!(pics.len(), 1, "{format:?} {name}");
                let info = spindle::media::artwork::sniff(pics[0].data()).unwrap();
                assert_eq!(info.mime, "image/jpeg", "{format:?} {name}");
                // 1200×1200 を長辺 768 に縮めた
                assert_eq!((info.width, info.height), (768, 768), "{format:?} {name}");
            }
        }

        // 入れない指定・WAV は画像なし
        let job = env
            .download_cover(ids.clone(), Format::Mp3, None, false)
            .await;
        assert_eq!(env.wait_job(job).await, JobState::Done);
        for (name, bytes) in env.entries(job) {
            assert!(pictures_of(&env, &bytes, "mp3").is_empty(), "{name}");
        }
        let job = env.download_cover(ids, Format::Wav, None, true).await;
        assert_eq!(env.wait_job(job).await, JobState::Done);
        for (name, bytes) in env.entries(job) {
            assert!(pictures_of(&env, &bytes, "wav").is_empty(), "{name}");
        }
    }

    #[tokio::test]
    async fn cover_without_artwork_still_builds() {
        require_ffmpeg!();
        let env = Env::new();
        env.add("A/01.flac", 1);
        env.scan().await;
        env.start();
        let id = env.track_id("A/01.flac");
        let job = env.download_cover(vec![id], Format::Mp3, None, true).await;
        assert_eq!(
            env.wait_job(job).await,
            JobState::Done,
            "{:?}",
            env.col(job, "last_error")
        );
        let entries = env.entries(job);
        assert_eq!(entries.len(), 1);
        assert!(pictures_of(&env, &entries[0].1, "mp3").is_empty());
    }

    #[test]
    fn payload_without_cover_defaults_to_no_cover() {
        let p: DownloadPayload =
            serde_json::from_value(serde_json::json!({"track_ids": [1], "format": "mp3"})).unwrap();
        assert!(!p.cover);
    }

    #[tokio::test]
    async fn skips_changed_and_missing_tracks() {
        require_ffmpeg!();
        let env = Env::new();
        env.add("A/01.flac", 1);
        let changed = env.add("A/02.flac", 2);
        env.add("A/03.flac", 3);
        env.scan().await;
        let ids = vec![
            env.track_id("A/01.flac"),
            env.track_id("A/02.flac"),
            env.track_id("A/03.flac"),
        ];
        env.conn()
            .execute(
                "UPDATE tracks SET missing_since = 1 WHERE id = ?1",
                [ids[0]],
            )
            .unwrap();
        set_mtime(
            &changed,
            SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000),
        );
        env.start();
        let job = env.download(ids, Format::Flac, None).await;
        assert_eq!(
            env.wait_job(job).await,
            JobState::Done,
            "{:?}",
            env.col(job, "last_error")
        );
        let names: Vec<String> = env.entries(job).into_iter().map(|(n, _)| n).collect();
        assert_eq!(names, vec!["03.flac"]);
        let note = env.col(job, "note").unwrap();
        let lines: Vec<&str> = note.lines().collect();
        assert!(lines[0].starts_with("FLAC · 1 曲 · "), "{note}");
        assert_eq!(lines[1], "飛ばした: A/01.flac（見つからない）");
        assert_eq!(lines[2], "飛ばした: A/02.flac（ファイルが変わっていた）");
    }

    /// ファイルの今の stat を行に写す（中身を壊しても照合は通る状態にする）
    fn sync_stat(env: &Env, id: i64, p: &Path) {
        use std::os::unix::fs::MetadataExt as _;
        let md = std::fs::metadata(p).unwrap();
        env.conn()
            .execute(
                "UPDATE tracks SET inode = ?2, size = ?3, mtime_ns = ?4, ctime_ns = ?5 WHERE id = ?1",
                rusqlite::params![
                    id,
                    md.ino() as i64,
                    md.size() as i64,
                    md.mtime() * 1_000_000_000 + md.mtime_nsec(),
                    md.ctime() * 1_000_000_000 + md.ctime_nsec(),
                ],
            )
            .unwrap();
    }

    #[tokio::test]
    async fn skips_track_that_fails_to_convert() {
        require_ffmpeg!();
        let env = Env::new();
        env.add("A/01.flac", 1);
        let broken = env.add("A/02.flac", 2);
        env.add("A/03.flac", 3);
        env.scan().await;
        let ids = vec![
            env.track_id("A/01.flac"),
            env.track_id("A/02.flac"),
            env.track_id("A/03.flac"),
        ];
        // 同じ inode のまま中身を壊し、行の stat を合わせる（照合は通り、ffmpeg が失敗する）
        std::fs::write(&broken, b"not audio at all").unwrap();
        sync_stat(&env, ids[1], &broken);
        env.start();
        let job = env.download(ids, Format::Mp3, None).await;
        assert_eq!(
            env.wait_job(job).await,
            JobState::Done,
            "{:?}",
            env.col(job, "last_error")
        );
        let names: Vec<String> = env.entries(job).into_iter().map(|(n, _)| n).collect();
        assert_eq!(names, vec!["01.mp3", "03.mp3"]);
        let note = env.col(job, "note").unwrap();
        let lines: Vec<&str> = note.lines().collect();
        assert!(lines[0].starts_with("MP3 320k · 2 曲 · "), "{note}");
        assert_eq!(lines[1], "飛ばした: A/02.flac（変換に失敗した）");
        assert_eq!(lines.len(), 2, "{note}");
        // 中間ファイルは残らない
        assert_eq!(env.download_files(), vec![format!("{job}.zip")]);
    }

    #[tokio::test]
    async fn fails_when_ffmpeg_cannot_start() {
        require_ffmpeg!();
        let env = Env::new();
        env.add("A/01.flac", 1);
        env.scan().await;
        let id = env.track_id("A/01.flac");
        // 変換が要る曲で ffmpeg を起動できないのは曲ではなく環境の失敗なので、ジョブを失敗させる
        env.start_with(DownloadHandler::new(
            env.library.clone(),
            env.store.clone(),
            ExportEncoder::new(env.dir.path().join("no-such-ffmpeg")),
            env.artwork.clone(),
            env.db.clone(),
            RETENTION,
        ));
        let job = env.download(vec![id], Format::Mp3, None).await;
        assert_eq!(env.wait_job(job).await, JobState::Failed);
        let err = env.col(job, "last_error").unwrap();
        assert!(err.contains("を起動できない"), "{err}");
        // .zip も .part も中間ファイルも残らない
        assert!(
            env.download_files().is_empty(),
            "{:?}",
            env.download_files()
        );
    }

    #[tokio::test]
    async fn expiry_sweep_failure_does_not_fail_job() {
        use std::os::unix::fs::PermissionsExt as _;
        require_ffmpeg!();
        if rustix::process::geteuid().is_root() {
            eprintln!("root では権限で一覧を止められないので skip");
            return;
        }
        let env = Env::new();
        env.add("A/01.flac", 1);
        env.scan().await;
        let id = env.track_id("A/01.flac");
        // 置き場を一覧できない（書き込みはできる）。期限切れの掃除は失敗するが、ジョブは続ける
        let set_mode = |m: u32| {
            std::fs::set_permissions(env.downloads(), std::fs::Permissions::from_mode(m)).unwrap()
        };
        set_mode(0o300);
        env.start();
        let job = env.download(vec![id], Format::Flac, None).await;
        let state = env.wait_job(job).await;
        set_mode(0o700);
        assert_eq!(state, JobState::Done, "{:?}", env.col(job, "last_error"));
        assert_eq!(env.download_files(), vec![format!("{job}.zip")]);
    }

    #[tokio::test]
    async fn notes_deleted_rows_and_unknown_codec() {
        require_ffmpeg!();
        let env = Env::new();
        env.add("A/01.flac", 1);
        env.add("A/02.flac", 2);
        env.scan().await;
        let (a, b) = (env.track_id("A/01.flac"), env.track_id("A/02.flac"));
        // codec の CHECK 制約を外して、読めない形式名を入れる
        let conn = env.conn();
        conn.execute_batch("PRAGMA ignore_check_constraints = ON")
            .unwrap();
        conn.execute("UPDATE tracks SET codec = 'xyz' WHERE id = ?1", [b])
            .unwrap();
        drop(conn);
        env.start();
        let job = env.download(vec![a, 9999, b], Format::Flac, None).await;
        assert_eq!(
            env.wait_job(job).await,
            JobState::Done,
            "{:?}",
            env.col(job, "last_error")
        );
        let names: Vec<String> = env.entries(job).into_iter().map(|(n, _)| n).collect();
        assert_eq!(names, vec!["01.flac"]);
        let note = env.col(job, "note").unwrap();
        let lines: Vec<&str> = note.lines().collect();
        assert!(lines[0].starts_with("FLAC · 1 曲 · "), "{note}");
        assert_eq!(lines[1], "飛ばした: track 9999（見つからない）");
        assert_eq!(lines[2], "飛ばした: A/02.flac（形式が分からない）");
        // 行の無い曲も総数に数える
        let (done, total): (i64, i64) = env
            .conn()
            .query_row("SELECT done, total FROM jobs WHERE id = ?1", [job], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap();
        assert_eq!((done, total), (3, 3));
    }

    #[tokio::test]
    async fn all_skipped_still_done_with_empty_zip() {
        require_ffmpeg!();
        let env = Env::new();
        env.add("A/01.flac", 1);
        env.scan().await;
        let id = env.track_id("A/01.flac");
        env.conn()
            .execute("UPDATE tracks SET missing_since = 1 WHERE id = ?1", [id])
            .unwrap();
        env.start();
        let job = env.download(vec![id, 9999], Format::Flac, None).await;
        assert_eq!(
            env.wait_job(job).await,
            JobState::Done,
            "{:?}",
            env.col(job, "last_error")
        );
        assert!(env.entries(job).is_empty());
        let note = env.col(job, "note").unwrap();
        let lines: Vec<&str> = note.lines().collect();
        assert!(lines[0].starts_with("FLAC · 0 曲 · "), "{note}");
        assert!(
            lines.contains(&"飛ばした: A/01.flac（見つからない）"),
            "{note}"
        );
        assert!(
            lines.contains(&"飛ばした: track 9999（見つからない）"),
            "{note}"
        );
    }

    #[test]
    fn zip_entries_use_large_file() {
        // 拡張タイムスタンプを持たない日時（u32 に収まらない負の値）で比べる
        let expected = zip::write::FullFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored)
            .large_file(true);
        assert_eq!(entry_options(-1), expected);
        assert_ne!(
            entry_options(-1),
            expected.clone().large_file(false),
            "large_file を比較できている"
        );
        assert_ne!(
            entry_options(-1),
            expected.compression_method(zip::CompressionMethod::Deflated),
            "圧縮方式を比較できている"
        );
    }

    #[test]
    fn dos_datetime_applies_offset() {
        // 1700000000 = 2023-11-14 22:13:20 UTC
        let dt = dos_datetime(1_700_000_000, 9 * 3600).unwrap();
        assert_eq!(
            (
                dt.year(),
                dt.month(),
                dt.day(),
                dt.hour(),
                dt.minute(),
                dt.second()
            ),
            (2023, 11, 15, 7, 13, 20)
        );
        let dt = dos_datetime(1_700_000_000, 0).unwrap();
        assert_eq!((dt.day(), dt.hour()), (14, 22));
        // 1980 年より前は表せない
        assert!(dos_datetime(0, 0).is_none());
    }

    /// zip のエントリの更新日時（拡張タイムスタンプの UNIX 秒と DOS 時刻）
    fn entry_times(env: &Env, job: i64) -> Vec<(Option<u32>, Option<zip::DateTime>)> {
        let f = std::fs::File::open(env.store.zip_path(job)).unwrap();
        let mut z = zip::ZipArchive::new(f).unwrap();
        (0..z.len())
            .map(|i| {
                let e = z.by_index(i).unwrap();
                let ut = e.extra_data_fields().find_map(|x| match x {
                    zip::extra_fields::ExtraField::ExtendedTimestamp(t) => t.mod_time(),
                    _ => None,
                });
                (ut, e.last_modified())
            })
            .collect()
    }

    #[tokio::test]
    async fn zip_entries_carry_source_mtime() {
        require_ffmpeg!();
        let env = Env::new();
        let a = env.add("A/01 one.flac", 1);
        let b = env.add("B/02 two.opus", 2);
        let ta: u32 = 1_700_000_000;
        let tb: u32 = 1_600_000_000;
        set_mtime(&a, UNIX_EPOCH + Duration::from_secs(ta.into()));
        set_mtime(&b, UNIX_EPOCH + Duration::from_secs(tb.into()));
        env.scan().await;
        env.start();
        let ids = vec![env.track_id("A/01 one.flac"), env.track_id("B/02 two.opus")];
        // FLAC: 1 曲目はそのまま、2 曲目は変換。どちらも原本の日時
        let job = env.download(ids, Format::Flac, None).await;
        assert_eq!(env.wait_job(job).await, JobState::Done);
        let times = entry_times(&env, job);
        assert_eq!(times.len(), 2);
        for ((ut, dos), t) in times.into_iter().zip([ta, tb]) {
            assert_eq!(ut, Some(t));
            let dos = dos.unwrap();
            assert_ne!(dos.year(), 1980, "既定の日時のまま");
            // DOS 時刻はローカル時刻。時差は ±14 時間以内
            let utc = i64::from(t);
            let near = (-14..=14).any(|h| {
                dos_datetime(utc, h * 3600).is_some_and(|d| {
                    (d.year(), d.month(), d.day(), d.hour(), d.minute())
                        == (dos.year(), dos.month(), dos.day(), dos.hour(), dos.minute())
                })
            });
            assert!(near, "{dos:?}");
        }
    }

    #[tokio::test]
    async fn start_removes_stale_files_of_reused_id() {
        require_ffmpeg!();
        let env = Env::new();
        env.add("A/01 one.flac", 1);
        env.scan().await;
        let ids = vec![env.track_id("A/01 one.flac")];
        // ワーカーを動かす前に投入し、前に同じ id だったジョブの残りを置く
        let job = env.download(ids, Format::Flac, None).await;
        std::fs::create_dir_all(env.downloads()).unwrap();
        std::fs::write(env.store.zip_path(job), b"old").unwrap();
        env.store.mark_received(job).unwrap();
        env.start();
        assert_eq!(env.wait_job(job).await, JobState::Done);
        assert!(!env.store.is_received(job), "古い印を引き継がない");
        assert_eq!(env.entries(job).len(), 1);
    }

    #[tokio::test]
    async fn cancel_removes_part() {
        require_ffmpeg!();
        let env = Env::new();
        env.add("A/01.flac", 1);
        env.add("A/02.flac", 2);
        env.scan().await;
        let ids = vec![env.track_id("A/01.flac"), env.track_id("A/02.flac")];
        // 1 曲目の変換が済んだところで取り消す。その時点の置き場の中身を控える
        let seen: Arc<Mutex<Vec<String>>> = Arc::default();
        let hook: TestHook = {
            let (jobs, seen, dir) = (env.jobs.clone(), seen.clone(), env.downloads());
            Arc::new(move |point, job_id| {
                let (jobs, seen, dir) = (jobs.clone(), seen.clone(), dir.clone());
                Box::pin(async move {
                    if point != "encoded" {
                        return;
                    }
                    *seen.lock().unwrap() = list_dir(&dir);
                    jobs.cancel(job_id).await.unwrap();
                })
            })
        };
        env.start_with(env.handler().with_test_hook(hook));
        let job = env.download(ids, Format::Mp3, None).await;
        assert_eq!(env.wait_job(job).await, JobState::Cancelled);
        let seen = seen.lock().unwrap().clone();
        assert_eq!(seen.len(), 2, "{seen:?}");
        assert_eq!(seen[0], format!("{job}.zip.part"));
        assert!(
            seen[1].starts_with("spindle-download-") && seen[1].ends_with(".mp3"),
            "{seen:?}"
        );
        assert!(
            env.download_files().is_empty(),
            "{:?}",
            env.download_files()
        );
    }

    #[tokio::test]
    async fn start_removes_expired_zips() {
        require_ffmpeg!();
        let env = Env::new();
        env.add("A/01.flac", 1);
        env.scan().await;
        let id = env.track_id("A/01.flac");
        // 待ちのまま残るジョブ（期限切れの zip があっても消さない）
        let waiting = env
            .enqueue(
                new_download_job(&DownloadPayload {
                    track_ids: vec![id],
                    format: Format::Flac,
                    bitrate: None,
                    label: None,
                    cover: false,
                })
                .run_after(i64::MAX / 2),
            )
            .await;
        let old = SystemTime::now() - Duration::from_secs(RETENTION as u64 + 3600);
        let waiting_zip = format!("{waiting}.zip");
        for (name, t) in [
            ("900.zip", old),
            ("901.zip", SystemTime::now()),
            (waiting_zip.as_str(), old),
        ] {
            let p = env.downloads().join(name);
            std::fs::write(&p, b"x").unwrap();
            set_mtime(&p, t);
        }
        env.start();
        let job = env.download(vec![id], Format::Flac, None).await;
        assert_eq!(env.wait_job(job).await, JobState::Done);
        let files: HashSet<String> = env.download_files().into_iter().collect();
        assert!(!files.contains("900.zip"), "{files:?}");
        assert!(files.contains("901.zip"), "{files:?}");
        assert!(files.contains(&waiting_zip), "{files:?}");
        assert!(files.contains(&format!("{job}.zip")), "{files:?}");
    }

    #[test]
    fn sweep_dir_removes_leftovers() {
        let dir = tempfile::tempdir().unwrap();
        for name in [
            "3.zip.part",
            "spindle-download-0123456789abcdef.mp3",
            "4.zip",
            "other.txt",
        ] {
            std::fs::write(dir.path().join(name), b"x").unwrap();
        }
        let store = DownloadStore::new(dir.path().to_path_buf());
        assert_eq!(store.sweep_dir().unwrap(), 2);
        assert_eq!(list_dir(dir.path()), vec!["4.zip", "other.txt"]);
        assert_eq!(store.zip_path(4), dir.path().join("4.zip"));
        assert_eq!(store.part_path(4), dir.path().join("4.zip.part"));
    }

    #[test]
    fn remove_expired_counts_and_keeps_live() {
        let dir = tempfile::tempdir().unwrap();
        let store = DownloadStore::new(dir.path().to_path_buf());
        let now = SystemTime::now();
        let old = now - Duration::from_secs(7200);
        for (name, t) in [
            ("1.zip", old),
            ("2.zip", old),
            ("3.zip", now),
            ("x.zip", old),
        ] {
            let p = dir.path().join(name);
            std::fs::write(&p, b"abcd").unwrap();
            set_mtime(&p, t);
        }
        let cutoff = now
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64
            - 3600;
        let live: HashSet<i64> = [2].into_iter().collect();
        assert_eq!(store.remove_expired(cutoff, &live).unwrap(), (1, 4));
        assert_eq!(list_dir(dir.path()), vec!["2.zip", "3.zip", "x.zip"]);
    }

    #[tokio::test]
    async fn fails_when_space_short() {
        require_ffmpeg!();
        let env = Env::new();
        env.add("A/01.flac", 1);
        env.scan().await;
        let id = env.track_id("A/01.flac");
        env.start_with(env.handler().with_free_bytes(Arc::new(|_| Ok(0))));
        let job = env.download(vec![id], Format::Wav, None).await;
        assert_eq!(env.wait_job(job).await, JobState::Failed);
        let err = env.col(job, "last_error").unwrap();
        assert!(err.contains("空き容量が足りません"), "{err}");
        assert!(env.download_files().is_empty());
    }

    #[test]
    fn new_job_has_unique_key_and_single_attempt() {
        let p = DownloadPayload {
            track_ids: vec![1, 2],
            format: Format::Opus,
            bitrate: Some(160),
            label: None,
            cover: false,
        };
        let conn = spindle::db::open_memory_connection().unwrap();
        let a = spindle::db::jobs::enqueue(&conn, &new_download_job(&p), 1)
            .unwrap()
            .id();
        let b = spindle::db::jobs::enqueue(&conn, &new_download_job(&p), 1)
            .unwrap()
            .id();
        assert_ne!(a, b, "同じ選択でも 2 つできる");
        let (key, max, payload): (String, i64, String) = conn
            .query_row(
                "SELECT dedup_key, max_attempts, payload FROM jobs WHERE id = ?1",
                [a],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        let hex = key.strip_prefix("download:").unwrap();
        assert_eq!(hex.len(), 32);
        assert!(hex.chars().all(|c| c.is_ascii_hexdigit()));
        assert_eq!(max, 1);
        let v: serde_json::Value = serde_json::from_str(&payload).unwrap();
        assert_eq!(v["format"], "opus");
        assert_eq!(v["bitrate"], 160);
        assert_eq!(v["track_ids"], serde_json::json!([1, 2]));
    }
}
