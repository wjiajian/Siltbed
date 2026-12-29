//! Per-model local vector store (`<root>/vectors/<spec_id>.db`) per `docs/MODULES_AND_ACCESS.md` §4.
//!
//! Stores precomputed embeddings separately from `index.db` so tokenizer/FTS rebuilds never force
//! recomputation. A vector database is always discardable: corruption, format/store/dimension
//! mismatches recreate it, while `store_epoch` or `change_log` divergence keeps reusable vectors
//! and re-enqueues surviving entities.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Instant;

use rusqlite::types::{Value, ValueRef};
use rusqlite::{
    Connection, ErrorCode, OpenFlags, OptionalExtension, Transaction, TransactionBehavior, params,
};
use siltbed_core::hash::CanonicalHasher;
use siltbed_core::ids::{EventId, MemoryId};
use siltbed_core::model::QuotedSpan;
use siltbed_core::own_words::has_fallback_t3_instructions_prefix;
use siltbed_core::paths::SiltbedPaths;

use crate::backup::{
    INDEX_FILE_NAMES, STORE_FILE_NAMES, create_private_empty_file, ensure_private_dir,
    op_fsync_dir, op_remove_file, same_file_identity, set_file_mode_0600, validate_existing_dir,
};
use crate::egress::WithholdReason;
use crate::index::CATCH_UP_BATCH_SIZE;
use crate::index_render::{
    IndexEntity, active_memory_version_ids, entity_exists, render_entity_texts,
};
use crate::truth::{
    ChangePosition, ReadSnapshotGuard, StoreIdentity, TruthStore, change_positions_match_truth,
    ensure_wal_mode, forget_clean_pages, has_open, is_busy_or_locked, map_sqlite_err,
    open_connection, parse_change_positions, read_latest_change_log_position, truncate_wal,
};
use crate::{INDEX_RENDER_VERSION, StoreError, assert_sqlite_version, parse_json};

pub use crate::index_render::ChunkText;

/// On-disk schema/format version of `<root>/vectors/<spec_id>.db`.
pub const VECTOR_STORE_VERSION: u32 = 1;

/// Consecutive embedding failures after which an entity is skipped until reset or modified.
pub const MAX_VECTOR_FAILURES: u32 = 3;

const DOMAIN_VECTOR_ENTITY_TEXTS: &str = "siltbed:vector_entity_texts:v1";
const META_KEY_RESYNC_PENDING: &str = "resync_pending";
const META_KEY_CONSENT_REVISION: &str = "consent_revision";
const META_KEY_RENDER_VERSION: &str = "render_version";
const VECTOR_SIDECAR_SUFFIXES: [&str; 3] = ["-wal", "-shm", "-journal"];
const SEARCH_DEADLINE_CHECK_BATCH: usize = 256;

const VECTOR_WITHHELD_DDL: &str = r"
CREATE TABLE IF NOT EXISTS withheld (
    entity TEXT NOT NULL CHECK (entity IN ('event', 'memory')),
    entity_id TEXT NOT NULL,
    reason TEXT NOT NULL CHECK (reason IN ('unapproved', 'secret')),
    PRIMARY KEY (entity, entity_id)
) STRICT, WITHOUT ROWID;
";

const VECTOR_INIT_SQL: &str = r"
CREATE TABLE meta (
    key TEXT PRIMARY KEY,
    value ANY NOT NULL
) STRICT, WITHOUT ROWID;

CREATE TABLE vectors (
    entity TEXT NOT NULL CHECK (entity IN ('event', 'memory')),
    entity_id TEXT NOT NULL,
    version_id TEXT NOT NULL DEFAULT '',
    chunk_no INTEGER NOT NULL CHECK (chunk_no >= 0),
    part_no INTEGER NOT NULL CHECK (part_no >= 0),
    text_hash BLOB NOT NULL CHECK (length(text_hash) = 32),
    vector BLOB NOT NULL,
    PRIMARY KEY (entity, entity_id, version_id, chunk_no, part_no)
-- Keeps its rowid: rows are up to 4 KB, which is too much for the nodes of a key B-tree.
) STRICT;

CREATE INDEX ix_vectors_text_hash ON vectors(text_hash);

CREATE TABLE pending (
    entity TEXT NOT NULL CHECK (entity IN ('event', 'memory')),
    entity_id TEXT NOT NULL,
    sort_time INTEGER NOT NULL,
    enqueued_at INTEGER NOT NULL,
    failures INTEGER NOT NULL DEFAULT 0 CHECK (failures >= 0),
    PRIMARY KEY (entity, entity_id)
) STRICT, WITHOUT ROWID;

CREATE INDEX ix_pending_order
ON pending(entity, sort_time DESC, entity_id ASC)
WHERE failures < 3;

CREATE TABLE IF NOT EXISTS withheld (
    entity TEXT NOT NULL CHECK (entity IN ('event', 'memory')),
    entity_id TEXT NOT NULL,
    reason TEXT NOT NULL CHECK (reason IN ('unapproved', 'secret')),
    PRIMARY KEY (entity, entity_id)
) STRICT, WITHOUT ROWID;
";

/// Entity tracked by a [`VectorStore`].
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum VectorEntity {
    Memory(MemoryId),
    Event(EventId),
}

impl VectorEntity {
    fn index_entity(&self) -> IndexEntity {
        match self {
            Self::Memory(_) => IndexEntity::Memory,
            Self::Event(_) => IndexEntity::Event,
        }
    }

    fn entity_id(&self) -> &str {
        match self {
            Self::Memory(id) => id.as_str(),
            Self::Event(id) => id.as_str(),
        }
    }
}

/// Current rendered text chunks of one pending entity, ready to be split and embedded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EntityTexts {
    pub entity: VectorEntity,
    /// Canonical SHA-256 hash of `(entity, chunks)` verified by [`VectorStore::commit`].
    pub texts_hash: [u8; 32],
    pub chunks: Vec<ChunkText>,
}

/// One embedded sub-chunk ready to be stored in `vectors`.
#[derive(Debug, Clone, PartialEq)]
pub struct PartVector {
    /// Memory version ID (`""` for events).
    pub version_id: String,
    pub chunk_no: usize,
    pub part_no: usize,
    /// SHA-256 hash of the exact embedded text part (for lookup via `vector_of_text`).
    pub text_hash: [u8; 32],
    pub vector: Vec<f32>,
}

/// Computed vectors for one [`EntityTexts`].
#[derive(Debug, Clone, PartialEq)]
pub struct EntityVectors {
    pub entity: VectorEntity,
    /// Must match the [`EntityTexts::texts_hash`] observed when the texts were read.
    pub texts_hash: [u8; 32],
    pub parts: Vec<PartVector>,
}

/// Summary returned by [`VectorStore::commit`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CommitReport {
    /// Entities whose vectors were written (or cleanly cleared when already empty).
    pub committed: usize,
    /// Entities not written because their truth-store text changed or they vanished before commit.
    pub stale: usize,
}

/// Progress and disk usage snapshot returned by [`VectorStore::progress`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct VectorProgress {
    pub vectors_stored: usize,
    pub entities_stored: usize,
    pub pending_memories: usize,
    pub pending_events: usize,
    pub skipped_entities: usize,
    pub withheld_unapproved: usize,
    pub withheld_secret: usize,
    pub oldest_enqueued_at: Option<i64>,
    pub file_bytes: u64,
}

/// One semantic candidate returned by [`VectorStore::search`] (§4.6).
#[derive(Debug, Clone, PartialEq)]
pub struct VectorHit {
    pub entity: VectorEntity,
    /// Memory version ID (`""` for events).
    pub version_id: String,
    pub chunk_no: usize,
    /// Index into the query slice that achieved the highest cosine similarity.
    pub query_index: usize,
    pub similarity: f64,
}

/// Handle to one per-model vector database (`<root>/vectors/<spec_id>.db`).
pub struct VectorStore {
    conn: Connection,
    paths: SiltbedPaths,
    spec_id: String,
    store_id: String,
    dimensions: usize,
}

impl VectorStore {
    /// Open or create `<root>/vectors/<spec_id>.db` for `identity` and `dimensions`.
    ///
    /// Corrupt files or format / `store_id` / `spec_id` / dimension mismatches are removed
    /// (regular files matching `<64 lowercase hex>.db[sidecar]` only) and recreated.
    /// `store_epoch` mismatches keep the existing vectors so the first [`Self::catch_up`]
    /// can prune vanished entities and re-enqueue surviving ones without losing reusable vectors.
    pub fn open(
        paths: &SiltbedPaths,
        identity: &StoreIdentity,
        spec_id: &str,
        dimensions: usize,
    ) -> Result<Self, StoreError> {
        assert_sqlite_version()?;
        validate_spec_id(spec_id)?;
        validate_dimensions(dimensions)?;

        let vectors_dir = paths.vectors_dir();
        let _ = ensure_private_dir(&vectors_dir, "vectors_dir")?;

        let db_path = vector_db_path(&vectors_dir, spec_id);
        let base_exists = verify_vector_paths(paths, &vectors_dir, spec_id)?;

        if base_exists {
            match open_existing(&db_path, identity, spec_id, dimensions) {
                Ok(conn) => {
                    ensure_wal_mode(&conn)?;
                    conn.pragma_update(None, "synchronous", "NORMAL")
                        .map_err(map_vector_sqlite_err)?;
                    // Add `withheld` in place for pre-existing v1 vector DBs without discarding
                    // any already-computed local vectors (§4.7).
                    conn.execute_batch(VECTOR_WITHHELD_DDL)
                        .map_err(map_vector_sqlite_err)?;
                    set_file_mode_0600(&db_path)?;
                    return Ok(Self {
                        conn,
                        paths: paths.clone(),
                        spec_id: spec_id.to_string(),
                        store_id: identity.store_id.clone(),
                        dimensions,
                    });
                }
                Err(OpenError::Unusable) => {}
                Err(OpenError::Failed(err)) => return Err(err),
            }
        }

        remove_spec_files_checked(paths, &vectors_dir, spec_id)?;
        let conn = create_fresh_vector_store(
            paths,
            &vectors_dir,
            spec_id,
            &identity.store_id,
            identity.store_epoch,
            dimensions,
        )?;
        Ok(Self {
            conn,
            paths: paths.clone(),
            spec_id: spec_id.to_string(),
            store_id: identity.store_id.clone(),
            dimensions,
        })
    }

    pub fn spec_id(&self) -> &str {
        &self.spec_id
    }

    pub fn dimensions(&self) -> usize {
        self.dimensions
    }

    /// Synchronize `pending` and deleted rows with `truth`'s `change_log`.
    ///
    /// On first catch-up of a fresh store, or whenever `store_epoch` or `change_log` nonces
    /// diverge (e.g., after `restore_backup` or a lost commit), deletes entities absent from
    /// `truth` and re-enqueues all surviving entities in one transaction while preserving
    /// existing vectors for reuse.
    pub fn catch_up(&mut self, truth: &TruthStore, now_ms: i64) -> Result<(), StoreError> {
        self.catch_up_with_revision(truth, now_ms, None)
    }

    /// Synchronize `pending`, `withheld`, and deleted rows with `truth`'s `change_log`,
    /// additionally triggering a vector-preserving resync whenever `expected_consent_revision`
    /// differs from the last processed revision stored in `meta` (§4.7).
    pub fn catch_up_with_revision(
        &mut self,
        truth: &TruthStore,
        now_ms: i64,
        expected_consent_revision: Option<i64>,
    ) -> Result<(), StoreError> {
        self.catch_up_inner(truth, now_ms, expected_consent_revision, None)
    }

    #[cfg(test)]
    pub(crate) fn catch_up_fail_render_upgrade(
        &mut self,
        truth: &TruthStore,
        now_ms: i64,
        fail_after: usize,
    ) -> Result<(), StoreError> {
        self.catch_up_inner(
            truth,
            now_ms,
            None,
            Some(CatchUpFault::DuringRenderUpgrade(fail_after)),
        )
    }

    #[cfg(test)]
    pub(crate) fn catch_up_fail_before_replay(
        &mut self,
        truth: &TruthStore,
        now_ms: i64,
    ) -> Result<(), StoreError> {
        self.catch_up_inner(truth, now_ms, None, Some(CatchUpFault::BeforeReplayCommit))
    }

    fn inspect_catch_up_state(
        &self,
        truth: &TruthStore,
        expected_consent_revision: Option<i64>,
    ) -> Result<CatchUpPlan, StoreError> {
        let resync_pending = read_meta(&self.conn, META_KEY_RESYNC_PENDING)
            .map_err(map_vector_sqlite_err)?
            .is_some();
        let db_epoch = read_meta_i64(&self.conn, "store_epoch").map_err(map_vector_sqlite_err)?;
        let db_consent_rev =
            read_meta_i64(&self.conn, META_KEY_CONSENT_REVISION).map_err(map_vector_sqlite_err)?;
        let db_render_version = read_render_version(&self.conn).map_err(map_vector_sqlite_err)?;
        let needs_render_upgrade = db_render_version < i64::from(INDEX_RENDER_VERSION);
        let positions = read_positions(&self.conn).map_err(map_vector_sqlite_err)?;
        let consent_rev_mismatch =
            expected_consent_revision.is_some_and(|expected| db_consent_rev != Some(expected));

        let (target_seq, needs_resync) = {
            let _snap = ReadSnapshotGuard::begin(truth.connection())?;
            let truth_epoch = truth.store_epoch()?;
            let target_seq = truth.max_change_seq()?;
            let needs_resync =
                if resync_pending || db_epoch != Some(truth_epoch) || consent_rev_mismatch {
                    true
                } else if let Some((ref applied, ref seen)) = positions {
                    !change_positions_match_truth(truth.connection(), applied, seen)?
                } else {
                    true
                };
            (target_seq, needs_resync)
        };

        if needs_resync {
            return Ok(CatchUpPlan::Resync {
                drop_render_affected: needs_render_upgrade,
            });
        }
        match (db_epoch, positions) {
            (Some(expected_epoch), Some((applied, seen))) => Ok(CatchUpPlan::Incremental {
                expected_epoch,
                applied,
                seen,
                target_seq,
                needs_render_upgrade,
            }),
            _ => Ok(CatchUpPlan::Resync {
                drop_render_affected: needs_render_upgrade,
            }),
        }
    }

    fn catch_up_inner(
        &mut self,
        truth: &TruthStore,
        now_ms: i64,
        expected_consent_revision: Option<i64>,
        fault: Option<CatchUpFault>,
    ) -> Result<(), StoreError> {
        if now_ms < 0 {
            return Err(StoreError::InvalidTimestamp {
                context: "vector_catch_up_timestamp",
            });
        }
        self.verify_truth_store_id(truth)?;

        let (
            expected_epoch,
            mut current_applied,
            mut current_seen,
            target_seq,
            needs_render_upgrade,
        ) = match self.inspect_catch_up_state(truth, expected_consent_revision)? {
            CatchUpPlan::Resync {
                drop_render_affected,
            } => {
                return self.resync_from_truth(
                    truth,
                    now_ms,
                    expected_consent_revision,
                    drop_render_affected,
                );
            }
            CatchUpPlan::Incremental {
                expected_epoch,
                applied,
                seen,
                target_seq,
                needs_render_upgrade,
            } => (
                expected_epoch,
                applied,
                seen,
                target_seq,
                needs_render_upgrade,
            ),
        };

        if needs_render_upgrade {
            let fail_after = fault.and_then(CatchUpFault::render_upgrade_fail_after);
            let upgraded = self.upgrade_render_version(
                truth,
                expected_epoch,
                &current_applied,
                &current_seen,
                now_ms,
                fail_after,
            )?;
            if !upgraded {
                return self.resync_from_truth(truth, now_ms, expected_consent_revision, true);
            }
        }

        let mut saw_event_changes = false;
        while current_applied.0 < target_seq {
            let Some(batch) = read_change_batch(
                truth,
                expected_epoch,
                &current_applied,
                &current_seen,
                target_seq,
            )?
            else {
                return self.resync_from_truth(truth, now_ms, expected_consent_revision, false);
            };
            if batch.rows_read == 0 {
                return self.resync_from_truth(truth, now_ms, expected_consent_revision, false);
            }

            if batch
                .actions
                .iter()
                .any(|(entity, _, _)| *entity == IndexEntity::Event)
            {
                saw_event_changes = true;
            }

            self.apply_change_batch(&batch, now_ms, fault)?;
            current_applied = batch.applied;
            current_seen = batch.seen;
        }

        // Sessions often arrive after memories written from them: whenever new event changes are
        // processed for an online provider, re-enqueue memories previously withheld as `unapproved`
        // once so they can be re-evaluated against newly ingested sessions without spinning (§4.7).
        if saw_event_changes && expected_consent_revision.is_some() {
            self.requeue_unapproved_memories(truth, now_ms)?;
        }
        Ok(())
    }

    fn apply_change_batch(
        &mut self,
        batch: &ChangeBatch,
        now_ms: i64,
        fault: Option<CatchUpFault>,
    ) -> Result<(), StoreError> {
        let tx = self.write_tx()?;
        for (entity, entity_id, action) in &batch.actions {
            match action {
                EntitySyncAction::Delete => {
                    delete_entity_rows(&tx, *entity, entity_id)?;
                }
                EntitySyncAction::Enqueue { sort_time } => {
                    delete_entity_withheld(&tx, *entity, entity_id)?;
                    upsert_pending(&tx, *entity, entity_id, *sort_time, now_ms)?;
                }
            }
        }
        set_positions(&tx, &batch.applied, &batch.seen)?;
        if fault.is_some_and(CatchUpFault::fail_before_replay) {
            return Err(StoreError::VectorStore {
                reason: "injected_replay_failure",
            });
        }
        tx.commit().map_err(map_vector_sqlite_err)?;
        Ok(())
    }

    /// Fetch current rendered texts for pending entities: memories first, then events from newest
    /// to oldest (`COALESCE(occurred_at, recorded_at)`), stopping once `limit` entities or about
    /// `max_chars` characters have been collected (always returning at least one if any exist and
    /// `limit > 0`).
    pub fn pending_texts(
        &self,
        truth: &TruthStore,
        limit: usize,
        max_chars: usize,
    ) -> Result<Vec<EntityTexts>, StoreError> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        self.verify_truth_store_id(truth)?;

        let _snap = ReadSnapshotGuard::begin(truth.connection())?;
        self.ensure_aligned_with_truth_in_snapshot(truth)?;

        let mut out = Vec::new();
        let mut total_chars = 0usize;

        for entity_kind in [IndexEntity::Memory, IndexEntity::Event] {
            if out.len() >= limit {
                break;
            }
            let candidates =
                self.load_pending_candidates(entity_kind, limit.saturating_sub(out.len()))?;
            for entity_id in candidates {
                let chunks = render_entity_texts(truth.connection(), entity_kind, &entity_id)?;
                let entity_chars: usize = chunks.iter().map(|c| c.text.chars().count()).sum();
                if !out.is_empty() && total_chars.saturating_add(entity_chars) > max_chars {
                    return Ok(out);
                }
                let texts_hash = compute_entity_texts_hash(entity_kind, &chunks);
                let entity = match entity_kind {
                    IndexEntity::Memory => VectorEntity::Memory(MemoryId::from_raw(entity_id)),
                    IndexEntity::Event => VectorEntity::Event(EventId::from_raw(entity_id)),
                };
                total_chars = total_chars.saturating_add(entity_chars);
                out.push(EntityTexts {
                    entity,
                    texts_hash,
                    chunks,
                });
                if out.len() >= limit {
                    return Ok(out);
                }
            }
        }

        Ok(out)
    }

    /// Look up an existing vector for identical embedded part text so callers can skip recomputing.
    pub fn vector_of_text(&self, text_hash: &[u8; 32]) -> Result<Option<Vec<f32>>, StoreError> {
        let blob: Option<Vec<u8>> = self
            .conn
            .prepare_cached("SELECT vector FROM vectors WHERE text_hash = ?1 LIMIT 1")
            .map_err(map_vector_sqlite_err)?
            .query_row(params![text_hash.as_slice()], |row| row.get(0))
            .optional()
            .map_err(map_vector_sqlite_err)?;
        Ok(blob.and_then(|bytes| decode_vector(&bytes, self.dimensions)))
    }

    /// Verify every entity's current truth-store text in one read snapshot, then write unchanged
    /// entities in one transaction. Vanished or now-empty entities have their rows and `pending`
    /// entry removed without writing stale vectors; modified entities are skipped and left pending.
    pub fn commit(
        &mut self,
        truth: &TruthStore,
        done: Vec<EntityVectors>,
    ) -> Result<CommitReport, StoreError> {
        validate_commit_inputs(&done, self.dimensions)?;
        self.verify_truth_store_id(truth)?;
        if done.is_empty() {
            return Ok(CommitReport::default());
        }

        let mut plan = Vec::with_capacity(done.len());
        let mut report = CommitReport::default();

        let seen = {
            let _snap = ReadSnapshotGuard::begin(truth.connection())?;
            self.ensure_aligned_with_truth_in_snapshot(truth)?;
            let seen = read_latest_change_log_position(truth.connection())?;

            for item in done {
                let kind = item.entity.index_entity();
                let eid = item.entity.entity_id();
                let current_chunks = render_entity_texts(truth.connection(), kind, eid)?;
                let current_hash = compute_entity_texts_hash(kind, &current_chunks);

                if current_hash == item.texts_hash {
                    validate_parts_match_chunks(&item.parts, &current_chunks)?;
                    report.committed += 1;
                    plan.push(CommitAction::Replace {
                        entity: kind,
                        entity_id: eid.to_string(),
                        parts: item.parts,
                    });
                } else if current_chunks.is_empty() {
                    // Entity disappeared or was archived/superseded before commit: drop stale rows
                    // and clear pending rather than writing vectors for deleted text.
                    report.stale += 1;
                    plan.push(CommitAction::Delete {
                        entity: kind,
                        entity_id: eid.to_string(),
                    });
                } else {
                    report.stale += 1;
                }
            }

            seen
        };

        if plan.is_empty() {
            return Ok(report);
        }

        let tx = self.write_tx()?;
        for action in plan {
            match action {
                CommitAction::Delete { entity, entity_id } => {
                    delete_entity_rows(&tx, entity, &entity_id)?;
                }
                CommitAction::Replace {
                    entity,
                    entity_id,
                    parts,
                } => {
                    delete_entity_vectors(&tx, entity, &entity_id)?;
                    insert_part_vectors(&tx, entity, &entity_id, &parts)?;
                    delete_entity_pending(&tx, entity, &entity_id)?;
                    delete_entity_withheld(&tx, entity, &entity_id)?;
                }
            }
        }
        // Record the latest truth change_log position observed in the read snapshot without moving
        // `applied_*`, so a lost truth commit is detected on the next `catch_up`.
        set_seen_position(&tx, &seen)?;
        tx.commit().map_err(map_vector_sqlite_err)?;

        Ok(report)
    }

    /// Increment failure count for each entity; entities reaching [`MAX_VECTOR_FAILURES`] are
    /// skipped by [`Self::pending_texts`] until modified or reset.
    pub fn mark_failed(&mut self, entities: &[VectorEntity]) -> Result<(), StoreError> {
        if entities.is_empty() {
            return Ok(());
        }
        let unique: BTreeSet<&VectorEntity> = entities.iter().collect();
        let tx = self.write_tx()?;
        {
            let mut stmt = tx
                .prepare_cached(
                    "UPDATE pending SET failures = failures + 1
                     WHERE entity = ?1 AND entity_id = ?2",
                )
                .map_err(map_vector_sqlite_err)?;
            for entity in unique {
                stmt.execute(params![entity.index_entity().as_str(), entity.entity_id()])
                    .map_err(map_vector_sqlite_err)?;
            }
        }
        tx.commit().map_err(map_vector_sqlite_err)?;
        Ok(())
    }

    /// Immediately mark entities as skipped (`failures = MAX_VECTOR_FAILURES`) so an entity that
    /// was individually rejected by a remote provider while sibling entities succeeded is not
    /// re-sent alone and falsely treated as a global provider outage (§4.7).
    pub fn mark_skipped(&mut self, entities: &[VectorEntity]) -> Result<(), StoreError> {
        if entities.is_empty() {
            return Ok(());
        }
        let max_failures = i64::from(MAX_VECTOR_FAILURES);
        let unique: BTreeSet<&VectorEntity> = entities.iter().collect();
        let tx = self.write_tx()?;
        {
            let mut stmt = tx
                .prepare_cached(
                    "UPDATE pending SET failures = max(failures, ?3)
                     WHERE entity = ?1 AND entity_id = ?2",
                )
                .map_err(map_vector_sqlite_err)?;
            for entity in unique {
                stmt.execute(params![
                    entity.index_entity().as_str(),
                    entity.entity_id(),
                    max_failures,
                ])
                .map_err(map_vector_sqlite_err)?;
            }
        }
        tx.commit().map_err(map_vector_sqlite_err)?;
        Ok(())
    }

    /// Reset all failure counts so previously skipped entities can be retried.
    pub fn reset_failures(&mut self) -> Result<(), StoreError> {
        let tx = self.write_tx()?;
        tx.execute("UPDATE pending SET failures = 0 WHERE failures > 0", [])
            .map_err(map_vector_sqlite_err)?;
        tx.commit().map_err(map_vector_sqlite_err)?;
        Ok(())
    }

    /// Move disallowed/secret entities out of `pending`, delete any previously stored vectors for
    /// them, and record their ID and reason in `withheld` (§4.7). Entities that have already
    /// vanished from `truth` are removed completely without writing a `withheld` entry.
    pub fn mark_withheld(
        &mut self,
        truth: &TruthStore,
        items: &[(VectorEntity, WithholdReason)],
    ) -> Result<(), StoreError> {
        if items.is_empty() {
            return Ok(());
        }
        self.verify_truth_store_id(truth)?;

        let mut actions: Vec<(IndexEntity, String, Option<WithholdReason>)> =
            Vec::with_capacity(items.len());
        {
            let _snap = ReadSnapshotGuard::begin(truth.connection())?;
            let mut seen = HashSet::with_capacity(items.len());
            for (entity, reason) in items {
                if !seen.insert(entity) {
                    continue;
                }
                let kind = entity.index_entity();
                let eid = entity.entity_id();
                let alive = pending_entity_alive_in_truth(truth.connection(), kind, eid)?;
                actions.push((kind, eid.to_owned(), alive.then_some(*reason)));
            }
        }

        let tx = self.write_tx()?;
        for (entity, entity_id, reason_opt) in actions {
            delete_entity_vectors(&tx, entity, &entity_id)?;
            delete_entity_pending(&tx, entity, &entity_id)?;
            if let Some(reason) = reason_opt {
                tx.prepare_cached(
                    "INSERT INTO withheld(entity, entity_id, reason)
                     VALUES (?1, ?2, ?3)
                     ON CONFLICT(entity, entity_id) DO UPDATE SET reason = excluded.reason",
                )
                .map_err(map_vector_sqlite_err)?
                .execute(params![entity.as_str(), entity_id, reason.as_str()])
                .map_err(map_vector_sqlite_err)?;
            } else {
                delete_entity_withheld(&tx, entity, &entity_id)?;
            }
        }
        tx.commit().map_err(map_vector_sqlite_err)?;
        Ok(())
    }

    /// Re-enqueue surviving memories previously withheld as `unapproved` (called after new event
    /// changes arrive for an online provider, since sessions may be ingested after memories, §4.7).
    fn requeue_unapproved_memories(
        &mut self,
        truth: &TruthStore,
        now_ms: i64,
    ) -> Result<(), StoreError> {
        let mut stmt = self
            .conn
            .prepare_cached(
                "SELECT entity_id FROM withheld WHERE entity = 'memory' AND reason = 'unapproved'",
            )
            .map_err(map_vector_sqlite_err)?;
        let memory_ids: Vec<String> = stmt
            .query_map([], |r| r.get::<_, String>(0))
            .map_err(map_vector_sqlite_err)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(map_vector_sqlite_err)?;
        drop(stmt);
        if memory_ids.is_empty() {
            return Ok(());
        }

        let mut to_enqueue = Vec::with_capacity(memory_ids.len());
        {
            let _snap = ReadSnapshotGuard::begin(truth.connection())?;
            for mid in &memory_ids {
                if let EntitySyncAction::Enqueue { sort_time } =
                    inspect_entity_sync_action(truth.connection(), IndexEntity::Memory, mid)?
                {
                    to_enqueue.push((mid.clone(), sort_time));
                }
            }
        }

        let tx = self.write_tx()?;
        tx.execute(
            "DELETE FROM withheld WHERE entity = 'memory' AND reason = 'unapproved'",
            [],
        )
        .map_err(map_vector_sqlite_err)?;
        for (mid, sort_time) in to_enqueue {
            upsert_pending(&tx, IndexEntity::Memory, &mid, sort_time, now_ms)?;
        }
        tx.commit().map_err(map_vector_sqlite_err)?;
        Ok(())
    }

    /// Re-enqueue surviving `withheld` entities into `pending` (called on config reload so
    /// entities that became eligible after project `no_egress`/merge changes are retried, §4.7).
    pub fn requeue_withheld(&mut self, truth: &TruthStore, now_ms: i64) -> Result<(), StoreError> {
        self.verify_truth_store_id(truth)?;
        let existing = load_distinct_withheld_entities(&self.conn)?;
        if existing.is_empty() {
            return Ok(());
        }

        let mut to_enqueue = Vec::new();
        {
            let _snap = ReadSnapshotGuard::begin(truth.connection())?;
            for (entity, entity_id) in existing {
                match inspect_entity_sync_action(truth.connection(), entity, &entity_id)? {
                    EntitySyncAction::Enqueue { sort_time } => {
                        to_enqueue.push((entity, entity_id, sort_time));
                    }
                    EntitySyncAction::Delete => {}
                }
            }
        }

        let tx = self.write_tx()?;
        tx.execute("DELETE FROM withheld", [])
            .map_err(map_vector_sqlite_err)?;
        for (entity, entity_id, sort_time) in to_enqueue {
            upsert_pending(&tx, entity, &entity_id, sort_time, now_ms)?;
        }
        tx.commit().map_err(map_vector_sqlite_err)?;
        Ok(())
    }

    /// Return stored vector counts, pending counts, skipped count, withheld counts, oldest pending
    /// enqueue time, and total on-disk bytes for this vector database (including its SQLite sidecars).
    pub fn progress(&self) -> Result<VectorProgress, StoreError> {
        let max_failures = i64::from(MAX_VECTOR_FAILURES);
        let (
            vectors_stored,
            entities_stored,
            pending_memories,
            pending_events,
            skipped_entities,
            withheld_unapproved,
            withheld_secret,
            oldest_enqueued_at,
        ) = {
            let _snap = ReadSnapshotGuard::begin(&self.conn).map_err(map_vector_store_err)?;
            let vectors_stored = query_vector_count(&self.conn, "SELECT COUNT(*) FROM vectors")?;
            let entities_stored = query_vector_count(
                &self.conn,
                "SELECT COUNT(*) FROM (SELECT DISTINCT entity, entity_id FROM vectors)",
            )?;
            let pending_memories = query_vector_count_param(
                &self.conn,
                "SELECT COUNT(*) FROM pending WHERE entity = 'memory' AND failures < ?1",
                max_failures,
            )?;
            let pending_events = query_vector_count_param(
                &self.conn,
                "SELECT COUNT(*) FROM pending WHERE entity = 'event' AND failures < ?1",
                max_failures,
            )?;
            let skipped_entities = query_vector_count_param(
                &self.conn,
                "SELECT COUNT(*) FROM pending WHERE failures >= ?1",
                max_failures,
            )?;
            let (withheld_unapproved, withheld_secret) = if has_withheld_table(&self.conn)? {
                (
                    query_vector_count(
                        &self.conn,
                        "SELECT COUNT(*) FROM withheld WHERE reason = 'unapproved'",
                    )?,
                    query_vector_count(
                        &self.conn,
                        "SELECT COUNT(*) FROM withheld WHERE reason = 'secret'",
                    )?,
                )
            } else {
                (0, 0)
            };
            let oldest_enqueued_at: Option<i64> = self
                .conn
                .prepare_cached("SELECT MIN(enqueued_at) FROM pending WHERE failures < ?1")
                .map_err(map_vector_sqlite_err)?
                .query_row([max_failures], |row| row.get(0))
                .map_err(map_vector_sqlite_err)?;
            (
                vectors_stored,
                entities_stored,
                pending_memories,
                pending_events,
                skipped_entities,
                withheld_unapproved,
                withheld_secret,
                oldest_enqueued_at,
            )
        };

        let file_bytes = spec_files_total_bytes(&self.paths.vectors_dir(), &self.spec_id)?;
        Ok(VectorProgress {
            vectors_stored,
            entities_stored,
            pending_memories,
            pending_events,
            skipped_entities,
            withheld_unapproved,
            withheld_secret,
            oldest_enqueued_at,
            file_bytes,
        })
    }

    /// Sequentially scan `vectors`, taking each row's maximum cosine similarity across `queries`
    /// (unit-length vectors), keeping rows at or above `threshold` and only the single closest
    /// chunk per event or memory version (§4.6).
    ///
    /// Computes dot products directly from SQLite blob bytes without per-row allocations and avoids
    /// allocating any strings for rows below `threshold`. When `deadline` is set, stops and
    /// returns `StoreError::VectorStore { reason: "deadline_exceeded" }` once the deadline passes.
    pub fn search(
        &self,
        queries: &[Vec<f32>],
        threshold: f64,
        deadline: Option<Instant>,
    ) -> Result<Vec<VectorHit>, StoreError> {
        self.search_with_now(queries, threshold, deadline, Instant::now)
    }

    #[allow(clippy::too_many_lines)]
    fn search_with_now(
        &self,
        queries: &[Vec<f32>],
        threshold: f64,
        deadline: Option<Instant>,
        mut now: impl FnMut() -> Instant,
    ) -> Result<Vec<VectorHit>, StoreError> {
        if queries.is_empty() || !threshold.is_finite() {
            return Ok(Vec::new());
        }
        for q in queries {
            if q.len() != self.dimensions || !q.iter().all(|v| v.is_finite()) {
                return Err(StoreError::VectorStore {
                    reason: "query_vector_invalid",
                });
            }
        }
        if deadline.is_some_and(|d| now() >= d) {
            return Err(StoreError::VectorStore {
                reason: "deadline_exceeded",
            });
        }

        let Some(expected_bytes) = self.dimensions.checked_mul(4) else {
            return Err(StoreError::VectorStore {
                reason: "vector_dimensions_overflow",
            });
        };

        let _snap = ReadSnapshotGuard::begin(&self.conn).map_err(map_vector_store_err)?;
        if read_render_version(&self.conn).map_err(map_vector_sqlite_err)?
            != i64::from(INDEX_RENDER_VERSION)
        {
            return Err(StoreError::VectorStore {
                reason: "resync_required",
            });
        }
        let mut stmt = self
            .conn
            .prepare_cached("SELECT entity, entity_id, version_id, chunk_no, vector FROM vectors")
            .map_err(map_vector_sqlite_err)?;
        let mut rows = stmt.query([]).map_err(map_vector_sqlite_err)?;

        // Keyed by `(entity, entity_id, version_id)` so each event and each memory version keeps
        // only its single highest-similarity chunk.
        let mut best: HashMap<(IndexEntity, String, String), (usize, usize, f64)> = HashMap::new();
        let mut scanned: usize = 0;

        while let Some(row) = rows.next().map_err(map_vector_sqlite_err)? {
            scanned += 1;
            if scanned.is_multiple_of(SEARCH_DEADLINE_CHECK_BATCH)
                && deadline.is_some_and(|d| now() >= d)
            {
                return Err(StoreError::VectorStore {
                    reason: "deadline_exceeded",
                });
            }
            let ValueRef::Blob(blob) = row.get_ref(4).map_err(map_vector_sqlite_err)? else {
                continue;
            };
            if blob.len() != expected_bytes {
                continue;
            }
            let Some((query_index, similarity)) = best_dot_le_f32(blob, queries) else {
                continue;
            };
            if similarity < threshold {
                continue;
            }

            let Ok(entity_str) = row.get_ref(0).map_err(map_vector_sqlite_err)?.as_str() else {
                continue;
            };
            let Ok(entity_kind) = IndexEntity::from_db(entity_str) else {
                continue;
            };
            let Ok(entity_id) = row.get_ref(1).map_err(map_vector_sqlite_err)?.as_str() else {
                continue;
            };
            let Ok(version_id) = row.get_ref(2).map_err(map_vector_sqlite_err)?.as_str() else {
                continue;
            };
            match entity_kind {
                IndexEntity::Event if !version_id.is_empty() => continue,
                IndexEntity::Memory if version_id.is_empty() => continue,
                _ => {}
            }
            let chunk_no_i64: i64 = row.get(3).map_err(map_vector_sqlite_err)?;
            let Ok(chunk_no) = usize::try_from(chunk_no_i64) else {
                continue;
            };

            let key = (entity_kind, entity_id.to_owned(), version_id.to_owned());
            match best.get_mut(&key) {
                Some(entry) => {
                    let is_better = match similarity.total_cmp(&entry.2) {
                        std::cmp::Ordering::Greater => true,
                        std::cmp::Ordering::Equal => (chunk_no, query_index) < (entry.0, entry.1),
                        std::cmp::Ordering::Less => false,
                    };
                    if is_better {
                        *entry = (chunk_no, query_index, similarity);
                    }
                }
                None => {
                    best.insert(key, (chunk_no, query_index, similarity));
                }
            }
        }

        let mut hits: Vec<VectorHit> = best
            .into_iter()
            .map(
                |((entity_kind, entity_id, version_id), (chunk_no, query_index, similarity))| {
                    let entity = match entity_kind {
                        IndexEntity::Memory => VectorEntity::Memory(MemoryId::from_raw(entity_id)),
                        IndexEntity::Event => VectorEntity::Event(EventId::from_raw(entity_id)),
                    };
                    VectorHit {
                        entity,
                        version_id,
                        chunk_no,
                        query_index,
                        similarity,
                    }
                },
            )
            .collect();

        hits.sort_by(|a, b| {
            b.similarity
                .total_cmp(&a.similarity)
                .then_with(|| a.entity.cmp(&b.entity))
                .then_with(|| a.version_id.cmp(&b.version_id))
                .then_with(|| a.chunk_no.cmp(&b.chunk_no))
        });

        Ok(hits)
    }

    /// Whether this handle has open the exact `<spec_id>.db` file under `paths.vectors_dir()`.
    pub(crate) fn is_in(&self, paths: &SiltbedPaths) -> Result<bool, StoreError> {
        let expected = vector_db_path(&paths.vectors_dir(), &self.spec_id);
        has_open(&self.conn, &expected)
    }

    /// Remove rows belonging to deleted/archived/superseded entities or versions and truncate WAL.
    ///
    /// Strictly separates truth-store errors from vector-store errors so callers never discard the
    /// vector store because `store.db` failed, while any vector-store error lets `finish_purge`
    /// drop and delete the vector file cleanly.
    pub(crate) fn clean_for_purge(&mut self, truth: &TruthStore) -> Result<(), VectorCleanError> {
        let truth_id = truth.store_id().map_err(VectorCleanError::Truth)?;

        forget_clean_pages(&self.conn).map_err(|_| VectorCleanError::Vector)?;
        check_vector_conn_for_purge(&self.conn, &truth_id, &self.spec_id, self.dimensions)?;

        let existing_vectors =
            load_distinct_vector_versions(&self.conn).map_err(|_| VectorCleanError::Vector)?;
        let existing_pending =
            load_distinct_pending_entities(&self.conn).map_err(|_| VectorCleanError::Vector)?;
        let has_withheld = has_withheld_table(&self.conn).map_err(|_| VectorCleanError::Vector)?;
        let existing_withheld = if has_withheld {
            load_distinct_withheld_entities(&self.conn).map_err(|_| VectorCleanError::Vector)?
        } else {
            Vec::new()
        };

        let (stale_vectors, stale_pending, stale_withheld) = {
            let _snap =
                ReadSnapshotGuard::begin(truth.connection()).map_err(VectorCleanError::Truth)?;
            let mut stale_vectors = Vec::new();
            for (entity, entity_id, version_id) in existing_vectors {
                let alive = vector_version_alive_in_truth(
                    truth.connection(),
                    entity,
                    &entity_id,
                    &version_id,
                )
                .map_err(VectorCleanError::Truth)?;
                if !alive {
                    stale_vectors.push((entity, entity_id, version_id));
                }
            }
            let mut stale_pending = Vec::new();
            for (entity, entity_id) in existing_pending {
                let alive = pending_entity_alive_in_truth(truth.connection(), entity, &entity_id)
                    .map_err(VectorCleanError::Truth)?;
                if !alive {
                    stale_pending.push((entity, entity_id));
                }
            }
            let mut stale_withheld = Vec::new();
            for (entity, entity_id) in existing_withheld {
                let alive = pending_entity_alive_in_truth(truth.connection(), entity, &entity_id)
                    .map_err(VectorCleanError::Truth)?;
                if !alive {
                    stale_withheld.push((entity, entity_id));
                }
            }
            (stale_vectors, stale_pending, stale_withheld)
        };

        let tx = self.write_tx().map_err(|_| VectorCleanError::Vector)?;
        {
            let mut del_vec = tx
                .prepare_cached(
                    "DELETE FROM vectors WHERE entity = ?1 AND entity_id = ?2 AND version_id = ?3",
                )
                .map_err(|_| VectorCleanError::Vector)?;
            for (entity, entity_id, version_id) in &stale_vectors {
                del_vec
                    .execute(params![entity.as_str(), entity_id, version_id])
                    .map_err(|_| VectorCleanError::Vector)?;
            }

            let mut del_pend = tx
                .prepare_cached("DELETE FROM pending WHERE entity = ?1 AND entity_id = ?2")
                .map_err(|_| VectorCleanError::Vector)?;
            for (entity, entity_id) in &stale_pending {
                del_pend
                    .execute(params![entity.as_str(), entity_id])
                    .map_err(|_| VectorCleanError::Vector)?;
            }

            if has_withheld && !stale_withheld.is_empty() {
                let mut del_withheld = tx
                    .prepare_cached("DELETE FROM withheld WHERE entity = ?1 AND entity_id = ?2")
                    .map_err(|_| VectorCleanError::Vector)?;
                for (entity, entity_id) in &stale_withheld {
                    del_withheld
                        .execute(params![entity.as_str(), entity_id])
                        .map_err(|_| VectorCleanError::Vector)?;
                }
            }
        }
        tx.commit().map_err(|_| VectorCleanError::Vector)?;

        match truncate_wal(&self.conn) {
            Ok(true) => {}
            Ok(false) | Err(_) => return Err(VectorCleanError::Vector),
        }

        self.remove_stale_journal()
            .map_err(VectorCleanError::CleanupFailed)
    }

    /// Remove an unexpected rollback journal next to this WAL-mode vector DB and fsync the dir.
    fn remove_stale_journal(&self) -> Result<(), StoreError> {
        let vectors_dir = self.paths.vectors_dir();
        if !validate_existing_dir(&vectors_dir, "vectors_dir")? {
            return Ok(());
        }
        let journal_path = vectors_dir.join(format!("{}.db-journal", self.spec_id));
        match fs::symlink_metadata(&journal_path) {
            Ok(meta) => {
                if meta.file_type().is_symlink() || !meta.file_type().is_file() {
                    return Err(StoreError::UnsafePath {
                        context: "vector_file",
                    });
                }
                ensure_not_store_or_index_file(&self.paths, &journal_path)?;
                match op_remove_file(&journal_path) {
                    Ok(()) => {}
                    Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                    Err(err) => return Err(StoreError::Io(err)),
                }
                op_fsync_dir(&vectors_dir)?;
                Ok(())
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(StoreError::Io(err)),
        }
    }

    fn verify_truth_store_id(&self, truth: &TruthStore) -> Result<(), StoreError> {
        let truth_id = truth.store_id()?;
        if truth_id != self.store_id {
            return Err(StoreError::VectorStore {
                reason: "store_id_mismatch",
            });
        }
        Ok(())
    }

    fn ensure_aligned_with_truth_in_snapshot(&self, truth: &TruthStore) -> Result<(), StoreError> {
        let truth_epoch = truth.store_epoch()?;
        let db_epoch = read_meta_i64(&self.conn, "store_epoch").map_err(map_vector_sqlite_err)?;
        if db_epoch != Some(truth_epoch) {
            return Err(StoreError::VectorStore {
                reason: "resync_required",
            });
        }
        if read_render_version(&self.conn).map_err(map_vector_sqlite_err)?
            != i64::from(INDEX_RENDER_VERSION)
        {
            return Err(StoreError::VectorStore {
                reason: "resync_required",
            });
        }
        let Some((applied, seen)) = read_positions(&self.conn).map_err(map_vector_sqlite_err)?
        else {
            return Err(StoreError::VectorStore {
                reason: "resync_required",
            });
        };
        if !change_positions_match_truth(truth.connection(), &applied, &seen)? {
            return Err(StoreError::VectorStore {
                reason: "resync_required",
            });
        }
        Ok(())
    }

    /// Selectively upgrade `meta.render_version` in one atomic transaction (§16.3):
    /// - Delete old vectors and re-enqueue events in `truth` whose rendered text can change
    ///   (`t3_quoted_spans` non-empty, or text starting with `<t3_code_instructions>` after
    ///   skipping whitespace).
    /// - Delete old vectors for events currently in `vectors` that are absent from `truth` in the
    ///   same snapshot (without touching their `pending` / `withheld` rows, which normal replay
    ///   handles) so an interrupted replay followed by deterministic event-ID restoration cannot
    ///   leave stale pre-upgrade vectors behind.
    /// - Leave all other vectors untouched.
    fn upgrade_render_version(
        &mut self,
        truth: &TruthStore,
        expected_epoch: i64,
        current_applied: &ChangePosition,
        current_seen: &ChangePosition,
        now_ms: i64,
        fail_after: Option<usize>,
    ) -> Result<bool, StoreError> {
        let existing_event_ids = load_distinct_vector_event_ids(&self.conn)?;
        let (affected, missing_event_ids) = {
            let conn = truth.connection();
            let _snap = ReadSnapshotGuard::begin(conn)?;
            if truth.store_epoch()? != expected_epoch
                || !change_positions_match_truth(conn, current_applied, current_seen)?
            {
                return Ok(false);
            }
            let affected = load_render_affected_events(conn)?;
            let missing = find_missing_event_ids(conn, existing_event_ids)?;
            (affected, missing)
        };

        let tx = self.write_tx()?;
        for (idx, (event_id, sort_time)) in affected.iter().enumerate() {
            if fail_after == Some(idx) {
                return Err(StoreError::VectorStore {
                    reason: "injected_render_upgrade_failure",
                });
            }
            delete_entity_vectors(&tx, IndexEntity::Event, event_id)?;
            delete_entity_withheld(&tx, IndexEntity::Event, event_id)?;
            upsert_pending(&tx, IndexEntity::Event, event_id, *sort_time, now_ms)?;
        }
        for event_id in &missing_event_ids {
            delete_entity_vectors(&tx, IndexEntity::Event, event_id)?;
        }
        if fail_after == Some(affected.len()) {
            return Err(StoreError::VectorStore {
                reason: "injected_render_upgrade_failure",
            });
        }
        tx.execute(
            "INSERT OR REPLACE INTO meta(key, value) VALUES (?1, ?2)",
            params![META_KEY_RENDER_VERSION, i64::from(INDEX_RENDER_VERSION)],
        )
        .map_err(map_vector_sqlite_err)?;
        tx.commit().map_err(map_vector_sqlite_err)?;
        Ok(true)
    }

    fn load_pending_candidates(
        &self,
        entity: IndexEntity,
        limit: usize,
    ) -> Result<Vec<String>, StoreError> {
        let limit_i64 = i64::try_from(limit).unwrap_or(i64::MAX);
        // A literal, not a parameter: otherwise SQLite cannot use the partial `ix_pending_order`.
        const { assert!(MAX_VECTOR_FAILURES == 3) };
        let mut stmt = self
            .conn
            .prepare_cached(
                "SELECT entity_id
                 FROM pending
                 WHERE entity = ?1 AND failures < 3
                 ORDER BY sort_time DESC, entity_id ASC
                 LIMIT ?2",
            )
            .map_err(map_vector_sqlite_err)?;
        let rows = stmt
            .query_map(params![entity.as_str(), limit_i64], |r| {
                r.get::<_, String>(0)
            })
            .map_err(map_vector_sqlite_err)?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(map_vector_sqlite_err)
    }

    fn resync_from_truth(
        &mut self,
        truth: &TruthStore,
        now_ms: i64,
        consent_revision: Option<i64>,
        drop_render_affected_event_vectors: bool,
    ) -> Result<(), StoreError> {
        let snap = load_truth_resync_snapshot(truth, drop_render_affected_event_vectors)?;
        let existing_vectors = load_distinct_vector_versions(&self.conn)?;
        let existing_pending = load_distinct_pending_entities(&self.conn)?;

        let tx = self.write_tx()?;
        {
            let mut del_vec = tx
                .prepare_cached(
                    "DELETE FROM vectors WHERE entity = ?1 AND entity_id = ?2 AND version_id = ?3",
                )
                .map_err(map_vector_sqlite_err)?;
            for (entity, entity_id, version_id) in existing_vectors {
                let keep = match entity {
                    IndexEntity::Event => {
                        version_id.is_empty()
                            && snap.events.contains_key(&entity_id)
                            && !snap.render_affected_events.contains(&entity_id)
                    }
                    IndexEntity::Memory => snap
                        .memory_versions
                        .contains(&(entity_id.clone(), version_id.clone())),
                };
                if !keep {
                    del_vec
                        .execute(params![entity.as_str(), entity_id, version_id])
                        .map_err(map_vector_sqlite_err)?;
                }
            }

            let mut del_pend = tx
                .prepare_cached("DELETE FROM pending WHERE entity = ?1 AND entity_id = ?2")
                .map_err(map_vector_sqlite_err)?;
            for (entity, entity_id) in existing_pending {
                let keep = match entity {
                    IndexEntity::Event => snap.events.contains_key(&entity_id),
                    IndexEntity::Memory => snap.memories.contains(&entity_id),
                };
                if !keep {
                    del_pend
                        .execute(params![entity.as_str(), entity_id])
                        .map_err(map_vector_sqlite_err)?;
                }
            }
        }

        // Clear `withheld` because all surviving entities are re-enqueued and will be re-checked
        // under the current truth state / consent revision (§4.7).
        tx.execute("DELETE FROM withheld", [])
            .map_err(map_vector_sqlite_err)?;

        for (event_id, sort_time) in &snap.events {
            upsert_pending(&tx, IndexEntity::Event, event_id, *sort_time, now_ms)?;
        }
        for memory_id in &snap.memories {
            upsert_pending(&tx, IndexEntity::Memory, memory_id, 0, now_ms)?;
        }

        tx.execute(
            "INSERT OR REPLACE INTO meta(key, value) VALUES ('store_epoch', ?1), (?2, ?3)",
            params![
                snap.truth_epoch,
                META_KEY_RENDER_VERSION,
                i64::from(INDEX_RENDER_VERSION),
            ],
        )
        .map_err(map_vector_sqlite_err)?;
        if let Some(rev) = consent_revision {
            tx.execute(
                "INSERT OR REPLACE INTO meta(key, value) VALUES (?1, ?2)",
                params![META_KEY_CONSENT_REVISION, rev],
            )
            .map_err(map_vector_sqlite_err)?;
        }
        tx.execute(
            "DELETE FROM meta WHERE key = ?1",
            params![META_KEY_RESYNC_PENDING],
        )
        .map_err(map_vector_sqlite_err)?;
        set_positions(&tx, &snap.latest, &snap.latest)?;
        tx.commit().map_err(map_vector_sqlite_err)?;
        Ok(())
    }

    fn write_tx(&mut self) -> Result<Transaction<'_>, StoreError> {
        self.conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_vector_sqlite_err)
    }

    #[cfg(test)]
    pub(crate) fn connection(&self) -> &Connection {
        &self.conn
    }
}

/// Remove every vector store file (`<64 lowercase hex>.db` and its `-wal`, `-shm`, `-journal`
/// regular files) under `<root>/vectors/` except `keep_spec_id`, then `fsync` the directory.
///
/// Never creates `<root>/vectors/` if absent, never follows symlinks, and never touches any file
/// whose name does not strictly match a vector store database or its SQLite sidecars.
pub fn remove_other_vector_stores(
    paths: &SiltbedPaths,
    keep_spec_id: Option<&str>,
) -> Result<Vec<String>, StoreError> {
    if let Some(keep) = keep_spec_id {
        validate_spec_id(keep)?;
    }

    let dir = paths.vectors_dir();
    if !validate_existing_dir(&dir, "vectors_dir")? {
        return Ok(Vec::new());
    }

    let mut targets: Vec<(String, String, bool)> = Vec::new();
    for entry in fs::read_dir(&dir)? {
        let entry = entry?;
        let raw_name = entry.file_name();
        let Some(name) = raw_name.to_str() else {
            continue;
        };
        let Some((spec_id, is_sidecar)) = parse_vector_store_filename(name) else {
            continue;
        };
        if keep_spec_id == Some(spec_id) {
            continue;
        }
        let path = dir.join(name);
        match fs::symlink_metadata(&path) {
            Ok(meta) if !meta.file_type().is_symlink() && meta.file_type().is_file() => {
                ensure_not_store_or_index_file(paths, &path)?;
                targets.push((spec_id.to_string(), name.to_string(), is_sidecar));
            }
            Ok(_) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(StoreError::Io(err)),
        }
    }

    // Delete sidecars before their main `.db` so an interruption never leaves orphaned WAL/journal.
    targets.sort_by(|(a_spec, a_name, a_sidecar), (b_spec, b_name, b_sidecar)| {
        a_spec
            .cmp(b_spec)
            .then_with(|| b_sidecar.cmp(a_sidecar))
            .then_with(|| a_name.cmp(b_name))
    });

    let mut deleted = Vec::new();
    for (_, name, _) in targets {
        let path = dir.join(&name);
        match op_remove_file(&path) {
            Ok(()) => deleted.push(name),
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(StoreError::Io(err)),
        }
    }

    // Always fsync an existing vectors directory so deletions from a prior interrupted attempt
    // reach disk before purge cleanup reports success.
    op_fsync_dir(&dir)?;
    deleted.sort();
    Ok(deleted)
}

struct TruthResyncSnapshot {
    truth_epoch: i64,
    latest: ChangePosition,
    events: HashMap<String, i64>,
    render_affected_events: HashSet<String>,
    memories: HashSet<String>,
    memory_versions: HashSet<(String, String)>,
}

fn is_render_affected_event(text: &str, t3_quoted_spans_raw: &str) -> Result<bool, StoreError> {
    if t3_quoted_spans_raw != "[]" {
        let spans: Vec<QuotedSpan> = parse_json(t3_quoted_spans_raw, "events.t3_quoted_spans")?;
        if !spans.is_empty() {
            return Ok(true);
        }
    }
    Ok(has_fallback_t3_instructions_prefix(text))
}

fn load_distinct_vector_event_ids(conn: &Connection) -> Result<HashSet<String>, StoreError> {
    let mut stmt = conn
        .prepare_cached("SELECT DISTINCT entity_id FROM vectors WHERE entity = 'event'")
        .map_err(map_vector_sqlite_err)?;
    let mut rows = stmt.query([]).map_err(map_vector_sqlite_err)?;
    let mut out = HashSet::new();
    while let Some(row) = rows.next().map_err(map_vector_sqlite_err)? {
        let entity_id: String = row.get(0).map_err(map_vector_sqlite_err)?;
        out.insert(entity_id);
    }
    Ok(out)
}

/// Return event IDs from `candidates` that do not exist in `truth.events` within the active
/// snapshot, using a single covering-index scan over `events(id)` with zero per-row allocations.
fn find_missing_event_ids(
    conn: &Connection,
    mut candidates: HashSet<String>,
) -> Result<Vec<String>, StoreError> {
    if candidates.is_empty() {
        return Ok(Vec::new());
    }
    let mut stmt = conn
        .prepare_cached("SELECT id FROM events")
        .map_err(map_sqlite_err)?;
    let mut rows = stmt.query([]).map_err(map_sqlite_err)?;
    while let Some(row) = rows.next().map_err(map_sqlite_err)? {
        let id = row
            .get_ref(0)
            .map_err(map_sqlite_err)?
            .as_str()
            .map_err(|_| StoreError::CorruptData {
                context: "events.id",
            })?;
        candidates.remove(id);
        if candidates.is_empty() {
            break;
        }
    }
    let mut missing: Vec<String> = candidates.into_iter().collect();
    missing.sort();
    Ok(missing)
}

fn load_render_affected_events(conn: &Connection) -> Result<Vec<(String, i64)>, StoreError> {
    let mut stmt = conn
        .prepare_cached(
            "SELECT id, text, t3_quoted_spans, COALESCE(occurred_at, recorded_at)
             FROM events
             WHERE t3_quoted_spans != '[]' OR instr(text, '<t3_code_instructions>') > 0",
        )
        .map_err(map_sqlite_err)?;
    let mut rows = stmt.query([]).map_err(map_sqlite_err)?;
    let mut out = Vec::new();
    while let Some(row) = rows.next().map_err(map_sqlite_err)? {
        let id: String = row.get(0).map_err(map_sqlite_err)?;
        let text: String = row.get(1).map_err(map_sqlite_err)?;
        let t3_raw: String = row.get(2).map_err(map_sqlite_err)?;
        let sort_time: i64 = row.get(3).map_err(map_sqlite_err)?;
        if is_render_affected_event(&text, &t3_raw)? {
            out.push((id, sort_time));
        }
    }
    Ok(out)
}

fn load_truth_resync_snapshot(
    truth: &TruthStore,
    collect_render_affected: bool,
) -> Result<TruthResyncSnapshot, StoreError> {
    let _snap = ReadSnapshotGuard::begin(truth.connection())?;
    let truth_epoch = truth.store_epoch()?;
    let latest = read_latest_change_log_position(truth.connection())?;

    let mut events = HashMap::<String, i64>::new();
    {
        let mut stmt = truth
            .connection()
            .prepare_cached("SELECT id, COALESCE(occurred_at, recorded_at) FROM events")
            .map_err(map_sqlite_err)?;
        let mut rows = stmt.query([]).map_err(map_sqlite_err)?;
        while let Some(row) = rows.next().map_err(map_sqlite_err)? {
            let id: String = row.get(0).map_err(map_sqlite_err)?;
            let sort_time: i64 = row.get(1).map_err(map_sqlite_err)?;
            events.insert(id, sort_time);
        }
    }

    let render_affected_events = if collect_render_affected {
        load_render_affected_events(truth.connection())?
            .into_iter()
            .map(|(id, _)| id)
            .collect()
    } else {
        HashSet::new()
    };

    let mut memories = HashSet::<String>::new();
    let mut memory_versions = HashSet::<(String, String)>::new();
    {
        let mut stmt = truth
            .connection()
            .prepare_cached(
                "SELECT id, effective_version_id, head_version_id, head_state
                 FROM memories
                 WHERE archived_at IS NULL AND superseded_by IS NULL",
            )
            .map_err(map_sqlite_err)?;
        let mut rows = stmt.query([]).map_err(map_sqlite_err)?;
        while let Some(row) = rows.next().map_err(map_sqlite_err)? {
            let id: String = row.get(0).map_err(map_sqlite_err)?;
            let eff: Option<String> = row.get(1).map_err(map_sqlite_err)?;
            let head: String = row.get(2).map_err(map_sqlite_err)?;
            let head_state: String = row.get(3).map_err(map_sqlite_err)?;
            let vids = active_memory_version_ids(eff.as_deref(), &head, &head_state);
            if !vids.is_empty() {
                memories.insert(id.clone());
                for vid in vids {
                    memory_versions.insert((id.clone(), vid));
                }
            }
        }
    }

    Ok(TruthResyncSnapshot {
        truth_epoch,
        latest,
        events,
        render_affected_events,
        memories,
        memory_versions,
    })
}

pub(crate) enum VectorCleanError {
    Truth(StoreError),
    Vector,
    CleanupFailed(StoreError),
}

#[cfg(test)]
#[derive(Clone, Copy)]
enum CatchUpFault {
    DuringRenderUpgrade(usize),
    BeforeReplayCommit,
}

#[cfg(test)]
impl CatchUpFault {
    const fn render_upgrade_fail_after(self) -> Option<usize> {
        match self {
            Self::DuringRenderUpgrade(n) => Some(n),
            Self::BeforeReplayCommit => None,
        }
    }

    const fn fail_before_replay(self) -> bool {
        matches!(self, Self::BeforeReplayCommit)
    }
}

#[cfg(not(test))]
#[derive(Clone, Copy)]
enum CatchUpFault {}

#[cfg(not(test))]
impl CatchUpFault {
    const fn render_upgrade_fail_after(self) -> Option<usize> {
        match self {}
    }

    const fn fail_before_replay(self) -> bool {
        match self {}
    }
}

enum CatchUpPlan {
    Resync {
        drop_render_affected: bool,
    },
    Incremental {
        expected_epoch: i64,
        applied: ChangePosition,
        seen: ChangePosition,
        target_seq: i64,
        needs_render_upgrade: bool,
    },
}

enum CommitAction {
    Replace {
        entity: IndexEntity,
        entity_id: String,
        parts: Vec<PartVector>,
    },
    Delete {
        entity: IndexEntity,
        entity_id: String,
    },
}

enum EntitySyncAction {
    Enqueue { sort_time: i64 },
    Delete,
}

struct ChangeBatch {
    actions: Vec<(IndexEntity, String, EntitySyncAction)>,
    applied: ChangePosition,
    seen: ChangePosition,
    rows_read: usize,
}

enum OpenError {
    Unusable,
    Failed(StoreError),
}

fn read_change_batch(
    truth: &TruthStore,
    expected_epoch: i64,
    current_applied: &ChangePosition,
    current_seen: &ChangePosition,
    until: i64,
) -> Result<Option<ChangeBatch>, StoreError> {
    let conn = truth.connection();
    let _snap = ReadSnapshotGuard::begin(conn)?;
    if truth.store_epoch()? != expected_epoch
        || !change_positions_match_truth(conn, current_applied, current_seen)?
    {
        return Ok(None);
    }

    let mut stmt = conn
        .prepare_cached(
            "SELECT seq, entity, entity_id, nonce
             FROM change_log
             WHERE seq > ?1 AND seq <= ?2
             ORDER BY seq
             LIMIT ?3",
        )
        .map_err(map_sqlite_err)?;
    let mut rows = stmt
        .query(params![current_applied.0, until, CATCH_UP_BATCH_SIZE])
        .map_err(map_sqlite_err)?;

    let mut applied = current_applied.clone();
    let mut rows_read = 0usize;
    let mut unique = BTreeSet::<(IndexEntity, String)>::new();

    while let Some(row) = rows.next().map_err(map_sqlite_err)? {
        let seq: i64 = row.get(0).map_err(map_sqlite_err)?;
        let entity_raw: String = row.get(1).map_err(map_sqlite_err)?;
        let entity_id: String = row.get(2).map_err(map_sqlite_err)?;
        let nonce: Vec<u8> = row.get(3).map_err(map_sqlite_err)?;
        let entity = IndexEntity::from_db(&entity_raw)?;
        rows_read += 1;
        applied = (seq, nonce);
        unique.insert((entity, entity_id));
    }

    let mut actions = Vec::with_capacity(unique.len());
    for (entity, entity_id) in unique {
        let action = inspect_entity_sync_action(conn, entity, &entity_id)?;
        actions.push((entity, entity_id, action));
    }

    let seen = read_latest_change_log_position(conn)?;
    Ok(Some(ChangeBatch {
        actions,
        applied,
        seen,
        rows_read,
    }))
}

fn inspect_entity_sync_action(
    truth: &Connection,
    entity: IndexEntity,
    entity_id: &str,
) -> Result<EntitySyncAction, StoreError> {
    match entity {
        IndexEntity::Event => {
            let sort_time: Option<i64> = truth
                .prepare_cached(
                    "SELECT COALESCE(occurred_at, recorded_at) FROM events WHERE id = ?1",
                )
                .map_err(map_sqlite_err)?
                .query_row([entity_id], |r| r.get(0))
                .optional()
                .map_err(map_sqlite_err)?;
            Ok(match sort_time {
                Some(t) => EntitySyncAction::Enqueue { sort_time: t },
                None => EntitySyncAction::Delete,
            })
        }
        IndexEntity::Memory => {
            struct MemorySyncRow {
                archived_at: Option<i64>,
                superseded_by: Option<String>,
                effective_version_id: Option<String>,
                head_version_id: String,
                head_state: String,
            }
            let row = truth
                .prepare_cached(
                    "SELECT archived_at, superseded_by, effective_version_id, head_version_id, head_state
                     FROM memories
                     WHERE id = ?1",
                )
                .map_err(map_sqlite_err)?
                .query_row([entity_id], |r| {
                    Ok(MemorySyncRow {
                        archived_at: r.get(0)?,
                        superseded_by: r.get(1)?,
                        effective_version_id: r.get(2)?,
                        head_version_id: r.get(3)?,
                        head_state: r.get(4)?,
                    })
                })
                .optional()
                .map_err(map_sqlite_err)?;
            match row {
                Some(m)
                    if m.archived_at.is_none()
                        && m.superseded_by.is_none()
                        && !active_memory_version_ids(
                            m.effective_version_id.as_deref(),
                            &m.head_version_id,
                            &m.head_state,
                        )
                        .is_empty() =>
                {
                    Ok(EntitySyncAction::Enqueue { sort_time: 0 })
                }
                _ => Ok(EntitySyncAction::Delete),
            }
        }
    }
}

fn vector_version_alive_in_truth(
    truth: &Connection,
    entity: IndexEntity,
    entity_id: &str,
    version_id: &str,
) -> Result<bool, StoreError> {
    match entity {
        IndexEntity::Event => {
            if !version_id.is_empty() {
                return Ok(false);
            }
            entity_exists(truth, IndexEntity::Event, entity_id)
        }
        IndexEntity::Memory => truth
            .prepare_cached(
                "SELECT EXISTS (
                     SELECT 1
                     FROM memories m
                     JOIN memory_versions mv ON mv.memory_id = m.id
                     WHERE m.id = ?1
                       AND mv.id = ?2
                       AND m.archived_at IS NULL
                       AND m.superseded_by IS NULL
                       AND (mv.id = m.effective_version_id
                            OR (m.head_state != 'dismissed' AND mv.id = m.head_version_id))
                 )",
            )
            .map_err(map_sqlite_err)?
            .query_row(params![entity_id, version_id], |row| row.get(0))
            .map_err(map_sqlite_err),
    }
}

fn pending_entity_alive_in_truth(
    truth: &Connection,
    entity: IndexEntity,
    entity_id: &str,
) -> Result<bool, StoreError> {
    match entity {
        IndexEntity::Event => entity_exists(truth, IndexEntity::Event, entity_id),
        IndexEntity::Memory => truth
            .prepare_cached(
                "SELECT EXISTS (
                     SELECT 1
                     FROM memories
                     WHERE id = ?1
                       AND archived_at IS NULL
                       AND superseded_by IS NULL
                       AND (effective_version_id IS NOT NULL OR head_state != 'dismissed')
                 )",
            )
            .map_err(map_sqlite_err)?
            .query_row([entity_id], |row| row.get(0))
            .map_err(map_sqlite_err),
    }
}

fn load_distinct_vector_versions(
    conn: &Connection,
) -> Result<Vec<(IndexEntity, String, String)>, StoreError> {
    let mut stmt = conn
        .prepare("SELECT DISTINCT entity, entity_id, version_id FROM vectors")
        .map_err(map_vector_sqlite_err)?;
    let mut rows = stmt.query([]).map_err(map_vector_sqlite_err)?;
    let mut out = Vec::new();
    while let Some(row) = rows.next().map_err(map_vector_sqlite_err)? {
        let entity_raw: String = row.get(0).map_err(map_vector_sqlite_err)?;
        let entity_id: String = row.get(1).map_err(map_vector_sqlite_err)?;
        let version_id: String = row.get(2).map_err(map_vector_sqlite_err)?;
        let entity = IndexEntity::from_db(&entity_raw).map_err(|_| StoreError::VectorStore {
            reason: "corrupt_vector_entity",
        })?;
        out.push((entity, entity_id, version_id));
    }
    Ok(out)
}

fn load_distinct_pending_entities(
    conn: &Connection,
) -> Result<Vec<(IndexEntity, String)>, StoreError> {
    let mut stmt = conn
        .prepare("SELECT entity, entity_id FROM pending")
        .map_err(map_vector_sqlite_err)?;
    let mut rows = stmt.query([]).map_err(map_vector_sqlite_err)?;
    let mut out = Vec::new();
    while let Some(row) = rows.next().map_err(map_vector_sqlite_err)? {
        let entity_raw: String = row.get(0).map_err(map_vector_sqlite_err)?;
        let entity_id: String = row.get(1).map_err(map_vector_sqlite_err)?;
        let entity = IndexEntity::from_db(&entity_raw).map_err(|_| StoreError::VectorStore {
            reason: "corrupt_pending_entity",
        })?;
        out.push((entity, entity_id));
    }
    Ok(out)
}

fn has_withheld_table(conn: &Connection) -> Result<bool, StoreError> {
    conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = 'withheld')",
        [],
        |r| r.get(0),
    )
    .map_err(map_vector_sqlite_err)
}

fn load_distinct_withheld_entities(
    conn: &Connection,
) -> Result<Vec<(IndexEntity, String)>, StoreError> {
    let mut stmt = conn
        .prepare("SELECT entity, entity_id FROM withheld")
        .map_err(map_vector_sqlite_err)?;
    let mut rows = stmt.query([]).map_err(map_vector_sqlite_err)?;
    let mut out = Vec::new();
    while let Some(row) = rows.next().map_err(map_vector_sqlite_err)? {
        let entity_raw: String = row.get(0).map_err(map_vector_sqlite_err)?;
        let entity_id: String = row.get(1).map_err(map_vector_sqlite_err)?;
        let entity = IndexEntity::from_db(&entity_raw).map_err(|_| StoreError::VectorStore {
            reason: "corrupt_withheld_entity",
        })?;
        out.push((entity, entity_id));
    }
    Ok(out)
}

fn upsert_pending(
    tx: &Transaction<'_>,
    entity: IndexEntity,
    entity_id: &str,
    sort_time: i64,
    enqueued_at: i64,
) -> Result<(), StoreError> {
    tx.prepare_cached(
        "INSERT INTO pending(entity, entity_id, sort_time, enqueued_at, failures)
         VALUES (?1, ?2, ?3, ?4, 0)
         ON CONFLICT(entity, entity_id) DO UPDATE SET
             sort_time = excluded.sort_time,
             -- Keep the time it has been waiting since, or an entity that changes all the time
             -- would never have waited long enough.
             enqueued_at = CASE WHEN failures < 3
                 THEN min(enqueued_at, excluded.enqueued_at) ELSE excluded.enqueued_at END,
             failures = 0",
    )
    .map_err(map_vector_sqlite_err)?
    .execute(params![entity.as_str(), entity_id, sort_time, enqueued_at])
    .map_err(map_vector_sqlite_err)?;
    Ok(())
}

fn delete_entity_vectors(
    tx: &Transaction<'_>,
    entity: IndexEntity,
    entity_id: &str,
) -> Result<(), StoreError> {
    tx.prepare_cached("DELETE FROM vectors WHERE entity = ?1 AND entity_id = ?2")
        .map_err(map_vector_sqlite_err)?
        .execute(params![entity.as_str(), entity_id])
        .map_err(map_vector_sqlite_err)?;
    Ok(())
}

fn delete_entity_pending(
    tx: &Transaction<'_>,
    entity: IndexEntity,
    entity_id: &str,
) -> Result<(), StoreError> {
    tx.prepare_cached("DELETE FROM pending WHERE entity = ?1 AND entity_id = ?2")
        .map_err(map_vector_sqlite_err)?
        .execute(params![entity.as_str(), entity_id])
        .map_err(map_vector_sqlite_err)?;
    Ok(())
}

fn delete_entity_withheld(
    tx: &Transaction<'_>,
    entity: IndexEntity,
    entity_id: &str,
) -> Result<(), StoreError> {
    tx.prepare_cached("DELETE FROM withheld WHERE entity = ?1 AND entity_id = ?2")
        .map_err(map_vector_sqlite_err)?
        .execute(params![entity.as_str(), entity_id])
        .map_err(map_vector_sqlite_err)?;
    Ok(())
}

fn delete_entity_rows(
    tx: &Transaction<'_>,
    entity: IndexEntity,
    entity_id: &str,
) -> Result<(), StoreError> {
    delete_entity_vectors(tx, entity, entity_id)?;
    delete_entity_pending(tx, entity, entity_id)?;
    delete_entity_withheld(tx, entity, entity_id)?;
    Ok(())
}

fn insert_part_vectors(
    tx: &Transaction<'_>,
    entity: IndexEntity,
    entity_id: &str,
    parts: &[PartVector],
) -> Result<(), StoreError> {
    let mut stmt = tx
        .prepare_cached(
            "INSERT INTO vectors(entity, entity_id, version_id, chunk_no, part_no, text_hash, vector)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        )
        .map_err(map_vector_sqlite_err)?;
    for part in parts {
        let chunk_no = i64::try_from(part.chunk_no).map_err(|_| StoreError::CorruptData {
            context: "vector_commit_chunk_no",
        })?;
        let part_no = i64::try_from(part.part_no).map_err(|_| StoreError::CorruptData {
            context: "vector_commit_part_no",
        })?;
        let blob = encode_vector(&part.vector);
        stmt.execute(params![
            entity.as_str(),
            entity_id,
            part.version_id,
            chunk_no,
            part_no,
            part.text_hash.as_slice(),
            blob,
        ])
        .map_err(map_vector_sqlite_err)?;
    }
    Ok(())
}

fn validate_commit_inputs(done: &[EntityVectors], dimensions: usize) -> Result<(), StoreError> {
    let mut seen_entities = HashSet::with_capacity(done.len());
    for item in done {
        if !seen_entities.insert(&item.entity) {
            return Err(StoreError::CorruptData {
                context: "vector_commit_duplicate_entity",
            });
        }
        let is_event = matches!(item.entity, VectorEntity::Event(_));
        let mut seen_pks = HashSet::with_capacity(item.parts.len());
        for part in &item.parts {
            if is_event && !part.version_id.is_empty() {
                return Err(StoreError::CorruptData {
                    context: "vector_commit_event_version_id",
                });
            }
            if i64::try_from(part.chunk_no).is_err() || i64::try_from(part.part_no).is_err() {
                return Err(StoreError::CorruptData {
                    context: "vector_commit_part_index",
                });
            }
            if !seen_pks.insert((part.version_id.as_str(), part.chunk_no, part.part_no)) {
                return Err(StoreError::CorruptData {
                    context: "vector_commit_duplicate_pk",
                });
            }
            if part.vector.len() != dimensions {
                return Err(StoreError::CorruptData {
                    context: "vector_commit_dimensions",
                });
            }
            if !part.vector.iter().all(|v| v.is_finite()) {
                return Err(StoreError::CorruptData {
                    context: "vector_commit_non_finite",
                });
            }
        }
    }
    Ok(())
}

fn validate_parts_match_chunks(
    parts: &[PartVector],
    chunks: &[ChunkText],
) -> Result<(), StoreError> {
    if parts.is_empty() {
        return Ok(());
    }
    let allowed: HashSet<(&str, usize)> = chunks
        .iter()
        .map(|c| (c.version_id.as_str(), c.chunk_no))
        .collect();
    for part in parts {
        if !allowed.contains(&(part.version_id.as_str(), part.chunk_no)) {
            return Err(StoreError::CorruptData {
                context: "vector_commit_unknown_chunk",
            });
        }
    }
    Ok(())
}

pub(crate) fn compute_entity_texts_hash(entity: IndexEntity, chunks: &[ChunkText]) -> [u8; 32] {
    let mut h = CanonicalHasher::new(DOMAIN_VECTOR_ENTITY_TEXTS);
    h.update_str(entity.as_str());
    h.update_list_len(chunks.len());
    for chunk in chunks {
        h.update_str(&chunk.version_id);
        h.update_u64(u64::try_from(chunk.chunk_no).unwrap_or(u64::MAX));
        h.update_str(&chunk.text);
    }
    h.finalize()
}

fn encode_vector(values: &[f32]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(values.len().saturating_mul(4));
    for &v in values {
        bytes.extend_from_slice(&v.to_le_bytes());
    }
    bytes
}

fn best_dot_le_f32(blob: &[u8], queries: &[Vec<f32>]) -> Option<(usize, f64)> {
    let mut best: Option<(usize, f64)> = None;
    for (q_idx, q) in queries.iter().enumerate() {
        let sim = dot_le_f32(blob, q)?;
        if best.is_none_or(|(_, cur)| sim > cur) {
            best = Some((q_idx, sim));
        }
    }
    best
}

fn dot_le_f32(blob: &[u8], query: &[f32]) -> Option<f64> {
    let (chunks, remainder) = blob.as_chunks::<4>();
    if !remainder.is_empty() || chunks.len() != query.len() {
        return None;
    }
    let mut sum = 0.0_f64;
    for (&arr, &q) in chunks.iter().zip(query.iter()) {
        let val = f32::from_le_bytes(arr);
        if !val.is_finite() {
            return None;
        }
        sum += f64::from(val) * f64::from(q);
    }
    sum.is_finite().then_some(sum)
}

fn decode_vector(bytes: &[u8], dimensions: usize) -> Option<Vec<f32>> {
    let expected = dimensions.checked_mul(4)?;
    if bytes.len() != expected {
        return None;
    }
    let (chunks, remainder) = bytes.as_chunks::<4>();
    if !remainder.is_empty() {
        return None;
    }
    let mut out = Vec::with_capacity(dimensions);
    let mut norm_sq = 0.0_f64;
    for &arr in chunks {
        let val = f32::from_le_bytes(arr);
        if !val.is_finite() {
            return None;
        }
        norm_sq += f64::from(val) * f64::from(val);
        out.push(val);
    }
    if norm_sq == 0.0 {
        return None;
    }
    Some(out)
}

fn is_valid_spec_id(spec_id: &str) -> bool {
    spec_id.len() == 64
        && spec_id
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn validate_spec_id(spec_id: &str) -> Result<(), StoreError> {
    if !is_valid_spec_id(spec_id) {
        return Err(StoreError::UnsafePath {
            context: "vector_spec_id",
        });
    }
    Ok(())
}

fn validate_dimensions(dimensions: usize) -> Result<(), StoreError> {
    if dimensions == 0 || dimensions.checked_mul(4).is_none() || i64::try_from(dimensions).is_err()
    {
        return Err(StoreError::CorruptData {
            context: "vector_dimensions",
        });
    }
    Ok(())
}

/// Parse `<64 lowercase hex>.db` or `<64 lowercase hex>.db-{wal,shm,journal}`.
pub(crate) fn parse_vector_store_filename(name: &str) -> Option<(&str, bool)> {
    for suffix in VECTOR_SIDECAR_SUFFIXES {
        if let Some(stem) = name.strip_suffix(suffix) {
            let spec_id = stem.strip_suffix(".db")?;
            return is_valid_spec_id(spec_id).then_some((spec_id, true));
        }
    }
    let spec_id = name.strip_suffix(".db")?;
    is_valid_spec_id(spec_id).then_some((spec_id, false))
}

fn vector_db_path(vectors_dir: &Path, spec_id: &str) -> PathBuf {
    vectors_dir.join(format!("{spec_id}.db"))
}

fn spec_file_names(spec_id: &str) -> [String; 4] {
    [
        format!("{spec_id}.db-wal"),
        format!("{spec_id}.db-shm"),
        format!("{spec_id}.db-journal"),
        format!("{spec_id}.db"),
    ]
}

fn verify_vector_paths(
    paths: &SiltbedPaths,
    vectors_dir: &Path,
    spec_id: &str,
) -> Result<bool, StoreError> {
    let mut base_exists = false;
    let main_name = format!("{spec_id}.db");
    for name in spec_file_names(spec_id) {
        let path = vectors_dir.join(&name);
        match fs::symlink_metadata(&path) {
            Ok(meta) => {
                if meta.file_type().is_symlink() || !meta.file_type().is_file() {
                    return Err(StoreError::UnsafePath {
                        context: "vector_file",
                    });
                }
                ensure_not_store_or_index_file(paths, &path)?;
                if name == main_name {
                    base_exists = true;
                }
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(StoreError::Io(err)),
        }
    }
    Ok(base_exists)
}

fn ensure_not_store_or_index_file(
    paths: &SiltbedPaths,
    candidate: &Path,
) -> Result<(), StoreError> {
    let root = paths.root();
    for name in STORE_FILE_NAMES.into_iter().chain(INDEX_FILE_NAMES) {
        if same_file_identity(candidate, &root.join(name))? {
            return Err(StoreError::UnsafePath {
                context: "vector_file_matches_store",
            });
        }
    }
    Ok(())
}

fn remove_spec_files_checked(
    paths: &SiltbedPaths,
    vectors_dir: &Path,
    spec_id: &str,
) -> Result<(), StoreError> {
    validate_spec_id(spec_id)?;
    for name in spec_file_names(spec_id) {
        let path = vectors_dir.join(&name);
        match fs::symlink_metadata(&path) {
            Ok(meta) => {
                if meta.file_type().is_symlink() || !meta.file_type().is_file() {
                    return Err(StoreError::UnsafePath {
                        context: "vector_file",
                    });
                }
                ensure_not_store_or_index_file(paths, &path)?;
                match op_remove_file(&path) {
                    Ok(()) => {}
                    Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                    Err(err) => return Err(StoreError::Io(err)),
                }
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(StoreError::Io(err)),
        }
    }
    op_fsync_dir(vectors_dir)?;
    Ok(())
}

fn spec_files_total_bytes(vectors_dir: &Path, spec_id: &str) -> Result<u64, StoreError> {
    let mut total = 0u64;
    for name in spec_file_names(spec_id) {
        let path = vectors_dir.join(&name);
        match fs::symlink_metadata(&path) {
            Ok(meta) if !meta.file_type().is_symlink() && meta.file_type().is_file() => {
                total = total.saturating_add(meta.len());
            }
            Ok(_) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(StoreError::Io(err)),
        }
    }
    Ok(total)
}

fn create_fresh_vector_store(
    paths: &SiltbedPaths,
    vectors_dir: &Path,
    spec_id: &str,
    store_id: &str,
    store_epoch: i64,
    dimensions: usize,
) -> Result<Connection, StoreError> {
    let db_path = vector_db_path(vectors_dir, spec_id);
    let file = create_private_empty_file(&db_path)?;
    drop(file);

    let result = (|| {
        let mut conn = open_connection(&db_path, OpenFlags::SQLITE_OPEN_READ_WRITE)
            .map_err(map_vector_sqlite_err)?;
        ensure_wal_mode(&conn)?;
        conn.pragma_update(None, "synchronous", "NORMAL")
            .map_err(map_vector_sqlite_err)?;
        initialize_fresh_vector_db(&mut conn, spec_id, store_id, store_epoch, dimensions)?;
        op_fsync_dir(vectors_dir)?;
        Ok(conn)
    })();

    if result.is_err() {
        let _ = remove_spec_files_checked(paths, vectors_dir, spec_id);
    }
    result
}

fn initialize_fresh_vector_db(
    conn: &mut Connection,
    spec_id: &str,
    store_id: &str,
    store_epoch: i64,
    dimensions: usize,
) -> Result<(), StoreError> {
    let dims_i64 = i64::try_from(dimensions).map_err(|_| StoreError::CorruptData {
        context: "vector_dimensions",
    })?;
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(map_vector_sqlite_err)?;
    tx.execute_batch(VECTOR_INIT_SQL)
        .map_err(map_vector_sqlite_err)?;
    tx.execute(
        "INSERT INTO meta(key, value) VALUES
            ('format_version', ?1),
            ('spec_id', ?2),
            ('store_id', ?3),
            ('store_epoch', ?4),
            ('dimensions', ?5),
            (?6, ?7),
            (?8, 1)",
        params![
            i64::from(VECTOR_STORE_VERSION),
            spec_id,
            store_id,
            store_epoch,
            dims_i64,
            META_KEY_RENDER_VERSION,
            i64::from(INDEX_RENDER_VERSION),
            META_KEY_RESYNC_PENDING,
        ],
    )
    .map_err(map_vector_sqlite_err)?;
    set_positions(&tx, &(0, Vec::new()), &(0, Vec::new()))?;
    tx.commit().map_err(map_vector_sqlite_err)?;
    Ok(())
}

fn open_existing(
    db_path: &Path,
    identity: &StoreIdentity,
    spec_id: &str,
    dimensions: usize,
) -> Result<Connection, OpenError> {
    let conn = open_connection(db_path, OpenFlags::SQLITE_OPEN_READ_WRITE)
        .map_err(classify_open_sqlite_err)?;
    check_vector_conn(&conn, &identity.store_id, spec_id, dimensions)?;
    Ok(conn)
}

fn check_vector_conn(
    conn: &Connection,
    expected_store_id: &str,
    expected_spec_id: &str,
    expected_dimensions: usize,
) -> Result<(), OpenError> {
    let status: String = conn
        .query_row("PRAGMA integrity_check(1)", [], |row| row.get(0))
        .map_err(classify_open_sqlite_err)?;
    if !status.eq_ignore_ascii_case("ok") {
        return Err(OpenError::Unusable);
    }

    let secure_delete: i64 = conn
        .pragma_query_value(None, "secure_delete", |row| row.get(0))
        .map_err(classify_open_sqlite_err)?;
    if secure_delete != 1 {
        return Err(OpenError::Unusable);
    }

    conn.prepare("SELECT 1 FROM meta, vectors, pending")
        .map_err(classify_open_sqlite_err)?;

    let expected_dims = i64::try_from(expected_dimensions).map_err(|_| OpenError::Unusable)?;
    let expected_blob_bytes = expected_dims.checked_mul(4).ok_or(OpenError::Unusable)?;

    for (key, expected) in [
        (
            "format_version",
            Value::from(i64::from(VECTOR_STORE_VERSION)),
        ),
        ("spec_id", Value::from(expected_spec_id.to_string())),
        ("store_id", Value::from(expected_store_id.to_string())),
        ("dimensions", Value::from(expected_dims)),
    ] {
        match read_meta(conn, key).map_err(classify_open_sqlite_err)? {
            Some(found) if found == expected => {}
            _ => return Err(OpenError::Unusable),
        }
    }

    // `store_epoch` may differ after backup restoration; require only that it is a valid integer
    // so `catch_up` can preserve reusable vectors instead of dropping the database.
    match read_meta(conn, "store_epoch").map_err(classify_open_sqlite_err)? {
        Some(Value::Integer(epoch)) if epoch >= 1 => {}
        _ => return Err(OpenError::Unusable),
    }

    // Absent `render_version` means v1 (upgraded selectively on next `catch_up`, §16.3).
    match read_meta(conn, META_KEY_RENDER_VERSION).map_err(classify_open_sqlite_err)? {
        None => {}
        Some(Value::Integer(ver)) if (1..=i64::from(INDEX_RENDER_VERSION)).contains(&ver) => {}
        _ => return Err(OpenError::Unusable),
    }

    let has_bad_blob: bool = conn
        .query_row(
            "SELECT EXISTS (SELECT 1 FROM vectors WHERE length(vector) != ?1)",
            [expected_blob_bytes],
            |row| row.get(0),
        )
        .map_err(classify_open_sqlite_err)?;
    if has_bad_blob {
        return Err(OpenError::Unusable);
    }

    Ok(())
}

fn check_vector_conn_for_purge(
    conn: &Connection,
    expected_store_id: &str,
    expected_spec_id: &str,
    expected_dimensions: usize,
) -> Result<(), VectorCleanError> {
    check_vector_conn(
        conn,
        expected_store_id,
        expected_spec_id,
        expected_dimensions,
    )
    .map_err(|_| VectorCleanError::Vector)
}

fn classify_open_sqlite_err(err: rusqlite::Error) -> OpenError {
    if is_busy_or_locked(&err) {
        OpenError::Failed(StoreError::Sqlite(err))
    } else {
        OpenError::Unusable
    }
}

fn set_positions(
    tx: &Transaction<'_>,
    applied: &ChangePosition,
    seen: &ChangePosition,
) -> Result<(), StoreError> {
    tx.execute(
        "INSERT OR REPLACE INTO meta(key, value)
         VALUES ('applied_seq', ?1), ('applied_nonce', ?2)",
        params![applied.0, applied.1],
    )
    .map_err(map_vector_sqlite_err)?;
    set_seen_position(tx, seen)
}

fn set_seen_position(tx: &Transaction<'_>, seen: &ChangePosition) -> Result<(), StoreError> {
    tx.execute(
        "INSERT OR REPLACE INTO meta(key, value)
         VALUES ('seen_seq', ?1), ('seen_nonce', ?2)",
        params![seen.0, seen.1],
    )
    .map_err(map_vector_sqlite_err)?;
    Ok(())
}

fn read_positions(conn: &Connection) -> rusqlite::Result<Option<(ChangePosition, ChangePosition)>> {
    parse_change_positions(|key| read_meta(conn, key))
}

fn read_meta(conn: &Connection, key: &str) -> rusqlite::Result<Option<Value>> {
    conn.query_row("SELECT value FROM meta WHERE key = ?1", [key], |r| r.get(0))
        .optional()
}

fn read_meta_i64(conn: &Connection, key: &str) -> rusqlite::Result<Option<i64>> {
    match read_meta(conn, key)? {
        Some(Value::Integer(val)) => Ok(Some(val)),
        _ => Ok(None),
    }
}

/// Read `meta.render_version`, treating an absent key as version `1` (§16.3).
fn read_render_version(conn: &Connection) -> rusqlite::Result<i64> {
    match read_meta(conn, META_KEY_RENDER_VERSION)? {
        None => Ok(1),
        Some(Value::Integer(val)) => Ok(val),
        Some(_) => Err(rusqlite::Error::InvalidColumnType(
            0,
            META_KEY_RENDER_VERSION.into(),
            rusqlite::types::Type::Integer,
        )),
    }
}

fn query_vector_count(conn: &Connection, sql: &str) -> Result<usize, StoreError> {
    let raw: i64 = conn
        .prepare_cached(sql)
        .map_err(map_vector_sqlite_err)?
        .query_row([], |row| row.get(0))
        .map_err(map_vector_sqlite_err)?;
    usize::try_from(raw).map_err(|_| StoreError::VectorStore {
        reason: "corrupt_count",
    })
}

fn query_vector_count_param(conn: &Connection, sql: &str, param: i64) -> Result<usize, StoreError> {
    let raw: i64 = conn
        .prepare_cached(sql)
        .map_err(map_vector_sqlite_err)?
        .query_row([param], |row| row.get(0))
        .map_err(map_vector_sqlite_err)?;
    usize::try_from(raw).map_err(|_| StoreError::VectorStore {
        reason: "corrupt_count",
    })
}

/// Map SQLite errors originating from a vector database so corruption of `<spec_id>.db` is never
/// mistaken for `store.db` corruption (`StoreError::corruption()` stays `None`).
fn map_vector_sqlite_err(err: rusqlite::Error) -> StoreError {
    match &err {
        rusqlite::Error::SqliteFailure(ffi, _) => match ffi.code {
            ErrorCode::DatabaseCorrupt => StoreError::VectorStore {
                reason: "sqlite_corrupt",
            },
            ErrorCode::NotADatabase => StoreError::VectorStore {
                reason: "sqlite_notadb",
            },
            ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked => StoreError::Sqlite(err),
            _ => StoreError::VectorStore {
                reason: "sqlite_error",
            },
        },
        _ => StoreError::VectorStore {
            reason: "sqlite_error",
        },
    }
}

fn map_vector_store_err(err: StoreError) -> StoreError {
    match err {
        StoreError::Sqlite(sql_err) => map_vector_sqlite_err(sql_err),
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[test]
    fn search_stops_mid_scan_when_deadline_expires() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = SiltbedPaths::from_root(tmp.path().join("sb"));
        let truth = TruthStore::open_or_init(&paths).unwrap();
        let identity = truth.identity().unwrap();
        let spec_id = "a".repeat(64);
        let vs = VectorStore::open(&paths, &identity, &spec_id, 4).unwrap();

        let vec_blob = encode_vector(&[1.0_f32, 0.0, 0.0, 0.0]);
        let hash = [7u8; 32];
        let total_rows = SEARCH_DEADLINE_CHECK_BATCH * 3;
        {
            let tx = vs.conn.unchecked_transaction().unwrap();
            let mut stmt = tx
                .prepare(
                    "INSERT INTO vectors(entity, entity_id, version_id, chunk_no, part_no, text_hash, vector)
                     VALUES ('event', ?1, '', 0, 0, ?2, ?3)",
                )
                .unwrap();
            for i in 0..total_rows {
                stmt.execute(params![
                    format!("ev-{i:04}"),
                    hash.as_slice(),
                    vec_blob.as_slice()
                ])
                .unwrap();
            }
            drop(stmt);
            tx.commit().unwrap();
        }

        let query = vec![1.0_f32, 0.0, 0.0, 0.0];
        let start = Instant::now();
        let deadline = start + Duration::from_secs(1);

        // Already-expired deadline stops immediately via the public API.
        assert!(matches!(
            vs.search(std::slice::from_ref(&query), 0.5, Some(start)),
            Err(StoreError::VectorStore {
                reason: "deadline_exceeded"
            })
        ));

        // Deterministic mid-scan cutoff: pre-loop check passes, first batch check (at row 256)
        // crosses the deadline and aborts before scanning the remaining rows.
        let mut checks = 0usize;
        let mid_res = vs.search_with_now(std::slice::from_ref(&query), 0.5, Some(deadline), || {
            checks += 1;
            if checks == 1 {
                start
            } else {
                deadline + Duration::from_millis(1)
            }
        });
        assert!(matches!(
            mid_res,
            Err(StoreError::VectorStore {
                reason: "deadline_exceeded"
            })
        ));
        assert_eq!(checks, 2, "must stop at the first batch check mid-scan");

        // Unbounded search still returns all rows.
        let all = vs.search(&[query], 0.5, None).unwrap();
        assert_eq!(all.len(), total_rows);
    }
}
