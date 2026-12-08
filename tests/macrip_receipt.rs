//! Mac の取り込みの受信記録 `rip.json` の読み書き（`import::macrip::receipt`。計画 5 Task 2）。
//! 一時ディレクトリの Inbox に本物の `RootDir` で書き、読み直して確かめる

#![cfg(target_os = "linux")]

use spindle::fsroot::RootDir;
use spindle::import::macrip::{
    read_receipt, receipt_dir, with_receipt, FileRecord, FileState, Generation, MacRipError,
    MacRipLocks, Receipt, RECEIPT_NAME, RECEIPT_VERSION,
};
use spindle_cd::sendproto::{content_sha256, ManifestFile, RipManifest};

const RIP: &str = "0123456789abcdef0123456789abcdef";
const TOC: &str = "0:20000:45000";
const NOW: i64 = 1_700_000_000;

fn manifest() -> RipManifest {
    let files = vec![
        ManifestFile {
            name: "01.flac".into(),
            size: 100,
            sha256: "a".repeat(64),
            pcm_md5: "b".repeat(32),
            samples: 20_000 * 588,
        },
        ManifestFile {
            name: "02.flac".into(),
            size: 200,
            sha256: "c".repeat(64),
            pcm_md5: "d".repeat(32),
            samples: 25_000 * 588,
        },
    ];
    RipManifest {
        rip_id: RIP.into(),
        toc: TOC.into(),
        content_sha256: content_sha256(TOC, &files),
        files,
    }
}

fn new_receipt() -> Receipt {
    let m = manifest();
    Receipt {
        version: RECEIPT_VERSION,
        rip_id: RIP.into(),
        device_uuid: "device-a".into(),
        content_sha256: m.content_sha256.clone(),
        created_at: NOW,
        updated_at: NOW,
        generations: vec![Generation {
            generation: 1,
            created_at: NOW,
            updated_at: NOW,
            files: m
                .files
                .iter()
                .map(|f| FileRecord {
                    name: f.name.clone(),
                    state: FileState::Receiving,
                })
                .collect(),
            manifest: m,
            publishing_to: None,
            published: None,
            rejected_at: None,
            abandoned_at: None,
        }],
        gone_at: None,
        seq: 0,
    }
}

fn inbox() -> (tempfile::TempDir, RootDir) {
    let dir = tempfile::tempdir().unwrap();
    let root = RootDir::open(dir.path()).unwrap();
    (dir, root)
}

#[test]
fn with_receipt_writes_atomically_and_survives_reread() {
    let (dir, inbox) = inbox();
    let locks = MacRipLocks::default();

    assert!(read_receipt(&inbox, RIP).unwrap().is_none());
    // 無いまま何もしなければ何も作らない
    with_receipt(&inbox, &locks, RIP, |r| {
        assert!(r.is_none());
        Ok(())
    })
    .unwrap();
    assert!(!dir.path().join(receipt_dir(RIP).unwrap().as_str()).exists());

    // 作る: seq は 1（f が付けた seq は無視する）
    with_receipt(&inbox, &locks, RIP, |r| {
        let mut n = new_receipt();
        n.seq = 99;
        *r = Some(n);
        Ok(())
    })
    .unwrap();
    let first = read_receipt(&inbox, RIP).unwrap().unwrap();
    assert_eq!(first.seq, 1);
    assert_eq!(first.generations[0].files.len(), 2);

    // 変える: seq が 1 上がり、読み直しても残る
    with_receipt(&inbox, &locks, RIP, |r| {
        let r = r.as_mut().unwrap();
        r.generations[0].files[0].state = FileState::Verified;
        r.updated_at = NOW + 1;
        Ok(())
    })
    .unwrap();
    let second = read_receipt(&inbox, RIP).unwrap().unwrap();
    assert_eq!(second.seq, 2);
    assert_eq!(second.generations[0].files[0].state, FileState::Verified);

    // 変えない呼び出しでは seq は上がらない（seq だけいじっても変化とみなさない）
    let seen = with_receipt(&inbox, &locks, RIP, |r| {
        let r = r.as_mut().unwrap();
        r.seq += 10;
        Ok(r.generations.len())
    })
    .unwrap();
    assert_eq!(seen, 1);
    assert_eq!(read_receipt(&inbox, RIP).unwrap().unwrap().seq, 2);

    // f が Err なら書かない
    let err = with_receipt(&inbox, &locks, RIP, |r| {
        r.as_mut().unwrap().updated_at = NOW + 99;
        Err::<(), _>(MacRipError::Generation)
    });
    assert!(matches!(err, Err(MacRipError::Generation)));
    let after = read_receipt(&inbox, RIP).unwrap().unwrap();
    assert_eq!(after, second);

    // 受信記録のディレクトリには rip.json だけが残る（tmp が残らない）
    let rdir = dir.path().join(receipt_dir(RIP).unwrap().as_str());
    let names: Vec<String> = std::fs::read_dir(&rdir)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    assert_eq!(names, vec![RECEIPT_NAME.to_string()]);

    // 新しい RootDir で開き直しても同じものが読める
    let reopened = RootDir::open(dir.path()).unwrap();
    assert_eq!(read_receipt(&reopened, RIP).unwrap().unwrap(), second);
}

#[test]
fn with_receipt_rejects_bad_ids_without_growing_locks() {
    let (_dir, inbox) = inbox();
    let locks = MacRipLocks::default();
    for bad in ["../x", "ABC", ""] {
        let r = with_receipt(&inbox, &locks, bad, |_| Ok(()));
        assert!(matches!(r, Err(MacRipError::BadRequest(_))));
        assert!(matches!(
            read_receipt(&inbox, bad),
            Err(MacRipError::BadRequest(_))
        ));
    }
    assert_eq!(locks.entries(), 0);
}

#[test]
fn with_receipt_does_not_delete_a_receipt() {
    let (_dir, inbox) = inbox();
    let locks = MacRipLocks::default();
    with_receipt(&inbox, &locks, RIP, |r| {
        *r = Some(new_receipt());
        Ok(())
    })
    .unwrap();
    let r = with_receipt(&inbox, &locks, RIP, |r| {
        *r = None;
        Ok(())
    });
    assert!(matches!(r, Err(MacRipError::BadRequest(_))));
    assert!(read_receipt(&inbox, RIP).unwrap().is_some());
}

#[test]
fn receipt_without_seq_reads_as_zero_and_other_rip_id_is_rejected() {
    let (dir, inbox) = inbox();
    let rdir = dir.path().join(receipt_dir(RIP).unwrap().as_str());
    std::fs::create_dir(&rdir).unwrap();
    let mut v = serde_json::to_value(new_receipt()).unwrap();
    v.as_object_mut().unwrap().remove("seq");
    std::fs::write(rdir.join(RECEIPT_NAME), serde_json::to_vec(&v).unwrap()).unwrap();
    assert_eq!(read_receipt(&inbox, RIP).unwrap().unwrap().seq, 0);

    // ディレクトリと中の rip_id が合わないものは読まない
    v["rip_id"] = serde_json::json!("ffffffffffffffffffffffffffffffff");
    std::fs::write(rdir.join(RECEIPT_NAME), serde_json::to_vec(&v).unwrap()).unwrap();
    assert!(matches!(
        read_receipt(&inbox, RIP),
        Err(MacRipError::Json(_))
    ));

    // 対応しない版は読まない
    let mut v = serde_json::to_value(new_receipt()).unwrap();
    v["version"] = serde_json::json!(2);
    std::fs::write(rdir.join(RECEIPT_NAME), serde_json::to_vec(&v).unwrap()).unwrap();
    assert!(matches!(
        read_receipt(&inbox, RIP),
        Err(MacRipError::Json(_))
    ));
}
