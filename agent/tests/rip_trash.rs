//! 取り込んだ盤の削除待ち（TrashStore）
use std::path::Path;

use spindle_agent::rips::store::{DiscId, DiscRecord, Listed, NewDisc, StagingStore};
use spindle_agent::rips::trash::{
    purge_at, TrashError, TrashKey, TrashListed, TrashReason, TrashStore,
};
use spindle_cd::device::DiscIds;
use spindle_cd::toc::Toc;
use tempfile::TempDir;

const DAY: i64 = 86_400;

struct Rig {
    _dir: TempDir,
    store: StagingStore,
    trash: TrashStore,
}

fn rig() -> Rig {
    let dir = tempfile::tempdir().unwrap();
    Rig {
        store: StagingStore::new(dir.path()),
        trash: TrashStore::new(dir.path()),
        _dir: dir,
    }
}

/// 世代 `a1/` を確定済みの盤（`a1/` に 1 ファイル、アルバム名つきの下書き）
fn make_disc(r: &Rig) -> DiscRecord {
    let toc = Toc::from_audio_sample_counts([750 * 588, 1500 * 588]).unwrap();
    let mut rec = r
        .store
        .create(NewDisc {
            toc,
            ids: DiscIds::default(),
            drive_model: None,
            host: "test-mac".into(),
            now: 10,
        })
        .unwrap();
    let (g, dir) = r.store.begin_generation(&rec).unwrap();
    std::fs::write(dir.join("rip.log"), b"0123456789").unwrap();
    r.store.commit_generation(&mut rec, g, &|_| false).unwrap();
    r.store
        .update_draft(&rec.id, |d| {
            d.metadata.album = "Album".into();
            d.metadata.album_artist = "Artist".into();
            Ok(())
        })
        .unwrap();
    rec
}

fn ok_keys(t: &TrashStore) -> Vec<TrashKey> {
    t.list()
        .unwrap()
        .into_iter()
        .filter_map(|l| match l {
            TrashListed::Ok { key, .. } => Some(key),
            TrashListed::Broken { .. } => None,
        })
        .collect()
}

fn allow(_: &DiscRecord) -> Result<(), String> {
    Ok(())
}

fn dir_total(p: &Path) -> u64 {
    let mut s = 0;
    for e in std::fs::read_dir(p).unwrap() {
        let e = e.unwrap();
        let m = e.metadata().unwrap();
        if m.is_dir() {
            s += dir_total(&e.path());
        } else if e.file_name() != "trash.json" {
            s += m.len();
        }
    }
    s
}

#[test]
fn move_then_list_shows_note_and_disc_is_gone_from_store() {
    let r = rig();
    let rec = make_disc(&r);
    let bytes = dir_total(&r.store.disc_dir(&rec.id));
    let key = r
        .trash
        .move_disc(&r.store, &rec.id, TrashReason::Placed, 1000, allow)
        .unwrap();
    assert_eq!(key.as_str(), format!("{}-1000", rec.id));
    assert!(r.store.list().unwrap().is_empty());
    let l = r.trash.list().unwrap();
    assert_eq!(l.len(), 1);
    let TrashListed::Ok { key: k, note } = &l[0] else {
        panic!("{l:?}")
    };
    assert_eq!(k, &key);
    assert_eq!(note.reason, TrashReason::Placed);
    assert_eq!(note.album, "Album");
    assert_eq!(note.album_artist, "Artist");
    assert_eq!(note.rip_id, rec.rip_id);
    assert_eq!(note.bytes, bytes);
    assert_eq!(note.trashed_at, 1000);
}

#[test]
fn move_includes_all_generations_and_abandoned_dirs() {
    let r = rig();
    let rec = make_disc(&r);
    let d = r.store.disc_dir(&rec.id);
    std::fs::create_dir(d.join("a2")).unwrap();
    std::fs::write(d.join("a2/x"), b"x").unwrap();
    std::fs::create_dir(d.join("abandoned-a3-1")).unwrap();
    let key = r
        .trash
        .move_disc(&r.store, &rec.id, TrashReason::Discarded, 5, allow)
        .unwrap();
    let t = r.trash.key_dir(&key);
    for p in [
        "a1",
        "a2/x",
        "abandoned-a3-1",
        "draft.json",
        "disc.json",
        "tmp",
    ] {
        assert!(t.join(p).exists(), "{p}");
    }
    assert!(!d.exists());
}

#[test]
fn move_refused_by_guard_leaves_disc_in_place() {
    let r = rig();
    let rec = make_disc(&r);
    let e = r
        .trash
        .move_disc(&r.store, &rec.id, TrashReason::Placed, 5, |_| {
            Err("まだ".into())
        })
        .unwrap_err();
    assert!(matches!(e, TrashError::Refused(m) if m == "まだ"));
    let d = r.store.disc_dir(&rec.id);
    assert!(d.join("disc.json").exists());
    assert!(!d.join("trash.json").exists());
    assert!(!r.trash.root().exists());
}

#[test]
fn move_missing_disc_is_not_found() {
    let r = rig();
    let id = DiscId::parse("0123456789abcdef").unwrap();
    let e = r
        .trash
        .move_disc(&r.store, &id, TrashReason::Placed, 5, allow)
        .unwrap_err();
    assert!(matches!(e, TrashError::NotFound));
}

#[test]
fn same_second_gets_suffix() {
    let r = rig();
    let rec = make_disc(&r);
    // 先に同名の項目があれば -2 になる
    std::fs::create_dir_all(r.trash.root().join(format!("{}-7", rec.id))).unwrap();
    let k = r
        .trash
        .move_disc(&r.store, &rec.id, TrashReason::Placed, 7, allow)
        .unwrap();
    assert_eq!(k.as_str(), format!("{}-7-2", rec.id));
}

#[test]
fn restore_puts_disc_back_with_keep_rip_id() {
    let r = rig();
    let rec = make_disc(&r);
    let key = r
        .trash
        .move_disc(&r.store, &rec.id, TrashReason::Placed, 5, allow)
        .unwrap();
    let id = r.trash.restore(&r.store, &key).unwrap();
    assert_eq!(id, rec.id);
    let back = r.store.load(&rec.id).unwrap();
    assert_eq!(back.keep_rip_id, Some(rec.rip_id.clone()));
    assert!(r.trash.list().unwrap().is_empty());
    assert!(!r.store.disc_dir(&rec.id).join("trash.json").exists());
    assert!(r.store.disc_dir(&rec.id).join("a1/rip.log").exists());
}

#[test]
fn restore_conflict_when_id_exists() {
    let r = rig();
    let rec = make_disc(&r);
    let key = r
        .trash
        .move_disc(&r.store, &rec.id, TrashReason::Placed, 5, allow)
        .unwrap();
    std::fs::create_dir(r.store.disc_dir(&rec.id)).unwrap();
    let e = r.trash.restore(&r.store, &key).unwrap_err();
    assert!(matches!(e, TrashError::Conflict));
    assert!(r.trash.key_dir(&key).join("disc.json").exists());
    assert!(r.store.disc_dir(&rec.id).exists());
}

#[test]
fn restore_missing_is_not_found() {
    let r = rig();
    let key = TrashKey::parse("0123456789abcdef-5").unwrap();
    assert!(matches!(
        r.trash.restore(&r.store, &key),
        Err(TrashError::NotFound)
    ));
}

#[test]
fn purge_removes_only_expired() {
    let r = rig();
    let a = make_disc(&r);
    let b = make_disc(&r);
    let now = 100 * DAY;
    let ka = r
        .trash
        .move_disc(&r.store, &a.id, TrashReason::Placed, now - 7 * DAY, allow)
        .unwrap();
    let kb = r
        .trash
        .move_disc(
            &r.store,
            &b.id,
            TrashReason::Placed,
            now - 7 * DAY + 1,
            allow,
        )
        .unwrap();
    let gone = r.trash.purge_expired(now, 7).unwrap();
    assert_eq!(gone, vec![ka.clone()]);
    assert_eq!(ok_keys(&r.trash), vec![kb]);
    assert!(!r.trash.key_dir(&ka).exists());
    assert_eq!(purge_at(10, 0), 10 + DAY);
    assert_eq!(purge_at(10, 3), 10 + 3 * DAY);
}

#[test]
fn purge_uses_key_epoch_when_note_broken() {
    let r = rig();
    let rec = make_disc(&r);
    let key = r
        .trash
        .move_disc(&r.store, &rec.id, TrashReason::Placed, 1000, allow)
        .unwrap();
    std::fs::write(r.trash.key_dir(&key).join("trash.json"), b"{broken").unwrap();
    assert!(matches!(
        r.trash.list().unwrap()[0],
        TrashListed::Broken { .. }
    ));
    assert!(r.trash.purge_expired(1000 + 6 * DAY, 7).unwrap().is_empty());
    assert_eq!(
        r.trash.purge_expired(1000 + 7 * DAY, 7).unwrap(),
        vec![key.clone()]
    );
    assert!(!r.trash.key_dir(&key).exists());
}

#[cfg(unix)]
#[test]
fn purge_skips_symlink_entries() {
    let r = rig();
    let outside = tempfile::tempdir().unwrap();
    std::fs::write(outside.path().join("keep"), b"k").unwrap();
    std::fs::create_dir_all(r.trash.root()).unwrap();
    let link = r.trash.root().join("0123456789abcdef-5");
    std::os::unix::fs::symlink(outside.path(), &link).unwrap();
    // 名前が TrashKey でない項目も消さない
    std::fs::create_dir(r.trash.root().join("not-a-key")).unwrap();
    let gone = r.trash.purge_expired(100 * DAY, 7).unwrap();
    assert!(gone.is_empty());
    assert!(outside.path().join("keep").exists());
    assert!(std::fs::symlink_metadata(&link).is_ok());
    assert!(r.trash.root().join("not-a-key").exists());
}

#[test]
fn bad_keys_are_rejected() {
    for s in [
        "../x",
        "0123456789ABCDEF-5",
        "0123456789abcdef",
        "0123456789abcdef-",
        "0123456789abcdef-5-0",
        "0123456789abcdef-5-100",
        "0123456789abcdef-5-2-3",
        "0123456789abcdef--5",
        "0123456789abcdef-99999999999999999999",
        "0123456789abcde-5",
        "0123456789abcdef-5/..",
    ] {
        assert!(TrashKey::parse(s).is_none(), "{s}");
    }
    let k = TrashKey::parse("0123456789abcdef-123-7").unwrap();
    assert_eq!(k.epoch(), 123);
    assert_eq!(k.disc_id().as_str(), "0123456789abcdef");
}

#[test]
fn stale_note_before_rename_does_not_break_store() {
    let r = rig();
    let rec = make_disc(&r);
    std::fs::write(r.store.disc_dir(&rec.id).join("trash.json"), b"stale").unwrap();
    let l = r.store.list().unwrap();
    assert_eq!(l.len(), 1);
    assert!(matches!(l[0], Listed::Ok(_)));
    let key = r
        .trash
        .move_disc(&r.store, &rec.id, TrashReason::Placed, 9, allow)
        .unwrap();
    assert_eq!(ok_keys(&r.trash), vec![key]);
}

fn set_note_time(t: &TrashStore, key: &TrashKey, at: i64) {
    let p = t.key_dir(key).join("trash.json");
    let mut v: serde_json::Value = serde_json::from_slice(&std::fs::read(&p).unwrap()).unwrap();
    v["trashed_at"] = at.into();
    std::fs::write(&p, serde_json::to_vec(&v).unwrap()).unwrap();
}

#[test]
fn purge_prefers_note_time_over_name_epoch() {
    let now = 100 * DAY;
    // 名前だけなら期限切れ、note では未期限 → 残る
    let r = rig();
    let a = make_disc(&r);
    let ka = r
        .trash
        .move_disc(&r.store, &a.id, TrashReason::Placed, now - 30 * DAY, allow)
        .unwrap();
    set_note_time(&r.trash, &ka, now - DAY);
    assert!(r.trash.purge_expired(now, 7).unwrap().is_empty());
    assert!(r.trash.key_dir(&ka).exists());
    // 名前だけなら未期限、note では期限切れ → 消える
    let b = make_disc(&r);
    let kb = r
        .trash
        .move_disc(&r.store, &b.id, TrashReason::Placed, now - DAY, allow)
        .unwrap();
    set_note_time(&r.trash, &kb, now - 30 * DAY);
    assert_eq!(r.trash.purge_expired(now, 7).unwrap(), vec![kb]);
    assert!(r.trash.key_dir(&ka).exists());
}

#[test]
fn restore_racing_purge_never_yields_partial_disc() {
    let r = rig();
    let rec = make_disc(&r);
    let key = r
        .trash
        .move_disc(&r.store, &rec.id, TrashReason::Placed, 1, allow)
        .unwrap();
    let result = std::thread::scope(|s| {
        let mut handle = None;
        r.trash
            .purge_expired_hooked(100 * DAY, 7, |k| {
                // 掃除が削除を決めた直後（鍵を持ったまま）に復元を割り込ませ、復元が存在の検査を通って
                // 鍵を取る直前まで来たのを待ってから削除へ進む。掃除が鍵を持っているので、復元はこの後
                // 必ず削除が終わるまで待つ（時間に依らない）
                let (store, trash, k) = (&r.store, &r.trash, k.clone());
                let (tx, rx) = std::sync::mpsc::channel();
                handle = Some(s.spawn(move || {
                    trash.restore_hooked(store, &k, move || {
                        let _ = tx.send(());
                    })
                }));
                rx.recv().expect("復元が鍵の手前まで来る");
            })
            .unwrap();
        handle.unwrap().join().unwrap()
    });
    // 掃除が先に決めたので、復元は成功して不完全な盤を返してはならない
    assert!(matches!(result, Err(TrashError::NotFound)), "{result:?}");
    assert!(!r.store.disc_dir(&rec.id).exists());
    assert!(!r.trash.key_dir(&key).exists());
}
