//! 学習した読み取りオフセットの置き場（`<state_dir>/cd/offsets.json`。D-83 の Mac 版）。
//! 形は `{ "<型番>": { "offset", "method", "confidence", "learned_at" } }` で、同じ型番は置き換える。
//! 読めないファイルは誤りにして吸い出しを止める（D-120 の 4。黙って表からやり直さない）

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use spindle_cd::rip::{OffsetMethod, OffsetStore, OffsetStoreError};
use spindle_cd::time::now_epoch;
use spindle_cd::BoxFuture;

use super::store::file_lock;
use crate::state::write_durable;

const DIR: &str = "cd";
const FILE: &str = "offsets.json";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LearnedOffset {
    pub offset: i32,
    /// `ctdb` / `accuraterip`
    pub method: String,
    pub confidence: u32,
    pub learned_at: i64,
}

pub struct FileOffsetStore {
    dir: PathBuf,
}

impl FileOffsetStore {
    pub fn new(state_dir: &Path) -> Self {
        Self {
            dir: state_dir.join(DIR),
        }
    }
}

fn unreadable(path: &Path, e: impl std::fmt::Display) -> OffsetStoreError {
    OffsetStoreError::new(format!(
        "学習したオフセットの {} を読めません（{e}）。消すと AccurateRip の表からやり直します",
        path.display()
    ))
}

fn read_map(path: &Path) -> Result<BTreeMap<String, LearnedOffset>, OffsetStoreError> {
    let bytes = match std::fs::read(path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(e) => return Err(unreadable(path, e)),
    };
    serde_json::from_slice(&bytes).map_err(|e| unreadable(path, e))
}

fn joined(e: tokio::task::JoinError) -> OffsetStoreError {
    OffsetStoreError::new(format!("オフセットの読み書きが途中で止まりました: {e}"))
}

impl OffsetStore for FileOffsetStore {
    fn learned<'a>(
        &'a self,
        drive_model: &'a str,
    ) -> BoxFuture<'a, Result<Option<i32>, OffsetStoreError>> {
        let path = self.dir.join(FILE);
        let model = drive_model.to_owned();
        Box::pin(async move {
            tokio::task::spawn_blocking(move || Ok(read_map(&path)?.get(&model).map(|e| e.offset)))
                .await
                .map_err(joined)?
        })
    }

    fn learn<'a>(
        &'a self,
        drive_model: &'a str,
        offset: i32,
        method: OffsetMethod,
        confidence: u32,
    ) -> BoxFuture<'a, Result<(), OffsetStoreError>> {
        let dir = self.dir.clone();
        let model = drive_model.to_owned();
        Box::pin(async move {
            tokio::task::spawn_blocking(move || {
                // 読んで書き換えて書く間の鍵。tmp 名が固定なので、置き場が複数あっても
                // ステージングと同じプロセス全体のパスごとの鍵を取る
                let path = dir.join(FILE);
                let lock = file_lock(&path);
                let _g = lock.lock().unwrap_or_else(|e| e.into_inner());
                let mut map = read_map(&path)?;
                map.insert(
                    model,
                    LearnedOffset {
                        offset,
                        method: method.as_str().to_owned(),
                        confidence,
                        learned_at: now_epoch(),
                    },
                );
                let bytes = serde_json::to_vec_pretty(&map).map_err(OffsetStoreError::new)?;
                std::fs::create_dir_all(&dir).map_err(OffsetStoreError::new)?;
                write_durable(&dir, FILE, &bytes).map_err(OffsetStoreError::new)
            })
            .await
            .map_err(joined)?
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn learn_then_learned_and_same_model_replaced() {
        let d = tempfile::tempdir().unwrap();
        let s = FileOffsetStore::new(d.path());
        assert_eq!(s.learned("DRIVE A").await.unwrap(), None);
        s.learn("DRIVE A", 667, OffsetMethod::Ctdb, 5)
            .await
            .unwrap();
        s.learn("DRIVE B", 6, OffsetMethod::AccurateRip, 3)
            .await
            .unwrap();
        assert_eq!(s.learned("DRIVE A").await.unwrap(), Some(667));
        s.learn("DRIVE A", 48, OffsetMethod::AccurateRip, 9)
            .await
            .unwrap();
        assert_eq!(s.learned("DRIVE A").await.unwrap(), Some(48));
        assert_eq!(s.learned("DRIVE B").await.unwrap(), Some(6));
        assert_eq!(s.learned("DRIVE C").await.unwrap(), None);
        // 別の置き場（再起動後）からも読める
        let again = FileOffsetStore::new(d.path());
        assert_eq!(again.learned("DRIVE A").await.unwrap(), Some(48));
        let map: BTreeMap<String, LearnedOffset> =
            serde_json::from_slice(&std::fs::read(d.path().join(DIR).join(FILE)).unwrap()).unwrap();
        assert_eq!(map.len(), 2);
        assert_eq!(map["DRIVE A"].method, "accuraterip");
        assert_eq!(map["DRIVE A"].confidence, 9);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn two_stores_learning_concurrently_keep_both() {
        let d = tempfile::tempdir().unwrap();
        let a = std::sync::Arc::new(FileOffsetStore::new(d.path()));
        let b = std::sync::Arc::new(FileOffsetStore::new(d.path()));
        let mut tasks = Vec::new();
        for i in 0..20 {
            let (a, b) = (a.clone(), b.clone());
            tasks.push(tokio::spawn(async move {
                a.learn(&format!("A{i}"), i, OffsetMethod::Ctdb, 1)
                    .await
                    .unwrap();
                b.learn(&format!("B{i}"), i, OffsetMethod::Ctdb, 1)
                    .await
                    .unwrap();
            }));
        }
        for t in tasks {
            t.await.unwrap();
        }
        for i in 0..20 {
            assert_eq!(a.learned(&format!("A{i}")).await.unwrap(), Some(i));
            assert_eq!(a.learned(&format!("B{i}")).await.unwrap(), Some(i));
        }
    }

    #[tokio::test]
    async fn corrupt_offsets_file_is_error() {
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(d.path().join(DIR)).unwrap();
        std::fs::write(d.path().join(DIR).join(FILE), b"{not json").unwrap();
        let s = FileOffsetStore::new(d.path());
        let e = s.learned("DRIVE A").await.unwrap_err().to_string();
        assert!(e.contains("offsets.json"), "{e}");
        assert!(e.contains("消すと AccurateRip の表からやり直します"), "{e}");
        // 学習も壊れたファイルを上書きしない
        assert!(s.learn("DRIVE A", 1, OffsetMethod::Ctdb, 1).await.is_err());
        assert_eq!(
            std::fs::read(d.path().join(DIR).join(FILE)).unwrap(),
            b"{not json"
        );
    }
}
