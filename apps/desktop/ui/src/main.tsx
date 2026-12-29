import { StrictMode } from "react";
import { createRoot } from "react-dom/client";
import "./styles/tokens.css";
import "./styles/app.css";
import { App, type AppInitialOptions } from "./App";
import type { AppPage } from "./components/Sidebar";
import type { ConversationTarget } from "./utils/navigation";
import type { SettingsSectionId } from "./utils/settingsDraft";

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
  } else if (scenario.startsWith("memories") || scenario === "route-not-found") {
    initialPage = "memories";
  } else if (scenario.startsWith("conv")) {
    initialPage = "conversations";
  } else if (scenario.startsWith("search")) {
    initialPage = "search";
  } else if (scenario.startsWith("settings")) {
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
    secParam === "appearance" ||
    secParam === "status"
  ) {
    initialSettingsSection = secParam;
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

  return {
    initialPage,
    initialSettingsSection,
    initialFocusMemoryId,
    initialConversationTarget,
    initialSearchQuery,
    initialBatchMode: scenario === "review-batch",
    initialEditMode: scenario === "review-edit",
    initialOutcomeUnknown:
      scenario === "outcome-unknown"
        ? "改动请求已发出，但没有收到完整回复。系统不会自动重试，请刷新后自己核对结果。"
        : null,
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
