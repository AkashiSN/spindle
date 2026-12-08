//! 吸い出しの中核の試験の部品。`tests/cd_rip_job.rs`（本体）のフェイクを写したもの（DB の部分は除く）。
//! 本体の試験は Inbox への配置まで通すので、ここでは `rip_core` だけを回す

#![allow(dead_code)]

use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

use tokio_util::sync::CancellationToken;

use spindle_cd::accuraterip::ArDiscEntry;
use spindle_cd::crctable::{CrcSampler, CrcTable};
use spindle_cd::ctdb::CtdbEntry;
use spindle_cd::device::{DiscIds, Drive, DriveError, DriveState};
use spindle_cd::driveoffsets::DriveEntry;
use spindle_cd::repair::{DbSyndromes, SyndromeSampler};
use spindle_cd::rip::{
    DiscReader, OffsetMethod, OffsetStore, OffsetStoreError, RipError, RipLookup,
};
use spindle_cd::riplog::TrackRead;
use spindle_cd::toc::Toc;
use spindle_cd::{BoxFuture, LookupError};

pub const SECTOR: u64 = 588;
pub const DRIVE: &str = "TEST DRIVE";

pub fn toc() -> Toc {
    Toc::from_audio_sample_counts([750 * SECTOR, 600 * SECTOR, 900 * SECTOR]).unwrap()
}

/// 決定的な擬似乱数のインターリーブ i16（正しいデータ）
pub fn truth() -> Vec<i16> {
    let frames = toc().track_layout().unwrap().total_samples();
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
    let mut s = CrcSampler::new(&toc().track_layout().unwrap());
    s.push(pcm).unwrap();
    s.finish().unwrap()
}

/// ドライブのずれで `d` サンプル遅れて（負なら早く）読めたデータ
pub fn delayed(pcm: &[i16], d: i32) -> Vec<i16> {
    let k = d.unsigned_abs() as usize * 2;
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
        crc32: t.ctdb_disc(0).unwrap(),
        track_crcs: (0..3).map(|i| t.ctdb_track(i, 0).unwrap()).collect(),
        toc: toc().ctdb_toc(),
        npar: 8,
        stride: 5880,
        has_parity: Some("http://example.invalid/parity".into()),
        syndrome: None,
        parity: None,
    }
}

pub fn db_syndromes(pcm: &[i16]) -> DbSyndromes {
    let mut s = SyndromeSampler::new(pcm.len() as u64 / 2, 8).unwrap();
    s.push(pcm).unwrap();
    DbSyndromes::from_table(&s.finish().unwrap())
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
            let data = &self.reads[i.min(self.reads.len() - 1)];
            std::fs::write(out, data)?;
            let total = toc.track_layout().unwrap().total_samples() / SECTOR;
            progress(total / 2, total);
            progress(total, total);
            Ok(vec![TrackRead::default(); 3])
        })
    }
}

pub struct FakeLookup {
    pub ctdb: Option<Vec<CtdbEntry>>,
    pub ar: Option<Vec<ArDiscEntry>>,
    pub syndromes: Option<DbSyndromes>,
    /// AccurateRip のドライブ表の値（無ければ表なし）
    pub table: Option<i32>,
    /// `table_offset` が呼ばれた回数
    pub table_calls: AtomicUsize,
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
            Ok(*self.learned.lock().unwrap())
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
            self.learns
                .lock()
                .unwrap()
                .push((drive_model.to_owned(), offset, method, confidence));
            *self.learned.lock().unwrap() = Some(offset);
            Ok(())
        })
    }
}
