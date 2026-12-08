//! ライブラリの目録（`GET /api/agent/catalog`）の置き場。`<state_dir>/catalog.json` と
//! `<state_dir>/thumbs/<sha256>.webp`。ネットワークは `refresh` に渡す `Server` だけが触る。
//! 取得は利用者の操作でだけ行う（自動では呼ばない）

use std::collections::BTreeSet;
use std::io::Write;
use std::path::{Path, PathBuf};

use agent_proto::CatalogResponse;
use serde::{Deserialize, Serialize};

use crate::server::{CatalogFetch, Server};
use crate::state::write_durable;
use crate::{Error, Result};

const CATALOG_FILE: &str = "catalog.json";
const THUMBS_DIR: &str = "thumbs";

pub struct CatalogStore {
    dir: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StoredCatalog {
    pub fetched_at: i64,
    pub etag: String,
    pub catalog: CatalogResponse,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefreshSummary {
    pub changed: bool,
    pub albums: usize,
    pub thumbs_fetched: usize,
}

impl CatalogStore {
    pub fn new(state_dir: &Path) -> Self {
        Self {
            dir: state_dir.to_owned(),
        }
    }

    /// `catalog.json`。無ければ None
    pub fn load(&self) -> Result<Option<StoredCatalog>> {
        match std::fs::read(self.dir.join(CATALOG_FILE)) {
            Ok(b) => serde_json::from_slice(&b)
                .map(Some)
                .map_err(|e| Error::State(format!("catalog.json を読めない: {e}"))),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    /// 縮小画像のパス。64 桁の 16 進でなければ None（パスの部品に使わない）
    pub fn thumb_path(&self, hash: &str) -> Option<PathBuf> {
        let h = norm_hash(hash)?;
        Some(self.dir.join(THUMBS_DIR).join(format!("{h}.webp")))
    }

    fn save(&self, s: &StoredCatalog) -> Result<()> {
        let bytes = serde_json::to_vec(s)
            .map_err(|e| Error::State(format!("catalog.json を書けない: {e}")))?;
        write_durable(&self.dir, CATALOG_FILE, &bytes)
    }

    /// 画像を 1 枚取って置く。取れたら true、サーバに無ければ false
    fn fetch_thumb(&self, server: &dyn Server, hash: &str) -> Result<bool> {
        let (Some(path), Some(h)) = (self.thumb_path(hash), norm_hash(hash)) else {
            return Ok(false);
        };
        let Some(dir) = path.parent() else {
            return Ok(false);
        };
        std::fs::create_dir_all(dir)?;
        let tmp = path.with_extension("webp.tmp");
        let res = (|| -> Result<bool> {
            let mut f = std::fs::File::create(&tmp)?;
            if !server.artwork(&h, &mut f)? {
                return Ok(false);
            }
            f.flush()?;
            f.sync_all()?;
            std::fs::rename(&tmp, &path)?;
            std::fs::File::open(dir)?.sync_all()?;
            Ok(true)
        })();
        if !matches!(res, Ok(true)) {
            let _ = std::fs::remove_file(&tmp);
        }
        res
    }
}

fn norm_hash(hash: &str) -> Option<String> {
    (hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit()))
        .then(|| hash.to_ascii_lowercase())
}

/// 目録を取り直す。手元の etag と同じなら `fetched_at` だけ更新する。
/// 目録の取得に失敗したら前の `catalog.json` を残して `Err`。画像の失敗は数えずに続ける
pub fn refresh(store: &CatalogStore, server: &dyn Server, now: i64) -> Result<RefreshSummary> {
    let prev = store.load()?;
    let prev_etag = prev.as_ref().map(|p| p.etag.as_str());
    match server.catalog(prev_etag)? {
        CatalogFetch::NotModified => {
            let Some(mut p) = prev else {
                return Err(Error::Server(
                    "手元に目録が無いのに 304 が返った".to_owned(),
                ));
            };
            p.fetched_at = now;
            store.save(&p)?;
            Ok(RefreshSummary {
                changed: false,
                albums: p.catalog.albums.len(),
                thumbs_fetched: 0,
            })
        }
        CatalogFetch::Fresh { etag, body } => {
            let albums = body.albums.len();
            let hashes: Vec<String> = body
                .albums
                .iter()
                .filter_map(|a| a.artwork.clone())
                .collect();
            store.save(&StoredCatalog {
                fetched_at: now,
                etag,
                catalog: body,
            })?;
            let mut thumbs_fetched = 0;
            let mut seen = BTreeSet::new();
            for h in hashes {
                let Some(path) = store.thumb_path(&h) else {
                    continue;
                };
                if !seen.insert(path.clone()) || path.exists() {
                    continue;
                }
                if matches!(store.fetch_thumb(server, &h), Ok(true)) {
                    thumbs_fetched += 1;
                }
            }
            Ok(RefreshSummary {
                changed: true,
                albums,
                thumbs_fetched,
            })
        }
    }
}
