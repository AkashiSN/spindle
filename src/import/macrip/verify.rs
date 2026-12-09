//! 揃ったファイルの照合（計画 5 Task 3。設計 §5「受信の検証」）。
//!
//! ヘッダの比較だけで済ませない: sha256（転送の破損）と、全部デコードした PCM の MD5・サンプル数・
//! 44.1kHz / 16bit / 2ch（音声の同一性）を両方見る。サンプル数は begin の [`super::validate_manifest`] で
//! TOC のトラック長と一致することを確かめてあるので、ここで `expect.samples` と比べれば TOC の長さとも合う。
//! ブロッキングなので照合係（[`super::MacRipVerifier`]）が `spawn_blocking` で呼ぶ

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};

use md5::{Digest as _, Md5};
use sha2::Sha256;
use spindle_cd::sendproto::ManifestFile;

use crate::media::fingerprint::{decode_s16, flac_streaminfo, FingerprintError};

/// CD-DA の形式
const CD_SAMPLE_RATE: u32 = 44_100;
const CD_CHANNELS: u32 = 2;
const CD_BITS: u32 = 16;

/// 照合が通らなかった理由。文は受信記録の `reason` と Mac の画面にそのまま出る
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum VerifyFailure {
    #[error("sha256 が Mac の取り込みと一致しません（転送の途中で壊れた可能性があります）")]
    Sha256,
    #[error("CD の形式（44.1kHz・16bit・2ch）と合いません: {0}")]
    Format(String),
    #[error("サンプル数が Mac の取り込みと一致しません（期待 {expected}、実際 {got}）")]
    Samples { expected: u64, got: u64 },
    #[error("PCM の MD5 が Mac の取り込みと一致しません")]
    PcmMd5,
    #[error("デコードできません: {0}")]
    Decode(String),
    /// 読み取りの一時的な失敗。ファイルの不良ではないので、照合係はファイルを戻さず Verifying のまま残し、
    /// 次に触れたときに照合し直す（続けば照合係が [`super::verifier::MAX_STRIKES`] 回で Decode の失敗にする）
    #[error("読み取りに失敗しました: {0}")]
    Io(String),
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    bytes.iter().fold(String::new(), |mut s, b| {
        let _ = write!(s, "{b:02x}");
        s
    })
}

fn read_error(e: std::io::Error) -> VerifyFailure {
    VerifyFailure::Io(e.to_string())
}

/// 読み取り・デコードの失敗の分類。読み取りの I/O の失敗（[`FingerprintError::Io`]、symphonia の `IoError`）は
/// 一時的な失敗として [`VerifyFailure::Io`] にする（sha256 は通っているので、中身は Mac が送ったものと同じ。
/// 続けば照合係が回数で照合の失敗にする）。それ以外は `other`（STREAMINFO なら Format、デコードなら Decode）
fn classify(e: FingerprintError, other: fn(String) -> VerifyFailure) -> VerifyFailure {
    match e {
        FingerprintError::Io(e) => read_error(e),
        FingerprintError::Decode(symphonia::core::errors::Error::IoError(e)) => read_error(e),
        e => other(e.to_string()),
    }
}

/// `file`（受け取った `NN.flac`）を `expect`（送信のマニフェストの期待値）と照合する:
/// sha256（ストリームで）→ STREAMINFO が 44100 Hz・2 ch・16 bit・total_samples == `expect.samples` →
/// 全部デコードし、LE の i16 バイト列の MD5 == `expect.pcm_md5`、フレーム数 == `expect.samples`
pub fn verify_file(mut file: File, expect: &ManifestFile) -> Result<(), VerifyFailure> {
    let mut sha = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = file.read(&mut buf).map_err(read_error)?;
        if n == 0 {
            break;
        }
        sha.update(&buf[..n]);
    }
    if hex(&sha.finalize()) != expect.sha256 {
        return Err(VerifyFailure::Sha256);
    }

    file.seek(SeekFrom::Start(0)).map_err(read_error)?;
    let info = flac_streaminfo(&mut file).map_err(|e| classify(e, VerifyFailure::Format))?;
    if info.sample_rate != CD_SAMPLE_RATE
        || info.channels != CD_CHANNELS
        || info.bits_per_sample != CD_BITS
    {
        return Err(VerifyFailure::Format(format!(
            "{} Hz・{} bit・{} ch",
            info.sample_rate, info.bits_per_sample, info.channels
        )));
    }
    if info.total_samples != expect.samples {
        return Err(VerifyFailure::Format(format!(
            "STREAMINFO のサンプル数 {} が期待 {} と合いません",
            info.total_samples, expect.samples
        )));
    }

    file.seek(SeekFrom::Start(0)).map_err(read_error)?;
    let mut md5 = Md5::new();
    let mut le = Vec::new();
    let frames = decode_s16(file, Some("flac"), |samples| {
        le.clear();
        le.reserve(samples.len() * 2);
        for s in samples {
            le.extend_from_slice(&s.to_le_bytes());
        }
        md5.update(&le);
        Ok(())
    })
    .map_err(|e| classify(e, VerifyFailure::Decode))?;
    if frames != expect.samples {
        return Err(VerifyFailure::Samples {
            expected: expect.samples,
            got: frames,
        });
    }
    if hex(&md5.finalize()) != expect.pcm_md5 {
        return Err(VerifyFailure::PcmMd5);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn io_errors_from_streaminfo_and_decode_are_transient() {
        use symphonia::core::errors::Error as SymphoniaError;
        let io = || std::io::Error::other("EIO");
        assert!(matches!(
            classify(FingerprintError::Io(io()), VerifyFailure::Format),
            VerifyFailure::Io(_)
        ));
        assert!(matches!(
            classify(FingerprintError::Io(io()), VerifyFailure::Decode),
            VerifyFailure::Io(_)
        ));
        assert!(matches!(
            classify(
                FingerprintError::Decode(SymphoniaError::IoError(io())),
                VerifyFailure::Decode
            ),
            VerifyFailure::Io(_)
        ));
        // 読み取り以外の失敗は今までどおり
        assert!(matches!(
            classify(FingerprintError::NotFlac, VerifyFailure::Format),
            VerifyFailure::Format(_)
        ));
        assert!(matches!(
            classify(
                FingerprintError::Decode(SymphoniaError::DecodeError("bad frame")),
                VerifyFailure::Decode
            ),
            VerifyFailure::Decode(_)
        ));
        assert!(matches!(
            classify(
                FingerprintError::Unsupported("24 bit".into()),
                VerifyFailure::Decode
            ),
            VerifyFailure::Decode(_)
        ));
    }

    #[test]
    fn failure_messages_are_japanese() {
        assert_eq!(
            VerifyFailure::PcmMd5.to_string(),
            "PCM の MD5 が Mac の取り込みと一致しません"
        );
        assert!(VerifyFailure::Samples {
            expected: 2,
            got: 1
        }
        .to_string()
        .contains("期待 2、実際 1"));
    }
}
