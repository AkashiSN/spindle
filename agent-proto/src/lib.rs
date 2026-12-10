//! spindle 本体と spindle-agent が共有するワイヤ型。serde 以外に依存しない。

use serde::{Deserialize, Serialize};

/// ワイヤプロトコルの版。
pub const PROTO_VERSION: u32 = 1;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PairRequest {
    pub code: String,
    /// DB 全損後に端末の uuid を引き継ぐときの、旧 state の uuid（32 桁の小文字 16 進）
    #[serde(default)]
    pub adopt_uuid: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PairResponse {
    pub device_uuid: String,
    pub device_name: String,
    pub token: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ManifestResponse {
    pub device_uuid: String,
    pub device_name: String,
    pub generation: i64,
    pub plan_token: String,
    pub pending_reevaluation: bool,
    pub items: Vec<ManifestItem>,
    pub playlists: Vec<ManifestPlaylist>,
    pub diff: DiffView,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ManifestItem {
    pub track_id: i64,
    pub dest_path: String,
    pub token: String,
    pub size: u64,
    pub sha256: String,
    /// Library の `rel_path`
    pub rel_path: String,
    /// 送る元の種別（`master` / `opus` / `aac`）
    pub source: String,
}

/// `POST /api/agent/adopt` の要求: 旧 state の曲とプレイリスト
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AdoptRequest {
    pub tracks: Vec<AdoptTrack>,
    pub playlists: Vec<AdoptPlaylist>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AdoptTrack {
    pub track_id: i64,
    pub path: String,
    pub rel_path: String,
    pub source: String,
    pub size: u64,
    pub sha256: String,
    pub stale: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AdoptPlaylist {
    pub playlist_id: i64,
    pub name: String,
}

/// 付け替えの結果。`to` が `None` なら対応する行が無い（state から外す）
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AdoptResponse {
    pub tracks: Vec<IdMap>,
    pub playlists: Vec<IdMap>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IdMap {
    pub from: i64,
    pub to: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ManifestPlaylist {
    pub playlist_id: i64,
    pub name: String,
    pub token: String,
    pub tracks: Vec<i64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DiffView {
    pub items: Vec<ItemOp>,
    pub held: Vec<Held>,
    pub playlists: Vec<PlaylistOp>,
    pub playlist_errors: Vec<PlaylistError>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OpKind {
    Delete,
    Move,
    UpdateMove,
    Update,
    Add,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlaylistOpKind {
    Add,
    Update,
    Delete,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ItemOp {
    pub op: OpKind,
    pub track_id: i64,
    pub from: Option<String>,
    pub to: Option<String>,
    pub token: Option<String>,
    pub size: u64,
    pub sha256: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Held {
    pub track_id: i64,
    pub reason: String,
    pub waiting: bool,
    pub has_copy: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlaylistOp {
    pub op: PlaylistOpKind,
    pub playlist_id: i64,
    pub from: Option<String>,
    pub to: Option<String>,
    pub token: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlaylistError {
    pub playlist_id: i64,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ConfirmRequest {
    pub plan_token: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Plan {
    pub plan_id: i64,
    pub generation: i64,
    pub plan_token: String,
    pub items: Vec<PlanItem>,
    pub playlists: Vec<PlanPlaylist>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlanItem {
    pub op_id: String,
    pub op: OpKind,
    pub track_id: i64,
    pub from: Option<String>,
    pub to: Option<String>,
    pub token: Option<String>,
    pub size: u64,
    pub sha256: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlanPlaylist {
    pub op_id: String,
    pub op: PlaylistOpKind,
    pub playlist_id: i64,
    pub from: Option<String>,
    pub to: Option<String>,
    pub token: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReportRequest {
    pub generation: i64,
    pub plan_id: i64,
    pub state: ReportState,
    pub errors: Vec<ReportError>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReportState {
    pub tracks: Vec<ReportTrack>,
    pub playlists: Vec<ReportPlaylist>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReportTrack {
    pub track_id: i64,
    pub dest_path: String,
    pub token: String,
    pub size: u64,
    pub sha256: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReportPlaylist {
    pub playlist_id: i64,
    pub name: String,
    pub token: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorKind {
    Track,
    Playlist,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReportError {
    pub kind: ErrorKind,
    pub ref_id: i64,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AbandonRequest {
    #[serde(flatten)]
    pub report: ReportRequest,
    pub pending_ops: u64,
    pub pending_batches: u64,
}

/// エラー応答（本体の `error_response_with_message` と同じ形）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ErrorBody {
    pub error: String,
    #[serde(default)]
    pub message: Option<String>,
    #[serde(default)]
    pub plan_token: Option<String>,
}

/// 同期の進捗の段（エージェント → サーバの `POST /api/agent/progress`）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProgressPhase {
    Delete,
    Move,
    Fetch,
    Add,
    Playlist,
}

/// `ProgressRequest::current` の最大バイト数
pub const PROGRESS_CURRENT_MAX: usize = 1024;

/// 同期の進捗の報告
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProgressRequest {
    pub generation: i64,
    pub done: u64,
    pub total: u64,
    pub bytes_done: u64,
    pub bytes_total: u64,
    /// バイト / 秒
    pub rate: u64,
    pub phase: ProgressPhase,
    /// 今の項目（`PROGRESS_CURRENT_MAX` バイトまで。文字境界で切る）
    pub current: Option<String>,
}

/// `GET /api/agent/rip-settings`: Mac での吸い出しに使う、サーバの設定の写し
/// （`[encode].flac_compression`・`[rip].retry_on_mismatch`・`[gc].retention_days`）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RipSettings {
    pub flac_compression: u8,
    pub retry_on_mismatch: u32,
    /// Mac の後始末で「ごみ箱へ移す」ものを残す日数（サーバの `[gc].retention_days` の写し）
    #[serde(default = "default_trash_retention_days")]
    pub trash_retention_days: u32,
}

fn default_trash_retention_days() -> u32 {
    7
}

impl Default for RipSettings {
    /// サーバの既定値と同じ（まだ取っていないときの吸い出しに使う）
    fn default() -> Self {
        Self {
            flac_compression: 8,
            retry_on_mismatch: 2,
            trash_retention_days: default_trash_retention_days(),
        }
    }
}

/// `GET /api/agent/catalog`: ライブラリの目録（エージェントのオフライン用の写し）
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CatalogResponse {
    pub generated_at: i64,
    pub albums: Vec<CatalogAlbum>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CatalogAlbum {
    pub id: i64,
    pub category: String,
    pub albumartist: String,
    pub album: String,
    pub date: Option<String>,
    /// 品番（トラックの `CATALOGNUMBER` の重複を除いた昇順）
    pub catalog_numbers: Vec<String>,
    /// JAN / バーコード（トラックの `BARCODE` の重複を除いた昇順）
    pub barcodes: Vec<String>,
    /// 画像の sha256（16 進）。無ければ None
    pub artwork: Option<String>,
    pub tracks: Vec<CatalogTrack>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CatalogTrack {
    pub disc_no: Option<i64>,
    pub track_no: Option<i64>,
    pub title: String,
    pub artist: String,
    pub duration_ms: Option<i64>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn op_kinds_are_snake_case() {
        assert_eq!(
            serde_json::to_string(&OpKind::UpdateMove).unwrap(),
            "\"update_move\""
        );
        assert_eq!(
            serde_json::to_string(&ErrorKind::Playlist).unwrap(),
            "\"playlist\""
        );
    }

    #[test]
    fn abandon_request_flattens_report() {
        let v = serde_json::json!({
            "generation": 3, "plan_id": 9,
            "state": {"tracks": [], "playlists": []}, "errors": [],
            "pending_ops": 0, "pending_batches": 0
        });
        let a: AbandonRequest = serde_json::from_value(v).unwrap();
        assert_eq!(a.report.plan_id, 9);
        assert_eq!(a.pending_batches, 0);
    }

    #[test]
    fn pair_request_reads_without_adopt_uuid() {
        let r: PairRequest = serde_json::from_str(r#"{"code":"123456"}"#).unwrap();
        assert_eq!(r.adopt_uuid, None);
    }

    #[test]
    fn manifest_item_requires_rel_path_and_source() {
        let old = serde_json::json!({
            "track_id": 1, "dest_path": "a.m4a", "token": "t", "size": 5, "sha256": "x"
        });
        assert!(serde_json::from_value::<ManifestItem>(old).is_err());
        let new = serde_json::json!({
            "track_id": 1, "dest_path": "a.m4a", "token": "t", "size": 5, "sha256": "x",
            "rel_path": "A/a.flac", "source": "aac"
        });
        let m: ManifestItem = serde_json::from_value(new).unwrap();
        assert_eq!(
            (m.rel_path.as_str(), m.source.as_str()),
            ("A/a.flac", "aac")
        );
    }

    #[test]
    fn adopt_response_roundtrips() {
        let r = AdoptResponse {
            tracks: vec![
                IdMap {
                    from: 1,
                    to: Some(7),
                },
                IdMap { from: 2, to: None },
            ],
            playlists: vec![IdMap {
                from: 3,
                to: Some(4),
            }],
        };
        let back: AdoptResponse =
            serde_json::from_str(&serde_json::to_string(&r).unwrap()).unwrap();
        assert_eq!(back, r);
    }

    #[test]
    fn progress_phase_is_lowercase_and_rejects_unknown() {
        assert_eq!(
            serde_json::to_string(&ProgressPhase::Playlist).unwrap(),
            "\"playlist\""
        );
        assert!(serde_json::from_str::<ProgressPhase>("\"fetch\"").is_ok());
        assert!(serde_json::from_str::<ProgressPhase>("\"nope\"").is_err());
    }
}
