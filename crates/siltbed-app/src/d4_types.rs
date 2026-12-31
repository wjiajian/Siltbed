//! Display and input view types for Phase 3 D4: hard delete, undo session, backup, and
//! maintenance (`docs/PHASE_3_PLAN.md` §19, §20).
//!
//! Security & honesty invariants:
//! - Every external string (titles, project names, provider/session IDs, excerpts, quarantine
//!   names) passes through [`crate::sanitize::sanitize_for_display`], with `hidden_chars` flagged
//!   whenever invisible or non-newline/non-tab control characters were stripped.
//! - Uncounted/unreadable values (`events_sharing_text`, `backups`, `backups_total`, `quarantine`)
//!   stay `None` and are NEVER coerced to `0` or empty lists.
//! - `PlanChanged` carries ZERO preview content (no titles, excerpts, or new tokens).
//! - File names only (never host filesystem paths) are surfaced for backups and quarantine items.

use std::collections::HashMap;
use std::path::Path;

use serde::{Deserialize, Serialize};
use siltbed_core::api::backup::BackupOutcome;
use siltbed_core::api::human::{
    HumanMaintenanceResponse, HumanPurgePlanResponse, MaintenanceBackupItem, MemoryImportSummary,
    ScanReport,
};
use siltbed_core::api::maintenance::{CleanupStepStatus, PurgeCleanupReport};
use siltbed_core::api::purge::{
    DeletedMemoryNotice, DeletedMemoryReason, MAX_PURGE_PREVIEW_ITEMS, PurgeEventPreview,
    PurgeMemoryPreview, PurgePlan, PurgePlanOutcome, PurgeProjectPreview, PurgeReport,
    PurgeSessionPreview, PurgeTarget, RetainedMemoryNotice, RetainedMemoryReason,
};
use siltbed_core::api::undo::{
    UndoAction, UndoMemoryPlan, UndoMemoryResult, UndoPlan, UndoSessionReport, UndoSkipReason,
    UndoSkippedMemory,
};
use siltbed_core::ids::{EventId, MemoryId, ProjectId, SessionId};

use crate::error::translate_error_code;
use crate::sanitize::sanitize_for_display;
use crate::types::SourceErrorView;

/// Maximum memory items returned per group (deleted, superseded, retained) in [`PurgePlanView`]
/// (§19.3).
pub const MAX_PURGE_VIEW_MEMORIES: usize = 200;

// ---------------------------------------------------------------------------
// Hard delete (purge) inputs & display views (§19.3, §20.2, §20.3)
// ---------------------------------------------------------------------------

/// Target entity for hard-delete preview and execution (§19.3).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(tag = "kind", content = "id", rename_all = "snake_case")]
pub enum PurgeTargetInput {
    Memory(String),
    Event(String),
    Session(String),
    Project(String),
}

impl PurgeTargetInput {
    pub(crate) fn id_str(&self) -> &str {
        match self {
            Self::Memory(id) | Self::Event(id) | Self::Session(id) | Self::Project(id) => id,
        }
    }

    pub(crate) fn to_wire(&self) -> PurgeTarget {
        match self {
            Self::Memory(id) => PurgeTarget::Memory(MemoryId::from_raw(id.clone())),
            Self::Event(id) => PurgeTarget::Event(EventId::from_raw(id.clone())),
            Self::Session(id) => PurgeTarget::Session(SessionId::from_raw(id.clone())),
            Self::Project(id) => PurgeTarget::Project(ProjectId::from_raw(id.clone())),
        }
    }
}

/// Input for executing a previewed hard delete (`SiltbedApp::purge`, §19.3).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct PurgeExecuteInput {
    pub target: PurgeTargetInput,
    pub plan_token: String,
    pub confirm_word: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum DeletedMemoryReasonView {
    DirectTarget,
    ProjectScope,
    EventEvidenceBound,
    EventTextCopy,
}

impl From<DeletedMemoryReason> for DeletedMemoryReasonView {
    fn from(reason: DeletedMemoryReason) -> Self {
        match reason {
            DeletedMemoryReason::DirectTarget => Self::DirectTarget,
            DeletedMemoryReason::ProjectScope => Self::ProjectScope,
            DeletedMemoryReason::EventEvidenceBound => Self::EventEvidenceBound,
            DeletedMemoryReason::EventTextCopy => Self::EventTextCopy,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum RetainedMemoryReasonView {
    HumanConfirmedCopy,
    EvidenceBoundElsewhere,
    GlobalOriginProjectPurged,
}

impl From<RetainedMemoryReason> for RetainedMemoryReasonView {
    fn from(reason: RetainedMemoryReason) -> Self {
        match reason {
            RetainedMemoryReason::HumanConfirmedCopy => Self::HumanConfirmedCopy,
            RetainedMemoryReason::EvidenceBoundElsewhere => Self::EvidenceBoundElsewhere,
            RetainedMemoryReason::GlobalOriginProjectPurged => Self::GlobalOriginProjectPurged,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct PurgeDeletedMemoryView {
    pub memory_id: String,
    pub title: Option<String>,
    pub hidden_chars: bool,
    pub reason: DeletedMemoryReasonView,
    pub pinned: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct PurgeSupersededMemoryView {
    pub memory_id: String,
    pub title: Option<String>,
    pub hidden_chars: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct PurgeRetainedMemoryView {
    pub memory_id: String,
    pub title: Option<String>,
    pub hidden_chars: bool,
    pub reason: RetainedMemoryReasonView,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct PurgeProjectPreviewView {
    pub project_id: String,
    pub name: String,
    pub hidden_chars: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct PurgeSessionPreviewView {
    pub session_id: String,
    pub provider: String,
    pub native_session_id: String,
    #[cfg_attr(test, ts(type = "number | null"))]
    pub time_ms: Option<i64>,
    pub excerpt: String,
    pub hidden_chars: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct PurgeEventPreviewView {
    pub event_id: String,
    pub provider: String,
    pub native_session_id: Option<String>,
    #[cfg_attr(test, ts(type = "number"))]
    pub time_ms: i64,
    pub excerpt: String,
    pub hidden_chars: bool,
}

/// Sanitized, bounded hard-delete preview returned to the desktop UI (§19.3, §20.2).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct PurgePlanView {
    pub plan_token: String,
    #[cfg_attr(test, ts(type = "number"))]
    pub sessions_to_delete: usize,
    #[cfg_attr(test, ts(type = "number"))]
    pub events_to_delete: usize,
    #[cfg_attr(test, ts(type = "number"))]
    pub memories_to_delete: usize,
    #[cfg_attr(test, ts(type = "number"))]
    pub projects_to_scrub: usize,
    #[cfg_attr(test, ts(type = "number"))]
    pub sessions_to_scrub_text: usize,
    /// Number of surviving events sharing deleted text, or `null` when uncounted (NEVER 0).
    #[cfg_attr(test, ts(type = "number | null"))]
    pub events_sharing_text: Option<usize>,
    /// Up to 200 deleted memories, with pinned memories ordered first.
    pub deleted_memories: Vec<PurgeDeletedMemoryView>,
    #[cfg_attr(test, ts(type = "number"))]
    pub deleted_memories_total: usize,
    #[cfg_attr(test, ts(type = "number"))]
    pub pinned_deleted_memories_total: usize,
    /// Up to 200 superseded memories that will be archived.
    pub superseded_to_archive: Vec<PurgeSupersededMemoryView>,
    #[cfg_attr(test, ts(type = "number"))]
    pub superseded_to_archive_total: usize,
    /// Up to 200 retained memories requiring human attention.
    pub retained_memories: Vec<PurgeRetainedMemoryView>,
    #[cfg_attr(test, ts(type = "number"))]
    pub retained_memories_total: usize,
    /// Up to 20 preview projects.
    pub projects: Vec<PurgeProjectPreviewView>,
    #[cfg_attr(test, ts(type = "number"))]
    pub projects_total: usize,
    /// Up to 20 preview sessions.
    pub sessions: Vec<PurgeSessionPreviewView>,
    #[cfg_attr(test, ts(type = "number"))]
    pub sessions_total: usize,
    /// Up to 20 preview events.
    pub events: Vec<PurgeEventPreviewView>,
    #[cfg_attr(test, ts(type = "number"))]
    pub events_total: usize,
    /// `true` iff the target is a project whose name is already empty and has nothing to delete.
    pub already_empty: bool,
    /// `true` iff any text field in this preview had invisible/control characters stripped.
    pub hidden_chars: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(tag = "outcome", content = "detail", rename_all = "snake_case")]
pub enum PurgePlanOutcomeView {
    Planned(Box<PurgePlanView>),
    NotFound,
}

/// Check whether `plan` represents an already-scrubbed project shell (§19.3).
pub(crate) fn is_purge_plan_already_empty(target: &PurgeTarget, plan: &PurgePlan) -> bool {
    let PurgeTarget::Project(_) = target else {
        return false;
    };
    if plan.sessions_to_delete > 0
        || plan.events_to_delete > 0
        || plan.memories_to_delete > 0
        || plan.sessions_to_scrub_text > 0
        || !plan.superseded_to_archive.is_empty()
    {
        return false;
    }
    !plan.preview.projects.is_empty() && plan.preview.projects.iter().all(|p| p.name.is_empty())
}

impl PurgePlanOutcomeView {
    pub(crate) fn from_wire(target: &PurgeTarget, resp: HumanPurgePlanResponse) -> Self {
        match resp.outcome {
            PurgePlanOutcome::NotFound => Self::NotFound,
            PurgePlanOutcome::Planned(plan) => Self::Planned(Box::new(PurgePlanView::from_wire(
                target,
                plan,
                resp.events_sharing_text,
            ))),
        }
    }
}

impl PurgePlanView {
    #[allow(clippy::too_many_lines)]
    pub(crate) fn from_wire(
        target: &PurgeTarget,
        plan: PurgePlan,
        events_sharing_text: Option<usize>,
    ) -> Self {
        let already_empty = is_purge_plan_already_empty(target, &plan);
        let mut any_hidden = false;

        let deleted_titles = preview_title_map(&plan.preview.deleted_memories);
        let superseded_titles = preview_title_map(&plan.preview.superseded_memories);
        let retained_titles = preview_title_map(&plan.preview.retained_memories);

        let deleted_memories_total = plan.deleted_memories.len();
        let pinned_deleted_memories_total =
            plan.deleted_memories.iter().filter(|n| n.pinned).count();
        let mut sorted_deleted: Vec<DeletedMemoryNotice> = plan.deleted_memories;
        // Stable partition: pinned memories always appear first (§19.3).
        sorted_deleted.sort_by_key(|n| !n.pinned);
        let deleted_memories: Vec<PurgeDeletedMemoryView> = sorted_deleted
            .into_iter()
            .take(MAX_PURGE_VIEW_MEMORIES)
            .map(|n| {
                let (title, hidden) = sanitize_opt_title(deleted_titles.get(n.memory_id.as_str()));
                any_hidden |= hidden;
                PurgeDeletedMemoryView {
                    memory_id: n.memory_id.as_str().to_string(),
                    title,
                    hidden_chars: hidden,
                    reason: n.reason.into(),
                    pinned: n.pinned,
                }
            })
            .collect();

        let superseded_to_archive_total = plan.superseded_to_archive.len();
        let superseded_to_archive: Vec<PurgeSupersededMemoryView> = plan
            .superseded_to_archive
            .into_iter()
            .take(MAX_PURGE_VIEW_MEMORIES)
            .map(|mid| {
                let (title, hidden) = sanitize_opt_title(superseded_titles.get(mid.as_str()));
                any_hidden |= hidden;
                PurgeSupersededMemoryView {
                    memory_id: mid.as_str().to_string(),
                    title,
                    hidden_chars: hidden,
                }
            })
            .collect();

        let retained_memories_total = plan.retained_memories.len();
        let retained_memories: Vec<PurgeRetainedMemoryView> = plan
            .retained_memories
            .into_iter()
            .take(MAX_PURGE_VIEW_MEMORIES)
            .map(|n| {
                let (title, hidden) = sanitize_opt_title(retained_titles.get(n.memory_id.as_str()));
                any_hidden |= hidden;
                PurgeRetainedMemoryView {
                    memory_id: n.memory_id.as_str().to_string(),
                    title,
                    hidden_chars: hidden,
                    reason: n.reason.into(),
                }
            })
            .collect();

        let projects: Vec<PurgeProjectPreviewView> = plan
            .preview
            .projects
            .iter()
            .take(MAX_PURGE_PREVIEW_ITEMS)
            .map(|p: &PurgeProjectPreview| {
                let name = sanitize_for_display(&p.name);
                any_hidden |= name.hidden_chars;
                PurgeProjectPreviewView {
                    project_id: p.project_id.as_str().to_string(),
                    name: name.text,
                    hidden_chars: name.hidden_chars,
                }
            })
            .collect();

        let sessions: Vec<PurgeSessionPreviewView> = plan
            .preview
            .sessions
            .iter()
            .take(MAX_PURGE_PREVIEW_ITEMS)
            .map(|s: &PurgeSessionPreview| {
                let provider = sanitize_for_display(&s.provider);
                let native = sanitize_for_display(&s.native_session_id);
                let excerpt = sanitize_for_display(&s.excerpt);
                let hidden = provider.hidden_chars || native.hidden_chars || excerpt.hidden_chars;
                any_hidden |= hidden;
                PurgeSessionPreviewView {
                    session_id: s.session_id.as_str().to_string(),
                    provider: provider.text,
                    native_session_id: native.text,
                    time_ms: s.time_ms,
                    excerpt: excerpt.text,
                    hidden_chars: hidden,
                }
            })
            .collect();

        let events: Vec<PurgeEventPreviewView> = plan
            .preview
            .events
            .iter()
            .take(MAX_PURGE_PREVIEW_ITEMS)
            .map(|e: &PurgeEventPreview| {
                let provider = sanitize_for_display(&e.provider);
                let (native, native_hidden) = match e.native_session_id.as_deref() {
                    Some(raw) => {
                        let s = sanitize_for_display(raw);
                        (Some(s.text), s.hidden_chars)
                    }
                    None => (None, false),
                };
                let excerpt = sanitize_for_display(&e.excerpt);
                let hidden = provider.hidden_chars || native_hidden || excerpt.hidden_chars;
                any_hidden |= hidden;
                PurgeEventPreviewView {
                    event_id: e.event_id.as_str().to_string(),
                    provider: provider.text,
                    native_session_id: native,
                    time_ms: e.time_ms,
                    excerpt: excerpt.text,
                    hidden_chars: hidden,
                }
            })
            .collect();

        Self {
            plan_token: plan.plan_token,
            sessions_to_delete: plan.sessions_to_delete,
            events_to_delete: plan.events_to_delete,
            memories_to_delete: plan.memories_to_delete,
            projects_to_scrub: plan.projects_to_scrub,
            sessions_to_scrub_text: plan.sessions_to_scrub_text,
            events_sharing_text,
            deleted_memories,
            deleted_memories_total,
            pinned_deleted_memories_total,
            superseded_to_archive,
            superseded_to_archive_total,
            retained_memories,
            retained_memories_total,
            projects,
            projects_total: plan.projects_to_scrub,
            sessions,
            sessions_total: plan.sessions_to_delete,
            events,
            events_total: plan.events_to_delete,
            already_empty,
            hidden_chars: any_hidden,
        }
    }
}

fn preview_title_map(items: &[PurgeMemoryPreview]) -> HashMap<&str, &str> {
    items
        .iter()
        .take(MAX_PURGE_PREVIEW_ITEMS)
        .map(|p| (p.memory_id.as_str(), p.title.as_str()))
        .collect()
}

fn sanitize_opt_title(raw: Option<&&str>) -> (Option<String>, bool) {
    match raw {
        Some(t) => {
            let s = sanitize_for_display(t);
            (Some(s.text), s.hidden_chars)
        }
        None => (None, false),
    }
}

/// Content-free retained-memory notice in the execution result (§19.3).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct PurgeRetainedMemoryNoticeView {
    pub memory_id: String,
    pub reason: RetainedMemoryReasonView,
}

impl From<RetainedMemoryNotice> for PurgeRetainedMemoryNoticeView {
    fn from(n: RetainedMemoryNotice) -> Self {
        Self {
            memory_id: n.memory_id.as_str().to_string(),
            reason: n.reason.into(),
        }
    }
}

/// Individual step status inside a purge cleanup report (§19.3).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(tag = "outcome", content = "detail", rename_all = "snake_case")]
pub enum CleanupStepStatusView {
    Done,
    Skipped { reason: String },
    Failed { reason: String },
}

impl CleanupStepStatusView {
    const fn is_failed(&self) -> bool {
        matches!(self, Self::Failed { .. })
    }
}

impl From<CleanupStepStatus> for CleanupStepStatusView {
    fn from(status: CleanupStepStatus) -> Self {
        match status {
            CleanupStepStatus::Done => Self::Done,
            CleanupStepStatus::Skipped { reason } => Self::Skipped {
                reason: reason.to_string(),
            },
            CleanupStepStatus::Failed { reason } => Self::Failed {
                reason: reason.to_string(),
            },
        }
    }
}

/// Step-by-step cleanup details (no host paths, §19.3, §20.3).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct PurgeCleanupDetailsView {
    pub index_caught_up: CleanupStepStatusView,
    pub truth_wal_truncated: CleanupStepStatusView,
    pub index_wal_truncated: CleanupStepStatusView,
    pub vectors_cleaned: CleanupStepStatusView,
    pub new_backup: CleanupStepStatusView,
    pub old_backups_removed: CleanupStepStatusView,
    pub pending_flag_cleared: CleanupStepStatusView,
    pub quarantine_listed: CleanupStepStatusView,
    /// Backup filenames that could not be removed (names only, never full paths).
    pub undeleted_backups: Vec<String>,
    /// `true` when the daemon reported a directory path in `undeleted_backups` (the backups
    /// directory could not be read or fsynced, so remaining old backups could not be verified).
    pub backups_unverified: bool,
    /// Quarantine directory entry names that may still hold old bytes (names only, never paths).
    pub quarantine_entries: Vec<String>,
    /// `true` when the daemon is older and reported `vectors_cleaned = skipped(not_reported)`.
    pub vectors_not_reported: bool,
    /// `true` when `quarantine_entries` is non-empty (reminder for manual removal).
    pub has_quarantine_entries: bool,
}

/// Three-state cleanup summary after a hard delete (§19.3, §20.3).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(tag = "state", content = "detail", rename_all = "snake_case")]
pub enum PurgeCleanupView {
    Complete(PurgeCleanupDetailsView),
    Incomplete(PurgeCleanupDetailsView),
    Deferred,
}

impl PurgeCleanupView {
    pub(crate) fn from_wire(cleanup: Option<PurgeCleanupReport>) -> Self {
        let Some(report) = cleanup else {
            return Self::Deferred;
        };
        let vectors_not_reported = matches!(
            report.vectors_cleaned,
            CleanupStepStatus::Skipped {
                reason: "not_reported"
            }
        );
        let (undeleted_files, unverified_dirs) = report.partition_undeleted_backups();
        let backups_unverified = !unverified_dirs.is_empty();
        let undeleted_backups: Vec<String> = undeleted_files
            .into_iter()
            .map(|raw| sanitize_for_display(raw).text)
            .collect();
        let quarantine_ok = report.quarantine_listed.is_done();
        let quarantine_entries: Vec<String> = if quarantine_ok {
            report
                .quarantine_entries
                .into_iter()
                .filter_map(|p| path_entry_name(&p))
                .map(|name| sanitize_for_display(&name).text)
                .collect()
        } else {
            // Never surface the full quarantine directory path when listing failed.
            Vec::new()
        };
        let has_quarantine_entries = !quarantine_entries.is_empty();

        let details = PurgeCleanupDetailsView {
            index_caught_up: report.index_caught_up.into(),
            truth_wal_truncated: report.truth_wal_truncated.into(),
            index_wal_truncated: report.index_wal_truncated.into(),
            vectors_cleaned: report.vectors_cleaned.into(),
            new_backup: report.new_backup.into(),
            old_backups_removed: report.old_backups_removed.into(),
            pending_flag_cleared: report.pending_flag_cleared.into(),
            quarantine_listed: report.quarantine_listed.into(),
            undeleted_backups,
            backups_unverified,
            quarantine_entries,
            vectors_not_reported,
            has_quarantine_entries,
        };

        let any_step_failed = details.index_caught_up.is_failed()
            || details.truth_wal_truncated.is_failed()
            || details.index_wal_truncated.is_failed()
            || details.vectors_cleaned.is_failed()
            || details.new_backup.is_failed()
            || details.old_backups_removed.is_failed()
            || details.pending_flag_cleared.is_failed()
            || details.quarantine_listed.is_failed();

        if report.complete && !any_step_failed {
            Self::Complete(details)
        } else {
            Self::Incomplete(details)
        }
    }
}

fn path_entry_name(path: &Path) -> Option<String> {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
}

/// Execution report returned after a successful hard delete (§19.3, §20.3).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct PurgeResultView {
    #[cfg_attr(test, ts(type = "number"))]
    pub sessions_deleted: usize,
    #[cfg_attr(test, ts(type = "number"))]
    pub events_deleted: usize,
    #[cfg_attr(test, ts(type = "number"))]
    pub memories_deleted: usize,
    #[cfg_attr(test, ts(type = "number"))]
    pub projects_scrubbed: usize,
    #[cfg_attr(test, ts(type = "number"))]
    pub sessions_text_purged: usize,
    #[cfg_attr(test, ts(type = "number"))]
    pub verbatim_memories_revoked: usize,
    pub wal_truncated: bool,
    pub deleted_memory_ids: Vec<String>,
    pub superseded_archived_ids: Vec<String>,
    pub retained_memories: Vec<PurgeRetainedMemoryNoticeView>,
    pub cleanup: PurgeCleanupView,
}

impl PurgeResultView {
    pub(crate) fn from_wire(report: PurgeReport, cleanup: Option<PurgeCleanupReport>) -> Self {
        Self {
            sessions_deleted: report.sessions_deleted,
            events_deleted: report.events_deleted,
            memories_deleted: report.memories_deleted,
            projects_scrubbed: report.projects_scrubbed,
            sessions_text_purged: report.sessions_text_purged,
            verbatim_memories_revoked: report.verbatim_memories_revoked,
            wal_truncated: report.wal_truncated,
            deleted_memory_ids: report
                .deleted_memories
                .into_iter()
                .map(|n| n.memory_id.as_str().to_string())
                .collect(),
            superseded_archived_ids: report
                .superseded_archived
                .into_iter()
                .map(|id| id.as_str().to_string())
                .collect(),
            retained_memories: report
                .retained_memories
                .into_iter()
                .map(Into::into)
                .collect(),
            cleanup: PurgeCleanupView::from_wire(cleanup),
        }
    }
}

/// Outcome of `SiltbedApp::purge` (§19.3).
///
/// `PlanChanged` intentionally carries NO plan or preview content so the UI must re-preview and
/// ask for fresh confirmation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(tag = "outcome", content = "detail", rename_all = "snake_case")]
pub enum PurgeExecuteOutcomeView {
    Purged(Box<PurgeResultView>),
    PlanChanged,
    NotFound,
}

// ---------------------------------------------------------------------------
// Undo session inputs & display views (§19.2, §20.4)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct UndoSessionPlanInput {
    pub provider: String,
    pub native_session_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct UndoSessionExecuteInput {
    pub provider: String,
    pub native_session_id: String,
    pub plan_token: String,
    #[serde(default)]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(tag = "outcome", content = "detail", rename_all = "snake_case")]
pub enum UndoActionView {
    RevokeEffective {
        version_id: String,
    },
    Archive {
        head_version_id: String,
    },
    DismissHead {
        version_id: String,
    },
    WriteCompensatingVersion {
        base_version_id: String,
        source_version_id: String,
    },
    RestoreSuperseded {
        superseded_by: String,
        head_version_id: String,
    },
}

impl From<UndoAction> for UndoActionView {
    fn from(action: UndoAction) -> Self {
        match action {
            UndoAction::RevokeEffective { version_id } => Self::RevokeEffective {
                version_id: version_id.as_str().to_string(),
            },
            UndoAction::Archive { head_version_id } => Self::Archive {
                head_version_id: head_version_id.as_str().to_string(),
            },
            UndoAction::DismissHead { version_id } => Self::DismissHead {
                version_id: version_id.as_str().to_string(),
            },
            UndoAction::WriteCompensatingVersion {
                base_version_id,
                source_version_id,
            } => Self::WriteCompensatingVersion {
                base_version_id: base_version_id.as_str().to_string(),
                source_version_id: source_version_id.as_str().to_string(),
            },
            UndoAction::RestoreSuperseded {
                superseded_by,
                head_version_id,
            } => Self::RestoreSuperseded {
                superseded_by: superseded_by.as_str().to_string(),
                head_version_id: head_version_id.as_str().to_string(),
            },
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum UndoSkipReasonView {
    HumanConfirmed,
    LaterVersion,
    AlreadyArchived,
    AlreadySuperseded,
    AlreadyDismissed,
    TopicConflict,
}

impl From<UndoSkipReason> for UndoSkipReasonView {
    fn from(reason: UndoSkipReason) -> Self {
        match reason {
            UndoSkipReason::HumanConfirmed => Self::HumanConfirmed,
            UndoSkipReason::LaterVersion => Self::LaterVersion,
            UndoSkipReason::AlreadyArchived => Self::AlreadyArchived,
            UndoSkipReason::AlreadySuperseded => Self::AlreadySuperseded,
            UndoSkipReason::AlreadyDismissed => Self::AlreadyDismissed,
            UndoSkipReason::TopicConflict => Self::TopicConflict,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct UndoMemoryPlanView {
    pub memory_id: String,
    pub title: String,
    pub hidden_chars: bool,
    pub actions: Vec<UndoActionView>,
    pub needs_approval: bool,
    #[serde(default)]
    #[cfg_attr(test, ts(as = "Option<bool>", optional))]
    pub background: bool,
}

impl From<UndoMemoryPlan> for UndoMemoryPlanView {
    fn from(item: UndoMemoryPlan) -> Self {
        let title = sanitize_for_display(&item.title);
        Self {
            memory_id: item.memory_id.as_str().to_string(),
            title: title.text,
            hidden_chars: title.hidden_chars,
            actions: item.actions.into_iter().map(Into::into).collect(),
            needs_approval: item.needs_approval,
            background: item.background,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct UndoSkippedMemoryView {
    pub memory_id: String,
    pub title: String,
    pub hidden_chars: bool,
    pub reason: UndoSkipReasonView,
    #[serde(default)]
    #[cfg_attr(test, ts(as = "Option<bool>", optional))]
    pub background: bool,
}

impl From<UndoSkippedMemory> for UndoSkippedMemoryView {
    fn from(item: UndoSkippedMemory) -> Self {
        let title = sanitize_for_display(&item.title);
        Self {
            memory_id: item.memory_id.as_str().to_string(),
            title: title.text,
            hidden_chars: title.hidden_chars,
            reason: item.reason.into(),
            background: item.background,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct UndoPlanView {
    pub plan_token: String,
    pub provider: String,
    pub native_session_id: String,
    pub memories: Vec<UndoMemoryPlanView>,
    pub skipped: Vec<UndoSkippedMemoryView>,
    #[cfg_attr(test, ts(type = "number"))]
    pub needs_approval_count: usize,
}

impl From<UndoPlan> for UndoPlanView {
    fn from(plan: UndoPlan) -> Self {
        Self {
            plan_token: plan.plan_token,
            provider: sanitize_for_display(&plan.provider).text,
            native_session_id: sanitize_for_display(&plan.native_session_id).text,
            memories: plan.memories.into_iter().map(Into::into).collect(),
            skipped: plan.skipped.into_iter().map(Into::into).collect(),
            needs_approval_count: plan.needs_approval_count,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(tag = "outcome", content = "detail", rename_all = "snake_case")]
pub enum UndoSessionPlanOutcomeView {
    Planned(UndoPlanView),
    NothingToUndo { skipped: Vec<UndoSkippedMemoryView> },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct UndoMemoryResultView {
    pub memory_id: String,
    pub actions: Vec<UndoActionView>,
    pub compensating_version_id: Option<String>,
    pub needs_approval: bool,
    #[serde(default)]
    #[cfg_attr(test, ts(as = "Option<bool>", optional))]
    pub background: bool,
}

impl From<UndoMemoryResult> for UndoMemoryResultView {
    fn from(res: UndoMemoryResult) -> Self {
        Self {
            memory_id: res.memory_id.as_str().to_string(),
            actions: res.actions.into_iter().map(Into::into).collect(),
            compensating_version_id: res
                .compensating_version_id
                .map(|id| id.as_str().to_string()),
            needs_approval: res.needs_approval,
            background: res.background,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct UndoSessionReportView {
    pub provider: String,
    pub native_session_id: String,
    #[cfg_attr(test, ts(type = "number"))]
    pub revoked_count: usize,
    #[cfg_attr(test, ts(type = "number"))]
    pub archived_count: usize,
    #[cfg_attr(test, ts(type = "number"))]
    pub dismissed_count: usize,
    #[cfg_attr(test, ts(type = "number"))]
    pub compensated_count: usize,
    #[cfg_attr(test, ts(type = "number"))]
    pub restored_count: usize,
    #[cfg_attr(test, ts(type = "number"))]
    pub needs_approval_count: usize,
    pub results: Vec<UndoMemoryResultView>,
    #[cfg_attr(test, ts(type = "number"))]
    pub skipped_count: usize,
}

impl From<UndoSessionReport> for UndoSessionReportView {
    fn from(report: UndoSessionReport) -> Self {
        Self {
            provider: sanitize_for_display(&report.provider).text,
            native_session_id: sanitize_for_display(&report.native_session_id).text,
            revoked_count: report.revoked_count,
            archived_count: report.archived_count,
            dismissed_count: report.dismissed_count,
            compensated_count: report.compensated_count,
            restored_count: report.restored_count,
            needs_approval_count: report.needs_approval_count,
            results: report.results.into_iter().map(Into::into).collect(),
            skipped_count: report.skipped_count,
        }
    }
}

/// Outcome of `SiltbedApp::undo_session` (§19.2).
///
/// `PlanChanged` intentionally carries NO plan or preview content so the UI must re-preview.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(tag = "outcome", content = "detail", rename_all = "snake_case")]
pub enum UndoSessionOutcomeView {
    Undone(UndoSessionReportView),
    PlanChanged,
}

// ---------------------------------------------------------------------------
// Maintenance overview, backup, and scan views (§19.1, §19.2, §20.5)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct MaintenanceBackupView {
    pub file_name: String,
    #[cfg_attr(test, ts(type = "number"))]
    pub timestamp_ms: i64,
    #[cfg_attr(test, ts(type = "number"))]
    pub size_bytes: u64,
}

impl From<MaintenanceBackupItem> for MaintenanceBackupView {
    fn from(item: MaintenanceBackupItem) -> Self {
        Self {
            file_name: sanitize_for_display(&item.file_name).text,
            timestamp_ms: item.timestamp_ms,
            size_bytes: item.size_bytes,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct MaintenanceOverviewView {
    /// Newest first (at most 50); `null` when reading the backups directory failed.
    pub backups: Option<Vec<MaintenanceBackupView>>,
    /// Total verified backups; `null` when reading the backups directory failed.
    #[cfg_attr(test, ts(type = "number | null"))]
    pub backups_total: Option<usize>,
    pub backups_error: Option<String>,
    pub backups_error_message: Option<String>,
    /// Quarantine directory entry names (no paths); `null` when reading failed.
    pub quarantine: Option<Vec<String>>,
    pub quarantine_error: Option<String>,
    pub quarantine_error_message: Option<String>,
    #[cfg_attr(test, ts(type = "number | null"))]
    pub cleanup_pending_since: Option<i64>,
}

impl From<HumanMaintenanceResponse> for MaintenanceOverviewView {
    fn from(resp: HumanMaintenanceResponse) -> Self {
        let backups_error_message = resp.backups_error.as_deref().map(translate_error_code);
        let quarantine_error_message = resp.quarantine_error.as_deref().map(translate_error_code);
        Self {
            backups: resp
                .backups
                .map(|list| list.into_iter().map(Into::into).collect()),
            backups_total: resp.backups_total,
            backups_error: resp.backups_error,
            backups_error_message,
            quarantine: resp.quarantine.map(|list| {
                list.into_iter()
                    .map(|name| sanitize_for_display(&name).text)
                    .collect()
            }),
            quarantine_error: resp.quarantine_error,
            quarantine_error_message,
            cleanup_pending_since: resp.cleanup_pending_since,
        }
    }
}

/// Which long operations THIS client has in flight (local state only, never asks the daemon).
///
/// `purge` turns `true` only after presence verification passed and the request is being sent, so
/// the UI can tell "waiting for verification" from "deleting" (§19.2, §20.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct MaintenanceActivityView {
    pub purge: bool,
    pub backup: bool,
    pub scan: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(tag = "outcome", content = "detail", rename_all = "snake_case")]
pub enum BackupResultView {
    Created {
        file_name: String,
        #[cfg_attr(test, ts(type = "number"))]
        timestamp_ms: i64,
        #[cfg_attr(test, ts(type = "number"))]
        size_bytes: u64,
    },
    SourceCorrupt,
}

impl From<BackupOutcome> for BackupResultView {
    fn from(outcome: BackupOutcome) -> Self {
        match outcome {
            BackupOutcome::Created(info) => Self::Created {
                file_name: sanitize_for_display(&info.file_name).text,
                timestamp_ms: info.timestamp_ms,
                size_bytes: info.size_bytes,
            },
            BackupOutcome::SourceCorrupt => Self::SourceCorrupt,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct MemoryImportSummaryView {
    #[cfg_attr(test, ts(type = "number"))]
    pub files: usize,
    #[cfg_attr(test, ts(type = "number"))]
    pub imported: usize,
    #[cfg_attr(test, ts(type = "number"))]
    pub updated: usize,
    #[cfg_attr(test, ts(type = "number"))]
    pub project_unknown: usize,
    #[cfg_attr(test, ts(type = "number"))]
    pub too_large: usize,
    #[cfg_attr(test, ts(type = "number"))]
    pub invalid_format: usize,
    #[cfg_attr(test, ts(type = "number"))]
    pub blocked: usize,
    #[cfg_attr(test, ts(type = "number"))]
    pub unreadable: usize,
    #[cfg_attr(test, ts(type = "number"))]
    pub rejected: usize,
}

impl From<MemoryImportSummary> for MemoryImportSummaryView {
    fn from(summary: MemoryImportSummary) -> Self {
        Self {
            files: summary.files,
            imported: summary.imported,
            updated: summary.updated,
            project_unknown: summary.project_unknown,
            too_large: summary.too_large,
            invalid_format: summary.invalid_format,
            blocked: summary.blocked,
            unreadable: summary.unreadable,
            rejected: summary.rejected,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ScanResultView {
    #[cfg_attr(test, ts(type = "number"))]
    pub sources_scanned: usize,
    #[cfg_attr(test, ts(type = "number"))]
    pub batches_ingested: usize,
    #[cfg_attr(test, ts(type = "number"))]
    pub attributions_updated: usize,
    #[cfg_attr(test, ts(type = "number"))]
    pub verifications_run: usize,
    pub source_errors: Vec<SourceErrorView>,
    pub memory_imports: MemoryImportSummaryView,
}

impl From<ScanReport> for ScanResultView {
    fn from(report: ScanReport) -> Self {
        Self {
            sources_scanned: report.sources_scanned,
            batches_ingested: report.batches_ingested,
            attributions_updated: report.attributions_updated,
            verifications_run: report.verifications_run,
            source_errors: report.source_errors.into_iter().map(Into::into).collect(),
            memory_imports: report.memory_imports.into(),
        }
    }
}
