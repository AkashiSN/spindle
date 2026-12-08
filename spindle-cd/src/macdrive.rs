//! Mac の CD ドライブ（IOKit）が返す生の値を読む純粋関数。OS に依存しないのでどこでもテストできる。
//! 入力の形はフェーズ 0 の実機計測（PIONEER BDR-UD02 + 2 トラックの盤）で確かめた
//! （`IOCDMedia` の `TOC` は READ TOC format 2 の生バイト列）。方式は D-122。

use crate::device::{id_text, toc_from_entries, TocEntry};
use crate::toc::{Toc, TocError};

/// 記述子 1 つの長さ（session, adr_control, tno, point, min, sec, frame, zero, pmin, psec, pframe）
const DESCRIPTOR_LEN: usize = 11;

/// READ TOC format 2（full TOC）の生バイト列から [`Toc`] を作る。
/// 先頭 4 バイトはデータ長（自身の 2 バイトを含まない）と最初 / 最後のセッション番号。
/// ADR = 1 の記述子のうち、トラック（point 0x01..=0x63）と最後のセッションのリードアウト（0xA2）だけを使う
pub fn toc_from_full_toc(raw: &[u8]) -> Result<Toc, TocError> {
    if raw.len() < 4 {
        return Err(TocError::Unparsable("TOC が短すぎる".into()));
    }
    let declared = usize::from(u16::from_be_bytes([raw[0], raw[1]])) + 2;
    if declared < 4 || declared > raw.len() {
        return Err(TocError::Unparsable(format!(
            "TOC が途中で切れている（宣言 {declared} バイト、実際 {}）",
            raw.len()
        )));
    }
    let body = &raw[4..declared];
    if !body.len().is_multiple_of(DESCRIPTOR_LEN) {
        return Err(TocError::Unparsable(format!(
            "TOC の記述子の長さが {DESCRIPTOR_LEN} の倍数でない: {}",
            body.len()
        )));
    }

    let mut tracks: Vec<TocEntry> = Vec::new();
    // (セッション番号, リードアウトの LBA)。最後のセッションのものを採る
    let mut leadout: Option<(u8, u32)> = None;
    for d in body.as_chunks::<DESCRIPTOR_LEN>().0 {
        let (session, adr, point) = (d[0], d[1] >> 4, d[3]);
        if adr != 1 {
            continue;
        }
        let is_track = (0x01..=0x63).contains(&point);
        if !is_track && point != 0xA2 {
            continue;
        }
        let frames = (u32::from(d[8]) * 60 + u32::from(d[9])) * 75 + u32::from(d[10]);
        let lba = frames.checked_sub(150).ok_or_else(|| {
            TocError::Unparsable(format!(
                "LBA が負（point {point:#04x}、PMSF {:02}:{:02}.{:02}）",
                d[8], d[9], d[10]
            ))
        })?;
        if is_track {
            tracks.push(TocEntry {
                track: point,
                control: d[1] & 0x0F,
                lba,
            });
        } else if leadout.is_none_or(|(s, _)| session >= s) {
            leadout = Some((session, lba));
        }
    }
    let (_, leadout_lba) =
        leadout.ok_or_else(|| TocError::Unparsable("リードアウト（0xA2）が無い".into()))?;
    tracks.sort_by_key(|t| t.track);
    toc_from_entries(&tracks, leadout_lba)
}

/// ドライブの `Vendor Name` / `Product Name` を Linux の INQUIRY（`parse_inquiry`）と同じ形に結合する。
/// 各々を trim し、空でないものを空白 1 つで繋ぐ。どちらも空なら None
pub fn model_from_names(vendor: Option<&str>, product: Option<&str>) -> Option<String> {
    let parts: Vec<&str> = [vendor, product]
        .into_iter()
        .flatten()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    if parts.is_empty() {
        None
    } else {
        Some(parts.join(" "))
    }
}

/// ioctl（`DKIOCCDREADISRC`）が返した文字列から ISRC（12 文字）。検査は Linux 側と同じ
pub fn isrc_from_text(raw: &[u8]) -> Option<String> {
    id_text(raw, 12)
}

/// ioctl（`DKIOCCDREADMCN`）が返した文字列から MCN（13 桁の数字）。検査は Linux 側と同じ
pub fn mcn_from_text(raw: &[u8]) -> Option<String> {
    id_text(raw, 13).filter(|t| t.chars().all(|c| c.is_ascii_digit()))
}

#[cfg(test)]
mod tests {
    use super::*;

    const TONIGHT: &str = "00390101011000a000000000010000011000a100000000020000011000a200000000083b0f01100001000000000002000110000200000000041e2c";

    fn hex(s: &str) -> Vec<u8> {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    /// (セッション, adr_control, point, LBA) から生の TOC を作る
    fn full_toc(entries: &[(u8, u8, u8, u32)]) -> Vec<u8> {
        let last = entries.iter().map(|e| e.0).max().unwrap_or(1);
        let mut body = Vec::new();
        for &(session, adr_control, point, lba) in entries {
            let f = lba + 150;
            body.extend_from_slice(&[
                session,
                adr_control,
                0,
                point,
                0,
                0,
                0,
                0,
                (f / 75 / 60) as u8,
                (f / 75 % 60) as u8,
                (f % 75) as u8,
            ]);
        }
        let len = (body.len() + 2) as u16;
        let mut raw = len.to_be_bytes().to_vec();
        raw.extend_from_slice(&[1, last]);
        raw.extend(body);
        raw
    }

    #[test]
    fn full_toc_from_tonights_disc() {
        let toc = toc_from_full_toc(&hex(TONIGHT)).unwrap();
        let starts: Vec<(u8, u32, bool)> = toc
            .tracks()
            .iter()
            .map(|t| (t.number, t.start_lba, t.is_audio))
            .collect();
        assert_eq!(starts, vec![(1, 0, true), (2, 20144, true)]);
        assert_eq!(toc.leadout_lba(), 40290);
        assert_eq!(toc.musicbrainz_disc_id(), "Pmj4hPdkGckCxpSFFMoexmR6r1s-");
    }

    #[test]
    fn full_toc_enhanced_cd() {
        // セッション 1: 音声 1 @0・2 @20000、A2 @30000。セッション 2: データ 3 @41400（CONTROL 0x4）、A2 @50000。
        // ADR 5 の B0 / C0 も混ぜて読み飛ばされることを見る
        let raw = full_toc(&[
            (1, 0x10, 0xA0, 0),
            (1, 0x10, 0xA1, 0),
            (1, 0x10, 0xA2, 30000),
            (1, 0x10, 0x01, 0),
            (1, 0x10, 0x02, 20000),
            (1, 0x50, 0xB0, 41250),
            (1, 0x50, 0xC0, 0),
            (2, 0x14, 0xA0, 0),
            (2, 0x14, 0xA1, 0),
            (2, 0x14, 0xA2, 50000),
            (2, 0x14, 0x03, 41400),
        ]);
        let toc = toc_from_full_toc(&raw).unwrap();
        let starts: Vec<(u8, u32, bool)> = toc
            .tracks()
            .iter()
            .map(|t| (t.number, t.start_lba, t.is_audio))
            .collect();
        assert_eq!(
            starts,
            vec![(1, 0, true), (2, 20000, true), (3, 41400, false)]
        );
        assert_eq!(toc.leadout_lba(), 50000);
    }

    #[test]
    fn full_toc_rejects_truncated() {
        let mut raw = hex(TONIGHT);
        raw.truncate(raw.len() - 3);
        assert!(toc_from_full_toc(&raw).is_err());
        assert!(toc_from_full_toc(&[]).is_err());
        assert!(toc_from_full_toc(&[0x00, 0x02, 0x01, 0x01]).is_err()); // 記述子なし → トラック無し
    }

    #[test]
    fn full_toc_rejects_negative_lba() {
        // PMSF 00:01.00（= 75 フレーム）は LBA −75
        let mut raw = full_toc(&[(1, 0x10, 0xA2, 40290), (1, 0x10, 0x01, 0)]);
        // トラック 1 の psec を 1、pframe を 0 に書き換える（記述子 2 の 9・10 バイト目）
        raw[4 + 11 + 9] = 1;
        raw[4 + 11 + 10] = 0;
        assert!(matches!(
            toc_from_full_toc(&raw),
            Err(TocError::Unparsable(_))
        ));
    }

    #[test]
    fn model_joins_like_inquiry() {
        assert_eq!(
            model_from_names(Some("PIONEER"), Some("BD-RW   BDR-UD02")).as_deref(),
            Some("PIONEER BD-RW   BDR-UD02")
        );
        assert_eq!(
            model_from_names(Some("  PIONEER "), None).as_deref(),
            Some("PIONEER")
        );
        assert_eq!(model_from_names(Some(" "), Some("")), None);
        assert_eq!(model_from_names(None, None), None);
    }

    #[test]
    fn isrc_and_mcn_text() {
        assert_eq!(
            isrc_from_text(b"JPQ402600330\0").as_deref(),
            Some("JPQ402600330")
        );
        assert_eq!(
            isrc_from_text(b"jpq402600330\0").as_deref(),
            Some("JPQ402600330")
        );
        assert_eq!(isrc_from_text(b"000000000000\0"), None);
        assert_eq!(isrc_from_text(b"JPQ40260033\0\0"), None);
        assert_eq!(
            mcn_from_text(b"4988002123456\0").as_deref(),
            Some("4988002123456")
        );
        assert_eq!(mcn_from_text(b"0000000000000\0"), None);
        assert_eq!(mcn_from_text(b"49880021234AB\0"), None);
    }
}
