use std::path::{Path, PathBuf};

use thiserror::Error;

/// Environment variable overriding the default `~/.siltbed` home directory.
pub const SILTBED_HOME_ENV: &str = "SILTBED_HOME";

/// Conservative Unix Domain Socket path limit on macOS (`sizeof(sun_path) == 104`,
/// reserving room for the trailing NUL byte).
pub const MAX_UDS_PATH_BYTES: usize = 103;

#[derive(Debug, Error, PartialEq, Eq)]
pub enum PathError {
    #[error("unable to determine Siltbed home directory (set {SILTBED_HOME_ENV} or HOME)")]
    MissingHomeDir,
    #[error("{SILTBED_HOME_ENV} / HOME must be an absolute path: {path}")]
    RelativeHomeDir { path: String },
    #[error(
        "UDS socket path exceeds platform byte limit ({len} > {max}): {path}. \
         Set {SILTBED_HOME_ENV} to a shorter directory path."
    )]
    SocketPathTooLong {
        path: String,
        len: usize,
        max: usize,
    },
}

/// Pure layout specification for a Siltbed home directory (`~/.siltbed/` by default).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SiltbedPaths {
    root: PathBuf,
}

impl SiltbedPaths {
    pub fn from_root(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    /// Resolve paths purely from provided env values (keeping `siltbed-core` free of I/O).
    ///
    /// Rejects relative `SILTBED_HOME` / `HOME` values so child processes spawned with a changed
    /// working directory never re-interpret a relative root against itself.
    pub fn resolve_from_env(
        siltbed_home: Option<&str>,
        user_home: Option<&str>,
    ) -> Result<Self, PathError> {
        if let Some(custom) = siltbed_home
            && !custom.trim().is_empty()
        {
            let path = PathBuf::from(custom);
            if !path.is_absolute() {
                return Err(PathError::RelativeHomeDir {
                    path: custom.to_owned(),
                });
            }
            return Ok(Self::from_root(path));
        }
        let home = user_home
            .filter(|v| !v.trim().is_empty())
            .ok_or(PathError::MissingHomeDir)?;
        let home_path = Path::new(home);
        if !home_path.is_absolute() {
            return Err(PathError::RelativeHomeDir {
                path: home.to_owned(),
            });
        }
        Ok(Self::from_root(home_path.join(".siltbed")))
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn run_dir(&self) -> PathBuf {
        self.root.join("run")
    }

    /// Ephemeral working directories created when running local reflect engines (§10.4).
    pub fn reflect_run_dir(&self) -> PathBuf {
        self.run_dir().join("reflect")
    }

    pub fn backups_dir(&self) -> PathBuf {
        self.root.join("backups")
    }

    pub fn quarantine_dir(&self) -> PathBuf {
        self.root.join("quarantine")
    }

    pub fn evals_dir(&self) -> PathBuf {
        self.root.join("evals")
    }

    pub fn config_file(&self) -> PathBuf {
        self.root.join("config.toml")
    }

    /// Vector stores, one file for each `EmbedSpec`.
    pub fn vectors_dir(&self) -> PathBuf {
        self.root.join("vectors")
    }

    /// Embedding model files that the user downloaded.
    pub fn models_dir(&self) -> PathBuf {
        self.root.join("models")
    }

    /// Private API key files referenced by `config.toml` (`api_key = "file:<name>"`, §4.7).
    pub fn secrets_dir(&self) -> PathBuf {
        self.root.join("secrets")
    }

    /// Path to one named secret file under `<root>/secrets/<name>` (§4.7).
    pub fn secret_file(&self, name: &str) -> PathBuf {
        self.secrets_dir().join(name)
    }

    pub fn store_db(&self) -> PathBuf {
        self.root.join("store.db")
    }

    pub fn store_db_wal(&self) -> PathBuf {
        self.root.join("store.db-wal")
    }

    pub fn store_db_shm(&self) -> PathBuf {
        self.root.join("store.db-shm")
    }

    pub fn store_db_journal(&self) -> PathBuf {
        self.root.join("store.db-journal")
    }

    pub fn index_db(&self) -> PathBuf {
        self.root.join("index.db")
    }

    pub fn index_db_wal(&self) -> PathBuf {
        self.root.join("index.db-wal")
    }

    pub fn index_db_shm(&self) -> PathBuf {
        self.root.join("index.db-shm")
    }

    pub fn index_db_journal(&self) -> PathBuf {
        self.root.join("index.db-journal")
    }

    pub fn daemon_lock(&self) -> PathBuf {
        self.run_dir().join("memoryd.lock")
    }

    pub fn setup_lock(&self) -> PathBuf {
        self.run_dir().join("setup.lock")
    }

    pub fn daemon_socket(&self) -> PathBuf {
        self.run_dir().join("memoryd.sock")
    }

    /// Validate that the UDS socket path fits within macOS `sockaddr_un.sun_path`.
    pub fn validated_daemon_socket(&self) -> Result<PathBuf, PathError> {
        let sock = self.daemon_socket();
        let bytes = sock.as_os_str().as_encoded_bytes().len();
        if bytes > MAX_UDS_PATH_BYTES {
            return Err(PathError::SocketPathTooLong {
                path: sock.display().to_string(),
                len: bytes,
                max: MAX_UDS_PATH_BYTES,
            });
        }
        Ok(sock)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_override_before_default_home() {
        let p = SiltbedPaths::resolve_from_env(Some("/tmp/sb-test"), Some("/Users/alice")).unwrap();
        assert_eq!(p.root(), Path::new("/tmp/sb-test"));
        assert_eq!(p.store_db(), PathBuf::from("/tmp/sb-test/store.db"));
        assert_eq!(p.store_db_wal(), PathBuf::from("/tmp/sb-test/store.db-wal"));
        assert_eq!(p.store_db_shm(), PathBuf::from("/tmp/sb-test/store.db-shm"));
        assert_eq!(
            p.store_db_journal(),
            PathBuf::from("/tmp/sb-test/store.db-journal")
        );
        assert_eq!(p.index_db(), PathBuf::from("/tmp/sb-test/index.db"));
        assert_eq!(p.index_db_wal(), PathBuf::from("/tmp/sb-test/index.db-wal"));
        assert_eq!(p.index_db_shm(), PathBuf::from("/tmp/sb-test/index.db-shm"));
        assert_eq!(
            p.index_db_journal(),
            PathBuf::from("/tmp/sb-test/index.db-journal")
        );
        assert_eq!(p.backups_dir(), PathBuf::from("/tmp/sb-test/backups"));
        assert_eq!(p.quarantine_dir(), PathBuf::from("/tmp/sb-test/quarantine"));
        assert_eq!(
            p.daemon_socket(),
            PathBuf::from("/tmp/sb-test/run/memoryd.sock")
        );
    }

    #[test]
    fn rejects_overlong_uds_socket_path() {
        let long_root = format!("/tmp/{}", "a".repeat(100));
        let p = SiltbedPaths::from_root(long_root);
        assert!(matches!(
            p.validated_daemon_socket(),
            Err(PathError::SocketPathTooLong { .. })
        ));
    }

    #[test]
    fn rejects_relative_siltbed_home_and_home() {
        assert!(matches!(
            SiltbedPaths::resolve_from_env(Some("rel/siltbed"), Some("/Users/alice")),
            Err(PathError::RelativeHomeDir { .. })
        ));
        assert!(matches!(
            SiltbedPaths::resolve_from_env(None, Some("relative-home")),
            Err(PathError::RelativeHomeDir { .. })
        ));
    }
}
