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
