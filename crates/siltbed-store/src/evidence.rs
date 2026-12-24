//! Which messages may prove what a memory quotes (§3.9).
//!
//! Finding candidates, checking a binding, and rendering all decide by these rules. They judge a
//! message as a whole, for sessions may read the same message differently: a memory that names its
//! session relies on how that one reads it, any other on how all sessions that it may come from do.

use std::collections::{BTreeSet, HashSet};

use rusqlite::{Connection, OptionalExtension, Row, params};
use siltbed_core::hash::{evidence_stamp, evidence_stamp_of_all};
use siltbed_core::ingest::is_author_pending;
use siltbed_core::model::{AuthorKind, QuotedSpan, Scope, TranscriptRole};
use siltbed_core::quote::{locate_quote, normalize_quote};

use crate::types::SourceMismatchReason;
use crate::{StoreError, parse_json, parse_stored};

/// Candidate L1 event lookback window before `memory_versions.recorded_at` (24 hours, §3.9).
pub(crate) const EVIDENCE_WINDOW_BEFORE_MS: i64 = 24 * 60 * 60 * 1_000;

/// Candidate L1 event lookahead tolerance after `memory_versions.recorded_at` (2 minutes, §3.9).
pub(crate) const EVIDENCE_WINDOW_AFTER_MS: i64 = 2 * 60 * 1_000;

/// What a memory version says about where the words it quotes were said.
#[derive(Debug, Clone, Copy)]
pub(crate) struct QuoteOrigin<'a> {
    pub scope: Scope,
    /// Of the memory; only read if `scope` is a project.
    pub project_id: Option<&'a str>,
    pub origin_project_id: Option<&'a str>,
    pub provider: Option<&'a str>,
    pub native_session_id: Option<&'a str>,
    pub recorded_at: i64,
}

/// The sessions and the time that the quoted words must come from.
#[derive(Debug, Clone, Copy)]
struct Source<'a> {
    provider: &'a str,
    native_session_id: Option<&'a str>,
    /// `None` if the session must not belong to a project yet.
    project_id: Option<&'a str>,
    from_ms: i64,
    until_ms: i64,
}

/// How one transcript or several identical ones read a message.
#[derive(Debug, Clone)]
pub(crate) struct Reading {
    pub event_id: String,
    pub role: TranscriptRole,
    pub author_kind: AuthorKind,
    pub author_basis: String,
    pub text: String,
    pub quoted_spans: Vec<QuotedSpan>,
    pub content_hash: Vec<u8>,
    pub occurred_at: Option<i64>,
}

/// The readings of a message that a quote was found in, all of them as the words of the user.
#[derive(Debug, Clone)]
pub(crate) struct Testimony {
    /// Never empty. Those from the right time come first.
    pub readings: Vec<Reading>,
    /// Changes whenever anything does that the evidence depends on.
    pub stamp: [u8; 32],
}

impl<'a> QuoteOrigin<'a> {
    fn source(&self) -> Result<Source<'a>, SourceMismatchReason> {
        let provider = self
            .provider
            .ok_or(SourceMismatchReason::ProviderMismatch)?;
        let project_id = match self.scope {
            Scope::Project => self.project_id,
            Scope::Global => self.origin_project_id,
        };
        // Without a project, only the session can tell where the words come from: any session that
        // is not assigned yet would do otherwise.
        let needs_project = self.scope == Scope::Project || self.native_session_id.is_none();
        if needs_project && project_id.is_none() {
            return Err(SourceMismatchReason::ProjectMismatch);
        }
        Ok(Source {
            provider,
            native_session_id: self.native_session_id,
            project_id,
            from_ms: self.recorded_at.saturating_sub(EVIDENCE_WINDOW_BEFORE_MS),
            until_ms: self.recorded_at.saturating_add(EVIDENCE_WINDOW_AFTER_MS),
        })
    }
}

impl Source<'_> {
    fn is_in_time(&self, reading: &Reading) -> bool {
        reading
            .occurred_at
            .is_some_and(|at| (self.from_ms..=self.until_ms).contains(&at))
    }

    /// What keeps a reading from being the words of the user that were quoted.
    fn objection_to(&self, reading: &Reading, has_quote: bool) -> Option<SourceMismatchReason> {
        if reading.role != TranscriptRole::User {
            Some(SourceMismatchReason::NotUserRole)
        } else if reading.author_kind != AuthorKind::Human {
            Some(SourceMismatchReason::NotHumanAuthor)
        } else if !self.is_in_time(reading) {
            Some(SourceMismatchReason::OutsideTimeWindow)
        } else if !has_quote {
            Some(SourceMismatchReason::QuoteNotFoundInEvent)
        } else {
            None
        }
    }

    /// Decide what the readings of a message amount to.
    ///
    /// One that has the quote and says that somebody else wrote it is enough to reject them all.
    /// One that cannot tell who wrote it neither supports nor contradicts the others.
    fn judge(
        &self,
        dedupe_key: &str,
        readings: Vec<Reading>,
        quote: Option<&str>,
    ) -> Result<Testimony, SourceMismatchReason> {
        let has_quote = |reading: &Reading| {
            quote.is_some_and(|quote| !locate_quote(&reading.text, quote).is_empty())
        };
        let (mut relevant, others): (Vec<Reading>, Vec<Reading>) = readings
            .into_iter()
            .partition(|reading| has_quote(reading) && !is_author_pending(&reading.author_basis));
        // The sort is stable, so they stay ordered by ID otherwise.
        relevant.sort_by_key(|reading| !self.is_in_time(reading));
        let Some(first) = relevant.first() else {
            let mut objections = others
                .iter()
                .filter_map(|reading| self.objection_to(reading, has_quote(reading)));
            return Err(objections
                .next()
                .unwrap_or(SourceMismatchReason::QuoteNotFoundInEvent));
        };
        if !self.is_in_time(first) {
            return Err(self
                .objection_to(first, true)
                .unwrap_or(SourceMismatchReason::OutsideTimeWindow));
        }
        // The time matters for one of them only, for a transcript may lack it.
        let objection = relevant
            .iter()
            .filter_map(|reading| self.objection_to(reading, true))
            .find(|reason| *reason != SourceMismatchReason::OutsideTimeWindow);
        if let Some(objection) = objection {
            return Err(objection);
        }
        let stamps: BTreeSet<[u8; 32]> = relevant
            .iter()
            .map(|reading| {
                evidence_stamp(
                    dedupe_key,
                    &reading.content_hash,
                    reading.author_kind,
                    &reading.quoted_spans,
                )
            })
            .collect();
        Ok(Testimony {
            stamp: evidence_stamp_of_all(&stamps),
            readings: relevant,
        })
    }
}

impl Testimony {
    pub(crate) fn reading(&self, event_id: &str) -> Option<&Reading> {
        self.readings
            .iter()
            .find(|reading| reading.event_id == event_id)
    }
}

/// SQL kept `pub(crate)` for §4 M2a `EXPLAIN QUERY PLAN` tests, here and below.
pub(crate) const READINGS_SQL: &str = "
SELECT e.id, e.role, e.author_kind, e.author_basis, e.text,
       e.quoted_spans, e.content_hash, e.occurred_at
FROM events e
WHERE e.provider = ?1
  AND e.dedupe_key = ?2
  AND EXISTS (
      SELECT 1
      FROM session_events se
      JOIN sessions s ON s.id = se.session_id
      WHERE se.event_id = e.id
        AND s.provider = ?1
        AND s.native_session_id = COALESCE(?3, s.native_session_id)
        AND s.project_id IS ?4
  )
ORDER BY e.id
";

/// Whether the message holds the quote as the words of the user, going by all the sessions that the
/// quote may come from.
pub(crate) fn examine_message(
    conn: &Connection,
    origin: &QuoteOrigin<'_>,
    (provider, dedupe_key): (&str, &str),
    quote: Option<&str>,
) -> Result<Result<Testimony, SourceMismatchReason>, StoreError> {
    let source = match origin.source() {
        Ok(source) => source,
        Err(reason) => return Ok(Err(reason)),
    };
    if provider != source.provider {
        return Ok(Err(SourceMismatchReason::ProviderMismatch));
    }
    let mut statement = conn.prepare_cached(READINGS_SQL)?;
    let mut rows = statement.query(params![
        provider,
        dedupe_key,
        source.native_session_id,
        source.project_id
    ])?;
    let mut readings = Vec::new();
    while let Some(row) = rows.next()? {
        readings.push(reading_from_row(row)?);
    }
    if !readings.is_empty() {
        return Ok(source.judge(dedupe_key, readings, quote));
    }
    let Some(session) = source.native_session_id else {
        return Ok(Err(SourceMismatchReason::ProjectMismatch));
    };
    let is_in_session: bool = conn.query_row(
        "SELECT EXISTS (
            SELECT 1
            FROM events e
            JOIN session_events se ON se.event_id = e.id
            JOIN sessions s ON s.id = se.session_id
            WHERE e.provider = ?1 AND e.dedupe_key = ?2
              AND s.provider = ?1 AND s.native_session_id = ?3)",
        params![provider, dedupe_key, session],
        |r| r.get(0),
    )?;
    Ok(Err(if is_in_session {
        SourceMismatchReason::ProjectMismatch
    } else {
        SourceMismatchReason::SessionMismatch
    }))
}

fn reading_from_row(row: &Row<'_>) -> Result<Reading, StoreError> {
    let role: String = row.get(1)?;
    let author_kind: String = row.get(2)?;
    let quoted_spans: String = row.get(5)?;
    Ok(Reading {
        event_id: row.get(0)?,
        role: parse_stored(&role, "events.role")?,
        author_kind: parse_stored(&author_kind, "events.author_kind")?,
        author_basis: row.get(3)?,
        text: row.get(4)?,
        quoted_spans: parse_json(&quoted_spans, "events.quoted_spans")?,
        content_hash: row.get(6)?,
        occurred_at: row.get(7)?,
    })
}

/// The provider and the vendor key of the message that an event is a reading of.
pub(crate) fn message_of_event(
    conn: &Connection,
    event_id: &str,
) -> Result<Option<(String, String)>, StoreError> {
    let message = conn
        .prepare_cached("SELECT provider, dedupe_key FROM events WHERE id = ?1")?
        .query_row(params![event_id], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()?;
    Ok(message)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CandidateSearchResult {
    None,
    /// An event of the only message that will do.
    Unique(String),
    Multiple,
}

pub(crate) const CANDIDATE_EVENTS_WITH_SESSION_SQL: &str = "
SELECT e.id, e.dedupe_key, e.text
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
        AND s.native_session_id = ?5
        AND s.project_id IS ?4
  )
ORDER BY e.occurred_at ASC, e.id ASC
";

pub(crate) const CANDIDATE_EVENTS_BY_PROJECT_SQL: &str = "
SELECT e.id, e.dedupe_key, e.text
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
        AND s.project_id = ?4
  )
ORDER BY e.occurred_at ASC, e.id ASC
";

/// Search the user's messages from the right sessions and time for the quote, up to the second one
/// that has it.
pub(crate) fn find_candidate_events(
    conn: &Connection,
    origin: &QuoteOrigin<'_>,
    quote: Option<&str>,
) -> Result<CandidateSearchResult, StoreError> {
    let Some(quote) = quote.filter(|quote| !normalize_quote(quote).is_empty()) else {
        return Ok(CandidateSearchResult::None);
    };
    let Ok(source) = origin.source() else {
        return Ok(CandidateSearchResult::None);
    };
    let (provider, from_ms, until_ms) = (source.provider, source.from_ms, source.until_ms);
    let project_id = source.project_id;
    let mut statement;
    let mut rows = if let Some(session) = source.native_session_id {
        statement = conn.prepare(CANDIDATE_EVENTS_WITH_SESSION_SQL)?;
        statement.query(params![provider, from_ms, until_ms, project_id, session])?
    } else {
        statement = conn.prepare(CANDIDATE_EVENTS_BY_PROJECT_SQL)?;
        statement.query(params![provider, from_ms, until_ms, project_id])?
    };

    let mut found = CandidateSearchResult::None;
    let mut examined: HashSet<String> = HashSet::new();
    while let Some(row) = rows.next()? {
        let dedupe_key: String = row.get(1)?;
        let text: String = row.get(2)?;
        if examined.contains(&dedupe_key) || locate_quote(&text, quote).is_empty() {
            continue;
        }
        if examine_message(conn, origin, (provider, &dedupe_key), Some(quote))?.is_ok() {
            if found != CandidateSearchResult::None {
                return Ok(CandidateSearchResult::Multiple);
            }
            found = CandidateSearchResult::Unique(row.get(0)?);
        }
        examined.insert(dedupe_key);
    }
    Ok(found)
}

/// Evidence that was once bound to the message, however it was read then.
pub(crate) const BOUND_EVIDENCE_SQL: &str = "
SELECT version_id, ord
FROM memory_evidence
WHERE event_id IN (SELECT id FROM events WHERE provider = ?1 AND dedupe_key = ?2)
  AND source_state <> 'purged'
  AND (version_id, ord) > (?3, ?4)
ORDER BY version_id ASC, ord ASC
LIMIT ?5
";

/// Evidence without a valid binding that the message may prove: the inverse of the two queries for
/// candidate events.
pub(crate) const RETRY_EVIDENCE_SQL: &str = "
SELECT DISTINCT e.version_id, e.ord
FROM events ev
JOIN memory_versions mv
  ON mv.provider = ev.provider
 AND mv.recorded_at >= ev.occurred_at - ?7
 AND mv.recorded_at <= ev.occurred_at + ?6
JOIN memory_evidence e ON e.version_id = mv.id
JOIN memories m ON m.id = mv.memory_id
WHERE ev.provider = ?1
  AND ev.dedupe_key = ?2
  AND ev.role = 'user'
  AND ev.author_kind = 'human'
  AND e.source_state IN ('pending', 'unmatched', 'stale')
  AND (e.version_id, e.ord) > (?3, ?4)
  AND m.archived_at IS NULL
  AND m.superseded_by IS NULL
  AND NOT (m.head_version_id = mv.id AND m.head_state = 'dismissed')
  AND EXISTS (
      SELECT 1
      FROM session_events se
      JOIN sessions s ON s.id = se.session_id
      WHERE se.event_id = ev.id
        AND s.provider = ev.provider
        AND s.native_session_id = COALESCE(mv.native_session_id, s.native_session_id)
        AND s.project_id IS CASE m.scope WHEN 'project' THEN m.project_id
                                         ELSE mv.origin_project_id END
        AND (mv.native_session_id IS NOT NULL OR s.project_id IS NOT NULL)
  )
ORDER BY e.version_id ASC, e.ord ASC
LIMIT ?5
";
