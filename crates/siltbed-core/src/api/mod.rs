//! Data types shared by the store, the daemon and its clients (§3.14).

pub mod agent;
pub mod backup;
pub mod human;
pub mod limits;
pub mod maintenance;
pub mod memory;
pub mod purge;
pub mod read;
pub mod rpc;
pub mod search;
mod serde_ext;
pub mod undo;

#[cfg(test)]
mod tests;

pub use agent::{
    AgentAccessResponse, AgentArchiveRequest, AgentBootstrapRequest, AgentContext,
    AgentOpenRequest, AgentPageRequest, AgentRecallRequest, AgentRememberRequest, CallerIdentity,
};
pub use backup::{BackupInfo, BackupOutcome, RestoreReport, RotateBackupsReport};
pub use human::{
    AccessPolicy, AddedKind, DaemonStatus, EgressScopeStats, EmbeddingConsent,
    EmbeddingConsentState, EmbeddingQueryState, EmbeddingRemoteStatus, EmbeddingState,
    EmbeddingStatus, HumanAccessSetRequest, HumanApproveRequest, HumanArchiveRequest,
    HumanBackupRequest, HumanBackupResponse, HumanBootstrapRequest, HumanDismissArchiveRequest,
    HumanDismissRequest, HumanDismissSessionRequest, HumanEditRequest,
    HumanEmbeddingConsentRequest, HumanEmbeddingConsentResponse, HumanEmbeddingConsentSetRequest,
    HumanMemoriesRequest, HumanMemoriesResponse, HumanMemoryHistoryRequest, HumanOpenRequest,
    HumanPageRequest, HumanPinRequest, HumanPurgePlanRequest, HumanPurgePlanResponse,
    HumanPurgeRequest, HumanPurgeResponse, HumanRecallRequest, HumanReflectConsentSetRequest,
    HumanReflectConsentSetSource, HumanReflectPreviewRequest, HumanReflectRequest,
    HumanReflectResponse, HumanReflectRunResponse, HumanRestoreRequest, HumanReviewRequest,
    HumanReviewResponse, HumanRevokeRequest, HumanSessionEventsRequest,
    HumanSessionMemoriesRequest, HumanSessionsRequest, HumanSessionsResponse,
    HumanSourceSetRequest, HumanSourcesResponse, HumanUnpinRequest, MemoryHistory,
    MemoryHistoryAnchor, MemoryHistoryOutcome, MemoryImportSummary, MemoryListCursor,
    MemoryListItem, MemoryListState, MemoryProjectFilter, MemoryReviewAction,
    MemoryReviewActionItem, MemoryReviewActor, MemoryVersionProvenance, OwnWords, OwnWordsPart,
    ReflectAdditionalPartyProject, ReflectConsentPreview, ReflectSourceStatus, ReflectStatus,
    ReflectWorkerState, ScanReport, SessionEventCursor, SessionEventItem, SessionEventsOutcome,
    SessionEventsPage, SessionEventsPosition, SessionListCursor, SessionListItem,
    SessionMemoriesOutcome, SessionMemoriesPage, SessionMemoryEffectiveBody, SessionMemoryEvidence,
    SessionMemoryItem, SessionMemoryPlacement, SessionParentFilter, SessionTitleSource,
    SourceErrorBrief, SourceSetAction, SourceSetting, SourceStatusItem,
};
pub use maintenance::{CleanupStepStatus, PurgeCleanupReport, StartupMaintenanceReport};
pub use memory::{
    ApproveOutcome, ArchiveOutcome, ArchiveRequest, BatchDismissOutcome, BootstrapQuery,
    DismissArchiveOutcome, DismissOutcome, EffectiveVersionReviewInfo, EvidenceSummary,
    ExpectedMemoryState, ExpectedSupersedeTarget, MemoryRefInput, PendingArchiveProposal,
    PendingReviewFilter, PendingReviewItem, PinOutcome, RememberOutcome, RememberRequest,
    RememberVersionState, RestoreOutcome, RevokeOutcome, SupersedeDecision,
    SupersedeTargetSnapshot, UnpinOutcome, ValidationFailure,
};
pub use purge::{
    DeletedMemoryNotice, DeletedMemoryReason, MAX_PURGE_PREVIEW_EXCERPT_CHARS,
    MAX_PURGE_PREVIEW_ITEMS, PurgeEventPreview, PurgeMemoryPreview, PurgeOutcome, PurgePlan,
    PurgePlanOutcome, PurgePlanPreview, PurgePlanRows, PurgeProjectPreview, PurgeReport,
    PurgeSessionPreview, PurgeTarget, RetainedMemoryNotice, RetainedMemoryReason,
    compute_purge_plan_token,
};
pub use rpc::{
    BootstrapProjectSelector, BootstrapResponse, EmptyRequest, ErrorBody, ErrorEnvelope,
    HelloResponse, OpenOutcome, OpenTarget, PageResponse, RPC_VERSION, ReadProjectSelector,
    ShutdownRequest, ShutdownResponse,
};
pub use search::{
    EventHit, EventSessionRef, MemoryHit, RecallHit, RecallHitItem, RecallOutcome, RecallRequest,
    RecallResult,
};
pub use serde_ext::{decode_hex32, encode_hex32};
pub use undo::{
    HumanUndoSessionPlanRequest, HumanUndoSessionRequest, UndoAction, UndoMemoryPlan,
    UndoMemoryResult, UndoPlan, UndoSessionOutcome, UndoSessionPlanOutcome, UndoSessionReport,
    UndoSkipReason, UndoSkippedMemory, compute_undo_plan_token,
};
