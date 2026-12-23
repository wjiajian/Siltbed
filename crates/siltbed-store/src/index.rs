//! Rebuildable derived FTS5 index store (`index.db`) per §3.7.
//!
//! Never migrates in place: any metadata mismatch, failed `quick_check`, incomplete rebuild,
//! or corrupt database file triggers closing, regular-file-checked deletion of `index.db` /
//! `-wal` / `-shm`, and recreation from scratch.

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use rusqlite::types::Value;
use rusqlite::{
    Connection, OpenFlags, OptionalExtension, Transaction, TransactionBehavior, params,
};

use crate::backup::{create_private_empty_file, set_file_mode_0600};
use crate::index_render::{IndexEntity, RenderedDoc, render_entity};
use crate::truth::{
    DEFAULT_BUSY_TIMEOUT_MS, ReadSnapshotGuard, TruthStore, ensure_wal_mode, is_busy_or_locked,
    keep_temp_data_in_memory, truncate_wal,
};
use crate::{INDEX_RENDER_VERSION, INDEX_TOKENIZER_VERSION, StoreError, assert_sqlite_version};

/// Maximum number of `change_log` rows consumed per `catch_up` batch (§3.7).
pub const CATCH_UP_BATCH_SIZE: usize = 500;

/// Number of entities streamed per write transaction during `rebuild`.
const REBUILD_BATCH_SIZE: usize = 2_000;

const META_KEY_REBUILD_IN_PROGRESS: &str = "rebuild_in_progress";

const INDEX_INIT_SQL: &str = r#"
CREATE TABLE index_meta (
    key TEXT PRIMARY KEY,
    value ANY NOT NULL
) STRICT, WITHOUT ROWID;

CREATE TABLE docs (
    docid INTEGER PRIMARY KEY,
    entity TEXT NOT NULL,
    entity_id TEXT NOT NULL,
    version_id TEXT NOT NULL DEFAULT '',
    chunk_no INTEGER NOT NULL,
    char_start INTEGER NOT NULL,
    char_end INTEGER NOT NULL,
    scope TEXT,
    project_id TEXT,
    provider TEXT,
    author_kind TEXT,
    occurred_at INTEGER,
    CHECK ((entity = 'memory' AND docid < 0) OR (entity = 'event' AND docid > 0)),
    UNIQUE (entity, entity_id, version_id, chunk_no)
) STRICT;

CREATE VIRTUAL TABLE docs_fts USING fts5(
    bi,
    uni,
    ident,
    tokenize = "unicode61 remove_diacritics 0 tokenchars '_-./:@#+$'"
);
INSERT INTO docs_fts(docs_fts, rank) VALUES('secure-delete', 1);
"#;

/// Why an existing `index.db` did not match the expected truth store or version (§3.7).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IndexMismatchReason {
    Missing,
    OpenFailed,
    QuickCheckFailed,
    SchemaMissing,
    StoreIdMismatch,
    StoreEpochMismatch,
    TokenizerVersionMismatch,
    RenderVersionMismatch,
    IncompleteRebuild,
    AppliedSeqAhead,
    MetaCorrupt,
}

impl std::fmt::Display for IndexMismatchReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let label = match self {
            Self::Missing => "missing",
            Self::OpenFailed => "open_failed",
            Self::QuickCheckFailed => "quick_check_failed",
            Self::SchemaMissing => "schema_missing",
            Self::StoreIdMismatch => "store_id_mismatch",
            Self::StoreEpochMismatch => "store_epoch_mismatch",
            Self::TokenizerVersionMismatch => "tokenizer_version_mismatch",
            Self::RenderVersionMismatch => "render_version_mismatch",
            Self::IncompleteRebuild => "incomplete_rebuild",
            Self::AppliedSeqAhead => "applied_seq_ahead",
            Self::MetaCorrupt => "meta_corrupt",
        };
        f.write_str(label)
    }
}

/// Outcome returned by [`IndexStore::open`] (§3.7).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IndexOpenOutcome {
    Ready,
    Recreated { reason: IndexMismatchReason },
}

/// Summary returned by [`IndexStore::catch_up`] (§3.7).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatchUpReport {
    pub initial_seq: i64,
    pub target_seq: i64,
    pub final_seq: i64,
    pub batches: usize,
    pub entities_processed: usize,
    pub docs_written: usize,
    pub docs_deleted: usize,
    pub rebuilt_from_mismatch: bool,
}

/// Summary returned by [`IndexStore::rebuild`] (§3.7).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RebuildReport {
    pub applied_seq: i64,
    pub events_indexed: usize,
    pub memories_indexed: usize,
    pub docs_written: usize,
}

/// Handle to the rebuildable derived index database (`index.db`).
pub struct IndexStore {
    conn: Connection,
    path: Option<PathBuf>,
    read_only: bool,
    store_id: String,
    store_epoch: i64,
}

impl IndexStore {
    /// Open `index.db` for read-write indexing against `(store_id, store_epoch)` (§3.7).
    ///
    /// If the database is missing, unreadable, fails `quick_check`, has an incomplete rebuild,
    /// or mismatches `store_id` / `store_epoch` / `tokenizer_version` / `render_version`,
    /// closes it, verifies all paths are regular files (refusing symlinks), removes `index.db`
    /// plus `-wal` / `-shm`, and recreates an empty index at `applied_seq = 0`.
    pub fn open(
        path: &Path,
        store_id: &str,
        store_epoch: i64,
    ) -> Result<(Self, IndexOpenOutcome), StoreError> {
        assert_sqlite_version()?;
        let index = |conn| Self {
            conn,
            path: Some(path.to_path_buf()),
            read_only: false,
            store_id: store_id.to_string(),
            store_epoch,
        };
        let reason = if verify_index_paths_regular(path)? {
            match open_existing(path, false, store_id, store_epoch) {
                Ok(conn) => {
                    ensure_wal_mode(&conn)?;
                    conn.pragma_update(None, "synchronous", "NORMAL")?;
                    return Ok((index(conn), IndexOpenOutcome::Ready));
                }
                Err(OpenError::Unusable(reason)) => reason,
                Err(OpenError::Failed(error)) => return Err(error),
            }
        } else {
            IndexMismatchReason::Missing
        };
        remove_index_files_checked(path)?;
        let conn = create_fresh_file_index(path, store_id, store_epoch)?;
        Ok((index(conn), IndexOpenOutcome::Recreated { reason }))
    }

    /// Open an existing `index.db` in read-only mode (§3.7).
    ///
    /// Returns `Err(StoreError::IndexMismatch { .. })` on any missing/corrupt/mismatched index
    /// and never modifies or deletes any file. Refuses symlinks with `InvalidIndexPath`.
    pub fn open_read_only(
        path: &Path,
        store_id: &str,
        store_epoch: i64,
    ) -> Result<Self, StoreError> {
        assert_sqlite_version()?;
        if !verify_index_paths_regular(path)? {
            return Err(StoreError::IndexMismatch {
                reason: IndexMismatchReason::Missing,
            });
        }
        let conn =
            open_existing(path, true, store_id, store_epoch).map_err(|error| match error {
                OpenError::Unusable(reason) => StoreError::IndexMismatch { reason },
                OpenError::Failed(error) => error,
            })?;
        Ok(Self {
            conn,
            path: Some(path.to_path_buf()),
            read_only: true,
            store_id: store_id.to_string(),
            store_epoch,
        })
    }

    /// Open an isolated in-memory index store for unit tests.
    pub fn open_in_memory(store_id: &str, store_epoch: i64) -> Result<Self, StoreError> {
        assert_sqlite_version()?;
        let mut conn = Connection::open_in_memory()?;
        initialize_fresh_connection(&mut conn, false, store_id, store_epoch)?;
        Ok(Self {
            conn,
            path: None,
            read_only: false,
            store_id: store_id.to_string(),
            store_epoch,
        })
    }

    /// Return the last `change_log.seq` reflected in this index.
    pub fn applied_seq(&self) -> Result<i64, StoreError> {
        let val: Value = self
            .conn
            .query_row(
                "SELECT value FROM index_meta WHERE key = 'applied_seq'",
                [],
                |r| r.get(0),
            )
            .map_err(|err| match err {
                rusqlite::Error::QueryReturnedNoRows => StoreError::CorruptData {
                    context: "index_meta.applied_seq",
                },
                other => StoreError::Sqlite(other),
            })?;
        match val {
            Value::Integer(seq) if seq >= 0 => Ok(seq),
            _ => Err(StoreError::CorruptData {
                context: "index_meta.applied_seq",
            }),
        }
    }

    /// Execute `PRAGMA wal_checkpoint(TRUNCATE)` on `index.db` (§3.7).
    ///
    /// Returns `false` if another connection blocked WAL truncation.
    pub fn checkpoint_truncate(&self) -> Result<bool, StoreError> {
        if self.read_only {
            return Err(StoreError::IndexReadOnly);
        }
        truncate_wal(&self.conn)
    }

    /// Incrementally catch up `index.db` to the `MAX(change_log.seq)` observed when called (§3.7).
    ///
    /// Consumes at most `CATCH_UP_BATCH_SIZE` (500) change-log rows per batch; each batch reads
    /// under one `store.db` snapshot and commits under one `index.db` `IMMEDIATE` transaction,
    /// holding no locks between batches. If `applied_seq > max(change_log.seq)`, treats the index
    /// as mismatched, recreates it empty, and rebuilds from `truth`.
    pub fn catch_up(&mut self, truth: &TruthStore) -> Result<CatchUpReport, StoreError> {
        if self.read_only {
            return Err(StoreError::IndexReadOnly);
        }
        self.verify_matches_truth_identity(truth)?;

        let initial_seq = self.applied_seq()?;
        let target_seq = read_truth_max_change_seq(truth.connection())?;

        let mut report = CatchUpReport {
            initial_seq,
            target_seq,
            final_seq: initial_seq,
            batches: 0,
            entities_processed: 0,
            docs_written: 0,
            docs_deleted: 0,
            rebuilt_from_mismatch: false,
        };
        if initial_seq > target_seq {
            self.recreate_empty_for_mismatch()?;
            let rebuilt = self.rebuild(truth)?;
            return Ok(CatchUpReport {
                final_seq: rebuilt.applied_seq,
                batches: 1,
                entities_processed: rebuilt.events_indexed + rebuilt.memories_indexed,
                docs_written: rebuilt.docs_written,
                rebuilt_from_mismatch: true,
                ..report
            });
        }

        while report.final_seq < target_seq {
            // Neither database is locked while the other one is being used.
            let batch = read_changes(truth.connection(), report.final_seq, target_seq)?;
            let tx = self
                .conn
                .transaction_with_behavior(TransactionBehavior::Immediate)?;
            for (entity, entity_id, docs) in &batch.entities {
                report.docs_deleted += delete_entity_docs(&tx, *entity, entity_id)?;
                report.docs_written += insert_rendered_docs(&tx, docs)?;
            }
            set_applied_seq(&tx, batch.last_seq)?;
            tx.commit()?;

            report.batches += 1;
            report.entities_processed += batch.entities.len();
            report.final_seq = batch.last_seq;
        }
        Ok(report)
    }

    /// Clear and fully rebuild `index.db` in-place from a single `store.db` read snapshot (§3.7).
    ///
    /// Persists an incomplete-rebuild marker before clearing and only writes the final
    /// `applied_seq` (and clears the marker) in the last transaction so any mid-rebuild
    /// failure is detected on reopen.
    pub fn rebuild(&mut self, truth: &TruthStore) -> Result<RebuildReport, StoreError> {
        self.rebuild_inner(truth, None)
    }

    #[cfg(test)]
    pub(crate) fn rebuild_fail_after_entities(
        &mut self,
        truth: &TruthStore,
        fail_after: usize,
    ) -> Result<RebuildReport, StoreError> {
        self.rebuild_inner(truth, Some(fail_after))
    }

    fn rebuild_inner(
        &mut self,
        truth: &TruthStore,
        fail_after_entities: Option<usize>,
    ) -> Result<RebuildReport, StoreError> {
        if self.read_only {
            return Err(StoreError::IndexReadOnly);
        }
        self.verify_matches_truth_identity(truth)?;
        if let Some(ref path) = self.path {
            verify_index_paths_regular(path)?;
            set_file_mode_0600(path)?;
        }

        // The mark says that the index is incomplete, should this never get to the end.
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        clear(&tx)?;
        tx.execute(
            "INSERT OR REPLACE INTO index_meta(key, value) VALUES (?1, 1)",
            params![META_KEY_REBUILD_IN_PROGRESS],
        )?;
        tx.commit()?;

        let _snapshot = ReadSnapshotGuard::begin(truth.connection())?;
        let mut report = RebuildReport {
            applied_seq: read_truth_max_change_seq(truth.connection())?,
            events_indexed: 0,
            memories_indexed: 0,
            docs_written: 0,
        };
        let mut ids = truth.connection().prepare(
            "SELECT 'event', id FROM events UNION ALL SELECT 'memory', id FROM memories",
        )?;
        let mut ids = ids.query([])?;
        let mut entities = 0;
        let mut batch = Vec::new();
        while let Some(row) = ids.next()? {
            if fail_after_entities == Some(entities) {
                self.insert_batch(&mut batch)?;
                return Err(StoreError::Io(io::Error::other("injected failure")));
            }
            let entity = IndexEntity::from_db(&row.get::<_, String>(0)?)?;
            let docs = render_entity(truth.connection(), entity, &row.get::<_, String>(1)?)?;
            entities += 1;
            if !docs.is_empty() {
                match entity {
                    IndexEntity::Event => report.events_indexed += 1,
                    IndexEntity::Memory => report.memories_indexed += 1,
                }
                batch.extend(docs);
            }
            if batch.len() >= REBUILD_BATCH_SIZE {
                report.docs_written += self.insert_batch(&mut batch)?;
            }
        }
        report.docs_written += self.insert_batch(&mut batch)?;

        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        set_applied_seq(&tx, report.applied_seq)?;
        tx.execute(
            "DELETE FROM index_meta WHERE key = ?1",
            params![META_KEY_REBUILD_IN_PROGRESS],
        )?;
        tx.commit()?;
        Ok(report)
    }

    fn insert_batch(&mut self, docs: &mut Vec<RenderedDoc>) -> Result<usize, StoreError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let written = insert_rendered_docs(&tx, docs)?;
        tx.commit()?;
        docs.clear();
        Ok(written)
    }

    /// Close and recreate the backing index file (or clear in-memory index) when `applied_seq`
    /// is detected ahead of `store.db` (§3.7).
    fn recreate_empty_for_mismatch(&mut self) -> Result<(), StoreError> {
        if let Some(path) = self.path.clone() {
            verify_index_paths_regular(&path)?;
            let placeholder = Connection::open_in_memory()?;
            let old = std::mem::replace(&mut self.conn, placeholder);
            drop(old);
            remove_index_files_checked(&path)?;
            self.conn = create_fresh_file_index(&path, &self.store_id, self.store_epoch)?;
        } else {
            let tx = self
                .conn
                .transaction_with_behavior(TransactionBehavior::Immediate)?;
            clear(&tx)?;
            tx.commit()?;
        }
        Ok(())
    }

    pub(crate) fn verify_matches_truth_identity(
        &self,
        truth: &TruthStore,
    ) -> Result<(), StoreError> {
        let truth_id = truth.store_id()?;
        if truth_id != self.store_id {
            return Err(StoreError::IndexMismatch {
                reason: IndexMismatchReason::StoreIdMismatch,
            });
        }
        let truth_epoch = truth.store_epoch()?;
        if truth_epoch != self.store_epoch {
            return Err(StoreError::IndexMismatch {
                reason: IndexMismatchReason::StoreEpochMismatch,
            });
        }
        Ok(())
    }

    pub(crate) fn connection(&self) -> &Connection {
        &self.conn
    }
}

pub(crate) fn read_truth_max_change_seq(truth_conn: &Connection) -> Result<i64, StoreError> {
    Ok(
        truth_conn.query_row("SELECT COALESCE(MAX(seq), 0) FROM change_log", [], |r| {
            r.get(0)
        })?,
    )
}

/// Entities that changed, as they are now, and the last change taken into account.
struct ChangedEntities {
    entities: Vec<(IndexEntity, String, Vec<RenderedDoc>)>,
    last_seq: i64,
}

/// Read the next changes after `after` up to `until`.
fn read_changes(truth: &Connection, after: i64, until: i64) -> Result<ChangedEntities, StoreError> {
    let _snapshot = ReadSnapshotGuard::begin(truth)?;
    let mut statement = truth.prepare_cached(
        "SELECT seq, entity, entity_id FROM change_log
         WHERE seq > ?1 AND seq <= ?2 ORDER BY seq LIMIT ?3",
    )?;
    let mut rows = statement.query(params![after, until, CATCH_UP_BATCH_SIZE])?;
    let mut last_seq = after;
    let mut count = 0;
    let mut changed = BTreeSet::new();
    while let Some(row) = rows.next()? {
        last_seq = row.get(0)?;
        count += 1;
        let entity = IndexEntity::from_db(&row.get::<_, String>(1)?)?;
        changed.insert((entity, row.get::<_, String>(2)?));
    }
    if count < CATCH_UP_BATCH_SIZE {
        last_seq = until;
    }
    let entities = changed.into_iter().map(|(entity, id)| {
        let docs = render_entity(truth, entity, &id)?;
        Ok((entity, id, docs))
    });
    Ok(ChangedEntities {
        entities: entities.collect::<Result<_, StoreError>>()?,
        last_seq,
    })
}

fn set_applied_seq(tx: &Transaction, seq: i64) -> Result<(), StoreError> {
    tx.execute(
        "INSERT OR REPLACE INTO index_meta(key, value) VALUES ('applied_seq', ?1)",
        params![seq],
    )?;
    Ok(())
}

fn clear(tx: &Transaction) -> Result<(), StoreError> {
    tx.execute("DELETE FROM docs_fts", [])?;
    tx.execute("DELETE FROM docs", [])?;
    set_applied_seq(tx, 0)
}

fn delete_entity_docs(
    tx: &Transaction<'_>,
    entity: IndexEntity,
    entity_id: &str,
) -> Result<usize, StoreError> {
    let mut del_fts = tx.prepare_cached(
        "DELETE FROM docs_fts
         WHERE rowid IN (SELECT docid FROM docs WHERE entity = ?1 AND entity_id = ?2)",
    )?;
    del_fts.execute(params![entity.as_str(), entity_id])?;

    let mut del_docs =
        tx.prepare_cached("DELETE FROM docs WHERE entity = ?1 AND entity_id = ?2")?;
    let deleted = del_docs.execute(params![entity.as_str(), entity_id])?;
    Ok(deleted)
}

fn insert_rendered_docs(tx: &Transaction<'_>, docs: &[RenderedDoc]) -> Result<usize, StoreError> {
    // Memories count down from -1 and events up from 1. The full-text index can read a range of
    // row IDs, and so each layer without the other.
    let mut next_memory =
        tx.prepare_cached("SELECT ifnull(MIN(docid), 0) - 1 FROM docs WHERE docid < 0")?;
    let mut next_event =
        tx.prepare_cached("SELECT ifnull(MAX(docid), 0) + 1 FROM docs WHERE docid > 0")?;
    let mut insert_doc = tx.prepare_cached(
        "INSERT INTO docs (
            docid, entity, entity_id, version_id, chunk_no, char_start, char_end,
            scope, project_id, provider, author_kind, occurred_at
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
    )?;
    let mut insert_words =
        tx.prepare_cached("INSERT INTO docs_fts (rowid, bi, uni, ident) VALUES (?1, ?2, ?3, ?4)")?;
    for doc in docs {
        let next = match doc.entity {
            IndexEntity::Memory => &mut next_memory,
            IndexEntity::Event => &mut next_event,
        };
        let docid: i64 = next.query_row([], |row| row.get(0))?;
        insert_doc.execute(params![
            docid,
            doc.entity.as_str(),
            doc.entity_id,
            doc.version_id,
            doc.chunk_no,
            doc.char_start,
            doc.char_end,
            doc.scope,
            doc.project_id,
            doc.provider,
            doc.author_kind,
            doc.occurred_at,
        ])?;
        insert_words.execute(params![docid, doc.bi, doc.uni, doc.ident])?;
    }
    Ok(docs.len())
}

fn sidecar_path(base: &Path, suffix: &str) -> PathBuf {
    let mut os = OsString::from(base.as_os_str());
    os.push(suffix);
    PathBuf::from(os)
}

/// Check `base`, `<base>-wal`, and `<base>-shm` with `symlink_metadata` (never following symlinks).
/// Returns `Ok(true)` if `base` exists as a regular file, `Ok(false)` if `base` does not exist,
/// or `Err(InvalidIndexPath)` if any of the three paths is a symlink or non-regular file.
fn verify_index_paths_regular(base: &Path) -> Result<bool, StoreError> {
    let base_exists = check_regular_if_exists(base, "index_db")?;
    let _ = check_regular_if_exists(&sidecar_path(base, "-wal"), "index_wal")?;
    let _ = check_regular_if_exists(&sidecar_path(base, "-shm"), "index_shm")?;
    Ok(base_exists)
}

fn check_regular_if_exists(path: &Path, context: &'static str) -> Result<bool, StoreError> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_file() {
                Ok(true)
            } else {
                Err(StoreError::InvalidIndexPath { context })
            }
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(StoreError::Io(err)),
    }
}

fn remove_index_files_checked(base: &Path) -> Result<(), StoreError> {
    let wal = sidecar_path(base, "-wal");
    let shm = sidecar_path(base, "-shm");
    for (p, ctx) in [(base, "index_db"), (&wal, "index_wal"), (&shm, "index_shm")] {
        if check_regular_if_exists(p, ctx)? {
            match fs::remove_file(p) {
                Ok(()) => {}
                Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                Err(err) => return Err(StoreError::Io(err)),
            }
        }
    }
    Ok(())
}

fn create_fresh_file_index(
    path: &Path,
    store_id: &str,
    store_epoch: i64,
) -> Result<Connection, StoreError> {
    let file = create_private_empty_file(path)?;
    drop(file);

    let result = (|| {
        let mut conn = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        initialize_fresh_connection(&mut conn, true, store_id, store_epoch)?;
        Ok(conn)
    })();

    if result.is_err() {
        let _ = remove_index_files_checked(path);
    }
    result
}

fn initialize_fresh_connection(
    conn: &mut Connection,
    enable_wal: bool,
    store_id: &str,
    store_epoch: i64,
) -> Result<(), StoreError> {
    keep_temp_data_in_memory(conn)?;
    conn.pragma_update(None, "secure_delete", "ON")?;
    conn.pragma_update(None, "busy_timeout", DEFAULT_BUSY_TIMEOUT_MS)?;
    if enable_wal {
        ensure_wal_mode(conn)?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
    }

    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    tx.execute_batch(INDEX_INIT_SQL)?;
    tx.execute(
        "INSERT INTO index_meta(key, value) VALUES
            ('store_id', ?1),
            ('store_epoch', ?2),
            ('applied_seq', 0),
            ('tokenizer_version', ?3),
            ('render_version', ?4)",
        params![
            store_id,
            store_epoch,
            i64::from(INDEX_TOKENIZER_VERSION),
            i64::from(INDEX_RENDER_VERSION)
        ],
    )?;
    tx.commit()?;
    Ok(())
}

enum OpenError {
    /// The file is no index of this store, and may be replaced by a new one.
    Unusable(IndexMismatchReason),
    /// Nothing is known about the file, so it must stay.
    Failed(StoreError),
}

/// What an SQLite error says about the file: `reason`, unless someone else is just using it.
fn unusable(reason: IndexMismatchReason) -> impl Fn(rusqlite::Error) -> OpenError {
    move |error| {
        if is_busy_or_locked(&error) {
            OpenError::Failed(StoreError::Sqlite(error))
        } else {
            OpenError::Unusable(reason)
        }
    }
}

/// Open an index, and check that it is undamaged, complete, and of this store.
fn open_existing(
    path: &Path,
    read_only: bool,
    store_id: &str,
    store_epoch: i64,
) -> Result<Connection, OpenError> {
    let access = if read_only {
        OpenFlags::SQLITE_OPEN_READ_ONLY
    } else {
        OpenFlags::SQLITE_OPEN_READ_WRITE
    };
    let open_failed = unusable(IndexMismatchReason::OpenFailed);
    let conn = Connection::open_with_flags(path, access | OpenFlags::SQLITE_OPEN_NO_MUTEX)
        .map_err(&open_failed)?;
    for (pragma, value) in [("temp_store", "MEMORY"), ("secure_delete", "ON")] {
        conn.pragma_update(None, pragma, value)
            .map_err(&open_failed)?;
    }
    conn.pragma_update(None, "busy_timeout", DEFAULT_BUSY_TIMEOUT_MS)
        .map_err(&open_failed)?;

    let status: String = conn
        .query_row("PRAGMA quick_check(1)", [], |row| row.get(0))
        .map_err(unusable(IndexMismatchReason::QuickCheckFailed))?;
    if status != "ok" {
        return Err(OpenError::Unusable(IndexMismatchReason::QuickCheckFailed));
    }

    let schema_missing = unusable(IndexMismatchReason::SchemaMissing);
    // This fails if one of the tables does not exist.
    conn.prepare("SELECT 1 FROM index_meta, docs, docs_fts")
        .map_err(&schema_missing)?;
    let deletes_securely: Option<i64> = conn
        .query_row(
            "SELECT v FROM docs_fts_config WHERE k = 'secure-delete'",
            [],
            |row| row.get(0),
        )
        .optional()
        .map_err(&schema_missing)?;
    if deletes_securely != Some(1) {
        return Err(OpenError::Unusable(IndexMismatchReason::SchemaMissing));
    }
    check_meta(&conn, store_id, store_epoch)?;
    Ok(conn)
}

fn check_meta(conn: &Connection, store_id: &str, store_epoch: i64) -> Result<(), OpenError> {
    let read = |key: &str| -> Result<Option<Value>, OpenError> {
        conn.query_row("SELECT value FROM index_meta WHERE key = ?1", [key], |r| {
            r.get(0)
        })
        .optional()
        .map_err(unusable(IndexMismatchReason::MetaCorrupt))
    };
    if read(META_KEY_REBUILD_IN_PROGRESS)?.is_some() {
        return Err(OpenError::Unusable(IndexMismatchReason::IncompleteRebuild));
    }
    for (key, expected, mismatch) in [
        (
            "store_id",
            Value::from(store_id.to_string()),
            IndexMismatchReason::StoreIdMismatch,
        ),
        (
            "store_epoch",
            Value::from(store_epoch),
            IndexMismatchReason::StoreEpochMismatch,
        ),
        (
            "tokenizer_version",
            Value::from(INDEX_TOKENIZER_VERSION),
            IndexMismatchReason::TokenizerVersionMismatch,
        ),
        (
            "render_version",
            Value::from(INDEX_RENDER_VERSION),
            IndexMismatchReason::RenderVersionMismatch,
        ),
    ] {
        match read(key)? {
            Some(found) if found == expected => {}
            Some(found) if found.data_type() == expected.data_type() => {
                return Err(OpenError::Unusable(mismatch));
            }
            _ => return Err(OpenError::Unusable(IndexMismatchReason::MetaCorrupt)),
        }
    }
    match read("applied_seq")? {
        Some(Value::Integer(seq)) if seq >= 0 => Ok(()),
        _ => Err(OpenError::Unusable(IndexMismatchReason::MetaCorrupt)),
    }
}
