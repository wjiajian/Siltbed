//! Finding memories and conversation events (§3.6).
//!
//! The index only says where to look. What is returned always comes from the truth store, read
//! within one snapshot, so that an index that lags behind can miss results but never return
//! something that was deleted.

mod enumerate;
mod ranked;
mod sharing;

#[cfg(test)]
pub(crate) use ranked::{EVENTS_BY_WORD_SQL, MEMORIES_BY_WORD_SQL, whole_ranking};
pub use sharing::count_events_sharing_text;

use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap};
use std::ops::{ControlFlow, Range};

use rusqlite::{Connection, OptionalExtension, Row, ToSql, params};
use serde_json::json;
pub use siltbed_core::api::search::{
    EventHit, EventSessionRef, MemoryHit, RecallHit, RecallHitItem, RecallOutcome, RecallRequest,
    RecallResult,
};
use siltbed_core::chunk::{effective_event_text, format_memory_index_text, kept_segment_for};
use siltbed_core::ids::{EventId, MemoryId, ProjectId, SessionId, VersionId};
use siltbed_core::ingest::ToolAction;
use siltbed_core::lexical::{Token, tokenize_part_in_bounds};
use siltbed_core::model::{AuthorKind, EffectiveBasis, HeadState, QuotedSpan};
use siltbed_core::own_words::t3_added_ranges;
use siltbed_core::recall::{
    MAX_RECALL_LIMIT, MAX_RECALL_QUERIES, MAX_RECALL_QUERY_CHARS, MAX_SNIPPET_CHARS,
    RecallCursorPosition, RecallInvalidReason, RecallLayer, RecallProjectFilter,
    RecallQueryHashInput, RecallTrustTier, SEMANTIC_MERGE_VERSION, SemanticMergeKey, Snippet,
    decode_recall_cursor, encode_recall_cursor, encode_semantic_recall_cursor, extract_snippet,
    recall_query_hash,
};

use crate::evidence::QuoteOrigin;
use crate::index::IndexStore;
use crate::projects::{collect_project_merge_group, resolve_merged_project};
use crate::queries::load_reverified_verbatim_excerpt;
use crate::truth::{ReadSnapshotGuard, TruthStore};
use crate::vectors::VectorHit;
use crate::{StoreError, parse_json, parse_stored};

fn memory_hit_summary(hit: &MemoryHit) -> Summary {
    let id = hit.memory_id.as_str().to_string();
    Summary {
        result: ResultKey::Memory(id.clone()),
        id,
        version_id: Some(hit.version_id.as_str().to_string()),
        time: hit.recorded_at,
        trust_tier: hit.trust_tier,
    }
}

fn hit_item_id(item: &RecallHitItem) -> &str {
    match item {
        RecallHitItem::Memory(memory) => memory.memory_id.as_str(),
        RecallHitItem::Event(event) => event.event_id.as_str(),
    }
}

const fn hit_item_is_memory(item: &RecallHitItem) -> bool {
    matches!(item, RecallHitItem::Memory(_))
}

/// When it was written or said.
fn hit_item_time(item: &RecallHitItem) -> i64 {
    match item {
        RecallHitItem::Memory(memory) => memory.recorded_at,
        RecallHitItem::Event(event) => event.occurred_at.unwrap_or(event.recorded_at),
    }
}

/// What counts as one result: a memory in whichever version, or a message in whichever way it was
/// read.
#[derive(Clone, PartialEq, Eq, Hash)]
enum ResultKey {
    Memory(String),
    Message(MessageKey),
}

/// What the events have in common that are the same message, read in different ways (§3.8).
#[derive(Clone, PartialEq, Eq, Hash)]
struct MessageKey {
    provider: String,
    dedupe_key: String,
}

/// All that is kept of something that matches until it is known what is on the page. There may be
/// thousands of them, each up to 1 MiB long.
#[derive(Clone)]
struct Summary {
    result: ResultKey,
    /// Of the memory or the event.
    id: String,
    /// Of the version of a memory.
    version_id: Option<String>,
    time: i64,
    trust_tier: RecallTrustTier,
}

impl Summary {
    const fn is_memory(&self) -> bool {
        self.version_id.is_some()
    }
}

/// Precomputed semantic vector candidates and merge identity passed to [`recall_with_semantic`] (§4.6).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SemanticRecallInput<'a> {
    pub spec_id: &'a str,
    pub threshold: f64,
    pub hits: &'a [VectorHit],
}

/// Find what matches the queries, or list the latest without any. Both databases may be read-only.
pub fn recall(
    truth: &TruthStore,
    index: &IndexStore,
    req: &RecallRequest,
    now_ms: i64,
) -> Result<RecallOutcome, StoreError> {
    recall_with_semantic(truth, index, req, now_ms, None)
}

/// Same as [`recall`], optionally merging precomputed semantic vector candidates (§4.6).
///
/// When `semantic` is `None`, follows the exact keyword-only code path and cursor format.
pub fn recall_with_semantic(
    truth: &TruthStore,
    index: &IndexStore,
    req: &RecallRequest,
    now_ms: i64,
    semantic: Option<SemanticRecallInput<'_>>,
) -> Result<RecallOutcome, StoreError> {
    if let Err(reason) = check_request_bounds(req) {
        return Ok(RecallOutcome::InvalidRequest(reason));
    }

    let expect_search = !req.queries.is_empty();
    let kw_input = RecallQueryHashInput {
        queries: &req.queries,
        layer: req.layer,
        projects: &req.projects,
        after: req.after,
        before: req.before,
        as_of: req.as_of,
        include_human_only_states: req.include_human_only_states,
        exclude_session: req.exclude_session.as_ref(),
        semantic: None,
    };
    let kw_hash = recall_query_hash(&kw_input);

    let sem_input = semantic.filter(|_| expect_search);
    let sem_hash = sem_input.map(|sem| {
        recall_query_hash(&RecallQueryHashInput {
            semantic: Some(SemanticMergeKey {
                spec_id: sem.spec_id,
                threshold: sem.threshold,
                merge_version: SEMANTIC_MERGE_VERSION,
            }),
            ..kw_input
        })
    });

    let (cursor, use_semantic, active_hash) = match req.cursor.as_deref() {
        None => match (sem_input, sem_hash) {
            (Some(_), Some(sh)) => (None, true, sh),
            _ => (None, false, kw_hash),
        },
        Some(cursor_str) => match decode_recall_cursor(cursor_str, &kw_hash, expect_search) {
            Ok(pos) => {
                // Keyword-only cursor: keep subsequent pages keyword-only even if semantic is ready (§4.6).
                (Some(pos), false, kw_hash)
            }
            Err(RecallInvalidReason::CursorQueryMismatch) => match (sem_input, sem_hash) {
                (Some(_), Some(sh)) => match decode_recall_cursor(cursor_str, &sh, expect_search) {
                    Ok(pos) => (Some(pos), true, sh),
                    Err(reason) => return Ok(RecallOutcome::InvalidRequest(reason)),
                },
                _ => {
                    return Ok(RecallOutcome::InvalidRequest(
                        RecallInvalidReason::CursorQueryMismatch,
                    ));
                }
            },
            Err(reason) => return Ok(RecallOutcome::InvalidRequest(reason)),
        },
    };

    // A read-only connection cannot create the table inside a transaction.
    let index_conn = index.opened()?;
    ranked::create_vocabulary_table(index_conn)?;
    let _truth_snapshot = ReadSnapshotGuard::begin(truth.connection())?;
    index.verify_matches_truth_identity(truth)?;
    let _index_snapshot = ReadSnapshotGuard::begin(index_conn)?;

    let search = Search::new(truth.connection(), index_conn, req, now_ms)?;
    let (mut page, match_quality) = if expect_search {
        let semantic_hits = use_semantic.then(|| sem_input.map(|s| s.hits)).flatten();
        let (page, quality) = ranked::best_matches(&search, cursor.as_ref(), semantic_hits)?;
        (page, Some(quality))
    } else {
        (enumerate::latest(&search, cursor.as_ref())?, None)
    };
    search.reverify_page_verbatim_hits(&mut page.hits)?;
    let project_id = match &req.projects {
        RecallProjectFilter::Only(pid) => Some(pid.clone()),
        RecallProjectFilter::GlobalOnly | RecallProjectFilter::All => None,
    };
    let next_cursor = page.next.map(|next| {
        if use_semantic {
            encode_semantic_recall_cursor(&active_hash, &next)
        } else {
            encode_recall_cursor(&active_hash, &next)
        }
    });
    let semantic_flag = sem_input.map(|_| use_semantic);
    Ok(RecallOutcome::Ok(RecallResult {
        hits: page.hits,
        match_quality,
        next_cursor,
        index_lag: truth.max_change_seq()?.saturating_sub(index.applied_seq()?),
        project_id,
        semantic: semantic_flag,
    }))
}

fn check_request_bounds(req: &RecallRequest) -> Result<(), RecallInvalidReason> {
    let is_too_long = |query: &String| query.chars().count() > MAX_RECALL_QUERY_CHARS;
    if req.queries.len() > MAX_RECALL_QUERIES {
        return Err(RecallInvalidReason::TooManyQueries);
    }
    if req.queries.iter().any(is_too_long) {
        return Err(RecallInvalidReason::QueryTooLong);
    }
    if !(1..=MAX_RECALL_LIMIT).contains(&req.limit) {
        return Err(RecallInvalidReason::InvalidLimit);
    }
    Ok(())
}

/// Some of the results, and where to go on if there are more.
struct Page {
    hits: Vec<RecallHit>,
    next: Option<RecallCursorPosition>,
}

/// A request, and the state of both databases that it is answered from.
struct Search<'a> {
    truth: &'a Connection,
    index: &'a Connection,
    req: &'a RecallRequest,
    /// The IDs of the projects asked for as a JSON array, or `None` for all. Global memories
    /// always count as well.
    projects: Option<String>,
    /// The ID of the session that the request leaves out, if there is one.
    excluded_session: Option<String>,
    /// The messages looked at so far, and whether they are left out with that session. Without
    /// this, finding a message in each of the ways it was read would read all of them each time.
    excluded: RefCell<HashMap<MessageKey, bool>>,
    now_ms: i64,
}

/// Picks what to show of the bytes `part` within kept-segment `bounds` of `text`. `None` is their
/// beginning.
type Pick<'p> = dyn Fn(&str, Range<usize>, Range<usize>) -> Option<Range<usize>> + 'p;

/// An event with its whole text.
struct EventText {
    summary: Summary,
    text: Text,
}

/// A text whose parts can be read without going through all of it: an event of 1 MiB stands behind
/// a thousand documents of the index.
struct Text {
    raw: String,
    /// Where every [`Text::MARKED`]th character starts.
    marks: Vec<usize>,
    total_chars: usize,
    /// Merged, sorted, non-overlapping removed char ranges (T3 wrappers, §16.2).
    removed: Vec<Range<usize>>,
}

impl Text {
    const MARKED: usize = 1024;

    fn new(raw: String) -> Self {
        Self::with_removed(raw, Vec::new())
    }

    fn with_removed(raw: String, removed: Vec<Range<usize>>) -> Self {
        let mut marks = Vec::new();
        let mut total_chars = 0usize;
        for (idx, (start, _)) in raw.char_indices().enumerate() {
            if idx % Self::MARKED == 0 {
                marks.push(start);
            }
            total_chars = idx + 1;
        }
        Self {
            raw,
            marks,
            total_chars,
            removed,
        }
    }

    fn len(&self) -> usize {
        self.raw.len()
    }

    /// Byte offset of character `at` (clamped to `self.raw.len()`), in O(MARKED).
    fn byte_at(&self, at: usize) -> usize {
        let Some(&mark) = self.marks.get(at / Self::MARKED) else {
            return self.len();
        };
        let rest = skip_chars(&self.raw[mark..], at % Self::MARKED);
        self.len() - rest.len()
    }

    /// The bytes of the characters `range`, as far as there are any.
    fn bytes_of(&self, range: &Range<usize>) -> Range<usize> {
        let start = self.byte_at(range.start);
        let end = if range.end <= range.start {
            start
        } else {
            self.byte_at(range.end)
        };
        start..end
    }

    fn segment_chars_for(&self, range: &Range<usize>) -> Option<Range<usize>> {
        let clamped_start = range.start.min(self.total_chars);
        let clamped_end = range.end.min(self.total_chars).max(clamped_start);
        kept_segment_for(
            &self.removed,
            self.total_chars,
            &(clamped_start..clamped_end),
        )
    }

    /// Tokenize `range` using the exact same kept-segment boundary rules as `index_render` (§16.2).
    fn tokenize_part(&self, range: &Range<usize>) -> Vec<Token> {
        let part = self.bytes_of(range);
        let Some(seg) = self.segment_chars_for(range) else {
            return Vec::new();
        };
        let bounds = self.bytes_of(&seg);
        tokenize_part_in_bounds(&self.raw, bounds, part)
    }

    /// First non-whitespace kept segment outside `self.removed`, or `None` when nothing remains
    /// (§16.2 queryless "recent" list).
    fn first_kept_segment(&self) -> Option<Range<usize>> {
        if self.removed.is_empty() {
            return Some(0..self.total_chars);
        }
        let mut cursor = 0usize;
        for rem in &self.removed {
            let gap_end = rem.start.min(self.total_chars);
            if cursor < gap_end {
                let gap = cursor..gap_end;
                let bytes = self.bytes_of(&gap);
                if !self.raw[bytes].trim().is_empty() {
                    return Some(gap);
                }
            }
            cursor = cursor.max(rem.end.min(self.total_chars));
        }
        if cursor < self.total_chars {
            let gap = cursor..self.total_chars;
            let bytes = self.bytes_of(&gap);
            if !self.raw[bytes].trim().is_empty() {
                return Some(gap);
            }
        }
        None
    }

    /// An excerpt from the characters `range`.
    fn excerpt(&self, range: &Range<usize>, pick: &Pick) -> Snippet {
        let part = self.bytes_of(range);
        let bounds = self
            .segment_chars_for(range)
            .map_or_else(|| part.clone(), |seg| self.bytes_of(&seg));
        let shown = pick(&self.raw, bounds, part.clone());
        let shown = shown.map(|bytes| bytes.start - part.start..bytes.end - part.start);
        let mut excerpt = extract_snippet(&self.raw[part], shown, MAX_SNIPPET_CHARS);
        excerpt.char_start += range.start;
        excerpt.char_end += range.start;
        excerpt
    }
}

/// The part of a memory that a result is about: it is one document, whatever its length.
const WHOLE_TEXT: Range<usize> = 0..usize::MAX;

fn skip_chars(text: &str, count: usize) -> &str {
    let start = text.char_indices().nth(count);
    start.map_or("", |(start, _)| &text[start..])
}

/// Everything the request asks of a version of a memory.
const MEMORIES_SQL: &str = concat!(
    "
SELECT m.id, v.id AS version_id, m.scope, m.project_id, m.lifecycle, m.head_state,
       m.superseded_by, m.pinned_at, m.archived_at, v.category, v.stance, v.title, v.body,
       v.supersedes_memory_id, v.recorded_at,
       v.id IS m.effective_version_id AS is_effective, m.effective_basis
FROM memories m
JOIN memory_versions v
  ON v.memory_id = m.id AND v.id IN (m.head_version_id, m.effective_version_id)
WHERE (:projects IS NULL OR m.scope = 'global'
       OR m.project_id IN (SELECT value FROM json_each(:projects)))
  AND (:human_only
       OR (m.archived_at IS NULL AND m.superseded_by IS NULL
           AND (m.head_state <> 'dismissed' OR v.id IS m.effective_version_id)
           AND ",
    crate::reflect::agent_visible_version_sql!(),
    "))
  AND v.recorded_at BETWEEN :from AND :to
  AND (:as_of IS NULL OR v.recorded_at <= :as_of)
  AND (v.valid_from IS NULL OR v.valid_from <= ifnull(:as_of, :now))
  AND (v.valid_to IS NULL OR v.valid_to > ifnull(:as_of, :now))
  AND (v.expires_at IS NULL OR v.expires_at > :now OR :as_of IS NOT NULL)
"
);
const ONE_VERSION: &str = "AND v.id = :version";

/// Everything the request asks of an event, except not to be left out with a session.
const EVENTS_SQL: &str = "
FROM events e
WHERE EXISTS (
        SELECT 1 FROM session_events se JOIN sessions s ON s.id = se.session_id
        WHERE se.event_id = e.id
          AND (:projects IS NULL OR s.project_id IN (SELECT value FROM json_each(:projects))))
  AND COALESCE(e.occurred_at, e.recorded_at) BETWEEN :from AND min(:to, :last)
  AND (:as_of IS NULL OR e.recorded_at <= :as_of)
";

/// Which events to read, and what of them.
struct EventsQuery {
    columns: &'static str,
    condition: &'static str,
}

const ONE_EVENT: EventsQuery = EventsQuery {
    columns: "e.id, e.provider, e.dedupe_key, e.role, e.author_kind, e.text, e.quoted_spans,
              e.t3_quoted_spans, e.actions, e.occurred_at, e.recorded_at",
    condition: "AND e.id = :id",
};

impl EventsQuery {
    fn sql(&self) -> String {
        format!("SELECT {}{EVENTS_SQL}{}", self.columns, self.condition)
    }
}

/// The readings of a message in a session. The join is in this order whatever SQLite expects,
/// because a session may be long.
const IN_SESSION_SQL: &str = "
SELECT e.id
FROM events e CROSS JOIN session_events se ON se.event_id = e.id
WHERE e.provider = ?1 AND e.dedupe_key = ?2 AND se.session_id = ?3
";

/// The statements that look something up by its ID or by that of its message.
#[cfg(test)]
pub(crate) fn lookup_sql() -> [String; 4] {
    [
        format!("{MEMORIES_SQL}{ONE_VERSION}"),
        ONE_EVENT.sql(),
        enumerate::FIRST_READING.sql(),
        IN_SESSION_SQL.to_string(),
    ]
}

/// The statement that goes through all events, latest first.
#[cfg(test)]
pub(crate) fn latest_events_sql() -> String {
    enumerate::LATEST_FIRST.sql()
}

impl<'a> Search<'a> {
    fn new(
        truth: &'a Connection,
        index: &'a Connection,
        req: &'a RecallRequest,
        now_ms: i64,
    ) -> Result<Self, StoreError> {
        let projects = match &req.projects {
            RecallProjectFilter::All => None,
            RecallProjectFilter::GlobalOnly => Some(BTreeSet::new()),
            RecallProjectFilter::Only(id) => Some(project_group(truth, id)?),
        };
        let excluded_session = match &req.exclude_session {
            None => None,
            Some(session) => truth
                .query_row(
                    "SELECT id FROM sessions WHERE provider = ?1 AND native_session_id = ?2",
                    [&session.provider, &session.native_session_id],
                    |row| row.get(0),
                )
                .optional()?,
        };
        Ok(Self {
            truth,
            index,
            req,
            projects: projects.map(|ids| json!(ids).to_string()),
            excluded_session,
            excluded: RefCell::default(),
            now_ms,
        })
    }

    const fn wants_memories(&self) -> bool {
        !matches!(self.req.layer, RecallLayer::Transcripts)
    }

    fn wants_events(&self) -> bool {
        self.req.layer != RecallLayer::Refined && self.projects.as_deref() != Some("[]")
    }

    /// The first and the last moment asked for. If the first is later, there is nothing to find.
    fn time_range(&self) -> (i64, i64) {
        let after = self.req.after.unwrap_or(i64::MIN);
        match self.req.before {
            None => (after, i64::MAX),
            // Nothing is earlier than the first moment there is.
            Some(i64::MIN) => (i64::MAX, i64::MIN),
            Some(before) => (after, before - 1),
        }
    }

    /// Go through the versions of memories that the request asks for, one at a time: together
    /// they may be large.
    fn for_each_memory(&self, handle: impl FnMut(MemoryHit, String)) -> Result<(), StoreError> {
        self.read_memories(None, handle)
    }

    /// A version of a memory with its text, if the request asks for it.
    fn memory(&self, version_id: &str) -> Result<Option<(MemoryHit, String)>, StoreError> {
        let mut found = None;
        self.read_memories(Some(version_id), |memory, text| {
            found = Some((memory, text));
        })?;
        Ok(found)
    }

    fn read_memories(
        &self,
        version_id: Option<&str>,
        mut handle: impl FnMut(MemoryHit, String),
    ) -> Result<(), StoreError> {
        let (from, to) = self.time_range();
        let mut params: Vec<(&str, &dyn ToSql)> = vec![
            (":projects", &self.projects),
            (":human_only", &self.req.include_human_only_states),
            (":from", &from),
            (":to", &to),
            (":as_of", &self.req.as_of),
            (":now", &self.now_ms),
        ];
        let mut sql = MEMORIES_SQL.to_string();
        if version_id.is_some() {
            sql.push_str(ONE_VERSION);
            params.push((":version", &version_id));
        }
        let mut statement = self.truth.prepare_cached(&sql)?;
        let mut rows = statement.query(params.as_slice())?;
        while let Some(row) = rows.next()? {
            let (memory, text) = read_memory(row)?;
            handle(memory, text);
        }
        Ok(())
    }

    /// An event, if the request asks for it.
    fn event<T>(
        &self,
        id: &str,
        read: impl Fn(&Row) -> Result<T, StoreError>,
    ) -> Result<Option<T>, StoreError> {
        let mut event = None;
        self.for_each_event(&ONE_EVENT, i64::MAX, &[(":id", &id)], |row| {
            if !self.is_excluded(&message_of(row)?)? {
                event = Some(read(row)?);
            }
            Ok(ControlFlow::Break(()))
        })?;
        Ok(event)
    }

    /// Whether a message was said in the session that the request leaves out. Whoever asks knows
    /// it already then, however another session read it.
    fn is_excluded(&self, message: &MessageKey) -> Result<bool, StoreError> {
        let Some(session) = &self.excluded_session else {
            return Ok(false);
        };
        if let Some(is_excluded) = self.excluded.borrow().get(message) {
            return Ok(*is_excluded);
        }
        let mut statement = self.truth.prepare_cached(IN_SESSION_SQL)?;
        let is_excluded = statement.exists([&message.provider, &message.dedupe_key, session])?;
        self.excluded
            .borrow_mut()
            .insert(message.clone(), is_excluded);
        Ok(is_excluded)
    }

    /// Read again what was found before in the same snapshot, to show the part `focus` of it.
    fn read_again(
        &self,
        summary: &Summary,
        focus: &Range<usize>,
        pick: &Pick,
    ) -> Result<RecallHitItem, StoreError> {
        let found = if let Some(version_id) = &summary.version_id {
            self.memory(version_id)?.map(|(mut memory, text)| {
                memory.snippet = Text::new(text).excerpt(focus, pick);
                RecallHitItem::Memory(memory)
            })
        } else {
            self.event(&summary.id, |row| self.read_event(row, focus, pick))?
        };
        found.ok_or(StoreError::CorruptData {
            context: "recall.read_again",
        })
    }

    /// Go through the events until `last` that the request asks for, until `handle` has enough.
    /// Those that are left out with a session are still among them.
    fn for_each_event(
        &self,
        query: &EventsQuery,
        last: i64,
        more_params: &[(&str, &dyn ToSql)],
        mut handle: impl FnMut(&Row) -> Result<ControlFlow<()>, StoreError>,
    ) -> Result<(), StoreError> {
        let (from, to) = self.time_range();
        let mut params: Vec<(&str, &dyn ToSql)> = vec![
            (":projects", &self.projects),
            (":from", &from),
            (":to", &to),
            (":last", &last),
            (":as_of", &self.req.as_of),
        ];
        params.extend_from_slice(more_params);
        let mut statement = self.truth.prepare_cached(&query.sql())?;
        let mut rows = statement.query(params.as_slice())?;
        while let Some(row) = rows.next()? {
            if handle(row)?.is_break() {
                break;
            }
        }
        Ok(())
    }

    fn read_event(
        &self,
        row: &Row,
        focus: &Range<usize>,
        pick: &Pick,
    ) -> Result<RecallHitItem, StoreError> {
        let EventText { summary, text } = read_event_text(row)?;
        Ok(RecallHitItem::Event(EventHit {
            sessions: self.sessions_of(&summary.id)?,
            event_id: EventId::from_raw(summary.id),
            role: parse_stored(&row.get::<_, String>("role")?, "events.role")?,
            author_kind: author_of(row)?,
            occurred_at: row.get("occurred_at")?,
            recorded_at: row.get("recorded_at")?,
            snippet: text.excerpt(focus, pick),
        }))
    }

    /// Read an event for the queryless "recent" list, starting from the first kept non-whitespace
    /// segment without crossing into removed T3 ranges, or falling back to char 0 when nothing
    /// remains (§16.2).
    fn read_event_latest(&self, row: &Row) -> Result<RecallHitItem, StoreError> {
        let EventText { summary, text } = read_event_text(row)?;
        // One character more than fits tells whether the last word is complete.
        let focus = match text.first_kept_segment() {
            Some(seg) => seg.start..seg.end.min(seg.start.saturating_add(MAX_SNIPPET_CHARS + 1)),
            None => 0..MAX_SNIPPET_CHARS + 1,
        };
        Ok(RecallHitItem::Event(EventHit {
            sessions: self.sessions_of(&summary.id)?,
            event_id: EventId::from_raw(summary.id),
            role: parse_stored(&row.get::<_, String>("role")?, "events.role")?,
            author_kind: author_of(row)?,
            occurred_at: row.get("occurred_at")?,
            recorded_at: row.get("recorded_at")?,
            snippet: text.excerpt(&focus, &|_, _, _| None),
        }))
    }

    /// The sessions of an event, as far as they belong to the projects asked for.
    fn sessions_of(&self, event_id: &str) -> Result<Vec<EventSessionRef>, StoreError> {
        let mut statement = self.truth.prepare_cached(
            "SELECT s.id, s.provider, s.native_session_id, s.project_id, se.ordinal
             FROM session_events se
             JOIN sessions s ON s.id = se.session_id
             WHERE se.event_id = ?1
               AND (?2 IS NULL OR s.project_id IN (SELECT value FROM json_each(?2)))
             ORDER BY s.id",
        )?;
        let sessions = statement.query_map(params![event_id, self.projects], |row| {
            Ok(EventSessionRef {
                session_id: SessionId::from_raw(row.get::<_, String>(0)?),
                provider: row.get(1)?,
                native_session_id: row.get(2)?,
                project_id: row.get::<_, Option<String>>(3)?.map(ProjectId::from_raw),
                ordinal: row.get(4)?,
            })
        })?;
        Ok(sessions.collect::<Result<_, _>>()?)
    }

    /// Re-verify live evidence for `human_verbatim` memories on the final returned page inside
    /// the active truth-store read snapshot (§3.6, §3.9). Leaves ranking, scores, cursor, and hit
    /// set untouched so off-page candidates are never verified and pagination stays stable.
    fn reverify_page_verbatim_hits(&self, hits: &mut [RecallHit]) -> Result<(), StoreError> {
        for hit in hits {
            let RecallHitItem::Memory(memory) = &mut hit.item else {
                continue;
            };
            if memory.effective_basis != Some(EffectiveBasis::HumanVerbatim) {
                continue;
            }
            let (origin_project_id, provider, native_session_id): (
                Option<String>,
                Option<String>,
                Option<String>,
            ) = self
                .truth
                .prepare_cached(
                    "SELECT origin_project_id, provider, native_session_id
                     FROM memory_versions
                     WHERE id = ?1",
                )?
                .query_row([memory.version_id.as_str()], |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?))
                })?;
            let anchor_at =
                crate::reflect::load_reflect_anchor_at(self.truth, memory.version_id.as_str())?
                    .unwrap_or(memory.recorded_at);
            let origin = QuoteOrigin {
                scope: memory.scope,
                project_id: memory.project_id.as_ref().map(ProjectId::as_str),
                origin_project_id: origin_project_id.as_deref(),
                provider: provider.as_deref(),
                native_session_id: native_session_id.as_deref(),
                recorded_at: anchor_at,
            };
            if load_reverified_verbatim_excerpt(self.truth, memory.version_id.as_str(), &origin)?
                .is_none()
            {
                memory.effective_basis = None;
                memory.trust_tier = RecallTrustTier::Proposed;
            }
        }
        Ok(())
    }
}

fn read_event_text(row: &Row) -> Result<EventText, StoreError> {
    let occurred_at: Option<i64> = row.get("occurred_at")?;
    let recorded_at: i64 = row.get("recorded_at")?;
    let actions: Vec<ToolAction> = parse_json(&row.get::<_, String>("actions")?, "events.actions")?;
    let raw_text: String = row.get("text")?;
    let text = if raw_text.trim().is_empty() {
        Text::new(effective_event_text(&raw_text, &actions).into_owned())
    } else {
        let quoted_spans: Vec<QuotedSpan> = parse_json(
            &row.get::<_, String>("quoted_spans")?,
            "events.quoted_spans",
        )?;
        let t3_quoted_spans: Vec<QuotedSpan> = parse_json(
            &row.get::<_, String>("t3_quoted_spans")?,
            "events.t3_quoted_spans",
        )?;
        let removed = t3_added_ranges(&raw_text, &quoted_spans, &t3_quoted_spans);
        Text::with_removed(raw_text, removed)
    };
    Ok(EventText {
        summary: Summary {
            result: ResultKey::Message(message_of(row)?),
            id: row.get("id")?,
            version_id: None,
            time: occurred_at.unwrap_or(recorded_at),
            trust_tier: RecallTrustTier::for_event_author(author_of(row)?),
        },
        text,
    })
}

fn message_of(event: &Row) -> Result<MessageKey, StoreError> {
    Ok(MessageKey {
        provider: event.get("provider")?,
        dedupe_key: event.get("dedupe_key")?,
    })
}

fn author_of(event: &Row) -> Result<AuthorKind, StoreError> {
    parse_stored(
        &event.get::<_, String>("author_kind")?,
        "events.author_kind",
    )
}

/// The project with everything merged into it. Empty if there is no such project.
fn project_group(truth: &Connection, id: &ProjectId) -> Result<BTreeSet<String>, StoreError> {
    let exists = truth
        .query_row(
            "SELECT 1 FROM projects WHERE id = ?1",
            [id.as_str()],
            |_| Ok(()),
        )
        .optional()?;
    if exists.is_none() {
        return Ok(BTreeSet::new());
    }
    collect_project_merge_group(truth, &resolve_merged_project(truth, id.as_str())?)
}

/// A version of a memory, still without a snippet, and its text.
fn read_memory(row: &Row) -> Result<(MemoryHit, String), StoreError> {
    let text_of = |column: &str| row.get::<_, String>(column);
    let id_of = |column: &str| row.get::<_, Option<String>>(column);
    let is_set = |column: &str| row.get::<_, Option<i64>>(column).map(|at| at.is_some());

    let title = text_of("title")?;
    let text = format_memory_index_text(&title, &text_of("body")?);
    let is_effective: bool = row.get("is_effective")?;
    let head_state: HeadState = parse_stored(&text_of("head_state")?, "memories.head_state")?;
    let effective_basis: Option<EffectiveBasis> = id_of("effective_basis")?
        .filter(|_| is_effective)
        .map(|basis| parse_stored(&basis, "memories.effective_basis"))
        .transpose()?;
    let memory = MemoryHit {
        memory_id: MemoryId::from_raw(text_of("id")?),
        version_id: VersionId::from_raw(text_of("version_id")?),
        scope: parse_stored(&text_of("scope")?, "memories.scope")?,
        project_id: id_of("project_id")?.map(ProjectId::from_raw),
        title,
        category: parse_stored(&text_of("category")?, "memory_versions.category")?,
        stance: parse_stored(&text_of("stance")?, "memory_versions.stance")?,
        lifecycle: parse_stored(&text_of("lifecycle")?, "memories.lifecycle")?,
        trust_tier: RecallTrustTier::for_memory_version(is_effective, effective_basis, head_state),
        head_state,
        effective_basis,
        pinned: is_set("pinned_at")?,
        archived: is_set("archived_at")?,
        supersedes_memory_id: id_of("supersedes_memory_id")?.map(MemoryId::from_raw),
        superseded_by: id_of("superseded_by")?.map(MemoryId::from_raw),
        recorded_at: row.get("recorded_at")?,
        snippet: Snippet {
            text: String::new(),
            char_start: 0,
            char_end: 0,
        },
    };
    Ok((memory, text))
}
