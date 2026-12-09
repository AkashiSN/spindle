//! FLAC の STREAMINFO の読み取り（デコード不要）。サーバ（`media::fingerprint`）と Mac の agent が
//! 同じコードで MD5 を照合するために `spindle-cd` に置く。

use std::io::{Read, Seek, SeekFrom};

#[derive(Debug, thiserror::Error)]
pub enum FlacInfoError {
    #[error("FLAC ではない（fLaC マーカーが無い）")]
    NotFlac,
    #[error("STREAMINFO が無いか壊れている")]
    BadStreamInfo,
    #[error("読み取りに失敗: {0}")]
    Io(#[from] std::io::Error),
}

/// FLAC の STREAMINFO から非圧縮音声の MD5 を読む。全ゼロ（未設定）は `Ok(None)`。
/// 先頭の ID3v2 タグは読み飛ばす
pub fn flac_streaminfo_md5<R: Read + Seek>(r: R) -> Result<Option<[u8; 16]>, FlacInfoError> {
    let (_, md5) = flac_streaminfo_md5_at(r)?;
    Ok((md5 != [0u8; 16]).then_some(md5))
}

/// STREAMINFO の内容（デコード不要）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FlacStreamInfo {
    pub sample_rate: u32,
    pub channels: u32,
    pub bits_per_sample: u32,
    /// チャンネルをまたがないサンプル数。0 は不明
    pub total_samples: u64,
    /// 全ゼロは未設定
    pub md5: [u8; 16],
    /// MD5 16 バイトのファイル内オフセット
    pub md5_offset: u64,
}

/// STREAMINFO を読む。先頭の ID3v2 タグは読み飛ばす
pub fn flac_streaminfo<R: Read + Seek>(mut r: R) -> Result<FlacStreamInfo, FlacInfoError> {
    let (info, end) = read_streaminfo(&mut r)?;
    // 10..18: sample rate 20 bit、channels−1 3 bit、bps−1 5 bit、total samples 36 bit
    let packed = u64::from_be_bytes([
        info[10], info[11], info[12], info[13], info[14], info[15], info[16], info[17],
    ]);
    let sample_rate = (packed >> 44) as u32;
    let channels = ((packed >> 41) & 0x7) as u32 + 1;
    let bits_per_sample = ((packed >> 36) & 0x1f) as u32 + 1;
    let total_samples = packed & 0xf_ffff_ffff;
    let mut md5 = [0u8; 16];
    md5.copy_from_slice(&info[18..34]);
    Ok(FlacStreamInfo {
        sample_rate,
        channels,
        bits_per_sample,
        total_samples,
        md5,
        md5_offset: end - 16,
    })
}

/// STREAMINFO の MD5 16 バイトの位置（ファイル先頭からのオフセット）と現在値。全ゼロもそのまま返す。
/// MD5 の補填（P1-5b）はこの位置だけを書き換える
pub fn flac_streaminfo_md5_at<R: Read + Seek>(mut r: R) -> Result<(u64, [u8; 16]), FlacInfoError> {
    let (info, end) = read_streaminfo(&mut r)?;
    let mut md5 = [0u8; 16];
    md5.copy_from_slice(&info[18..34]);
    // 読み終えた位置から 16 バイト戻ったところが MD5
    Ok((end - 16, md5))
}

/// STREAMINFO の 34 バイトと、読み終えた位置
fn read_streaminfo<R: Read + Seek>(mut r: R) -> Result<([u8; 34], u64), FlacInfoError> {
    let mut marker = [0u8; 4];
    r.read_exact(&mut marker)?;
    if marker[..3] == *b"ID3" {
        // ID3v2 ヘッダ: "ID3" ver(2) flags(1) size(4, synchsafe)。footer フラグなら +10。
        // marker で "ID3" + ver 上位 1 バイトを読んでいるので残りは 6 バイト
        let mut rest = [0u8; 6];
        r.read_exact(&mut rest)?;
        let flags = rest[1];
        let size = rest[2..6]
            .iter()
            .fold(0u64, |acc, b| (acc << 7) | u64::from(b & 0x7f));
        let skip = size + if flags & 0x10 != 0 { 10 } else { 0 };
        r.seek(SeekFrom::Current(skip as i64))?;
        r.read_exact(&mut marker)?;
    }
    if &marker != b"fLaC" {
        return Err(FlacInfoError::NotFlac);
    }
    // STREAMINFO は必ず最初のメタデータブロック
    let mut header = [0u8; 4];
    r.read_exact(&mut header)?;
    let block_type = header[0] & 0x7f;
    let len = u32::from_be_bytes([0, header[1], header[2], header[3]]);
    if block_type != 0 || len != 34 {
        return Err(FlacInfoError::BadStreamInfo);
    }
    let mut info = [0u8; 34];
    r.read_exact(&mut info)
        .map_err(|_| FlacInfoError::BadStreamInfo)?;
    let end = r.stream_position()?;
    Ok((info, end))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn flac_bytes(md5: [u8; 16]) -> Vec<u8> {
        let mut v = b"fLaC".to_vec();
        v.extend([0x80, 0, 0, 34]);
        let mut info = [0u8; 34];
        // 44100 Hz, 2ch, 16bit, 1000 samples
        let packed: u64 = (44100u64 << 44) | (1u64 << 41) | (15u64 << 36) | 1000;
        info[10..18].copy_from_slice(&packed.to_be_bytes());
        info[18..34].copy_from_slice(&md5);
        v.extend(info);
        v
    }

    #[test]
    fn reads_fields_and_md5() {
        let b = flac_bytes([7; 16]);
        let i = flac_streaminfo(Cursor::new(&b)).unwrap();
        assert_eq!(
            (
                i.sample_rate,
                i.channels,
                i.bits_per_sample,
                i.total_samples
            ),
            (44100, 2, 16, 1000)
        );
        assert_eq!(i.md5, [7; 16]);
        assert_eq!(i.md5_offset, 4 + 4 + 18);
        assert_eq!(flac_streaminfo_md5(Cursor::new(&b)).unwrap(), Some([7; 16]));
    }

    #[test]
    fn zero_md5_is_none() {
        let b = flac_bytes([0; 16]);
        assert_eq!(flac_streaminfo_md5(Cursor::new(&b)).unwrap(), None);
    }

    #[test]
    fn skips_id3v2() {
        let mut b = b"ID3\x04\x00\x00\x00\x00\x00\x05".to_vec();
        b.extend([0u8; 5]);
        b.extend(flac_bytes([3; 16]));
        assert_eq!(flac_streaminfo_md5(Cursor::new(&b)).unwrap(), Some([3; 16]));
    }

    #[test]
    fn rejects_non_flac() {
        assert!(matches!(
            flac_streaminfo(Cursor::new(b"RIFFxxxxxxxxxxxxxxxx".to_vec())),
            Err(FlacInfoError::NotFlac)
        ));
    }
}
