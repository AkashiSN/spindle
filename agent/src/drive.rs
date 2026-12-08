//! `spindle-agent drive` の表示（Mac の光学ドライブの状態・型番・オフセット・TOC・ID）。
//! ドライブは `Drive` trait で受けるので OS に依らず検証できる。

use std::fmt::Write as _;

use spindle_cd::device::{Drive, DriveError, DriveState};

/// ドライブの状態を人が読む文にする。`offset` は AccurateRip の表から引いた値（無ければ None）
pub fn report(drive: &dyn Drive, offset: Option<i32>) -> Result<String, DriveError> {
    let state = drive.status()?;
    if state == DriveState::NoDrive {
        return Ok("光学ドライブが見つかりません\n".to_owned());
    }
    let mut out = String::new();
    let model = drive.model()?;
    let _ = writeln!(out, "ドライブ: {}", model.as_deref().unwrap_or("不明"));
    match offset {
        Some(o) => {
            let _ = writeln!(out, "オフセット: {o:+}（AccurateRip の表）");
        }
        None => out.push_str("オフセット: 不明（AccurateRip の表で見つかりません）\n"),
    }
    match state {
        DriveState::DiscOk => {}
        DriveState::NoDisc => {
            out.push_str("状態: ディスクが入っていません\n");
            return Ok(out);
        }
        other => {
            let _ = writeln!(out, "状態: {other:?}");
            return Ok(out);
        }
    }
    let toc = match drive.read_toc() {
        Ok(t) => t,
        Err(e) => {
            let _ = writeln!(out, "状態: 読めません（{e}）");
            return Ok(out);
        }
    };
    out.push_str("状態: 音楽 CD\n");
    let audio: Vec<u8> = toc.audio_tracks().map(|t| t.number).collect();
    let _ = writeln!(
        out,
        "TOC: {} 曲、リードアウト LBA {}",
        audio.len(),
        toc.leadout_lba()
    );
    let _ = writeln!(out, "MusicBrainz Disc ID: {}", toc.musicbrainz_disc_id());
    // ISRC / MCN は補助。読めなくても TOC の表示は成立する
    let ids = drive.read_ids(&toc).ok();
    match ids.as_ref().filter(|i| i.isrcs.iter().any(Option::is_some)) {
        Some(i) => {
            let items: Vec<String> = audio
                .iter()
                .zip(&i.isrcs)
                .map(|(n, s)| format!("{n} {}", s.as_deref().unwrap_or("-")))
                .collect();
            let _ = writeln!(out, "ISRC: {}", items.join(" / "));
        }
        None => out.push_str("ISRC: なし\n"),
    }
    let mcn = ids.and_then(|i| i.mcn);
    let _ = writeln!(out, "MCN: {}", mcn.as_deref().unwrap_or("なし"));
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use spindle_cd::device::DiscIds;
    use spindle_cd::toc::{Toc, TocError, TocTrack};

    struct Fake {
        state: DriveState,
        toc: Result<Toc, ()>,
        isrcs: Vec<Option<String>>,
    }

    impl Drive for Fake {
        fn status(&self) -> Result<DriveState, DriveError> {
            Ok(self.state)
        }
        fn read_toc(&self) -> Result<Toc, DriveError> {
            self.toc
                .clone()
                .map_err(|()| DriveError::Toc(TocError::NoTracks))
        }
        fn read_ids(&self, _toc: &Toc) -> Result<DiscIds, DriveError> {
            Ok(DiscIds {
                isrcs: self.isrcs.clone(),
                mcn: None,
            })
        }
        fn eject(&self) -> Result<(), DriveError> {
            Ok(())
        }
        fn model(&self) -> Result<Option<String>, DriveError> {
            Ok(Some("PIONEER BD-RW   BDR-UD02".to_owned()))
        }
    }

    fn toc() -> Toc {
        let t = |number, start_lba| TocTrack {
            number,
            start_lba,
            is_audio: true,
        };
        Toc::new(vec![t(1, 0), t(2, 20144)], 40290).unwrap()
    }

    fn fake_cd() -> Fake {
        Fake {
            state: DriveState::DiscOk,
            toc: Ok(toc()),
            isrcs: vec![Some("JPQ402600330".into()), Some("JPQ402600340".into())],
        }
    }

    fn fake_state(state: DriveState) -> Fake {
        Fake { state, ..fake_cd() }
    }

    #[test]
    fn report_disc_ok() {
        let s = report(&fake_cd(), Some(667)).unwrap();
        assert!(s.contains("ドライブ: PIONEER BD-RW   BDR-UD02"));
        assert!(s.contains("オフセット: +667（AccurateRip の表）"));
        assert!(s.contains("状態: 音楽 CD"));
        assert!(s.contains("TOC: 2 曲、リードアウト LBA 40290"));
        assert!(s.contains("MusicBrainz Disc ID: Pmj4hPdkGckCxpSFFMoexmR6r1s-"));
        assert!(s.contains("ISRC: 1 JPQ402600330 / 2 JPQ402600340"));
        assert!(s.contains("MCN: なし"));
    }

    #[test]
    fn report_isrc_partial_and_none() {
        let mut f = fake_cd();
        f.isrcs = vec![None, Some("JPQ402600340".into())];
        assert!(report(&f, None)
            .unwrap()
            .contains("ISRC: 1 - / 2 JPQ402600340"));
        f.isrcs = vec![None, None];
        assert!(report(&f, None).unwrap().contains("ISRC: なし"));
    }

    #[test]
    fn report_no_disc_and_no_drive() {
        let s = report(&fake_state(DriveState::NoDisc), None).unwrap();
        assert!(s.contains("状態: ディスクが入っていません"));
        assert!(s.contains("オフセット: 不明（AccurateRip の表で見つかりません）"));
        assert_eq!(
            report(&fake_state(DriveState::NoDrive), None)
                .unwrap()
                .trim(),
            "光学ドライブが見つかりません"
        );
    }

    #[test]
    fn report_unreadable_toc() {
        let mut f = fake_cd();
        f.toc = Err(());
        assert!(report(&f, Some(667))
            .unwrap()
            .contains("状態: 読めません（"));
    }
}
