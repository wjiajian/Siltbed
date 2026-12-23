//! Purge cleanup finalization (`finish_purge`) and startup maintenance (§3.10, §3.11).

use std::path::PathBuf;

use rusqlite::{OptionalExtension, params};
use siltbed_core::paths::SiltbedPaths;

use crate::backup::{
    BackupOutcome, RemoveBackupsResult, cleanup_backup_temp_files, create_backup_after_purge,
    list_quarantine_entries, remove_all_backups_except,
};
use crate::index::IndexStore;
use crate::truth::{TruthStore, is_busy_or_locked, map_sqlite_err};
use crate::{StoreError, backup};

/// `meta` key persisted inside the hard-delete transaction until [`finish_purge`] completes (§3.11).
pub(crate) const META_KEY_PURGE_CLEANUP_PENDING: &str = "purge_cleanup_pending";

/// Completion status of an individual cleanup step inside [`PurgeCleanupReport`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CleanupStepStatus {
    Done,
    Skipped { reason: &'static str },
    Failed { reason: &'static str },
}

impl CleanupStepStatus {
    pub fn is_done(&self) -> bool {
        matches!(self, Self::Done)
    }
}

/// Detailed step-by-step report returned by [`finish_purge`] (§3.10, §3.11).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PurgeCleanupReport {
    pub index_caught_up: CleanupStepStatus,
    pub index_applied_seq: Option<i64>,
    pub truth_wal_truncated: CleanupStepStatus,
    pub index_wal_truncated: CleanupStepStatus,
    pub new_backup: CleanupStepStatus,
    pub new_backup_path: Option<PathBuf>,
    pub old_backups_removed: CleanupStepStatus,
    pub deleted_backups: Vec<String>,
    pub undeleted_backups: Vec<String>,
    pub pending_flag_cleared: CleanupStepStatus,
    /// Quarantined database directories that may still hold deleted bytes; never auto-deleted (§3.11).
    pub quarantine_entries: Vec<PathBuf>,
    /// `true` if and only if every cleanup step succeeded and `meta.purge_cleanup_pending` was cleared.
    pub complete: bool,
}

/// Result returned by [`TruthStore::startup_maintenance`] (§3.11).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartupMaintenanceReport {
    pub wal_truncated: bool,
    pub temp_files_removed: Vec<String>,
    pub purge_cleanup_pending: Option<i64>,
}

impl StartupMaintenanceReport {
    pub fn has_pending_purge_cleanup(&self) -> bool {
        self.purge_cleanup_pending.is_some()
    }
}

/// A step of [`finish_purge`], so that tests can make it fail.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CleanupStep {
    IndexCatchUp,
    TruthWalTruncate,
    IndexWalTruncate,
    NewBackup,
    DeleteOldBackups,
    ClearPendingFlag,
}

impl TruthStore {
    /// Return the pending purge-cleanup timestamp stored in `meta.purge_cleanup_pending`, if any.
    pub fn purge_cleanup_pending(&self) -> Result<Option<i64>, StoreError> {
        let raw: Option<rusqlite::types::Value> = self
            .connection()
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

        let wal_truncated = match self.checkpoint_wal_truncate() {
            Ok(done) => done,
            Err(StoreError::Sqlite(ref err)) if is_busy_or_locked(err) => false,
            Err(err) => return Err(err),
        };
        let temp_files_removed = cleanup_backup_temp_files(paths)?;
        let purge_cleanup_pending = self.purge_cleanup_pending()?;

        Ok(StartupMaintenanceReport {
            wal_truncated,
            temp_files_removed,
            purge_cleanup_pending,
        })
    }
}

/// Complete hard-delete cleanup after [`TruthStore::purge`] (§3.10, §3.11):
/// catch up `index.db`, truncate WAL on both stores, create a fresh backup,
/// destroy all older backups and orphaned backup temp files, and clear
/// `meta.purge_cleanup_pending` only when every step succeeds.
///
/// Steps that remain safe after an earlier failure still run, except old backups
/// are never deleted unless the new backup succeeded.
pub fn finish_purge(
    truth: &mut TruthStore,
    index: &mut IndexStore,
    paths: &SiltbedPaths,
    now_ms: i64,
) -> Result<PurgeCleanupReport, StoreError> {
    finish_purge_failing_at(None, truth, index, paths, now_ms)
}

/// [`finish_purge`], pretending that the step `failing` fails.
pub(crate) fn finish_purge_failing_at(
    failing: Option<CleanupStep>,
    truth: &mut TruthStore,
    index: &mut IndexStore,
    paths: &SiltbedPaths,
    now_ms: i64,
) -> Result<PurgeCleanupReport, StoreError> {
    backup::format_backup_filename(now_ms)?;

    let (index_caught_up, _) = run(CleanupStep::IndexCatchUp, failing, || {
        index.catch_up(truth).map_err(reason_of)
    });
    let (truth_wal_truncated, _) = run(CleanupStep::TruthWalTruncate, failing, || {
        was_truncated(truth.checkpoint_wal_truncate())
    });
    let (index_wal_truncated, _) = run(CleanupStep::IndexWalTruncate, failing, || {
        was_truncated(index.checkpoint_truncate())
    });
    let (new_backup, created) =
        run(
            CleanupStep::NewBackup,
            failing,
            || match create_backup_after_purge(truth, paths, now_ms).map_err(reason_of)? {
                BackupOutcome::Created(info) => Ok(info),
                BackupOutcome::SourceCorrupt => Err("source_corrupt"),
            },
        );

    let mut old_backups = RemoveBackupsResult::default();
    let old_backups_removed = if let Some(created) = &created {
        let keep = created.file_name.as_str();
        let (status, removed) = run(CleanupStep::DeleteOldBackups, failing, || {
            remove_all_backups_except(paths, keep).map_err(reason_of)
        });
        old_backups = match removed {
            Some(removed) => removed,
            None => RemoveBackupsResult {
                deleted: Vec::new(),
                failed: backups_except(paths, keep)?,
            },
        };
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

    let quarantine_entries = list_quarantine_entries(paths)?;
    let is_all_done = [
        &index_caught_up,
        &truth_wal_truncated,
        &index_wal_truncated,
        &new_backup,
        &old_backups_removed,
    ]
    .into_iter()
    .all(CleanupStepStatus::is_done);
    let pending_flag_cleared = if is_all_done {
        let (status, _) = run(CleanupStep::ClearPendingFlag, failing, || {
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
        new_backup,
        new_backup_path: created.map(|backup| backup.path),
        old_backups_removed,
        deleted_backups: old_backups.deleted,
        undeleted_backups: old_backups.failed,
        pending_flag_cleared,
        quarantine_entries,
    })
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

/// The names of all backups but `keep`, oldest first.
fn backups_except(paths: &SiltbedPaths, keep: &str) -> Result<Vec<String>, StoreError> {
    let mut names: Vec<String> = backup::list_backups(paths)?
        .into_iter()
        .map(|backup| backup.file_name)
        .filter(|name| name != keep)
        .collect();
    names.sort();
    Ok(names)
}

fn clear_purge_cleanup_pending(truth: &mut TruthStore) -> Result<(), StoreError> {
    let tx = truth.write_tx()?;
    tx.execute(
        "DELETE FROM meta WHERE key = ?1",
        params![META_KEY_PURGE_CLEANUP_PENDING],
    )
    .map_err(map_sqlite_err)?;
    tx.commit().map_err(map_sqlite_err)?;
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
        StoreError::StoreCorrupt { .. } => "store_corrupt",
        StoreError::StoreMissing => "store_missing",
        StoreError::StoreAlreadyExists => "store_already_exists",
        StoreError::UnsafePath { .. } => "unsafe_path",
        StoreError::InvalidTimestamp { .. } => "invalid_timestamp",
        StoreError::Io(_) => "io_error",
        StoreError::Sqlite(ref error) if is_busy_or_locked(error) => "sqlite_busy",
        StoreError::Sqlite(_) => "sqlite_error",
    }
}
