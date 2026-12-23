//! Automatic evidence verification driver (`TruthStore::verify_evidence`) per §3.9.
//!
//! Deliberately reuses the existing M1 transactional verification entries
//! (`TruthStore::recheck_evidence` and `TruthStore::apply_evidence_verification`) so
//! all binding validation, §3.1 gate evaluation, and atomic `human_verbatim` revocation
//! stay in a single authoritative implementation. Each evidence row commits in its own
//! transaction.

use std::collections::{BTreeMap, BTreeSet};
use std::str::FromStr;

use rusqlite::{Connection, OptionalExtension, Row, params};
use siltbed_core::ids::{EventId, VersionId};
use siltbed_core::model::{AuthorKind, HeadState, Scope, SourceState, TranscriptRole};
use siltbed_core::quote::{locate_quote, normalize_quote};

use crate::memory::{EVIDENCE_WINDOW_AFTER_MS, EVIDENCE_WINDOW_BEFORE_MS};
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
    /// Incremental check after L1 ingestion or session-project assignment:
    /// rechecks evidence bound to `event_ids` and searches candidates for matching
    /// `pending` / `unmatched` / `stale` evidence rows.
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

#[derive(Debug, Clone, PartialEq, Eq)]
enum CandidateSearchResult {
    None,
    Unique(EventId),
    Multiple,
}

struct VerificationTask {
    at: VerifyPosition,
    trigger: TaskTrigger,
}

type TaskMap = BTreeMap<VerifyPosition, TaskTrigger>;

impl TruthStore {
    /// Enumerate evidence rows matching `scope`, locate candidates using indexed time-window
    /// queries, and invoke `recheck_evidence` / `apply_evidence_verification` (one transaction
    /// per evidence row) for up to `limit` rows (at least 1) following `after` (§3.9).
    ///
    /// Checking a row often leaves it in scope, so callers page with
    /// [`VerifyBatchReport::next`]; starting over would return the same rows again.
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

        match find_candidate_events(self.connection(), info)? {
            CandidateSearchResult::Unique(event_id) => {
                let outcome = self.apply_evidence_verification(
                    &ApplyEvidenceVerificationRequest {
                        version_id: vid,
                        ord: info.ord,
                        outcome: EvidenceMatchInput::Matched { event_id },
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
        if trigger == TaskTrigger::BoundEventChanged && info.search_eligible {
            match find_candidate_events(self.connection(), info)? {
                CandidateSearchResult::Unique(event_id) => {
                    let outcome = self.apply_evidence_verification(
                        &ApplyEvidenceVerificationRequest {
                            version_id: vid,
                            ord: info.ord,
                            outcome: EvidenceMatchInput::Matched { event_id },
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
    let mut ordered = TaskMap::new();
    match scope {
        VerifyScope::Version(version_id) => {
            let mut stmt = conn.prepare(
                "SELECT version_id, ord
                 FROM memory_evidence
                 WHERE version_id = ?1 AND source_state <> 'purged'",
            )?;
            for at in stmt.query_map(params![version_id.as_str()], position_from_row)? {
                ordered.insert(at?, TaskTrigger::VersionCheck);
            }
        }
        VerifyScope::Events(event_ids) => {
            collect_tasks_for_events(conn, event_ids, &mut ordered)?;
        }
        VerifyScope::Sweep => {
            let fetch_limit = i64::try_from(limit.saturating_add(1)).unwrap_or(i64::MAX);
            let (version_id, ord) = after.map_or(("", 0), |at| (&at.version_id, at.ord));
            let mut stmt = conn.prepare(SWEEP_PENDING_SQL)?;
            for at in stmt.query_map(params![version_id, ord, fetch_limit], position_from_row)? {
                ordered.insert(at?, TaskTrigger::PeriodicSweep);
            }
        }
    }

    let mut remaining = ordered
        .into_iter()
        .filter(|(at, _)| after.is_none_or(|after| at > after));
    let tasks: Vec<VerificationTask> = remaining
        .by_ref()
        .take(limit)
        .map(|(at, trigger)| VerificationTask { at, trigger })
        .collect();
    let next = remaining
        .next()
        .and_then(|_| tasks.last().map(|task| task.at.clone()));
    Ok((tasks, next))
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
    ordered: &mut TaskMap,
) -> Result<(), StoreError> {
    let unique_ids: BTreeSet<&str> = event_ids.iter().map(EventId::as_str).collect();
    for eid in unique_ids {
        collect_bound_evidence_for_event(conn, eid, ordered)?;
        collect_matching_retry_evidence_for_event(conn, eid, ordered)?;
    }
    Ok(())
}

fn collect_bound_evidence_for_event(
    conn: &Connection,
    eid: &str,
    ordered: &mut TaskMap,
) -> Result<(), StoreError> {
    let mut stmt = conn.prepare(
        "SELECT version_id, ord
         FROM memory_evidence
         WHERE event_id = ?1 AND source_state <> 'purged'",
    )?;
    for at in stmt.query_map(params![eid], position_from_row)? {
        ordered
            .entry(at?)
            .and_modify(|t| *t = t.merge(TaskTrigger::BoundEventChanged))
            .or_insert(TaskTrigger::BoundEventChanged);
    }
    Ok(())
}

/// SQL kept `pub(crate)` for §4 M2a `EXPLAIN QUERY PLAN` tests.
pub(crate) const RETRY_EVIDENCE_IN_WINDOW_SQL: &str = "
SELECT e.version_id, e.ord, m.scope, m.project_id,
       mv.origin_project_id, mv.native_session_id
FROM memory_versions mv
JOIN memory_evidence e ON e.version_id = mv.id
JOIN memories m ON m.id = mv.memory_id
WHERE mv.provider = ?1
  AND mv.recorded_at >= ?2
  AND mv.recorded_at <= ?3
  AND e.source_state IN ('pending', 'unmatched', 'stale')
  AND m.archived_at IS NULL
  AND m.superseded_by IS NULL
  AND NOT (m.head_version_id = mv.id AND m.head_state = 'dismissed')
";

fn collect_matching_retry_evidence_for_event(
    conn: &Connection,
    eid: &str,
    ordered: &mut TaskMap,
) -> Result<(), StoreError> {
    let ev_meta: Option<(String, String, String, Option<i64>)> = conn
        .query_row(
            "SELECT provider, role, author_kind, occurred_at FROM events WHERE id = ?1",
            params![eid],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()?;
    let Some((provider, role_s, author_s, Some(occurred_at))) = ev_meta else {
        return Ok(());
    };
    if TranscriptRole::from_str(&role_s).ok() != Some(TranscriptRole::User)
        || AuthorKind::from_str(&author_s).ok() != Some(AuthorKind::Human)
    {
        return Ok(());
    }

    let event_sessions: Vec<(String, Option<String>)> = {
        let mut stmt = conn.prepare(
            "SELECT s.native_session_id, s.project_id
             FROM session_events se
             JOIN sessions s ON s.id = se.session_id
             WHERE se.event_id = ?1 AND s.provider = ?2",
        )?;
        let rows = stmt.query_map(params![eid, provider], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?))
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        out
    };
    if event_sessions.is_empty() {
        return Ok(());
    }

    // `occurred_at in [recorded_at - 24h, recorded_at + 2min]`
    //  <=> `recorded_at in [occurred_at - 2min, occurred_at + 24h]`.
    let rec_lower = occurred_at.saturating_sub(EVIDENCE_WINDOW_AFTER_MS);
    let rec_upper = occurred_at.saturating_add(EVIDENCE_WINDOW_BEFORE_MS);

    let mut stmt = conn.prepare(RETRY_EVIDENCE_IN_WINDOW_SQL)?;
    let rows = stmt.query_map(params![provider, rec_lower, rec_upper], |r| {
        Ok((
            position_from_row(r)?,
            r.get::<_, String>(2)?,
            r.get::<_, Option<String>>(3)?,
            r.get::<_, Option<String>>(4)?,
            r.get::<_, Option<String>>(5)?,
        ))
    })?;

    for row in rows {
        let (at, scope_s, mem_proj, origin_proj, ver_sess) = row?;
        let Ok(scope) = Scope::from_str(&scope_s) else {
            continue;
        };
        let expected_proj = match scope {
            Scope::Project => {
                let Some(p) = mem_proj.as_deref() else {
                    continue;
                };
                Some(p)
            }
            Scope::Global => origin_proj.as_deref(),
        };
        let session_matches = match ver_sess.as_deref() {
            Some(nsid) => event_sessions
                .iter()
                .any(|(s_nsid, s_proj)| s_nsid == nsid && s_proj.as_deref() == expected_proj),
            None => event_sessions
                .iter()
                .any(|(_, s_proj)| s_proj.as_deref() == expected_proj),
        };
        if session_matches {
            ordered
                .entry(at)
                .and_modify(|t| *t = t.merge(TaskTrigger::CandidateEventArrived))
                .or_insert(TaskTrigger::CandidateEventArrived);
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

/// SQL query templates kept `pub(crate)` for §4 M2a `EXPLAIN QUERY PLAN` tests.
pub(crate) const CANDIDATE_EVENTS_WITH_SESSION_SQL: &str = "
SELECT e.id, e.text
FROM events e
WHERE e.role = 'user'
  AND e.author_kind = 'human'
  AND e.provider = ?1
  AND e.occurred_at >= ?2
  AND e.occurred_at <= ?3
  AND EXISTS (
      SELECT 1
      FROM session_events se
      JOIN sessions s ON s.id = se.session_id
      WHERE se.event_id = e.id
        AND s.provider = ?1
        AND s.native_session_id = ?4
        AND s.project_id IS ?5
  )
ORDER BY e.occurred_at ASC, e.id ASC
";

pub(crate) const CANDIDATE_EVENTS_BY_PROJECT_SQL: &str = "
SELECT e.id, e.text
FROM events e
WHERE e.role = 'user'
  AND e.author_kind = 'human'
  AND e.provider = ?1
  AND e.occurred_at >= ?2
  AND e.occurred_at <= ?3
  AND EXISTS (
      SELECT 1
      FROM session_events se
      JOIN sessions s ON s.id = se.session_id
      WHERE se.event_id = e.id
        AND s.provider = ?1
        AND s.project_id IS ?4
  )
ORDER BY e.occurred_at ASC, e.id ASC
";

/// Search indexed candidate human events within `[recorded_at - 24h, recorded_at + 2min]`,
/// stopping immediately upon finding a second distinct matching event (§3.9).
fn find_candidate_events(
    conn: &Connection,
    info: &EvidenceTargetInfo,
) -> Result<CandidateSearchResult, StoreError> {
    let Some(quote) = info.quote.as_deref() else {
        return Ok(CandidateSearchResult::None);
    };
    if normalize_quote(quote).is_empty() {
        return Ok(CandidateSearchResult::None);
    }
    let Some(provider) = info.provider.as_deref() else {
        return Ok(CandidateSearchResult::None);
    };
    let expected_project = match info.scope {
        Scope::Project => {
            let Some(pid) = info.project_id.as_deref() else {
                return Ok(CandidateSearchResult::None);
            };
            Some(pid)
        }
        Scope::Global => info.origin_project_id.as_deref(),
    };

    let lower = info.recorded_at.saturating_sub(EVIDENCE_WINDOW_BEFORE_MS);
    let upper = info.recorded_at.saturating_add(EVIDENCE_WINDOW_AFTER_MS);

    let mut first_match: Option<String> = None;

    if let Some(nsid) = info.native_session_id.as_deref() {
        let mut stmt = conn.prepare(CANDIDATE_EVENTS_WITH_SESSION_SQL)?;
        let rows = stmt.query_map(
            params![provider, lower, upper, nsid, expected_project],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
        )?;
        for row in rows {
            let (eid, text) = row?;
            if !locate_quote(&text, quote).is_empty() {
                if let Some(ref first) = first_match {
                    if first != &eid {
                        return Ok(CandidateSearchResult::Multiple);
                    }
                } else {
                    first_match = Some(eid);
                }
            }
        }
    } else {
        let mut stmt = conn.prepare(CANDIDATE_EVENTS_BY_PROJECT_SQL)?;
        let rows = stmt.query_map(params![provider, lower, upper, expected_project], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?;
        for row in rows {
            let (eid, text) = row?;
            if !locate_quote(&text, quote).is_empty() {
                if let Some(ref first) = first_match {
                    if first != &eid {
                        return Ok(CandidateSearchResult::Multiple);
                    }
                } else {
                    first_match = Some(eid);
                }
            }
        }
    }

    Ok(match first_match {
        Some(eid) => CandidateSearchResult::Unique(EventId::from_raw(eid)),
        None => CandidateSearchResult::None,
    })
}
