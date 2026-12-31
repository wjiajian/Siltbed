//! Wire-serializable purge cleanup and startup maintenance report types (§3.10, §3.11, §3.14).

use std::path::PathBuf;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::api::serde_ext::intern_cleanup_reason;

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

#[derive(Serialize, Deserialize)]
#[serde(tag = "outcome", content = "detail", rename_all = "snake_case")]
enum CleanupStepStatusWire {
    Done,
    Skipped { reason: String },
    Failed { reason: String },
}

impl Serialize for CleanupStepStatus {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let wire = match self {
            Self::Done => CleanupStepStatusWire::Done,
            Self::Skipped { reason } => CleanupStepStatusWire::Skipped {
                reason: (*reason).to_string(),
            },
            Self::Failed { reason } => CleanupStepStatusWire::Failed {
                reason: (*reason).to_string(),
            },
        };
        wire.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for CleanupStepStatus {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        match CleanupStepStatusWire::deserialize(deserializer)? {
            CleanupStepStatusWire::Done => Ok(Self::Done),
            CleanupStepStatusWire::Skipped { reason } => Ok(Self::Skipped {
                reason: intern_cleanup_reason(&reason),
            }),
            CleanupStepStatusWire::Failed { reason } => Ok(Self::Failed {
                reason: intern_cleanup_reason(&reason),
            }),
        }
    }
}

fn default_not_reported() -> CleanupStepStatus {
    CleanupStepStatus::Skipped {
        reason: "not_reported",
    }
}

/// Detailed step-by-step report returned by `finish_purge` (§3.10, §3.11).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PurgeCleanupReport {
    pub index_caught_up: CleanupStepStatus,
    pub index_applied_seq: Option<i64>,
    pub truth_wal_truncated: CleanupStepStatus,
    pub index_wal_truncated: CleanupStepStatus,
    #[serde(default = "default_not_reported")]
    pub vectors_cleaned: CleanupStepStatus,
    pub new_backup: CleanupStepStatus,
    pub new_backup_path: Option<PathBuf>,
    pub old_backups_removed: CleanupStepStatus,
    pub deleted_backups: Vec<String>,
    /// Backups that are still there, and directories that may hold more of them.
    pub undeleted_backups: Vec<String>,
    pub pending_flag_cleared: CleanupStepStatus,
    pub quarantine_listed: CleanupStepStatus,
    /// Quarantined database directories that may still hold deleted bytes; never auto-deleted
    /// (§3.11). The quarantine itself if it could not be read.
    pub quarantine_entries: Vec<PathBuf>,
    /// Nothing is left to clean up: every step succeeded and `meta.purge_cleanup_pending` was
    /// cleared, or it was not set in the first place.
    pub complete: bool,
}

impl PurgeCleanupReport {
    /// Report emitted when `finish_purge` fails its pre-flight checks before touching any files
    /// (§19.3). Every step is marked `Skipped { reason: "cleanup_check_failed" }` and `complete`
    /// is `false`, distinguishing pre-flight check failure from `None` (index not open yet).
    pub fn preflight_check_failed() -> Self {
        let skipped = CleanupStepStatus::Skipped {
            reason: "cleanup_check_failed",
        };
        Self {
            index_caught_up: skipped.clone(),
            index_applied_seq: None,
            truth_wal_truncated: skipped.clone(),
            index_wal_truncated: skipped.clone(),
            vectors_cleaned: skipped.clone(),
            new_backup: skipped.clone(),
            new_backup_path: None,
            old_backups_removed: skipped.clone(),
            deleted_backups: Vec::new(),
            undeleted_backups: Vec::new(),
            pending_flag_cleared: skipped.clone(),
            quarantine_listed: skipped,
            quarantine_entries: Vec::new(),
            complete: false,
        }
    }

    /// Partition [`Self::undeleted_backups`] into `(files, unverified_dirs)`.
    ///
    /// Entries containing `/` or `\` are directories that could not be read or synced — meaning
    /// remaining old backups inside them could not be verified — rather than individual backup
    /// filenames (§19.3). Empty entries are ignored.
    pub fn partition_undeleted_backups(&self) -> (Vec<&str>, Vec<&str>) {
        let mut files = Vec::new();
        let mut dirs = Vec::new();
        for entry in &self.undeleted_backups {
            if entry.contains('/') || entry.contains('\\') {
                dirs.push(entry.as_str());
            } else if !entry.is_empty() {
                files.push(entry.as_str());
            }
        }
        (files, dirs)
    }
}

/// Result returned by `TruthStore::startup_maintenance` (§3.11).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn partition_undeleted_backups_separates_files_and_dirs() {
        let mut report = PurgeCleanupReport::preflight_check_failed();
        report.undeleted_backups = vec![
            "store-1700000000001.db".to_string(),
            "/tmp/sb/backups".to_string(),
            String::new(),
            r"C:\siltbed\backups".to_string(),
            "store-1700000000002.db".to_string(),
        ];

        let (files, dirs) = report.partition_undeleted_backups();
        assert_eq!(
            files,
            vec!["store-1700000000001.db", "store-1700000000002.db"]
        );
        assert_eq!(dirs, vec!["/tmp/sb/backups", r"C:\siltbed\backups"]);
    }
}
