//! Truth-store backup, rotation, corruption quarantine, and recovery (§3.11).

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read};
use std::path::{Path, PathBuf};

#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};

use rusqlite::{Connection, ErrorCode, OpenFlags, Transaction, TransactionBehavior, params};
pub use siltbed_core::api::backup::{
    BackupInfo, BackupOutcome, RestoreReport, RotateBackupsReport,
};
use siltbed_core::api::human::{AccessPolicy, SourceSetting};
use siltbed_core::paths::SiltbedPaths;
use uuid::Uuid;

use crate::maintenance::{delete_purge_cleanup_pending, read_purge_cleanup_pending};
use crate::purge::check_purged_content;
use crate::truth::{
    TOMBSTONE_HMAC_KEY_BYTES, TruthStore, integrity_check_conn, map_sqlite_err, open_connection,
    open_immutable, open_probe,
};
use crate::{STORE_SCHEMA_VERSION, StoreError, assert_sqlite_version};

/// Default number of backups retained by [`rotate_backups`] (§3.11).
pub const DEFAULT_BACKUP_KEEP: usize = 7;

/// Largest 13-digit non-negative millisecond timestamp accepted for backup filenames.
pub const MAX_BACKUP_TIMESTAMP_MS: i64 = 9_999_999_999_999;

/// Standard 16-byte SQLite 3 database header prefix.
const SQLITE_HEADER_MAGIC: &[u8; 16] = b"SQLite format 3\0";

/// Minimum length of a valid SQLite 3 header (page 1 header is 100 bytes).
const SQLITE_HEADER_MIN_LEN: u64 = 100;

pub(crate) const STORE_DB_NAME: &str = "store.db";
pub(crate) const STORE_SIDECAR_NAMES: [&str; 3] =
    ["store.db-wal", "store.db-shm", "store.db-journal"];
pub(crate) const STORE_FILE_NAMES: [&str; 4] = [
    STORE_DB_NAME,
    "store.db-wal",
    "store.db-shm",
    "store.db-journal",
];
pub(crate) const INDEX_DB_NAME: &str = "index.db";
pub(crate) const INDEX_FILE_NAMES: [&str; 4] = [
    INDEX_DB_NAME,
    "index.db-wal",
    "index.db-shm",
    "index.db-journal",
];

const RESTORE_TEMP_PREFIX: &str = ".store-restore-";
const TEMP_SUFFIX: &str = ".db.tmp";
/// What SQLite may put next to a database, for example if someone opens a backup by hand.
const SIDECAR_SUFFIXES: [&str; 3] = ["-wal", "-shm", "-journal"];

/// Result of removing backups other than the freshly created one during purge cleanup.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct RemoveBackupsResult {
    pub deleted: Vec<String>,
    /// Files that are still there, and directories that may hold more of them.
    pub failed: Vec<String>,
}

/// Recorded filesystem operations for crash-injection and `fsync`-order tests.
#[cfg(test)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum FsOp {
    FsyncFile(PathBuf),
    FsyncDir(PathBuf),
    CreateDir(PathBuf),
    CreateFile(PathBuf),
    HardLink { from: PathBuf, to: PathBuf },
    Rename { from: PathBuf, to: PathBuf },
    RemoveFile(PathBuf),
    RemoveDir(PathBuf),
}

#[cfg(test)]
#[derive(Default)]
struct FsHookState {
    record: Option<Vec<FsOp>>,
    crash_before: Option<usize>,
    has_crashed: bool,
    fail_hard_link: bool,
}

#[cfg(test)]
thread_local! {
    static FS_HOOK: std::cell::RefCell<FsHookState> = std::cell::RefCell::new(FsHookState::default());
}

#[cfg(test)]
pub(crate) fn start_fs_recording() {
    FS_HOOK.with(|hook| {
        hook.borrow_mut().record = Some(Vec::new());
    });
}

#[cfg(test)]
pub(crate) fn take_fs_recording() -> Vec<FsOp> {
    FS_HOOK.with(|hook| hook.borrow_mut().record.take().unwrap_or_default())
}

#[cfg(test)]
pub(crate) fn set_fs_crash_before(ops_before_crash: Option<usize>) {
    FS_HOOK.with(|hook| {
        let mut state = hook.borrow_mut();
        state.crash_before = ops_before_crash;
        state.has_crashed = false;
    });
}

#[cfg(test)]
pub(crate) fn set_fail_hard_link(fail: bool) {
    FS_HOOK.with(|hook| {
        hook.borrow_mut().fail_hard_link = fail;
    });
}

#[cfg(test)]
fn trace_fs_op(op: FsOp) {
    FS_HOOK.with(|hook| {
        let mut state = hook.borrow_mut();
        if let Some(left) = state.crash_before {
            state.has_crashed = left == 0;
            assert!(left > 0, "injected_fs_crash");
            state.crash_before = Some(left - 1);
        }
        if let Some(ref mut log) = state.record {
            log.push(op);
        }
    });
}

fn op_fsync_file(path: &Path) -> Result<(), StoreError> {
    #[cfg(test)]
    trace_fs_op(FsOp::FsyncFile(path.to_path_buf()));
    fsync_file(path)
}

pub(crate) fn op_fsync_dir(dir: &Path) -> Result<(), StoreError> {
    #[cfg(test)]
    trace_fs_op(FsOp::FsyncDir(dir.to_path_buf()));
    fsync_dir(dir)
}

fn op_create_private_dir(dir: &Path) -> io::Result<()> {
    #[cfg(test)]
    trace_fs_op(FsOp::CreateDir(dir.to_path_buf()));
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    builder.mode(0o700);
    builder.create(dir)?;
    #[cfg(unix)]
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    Ok(())
}

fn op_hard_link(from: &Path, to: &Path) -> io::Result<()> {
    #[cfg(test)]
    {
        trace_fs_op(FsOp::HardLink {
            from: from.to_path_buf(),
            to: to.to_path_buf(),
        });
        if FS_HOOK.with(|h| h.borrow().fail_hard_link) {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "injected_hard_link_unsupported",
            ));
        }
    }
    fs::hard_link(from, to)
}

fn op_rename(from: &Path, to: &Path) -> io::Result<()> {
    #[cfg(test)]
    trace_fs_op(FsOp::Rename {
        from: from.to_path_buf(),
        to: to.to_path_buf(),
    });
    fs::rename(from, to)
}

pub(crate) fn op_remove_file(path: &Path) -> io::Result<()> {
    #[cfg(test)]
    trace_fs_op(FsOp::RemoveFile(path.to_path_buf()));
    fs::remove_file(path)
}

fn op_remove_dir(path: &Path) -> io::Result<()> {
    #[cfg(test)]
    trace_fs_op(FsOp::RemoveDir(path.to_path_buf()));
    fs::remove_dir(path)
}

struct RestoreInputs {
    verified: VerifiedStoreMeta,
    previous_epoch: Option<i64>,
    new_epoch: i64,
    merged_policy: AccessPolicy,
    new_consent_revision: i64,
    new_reflect_consent_revision: i64,
    merged_sources: Vec<SourceSetting>,
}

struct ExistingStoreProbe {
    epoch: Option<i64>,
    policy: AccessPolicy,
    consent_revision: i64,
    reflect_consent_revision: i64,
    sources: Vec<SourceSetting>,
}

/// Metadata extracted from a verified database or backup file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct VerifiedStoreMeta {
    pub schema_version: u32,
    pub store_id: String,
    pub store_epoch: i64,
    pub access_policy: AccessPolicy,
    pub consent_revision: i64,
    pub reflect_consent_revision: i64,
    pub source_settings: Vec<SourceSetting>,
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
        // A process that is gone cleans nothing up.
        #[cfg(test)]
        if FS_HOOK.with(|hook| hook.borrow().has_crashed) {
            return;
        }
        if self.armed {
            let _ = safe_remove_regular_file(
                &self.dir,
                &self.path,
                &self.file_name,
                "temp_file_cleanup",
            );
            for suffix in SIDECAR_SUFFIXES {
                let sidecar_name = format!("{}{suffix}", self.file_name);
                let _ = safe_remove_regular_file(
                    &self.dir,
                    &self.dir.join(&sidecar_name),
                    &sidecar_name,
                    "temp_file_cleanup",
                );
            }
        }
    }
}

/// Create a verified, compacted snapshot backup of `truth` at
/// `<root>/backups/store-<now_ms 13 digits>.db` (§3.11), or at the next free millisecond.
///
/// If a hard delete still has to be cleaned up after, the backup says so too.
pub fn create_backup(
    truth: &TruthStore,
    paths: &SiltbedPaths,
    now_ms: i64,
) -> Result<BackupOutcome, StoreError> {
    create_backup_inner(
        truth,
        paths,
        now_ms,
        #[cfg(test)]
        None,
    )
}

/// Tell `backup` that the cleanup is over, now that all older backups are gone. If it still said
/// that one is pending, restoring it one day would make the daemon delete every other backup.
pub(crate) fn clear_pending_in_backup(
    paths: &SiltbedPaths,
    backup: &BackupInfo,
) -> Result<(), StoreError> {
    let dir = paths.backups_dir();
    let tmp_name = format_backup_temp_filename(backup.timestamp_ms)?;
    let tmp_path = dir.join(&tmp_name);
    let mut guard = TempFileGuard::new(dir.clone(), tmp_path.clone(), tmp_name);
    copy_and_edit(&backup.path, &tmp_path, delete_purge_cleanup_pending)?;
    verify_backup_file(&tmp_path, None, None)?;
    fs::rename(&tmp_path, &backup.path)?;
    guard.disarm();
    op_fsync_dir(&dir)
}

#[cfg(test)]
pub(crate) fn create_backup_with_fault(
    truth: &TruthStore,
    paths: &SiltbedPaths,
    now_ms: i64,
    fault: Option<BackupFault>,
) -> Result<BackupOutcome, StoreError> {
    create_backup_inner(truth, paths, now_ms, fault)
}

fn create_backup_inner(
    truth: &TruthStore,
    paths: &SiltbedPaths,
    now_ms: i64,
    #[cfg(test)] fault: Option<BackupFault>,
) -> Result<BackupOutcome, StoreError> {
    format_backup_filename(now_ms)?;

    match truth.integrity_check() {
        Ok(true) => {}
        Ok(false) | Err(StoreError::StoreCorrupt { .. }) => {
            return Ok(BackupOutcome::SourceCorrupt);
        }
        Err(err) => return Err(err),
    }
    match check_purged_content(truth.connection()) {
        Ok(()) => {}
        Err(StoreError::StoreCorrupt { .. }) => {
            return Ok(BackupOutcome::SourceCorrupt);
        }
        Err(err) => return Err(err),
    }

    let expected_version = truth.schema_version()?;
    let expected_store_id = truth.store_id()?;

    let _ = ensure_private_dir(paths.root(), "root_dir")?;
    let backups_dir = paths.backups_dir();
    let _ = ensure_private_dir(&backups_dir, "backups_dir")?;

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

    let timestamp_ms = first_free_timestamp(&backups_dir, now_ms)?;
    let final_name = format_backup_filename(timestamp_ms)?;
    let final_path = backups_dir.join(&final_name);

    #[cfg(test)]
    if fault == Some(BackupFault::FailBeforeRename) {
        return Err(StoreError::Io(io::Error::other("injected_rename_failure")));
    }

    fs::rename(&tmp_path, &final_path)?;
    guard.disarm();
    op_fsync_dir(&backups_dir)?;

    let meta =
        validate_regular_file_in_dir(&backups_dir, &final_path, &final_name, "backup_target")?
            .ok_or(StoreError::UnsafePath {
                context: "backup_target",
            })?;

    Ok(BackupOutcome::Created(BackupInfo {
        path: final_path,
        file_name: final_name,
        timestamp_ms,
        size_bytes: meta.len(),
    }))
}

/// The first timestamp from `now_ms` on under which nothing is stored yet. A new backup next to
/// the WAL of an older one could not be restored.
fn first_free_timestamp(backups_dir: &Path, now_ms: i64) -> Result<i64, StoreError> {
    let mut timestamp_ms = now_ms;
    loop {
        let name = format_backup_filename(timestamp_ms)?;
        let mut is_free = true;
        for suffix in [""].into_iter().chain(SIDECAR_SUFFIXES) {
            match fs::symlink_metadata(backups_dir.join(format!("{name}{suffix}"))) {
                Ok(_) => is_free = false,
                Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                Err(err) => return Err(StoreError::Io(err)),
            }
        }
        if is_free {
            return Ok(timestamp_ms);
        }
        timestamp_ms = timestamp_ms
            .checked_add(1)
            .ok_or(StoreError::InvalidTimestamp {
                context: "backup_timestamp",
            })?;
    }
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

/// Retain the newest `keep` strictly-named regular backups and delete older ones, with the files
/// that SQLite may have put next to them (§3.11).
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
            continue;
        }
        // Delete sidecars before the main file so a crash mid-rotation never orphans a sidecar
        // without its main database file (§3.11).
        for suffix in SIDECAR_SUFFIXES.into_iter().chain([""]) {
            let name = format!("{}{suffix}", info.file_name);
            let path = backups_dir.join(&name);
            if safe_remove_regular_file(&backups_dir, &path, &name, "rotate_backup_delete")? {
                deleted.push(name);
            }
        }
    }

    deleted.extend(cleanup_orphaned_backup_sidecars(paths)?);

    if validate_existing_dir(&backups_dir, "backups_dir")? {
        op_fsync_dir(&backups_dir)?;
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
    if now_ms < 0 {
        return Err(StoreError::InvalidTimestamp {
            context: "restore_timestamp",
        });
    }
    let root = paths.root();
    let finished_quarantine = if validate_existing_dir(root, "root_dir")? {
        // Reconcile before looking at `backup`, which may be inside a quarantine directory.
        let finished = reconcile_quarantine(paths)?;
        if !collect_existing_store_files(paths)?.is_empty()
            && validate_existing_dir(&paths.quarantine_dir(), "quarantine_dir")?
        {
            check_dir_manageable(&paths.quarantine_dir(), "quarantine_dir")?;
        }
        finished
    } else {
        None
    };
    let inputs = validate_restore_inputs_and_epoch(paths, backup, now_ms)?;

    let _ = ensure_private_dir(root, "root_dir")?;

    // Stage the backup into a 0600 temp file in root, upgrade to current schema version,
    // bump store_epoch, enforce the stricter access policy, void remote embedding consent,
    // and merge source_settings before moving the existing store aside, so staging errors leave
    // the old store untouched (§3.5, §3.11, §4.7, §8.2).
    let tmp_name = format!(
        "{RESTORE_TEMP_PREFIX}{}{TEMP_SUFFIX}",
        Uuid::now_v7().simple()
    );
    let tmp_path = root.join(&tmp_name);
    let mut guard = TempFileGuard::new(root.to_path_buf(), tmp_path.clone(), tmp_name);
    let purge_cleanup_pending = stage_backup_with_epoch(
        backup,
        &tmp_path,
        inputs.new_epoch,
        inputs.merged_policy,
        inputs.new_consent_revision,
        inputs.new_reflect_consent_revision,
        &inputs.merged_sources,
    )?;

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
    let (quarantined_dir, quarantined_by_this_call) = if existing_store_files.is_empty() {
        (finished_quarantine, false)
    } else {
        (Some(quarantine_store_files(paths, now_ms)?), true)
    };

    #[cfg(test)]
    if fault == Some(RestoreFault::CrashAfterQuarantine) {
        return Err(StoreError::Io(io::Error::other("injected_crash")));
    }

    // The old WAL may have been removed by an earlier call that was cut off before this was on the
    // disk. After a power failure it must not come back next to the new store.
    op_fsync_dir(root)?;
    let rename = || {
        #[cfg(test)]
        if fault == Some(RestoreFault::Rename) {
            return Err(io::Error::other("injected_rename_failure"));
        }
        op_rename(&tmp_path, &paths.store_db())
    };
    if let Err(rename_err) = rename() {
        if quarantined_by_this_call && let Some(ref qdir) = quarantined_dir {
            let _ = rollback_quarantine_dir(qdir, root, &paths.quarantine_dir());
        }
        return Err(StoreError::Io(rename_err));
    }
    guard.disarm();
    op_fsync_dir(root)?;

    let disabled_sources = inputs
        .merged_sources
        .into_iter()
        .filter(|s| !s.enabled)
        .map(|s| s.provider)
        .collect();

    Ok(RestoreReport {
        restored_from: backup.to_path_buf(),
        quarantined_dir,
        store_id: inputs.verified.store_id,
        previous_epoch: inputs.previous_epoch,
        backup_epoch: inputs.verified.store_epoch,
        new_epoch: inputs.new_epoch,
        index_files_removed,
        purge_cleanup_pending,
        disabled_sources,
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
        op_fsync_dir(root)?;
    }
    Ok(removed)
}

fn validate_restore_inputs_and_epoch(
    paths: &SiltbedPaths,
    backup: &Path,
    now_ms: i64,
) -> Result<RestoreInputs, StoreError> {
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

    // Only the main file is copied. A WAL next to it may hold committed rows, as with a
    // quarantined store, and a journal what a transaction that never ended has overwritten.
    for (suffix, reason) in [
        ("-wal", "backup_has_wal"),
        ("-journal", "backup_has_journal"),
    ] {
        let mut path = backup.as_os_str().to_os_string();
        path.push(suffix);
        match fs::symlink_metadata(PathBuf::from(path)) {
            Ok(meta) if meta.len() > 0 => return Err(StoreError::StoreCorrupt { reason }),
            Ok(_) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(StoreError::Io(err)),
        }
    }

    let root = paths.root();
    let root_exists = validate_existing_dir(root, "root_dir")?;
    if root_exists && same_file_identity(backup, &paths.store_db())? {
        return Err(StoreError::UnsafePath {
            context: "restore_backup_same_as_store",
        });
    }
    // The main file of a store looks sound even without its WAL, but then has everything back that
    // only the WAL deletes. The WAL of a file that is linked elsewhere may be there, and an
    // unfinished quarantine may have it already or no longer.
    if fs::canonicalize(backup)?
        .parent()
        .is_some_and(is_unfinished_quarantine)
    {
        return Err(StoreError::StoreCorrupt {
            reason: "backup_in_unfinished_quarantine",
        });
    }
    #[cfg(unix)]
    if backup_meta.nlink() > 1 {
        return Err(StoreError::StoreCorrupt {
            reason: "backup_has_other_links",
        });
    }

    // Validate the backup completely before touching any existing store files.
    let verified = verify_backup_file(backup, None, None)?;

    let current = if root_exists {
        try_read_existing_epoch_and_policy(paths)?
    } else {
        ExistingStoreProbe {
            epoch: None,
            policy: AccessPolicy::strictest_unknown(),
            consent_revision: 0,
            reflect_consent_revision: 0,
            sources: crate::truth::all_disabled_source_settings(),
        }
    };

    let base_epoch = current
        .epoch
        .map_or(verified.store_epoch, |old| old.max(verified.store_epoch));
    let new_epoch = base_epoch.checked_add(1).ok_or(StoreError::CorruptData {
        context: "meta.store_epoch",
    })?;
    let merged_policy = verified
        .access_policy
        .strictest_merge(current.policy, now_ms);
    let new_consent_revision = verified
        .consent_revision
        .max(current.consent_revision)
        .checked_add(1)
        .ok_or(StoreError::CorruptData {
            context: "embedding_consent.revision",
        })?;
    let new_reflect_consent_revision = verified
        .reflect_consent_revision
        .max(current.reflect_consent_revision)
        .checked_add(1)
        .ok_or(StoreError::CorruptData {
            context: "reflect_consent.revision",
        })?;
    // Source settings restore merge (§8.2): disabled if either side disabled; directory from current.
    let merged_sources = verified
        .source_settings
        .iter()
        .zip(&current.sources)
        .map(|(bak, cur)| SourceSetting {
            provider: bak.provider.clone(),
            enabled: bak.enabled && cur.enabled,
            root_dir: cur.root_dir.clone(),
            updated_at: now_ms,
        })
        .collect();

    Ok(RestoreInputs {
        verified,
        previous_epoch: current.epoch,
        new_epoch,
        merged_policy,
        new_consent_revision,
        new_reflect_consent_revision,
        merged_sources,
    })
}

/// Upgrade the staged backup copy to [`STORE_SCHEMA_VERSION`], bump `store_epoch`, persist the
/// stricter merged `access_policy`, void remote `embedding_consent` and `reflect_consent` with
/// bumped revisions, apply merged `source_settings`, and return any `purge_cleanup_pending`
/// timestamp (§3.5, §3.11, §4.7, §8.2, `REFLECT_PLAN` §10.1).
fn stage_backup_with_epoch(
    backup: &Path,
    tmp_path: &Path,
    new_epoch: i64,
    merged_policy: AccessPolicy,
    new_consent_revision: i64,
    new_reflect_consent_revision: i64,
    merged_sources: &[SourceSetting],
) -> Result<Option<i64>, StoreError> {
    copy_and_edit(backup, tmp_path, |tx| {
        let tx_version: u32 = tx
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .map_err(map_sqlite_err)?;
        if tx_version > STORE_SCHEMA_VERSION {
            return Err(StoreError::UnsupportedSchemaVersion { found: tx_version });
        }
        if tx_version == 0 {
            return Err(StoreError::StoreCorrupt {
                reason: "schema_version_zero",
            });
        }
        if tx_version < STORE_SCHEMA_VERSION {
            crate::truth::apply_migrations_from(tx, tx_version)?;
            tx.pragma_update(None, "user_version", STORE_SCHEMA_VERSION)
                .map_err(map_sqlite_err)?;
        }
        let updated = tx
            .execute(
                "UPDATE meta SET value = ?1 WHERE key = 'store_epoch'",
                params![new_epoch],
            )
            .map_err(map_sqlite_err)?;
        if updated != 1 {
            return Err(StoreError::StoreCorrupt {
                reason: "missing_or_corrupt_meta",
            });
        }
        crate::truth::write_access_policy_in_tx(tx, merged_policy)?;
        crate::egress::write_voided_embedding_consent_in_tx(tx, new_consent_revision)?;
        crate::reflect::write_voided_reflect_consent_in_tx(tx, new_reflect_consent_revision)?;
        crate::truth::replace_source_settings_in_tx(tx, merged_sources)?;
        read_purge_cleanup_pending(tx)
    })
}

/// Move `store.db`, `store.db-wal`, `store.db-shm`, and `store.db-journal` as an inseparable group
/// into `<root>/quarantine/store-<now_ms>/` via hard links with 0700 directory permissions (§3.11).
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

    let finished = reconcile_quarantine(paths)?;
    let to_move = collect_existing_store_files(paths)?;
    if to_move.is_empty() {
        return finished.ok_or(StoreError::StoreMissing);
    }

    let quarantine_root = paths.quarantine_dir();
    if validate_existing_dir(&quarantine_root, "quarantine_dir")? {
        check_dir_manageable(&quarantine_root, "quarantine_dir")?;
    }

    // Step 1: fsync every existing file, create quarantine/ (syncing root on first creation)
    // and a temporary directory `.store-<now_ms>-<uuid>`, link all files in, and fsync it.
    for &name in &to_move {
        op_fsync_file(&root.join(name))?;
    }

    let created_quarantine_root = ensure_private_dir(&quarantine_root, "quarantine_dir")?;
    let temp_dir = create_quarantine_temp_dir(&quarantine_root, now_ms)?;

    let target_dir = match (|| -> Result<PathBuf, StoreError> {
        for &name in &to_move {
            op_hard_link(&root.join(name), &temp_dir.join(name))?;
        }
        op_fsync_dir(&temp_dir)?;

        // Step 2: rename temp dir into its final unique name, then fsync quarantine/ and root.
        let target_dir = rename_to_unique_quarantine_dir(&quarantine_root, &temp_dir, now_ms)?;
        op_fsync_dir(&quarantine_root)?;
        op_fsync_dir(root)?;
        Ok(target_dir)
    })() {
        Ok(dir) => dir,
        Err(err) => {
            // Nothing in root was removed yet; roll back only the temporary links/dirs we made.
            let _ = undo_quarantine_dir(&temp_dir, root, &quarantine_root);
            if created_quarantine_root {
                let _ = fs::remove_dir(&quarantine_root);
            }
            return Err(err);
        }
    };

    // Step 3: unlink store.db first and fsync root so root never exposes store.db without its WAL,
    // then unlink -wal / -shm and fsync root.
    if to_move.contains(&STORE_DB_NAME) {
        op_remove_file(&root.join(STORE_DB_NAME))?;
        op_fsync_dir(root)?;
    }
    let mut removed_sidecar = false;
    for &name in &STORE_SIDECAR_NAMES {
        if to_move.contains(&name) {
            op_remove_file(&root.join(name))?;
            removed_sidecar = true;
        }
    }
    if removed_sidecar {
        op_fsync_dir(root)?;
    }

    Ok(target_dir)
}

/// Reconcile any interrupted hard-link quarantine, undo, or rollback (§3.11).
///
/// Called at the start of `open_or_init`, `init_new`, `quarantine`, and `restore_backup`.
/// Always finishes any `.undo-...` directory regardless of `store.db`'s link count (checking
/// `quarantine/` if it exists, propagating read errors without side effects). When `store.db` has
/// link count 1 and no `.undo-...` directories exist, finished quarantine subdirectories are not
/// inspected.
pub(crate) fn reconcile_quarantine(paths: &SiltbedPaths) -> Result<Option<PathBuf>, StoreError> {
    let root_store_meta = match fs::symlink_metadata(paths.store_db()) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.file_type().is_file() {
                return Err(StoreError::UnsafePath {
                    context: "store_db",
                });
            }
            Some(meta)
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => None,
        Err(err) => return Err(StoreError::Io(err)),
    };

    match root_store_meta {
        Some(store_meta) => {
            reconcile_quarantine_with_root_store(paths, &store_meta)?;
            Ok(None)
        }
        None => reconcile_quarantine_without_root_store(paths),
    }
}

fn reconcile_quarantine_with_root_store(
    paths: &SiltbedPaths,
    store_meta: &fs::Metadata,
) -> Result<(), StoreError> {
    let root = paths.root();
    let quarantine_dir = paths.quarantine_dir();
    if !validate_existing_dir(&quarantine_dir, "quarantine_dir")? {
        return Ok(());
    }
    let own_dirs = list_own_quarantine_dirs(&quarantine_dir)?;
    #[cfg(unix)]
    let has_extra_links = store_meta.nlink() > 1;
    #[cfg(not(unix))]
    let has_extra_links = true;

    // Inspect all candidates before modifying anything so a permission error on any
    // subdirectory aborts cleanly with zero side effects.
    let mut to_undo: Vec<PathBuf> = Vec::new();
    let mut links_root_file = false;
    for qdir in own_dirs {
        let is_undo = undo_quarantine_original_name(&qdir).is_some();
        if !is_undo && !has_extra_links {
            continue;
        }
        let links_main = match fs::symlink_metadata(qdir.join(STORE_DB_NAME)) {
            Ok(qmeta) => {
                !qmeta.file_type().is_symlink()
                    && qmeta.file_type().is_file()
                    && same_file_meta(store_meta, &qmeta)
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => false,
            Err(err) => return Err(StoreError::Io(err)),
        };
        if links_main || is_undo {
            if links_main || dir_links_any_store_file(&qdir, root)? {
                links_root_file = true;
            }
            to_undo.push(qdir);
        }
    }
    if !to_undo.is_empty() {
        check_dir_manageable(&quarantine_dir, "quarantine_dir")?;
        for qdir in &to_undo {
            check_dir_manageable(qdir, "quarantine_subdir")?;
        }
    }
    if links_root_file {
        // A rollback may just have put `store.db` back. If that never reached the disk, its
        // link in quarantine/ would be the only one.
        op_fsync_dir(root)?;
    }
    for qdir in to_undo {
        undo_quarantine_dir(&qdir, root, &quarantine_dir)?;
    }
    Ok(())
}

fn reconcile_quarantine_without_root_store(
    paths: &SiltbedPaths,
) -> Result<Option<PathBuf>, StoreError> {
    let root = paths.root();
    let quarantine_dir = paths.quarantine_dir();
    let mut root_sidecars: Vec<(&'static str, fs::Metadata)> = Vec::new();
    for name in STORE_SIDECAR_NAMES {
        if let Some(meta) =
            validate_regular_file_in_dir(root, &root.join(name), name, "store_file")?
        {
            root_sidecars.push((name, meta));
        }
    }
    if !validate_existing_dir(&quarantine_dir, "quarantine_dir")? {
        return Ok(None);
    }

    // Inspect every quarantine subdirectory before modifying anything so a permission error on
    // any subdirectory aborts cleanly with zero side effects.
    let mut final_matches: Vec<(PathBuf, Vec<&'static str>)> = Vec::new();
    let mut temp_matches: Vec<PathBuf> = Vec::new();
    for qdir in list_own_quarantine_dirs(&quarantine_dir)? {
        if undo_quarantine_original_name(&qdir).is_some() {
            // Without a root `store.db`, leave an `.undo-...` dir containing `store.db` untouched
            // because it may be the only copy left; finish any `.undo-...` dir without `store.db`.
            match fs::symlink_metadata(qdir.join(STORE_DB_NAME)) {
                Ok(_) => continue,
                Err(err) if err.kind() == io::ErrorKind::NotFound => {
                    temp_matches.push(qdir);
                    continue;
                }
                Err(err) => return Err(StoreError::Io(err)),
            }
        }

        if root_sidecars.is_empty() {
            continue;
        }
        let mut matched_names = Vec::new();
        for &(name, ref rmeta) in &root_sidecars {
            match fs::symlink_metadata(qdir.join(name)) {
                Ok(qmeta) => {
                    if !qmeta.file_type().is_symlink()
                        && qmeta.file_type().is_file()
                        && same_file_meta(rmeta, &qmeta)
                    {
                        matched_names.push(name);
                    }
                }
                Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                Err(err) => return Err(StoreError::Io(err)),
            }
        }
        if matched_names.is_empty() {
            continue;
        }
        if is_unfinished_quarantine(&qdir) {
            // Otherwise that is the only `store.db` left, and must keep its WAL.
            match fs::symlink_metadata(qdir.join(STORE_DB_NAME)) {
                Ok(_) => {}
                Err(err) if err.kind() == io::ErrorKind::NotFound => {
                    temp_matches.push(qdir);
                }
                Err(err) => return Err(StoreError::Io(err)),
            }
        } else {
            final_matches.push((qdir, matched_names));
        }
    }

    if !temp_matches.is_empty() || !final_matches.is_empty() {
        check_dir_manageable(&quarantine_dir, "quarantine_dir")?;
        for temp_dir in &temp_matches {
            check_dir_manageable(temp_dir, "quarantine_subdir")?;
        }
        for (qdir, _) in &final_matches {
            check_dir_manageable(qdir, "quarantine_subdir")?;
        }
    }

    for temp_dir in temp_matches {
        undo_quarantine_dir(&temp_dir, root, &quarantine_dir)?;
    }

    if final_matches.is_empty() {
        return Ok(None);
    }

    // That `store.db` is gone may not be on the disk yet. If it came back without its WAL, what the
    // WAL deletes would be back as well.
    op_fsync_dir(root)?;
    for name in final_matches.iter().flat_map(|(_, names)| names) {
        match op_remove_file(&root.join(name)) {
            Err(err) if err.kind() != io::ErrorKind::NotFound => return Err(StoreError::Io(err)),
            _ => {}
        }
    }
    op_fsync_dir(root)?;
    Ok(final_matches.into_iter().next().map(|(qdir, _)| qdir))
}

fn dir_links_any_store_file(qdir: &Path, root: &Path) -> Result<bool, StoreError> {
    for name in STORE_FILE_NAMES {
        if same_file_identity(&qdir.join(name), &root.join(name))? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Verify before any mutation that `dir` is a real directory whose entries can be listed to
/// completion and (on Unix) whose owner bits include full `0700` (`rwx`).
fn check_dir_manageable(dir: &Path, context: &'static str) -> Result<(), StoreError> {
    let meta = fs::symlink_metadata(dir)?;
    if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
        return Err(StoreError::UnsafePath { context });
    }
    #[cfg(unix)]
    if (meta.permissions().mode() & 0o700) != 0o700 {
        return Err(StoreError::Io(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "quarantine_dir_permissions_incomplete",
        )));
    }
    for entry in fs::read_dir(dir)? {
        let _ = entry?;
    }
    Ok(())
}

fn create_quarantine_temp_dir(quarantine_root: &Path, now_ms: i64) -> Result<PathBuf, StoreError> {
    let temp_dir = quarantine_root.join(unfinished_quarantine_dirname(&now_ms.to_string()));
    op_create_private_dir(&temp_dir)?;
    Ok(temp_dir)
}

fn unfinished_quarantine_dirname(timestamp: &str) -> String {
    format!(".store-{timestamp}-{}", Uuid::now_v7().simple())
}

fn undo_quarantine_dirname(original_name: &str) -> String {
    format!(".undo-{}-{original_name}", Uuid::now_v7().simple())
}

fn is_new_quarantine_temp_name(name: &str) -> bool {
    name.strip_prefix(".store-")
        .and_then(|rest| rest.split_once('-'))
        .is_some_and(|(timestamp, id)| is_all_digits(timestamp) && is_simple_uuid(id))
}

/// Extract `<orig>` from `.undo-<32-hex-uuid>-<orig>` when `<orig>` is a valid finished
/// quarantine directory name (`store-<digits>[-<digits>]`).
fn undo_quarantine_original_name(dir: &Path) -> Option<&str> {
    let name = dir.file_name()?.to_str()?;
    let rest = name.strip_prefix(".undo-")?;
    let (id, original) = rest.split_once('-')?;
    (is_simple_uuid(id) && parse_finished_quarantine(original).is_some()).then_some(original)
}

/// Whether `dir` is named like a quarantine directory that is still being filled (`.store-...`)
/// or taken apart (`.undo-...`).
fn is_unfinished_quarantine(dir: &Path) -> bool {
    let Some(name) = dir.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    is_new_quarantine_temp_name(name) || undo_quarantine_original_name(dir).is_some()
}

/// Parse a finished quarantine directory name: `store-<digits>` or `store-<digits>-<digits>`.
fn parse_finished_quarantine(name: &str) -> Option<(&str, Option<&str>)> {
    let rest = name.strip_prefix("store-")?;
    match rest.split_once('-') {
        Some((timestamp, suffix)) => {
            (is_all_digits(timestamp) && is_all_digits(suffix)).then_some((timestamp, Some(suffix)))
        }
        None => is_all_digits(rest).then_some((rest, None)),
    }
}

fn finished_quarantine_name(dir: &Path) -> Option<&str> {
    let name = dir.file_name()?.to_str()?;
    parse_finished_quarantine(name).map(|_| name)
}

fn is_all_digits(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit())
}

fn try_rename_dir_no_replace(from: &Path, to: &Path) -> Result<bool, StoreError> {
    match fs::symlink_metadata(to) {
        Ok(_) => return Ok(false),
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(StoreError::Io(err)),
    }
    match op_rename(from, to) {
        Ok(()) => Ok(true),
        Err(err)
            if matches!(
                err.kind(),
                io::ErrorKind::AlreadyExists
                    | io::ErrorKind::DirectoryNotEmpty
                    | io::ErrorKind::IsADirectory
                    | io::ErrorKind::NotADirectory
            ) =>
        {
            Ok(false)
        }
        Err(err) => Err(StoreError::Io(err)),
    }
}

/// Rename `src` inside `quarantine_root` to `preferred_name` if free, or to the next free
/// `store-<ts>-<n>` without overwriting any existing entry.
fn rename_to_free_quarantine_dir(
    quarantine_root: &Path,
    src: &Path,
    preferred_name: &str,
) -> Result<PathBuf, StoreError> {
    let (ts, existing_suffix) =
        parse_finished_quarantine(preferred_name).ok_or(StoreError::UnsafePath {
            context: "quarantine_dir_name",
        })?;
    let preferred = quarantine_root.join(preferred_name);
    if try_rename_dir_no_replace(src, &preferred)? {
        return Ok(preferred);
    }
    let mut suffix = existing_suffix
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(0);
    while let Some(next) = suffix.checked_add(1) {
        suffix = next;
        let candidate = quarantine_root.join(format!("store-{ts}-{suffix}"));
        if try_rename_dir_no_replace(src, &candidate)? {
            return Ok(candidate);
        }
    }
    Err(StoreError::Io(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "quarantine_subdir_exhausted",
    )))
}

fn rename_to_unique_quarantine_dir(
    quarantine_root: &Path,
    temp_dir: &Path,
    now_ms: i64,
) -> Result<PathBuf, StoreError> {
    rename_to_free_quarantine_dir(quarantine_root, temp_dir, &format!("store-{now_ms}"))
}

/// The directories in `quarantine_dir` that have a name only Siltbed gives.
fn list_own_quarantine_dirs(quarantine_dir: &Path) -> Result<Vec<PathBuf>, StoreError> {
    let mut dirs = Vec::new();
    for entry in fs::read_dir(quarantine_dir)? {
        let path = entry?.path();
        if finished_quarantine_name(&path).is_none() && !is_unfinished_quarantine(&path) {
            continue;
        }
        let meta = match fs::symlink_metadata(&path) {
            Ok(meta) => meta,
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            Err(err) => return Err(StoreError::Io(err)),
        };
        if !meta.file_type().is_symlink() && meta.file_type().is_dir() {
            dirs.push(path);
        }
    }
    dirs.sort();
    Ok(dirs)
}

/// Remove only the files in `qdir` that are hard links to the same `(dev, ino)` files in `root`,
/// unlinking sidecars before `store.db` so `root/store.db` stays at `nlink >= 2` while any sidecar
/// link remains. Removes the directory if empty; otherwise restores `.undo-...` back to its
/// original name (or next free `-<n>`) only when `store.db` is no longer present inside it.
fn undo_quarantine_dir(
    finished_or_not: &Path,
    root: &Path,
    quarantine_root: &Path,
) -> Result<(), StoreError> {
    // Move formal quarantine dirs to `.undo-<uuid>-<orig>` so nobody mistakes a partially
    // dismantled directory for a complete store, while preserving the original name across retries.
    let renamed = finished_quarantine_name(finished_or_not)
        .map(|orig| quarantine_root.join(undo_quarantine_dirname(orig)));
    if let Some(renamed) = &renamed {
        op_rename(finished_or_not, renamed)?;
    }
    // Always sync `quarantine/` before unlinking any link, even if this call did not rename:
    // a killed earlier attempt may have renamed without syncing yet.
    op_fsync_dir(quarantine_root)?;
    let qdir = renamed.as_deref().unwrap_or(finished_or_not);

    let mut removed_sidecar = false;
    for &name in &STORE_SIDECAR_NAMES {
        if remove_if_same_file(&qdir.join(name), &root.join(name))? {
            removed_sidecar = true;
        }
    }
    if removed_sidecar {
        op_fsync_dir(qdir)?;
    }
    let removed_main = remove_if_same_file(&qdir.join(STORE_DB_NAME), &root.join(STORE_DB_NAME))?;

    let is_empty = match fs::read_dir(qdir)?.next() {
        None => true,
        Some(entry) => {
            let _ = entry?;
            false
        }
    };
    if is_empty {
        op_remove_dir(qdir)?;
        op_fsync_dir(quarantine_root)?;
        return Ok(());
    }

    let has_store_db = match fs::symlink_metadata(qdir.join(STORE_DB_NAME)) {
        Ok(_) => true,
        Err(err) if err.kind() == io::ErrorKind::NotFound => false,
        Err(err) => return Err(StoreError::Io(err)),
    };

    if let Some(original_name) = undo_quarantine_original_name(qdir)
        && !has_store_db
    {
        // Sync `qdir` unconditionally before restoring a formal name so an earlier unsynced
        // unlink of `store.db` cannot resurrect it under the formal name after power failure.
        op_fsync_dir(qdir)?;
        rename_to_free_quarantine_dir(quarantine_root, qdir, original_name)?;
        op_fsync_dir(quarantine_root)?;
    } else if removed_main {
        op_fsync_dir(qdir)?;
    }
    Ok(())
}

fn remove_if_same_file(target: &Path, reference: &Path) -> Result<bool, StoreError> {
    let target_meta = match fs::symlink_metadata(target) {
        Ok(m) => m,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(StoreError::Io(err)),
    };
    if target_meta.file_type().is_symlink() || !target_meta.file_type().is_file() {
        return Ok(false);
    }
    let ref_meta = match fs::symlink_metadata(reference) {
        Ok(m) => m,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(StoreError::Io(err)),
    };
    if ref_meta.file_type().is_symlink() || !ref_meta.file_type().is_file() {
        return Ok(false);
    }
    if !same_file_meta(&target_meta, &ref_meta) {
        return Ok(false);
    }
    match op_remove_file(target) {
        Ok(()) => Ok(true),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(StoreError::Io(err)),
    }
}

/// Link `qdir`'s store files back into `root` after a failed restore rename: sidecars first with
/// `fsync`, then `store.db` with `fsync`, then remove the quarantine links (§3.11).
fn rollback_quarantine_dir(
    qdir: &Path,
    root: &Path,
    quarantine_root: &Path,
) -> Result<(), StoreError> {
    let mut linked_sidecar = false;
    for name in STORE_SIDECAR_NAMES {
        if validate_regular_file_in_dir(qdir, &qdir.join(name), name, "rollback_sidecar")?.is_some()
        {
            link_if_not_same(&qdir.join(name), &root.join(name))?;
            linked_sidecar = true;
        }
    }
    if linked_sidecar {
        op_fsync_dir(root)?;
    }
    if validate_regular_file_in_dir(
        qdir,
        &qdir.join(STORE_DB_NAME),
        STORE_DB_NAME,
        "rollback_store",
    )?
    .is_some()
    {
        link_if_not_same(&qdir.join(STORE_DB_NAME), &root.join(STORE_DB_NAME))?;
        op_fsync_dir(root)?;
    }
    undo_quarantine_dir(qdir, root, quarantine_root)
}

fn link_if_not_same(src: &Path, dst: &Path) -> Result<(), StoreError> {
    match fs::symlink_metadata(dst) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            op_hard_link(src, dst)?;
            Ok(())
        }
        Ok(dst_meta) => {
            let src_meta = fs::symlink_metadata(src)?;
            if !dst_meta.file_type().is_symlink()
                && dst_meta.file_type().is_file()
                && same_file_meta(&src_meta, &dst_meta)
            {
                Ok(())
            } else {
                Err(StoreError::StoreAlreadyExists)
            }
        }
        Err(err) => Err(StoreError::Io(err)),
    }
}

/// Remove temporary files that an interrupted backup or restore left behind. Each may be a full
/// copy of the store.
pub(crate) fn cleanup_backup_temp_files(paths: &SiltbedPaths) -> Result<Vec<String>, StoreError> {
    let mut removed = remove_temp_files(paths.root(), is_restore_temp_filename)?;
    removed.extend(remove_temp_files(
        &paths.backups_dir(),
        is_backup_temp_filename,
    )?);
    removed.sort();
    Ok(removed)
}

/// Remove orphaned SQLite sidecar files (`-wal`, `-shm`, `-journal`) in `<root>/backups/` whose
/// strictly-named main backup file no longer exists (§3.11). Never touches non-conforming files
/// or symlinks.
pub(crate) fn cleanup_orphaned_backup_sidecars(
    paths: &SiltbedPaths,
) -> Result<Vec<String>, StoreError> {
    if !validate_existing_dir(paths.root(), "root_dir")? {
        return Ok(Vec::new());
    }
    let backups_dir = paths.backups_dir();
    if !validate_existing_dir(&backups_dir, "backups_dir")? {
        return Ok(Vec::new());
    }

    let mut orphans = Vec::new();
    for entry in fs::read_dir(&backups_dir)? {
        let entry = entry?;
        let raw_name = entry.file_name();
        let Some(name) = raw_name.to_str() else {
            continue;
        };
        let Some(base_name) = parse_backup_sidecar_filename(name) else {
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
        match fs::symlink_metadata(backups_dir.join(base_name)) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                orphans.push(name.to_string());
            }
            Ok(_) => {}
            Err(err) => return Err(StoreError::Io(err)),
        }
    }
    orphans.sort();

    let mut removed = Vec::new();
    for name in orphans {
        let path = backups_dir.join(&name);
        if safe_remove_regular_file(&backups_dir, &path, &name, "orphan_backup_sidecar_cleanup")? {
            removed.push(name);
        }
    }
    op_fsync_dir(&backups_dir)?;
    Ok(removed)
}

fn remove_temp_files(dir: &Path, is_temp: fn(&str) -> bool) -> Result<Vec<String>, StoreError> {
    if !validate_existing_dir(dir, "data_dir")? {
        return Ok(Vec::new());
    }
    let names = file_names(dir, is_temp)?;
    for name in &names {
        match fs::remove_file(dir.join(name)) {
            Ok(()) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(StoreError::Io(err)),
        }
    }
    // Always sync an existing directory so deletions from a killed prior attempt reach disk.
    op_fsync_dir(dir)?;
    Ok(names)
}

/// Remove every strictly-named backup except `keep_name`, whatever SQLite put next to it, and all
/// temp files. Something that cannot be removed or looked at does not stop the rest.
pub(crate) fn remove_all_backups_except(
    paths: &SiltbedPaths,
    keep_name: &str,
) -> RemoveBackupsResult {
    let mut out = RemoveBackupsResult::default();
    // An interrupted restore leaves a copy of a backup in the root itself.
    remove_files(paths.root(), is_restore_temp_filename, &mut out);
    let is_old = |name: &str| {
        name != keep_name && (is_backup_or_sidecar_filename(name) || is_backup_temp_filename(name))
    };
    remove_files(&paths.backups_dir(), is_old, &mut out);
    out
}

fn remove_files(dir: &Path, is_wanted: impl Fn(&str) -> bool, out: &mut RemoveBackupsResult) {
    let Ok(exists) = validate_existing_dir(dir, "data_dir") else {
        out.failed.push(dir.display().to_string());
        return;
    };
    if !exists {
        return;
    }
    let Ok(mut names) = file_names(dir, is_wanted) else {
        out.failed.push(dir.display().to_string());
        return;
    };
    // Delete sidecars before their main file so an interruption never leaves an orphaned sidecar.
    names.sort_by(|a, b| {
        let a_base = strip_sidecar_suffix(a);
        let b_base = strip_sidecar_suffix(b);
        let a_is_main = a_base == a;
        let b_is_main = b_base == b;
        a_base
            .cmp(b_base)
            .then_with(|| a_is_main.cmp(&b_is_main))
            .then_with(|| a.cmp(b))
    });
    for name in names {
        match fs::remove_file(dir.join(&name)) {
            Ok(()) => out.deleted.push(name),
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(_) => out.failed.push(name),
        }
    }
    // Always sync an existing directory so deletions from a killed prior attempt reach disk
    // before cleanup reports success or clears `purge_cleanup_pending`.
    if op_fsync_dir(dir).is_err() {
        out.failed.push(dir.display().to_string());
    }
}

/// The regular files in `dir` whose name `is_wanted`, in order. None if there is no such directory.
fn file_names(dir: &Path, is_wanted: impl Fn(&str) -> bool) -> Result<Vec<String>, StoreError> {
    let mut names = Vec::new();
    if !validate_existing_dir(dir, "data_dir")? {
        return Ok(names);
    }
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if let Some(name) = entry.file_name().to_str().filter(|name| is_wanted(name))
            && entry.file_type()?.is_file()
        {
            names.push(name.to_string());
        }
    }
    names.sort();
    Ok(names)
}

/// List what [`remove_all_backups_except`] would remove, or the directory if it cannot be read.
pub(crate) fn backups_except(paths: &SiltbedPaths, keep_name: &str) -> Vec<String> {
    let dir = paths.backups_dir();
    let is_old = |name: &str| {
        name != keep_name && (is_backup_or_sidecar_filename(name) || is_backup_temp_filename(name))
    };
    file_names(&dir, is_old).unwrap_or_else(|_| vec![dir.display().to_string()])
}

/// List entries under `<root>/quarantine/` in deterministic order without modifying them.
pub(crate) fn list_quarantine_entries(paths: &SiltbedPaths) -> Result<Vec<PathBuf>, StoreError> {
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

/// List entry names (never full paths) inside `<root>/quarantine/` in deterministic order (§19.1).
pub fn list_quarantine_names(paths: &SiltbedPaths) -> Result<Vec<String>, StoreError> {
    if !validate_existing_dir(paths.root(), "root_dir")? {
        return Ok(Vec::new());
    }
    let entries = list_quarantine_entries(paths)?;
    let mut names: Vec<String> = entries
        .into_iter()
        .filter_map(|path| {
            path.file_name()
                .map(|name| name.to_string_lossy().into_owned())
        })
        .collect();
    names.sort();
    Ok(names)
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

/// Strip a trailing SQLite sidecar suffix (`-wal`, `-shm`, or `-journal`), if any.
fn strip_sidecar_suffix(name: &str) -> &str {
    SIDECAR_SUFFIXES
        .iter()
        .find_map(|suffix| name.strip_suffix(suffix))
        .unwrap_or(name)
}

/// If `name` is a SQLite sidecar (`-wal`, `-shm`, or `-journal`) of a strictly-named backup
/// (`store-<13 digits>.db`), return the main backup filename.
fn parse_backup_sidecar_filename(name: &str) -> Option<&str> {
    let base = SIDECAR_SUFFIXES
        .iter()
        .find_map(|suffix| name.strip_suffix(suffix))?;
    parse_backup_filename(base).map(|_| base)
}

/// Match a strictly-named backup, or a file that SQLite may put next to it.
fn is_backup_or_sidecar_filename(name: &str) -> bool {
    parse_backup_filename(strip_sidecar_suffix(name)).is_some()
}

/// Parse a strict `store-<13 ASCII digits>.db` backup filename.
pub(crate) fn parse_backup_filename(name: &str) -> Option<i64> {
    let body = name.strip_prefix("store-")?.strip_suffix(".db")?;
    if body.len() != 13 || !is_all_digits(body) {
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

/// Match strictly `.store-<13 digits>-<32 lowercase hex>.db.tmp` (or its SQLite sidecars).
pub(crate) fn is_backup_temp_filename(name: &str) -> bool {
    let Some(body) = strip_sidecar_suffix(name)
        .strip_prefix(".store-")
        .and_then(|s| s.strip_suffix(".db.tmp"))
    else {
        return false;
    };
    body.split_once('-')
        .is_some_and(|(ts, id)| ts.len() == 13 && is_all_digits(ts) && is_simple_uuid(id))
}

/// Match strictly `.store-restore-<32 lowercase hex>.db.tmp` (or its SQLite sidecars).
fn is_restore_temp_filename(name: &str) -> bool {
    strip_sidecar_suffix(name)
        .strip_prefix(RESTORE_TEMP_PREFIX)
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

    let conn = open_immutable(path)?;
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

    // Use integrity_check(1) so secondary index mismatches (e.g. ix_events_time) are rejected.
    if !integrity_check_conn(&conn)? {
        return Err(StoreError::StoreCorrupt {
            reason: "integrity_check_failed",
        });
    }

    // Rows that refer to something missing would show up in the wrong project, or not at all.
    let mut broken_references = conn
        .prepare("PRAGMA foreign_key_check")
        .map_err(map_sqlite_err)?;
    if broken_references.exists([]).map_err(map_sqlite_err)? {
        return Err(StoreError::StoreCorrupt {
            reason: "foreign_key_check_failed",
        });
    }

    // A backup that lacks a table opens like any other, and fails only once it has replaced the
    // store. Verify against the exact migration schema for the backup's own `user_version` (§2.2).
    let expected_conn = crate::truth::open_in_memory_at_version(user_version)?;
    if schema_of(&conn)? != schema_of(&expected_conn)? {
        return Err(StoreError::StoreCorrupt {
            reason: "backup_schema_mismatch",
        });
    }

    let mut verified = verify_required_meta(&conn, user_version)?;
    verify_versioned_backup_tables(&conn, user_version, &mut verified)?;
    if let Some(exp_id) = expected_store_id
        && verified.store_id != exp_id
    {
        return Err(StoreError::StoreCorrupt {
            reason: "backup_store_id_mismatch",
        });
    }
    check_purged_content(&conn)?;

    Ok(verified)
}

fn map_table_corrupt(err: StoreError, reason: &'static str) -> StoreError {
    match err {
        StoreError::StoreCorrupt { .. } | StoreError::CorruptData { .. } => {
            StoreError::StoreCorrupt { reason }
        }
        StoreError::Sqlite(sql_err) => match map_meta_query_err(sql_err) {
            StoreError::StoreCorrupt { .. } => StoreError::StoreCorrupt { reason },
            other => other,
        },
        other => other,
    }
}

fn verify_versioned_backup_tables(
    conn: &Connection,
    user_version: u32,
    verified: &mut VerifiedStoreMeta,
) -> Result<(), StoreError> {
    if user_version >= 3 {
        verified.access_policy = crate::truth::read_access_policy_in_conn(conn)
            .map_err(|err| map_table_corrupt(err, "missing_or_corrupt_access_policy"))?;
    }
    if user_version >= 4 {
        let consent_state = crate::egress::read_embedding_consent_in_conn(conn)
            .map_err(|err| map_table_corrupt(err, "missing_or_corrupt_embedding_consent"))?;
        verified.consent_revision = consent_state.revision;
    }
    if user_version >= 5 {
        verified.source_settings = crate::truth::read_source_settings_in_conn(conn)
            .map_err(|err| map_table_corrupt(err, "missing_or_corrupt_source_settings"))?;
    }
    if user_version >= 6 {
        let reflect_state = crate::reflect::read_reflect_consent_in_conn(conn)
            .map_err(|err| map_table_corrupt(err, "missing_or_corrupt_reflect_consent"))?;
        verified.reflect_consent_revision = reflect_state.revision;
    }
    Ok(())
}

/// The definitions of all tables, indexes and triggers.
fn schema_of(conn: &Connection) -> Result<Vec<(String, String)>, StoreError> {
    // SQLite makes up the names that start with `sqlite_` itself.
    let mut statement = conn
        .prepare("SELECT name, sql FROM sqlite_schema WHERE name NOT GLOB 'sqlite_*' ORDER BY name")
        .map_err(map_sqlite_err)?;
    let definitions = statement
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .map_err(map_sqlite_err)?;
    definitions
        .collect::<Result<_, _>>()
        .map_err(map_sqlite_err)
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

    let tombstone_count: i64 = query_meta_required(conn, "tombstone_count")?;
    if tombstone_count < 0 {
        return Err(StoreError::StoreCorrupt {
            reason: "invalid_tombstone_count",
        });
    }

    Ok(VerifiedStoreMeta {
        schema_version,
        store_id,
        store_epoch,
        access_policy: AccessPolicy::default_full(),
        consent_revision: 0,
        reflect_consent_revision: 0,
        source_settings: crate::truth::default_source_settings(),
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
        rusqlite::Error::QueryReturnedNoRows
        | rusqlite::Error::InvalidColumnType(_, _, _)
        | rusqlite::Error::FromSqlConversionFailure(_, _, _)
        | rusqlite::Error::IntegralValueOutOfRange(_, _) => StoreError::StoreCorrupt {
            reason: "missing_or_corrupt_meta",
        },
        rusqlite::Error::SqliteFailure(ffi, _) => match ffi.code {
            ErrorCode::DatabaseCorrupt => StoreError::StoreCorrupt {
                reason: "sqlite_corrupt",
            },
            ErrorCode::NotADatabase => StoreError::StoreCorrupt {
                reason: "sqlite_notadb",
            },
            ErrorCode::DatabaseBusy
            | ErrorCode::DatabaseLocked
            | ErrorCode::SystemIoFailure
            | ErrorCode::PermissionDenied
            | ErrorCode::CannotOpen
            | ErrorCode::DiskFull
            | ErrorCode::OutOfMemory
            | ErrorCode::OperationInterrupted => StoreError::Sqlite(err),
            _ => StoreError::StoreCorrupt {
                reason: "missing_or_corrupt_meta",
            },
        },
        _ => StoreError::Sqlite(err),
    }
}

/// Result of inspecting the 18-byte prefix of a SQLite database file header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SqliteHeader {
    NotADatabase,
    InvalidPageSize,
    Valid { page_size: u32 },
}

/// Read the SQLite magic header and declared page size in a single file open.
///
/// Bytes 16..18 store the big-endian `u16` page size, where `1` means `65536`.
pub(crate) fn read_sqlite_header(path: &Path) -> Result<SqliteHeader, StoreError> {
    let meta = fs::symlink_metadata(path)?;
    if meta.len() < SQLITE_HEADER_MIN_LEN {
        return Ok(SqliteHeader::NotADatabase);
    }
    let mut file = File::open(path)?;
    let mut header = [0u8; 18];
    match file.read_exact(&mut header) {
        Ok(()) => {}
        Err(err) if err.kind() == io::ErrorKind::UnexpectedEof => {
            return Ok(SqliteHeader::NotADatabase);
        }
        Err(err) => return Err(StoreError::Io(err)),
    }
    if header.get(..16) != Some(SQLITE_HEADER_MAGIC.as_slice()) {
        return Ok(SqliteHeader::NotADatabase);
    }
    let raw_page_size = u16::from_be_bytes([header[16], header[17]]);
    let page_size = if raw_page_size == 1 {
        65_536
    } else {
        u32::from(raw_page_size)
    };
    if page_size.is_power_of_two() && (512..=65_536).contains(&page_size) {
        Ok(SqliteHeader::Valid { page_size })
    } else {
        Ok(SqliteHeader::InvalidPageSize)
    }
}

/// Check that `path` is at least 100 bytes and begins with `"SQLite format 3\0"`.
pub(crate) fn has_sqlite_magic_header(path: &Path) -> Result<bool, StoreError> {
    Ok(!matches!(
        read_sqlite_header(path)?,
        SqliteHeader::NotADatabase
    ))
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

fn parent_dir(path: &Path) -> Option<&Path> {
    match path.parent() {
        Some(parent) if parent.as_os_str().is_empty() => Some(Path::new(".")),
        other => other,
    }
}

fn op_fsync_dir_if_accessible(dir: &Path) -> Result<(), StoreError> {
    #[cfg(unix)]
    {
        let file = match File::open(dir) {
            Ok(file) => file,
            Err(err) if err.kind() == io::ErrorKind::PermissionDenied => return Ok(()),
            Err(err) => return Err(StoreError::Io(err)),
        };
        #[cfg(test)]
        trace_fs_op(FsOp::FsyncDir(dir.to_path_buf()));
        sync_all(&file)
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
        Ok(())
    }
}

/// Ensure `dir` exists as a private directory whose directory entry is durable on disk (§3.11).
///
/// On `Ok(created)`, guarantees:
/// 1. `dir` exists and is a real directory (not a symlink).
/// 2. Group and other permission bits are cleared (`0700` when created by this call; existing
///    owner bits are preserved so read-only directories like `0500` are not unlocked).
/// 3. `dir`'s own entry in its parent directory has been `fsync`ed—even when `dir` already
///    existed (e.g. left unsynced by a killed prior attempt)—along with every newly created
///    ancestor and the existing ancestor where creation stopped. `PermissionDenied` when opening
///    an ancestor parent directory is ignored.
/// 4. `created` is `true` iff this call created `dir`.
pub(crate) fn ensure_private_dir(dir: &Path, context: &'static str) -> Result<bool, StoreError> {
    match fs::symlink_metadata(dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                return Err(StoreError::UnsafePath { context });
            }
            tighten_dir_group_other_bits(dir, &meta)?;
            if let Some(parent) = parent_dir(dir) {
                op_fsync_dir_if_accessible(parent)?;
            }
            Ok(false)
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            create_private_dir_recursive(dir, context)
        }
        Err(err) => Err(StoreError::Io(err)),
    }
}

fn create_private_dir_recursive(dir: &Path, context: &'static str) -> Result<bool, StoreError> {
    let parent = parent_dir(dir).unwrap_or(Path::new("."));
    match fs::symlink_metadata(parent) {
        Ok(meta) => {
            // Allow OS-level system symlinks (e.g. /var -> /private/var on macOS)
            // above the Siltbed root, only requiring the resolved ancestor to be a dir.
            if !meta.file_type().is_dir() {
                match fs::metadata(parent) {
                    Ok(resolved) if resolved.is_dir() => {}
                    Ok(_) => return Err(StoreError::UnsafePath { context }),
                    Err(err) if err.kind() == io::ErrorKind::NotFound => {
                        return Err(StoreError::UnsafePath { context });
                    }
                    Err(err) => return Err(StoreError::Io(err)),
                }
            }
            // The existing directory where recursion stops may have been created by a killed
            // prior attempt before its own parent was synced; tolerate `PermissionDenied` on an
            // ancestor we do not own.
            if let Some(grandparent) = parent_dir(parent) {
                op_fsync_dir_if_accessible(grandparent)?;
            }
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            let _ = create_private_dir_recursive(parent, context)?;
        }
        Err(err) => return Err(StoreError::Io(err)),
    }

    match op_create_private_dir(dir) {
        Ok(()) => {
            // Whatever is synced inside is lost if the directory itself never reached the disk.
            op_fsync_dir_if_accessible(parent)?;
            Ok(true)
        }
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
            let meta = fs::symlink_metadata(dir)?;
            if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                return Err(StoreError::UnsafePath { context });
            }
            tighten_dir_group_other_bits(dir, &meta)?;
            op_fsync_dir_if_accessible(parent)?;
            Ok(false)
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
    match op_remove_file(path) {
        Ok(()) => Ok(true),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(StoreError::Io(err)),
    }
}

/// Atomically create a brand-new 0600 regular file (`O_CREAT | O_EXCL`), never following symlinks.
pub(crate) fn create_private_empty_file(path: &Path) -> Result<File, StoreError> {
    #[cfg(test)]
    trace_fs_op(FsOp::CreateFile(path.to_path_buf()));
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
    sync_all(&File::open(path)?)
}

/// Tests do not survive a power failure anyway, and this is most of what they would spend time on.
fn sync_all(file: &File) -> Result<(), StoreError> {
    if !cfg!(test) {
        file.sync_all()?;
    }
    Ok(())
}

pub(crate) fn fsync_dir(dir: &Path) -> Result<(), StoreError> {
    #[cfg(unix)]
    sync_all(&File::open(dir)?)?;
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

/// Read the current store's `store_epoch`, `access_policy`, `embedding_consent.revision`, and
/// `source_settings` in a single read-only probe before restore; falls back to
/// [`AccessPolicy::strictest_unknown`] and all sources disabled whenever the current store is
/// absent, unreadable, unrecognized, or contains corrupt schema/values, while propagating genuine
/// I/O or lock errors (§3.5, §4.7, §8.2).
#[allow(clippy::too_many_lines)]
fn try_read_existing_epoch_and_policy(
    paths: &SiltbedPaths,
) -> Result<ExistingStoreProbe, StoreError> {
    let unknown = |epoch: Option<i64>| ExistingStoreProbe {
        epoch,
        policy: AccessPolicy::strictest_unknown(),
        consent_revision: 0,
        reflect_consent_revision: 0,
        sources: crate::truth::all_disabled_source_settings(),
    };
    let root = paths.root();
    let store_path = paths.store_db();
    let Some(meta) = validate_regular_file_in_dir(root, &store_path, STORE_DB_NAME, "store_db")?
    else {
        return Ok(unknown(None));
    };
    if meta.len() == 0 || !has_sqlite_magic_header(&store_path)? {
        return Ok(unknown(None));
    }

    let wal_non_empty =
        validate_regular_file_in_dir(root, &paths.store_db_wal(), "store.db-wal", "store_db_wal")?
            .is_some_and(|m| m.len() > 0);

    let conn = match open_probe(&store_path, wal_non_empty) {
        Ok(conn) => conn,
        Err(StoreError::StoreCorrupt { .. } | StoreError::UnsupportedSchemaVersion { .. }) => {
            return Ok(unknown(None));
        }
        Err(err) => return Err(err),
    };

    let epoch = match conn.query_row(
        "SELECT value FROM meta WHERE key = 'store_epoch'",
        [],
        |row| row.get::<_, i64>(0),
    ) {
        Ok(epoch) => Some(epoch),
        Err(err) => match map_meta_query_err(err) {
            StoreError::StoreCorrupt { .. } => None,
            other => return Err(other),
        },
    };

    // Read as `i64` first so negative values do not fail `u32` conversion and block restore.
    let ver_raw: i64 = match conn.pragma_query_value(None, "user_version", |row| row.get(0)) {
        Ok(v) => v,
        Err(err) => match map_meta_query_err(err) {
            StoreError::StoreCorrupt { .. } => return Ok(unknown(epoch)),
            other => return Err(other),
        },
    };
    let Ok(ver) = u32::try_from(ver_raw) else {
        return Ok(unknown(epoch));
    };
    if !(1..=STORE_SCHEMA_VERSION).contains(&ver) {
        return Ok(unknown(epoch));
    }
    if ver < 3 {
        let (policy, sources) = match verify_required_meta(&conn, ver) {
            Ok(_) => (
                AccessPolicy::default_full(),
                crate::truth::default_source_settings(),
            ),
            Err(StoreError::StoreCorrupt { .. } | StoreError::CorruptData { .. }) => (
                AccessPolicy::strictest_unknown(),
                crate::truth::all_disabled_source_settings(),
            ),
            Err(err) => return Err(err),
        };
        return Ok(ExistingStoreProbe {
            epoch,
            policy,
            consent_revision: 0,
            reflect_consent_revision: 0,
            sources,
        });
    }

    let policy = probe_or_default(
        crate::truth::read_access_policy_in_conn(&conn),
        AccessPolicy::strictest_unknown,
    )?;
    let consent_revision = if ver >= 4 {
        probe_or_default(
            crate::egress::read_embedding_consent_in_conn(&conn).map(|s| s.revision),
            || 0,
        )?
    } else {
        0
    };
    let sources = if ver >= 5 {
        probe_or_default(
            crate::truth::read_source_settings_in_conn(&conn),
            crate::truth::all_disabled_source_settings,
        )?
    } else {
        probe_or_default(
            verify_required_meta(&conn, ver).map(|_| crate::truth::default_source_settings()),
            crate::truth::all_disabled_source_settings,
        )?
    };
    let reflect_consent_revision = if ver >= 6 {
        probe_or_default(
            crate::reflect::read_reflect_consent_in_conn(&conn).map(|s| s.revision),
            || 0,
        )?
    } else {
        0
    };
    Ok(ExistingStoreProbe {
        epoch,
        policy,
        consent_revision,
        reflect_consent_revision,
        sources,
    })
}

fn probe_or_default<T>(
    res: Result<T, StoreError>,
    fallback: impl FnOnce() -> T,
) -> Result<T, StoreError> {
    match res {
        Ok(val) => Ok(val),
        Err(StoreError::StoreCorrupt { .. } | StoreError::CorruptData { .. }) => Ok(fallback()),
        Err(StoreError::Sqlite(err)) => match map_meta_query_err(err) {
            StoreError::StoreCorrupt { .. } => Ok(fallback()),
            other => Err(other),
        },
        Err(err) => Err(err),
    }
}

/// Copy a backup to `tmp_path`, edit it, and verify full integrity before anything else opens it.
fn copy_and_edit<T>(
    backup: &Path,
    tmp_path: &Path,
    edit: impl FnOnce(&Transaction<'_>) -> Result<T, StoreError>,
) -> Result<T, StoreError> {
    let mut copy = create_private_empty_file(tmp_path)?;
    io::copy(&mut File::open(backup)?, &mut copy)?;
    drop(copy);

    let mut conn =
        open_connection(tmp_path, OpenFlags::SQLITE_OPEN_READ_WRITE).map_err(map_sqlite_err)?;
    // A failed copy is thrown away as a whole, so no journal file has to be left next to it.
    conn.pragma_update_and_check(None, "journal_mode", "MEMORY", |_| Ok(()))
        .map_err(map_sqlite_err)?;

    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(map_sqlite_err)?;
    let result = edit(&tx)?;
    tx.commit().map_err(map_sqlite_err)?;

    if !integrity_check_conn(&conn)? {
        return Err(StoreError::StoreCorrupt {
            reason: "integrity_check_failed",
        });
    }
    drop(conn);
    op_fsync_file(tmp_path)?;
    Ok(result)
}

fn same_file_meta(a: &fs::Metadata, b: &fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        a.dev() == b.dev() && a.ino() == b.ino()
    }
    #[cfg(not(unix))]
    {
        let _ = (a, b);
        false
    }
}

pub(crate) fn same_file_identity(a: &Path, b: &Path) -> Result<bool, StoreError> {
    let meta_a = match fs::symlink_metadata(a) {
        Ok(m) => m,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(StoreError::Io(err)),
    };
    let meta_b = match fs::symlink_metadata(b) {
        Ok(m) => m,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(StoreError::Io(err)),
    };
    #[cfg(unix)]
    {
        Ok(same_file_meta(&meta_a, &meta_b))
    }
    #[cfg(not(unix))]
    {
        let _ = (meta_a, meta_b);
        Ok(a == b)
    }
}
