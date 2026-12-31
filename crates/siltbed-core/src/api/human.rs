//! Human administrative RPC request and response types (§3.14, §11.1).

use std::str::FromStr;

use serde::{Deserialize, Serialize};

use crate::api::agent::CallerIdentity;
use crate::api::backup::{BackupOutcome, RotateBackupsReport};
use crate::api::limits::{DEFAULT_RECALL_LIMIT, MAX_SESSION_IDS_LOOKUP};
use crate::api::maintenance::PurgeCleanupReport;
use crate::api::memory::{
    EvidenceSummary, ExpectedMemoryState, PendingArchiveProposal, PendingReviewFilter,
    PendingReviewItem, SupersedeDecision, SupersedeTargetSnapshot,
};
use crate::api::purge::{PurgeOutcome, PurgePlanOutcome, PurgeTarget};
use crate::api::read::{ProjectSummary, StoreStatus};
use crate::api::rpc::{BootstrapProjectSelector, OpenTarget};
use crate::api::search::RecallRequest;
use crate::api::serde_ext;
use crate::ids::{EventId, MemoryId, ProjectId, SessionId, VersionId};
use crate::model::{
    AgentAccessMode, AuthorKind, Category, EffectiveBasis, HeadState, Lifecycle, ParseEnumError,
    Scope, SourceProvider, Stance, TranscriptRole,
};
pub use crate::own_words::{AddedKind, OwnWords, OwnWordsPart};
use crate::recall::{ExcludeSession, RecallLayer, RecallProjectFilter};
use crate::reflect::{
    REFLECT_DAILY_SESSION_LIMIT, REFLECT_PENDING_PROPOSAL_LIMIT, ReflectConsent,
    ReflectConsentSource, ReflectEngineKind,
};

const fn default_human_recall_layer() -> RecallLayer {
    RecallLayer::All
}

const fn default_human_recall_projects() -> RecallProjectFilter {
    RecallProjectFilter::All
}

const fn default_human_recall_limit() -> usize {
    DEFAULT_RECALL_LIMIT
}

/// Request payload for `POST /v1/human/review`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HumanReviewRequest {
    #[serde(default)]
    pub filter: PendingReviewFilter,
    /// When true, return only pending items produced by background reflection (§11.2, §11.4).
    /// Carried on this `deny_unknown_fields` request so older daemons reject it explicitly
    /// instead of silently returning unfiltered items.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub background_only: bool,
    /// Only this memory, if it is pending.
    #[serde(default)]
    pub memory_id: Option<MemoryId>,
    #[serde(default)]
    pub limit: Option<usize>,
    /// `next_cursor` of the previous page.
    #[serde(default)]
    pub cursor: Option<ReviewCursor>,
}

/// The last item of a page. The next page starts after it, even if it was handled meanwhile.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReviewCursor {
    pub head_recorded_at: i64,
    pub memory_id: MemoryId,
}

/// Response payload for `POST /v1/human/review`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HumanReviewResponse {
    /// Newest first. A page may be shorter than `limit`: large items end it early.
    pub items: Vec<PendingReviewItem>,
    /// How many are pending on all pages together.
    pub total: usize,
    /// `None` on the last page.
    #[serde(default)]
    pub next_cursor: Option<ReviewCursor>,
}

/// Request payload for `POST /v1/human/approve`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HumanApproveRequest {
    pub memory_id: MemoryId,
    pub version_id: VersionId,
    #[serde(with = "serde_ext::hex32")]
    pub content_hash: [u8; 32],
    #[serde(default)]
    pub supersede_decision: Option<SupersedeDecision>,
    #[serde(default)]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_state: Option<ExpectedMemoryState>,
}

/// Request payload for `POST /v1/human/dismiss`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HumanDismissRequest {
    pub memory_id: MemoryId,
    pub version_id: VersionId,
    #[serde(default)]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_state: Option<ExpectedMemoryState>,
}

/// Request payload for `POST /v1/human/dismiss_session`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HumanDismissSessionRequest {
    pub provider: String,
    pub native_session_id: String,
    #[serde(default)]
    pub reason: Option<String>,
}

/// Request payload for `POST /v1/human/revoke`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HumanRevokeRequest {
    pub memory_id: MemoryId,
    #[serde(default)]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_state: Option<ExpectedMemoryState>,
}

/// Request payload for `POST /v1/human/archive`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HumanArchiveRequest {
    pub memory_id: MemoryId,
    #[serde(default)]
    pub expected_version: Option<VersionId>,
    pub reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_state: Option<ExpectedMemoryState>,
}

/// Request payload for `POST /v1/human/restore`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HumanRestoreRequest {
    pub memory_id: MemoryId,
    #[serde(default)]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_state: Option<ExpectedMemoryState>,
}

/// Request payload for `POST /v1/human/pin`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HumanPinRequest {
    pub memory_id: MemoryId,
    #[serde(default)]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_state: Option<ExpectedMemoryState>,
}

/// Request payload for `POST /v1/human/unpin`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HumanUnpinRequest {
    pub memory_id: MemoryId,
    #[serde(default)]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_state: Option<ExpectedMemoryState>,
}

/// Request payload for `POST /v1/human/dismiss_archive`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HumanDismissArchiveRequest {
    pub memory_id: MemoryId,
    #[serde(default)]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_state: Option<ExpectedMemoryState>,
}

/// Request payload for `POST /v1/human/recall` (§3.14, §4.7).
///
/// Wire-compatible with [`RecallRequest`] (all fields match and `caller` is optional) while
/// carrying the CLI's real workspace identity for remote embedding egress checks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HumanRecallRequest {
    #[serde(default)]
    pub queries: Vec<String>,
    #[serde(default = "default_human_recall_layer")]
    pub layer: RecallLayer,
    #[serde(default = "default_human_recall_projects")]
    pub projects: RecallProjectFilter,
    #[serde(default)]
    pub after: Option<i64>,
    #[serde(default)]
    pub before: Option<i64>,
    #[serde(default)]
    pub as_of: Option<i64>,
    #[serde(default)]
    pub include_human_only_states: bool,
    #[serde(default)]
    pub exclude_session: Option<ExcludeSession>,
    #[serde(default = "default_human_recall_limit")]
    pub limit: usize,
    #[serde(default)]
    pub cursor: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caller: Option<CallerIdentity>,
}

impl Default for HumanRecallRequest {
    fn default() -> Self {
        Self::from_recall(RecallRequest::default(), None)
    }
}

impl HumanRecallRequest {
    pub fn from_recall(req: RecallRequest, caller: Option<CallerIdentity>) -> Self {
        Self {
            queries: req.queries,
            layer: req.layer,
            projects: req.projects,
            after: req.after,
            before: req.before,
            as_of: req.as_of,
            include_human_only_states: req.include_human_only_states,
            exclude_session: req.exclude_session,
            limit: req.limit,
            cursor: req.cursor,
            caller,
        }
    }

    pub fn into_recall_and_caller(self) -> (RecallRequest, Option<CallerIdentity>) {
        (
            RecallRequest {
                queries: self.queries,
                layer: self.layer,
                projects: self.projects,
                after: self.after,
                before: self.before,
                as_of: self.as_of,
                include_human_only_states: self.include_human_only_states,
                exclude_session: self.exclude_session,
                limit: self.limit,
                cursor: self.cursor,
            },
            self.caller,
        )
    }
}

/// Request payload for `POST /v1/human/open`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HumanOpenRequest {
    pub target: OpenTarget,
    #[serde(default)]
    pub include_human_only_states: bool,
}

/// Request payload for `POST /v1/human/bootstrap`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HumanBootstrapRequest {
    #[serde(default)]
    pub project_id: Option<ProjectId>,
    #[serde(default)]
    pub token_budget: Option<usize>,
}

/// Request payload for `POST /v1/human/page` (§9.3).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HumanPageRequest {
    #[serde(default)]
    pub project: BootstrapProjectSelector,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub git_remote: Option<String>,
    #[serde(default)]
    pub git_common_dir: Option<String>,
}

/// Request payload for `POST /v1/human/purge_plan`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HumanPurgePlanRequest {
    pub target: PurgeTarget,
}

/// Response payload for `POST /v1/human/purge_plan`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HumanPurgePlanResponse {
    pub outcome: PurgePlanOutcome,
    /// Number of surviving events sharing deleted text, or `None` if uncounted (> 200 target events, §3.6).
    pub events_sharing_text: Option<usize>,
    /// Whether `plan_token` binds project names and aliases (§19.3).
    /// Older daemons omit this field (`false` via `serde(default)`).
    #[serde(default)]
    pub token_binds_project_names: bool,
}

/// Request payload for `POST /v1/human/purge`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HumanPurgeRequest {
    pub target: PurgeTarget,
    pub plan_token: String,
}

/// Response payload for `POST /v1/human/purge`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HumanPurgeResponse {
    pub outcome: PurgeOutcome,
    /// Cleanup finalization report when `purge` ran and the index was open (§3.13).
    pub cleanup: Option<PurgeCleanupReport>,
}

/// Error status recorded in memory for one failing collector source (§3.13).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceErrorBrief {
    pub provider: String,
    pub error_code: String,
    pub backoff_until_ms: Option<i64>,
}

/// Summary of external memory-file imports observed during collection (§2.3).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryImportSummary {
    pub files: usize,
    pub imported: usize,
    pub updated: usize,
    pub project_unknown: usize,
    pub too_large: usize,
    pub invalid_format: usize,
    pub blocked: usize,
    pub unreadable: usize,
    pub rejected: usize,
}

/// Persisted global access policy (`store.db` table `access_policy`, §3.5).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccessPolicy {
    pub agent_mode: AgentAccessMode,
    pub require_terminal: bool,
    pub updated_at: i64,
}

impl AccessPolicy {
    /// Default policy for freshly initialized or upgraded pre-v3 stores (§3.5).
    pub const fn default_full() -> Self {
        Self {
            agent_mode: AgentAccessMode::Full,
            require_terminal: false,
            updated_at: 0,
        }
    }

    /// Fail-closed policy used when stored policy cannot be read (§3.2, §3.5).
    pub const fn fail_closed() -> Self {
        Self {
            agent_mode: AgentAccessMode::HumanOnly,
            require_terminal: false,
            updated_at: 0,
        }
    }

    /// Strictest policy used during backup restore whenever the existing store's policy cannot be
    /// read (`human_only` and `require_terminal = true`), so restoring an older backup never
    /// relaxes either safeguard (§3.5).
    pub const fn strictest_unknown() -> Self {
        Self {
            agent_mode: AgentAccessMode::HumanOnly,
            require_terminal: true,
            updated_at: 0,
        }
    }

    /// Combine two policies during backup restore: take the stricter `agent_mode` and enable
    /// `require_terminal` if either side had it enabled (§3.5).
    #[must_use]
    pub const fn strictest_merge(self, other: Self, updated_at: i64) -> Self {
        Self {
            agent_mode: self.agent_mode.strictest(other.agent_mode),
            require_terminal: self.require_terminal || other.require_terminal,
            updated_at,
        }
    }
}

/// Request payload for `POST /v1/human/access_set` (§3.5).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HumanAccessSetRequest {
    #[serde(default)]
    pub agent_mode: Option<AgentAccessMode>,
    #[serde(default)]
    pub require_terminal: Option<bool>,
}

/// High-level state of the optional background embedding worker (§4.5, §4.7).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum EmbeddingState {
    Off,
    ConfigInvalid {
        reason: String,
    },
    AwaitingConsent,
    Idle,
    Computing,
    Waiting,
    Paused {
        reason: String,
        #[serde(default)]
        retry_at_ms: Option<i64>,
    },
}

/// Query-time semantic search state reported inside [`EmbeddingStatus`] (§4.6).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum EmbeddingQueryState {
    Ready,
    Uncalibrated,
    Paused {
        reason: String,
        #[serde(default)]
        retry_at_ms: Option<i64>,
    },
}

/// Remote provider status details reported inside [`EmbeddingStatus`] only when an online
/// embedding provider is active (§4.7). Omitted for built-in local models and when disabled.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EmbeddingRemoteStatus {
    pub host: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spec_id: Option<String>,
    pub consented: bool,
    pub allowed_projects: usize,
    pub include_events: bool,
    pub withheld_unapproved: usize,
    pub withheld_secret: usize,
    pub requests_sent: u64,
    pub chars_sent: u64,
}

/// Snapshot of the daemon's optional embedding subsystem (`POST /v1/human/embedding`, §4.5–§4.7).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EmbeddingStatus {
    pub state: EmbeddingState,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub dimensions: Option<usize>,
    #[serde(default)]
    pub vectors_stored: usize,
    #[serde(default)]
    pub entities_stored: usize,
    #[serde(default)]
    pub pending_memories: usize,
    #[serde(default)]
    pub pending_events: usize,
    #[serde(default)]
    pub skipped_entities: usize,
    #[serde(default)]
    pub file_bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub query_state: Option<EmbeddingQueryState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote: Option<EmbeddingRemoteStatus>,
    /// Set only by `POST /v1/human/embedding_reload`: `Some(true)` when the worker confirmed the
    /// reloaded configuration was applied within the wait cap, `Some(false)` on timeout, and
    /// `None` on ordinary status reads or responses from older daemons (§11.2).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reload_applied: Option<bool>,
}

impl EmbeddingStatus {
    /// Disabled embedding status (default when unconfigured or turned off).
    pub const fn off() -> Self {
        Self {
            state: EmbeddingState::Off,
            model: None,
            dimensions: None,
            vectors_stored: 0,
            entities_stored: 0,
            pending_memories: 0,
            pending_events: 0,
            skipped_entities: 0,
            file_bytes: 0,
            query_state: None,
            remote: None,
            reload_applied: None,
        }
    }

    /// Invalid configuration status carrying a fixed machine-readable reason code.
    pub fn config_invalid(reason: impl Into<String>) -> Self {
        Self {
            state: EmbeddingState::ConfigInvalid {
                reason: reason.into(),
            },
            model: None,
            dimensions: None,
            vectors_stored: 0,
            entities_stored: 0,
            pending_memories: 0,
            pending_events: 0,
            skipped_entities: 0,
            file_bytes: 0,
            query_state: None,
            remote: None,
            reload_applied: None,
        }
    }
}

/// Active remote embedding egress consent persisted in `store.db` (§4.7).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EmbeddingConsent {
    pub spec_id: String,
    pub endpoint: String,
    pub model: String,
    pub include_events: bool,
    pub revision: i64,
    pub granted_at: i64,
    pub allowed_projects: Vec<ProjectId>,
}

/// Full consent row state, including monotonic `revision` even when no consent is active (§4.7).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EmbeddingConsentState {
    pub active: Option<EmbeddingConsent>,
    pub revision: i64,
}

/// Count of eligible and withheld entities under a consent scope (§4.7).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EgressScopeStats {
    pub memories: usize,
    pub memory_chars: usize,
    pub events: usize,
    pub event_chars: usize,
    pub withheld_unapproved: usize,
    pub withheld_secret: usize,
}

/// Request payload for `POST /v1/human/embedding_consent` (§4.7).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HumanEmbeddingConsentRequest {
    #[serde(default)]
    pub project_ids: Option<Vec<ProjectId>>,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub git_remote: Option<String>,
    #[serde(default)]
    pub git_common_dir: Option<String>,
    #[serde(default)]
    pub include_events: bool,
}

/// Response payload for `POST /v1/human/embedding_consent` (§4.7).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HumanEmbeddingConsentResponse {
    pub consent: Option<EmbeddingConsent>,
    pub revision: i64,
    #[serde(default)]
    pub resolved_projects: Vec<ProjectSummary>,
    #[serde(default)]
    pub stats: EgressScopeStats,
}

/// Request payload for `POST /v1/human/embedding_consent_set` (§4.7).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HumanEmbeddingConsentSetRequest {
    pub spec_id: String,
    pub endpoint: String,
    pub model: String,
    pub project_ids: Vec<ProjectId>,
    #[serde(default)]
    pub include_events: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_revision: Option<i64>,
}

/// Why a project cannot be selected for remote embedding egress (§17.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EmbeddingProjectBlockReason {
    NoEgress,
    Unsorted,
}

/// One eligible source project that has been merged into a canonical project (§17.3).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergedEmbeddingProject {
    pub project_id: ProjectId,
    pub name: String,
}

/// One canonical project entry returned by `POST /v1/human/embedding_projects` (§17.3).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EmbeddingProjectItem {
    pub project_id: ProjectId,
    pub name: String,
    pub merged: Vec<MergedEmbeddingProject>,
    pub memories: usize,
    pub events: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocked: Option<EmbeddingProjectBlockReason>,
}

/// Response payload for `POST /v1/human/embedding_projects` (§17.3).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HumanEmbeddingProjectsResponse {
    pub projects: Vec<EmbeddingProjectItem>,
}

/// Response payload for `POST /v1/human/status`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonStatus {
    pub version: String,
    pub rpc_version: u32,
    pub pid: u32,
    pub store: StoreStatus,
    pub index_ready: bool,
    pub index_applied_seq: Option<i64>,
    pub index_lag: Option<i64>,
    pub writes_halted_reason: Option<String>,
    pub source_errors: Vec<SourceErrorBrief>,
    pub projects: Vec<ProjectSummary>,
    #[serde(default)]
    pub memory_imports: MemoryImportSummary,
    #[serde(default)]
    pub access_policy: Option<AccessPolicy>,
    #[serde(default)]
    pub embedding: Option<EmbeddingStatus>,
}

/// Request payload for `POST /v1/human/backup`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HumanBackupRequest {
    #[serde(default)]
    pub rotate_keep: Option<usize>,
}

/// Response payload for `POST /v1/human/backup`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HumanBackupResponse {
    pub outcome: BackupOutcome,
    pub rotated: Option<RotateBackupsReport>,
}

/// Response payload for `POST /v1/human/scan`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScanReport {
    pub sources_scanned: usize,
    pub batches_ingested: usize,
    pub attributions_updated: usize,
    pub verifications_run: usize,
    pub source_errors: Vec<SourceErrorBrief>,
    #[serde(default)]
    pub memory_imports: MemoryImportSummary,
}

/// Maximum number of backup summaries returned by `POST /v1/human/maintenance` (§19.1).
pub const MAX_MAINTENANCE_BACKUPS: usize = 50;

/// Single backup summary returned by `POST /v1/human/maintenance` (no paths, §19.1).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MaintenanceBackupItem {
    pub file_name: String,
    pub timestamp_ms: i64,
    pub size_bytes: u64,
}

/// Response payload for `POST /v1/human/maintenance` (§19.1).
///
/// When reading a directory fails, the corresponding list/total stays `None` (never empty `[]` or
/// `0`) and the fixed `*_error` code is set instead, so callers never mistake unreadable state for
/// "no backups" or "no quarantine entries".
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HumanMaintenanceResponse {
    /// Newest first, capped at [`MAX_MAINTENANCE_BACKUPS`]; `None` when `backups_error` is set.
    #[serde(default)]
    pub backups: Option<Vec<MaintenanceBackupItem>>,
    /// Total number of verified backup files; `None` when `backups_error` is set.
    #[serde(default)]
    pub backups_total: Option<usize>,
    /// Fixed error code when `<root>/backups/` could not be read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backups_error: Option<String>,
    /// Entry names inside `<root>/quarantine/` (no paths); `None` when `quarantine_error` is set.
    #[serde(default)]
    pub quarantine: Option<Vec<String>>,
    /// Fixed error code when `<root>/quarantine/` could not be read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quarantine_error: Option<String>,
    /// Timestamp (Unix ms) when an unfinished purge cleanup began, if any.
    #[serde(default)]
    pub cleanup_pending_since: Option<i64>,
}

/// Persisted setting for one conversation source (`store.db` table `source_settings`, §8.2).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceSetting {
    pub provider: String,
    pub enabled: bool,
    #[serde(default)]
    pub root_dir: Option<String>,
    #[serde(default)]
    pub updated_at: i64,
}

impl SourceSetting {
    /// Default setting for a source with no row in `source_settings` (§8.2).
    pub fn default_for(provider: impl Into<String>) -> Self {
        Self {
            provider: provider.into(),
            enabled: true,
            root_dir: None,
            updated_at: 0,
        }
    }

    /// Disabled default setting used when current settings cannot be read during backup restore (§8.2).
    pub fn disabled_default_for(provider: impl Into<String>) -> Self {
        Self {
            provider: provider.into(),
            enabled: false,
            root_dir: None,
            updated_at: 0,
        }
    }
}

/// Live status and statistics for one registered conversation source (`POST /v1/human/sources`, §8.5).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceStatusItem {
    pub provider: String,
    pub display_name: String,
    pub enabled: bool,
    #[serde(default)]
    pub root_dir: Option<String>,
    pub is_default_dir: bool,
    pub dir_exists: bool,
    pub sessions: usize,
    pub events: usize,
    #[serde(default)]
    pub last_ok_at: Option<i64>,
    pub error_count: usize,
    #[serde(default)]
    pub updated_at: i64,
}

/// Response payload for `POST /v1/human/sources` (§8.5).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HumanSourcesResponse {
    pub sources: Vec<SourceStatusItem>,
}

/// Operation performed by `POST /v1/human/source_set` (§8.5).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SourceSetAction {
    Enable,
    Disable,
    SetDir,
    ResetDir,
}

/// Request payload for `POST /v1/human/source_set` (§8.5).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HumanSourceSetRequest {
    pub provider: String,
    pub action: SourceSetAction,
    #[serde(default)]
    pub root_dir: Option<String>,
}

/// Memory state bucket for `POST /v1/human/memories` (§11.1).
///
/// Classification priority: `archived` first, then `superseded`, then active/proposed/dismissed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryListState {
    Effective,
    Proposed,
    Dismissed,
    Archived,
    Superseded,
}

impl MemoryListState {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Effective => "effective",
            Self::Proposed => "proposed",
            Self::Dismissed => "dismissed",
            Self::Archived => "archived",
            Self::Superseded => "superseded",
        }
    }
}

/// Project scope filter for `POST /v1/human/memories` (§11.1).
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(
    tag = "outcome",
    content = "detail",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum MemoryProjectFilter {
    #[default]
    All,
    Global,
    Id(ProjectId),
}

/// Keyset pagination cursor for `POST /v1/human/memories` (§11.1).
///
/// Matches ordering `(recorded_at DESC, memory_id ASC)` on the listed version.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemoryListCursor {
    pub recorded_at: i64,
    pub memory_id: MemoryId,
}

/// Request payload for `POST /v1/human/memories` (§11.1).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HumanMemoriesRequest {
    pub state: MemoryListState,
    #[serde(default)]
    pub project: MemoryProjectFilter,
    #[serde(default)]
    pub limit: Option<usize>,
    #[serde(default)]
    pub cursor: Option<MemoryListCursor>,
}

/// Single summary row returned by `POST /v1/human/memories` (§11.1).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[allow(clippy::struct_excessive_bools)]
pub struct MemoryListItem {
    pub memory_id: MemoryId,
    pub version_id: VersionId,
    pub scope: Scope,
    pub project_id: Option<ProjectId>,
    pub lifecycle: Lifecycle,
    pub topic_key: Option<String>,
    pub category: Category,
    pub stance: Stance,
    pub title: String,
    pub body_excerpt: String,
    pub body_chars: usize,
    pub head_state: HeadState,
    pub effective_basis: Option<EffectiveBasis>,
    pub has_pending_update: bool,
    pub pinned: bool,
    pub archived_at: Option<i64>,
    pub superseded_by: Option<MemoryId>,
    pub valid_from: Option<i64>,
    pub valid_to: Option<i64>,
    pub expires_at: Option<i64>,
    pub active_now: bool,
    pub recorded_at: i64,
    pub approved_at: Option<i64>,
    pub provider: Option<String>,
    /// True when the listed version was produced by background reflection (`docs/REFLECT_PLAN.md` §10.6).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub background: bool,
}

/// Response payload for `POST /v1/human/memories` (§11.1).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HumanMemoriesResponse {
    pub items: Vec<MemoryListItem>,
    pub total: usize,
    #[serde(default)]
    pub next_cursor: Option<MemoryListCursor>,
}

/// Request payload for `POST /v1/human/memory_history` (§11.1).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HumanMemoryHistoryRequest {
    pub memory_id: MemoryId,
    /// Optional specific version whose preceding session anchor should be resolved (§12.4).
    /// Defaults to `head_version_id` when omitted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version_id: Option<VersionId>,
}

/// Audit action recorded in `memory_reviews` (§11.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryReviewAction {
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

impl MemoryReviewAction {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Approve => "approve",
            Self::Dismiss => "dismiss",
            Self::AutoVerify => "auto_verify",
            Self::Revoke => "revoke",
            Self::Pin => "pin",
            Self::Unpin => "unpin",
            Self::Archive => "archive",
            Self::ProposeArchive => "propose_archive",
            Self::DismissArchive => "dismiss_archive",
            Self::ApplySupersede => "apply_supersede",
            Self::DeclineSupersede => "decline_supersede",
            Self::Restore => "restore",
        }
    }
}

impl FromStr for MemoryReviewAction {
    type Err = ParseEnumError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "approve" => Ok(Self::Approve),
            "dismiss" => Ok(Self::Dismiss),
            "auto_verify" => Ok(Self::AutoVerify),
            "revoke" => Ok(Self::Revoke),
            "pin" => Ok(Self::Pin),
            "unpin" => Ok(Self::Unpin),
            "archive" => Ok(Self::Archive),
            "propose_archive" => Ok(Self::ProposeArchive),
            "dismiss_archive" => Ok(Self::DismissArchive),
            "apply_supersede" => Ok(Self::ApplySupersede),
            "decline_supersede" => Ok(Self::DeclineSupersede),
            "restore" => Ok(Self::Restore),
            _ => Err(ParseEnumError {
                kind: "memory_review_action",
            }),
        }
    }
}

/// Actor recorded in `memory_reviews` (§11.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryReviewActor {
    Human,
    Agent,
    Daemon,
}

impl MemoryReviewActor {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Human => "human",
            Self::Agent => "agent",
            Self::Daemon => "daemon",
        }
    }
}

impl FromStr for MemoryReviewActor {
    type Err = ParseEnumError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "human" => Ok(Self::Human),
            "agent" => Ok(Self::Agent),
            "daemon" => Ok(Self::Daemon),
            _ => Err(ParseEnumError {
                kind: "memory_review_actor",
            }),
        }
    }
}

/// Per-version provenance entry returned by `POST /v1/human/memory_history` (§11.1).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryVersionProvenance {
    pub version_id: VersionId,
    pub author_kind: AuthorKind,
    pub provider: Option<String>,
    pub native_session_id: Option<String>,
    pub session_id: Option<SessionId>,
    pub recorded_at: i64,
    /// True when this version was produced by background reflection (`docs/REFLECT_PLAN.md` §11.4).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub background: bool,
}

/// Single audit record from `memory_reviews` returned by `POST /v1/human/memory_history` (§11.1).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryReviewActionItem {
    pub action: MemoryReviewAction,
    pub actor: MemoryReviewActor,
    pub version_id: VersionId,
    pub reason: Option<String>,
    pub recorded_at: i64,
}

/// Anchor message in the head version's session right before the head version was recorded (§11.1).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryHistoryAnchor {
    pub session_id: SessionId,
    pub event_id: EventId,
}

/// Full history payload returned when `POST /v1/human/memory_history` finds the memory (§11.1, §11.4).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryHistory {
    pub memory_id: MemoryId,
    pub head_version_id: VersionId,
    pub versions: Vec<MemoryVersionProvenance>,
    pub versions_total: usize,
    pub actions: Vec<MemoryReviewActionItem>,
    pub actions_total: usize,
    pub anchor: Option<MemoryHistoryAnchor>,
    /// Version for which `anchor` was computed (optional for compatibility with older daemons).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anchor_version_id: Option<VersionId>,
    /// Current open archive proposal, if any (needed to build `ExpectedMemoryState`, §11.4).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_archive_proposal: Option<PendingArchiveProposal>,
    /// Current undecided supersede target on a `proposed` head, if any (§11.4).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_supersede: Option<SupersedeTargetSnapshot>,
}

/// Response payload for `POST /v1/human/memory_history` (§11.1).
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", content = "detail", rename_all = "snake_case")]
pub enum MemoryHistoryOutcome {
    Found(MemoryHistory),
    NotFound,
}

/// Request payload for `POST /v1/human/edit` (§11.1, §11.4).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HumanEditRequest {
    pub memory_id: MemoryId,
    pub expected_version: VersionId,
    pub category: Category,
    pub stance: Stance,
    pub title: String,
    pub body: String,
    pub reason: String,
    #[serde(default)]
    pub supersede_decision: Option<SupersedeDecision>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_state: Option<ExpectedMemoryState>,
}

// ---------------------------------------------------------------------------
// Phase 3 D2: sessions, session_events, session_memories (§13)
// ---------------------------------------------------------------------------

/// Provenance of a session's display title returned by `POST /v1/human/sessions` (§13.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionTitleSource {
    Native,
    FirstHuman,
    None,
}

impl SessionTitleSource {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Native => "native",
            Self::FirstHuman => "first_human",
            Self::None => "none",
        }
    }
}

/// Hierarchy filter for `POST /v1/human/sessions` (§13.2).
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(
    tag = "outcome",
    content = "detail",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum SessionParentFilter {
    #[default]
    TopLevel,
    ChildrenOf {
        session_id: SessionId,
    },
}

/// Keyset pagination cursor for `POST /v1/human/sessions` (§13.2).
///
/// Matches ordering `(COALESCE(last_event_at, started_at, 0) DESC, session_id ASC)`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionListCursor {
    pub sort_time: i64,
    pub session_id: SessionId,
}

/// Request payload for `POST /v1/human/sessions` (§13.2).
///
/// Either filter/paginate with `project`/`provider`/`after`/`before`/`parent`/`limit`/`cursor`,
/// OR supply `session_ids` alone (1–100 IDs, mutually exclusive with all other fields).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HumanSessionsRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<MemoryProjectFilter>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<SessionParentFilter>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<SessionListCursor>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_ids: Option<Vec<SessionId>>,
}

impl HumanSessionsRequest {
    /// Validate mutual exclusivity and length bounds for `session_ids` (§13.2).
    pub fn validate(&self) -> Result<(), &'static str> {
        if let Some(ref ids) = self.session_ids {
            if ids.is_empty() || ids.len() > MAX_SESSION_IDS_LOOKUP {
                return Err("session_ids must contain between 1 and 100 session IDs");
            }
            if self.project.is_some()
                || self.provider.is_some()
                || self.after.is_some()
                || self.before.is_some()
                || self.parent.is_some()
                || self.limit.is_some()
                || self.cursor.is_some()
            {
                return Err(
                    "session_ids cannot be combined with other filter or pagination fields",
                );
            }
        }
        Ok(())
    }

    pub fn effective_project(&self) -> &MemoryProjectFilter {
        static ALL: MemoryProjectFilter = MemoryProjectFilter::All;
        self.project.as_ref().unwrap_or(&ALL)
    }

    pub fn effective_parent(&self) -> &SessionParentFilter {
        static TOP: SessionParentFilter = SessionParentFilter::TopLevel;
        self.parent.as_ref().unwrap_or(&TOP)
    }
}

/// Single session summary row returned by `POST /v1/human/sessions` (§13.2).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionListItem {
    pub session_id: SessionId,
    pub provider: String,
    pub native_session_id: String,
    pub title: Option<String>,
    pub title_source: SessionTitleSource,
    pub project_id: Option<ProjectId>,
    pub started_at: Option<i64>,
    pub last_event_at: Option<i64>,
    pub event_count: usize,
    pub human_count: usize,
    pub child_count: usize,
    pub parent_session_id: Option<SessionId>,
    pub memory_count: usize,
    pub pending_count: usize,
    pub text_purged: bool,
}

/// Response payload for `POST /v1/human/sessions` (§13.2).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HumanSessionsResponse {
    pub items: Vec<SessionListItem>,
    pub total: usize,
    #[serde(default)]
    pub next_cursor: Option<SessionListCursor>,
}

/// Unique keyset position of a message inside a session (`ordinal` + `event_id`, §13.2).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionEventCursor {
    pub ordinal: i64,
    pub event_id: EventId,
}

/// Window anchor / pagination direction for `POST /v1/human/session_events` (§13.2).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "outcome",
    content = "detail",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum SessionEventsPosition {
    #[default]
    Start,
    End,
    Around {
        event_id: EventId,
    },
    After {
        cursor: SessionEventCursor,
    },
    Before {
        cursor: SessionEventCursor,
    },
}

/// Request payload for `POST /v1/human/session_events` (§13.2).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HumanSessionEventsRequest {
    pub session_id: SessionId,
    #[serde(default)]
    pub position: SessionEventsPosition,
    #[serde(default)]
    pub only_human: bool,
    #[serde(default)]
    pub limit: Option<usize>,
}

/// Single transcript message returned by `POST /v1/human/session_events` (§13.2, §15.1).
///
/// Matches [`crate::api::read::EventText`] (truncated to at most 4,000 Unicode chars) plus
/// `inherited` and optional `own_words` (omitted when absent; defaults to `None` when talking
/// to an older daemon).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionEventItem {
    pub event_id: EventId,
    pub ordinal: i64,
    pub role: TranscriptRole,
    pub author_kind: AuthorKind,
    pub occurred_at: Option<i64>,
    pub text: String,
    pub text_from: usize,
    pub total_chars: usize,
    pub inherited: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub own_words: Option<OwnWords>,
}

/// Successful page payload for `POST /v1/human/session_events` (§13.2).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionEventsPage {
    /// Always in chronological conversation order `(ordinal ASC, event_id ASC)`.
    pub items: Vec<SessionEventItem>,
    pub total: usize,
    pub human_total: usize,
    pub has_before: bool,
    pub has_after: bool,
}

/// Response payload for `POST /v1/human/session_events` (§13.2).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", content = "detail", rename_all = "snake_case")]
pub enum SessionEventsOutcome {
    Found(SessionEventsPage),
    SessionNotFound,
    EventNotInSession,
}

/// Request payload for `POST /v1/human/session_memories` (§13.2).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HumanSessionMemoriesRequest {
    pub session_id: SessionId,
    #[serde(default)]
    pub limit: Option<usize>,
    #[serde(default)]
    pub cursor: Option<MemoryListCursor>,
}

/// Currently effective version body attached when `shown_version` updates an existing effective
/// memory (§13.2).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionMemoryEffectiveBody {
    pub version_id: VersionId,
    pub body: String,
}

/// Evidence row augmented with whether its bound event belongs to the queried session (§13.2).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionMemoryEvidence {
    pub evidence: EvidenceSummary,
    pub in_session: bool,
    pub ordinal: Option<i64>,
}

/// Time-based visual placement anchor in the session when no matched in-session evidence exists
/// (§13.2). Strictly a timeline position — NEVER denotes quote provenance.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionMemoryPlacement {
    pub event_id: EventId,
    pub ordinal: i64,
}

/// Single memory card associated with a session returned by `POST /v1/human/session_memories` (§13.2).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionMemoryItem {
    pub memory: MemoryListItem,
    pub body: String,
    pub is_head: bool,
    pub is_effective: bool,
    pub head_state: HeadState,
    pub submitted_here: bool,
    pub submitted_provider: Option<String>,
    pub submitted_native_session_id: Option<String>,
    pub effective_body: Option<SessionMemoryEffectiveBody>,
    pub evidence: Vec<SessionMemoryEvidence>,
    pub placement: Option<SessionMemoryPlacement>,
    pub pending: Option<PendingReviewItem>,
}

/// Successful page payload for `POST /v1/human/session_memories` (§13.2).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionMemoriesPage {
    /// Ordered oldest-to-newest by `shown_version.recorded_at ASC`, then `memory_id ASC`.
    pub items: Vec<SessionMemoryItem>,
    pub total: usize,
    pub pending_total: usize,
    #[serde(default)]
    pub next_cursor: Option<MemoryListCursor>,
}

/// Response payload for `POST /v1/human/session_memories` (§13.2).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", content = "detail", rename_all = "snake_case")]
pub enum SessionMemoriesOutcome {
    Found(SessionMemoriesPage),
    SessionNotFound,
}

/// High-level state of the background reflection worker (`docs/REFLECT_PLAN.md` §10.5).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ReflectWorkerState {
    Off,
    ConfigInvalid {
        reason: String,
    },
    AwaitingConsent,
    ConsentMismatch,
    HumanOnly,
    PausedPendingLimit,
    PausedDailyLimit {
        #[serde(default)]
        retry_at_ms: Option<i64>,
    },
    Paused {
        reason: String,
        #[serde(default)]
        retry_at_ms: Option<i64>,
    },
    Running,
    Idle,
}

/// Per-source engine status inside [`ReflectStatus`] (zero titles, bodies, prompts, or stderr).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReflectSourceStatus {
    pub provider: SourceProvider,
    pub engine_name: String,
    pub engine_id: String,
    pub engine_kind: ReflectEngineKind,
    pub destination: String,
    pub model: String,
    /// True if routing this source through its configured engine exposes conversations to an
    /// additional party beyond the original provider (§2).
    #[serde(default)]
    pub additional_party: bool,
    /// True iff active consent covers this source with the exact current `engine_id`.
    pub consented: bool,
    /// True iff active consent mentions this source but with a different `engine_id`.
    #[serde(default)]
    pub consent_mismatch: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pause_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_at_ms: Option<i64>,
}

/// Snapshot of background reflection state and counts (`POST /v1/human/reflect`, §10.5).
///
/// Strictly free of conversation titles, bodies, prompts, quotes, and stderr fragments (§4).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReflectStatus {
    pub state: ReflectWorkerState,
    #[serde(default)]
    pub consent: Option<ReflectConsent>,
    pub consent_revision: i64,
    #[serde(default)]
    pub sources: Vec<ReflectSourceStatus>,
    pub daily_limit: usize,
    pub pending_limit: usize,
    pub reflected_today: usize,
    pub waiting_sessions: usize,
    pub waiting_new_sessions: usize,
    pub waiting_backlog_sessions: usize,
    pub pending_proposals: usize,
    pub approved_proposals: usize,
    pub dismissed_proposals: usize,
    pub total_proposals: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval_rate: Option<f64>,
    pub blocked_sessions: usize,
    pub failed_sessions: usize,
    /// Set only by `POST /v1/human/reflect_reload`: `Some(true)` when the worker confirmed the
    /// reloaded configuration was applied within the wait cap, `Some(false)` on timeout, and
    /// `None` on ordinary status reads or responses from older daemons (§11.2).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reload_applied: Option<bool>,
}

impl ReflectStatus {
    /// Disabled background reflection status (default when unconfigured).
    pub const fn off(consent_revision: i64) -> Self {
        Self {
            state: ReflectWorkerState::Off,
            consent: None,
            consent_revision,
            sources: Vec::new(),
            daily_limit: REFLECT_DAILY_SESSION_LIMIT,
            pending_limit: REFLECT_PENDING_PROPOSAL_LIMIT,
            reflected_today: 0,
            waiting_sessions: 0,
            waiting_new_sessions: 0,
            waiting_backlog_sessions: 0,
            pending_proposals: 0,
            approved_proposals: 0,
            dismissed_proposals: 0,
            total_proposals: 0,
            approval_rate: None,
            blocked_sessions: 0,
            failed_sessions: 0,
            reload_applied: None,
        }
    }
}

/// Optional consent preview selector sent inside [`HumanReflectRequest`] (`POST /v1/human/reflect`, §10.6).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HumanReflectPreviewRequest {
    /// Sources to preview; when `None`, previews all sources configured in `[reflect]`.
    #[serde(default)]
    pub sources: Option<Vec<SourceProvider>>,
    /// Project IDs to preview; when `None`, resolves `cwd`/`git_remote`/`git_common_dir` or falls
    /// back to active consent's projects.
    #[serde(default)]
    pub project_ids: Option<Vec<ProjectId>>,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub git_remote: Option<String>,
    #[serde(default)]
    pub git_common_dir: Option<String>,
    #[serde(default)]
    pub include_backlog: bool,
}

/// Request payload for `POST /v1/human/reflect` (§10.5, §10.6).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HumanReflectRequest {
    #[serde(default)]
    pub preview: Option<HumanReflectPreviewRequest>,
}

/// One project that will expose conversations to an additional party under a candidate consent (§2, §10.6).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReflectAdditionalPartyProject {
    pub project_id: ProjectId,
    pub name: String,
    pub sources: Vec<SourceProvider>,
    pub sessions: usize,
}

/// Scope preview returned alongside [`ReflectStatus`] when `preview` is requested on `POST /v1/human/reflect`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReflectConsentPreview {
    pub sources: Vec<ReflectConsentSource>,
    #[serde(default)]
    pub additional_party_sources: Vec<SourceProvider>,
    #[serde(default)]
    pub resolved_projects: Vec<ProjectSummary>,
    pub include_backlog: bool,
    pub sessions: usize,
    pub chars: usize,
    #[serde(default)]
    pub additional_party_projects: Vec<ReflectAdditionalPartyProject>,
}

/// Response payload for `POST /v1/human/reflect` (§10.5, §10.6).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HumanReflectResponse {
    pub status: ReflectStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview: Option<ReflectConsentPreview>,
}

/// One caller-verified `(provider, engine_id)` binding in [`HumanReflectConsentSetRequest`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HumanReflectConsentSetSource {
    pub provider: SourceProvider,
    pub engine_id: String,
}

/// Full-replacement consent grant request for `POST /v1/human/reflect_consent_set` (§10.6).
///
/// Every source must carry the exact `engine_id` the caller observed; the daemon rejects the
/// request with `reflect_engine_mismatch` if its live config differs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HumanReflectConsentSetRequest {
    pub sources: Vec<HumanReflectConsentSetSource>,
    pub project_ids: Vec<ProjectId>,
    #[serde(default)]
    pub include_backlog: bool,
    pub expected_revision: i64,
}

/// Response payload for `POST /v1/human/reflect_run` (§10.5, §10.6).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HumanReflectRunResponse {
    pub accepted: bool,
    pub status: ReflectStatus,
}
