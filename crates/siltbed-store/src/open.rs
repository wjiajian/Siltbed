//! Read-only truth-store queries for `open` (memory & transcript events), `status`, and
//! `list_projects` (§3.14).
//!
//! Every public method runs inside a single `DEFERRED` read snapshot and reads all text
//! directly from `store.db`.

use std::collections::{HashMap, HashSet};

use rusqlite::{Connection, OptionalExtension, Row, params};
use siltbed_core::api::human::{
    MemoryHistory, MemoryHistoryAnchor, MemoryHistoryOutcome, MemoryReviewAction,
    MemoryReviewActionItem, MemoryReviewActor, MemoryVersionProvenance,
};
use siltbed_core::api::limits::{MAX_MEMORY_HISTORY_ACTIONS, MAX_MEMORY_HISTORY_VERSIONS};
use siltbed_core::api::read::{
    EventText, EventWindow, EvidenceBrief, IssueCount, MAX_NEIGHBOR_CHARS, MAX_NEIGHBOR_EVENTS,
    MAX_OPEN_EVENT_CHARS, MAX_OTHER_VERSIONS, MemoryDetail, MemoryRef, OpenEventsOutcome,
    OpenEventsRequest, ProjectPathAlias, ProjectSummary, StoreStatus, VersionDetail, VersionMeta,
};
use siltbed_core::api::rpc::OpenOutcome;
use siltbed_core::ids::{EventId, MemoryId, ProjectId, SessionId, VersionId};
use siltbed_core::ingest::ProjectAliasKind;
use siltbed_core::model::{
    AuthorKind, Category, EffectiveBasis, HeadState, Lifecycle, ProjectKind, RefKind, Scope,
    SourceState, Stance, TranscriptRole,
};

use crate::evidence::QuoteOrigin;
use crate::maintenance::read_purge_cleanup_pending;
use crate::memory::{blob_to_hash32, load_active_pending_supersede, load_memory};
use crate::queries::{
    count_pending_reviews_in_snapshot, load_open_archive_proposal, load_reverified_verbatim_excerpt,
};
use crate::truth::{ReadSnapshotGuard, TruthStore};
use crate::verify::read_verified_position;
use crate::{StoreError, parse_stored};

pub(crate) const OPEN_MEMORY_SQL: &str = "
SELECT scope, project_id, lifecycle, topic_key,
       head_version_id, head_state,
       effective_version_id, effective_basis,
       superseded_by, pinned_at, archived_at
FROM memories
WHERE id = ?1
";

pub(crate) const OPEN_MEMORY_DISMISSED_VERSIONS_SQL: &str = "
SELECT DISTINCT version_id
FROM memory_reviews
WHERE memory_id = ?1 AND action = 'dismiss'
";

pub(crate) const OPEN_MEMORY_VERSION_SQL: &str = "
SELECT id, category, stance, author_kind, recorded_at, expires_at,
       valid_from, valid_to, title, body, reason,
       origin_project_id, provider, native_session_id, content_hash
FROM memory_versions
WHERE memory_id = ?1 AND id = ?2
";

pub(crate) const OPEN_MEMORY_REFS_SQL: &str = "
SELECT kind, value
FROM memory_refs
WHERE version_id = ?1
ORDER BY kind ASC, value ASC
";

pub(crate) const OPEN_MEMORY_EVIDENCE_SQL: &str = "
SELECT ord, quote, event_id, source_state
FROM memory_evidence
WHERE version_id = ?1
ORDER BY ord ASC
";

pub(crate) const OPEN_MEMORY_OTHER_VERSIONS_SQL: &str = "
SELECT id, category, stance, author_kind, recorded_at, expires_at, valid_from, valid_to
FROM memory_versions
WHERE memory_id = ?1
ORDER BY recorded_at DESC, id DESC
";

pub(crate) const OPEN_EVENT_BY_ID_SQL: &str = "
SELECT id, role, author_kind, occurred_at, text
FROM events
WHERE id = ?1
";

pub(crate) const OPEN_EVENT_EXPLICIT_SESSION_SQL: &str = "
SELECT s.id, s.provider, s.native_session_id, s.project_id, se.ordinal
FROM session_events se
JOIN sessions s ON s.id = se.session_id
WHERE se.session_id = ?1 AND se.event_id = ?2
";

pub(crate) const OPEN_EVENT_DEFAULT_SESSION_SQL: &str = "
SELECT s.id, s.provider, s.native_session_id, s.project_id, se.ordinal
FROM session_events se
JOIN sessions s ON s.id = se.session_id
WHERE se.event_id = ?1
ORDER BY se.inherited ASC, se.session_id ASC
LIMIT 1
";

pub(crate) const OPEN_EVENTS_BEFORE_SQL: &str = "
SELECT e.id, se.ordinal, e.role, e.author_kind, e.occurred_at, e.text
FROM session_events se
JOIN events e ON e.id = se.event_id
WHERE se.session_id = ?1
  AND (se.ordinal, se.event_id) < (?2, ?3)
ORDER BY se.ordinal DESC, se.event_id DESC
LIMIT ?4
";

pub(crate) const OPEN_EVENTS_AFTER_SQL: &str = "
SELECT e.id, se.ordinal, e.role, e.author_kind, e.occurred_at, e.text
FROM session_events se
JOIN events e ON e.id = se.event_id
WHERE se.session_id = ?1
  AND (se.ordinal, se.event_id) > (?2, ?3)
ORDER BY se.ordinal ASC, se.event_id ASC
LIMIT ?4
";

pub(crate) const COUNT_SOURCES_SQL: &str = "SELECT COUNT(*) FROM sources";
pub(crate) const COUNT_SESSIONS_SQL: &str = "SELECT COUNT(*) FROM sessions";
pub(crate) const COUNT_EVENTS_SQL: &str = "SELECT COUNT(*) FROM events";
pub(crate) const COUNT_ACTIVE_MEMORIES_SQL: &str = "
SELECT COUNT(*)
FROM memories
WHERE effective_version_id IS NOT NULL
  AND archived_at IS NULL
  AND superseded_by IS NULL
";
pub(crate) const COUNT_ISSUES_BY_REASON_SQL: &str = "
SELECT reason, COUNT(*)
FROM ingest_issues
GROUP BY reason
ORDER BY reason ASC
";
pub(crate) const LATEST_CHANGE_SEQ_SQL: &str = "SELECT COALESCE(MAX(seq), 0) FROM change_log";

pub(crate) const LIST_PROJECTS_SQL: &str = "
SELECT id, name, kind, merged_into
FROM projects
";

pub(crate) const LIST_PROJECT_ALIASES_SQL: &str = "
SELECT project_id, kind, value
FROM project_aliases
";

pub(crate) const COUNT_SESSIONS_BY_PROVIDER_SQL: &str = "
SELECT provider, COUNT(*)
FROM sessions
GROUP BY provider
";

pub(crate) const COUNT_EVENTS_BY_PROVIDER_SQL: &str = "
SELECT provider, COUNT(*)
FROM events
GROUP BY provider
";

pub(crate) const LAST_OK_BY_PROVIDER_SQL: &str = "
SELECT provider, MAX(last_ok_at)
FROM sources
GROUP BY provider
";

pub(crate) const MEMORY_HISTORY_VERSIONS_SQL: &str = "
SELECT mv.id, mv.author_kind, mv.provider, mv.native_session_id, s.id, mv.recorded_at,
       EXISTS(SELECT 1 FROM reflect_outputs ro WHERE ro.version_id = mv.id)
FROM memory_versions mv
LEFT JOIN sessions s
  ON s.provider = mv.provider AND s.native_session_id = mv.native_session_id
WHERE mv.memory_id = ?1
ORDER BY mv.recorded_at DESC, mv.id DESC
LIMIT ?2
";

pub(crate) const MEMORY_HISTORY_ACTIONS_SQL: &str = "
SELECT action, actor, version_id, reason, recorded_at
FROM memory_reviews
WHERE memory_id = ?1
ORDER BY seq DESC
LIMIT ?2
";

pub(crate) const MEMORY_HISTORY_ANCHOR_EVENT_SQL: &str = "
SELECT e.id
FROM session_events se
JOIN events e ON e.id = se.event_id
WHERE se.session_id = ?1
  AND e.occurred_at IS NOT NULL
  AND e.occurred_at <= ?2
ORDER BY se.ordinal DESC, se.event_id DESC
LIMIT 1
";

/// Per-provider persisted counts and last successful read time (`silt source list`, §8.5).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SourceProviderStats {
    pub sessions: usize,
    pub events: usize,
    pub last_ok_at: Option<i64>,
}

impl TruthStore {
    /// Open one memory with the full text of the selected version (defaulting to `effective`,
    /// or `head` when none is effective), its refs and evidence briefs, and metadata for up to
    /// [`MAX_OTHER_VERSIONS`] other versions (§3.14).
    ///
    /// When `include_human_only == false`, archived memories are still returned, while dismissed
    /// versions return `None` and are excluded from `other_versions`.
    pub fn open_memory(
        &self,
        memory_id: &MemoryId,
        version_id: Option<&VersionId>,
        include_human_only: bool,
        now_ms: i64,
    ) -> Result<Option<MemoryDetail>, StoreError> {
        match self.open_memory_outcome(memory_id, version_id, include_human_only, now_ms)? {
            OpenOutcome::Memory(detail) => Ok(Some(*detail)),
            _ => Ok(None),
        }
    }

    /// Open one memory in a single read snapshot, distinguishing missing memories, missing
    /// versions, and dismissed versions hidden from agents (§3.14).
    pub fn open_memory_outcome(
        &self,
        memory_id: &MemoryId,
        version_id: Option<&VersionId>,
        include_human_only: bool,
        now_ms: i64,
    ) -> Result<OpenOutcome, StoreError> {
        let conn = self.connection();
        let _snap = ReadSnapshotGuard::begin(conn)?;

        let Some(mem) = load_memory_header(conn, memory_id.as_str())? else {
            return Ok(OpenOutcome::MemoryNotFound);
        };

        if !include_human_only
            && crate::reflect::is_memory_hidden_from_agent(
                conn,
                memory_id.as_str(),
                mem.effective_version_id.as_deref(),
            )?
        {
            return Ok(OpenOutcome::MemoryNotFound);
        }

        let target_vid = match version_id {
            Some(vid) => vid.as_str().to_string(),
            None => mem
                .effective_version_id
                .clone()
                .unwrap_or_else(|| mem.head_version_id.clone()),
        };

        if !include_human_only
            && crate::reflect::is_version_hidden_from_agent(
                conn,
                &target_vid,
                mem.effective_version_id.as_deref(),
            )?
        {
            return Ok(OpenOutcome::VersionNotFound);
        }

        let dismissed_versions = if include_human_only {
            HashSet::new()
        } else {
            load_dismissed_versions(conn, memory_id.as_str(), &mem)?
        };

        if !include_human_only && dismissed_versions.contains(&target_vid) {
            return Ok(OpenOutcome::VersionDismissed);
        }

        let Some(ver) = load_version_full(conn, memory_id.as_str(), &target_vid)? else {
            return Ok(OpenOutcome::VersionNotFound);
        };

        let unverified = compute_unverified(conn, &mem, &ver, now_ms)?;
        let refs = load_memory_refs(conn, &target_vid)?;
        let evidence = load_evidence_briefs(conn, &target_vid)?;
        let (other_versions, other_versions_total) = load_other_versions(
            conn,
            memory_id.as_str(),
            &target_vid,
            mem.effective_version_id.as_deref(),
            include_human_only,
            &dismissed_versions,
        )?;

        Ok(OpenOutcome::Memory(Box::new(MemoryDetail {
            memory_id: memory_id.clone(),
            scope: mem.scope,
            project_id: mem.project_id.map(ProjectId::from_raw),
            lifecycle: mem.lifecycle,
            topic_key: mem.topic_key,
            head_version_id: VersionId::from_raw(mem.head_version_id),
            head_state: mem.head_state,
            effective_version_id: mem.effective_version_id.map(VersionId::from_raw),
            effective_basis: mem.effective_basis,
            superseded_by: mem.superseded_by.map(MemoryId::from_raw),
            pinned_at: mem.pinned_at,
            archived_at: mem.archived_at,
            version: VersionDetail {
                meta: ver.meta,
                content_hash: ver.content_hash,
                title: ver.title,
                body: ver.body,
                reason: ver.reason,
                refs,
                evidence,
            },
            unverified,
            other_versions,
            other_versions_total,
        })))
    }

    /// Open a transcript message from `store.db` together with up to [`MAX_NEIGHBOR_EVENTS`]
    /// messages before and after it in the same session (§3.14).
    ///
    /// When `req.session_id` is `None`, prefers a session where `inherited = 0`.
    pub fn open_events(&self, req: &OpenEventsRequest) -> Result<OpenEventsOutcome, StoreError> {
        let conn = self.connection();
        let _snap = ReadSnapshotGuard::begin(conn)?;

        let Some(target) = load_event_row(conn, req.event_id.as_str())? else {
            return Ok(OpenEventsOutcome::EventNotFound);
        };

        let session = if let Some(sid) = req.session_id.as_ref() {
            let Some(sess) =
                load_event_explicit_session(conn, sid.as_str(), req.event_id.as_str())?
            else {
                return Ok(OpenEventsOutcome::NotInSession);
            };
            sess
        } else {
            let Some(sess) = load_event_default_session(conn, req.event_id.as_str())? else {
                return Ok(OpenEventsOutcome::EventNotFound);
            };
            sess
        };

        let before_limit = req.before.min(MAX_NEIGHBOR_EVENTS);
        let after_limit = req.after.min(MAX_NEIGHBOR_EVENTS);

        let before = if before_limit == 0 {
            Vec::new()
        } else {
            let mut rows = load_neighbor_events(
                conn,
                OPEN_EVENTS_BEFORE_SQL,
                &session.session_id,
                session.ordinal,
                &target.event_id,
                before_limit,
            )?;
            rows.reverse();
            rows
        };

        let after = if after_limit == 0 {
            Vec::new()
        } else {
            load_neighbor_events(
                conn,
                OPEN_EVENTS_AFTER_SQL,
                &session.session_id,
                session.ordinal,
                &target.event_id,
                after_limit,
            )?
        };

        let (text, text_from, total_chars) =
            slice_event_text(&target.text, req.text_from, MAX_OPEN_EVENT_CHARS);
        let event = EventText {
            event_id: EventId::from_raw(target.event_id),
            ordinal: session.ordinal,
            role: target.role,
            author_kind: target.author_kind,
            occurred_at: target.occurred_at,
            text,
            text_from,
            total_chars,
        };

        Ok(OpenEventsOutcome::Found(Box::new(EventWindow {
            session_id: SessionId::from_raw(session.session_id),
            provider: session.provider,
            native_session_id: session.native_session_id,
            project_id: session.project_id.map(ProjectId::from_raw),
            before,
            event,
            after,
        })))
    }

    /// Snapshot counts and verification/cleanup progress for `status` (§3.14).
    pub fn store_status(&self) -> Result<StoreStatus, StoreError> {
        let conn = self.connection();
        let _snap = ReadSnapshotGuard::begin(conn)?;

        let sources = query_count(conn, COUNT_SOURCES_SQL, "sources.count")?;
        let sessions = query_count(conn, COUNT_SESSIONS_SQL, "sessions.count")?;
        let events = query_count(conn, COUNT_EVENTS_SQL, "events.count")?;
        let active_memories = query_count(conn, COUNT_ACTIVE_MEMORIES_SQL, "memories.active")?;
        let pending_reviews = count_pending_reviews_in_snapshot(conn)?;

        let mut issues = Vec::new();
        {
            let mut stmt = conn.prepare_cached(COUNT_ISSUES_BY_REASON_SQL)?;
            let mut rows = stmt.query([])?;
            while let Some(row) = rows.next()? {
                let code: String = row.get(0)?;
                let raw_count: i64 = row.get(1)?;
                let count = usize::try_from(raw_count).map_err(|_| StoreError::CorruptData {
                    context: "ingest_issues.count",
                })?;
                issues.push(IssueCount { code, count });
            }
        }

        let latest_seq: i64 = conn
            .prepare_cached(LATEST_CHANGE_SEQ_SQL)?
            .query_row([], |r| r.get(0))?;
        let (verified_seq, _) = read_verified_position(conn)?;
        let purge_cleanup_pending = read_purge_cleanup_pending(conn)?.is_some();

        Ok(StoreStatus {
            sources,
            sessions,
            events,
            active_memories,
            pending_reviews,
            issues,
            latest_seq,
            verified_seq,
            purge_cleanup_pending,
        })
    }

    /// List all known projects with their aliases in a single read snapshot (§3.14).
    pub fn list_projects(&self) -> Result<Vec<ProjectSummary>, StoreError> {
        let _snap = ReadSnapshotGuard::begin(self.connection())?;
        self.list_projects_in_snapshot()
    }

    pub(crate) fn list_projects_in_snapshot(&self) -> Result<Vec<ProjectSummary>, StoreError> {
        let conn = self.connection();

        let mut aliases_by_project: HashMap<String, Vec<ProjectPathAlias>> = HashMap::new();
        {
            let mut stmt = conn.prepare_cached(LIST_PROJECT_ALIASES_SQL)?;
            let mut rows = stmt.query([])?;
            while let Some(row) = rows.next()? {
                let pid: String = row.get(0)?;
                let kind_s: String = row.get(1)?;
                let path: String = row.get(2)?;
                let kind = parse_stored::<ProjectAliasKind>(&kind_s, "project_aliases.kind")?;
                aliases_by_project
                    .entry(pid)
                    .or_default()
                    .push(ProjectPathAlias { kind, path });
            }
        }

        let mut out = Vec::new();
        {
            let mut stmt = conn.prepare_cached(LIST_PROJECTS_SQL)?;
            let mut rows = stmt.query([])?;
            while let Some(row) = rows.next()? {
                let id: String = row.get(0)?;
                let name: String = row.get(1)?;
                let kind_s: String = row.get(2)?;
                let merged_into: Option<String> = row.get(3)?;
                let kind = parse_stored::<ProjectKind>(&kind_s, "projects.kind")?;

                let mut path_aliases = aliases_by_project.remove(&id).unwrap_or_default();
                path_aliases.sort_by(|a, b| a.kind.cmp(&b.kind).then_with(|| a.path.cmp(&b.path)));

                out.push(ProjectSummary {
                    project_id: ProjectId::from_raw(id),
                    name,
                    kind,
                    merged_into: merged_into.map(ProjectId::from_raw),
                    path_aliases,
                });
            }
        }

        out.sort_by(|a, b| {
            a.name
                .cmp(&b.name)
                .then_with(|| a.project_id.cmp(&b.project_id))
        });
        Ok(out)
    }

    /// Aggregate persisted sessions, events, and latest `last_ok_at` per provider in a single
    /// read snapshot (`silt source list`, §8.5).
    pub fn source_stats(&self) -> Result<HashMap<String, SourceProviderStats>, StoreError> {
        let conn = self.connection();
        let _snap = ReadSnapshotGuard::begin(conn)?;

        let mut out: HashMap<String, SourceProviderStats> = HashMap::new();
        {
            let mut stmt = conn.prepare_cached(COUNT_SESSIONS_BY_PROVIDER_SQL)?;
            let mut rows = stmt.query([])?;
            while let Some(row) = rows.next()? {
                let provider: String = row.get(0)?;
                let raw: i64 = row.get(1)?;
                let count = usize::try_from(raw).map_err(|_| StoreError::CorruptData {
                    context: "sessions.count",
                })?;
                out.entry(provider).or_default().sessions = count;
            }
        }
        {
            let mut stmt = conn.prepare_cached(COUNT_EVENTS_BY_PROVIDER_SQL)?;
            let mut rows = stmt.query([])?;
            while let Some(row) = rows.next()? {
                let provider: String = row.get(0)?;
                let raw: i64 = row.get(1)?;
                let count = usize::try_from(raw).map_err(|_| StoreError::CorruptData {
                    context: "events.count",
                })?;
                out.entry(provider).or_default().events = count;
            }
        }
        {
            let mut stmt = conn.prepare_cached(LAST_OK_BY_PROVIDER_SQL)?;
            let mut rows = stmt.query([])?;
            while let Some(row) = rows.next()? {
                let provider: String = row.get(0)?;
                let last_ok_at: Option<i64> = row.get(1)?;
                out.entry(provider).or_default().last_ok_at = last_ok_at;
            }
        }
        Ok(out)
    }

    /// Return version provenance, audit review actions, and the nearest preceding session anchor
    /// message for a memory inside a single read snapshot (§11.1).
    pub fn memory_history(&self, memory_id: &MemoryId) -> Result<MemoryHistoryOutcome, StoreError> {
        self.memory_history_for_version(memory_id, None)
    }

    /// Return version provenance, audit review actions, current pending archive/supersede state,
    /// and the nearest preceding session anchor for `version_id` (defaulting to `head_version_id`)
    /// inside a single read snapshot (§11.1, §11.4, §12.4).
    pub fn memory_history_for_version(
        &self,
        memory_id: &MemoryId,
        version_id: Option<&VersionId>,
    ) -> Result<MemoryHistoryOutcome, StoreError> {
        let conn = self.connection();
        let _snap = ReadSnapshotGuard::begin(conn)?;

        let Some(mem) = load_memory(conn, memory_id.as_str())? else {
            return Ok(MemoryHistoryOutcome::NotFound);
        };

        let raw_versions_total: i64 = conn
            .prepare_cached("SELECT COUNT(*) FROM memory_versions WHERE memory_id = ?1")?
            .query_row(params![memory_id.as_str()], |r| r.get(0))?;
        let versions_total =
            usize::try_from(raw_versions_total).map_err(|_| StoreError::CorruptData {
                context: "memory_versions.count",
            })?;

        let versions = load_history_versions(conn, memory_id.as_str())?;

        let raw_actions_total: i64 = conn
            .prepare_cached("SELECT COUNT(*) FROM memory_reviews WHERE memory_id = ?1")?
            .query_row(params![memory_id.as_str()], |r| r.get(0))?;
        let actions_total =
            usize::try_from(raw_actions_total).map_err(|_| StoreError::CorruptData {
                context: "memory_reviews.count",
            })?;

        let actions = load_history_actions(conn, memory_id.as_str())?;

        let (anchor, anchor_version_id) = if let Some(vid) = version_id {
            let exists: Option<i64> = conn
                .prepare_cached("SELECT 1 FROM memory_versions WHERE memory_id = ?1 AND id = ?2")?
                .query_row(params![memory_id.as_str(), vid.as_str()], |r| r.get(0))
                .optional()?;
            if exists.is_some() {
                let anc = load_history_anchor(conn, memory_id.as_str(), vid.as_str())?;
                (anc, Some(vid.clone()))
            } else {
                (None, None)
            }
        } else {
            let anc = load_history_anchor(conn, memory_id.as_str(), &mem.head_version_id)?;
            (anc, Some(VersionId::from_raw(mem.head_version_id.clone())))
        };

        let pending_archive_proposal = if mem.archived_at.is_some() {
            None
        } else {
            load_open_archive_proposal(conn, &mem.id)?
        };
        let pending_supersede = load_active_pending_supersede(conn, &mem)?;

        Ok(MemoryHistoryOutcome::Found(MemoryHistory {
            memory_id: memory_id.clone(),
            head_version_id: VersionId::from_raw(mem.head_version_id),
            versions,
            versions_total,
            actions,
            actions_total,
            anchor,
            anchor_version_id,
            pending_archive_proposal,
            pending_supersede,
        }))
    }
}

struct MemoryHeader {
    scope: Scope,
    project_id: Option<String>,
    lifecycle: Lifecycle,
    topic_key: Option<String>,
    head_version_id: String,
    head_state: HeadState,
    effective_version_id: Option<String>,
    effective_basis: Option<EffectiveBasis>,
    superseded_by: Option<String>,
    pinned_at: Option<i64>,
    archived_at: Option<i64>,
}

struct FullVersionRow {
    meta: VersionMeta,
    title: String,
    body: String,
    reason: String,
    origin_project_id: Option<String>,
    provider: Option<String>,
    native_session_id: Option<String>,
    content_hash: [u8; 32],
}

struct RawEventRow {
    event_id: String,
    role: TranscriptRole,
    author_kind: AuthorKind,
    occurred_at: Option<i64>,
    text: String,
}

struct EventSessionRow {
    session_id: String,
    provider: String,
    native_session_id: String,
    project_id: Option<String>,
    ordinal: i64,
}

fn load_memory_header(
    conn: &Connection,
    memory_id: &str,
) -> Result<Option<MemoryHeader>, StoreError> {
    let raw = conn
        .prepare_cached(OPEN_MEMORY_SQL)?
        .query_row(params![memory_id], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, Option<String>>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, Option<String>>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, String>(5)?,
                r.get::<_, Option<String>>(6)?,
                r.get::<_, Option<String>>(7)?,
                r.get::<_, Option<String>>(8)?,
                r.get::<_, Option<i64>>(9)?,
                r.get::<_, Option<i64>>(10)?,
            ))
        })
        .optional()?;
    let Some((
        scope_s,
        project_id,
        lifecycle_s,
        topic_key,
        head_version_id,
        head_state_s,
        effective_version_id,
        effective_basis_s,
        superseded_by,
        pinned_at,
        archived_at,
    )) = raw
    else {
        return Ok(None);
    };

    Ok(Some(MemoryHeader {
        scope: parse_stored(&scope_s, "memories.scope")?,
        project_id,
        lifecycle: parse_stored(&lifecycle_s, "memories.lifecycle")?,
        topic_key,
        head_version_id,
        head_state: parse_stored(&head_state_s, "memories.head_state")?,
        effective_version_id,
        effective_basis: effective_basis_s
            .as_deref()
            .map(|s| parse_stored(s, "memories.effective_basis"))
            .transpose()?,
        superseded_by,
        pinned_at,
        archived_at,
    }))
}

fn load_dismissed_versions(
    conn: &Connection,
    memory_id: &str,
    mem: &MemoryHeader,
) -> Result<HashSet<String>, StoreError> {
    let mut dismissed = HashSet::new();
    if mem.head_state == HeadState::Dismissed {
        dismissed.insert(mem.head_version_id.clone());
    }
    let mut stmt = conn.prepare_cached(OPEN_MEMORY_DISMISSED_VERSIONS_SQL)?;
    let rows = stmt.query_map(params![memory_id], |r| r.get::<_, String>(0))?;
    for row in rows {
        dismissed.insert(row?);
    }
    Ok(dismissed)
}

fn load_version_full(
    conn: &Connection,
    memory_id: &str,
    version_id: &str,
) -> Result<Option<FullVersionRow>, StoreError> {
    let mut stmt = conn.prepare_cached(OPEN_MEMORY_VERSION_SQL)?;
    let mut rows = stmt.query(params![memory_id, version_id])?;
    let Some(row) = rows.next()? else {
        return Ok(None);
    };
    let meta = parse_version_meta(row)?;
    Ok(Some(FullVersionRow {
        meta,
        title: row.get(8)?,
        body: row.get(9)?,
        reason: row.get(10)?,
        origin_project_id: row.get(11)?,
        provider: row.get(12)?,
        native_session_id: row.get(13)?,
        content_hash: blob_to_hash32(&row.get::<_, Vec<u8>>(14)?, "memory_versions.content_hash")?,
    }))
}

fn parse_version_meta(row: &Row<'_>) -> Result<VersionMeta, StoreError> {
    let id: String = row.get(0)?;
    let category_s: String = row.get(1)?;
    let stance_s: String = row.get(2)?;
    let author_s: String = row.get(3)?;
    let recorded_at: i64 = row.get(4)?;
    let expires_at: Option<i64> = row.get(5)?;
    let valid_from: Option<i64> = row.get(6)?;
    let valid_to: Option<i64> = row.get(7)?;
    Ok(VersionMeta {
        version_id: VersionId::from_raw(id),
        category: parse_stored::<Category>(&category_s, "memory_versions.category")?,
        stance: parse_stored::<Stance>(&stance_s, "memory_versions.stance")?,
        author_kind: parse_stored::<AuthorKind>(&author_s, "memory_versions.author_kind")?,
        recorded_at,
        valid_from,
        valid_to,
        expires_at,
    })
}

fn compute_unverified(
    conn: &Connection,
    mem: &MemoryHeader,
    ver: &FullVersionRow,
    now_ms: i64,
) -> Result<bool, StoreError> {
    if mem.lifecycle == Lifecycle::Handoff
        || mem.archived_at.is_some()
        || mem.superseded_by.is_some()
        || mem.effective_version_id.as_deref() != Some(ver.meta.version_id.as_str())
    {
        return Ok(true);
    }

    if ver.meta.expires_at.is_some_and(|e| e <= now_ms)
        || ver.meta.valid_from.is_some_and(|f| f > now_ms)
        || ver.meta.valid_to.is_some_and(|t| t <= now_ms)
    {
        return Ok(true);
    }

    if mem.effective_basis == Some(EffectiveBasis::HumanVerbatim) {
        let anchor_at = crate::reflect::load_reflect_anchor_at(conn, ver.meta.version_id.as_str())?
            .unwrap_or(ver.meta.recorded_at);
        let origin = QuoteOrigin {
            scope: mem.scope,
            project_id: mem.project_id.as_deref(),
            origin_project_id: ver.origin_project_id.as_deref(),
            provider: ver.provider.as_deref(),
            native_session_id: ver.native_session_id.as_deref(),
            recorded_at: anchor_at,
        };
        let verified =
            load_reverified_verbatim_excerpt(conn, ver.meta.version_id.as_str(), &origin)?;
        return Ok(verified.is_none());
    }

    Ok(false)
}

fn load_memory_refs(conn: &Connection, version_id: &str) -> Result<Vec<MemoryRef>, StoreError> {
    let mut stmt = conn.prepare_cached(OPEN_MEMORY_REFS_SQL)?;
    let mut rows = stmt.query(params![version_id])?;
    let mut out = Vec::new();
    while let Some(row) = rows.next()? {
        let kind_s: String = row.get(0)?;
        let value: String = row.get(1)?;
        let kind = parse_stored::<RefKind>(&kind_s, "memory_refs.kind")?;
        out.push(MemoryRef { kind, value });
    }
    Ok(out)
}

fn load_evidence_briefs(
    conn: &Connection,
    version_id: &str,
) -> Result<Vec<EvidenceBrief>, StoreError> {
    let mut stmt = conn.prepare_cached(OPEN_MEMORY_EVIDENCE_SQL)?;
    let mut rows = stmt.query(params![version_id])?;
    let mut out = Vec::new();
    while let Some(row) = rows.next()? {
        let ord: i64 = row.get(0)?;
        let quote: Option<String> = row.get(1)?;
        let event_id: Option<String> = row.get(2)?;
        let state_s: String = row.get(3)?;
        let source_state = parse_stored::<SourceState>(&state_s, "memory_evidence.source_state")?;
        out.push(EvidenceBrief {
            ord,
            quote,
            event_id: event_id.map(EventId::from_raw),
            source_state,
        });
    }
    Ok(out)
}

fn load_other_versions(
    conn: &Connection,
    memory_id: &str,
    selected_version_id: &str,
    effective_version_id: Option<&str>,
    include_human_only: bool,
    dismissed_versions: &HashSet<String>,
) -> Result<(Vec<VersionMeta>, usize), StoreError> {
    let mut stmt = conn.prepare_cached(OPEN_MEMORY_OTHER_VERSIONS_SQL)?;
    let mut rows = stmt.query(params![memory_id])?;
    let mut other = Vec::new();
    let mut total = 0usize;
    while let Some(row) = rows.next()? {
        let meta = parse_version_meta(row)?;
        if meta.version_id.as_str() == selected_version_id {
            continue;
        }
        if !include_human_only
            && (dismissed_versions.contains(meta.version_id.as_str())
                || crate::reflect::is_version_hidden_from_agent(
                    conn,
                    meta.version_id.as_str(),
                    effective_version_id,
                )?)
        {
            continue;
        }
        total += 1;
        if other.len() < MAX_OTHER_VERSIONS {
            other.push(meta);
        }
    }
    Ok((other, total))
}

fn load_event_row(conn: &Connection, event_id: &str) -> Result<Option<RawEventRow>, StoreError> {
    let mut stmt = conn.prepare_cached(OPEN_EVENT_BY_ID_SQL)?;
    let mut rows = stmt.query(params![event_id])?;
    let Some(row) = rows.next()? else {
        return Ok(None);
    };
    let id: String = row.get(0)?;
    let role_s: String = row.get(1)?;
    let author_s: String = row.get(2)?;
    let occurred_at: Option<i64> = row.get(3)?;
    let text: String = row.get(4)?;
    Ok(Some(RawEventRow {
        event_id: id,
        role: parse_stored::<TranscriptRole>(&role_s, "events.role")?,
        author_kind: parse_stored::<AuthorKind>(&author_s, "events.author_kind")?,
        occurred_at,
        text,
    }))
}

fn load_event_explicit_session(
    conn: &Connection,
    session_id: &str,
    event_id: &str,
) -> Result<Option<EventSessionRow>, StoreError> {
    conn.prepare_cached(OPEN_EVENT_EXPLICIT_SESSION_SQL)?
        .query_row(params![session_id, event_id], parse_event_session_row)
        .optional()
        .map_err(StoreError::from)
}

fn load_event_default_session(
    conn: &Connection,
    event_id: &str,
) -> Result<Option<EventSessionRow>, StoreError> {
    conn.prepare_cached(OPEN_EVENT_DEFAULT_SESSION_SQL)?
        .query_row(params![event_id], parse_event_session_row)
        .optional()
        .map_err(StoreError::from)
}

fn parse_event_session_row(row: &Row<'_>) -> rusqlite::Result<EventSessionRow> {
    Ok(EventSessionRow {
        session_id: row.get(0)?,
        provider: row.get(1)?,
        native_session_id: row.get(2)?,
        project_id: row.get(3)?,
        ordinal: row.get(4)?,
    })
}

fn load_neighbor_events(
    conn: &Connection,
    sql: &str,
    session_id: &str,
    ordinal: i64,
    event_id: &str,
    limit: usize,
) -> Result<Vec<EventText>, StoreError> {
    let limit_i64 = i64::try_from(limit).unwrap_or(i64::MAX);
    let mut stmt = conn.prepare_cached(sql)?;
    let mut rows = stmt.query(params![session_id, ordinal, event_id, limit_i64])?;
    let mut out = Vec::with_capacity(limit);
    while let Some(row) = rows.next()? {
        let eid: String = row.get(0)?;
        let ord: i64 = row.get(1)?;
        let role_s: String = row.get(2)?;
        let author_s: String = row.get(3)?;
        let occurred_at: Option<i64> = row.get(4)?;
        let raw_text: String = row.get(5)?;
        let (text, text_from, total_chars) = slice_event_text(&raw_text, 0, MAX_NEIGHBOR_CHARS);
        out.push(EventText {
            event_id: EventId::from_raw(eid),
            ordinal: ord,
            role: parse_stored::<TranscriptRole>(&role_s, "events.role")?,
            author_kind: parse_stored::<AuthorKind>(&author_s, "events.author_kind")?,
            occurred_at,
            text,
            text_from,
            total_chars,
        });
    }
    Ok(out)
}

/// Slice `text` starting at character offset `text_from` for at most `max_chars` Unicode scalar
/// values, returning `(slice, clamped_text_from, total_chars)`.
pub(crate) fn slice_event_text(
    text: &str,
    text_from: usize,
    max_chars: usize,
) -> (String, usize, usize) {
    let mut total_chars = 0usize;
    let mut start_byte = None;
    let mut end_byte = None;
    let target_end = text_from.saturating_add(max_chars);

    for (byte_idx, _) in text.char_indices() {
        if total_chars == text_from {
            start_byte = Some(byte_idx);
        }
        if total_chars == target_end {
            end_byte = Some(byte_idx);
        }
        total_chars += 1;
    }

    let actual_from = text_from.min(total_chars);
    let sliced = match start_byte {
        Some(start) if max_chars > 0 => {
            let end = end_byte.unwrap_or(text.len());
            text.get(start..end).unwrap_or("").to_string()
        }
        _ => String::new(),
    };
    (sliced, actual_from, total_chars)
}

fn query_count(conn: &Connection, sql: &str, context: &'static str) -> Result<usize, StoreError> {
    let raw: i64 = conn.prepare_cached(sql)?.query_row([], |r| r.get(0))?;
    usize::try_from(raw).map_err(|_| StoreError::CorruptData { context })
}

fn load_history_versions(
    conn: &Connection,
    memory_id: &str,
) -> Result<Vec<MemoryVersionProvenance>, StoreError> {
    let limit = i64::try_from(MAX_MEMORY_HISTORY_VERSIONS).unwrap_or(i64::MAX);
    let mut stmt = conn.prepare_cached(MEMORY_HISTORY_VERSIONS_SQL)?;
    let mut rows = stmt.query(params![memory_id, limit])?;
    let mut out = Vec::new();
    while let Some(row) = rows.next()? {
        let vid: String = row.get(0)?;
        let author_s: String = row.get(1)?;
        let provider: Option<String> = row.get(2)?;
        let native_session_id: Option<String> = row.get(3)?;
        let session_id: Option<String> = row.get(4)?;
        let recorded_at: i64 = row.get(5)?;
        let background: bool = row.get(6)?;
        out.push(MemoryVersionProvenance {
            version_id: VersionId::from_raw(vid),
            author_kind: parse_stored::<AuthorKind>(&author_s, "memory_versions.author_kind")?,
            provider,
            native_session_id,
            session_id: session_id.map(SessionId::from_raw),
            recorded_at,
            background,
        });
    }
    Ok(out)
}

fn load_history_actions(
    conn: &Connection,
    memory_id: &str,
) -> Result<Vec<MemoryReviewActionItem>, StoreError> {
    let limit = i64::try_from(MAX_MEMORY_HISTORY_ACTIONS).unwrap_or(i64::MAX);
    let mut stmt = conn.prepare_cached(MEMORY_HISTORY_ACTIONS_SQL)?;
    let mut rows = stmt.query(params![memory_id, limit])?;
    let mut out = Vec::new();
    while let Some(row) = rows.next()? {
        let action_s: String = row.get(0)?;
        let actor_s: String = row.get(1)?;
        let version_id: String = row.get(2)?;
        let reason: Option<String> = row.get(3)?;
        let recorded_at: i64 = row.get(4)?;
        out.push(MemoryReviewActionItem {
            action: parse_stored::<MemoryReviewAction>(&action_s, "memory_reviews.action")?,
            actor: parse_stored::<MemoryReviewActor>(&actor_s, "memory_reviews.actor")?,
            version_id: VersionId::from_raw(version_id),
            reason,
            recorded_at,
        });
    }
    Ok(out)
}

fn load_history_anchor(
    conn: &Connection,
    memory_id: &str,
    head_version_id: &str,
) -> Result<Option<MemoryHistoryAnchor>, StoreError> {
    let head_row: Option<(Option<String>, Option<String>, i64)> = conn
        .prepare_cached(
            "SELECT provider, native_session_id, recorded_at
             FROM memory_versions
             WHERE memory_id = ?1 AND id = ?2",
        )?
        .query_row(params![memory_id, head_version_id], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })
        .optional()?;
    let Some((Some(provider), Some(native_session_id), recorded_at)) = head_row else {
        return Ok(None);
    };

    let session_id: Option<String> = conn
        .prepare_cached("SELECT id FROM sessions WHERE provider = ?1 AND native_session_id = ?2")?
        .query_row(params![provider, native_session_id], |r| r.get(0))
        .optional()?;
    let Some(session_id) = session_id else {
        return Ok(None);
    };

    let event_id: Option<String> = conn
        .prepare_cached(MEMORY_HISTORY_ANCHOR_EVENT_SQL)?
        .query_row(params![session_id, recorded_at], |r| r.get(0))
        .optional()?;
    Ok(event_id.map(|eid| MemoryHistoryAnchor {
        session_id: SessionId::from_raw(session_id),
        event_id: EventId::from_raw(eid),
    }))
}
