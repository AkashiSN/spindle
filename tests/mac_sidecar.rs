//! Mac の agent が書くサイドカー（`RipSidecar`）を本体の `Sidecar` がそのまま読めること

mod common;

use spindle::cd::riplog::RipOrigin;
use spindle::import::sidecar::{RipEntryExt as _, Sidecar};
use spindle_cd::sidecar::{RipSidecar, SIDECAR_VERSION};

#[test]
fn rip_sidecar_parses_as_server_sidecar() {
    let mut entry = common::rip_entry(&["01.flac", "02.flac"], &[true, true]);
    entry.report.origin = Some(RipOrigin::Mac {
        host: "mbp".into(),
        drive: Some("PIONEER BD-RW".into()),
    });
    let bytes = serde_json::to_vec(&RipSidecar {
        version: SIDECAR_VERSION,
        category: Some("JPOP".into()),
        rip: entry.clone(),
    })
    .unwrap();
    let s = Sidecar::parse(&bytes).unwrap();
    assert_eq!(s.rip.as_ref(), Some(&entry));
    assert_eq!(s.category.as_deref(), Some("JPOP"));
    assert!(s.files.is_empty() && s.upload.is_none());
    assert!(s.rip.unwrap().check().is_ok());
}

#[test]
fn rip_sidecar_without_category_omits_it() {
    let entry = common::rip_entry(&["01.flac"], &[true]);
    let bytes = serde_json::to_vec(&RipSidecar {
        version: SIDECAR_VERSION,
        category: None,
        rip: entry,
    })
    .unwrap();
    let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert!(v.get("category").is_none());
    assert!(Sidecar::parse(&bytes).unwrap().category.is_none());
}
