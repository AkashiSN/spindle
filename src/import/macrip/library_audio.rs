//! Mac の盤の音声が Library の実ファイルで確かめられるか（計画 6 Task 1。`POST /api/agent/library/audio`）。
//!
//! DB の `audio_md5` は走査が読んだ値のキャッシュにすぎない（不変条件 1）ので、行があるだけでは
//! 「確かめた」にしない。行が指すファイルを開き、STREAMINFO の MD5 が要求の MD5 と一致して初めて確かめたとする。
//! ファイルは読むだけで、ロックしない（不変条件 5）。

use spindle_cd::sendproto::{LibraryAudio, LIBRARY_AUDIO_MAX};

use super::receipt::MacRipError;
use crate::domain::relpath::RelPath;
use crate::domain::tags::Codec;
use crate::fsroot::RootDir;
use crate::import::scanner::lossless_md5;

/// 16 進 32 桁（大文字小文字どちらも）を 16 バイトへ
pub fn parse_md5_hex(s: &str) -> Option<[u8; 16]> {
    let b = s.as_bytes();
    if b.len() != 32 {
        return None;
    }
    let mut out = [0u8; 16];
    for (i, pair) in b.chunks(2).enumerate() {
        let hi = (pair[0] as char).to_digit(16)?;
        let lo = (pair[1] as char).to_digit(16)?;
        out[i] = (hi * 16 + lo) as u8;
    }
    Some(out)
}

/// 要求の MD5 の並びを読む。順と重複を保つ（1 ファイル 1 要素）。空・上限超・不正な 16 進は `BadRequest`
pub fn parse_pcm_md5s(list: &[String]) -> Result<Vec<[u8; 16]>, MacRipError> {
    if list.is_empty() {
        return Err(MacRipError::BadRequest("pcm_md5s が空".into()));
    }
    if list.len() > LIBRARY_AUDIO_MAX {
        return Err(MacRipError::BadRequest(format!(
            "pcm_md5s は {LIBRARY_AUDIO_MAX} 件まで"
        )));
    }
    list.iter()
        .map(|s| {
            parse_md5_hex(s)
                .ok_or_else(|| MacRipError::BadRequest("pcm_md5s に不正な値がある".into()))
        })
        .collect()
}

/// Library の active な行（`audio_md5` と `rel_path`）
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LibraryRow {
    pub md5: [u8; 16],
    pub rel_path: String,
}

/// 確認の規則（この順）:
/// 1. `md5s` に重複がある → `Unconfirmed`（`file_md5` を呼ばない）
/// 2. active な行が無い MD5 が 1 つでもある → `Absent`（`file_md5` を呼ばない）
/// 3. MD5 ごとに、その MD5 の行を（`rows` の並びで）`file_md5` で読み、一致する行が 1 つあれば確かめた。
///    どれも合わなければ `Unconfirmed`（そこで打ち切る）
/// 4. 全部確かめた → `Verified`
///
/// `rows` は `rel_path_key` の順に並べて渡す
pub fn decide(
    md5s: &[[u8; 16]],
    rows: &[LibraryRow],
    file_md5: &mut dyn FnMut(&str) -> Option<[u8; 16]>,
) -> LibraryAudio {
    let mut seen = std::collections::BTreeSet::new();
    if !md5s.iter().all(|m| seen.insert(*m)) {
        return LibraryAudio::Unconfirmed;
    }
    if md5s.iter().any(|m| !rows.iter().any(|r| r.md5 == *m)) {
        return LibraryAudio::Absent;
    }
    for m in md5s {
        let confirmed = rows
            .iter()
            .filter(|r| r.md5 == *m)
            .any(|r| file_md5(&r.rel_path) == Some(*m));
        if !confirmed {
            return LibraryAudio::Unconfirmed;
        }
    }
    LibraryAudio::Verified
}

/// Library の `rel_path` のファイルの、可逆の音声の MD5（STREAMINFO など）。パスが不正・開けない
/// （無い・symlink・root の外）・可逆でない・MD5 が未設定なら `None`
pub fn library_file_md5(library: &RootDir, rel_path: &str) -> Option<[u8; 16]> {
    let rel = RelPath::parse(rel_path).ok()?;
    let ext = rel.file_name().rsplit_once('.').map(|(_, x)| x)?;
    let codec = Codec::from_extension(ext)?;
    lossless_md5(library, &rel, codec)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn m(n: u8) -> [u8; 16] {
        let mut a = [0u8; 16];
        a[15] = n;
        a
    }

    fn row(n: u8, path: &str) -> LibraryRow {
        LibraryRow {
            md5: m(n),
            rel_path: path.to_owned(),
        }
    }

    #[test]
    fn verified_when_every_md5_has_matching_file() {
        let rows = [row(1, "a/1.flac"), row(2, "a/2.flac")];
        let mut f = |p: &str| Some(if p == "a/1.flac" { m(1) } else { m(2) });
        assert_eq!(decide(&[m(1), m(2)], &rows, &mut f), LibraryAudio::Verified);
    }

    #[test]
    fn absent_when_any_md5_has_no_row() {
        let rows = [row(1, "a/1.flac")];
        let mut calls = 0;
        let mut f = |_: &str| {
            calls += 1;
            Some(m(1))
        };
        assert_eq!(decide(&[m(1), m(2)], &rows, &mut f), LibraryAudio::Absent);
        assert_eq!(calls, 0);
    }

    #[test]
    fn unconfirmed_when_file_missing_or_different() {
        let rows = [row(1, "a/1.flac")];
        let mut none = |_: &str| None;
        assert_eq!(decide(&[m(1)], &rows, &mut none), LibraryAudio::Unconfirmed);
        let mut other = |_: &str| Some(m(9));
        assert_eq!(
            decide(&[m(1)], &rows, &mut other),
            LibraryAudio::Unconfirmed
        );
    }

    #[test]
    fn duplicate_md5_in_request_is_unconfirmed() {
        let rows = [row(1, "a/1.flac")];
        let mut calls = 0;
        let mut f = |_: &str| {
            calls += 1;
            Some(m(1))
        };
        assert_eq!(
            decide(&[m(1), m(1)], &rows, &mut f),
            LibraryAudio::Unconfirmed
        );
        assert_eq!(calls, 0);
    }

    #[test]
    fn second_copy_confirms_when_first_is_missing() {
        let rows = [row(1, "a/1.flac"), row(1, "b/1.flac")];
        let mut f = |p: &str| if p == "b/1.flac" { Some(m(1)) } else { None };
        assert_eq!(decide(&[m(1)], &rows, &mut f), LibraryAudio::Verified);
    }

    #[test]
    fn parse_rejects_bad_hex_empty_and_over_max() {
        let a = "00".repeat(16);
        let bad = |v: Vec<String>| matches!(parse_pcm_md5s(&v), Err(MacRipError::BadRequest(_)));
        assert!(bad(vec!["zz".repeat(16)]));
        assert!(bad(vec!["ABC".into()]));
        assert!(bad(vec![]));
        assert!(bad(vec![a.clone(); LIBRARY_AUDIO_MAX + 1]));
        assert_eq!(parse_pcm_md5s(&[a.clone(), a]).unwrap().len(), 2);
    }
}
