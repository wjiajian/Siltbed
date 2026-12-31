import { invoke } from "@tauri-apps/api/core";
import type {
  AccessPolicyView,
  ApproveInput,
  ApproveOutcomeView,
  ArchiveInput,
  ArchiveOutcomeView,
  AssignReflectSourceInput,
  BackupResultView,
  BatchApproveInput,
  BatchApproveResultView,
  BatchDismissInput,
  BatchDismissOutcomeView,
  BatchDismissResultView,
  ConnectionStatusView,
  DaemonStatusView,
  DisableEmbeddingInput,
  DismissArchiveOutcomeView,
  DismissInput,
  DismissOutcomeView,
  DismissSessionInput,
  EditAndApproveInput,
  EditAndApproveOutcomeView,
  EmbeddingActionResultView,
  EmbeddingCatalogView,
  EmbeddingConsentPreviewInput,
  EmbeddingConsentPreviewView,
  EmbeddingConsentStateView,
  EmbeddingConsentSummaryView,
  EmbeddingProjectsView,
  EmbeddingStatusView,
  EventContextInput,
  EventContextOutcomeView,
  GrantReflectConsentInput,
  GrantRemoteConsentInput,
  ListMemoriesInput,
  ListSessionsInput,
  MaintenanceActivityView,
  MaintenanceOverviewView,
  MemoriesPageView,
  MemoryDetailInput,
  MemoryDetailOutcomeView,
  MemoryIdReasonInput,
  ModelDownloadStatusView,
  PendingReviewsPageView,
  PinOutcomeView,
  PresenceStatusView,
  PurgeExecuteInput,
  PurgeExecuteOutcomeView,
  PurgePlanOutcomeView,
  PurgeTargetInput,
  ReflectActionResultView,
  ReflectConsentPreviewInput,
  ReflectConsentPreviewView,
  ReflectConsentRevokeResultView,
  ReflectConsentView,
  ReflectEnginesView,
  ReflectRunResultView,
  ReflectSaveApiResultView,
  ReflectSetAgentResultView,
  ReflectStatusView,
  ReflectTestResultView,
  ReflectTestStatusView,
  RemoteProfileView,
  ResetSourceDirInput,
  RestoreOutcomeView,
  ReviewFilterInput,
  RevokeOutcomeView,
  RevokeRemoteConsentInput,
  RevokeRemoteConsentResultView,
  SaveReflectApiInput,
  SaveRemoteProviderInput,
  ScanResultView,
  SearchInput,
  SearchResultView,
  SessionEventsInput,
  SessionEventsOutcomeView,
  SessionMemoriesInput,
  SessionMemoriesOutcomeView,
  SessionsPageView,
  SetAccessPolicyInput,
  SetReflectAgentInput,
  SetSourceDirInput,
  SetSourceDirOutcomeView,
  SetSourceEnabledInput,
  SourceStatusView,
  SourcesView,
  StartModelDownloadInput,
  TestReflectEngineInput,
  UndoSessionExecuteInput,
  UndoSessionOutcomeView,
  UndoSessionPlanInput,
  UndoSessionPlanOutcomeView,
  UnpinOutcomeView,
  UseBuiltinModelInput,
  UseRemoteProviderInput,
} from "../bindings";
import type { DesktopTransport, ThemePreference } from "./types";

export const desktopTransport: DesktopTransport = {
  connectionStatus: () => invoke<ConnectionStatusView>("connection_status"),
  presenceStatus: () => invoke<PresenceStatusView>("presence_status"),
  endVerification: () => invoke<void>("end_verification"),
  verifyPresence: () => invoke<PresenceStatusView>("verify_presence"),
  accessPolicy: () => invoke<AccessPolicyView>("access_policy"),
  daemonStatus: () => invoke<DaemonStatusView>("daemon_status"),
  listPendingReviews: (input: ReviewFilterInput) =>
    invoke<PendingReviewsPageView>("list_pending_reviews", { input }),
  listMemories: (input: ListMemoriesInput) =>
    invoke<MemoriesPageView>("list_memories", { input }),
  memoryDetail: (input: MemoryDetailInput) =>
    invoke<MemoryDetailOutcomeView>("memory_detail", { input }),
  eventContext: (input: EventContextInput) =>
    invoke<EventContextOutcomeView>("event_context", { input }),
  listSessions: (input: ListSessionsInput) =>
    invoke<SessionsPageView>("list_sessions", { input }),
  sessionEvents: (input: SessionEventsInput) =>
    invoke<SessionEventsOutcomeView>("session_events", { input }),
  sessionMemories: (input: SessionMemoriesInput) =>
    invoke<SessionMemoriesOutcomeView>("session_memories", { input }),
  search: (input: SearchInput) => invoke<SearchResultView>("search", { input }),
  approve: (input: ApproveInput) => invoke<ApproveOutcomeView>("approve", { input }),
  batchApprove: (input: BatchApproveInput) =>
    invoke<BatchApproveResultView>("batch_approve", { input }),
  editAndApprove: (input: EditAndApproveInput) =>
    invoke<EditAndApproveOutcomeView>("edit_and_approve", { input }),
  dismiss: (input: DismissInput) => invoke<DismissOutcomeView>("dismiss", { input }),
  batchDismiss: (input: BatchDismissInput) =>
    invoke<BatchDismissResultView>("batch_dismiss", { input }),
  dismissSession: (input: DismissSessionInput) =>
    invoke<BatchDismissOutcomeView>("dismiss_session", { input }),
  archive: (input: ArchiveInput) => invoke<ArchiveOutcomeView>("archive", { input }),
  dismissArchive: (input: MemoryIdReasonInput) =>
    invoke<DismissArchiveOutcomeView>("dismiss_archive", { input }),
  revoke: (input: MemoryIdReasonInput) => invoke<RevokeOutcomeView>("revoke", { input }),
  restore: (input: MemoryIdReasonInput) => invoke<RestoreOutcomeView>("restore", { input }),
  pin: (input: MemoryIdReasonInput) => invoke<PinOutcomeView>("pin", { input }),
  unpin: (input: MemoryIdReasonInput) => invoke<UnpinOutcomeView>("unpin", { input }),
  sources: () => invoke<SourcesView>("sources"),
  embeddingStatus: () => invoke<EmbeddingStatusView>("embedding_status"),
  embeddingCatalog: () => invoke<EmbeddingCatalogView>("embedding_catalog"),
  embeddingConsentSummary: () =>
    invoke<EmbeddingConsentStateView>("embedding_consent_summary"),
  downloadStatus: () => invoke<ModelDownloadStatusView>("download_status"),
  embeddingProjects: () => invoke<EmbeddingProjectsView>("embedding_projects"),
  embeddingConsentPreview: (input: EmbeddingConsentPreviewInput) =>
    invoke<EmbeddingConsentPreviewView>("embedding_consent_preview", { input }),
  setAccessPolicy: (input: SetAccessPolicyInput) =>
    invoke<AccessPolicyView>("set_access_policy", { input }),
  setSourceEnabled: (input: SetSourceEnabledInput) =>
    invoke<SourceStatusView>("set_source_enabled", { input }),
  pickAndSetSourceDir: (input: SetSourceDirInput) =>
    invoke<SetSourceDirOutcomeView>("pick_and_set_source_dir", { input }),
  resetSourceDir: (input: ResetSourceDirInput) =>
    invoke<SourceStatusView>("reset_source_dir", { input }),
  startModelDownload: (input: StartModelDownloadInput) =>
    invoke<ModelDownloadStatusView>("start_model_download", { input }),
  pauseModelDownload: () => invoke<ModelDownloadStatusView>("pause_model_download"),
  useBuiltinModel: (input: UseBuiltinModelInput) =>
    invoke<EmbeddingActionResultView>("use_builtin_model", { input }),
  disableEmbedding: (input: DisableEmbeddingInput) =>
    invoke<EmbeddingActionResultView>("disable_embedding", { input }),
  saveRemoteProvider: (input: SaveRemoteProviderInput) =>
    invoke<RemoteProfileView>("save_remote_provider", { input }),
  grantRemoteConsent: (input: GrantRemoteConsentInput) =>
    invoke<EmbeddingConsentSummaryView>("grant_remote_consent", { input }),
  useRemoteProvider: (input: UseRemoteProviderInput) =>
    invoke<EmbeddingActionResultView>("use_remote_provider", { input }),
  revokeRemoteConsent: (input: RevokeRemoteConsentInput) =>
    invoke<RevokeRemoteConsentResultView>("revoke_remote_consent", { input }),
  maintenanceOverview: () => invoke<MaintenanceOverviewView>("maintenance_overview"),
  maintenanceActivity: () => invoke<MaintenanceActivityView>("maintenance_activity"),
  purgePlan: (input: PurgeTargetInput) => invoke<PurgePlanOutcomeView>("purge_plan", { input }),
  purge: (input: PurgeExecuteInput) => invoke<PurgeExecuteOutcomeView>("purge", { input }),
  undoSessionPlan: (input: UndoSessionPlanInput) =>
    invoke<UndoSessionPlanOutcomeView>("undo_session_plan", { input }),
  undoSession: (input: UndoSessionExecuteInput) =>
    invoke<UndoSessionOutcomeView>("undo_session", { input }),
  createBackup: () => invoke<BackupResultView>("create_backup"),
  triggerScan: () => invoke<ScanResultView>("trigger_scan"),
  reflectStatus: () => invoke<ReflectStatusView>("reflect_status"),
  reflectEngines: () => invoke<ReflectEnginesView>("reflect_engines"),
  reflectTestStatus: () => invoke<ReflectTestStatusView>("reflect_test_status"),
  reflectConsentPreview: (input: ReflectConsentPreviewInput) =>
    invoke<ReflectConsentPreviewView>("reflect_consent_preview", { input }),
  assignReflectSource: (input: AssignReflectSourceInput) =>
    invoke<ReflectActionResultView>("assign_reflect_source", { input }),
  setReflectAgent: (input: SetReflectAgentInput) =>
    invoke<ReflectSetAgentResultView>("set_reflect_agent", { input }),
  saveReflectApi: (input: SaveReflectApiInput) =>
    invoke<ReflectSaveApiResultView>("save_reflect_api", { input }),
  testReflectEngine: (input: TestReflectEngineInput) =>
    invoke<ReflectTestResultView>("test_reflect_engine", { input }),
  cancelReflectTest: () => invoke<ReflectTestStatusView>("cancel_reflect_test"),
  grantReflectConsent: (input: GrantReflectConsentInput) =>
    invoke<ReflectConsentView>("grant_reflect_consent", { input }),
  revokeReflectConsent: () =>
    invoke<ReflectConsentRevokeResultView>("revoke_reflect_consent"),
  runReflectNow: () => invoke<ReflectRunResultView>("run_reflect_now"),
  getThemePreference: () => invoke<ThemePreference>("get_theme_preference"),
  setThemePreference: (theme: ThemePreference) =>
    invoke<ThemePreference>("set_theme_preference", { theme }),
};
