//! 外部プロセスの実行は `spindle-cd` に置いた。ここはその再公開と、`JobError` への変換だけ。

pub use spindle_cd::process::*;

use super::JobError;

impl From<ProcessError> for JobError {
    fn from(e: ProcessError) -> Self {
        match e {
            ProcessError::Cancelled => JobError::Cancelled,
            other => JobError::Failed(other.into()),
        }
    }
}
