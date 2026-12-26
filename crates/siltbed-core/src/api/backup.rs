//! Wire-serializable backup, rotation, and restore report types (§3.11, §3.14).

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

/// Metadata describing one verified backup file in `<root>/backups/`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackupInfo {
    pub path: PathBuf,
    pub file_name: String,
    pub timestamp_ms: i64,
    pub size_bytes: u64,
}

/// Business outcome of `create_backup` (§3.11).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", content = "detail", rename_all = "snake_case")]
pub enum BackupOutcome {
    Created(BackupInfo),
    SourceCorrupt,
}

/// Summary of `rotate_backups`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RotateBackupsReport {
    pub kept: Vec<BackupInfo>,
    pub deleted: Vec<String>,
}

/// Summary of `restore_backup` (§3.11).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestoreReport {
    pub restored_from: PathBuf,
    pub quarantined_dir: Option<PathBuf>,
    pub store_id: String,
    pub previous_epoch: Option<i64>,
    pub backup_epoch: i64,
    pub new_epoch: i64,
    pub index_files_removed: Vec<String>,
    /// Set if the backup was made between a hard delete and the end of its cleanup.
    pub purge_cleanup_pending: Option<i64>,
    /// Conversation sources that are disabled after restore (§8.2). Omitted when empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub disabled_sources: Vec<String>,
}
