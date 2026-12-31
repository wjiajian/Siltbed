//! Independent UI-facing display, input, and outcome types for `siltbed-app` (§11.3).
//!
//! All text coming from the truth store is sanitized through [`crate::sanitize::sanitize_for_display`]
//! before entering these types, never exposing raw `siltbed-core` wire types directly to the UI.
//! In test builds, every exported type derives `ts_rs::TS` with all timestamps and counts mapped
//! strictly to TypeScript `number` (never `bigint`).

use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use siltbed_core::api::encode_hex32;
use siltbed_core::api::human::{
    AccessPolicy, DaemonStatus, HumanMemoriesResponse, HumanReviewResponse, MemoryHistory,
    MemoryHistoryAnchor, MemoryListCursor, MemoryListItem, MemoryListState, MemoryProjectFilter,
    MemoryReviewAction, MemoryReviewActionItem, MemoryReviewActor, MemoryVersionProvenance,
    ReviewCursor, SourceErrorBrief,
};
use siltbed_core::api::memory::{
    ApproveOutcome, ArchiveOutcome, BatchDismissOutcome, DismissArchiveOutcome, DismissOutcome,
    EffectiveVersionReviewInfo, EvidenceSummary, ExpectedMemoryState, ExpectedSupersedeTarget,
    PendingArchiveProposal, PendingReviewItem, PinOutcome, RememberOutcome, RememberVersionState,
    RestoreOutcome, RevokeOutcome, SupersedeDecision, SupersedeTargetSnapshot, UnpinOutcome,
    ValidationFailure,
};
use siltbed_core::api::read::{
    EventText, EventWindow, EvidenceBrief, IssueCount, MemoryDetail, MemoryRef, ProjectPathAlias,
    ProjectSummary, VersionDetail, VersionMeta,
};
use siltbed_core::ids::{MemoryId, ProjectId, ReviewId, VersionId};
use siltbed_core::ingest::ProjectAliasKind;
use siltbed_core::model::{
    AgentAccessMode, AuthorKind, Category, DomainError, EffectiveBasis, HeadState, Lifecycle,
    ProjectKind, QuotedSpan, RefKind, Scope, SourceState, Stance, TranscriptRole,
};

use crate::error::AppError;
use crate::sanitize::{denial_reason_label, sanitize_for_display};

// ---------------------------------------------------------------------------
// Independent domain-mirror enums (no core types exposed directly)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum MemoryScopeView {
    Global,
    Project,
}

impl From<Scope> for MemoryScopeView {
    fn from(value: Scope) -> Self {
        match value {
            Scope::Global => Self::Global,
            Scope::Project => Self::Project,
        }
    }
}

impl From<MemoryScopeView> for Scope {
    fn from(value: MemoryScopeView) -> Self {
        match value {
            MemoryScopeView::Global => Self::Global,
            MemoryScopeView::Project => Self::Project,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum MemoryLifecycleView {
    Durable,
    Handoff,
}

impl From<Lifecycle> for MemoryLifecycleView {
    fn from(value: Lifecycle) -> Self {
        match value {
            Lifecycle::Durable => Self::Durable,
            Lifecycle::Handoff => Self::Handoff,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum MemoryCategoryView {
    Preference,
    Decision,
    Fact,
    Lesson,
    Workflow,
}

impl From<Category> for MemoryCategoryView {
    fn from(value: Category) -> Self {
        match value {
            Category::Preference => Self::Preference,
            Category::Decision => Self::Decision,
            Category::Fact => Self::Fact,
            Category::Lesson => Self::Lesson,
            Category::Workflow => Self::Workflow,
        }
    }
}

impl From<MemoryCategoryView> for Category {
    fn from(value: MemoryCategoryView) -> Self {
        match value {
            MemoryCategoryView::Preference => Self::Preference,
            MemoryCategoryView::Decision => Self::Decision,
            MemoryCategoryView::Fact => Self::Fact,
            MemoryCategoryView::Lesson => Self::Lesson,
            MemoryCategoryView::Workflow => Self::Workflow,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum MemoryStanceView {
    Affirmed,
    Rejected,
}

impl From<Stance> for MemoryStanceView {
    fn from(value: Stance) -> Self {
        match value {
            Stance::Affirmed => Self::Affirmed,
            Stance::Rejected => Self::Rejected,
        }
    }
}

impl From<MemoryStanceView> for Stance {
    fn from(value: MemoryStanceView) -> Self {
        match value {
            MemoryStanceView::Affirmed => Self::Affirmed,
            MemoryStanceView::Rejected => Self::Rejected,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum HeadStateView {
    Proposed,
    Active,
    Dismissed,
}

impl From<HeadState> for HeadStateView {
    fn from(value: HeadState) -> Self {
        match value {
            HeadState::Proposed => Self::Proposed,
            HeadState::Active => Self::Active,
            HeadState::Dismissed => Self::Dismissed,
        }
    }
}

impl From<HeadStateView> for HeadState {
    fn from(value: HeadStateView) -> Self {
        match value {
            HeadStateView::Proposed => Self::Proposed,
            HeadStateView::Active => Self::Active,
            HeadStateView::Dismissed => Self::Dismissed,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum EffectiveBasisView {
    HumanApproved,
    HumanVerbatim,
    PolicyOverride,
}

impl From<EffectiveBasis> for EffectiveBasisView {
    fn from(value: EffectiveBasis) -> Self {
        match value {
            EffectiveBasis::HumanApproved => Self::HumanApproved,
            EffectiveBasis::HumanVerbatim => Self::HumanVerbatim,
            EffectiveBasis::PolicyOverride => Self::PolicyOverride,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum SourceStateView {
    Pending,
    Matched,
    Ambiguous,
    Unmatched,
    Stale,
    Purged,
}

impl From<SourceState> for SourceStateView {
    fn from(value: SourceState) -> Self {
        match value {
            SourceState::Pending => Self::Pending,
            SourceState::Matched => Self::Matched,
            SourceState::Ambiguous => Self::Ambiguous,
            SourceState::Unmatched => Self::Unmatched,
            SourceState::Stale => Self::Stale,
            SourceState::Purged => Self::Purged,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum MemoryListStateInput {
    Effective,
    Proposed,
    Dismissed,
    Archived,
    Superseded,
}

impl From<MemoryListStateInput> for MemoryListState {
    fn from(value: MemoryListStateInput) -> Self {
        match value {
            MemoryListStateInput::Effective => Self::Effective,
            MemoryListStateInput::Proposed => Self::Proposed,
            MemoryListStateInput::Dismissed => Self::Dismissed,
            MemoryListStateInput::Archived => Self::Archived,
            MemoryListStateInput::Superseded => Self::Superseded,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(tag = "kind", content = "project_id", rename_all = "snake_case")]
pub enum MemoryProjectFilterInput {
    #[default]
    All,
    Global,
    Project(String),
}

impl From<MemoryProjectFilterInput> for MemoryProjectFilter {
    fn from(value: MemoryProjectFilterInput) -> Self {
        match value {
            MemoryProjectFilterInput::All => Self::All,
            MemoryProjectFilterInput::Global => Self::Global,
            MemoryProjectFilterInput::Project(pid) => Self::Id(ProjectId::from_raw(pid)),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum RefKindView {
    Tag,
    File,
    Repo,
    Command,
    Symbol,
    Url,
}

impl From<RefKind> for RefKindView {
    fn from(value: RefKind) -> Self {
        match value {
            RefKind::Tag => Self::Tag,
            RefKind::File => Self::File,
            RefKind::Repo => Self::Repo,
            RefKind::Command => Self::Command,
            RefKind::Symbol => Self::Symbol,
            RefKind::Url => Self::Url,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum AuthorKindView {
    Human,
    Agent,
    Harness,
    Compaction,
    Unknown,
}

impl From<AuthorKind> for AuthorKindView {
    fn from(value: AuthorKind) -> Self {
        match value {
            AuthorKind::Human => Self::Human,
            AuthorKind::Agent => Self::Agent,
            AuthorKind::Harness => Self::Harness,
            AuthorKind::Compaction => Self::Compaction,
            AuthorKind::Unknown => Self::Unknown,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum TranscriptRoleView {
    User,
    Assistant,
    System,
}

impl From<TranscriptRole> for TranscriptRoleView {
    fn from(value: TranscriptRole) -> Self {
        match value {
            TranscriptRole::User => Self::User,
            TranscriptRole::Assistant => Self::Assistant,
            TranscriptRole::System => Self::System,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum ReviewActionKindView {
    Approve,
    Dismiss,
    AutoVerify,
    Revoke,
    Pin,
    Unpin,
    Archive,
    ProposeArchive,
    DismissArchive,
    ApplySupersede,
    DeclineSupersede,
    Restore,
}

impl From<MemoryReviewAction> for ReviewActionKindView {
    fn from(value: MemoryReviewAction) -> Self {
        match value {
            MemoryReviewAction::Approve => Self::Approve,
            MemoryReviewAction::Dismiss => Self::Dismiss,
            MemoryReviewAction::AutoVerify => Self::AutoVerify,
            MemoryReviewAction::Revoke => Self::Revoke,
            MemoryReviewAction::Pin => Self::Pin,
            MemoryReviewAction::Unpin => Self::Unpin,
            MemoryReviewAction::Archive => Self::Archive,
            MemoryReviewAction::ProposeArchive => Self::ProposeArchive,
            MemoryReviewAction::DismissArchive => Self::DismissArchive,
            MemoryReviewAction::ApplySupersede => Self::ApplySupersede,
            MemoryReviewAction::DeclineSupersede => Self::DeclineSupersede,
            MemoryReviewAction::Restore => Self::Restore,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum ReviewActorView {
    Human,
    Agent,
    Daemon,
}

impl From<MemoryReviewActor> for ReviewActorView {
    fn from(value: MemoryReviewActor) -> Self {
        match value {
            MemoryReviewActor::Human => Self::Human,
            MemoryReviewActor::Agent => Self::Agent,
            MemoryReviewActor::Daemon => Self::Daemon,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum AgentAccessModeView {
    HumanOnly,
    WriteOnly,
    Full,
}

impl From<AgentAccessMode> for AgentAccessModeView {
    fn from(value: AgentAccessMode) -> Self {
        match value {
            AgentAccessMode::HumanOnly => Self::HumanOnly,
            AgentAccessMode::WriteOnly => Self::WriteOnly,
            AgentAccessMode::Full => Self::Full,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum ProjectKindView {
    Repo,
    Dir,
    Unsorted,
}

impl From<ProjectKind> for ProjectKindView {
    fn from(value: ProjectKind) -> Self {
        match value {
            ProjectKind::Repo => Self::Repo,
            ProjectKind::Dir => Self::Dir,
            ProjectKind::Unsorted => Self::Unsorted,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum ProjectAliasKindView {
    GitRemote,
    GitCommonDir,
    Cwd,
    T3Workspace,
}

impl From<ProjectAliasKind> for ProjectAliasKindView {
    fn from(value: ProjectAliasKind) -> Self {
        match value {
            ProjectAliasKind::GitRemote => Self::GitRemote,
            ProjectAliasKind::GitCommonDir => Self::GitCommonDir,
            ProjectAliasKind::Cwd => Self::Cwd,
            ProjectAliasKind::T3Workspace => Self::T3Workspace,
        }
    }
}

// ---------------------------------------------------------------------------
// Connection, Access, and Daemon Status views
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum ConnectionState {
    Connected,
    NotInstalled,
    DaemonUnavailable,
    ClientOutdated,
    DaemonOutdated,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ConnectionStatusView {
    pub state: ConnectionState,
    pub data_dir: String,
    pub is_default_dir: bool,
    pub client_version: String,
    pub client_rpc_version: u32,
    pub daemon_version: Option<String>,
    pub daemon_rpc_version: Option<u32>,
    pub store_schema_version: Option<u32>,
    pub message: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct AccessPolicyView {
    pub agent_mode: AgentAccessModeView,
    pub require_terminal: bool,
    #[cfg_attr(test, ts(type = "number"))]
    pub updated_at: i64,
}

impl From<AccessPolicy> for AccessPolicyView {
    fn from(p: AccessPolicy) -> Self {
        Self {
            agent_mode: p.agent_mode.into(),
            require_terminal: p.require_terminal,
            updated_at: p.updated_at,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ProjectAliasView {
    pub kind: ProjectAliasKindView,
    pub path: String,
}

impl From<ProjectPathAlias> for ProjectAliasView {
    fn from(a: ProjectPathAlias) -> Self {
        Self {
            kind: a.kind.into(),
            path: a.path,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ProjectSummaryView {
    pub project_id: String,
    pub name: String,
    pub kind: ProjectKindView,
    pub merged_into: Option<String>,
    pub path_aliases: Vec<ProjectAliasView>,
}

/// Returns `true` when `project` is a scrubbed shell left behind after a project hard delete
/// (empty name and zero path aliases, §3.10, §19.2).
pub(crate) fn is_scrubbed_project_shell(project: &ProjectSummary) -> bool {
    project.name.is_empty() && project.path_aliases.is_empty()
}

impl From<ProjectSummary> for ProjectSummaryView {
    fn from(p: ProjectSummary) -> Self {
        Self {
            project_id: p.project_id.as_str().to_string(),
            name: sanitize_for_display(&p.name).text,
            kind: p.kind.into(),
            merged_into: p.merged_into.map(|id| id.as_str().to_string()),
            path_aliases: p.path_aliases.into_iter().map(Into::into).collect(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct IssueCountView {
    pub code: String,
    pub count: usize,
}

impl From<IssueCount> for IssueCountView {
    fn from(i: IssueCount) -> Self {
        Self {
            code: i.code,
            count: i.count,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct SourceErrorView {
    pub provider: String,
    pub error_code: String,
    #[cfg_attr(test, ts(type = "number | null"))]
    pub backoff_until_ms: Option<i64>,
}

impl From<SourceErrorBrief> for SourceErrorView {
    fn from(e: SourceErrorBrief) -> Self {
        Self {
            provider: e.provider,
            error_code: e.error_code,
            backoff_until_ms: e.backoff_until_ms,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct DaemonStatusView {
    pub version: String,
    pub rpc_version: u32,
    pub pid: u32,
    pub sources: usize,
    pub sessions: usize,
    pub events: usize,
    pub active_memories: usize,
    pub pending_reviews: usize,
    pub issues: Vec<IssueCountView>,
    #[cfg_attr(test, ts(type = "number"))]
    pub latest_seq: i64,
    #[cfg_attr(test, ts(type = "number"))]
    pub verified_seq: i64,
    pub purge_cleanup_pending: bool,
    pub index_ready: bool,
    #[cfg_attr(test, ts(type = "number | null"))]
    pub index_applied_seq: Option<i64>,
    #[cfg_attr(test, ts(type = "number | null"))]
    pub index_lag: Option<i64>,
    pub writes_halted_reason: Option<String>,
    pub source_errors: Vec<SourceErrorView>,
    pub projects: Vec<ProjectSummaryView>,
    pub access_policy: Option<AccessPolicyView>,
}

impl From<DaemonStatus> for DaemonStatusView {
    fn from(s: DaemonStatus) -> Self {
        Self {
            version: s.version,
            rpc_version: s.rpc_version,
            pid: s.pid,
            sources: s.store.sources,
            sessions: s.store.sessions,
            events: s.store.events,
            active_memories: s.store.active_memories,
            pending_reviews: s.store.pending_reviews,
            issues: s.store.issues.into_iter().map(Into::into).collect(),
            latest_seq: s.store.latest_seq,
            verified_seq: s.store.verified_seq,
            purge_cleanup_pending: s.store.purge_cleanup_pending,
            index_ready: s.index_ready,
            index_applied_seq: s.index_applied_seq,
            index_lag: s.index_lag,
            writes_halted_reason: s.writes_halted_reason,
            source_errors: s.source_errors.into_iter().map(Into::into).collect(),
            projects: s
                .projects
                .into_iter()
                .filter(|p| !is_scrubbed_project_shell(p))
                .map(Into::into)
                .collect(),
            access_policy: s.access_policy.map(Into::into),
        }
    }
}

// ---------------------------------------------------------------------------
// Pending review queue inputs & display views
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ReviewCursorView {
    #[cfg_attr(test, ts(type = "number"))]
    pub head_recorded_at: i64,
    pub memory_id: String,
}

impl From<ReviewCursor> for ReviewCursorView {
    fn from(c: ReviewCursor) -> Self {
        Self {
            head_recorded_at: c.head_recorded_at,
            memory_id: c.memory_id.as_str().to_string(),
        }
    }
}

impl From<ReviewCursorView> for ReviewCursor {
    fn from(c: ReviewCursorView) -> Self {
        Self {
            head_recorded_at: c.head_recorded_at,
            memory_id: MemoryId::from_raw(c.memory_id),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ReviewFilterInput {
    #[serde(default)]
    pub scope: Option<MemoryScopeView>,
    #[serde(default)]
    pub project_id: Option<String>,
    #[serde(default)]
    pub provider: Option<String>,
    #[serde(default)]
    pub native_session_id: Option<String>,
    #[serde(default)]
    #[cfg_attr(test, ts(as = "Option<bool>", optional))]
    pub background_only: bool,
    #[serde(default)]
    pub memory_id: Option<String>,
    #[serde(default)]
    pub limit: Option<usize>,
    #[serde(default)]
    pub cursor: Option<ReviewCursorView>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct DenialReasonView {
    pub code: String,
    pub label: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct QuotedSpanView {
    pub char_start: usize,
    pub char_end: usize,
}

impl From<QuotedSpan> for QuotedSpanView {
    fn from(s: QuotedSpan) -> Self {
        Self {
            char_start: s.char_start,
            char_end: s.char_end,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct EvidenceSummaryView {
    #[cfg_attr(test, ts(type = "number"))]
    pub ord: i64,
    pub quote: Option<String>,
    pub event_id: Option<String>,
    pub source_state: SourceStateView,
    pub span: Option<QuotedSpanView>,
    pub denial_reasons: Vec<DenialReasonView>,
    pub gate_version: Option<u32>,
    #[cfg_attr(test, ts(type = "number | null"))]
    pub checked_at: Option<i64>,
    pub hidden_chars: bool,
}

impl From<EvidenceSummary> for EvidenceSummaryView {
    fn from(e: EvidenceSummary) -> Self {
        let (quote, hidden_chars) = match e.quote {
            Some(q) => {
                let s = sanitize_for_display(&q);
                (Some(s.text), s.hidden_chars)
            }
            None => (None, false),
        };
        let denial_reasons = e
            .denial_reasons
            .into_iter()
            .map(|r| DenialReasonView {
                code: r.as_str().to_string(),
                label: denial_reason_label(r).to_string(),
            })
            .collect();
        Self {
            ord: e.ord,
            quote,
            event_id: e.event_id.map(|id| id.as_str().to_string()),
            source_state: e.source_state.into(),
            span: e.span.map(Into::into),
            denial_reasons,
            gate_version: e.gate_version,
            checked_at: e.checked_at,
            hidden_chars,
        }
    }
}

/// Pending archive proposal. Deliberately omits provider/session because `memory_reviews` does
/// not record which provider proposed archiving (§6.2).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct PendingArchiveProposalView {
    pub review_id: String,
    pub version_id: String,
    pub reason: Option<String>,
    #[cfg_attr(test, ts(type = "number"))]
    pub recorded_at: i64,
    pub hidden_chars: bool,
}

impl From<PendingArchiveProposal> for PendingArchiveProposalView {
    fn from(p: PendingArchiveProposal) -> Self {
        let (reason, hidden_chars) = match p.reason {
            Some(r) => {
                let s = sanitize_for_display(&r);
                (Some(s.text), s.hidden_chars)
            }
            None => (None, false),
        };
        Self {
            review_id: p.review_id.as_str().to_string(),
            version_id: p.version_id.as_str().to_string(),
            reason,
            recorded_at: p.recorded_at,
            hidden_chars,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct SupersedeTargetView {
    pub memory_id: String,
    pub head_version_id: String,
    pub effective_version_id: Option<String>,
    pub effective_basis: Option<EffectiveBasisView>,
    pub is_pinned: bool,
    pub superseded_by: Option<String>,
}

impl From<SupersedeTargetSnapshot> for SupersedeTargetView {
    fn from(s: SupersedeTargetSnapshot) -> Self {
        Self {
            memory_id: s.memory_id.as_str().to_string(),
            head_version_id: s.head_version_id.as_str().to_string(),
            effective_version_id: s.effective_version_id.map(|id| id.as_str().to_string()),
            effective_basis: s.effective_basis.map(Into::into),
            is_pinned: s.is_pinned,
            superseded_by: s.superseded_by.map(|id| id.as_str().to_string()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct EffectiveVersionReviewView {
    pub version_id: String,
    pub category: MemoryCategoryView,
    pub stance: MemoryStanceView,
    pub title: String,
    pub body: String,
    pub reason: String,
    #[cfg_attr(test, ts(type = "number"))]
    pub recorded_at: i64,
    #[cfg_attr(test, ts(type = "number | null"))]
    pub valid_from: Option<i64>,
    #[cfg_attr(test, ts(type = "number | null"))]
    pub valid_to: Option<i64>,
    #[cfg_attr(test, ts(type = "number | null"))]
    pub expires_at: Option<i64>,
    pub content_hash: String,
    pub evidence: Vec<EvidenceSummaryView>,
    pub hidden_chars: bool,
}

impl From<EffectiveVersionReviewInfo> for EffectiveVersionReviewView {
    fn from(info: EffectiveVersionReviewInfo) -> Self {
        let title = sanitize_for_display(&info.title);
        let body = sanitize_for_display(&info.body);
        let reason = sanitize_for_display(&info.reason);
        let evidence: Vec<EvidenceSummaryView> =
            info.evidence.into_iter().map(Into::into).collect();
        let hidden_chars = title.hidden_chars
            || body.hidden_chars
            || reason.hidden_chars
            || evidence.iter().any(|e| e.hidden_chars);
        Self {
            version_id: info.version_id.as_str().to_string(),
            category: info.category.into(),
            stance: info.stance.into(),
            title: title.text,
            body: body.text,
            reason: reason.text,
            recorded_at: info.recorded_at,
            valid_from: info.valid_from,
            valid_to: info.valid_to,
            expires_at: info.expires_at,
            content_hash: encode_hex32(&info.content_hash),
            evidence,
            hidden_chars,
        }
    }
}

#[allow(clippy::struct_excessive_bools)]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct PendingReviewItemView {
    pub memory_id: String,
    pub scope: MemoryScopeView,
    pub project_id: Option<String>,
    pub lifecycle: MemoryLifecycleView,
    pub topic_key: Option<String>,
    pub head_version_id: String,
    pub head_state: HeadStateView,
    pub head_category: MemoryCategoryView,
    pub head_stance: MemoryStanceView,
    pub head_title: String,
    pub head_body: String,
    pub head_reason: String,
    pub head_content_hash: String,
    #[cfg_attr(test, ts(type = "number"))]
    pub head_recorded_at: i64,
    #[cfg_attr(test, ts(type = "number | null"))]
    pub head_valid_from: Option<i64>,
    #[cfg_attr(test, ts(type = "number | null"))]
    pub head_valid_to: Option<i64>,
    #[cfg_attr(test, ts(type = "number | null"))]
    pub head_expires_at: Option<i64>,
    pub head_supersedes_memory_id: Option<String>,
    pub head_provider: Option<String>,
    pub head_native_session_id: Option<String>,
    pub effective_version_id: Option<String>,
    pub effective_basis: Option<EffectiveBasisView>,
    pub effective_detail: Option<EffectiveVersionReviewView>,
    #[cfg_attr(test, ts(type = "number | null"))]
    pub pinned_at: Option<i64>,
    pub needs_approval: bool,
    pub pending_archive_proposal: Option<PendingArchiveProposalView>,
    pub pending_supersede: Option<SupersedeTargetView>,
    pub head_evidence: Vec<EvidenceSummaryView>,
    pub effective_evidence_stale: bool,
    #[serde(default)]
    #[cfg_attr(test, ts(as = "Option<bool>", optional))]
    pub background: bool,
    pub hidden_chars: bool,
}

impl From<PendingReviewItem> for PendingReviewItemView {
    fn from(item: PendingReviewItem) -> Self {
        let title = sanitize_for_display(&item.head_title);
        let body = sanitize_for_display(&item.head_body);
        let reason = sanitize_for_display(&item.head_reason);
        let head_evidence: Vec<EvidenceSummaryView> =
            item.head_evidence.into_iter().map(Into::into).collect();
        let effective_detail = item.effective_detail.map(EffectiveVersionReviewView::from);
        let pending_archive_proposal = item
            .pending_archive_proposal
            .map(PendingArchiveProposalView::from);

        let hidden_chars = title.hidden_chars
            || body.hidden_chars
            || reason.hidden_chars
            || head_evidence.iter().any(|e| e.hidden_chars)
            || effective_detail.as_ref().is_some_and(|d| d.hidden_chars)
            || pending_archive_proposal
                .as_ref()
                .is_some_and(|p| p.hidden_chars);

        Self {
            memory_id: item.memory_id.as_str().to_string(),
            scope: item.scope.into(),
            project_id: item.project_id.map(|id| id.as_str().to_string()),
            lifecycle: item.lifecycle.into(),
            topic_key: item.topic_key,
            head_version_id: item.head_version_id.as_str().to_string(),
            head_state: item.head_state.into(),
            head_category: item.head_category.into(),
            head_stance: item.head_stance.into(),
            head_title: title.text,
            head_body: body.text,
            head_reason: reason.text,
            head_content_hash: encode_hex32(&item.head_content_hash),
            head_recorded_at: item.head_recorded_at,
            head_valid_from: item.head_valid_from,
            head_valid_to: item.head_valid_to,
            head_expires_at: item.head_expires_at,
            head_supersedes_memory_id: item
                .head_supersedes_memory_id
                .map(|id| id.as_str().to_string()),
            head_provider: item.head_provider,
            head_native_session_id: item.head_native_session_id,
            effective_version_id: item.effective_version_id.map(|id| id.as_str().to_string()),
            effective_basis: item.effective_basis.map(Into::into),
            effective_detail,
            pinned_at: item.pinned_at,
            needs_approval: item.needs_approval,
            pending_archive_proposal,
            pending_supersede: item.pending_supersede.map(Into::into),
            head_evidence,
            effective_evidence_stale: item.effective_evidence_stale,
            background: item.background,
            hidden_chars,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct PendingReviewsPageView {
    pub items: Vec<PendingReviewItemView>,
    pub total: usize,
    pub next_cursor: Option<ReviewCursorView>,
}

impl From<HumanReviewResponse> for PendingReviewsPageView {
    fn from(resp: HumanReviewResponse) -> Self {
        Self {
            items: resp.items.into_iter().map(Into::into).collect(),
            total: resp.total,
            next_cursor: resp.next_cursor.map(Into::into),
        }
    }
}

// ---------------------------------------------------------------------------
// Memories browser inputs & display views
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct MemoryListCursorView {
    #[cfg_attr(test, ts(type = "number"))]
    pub recorded_at: i64,
    pub memory_id: String,
}

impl From<MemoryListCursor> for MemoryListCursorView {
    fn from(c: MemoryListCursor) -> Self {
        Self {
            recorded_at: c.recorded_at,
            memory_id: c.memory_id.as_str().to_string(),
        }
    }
}

impl From<MemoryListCursorView> for MemoryListCursor {
    fn from(c: MemoryListCursorView) -> Self {
        Self {
            recorded_at: c.recorded_at,
            memory_id: MemoryId::from_raw(c.memory_id),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ListMemoriesInput {
    pub state: MemoryListStateInput,
    #[serde(default)]
    pub project: MemoryProjectFilterInput,
    #[serde(default)]
    pub limit: Option<usize>,
    #[serde(default)]
    pub cursor: Option<MemoryListCursorView>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[allow(clippy::struct_excessive_bools)]
pub struct MemoryListItemView {
    pub memory_id: String,
    pub version_id: String,
    pub scope: MemoryScopeView,
    pub project_id: Option<String>,
    pub lifecycle: MemoryLifecycleView,
    pub topic_key: Option<String>,
    pub category: MemoryCategoryView,
    pub stance: MemoryStanceView,
    pub title: String,
    pub body_excerpt: String,
    pub body_chars: usize,
    pub head_state: HeadStateView,
    pub effective_basis: Option<EffectiveBasisView>,
    pub has_pending_update: bool,
    pub pinned: bool,
    #[cfg_attr(test, ts(type = "number | null"))]
    pub archived_at: Option<i64>,
    pub superseded_by: Option<String>,
    #[cfg_attr(test, ts(type = "number | null"))]
    pub valid_from: Option<i64>,
    #[cfg_attr(test, ts(type = "number | null"))]
    pub valid_to: Option<i64>,
    #[cfg_attr(test, ts(type = "number | null"))]
    pub expires_at: Option<i64>,
    pub active_now: bool,
    #[cfg_attr(test, ts(type = "number"))]
    pub recorded_at: i64,
    #[cfg_attr(test, ts(type = "number | null"))]
    pub approved_at: Option<i64>,
    pub provider: Option<String>,
    #[serde(default)]
    #[cfg_attr(test, ts(as = "Option<bool>", optional))]
    pub background: bool,
    pub hidden_chars: bool,
}

impl From<MemoryListItem> for MemoryListItemView {
    fn from(item: MemoryListItem) -> Self {
        let title = sanitize_for_display(&item.title);
        let excerpt = sanitize_for_display(&item.body_excerpt);
        let hidden_chars = title.hidden_chars || excerpt.hidden_chars;
        Self {
            memory_id: item.memory_id.as_str().to_string(),
            version_id: item.version_id.as_str().to_string(),
            scope: item.scope.into(),
            project_id: item.project_id.map(|id| id.as_str().to_string()),
            lifecycle: item.lifecycle.into(),
            topic_key: item.topic_key,
            category: item.category.into(),
            stance: item.stance.into(),
            title: title.text,
            body_excerpt: excerpt.text,
            body_chars: item.body_chars,
            head_state: item.head_state.into(),
            effective_basis: item.effective_basis.map(Into::into),
            has_pending_update: item.has_pending_update,
            pinned: item.pinned,
            archived_at: item.archived_at,
            superseded_by: item.superseded_by.map(|id| id.as_str().to_string()),
            valid_from: item.valid_from,
            valid_to: item.valid_to,
            expires_at: item.expires_at,
            active_now: item.active_now,
            recorded_at: item.recorded_at,
            approved_at: item.approved_at,
            provider: item.provider,
            background: item.background,
            hidden_chars,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct MemoriesPageView {
    pub items: Vec<MemoryListItemView>,
    pub total: usize,
    pub next_cursor: Option<MemoryListCursorView>,
}

impl From<HumanMemoriesResponse> for MemoriesPageView {
    fn from(resp: HumanMemoriesResponse) -> Self {
        Self {
            items: resp.items.into_iter().map(Into::into).collect(),
            total: resp.total,
            next_cursor: resp.next_cursor.map(Into::into),
        }
    }
}

// ---------------------------------------------------------------------------
// Memory detail (combined `open` + `memory_history`) & event context views
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct MemoryDetailInput {
    pub memory_id: String,
    #[serde(default)]
    pub version_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct MemoryRefView {
    pub kind: RefKindView,
    pub value: String,
    pub hidden_chars: bool,
}

impl From<MemoryRef> for MemoryRefView {
    fn from(r: MemoryRef) -> Self {
        let val = sanitize_for_display(&r.value);
        Self {
            kind: r.kind.into(),
            value: val.text,
            hidden_chars: val.hidden_chars,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct EvidenceBriefView {
    #[cfg_attr(test, ts(type = "number"))]
    pub ord: i64,
    pub quote: Option<String>,
    pub event_id: Option<String>,
    pub source_state: SourceStateView,
    pub hidden_chars: bool,
}

impl From<EvidenceBrief> for EvidenceBriefView {
    fn from(e: EvidenceBrief) -> Self {
        let (quote, hidden_chars) = match e.quote {
            Some(q) => {
                let s = sanitize_for_display(&q);
                (Some(s.text), s.hidden_chars)
            }
            None => (None, false),
        };
        Self {
            ord: e.ord,
            quote,
            event_id: e.event_id.map(|id| id.as_str().to_string()),
            source_state: e.source_state.into(),
            hidden_chars,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct VersionHistoryItemView {
    pub version_id: String,
    pub author_kind: AuthorKindView,
    pub provider: Option<String>,
    pub native_session_id: Option<String>,
    pub session_id: Option<String>,
    #[cfg_attr(test, ts(type = "number"))]
    pub recorded_at: i64,
    pub category: Option<MemoryCategoryView>,
    pub stance: Option<MemoryStanceView>,
    #[cfg_attr(test, ts(type = "number | null"))]
    pub valid_from: Option<i64>,
    #[cfg_attr(test, ts(type = "number | null"))]
    pub valid_to: Option<i64>,
    #[cfg_attr(test, ts(type = "number | null"))]
    pub expires_at: Option<i64>,
    #[serde(default)]
    #[cfg_attr(test, ts(as = "Option<bool>", optional))]
    pub background: bool,
}

/// Audit review entry from `memory_reviews`. Never guesses or substitutes a provider.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ReviewActionItemView {
    pub action: ReviewActionKindView,
    pub actor: ReviewActorView,
    pub version_id: String,
    pub reason: Option<String>,
    #[cfg_attr(test, ts(type = "number"))]
    pub recorded_at: i64,
    pub hidden_chars: bool,
}

impl From<MemoryReviewActionItem> for ReviewActionItemView {
    fn from(item: MemoryReviewActionItem) -> Self {
        let (reason, hidden_chars) = match item.reason {
            Some(r) => {
                let s = sanitize_for_display(&r);
                (Some(s.text), s.hidden_chars)
            }
            None => (None, false),
        };
        Self {
            action: item.action.into(),
            actor: item.actor.into(),
            version_id: item.version_id.as_str().to_string(),
            reason,
            recorded_at: item.recorded_at,
            hidden_chars,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct AnchorView {
    pub session_id: String,
    pub event_id: String,
}

impl From<MemoryHistoryAnchor> for AnchorView {
    fn from(a: MemoryHistoryAnchor) -> Self {
        Self {
            session_id: a.session_id.as_str().to_string(),
            event_id: a.event_id.as_str().to_string(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct OpenedVersionView {
    pub version_id: String,
    pub category: MemoryCategoryView,
    pub stance: MemoryStanceView,
    pub author_kind: AuthorKindView,
    #[cfg_attr(test, ts(type = "number"))]
    pub recorded_at: i64,
    #[cfg_attr(test, ts(type = "number | null"))]
    pub valid_from: Option<i64>,
    #[cfg_attr(test, ts(type = "number | null"))]
    pub valid_to: Option<i64>,
    #[cfg_attr(test, ts(type = "number | null"))]
    pub expires_at: Option<i64>,
    pub content_hash: String,
    pub title: String,
    pub body: String,
    pub reason: String,
    pub provider: Option<String>,
    pub native_session_id: Option<String>,
    pub session_id: Option<String>,
    pub refs: Vec<MemoryRefView>,
    pub evidence: Vec<EvidenceBriefView>,
    #[serde(default)]
    #[cfg_attr(test, ts(as = "Option<bool>", optional))]
    pub background: bool,
    pub hidden_chars: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct MemoryDetailView {
    pub memory_id: String,
    pub scope: MemoryScopeView,
    pub project_id: Option<String>,
    pub lifecycle: MemoryLifecycleView,
    pub topic_key: Option<String>,
    pub head_version_id: String,
    pub head_state: HeadStateView,
    pub effective_version_id: Option<String>,
    pub effective_basis: Option<EffectiveBasisView>,
    pub has_pending_update: bool,
    pub superseded_by: Option<String>,
    #[cfg_attr(test, ts(type = "number | null"))]
    pub pinned_at: Option<i64>,
    #[cfg_attr(test, ts(type = "number | null"))]
    pub archived_at: Option<i64>,
    pub unverified: bool,
    pub pending_archive_proposal: Option<PendingArchiveProposalView>,
    pub pending_supersede: Option<SupersedeTargetView>,
    pub version: OpenedVersionView,
    pub versions: Vec<VersionHistoryItemView>,
    pub versions_total: usize,
    pub actions: Vec<ReviewActionItemView>,
    pub actions_total: usize,
    pub anchor: Option<AnchorView>,
    pub hidden_chars: bool,
}

impl OpenedVersionView {
    fn from_version_and_prov(
        version: VersionDetail,
        prov: Option<&MemoryVersionProvenance>,
    ) -> Self {
        let title = sanitize_for_display(&version.title);
        let body = sanitize_for_display(&version.body);
        let reason = sanitize_for_display(&version.reason);
        let refs: Vec<MemoryRefView> = version.refs.into_iter().map(Into::into).collect();
        let evidence: Vec<EvidenceBriefView> =
            version.evidence.into_iter().map(Into::into).collect();
        let hidden_chars = title.hidden_chars
            || body.hidden_chars
            || reason.hidden_chars
            || refs.iter().any(|r| r.hidden_chars)
            || evidence.iter().any(|e| e.hidden_chars);

        Self {
            version_id: version.meta.version_id.as_str().to_string(),
            category: version.meta.category.into(),
            stance: version.meta.stance.into(),
            author_kind: version.meta.author_kind.into(),
            recorded_at: version.meta.recorded_at,
            valid_from: version.meta.valid_from,
            valid_to: version.meta.valid_to,
            expires_at: version.meta.expires_at,
            content_hash: encode_hex32(&version.content_hash),
            title: title.text,
            body: body.text,
            reason: reason.text,
            provider: prov.and_then(|p| p.provider.clone()),
            native_session_id: prov.and_then(|p| p.native_session_id.clone()),
            session_id: prov
                .and_then(|p| p.session_id.as_ref())
                .map(|id| id.as_str().to_string()),
            refs,
            evidence,
            background: prov.is_some_and(|p| p.background),
            hidden_chars,
        }
    }
}

impl MemoryDetailView {
    pub(crate) fn from_open_and_history(detail: MemoryDetail, history: MemoryHistory) -> Self {
        let mut meta_by_vid: HashMap<String, VersionMeta> = HashMap::new();
        meta_by_vid.insert(
            detail.version.meta.version_id.as_str().to_string(),
            detail.version.meta.clone(),
        );
        for other in detail.other_versions {
            meta_by_vid.insert(other.version_id.as_str().to_string(), other);
        }

        let opened_version_id = detail.version.meta.version_id.clone();
        let opened_prov = history
            .versions
            .iter()
            .find(|v| v.version_id == opened_version_id);
        let opened_version = OpenedVersionView::from_version_and_prov(detail.version, opened_prov);
        let version_hidden = opened_version.hidden_chars;

        let versions: Vec<VersionHistoryItemView> = history
            .versions
            .into_iter()
            .map(|vp| {
                let meta = meta_by_vid.get(vp.version_id.as_str());
                VersionHistoryItemView {
                    version_id: vp.version_id.as_str().to_string(),
                    author_kind: vp.author_kind.into(),
                    provider: vp.provider,
                    native_session_id: vp.native_session_id,
                    session_id: vp.session_id.map(|id| id.as_str().to_string()),
                    recorded_at: vp.recorded_at,
                    category: meta.map(|m| m.category.into()),
                    stance: meta.map(|m| m.stance.into()),
                    valid_from: meta.and_then(|m| m.valid_from),
                    valid_to: meta.and_then(|m| m.valid_to),
                    expires_at: meta.and_then(|m| m.expires_at),
                    background: vp.background,
                }
            })
            .collect();

        let actions: Vec<ReviewActionItemView> =
            history.actions.into_iter().map(Into::into).collect();
        let pending_archive_proposal = if detail.archived_at.is_some() {
            None
        } else {
            history
                .pending_archive_proposal
                .map(PendingArchiveProposalView::from)
        };
        let pending_supersede = history.pending_supersede.map(Into::into);
        let anchor_matches = match history.anchor_version_id {
            Some(ref anchor_vid) => *anchor_vid == opened_version_id,
            None => opened_version_id == detail.head_version_id,
        };
        let anchor = if anchor_matches {
            history.anchor.map(Into::into)
        } else {
            None
        };
        let hidden_chars = version_hidden
            || actions.iter().any(|a| a.hidden_chars)
            || pending_archive_proposal
                .as_ref()
                .is_some_and(|p| p.hidden_chars);
        let has_pending_update =
            detail.effective_version_id.is_some() && detail.head_state == HeadState::Proposed;

        Self {
            memory_id: detail.memory_id.as_str().to_string(),
            scope: detail.scope.into(),
            project_id: detail.project_id.map(|id| id.as_str().to_string()),
            lifecycle: detail.lifecycle.into(),
            topic_key: detail.topic_key,
            head_version_id: detail.head_version_id.as_str().to_string(),
            head_state: detail.head_state.into(),
            effective_version_id: detail
                .effective_version_id
                .map(|id| id.as_str().to_string()),
            effective_basis: detail.effective_basis.map(Into::into),
            has_pending_update,
            superseded_by: detail.superseded_by.map(|id| id.as_str().to_string()),
            pinned_at: detail.pinned_at,
            archived_at: detail.archived_at,
            unverified: detail.unverified,
            pending_archive_proposal,
            pending_supersede,
            version: opened_version,
            versions,
            versions_total: history.versions_total,
            actions,
            actions_total: history.actions_total,
            anchor,
            hidden_chars,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(tag = "outcome", content = "detail", rename_all = "snake_case")]
pub enum MemoryDetailOutcomeView {
    Found(Box<MemoryDetailView>),
    NotFound,
    VersionNotFound,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct EventContextInput {
    pub event_id: String,
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default)]
    pub before: usize,
    #[serde(default)]
    pub after: usize,
    #[serde(default)]
    pub text_from: usize,
}

/// Raw character offset where the next slice of a long message starts.
pub(crate) fn next_text_from(
    raw_slice: &str,
    text_from: usize,
    total_chars: usize,
) -> Option<usize> {
    let end = text_from.saturating_add(raw_slice.chars().count());
    (end < total_chars && !raw_slice.is_empty()).then_some(end)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct EventTextView {
    pub event_id: String,
    #[cfg_attr(test, ts(type = "number"))]
    pub ordinal: i64,
    pub role: TranscriptRoleView,
    pub author_kind: AuthorKindView,
    #[cfg_attr(test, ts(type = "number | null"))]
    pub occurred_at: Option<i64>,
    pub text: String,
    pub text_from: usize,
    pub total_chars: usize,
    /// Raw offset of the next unread slice, or `None` once the message is fully read.
    pub next_text_from: Option<usize>,
    pub hidden_chars: bool,
}

impl From<EventText> for EventTextView {
    fn from(e: EventText) -> Self {
        let text = sanitize_for_display(&e.text);
        Self {
            event_id: e.event_id.as_str().to_string(),
            ordinal: e.ordinal,
            role: e.role.into(),
            author_kind: e.author_kind.into(),
            occurred_at: e.occurred_at,
            text: text.text,
            text_from: e.text_from,
            total_chars: e.total_chars,
            next_text_from: next_text_from(&e.text, e.text_from, e.total_chars),
            hidden_chars: text.hidden_chars,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct EventWindowView {
    pub session_id: String,
    pub provider: String,
    pub native_session_id: String,
    pub project_id: Option<String>,
    pub before: Vec<EventTextView>,
    pub event: EventTextView,
    pub after: Vec<EventTextView>,
    pub hidden_chars: bool,
}

impl From<EventWindow> for EventWindowView {
    fn from(w: EventWindow) -> Self {
        let before: Vec<EventTextView> = w.before.into_iter().map(Into::into).collect();
        let event = EventTextView::from(w.event);
        let after: Vec<EventTextView> = w.after.into_iter().map(Into::into).collect();
        let hidden_chars = event.hidden_chars
            || before.iter().any(|e| e.hidden_chars)
            || after.iter().any(|e| e.hidden_chars);
        Self {
            session_id: w.session_id.as_str().to_string(),
            provider: w.provider,
            native_session_id: w.native_session_id,
            project_id: w.project_id.map(|id| id.as_str().to_string()),
            before,
            event,
            after,
            hidden_chars,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(tag = "outcome", content = "detail", rename_all = "snake_case")]
pub enum EventContextOutcomeView {
    Found(Box<EventWindowView>),
    EventNotFound,
    NotInSession,
}

// ---------------------------------------------------------------------------
// Mutation inputs & outcomes
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ExpectedSupersedeTargetInput {
    pub memory_id: String,
    pub head_version_id: String,
    #[serde(default)]
    pub effective_version_id: Option<String>,
}

impl From<ExpectedSupersedeTargetInput> for ExpectedSupersedeTarget {
    fn from(t: ExpectedSupersedeTargetInput) -> Self {
        Self {
            memory_id: MemoryId::from_raw(t.memory_id),
            head_version_id: VersionId::from_raw(t.head_version_id),
            effective_version_id: t.effective_version_id.map(VersionId::from_raw),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ExpectedMemoryStateInput {
    pub head_version_id: String,
    pub head_state: HeadStateView,
    #[serde(default)]
    pub effective_version_id: Option<String>,
    #[serde(default)]
    pub archive_proposal_review_id: Option<String>,
    pub pinned: bool,
    pub archived: bool,
    #[serde(default)]
    pub superseded_by: Option<String>,
    #[serde(default)]
    pub supersede_target: Option<ExpectedSupersedeTargetInput>,
}

impl From<ExpectedMemoryStateInput> for ExpectedMemoryState {
    fn from(s: ExpectedMemoryStateInput) -> Self {
        Self {
            head_version_id: VersionId::from_raw(s.head_version_id),
            head_state: s.head_state.into(),
            effective_version_id: s.effective_version_id.map(VersionId::from_raw),
            archive_proposal_review_id: s.archive_proposal_review_id.map(ReviewId::from_raw),
            pinned: s.pinned,
            archived: s.archived,
            superseded_by: s.superseded_by.map(MemoryId::from_raw),
            supersede_target: s.supersede_target.map(Into::into),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SupersedeDecisionInput {
    Apply {
        expected_target_effective_version: Option<String>,
    },
    Decline,
}

impl From<SupersedeDecisionInput> for SupersedeDecision {
    fn from(d: SupersedeDecisionInput) -> Self {
        match d {
            SupersedeDecisionInput::Apply {
                expected_target_effective_version,
            } => Self::Apply {
                expected_target_effective_version: expected_target_effective_version
                    .map(VersionId::from_raw),
            },
            SupersedeDecisionInput::Decline => Self::Decline,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ApproveInput {
    pub memory_id: String,
    pub version_id: String,
    pub content_hash: String,
    pub expected_state: ExpectedMemoryStateInput,
    #[serde(default)]
    pub supersede_decision: Option<SupersedeDecisionInput>,
    #[serde(default)]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(tag = "outcome", content = "detail", rename_all = "snake_case")]
pub enum ApproveOutcomeView {
    Approved {
        memory_id: String,
        version_id: String,
        superseded_memory_id: Option<String>,
        supersede_declined: bool,
    },
    SupersedeConfirmationRequired(SupersedeTargetView),
    SupersedeTargetChanged(SupersedeTargetView),
    SupersedeConflict(SupersedeTargetView),
    NotFound,
    NotHead {
        head_version_id: String,
    },
    ContentHashMismatch,
    RejectedPinned,
    RejectedArchived,
    RejectedSuperseded,
    RejectedPurged,
    ValidationFailed {
        message: String,
    },
}

impl From<ApproveOutcome> for ApproveOutcomeView {
    fn from(outcome: ApproveOutcome) -> Self {
        match outcome {
            ApproveOutcome::Approved {
                memory_id,
                version_id,
                superseded_memory_id,
                supersede_declined,
                ..
            } => Self::Approved {
                memory_id: memory_id.as_str().to_string(),
                version_id: version_id.as_str().to_string(),
                superseded_memory_id: superseded_memory_id.map(|id| id.as_str().to_string()),
                supersede_declined,
            },
            ApproveOutcome::SupersedeConfirmationRequired(t) => {
                Self::SupersedeConfirmationRequired(t.into())
            }
            ApproveOutcome::SupersedeTargetChanged(t) => Self::SupersedeTargetChanged(t.into()),
            ApproveOutcome::SupersedeConflict(t) => Self::SupersedeConflict(t.into()),
            ApproveOutcome::NotFound => Self::NotFound,
            ApproveOutcome::NotHead { head_version_id } => Self::NotHead {
                head_version_id: head_version_id.as_str().to_string(),
            },
            ApproveOutcome::ContentHashMismatch => Self::ContentHashMismatch,
            ApproveOutcome::RejectedPinned => Self::RejectedPinned,
            ApproveOutcome::RejectedArchived => Self::RejectedArchived,
            ApproveOutcome::RejectedSuperseded => Self::RejectedSuperseded,
            ApproveOutcome::RejectedPurged => Self::RejectedPurged,
            ApproveOutcome::ValidationFailed(f) => Self::ValidationFailed {
                message: format_validation_failure_zh(&f),
            },
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct BatchApproveItemInput {
    pub memory_id: String,
    pub version_id: String,
    pub content_hash: String,
    pub expected_state: ExpectedMemoryStateInput,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct BatchApproveInput {
    pub items: Vec<BatchApproveItemInput>,
    #[serde(default)]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum BatchApproveSkipReason {
    NotPending,
    ContentChanged,
    UpdatesExistingMemory,
    HasPendingSupersede,
    HasArchiveProposal,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum BatchApproveItemStatus {
    Approved {
        version_id: String,
    },
    Skipped {
        reason: BatchApproveSkipReason,
        message: String,
    },
    Failed {
        code: String,
        message: String,
    },
    OutcomeUnknown {
        error: AppError,
    },
    NotSubmitted {
        message: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct BatchApproveItemResult {
    pub memory_id: String,
    pub result: BatchApproveItemStatus,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct BatchApproveResultView {
    pub results: Vec<BatchApproveItemResult>,
    pub stopped_on_unknown: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct BatchDismissItemInput {
    pub memory_id: String,
    pub version_id: String,
    pub expected_state: ExpectedMemoryStateInput,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct BatchDismissInput {
    pub items: Vec<BatchDismissItemInput>,
    #[serde(default)]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum BatchDismissSkipReason {
    NotPending,
    StateChanged,
    NotProposed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum BatchDismissItemStatus {
    Dismissed {
        version_id: String,
    },
    Skipped {
        reason: BatchDismissSkipReason,
        message: String,
    },
    Failed {
        code: String,
        message: String,
    },
    OutcomeUnknown {
        error: AppError,
    },
    NotSubmitted {
        message: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct BatchDismissItemResult {
    pub memory_id: String,
    pub result: BatchDismissItemStatus,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct BatchDismissResultView {
    pub results: Vec<BatchDismissItemResult>,
    pub stopped_on_unknown: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct EditAndApproveInput {
    pub memory_id: String,
    pub expected_version: String,
    pub expected_content_hash: String,
    pub expected_state: ExpectedMemoryStateInput,
    pub category: MemoryCategoryView,
    pub stance: MemoryStanceView,
    pub title: String,
    pub body: String,
    pub reason: String,
    #[serde(default)]
    pub supersede_decision: Option<SupersedeDecisionInput>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct RememberVersionStateView {
    pub memory_id: String,
    pub version_id: String,
    pub is_head: bool,
    pub head_state: HeadStateView,
    pub is_effective: bool,
    pub effective_version_id: Option<String>,
    pub effective_basis: Option<EffectiveBasisView>,
}

impl From<RememberVersionState> for RememberVersionStateView {
    fn from(s: RememberVersionState) -> Self {
        Self {
            memory_id: s.memory_id.as_str().to_string(),
            version_id: s.version_id.as_str().to_string(),
            is_head: s.is_head,
            head_state: s.head_state.into(),
            is_effective: s.is_effective,
            effective_version_id: s.effective_version_id.map(|id| id.as_str().to_string()),
            effective_basis: s.effective_basis.map(Into::into),
        }
    }
}

/// Outcome of `edit_and_approve`. Preserves non-write `RememberOutcome` variants such as
/// `Duplicate` honestly instead of treating them as successful writes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(tag = "outcome", content = "detail", rename_all = "snake_case")]
pub enum EditAndApproveOutcomeView {
    ApprovedExisting {
        memory_id: String,
        version_id: String,
        superseded_memory_id: Option<String>,
        supersede_declined: bool,
    },
    Edited {
        state: RememberVersionStateView,
        supersede_applied: bool,
    },
    Duplicate(RememberVersionStateView),
    IdempotentReplay(RememberVersionStateView),
    IdempotencyMismatch,
    TopicConflict {
        memory_id: String,
        head_version_id: String,
    },
    VersionRequired {
        memory_id: String,
        head_version_id: String,
    },
    VersionConflict {
        memory_id: String,
        head_version_id: String,
    },
    ContentHashMismatch,
    SupersedeConfirmationRequired(SupersedeTargetView),
    SupersedeTargetChanged(SupersedeTargetView),
    SupersedeConflict(SupersedeTargetView),
    RejectedPinned,
    RejectedArchived,
    RejectedSuperseded,
    RejectedPurged,
    NotFound,
    ValidationFailed {
        message: String,
    },
    Submitted,
}

impl EditAndApproveOutcomeView {
    pub(crate) fn from_approve(memory_id: &MemoryId, outcome: ApproveOutcome) -> Self {
        match outcome {
            ApproveOutcome::Approved {
                memory_id,
                version_id,
                superseded_memory_id,
                supersede_declined,
                ..
            } => Self::ApprovedExisting {
                memory_id: memory_id.as_str().to_string(),
                version_id: version_id.as_str().to_string(),
                superseded_memory_id: superseded_memory_id.map(|id| id.as_str().to_string()),
                supersede_declined,
            },
            ApproveOutcome::SupersedeConfirmationRequired(t) => {
                Self::SupersedeConfirmationRequired(t.into())
            }
            ApproveOutcome::SupersedeTargetChanged(t) => Self::SupersedeTargetChanged(t.into()),
            ApproveOutcome::SupersedeConflict(t) => Self::SupersedeConflict(t.into()),
            ApproveOutcome::NotFound => Self::NotFound,
            ApproveOutcome::NotHead { head_version_id } => Self::VersionConflict {
                memory_id: memory_id.as_str().to_string(),
                head_version_id: head_version_id.as_str().to_string(),
            },
            ApproveOutcome::ContentHashMismatch => Self::ContentHashMismatch,
            ApproveOutcome::RejectedPinned => Self::RejectedPinned,
            ApproveOutcome::RejectedArchived => Self::RejectedArchived,
            ApproveOutcome::RejectedSuperseded => Self::RejectedSuperseded,
            ApproveOutcome::RejectedPurged => Self::RejectedPurged,
            ApproveOutcome::ValidationFailed(f) => Self::ValidationFailed {
                message: format_validation_failure_zh(&f),
            },
        }
    }

    pub(crate) fn from_remember(outcome: RememberOutcome) -> Self {
        match outcome {
            RememberOutcome::Written {
                state,
                supersede_applied,
                ..
            } => Self::Edited {
                state: state.into(),
                supersede_applied,
            },
            RememberOutcome::Duplicate(s) => Self::Duplicate(s.into()),
            RememberOutcome::IdempotentReplay(s) => Self::IdempotentReplay(s.into()),
            RememberOutcome::IdempotencyMismatch => Self::IdempotencyMismatch,
            RememberOutcome::TopicConflict {
                memory_id,
                head_version_id,
            } => Self::TopicConflict {
                memory_id: memory_id.as_str().to_string(),
                head_version_id: head_version_id.as_str().to_string(),
            },
            RememberOutcome::VersionRequired {
                memory_id,
                head_version_id,
            } => Self::VersionRequired {
                memory_id: memory_id.as_str().to_string(),
                head_version_id: head_version_id.as_str().to_string(),
            },
            RememberOutcome::VersionConflict {
                memory_id,
                head_version_id,
            } => Self::VersionConflict {
                memory_id: memory_id.as_str().to_string(),
                head_version_id: head_version_id.as_str().to_string(),
            },
            RememberOutcome::RejectedPinned => Self::RejectedPinned,
            RememberOutcome::RejectedArchived => Self::RejectedArchived,
            RememberOutcome::RejectedSuperseded => Self::RejectedSuperseded,
            RememberOutcome::RejectedPurged => Self::RejectedPurged,
            RememberOutcome::SupersedeConfirmationRequired(t) => {
                Self::SupersedeConfirmationRequired(t.into())
            }
            RememberOutcome::SupersedeTargetChanged(t) => Self::SupersedeTargetChanged(t.into()),
            RememberOutcome::SupersedeConflict(t) => Self::SupersedeConflict(t.into()),
            RememberOutcome::NotFound => Self::NotFound,
            RememberOutcome::ValidationFailed(f) => Self::ValidationFailed {
                message: format_validation_failure_zh(&f),
            },
            RememberOutcome::Submitted => Self::Submitted,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct DismissInput {
    pub memory_id: String,
    pub version_id: String,
    pub expected_state: ExpectedMemoryStateInput,
    #[serde(default)]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(tag = "outcome", content = "detail", rename_all = "snake_case")]
pub enum DismissOutcomeView {
    Dismissed {
        memory_id: String,
        version_id: String,
        superseded_memories: Vec<String>,
    },
    NotFound,
    NotHead {
        head_version_id: String,
    },
    NotProposed {
        head_state: HeadStateView,
    },
    ValidationFailed {
        message: String,
    },
}

impl From<DismissOutcome> for DismissOutcomeView {
    fn from(outcome: DismissOutcome) -> Self {
        match outcome {
            DismissOutcome::Dismissed {
                memory_id,
                version_id,
                superseded_memories,
                ..
            } => Self::Dismissed {
                memory_id: memory_id.as_str().to_string(),
                version_id: version_id.as_str().to_string(),
                superseded_memories: superseded_memories
                    .into_iter()
                    .map(|id| id.as_str().to_string())
                    .collect(),
            },
            DismissOutcome::NotFound => Self::NotFound,
            DismissOutcome::NotHead { head_version_id } => Self::NotHead {
                head_version_id: head_version_id.as_str().to_string(),
            },
            DismissOutcome::NotProposed { head_state } => Self::NotProposed {
                head_state: head_state.into(),
            },
            DismissOutcome::ValidationFailed(f) => Self::ValidationFailed {
                message: format_validation_failure_zh(&f),
            },
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct DismissSessionInput {
    pub provider: String,
    pub native_session_id: String,
    #[serde(default)]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(tag = "outcome", content = "detail", rename_all = "snake_case")]
pub enum BatchDismissOutcomeView {
    Completed {
        dismissed_count: usize,
        memory_ids: Vec<String>,
        superseded_memories: Vec<String>,
    },
    ValidationFailed {
        message: String,
    },
}

impl From<BatchDismissOutcome> for BatchDismissOutcomeView {
    fn from(outcome: BatchDismissOutcome) -> Self {
        match outcome {
            BatchDismissOutcome::Completed {
                dismissed_count,
                memory_ids,
                superseded_memories,
                ..
            } => Self::Completed {
                dismissed_count,
                memory_ids: memory_ids
                    .into_iter()
                    .map(|id| id.as_str().to_string())
                    .collect(),
                superseded_memories: superseded_memories
                    .into_iter()
                    .map(|id| id.as_str().to_string())
                    .collect(),
            },
            BatchDismissOutcome::ValidationFailed(f) => Self::ValidationFailed {
                message: format_validation_failure_zh(&f),
            },
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ArchiveInput {
    pub memory_id: String,
    #[serde(default)]
    pub expected_version: Option<String>,
    pub expected_state: ExpectedMemoryStateInput,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(tag = "outcome", content = "detail", rename_all = "snake_case")]
pub enum ArchiveOutcomeView {
    Archived {
        memory_id: String,
        superseded_memories: Vec<String>,
    },
    ProposedArchive {
        memory_id: String,
        version_id: String,
    },
    AlreadyProposed,
    RejectedPinned,
    VersionRequired {
        head_version_id: String,
    },
    VersionConflict {
        head_version_id: String,
    },
    AlreadyArchived,
    NotFound,
    ValidationFailed {
        message: String,
    },
}

impl From<ArchiveOutcome> for ArchiveOutcomeView {
    fn from(outcome: ArchiveOutcome) -> Self {
        match outcome {
            ArchiveOutcome::Archived {
                memory_id,
                superseded_memories,
                ..
            } => Self::Archived {
                memory_id: memory_id.as_str().to_string(),
                superseded_memories: superseded_memories
                    .into_iter()
                    .map(|id| id.as_str().to_string())
                    .collect(),
            },
            ArchiveOutcome::ProposedArchive {
                memory_id,
                version_id,
                ..
            } => Self::ProposedArchive {
                memory_id: memory_id.as_str().to_string(),
                version_id: version_id.as_str().to_string(),
            },
            ArchiveOutcome::AlreadyProposed => Self::AlreadyProposed,
            ArchiveOutcome::RejectedPinned => Self::RejectedPinned,
            ArchiveOutcome::VersionRequired { head_version_id } => Self::VersionRequired {
                head_version_id: head_version_id.as_str().to_string(),
            },
            ArchiveOutcome::VersionConflict { head_version_id } => Self::VersionConflict {
                head_version_id: head_version_id.as_str().to_string(),
            },
            ArchiveOutcome::AlreadyArchived => Self::AlreadyArchived,
            ArchiveOutcome::NotFound => Self::NotFound,
            ArchiveOutcome::ValidationFailed(f) => Self::ValidationFailed {
                message: format_validation_failure_zh(&f),
            },
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct MemoryIdReasonInput {
    pub memory_id: String,
    pub expected_state: ExpectedMemoryStateInput,
    #[serde(default)]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(tag = "outcome", content = "detail", rename_all = "snake_case")]
pub enum DismissArchiveOutcomeView {
    Dismissed { memory_id: String },
    NoPendingArchiveProposal,
    NotFound,
    ValidationFailed { message: String },
}

impl From<DismissArchiveOutcome> for DismissArchiveOutcomeView {
    fn from(outcome: DismissArchiveOutcome) -> Self {
        match outcome {
            DismissArchiveOutcome::Dismissed { memory_id, .. } => Self::Dismissed {
                memory_id: memory_id.as_str().to_string(),
            },
            DismissArchiveOutcome::NoPendingArchiveProposal => Self::NoPendingArchiveProposal,
            DismissArchiveOutcome::NotFound => Self::NotFound,
            DismissArchiveOutcome::ValidationFailed(f) => Self::ValidationFailed {
                message: format_validation_failure_zh(&f),
            },
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(tag = "outcome", content = "detail", rename_all = "snake_case")]
pub enum RevokeOutcomeView {
    Revoked {
        memory_id: String,
        revoked_version_id: String,
        new_head_state: HeadStateView,
        superseded_memories: Vec<String>,
    },
    NotFound,
    NoEffectiveVersion,
    ValidationFailed {
        message: String,
    },
}

impl From<RevokeOutcome> for RevokeOutcomeView {
    fn from(outcome: RevokeOutcome) -> Self {
        match outcome {
            RevokeOutcome::Revoked {
                memory_id,
                revoked_version_id,
                new_head_state,
                superseded_memories,
                ..
            } => Self::Revoked {
                memory_id: memory_id.as_str().to_string(),
                revoked_version_id: revoked_version_id.as_str().to_string(),
                new_head_state: new_head_state.into(),
                superseded_memories: superseded_memories
                    .into_iter()
                    .map(|id| id.as_str().to_string())
                    .collect(),
            },
            RevokeOutcome::NotFound => Self::NotFound,
            RevokeOutcome::NoEffectiveVersion => Self::NoEffectiveVersion,
            RevokeOutcome::ValidationFailed(f) => Self::ValidationFailed {
                message: format_validation_failure_zh(&f),
            },
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(tag = "outcome", content = "detail", rename_all = "snake_case")]
pub enum RestoreOutcomeView {
    Restored {
        memory_id: String,
    },
    TopicConflict {
        conflicting_memory_id: String,
        conflicting_head_version_id: String,
    },
    NotArchivedOrSuperseded,
    NotFound,
    ValidationFailed {
        message: String,
    },
}

impl From<RestoreOutcome> for RestoreOutcomeView {
    fn from(outcome: RestoreOutcome) -> Self {
        match outcome {
            RestoreOutcome::Restored { memory_id, .. } => Self::Restored {
                memory_id: memory_id.as_str().to_string(),
            },
            RestoreOutcome::TopicConflict {
                conflicting_memory_id,
                conflicting_head_version_id,
            } => Self::TopicConflict {
                conflicting_memory_id: conflicting_memory_id.as_str().to_string(),
                conflicting_head_version_id: conflicting_head_version_id.as_str().to_string(),
            },
            RestoreOutcome::NotArchivedOrSuperseded => Self::NotArchivedOrSuperseded,
            RestoreOutcome::NotFound => Self::NotFound,
            RestoreOutcome::ValidationFailed(f) => Self::ValidationFailed {
                message: format_validation_failure_zh(&f),
            },
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(tag = "outcome", content = "detail", rename_all = "snake_case")]
pub enum PinOutcomeView {
    Pinned { memory_id: String },
    NoEffectiveVersion,
    AlreadyPinned,
    RejectedArchived,
    RejectedSuperseded,
    NotFound,
    ValidationFailed { message: String },
}

impl From<PinOutcome> for PinOutcomeView {
    fn from(outcome: PinOutcome) -> Self {
        match outcome {
            PinOutcome::Pinned { memory_id, .. } => Self::Pinned {
                memory_id: memory_id.as_str().to_string(),
            },
            PinOutcome::NoEffectiveVersion => Self::NoEffectiveVersion,
            PinOutcome::AlreadyPinned => Self::AlreadyPinned,
            PinOutcome::RejectedArchived => Self::RejectedArchived,
            PinOutcome::RejectedSuperseded => Self::RejectedSuperseded,
            PinOutcome::NotFound => Self::NotFound,
            PinOutcome::ValidationFailed(f) => Self::ValidationFailed {
                message: format_validation_failure_zh(&f),
            },
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(tag = "outcome", content = "detail", rename_all = "snake_case")]
pub enum UnpinOutcomeView {
    Unpinned { memory_id: String },
    NotPinned,
    NotFound,
    ValidationFailed { message: String },
}

impl From<UnpinOutcome> for UnpinOutcomeView {
    fn from(outcome: UnpinOutcome) -> Self {
        match outcome {
            UnpinOutcome::Unpinned { memory_id, .. } => Self::Unpinned {
                memory_id: memory_id.as_str().to_string(),
            },
            UnpinOutcome::NotPinned => Self::NotPinned,
            UnpinOutcome::NotFound => Self::NotFound,
            UnpinOutcome::ValidationFailed(f) => Self::ValidationFailed {
                message: format_validation_failure_zh(&f),
            },
        }
    }
}

/// Content-free Chinese explanation for a [`ValidationFailure`].
pub(crate) fn format_validation_failure_zh(failure: &ValidationFailure) -> String {
    match failure {
        ValidationFailure::Domain(err) => match err {
            DomainError::InvalidValidInterval { .. } => "有效期结束时间必须晚于开始时间。".into(),
            DomainError::GlobalWithProjectId => "全局记忆不能指定所属项目。".into(),
            DomainError::ProjectMissingProjectId => "项目记忆必须指定所属项目。".into(),
            DomainError::HandoffMissingExpiry => "交接记录必须设置过期时间。".into(),
            DomainError::EmptyTitle => "标题不能为空。".into(),
            DomainError::TitleContainsControlChar => "标题不能包含控制字符。".into(),
            DomainError::ContainsNul { .. } => "输入内容不能包含空字节。".into(),
            DomainError::InvalidIdentifier { .. } => "标识符格式不合法。".into(),
            DomainError::TitleTooLong { limit, .. } => format!("标题不能超过 {limit} 个字符。"),
            DomainError::BodyTooLong { limit, .. } => format!("正文不能超过 {limit} 字节。"),
            DomainError::ReasonTooLong { limit, .. } => format!("理由不能超过 {limit} 个字符。"),
            DomainError::QuoteTooLong { limit, .. } => format!("原话不能超过 {limit} 字节。"),
            DomainError::TooManyRefs { limit, .. } => format!("引用数量不能超过 {limit} 条。"),
            DomainError::InvalidConfidence => "置信度超出有效范围。".into(),
            DomainError::EmptyTopicKey => "主题名不能为空。".into(),
        },
        ValidationFailure::ImmutableAttributeChanged => {
            "不可修改记忆的范围、项目、生命周期或主题。".into()
        }
        ValidationFailure::ProjectNotFound => "指定的项目不存在。".into(),
        ValidationFailure::OriginProjectNotFound => "来源项目不存在。".into(),
        ValidationFailure::OriginProjectMismatch => "来源项目与所属项目不一致。".into(),
        ValidationFailure::SupersedeTargetNotFound => "要取代的目标记忆不存在。".into(),
        ValidationFailure::SupersedeScopeMismatch => "要取代的目标记忆范围或项目不一致。".into(),
        ValidationFailure::SupersedeTargetAlreadySuperseded => "目标记忆已被其他记忆取代。".into(),
        ValidationFailure::SupersedeSelfReference => "记忆不能取代自身。".into(),
        ValidationFailure::UnexpectedExpectedVersion => "当前操作不需要指定版本号。".into(),
        ValidationFailure::InvalidExpiryOverflow => "过期时间超出可表示范围。".into(),
    }
}

/// Content-free Chinese reason for a non-`Approved` [`ApproveOutcome`] inside batch approval.
pub(crate) fn describe_approve_failure(outcome: &ApproveOutcome) -> (String, String) {
    match outcome {
        ApproveOutcome::Approved { .. } => ("approved".into(), "已批准。".into()),
        ApproveOutcome::SupersedeConfirmationRequired(_) => (
            "supersede_confirmation_required".into(),
            "会取代另一条记忆，请单独确认。".into(),
        ),
        ApproveOutcome::SupersedeTargetChanged(_) => (
            "supersede_target_changed".into(),
            "目标记忆已变化，请重新核对。".into(),
        ),
        ApproveOutcome::SupersedeConflict(_) => (
            "supersede_conflict".into(),
            "目标记忆已被其他记忆取代。".into(),
        ),
        ApproveOutcome::NotFound => ("not_found".into(), "记忆或版本不存在。".into()),
        ApproveOutcome::NotHead { .. } => {
            ("not_head".into(), "已有更新的版本，请重新查看。".into())
        }
        ApproveOutcome::ContentHashMismatch => (
            "content_hash_mismatch".into(),
            "内容已发生变化，请重新查看。".into(),
        ),
        ApproveOutcome::RejectedPinned => (
            "rejected_pinned".into(),
            "记忆已锁定，需先解除锁定。".into(),
        ),
        ApproveOutcome::RejectedArchived => ("rejected_archived".into(), "记忆已归档。".into()),
        ApproveOutcome::RejectedSuperseded => {
            ("rejected_superseded".into(), "记忆已被取代。".into())
        }
        ApproveOutcome::RejectedPurged => (
            "rejected_purged".into(),
            "该记忆已永久删除，无法批准。".into(),
        ),
        ApproveOutcome::ValidationFailed(f) => {
            ("validation_failed".into(), format_validation_failure_zh(f))
        }
    }
}
