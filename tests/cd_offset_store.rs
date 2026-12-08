//! 学習したオフセットの DB の保存先（`cd::rip::DbOffsetStore`。D-83）。吸い出しの中核
//! （`spindle-cd` の `rip_core`）はこれを `OffsetStore` として使う。`Db` は WAL のファイル DB しか
//! 開けないので、一時ディレクトリの DB にマイグレーションを流して作る

use std::sync::Arc;

use spindle::cd::rip::{DbOffsetStore, OffsetMethod, OffsetStore, RipCoreError, RipJobError};
use spindle::db::Db;

fn store() -> (tempfile::TempDir, DbOffsetStore) {
    let dir = tempfile::tempdir().unwrap();
    let db = Arc::new(Db::open(&dir.path().join("spindle.db")).unwrap());
    (dir, DbOffsetStore { db })
}

#[tokio::test]
async fn db_offset_store_round_trips() {
    let (_dir, store) = store();
    assert_eq!(store.learned("TEST DRIVE").await.unwrap(), None);
    store
        .learn("TEST DRIVE", 667, OffsetMethod::Ctdb, 7)
        .await
        .unwrap();
    assert_eq!(store.learned("TEST DRIVE").await.unwrap(), Some(667));
    // 同じ型番は最後の値で置き換える。別の型番は別
    store
        .learn("TEST DRIVE", 6, OffsetMethod::AccurateRip, 3)
        .await
        .unwrap();
    assert_eq!(store.learned("TEST DRIVE").await.unwrap(), Some(6));
    assert_eq!(store.learned("OTHER DRIVE").await.unwrap(), None);
    let row = store
        .db
        .read(|c| spindle::db::drive_offsets::get(c, "TEST DRIVE"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!((row.method.as_str(), row.confidence), ("accuraterip", 3));
}

/// DB の失敗は中核では `Offsets`、ジョブでは切り出す前と同じ `Db`（吸い出しを止める）
#[tokio::test]
async fn db_offset_store_failure_maps_back_to_db_error() {
    let (_dir, store) = store();
    store
        .db
        .write(|c| Ok(c.execute("DROP TABLE drive_offsets", [])?))
        .await
        .unwrap();
    let err = store.learned("TEST DRIVE").await.unwrap_err();
    let text = err.to_string();
    let job: RipJobError = RipCoreError::Offsets(err).into();
    assert!(matches!(job, RipJobError::Db(_)), "{job:?}");
    assert_eq!(job.to_string(), text);
    let err = store
        .learn("TEST DRIVE", 6, OffsetMethod::Ctdb, 1)
        .await
        .unwrap_err();
    let job: RipJobError = RipCoreError::Offsets(err).into();
    assert!(matches!(job, RipJobError::Db(_)), "{job:?}");
}
