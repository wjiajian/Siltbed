//! Periodic and startup maintenance: `startup_maintenance`, `sweep_evidence`, daily backups,
//! and retrying unfinished `finish_purge` cleanups (§3.13).
//!
//! Lock ordering invariant (§3.13, §4.5):
//! `maintenance_lock -> writer job -> index_lock -> vectors_lock`.

use std::sync::Arc;
use std::time::Duration;

use siltbed_core::api::backup::BackupOutcome;
use siltbed_core::api::human::HumanBackupResponse;
use siltbed_core::api::maintenance::{
    CleanupStepStatus, PurgeCleanupReport, StartupMaintenanceReport,
};
use siltbed_core::paths::SiltbedPaths;
use siltbed_store::{
    DEFAULT_BACKUP_KEEP, StoreError, TruthStore, create_backup, finish_purge, list_backups,
    rotate_backups,
};
use tokio::sync::{Mutex, OwnedMutexGuard, watch};
use tokio::task::JoinHandle;
use tracing::{info, warn};

use crate::clock::Clock;
use crate::config::DaemonConfig;
use crate::error::{HttpError, store_error_code};
use crate::index_thread::IndexHandle;
use crate::readers::ReaderPool;
use crate::vector_thread::VectorHandle;
use crate::writer::{Priority, WriterError, WriterHandle};

const SWEEP_PAGE_LIMIT: usize = 100;

/// Shared coordinator for maintenance operations serialized by `maintenance_lock`.
#[derive(Clone)]
pub(crate) struct Maintenance {
    paths: SiltbedPaths,
    clock: Clock,
    writer: WriterHandle,
    index: IndexHandle,
    vectors: VectorHandle,
    readers: ReaderPool,
    lock: Arc<Mutex<()>>,
    sweep_interval: Duration,
    backup_initial_delay: Duration,
    backup_check_interval: Duration,
    backup_min_age_ms: i64,
}

/// Owns the background maintenance task for clean shutdown.
pub(crate) struct MaintenanceTask {
    shutdown_tx: watch::Sender<bool>,
    handle: JoinHandle<()>,
}

impl Maintenance {
    pub(crate) fn new(
        config: &DaemonConfig,
        writer: WriterHandle,
        index: IndexHandle,
        vectors: VectorHandle,
        readers: ReaderPool,
    ) -> Self {
        Self {
            paths: config.paths.clone(),
            clock: Arc::clone(&config.clock),
            writer,
            index,
            vectors,
            readers,
            lock: Arc::new(Mutex::new(())),
            sweep_interval: config.sweep_interval,
            backup_initial_delay: config.backup_initial_delay,
            backup_check_interval: config.backup_check_interval,
            backup_min_age_ms: config.backup_min_age_ms,
        }
    }

    /// Move the guard into the work that needs it. A client that disconnects drops its handler, but
    /// not the work, and a backup taken beside a purge would keep the deleted text.
    pub(crate) async fn lock(&self) -> OwnedMutexGuard<()> {
        Arc::clone(&self.lock).lock_owned().await
    }

    pub(crate) fn now_ms(&self) -> i64 {
        (self.clock)()
    }

    /// Run a verified backup under `maintenance_lock` using a dedicated read-only connection
    /// (§3.13). Halts the writer if the truth store is found corrupt (`SourceCorrupt`).
    pub(crate) async fn run_backup(
        &self,
        rotate_keep: Option<usize>,
    ) -> Result<HumanBackupResponse, HttpError> {
        let guard = self.lock().await;
        let paths = self.paths.clone();
        let now_ms = self.now_ms();
        let writer = self.writer.clone();

        let res =
            tokio::task::spawn_blocking(move || -> Result<HumanBackupResponse, StoreError> {
                let _guard = guard;
                let truth_ro = TruthStore::open_read_only(&paths.store_db())?;
                let outcome = create_backup(&truth_ro, &paths, now_ms)?;
                let rotated = match &outcome {
                    BackupOutcome::Created(_) => match rotate_keep {
                        Some(keep) => Some(rotate_backups(&paths, keep)?),
                        None => None,
                    },
                    BackupOutcome::SourceCorrupt => {
                        writer.halt("source_corrupt");
                        None
                    }
                };
                Ok(HumanBackupResponse { outcome, rotated })
            })
            .await
            .map_err(|_| HttpError::internal())?;

        match res {
            Ok(resp) => Ok(resp),
            Err(err) => {
                if let Some(reason) = err.corruption() {
                    self.writer.halt(reason);
                }
                warn!(code = store_error_code(&err), "backup failed");
                Err(HttpError::from_store(&err))
            }
        }
    }

    /// Retry an unfinished `finish_purge` cleanup under `maintenance_lock -> writer -> index_lock`.
    pub(crate) async fn retry_pending_purge_cleanup(&self) -> Option<PurgeCleanupReport> {
        if self.writer.halted_reason().is_some() || !self.index.progress().ready {
            return None;
        }
        // Quick read-only check avoids queuing a writer job when nothing is pending.
        match self
            .readers
            .with_truth(TruthStore::purge_cleanup_pending)
            .await
        {
            Ok(Some(_)) => {}
            Ok(None) | Err(_) => return None,
        }

        let guard = self.lock().await;
        if self.writer.halted_reason().is_some() || !self.index.progress().ready {
            return None;
        }

        let paths = self.paths.clone();
        let index = self.index.clone();
        let vectors = self.vectors.clone();
        let writer_for_corrupt = self.writer.clone();
        let now_ms = self.now_ms();

        let res = self
            .writer
            .run(Priority::Low, move |truth| {
                let _guard = guard;
                index.borrow_for_cleanup(|idx_opt| match idx_opt.as_mut() {
                    Some(idx) => vectors.borrow_for_cleanup(|vec_opt| {
                        let report = finish_purge(truth, idx, vec_opt, &paths, now_ms)?;
                        halt_if_cleanup_saw_corruption(&writer_for_corrupt, &report);
                        Ok(Some(report))
                    }),
                    None => Ok(None),
                })
            })
            .await;

        match res {
            Ok(Some(report)) => {
                info!(complete = report.complete, "retried pending purge cleanup");
                Some(report)
            }
            Ok(None) | Err(WriterError::ShuttingDown | WriterError::Halted) => None,
            Err(WriterError::Store(err)) => {
                warn!(
                    code = store_error_code(&err),
                    "pending purge cleanup retry failed"
                );
                None
            }
            Err(WriterError::JobPanicked) => {
                warn!(code = "writer_job_panicked", "purge cleanup job panicked");
                None
            }
        }
    }

    /// Start the background scheduler and await the initial `startup_maintenance` result.
    pub(crate) fn spawn(
        self,
        startup_rx: tokio::sync::oneshot::Receiver<Result<StartupMaintenanceReport, WriterError>>,
    ) -> MaintenanceTask {
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let handle = tokio::spawn(run_loop(self, startup_rx, shutdown_rx));
        MaintenanceTask {
            shutdown_tx,
            handle,
        }
    }

    async fn run_scheduled_backup_check(&self) {
        let _ = self.retry_pending_purge_cleanup().await;

        if self.writer.halted_reason().is_some() {
            return;
        }

        let guard = self.lock().await;
        if self.writer.halted_reason().is_some() {
            return;
        }

        let paths = self.paths.clone();
        let now_ms = self.now_ms();
        let min_age_ms = self.backup_min_age_ms;
        let writer = self.writer.clone();

        let res = tokio::task::spawn_blocking(move || -> Result<bool, StoreError> {
            let _guard = guard;
            let backups = list_backups(&paths)?;
            let needs_backup = match backups.first() {
                None => true,
                Some(latest) => now_ms.saturating_sub(latest.timestamp_ms) >= min_age_ms,
            };
            if !needs_backup {
                return Ok(false);
            }
            let truth_ro = TruthStore::open_read_only(&paths.store_db())?;
            match create_backup(&truth_ro, &paths, now_ms)? {
                BackupOutcome::Created(_) => {
                    let _ = rotate_backups(&paths, DEFAULT_BACKUP_KEEP)?;
                    Ok(true)
                }
                BackupOutcome::SourceCorrupt => {
                    writer.halt("source_corrupt");
                    Ok(false)
                }
            }
        })
        .await;

        match res {
            Ok(Ok(true)) => info!("scheduled daily backup completed"),
            Ok(Ok(false)) => {}
            Ok(Err(err)) => {
                if let Some(reason) = err.corruption() {
                    self.writer.halt(reason);
                }
                warn!(
                    code = store_error_code(&err),
                    "scheduled backup check failed"
                );
            }
            Err(_) => {
                warn!(
                    code = "backup_task_failed",
                    "scheduled backup task panicked"
                );
            }
        }
    }

    async fn run_sweep(&self, shutdown_rx: &watch::Receiver<bool>) {
        let mut cursor = None;
        loop {
            if *shutdown_rx.borrow() || self.writer.halted_reason().is_some() {
                return;
            }
            let now_ms = self.now_ms();
            let after = cursor.clone();
            match self
                .writer
                .run(Priority::Low, move |truth| {
                    truth.sweep_evidence(after.as_ref(), now_ms, SWEEP_PAGE_LIMIT)
                })
                .await
            {
                Ok(Some(report)) => match report.next {
                    Some(next) => cursor = Some(next),
                    None => return,
                },
                Ok(None) | Err(WriterError::ShuttingDown | WriterError::Halted) => return,
                Err(WriterError::Store(err)) => {
                    warn!(
                        code = store_error_code(&err),
                        "scheduled evidence sweep failed"
                    );
                    return;
                }
                Err(WriterError::JobPanicked) => {
                    warn!(code = "writer_job_panicked", "evidence sweep job panicked");
                    return;
                }
            }
        }
    }
}

impl MaintenanceTask {
    pub(crate) async fn shut_down(self) {
        let _ = self.shutdown_tx.send(true);
        let _ = self.handle.await;
    }
}

/// Halt the writer immediately when `finish_purge` observes truth-store corruption (§3.13).
pub(crate) fn halt_if_cleanup_saw_corruption(writer: &WriterHandle, report: &PurgeCleanupReport) {
    if let CleanupStepStatus::Failed { reason } = report.new_backup
        && matches!(reason, "source_corrupt" | "store_corrupt")
    {
        writer.halt(reason);
        return;
    }
    if let CleanupStepStatus::Failed { reason } = report.truth_wal_truncated
        && reason == "store_corrupt"
    {
        writer.halt(reason);
        return;
    }
    if let CleanupStepStatus::Failed { reason } = report.vectors_cleaned
        && reason == "store_corrupt"
    {
        writer.halt(reason);
    }
}

async fn run_loop(
    maint: Maintenance,
    startup_rx: tokio::sync::oneshot::Receiver<Result<StartupMaintenanceReport, WriterError>>,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    // Periodic sweep and backup timers run from startup so a temporarily unavailable index never
    // blocks scheduled maintenance (§3.13).
    let mut sweep_tick = tokio::time::interval_at(
        tokio::time::Instant::now() + maint.sweep_interval,
        maint.sweep_interval,
    );
    sweep_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    let mut backup_tick = tokio::time::interval_at(
        tokio::time::Instant::now() + maint.backup_initial_delay,
        maint.backup_check_interval,
    );
    backup_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    let mut startup_rx = Some(startup_rx);
    let mut pending_cleanup = false;
    let mut idx_rx = maint.index.subscribe();
    let mut index_ready = idx_rx.borrow().ready;

    loop {
        if *shutdown_rx.borrow() {
            return;
        }
        // Run cleanup as soon as both "pending cleanup" and "index ready" hold (§3.13).
        if pending_cleanup && index_ready {
            if maint.retry_pending_purge_cleanup().await.is_some() {
                // Complete, or partially failed; if incomplete, `backup_tick` retries on schedule.
                pending_cleanup = false;
            } else {
                index_ready = idx_rx.borrow_and_update().ready;
                if index_ready {
                    pending_cleanup = false;
                }
            }
            continue;
        }

        tokio::select! {
            _ = shutdown_rx.changed() => return,
            res = async {
                match startup_rx.as_mut() {
                    Some(rx) => rx.await,
                    None => std::future::pending().await,
                }
            }, if startup_rx.is_some() => {
                startup_rx = None;
                match res {
                    Ok(Ok(report)) => {
                        info!(
                            wal_truncated = report.wal_truncated,
                            temp_files_removed = report.temp_files_removed.len(),
                            purge_cleanup_pending = report.has_pending_purge_cleanup(),
                            "startup maintenance finished"
                        );
                        if report.has_pending_purge_cleanup() {
                            pending_cleanup = true;
                        }
                    }
                    Ok(Err(WriterError::ShuttingDown)) => return,
                    Ok(Err(WriterError::Halted)) => {}
                    Ok(Err(WriterError::Store(err))) => {
                        warn!(code = store_error_code(&err), "startup maintenance failed");
                    }
                    Ok(Err(WriterError::JobPanicked)) | Err(_) => {
                        warn!(code = "writer_job_panicked", "startup maintenance panicked");
                    }
                }
                index_ready = idx_rx.borrow_and_update().ready;
            }
            res = idx_rx.changed(), if pending_cleanup && !index_ready => {
                if res.is_err() {
                    return;
                }
                index_ready = idx_rx.borrow_and_update().ready;
            }
            () = maint.writer.cleanup_requested() => {
                pending_cleanup = true;
                index_ready = idx_rx.borrow_and_update().ready;
            }
            _ = sweep_tick.tick() => {
                maint.run_sweep(&shutdown_rx).await;
            }
            _ = backup_tick.tick() => {
                maint.run_scheduled_backup_check().await;
            }
        }
    }
}
