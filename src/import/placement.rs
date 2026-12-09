//! 新しいファイルを Library に置いて登録するときの共通部分（D-67 / D-68）。CD の配置
//! （`cd::place`）と Inbox の配置（`import::inbox`）が使う。
//!
//! - `place_one`: `dir` 内の tmp に内容を写して整形し、`RENAME_NOREPLACE` で置く。既にあれば
//!   自分の成果物かを呼び出し側の判定で決める（冪等な再実行）
//! - `remove_placed`: 登録に失敗したとき、この呼び出しで新しく置いたファイルだけを消す
//! - `find_or_create_album`: 宛先ディレクトリの album を計画のリリースキーで再検証して返す
//!   （rename は `library` の排他を取らないので、計画と登録の間に別の album が入り得る）
//! - `register_track`: 同じパスの行（消えた行も）があれば音声の同一性が一致するときだけ採用（消えた行は
//!   生き返らせる）、無ければ挿入

use std::fs::File;
use std::io::Read;

use rusqlite::{params, Connection, OptionalExtension as _};

use crate::db::replaygain as dbrg;
use crate::db::scans::{self, AlbumMeta, Fingerprint, Physical, TrackContent};
use crate::db::DbError;
use crate::domain::relpath::RelPath;
use crate::fsroot::{FsError, RootDir};

#[derive(Debug, thiserror::Error)]
pub enum PlacementError {
    #[error("配置先が衝突: {0}")]
    Conflict(String),
    #[error(transparent)]
    Fs(#[from] FsError),
    #[error(transparent)]
    Db(#[from] DbError),
    #[error(transparent)]
    Sqlite(#[from] rusqlite::Error),
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

/// 配置したファイル 1 本の結果
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlacedFile {
    New,
    Reused,
}

/// `content` を `dir` 内の tmp へ写し、`prepare`（タグの書き込み等。tmp を読み書きで受ける）を
/// 通してから `target` へ `RENAME_NOREPLACE`。既にあれば `verify_existing` で自分の成果物か判定し、
/// そうなら `Reused`、違えば `Conflict`。失敗したら tmp は消す
pub fn place_one(
    root: &RootDir,
    dir: &RelPath,
    target: &RelPath,
    mut content: impl Read,
    prepare: impl FnOnce(&mut File) -> Result<(), PlacementError>,
    verify_existing: impl FnOnce(File) -> Result<bool, PlacementError>,
) -> Result<PlacedFile, PlacementError> {
    let (tmp_rel, mut tmp) = root.create_tmp(Some(dir))?;
    let written = (|| -> Result<(), PlacementError> {
        std::io::copy(&mut content, &mut tmp)?;
        prepare(&mut tmp)?;
        tmp.sync_all()?;
        Ok(())
    })();
    if let Err(e) = written {
        let _ = root.unlink(&tmp_rel);
        return Err(e);
    }
    match root.rename_noreplace(&tmp_rel, target) {
        Ok(()) => Ok(PlacedFile::New),
        Err(FsError::Exists) => {
            let _ = root.unlink(&tmp_rel);
            let existing = root.open_file(target)?;
            if verify_existing(existing)? {
                Ok(PlacedFile::Reused)
            } else {
                Err(PlacementError::Conflict(format!(
                    "{target}: 別の内容のファイルが既にある"
                )))
            }
        }
        Err(e) => {
            let _ = root.unlink(&tmp_rel);
            Err(e.into())
        }
    }
}

/// この呼び出しで新しく置いたファイルを消し、ディレクトリが空なら消す（登録に失敗したとき）
pub fn remove_placed(root: &RootDir, dir: &RelPath, placed_new: &[RelPath]) {
    for rel in placed_new {
        match root.unlink(rel) {
            Ok(()) | Err(FsError::NotFound) => {}
            Err(u) => tracing::warn!(path = %rel, error = %u, "配置したファイルを消せない"),
        }
    }
    let _ = root.remove_dir(dir);
}

/// 既存 album のリリースキー（`edit::rename::load_occupancy` と同じ規則: mb → album）。DiscID は
/// 1 枚ごとの値なので鍵にしない（D-67 追記 3）
pub fn release_key(id: i64, mb: Option<&str>) -> String {
    match mb {
        Some(m) if !m.is_empty() => mb_key(m),
        _ => format!("album:{id}"),
    }
}

/// MBID のリリースキー `mb:<id>`。**比較用に ASCII 小文字へ揃える**（外部のツールが大文字の UUID を書く。
/// タグと `mb_release_id` の値はそのまま保つ。D-84）
pub fn mb_key(mbid: &str) -> String {
    format!("mb:{}", mbid.trim().to_ascii_lowercase())
}

/// 宛先ディレクトリの album を計画のリリースキー `release` で再検証して返す。active で同じキー →
/// 採用、active で別キー → `Err(理由)`（衝突）、missing で同じキー → 復活、missing で別キー →
/// `\0displaced:` へ退かせて新規（rename の coordinator と同じ）、無ければ `meta` で新規
pub fn find_or_create_album(
    tx: &Connection,
    rel_dir: &RelPath,
    release: &str,
    meta: &AlbumMeta,
) -> Result<Result<i64, String>, PlacementError> {
    struct Existing {
        id: i64,
        missing: bool,
        mb: Option<String>,
    }
    let key = rel_dir.key();
    let existing: Option<Existing> = tx
        .query_row(
            "SELECT id, missing_since, mb_release_id FROM albums WHERE rel_dir_key = ?1",
            [&key],
            |r| {
                Ok(Existing {
                    id: r.get(0)?,
                    missing: r.get::<_, Option<i64>>(1)?.is_some(),
                    mb: r.get(2)?,
                })
            },
        )
        .optional()?;
    let Some(e) = existing else {
        return Ok(Ok(scans::insert_album(tx, rel_dir.as_str(), &key, meta)?));
    };
    let same = release_key(e.id, e.mb.as_deref()) == release;
    Ok(match (e.missing, same) {
        (false, true) => Ok(e.id),
        (false, false) => Err(format!(
            "{rel_dir}: 計画の後に別のリリースの album {} が入った",
            e.id
        )),
        (true, true) => {
            tx.execute(
                "UPDATE albums SET missing_since = NULL WHERE id = ?1",
                [e.id],
            )?;
            Ok(e.id)
        }
        (true, false) => {
            let displaced = format!("\0displaced:{}", e.id);
            tx.execute(
                "UPDATE albums SET rel_dir = ?2, rel_dir_key = ?2 WHERE id = ?1",
                params![e.id, displaced],
            )?;
            Ok(scans::insert_album(tx, rel_dir.as_str(), &key, meta)?)
        }
    })
}

/// 登録した行
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Registered {
    pub id: i64,
    /// 既存の行を採用した（配置の後に落ちてスキャナが先に拾った、同じ音声の消えた行を生き返らせた等）
    pub adopted: bool,
    pub audio_version: i64,
}

/// 同じパス（`rel_path_key`）の行を `missing_since` を問わず引き、音声の同一性（可逆は `audio_md5`、
/// 非可逆は `audio_fp`）が一致するときだけ採用する。違えば `Err(理由)`。無ければ挿入する
/// （`source_type` は呼び出し側）。
///
/// 消えた行（`missing_since` あり）で音声が同じなら、走査の復活（`revived`）と同じ規則で生き返らせる:
/// `missing_since` を外し、物理属性と内容（タグ由来の列）を今のファイルに合わせる。ID が残るので再生回数・
/// プレイリストの登録もそのまま。音声の版は上げない（タグが変わっていれば `tag_version` だけ上げる）。
/// 消えた行も `tracks.rel_path_key` の UNIQUE に入るので、見落として挿入すると UNIQUE を踏む
pub fn register_track(
    tx: &Connection,
    rel: &RelPath,
    ph: &Physical,
    content: &TrackContent,
    fp: Fingerprint,
    rg_reference: f64,
    now: i64,
) -> Result<Result<Registered, String>, PlacementError> {
    struct Row {
        id: i64,
        md5: Option<Vec<u8>>,
        afp: Option<Vec<u8>>,
        version: i64,
        missing: bool,
        tag_hash: Option<Vec<u8>>,
        tag_version: i64,
    }
    let rel_key = rel.key();
    let existing: Option<Row> = tx
        .query_row(
            "SELECT id, audio_md5, audio_fp, audio_version, missing_since, tag_hash, tag_version
               FROM tracks WHERE rel_path_key = ?1",
            [&rel_key],
            |r| {
                Ok(Row {
                    id: r.get(0)?,
                    md5: r.get(1)?,
                    afp: r.get(2)?,
                    version: r.get(3)?,
                    missing: r.get::<_, Option<i64>>(4)?.is_some(),
                    tag_hash: r.get(5)?,
                    tag_version: r.get(6)?,
                })
            },
        )
        .optional()?;
    let Some(row) = existing else {
        let id = scans::insert_track(tx, rel.as_str(), &rel_key, ph, content, fp, None, now)?;
        return Ok(Ok(Registered {
            id,
            adopted: false,
            audio_version: 1,
        }));
    };
    let same = match fp {
        Fingerprint::Md5(Some(m)) => row.md5.as_deref() == Some(m.as_slice()),
        Fingerprint::Fp(Some(f)) => row.afp.as_deref() == Some(f.as_slice()),
        Fingerprint::Md5(None) | Fingerprint::Fp(None) => false,
    };
    let id = row.id;
    match (same, row.missing) {
        (true, false) => {}
        (true, true) => {
            // 走査の復活と同じ: 物理属性（missing_since も外す）→ 内容。走査の外なので seen_run_id は
            // 挿入と同じく持たない（次の走査が inode で見つけて claim する）
            tx.execute(
                "UPDATE tracks SET rel_path = ?2 WHERE id = ?1",
                params![id, rel.as_str()],
            )?;
            scans::update_physical(tx, id, ph, None, now)?;
            let tags_changed = row.tag_hash.as_deref() != Some(content.tag_hash.as_slice());
            let tag_version = if tags_changed {
                row.tag_version + 1
            } else {
                row.tag_version
            };
            // 走査の `apply_content` と同じ: タグが変わっていれば、今のファイルの RG のタグで `rg_written_at` を
            // 判定し直す（古い行の「書き込み済み」を残すと、RG の無いファイルを書き込み済みと扱い、同じ値の
            // 解析し直しでも書き込みが積まれない）。RG のキーが変わっていれば書き込み待ちの印も下ろす（D-48 / D-97）
            let rg_changed =
                tags_changed && dbrg::rg_tags_of(tx, id)? != dbrg::rg_tags_in(&content.tags);
            scans::update_content(tx, id, content, tag_version)?;
            if tags_changed {
                dbrg::sync_written_at(tx, id, &content.tags, rg_reference, now)?;
            }
            if rg_changed {
                dbrg::cancel_write_due(tx, id)?;
            }
        }
        (false, false) => {
            return Ok(Err(format!("{rel}: 別の音声の行（track {id}）が既にある")));
        }
        (false, true) => {
            return Ok(Err(format!(
                "{rel}: 別の音声の消えた行（track {id}）がこのパスに残っている。\
                 GC で消えるのを待つか、別の名前で配置する"
            )));
        }
    }
    Ok(Ok(Registered {
        id,
        adopted: true,
        audio_version: row.version,
    }))
}
