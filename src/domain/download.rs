//! ライブラリからのダウンロード（選んだ曲を指定形式の zip で渡す）の純粋ロジック。
//!
//! 形式・コピーか変換かの判定・ビットレート検証・サイズ見込み・zip 内の名前を扱う。
//! I/O は持たない。

use std::collections::HashSet;

use serde::{Deserialize, Serialize};

use crate::domain::pathgen::path_key;
use crate::domain::tags::Codec;

/// ダウンロードの出力形式
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Format {
    Flac,
    Aac,
    Opus,
    Mp3,
    Wav,
}

impl Format {
    /// 拡張子（ドットなし）
    pub fn ext(self) -> &'static str {
        match self {
            Format::Flac => "flac",
            Format::Aac => "m4a",
            Format::Opus => "opus",
            Format::Mp3 => "mp3",
            Format::Wav => "wav",
        }
    }

    pub fn lossy(self) -> bool {
        matches!(self, Format::Aac | Format::Opus | Format::Mp3)
    }

    pub fn label(self) -> &'static str {
        match self {
            Format::Flac => "FLAC",
            Format::Aac => "AAC",
            Format::Opus => "Opus",
            Format::Mp3 => "MP3",
            Format::Wav => "WAV",
        }
    }

    /// 変換したファイルにカバー画像を埋められる形式か（WAV は読めるプレーヤーがほとんど無いので埋めない）
    pub fn embeds_cover(self) -> bool {
        !matches!(self, Format::Wav)
    }

    /// 既定ビットレート（kbps）。ビットレートの無い形式は `None`
    fn default_bitrate(self) -> Option<u32> {
        match self {
            Format::Aac => Some(256),
            Format::Opus => Some(160),
            Format::Mp3 => Some(320),
            Format::Flac | Format::Wav => None,
        }
    }

    /// 許可ビットレート（kbps）
    fn allowed_bitrates(self) -> &'static [u32] {
        match self {
            Format::Aac => &[128, 192, 256, 320],
            Format::Opus => &[96, 128, 160, 192, 256],
            Format::Mp3 => &[128, 192, 256, 320],
            Format::Flac | Format::Wav => &[],
        }
    }
}

impl std::str::FromStr for Format {
    type Err = ();

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "flac" => Ok(Format::Flac),
            "aac" => Ok(Format::Aac),
            "opus" => Ok(Format::Opus),
            "mp3" => Ok(Format::Mp3),
            "wav" => Ok(Format::Wav),
            _ => Err(()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum BitrateError {
    #[error("{0} にはビットレートを指定できません")]
    NotApplicable(&'static str),
    #[error("{format} のビットレート {requested} kbps は選べません")]
    NotAllowed {
        format: &'static str,
        requested: u32,
    },
}

/// 要求されたビットレートを検証し、実際に使う値（無ければ既定）を返す。
/// flac / wav は `None` のみ可。
pub fn resolve_bitrate(
    format: Format,
    requested: Option<u32>,
) -> Result<Option<u32>, BitrateError> {
    match (format.default_bitrate(), requested) {
        (None, None) => Ok(None),
        (None, Some(_)) => Err(BitrateError::NotApplicable(format.label())),
        (Some(d), None) => Ok(Some(d)),
        (Some(_), Some(r)) if format.allowed_bitrates().contains(&r) => Ok(Some(r)),
        (Some(_), Some(r)) => Err(BitrateError::NotAllowed {
            format: format.label(),
            requested: r,
        }),
    }
}

/// 1 曲に対する処理
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// 原本をそのまま入れる
    Copy,
    /// 変換する。`lossy_to_lossy` は非可逆から別の非可逆への再変換（音質が落ちる）
    Transcode { lossy_to_lossy: bool },
}

pub fn action_for(codec: Codec, target: Format) -> Action {
    let same = matches!(
        (codec, target),
        (Codec::Flac, Format::Flac)
            | (Codec::Aac, Format::Aac)
            | (Codec::Opus, Format::Opus)
            | (Codec::Mp3, Format::Mp3)
            | (Codec::Wav, Format::Wav)
    );
    if same {
        Action::Copy
    } else {
        Action::Transcode {
            lossy_to_lossy: !codec.lossless() && target.lossy(),
        }
    }
}

/// サイズ見込みの入力（`tracks` の行から必要な列だけ）
#[derive(Debug, Clone, Copy)]
pub struct SizeInput {
    pub codec: Codec,
    pub size: u64,
    pub duration_ms: i64,
    pub sample_rate: Option<u32>,
    pub channels: Option<u32>,
    pub bit_depth: Option<u32>,
}

/// 変換後のバイト数の見込み（事前の目安。正確である必要はない）
pub fn estimate_bytes(row: &SizeInput, target: Format, bitrate: Option<u32>) -> u64 {
    if action_for(row.codec, target) == Action::Copy {
        return row.size;
    }
    let ms = u128::from(row.duration_ms.max(0) as u64);
    let pcm = || -> u128 {
        let sr = u128::from(row.sample_rate.unwrap_or(44_100));
        let ch = u128::from(row.channels.unwrap_or(2));
        // 非可逆原本・不明は 16bit
        let bits = if row.codec.lossless() {
            row.bit_depth.unwrap_or(16)
        } else {
            16
        };
        ms * sr * ch * u128::from(bits / 8) / 1000
    };
    let bytes = match target {
        Format::Wav => pcm(),
        Format::Flac => pcm() * 6 / 10,
        _ => {
            let kbps = u128::from(bitrate.or(target.default_bitrate()).unwrap_or(0));
            ms * kbps / 8
        }
    };
    u64::try_from(bytes).unwrap_or(u64::MAX)
}

/// 埋めるカバー画像（長辺 768 の JPEG）1 枚の見込み。空き容量の確認の目安
pub const COVER_ESTIMATE_BYTES: u64 = 200 * 1024;

/// カバー画像を入れる指定（`cover`）のとき、この曲に足す見込み。埋めるのは変換する曲だけ
/// （そのまま入れる曲は原本のバイト列を変えない）
pub fn cover_allowance(codec: Codec, target: Format, cover: bool) -> u64 {
    let transcode = matches!(action_for(codec, target), Action::Transcode { .. });
    if cover && transcode && target.embeds_cover() {
        COVER_ESTIMATE_BYTES
    } else {
        0
    }
}

/// zip の中のファイル名の上限（バイト）。一般的なファイルシステムの名前 1 つの上限
pub const MAX_ENTRY_NAME_BYTES: usize = 255;

/// `s` を UTF-8 の文字の境目で `max` バイト以内に切る
fn truncate_bytes(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// zip の中のファイル名を作る。`rel_path` のファイル名部分を平らに並べ、拡張子を
/// 形式のものに替える。`path_key` が衝突したら拡張子の前に ` (2)`、` (3)`… を付ける。
/// 拡張子と番号を足しても `MAX_ENTRY_NAME_BYTES` に収まるよう、名前の本体を切る（展開先で
/// 作れない名前にしない）。入力順を保つ。
pub fn entry_names(rel_paths: &[&str], target: Format) -> Vec<String> {
    let mut used: HashSet<String> = HashSet::new();
    let mut out = Vec::with_capacity(rel_paths.len());
    for rel in rel_paths {
        let file = rel.rsplit('/').next().unwrap_or(rel);
        let stem = match file.rfind('.') {
            Some(i) if i > 0 => &file[..i],
            _ => file,
        };
        let mut n = 1u32;
        let name = loop {
            let suffix = if n == 1 {
                format!(".{}", target.ext())
            } else {
                format!(" ({n}).{}", target.ext())
            };
            let body = truncate_bytes(stem, MAX_ENTRY_NAME_BYTES.saturating_sub(suffix.len()));
            let cand = format!("{body}{suffix}");
            if used.insert(path_key(&cand)) {
                break cand;
            }
            n += 1;
        };
        out.push(name);
    }
    out
}

/// 組の名前を決めるための 1 曲（曲の id 順。選択の解決順）
#[derive(Debug, Clone, Copy)]
pub struct LabelTrack<'a> {
    pub album_id: Option<i64>,
    pub album: Option<&'a str>,
    pub albumartist: Option<&'a str>,
    pub title: Option<&'a str>,
    pub rel_path: &'a str,
}

fn non_empty(s: Option<&str>) -> Option<&str> {
    s.map(str::trim).filter(|s| !s.is_empty())
}

/// 曲名。無ければファイル名（拡張子を除く）
fn track_name(t: &LabelTrack<'_>) -> String {
    if let Some(title) = non_empty(t.title) {
        return title.to_owned();
    }
    let file = t.rel_path.rsplit('/').next().unwrap_or(t.rel_path);
    match file.rfind('.') {
        Some(i) if i > 0 => file[..i].to_owned(),
        _ => file.to_owned(),
    }
}

fn album_name(t: &LabelTrack<'_>) -> String {
    non_empty(t.album).map_or_else(|| "名前のないアルバム".to_owned(), str::to_owned)
}

/// 「最近のダウンロード」と zip の名前に使う組の名前（D-118 追記）。
///
/// - アルバム 1 つだけ: `アルバム — アルバムアーティスト`（アーティストが無ければアルバムだけ）
/// - それ以外: 先頭（曲の id 順）のアルバム名か曲名に `ほか N アルバム` / `ほか N 曲` /
///   `ほか N アルバムと M 曲`
///
/// アルバムに属さない曲は 1 曲ずつ数える。空なら None
pub fn download_label(tracks: &[LabelTrack<'_>]) -> Option<String> {
    let first = tracks.first()?;
    let mut albums: Vec<i64> = Vec::new();
    let mut loose = 0usize;
    for t in tracks {
        match t.album_id {
            Some(id) if !albums.contains(&id) => albums.push(id),
            Some(_) => {}
            None => loose += 1,
        }
    }
    if albums.len() == 1 && loose == 0 {
        let name = album_name(first);
        return Some(match non_empty(first.albumartist) {
            Some(a) => format!("{name} — {a}"),
            None => name,
        });
    }
    let (head, rest_albums, rest_tracks) = match first.album_id {
        Some(_) => (album_name(first), albums.len() - 1, loose),
        None => (track_name(first), albums.len(), loose - 1),
    };
    Some(match (rest_albums, rest_tracks) {
        (0, 0) => head,
        (a, 0) => format!("{head} ほか {a} アルバム"),
        (0, n) => format!("{head} ほか {n} 曲"),
        (a, n) => format!("{head} ほか {a} アルバムと {n} 曲"),
    })
}

/// zip の名前に使う組の名前の長さの上限（文字数）
const ZIP_LABEL_MAX_CHARS: usize = 80;

/// 落とす zip のファイル名（`<組の名前> (MP3 320k).zip`）。名前に使えない文字（`/ \ : * ? " < > |` と
/// 制御文字）は `_` にし、組の名前は [`ZIP_LABEL_MAX_CHARS`] 文字で切る。組の名前が無ければ None
pub fn zip_file_name(label: Option<&str>, format: Format, bitrate: Option<u32>) -> Option<String> {
    let label = non_empty(label)?;
    let mut safe: String = label
        .chars()
        .map(|c| match c {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            c if c.is_control() => '_',
            c => c,
        })
        .take(ZIP_LABEL_MAX_CHARS)
        .collect();
    // 末尾の空白とドットは Windows で消えるので落とす
    while safe.ends_with([' ', '.']) {
        safe.pop();
    }
    if safe.is_empty() {
        return None;
    }
    let spec = match bitrate {
        Some(k) => format!("{} {k}k", format.label()),
        None => format.label().to_owned(),
    };
    Some(format!("{safe} ({spec}).zip"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copy_only_for_same_codec() {
        assert_eq!(action_for(Codec::Flac, Format::Flac), Action::Copy);
        assert_eq!(
            action_for(Codec::Alac, Format::Aac),
            Action::Transcode {
                lossy_to_lossy: false
            }
        );
        assert_eq!(
            action_for(Codec::Opus, Format::Mp3),
            Action::Transcode {
                lossy_to_lossy: true
            }
        );
        assert_eq!(
            action_for(Codec::Ogg, Format::Opus),
            Action::Transcode {
                lossy_to_lossy: true
            }
        );
        assert_eq!(
            action_for(Codec::Mp3, Format::Wav),
            Action::Transcode {
                lossy_to_lossy: false
            }
        );
        assert_eq!(action_for(Codec::Wav, Format::Wav), Action::Copy);
    }

    #[test]
    fn bitrate_defaults_and_whitelist() {
        assert_eq!(resolve_bitrate(Format::Aac, None).unwrap(), Some(256));
        assert_eq!(resolve_bitrate(Format::Opus, None).unwrap(), Some(160));
        assert_eq!(resolve_bitrate(Format::Mp3, None).unwrap(), Some(320));
        assert_eq!(resolve_bitrate(Format::Mp3, Some(192)).unwrap(), Some(192));
        assert!(resolve_bitrate(Format::Mp3, Some(200)).is_err());
        assert_eq!(resolve_bitrate(Format::Flac, None).unwrap(), None);
        assert!(resolve_bitrate(Format::Wav, Some(320)).is_err());
    }

    #[test]
    fn estimate_copy_uses_size_and_wav_uses_pcm() {
        let r = SizeInput {
            codec: Codec::Flac,
            size: 30_000_000,
            duration_ms: 180_000,
            sample_rate: Some(44_100),
            channels: Some(2),
            bit_depth: Some(16),
        };
        assert_eq!(estimate_bytes(&r, Format::Flac, None), 30_000_000);
        assert_eq!(estimate_bytes(&r, Format::Wav, None), 180 * 44_100 * 2 * 2);
        assert_eq!(
            estimate_bytes(&r, Format::Mp3, Some(320)),
            180 * 320_000 / 8
        );
    }

    #[test]
    fn estimate_lossy_source_to_wav_assumes_16bit_and_flac_is_six_tenths() {
        let r = SizeInput {
            codec: Codec::Opus,
            size: 5_000_000,
            duration_ms: 10_000,
            sample_rate: None,
            channels: None,
            bit_depth: Some(24),
        };
        assert_eq!(estimate_bytes(&r, Format::Wav, None), 10 * 44_100 * 2 * 2);
        assert_eq!(
            estimate_bytes(&r, Format::Flac, None),
            10 * 44_100 * 2 * 2 * 6 / 10
        );
    }

    #[test]
    fn cover_allowance_only_for_transcoded_non_wav() {
        assert_eq!(
            cover_allowance(Codec::Flac, Format::Aac, true),
            COVER_ESTIMATE_BYTES
        );
        assert_eq!(cover_allowance(Codec::Flac, Format::Aac, false), 0);
        // そのまま入れる曲は原本のまま
        assert_eq!(cover_allowance(Codec::Flac, Format::Flac, true), 0);
        // WAV には埋めない
        assert_eq!(cover_allowance(Codec::Flac, Format::Wav, true), 0);
        assert_eq!(
            cover_allowance(Codec::Opus, Format::Mp3, true),
            COVER_ESTIMATE_BYTES
        );
    }

    #[test]
    fn entry_names_dedupe_casefold() {
        let n = entry_names(
            &[
                "A/01 - Intro.flac",
                "B/01 - intro.FLAC",
                "C/01 - Intro.opus",
            ],
            Format::Mp3,
        );
        assert_eq!(
            n,
            vec!["01 - Intro.mp3", "01 - intro (2).mp3", "01 - Intro (3).mp3"]
        );
    }

    #[test]
    fn entry_names_fit_255_bytes() {
        // 日本語 85 文字（255 バイト）の名前を、短い拡張子から長い拡張子へ替える
        let stem = "あ".repeat(85);
        let a = format!("A/{stem}.m4a");
        let b = format!("B/{stem}.opus");
        let n = entry_names(&[&a, &b], Format::Flac);
        for name in &n {
            assert!(name.len() <= MAX_ENTRY_NAME_BYTES, "{} バイト", name.len());
            assert!(std::str::from_utf8(name.as_bytes()).is_ok());
        }
        assert!(n[0].ends_with(".flac"));
        assert!(n[1].ends_with(" (2).flac"), "{}", n[1]);
        assert_ne!(path_key(&n[0]), path_key(&n[1]));
        // 短い名前はそのまま
        assert_eq!(entry_names(&["A/x.flac"], Format::Mp3), vec!["x.mp3"]);
    }

    #[test]
    fn format_serde_and_fromstr() {
        let f: Format = serde_json::from_str("\"aac\"").unwrap();
        assert_eq!(f, Format::Aac);
        assert_eq!("opus".parse::<Format>(), Ok(Format::Opus));
        assert!("ogg".parse::<Format>().is_err());
        assert_eq!(Format::Aac.ext(), "m4a");
    }
    fn lt<'a>(
        album_id: Option<i64>,
        album: &'a str,
        artist: &'a str,
        title: &'a str,
    ) -> LabelTrack<'a> {
        LabelTrack {
            album_id,
            album: Some(album),
            albumartist: Some(artist),
            title: Some(title),
            rel_path: "x/01 - song.flac",
        }
    }

    #[test]
    fn label_single_album() {
        let t = [
            lt(Some(1), "Alb", "Art", "a"),
            lt(Some(1), "Alb", "Art", "b"),
        ];
        assert_eq!(download_label(&t).as_deref(), Some("Alb — Art"));
        let t = [lt(Some(1), "Alb", "", "a")];
        assert_eq!(download_label(&t).as_deref(), Some("Alb"));
        let t = [lt(Some(1), " ", "Art", "a")];
        assert_eq!(
            download_label(&t).as_deref(),
            Some("名前のないアルバム — Art")
        );
    }

    #[test]
    fn label_many_albums_and_loose() {
        let t = [
            lt(Some(2), "B", "X", "a"),
            lt(Some(1), "A", "Y", "b"),
            lt(Some(2), "B", "X", "c"),
            lt(Some(3), "C", "Z", "d"),
        ];
        assert_eq!(download_label(&t).as_deref(), Some("B ほか 2 アルバム"));
        let t = [
            lt(Some(1), "A", "Y", "a"),
            lt(None, "", "", "s1"),
            lt(None, "", "", "s2"),
        ];
        assert_eq!(download_label(&t).as_deref(), Some("A ほか 2 曲"));
        let t = [
            lt(Some(1), "A", "Y", "a"),
            lt(Some(2), "B", "Y", "b"),
            lt(None, "", "", "s1"),
        ];
        assert_eq!(
            download_label(&t).as_deref(),
            Some("A ほか 1 アルバムと 1 曲")
        );
    }

    #[test]
    fn label_loose_tracks() {
        let t = [lt(None, "", "", "Song")];
        assert_eq!(download_label(&t).as_deref(), Some("Song"));
        let t = [
            lt(None, "", "", "Song"),
            lt(None, "", "", "Other"),
            lt(Some(1), "A", "", "x"),
        ];
        assert_eq!(
            download_label(&t).as_deref(),
            Some("Song ほか 1 アルバムと 1 曲")
        );
        let no_title = LabelTrack {
            album_id: None,
            album: None,
            albumartist: None,
            title: None,
            rel_path: "_Unsorted/a/03 - Name.opus",
        };
        assert_eq!(download_label(&[no_title]).as_deref(), Some("03 - Name"));
        assert_eq!(download_label(&[]), None);
    }

    #[test]
    fn zip_name_sanitizes_and_truncates() {
        assert_eq!(
            zip_file_name(Some("A/B: C?"), Format::Mp3, Some(320)).as_deref(),
            Some("A_B_ C_ (MP3 320k).zip")
        );
        assert_eq!(
            zip_file_name(Some("Alb — Art"), Format::Flac, None).as_deref(),
            Some("Alb — Art (FLAC).zip")
        );
        assert_eq!(
            zip_file_name(Some("x\ny."), Format::Wav, None).as_deref(),
            Some("x_y (WAV).zip")
        );
        let long = "あ".repeat(100);
        let n = zip_file_name(Some(&long), Format::Opus, Some(160)).unwrap();
        assert_eq!(n, format!("{} (Opus 160k).zip", "あ".repeat(80)));
        assert_eq!(zip_file_name(None, Format::Mp3, None), None);
        assert_eq!(zip_file_name(Some("  "), Format::Mp3, None), None);
        assert_eq!(zip_file_name(Some(".."), Format::Mp3, None), None);
    }
}
