//! Purge cleanup finalization (`finish_purge`) and startup maintenance (§3.10, §3.11).

use std::path::PathBuf;

use rusqlite::{Connection, OptionalExtension, Transaction, params};
pub use siltbed_core::api::maintenance::{
    CleanupStepStatus, PurgeCleanupReport, StartupMaintenanceReport,
};
use siltbed_core::paths::SiltbedPaths;

use crate::backup::{
    BackupOutcome, RemoveBackupsResult, backups_except, cleanup_backup_temp_files,
    cleanup_orphaned_backup_sidecars, clear_pending_in_backup, create_backup,
    list_quarantine_entries, remove_all_backups_except,
};
use crate::index::IndexStore;
use crate::purge::check_purged_content;
use crate::truth::{TruthStore, has_open, is_busy_or_locked, map_sqlite_err};
use crate::vectors::{VectorCleanError, VectorStore, remove_other_vector_stores};
use crate::{StoreError, backup};

/// `meta` key persisted inside the hard-delete transaction until [`finish_purge`] completes (§3.11).
const META_KEY_PURGE_CLEANUP_PENDING: &str = "purge_cleanup_pending";

/// A step of [`finish_purge`], so that tests can make it fail.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CleanupStep {
    IndexCatchUp,
    TruthWalTruncate,
    IndexWalTruncate,
    VectorsClean,
    NewBackup,
    DeleteOldBackups,
    ClearPendingFlag,
}

impl TruthStore {
    /// Return the pending purge-cleanup timestamp stored in `meta.purge_cleanup_pending`, if any.
    pub fn purge_cleanup_pending(&self) -> Result<Option<i64>, StoreError> {
        read_purge_cleanup_pending(self.connection())
    }

    /// Run startup maintenance: truncate WAL once, remove orphaned backup temp files,
    /// and report whether a prior hard-delete cleanup is still pending (§3.11).
    pub fn startup_maintenance(
        &self,
        paths: &SiltbedPaths,
        now_ms: i64,
    ) -> Result<StartupMaintenanceReport, StoreError> {
        if now_ms < 0 {
            return Err(StoreError::InvalidTimestamp {
                context: "startup_maintenance_timestamp",
            });
        }

        check_purged_content(self.connection())?;

        let wal_truncated = match self.checkpoint_wal_truncate() {
            Ok(done) => done,
            Err(StoreError::Sqlite(ref err)) if is_busy_or_locked(err) => false,
            Err(err) => return Err(err),
        };
        let mut temp_files_removed = cleanup_backup_temp_files(paths)?;
        temp_files_removed.extend(cleanup_orphaned_backup_sidecars(paths)?);
        temp_files_removed.sort();
        let purge_cleanup_pending = self.purge_cleanup_pending()?;

        Ok(StartupMaintenanceReport {
            wal_truncated,
            temp_files_removed,
            purge_cleanup_pending,
        })
    }
}

pub(crate) fn read_purge_cleanup_pending(conn: &Connection) -> Result<Option<i64>, StoreError> {
    let raw: Option<rusqlite::types::Value> = conn
        .query_row(
            "SELECT value FROM meta WHERE key = ?1",
            params![META_KEY_PURGE_CLEANUP_PENDING],
            |row| row.get(0),
        )
        .optional()
        .map_err(map_sqlite_err)?;

    match raw {
        None => Ok(None),
        Some(rusqlite::types::Value::Integer(ts)) => Ok(Some(ts)),
        Some(_) => Err(StoreError::CorruptData {
            context: "meta.purge_cleanup_pending",
        }),
    }
}

/// Complete hard-delete cleanup after [`TruthStore::purge`] (§3.10, §3.11, `MODULES_AND_ACCESS.md` §4.5):
/// catch up `index.db`, truncate WAL on both stores, prune the active vector store (or remove it on
/// error) and remove all other vector stores, create a fresh backup, destroy all older backups and
/// orphaned backup temp files, and clear `meta.purge_cleanup_pending` only when every step succeeds.
///
/// Without a cleanup pending this does nothing, because it would cost all older backups for no
/// reason. `truth`, `index`, and any active `vectors` store must be the databases in `paths`;
/// anything else is an error, and nothing is touched. After that, failures only show up in the report.
///
/// Steps that remain safe after an earlier failure still run, except old backups
/// are never deleted unless the new backup succeeded.
pub fn finish_purge(
    truth: &mut TruthStore,
    index: &mut IndexStore,
    vectors: &mut Option<VectorStore>,
    paths: &SiltbedPaths,
    now_ms: i64,
) -> Result<PurgeCleanupReport, StoreError> {
    finish_purge_failing_at(None, truth, index, vectors, paths, now_ms)
}

/// [`finish_purge`], pretending that the step `failing` fails.
pub(crate) fn finish_purge_failing_at(
    failing: Option<CleanupStep>,
    truth: &mut TruthStore,
    index: &mut IndexStore,
    vectors: &mut Option<VectorStore>,
    paths: &SiltbedPaths,
    now_ms: i64,
) -> Result<PurgeCleanupReport, StoreError> {
    backup::format_backup_filename(now_ms)?;
    check_files_are_in(paths, truth, index, vectors.as_ref())?;
    check_purged_content(truth.connection())?;
    if truth.purge_cleanup_pending()?.is_none() {
        return Ok(nothing_pending(index, paths));
    }

    let (index_caught_up, _) = run(CleanupStep::IndexCatchUp, failing, || {
        index
            .verify_integrity_and_catch_up(truth)
            .map_err(reason_of)
    });
    let (truth_wal_truncated, _) = run(CleanupStep::TruthWalTruncate, failing, || {
        was_truncated(truth.checkpoint_wal_truncate())
    });
    let (index_wal_truncated, _) = run(CleanupStep::IndexWalTruncate, failing, || {
        was_truncated(index.checkpoint_truncate())
    });
    let (vectors_cleaned, _) = run(CleanupStep::VectorsClean, failing, || {
        clean_vectors_for_purge(truth, vectors, paths)
    });
    let (new_backup, created) = run(CleanupStep::NewBackup, failing, || {
        match create_backup(truth, paths, now_ms).map_err(reason_of)? {
            BackupOutcome::Created(info) => Ok(info),
            BackupOutcome::SourceCorrupt => Err("source_corrupt"),
        }
    });

    let mut old_backups = RemoveBackupsResult::default();
    let old_backups_removed = if let Some(created) = &created {
        let keep = created.file_name.as_str();
        let (status, removed) = run(CleanupStep::DeleteOldBackups, failing, || {
            Ok(remove_all_backups_except(paths, keep))
        });
        old_backups = removed.unwrap_or_else(|| RemoveBackupsResult {
            deleted: Vec::new(),
            failed: backups_except(paths, keep),
        });
        if old_backups.failed.is_empty() {
            status
        } else {
            CleanupStepStatus::Failed {
                reason: "backup_delete_failed",
            }
        }
    } else {
        // Without a new backup the old ones are all there is.
        CleanupStepStatus::Skipped {
            reason: "new_backup_not_created",
        }
    };

    let (quarantine_listed, quarantine_entries) = list_quarantine(paths);
    let is_all_done = [
        &index_caught_up,
        &truth_wal_truncated,
        &index_wal_truncated,
        &vectors_cleaned,
        &new_backup,
        &old_backups_removed,
        &quarantine_listed,
    ]
    .into_iter()
    .all(CleanupStepStatus::is_done);
    let pending_flag_cleared = if let Some(created) = created.as_ref().filter(|_| is_all_done) {
        // The new backup keeps the flag up to here. Whoever restores it earlier still has older
        // backups to delete.
        let (status, _) = run(CleanupStep::ClearPendingFlag, failing, || {
            clear_pending_in_backup(paths, created).map_err(reason_of)?;
            clear_purge_cleanup_pending(truth).map_err(reason_of)
        });
        // Only the change to the flag is in the WAL, so this may fail.
        let _ = truth.checkpoint_wal_truncate();
        status
    } else {
        CleanupStepStatus::Skipped {
            reason: "previous_steps_incomplete",
        }
    };

    Ok(PurgeCleanupReport {
        complete: pending_flag_cleared.is_done(),
        index_caught_up,
        index_applied_seq: index.applied_seq().ok(),
        truth_wal_truncated,
        index_wal_truncated,
        vectors_cleaned,
        new_backup,
        new_backup_path: created.map(|backup| backup.path),
        old_backups_removed,
        deleted_backups: old_backups.deleted,
        undeleted_backups: old_backups.failed,
        pending_flag_cleared,
        quarantine_listed,
        quarantine_entries,
    })
}

fn clean_vectors_for_purge(
    truth: &TruthStore,
    vectors: &mut Option<VectorStore>,
    paths: &SiltbedPaths,
) -> Result<(), &'static str> {
    let keep_spec_id = if let Some(vs) = vectors.as_mut() {
        match vs.clean_for_purge(truth) {
            Ok(()) => Some(vs.spec_id().to_string()),
            Err(VectorCleanError::Truth(err) | VectorCleanError::CleanupFailed(err)) => {
                return Err(reason_of(err));
            }
            Err(VectorCleanError::Vector) => {
                // Close the broken vector handle before removing its files so SQLite releases the WAL.
                drop(vectors.take());
                None
            }
        }
    } else {
        None
    };

    remove_other_vector_stores(paths, keep_spec_id.as_deref()).map_err(reason_of)?;
    Ok(())
}

/// Cleaning up deletes backups and vector stores, so make sure all handles belong to `paths`.
fn check_files_are_in(
    paths: &SiltbedPaths,
    truth: &TruthStore,
    index: &IndexStore,
    vectors: Option<&VectorStore>,
) -> Result<(), StoreError> {
    if !has_open(truth.connection(), &paths.store_db())? {
        return Err(StoreError::UnsafePath {
            context: "purge_cleanup_store_db",
        });
    }
    if !index.is_in(paths)? {
        return Err(StoreError::UnsafePath {
            context: "purge_cleanup_index_db",
        });
    }
    if let Some(vs) = vectors
        && !vs.is_in(paths)?
    {
        return Err(StoreError::UnsafePath {
            context: "purge_cleanup_vector_db",
        });
    }
    Ok(())
}

fn nothing_pending(index: &IndexStore, paths: &SiltbedPaths) -> PurgeCleanupReport {
    let skipped = CleanupStepStatus::Skipped {
        reason: "nothing_pending",
    };
    let (quarantine_listed, quarantine_entries) = list_quarantine(paths);
    PurgeCleanupReport {
        index_caught_up: skipped.clone(),
        index_applied_seq: index.applied_seq().ok(),
        truth_wal_truncated: skipped.clone(),
        index_wal_truncated: skipped.clone(),
        vectors_cleaned: skipped.clone(),
        new_backup: skipped.clone(),
        new_backup_path: None,
        old_backups_removed: skipped.clone(),
        deleted_backups: Vec::new(),
        undeleted_backups: Vec::new(),
        pending_flag_cleared: skipped,
        quarantine_listed,
        quarantine_entries,
        complete: true,
    }
}

fn list_quarantine(paths: &SiltbedPaths) -> (CleanupStepStatus, Vec<PathBuf>) {
    match list_quarantine_entries(paths) {
        Ok(entries) => (CleanupStepStatus::Done, entries),
        Err(error) => (
            CleanupStepStatus::Failed {
                reason: reason_of(error),
            },
            vec![paths.quarantine_dir()],
        ),
    }
}

fn run<T>(
    step: CleanupStep,
    failing: Option<CleanupStep>,
    work: impl FnOnce() -> Result<T, &'static str>,
) -> (CleanupStepStatus, Option<T>) {
    let result = if failing == Some(step) {
        Err("injected_failure")
    } else {
        work()
    };
    match result {
        Ok(value) => (CleanupStepStatus::Done, Some(value)),
        Err(reason) => (CleanupStepStatus::Failed { reason }, None),
    }
}

fn was_truncated(result: Result<bool, StoreError>) -> Result<(), &'static str> {
    match result {
        Ok(true) => Ok(()),
        Ok(false) => Err("wal_checkpoint_busy"),
        Err(error) => Err(reason_of(error)),
    }
}

/// Remember, in the transaction that deletes text, that [`finish_purge`] still has to run.
pub(crate) fn mark_purge_cleanup_pending(
    tx: &Transaction<'_>,
    now_ms: i64,
) -> Result<(), StoreError> {
    tx.execute(
        "INSERT OR REPLACE INTO meta(key, value) VALUES (?1, ?2)",
        params![META_KEY_PURGE_CLEANUP_PENDING, now_ms],
    )?;
    Ok(())
}

fn clear_purge_cleanup_pending(truth: &mut TruthStore) -> Result<(), StoreError> {
    let tx = truth.write_tx()?;
    delete_purge_cleanup_pending(&tx)?;
    tx.commit().map_err(map_sqlite_err)?;
    Ok(())
}

pub(crate) fn delete_purge_cleanup_pending(tx: &Transaction<'_>) -> Result<(), StoreError> {
    tx.execute(
        "DELETE FROM meta WHERE key = ?1",
        params![META_KEY_PURGE_CLEANUP_PENDING],
    )
    .map_err(map_sqlite_err)?;
    Ok(())
}

/// A short code for the report, which must not repeat anything from the store.
#[allow(clippy::needless_pass_by_value)]
fn reason_of(error: StoreError) -> &'static str {
    match error {
        StoreError::SqliteTooOld { .. } => "sqlite_too_old",
        StoreError::UnsupportedSchemaVersion { .. } => "unsupported_schema_version",
        StoreError::RandomFailed(_) => "random_failed",
        StoreError::RedactionFailed(_) => "redaction_failed",
        StoreError::CorruptData { .. } => "corrupt_data",
        StoreError::WalModeFailed { .. } => "wal_mode_failed",
        StoreError::IndexMismatch { .. } => "index_mismatch",
        StoreError::InvalidIndexPath { .. } => "invalid_index_path",
        StoreError::IndexReadOnly => "index_read_only",
        StoreError::VectorStore { .. } => "vector_store_error",
        StoreError::StoreCorrupt { .. } => "store_corrupt",
        StoreError::StoreMissing => "store_missing",
        StoreError::StoreAlreadyExists => "store_already_exists",
        StoreError::UnsafePath { .. } => "unsafe_path",
        StoreError::InvalidTimestamp { .. } => "invalid_timestamp",
        StoreError::MemoryChanged => "memory_changed",
        StoreError::Io(_) => "io_error",
        StoreError::Sqlite(ref error) if is_busy_or_locked(error) => "sqlite_busy",
        StoreError::Sqlite(_) => "sqlite_error",
    }
}
