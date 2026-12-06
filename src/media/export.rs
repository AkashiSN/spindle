//! ダウンロード用の変換（ffmpeg 1 パス）。Library のファイルを指定の形式へ書き出す。
//!
//! 基本タグは `-map_metadata 0` で引き継ぎ、ReplayGain 系は空値指定で落とす。音量は変えない
//! （`-af` を使わない。書き出し先では RG タグも載せない）。空値指定は既知のキーにしか効かないので、
//! 書き出した後に lofty で読み直し、`REPLAYGAIN_*` / `R128_*`（大小文字を問わない）のキーを
//! すべて消す（[`finish_tags`]。`REPLAYGAIN_TRACK_MINMAX` などの未知のキーも残さない）。
//!
//! Opus / Ogg は タグを音声ストリーム側に持つので、グローバルとストリームの両方から
//! 出力のグローバルへ写し、RG のキーも両方の階層で空にする（ffmpeg のキー照合は大文字小文字を区別しない）。
//! `-map 0:a:0` は原本の埋め込み画像を落とす。カバー画像を入れる指定なら、同じ後処理で縮めた 1 枚
//! （[`ExportEncoder::encode`] の `cover`）を埋める。

use std::fs::File;
use std::path::{Path, PathBuf};

use lofty::picture::Picture;
use tokio_util::sync::CancellationToken;

use crate::domain::download::Format;
use crate::jobs::process::{ExternalCommand, PathStyle};
use crate::media::encode::{EncodeError, FlacEncoder, STEP_TIMEOUT};

/// AAC / MP3 の上限サンプルレート
const MAX_RATE: u32 = 48_000;

/// 落とす ReplayGain 系のキー
const RG_KEYS: [&str; 10] = [
    "REPLAYGAIN_TRACK_GAIN",
    "REPLAYGAIN_TRACK_PEAK",
    "REPLAYGAIN_TRACK_RANGE",
    "REPLAYGAIN_ALBUM_GAIN",
    "REPLAYGAIN_ALBUM_PEAK",
    "REPLAYGAIN_ALBUM_RANGE",
    "REPLAYGAIN_REFERENCE_LOUDNESS",
    "R128_TRACK_GAIN",
    "R128_ALBUM_GAIN",
    "REPLAYGAIN_ALGORITHM",
];

/// 1 曲ぶんの変換指定
#[derive(Debug, Clone)]
pub struct ExportSpec {
    pub format: Format,
    /// kbps（flac / wav では None）
    pub bitrate: Option<u32>,
    /// 原本が可逆か
    pub source_lossless: bool,
    pub sample_rate: Option<u32>,
    pub channels: Option<u32>,
    pub bit_depth: Option<u32>,
}

/// 入力（`-i /dev/stdin`）から出力形式の指定までの引数。出力パスは含めない
pub fn ffmpeg_args(spec: &ExportSpec) -> Vec<String> {
    let mut a: Vec<String> = [
        "-hide_banner",
        "-nostdin",
        "-loglevel",
        "error",
        "-y",
        "-i",
        "/dev/stdin",
        "-map",
        "0:a:0",
        "-vn",
        "-map_metadata",
        "0",
        "-map_metadata",
        "0:s:a:0",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    for k in RG_KEYS {
        a.push("-metadata".into());
        a.push(format!("{k}="));
        a.push("-metadata:s:a:0".into());
        a.push(format!("{k}="));
    }
    let over_48k = spec.sample_rate.is_some_and(|r| r > MAX_RATE);
    let push = |a: &mut Vec<String>, xs: &[&str]| a.extend(xs.iter().map(|s| s.to_string()));
    let kbps = |d: u32| format!("{}k", spec.bitrate.unwrap_or(d));
    // 可逆原本は 24bit を保つ。非可逆原本は 16bit
    let deep = spec.source_lossless && spec.bit_depth.is_some_and(|b| b > 16);
    match spec.format {
        Format::Aac => {
            if over_48k {
                push(&mut a, &["-ar", "48000"]);
            }
            push(&mut a, &["-c:a", "aac", "-b:a", &kbps(256), "-f", "mp4"]);
        }
        Format::Opus => {
            push(&mut a, &["-ar", "48000"]);
            push(
                &mut a,
                &["-c:a", "libopus", "-b:a", &kbps(160), "-f", "opus"],
            );
        }
        Format::Mp3 => {
            if over_48k {
                push(&mut a, &["-ar", "48000"]);
            }
            if spec.channels.is_some_and(|c| c > 2) {
                push(&mut a, &["-ac", "2"]);
            }
            push(
                &mut a,
                &["-c:a", "libmp3lame", "-b:a", &kbps(320), "-f", "mp3"],
            );
        }
        Format::Flac => {
            // 32bit の可逆原本もあえて 24bit に丸める（32bit FLAC は ffmpeg では実験的エンコーダが要り、
            // 読める再生側も限られる。R3）
            if deep {
                push(
                    &mut a,
                    &["-sample_fmt", "s32", "-bits_per_raw_sample", "24"],
                );
            } else {
                push(&mut a, &["-sample_fmt", "s16"]);
            }
            push(&mut a, &["-c:a", "flac", "-f", "flac"]);
        }
        Format::Wav => {
            let codec = match spec.bit_depth {
                Some(b) if deep => FlacEncoder::pcm_codec(b).unwrap_or("pcm_s24le"),
                _ => "pcm_s16le",
            };
            push(&mut a, &["-c:a", codec, "-f", "wav"]);
        }
    }
    a
}

/// ダウンロード用の変換器
#[derive(Debug, Clone)]
pub struct ExportEncoder {
    ffmpeg: PathBuf,
}

impl ExportEncoder {
    pub fn new(ffmpeg: impl Into<PathBuf>) -> Self {
        Self {
            ffmpeg: ffmpeg.into(),
        }
    }

    /// ffmpeg の場所（カバー画像の縮小にも使う）
    pub fn ffmpeg(&self) -> &Path {
        &self.ffmpeg
    }

    /// `source`（読み取りで開いた Library のファイル）を `spec` の形式で `out` へ書く。`cover` があれば
    /// その 1 枚を埋める。失敗・キャンセル時に `out` が残るかもしれないので、呼び出し側（`TempGuard`）が片付ける
    pub async fn encode(
        &self,
        source: File,
        spec: &ExportSpec,
        out: &Path,
        cover: Option<Picture>,
        token: &CancellationToken,
    ) -> Result<(), EncodeError> {
        ExternalCommand::new(&self.ffmpeg)
            .path_style(PathStyle::DotSlash)
            .args(ffmpeg_args(spec))
            .path_arg(out)
            .stdin_file(source)
            .timeout(STEP_TIMEOUT)
            .run(token)
            .await?;
        let out = out.to_path_buf();
        let ext = spec.format.ext();
        tokio::task::spawn_blocking(move || finish_tags(&out, ext, cover.as_ref()))
            .await
            .map_err(|e| EncodeError::Retag(format!("タグの後処理が止まった: {e}")))?
    }
}

/// ReplayGain 系のキーか（`REPLAYGAIN_*` / `R128_*`。大小文字を問わない）
pub fn is_replaygain_key(key: &str) -> bool {
    let k = key.to_ascii_uppercase();
    k.starts_with("REPLAYGAIN_") || k.starts_with("R128_")
}

/// 書き出したファイル `out`（拡張子 `ext`）から ReplayGain 系のキーをすべて消し、`cover` があれば
/// 埋め込み画像をその 1 枚にする。どちらも無ければ書かない。
/// 開けない・書けないは `Io`（環境の失敗）、タグを解釈できないは `Retag`（その曲だけ飛ばす）
pub fn finish_tags(out: &Path, ext: &str, cover: Option<&Picture>) -> Result<(), EncodeError> {
    use crate::domain::tags::{read_audio_file, write_tag_changes, TagChange, TagWriteError};

    let file = File::open(out)?;
    let af = read_audio_file(file, Some(ext))
        .map_err(|e| EncodeError::Retag(format!("読めない: {e}")))?;
    let mut keys: Vec<&str> = af
        .tags
        .items()
        .iter()
        .map(|(k, _)| k.as_str())
        .filter(|k| is_replaygain_key(k))
        .collect();
    keys.sort_unstable();
    keys.dedup();
    if keys.is_empty() && cover.is_none() {
        return Ok(());
    }
    let changes: Vec<TagChange> = keys
        .into_iter()
        .map(|k| TagChange {
            key: k.to_owned(),
            values: None,
        })
        .collect();
    let mut file = File::options().read(true).write(true).open(out)?;
    write_tag_changes(
        &mut file,
        Some(ext),
        &changes,
        cover.map(std::slice::from_ref),
    )
    .map_err(|e| match e {
        TagWriteError::Io(io) => EncodeError::Io(io),
        other => EncodeError::Retag(other.to_string()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(format: Format) -> ExportSpec {
        ExportSpec {
            format,
            bitrate: None,
            source_lossless: true,
            sample_rate: Some(44_100),
            channels: Some(2),
            bit_depth: Some(16),
        }
    }

    fn has(a: &[String], pair: &[&str]) -> bool {
        a.windows(pair.len())
            .any(|w| w.iter().zip(pair).all(|(x, y)| x == y))
    }

    #[test]
    fn args_mp3_downmix_and_resample() {
        let mut s = spec(Format::Mp3);
        s.bitrate = Some(320);
        s.sample_rate = Some(96_000);
        s.channels = Some(6);
        let a = ffmpeg_args(&s);
        assert!(has(&a, &["-ar", "48000"]));
        assert!(has(&a, &["-ac", "2"]));
        assert!(has(&a, &["-c:a", "libmp3lame"]));
        assert!(has(&a, &["-b:a", "320k"]));
    }

    #[test]
    fn args_opus_always_48k() {
        let mut s = spec(Format::Opus);
        s.bitrate = Some(160);
        let a = ffmpeg_args(&s);
        assert!(has(&a, &["-ar", "48000"]));
        assert!(has(&a, &["-c:a", "libopus"]));
        assert!(has(&a, &["-b:a", "160k"]));
    }

    #[test]
    fn args_wav_keeps_24bit() {
        let mut s = spec(Format::Wav);
        s.bit_depth = Some(24);
        assert!(has(&ffmpeg_args(&s), &["-c:a", "pcm_s24le"]));
    }

    #[test]
    fn args_wav_keeps_32bit() {
        let mut s = spec(Format::Wav);
        s.bit_depth = Some(32);
        assert!(has(&ffmpeg_args(&s), &["-c:a", "pcm_s32le"]));
    }

    #[test]
    fn args_wav_lossy_is_16bit() {
        let mut s = spec(Format::Wav);
        s.source_lossless = false;
        s.bit_depth = None;
        assert!(has(&ffmpeg_args(&s), &["-c:a", "pcm_s16le"]));
    }

    #[test]
    fn replaygain_keys_are_matched_by_prefix_case_insensitively() {
        for k in [
            "REPLAYGAIN_TRACK_GAIN",
            "REPLAYGAIN_TRACK_MINMAX",
            "replaygain_xyz",
            "R128_TRACK_GAIN",
            "r128_foo",
        ] {
            assert!(is_replaygain_key(k), "{k}");
        }
        for k in [
            "TITLE",
            "REPLAYGAIN",
            "R128",
            "XREPLAYGAIN_TRACK_GAIN",
            "ITUNNORM",
        ] {
            assert!(!is_replaygain_key(k), "{k}");
        }
    }

    #[test]
    fn args_never_use_volume_filter() {
        for f in [
            Format::Flac,
            Format::Aac,
            Format::Opus,
            Format::Mp3,
            Format::Wav,
        ] {
            let a = ffmpeg_args(&spec(f));
            assert!(!a.iter().any(|x| x == "-af" || x.contains("volume")));
        }
    }
}
