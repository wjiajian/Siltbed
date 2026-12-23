//! Finding memories and conversation events (§3.6).
//!
//! The index only says where to look. What is returned always comes from the truth store, read
//! within one snapshot, so that an index that lags behind can miss results but never return
//! something that was deleted.

mod enumerate;
mod ranked;
mod sharing;

#[cfg(test)]
pub(crate) use enumerate::latest_events_sql;
#[cfg(test)]
pub(crate) use ranked::{EVENTS_BY_WORD_SQL, MEMORIES_BY_WORD_SQL, whole_ranking};
pub use sharing::count_events_sharing_text;

use std::collections::BTreeSet;
use std::ops::Range;

use rusqlite::{Connection, OptionalExtension, Row, ToSql, params};
use serde_json::json;
use siltbed_core::chunk::{effective_event_text, format_memory_index_text};
use siltbed_core::ids::{EventId, MemoryId, ProjectId, SessionId, VersionId};
use siltbed_core::ingest::ToolAction;
use siltbed_core::lexical::QueryTerm;
use siltbed_core::model::{
    AuthorKind, Category, EffectiveBasis, HeadState, Lifecycle, MatchQuality, Scope, Stance,
    TranscriptRole,
};
use siltbed_core::recall::{
    ExcludeSession, MAX_RECALL_LIMIT, MAX_RECALL_QUERIES, MAX_RECALL_QUERY_CHARS,
    MAX_SNIPPET_CHARS, RecallCursorPosition, RecallInvalidReason, RecallLayer, RecallProjectFilter,
    RecallQueryHashInput, RecallTrustTier, Snippet, decode_recall_cursor, encode_recall_cursor,
    extract_snippet, recall_query_hash,
};

use crate::index::{IndexStore, read_truth_max_change_seq};
use crate::projects::{collect_project_merge_group, resolve_merged_project};
use crate::truth::{ReadSnapshotGuard, TruthStore};
use crate::{StoreError, parse_json, parse_stored};

const DEFAULT_RECALL_LIMIT: usize = 20;

/// Input specification for [`recall`] (§3.6).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecallRequest {
    pub queries: Vec<String>,
    pub layer: RecallLayer,
    pub projects: RecallProjectFilter,
    pub after: Option<i64>,
    pub before: Option<i64>,
    pub as_of: Option<i64>,
    pub include_human_only_states: bool,
    pub exclude_session: Option<ExcludeSession>,
    pub limit: usize,
    pub cursor: Option<String>,
}

impl Default for RecallRequest {
    fn default() -> Self {
        Self {
            queries: Vec::new(),
            layer: RecallLayer::All,
            projects: RecallProjectFilter::All,
            after: None,
            before: None,
            as_of: None,
            include_human_only_states: false,
            exclude_session: None,
            limit: DEFAULT_RECALL_LIMIT,
            cursor: None,
        }
    }
}

/// Business outcome of [`recall`] (§2, §3.6).
#[derive(Debug, Clone, PartialEq)]
pub enum RecallOutcome {
    Ok(RecallResult),
    InvalidRequest(RecallInvalidReason),
}

/// Successful retrieval or queryless enumeration result (§3.6).
#[derive(Debug, Clone, PartialEq)]
pub struct RecallResult {
    pub hits: Vec<RecallHit>,
    /// `None` when enumerating without queries; `Some(Strong | Weak | None)` for search queries.
    pub match_quality: Option<MatchQuality>,
    pub next_cursor: Option<String>,
    /// `max(change_log.seq) - index.applied_seq()` observed at the query snapshot.
    pub index_lag: i64,
}

/// One scored or enumerated retrieval hit (§3.6).
#[derive(Debug, Clone, PartialEq)]
pub struct RecallHit {
    pub item: RecallHitItem,
    pub score: f64,
    pub coverage: f64,
}

/// Payload of a single `recall` hit (L2 memory or L1 event, §3.6).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecallHitItem {
    Memory(MemoryHit),
    Event(EventHit),
}

/// Re-hydrated L2 memory hit returned by [`recall`] (§3.6).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoryHit {
    pub memory_id: MemoryId,
    pub version_id: VersionId,
    pub scope: Scope,
    pub project_id: Option<ProjectId>,
    pub title: String,
    pub category: Category,
    pub stance: Stance,
    pub lifecycle: Lifecycle,
    pub trust_tier: RecallTrustTier,
    pub head_state: HeadState,
    pub effective_basis: Option<EffectiveBasis>,
    pub pinned: bool,
    pub archived: bool,
    pub supersedes_memory_id: Option<MemoryId>,
    pub superseded_by: Option<MemoryId>,
    pub recorded_at: i64,
    pub snippet: Snippet,
}

/// Session membership metadata attached to an [`EventHit`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventSessionRef {
    pub session_id: SessionId,
    pub provider: String,
    pub native_session_id: String,
    pub project_id: Option<ProjectId>,
    pub ordinal: i64,
}

/// Re-hydrated L1 transcript event hit returned by [`recall`] (§3.6).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventHit {
    pub event_id: EventId,
    pub sessions: Vec<EventSessionRef>,
    pub role: TranscriptRole,
    pub author_kind: AuthorKind,
    pub occurred_at: Option<i64>,
    pub recorded_at: i64,
    pub snippet: Snippet,
}

impl RecallHitItem {
    fn id(&self) -> &str {
        match self {
            Self::Memory(memory) => memory.memory_id.as_str(),
            Self::Event(event) => event.event_id.as_str(),
        }
    }

    const fn is_memory(&self) -> bool {
        matches!(self, Self::Memory(_))
    }

    /// When it was written or said.
    fn time(&self) -> i64 {
        match self {
            Self::Memory(memory) => memory.recorded_at,
            Self::Event(event) => event.occurred_at.unwrap_or(event.recorded_at),
        }
    }

    const fn trust_tier(&self) -> RecallTrustTier {
        match self {
            Self::Memory(memory) => memory.trust_tier,
            Self::Event(event) => RecallTrustTier::for_event_author(event.author_kind),
        }
    }
}

/// Find what matches the queries, or list the latest without any. Both databases may be read-only.
pub fn recall(
    truth: &TruthStore,
    index: &IndexStore,
    req: &RecallRequest,
    now_ms: i64,
) -> Result<RecallOutcome, StoreError> {
    let query_hash = recall_query_hash(&RecallQueryHashInput {
        queries: &req.queries,
        layer: req.layer,
        projects: &req.projects,
        after: req.after,
        before: req.before,
        as_of: req.as_of,
        include_human_only_states: req.include_human_only_states,
        exclude_session: req.exclude_session.as_ref(),
    });
    let cursor = match check_request(req, &query_hash) {
        Ok(cursor) => cursor,
        Err(reason) => return Ok(RecallOutcome::InvalidRequest(reason)),
    };

    // A read-only connection cannot create the table inside a transaction.
    ranked::create_vocabulary_table(index.connection())?;
    let _truth_snapshot = ReadSnapshotGuard::begin(truth.connection())?;
    index.verify_matches_truth_identity(truth)?;
    let _index_snapshot = ReadSnapshotGuard::begin(index.connection())?;

    let search = Search::new(truth.connection(), index.connection(), req, now_ms)?;
    let (page, match_quality) = if req.queries.is_empty() {
        (enumerate::latest(&search, cursor.as_ref())?, None)
    } else {
        let (page, quality) = ranked::best_matches(&search, cursor.as_ref())?;
        (page, Some(quality))
    };
    Ok(RecallOutcome::Ok(RecallResult {
        hits: page.hits,
        match_quality,
        next_cursor: page
            .next
            .map(|next| encode_recall_cursor(&query_hash, &next)),
        index_lag: read_truth_max_change_seq(truth.connection())?
            .saturating_sub(index.applied_seq()?),
    }))
}

fn check_request(
    req: &RecallRequest,
    query_hash: &[u8; 32],
) -> Result<Option<RecallCursorPosition>, RecallInvalidReason> {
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
    req.cursor
        .as_deref()
        .map(|cursor| decode_recall_cursor(cursor, query_hash, !req.queries.is_empty()))
        .transpose()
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
    now_ms: i64,
}

/// A memory or an event as it is in the truth store, and its whole text.
struct Found {
    item: RecallHitItem,
    text: String,
}

/// Everything the request asks of a version of a memory.
const MEMORIES_SQL: &str = "
SELECT m.id, v.id AS version_id, m.scope, m.project_id, m.lifecycle, m.head_state,
       m.superseded_by, m.pinned_at, m.archived_at, v.category, v.stance, v.title, v.body,
       v.supersedes_memory_id, v.recorded_at,
       v.id IS m.effective_version_id AS is_effective, m.effective_basis
FROM memories m
JOIN memory_versions v ON v.id IN (m.head_version_id, m.effective_version_id)
WHERE (:projects IS NULL OR m.scope = 'global'
       OR m.project_id IN (SELECT value FROM json_each(:projects)))
  AND (:human_only
       OR (m.archived_at IS NULL AND m.superseded_by IS NULL
           AND (m.head_state <> 'dismissed' OR v.id IS m.effective_version_id)))
  AND v.recorded_at BETWEEN :from AND :to
  AND (:as_of IS NULL OR v.recorded_at <= :as_of)
  AND (v.valid_from IS NULL OR v.valid_from <= ifnull(:as_of, :now))
  AND (v.valid_to IS NULL OR v.valid_to > ifnull(:as_of, :now))
  AND (v.expires_at IS NULL OR v.expires_at > :now OR :as_of IS NOT NULL)
";

/// Everything the request asks of an event.
const EVENTS_SQL: &str = "
SELECT e.id, e.role, e.author_kind, e.text, e.actions, e.occurred_at, e.recorded_at
FROM events e
WHERE EXISTS (
        SELECT 1 FROM session_events se
        WHERE se.event_id = e.id
          AND (:projects IS NULL OR se.session_id IN (
              SELECT id FROM sessions
              WHERE project_id IN (SELECT value FROM json_each(:projects)))))
  AND NOT EXISTS (
        SELECT 1 FROM session_events se
        WHERE se.event_id = e.id
          AND se.session_id IN (
              SELECT id FROM sessions
              WHERE provider = :excluded_provider AND native_session_id = :excluded_session))
  AND COALESCE(e.occurred_at, e.recorded_at) BETWEEN :from AND :to
  AND (:as_of IS NULL OR e.recorded_at <= :as_of)
";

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
        Ok(Self {
            truth,
            index,
            req,
            projects: projects.map(|ids| json!(ids).to_string()),
            now_ms,
        })
    }

    const fn wants_memories(&self) -> bool {
        !matches!(self.req.layer, RecallLayer::Transcripts)
    }

    fn wants_events(&self) -> bool {
        self.req.layer != RecallLayer::Refined && self.projects.as_deref() != Some("[]")
    }

    /// The first and the last moment asked for.
    fn time_range(&self) -> (i64, i64) {
        let last = |before: i64| before.saturating_sub(1);
        (
            self.req.after.unwrap_or(i64::MIN),
            self.req.before.map_or(i64::MAX, last),
        )
    }

    /// The versions of memories that the request asks for, or one of them if it does.
    fn memories(&self, version_id: Option<&str>) -> Result<Vec<Found>, StoreError> {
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
            sql.push_str("AND v.id = :version");
            params.push((":version", &version_id));
        }
        let mut statement = self.truth.prepare_cached(&sql)?;
        let mut rows = statement.query(params.as_slice())?;
        let mut memories = Vec::new();
        while let Some(row) = rows.next()? {
            memories.push(read_memory(row)?);
        }
        Ok(memories)
    }

    /// The events until `last` that the request asks for and that also meet `condition`.
    fn events(
        &self,
        last: i64,
        condition: &str,
        more_params: &[(&str, &dyn ToSql)],
    ) -> Result<Vec<Found>, StoreError> {
        let (from, to) = self.time_range();
        let to = to.min(last);
        let excluded = self.req.exclude_session.as_ref();
        let excluded_provider = excluded.map(|session| &session.provider);
        let excluded_session = excluded.map(|session| &session.native_session_id);
        let mut params: Vec<(&str, &dyn ToSql)> = vec![
            (":projects", &self.projects),
            (":from", &from),
            (":to", &to),
            (":as_of", &self.req.as_of),
            (":excluded_provider", &excluded_provider),
            (":excluded_session", &excluded_session),
        ];
        params.extend_from_slice(more_params);
        let mut statement = self
            .truth
            .prepare_cached(&format!("{EVENTS_SQL}{condition}"))?;
        let mut rows = statement.query(params.as_slice())?;
        let mut events = Vec::new();
        while let Some(row) = rows.next()? {
            events.push(self.read_event(row)?);
        }
        Ok(events)
    }

    fn read_event(&self, row: &Row) -> Result<Found, StoreError> {
        let id: String = row.get("id")?;
        let actions: Vec<ToolAction> =
            parse_json(&row.get::<_, String>("actions")?, "events.actions")?;
        let text: String = row.get("text")?;
        Ok(Found {
            text: effective_event_text(&text, &actions).into_owned(),
            item: RecallHitItem::Event(EventHit {
                sessions: self.sessions_of(&id)?,
                event_id: EventId::from_raw(id),
                role: parse_stored(&row.get::<_, String>("role")?, "events.role")?,
                author_kind: parse_stored(
                    &row.get::<_, String>("author_kind")?,
                    "events.author_kind",
                )?,
                occurred_at: row.get("occurred_at")?,
                recorded_at: row.get("recorded_at")?,
                snippet: NO_SNIPPET,
            }),
        })
    }

    fn sessions_of(&self, event_id: &str) -> Result<Vec<EventSessionRef>, StoreError> {
        let mut statement = self.truth.prepare_cached(
            "SELECT s.id, s.provider, s.native_session_id, s.project_id, se.ordinal
             FROM session_events se
             JOIN sessions s ON s.id = se.session_id
             WHERE se.event_id = ?1
             ORDER BY s.id",
        )?;
        let sessions = statement.query_map(params![event_id], |row| {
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

/// Stands in until it is known which part of the text to show.
const NO_SNIPPET: Snippet = Snippet {
    text: String::new(),
    char_start: 0,
    char_end: 0,
};

fn read_memory(row: &Row) -> Result<Found, StoreError> {
    let text_of = |column: &str| row.get::<_, String>(column);
    let id_of = |column: &str| row.get::<_, Option<String>>(column);
    let is_set = |column: &str| row.get::<_, Option<i64>>(column).map(|at| at.is_some());

    let title = text_of("title")?;
    let is_effective: bool = row.get("is_effective")?;
    let head_state: HeadState = parse_stored(&text_of("head_state")?, "memories.head_state")?;
    let effective_basis: Option<EffectiveBasis> = id_of("effective_basis")?
        .filter(|_| is_effective)
        .map(|basis| parse_stored(&basis, "memories.effective_basis"))
        .transpose()?;
    Ok(Found {
        text: format_memory_index_text(&title, &text_of("body")?),
        item: RecallHitItem::Memory(MemoryHit {
            memory_id: MemoryId::from_raw(text_of("id")?),
            version_id: VersionId::from_raw(text_of("version_id")?),
            scope: parse_stored(&text_of("scope")?, "memories.scope")?,
            project_id: id_of("project_id")?.map(ProjectId::from_raw),
            title,
            category: parse_stored(&text_of("category")?, "memory_versions.category")?,
            stance: parse_stored(&text_of("stance")?, "memory_versions.stance")?,
            lifecycle: parse_stored(&text_of("lifecycle")?, "memories.lifecycle")?,
            trust_tier: RecallTrustTier::for_memory_version(
                is_effective,
                effective_basis,
                head_state,
            ),
            head_state,
            effective_basis,
            pinned: is_set("pinned_at")?,
            archived: is_set("archived_at")?,
            supersedes_memory_id: id_of("supersedes_memory_id")?.map(MemoryId::from_raw),
            superseded_by: id_of("superseded_by")?.map(MemoryId::from_raw),
            recorded_at: row.get("recorded_at")?,
            snippet: NO_SNIPPET,
        }),
    })
}

impl Found {
    fn chars(&self) -> Range<usize> {
        0..self.text.chars().count()
    }

    /// Show the part of `focus` around the first of `terms` that it contains.
    fn to_hit(&self, focus: Range<usize>, terms: &[QueryTerm]) -> RecallHitItem {
        let excerpt = extract_snippet(&self.text, focus.start, focus.end, terms, MAX_SNIPPET_CHARS);
        let mut item = self.item.clone();
        match &mut item {
            RecallHitItem::Memory(memory) => memory.snippet = excerpt,
            RecallHitItem::Event(event) => event.snippet = excerpt,
        }
        item
    }
}
