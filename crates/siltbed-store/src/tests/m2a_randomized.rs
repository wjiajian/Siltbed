//! M2A-15: Multi-seed combined M1 + M2a randomized state-machine test.
//!
//! Directly reuses M1's `tests/randomized.rs` oracle and invariant verifiers across ALL
//! projects after every step, adds dynamic `PRAGMA table_info` purged-text scanning across
//! every table and every text column (excluding ONLY memories listed as retained by
//! `plan_purge`), and exercises every L1/L2/verify/purge/rescan path without modifying or
//! clearing inputs to hide bugs.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::Write as _;
use std::time::Instant;

use rusqlite::OptionalExtension;
use rusqlite::types::ValueRef;
use serde_json::json;
use siltbed_core::ids::{EventId, MemoryId, ProjectId, VersionId};
use siltbed_core::ingest::{IngestIssue, SourceCursor, derive_session_id};
use siltbed_core::model::{AuthorKind, Lifecycle, RefKind, Scope};
use siltbed_core::trust::WriteActor;

use super::m2a_ingest::{full_snapshot, make_cursor, make_event, make_session, unwrap_resolved};
use super::randomized::{
    EventOracle, EventOracleEntry, MemorySnap, StepCheckCtx, StepKind, XorShift64,
    drain_pending_reviews_via_public_api, load_all_evidence_snaps, load_all_memories,
    max_review_seq, verify_step_invariants_for_projects, verify_superseded_by_acyclic,
};
use super::{base_project_req, total_changes};
use crate::{
    ApproveOutcome, ArchiveRequest, DeletedMemoryReason, DismissOutcome, IngestBatch,
    IngestOutcome, MemoryRefInput, PendingReviewFilter, PinOutcome, ProjectIdentity, PurgeOutcome,
    PurgePlanOutcome, PurgeTarget, RememberOutcome, RememberRequest, RestoreOutcome,
    RetainedMemoryReason, RevokeOutcome, SupersedeDecision, TruthStore, UnpinOutcome,
};

#[derive(Debug, Default)]
pub(super) struct M2aCounters {
    pub(super) total_steps: usize,
    pub(super) ingest_new: usize,
    pub(super) replay_same_source: usize,
    pub(super) version_upgrade: usize,
    pub(super) late_author: usize,
    pub(super) fork_event: usize,
    pub(super) classify_project: usize,
    pub(super) verify_version: usize,
    pub(super) verify_events: usize,
    pub(super) verify_sweep: usize,
    pub(super) auto_promotions: usize,
    pub(super) evidence_invalidation_revokes: usize,
    pub(super) stale_reapprovals: usize,
    pub(super) remember_create: usize,
    pub(super) remember_update: usize,
    pub(super) remember_supersede: usize,
    pub(super) protected_supersede_applied: usize,
    pub(super) protected_supersede_declined: usize,
    pub(super) rejected_purged: usize,
    pub(super) human_approve: usize,
    pub(super) human_dismiss: usize,
    pub(super) human_revoke: usize,
    pub(super) human_pin: usize,
    pub(super) human_unpin: usize,
    pub(super) human_archive: usize,
    pub(super) human_restore: usize,
    pub(super) agent_archive: usize,
    pub(super) purge_memory: usize,
    pub(super) purge_event: usize,
    pub(super) purge_session: usize,
    pub(super) purge_project: usize,
    pub(super) rescan_old_source_after_purge: usize,
    pub(super) rescan_new_source_after_purge: usize,
    pub(super) pending_items_drained: usize,
}

#[derive(Clone)]
struct LiveEventMeta {
    event_id: String,
    dedupe_key: String,
    native_session_id: String,
    locator: String,
    token: String,
    sentence: String,
    project_id: Option<String>,
    parser_version: i64,
    author_kind: AuthorKind,
    occurred_at: i64,
}

#[derive(Clone)]
struct StoredBatchRecord {
    batch: IngestBatch,
    session_id: String,
}

#[derive(Clone)]
struct RetainedAllowEntry {
    /// Allowed memory IDs -> their retained reason from `plan_purge`.
    allowed_memories: HashMap<String, RetainedMemoryReason>,
}

pub(super) struct World {
    projects: Vec<(String, String)>, // (project_id, cwd)
    purgeable_projects: Vec<String>,
    unassigned_cwds: Vec<(String, String)>, // (cwd, native_session_id)
    source_cursors: HashMap<String, SourceCursor>,
    live_events: Vec<LiveEventMeta>,
    stored_batches: Vec<StoredBatchRecord>,
    purged_batches: Vec<StoredBatchRecord>,
    created_remember_reqs: HashMap<String, RememberRequest>,
    purged_remember_reqs: Vec<RememberRequest>,
    /// Purged event/memory tokens -> retained memory IDs allowed to still mention them.
    purged_tokens: HashMap<String, RetainedAllowEntry>,
    /// Memory ID -> the `MEMTOK_...` sentinel of each of its versions.
    memory_tokens: HashMap<String, Vec<String>>,
    recently_affected_events: Vec<String>,
    oracle: EventOracle,
    next_seq: usize,
    next_source_seq: usize,
}

impl World {
    pub(super) fn new(store: &mut TruthStore) -> Self {
        let mut world = Self {
            projects: Vec::new(),
            purgeable_projects: Vec::new(),
            unassigned_cwds: Vec::new(),
            source_cursors: HashMap::new(),
            live_events: Vec::new(),
            stored_batches: Vec::new(),
            purged_batches: Vec::new(),
            created_remember_reqs: HashMap::new(),
            purged_remember_reqs: Vec::new(),
            purged_tokens: HashMap::new(),
            memory_tokens: HashMap::new(),
            recently_affected_events: Vec::new(),
            oracle: EventOracle::default(),
            next_seq: 1,
            next_source_seq: 1,
        };
        for idx in 0..3usize {
            let cwd = format!("/workspace/core-{idx}");
            let pid = unwrap_resolved(
                store
                    .ensure_project(
                        &ProjectIdentity {
                            name: Some(format!("CoreProj{idx}")),
                            cwd: Some(cwd.clone()),
                            ..ProjectIdentity::default()
                        },
                        1_000 + i64::try_from(idx).unwrap(),
                    )
                    .unwrap(),
            )
            .project_id
            .as_str()
            .to_string();
            world.projects.push((pid, cwd));
        }
        world
    }

    fn all_project_ids(&self) -> Vec<String> {
        let mut ids: Vec<String> = self.projects.iter().map(|(p, _)| p.clone()).collect();
        for p in &self.purgeable_projects {
            if !ids.contains(p) {
                ids.push(p.clone());
            }
        }
        ids
    }

    fn next_id(&mut self) -> usize {
        let id = self.next_seq;
        self.next_seq += 1;
        id
    }

    fn record_purged_token(&mut self, token: String, retained: &[(String, RetainedMemoryReason)]) {
        let entry = self
            .purged_tokens
            .entry(token)
            .or_insert_with(|| RetainedAllowEntry {
                allowed_memories: HashMap::new(),
            });
        for (mid, reason) in retained {
            entry.allowed_memories.insert(mid.clone(), *reason);
        }
    }

    fn drop_deleted_memories_from_retained(&mut self, deleted_mids: &[String]) {
        for mid in deleted_mids {
            for entry in self.purged_tokens.values_mut() {
                entry.allowed_memories.remove(mid);
            }
            for tok in self.memory_tokens.remove(mid).unwrap_or_default() {
                self.record_purged_token(tok, &[]);
            }
            if let Some(req) = self.created_remember_reqs.remove(mid) {
                self.purged_remember_reqs.push(req);
            }
        }
    }
}

struct EntitySnaps {
    events: BTreeMap<String, String>,
    memories: BTreeMap<String, String>,
    max_change_seq: i64,
}

fn snapshot_entities(store: &TruthStore) -> EntitySnaps {
    let conn = store.connection();
    // Whole rows, so that a change to any column has to be logged.
    let events = rows_by_entity(
        conn,
        &[
            "SELECT id, * FROM events",
            "SELECT se.event_id, se.*, s.project_id
             FROM session_events se JOIN sessions s ON s.id = se.session_id
             ORDER BY se.session_id",
        ],
    );
    let memories = rows_by_entity(
        conn,
        &[
            "SELECT id, * FROM memories",
            "SELECT memory_id, * FROM memory_versions ORDER BY id",
            "SELECT v.memory_id, e.*
             FROM memory_evidence e JOIN memory_versions v ON v.id = e.version_id
             ORDER BY e.version_id, e.ord",
            "SELECT memory_id, max(seq) FROM memory_reviews GROUP BY memory_id",
        ],
    );
    let max_change_seq: i64 = conn
        .query_row("SELECT COALESCE(MAX(seq), 0) FROM change_log", [], |r| {
            r.get(0)
        })
        .unwrap();

    EntitySnaps {
        events,
        memories,
        max_change_seq,
    }
}

/// Everything the queries return, by the entity named in their first column.
fn rows_by_entity(conn: &rusqlite::Connection, queries: &[&str]) -> BTreeMap<String, String> {
    let mut out: BTreeMap<String, String> = BTreeMap::new();
    for sql in queries {
        let mut stmt = conn.prepare(sql).unwrap();
        let columns = stmt.column_count();
        let mut rows = stmt.query([]).unwrap();
        while let Some(row) = rows.next().unwrap() {
            let known = out.entry(row.get(0).unwrap()).or_default();
            for column in 1..columns {
                write!(known, "{:?}|", row.get_ref(column).unwrap()).unwrap();
            }
        }
    }
    out
}

fn assert_change_log_and_no_orphans(
    store: &TruthStore,
    before: &EntitySnaps,
    after: &EntitySnaps,
    step: usize,
) {
    let conn = store.connection();
    let orphans: i64 = conn
        .query_row(
            "SELECT count(*) FROM events e
             WHERE NOT EXISTS (SELECT 1 FROM session_events se WHERE se.event_id = e.id)",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        orphans, 0,
        "step {step}: found orphan event without session_events link"
    );

    let mut logged: HashSet<(String, String, String)> = HashSet::new();
    {
        let mut stmt = conn
            .prepare("SELECT entity, entity_id, op FROM change_log WHERE seq > ?1")
            .unwrap();
        for row in stmt
            .query_map([before.max_change_seq], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                ))
            })
            .unwrap()
        {
            logged.insert(row.unwrap());
        }
    }

    for (eid, after_v) in &after.events {
        if before.events.get(eid) != Some(after_v) {
            assert!(
                logged.contains(&("event".into(), eid.clone(), "upsert".into())),
                "step {step}: changed event {eid} missing change_log upsert"
            );
        }
    }
    for eid in before.events.keys() {
        if !after.events.contains_key(eid) {
            assert!(
                logged.contains(&("event".into(), eid.clone(), "delete".into())),
                "step {step}: deleted event {eid} missing change_log delete"
            );
        }
    }
    for (mid, after_v) in &after.memories {
        if before.memories.get(mid) != Some(after_v) {
            assert!(
                logged.contains(&("memory".into(), mid.clone(), "upsert".into())),
                "step {step}: changed memory {mid} missing change_log upsert"
            );
        }
    }
    for mid in before.memories.keys() {
        if !after.memories.contains_key(mid) {
            assert!(
                logged.contains(&("memory".into(), mid.clone(), "delete".into())),
                "step {step}: deleted memory {mid} missing change_log delete"
            );
        }
    }
}

fn scan_table_for_purged_tokens(
    conn: &rusqlite::Connection,
    table: &str,
    ver_to_mem: &HashMap<String, String>,
    world: &World,
    step: usize,
) {
    let cols: Vec<String> = {
        let mut stmt = conn
            .prepare(&format!("PRAGMA table_info(\"{table}\")"))
            .unwrap();
        stmt.query_map([], |r| r.get::<_, String>(1))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    };
    if cols.is_empty() {
        return;
    }
    let col_list = cols
        .iter()
        .map(|c| format!("\"{c}\""))
        .collect::<Vec<_>>()
        .join(", ");
    let owner_col_idx = match table {
        "memories" => cols.iter().position(|c| c == "id"),
        "memory_versions" | "memory_reviews" | "idempotency_keys" => {
            cols.iter().position(|c| c == "memory_id")
        }
        "memory_evidence" | "memory_refs" => cols.iter().position(|c| c == "version_id"),
        _ => None,
    };
    let is_version_owned = matches!(table, "memory_evidence" | "memory_refs");

    let mut stmt = conn
        .prepare(&format!("SELECT {col_list} FROM \"{table}\""))
        .unwrap();
    let mut rows = stmt.query([]).unwrap();
    while let Some(row) = rows.next().unwrap() {
        let owner_mid: Option<String> = owner_col_idx.and_then(|idx| {
            let raw = match row.get_ref(idx).unwrap() {
                ValueRef::Text(bytes) => std::str::from_utf8(bytes).ok()?.to_string(),
                _ => return None,
            };
            if is_version_owned {
                ver_to_mem.get(&raw).cloned()
            } else {
                Some(raw)
            }
        });

        for (col_idx, col_name) in cols.iter().enumerate() {
            let ValueRef::Text(bytes) = row.get_ref(col_idx).unwrap() else {
                continue;
            };
            let Ok(text) = std::str::from_utf8(bytes) else {
                continue;
            };
            if !text.contains("EVTOK_") && !text.contains("MEMTOK_") {
                continue;
            }
            for (tok, allow) in &world.purged_tokens {
                if !text.contains(tok.as_str()) {
                    continue;
                }
                let allowed_reason = owner_mid
                    .as_deref()
                    .and_then(|mid| allow.allowed_memories.get(mid).copied());
                let is_cleared_quote_col = table == "memory_evidence" && col_name == "quote";
                let permitted = match allowed_reason {
                    Some(RetainedMemoryReason::EvidenceBoundElsewhere) => true,
                    Some(RetainedMemoryReason::HumanConfirmedCopy) => !is_cleared_quote_col,
                    Some(RetainedMemoryReason::GlobalOriginProjectPurged) | None => false,
                };
                assert!(
                    permitted,
                    "step {step}: purged token {tok} leaked in {table}.{col_name} (owner_mid={owner_mid:?}, allowed={allowed_reason:?}): {text}"
                );
            }
        }
    }
}

/// Dynamic `PRAGMA table_info` purged-token sweep over EVERY table and EVERY text column in SQLite.
/// Excludes ONLY rows owned by a `memory_id` listed in `plan_purge`'s `retained_memories` for that token
/// (and NEVER excludes `memory_evidence.quote` of a `HumanConfirmedCopy` memory!).
fn assert_no_purged_tokens_in_any_table_column(store: &TruthStore, world: &World, step: usize) {
    if world.purged_tokens.is_empty() {
        return;
    }
    let conn = store.connection();
    let mut ver_to_mem: HashMap<String, String> = HashMap::new();
    {
        let mut stmt = conn
            .prepare("SELECT id, memory_id FROM memory_versions")
            .unwrap();
        for row in stmt
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
            .unwrap()
        {
            let (vid, mid) = row.unwrap();
            ver_to_mem.insert(vid, mid);
        }
    }

    let tables: Vec<String> = {
        let mut stmt = conn
            .prepare(
                "SELECT name FROM sqlite_master
                 WHERE type = 'table' AND name NOT LIKE 'sqlite_%'
                 ORDER BY name",
            )
            .unwrap();
        stmt.query_map([], |r| r.get::<_, String>(0))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    };

    for table in tables {
        scan_table_for_purged_tokens(conn, &table, &ver_to_mem, world, step);
    }
}

fn choose_ingest_project_and_cwd(
    store: &mut TruthStore,
    world: &mut World,
    rng: &mut XorShift64,
    id: usize,
    nsid: &str,
    now_ms: i64,
) -> (Option<String>, Option<String>) {
    match rng.next_usize(6) {
        0 => {
            let cwd = format!("/unassigned/ws-{id:05}");
            world.unassigned_cwds.push((cwd.clone(), nsid.to_string()));
            (None, Some(cwd))
        }
        1 if world.purgeable_projects.len() < 4 => {
            let cwd = format!("/workspace/temp-{id:05}");
            let pid = unwrap_resolved(
                store
                    .ensure_project(
                        &ProjectIdentity {
                            name: Some(format!("TempProj{id}")),
                            cwd: Some(cwd.clone()),
                            ..ProjectIdentity::default()
                        },
                        now_ms,
                    )
                    .unwrap(),
            )
            .project_id
            .as_str()
            .to_string();
            world.purgeable_projects.push(pid.clone());
            (Some(pid), Some(cwd))
        }
        _ => {
            let (pid, cwd) = &world.projects[rng.next_usize(world.projects.len())];
            (Some(pid.clone()), Some(cwd.clone()))
        }
    }
}

pub(super) fn step_ingest_new(
    store: &mut TruthStore,
    world: &mut World,
    rng: &mut XorShift64,
    counters: &mut M2aCounters,
    now_ms: i64,
) {
    let id = world.next_id();
    let tok = format!("EVTOK_{id:05}_Z");
    let sentence = format!("Always enforce rule {tok} in this workspace.");
    let nsid = format!("sess-{id:05}");
    let dk = format!("dk-{id:05}");
    let locator = format!("/logs/src-{:05}.jsonl", world.next_source_seq);
    world.next_source_seq += 1;

    let (project_id, cwd_opt) = choose_ingest_project_and_cwd(store, world, rng, id, &nsid, now_ms);

    let author_kind = if rng.next_usize(4) == 0 {
        AuthorKind::Unknown
    } else {
        AuthorKind::Human
    };

    let mut sess = make_session(&nsid);
    sess.project_id = project_id.as_deref().map(ProjectId::from_raw);
    sess.cwd = cwd_opt;
    sess.title = Some(sentence.clone());
    sess.vendor_meta = Some(json!({"topic": sentence}));

    let mut ev = make_event("claude_code", &nsid, &dk, 0, &sentence);
    ev.author_kind = author_kind;
    if author_kind == AuthorKind::Unknown {
        ev.author_basis = "sdk_unattributed".into();
    }
    ev.occurred_at = Some(now_ms - 500);

    let batch = IngestBatch {
        provider: "claude_code".into(),
        locator: locator.clone(),
        expected_cursor: None,
        next_cursor: make_cursor(10),
        fingerprint: Some(format!("{id:016x}")),
        parser_version: 1,
        author_rule_version: 1,
        file: None,
        reread: false,
        sessions: vec![sess],
        events: vec![ev],
        issues: vec![IngestIssue {
            native_session_id: nsid.clone(),
            position: format!("line:{id}"),
            reason: "minor_warn".into(),
            line_type: Some("meta_v1".into()),
            shape: Some("{k:str}".into()),
            byte_len: 16,
        }],
    };
    let IngestOutcome::Applied(rep) = store.ingest_batch(&batch, now_ms).unwrap() else {
        panic!("expected Applied on fresh ingest");
    };
    assert_eq!(rep.events_inserted, 1);
    assert_replay_writes_nothing(store, &batch, now_ms);

    let eid = super::event_id(store, &dk).as_str().to_string();
    let sid = derive_session_id("claude_code", &nsid).as_str().to_string();
    world.source_cursors.insert(locator.clone(), rep.cursor);
    world.oracle.events.insert(
        eid.clone(),
        EventOracleEntry {
            author_kind,
            is_pasted: false,
            text: sentence.clone(),
            quoted_spans: Vec::new(),
            session_id: nsid.clone(),
            sentence: sentence.clone(),
            expected_span: (0, sentence.chars().count()),
            is_eligible_sentence: true,
        },
    );
    if let Some(pid) = &project_id {
        world
            .oracle
            .session_projects
            .insert(nsid.clone(), pid.clone());
    }
    world.live_events.push(LiveEventMeta {
        event_id: eid,
        dedupe_key: dk,
        native_session_id: nsid,
        locator,
        token: tok,
        sentence,
        project_id,
        parser_version: 1,
        author_kind,
        occurred_at: now_ms - 500,
    });
    world.stored_batches.push(StoredBatchRecord {
        batch,
        session_id: sid,
    });
    counters.ingest_new += 1;
}

fn assert_replay_writes_nothing(store: &mut TruthStore, applied: &IngestBatch, now_ms: i64) {
    let mut replay = applied.clone();
    replay.expected_cursor = Some(applied.next_cursor.clone());
    let before = (full_snapshot(store), total_changes(store));
    assert!(matches!(
        store.ingest_batch(&replay, now_ms).unwrap(),
        IngestOutcome::Applied(rep) if rep.commit_seq.is_none()
    ));
    assert_eq!((full_snapshot(store), total_changes(store)), before);
}

pub(super) fn step_replay_existing(
    store: &mut TruthStore,
    world: &mut World,
    rng: &mut XorShift64,
    counters: &mut M2aCounters,
    now_ms: i64,
) {
    if world.stored_batches.is_empty() {
        return;
    }
    let rec = world.stored_batches[rng.next_usize(world.stored_batches.len())].clone();
    let Some(cur) = world.source_cursors.get(&rec.batch.locator).cloned() else {
        return;
    };
    // Replay the EXACT unmodified original batch (never stripping issues or titles!).
    let mut replay = rec.batch;
    replay.expected_cursor = Some(cur.clone());
    replay.next_cursor = cur;
    let IngestOutcome::Applied(rep) = store.ingest_batch(&replay, now_ms).unwrap() else {
        return;
    };
    assert_eq!(rep.events_inserted, 0);
    assert_eq!(rep.commit_seq, None);
    // The world may have moved on since the batch was first applied, so that replay could still
    // write (a title, say). Whatever it did, it must be done now.
    assert_replay_writes_nothing(store, &replay, now_ms);
    counters.replay_same_source += 1;
}

/// A session that reads a message anew gets another event for it, while forks may keep the old one.
fn follow_reread_event<'a>(
    store: &TruthStore,
    world: &'a mut World,
    idx: usize,
) -> &'a mut EventOracleEntry {
    let event = &mut world.live_events[idx];
    let new: String = store
        .connection()
        .query_row(
            "SELECT e.id
             FROM events e
             JOIN session_events se ON se.event_id = e.id
             JOIN sessions s ON s.id = se.session_id
             WHERE e.dedupe_key = ?1 AND s.native_session_id = ?2",
            [&event.dedupe_key, &event.native_session_id],
            |r| r.get(0),
        )
        .unwrap();
    let old = std::mem::replace(&mut event.event_id, new.clone());
    assert_ne!(old, new);
    let entry = world.oracle.events[&old].clone();
    if !event_exists(store, &old) {
        world.oracle.events.remove(&old);
    }
    world
        .oracle
        .events
        .entry(new)
        .insert_entry(entry)
        .into_mut()
}

fn apply_late_author_update(
    store: &mut TruthStore,
    world: &mut World,
    idx: usize,
    counters: &mut M2aCounters,
    now_ms: i64,
) {
    let ev_meta = world.live_events[idx].clone();
    let Some(cur) = world.source_cursors.get(&ev_meta.locator).cloned() else {
        return;
    };
    let next_cur = make_cursor(cur.byte_offset + 10);
    let mut ev = make_event(
        "claude_code",
        &ev_meta.native_session_id,
        &ev_meta.dedupe_key,
        0,
        &ev_meta.sentence,
    );
    ev.parser_version = ev_meta.parser_version;
    ev.author_kind = AuthorKind::Human;
    ev.author_basis = "t3_late_human".into();
    ev.occurred_at = Some(ev_meta.occurred_at);

    let batch = IngestBatch {
        provider: "claude_code".into(),
        locator: ev_meta.locator.clone(),
        expected_cursor: Some(cur),
        next_cursor: next_cur,
        fingerprint: None,
        parser_version: ev_meta.parser_version,
        author_rule_version: 1,
        file: None,
        reread: false,
        sessions: vec![make_session(&ev_meta.native_session_id)],
        events: vec![ev],
        issues: Vec::new(),
    };
    if let IngestOutcome::Applied(rep) = store.ingest_batch(&batch, now_ms).unwrap() {
        world.source_cursors.insert(ev_meta.locator, rep.cursor);
        if rep.events_updated == 1 {
            world.live_events[idx].author_kind = AuthorKind::Human;
            follow_reread_event(store, world, idx).author_kind = AuthorKind::Human;
            counters.late_author += 1;
        }
    }
}

pub(super) fn step_version_upgrade_or_late_author(
    store: &mut TruthStore,
    world: &mut World,
    rng: &mut XorShift64,
    counters: &mut M2aCounters,
    now_ms: i64,
) {
    // Balance late-author arrival and parser_version upgrades (don't starve version_upgrade).
    let unknown_idx = if rng.next_usize(2) == 0 {
        world
            .live_events
            .iter()
            .position(|e| e.author_kind == AuthorKind::Unknown)
    } else {
        None
    };
    if let Some(idx) = unknown_idx {
        apply_late_author_update(store, world, idx, counters, now_ms);
        return;
    }

    if world.live_events.is_empty() {
        return;
    }
    // Mostly reread an event that a memory leans on, and by preference one that promoted a memory
    // by itself: that is where losing the author has a consequence.
    let bound_idx = match rng.next_usize(4) {
        0 => None,
        1 => pick_event_with_evidence(store, world, rng, "1 = 1"),
        _ => pick_event_with_evidence(store, world, rng, "m.effective_basis = 'human_verbatim'"),
    };
    let idx = bound_idx.unwrap_or_else(|| rng.next_usize(world.live_events.len()));
    let ev_meta = world.live_events[idx].clone();
    let Some(cur) = world.source_cursors.get(&ev_meta.locator).cloned() else {
        return;
    };
    let next_pv = ev_meta.parser_version + 1;
    let next_cur = make_cursor(cur.byte_offset + 10);

    // Alternate between appending a note (keeps sentence valid) and reclassifying author as
    // `Harness` under a higher parser_version (keeps original event text intact while breaking
    // §3.9 human-author eligibility -> triggers `human_verbatim` revocation and `approved` stale!).
    let break_it = rng.next_usize(2) == 0;
    let new_author = if break_it {
        AuthorKind::Harness
    } else {
        ev_meta.author_kind
    };
    let new_text = if break_it {
        ev_meta.sentence.clone()
    } else {
        format!("{} Extra note v{next_pv}.", ev_meta.sentence)
    };
    let mut ev = make_event(
        "claude_code",
        &ev_meta.native_session_id,
        &ev_meta.dedupe_key,
        0,
        &new_text,
    );
    ev.parser_version = next_pv;
    ev.author_kind = new_author;
    if break_it {
        ev.author_basis = "parser_v2_harness".into();
    }
    ev.occurred_at = Some(now_ms - 500);

    let batch = IngestBatch {
        provider: "claude_code".into(),
        locator: ev_meta.locator.clone(),
        expected_cursor: Some(cur),
        next_cursor: next_cur,
        fingerprint: None,
        parser_version: next_pv,
        author_rule_version: 1,
        file: None,
        reread: false,
        sessions: vec![make_session(&ev_meta.native_session_id)],
        events: vec![ev],
        issues: Vec::new(),
    };
    if let IngestOutcome::Applied(rep) = store.ingest_batch(&batch, now_ms).unwrap() {
        world.source_cursors.insert(ev_meta.locator, rep.cursor);
        if rep.events_updated == 1 {
            world.live_events[idx].parser_version = next_pv;
            world.live_events[idx].author_kind = new_author;
            world.live_events[idx].occurred_at = now_ms - 500;
            let affected = rep.affected_event_ids.iter();
            world
                .recently_affected_events
                .extend(affected.map(|id| id.as_str().to_string()));
            let o = follow_reread_event(store, world, idx);
            o.text = new_text;
            o.author_kind = new_author;
            o.is_eligible_sentence = !break_it && new_author == AuthorKind::Human;
            o.expected_span = (0, ev_meta.sentence.chars().count());
            counters.version_upgrade += 1;
        }
    }
}

/// Any live event with matched evidence of a memory that satisfies `memory_condition`.
fn pick_event_with_evidence(
    store: &TruthStore,
    world: &World,
    rng: &mut XorShift64,
    memory_condition: &str,
) -> Option<usize> {
    let sql = format!(
        "SELECT 1 FROM memory_evidence e JOIN memories m ON m.effective_version_id = e.version_id
         WHERE e.event_id = ?1 AND e.source_state = 'matched' AND {memory_condition} LIMIT 1"
    );
    let mut has_evidence = store.connection().prepare(&sql).unwrap();
    let candidates: Vec<usize> = (0..world.live_events.len())
        .filter(|&i| {
            has_evidence
                .exists([&world.live_events[i].event_id])
                .unwrap()
        })
        .collect();
    (!candidates.is_empty()).then(|| candidates[rng.next_usize(candidates.len())])
}

pub(super) fn step_fork_event(
    store: &mut TruthStore,
    world: &mut World,
    rng: &mut XorShift64,
    counters: &mut M2aCounters,
    now_ms: i64,
) {
    if world.live_events.is_empty() {
        return;
    }
    let ev_meta = world.live_events[rng.next_usize(world.live_events.len())].clone();
    let Some(live_oracle) = world.oracle.events.get(&ev_meta.event_id).cloned() else {
        return;
    };
    let fork_id = world.next_id();
    let fork_nsid = format!("fork-{fork_id:05}");
    let locator = format!("/logs/fork-{fork_id:05}.jsonl");
    let mut sess = make_session(&fork_nsid);
    sess.parent_native_session_id = Some(ev_meta.native_session_id.clone());
    sess.project_id = ev_meta.project_id.as_deref().map(ProjectId::from_raw);
    let mut ev = make_event(
        "claude_code",
        &fork_nsid,
        &ev_meta.dedupe_key,
        0,
        &live_oracle.text,
    );
    // Vary reading metadata half the time so parent & child sometimes hold distinct event rows
    // for the same `(provider, dedupe_key)` while `inherited = 1` still holds (§3.13).
    if rng.next_usize(2) == 0 {
        ev.vendor_meta = serde_json::json!({"fork": fork_id});
    }
    ev.parser_version = ev_meta.parser_version;
    ev.author_kind = ev_meta.author_kind;
    ev.occurred_at = Some(ev_meta.occurred_at);

    // Exercise both parent-first and late-parent-link orders.
    let link_later = rng.next_usize(3) == 0;
    let parent_for_later = if link_later {
        sess.parent_native_session_id.take()
    } else {
        None
    };

    let batch = IngestBatch {
        provider: "claude_code".into(),
        locator: locator.clone(),
        expected_cursor: None,
        next_cursor: make_cursor(10),
        fingerprint: None,
        parser_version: ev_meta.parser_version,
        author_rule_version: 1,
        file: None,
        reread: false,
        sessions: vec![sess.clone()],
        events: vec![ev],
        issues: Vec::new(),
    };
    if let IngestOutcome::Applied(rep) = store.ingest_batch(&batch, now_ms).unwrap() {
        world
            .source_cursors
            .insert(locator.clone(), rep.cursor.clone());
        if rep.links_upserted > 0 {
            counters.fork_event += 1;
        }
        if let Some(parent_nsid) = parent_for_later {
            let mut link_sess = sess;
            link_sess.parent_native_session_id = Some(parent_nsid);
            let link_batch = IngestBatch {
                expected_cursor: Some(rep.cursor),
                next_cursor: make_cursor(20),
                sessions: vec![link_sess],
                events: Vec::new(),
                ..batch
            };
            if let IngestOutcome::Applied(link_rep) =
                store.ingest_batch(&link_batch, now_ms + 1).unwrap()
            {
                world.source_cursors.insert(locator, link_rep.cursor);
            }
        }
    }
}

pub(super) fn step_classify_unassigned(
    store: &mut TruthStore,
    world: &mut World,
    counters: &mut M2aCounters,
    now_ms: i64,
) {
    let Some((cwd, nsid)) = world.unassigned_cwds.pop() else {
        return;
    };
    let rep = unwrap_resolved(
        store
            .ensure_project(
                &ProjectIdentity {
                    name: Some(format!("Classified_{nsid}")),
                    cwd: Some(cwd.clone()),
                    ..ProjectIdentity::default()
                },
                now_ms,
            )
            .unwrap(),
    );
    let pid = rep.project_id.as_str().to_string();
    world.projects.push((pid.clone(), cwd));
    world
        .oracle
        .session_projects
        .insert(nsid.clone(), pid.clone());
    for ev in &mut world.live_events {
        if ev.native_session_id == nsid {
            ev.project_id = Some(pid.clone());
        }
    }
    if rep.backfilled_sessions > 0 {
        counters.classify_project += 1;
    }
}

pub(super) fn step_verify(
    store: &mut TruthStore,
    world: &mut World,
    rng: &mut XorShift64,
    mems: &[MemorySnap],
    counters: &mut M2aCounters,
    now_ms: i64,
) {
    let mode = if !world.recently_affected_events.is_empty() && rng.next_usize(2) == 0 {
        1
    } else {
        rng.next_usize(3)
    };
    let rep = match mode {
        0 if !mems.is_empty() => {
            let m = &mems[rng.next_usize(mems.len())];
            counters.verify_version += 1;
            store
                .verify_written_version(&VersionId::from_raw(m.head_version_id.clone()), now_ms)
                .unwrap()
                .unwrap_or_default()
        }
        1 if !world.recently_affected_events.is_empty() || !world.live_events.is_empty() => {
            world.recently_affected_events.clear();
            counters.verify_events += 1;
            store.verify_changed_events(now_ms).unwrap().report
        }
        _ => {
            counters.verify_sweep += 1;
            store
                .sweep_evidence(None, now_ms, 20)
                .unwrap()
                .unwrap_or_default()
        }
    };
    counters.auto_promotions += rep.promoted;
    counters.evidence_invalidation_revokes += rep.revoked;
}

fn build_remember_request(
    world: &World,
    rng: &mut XorShift64,
    live: &[&MemorySnap],
    do_update: bool,
    title: &str,
    mem_tok: &str,
) -> RememberRequest {
    let assigned_evs: Vec<&LiveEventMeta> = world
        .live_events
        .iter()
        .filter(|e| e.project_id.is_some())
        .collect();

    if do_update {
        let target = live[rng.next_usize(live.len())];
        let body = format!("Updated memory body {mem_tok}.");
        let mut r = base_project_req(
            target.project_id.as_deref().unwrap_or(&world.projects[0].0),
            title,
            &body,
        );
        r.scope = target.scope;
        r.project_id = target.project_id.as_deref().map(ProjectId::from_raw);
        r.origin_project_id = Some(ProjectId::from_raw(
            target
                .project_id
                .clone()
                .unwrap_or_else(|| world.projects[0].0.clone()),
        ));
        r.lifecycle = target.lifecycle;
        r.memory_id = Some(MemoryId::from_raw(target.id.clone()));
        r.expected_version = Some(VersionId::from_raw(target.head_version_id.clone()));
        r
    } else if !assigned_evs.is_empty() && rng.next_usize(3) < 2 {
        let ev = assigned_evs[rng.next_usize(assigned_evs.len())];
        let pid = ev.project_id.as_deref().unwrap();
        let is_verbatim_style = rng.next_usize(2) == 0;
        let body = if is_verbatim_style {
            ev.sentence.clone()
        } else {
            format!("Summary {mem_tok} referencing event.")
        };
        let mut r = base_project_req(pid, title, &body);
        r.native_session_id = Some(ev.native_session_id.clone());
        r.quote = Some(ev.sentence.clone());
        if rng.next_usize(6) == 0 {
            r.lifecycle = Lifecycle::Handoff;
        }
        if !is_verbatim_style && rng.next_usize(4) == 0 {
            r.refs.push(MemoryRefInput {
                kind: RefKind::Tag,
                value: mem_tok.to_string(),
            });
        }
        r
    } else {
        let pid = &world.projects[rng.next_usize(world.projects.len())].0;
        let mut r = base_project_req(pid, title, &format!("Standalone note {mem_tok}."));
        if rng.next_usize(3) == 0 {
            r.scope = Scope::Global;
            r.project_id = None;
            r.origin_project_id = Some(ProjectId::from_raw(pid.clone()));
        }
        r
    }
}

pub(super) fn step_remember(
    store: &mut TruthStore,
    world: &mut World,
    rng: &mut XorShift64,
    mems: &[MemorySnap],
    counters: &mut M2aCounters,
    step: usize,
    now_ms: i64,
) {
    // Periodically replay a purged memory request to exercise `RejectedPurged`.
    if !world.purged_remember_reqs.is_empty() && rng.next_usize(6) == 0 {
        let req = &world.purged_remember_reqs[rng.next_usize(world.purged_remember_reqs.len())];
        let out = store.remember(req, now_ms).unwrap();
        assert!(
            !matches!(out, RememberOutcome::Written { .. }),
            "step {step}: purged memory request must never be re-written: {out:?}"
        );
        if out == RememberOutcome::RejectedPurged {
            counters.rejected_purged += 1;
        }
        return;
    }

    let live: Vec<&MemorySnap> = mems
        .iter()
        .filter(|m| m.archived_at.is_none() && m.superseded_by.is_none())
        .collect();
    let do_update = !live.is_empty() && (live.len() >= 14 || rng.next_usize(3) == 0);
    let mem_tok = format!("MEMTOK_{:05}_Z", world.next_id());
    let title = format!("AGENT_TITLE_{step:05}_{mem_tok}");

    let mut req = build_remember_request(world, rng, &live, do_update, &title, &mem_tok);

    // Declare supersede on same-scope live target (including protected targets!).
    let sup_cands: Vec<&MemorySnap> = live
        .iter()
        .copied()
        .filter(|m| {
            m.scope == req.scope
                && m.project_id.as_deref() == req.project_id.as_ref().map(ProjectId::as_str)
                && req.memory_id.as_ref().map(MemoryId::as_str) != Some(m.id.as_str())
        })
        .collect();
    if !sup_cands.is_empty() && rng.next_usize(3) == 0 {
        let t = sup_cands[rng.next_usize(sup_cands.len())];
        req.supersedes_memory_id = Some(MemoryId::from_raw(t.id.clone()));
    }

    if let RememberOutcome::Written { state, .. } = store.remember(&req, now_ms).unwrap() {
        let mid_str = state.memory_id.as_str().to_string();
        world
            .memory_tokens
            .entry(mid_str.clone())
            .or_default()
            .push(mem_tok);
        if do_update {
            counters.remember_update += 1;
        } else {
            world.created_remember_reqs.insert(mid_str, req.clone());
            counters.remember_create += 1;
        }
        if req.supersedes_memory_id.is_some() {
            counters.remember_supersede += 1;
        }
    }
}

fn step_pending_review_action(
    store: &mut TruthStore,
    rng: &mut XorShift64,
    counters: &mut M2aCounters,
    now_ms: i64,
) -> Option<StepKind> {
    let pending = store
        .list_pending_reviews(&PendingReviewFilter::default())
        .unwrap();
    if pending.is_empty() || rng.next_usize(3) >= 2 {
        return None;
    }
    let item = pending
        .iter()
        .find(|p| p.effective_evidence_stale)
        .unwrap_or(&pending[rng.next_usize(pending.len())]);
    if item.effective_evidence_stale
        && let Some(eff) = &item.effective_detail
    {
        if matches!(
            store
                .approve(
                    &item.memory_id,
                    &eff.version_id,
                    &eff.content_hash,
                    None,
                    Some("recheck ok"),
                    now_ms,
                )
                .unwrap(),
            ApproveOutcome::Approved { .. }
        ) {
            counters.stale_reapprovals += 1;
            counters.human_approve += 1;
        }
        return Some(StepKind::HumanOther);
    }
    if !item.needs_approval {
        return None;
    }
    let decision = item.pending_supersede.as_ref().map(|sup| {
        if rng.next_usize(2) == 0 {
            SupersedeDecision::Apply {
                expected_target_effective_version: sup.effective_version_id.clone(),
            }
        } else {
            SupersedeDecision::Decline
        }
    });
    if rng.next_usize(4) == 0 {
        if matches!(
            store
                .dismiss(&item.memory_id, &item.head_version_id, Some("no"), now_ms)
                .unwrap(),
            DismissOutcome::Dismissed { .. }
        ) {
            counters.human_dismiss += 1;
        }
    } else if matches!(
        store
            .approve(
                &item.memory_id,
                &item.head_version_id,
                &item.head_content_hash,
                decision.as_ref(),
                Some("yes"),
                now_ms,
            )
            .unwrap(),
        ApproveOutcome::Approved { .. }
    ) {
        counters.human_approve += 1;
        match decision {
            Some(SupersedeDecision::Apply { .. }) => {
                counters.protected_supersede_applied += 1;
            }
            Some(SupersedeDecision::Decline) => {
                counters.protected_supersede_declined += 1;
            }
            None => {}
        }
    }
    Some(StepKind::HumanOther)
}

fn step_human_pin_or_unpin_fallback(
    store: &mut TruthStore,
    mems: &[MemorySnap],
    counters: &mut M2aCounters,
    now_ms: i64,
) -> StepKind {
    if let Some(pinned) = mems.iter().find(|x| x.pinned_at.is_some()) {
        if matches!(
            store
                .unpin(&MemoryId::from_raw(pinned.id.clone()), None, now_ms)
                .unwrap(),
            UnpinOutcome::Unpinned { .. }
        ) {
            counters.human_unpin += 1;
            return StepKind::HumanUnpin;
        }
    } else if let Some(eff) = mems
        .iter()
        .find(|x| x.effective_version_id.is_some() && x.pinned_at.is_none())
        && matches!(
            store
                .pin(&MemoryId::from_raw(eff.id.clone()), None, now_ms)
                .unwrap(),
            PinOutcome::Pinned { .. }
        )
    {
        counters.human_pin += 1;
    }
    StepKind::HumanOther
}

pub(super) fn step_human_or_agent_l2(
    store: &mut TruthStore,
    rng: &mut XorShift64,
    mems: &[MemorySnap],
    counters: &mut M2aCounters,
    now_ms: i64,
) -> StepKind {
    if mems.is_empty() {
        return StepKind::NonHuman;
    }
    if let Some(kind) = step_pending_review_action(store, rng, counters, now_ms) {
        return kind;
    }

    let m = &mems[rng.next_usize(mems.len())];
    let mid = MemoryId::from_raw(m.id.clone());
    match rng.next_usize(6) {
        0 => {
            if matches!(
                store.pin(&mid, Some("pin"), now_ms).unwrap(),
                PinOutcome::Pinned { .. }
            ) {
                counters.human_pin += 1;
            }
            StepKind::HumanOther
        }
        1 => {
            if matches!(
                store.unpin(&mid, Some("unpin"), now_ms).unwrap(),
                UnpinOutcome::Unpinned { .. }
            ) {
                counters.human_unpin += 1;
                return StepKind::HumanUnpin;
            }
            StepKind::HumanOther
        }
        2 => {
            if matches!(
                store.revoke(&mid, Some("rev"), now_ms).unwrap(),
                RevokeOutcome::Revoked { .. }
            ) {
                counters.human_revoke += 1;
            }
            StepKind::HumanOther
        }
        3 => {
            if m.archived_at.is_some() || m.superseded_by.is_some() {
                if matches!(
                    store.restore(&mid, Some("rest"), now_ms).unwrap(),
                    RestoreOutcome::Restored { .. }
                ) {
                    counters.human_restore += 1;
                }
            } else if matches!(
                store
                    .archive(
                        &ArchiveRequest {
                            memory_id: mid,
                            actor: WriteActor::Human,
                            expected_version: None,
                            reason: "human arch".into(),
                        },
                        now_ms,
                    )
                    .unwrap(),
                crate::ArchiveOutcome::Archived { .. }
            ) {
                counters.human_archive += 1;
            }
            StepKind::HumanOther
        }
        4 => {
            let res = store
                .archive(
                    &ArchiveRequest {
                        memory_id: mid,
                        actor: WriteActor::Agent,
                        expected_version: Some(VersionId::from_raw(m.head_version_id.clone())),
                        reason: "agent arch".into(),
                    },
                    now_ms,
                )
                .unwrap();
            if matches!(
                res,
                crate::ArchiveOutcome::Archived { .. }
                    | crate::ArchiveOutcome::ProposedArchive { .. }
            ) {
                counters.agent_archive += 1;
            }
            StepKind::NonHuman
        }
        _ => step_human_pin_or_unpin_fallback(store, mems, counters, now_ms),
    }
}

fn choose_purge_target(
    world: &World,
    rng: &mut XorShift64,
    mems: &[MemorySnap],
) -> Option<(usize, PurgeTarget)> {
    match rng.next_usize(4) {
        0 if !mems.is_empty() => {
            let m = &mems[rng.next_usize(mems.len())];
            Some((0, PurgeTarget::Memory(MemoryId::from_raw(m.id.clone()))))
        }
        1 if !world.live_events.is_empty() => {
            let ev = &world.live_events[rng.next_usize(world.live_events.len())];
            Some((
                1,
                PurgeTarget::Event(EventId::from_raw(ev.event_id.clone())),
            ))
        }
        2 if !world.live_events.is_empty() => {
            let ev = &world.live_events[rng.next_usize(world.live_events.len())];
            let sid = derive_session_id("claude_code", &ev.native_session_id);
            Some((2, PurgeTarget::Session(sid)))
        }
        _ if !world.purgeable_projects.is_empty() => {
            let pid =
                world.purgeable_projects[rng.next_usize(world.purgeable_projects.len())].clone();
            Some((3, PurgeTarget::Project(ProjectId::from_raw(pid))))
        }
        _ => None,
    }
}

fn event_exists(store: &TruthStore, event_id: &str) -> bool {
    store
        .connection()
        .query_row("SELECT 1 FROM events WHERE id = ?1", [event_id], |r| {
            r.get::<_, i64>(0)
        })
        .optional()
        .unwrap()
        .is_some()
}

fn message_exists(store: &TruthStore, dedupe_key: &str) -> bool {
    store
        .connection()
        .query_row(
            "SELECT EXISTS (SELECT 1 FROM events WHERE dedupe_key = ?1)",
            [dedupe_key],
            |r| r.get(0),
        )
        .unwrap()
}

/// All free text of one memory plus the event IDs its evidence points to.
fn memory_text_and_bindings(store: &TruthStore, memory_id: &str) -> String {
    store
        .connection()
        .query_row(
            "SELECT
                (SELECT group_concat(title || ' ' || body || ' ' || reason, ' ')
                 FROM memory_versions WHERE memory_id = ?1)
                || ' ' || COALESCE((SELECT group_concat(r.value, ' ')
                    FROM memory_refs r JOIN memory_versions v ON v.id = r.version_id
                    WHERE v.memory_id = ?1), '')
                || ' ' || COALESCE((SELECT group_concat(
                        COALESCE(e.quote, '') || ' ' || COALESCE(e.event_id, ''), ' ')
                    FROM memory_evidence e JOIN memory_versions v ON v.id = e.version_id
                    WHERE v.memory_id = ?1), '')
                || ' ' || COALESCE((SELECT group_concat(COALESCE(reason, ''), ' ')
                    FROM memory_reviews WHERE memory_id = ?1), '')",
            [memory_id],
            |r| r.get(0),
        )
        .unwrap()
}

fn sync_world_after_purge(
    store: &TruthStore,
    world: &mut World,
    retained_pairs: &[(String, RetainedMemoryReason)],
) {
    let mut still_live = Vec::new();
    for ev in std::mem::take(&mut world.live_events) {
        if message_exists(store, &ev.dedupe_key) {
            still_live.push(ev);
        } else {
            world.record_purged_token(ev.token, retained_pairs);
        }
    }
    world.live_events = still_live;
    let known = &mut world.oracle.events;
    known.retain(|event_id, _| event_exists(store, event_id));

    let mut remaining_batches = Vec::new();
    for rec in std::mem::take(&mut world.stored_batches) {
        let is_live = message_exists(store, &rec.batch.events[0].dedupe_key);
        let sess_exists: Option<i64> = store
            .connection()
            .query_row(
                "SELECT 1 FROM sessions WHERE id = ?1",
                [&rec.session_id],
                |r| r.get(0),
            )
            .optional()
            .unwrap();
        if is_live && sess_exists.is_some() {
            remaining_batches.push(rec);
        } else {
            world.purged_batches.push(rec);
        }
    }
    world.stored_batches = remaining_batches;
}

pub(super) fn step_purge_any(
    store: &mut TruthStore,
    world: &mut World,
    rng: &mut XorShift64,
    mems: &[MemorySnap],
    counters: &mut M2aCounters,
    now_ms: i64,
) -> HashSet<String> {
    let mut newly_deleted_mems = HashSet::new();
    let Some((kind, target)) = choose_purge_target(world, rng, mems) else {
        return newly_deleted_mems;
    };

    let PurgePlanOutcome::Planned(plan) = store.plan_purge(&target).unwrap() else {
        return newly_deleted_mems;
    };
    let events_before = super::dump_rows(store.connection(), "SELECT id FROM events");
    let events_before: Vec<String> = events_before
        .iter()
        .map(|id| id.trim_matches('"').to_string())
        .collect();
    let texts_before: HashMap<String, String> = plan
        .deleted_memories
        .iter()
        .map(|n| {
            let id = n.memory_id.as_str();
            (id.to_string(), memory_text_and_bindings(store, id))
        })
        .collect();
    let PurgeOutcome::Purged(rep) = store.purge(&target, now_ms).unwrap() else {
        panic!("purge returned NotFound after plan_purge returned Planned");
    };
    crate::purge::check_purged_content(store.connection()).unwrap();
    assert_eq!(rep.sessions_deleted, plan.sessions_to_delete);
    assert_eq!(rep.events_deleted, plan.events_to_delete);
    assert_eq!(rep.memories_deleted, plan.memories_to_delete);
    assert_eq!(rep.deleted_memories, plan.deleted_memories);
    assert_eq!(rep.retained_memories, plan.retained_memories);

    // Nothing unrelated is taken along: a memory deleted because of an event must have been bound
    // to a deleted event or carry its unique token.
    let gone: Vec<&String> = events_before
        .iter()
        .filter(|id| !event_exists(store, id))
        .collect();
    let gone_tokens: Vec<&String> = world
        .live_events
        .iter()
        .filter(|event| !message_exists(store, &event.dedupe_key))
        .map(|event| &event.token)
        .collect();
    for notice in &rep.deleted_memories {
        let text = &texts_before[notice.memory_id.as_str()];
        let related = match notice.reason {
            DeletedMemoryReason::EventEvidenceBound => gone.iter().any(|id| text.contains(*id)),
            DeletedMemoryReason::EventTextCopy => {
                gone_tokens.iter().any(|token| text.contains(*token))
            }
            DeletedMemoryReason::DirectTarget | DeletedMemoryReason::ProjectScope => true,
        };
        assert!(related, "{notice:?} is unrelated to the deleted events");
    }

    let retained_pairs: Vec<(String, RetainedMemoryReason)> = rep
        .retained_memories
        .iter()
        .map(|n| (n.memory_id.as_str().to_string(), n.reason))
        .collect();
    let deleted_mids: Vec<String> = rep
        .deleted_memories
        .iter()
        .map(|n| n.memory_id.as_str().to_string())
        .collect();
    for m in &deleted_mids {
        newly_deleted_mems.insert(m.clone());
    }
    world.drop_deleted_memories_from_retained(&deleted_mids);
    sync_world_after_purge(store, world, &retained_pairs);

    match kind {
        0 => counters.purge_memory += 1,
        1 => counters.purge_event += 1,
        2 => counters.purge_session += 1,
        _ => {
            if let PurgeTarget::Project(pid) = target {
                world.purgeable_projects.retain(|p| p != pid.as_str());
            }
            counters.purge_project += 1;
        }
    }
    newly_deleted_mems
}

pub(super) fn step_rescan_after_purge(
    store: &mut TruthStore,
    world: &mut World,
    rng: &mut XorShift64,
    counters: &mut M2aCounters,
    now_ms: i64,
) {
    if world.purged_batches.is_empty() {
        return;
    }
    let rec = world.purged_batches[rng.next_usize(world.purged_batches.len())].clone();
    let use_old_source = rng.next_usize(2) == 0;

    if use_old_source {
        let Some(cur) = world.source_cursors.get(&rec.batch.locator).cloned() else {
            return;
        };
        let next_cur = make_cursor(cur.byte_offset + 5);
        // Rescan the UNMODIFIED purged batch (with its original title, vendor_meta, events, issues!).
        let mut rescan = rec.batch;
        rescan.expected_cursor = Some(cur);
        rescan.next_cursor = next_cur;
        if let IngestOutcome::Applied(rep) = store.ingest_batch(&rescan, now_ms).unwrap() {
            assert_eq!(rep.events_inserted, 0);
            world.source_cursors.insert(rescan.locator, rep.cursor);
            counters.rescan_old_source_after_purge += 1;
        }
    } else {
        let new_loc = format!("/logs/rescan-{:05}.jsonl", world.next_source_seq);
        world.next_source_seq += 1;
        let mut rescan = rec.batch;
        rescan.locator = new_loc.clone();
        rescan.expected_cursor = None;
        rescan.next_cursor = make_cursor(10);
        if let IngestOutcome::Applied(rep) = store.ingest_batch(&rescan, now_ms).unwrap() {
            assert_eq!(rep.events_inserted, 0);
            world.source_cursors.insert(new_loc, rep.cursor);
            counters.rescan_new_source_after_purge += 1;
        }
    }
}

fn run_m2a_seed(seed: u64, steps: usize, counters: &mut M2aCounters) {
    let mut store = TruthStore::open_in_memory().unwrap();
    let mut world = World::new(&mut store);
    let mut rng = XorShift64(seed);

    // Bootstrap initial events so early steps have targets.
    for i in 0..8usize {
        step_ingest_new(
            &mut store,
            &mut world,
            &mut rng,
            counters,
            10_000 + i64::try_from(i).unwrap() * 10,
        );
    }

    for step in 0..steps {
        let now_ms = 20_000 + i64::try_from(step).unwrap() * 10;
        let before_mems = load_all_memories(&store);
        let before_ev = load_all_evidence_snaps(&store);
        let before_entities = snapshot_entities(&store);
        let prev_review_seq = max_review_seq(&store);
        let mut mem_list: Vec<MemorySnap> = before_mems.values().cloned().collect();
        mem_list.sort_by(|a, b| a.id.cmp(&b.id));

        let mut purged_this_step: HashSet<String> = HashSet::new();
        let step_kind = match rng.next_usize(18) {
            0 | 1 => {
                step_ingest_new(&mut store, &mut world, &mut rng, counters, now_ms);
                StepKind::NonHuman
            }
            2 => {
                step_replay_existing(&mut store, &mut world, &mut rng, counters, now_ms);
                StepKind::NonHuman
            }
            3 => {
                step_version_upgrade_or_late_author(
                    &mut store, &mut world, &mut rng, counters, now_ms,
                );
                StepKind::NonHuman
            }
            4 => {
                step_fork_event(&mut store, &mut world, &mut rng, counters, now_ms);
                StepKind::NonHuman
            }
            5 => {
                step_classify_unassigned(&mut store, &mut world, counters, now_ms);
                StepKind::NonHuman
            }
            6 | 7 => {
                step_verify(
                    &mut store, &mut world, &mut rng, &mem_list, counters, now_ms,
                );
                StepKind::NonHuman
            }
            8..=10 => {
                step_remember(
                    &mut store, &mut world, &mut rng, &mem_list, counters, step, now_ms,
                );
                StepKind::NonHuman
            }
            11..=14 => step_human_or_agent_l2(&mut store, &mut rng, &mem_list, counters, now_ms),
            15 | 16 => {
                purged_this_step = step_purge_any(
                    &mut store, &mut world, &mut rng, &mem_list, counters, now_ms,
                );
                StepKind::HumanPurge
            }
            _ => {
                step_rescan_after_purge(&mut store, &mut world, &mut rng, counters, now_ms);
                StepKind::NonHuman
            }
        };

        let after_ev = load_all_evidence_snaps(&store);
        world.oracle.sync_bindings_after_step(&before_ev, &after_ev);
        let after_mems = load_all_memories(&store);
        let after_entities = snapshot_entities(&store);

        // 1. M1 invariants across ALL projects in the world!
        let all_pids = world.all_project_ids();
        verify_step_invariants_for_projects(
            &store,
            &all_pids,
            &purged_this_step,
            &StepCheckCtx {
                before: &before_mems,
                after: &after_mems,
                oracle: &world.oracle,
                step_kind,
                prev_review_seq,
                now_ms,
                step,
            },
        );

        // 2. Dynamic PRAGMA table_info sweep across every table and every text column!
        assert_no_purged_tokens_in_any_table_column(&store, &world, step);

        // 3. No orphan events & complete change_log coverage!
        assert_change_log_and_no_orphans(&store, &before_entities, &after_entities, step);

        // 4. `inherited = 1` iff parent session also links the same `(provider, dedupe_key)` (§3.13).
        assert_inherited_invariant(&store, step);

        counters.total_steps += 1;
    }

    counters.pending_items_drained += drain_pending_reviews_via_public_api(&mut store, 80_000);
    let final_mems = load_all_memories(&store);
    verify_superseded_by_acyclic(&final_mems, steps);
}

fn assert_inherited_invariant(store: &TruthStore, step: usize) {
    let violations: i64 = store
        .connection()
        .query_row(
            "SELECT COUNT(*)
             FROM session_events se
             JOIN events e ON e.id = se.event_id
             JOIN sessions s ON s.id = se.session_id
             WHERE se.inherited <> (
                 CASE WHEN s.parent_session_id IS NOT NULL AND EXISTS (
                     SELECT 1
                     FROM session_events pse
                     JOIN events pe ON pe.id = pse.event_id
                     WHERE pse.session_id = s.parent_session_id
                       AND pe.provider = e.provider
                       AND pe.dedupe_key = e.dedupe_key
                 ) THEN 1 ELSE 0 END
             )",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        violations, 0,
        "step {step}: session_events.inherited invariant violated"
    );
}

#[test]
fn m2a_15_randomized_combined_m1_and_m2a_invariants() {
    let start = Instant::now();
    let seeds = [
        0x517B_ED20_2612_2301_u64,
        0xCAFE_BEEF_1234_5678_u64,
        0x9E37_79B9_7F4A_7C15_u64,
        0xD1B5_4A32_D192_ED03_u64,
        0x94D0_49BB_1331_11EB_u64,
        0xBF58_476D_1CE4_E5B9_u64,
        0x2545_F491_4F6C_DD1D_u64,
        0x5851_F42D_4C95_7F2D_u64,
    ];
    let mut counters = M2aCounters::default();
    for seed in seeds {
        run_m2a_seed(seed, 350, &mut counters);
    }
    let elapsed = start.elapsed();
    eprintln!("m2a_15 randomized stats ({elapsed:?}): {counters:?}");

    assert!(counters.total_steps >= 1_400);
    assert!(counters.ingest_new > 0, "{counters:?}");
    assert!(counters.replay_same_source > 0, "{counters:?}");
    assert!(counters.version_upgrade > 0, "{counters:?}");
    assert!(counters.late_author > 0, "{counters:?}");
    assert!(counters.fork_event > 0, "{counters:?}");
    assert!(counters.classify_project > 0, "{counters:?}");
    assert!(counters.verify_version > 0, "{counters:?}");
    assert!(counters.verify_events > 0, "{counters:?}");
    assert!(counters.verify_sweep > 0, "{counters:?}");
    assert!(counters.auto_promotions > 0, "{counters:?}");
    assert!(counters.evidence_invalidation_revokes > 0, "{counters:?}");
    assert!(counters.stale_reapprovals > 0, "{counters:?}");
    assert!(counters.remember_create > 0, "{counters:?}");
    assert!(counters.remember_update > 0, "{counters:?}");
    assert!(counters.remember_supersede > 0, "{counters:?}");
    assert!(counters.protected_supersede_applied > 0, "{counters:?}");
    assert!(counters.protected_supersede_declined > 0, "{counters:?}");
    assert!(counters.rejected_purged > 0, "{counters:?}");
    assert!(counters.human_approve > 0, "{counters:?}");
    assert!(counters.human_dismiss > 0, "{counters:?}");
    assert!(counters.human_revoke > 0, "{counters:?}");
    assert!(counters.human_pin > 0, "{counters:?}");
    assert!(counters.human_unpin > 0, "{counters:?}");
    assert!(counters.human_archive > 0, "{counters:?}");
    assert!(counters.human_restore > 0, "{counters:?}");
    assert!(counters.agent_archive > 0, "{counters:?}");
    assert!(counters.purge_memory > 0, "{counters:?}");
    assert!(counters.purge_event > 0, "{counters:?}");
    assert!(counters.purge_session > 0, "{counters:?}");
    assert!(counters.purge_project > 0, "{counters:?}");
    assert!(counters.rescan_old_source_after_purge > 0, "{counters:?}");
    assert!(counters.rescan_new_source_after_purge > 0, "{counters:?}");
    assert!(counters.pending_items_drained > 0, "{counters:?}");
}
