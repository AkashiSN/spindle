//! Mac の取り込みの受け口（計画 5）。
//!
//! - 状態の正は Inbox 直下の隠しディレクトリ `.spindle-macrip-<rip_id>/` の受信記録 `rip.json`
//!   （[`receipt`]）。DB に表は作らない（不変条件 1。アップロードと同じ考え方）
//! - 再送（begin）の判定は純粋関数 [`begin::decide_begin`]
//! - チャンクの受け取りとファイルの状態の復旧は [`receive`]、照合は [`verify`]、照合を要求の外で
//!   進める照合係は [`verifier`]
//! - 照合を通った世代の Inbox への公開は [`publish`]
//! - 送った盤の状態の問い合わせと却下の記録は [`status`]
//! - Library の実ファイルでの音声の確認は [`library_audio`]
//! - Mac の下書きの提案への重ねと、送った後の更新は [`draft`]

pub mod begin;
pub mod draft;
pub mod library_audio;
pub mod publish;
pub mod receipt;
pub mod receive;
pub mod status;
pub mod verifier;
pub mod verify;

pub use begin::{decide_begin, validate_manifest, BeginDecision, Placement};
pub use draft::{apply_mac_draft, update_mac_draft, DraftOutcome};
pub use library_audio::{
    decide as decide_library_audio, library_file_md5, parse_md5_hex, parse_pcm_md5s, LibraryRow,
};
pub use publish::{mac_inbox_dir, publish_generation, PublishOutcome, PublishStep, MAX_ATTEMPTS};
pub use receipt::{
    generation_dir, read_receipt, receipt_dir, with_macrip_lock, with_receipt, with_receipt_forced,
    with_receipt_guard, with_receipt_staged, FileRecord, FileState, Generation, MacRipError,
    MacRipLocks, Published, Receipt, ReceiptGuard, ReceiptSaver, RECEIPT_NAME, RECEIPT_PREFIX,
    RECEIPT_VERSION,
};
pub use receive::{
    begin, begin_with, check_verified, file_progress, receive_chunk, repair_files, BeginOutcome,
    ChunkStep, SPACE_MARGIN,
};
pub use status::{
    library_has_manifest, note_rejection, note_rejection_locked, published_state, query_status,
    rip_status, status_with_backfill, transition_with_rejection, with_rejection_lock,
};
pub use verifier::{MacRipVerifier, ResetStep, VerifyFn, VerifyTicket, MAX_STRIKES};
pub use verify::{verify_file, VerifyFailure};
