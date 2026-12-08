//! サイドカー `spindle-inbox.json` のうち CD の吸い出しの記録（D-67 追記、P2-5）。
//! サーバ（Inbox の配置）と Mac の agent（送信）が同じ形を読み書きする。形の検証（`check` /
//! `index_of`）はサーバだけが要るので本体の `RipEntryExt` に置く。

use serde::{Deserialize, Serialize};

use crate::metadata::DiscMetadata;
use crate::riplog::RipReport;

pub const SIDECAR_NAME: &str = "spindle-inbox.json";
pub const SIDECAR_VERSION: u32 = 1;

/// CD の吸い出しの記録（件のディレクトリ = 1 枚）
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RipEntry {
    /// CTDB 形式の TOC（`Toc::ctdb_toc`）
    pub toc: String,
    /// 吸い出しを始めたときの内容（MusicBrainz から写した値。名前は空でもよい。承認画面の値は
    /// タグから作るので、これは記録）
    pub metadata: DiscMetadata,
    /// 音声トラック順のファイル名（件のディレクトリ内の basename）。`report` の配列と同じ順
    pub files: Vec<String>,
    /// ドライブが TOC と一緒に読んだ ISRC（音声トラック順。読めなかったトラックは null）。承認画面から
    /// MusicBrainz を引き直すときに使う（P4-21。DiscID も TOC 近似も当たらず ISRC でだけ見つかる盤がある）。
    /// これより前のサイドカーには無い（空）
    #[serde(default)]
    pub isrcs: Vec<Option<String>>,
    /// 同じくメディアカタログ番号（JAN / UPC）
    #[serde(default)]
    pub mcn: Option<String>,
    /// 件のディレクトリに置いた rip.log の名前（`rip.log` / `rip<N>.log`）
    pub log: String,
    pub report: RipReport,
}

/// Mac が書くサイドカー。本体の `Sidecar`（`files` と `upload` は無し）がそのまま読める形
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RipSidecar {
    pub version: u32,
    /// 件の category（統制語彙の名前）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub category: Option<String>,
    pub rip: RipEntry,
}
