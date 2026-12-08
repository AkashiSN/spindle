//! エージェント向けのライブラリ目録（`GET /api/agent/catalog`）。論理削除済みは出さない

use std::collections::{BTreeSet, HashMap};

use agent_proto::{CatalogAlbum, CatalogTrack};
use rusqlite::{params, Connection};

use super::Result;

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// active なアルバムと active なトラックの目録（active なトラックが 1 本も無いアルバムは出さない）。並びはカテゴリの `sort_key`、アルバムアーティスト、
/// アルバム、ディスク番号、トラック番号
pub fn catalog(conn: &Connection) -> Result<Vec<CatalogAlbum>> {
    let mut albums: Vec<CatalogAlbum> = Vec::new();
    {
        let mut st = conn.prepare(
            "SELECT a.id, COALESCE(c.name, ''), COALESCE(a.albumartist, ''), COALESCE(a.album, ''),
                    a.date, w.sha256
             FROM albums a
             LEFT JOIN categories c ON c.id = a.category_id
             LEFT JOIN artwork w ON w.id = a.artwork_id
             WHERE a.missing_since IS NULL
               AND EXISTS (SELECT 1 FROM tracks t
                           WHERE t.album_id = a.id AND t.missing_since IS NULL)
             ORDER BY COALESCE(c.sort_key, c.name, ''), COALESCE(a.albumartist, ''),
                      COALESCE(a.album, ''), a.id",
        )?;
        let rows = st.query_map([], |r| {
            let sha: Option<Vec<u8>> = r.get(5)?;
            Ok(CatalogAlbum {
                id: r.get(0)?,
                category: r.get(1)?,
                albumartist: r.get(2)?,
                album: r.get(3)?,
                date: r.get(4)?,
                catalog_numbers: Vec::new(),
                barcodes: Vec::new(),
                artwork: sha.as_deref().map(hex),
                tracks: Vec::new(),
            })
        })?;
        for a in rows {
            albums.push(a?);
        }
    }
    let index: HashMap<i64, usize> = albums.iter().enumerate().map(|(i, a)| (a.id, i)).collect();

    let mut st = conn.prepare(
        "SELECT album_id, disc_no, track_no, COALESCE(title, ''), COALESCE(artist_display, ''),
                duration_ms
         FROM tracks
         WHERE missing_since IS NULL AND album_id IS NOT NULL
         ORDER BY album_id, COALESCE(disc_no, 0), COALESCE(track_no, 0), id",
    )?;
    let rows = st.query_map([], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            CatalogTrack {
                disc_no: r.get(1)?,
                track_no: r.get(2)?,
                title: r.get(3)?,
                artist: r.get(4)?,
                duration_ms: r.get(5)?,
            },
        ))
    })?;
    for row in rows {
        let (album_id, t) = row?;
        if let Some(&i) = index.get(&album_id) {
            albums[i].tracks.push(t);
        }
    }

    let mut st = conn.prepare(
        "SELECT t.album_id, g.key, g.value
         FROM track_tags g JOIN tracks t ON t.id = g.track_id
         JOIN albums a ON a.id = t.album_id
         WHERE t.missing_since IS NULL AND a.missing_since IS NULL
           AND g.key IN (?1, ?2) AND g.value <> ''",
    )?;
    let rows = st.query_map(params!["CATALOGNUMBER", "BARCODE"], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
        ))
    })?;
    let mut cats: HashMap<i64, BTreeSet<String>> = HashMap::new();
    let mut bars: HashMap<i64, BTreeSet<String>> = HashMap::new();
    for row in rows {
        let (album_id, key, value) = row?;
        let m = if key == "CATALOGNUMBER" {
            &mut cats
        } else {
            &mut bars
        };
        m.entry(album_id).or_default().insert(value);
    }
    for a in &mut albums {
        a.catalog_numbers = cats.remove(&a.id).unwrap_or_default().into_iter().collect();
        a.barcodes = bars.remove(&a.id).unwrap_or_default().into_iter().collect();
    }
    Ok(albums)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::open_memory_connection;

    fn seed(c: &Connection) {
        c.execute_batch(
            "INSERT INTO categories(id,name,sort_key) VALUES (1,'J-Pop','a'),(2,'Rock','b');
             INSERT INTO artwork(id,sha256,mime,bytes,origin) VALUES (1,zeroblob(32),'image/jpeg',1,'file');
             INSERT INTO albums(id,rel_dir,rel_dir_key,category_id,albumartist,album,artwork_id,missing_since)
               VALUES (1,'A','a',2,'X','One',1,NULL),(2,'B','b',1,'Y','Two',NULL,NULL),(3,'C','c',1,'Z','Gone',NULL,5);",
        )
        .unwrap();
        for (id, album, no, ms) in [
            (1, 1, 2, "NULL"),
            (2, 1, 1, "NULL"),
            (3, 1, 3, "9"),
            (4, 2, 1, "NULL"),
            (5, 3, 1, "NULL"),
        ] {
            c.execute_batch(&format!(
                "INSERT INTO tracks(id,album_id,rel_path,rel_path_key,size,mtime_ns,ctime_ns,codec,lossless,seen_at,title,track_no,missing_since)
                 VALUES ({id},{album},'p{id}','p{id}',1,0,0,'flac',1,0,'t{id}',{no},{ms});"
            ))
            .unwrap();
        }
        c.execute_batch(
            "INSERT INTO track_tags VALUES (1,'CATALOGNUMBER',0,'VICL-2'),(2,'CATALOGNUMBER',0,'VICL-1'),
               (1,'BARCODE',0,'4988'),(2,'BARCODE',0,'4988'),(3,'CATALOGNUMBER',0,'GONE');",
        )
        .unwrap();
    }

    #[test]
    fn lists_active_only_with_sorted_unique_numbers() {
        let c = open_memory_connection().unwrap();
        seed(&c);
        let v = catalog(&c).unwrap();
        assert_eq!(v.iter().map(|a| a.id).collect::<Vec<_>>(), vec![2, 1]);
        let a = &v[1];
        assert_eq!(a.category, "Rock");
        assert_eq!(a.catalog_numbers, vec!["VICL-1", "VICL-2"]);
        assert_eq!(a.barcodes, vec!["4988"]);
        assert_eq!(a.artwork.as_deref(), Some("0".repeat(64).as_str()));
        assert_eq!(
            a.tracks.iter().map(|t| t.track_no).collect::<Vec<_>>(),
            vec![Some(1), Some(2)]
        );
        assert_eq!(v[0].artwork, None);
    }

    #[test]
    fn omits_albums_without_active_tracks() {
        let c = open_memory_connection().unwrap();
        seed(&c);
        // トラックが全部 missing のアルバムと、トラックが 1 本も無いアルバム
        c.execute_batch(
            "INSERT INTO albums(id,rel_dir,rel_dir_key,category_id,albumartist,album)
               VALUES (4,'D','d',1,'W','AllMissing'),(5,'E','e',1,'V','Empty');
             INSERT INTO tracks(id,album_id,rel_path,rel_path_key,size,mtime_ns,ctime_ns,codec,lossless,seen_at,title,missing_since)
               VALUES (9,4,'p9','p9',1,0,0,'flac',1,0,'t9',7);",
        )
        .unwrap();
        let v = catalog(&c).unwrap();
        assert_eq!(v.iter().map(|a| a.id).collect::<Vec<_>>(), vec![2, 1]);
    }
}
