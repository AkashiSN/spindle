//! 試験用の偽物（機能 `fake`）。吸い出しの中核（`rip_core`）を、実機のドライブ・ネットワーク・DB
//! 無しで回すためのもの。`spindle-cd` の試験と `spindle-agent` の試験が共有する。
//!
//! ライブラリのコードなので `unwrap()` / `expect()` は使わない。定数から作る組み立て（TOC・CRC 表）が
//! 失敗するのはこのファイルの定数を壊したときだけなので、その場合は [`must`] が理由を出して異常終了する

use std::collections::VecDeque;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};

use tokio_util::sync::CancellationToken;

use crate::accuraterip::{ArCalculator, ArDiscEntry, ArTrackEntry};
use crate::crctable::{CrcSampler, CrcTable};
use crate::ctdb::CtdbEntry;
use crate::device::{DiscIds, Drive, DriveError, DriveState};
use crate::driveoffsets::DriveEntry;
use crate::repair::{DbSyndromes, SyndromeSampler};
use crate::rip::{DiscReader, OffsetMethod, OffsetStore, OffsetStoreError, RipError, RipLookup};
use crate::riplog::TrackRead;
use crate::toc::Toc;
use crate::{BoxFuture, LookupError};

pub const SECTOR: u64 = 588;
pub const DRIVE: &str = "TEST DRIVE";

/// 定数から作る組み立ての失敗（起こるのはこのファイルの定数を壊したときだけ）。理由を出して止まる
fn must<T, E: std::fmt::Display>(r: Result<T, E>, what: &str) -> T {
    match r {
        Ok(v) => v,
        Err(e) => {
            eprintln!("spindle_cd::fake: {what}: {e}");
            std::process::abort()
        }
    }
}

fn locked<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

pub fn toc() -> Toc {
    must(
        Toc::from_audio_sample_counts([750 * SECTOR, 600 * SECTOR, 900 * SECTOR]),
        "TOC",
    )
}

/// 決定的な擬似乱数のインターリーブ i16（正しいデータ）
pub fn truth() -> Vec<i16> {
    let frames = (750 + 600 + 900) * SECTOR as usize;
    let mut x: u32 = 0x9e37_79b9;
    (0..frames * 2)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            (x >> 3) as i16
        })
        .collect()
}

pub fn table(pcm: &[i16]) -> CrcTable {
    let layout = must(toc().track_layout(), "レイアウト");
    let mut s = CrcSampler::new(&layout);
    must(s.push(pcm), "CRC の入力");
    must(s.finish(), "CRC の確定")
}

/// ドライブのずれで `d` サンプル遅れて（負なら早く）読めたデータ
pub fn delayed(pcm: &[i16], d: i32) -> Vec<i16> {
    let k = (d.unsigned_abs() as usize * 2).min(pcm.len());
    if d >= 0 {
        std::iter::repeat_n(0, k)
            .chain(pcm[..pcm.len() - k].iter().copied())
            .collect()
    } else {
        pcm[k..]
            .iter()
            .copied()
            .chain(std::iter::repeat_n(0, k))
            .collect()
    }
}

pub fn bytes(pcm: &[i16]) -> Vec<u8> {
    pcm.iter().flat_map(|s| s.to_le_bytes()).collect()
}

/// 正しいデータの CTDB エントリ（パリティあり）
pub fn ctdb_entry(pcm: &[i16]) -> CtdbEntry {
    let t = table(pcm);
    CtdbEntry {
        id: 1,
        confidence: 7,
        crc32: t.ctdb_disc(0).unwrap_or_default(),
        track_crcs: (0..3)
            .map(|i| t.ctdb_track(i, 0).unwrap_or_default())
            .collect(),
        toc: toc().ctdb_toc(),
        npar: 8,
        stride: 5880,
        has_parity: Some("http://example.invalid/parity".into()),
        syndrome: None,
        parity: None,
    }
}

/// 正しいデータの AccurateRip のエントリ（v1。信頼度 5）
pub fn ar_entry(pcm: &[i16]) -> ArDiscEntry {
    let layout = must(toc().track_layout(), "レイアウト");
    let mut calc = ArCalculator::new(&layout);
    must(calc.push(pcm), "AccurateRip の入力");
    let crcs = must(calc.finish(), "AccurateRip の確定");
    ArDiscEntry {
        id: toc().accuraterip_id(),
        tracks: crcs
            .iter()
            .map(|c| ArTrackEntry {
                confidence: 5,
                crc: c.v1,
                crc450: c.crc450.unwrap_or(0),
            })
            .collect(),
    }
}

pub fn db_syndromes(pcm: &[i16]) -> DbSyndromes {
    let mut s = must(
        SyndromeSampler::new(pcm.len() as u64 / 2, 8),
        "シンドローム",
    );
    must(s.push(pcm), "シンドロームの入力");
    DbSyndromes::from_table(&must(s.finish(), "シンドロームの確定"))
}

/// flac が無ければ skip する（本体の `tests/cd_place.rs` と同じ動き）。`flac` が要る試験の先頭に置く
#[macro_export]
macro_rules! require_flac {
    () => {
        if std::process::Command::new("flac")
            .arg("--version")
            .output()
            .is_err()
        {
            eprintln!("flac が無いので skip");
            return;
        }
    };
}

// ---------------------------------------------------------------- フェイク

pub struct FakeDrive {
    pub toc: Toc,
}

impl Drive for FakeDrive {
    fn status(&self) -> Result<DriveState, DriveError> {
        Ok(DriveState::DiscOk)
    }
    fn read_toc(&self) -> Result<Toc, DriveError> {
        Ok(self.toc.clone())
    }
    fn read_ids(&self, _toc: &Toc) -> Result<DiscIds, DriveError> {
        Ok(DiscIds {
            isrcs: Vec::new(),
            mcn: None,
        })
    }
    fn eject(&self) -> Result<(), DriveError> {
        Ok(())
    }
    fn model(&self) -> Result<Option<String>, DriveError> {
        Ok(Some(DRIVE.into()))
    }
}

/// 呼ばれるたびに `reads` の次の PCM を書く（尽きたら最後のもの）
pub struct FakeReader {
    pub reads: Vec<Vec<u8>>,
    pub calls: AtomicUsize,
}

impl FakeReader {
    pub fn new(reads: Vec<Vec<u8>>) -> Self {
        Self {
            reads,
            calls: AtomicUsize::new(0),
        }
    }
}

impl DiscReader for FakeReader {
    fn read<'a>(
        &'a self,
        toc: &'a Toc,
        out: &'a Path,
        progress: &'a (dyn Fn(u64, u64) + Send + Sync),
        _token: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<Vec<TrackRead>, RipError>> {
        Box::pin(async move {
            let i = self.calls.fetch_add(1, Ordering::SeqCst);
            let data = self
                .reads
                .get(i.min(self.reads.len().saturating_sub(1)))
                .ok_or_else(|| std::io::Error::other("FakeReader に読み取りが無い"))?;
            std::fs::write(out, data)?;
            let total = toc.track_layout()?.total_samples() / SECTOR;
            progress(total / 2, total);
            progress(total, total);
            Ok(vec![TrackRead::default(); 3])
        })
    }
}

/// `ctdb` / `ar` が `None` の照会は `Status(503)` で失敗する（通信の失敗の再現）
pub struct FakeLookup {
    pub ctdb: Option<Vec<CtdbEntry>>,
    pub ar: Option<Vec<ArDiscEntry>>,
    pub syndromes: Option<DbSyndromes>,
    /// AccurateRip のドライブ表の値（無ければ表なし）
    pub table: Option<i32>,
    /// `table_offset` が呼ばれた回数
    pub table_calls: AtomicUsize,
}

impl FakeLookup {
    /// `pcm` から作った CTDB と AccurateRip の項を持つ（その PCM を吸えば照合が通る）
    pub fn verifying(pcm: &[i16]) -> FakeLookup {
        FakeLookup {
            ctdb: Some(vec![ctdb_entry(pcm)]),
            ar: Some(vec![ar_entry(pcm)]),
            syndromes: None,
            table: None,
            table_calls: AtomicUsize::new(0),
        }
    }

    /// CTDB も AccurateRip も照会に失敗する（`Status(503)`）
    pub fn failing() -> FakeLookup {
        FakeLookup {
            ctdb: None,
            ar: None,
            syndromes: None,
            table: None,
            table_calls: AtomicUsize::new(0),
        }
    }
}

impl RipLookup for FakeLookup {
    fn ctdb<'a>(&'a self, _toc: &'a Toc) -> BoxFuture<'a, Result<Vec<CtdbEntry>, LookupError>> {
        Box::pin(async move { self.ctdb.clone().ok_or(LookupError::Status(503)) })
    }
    fn accuraterip<'a>(
        &'a self,
        _toc: &'a Toc,
    ) -> BoxFuture<'a, Result<Vec<ArDiscEntry>, LookupError>> {
        Box::pin(async move { self.ar.clone().ok_or(LookupError::Status(503)) })
    }
    fn syndromes<'a>(
        &'a self,
        _entry: &'a CtdbEntry,
        _npar: usize,
    ) -> BoxFuture<'a, Result<DbSyndromes, LookupError>> {
        Box::pin(async move { self.syndromes.clone().ok_or(LookupError::NoParity) })
    }
    fn table_offset<'a>(&'a self, model: &'a str) -> BoxFuture<'a, Option<DriveEntry>> {
        Box::pin(async move {
            self.table_calls.fetch_add(1, Ordering::SeqCst);
            self.table.map(|offset| DriveEntry {
                name: model.to_owned(),
                offset,
                submissions: 1,
            })
        })
    }
}

/// メモリの OffsetStore。`fail` なら読み書きとも失敗し、`fail_learn` なら書き込み（learn）だけ失敗する
#[derive(Default)]
pub struct MemStore {
    pub learned: Mutex<Option<i32>>,
    pub learns: Mutex<Vec<(String, i32, OffsetMethod, u32)>>,
    pub fail: bool,
    pub fail_learn: bool,
}

impl OffsetStore for MemStore {
    fn learned<'a>(
        &'a self,
        _drive_model: &'a str,
    ) -> BoxFuture<'a, Result<Option<i32>, OffsetStoreError>> {
        Box::pin(async move {
            if self.fail {
                return Err(OffsetStoreError::new("保存先が壊れている"));
            }
            Ok(*locked(&self.learned))
        })
    }
    fn learn<'a>(
        &'a self,
        drive_model: &'a str,
        offset: i32,
        method: OffsetMethod,
        confidence: u32,
    ) -> BoxFuture<'a, Result<(), OffsetStoreError>> {
        Box::pin(async move {
            if self.fail || self.fail_learn {
                return Err(OffsetStoreError::new("保存先が壊れている"));
            }
            locked(&self.learns).push((drive_model.to_owned(), offset, method, confidence));
            *locked(&self.learned) = Some(offset);
            Ok(())
        })
    }
}

/// 試験から状態と TOC の列を差し替えられるドライブ。`read_toc` は `push_toc` した順に返し、尽きたら最後のもの
pub struct ScriptedDrive {
    state: Mutex<DriveState>,
    tocs: Mutex<VecDeque<Toc>>,
    last: Mutex<Option<Toc>>,
    ejects: AtomicUsize,
}

impl ScriptedDrive {
    pub fn new(state: DriveState, tocs: Vec<Toc>) -> Self {
        Self {
            state: Mutex::new(state),
            tocs: Mutex::new(tocs.into()),
            last: Mutex::new(None),
            ejects: AtomicUsize::new(0),
        }
    }

    pub fn set_state(&self, state: DriveState) {
        *locked(&self.state) = state;
    }

    pub fn push_toc(&self, toc: Toc) {
        locked(&self.tocs).push_back(toc);
    }

    pub fn eject_calls(&self) -> usize {
        self.ejects.load(Ordering::SeqCst)
    }
}

impl Drive for ScriptedDrive {
    fn status(&self) -> Result<DriveState, DriveError> {
        Ok(*locked(&self.state))
    }
    fn read_toc(&self) -> Result<Toc, DriveError> {
        let next = locked(&self.tocs).pop_front();
        let mut last = locked(&self.last);
        if let Some(t) = next {
            *last = Some(t);
        }
        last.clone().ok_or(DriveError::Io {
            what: "READ TOC",
            source: std::io::Error::other("ScriptedDrive に TOC が無い"),
        })
    }
    fn read_ids(&self, _toc: &Toc) -> Result<DiscIds, DriveError> {
        Ok(DiscIds {
            isrcs: Vec::new(),
            mcn: None,
        })
    }
    fn eject(&self) -> Result<(), DriveError> {
        self.ejects.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
    fn model(&self) -> Result<Option<String>, DriveError> {
        Ok(Some(DRIVE.into()))
    }
}
