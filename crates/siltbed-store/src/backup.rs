//! Truth-store backup, rotation, corruption quarantine, and recovery (§3.11).

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read};
use std::path::{Path, PathBuf};

#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};

use rusqlite::{Connection, ErrorCode, OpenFlags, Transaction, TransactionBehavior, params};
use siltbed_core::paths::SiltbedPaths;
use uuid::Uuid;

use crate::maintenance::META_KEY_PURGE_CLEANUP_PENDING;
use crate::truth::{DEFAULT_BUSY_TIMEOUT_MS, TOMBSTONE_HMAC_KEY_BYTES, TruthStore, map_sqlite_err};
use crate::{STORE_SCHEMA_VERSION, StoreError, assert_sqlite_version};

/// Default number of backups retained by [`rotate_backups`] (§3.11).
pub const DEFAULT_BACKUP_KEEP: usize = 7;

/// Largest 13-digit non-negative millisecond timestamp accepted for backup filenames.
pub const MAX_BACKUP_TIMESTAMP_MS: i64 = 9_999_999_999_999;

/// Standard 16-byte SQLite 3 database header prefix.
const SQLITE_HEADER_MAGIC: &[u8; 16] = b"SQLite format 3\0";

/// Minimum length of a valid SQLite 3 header (page 1 header is 100 bytes).
const SQLITE_HEADER_MIN_LEN: u64 = 100;

const STORE_FILE_NAMES: [&str; 3] = ["store.db", "store.db-wal", "store.db-shm"];
const INDEX_FILE_NAMES: [&str; 3] = ["index.db", "index.db-wal", "index.db-shm"];

const RESTORE_TEMP_PREFIX: &str = ".store-restore-";
const TEMP_SUFFIX: &str = ".db.tmp";

/// Metadata describing one verified backup file in `<root>/backups/`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackupInfo {
    pub path: PathBuf,
    pub file_name: String,
    pub timestamp_ms: i64,
    pub size_bytes: u64,
}

/// Business outcome of [`create_backup`] (§3.11).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BackupOutcome {
    Created(BackupInfo),
    SourceCorrupt,
}

/// Summary of [`rotate_backups`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RotateBackupsReport {
    pub kept: Vec<BackupInfo>,
    pub deleted: Vec<String>,
}

/// Summary of [`restore_backup`] (§3.11).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestoreReport {
    pub restored_from: PathBuf,
    pub quarantined_dir: Option<PathBuf>,
    pub store_id: String,
    pub previous_epoch: Option<i64>,
    pub backup_epoch: i64,
    pub new_epoch: i64,
    pub index_files_removed: Vec<String>,
}

/// Result of removing backups other than the freshly created one during purge cleanup.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct RemoveBackupsResult {
    pub deleted: Vec<String>,
    pub failed: Vec<String>,
}

/// Metadata extracted from a verified database or backup file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct VerifiedStoreMeta {
    pub schema_version: u32,
    pub store_id: String,
    pub store_epoch: i64,
}

/// Internal fault-injection hooks for backup failure-path tests.
#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BackupFault {
    CorruptTempAfterVacuum,
    FailBeforeRename,
}

/// Internal fault-injection hooks for restore failure-path tests.
#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RestoreFault {
    BeforeQuarantine,
    AfterIndexDelete,
    /// The process ends here, so nothing is rolled back.
    CrashAfterQuarantine,
    Rename,
}

/// Guard that removes a temporary regular file inside an expected directory unless disarmed.
struct TempFileGuard {
    dir: PathBuf,
    path: PathBuf,
    file_name: String,
    armed: bool,
}

impl TempFileGuard {
    fn new(dir: PathBuf, path: PathBuf, file_name: String) -> Self {
        Self {
            dir,
            path,
            file_name,
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = safe_remove_regular_file(
                &self.dir,
                &self.path,
                &self.file_name,
                "temp_file_cleanup",
            );
        }
    }
}

/// Create a verified, compacted snapshot backup of `truth` at
/// `<root>/backups/store-<now_ms 13 digits>.db` (§3.11).
pub fn create_backup(
    truth: &TruthStore,
    paths: &SiltbedPaths,
    now_ms: i64,
) -> Result<BackupOutcome, StoreError> {
    create_backup_inner(
        truth,
        paths,
        now_ms,
        PendingFlag::Keep,
        #[cfg(test)]
        None,
    )
}

/// The backup that replaces all older ones after a hard delete. It holds nothing left to clean up;
/// if it still said so, restoring it one day would make the daemon delete every other backup.
pub(crate) fn create_backup_after_purge(
    truth: &TruthStore,
    paths: &SiltbedPaths,
    now_ms: i64,
) -> Result<BackupOutcome, StoreError> {
    create_backup_inner(
        truth,
        paths,
        now_ms,
        PendingFlag::Clear,
        #[cfg(test)]
        None,
    )
}

/// What to do with `meta.purge_cleanup_pending` in a new backup.
#[derive(Clone, Copy, PartialEq, Eq)]
enum PendingFlag {
    Keep,
    Clear,
}

#[cfg(test)]
pub(crate) fn create_backup_with_fault(
    truth: &TruthStore,
    paths: &SiltbedPaths,
    now_ms: i64,
    fault: Option<BackupFault>,
) -> Result<BackupOutcome, StoreError> {
    create_backup_inner(truth, paths, now_ms, PendingFlag::Keep, fault)
}

fn create_backup_inner(
    truth: &TruthStore,
    paths: &SiltbedPaths,
    now_ms: i64,
    pending: PendingFlag,
    #[cfg(test)] fault: Option<BackupFault>,
) -> Result<BackupOutcome, StoreError> {
    let final_name = format_backup_filename(now_ms)?;

    match truth.quick_check() {
        Ok(true) => {}
        Ok(false) | Err(StoreError::StoreCorrupt { .. }) => {
            return Ok(BackupOutcome::SourceCorrupt);
        }
        Err(err) => return Err(err),
    }

    let expected_version = truth.schema_version()?;
    let expected_store_id = truth.store_id()?;

    ensure_private_dir(paths.root(), "root_dir")?;
    let backups_dir = paths.backups_dir();
    ensure_private_dir(&backups_dir, "backups_dir")?;

    let tmp_name = format_backup_temp_filename(now_ms)?;
    let tmp_path = backups_dir.join(&tmp_name);
    // Pre-creating a 0-byte 0600 file via O_CREAT|O_EXCL prevents any world-readable
    // window and refuses symlinks; SQLite 3.55 VACUUM INTO writes into it preserving 0600.
    let tmp_file = create_private_empty_file(&tmp_path)?;
    drop(tmp_file);
    let mut guard = TempFileGuard::new(backups_dir.clone(), tmp_path.clone(), tmp_name.clone());

    let tmp_str = tmp_path.to_str().ok_or(StoreError::UnsafePath {
        context: "backup_temp_path",
    })?;
    if tmp_str.contains('\0') {
        return Err(StoreError::UnsafePath {
            context: "backup_temp_path",
        });
    }

    truth
        .connection()
        .execute("VACUUM INTO ?1", params![tmp_str])
        .map_err(map_sqlite_err)?;

    let _ = validate_regular_file_in_dir(&backups_dir, &tmp_path, &tmp_name, "backup_temp_file")?
        .ok_or(StoreError::UnsafePath {
        context: "backup_temp_file",
    })?;
    if pending == PendingFlag::Clear {
        edit_staged_store(&tmp_path, |tx| {
            tx.execute(
                "DELETE FROM meta WHERE key = ?1",
                params![META_KEY_PURGE_CLEANUP_PENDING],
            )
            .map_err(map_sqlite_err)?;
            Ok(())
        })?;
    }
    set_file_mode_0600(&tmp_path)?;
    fsync_file(&tmp_path)?;

    #[cfg(test)]
    if fault == Some(BackupFault::CorruptTempAfterVacuum) {
        let mut bytes = fs::read(&tmp_path)?;
        if let Some(slice) = bytes.get_mut(100..200) {
            for b in slice {
                *b ^= 0xFF;
            }
        }
        fs::write(&tmp_path, bytes)?;
    }

    verify_backup_file(&tmp_path, Some(&expected_store_id), Some(expected_version))?;

    let final_path = backups_dir.join(&final_name);
    let _ = validate_regular_file_in_dir(&backups_dir, &final_path, &final_name, "backup_target")?;

    #[cfg(test)]
    if fault == Some(BackupFault::FailBeforeRename) {
        return Err(StoreError::Io(io::Error::other("injected_rename_failure")));
    }

    fs::rename(&tmp_path, &final_path)?;
    guard.disarm();
    fsync_dir(&backups_dir)?;

    let meta =
        validate_regular_file_in_dir(&backups_dir, &final_path, &final_name, "backup_target")?
            .ok_or(StoreError::UnsafePath {
                context: "backup_target",
            })?;

    Ok(BackupOutcome::Created(BackupInfo {
        path: final_path,
        file_name: final_name,
        timestamp_ms: now_ms,
        size_bytes: meta.len(),
    }))
}

/// List verified-name regular backup files in `<root>/backups/`, newest first (§3.11).
pub fn list_backups(paths: &SiltbedPaths) -> Result<Vec<BackupInfo>, StoreError> {
    if !validate_existing_dir(paths.root(), "root_dir")? {
        return Ok(Vec::new());
    }
    let backups_dir = paths.backups_dir();
    if !validate_existing_dir(&backups_dir, "backups_dir")? {
        return Ok(Vec::new());
    }

    let mut backups = Vec::new();
    for entry in fs::read_dir(&backups_dir)? {
        let entry = entry?;
        let raw_name = entry.file_name();
        let Some(name) = raw_name.to_str() else {
            continue;
        };
        let Some(ts) = parse_backup_filename(name) else {
            continue;
        };
        let path = backups_dir.join(name);
        let meta = match fs::symlink_metadata(&path) {
            Ok(m) => m,
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            Err(err) => return Err(StoreError::Io(err)),
        };
        if meta.file_type().is_symlink() || !meta.file_type().is_file() {
            continue;
        }
        backups.push(BackupInfo {
            path,
            file_name: name.to_string(),
            timestamp_ms: ts,
            size_bytes: meta.len(),
        });
    }

    backups.sort_by(|a, b| {
        b.timestamp_ms
            .cmp(&a.timestamp_ms)
            .then_with(|| a.file_name.cmp(&b.file_name))
    });
    Ok(backups)
}

/// Retain the newest `keep` strictly-named regular backups and delete older ones (§3.11).
pub fn rotate_backups(
    paths: &SiltbedPaths,
    keep: usize,
) -> Result<RotateBackupsReport, StoreError> {
    let backups = list_backups(paths)?;
    let backups_dir = paths.backups_dir();
    let mut kept = Vec::new();
    let mut deleted = Vec::new();

    for (idx, info) in backups.into_iter().enumerate() {
        if idx < keep {
            kept.push(info);
        } else if safe_remove_regular_file(
            &backups_dir,
            &info.path,
            &info.file_name,
            "rotate_backup_delete",
        )? {
            deleted.push(info.file_name);
        }
    }

    if !deleted.is_empty() {
        fsync_dir(&backups_dir)?;
    }

    Ok(RotateBackupsReport { kept, deleted })
}

/// Restore `store.db` from `backup` after verifying the backup, quarantining existing
/// `store.db` files, bumping `store_epoch`, and removing stale `index.db` files (§3.11).
pub fn restore_backup(
    paths: &SiltbedPaths,
    backup: &Path,
    now_ms: i64,
) -> Result<RestoreReport, StoreError> {
    restore_backup_inner(
        paths,
        backup,
        now_ms,
        #[cfg(test)]
        None,
    )
}

#[cfg(test)]
pub(crate) fn restore_backup_with_fault(
    paths: &SiltbedPaths,
    backup: &Path,
    now_ms: i64,
    fault: Option<RestoreFault>,
) -> Result<RestoreReport, StoreError> {
    restore_backup_inner(paths, backup, now_ms, fault)
}

fn restore_backup_inner(
    paths: &SiltbedPaths,
    backup: &Path,
    now_ms: i64,
    #[cfg(test)] fault: Option<RestoreFault>,
) -> Result<RestoreReport, StoreError> {
    let (verified, previous_epoch, new_epoch) =
        validate_restore_inputs_and_epoch(paths, backup, now_ms)?;

    let root = paths.root();
    ensure_private_dir(root, "root_dir")?;

    // Stage the backup into a 0600 temp file in root and bump store_epoch before
    // moving the existing store aside, so staging errors leave the old store untouched.
    let tmp_name = format!(
        "{RESTORE_TEMP_PREFIX}{}{TEMP_SUFFIX}",
        Uuid::now_v7().simple()
    );
    let tmp_path = root.join(&tmp_name);
    let mut guard = TempFileGuard::new(root.to_path_buf(), tmp_path.clone(), tmp_name);
    stage_backup_with_epoch(backup, &tmp_path, new_epoch)?;

    #[cfg(test)]
    if fault == Some(RestoreFault::BeforeQuarantine) {
        return Err(StoreError::Io(io::Error::other(
            "injected_before_quarantine_failure",
        )));
    }

    // The index goes before the new store arrives: with the old store unreadable, the new epoch may
    // be one the index has already seen, so a stale index could pass for a current one.
    let index_files_removed = remove_index_files(root)?;

    #[cfg(test)]
    if fault == Some(RestoreFault::AfterIndexDelete) {
        return Err(StoreError::Io(io::Error::other(
            "injected_after_index_delete",
        )));
    }

    let existing_store_files = collect_existing_store_files(paths)?;
    let quarantined_dir = if existing_store_files.is_empty() {
        None
    } else {
        Some(quarantine_store_files(paths, now_ms)?)
    };

    #[cfg(test)]
    if fault == Some(RestoreFault::CrashAfterQuarantine) {
        return Err(StoreError::Io(io::Error::other("injected_crash")));
    }

    let rename = || {
        #[cfg(test)]
        if fault == Some(RestoreFault::Rename) {
            return Err(io::Error::other("injected_rename_failure"));
        }
        fs::rename(&tmp_path, paths.store_db())
    };
    if let Err(rename_err) = rename() {
        if let Some(ref qdir) = quarantined_dir {
            let _ = rollback_quarantine_dir(qdir, root);
        }
        return Err(StoreError::Io(rename_err));
    }
    guard.disarm();
    fsync_dir(root)?;

    Ok(RestoreReport {
        restored_from: backup.to_path_buf(),
        quarantined_dir,
        store_id: verified.store_id,
        previous_epoch,
        backup_epoch: verified.store_epoch,
        new_epoch,
        index_files_removed,
    })
}

fn remove_index_files(root: &Path) -> Result<Vec<String>, StoreError> {
    let mut removed = Vec::new();
    for name in INDEX_FILE_NAMES {
        if safe_remove_regular_file(root, &root.join(name), name, "restore_index_cleanup")? {
            removed.push(name.to_string());
        }
    }
    if !removed.is_empty() {
        fsync_dir(root)?;
    }
    Ok(removed)
}

fn validate_restore_inputs_and_epoch(
    paths: &SiltbedPaths,
    backup: &Path,
    now_ms: i64,
) -> Result<(VerifiedStoreMeta, Option<i64>, i64), StoreError> {
    if now_ms < 0 {
        return Err(StoreError::InvalidTimestamp {
            context: "restore_timestamp",
        });
    }

    let backup_meta = fs::symlink_metadata(backup)?;
    if backup_meta.file_type().is_symlink() || !backup_meta.file_type().is_file() {
        return Err(StoreError::UnsafePath {
            context: "restore_backup_source",
        });
    }
    if backup_meta.len() == 0 {
        return Err(StoreError::StoreCorrupt {
            reason: "empty_backup",
        });
    }

    // A quarantined store may have committed rows that only its WAL holds; copying the main file
    // alone would drop them silently.
    let mut wal = backup.as_os_str().to_os_string();
    wal.push("-wal");
    match fs::symlink_metadata(PathBuf::from(wal)) {
        Ok(meta) if meta.len() > 0 => {
            return Err(StoreError::StoreCorrupt {
                reason: "backup_has_wal",
            });
        }
        Ok(_) => {}
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(StoreError::Io(err)),
    }

    let root = paths.root();
    let root_exists = validate_existing_dir(root, "root_dir")?;
    if root_exists && same_file_identity(backup, &paths.store_db())? {
        return Err(StoreError::UnsafePath {
            context: "restore_backup_same_as_store",
        });
    }

    // Validate the backup completely before touching any existing store files.
    let verified = verify_backup_file(backup, None, None)?;

    let previous_epoch = if root_exists {
        try_read_existing_epoch(paths)
    } else {
        None
    };

    let base_epoch =
        previous_epoch.map_or(verified.store_epoch, |old| old.max(verified.store_epoch));
    let new_epoch = base_epoch.checked_add(1).ok_or(StoreError::CorruptData {
        context: "meta.store_epoch",
    })?;

    Ok((verified, previous_epoch, new_epoch))
}

fn stage_backup_with_epoch(
    backup: &Path,
    tmp_path: &Path,
    new_epoch: i64,
) -> Result<(), StoreError> {
    {
        let mut src = File::open(backup)?;
        let mut dst = create_private_empty_file(tmp_path)?;
        io::copy(&mut src, &mut dst)?;
        dst.sync_all()?;
    }
    edit_staged_store(tmp_path, |tx| {
        let updated = tx
            .execute(
                "UPDATE meta SET value = ?1 WHERE key = 'store_epoch'",
                params![new_epoch],
            )
            .map_err(map_sqlite_err)?;
        if updated == 1 {
            Ok(())
        } else {
            Err(StoreError::StoreCorrupt {
                reason: "missing_or_corrupt_meta",
            })
        }
    })?;
    set_file_mode_0600(tmp_path)?;
    fsync_file(tmp_path)
}

/// Move `store.db`, `store.db-wal`, and `store.db-shm` into
/// `<root>/quarantine/store-<now_ms>/` with 0700 directory permissions (§3.11).
pub(crate) fn quarantine_store_files(
    paths: &SiltbedPaths,
    now_ms: i64,
) -> Result<PathBuf, StoreError> {
    if now_ms < 0 {
        return Err(StoreError::InvalidTimestamp {
            context: "quarantine_timestamp",
        });
    }

    let root = paths.root();
    if !validate_existing_dir(root, "root_dir")? {
        return Err(StoreError::StoreMissing);
    }

    let to_move = collect_existing_store_files(paths)?;
    if to_move.is_empty() {
        return Err(StoreError::StoreMissing);
    }

    let quarantine_root = paths.quarantine_dir();
    ensure_private_dir(&quarantine_root, "quarantine_dir")?;

    let target_dir = create_unique_quarantine_subdir(&quarantine_root, now_ms)?;
    let move_all = || -> Result<(), StoreError> {
        for name in to_move {
            fs::rename(root.join(name), target_dir.join(name))?;
        }
        fsync_dir(&target_dir)?;
        fsync_dir(root)
    };
    if let Err(err) = move_all() {
        let _ = rollback_quarantine_dir(&target_dir, root);
        return Err(err);
    }
    Ok(target_dir)
}

/// Remove temporary files that an interrupted backup or restore left behind. Each may be a full
/// copy of the store.
pub(crate) fn cleanup_backup_temp_files(paths: &SiltbedPaths) -> Result<Vec<String>, StoreError> {
    if !validate_existing_dir(paths.root(), "root_dir")? {
        return Ok(Vec::new());
    }
    let mut removed = remove_temp_files(paths.root(), is_restore_temp_filename)?;
    let backups_dir = paths.backups_dir();
    if validate_existing_dir(&backups_dir, "backups_dir")? {
        removed.extend(remove_temp_files(&backups_dir, is_backup_temp_filename)?);
    }
    removed.sort();
    Ok(removed)
}

fn remove_temp_files(dir: &Path, is_temp: fn(&str) -> bool) -> Result<Vec<String>, StoreError> {
    let mut removed = Vec::new();
    for entry in fs::read_dir(dir)? {
        let raw_name = entry?.file_name();
        let Some(name) = raw_name.to_str().filter(|name| is_temp(name)) else {
            continue;
        };
        let path = dir.join(name);
        let is_file = match fs::symlink_metadata(&path) {
            Ok(meta) => meta.file_type().is_file(),
            Err(err) if err.kind() == io::ErrorKind::NotFound => false,
            Err(err) => return Err(StoreError::Io(err)),
        };
        if is_file {
            fs::remove_file(&path)?;
            removed.push(name.to_string());
        }
    }
    if !removed.is_empty() {
        fsync_dir(dir)?;
    }
    Ok(removed)
}

/// Remove every strictly-named backup and backup temp file except `keep_name`,
/// collecting any filenames that failed to delete rather than aborting early.
pub(crate) fn remove_all_backups_except(
    paths: &SiltbedPaths,
    keep_name: &str,
) -> Result<RemoveBackupsResult, StoreError> {
    let mut out = RemoveBackupsResult::default();
    if !validate_existing_dir(paths.root(), "root_dir")? {
        return Ok(out);
    }
    // An interrupted restore leaves a copy of a backup in the root itself.
    out.deleted
        .extend(remove_temp_files(paths.root(), is_restore_temp_filename)?);
    let backups_dir = paths.backups_dir();
    if !validate_existing_dir(&backups_dir, "backups_dir")? {
        return Ok(out);
    }

    let mut candidates = Vec::new();
    for entry in fs::read_dir(&backups_dir)? {
        let entry = entry?;
        let raw_name = entry.file_name();
        let Some(name) = raw_name.to_str() else {
            continue;
        };
        if name == keep_name {
            continue;
        }
        if parse_backup_filename(name).is_none() && !is_backup_temp_filename(name) {
            continue;
        }
        candidates.push(name.to_string());
    }
    candidates.sort();

    for name in candidates {
        let path = backups_dir.join(&name);
        let meta = match fs::symlink_metadata(&path) {
            Ok(m) => m,
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            Err(_) => {
                out.failed.push(name);
                continue;
            }
        };
        if meta.file_type().is_symlink() || !meta.file_type().is_file() {
            continue;
        }
        match fs::remove_file(&path) {
            Ok(()) => out.deleted.push(name),
            Err(_) => out.failed.push(name),
        }
    }

    if !out.deleted.is_empty() {
        fsync_dir(&backups_dir)?;
    }
    Ok(out)
}

/// List entries under `<root>/quarantine/` in deterministic order without modifying them.
pub(crate) fn list_quarantine_entries(paths: &SiltbedPaths) -> Result<Vec<PathBuf>, StoreError> {
    if !validate_existing_dir(paths.root(), "root_dir")? {
        return Ok(Vec::new());
    }
    let quarantine_dir = paths.quarantine_dir();
    if !validate_existing_dir(&quarantine_dir, "quarantine_dir")? {
        return Ok(Vec::new());
    }

    let mut entries = Vec::new();
    for entry in fs::read_dir(&quarantine_dir)? {
        let entry = entry?;
        entries.push(entry.path());
    }
    entries.sort();
    Ok(entries)
}

/// Format `<root>/backups/` filename `store-<13-digit now_ms>.db`.
pub(crate) fn format_backup_filename(now_ms: i64) -> Result<String, StoreError> {
    if !(0..=MAX_BACKUP_TIMESTAMP_MS).contains(&now_ms) {
        return Err(StoreError::InvalidTimestamp {
            context: "backup_timestamp",
        });
    }
    Ok(format!("store-{now_ms:013}.db"))
}

/// Parse a strict `store-<13 ASCII digits>.db` backup filename.
pub(crate) fn parse_backup_filename(name: &str) -> Option<i64> {
    let body = name.strip_prefix("store-")?.strip_suffix(".db")?;
    if body.len() != 13 || !body.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    body.parse::<i64>().ok()
}

pub(crate) fn format_backup_temp_filename(now_ms: i64) -> Result<String, StoreError> {
    if !(0..=MAX_BACKUP_TIMESTAMP_MS).contains(&now_ms) {
        return Err(StoreError::InvalidTimestamp {
            context: "backup_timestamp",
        });
    }
    Ok(format!(
        ".store-{now_ms:013}-{}.db.tmp",
        Uuid::now_v7().simple()
    ))
}

/// Match strictly `.store-<13 digits>-<32 lowercase hex>.db.tmp`.
pub(crate) fn is_backup_temp_filename(name: &str) -> bool {
    let Some(body) = name
        .strip_prefix(".store-")
        .and_then(|s| s.strip_suffix(".db.tmp"))
    else {
        return false;
    };
    let Some((ts, id)) = body.split_once('-') else {
        return false;
    };
    ts.len() == 13 && ts.bytes().all(|b| b.is_ascii_digit()) && is_simple_uuid(id)
}

/// Match strictly `.store-restore-<32 lowercase hex>.db.tmp`.
fn is_restore_temp_filename(name: &str) -> bool {
    name.strip_prefix(RESTORE_TEMP_PREFIX)
        .and_then(|rest| rest.strip_suffix(TEMP_SUFFIX))
        .is_some_and(is_simple_uuid)
}

fn is_simple_uuid(id: &str) -> bool {
    id.len() == 32 && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Verify a backup file read-only with `immutable=1` (creating zero sidecar files).
pub(crate) fn verify_backup_file(
    path: &Path,
    expected_store_id: Option<&str>,
    expected_version: Option<u32>,
) -> Result<VerifiedStoreMeta, StoreError> {
    assert_sqlite_version()?;

    let meta = fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return Err(StoreError::UnsafePath {
            context: "verify_backup_file",
        });
    }
    if !has_sqlite_magic_header(path)? {
        return Err(StoreError::StoreCorrupt {
            reason: "sqlite_notadb",
        });
    }

    let uri = sqlite_immutable_uri(path)?;
    let conn = Connection::open_with_flags(
        &uri,
        OpenFlags::SQLITE_OPEN_READ_ONLY
            | OpenFlags::SQLITE_OPEN_URI
            | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(map_sqlite_err)?;

    let user_version: u32 = conn
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .map_err(map_sqlite_err)?;
    if user_version > STORE_SCHEMA_VERSION {
        return Err(StoreError::UnsupportedSchemaVersion {
            found: user_version,
        });
    }
    if user_version == 0 {
        return Err(StoreError::StoreCorrupt {
            reason: "schema_version_zero",
        });
    }
    if let Some(exp_ver) = expected_version
        && user_version != exp_ver
    {
        return Err(StoreError::StoreCorrupt {
            reason: "backup_version_mismatch",
        });
    }

    let qc: String = conn
        .query_row("PRAGMA quick_check(1)", [], |row| row.get(0))
        .map_err(map_sqlite_err)?;
    if !qc.eq_ignore_ascii_case("ok") {
        return Err(StoreError::StoreCorrupt {
            reason: "quick_check_failed",
        });
    }

    let verified = verify_required_meta(&conn, user_version)?;
    if let Some(exp_id) = expected_store_id
        && verified.store_id != exp_id
    {
        return Err(StoreError::StoreCorrupt {
            reason: "backup_store_id_mismatch",
        });
    }

    Ok(verified)
}

/// Validate that `meta` contains well-formed `store_id`, `store_epoch`, `device_id`,
/// and 32-byte `tombstone_hmac_key`.
pub(crate) fn verify_required_meta(
    conn: &Connection,
    schema_version: u32,
) -> Result<VerifiedStoreMeta, StoreError> {
    let store_id: String = query_meta_required(conn, "store_id")?;
    if store_id.is_empty() {
        return Err(StoreError::StoreCorrupt {
            reason: "empty_store_id",
        });
    }

    let store_epoch: i64 = query_meta_required(conn, "store_epoch")?;
    if store_epoch < 1 {
        return Err(StoreError::StoreCorrupt {
            reason: "invalid_store_epoch",
        });
    }

    let device_id: String = query_meta_required(conn, "device_id")?;
    if device_id.is_empty() {
        return Err(StoreError::StoreCorrupt {
            reason: "empty_device_id",
        });
    }

    let hmac_key: Vec<u8> = query_meta_required(conn, "tombstone_hmac_key")?;
    if hmac_key.len() != TOMBSTONE_HMAC_KEY_BYTES {
        return Err(StoreError::StoreCorrupt {
            reason: "invalid_tombstone_hmac_key",
        });
    }

    Ok(VerifiedStoreMeta {
        schema_version,
        store_id,
        store_epoch,
    })
}

fn query_meta_required<T: rusqlite::types::FromSql>(
    conn: &Connection,
    key: &str,
) -> Result<T, StoreError> {
    conn.query_row("SELECT value FROM meta WHERE key = ?1", [key], |row| {
        row.get(0)
    })
    .map_err(map_meta_query_err)
}

fn map_meta_query_err(err: rusqlite::Error) -> StoreError {
    match &err {
        rusqlite::Error::QueryReturnedNoRows | rusqlite::Error::InvalidColumnType(_, _, _) => {
            StoreError::StoreCorrupt {
                reason: "missing_or_corrupt_meta",
            }
        }
        rusqlite::Error::SqliteFailure(ffi, _) => match ffi.code {
            ErrorCode::DatabaseCorrupt => StoreError::StoreCorrupt {
                reason: "sqlite_corrupt",
            },
            ErrorCode::NotADatabase => StoreError::StoreCorrupt {
                reason: "sqlite_notadb",
            },
            ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked => StoreError::Sqlite(err),
            _ => StoreError::StoreCorrupt {
                reason: "missing_or_corrupt_meta",
            },
        },
        _ => StoreError::Sqlite(err),
    }
}

/// Check that `path` is at least 100 bytes and begins with `"SQLite format 3\0"`.
pub(crate) fn has_sqlite_magic_header(path: &Path) -> Result<bool, StoreError> {
    let meta = fs::symlink_metadata(path)?;
    if meta.len() < SQLITE_HEADER_MIN_LEN {
        return Ok(false);
    }
    let mut file = File::open(path)?;
    let mut header = [0u8; 16];
    file.read_exact(&mut header)?;
    Ok(&header == SQLITE_HEADER_MAGIC)
}

/// Build an `immutable=1` SQLite URI without touching the filesystem.
pub(crate) fn sqlite_immutable_uri(path: &Path) -> Result<String, StoreError> {
    let raw = path.to_str().ok_or(StoreError::UnsafePath {
        context: "sqlite_uri_path",
    })?;
    if raw.contains('\0') {
        return Err(StoreError::UnsafePath {
            context: "sqlite_uri_path",
        });
    }
    let mut uri = String::with_capacity(raw.len() + 24);
    uri.push_str("file:");
    for ch in raw.chars() {
        match ch {
            '%' => uri.push_str("%25"),
            '?' => uri.push_str("%3F"),
            '#' => uri.push_str("%23"),
            _ => uri.push(ch),
        }
    }
    uri.push_str("?immutable=1");
    Ok(uri)
}

/// Ensure `dir` exists as a real directory (not a symlink) and is inaccessible to group/other.
/// Preserves existing owner bits so read-only directories (e.g. 0500) are not unlocked.
pub(crate) fn ensure_private_dir(dir: &Path, context: &'static str) -> Result<(), StoreError> {
    match fs::symlink_metadata(dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                return Err(StoreError::UnsafePath { context });
            }
            tighten_dir_group_other_bits(dir, &meta)?;
            Ok(())
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            create_private_dir_recursive(dir, context)
        }
        Err(err) => Err(StoreError::Io(err)),
    }
}

fn create_private_dir_recursive(dir: &Path, context: &'static str) -> Result<(), StoreError> {
    if let Some(parent) = dir.parent()
        && !parent.as_os_str().is_empty()
    {
        match fs::symlink_metadata(parent) {
            Ok(meta) => {
                // Allow OS-level system symlinks (e.g. /var -> /private/var on macOS)
                // above the Siltbed root, only requiring the resolved ancestor to be a dir.
                if !meta.file_type().is_dir() && !fs::metadata(parent).is_ok_and(|m| m.is_dir()) {
                    return Err(StoreError::UnsafePath { context });
                }
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                create_private_dir_recursive(parent, context)?;
            }
            Err(err) => return Err(StoreError::Io(err)),
        }
    }

    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    builder.mode(0o700);
    match builder.create(dir) {
        Ok(()) => {
            set_dir_mode_0700(dir)?;
            Ok(())
        }
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
            let meta = fs::symlink_metadata(dir)?;
            if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                return Err(StoreError::UnsafePath { context });
            }
            tighten_dir_group_other_bits(dir, &meta)?;
            Ok(())
        }
        Err(err) => Err(StoreError::Io(err)),
    }
}

/// Return `Ok(true)` if `dir` exists as a real non-symlink directory, `Ok(false)` if missing.
pub(crate) fn validate_existing_dir(dir: &Path, context: &'static str) -> Result<bool, StoreError> {
    match fs::symlink_metadata(dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                return Err(StoreError::UnsafePath { context });
            }
            Ok(true)
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(StoreError::Io(err)),
    }
}

/// Validate that `path` lies directly under `dir` with exact name `expected_name`
/// and, if present, is a regular file (never a symlink or directory).
pub(crate) fn validate_regular_file_in_dir(
    dir: &Path,
    path: &Path,
    expected_name: &str,
    context: &'static str,
) -> Result<Option<fs::Metadata>, StoreError> {
    if !is_safe_single_name(expected_name)
        || path.parent() != Some(dir)
        || path.file_name().and_then(|n| n.to_str()) != Some(expected_name)
    {
        return Err(StoreError::UnsafePath { context });
    }
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.file_type().is_file() {
                return Err(StoreError::UnsafePath { context });
            }
            Ok(Some(meta))
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(StoreError::Io(err)),
    }
}

/// Safely remove a regular file after verifying directory, exact name, and non-symlink type.
pub(crate) fn safe_remove_regular_file(
    dir: &Path,
    path: &Path,
    expected_name: &str,
    context: &'static str,
) -> Result<bool, StoreError> {
    if !validate_existing_dir(dir, context)? {
        return Ok(false);
    }
    if validate_regular_file_in_dir(dir, path, expected_name, context)?.is_none() {
        return Ok(false);
    }
    match fs::remove_file(path) {
        Ok(()) => Ok(true),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(StoreError::Io(err)),
    }
}

/// Atomically create a brand-new 0600 regular file (`O_CREAT | O_EXCL`), never following symlinks.
pub(crate) fn create_private_empty_file(path: &Path) -> Result<File, StoreError> {
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    opts.mode(0o600);
    let file = opts.open(path)?;
    #[cfg(unix)]
    file.set_permissions(fs::Permissions::from_mode(0o600))?;
    Ok(file)
}

pub(crate) fn set_file_mode_0600(path: &Path) -> Result<(), StoreError> {
    #[cfg(unix)]
    {
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

fn set_dir_mode_0700(dir: &Path) -> Result<(), StoreError> {
    #[cfg(unix)]
    {
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    }
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}

fn tighten_dir_group_other_bits(dir: &Path, meta: &fs::Metadata) -> Result<(), StoreError> {
    #[cfg(unix)]
    {
        let mode = meta.permissions().mode() & 0o777;
        if (mode & 0o077) != 0 {
            fs::set_permissions(dir, fs::Permissions::from_mode(mode & !0o077))?;
        }
    }
    #[cfg(not(unix))]
    let _ = (dir, meta);
    Ok(())
}

pub(crate) fn fsync_file(path: &Path) -> Result<(), StoreError> {
    let file = File::open(path)?;
    file.sync_all()?;
    Ok(())
}

pub(crate) fn fsync_dir(dir: &Path) -> Result<(), StoreError> {
    #[cfg(unix)]
    {
        let handle = File::open(dir)?;
        handle.sync_all()?;
    }
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}

fn is_safe_single_name(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && !name.contains('/')
        && !name.contains('\\')
        && !name.contains('\0')
}

fn collect_existing_store_files(paths: &SiltbedPaths) -> Result<Vec<&'static str>, StoreError> {
    let root = paths.root();
    let mut existing = Vec::new();
    for name in STORE_FILE_NAMES {
        let p = root.join(name);
        if validate_regular_file_in_dir(root, &p, name, "store_file")?.is_some() {
            existing.push(name);
        }
    }
    Ok(existing)
}

fn create_unique_quarantine_subdir(
    quarantine_root: &Path,
    now_ms: i64,
) -> Result<PathBuf, StoreError> {
    for suffix in 0u32..1000 {
        let name = if suffix == 0 {
            format!("store-{now_ms}")
        } else {
            format!("store-{now_ms}-{suffix}")
        };
        let candidate = quarantine_root.join(&name);
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        builder.mode(0o700);
        match builder.create(&candidate) {
            Ok(()) => {
                set_dir_mode_0700(&candidate)?;
                return Ok(candidate);
            }
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
            Err(err) => return Err(StoreError::Io(err)),
        }
    }
    Err(StoreError::Io(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "quarantine_subdir_exhausted",
    )))
}

fn rollback_quarantine_dir(qdir: &Path, root: &Path) -> Result<(), StoreError> {
    for name in STORE_FILE_NAMES {
        let src = qdir.join(name);
        if validate_regular_file_in_dir(qdir, &src, name, "quarantine_rollback")?.is_some() {
            fs::rename(&src, root.join(name))?;
        }
    }
    let _ = fs::remove_dir(qdir);
    let _ = fsync_dir(root);
    Ok(())
}

fn try_read_existing_epoch(paths: &SiltbedPaths) -> Option<i64> {
    let store_path = paths.store_db();
    let meta = fs::symlink_metadata(&store_path).ok()?;
    if meta.file_type().is_symlink() || !meta.file_type().is_file() || meta.len() == 0 {
        return None;
    }
    if !has_sqlite_magic_header(&store_path).ok()? {
        return None;
    }

    let wal_non_empty = fs::symlink_metadata(paths.store_db_wal())
        .is_ok_and(|m| !m.file_type().is_symlink() && m.file_type().is_file() && m.len() > 0);

    let conn = if wal_non_empty {
        Connection::open_with_flags(
            &store_path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .ok()?
    } else {
        let uri = sqlite_immutable_uri(&store_path).ok()?;
        Connection::open_with_flags(
            &uri,
            OpenFlags::SQLITE_OPEN_READ_ONLY
                | OpenFlags::SQLITE_OPEN_URI
                | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .ok()?
    };
    let _ = conn.pragma_update(None, "busy_timeout", DEFAULT_BUSY_TIMEOUT_MS);
    conn.query_row(
        "SELECT value FROM meta WHERE key = 'store_epoch'",
        [],
        |row| row.get::<_, i64>(0),
    )
    .ok()
}

/// Change a copy of the store that nothing else has open yet.
fn edit_staged_store(
    tmp_path: &Path,
    edit: impl FnOnce(&Transaction<'_>) -> Result<(), StoreError>,
) -> Result<(), StoreError> {
    let mut conn = Connection::open_with_flags(
        tmp_path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(map_sqlite_err)?;
    // A failed copy is thrown away as a whole, so no journal file has to be left next to it.
    for (pragma, value) in [
        ("journal_mode", "MEMORY"),
        ("foreign_keys", "ON"),
        ("secure_delete", "ON"),
        ("temp_store", "MEMORY"),
    ] {
        conn.pragma_update_and_check(None, pragma, value, |_| Ok(()))
            .or_else(|err| match err {
                rusqlite::Error::QueryReturnedNoRows => Ok(()),
                other => Err(other),
            })
            .map_err(map_sqlite_err)?;
    }

    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(map_sqlite_err)?;
    edit(&tx)?;
    tx.commit().map_err(map_sqlite_err)?;

    let qc: String = conn
        .query_row("PRAGMA quick_check(1)", [], |row| row.get(0))
        .map_err(map_sqlite_err)?;
    if !qc.eq_ignore_ascii_case("ok") {
        return Err(StoreError::StoreCorrupt {
            reason: "quick_check_failed",
        });
    }
    Ok(())
}

fn same_file_identity(a: &Path, b: &Path) -> Result<bool, StoreError> {
    let meta_a = fs::symlink_metadata(a)?;
    let meta_b = match fs::symlink_metadata(b) {
        Ok(m) => m,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(StoreError::Io(err)),
    };
    #[cfg(unix)]
    {
        Ok(meta_a.dev() == meta_b.dev() && meta_a.ino() == meta_b.ino())
    }
    #[cfg(not(unix))]
    {
        let _ = (meta_a, meta_b);
        Ok(a == b)
    }
}
