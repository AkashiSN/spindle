//! CD 取り込みと遡及照合（SPEC §7.2 / §7.3、§15 `cd/`）。
//!
//! ドライブに依存しない純粋な部分（TOC・CRC・照会・修復・メタデータ）は `spindle-cd` クレートにある。
//! 既存の `spindle::cd::…` のパスを保つため、ここで再公開する

pub mod device;
pub mod place;
pub mod rip;

pub use spindle_cd::{
    accuraterip, coverart, crctable, ctdb, driveoffsets, error_chain, http_client,
    http_client_with, http_client_with_redirects, may_follow, metadata, musicbrainz, repair,
    riplog, select_addrs, toc, verify, CrcError, LayoutError, LookupError, TrackLayout,
    SECTOR_SAMPLES,
};
