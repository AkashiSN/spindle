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
    // 文字列キーだけの構造体なので直列化は失敗しない。失敗したら空入力のハッシュになるだけ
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

    #[test]
    fn begin_request_resend_defaults_false() {
        let json = r#"{"manifest":{"rip_id":"a","toc":"t","content_sha256":"c","files":[]}}"#;
        let r: BeginRequest = serde_json::from_str(json).unwrap();
        assert!(!r.resend);
    }
}
