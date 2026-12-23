//! Atomic truth-store hard deletion (`TruthStore::plan_purge` and `TruthStore::purge`) per §3.10.
//!
//! Preview (`plan_purge`) and execution (`purge`) share the single authoritative
//! `build_purge_plan` function. Event-to-memory text matching uses origin-scoped candidate
//! filtering, batched event streaming (bounded memory), and `aho-corasick` overlapping
//! multi-pattern search in both directions. Live binding verification
//! reuses `memory::is_evidence_binding_live_valid` (M2A-05).

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use aho_corasick::AhoCorasick;
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use siltbed_core::hash::{
    tombstone_event_hmac, tombstone_memory_dedupe_hmac, tombstone_memory_id_hmac,
    tombstone_session_hmac,
};
use siltbed_core::ids::{EventId, MemoryId, ProjectId, SessionId};
use siltbed_core::quote::normalize_quote;

use crate::StoreError;
use crate::memory::{
    ReviewInsert, append_change_log, blob_to_hash32, insert_review, is_evidence_binding_live_valid,
    revoke_effective_for_purged_evidence,
};
use crate::projects::{collect_project_merge_group, resolve_merged_project};
use crate::truth::{ReadSnapshotGuard, TruthStore, load_tombstone_hmac_key};

/// Audit reason recorded when archiving a memory whose superseder was purged (§3.10).
pub const SUPERSEDER_PURGED_REASON: &str = "superseder_purged";

/// Minimum normalized character count for any event-to-memory text match (§3.10).
const MIN_TEXT_MATCH_CHARS: usize = 8;

/// Minimum weight (ASCII char = 1, any other char = 2) of the contained side when it is only a
/// part of the other text, so that one English word such as `continue` never ties an unrelated
/// memory to a deleted event (§3.10).
const MIN_PARTIAL_MATCH_WEIGHT: usize = 16;

/// Bounds on the deleted event texts held in memory at one time during planning (§3.10).
const PURGE_EVENT_BATCH_MAX_TEXTS: usize = 256;
const PURGE_EVENT_BATCH_MAX_BYTES: usize = 1024 * 1024;

/// Page cache while a purge runs; SQLite only allocates what it uses.
const PURGE_CACHE_KIB: i64 = 256 * 1024;

/// Entity target for [`TruthStore::plan_purge`] and [`TruthStore::purge`] (§3.10).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PurgeTarget {
    Memory(MemoryId),
    Event(EventId),
    Session(SessionId),
    Project(ProjectId),
}

/// Reason a memory is scheduled for hard deletion in [`PurgePlan`] / [`PurgeReport`] (§3.10).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum DeletedMemoryReason {
    /// Directly targeted by `PurgeTarget::Memory`.
    DirectTarget,
    /// Project-scoped memory belonging to a purged project (or its merge group).
    ProjectScope,
    /// Unconfirmed memory with evidence bound to a deleted event.
    EventEvidenceBound,
    /// Unconfirmed memory with matching origin holding a copy of (part of) a deleted event's text.
    EventTextCopy,
}

/// Per-memory deletion notice surfaced in preview and report (never includes text/quotes, §3.10).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeletedMemoryNotice {
    pub memory_id: MemoryId,
    pub reason: DeletedMemoryReason,
    pub pinned: bool,
}

/// Reason a non-deleted memory is surfaced for human awareness after a purge (§3.10).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum RetainedMemoryReason {
    /// Human-confirmed memory (approved or human-authored) related to a deleted event;
    /// affected evidence is purged & quote cleared, while other fields stay for human decision.
    HumanConfirmedCopy,
    /// Related memory has a live-verified valid binding to a surviving event and none to deleted events.
    EvidenceBoundElsewhere,
    /// Global memory carries a version originating from a purged project (kept for human review).
    GlobalOriginProjectPurged,
}

/// Summary notice for a retained memory requiring human attention (never includes text/quotes).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetainedMemoryNotice {
    pub memory_id: MemoryId,
    pub reason: RetainedMemoryReason,
}

/// Dry-run preview produced by [`TruthStore::plan_purge`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PurgePlan {
    pub sessions_to_delete: usize,
    pub events_to_delete: usize,
    pub memories_to_delete: usize,
    pub projects_to_scrub: usize,
    pub sessions_to_scrub_text: usize,
    pub deleted_memories: Vec<DeletedMemoryNotice>,
    pub superseded_to_archive: Vec<MemoryId>,
    pub retained_memories: Vec<RetainedMemoryNotice>,
}

/// Outcome of [`TruthStore::plan_purge`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PurgePlanOutcome {
    Planned(PurgePlan),
    NotFound,
}

/// Actual execution report returned by [`TruthStore::purge`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PurgeReport {
    pub sessions_deleted: usize,
    pub events_deleted: usize,
    pub memories_deleted: usize,
    pub projects_scrubbed: usize,
    pub sessions_text_purged: usize,
    pub tombstones_written: usize,
    pub issues_deleted: usize,
    pub evidence_rows_purged: usize,
    pub verbatim_memories_revoked: usize,
    pub deleted_memories: Vec<DeletedMemoryNotice>,
    pub superseded_archived: Vec<MemoryId>,
    pub retained_memories: Vec<RetainedMemoryNotice>,
    pub commit_seq: Option<i64>,
    /// `false` if the rows are gone but the WAL file may still hold their old bytes, because
    /// another connection was reading or the checkpoint failed.
    pub wal_truncated: bool,
}

/// Business outcome of [`TruthStore::purge`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PurgeOutcome {
    Purged(PurgeReport),
    NotFound,
}

struct SessionPurgeMeta {
    id: String,
    provider: String,
    native_session_id: String,
}

struct InternalPurgePlan {
    sessions_to_delete: Vec<SessionPurgeMeta>,
    /// Only event IDs are stored in the plan (never holding all event texts in memory, §3.10).
    event_ids_to_delete: Vec<String>,
    memories_to_delete: Vec<DeletedMemoryNotice>,
    projects_to_scrub: BTreeSet<String>,
    /// Surviving sessions that were linked to deleted events (`title` and `vendor_meta` cleared, `text_purged_at` set).
    surviving_sessions_to_scrub: BTreeSet<String>,
    /// Evidence rows `(version_id, ord, memory_id)` on retained memories to transition to `purged`.
    evidence_to_purge: BTreeSet<(String, i64, String)>,
    /// Retained `HumanConfirmedCopy` memories whose active `human_verbatim` effective version lost its evidence.
    verbatim_memories_to_revoke: BTreeSet<String>,
    /// Surviving memories whose `superseded_by` points into `memories_to_delete`.
    superseded_to_archive: BTreeSet<String>,
    /// Memories inside `memories_to_delete` whose `superseded_by` also points into `memories_to_delete`.
    internal_superseded_to_clear: BTreeSet<String>,
    retained_memories: BTreeMap<String, RetainedMemoryReason>,
}

impl InternalPurgePlan {
    fn to_public_plan(&self) -> PurgePlan {
        PurgePlan {
            sessions_to_delete: self.sessions_to_delete.len(),
            events_to_delete: self.event_ids_to_delete.len(),
            memories_to_delete: self.memories_to_delete.len(),
            projects_to_scrub: self.projects_to_scrub.len(),
            sessions_to_scrub_text: self.surviving_sessions_to_scrub.len(),
            deleted_memories: self.memories_to_delete.clone(),
            superseded_to_archive: self
                .superseded_to_archive
                .iter()
                .cloned()
                .map(MemoryId::from_raw)
                .collect(),
            retained_memories: self
                .retained_memories
                .iter()
                .map(|(mid, &reason)| RetainedMemoryNotice {
                    memory_id: MemoryId::from_raw(mid.clone()),
                    reason,
                })
                .collect(),
        }
    }
}

impl TruthStore {
    /// Read-only hard-delete preview sharing the exact same planning logic as [`TruthStore::purge`] (§3.10).
    pub fn plan_purge(&self, target: &PurgeTarget) -> Result<PurgePlanOutcome, StoreError> {
        let conn = self.connection();
        let _snap = ReadSnapshotGuard::begin(conn)?;
        match build_purge_plan(conn, target)? {
            Some(plan) => Ok(PurgePlanOutcome::Planned(plan.to_public_plan())),
            None => Ok(PurgePlanOutcome::NotFound),
        }
    }

    /// Atomically hard-delete `target` in a single `BEGIN IMMEDIATE` transaction (writing tombstones
    /// first, archiving superseded targets, clearing text/quote copies, marking `text_purged_at`
    /// on surviving sessions, scrubbing project shells, logging `change_log`), followed by
    /// `PRAGMA wal_checkpoint(TRUNCATE)` on WAL-backed stores (§3.10).
    pub fn purge(&mut self, target: &PurgeTarget, now_ms: i64) -> Result<PurgeOutcome, StoreError> {
        // Deleting a large project touches far more pages than the default cache holds; without
        // room for them SQLite writes and rereads the same pages over and over.
        self.connection()
            .pragma_update(None, "cache_size", -PURGE_CACHE_KIB)?;
        let outcome = self.purge_in_tx(target, now_ms);
        // Failing to give memory back must not hide what happened to the data.
        let _ = self
            .connection()
            .execute_batch("PRAGMA cache_size = -2000; PRAGMA shrink_memory;");
        outcome
    }

    fn purge_in_tx(
        &mut self,
        target: &PurgeTarget,
        now_ms: i64,
    ) -> Result<PurgeOutcome, StoreError> {
        let tx = self.write_tx()?;

        let Some(plan) = build_purge_plan(&tx, target)? else {
            return Ok(PurgeOutcome::NotFound);
        };

        let hmac_key = load_tombstone_hmac_key(&tx)?;

        // 1. Write all tombstones BEFORE deleting any rows (§3.10).
        let tombstones_written = write_purge_tombstones(&tx, &plan, &hmac_key, now_ms)?;

        let mut commit_seq = None;

        // 2. Clear `superseded_by` inside `memories_to_delete` atomically WITH `archived_at` so
        //    no deleted memory ever briefly becomes active and collides with `uq_memories_topic` (M2A-04).
        {
            let mut stmt = tx.prepare_cached(
                "UPDATE memories
                 SET archived_at = COALESCE(archived_at, ?1),
                     superseded_by = NULL
                 WHERE id = ?2",
            )?;
            for mid in &plan.internal_superseded_to_clear {
                stmt.execute(params![now_ms, mid])?;
            }
        }

        // 3. Archive surviving memories that were superseded by deleted memories (§3.10).
        for mid in &plan.superseded_to_archive {
            archive_superseded_survivor(&tx, mid, now_ms)?;
            commit_seq = Some(append_change_log(&tx, "memory", mid, "upsert")?);
        }

        // 4. Hard-delete memories (`DEFERRABLE INITIALLY DEFERRED` + `ON DELETE CASCADE`).
        {
            let mut del_stmt = tx.prepare_cached("DELETE FROM memories WHERE id = ?1")?;
            let mut cl_stmt = tx.prepare_cached(
                "INSERT INTO change_log (entity, entity_id, op) VALUES ('memory', ?1, 'delete')",
            )?;
            for notice in &plan.memories_to_delete {
                del_stmt.execute(params![notice.memory_id.as_str()])?;
                cl_stmt.execute(params![notice.memory_id.as_str()])?;
                commit_seq = Some(tx.last_insert_rowid());
            }
        }

        // 5. Purge evidence/quote rows on retained memories BEFORE deleting events so
        //    `checked_at` is set and `memory_evidence_purged_terminal` is never tripped;
        //    revoke any retained `HumanConfirmedCopy` whose active `human_verbatim` lost evidence.
        let (evidence_rows_purged, verbatim_memories_revoked, ev_cl_seq) =
            apply_retained_evidence_purges(&tx, &plan, now_ms)?;
        if let Some(seq) = ev_cl_seq {
            commit_seq = Some(seq);
        }

        // 6. Hard-delete events (cascades `session_events` including forked-session links).
        {
            let mut del_stmt = tx.prepare_cached("DELETE FROM events WHERE id = ?1")?;
            let mut cl_stmt = tx.prepare_cached(
                "INSERT INTO change_log (entity, entity_id, op) VALUES ('event', ?1, 'delete')",
            )?;
            for eid in &plan.event_ids_to_delete {
                del_stmt.execute(params![eid])?;
                cl_stmt.execute(params![eid])?;
                commit_seq = Some(tx.last_insert_rowid());
            }
        }

        // 7. Scrub `title` and `vendor_meta` and set `text_purged_at` on surviving sessions
        //    that were linked to any deleted event (§3.8 & §3.10, M2A-02).
        let sessions_text_purged =
            scrub_surviving_sessions(&tx, &plan.surviving_sessions_to_scrub, now_ms)?;

        // 8. Hard-delete sessions (`ON DELETE SET NULL` clears `parent_session_id` on children)
        //    and delete `ingest_issues` belonging to deleted sessions (§3.10).
        let issues_deleted = delete_issues_of_sessions(&tx, &plan.surviving_sessions_to_scrub)?
            + delete_sessions_and_their_issues(&tx, &plan.sessions_to_delete)?;

        // 9. Scrub purged project shells (clear name & aliases, force `no_egress=1, allow_l1_sync=0`).
        for pid in &plan.projects_to_scrub {
            tx.execute(
                "DELETE FROM project_aliases WHERE project_id = ?1",
                params![pid],
            )?;
            tx.execute(
                "UPDATE projects
                 SET name = '', no_egress = 1, allow_l1_sync = 0
                 WHERE id = ?1",
                params![pid],
            )?;
        }

        // Persist pending cleanup marker atomically with the purge (§3.11).
        tx.execute(
            "INSERT OR REPLACE INTO meta(key, value) VALUES ('purge_cleanup_pending', ?1)",
            params![now_ms],
        )?;

        tx.commit()?;

        // 10. Truncate WAL on file-backed stores so old WAL frames cannot retain deleted bytes
        //     (§3.10). The deletion is already committed, so a failure here is reported, not raised.
        let wal_truncated = self.checkpoint_wal_truncate().unwrap_or(false);

        Ok(PurgeOutcome::Purged(PurgeReport {
            sessions_deleted: plan.sessions_to_delete.len(),
            events_deleted: plan.event_ids_to_delete.len(),
            memories_deleted: plan.memories_to_delete.len(),
            projects_scrubbed: plan.projects_to_scrub.len(),
            sessions_text_purged,
            tombstones_written,
            issues_deleted,
            evidence_rows_purged,
            verbatim_memories_revoked,
            deleted_memories: plan.memories_to_delete,
            superseded_archived: plan
                .superseded_to_archive
                .into_iter()
                .map(MemoryId::from_raw)
                .collect(),
            retained_memories: plan
                .retained_memories
                .into_iter()
                .map(|(mid, reason)| RetainedMemoryNotice {
                    memory_id: MemoryId::from_raw(mid),
                    reason,
                })
                .collect(),
            commit_seq,
            wal_truncated,
        }))
    }
}

fn apply_retained_evidence_purges(
    tx: &Transaction<'_>,
    plan: &InternalPurgePlan,
    now_ms: i64,
) -> Result<(usize, usize, Option<i64>), StoreError> {
    let delete_set: HashSet<&str> = plan
        .memories_to_delete
        .iter()
        .map(|n| n.memory_id.as_str())
        .collect();
    let mut retained_changed_mems: BTreeSet<String> = BTreeSet::new();
    let mut evidence_rows_purged = 0usize;

    {
        let mut upd_stmt = tx.prepare_cached(
            "UPDATE memory_evidence
             SET quote = NULL,
                 event_id = NULL,
                 source_state = 'purged',
                 evidence_stamp = NULL,
                 span_start = NULL,
                 span_end = NULL,
                 denial_reasons = NULL,
                 gate_version = NULL,
                 stale_reviewed_at = NULL,
                 checked_at = ?1
             WHERE version_id = ?2 AND ord = ?3 AND source_state <> 'purged'",
        )?;
        for (vid, ord, mid) in &plan.evidence_to_purge {
            if delete_set.contains(mid.as_str()) {
                continue;
            }
            let changed = upd_stmt.execute(params![now_ms, vid, ord])?;
            if changed > 0 {
                evidence_rows_purged += changed;
                retained_changed_mems.insert(mid.clone());
            }
        }
    }

    let mut verbatim_memories_revoked = 0usize;
    for mid in &plan.verbatim_memories_to_revoke {
        if delete_set.contains(mid.as_str()) {
            continue;
        }
        if revoke_effective_for_purged_evidence(tx, mid, now_ms)? {
            verbatim_memories_revoked += 1;
            retained_changed_mems.insert(mid.clone());
        }
    }

    let mut commit_seq = None;
    for mid in retained_changed_mems {
        commit_seq = Some(append_change_log(tx, "memory", &mid, "upsert")?);
    }

    Ok((evidence_rows_purged, verbatim_memories_revoked, commit_seq))
}

fn scrub_surviving_sessions(
    tx: &Transaction<'_>,
    surviving_sessions: &BTreeSet<String>,
    now_ms: i64,
) -> Result<usize, StoreError> {
    let mut scrubbed = 0usize;
    let mut stmt = tx.prepare_cached(
        "UPDATE sessions
         SET title = NULL,
             vendor_meta = '{}',
             text_purged_at = COALESCE(text_purged_at, ?1)
         WHERE id = ?2
           AND (text_purged_at IS NULL OR title IS NOT NULL OR vendor_meta <> '{}')",
    )?;
    for sid in surviving_sessions {
        scrubbed += stmt.execute(params![now_ms, sid])?;
    }
    Ok(scrubbed)
}

/// Issues are structure only, but a field name may still repeat a word of the deleted text.
fn delete_issues_of_sessions(
    tx: &Transaction<'_>,
    session_ids: &BTreeSet<String>,
) -> Result<usize, StoreError> {
    let mut deleted = 0;
    let mut stmt = tx.prepare_cached(
        "DELETE FROM ingest_issues
         WHERE native_session_id = (SELECT native_session_id FROM sessions WHERE id = ?1)
           AND source_id IN (
             SELECT id FROM sources WHERE provider = (SELECT provider FROM sessions WHERE id = ?1)
           )",
    )?;
    for sid in session_ids {
        deleted += stmt.execute(params![sid])?;
    }
    Ok(deleted)
}

fn delete_sessions_and_their_issues(
    tx: &Transaction<'_>,
    sessions: &[SessionPurgeMeta],
) -> Result<usize, StoreError> {
    let mut issues_deleted = 0usize;
    let mut del_sess_stmt = tx.prepare_cached("DELETE FROM sessions WHERE id = ?1")?;
    let mut del_issue_stmt = tx.prepare_cached(
        "DELETE FROM ingest_issues
         WHERE native_session_id = ?2
           AND source_id IN (SELECT id FROM sources WHERE provider = ?1)",
    )?;
    for sess in sessions {
        del_sess_stmt.execute(params![sess.id])?;
        issues_deleted += del_issue_stmt.execute(params![sess.provider, sess.native_session_id])?;
    }
    Ok(issues_deleted)
}

#[derive(Default)]
struct PurgeSeedSets {
    session_ids: BTreeSet<String>,
    event_ids: BTreeSet<String>,
    memories_to_delete: BTreeMap<String, DeletedMemoryReason>,
    projects_to_scrub: BTreeSet<String>,
    retained_memories: BTreeMap<String, RetainedMemoryReason>,
}

#[derive(Default)]
struct EventOrigins {
    sessions: Vec<(String, String)>,
    canonical_projects: Vec<String>,
}

#[derive(Default)]
struct CollectedEventContext {
    per_event: HashMap<String, EventOrigins>,
    all_sessions: BTreeSet<(String, String)>,
    all_canonical_projects: BTreeSet<String>,
    surviving_sessions_to_scrub: BTreeSet<String>,
}

struct CanonicalProjectCache {
    map: HashMap<String, String>,
}

impl CanonicalProjectCache {
    fn new() -> Self {
        Self {
            map: HashMap::new(),
        }
    }

    fn resolve(&mut self, conn: &Connection, project_id: &str) -> Result<String, StoreError> {
        if let Some(cached) = self.map.get(project_id) {
            return Ok(cached.clone());
        }
        let canonical = resolve_merged_project(conn, project_id)?;
        self.map.insert(project_id.to_string(), canonical.clone());
        Ok(canonical)
    }
}

/// Single authoritative purge planning function shared by `plan_purge` and `purge` (§3.10).
fn build_purge_plan(
    conn: &Connection,
    target: &PurgeTarget,
) -> Result<Option<InternalPurgePlan>, StoreError> {
    let mut seeds = PurgeSeedSets::default();
    if !seed_purge_target(conn, target, &mut seeds)? {
        return Ok(None);
    }

    expand_session_events(conn, &mut seeds)?;
    let sessions_to_delete = load_session_purge_metas(conn, &seeds.session_ids)?;

    let mut proj_cache = CanonicalProjectCache::new();
    let event_ctx = collect_event_origins_and_surviving_sessions(conn, &seeds, &mut proj_cache)?;

    let mut impacts = EventMemoryImpactAccum::default();

    if !seeds.event_ids.is_empty() {
        plan_event_memory_impacts(conn, &event_ctx, &mut proj_cache, &mut seeds, &mut impacts)?;
    }

    // Any memory promoted to `memories_to_delete` is removed from `retained_memories`.
    for mid in seeds.memories_to_delete.keys() {
        seeds.retained_memories.remove(mid);
    }

    let delete_id_set: BTreeSet<String> = seeds.memories_to_delete.keys().cloned().collect();
    let (superseded_to_archive, internal_superseded_to_clear) =
        collect_superseded_impacts(conn, &delete_id_set)?;

    let deleted_notices = build_deleted_memory_notices(conn, &seeds.memories_to_delete)?;

    Ok(Some(InternalPurgePlan {
        sessions_to_delete,
        event_ids_to_delete: seeds.event_ids.into_iter().collect(),
        memories_to_delete: deleted_notices,
        projects_to_scrub: seeds.projects_to_scrub,
        surviving_sessions_to_scrub: event_ctx.surviving_sessions_to_scrub,
        evidence_to_purge: impacts.evidence_to_purge,
        verbatim_memories_to_revoke: impacts.verbatim_memories_to_revoke,
        superseded_to_archive,
        internal_superseded_to_clear,
        retained_memories: seeds.retained_memories,
    }))
}

fn seed_purge_target(
    conn: &Connection,
    target: &PurgeTarget,
    seeds: &mut PurgeSeedSets,
) -> Result<bool, StoreError> {
    match target {
        PurgeTarget::Memory(mid) => {
            if !row_exists(conn, "SELECT 1 FROM memories WHERE id = ?1", mid.as_str())? {
                return Ok(false);
            }
            seeds
                .memories_to_delete
                .insert(mid.as_str().to_string(), DeletedMemoryReason::DirectTarget);
        }
        PurgeTarget::Event(eid) => {
            if !row_exists(conn, "SELECT 1 FROM events WHERE id = ?1", eid.as_str())? {
                return Ok(false);
            }
            seeds.event_ids.insert(eid.as_str().to_string());
        }
        PurgeTarget::Session(sid) => {
            if !row_exists(conn, "SELECT 1 FROM sessions WHERE id = ?1", sid.as_str())? {
                return Ok(false);
            }
            seeds.session_ids.insert(sid.as_str().to_string());
        }
        PurgeTarget::Project(pid) => {
            if !row_exists(conn, "SELECT 1 FROM projects WHERE id = ?1", pid.as_str())? {
                return Ok(false);
            }
            seed_project_purge_group(conn, pid.as_str(), seeds)?;
        }
    }
    Ok(true)
}

fn row_exists(conn: &Connection, sql: &str, id: &str) -> Result<bool, StoreError> {
    let found: Option<i64> = conn.query_row(sql, params![id], |r| r.get(0)).optional()?;
    Ok(found.is_some())
}

fn seed_project_purge_group(
    conn: &Connection,
    project_id: &str,
    seeds: &mut PurgeSeedSets,
) -> Result<(), StoreError> {
    let canonical = resolve_merged_project(conn, project_id)?;
    seeds.projects_to_scrub = collect_project_merge_group(conn, &canonical)?;

    for proj_id in &seeds.projects_to_scrub {
        {
            let mut stmt = conn.prepare_cached("SELECT id FROM sessions WHERE project_id = ?1")?;
            let rows = stmt.query_map(params![proj_id], |r| r.get::<_, String>(0))?;
            for row in rows {
                seeds.session_ids.insert(row?);
            }
        }
        {
            let mut stmt = conn.prepare_cached(
                "SELECT id FROM memories WHERE project_id = ?1 AND scope = 'project'",
            )?;
            let rows = stmt.query_map(params![proj_id], |r| r.get::<_, String>(0))?;
            for row in rows {
                seeds
                    .memories_to_delete
                    .entry(row?)
                    .or_insert(DeletedMemoryReason::ProjectScope);
            }
        }
        {
            let mut stmt = conn.prepare_cached(
                "SELECT DISTINCT m.id
                 FROM memory_versions mv
                 JOIN memories m ON m.id = mv.memory_id
                 WHERE mv.origin_project_id = ?1 AND m.scope = 'global'",
            )?;
            let rows = stmt.query_map(params![proj_id], |r| r.get::<_, String>(0))?;
            for row in rows {
                seeds
                    .retained_memories
                    .entry(row?)
                    .or_insert(RetainedMemoryReason::GlobalOriginProjectPurged);
            }
        }
    }
    Ok(())
}

fn expand_session_events(conn: &Connection, seeds: &mut PurgeSeedSets) -> Result<(), StoreError> {
    let mut stmt =
        conn.prepare_cached("SELECT event_id FROM session_events WHERE session_id = ?1")?;
    for sid in &seeds.session_ids {
        let rows = stmt.query_map(params![sid], |r| r.get::<_, String>(0))?;
        for row in rows {
            seeds.event_ids.insert(row?);
        }
    }
    Ok(())
}

fn collect_event_origins_and_surviving_sessions(
    conn: &Connection,
    seeds: &PurgeSeedSets,
    proj_cache: &mut CanonicalProjectCache,
) -> Result<CollectedEventContext, StoreError> {
    let mut ctx = CollectedEventContext::default();
    let mut stmt = conn.prepare_cached(
        "SELECT s.id, s.provider, s.native_session_id, s.project_id
         FROM session_events se
         JOIN sessions s ON s.id = se.session_id
         WHERE se.event_id = ?1",
    )?;

    for eid in &seeds.event_ids {
        let mut origins = EventOrigins::default();
        let rows = stmt.query_map(params![eid], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, Option<String>>(3)?,
            ))
        })?;
        for row in rows {
            let (sid, provider, nsid, pid_opt) = row?;
            if !seeds.session_ids.contains(&sid) {
                ctx.surviving_sessions_to_scrub.insert(sid);
            }
            let sess_key = (provider, nsid);
            if !origins.sessions.contains(&sess_key) {
                origins.sessions.push(sess_key.clone());
            }
            ctx.all_sessions.insert(sess_key);

            if let Some(pid) = pid_opt {
                let canon = proj_cache.resolve(conn, &pid)?;
                if !origins.canonical_projects.contains(&canon) {
                    origins.canonical_projects.push(canon.clone());
                }
                ctx.all_canonical_projects.insert(canon);
            }
        }
        ctx.per_event.insert(eid.clone(), origins);
    }
    Ok(ctx)
}

#[derive(Default)]
struct MemoryOriginInfo {
    canonical_projects: HashSet<String>,
    sessions: HashSet<(String, String)>,
}

/// Which memory text a pattern came from; decides how it may match a deleted event (§3.10).
enum FieldKind {
    Text,
    /// File, symbol or URL names: an event that merely mentions one is not copied by it.
    Ref,
    Quote {
        version_id: String,
        ord: i64,
    },
}

struct FieldOwner {
    memory_id: String,
    kind: FieldKind,
}

/// How a memory field and a deleted event's text overlap.
#[derive(Clone, Copy, PartialEq, Eq)]
enum TextOverlap {
    Identical,
    FieldInsideEvent,
    EventInsideField,
}

/// Classify one automaton hit, or `None` when the shared text is too short to mean a copy.
fn overlap_of(matched: &str, haystack_len: usize, inside: TextOverlap) -> Option<TextOverlap> {
    if matched.len() == haystack_len {
        return Some(TextOverlap::Identical);
    }
    let weight: usize = matched.chars().map(|c| 2 - usize::from(c.is_ascii())).sum();
    (weight >= MIN_PARTIAL_MATCH_WEIGHT).then_some(inside)
}

#[derive(Default)]
struct EventMemoryImpactAccum {
    evidence_to_purge: BTreeSet<(String, i64, String)>,
    verbatim_memories_to_revoke: BTreeSet<String>,
}

fn plan_event_memory_impacts(
    conn: &Connection,
    event_ctx: &CollectedEventContext,
    proj_cache: &mut CanonicalProjectCache,
    seeds: &mut PurgeSeedSets,
    impacts: &mut EventMemoryImpactAccum,
) -> Result<(), StoreError> {
    // Clue 1: evidence rows bound directly to any deleted event (`ix_evidence_event`).
    let bound_evidence_by_mem =
        collect_bound_evidence_by_memory(conn, &seeds.event_ids, &seeds.memories_to_delete)?;

    // Clue 2: origin-compatible candidate memories NOT already in `memories_to_delete`.
    let mut candidate_mem_ids =
        collect_origin_candidate_memories(conn, event_ctx, &seeds.memories_to_delete)?;
    for mid in bound_evidence_by_mem.keys() {
        candidate_mem_ids.insert(mid.clone());
    }

    let mut copies = TextCopies::default();

    if !candidate_mem_ids.is_empty() {
        run_streaming_mutual_containment(
            conn,
            &seeds.event_ids,
            event_ctx,
            &candidate_mem_ids,
            proj_cache,
            &mut copies,
        )?;
    }

    // Union of Clue 1 and Clue 2 related memories.
    let mut related: BTreeSet<String> = BTreeSet::new();
    related.extend(bound_evidence_by_mem.keys().cloned());
    related.append(&mut copies.memories);

    for mid in related {
        if seeds.memories_to_delete.contains_key(&mid) {
            continue;
        }
        classify_related_memory(
            conn,
            &mid,
            bound_evidence_by_mem.get(&mid),
            copies.quotes.get(&mid),
            seeds,
            impacts,
        )?;
    }

    Ok(())
}

fn collect_bound_evidence_by_memory(
    conn: &Connection,
    event_ids: &BTreeSet<String>,
    already_deleting: &BTreeMap<String, DeletedMemoryReason>,
) -> Result<HashMap<String, BTreeSet<(String, i64)>>, StoreError> {
    let mut by_mem: HashMap<String, BTreeSet<(String, i64)>> = HashMap::new();
    let mut stmt = conn.prepare_cached(
        "SELECT e.version_id, e.ord, mv.memory_id
         FROM memory_evidence e
         JOIN memory_versions mv ON mv.id = e.version_id
         WHERE e.event_id = ?1 AND e.source_state <> 'purged'",
    )?;
    for eid in event_ids {
        let rows = stmt.query_map(params![eid], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, String>(2)?,
            ))
        })?;
        for row in rows {
            let (vid, ord, mid) = row?;
            if already_deleting.contains_key(&mid) {
                continue;
            }
            by_mem.entry(mid).or_default().insert((vid, ord));
        }
    }
    Ok(by_mem)
}

fn collect_origin_candidate_memories(
    conn: &Connection,
    event_ctx: &CollectedEventContext,
    already_deleting: &BTreeMap<String, DeletedMemoryReason>,
) -> Result<BTreeSet<String>, StoreError> {
    let mut candidates: BTreeSet<String> = BTreeSet::new();

    // Expand every canonical project into its full merge group so `merged_into` equivalence works
    // in both directions without full table scans.
    let mut expanded_projects: BTreeSet<String> = BTreeSet::new();
    for canon in &event_ctx.all_canonical_projects {
        for member in collect_project_merge_group(conn, canon)? {
            expanded_projects.insert(member);
        }
    }

    if !expanded_projects.is_empty() {
        let mut by_proj = conn.prepare_cached("SELECT id FROM memories WHERE project_id = ?1")?;
        let mut by_origin = conn.prepare_cached(
            "SELECT DISTINCT memory_id FROM memory_versions WHERE origin_project_id = ?1",
        )?;
        for pid in &expanded_projects {
            for row in by_proj.query_map(params![pid], |r| r.get::<_, String>(0))? {
                let mid = row?;
                if !already_deleting.contains_key(&mid) {
                    candidates.insert(mid);
                }
            }
            for row in by_origin.query_map(params![pid], |r| r.get::<_, String>(0))? {
                let mid = row?;
                if !already_deleting.contains_key(&mid) {
                    candidates.insert(mid);
                }
            }
        }
    }

    if !event_ctx.all_sessions.is_empty() {
        let mut by_sess = conn.prepare_cached(
            "SELECT DISTINCT memory_id
             FROM memory_versions
             WHERE provider = ?1 AND native_session_id = ?2",
        )?;
        for (prov, nsid) in &event_ctx.all_sessions {
            for row in by_sess.query_map(params![prov, nsid], |r| r.get::<_, String>(0))? {
                let mid = row?;
                if !already_deleting.contains_key(&mid) {
                    candidates.insert(mid);
                }
            }
        }
    }

    Ok(candidates)
}

struct CandidateVersionRow {
    id: String,
    title: String,
    body: String,
    reason: String,
    origin_project_id: Option<String>,
    provider: Option<String>,
    native_session_id: Option<String>,
}

/// Memories holding a copy of deleted text, and the evidence rows whose `quote` is such a copy.
#[derive(Default)]
struct TextCopies {
    memories: BTreeSet<String>,
    quotes: HashMap<String, BTreeSet<(String, i64)>>,
}

/// Where the deleted events that share some text came from.
#[derive(Default)]
struct OriginSet<'a> {
    sessions: HashSet<&'a (String, String)>,
    canonical_projects: HashSet<&'a str>,
}

impl<'a> OriginSet<'a> {
    fn add(&mut self, event: &'a EventOrigins) {
        self.sessions.extend(&event.sessions);
        self.canonical_projects
            .extend(event.canonical_projects.iter().map(String::as_str));
    }

    fn merge(&mut self, other: &OriginSet<'a>) {
        self.sessions.extend(&other.sessions);
        self.canonical_projects.extend(&other.canonical_projects);
    }

    fn matches(&self, memory: &MemoryOriginInfo) -> bool {
        memory
            .canonical_projects
            .iter()
            .any(|p| self.canonical_projects.contains(p.as_str()))
            || memory.sessions.iter().any(|s| self.sessions.contains(s))
    }
}

/// Matches collected per distinct field text. Owners are only looked at once at the end, so many
/// events and many memories sharing one text do not multiply.
struct FieldMatches<'a> {
    /// The field is only a part of the event.
    mentioned: Vec<OriginSet<'a>>,
    /// The field equals the event or contains all of it.
    copied: Vec<OriginSet<'a>>,
}

impl<'a> FieldMatches<'a> {
    fn new(fields: usize) -> Self {
        Self {
            mentioned: (0..fields).map(|_| OriginSet::default()).collect(),
            copied: (0..fields).map(|_| OriginSet::default()).collect(),
        }
    }

    fn slot(&mut self, field_idx: usize, overlap: TextOverlap) -> Option<&mut OriginSet<'a>> {
        match overlap {
            TextOverlap::FieldInsideEvent => self.mentioned.get_mut(field_idx),
            TextOverlap::Identical | TextOverlap::EventInsideField => {
                self.copied.get_mut(field_idx)
            }
        }
    }
}

struct CandidatePatternBank {
    mem_origins: HashMap<String, MemoryOriginInfo>,
    patterns: Vec<String>,
    owners: Vec<Vec<FieldOwner>>,
}

impl CandidatePatternBank {
    fn collect(&self, matches: &FieldMatches<'_>, copies: &mut TextCopies) {
        for ((owners, mentioned), copied) in self
            .owners
            .iter()
            .zip(&matches.mentioned)
            .zip(&matches.copied)
        {
            for owner in owners {
                let Some(origin) = self.mem_origins.get(&owner.memory_id) else {
                    continue;
                };
                let is_copy = copied.matches(origin)
                    || (!matches!(owner.kind, FieldKind::Ref) && mentioned.matches(origin));
                if !is_copy {
                    continue;
                }
                copies.memories.insert(owner.memory_id.clone());
                if let FieldKind::Quote { version_id, ord } = &owner.kind {
                    copies
                        .quotes
                        .entry(owner.memory_id.clone())
                        .or_default()
                        .insert((version_id.clone(), *ord));
                }
            }
        }
    }

    fn add_field(
        pat_index: &mut HashMap<String, usize>,
        patterns: &mut Vec<String>,
        owners: &mut Vec<Vec<FieldOwner>>,
        raw: &str,
        memory_id: &str,
        kind: FieldKind,
    ) {
        let norm = normalize_quote(raw);
        if norm.chars().count() < MIN_TEXT_MATCH_CHARS {
            return;
        }
        let idx = if let Some(&existing) = pat_index.get(&norm) {
            existing
        } else {
            let next_idx = patterns.len();
            pat_index.insert(norm.clone(), next_idx);
            patterns.push(norm);
            owners.push(Vec::new());
            next_idx
        };
        if let Some(slot) = owners.get_mut(idx) {
            slot.push(FieldOwner {
                memory_id: memory_id.to_string(),
                kind,
            });
        }
    }
}

fn load_candidate_version_rows(
    conn: &Connection,
    memory_id: &str,
) -> Result<Vec<CandidateVersionRow>, StoreError> {
    let mut ver_stmt = conn.prepare_cached(
        "SELECT id, title, body, reason, origin_project_id, provider, native_session_id
         FROM memory_versions
         WHERE memory_id = ?1",
    )?;
    let rows = ver_stmt.query_map(params![memory_id], |r| {
        Ok(CandidateVersionRow {
            id: r.get(0)?,
            title: r.get(1)?,
            body: r.get(2)?,
            reason: r.get(3)?,
            origin_project_id: r.get(4)?,
            provider: r.get(5)?,
            native_session_id: r.get(6)?,
        })
    })?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

fn load_candidate_pattern_bank(
    conn: &Connection,
    candidate_mem_ids: &BTreeSet<String>,
    proj_cache: &mut CanonicalProjectCache,
) -> Result<CandidatePatternBank, StoreError> {
    let mut mem_origins: HashMap<String, MemoryOriginInfo> =
        HashMap::with_capacity(candidate_mem_ids.len());
    let mut pat_index: HashMap<String, usize> = HashMap::new();
    let mut patterns: Vec<String> = Vec::new();
    let mut owners: Vec<Vec<FieldOwner>> = Vec::new();

    let mut mem_proj_stmt = conn.prepare_cached("SELECT project_id FROM memories WHERE id = ?1")?;
    let mut refs_stmt =
        conn.prepare_cached("SELECT value FROM memory_refs WHERE version_id = ?1")?;
    let mut ev_stmt = conn.prepare_cached(
        "SELECT ord, quote FROM memory_evidence
         WHERE version_id = ?1 AND source_state <> 'purged' AND quote IS NOT NULL",
    )?;
    let mut rev_stmt = conn.prepare_cached(
        // The daemon only writes fixed reasons of its own.
        "SELECT reason FROM memory_reviews
         WHERE memory_id = ?1 AND reason IS NOT NULL AND actor <> 'daemon'",
    )?;

    for mid in candidate_mem_ids {
        let mut origin = MemoryOriginInfo::default();
        let mem_pid: Option<String> = mem_proj_stmt
            .query_row(params![mid], |r| r.get(0))
            .optional()?
            .flatten();
        if let Some(pid) = mem_pid {
            origin
                .canonical_projects
                .insert(proj_cache.resolve(conn, &pid)?);
        }

        for ver in load_candidate_version_rows(conn, mid)? {
            if let Some(opid) = ver.origin_project_id {
                origin
                    .canonical_projects
                    .insert(proj_cache.resolve(conn, &opid)?);
            }
            if let (Some(p), Some(s)) = (ver.provider, ver.native_session_id) {
                origin.sessions.insert((p, s));
            }
            for raw in [&ver.title, &ver.body, &ver.reason] {
                CandidatePatternBank::add_field(
                    &mut pat_index,
                    &mut patterns,
                    &mut owners,
                    raw,
                    mid,
                    FieldKind::Text,
                );
            }
            for r_row in refs_stmt.query_map(params![ver.id], |r| r.get::<_, String>(0))? {
                CandidatePatternBank::add_field(
                    &mut pat_index,
                    &mut patterns,
                    &mut owners,
                    &r_row?,
                    mid,
                    FieldKind::Ref,
                );
            }
            for e_row in ev_stmt.query_map(params![ver.id], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
            })? {
                let (ord, quote) = e_row?;
                CandidatePatternBank::add_field(
                    &mut pat_index,
                    &mut patterns,
                    &mut owners,
                    &quote,
                    mid,
                    FieldKind::Quote {
                        version_id: ver.id.clone(),
                        ord,
                    },
                );
            }
        }

        for rev_row in rev_stmt.query_map(params![mid], |r| r.get::<_, String>(0))? {
            CandidatePatternBank::add_field(
                &mut pat_index,
                &mut patterns,
                &mut owners,
                &rev_row?,
                mid,
                FieldKind::Text,
            );
        }

        mem_origins.insert(mid.clone(), origin);
    }

    Ok(CandidatePatternBank {
        mem_origins,
        patterns,
        owners,
    })
}

/// Distinct deleted event texts collected for one `EventInsideField` pass.
#[derive(Default)]
struct EventTextBatch<'a> {
    patterns: Vec<String>,
    origins: Vec<OriginSet<'a>>,
    index: HashMap<String, usize>,
    bytes: usize,
}

impl<'a> EventTextBatch<'a> {
    fn push(&mut self, event: &'a EventOrigins, normalized: String) {
        if let Some(known) = self
            .index
            .get(&normalized)
            .and_then(|&slot| self.origins.get_mut(slot))
        {
            known.add(event);
            return;
        }
        let mut origins = OriginSet::default();
        origins.add(event);
        self.bytes += normalized.len();
        self.index.insert(normalized.clone(), self.patterns.len());
        self.patterns.push(normalized);
        self.origins.push(origins);
    }

    fn is_full(&self) -> bool {
        self.patterns.len() >= PURGE_EVENT_BATCH_MAX_TEXTS
            || self.bytes >= PURGE_EVENT_BATCH_MAX_BYTES
    }
}

/// Find memories holding a copy of a deleted event's text, in both directions, with multi-pattern
/// matching instead of pairwise comparison and without keeping all deleted texts in memory (§3.10).
fn run_streaming_mutual_containment(
    conn: &Connection,
    event_ids: &BTreeSet<String>,
    event_ctx: &CollectedEventContext,
    candidate_mem_ids: &BTreeSet<String>,
    proj_cache: &mut CanonicalProjectCache,
    copies: &mut TextCopies,
) -> Result<(), StoreError> {
    let bank = load_candidate_pattern_bank(conn, candidate_mem_ids, proj_cache)?;
    let Some(longest_field) = bank.patterns.iter().map(String::len).max() else {
        return Ok(());
    };
    let fields = AhoCorasick::new(&bank.patterns).map_err(|_| StoreError::CorruptData {
        context: "purge.aho_corasick_fields",
    })?;

    let mut text_stmt = conn.prepare_cached("SELECT text FROM events WHERE id = ?1")?;
    let mut batch = EventTextBatch::default();
    let mut matches = FieldMatches::new(bank.patterns.len());

    for (eid, event) in event_ids
        .iter()
        .filter_map(|eid| Some((eid, event_ctx.per_event.get(eid)?)))
    {
        let Some(raw_text) = text_stmt
            .query_row(params![eid], |r| r.get::<_, String>(0))
            .optional()?
        else {
            continue;
        };
        let text = normalize_quote(&raw_text);
        drop(raw_text);
        if text.chars().count() < MIN_TEXT_MATCH_CHARS {
            continue;
        }

        let mut seen: HashSet<usize> = HashSet::new();
        for hit in fields.find_overlapping_iter(&text) {
            let field_idx = hit.pattern().as_usize();
            if !seen.insert(field_idx) {
                continue;
            }
            let Some(field) = bank.patterns.get(field_idx) else {
                continue;
            };
            if let Some(overlap) = overlap_of(field, text.len(), TextOverlap::FieldInsideEvent)
                && let Some(origins) = matches.slot(field_idx, overlap)
            {
                origins.add(event);
            }
        }

        // An event longer than every field cannot be contained in one.
        if text.len() <= longest_field {
            batch.push(event, text);
            if batch.is_full() {
                match_events_inside_fields(&std::mem::take(&mut batch), &bank, &mut matches)?;
            }
        }
    }
    match_events_inside_fields(&batch, &bank, &mut matches)?;
    bank.collect(&matches, copies);
    Ok(())
}

fn match_events_inside_fields<'a>(
    batch: &EventTextBatch<'a>,
    bank: &CandidatePatternBank,
    matches: &mut FieldMatches<'a>,
) -> Result<(), StoreError> {
    if batch.patterns.is_empty() {
        return Ok(());
    }
    let events = AhoCorasick::new(&batch.patterns).map_err(|_| StoreError::CorruptData {
        context: "purge.aho_corasick_events",
    })?;
    for (field_idx, field) in bank.patterns.iter().enumerate() {
        let mut seen: HashSet<usize> = HashSet::new();
        for hit in events.find_overlapping_iter(field) {
            let slot = hit.pattern().as_usize();
            if !seen.insert(slot) {
                continue;
            }
            if let (Some(text), Some(origins)) = (batch.patterns.get(slot), batch.origins.get(slot))
                && let Some(overlap) = overlap_of(text, field.len(), TextOverlap::EventInsideField)
                && let Some(known) = matches.slot(field_idx, overlap)
            {
                known.merge(origins);
            }
        }
    }
    Ok(())
}

fn classify_related_memory(
    conn: &Connection,
    mid: &str,
    bound_to_purged: Option<&BTreeSet<(String, i64)>>,
    quote_matched: Option<&BTreeSet<(String, i64)>>,
    seeds: &mut PurgeSeedSets,
    impacts: &mut EventMemoryImpactAccum,
) -> Result<(), StoreError> {
    let has_bound_to_purged = bound_to_purged.is_some_and(|s| !s.is_empty());

    // Live §3.9 check on every non-purged evidence row pointing to a SURVIVING event (M2A-05).
    let live_valid_elsewhere_rows =
        collect_live_valid_elsewhere_evidence(conn, mid, &seeds.event_ids)?;
    let has_live_valid_elsewhere = !live_valid_elsewhere_rows.is_empty();

    let reason = if has_live_valid_elsewhere && !has_bound_to_purged {
        RetainedMemoryReason::EvidenceBoundElsewhere
    } else if is_memory_human_confirmed(conn, mid)? {
        RetainedMemoryReason::HumanConfirmedCopy
    } else {
        let reason = if has_bound_to_purged {
            DeletedMemoryReason::EventEvidenceBound
        } else {
            DeletedMemoryReason::EventTextCopy
        };
        seeds.memories_to_delete.insert(mid.to_string(), reason);
        return Ok(());
    };

    let mut versions_losing_evidence: HashSet<&str> = HashSet::new();
    let copied_quotes = quote_matched
        .into_iter()
        .flatten()
        .filter(|row| !live_valid_elsewhere_rows.contains(*row));
    for (vid, ord) in bound_to_purged.into_iter().flatten().chain(copied_quotes) {
        impacts
            .evidence_to_purge
            .insert((vid.clone(), *ord, mid.to_string()));
        versions_losing_evidence.insert(vid);
    }

    // Whatever the reason for keeping the memory, a version that was active only because of the
    // user's own words must not stay active once those are gone.
    let effective_verbatim: Option<String> = conn
        .query_row(
            "SELECT effective_version_id FROM memories
             WHERE id = ?1 AND effective_basis = 'human_verbatim'",
            params![mid],
            |r| r.get(0),
        )
        .optional()?
        .flatten();
    if effective_verbatim.is_some_and(|vid| versions_losing_evidence.contains(vid.as_str())) {
        impacts.verbatim_memories_to_revoke.insert(mid.to_string());
    }

    record_retained_reason(&mut seeds.retained_memories, mid.to_string(), reason);
    Ok(())
}

fn collect_live_valid_elsewhere_evidence(
    conn: &Connection,
    memory_id: &str,
    deleted_event_ids: &BTreeSet<String>,
) -> Result<HashSet<(String, i64)>, StoreError> {
    let mut rows_to_check: Vec<(String, i64)> = Vec::new();
    {
        let mut stmt = conn.prepare_cached(
            "SELECT e.version_id, e.ord, e.event_id
             FROM memory_versions mv
             JOIN memory_evidence e ON e.version_id = mv.id
             WHERE mv.memory_id = ?1
               AND e.source_state = 'matched'
               AND e.event_id IS NOT NULL",
        )?;
        let rows = stmt.query_map(params![memory_id], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, String>(2)?,
            ))
        })?;
        for row in rows {
            let (vid, ord, eid) = row?;
            if !deleted_event_ids.contains(&eid) {
                rows_to_check.push((vid, ord));
            }
        }
    }

    let mut live_valid = HashSet::new();
    for (vid, ord) in rows_to_check {
        if is_evidence_binding_live_valid(conn, &vid, ord)? {
            live_valid.insert((vid, ord));
        }
    }
    Ok(live_valid)
}

fn is_memory_human_confirmed(conn: &Connection, memory_id: &str) -> Result<bool, StoreError> {
    let approved: Option<i64> = conn
        .prepare_cached(
            "SELECT 1 FROM memory_reviews
             WHERE memory_id = ?1 AND action = 'approve' AND actor = 'human'
             LIMIT 1",
        )?
        .query_row(params![memory_id], |r| r.get(0))
        .optional()?;
    if approved.is_some() {
        return Ok(true);
    }

    let authored: Option<i64> = conn
        .prepare_cached(
            "SELECT 1 FROM memory_versions
             WHERE memory_id = ?1 AND author_kind = 'human'
             LIMIT 1",
        )?
        .query_row(params![memory_id], |r| r.get(0))
        .optional()?;
    Ok(authored.is_some())
}

fn record_retained_reason(
    retained: &mut BTreeMap<String, RetainedMemoryReason>,
    memory_id: String,
    reason: RetainedMemoryReason,
) {
    retained
        .entry(memory_id)
        .and_modify(|existing| {
            if reason < *existing {
                *existing = reason;
            }
        })
        .or_insert(reason);
}

fn build_deleted_memory_notices(
    conn: &Connection,
    memories_to_delete: &BTreeMap<String, DeletedMemoryReason>,
) -> Result<Vec<DeletedMemoryNotice>, StoreError> {
    let mut out = Vec::with_capacity(memories_to_delete.len());
    let mut stmt = conn.prepare_cached("SELECT pinned_at FROM memories WHERE id = ?1")?;
    for (mid, &reason) in memories_to_delete {
        let pinned_at: Option<i64> = stmt
            .query_row(params![mid], |r| r.get(0))
            .optional()?
            .flatten();
        out.push(DeletedMemoryNotice {
            memory_id: MemoryId::from_raw(mid.clone()),
            reason,
            pinned: pinned_at.is_some(),
        });
    }
    Ok(out)
}

fn collect_superseded_impacts(
    conn: &Connection,
    memories_to_delete: &BTreeSet<String>,
) -> Result<(BTreeSet<String>, BTreeSet<String>), StoreError> {
    let mut superseded_to_archive: BTreeSet<String> = BTreeSet::new();
    let mut internal_superseded_to_clear: BTreeSet<String> = BTreeSet::new();
    let mut stmt = conn.prepare_cached(
        "SELECT id FROM memories WHERE superseded_by = ?1 AND superseded_by IS NOT NULL",
    )?;
    for mid in memories_to_delete {
        let rows = stmt.query_map(params![mid], |r| r.get::<_, String>(0))?;
        for row in rows {
            let sub_id = row?;
            if memories_to_delete.contains(&sub_id) {
                internal_superseded_to_clear.insert(sub_id);
            } else {
                superseded_to_archive.insert(sub_id);
            }
        }
    }
    Ok((superseded_to_archive, internal_superseded_to_clear))
}

fn load_session_purge_metas(
    conn: &Connection,
    session_ids: &BTreeSet<String>,
) -> Result<Vec<SessionPurgeMeta>, StoreError> {
    let mut out = Vec::with_capacity(session_ids.len());
    let mut stmt =
        conn.prepare_cached("SELECT id, provider, native_session_id FROM sessions WHERE id = ?1")?;
    for sid in session_ids {
        let row = stmt
            .query_row(params![sid], |r| {
                Ok(SessionPurgeMeta {
                    id: r.get(0)?,
                    provider: r.get(1)?,
                    native_session_id: r.get(2)?,
                })
            })
            .optional()?;
        if let Some(meta) = row {
            out.push(meta);
        }
    }
    Ok(out)
}

fn write_purge_tombstones(
    tx: &Transaction<'_>,
    plan: &InternalPurgePlan,
    hmac_key: &[u8; 32],
    now_ms: i64,
) -> Result<usize, StoreError> {
    let mut written = 0usize;
    let mut ins_tomb = tx.prepare_cached(
        "INSERT OR IGNORE INTO tombstones(target, provider, key_hmac, key_kind, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5)",
    )?;

    for sess in &plan.sessions_to_delete {
        let mac = tombstone_session_hmac(hmac_key, &sess.provider, &sess.native_session_id);
        written += ins_tomb.execute(params![
            "session",
            sess.provider,
            mac.as_slice(),
            "native",
            now_ms
        ])?;
    }

    {
        let mut ev_key_stmt = tx.prepare_cached(
            "SELECT provider, dedupe_key, native_event_id FROM events WHERE id = ?1",
        )?;
        for eid in &plan.event_ids_to_delete {
            let row: Option<(String, String, Option<String>)> = ev_key_stmt
                .query_row(params![eid], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                .optional()?;
            if let Some((provider, dedupe_key, native_event_id)) = row {
                let mac = tombstone_event_hmac(hmac_key, &provider, &dedupe_key);
                let key_kind = if native_event_id.as_deref() == Some(dedupe_key.as_str()) {
                    "native"
                } else {
                    "composite"
                };
                written += ins_tomb.execute(params![
                    "event",
                    provider,
                    mac.as_slice(),
                    key_kind,
                    now_ms
                ])?;
            }
        }
    }

    {
        let mut dh_stmt =
            tx.prepare_cached("SELECT dedupe_hash FROM memory_versions WHERE memory_id = ?1")?;
        for notice in &plan.memories_to_delete {
            let mid = notice.memory_id.as_str();
            let id_mac = tombstone_memory_id_hmac(hmac_key, mid);
            written +=
                ins_tomb.execute(params!["memory", "", id_mac.as_slice(), "native", now_ms])?;

            let rows = dh_stmt.query_map(params![mid], |r| r.get::<_, Vec<u8>>(0))?;
            for row in rows {
                let dh = row?;
                let dh_mac = tombstone_memory_dedupe_hmac(hmac_key, &dh);
                written += ins_tomb.execute(params![
                    "memory",
                    "",
                    dh_mac.as_slice(),
                    "composite",
                    now_ms
                ])?;
            }
        }
    }

    Ok(written)
}

fn archive_superseded_survivor(
    tx: &Transaction<'_>,
    memory_id: &str,
    now_ms: i64,
) -> Result<(), StoreError> {
    let (head_vid, hash_blob): (String, Vec<u8>) = tx.query_row(
        "SELECT m.head_version_id, mv.content_hash
         FROM memories m
         JOIN memory_versions mv ON mv.id = m.head_version_id
         WHERE m.id = ?1",
        params![memory_id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let content_hash = blob_to_hash32(&hash_blob, "memory_versions.content_hash")?;

    tx.execute(
        "UPDATE memories
         SET archived_at = COALESCE(archived_at, ?1),
             superseded_by = NULL
         WHERE id = ?2",
        params![now_ms, memory_id],
    )?;

    insert_review(
        tx,
        &ReviewInsert {
            memory_id,
            version_id: &head_vid,
            action: "archive",
            actor: "daemon",
            content_hash: &content_hash,
            reason: Some(SUPERSEDER_PURGED_REASON),
            recorded_at: now_ms,
        },
    )?;

    Ok(())
}
