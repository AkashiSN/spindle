//! ドメイン層: DB や HTTP に依存しない純粋なロジック（SPEC §15）

pub mod derived;
pub mod device;
pub mod download;
pub mod filter;
pub mod identity;
pub mod pathgen;
pub mod relpath;
pub mod replaygain;
pub mod selection;
pub mod tagops;
pub mod tags;
