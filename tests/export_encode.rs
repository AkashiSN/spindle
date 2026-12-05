//! ダウンロード用の ffmpeg 変換。ffmpeg が無ければ skip

#![cfg(target_os = "linux")]

mod common;

use std::fs::File;
use std::path::Path;

use tokio_util::sync::CancellationToken;

use spindle::domain::download::Format;
use spindle::domain::tags::read_audio_file;
use spindle::media::export::{ExportEncoder, ExportSpec};

fn spec(format: Format, bitrate: Option<u32>) -> ExportSpec {
    ExportSpec {
        format,
        bitrate,
        source_lossless: true,
        sample_rate: Some(44_100),
        channels: Some(2),
        bit_depth: Some(16),
    }
}

async fn run(ffmpeg: &Path, src: &Path, spec: &ExportSpec, out: &Path) {
    ExportEncoder::new(ffmpeg)
        .encode(
            File::open(src).unwrap(),
            spec,
            out,
            &CancellationToken::new(),
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn flac_to_each_format_keeps_tags_drops_rg() {
    let ffmpeg = require_ffmpeg!(common::ffmpeg());
    let dir = tempfile::tempdir().unwrap();
    let src = common::make_audio(dir.path(), "src.flac", "flac", 3).unwrap();
    common::set_basic_tags(&src, "題名", "歌手", "盤", "盤歌手", 2, 1);
    common::retag(&src, |t| {
        t.insert_text(
            lofty::tag::ItemKey::ReplayGainTrackGain,
            "-6.50 dB".to_owned(),
        );
    });
    let before = read_audio_file(File::open(&src).unwrap(), Some("flac")).unwrap();
    assert!(before.tags.first("REPLAYGAIN_TRACK_GAIN").is_some());

    for (f, br) in [
        (Format::Aac, Some(256)),
        (Format::Opus, Some(160)),
        (Format::Mp3, Some(320)),
        (Format::Flac, None),
    ] {
        let out = dir.path().join(format!("out.{}", f.ext()));
        run(&ffmpeg, &src, &spec(f, br), &out).await;
        let af = read_audio_file(File::open(&out).unwrap(), Some(f.ext())).unwrap();
        assert_eq!(af.tags.first("TITLE"), Some("題名"), "{f:?}");
        assert_eq!(af.tags.first("ARTIST"), Some("歌手"), "{f:?}");
        assert!(af.tags.first("REPLAYGAIN_TRACK_GAIN").is_none(), "{f:?}");
        assert!(af.tags.first("R128_TRACK_GAIN").is_none(), "{f:?}");
    }
}

#[tokio::test]
async fn opus_to_flac_is_16bit() {
    let ffmpeg = require_ffmpeg!(common::ffmpeg());
    let dir = tempfile::tempdir().unwrap();
    let src = common::make_audio(dir.path(), "src.opus", "opus", 4).unwrap();
    let out = dir.path().join("out.flac");
    let mut s = spec(Format::Flac, None);
    s.source_lossless = false;
    s.bit_depth = None;
    run(&ffmpeg, &src, &s, &out).await;
    let af = read_audio_file(File::open(&out).unwrap(), Some("flac")).unwrap();
    assert_eq!(af.bit_depth, Some(16));
}

#[tokio::test]
async fn opus_source_keeps_tags_drops_rg() {
    let ffmpeg = require_ffmpeg!(common::ffmpeg());
    let dir = tempfile::tempdir().unwrap();
    let src = common::make_audio(dir.path(), "src.opus", "opus", 6).unwrap();
    common::set_basic_tags(&src, "題名", "歌手", "盤", "盤歌手", 2, 1);
    common::retag(&src, |t| {
        t.insert_text(
            lofty::tag::ItemKey::ReplayGainTrackGain,
            "-6.50 dB".to_owned(),
        );
        let k =
            lofty::tag::ItemKey::from_key(lofty::tag::TagType::VorbisComments, "R128_TRACK_GAIN")
                .unwrap();
        t.insert_text(k, "-512".to_owned());
    });
    let before = read_audio_file(File::open(&src).unwrap(), Some("opus")).unwrap();
    assert!(before.tags.first("REPLAYGAIN_TRACK_GAIN").is_some());
    assert!(before.tags.first("R128_TRACK_GAIN").is_some());

    for (f, br) in [
        (Format::Aac, Some(256)),
        (Format::Opus, Some(160)),
        (Format::Mp3, Some(320)),
        (Format::Flac, None),
    ] {
        let out = dir.path().join(format!("out.{}", f.ext()));
        let mut s = spec(f, br);
        s.source_lossless = false;
        s.bit_depth = None;
        run(&ffmpeg, &src, &s, &out).await;
        let af = read_audio_file(File::open(&out).unwrap(), Some(f.ext())).unwrap();
        assert_eq!(af.tags.first("TITLE"), Some("題名"), "{f:?}");
        assert_eq!(af.tags.first("ARTIST"), Some("歌手"), "{f:?}");
        assert!(af.tags.first("REPLAYGAIN_TRACK_GAIN").is_none(), "{f:?}");
        assert!(af.tags.first("R128_TRACK_GAIN").is_none(), "{f:?}");
    }
}
