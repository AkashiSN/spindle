//! ライブラリの目録（`GET /api/agent/catalog`）の置き場。`<state_dir>/catalog.json` と
//! `<state_dir>/thumbs/<sha256>.webp`。ネットワークは `refresh` に渡す `Server` だけが触る。
//! 取得は利用者の操作でだけ行う（自動では呼ばない）

use std::collections::BTreeSet;
use std::io::Write;
use std::path::{Path, PathBuf};

use agent_proto::CatalogResponse;
use serde::{Deserialize, Serialize};

use crate::rips::settings::RipSettingsStore;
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
    /// サーバが ETag を返さなければ None（次の取得は If-None-Match を付けない）
    #[serde(default)]
    pub etag: Option<String>,
    pub catalog: CatalogResponse,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefreshSummary {
    pub changed: bool,
    pub albums: usize,
    pub thumbs_fetched: usize,
    /// 取得に失敗した画像（サーバに無い 404 は含めない）。次の更新で取り直す
    pub thumbs_failed: usize,
    /// 吸い出しの設定を取って保存できたか（古いサーバ・通信の失敗なら false。目録の更新は失敗にしない）
    pub rip_settings_updated: bool,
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

    /// サムネイルのパス。64 桁の 16 進でなければ None（パスの部品に使わない）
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
/// どちらの場合も、目録が参照する画像のうち手元に無いものだけ取る（前の失敗の取り直しも兼ねる）。
/// 手元の `catalog.json` が読めなければ捨てて取り直す。目録の取得に失敗したら前の `catalog.json` を残して `Err`。画像の失敗は数えて続ける
/// 目録の取得に成功したら、吸い出しの設定も取って `settings` へ保存する（その失敗は警告だけ）
pub fn refresh(
    store: &CatalogStore,
    settings: &RipSettingsStore,
    server: &dyn Server,
    now: i64,
) -> Result<RefreshSummary> {
    // 読めない catalog.json は前が無いものとして、etag なしで全体を取り直して上書きする
    let prev = store.load().unwrap_or_else(|e| {
        eprintln!("警告: {e}。ライブラリの写しを最初から取り直します");
        None
    });
    let prev_etag = prev.as_ref().and_then(|p| p.etag.as_deref());
    let (changed, stored) = match server.catalog(prev_etag)? {
        CatalogFetch::NotModified => {
            let Some(mut p) = prev else {
                return Err(Error::Server(
                    "手元に目録が無いのに 304 が返った".to_owned(),
                ));
            };
            p.fetched_at = now;
            (false, p)
        }
        CatalogFetch::Fresh { etag, body } => (
            true,
            StoredCatalog {
                fetched_at: now,
                etag,
                catalog: body,
            },
        ),
    };
    store.save(&stored)?;
    let (thumbs_fetched, thumbs_failed) = fetch_missing_thumbs(store, server, &stored.catalog);
    let rip_settings_updated = match server.rip_settings() {
        Ok(Some(s)) => match settings.save(&s, now) {
            Ok(()) => true,
            Err(e) => {
                eprintln!("警告: 吸い出しの設定を保存できません: {e}");
                false
            }
        },
        Ok(None) => false,
        Err(e) => {
            eprintln!("警告: 吸い出しの設定を取得できません: {e}");
            false
        }
    };
    Ok(RefreshSummary {
        changed,
        albums: stored.catalog.albums.len(),
        thumbs_fetched,
        thumbs_failed,
        rip_settings_updated,
    })
}

/// 手元に無い画像だけを取る。(取れた数, 失敗した数)。サーバに無い（404）ものは数えない
fn fetch_missing_thumbs(
    store: &CatalogStore,
    server: &dyn Server,
    catalog: &CatalogResponse,
) -> (usize, usize) {
    let (mut fetched, mut failed) = (0, 0);
    let mut seen = BTreeSet::new();
    for h in catalog.albums.iter().filter_map(|a| a.artwork.as_deref()) {
        let Some(path) = store.thumb_path(h) else {
            continue;
        };
        if !seen.insert(path.clone()) || path.exists() {
            continue;
        }
        match store.fetch_thumb(server, h) {
            Ok(true) => fetched += 1,
            Ok(false) => {}
            Err(e) => {
                eprintln!("警告: 画像 {h} を取得できません: {e}");
                failed += 1;
            }
        }
    }
    (fetched, failed)
}
