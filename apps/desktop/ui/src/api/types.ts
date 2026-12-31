import type {
  AccessPolicyView,
  ApproveInput,
  ApproveOutcomeView,
  ArchiveInput,
  ArchiveOutcomeView,
  BackupResultView,
  BatchApproveInput,
  BatchApproveResultView,
  BatchDismissOutcomeView,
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
  RemoteProfileView,
  ResetSourceDirInput,
  RestoreOutcomeView,
  ReviewFilterInput,
  RevokeOutcomeView,
  RevokeRemoteConsentInput,
  RevokeRemoteConsentResultView,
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
  SetSourceDirInput,
  SetSourceDirOutcomeView,
  SetSourceEnabledInput,
  SourceStatusView,
  SourcesView,
  StartModelDownloadInput,
  UndoSessionExecuteInput,
  UndoSessionOutcomeView,
  UndoSessionPlanInput,
  UndoSessionPlanOutcomeView,
  UnpinOutcomeView,
  UseBuiltinModelInput,
  UseRemoteProviderInput,
} from "../bindings";

export type ThemePreference = "system" | "light" | "dark";

export interface DesktopTransport {
  connectionStatus(): Promise<ConnectionStatusView>;
  presenceStatus(): Promise<PresenceStatusView>;
  endVerification(): Promise<void>;
  verifyPresence(): Promise<PresenceStatusView>;
  accessPolicy(): Promise<AccessPolicyView>;
  daemonStatus(): Promise<DaemonStatusView>;
  listPendingReviews(input: ReviewFilterInput): Promise<PendingReviewsPageView>;
  listMemories(input: ListMemoriesInput): Promise<MemoriesPageView>;
  memoryDetail(input: MemoryDetailInput): Promise<MemoryDetailOutcomeView>;
  eventContext(input: EventContextInput): Promise<EventContextOutcomeView>;
  listSessions(input: ListSessionsInput): Promise<SessionsPageView>;
  sessionEvents(input: SessionEventsInput): Promise<SessionEventsOutcomeView>;
  sessionMemories(input: SessionMemoriesInput): Promise<SessionMemoriesOutcomeView>;
  search(input: SearchInput): Promise<SearchResultView>;
  approve(input: ApproveInput): Promise<ApproveOutcomeView>;
  batchApprove(input: BatchApproveInput): Promise<BatchApproveResultView>;
  editAndApprove(input: EditAndApproveInput): Promise<EditAndApproveOutcomeView>;
  dismiss(input: DismissInput): Promise<DismissOutcomeView>;
  dismissSession(input: DismissSessionInput): Promise<BatchDismissOutcomeView>;
  archive(input: ArchiveInput): Promise<ArchiveOutcomeView>;
  dismissArchive(input: MemoryIdReasonInput): Promise<DismissArchiveOutcomeView>;
  revoke(input: MemoryIdReasonInput): Promise<RevokeOutcomeView>;
  restore(input: MemoryIdReasonInput): Promise<RestoreOutcomeView>;
  pin(input: MemoryIdReasonInput): Promise<PinOutcomeView>;
  unpin(input: MemoryIdReasonInput): Promise<UnpinOutcomeView>;
  // D3 Settings (§17.4, §18)
  sources(): Promise<SourcesView>;
  embeddingStatus(): Promise<EmbeddingStatusView>;
  embeddingCatalog(): Promise<EmbeddingCatalogView>;
  embeddingConsentSummary(): Promise<EmbeddingConsentStateView>;
  downloadStatus(): Promise<ModelDownloadStatusView>;
  embeddingProjects(): Promise<EmbeddingProjectsView>;
  embeddingConsentPreview(
    input: EmbeddingConsentPreviewInput,
  ): Promise<EmbeddingConsentPreviewView>;
  setAccessPolicy(input: SetAccessPolicyInput): Promise<AccessPolicyView>;
  setSourceEnabled(input: SetSourceEnabledInput): Promise<SourceStatusView>;
  pickAndSetSourceDir(input: SetSourceDirInput): Promise<SetSourceDirOutcomeView>;
  resetSourceDir(input: ResetSourceDirInput): Promise<SourceStatusView>;
  startModelDownload(input: StartModelDownloadInput): Promise<ModelDownloadStatusView>;
  pauseModelDownload(): Promise<ModelDownloadStatusView>;
  useBuiltinModel(input: UseBuiltinModelInput): Promise<EmbeddingActionResultView>;
  disableEmbedding(input: DisableEmbeddingInput): Promise<EmbeddingActionResultView>;
  saveRemoteProvider(input: SaveRemoteProviderInput): Promise<RemoteProfileView>;
  grantRemoteConsent(input: GrantRemoteConsentInput): Promise<EmbeddingConsentSummaryView>;
  useRemoteProvider(input: UseRemoteProviderInput): Promise<EmbeddingActionResultView>;
  revokeRemoteConsent(input: RevokeRemoteConsentInput): Promise<RevokeRemoteConsentResultView>;
  // D4 Hard delete, undo session, backup, and maintenance (§19.2–§19.4, §20)
  maintenanceOverview(): Promise<MaintenanceOverviewView>;
  maintenanceActivity(): Promise<MaintenanceActivityView>;
  purgePlan(input: PurgeTargetInput): Promise<PurgePlanOutcomeView>;
  purge(input: PurgeExecuteInput): Promise<PurgeExecuteOutcomeView>;
  undoSessionPlan(input: UndoSessionPlanInput): Promise<UndoSessionPlanOutcomeView>;
  undoSession(input: UndoSessionExecuteInput): Promise<UndoSessionOutcomeView>;
  createBackup(): Promise<BackupResultView>;
  triggerScan(): Promise<ScanResultView>;
  getThemePreference(): Promise<ThemePreference>;
  setThemePreference(theme: ThemePreference): Promise<ThemePreference>;
}
