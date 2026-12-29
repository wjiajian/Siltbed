//! Read-only truth-store queries for Phase 3 D2: `sessions`, `session_events`, and
//! `session_memories` (§13).
//!
//! Every public method runs inside a single `DEFERRED` read snapshot, enforces the 1 MiB soft
//! JSON page budget (always returning at least one item when any match), and avoids full-table
//! scans of `events` text.

use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};

use rusqlite::{Connection, OptionalExtension, Row, params};
use siltbed_core::api::human::{
    HumanSessionEventsRequest, HumanSessionMemoriesRequest, HumanSessionsRequest,
    HumanSessionsResponse, MemoryListCursor, MemoryProjectFilter, SessionEventItem,
    SessionEventsOutcome, SessionEventsPage, SessionEventsPosition, SessionListCursor,
    SessionListItem, SessionMemoriesOutcome, SessionMemoriesPage, SessionMemoryEffectiveBody,
    SessionMemoryEvidence, SessionMemoryItem, SessionMemoryPlacement, SessionParentFilter,
    SessionTitleSource,
};
use siltbed_core::api::limits::{
    DEFAULT_SESSION_EVENTS_LIMIT, DEFAULT_SESSION_MEMORIES_LIMIT, DEFAULT_SESSIONS_LIMIT,
    MAX_SESSION_EVENT_CHARS, MAX_SESSION_EVENTS_LIMIT, MAX_SESSION_MEMORIES_LIMIT,
    MAX_SESSION_TITLE_FALLBACK_CHARS, MAX_SESSIONS_LIMIT, SESSION_EVENTS_PAGE_BYTES,
    SESSION_MEMORIES_PAGE_BYTES, SESSIONS_PAGE_BYTES,
};
use siltbed_core::api::memory::{PendingReviewFilter, PendingReviewItem};
use siltbed_core::ids::{EventId, ProjectId, SessionId, VersionId};
use siltbed_core::model::{AuthorKind, QuotedSpan, SourceState, TranscriptRole};
use siltbed_core::own_words::{TitleSource, extract_own_words, extract_title_source};

use crate::open::slice_event_text;
use crate::queries::{
    PendingMemoryTargets, RawMemoryListRow, hydrate_memory_list_item,
    load_all_pending_targets_in_snapshot, load_review_item_if_pending, load_version_evidence,
};
use crate::truth::{ReadSnapshotGuard, TruthStore};
use crate::{StoreError, parse_json, parse_stored};

pub(crate) const SESSION_BY_ID_SQL: &str = "
SELECT id, provider, native_session_id, project_id, parent_session_id,
       title, started_at, last_event_at, text_purged_at
FROM sessions
WHERE id = ?1
";

pub(crate) const SESSIONS_BY_PROJECT_SQL: &str = "
SELECT id, provider, native_session_id, project_id, parent_session_id,
       title, started_at, last_event_at, text_purged_at
FROM sessions
WHERE project_id = ?1
";

pub(crate) const SESSIONS_GLOBAL_SQL: &str = "
SELECT id, provider, native_session_id, project_id, parent_session_id,
       title, started_at, last_event_at, text_purged_at
FROM sessions
WHERE project_id IS NULL
";

pub(crate) const SESSIONS_ALL_SQL: &str = "
SELECT id, provider, native_session_id, project_id, parent_session_id,
       title, started_at, last_event_at, text_purged_at
FROM sessions
";

pub(crate) const SESSION_DIRECT_CHILD_COUNT_SQL: &str = "
SELECT COUNT(*)
FROM sessions
WHERE parent_session_id = ?1 AND parent_session_id IS NOT NULL
";

pub(crate) const SESSION_EVENT_COUNTS_SQL: &str = "
SELECT COUNT(*),
       COALESCE(SUM(CASE WHEN e.role = 'user' AND e.author_kind = 'human' THEN 1 ELSE 0 END), 0)
FROM session_events se
JOIN events e ON e.id = se.event_id
WHERE se.session_id = ?1
";

pub(crate) const SESSION_FIRST_HUMAN_TEXT_SQL: &str = "
SELECT e.text, e.quoted_spans, e.t3_quoted_spans
FROM session_events se
JOIN events e ON e.id = se.event_id
WHERE se.session_id = ?1
  AND e.role = 'user'
  AND e.author_kind = 'human'
ORDER BY se.ordinal ASC, se.event_id ASC
";

pub(crate) const SESSION_BELONGING_VERSIONS_SUBMITTED_SQL: &str = "
SELECT mv.memory_id, mv.id, mv.recorded_at
FROM memory_versions mv
WHERE mv.provider = ?1 AND mv.native_session_id = ?2
";

pub(crate) const SESSION_BELONGING_VERSIONS_EVIDENCE_SQL: &str = "
SELECT DISTINCT mv.memory_id, mv.id, mv.recorded_at
FROM session_events se
JOIN memory_evidence e ON e.event_id = se.event_id
JOIN memory_versions mv ON mv.id = e.version_id
WHERE se.session_id = ?1
";

pub(crate) const SESSION_EVENT_SINGLE_SQL: &str = "
SELECT e.id, se.ordinal, e.role, e.author_kind, e.occurred_at, e.text, se.inherited,
       e.quoted_spans, e.t3_quoted_spans
FROM session_events se
JOIN events e ON e.id = se.event_id
WHERE se.session_id = ?1 AND se.event_id = ?2
";

pub(crate) const SESSION_EVENTS_START_ALL_SQL: &str = "
SELECT e.id, se.ordinal, e.role, e.author_kind, e.occurred_at, e.text, se.inherited,
       e.quoted_spans, e.t3_quoted_spans
FROM session_events se
JOIN events e ON e.id = se.event_id
WHERE se.session_id = ?1
ORDER BY se.ordinal ASC, se.event_id ASC
LIMIT ?2
";

pub(crate) const SESSION_EVENTS_START_HUMAN_SQL: &str = "
SELECT e.id, se.ordinal, e.role, e.author_kind, e.occurred_at, e.text, se.inherited,
       e.quoted_spans, e.t3_quoted_spans
FROM session_events se
JOIN events e ON e.id = se.event_id
WHERE se.session_id = ?1
  AND e.role = 'user'
  AND e.author_kind = 'human'
ORDER BY se.ordinal ASC, se.event_id ASC
LIMIT ?2
";

pub(crate) const SESSION_EVENTS_END_ALL_SQL: &str = "
SELECT e.id, se.ordinal, e.role, e.author_kind, e.occurred_at, e.text, se.inherited,
       e.quoted_spans, e.t3_quoted_spans
FROM session_events se
JOIN events e ON e.id = se.event_id
WHERE se.session_id = ?1
ORDER BY se.ordinal DESC, se.event_id DESC
LIMIT ?2
";

pub(crate) const SESSION_EVENTS_END_HUMAN_SQL: &str = "
SELECT e.id, se.ordinal, e.role, e.author_kind, e.occurred_at, e.text, se.inherited,
       e.quoted_spans, e.t3_quoted_spans
FROM session_events se
JOIN events e ON e.id = se.event_id
WHERE se.session_id = ?1
  AND e.role = 'user'
  AND e.author_kind = 'human'
ORDER BY se.ordinal DESC, se.event_id DESC
LIMIT ?2
";

pub(crate) const SESSION_EVENTS_AFTER_ALL_SQL: &str = "
SELECT e.id, se.ordinal, e.role, e.author_kind, e.occurred_at, e.text, se.inherited,
       e.quoted_spans, e.t3_quoted_spans
FROM session_events se
JOIN events e ON e.id = se.event_id
WHERE se.session_id = ?1
  AND (se.ordinal, se.event_id) > (?2, ?3)
ORDER BY se.ordinal ASC, se.event_id ASC
LIMIT ?4
";

pub(crate) const SESSION_EVENTS_AFTER_HUMAN_SQL: &str = "
SELECT e.id, se.ordinal, e.role, e.author_kind, e.occurred_at, e.text, se.inherited,
       e.quoted_spans, e.t3_quoted_spans
FROM session_events se
JOIN events e ON e.id = se.event_id
WHERE se.session_id = ?1
  AND (se.ordinal, se.event_id) > (?2, ?3)
  AND e.role = 'user'
  AND e.author_kind = 'human'
ORDER BY se.ordinal ASC, se.event_id ASC
LIMIT ?4
";

pub(crate) const SESSION_EVENTS_BEFORE_ALL_SQL: &str = "
SELECT e.id, se.ordinal, e.role, e.author_kind, e.occurred_at, e.text, se.inherited,
       e.quoted_spans, e.t3_quoted_spans
FROM session_events se
JOIN events e ON e.id = se.event_id
WHERE se.session_id = ?1
  AND (se.ordinal, se.event_id) < (?2, ?3)
ORDER BY se.ordinal DESC, se.event_id DESC
LIMIT ?4
";

pub(crate) const SESSION_EVENTS_BEFORE_HUMAN_SQL: &str = "
SELECT e.id, se.ordinal, e.role, e.author_kind, e.occurred_at, e.text, se.inherited,
       e.quoted_spans, e.t3_quoted_spans
FROM session_events se
JOIN events e ON e.id = se.event_id
WHERE se.session_id = ?1
  AND (se.ordinal, se.event_id) < (?2, ?3)
  AND e.role = 'user'
  AND e.author_kind = 'human'
ORDER BY se.ordinal DESC, se.event_id DESC
LIMIT ?4
";

pub(crate) const SESSION_EVENTS_EXISTS_BEFORE_ALL_SQL: &str = "
SELECT 1
FROM session_events se
WHERE se.session_id = ?1
  AND (se.ordinal, se.event_id) < (?2, ?3)
LIMIT 1
";

pub(crate) const SESSION_EVENTS_EXISTS_BEFORE_HUMAN_SQL: &str = "
SELECT 1
FROM session_events se
JOIN events e ON e.id = se.event_id
WHERE se.session_id = ?1
  AND (se.ordinal, se.event_id) < (?2, ?3)
  AND e.role = 'user'
  AND e.author_kind = 'human'
LIMIT 1
";

pub(crate) const SESSION_EVENTS_EXISTS_AFTER_ALL_SQL: &str = "
SELECT 1
FROM session_events se
WHERE se.session_id = ?1
  AND (se.ordinal, se.event_id) > (?2, ?3)
LIMIT 1
";

pub(crate) const SESSION_EVENTS_EXISTS_AFTER_HUMAN_SQL: &str = "
SELECT 1
FROM session_events se
JOIN events e ON e.id = se.event_id
WHERE se.session_id = ?1
  AND (se.ordinal, se.event_id) > (?2, ?3)
  AND e.role = 'user'
  AND e.author_kind = 'human'
LIMIT 1
";

pub(crate) const SESSION_MEMORY_HEADER_SQL: &str = "
SELECT head_version_id, effective_version_id, archived_at, superseded_by
FROM memories
WHERE id = ?1
";

pub(crate) const SESSION_MEMORY_ROW_SQL: &str = "
SELECT
    m.id, v.id, m.scope, m.project_id, m.lifecycle, m.topic_key,
    v.category, v.stance, v.title, v.body,
    m.head_state, m.effective_version_id, m.effective_basis,
    m.pinned_at, m.archived_at, m.superseded_by,
    v.valid_from, v.valid_to, v.expires_at, v.recorded_at, v.provider,
    v.native_session_id, m.head_version_id
FROM memories m
JOIN memory_versions v ON v.memory_id = m.id AND v.id = ?2
WHERE m.id = ?1
";

pub(crate) const SESSION_EVENT_ORDINAL_SQL: &str = "
SELECT ordinal
FROM session_events
WHERE session_id = ?1 AND event_id = ?2
";

pub(crate) const SESSION_MEMORY_PLACEMENT_SQL: &str = "
SELECT e.id, se.ordinal
FROM session_events se
JOIN events e ON e.id = se.event_id
WHERE se.session_id = ?1
  AND e.occurred_at IS NOT NULL
  AND e.occurred_at <= ?2
ORDER BY se.ordinal DESC, se.event_id DESC
LIMIT 1
";

pub(crate) const VERSION_BODY_SQL: &str = "
SELECT body
FROM memory_versions
WHERE memory_id = ?1 AND id = ?2
";

#[derive(Debug, Clone)]
struct RawSessionRow {
    id: String,
    provider: String,
    native_session_id: String,
    project_id: Option<String>,
    parent_session_id: Option<String>,
    title: Option<String>,
    started_at: Option<i64>,
    last_event_at: Option<i64>,
    text_purged_at: Option<i64>,
}

impl RawSessionRow {
    fn sort_time(&self) -> i64 {
        self.last_event_at.or(self.started_at).unwrap_or(0)
    }
}

impl TruthStore {
    /// Paginated session list or direct `session_ids` lookup inside a single read snapshot (§13.2).
    pub fn list_sessions(
        &self,
        req: &HumanSessionsRequest,
    ) -> Result<HumanSessionsResponse, StoreError> {
        self.list_sessions_with_page_bytes(req, SESSIONS_PAGE_BYTES)
    }

    #[allow(clippy::too_many_lines)]
    pub(crate) fn list_sessions_with_page_bytes(
        &self,
        req: &HumanSessionsRequest,
        max_page_bytes: usize,
    ) -> Result<HumanSessionsResponse, StoreError> {
        let conn = self.connection();
        let _snap = ReadSnapshotGuard::begin(conn)?;

        if let Some(ref session_ids) = req.session_ids {
            return list_sessions_by_ids(conn, session_ids);
        }

        let limit = req
            .limit
            .unwrap_or(DEFAULT_SESSIONS_LIMIT)
            .clamp(1, MAX_SESSIONS_LIMIT);

        let all_project_rows = load_sessions_for_project_filter(conn, req.effective_project())?;

        // Filter by provider and half-open time window `[after, before)`.
        let matching: Vec<RawSessionRow> = all_project_rows
            .into_iter()
            .filter(|row| {
                if req
                    .provider
                    .as_deref()
                    .is_some_and(|p| row.provider.as_str() != p)
                {
                    return false;
                }
                let t = row.sort_time();
                if req.after.is_some_and(|a| t < a) {
                    return false;
                }
                if req.before.is_some_and(|b| t >= b) {
                    return false;
                }
                true
            })
            .collect();

        let matching_ids: HashSet<&str> = matching.iter().map(|r| r.id.as_str()).collect();
        let mut child_counts: HashMap<&str, usize> = HashMap::new();
        for row in &matching {
            if let Some(ref pid) = row.parent_session_id
                && matching_ids.contains(pid.as_str())
            {
                *child_counts.entry(pid.as_str()).or_insert(0) += 1;
            }
        }

        // Apply hierarchy filter: TopLevel includes orphans whose parent is deleted or outside
        // the current filter; ChildrenOf lists only direct children that match the current filter.
        let mut eligible: Vec<&RawSessionRow> = match req.effective_parent() {
            SessionParentFilter::TopLevel => matching
                .iter()
                .filter(|row| {
                    row.parent_session_id
                        .as_deref()
                        .is_none_or(|pid| !matching_ids.contains(pid))
                })
                .collect(),
            SessionParentFilter::ChildrenOf { session_id } => matching
                .iter()
                .filter(|row| row.parent_session_id.as_deref() == Some(session_id.as_str()))
                .collect(),
        };

        let total = eligible.len();
        if total == 0 {
            return Ok(HumanSessionsResponse {
                items: Vec::new(),
                total: 0,
                next_cursor: None,
            });
        }

        eligible.sort_by(|a, b| {
            b.sort_time()
                .cmp(&a.sort_time())
                .then_with(|| a.id.cmp(&b.id))
        });

        let after_cursor: Vec<&RawSessionRow> = match req.cursor.as_ref() {
            Some(cursor) => eligible
                .into_iter()
                .filter(|row| {
                    (Reverse(row.sort_time()), row.id.as_str())
                        > (Reverse(cursor.sort_time), cursor.session_id.as_str())
                })
                .collect(),
            None => eligible,
        };

        if after_cursor.is_empty() {
            return Ok(HumanSessionsResponse {
                items: Vec::new(),
                total,
                next_cursor: None,
            });
        }

        // Compute the global pending review queue ONCE for the entire request (§13.2).
        let pending_targets = load_all_pending_targets_in_snapshot(conn)?;

        let mut items = Vec::with_capacity(after_cursor.len().min(limit));
        let mut items_bytes = 0usize;
        let mut stopped_early = false;

        for (idx, raw) in after_cursor.iter().take(limit).enumerate() {
            let child_count = child_counts.get(raw.id.as_str()).copied().unwrap_or(0);
            let item = hydrate_session_list_item(conn, raw, child_count, &pending_targets)?;
            let item_len = serde_json::to_vec(&item).map_or(0, |v| v.len());
            let has_more_after_this = idx + 1 < after_cursor.len();
            let probe = HumanSessionsResponse {
                items: Vec::new(),
                total,
                next_cursor: if has_more_after_this {
                    Some(SessionListCursor {
                        sort_time: raw.sort_time(),
                        session_id: item.session_id.clone(),
                    })
                } else {
                    None
                },
            };
            let envelope_len = serde_json::to_vec(&probe).map_or(0, |v| v.len());
            let sep = usize::from(!items.is_empty());
            let projected = items_bytes
                .saturating_add(sep)
                .saturating_add(item_len)
                .saturating_add(envelope_len);
            if !items.is_empty() && projected > max_page_bytes {
                stopped_early = true;
                break;
            }
            items_bytes = items_bytes.saturating_add(sep).saturating_add(item_len);
            items.push(item);
        }

        let has_more = stopped_early || after_cursor.len() > items.len();
        let next_cursor = if has_more {
            items.last().map(|it| SessionListCursor {
                sort_time: it.last_event_at.or(it.started_at).unwrap_or(0),
                session_id: it.session_id.clone(),
            })
        } else {
            None
        };

        Ok(HumanSessionsResponse {
            items,
            total,
            next_cursor,
        })
    }

    /// Paginated session message reader supporting `start`, `end`, `around`, `after`, `before`,
    /// `only_human`, 4,000-char slicing, and 1 MiB page budget inside a single read snapshot (§13.2).
    pub fn session_events(
        &self,
        req: &HumanSessionEventsRequest,
    ) -> Result<SessionEventsOutcome, StoreError> {
        self.session_events_with_page_bytes(req, SESSION_EVENTS_PAGE_BYTES)
    }

    #[allow(clippy::too_many_lines)]
    pub(crate) fn session_events_with_page_bytes(
        &self,
        req: &HumanSessionEventsRequest,
        max_page_bytes: usize,
    ) -> Result<SessionEventsOutcome, StoreError> {
        let conn = self.connection();
        let _snap = ReadSnapshotGuard::begin(conn)?;

        let session_exists: Option<i64> = conn
            .prepare_cached("SELECT 1 FROM sessions WHERE id = ?1")?
            .query_row(params![req.session_id.as_str()], |r| r.get(0))
            .optional()?;
        if session_exists.is_none() {
            return Ok(SessionEventsOutcome::SessionNotFound);
        }

        let limit = req
            .limit
            .unwrap_or(DEFAULT_SESSION_EVENTS_LIMIT)
            .clamp(1, MAX_SESSION_EVENTS_LIMIT);
        let sid = req.session_id.as_str();
        let (total, human_total) = load_session_event_counts(conn, sid)?;
        let filtered_total = if req.only_human { human_total } else { total };

        let (mut items, mut has_before, mut has_after, trim_mode) = match &req.position {
            SessionEventsPosition::Start => {
                let sql = if req.only_human {
                    SESSION_EVENTS_START_HUMAN_SQL
                } else {
                    SESSION_EVENTS_START_ALL_SQL
                };
                let mut rows = query_session_events_edge(conn, sql, sid, limit.saturating_add(1))?;
                let has_after = rows.len() > limit;
                rows.truncate(limit);
                (rows, false, has_after, EventTrimMode::DropLatest)
            }
            SessionEventsPosition::End => {
                let sql = if req.only_human {
                    SESSION_EVENTS_END_HUMAN_SQL
                } else {
                    SESSION_EVENTS_END_ALL_SQL
                };
                let mut rows = query_session_events_edge(conn, sql, sid, limit.saturating_add(1))?;
                let has_before = rows.len() > limit;
                rows.truncate(limit);
                rows.reverse();
                (rows, has_before, false, EventTrimMode::DropEarliest)
            }
            SessionEventsPosition::After { cursor } => {
                let sql = if req.only_human {
                    SESSION_EVENTS_AFTER_HUMAN_SQL
                } else {
                    SESSION_EVENTS_AFTER_ALL_SQL
                };
                let mut rows = query_session_events_cursor(
                    conn,
                    sql,
                    sid,
                    cursor.ordinal,
                    cursor.event_id.as_str(),
                    limit.saturating_add(1),
                )?;
                let has_after = rows.len() > limit;
                rows.truncate(limit);
                let has_before = if let Some(first) = rows.first() {
                    exists_session_event_relative(
                        conn,
                        if req.only_human {
                            SESSION_EVENTS_EXISTS_BEFORE_HUMAN_SQL
                        } else {
                            SESSION_EVENTS_EXISTS_BEFORE_ALL_SQL
                        },
                        sid,
                        first.ordinal,
                        first.event_id.as_str(),
                    )?
                } else {
                    filtered_total > 0
                };
                (rows, has_before, has_after, EventTrimMode::DropLatest)
            }
            SessionEventsPosition::Before { cursor } => {
                let sql = if req.only_human {
                    SESSION_EVENTS_BEFORE_HUMAN_SQL
                } else {
                    SESSION_EVENTS_BEFORE_ALL_SQL
                };
                let mut rows = query_session_events_cursor(
                    conn,
                    sql,
                    sid,
                    cursor.ordinal,
                    cursor.event_id.as_str(),
                    limit.saturating_add(1),
                )?;
                let has_before = rows.len() > limit;
                rows.truncate(limit);
                rows.reverse();
                let has_after = if let Some(last) = rows.last() {
                    exists_session_event_relative(
                        conn,
                        if req.only_human {
                            SESSION_EVENTS_EXISTS_AFTER_HUMAN_SQL
                        } else {
                            SESSION_EVENTS_EXISTS_AFTER_ALL_SQL
                        },
                        sid,
                        last.ordinal,
                        last.event_id.as_str(),
                    )?
                } else {
                    filtered_total > 0
                };
                (rows, has_before, has_after, EventTrimMode::DropEarliest)
            }
            SessionEventsPosition::Around { event_id } => {
                let Some(target) = load_single_session_event(conn, sid, event_id.as_str())? else {
                    return Ok(SessionEventsOutcome::EventNotInSession);
                };
                let target_included = !req.only_human
                    || (target.role == TranscriptRole::User
                        && target.author_kind == AuthorKind::Human);

                let before_sql = if req.only_human {
                    SESSION_EVENTS_BEFORE_HUMAN_SQL
                } else {
                    SESSION_EVENTS_BEFORE_ALL_SQL
                };
                let after_sql = if req.only_human {
                    SESSION_EVENTS_AFTER_HUMAN_SQL
                } else {
                    SESSION_EVENTS_AFTER_ALL_SQL
                };

                // Fetch enough on each side to support leftover budget reallocation AND exact
                // `has_before` / `has_after` checks without a second query.
                let fetch_side = if target_included {
                    limit
                } else {
                    limit.saturating_add(1)
                };
                let mut before_rows = query_session_events_cursor(
                    conn,
                    before_sql,
                    sid,
                    target.ordinal,
                    target.event_id.as_str(),
                    fetch_side,
                )?;
                let mut after_rows = query_session_events_cursor(
                    conn,
                    after_sql,
                    sid,
                    target.ordinal,
                    target.event_id.as_str(),
                    fetch_side,
                )?;

                let remaining = if target_included {
                    limit.saturating_sub(1)
                } else {
                    limit
                };
                let want_before = remaining / 2;
                let want_after = remaining - want_before;

                let before_shortfall = want_before.saturating_sub(before_rows.len());
                let after_shortfall = want_after.saturating_sub(after_rows.len());
                let before_take = before_rows
                    .len()
                    .min(want_before.saturating_add(after_shortfall));
                let after_take = after_rows
                    .len()
                    .min(want_after.saturating_add(before_shortfall));

                let has_before = before_rows.len() > before_take;
                let has_after = after_rows.len() > after_take;

                before_rows.truncate(before_take);
                before_rows.reverse();
                after_rows.truncate(after_take);

                let mut combined =
                    Vec::with_capacity(before_take + usize::from(target_included) + after_take);
                combined.extend(before_rows);
                let mode = if target_included {
                    let center_idx = combined.len();
                    combined.push(target);
                    EventTrimMode::AroundTarget { center_idx }
                } else {
                    EventTrimMode::AroundGap {
                        left_len: combined.len(),
                    }
                };
                combined.extend(after_rows);
                (combined, has_before, has_after, mode)
            }
        };

        trim_events_to_page_bytes(
            &mut items,
            total,
            human_total,
            &mut has_before,
            &mut has_after,
            trim_mode,
            max_page_bytes,
        );

        Ok(SessionEventsOutcome::Found(SessionEventsPage {
            items,
            total,
            human_total,
            has_before,
            has_after,
        }))
    }

    /// Paginated session memories reader ordered oldest-to-newest inside a single read snapshot
    /// (§13.1, §13.2).
    pub fn session_memories(
        &self,
        req: &HumanSessionMemoriesRequest,
        now_ms: i64,
    ) -> Result<SessionMemoriesOutcome, StoreError> {
        self.session_memories_with_page_bytes(req, now_ms, SESSION_MEMORIES_PAGE_BYTES)
    }

    #[allow(clippy::too_many_lines)]
    pub(crate) fn session_memories_with_page_bytes(
        &self,
        req: &HumanSessionMemoriesRequest,
        now_ms: i64,
        max_page_bytes: usize,
    ) -> Result<SessionMemoriesOutcome, StoreError> {
        let conn = self.connection();
        let _snap = ReadSnapshotGuard::begin(conn)?;

        let Some(session) = load_session_by_id(conn, req.session_id.as_str())? else {
            return Ok(SessionMemoriesOutcome::SessionNotFound);
        };

        let limit = req
            .limit
            .unwrap_or(DEFAULT_SESSION_MEMORIES_LIMIT)
            .clamp(1, MAX_SESSION_MEMORIES_LIMIT);

        let belonging = load_session_belonging_versions(
            conn,
            &session.id,
            &session.provider,
            &session.native_session_id,
        )?;

        if belonging.is_empty() {
            return Ok(SessionMemoriesOutcome::Found(SessionMemoriesPage {
                items: Vec::new(),
                total: 0,
                pending_total: 0,
                next_cursor: None,
            }));
        }

        // Compute pending targets ONCE and reuse the exact same `pick_shown_version` +
        // `PendingMemoryTargets::is_pending_for` predicate as `list_sessions` (§13.1).
        let pending_targets = load_all_pending_targets_in_snapshot(conn)?;

        let mut selected: Vec<SelectedSessionMemory> = Vec::with_capacity(belonging.len());
        let mut pending_total = 0usize;
        let mut header_stmt = conn.prepare_cached(SESSION_MEMORY_HEADER_SQL)?;

        for (memory_id, versions) in belonging {
            let header: Option<(String, Option<String>)> = header_stmt
                .query_row(params![memory_id], |r| Ok((r.get(0)?, r.get(1)?)))
                .optional()?;
            let Some((head_version_id, effective_version_id)) = header else {
                continue;
            };
            let Some((shown_version_id, shown_recorded_at)) =
                pick_shown_version(&head_version_id, effective_version_id.as_deref(), &versions)
            else {
                continue;
            };
            let is_pending = pending_targets
                .get(&memory_id)
                .is_some_and(|targets| targets.is_pending_for(&shown_version_id));
            if is_pending {
                pending_total += 1;
            }
            selected.push(SelectedSessionMemory {
                memory_id,
                shown_version_id,
                shown_recorded_at,
                is_pending,
            });
        }

        let total = selected.len();
        // Order oldest-to-newest by `shown_version.recorded_at ASC`, then `memory_id ASC` (§13.2).
        selected.sort_by(|a, b| {
            a.shown_recorded_at
                .cmp(&b.shown_recorded_at)
                .then_with(|| a.memory_id.cmp(&b.memory_id))
        });

        let after_cursor: Vec<SelectedSessionMemory> = match req.cursor.as_ref() {
            Some(cursor) => selected
                .into_iter()
                .filter(|row| {
                    (row.shown_recorded_at, row.memory_id.as_str())
                        > (cursor.recorded_at, cursor.memory_id.as_str())
                })
                .collect(),
            None => selected,
        };

        let mut items = Vec::with_capacity(after_cursor.len().min(limit));
        let mut items_bytes = 0usize;
        let mut stopped_early = false;

        for (idx, sel) in after_cursor.iter().take(limit).enumerate() {
            let item = hydrate_session_memory_item(conn, &session, sel, now_ms)?;
            let item_len = serde_json::to_vec(&item).map_or(0, |v| v.len());
            let has_more_after_this = idx + 1 < after_cursor.len();
            let probe = SessionMemoriesOutcome::Found(SessionMemoriesPage {
                items: Vec::new(),
                total,
                pending_total,
                next_cursor: if has_more_after_this {
                    Some(MemoryListCursor {
                        recorded_at: item.memory.recorded_at,
                        memory_id: item.memory.memory_id.clone(),
                    })
                } else {
                    None
                },
            });
            let envelope_len = serde_json::to_vec(&probe).map_or(0, |v| v.len());
            let sep = usize::from(!items.is_empty());
            let projected = items_bytes
                .saturating_add(sep)
                .saturating_add(item_len)
                .saturating_add(envelope_len);
            if !items.is_empty() && projected > max_page_bytes {
                stopped_early = true;
                break;
            }
            items_bytes = items_bytes.saturating_add(sep).saturating_add(item_len);
            items.push(item);
        }

        let has_more = stopped_early || after_cursor.len() > items.len();
        let next_cursor = if has_more {
            items.last().map(|it| MemoryListCursor {
                recorded_at: it.memory.recorded_at,
                memory_id: it.memory.memory_id.clone(),
            })
        } else {
            None
        };

        Ok(SessionMemoriesOutcome::Found(SessionMemoriesPage {
            items,
            total,
            pending_total,
            next_cursor,
        }))
    }
}

struct SelectedSessionMemory {
    memory_id: String,
    shown_version_id: String,
    shown_recorded_at: i64,
    is_pending: bool,
}

/// Select `shown_version` for one memory belonging to a session (§13.1):
/// 1. `head_version_id` if it belongs to the session;
/// 2. otherwise `effective_version_id` if it belongs to the session;
/// 3. otherwise the latest belonging version by `(recorded_at DESC, version_id DESC)`.
pub(crate) fn pick_shown_version(
    head_version_id: &str,
    effective_version_id: Option<&str>,
    belonging_versions: &[(String, i64)],
) -> Option<(String, i64)> {
    if let Some(found) = belonging_versions
        .iter()
        .find(|(vid, _)| vid == head_version_id)
    {
        return Some(found.clone());
    }
    if let Some(eff_vid) = effective_version_id
        && let Some(found) = belonging_versions.iter().find(|(vid, _)| vid == eff_vid)
    {
        return Some(found.clone());
    }
    belonging_versions
        .iter()
        .max_by(|(id_a, ts_a), (id_b, ts_b)| ts_a.cmp(ts_b).then_with(|| id_a.cmp(id_b)))
        .cloned()
}

fn parse_raw_session_row(row: &Row<'_>) -> rusqlite::Result<RawSessionRow> {
    Ok(RawSessionRow {
        id: row.get(0)?,
        provider: row.get(1)?,
        native_session_id: row.get(2)?,
        project_id: row.get(3)?,
        parent_session_id: row.get(4)?,
        title: row.get(5)?,
        started_at: row.get(6)?,
        last_event_at: row.get(7)?,
        text_purged_at: row.get(8)?,
    })
}

fn load_session_by_id(
    conn: &Connection,
    session_id: &str,
) -> Result<Option<RawSessionRow>, StoreError> {
    conn.prepare_cached(SESSION_BY_ID_SQL)?
        .query_row(params![session_id], parse_raw_session_row)
        .optional()
        .map_err(StoreError::from)
}

fn load_sessions_for_project_filter(
    conn: &Connection,
    project: &MemoryProjectFilter,
) -> Result<Vec<RawSessionRow>, StoreError> {
    let mut out = Vec::new();
    match project {
        MemoryProjectFilter::All => {
            let mut stmt = conn.prepare_cached(SESSIONS_ALL_SQL)?;
            let rows = stmt.query_map([], parse_raw_session_row)?;
            for row in rows {
                out.push(row?);
            }
        }
        MemoryProjectFilter::Global => {
            let mut stmt = conn.prepare_cached(SESSIONS_GLOBAL_SQL)?;
            let rows = stmt.query_map([], parse_raw_session_row)?;
            for row in rows {
                out.push(row?);
            }
        }
        MemoryProjectFilter::Id(pid) => {
            let mut stmt = conn.prepare_cached(SESSIONS_BY_PROJECT_SQL)?;
            let rows = stmt.query_map(params![pid.as_str()], parse_raw_session_row)?;
            for row in rows {
                out.push(row?);
            }
        }
    }
    Ok(out)
}

fn list_sessions_by_ids(
    conn: &Connection,
    session_ids: &[SessionId],
) -> Result<HumanSessionsResponse, StoreError> {
    let mut seen: HashSet<&str> = HashSet::with_capacity(session_ids.len());
    let mut found_rows: Vec<RawSessionRow> = Vec::new();
    for sid in session_ids {
        if !seen.insert(sid.as_str()) {
            continue;
        }
        if let Some(raw) = load_session_by_id(conn, sid.as_str())? {
            found_rows.push(raw);
        }
    }

    if found_rows.is_empty() {
        return Ok(HumanSessionsResponse {
            items: Vec::new(),
            total: 0,
            next_cursor: None,
        });
    }

    let pending_targets = load_all_pending_targets_in_snapshot(conn)?;
    let mut child_stmt = conn.prepare_cached(SESSION_DIRECT_CHILD_COUNT_SQL)?;
    let mut items = Vec::with_capacity(found_rows.len());

    for raw in &found_rows {
        let raw_children: i64 = child_stmt.query_row(params![raw.id], |r| r.get(0))?;
        let child_count = usize::try_from(raw_children).map_err(|_| StoreError::CorruptData {
            context: "sessions.child_count",
        })?;
        items.push(hydrate_session_list_item(
            conn,
            raw,
            child_count,
            &pending_targets,
        )?);
    }

    let total = items.len();
    Ok(HumanSessionsResponse {
        items,
        total,
        next_cursor: None,
    })
}

fn load_session_event_counts(
    conn: &Connection,
    session_id: &str,
) -> Result<(usize, usize), StoreError> {
    let (raw_total, raw_human): (i64, i64) = conn
        .prepare_cached(SESSION_EVENT_COUNTS_SQL)?
        .query_row(params![session_id], |r| Ok((r.get(0)?, r.get(1)?)))?;
    let total = usize::try_from(raw_total).map_err(|_| StoreError::CorruptData {
        context: "session_events.count",
    })?;
    let human = usize::try_from(raw_human).map_err(|_| StoreError::CorruptData {
        context: "session_events.human_count",
    })?;
    Ok((total, human))
}

fn parse_span_list(raw: &str, context: &'static str) -> Result<Vec<QuotedSpan>, StoreError> {
    if raw == "[]" {
        return Ok(Vec::new());
    }
    parse_json(raw, context)
}

fn resolve_session_title(
    conn: &Connection,
    raw: &RawSessionRow,
) -> Result<(Option<String>, SessionTitleSource), StoreError> {
    if let Some(ref native) = raw.title
        && !native.trim().is_empty()
    {
        return Ok((Some(native.clone()), SessionTitleSource::Native));
    }

    let mut stmt = conn.prepare_cached(SESSION_FIRST_HUMAN_TEXT_SQL)?;
    let mut rows = stmt.query(params![raw.id])?;
    let mut fallback_raw_excerpt: Option<String> = None;

    while let Some(row) = rows.next()? {
        let text: String = row.get(0)?;
        let quoted_raw: String = row.get(1)?;
        let t3_quoted_raw: String = row.get(2)?;
        let quoted = parse_span_list(&quoted_raw, "events.quoted_spans")?;
        let t3_quoted = parse_span_list(&t3_quoted_raw, "events.t3_quoted_spans")?;

        match extract_title_source(&text, &quoted, &t3_quoted) {
            TitleSource::OwnText(own_text) => {
                if let Some(excerpt) =
                    fold_whitespace_excerpt(&own_text, MAX_SESSION_TITLE_FALLBACK_CHARS)
                {
                    return Ok((Some(excerpt), SessionTitleSource::FirstHuman));
                }
            }
            TitleSource::Raw => {
                if let Some(excerpt) =
                    fold_whitespace_excerpt(&text, MAX_SESSION_TITLE_FALLBACK_CHARS)
                {
                    return Ok((Some(excerpt), SessionTitleSource::FirstHuman));
                }
            }
            TitleSource::OnlyAdded => {
                if fallback_raw_excerpt.is_none() {
                    fallback_raw_excerpt =
                        fold_whitespace_excerpt(&text, MAX_SESSION_TITLE_FALLBACK_CHARS);
                }
            }
        }
    }

    if let Some(excerpt) = fallback_raw_excerpt {
        return Ok((Some(excerpt), SessionTitleSource::FirstHuman));
    }

    Ok((None, SessionTitleSource::None))
}

/// Collapse runs of whitespace into a single ASCII space, trim ends, and cap at `max_chars`
/// Unicode scalar values in `O(max_chars)` time without allocating a full copy of long texts (§13.2).
fn fold_whitespace_excerpt(raw: &str, max_chars: usize) -> Option<String> {
    if max_chars == 0 {
        return None;
    }
    let mut out = String::new();
    let mut count = 0usize;
    let mut pending_space = false;

    for ch in raw.chars() {
        if ch.is_whitespace() {
            if !out.is_empty() {
                pending_space = true;
            }
            continue;
        }
        if pending_space {
            if count + 1 >= max_chars {
                break;
            }
            out.push(' ');
            count += 1;
            pending_space = false;
        }
        if count >= max_chars {
            break;
        }
        out.push(ch);
        count += 1;
        if count >= max_chars {
            break;
        }
    }

    if out.is_empty() { None } else { Some(out) }
}

/// Collect all `(version_id, recorded_at)` belonging to `session_id` grouped by `memory_id` (§13.1):
/// - versions submitted by `(provider, native_session_id)` via `ix_mv_session`
/// - versions whose evidence `event_id` is linked in `session_events` for `session_id` via
///   `session_events` PK + `ix_evidence_event`
fn load_session_belonging_versions(
    conn: &Connection,
    session_id: &str,
    provider: &str,
    native_session_id: &str,
) -> Result<HashMap<String, Vec<(String, i64)>>, StoreError> {
    let mut by_memory: HashMap<String, Vec<(String, i64)>> = HashMap::new();
    let mut seen_versions: HashSet<String> = HashSet::new();

    {
        let mut stmt = conn.prepare_cached(SESSION_BELONGING_VERSIONS_SUBMITTED_SQL)?;
        let mut rows = stmt.query(params![provider, native_session_id])?;
        while let Some(row) = rows.next()? {
            let mid: String = row.get(0)?;
            let vid: String = row.get(1)?;
            let recorded_at: i64 = row.get(2)?;
            if seen_versions.insert(vid.clone()) {
                by_memory.entry(mid).or_default().push((vid, recorded_at));
            }
        }
    }

    {
        let mut stmt = conn.prepare_cached(SESSION_BELONGING_VERSIONS_EVIDENCE_SQL)?;
        let mut rows = stmt.query(params![session_id])?;
        while let Some(row) = rows.next()? {
            let mid: String = row.get(0)?;
            let vid: String = row.get(1)?;
            let recorded_at: i64 = row.get(2)?;
            if seen_versions.insert(vid.clone()) {
                by_memory.entry(mid).or_default().push((vid, recorded_at));
            }
        }
    }

    Ok(by_memory)
}

fn hydrate_session_list_item(
    conn: &Connection,
    raw: &RawSessionRow,
    child_count: usize,
    pending_targets: &HashMap<String, PendingMemoryTargets>,
) -> Result<SessionListItem, StoreError> {
    let (event_count, human_count) = load_session_event_counts(conn, &raw.id)?;
    let (title, title_source) = resolve_session_title(conn, raw)?;

    let belonging =
        load_session_belonging_versions(conn, &raw.id, &raw.provider, &raw.native_session_id)?;
    let memory_count = belonging.len();
    let mut pending_count = 0usize;

    for (memory_id, versions) in &belonging {
        let Some(targets) = pending_targets.get(memory_id) else {
            continue;
        };
        if let Some((shown_vid, _)) = pick_shown_version(
            &targets.head_version_id,
            targets.effective_version_id.as_deref(),
            versions,
        ) && targets.is_pending_for(&shown_vid)
        {
            pending_count += 1;
        }
    }

    Ok(SessionListItem {
        session_id: SessionId::from_raw(raw.id.clone()),
        provider: raw.provider.clone(),
        native_session_id: raw.native_session_id.clone(),
        title,
        title_source,
        project_id: raw.project_id.clone().map(ProjectId::from_raw),
        started_at: raw.started_at,
        last_event_at: raw.last_event_at,
        event_count,
        human_count,
        child_count,
        parent_session_id: raw.parent_session_id.clone().map(SessionId::from_raw),
        memory_count,
        pending_count,
        text_purged: raw.text_purged_at.is_some(),
    })
}

fn parse_session_event_item(row: &Row<'_>) -> Result<SessionEventItem, StoreError> {
    let eid: String = row.get(0)?;
    let ordinal: i64 = row.get(1)?;
    let role_s: String = row.get(2)?;
    let author_s: String = row.get(3)?;
    let occurred_at: Option<i64> = row.get(4)?;
    let raw_text: String = row.get(5)?;
    let inherited_i: i64 = row.get(6)?;
    let role = parse_stored::<TranscriptRole>(&role_s, "events.role")?;
    let author_kind = parse_stored::<AuthorKind>(&author_s, "events.author_kind")?;
    let own_words = if role == TranscriptRole::User
        && matches!(
            author_kind,
            AuthorKind::Human | AuthorKind::Agent | AuthorKind::Unknown
        ) {
        let quoted_raw: String = row.get(7)?;
        let t3_quoted_raw: String = row.get(8)?;
        let quoted = parse_span_list(&quoted_raw, "events.quoted_spans")?;
        let t3_quoted = parse_span_list(&t3_quoted_raw, "events.t3_quoted_spans")?;
        extract_own_words(&raw_text, &quoted, &t3_quoted)
    } else {
        None
    };
    let (text, text_from, total_chars) = slice_event_text(&raw_text, 0, MAX_SESSION_EVENT_CHARS);
    Ok(SessionEventItem {
        event_id: EventId::from_raw(eid),
        ordinal,
        role,
        author_kind,
        occurred_at,
        text,
        text_from,
        total_chars,
        inherited: inherited_i != 0,
        own_words,
    })
}

fn load_single_session_event(
    conn: &Connection,
    session_id: &str,
    event_id: &str,
) -> Result<Option<SessionEventItem>, StoreError> {
    let mut stmt = conn.prepare_cached(SESSION_EVENT_SINGLE_SQL)?;
    let mut rows = stmt.query(params![session_id, event_id])?;
    match rows.next()? {
        Some(row) => Ok(Some(parse_session_event_item(row)?)),
        None => Ok(None),
    }
}

fn query_session_events_edge(
    conn: &Connection,
    sql: &str,
    session_id: &str,
    limit: usize,
) -> Result<Vec<SessionEventItem>, StoreError> {
    let limit_i64 = i64::try_from(limit).unwrap_or(i64::MAX);
    let mut stmt = conn.prepare_cached(sql)?;
    let mut rows = stmt.query(params![session_id, limit_i64])?;
    let mut out = Vec::with_capacity(limit.min(MAX_SESSION_EVENTS_LIMIT + 1));
    while let Some(row) = rows.next()? {
        out.push(parse_session_event_item(row)?);
    }
    Ok(out)
}

fn query_session_events_cursor(
    conn: &Connection,
    sql: &str,
    session_id: &str,
    ordinal: i64,
    event_id: &str,
    limit: usize,
) -> Result<Vec<SessionEventItem>, StoreError> {
    let limit_i64 = i64::try_from(limit).unwrap_or(i64::MAX);
    let mut stmt = conn.prepare_cached(sql)?;
    let mut rows = stmt.query(params![session_id, ordinal, event_id, limit_i64])?;
    let mut out = Vec::with_capacity(limit.min(MAX_SESSION_EVENTS_LIMIT + 1));
    while let Some(row) = rows.next()? {
        out.push(parse_session_event_item(row)?);
    }
    Ok(out)
}

fn exists_session_event_relative(
    conn: &Connection,
    sql: &str,
    session_id: &str,
    ordinal: i64,
    event_id: &str,
) -> Result<bool, StoreError> {
    let found: Option<i64> = conn
        .prepare_cached(sql)?
        .query_row(params![session_id, ordinal, event_id], |r| r.get(0))
        .optional()?;
    Ok(found.is_some())
}

#[derive(Debug, Clone, Copy)]
enum EventTrimMode {
    DropLatest,
    DropEarliest,
    AroundTarget { center_idx: usize },
    AroundGap { left_len: usize },
}

fn trim_events_to_page_bytes(
    items: &mut Vec<SessionEventItem>,
    total: usize,
    human_total: usize,
    has_before: &mut bool,
    has_after: &mut bool,
    mode: EventTrimMode,
    max_page_bytes: usize,
) {
    if items.len() <= 1 {
        return;
    }

    let lens: Vec<usize> = items
        .iter()
        .map(|it| serde_json::to_vec(it).map_or(0, |v| v.len()))
        .collect();
    let mut lo = 0usize;
    let mut hi = items.len();
    let mut items_bytes: usize = lens
        .iter()
        .copied()
        .sum::<usize>()
        .saturating_add(items.len().saturating_sub(1));

    while hi - lo > 1 {
        let probe = SessionEventsOutcome::Found(SessionEventsPage {
            items: Vec::new(),
            total,
            human_total,
            has_before: *has_before,
            has_after: *has_after,
        });
        let envelope_len = serde_json::to_vec(&probe).map_or(0, |v| v.len());
        if envelope_len.saturating_add(items_bytes) <= max_page_bytes {
            break;
        }

        let drop_front = match mode {
            EventTrimMode::DropLatest => false,
            EventTrimMode::DropEarliest => true,
            EventTrimMode::AroundTarget { center_idx } => {
                let left_dist = center_idx.saturating_sub(lo);
                let right_dist = (hi - 1).saturating_sub(center_idx);
                left_dist > right_dist
            }
            EventTrimMode::AroundGap { left_len } => {
                if lo >= left_len {
                    false
                } else if hi <= left_len {
                    true
                } else {
                    let left_dist = left_len - lo;
                    let right_dist = hi - left_len;
                    left_dist > right_dist
                }
            }
        };

        if drop_front {
            items_bytes = items_bytes.saturating_sub(lens[lo].saturating_add(1));
            lo += 1;
            *has_before = true;
        } else {
            hi -= 1;
            items_bytes = items_bytes.saturating_sub(lens[hi].saturating_add(1));
            *has_after = true;
        }
    }

    if lo > 0 || hi < items.len() {
        *items = items.drain(lo..hi).collect();
    }
}

#[allow(clippy::too_many_lines)]
fn hydrate_session_memory_item(
    conn: &Connection,
    session: &RawSessionRow,
    sel: &SelectedSessionMemory,
    now_ms: i64,
) -> Result<SessionMemoryItem, StoreError> {
    let (raw, submitted_native_session_id, head_version_id): (
        RawMemoryListRow,
        Option<String>,
        String,
    ) = conn.prepare_cached(SESSION_MEMORY_ROW_SQL)?.query_row(
        params![sel.memory_id, sel.shown_version_id],
        |r| {
            Ok((
                RawMemoryListRow {
                    memory_id: r.get(0)?,
                    version_id: r.get(1)?,
                    scope: r.get(2)?,
                    project_id: r.get(3)?,
                    lifecycle: r.get(4)?,
                    topic_key: r.get(5)?,
                    category: r.get(6)?,
                    stance: r.get(7)?,
                    title: r.get(8)?,
                    body: r.get(9)?,
                    head_state: r.get(10)?,
                    effective_version_id: r.get(11)?,
                    effective_basis: r.get(12)?,
                    pinned_at: r.get(13)?,
                    archived_at: r.get(14)?,
                    superseded_by: r.get(15)?,
                    valid_from: r.get(16)?,
                    valid_to: r.get(17)?,
                    expires_at: r.get(18)?,
                    recorded_at: r.get(19)?,
                    provider: r.get(20)?,
                },
                r.get(21)?,
                r.get(22)?,
            ))
        },
    )?;

    let memory = hydrate_memory_list_item(conn, &raw, now_ms)?;
    let is_head = raw.version_id == head_version_id;
    let is_effective = raw.effective_version_id.as_deref() == Some(raw.version_id.as_str());
    let head_state = memory.head_state;

    let submitted_here = raw.provider.as_deref() == Some(session.provider.as_str())
        && submitted_native_session_id.as_deref() == Some(session.native_session_id.as_str());

    // Attach currently effective body when `shown_version` is an update to an existing live
    // effective version (§13.2).
    let effective_body = if is_head
        && !is_effective
        && raw.archived_at.is_none()
        && raw.superseded_by.is_none()
        && let Some(ref eff_vid) = raw.effective_version_id
    {
        let body: Option<String> = conn
            .prepare_cached(VERSION_BODY_SQL)?
            .query_row(params![raw.memory_id, eff_vid], |r| r.get(0))
            .optional()?;
        body.map(|b| SessionMemoryEffectiveBody {
            version_id: VersionId::from_raw(eff_vid.clone()),
            body: b,
        })
    } else {
        None
    };

    let raw_evidence = load_version_evidence(conn, &raw.version_id)?;
    let mut ordinal_stmt = conn.prepare_cached(SESSION_EVENT_ORDINAL_SQL)?;
    let mut evidence = Vec::with_capacity(raw_evidence.len());
    let mut has_matched_in_session = false;

    for ev in raw_evidence {
        let ordinal: Option<i64> = match ev.event_id.as_ref() {
            Some(eid) => ordinal_stmt
                .query_row(params![session.id, eid.as_str()], |r| r.get(0))
                .optional()?,
            None => None,
        };
        let in_session = ordinal.is_some();
        if ev.source_state == SourceState::Matched && in_session {
            has_matched_in_session = true;
        }
        evidence.push(SessionMemoryEvidence {
            evidence: ev,
            in_session,
            ordinal,
        });
    }

    // Time-based placement only when no matched in-session evidence exists (§13.2).
    let placement = if has_matched_in_session {
        None
    } else {
        conn.prepare_cached(SESSION_MEMORY_PLACEMENT_SQL)?
            .query_row(params![session.id, raw.recorded_at], |r| {
                Ok(SessionMemoryPlacement {
                    event_id: EventId::from_raw(r.get::<_, String>(0)?),
                    ordinal: r.get(1)?,
                })
            })
            .optional()?
    };

    let pending: Option<PendingReviewItem> = if sel.is_pending {
        let item =
            load_review_item_if_pending(conn, &raw.memory_id, &PendingReviewFilter::default())?;
        debug_assert!(
            item.is_some(),
            "PendingMemoryTargets said {} is pending, but load_review_item_if_pending returned None",
            raw.memory_id
        );
        item
    } else {
        None
    };

    Ok(SessionMemoryItem {
        memory,
        body: raw.body,
        is_head,
        is_effective,
        head_state,
        submitted_here,
        submitted_provider: raw.provider,
        submitted_native_session_id,
        effective_body,
        evidence,
        placement,
        pending,
    })
}
