//! 吸い出し（SPEC §7.2、D-12 / D-66 / D-83、P2-5）。
//!
//! 読み取り・照合・オフセットの適用・吸い直し・CTDB の修復（[`rip_core`]）は `spindle-cd` クレートにある。
//! 既存の `spindle::cd::rip::…` のパスを保つため、ここで再公開する。ここに残すのは本体だけの部分:
//! 学習したオフセットの保存先（[`DbOffsetStore`]。DB の `drive_offsets`）と、吸い出した PCM を
//! Inbox に置くまで（[`rip_disc`]）

use std::path::PathBuf;
use std::sync::Arc;

use tokio_util::sync::CancellationToken;

pub use spindle_cd::rip::*;

use super::device::{DiscIds, Drive, DriveError};
use super::metadata::{DiscMetadata, MetadataError};
use super::place::{place_disc, PlaceEnv, PlaceError, PlaceInput, Placed};
use super::toc::Toc;
use crate::config::DriveOffset;
use crate::db::drive_offsets;
use crate::db::{now_epoch, Db, DbError};
use crate::jobs::BoxFuture;

pub struct RipEnv {
    pub reader: Arc<dyn DiscReader>,
    pub lookup: Arc<dyn RipLookup>,
    pub drive: Arc<dyn Drive>,
    pub db: Arc<Db>,
    pub place: PlaceEnv,
    /// `[rip].drive_offset`
    pub drive_offset: DriveOffset,
    /// `[rip].retry_on_mismatch`（照合が通らなければ吸い直す回数）
    pub retries: u32,
    /// rip.log に書くデバイスのパス
    pub device: String,
}

#[derive(Debug, thiserror::Error)]
pub enum RipJobError {
    #[error("メタデータが不正: {0}")]
    Metadata(#[from] MetadataError),
    #[error("ドライブの盤が取り込みを始めた盤と違う（期待 {expected}、実際 {actual}）")]
    DiscChanged { expected: String, actual: String },
    #[error("ドライブを読めない: {0}")]
    Drive(#[from] DriveError),
    #[error(transparent)]
    Read(#[from] RipError),
    #[error("CRC を計算できない: {0}")]
    Crc(String),
    #[error(transparent)]
    Place(#[from] PlaceError),
    #[error(transparent)]
    Db(#[from] DbError),
    #[error("キャンセルされた")]
    Cancelled,
}

impl From<std::io::Error> for RipJobError {
    fn from(e: std::io::Error) -> Self {
        RipJobError::Read(RipError::Io(e))
    }
}

/// 中核の失敗をジョブの失敗へ。オフセットの保存先の失敗は [`DbOffsetStore`] の DB の失敗なので
/// `Db` に戻す（切り出す前と同じ種別・文言にする）
impl From<RipCoreError> for RipJobError {
    fn from(e: RipCoreError) -> Self {
        match e {
            RipCoreError::DiscChanged { expected, actual } => {
                RipJobError::DiscChanged { expected, actual }
            }
            RipCoreError::Drive(e) => RipJobError::Drive(e),
            RipCoreError::Read(e) => RipJobError::Read(e),
            RipCoreError::Crc(e) => RipJobError::Crc(e),
            RipCoreError::Offsets(e) => match e.0.downcast::<DbError>() {
                Ok(db) => RipJobError::Db(*db),
                // DbOffsetStore 以外の保存先（本体では使わない）
                Err(other) => RipJobError::Read(RipError::Io(std::io::Error::other(other))),
            },
            RipCoreError::Cancelled => RipJobError::Cancelled,
        }
    }
}

/// 学習したオフセットを DB の `drive_offsets` に置く（D-83）
pub struct DbOffsetStore {
    pub db: Arc<Db>,
}

impl OffsetStore for DbOffsetStore {
    fn learned<'a>(
        &'a self,
        drive_model: &'a str,
    ) -> BoxFuture<'a, Result<Option<i32>, OffsetStoreError>> {
        Box::pin(async move {
            let key = drive_model.to_owned();
            let learned = self
                .db
                .read(move |c| drive_offsets::get(c, &key))
                .await
                .map_err(OffsetStoreError::new)?;
            Ok(learned.map(|l| l.offset))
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
            let m = drive_model.to_owned();
            let now = now_epoch();
            self.db
                .write(move |c| drive_offsets::set(c, &m, offset, method, confidence, now))
                .await
                .map_err(OffsetStoreError::new)
        })
    }
}

/// 盤を吸い、照合し（オフセットを当て、直せなければ吸い直し。[`rip_core`]）、Inbox に置く
/// （SPEC §7.2、D-83）。`progress` は相ごとの進捗
pub async fn rip_disc(
    env: &RipEnv,
    toc: &Toc,
    meta: &DiscMetadata,
    ids: &DiscIds,
    progress: ProgressFn,
    token: &CancellationToken,
) -> Result<Placed, RipJobError> {
    meta.validate(toc)?;
    let core = RipCoreEnv {
        reader: Arc::clone(&env.reader),
        lookup: Arc::clone(&env.lookup),
        drive: Arc::clone(&env.drive),
        offsets: Arc::new(DbOffsetStore {
            db: Arc::clone(&env.db),
        }),
        drive_offset: env.drive_offset,
        retries: env.retries,
        device: PathBuf::from(&env.device),
        tmp_dir: env.place.tmp_dir.clone(),
        encoder_label: format!("flac -{} --verify", env.place.compression.min(8)),
    };
    let disc_no = meta.disc_no;
    let RipOutcome { pcm, report } =
        rip_core(&core, toc, disc_no, Arc::clone(&progress), token.clone()).await?;
    let attempt = report.attempts;
    progress(RipProgress {
        phase: RipPhase::Encode,
        attempt,
        disc_no,
        track_no: toc.audio_tracks().next().map(|t| t.number),
        done: 0,
        total: toc.audio_tracks().count() as u64,
    });
    let p = Arc::clone(&progress);
    let on_encoded = move |number: u8, done: u64, total: u64| {
        p(RipProgress {
            phase: RipPhase::Encode,
            attempt,
            disc_no,
            track_no: Some(number),
            done,
            total,
        })
    };
    let placed = place_disc(
        &env.place,
        PlaceInput {
            toc,
            metadata: meta,
            pcm: pcm.path(),
            report: &report,
            ids,
            on_encoded: Some(&on_encoded),
        },
        token,
    )
    .await
    .map_err(|e| match e {
        PlaceError::Cancelled => RipJobError::Cancelled,
        other => other.into(),
    })?;
    progress(RipProgress {
        phase: RipPhase::Place,
        attempt,
        disc_no,
        track_no: None,
        done: 1,
        total: 1,
    });
    drop(pcm);
    Ok(placed)
}
