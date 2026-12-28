import type {
  AccessPolicyView,
  ApproveInput,
  ApproveOutcomeView,
  ArchiveInput,
  ArchiveOutcomeView,
  BatchApproveInput,
  BatchApproveResultView,
  BatchDismissOutcomeView,
  ConnectionStatusView,
  DaemonStatusView,
  DismissArchiveOutcomeView,
  DismissInput,
  DismissOutcomeView,
  DismissSessionInput,
  EditAndApproveInput,
  EditAndApproveOutcomeView,
  EventContextInput,
  EventContextOutcomeView,
  ListMemoriesInput,
  ListSessionsInput,
  MemoriesPageView,
  MemoryDetailInput,
  MemoryDetailOutcomeView,
  MemoryIdReasonInput,
  PendingReviewsPageView,
  PinOutcomeView,
  PresenceStatusView,
  RestoreOutcomeView,
  ReviewFilterInput,
  RevokeOutcomeView,
  SearchInput,
  SearchResultView,
  SessionEventsInput,
  SessionEventsOutcomeView,
  SessionMemoriesInput,
  SessionMemoriesOutcomeView,
  SessionsPageView,
  UnpinOutcomeView,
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
  getThemePreference(): Promise<ThemePreference>;
  setThemePreference(theme: ThemePreference): Promise<ThemePreference>;
}
