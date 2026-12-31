//! Private API key files stored under `<root>/secrets/<name>` (`docs/MODULES_AND_ACCESS.md` §4.7).
//!
//! Enforces strict name rules (`[A-Za-z0-9_-]{1,64}`), `0700` directory and `0600` file
//! permissions, symlink rejection, lazy read-on-use, and non-leaking `Debug` / drop zeroing.

use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};

use thiserror::Error;

const MAX_SECRET_NAME_LEN: usize = 64;
const MAX_SECRET_FILE_BYTES: u64 = 16 * 1024;
const MAX_SECRET_VALUE_BYTES: usize = 8 * 1024;

/// API key value loaded lazily from `<root>/secrets/<name>`.
///
/// Intentionally redacts its contents in `Debug` output and clears its buffer on drop.
pub struct SecretValue {
    bytes: Vec<u8>,
}

impl SecretValue {
    fn from_string(value: String) -> Self {
        Self {
            bytes: value.into_bytes(),
        }
    }

    pub fn as_str(&self) -> &str {
        std::str::from_utf8(&self.bytes).unwrap_or("")
    }
}

impl fmt::Debug for SecretValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SecretValue([REDACTED])")
    }
}

impl Drop for SecretValue {
    fn drop(&mut self) {
        for byte in &mut self.bytes {
            // Volatile write prevents the compiler from eliding the wipe on drop.
            #[allow(unsafe_code)]
            unsafe {
                std::ptr::write_volatile(byte, 0);
            }
        }
        self.bytes.clear();
    }
}

/// Errors returned when validating, reading, writing, or deleting a secret file.
///
/// Messages never include the secret value or arbitrary file contents.
#[derive(Debug, Error)]
pub enum SecretError {
    #[error("secret name must match [A-Za-z0-9_-]{{1,64}}")]
    InvalidName,
    #[error("secret file is missing")]
    Missing,
    #[error("secret file already exists")]
    AlreadyExists,
    #[error("secret path must not be a symlink or non-regular file")]
    Symlink,
    #[error("secret directory or file has unsafe permissions (expected 0700 dir / 0600 file)")]
    UnsafePermissions,
    #[error("secret value is empty or contains invalid characters")]
    InvalidContent,
    #[error("secret file exceeds size limit")]
    TooLarge,
    #[error("secret file replaced, but directory sync failed: {source}")]
    WriteUnconfirmed {
        #[source]
        source: io::Error,
    },
    #[error("secret filesystem error ({reason}): {source}")]
    Io {
        reason: &'static str,
        #[source]
        source: io::Error,
    },
}

impl SecretError {
    pub const fn code(&self) -> &'static str {
        match self {
            Self::InvalidName => "invalid_secret_name",
            Self::Missing => "secret_missing",
            Self::AlreadyExists => "key_in_use",
            Self::Symlink => "secret_symlink",
            Self::UnsafePermissions => "secret_unsafe_permissions",
            Self::InvalidContent => "secret_invalid_content",
            Self::TooLarge => "secret_too_large",
            Self::WriteUnconfirmed { .. } => "write_unconfirmed",
            Self::Io { .. } => "secret_io_error",
        }
    }

    /// Returns `true` when the destination secret file was already replaced on disk before
    /// an error occurred (e.g. parent directory `fsync` failed after `rename`).
    pub const fn is_after_replace(&self) -> bool {
        matches!(self, Self::WriteUnconfirmed { .. })
    }
}

/// Validate a secret name against `[A-Za-z0-9_-]{1,64}` (§4.7).
pub fn validate_secret_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_SECRET_NAME_LEN
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// Metadata-only status of an API key file under `<root>/secrets/<name>` (§17.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SecretFileStatus {
    Ready,
    Missing,
    Unsafe,
}

/// Inspect `<secrets_dir>/<name>` using file attributes only (never opens or reads secret bytes).
pub fn inspect_secret_status(secrets_dir: &Path, name: &str) -> SecretFileStatus {
    match check_secret_file(secrets_dir, name) {
        Ok(()) => SecretFileStatus::Ready,
        Err(SecretError::Missing) => SecretFileStatus::Missing,
        Err(_) => SecretFileStatus::Unsafe,
    }
}

/// List entry file names currently present under `<secrets_dir>` without opening or reading any
/// secret file contents. Returns an empty list if `<secrets_dir>` does not exist yet.
pub fn list_secret_entry_names(secrets_dir: &Path) -> Result<Vec<String>, SecretError> {
    match fs::symlink_metadata(secrets_dir) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(source) => {
            return Err(SecretError::Io {
                reason: "stat_secrets_dir",
                source,
            });
        }
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                return Err(SecretError::Symlink);
            }
        }
    }
    let rd = fs::read_dir(secrets_dir).map_err(|source| SecretError::Io {
        reason: "read_secrets_dir",
        source,
    })?;
    let mut names = Vec::new();
    for entry in rd {
        let entry = entry.map_err(|source| SecretError::Io {
            reason: "read_secrets_dir_entry",
            source,
        })?;
        names.push(entry.file_name().to_string_lossy().into_owned());
    }
    Ok(names)
}

/// In-memory snapshot of a prior secret file used exclusively to roll back if a subsequent
/// `config.toml` update fails (§17.2). Redacts `Debug` and zeroes its buffer on drop.
pub struct SecretRollback {
    bytes: Vec<u8>,
    #[cfg(unix)]
    mode: u32,
}

impl fmt::Debug for SecretRollback {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SecretRollback([REDACTED])")
    }
}

impl Drop for SecretRollback {
    fn drop(&mut self) {
        for byte in &mut self.bytes {
            #[allow(unsafe_code)]
            unsafe {
                std::ptr::write_volatile(byte, 0);
            }
        }
        self.bytes.clear();
    }
}

/// Snapshot an existing secret file before overwriting it so failed config writes can restore
/// the exact previous state (returns `Ok(None)` if the file did not exist).
pub fn snapshot_secret_for_rollback(
    secrets_dir: &Path,
    name: &str,
) -> Result<Option<SecretRollback>, SecretError> {
    if !validate_secret_name(name) {
        return Err(SecretError::InvalidName);
    }
    match fs::symlink_metadata(secrets_dir) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(source) => {
            return Err(SecretError::Io {
                reason: "stat_secrets_dir",
                source,
            });
        }
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                return Err(SecretError::Symlink);
            }
        }
    }

    let path = secrets_dir.join(name);
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    opts.custom_flags(libc::O_NOFOLLOW);

    let file = match opts.open(&path) {
        Ok(f) => f,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(map_open_err(err)),
    };
    let meta = file.metadata().map_err(|source| SecretError::Io {
        reason: "stat_secret_file",
        source,
    })?;
    if !meta.file_type().is_file() {
        return Err(SecretError::Symlink);
    }
    if meta.len() > MAX_SECRET_FILE_BYTES {
        return Err(SecretError::TooLarge);
    }
    // Preallocate exact capacity inside `SecretRollback` before reading so `read_to_end` never
    // reallocates unzeroed copies on the heap and any partial read is wiped on error.
    let cap = usize::try_from(meta.len().saturating_add(1))
        .unwrap_or(usize::try_from(MAX_SECRET_FILE_BYTES + 1).unwrap_or(16 * 1024 + 1));
    let mut rollback = SecretRollback {
        bytes: Vec::with_capacity(cap),
        #[cfg(unix)]
        mode: meta.permissions().mode() & 0o777,
    };
    Read::take(file, MAX_SECRET_FILE_BYTES + 1)
        .read_to_end(&mut rollback.bytes)
        .map_err(|source| SecretError::Io {
            reason: "read_secret_file",
            source,
        })?;
    if rollback.bytes.len() as u64 > MAX_SECRET_FILE_BYTES {
        return Err(SecretError::TooLarge);
    }
    Ok(Some(rollback))
}

/// Restore a secret file to the state captured by [`snapshot_secret_for_rollback`], removing it
/// when `snapshot` is `None`.
pub fn restore_secret_from_rollback(
    secrets_dir: &Path,
    name: &str,
    snapshot: Option<SecretRollback>,
) -> Result<(), SecretError> {
    let Some(backup) = snapshot else {
        let _ = remove_secret(secrets_dir, name)?;
        return Ok(());
    };
    if !validate_secret_name(name) {
        return Err(SecretError::InvalidName);
    }
    ensure_private_secrets_dir(secrets_dir)?;
    let dest = secrets_dir.join(name);
    let (tmp_path, mut tmp_file) = create_temp_secret_file(secrets_dir, name)?;
    let res = (|| -> Result<(), SecretError> {
        tmp_file
            .write_all(&backup.bytes)
            .map_err(|source| SecretError::Io {
                reason: "restore_secret_temp",
                source,
            })?;
        #[cfg(unix)]
        tmp_file
            .set_permissions(fs::Permissions::from_mode(backup.mode))
            .map_err(|source| SecretError::Io {
                reason: "restore_secret_chmod",
                source,
            })?;
        tmp_file.sync_all().map_err(|source| SecretError::Io {
            reason: "restore_secret_sync",
            source,
        })?;
        drop(tmp_file);
        fs::rename(&tmp_path, &dest).map_err(|source| SecretError::Io {
            reason: "restore_secret_rename",
            source,
        })?;
        fsync_dir(secrets_dir)?;
        Ok(())
    })();
    if res.is_err() {
        let _ = fs::remove_file(&tmp_path);
    }
    res
}

/// Validate a secret value without touching disk (used to pre-validate before writing files).
pub fn validate_secret_input(value: &str) -> Result<(), SecretError> {
    let trimmed = value.trim_end_matches(['\r', '\n']);
    validate_secret_value(trimmed)
}

/// Verify that `<secrets_dir>/<name>` exists, is not a symlink, and has safe private permissions,
/// without reading or returning the secret bytes (used by diagnostics such as `silt doctor`).
pub fn check_secret_file(secrets_dir: &Path, name: &str) -> Result<(), SecretError> {
    if !validate_secret_name(name) {
        return Err(SecretError::InvalidName);
    }
    check_existing_secrets_dir(secrets_dir)?;
    let path = secrets_dir.join(name);
    let meta = inspect_existing_secret_meta(&path)?;
    if meta.len() == 0 {
        return Err(SecretError::InvalidContent);
    }
    if meta.len() > MAX_SECRET_FILE_BYTES {
        return Err(SecretError::TooLarge);
    }
    Ok(())
}

/// Lazily read `<secrets_dir>/<name>`, enforcing non-symlink paths and private permissions (§4.7).
pub fn read_secret(secrets_dir: &Path, name: &str) -> Result<SecretValue, SecretError> {
    if !validate_secret_name(name) {
        return Err(SecretError::InvalidName);
    }
    check_existing_secrets_dir(secrets_dir)?;
    let path = secrets_dir.join(name);
    let _meta = inspect_existing_secret_meta(&path)?;

    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    opts.custom_flags(libc::O_NOFOLLOW);

    let file = opts.open(&path).map_err(map_open_err)?;
    let fmeta = file.metadata().map_err(|source| SecretError::Io {
        reason: "stat_secret_file",
        source,
    })?;
    if !fmeta.file_type().is_file() {
        return Err(SecretError::Symlink);
    }
    check_private_mode(&fmeta)?;
    if fmeta.len() > MAX_SECRET_FILE_BYTES {
        return Err(SecretError::TooLarge);
    }

    let mut raw = Vec::new();
    Read::take(file, MAX_SECRET_FILE_BYTES + 1)
        .read_to_end(&mut raw)
        .map_err(|source| SecretError::Io {
            reason: "read_secret_file",
            source,
        })?;
    if raw.len() as u64 > MAX_SECRET_FILE_BYTES {
        return Err(SecretError::TooLarge);
    }
    let text = String::from_utf8(raw).map_err(|_| SecretError::InvalidContent)?;
    let trimmed = text.trim_end_matches(['\r', '\n']);
    validate_secret_value(trimmed)?;
    Ok(SecretValue::from_string(trimmed.to_owned()))
}

/// Write `<secrets_dir>/<name>` atomically with `0700` directory and `0600` file permissions (§4.7).
pub fn write_secret(secrets_dir: &Path, name: &str, value: &str) -> Result<(), SecretError> {
    write_secret_with_sync(secrets_dir, name, value, fsync_dir_io)
}

/// Create `<secrets_dir>/<name>` exclusively (`O_CREAT | O_EXCL`, mode `0600`), failing with
/// [`SecretError::AlreadyExists`] if the file (or a case-equivalent entry on case-insensitive
/// filesystems) already exists (`docs/REFLECT_PLAN.md` §11.2).
pub fn write_secret_create_new(
    secrets_dir: &Path,
    name: &str,
    value: &str,
) -> Result<(), SecretError> {
    write_secret_create_new_with_sync(secrets_dir, name, value, fsync_dir_io)
}

fn write_secret_create_new_with_sync(
    secrets_dir: &Path,
    name: &str,
    value: &str,
    sync_dir: impl FnOnce(&Path) -> io::Result<()>,
) -> Result<(), SecretError> {
    if !validate_secret_name(name) {
        return Err(SecretError::InvalidName);
    }
    let trimmed = value.trim_end_matches(['\r', '\n']);
    validate_secret_value(trimmed)?;

    ensure_private_secrets_dir(secrets_dir)?;
    let dest = secrets_dir.join(name);

    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    opts.mode(0o600);

    let mut file = match opts.open(&dest) {
        Ok(f) => f,
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
            return Err(SecretError::AlreadyExists);
        }
        Err(source) => {
            return Err(SecretError::Io {
                reason: "create_new_secret_file",
                source,
            });
        }
    };

    let write_res = (|| -> Result<(), SecretError> {
        file.write_all(trimmed.as_bytes())
            .map_err(|source| SecretError::Io {
                reason: "write_secret_new",
                source,
            })?;
        file.sync_all().map_err(|source| SecretError::Io {
            reason: "sync_secret_new",
            source,
        })?;
        drop(file);
        Ok(())
    })();

    if let Err(err) = write_res {
        let _ = fs::remove_file(&dest);
        return Err(err);
    }

    sync_dir(secrets_dir).map_err(|source| SecretError::WriteUnconfirmed { source })
}

fn write_secret_with_sync(
    secrets_dir: &Path,
    name: &str,
    value: &str,
    sync_dir: impl FnOnce(&Path) -> io::Result<()>,
) -> Result<(), SecretError> {
    if !validate_secret_name(name) {
        return Err(SecretError::InvalidName);
    }
    let trimmed = value.trim_end_matches(['\r', '\n']);
    validate_secret_value(trimmed)?;

    ensure_private_secrets_dir(secrets_dir)?;
    let dest = secrets_dir.join(name);
    match fs::symlink_metadata(&dest) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(source) => {
            return Err(SecretError::Io {
                reason: "stat_secret_dest",
                source,
            });
        }
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.file_type().is_file() {
                return Err(SecretError::Symlink);
            }
        }
    }

    let (tmp_path, mut tmp_file) = create_temp_secret_file(secrets_dir, name)?;
    let rename_res = (|| -> Result<(), SecretError> {
        tmp_file
            .write_all(trimmed.as_bytes())
            .map_err(|source| SecretError::Io {
                reason: "write_secret_temp",
                source,
            })?;
        tmp_file.sync_all().map_err(|source| SecretError::Io {
            reason: "sync_secret_temp",
            source,
        })?;
        drop(tmp_file);
        // Re-check destination is still not a symlink before renaming over it.
        match fs::symlink_metadata(&dest) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(source) => {
                return Err(SecretError::Io {
                    reason: "stat_secret_dest",
                    source,
                });
            }
            Ok(meta) => {
                if meta.file_type().is_symlink() || !meta.file_type().is_file() {
                    return Err(SecretError::Symlink);
                }
            }
        }
        fs::rename(&tmp_path, &dest).map_err(|source| SecretError::Io {
            reason: "rename_secret_file",
            source,
        })?;
        Ok(())
    })();

    if let Err(err) = rename_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }

    // Destination file has ALREADY been replaced on disk; a subsequent directory sync failure
    // must be surfaced distinctly as `WriteUnconfirmed` so callers can roll back or warn (§17.2).
    sync_dir(secrets_dir).map_err(|source| SecretError::WriteUnconfirmed { source })
}

/// Remove `<secrets_dir>/<name>`. Returns `Ok(true)` if removed, `Ok(false)` if already absent.
pub fn remove_secret(secrets_dir: &Path, name: &str) -> Result<bool, SecretError> {
    if !validate_secret_name(name) {
        return Err(SecretError::InvalidName);
    }
    match fs::symlink_metadata(secrets_dir) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(source) => {
            return Err(SecretError::Io {
                reason: "stat_secrets_dir",
                source,
            });
        }
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                return Err(SecretError::Symlink);
            }
        }
    }
    let path = secrets_dir.join(name);
    match fs::symlink_metadata(&path) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(source) => {
            return Err(SecretError::Io {
                reason: "stat_secret_file",
                source,
            });
        }
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.file_type().is_file() {
                return Err(SecretError::Symlink);
            }
        }
    }
    fs::remove_file(&path).map_err(|source| SecretError::Io {
        reason: "remove_secret_file",
        source,
    })?;
    fsync_dir(secrets_dir)?;
    Ok(true)
}

fn validate_secret_value(value: &str) -> Result<(), SecretError> {
    if value.is_empty() || value.len() > MAX_SECRET_VALUE_BYTES {
        return Err(SecretError::InvalidContent);
    }
    if value.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err(SecretError::InvalidContent);
    }
    Ok(())
}

fn check_existing_secrets_dir(dir: &Path) -> Result<(), SecretError> {
    let meta = fs::symlink_metadata(dir).map_err(|source| {
        if source.kind() == io::ErrorKind::NotFound {
            SecretError::Missing
        } else {
            SecretError::Io {
                reason: "stat_secrets_dir",
                source,
            }
        }
    })?;
    if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
        return Err(SecretError::Symlink);
    }
    check_private_mode(&meta)?;
    Ok(())
}

fn inspect_existing_secret_meta(path: &Path) -> Result<fs::Metadata, SecretError> {
    let meta = fs::symlink_metadata(path).map_err(|source| {
        if source.kind() == io::ErrorKind::NotFound {
            SecretError::Missing
        } else {
            SecretError::Io {
                reason: "stat_secret_file",
                source,
            }
        }
    })?;
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return Err(SecretError::Symlink);
    }
    check_private_mode(&meta)?;
    Ok(meta)
}

fn check_private_mode(meta: &fs::Metadata) -> Result<(), SecretError> {
    #[cfg(unix)]
    {
        if (meta.permissions().mode() & 0o077) != 0 {
            return Err(SecretError::UnsafePermissions);
        }
        // Reject files not owned by the current effective user.
        #[allow(unsafe_code)]
        let euid = unsafe { libc::geteuid() };
        if meta.uid() != euid {
            return Err(SecretError::UnsafePermissions);
        }
    }
    #[cfg(not(unix))]
    let _ = meta;
    Ok(())
}

fn map_open_err(source: io::Error) -> SecretError {
    #[cfg(unix)]
    if source.raw_os_error() == Some(libc::ELOOP) {
        return SecretError::Symlink;
    }
    if source.kind() == io::ErrorKind::NotFound {
        SecretError::Missing
    } else {
        SecretError::Io {
            reason: "open_secret_file",
            source,
        }
    }
}

fn ensure_private_secrets_dir(dir: &Path) -> Result<(), SecretError> {
    if let Some(parent) = dir.parent() {
        match fs::symlink_metadata(parent) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                let mut builder = fs::DirBuilder::new();
                builder.recursive(true);
                #[cfg(unix)]
                builder.mode(0o700);
                match builder.create(parent) {
                    Ok(()) => {}
                    Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
                    Err(source) => {
                        return Err(SecretError::Io {
                            reason: "create_secrets_parent",
                            source,
                        });
                    }
                }
            }
            Err(source) => {
                return Err(SecretError::Io {
                    reason: "stat_secrets_parent",
                    source,
                });
            }
            Ok(meta) => {
                if !meta.file_type().is_dir() && !fs::metadata(parent).is_ok_and(|m| m.is_dir()) {
                    return Err(SecretError::Symlink);
                }
            }
        }
    }

    let meta = match fs::symlink_metadata(dir) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            let mut builder = fs::DirBuilder::new();
            #[cfg(unix)]
            builder.mode(0o700);
            match builder.create(dir) {
                Ok(()) => {
                    #[cfg(unix)]
                    fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).map_err(
                        |source| SecretError::Io {
                            reason: "chmod_secrets_dir",
                            source,
                        },
                    )?;
                    if let Some(parent) = dir.parent() {
                        let _ = fsync_dir(parent);
                    }
                    return Ok(());
                }
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => fs::symlink_metadata(dir)
                    .map_err(|source| SecretError::Io {
                        reason: "stat_secrets_dir",
                        source,
                    })?,
                Err(source) => {
                    return Err(SecretError::Io {
                        reason: "create_secrets_dir",
                        source,
                    });
                }
            }
        }
        Err(source) => {
            return Err(SecretError::Io {
                reason: "stat_secrets_dir",
                source,
            });
        }
        Ok(meta) => meta,
    };

    if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
        return Err(SecretError::Symlink);
    }
    #[cfg(unix)]
    {
        let mode = meta.permissions().mode() & 0o777;
        if (mode & 0o077) != 0 {
            fs::set_permissions(dir, fs::Permissions::from_mode(mode & !0o077)).map_err(
                |source| SecretError::Io {
                    reason: "chmod_secrets_dir",
                    source,
                },
            )?;
        }
    }
    Ok(())
}

fn create_temp_secret_file(dir: &Path, name: &str) -> Result<(PathBuf, File), SecretError> {
    let pid = std::process::id();
    for attempt in 0..64u32 {
        let candidate = dir.join(format!(".{name}.{pid}.{attempt}.tmp"));
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        opts.mode(0o600);
        match opts.open(&candidate) {
            Ok(file) => {
                #[cfg(unix)]
                file.set_permissions(fs::Permissions::from_mode(0o600))
                    .map_err(|source| SecretError::Io {
                        reason: "chmod_secret_temp",
                        source,
                    })?;
                return Ok((candidate, file));
            }
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
            Err(source) => {
                return Err(SecretError::Io {
                    reason: "create_secret_temp",
                    source,
                });
            }
        }
    }
    Err(SecretError::Io {
        reason: "create_secret_temp",
        source: io::Error::new(io::ErrorKind::AlreadyExists, "secret temp name exhausted"),
    })
}

fn fsync_dir_io(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        let file = File::open(dir)?;
        file.sync_all()?;
    }
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}

fn fsync_dir(dir: &Path) -> Result<(), SecretError> {
    fsync_dir_io(dir).map_err(|source| SecretError::Io {
        reason: "fsync_secrets_dir",
        source,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn name_validation_matches_spec() {
        assert!(validate_secret_name("my-api_key01"));
        assert!(validate_secret_name(&"a".repeat(64)));
        assert!(!validate_secret_name(""));
        assert!(!validate_secret_name(&"a".repeat(65)));
        assert!(!validate_secret_name("../escape"));
        assert!(!validate_secret_name("a/b"));
        assert!(!validate_secret_name("a.b"));
        assert!(!validate_secret_name("a b"));
    }

    #[test]
    fn write_read_remove_and_redact_debug() {
        let tmp = tempfile::tempdir().unwrap();
        let secrets = tmp.path().join("secrets");
        let demo_key = ["sk-", "demo-key-", "abc123XYZ987654321"].concat();

        write_secret(&secrets, "my-api", &demo_key).unwrap();
        check_secret_file(&secrets, "my-api").unwrap();

        let loaded = read_secret(&secrets, "my-api").unwrap();
        assert_eq!(loaded.as_str(), demo_key);
        let dbg = format!("{loaded:?}");
        assert!(!dbg.contains(&demo_key));
        assert!(dbg.contains("REDACTED"));

        assert!(remove_secret(&secrets, "my-api").unwrap());
        assert!(!remove_secret(&secrets, "my-api").unwrap());
        assert!(matches!(
            read_secret(&secrets, "my-api"),
            Err(SecretError::Missing)
        ));
    }

    #[cfg(unix)]
    #[test]
    fn rejects_world_readable_and_symlinks() {
        use std::os::unix::fs::symlink;

        let tmp = tempfile::tempdir().unwrap();
        let secrets = tmp.path().join("secrets");
        let demo_key = ["sk-", "demo-key-", "permcheck123456789"].concat();
        write_secret(&secrets, "k1", &demo_key).unwrap();

        let key_path = secrets.join("k1");
        fs::set_permissions(&key_path, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(matches!(
            read_secret(&secrets, "k1"),
            Err(SecretError::UnsafePermissions)
        ));
        assert!(matches!(
            check_secret_file(&secrets, "k1"),
            Err(SecretError::UnsafePermissions)
        ));

        fs::set_permissions(&key_path, fs::Permissions::from_mode(0o600)).unwrap();
        fs::set_permissions(&secrets, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(matches!(
            read_secret(&secrets, "k1"),
            Err(SecretError::UnsafePermissions)
        ));

        fs::set_permissions(&secrets, fs::Permissions::from_mode(0o700)).unwrap();
        let outside = tmp.path().join("outside");
        fs::write(&outside, &demo_key).unwrap();
        fs::set_permissions(&outside, fs::Permissions::from_mode(0o600)).unwrap();
        symlink(&outside, secrets.join("link")).unwrap();
        assert!(matches!(
            read_secret(&secrets, "link"),
            Err(SecretError::Symlink)
        ));
        assert!(matches!(
            write_secret(&secrets, "link", &demo_key),
            Err(SecretError::Symlink)
        ));
    }

    #[test]
    fn inspect_status_and_rollback_restore_or_remove() {
        let tmp = tempfile::tempdir().unwrap();
        let secrets = tmp.path().join("secrets");
        assert_eq!(
            inspect_secret_status(&secrets, "k"),
            SecretFileStatus::Missing
        );

        // Absent prior secret -> rollback removes the newly written secret.
        let snap_absent = snapshot_secret_for_rollback(&secrets, "k").unwrap();
        assert!(snap_absent.is_none());
        let key_new = ["sk-", "demo-key-", "new1234567890abcdef"].concat();
        write_secret(&secrets, "k", &key_new).unwrap();
        assert_eq!(
            inspect_secret_status(&secrets, "k"),
            SecretFileStatus::Ready
        );
        restore_secret_from_rollback(&secrets, "k", snap_absent).unwrap();
        assert_eq!(
            inspect_secret_status(&secrets, "k"),
            SecretFileStatus::Missing
        );

        // Existing prior secret -> rollback restores original bytes.
        let key_old = ["sk-", "demo-key-", "old1234567890abcdef"].concat();
        write_secret(&secrets, "k", &key_old).unwrap();
        let snap_old = snapshot_secret_for_rollback(&secrets, "k").unwrap();
        assert!(format!("{snap_old:?}").contains("REDACTED"));
        write_secret(&secrets, "k", &key_new).unwrap();
        assert_eq!(read_secret(&secrets, "k").unwrap().as_str(), key_new);
        restore_secret_from_rollback(&secrets, "k", snap_old).unwrap();
        assert_eq!(read_secret(&secrets, "k").unwrap().as_str(), key_old);
    }

    #[test]
    fn write_secret_reports_write_unconfirmed_when_sync_fails_after_replace() {
        let tmp = tempfile::tempdir().unwrap();
        let secrets = tmp.path().join("secrets");
        let key_val = ["sk-", "demo-key-", "syncfail12345678"].concat();
        let err = write_secret_with_sync(&secrets, "k", &key_val, |_| {
            Err(io::Error::other("injected fsync failure"))
        })
        .unwrap_err();
        assert!(err.is_after_replace());
        assert_eq!(err.code(), "write_unconfirmed");
        // File was already replaced on disk despite sync failure.
        assert_eq!(read_secret(&secrets, "k").unwrap().as_str(), key_val);
    }

    #[test]
    fn write_secret_create_new_is_exclusive_under_concurrent_writers() {
        use std::sync::{Arc, Barrier};

        let tmp = tempfile::tempdir().unwrap();
        let secrets = tmp.path().join("secrets");
        let barrier = Arc::new(Barrier::new(2));

        let d1 = secrets.clone();
        let b1 = Arc::clone(&barrier);
        let t1 = std::thread::spawn(move || {
            b1.wait();
            write_secret_create_new(&d1, "race", "secret-writer-1")
        });
        let d2 = secrets.clone();
        let b2 = Arc::clone(&barrier);
        let t2 = std::thread::spawn(move || {
            b2.wait();
            write_secret_create_new(&d2, "race", "secret-writer-2")
        });

        let r1 = t1.join().unwrap();
        let r2 = t2.join().unwrap();
        let ok_count = usize::from(r1.is_ok()) + usize::from(r2.is_ok());
        let exists_count = usize::from(matches!(r1, Err(SecretError::AlreadyExists)))
            + usize::from(matches!(r2, Err(SecretError::AlreadyExists)));
        assert_eq!(
            ok_count, 1,
            "exactly one concurrent creator must win: {r1:?} vs {r2:?}"
        );
        assert_eq!(
            exists_count, 1,
            "loser must get AlreadyExists: {r1:?} vs {r2:?}"
        );
        let stored = read_secret(&secrets, "race").unwrap();
        let expected = if r1.is_ok() {
            "secret-writer-1"
        } else {
            "secret-writer-2"
        };
        assert_eq!(stored.as_str(), expected);
    }
}
