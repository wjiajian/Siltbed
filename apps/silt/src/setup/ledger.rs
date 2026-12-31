//! File-safety backups, redacted ledger (`ledger.jsonl`), symlink resolution,
//! pre-write verification, and atomic temp-file + rename writes.

use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};
use siltbed_core::hash::sha256_hex;
use siltbed_core::paths::SiltbedPaths;
use thiserror::Error;

use super::plan::{
    FilePlanAction, FileSnapshot, LastInstallRecord, PlannedFile, SymlinkAction, SymlinkSnapshot,
};

const FILE_SAFETY_SUBDIR: &str = "file_safety";
const LEDGER_FILENAME: &str = "ledger.jsonl";
const DEFAULT_NEW_CONFIG_MODE: u32 = 0o600;
const PRIVATE_DIR_MODE: u32 = 0o700;
const PRIVATE_FILE_MODE: u32 = 0o600;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Error)]
pub enum LedgerError {
    #[error("I/O error during {context}: {source}")]
    Io {
        context: &'static str,
        #[source]
        source: io::Error,
    },
    #[error("path has no parent directory: {0}")]
    MissingParent(PathBuf),
    #[error("refusing to touch unsafe path `{0}`: {1}")]
    UnsafePath(PathBuf, &'static str),
    #[error("failed to serialize ledger entry: {0}")]
    Serialize(String),
    #[cfg(test)]
    #[error("injected failure at stage {0:?}")]
    InjectedFailure(WriteStage),
}

/// Action type recorded in `<root>/backups/file_safety/ledger.jsonl`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LedgerAction {
    Install,
    UninstallRestore,
    UninstallRemove,
    UninstallEdit,
    ClaudeMcpAdd,
    ClaudeMcpRemove,
}

/// Redacted ledger entry: records only paths, timestamp, action, SHA-256 hashes,
/// and backup filename—never file contents.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LedgerEntry {
    pub timestamp_ms: i64,
    pub action: LedgerAction,
    pub client: String,
    pub logical_path: String,
    pub effective_path: String,
    pub before_existed: bool,
    pub before_sha256: Option<String>,
    pub after_sha256: Option<String>,
    pub backup_file: Option<String>,
}

/// Result of attempting to apply one planned file operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApplyFileOutcome {
    Applied {
        backup_file: Option<String>,
    },
    /// Target changed on disk before the operation completed; if an unlinked
    /// file could not be safely restored because a new file occupied its path,
    /// `preserved_path` holds the sibling path where the moved file was kept.
    ModifiedExternally {
        preserved_path: Option<PathBuf>,
    },
}

/// Internal checkpoints used by fault-injection tests to verify crash safety
/// between every pair of write steps.
#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WriteStage {
    FirstVerify,
    BackupComplete,
    TempSyncedBeforeRename,
    StagedForRemove,
    RenamedBeforeLedger,
}

pub fn file_safety_dir(paths: &SiltbedPaths) -> PathBuf {
    paths.backups_dir().join(FILE_SAFETY_SUBDIR)
}

pub fn ledger_path(paths: &SiltbedPaths) -> PathBuf {
    file_safety_dir(paths).join(LEDGER_FILENAME)
}

pub fn stable_silt_path(paths: &SiltbedPaths) -> PathBuf {
    paths.root().join("bin").join("silt")
}

/// Take a read-only snapshot of `logical_path`, following valid symlinks to
/// their canonical regular file target.
pub fn read_file_snapshot(logical_path: &Path) -> FileSnapshot {
    let lmeta = match fs::symlink_metadata(logical_path) {
        Ok(m) => m,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return FileSnapshot::Absent,
        Err(err) => {
            return FileSnapshot::Unreadable(format!("cannot stat file: {}", err.kind()));
        }
    };

    let (effective_path, is_symlink) = if lmeta.file_type().is_symlink() {
        match fs::canonicalize(logical_path) {
            Ok(target) => (target, true),
            Err(err) => {
                return FileSnapshot::Unreadable(format!(
                    "broken or unreadable symlink ({})",
                    err.kind()
                ));
            }
        }
    } else {
        (logical_path.to_path_buf(), false)
    };

    let meta = match fs::metadata(&effective_path) {
        Ok(m) => m,
        Err(err) => {
            return FileSnapshot::Unreadable(format!("cannot inspect target ({})", err.kind()));
        }
    };
    if !meta.file_type().is_file() {
        return FileSnapshot::Unreadable(String::from("target is not a regular file"));
    }

    let bytes = match fs::read(&effective_path) {
        Ok(b) => b,
        Err(err) => {
            return FileSnapshot::Unreadable(format!("cannot read file ({})", err.kind()));
        }
    };
    let sha256 = sha256_hex(&bytes);
    let mode = file_mode(&meta);

    FileSnapshot::Present {
        bytes,
        sha256,
        mode,
        effective_path,
        is_symlink,
    }
}

/// Inspect `<root>/bin/silt` without modifying the filesystem.
pub fn read_symlink_snapshot(link_path: &Path, target_exe: &Path) -> SymlinkSnapshot {
    let meta = match fs::symlink_metadata(link_path) {
        Ok(m) => m,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return SymlinkSnapshot::Absent,
        Err(_) => return SymlinkSnapshot::NonSymlink,
    };
    if meta.file_type().is_symlink() {
        match fs::read_link(link_path) {
            Ok(target) => {
                if target == target_exe || crate::same_path_identity(link_path, target_exe) {
                    SymlinkSnapshot::SameFile
                } else {
                    SymlinkSnapshot::Symlink { target }
                }
            }
            Err(_) => SymlinkSnapshot::NonSymlink,
        }
    } else if fs::canonicalize(link_path).ok().as_deref() == Some(target_exe) {
        SymlinkSnapshot::SameFile
    } else {
        SymlinkSnapshot::NonSymlink
    }
}

/// Atomically create or update `<root>/bin/silt -> target_exe`.
pub fn apply_symlink_plan(paths: &SiltbedPaths, action: &SymlinkAction) -> Result<(), LedgerError> {
    let (link_path, target_exe) = match action {
        SymlinkAction::Create {
            link_path,
            target_exe,
        }
        | SymlinkAction::Update {
            link_path,
            target_exe,
            ..
        } => (link_path, target_exe),
        SymlinkAction::NoChange | SymlinkAction::Conflict { .. } => return Ok(()),
    };

    ensure_private_dir(paths.root())?;
    let bin_dir = paths.root().join("bin");
    ensure_private_dir(&bin_dir)?;

    #[cfg(unix)]
    {
        if matches!(
            read_symlink_snapshot(link_path, target_exe),
            SymlinkSnapshot::NonSymlink
        ) {
            return Err(LedgerError::UnsafePath(
                link_path.clone(),
                "existing path is not a symlink to the current executable",
            ));
        }
        let tmp_link = allocate_temp_path(&bin_dir, ".silt.tmp")?;
        std::os::unix::fs::symlink(target_exe, &tmp_link).map_err(|source| LedgerError::Io {
            context: "create_temp_symlink",
            source,
        })?;
        if let Err(source) = fs::rename(&tmp_link, link_path) {
            let _ = fs::remove_file(&tmp_link);
            return Err(LedgerError::Io {
                context: "rename_symlink",
                source,
            });
        }
        fsync_dir(&bin_dir)?;
        Ok(())
    }

    #[cfg(not(unix))]
    {
        let _ = (link_path, target_exe);
        Err(LedgerError::UnsafePath(
            link_path.clone(),
            "symlinks require a Unix platform",
        ))
    }
}

/// Read the latest `install` ledger entry (and verify its backup file, if any)
/// for `logical_path` / `effective_path`.
pub fn read_last_install_record(
    paths: &SiltbedPaths,
    logical_path: &Path,
    effective_path: &Path,
) -> Result<Option<LastInstallRecord>, LedgerError> {
    let path = ledger_path(paths);
    let file = match File::open(&path) {
        Ok(f) => f,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(source) => {
            return Err(LedgerError::Io {
                context: "open_ledger",
                source,
            });
        }
    };

    let logical_str = logical_path.to_string_lossy();
    let effective_str = effective_path.to_string_lossy();
    let mut latest: Option<LedgerEntry> = None;

    for line in BufReader::new(file).lines() {
        let line = line.map_err(|source| LedgerError::Io {
            context: "read_ledger_line",
            source,
        })?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        // Ignore a truncated trailing line from a crashed prior write rather than blocking uninstall.
        let Ok(entry) = serde_json::from_str::<LedgerEntry>(trimmed) else {
            continue;
        };
        if entry.logical_path == logical_str || entry.effective_path == effective_str {
            latest = Some(entry);
        }
    }

    let Some(entry) = latest else {
        return Ok(None);
    };
    if entry.action != LedgerAction::Install {
        return Ok(None);
    }
    let Some(after_sha256) = entry.after_sha256 else {
        return Ok(None);
    };

    let backup_bytes = if entry.before_existed
        && let (Some(backup_name), Some(expected_sha)) =
            (entry.backup_file.as_deref(), entry.before_sha256.as_deref())
        && is_safe_backup_filename(backup_name)
    {
        let backup_path = file_safety_dir(paths).join(backup_name);
        match fs::read(&backup_path) {
            Ok(bytes) if sha256_hex(&bytes) == expected_sha => Some(bytes),
            _ => None,
        }
    } else {
        None
    };

    Ok(Some(LastInstallRecord {
        before_existed: entry.before_existed,
        before_sha256: entry.before_sha256,
        after_sha256,
        backup_bytes,
    }))
}

/// Apply a planned file edit safely: re-verify pre-state, back up the original
/// into `<root>/backups/file_safety/` (0600), write a sibling temp file, re-verify
/// again right before atomic `rename`, and append a redacted entry to `ledger.jsonl`.
pub fn apply_file_plan(
    paths: &SiltbedPaths,
    planned: &PlannedFile,
    now_ms: i64,
) -> Result<ApplyFileOutcome, LedgerError> {
    #[cfg(test)]
    {
        apply_file_plan_inner(paths, planned, now_ms, &mut |_| Ok(()))
    }
    #[cfg(not(test))]
    {
        apply_file_plan_inner(paths, planned, now_ms)
    }
}

#[cfg(test)]
pub(crate) fn apply_file_plan_with_fault_hook(
    paths: &SiltbedPaths,
    planned: &PlannedFile,
    now_ms: i64,
    hook: &mut dyn FnMut(WriteStage) -> Result<(), LedgerError>,
) -> Result<ApplyFileOutcome, LedgerError> {
    apply_file_plan_inner(paths, planned, now_ms, hook)
}

fn apply_file_plan_inner(
    paths: &SiltbedPaths,
    planned: &PlannedFile,
    now_ms: i64,
    #[cfg(test)] hook: &mut dyn FnMut(WriteStage) -> Result<(), LedgerError>,
) -> Result<ApplyFileOutcome, LedgerError> {
    match &planned.action {
        FilePlanAction::NoChange { .. }
        | FilePlanAction::Skipped { .. }
        | FilePlanAction::Conflict { .. }
        | FilePlanAction::Unsupported { .. } => Ok(ApplyFileOutcome::Applied { backup_file: None }),
        FilePlanAction::Create {
            new_bytes,
            after_sha256,
            ..
        } => apply_create(
            paths,
            planned,
            new_bytes,
            after_sha256,
            now_ms,
            #[cfg(test)]
            hook,
        ),
        FilePlanAction::Modify {
            before_sha256,
            new_bytes,
            after_sha256,
            mode,
            ..
        } => apply_modify(
            paths,
            planned,
            before_sha256,
            new_bytes,
            after_sha256,
            *mode,
            now_ms,
            #[cfg(test)]
            hook,
        ),
        FilePlanAction::RestoreBackup {
            before_sha256,
            backup_bytes,
            after_sha256,
            mode,
            ..
        } => apply_restore(
            paths,
            planned,
            before_sha256,
            backup_bytes,
            after_sha256,
            *mode,
            now_ms,
            #[cfg(test)]
            hook,
        ),
        FilePlanAction::RemoveCreatedFile {
            before_sha256,
            mode,
            ..
        } => apply_remove_created(
            paths,
            planned,
            before_sha256,
            *mode,
            now_ms,
            #[cfg(test)]
            hook,
        ),
    }
}

fn apply_create(
    paths: &SiltbedPaths,
    planned: &PlannedFile,
    new_bytes: &[u8],
    after_sha256: &str,
    now_ms: i64,
    #[cfg(test)] hook: &mut dyn FnMut(WriteStage) -> Result<(), LedgerError>,
) -> Result<ApplyFileOutcome, LedgerError> {
    if !matches!(
        read_file_snapshot(&planned.logical_path),
        FileSnapshot::Absent
    ) {
        return Ok(ApplyFileOutcome::ModifiedExternally {
            preserved_path: None,
        });
    }
    #[cfg(test)]
    hook(WriteStage::FirstVerify)?;

    let parent = planned
        .effective_path
        .parent()
        .ok_or_else(|| LedgerError::MissingParent(planned.effective_path.clone()))?;
    fs::create_dir_all(parent).map_err(|source| LedgerError::Io {
        context: "create_config_parent_dir",
        source,
    })?;

    let tmp_path = write_sibling_temp_file(parent, new_bytes, DEFAULT_NEW_CONFIG_MODE)?;
    #[cfg(test)]
    if let Err(err) = hook(WriteStage::TempSyncedBeforeRename) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }

    // Second check immediately before atomic rename.
    if !matches!(
        read_file_snapshot(&planned.logical_path),
        FileSnapshot::Absent
    ) {
        let _ = fs::remove_file(&tmp_path);
        return Ok(ApplyFileOutcome::ModifiedExternally {
            preserved_path: None,
        });
    }
    if let Err(source) = fs::rename(&tmp_path, &planned.effective_path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(LedgerError::Io {
            context: "rename_new_config",
            source,
        });
    }
    fsync_dir(parent)?;

    #[cfg(test)]
    hook(WriteStage::RenamedBeforeLedger)?;

    append_ledger_entry(
        paths,
        &LedgerEntry {
            timestamp_ms: now_ms,
            action: LedgerAction::Install,
            client: planned.client.as_str().to_string(),
            logical_path: planned.logical_path.display().to_string(),
            effective_path: planned.effective_path.display().to_string(),
            before_existed: false,
            before_sha256: None,
            after_sha256: Some(after_sha256.to_string()),
            backup_file: None,
        },
    )?;
    Ok(ApplyFileOutcome::Applied { backup_file: None })
}

#[allow(clippy::too_many_arguments)]
fn apply_modify(
    paths: &SiltbedPaths,
    planned: &PlannedFile,
    before_sha256: &str,
    new_bytes: &[u8],
    after_sha256: &str,
    mode: Option<u32>,
    now_ms: i64,
    #[cfg(test)] hook: &mut dyn FnMut(WriteStage) -> Result<(), LedgerError>,
) -> Result<ApplyFileOutcome, LedgerError> {
    let Some(current_bytes) = verify_present_unchanged(
        &planned.logical_path,
        &planned.effective_path,
        before_sha256,
        mode,
    ) else {
        return Ok(ApplyFileOutcome::ModifiedExternally {
            preserved_path: None,
        });
    };
    #[cfg(test)]
    hook(WriteStage::FirstVerify)?;

    let backup_name = write_backup_file(
        paths,
        planned.client.as_str(),
        &planned.logical_path,
        &current_bytes,
        now_ms,
    )?;
    #[cfg(test)]
    hook(WriteStage::BackupComplete)?;

    let parent = planned
        .effective_path
        .parent()
        .ok_or_else(|| LedgerError::MissingParent(planned.effective_path.clone()))?;
    let write_mode = mode.unwrap_or(DEFAULT_NEW_CONFIG_MODE);
    let tmp_path = write_sibling_temp_file(parent, new_bytes, write_mode)?;

    #[cfg(test)]
    if let Err(err) = hook(WriteStage::TempSyncedBeforeRename) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }

    // Re-verify immediately before atomic rename so concurrent edits or permission changes are never overwritten.
    if verify_present_unchanged(
        &planned.logical_path,
        &planned.effective_path,
        before_sha256,
        mode,
    )
    .is_none()
    {
        let _ = fs::remove_file(&tmp_path);
        return Ok(ApplyFileOutcome::ModifiedExternally {
            preserved_path: None,
        });
    }

    if let Err(source) = fs::rename(&tmp_path, &planned.effective_path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(LedgerError::Io {
            context: "rename_modified_config",
            source,
        });
    }
    fsync_dir(parent)?;

    #[cfg(test)]
    hook(WriteStage::RenamedBeforeLedger)?;

    let action = if planned.action_is_uninstall() {
        LedgerAction::UninstallEdit
    } else {
        LedgerAction::Install
    };
    append_ledger_entry(
        paths,
        &LedgerEntry {
            timestamp_ms: now_ms,
            action,
            client: planned.client.as_str().to_string(),
            logical_path: planned.logical_path.display().to_string(),
            effective_path: planned.effective_path.display().to_string(),
            before_existed: true,
            before_sha256: Some(before_sha256.to_string()),
            after_sha256: Some(after_sha256.to_string()),
            backup_file: Some(backup_name.clone()),
        },
    )?;
    Ok(ApplyFileOutcome::Applied {
        backup_file: Some(backup_name),
    })
}

#[allow(clippy::too_many_arguments)]
fn apply_restore(
    paths: &SiltbedPaths,
    planned: &PlannedFile,
    before_sha256: &str,
    backup_bytes: &[u8],
    after_sha256: &str,
    mode: Option<u32>,
    now_ms: i64,
    #[cfg(test)] hook: &mut dyn FnMut(WriteStage) -> Result<(), LedgerError>,
) -> Result<ApplyFileOutcome, LedgerError> {
    if verify_present_unchanged(
        &planned.logical_path,
        &planned.effective_path,
        before_sha256,
        mode,
    )
    .is_none()
    {
        return Ok(ApplyFileOutcome::ModifiedExternally {
            preserved_path: None,
        });
    }
    #[cfg(test)]
    hook(WriteStage::FirstVerify)?;

    let parent = planned
        .effective_path
        .parent()
        .ok_or_else(|| LedgerError::MissingParent(planned.effective_path.clone()))?;
    let write_mode = mode.unwrap_or(DEFAULT_NEW_CONFIG_MODE);
    let tmp_path = write_sibling_temp_file(parent, backup_bytes, write_mode)?;

    #[cfg(test)]
    if let Err(err) = hook(WriteStage::TempSyncedBeforeRename) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }

    if verify_present_unchanged(
        &planned.logical_path,
        &planned.effective_path,
        before_sha256,
        mode,
    )
    .is_none()
    {
        let _ = fs::remove_file(&tmp_path);
        return Ok(ApplyFileOutcome::ModifiedExternally {
            preserved_path: None,
        });
    }

    if let Err(source) = fs::rename(&tmp_path, &planned.effective_path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(LedgerError::Io {
            context: "rename_restored_config",
            source,
        });
    }
    fsync_dir(parent)?;

    #[cfg(test)]
    hook(WriteStage::RenamedBeforeLedger)?;

    append_ledger_entry(
        paths,
        &LedgerEntry {
            timestamp_ms: now_ms,
            action: LedgerAction::UninstallRestore,
            client: planned.client.as_str().to_string(),
            logical_path: planned.logical_path.display().to_string(),
            effective_path: planned.effective_path.display().to_string(),
            before_existed: true,
            before_sha256: Some(before_sha256.to_string()),
            after_sha256: Some(after_sha256.to_string()),
            backup_file: None,
        },
    )?;
    Ok(ApplyFileOutcome::Applied { backup_file: None })
}

fn apply_remove_created(
    paths: &SiltbedPaths,
    planned: &PlannedFile,
    before_sha256: &str,
    mode: Option<u32>,
    now_ms: i64,
    #[cfg(test)] hook: &mut dyn FnMut(WriteStage) -> Result<(), LedgerError>,
) -> Result<ApplyFileOutcome, LedgerError> {
    if verify_present_unchanged(
        &planned.logical_path,
        &planned.effective_path,
        before_sha256,
        mode,
    )
    .is_none()
    {
        return Ok(ApplyFileOutcome::ModifiedExternally {
            preserved_path: None,
        });
    }
    let lmeta = fs::symlink_metadata(&planned.logical_path).map_err(|source| LedgerError::Io {
        context: "stat_before_remove",
        source,
    })?;
    if lmeta.file_type().is_symlink() {
        return Ok(ApplyFileOutcome::ModifiedExternally {
            preserved_path: None,
        });
    }
    #[cfg(test)]
    hook(WriteStage::FirstVerify)?;

    let parent = planned
        .effective_path
        .parent()
        .ok_or_else(|| LedgerError::MissingParent(planned.effective_path.clone()))?;
    // Move to a sibling staging name first so the exact file we verify is the
    // exact file we unlink, preventing a concurrent save from being deleted.
    let staged_path = allocate_temp_path(parent, ".siltbed.remove.tmp")?;
    if let Err(source) = fs::rename(&planned.effective_path, &staged_path) {
        if source.kind() == io::ErrorKind::NotFound {
            return Ok(ApplyFileOutcome::ModifiedExternally {
                preserved_path: None,
            });
        }
        return Err(LedgerError::Io {
            context: "stage_remove_created_config",
            source,
        });
    }

    #[cfg(test)]
    hook(WriteStage::StagedForRemove)?;

    let (staged_is_regular_file, staged_matches) = match fs::symlink_metadata(&staged_path) {
        Ok(meta) if meta.file_type().is_file() => {
            let matches = file_mode(&meta) == mode
                && fs::read(&staged_path).is_ok_and(|bytes| sha256_hex(&bytes) == before_sha256);
            (true, matches)
        }
        _ => (false, false),
    };

    if !staged_matches {
        // Restore regular files without overwriting any newly created file at the original path.
        // Avoid calling `hard_link` on non-regular entries (macOS `link(2)` follows symlinks).
        if staged_is_regular_file && fs::hard_link(&staged_path, &planned.effective_path).is_ok() {
            fs::remove_file(&staged_path).map_err(|source| LedgerError::Io {
                context: "cleanup_staged_remove_after_restore",
                source,
            })?;
            fsync_dir(parent)?;
            return Ok(ApplyFileOutcome::ModifiedExternally {
                preserved_path: None,
            });
        }
        let _ = fsync_dir(parent);
        return Ok(ApplyFileOutcome::ModifiedExternally {
            preserved_path: Some(staged_path),
        });
    }

    fs::remove_file(&staged_path).map_err(|source| LedgerError::Io {
        context: "remove_staged_created_config",
        source,
    })?;
    fsync_dir(parent)?;

    #[cfg(test)]
    hook(WriteStage::RenamedBeforeLedger)?;

    append_ledger_entry(
        paths,
        &LedgerEntry {
            timestamp_ms: now_ms,
            action: LedgerAction::UninstallRemove,
            client: planned.client.as_str().to_string(),
            logical_path: planned.logical_path.display().to_string(),
            effective_path: planned.effective_path.display().to_string(),
            before_existed: true,
            before_sha256: Some(before_sha256.to_string()),
            after_sha256: None,
            backup_file: None,
        },
    )?;
    Ok(ApplyFileOutcome::Applied { backup_file: None })
}

/// Append a redacted ledger entry for a Claude CLI MCP add/remove operation.
pub fn record_claude_mcp_ledger(
    paths: &SiltbedPaths,
    action: LedgerAction,
    now_ms: i64,
) -> Result<(), LedgerError> {
    append_ledger_entry(
        paths,
        &LedgerEntry {
            timestamp_ms: now_ms,
            action,
            client: String::from("claude_code"),
            logical_path: String::from("claude:mcp:siltbed"),
            effective_path: String::from("claude:mcp:siltbed"),
            before_existed: action == LedgerAction::ClaudeMcpRemove,
            before_sha256: None,
            after_sha256: None,
            backup_file: None,
        },
    )
}

impl PlannedFile {
    fn action_is_uninstall(&self) -> bool {
        match &self.action {
            FilePlanAction::Modify { summary, .. } => summary.starts_with("remove "),
            FilePlanAction::RestoreBackup { .. } | FilePlanAction::RemoveCreatedFile { .. } => true,
            _ => false,
        }
    }
}

pub(crate) fn verify_present_unchanged(
    logical_path: &Path,
    expected_effective: &Path,
    expected_sha256: &str,
    expected_mode: Option<u32>,
) -> Option<Vec<u8>> {
    match read_file_snapshot(logical_path) {
        FileSnapshot::Present {
            bytes,
            sha256,
            mode,
            effective_path,
            ..
        } if effective_path == expected_effective
            && sha256 == expected_sha256
            && mode == expected_mode =>
        {
            Some(bytes)
        }
        _ => None,
    }
}

fn ensure_safety_dirs(paths: &SiltbedPaths) -> Result<PathBuf, LedgerError> {
    ensure_private_dir(paths.root())?;
    ensure_private_dir(&paths.backups_dir())?;
    let safety = file_safety_dir(paths);
    ensure_private_dir(&safety)?;
    Ok(safety)
}

pub(crate) fn write_backup_file(
    paths: &SiltbedPaths,
    client: &str,
    logical_path: &Path,
    bytes: &[u8],
    now_ms: i64,
) -> Result<String, LedgerError> {
    let safety_dir = ensure_safety_dirs(paths)?;
    let safe_base = logical_path
        .file_name()
        .and_then(|s| s.to_str())
        .map_or_else(|| String::from("config"), sanitize_filename_component);

    let mut attempt = 0_u64;
    let final_name = loop {
        attempt += 1;
        let candidate = format!("{now_ms:013}-{attempt:03}-{client}-{safe_base}.bak");
        let dest = safety_dir.join(&candidate);
        match fs::symlink_metadata(&dest) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => break candidate,
            Ok(_) => {}
            Err(source) => {
                return Err(LedgerError::Io {
                    context: "probe_backup_filename",
                    source,
                });
            }
        }
    };

    let tmp_path = write_sibling_temp_file(&safety_dir, bytes, PRIVATE_FILE_MODE)?;
    let dest = safety_dir.join(&final_name);
    if let Err(source) = fs::rename(&tmp_path, &dest) {
        let _ = fs::remove_file(&tmp_path);
        return Err(LedgerError::Io {
            context: "rename_backup_file",
            source,
        });
    }
    fsync_dir(&safety_dir)?;
    Ok(final_name)
}

pub(crate) fn append_ledger_entry(
    paths: &SiltbedPaths,
    entry: &LedgerEntry,
) -> Result<(), LedgerError> {
    let safety_dir = ensure_safety_dirs(paths)?;
    let path = safety_dir.join(LEDGER_FILENAME);

    if let Ok(meta) = fs::symlink_metadata(&path)
        && (meta.file_type().is_symlink() || !meta.file_type().is_file())
    {
        return Err(LedgerError::UnsafePath(
            path,
            "ledger path must be a regular file",
        ));
    }

    let mut line =
        serde_json::to_string(entry).map_err(|err| LedgerError::Serialize(err.to_string()))?;
    line.push('\n');

    let mut opts = OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(PRIVATE_FILE_MODE);
    }
    let mut file = opts.open(&path).map_err(|source| LedgerError::Io {
        context: "open_ledger_append",
        source,
    })?;
    set_file_mode(&path, PRIVATE_FILE_MODE)?;
    file.write_all(line.as_bytes())
        .map_err(|source| LedgerError::Io {
            context: "write_ledger_entry",
            source,
        })?;
    file.sync_data().map_err(|source| LedgerError::Io {
        context: "sync_ledger",
        source,
    })?;
    fsync_dir(&safety_dir)?;
    Ok(())
}

pub(crate) fn write_sibling_temp_file(
    dir: &Path,
    bytes: &[u8],
    mode: u32,
) -> Result<PathBuf, LedgerError> {
    let tmp_path = allocate_temp_path(dir, ".siltbed.tmp")?;
    let mut opts = OpenOptions::new();
    opts.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(mode);
    }
    let mut file = opts.open(&tmp_path).map_err(|source| LedgerError::Io {
        context: "create_temp_file",
        source,
    })?;
    if let Err(err) = (|| -> Result<(), LedgerError> {
        file.write_all(bytes).map_err(|source| LedgerError::Io {
            context: "write_temp_file",
            source,
        })?;
        // Apply exact mode regardless of process umask so original permissions are preserved.
        set_file_mode(&tmp_path, mode)?;
        file.sync_all().map_err(|source| LedgerError::Io {
            context: "sync_temp_file",
            source,
        })?;
        Ok(())
    })() {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }
    Ok(tmp_path)
}

pub(crate) fn allocate_temp_path(dir: &Path, prefix: &str) -> Result<PathBuf, LedgerError> {
    let pid = std::process::id();
    for _ in 0..1024 {
        let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let candidate = dir.join(format!("{prefix}.{pid}.{seq}"));
        match fs::symlink_metadata(&candidate) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(candidate),
            Ok(_) => {}
            Err(source) => {
                return Err(LedgerError::Io {
                    context: "allocate_temp_path",
                    source,
                });
            }
        }
    }
    Err(LedgerError::UnsafePath(
        dir.to_path_buf(),
        "unable to allocate unique temporary filename",
    ))
}

pub(crate) fn ensure_private_dir(dir: &Path) -> Result<(), LedgerError> {
    match fs::symlink_metadata(dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                return Err(LedgerError::UnsafePath(
                    dir.to_path_buf(),
                    "expected a real directory, not a symlink or file",
                ));
            }
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            let mut builder = fs::DirBuilder::new();
            builder.recursive(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                builder.mode(PRIVATE_DIR_MODE);
            }
            match builder.create(dir) {
                Ok(()) => {}
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
                Err(source) => {
                    return Err(LedgerError::Io {
                        context: "create_private_dir",
                        source,
                    });
                }
            }
            let meta = fs::symlink_metadata(dir).map_err(|source| LedgerError::Io {
                context: "stat_private_dir",
                source,
            })?;
            if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                return Err(LedgerError::UnsafePath(
                    dir.to_path_buf(),
                    "expected a real directory, not a symlink or file",
                ));
            }
        }
        Err(source) => {
            return Err(LedgerError::Io {
                context: "stat_private_dir",
                source,
            });
        }
    }
    set_file_mode(dir, PRIVATE_DIR_MODE)?;
    Ok(())
}

fn sanitize_filename_component(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-') {
            out.push(ch);
        } else {
            out.push('_');
        }
    }
    if out.is_empty() || out == "." || out == ".." {
        String::from("config")
    } else {
        out
    }
}

fn is_safe_backup_filename(name: &str) -> bool {
    !name.is_empty()
        && !name.contains('/')
        && !name.contains('\\')
        && !name.contains("..")
        && name != "."
}

#[cfg(unix)]
#[allow(clippy::unnecessary_wraps)]
pub(crate) fn file_mode(meta: &fs::Metadata) -> Option<u32> {
    use std::os::unix::fs::PermissionsExt;
    Some(meta.permissions().mode() & 0o777)
}

#[cfg(not(unix))]
pub(crate) fn file_mode(_meta: &fs::Metadata) -> Option<u32> {
    None
}

#[cfg(unix)]
pub(crate) fn set_file_mode(path: &Path, mode: u32) -> Result<(), LedgerError> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).map_err(|source| LedgerError::Io {
        context: "set_permissions",
        source,
    })
}

#[cfg(not(unix))]
pub(crate) fn set_file_mode(_path: &Path, _mode: u32) -> Result<(), LedgerError> {
    Ok(())
}

#[cfg(unix)]
pub(crate) fn fsync_dir(dir: &Path) -> Result<(), LedgerError> {
    let file = File::open(dir).map_err(|source| LedgerError::Io {
        context: "open_dir_for_fsync",
        source,
    })?;
    file.sync_all().map_err(|source| LedgerError::Io {
        context: "fsync_dir",
        source,
    })
}

#[cfg(not(unix))]
pub(crate) fn fsync_dir(_dir: &Path) -> Result<(), LedgerError> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::setup::plan::{ClientTarget, SetupMode, plan_file_change};

    #[cfg(unix)]
    fn mode_bits(path: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt;
        fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn fault_injection_between_steps_never_leaves_corrupt_target() {
        for fail_stage in [
            WriteStage::FirstVerify,
            WriteStage::BackupComplete,
            WriteStage::TempSyncedBeforeRename,
            WriteStage::RenamedBeforeLedger,
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let paths = SiltbedPaths::from_root(tmp.path().join(".siltbed"));
            let cfg_dir = tmp.path().join(".gemini").join("config");
            fs::create_dir_all(&cfg_dir).unwrap();
            let cfg_path = cfg_dir.join("mcp_config.json");
            let original = "{\n  \"other\": true\n}\n";
            fs::write(&cfg_path, original).unwrap();
            #[cfg(unix)]
            set_file_mode(&cfg_path, 0o644).unwrap();

            let snap = read_file_snapshot(&cfg_path);
            let silt_bin = stable_silt_path(&paths).to_string_lossy().to_string();
            let planned = plan_file_change(
                ClientTarget::Antigravity,
                SetupMode::Install,
                cfg_path.clone(),
                &silt_bin,
                &snap,
                None,
            );

            let res = apply_file_plan_with_fault_hook(
                &paths,
                &planned,
                1_700_000_000_000,
                &mut |stage| {
                    if stage == fail_stage {
                        Err(LedgerError::InjectedFailure(stage))
                    } else {
                        Ok(())
                    }
                },
            );
            assert!(matches!(res, Err(LedgerError::InjectedFailure(s)) if s == fail_stage));

            let on_disk = fs::read_to_string(&cfg_path).unwrap();
            // File must always be valid JSON—either untouched original or complete new config.
            let parsed: serde_json::Value = serde_json::from_str(&on_disk).expect("valid JSON");
            assert_eq!(parsed["other"], serde_json::json!(true));

            if fail_stage == WriteStage::RenamedBeforeLedger {
                assert!(on_disk.contains("\"siltbed\""));
                // Even without a ledger record, uninstall still cleanly removes our entry.
                let snap2 = read_file_snapshot(&cfg_path);
                let uninstall_plan = plan_file_change(
                    ClientTarget::Antigravity,
                    SetupMode::Uninstall,
                    cfg_path.clone(),
                    &silt_bin,
                    &snap2,
                    None,
                );
                let out = apply_file_plan(&paths, &uninstall_plan, 1_700_000_001_000).unwrap();
                assert!(matches!(out, ApplyFileOutcome::Applied { .. }));
                assert_eq!(fs::read_to_string(&cfg_path).unwrap(), original);
            } else {
                assert_eq!(on_disk, original);
                // No stray temp files left next to the target config.
                let entries: Vec<_> = fs::read_dir(&cfg_dir)
                    .unwrap()
                    .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
                    .collect();
                assert_eq!(entries, vec!["mcp_config.json"]);
            }

            #[cfg(unix)]
            {
                assert_eq!(mode_bits(&cfg_path), 0o644);
                if file_safety_dir(&paths).exists() {
                    assert_eq!(mode_bits(&file_safety_dir(&paths)), 0o700);
                }
            }
        }
    }

    #[test]
    fn external_modification_before_rename_aborts_without_overwriting() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = SiltbedPaths::from_root(tmp.path().join(".siltbed"));
        let cfg_dir = tmp.path().join(".claude");
        fs::create_dir_all(&cfg_dir).unwrap();
        let cfg_path = cfg_dir.join("settings.json");
        fs::write(&cfg_path, "{\n  \"theme\": \"dark\"\n}\n").unwrap();

        let snap = read_file_snapshot(&cfg_path);
        let silt_bin = stable_silt_path(&paths).to_string_lossy().to_string();
        let planned = plan_file_change(
            ClientTarget::ClaudeCode,
            SetupMode::Install,
            cfg_path.clone(),
            &silt_bin,
            &snap,
            None,
        );

        let concurrent = "{\n  \"theme\": \"solarized\"\n}\n";
        let outcome =
            apply_file_plan_with_fault_hook(&paths, &planned, 1_700_000_000_000, &mut |stage| {
                if stage == WriteStage::TempSyncedBeforeRename {
                    fs::write(&cfg_path, concurrent).unwrap();
                }
                Ok(())
            })
            .unwrap();

        assert_eq!(
            outcome,
            ApplyFileOutcome::ModifiedExternally {
                preserved_path: None
            }
        );
        assert_eq!(fs::read_to_string(&cfg_path).unwrap(), concurrent);
    }

    #[test]
    fn remove_created_file_preserves_concurrent_user_edit_after_first_verify() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = SiltbedPaths::from_root(tmp.path().join(".siltbed"));
        let cfg_dir = tmp.path().join(".codex");
        fs::create_dir_all(&cfg_dir).unwrap();
        let cfg_path = cfg_dir.join("config.toml");

        let silt_bin = stable_silt_path(&paths).to_string_lossy().to_string();
        let install_plan = plan_file_change(
            ClientTarget::Codex,
            SetupMode::Install,
            cfg_path.clone(),
            &silt_bin,
            &FileSnapshot::Absent,
            None,
        );
        let install_out = apply_file_plan(&paths, &install_plan, 1_700_000_000_000).unwrap();
        assert!(matches!(install_out, ApplyFileOutcome::Applied { .. }));

        let snap = read_file_snapshot(&cfg_path);
        let last_install = read_last_install_record(&paths, &cfg_path, &cfg_path).unwrap();
        let uninstall_plan = plan_file_change(
            ClientTarget::Codex,
            SetupMode::Uninstall,
            cfg_path.clone(),
            &silt_bin,
            &snap,
            last_install.as_ref(),
        );
        assert!(matches!(
            uninstall_plan.action,
            FilePlanAction::RemoveCreatedFile { .. }
        ));

        let concurrent_user_cfg = "# freshly saved by user\nmodel = \"gpt-5\"\n";
        let outcome = apply_file_plan_with_fault_hook(
            &paths,
            &uninstall_plan,
            1_700_000_001_000,
            &mut |stage| {
                if stage == WriteStage::FirstVerify {
                    fs::write(&cfg_path, concurrent_user_cfg).unwrap();
                }
                Ok(())
            },
        )
        .unwrap();

        assert_eq!(
            outcome,
            ApplyFileOutcome::ModifiedExternally {
                preserved_path: None
            }
        );
        assert!(cfg_path.exists(), "user's newly saved config was deleted");
        assert_eq!(fs::read_to_string(&cfg_path).unwrap(), concurrent_user_cfg);
        let entries: Vec<_> = fs::read_dir(&cfg_dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
            .collect();
        assert_eq!(entries, vec!["config.toml"]);
    }

    #[test]
    fn remove_created_file_keeps_staged_file_when_original_path_is_occupied() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = SiltbedPaths::from_root(tmp.path().join(".siltbed"));
        let cfg_dir = tmp.path().join(".codex");
        fs::create_dir_all(&cfg_dir).unwrap();
        let cfg_path = cfg_dir.join("config.toml");

        let silt_bin = stable_silt_path(&paths).to_string_lossy().to_string();
        let install_plan = plan_file_change(
            ClientTarget::Codex,
            SetupMode::Install,
            cfg_path.clone(),
            &silt_bin,
            &FileSnapshot::Absent,
            None,
        );
        assert!(matches!(
            apply_file_plan(&paths, &install_plan, 1_700_000_000_000).unwrap(),
            ApplyFileOutcome::Applied { .. }
        ));

        let snap = read_file_snapshot(&cfg_path);
        let last_install = read_last_install_record(&paths, &cfg_path, &cfg_path).unwrap();
        let uninstall_plan = plan_file_change(
            ClientTarget::Codex,
            SetupMode::Uninstall,
            cfg_path.clone(),
            &silt_bin,
            &snap,
            last_install.as_ref(),
        );

        let moved_user_cfg = "# saved right before staging\nmodel = \"v1\"\n";
        let newer_user_cfg = "# created while staged\nmodel = \"v2\"\n";
        let outcome = apply_file_plan_with_fault_hook(
            &paths,
            &uninstall_plan,
            1_700_000_001_000,
            &mut |stage| {
                if stage == WriteStage::FirstVerify {
                    fs::write(&cfg_path, moved_user_cfg).unwrap();
                } else if stage == WriteStage::StagedForRemove {
                    fs::write(&cfg_path, newer_user_cfg).unwrap();
                }
                Ok(())
            },
        )
        .unwrap();

        let ApplyFileOutcome::ModifiedExternally {
            preserved_path: Some(saved),
        } = outcome
        else {
            panic!("expected ModifiedExternally with preserved_path, got {outcome:?}");
        };
        assert_eq!(fs::read_to_string(&cfg_path).unwrap(), newer_user_cfg);
        assert_eq!(fs::read_to_string(&saved).unwrap(), moved_user_cfg);
    }

    #[cfg(unix)]
    #[test]
    fn permission_change_between_plan_and_apply_aborts_modify_and_restore() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = SiltbedPaths::from_root(tmp.path().join(".siltbed"));
        let silt_bin = stable_silt_path(&paths).to_string_lossy().to_string();

        // 1. Modify: 0644 at plan time, user tightens to 0600 before apply.
        let claude_dir = tmp.path().join(".claude");
        fs::create_dir_all(&claude_dir).unwrap();
        let claude_path = claude_dir.join("settings.json");
        let claude_orig = "{\n  \"theme\": \"dark\"\n}\n";
        fs::write(&claude_path, claude_orig).unwrap();
        set_file_mode(&claude_path, 0o644).unwrap();

        let snap = read_file_snapshot(&claude_path);
        let install_plan = plan_file_change(
            ClientTarget::ClaudeCode,
            SetupMode::Install,
            claude_path.clone(),
            &silt_bin,
            &snap,
            None,
        );
        set_file_mode(&claude_path, 0o600).unwrap();
        let out = apply_file_plan(&paths, &install_plan, 1_700_000_000_000).unwrap();
        assert_eq!(
            out,
            ApplyFileOutcome::ModifiedExternally {
                preserved_path: None
            }
        );
        assert_eq!(mode_bits(&claude_path), 0o600);
        assert_eq!(fs::read_to_string(&claude_path).unwrap(), claude_orig);

        // 1b. Modify second check: 0644 at first verify, chmod 0600 right before rename.
        set_file_mode(&claude_path, 0o644).unwrap();
        let out_second = apply_file_plan_with_fault_hook(
            &paths,
            &install_plan,
            1_700_000_000_500,
            &mut |stage| {
                if stage == WriteStage::TempSyncedBeforeRename {
                    set_file_mode(&claude_path, 0o600).unwrap();
                }
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(
            out_second,
            ApplyFileOutcome::ModifiedExternally {
                preserved_path: None
            }
        );
        assert_eq!(mode_bits(&claude_path), 0o600);
        assert_eq!(fs::read_to_string(&claude_path).unwrap(), claude_orig);

        // 2. RestoreBackup: install with 0644, plan restore, chmod 0600 before apply.
        set_file_mode(&claude_path, 0o644).unwrap();
        let snap_ok = read_file_snapshot(&claude_path);
        let install_ok = plan_file_change(
            ClientTarget::ClaudeCode,
            SetupMode::Install,
            claude_path.clone(),
            &silt_bin,
            &snap_ok,
            None,
        );
        assert!(matches!(
            apply_file_plan(&paths, &install_ok, 1_700_000_001_000).unwrap(),
            ApplyFileOutcome::Applied { .. }
        ));
        let snap_after = read_file_snapshot(&claude_path);
        let last_install = read_last_install_record(&paths, &claude_path, &claude_path).unwrap();
        let restore_plan = plan_file_change(
            ClientTarget::ClaudeCode,
            SetupMode::Uninstall,
            claude_path.clone(),
            &silt_bin,
            &snap_after,
            last_install.as_ref(),
        );
        assert!(matches!(
            restore_plan.action,
            FilePlanAction::RestoreBackup { .. }
        ));
        set_file_mode(&claude_path, 0o600).unwrap();
        let restore_out = apply_file_plan(&paths, &restore_plan, 1_700_000_002_000).unwrap();
        assert_eq!(
            restore_out,
            ApplyFileOutcome::ModifiedExternally {
                preserved_path: None
            }
        );
        assert_eq!(mode_bits(&claude_path), 0o600);
    }

    #[cfg(unix)]
    #[test]
    fn permission_change_between_plan_and_apply_aborts_remove_created() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = SiltbedPaths::from_root(tmp.path().join(".siltbed"));
        let silt_bin = stable_silt_path(&paths).to_string_lossy().to_string();

        let codex_dir = tmp.path().join(".codex");
        fs::create_dir_all(&codex_dir).unwrap();
        let codex_path = codex_dir.join("config.toml");
        let create_plan = plan_file_change(
            ClientTarget::Codex,
            SetupMode::Install,
            codex_path.clone(),
            &silt_bin,
            &FileSnapshot::Absent,
            None,
        );
        assert!(matches!(
            apply_file_plan(&paths, &create_plan, 1_700_000_003_000).unwrap(),
            ApplyFileOutcome::Applied { .. }
        ));
        let snap_created = read_file_snapshot(&codex_path);
        let last_codex = read_last_install_record(&paths, &codex_path, &codex_path).unwrap();
        let remove_plan = plan_file_change(
            ClientTarget::Codex,
            SetupMode::Uninstall,
            codex_path.clone(),
            &silt_bin,
            &snap_created,
            last_codex.as_ref(),
        );
        assert!(matches!(
            remove_plan.action,
            FilePlanAction::RemoveCreatedFile { .. }
        ));

        // Mode change before first verify aborts removal.
        set_file_mode(&codex_path, 0o644).unwrap();
        let remove_out = apply_file_plan(&paths, &remove_plan, 1_700_000_004_000).unwrap();
        assert_eq!(
            remove_out,
            ApplyFileOutcome::ModifiedExternally {
                preserved_path: None
            }
        );
        assert!(codex_path.exists());
        assert_eq!(mode_bits(&codex_path), 0o644);

        // Mode change after first verify (caught on staged file) restores the file with new mode.
        set_file_mode(&codex_path, 0o600).unwrap();
        let remove_after_verify = apply_file_plan_with_fault_hook(
            &paths,
            &remove_plan,
            1_700_000_005_000,
            &mut |stage| {
                if stage == WriteStage::FirstVerify {
                    set_file_mode(&codex_path, 0o644).unwrap();
                }
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(
            remove_after_verify,
            ApplyFileOutcome::ModifiedExternally {
                preserved_path: None
            }
        );
        assert!(codex_path.exists());
        assert_eq!(mode_bits(&codex_path), 0o644);
    }
}
