//! Which messages may prove what a memory quotes (§3.9).
//!
//! Finding candidates, checking a binding, and rendering all decide by these rules. They judge a
//! message as a whole, for sessions may read the same message differently: a memory that names its
//! session relies on how that one reads it, any other on how all sessions that it may come from do.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::Arc;

use rusqlite::types::ValueRef;
use rusqlite::{Connection, OptionalExtension, Row, params};
use siltbed_core::claims::is_content_conflict;
use siltbed_core::hash::{EvidenceStampSet, evidence_stamp};
use siltbed_core::ingest::is_author_pending;
use siltbed_core::model::{AuthorKind, QuotedSpan, Scope, TranscriptRole, merge_quoted_spans};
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

/// One distinct reading of a message (deduplicated by individual `evidence_stamp`), sharing a
/// single `Arc<str>` buffer whenever readings have identical text (e.g. differing only in
/// `quoted_spans`), together with merged spans and all matching event IDs (§3.9).
#[derive(Debug, Clone)]
pub(crate) struct Reading {
    pub stamp: [u8; 32],
    pub author_kind: AuthorKind,
    pub text: Arc<str>,
    /// Union of transcript `quoted_spans` and T3 `t3_quoted_spans`.
    pub quoted_spans: Vec<QuotedSpan>,
    /// `(event_id, in_time)` pairs in ascending `event_id` order.
    pub events: Vec<(String, bool)>,
    pub any_in_time: bool,
}

impl Reading {
    /// Preferred event ID when binding to this reading: earliest in-time event, else earliest ID.
    pub(crate) fn preferred_event_id(&self) -> &str {
        self.events
            .iter()
            .find(|(_, in_time)| *in_time)
            .or_else(|| self.events.first())
            .map_or("", |(id, _)| id.as_str())
    }

    #[cfg(test)]
    pub(crate) fn contains_event(&self, event_id: &str) -> bool {
        self.events
            .binary_search_by(|(id, _)| id.as_str().cmp(event_id))
            .is_ok()
    }
}

#[cfg(test)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct StampSetCallStats {
    pub from_stamps_calls: usize,
    pub from_stamps_total_inputs: usize,
    pub stamp_for_calls: usize,
}

#[cfg(test)]
std::thread_local! {
    static STAMP_SET_STATS: std::cell::Cell<StampSetCallStats> =
        const { std::cell::Cell::new(StampSetCallStats {
            from_stamps_calls: 0,
            from_stamps_total_inputs: 0,
            stamp_for_calls: 0,
        }) };
}

#[cfg(test)]
pub(crate) fn take_stamp_set_call_stats() -> StampSetCallStats {
    STAMP_SET_STATS.with(|c| c.replace(StampSetCallStats::default()))
}

fn build_stamp_set(stamps: &BTreeSet<[u8; 32]>) -> EvidenceStampSet {
    #[cfg(test)]
    STAMP_SET_STATS.with(|c| {
        let mut s = c.get();
        s.from_stamps_calls = s.from_stamps_calls.saturating_add(1);
        s.from_stamps_total_inputs = s.from_stamps_total_inputs.saturating_add(stamps.len());
        c.set(s);
    });
    EvidenceStampSet::from_stamps(stamps)
}

/// The readings of a message that a quote was found in, all of them as the words of the user.
#[derive(Debug, Clone)]
pub(crate) struct Testimony {
    /// Never empty. Distinct by `Reading::stamp`; readings with an in-time event come first.
    pub readings: Vec<Reading>,
    /// Precomputed digest over all distinct stamps across `readings` so `stamp_for` is O(1).
    stamp_set: EvidenceStampSet,
}

impl Testimony {
    #[cfg(test)]
    pub(crate) fn reading(&self, event_id: &str) -> Option<&Reading> {
        self.readings
            .iter()
            .find(|reading| reading.contains_event(event_id))
    }

    /// The qualifying reading whose combined stamp matches `stored_stamp`, regardless of which
    /// `event_id` row `memory_evidence` currently points to (§3.9).
    pub(crate) fn reading_matching_stamp(&self, stored_stamp: &[u8]) -> Option<&Reading> {
        self.readings
            .iter()
            .find(|reading| self.stamp_for(reading).as_slice() == stored_stamp)
    }

    /// Evidence stamp when bound to `reading`: O(1) combination of the bound reading and the
    /// precomputed digest of all distinct readings (§3.9).
    pub(crate) fn stamp_for(&self, reading: &Reading) -> [u8; 32] {
        #[cfg(test)]
        STAMP_SET_STATS.with(|c| {
            let mut s = c.get();
            s.stamp_for_calls = s.stamp_for_calls.saturating_add(1);
            c.set(s);
        });
        self.stamp_set.stamp_for(&reading.stamp)
    }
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
    fn is_in_time(&self, occurred_at: Option<i64>) -> bool {
        occurred_at.is_some_and(|at| (self.from_ms..=self.until_ms).contains(&at))
    }

    /// What keeps a reading from being the words of the user that were quoted.
    fn objection_to(
        role: TranscriptRole,
        author_kind: AuthorKind,
        in_time: bool,
        has_quote: bool,
    ) -> Option<SourceMismatchReason> {
        if role != TranscriptRole::User {
            Some(SourceMismatchReason::NotUserRole)
        } else if author_kind != AuthorKind::Human {
            Some(SourceMismatchReason::NotHumanAuthor)
        } else if !in_time {
            Some(SourceMismatchReason::OutsideTimeWindow)
        } else if !has_quote {
            Some(SourceMismatchReason::QuoteNotFoundInEvent)
        } else {
            None
        }
    }
}

/// SQL kept `pub(crate)` for §4 M2a `EXPLAIN QUERY PLAN` tests, here and below.
///
/// Known-session lookup fixes join order with `CROSS JOIN`: resolve the unique
/// `(provider, native_session_id)` session first, then probe `session_events` by primary key.
pub(crate) const READINGS_WITH_SESSION_SQL: &str = "
SELECT e.id, e.role, e.author_kind, e.author_basis, e.text,
       e.quoted_spans, e.t3_quoted_spans, e.content_hash, e.occurred_at
FROM events e
WHERE e.provider = ?1
  AND e.dedupe_key = ?2
  AND EXISTS (
      SELECT 1
      FROM sessions s
      CROSS JOIN session_events se
        ON se.session_id = s.id AND se.event_id = e.id
      WHERE s.provider = ?1
        AND s.native_session_id = ?3
        AND s.project_id IS ?4
  )
ORDER BY e.id
";

/// Unknown-session lookup fixes join order with `CROSS JOIN`: start from `ix_se_event` for the
/// current event, then verify the session by primary key rather than scanning `ix_sessions_project`.
pub(crate) const READINGS_BY_PROJECT_SQL: &str = "
SELECT e.id, e.role, e.author_kind, e.author_basis, e.text,
       e.quoted_spans, e.t3_quoted_spans, e.content_hash, e.occurred_at
FROM events e
WHERE e.provider = ?1
  AND e.dedupe_key = ?2
  AND EXISTS (
      SELECT 1
      FROM session_events se
      CROSS JOIN sessions s ON s.id = se.session_id
      WHERE se.event_id = e.id
        AND s.provider = ?1
        AND s.project_id = ?3
  )
ORDER BY e.id
";

const MESSAGE_IN_SESSION_SQL: &str = "
SELECT EXISTS (
    SELECT 1
    FROM events e
    WHERE e.provider = ?1
      AND e.dedupe_key = ?2
      AND EXISTS (
          SELECT 1
          FROM sessions s
          CROSS JOIN session_events se
            ON se.session_id = s.id AND se.event_id = e.id
          WHERE s.provider = ?1
            AND s.native_session_id = ?3
      )
)
";

/// Incremental state for `examine_message`, deduplicating readings by stamp, sharing one text
/// buffer across identical-text readings (keyed by `content_hash` and verified by equality), and
/// dropping irrelevant or rejected readings immediately (§3.9).
#[derive(Default)]
struct TestimonyBuilder {
    any_row: bool,
    relevant_objection: Option<SourceMismatchReason>,
    fallback_objection: Option<SourceMismatchReason>,
    readings: Vec<Reading>,
    by_stamp: HashMap<[u8; 32], usize>,
    texts_by_hash: HashMap<[u8; 32], Vec<Arc<str>>>,
}

impl TestimonyBuilder {
    fn reject(&mut self, role: TranscriptRole) {
        if self.relevant_objection.is_none() {
            self.relevant_objection = Some(if role == TranscriptRole::User {
                SourceMismatchReason::NotHumanAuthor
            } else {
                SourceMismatchReason::NotUserRole
            });
            self.readings.clear();
            self.by_stamp.clear();
            self.texts_by_hash.clear();
        }
    }

    fn find_shared_text(&self, content_hash: &[u8], text_ref: &str) -> Option<Arc<str>> {
        let hash_key: [u8; 32] = content_hash.try_into().ok()?;
        self.texts_by_hash
            .get(&hash_key)?
            .iter()
            .find(|existing| existing.as_ref() == text_ref)
            .map(Arc::clone)
    }

    fn intern_verified_text(&mut self, content_hash: &[u8], text_ref: &str) -> Arc<str> {
        let shared: Arc<str> = Arc::from(text_ref);
        if let Ok(hash_key) = <[u8; 32]>::try_from(content_hash) {
            self.texts_by_hash
                .entry(hash_key)
                .or_default()
                .push(Arc::clone(&shared));
        }
        shared
    }

    fn ingest_row(
        &mut self,
        row: &Row<'_>,
        source: Source<'_>,
        dedupe_key: &str,
        quote: Option<&str>,
    ) -> Result<(), StoreError> {
        self.any_row = true;
        let event_id: String = row.get(0)?;
        let role: TranscriptRole = parse_stored(row_str(row, 1, "events.role")?, "events.role")?;
        let author_kind: AuthorKind =
            parse_stored(row_str(row, 2, "events.author_kind")?, "events.author_kind")?;
        let author_basis = row_str(row, 3, "events.author_basis")?;
        let text_ref = row_str(row, 4, "events.text")?;
        let quoted_spans_raw = row_str(row, 5, "events.quoted_spans")?;
        let t3_quoted_spans_raw = row_str(row, 6, "events.t3_quoted_spans")?;
        let content_hash = row_blob(row, 7, "events.content_hash")?;
        let occurred_at: Option<i64> = row.get(8)?;
        let in_time = source.is_in_time(occurred_at);

        // A self-contradictory reading rejects the message even if its kept text lacks the quote,
        // because the discarded wording could have been the one quoted (§3.9).
        if is_content_conflict(author_basis) {
            self.reject(role);
            return Ok(());
        }
        if is_author_pending(author_basis) {
            if self.relevant_objection.is_none() && self.fallback_objection.is_none() {
                let has_quote = quote.is_some_and(|q| !locate_quote(text_ref, q).is_empty());
                self.fallback_objection =
                    Source::objection_to(role, author_kind, in_time, has_quote);
            }
            return Ok(());
        }

        let quoted_spans = parse_merged_spans(quoted_spans_raw, t3_quoted_spans_raw)?;
        if self.relevant_objection.is_some() {
            return Ok(());
        }
        if role == TranscriptRole::User && author_kind == AuthorKind::Human {
            let stamp = evidence_stamp(dedupe_key, content_hash, author_kind, &quoted_spans);
            if let Some(existing) = self
                .by_stamp
                .get(&stamp)
                .and_then(|&idx| self.readings.get_mut(idx))
                && existing.text.as_ref() == text_ref
            {
                existing.events.push((event_id, in_time));
                existing.any_in_time |= in_time;
                return Ok(());
            }
            let shared_text = if let Some(existing) = self.find_shared_text(content_hash, text_ref)
            {
                // `texts_by_hash` only stores texts that already passed `locate_quote`.
                existing
            } else {
                let has_quote = quote.is_some_and(|q| !locate_quote(text_ref, q).is_empty());
                if !has_quote {
                    if self.fallback_objection.is_none() {
                        self.fallback_objection =
                            Source::objection_to(role, author_kind, in_time, false);
                    }
                    return Ok(());
                }
                self.intern_verified_text(content_hash, text_ref)
            };
            let idx = self.readings.len();
            self.readings.push(Reading {
                stamp,
                author_kind,
                text: shared_text,
                quoted_spans,
                events: vec![(event_id, in_time)],
                any_in_time: in_time,
            });
            self.by_stamp.entry(stamp).or_insert(idx);
        } else {
            let has_quote = quote.is_some_and(|q| !locate_quote(text_ref, q).is_empty());
            if has_quote {
                self.reject(role);
            } else if self.fallback_objection.is_none() {
                self.fallback_objection = Source::objection_to(role, author_kind, in_time, false);
            }
        }
        Ok(())
    }
}

/// Whether the message holds the quote as the words of the user, going by all the sessions that the
/// quote may come from.
///
/// Evaluates rows incrementally so duplicate readings with the same individual stamp keep only one
/// copy of the text, and irrelevant or rejected readings retain no text at all (§3.9).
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

    let mut statement;
    let mut rows = if let Some(session) = source.native_session_id {
        statement = conn.prepare_cached(READINGS_WITH_SESSION_SQL)?;
        statement.query(params![provider, dedupe_key, session, source.project_id])?
    } else {
        statement = conn.prepare_cached(READINGS_BY_PROJECT_SQL)?;
        statement.query(params![provider, dedupe_key, source.project_id])?
    };

    let mut builder = TestimonyBuilder::default();
    while let Some(row) = rows.next()? {
        builder.ingest_row(row, source, dedupe_key, quote)?;
    }

    if !builder.any_row {
        let Some(session) = source.native_session_id else {
            return Ok(Err(SourceMismatchReason::ProjectMismatch));
        };
        let is_in_session: bool = conn
            .prepare_cached(MESSAGE_IN_SESSION_SQL)?
            .query_row(params![provider, dedupe_key, session], |r| r.get(0))?;
        return Ok(Err(if is_in_session {
            SourceMismatchReason::ProjectMismatch
        } else {
            SourceMismatchReason::SessionMismatch
        }));
    }

    if let Some(objection) = builder.relevant_objection {
        return Ok(Err(objection));
    }
    if builder.readings.is_empty() {
        return Ok(Err(builder
            .fallback_objection
            .unwrap_or(SourceMismatchReason::QuoteNotFoundInEvent)));
    }
    // The time matters for at least one of them only, for another transcript may lack it.
    if !builder.readings.iter().any(|reading| reading.any_in_time) {
        return Ok(Err(SourceMismatchReason::OutsideTimeWindow));
    }
    builder.readings.sort_by(|a, b| {
        (!a.any_in_time)
            .cmp(&(!b.any_in_time))
            .then_with(|| a.preferred_event_id().cmp(b.preferred_event_id()))
    });
    let stamps: BTreeSet<[u8; 32]> = builder
        .readings
        .iter()
        .map(|reading| reading.stamp)
        .collect();
    let stamp_set = build_stamp_set(&stamps);
    Ok(Ok(Testimony {
        readings: builder.readings,
        stamp_set,
    }))
}

fn row_str<'a>(row: &'a Row<'_>, idx: usize, context: &'static str) -> Result<&'a str, StoreError> {
    match row.get_ref(idx)? {
        ValueRef::Text(bytes) => {
            std::str::from_utf8(bytes).map_err(|_| StoreError::CorruptData { context })
        }
        _ => Err(StoreError::CorruptData { context }),
    }
}

fn row_blob<'a>(
    row: &'a Row<'_>,
    idx: usize,
    context: &'static str,
) -> Result<&'a [u8], StoreError> {
    match row.get_ref(idx)? {
        ValueRef::Blob(bytes) => Ok(bytes),
        _ => Err(StoreError::CorruptData { context }),
    }
}

fn parse_merged_spans(
    quoted_spans_raw: &str,
    t3_quoted_spans_raw: &str,
) -> Result<Vec<QuotedSpan>, StoreError> {
    if quoted_spans_raw == "[]" && t3_quoted_spans_raw == "[]" {
        return Ok(Vec::new());
    }
    let mut spans: Vec<QuotedSpan> = if quoted_spans_raw == "[]" {
        Vec::new()
    } else {
        parse_json(quoted_spans_raw, "events.quoted_spans")?
    };
    if t3_quoted_spans_raw != "[]" {
        let t3_spans: Vec<QuotedSpan> = parse_json(t3_quoted_spans_raw, "events.t3_quoted_spans")?;
        spans.extend(t3_spans);
    }
    Ok(merge_quoted_spans(&spans))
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

#[derive(Debug, Clone)]
pub(crate) enum CandidateSearchResult {
    None,
    /// The only qualifying message and its already-examined testimony.
    Unique(Testimony),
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
      FROM sessions s
      CROSS JOIN session_events se
        ON se.session_id = s.id AND se.event_id = e.id
      WHERE s.provider = ?1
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
      CROSS JOIN sessions s ON s.id = se.session_id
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
        statement = conn.prepare_cached(CANDIDATE_EVENTS_WITH_SESSION_SQL)?;
        statement.query(params![provider, from_ms, until_ms, project_id, session])?
    } else {
        statement = conn.prepare_cached(CANDIDATE_EVENTS_BY_PROJECT_SQL)?;
        statement.query(params![provider, from_ms, until_ms, project_id])?
    };

    let mut found: Option<Testimony> = None;
    let mut examined: HashSet<String> = HashSet::new();
    while let Some(row) = rows.next()? {
        let dedupe_key = row_str(row, 1, "events.dedupe_key")?;
        if examined.contains(dedupe_key) {
            continue;
        }
        let text = row_str(row, 2, "events.text")?;
        if locate_quote(text, quote).is_empty() {
            continue;
        }
        let dedupe_key = dedupe_key.to_string();
        if let Ok(testimony) = examine_message(conn, origin, (provider, &dedupe_key), Some(quote))?
        {
            if found.is_some() {
                return Ok(CandidateSearchResult::Multiple);
            }
            found = Some(testimony);
        }
        examined.insert(dedupe_key);
    }
    Ok(match found {
        Some(testimony) => CandidateSearchResult::Unique(testimony),
        None => CandidateSearchResult::None,
    })
}

/// Matched evidence bound to any reading of the message.
pub(crate) const BOUND_EVIDENCE_SQL: &str = "
SELECT e.version_id, e.ord
FROM events ev
CROSS JOIN memory_evidence e ON e.event_id = ev.id
WHERE ev.provider = ?1
  AND ev.dedupe_key = ?2
  AND e.source_state = 'matched'
";

/// Overall timestamp span of qualifying human readings for one message, used to bound
/// `RETRY_EVIDENCE_SQL` via `ix_mv_provider_recorded` once instead of per reading (§3.9).
pub(crate) const MESSAGE_HUMAN_TIME_RANGE_SQL: &str = "
SELECT MIN(occurred_at), MAX(occurred_at)
FROM events INDEXED BY ix_events_key_id
WHERE provider = ?1
  AND dedupe_key = ?2
  AND role = 'user'
  AND author_kind = 'human'
  AND occurred_at IS NOT NULL
";

/// Evidence without a valid binding that the message may prove: scans `ix_mv_provider_recorded`
/// once over the combined message window, filters `source_state` immediately so already-matched
/// rows never touch `events`, and checks message readings via `EXISTS` only for retryable rows.
pub(crate) const RETRY_EVIDENCE_SQL: &str = "
SELECT e.version_id, e.ord
FROM memory_versions mv
CROSS JOIN memory_evidence e ON e.version_id = mv.id
CROSS JOIN memories m ON m.id = mv.memory_id
WHERE mv.provider = ?1
  AND mv.recorded_at >= ?3
  AND mv.recorded_at <= ?4
  AND e.source_state IN ('pending', 'unmatched', 'stale')
  AND m.archived_at IS NULL
  AND m.superseded_by IS NULL
  AND NOT (m.head_version_id = mv.id AND m.head_state = 'dismissed')
  AND EXISTS (
      SELECT 1
      FROM events ev INDEXED BY ix_events_key_id
      WHERE ev.provider = ?1
        AND ev.dedupe_key = ?2
        AND ev.role = 'user'
        AND ev.author_kind = 'human'
        AND ev.occurred_at IS NOT NULL
        AND mv.recorded_at >= ev.occurred_at - ?6
        AND mv.recorded_at <= ev.occurred_at + ?5
        AND (
            (mv.native_session_id IS NOT NULL AND EXISTS (
                SELECT 1
                FROM sessions s
                CROSS JOIN session_events se
                  ON se.session_id = s.id AND se.event_id = ev.id
                WHERE s.provider = ev.provider
                  AND s.native_session_id = mv.native_session_id
                  AND s.project_id IS CASE m.scope WHEN 'project' THEN m.project_id
                                                   ELSE mv.origin_project_id END
            ))
            OR
            (mv.native_session_id IS NULL AND EXISTS (
                SELECT 1
                FROM session_events se
                CROSS JOIN sessions s ON s.id = se.session_id
                WHERE se.event_id = ev.id
                  AND s.provider = ev.provider
                  AND s.project_id IS NOT NULL
                  AND s.project_id = CASE m.scope WHEN 'project' THEN m.project_id
                                                  ELSE mv.origin_project_id END
            ))
        )
  )
";

/// Background reflection counterpart to [`RETRY_EVIDENCE_SQL`]: scans `ix_reflect_outputs_anchor`
/// by `ro.anchor_at` instead of `mv.recorded_at` so stale/unmatched evidence on older reflected
/// sessions is still re-checked whenever its source message changes (`REFLECT_PLAN.md` §10.2).
pub(crate) const RETRY_REFLECT_EVIDENCE_SQL: &str = "
SELECT e.version_id, e.ord
FROM reflect_outputs ro
CROSS JOIN memory_versions mv ON mv.id = ro.version_id
CROSS JOIN memory_evidence e ON e.version_id = mv.id
CROSS JOIN memories m ON m.id = mv.memory_id
WHERE ro.anchor_at >= ?3
  AND ro.anchor_at <= ?4
  AND mv.provider = ?1
  AND e.source_state IN ('pending', 'unmatched', 'stale')
  AND m.archived_at IS NULL
  AND m.superseded_by IS NULL
  AND NOT (m.head_version_id = mv.id AND m.head_state = 'dismissed')
  AND EXISTS (
      SELECT 1
      FROM events ev INDEXED BY ix_events_key_id
      WHERE ev.provider = ?1
        AND ev.dedupe_key = ?2
        AND ev.role = 'user'
        AND ev.author_kind = 'human'
        AND ev.occurred_at IS NOT NULL
        AND ro.anchor_at >= ev.occurred_at - ?6
        AND ro.anchor_at <= ev.occurred_at + ?5
        AND (
            (mv.native_session_id IS NOT NULL AND EXISTS (
                SELECT 1
                FROM sessions s
                CROSS JOIN session_events se
                  ON se.session_id = s.id AND se.event_id = ev.id
                WHERE s.provider = ev.provider
                  AND s.native_session_id = mv.native_session_id
                  AND s.project_id IS CASE m.scope WHEN 'project' THEN m.project_id
                                                   ELSE mv.origin_project_id END
            ))
            OR
            (mv.native_session_id IS NULL AND EXISTS (
                SELECT 1
                FROM session_events se
                CROSS JOIN sessions s ON s.id = se.session_id
                WHERE se.event_id = ev.id
                  AND s.provider = ev.provider
                  AND s.project_id IS NOT NULL
                  AND s.project_id = CASE m.scope WHEN 'project' THEN m.project_id
                                                  ELSE mv.origin_project_id END
            ))
        )
  )
";
