//! CD の照会 API（`POST /api/cd/lookup`）の入出力と入力の検証。サーバのハンドラと Mac の agent が
//! 同じ形・同じ検証・同じエラー文を使う。

use serde::{Deserialize, Serialize};

use crate::musicbrainz::{normalize_catno, DiscLookup, DiscQuery, LookupStage, ReleaseCandidate};
use crate::toc::Toc;

#[derive(Debug, Deserialize)]
pub struct LookupBody {
    pub toc: String,
    /// ディスクから読んだ ISRC（`GET /api/cd/status` の `isrcs`。読めなかったトラックは null）
    #[serde(default)]
    pub isrcs: Vec<Option<String>>,
    /// メディアカタログ番号（同 `mcn`）
    #[serde(default)]
    pub mcn: Option<String>,
    /// ユーザが貼った MusicBrainz のリリース URL か MBID
    #[serde(default)]
    pub release: Option<String>,
    /// ユーザが盤（帯・背）から読んで入れた品番（D-94）。段に関係なく常に引く
    #[serde(default)]
    pub catno: Option<String>,
    /// ユーザが入れた JAN / UPC（D-94）。盤から MCN が読めなかったときだけ、バーコードの検索に使う
    #[serde(default)]
    pub barcode: Option<String>,
    /// 覚えている結果を捨てて引き直す（画面の「MusicBrainz に照会」。ディスク検出の自動照会は省略）
    #[serde(default)]
    pub refresh: bool,
    /// 段を打ち切らずに全部引く（画面の「さらに広げて探す」。D-64 追記 4）
    #[serde(default)]
    pub widen: bool,
}

#[derive(Debug, Serialize)]
pub struct LookupResponse {
    pub discid: String,
    /// MusicBrainz 形式の TOC（`ws/2/discid/-?toc=` に渡す形。表示・デバッグ用）
    pub mb_toc: String,
    pub accuraterip_id: String,
    pub ctdb_toc_id: String,
    /// DiscID そのもので引けた（false なら TOC の fuzzy + ISRC + バーコード）
    pub exact: bool,
    /// 経路（`matched_by`）付きの候補。強い経路の順
    pub candidates: Vec<ReleaseCandidate>,
    /// 候補に入れられなかった理由（指定リリースが読めない・トラック数が合わない）
    pub notes: Vec<String>,
    /// TOC の音声トラック（番号と長さ）。候補が無くても手入力フォーム（P2-4）の行数と長さの元になる
    pub tracks: Vec<TocTrackInfo>,
    /// どの段で止まったか（discid / ids / toc。D-64 追記 4）
    pub stage: LookupStage,
    /// まだ引いていない段がある（画面に「さらに広げて探す」を出す）
    pub can_widen: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TocTrackInfo {
    pub number: u8,
    /// セクタ数から（75 セクタ = 1 秒）
    pub length_ms: u64,
}

pub fn toc_tracks(toc: &Toc) -> Vec<TocTrackInfo> {
    toc.audio_track_sectors()
        .into_iter()
        .map(|(number, sectors)| TocTrackInfo {
            number,
            length_ms: u64::from(sectors) * 1000 / 75,
        })
        .collect()
}

/// 検証を通した照会の入力（`DiscQuery` が借りる元）
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LookupInputs {
    pub isrcs: Vec<String>,
    /// 盤から読めた MCN が先。無いときだけ手入力の JAN / UPC（D-94）
    pub mcn: Option<String>,
    pub catno: Option<String>,
    pub release: Option<String>,
}

/// ISRC / MCN / JAN / 品番は MB の Lucene クエリに載せるので、形を検証してから通す
/// （ISRC は英数字 12 で件数は音声トラック数まで、MCN は数字 13、JAN / UPC は数字 8・12・13、
/// 品番は 32 文字まで）。空と null は「無い」。エラーは 400 の本文にそのまま使う文
pub fn lookup_inputs(body: &LookupBody, toc: &Toc) -> Result<LookupInputs, String> {
    let audio_tracks = toc.audio_tracks().count();
    let mut isrcs: Vec<String> = Vec::new();
    for raw in body.isrcs.iter().flatten() {
        let v = raw.trim().to_ascii_uppercase();
        if v.is_empty() {
            continue;
        }
        if v.len() != 12 || !v.chars().all(|c| c.is_ascii_alphanumeric()) {
            return Err(format!("ISRC の形が不正: {raw:?}（英数字 12 文字）"));
        }
        if isrcs.contains(&v) {
            continue;
        }
        // 上限は走査中に見る（超えた時点で 400。Vec が入力の長さに比例して伸びない）
        if isrcs.len() >= audio_tracks {
            return Err(format!("ISRC が音声トラック数 {audio_tracks} を超えている"));
        }
        isrcs.push(v);
    }
    let mcn = match body.mcn.as_deref().map(str::trim).filter(|m| !m.is_empty()) {
        None => None,
        Some(m) if m.len() == 13 && m.chars().all(|c| c.is_ascii_digit()) => Some(m.to_owned()),
        Some(m) => return Err(format!("MCN の形が不正: {m:?}（数字 13 桁）")),
    };
    let barcode = match body
        .barcode
        .as_deref()
        .map(str::trim)
        .filter(|m| !m.is_empty())
    {
        None => None,
        Some(b) if matches!(b.len(), 8 | 12 | 13) && b.chars().all(|c| c.is_ascii_digit()) => {
            Some(b.to_owned())
        }
        Some(b) => return Err(format!("JAN / UPC の形が不正: {b:?}（数字 8・12・13 桁）")),
    };
    let catno = match body
        .catno
        .as_deref()
        .map(str::trim)
        .filter(|c| !c.is_empty())
    {
        None => None,
        Some(c) if c.chars().count() <= 32 && normalize_catno(c).is_some() => Some(c.to_owned()),
        Some(c) => {
            return Err(format!(
                "品番の形が不正: {c:?}（英数字とハイフン・空白、32 文字まで）"
            ))
        }
    };
    Ok(LookupInputs {
        isrcs,
        // 盤から読めた MCN が先。無いときだけ手入力の JAN を使う（D-94）
        mcn: mcn.or(barcode),
        catno,
        release: body
            .release
            .as_deref()
            .filter(|r| !r.trim().is_empty())
            .map(str::to_owned),
    })
}

/// 検証済みの入力から `DiscQuery` を作る
pub fn disc_query<'a>(toc: &'a Toc, inputs: &'a LookupInputs, body: &LookupBody) -> DiscQuery<'a> {
    DiscQuery {
        toc,
        isrcs: &inputs.isrcs,
        mcn: inputs.mcn.as_deref(),
        release: inputs.release.as_deref(),
        catno: inputs.catno.as_deref(),
        refresh: body.refresh,
        widen: body.widen,
    }
}

/// 照会の結果を API の応答にする
pub fn lookup_response(toc: &Toc, r: DiscLookup) -> LookupResponse {
    // candidates を move する前に見る
    let can_widen = r.can_widen();
    LookupResponse {
        discid: r.discid,
        mb_toc: toc.musicbrainz_toc(),
        accuraterip_id: toc.accuraterip_id().to_string(),
        ctdb_toc_id: toc.ctdb_toc_id(),
        exact: r.exact,
        candidates: r.candidates,
        notes: r.notes,
        tracks: toc_tracks(toc),
        stage: r.stage,
        can_widen,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn toc() -> Toc {
        // 音声 3 トラック（MusicBrainz 形式: first last leadout+150 offset+150 …）
        Toc::parse("1 3 30150 150 10150 20150").expect("sample toc")
    }

    fn body() -> LookupBody {
        serde_json::from_str(r#"{"toc":"x"}"#).unwrap()
    }

    #[test]
    fn lookup_inputs_prefers_disc_mcn_over_typed_barcode() {
        let mut b = body();
        b.mcn = Some(" 4988064123456 ".into());
        b.barcode = Some("4547366000001".into());
        let i = lookup_inputs(&b, &toc()).unwrap();
        assert_eq!(i.mcn.as_deref(), Some("4988064123456"));
        // 盤の MCN が無ければ手入力の JAN
        b.mcn = None;
        let i = lookup_inputs(&b, &toc()).unwrap();
        assert_eq!(i.mcn.as_deref(), Some("4547366000001"));
    }

    #[test]
    fn lookup_inputs_rejects_bad_isrc_with_server_message() {
        let mut b = body();
        b.isrcs = vec![Some("X".into())];
        assert_eq!(
            lookup_inputs(&b, &toc()).unwrap_err(),
            "ISRC の形が不正: \"X\"（英数字 12 文字）"
        );
    }

    #[test]
    fn lookup_inputs_dedups_isrcs_and_caps_at_track_count() {
        let t = toc();
        let n = t.audio_tracks().count();
        let mut b = body();
        b.isrcs = vec![
            Some("jpabc1200001".into()),
            None,
            Some(" ".into()),
            Some("JPABC1200001".into()),
        ];
        assert_eq!(lookup_inputs(&b, &t).unwrap().isrcs, vec!["JPABC1200001"]);
        b.isrcs = (0..=n).map(|i| Some(format!("JPABC12{i:05}"))).collect();
        assert_eq!(
            lookup_inputs(&b, &t).unwrap_err(),
            format!("ISRC が音声トラック数 {n} を超えている")
        );
    }

    #[test]
    fn lookup_inputs_rejects_bad_mcn_barcode_and_catno() {
        let mut b = body();
        b.mcn = Some("123".into());
        assert_eq!(
            lookup_inputs(&b, &toc()).unwrap_err(),
            "MCN の形が不正: \"123\"（数字 13 桁）"
        );
        let mut b = body();
        b.barcode = Some("12345".into());
        assert_eq!(
            lookup_inputs(&b, &toc()).unwrap_err(),
            "JAN / UPC の形が不正: \"12345\"（数字 8・12・13 桁）"
        );
        let mut b = body();
        b.catno = Some("a;b".into());
        assert_eq!(
            lookup_inputs(&b, &toc()).unwrap_err(),
            "品番の形が不正: \"a;b\"（英数字とハイフン・空白、32 文字まで）"
        );
    }

    #[test]
    fn disc_query_borrows_inputs_and_flags() {
        let t = toc();
        let mut b = body();
        b.catno = Some(" UPCJ-9001 ".into());
        b.release = Some("  ".into());
        b.refresh = true;
        let i = lookup_inputs(&b, &t).unwrap();
        let q = disc_query(&t, &i, &b);
        assert_eq!(q.catno, Some("UPCJ-9001"));
        assert_eq!(q.release, None);
        assert!(q.refresh && !q.widen);
    }

    #[test]
    fn toc_tracks_converts_sectors_to_ms() {
        let t = toc();
        let tracks = toc_tracks(&t);
        assert_eq!(tracks.len(), t.audio_tracks().count());
        assert_eq!(tracks[0].number, 1);
    }
}
