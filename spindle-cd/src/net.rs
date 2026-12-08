//! 接続に使う IP のバージョンの設定値

use serde::Deserialize;

/// 接続に使う IP のバージョン
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AddressFamily {
    /// 解決した順（OS まかせ）
    #[default]
    Auto,
    #[serde(rename = "ipv6")]
    V6,
    #[serde(rename = "ipv4")]
    V4,
}
