//! CD 取り込みと遡及照合（SPEC §7.2 / §7.3、§15 `cd/`）。
//!
//! ドライブに依存しない純粋な部分（TOC・CRC・照会・修復・メタデータ）は `spindle-cd` クレートにある。
//! 既存の `spindle::cd::…` のパスを保つため、ここで再公開する

pub mod coverart;
pub mod device;
pub mod driveoffsets;
pub mod musicbrainz;
pub mod place;
pub mod rip;
pub mod riplog;
pub mod verify;

pub use spindle_cd::{
    accuraterip, crctable, ctdb, error_chain, http_client, http_client_with,
    http_client_with_redirects, may_follow, metadata, repair, select_addrs, toc, CrcError,
    LayoutError, LookupError, TrackLayout, SECTOR_SAMPLES,
};
