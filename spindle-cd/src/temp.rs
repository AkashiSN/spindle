use std::path::{Path, PathBuf};

/// drop されると対象パスを削除する。キャンセル・失敗・panic のどれでも tmp を残さないための道具
#[must_use = "束縛しないと即座に削除される"]
#[derive(Debug)]
pub struct TempGuard {
    path: PathBuf,
    keep: bool,
}

impl TempGuard {
    pub fn new(path: impl AsRef<Path>) -> Self {
        Self {
            path: path.as_ref().to_path_buf(),
            keep: false,
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// 成果物として確定したので削除しない
    pub fn keep(mut self) -> PathBuf {
        self.keep = true;
        std::mem::take(&mut self.path)
    }
}

impl Drop for TempGuard {
    fn drop(&mut self) {
        if self.keep {
            return;
        }
        match std::fs::remove_file(&self.path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                tracing::warn!(path = %self.path.display(), error = %e, "一時ファイルを消せない")
            }
        }
    }
}
