//! サーバから写した吸い出しの設定（`<state_dir>/cd/rip-settings.json`）。
//! 「ライブラリを更新」のときだけ取る（利用者の操作でだけサーバへ通信する）。
//! まだ取っていない・読めないときはサーバの既定値で吸う

use std::path::{Path, PathBuf};

use agent_proto::RipSettings;
use serde::{Deserialize, Serialize};

use crate::state::write_durable;
use crate::{Error, Result};

const DIR: &str = "cd";
const FILE: &str = "rip-settings.json";

pub struct RipSettingsStore {
    dir: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct StoredRipSettings {
    /// サーバから取った時刻。まだ取っていなければ None（`settings` は既定値）
    pub fetched_at: Option<i64>,
    #[serde(default)]
    pub settings: RipSettings,
}

impl RipSettingsStore {
    pub fn new(state_dir: &Path) -> Self {
        Self {
            dir: state_dir.join(DIR),
        }
    }

    /// 無い・読めなければ既定値と `fetched_at: None`（読めないときは警告を出す）
    pub fn load(&self) -> Result<StoredRipSettings> {
        let bytes = match std::fs::read(self.dir.join(FILE)) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Ok(StoredRipSettings::default())
            }
            Err(e) => {
                eprintln!("警告: {FILE} を読めない（{e}）。既定の設定で吸い出します");
                return Ok(StoredRipSettings::default());
            }
        };
        match serde_json::from_slice(&bytes) {
            Ok(s) => Ok(s),
            Err(e) => {
                eprintln!("警告: {FILE} が壊れています（{e}）。既定の設定で吸い出します");
                Ok(StoredRipSettings::default())
            }
        }
    }

    pub fn save(&self, s: &RipSettings, now: i64) -> Result<()> {
        std::fs::create_dir_all(&self.dir)?;
        let bytes = serde_json::to_vec(&StoredRipSettings {
            fetched_at: Some(now),
            settings: *s,
        })
        .map_err(|e| Error::State(format!("{FILE} を書けない: {e}")))?;
        write_durable(&self.dir, FILE, &bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_file_gives_defaults() {
        let d = tempfile::tempdir().unwrap();
        let got = RipSettingsStore::new(d.path()).load().unwrap();
        assert_eq!(got.fetched_at, None);
        assert_eq!(got.settings, RipSettings::default());
        assert_eq!(got.settings.flac_compression, 8);
        assert_eq!(got.settings.retry_on_mismatch, 2);
    }

    #[test]
    fn save_then_load_round_trips() {
        let d = tempfile::tempdir().unwrap();
        let st = RipSettingsStore::new(d.path());
        let s = RipSettings {
            flac_compression: 6,
            retry_on_mismatch: 0,
            trash_retention_days: 7,
        };
        st.save(&s, 42).unwrap();
        let got = st.load().unwrap();
        assert_eq!(got.fetched_at, Some(42));
        assert_eq!(got.settings, s);
    }

    #[test]
    fn corrupt_file_falls_back_to_defaults() {
        let d = tempfile::tempdir().unwrap();
        let st = RipSettingsStore::new(d.path());
        std::fs::create_dir_all(d.path().join("cd")).unwrap();
        std::fs::write(d.path().join("cd").join(FILE), b"{not json").unwrap();
        let got = st.load().unwrap();
        assert_eq!(got, StoredRipSettings::default());
    }
}
