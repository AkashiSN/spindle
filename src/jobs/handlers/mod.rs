//! 種別ごとのジョブハンドラ。各タスクで追加する（scan は P0-6、tagwrite は P0-9 …）。
//! 実行基盤（`Registry` / `JobContext`）は親モジュールにある

pub mod backup;
pub mod device;
pub mod download;
pub mod flaccheck;
pub mod gc;
pub mod hirescheck;
pub mod inbox;
pub mod inbox_rejudge;
pub mod normalize;
pub mod playlist_sync;
pub mod rename;
pub mod rg;
pub mod rgwrite;
pub mod rip;
pub mod scan;
pub mod source_hash;
pub mod tagwrite;
pub mod thumbnail;
pub mod transcode;
pub mod upload;
pub mod verify;
pub mod ytdl;
