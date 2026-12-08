//! `gc` ジョブ（SPEC §8、P1-11、D-56）。payload は `{}`、dedup key は `gc`、並列 1。
//! 本体は `crate::gc`（判定 → 実行）。scan と同じ `LIBRARY_MUTEX` を取れなければ `Requeue`。
//! 周期投入は [`spawn_scheduler`]（起動時と 10 分ごとに「最後の終端 `gc` から 24 時間」で判定）

use std::sync::Arc;
use std::time::Duration;

use tokio_util::sync::CancellationToken;

use crate::db::downloads as dbdl;
use crate::db::{now_epoch, Db};
use crate::gc::{self, GcError, GcRoots, JobsRetention};
use crate::jobs::handlers::download::DownloadStore;
use crate::jobs::{
    BoxFuture, Handler, HandlerResult, JobContext, JobError, JobType, Jobs, NewJob, Outcome,
    LIBRARY_MUTEX,
};

pub const DEDUP_KEY: &str = "gc";
/// 自動実行の間隔（`[gc]` に設定は足さない。retention が日単位なので 1 日 1 回で足りる）
pub const INTERVAL_SECS: i64 = 24 * 3600;
const SCHEDULER_TICK: Duration = Duration::from_secs(10 * 60);

pub fn new_gc_job() -> NewJob {
    NewJob::new(JobType::Gc, serde_json::json!({})).dedup_key(DEDUP_KEY)
}

pub fn spawn_scheduler(
    jobs: Arc<Jobs>,
    shutdown: CancellationToken,
) -> tokio::task::JoinHandle<()> {
    crate::jobs::scheduler::spawn_periodic(
        jobs,
        JobType::Gc,
        new_gc_job,
        INTERVAL_SECS,
        SCHEDULER_TICK,
        "定期 GC",
        shutdown,
    )
}

pub struct GcHandler {
    db: Arc<Db>,
    roots: Arc<GcRoots>,
    retention_secs: i64,
    /// 終端のジョブ行の掃除（P4-18）。既定は消さない
    jobs_retention: JobsRetention,
    /// ダウンロードの置き場と保持秒数。無ければ掃除しない
    downloads: Option<(Arc<DownloadStore>, i64)>,
}

impl GcHandler {
    pub fn new(db: Arc<Db>, roots: Arc<GcRoots>, retention_secs: i64) -> Self {
        Self {
            db,
            roots,
            retention_secs,
            jobs_retention: JobsRetention::default(),
            downloads: None,
        }
    }

    pub fn with_jobs_retention(mut self, retention: JobsRetention) -> Self {
        self.jobs_retention = retention;
        self
    }

    /// 期限切れのダウンロードの zip を GC で消す（`retention_secs` は `[download].retention_hours` 相当）
    pub fn with_downloads(mut self, store: Arc<DownloadStore>, retention_secs: i64) -> Self {
        self.downloads = Some((store, retention_secs));
        self
    }

    /// 期限切れの zip を消す。失敗は警告に留め、GC ジョブは失敗させない。消した（件数, バイト数）
    async fn remove_expired_downloads(&self) -> (usize, u64) {
        let Some((store, retention)) = &self.downloads else {
            return (0, 0);
        };
        let live = match self.db.read(dbdl::live_job_ids).await {
            Ok(l) => l,
            Err(e) => {
                tracing::warn!(error = %e, "ダウンロードのジョブを引けず、zip の掃除を見送る");
                return (0, 0);
            }
        };
        let store = Arc::clone(store);
        let finished_before = now_epoch() - retention;
        let res =
            tokio::task::spawn_blocking(move || store.remove_expired(finished_before, &live)).await;
        match res {
            Ok(Ok((n, bytes))) => {
                if n > 0 {
                    tracing::info!(n, bytes, "期限切れのダウンロードを消した");
                }
                (n, bytes)
            }
            Ok(Err(e)) => {
                tracing::warn!(error = %e, "期限切れのダウンロードを消せない");
                (0, 0)
            }
            Err(e) => {
                tracing::warn!(error = %e, "ダウンロードの掃除が中断した");
                (0, 0)
            }
        }
    }

    async fn run_inner(&self, ctx: &JobContext) -> HandlerResult {
        ctx.check_cancel().await?;
        // scan と同じ排他。取れた側だけが走る（D-56）。終端で自動的に解放される
        if !ctx.lock_mutex(LIBRARY_MUTEX).await? {
            tracing::info!(job_id = ctx.job.id, "scan が動いているので GC を待たせる");
            return Ok(Outcome::Requeue);
        }
        let plan = gc::plan(&self.db, &self.roots, self.retention_secs, now_epoch())
            .await
            .map_err(map_err)?;
        let total = (plan.tracks.len()
            + plan.albums.len()
            + plan.archived.len()
            + plan.derived.len()
            + plan.artwork_rows.len()
            + plan.artwork_dirs.len()
            + plan.inbox.len()
            + plan.uploads.len()
            + plan.macrips.len()) as i64;
        tracing::info!(
            job_id = ctx.job.id,
            tracks = plan.tracks.len(),
            albums = plan.albums.len(),
            archived = plan.archived.len(),
            derived = plan.derived.len(),
            artwork_rows = plan.artwork_rows.len(),
            artwork_dirs = plan.artwork_dirs.len(),
            inbox = plan.inbox.len(),
            uploads = plan.uploads.len(),
            macrips = plan.macrips.len(),
            "GC の対象を決めた"
        );
        ctx.progress(0, total).await?;
        let token = ctx.cancel_token();
        let mut summary = gc::execute_rows(&self.db, &self.roots, &plan)
            .await
            .map_err(map_err)?;
        let mut done = (plan.tracks.len() + plan.albums.len() + plan.artwork_rows.len()) as i64;
        ctx.progress(done, total).await?;
        summary.archived =
            gc::execute_archive(&self.db, &self.roots, &plan, &token, Some(ctx.job.id))
                .await
                .map_err(map_err)?;
        done += plan.archived.len() as i64;
        ctx.progress(done, total).await?;
        summary.derived =
            gc::execute_derived(&self.db, &self.roots, &plan, &token, Some(ctx.job.id))
                .await
                .map_err(map_err)?;
        done += plan.derived.len() as i64;
        ctx.progress(done, total).await?;
        summary.artwork_dirs = gc::execute_artwork_dirs(&self.db, &self.roots, &plan, &token)
            .await
            .map_err(map_err)?;
        done += plan.artwork_dirs.len() as i64;
        ctx.progress(done, total).await?;
        // 破棄待ちの Inbox の件（D-90）。execute_all と同じ順で最後に実行する
        summary.inbox = gc::execute_inbox(&self.db, &self.roots, &plan, &token)
            .await
            .map_err(map_err)?;
        done += plan.inbox.len() as i64;
        ctx.progress(done, total).await?;
        // アップロードのステージング（SPEC §7.12「GC」）。鍵は main が作った 1 つの表の clone
        summary.uploads = match &self.roots.uploads {
            Some(u) => gc::execute_uploads(&self.db, &self.roots, &u.locks, &u.cfg, &plan, &token)
                .await
                .map_err(map_err)?,
            None => gc::Counts {
                planned: plan.uploads.len(),
                skipped: plan.uploads.len(),
                ..gc::Counts::default()
            },
        };
        done += plan.uploads.len() as i64;
        ctx.progress(done, total).await?;
        // Mac の取り込みの受信記録（計画 5）。鍵は main が作った 1 つの表の clone
        summary.macrips = gc::execute_macrips_or_skip(&self.roots, &plan, &token)
            .await
            .map_err(map_err)?;
        ctx.progress(total, total).await?;
        gc::log_summary(&summary);
        // 期限切れのダウンロードの zip（ジョブ行の掃除より前。待ち・実行中のものは残す）
        let downloads = self.remove_expired_downloads().await;
        // 終端のジョブ行の掃除（自分は running なので残る）
        let (jobs_done, jobs_failed) = gc::prune_jobs(&self.db, &self.jobs_retention, now_epoch())
            .await
            .map_err(map_err)?;
        if jobs_done + jobs_failed > 0 {
            tracing::info!(
                job_id = ctx.job.id,
                done = jobs_done,
                failed = jobs_failed,
                "保持期間を過ぎたジョブ行を消した"
            );
        }
        // 終端した同期の計画の掃除（open と端末ごとの最後の終端は残る。P5-6）
        let plans = gc::prune_plans(&self.db, self.retention_secs, now_epoch())
            .await
            .map_err(map_err)?;
        if plans > 0 {
            tracing::info!(
                job_id = ctx.job.id,
                plans,
                "保持期間を過ぎた同期の計画を消した"
            );
        }
        Ok(Outcome::DoneWith(crate::jobs::note::gc_note(
            &summary,
            (jobs_done, jobs_failed),
            plans,
            downloads,
        )))
    }
}

fn map_err(e: GcError) -> JobError {
    match e {
        GcError::Cancelled => JobError::Cancelled,
        other => JobError::Failed(other.into()),
    }
}

impl Handler for GcHandler {
    fn run(&self, ctx: JobContext) -> BoxFuture<'static, HandlerResult> {
        let this = GcHandler {
            db: Arc::clone(&self.db),
            roots: Arc::clone(&self.roots),
            retention_secs: self.retention_secs,
            jobs_retention: self.jobs_retention,
            downloads: self.downloads.clone(),
        };
        Box::pin(async move { this.run_inner(&ctx).await })
    }
}
