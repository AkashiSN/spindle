//! Mac の取り込みをサーバへ送る規約の型（計画 5）。サーバと agent が同じ型を使う。
//! 永続化する記録や LocalEvent に入るので、どれも `PartialEq, Eq` を持ち f64 を含めない

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::metadata::DiscMetadata;
use crate::sidecar::RipEntry;

/// サーバが 1 回に受ける断片の上限
pub const SERVER_CHUNK_MAX: usize = 32 << 20;
/// agent が 1 回に送る断片の大きさ
pub const AGENT_CHUNK: usize = 8 << 20;

/// `POST /api/agent/library/audio` が 1 回に受ける MD5 の数の上限（1 枚の CD は 99 トラックまで）
pub const LIBRARY_AUDIO_MAX: usize = 99;

/// Mac の盤の全トラックの PCM MD5 を Library の実ファイルで確かめる要求。1 ファイル 1 要素
/// （重複を畳まない。要素数がファイル数）。16 進 32 桁
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LibraryAudioRequest {
    pub pcm_md5s: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LibraryAudio {
    /// 全部の MD5 を Library の実ファイルで確かめた
    Verified,
    /// どれかの MD5 が Library に無い
    Absent,
    /// DB にはあるが、実ファイルで確かめられない（消えている・読めない・違う）か、重複があって決められない
    Unconfirmed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct LibraryAudioResponse {
    pub audio: LibraryAudio,
}

/// `rip_id` として正しいか（32 桁の小文字 16 進。パスに使うので他は通さない）
pub fn is_rip_id(s: &str) -> bool {
    s.len() == 32 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    bytes.iter().fold(String::new(), |mut s, b| {
        let _ = write!(s, "{b:02x}");
        s
    })
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManifestFile {
    pub name: String,
    pub size: u64,
    pub sha256: String,
    pub pcm_md5: String,
    pub samples: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RipManifest {
    pub rip_id: String,
    pub toc: String,
    pub content_sha256: String,
    pub files: Vec<ManifestFile>,
}

/// 中身の同一性。sha256・size は含めない（音声で決める）
pub fn content_sha256(toc: &str, files: &[ManifestFile]) -> String {
    let mut h = Sha256::new();
    h.update(toc.as_bytes());
    h.update(b"\n");
    for f in files {
        h.update(format!("{}:{}:{}\n", f.name, f.pcm_md5, f.samples).as_bytes());
    }
    hex(&h.finalize())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BeginRequest {
    pub manifest: RipManifest,
    #[serde(default)]
    pub resend: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ServerRipState {
    Receiving,
    PendingApproval,
    Approved,
    Placed,
    Discarded,
    /// 受信記録はあるが、Inbox から消え Library で確かめられない
    Unconfirmed,
    /// 受信記録が無い
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileVerify {
    Pending,
    Verifying,
    Verified,
    Failed { reason: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileProgress {
    pub name: String,
    pub total: u64,
    pub received: u64,
    pub verify: FileVerify,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InboxRef {
    pub rel_dir: String,
    pub item_id: Option<i64>,
    pub item_state: Option<String>,
    pub discard_requested_at: Option<i64>,
}

/// サーバが持っている Mac の下書き。Mac は `sha256` が一致したものだけを「届いた」とみなす
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DraftState {
    pub rev: u64,
    pub sha256: String,
    pub server_edited: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RipStatus {
    pub rip_id: String,
    pub state: ServerRipState,
    pub generation: Option<u32>,
    pub files: Vec<FileProgress>,
    pub inbox: Option<InboxRef>,
    pub draft: Option<DraftState>,
    pub can_resend: bool,
    /// 受信記録の `Receipt.seq`（無ければ 0）。古い応答を捨てる順序づけに使う
    pub seq: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChunkResponse {
    pub received: u64,
    pub complete: bool,
    pub verify: FileVerify,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Companions {
    pub log: String,
    pub cue: String,
    pub toc: String,
}

/// 件の category は `draft.category`（別の欄で二重に持たない）
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PublishRequest {
    pub generation: u32,
    pub rip: RipEntry,
    pub draft: DiscMetadata,
    pub draft_sha256: String,
    pub companions: Companions,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DraftUpdate {
    pub base_rev: u64,
    pub draft: DiscMetadata,
    pub draft_sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DraftUpdated {
    pub rev: u64,
}

/// 200 件まで
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatusBatchRequest {
    pub rip_ids: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatusBatchResponse {
    pub rips: Vec<RipStatus>,
}

/// 下書きのハッシュ。`serde_json::to_vec` の sha256（欄の順は構造体で決まる）
pub fn draft_sha256(d: &DiscMetadata) -> String {
    // 現在の `DiscMetadata` は derive の Serialize だけの構造体・文字列・整数・enum・Option・Vec で
    // できているので直列化は失敗しない。失敗しうる型を足すときは、この関数を `Result` にして
    // 伝える（失敗が全部「空入力のハッシュ」に潰れてはいけない）
    let bytes = serde_json::to_vec(d).unwrap_or_default();
    hex(&Sha256::digest(&bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(name: &str, size: u64, sha: &str, md5: &str) -> ManifestFile {
        ManifestFile {
            name: name.into(),
            size,
            sha256: sha.into(),
            pcm_md5: md5.into(),
            samples: 1000,
        }
    }

    #[test]
    fn content_hash_ignores_sha256_and_size() {
        let a = [file("01.flac", 10, "aa", "m1")];
        let b = [file("01.flac", 99, "bb", "m1")];
        assert_eq!(content_sha256("T", &a), content_sha256("T", &b));
    }

    #[test]
    fn content_hash_changes_with_pcm_md5() {
        let a = [file("01.flac", 10, "aa", "m1")];
        let b = [file("01.flac", 10, "aa", "m2")];
        assert_ne!(content_sha256("T", &a), content_sha256("T", &b));
        assert_ne!(content_sha256("T", &a), content_sha256("U", &a));
        assert_eq!(content_sha256("T", &a).len(), 64);
    }

    #[test]
    fn is_rip_id_accepts_only_32_lower_hex() {
        assert!(is_rip_id(&"0a".repeat(16)));
        assert!(!is_rip_id("../x"));
        assert!(!is_rip_id(&"0A".repeat(16)));
        assert!(!is_rip_id(&"0a".repeat(16)[..31]));
        assert!(!is_rip_id(&"0a".repeat(17)));
    }

    #[test]
    fn rip_status_roundtrips_json() {
        let s = RipStatus {
            rip_id: "0a".repeat(16),
            state: ServerRipState::PendingApproval,
            generation: Some(1),
            files: vec![FileProgress {
                name: "01.flac".into(),
                total: 10,
                received: 5,
                verify: FileVerify::Failed { reason: "x".into() },
            }],
            inbox: None,
            draft: Some(DraftState {
                rev: 2,
                sha256: "h".into(),
                server_edited: false,
            }),
            can_resend: false,
            seq: 3,
        };
        let json = serde_json::to_string(&s).unwrap();
        assert!(json.contains("\"state\":\"pending_approval\""), "{json}");
        assert!(json.contains("\"seq\":3"), "{json}");
        assert!(
            json.contains("\"verify\":{\"failed\":{\"reason\":\"x\"}}"),
            "{json}"
        );
        assert_eq!(serde_json::from_str::<RipStatus>(&json).unwrap(), s);
    }

    fn golden_files() -> Vec<ManifestFile> {
        vec![
            file("01.flac", 10, "aa", "m1"),
            ManifestFile {
                samples: 2000,
                ..file("02.flac", 20, "bb", "m2")
            },
        ]
    }

    #[test]
    fn content_hash_golden() {
        let files = golden_files();
        assert_eq!(
            content_sha256("TOC", &files),
            "4d6a9fb2f6fbd80a09f959e8f2b906d98e406296afceb62b76c8545fbada5481"
        );
        let mut more = files.clone();
        more[1].samples = 2001;
        assert_ne!(content_sha256("TOC", &more), content_sha256("TOC", &files));
        let mut swapped = files.clone();
        swapped.swap(0, 1);
        assert_ne!(
            content_sha256("TOC", &swapped),
            content_sha256("TOC", &files)
        );
    }

    fn golden_draft() -> DiscMetadata {
        use crate::metadata::{DiscTrackMetadata, MetadataSource};
        DiscMetadata {
            source: MetadataSource::Manual,
            release_id: None,
            release_group_id: None,
            album: "Album".into(),
            album_artist: "Artist".into(),
            date: Some("2020".into()),
            label: None,
            catalog_number: None,
            barcode: None,
            disc_no: 1,
            disc_count: 1,
            category: Some("Rock".into()),
            tracks: vec![DiscTrackMetadata {
                number: 1,
                title: "T1".into(),
                artist: String::new(),
                mb: None,
            }],
        }
    }

    #[test]
    fn draft_hash_golden_and_stable() {
        let d = golden_draft();
        let h = draft_sha256(&d);
        assert_eq!(
            h,
            "1eff7ffcba8304533834496fe17d69cc2c11fee24699a92914ce443a410ab33c"
        );
        let back: DiscMetadata = serde_json::from_slice(&serde_json::to_vec(&d).unwrap()).unwrap();
        assert_eq!(draft_sha256(&back), h);
        let mut changed = d.clone();
        changed.tracks[0].title = "T2".into();
        assert_ne!(draft_sha256(&changed), h);
    }

    #[test]
    fn begin_request_resend_defaults_false() {
        let json = r#"{"manifest":{"rip_id":"a","toc":"t","content_sha256":"c","files":[]}}"#;
        let r: BeginRequest = serde_json::from_str(json).unwrap();
        assert!(!r.resend);
    }
}
