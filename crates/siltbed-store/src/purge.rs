//! Atomic truth-store hard deletion (`TruthStore::plan_purge` and `TruthStore::purge`) per §3.10.
//!
//! Preview (`plan_purge`) and execution (`purge`) share the single authoritative
//! `build_purge_plan` function. Event-to-memory text matching uses origin-scoped candidate
//! filtering, batched event streaming (bounded memory), and `aho-corasick` overlapping
//! multi-pattern search in both directions. Live binding verification
//! reuses `memory::is_evidence_binding_live_valid` (M2A-05).

use std::borrow::Cow;
use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::Path;
use std::rc::Rc;

use aho_corasick::AhoCorasick;
use rusqlite::{Connection, OptionalExtension, Rows, Transaction, params};
use siltbed_core::hash::{
    sha256, tombstone_event_hmac, tombstone_memory_dedupe_hmac, tombstone_memory_id_hmac,
    tombstone_session_hmac,
};
use siltbed_core::ids::{EventId, MemoryId, ProjectId, SessionId};
use siltbed_core::quote::normalize_quote;

use crate::StoreError;
use crate::ingest::{is_event_tombstoned, is_session_tombstoned};
use crate::maintenance::mark_purge_cleanup_pending;
use crate::memory::{
    ReviewInsert, append_change_log, blob_to_hash32, has_memory_tombstone, insert_review,
    is_evidence_binding_live_valid, revoke_effective_for_purged_evidence,
};
use crate::projects::{collect_project_merge_group, resolve_merged_project};
use crate::truth::{
    ReadSnapshotGuard, TruthStore, load_tombstone_hmac_key, map_sqlite_err, open_immutable,
};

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
    /// Sessions that were linked to deleted events and stay, but lose their title, metadata and
    /// issues for good.
    surviving_sessions: BTreeSet<String>,
    /// How many of them have any of that now.
    sessions_with_text: usize,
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
            sessions_to_scrub_text: self.sessions_with_text,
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

        // 1. Write all tombstones BEFORE deleting any rows (§3.10), and record the exact total
        //    count in `meta.tombstone_count` in the same transaction (§3.11).
        let tombstones_written = write_purge_tombstones(&tx, &plan, &hmac_key, now_ms)?;
        tx.execute(
            "INSERT OR REPLACE INTO meta(key, value)
             VALUES ('tombstone_count', (SELECT count(*) FROM tombstones))",
            [],
        )?;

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
        scrub_sessions(&tx, &plan.surviving_sessions, now_ms)?;

        // 8. Hard-delete sessions (`ON DELETE SET NULL` clears `parent_session_id` on children)
        //    and delete `ingest_issues` belonging to deleted sessions (§3.10).
        let issues_deleted = delete_issues_of_sessions(&tx, &plan.surviving_sessions)?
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
        mark_purge_cleanup_pending(&tx, now_ms)?;

        tx.commit()?;

        // 10. Truncate WAL on file-backed stores so old WAL frames cannot retain deleted bytes
        //     (§3.10). The deletion is already committed, so a failure here is reported, not raised.
        let wal_truncated = self.checkpoint_wal_truncate().unwrap_or(false);

        Ok(PurgeOutcome::Purged(PurgeReport {
            sessions_deleted: plan.sessions_to_delete.len(),
            events_deleted: plan.event_ids_to_delete.len(),
            memories_deleted: plan.memories_to_delete.len(),
            projects_scrubbed: plan.projects_to_scrub.len(),
            sessions_text_purged: plan.sessions_with_text,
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

fn scrub_sessions(
    tx: &Transaction<'_>,
    session_ids: &BTreeSet<String>,
    now_ms: i64,
) -> Result<(), StoreError> {
    let mut stmt = tx.prepare_cached(
        "UPDATE sessions
         SET title = NULL,
             vendor_meta = '{}',
             text_purged_at = COALESCE(text_purged_at, ?1)
         WHERE id = ?2",
    )?;
    for sid in session_ids {
        stmt.execute(params![now_ms, sid])?;
    }
    Ok(())
}

fn delete_issues_of_sessions(
    tx: &Transaction<'_>,
    session_ids: &BTreeSet<String>,
) -> Result<usize, StoreError> {
    let mut deleted = 0;
    for session in load_session_purge_metas(tx, session_ids)? {
        deleted += delete_issues_of_session(tx, &session.provider, &session.native_session_id)?;
    }
    Ok(deleted)
}

/// Delete the issues of a session from all its sources, and return how many there were. They
/// describe structure only, but a field name may still repeat a word of a deleted text.
pub(crate) const DELETE_SESSION_ISSUES_SQL: &str = "
DELETE FROM ingest_issues
WHERE native_session_id = ?2
  AND native_session_id IS NOT NULL
  AND EXISTS (
      SELECT 1 FROM sources s
      WHERE s.id = ingest_issues.source_id
        AND s.provider = ?1
  )
";

pub(crate) fn delete_issues_of_session(
    tx: &Transaction<'_>,
    provider: &str,
    native_session_id: &str,
) -> Result<usize, StoreError> {
    let deleted = tx
        .prepare_cached(DELETE_SESSION_ISSUES_SQL)?
        .execute(params![provider, native_session_id])?;
    Ok(deleted)
}

fn delete_sessions_and_their_issues(
    tx: &Transaction<'_>,
    sessions: &[SessionPurgeMeta],
) -> Result<usize, StoreError> {
    let mut issues_deleted = 0usize;
    let mut del_sess_stmt = tx.prepare_cached("DELETE FROM sessions WHERE id = ?1")?;
    for sess in sessions {
        del_sess_stmt.execute(params![sess.id])?;
        issues_deleted += delete_issues_of_session(tx, &sess.provider, &sess.native_session_id)?;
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

/// Where a text came from. A memory and an event only belong together if they share one.
#[derive(PartialEq, Eq, Hash)]
enum Origin {
    Session {
        provider: String,
        native_session_id: String,
    },
    /// The project that others were merged into.
    Project(String),
}

/// A set of origins by their number in [`DeletedEvents::origin_ids`].
type Origins = HashSet<u32>;

#[derive(Default)]
struct DeletedEvents {
    origin_ids: HashMap<Origin, u32>,
    /// Events of the same sessions share one set, since a session may have very many of them.
    origins_of: Vec<(String, Rc<Origins>)>,
    surviving_sessions: BTreeSet<String>,
}

impl DeletedEvents {
    fn origin_id(&mut self, origin: Origin) -> u32 {
        let next = u32::try_from(self.origin_ids.len()).unwrap_or(u32::MAX);
        *self.origin_ids.entry(origin).or_insert(next)
    }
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
    seeds.event_ids = with_other_readings(conn, &seeds.event_ids, usize::MAX)?;
    let sessions_to_delete = load_session_purge_metas(conn, &seeds.session_ids)?;

    let mut proj_cache = CanonicalProjectCache::new();
    let events = collect_deleted_events(conn, &seeds, &mut proj_cache)?;
    let sessions_with_text = count_sessions_with_text(conn, &events.surviving_sessions)?;

    let mut impacts = EventMemoryImpactAccum::default();

    if !seeds.event_ids.is_empty() {
        plan_event_memory_impacts(conn, &events, &mut proj_cache, &mut seeds, &mut impacts)?;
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
        surviving_sessions: events.surviving_sessions,
        sessions_with_text,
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

/// The given events and all others that are the same message as a session read it differently:
/// whoever deletes a message means what was said, not one way to read it. Reading stops when there
/// are more than `enough`.
pub(crate) fn with_other_readings(
    conn: &Connection,
    event_ids: &BTreeSet<String>,
    enough: usize,
) -> Result<BTreeSet<String>, StoreError> {
    let mut stmt = conn.prepare_cached(OTHER_READINGS_SQL)?;
    let mut readings = BTreeSet::new();
    for event_id in event_ids {
        if readings.contains(event_id) {
            continue;
        }
        for reading in stmt.query_map([event_id], |r| r.get(0))? {
            readings.insert(reading?);
            if readings.len() > enough {
                return Ok(readings);
            }
        }
    }
    Ok(readings)
}

pub(crate) const OTHER_READINGS_SQL: &str = "
SELECT reading.id
FROM events e
JOIN events reading ON reading.provider = e.provider AND reading.dedupe_key = e.dedupe_key
WHERE e.id = ?1
";

pub(crate) const SESSIONS_OF_EVENT_SQL: &str = "
SELECT session_id FROM session_events WHERE event_id = ?1 ORDER BY session_id
";

pub(crate) const SESSION_HAS_TEXT_SQL: &str = "
SELECT s.title IS NOT NULL
    OR s.vendor_meta <> '{}'
    OR EXISTS (
        SELECT 1 FROM ingest_issues i
        WHERE i.native_session_id = s.native_session_id
          AND i.native_session_id IS NOT NULL
          AND EXISTS (
              SELECT 1 FROM sources src
              WHERE src.id = i.source_id
                AND src.provider = s.provider
          )
    )
FROM sessions s
WHERE s.id = ?1
";

fn collect_deleted_events(
    conn: &Connection,
    seeds: &PurgeSeedSets,
    proj_cache: &mut CanonicalProjectCache,
) -> Result<DeletedEvents, StoreError> {
    let mut events = DeletedEvents::default();
    let mut origins_of_sessions: HashMap<Vec<String>, Rc<Origins>> = HashMap::new();
    let mut linked = conn.prepare_cached(SESSIONS_OF_EVENT_SQL)?;
    let mut details = conn.prepare_cached(
        "SELECT provider, native_session_id, project_id FROM sessions WHERE id = ?1",
    )?;

    for event_id in &seeds.event_ids {
        let sessions: Vec<String> = linked
            .query_map([event_id], |r| r.get(0))?
            .collect::<Result<_, _>>()?;
        let origins = if let Some(known) = origins_of_sessions.get(&sessions) {
            Rc::clone(known)
        } else {
            let mut origins = Origins::new();
            for session_id in &sessions {
                let (session, project): (_, Option<String>) =
                    details.query_row([session_id], |r| {
                        let session = Origin::Session {
                            provider: r.get(0)?,
                            native_session_id: r.get(1)?,
                        };
                        Ok((session, r.get(2)?))
                    })?;
                origins.insert(events.origin_id(session));
                if let Some(project) = project {
                    let project = Origin::Project(proj_cache.resolve(conn, &project)?);
                    origins.insert(events.origin_id(project));
                }
                if !seeds.session_ids.contains(session_id) {
                    events.surviving_sessions.insert(session_id.clone());
                }
            }
            let origins = Rc::new(origins);
            origins_of_sessions.insert(sessions, Rc::clone(&origins));
            origins
        };
        events.origins_of.push((event_id.clone(), origins));
    }
    Ok(events)
}

fn count_sessions_with_text(
    conn: &Connection,
    session_ids: &BTreeSet<String>,
) -> Result<usize, StoreError> {
    let mut stmt = conn.prepare_cached(SESSION_HAS_TEXT_SQL)?;
    let mut count = 0;
    for session_id in session_ids {
        let has_text: bool = stmt.query_row([session_id], |r| r.get(0))?;
        count += usize::from(has_text);
    }
    Ok(count)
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
    /// Position in [`MemoryFields::memories`].
    memory: usize,
    kind: FieldKind,
}

/// Whether a text says enough to tell that it was copied into a longer one.
fn is_telling_part(text: &str) -> bool {
    let weight: usize = text.chars().map(|c| 2 - usize::from(c.is_ascii())).sum();
    weight >= MIN_PARTIAL_MATCH_WEIGHT
}

#[derive(Default)]
struct EventMemoryImpactAccum {
    evidence_to_purge: BTreeSet<(String, i64, String)>,
    verbatim_memories_to_revoke: BTreeSet<String>,
}

fn plan_event_memory_impacts(
    conn: &Connection,
    events: &DeletedEvents,
    proj_cache: &mut CanonicalProjectCache,
    seeds: &mut PurgeSeedSets,
    impacts: &mut EventMemoryImpactAccum,
) -> Result<(), StoreError> {
    // Clue 1: evidence rows bound directly to any deleted event (`ix_evidence_event`).
    let bound_evidence_by_mem =
        collect_bound_evidence_by_memory(conn, &seeds.event_ids, &seeds.memories_to_delete)?;

    // Clue 2: origin-compatible candidate memories NOT already in `memories_to_delete`.
    let mut candidate_mem_ids =
        collect_origin_candidate_memories(conn, events, &seeds.memories_to_delete)?;
    for mid in bound_evidence_by_mem.keys() {
        candidate_mem_ids.insert(mid.clone());
    }

    let mut copies = find_text_copies(conn, events, &candidate_mem_ids, proj_cache)?;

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
    events: &DeletedEvents,
    already_deleting: &BTreeMap<String, DeletedMemoryReason>,
) -> Result<BTreeSet<String>, StoreError> {
    let mut candidates: BTreeSet<String> = BTreeSet::new();
    let mut by_project = conn.prepare_cached("SELECT id FROM memories WHERE project_id = ?1")?;
    let mut by_origin_project = conn.prepare_cached(
        "SELECT DISTINCT memory_id FROM memory_versions WHERE origin_project_id = ?1",
    )?;
    let mut by_session = conn.prepare_cached(
        "SELECT DISTINCT memory_id
         FROM memory_versions
         WHERE provider = ?1 AND native_session_id = ?2",
    )?;
    let mut add_all = |rows: Rows<'_>| -> Result<(), StoreError> {
        for id in rows.mapped(|r| r.get::<_, String>(0)) {
            candidates.insert(id?);
        }
        Ok(())
    };
    for origin in events.origin_ids.keys() {
        match origin {
            Origin::Session {
                provider,
                native_session_id,
            } => add_all(by_session.query([provider, native_session_id])?)?,
            // A memory may still name any of the projects that were merged into this one.
            Origin::Project(project) => {
                for member in collect_project_merge_group(conn, project)? {
                    add_all(by_project.query([&member])?)?;
                    add_all(by_origin_project.query([&member])?)?;
                }
            }
        }
    }
    candidates.retain(|id| !already_deleting.contains_key(id));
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

struct CandidateMemory {
    id: String,
    /// Of its origins, those that a deleted event has too.
    origins: Origins,
}

/// The distinct texts in the fields of all candidate memories, and which fields those are.
#[derive(Default)]
struct MemoryFields {
    memories: Vec<CandidateMemory>,
    texts: Vec<String>,
    /// By text, in the order of `memories`.
    owners: Vec<Vec<FieldOwner>>,
    known: HashMap<String, usize>,
}

impl MemoryFields {
    /// Add a field of the memory that is added next.
    fn add(&mut self, raw: &str, kind: FieldKind) {
        let text = normalize_quote(raw);
        if text.chars().count() < MIN_TEXT_MATCH_CHARS {
            return;
        }
        let owner = FieldOwner {
            memory: self.memories.len(),
            kind,
        };
        let known = self.known.get(&text).copied();
        if let Some(owners) = known.and_then(|known| self.owners.get_mut(known)) {
            owners.push(owner);
            return;
        }
        self.known.insert(text.clone(), self.texts.len());
        self.texts.push(text);
        self.owners.push(vec![owner]);
    }

    /// The memories that share an origin with a deleted event that one of their fields overlaps.
    fn copies(&self, overlaps: &[Overlaps], deleted: &DeletedTexts) -> TextCopies {
        let mut copies = TextCopies::default();
        for (owners, overlaps) in self.owners.iter().zip(overlaps) {
            if overlaps.copied.is_empty() && overlaps.mentioned.is_empty() {
                continue;
            }
            let by_memory: Vec<(&CandidateMemory, &[FieldOwner])> = owners
                .chunk_by(|a, b| a.memory == b.memory)
                .filter_map(|owners| Some((self.memories.get(owners.first()?.memory)?, owners)))
                .collect();
            let wanted: Cow<'_, Origins> = match by_memory.as_slice() {
                [(memory, _)] => Cow::Borrowed(&memory.origins),
                several => {
                    let origins = several.iter().flat_map(|(memory, _)| &memory.origins);
                    Cow::Owned(origins.copied().collect())
                }
            };
            let holding_it = deleted.origins_among(&overlaps.copied, &wanted);
            let mentioning_it = deleted.origins_among(&overlaps.mentioned, &wanted);
            for (memory, owners) in by_memory {
                let is_copied = !memory.origins.is_disjoint(&holding_it);
                let is_mentioned = !memory.origins.is_disjoint(&mentioning_it);
                for owner in owners {
                    let is_ref = matches!(owner.kind, FieldKind::Ref);
                    if is_copied || (is_mentioned && !is_ref) {
                        copies.add(memory, &owner.kind);
                    }
                }
            }
        }
        copies
    }
}

impl TextCopies {
    fn add(&mut self, memory: &CandidateMemory, kind: &FieldKind) {
        self.memories.insert(memory.id.clone());
        if let FieldKind::Quote { version_id, ord } = kind {
            self.quotes
                .entry(memory.id.clone())
                .or_default()
                .insert((version_id.clone(), *ord));
        }
    }
}

/// The deleted texts, by number, that overlap one field. Which of them matter depends on their
/// origins, which are only known in the end, as more events may repeat a text.
#[derive(Clone, Default)]
struct Overlaps {
    /// The field equals the text or contains all of it.
    copied: Vec<usize>,
    /// The field is only a part of the text.
    mentioned: Vec<usize>,
}

/// The distinct texts of the deleted events and where each came from, without the texts.
#[derive(Default)]
struct DeletedTexts {
    numbers: HashMap<[u8; 32], usize>,
    origins: Vec<Rc<Origins>>,
}

impl DeletedTexts {
    /// Returns the number of the text if it is new.
    fn add(&mut self, text: &str, origins: &Rc<Origins>) -> Option<usize> {
        let next = self.origins.len();
        match self.numbers.entry(sha256(text.as_bytes())) {
            Entry::Vacant(number) => {
                number.insert(next);
                self.origins.push(Rc::clone(origins));
                Some(next)
            }
            Entry::Occupied(number) => {
                let known = self.origins.get_mut(*number.get())?;
                if !Rc::ptr_eq(known, origins) {
                    Rc::make_mut(known).extend(origins.iter());
                }
                None
            }
        }
    }

    /// The `wanted` origins that any of the texts has.
    fn origins_among(&self, texts: &[usize], wanted: &Origins) -> Origins {
        let origins = texts.iter().filter_map(|text| self.origins.get(*text));
        origins
            .flat_map(|origins| wanted.intersection(origins).copied())
            .collect()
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

fn load_memory_fields(
    conn: &Connection,
    candidate_mem_ids: &BTreeSet<String>,
    events: &DeletedEvents,
    proj_cache: &mut CanonicalProjectCache,
) -> Result<MemoryFields, StoreError> {
    let mut fields = MemoryFields::default();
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
        let mut origins = Origins::new();
        let mut projects: Vec<String> = Vec::new();
        projects.extend(
            mem_proj_stmt
                .query_row(params![mid], |r| r.get::<_, Option<String>>(0))
                .optional()?
                .flatten(),
        );

        for ver in load_candidate_version_rows(conn, mid)? {
            projects.extend(ver.origin_project_id);
            if let (Some(provider), Some(native_session_id)) = (ver.provider, ver.native_session_id)
            {
                origins.extend(events.origin_ids.get(&Origin::Session {
                    provider,
                    native_session_id,
                }));
            }
            for raw in [&ver.title, &ver.body, &ver.reason] {
                fields.add(raw, FieldKind::Text);
            }
            for value in refs_stmt.query_map(params![ver.id], |r| r.get::<_, String>(0))? {
                fields.add(&value?, FieldKind::Ref);
            }
            for row in ev_stmt.query_map(params![ver.id], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
            })? {
                let (ord, quote) = row?;
                let version_id = ver.id.clone();
                fields.add(&quote, FieldKind::Quote { version_id, ord });
            }
        }
        for reason in rev_stmt.query_map(params![mid], |r| r.get::<_, String>(0))? {
            fields.add(&reason?, FieldKind::Text);
        }

        for project in projects {
            let project = Origin::Project(proj_cache.resolve(conn, &project)?);
            origins.extend(events.origin_ids.get(&project));
        }
        fields.memories.push(CandidateMemory {
            id: mid.clone(),
            origins,
        });
    }
    Ok(fields)
}

/// Find memories holding a copy of a deleted event's text, in both directions, with multi-pattern
/// matching instead of pairwise comparison and without keeping all deleted texts in memory (§3.10).
fn find_text_copies(
    conn: &Connection,
    events: &DeletedEvents,
    candidate_mem_ids: &BTreeSet<String>,
    proj_cache: &mut CanonicalProjectCache,
) -> Result<TextCopies, StoreError> {
    let fields = load_memory_fields(conn, candidate_mem_ids, events, proj_cache)?;
    let Some(longest_field) = fields.texts.iter().map(String::len).max() else {
        return Ok(TextCopies::default());
    };
    let automaton = AhoCorasick::new(&fields.texts).map_err(|_| StoreError::CorruptData {
        context: "purge.aho_corasick_fields",
    })?;

    let mut text_stmt = conn.prepare_cached("SELECT text FROM events WHERE id = ?1")?;
    let mut deleted = DeletedTexts::default();
    let mut overlaps = vec![Overlaps::default(); fields.texts.len()];
    let mut batch = EventTextBatch::default();

    for (event_id, origins) in &events.origins_of {
        let raw: String = text_stmt.query_row([event_id], |r| r.get(0))?;
        let text = normalize_quote(&raw);
        drop(raw);
        if text.chars().count() < MIN_TEXT_MATCH_CHARS {
            continue;
        }
        let Some(number) = deleted.add(&text, origins) else {
            continue;
        };

        let hits: HashSet<usize> = automaton
            .find_overlapping_iter(&text)
            .map(|hit| hit.pattern().as_usize())
            .collect();
        for hit in hits {
            let (Some(field), Some(overlaps)) = (fields.texts.get(hit), overlaps.get_mut(hit))
            else {
                continue;
            };
            if field.len() == text.len() {
                overlaps.copied.push(number);
            } else if is_telling_part(field) {
                overlaps.mentioned.push(number);
            }
        }

        // Only a longer field can contain more than the text.
        if text.len() < longest_field && is_telling_part(&text) {
            batch.push(number, text);
            if batch.is_full() {
                std::mem::take(&mut batch).find_in(&fields.texts, &mut overlaps)?;
            }
        }
    }
    batch.find_in(&fields.texts, &mut overlaps)?;
    Ok(fields.copies(&overlaps, &deleted))
}

/// Deleted texts to look for in all memory fields at once.
#[derive(Default)]
struct EventTextBatch {
    texts: Vec<String>,
    numbers: Vec<usize>,
    bytes: usize,
}

impl EventTextBatch {
    fn push(&mut self, number: usize, text: String) {
        self.bytes += text.len();
        self.texts.push(text);
        self.numbers.push(number);
    }

    fn is_full(&self) -> bool {
        self.texts.len() >= PURGE_EVENT_BATCH_MAX_TEXTS || self.bytes >= PURGE_EVENT_BATCH_MAX_BYTES
    }

    fn find_in(self, fields: &[String], overlaps: &mut [Overlaps]) -> Result<(), StoreError> {
        if self.texts.is_empty() {
            return Ok(());
        }
        let automaton = AhoCorasick::new(&self.texts).map_err(|_| StoreError::CorruptData {
            context: "purge.aho_corasick_events",
        })?;
        for (field, overlaps) in fields.iter().zip(overlaps) {
            let hits: BTreeSet<usize> = automaton
                .find_overlapping_iter(field)
                .map(|hit| hit.pattern().as_usize())
                .collect();
            for hit in hits {
                // An equal text was found when the fields were looked for in it.
                let is_longer = |text: &String| field.len() > text.len();
                if self.texts.get(hit).is_some_and(is_longer) {
                    overlaps.copied.extend(self.numbers.get(hit));
                }
            }
        }
        Ok(())
    }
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

/// Refuse a WAL that takes the store back to before a hard delete that the main file already has.
///
/// The number of tombstones never goes down, and a checkpoint copies only what the WAL holds. So
/// the main file can have more of them only if the WAL has lost its last commits since (§3.11).
/// The tombstones and their count go back together, which [`check_purged_content`] cannot see.
pub(crate) fn check_wal_keeps_purges(
    with_wal: &Connection,
    store_path: &Path,
) -> Result<(), StoreError> {
    const COUNT_SQL: &str = "SELECT value FROM meta WHERE key = 'tombstone_count'";
    // The main file alone may be halfway through a checkpoint; then it may not be readable.
    let Some(in_main) = open_immutable(store_path).ok().and_then(|main| {
        main.query_row(COUNT_SQL, [], |row| row.get::<_, i64>(0))
            .ok()
    }) else {
        return Ok(());
    };
    let recovered: i64 = with_wal
        .query_row(COUNT_SQL, [], |row| row.get(0))
        .map_err(map_sqlite_err)?;
    if in_main > recovered {
        return Err(StoreError::StoreCorrupt {
            reason: "tombstone_count",
        });
    }
    Ok(())
}

/// Covering-index scan yielding each distinct `(provider, dedupe_key)` once (SQLite chooses
/// `ix_events_key`, a covering index on `(provider, dedupe_key)`).
pub(crate) const CHECK_PURGED_EVENT_KEYS_SQL: &str =
    "SELECT provider, dedupe_key FROM events GROUP BY provider, dedupe_key";

/// Verify in a single read snapshot that `meta.tombstone_count` matches `SELECT count(*) FROM
/// tombstones`, and that no surviving session, event key, or memory ID has a corresponding
/// tombstone (§3.11).
///
/// Catches mixed old/new pages left when a PASSIVE checkpoint wrote hard-delete pages back to
/// `store.db` while an un-truncated WAL later lost its final commit frame, so SQLite overlaid
/// earlier WAL pages on top of newer main-database pages without failing `integrity_check`.
pub(crate) fn check_purged_content(conn: &Connection) -> Result<(), StoreError> {
    let _snap = ReadSnapshotGuard::begin(conn).map_err(map_store_sqlite_err)?;

    let recorded: Option<rusqlite::types::Value> = conn
        .prepare_cached("SELECT value FROM meta WHERE key = 'tombstone_count'")
        .map_err(map_sqlite_err)?
        .query_row([], |r| r.get(0))
        .optional()
        .map_err(map_sqlite_err)?;
    let recorded = match recorded {
        Some(rusqlite::types::Value::Integer(n)) if n >= 0 => n,
        _ => {
            return Err(StoreError::StoreCorrupt {
                reason: "tombstone_count",
            });
        }
    };

    let actual: i64 = conn
        .prepare_cached("SELECT count(*) FROM tombstones")
        .map_err(map_sqlite_err)?
        .query_row([], |r| r.get(0))
        .map_err(map_sqlite_err)?;
    if actual != recorded {
        return Err(StoreError::StoreCorrupt {
            reason: "tombstone_count",
        });
    }
    if actual == 0 {
        return Ok(());
    }

    let hmac_key = load_tombstone_hmac_key(conn).map_err(map_store_sqlite_err)?;

    if has_tombstones_for_target(conn, "session")? {
        let mut stmt = conn
            .prepare_cached("SELECT provider, native_session_id FROM sessions")
            .map_err(map_sqlite_err)?;
        let mut rows = stmt.query([]).map_err(map_sqlite_err)?;
        while let Some(row) = rows.next().map_err(map_sqlite_err)? {
            let provider = row_text(row, 0, "sessions.provider")?;
            let native_session_id = row_text(row, 1, "sessions.native_session_id")?;
            if is_session_tombstoned(conn, &hmac_key, provider, native_session_id)
                .map_err(map_store_sqlite_err)?
            {
                return Err(StoreError::StoreCorrupt {
                    reason: "purged_content",
                });
            }
        }
    }

    if has_tombstones_for_target(conn, "event")? {
        let mut stmt = conn
            .prepare_cached(CHECK_PURGED_EVENT_KEYS_SQL)
            .map_err(map_sqlite_err)?;
        let mut rows = stmt.query([]).map_err(map_sqlite_err)?;
        while let Some(row) = rows.next().map_err(map_sqlite_err)? {
            let provider = row_text(row, 0, "events.provider")?;
            let dedupe_key = row_text(row, 1, "events.dedupe_key")?;
            if is_event_tombstoned(conn, &hmac_key, provider, dedupe_key)
                .map_err(map_store_sqlite_err)?
            {
                return Err(StoreError::StoreCorrupt {
                    reason: "purged_content",
                });
            }
        }
    }

    if has_tombstones_for_target(conn, "memory")? {
        let mut stmt = conn
            .prepare_cached("SELECT id FROM memories")
            .map_err(map_sqlite_err)?;
        let mut rows = stmt.query([]).map_err(map_sqlite_err)?;
        while let Some(row) = rows.next().map_err(map_sqlite_err)? {
            let memory_id = row_text(row, 0, "memories.id")?;
            let mac = tombstone_memory_id_hmac(&hmac_key, memory_id);
            if has_memory_tombstone(conn, &mac).map_err(map_store_sqlite_err)? {
                return Err(StoreError::StoreCorrupt {
                    reason: "purged_content",
                });
            }
        }
    }

    Ok(())
}

fn has_tombstones_for_target(conn: &Connection, target: &str) -> Result<bool, StoreError> {
    conn.prepare_cached("SELECT EXISTS (SELECT 1 FROM tombstones WHERE target = ?1)")
        .map_err(map_sqlite_err)?
        .query_row([target], |r| r.get(0))
        .map_err(map_sqlite_err)
}

fn row_text<'a>(
    row: &'a rusqlite::Row<'_>,
    idx: usize,
    context: &'static str,
) -> Result<&'a str, StoreError> {
    row.get_ref(idx)
        .map_err(map_sqlite_err)?
        .as_str()
        .map_err(|_| StoreError::CorruptData { context })
}

fn map_store_sqlite_err(err: StoreError) -> StoreError {
    match err {
        StoreError::Sqlite(sqlite_err) => map_sqlite_err(sqlite_err),
        other => other,
    }
}
