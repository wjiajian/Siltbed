//! Wire-serializable hard-delete target, preview, report, and `plan_token` (§3.10, §3.13, §3.14).

use serde::{Deserialize, Serialize};

use crate::api::serde_ext::encode_hex32;
use crate::hash::CanonicalHasher;
use crate::ids::{EventId, MemoryId, ProjectId, SessionId};

const DOMAIN_PURGE_PLAN_TOKEN: &str = "siltbed:purge_plan_token:v1";

/// Maximum preview items per category included in [`PurgePlan`].
pub const MAX_PURGE_PREVIEW_ITEMS: usize = 20;

/// Maximum characters included in each session/event opening excerpt in [`PurgePlan`].
pub const MAX_PURGE_PREVIEW_EXCERPT_CHARS: usize = 80;

/// Entity target for `plan_purge` and `purge` (§3.10).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", content = "detail", rename_all = "snake_case")]
pub enum PurgeTarget {
    Memory(MemoryId),
    Event(EventId),
    Session(SessionId),
    Project(ProjectId),
}

/// Reason a memory is scheduled for hard deletion in [`PurgePlan`] / [`PurgeReport`] (§3.10).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeletedMemoryReason {
    /// Directly targeted by `PurgeTarget::Memory`.
    DirectTarget,
    /// Project-scoped memory belonging to a purged project (or its merge group).
    ProjectScope,
    /// Unconfirmed memory with evidence bound to a deleted event.
    EventEvidenceBound,
    /// Unconfirmed memory with matching origin holding a copy of (part of) a deleted event's text.
    EventTextCopy,
}

impl DeletedMemoryReason {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::DirectTarget => "direct_target",
            Self::ProjectScope => "project_scope",
            Self::EventEvidenceBound => "event_evidence_bound",
            Self::EventTextCopy => "event_text_copy",
        }
    }
}

/// Per-memory deletion notice surfaced in preview and report (never includes text/quotes, §3.10).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeletedMemoryNotice {
    pub memory_id: MemoryId,
    pub reason: DeletedMemoryReason,
    pub pinned: bool,
}

/// Reason a non-deleted memory is surfaced for human awareness after a purge (§3.10).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RetainedMemoryReason {
    /// Human-confirmed memory (approved or human-authored) related to a deleted event;
    /// affected evidence is purged & quote cleared, while other fields stay for human decision.
    HumanConfirmedCopy,
    /// Related memory has a live-verified valid binding to a surviving event and none to deleted events.
    EvidenceBoundElsewhere,
    /// Global memory carries a version originating from a purged project (kept for human review).
    GlobalOriginProjectPurged,
}

impl RetainedMemoryReason {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::HumanConfirmedCopy => "human_confirmed_copy",
            Self::EvidenceBoundElsewhere => "evidence_bound_elsewhere",
            Self::GlobalOriginProjectPurged => "global_origin_project_purged",
        }
    }
}

/// Summary notice for a retained memory requiring human attention (never includes text/quotes).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RetainedMemoryNotice {
    pub memory_id: MemoryId,
    pub reason: RetainedMemoryReason,
}

/// Preview metadata for a memory appearing in [`PurgePlan`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PurgeMemoryPreview {
    pub memory_id: MemoryId,
    pub title: String,
}

/// Preview metadata for a project scheduled to be scrubbed in [`PurgePlan`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PurgeProjectPreview {
    pub project_id: ProjectId,
    pub name: String,
}

/// Preview metadata for a session scheduled for deletion in [`PurgePlan`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PurgeSessionPreview {
    pub session_id: SessionId,
    pub provider: String,
    pub native_session_id: String,
    pub time_ms: Option<i64>,
    pub excerpt: String,
}

/// Preview metadata for an event scheduled for deletion in [`PurgePlan`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PurgeEventPreview {
    pub event_id: EventId,
    pub provider: String,
    pub native_session_id: Option<String>,
    pub time_ms: i64,
    pub excerpt: String,
}

/// Bounded human-readable preview details attached to [`PurgePlan`] (at most
/// [`MAX_PURGE_PREVIEW_ITEMS`] items per category; not hashed into `plan_token`).
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PurgePlanPreview {
    /// Preview titles for up to [`MAX_PURGE_PREVIEW_ITEMS`] deleted memories.
    #[serde(default)]
    pub deleted_memories: Vec<PurgeMemoryPreview>,
    /// Preview titles for up to [`MAX_PURGE_PREVIEW_ITEMS`] superseded memories to archive.
    #[serde(default)]
    pub superseded_memories: Vec<PurgeMemoryPreview>,
    /// Preview titles for up to [`MAX_PURGE_PREVIEW_ITEMS`] retained memories.
    #[serde(default)]
    pub retained_memories: Vec<PurgeMemoryPreview>,
    /// Preview names for up to [`MAX_PURGE_PREVIEW_ITEMS`] projects to scrub.
    #[serde(default)]
    pub projects: Vec<PurgeProjectPreview>,
    /// Preview metadata and opening excerpts for up to [`MAX_PURGE_PREVIEW_ITEMS`] sessions.
    #[serde(default)]
    pub sessions: Vec<PurgeSessionPreview>,
    /// Preview metadata and opening excerpts for up to [`MAX_PURGE_PREVIEW_ITEMS`] events.
    #[serde(default)]
    pub events: Vec<PurgeEventPreview>,
}

/// Dry-run preview produced by `TruthStore::plan_purge`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PurgePlan {
    pub plan_token: String,
    pub sessions_to_delete: usize,
    pub events_to_delete: usize,
    pub memories_to_delete: usize,
    pub projects_to_scrub: usize,
    pub sessions_to_scrub_text: usize,
    pub deleted_memories: Vec<DeletedMemoryNotice>,
    pub superseded_to_archive: Vec<MemoryId>,
    pub retained_memories: Vec<RetainedMemoryNotice>,
    /// Bounded preview details (titles, project names, session/event times, sources, and excerpts).
    #[serde(default)]
    pub preview: Box<PurgePlanPreview>,
}

/// Exact rows that will be deleted or modified by a purge, hashed into `PurgePlan.plan_token`
/// without enlarging the wire `PurgePlan` payload (§3.13).
///
/// Every slice must be in deterministic order.
#[derive(Debug, Default, Clone, Copy)]
pub struct PurgePlanRows<'a> {
    pub deleted_session_ids: &'a [String],
    pub deleted_event_ids: &'a [String],
    pub deleted_memory_version_ids: &'a [String],
    pub scrubbed_project_ids: &'a [String],
    /// `(project_id, field, value)` for the name (`name`) and every alias (its kind) that will be
    /// cleared, so a project emptied or renamed since the preview changes the token.
    pub scrubbed_project_rows: &'a [(String, String, String)],
    pub scrubbed_session_ids: &'a [String],
    pub unparented_child_session_ids: &'a [String],
    pub purged_evidence_rows: &'a [(String, i64, String)],
    pub revoked_verbatim_memory_ids: &'a [String],
}

/// Compute the canonical SHA-256 hex token binding `target`, every preview field of `plan`,
/// and every row to be deleted or modified in `rows` (§3.13).
pub fn compute_purge_plan_token(
    target: &PurgeTarget,
    plan: &PurgePlan,
    rows: &PurgePlanRows<'_>,
) -> String {
    let mut h = CanonicalHasher::new(DOMAIN_PURGE_PLAN_TOKEN);
    match target {
        PurgeTarget::Memory(id) => {
            h.update_str("memory");
            h.update_str(id.as_str());
        }
        PurgeTarget::Event(id) => {
            h.update_str("event");
            h.update_str(id.as_str());
        }
        PurgeTarget::Session(id) => {
            h.update_str("session");
            h.update_str(id.as_str());
        }
        PurgeTarget::Project(id) => {
            h.update_str("project");
            h.update_str(id.as_str());
        }
    }
    h.update_u64(u64::try_from(plan.sessions_to_delete).unwrap_or(u64::MAX));
    h.update_u64(u64::try_from(plan.events_to_delete).unwrap_or(u64::MAX));
    h.update_u64(u64::try_from(plan.memories_to_delete).unwrap_or(u64::MAX));
    h.update_u64(u64::try_from(plan.projects_to_scrub).unwrap_or(u64::MAX));
    h.update_u64(u64::try_from(plan.sessions_to_scrub_text).unwrap_or(u64::MAX));
    h.update_list_len(plan.deleted_memories.len());
    for notice in &plan.deleted_memories {
        h.update_str(notice.memory_id.as_str());
        h.update_str(notice.reason.as_str());
        h.update_bool(notice.pinned);
    }
    h.update_list_len(plan.superseded_to_archive.len());
    for mid in &plan.superseded_to_archive {
        h.update_str(mid.as_str());
    }
    h.update_list_len(plan.retained_memories.len());
    for notice in &plan.retained_memories {
        h.update_str(notice.memory_id.as_str());
        h.update_str(notice.reason.as_str());
    }
    h.update_list_len(rows.deleted_session_ids.len());
    for sid in rows.deleted_session_ids {
        h.update_str(sid);
    }
    h.update_list_len(rows.deleted_event_ids.len());
    for eid in rows.deleted_event_ids {
        h.update_str(eid);
    }
    h.update_list_len(rows.deleted_memory_version_ids.len());
    for vid in rows.deleted_memory_version_ids {
        h.update_str(vid);
    }
    h.update_list_len(rows.scrubbed_project_ids.len());
    for pid in rows.scrubbed_project_ids {
        h.update_str(pid);
    }
    h.update_list_len(rows.scrubbed_project_rows.len());
    for (pid, field, value) in rows.scrubbed_project_rows {
        h.update_str(pid);
        h.update_str(field);
        h.update_str(value);
    }
    h.update_list_len(rows.scrubbed_session_ids.len());
    for sid in rows.scrubbed_session_ids {
        h.update_str(sid);
    }
    h.update_list_len(rows.unparented_child_session_ids.len());
    for sid in rows.unparented_child_session_ids {
        h.update_str(sid);
    }
    h.update_list_len(rows.purged_evidence_rows.len());
    for (vid, ord, mid) in rows.purged_evidence_rows {
        h.update_str(vid);
        h.update_i64(*ord);
        h.update_str(mid);
    }
    h.update_list_len(rows.revoked_verbatim_memory_ids.len());
    for mid in rows.revoked_verbatim_memory_ids {
        h.update_str(mid);
    }
    encode_hex32(&h.finalize())
}

/// Outcome of `TruthStore::plan_purge`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", content = "detail", rename_all = "snake_case")]
pub enum PurgePlanOutcome {
    Planned(PurgePlan),
    NotFound,
}

/// Actual execution report returned by `TruthStore::purge` / `TruthStore::purge_planned`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PurgeReport {
    pub sessions_deleted: usize,
    pub events_deleted: usize,
    pub memories_deleted: usize,
    pub projects_scrubbed: usize,
    pub sessions_text_purged: usize,
    pub tombstones_written: usize,
    pub issues_deleted: usize,
    pub evidence_rows_purged: usize,
    pub verbatim_memories_revoked: usize,
    pub deleted_memories: Vec<DeletedMemoryNotice>,
    pub superseded_archived: Vec<MemoryId>,
    pub retained_memories: Vec<RetainedMemoryNotice>,
    pub commit_seq: Option<i64>,
    /// `false` if the rows are gone but the WAL file may still hold their old bytes, because
    /// another connection was reading or the checkpoint failed.
    pub wal_truncated: bool,
}

/// Business outcome of `TruthStore::purge` and `TruthStore::purge_planned`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", content = "detail", rename_all = "snake_case")]
pub enum PurgeOutcome {
    Purged(PurgeReport),
    /// Re-planning inside the purge transaction produced a different `plan_token`; zero writes (§3.13).
    PlanChanged(PurgePlan),
    NotFound,
}
