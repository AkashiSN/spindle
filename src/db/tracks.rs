//! トラック一覧・検索・selection の解決（SPEC §9、P0-7、D-39）。
//!
//! SQL はここで組み立てるが、列名と演算子は `domain::filter` の列挙型からしか出てこない。
//! 値はすべてバインドパラメータ（CLAUDE.md 禁止事項「生 SQL 文字列の組み立て」）。
//!
//! 一覧はキーセットページング。ソート式は `0001_init.sql` の式索引と
//! 字面まで一致させる（`coalesce(t.title, '')` 等）。バッジ用の pending / 最新 op /
//! duplicate は行ごとの索引検索（LEFT JOIN と相関サブクエリ）で引き、`duplicate_groups`
//! ビューは使わない（ビューを LEFT JOIN すると毎回 GROUP BY の実体化と自動索引が走る）。

use std::collections::BTreeMap;

use rusqlite::types::Value;
use rusqlite::{params_from_iter, Connection, OptionalExtension, Row};
use serde::Serialize;

use super::Result;
use crate::domain::filter::{
    fts_phrase, like_pattern, uses_fts, Cursor, CursorValue, Filter, Flag, Query, Sort, SortKey,
};
use crate::domain::selection::{Selection, SnapshotRow};

/// 一覧の 1 行（SPEC §9 のレスポンス形）
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TrackRow {
    pub id: i64,
    pub title: Option<String>,
    pub artist_display: Option<String>,
    pub album: Option<String>,
    pub albumartist: Option<String>,
    pub track_no: Option<i64>,
    pub disc_no: Option<i64>,
    pub date: Option<String>,
    pub category: Option<String>,
    pub duration_ms: Option<i64>,
    pub codec: String,
    pub lossless: bool,
    pub verification: String,
    pub rg_scanned_at: Option<i64>,
    pub rg_written_at: Option<i64>,
    /// 解析値（内部表現 -18 LUFS 基準の dB。再生時にクライアントが掛ける。P1-9）。未解析なら None
    pub rg: Option<RgValues>,
    /// 系統ごとの Derived（SPEC §7.6、D-75）。無い系統は None
    pub derived: DerivedVariants,
    /// FLAC 健全性チェックの結果（P1-5）。未検査なら None
    pub flac_check: Option<FlacCheck>,
    /// 偽ハイレゾ検出の結果（P3-5）。対象外・未検査なら None
    pub hires_check: Option<HiresCheck>,
    pub pending_batch_id: Option<i64>,
    pub conflict_batch_id: Option<i64>,
    /// `audio_md5` の hex（小文字）。重複でなければ None
    pub duplicate_group: Option<String>,
    pub hardlink: bool,
    pub missing_since: Option<i64>,
    pub rel_path: String,
    /// 所属アルバム（アルバムアートの解決に使う。P1-12）
    pub album_id: Option<i64>,
    /// トラック自身の埋め込み画像の SHA-256（hex。無ければ None。D-61）
    pub artwork_hash: Option<String>,
    /// 端末ごとの状態（P5-2）。対象の端末が無ければ省く。`read_row` では空で、API 層が付ける
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub devices: Vec<TrackDevice>,
}

/// トラックの 1 端末ぶんの状態（`state` とその付帯情報は `TrackState` の形で平らに出る）
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TrackDevice {
    pub device_id: i64,
    #[serde(flatten)]
    pub state: crate::domain::device::TrackState,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct RgValues {
    pub track_gain: f64,
    pub track_peak: f64,
    pub album_gain: Option<f64>,
    pub album_peak: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct FlacCheck {
    /// `ok` / `md5_missing` / `decode_error`
    pub status: String,
    pub checked_at: Option<i64>,
    /// 検査時の `audio_version` が現在値と違う（結果は古い）
    pub stale: bool,
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct HiresCheck {
    /// `ok` / `upsampled` / `padded` / `both` / `inconclusive` / `decode_error`
    pub status: String,
    pub checked_at: Option<i64>,
    /// 検査時の `audio_version` が現在値と違う（結果は古い）
    pub stale: bool,
    pub error: Option<String>,
    /// 計測値。計測しなかった側は None（SPEC §7.10）
    pub cutoff_hz: Option<i64>,
    pub cliff_db: Option<f64>,
    pub effective_bits: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Derived {
    pub codec: String,
    pub stale_tags: bool,
}

/// 系統ごとの Derived（`opus` = 配布ビュー・`has_derived`、`aac` = Apple 向け）
#[derive(Debug, Clone, PartialEq, Serialize, Default)]
pub struct DerivedVariants {
    pub opus: Option<Derived>,
    pub aac: Option<Derived>,
}

/// `GET /api/tracks/:id`（セッションあり）が行に加えて返す詳細（D-58）。プロパティタブの
/// Metadata（`track_tags` 全部）と Location / General の元。一覧には付けない
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TrackDetail {
    /// キー（大文字正規化）→ 値の並び（多値は idx 順）
    pub tags: BTreeMap<String, Vec<String>>,
    pub size: i64,
    /// epoch 秒
    pub mtime: i64,
    pub sample_rate: Option<i64>,
    pub bit_depth: Option<i64>,
    pub channels: Option<i64>,
    pub bitrate: Option<i64>,
    /// hex（小文字）。可逆で未算出、または非可逆なら None
    pub audio_md5: Option<String>,
    pub original_codec: Option<String>,
    pub added_at: i64,
    /// 手法ごとの最新の照合（CTDB → AccurateRip の順。記録の無い手法は含めない）。
    /// バッジは一致したかだけを出すので、どちらで一致したかはプロパティがこれで出す
    pub verifications: Vec<TrackVerification>,
}

/// トラック 1 本の、ある手法での最新の照合（`album_verifications` × `track_verifications`）
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TrackVerification {
    /// `ctdb` / `accuraterip`
    pub method: String,
    /// ディスク単位の結論（`verified` / `mismatch` / `not_found` / `unverifiable`）
    pub result: String,
    /// このトラックが一致したか
    pub matched: bool,
    /// `rip`（自前の吸い出し）/ `retro`（遡及照合）
    pub source: String,
    pub detected_offset: Option<i64>,
    /// ディスクの信頼度（全トラックの最小。不一致があれば 0）
    pub confidence: Option<i64>,
    pub verified_at: i64,
    pub disc_no: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Page {
    pub items: Vec<TrackRow>,
    pub next_cursor: Option<String>,
    pub total: i64,
}

/// 行の SELECT 列。ソートキーの値はこの後ろに付く（カーソル生成用）
const ROW_COLUMNS: &str = "t.id, t.title, t.artist_display, t.album, t.albumartist, t.track_no, t.disc_no, t.date,
  (SELECT c.name FROM albums a JOIN categories c ON c.id = a.category_id WHERE a.id = t.album_id),
  t.duration_ms, t.codec, t.lossless, t.verification, t.rg_scanned_at, t.rg_written_at,
  d.codec, d.src_tag_version <> t.tag_version,
  po.batch_id,
  CASE WHEN lo.result = 'skipped_conflict' THEN lo.batch_id END,
  CASE WHEN t.audio_md5 IS NOT NULL AND t.missing_since IS NULL AND EXISTS (
         SELECT 1 FROM tracks t2 WHERE t2.audio_md5 = t.audio_md5 AND t2.missing_since IS NULL AND t2.id <> t.id)
       THEN lower(hex(t.audio_md5)) END,
  t.nlink > 1, t.missing_since, t.rel_path,
  t.rg_track_gain, t.rg_track_peak, t.rg_album_gain, t.rg_album_peak,
  t.flac_check, t.flac_checked_at, t.flac_check_version <> t.audio_version, t.flac_check_error,
  t.album_id,
  (SELECT lower(hex(aw.sha256)) FROM artwork aw WHERE aw.id = t.artwork_id),
  t.hires_check, t.hires_checked_at, t.hires_check_version <> t.audio_version, t.hires_check_error,
  t.hires_cutoff_hz, t.hires_cliff_db, t.hires_effective_bits,
  da.codec, da.src_tag_version <> t.tag_version";
/// `ROW_COLUMNS` の列数。ソートキーの値はこの位置から始まる
const ROW_COLUMN_COUNT: usize = 42;

const ROW_JOINS: &str = "FROM tracks t
LEFT JOIN derived_files d ON d.track_id = t.id AND d.variant = 'opus'
LEFT JOIN derived_files da ON da.track_id = t.id AND da.variant = 'aac'
LEFT JOIN edit_ops po ON po.track_id = t.id AND po.result = 'pending'
LEFT JOIN edit_ops lo ON lo.id = (SELECT max(o.id) FROM edit_ops o WHERE o.track_id = t.id)";

fn read_row(r: &Row) -> rusqlite::Result<TrackRow> {
    let derived_codec: Option<String> = r.get(15)?;
    let stale: Option<bool> = r.get(16)?;
    let aac_codec: Option<String> = r.get(40)?;
    let aac_stale: Option<bool> = r.get(41)?;
    let rg_scanned_at: Option<i64> = r.get(13)?;
    let track_gain: Option<f64> = r.get(23)?;
    let track_peak: Option<f64> = r.get(24)?;
    let rg = match (rg_scanned_at, track_gain, track_peak) {
        (Some(_), Some(track_gain), Some(track_peak)) => Some(RgValues {
            track_gain,
            track_peak,
            album_gain: r.get(25)?,
            album_peak: r.get(26)?,
        }),
        _ => None,
    };
    let flac_check = match r.get::<_, Option<String>>(27)? {
        Some(status) => Some(FlacCheck {
            status,
            checked_at: r.get(28)?,
            stale: r.get::<_, Option<bool>>(29)?.unwrap_or(true),
            error: r.get(30)?,
        }),
        None => None,
    };
    let hires_check = match r.get::<_, Option<String>>(33)? {
        Some(status) => Some(HiresCheck {
            status,
            checked_at: r.get(34)?,
            stale: r.get::<_, Option<bool>>(35)?.unwrap_or(true),
            error: r.get(36)?,
            cutoff_hz: r.get(37)?,
            cliff_db: r.get(38)?,
            effective_bits: r.get(39)?,
        }),
        None => None,
    };
    Ok(TrackRow {
        id: r.get(0)?,
        title: r.get(1)?,
        artist_display: r.get(2)?,
        album: r.get(3)?,
        albumartist: r.get(4)?,
        track_no: r.get(5)?,
        disc_no: r.get(6)?,
        date: r.get(7)?,
        category: r.get(8)?,
        duration_ms: r.get(9)?,
        codec: r.get(10)?,
        lossless: r.get(11)?,
        verification: r.get(12)?,
        rg_scanned_at,
        rg_written_at: r.get(14)?,
        rg,
        derived: DerivedVariants {
            opus: derived_codec.map(|codec| Derived {
                codec,
                stale_tags: stale.unwrap_or(false),
            }),
            aac: aac_codec.map(|codec| Derived {
                codec,
                stale_tags: aac_stale.unwrap_or(false),
            }),
        },
        flac_check,
        hires_check,
        pending_batch_id: r.get(17)?,
        conflict_batch_id: r.get(18)?,
        duplicate_group: r.get(19)?,
        hardlink: r.get(20)?,
        missing_since: r.get(21)?,
        rel_path: r.get(22)?,
        album_id: r.get(31)?,
        artwork_hash: r.get(32)?,
        devices: Vec::new(),
    })
}

/// ソートキーごとの式。`0001_init.sql` の索引式と一致させること
fn sort_exprs(key: SortKey) -> &'static [&'static str] {
    match key {
        SortKey::Album => &[
            "coalesce(t.albumartist, '')",
            "coalesce(t.album_id, 0)",
            "coalesce(t.disc_no, 0)",
            "coalesce(t.track_no, 0)",
        ],
        SortKey::Title => &["coalesce(t.title, '')"],
        SortKey::Artist => &["coalesce(t.artist_display, '')"],
        SortKey::AlbumTitle => &["coalesce(t.album, '')"],
        SortKey::AlbumArtist => &["coalesce(t.albumartist, '')"],
        SortKey::Date => &["coalesce(t.date, '')"],
        SortKey::Duration => &["coalesce(t.duration_ms, -1)"],
        SortKey::Codec => &["t.codec"],
        SortKey::RelPath => &["t.rel_path"],
        SortKey::Id => &[],
        // `position_join` が付ける別名。playlist_id が無いときは `effective_sort` で id に倒す
        SortKey::Position => &["pi.position"],
    }
}

/// position ソートはプレイリストが決まっているときだけ意味を持つ。無ければ id 順
fn effective_sort(f: &Filter, sort: Sort) -> Sort {
    if sort.key == SortKey::Position && f.playlist_id.is_none() {
        Sort {
            key: SortKey::Id,
            desc: sort.desc,
        }
    } else {
        sort
    }
}

/// FROM 句に足す JOIN と WHERE 句。position ソートは `playlist_items` を JOIN して
/// （所属の絞り込みも JOIN が兼ねる）、`(playlist_id, position)` の主キー順で読む
fn shape(f: &Filter, sort: Sort) -> (String, Where) {
    let mut w = Where::default();
    let mut join = String::new();
    let mut f = f.clone();
    if sort.key == SortKey::Position {
        if let Some(id) = f.playlist_id.take() {
            join = "JOIN playlist_items pi ON pi.track_id = t.id AND pi.playlist_id = ?".to_owned();
            w.params.push(Value::from(id));
        }
    }
    let rest = filter_where(&f);
    w.clauses.extend(rest.clauses);
    w.params.extend(rest.params);
    (join, w)
}

/// WHERE 句の断片とパラメータ
#[derive(Default)]
struct Where {
    clauses: Vec<String>,
    params: Vec<Value>,
}

impl Where {
    fn push(&mut self, clause: &str, params: impl IntoIterator<Item = Value>) {
        self.clauses.push(clause.to_owned());
        self.params.extend(params);
    }

    fn sql(&self) -> String {
        if self.clauses.is_empty() {
            "1".to_owned()
        } else {
            self.clauses.join(" AND ")
        }
    }
}

fn filter_where(f: &Filter) -> Where {
    let mut w = Where::default();
    if let Some(c) = &f.category {
        w.push(
            "t.album_id IN (SELECT a.id FROM albums a JOIN categories c ON c.id = a.category_id WHERE c.name = ?)",
            [Value::from(c.clone())],
        );
    }
    if let Some(aa) = &f.albumartist {
        w.push("t.albumartist = ?", [Value::from(aa.clone())]);
    }
    if let Some(id) = f.album_id {
        w.push("t.album_id = ?", [Value::from(id)]);
    }
    if let Some(ids) = &f.album_ids {
        // 件数に上限を持たせないため JSON 配列 1 つにバインドする（SQLite の変数上限を踏まない）
        let json = serde_json::to_string(ids).unwrap_or_else(|_| "[]".to_owned());
        w.push(
            "t.album_id IN (SELECT value FROM json_each(?))",
            [Value::from(json)],
        );
    }
    if let Some(id) = f.playlist_id {
        w.push(
            "t.id IN (SELECT track_id FROM playlist_items WHERE playlist_id = ?)",
            [Value::from(id)],
        );
    }
    for flag in &f.flags {
        let clause = match flag {
            Flag::Unverified => "t.verification = 'not_attempted'",
            // duplicate は相関 EXISTS のまま（duplicate_groups ビューの IN は GROUP BY の実体化で 2 倍遅い）
            Flag::Duplicate => {
                "t.audio_md5 IS NOT NULL AND t.missing_since IS NULL AND EXISTS (
                   SELECT 1 FROM tracks t2 WHERE t2.audio_md5 = t.audio_md5 AND t2.missing_since IS NULL AND t2.id <> t.id)"
            }
            Flag::Missing => "t.missing_since IS NOT NULL",
            Flag::NoRg => "t.rg_scanned_at IS NULL",
            Flag::RgUnwritten => {
                "t.rg_scanned_at IS NOT NULL AND (t.rg_written_at IS NULL OR t.rg_written_at < t.rg_scanned_at)"
            }
            // pending / conflict は行ごとの相関サブクエリにしない。該当行は少数（数十〜数千）で
            // 全行を歩くと 6 万回の索引検索になる（計測で 120ms）。op 側から集合を作って IN で引く
            Flag::Pending => {
                "t.id IN (SELECT o.track_id FROM edit_ops o WHERE o.result = 'pending')"
            }
            Flag::Conflict => {
                "t.id IN (SELECT o.track_id FROM edit_ops o
                          WHERE o.result = 'skipped_conflict'
                            AND o.id = (SELECT max(o2.id) FROM edit_ops o2 WHERE o2.track_id = o.track_id))"
            }
            Flag::Hardlink => "t.nlink > 1",
            Flag::FlacUnchecked => {
                "t.codec = 'flac' AND (t.flac_check_version IS NULL OR t.flac_check_version <> t.audio_version)"
            }
            Flag::FlacError => "t.flac_check = 'decode_error'",
            Flag::HiresUnchecked => {
                "t.lossless = 1 AND t.missing_since IS NULL AND (t.sample_rate > 48000 OR t.bit_depth > 16)
                 AND (t.hires_check_version IS NULL OR t.hires_check_version <> t.audio_version)"
            }
            Flag::HiresSuspect => "t.hires_check IN ('upsampled','padded','both')",
        };
        w.push(clause, []);
    }
    if let Some(dsl) = &f.dsl {
        // Filter::parse が検証済み。万一ここで失敗したら空集合（黙って全件にしない）
        match crate::playlist::dsl::parse(dsl)
            .ok()
            .and_then(|r| crate::playlist::compile::where_clause(&r, &f.pending).ok())
        {
            Some(frag) => w.push(&frag.sql, frag.params),
            None => w.push("0", []),
        }
    }
    if let Some(id) = f.device_pending {
        // 集合は API が attach_pending で埋める。埋めていなければ空集合（一致なし）
        let json = serde_json::to_string(f.pending.for_id(id)).unwrap_or_else(|_| "[]".to_owned());
        w.push(
            "t.id IN (SELECT value FROM json_each(?))",
            [Value::from(json)],
        );
    }
    if let Some(q) = &f.q {
        if uses_fts(q) {
            w.push(
                "t.id IN (SELECT rowid FROM tracks_fts WHERE tracks_fts MATCH ?)",
                [Value::from(fts_phrase(q))],
            );
        } else {
            let p = like_pattern(q);
            w.push(
                "(t.title LIKE ? ESCAPE '\\' OR t.artist_display LIKE ? ESCAPE '\\'
                  OR t.album LIKE ? ESCAPE '\\' OR t.albumartist LIKE ? ESCAPE '\\')",
                std::iter::repeat_n(Value::from(p), 4),
            );
        }
    }
    w
}

fn order_by(sort: Sort) -> String {
    let dir = if sort.desc { "DESC" } else { "ASC" };
    let mut terms: Vec<String> = sort_exprs(sort.key)
        .iter()
        .map(|e| format!("{e} {dir}"))
        .collect();
    terms.push(format!("t.id {dir}"));
    format!("ORDER BY {}", terms.join(", "))
}

/// キーセットの述語: 先頭キーの範囲条件（索引の入口）+ 全キーの行値比較（残りの絞り込み）。
/// 式索引には行値比較が直接は効かないので、範囲条件を別に置く
fn cursor_where(sort: Sort, cursor: &Cursor) -> Option<(String, Vec<Value>)> {
    let exprs = sort_exprs(sort.key);
    // 発行時のソート・キー数・値の型が現在のソートと一致しないカーソルは使わない
    if !cursor.matches(sort) || cursor.keys.len() != exprs.len() {
        return None;
    }
    let (range, cmp) = if sort.desc { ("<=", "<") } else { (">=", ">") };
    let to_value = |v: &CursorValue| match v {
        CursorValue::Int(i) => Value::from(*i),
        CursorValue::Text(s) => Value::from(s.clone()),
    };
    let mut params: Vec<Value> = Vec::new();
    let mut sql = String::new();
    let Some(first) = exprs.first() else {
        // id だけのソート。行値比較にすると rowid の範囲検索として認識されない
        return Some((format!("t.id {cmp} ?"), vec![Value::from(cursor.id)]));
    };
    sql.push_str(&format!("{first} {range} ? AND "));
    params.push(to_value(&cursor.keys[0]));
    let mut lhs: Vec<&str> = exprs.to_vec();
    lhs.push("t.id");
    let placeholders = vec!["?"; lhs.len()].join(", ");
    sql.push_str(&format!("({}) {cmp} ({placeholders})", lhs.join(", ")));
    params.extend(cursor.keys.iter().map(to_value));
    params.push(Value::from(cursor.id));
    Some((sql, params))
}

/// 一覧の SELECT 文（カーソル生成用にソートキーの値を末尾に付ける）
fn list_sql(q: &Query) -> (String, Vec<Value>) {
    let sort = effective_sort(&q.filter, q.sort);
    let (join, mut w) = shape(&q.filter, sort);
    if let Some(c) = &q.cursor {
        if let Some((sql, params)) = cursor_where(sort, c) {
            w.push(&sql, params);
        } else {
            // ソートとカーソルの形が合わない: 空ページを返す
            w.push("0", []);
        }
    }
    let key_cols = sort_exprs(sort.key)
        .iter()
        .map(|e| format!(", {e}"))
        .collect::<String>();
    let sql = format!(
        "SELECT {ROW_COLUMNS}{key_cols}\n{ROW_JOINS}\n{join}\nWHERE {}\n{}\nLIMIT ?",
        w.sql(),
        order_by(sort)
    );
    let mut params = w.params;
    params.push(Value::from(q.limit as i64 + 1));
    (sql, params)
}

fn count_sql(f: &Filter) -> (String, Vec<Value>) {
    let w = filter_where(f);
    (
        format!("SELECT count(*) FROM tracks t WHERE {}", w.sql()),
        w.params,
    )
}

fn cursor_value(v: Value) -> rusqlite::Result<CursorValue> {
    match v {
        Value::Integer(i) => Ok(CursorValue::Int(i)),
        Value::Text(s) => Ok(CursorValue::Text(s)),
        other => Err(rusqlite::Error::FromSqlConversionFailure(
            0,
            other.data_type(),
            "ソートキーの値が TEXT / INTEGER でない".into(),
        )),
    }
}

/// 1 ページ取得。`total` は同じ読み取りスナップショットで数える
pub fn list(conn: &Connection, q: &Query) -> Result<Page> {
    let tx = conn.unchecked_transaction()?;
    let (sql, params) = list_sql(q);
    let mut stmt = tx.prepare_cached(&sql)?;
    let sort = effective_sort(&q.filter, q.sort);
    let n_keys = sort_exprs(sort.key).len();
    let mut rows = stmt.query(params_from_iter(params))?;
    let mut items: Vec<TrackRow> = Vec::with_capacity(q.limit);
    let mut last_cursor: Option<Cursor> = None;
    let mut overflow = false;
    while let Some(r) = rows.next()? {
        if items.len() == q.limit {
            overflow = true;
            break;
        }
        let row = read_row(r)?;
        let mut keys = Vec::with_capacity(n_keys);
        for i in 0..n_keys {
            keys.push(cursor_value(r.get::<_, Value>(ROW_COLUMN_COUNT + i)?)?);
        }
        last_cursor = Some(Cursor {
            sort,
            keys,
            id: row.id,
        });
        items.push(row);
    }
    drop(rows);
    drop(stmt);
    let total = count(&tx, &q.filter)?;
    tx.commit()?;
    let next_cursor = if overflow {
        last_cursor.map(|c| c.encode())
    } else {
        None
    };
    Ok(Page {
        items,
        next_cursor,
        total,
    })
}

/// フィルタに一致する件数
pub fn count(conn: &Connection, f: &Filter) -> Result<i64> {
    let (sql, params) = count_sql(f);
    let mut stmt = conn.prepare_cached(&sql)?;
    Ok(stmt.query_row(params_from_iter(params), |r| r.get(0))?)
}

/// 1 行を id で引く
pub fn get(conn: &Connection, id: i64) -> Result<Option<TrackRow>> {
    let sql = format!("SELECT {ROW_COLUMNS}\n{ROW_JOINS}\nWHERE t.id = ?");
    let mut stmt = conn.prepare_cached(&sql)?;
    Ok(stmt.query_row([id], read_row).optional()?)
}

/// 行と詳細を同じ読み取りスナップショットで取る（`GET /api/tracks/:id`）。`Db::read` は接続を
/// 貸すだけでトランザクションを張らないので、WAL で別 SELECT がスキャンの commit を跨いで
/// 世代の混ざった行と詳細を返さないよう、明示トランザクションで囲う
pub fn get_with_detail(conn: &Connection, id: i64) -> Result<Option<(TrackRow, TrackDetail)>> {
    let tx = conn.unchecked_transaction()?;
    let found = match get(&tx, id)? {
        Some(row) => detail(&tx, id)?.map(|d| (row, d)),
        None => None,
    };
    tx.finish()?;
    Ok(found)
}

/// 行の詳細（`get_with_detail` から使う）。行が無ければ None
pub fn detail(conn: &Connection, id: i64) -> Result<Option<TrackDetail>> {
    let mut stmt = conn.prepare_cached(
        "SELECT size, mtime_ns, sample_rate, bit_depth, channels, bitrate,
                CASE WHEN audio_md5 IS NULL THEN NULL ELSE lower(hex(audio_md5)) END,
                original_codec, added_at
         FROM tracks WHERE id = ?",
    )?;
    let Some(mut d) = stmt
        .query_row([id], |r| {
            let mtime_ns: i64 = r.get(1)?;
            Ok(TrackDetail {
                tags: BTreeMap::new(),
                size: r.get(0)?,
                mtime: mtime_ns.div_euclid(1_000_000_000),
                sample_rate: r.get(2)?,
                bit_depth: r.get(3)?,
                channels: r.get(4)?,
                bitrate: r.get(5)?,
                audio_md5: r.get(6)?,
                original_codec: r.get(7)?,
                added_at: r.get(8)?,
                verifications: Vec::new(),
            })
        })
        .optional()?
    else {
        return Ok(None);
    };
    let mut tags = conn
        .prepare_cached("SELECT key, value FROM track_tags WHERE track_id = ? ORDER BY key, idx")?;
    let rows = tags.query_map([id], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
    })?;
    for row in rows {
        let (key, value) = row?;
        d.tags.entry(key).or_default().push(value);
    }
    d.verifications = latest_verifications(conn, id)?;
    Ok(Some(d))
}

/// 手法ごとの最新の照合（新しい順に読んで手法ごとに最初の 1 件）。履歴はトラックあたり数件なので
/// 全部読んでよい
fn latest_verifications(conn: &Connection, id: i64) -> Result<Vec<TrackVerification>> {
    let mut stmt = conn.prepare_cached(
        "SELECT av.method, av.result, tv.matched, av.source, av.detected_offset, av.confidence,
                av.verified_at, av.disc_no
         FROM track_verifications tv JOIN album_verifications av ON av.id = tv.verification_id
         WHERE tv.track_id = ?1
         ORDER BY av.verified_at DESC, av.id DESC",
    )?;
    let rows = stmt.query_map([id], |r| {
        Ok(TrackVerification {
            method: r.get(0)?,
            result: r.get(1)?,
            matched: r.get(2)?,
            source: r.get(3)?,
            detected_offset: r.get(4)?,
            confidence: r.get(5)?,
            verified_at: r.get(6)?,
            disc_no: r.get(7)?,
        })
    })?;
    let mut out: Vec<TrackVerification> = Vec::new();
    for row in rows {
        let v = row?;
        if !out.iter().any(|o| o.method == v.method) {
            out.push(v);
        }
    }
    // CTDB を主、AccurateRip を補助として並べる（D-13）
    out.sort_by_key(|v| v.method != "ctdb");
    Ok(out)
}

/// `EXPLAIN QUERY PLAN` の各行（テストで temp B-tree が出ないことを固定する）
pub fn explain_list(conn: &Connection, q: &Query) -> Result<Vec<String>> {
    let (sql, params) = list_sql(q);
    explain(conn, &sql, params)
}

pub fn explain_count(conn: &Connection, f: &Filter) -> Result<Vec<String>> {
    let (sql, params) = count_sql(f);
    explain(conn, &sql, params)
}

fn explain(conn: &Connection, sql: &str, params: Vec<Value>) -> Result<Vec<String>> {
    let mut stmt = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}"))?;
    let rows = stmt.query_map(params_from_iter(params), |r| r.get::<_, String>(3))?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

// ---------------------------------------------------------------- selection

const SNAPSHOT_COLUMNS: &str =
    "t.id, t.tag_version, t.audio_version, t.dev, t.inode, t.size, t.mtime_ns, t.ctime_ns, t.tag_hash, t.rel_path";

fn read_snapshot(r: &Row) -> rusqlite::Result<SnapshotRow> {
    Ok(SnapshotRow {
        id: r.get(0)?,
        tag_version: r.get(1)?,
        audio_version: r.get(2)?,
        dev: r.get(3)?,
        inode: r.get(4)?,
        size: r.get(5)?,
        mtime_ns: r.get(6)?,
        ctime_ns: r.get(7)?,
        tag_hash: r.get(8)?,
        rel_path: r.get(9)?,
    })
}

/// selection の 2 形を同じ行集合に解決する（SPEC §9、D-33）。
/// フィルタ形は ID を列挙せず SQL で解決し、`exclude_ids` だけをバインドする。
/// 存在しない id は黙って落ちる。結果は id 昇順
pub fn resolve_selection(conn: &Connection, sel: &Selection) -> Result<Vec<SnapshotRow>> {
    resolve_selection_sorted(conn, sel, None)
}

/// [`resolve_selection`] の並び順付き。`sort` があれば一覧と同じ順（連番の位置に使う）、
/// 無ければ id 昇順
pub fn resolve_selection_sorted(
    conn: &Connection,
    sel: &Selection,
    sort: Option<Sort>,
) -> Result<Vec<SnapshotRow>> {
    match sel {
        Selection::Ids(ids) => {
            // 大量の id を IN に並べず、JSON 配列 1 本を json_each で展開して JOIN する。
            // 同じ id が 2 回あっても 1 行にする。position はプレイリストが決まらないので id 順
            let order = match sort.map(|s| effective_sort(&Filter::default(), s)) {
                Some(s) => order_by(s),
                None => "ORDER BY t.id".to_owned(),
            };
            let json = serde_json::to_string(ids).unwrap_or_else(|_| "[]".to_owned());
            let sql = format!(
                "SELECT {SNAPSHOT_COLUMNS} FROM tracks t
                 WHERE t.id IN (SELECT value FROM json_each(?)) {order}"
            );
            let mut stmt = conn.prepare_cached(&sql)?;
            let rows = stmt.query_map([json], read_snapshot)?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        }
        Selection::Filter {
            filter,
            exclude_ids,
        } => {
            let (join, order) = match sort.map(|s| effective_sort(filter, s)) {
                Some(s) => (Some(s), order_by(s)),
                None => (None, "ORDER BY t.id".to_owned()),
            };
            let (join, mut w) = match join {
                Some(s) => shape(filter, s),
                None => (String::new(), filter_where(filter)),
            };
            if !exclude_ids.is_empty() {
                let json = serde_json::to_string(exclude_ids).unwrap_or_else(|_| "[]".to_owned());
                w.push(
                    "t.id NOT IN (SELECT value FROM json_each(?))",
                    [Value::from(json)],
                );
            }
            let sql = format!(
                "SELECT {SNAPSHOT_COLUMNS} FROM tracks t {join} WHERE {} {order}",
                w.sql()
            );
            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt.query_map(params_from_iter(w.params), read_snapshot)?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        }
    }
}

// ---------------------------------------------------------------- albums

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct AlbumRow {
    pub id: i64,
    pub rel_dir: String,
    pub category: Option<String>,
    pub albumartist: Option<String>,
    pub album: Option<String>,
    pub date: Option<String>,
    pub original_date: Option<String>,
    pub edition: Option<String>,
    pub mb_release_id: Option<String>,
    pub disc_count: Option<i64>,
    pub artwork_id: Option<i64>,
    /// アートワークの SHA-256（hex 小文字）。`GET /api/artwork/:hash` のキー（P1-3）
    pub artwork_hash: Option<String>,
    /// active なトラック数
    pub track_count: i64,
    pub duration_ms: i64,
    pub missing_since: Option<i64>,
    /// album gain を計算・書き出しする album か（D-74）
    pub album_gain: bool,
}

const ALBUM_SQL: &str = "SELECT a.id, a.rel_dir, c.name, a.albumartist, a.album, a.date, a.original_date, a.edition,
  a.mb_release_id, a.disc_count, a.artwork_id,
  (SELECT count(*) FROM tracks t WHERE t.album_id = a.id AND t.missing_since IS NULL),
  (SELECT coalesce(sum(t.duration_ms), 0) FROM tracks t WHERE t.album_id = a.id AND t.missing_since IS NULL),
  a.missing_since, CASE WHEN w.sha256 IS NULL THEN NULL ELSE lower(hex(w.sha256)) END,
  a.album_gain
FROM albums a
LEFT JOIN categories c ON c.id = a.category_id
LEFT JOIN artwork w ON w.id = a.artwork_id";

fn read_album(r: &Row) -> rusqlite::Result<AlbumRow> {
    Ok(AlbumRow {
        id: r.get(0)?,
        rel_dir: r.get(1)?,
        category: r.get(2)?,
        albumartist: r.get(3)?,
        album: r.get(4)?,
        date: r.get(5)?,
        original_date: r.get(6)?,
        edition: r.get(7)?,
        mb_release_id: r.get(8)?,
        disc_count: r.get(9)?,
        artwork_id: r.get(10)?,
        track_count: r.get(11)?,
        duration_ms: r.get(12)?,
        missing_since: r.get(13)?,
        artwork_hash: r.get(14)?,
        album_gain: r.get::<_, i64>(15)? == 1,
    })
}

/// 全アルバム。albumartist, album, id 順
pub fn list_albums(conn: &Connection) -> Result<Vec<AlbumRow>> {
    list_albums_filtered(conn, None)
}

/// `filter` があれば、一致する active なトラック（`missing_since IS NULL`）を 1 本以上持つ album だけ
/// （P4-6、D-58 追記）。WHERE の生成はトラック一覧と同じ [`filter_where`]（列名はホワイトリスト、
/// 値はバインド）。並びは [`list_albums`] と同じ
pub fn list_albums_filtered(conn: &Connection, filter: Option<&Filter>) -> Result<Vec<AlbumRow>> {
    let (clause, params) = match filter {
        Some(f) => {
            let w = filter_where(f);
            (
                format!(
                    "WHERE a.id IN (SELECT t.album_id FROM tracks t WHERE t.missing_since IS NULL AND ({}))",
                    w.sql()
                ),
                w.params,
            )
        }
        None => (String::new(), Vec::new()),
    };
    let sql = format!("{ALBUM_SQL}\n{clause}\nORDER BY a.albumartist, a.album, a.id");
    let mut stmt = conn.prepare_cached(&sql)?;
    let rows = stmt.query_map(params_from_iter(params), read_album)?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

pub fn get_album(conn: &Connection, id: i64) -> Result<Option<AlbumRow>> {
    let sql = format!("{ALBUM_SQL}\nWHERE a.id = ?");
    let mut stmt = conn.prepare_cached(&sql)?;
    Ok(stmt.query_row([id], read_album).optional()?)
}

// ---------------------------------------------------------------- CD の所持判定

/// CD 画面の「ライブラリにある」の当たり先（`POST /api/cd/library`）
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct AlbumRef {
    pub album_id: i64,
    pub rel_dir: String,
    pub album: Option<String>,
    pub albumartist: Option<String>,
}

fn read_album_ref(r: &Row) -> rusqlite::Result<AlbumRef> {
    Ok(AlbumRef {
        album_id: r.get(0)?,
        rel_dir: r.get(1)?,
        album: r.get(2)?,
        albumartist: r.get(3)?,
    })
}

/// その盤（DiscID）を持つ active な album。active なトラックの `MUSICBRAINZ_DISCID` タグで引く
/// （DiscID は 1 枚ごとの値で album の列には無い。D-67 追記 3）。複数あれば id の小さいもの
pub fn album_by_discid(conn: &Connection, discid: &str) -> Result<Option<AlbumRef>> {
    let mut stmt = conn.prepare_cached(
        "SELECT a.id, a.rel_dir, a.album, a.albumartist
           FROM track_tags g
           JOIN tracks t ON t.id = g.track_id AND t.missing_since IS NULL
           JOIN albums a ON a.id = t.album_id AND a.missing_since IS NULL
          WHERE g.key = 'MUSICBRAINZ_DISCID' AND g.value = ?1
          ORDER BY a.id
          LIMIT 1",
    )?;
    Ok(stmt.query_row([discid], read_album_ref).optional()?)
}

/// MusicBrainz のリリースを持つ active な album（大文字小文字は区別しない。D-84）。複数あれば id の小さいもの
pub fn album_by_release(conn: &Connection, release_id: &str) -> Result<Option<AlbumRef>> {
    let mut stmt = conn.prepare_cached(
        "SELECT a.id, a.rel_dir, a.album, a.albumartist
           FROM albums a
          WHERE a.mb_release_id IS NOT NULL AND lower(trim(a.mb_release_id)) = ?1
            AND a.missing_since IS NULL
          ORDER BY a.id
          LIMIT 1",
    )?;
    Ok(stmt
        .query_row([release_id.trim().to_ascii_lowercase()], read_album_ref)
        .optional()?)
}

/// ライブラリにあるタグのキーと、そのキーを持つ曲数（多値も 1 曲）。missing の曲と `PICTURE`
/// （画像の疑似キー）は数えない。曲数の多い順、同数はキーの順（D-113。キーの入力欄の候補）
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TagKeyUsage {
    pub key: String,
    pub tracks: i64,
}

pub fn tag_keys(conn: &Connection) -> Result<Vec<TagKeyUsage>> {
    let mut stmt = conn.prepare_cached(
        "SELECT g.key, count(DISTINCT g.track_id) AS n
         FROM track_tags g JOIN tracks t ON t.id = g.track_id
         WHERE t.missing_since IS NULL AND g.key <> 'PICTURE'
         GROUP BY g.key
         ORDER BY n DESC, g.key",
    )?;
    let rows = stmt
        .query_map([], |r| {
            Ok(TagKeyUsage {
                key: r.get(0)?,
                tracks: r.get(1)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

/// `md5s` のどれかを `audio_md5` に持つ active（`missing_since IS NULL`）なトラックの `(audio_md5, rel_path)`。
/// `rel_path_key` の順（Mac の確認が同じ MD5 の複数の行を決まった順に読む）。値は個数分の `?` でバインドする
pub fn active_rel_paths_by_audio_md5(
    conn: &Connection,
    md5s: &[[u8; 16]],
) -> Result<Vec<([u8; 16], String)>> {
    if md5s.is_empty() {
        return Ok(Vec::new());
    }
    let marks = (1..=md5s.len())
        .map(|i| format!("?{i}"))
        .collect::<Vec<_>>()
        .join(", ");
    let sql = format!(
        "SELECT audio_md5, rel_path FROM tracks
          WHERE missing_since IS NULL AND audio_md5 IN ({marks})
          ORDER BY rel_path_key"
    );
    let params: Vec<&dyn rusqlite::ToSql> =
        md5s.iter().map(|m| m as &dyn rusqlite::ToSql).collect();
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(params.as_slice(), |r| {
        Ok((r.get::<_, Vec<u8>>(0)?, r.get::<_, String>(1)?))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (md5, path) = row?;
        if let Ok(md5) = <[u8; 16]>::try_from(md5.as_slice()) {
            out.push((md5, path));
        }
    }
    Ok(out)
}
