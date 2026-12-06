//! ダウンロード機能の DB 読み出し（対象行と、画面に出すジョブ一覧）。

use std::collections::HashSet;

use rusqlite::{params, Connection};

use super::jobs::{job_from_row, subject_of, Job, JobType, JOB_COLUMNS};
use super::Result;
use crate::fsroot;

/// ダウンロード対象の 1 曲。変換方針の判定（codec / 属性）と、開いた FD の照合に使う列
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DownloadRow {
    pub id: i64,
    pub rel_path: String,
    pub codec: String,
    pub size: u64,
    /// 未計測は 0
    pub duration_ms: i64,
    pub sample_rate: Option<u32>,
    pub channels: Option<u32>,
    pub bit_depth: Option<u32>,
    /// `missing_since` が立っている
    pub missing: bool,
    // 照合用（dev は NULL がありうる。照合には使わない）
    pub dev: Option<i64>,
    pub inode: Option<i64>,
    pub mtime_ns: i64,
    pub ctime_ns: i64,
    /// 埋め込むカバー画像（トラック自身の画像、無ければアルバムの画像。Derived と同じ選び方）
    pub artwork_id: Option<i64>,
}

impl DownloadRow {
    /// 開いた FD がこの行の実体か（同じ実体で、DB に取り込んだ後に書かれていない）。
    /// dev は照合しない（マウントのたびに振り直されうる。D-62）
    pub fn matches(&self, st: &fsroot::Stat) -> bool {
        self.inode == Some(st.inode as i64)
            && self.size == st.size
            && self.mtime_ns == st.mtime_ns
            && self.ctime_ns == st.ctime_ns
    }
}

/// `ids` の行を入力順で返す。存在しない id は落とす（同じ id が複数あれば同じ数だけ返す）
pub fn load_rows(conn: &Connection, ids: &[i64]) -> Result<Vec<DownloadRow>> {
    let json = serde_json::to_string(ids).unwrap_or_else(|_| "[]".to_owned());
    let mut stmt = conn.prepare_cached(
        "SELECT t.id, t.rel_path, t.codec, t.size, COALESCE(t.duration_ms, 0),
                t.sample_rate, t.channels, t.bit_depth, t.missing_since IS NOT NULL,
                t.dev, t.inode, t.mtime_ns, t.ctime_ns, coalesce(t.artwork_id, a.artwork_id)
         FROM json_each(?1) j JOIN tracks t ON t.id = j.value
              LEFT JOIN albums a ON a.id = t.album_id
         ORDER BY j.key",
    )?;
    let rows = stmt.query_map([json], |r| {
        Ok(DownloadRow {
            id: r.get(0)?,
            rel_path: r.get(1)?,
            codec: r.get(2)?,
            size: r.get::<_, i64>(3)?.max(0) as u64,
            duration_ms: r.get(4)?,
            sample_rate: r.get(5)?,
            channels: r.get(6)?,
            bit_depth: r.get(7)?,
            missing: r.get::<_, i64>(8)? == 1,
            dev: r.get(9)?,
            inode: r.get(10)?,
            mtime_ns: r.get(11)?,
            ctime_ns: r.get(12)?,
            artwork_id: r.get(13)?,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

/// 組の名前（[`crate::domain::download::download_label`]）に使う列
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LabelRow {
    pub album_id: Option<i64>,
    pub album: Option<String>,
    pub albumartist: Option<String>,
    pub title: Option<String>,
    pub rel_path: String,
}

impl LabelRow {
    pub fn as_label_track(&self) -> crate::domain::download::LabelTrack<'_> {
        crate::domain::download::LabelTrack {
            album_id: self.album_id,
            album: self.album.as_deref(),
            albumartist: self.albumartist.as_deref(),
            title: self.title.as_deref(),
            rel_path: &self.rel_path,
        }
    }
}

/// `ids` の組の名前の列を入力順で返す。存在しない id は落とす
pub fn label_rows(conn: &Connection, ids: &[i64]) -> Result<Vec<LabelRow>> {
    let json = serde_json::to_string(ids).unwrap_or_else(|_| "[]".to_owned());
    let mut stmt = conn.prepare_cached(
        "SELECT t.album_id, t.album, t.albumartist, t.title, t.rel_path
         FROM json_each(?1) j JOIN tracks t ON t.id = j.value
         ORDER BY j.key",
    )?;
    let rows = stmt.query_map([json], |r| {
        Ok(LabelRow {
            album_id: r.get(0)?,
            album: r.get(1)?,
            albumartist: r.get(2)?,
            title: r.get(3)?,
            rel_path: r.get(4)?,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

/// ダウンロードのジョブ一覧。待ち・実行中と、`finished_since` 以降に終わったもの。新しい順
pub fn list_jobs(conn: &Connection, finished_since: i64) -> Result<Vec<Job>> {
    let mut stmt = conn.prepare_cached(&format!(
        "SELECT {JOB_COLUMNS} FROM jobs
         WHERE type = ?1
           AND (state IN ('queued', 'running') OR finished_at >= ?2)
         ORDER BY created_at DESC, id DESC"
    ))?;
    let rows = stmt.query_map(params![JobType::Download.as_str(), finished_since], |r| {
        let mut job = job_from_row(r)?;
        job.subject = subject_of(job.job_type, &job.payload, None, None, None);
        Ok(job)
    })?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

/// 待ち・実行中の download ジョブの id。この zip は作成中・受け取り待ちなので期限切れの掃除から外す
pub fn live_job_ids(conn: &Connection) -> Result<HashSet<i64>> {
    let mut stmt = conn
        .prepare_cached("SELECT id FROM jobs WHERE type = ?1 AND state IN ('queued', 'running')")?;
    let ids = stmt
        .query_map([JobType::Download.as_str()], |r| r.get(0))?
        .collect::<rusqlite::Result<HashSet<i64>>>()?;
    Ok(ids)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::open_memory_connection;

    fn add_track(conn: &Connection, id: i64, missing: bool) {
        conn.execute(
            "INSERT INTO tracks (id, rel_path, rel_path_key, dev, inode, size, mtime_ns, ctime_ns,
                                 codec, lossless, sample_rate, channels, bit_depth, duration_ms,
                                 audio_version, tag_version, seen_at, missing_since)
             VALUES (?1, ?2, ?2, 7, ?1 + 100, 1000, 5, 6, 'flac', 1, 44100, 2, 16, 1234,
                     1, 1, 0, ?3)",
            params![
                id,
                format!("A/{id}.flac"),
                if missing { Some(9) } else { None }
            ],
        )
        .unwrap();
    }

    #[test]
    fn load_rows_keeps_order_and_flags_missing() {
        let conn = open_memory_connection().unwrap();
        add_track(&conn, 1, false);
        add_track(&conn, 2, true);
        add_track(&conn, 3, false);
        let rows = load_rows(&conn, &[3, 1, 99, 2]).unwrap();
        let ids: Vec<i64> = rows.iter().map(|r| r.id).collect();
        assert_eq!(ids, vec![3, 1, 2]);
        assert!(!rows[0].missing && !rows[1].missing && rows[2].missing);
        assert_eq!(rows[0].rel_path, "A/3.flac");
        assert_eq!(rows[0].sample_rate, Some(44100));
        assert_eq!(rows[0].duration_ms, 1234);
        assert_eq!(rows[0].size, 1000);
    }

    #[test]
    fn matches_ignores_dev() {
        let conn = open_memory_connection().unwrap();
        add_track(&conn, 1, false);
        let row = load_rows(&conn, &[1]).unwrap().remove(0);
        let st = fsroot::Stat {
            kind: fsroot::FileKind::File,
            dev: 999,
            inode: 101,
            nlink: 1,
            size: 1000,
            mtime_ns: 5,
            ctime_ns: 6,
        };
        assert!(row.matches(&st));
        assert!(!row.matches(&fsroot::Stat { size: 1, ..st }));
        assert!(!row.matches(&fsroot::Stat { ctime_ns: 7, ..st }));
    }

    fn add_job(conn: &Connection, ty: &str, state: &str, created: i64, finished: Option<i64>) {
        conn.execute(
            "INSERT INTO jobs (type, payload, state, created_at, finished_at)
             VALUES (?1, '{}', ?2, ?3, ?4)",
            params![ty, state, created, finished],
        )
        .unwrap();
    }

    #[test]
    fn list_jobs_filters_type_and_age() {
        let conn = open_memory_connection().unwrap();
        add_job(&conn, "download", "done", 100, Some(110)); // 古い
        add_job(&conn, "download", "done", 200, Some(210)); // 期限内
        add_job(&conn, "download", "running", 300, None);
        add_job(&conn, "scan", "done", 250, Some(260)); // 別種別
        let jobs = list_jobs(&conn, 150).unwrap();
        assert_eq!(jobs.len(), 2);
        assert_eq!(jobs[0].state.as_str(), "running");
        assert_eq!(jobs[1].state.as_str(), "done");
        assert!(jobs.iter().all(|j| j.job_type == JobType::Download));
    }
    #[test]
    fn label_rows_keep_order() {
        let conn = open_memory_connection().unwrap();
        add_track(&conn, 1, false);
        add_track(&conn, 2, false);
        conn.execute(
            "UPDATE tracks SET album = 'Alb', albumartist = 'Art', title = 'T' WHERE id = 2",
            [],
        )
        .unwrap();
        let rows = label_rows(&conn, &[2, 99, 1]).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].album.as_deref(), Some("Alb"));
        assert_eq!(rows[0].albumartist.as_deref(), Some("Art"));
        assert_eq!(rows[0].title.as_deref(), Some("T"));
        assert_eq!(rows[1].rel_path, "A/1.flac");
        assert_eq!(rows[1].album, None);
    }
}
