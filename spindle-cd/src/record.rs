//! 照合の記録の型（DB の列値と対応する。読み書きは本体の `db::verify`）

/// 照合手法
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Method {
    AccurateRip,
    Ctdb,
}

impl Method {
    pub fn as_str(self) -> &'static str {
        match self {
            Method::AccurateRip => "accuraterip",
            Method::Ctdb => "ctdb",
        }
    }
}

/// ディスク単位の結論（`album_verifications.result`）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiscResult {
    Verified,
    Mismatch,
    NotFound,
    Unverifiable,
}

impl DiscResult {
    pub fn as_str(self) -> &'static str {
        match self {
            DiscResult::Verified => "verified",
            DiscResult::Mismatch => "mismatch",
            DiscResult::NotFound => "not_found",
            DiscResult::Unverifiable => "unverifiable",
        }
    }
}

/// トラック 1 本の記録
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TrackRecord {
    pub track_id: i64,
    pub crc_v1: Option<u32>,
    pub crc_v2: Option<u32>,
    pub ctdb_crc: Option<u32>,
    pub matched: bool,
}

/// `tracks.verification` の値
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrackState {
    VerifiedAr,
    VerifiedCtdb,
    Mismatch,
    Unverifiable,
}

impl TrackState {
    pub fn as_str(self) -> &'static str {
        match self {
            TrackState::VerifiedAr => "verified_ar",
            TrackState::VerifiedCtdb => "verified_ctdb",
            TrackState::Mismatch => "mismatch",
            TrackState::Unverifiable => "unverifiable",
        }
    }
}

/// 1 ディスク × 1 手法の結果
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MethodRecord {
    pub method: Method,
    pub result: DiscResult,
    pub detected_offset: Option<i32>,
    pub confidence: Option<u32>,
    pub tracks: Vec<TrackRecord>,
}

/// 1 ディスクの記録（手法ごとの行と、トラックの状態）
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscRecord {
    pub disc_no: i64,
    /// PCM に当てた読み取りオフセット（`album_verifications.drive_offset`）。自前の吸い出しだけが持ち、
    /// 遡及照合はどのドライブで吸われたか分からないので None。`detected_offset` はここからの残りのずれ
    pub drive_offset: Option<i32>,
    pub methods: Vec<MethodRecord>,
    /// 更新するトラックの状態（据え置くトラックは含めない）
    pub states: Vec<(i64, TrackState)>,
}
