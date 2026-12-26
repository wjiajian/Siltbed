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
    #[error("secret path must not be a symlink or non-regular file")]
    Symlink,
    #[error("secret directory or file has unsafe permissions (expected 0700 dir / 0600 file)")]
    UnsafePermissions,
    #[error("secret value is empty or contains invalid characters")]
    InvalidContent,
    #[error("secret file exceeds size limit")]
    TooLarge,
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
            Self::Symlink => "secret_symlink",
            Self::UnsafePermissions => "secret_unsafe_permissions",
            Self::InvalidContent => "secret_invalid_content",
            Self::TooLarge => "secret_too_large",
            Self::Io { .. } => "secret_io_error",
        }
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
    let write_res = (|| -> Result<(), SecretError> {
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
        fsync_dir(secrets_dir)?;
        Ok(())
    })();

    if write_res.is_err() {
        let _ = fs::remove_file(&tmp_path);
    }
    write_res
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
                builder.create(parent).map_err(|source| SecretError::Io {
                    reason: "create_secrets_parent",
                    source,
                })?;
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

    match fs::symlink_metadata(dir) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            let mut builder = fs::DirBuilder::new();
            #[cfg(unix)]
            builder.mode(0o700);
            builder.create(dir).map_err(|source| SecretError::Io {
                reason: "create_secrets_dir",
                source,
            })?;
            #[cfg(unix)]
            fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).map_err(|source| {
                SecretError::Io {
                    reason: "chmod_secrets_dir",
                    source,
                }
            })?;
            if let Some(parent) = dir.parent() {
                let _ = fsync_dir(parent);
            }
            Ok(())
        }
        Err(source) => Err(SecretError::Io {
            reason: "stat_secrets_dir",
            source,
        }),
        Ok(meta) => {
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
    }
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

fn fsync_dir(dir: &Path) -> Result<(), SecretError> {
    #[cfg(unix)]
    {
        let file = File::open(dir).map_err(|source| SecretError::Io {
            reason: "open_secrets_dir",
            source,
        })?;
        file.sync_all().map_err(|source| SecretError::Io {
            reason: "fsync_secrets_dir",
            source,
        })?;
    }
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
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
}
