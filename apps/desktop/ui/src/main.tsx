import { StrictMode } from "react";
import { createRoot } from "react-dom/client";
import "./styles/tokens.css";
import "./styles/app.css";
import { App, type AppInitialOptions } from "./App";
import type { AppPage } from "./components/Sidebar";
import type {
  BackupBannerOutcome,
  PurgeBannerState,
  PurgeDialogRequest,
  UndoDialogRequest,
} from "./hooks/useMaintenance";
import type { ConversationTarget } from "./utils/navigation";
import type { ReflectSubpageState, SettingsSectionId } from "./utils/settingsDraft";

function parseMockInitialOptions(): AppInitialOptions | undefined {
  if (!__SILTBED_MOCK_MODE__) {
    return undefined;
  }
  const params = new URLSearchParams(window.location.search);
  const scenario = params.get("scenario") ?? "";
  const pageParam = params.get("page");

  let initialPage: AppPage = "review";
  if (
    pageParam === "memories" ||
    pageParam === "settings" ||
    pageParam === "review" ||
    pageParam === "conversations" ||
    pageParam === "search"
  ) {
    initialPage = pageParam;
  } else if (
    scenario.startsWith("memories") ||
    scenario === "route-not-found" ||
    scenario === "d4-preview-memory" ||
    scenario === "d4-preview-project" ||
    scenario === "d4-preview-retained-pinned" ||
    scenario === "d4-preview-plan-changed" ||
    scenario.startsWith("d4-result-") ||
    scenario.startsWith("d4-draft-stashed-")
  ) {
    initialPage = "memories";
  } else if (
    scenario.startsWith("conv") ||
    scenario === "d4-preview-session" ||
    scenario === "d4-preview-event" ||
    scenario === "d4-undo-plan"
  ) {
    initialPage = "conversations";
  } else if (scenario.startsWith("search")) {
    initialPage = "search";
  } else if (
    scenario.startsWith("settings") ||
    scenario.startsWith("reflect-") ||
    scenario.startsWith("d4-settings-maintenance") ||
    scenario.startsWith("d4-backup-unknown-")
  ) {
    initialPage = "settings";
  }

  let initialFocusMemoryId: string | null = null;
  if (scenario === "review-markdown") initialFocusMemoryId = "mem-pending-markdown";
  else if (scenario === "review-narrow-fit") initialFocusMemoryId = "mem-pending-narrow-fit";
  else if (scenario === "review-long-update") initialFocusMemoryId = "mem-pending-long-update";
  else if (scenario === "review-update") initialFocusMemoryId = "mem-pending-update";
  else if (scenario === "review-unmatched") initialFocusMemoryId = "mem-pending-unmatched";
  else if (scenario === "review-supersede") initialFocusMemoryId = "mem-pending-supersede";
  else if (scenario === "review-archive") initialFocusMemoryId = "mem-pending-archive";
  else if (scenario === "review-hidden-chars") initialFocusMemoryId = "mem-pending-hidden";
  else if (scenario === "review-batch") initialFocusMemoryId = "mem-pending-utf8";
  else if (scenario === "review-stale-dismissed") {
    initialFocusMemoryId = "mem-pending-stale-dismissed";
  } else if (scenario === "review-non-human") {
    initialFocusMemoryId = "mem-pending-non-human";
  } else if (scenario === "review-stance-change") {
    initialFocusMemoryId = "mem-pending-stance";
  } else if (scenario === "review-update-and-archive") {
    initialFocusMemoryId = "mem-pending-both";
  }

  let initialConversationTarget: ConversationTarget | null = null;
  if (scenario === "conv-main") {
    initialConversationTarget = { sessionId: "silt-ses-1", focusEventId: "evt-mock-utf8" };
  } else if (scenario === "conv-ev6") {
    initialConversationTarget = { sessionId: "silt-ses-ev6", focusEventId: "evt-ev6-0" };
  } else if (scenario === "conv-longmsg") {
    initialConversationTarget = { sessionId: "silt-ses-longmsg", focusEventId: "evt-longmsg-1" };
  } else if (scenario === "conv-300") {
    initialConversationTarget = { sessionId: "silt-ses-300" };
  } else if (scenario === "conv-top-short") {
    initialConversationTarget = { sessionId: "silt-ses-top-short" };
  } else if (scenario === "conv-prepend-short") {
    initialConversationTarget = { sessionId: "silt-ses-prepend-short" };
  } else if (scenario === "conv-empty") {
    initialConversationTarget = { sessionId: "silt-ses-empty" };
  } else if (scenario === "conv-own-words") {
    initialConversationTarget = {
      sessionId: "silt-ses-own-words",
      focusEventId: "evt-ow-slash",
    };
  }

  let initialSearchQuery: string | null = null;
  if (
    scenario === "search-results" ||
    scenario === "search-keyword-only" ||
    scenario === "search-disabled"
  ) {
    initialSearchQuery = "导出 UTF-8";
  } else if (scenario === "search-empty") {
    initialSearchQuery = "不存在的检索词xyz";
  }

  const secParam = params.get("section");
  let initialSettingsSection: SettingsSectionId | undefined;
  if (
    secParam === "access" ||
    secParam === "sources" ||
    secParam === "search" ||
    secParam === "reflect" ||
    secParam === "appearance" ||
    secParam === "status" ||
    secParam === "maintenance"
  ) {
    initialSettingsSection = secParam;
  } else if (scenario.startsWith("reflect-")) {
    initialSettingsSection = "reflect";
  } else if (
    scenario.startsWith("d4-settings-maintenance") ||
    scenario.startsWith("d4-backup-unknown-")
  ) {
    initialSettingsSection = "maintenance";
  } else if (scenario.startsWith("settings-sources")) {
    initialSettingsSection = "sources";
  } else if (scenario.startsWith("settings-search") || scenario.startsWith("settings-embed")) {
    initialSettingsSection = "search";
  } else if (scenario.startsWith("settings-appearance")) {
    initialSettingsSection = "appearance";
  } else if (scenario.startsWith("settings-status")) {
    initialSettingsSection = "status";
  } else if (scenario.startsWith("settings")) {
    initialSettingsSection = "access";
  }

  let initialPurgeDialog: PurgeDialogRequest | null = null;
  if (scenario === "d4-preview-memory") {
    initialPurgeDialog = { target: { kind: "memory", id: "mem-eff-utf8" } };
  } else if (scenario === "d4-preview-event") {
    initialPurgeDialog = { target: { kind: "event", id: "evt-mock-utf8" } };
  } else if (scenario === "d4-preview-session") {
    initialPurgeDialog = { target: { kind: "session", id: "silt-ses-1" } };
  } else if (scenario === "d4-preview-project") {
    initialPurgeDialog = {
      target: { kind: "project", id: "proj-morning-legacy" },
      targetHint: "旧版报表脚本（已并入）",
    };
  } else if (scenario === "d4-preview-retained-pinned") {
    initialPurgeDialog = { target: { kind: "session", id: "silt-ses-1" } };
  } else if (scenario === "d4-preview-plan-changed") {
    initialPurgeDialog = {
      target: { kind: "session", id: "silt-ses-1" },
      initialNotice: "plan_changed",
    };
  }

  let initialUndoDialog: UndoDialogRequest | null = null;
  if (scenario === "d4-undo-plan") {
    initialUndoDialog = {
      provider: "claude_code",
      nativeSessionId: "ses-mock-001",
      sessionLabel: "报表导出编码与图表自动化讨论",
    };
  }

  let initialPurgeBanner: PurgeBannerState | null = null;
  if (scenario === "d4-result-complete") {
    initialPurgeBanner = {
      kind: "purged",
      target: { kind: "session", id: "silt-ses-1" },
      discardedDraftNotice: false,
      cleanupRetryNote: null,
      result: {
        sessions_deleted: 1,
        events_deleted: 34,
        memories_deleted: 2,
        projects_scrubbed: 0,
        sessions_text_purged: 0,
        verbatim_memories_revoked: 0,
        wal_truncated: true,
        deleted_memory_ids: ["mem-a", "mem-b"],
        superseded_archived_ids: [],
        retained_memories: [],
        cleanup: {
          state: "complete",
          detail: {
            index_caught_up: { outcome: "done" },
            truth_wal_truncated: { outcome: "done" },
            index_wal_truncated: { outcome: "done" },
            vectors_cleaned: { outcome: "done" },
            new_backup: { outcome: "done" },
            old_backups_removed: { outcome: "done" },
            pending_flag_cleared: { outcome: "done" },
            quarantine_listed: { outcome: "done" },
            undeleted_backups: [],
            backups_unverified: false,
            quarantine_entries: [],
            vectors_not_reported: false,
            has_quarantine_entries: false,
          },
        },
      },
    };
  } else if (scenario === "d4-result-incomplete") {
    initialPurgeBanner = {
      kind: "purged",
      target: { kind: "session", id: "silt-ses-1" },
      discardedDraftNotice: false,
      cleanupRetryNote: null,
      result: {
        sessions_deleted: 1,
        events_deleted: 34,
        memories_deleted: 2,
        projects_scrubbed: 0,
        sessions_text_purged: 0,
        verbatim_memories_revoked: 0,
        wal_truncated: false,
        deleted_memory_ids: ["mem-a", "mem-b"],
        superseded_archived_ids: [],
        retained_memories: [],
        cleanup: {
          state: "incomplete",
          detail: {
            index_caught_up: { outcome: "done" },
            truth_wal_truncated: { outcome: "failed", detail: { reason: "wal_checkpoint_busy" } },
            index_wal_truncated: { outcome: "done" },
            vectors_cleaned: { outcome: "done" },
            new_backup: { outcome: "done" },
            old_backups_removed: {
              outcome: "failed",
              detail: { reason: "backup_delete_failed" },
            },
            pending_flag_cleared: {
              outcome: "skipped",
              detail: { reason: "previous_steps_incomplete" },
            },
            quarantine_listed: { outcome: "done" },
            undeleted_backups: ["siltbed-20261228-040000.db"],
            backups_unverified: false,
            quarantine_entries: ["quarantine-20261220-legacy"],
            vectors_not_reported: false,
            has_quarantine_entries: true,
          },
        },
      },
    };
  } else if (scenario === "d4-result-deferred") {
    initialPurgeBanner = {
      kind: "purged",
      target: { kind: "event", id: "evt-mock-utf8" },
      discardedDraftNotice: false,
      cleanupRetryNote: null,
      result: {
        sessions_deleted: 0,
        events_deleted: 1,
        memories_deleted: 1,
        projects_scrubbed: 0,
        sessions_text_purged: 0,
        verbatim_memories_revoked: 0,
        wal_truncated: true,
        deleted_memory_ids: ["mem-evt-1"],
        superseded_archived_ids: [],
        retained_memories: [],
        cleanup: { state: "deferred" },
      },
    };
  } else if (scenario === "d4-result-unknown" || scenario.startsWith("d4-draft-stashed-")) {
    initialPurgeBanner = {
      kind: "unknown",
      target: { kind: "project", id: "proj-morning-legacy" },
      checkStatus: "idle",
      checkError: null,
      discardedDraftNotice: false,
    };
  } else if (scenario === "d4-result-complete-reminder") {
    initialPurgeBanner = {
      kind: "purged",
      target: { kind: "session", id: "silt-ses-1" },
      discardedDraftNotice: false,
      cleanupRetryNote: null,
      result: {
        sessions_deleted: 1,
        events_deleted: 34,
        memories_deleted: 2,
        projects_scrubbed: 0,
        sessions_text_purged: 0,
        verbatim_memories_revoked: 0,
        wal_truncated: true,
        deleted_memory_ids: ["mem-a", "mem-b"],
        superseded_archived_ids: [],
        retained_memories: [
          { memory_id: "mem-eff-utf8", reason: "human_confirmed_copy" },
          { memory_id: "mem-eff-charts", reason: "evidence_bound_elsewhere" },
        ],
        cleanup: {
          state: "complete",
          detail: {
            index_caught_up: { outcome: "done" },
            truth_wal_truncated: { outcome: "done" },
            index_wal_truncated: { outcome: "done" },
            vectors_cleaned: { outcome: "skipped", detail: { reason: "not_reported" } },
            new_backup: { outcome: "done" },
            old_backups_removed: { outcome: "done" },
            pending_flag_cleared: { outcome: "done" },
            quarantine_listed: { outcome: "done" },
            undeleted_backups: [],
            backups_unverified: false,
            quarantine_entries: ["quarantine-20261224-old-store"],
            vectors_not_reported: true,
            has_quarantine_entries: true,
          },
        },
      },
    };
  } else if (scenario === "d4-result-many-items") {
    initialPurgeBanner = {
      kind: "purged",
      target: { kind: "project", id: "proj-morning-report" },
      discardedDraftNotice: false,
      cleanupRetryNote: null,
      result: {
        sessions_deleted: 18,
        events_deleted: 426,
        memories_deleted: 32,
        projects_scrubbed: 2,
        sessions_text_purged: 1,
        verbatim_memories_revoked: 0,
        wal_truncated: false,
        deleted_memory_ids: ["mem-a"],
        superseded_archived_ids: [],
        retained_memories: Array.from({ length: 9 }, (_, i) => ({
          memory_id: `mem-retained-${i + 1}`,
          reason:
            i % 3 === 0
              ? ("human_confirmed_copy" as const)
              : i % 3 === 1
                ? ("evidence_bound_elsewhere" as const)
                : ("global_origin_project_purged" as const),
        })),
        cleanup: {
          state: "incomplete",
          detail: {
            index_caught_up: { outcome: "done" },
            truth_wal_truncated: { outcome: "failed", detail: { reason: "wal_checkpoint_busy" } },
            index_wal_truncated: { outcome: "done" },
            vectors_cleaned: { outcome: "done" },
            new_backup: { outcome: "done" },
            old_backups_removed: {
              outcome: "failed",
              detail: { reason: "backup_delete_failed" },
            },
            pending_flag_cleared: {
              outcome: "skipped",
              detail: { reason: "previous_steps_incomplete" },
            },
            quarantine_listed: { outcome: "done" },
            undeleted_backups: Array.from(
              { length: 7 },
              (_, i) => `siltbed-2026122${i + 1}-040000.db`,
            ),
            backups_unverified: false,
            quarantine_entries: Array.from(
              { length: 8 },
              (_, i) => `quarantine-2026122${i + 1}-store`,
            ),
            vectors_not_reported: false,
            has_quarantine_entries: true,
          },
        },
      },
    };
  } else if (scenario === "d4-result-cleanup-retried") {
    initialPurgeBanner = {
      kind: "purged",
      target: { kind: "session", id: "silt-ses-1" },
      discardedDraftNotice: false,
      cleanupRetryNote: null,
      result: {
        sessions_deleted: 1,
        events_deleted: 34,
        memories_deleted: 2,
        projects_scrubbed: 0,
        sessions_text_purged: 0,
        verbatim_memories_revoked: 0,
        wal_truncated: false,
        deleted_memory_ids: ["mem-a", "mem-b"],
        superseded_archived_ids: [],
        retained_memories: [{ memory_id: "mem-eff-utf8", reason: "human_confirmed_copy" }],
        cleanup: {
          state: "incomplete",
          detail: {
            index_caught_up: { outcome: "done" },
            truth_wal_truncated: { outcome: "failed", detail: { reason: "wal_checkpoint_busy" } },
            index_wal_truncated: { outcome: "done" },
            vectors_cleaned: { outcome: "done" },
            new_backup: { outcome: "done" },
            old_backups_removed: {
              outcome: "failed",
              detail: { reason: "backup_delete_failed" },
            },
            pending_flag_cleared: {
              outcome: "skipped",
              detail: { reason: "previous_steps_incomplete" },
            },
            quarantine_listed: { outcome: "done" },
            undeleted_backups: ["siltbed-20261228-040000.db"],
            backups_unverified: false,
            quarantine_entries: ["quarantine-20261220-legacy"],
            vectors_not_reported: false,
            has_quarantine_entries: true,
          },
        },
      },
    };
  }

  let initialBackupResult: BackupBannerOutcome | null = null;
  if (scenario === "d4-backup-unknown-loading") {
    initialBackupResult = {
      kind: "unknown",
      listRefresh: "loading",
      listRefreshError: null,
    };
  } else if (scenario === "d4-backup-unknown-loaded") {
    initialBackupResult = {
      kind: "unknown",
      listRefresh: "loaded",
      listRefreshError: null,
    };
  } else if (scenario === "d4-backup-unknown-failed") {
    initialBackupResult = {
      kind: "unknown",
      listRefresh: "failed",
      listRefreshError: "无法读取备份目录（权限不足）",
    };
  }

  let initialStashedDraftNotice: "verifying" | "error" | null = null;
  if (scenario === "d4-draft-stashed-verifying") {
    initialStashedDraftNotice = "verifying";
  } else if (scenario === "d4-draft-stashed-error") {
    initialStashedDraftNotice = "error";
  }

  let initialReflectSubpage: ReflectSubpageState = null;
  if (scenario === "reflect-subpage-api") {
    initialReflectSubpage = { kind: "api", name: "api" };
  } else if (scenario === "reflect-subpage-consent-step1") {
    initialReflectSubpage = {
      kind: "consent",
      mode: "initial",
      step: 1,
      selectedCanonicalIds: ["proj-morning-report"],
      includeBacklog: false,
    };
  } else if (scenario === "reflect-subpage-consent-step2") {
    initialReflectSubpage = {
      kind: "consent",
      mode: "initial",
      step: 2,
      selectedCanonicalIds: ["proj-morning-report", "proj-mini-site"],
      includeBacklog: true,
    };
  } else if (scenario === "reflect-subpage-consent-loopback") {
    initialReflectSubpage = {
      kind: "consent",
      mode: "initial",
      step: 2,
      selectedCanonicalIds: ["proj-morning-report"],
      includeBacklog: false,
    };
  }

  return {
    initialPage,
    initialSettingsSection,
    initialReflectSubpage,
    initialFocusMemoryId,
    initialConversationTarget,
    initialSearchQuery,
    initialBatchMode: scenario === "review-batch",
    initialBackgroundOnly: scenario === "review-reflect-filter",
    initialEditMode: scenario === "review-edit",
    initialOutcomeUnknown:
      scenario === "outcome-unknown"
        ? "改动请求已发出，但没有收到完整回复。系统不会自动重试，请刷新后自己核对结果。"
        : null,
    initialPurgeDialog,
    initialUndoDialog,
    initialPurgeBanner,
    initialBackupResult,
    initialStashedDraftNotice,
  };
}

// The webview's default context menu offers "Reload", which would drop unsaved drafts.
// Keep it only where it helps: text fields and selected text (copy / paste / look up).
window.addEventListener("contextmenu", (event) => {
  const inTextField =
    event.target instanceof Element && event.target.closest("input, textarea") !== null;
  const hasSelection = (window.getSelection()?.toString() ?? "") !== "";
  if (!inTextField && !hasSelection) {
    event.preventDefault();
  }
});

const rootEl = document.getElementById("root");
if (!rootEl) {
  throw new Error("Root container #root not found");
}

createRoot(rootEl).render(
  <StrictMode>
    <App initialOptions={parseMockInitialOptions()} />
  </StrictMode>,
);
