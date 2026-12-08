//! 送信のマニフェストと公開の要求を、今の成果物の世代 `a<artifacts>/` と下書きから作る。
//! ステージングのファイルは書き換えない（同梱ファイルの本文はメモリの上で描く。計画 4 の世代の規則）

use std::io::{ErrorKind, Read};
use std::os::unix::fs::MetadataExt;

use sha2::{Digest, Sha256};
use spindle_cd::riplog::{companion_names, render_cue, render_log, render_toc};
use spindle_cd::sendproto::{
    content_sha256, draft_sha256, Companions, ManifestFile, PublishRequest, RipManifest,
};
use spindle_cd::sidecar::{RipEntry, RipSidecar, SIDECAR_NAME};
use spindle_cd::toc::Toc;
use spindle_cd::verify::track_state;

use super::state::FileHash;
use crate::rips::store::{DiscRecord, DraftFile, StagingStore};
use crate::{Error, Result};

fn invalid(msg: String) -> Error {
    Error::Io(std::io::Error::new(ErrorKind::InvalidData, msg))
}

fn sha256_file(path: &std::path::Path) -> Result<String> {
    let mut f = std::fs::File::open(path)?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(h.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

/// 今の成果物の世代のマニフェスト。sha256 は大きさと mtime が `cached` と同じなら覚えた値を使う。
/// 返り値の 2 つ目は新しい控え（disc.json の `send.hashes` に書く）
pub fn build_manifest(
    store: &StagingStore,
    r: &DiscRecord,
    cached: &[FileHash],
) -> Result<(RipManifest, Vec<FileHash>)> {
    if r.artifacts == 0 {
        return Err(invalid(format!("盤 {} にはまだ成果物がありません", r.id)));
    }
    let dir = store.artifact_dir(&r.id, r.artifacts);
    let mut files = Vec::with_capacity(r.tracks.len());
    let mut hashes = Vec::with_capacity(r.tracks.len());
    for t in &r.tracks {
        let path = dir.join(&t.name);
        let m = std::fs::symlink_metadata(&path)?;
        if !m.is_file() {
            return Err(invalid(format!(
                "{} がファイルではありません",
                path.display()
            )));
        }
        let size = m.len();
        if size != t.size {
            return Err(invalid(format!(
                "{} の大きさ（{size}）が記録（{}）と合いません",
                path.display(),
                t.size
            )));
        }
        let mtime_ns = m
            .mtime()
            .saturating_mul(1_000_000_000)
            .saturating_add(m.mtime_nsec());
        let sha256 = match cached
            .iter()
            .find(|h| h.name == t.name && h.size == size && h.mtime_ns == mtime_ns)
        {
            Some(h) => h.sha256.clone(),
            None => sha256_file(&path)?,
        };
        hashes.push(FileHash {
            name: t.name.clone(),
            size,
            mtime_ns,
            sha256: sha256.clone(),
        });
        files.push(ManifestFile {
            name: t.name.clone(),
            size,
            sha256,
            pcm_md5: t.pcm_md5.clone(),
            samples: t.samples,
        });
    }
    let manifest = RipManifest {
        rip_id: r.rip_id.clone(),
        toc: r.toc.clone(),
        content_sha256: content_sha256(&r.toc, &files),
        files,
    };
    Ok((manifest, hashes))
}

/// 公開の要求。今の世代の spindle-inbox.json の記録（ファイル名・ISRC・レポート）と今の下書きから、
/// 同梱ファイルの本文を描いて載せる（名前は `companion_names(disc_no, disc_count)`）
pub fn build_publish(
    store: &StagingStore,
    r: &DiscRecord,
    d: &DraftFile,
    generation: u32,
) -> Result<PublishRequest> {
    if r.artifacts == 0 {
        return Err(invalid(format!("盤 {} にはまだ成果物がありません", r.id)));
    }
    let path = store.artifact_dir(&r.id, r.artifacts).join(SIDECAR_NAME);
    let bytes = std::fs::read(&path)?;
    let side: RipSidecar = serde_json::from_slice(&bytes)
        .map_err(|e| invalid(format!("{} が壊れています: {e}", path.display())))?;
    let toc =
        Toc::parse(&r.toc).map_err(|e| invalid(format!("盤 {} の TOC を読めません: {e}", r.id)))?;
    let report = side.rip.report;
    let files = side.rip.files;
    // サーバの place_disc・ステージングの同梱ファイルと同じ描き方（タイトルの空欄は Track NN）
    let meta = d.metadata.with_placeholder_titles();
    let states: Vec<&str> = (0..files.len())
        .map(|i| {
            track_state(report.ctdb.as_ref(), report.accuraterip.as_ref(), i)
                .map(|s| s.as_str())
                .unwrap_or("not_attempted")
        })
        .collect();
    let companions = Companions {
        log: render_log(&toc, &meta, &files, &report, &states),
        cue: render_cue(&toc, &meta, &files),
        toc: render_toc(&toc, &meta, &files),
    };
    let names = companion_names(d.metadata.disc_no, d.metadata.disc_count);
    Ok(PublishRequest {
        generation,
        rip: RipEntry {
            toc: side.rip.toc,
            metadata: d.metadata.clone(),
            files,
            isrcs: side.rip.isrcs,
            mcn: side.rip.mcn,
            log: names.log,
            report,
        },
        draft: d.metadata.clone(),
        draft_sha256: draft_sha256(&d.metadata),
        companions,
    })
}
