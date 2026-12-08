//! Mac の光学ドライブ（`MacDrive`、macOS のみ）と、IOKit が返す生の値を読む純粋関数。
//! 純粋関数と、IOKit の結果（[`Probe`]）から `Drive` の答えへの写像は OS に依存しないのでどこでもテストできる。
//! 入力の形はフェーズ 0 の実機計測（PIONEER BDR-UD02 + 2 トラックの盤）で確かめた
//! （`IOCDMedia` の `TOC` は READ TOC format 2 の生バイト列）。方式は D-122。
//!
//! IOKit の FFI は `iokit`、ISRC / MCN の ioctl は `MacDrive` に閉じ込める（どちらも macOS のみ）

#[cfg(target_os = "macos")]
mod iokit;

use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::device::{id_text, toc_from_entries, DriveError, DriveState, TocEntry};
#[cfg(target_os = "macos")]
use crate::device::{DiscIds, Drive};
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

/// IOKit で引いたドライブの様子（1 回分）。外側の `Option` が None ならドライブ無し
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Probe {
    /// 型番（[`model_from_names`] の形）。分からなければ None
    pub model: Option<String>,
    pub media: Media,
}

/// ドライブに入っているディスク
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Media {
    /// ディスク無し（トレイが開いている場合も含む）
    None,
    /// 音楽 CD（`IOCDMedia`）。`toc` は `TOC` プロパティの生バイト列（READ TOC format 2）
    Cd { bsd_name: String, toc: Vec<u8> },
    /// CD 以外のディスク（DVD・BD など。`Whole` の `IOMedia` はあるが `IOCDMedia` でない）
    Other { bsd_name: String },
}

const NO_DRIVE: &str = "光学ドライブが見つかりません";
const NO_DISC: &str = "ディスクがありません";
const NOT_AUDIO_CD: &str = "音楽 CD ではありません（DVD・BD などのディスク）";

fn drive_error(what: &'static str, message: &str) -> DriveError {
    DriveError::Io {
        what,
        source: std::io::Error::other(message.to_owned()),
    }
}

/// `Drive::status` の写像。CD 以外のディスクも `DiscOk`（[`toc_of`] が「音楽 CD ではない」で失敗する）
pub fn state_of(p: Option<&Probe>) -> DriveState {
    match p {
        None => DriveState::NoDrive,
        Some(Probe {
            media: Media::None, ..
        }) => DriveState::NoDisc,
        Some(_) => DriveState::DiscOk,
    }
}

/// `Drive::read_toc` の写像。`status` の後に抜かれていても「ディスクがありません」の失敗で返す
pub fn toc_of(p: Option<&Probe>) -> Result<Toc, DriveError> {
    const WHAT: &str = "READ TOC";
    match p.map(|p| &p.media) {
        None => Err(drive_error(WHAT, NO_DRIVE)),
        Some(Media::None) => Err(drive_error(WHAT, NO_DISC)),
        Some(Media::Other { .. }) => Err(drive_error(WHAT, NOT_AUDIO_CD)),
        Some(Media::Cd { toc, .. }) => Ok(toc_from_full_toc(toc)?),
    }
}

/// 今の音楽 CD の BSD 名（`disk4` など）。ディスクを入れ直すと変わりうるので、読むたびに引き直す
pub fn cd_bsd_name(p: Option<&Probe>) -> Result<&str, DriveError> {
    const WHAT: &str = "open";
    match p.map(|p| &p.media) {
        None => Err(drive_error(WHAT, NO_DRIVE)),
        Some(Media::None) => Err(drive_error(WHAT, NO_DISC)),
        Some(Media::Other { .. }) => Err(drive_error(WHAT, NOT_AUDIO_CD)),
        Some(Media::Cd { bsd_name, .. }) => Ok(bsd_name),
    }
}

/// 排出のコマンド。ディスクがあれば `diskutil eject`（cddafs などのマウントも外す）、
/// ドライブだけでディスクが無ければ `drutil tray eject`。ドライブが無ければ失敗（drutil の成功を排出成功と誤認しない）
pub fn eject_command(p: Option<&Probe>) -> Result<(&'static str, Vec<String>), DriveError> {
    const WHAT: &str = "eject";
    match p.map(|p| &p.media) {
        None => Err(drive_error(WHAT, NO_DRIVE)),
        Some(Media::Cd { bsd_name, .. } | Media::Other { bsd_name }) => Ok((
            "/usr/sbin/diskutil",
            vec!["eject".to_owned(), format!("/dev/{bsd_name}")],
        )),
        Some(Media::None) => Ok((
            "/usr/bin/drutil",
            vec!["tray".to_owned(), "eject".to_owned()],
        )),
    }
}

/// 失敗の文に残す stderr の末尾の上限（バイト）
const STDERR_KEEP: usize = 4 * 1024;
/// 終了を確かめる間隔
const POLL_INTERVAL: Duration = Duration::from_millis(50);

/// 外部コマンドを同期で 1 回走らせる（引数配列で起動。シェルは介さない）。`timeout` を過ぎたら kill して失敗、
/// 終了コード ≠ 0 は stderr の末尾を含む失敗。同期の `Drive` から呼ぶので tokio は使わない
pub fn run_tool(
    program: &Path,
    args: &[&str],
    timeout: Duration,
    what: &'static str,
) -> Result<(), DriveError> {
    let io_error = |kind: std::io::ErrorKind, message: String| DriveError::Io {
        what,
        source: std::io::Error::new(kind, message),
    };
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| {
            io_error(
                e.kind(),
                format!("{} を起動できない: {e}", program.display()),
            )
        })?;
    // stderr は別スレッドで読み切る（パイプが詰まって子が止まるのを防ぐ）
    // 結果はチャネルで受ける。join だと孫が stderr を握ったままのとき期限なしで待ってしまう
    let stderr_rx = child.stderr.take().map(|mut pipe| {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = pipe.read_to_end(&mut buf);
            let _ = tx.send(buf);
        });
        rx
    });
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() >= deadline => {
                if let Err(e) = child.kill() {
                    tracing::warn!(program = %program.display(), error = %e, "タイムアウトしたプロセスを kill できない");
                }
                let _ = child.wait();
                // 孫がパイプを握っていると読み切れないので、stderr のスレッドは待たない
                return Err(io_error(
                    std::io::ErrorKind::TimedOut,
                    format!(
                        "{} が {} 秒以内に終わらない",
                        program.display(),
                        timeout.as_secs_f64()
                    ),
                ));
            }
            Ok(None) => std::thread::sleep(POLL_INTERVAL),
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(io_error(
                    e.kind(),
                    format!("{} の終了を確かめられない: {e}", program.display()),
                ));
            }
        }
    };
    // 子が先に終わっても、孫が stderr を握ったままなら EOF が来ない。回収も同じ期限で打ち切り、
    // join はしない（スレッドは孫の終了まで残る）。間に合わなければ stderr は空として扱い、
    // 子が 0 で終わっていれば成功のまま返す（ツール自体は終わっており、孫のせいで失敗にしない）。
    // 非 0 のときは受け取れた分だけを失敗の文に含める
    let stderr = stderr_rx
        .and_then(|rx| {
            rx.recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .ok()
        })
        .unwrap_or_default();
    let tail = &stderr[stderr.len().saturating_sub(STDERR_KEEP)..];
    let tail = String::from_utf8_lossy(tail).trim().to_owned();
    if status.success() {
        if !tail.is_empty() {
            tracing::debug!(program = %program.display(), stderr = %tail, "外部コマンドの stderr");
        }
        return Ok(());
    }
    let code = status
        .code()
        .map_or_else(|| "シグナル".to_owned(), |c| format!("終了コード {c}"));
    tracing::warn!(program = %program.display(), %code, stderr = %tail, "外部コマンドが失敗");
    Err(io_error(
        std::io::ErrorKind::Other,
        format!("{} が {code} で失敗: {tail}", program.display()),
    ))
}

/// `DKIOCCDREADISRC` の引数（`IOCDMediaBSDClient.h` の `dk_cd_read_isrc_t`）
#[cfg(target_os = "macos")]
#[repr(C)]
struct DkCdReadIsrc {
    isrc: [u8; 13],
    track: u8,
    reserved: [u8; 2],
}

/// `DKIOCCDREADMCN` の引数（`dk_cd_read_mcn_t`）
#[cfg(target_os = "macos")]
#[repr(C)]
struct DkCdReadMcn {
    mcn: [u8; 14],
    reserved: [u8; 2],
}

#[cfg(target_os = "macos")]
const _: () = assert!(std::mem::size_of::<DkCdReadIsrc>() == 16);
#[cfg(target_os = "macos")]
const _: () = assert!(std::mem::size_of::<DkCdReadMcn>() == 16);

/// `_IOWR('d', 97, dk_cd_read_isrc_t)`
#[cfg(target_os = "macos")]
const DKIOCCDREADISRC: libc::c_ulong = 0xC010_6461;
/// `_IOWR('d', 98, dk_cd_read_mcn_t)`
#[cfg(target_os = "macos")]
const DKIOCCDREADMCN: libc::c_ulong = 0xC010_6462;

/// 排出の待ち時間の上限
#[cfg(target_os = "macos")]
const EJECT_TIMEOUT: Duration = Duration::from_secs(30);

/// Mac の光学ドライブ（IOKit の `IOCDBlockStorageDevice` に適合する最初の 1 台）。状態を持たず、
/// 操作のたびに IOKit を引き直す（ディスクを入れ直すと BSD 名が変わりうる）
#[cfg(target_os = "macos")]
#[derive(Debug, Default, Clone, Copy)]
pub struct MacDrive;

#[cfg(target_os = "macos")]
impl MacDrive {
    pub fn new() -> Self {
        Self
    }

    /// 今の音楽 CD の生デバイス（`/dev/r<BSD 名>`）。cd-paranoia と ioctl に渡す
    pub fn device_path(&self) -> Result<std::path::PathBuf, DriveError> {
        let probe = iokit::probe()?;
        let bsd_name = cd_bsd_name(probe.as_ref())?;
        Ok(Path::new("/dev").join(format!("r{bsd_name}")))
    }

    /// ioctl を 1 回。失敗は errno を含む `DriveError`
    fn ioctl<T>(
        file: &std::fs::File,
        what: &'static str,
        request: libc::c_ulong,
        arg: &mut T,
    ) -> Result<(), DriveError> {
        use std::os::fd::AsRawFd;
        // SAFETY: fd は生きている File のもの。arg は request が読み書きする repr(C) の 16 バイトの構造体で、
        // 呼び出しの間は排他的に借用している
        let r = unsafe { libc::ioctl(file.as_raw_fd(), request, arg as *mut T) };
        if r < 0 {
            return Err(DriveError::Io {
                what,
                source: std::io::Error::last_os_error(),
            });
        }
        Ok(())
    }
}

#[cfg(target_os = "macos")]
impl Drive for MacDrive {
    fn status(&self) -> Result<DriveState, DriveError> {
        Ok(state_of(iokit::probe()?.as_ref()))
    }

    fn read_toc(&self) -> Result<Toc, DriveError> {
        toc_of(iokit::probe()?.as_ref())
    }

    /// ISRC は音声トラックごとに `DKIOCCDREADISRC`、MCN は `DKIOCCDREADMCN` を 1 回。
    /// 1 トラックの失敗は他を続けてそのトラックだけ None。MCN は盤に無いと EIO なので debug に留める
    fn read_ids(&self, toc: &Toc) -> Result<DiscIds, DriveError> {
        use std::os::unix::fs::OpenOptionsExt;
        let path = self.device_path()?;
        let file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&path)
            .map_err(|source| DriveError::Io {
                what: "open",
                source,
            })?;
        let mut isrcs = Vec::new();
        for t in toc.audio_tracks() {
            let mut arg = DkCdReadIsrc {
                isrc: [0; 13],
                track: t.number,
                reserved: [0; 2],
            };
            match Self::ioctl(&file, "DKIOCCDREADISRC", DKIOCCDREADISRC, &mut arg) {
                Ok(()) => isrcs.push(isrc_from_text(&arg.isrc)),
                Err(e) => {
                    tracing::warn!(track = t.number, error = %e, "ISRC を読めない");
                    isrcs.push(None);
                }
            }
        }
        let mut arg = DkCdReadMcn {
            mcn: [0; 14],
            reserved: [0; 2],
        };
        let mcn = match Self::ioctl(&file, "DKIOCCDREADMCN", DKIOCCDREADMCN, &mut arg) {
            Ok(()) => mcn_from_text(&arg.mcn),
            Err(e) => {
                tracing::debug!(error = %e, "MCN を読めない（盤に無いと EIO）");
                None
            }
        };
        Ok(DiscIds { isrcs, mcn })
    }

    fn eject(&self) -> Result<(), DriveError> {
        let probe = iokit::probe()?;
        let (program, args) = eject_command(probe.as_ref())?;
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        run_tool(Path::new(program), &args, EJECT_TIMEOUT, "eject")
    }

    fn model(&self) -> Result<Option<String>, DriveError> {
        Ok(iokit::probe()?.and_then(|p| p.model))
    }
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

    fn cd(toc: &str) -> Probe {
        Probe {
            model: Some("PIONEER BD-RW   BDR-UD02".into()),
            media: Media::Cd {
                bsd_name: "disk4".into(),
                toc: hex(toc),
            },
        }
    }

    #[test]
    fn states_from_probe() {
        assert_eq!(state_of(None), DriveState::NoDrive);
        assert_eq!(
            state_of(Some(&Probe {
                model: None,
                media: Media::None
            })),
            DriveState::NoDisc
        );
        assert_eq!(state_of(Some(&cd(TONIGHT))), DriveState::DiscOk);
        assert_eq!(
            state_of(Some(&Probe {
                model: None,
                media: Media::Other {
                    bsd_name: "disk4".into()
                }
            })),
            DriveState::DiscOk
        );
    }

    #[test]
    fn non_cd_media_is_not_audio() {
        let p = Probe {
            model: None,
            media: Media::Other {
                bsd_name: "disk4".into(),
            },
        };
        let e = toc_of(Some(&p)).unwrap_err().to_string();
        assert!(e.contains("音楽 CD ではありません"), "{e}");
    }

    #[test]
    fn media_gone_between_calls() {
        let empty = Probe {
            model: None,
            media: Media::None,
        };
        assert!(toc_of(Some(&empty))
            .unwrap_err()
            .to_string()
            .contains("ディスクがありません"));
        assert!(cd_bsd_name(Some(&empty))
            .unwrap_err()
            .to_string()
            .contains("ディスクがありません"));
        assert!(cd_bsd_name(None).is_err());
    }

    #[test]
    fn toc_and_device_from_cd() {
        assert_eq!(toc_of(Some(&cd(TONIGHT))).unwrap().leadout_lba(), 40290);
        assert_eq!(cd_bsd_name(Some(&cd(TONIGHT))).unwrap(), "disk4");
    }

    #[test]
    fn eject_uses_diskutil_with_media_and_drutil_without() {
        assert_eq!(
            eject_command(Some(&cd(TONIGHT))).unwrap(),
            (
                "/usr/sbin/diskutil",
                vec!["eject".to_owned(), "/dev/disk4".to_owned()]
            )
        );
        assert_eq!(
            eject_command(Some(&Probe {
                model: None,
                media: Media::None
            }))
            .unwrap(),
            (
                "/usr/bin/drutil",
                vec!["tray".to_owned(), "eject".to_owned()]
            )
        );
        let e = eject_command(None).unwrap_err();
        assert!(e.to_string().contains(NO_DRIVE), "{e}");
    }

    #[cfg(unix)]
    #[test]
    fn run_tool_reports_exit_code_and_stderr() {
        let e = run_tool(
            Path::new("/bin/ls"),
            &["/nonexistent-spindle-phase0"],
            Duration::from_secs(5),
            "テスト",
        )
        .unwrap_err()
        .to_string();
        assert!(
            e.contains("テスト") && e.contains("nonexistent-spindle-phase0"),
            "{e}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn run_tool_times_out() {
        let start = std::time::Instant::now();
        assert!(run_tool(
            Path::new("/bin/sleep"),
            &["5"],
            Duration::from_millis(200),
            "テスト"
        )
        .is_err());
        assert!(start.elapsed() < Duration::from_secs(3));
    }

    #[cfg(unix)]
    #[test]
    fn run_tool_returns_when_grandchild_holds_stderr() {
        let start = std::time::Instant::now();
        // 親は即 0 で終わり、孫の sleep が stderr を継承したまま残る
        run_tool(
            Path::new("/bin/sh"),
            &["-c", "sleep 3 & exit 0"],
            Duration::from_millis(500),
            "テスト",
        )
        .unwrap();
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "{:?}",
            start.elapsed()
        );
    }

    /// 実機: ドライブに音楽 CD を入れて `cargo test -p spindle-cd -- --ignored real_drive` で走らせる
    #[cfg(target_os = "macos")]
    #[test]
    #[ignore]
    fn real_drive_reads_toc_and_model() {
        let d = MacDrive::new();
        assert_eq!(d.status().unwrap(), DriveState::DiscOk);
        let toc = d.read_toc().unwrap();
        assert!(toc.audio_tracks().count() > 0);
        assert!(d.model().unwrap().is_some());
        assert!(d
            .device_path()
            .unwrap()
            .to_string_lossy()
            .starts_with("/dev/rdisk"));
        let ids = d.read_ids(&toc).unwrap();
        assert_eq!(ids.isrcs.len(), toc.audio_tracks().count());
    }
}
