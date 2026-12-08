//! 吸い出した raw PCM を `flac` でトラックごとにエンコードし、STREAMINFO の MD5 を PCM の MD5 と
//! 照合する共有部分。サーバ（`cd::place`）と Mac の agent が同じ引数列・同じ照合で通す。
//! タグ書きはここに含めない（サーバだけが書く）。

use std::fs::File;
use std::io::Read;
use std::path::Path;
use std::time::Duration;

use md5::{Digest as _, Md5};
use tokio_util::sync::CancellationToken;

use crate::flacinfo::flac_streaminfo_md5;
use crate::process::{ExternalCommand, PathStyle, ProcessError};
use crate::toc::Toc;
use crate::TrackLayout;

/// 1 トラックのエンコードのタイムアウト
pub const ENCODE_TIMEOUT: Duration = Duration::from_secs(1800);

#[derive(Debug, thiserror::Error)]
pub enum EncodeError {
    #[error("flac のエンコードに失敗: {0}")]
    Process(ProcessError),
    #[error("FLAC の MD5 が吸い出した PCM と一致しない")]
    Md5Mismatch,
    #[error("入出力エラー: {0}")]
    Io(#[from] std::io::Error),
    #[error("キャンセルされた")]
    Cancelled,
}

/// 1 トラック分のエンコード指定（raw PCM の `skip..until` サンプルを `out` へ）
pub struct RawEncode<'a> {
    pub flac: &'a Path,
    pub compression: u8,
    pub pcm: &'a Path,
    pub skip: u64,
    pub until: u64,
    pub out: &'a Path,
}

/// トラックごとの PCM の MD5（STREAMINFO と同じ LE インターリーブのバイト列の MD5）。
/// ファイル長が `total_samples × 4` でなければ `InvalidData`
pub fn pcm_md5s(pcm: &Path, layout: &TrackLayout) -> std::io::Result<Vec<[u8; 16]>> {
    let mut f = File::open(pcm)?;
    let expected = layout.total_samples() * 4;
    let actual = f.metadata()?.len();
    if actual != expected {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("PCM の長さが TOC と合わない: 期待 {expected}、実際 {actual}"),
        ));
    }
    let mut buf = vec![0u8; 64 * 1024];
    let mut out = Vec::with_capacity(layout.track_count());
    for &n in layout.lengths() {
        let mut remaining = n * 4;
        let mut h = Md5::new();
        while remaining > 0 {
            let want = (buf.len() as u64).min(remaining) as usize;
            f.read_exact(&mut buf[..want])?;
            h.update(&buf[..want]);
            remaining -= want as u64;
        }
        out.push(<[u8; 16]>::from(h.finalize()));
    }
    Ok(out)
}

/// 音声トラック順のファイル名（`NN.flac`。TOC の番号）。名前での対応付けの鍵になるので、承認で
/// 変わる値（タイトル）を入れない
pub fn track_file_names(toc: &Toc) -> Vec<String> {
    toc.audio_tracks()
        .map(|t| format!("{:02}.flac", t.number))
        .collect()
}

/// `flac` の起動コマンド（引数列はサーバと Mac で同一）
pub fn raw_encode_command(e: &RawEncode<'_>) -> ExternalCommand {
    let level = format!("-{}", e.compression.min(8));
    ExternalCommand::new(e.flac)
        .path_style(PathStyle::DoubleDash)
        .args([
            level.as_str(),
            "--verify",
            "--silent",
            "--force-raw-format",
            "--endian=little",
            "--sign=signed",
            "--channels=2",
            "--bps=16",
            "--sample-rate=44100",
        ])
        .arg(format!("--skip={}", e.skip))
        .arg(format!("--until={}", e.until))
        .arg("-o")
        .arg(e.out)
        .path_arg(e.pcm)
        .timeout(ENCODE_TIMEOUT)
}

/// 1 トラックをエンコードする（MD5 の照合は [`verify_streaminfo_md5`] で別に行う）
pub async fn encode_raw_track(
    e: RawEncode<'_>,
    token: &CancellationToken,
) -> Result<(), EncodeError> {
    raw_encode_command(&e)
        .run(token)
        .await
        .map(|_| ())
        .map_err(|err| match err {
            ProcessError::Cancelled => EncodeError::Cancelled,
            other => EncodeError::Process(other),
        })
}

/// FLAC の STREAMINFO の MD5 が期待値と一致するか。未設定（全ゼロ）は不一致
pub fn verify_streaminfo_md5(path: &Path, expected: [u8; 16]) -> Result<(), EncodeError> {
    let mut f = File::open(path)?;
    let md5 = flac_streaminfo_md5(&mut f).map_err(|e| std::io::Error::other(e.to_string()))?;
    if md5 == Some(expected) {
        Ok(())
    } else {
        Err(EncodeError::Md5Mismatch)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn flac_available() -> bool {
        std::process::Command::new("flac")
            .arg("--version")
            .output()
            .is_ok_and(|o| o.status.success())
    }

    #[test]
    fn encode_args_match_server() {
        let e = RawEncode {
            flac: Path::new("flac"),
            compression: 9,
            pcm: Path::new("/t/a.pcm"),
            skip: 0,
            until: 588,
            out: Path::new("/t/o.flac"),
        };
        assert_eq!(
            raw_encode_command(&e).arg_list(),
            [
                "-8",
                "--verify",
                "--silent",
                "--force-raw-format",
                "--endian=little",
                "--sign=signed",
                "--channels=2",
                "--bps=16",
                "--sample-rate=44100",
                "--skip=0",
                "--until=588",
                "-o",
                "/t/o.flac",
                "--",
                "/t/a.pcm"
            ]
        );
    }

    #[test]
    fn pcm_md5s_rejects_wrong_length() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("d.pcm");
        let layout = TrackLayout::from_sample_counts([588, 1176]).unwrap();
        let full = vec![1u8; (588 + 1176) * 4];
        std::fs::write(&p, &full).unwrap();
        let md5s = pcm_md5s(&p, &layout).unwrap();
        assert_eq!(md5s.len(), 2);
        assert_eq!(md5s[0], <[u8; 16]>::from(Md5::digest(&full[..588 * 4])));
        std::fs::write(&p, &full[..full.len() - 4]).unwrap();
        let err = pcm_md5s(&p, &layout).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
    }

    #[tokio::test]
    async fn encode_then_verify_md5_roundtrip() {
        if !flac_available() {
            eprintln!("flac が無いので skip");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let pcm = dir.path().join("d.pcm");
        let counts = [4410u64, 8820];
        let layout = TrackLayout::from_sample_counts(counts).unwrap();
        let bytes: Vec<u8> = (0..layout.total_samples() * 4)
            .map(|i| (i.wrapping_mul(31) % 251) as u8)
            .collect();
        std::fs::write(&pcm, &bytes).unwrap();
        let md5s = pcm_md5s(&pcm, &layout).unwrap();
        let token = CancellationToken::new();
        let mut skip = 0;
        for (i, &len) in counts.iter().enumerate() {
            let out = dir.path().join(format!("{i}.flac"));
            encode_raw_track(
                RawEncode {
                    flac: Path::new("flac"),
                    compression: 5,
                    pcm: &pcm,
                    skip,
                    until: skip + len,
                    out: &out,
                },
                &token,
            )
            .await
            .unwrap();
            skip += len;
            verify_streaminfo_md5(&out, md5s[i]).unwrap();
            let mut wrong = md5s[i];
            wrong[0] ^= 1;
            assert!(matches!(
                verify_streaminfo_md5(&out, wrong),
                Err(EncodeError::Md5Mismatch)
            ));
        }
    }
}
