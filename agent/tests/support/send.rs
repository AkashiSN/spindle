//! 送信の試験の部品（偽の盤・マニフェスト・公開・下書きの要求）。`spindle_cd::sendproto` の型だけを使う
#![allow(dead_code)]

use spindle_cd::metadata::{DiscMetadata, DiscTrackMetadata, MetadataSource};
use spindle_cd::riplog::{OffsetSource, RipOrigin, RipReport, TrackCrcs, TrackRead};
use spindle_cd::sendproto::{
    content_sha256, draft_sha256, BeginRequest, Companions, DraftUpdate, ManifestFile,
    PublishRequest, RipManifest,
};
use spindle_cd::sidecar::RipEntry;

pub const RIP: &str = "0123456789abcdef0123456789abcdef";
pub const TOC: &str = "0:20144:40290";

pub fn sha256_hex(b: &[u8]) -> String {
    spindle_agent::server::fake::sha256_hex(b)
}

/// 2 トラックぶんの「ファイル」の中身（FakeServer は中身を見ずに sha256 だけ照合する）
pub fn bodies() -> Vec<(String, Vec<u8>)> {
    vec![
        ("01.flac".into(), (0..100u8).collect()),
        ("02.flac".into(), (100..180u8).collect()),
    ]
}

pub fn manifest(bodies: &[(String, Vec<u8>)]) -> RipManifest {
    let files: Vec<ManifestFile> = bodies
        .iter()
        .map(|(name, b)| ManifestFile {
            name: name.clone(),
            size: b.len() as u64,
            sha256: sha256_hex(b),
            pcm_md5: "00".repeat(16),
            samples: 1000,
        })
        .collect();
    RipManifest {
        rip_id: RIP.into(),
        toc: TOC.into(),
        content_sha256: content_sha256(TOC, &files),
        files,
    }
}

pub fn begin(bodies: &[(String, Vec<u8>)], resend: bool) -> BeginRequest {
    BeginRequest {
        manifest: manifest(bodies),
        resend,
    }
}

pub fn draft() -> DiscMetadata {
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

pub fn edited(title: &str) -> DiscMetadata {
    let mut d = draft();
    d.tracks[0].title = title.into();
    d
}

pub fn draft_update(base_rev: u64, d: DiscMetadata) -> DraftUpdate {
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
        started_at: 1,
        finished_at: 2,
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
            drive: None,
        }),
        lookup_failures: Vec::new(),
    }
}

pub fn publish_request(generation: u32) -> PublishRequest {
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
            log: "log\n".into(),
            cue: "cue\n".into(),
            toc: "toc\n".into(),
        },
    }
}
