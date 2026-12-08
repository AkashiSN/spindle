//! 盤の照合の結論（取り込み画面の「照合 OK」「一部不一致」「DB に無い」「未照合」）。
//!
//! 照会の失敗（通信が落ちた）を「DB に無い」や「OK」に見せないのが目的。規則:
//!
//! ```text
//! トラック i が ok  ⇔ CTDB が Some かつ offset == 0 かつ tracks[i].matched、または AccurateRip が同じ条件
//! Ok               ⇔ 全トラック ok（flac --verify まで終わった盤にだけ出す。呼び出し側の責務）
//! PartialMismatch  ⇔ Ok でなく、どちらかの手法が Some で outcome != NotFound（候補があって合わない）
//! Unverified       ⇔ 上のどれでもなく、lookup_failures が空でない または どちらかの手法が None
//! NotInDb          ⇔ それ以外（両方の手法が照会でき、どちらも NotFound）
//! ```

use serde::{Deserialize, Serialize};

use crate::riplog::{LookupKind, RipReport};
use crate::toc::Toc;
use crate::verify::{MethodResult, Outcome};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiscVerdict {
    Ok,
    PartialMismatch,
    NotInDb,
    Unverified,
}

/// 1 手法のトラック 1 本の結果
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct MethodTrack {
    pub matched: bool,
    pub confidence: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrackCheck {
    /// TOC のトラック番号
    pub number: u8,
    pub ctdb: Option<MethodTrack>,
    pub accuraterip: Option<MethodTrack>,
    pub ok: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerdictSummary {
    pub verdict: DiscVerdict,
    pub tracks: Vec<TrackCheck>,
    /// 照会できなかった手法（重複なし。古い記録で手法が None ならそれも入る）
    pub failed_lookups: Vec<LookupKind>,
}

fn method_track(m: Option<&MethodResult>, index: usize) -> Option<MethodTrack> {
    let v = m?.tracks.get(index)?;
    Some(MethodTrack {
        matched: v.matched,
        confidence: v.confidence,
    })
}

/// 手法が「オフセット 0 で一致」と言えるトラックか（ずれたまま一致したものは ok にしない）
fn method_ok(m: Option<&MethodResult>, t: Option<MethodTrack>) -> bool {
    m.is_some_and(|m| m.offset == 0) && t.is_some_and(|t| t.matched)
}

pub fn disc_verdict(toc: &Toc, report: &RipReport) -> VerdictSummary {
    let (ctdb, ar) = (report.ctdb.as_ref(), report.accuraterip.as_ref());
    let tracks: Vec<TrackCheck> = toc
        .audio_tracks()
        .enumerate()
        .map(|(i, t)| {
            let (c, a) = (method_track(ctdb, i), method_track(ar, i));
            TrackCheck {
                number: t.number,
                ctdb: c,
                accuraterip: a,
                ok: method_ok(ctdb, c) || method_ok(ar, a),
            }
        })
        .collect();

    let failed_lookups: Vec<LookupKind> = [
        (LookupKind::Ctdb, ctdb.is_none()),
        (LookupKind::Accuraterip, ar.is_none()),
    ]
    .into_iter()
    .filter(|(kind, missing)| *missing || report.lookup_failures.iter().any(|f| f.kind == *kind))
    .map(|(kind, _)| kind)
    .collect();

    let verdict = if !tracks.is_empty() && tracks.iter().all(|t| t.ok) {
        DiscVerdict::Ok
    } else if [ctdb, ar]
        .into_iter()
        .flatten()
        .any(|m| m.outcome != Outcome::NotFound)
    {
        DiscVerdict::PartialMismatch
    } else if !failed_lookups.is_empty() {
        DiscVerdict::Unverified
    } else {
        DiscVerdict::NotInDb
    };
    VerdictSummary {
        verdict,
        tracks,
        failed_lookups,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fake::toc;
    use crate::riplog::{render_log, LookupFailure, OffsetSource, RipOrigin, TrackCrcs, TrackRead};
    use crate::verify::TrackVerdict;

    fn tv(matched: bool) -> TrackVerdict {
        TrackVerdict {
            matched,
            confidence: if matched { 5 } else { 0 },
            crc: 0,
            crc_v2: None,
        }
    }

    fn method(outcome: Outcome, offset: i32, matched: [bool; 3]) -> MethodResult {
        MethodResult {
            outcome,
            offset,
            confidence: 0,
            tracks: matched.into_iter().map(tv).collect(),
        }
    }

    fn not_found() -> MethodResult {
        method(Outcome::NotFound, 0, [false; 3])
    }

    fn failure(kind: LookupKind) -> LookupFailure {
        LookupFailure {
            kind,
            error: "HTTP 503".into(),
        }
    }

    fn report(
        ctdb: Option<MethodResult>,
        ar: Option<MethodResult>,
        lookup_failures: Vec<LookupFailure>,
    ) -> RipReport {
        RipReport {
            drive: Some("PIONEER BD-RW   BDR-UD02".into()),
            device: "/dev/disk4".into(),
            read_offset: 667,
            offset_source: OffsetSource::Table,
            started_at: 1_700_000_000,
            finished_at: 1_700_000_600,
            attempts: 1,
            attempt_slips: Vec::new(),
            encoder: "flac 1.5.0 -8 --verify".into(),
            reads: vec![TrackRead::default(); 3],
            crcs: vec![TrackCrcs::default(); 3],
            ctdb,
            accuraterip: ar,
            repaired_words: None,
            origin: None,
            lookup_failures,
        }
    }

    #[test]
    fn verdict_lookup_failure_is_unverified_not_not_in_db() {
        let s = disc_verdict(
            &toc().unwrap(),
            &report(None, Some(not_found()), vec![failure(LookupKind::Ctdb)]),
        );
        assert_eq!(s.verdict, DiscVerdict::Unverified);
        assert_eq!(s.failed_lookups, vec![LookupKind::Ctdb]);
    }

    #[test]
    fn verdict_ok_when_every_track_matches_some_method_at_offset_zero() {
        let ctdb = method(Outcome::Mismatch, 0, [true, true, false]);
        let ar = method(Outcome::Mismatch, 0, [false, false, true]);
        let s = disc_verdict(&toc().unwrap(), &report(Some(ctdb), Some(ar), Vec::new()));
        assert_eq!(s.verdict, DiscVerdict::Ok);
        assert!(s.tracks.iter().all(|t| t.ok));
        assert_eq!(
            s.tracks.iter().map(|t| t.number).collect::<Vec<_>>(),
            [1, 2, 3]
        );
        assert!(s.failed_lookups.is_empty());
    }

    #[test]
    fn verdict_ok_ignores_failed_other_method() {
        let ctdb = method(Outcome::Verified, 0, [true; 3]);
        let s = disc_verdict(
            &toc().unwrap(),
            &report(Some(ctdb), None, vec![failure(LookupKind::Accuraterip)]),
        );
        assert_eq!(s.verdict, DiscVerdict::Ok);
        assert_eq!(s.failed_lookups, vec![LookupKind::Accuraterip]);
    }

    #[test]
    fn verdict_match_at_nonzero_offset_is_not_ok() {
        let ctdb = method(Outcome::Verified, 6, [true; 3]);
        let s = disc_verdict(
            &toc().unwrap(),
            &report(Some(ctdb), Some(not_found()), Vec::new()),
        );
        assert_eq!(s.verdict, DiscVerdict::PartialMismatch);
        assert!(s.tracks.iter().all(|t| !t.ok));
    }

    #[test]
    fn verdict_both_not_found_is_not_in_db() {
        let s = disc_verdict(
            &toc().unwrap(),
            &report(Some(not_found()), Some(not_found()), Vec::new()),
        );
        assert_eq!(s.verdict, DiscVerdict::NotInDb);
        assert!(s.failed_lookups.is_empty());
    }

    #[test]
    fn verdict_old_report_without_failures_treats_none_as_unverified() {
        let s = disc_verdict(&toc().unwrap(), &report(None, None, Vec::new()));
        assert_eq!(s.verdict, DiscVerdict::Unverified);
        assert_eq!(
            s.failed_lookups,
            vec![LookupKind::Ctdb, LookupKind::Accuraterip]
        );
    }

    #[test]
    fn verdict_failed_lookup_with_candidate_mismatch_is_partial() {
        // 候補があって合わないなら、もう片方が落ちていても「一部不一致」
        let ar = method(Outcome::Mismatch, 0, [true, false, false]);
        let s = disc_verdict(
            &toc().unwrap(),
            &report(None, Some(ar), vec![failure(LookupKind::Ctdb)]),
        );
        assert_eq!(s.verdict, DiscVerdict::PartialMismatch);
    }

    #[test]
    fn render_log_prints_mac_origin_only_when_present() {
        let t = toc().unwrap();
        let meta = crate::metadata::DiscMetadata {
            source: crate::metadata::MetadataSource::Manual,
            release_id: None,
            release_group_id: None,
            album: "Album".into(),
            album_artist: "Artist".into(),
            date: None,
            label: None,
            catalog_number: None,
            barcode: None,
            disc_no: 1,
            disc_count: 1,
            category: None,
            tracks: Vec::new(),
        };
        let names: Vec<String> = ["01.flac", "02.flac", "03.flac"]
            .into_iter()
            .map(String::from)
            .collect();
        let states = ["OK", "OK", "OK"];
        let mut mac = report(None, None, Vec::new());
        mac.origin = Some(RipOrigin::Mac {
            host: "mbp".into(),
            drive: Some("PIONEER BD-RW   BDR-UD02".into()),
        });
        let log = render_log(&t, &meta, &names, &mac, &states);
        assert!(log.contains("取り込み: Mac で取り込み（mbp / PIONEER BD-RW   BDR-UD02）"));
        let server = report(None, None, vec![failure(LookupKind::Ctdb)]);
        let log = render_log(&t, &meta, &names, &server, &states);
        assert!(!log.contains("取り込み:"));
        // 照会の失敗の理由は rip.log に出さない
        assert!(!log.contains("503"));
    }

    #[test]
    fn report_serde_roundtrip_and_old_sidecar() {
        let mut r = report(None, None, vec![failure(LookupKind::Ctdb)]);
        r.origin = Some(RipOrigin::Mac {
            host: "mbp".into(),
            drive: None,
        });
        let j = serde_json::to_string(&r).unwrap();
        assert_eq!(serde_json::from_str::<RipReport>(&j).unwrap(), r);
        // 欄が無い古いサイドカーは読める。サーバの記録は新しい欄を書き出さない
        let server = report(None, None, Vec::new());
        let j = serde_json::to_string(&server).unwrap();
        assert!(!j.contains("origin") && !j.contains("lookup_failures"));
        assert_eq!(serde_json::from_str::<RipReport>(&j).unwrap(), server);
    }
}
