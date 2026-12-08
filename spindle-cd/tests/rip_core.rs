//! 吸い出しの中核（`rip::rip_core`。SPEC §7.2、D-83）。DB を使わず、オフセットの保存は
//! メモリの `OffsetStore` で確かめる（本体は `DbOffsetStore`。配置までの試験は本体の `tests/cd_rip_job.rs`）

mod support;

use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

use tokio_util::sync::CancellationToken;

use spindle_cd::offset::DriveOffset;
use spindle_cd::rip::{
    rip_core, OffsetMethod, RipCoreEnv, RipCoreError, RipOutcome, RipPhase, RipProgress,
};
use spindle_cd::riplog::OffsetSource;
use spindle_cd::verify::Outcome;

use support::*;

struct Fixture {
    dir: tempfile::TempDir,
    store: Arc<MemStore>,
    lookup: Arc<FakeLookup>,
    env: RipCoreEnv,
}

fn fixture(reads: Vec<Vec<u8>>, store: MemStore) -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let t = truth();
    let store = Arc::new(store);
    let lookup = Arc::new(FakeLookup {
        ctdb: Some(vec![ctdb_entry(&t).unwrap()]),
        ar: Some(Vec::new()),
        syndromes: None,
        table: None,
        table_calls: Default::default(),
    });
    let env = RipCoreEnv {
        reader: Arc::new(FakeReader::new(reads)),
        lookup: lookup.clone(),
        drive: Arc::new(FakeDrive {
            toc: toc().unwrap(),
        }),
        offsets: store.clone(),
        drive_offset: DriveOffset::Auto,
        retries: 2,
        device: "/dev/sr0".into(),
        tmp_dir: dir.path().join("tmp"),
        encoder_label: "flac -5 --verify".into(),
    };
    Fixture {
        dir,
        store,
        lookup,
        env,
    }
}

type Seen = Arc<Mutex<Vec<RipProgress>>>;

async fn run(f: &Fixture) -> (Result<RipOutcome, RipCoreError>, Seen) {
    let seen: Seen = Arc::new(Mutex::new(Vec::new()));
    let s = Arc::clone(&seen);
    let r = rip_core(
        &f.env,
        &toc().unwrap(),
        1,
        Arc::new(move |p| s.lock().unwrap().push(p)),
        CancellationToken::new(),
    )
    .await;
    (r, seen)
}

fn pcm_files(f: &Fixture) -> Vec<String> {
    let Ok(dir) = std::fs::read_dir(f.dir.path().join("tmp")) else {
        return Vec::new();
    };
    dir.map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n.ends_with(".pcm"))
        .collect()
}

/// 学習前のドライブ: 照合で見つかったずれを当て、OffsetStore に型番ごとに覚えさせる
#[tokio::test]
async fn rip_core_learns_offset_through_store() {
    let t = truth();
    let f = fixture(vec![bytes(&delayed(&t, 6))], MemStore::default());
    let (r, seen) = run(&f).await;
    let out = r.unwrap();
    let report = &out.report;
    assert_eq!(report.read_offset, 6);
    assert_eq!(report.offset_source, OffsetSource::Detected);
    assert_eq!(report.attempts, 1);
    assert_eq!(report.drive.as_deref(), Some(DRIVE));
    assert_eq!(report.device, "/dev/sr0");
    assert_eq!(report.encoder, "flac -5 --verify");
    let ctdb = report.ctdb.clone().unwrap();
    assert_eq!((ctdb.outcome, ctdb.offset), (Outcome::Verified, 0));
    assert!(ctdb.tracks.iter().all(|t| t.matched));
    // 当てた後の CRC は正しいデータの CRC（オフセット 0）
    let want = table(&t).unwrap();
    for (i, c) in report.crcs.iter().enumerate() {
        assert_eq!(c.ctdb, want.ctdb_track(i, 0).unwrap());
    }
    let learns = f.store.learns.lock().unwrap().clone();
    assert_eq!(learns.len(), 1, "{learns:?}");
    assert_eq!(
        (learns[0].0.as_str(), learns[0].1, learns[0].2),
        (DRIVE, 6, OffsetMethod::Ctdb)
    );
    // 表は引いた（学習値が無いので）
    assert_eq!(f.lookup.table_calls.load(Ordering::SeqCst), 1);
    // 返した PCM はずれを当てたもの: 先頭は正しいデータ、末尾の 6 サンプルは無音
    let pcm = std::fs::read(out.pcm.path()).unwrap();
    let want_bytes = bytes(&t);
    assert_eq!(pcm.len(), want_bytes.len());
    let tail = 6 * 4;
    assert_eq!(
        &pcm[..pcm.len() - tail],
        &want_bytes[..want_bytes.len() - tail]
    );
    assert!(pcm[pcm.len() - tail..].iter().all(|&b| b == 0));
    // 作業ファイルは返した 1 本だけ残り、それも drop で消える
    assert_eq!(pcm_files(&f).len(), 1, "{:?}", pcm_files(&f));
    // 進捗: 読み取り → 照合。エンコード・配置は呼び出し側
    let phases: Vec<RipPhase> = seen.lock().unwrap().iter().map(|p| p.phase).collect();
    assert_eq!(phases.first(), Some(&RipPhase::Read));
    assert!(phases.contains(&RipPhase::Verify));
    assert!(!phases.contains(&RipPhase::Encode));
    assert!(seen.lock().unwrap().iter().all(|p| p.disc_no == 1));
    drop(out);
    assert!(pcm_files(&f).is_empty(), "{:?}", pcm_files(&f));
}

/// 学習済みの値があればそれで当て、ドライブ表は引かない
#[tokio::test]
async fn rip_core_uses_learned_offset_first() {
    let t = truth();
    let store = MemStore {
        learned: Mutex::new(Some(6)),
        ..MemStore::default()
    };
    let f = fixture(vec![bytes(&delayed(&t, 6))], store);
    let out = run(&f).await.0.unwrap();
    assert_eq!(
        (out.report.read_offset, out.report.offset_source),
        (6, OffsetSource::Learned)
    );
    assert_eq!(out.report.ctdb.clone().unwrap().outcome, Outcome::Verified);
    assert_eq!(f.lookup.table_calls.load(Ordering::SeqCst), 0);
}

/// 手動指定のオフセットは当てるが、学習値を読まず、覚えもしない
#[tokio::test]
async fn rip_core_manual_offset_does_not_touch_store() {
    let t = truth();
    let store = MemStore {
        fail: true,
        ..MemStore::default()
    };
    let mut f = fixture(vec![bytes(&delayed(&t, 6))], store);
    f.env.drive_offset = DriveOffset::Samples(6);
    let out = run(&f).await.0.unwrap();
    assert_eq!(
        (out.report.read_offset, out.report.offset_source),
        (6, OffsetSource::Manual)
    );
    assert_eq!(f.lookup.table_calls.load(Ordering::SeqCst), 0);
}

/// 保存先の失敗は吸い出しを止める（本体の DB の失敗と同じ扱い）
#[tokio::test]
async fn rip_core_stops_when_store_fails() {
    let t = truth();
    let store = MemStore {
        fail: true,
        ..MemStore::default()
    };
    let f = fixture(vec![bytes(&delayed(&t, 6))], store);
    let err = run(&f).await.0.err().unwrap();
    assert!(matches!(err, RipCoreError::Offsets(_)), "{err:?}");
    assert_eq!(err.to_string(), "保存先が壊れている");
    assert!(pcm_files(&f).is_empty(), "{:?}", pcm_files(&f));
}

/// 読めるが書けない保存先（学習の書き込みの失敗）でも吸い出しは止まる
#[tokio::test]
async fn rip_core_stops_when_store_learn_fails() {
    let t = truth();
    let store = MemStore {
        fail_learn: true,
        ..MemStore::default()
    };
    let f = fixture(vec![bytes(&delayed(&t, 6))], store);
    let err = run(&f).await.0.err().unwrap();
    assert!(matches!(err, RipCoreError::Offsets(_)), "{err:?}");
    assert!(f.store.learns.lock().unwrap().is_empty());
    assert!(pcm_files(&f).is_empty(), "{:?}", pcm_files(&f));
}

/// CTDB の照会が失敗した盤: その手法は「照会しなかった」になり、失敗の理由が記録に残る
#[tokio::test]
async fn rip_core_records_lookup_failures() {
    use spindle_cd::riplog::{LookupFailure, LookupKind};
    let t = truth();
    let mut f = fixture(vec![bytes(&t)], MemStore::default());
    f.env.lookup = Arc::new(FakeLookup {
        ctdb: None,
        ar: Some(Vec::new()),
        syndromes: None,
        table: None,
        table_calls: Default::default(),
    });
    let report = run(&f).await.0.unwrap().report;
    assert!(report.ctdb.is_none());
    assert!(report.accuraterip.is_some());
    assert_eq!(report.lookup_failures.len(), 1);
    let LookupFailure { kind, error } = &report.lookup_failures[0];
    assert_eq!(*kind, LookupKind::Ctdb);
    assert!(error.contains("503"), "{error}");
    assert!(report.origin.is_none());
}
