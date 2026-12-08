//! Mac の取り込みの受け口（計画 5）。
//!
//! - 状態の正は Inbox 直下の隠しディレクトリ `.spindle-macrip-<rip_id>/` の受信記録 `rip.json`
//!   （[`receipt`]）。DB に表は作らない（不変条件 1。アップロードと同じ考え方）
//! - 再送（begin）の判定は純粋関数 [`begin::decide_begin`]

pub mod begin;
pub mod receipt;

pub use begin::{decide_begin, validate_manifest, BeginDecision, Placement};
pub use receipt::{
    generation_dir, read_receipt, receipt_dir, with_macrip_lock, with_receipt, with_receipt_forced,
    FileRecord, FileState, Generation, MacRipError, MacRipLocks, Published, Receipt, RECEIPT_NAME,
    RECEIPT_PREFIX, RECEIPT_VERSION,
};
