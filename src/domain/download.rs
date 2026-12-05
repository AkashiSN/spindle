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

/// zip の中のファイル名を作る。`rel_path` のファイル名部分を平らに並べ、拡張子を
/// 形式のものに替える。`path_key` が衝突したら拡張子の前に ` (2)`、` (3)`… を付ける。
/// 入力順を保つ。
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
            let cand = if n == 1 {
                format!("{stem}.{}", target.ext())
            } else {
                format!("{stem} ({n}).{}", target.ext())
            };
            if used.insert(path_key(&cand)) {
                break cand;
            }
            n += 1;
        };
        out.push(name);
    }
    out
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
    fn format_serde_and_fromstr() {
        let f: Format = serde_json::from_str("\"aac\"").unwrap();
        assert_eq!(f, Format::Aac);
        assert_eq!("opus".parse::<Format>(), Ok(Format::Opus));
        assert!("ogg".parse::<Format>().is_err());
        assert_eq!(Format::Aac.ext(), "m4a");
    }
}
