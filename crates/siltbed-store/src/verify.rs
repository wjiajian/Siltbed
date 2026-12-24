//! Automatic evidence verification driver (§3.9, §3.13).
//!
//! Exposes strictly three public entry points on [`TruthStore`]:
//! - [`TruthStore::verify_written_version`]: immediate check after writing a memory, deferred
//!   (returning `None` with zero writes) whenever `change_log` still holds unverified
//!   `event/upsert` entries so mid-round writes never lock in partial transcripts.
//! - [`TruthStore::verify_changed_events`]: end-of-round incremental driver advancing
//!   `meta.verified_seq` in segments of up to 200 distinct `event/upsert` entries (plus all
//!   `memory/upsert` entries in the same span), enumerating each segment's task list once in
//!   memory and processing up to 100 evidence rows per call.
//! - [`TruthStore::sweep_evidence`]: periodic sweep over `pending` evidence rows, deferred while
//!   unverified `event/upsert` entries exist, and the sole entry point that ages >= 24h `pending`
//!   rows to `unmatched`.
//!
//! All binding classification, §3.1 gate evaluation, and atomic `human_verbatim` revocation stay
//! in `memory.rs` (`verify_evidence_row_auto`, sharing the exact commit paths of
//! `recheck_evidence` and `apply_evidence_verification`), with one transaction per evidence row.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use rusqlite::types::Value;
use rusqlite::{Connection, OptionalExtension, Row, params};
use siltbed_core::ids::VersionId;
use siltbed_core::model::SourceState;

use crate::StoreError;
use crate::evidence::{
    BOUND_EVIDENCE_SQL, EVIDENCE_WINDOW_AFTER_MS, EVIDENCE_WINDOW_BEFORE_MS,
    MESSAGE_HUMAN_TIME_RANGE_SQL, RETRY_EVIDENCE_SQL, message_of_event,
};
use crate::memory::AutoVerifyRowOutcome;
use crate::truth::TruthStore;
use crate::types::{RecheckEvidenceOutcome, VerifyEvidenceOutcome};

const VERIFIED_SEQ_META_KEY: &str = "verified_seq";
const VERIFY_SEGMENT_MAX_EVENTS: usize = 200;
const VERIFY_PAGE_LIMIT: usize = 100;

/// Where a page of [`TruthStore::sweep_evidence`] ended; pass it back to continue paging.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct VerifyPosition {
    version_id: String,
    ord: i64,
}

/// Summary counters returned by verification entry points (§3.9).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VerifyBatchReport {
    pub processed: usize,
    pub promoted: usize,
    pub matched_not_promoted: usize,
    pub refreshed: usize,
    pub still_valid: usize,
    pub pending: usize,
    pub ambiguous: usize,
    pub unmatched: usize,
    pub stale: usize,
    pub revoked: usize,
    pub unchanged: usize,
    /// Set by [`TruthStore::sweep_evidence`] when more `pending` rows remain beyond this page.
    pub next: Option<VerifyPosition>,
}

/// Result of one page of [`TruthStore::verify_changed_events`] (§3.9).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VerifyProgress {
    /// `true` if more evidence rows in the current segment or later `change_log` rows remain.
    pub more: bool,
    pub report: VerifyBatchReport,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TaskTrigger {
    BoundEventChanged,
    CandidateSearch,
}

impl TaskTrigger {
    const fn merge(self, other: Self) -> Self {
        match (self, other) {
            (Self::BoundEventChanged, _) | (_, Self::BoundEventChanged) => Self::BoundEventChanged,
            (Self::CandidateSearch, Self::CandidateSearch) => Self::CandidateSearch,
        }
    }
}

struct VerificationTask {
    at: VerifyPosition,
    trigger: TaskTrigger,
}

/// In-memory task queue for the current `change_log` segment being drained by
/// [`TruthStore::verify_changed_events`], enumerated once per segment (§3.9).
pub(crate) struct PendingVerification {
    base_verified_seq: i64,
    segment_end_seq: i64,
    tasks: VecDeque<VerificationTask>,
}

/// SQL kept `pub(crate)` for `EXPLAIN QUERY PLAN` tests.
pub(crate) const HAS_UNVERIFIED_EVENT_CHANGES_SQL: &str = "
SELECT 1
FROM change_log
WHERE seq > ?1
  AND entity = 'event'
  AND op = 'upsert'
LIMIT 1
";

const HAS_MORE_CHANGE_LOG_SQL: &str = "
SELECT 1
FROM change_log
WHERE seq > ?1
LIMIT 1
";

/// SQL kept `pub(crate)` for `EXPLAIN QUERY PLAN` tests.
pub(crate) const MEMORY_UPSERT_EVIDENCE_SQL: &str = "
SELECT e.version_id, e.ord
FROM memories m
CROSS JOIN memory_versions mv ON mv.memory_id = m.id
CROSS JOIN memory_evidence e ON e.version_id = mv.id
WHERE m.id = ?1
  AND m.archived_at IS NULL
  AND m.superseded_by IS NULL
  AND NOT (m.head_version_id = mv.id AND m.head_state = 'dismissed')
  AND e.source_state IN ('pending', 'unmatched', 'stale')
";

/// SQL kept `pub(crate)` for §4 M2a `EXPLAIN QUERY PLAN` tests.
pub(crate) const SWEEP_PENDING_SQL: &str = "
SELECT e.version_id, e.ord
FROM memory_evidence e
JOIN memory_versions mv ON mv.id = e.version_id
JOIN memories m ON m.id = mv.memory_id
WHERE e.source_state = 'pending'
  AND (e.version_id, e.ord) > (?1, ?2)
  AND m.archived_at IS NULL
  AND m.superseded_by IS NULL
  AND NOT (m.head_version_id = mv.id AND m.head_state = 'dismissed')
ORDER BY e.version_id ASC, e.ord ASC
LIMIT ?3
";

impl TruthStore {
    /// Immediately verify all non-purged evidence rows of a newly written memory version (§3.9).
    ///
    /// Returns `Ok(None)` with zero writes whenever `change_log` contains any `event/upsert`
    /// beyond `meta.verified_seq`, deferring verification to end-of-round
    /// [`TruthStore::verify_changed_events`]. Because `TruthStore` is owned exclusively by the
    /// single writer thread (`&mut self`), no event write can interleave between this check and
    /// the subsequent per-row transactions. Never ages `pending` rows to `unmatched`.
    pub fn verify_written_version(
        &mut self,
        version_id: &VersionId,
        now_ms: i64,
    ) -> Result<Option<VerifyBatchReport>, StoreError> {
        if has_unverified_event_changes(self.connection())? {
            return Ok(None);
        }

        let positions: Vec<VerifyPosition> = {
            let mut stmt = self.connection().prepare_cached(
                "SELECT version_id, ord
                 FROM memory_evidence
                 WHERE version_id = ?1 AND source_state <> 'purged'
                 ORDER BY ord ASC",
            )?;
            let rows = stmt.query_map(params![version_id.as_str()], position_from_row)?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row?);
            }
            out
        };

        let mut report = VerifyBatchReport::default();
        for at in positions {
            self.run_single_task(&at, false, false, now_ms, &mut report)?;
        }
        Ok(Some(report))
    }

    /// Incrementally verify evidence affected by `change_log` entries after `meta.verified_seq`
    /// (§3.9, §3.13). Call repeatedly at the end of a collection round until `more == false`.
    ///
    /// Each segment covers up to 200 distinct `event/upsert` IDs plus all `memory/upsert` IDs
    /// encountered in the same `seq` span. The segment's task list is enumerated once in
    /// `(version_id, ord)` order and stored in memory; each call processes at most 100 rows and
    /// advances `meta.verified_seq` only after the entire segment completes. Zero writes occur
    /// when no `change_log` rows follow `meta.verified_seq`. Never ages `pending` to `unmatched`.
    pub fn verify_changed_events(&mut self, now_ms: i64) -> Result<VerifyProgress, StoreError> {
        let verified_seq = read_verified_seq(self.connection())?;
        if self
            .pending_verify
            .as_ref()
            .is_some_and(|pending| pending.base_verified_seq != verified_seq)
        {
            self.pending_verify = None;
        }

        let mut pending = if let Some(pending) = self.pending_verify.take() {
            pending
        } else {
            let Some(segment) = read_next_change_segment(self.connection(), verified_seq)? else {
                return Ok(VerifyProgress::default());
            };
            let tasks =
                collect_segment_tasks(self.connection(), &segment.event_ids, &segment.memory_ids)?;
            PendingVerification {
                base_verified_seq: verified_seq,
                segment_end_seq: segment.end_seq,
                tasks,
            }
        };

        let mut report = VerifyBatchReport::default();
        for _ in 0..VERIFY_PAGE_LIMIT {
            let Some(task) = pending.tasks.pop_front() else {
                break;
            };
            let search_on_invalidation = task.trigger == TaskTrigger::BoundEventChanged;
            self.run_single_task(&task.at, search_on_invalidation, false, now_ms, &mut report)?;
        }

        if pending.tasks.is_empty() {
            advance_verified_seq(self, pending.segment_end_seq)?;
            let more = has_more_change_log(self.connection(), pending.segment_end_seq)?;
            Ok(VerifyProgress { more, report })
        } else {
            self.pending_verify = Some(pending);
            Ok(VerifyProgress { more: true, report })
        }
    }

    /// Periodic sweep of eligible `pending` evidence rows (§3.9), paging after `after` for up to
    /// `limit` rows (at least 1).
    ///
    /// Returns `Ok(None)` with zero writes whenever unverified `event/upsert` entries exist in
    /// `change_log` beyond `meta.verified_seq` (safe without an outer lock because `TruthStore`
    /// is exclusively owned by the single writer thread). This is the only entry point that
    /// transitions `pending` evidence aged >= 24h with zero candidates to `unmatched`.
    pub fn sweep_evidence(
        &mut self,
        after: Option<&VerifyPosition>,
        now_ms: i64,
        limit: usize,
    ) -> Result<Option<VerifyBatchReport>, StoreError> {
        if has_unverified_event_changes(self.connection())? {
            return Ok(None);
        }

        let page_limit = limit.max(1);
        let (after_vid, after_ord) =
            after.map_or(("", -1), |pos| (pos.version_id.as_str(), pos.ord));
        let fetch_limit = i64::try_from(page_limit.saturating_add(1)).unwrap_or(i64::MAX);

        let mut positions: Vec<VerifyPosition> = {
            let mut stmt = self.connection().prepare_cached(SWEEP_PENDING_SQL)?;
            let rows = stmt.query_map(
                params![after_vid, after_ord, fetch_limit],
                position_from_row,
            )?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row?);
            }
            out
        };

        let has_more = positions.len() > page_limit;
        if has_more {
            positions.truncate(page_limit);
        }
        let next = if has_more {
            positions.last().cloned()
        } else {
            None
        };

        let mut report = VerifyBatchReport {
            next,
            ..VerifyBatchReport::default()
        };
        for at in positions {
            self.run_single_task(&at, false, true, now_ms, &mut report)?;
        }
        Ok(Some(report))
    }

    /// Test-only helper running the exact segment enumeration and verification over every current
    /// event and memory without modifying `meta.verified_seq`, to assert the zero-write fixed-point
    /// invariant (§3.9, §4 M2a).
    #[cfg(test)]
    pub(crate) fn verify_all_events_and_memories(
        &mut self,
        now_ms: i64,
    ) -> Result<VerifyBatchReport, StoreError> {
        let event_ids: Vec<String> = {
            let mut stmt = self
                .connection()
                .prepare("SELECT id FROM events ORDER BY id")?;
            let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row?);
            }
            out
        };
        let memory_ids: Vec<String> = {
            let mut stmt = self
                .connection()
                .prepare("SELECT id FROM memories ORDER BY id")?;
            let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row?);
            }
            out
        };
        let tasks = collect_segment_tasks(self.connection(), &event_ids, &memory_ids)?;
        let mut report = VerifyBatchReport::default();
        for task in tasks {
            let search_on_invalidation = task.trigger == TaskTrigger::BoundEventChanged;
            self.run_single_task(&task.at, search_on_invalidation, false, now_ms, &mut report)?;
        }
        Ok(report)
    }

    fn run_single_task(
        &mut self,
        at: &VerifyPosition,
        search_on_invalidation: bool,
        allow_age_out: bool,
        now_ms: i64,
        report: &mut VerifyBatchReport,
    ) -> Result<(), StoreError> {
        let outcome = self.verify_evidence_row_auto(
            &at.version_id,
            at.ord,
            search_on_invalidation,
            allow_age_out,
            now_ms,
        )?;
        match outcome {
            AutoVerifyRowOutcome::Skipped => {}
            AutoVerifyRowOutcome::Recheck(res) => {
                report.processed += 1;
                record_recheck_outcome(&res, report);
            }
            AutoVerifyRowOutcome::Verify(res) => {
                report.processed += 1;
                record_verify_outcome(&res, report);
            }
            AutoVerifyRowOutcome::Pending => {
                report.processed += 1;
                report.pending += 1;
            }
            AutoVerifyRowOutcome::Unchanged => {
                report.processed += 1;
                report.unchanged += 1;
            }
        }
        Ok(())
    }
}

/// Read `meta.verified_seq`, falling back to `0` if missing or malformed (non-integer, negative,
/// or greater than `MAX(change_log.seq)`), because re-verifying from 0 is an idempotent no-op.
fn read_verified_seq(conn: &Connection) -> Result<i64, StoreError> {
    let raw: Option<Value> = conn
        .prepare_cached("SELECT value FROM meta WHERE key = ?1")?
        .query_row(params![VERIFIED_SEQ_META_KEY], |r| r.get(0))
        .optional()?;
    let Some(Value::Integer(seq)) = raw else {
        return Ok(0);
    };
    if seq <= 0 {
        return Ok(0);
    }
    let max_seq: i64 = conn
        .prepare_cached("SELECT COALESCE(MAX(seq), 0) FROM change_log")?
        .query_row([], |r| r.get(0))?;
    if seq > max_seq {
        return Ok(0);
    }
    Ok(seq)
}

fn has_unverified_event_changes(conn: &Connection) -> Result<bool, StoreError> {
    let verified_seq = read_verified_seq(conn)?;
    let found: Option<i64> = conn
        .prepare_cached(HAS_UNVERIFIED_EVENT_CHANGES_SQL)?
        .query_row(params![verified_seq], |r| r.get(0))
        .optional()?;
    Ok(found.is_some())
}

fn has_more_change_log(conn: &Connection, after_seq: i64) -> Result<bool, StoreError> {
    let found: Option<i64> = conn
        .prepare_cached(HAS_MORE_CHANGE_LOG_SQL)?
        .query_row(params![after_seq], |r| r.get(0))
        .optional()?;
    Ok(found.is_some())
}

fn advance_verified_seq(store: &mut TruthStore, seq: i64) -> Result<(), StoreError> {
    let tx = store.write_tx()?;
    tx.execute(
        "INSERT OR REPLACE INTO meta(key, value) VALUES (?1, ?2)",
        params![VERIFIED_SEQ_META_KEY, seq],
    )?;
    tx.commit()?;
    Ok(())
}

struct ChangeSegment {
    end_seq: i64,
    event_ids: Vec<String>,
    memory_ids: Vec<String>,
}

fn read_next_change_segment(
    conn: &Connection,
    after_seq: i64,
) -> Result<Option<ChangeSegment>, StoreError> {
    let mut stmt = conn.prepare_cached(
        "SELECT seq, entity, entity_id, op
         FROM change_log
         WHERE seq > ?1
         ORDER BY seq ASC",
    )?;
    let mut rows = stmt.query(params![after_seq])?;

    let mut end_seq: Option<i64> = None;
    let mut event_ids: BTreeSet<String> = BTreeSet::new();
    let mut memory_ids: BTreeSet<String> = BTreeSet::new();

    while let Some(row) = rows.next()? {
        let seq: i64 = row.get(0)?;
        let entity: String = row.get(1)?;
        let entity_id: String = row.get(2)?;
        let op: String = row.get(3)?;

        if entity == "event" && op == "upsert" {
            if !event_ids.contains(&entity_id) && event_ids.len() >= VERIFY_SEGMENT_MAX_EVENTS {
                break;
            }
            event_ids.insert(entity_id);
        } else if entity == "memory" && op == "upsert" {
            memory_ids.insert(entity_id);
        }
        end_seq = Some(seq);
    }

    Ok(end_seq.map(|end_seq| ChangeSegment {
        end_seq,
        event_ids: event_ids.into_iter().collect(),
        memory_ids: memory_ids.into_iter().collect(),
    }))
}

/// Enumerate the complete deduplicated task list for one `change_log` segment in `(version_id, ord)`
/// order, visiting each message and each memory once (§3.9).
fn collect_segment_tasks(
    conn: &Connection,
    event_ids: &[String],
    memory_ids: &[String],
) -> Result<VecDeque<VerificationTask>, StoreError> {
    let mut tasks: BTreeMap<VerifyPosition, TaskTrigger> = BTreeMap::new();
    let mut add = |at: VerifyPosition, trigger: TaskTrigger| {
        tasks
            .entry(at)
            .and_modify(|known| *known = known.merge(trigger))
            .or_insert(trigger);
    };

    let mut messages: BTreeSet<(String, String)> = BTreeSet::new();
    for event_id in event_ids {
        messages.extend(message_of_event(conn, event_id)?);
    }

    let mut bound_stmt = conn.prepare_cached(BOUND_EVIDENCE_SQL)?;
    let mut time_range_stmt = conn.prepare_cached(MESSAGE_HUMAN_TIME_RANGE_SQL)?;
    let mut retry_stmt = conn.prepare_cached(RETRY_EVIDENCE_SQL)?;

    for (provider, dedupe_key) in &messages {
        for at in bound_stmt.query_map(params![provider, dedupe_key], position_from_row)? {
            add(at?, TaskTrigger::BoundEventChanged);
        }

        let (min_occ, max_occ): (Option<i64>, Option<i64>) = time_range_stmt
            .query_row(params![provider, dedupe_key], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })?;
        if let (Some(min_occ), Some(max_occ)) = (min_occ, max_occ) {
            let min_recorded = min_occ.saturating_sub(EVIDENCE_WINDOW_AFTER_MS);
            let max_recorded = max_occ.saturating_add(EVIDENCE_WINDOW_BEFORE_MS);
            for at in retry_stmt.query_map(
                params![
                    provider,
                    dedupe_key,
                    min_recorded,
                    max_recorded,
                    EVIDENCE_WINDOW_BEFORE_MS,
                    EVIDENCE_WINDOW_AFTER_MS,
                ],
                position_from_row,
            )? {
                add(at?, TaskTrigger::CandidateSearch);
            }
        }
    }

    if !memory_ids.is_empty() {
        let mut mem_stmt = conn.prepare_cached(MEMORY_UPSERT_EVIDENCE_SQL)?;
        for memory_id in memory_ids {
            for at in mem_stmt.query_map(params![memory_id], position_from_row)? {
                add(at?, TaskTrigger::CandidateSearch);
            }
        }
    }

    Ok(tasks
        .into_iter()
        .map(|(at, trigger)| VerificationTask { at, trigger })
        .collect())
}

fn position_from_row(row: &Row<'_>) -> rusqlite::Result<VerifyPosition> {
    Ok(VerifyPosition {
        version_id: row.get(0)?,
        ord: row.get(1)?,
    })
}

fn record_recheck_outcome(outcome: &RecheckEvidenceOutcome, report: &mut VerifyBatchReport) {
    match outcome {
        RecheckEvidenceOutcome::StillValid { .. } => report.still_valid += 1,
        RecheckEvidenceOutcome::RefreshedValid { .. } => report.refreshed += 1,
        RecheckEvidenceOutcome::Promoted { .. } => report.promoted += 1,
        RecheckEvidenceOutcome::RevokedVerbatim { .. } => {
            report.stale += 1;
            report.revoked += 1;
        }
        RecheckEvidenceOutcome::MarkedStaleNeedsReview { .. }
        | RecheckEvidenceOutcome::MarkedStale { .. } => {
            report.stale += 1;
        }
        RecheckEvidenceOutcome::NoChange { .. }
        | RecheckEvidenceOutcome::EvidencePurged
        | RecheckEvidenceOutcome::NotFound => {
            report.unchanged += 1;
        }
    }
}

fn record_verify_outcome(outcome: &VerifyEvidenceOutcome, report: &mut VerifyBatchReport) {
    match outcome {
        VerifyEvidenceOutcome::Promoted { .. } => report.promoted += 1,
        VerifyEvidenceOutcome::MatchedNotPromoted { .. }
        | VerifyEvidenceOutcome::MatchedNotProposedHead { .. } => {
            report.matched_not_promoted += 1;
        }
        VerifyEvidenceOutcome::AlreadyMatchedValid { .. } => report.still_valid += 1,
        VerifyEvidenceOutcome::RefreshedValid { .. } => report.refreshed += 1,
        VerifyEvidenceOutcome::RevokedOnReverify { .. } => {
            report.revoked += 1;
        }
        VerifyEvidenceOutcome::RecordedNonMatch { source_state, .. } => match source_state {
            SourceState::Ambiguous => report.ambiguous += 1,
            SourceState::Unmatched => report.unmatched += 1,
            SourceState::Stale => report.stale += 1,
            _ => report.unchanged += 1,
        },
        VerifyEvidenceOutcome::RevokedNonMatch { source_state, .. } => {
            report.revoked += 1;
            match source_state {
                SourceState::Ambiguous => report.ambiguous += 1,
                SourceState::Unmatched => report.unmatched += 1,
                SourceState::Stale => report.stale += 1,
                _ => {}
            }
        }
        VerifyEvidenceOutcome::RevokedSourceMismatch { .. } => {
            report.stale += 1;
            report.revoked += 1;
        }
        VerifyEvidenceOutcome::MarkedStaleNeedsReview { .. }
        | VerifyEvidenceOutcome::MarkedStale { .. } => {
            report.stale += 1;
        }
        VerifyEvidenceOutcome::Unchanged { .. }
        | VerifyEvidenceOutcome::SourceMismatch(_)
        | VerifyEvidenceOutcome::NotFound
        | VerifyEvidenceOutcome::EventNotFound
        | VerifyEvidenceOutcome::EvidencePurged => {
            report.unchanged += 1;
        }
    }
}
