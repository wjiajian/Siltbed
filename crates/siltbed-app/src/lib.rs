//! Desktop application logic for Siltbed (Tauri-free, §3, §11.3).
//!
//! Architectural and security invariants:
//! - Depends only on `siltbed-core`, `siltbed-human-api`, `siltbed-rpc`, and standard utilities.
//!   Never depends on Tauri, `siltbed-store`, `siltbed-daemon` (dev-dependency only),
//!   `siltbed-embed`, or `siltbed-adapters`.
//! - Presence gate permits cannot be forged outside `siltbed-app::gate`:
//!
//! ```compile_fail,E0451
//! use siltbed_app::gate::MutatePermit;
//! let _forged = MutatePermit { _private: () };
//! ```
//!
//! ```compile_fail,E0451
//! use siltbed_app::gate::CriticalPermit;
//! let _forged = CriticalPermit { _private: () };
//! ```
//!
//! ```compile_fail,E0451
//! use siltbed_app::gate::ContentReadPermit;
//! let _forged = ContentReadPermit { require_terminal: false, _private: () };
//! ```

mod app;
pub mod d2_types;
pub mod d3_types;
pub mod d4_types;
mod error;
pub mod gate;
mod maintenance;
mod reflect;
pub mod reflect_types;
mod sanitize;
mod settings;
mod silt_runner;
mod transport;
pub mod types;

#[cfg(test)]
mod tests;

pub use app::{AppConfig, SiltbedApp};
pub use d2_types::{
    AddedKindView, ListSessionsInput, OwnWordsPartView, OwnWordsView, SearchEventHitView,
    SearchEventSessionView, SearchHighlightSpanView, SearchHitView, SearchInput, SearchLayerInput,
    SearchMatchQualityView, SearchMemoryDestinationView, SearchMemoryHitView, SearchResultView,
    SearchSemanticModeView, SessionEventCursorView, SessionEventItemView, SessionEventsInput,
    SessionEventsOutcomeView, SessionEventsPageView, SessionEventsPositionInput,
    SessionListCursorView, SessionListItemView, SessionMemoriesInput, SessionMemoriesOutcomeView,
    SessionMemoriesPageView, SessionMemoryEffectiveBodyView, SessionMemoryEvidenceView,
    SessionMemoryItemView, SessionMemoryPlacementView, SessionParentFilterInput,
    SessionTitleSourceView, SessionsPageView,
};
pub use d3_types::{
    BuiltinModelFileStateView, BuiltinModelView, ConsentProjectNameView, DaemonReloadStateView,
    DirectoryPickFuture, DirectoryPickOutcome, DirectoryPicker, DisableEmbeddingInput,
    EgressScopeStatsView, EmbeddingActionResultView, EmbeddingCatalogView,
    EmbeddingConfigStateView, EmbeddingConfigSummaryView, EmbeddingConsentPreviewInput,
    EmbeddingConsentPreviewView, EmbeddingConsentStateView, EmbeddingConsentSummaryView,
    EmbeddingProjectBlockReasonView, EmbeddingProjectItemView, EmbeddingProjectsView,
    EmbeddingQueryStateView, EmbeddingRemoteStatusView, EmbeddingStatusView,
    EmbeddingWorkerStateView, ExpectedAccessPolicyInput, ExpectedEmbeddingConfigInput,
    ExpectedSourceStateInput, GrantRemoteConsentInput, InvalidEmbeddingProfileView,
    MergedEmbeddingProjectView, ModelDownloadStatusView, RemoteKeyStateView, RemoteProfileView,
    ResetSourceDirInput, RevokeRemoteConsentInput, RevokeRemoteConsentResultView,
    SaveRemoteProviderInput, SecretInput, SetAccessPolicyInput, SetSourceDirInput,
    SetSourceDirOutcomeView, SetSourceEnabledInput, SourceStatusView, SourcesView,
    StartModelDownloadInput, UnavailableDirectoryPicker, UseBuiltinModelInput,
    UseRemoteProviderInput,
};
pub use d4_types::{
    BackupResultView, CleanupStepStatusView, DeletedMemoryReasonView, MAX_PURGE_VIEW_MEMORIES,
    MaintenanceActivityView, MaintenanceBackupView, MaintenanceOverviewView,
    MemoryImportSummaryView, PurgeCleanupDetailsView, PurgeCleanupView, PurgeDeletedMemoryView,
    PurgeEventPreviewView, PurgeExecuteInput, PurgeExecuteOutcomeView, PurgePlanOutcomeView,
    PurgePlanView, PurgeProjectPreviewView, PurgeResultView, PurgeRetainedMemoryNoticeView,
    PurgeRetainedMemoryView, PurgeSessionPreviewView, PurgeSupersededMemoryView, PurgeTargetInput,
    RetainedMemoryReasonView, ScanResultView, UndoActionView, UndoMemoryPlanView,
    UndoMemoryResultView, UndoPlanView, UndoSessionExecuteInput, UndoSessionOutcomeView,
    UndoSessionPlanInput, UndoSessionPlanOutcomeView, UndoSessionReportView, UndoSkipReasonView,
    UndoSkippedMemoryView,
};
pub use error::{AppError, AppErrorKind, translate_error_code};
pub use gate::{
    ActionTier, BatchMutatePermit, ContentReadPermit, CriticalPermit, MAX_BATCH_APPROVE_ITEMS,
    MutatePermit, PRESENCE_WINDOW_MS, PresenceCheck, PresenceFuture, PresenceGate, PresenceOutcome,
    PresenceStatusView, PromptAction, SystemWallClock, TightenPermit, WallClock,
};
pub use reflect_types::{
    AssignReflectSourceInput, ConfiguredReflectAgentView, GrantReflectConsentInput,
    GrantReflectConsentSourceInput, InvalidReflectEngineView, ReflectActionResultView,
    ReflectAdditionalPartyProjectView, ReflectApiEngineView, ReflectConfigSourcesView,
    ReflectConfigStateView, ReflectConfigSummaryView, ReflectConsentPreviewInput,
    ReflectConsentPreviewView, ReflectConsentRevokeResultView, ReflectConsentSourceView,
    ReflectConsentView, ReflectEngineKindView, ReflectEnginesView, ReflectLocalAgentKindView,
    ReflectLocalAgentView, ReflectRunResultView, ReflectSaveApiResultView,
    ReflectSetAgentResultView, ReflectSourceProviderView, ReflectSourceStatusView,
    ReflectStatusView, ReflectTestResultView, ReflectTestStatusView, ReflectWorkerStateView,
    SaveReflectApiInput, SetReflectAgentInput, TestReflectEngineInput,
};
pub use types::{
    AccessPolicyView, AgentAccessModeView, AnchorView, ApproveInput, ApproveOutcomeView,
    ArchiveInput, ArchiveOutcomeView, AuthorKindView, BatchApproveInput, BatchApproveItemInput,
    BatchApproveItemResult, BatchApproveItemStatus, BatchApproveResultView, BatchApproveSkipReason,
    BatchDismissInput, BatchDismissItemInput, BatchDismissItemResult, BatchDismissItemStatus,
    BatchDismissOutcomeView, BatchDismissResultView, BatchDismissSkipReason, ConnectionState,
    ConnectionStatusView, DaemonStatusView, DenialReasonView, DismissArchiveOutcomeView,
    DismissInput, DismissOutcomeView, DismissSessionInput, EditAndApproveInput,
    EditAndApproveOutcomeView, EffectiveBasisView, EffectiveVersionReviewView, EventContextInput,
    EventContextOutcomeView, EventTextView, EventWindowView, EvidenceBriefView,
    EvidenceSummaryView, ExpectedMemoryStateInput, ExpectedSupersedeTargetInput, HeadStateView,
    IssueCountView, ListMemoriesInput, MemoriesPageView, MemoryCategoryView, MemoryDetailInput,
    MemoryDetailOutcomeView, MemoryDetailView, MemoryIdReasonInput, MemoryLifecycleView,
    MemoryListCursorView, MemoryListItemView, MemoryListStateInput, MemoryProjectFilterInput,
    MemoryRefView, MemoryScopeView, MemoryStanceView, OpenedVersionView,
    PendingArchiveProposalView, PendingReviewItemView, PendingReviewsPageView, PinOutcomeView,
    ProjectAliasKindView, ProjectAliasView, ProjectKindView, ProjectSummaryView, QuotedSpanView,
    RefKindView, RememberVersionStateView, RestoreOutcomeView, ReviewActionItemView,
    ReviewActionKindView, ReviewActorView, ReviewCursorView, ReviewFilterInput, RevokeOutcomeView,
    SourceErrorView, SourceStateView, SupersedeDecisionInput, SupersedeTargetView,
    TranscriptRoleView, UnpinOutcomeView, VersionHistoryItemView,
};
