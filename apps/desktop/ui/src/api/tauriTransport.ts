import { invoke } from "@tauri-apps/api/core";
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
  dismissSession: (input: DismissSessionInput) =>
    invoke<BatchDismissOutcomeView>("dismiss_session", { input }),
  archive: (input: ArchiveInput) => invoke<ArchiveOutcomeView>("archive", { input }),
  dismissArchive: (input: MemoryIdReasonInput) =>
    invoke<DismissArchiveOutcomeView>("dismiss_archive", { input }),
  revoke: (input: MemoryIdReasonInput) => invoke<RevokeOutcomeView>("revoke", { input }),
  restore: (input: MemoryIdReasonInput) => invoke<RestoreOutcomeView>("restore", { input }),
  pin: (input: MemoryIdReasonInput) => invoke<PinOutcomeView>("pin", { input }),
  unpin: (input: MemoryIdReasonInput) => invoke<UnpinOutcomeView>("unpin", { input }),
  getThemePreference: () => invoke<ThemePreference>("get_theme_preference"),
  setThemePreference: (theme: ThemePreference) =>
    invoke<ThemePreference>("set_theme_preference", { theme }),
};
