//! Human administrative RPC request and response types (§3.14).

use serde::{Deserialize, Serialize};

use crate::api::backup::{BackupOutcome, RotateBackupsReport};
use crate::api::maintenance::PurgeCleanupReport;
use crate::api::memory::{PendingReviewFilter, PendingReviewItem, SupersedeDecision};
use crate::api::purge::{PurgeOutcome, PurgePlanOutcome, PurgeTarget};
use crate::api::read::{ProjectSummary, StoreStatus};
use crate::api::rpc::OpenTarget;
use crate::api::serde_ext;
use crate::ids::{MemoryId, ProjectId, VersionId};
use crate::model::AgentAccessMode;

/// Request payload for `POST /v1/human/review`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HumanReviewRequest {
    #[serde(default)]
    pub filter: PendingReviewFilter,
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
}

/// Request payload for `POST /v1/human/dismiss`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HumanDismissRequest {
    pub memory_id: MemoryId,
    pub version_id: VersionId,
    #[serde(default)]
    pub reason: Option<String>,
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
}

/// Request payload for `POST /v1/human/archive`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HumanArchiveRequest {
    pub memory_id: MemoryId,
    #[serde(default)]
    pub expected_version: Option<VersionId>,
    pub reason: String,
}

/// Request payload for `POST /v1/human/restore`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HumanRestoreRequest {
    pub memory_id: MemoryId,
    #[serde(default)]
    pub reason: Option<String>,
}

/// Request payload for `POST /v1/human/pin`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HumanPinRequest {
    pub memory_id: MemoryId,
    #[serde(default)]
    pub reason: Option<String>,
}

/// Request payload for `POST /v1/human/unpin`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HumanUnpinRequest {
    pub memory_id: MemoryId,
    #[serde(default)]
    pub reason: Option<String>,
}

/// Request payload for `POST /v1/human/dismiss_archive`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HumanDismissArchiveRequest {
    pub memory_id: MemoryId,
    #[serde(default)]
    pub reason: Option<String>,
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

/// High-level state of the optional background embedding worker (§4.5).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum EmbeddingState {
    Off,
    ConfigInvalid {
        reason: String,
    },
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

/// Snapshot of the daemon's optional local embedding subsystem (`POST /v1/human/embedding`, §4.5, §4.6).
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
        }
    }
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
