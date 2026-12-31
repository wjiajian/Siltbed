//! Connection management and schema initialization for `store.db` (the canonical truth store).

use std::ffi::c_int;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use rusqlite::{
    Connection, ErrorCode, OpenFlags, OptionalExtension, Transaction, TransactionBehavior, ffi,
    params,
};
use siltbed_core::api::human::{
    AccessPolicy, EmbeddingConsent, EmbeddingConsentState, HumanEmbeddingConsentSetRequest,
    SourceSetting,
};
use siltbed_core::ids::SessionId;
use siltbed_core::model::{AgentAccessMode, SourceProvider};
use siltbed_core::paths::SiltbedPaths;
use siltbed_core::redact::{
    RedactError, RedactionResult, RedactorConfig, redact, redact_with_config,
};
use siltbed_core::reflect::{
    ReflectAbortReason, ReflectCandidatesRequest, ReflectCandidatesResponse, ReflectConsent,
    ReflectConsentSetRequest, ReflectConsentState, ReflectConsentValidationError,
    ReflectMaterialOutcome, ReflectMaterialRequest, ReflectSessionRecord, ReflectStatusCounts,
    ReflectStatusCountsRequest, WriteReflectProposalsOutcome, WriteReflectProposalsRequest,
};
use uuid::Uuid;

use crate::backup::{
    BackupOutcome, STORE_FILE_NAMES, STORE_SIDECAR_NAMES, SqliteHeader, create_backup,
    create_private_empty_file, ensure_private_dir, op_fsync_dir, parse_backup_filename,
    quarantine_store_files, read_sqlite_header, reconcile_quarantine, safe_remove_regular_file,
    same_file_identity, set_file_mode_0600, sqlite_immutable_uri, validate_existing_dir,
    validate_regular_file_in_dir, verify_required_meta,
};
use crate::purge::{check_purged_content, check_wal_keeps_purges};
use crate::vectors::parse_vector_store_filename;
use crate::wal_check::verify_wal;
use crate::{STORE_SCHEMA_VERSION, StoreError, assert_sqlite_version};

const MIGRATION_0001: &str = include_str!("../migrations/0001_init.sql");
const MIGRATION_0002: &str = include_str!("../migrations/0002_memory_imports.sql");
const MIGRATION_0003: &str = include_str!("../migrations/0003_access_policy.sql");
const MIGRATION_0004: &str = include_str!("../migrations/0004_embedding_consent.sql");
const MIGRATION_0005: &str = include_str!("../migrations/0005_source_settings.sql");
const MIGRATION_0006: &str = include_str!("../migrations/0006_reflect.sql");

/// Ordered schema migration scripts; index `i` upgrades from schema version `i` to `i + 1`.
const MIGRATIONS: [&str; STORE_SCHEMA_VERSION as usize] = [
    MIGRATION_0001,
    MIGRATION_0002,
    MIGRATION_0003,
    MIGRATION_0004,
    MIGRATION_0005,
    MIGRATION_0006,
];

/// Length in bytes of the CSPRNG-generated `tombstone_hmac_key` stored in `meta`.
pub(crate) const TOMBSTONE_HMAC_KEY_BYTES: usize = 32;

/// Length in bytes of `change_log.nonce` (§3.7, §3.9).
pub(crate) const CHANGE_LOG_NONCE_BYTES: usize = 16;

/// A row of `change_log`: its `seq` and `nonce`, or `(0, [])` before the first change.
pub(crate) type ChangePosition = (i64, Vec<u8>);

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

/// Which store an index belongs to (§3.7).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoreIdentity {
    pub store_id: String,
    pub store_epoch: i64,
}

/// Handle to the canonical truth database (`store.db`).
///
/// Raw SQLite connections are intentionally kept `pub(crate)` so callers outside
/// `siltbed-store` cannot bypass the L2 state machine, redaction, or audit invariants.
pub struct TruthStore {
    conn: Connection,
    redactor_override: Option<RedactorConfig>,
    pub(crate) pending_verify: Option<crate::verify::PendingVerification>,
    /// True only after `verify_changed_events` has completed (`more == false`) with no
    /// subsequent `ingest_batch` or `finish_attribution` starting a new round (§3.9).
    pub(crate) is_round_verified: bool,
    #[cfg(test)]
    pub(crate) verify_limits: crate::verify::VerifyLimits,
}

impl TruthStore {
    /// Open an existing `store.db` or initialize a brand-new one only when no prior
    /// usage traces exist (§3.11). Uses timestamp `0` if a pre-upgrade backup is needed;
    /// callers with a clock (such as `memoryd`) should use [`Self::open_or_init_at`].
    pub fn open_or_init(paths: &SiltbedPaths) -> Result<Self, StoreError> {
        Self::open_or_init_at(paths, 0)
    }

    /// Open an existing `store.db` (backing up with `now_ms` before upgrading an older schema
    /// version per §2.2) or initialize a brand-new one only when no prior usage traces exist
    /// (§3.11). Intended for daemon startup.
    pub fn open_or_init_at(paths: &SiltbedPaths, now_ms: i64) -> Result<Self, StoreError> {
        assert_sqlite_version()?;
        let root = paths.root();
        let root_exists = validate_existing_dir(root, "root_dir")?;
        if root_exists {
            let _ = reconcile_quarantine(paths)?;
        }
        let store_path = paths.store_db();

        let existing_meta = if root_exists {
            for name in STORE_SIDECAR_NAMES {
                let _ = validate_regular_file_in_dir(root, &root.join(name), name, "store_file")?;
            }
            validate_regular_file_in_dir(root, &store_path, "store.db", "store_db")?
        } else {
            None
        };

        if let Some(ref meta) = existing_meta
            && meta.len() > 0
        {
            let page_size = match read_sqlite_header(&store_path)? {
                SqliteHeader::Valid { page_size } => page_size,
                SqliteHeader::NotADatabase => {
                    return Err(StoreError::StoreCorrupt {
                        reason: "sqlite_notadb",
                    });
                }
                SqliteHeader::InvalidPageSize => {
                    return Err(StoreError::StoreCorrupt {
                        reason: "sqlite_corrupt",
                    });
                }
            };
            let wal_non_empty = is_wal_non_empty(paths)?;
            if wal_non_empty {
                verify_wal(&paths.store_db_wal(), page_size)?;
            }
            if is_store_blank(&store_path, wal_non_empty)? {
                if has_other_usage_traces(paths)? {
                    return Err(StoreError::StoreMissing);
                }
                // Creating the store was cut off before its first commit.
                return Self::create_and_init_store(paths, true);
            }
            return Self::open_existing_strict(paths, &store_path, wal_non_empty, now_ms);
        }

        if root_exists && has_usage_traces(paths)? {
            return Err(StoreError::StoreMissing);
        }

        Self::create_and_init_store(paths, existing_meta.is_some())
    }

    /// Explicitly initialize a brand-new `store.db`, refusing if `store.db` (or leftover
    /// WAL/SHM/journal sidecar files) already exist (§3.11).
    pub fn init_new(paths: &SiltbedPaths) -> Result<Self, StoreError> {
        assert_sqlite_version()?;
        let root = paths.root();
        let root_exists = validate_existing_dir(root, "root_dir")?;

        if root_exists {
            let _ = reconcile_quarantine(paths)?;
            for name in STORE_FILE_NAMES {
                match fs::symlink_metadata(root.join(name)) {
                    Ok(meta) => {
                        if meta.file_type().is_symlink() || !meta.file_type().is_file() {
                            return Err(StoreError::UnsafePath {
                                context: "store_file",
                            });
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

    /// Move `store.db`, `-wal`, `-shm`, and `-journal` into `<root>/quarantine/store-<now_ms>/` (§3.11).
    pub fn quarantine(paths: &SiltbedPaths, now_ms: i64) -> Result<PathBuf, StoreError> {
        quarantine_store_files(paths, now_ms)
    }

    /// Open (and migrate if needed) `store.db` at `path`.
    pub fn open(path: &Path) -> Result<Self, StoreError> {
        assert_sqlite_version()?;
        let conn = open_connection(
            path,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE,
        )
        .map_err(map_sqlite_err)?;
        Self::migrate(conn, true)
    }

    /// Open a read-only connection to an existing `store.db` (e.g., for `silt doctor`).
    ///
    /// Applies the same safety PRAGMAs and rejects databases whose schema version
    /// exceeds `STORE_SCHEMA_VERSION` (§3.4, M1-53).
    pub fn open_read_only(path: &Path) -> Result<Self, StoreError> {
        assert_sqlite_version()?;
        let conn =
            open_connection(path, OpenFlags::SQLITE_OPEN_READ_ONLY).map_err(map_sqlite_err)?;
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
            pending_verify: None,
            is_round_verified: false,
            #[cfg(test)]
            verify_limits: crate::verify::VerifyLimits::default(),
        })
    }

    /// Open an isolated in-memory truth store for unit tests.
    pub fn open_in_memory() -> Result<Self, StoreError> {
        assert_sqlite_version()?;
        let conn = Connection::open_in_memory().map_err(map_sqlite_err)?;
        configure_connection(&conn).map_err(map_sqlite_err)?;
        Self::migrate(conn, false)
    }

    fn from_conn(conn: Connection) -> Self {
        Self {
            conn,
            redactor_override: None,
            pending_verify: None,
            is_round_verified: false,
            #[cfg(test)]
            verify_limits: crate::verify::VerifyLimits::default(),
        }
    }

    fn open_existing_strict(
        paths: &SiltbedPaths,
        store_path: &Path,
        wal_non_empty: bool,
        now_ms: i64,
    ) -> Result<Self, StoreError> {
        // Pre-check read-only before opening read-write so corrupt, future-version, or
        // un-backupable older-schema databases are rejected without modifying files.
        {
            let probe = open_probe(store_path, wal_non_empty)?;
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
            // Closing a writable connection writes the WAL back into the main file, so a WAL that
            // brings deleted content back has to be found before there is one.
            if wal_non_empty {
                check_wal_keeps_purges(&probe, store_path)?;
                check_purged_content(&probe)?;
            }
            if probe_ver < STORE_SCHEMA_VERSION {
                // Create a verified formal backup before upgrading an existing older database (§2.2).
                let probe_store = Self::from_conn(probe);
                match create_backup(&probe_store, paths, now_ms)? {
                    BackupOutcome::Created(_) => {}
                    BackupOutcome::SourceCorrupt => {
                        return Err(StoreError::StoreCorrupt {
                            reason: "upgrade_backup_source_corrupt",
                        });
                    }
                }
            }
        }

        let mut conn = open_connection(store_path, OpenFlags::SQLITE_OPEN_READ_WRITE)
            .map_err(map_sqlite_err)?;
        configure_truth_wal_durability(&conn)?;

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

        if current_version < STORE_SCHEMA_VERSION {
            upgrade_existing_in_tx(&mut conn)?;
        }

        Ok(Self::from_conn(conn))
    }

    fn create_and_init_store(
        paths: &SiltbedPaths,
        reuse_existing_empty_file: bool,
    ) -> Result<Self, StoreError> {
        let root = paths.root();
        let _ = ensure_private_dir(root, "root_dir")?;
        // An old WAL that has just been removed must not come back next to the new store after a
        // power failure.
        op_fsync_dir(root)?;
        let store_path = paths.store_db();

        let created_fresh = if reuse_existing_empty_file {
            set_file_mode_0600(&store_path)?;
            false
        } else {
            match create_private_empty_file(&store_path) {
                Ok(file) => {
                    drop(file);
                    // Sync the new `store.db` directory entry before SQLite commits the schema,
                    // so a power failure after init (or after a retry opens it) cannot lose the
                    // database file.
                    op_fsync_dir(root)?;
                    true
                }
                Err(StoreError::Io(err)) if err.kind() == io::ErrorKind::AlreadyExists => {
                    return Err(StoreError::StoreAlreadyExists);
                }
                Err(err) => return Err(err),
            }
        };

        let result = (|| {
            let conn = open_connection(&store_path, OpenFlags::SQLITE_OPEN_READ_WRITE)
                .map_err(map_sqlite_err)?;
            Self::migrate(conn, true)
        })();

        if result.is_err() && created_fresh {
            for name in STORE_FILE_NAMES {
                let _ = safe_remove_regular_file(root, &root.join(name), name, "init_rollback");
            }
        }

        result
    }

    fn migrate(mut conn: Connection, enable_wal: bool) -> Result<Self, StoreError> {
        if enable_wal {
            configure_truth_wal_durability(&conn)?;
        }

        let current_version: u32 = conn
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .map_err(map_sqlite_err)?;
        if current_version > STORE_SCHEMA_VERSION {
            return Err(StoreError::UnsupportedSchemaVersion {
                found: current_version,
            });
        }
        if current_version < STORE_SCHEMA_VERSION {
            let mut hmac_key = [0u8; TOMBSTONE_HMAC_KEY_BYTES];
            if current_version == 0 {
                getrandom::fill(&mut hmac_key)
                    .map_err(|err| StoreError::RandomFailed(err.to_string()))?;
            }

            // Acquire write lock via IMMEDIATE and re-read user_version inside the
            // transaction so concurrent opens never race on DDL (§2.2, §3.4).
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
                        ('tombstone_hmac_key', ?3),
                        ('tombstone_count', 0)",
                    rusqlite::params![store_id, device_id, hmac_key.as_slice()],
                )
                .map_err(map_sqlite_err)?;
                apply_migrations_from(&tx, 1)?;
                tx.pragma_update(None, "user_version", STORE_SCHEMA_VERSION)
                    .map_err(map_sqlite_err)?;
                tx.commit().map_err(map_sqlite_err)?;
            } else if tx_version < STORE_SCHEMA_VERSION {
                apply_migrations_from(&tx, tx_version)?;
                tx.pragma_update(None, "user_version", STORE_SCHEMA_VERSION)
                    .map_err(map_sqlite_err)?;
                tx.commit().map_err(map_sqlite_err)?;
            }
        }

        Ok(Self::from_conn(conn))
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

    /// What [`IndexStore::open`](crate::IndexStore::open) checks an index against.
    pub fn identity(&self) -> Result<StoreIdentity, StoreError> {
        Ok(StoreIdentity {
            store_id: self.store_id()?,
            store_epoch: self.store_epoch()?,
        })
    }

    pub fn max_change_seq(&self) -> Result<i64, StoreError> {
        Ok(self
            .conn
            .query_row("SELECT COALESCE(MAX(seq), 0) FROM change_log", [], |r| {
                r.get(0)
            })?)
    }

    /// Read the persisted global access policy (§3.5).
    ///
    /// Read-only connections to un-upgraded v1/v2 stores return the pre-v3 default (`full`,
    /// `require_terminal = false`) without modifying the database.
    pub fn access_policy(&self) -> Result<AccessPolicy, StoreError> {
        let ver = self.schema_version()?;
        if ver < 3 {
            return Ok(AccessPolicy::default_full());
        }
        read_access_policy_in_conn(&self.conn)
    }

    /// Update the persisted global access policy atomically in an `IMMEDIATE` transaction (§3.5).
    pub fn set_access_policy(
        &mut self,
        agent_mode: Option<AgentAccessMode>,
        require_terminal: Option<bool>,
        now_ms: i64,
    ) -> Result<AccessPolicy, StoreError> {
        let tx = self.write_tx()?;
        let current = match read_access_policy_in_conn(&tx) {
            Ok(policy) => policy,
            Err(StoreError::StoreCorrupt {
                reason: "missing_access_policy",
            }) => AccessPolicy::fail_closed(),
            Err(err) => return Err(err),
        };
        let next = AccessPolicy {
            agent_mode: agent_mode.unwrap_or(current.agent_mode),
            require_terminal: require_terminal.unwrap_or(current.require_terminal),
            updated_at: now_ms,
        };
        write_access_policy_in_tx(&tx, next)?;
        tx.commit().map_err(map_sqlite_err)?;
        Ok(next)
    }

    /// Read the persisted remote embedding egress consent state (§4.7).
    ///
    /// Read-only connections to un-upgraded v1–v3 stores report no active consent (`revision = 0`).
    pub fn embedding_consent(&self) -> Result<EmbeddingConsentState, StoreError> {
        let ver = self.schema_version()?;
        if ver < 4 {
            return Ok(EmbeddingConsentState {
                active: None,
                revision: 0,
            });
        }
        let _snap = ReadSnapshotGuard::begin(&self.conn)?;
        crate::egress::read_embedding_consent_in_conn(&self.conn)
    }

    /// Grant or atomically replace remote embedding egress consent (§4.7).
    pub fn set_embedding_consent(
        &mut self,
        req: &HumanEmbeddingConsentSetRequest,
        now_ms: i64,
    ) -> Result<EmbeddingConsent, crate::egress::ConsentValidationError> {
        let tx = self
            .write_tx()
            .map_err(|err| crate::egress::ConsentValidationError::Store(err.to_string()))?;
        let consent = crate::egress::set_embedding_consent_in_tx(&tx, req, now_ms)?;
        tx.commit()
            .map_err(|err| crate::egress::ConsentValidationError::Store(err.to_string()))?;
        Ok(consent)
    }

    /// Revoke any active remote embedding egress consent and increment `revision` (§4.7).
    pub fn revoke_embedding_consent(
        &mut self,
        _now_ms: i64,
    ) -> Result<EmbeddingConsentState, StoreError> {
        let tx = self.write_tx()?;
        let current_rev: i64 = tx
            .query_row(
                "SELECT revision FROM embedding_consent WHERE singleton = 1",
                [],
                |r| r.get(0),
            )
            .optional()
            .map_err(map_sqlite_err)?
            .unwrap_or(0);
        let next_rev = current_rev.checked_add(1).ok_or(StoreError::CorruptData {
            context: "embedding_consent.revision",
        })?;
        crate::egress::write_voided_embedding_consent_in_tx(&tx, next_rev)?;
        tx.commit().map_err(map_sqlite_err)?;
        Ok(EmbeddingConsentState {
            active: None,
            revision: next_rev,
        })
    }

    /// Read the persisted background reflection consent state (`docs/REFLECT_PLAN.md` §10.1).
    ///
    /// Read-only connections to un-upgraded v1–v5 stores report no active consent (`revision = 0`).
    pub fn reflect_consent(&self) -> Result<ReflectConsentState, StoreError> {
        let ver = self.schema_version()?;
        if ver < 6 {
            return Ok(ReflectConsentState {
                active: None,
                revision: 0,
            });
        }
        let _snap = ReadSnapshotGuard::begin(&self.conn)?;
        crate::reflect::read_reflect_consent_in_conn(&self.conn)
    }

    /// Grant or atomically replace background reflection consent (§10.1).
    pub fn set_reflect_consent(
        &mut self,
        req: &ReflectConsentSetRequest,
        now_ms: i64,
    ) -> Result<ReflectConsent, ReflectConsentValidationError> {
        let tx = self
            .write_tx()
            .map_err(|err| ReflectConsentValidationError::Store(err.to_string()))?;
        let consent = crate::reflect::set_reflect_consent_in_tx(&tx, req, now_ms)?;
        tx.commit()
            .map_err(|err| ReflectConsentValidationError::Store(err.to_string()))?;
        Ok(consent)
    }

    /// Revoke any active background reflection consent and increment `revision` (§10.1).
    pub fn revoke_reflect_consent(
        &mut self,
        _now_ms: i64,
    ) -> Result<ReflectConsentState, StoreError> {
        let tx = self.write_tx()?;
        let current_rev: i64 = tx
            .query_row(
                "SELECT revision FROM reflect_consent WHERE singleton = 1",
                [],
                |r| r.get(0),
            )
            .optional()
            .map_err(map_sqlite_err)?
            .unwrap_or(0);
        let next_rev = current_rev.checked_add(1).ok_or(StoreError::CorruptData {
            context: "reflect_consent.revision",
        })?;
        crate::reflect::write_voided_reflect_consent_in_tx(&tx, next_rev)?;
        tx.commit().map_err(map_sqlite_err)?;
        Ok(ReflectConsentState {
            active: None,
            revision: next_rev,
        })
    }

    /// Select sessions eligible for background reflection (`docs/REFLECT_PLAN.md` §3, §10.3).
    pub fn list_reflect_candidates(
        &self,
        req: &ReflectCandidatesRequest,
    ) -> Result<ReflectCandidatesResponse, StoreError> {
        let ver = self.schema_version()?;
        if ver < 6 {
            return Ok(ReflectCandidatesResponse {
                consent_revision: 0,
                candidates: Vec::new(),
            });
        }
        let _snap = ReadSnapshotGuard::begin(&self.conn)?;
        crate::reflect::list_reflect_candidates_in_conn(&self.conn, self.redactor_override, req)
    }

    /// Assemble sanitized, bounded reflection material for one session (`docs/REFLECT_PLAN.md` §3, §10.3).
    pub fn load_reflect_material(
        &self,
        req: &ReflectMaterialRequest,
    ) -> Result<ReflectMaterialOutcome, StoreError> {
        let ver = self.schema_version()?;
        if ver < 6 {
            return Ok(ReflectMaterialOutcome::Aborted(
                ReflectAbortReason::NoConsent,
            ));
        }
        let _snap = ReadSnapshotGuard::begin(&self.conn)?;
        crate::reflect::load_reflect_material_in_conn(&self.conn, self.redactor_override, req)
    }

    /// Atomically re-verify consent/session/project/events/quotes and persist background
    /// reflection proposals inside one `IMMEDIATE` transaction (`docs/REFLECT_PLAN.md` §10.2).
    pub fn write_reflect_proposals(
        &mut self,
        req: &WriteReflectProposalsRequest,
        now_ms: i64,
    ) -> Result<WriteReflectProposalsOutcome, StoreError> {
        let redactor_override = self.redactor_override;
        let tx = self.write_tx()?;
        let outcome =
            crate::reflect::write_reflect_proposals_in_tx(&tx, redactor_override, req, now_ms)?;
        if matches!(outcome, WriteReflectProposalsOutcome::Committed(_)) {
            tx.commit().map_err(map_sqlite_err)?;
        }
        Ok(outcome)
    }

    /// Record a per-session reflection failure (`bad_output` / `exit_failed`) without clearing
    /// `blocked` state (`docs/REFLECT_PLAN.md` §10.1, §10.5).
    pub fn record_reflect_session_failure(
        &mut self,
        session_id: &SessionId,
        error_code: &str,
        now_ms: i64,
    ) -> Result<Option<ReflectSessionRecord>, StoreError> {
        let tx = self.write_tx()?;
        let record = crate::reflect::record_reflect_session_failure_in_tx(
            &tx, session_id, error_code, now_ms,
        )?;
        if record.is_some() {
            tx.commit().map_err(map_sqlite_err)?;
        }
        Ok(record)
    }

    /// Read one session's persisted `reflect_sessions` record, if any (`docs/REFLECT_PLAN.md` §10.1).
    pub fn reflect_session(
        &self,
        session_id: &SessionId,
    ) -> Result<Option<ReflectSessionRecord>, StoreError> {
        let ver = self.schema_version()?;
        if ver < 6 {
            return Ok(None);
        }
        let _snap = ReadSnapshotGuard::begin(&self.conn)?;
        crate::reflect::load_reflect_session_in_conn(&self.conn, session_id.as_str())
    }

    /// Pure-count reflection status snapshot (zero titles/bodies, `docs/REFLECT_PLAN.md` §4, §10.5).
    pub fn reflect_status_counts(
        &self,
        req: &ReflectStatusCountsRequest,
    ) -> Result<ReflectStatusCounts, StoreError> {
        let ver = self.schema_version()?;
        if ver < 6 {
            return Ok(ReflectStatusCounts::default());
        }
        let _snap = ReadSnapshotGuard::begin(&self.conn)?;
        crate::reflect::reflect_status_counts_in_conn(&self.conn, self.redactor_override, req)
    }

    /// Fast pre-chunk preflight check verifying consent, `engine_id`, access mode, session state,
    /// and project egress eligibility (§10.5).
    pub fn verify_reflect_preflight(
        &self,
        session_id: &SessionId,
        expected_consent_revision: i64,
        expected_engine_id: &str,
        reflect_run_dir: Option<&str>,
    ) -> Result<Result<(), ReflectAbortReason>, StoreError> {
        let ver = self.schema_version()?;
        if ver < 6 {
            return Ok(Err(ReflectAbortReason::NoConsent));
        }
        let _snap = ReadSnapshotGuard::begin(&self.conn)?;
        crate::reflect::verify_reflect_preflight_in_conn(
            &self.conn,
            session_id,
            expected_consent_revision,
            expected_engine_id,
            reflect_run_dir,
        )
    }

    /// Earliest timestamp (`last_event_at + quiet_ms`) when an otherwise-eligible session finishes
    /// its quiet period (§10.5).
    pub fn next_quiet_reflect_session_at(
        &self,
        req: &ReflectCandidatesRequest,
        allowed_engine_ids: &std::collections::HashMap<SourceProvider, String>,
    ) -> Result<Option<i64>, StoreError> {
        let ver = self.schema_version()?;
        if ver < 6 {
            return Ok(None);
        }
        let _snap = ReadSnapshotGuard::begin(&self.conn)?;
        crate::reflect::next_quiet_reflect_session_at_in_conn(
            &self.conn,
            self.redactor_override,
            req,
            allowed_engine_ids,
        )
    }

    /// Preview session count, character count, and per-project third-party session counts for a
    /// candidate background reflection consent (§10.6).
    #[allow(clippy::too_many_arguments)]
    pub fn preview_reflect_scope(
        &self,
        providers: &std::collections::HashSet<SourceProvider>,
        additional_party_providers: &std::collections::HashSet<SourceProvider>,
        allowed_projects: &std::collections::BTreeSet<String>,
        include_backlog: bool,
        cutoff_ms: i64,
        max_session_failures: u32,
        reflect_run_dir: Option<&str>,
    ) -> Result<crate::reflect::ReflectPreviewScopeStats, StoreError> {
        let ver = self.schema_version()?;
        if ver < 6 {
            return Ok(crate::reflect::ReflectPreviewScopeStats::default());
        }
        let _snap = ReadSnapshotGuard::begin(&self.conn)?;
        crate::reflect::preview_reflect_scope_in_conn(
            &self.conn,
            self.redactor_override,
            providers,
            additional_party_providers,
            allowed_projects,
            include_backlog,
            cutoff_ms,
            max_session_failures,
            reflect_run_dir,
        )
    }

    /// Read persisted conversation source settings for all built-in providers (§8.2).
    ///
    /// Missing rows return defaults (`enabled = true`, `root_dir = None`). Unreadable or corrupt
    /// `source_settings` tables on schema v5+ stores always return `Err`, never defaults.
    /// Read-only connections to un-upgraded v1–v4 stores return defaults without modifying the DB.
    pub fn source_settings(&self) -> Result<Vec<SourceSetting>, StoreError> {
        let ver = self.schema_version()?;
        if ver < 5 {
            return Ok(default_source_settings());
        }
        let _snap = ReadSnapshotGuard::begin(&self.conn)?;
        read_source_settings_in_conn(&self.conn)
    }

    /// Check whether `provider` is enabled in `source_settings` (§8.2, §8.3).
    ///
    /// Reads the entire `source_settings` table so any corruption fails closed (`Err`), and
    /// rejects unknown provider names.
    pub fn is_source_enabled(&self, provider: &str) -> Result<bool, StoreError> {
        let parsed: SourceProvider = crate::parse_stored(provider, "source_settings.provider")?;
        let settings = self.source_settings()?;
        Ok(settings
            .iter()
            .find(|s| s.provider == parsed.as_str())
            .is_some_and(|s| s.enabled))
    }

    /// Check whether `provider` is enabled and still configured with `expected_root_dir` in
    /// `source_settings` (§8.3, §8.4).
    ///
    /// Reads the entire `source_settings` table so any corruption fails closed (`Err`), and
    /// rejects unknown provider names.
    pub fn is_source_active_with_root(
        &self,
        provider: &str,
        expected_root_dir: Option<&str>,
    ) -> Result<bool, StoreError> {
        let parsed: SourceProvider = crate::parse_stored(provider, "source_settings.provider")?;
        let settings = self.source_settings()?;
        Ok(settings
            .iter()
            .find(|s| s.provider == parsed.as_str())
            .is_some_and(|s| s.enabled && s.root_dir.as_deref() == expected_root_dir))
    }

    /// Update one provider's source setting atomically inside an `IMMEDIATE` transaction (§8.2).
    ///
    /// `compute` receives the complete current settings snapshot and returns either the updated
    /// [`SourceSetting`] to persist or a caller-defined validation error (rolling back cleanly).
    pub fn update_source_setting_atomic<E, F>(
        &mut self,
        compute: F,
    ) -> Result<Result<(SourceSetting, Vec<SourceSetting>), E>, StoreError>
    where
        F: FnOnce(&[SourceSetting]) -> Result<SourceSetting, E>,
    {
        let tx = self.write_tx()?;
        let mut current = read_source_settings_in_conn(&tx)?;
        let next = match compute(&current) {
            Ok(next) => next,
            Err(err) => {
                tx.rollback().map_err(map_sqlite_err)?;
                return Ok(Err(err));
            }
        };
        write_source_setting_in_tx(&tx, &next)?;
        for item in &mut current {
            if item.provider == next.provider {
                *item = next.clone();
            }
        }
        tx.commit().map_err(map_sqlite_err)?;
        Ok(Ok((next, current)))
    }

    /// Directly set one source's `enabled` and/or `root_dir` in an `IMMEDIATE` transaction.
    pub fn set_source_setting(
        &mut self,
        provider: SourceProvider,
        enabled: Option<bool>,
        root_dir: Option<Option<&str>>,
        now_ms: i64,
    ) -> Result<SourceSetting, StoreError> {
        if let Some(Some(dir)) = root_dir
            && !is_valid_stored_root_dir(dir)
        {
            return Err(StoreError::UnsafePath {
                context: "source_settings.root_dir",
            });
        }
        let tx = self.write_tx()?;
        let current = read_source_settings_in_conn(&tx)?;
        let existing = current
            .into_iter()
            .find(|s| s.provider == provider.as_str())
            .unwrap_or_else(|| SourceSetting::default_for(provider.as_str()));
        let next = SourceSetting {
            provider: provider.as_str().to_owned(),
            enabled: enabled.unwrap_or(existing.enabled),
            root_dir: match root_dir {
                Some(opt) => opt.map(str::to_owned),
                None => existing.root_dir,
            },
            updated_at: now_ms,
        };
        write_source_setting_in_tx(&tx, &next)?;
        tx.commit().map_err(map_sqlite_err)?;
        Ok(next)
    }

    pub fn device_id(&self) -> Result<String, StoreError> {
        Ok(self
            .conn
            .query_row("SELECT value FROM meta WHERE key = 'device_id'", [], |r| {
                r.get(0)
            })?)
    }

    /// Reads the whole database. Unlike `quick_check`, this also finds an index that does not agree
    /// with its table (§3.11).
    pub fn integrity_check(&self) -> Result<bool, StoreError> {
        forget_clean_pages(&self.conn)?;
        integrity_check_conn(&self.conn)
    }

    pub(crate) fn redact_text(&self, text: &str) -> Result<RedactionResult, RedactError> {
        redact_text_with(self.redactor_override, text)
    }

    #[cfg(test)]
    pub(crate) fn set_redactor_override(&mut self, config: Option<RedactorConfig>) {
        self.redactor_override = config;
    }

    #[cfg(test)]
    pub(crate) fn set_verify_page_sizes(&mut self, max_enum_events: usize, max_process: usize) {
        self.verify_limits = crate::verify::VerifyLimits::new(max_enum_events, max_process);
    }

    pub(crate) fn connection(&self) -> &Connection {
        &self.conn
    }

    #[cfg(test)]
    pub(crate) fn connection_mut(&mut self) -> &mut Connection {
        &mut self.conn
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

    pub(crate) fn redactor_override(&self) -> Option<RedactorConfig> {
        self.redactor_override
    }
}

/// Read the single-row `access_policy` table from a schema v3+ connection (§3.5).
pub(crate) fn read_access_policy_in_conn(conn: &Connection) -> Result<AccessPolicy, StoreError> {
    let row = conn
        .query_row(
            "SELECT agent_mode, require_terminal, updated_at FROM access_policy WHERE singleton = 1",
            [],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, i64>(2)?,
                ))
            },
        )
        .optional()
        .map_err(map_sqlite_err)?;

    let Some((mode_str, require_terminal_raw, updated_at)) = row else {
        return Err(StoreError::StoreCorrupt {
            reason: "missing_access_policy",
        });
    };
    let agent_mode: AgentAccessMode = crate::parse_stored(&mode_str, "access_policy.agent_mode")?;
    let require_terminal = match require_terminal_raw {
        0 => false,
        1 => true,
        _ => {
            return Err(StoreError::CorruptData {
                context: "access_policy.require_terminal",
            });
        }
    };
    Ok(AccessPolicy {
        agent_mode,
        require_terminal,
        updated_at,
    })
}

/// Persist `policy` into the single-row `access_policy` table inside an active transaction (§3.5).
pub(crate) fn write_access_policy_in_tx(
    tx: &Transaction<'_>,
    policy: AccessPolicy,
) -> Result<(), StoreError> {
    tx.execute(
        "INSERT INTO access_policy(singleton, agent_mode, require_terminal, updated_at)
         VALUES (1, ?1, ?2, ?3)
         ON CONFLICT(singleton) DO UPDATE SET
           agent_mode = excluded.agent_mode,
           require_terminal = excluded.require_terminal,
           updated_at = excluded.updated_at",
        params![
            policy.agent_mode.as_str(),
            i64::from(policy.require_terminal),
            policy.updated_at
        ],
    )
    .map_err(map_sqlite_err)?;
    Ok(())
}

/// Default `source_settings` for all built-in providers (`enabled = true`, `root_dir = None`, §8.2).
pub(crate) fn default_source_settings() -> Vec<SourceSetting> {
    SourceProvider::ALL
        .into_iter()
        .map(|p| SourceSetting::default_for(p.as_str()))
        .collect()
}

/// Fail-closed `source_settings` with all three built-in providers disabled (§8.2).
pub(crate) fn all_disabled_source_settings() -> Vec<SourceSetting> {
    SourceProvider::ALL
        .into_iter()
        .map(|p| SourceSetting::disabled_default_for(p.as_str()))
        .collect()
}

fn is_valid_stored_root_dir(dir: &str) -> bool {
    !dir.is_empty() && !dir.contains('\0') && Path::new(dir).is_absolute()
}

/// Read all rows from `source_settings` on a schema v5+ connection and merge onto defaults (§8.2).
///
/// Any missing table, schema error, invalid provider, invalid `enabled` flag, or invalid `root_dir`
/// returns `Err`; never falls back to defaults on read errors.
pub(crate) fn read_source_settings_in_conn(
    conn: &Connection,
) -> Result<Vec<SourceSetting>, StoreError> {
    let mut settings = default_source_settings();
    let mut stmt = conn
        .prepare("SELECT provider, enabled, root_dir, updated_at FROM source_settings")
        .map_err(map_sqlite_err)?;
    let mut rows = stmt.query([]).map_err(map_sqlite_err)?;
    while let Some(row) = rows.next().map_err(map_sqlite_err)? {
        let provider_raw: String = row.get(0).map_err(map_sqlite_err)?;
        let enabled_raw: i64 = row.get(1).map_err(map_sqlite_err)?;
        let root_dir: Option<String> = row.get(2).map_err(map_sqlite_err)?;
        let updated_at: i64 = row.get(3).map_err(map_sqlite_err)?;

        let provider: SourceProvider =
            crate::parse_stored(&provider_raw, "source_settings.provider")?;
        let enabled = match enabled_raw {
            0 => false,
            1 => true,
            _ => {
                return Err(StoreError::CorruptData {
                    context: "source_settings.enabled",
                });
            }
        };
        if let Some(ref dir) = root_dir
            && !is_valid_stored_root_dir(dir)
        {
            return Err(StoreError::CorruptData {
                context: "source_settings.root_dir",
            });
        }
        if let Some(slot) = settings
            .iter_mut()
            .find(|s| s.provider == provider.as_str())
        {
            slot.enabled = enabled;
            slot.root_dir = root_dir;
            slot.updated_at = updated_at;
        }
    }
    Ok(settings)
}

/// Upsert one provider row into `source_settings` inside an active transaction (§8.2).
pub(crate) fn write_source_setting_in_tx(
    tx: &Transaction<'_>,
    setting: &SourceSetting,
) -> Result<(), StoreError> {
    let provider: SourceProvider =
        crate::parse_stored(&setting.provider, "source_settings.provider")?;
    if let Some(ref dir) = setting.root_dir
        && !is_valid_stored_root_dir(dir)
    {
        return Err(StoreError::UnsafePath {
            context: "source_settings.root_dir",
        });
    }
    tx.execute(
        "INSERT INTO source_settings(provider, enabled, root_dir, updated_at)
         VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(provider) DO UPDATE SET
           enabled = excluded.enabled,
           root_dir = excluded.root_dir,
           updated_at = excluded.updated_at",
        params![
            provider.as_str(),
            i64::from(setting.enabled),
            setting.root_dir.as_deref(),
            setting.updated_at,
        ],
    )
    .map_err(map_sqlite_err)?;
    Ok(())
}

/// Replace all rows in `source_settings` during backup restore, storing rows for non-default
/// settings (`!enabled` or `root_dir.is_some()`) and leaving default providers as absent rows (§8.2).
pub(crate) fn replace_source_settings_in_tx(
    tx: &Transaction<'_>,
    settings: &[SourceSetting],
) -> Result<(), StoreError> {
    tx.execute("DELETE FROM source_settings", [])
        .map_err(map_sqlite_err)?;
    for setting in settings {
        if !setting.enabled || setting.root_dir.is_some() {
            write_source_setting_in_tx(tx, setting)?;
        }
    }
    Ok(())
}

/// Apply all migration scripts after `from_version` up to [`STORE_SCHEMA_VERSION`] inside an
/// active transaction.
pub(crate) fn apply_migrations_from(
    tx: &Transaction<'_>,
    from_version: u32,
) -> Result<(), StoreError> {
    let start = usize::try_from(from_version).unwrap_or(MIGRATIONS.len());
    for sql in MIGRATIONS.get(start..).unwrap_or(&[]) {
        tx.execute_batch(sql).map_err(map_sqlite_err)?;
    }
    Ok(())
}

/// Upgrade an already-initialized database from its current `user_version` to
/// [`STORE_SCHEMA_VERSION`] atomically in a single `IMMEDIATE` transaction (§2.2).
fn upgrade_existing_in_tx(conn: &mut Connection) -> Result<(), StoreError> {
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
        return Err(StoreError::StoreCorrupt {
            reason: "schema_version_zero",
        });
    }
    if tx_version < STORE_SCHEMA_VERSION {
        apply_migrations_from(&tx, tx_version)?;
        tx.pragma_update(None, "user_version", STORE_SCHEMA_VERSION)
            .map_err(map_sqlite_err)?;
        tx.commit().map_err(map_sqlite_err)?;
    }
    Ok(())
}

/// Open an in-memory SQLite connection migrated strictly up to `target_version`
/// (`1..=STORE_SCHEMA_VERSION`), used to verify backup schemas of any supported version (§2.2).
pub(crate) fn open_in_memory_at_version(target_version: u32) -> Result<Connection, StoreError> {
    if target_version == 0 || target_version > STORE_SCHEMA_VERSION {
        return Err(StoreError::UnsupportedSchemaVersion {
            found: target_version,
        });
    }
    let conn = Connection::open_in_memory().map_err(map_sqlite_err)?;
    configure_connection(&conn).map_err(map_sqlite_err)?;
    let end = usize::try_from(target_version).unwrap_or(MIGRATIONS.len());
    for sql in MIGRATIONS.get(..end).unwrap_or(&[]) {
        conn.execute_batch(sql).map_err(map_sqlite_err)?;
    }
    conn.pragma_update(None, "user_version", target_version)
        .map_err(map_sqlite_err)?;
    Ok(conn)
}

/// Run redaction with an optional test override config.
pub(crate) fn redact_text_with(
    redactor_override: Option<RedactorConfig>,
    text: &str,
) -> Result<RedactionResult, RedactError> {
    match redactor_override {
        Some(cfg) => redact_with_config(text, cfg),
        None => redact(text),
    }
}

/// Make `conn` read everything from the file again. It would otherwise go on with sound copies of
/// pages that have been damaged on the disk since it read them.
pub(crate) fn forget_clean_pages(conn: &Connection) -> Result<(), StoreError> {
    Ok(conn.execute_batch("PRAGMA shrink_memory")?)
}

pub(crate) fn integrity_check_conn(conn: &Connection) -> Result<bool, StoreError> {
    let status: String = conn
        .query_row("PRAGMA integrity_check(1)", [], |r| r.get(0))
        .map_err(map_sqlite_err)?;
    Ok(status.eq_ignore_ascii_case("ok"))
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

/// The only way to open a database file: no connection runs a query before it is configured.
pub(crate) fn open_connection(
    path: impl AsRef<Path>,
    flags: OpenFlags,
) -> rusqlite::Result<Connection> {
    let conn = Connection::open_with_flags(path, flags | OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
    configure_connection(&conn)?;
    Ok(conn)
}

pub(crate) fn configure_connection(conn: &Connection) -> rusqlite::Result<()> {
    // SQLite otherwise writes statement journals and sort data, which repeat stored text, to files
    // in the system's temporary directory, where a hard delete never reaches them.
    conn.pragma_update(None, "temp_store", "MEMORY")?;
    conn.pragma_update(None, "secure_delete", "ON")?;
    conn.pragma_update(None, "foreign_keys", "ON")?;
    conn.pragma_update(None, "busy_timeout", DEFAULT_BUSY_TIMEOUT_MS)
}

/// Whether `conn` works on the file that is now at `path`, and not on one that was moved away or
/// replaced after it had been opened.
pub(crate) fn has_open(conn: &Connection, path: &Path) -> Result<bool, StoreError> {
    let mut has_moved: c_int = 0;
    // SAFETY: `conn` keeps its handle open during the call, the name ends with NUL, and
    // SQLITE_FCNTL_HAS_MOVED writes one `int`.
    #[allow(unsafe_code)]
    let code = unsafe {
        ffi::sqlite3_file_control(
            conn.handle(),
            c"main".as_ptr(),
            ffi::SQLITE_FCNTL_HAS_MOVED,
            (&raw mut has_moved).cast(),
        )
    };
    // SQLite does not know this of a database in memory.
    if code != ffi::SQLITE_OK || has_moved != 0 {
        return Ok(false);
    }
    match conn.path() {
        Some(opened) if !opened.is_empty() => same_file_identity(Path::new(opened), path),
        _ => Ok(false),
    }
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

/// Open the store read-only without leaving `-wal` or `-shm` files behind if it has no WAL.
pub(crate) fn open_probe(store_path: &Path, wal_non_empty: bool) -> Result<Connection, StoreError> {
    if wal_non_empty {
        open_connection(store_path, OpenFlags::SQLITE_OPEN_READ_ONLY).map_err(map_sqlite_err)
    } else {
        open_immutable(store_path)
    }
}

/// Probe the persisted `access_policy` of an existing store without creating `-wal`/`-shm`
/// sidecars when no non-empty WAL is present (§3.5).
///
/// Returns `Ok(None)` when `store.db` is absent, empty, or blank (uninitialized). Opens read-only
/// against the WAL when `store.db-wal` is non-empty (e.g. while `memoryd` is running), and opens
/// with `immutable=1` otherwise.
pub fn probe_access_policy(paths: &SiltbedPaths) -> Result<Option<AccessPolicy>, StoreError> {
    assert_sqlite_version()?;
    let root = paths.root();
    if !validate_existing_dir(root, "root_dir")? {
        return Ok(None);
    }
    let store_path = paths.store_db();
    let Some(meta) = validate_regular_file_in_dir(root, &store_path, "store.db", "store_db")?
    else {
        return Ok(None);
    };
    if meta.len() == 0 {
        return Ok(None);
    }
    if !crate::backup::has_sqlite_magic_header(&store_path)? {
        return Err(StoreError::StoreCorrupt {
            reason: "sqlite_notadb",
        });
    }

    let wal_non_empty = is_wal_non_empty(paths)?;
    let conn = open_probe(&store_path, wal_non_empty)?;
    let ver_raw: i64 = conn
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .map_err(map_sqlite_err)?;
    let ver = u32::try_from(ver_raw).map_err(|_| StoreError::StoreCorrupt {
        reason: "invalid_schema_version",
    })?;
    if ver > STORE_SCHEMA_VERSION {
        return Err(StoreError::UnsupportedSchemaVersion { found: ver });
    }
    if ver == 0 {
        let objects: i64 = conn
            .query_row("SELECT count(*) FROM sqlite_schema", [], |row| row.get(0))
            .map_err(map_sqlite_err)?;
        if objects == 0 {
            return Ok(None);
        }
        return Err(StoreError::StoreCorrupt {
            reason: "schema_version_zero",
        });
    }
    if ver < 3 {
        let _ = verify_required_meta(&conn, ver)?;
        return Ok(Some(AccessPolicy::default_full()));
    }
    read_access_policy_in_conn(&conn).map(Some)
}

/// Probe the persisted `embedding_consent` of an existing store read-only without creating
/// `-wal`/`-shm` sidecars when no non-empty WAL is present (§4.7).
pub fn probe_embedding_consent(
    paths: &SiltbedPaths,
) -> Result<Option<EmbeddingConsentState>, StoreError> {
    assert_sqlite_version()?;
    let root = paths.root();
    if !validate_existing_dir(root, "root_dir")? {
        return Ok(None);
    }
    let store_path = paths.store_db();
    let Some(meta) = validate_regular_file_in_dir(root, &store_path, "store.db", "store_db")?
    else {
        return Ok(None);
    };
    if meta.len() == 0 {
        return Ok(None);
    }
    if !crate::backup::has_sqlite_magic_header(&store_path)? {
        return Err(StoreError::StoreCorrupt {
            reason: "sqlite_notadb",
        });
    }

    let wal_non_empty = is_wal_non_empty(paths)?;
    let conn = open_probe(&store_path, wal_non_empty)?;
    let ver_raw: i64 = conn
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .map_err(map_sqlite_err)?;
    let ver = u32::try_from(ver_raw).map_err(|_| StoreError::StoreCorrupt {
        reason: "invalid_schema_version",
    })?;
    if ver > STORE_SCHEMA_VERSION {
        return Err(StoreError::UnsupportedSchemaVersion { found: ver });
    }
    if ver == 0 {
        let objects: i64 = conn
            .query_row("SELECT count(*) FROM sqlite_schema", [], |row| row.get(0))
            .map_err(map_sqlite_err)?;
        if objects == 0 {
            return Ok(None);
        }
        return Err(StoreError::StoreCorrupt {
            reason: "schema_version_zero",
        });
    }
    if ver < 4 {
        let _ = verify_required_meta(&conn, ver)?;
        return Ok(Some(EmbeddingConsentState {
            active: None,
            revision: 0,
        }));
    }
    crate::egress::read_embedding_consent_in_conn(&conn).map(Some)
}

/// Probe the persisted `reflect_consent` of an existing store read-only without creating
/// `-wal`/`-shm` sidecars when no non-empty WAL is present (`docs/REFLECT_PLAN.md` §10.1).
pub fn probe_reflect_consent(
    paths: &SiltbedPaths,
) -> Result<Option<ReflectConsentState>, StoreError> {
    assert_sqlite_version()?;
    let root = paths.root();
    if !validate_existing_dir(root, "root_dir")? {
        return Ok(None);
    }
    let store_path = paths.store_db();
    let Some(meta) = validate_regular_file_in_dir(root, &store_path, "store.db", "store_db")?
    else {
        return Ok(None);
    };
    if meta.len() == 0 {
        return Ok(None);
    }
    if !crate::backup::has_sqlite_magic_header(&store_path)? {
        return Err(StoreError::StoreCorrupt {
            reason: "sqlite_notadb",
        });
    }

    let wal_non_empty = is_wal_non_empty(paths)?;
    let conn = open_probe(&store_path, wal_non_empty)?;
    let ver_raw: i64 = conn
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .map_err(map_sqlite_err)?;
    let ver = u32::try_from(ver_raw).map_err(|_| StoreError::StoreCorrupt {
        reason: "invalid_schema_version",
    })?;
    if ver > STORE_SCHEMA_VERSION {
        return Err(StoreError::UnsupportedSchemaVersion { found: ver });
    }
    if ver == 0 {
        let objects: i64 = conn
            .query_row("SELECT count(*) FROM sqlite_schema", [], |row| row.get(0))
            .map_err(map_sqlite_err)?;
        if objects == 0 {
            return Ok(None);
        }
        return Err(StoreError::StoreCorrupt {
            reason: "schema_version_zero",
        });
    }
    if ver < 6 {
        let _ = verify_required_meta(&conn, ver)?;
        return Ok(Some(ReflectConsentState {
            active: None,
            revision: 0,
        }));
    }
    crate::reflect::read_reflect_consent_in_conn(&conn).map(Some)
}

/// Probe persisted `source_settings` of an existing store read-only without creating `store.db`,
/// triggering migrations, or leaving `-wal`/`-shm` sidecars when no non-empty WAL is present
/// (§8.2).
///
/// Returns `Ok(None)` when `store.db` is absent, empty, or blank (uninitialized). Stores below
/// schema version 5 return default settings without modifying the database.
pub fn probe_source_settings(
    paths: &SiltbedPaths,
) -> Result<Option<Vec<SourceSetting>>, StoreError> {
    assert_sqlite_version()?;
    let root = paths.root();
    if !validate_existing_dir(root, "root_dir")? {
        return Ok(None);
    }
    let store_path = paths.store_db();
    let Some(meta) = validate_regular_file_in_dir(root, &store_path, "store.db", "store_db")?
    else {
        return Ok(None);
    };
    if meta.len() == 0 {
        return Ok(None);
    }
    if !crate::backup::has_sqlite_magic_header(&store_path)? {
        return Err(StoreError::StoreCorrupt {
            reason: "sqlite_notadb",
        });
    }

    let wal_non_empty = is_wal_non_empty(paths)?;
    let conn = open_probe(&store_path, wal_non_empty)?;
    let ver_raw: i64 = conn
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .map_err(map_sqlite_err)?;
    let ver = u32::try_from(ver_raw).map_err(|_| StoreError::StoreCorrupt {
        reason: "invalid_schema_version",
    })?;
    if ver > STORE_SCHEMA_VERSION {
        return Err(StoreError::UnsupportedSchemaVersion { found: ver });
    }
    if ver == 0 {
        let objects: i64 = conn
            .query_row("SELECT count(*) FROM sqlite_schema", [], |row| row.get(0))
            .map_err(map_sqlite_err)?;
        if objects == 0 {
            return Ok(None);
        }
        return Err(StoreError::StoreCorrupt {
            reason: "schema_version_zero",
        });
    }
    if ver < 5 {
        let _ = verify_required_meta(&conn, ver)?;
        return Ok(Some(default_source_settings()));
    }
    read_source_settings_in_conn(&conn).map(Some)
}

/// Open a file that nobody is writing to, without creating any other file next to it.
pub(crate) fn open_immutable(path: &Path) -> Result<Connection, StoreError> {
    open_connection(
        sqlite_immutable_uri(path)?,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
    )
    .map_err(map_sqlite_err)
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
fn is_store_blank(store_path: &Path, wal_non_empty: bool) -> Result<bool, StoreError> {
    let probe = open_probe(store_path, wal_non_empty)?;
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

    let vectors_dir = paths.vectors_dir();
    if validate_existing_dir(&vectors_dir, "vectors_dir")? {
        for entry in fs::read_dir(&vectors_dir)? {
            let entry = entry?;
            let raw_name = entry.file_name();
            let Some(name) = raw_name.to_str() else {
                continue;
            };
            if parse_vector_store_filename(name).is_none() {
                continue;
            }
            let path = vectors_dir.join(name);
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
        && let Some(entry) = fs::read_dir(&quarantine_dir)?.next()
    {
        let _ = entry?;
        return Ok(true);
    }

    Ok(false)
}

/// Read the 16-byte `nonce` of one `change_log` row, if it exists (§3.7, §3.9).
pub(crate) fn read_change_log_nonce(
    conn: &Connection,
    seq: i64,
) -> Result<Option<Vec<u8>>, StoreError> {
    let mut stmt = conn
        .prepare_cached("SELECT nonce FROM change_log WHERE seq = ?1")
        .map_err(map_sqlite_err)?;
    let nonce: Option<Vec<u8>> = stmt
        .query_row([seq], |row| row.get(0))
        .optional()
        .map_err(map_sqlite_err)?;
    if let Some(ref bytes) = nonce
        && bytes.len() != CHANGE_LOG_NONCE_BYTES
    {
        return Err(StoreError::CorruptData {
            context: "change_log.nonce",
        });
    }
    Ok(nonce)
}

/// Read the latest `(seq, nonce)` in `change_log`, or `(0, [])` when `change_log` is empty.
pub(crate) fn read_latest_change_log_position(
    conn: &Connection,
) -> Result<ChangePosition, StoreError> {
    let row: Option<ChangePosition> = conn
        .prepare_cached("SELECT seq, nonce FROM change_log ORDER BY seq DESC LIMIT 1")
        .map_err(map_sqlite_err)?
        .query_row([], |row| Ok((row.get(0)?, row.get(1)?)))
        .optional()
        .map_err(map_sqlite_err)?;
    match row {
        None => Ok((0, Vec::new())),
        Some((seq, nonce)) => {
            if seq < 1 || nonce.len() != CHANGE_LOG_NONCE_BYTES {
                return Err(StoreError::CorruptData {
                    context: "change_log.nonce",
                });
            }
            Ok((seq, nonce))
        }
    }
}

/// Parse stored `applied_*` and `seen_*` metadata values into validated `(applied, seen)`
/// positions, returning `None` if any value is missing, malformed, or out of order.
pub(crate) fn parse_change_positions(
    mut read_key: impl FnMut(&str) -> rusqlite::Result<Option<rusqlite::types::Value>>,
) -> rusqlite::Result<Option<(ChangePosition, ChangePosition)>> {
    use rusqlite::types::Value;

    let mut read = |seq_key: &str, nonce_key: &str| -> rusqlite::Result<Option<ChangePosition>> {
        let position = match (read_key(seq_key)?, read_key(nonce_key)?) {
            (Some(Value::Integer(seq)), Some(Value::Blob(nonce))) => (seq, nonce),
            _ => return Ok(None),
        };
        let nonce_bytes = if position.0 == 0 {
            0
        } else {
            CHANGE_LOG_NONCE_BYTES
        };
        Ok(Some(position).filter(|(_, nonce)| nonce.len() == nonce_bytes))
    };
    let applied = read("applied_seq", "applied_nonce")?;
    let seen = read("seen_seq", "seen_nonce")?;
    Ok(applied
        .zip(seen)
        .filter(|(applied, seen)| (0..=seen.0).contains(&applied.0)))
}

/// Check that both `applied` and `seen` positions still exist in `truth`'s `change_log` with
/// identical nonces. A `seq == 0` position needs no `change_log` row.
pub(crate) fn change_positions_match_truth(
    truth: &Connection,
    applied: &ChangePosition,
    seen: &ChangePosition,
) -> Result<bool, StoreError> {
    for (seq, nonce) in [applied, seen] {
        if *seq != 0 && read_change_log_nonce(truth, *seq)?.as_ref() != Some(nonce) {
            return Ok(false);
        }
    }
    Ok(true)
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

/// Configure durable WAL settings for writable `store.db` connections (§3.11).
///
/// On macOS, plain `fsync` does not guarantee data reached stable media or write ordering; both
/// WAL corruption detection and hard-delete durability rely on `fullfsync` and
/// `checkpoint_fullfsync`. `index.db` is rebuildable and intentionally does not call this.
fn configure_truth_wal_durability(conn: &Connection) -> Result<(), StoreError> {
    ensure_wal_mode(conn)?;
    conn.pragma_update(None, "synchronous", "FULL")
        .map_err(map_sqlite_err)?;
    conn.pragma_update(None, "fullfsync", "ON")
        .map_err(map_sqlite_err)?;
    conn.pragma_update(None, "checkpoint_fullfsync", "ON")
        .map_err(map_sqlite_err)?;
    Ok(())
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
