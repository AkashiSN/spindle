//! GC の Mac の取り込みの受信記録の区分（計画 5 Task 8）。
//! 受信途中の放置の破棄扱いと期限後の削除、公開先が Inbox から消えた件の印と期限後の削除、戻ったときの印の
//! 取り消し、壊れた受信記録の削除、計画の後に受信記録が変わったら何もしないことを固定する

#![cfg(target_os = "linux")]

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use tokio_util::sync::CancellationToken;

use spindle::config::UploadConfig;
use spindle::db::{now_epoch, Db};
use spindle::fsroot::RootDir;
use spindle::gc::{
    apply_macrip, execute_all, plan, plan_macrips, GcMacRips, GcRoots, MacRipGcReason,
    MacRipOutcome, Preview,
};
use spindle::import::macrip::{
    read_receipt, receipt_dir, with_receipt, FileRecord, FileState, Generation, MacRipLocks,
    Published, Receipt, RECEIPT_VERSION,
};
use spindle::media::artwork::ArtworkStore;
use spindle_cd::sendproto::{content_sha256, ManifestFile, RipManifest};

const DAY: i64 = 86_400;
const RETENTION_DAYS: u32 = 7;
const RIP: &str = "0123456789abcdef0123456789abcdef";
const TOC: &str = "0:20000:45000";

struct Env {
    dir: tempfile::TempDir,
    db: Arc<Db>,
    roots: Arc<GcRoots>,
    inbox: Arc<RootDir>,
    locks: MacRipLocks,
    cfg: UploadConfig,
    now: i64,
}

impl Env {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        for d in ["Library", "Archive", "Derived", "Inbox", "thumbs"] {
            std::fs::create_dir(dir.path().join(d)).unwrap();
        }
        let db = Arc::new(Db::open(&dir.path().join("spindle.db")).unwrap());
        let inbox = Arc::new(RootDir::open(&dir.path().join("Inbox")).unwrap());
        let locks = MacRipLocks::default();
        let cfg = UploadConfig {
            stale_days: 30,
            ..UploadConfig::default()
        };
        let roots = Arc::new(GcRoots {
            library: Arc::new(RootDir::open(&dir.path().join("Library")).unwrap()),
            archive: Arc::new(RootDir::open(&dir.path().join("Archive")).unwrap()),
            derived: Arc::new(RootDir::open(&dir.path().join("Derived")).unwrap()),
            artwork: Arc::new(ArtworkStore::new(dir.path().join("thumbs"))),
            inbox: Some(Arc::clone(&inbox)),
            uploads: None,
            macrips: Some(GcMacRips {
                locks: locks.clone(),
                cfg: cfg.clone(),
            }),
        });
        Self {
            dir,
            db,
            roots,
            inbox,
            locks,
            cfg,
            now: now_epoch(),
        }
    }

    fn inbox_path(&self) -> PathBuf {
        self.dir.path().join("Inbox")
    }

    fn receipt_path(&self, rip_id: &str) -> PathBuf {
        self.inbox_path()
            .join(receipt_dir(rip_id).unwrap().as_str())
    }

    fn put_receipt(&self, r: Receipt) {
        let id = r.rip_id.clone();
        with_receipt(&self.inbox, &self.locks, &id, |cur| {
            *cur = Some(r);
            Ok(())
        })
        .unwrap();
    }

    fn update(&self, rip_id: &str, f: impl FnOnce(&mut Receipt)) {
        with_receipt(&self.inbox, &self.locks, rip_id, |cur| {
            f(cur.as_mut().unwrap());
            Ok(())
        })
        .unwrap();
    }

    fn receipt(&self, rip_id: &str) -> Option<Receipt> {
        read_receipt(&self.inbox, rip_id).unwrap()
    }

    fn plan_at(&self, now: i64) -> Vec<spindle::gc::PlannedMacRip> {
        plan_macrips(&self.inbox, &self.cfg, RETENTION_DAYS, now).unwrap()
    }

    fn apply(&self, p: &spindle::gc::PlannedMacRip, now: i64) -> MacRipOutcome {
        apply_macrip(&self.inbox, &self.locks, p, now).unwrap()
    }
}

fn manifest(rip_id: &str) -> RipManifest {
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
        rip_id: rip_id.into(),
        toc: TOC.into(),
        content_sha256: content_sha256(TOC, &files),
        files,
    }
}

fn generation(rip_id: &str, n: u32, updated_at: i64) -> Generation {
    let m = manifest(rip_id);
    Generation {
        generation: n,
        created_at: updated_at,
        updated_at,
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
    }
}

fn receipt(rip_id: &str, gens: Vec<Generation>) -> Receipt {
    let m = manifest(rip_id);
    let at = gens.iter().map(|g| g.updated_at).max().unwrap_or(0);
    Receipt {
        version: RECEIPT_VERSION,
        rip_id: rip_id.into(),
        device_uuid: "device-a".into(),
        content_sha256: m.content_sha256,
        created_at: at,
        updated_at: at,
        generations: gens,
        gone_at: None,
        seq: 0,
    }
}

fn published(rip_id: &str, n: u32, rel_dir: &str, at: i64) -> Generation {
    let mut g = generation(rip_id, n, at);
    for f in &mut g.files {
        f.state = FileState::Verified;
    }
    g.published = Some(Published {
        rel_dir: rel_dir.into(),
        published_at: at,
        target_confirmed: true,
    });
    g
}

/// ファイルを置く（親も作る）
fn put(p: &Path, bytes: &[u8]) {
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, bytes).unwrap();
}

/// mtime を `age_secs` 前にする（ディレクトリにも使う）
fn set_age(p: &Path, age_secs: i64) {
    let t = SystemTime::now() - Duration::from_secs(age_secs.max(0) as u64);
    std::fs::File::open(p).unwrap().set_modified(t).unwrap();
}

fn reasons(plan: &[spindle::gc::PlannedMacRip]) -> Vec<(String, MacRipGcReason)> {
    plan.iter()
        .map(|p| (p.dir.clone(), p.reason.clone()))
        .collect()
}

fn dir_name(rip_id: &str) -> String {
    receipt_dir(rip_id).unwrap().as_str().to_owned()
}

#[test]
fn stale_receiving_is_marked_then_removed_after_retention() {
    let env = Env::new();
    env.put_receipt(receipt(RIP, vec![generation(RIP, 1, env.now - 31 * DAY)]));
    let part = env.receipt_path(RIP).join("g1/01.flac.part");
    put(&part, b"12345");

    // 公開の途中（publishing_to）の世代は、どれほど古くても破棄扱いにしない
    let publishing = "11111111111111111111111111111111";
    let mut g = generation(publishing, 1, env.now - 90 * DAY);
    g.publishing_to = Some("CD/Artist/Album".into());
    env.put_receipt(receipt(publishing, vec![g]));
    // 期限前の受信中も触らない
    let fresh = "22222222222222222222222222222222";
    env.put_receipt(receipt(
        fresh,
        vec![generation(fresh, 1, env.now - 29 * DAY)],
    ));

    let plan = env.plan_at(env.now);
    assert_eq!(
        reasons(&plan),
        vec![(dir_name(RIP), MacRipGcReason::MarkStale { generation: 1 })]
    );
    assert_eq!(plan[0].bytes, 0);
    assert_eq!(env.apply(&plan[0], env.now), MacRipOutcome::Marked);
    let r = env.receipt(RIP).unwrap();
    assert_eq!(r.latest().unwrap().abandoned_at, Some(env.now));
    assert!(part.exists(), "印を付けるだけで消さない");

    // 期限前は消さない（時刻を進めると fresh も放置になるので RIP だけを見る）
    let only_rip = |plan: Vec<spindle::gc::PlannedMacRip>| -> Vec<_> {
        plan.into_iter()
            .filter(|p| p.dir == dir_name(RIP))
            .collect()
    };
    assert!(only_rip(env.plan_at(env.now + 6 * DAY)).is_empty());

    // 破棄扱いから retention 経った → 最後の世代なので受信記録ごと消す
    let later = env.now + 8 * DAY;
    let plan = only_rip(env.plan_at(later));
    assert_eq!(
        reasons(&plan),
        vec![(dir_name(RIP), MacRipGcReason::Abandoned { generation: 1 })]
    );
    assert!(plan[0].bytes >= 5);
    assert!(matches!(env.apply(&plan[0], later), MacRipOutcome::Deleted(b) if b >= 5));
    assert!(!env.receipt_path(RIP).exists(), "受信記録ごと消える");
    assert!(env.receipt(publishing).is_some());
    assert!(env.receipt(fresh).is_some());
}

#[test]
fn abandoned_older_generation_is_dropped_keeping_latest() {
    let env = Env::new();
    let mut g1 = generation(RIP, 1, env.now - 50 * DAY);
    g1.abandoned_at = Some(env.now - 10 * DAY);
    let g2 = generation(RIP, 2, env.now - DAY);
    env.put_receipt(receipt(RIP, vec![g1, g2]));
    put(&env.receipt_path(RIP).join("g1/01.flac.part"), b"old");
    put(&env.receipt_path(RIP).join("g2/01.flac.part"), b"new");

    let plan = env.plan_at(env.now);
    assert_eq!(
        reasons(&plan),
        vec![(dir_name(RIP), MacRipGcReason::Abandoned { generation: 1 })]
    );
    assert_eq!(env.apply(&plan[0], env.now), MacRipOutcome::Deleted(3));
    assert!(!env.receipt_path(RIP).join("g1").exists());
    assert!(env.receipt_path(RIP).join("g2/01.flac.part").exists());
    let r = env.receipt(RIP).unwrap();
    assert_eq!(
        r.generations
            .iter()
            .map(|g| g.generation)
            .collect::<Vec<_>>(),
        vec![2]
    );
}

#[tokio::test]
async fn published_receipt_removed_after_dir_gone_and_retention() {
    let env = Env::new();
    let rel = "CD/Artist/Album";
    env.put_receipt(receipt(
        RIP,
        vec![published(RIP, 1, rel, env.now - 20 * DAY)],
    ));
    let target = env.inbox_path().join(rel);
    put(&target.join("01.flac"), b"flac");

    // Inbox にある間は何もしない
    let p = plan(
        &env.db,
        &env.roots,
        i64::from(RETENTION_DAYS) * DAY,
        env.now,
    )
    .await
    .unwrap();
    assert!(p.macrips.is_empty(), "{:?}", p.macrips);

    // Inbox から消えた → 印だけ（GC 全体の経路で）
    std::fs::remove_dir_all(&target).unwrap();
    let p = plan(
        &env.db,
        &env.roots,
        i64::from(RETENTION_DAYS) * DAY,
        env.now,
    )
    .await
    .unwrap();
    assert_eq!(
        reasons(&p.macrips),
        vec![(dir_name(RIP), MacRipGcReason::MarkGone)]
    );
    let preview = Preview::of(&p);
    assert_eq!(preview.macrips.count, 1);
    assert!(preview.macrips.sample[0].contains("消す予定に入れる"));
    let s = execute_all(&env.db, &env.roots, &p, &CancellationToken::new(), None)
        .await
        .unwrap();
    assert_eq!(s.macrips.marked, 1, "{:?}", s.macrips);
    assert_eq!(s.macrips.deleted, 0);
    let gone_at = env.receipt(RIP).unwrap().gone_at.unwrap();
    assert!(gone_at >= env.now);

    // 期限前は消さない
    assert!(env.plan_at(gone_at + 6 * DAY).is_empty());

    // gone_at から retention → 受信記録のディレクトリを消す
    let later = gone_at + 8 * DAY;
    let p = plan(&env.db, &env.roots, i64::from(RETENTION_DAYS) * DAY, later)
        .await
        .unwrap();
    assert_eq!(
        reasons(&p.macrips),
        vec![(dir_name(RIP), MacRipGcReason::Gone)]
    );
    let s = execute_all(&env.db, &env.roots, &p, &CancellationToken::new(), None)
        .await
        .unwrap();
    assert_eq!(s.macrips.deleted, 1, "{:?}", s.macrips);
    assert!(s.macrips.bytes > 0);
    assert!(!env.receipt_path(RIP).exists());
    assert!(env.receipt(RIP).is_none());
}

#[test]
fn returning_dir_clears_gone_at() {
    let env = Env::new();
    let rel = "CD/Artist/Album";
    let mut r = receipt(RIP, vec![published(RIP, 1, rel, env.now - 20 * DAY)]);
    r.gone_at = Some(env.now - 10 * DAY);
    env.put_receipt(r);
    put(&env.inbox_path().join(rel).join("01.flac"), b"flac");

    // 期限が来ていても、公開先が戻っていれば消さずに印を外す
    let plan = env.plan_at(env.now);
    assert_eq!(
        reasons(&plan),
        vec![(dir_name(RIP), MacRipGcReason::MarkGone)]
    );
    assert!(plan[0].label().contains("外す"), "{}", plan[0].label());
    assert_eq!(env.apply(&plan[0], env.now), MacRipOutcome::Marked);
    assert_eq!(env.receipt(RIP).unwrap().gone_at, None);
    assert!(env.plan_at(env.now + 30 * DAY).is_empty());

    // 消えた印の後に送り直して受信中になった件も印を外す（受信中の受信記録を Gone で消さない）
    let other = "33333333333333333333333333333333";
    let mut r = receipt(
        other,
        vec![
            published(other, 1, "CD/X/Y", env.now - 20 * DAY),
            generation(other, 2, env.now - DAY),
        ],
    );
    r.gone_at = Some(env.now - 10 * DAY);
    env.put_receipt(r);
    let plan = env.plan_at(env.now);
    assert_eq!(
        reasons(&plan),
        vec![(dir_name(other), MacRipGcReason::MarkGone)]
    );
    assert_eq!(env.apply(&plan[0], env.now), MacRipOutcome::Marked);
    assert_eq!(env.receipt(other).unwrap().gone_at, None);
}

#[test]
fn broken_receipt_removed_after_retention() {
    let env = Env::new();
    // JSON として壊れた rip.json
    let broken = "44444444444444444444444444444444";
    let bdir = env.receipt_path(broken);
    put(&bdir.join("rip.json"), b"{not json");
    put(&bdir.join("g1/01.flac.part"), b"123");
    set_age(&bdir.join("g1"), 9 * DAY);
    set_age(&bdir, 9 * DAY);
    // rip.json の無いディレクトリ（作った直後に止まった）
    let empty = "55555555555555555555555555555555";
    let edir = env.receipt_path(empty);
    std::fs::create_dir_all(edir.join("g1")).unwrap();
    set_age(&edir, 9 * DAY);
    // 期限前の壊れたもの
    let recent = "66666666666666666666666666666666";
    put(&env.receipt_path(recent).join("rip.json"), b"");
    // 新しい版（読めないが壊れてはいない）は消さない
    let newer = "77777777777777777777777777777777";
    let ndir = env.receipt_path(newer);
    put(&ndir.join("rip.json"), br#"{"version": 99}"#);
    set_age(&ndir, 9 * DAY);
    // 名前が不正なものは触らない
    let bad = env.inbox_path().join(".spindle-macrip-NOTANID");
    std::fs::create_dir_all(&bad).unwrap();
    set_age(&bad, 9 * DAY);

    let plan = env.plan_at(env.now);
    assert_eq!(
        reasons(&plan),
        vec![
            (dir_name(broken), MacRipGcReason::Broken),
            (dir_name(empty), MacRipGcReason::Broken),
        ]
    );
    for p in &plan {
        assert!(matches!(env.apply(p, env.now), MacRipOutcome::Deleted(_)));
    }
    assert!(!bdir.exists());
    assert!(!edir.exists());
    assert!(env.receipt_path(recent).exists());
    assert!(ndir.join("rip.json").exists());
    assert!(bad.exists());
}

#[test]
fn changed_receipt_between_plan_and_apply_is_skipped() {
    let env = Env::new();
    env.put_receipt(receipt(RIP, vec![generation(RIP, 1, env.now - 31 * DAY)]));

    // 放置の印: 計画の後にチャンクが届いた（updated_at が進み seq が上がる）→ 何もしない
    let plan = env.plan_at(env.now);
    assert_eq!(
        reasons(&plan),
        vec![(dir_name(RIP), MacRipGcReason::MarkStale { generation: 1 })]
    );
    env.update(RIP, |r| {
        r.updated_at = env.now;
        r.latest_mut().unwrap().updated_at = env.now;
    });
    assert!(matches!(
        env.apply(&plan[0], env.now),
        MacRipOutcome::Skipped(_)
    ));
    assert_eq!(
        env.receipt(RIP).unwrap().latest().unwrap().abandoned_at,
        None
    );

    // 計画の後に公開の途中（publishing_to）になった → 何もしない
    env.update(RIP, |r| {
        r.latest_mut().unwrap().updated_at = env.now - 31 * DAY;
    });
    let plan = env.plan_at(env.now);
    assert_eq!(plan.len(), 1);
    env.update(RIP, |r| {
        r.latest_mut().unwrap().publishing_to = Some("CD/A/B".into());
    });
    assert!(matches!(
        env.apply(&plan[0], env.now),
        MacRipOutcome::Skipped(_)
    ));
    assert_eq!(
        env.receipt(RIP).unwrap().latest().unwrap().abandoned_at,
        None
    );

    // 消す予定: 計画の後に公開先が戻った（受信記録は変わらない）→ 消さない
    let other = "88888888888888888888888888888888";
    let rel = "CD/Other/Album";
    let mut r = receipt(other, vec![published(other, 1, rel, env.now - 20 * DAY)]);
    r.gone_at = Some(env.now - 10 * DAY);
    env.put_receipt(r);
    let plan = env.plan_at(env.now);
    assert_eq!(
        reasons(&plan),
        vec![(dir_name(other), MacRipGcReason::Gone)]
    );
    put(&env.inbox_path().join(rel).join("01.flac"), b"flac");
    assert!(matches!(
        env.apply(&plan[0], env.now),
        MacRipOutcome::Skipped(_)
    ));
    assert!(env.receipt(other).is_some());

    // 壊れた受信記録: 計画の後に begin が rip.json を書いた → 消さない
    let broken = "99999999999999999999999999999999";
    let bdir = env.receipt_path(broken);
    std::fs::create_dir_all(bdir.join("g1")).unwrap();
    set_age(&bdir, 9 * DAY);
    let plan: Vec<_> = env
        .plan_at(env.now)
        .into_iter()
        .filter(|p| p.dir == dir_name(broken))
        .collect();
    assert_eq!(plan.len(), 1);
    env.put_receipt(receipt(broken, vec![generation(broken, 1, env.now)]));
    assert!(matches!(
        env.apply(&plan[0], env.now),
        MacRipOutcome::Skipped(_)
    ));
    assert!(env.receipt(broken).is_some());
}
