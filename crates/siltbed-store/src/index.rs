//! Rebuildable derived FTS5 index store (`index.db`) per §3.7.
//!
//! Never migrates in place: any metadata mismatch, failed `integrity_check`, incomplete rebuild,
//! or corrupt database file triggers closing, regular-file-checked deletion of `index.db` /
//! `-wal` / `-shm`, and recreation from scratch.

use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::path::Path;

use rusqlite::types::Value;
use rusqlite::{
    Connection, OpenFlags, OptionalExtension, Transaction, TransactionBehavior, params,
};
use siltbed_core::paths::SiltbedPaths;

use crate::backup::{
    create_private_empty_file, op_fsync_dir, op_remove_file, same_file_identity,
    set_file_mode_0600, validate_existing_dir,
};
use crate::index_render::{IndexEntity, RenderedDoc, render_entity};
use crate::truth::{
    ReadSnapshotGuard, StoreIdentity, TruthStore, configure_connection, ensure_wal_mode,
    forget_clean_pages, has_open, is_busy_or_locked, open_connection, truncate_wal,
};
use crate::{INDEX_RENDER_VERSION, INDEX_TOKENIZER_VERSION, StoreError, assert_sqlite_version};

/// Maximum number of `change_log` rows consumed per `catch_up` batch (§3.7).
pub const CATCH_UP_BATCH_SIZE: usize = 500;

/// Soft byte budget of rendered document text per `catch_up` batch (§3.7).
pub(crate) const CATCH_UP_BATCH_MAX_BYTES: usize = 8 * 1024 * 1024;

/// Length in bytes of `change_log.nonce` (§3.7).
const CHANGE_LOG_NONCE_BYTES: usize = 16;

/// Number of documents streamed per write transaction during `rebuild`.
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
    tokenize = "ascii tokenchars '_-./:@#+$'"
);
INSERT INTO docs_fts(docs_fts, rank) VALUES('secure-delete', 1);
"#;

/// Why an existing `index.db` did not match the expected truth store or version (§3.7).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IndexMismatchReason {
    Missing,
    OpenFailed,
    IntegrityCheckFailed,
    SchemaMissing,
    StoreIdMismatch,
    StoreEpochMismatch,
    TokenizerVersionMismatch,
    RenderVersionMismatch,
    IncompleteRebuild,
    /// `docs` and the full-text index do not hold the same documents.
    DocsMismatch,
    MetaCorrupt,
}

impl std::fmt::Display for IndexMismatchReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let label = match self {
            Self::Missing => "missing",
            Self::OpenFailed => "open_failed",
            Self::IntegrityCheckFailed => "integrity_check_failed",
            Self::SchemaMissing => "schema_missing",
            Self::StoreIdMismatch => "store_id_mismatch",
            Self::StoreEpochMismatch => "store_epoch_mismatch",
            Self::TokenizerVersionMismatch => "tokenizer_version_mismatch",
            Self::RenderVersionMismatch => "render_version_mismatch",
            Self::IncompleteRebuild => "incomplete_rebuild",
            Self::DocsMismatch => "docs_mismatch",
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

const CLOSED: StoreError = StoreError::IndexMismatch {
    reason: IndexMismatchReason::OpenFailed,
};

/// A row of `change_log`: its `seq` and `nonce`, or `(0, [])` for the time before the first one.
type ChangePosition = (i64, Vec<u8>);

/// Handle to the rebuildable derived index database (`index.db`).
pub struct IndexStore {
    /// `None` once a damaged index could not be replaced, until [`IndexStore::catch_up`] can.
    conn: Option<Connection>,
    paths: Option<SiltbedPaths>,
    read_only: bool,
    store_id: String,
    store_epoch: i64,
}

impl IndexStore {
    /// Open `index.db` under `paths` for read-write indexing of `identity` (§3.7).
    ///
    /// Takes `SiltbedPaths` rather than an arbitrary path so a caller mistake can never hand
    /// `store.db` to the auto-recreating opener. Also checks file identity against `store.db`
    /// before any deletion.
    pub fn open(
        paths: &SiltbedPaths,
        identity: &StoreIdentity,
    ) -> Result<(Self, IndexOpenOutcome), StoreError> {
        assert_sqlite_version()?;
        let index = |conn| Self {
            conn: Some(conn),
            paths: Some(paths.clone()),
            read_only: false,
            store_id: identity.store_id.clone(),
            store_epoch: identity.store_epoch,
        };
        let reason = if verify_index_paths(paths)? {
            match open_existing(&paths.index_db(), false, identity) {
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
        remove_index_files_checked(paths)?;
        let conn = create_fresh_file_index(paths, &identity.store_id, identity.store_epoch)?;
        Ok((index(conn), IndexOpenOutcome::Recreated { reason }))
    }

    /// Open an existing `index.db` under `paths` in read-only mode (§3.7).
    ///
    /// Only checks schema and metadata; full integrity and `docs`/`docs_fts` verification are
    /// performed by the single writer on open and before purge cleanup. Never deletes files or
    /// writes to `index.db` or its WAL (SQLite may create `-shm` and an empty `-wal`).
    pub fn open_read_only(
        paths: &SiltbedPaths,
        identity: &StoreIdentity,
    ) -> Result<Self, StoreError> {
        assert_sqlite_version()?;
        if !verify_index_paths(paths)? {
            return Err(StoreError::IndexMismatch {
                reason: IndexMismatchReason::Missing,
            });
        }
        let conn =
            open_existing(&paths.index_db(), true, identity).map_err(|error| match error {
                OpenError::Unusable(reason) => StoreError::IndexMismatch { reason },
                OpenError::Failed(error) => error,
            })?;
        Ok(Self {
            conn: Some(conn),
            paths: Some(paths.clone()),
            read_only: true,
            store_id: identity.store_id.clone(),
            store_epoch: identity.store_epoch,
        })
    }

    /// Open an isolated in-memory index store for unit tests.
    pub fn open_in_memory(identity: &StoreIdentity) -> Result<Self, StoreError> {
        assert_sqlite_version()?;
        let mut conn = Connection::open_in_memory()?;
        configure_connection(&conn)?;
        initialize_fresh_index(&mut conn, &identity.store_id, identity.store_epoch)?;
        Ok(Self {
            conn: Some(conn),
            paths: None,
            read_only: false,
            store_id: identity.store_id.clone(),
            store_epoch: identity.store_epoch,
        })
    }

    /// Return the last `change_log.seq` reflected in this index.
    pub fn applied_seq(&self) -> Result<i64, StoreError> {
        let val: Value = self
            .opened()?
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

    /// The change after which catching up goes on, or `None` if the index has to be rebuilt: it is
    /// incomplete, or the store does not have the changes that the index claims to know.
    fn resume_after(&self, truth: &TruthStore) -> Result<Option<i64>, StoreError> {
        let Some(conn) = &self.conn else {
            return Ok(None);
        };
        if read_meta(conn, META_KEY_REBUILD_IN_PROGRESS)?.is_some() {
            return Ok(None);
        }
        let Some((applied, seen)) = read_positions(conn)? else {
            return Ok(None);
        };
        for (seq, nonce) in [&applied, &seen] {
            if *seq != 0 && read_change_log_nonce(truth.connection(), *seq)?.as_ref() != Some(nonce)
            {
                return Ok(None);
            }
        }
        Ok(Some(applied.0))
    }

    /// Execute `PRAGMA wal_checkpoint(TRUNCATE)` on `index.db` (§3.7).
    ///
    /// Returns `false` if another connection blocked WAL truncation.
    pub fn checkpoint_truncate(&self) -> Result<bool, StoreError> {
        if self.read_only {
            return Err(StoreError::IndexReadOnly);
        }
        truncate_wal(self.opened()?)
    }

    /// Catch up, and make sure that nothing deleted is left in the index (§3.11).
    ///
    /// Catching up finds what to delete through the index's own tables and metadata. If those turn
    /// out to be damaged, before or after, the index is discarded and rebuilt.
    pub(crate) fn verify_integrity_and_catch_up(
        &mut self,
        truth: &TruthStore,
    ) -> Result<CatchUpReport, StoreError> {
        if self.read_only {
            return Err(StoreError::IndexReadOnly);
        }
        self.verify_matches_truth_identity(truth)?;
        let expected_identity = truth.identity()?;

        let is_intact = match &self.conn {
            Some(conn) => {
                forget_clean_pages(conn)?;
                match check_index_conn(conn, &expected_identity, IndexCheckScope::Full) {
                    Ok(()) => true,
                    Err(OpenError::Unusable(_)) => false,
                    Err(OpenError::Failed(err)) => return Err(err),
                }
            }
            None => false,
        };
        if is_intact {
            let report = self.catch_up(truth)?;
            if report.rebuilt_from_mismatch || !self.has_docs_of_deleted_entities(truth)? {
                return Ok(report);
            }
        }
        self.recreate_and_rebuild(truth)
    }

    fn has_docs_of_deleted_entities(&self, truth: &TruthStore) -> Result<bool, StoreError> {
        let _snapshot = ReadSnapshotGuard::begin(truth.connection())?;
        let mut entities = self
            .opened()?
            .prepare("SELECT DISTINCT entity, entity_id FROM docs")?;
        let mut entities = entities.query([])?;
        while let Some(row) = entities.next()? {
            let entity: String = row.get(0)?;
            let id: String = row.get(1)?;
            if !entity_exists(truth.connection(), IndexEntity::from_db(&entity)?, &id)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Incrementally catch up `index.db` to the `MAX(change_log.seq)` observed when called (§3.7).
    ///
    /// If the store no longer has the last change that was seen in it, it has lost commits. Some
    /// of them may be in the index, which is then discarded and rebuilt. So is an index that cannot
    /// say where it is. Commits each batch of at most `CATCH_UP_BATCH_SIZE` rows, or earlier when
    /// rendered document text exceeds 8 MiB.
    pub fn catch_up(&mut self, truth: &TruthStore) -> Result<CatchUpReport, StoreError> {
        self.catch_up_inner(truth, None)
    }

    #[cfg(test)]
    pub(crate) fn catch_up_max_batches(
        &mut self,
        truth: &TruthStore,
        max_batches: usize,
    ) -> Result<CatchUpReport, StoreError> {
        self.catch_up_inner(truth, Some(max_batches))
    }

    fn catch_up_inner(
        &mut self,
        truth: &TruthStore,
        max_batches: Option<usize>,
    ) -> Result<CatchUpReport, StoreError> {
        if self.read_only {
            return Err(StoreError::IndexReadOnly);
        }
        self.verify_matches_truth_identity(truth)?;

        let (target_seq, resume_after) = {
            let _snapshot = ReadSnapshotGuard::begin(truth.connection())?;
            (truth.max_change_seq()?, self.resume_after(truth)?)
        };
        let Some(initial_seq) = resume_after else {
            return self.recreate_and_rebuild(truth);
        };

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

        while report.final_seq < target_seq {
            if max_batches == Some(report.batches) {
                break;
            }
            // Neither database is locked while the other one is being used.
            let batch = read_changes(truth.connection(), report.final_seq, target_seq)?;
            if batch.rows_read == 0 {
                return self.recreate_and_rebuild(truth);
            }
            let tx = self.write_tx()?;
            for (entity, entity_id, docs) in &batch.entities {
                report.docs_deleted += delete_entity_docs(&tx, *entity, entity_id)?;
                report.docs_written += insert_rendered_docs(&tx, docs)?;
            }
            set_positions(&tx, &batch.applied, &batch.seen)?;
            tx.commit()?;

            report.batches += 1;
            report.entities_processed += batch.entities.len();
            report.final_seq = batch.applied.0;
        }
        Ok(report)
    }

    fn recreate_and_rebuild(&mut self, truth: &TruthStore) -> Result<CatchUpReport, StoreError> {
        let initial_seq = self.applied_seq().unwrap_or(0);
        let target_seq = truth.max_change_seq()?;
        self.recreate_empty()?;
        let rebuilt = self.rebuild(truth)?;
        Ok(CatchUpReport {
            initial_seq,
            target_seq,
            final_seq: rebuilt.applied_seq,
            batches: 1,
            entities_processed: rebuilt.events_indexed + rebuilt.memories_indexed,
            docs_written: rebuilt.docs_written,
            docs_deleted: 0,
            rebuilt_from_mismatch: true,
        })
    }

    /// Clear and fully rebuild `index.db` in-place from a single `store.db` read snapshot (§3.7).
    ///
    /// Persists an incomplete-rebuild marker before clearing and only writes the final
    /// position (and clears the marker) in the last transaction so any
    /// mid-rebuild failure is detected on reopen.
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
        if self.conn.is_none() {
            self.recreate_empty()?;
        }
        if let Some(ref paths) = self.paths {
            verify_index_paths(paths)?;
            set_file_mode_0600(&paths.index_db())?;
        }

        // The mark says that the index is incomplete, should this never get to the end.
        let tx = self.write_tx()?;
        clear(&tx)?;
        tx.execute(
            "INSERT OR REPLACE INTO index_meta(key, value) VALUES (?1, 1)",
            params![META_KEY_REBUILD_IN_PROGRESS],
        )?;
        tx.commit()?;

        let _snapshot = ReadSnapshotGuard::begin(truth.connection())?;
        let seen = read_latest_change_log_position(truth.connection())?;
        let mut report = RebuildReport {
            applied_seq: seen.0,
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
        let mut batch_bytes = 0usize;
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
                batch_bytes += docs.iter().map(RenderedDoc::text_bytes).sum::<usize>();
                batch.extend(docs);
            }
            if batch.len() >= REBUILD_BATCH_SIZE || batch_bytes > CATCH_UP_BATCH_MAX_BYTES {
                report.docs_written += self.insert_batch(&mut batch)?;
                batch_bytes = 0;
            }
        }
        report.docs_written += self.insert_batch(&mut batch)?;

        let tx = self.write_tx()?;
        set_positions(&tx, &seen, &seen)?;
        tx.execute(
            "DELETE FROM index_meta WHERE key = ?1",
            params![META_KEY_REBUILD_IN_PROGRESS],
        )?;
        tx.commit()?;
        Ok(report)
    }

    fn insert_batch(&mut self, docs: &mut Vec<RenderedDoc>) -> Result<usize, StoreError> {
        let tx = self.write_tx()?;
        let written = insert_rendered_docs(&tx, docs)?;
        tx.commit()?;
        docs.clear();
        Ok(written)
    }

    /// Replace the index file (or clear the index in memory) when the index is ahead, diverged, or
    /// corrupt (§3.7). If that fails, the index stays closed, and so nothing takes it for a sound
    /// one before the next attempt.
    fn recreate_empty(&mut self) -> Result<(), StoreError> {
        if let Some(paths) = self.paths.clone() {
            verify_index_paths(&paths)?;
            // SQLite deletes the WAL by its name when it closes a database, so do that first.
            self.conn = None;
            remove_index_files_checked(&paths)?;
            let conn = create_fresh_file_index(&paths, &self.store_id, self.store_epoch)?;
            self.conn = Some(conn);
        } else {
            let tx = self.write_tx()?;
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

    /// Whether this is the index in `paths`: the file that is there now, or the one that takes its
    /// place as soon as that can be created.
    pub(crate) fn is_in(&self, paths: &SiltbedPaths) -> Result<bool, StoreError> {
        match &self.conn {
            Some(conn) => has_open(conn, &paths.index_db()),
            None => Ok(self.paths.as_ref() == Some(paths)),
        }
    }

    /// The database, unless it is waiting to be replaced.
    pub(crate) fn opened(&self) -> Result<&Connection, StoreError> {
        self.conn.as_ref().ok_or(CLOSED)
    }

    fn write_tx(&mut self) -> Result<Transaction<'_>, StoreError> {
        let conn = self.conn.as_mut().ok_or(CLOSED)?;
        Ok(conn.transaction_with_behavior(TransactionBehavior::Immediate)?)
    }

    #[cfg(test)]
    pub(crate) fn connection(&self) -> &Connection {
        self.opened().unwrap()
    }
}

/// Entities that changed, as they are now, and the last change taken into account.
struct ChangedEntities {
    entities: Vec<(IndexEntity, String, Vec<RenderedDoc>)>,
    applied: ChangePosition,
    /// The last change there is. The entities may be in a state that later changes brought about.
    seen: ChangePosition,
    rows_read: usize,
}

/// Read the next changes after `after` up to `until`, stopping early if rendered text exceeds
/// [`CATCH_UP_BATCH_MAX_BYTES`] so `applied` always matches the committed entities.
fn read_changes(truth: &Connection, after: i64, until: i64) -> Result<ChangedEntities, StoreError> {
    let _snapshot = ReadSnapshotGuard::begin(truth)?;
    let mut statement = truth.prepare_cached(
        "SELECT seq, entity, entity_id, nonce FROM change_log
         WHERE seq > ?1 AND seq <= ?2 ORDER BY seq LIMIT ?3",
    )?;
    let mut rows = statement.query(params![after, until, CATCH_UP_BATCH_SIZE])?;
    let mut applied = (after, Vec::new());
    let mut rows_read = 0usize;
    let mut rendered_bytes = 0usize;
    let mut seen = BTreeSet::new();
    let mut entities = Vec::new();
    while let Some(row) = rows.next()? {
        let entity = IndexEntity::from_db(&row.get::<_, String>(1)?)?;
        let entity_id: String = row.get(2)?;
        rows_read += 1;
        applied = (row.get(0)?, row.get(3)?);
        if seen.insert((entity, entity_id.clone())) {
            let docs = render_entity(truth, entity, &entity_id)?;
            rendered_bytes += docs.iter().map(RenderedDoc::text_bytes).sum::<usize>();
            entities.push((entity, entity_id, docs));
            if rendered_bytes > CATCH_UP_BATCH_MAX_BYTES {
                break;
            }
        }
    }
    Ok(ChangedEntities {
        entities,
        applied,
        seen: read_latest_change_log_position(truth)?,
        rows_read,
    })
}

fn entity_exists(truth: &Connection, entity: IndexEntity, id: &str) -> Result<bool, StoreError> {
    let sql = match entity {
        IndexEntity::Event => "SELECT EXISTS (SELECT 1 FROM events WHERE id = ?1)",
        IndexEntity::Memory => "SELECT EXISTS (SELECT 1 FROM memories WHERE id = ?1)",
    };
    Ok(truth
        .prepare_cached(sql)?
        .query_row([id], |row| row.get(0))?)
}

fn read_change_log_nonce(truth: &Connection, seq: i64) -> Result<Option<Vec<u8>>, StoreError> {
    let mut stmt = truth.prepare_cached("SELECT nonce FROM change_log WHERE seq = ?1")?;
    let nonce: Option<Vec<u8>> = stmt.query_row([seq], |row| row.get(0)).optional()?;
    if let Some(ref bytes) = nonce
        && bytes.len() != CHANGE_LOG_NONCE_BYTES
    {
        return Err(StoreError::CorruptData {
            context: "change_log.nonce",
        });
    }
    Ok(nonce)
}

fn read_latest_change_log_position(truth: &Connection) -> Result<ChangePosition, StoreError> {
    let row: Option<ChangePosition> = truth
        .query_row(
            "SELECT seq, nonce FROM change_log ORDER BY seq DESC LIMIT 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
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

fn set_positions(
    tx: &Transaction<'_>,
    applied: &ChangePosition,
    seen: &ChangePosition,
) -> Result<(), StoreError> {
    tx.execute(
        "INSERT OR REPLACE INTO index_meta(key, value)
         VALUES ('applied_seq', ?1), ('applied_nonce', ?2), ('seen_seq', ?3), ('seen_nonce', ?4)",
        params![applied.0, applied.1, seen.0, seen.1],
    )?;
    Ok(())
}

/// The last change that is in the index, and the last one that the store had when anything was last
/// read from it. `None` if they make no sense.
fn read_positions(conn: &Connection) -> rusqlite::Result<Option<(ChangePosition, ChangePosition)>> {
    let read = |seq_key, nonce_key| -> rusqlite::Result<Option<ChangePosition>> {
        let position = match (read_meta(conn, seq_key)?, read_meta(conn, nonce_key)?) {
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

fn read_meta(conn: &Connection, key: &str) -> rusqlite::Result<Option<Value>> {
    conn.query_row("SELECT value FROM index_meta WHERE key = ?1", [key], |r| {
        r.get(0)
    })
    .optional()
}

fn clear(tx: &Transaction<'_>) -> Result<(), StoreError> {
    tx.execute("DELETE FROM docs_fts", [])?;
    tx.execute("DELETE FROM docs", [])?;
    set_positions(tx, &(0, Vec::new()), &(0, Vec::new()))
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
        insert_words.execute(params![docid, doc.words.bi, doc.words.uni, doc.words.ident])?;
    }
    Ok(docs.len())
}

/// Check `index.db`, `-wal`, and `-shm` with `symlink_metadata` (never following symlinks) and
/// verify none of them is a hard link to `store.db` or its sidecars.
fn verify_index_paths(paths: &SiltbedPaths) -> Result<bool, StoreError> {
    if !validate_existing_dir(paths.root(), "root_dir")? {
        return Ok(false);
    }
    let idx = paths.index_db();
    let wal = paths.index_db_wal();
    let shm = paths.index_db_shm();
    let base_exists = check_regular_if_exists(&idx, "index_db")?;
    let wal_exists = check_regular_if_exists(&wal, "index_wal")?;
    let shm_exists = check_regular_if_exists(&shm, "index_shm")?;
    for (p, exists) in [(&idx, base_exists), (&wal, wal_exists), (&shm, shm_exists)] {
        if exists {
            ensure_not_store_file(paths, p)?;
        }
    }
    Ok(base_exists)
}

fn ensure_not_store_file(paths: &SiltbedPaths, candidate: &Path) -> Result<(), StoreError> {
    for store_file in [paths.store_db(), paths.store_db_wal(), paths.store_db_shm()] {
        if same_file_identity(candidate, &store_file)? {
            return Err(StoreError::InvalidIndexPath {
                context: "index_same_as_store",
            });
        }
    }
    Ok(())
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

fn remove_index_files_checked(paths: &SiltbedPaths) -> Result<(), StoreError> {
    let idx = paths.index_db();
    let wal = paths.index_db_wal();
    let shm = paths.index_db_shm();
    for (p, ctx) in [(&idx, "index_db"), (&wal, "index_wal"), (&shm, "index_shm")] {
        if check_regular_if_exists(p, ctx)? {
            ensure_not_store_file(paths, p)?;
            match op_remove_file(p) {
                Ok(()) => {}
                Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                Err(err) => return Err(StoreError::Io(err)),
            }
        }
    }
    if validate_existing_dir(paths.root(), "root_dir")? {
        // Ensure prior or current deletions of stale index/WAL files are durable before recreating.
        op_fsync_dir(paths.root())?;
    }
    Ok(())
}

fn create_fresh_file_index(
    paths: &SiltbedPaths,
    store_id: &str,
    store_epoch: i64,
) -> Result<Connection, StoreError> {
    let path = paths.index_db();
    let file = create_private_empty_file(&path)?;
    drop(file);

    let result = (|| {
        let mut conn = open_connection(&path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        ensure_wal_mode(&conn)?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        initialize_fresh_index(&mut conn, store_id, store_epoch)?;
        op_fsync_dir(paths.root())?;
        Ok(conn)
    })();

    if result.is_err() {
        let _ = remove_index_files_checked(paths);
    }
    result
}

fn initialize_fresh_index(
    conn: &mut Connection,
    store_id: &str,
    store_epoch: i64,
) -> Result<(), StoreError> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    tx.execute_batch(INDEX_INIT_SQL)?;
    tx.execute(
        "INSERT INTO index_meta(key, value) VALUES
            ('store_id', ?1),
            ('store_epoch', ?2),
            ('tokenizer_version', ?3),
            ('render_version', ?4)",
        params![
            store_id,
            store_epoch,
            i64::from(INDEX_TOKENIZER_VERSION),
            i64::from(INDEX_RENDER_VERSION)
        ],
    )?;
    set_positions(&tx, &(0, Vec::new()), &(0, Vec::new()))?;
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IndexCheckScope {
    /// Full writer check: `integrity_check(1)`, schema + FTS `secure-delete = 1`,
    /// bidirectional `docs` <-> `docs_fts` parity, and `index_meta` identity/version/positions.
    Full,
    /// Read-only open check: schema + FTS `secure-delete = 1` and `index_meta`
    /// identity/version/positions without scanning the full database.
    SchemaAndMeta,
}

/// Single authoritative index verification shared by writer open, read-only open, and
/// `finish_purge` (§3.7, §3.11).
fn check_index_conn(
    conn: &Connection,
    identity: &StoreIdentity,
    scope: IndexCheckScope,
) -> Result<(), OpenError> {
    if scope == IndexCheckScope::Full {
        // Checks secondary indexes (which hard deletes rely on to find docs) as well as FTS tables.
        let status: String = conn
            .query_row("PRAGMA integrity_check(1)", [], |row| row.get(0))
            .map_err(unusable(IndexMismatchReason::IntegrityCheckFailed))?;
        if !status.eq_ignore_ascii_case("ok") {
            return Err(OpenError::Unusable(
                IndexMismatchReason::IntegrityCheckFailed,
            ));
        }
    }

    let schema_missing = unusable(IndexMismatchReason::SchemaMissing);
    // Fails if any required table is missing or the file is not a valid SQLite database.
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

    if scope == IndexCheckScope::Full {
        // Nothing would ever delete words without a row in `docs`, because it says whose they are.
        if docs_fts_differs(conn).map_err(&schema_missing)? {
            return Err(OpenError::Unusable(IndexMismatchReason::DocsMismatch));
        }
    }

    let corrupt = unusable(IndexMismatchReason::MetaCorrupt);
    let read = |key: &str| read_meta(conn, key).map_err(&corrupt);
    if read(META_KEY_REBUILD_IN_PROGRESS)?.is_some() {
        return Err(OpenError::Unusable(IndexMismatchReason::IncompleteRebuild));
    }
    for (key, expected, mismatch) in [
        (
            "store_id",
            Value::from(identity.store_id.clone()),
            IndexMismatchReason::StoreIdMismatch,
        ),
        (
            "store_epoch",
            Value::from(identity.store_epoch),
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
    if read_positions(conn).map_err(&corrupt)?.is_none() {
        return Err(OpenError::Unusable(IndexMismatchReason::MetaCorrupt));
    }

    Ok(())
}

fn docs_fts_differs(conn: &Connection) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM docs d WHERE NOT EXISTS
                        (SELECT 1 FROM docs_fts_docsize f WHERE f.id = d.docid))
             OR EXISTS (SELECT 1 FROM docs_fts_docsize f WHERE NOT EXISTS
                        (SELECT 1 FROM docs d WHERE d.docid = f.id))",
        [],
        |row| row.get(0),
    )
}

/// Open an index, and check that it is complete and of this store.
///
/// Full `integrity_check(1)` and `docs`/`docs_fts` parity scan run only for the writer; readers
/// verify schema and metadata without scanning the entire database on every open (§3.7).
fn open_existing(
    path: &Path,
    read_only: bool,
    identity: &StoreIdentity,
) -> Result<Connection, OpenError> {
    let access = if read_only {
        OpenFlags::SQLITE_OPEN_READ_ONLY
    } else {
        OpenFlags::SQLITE_OPEN_READ_WRITE
    };
    let scope = if read_only {
        IndexCheckScope::SchemaAndMeta
    } else {
        IndexCheckScope::Full
    };
    let conn = open_connection(path, access).map_err(unusable(IndexMismatchReason::OpenFailed))?;
    check_index_conn(&conn, identity, scope)?;
    Ok(conn)
}
