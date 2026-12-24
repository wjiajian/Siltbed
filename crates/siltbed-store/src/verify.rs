//! Automatic evidence verification driver (`TruthStore::verify_evidence`) per §3.9.
//!
//! Deliberately reuses the existing M1 transactional verification entries
//! (`TruthStore::recheck_evidence` and `TruthStore::apply_evidence_verification`) so
//! all binding validation, §3.1 gate evaluation, and atomic `human_verbatim` revocation
//! stay in a single authoritative implementation. Each evidence row commits in its own
//! transaction.

use std::collections::{BTreeMap, BTreeSet};

use rusqlite::{Connection, OptionalExtension, Row, params};
use siltbed_core::ids::{EventId, VersionId};
use siltbed_core::model::{HeadState, Scope, SourceState};

use crate::evidence::{
    BOUND_EVIDENCE_SQL, CandidateSearchResult, EVIDENCE_WINDOW_AFTER_MS, EVIDENCE_WINDOW_BEFORE_MS,
    QuoteOrigin, RETRY_EVIDENCE_SQL, find_candidate_events, message_of_event,
};
use crate::memory::{BindingCheckSummary, check_evidence_binding_readonly};
use crate::truth::TruthStore;
use crate::types::{
    ApplyEvidenceVerificationRequest, EvidenceMatchInput, RecheckEvidenceOutcome,
    VerifyEvidenceOutcome,
};
use crate::{StoreError, parse_stored};

/// Scope selector for [`TruthStore::verify_evidence`] (§3.9).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VerifyScope {
    /// Immediate check for all non-purged evidence rows on a single memory version.
    Version(VersionId),
    /// Incremental check after a collection round finishes (all sources read to the end and
    /// attribution committed) or after session-project assignment: rechecks evidence bound to the
    /// messages of `event_ids`, however they were read, and searches candidates for matching
    /// `pending` / `unmatched` / `stale` evidence rows. Callers should pass events changed during
    /// the round together (in groups of at most 200) instead of verifying mid-round, so batch
    /// cuts never alter bindings, promotion, or purge scope (§3.9, §3.13).
    Events(Vec<EventId>),
    /// Periodic sweep of all eligible `pending` evidence rows, transitioning those
    /// >= 24 hours old with zero candidates to `unmatched`.
    Sweep,
}

/// Where a page of [`TruthStore::verify_evidence`] ended; pass it back to get the next page.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct VerifyPosition {
    version_id: String,
    ord: i64,
}

/// Summary counters returned by [`TruthStore::verify_evidence`] (§3.9).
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
    /// Set when evidence remains beyond this page.
    pub next: Option<VerifyPosition>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TaskTrigger {
    VersionCheck,
    BoundEventChanged,
    CandidateEventArrived,
    PeriodicSweep,
}

impl TaskTrigger {
    const fn merge(self, other: Self) -> Self {
        // BoundEventChanged carries the strictest semantics (rechecks existing binding
        // even for ambiguous / archived / dismissed rows).
        match (self, other) {
            (Self::BoundEventChanged, _) | (_, Self::BoundEventChanged) => Self::BoundEventChanged,
            (Self::VersionCheck, _) | (_, Self::VersionCheck) => Self::VersionCheck,
            (Self::CandidateEventArrived, _) | (_, Self::CandidateEventArrived) => {
                Self::CandidateEventArrived
            }
            (Self::PeriodicSweep, Self::PeriodicSweep) => Self::PeriodicSweep,
        }
    }
}

struct EvidenceTargetInfo {
    version_id: String,
    ord: i64,
    quote: Option<String>,
    source_state: SourceState,
    scope: Scope,
    project_id: Option<String>,
    origin_project_id: Option<String>,
    provider: Option<String>,
    native_session_id: Option<String>,
    recorded_at: i64,
    search_eligible: bool,
}

impl EvidenceTargetInfo {
    fn find_candidates(&self, conn: &Connection) -> Result<CandidateSearchResult, StoreError> {
        let origin = QuoteOrigin {
            scope: self.scope,
            project_id: self.project_id.as_deref(),
            origin_project_id: self.origin_project_id.as_deref(),
            provider: self.provider.as_deref(),
            native_session_id: self.native_session_id.as_deref(),
            recorded_at: self.recorded_at,
        };
        find_candidate_events(conn, &origin, self.quote.as_deref())
    }
}

struct VerificationTask {
    at: VerifyPosition,
    trigger: TaskTrigger,
}

impl TruthStore {
    /// Enumerate evidence rows matching `scope`, locate candidates using indexed time-window
    /// queries, and invoke `recheck_evidence` / `apply_evidence_verification` (one transaction
    /// per evidence row) for up to `limit` rows (at least 1) following `after` (§3.9, §3.13).
    ///
    /// `VerifyScope::Version` runs once when a memory is written; `VerifyScope::Events` runs
    /// after a collection round finishes rather than mid-round so splitting transcripts into
    /// batches cannot change the final outcome. Checking a row often leaves it in scope, so
    /// callers page with [`VerifyBatchReport::next`]; starting over would return the same rows
    /// again.
    pub fn verify_evidence(
        &mut self,
        scope: &VerifyScope,
        after: Option<&VerifyPosition>,
        now_ms: i64,
        limit: usize,
    ) -> Result<VerifyBatchReport, StoreError> {
        let (tasks, next) =
            collect_verification_tasks(self.connection(), scope, after, limit.max(1))?;
        let mut report = VerifyBatchReport {
            next,
            ..VerifyBatchReport::default()
        };

        for task in tasks {
            let Some(info) = load_evidence_target_info(self.connection(), &task.at)? else {
                continue;
            };
            if info.source_state == SourceState::Purged {
                continue;
            }
            report.processed += 1;
            self.process_single_evidence_task(&info, task.trigger, now_ms, &mut report)?;
        }

        Ok(report)
    }

    fn process_single_evidence_task(
        &mut self,
        info: &EvidenceTargetInfo,
        trigger: TaskTrigger,
        now_ms: i64,
        report: &mut VerifyBatchReport,
    ) -> Result<(), StoreError> {
        let vid = VersionId::from_raw(info.version_id.clone());

        match info.source_state {
            SourceState::Purged => {
                report.unchanged += 1;
                return Ok(());
            }
            SourceState::Matched => {
                return self.reverify_matched_evidence_task(info, trigger, vid, now_ms, report);
            }
            SourceState::Ambiguous => {
                // §3.9: `ambiguous` is NOT automatically retried unless its bound event changed.
                if trigger != TaskTrigger::BoundEventChanged || !info.search_eligible {
                    report.unchanged += 1;
                    return Ok(());
                }
            }
            SourceState::Pending | SourceState::Unmatched | SourceState::Stale => {
                if !info.search_eligible {
                    report.unchanged += 1;
                    return Ok(());
                }
            }
        }

        match info.find_candidates(self.connection())? {
            CandidateSearchResult::Unique(event_id) => {
                let outcome = self.apply_evidence_verification(
                    &ApplyEvidenceVerificationRequest {
                        version_id: vid,
                        ord: info.ord,
                        outcome: EvidenceMatchInput::Matched {
                            event_id: EventId::from_raw(event_id),
                        },
                    },
                    now_ms,
                )?;
                record_verify_outcome(&outcome, report);
            }
            CandidateSearchResult::Multiple => {
                let outcome = self.apply_evidence_verification(
                    &ApplyEvidenceVerificationRequest {
                        version_id: vid,
                        ord: info.ord,
                        outcome: EvidenceMatchInput::Ambiguous,
                    },
                    now_ms,
                )?;
                record_verify_outcome(&outcome, report);
            }
            CandidateSearchResult::None => {
                // §3.9 / M2A-13: overflow when adding 24h means the window has NOT elapsed.
                let aged_out = info
                    .recorded_at
                    .checked_add(EVIDENCE_WINDOW_BEFORE_MS)
                    .is_some_and(|deadline| now_ms >= deadline);
                if info.source_state == SourceState::Pending && aged_out {
                    let outcome = self.apply_evidence_verification(
                        &ApplyEvidenceVerificationRequest {
                            version_id: vid,
                            ord: info.ord,
                            outcome: EvidenceMatchInput::Unmatched,
                        },
                        now_ms,
                    )?;
                    record_verify_outcome(&outcome, report);
                } else if info.source_state == SourceState::Pending {
                    report.pending += 1;
                } else {
                    report.unchanged += 1;
                }
            }
        }

        Ok(())
    }

    fn reverify_matched_evidence_task(
        &mut self,
        info: &EvidenceTargetInfo,
        trigger: TaskTrigger,
        vid: VersionId,
        now_ms: i64,
        report: &mut VerifyBatchReport,
    ) -> Result<(), StoreError> {
        // Check the existing binding read-only first so still-valid or refreshable bindings skip
        // candidate search completely; search only when the binding is genuinely invalidated (§3.9).
        match check_evidence_binding_readonly(self.connection(), &info.version_id, info.ord)? {
            BindingCheckSummary::StillValid => {
                report.still_valid += 1;
                return Ok(());
            }
            BindingCheckSummary::NeedsRefresh | BindingCheckSummary::Other => {
                let outcome = self.recheck_evidence(&vid, info.ord, now_ms)?;
                record_recheck_outcome(&outcome, report);
                return Ok(());
            }
            BindingCheckSummary::Invalidated => {}
        }
        if trigger == TaskTrigger::BoundEventChanged && info.search_eligible {
            match info.find_candidates(self.connection())? {
                CandidateSearchResult::Unique(event_id) => {
                    let outcome = self.apply_evidence_verification(
                        &ApplyEvidenceVerificationRequest {
                            version_id: vid,
                            ord: info.ord,
                            outcome: EvidenceMatchInput::Matched {
                                event_id: EventId::from_raw(event_id),
                            },
                        },
                        now_ms,
                    )?;
                    record_verify_outcome(&outcome, report);
                }
                CandidateSearchResult::Multiple => {
                    let outcome = self.apply_evidence_verification(
                        &ApplyEvidenceVerificationRequest {
                            version_id: vid,
                            ord: info.ord,
                            outcome: EvidenceMatchInput::Ambiguous,
                        },
                        now_ms,
                    )?;
                    record_verify_outcome(&outcome, report);
                }
                CandidateSearchResult::None => {
                    let outcome = self.recheck_evidence(&vid, info.ord, now_ms)?;
                    record_recheck_outcome(&outcome, report);
                }
            }
        } else {
            let outcome = self.recheck_evidence(&vid, info.ord, now_ms)?;
            record_recheck_outcome(&outcome, report);
        }
        Ok(())
    }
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

/// The first `limit` tasks after `after` in `(version_id, ord)` order, and where the page ended
/// if more remain.
fn collect_verification_tasks(
    conn: &Connection,
    scope: &VerifyScope,
    after: Option<&VerifyPosition>,
    limit: usize,
) -> Result<(Vec<VerificationTask>, Option<VerifyPosition>), StoreError> {
    let mut page = TaskPage {
        after,
        limit,
        tasks: BTreeMap::new(),
        has_more: false,
    };
    match scope {
        VerifyScope::Version(version_id) => {
            let mut stmt = conn.prepare(
                "SELECT version_id, ord
                 FROM memory_evidence
                 WHERE version_id = ?1 AND source_state <> 'purged'",
            )?;
            for at in stmt.query_map(params![version_id.as_str()], position_from_row)? {
                page.add(at?, TaskTrigger::VersionCheck);
            }
        }
        VerifyScope::Events(event_ids) => {
            collect_tasks_for_events(conn, event_ids, &mut page)?;
        }
        VerifyScope::Sweep => {
            let (version_id, ord, fetch_limit) = page.sql_range();
            let mut stmt = conn.prepare(SWEEP_PENDING_SQL)?;
            for at in stmt.query_map(params![version_id, ord, fetch_limit], position_from_row)? {
                page.add(at?, TaskTrigger::PeriodicSweep);
            }
        }
    }

    let tasks: Vec<VerificationTask> = page
        .tasks
        .into_iter()
        .map(|(at, trigger)| VerificationTask { at, trigger })
        .collect();
    let next = tasks.last().filter(|_| page.has_more);
    let next = next.map(|task| task.at.clone());
    Ok((tasks, next))
}

/// The first `limit` tasks after `after`, whatever order they are found in.
struct TaskPage<'a> {
    after: Option<&'a VerifyPosition>,
    limit: usize,
    tasks: BTreeMap<VerifyPosition, TaskTrigger>,
    has_more: bool,
}

impl<'a> TaskPage<'a> {
    /// The position to read after and the most rows to read: one more than fit, to know of it.
    fn sql_range(&self) -> (&'a str, i64, i64) {
        let (version_id, ord) = self.after.map_or(("", 0), |at| (&at.version_id, at.ord));
        let rows = i64::try_from(self.limit.saturating_add(1)).unwrap_or(i64::MAX);
        (version_id, ord, rows)
    }

    fn add(&mut self, at: VerifyPosition, trigger: TaskTrigger) {
        if self.after.is_some_and(|after| at <= *after) {
            return;
        }
        self.tasks
            .entry(at)
            .and_modify(|known| *known = known.merge(trigger))
            .or_insert(trigger);
        if self.tasks.len() > self.limit {
            self.tasks.pop_last();
            self.has_more = true;
        }
    }
}

fn position_from_row(row: &Row<'_>) -> rusqlite::Result<VerifyPosition> {
    Ok(VerifyPosition {
        version_id: row.get(0)?,
        ord: row.get(1)?,
    })
}

fn collect_tasks_for_events(
    conn: &Connection,
    event_ids: &[EventId],
    page: &mut TaskPage<'_>,
) -> Result<(), StoreError> {
    let (version_id, ord, rows) = page.sql_range();
    let mut messages: BTreeSet<(String, String)> = BTreeSet::new();
    for event_id in event_ids {
        messages.extend(message_of_event(conn, event_id.as_str())?);
    }
    let mut bound = conn.prepare(BOUND_EVIDENCE_SQL)?;
    let mut retried = conn.prepare(RETRY_EVIDENCE_SQL)?;
    for (provider, dedupe_key) in &messages {
        let bound = bound.query_map(
            params![provider, dedupe_key, version_id, ord, rows],
            position_from_row,
        )?;
        for at in bound {
            page.add(at?, TaskTrigger::BoundEventChanged);
        }
        let retried = retried.query_map(
            params![
                provider,
                dedupe_key,
                version_id,
                ord,
                rows,
                EVIDENCE_WINDOW_BEFORE_MS,
                EVIDENCE_WINDOW_AFTER_MS
            ],
            position_from_row,
        )?;
        for at in retried {
            page.add(at?, TaskTrigger::CandidateEventArrived);
        }
    }
    Ok(())
}

fn load_evidence_target_info(
    conn: &Connection,
    VerifyPosition { version_id, ord }: &VerifyPosition,
) -> Result<Option<EvidenceTargetInfo>, StoreError> {
    let raw = conn
        .query_row(
            "SELECT e.quote, e.source_state,
                    m.scope, m.project_id, m.head_version_id, m.head_state,
                    m.archived_at, m.superseded_by,
                    mv.origin_project_id, mv.provider, mv.native_session_id, mv.recorded_at
             FROM memory_evidence e
             JOIN memory_versions mv ON mv.id = e.version_id
             JOIN memories m ON m.id = mv.memory_id
             WHERE e.version_id = ?1 AND e.ord = ?2",
            params![version_id, ord],
            |r| {
                Ok((
                    r.get::<_, Option<String>>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, Option<String>>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, String>(5)?,
                    r.get::<_, Option<i64>>(6)?,
                    r.get::<_, Option<String>>(7)?,
                    r.get::<_, Option<String>>(8)?,
                    r.get::<_, Option<String>>(9)?,
                    r.get::<_, Option<String>>(10)?,
                    r.get::<_, i64>(11)?,
                ))
            },
        )
        .optional()?;

    let Some((
        quote,
        state_s,
        scope_s,
        project_id,
        head_vid,
        head_state_s,
        archived_at,
        superseded_by,
        origin_project_id,
        provider,
        native_session_id,
        recorded_at,
    )) = raw
    else {
        return Ok(None);
    };

    let source_state = parse_stored::<SourceState>(&state_s, "memory_evidence.source_state")?;
    let scope = parse_stored::<Scope>(&scope_s, "memories.scope")?;
    let head_state = parse_stored::<HeadState>(&head_state_s, "memories.head_state")?;

    let is_dismissed_head = &head_vid == version_id && head_state == HeadState::Dismissed;
    let search_eligible = archived_at.is_none() && superseded_by.is_none() && !is_dismissed_head;

    Ok(Some(EvidenceTargetInfo {
        version_id: version_id.clone(),
        ord: *ord,
        quote,
        source_state,
        scope,
        project_id,
        origin_project_id,
        provider,
        native_session_id,
        recorded_at,
        search_eligible,
    }))
}
