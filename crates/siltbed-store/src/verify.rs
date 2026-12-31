//! Automatic evidence verification driver (§3.9, §3.13).
//!
//! Exposes strictly three public entry points on [`TruthStore`]:
//! - [`TruthStore::verify_written_version`]: immediate check after writing a memory, deferred
//!   (returning `None` with zero writes) whenever a collection round is in progress or
//!   `change_log` still holds unverified `event/upsert` entries so mid-round writes never lock
//!   in partial transcripts.
//! - [`TruthStore::verify_changed_events`]: end-of-round two-phase incremental driver fixing an
//!   upper bound `(upper_seq, upper_nonce)`, enumerating all affected evidence in pages of up to
//!   200 distinct `event/upsert` entries (plus `memory/upsert` entries along the way, capped),
//!   partitioning effective versions ahead of non-effective versions in `(version_id, ord)`
//!   order, processing up to 100 evidence rows per call, and advancing `meta.verified_seq` +
//!   `meta.verified_nonce` to the upper bound only once all tasks complete.
//! - [`TruthStore::sweep_evidence`]: periodic sweep over `pending` evidence rows, deferred while
//!   a round is in progress or unverified `event/upsert` entries exist, and the sole entry point
//!   that ages >= 24h `pending` rows to `unmatched`.
//!
//! All binding classification, §3.1 gate evaluation, and atomic `human_verbatim` revocation stay
//! in `memory.rs` (`verify_evidence_row_auto`), with one transaction per evidence row.

use std::collections::{BTreeMap, BTreeSet, HashSet, VecDeque};

use rusqlite::types::{Value, ValueRef};
use rusqlite::{Connection, OptionalExtension, Row, params};
use siltbed_core::hash::CanonicalHasher;
use siltbed_core::ids::VersionId;
use siltbed_core::model::SourceState;

use crate::StoreError;
use crate::evidence::{
    BOUND_EVIDENCE_SQL, EVIDENCE_WINDOW_AFTER_MS, EVIDENCE_WINDOW_BEFORE_MS,
    MESSAGE_HUMAN_TIME_RANGE_SQL, RETRY_EVIDENCE_SQL, RETRY_REFLECT_EVIDENCE_SQL, message_of_event,
};
use crate::memory::AutoVerifyRowOutcome;
use crate::truth::{CHANGE_LOG_NONCE_BYTES, TruthStore, read_change_log_nonce};

const VERIFIED_SEQ_META_KEY: &str = "verified_seq";
const VERIFIED_NONCE_META_KEY: &str = "verified_nonce";
const VERIFY_ENUM_MAX_EVENTS: usize = 200;
const VERIFY_ENUM_MAX_MEMORIES: usize = 200;
const VERIFY_ENUM_ROWS_PER_EVENT_FACTOR: usize = 10;
const VERIFY_PAGE_LIMIT: usize = 100;
const VERIFY_SEEN_MESSAGES_LIMIT: usize = 65_536;
const DOMAIN_VERIFY_SEEN_MESSAGE: &str = "siltbed:verify_seen_message:v1";

#[derive(Debug, Clone, Copy)]
pub(crate) struct VerifyLimits {
    enum_events: usize,
    enum_memories: usize,
    enum_rows: usize,
    process: usize,
}

impl Default for VerifyLimits {
    fn default() -> Self {
        Self::new(VERIFY_ENUM_MAX_EVENTS, VERIFY_PAGE_LIMIT)
    }
}

impl VerifyLimits {
    pub(crate) const fn new(enum_events: usize, process: usize) -> Self {
        let enum_events = if enum_events == 0 { 1 } else { enum_events };
        let process = if process == 0 { 1 } else { process };
        let enum_memories = if enum_events > VERIFY_ENUM_MAX_MEMORIES {
            enum_events
        } else {
            VERIFY_ENUM_MAX_MEMORIES
        };
        let enum_rows = enum_events.saturating_mul(VERIFY_ENUM_ROWS_PER_EVENT_FACTOR);
        Self {
            enum_events,
            enum_memories,
            enum_rows,
            process,
        }
    }
}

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

type VerifiedPosition = (i64, Option<[u8; CHANGE_LOG_NONCE_BYTES]>);

pub(crate) struct EnumeratingState {
    base_position: VerifiedPosition,
    upper_seq: i64,
    upper_nonce: [u8; CHANGE_LOG_NONCE_BYTES],
    cursor_seq: i64,
    seen_messages: HashSet<[u8; 32]>,
    tasks: BTreeMap<VerifyPosition, TaskTrigger>,
}

pub(crate) struct ProcessingState {
    base_position: VerifiedPosition,
    upper_seq: i64,
    upper_nonce: [u8; CHANGE_LOG_NONCE_BYTES],
    queue: VecDeque<VerificationTask>,
}

/// Two-phase in-memory state for [`TruthStore::verify_changed_events`]: first enumerate all
/// affected evidence up to the fixed upper bound, then process in deterministic order (§3.9).
pub(crate) enum PendingVerification {
    Enumerating(EnumeratingState),
    Processing(ProcessingState),
}

impl PendingVerification {
    fn base_position(&self) -> VerifiedPosition {
        match self {
            Self::Enumerating(s) => s.base_position,
            Self::Processing(s) => s.base_position,
        }
    }

    fn upper_seq(&self) -> i64 {
        match self {
            Self::Enumerating(s) => s.upper_seq,
            Self::Processing(s) => s.upper_seq,
        }
    }

    fn upper_nonce(&self) -> &[u8; CHANGE_LOG_NONCE_BYTES] {
        match self {
            Self::Enumerating(s) => &s.upper_nonce,
            Self::Processing(s) => &s.upper_nonce,
        }
    }
}

/// SQL kept `pub(crate)` for `EXPLAIN QUERY PLAN` tests.
pub(crate) const IS_VERSION_EFFECTIVE_SQL: &str = "
SELECT COALESCE(m.effective_version_id = mv.id, 0)
FROM memory_versions mv
JOIN memories m ON m.id = mv.memory_id
WHERE mv.id = ?1
";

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
    /// Single deferral check shared by [`Self::verify_written_version`] and
    /// [`Self::sweep_evidence`] (§3.9): defer whenever a collection round is in progress
    /// (including right after open, no-op batches, failed batches, or attribution passes) or
    /// any `event/upsert` remains unverified (e.g. from project backfill).
    fn is_deferring_immediate_verification(&self) -> Result<bool, StoreError> {
        if !self.is_round_verified {
            return Ok(true);
        }
        has_unverified_event_changes(self.connection())
    }

    /// Immediately verify all non-purged evidence rows of a newly written memory version (§3.9).
    ///
    /// Returns `Ok(None)` with zero writes whenever a collection round is in progress or
    /// `change_log` contains any `event/upsert` beyond the verified position, deferring
    /// verification to end-of-round [`TruthStore::verify_changed_events`]. Never ages `pending`
    /// rows to `unmatched`.
    pub fn verify_written_version(
        &mut self,
        version_id: &VersionId,
        now_ms: i64,
    ) -> Result<Option<VerifyBatchReport>, StoreError> {
        if self.is_deferring_immediate_verification()? {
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

    /// Incrementally verify evidence affected by `change_log` entries after the verified position
    /// (§3.9, §3.13). Call repeatedly at the end of a collection round until `more == false`.
    ///
    /// Fixes an upper bound `(upper_seq, upper_nonce)` at pass start, enumerates all affected
    /// evidence in pages (up to 200 distinct `event/upsert` IDs plus bounded `memory/upsert` IDs
    /// per call, deduplicating visited messages with a 65,536-entry hash set), sorts effective
    /// versions ahead of non-effective versions in `(version_id, ord)` order, and processes up to
    /// 100 evidence rows per call. Advances `meta.verified_seq` and `meta.verified_nonce` to the
    /// upper bound only after the full pass finishes (or early while the task list is still empty
    /// during enumeration). Zero writes occur when no `change_log` rows follow the verified
    /// position. Never ages `pending` to `unmatched`.
    ///
    /// Low-level per-row verification helpers are intentionally store-internal so external
    /// callers cannot bypass candidate uniqueness checks (§3.9):
    ///
    /// ```compile_fail
    /// use siltbed_store::TruthStore;
    /// let _ = TruthStore::apply_evidence_verification;
    /// ```
    ///
    /// ```compile_fail
    /// use siltbed_store::TruthStore;
    /// let _ = TruthStore::recheck_evidence;
    /// ```
    ///
    /// ```compile_fail
    /// use siltbed_store::ApplyEvidenceVerificationRequest;
    /// ```
    ///
    /// ```compile_fail
    /// use siltbed_store::EvidenceMatchInput;
    /// ```
    ///
    /// ```compile_fail
    /// use siltbed_store::VerifyEvidenceOutcome;
    /// ```
    ///
    /// ```compile_fail
    /// use siltbed_store::RecheckEvidenceOutcome;
    /// ```
    ///
    /// ```compile_fail
    /// use siltbed_store::SourceMismatchReason;
    /// ```
    pub fn verify_changed_events(&mut self, now_ms: i64) -> Result<VerifyProgress, StoreError> {
        self.is_round_verified = false;
        let current_verified = read_verified_position(self.connection())?;
        if let Some(pending) = self.pending_verify.as_ref() {
            let base_ok = pending.base_position() == current_verified;
            let upper_ok = read_change_log_nonce(self.connection(), pending.upper_seq())?
                .is_some_and(|n| n.as_slice() == pending.upper_nonce().as_slice());
            if !base_ok || !upper_ok {
                self.pending_verify = None;
            }
        }

        let pending = if let Some(pending) = self.pending_verify.take() {
            pending
        } else {
            let Some((upper_seq, upper_nonce)) =
                read_latest_change_log_position(self.connection())?
            else {
                self.is_round_verified = true;
                return Ok(VerifyProgress::default());
            };
            if upper_seq <= current_verified.0 {
                self.is_round_verified = true;
                return Ok(VerifyProgress::default());
            }
            PendingVerification::Enumerating(EnumeratingState {
                base_position: current_verified,
                upper_seq,
                upper_nonce,
                cursor_seq: current_verified.0,
                seen_messages: HashSet::new(),
                tasks: BTreeMap::new(),
            })
        };

        match pending {
            PendingVerification::Enumerating(state) => self.step_verify_enumeration(state),
            PendingVerification::Processing(state) => self.step_verify_processing(state, now_ms),
        }
    }

    fn step_verify_enumeration(
        &mut self,
        mut state: EnumeratingState,
    ) -> Result<VerifyProgress, StoreError> {
        #[cfg(test)]
        let limits = self.verify_limits;
        #[cfg(not(test))]
        let limits = VerifyLimits::default();
        let page =
            read_change_log_page(self.connection(), state.cursor_seq, state.upper_seq, limits)?;
        collect_tasks_into(
            self.connection(),
            &page.event_ids,
            &page.memory_ids,
            &mut state.seen_messages,
            &mut state.tasks,
        )?;
        state.cursor_seq = page.end_pos.map_or(state.upper_seq, |(seq, _)| seq);

        if page.hit_limit && state.cursor_seq < state.upper_seq {
            if state.tasks.is_empty()
                && let Some((end_seq, end_nonce)) = page.end_pos
            {
                // No evidence affected so far: persist progress so initial imports survive crash.
                advance_verified_position(self, end_seq, &end_nonce)?;
                state.base_position = (end_seq, Some(end_nonce));
            }
            self.pending_verify = Some(PendingVerification::Enumerating(state));
            return Ok(VerifyProgress {
                more: true,
                report: VerifyBatchReport::default(),
            });
        }

        if state.tasks.is_empty() {
            advance_verified_position(self, state.upper_seq, &state.upper_nonce)?;
            let more = has_more_change_log(self.connection(), state.upper_seq)?;
            if !more {
                self.is_round_verified = true;
            }
            return Ok(VerifyProgress {
                more,
                report: VerifyBatchReport::default(),
            });
        }

        let queue = sort_tasks_effective_first(self.connection(), state.tasks)?;
        self.pending_verify = Some(PendingVerification::Processing(ProcessingState {
            base_position: state.base_position,
            upper_seq: state.upper_seq,
            upper_nonce: state.upper_nonce,
            queue,
        }));
        Ok(VerifyProgress {
            more: true,
            report: VerifyBatchReport::default(),
        })
    }

    fn step_verify_processing(
        &mut self,
        mut state: ProcessingState,
        now_ms: i64,
    ) -> Result<VerifyProgress, StoreError> {
        #[cfg(test)]
        let max_process = self.verify_limits.process;
        #[cfg(not(test))]
        let max_process = VerifyLimits::default().process;
        let mut report = VerifyBatchReport::default();
        for _ in 0..max_process {
            let Some(task) = state.queue.pop_front() else {
                break;
            };
            let search_on_invalidation = task.trigger == TaskTrigger::BoundEventChanged;
            self.run_single_task(&task.at, search_on_invalidation, false, now_ms, &mut report)?;
        }

        if state.queue.is_empty() {
            advance_verified_position(self, state.upper_seq, &state.upper_nonce)?;
            let more = has_more_change_log(self.connection(), state.upper_seq)?;
            if !more {
                self.is_round_verified = true;
            }
            Ok(VerifyProgress { more, report })
        } else {
            self.pending_verify = Some(PendingVerification::Processing(state));
            Ok(VerifyProgress { more: true, report })
        }
    }

    /// Periodic sweep of eligible `pending` evidence rows (§3.9), paging after `after` for up to
    /// `limit` rows (at least 1).
    ///
    /// Returns `Ok(None)` with zero writes whenever a collection round is in progress or
    /// unverified `event/upsert` entries exist in `change_log`. This is the only entry point that
    /// transitions `pending` evidence aged >= 24h with zero candidates to `unmatched`.
    pub fn sweep_evidence(
        &mut self,
        after: Option<&VerifyPosition>,
        now_ms: i64,
        limit: usize,
    ) -> Result<Option<VerifyBatchReport>, StoreError> {
        if self.is_deferring_immediate_verification()? {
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
        let mut seen_messages = HashSet::new();
        let mut tasks = BTreeMap::new();
        collect_tasks_into(
            self.connection(),
            &event_ids,
            &memory_ids,
            &mut seen_messages,
            &mut tasks,
        )?;
        let queue = sort_tasks_effective_first(self.connection(), tasks)?;
        let mut report = VerifyBatchReport::default();
        for task in queue {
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
        record_auto_verify_outcome(outcome, report);
        Ok(())
    }
}

/// Read `meta.verified_seq` and `meta.verified_nonce`, falling back to `(0, None)` unless both
/// are present, well-formed, and match the live `change_log` row's `nonce` (§3.9).
pub(crate) fn read_verified_position(
    conn: &Connection,
) -> Result<(i64, Option<[u8; CHANGE_LOG_NONCE_BYTES]>), StoreError> {
    let raw_seq: Option<Value> = conn
        .prepare_cached("SELECT value FROM meta WHERE key = ?1")?
        .query_row(params![VERIFIED_SEQ_META_KEY], |r| r.get(0))
        .optional()?;
    let Some(Value::Integer(seq)) = raw_seq else {
        return Ok((0, None));
    };
    if seq <= 0 {
        return Ok((0, None));
    }

    let raw_nonce: Option<Value> = conn
        .prepare_cached("SELECT value FROM meta WHERE key = ?1")?
        .query_row(params![VERIFIED_NONCE_META_KEY], |r| r.get(0))
        .optional()?;
    let Some(Value::Blob(stored_nonce)) = raw_nonce else {
        return Ok((0, None));
    };
    let Ok(stored_nonce): Result<[u8; CHANGE_LOG_NONCE_BYTES], _> = stored_nonce.try_into() else {
        return Ok((0, None));
    };

    match read_change_log_nonce(conn, seq)? {
        Some(logged_nonce) if logged_nonce.as_slice() == stored_nonce.as_slice() => {
            Ok((seq, Some(stored_nonce)))
        }
        _ => Ok((0, None)),
    }
}

fn has_unverified_event_changes(conn: &Connection) -> Result<bool, StoreError> {
    let (verified_seq, _) = read_verified_position(conn)?;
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

fn advance_verified_position(
    store: &mut TruthStore,
    seq: i64,
    nonce: &[u8; CHANGE_LOG_NONCE_BYTES],
) -> Result<(), StoreError> {
    let tx = store.write_tx()?;
    tx.execute(
        "INSERT OR REPLACE INTO meta(key, value) VALUES (?1, ?2)",
        params![VERIFIED_SEQ_META_KEY, seq],
    )?;
    tx.execute(
        "INSERT OR REPLACE INTO meta(key, value) VALUES (?1, ?2)",
        params![VERIFIED_NONCE_META_KEY, nonce.as_slice()],
    )?;
    tx.commit()?;
    Ok(())
}

fn decode_nonce(val: ValueRef<'_>) -> Result<[u8; CHANGE_LOG_NONCE_BYTES], StoreError> {
    match val {
        ValueRef::Blob(bytes) => bytes.try_into().map_err(|_| StoreError::CorruptData {
            context: "change_log.nonce",
        }),
        _ => Err(StoreError::CorruptData {
            context: "change_log.nonce",
        }),
    }
}

fn read_latest_change_log_position(
    conn: &Connection,
) -> Result<Option<(i64, [u8; CHANGE_LOG_NONCE_BYTES])>, StoreError> {
    let mut stmt =
        conn.prepare_cached("SELECT seq, nonce FROM change_log ORDER BY seq DESC LIMIT 1")?;
    let row = stmt
        .query_row([], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, Vec<u8>>(1)?))
        })
        .optional()?;
    match row {
        None => Ok(None),
        Some((seq, nonce)) => {
            let nonce: [u8; CHANGE_LOG_NONCE_BYTES] =
                nonce.try_into().map_err(|_| StoreError::CorruptData {
                    context: "change_log.nonce",
                })?;
            Ok(Some((seq, nonce)))
        }
    }
}

struct ChangeLogPage {
    end_pos: Option<(i64, [u8; CHANGE_LOG_NONCE_BYTES])>,
    hit_limit: bool,
    event_ids: Vec<String>,
    memory_ids: Vec<String>,
}

fn read_change_log_page(
    conn: &Connection,
    after_seq: i64,
    upper_seq: i64,
    limits: VerifyLimits,
) -> Result<ChangeLogPage, StoreError> {
    let mut stmt = conn.prepare_cached(
        "SELECT seq, entity, entity_id, op, nonce
         FROM change_log
         WHERE seq > ?1 AND seq <= ?2
         ORDER BY seq ASC",
    )?;
    let mut rows = stmt.query(params![after_seq, upper_seq])?;

    let mut end_pos: Option<(i64, [u8; CHANGE_LOG_NONCE_BYTES])> = None;
    let mut hit_limit = false;
    let mut rows_read = 0usize;
    let mut event_ids: BTreeSet<String> = BTreeSet::new();
    let mut memory_ids: BTreeSet<String> = BTreeSet::new();

    while let Some(row) = rows.next()? {
        if rows_read >= limits.enum_rows {
            hit_limit = true;
            break;
        }
        let seq: i64 = row.get(0)?;
        let entity: String = row.get(1)?;
        let entity_id: String = row.get(2)?;
        let op: String = row.get(3)?;
        let nonce = decode_nonce(row.get_ref(4)?)?;

        if entity == "event" && op == "upsert" {
            if !event_ids.contains(&entity_id) && event_ids.len() >= limits.enum_events {
                hit_limit = true;
                break;
            }
            event_ids.insert(entity_id);
        } else if entity == "memory" && op == "upsert" {
            if !memory_ids.contains(&entity_id) && memory_ids.len() >= limits.enum_memories {
                hit_limit = true;
                break;
            }
            memory_ids.insert(entity_id);
        }
        rows_read += 1;
        end_pos = Some((seq, nonce));
    }

    Ok(ChangeLogPage {
        end_pos,
        hit_limit,
        event_ids: event_ids.into_iter().collect(),
        memory_ids: memory_ids.into_iter().collect(),
    })
}

fn message_key_hash(provider: &str, dedupe_key: &str) -> [u8; 32] {
    let mut h = CanonicalHasher::new(DOMAIN_VERIFY_SEEN_MESSAGE);
    h.update_str(provider);
    h.update_str(dedupe_key);
    h.finalize()
}

/// Merge affected evidence tasks for one enumeration page into `tasks`, skipping any message
/// already enumerated in this pass (bounded by `VERIFY_SEEN_MESSAGES_LIMIT`, §3.9).
fn collect_tasks_into(
    conn: &Connection,
    event_ids: &[String],
    memory_ids: &[String],
    seen_messages: &mut HashSet<[u8; 32]>,
    tasks: &mut BTreeMap<VerifyPosition, TaskTrigger>,
) -> Result<(), StoreError> {
    let mut add = |at: VerifyPosition, trigger: TaskTrigger| {
        tasks
            .entry(at)
            .and_modify(|known| *known = known.merge(trigger))
            .or_insert(trigger);
    };

    let mut new_messages: Vec<(String, String)> = Vec::new();
    for event_id in event_ids {
        let Some((provider, dedupe_key)) = message_of_event(conn, event_id)? else {
            continue;
        };
        let key_hash = message_key_hash(&provider, &dedupe_key);
        if seen_messages.contains(&key_hash) {
            continue;
        }
        if seen_messages.len() >= VERIFY_SEEN_MESSAGES_LIMIT {
            seen_messages.clear();
        }
        seen_messages.insert(key_hash);
        new_messages.push((provider, dedupe_key));
    }

    if !new_messages.is_empty() {
        let mut bound_stmt = conn.prepare_cached(BOUND_EVIDENCE_SQL)?;
        let mut time_range_stmt = conn.prepare_cached(MESSAGE_HUMAN_TIME_RANGE_SQL)?;
        let mut retry_stmt = conn.prepare_cached(RETRY_EVIDENCE_SQL)?;
        let mut retry_reflect_stmt = conn.prepare_cached(RETRY_REFLECT_EVIDENCE_SQL)?;

        for (provider, dedupe_key) in &new_messages {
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
                let retry_params = params![
                    provider,
                    dedupe_key,
                    min_recorded,
                    max_recorded,
                    EVIDENCE_WINDOW_BEFORE_MS,
                    EVIDENCE_WINDOW_AFTER_MS,
                ];
                for at in retry_stmt.query_map(retry_params, position_from_row)? {
                    add(at?, TaskTrigger::CandidateSearch);
                }
                for at in retry_reflect_stmt.query_map(retry_params, position_from_row)? {
                    add(at?, TaskTrigger::CandidateSearch);
                }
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

    Ok(())
}

/// Partition enumerated tasks so evidence belonging to a memory's current `effective_version_id`
/// runs first (regardless of effective basis), followed by all remaining tasks, each group in
/// ascending `(version_id, ord)` order (§3.9).
fn sort_tasks_effective_first(
    conn: &Connection,
    tasks: BTreeMap<VerifyPosition, TaskTrigger>,
) -> Result<VecDeque<VerificationTask>, StoreError> {
    if tasks.is_empty() {
        return Ok(VecDeque::new());
    }
    let mut stmt = conn.prepare_cached(IS_VERSION_EFFECTIVE_SQL)?;
    let mut effective = Vec::new();
    let mut other = Vec::new();
    let mut cached_vid: Option<(String, bool)> = None;

    for (at, trigger) in tasks {
        let is_effective = match &cached_vid {
            Some((vid, flag)) if vid == &at.version_id => *flag,
            _ => {
                let flag = stmt
                    .query_row(params![at.version_id.as_str()], |r| r.get::<_, bool>(0))
                    .optional()?
                    .unwrap_or(false);
                cached_vid = Some((at.version_id.clone(), flag));
                flag
            }
        };
        let task = VerificationTask { at, trigger };
        if is_effective {
            effective.push(task);
        } else {
            other.push(task);
        }
    }

    effective.extend(other);
    Ok(VecDeque::from(effective))
}

fn position_from_row(row: &Row<'_>) -> rusqlite::Result<VerifyPosition> {
    Ok(VerifyPosition {
        version_id: row.get(0)?,
        ord: row.get(1)?,
    })
}

fn record_auto_verify_outcome(outcome: AutoVerifyRowOutcome, report: &mut VerifyBatchReport) {
    match outcome {
        AutoVerifyRowOutcome::Skipped => return,
        AutoVerifyRowOutcome::StillValid => report.still_valid += 1,
        AutoVerifyRowOutcome::RefreshedValid => report.refreshed += 1,
        AutoVerifyRowOutcome::Promoted => report.promoted += 1,
        AutoVerifyRowOutcome::MatchedNotPromoted => report.matched_not_promoted += 1,
        AutoVerifyRowOutcome::RevokedVerbatim => {
            report.stale += 1;
            report.revoked += 1;
        }
        AutoVerifyRowOutcome::RevokedOnReverify => report.revoked += 1,
        AutoVerifyRowOutcome::MarkedStale => report.stale += 1,
        AutoVerifyRowOutcome::RecordedNonMatch(source_state) => match source_state {
            SourceState::Ambiguous => report.ambiguous += 1,
            SourceState::Unmatched => report.unmatched += 1,
            SourceState::Stale => report.stale += 1,
            _ => report.unchanged += 1,
        },
        AutoVerifyRowOutcome::RevokedNonMatch(source_state) => {
            report.revoked += 1;
            match source_state {
                SourceState::Ambiguous => report.ambiguous += 1,
                SourceState::Unmatched => report.unmatched += 1,
                SourceState::Stale => report.stale += 1,
                _ => {}
            }
        }
        AutoVerifyRowOutcome::Pending => report.pending += 1,
        AutoVerifyRowOutcome::Unchanged => report.unchanged += 1,
    }
    report.processed += 1;
}
