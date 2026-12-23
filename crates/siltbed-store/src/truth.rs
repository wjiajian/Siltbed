//! Connection management and schema initialization for `store.db` (the canonical truth store).

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use rusqlite::{Connection, ErrorCode, OpenFlags, Transaction, TransactionBehavior};
use siltbed_core::paths::SiltbedPaths;
use siltbed_core::redact::{
    RedactError, RedactionResult, RedactorConfig, redact, redact_with_config,
};
use uuid::Uuid;

use crate::backup::{
    create_private_empty_file, ensure_private_dir, has_sqlite_magic_header, parse_backup_filename,
    quarantine_store_files, safe_remove_regular_file, set_file_mode_0600, sqlite_immutable_uri,
    validate_existing_dir, validate_regular_file_in_dir, verify_required_meta,
};
use crate::{STORE_SCHEMA_VERSION, StoreError, assert_sqlite_version};

const MIGRATION_0001: &str = include_str!("../migrations/0001_init.sql");

/// Length in bytes of the CSPRNG-generated `tombstone_hmac_key` stored in `meta`.
pub(crate) const TOMBSTONE_HMAC_KEY_BYTES: usize = 32;

/// Total wall-clock budget for retrying `PRAGMA journal_mode = WAL` on concurrent open (§3.4, M1-61, M1-120).
const MAX_WAL_RETRY_DURATION: Duration = Duration::from_secs(5);

/// Default SQLite `busy_timeout` in milliseconds restored on every connection (§3.4, M1-120).
pub(crate) const DEFAULT_BUSY_TIMEOUT_MS: i64 = 5_000;

/// RAII guard suspending SQLite's internal `busy_timeout` during WAL switching so total
/// retry latency stays bounded within `MAX_WAL_RETRY_DURATION`, and unconditionally
/// restoring `DEFAULT_BUSY_TIMEOUT_MS` on both success and failure with `Drop` as a
/// second recovery attempt (§3.4, M1-120, M1-172).
struct BusyTimeoutGuard<F: FnMut(i64) -> Result<(), StoreError>> {
    set_timeout: F,
    restore_ms: i64,
    restored: bool,
}

impl<F: FnMut(i64) -> Result<(), StoreError>> BusyTimeoutGuard<F> {
    fn suspend(mut set_timeout: F, restore_ms: i64) -> Result<Self, StoreError> {
        set_timeout(0)?;
        Ok(Self {
            set_timeout,
            restore_ms,
            restored: false,
        })
    }

    fn restore_now(mut self) -> Result<(), StoreError> {
        (self.set_timeout)(self.restore_ms)?;
        self.restored = true;
        Ok(())
    }
}

impl<F: FnMut(i64) -> Result<(), StoreError>> Drop for BusyTimeoutGuard<F> {
    fn drop(&mut self) {
        if !self.restored {
            let _ = (self.set_timeout)(self.restore_ms);
        }
    }
}

/// Run `work` with `busy_timeout` suspended to 0, explicitly calling `restore_now` on
/// BOTH `Ok` and `Err` paths (leaving `Drop` as a second chance if the first restore fails),
/// and preferring the WAL error when both `work` and restore fail (§3.4, M1-172).
pub(crate) fn with_suspended_busy_timeout<F, W>(
    set_timeout: F,
    restore_ms: i64,
    work: W,
) -> Result<(), StoreError>
where
    F: FnMut(i64) -> Result<(), StoreError>,
    W: FnOnce() -> Result<(), StoreError>,
{
    let guard = BusyTimeoutGuard::suspend(set_timeout, restore_ms)?;
    let outcome = work();
    let restore_res = guard.restore_now();
    match (outcome, restore_res) {
        (Ok(()), Ok(())) => Ok(()),
        (Ok(()), Err(restore_err)) => Err(restore_err),
        (Err(work_err), _) => Err(work_err),
    }
}

/// Handle to the canonical truth database (`store.db`).
///
/// Raw SQLite connections are intentionally kept `pub(crate)` so callers outside
/// `siltbed-store` cannot bypass the L2 state machine, redaction, or audit invariants.
pub struct TruthStore {
    conn: Connection,
    redactor_override: Option<RedactorConfig>,
}

impl TruthStore {
    /// Open an existing `store.db` or initialize a brand-new one only when no prior
    /// usage traces exist (§3.11). Intended for daemon startup.
    pub fn open_or_init(paths: &SiltbedPaths) -> Result<Self, StoreError> {
        assert_sqlite_version()?;
        let root = paths.root();
        let root_exists = validate_existing_dir(root, "root_dir")?;
        let store_path = paths.store_db();

        let existing_meta = if root_exists {
            validate_regular_file_in_dir(root, &store_path, "store.db", "store_db")?
        } else {
            None
        };

        if let Some(ref meta) = existing_meta
            && meta.len() > 0
        {
            // Creating the store may have been cut off before its first commit.
            if is_store_blank(paths)? && !has_other_usage_traces(paths)? {
                return Self::create_and_init_store(paths, true);
            }
            return Self::open_existing_strict(paths);
        }

        if root_exists && has_usage_traces(paths)? {
            return Err(StoreError::StoreMissing);
        }

        Self::create_and_init_store(paths, existing_meta.is_some())
    }

    /// Explicitly initialize a brand-new `store.db`, refusing if `store.db` (or leftover
    /// WAL/SHM sidecar files) already exist (§3.11).
    pub fn init_new(paths: &SiltbedPaths) -> Result<Self, StoreError> {
        assert_sqlite_version()?;
        let root = paths.root();
        let root_exists = validate_existing_dir(root, "root_dir")?;

        if root_exists {
            let store_path = paths.store_db();
            match fs::symlink_metadata(&store_path) {
                Ok(_) => return Err(StoreError::StoreAlreadyExists),
                Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                Err(err) => return Err(StoreError::Io(err)),
            }
            for (sidecar, ctx) in [
                (paths.store_db_wal(), "store_db_wal"),
                (paths.store_db_shm(), "store_db_shm"),
            ] {
                match fs::symlink_metadata(&sidecar) {
                    Ok(meta) => {
                        if meta.file_type().is_symlink() || !meta.file_type().is_file() {
                            return Err(StoreError::UnsafePath { context: ctx });
                        }
                        return Err(StoreError::StoreAlreadyExists);
                    }
                    Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                    Err(err) => return Err(StoreError::Io(err)),
                }
            }
        }

        Self::create_and_init_store(paths, false)
    }

    /// Move `store.db`, `-wal`, and `-shm` into `<root>/quarantine/store-<now_ms>/` (§3.11).
    pub fn quarantine(paths: &SiltbedPaths, now_ms: i64) -> Result<PathBuf, StoreError> {
        quarantine_store_files(paths, now_ms)
    }

    /// Open (and migrate if needed) `store.db` at `path`.
    pub fn open(path: &Path) -> Result<Self, StoreError> {
        assert_sqlite_version()?;
        let conn = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_WRITE
                | OpenFlags::SQLITE_OPEN_CREATE
                | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .map_err(map_sqlite_err)?;
        Self::configure_and_migrate(conn, true)
    }

    /// Open a read-only connection to an existing `store.db` (e.g., for `silt doctor`).
    ///
    /// Applies the same safety PRAGMAs and rejects databases whose schema version
    /// exceeds `STORE_SCHEMA_VERSION` (§3.4, M1-53).
    pub fn open_read_only(path: &Path) -> Result<Self, StoreError> {
        assert_sqlite_version()?;
        let conn = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .map_err(map_sqlite_err)?;
        conn.pragma_update(None, "foreign_keys", "ON")
            .map_err(map_sqlite_err)?;
        conn.pragma_update(None, "secure_delete", "ON")
            .map_err(map_sqlite_err)?;
        keep_temp_data_in_memory(&conn)?;
        conn.pragma_update(None, "busy_timeout", DEFAULT_BUSY_TIMEOUT_MS)
            .map_err(map_sqlite_err)?;
        let current_version: u32 = conn
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .map_err(map_sqlite_err)?;
        if current_version > STORE_SCHEMA_VERSION {
            return Err(StoreError::UnsupportedSchemaVersion {
                found: current_version,
            });
        }
        Ok(Self {
            conn,
            redactor_override: None,
        })
    }

    /// Open an isolated in-memory truth store for unit tests.
    pub fn open_in_memory() -> Result<Self, StoreError> {
        assert_sqlite_version()?;
        let conn = Connection::open_in_memory().map_err(map_sqlite_err)?;
        Self::configure_and_migrate(conn, false)
    }

    fn open_existing_strict(paths: &SiltbedPaths) -> Result<Self, StoreError> {
        let store_path = paths.store_db();
        let wal_non_empty = is_wal_non_empty(paths)?;

        if !has_sqlite_magic_header(&store_path)? {
            return Err(StoreError::StoreCorrupt {
                reason: "sqlite_notadb",
            });
        }

        // Pre-check read-only before opening read-write so corrupt or future-version
        // databases are rejected without modifying files or creating WAL/SHM sidecars.
        {
            let probe = open_probe(&store_path, wal_non_empty)?;
            let probe_ver: u32 = probe
                .pragma_query_value(None, "user_version", |row| row.get(0))
                .map_err(map_sqlite_err)?;
            if probe_ver > STORE_SCHEMA_VERSION {
                return Err(StoreError::UnsupportedSchemaVersion { found: probe_ver });
            }
            if probe_ver == 0 {
                return Err(StoreError::StoreCorrupt {
                    reason: "schema_version_zero",
                });
            }
            let _ = verify_required_meta(&probe, probe_ver)?;
        }

        let conn = Connection::open_with_flags(
            &store_path,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .map_err(map_sqlite_err)?;
        conn.pragma_update(None, "foreign_keys", "ON")
            .map_err(map_sqlite_err)?;
        conn.pragma_update(None, "secure_delete", "ON")
            .map_err(map_sqlite_err)?;
        keep_temp_data_in_memory(&conn)?;
        conn.pragma_update(None, "busy_timeout", DEFAULT_BUSY_TIMEOUT_MS)
            .map_err(map_sqlite_err)?;
        ensure_wal_mode(&conn)?;
        conn.pragma_update(None, "synchronous", "FULL")
            .map_err(map_sqlite_err)?;

        let current_version: u32 = conn
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .map_err(map_sqlite_err)?;
        if current_version > STORE_SCHEMA_VERSION {
            return Err(StoreError::UnsupportedSchemaVersion {
                found: current_version,
            });
        }
        if current_version == 0 {
            return Err(StoreError::StoreCorrupt {
                reason: "schema_version_zero",
            });
        }
        let _ = verify_required_meta(&conn, current_version)?;

        Ok(Self {
            conn,
            redactor_override: None,
        })
    }

    fn create_and_init_store(
        paths: &SiltbedPaths,
        reuse_existing_empty_file: bool,
    ) -> Result<Self, StoreError> {
        let root = paths.root();
        ensure_private_dir(root, "root_dir")?;
        let store_path = paths.store_db();

        let created_fresh = if reuse_existing_empty_file {
            set_file_mode_0600(&store_path)?;
            false
        } else {
            match create_private_empty_file(&store_path) {
                Ok(file) => {
                    drop(file);
                    true
                }
                Err(StoreError::Io(err)) if err.kind() == io::ErrorKind::AlreadyExists => {
                    return Err(StoreError::StoreAlreadyExists);
                }
                Err(err) => return Err(err),
            }
        };

        let result = (|| {
            let conn = Connection::open_with_flags(
                &store_path,
                OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )
            .map_err(map_sqlite_err)?;
            Self::configure_and_migrate(conn, true)
        })();

        if result.is_err() && created_fresh {
            let _ = safe_remove_regular_file(root, &store_path, "store.db", "init_rollback");
            let _ = safe_remove_regular_file(
                root,
                &paths.store_db_wal(),
                "store.db-wal",
                "init_rollback",
            );
            let _ = safe_remove_regular_file(
                root,
                &paths.store_db_shm(),
                "store.db-shm",
                "init_rollback",
            );
        }

        result
    }

    fn configure_and_migrate(mut conn: Connection, enable_wal: bool) -> Result<Self, StoreError> {
        conn.pragma_update(None, "foreign_keys", "ON")
            .map_err(map_sqlite_err)?;
        conn.pragma_update(None, "secure_delete", "ON")
            .map_err(map_sqlite_err)?;
        keep_temp_data_in_memory(&conn)?;
        conn.pragma_update(None, "busy_timeout", DEFAULT_BUSY_TIMEOUT_MS)
            .map_err(map_sqlite_err)?;
        if enable_wal {
            ensure_wal_mode(&conn)?;
            conn.pragma_update(None, "synchronous", "FULL")
                .map_err(map_sqlite_err)?;
        }

        let current_version: u32 = conn
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .map_err(map_sqlite_err)?;
        if current_version > STORE_SCHEMA_VERSION {
            return Err(StoreError::UnsupportedSchemaVersion {
                found: current_version,
            });
        }
        if current_version == 0 {
            let mut hmac_key = [0u8; TOMBSTONE_HMAC_KEY_BYTES];
            getrandom::fill(&mut hmac_key)
                .map_err(|err| StoreError::RandomFailed(err.to_string()))?;

            // Acquire write lock via IMMEDIATE and re-read user_version inside the
            // transaction so concurrent first opens never race on DDL.
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(map_sqlite_err)?;
            let tx_version: u32 = tx
                .pragma_query_value(None, "user_version", |row| row.get(0))
                .map_err(map_sqlite_err)?;
            if tx_version > STORE_SCHEMA_VERSION {
                return Err(StoreError::UnsupportedSchemaVersion { found: tx_version });
            }
            if tx_version == 0 {
                tx.execute_batch(MIGRATION_0001).map_err(map_sqlite_err)?;
                let store_id = Uuid::now_v7().to_string();
                let device_id = Uuid::now_v7().to_string();
                tx.execute(
                    "INSERT INTO meta(key, value) VALUES
                        ('store_id', ?1),
                        ('store_epoch', 1),
                        ('device_id', ?2),
                        ('tombstone_hmac_key', ?3)",
                    rusqlite::params![store_id, device_id, hmac_key.as_slice()],
                )
                .map_err(map_sqlite_err)?;
                tx.pragma_update(None, "user_version", STORE_SCHEMA_VERSION)
                    .map_err(map_sqlite_err)?;
                tx.commit().map_err(map_sqlite_err)?;
            }
        }

        Ok(Self {
            conn,
            redactor_override: None,
        })
    }

    pub fn schema_version(&self) -> Result<u32, StoreError> {
        Ok(self
            .conn
            .pragma_query_value(None, "user_version", |row| row.get(0))?)
    }

    pub fn store_id(&self) -> Result<String, StoreError> {
        Ok(self
            .conn
            .query_row("SELECT value FROM meta WHERE key = 'store_id'", [], |r| {
                r.get(0)
            })?)
    }

    pub fn store_epoch(&self) -> Result<i64, StoreError> {
        Ok(self.conn.query_row(
            "SELECT value FROM meta WHERE key = 'store_epoch'",
            [],
            |r| r.get(0),
        )?)
    }

    pub fn device_id(&self) -> Result<String, StoreError> {
        Ok(self
            .conn
            .query_row("SELECT value FROM meta WHERE key = 'device_id'", [], |r| {
                r.get(0)
            })?)
    }

    /// Run `PRAGMA quick_check(1)` — intended for `silt doctor` and recovery, not hot startup.
    pub fn quick_check(&self) -> Result<bool, StoreError> {
        let status: String = self
            .conn
            .query_row("PRAGMA quick_check(1)", [], |r| r.get(0))
            .map_err(map_sqlite_err)?;
        Ok(status.eq_ignore_ascii_case("ok"))
    }

    pub(crate) fn redact_text(&self, text: &str) -> Result<RedactionResult, RedactError> {
        match self.redactor_override {
            Some(cfg) => redact_with_config(text, cfg),
            None => redact(text),
        }
    }

    #[cfg(test)]
    pub(crate) fn set_redactor_override(&mut self, config: Option<RedactorConfig>) {
        self.redactor_override = config;
    }

    pub(crate) fn connection(&self) -> &Connection {
        &self.conn
    }

    /// Begin an `IMMEDIATE` write transaction (§3.4, M1-51).
    pub(crate) fn write_tx(&mut self) -> Result<Transaction<'_>, StoreError> {
        Ok(self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?)
    }

    /// Write the WAL back and empty it. Returns `false` if another connection prevents that.
    pub(crate) fn checkpoint_wal_truncate(&self) -> Result<bool, StoreError> {
        truncate_wal(&self.conn)
    }
}

pub(crate) fn truncate_wal(conn: &Connection) -> Result<bool, StoreError> {
    // Without a WAL, as in memory, this does nothing and is never busy.
    let is_busy: bool = conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| row.get(0))?;
    Ok(!is_busy)
}

/// Holds an open `DEFERRED` read transaction on a SQLite connection and rolls it back on drop.
pub(crate) struct ReadSnapshotGuard<'a>(&'a Connection);

impl<'a> ReadSnapshotGuard<'a> {
    pub(crate) fn begin(conn: &'a Connection) -> Result<Self, StoreError> {
        conn.execute_batch("BEGIN DEFERRED")?;
        Ok(Self(conn))
    }
}

impl Drop for ReadSnapshotGuard<'_> {
    fn drop(&mut self) {
        let _ = self.0.execute_batch("ROLLBACK");
    }
}

/// SQLite otherwise writes statement journals and sort data, which repeat stored text, to files in
/// the system's temporary directory, where a hard delete never reaches them.
pub(crate) fn keep_temp_data_in_memory(conn: &Connection) -> Result<(), StoreError> {
    conn.pragma_update(None, "temp_store", "MEMORY")
        .map_err(map_sqlite_err)
}

/// Map SQLite corruption/not-a-database errors to [`StoreError::StoreCorrupt`].
pub(crate) fn map_sqlite_err(err: rusqlite::Error) -> StoreError {
    match &err {
        rusqlite::Error::SqliteFailure(ffi, _) => match ffi.code {
            ErrorCode::DatabaseCorrupt => StoreError::StoreCorrupt {
                reason: "sqlite_corrupt",
            },
            ErrorCode::NotADatabase => StoreError::StoreCorrupt {
                reason: "sqlite_notadb",
            },
            _ => StoreError::Sqlite(err),
        },
        _ => StoreError::Sqlite(err),
    }
}

/// Open the store read-only without leaving `-wal` or `-shm` files behind if it has none.
fn open_probe(store_path: &Path, wal_non_empty: bool) -> Result<Connection, StoreError> {
    let read_only = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let probe = if wal_non_empty {
        Connection::open_with_flags(store_path, read_only)
    } else {
        let uri = sqlite_immutable_uri(store_path)?;
        Connection::open_with_flags(&uri, read_only | OpenFlags::SQLITE_OPEN_URI)
    }
    .map_err(map_sqlite_err)?;
    probe
        .pragma_update(None, "busy_timeout", DEFAULT_BUSY_TIMEOUT_MS)
        .map_err(map_sqlite_err)?;
    Ok(probe)
}

fn is_wal_non_empty(paths: &SiltbedPaths) -> Result<bool, StoreError> {
    Ok(validate_regular_file_in_dir(
        paths.root(),
        &paths.store_db_wal(),
        "store.db-wal",
        "store_db_wal",
    )?
    .is_some_and(|meta| meta.len() > 0))
}

/// Whether `store.db` is a sound database in which nothing was ever committed.
fn is_store_blank(paths: &SiltbedPaths) -> Result<bool, StoreError> {
    let store_path = paths.store_db();
    if !has_sqlite_magic_header(&store_path)? {
        return Ok(false);
    }
    let probe = open_probe(&store_path, is_wal_non_empty(paths)?)?;
    let version: u32 = probe
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .map_err(map_sqlite_err)?;
    if version != 0 {
        return Ok(false);
    }
    let objects: i64 = probe
        .query_row("SELECT count(*) FROM sqlite_schema", [], |row| row.get(0))
        .map_err(map_sqlite_err)?;
    Ok(objects == 0)
}

/// Detect prior usage traces that forbid silently creating a fresh empty store (§3.11):
/// non-empty `store.db-wal`, `index.db`, any verified-name backup file, or any quarantine entry.
fn has_usage_traces(paths: &SiltbedPaths) -> Result<bool, StoreError> {
    Ok(is_wal_non_empty(paths)? || has_other_usage_traces(paths)?)
}

/// Usage traces outside `store.db` and its WAL.
fn has_other_usage_traces(paths: &SiltbedPaths) -> Result<bool, StoreError> {
    match fs::symlink_metadata(paths.index_db()) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.file_type().is_file() {
                return Err(StoreError::UnsafePath {
                    context: "index_db",
                });
            }
            return Ok(true);
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(StoreError::Io(err)),
    }

    let backups_dir = paths.backups_dir();
    if validate_existing_dir(&backups_dir, "backups_dir")? {
        for entry in fs::read_dir(&backups_dir)? {
            let entry = entry?;
            let raw_name = entry.file_name();
            let Some(name) = raw_name.to_str() else {
                continue;
            };
            if parse_backup_filename(name).is_none() {
                continue;
            }
            let path = backups_dir.join(name);
            match fs::symlink_metadata(&path) {
                Ok(meta) if !meta.file_type().is_symlink() && meta.file_type().is_file() => {
                    return Ok(true);
                }
                Ok(_) => {}
                Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                Err(err) => return Err(StoreError::Io(err)),
            }
        }
    }

    let quarantine_dir = paths.quarantine_dir();
    if validate_existing_dir(&quarantine_dir, "quarantine_dir")?
        && fs::read_dir(&quarantine_dir)?.next().is_some()
    {
        return Ok(true);
    }

    Ok(false)
}

/// Load the 32-byte CSPRNG `tombstone_hmac_key` from `meta` inside an active connection/tx.
pub(crate) fn load_tombstone_hmac_key(
    conn: &Connection,
) -> Result<[u8; TOMBSTONE_HMAC_KEY_BYTES], StoreError> {
    let raw: Vec<u8> = conn.query_row(
        "SELECT value FROM meta WHERE key = 'tombstone_hmac_key'",
        [],
        |r| r.get(0),
    )?;
    raw.try_into().map_err(|_| StoreError::CorruptData {
        context: "meta.tombstone_hmac_key",
    })
}

/// Enable WAL journal mode with bounded busy/lock retries (total <= 5 seconds including
/// SQLite's own lock waits), skipping the write PRAGMA if already in WAL mode and confirming
/// the final journal mode (§3.4, M1-61, M1-120).
///
/// Sets `busy_timeout = 0` for the duration of the switch and unconditionally restores
/// `busy_timeout = 5000` on both `Ok` and `Err`.
pub(crate) fn ensure_wal_mode(conn: &Connection) -> Result<(), StoreError> {
    with_suspended_busy_timeout(
        |ms| Ok(conn.pragma_update(None, "busy_timeout", ms)?),
        DEFAULT_BUSY_TIMEOUT_MS,
        || ensure_wal_mode_inner(conn),
    )
}

fn ensure_wal_mode_inner(conn: &Connection) -> Result<(), StoreError> {
    let started = Instant::now();
    let mut backoff_ms: u64 = 5;

    loop {
        let current_mode =
            match conn.pragma_query_value(None, "journal_mode", |row| row.get::<_, String>(0)) {
                Ok(mode) if mode.eq_ignore_ascii_case("wal") => return Ok(()),
                Ok(mode) => mode,
                Err(err) if is_busy_or_locked(&err) => {
                    if !backoff_if_budget_remains(&started, &mut backoff_ms) {
                        return Err(StoreError::Sqlite(err));
                    }
                    continue;
                }
                Err(err) => return Err(map_sqlite_err(err)),
            };

        // Re-check deadline before initiating the WAL switch PRAGMA.
        if started.elapsed() >= MAX_WAL_RETRY_DURATION {
            return Err(StoreError::WalModeFailed {
                actual: current_mode,
            });
        }

        match conn
            .pragma_update_and_check(None, "journal_mode", "WAL", |row| row.get::<_, String>(0))
        {
            Ok(mode) if mode.eq_ignore_ascii_case("wal") => return Ok(()),
            Ok(other) => {
                if !backoff_if_budget_remains(&started, &mut backoff_ms) {
                    return Err(StoreError::WalModeFailed { actual: other });
                }
            }
            Err(err) if is_busy_or_locked(&err) => {
                if !backoff_if_budget_remains(&started, &mut backoff_ms) {
                    return Err(StoreError::Sqlite(err));
                }
            }
            Err(err) => return Err(map_sqlite_err(err)),
        }
    }
}

pub(crate) fn is_busy_or_locked(err: &rusqlite::Error) -> bool {
    matches!(
        err,
        rusqlite::Error::SqliteFailure(ffi_err, _)
            if matches!(
                ffi_err.code,
                ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked
            )
    )
}

/// Sleep up to the next backoff step (bounded by remaining budget), then return `true`
/// ONLY if budget still remains for another SQLite call (§3.4, M1-130).
fn backoff_if_budget_remains(started: &Instant, backoff_ms: &mut u64) -> bool {
    let remaining = MAX_WAL_RETRY_DURATION.saturating_sub(started.elapsed());
    if remaining.is_zero() {
        return false;
    }
    let step = Duration::from_millis(*backoff_ms).min(remaining);
    std::thread::sleep(step);
    *backoff_ms = (*backoff_ms).saturating_add(5).min(50);
    started.elapsed() < MAX_WAL_RETRY_DURATION
}
