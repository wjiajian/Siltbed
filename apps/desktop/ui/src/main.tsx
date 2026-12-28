import { StrictMode } from "react";
import { createRoot } from "react-dom/client";
import "./styles/tokens.css";
import "./styles/app.css";
import { App, type AppInitialOptions } from "./App";
import type { AppPage } from "./components/Sidebar";

function parseMockInitialOptions(): AppInitialOptions | undefined {
  if (!__SILTBED_MOCK_MODE__) {
    return undefined;
  }
  const params = new URLSearchParams(window.location.search);
  const scenario = params.get("scenario") ?? "";
  const pageParam = params.get("page");

  let initialPage: AppPage = "review";
  if (pageParam === "memories" || pageParam === "settings" || pageParam === "review") {
    initialPage = pageParam;
  } else if (scenario.startsWith("memories") || scenario === "route-not-found") {
    initialPage = "memories";
  } else if (scenario.startsWith("settings")) {
    initialPage = "settings";
  }

  let initialFocusMemoryId: string | null = null;
  if (scenario === "review-unmatched") initialFocusMemoryId = "mem-pending-unmatched";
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

  return {
    initialPage,
    initialFocusMemoryId,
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
