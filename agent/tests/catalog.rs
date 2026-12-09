#![cfg(feature = "fake")]
use agent_proto::{CatalogAlbum, CatalogResponse, RipSettings};
use spindle_agent::catalog::{refresh, CatalogStore};
use spindle_agent::rips::settings::RipSettingsStore;
use spindle_agent::server::fake::FakeServer;

fn h(c: char) -> String {
    c.to_string().repeat(64)
}

fn album(id: i64, art: Option<String>) -> CatalogAlbum {
    CatalogAlbum {
        id,
        category: "music".into(),
        albumartist: "A".into(),
        album: format!("Album{id}"),
        date: None,
        catalog_numbers: vec![],
        barcodes: vec![],
        artwork: art,
        tracks: vec![],
    }
}

fn cat(albums: Vec<CatalogAlbum>) -> CatalogResponse {
    CatalogResponse {
        generated_at: 1,
        albums,
    }
}

#[test]
fn refresh_saves_catalog_and_fetches_missing_thumbs() {
    let dir = tempfile::tempdir().unwrap();
    let store = CatalogStore::new(dir.path());
    let s = FakeServer::new("u");
    s.set_artwork(&h('a'), b"A");
    s.set_artwork(&h('b'), b"B");
    s.set_catalog(cat(vec![album(1, Some(h('a'))), album(2, Some(h('b')))]));
    assert!(store.load().unwrap().is_none());
    let r = refresh(&store, &RipSettingsStore::new(dir.path()), &s, 100).unwrap();
    assert!(r.changed);
    assert_eq!((r.albums, r.thumbs_fetched), (2, 2));
    let st = store.load().unwrap().unwrap();
    assert_eq!(st.fetched_at, 100);
    assert_eq!(st.catalog.albums.len(), 2);
    assert_eq!(
        std::fs::read(store.thumb_path(&h('a')).unwrap()).unwrap(),
        b"A"
    );

    let r = refresh(&store, &RipSettingsStore::new(dir.path()), &s, 200).unwrap();
    assert!(!r.changed);
    assert_eq!(r.thumbs_fetched, 0);
    assert_eq!(store.load().unwrap().unwrap().fetched_at, 200);
}

#[test]
fn refresh_fetches_only_new_thumbs_after_change() {
    let dir = tempfile::tempdir().unwrap();
    let store = CatalogStore::new(dir.path());
    let s = FakeServer::new("u");
    s.set_artwork(&h('a'), b"A");
    s.set_artwork(&h('b'), b"B");
    s.set_catalog(cat(vec![album(1, Some(h('a')))]));
    refresh(&store, &RipSettingsStore::new(dir.path()), &s, 1).unwrap();
    s.set_catalog(cat(vec![album(1, Some(h('a'))), album(2, Some(h('b')))]));
    let r = refresh(&store, &RipSettingsStore::new(dir.path()), &s, 2).unwrap();
    assert!(r.changed);
    assert_eq!(r.thumbs_fetched, 1);
}

#[test]
fn missing_artwork_is_skipped_without_failing() {
    let dir = tempfile::tempdir().unwrap();
    let store = CatalogStore::new(dir.path());
    let s = FakeServer::new("u");
    s.set_catalog(cat(vec![album(1, Some(h('c')))]));
    let r = refresh(&store, &RipSettingsStore::new(dir.path()), &s, 1).unwrap();
    assert_eq!(r.thumbs_fetched, 0);
    let p = store.thumb_path(&h('c')).unwrap();
    assert!(!p.exists());
    assert!(!p.with_extension("webp.tmp").exists());
}

#[test]
fn failed_refresh_keeps_previous_catalog() {
    let dir = tempfile::tempdir().unwrap();
    let store = CatalogStore::new(dir.path());
    let s = FakeServer::new("u");
    s.set_catalog(cat(vec![album(1, None)]));
    refresh(&store, &RipSettingsStore::new(dir.path()), &s, 1).unwrap();
    s.set_catalog(cat(vec![album(1, None), album(2, None)]));
    s.fail_catalog(1);
    assert!(refresh(&store, &RipSettingsStore::new(dir.path()), &s, 2).is_err());
    let st = store.load().unwrap().unwrap();
    assert_eq!((st.fetched_at, st.catalog.albums.len()), (1, 1));
}

#[test]
fn thumb_path_rejects_non_hex() {
    let store = CatalogStore::new(std::path::Path::new("/x"));
    assert!(store.thumb_path("../x").is_none());
    assert!(store.thumb_path(&"a".repeat(63)).is_none());
    assert!(store.thumb_path(&format!("{}/", "a".repeat(63))).is_none());
    let p = store.thumb_path(&"A".repeat(64)).unwrap();
    assert!(p.ends_with(format!("thumbs/{}.webp", "a".repeat(64))));
}

#[test]
fn failed_thumb_is_counted_and_retried_on_not_modified() {
    let dir = tempfile::tempdir().unwrap();
    let store = CatalogStore::new(dir.path());
    let s = FakeServer::new("u");
    s.set_artwork(&h('a'), b"A");
    s.set_catalog(cat(vec![album(1, Some(h('a')))]));
    s.fail_artwork(1);
    let r = refresh(&store, &RipSettingsStore::new(dir.path()), &s, 1).unwrap();
    assert_eq!((r.thumbs_fetched, r.thumbs_failed), (0, 1));
    let p = store.thumb_path(&h('a')).unwrap();
    assert!(!p.exists());
    let r = refresh(&store, &RipSettingsStore::new(dir.path()), &s, 2).unwrap();
    assert!(!r.changed);
    assert_eq!((r.thumbs_fetched, r.thumbs_failed), (1, 0));
    assert!(p.exists());
}

#[test]
fn missing_thumb_on_server_is_not_a_failure() {
    let dir = tempfile::tempdir().unwrap();
    let store = CatalogStore::new(dir.path());
    let s = FakeServer::new("u");
    s.set_catalog(cat(vec![album(1, Some(h('c')))]));
    let r = refresh(&store, &RipSettingsStore::new(dir.path()), &s, 1).unwrap();
    assert_eq!((r.thumbs_fetched, r.thumbs_failed), (0, 0));
}

#[test]
fn refresh_recovers_from_unreadable_catalog_json() {
    let dir = tempfile::tempdir().unwrap();
    let store = CatalogStore::new(dir.path());
    std::fs::write(dir.path().join("catalog.json"), b"{ broken").unwrap();
    assert!(store.load().is_err());
    let s = FakeServer::new("u");
    s.set_catalog(cat(vec![album(1, None)]));
    let r = refresh(&store, &RipSettingsStore::new(dir.path()), &s, 5).unwrap();
    assert!(r.changed);
    assert_eq!(r.albums, 1);
    let st = store.load().unwrap().unwrap();
    assert_eq!(st.fetched_at, 5);
    assert_eq!(st.catalog.albums.len(), 1);
}

#[test]
fn refresh_saves_rip_settings() {
    let dir = tempfile::tempdir().unwrap();
    let store = CatalogStore::new(dir.path());
    let settings = RipSettingsStore::new(dir.path());
    let s = FakeServer::new("u");
    s.set_catalog(cat(vec![album(1, None)]));
    s.set_rip_settings(RipSettings {
        flac_compression: 5,
        retry_on_mismatch: 3,
        trash_retention_days: 7,
    });
    let r = refresh(&store, &settings, &s, 100).unwrap();
    assert!(r.rip_settings_updated);
    let got = settings.load().unwrap();
    assert_eq!(got.fetched_at, Some(100));
    assert_eq!(
        got.settings,
        RipSettings {
            flac_compression: 5,
            retry_on_mismatch: 3,
            trash_retention_days: 7,
        }
    );
}

#[test]
fn refresh_keeps_defaults_when_server_lacks_settings() {
    let dir = tempfile::tempdir().unwrap();
    let store = CatalogStore::new(dir.path());
    let settings = RipSettingsStore::new(dir.path());
    let s = FakeServer::new("u");
    s.set_catalog(cat(vec![album(1, None)]));
    let r = refresh(&store, &settings, &s, 100).unwrap();
    assert!(!r.rip_settings_updated);
    let got = settings.load().unwrap();
    assert_eq!(got.fetched_at, None);
    assert_eq!(got.settings, RipSettings::default());
}

#[test]
fn refresh_succeeds_when_rip_settings_fetch_fails() {
    let dir = tempfile::tempdir().unwrap();
    let store = CatalogStore::new(dir.path());
    let settings = RipSettingsStore::new(dir.path());
    let s = FakeServer::new("u");
    s.set_catalog(cat(vec![album(1, None)]));
    s.fail_rip_settings(1);
    let r = refresh(&store, &settings, &s, 100).unwrap();
    assert_eq!(r.albums, 1);
    assert!(!r.rip_settings_updated);
    assert_eq!(settings.load().unwrap().fetched_at, None);
}
