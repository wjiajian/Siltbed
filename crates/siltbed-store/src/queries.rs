//! Index-backed read queries for human review queues, `bootstrap` candidate assembly
//! (with same-transaction re-verification of `human_verbatim` evidence, M1-03), and
//! version-aggregated `no_egress` checks (M1-14).

use std::collections::{BTreeSet, HashMap};

use rusqlite::{Connection, OptionalExtension, params};
use siltbed_core::api::human::{
    HumanMemoriesRequest, HumanMemoriesResponse, MemoryListCursor, MemoryListItem, MemoryListState,
    MemoryProjectFilter,
};
use siltbed_core::api::limits::{
    DEFAULT_MEMORIES_LIMIT, MAX_MEMORIES_LIMIT, MAX_MEMORY_EXCERPT_CHARS, MEMORIES_PAGE_BYTES,
};
use siltbed_core::bootstrap::{BootstrapEntry, is_memory_active_at};
use siltbed_core::ids::{EventId, MemoryId, ProjectId, ReviewId, VersionId};
use siltbed_core::model::{
    Category, EffectiveBasis, HeadState, Lifecycle, QuotedSpan, Scope, SourceState, Stance,
};
use siltbed_core::page::PageEntry;
use siltbed_core::quote::{normalize_quote, slice_by_char_span};
use siltbed_core::trust::PromotionDenialReason;

use crate::evidence::{QuoteOrigin, examine_message};
use crate::memory::{VersionSupersedeStatus, blob_to_hash32, compute_version_supersede_status};
use crate::truth::TruthStore;
use crate::types::{
    BootstrapQuery, EffectiveVersionReviewInfo, EvidenceSummary, PendingArchiveProposal,
    PendingReviewFilter, PendingReviewItem,
};
use crate::{StoreError, parse_json, parse_stored};

/// RAII guard holding a consistent SQLite `DEFERRED` read snapshot on `&Connection`.
struct ReadSnapshotGuard<'a>(&'a Connection);

impl<'a> ReadSnapshotGuard<'a> {
    fn begin(conn: &'a Connection) -> Result<Self, StoreError> {
        conn.execute_batch("BEGIN DEFERRED")?;
        Ok(Self(conn))
    }
}

impl Drop for ReadSnapshotGuard<'_> {
    fn drop(&mut self) {
        let _ = self.0.execute_batch("ROLLBACK");
    }
}

/// Consistent read snapshot returned by [`TruthStore::query_page_snapshot`] (§9).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PageSnapshot {
    pub project_id: Option<ProjectId>,
    pub project_name: Option<String>,
    pub entries: Vec<PageEntry>,
    pub pending_reviews: usize,
}

impl TruthStore {
    /// Returns whether a memory must be treated as `no_egress` (§3.3, M1-14):
    /// - `true` if ANY version's `origin_project_id` has `no_egress = 1`, OR
    /// - `scope == Global` and ANY version has `origin_project_id IS NULL`.
    ///
    /// Returns `None` if the memory does not exist.
    pub fn is_memory_no_egress(&self, memory_id: &MemoryId) -> Result<Option<bool>, StoreError> {
        let conn = self.connection();
        let _snap = ReadSnapshotGuard::begin(conn)?;

        let scope_s: Option<String> = conn
            .query_row(
                "SELECT scope FROM memories WHERE id = ?1",
                params![memory_id.as_str()],
                |r| r.get(0),
            )
            .optional()?;
        let Some(scope_s) = scope_s else {
            return Ok(None);
        };
        let scope = parse_stored::<Scope>(&scope_s, "memories.scope")?;

        let restricted: Option<i64> = conn
            .query_row(
                "SELECT 1
                 FROM memory_versions mv
                 LEFT JOIN projects p ON p.id = mv.origin_project_id
                 WHERE mv.memory_id = ?1
                   AND (
                       p.no_egress = 1
                       OR (?2 = 'global' AND mv.origin_project_id IS NULL)
                   )
                 LIMIT 1",
                params![memory_id.as_str(), scope.as_str()],
                |r| r.get(0),
            )
            .optional()?;

        Ok(Some(restricted.is_some()))
    }

    /// Query all memories requiring human attention (index-backed, zero full-table scans):
    /// - `head_state = 'proposed'`
    /// - open `propose_archive` proposals
    /// - unresolved pending supersedes (M1-18)
    /// - `human_approved` effective versions with unreviewed `stale` evidence (S-04)
    pub fn list_pending_reviews(
        &self,
        filter: &PendingReviewFilter,
    ) -> Result<Vec<PendingReviewItem>, StoreError> {
        let conn = self.connection();
        let _snap = ReadSnapshotGuard::begin(conn)?;

        let candidate_ids = collect_pending_review_memory_ids(conn)?;
        let mut items = Vec::new();

        for mid in candidate_ids {
            if let Some(item) = load_review_item_if_pending(conn, &mid, filter)? {
                items.push(item);
            }
        }

        items.sort_by(|a, b| {
            b.head_recorded_at
                .cmp(&a.head_recorded_at)
                .then_with(|| a.memory_id.cmp(&b.memory_id))
        });
        Ok(items)
    }

    /// Query candidate entries eligible for `siltbed_core::bootstrap::render_bootstrap`
    /// inside a single read snapshot using `ix_memories_boot` (M1-03, M1-04, M1-24).
    ///
    /// For every `human_verbatim` entry, re-verifies in the same read transaction that
    /// its evidence is `matched`, `evidence_stamp` matches the live L1 event, the event
    /// is `role=user, author_kind=human`, and the span is valid & non-overlapping
    /// `quoted_spans`. Any mismatch skips the entry completely (no `quote` fallback).
    pub fn query_bootstrap_candidates(
        &self,
        query: &BootstrapQuery,
        now_ms: i64,
    ) -> Result<Vec<BootstrapEntry>, StoreError> {
        let conn = self.connection();
        let _snap = ReadSnapshotGuard::begin(conn)?;

        let mut raw_rows = query_bootstrap_scope(conn, Scope::Global, "", now_ms)?;
        if let Some(pid) = query.project_id.as_ref() {
            raw_rows.extend(query_bootstrap_scope(
                conn,
                Scope::Project,
                pid.as_str(),
                now_ms,
            )?);
        }

        let mut entries = Vec::with_capacity(raw_rows.len());
        for raw in raw_rows {
            if let Some(entry) = hydrate_bootstrap_entry(conn, raw)? {
                entries.push(entry);
            }
        }

        entries.sort_by(|a, b| {
            b.recorded_at
                .cmp(&a.recorded_at)
                .then_with(|| a.id.cmp(&b.id))
        });
        Ok(entries)
    }

    /// Query active effective memories, optional project name, and optional pending review count
    /// for Project Page rendering inside a single read snapshot using `ix_memories_boot` (§9).
    ///
    /// Unlike [`Self::query_bootstrap_candidates`], proposed/unapproved handoffs are excluded
    /// (`effective_version_id IS NOT NULL`). Every `human_verbatim` entry is live-reverified
    /// in the same read transaction via [`load_reverified_verbatim_excerpt`].
    pub fn query_page_snapshot(
        &self,
        project_id: Option<&ProjectId>,
        now_ms: i64,
        include_pending_reviews: bool,
    ) -> Result<PageSnapshot, StoreError> {
        let conn = self.connection();
        let _snap = ReadSnapshotGuard::begin(conn)?;

        let project_name = match project_id {
            Some(pid) => conn
                .query_row(
                    "SELECT name FROM projects WHERE id = ?1",
                    params![pid.as_str()],
                    |r| r.get::<_, String>(0),
                )
                .optional()?,
            None => None,
        };

        let mut raw_rows = query_page_scope(conn, Scope::Global, "", now_ms)?;
        if let Some(pid) = project_id
            && project_name.is_some()
        {
            raw_rows.extend(query_page_scope(
                conn,
                Scope::Project,
                pid.as_str(),
                now_ms,
            )?);
        }

        let mut entries = Vec::with_capacity(raw_rows.len());
        for raw in raw_rows {
            if let Some(entry) = hydrate_page_entry(conn, raw)? {
                entries.push(entry);
            }
        }

        let pending_reviews = if include_pending_reviews {
            let scoped_pid = project_name.as_ref().and(project_id);
            count_pending_reviews_for_page_in_snapshot(conn, scoped_pid)?
        } else {
            0
        };

        Ok(PageSnapshot {
            project_id: project_name.as_ref().and(project_id).cloned(),
            project_name,
            entries,
            pending_reviews,
        })
    }

    /// Paginated human memory browser filtered by state and project scope inside a single
    /// read snapshot (§11.1).
    pub fn list_memories(
        &self,
        req: &HumanMemoriesRequest,
        now_ms: i64,
    ) -> Result<HumanMemoriesResponse, StoreError> {
        self.list_memories_with_page_bytes(req, now_ms, MEMORIES_PAGE_BYTES)
    }

    #[allow(clippy::too_many_lines)]
    pub(crate) fn list_memories_with_page_bytes(
        &self,
        req: &HumanMemoriesRequest,
        now_ms: i64,
        max_page_bytes: usize,
    ) -> Result<HumanMemoriesResponse, StoreError> {
        let conn = self.connection();
        let _snap = ReadSnapshotGuard::begin(conn)?;

        let limit = req
            .limit
            .unwrap_or(DEFAULT_MEMORIES_LIMIT)
            .clamp(1, MAX_MEMORIES_LIMIT);

        let (state_where, version_join) = match req.state {
            MemoryListState::Archived => (
                "m.archived_at IS NOT NULL",
                "COALESCE(m.effective_version_id, m.head_version_id)",
            ),
            MemoryListState::Superseded => (
                "m.archived_at IS NULL AND m.superseded_by IS NOT NULL",
                "COALESCE(m.effective_version_id, m.head_version_id)",
            ),
            MemoryListState::Effective => (
                "m.archived_at IS NULL AND m.superseded_by IS NULL AND m.effective_version_id IS NOT NULL",
                "m.effective_version_id",
            ),
            MemoryListState::Proposed => (
                "m.archived_at IS NULL AND m.superseded_by IS NULL AND m.head_state = 'proposed'",
                "m.head_version_id",
            ),
            MemoryListState::Dismissed => (
                "m.archived_at IS NULL AND m.superseded_by IS NULL AND m.head_state = 'dismissed' AND m.effective_version_id IS NULL",
                "m.head_version_id",
            ),
        };

        let mut total_sql = format!("SELECT COUNT(*) FROM memories m WHERE {state_where}");
        let mut total_params: Vec<&dyn rusqlite::ToSql> = Vec::new();
        let project_id_param: Option<&str> = match &req.project {
            MemoryProjectFilter::All => None,
            MemoryProjectFilter::Global => {
                total_sql.push_str(" AND m.scope = 'global'");
                None
            }
            MemoryProjectFilter::Id(pid) => {
                total_sql.push_str(" AND m.scope = 'project' AND m.project_id = ?1");
                Some(pid.as_str())
            }
        };
        if let Some(pid) = project_id_param.as_ref() {
            total_params.push(pid);
        }

        let raw_total: i64 = conn.query_row(&total_sql, total_params.as_slice(), |r| r.get(0))?;
        let total = usize::try_from(raw_total).map_err(|_| StoreError::CorruptData {
            context: "memories.count",
        })?;

        if total == 0 {
            return Ok(HumanMemoriesResponse {
                items: Vec::new(),
                total: 0,
                next_cursor: None,
            });
        }

        let mut query_sql = format!(
            "SELECT
                m.id, v.id, m.scope, m.project_id, m.lifecycle, m.topic_key,
                v.category, v.stance, v.title, v.body,
                m.head_state, m.effective_version_id, m.effective_basis,
                m.pinned_at, m.archived_at, m.superseded_by,
                v.valid_from, v.valid_to, v.expires_at, v.recorded_at, v.provider
             FROM memories m
             JOIN memory_versions v ON v.id = {version_join}
             WHERE {state_where}"
        );
        let mut query_params: Vec<&dyn rusqlite::ToSql> = Vec::new();
        if let Some(pid) = project_id_param.as_ref() {
            query_sql.push_str(" AND m.scope = 'project' AND m.project_id = ?");
            query_params.push(pid);
        } else if matches!(req.project, MemoryProjectFilter::Global) {
            query_sql.push_str(" AND m.scope = 'global'");
        }

        let cursor_ts: i64;
        let cursor_id: &str;
        if let Some(cursor) = req.cursor.as_ref() {
            cursor_ts = cursor.recorded_at;
            cursor_id = cursor.memory_id.as_str();
            query_sql.push_str(" AND (v.recorded_at < ? OR (v.recorded_at = ? AND m.id > ?))");
            query_params.push(&cursor_ts);
            query_params.push(&cursor_ts);
            query_params.push(&cursor_id);
        }

        let fetch_limit = i64::try_from(limit.saturating_add(1)).unwrap_or(i64::MAX);
        query_sql.push_str(" ORDER BY v.recorded_at DESC, m.id ASC LIMIT ?");
        query_params.push(&fetch_limit);

        let raw_rows = load_raw_memory_list_rows(conn, &query_sql, query_params.as_slice())?;
        let mut items = Vec::with_capacity(raw_rows.len().min(limit));
        let mut items_bytes = 0usize;
        let mut stopped_early = false;

        for (idx, raw) in raw_rows.iter().take(limit).enumerate() {
            let item = hydrate_memory_list_item(conn, raw, now_ms)?;
            let item_len = serde_json::to_vec(&item).map_or(0, |v| v.len());
            let has_more_after_this = idx + 1 < raw_rows.len();
            let probe = HumanMemoriesResponse {
                items: Vec::new(),
                total,
                next_cursor: if has_more_after_this {
                    Some(MemoryListCursor {
                        recorded_at: item.recorded_at,
                        memory_id: item.memory_id.clone(),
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

        let has_more = stopped_early || raw_rows.len() > items.len();
        let next_cursor = if has_more {
            items.last().map(|it| MemoryListCursor {
                recorded_at: it.recorded_at,
                memory_id: it.memory_id.clone(),
            })
        } else {
            None
        };

        Ok(HumanMemoriesResponse {
            items,
            total,
            next_cursor,
        })
    }
}

/// SQL used by `query_page_scope`; kept `pub(crate)` for `EXPLAIN QUERY PLAN` tests.
pub(crate) const PAGE_SCOPE_SQL: &str = concat!(
    "
SELECT
    m.id, m.scope, m.project_id, m.lifecycle, m.topic_key, m.head_state, m.effective_basis,
    m.pinned_at, m.archived_at, m.superseded_by, v.expires_at,
    v.id, v.category, v.stance, v.recorded_at, v.title, v.body,
    v.valid_from, v.valid_to, v.provider, v.native_session_id, v.origin_project_id, v.git_branch
FROM memories m
JOIN memory_versions v ON v.id = m.effective_version_id
WHERE m.scope = ?1
  AND ifnull(m.project_id, '') = ?2
  AND (m.effective_version_id IS NOT NULL OR (m.lifecycle = 'handoff' AND m.head_state = 'proposed'))
  AND m.effective_version_id IS NOT NULL
  AND m.archived_at IS NULL
  AND m.superseded_by IS NULL
  AND (v.expires_at IS NULL OR v.expires_at > ?3)
  AND (v.valid_from IS NULL OR v.valid_from <= ?3)
  AND (v.valid_to IS NULL OR v.valid_to > ?3)
  AND ",
    crate::reflect::agent_visible_version_sql!(),
    "
"
);

/// SQL used by `query_bootstrap_scope`; kept public to crate tests for `EXPLAIN QUERY PLAN` assertions.
pub(crate) const BOOTSTRAP_SCOPE_SQL: &str = concat!(
    "
SELECT
    m.id, m.scope, m.project_id, m.lifecycle, m.head_state, m.effective_basis, m.pinned_at,
    m.archived_at, m.superseded_by, v.expires_at,
    v.id, v.stance, v.recorded_at, v.title, v.body,
    v.valid_from, v.valid_to, v.provider, v.native_session_id, v.origin_project_id, v.git_branch
FROM memories m
JOIN memory_versions v
  ON v.id = CASE
      WHEN m.lifecycle = 'durable' THEN m.effective_version_id
      ELSE COALESCE(m.effective_version_id, m.head_version_id)
  END
WHERE m.scope = ?1
  AND ifnull(m.project_id, '') = ?2
  AND (m.effective_version_id IS NOT NULL OR (m.lifecycle = 'handoff' AND m.head_state = 'proposed'))
  AND m.archived_at IS NULL
  AND m.superseded_by IS NULL
  AND (v.expires_at IS NULL OR v.expires_at > ?3)
  AND (v.valid_from IS NULL OR v.valid_from <= ?3)
  AND (v.valid_to IS NULL OR v.valid_to > ?3)
  AND ",
    crate::reflect::agent_visible_version_sql!(),
    "
"
);

fn query_bootstrap_scope(
    conn: &Connection,
    scope: Scope,
    project_key: &str,
    now_ms: i64,
) -> Result<Vec<RawBootstrapRow>, StoreError> {
    let mut stmt = conn.prepare(BOOTSTRAP_SCOPE_SQL)?;
    let rows = stmt.query_map(params![scope.as_str(), project_key, now_ms], |r| {
        Ok(RawBootstrapRow {
            id: r.get(0)?,
            scope: r.get(1)?,
            project_id: r.get(2)?,
            lifecycle: r.get(3)?,
            head_state: r.get(4)?,
            effective_basis: r.get(5)?,
            pinned_at: r.get(6)?,
            archived_at: r.get(7)?,
            superseded_by: r.get(8)?,
            expires_at: r.get(9)?,
            version_id: r.get(10)?,
            stance: r.get(11)?,
            recorded_at: r.get(12)?,
            title: r.get(13)?,
            body: r.get(14)?,
            valid_from: r.get(15)?,
            valid_to: r.get(16)?,
            provider: r.get(17)?,
            native_session_id: r.get(18)?,
            origin_project_id: r.get(19)?,
            git_branch: r.get(20)?,
        })
    })?;

    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

/// Count all memories currently requiring human review inside an active read snapshot,
/// reusing the exact same candidate queries and review criteria as
/// [`TruthStore::list_pending_reviews`].
pub(crate) fn count_pending_reviews_in_snapshot(conn: &Connection) -> Result<usize, StoreError> {
    let candidate_ids = collect_pending_review_memory_ids(conn)?;
    let filter = PendingReviewFilter::default();
    let mut count = 0usize;
    for mid in candidate_ids {
        if load_review_item_if_pending(conn, &mid, &filter)?.is_some() {
            count += 1;
        }
    }
    Ok(count)
}

/// Count memories requiring human review that belong to the page's scope (either `global`, or
/// `project` matching `project_id`), inside an active read snapshot (§9.2).
fn count_pending_reviews_for_page_in_snapshot(
    conn: &Connection,
    project_id: Option<&ProjectId>,
) -> Result<usize, StoreError> {
    let candidate_ids = collect_pending_review_memory_ids(conn)?;
    let filter = PendingReviewFilter::default();
    let mut count = 0usize;
    for mid in candidate_ids {
        if let Some(item) = load_review_item_if_pending(conn, &mid, &filter)? {
            let in_scope = match item.scope {
                Scope::Global => true,
                Scope::Project => project_id.is_some() && item.project_id.as_ref() == project_id,
            };
            if in_scope {
                count += 1;
            }
        }
    }
    Ok(count)
}

/// Pending-review targets for one non-archived, non-superseded memory (§13.1).
///
/// Single source of truth shared by `list_pending_reviews`, `list_sessions`, and
/// `session_memories` so session pending counts and session memory pending cards never drift
/// from the pending review queue.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PendingMemoryTargets {
    pub(crate) head_version_id: String,
    pub(crate) effective_version_id: Option<String>,
    pub(crate) needs_approval: bool,
    pub(crate) archive_proposal_version_id: Option<String>,
    pub(crate) effective_evidence_stale: bool,
}

impl PendingMemoryTargets {
    /// Whether this pending memory awaits a decision specifically on `shown_version_id` (§13.1):
    /// - new / updated proposal -> `head_version_id`
    /// - open archive proposal -> `archive_proposal_version_id`
    /// - stale effective evidence -> `effective_version_id`
    pub(crate) fn is_pending_for(&self, shown_version_id: &str) -> bool {
        (self.needs_approval && self.head_version_id == shown_version_id)
            || self
                .archive_proposal_version_id
                .as_deref()
                .is_some_and(|vid| vid == shown_version_id)
            || (self.effective_evidence_stale
                && self.effective_version_id.as_deref() == Some(shown_version_id))
    }
}

/// Evaluate pending-review status for one active memory row using the exact same criteria as
/// [`load_review_item_if_pending`], without reading version bodies or evidence details.
pub(crate) fn evaluate_pending_targets(
    conn: &Connection,
    memory_id: &str,
    head_version_id: &str,
    head_state: HeadState,
    effective_version_id: Option<&str>,
    effective_basis: Option<EffectiveBasis>,
) -> Result<(Option<PendingMemoryTargets>, Option<PendingArchiveProposal>), StoreError> {
    let needs_approval = head_state == HeadState::Proposed;
    let pending_archive_proposal = load_open_archive_proposal(conn, memory_id)?;
    let effective_evidence_stale =
        has_unreviewed_stale_evidence(conn, effective_version_id, effective_basis)?;

    if !needs_approval && pending_archive_proposal.is_none() && !effective_evidence_stale {
        return Ok((None, None));
    }

    let targets = PendingMemoryTargets {
        head_version_id: head_version_id.to_string(),
        effective_version_id: effective_version_id.map(str::to_string),
        needs_approval,
        archive_proposal_version_id: pending_archive_proposal
            .as_ref()
            .map(|p| p.version_id.as_str().to_string()),
        effective_evidence_stale,
    };
    Ok((Some(targets), pending_archive_proposal))
}

/// Compute pending-review targets for the entire store ONCE inside an active read snapshot (§13.2).
pub(crate) fn load_all_pending_targets_in_snapshot(
    conn: &Connection,
) -> Result<HashMap<String, PendingMemoryTargets>, StoreError> {
    let candidate_ids = collect_pending_review_memory_ids(conn)?;
    let mut out = HashMap::with_capacity(candidate_ids.len());
    let mut stmt = conn.prepare_cached(
        "SELECT head_version_id, head_state, effective_version_id, effective_basis
         FROM memories
         WHERE id = ?1
           AND archived_at IS NULL
           AND superseded_by IS NULL",
    )?;
    for mid in candidate_ids {
        let row: Option<(String, String, Option<String>, Option<String>)> = stmt
            .query_row(params![mid], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
            })
            .optional()?;
        let Some((head_version_id, head_state_s, effective_version_id, effective_basis_s)) = row
        else {
            continue;
        };
        let head_state = parse_stored::<HeadState>(&head_state_s, "memories.head_state")?;
        let effective_basis = effective_basis_s
            .as_deref()
            .map(|s| parse_stored::<EffectiveBasis>(s, "memories.effective_basis"))
            .transpose()?;
        let (targets, _) = evaluate_pending_targets(
            conn,
            &mid,
            &head_version_id,
            head_state,
            effective_version_id.as_deref(),
            effective_basis,
        )?;
        if let Some(targets) = targets {
            out.insert(mid, targets);
        }
    }
    Ok(out)
}

pub(crate) fn collect_pending_review_memory_ids(
    conn: &Connection,
) -> Result<BTreeSet<String>, StoreError> {
    let mut ids = BTreeSet::new();

    // 1. Proposed heads (ix_memories_proposed).
    {
        let mut stmt = conn.prepare(
            "SELECT id FROM memories
             WHERE head_state = 'proposed' AND archived_at IS NULL AND superseded_by IS NULL",
        )?;
        for row in stmt.query_map([], |r| r.get::<_, String>(0))? {
            ids.insert(row?);
        }
    }

    // 2. Memories with any archive proposal (ix_reviews_propose_archive).
    {
        let mut stmt = conn.prepare(
            "SELECT DISTINCT memory_id FROM memory_reviews WHERE action = 'propose_archive'",
        )?;
        for row in stmt.query_map([], |r| r.get::<_, String>(0))? {
            ids.insert(row?);
        }
    }

    // 3. Unreviewed stale/non-matched evidence (ix_evidence_stale).
    {
        let mut stmt = conn.prepare(
            "SELECT mv.memory_id
             FROM memory_evidence e
             JOIN memory_versions mv ON mv.id = e.version_id
             WHERE e.source_state IN ('stale', 'ambiguous', 'unmatched')
               AND e.stale_reviewed_at IS NULL",
        )?;
        for row in stmt.query_map([], |r| r.get::<_, String>(0))? {
            ids.insert(row?);
        }
    }

    // 4. Versions declaring supersedes (ix_mv_supersedes).
    {
        let mut stmt = conn.prepare(
            "SELECT DISTINCT memory_id
             FROM memory_versions
             WHERE supersedes_memory_id IS NOT NULL",
        )?;
        for row in stmt.query_map([], |r| r.get::<_, String>(0))? {
            ids.insert(row?);
        }
    }

    Ok(ids)
}

struct RawReviewRow {
    memory_id: String,
    scope: String,
    project_id: Option<String>,
    lifecycle: String,
    topic_key: Option<String>,
    head_version_id: String,
    head_state: String,
    head_category: String,
    head_stance: String,
    head_title: String,
    head_body: String,
    head_reason: String,
    head_content_hash: Vec<u8>,
    head_recorded_at: i64,
    head_valid_from: Option<i64>,
    head_valid_to: Option<i64>,
    head_expires_at: Option<i64>,
    head_supersedes_memory_id: Option<String>,
    head_provider: Option<String>,
    head_native_session_id: Option<String>,
    effective_version_id: Option<String>,
    effective_basis: Option<String>,
    pinned_at: Option<i64>,
}

struct RawBootstrapRow {
    id: String,
    scope: String,
    project_id: Option<String>,
    lifecycle: String,
    head_state: String,
    effective_basis: Option<String>,
    pinned_at: Option<i64>,
    archived_at: Option<i64>,
    superseded_by: Option<String>,
    expires_at: Option<i64>,
    version_id: String,
    stance: String,
    recorded_at: i64,
    title: String,
    body: String,
    valid_from: Option<i64>,
    valid_to: Option<i64>,
    provider: Option<String>,
    native_session_id: Option<String>,
    origin_project_id: Option<String>,
    git_branch: Option<String>,
}

struct RawPageRow {
    bootstrap: RawBootstrapRow,
    topic_key: Option<String>,
    category: String,
}

fn query_page_scope(
    conn: &Connection,
    scope: Scope,
    project_key: &str,
    now_ms: i64,
) -> Result<Vec<RawPageRow>, StoreError> {
    let mut stmt = conn.prepare(PAGE_SCOPE_SQL)?;
    let rows = stmt.query_map(params![scope.as_str(), project_key, now_ms], |r| {
        Ok(RawPageRow {
            bootstrap: RawBootstrapRow {
                id: r.get(0)?,
                scope: r.get(1)?,
                project_id: r.get(2)?,
                lifecycle: r.get(3)?,
                head_state: r.get(5)?,
                effective_basis: r.get(6)?,
                pinned_at: r.get(7)?,
                archived_at: r.get(8)?,
                superseded_by: r.get(9)?,
                expires_at: r.get(10)?,
                version_id: r.get(11)?,
                stance: r.get(13)?,
                recorded_at: r.get(14)?,
                title: r.get(15)?,
                body: r.get(16)?,
                valid_from: r.get(17)?,
                valid_to: r.get(18)?,
                provider: r.get(19)?,
                native_session_id: r.get(20)?,
                origin_project_id: r.get(21)?,
                git_branch: r.get(22)?,
            },
            topic_key: r.get(4)?,
            category: r.get(12)?,
        })
    })?;

    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

fn load_raw_review_row(
    conn: &Connection,
    memory_id: &str,
) -> Result<Option<RawReviewRow>, StoreError> {
    conn.query_row(
        "SELECT
            m.id, m.scope, m.project_id, m.lifecycle, m.topic_key,
            m.head_version_id, m.head_state,
            hv.category, hv.stance, hv.title, hv.body, hv.reason,
            hv.content_hash, hv.recorded_at, hv.valid_from, hv.valid_to, hv.expires_at,
            hv.supersedes_memory_id,
            hv.provider, hv.native_session_id,
            m.effective_version_id, m.effective_basis, m.pinned_at
         FROM memories m
         JOIN memory_versions hv ON hv.id = m.head_version_id
         WHERE m.id = ?1
           AND m.archived_at IS NULL
           AND m.superseded_by IS NULL",
        params![memory_id],
        |r| {
            Ok(RawReviewRow {
                memory_id: r.get(0)?,
                scope: r.get(1)?,
                project_id: r.get(2)?,
                lifecycle: r.get(3)?,
                topic_key: r.get(4)?,
                head_version_id: r.get(5)?,
                head_state: r.get(6)?,
                head_category: r.get(7)?,
                head_stance: r.get(8)?,
                head_title: r.get(9)?,
                head_body: r.get(10)?,
                head_reason: r.get(11)?,
                head_content_hash: r.get(12)?,
                head_recorded_at: r.get(13)?,
                head_valid_from: r.get(14)?,
                head_valid_to: r.get(15)?,
                head_expires_at: r.get(16)?,
                head_supersedes_memory_id: r.get(17)?,
                head_provider: r.get(18)?,
                head_native_session_id: r.get(19)?,
                effective_version_id: r.get(20)?,
                effective_basis: r.get(21)?,
                pinned_at: r.get(22)?,
            })
        },
    )
    .optional()
    .map_err(StoreError::from)
}

fn matches_review_filter(raw: &RawReviewRow, scope: Scope, filter: &PendingReviewFilter) -> bool {
    if filter.scope.is_some_and(|s| s != scope) {
        return false;
    }
    if filter
        .project_id
        .as_ref()
        .is_some_and(|pid| raw.project_id.as_deref() != Some(pid.as_str()))
    {
        return false;
    }
    if filter
        .provider
        .as_deref()
        .is_some_and(|p| raw.head_provider.as_deref() != Some(p))
    {
        return false;
    }
    if filter
        .native_session_id
        .as_deref()
        .is_some_and(|s| raw.head_native_session_id.as_deref() != Some(s))
    {
        return false;
    }
    true
}

fn has_unreviewed_stale_evidence(
    conn: &Connection,
    effective_version_id: Option<&str>,
    effective_basis: Option<EffectiveBasis>,
) -> Result<bool, StoreError> {
    let (Some(eff_vid), Some(EffectiveBasis::HumanApproved)) =
        (effective_version_id, effective_basis)
    else {
        return Ok(false);
    };
    let stale: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM memory_evidence
             WHERE version_id = ?1
               AND source_state IN ('stale', 'ambiguous', 'unmatched')
               AND stale_reviewed_at IS NULL
             LIMIT 1",
            params![eff_vid],
            |r| r.get(0),
        )
        .optional()?;
    Ok(stale.is_some())
}

#[allow(clippy::too_many_lines)]
pub(crate) fn load_review_item_if_pending(
    conn: &Connection,
    memory_id: &str,
    filter: &PendingReviewFilter,
) -> Result<Option<PendingReviewItem>, StoreError> {
    let Some(raw) = load_raw_review_row(conn, memory_id)? else {
        return Ok(None);
    };

    let scope = parse_stored::<Scope>(&raw.scope, "memories.scope")?;
    if !matches_review_filter(&raw, scope, filter) {
        return Ok(None);
    }

    let lifecycle = parse_stored::<Lifecycle>(&raw.lifecycle, "memories.lifecycle")?;
    let head_state = parse_stored::<HeadState>(&raw.head_state, "memories.head_state")?;
    let head_category = parse_stored::<Category>(&raw.head_category, "memory_versions.category")?;
    let head_stance = parse_stored::<Stance>(&raw.head_stance, "memory_versions.stance")?;
    let effective_basis = raw
        .effective_basis
        .as_deref()
        .map(|s| parse_stored::<EffectiveBasis>(s, "memories.effective_basis"))
        .transpose()?;
    let head_content_hash = blob_to_hash32(&raw.head_content_hash, "memory_versions.content_hash")?;

    let (targets, pending_archive_proposal) = evaluate_pending_targets(
        conn,
        &raw.memory_id,
        &raw.head_version_id,
        head_state,
        raw.effective_version_id.as_deref(),
        effective_basis,
    )?;
    let Some(targets) = targets else {
        return Ok(None);
    };

    let needs_approval = targets.needs_approval;
    let effective_evidence_stale = targets.effective_evidence_stale;
    // §3.3 / M1-40/M1-47: reuse the single unified supersede status function.
    let pending_supersede = if head_state == HeadState::Proposed {
        match compute_version_supersede_status(
            conn,
            &raw.memory_id,
            &raw.head_version_id,
            raw.head_supersedes_memory_id.as_deref(),
        )? {
            VersionSupersedeStatus::Pending(target) => Some(target.to_snapshot()),
            VersionSupersedeStatus::None
            | VersionSupersedeStatus::Applied
            | VersionSupersedeStatus::Declined => None,
        }
    } else {
        None
    };

    let head_evidence = load_version_evidence(conn, &raw.head_version_id)?;
    // §3.3 / M1-43: attach effective version details so non-head effective versions
    // can be inspected and re-approved via public APIs alone.
    let effective_detail = match raw.effective_version_id.as_deref() {
        Some(eff_vid) if eff_vid == raw.head_version_id => Some(EffectiveVersionReviewInfo {
            version_id: VersionId::from_raw(eff_vid.to_string()),
            category: head_category,
            stance: head_stance,
            title: raw.head_title.clone(),
            body: raw.head_body.clone(),
            reason: raw.head_reason.clone(),
            recorded_at: raw.head_recorded_at,
            valid_from: raw.head_valid_from,
            valid_to: raw.head_valid_to,
            expires_at: raw.head_expires_at,
            content_hash: head_content_hash,
            evidence: head_evidence.clone(),
        }),
        Some(eff_vid) => Some(load_effective_review_info(conn, eff_vid)?),
        None => None,
    };

    let background = crate::reflect::is_version_reflect_output(conn, &raw.head_version_id)?
        || (effective_evidence_stale
            && raw
                .effective_version_id
                .as_deref()
                .map(|vid| crate::reflect::is_version_reflect_output(conn, vid))
                .transpose()?
                .unwrap_or(false));

    if filter.background_only && !background {
        return Ok(None);
    }

    Ok(Some(PendingReviewItem {
        memory_id: MemoryId::from_raw(raw.memory_id),
        scope,
        project_id: raw.project_id.map(ProjectId::from_raw),
        lifecycle,
        topic_key: raw.topic_key,
        head_version_id: VersionId::from_raw(raw.head_version_id),
        head_state,
        head_category,
        head_stance,
        head_title: raw.head_title,
        head_body: raw.head_body,
        head_reason: raw.head_reason,
        head_content_hash,
        head_recorded_at: raw.head_recorded_at,
        head_valid_from: raw.head_valid_from,
        head_valid_to: raw.head_valid_to,
        head_expires_at: raw.head_expires_at,
        head_supersedes_memory_id: raw.head_supersedes_memory_id.map(MemoryId::from_raw),
        head_provider: raw.head_provider,
        head_native_session_id: raw.head_native_session_id,
        effective_version_id: raw.effective_version_id.map(VersionId::from_raw),
        effective_basis,
        effective_detail,
        pinned_at: raw.pinned_at,
        needs_approval,
        pending_archive_proposal,
        pending_supersede,
        head_evidence,
        effective_evidence_stale,
        background,
    }))
}

struct RawEffectiveReviewRow {
    category: String,
    stance: String,
    title: String,
    body: String,
    reason: String,
    recorded_at: i64,
    valid_from: Option<i64>,
    valid_to: Option<i64>,
    expires_at: Option<i64>,
    hash_blob: Vec<u8>,
}

fn load_effective_review_info(
    conn: &Connection,
    version_id: &str,
) -> Result<EffectiveVersionReviewInfo, StoreError> {
    let raw = conn
        .query_row(
            "SELECT category, stance, title, body, reason, recorded_at,
                    valid_from, valid_to, expires_at, content_hash
             FROM memory_versions
             WHERE id = ?1",
            params![version_id],
            |r| {
                Ok(RawEffectiveReviewRow {
                    category: r.get(0)?,
                    stance: r.get(1)?,
                    title: r.get(2)?,
                    body: r.get(3)?,
                    reason: r.get(4)?,
                    recorded_at: r.get(5)?,
                    valid_from: r.get(6)?,
                    valid_to: r.get(7)?,
                    expires_at: r.get(8)?,
                    hash_blob: r.get(9)?,
                })
            },
        )
        .optional()?
        .ok_or(StoreError::CorruptData {
            context: "memories.effective_version_id",
        })?;
    let category = parse_stored::<Category>(&raw.category, "memory_versions.category")?;
    let stance = parse_stored::<Stance>(&raw.stance, "memory_versions.stance")?;
    let content_hash = blob_to_hash32(&raw.hash_blob, "memory_versions.content_hash")?;
    let evidence = load_version_evidence(conn, version_id)?;
    Ok(EffectiveVersionReviewInfo {
        version_id: VersionId::from_raw(version_id.to_string()),
        category,
        stance,
        title: raw.title,
        body: raw.body,
        reason: raw.reason,
        recorded_at: raw.recorded_at,
        valid_from: raw.valid_from,
        valid_to: raw.valid_to,
        expires_at: raw.expires_at,
        content_hash,
        evidence,
    })
}

fn hydrate_bootstrap_entry(
    conn: &Connection,
    raw: RawBootstrapRow,
) -> Result<Option<BootstrapEntry>, StoreError> {
    let scope = parse_stored::<Scope>(&raw.scope, "memories.scope")?;
    let lifecycle = parse_stored::<Lifecycle>(&raw.lifecycle, "memories.lifecycle")?;
    let head_state = parse_stored::<HeadState>(&raw.head_state, "memories.head_state")?;
    let effective_basis = raw
        .effective_basis
        .as_deref()
        .map(|s| parse_stored::<EffectiveBasis>(s, "memories.effective_basis"))
        .transpose()?;
    let stance = parse_stored::<Stance>(&raw.stance, "memory_versions.stance")?;

    // M1-03 & M1-27 / §3.2 & §3.9: re-verify live event fingerprint, author, role, provider,
    // session, project, time window, and non-pasted span in the same read snapshot; skip on any mismatch.
    let verified_quote = if effective_basis == Some(EffectiveBasis::HumanVerbatim) {
        let anchor_at = crate::reflect::load_reflect_anchor_at(conn, &raw.version_id)?
            .unwrap_or(raw.recorded_at);
        let origin = QuoteOrigin {
            scope,
            project_id: raw.project_id.as_deref(),
            origin_project_id: raw.origin_project_id.as_deref(),
            provider: raw.provider.as_deref(),
            native_session_id: raw.native_session_id.as_deref(),
            recorded_at: anchor_at,
        };
        match load_reverified_verbatim_excerpt(conn, &raw.version_id, &origin)? {
            Some(excerpt) => Some(excerpt),
            None => return Ok(None),
        }
    } else {
        None
    };

    Ok(Some(BootstrapEntry {
        id: raw.id,
        lifecycle,
        stance,
        head_state,
        effective_basis,
        is_pinned: raw.pinned_at.is_some(),
        archived_at: raw.archived_at,
        superseded_by: raw.superseded_by,
        expires_at: raw.expires_at,
        valid_from: raw.valid_from,
        valid_to: raw.valid_to,
        recorded_at: raw.recorded_at,
        title: raw.title,
        body: raw.body,
        verified_quote,
        provider: raw.provider,
        git_branch: raw.git_branch,
    }))
}

fn hydrate_page_entry(conn: &Connection, raw: RawPageRow) -> Result<Option<PageEntry>, StoreError> {
    let scope = parse_stored::<Scope>(&raw.bootstrap.scope, "memories.scope")?;
    let category = parse_stored::<Category>(&raw.category, "memory_versions.category")?;
    let Some(entry) = hydrate_bootstrap_entry(conn, raw.bootstrap)? else {
        return Ok(None);
    };
    Ok(Some(PageEntry {
        id: entry.id,
        scope,
        lifecycle: entry.lifecycle,
        category,
        stance: entry.stance,
        head_state: entry.head_state,
        effective_basis: entry.effective_basis,
        topic_key: raw.topic_key,
        is_pinned: entry.is_pinned,
        archived_at: entry.archived_at,
        superseded_by: entry.superseded_by,
        expires_at: entry.expires_at,
        valid_from: entry.valid_from,
        valid_to: entry.valid_to,
        recorded_at: entry.recorded_at,
        title: entry.title,
        body: entry.body,
        verified_quote: entry.verified_quote,
        provider: entry.provider,
        git_branch: entry.git_branch,
    }))
}

pub(crate) fn load_open_archive_proposal(
    conn: &Connection,
    memory_id: &str,
) -> Result<Option<PendingArchiveProposal>, StoreError> {
    // §3.3 / M1-50: order strictly by monotonic autoincrement `seq`, immune to clock rollback.
    let row: Option<(String, String, String, Option<String>, i64)> = conn
        .query_row(
            "SELECT id, version_id, action, reason, recorded_at
             FROM memory_reviews
             WHERE memory_id = ?1
               AND action IN ('propose_archive', 'dismiss_archive', 'archive', 'restore')
             ORDER BY seq DESC
             LIMIT 1",
            params![memory_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .optional()?;

    match row {
        Some((id, version_id, action, reason, recorded_at)) if action == "propose_archive" => {
            Ok(Some(PendingArchiveProposal {
                review_id: ReviewId::from_raw(id),
                version_id: VersionId::from_raw(version_id),
                reason,
                recorded_at,
            }))
        }
        _ => Ok(None),
    }
}

struct RawEvidenceSummaryRow {
    ord: i64,
    quote: Option<String>,
    event_id: Option<String>,
    source_state: String,
    span_start: Option<i64>,
    span_end: Option<i64>,
    denial_reasons: Option<String>,
    gate_version: Option<i64>,
    checked_at: Option<i64>,
}

pub(crate) fn load_version_evidence(
    conn: &Connection,
    version_id: &str,
) -> Result<Vec<EvidenceSummary>, StoreError> {
    let mut stmt = conn.prepare(
        "SELECT ord, quote, event_id, source_state, span_start, span_end,
                denial_reasons, gate_version, checked_at
         FROM memory_evidence
         WHERE version_id = ?1
         ORDER BY ord ASC",
    )?;
    let rows = stmt.query_map(params![version_id], |r| {
        Ok(RawEvidenceSummaryRow {
            ord: r.get(0)?,
            quote: r.get(1)?,
            event_id: r.get(2)?,
            source_state: r.get(3)?,
            span_start: r.get(4)?,
            span_end: r.get(5)?,
            denial_reasons: r.get(6)?,
            gate_version: r.get(7)?,
            checked_at: r.get(8)?,
        })
    })?;

    let mut out = Vec::new();
    for row in rows {
        let raw = row?;
        let source_state =
            parse_stored::<SourceState>(&raw.source_state, "memory_evidence.source_state")?;
        let span = match (raw.span_start, raw.span_end) {
            (Some(s), Some(e)) => {
                let start = usize::try_from(s).map_err(|_| StoreError::CorruptData {
                    context: "memory_evidence.span_start",
                })?;
                let end = usize::try_from(e).map_err(|_| StoreError::CorruptData {
                    context: "memory_evidence.span_end",
                })?;
                Some(QuotedSpan::new(start, end))
            }
            (None, None) => None,
            _ => {
                return Err(StoreError::CorruptData {
                    context: "memory_evidence.span_bounds",
                });
            }
        };
        let denial_reasons: Vec<PromotionDenialReason> = match raw.denial_reasons.as_deref() {
            Some(json) => parse_json(json, "memory_evidence.denial_reasons")?,
            None => Vec::new(),
        };
        let gate_version = raw
            .gate_version
            .map(|v| {
                u32::try_from(v).map_err(|_| StoreError::CorruptData {
                    context: "memory_evidence.gate_version",
                })
            })
            .transpose()?;

        out.push(EvidenceSummary {
            ord: raw.ord,
            quote: raw.quote,
            event_id: raw.event_id.map(EventId::from_raw),
            source_state,
            span,
            denial_reasons,
            gate_version,
            checked_at: raw.checked_at,
        });
    }
    Ok(out)
}

struct LiveVerbatimEvidenceRow {
    provider: String,
    dedupe_key: String,
    stored_quote: Option<String>,
    stored_stamp: Vec<u8>,
    span_start: i64,
    span_end: i64,
}

#[cfg(test)]
std::thread_local! {
    static VERBATIM_REVERIFY_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(crate) fn take_verbatim_reverify_calls() -> usize {
    VERBATIM_REVERIFY_CALLS.with(|c| c.replace(0))
}

/// Re-verify live L1 event fingerprint, author, role, provider, session, project, time window,
/// and non-pasted span for a `human_verbatim` memory inside the current read snapshot
/// (§3.2, §3.6, §3.9). Returns `None` on ANY discrepancy (no `quote` fallback).
pub(crate) fn load_reverified_verbatim_excerpt(
    conn: &Connection,
    version_id: &str,
    origin: &QuoteOrigin<'_>,
) -> Result<Option<String>, StoreError> {
    #[cfg(test)]
    VERBATIM_REVERIFY_CALLS.with(|c| c.set(c.get().saturating_add(1)));

    let row = conn
        .prepare_cached(
            "SELECT ev.provider, ev.dedupe_key,
                    e.quote, e.evidence_stamp, e.span_start, e.span_end
             FROM memory_evidence e
             JOIN events ev ON ev.id = e.event_id
             WHERE e.version_id = ?1
               AND e.source_state = 'matched'
               AND e.evidence_stamp IS NOT NULL
               AND e.span_start IS NOT NULL
               AND e.span_end IS NOT NULL
             ORDER BY e.ord ASC
             LIMIT 1",
        )?
        .query_row(params![version_id], |r| {
            Ok(LiveVerbatimEvidenceRow {
                provider: r.get(0)?,
                dedupe_key: r.get(1)?,
                stored_quote: r.get(2)?,
                stored_stamp: r.get(3)?,
                span_start: r.get(4)?,
                span_end: r.get(5)?,
            })
        })
        .optional()?;

    let Some(raw) = row else {
        return Ok(None);
    };
    let message = (raw.provider.as_str(), raw.dedupe_key.as_str());
    let testimony = match examine_message(conn, origin, message, raw.stored_quote.as_deref()) {
        Ok(Ok(testimony)) => testimony,
        // Only this memory is left out if what it relies on cannot be read.
        Ok(Err(_)) | Err(StoreError::CorruptData { .. }) => return Ok(None),
        Err(err) => return Err(err),
    };
    let Some(event) = testimony.reading_matching_stamp(&raw.stored_stamp) else {
        return Ok(None);
    };

    let (Ok(start), Ok(end)) = (
        usize::try_from(raw.span_start),
        usize::try_from(raw.span_end),
    ) else {
        return Ok(None);
    };
    let span = QuotedSpan::new(start, end);
    if span.is_empty() || event.quoted_spans.iter().any(|qs| qs.overlaps(span)) {
        return Ok(None);
    }

    let Some(slice) = slice_by_char_span(&event.text, span) else {
        return Ok(None);
    };
    let Some(stored_quote) = raw.stored_quote.as_deref() else {
        return Ok(None);
    };
    if slice.trim().is_empty() || normalize_quote(slice) != normalize_quote(stored_quote) {
        return Ok(None);
    }

    Ok(Some(slice.to_string()))
}

pub(crate) struct RawMemoryListRow {
    pub(crate) memory_id: String,
    pub(crate) version_id: String,
    pub(crate) scope: String,
    pub(crate) project_id: Option<String>,
    pub(crate) lifecycle: String,
    pub(crate) topic_key: Option<String>,
    pub(crate) category: String,
    pub(crate) stance: String,
    pub(crate) title: String,
    pub(crate) body: String,
    pub(crate) head_state: String,
    pub(crate) effective_version_id: Option<String>,
    pub(crate) effective_basis: Option<String>,
    pub(crate) pinned_at: Option<i64>,
    pub(crate) archived_at: Option<i64>,
    pub(crate) superseded_by: Option<String>,
    pub(crate) valid_from: Option<i64>,
    pub(crate) valid_to: Option<i64>,
    pub(crate) expires_at: Option<i64>,
    pub(crate) recorded_at: i64,
    pub(crate) provider: Option<String>,
}

fn load_raw_memory_list_rows(
    conn: &Connection,
    sql: &str,
    params: &[&dyn rusqlite::ToSql],
) -> Result<Vec<RawMemoryListRow>, StoreError> {
    let mut stmt = conn.prepare(sql)?;
    let rows = stmt.query_map(params, |r| {
        Ok(RawMemoryListRow {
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
        })
    })?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

pub(crate) fn hydrate_memory_list_item(
    conn: &Connection,
    raw: &RawMemoryListRow,
    now_ms: i64,
) -> Result<MemoryListItem, StoreError> {
    let scope = parse_stored::<Scope>(&raw.scope, "memories.scope")?;
    let lifecycle = parse_stored::<Lifecycle>(&raw.lifecycle, "memories.lifecycle")?;
    let category = parse_stored::<Category>(&raw.category, "memory_versions.category")?;
    let stance = parse_stored::<Stance>(&raw.stance, "memory_versions.stance")?;
    let head_state = parse_stored::<HeadState>(&raw.head_state, "memories.head_state")?;
    let effective_basis = raw
        .effective_basis
        .as_deref()
        .map(|s| parse_stored::<EffectiveBasis>(s, "memories.effective_basis"))
        .transpose()?;

    let (body_excerpt, body_chars) = excerpt_chars(&raw.body, MAX_MEMORY_EXCERPT_CHARS);
    let has_pending_update =
        raw.effective_version_id.is_some() && head_state == HeadState::Proposed;
    let active_now = is_memory_active_at(
        raw.archived_at,
        raw.superseded_by.as_deref(),
        raw.expires_at,
        raw.valid_from,
        raw.valid_to,
        now_ms,
    );
    let approved_at = load_version_last_approved_at(conn, &raw.memory_id, &raw.version_id)?;
    let background = crate::reflect::is_version_reflect_output(conn, &raw.version_id)?;

    Ok(MemoryListItem {
        memory_id: MemoryId::from_raw(raw.memory_id.clone()),
        version_id: VersionId::from_raw(raw.version_id.clone()),
        scope,
        project_id: raw.project_id.clone().map(ProjectId::from_raw),
        lifecycle,
        topic_key: raw.topic_key.clone(),
        category,
        stance,
        title: raw.title.clone(),
        body_excerpt,
        body_chars,
        head_state,
        effective_basis,
        has_pending_update,
        pinned: raw.pinned_at.is_some(),
        archived_at: raw.archived_at,
        superseded_by: raw.superseded_by.clone().map(MemoryId::from_raw),
        valid_from: raw.valid_from,
        valid_to: raw.valid_to,
        expires_at: raw.expires_at,
        active_now,
        recorded_at: raw.recorded_at,
        approved_at,
        provider: raw.provider.clone(),
        background,
    })
}

fn load_version_last_approved_at(
    conn: &Connection,
    memory_id: &str,
    version_id: &str,
) -> Result<Option<i64>, StoreError> {
    conn.prepare_cached(
        "SELECT recorded_at
         FROM memory_reviews
         WHERE memory_id = ?1
           AND version_id = ?2
           AND action = 'approve'
           AND actor = 'human'
         ORDER BY seq DESC
         LIMIT 1",
    )?
    .query_row(params![memory_id, version_id], |r| r.get(0))
    .optional()
    .map_err(StoreError::from)
}

fn excerpt_chars(text: &str, max_chars: usize) -> (String, usize) {
    let mut total = 0usize;
    let mut cut_byte = None;
    for (byte_idx, _) in text.char_indices() {
        if total == max_chars {
            cut_byte = Some(byte_idx);
        }
        total += 1;
    }
    let excerpt = match cut_byte {
        Some(end) => text.get(..end).unwrap_or("").to_string(),
        None => text.to_string(),
    };
    (excerpt, total)
}
