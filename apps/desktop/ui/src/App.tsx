import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import { defaultTransport, type DesktopTransport, type ThemePreference } from "./api/client";
import { createPresenceGuardedTransport } from "./api/presenceGuard";
import type {
  AccessPolicyView,
  AppError,
  ConnectionStatusView,
  DaemonStatusView,
  MaintenanceOverviewView,
  PresenceStatusView,
  PurgeTargetInput,
} from "./bindings";
import type { BatchOperationResult } from "./components/BatchResultPanel";
import { ConfirmDialog } from "./components/ConfirmDialog";
import { ConnectionView } from "./components/ConnectionView";
import type { DiffDisplayMode } from "./components/DiffBodyView";
import { Icon } from "./components/Icon";
import { isDraftDirty, type SavedEditDraft } from "./components/InlineEditor";
import { PresenceGateView } from "./components/PresenceGateView";
import { PurgeBanner } from "./components/PurgeBanner";
import { PurgeDialog } from "./components/PurgeDialog";
import { Sidebar, type AppPage } from "./components/Sidebar";
import {
  OutcomeUnknownBanner,
  ReconnectingBanner,
  ToastBanner,
  type ToastNotice,
} from "./components/ToastBanner";
import { UndoSessionDialog } from "./components/UndoSessionDialog";
import {
  useMaintenance,
  type BackupBannerOutcome,
  type PurgeBannerState,
  type PurgeDialogRequest,
  type PurgeSettledPayload,
  type UndoDialogRequest,
} from "./hooks/useMaintenance";
import { useReflectData } from "./hooks/useReflectData";
import { ConversationsPage } from "./pages/ConversationsPage";
import { MemoriesPage } from "./pages/MemoriesPage";
import { PendingReviewsPage } from "./pages/PendingReviewsPage";
import { SearchPage } from "./pages/SearchPage";
import { SettingsPage } from "./pages/SettingsPage";
import { isConnectionOrProtocolError, presentAppError, toReadError } from "./utils/error";
import { focusFallbackControl } from "./utils/dialogFocus";
import { collectPurgedProjectIds } from "./utils/maintenanceFormat";
import {
  clearSearchResultsAfterPurge,
  createInitialSearchState,
  pruneGoneFromSearchState,
  type BackEntry,
  type ConversationReturnState,
  type ConversationTarget,
  type MemoryReturnState,
  type MemoryTarget,
  type ReviewReturnState,
  type SearchGoneTarget,
  type SearchPageState,
} from "./utils/navigation";
import {
  clearRemoteDraft,
  createEmptyRemoteDraftStore,
  setRemoteDraft,
  type ReflectSubpageState,
  type RemoteProviderDraftStore,
  type RemoteProviderFormDraft,
  type SettingsSectionId,
} from "./utils/settingsDraft";

const POLL_INTERVAL_MS = 15_000;
const PRESENCE_TICK_MS = 10_000;

export interface ToastOptions {
  /**
   * Title-free message shown instead of `message` if the protected screen mask is currently active
   * when a late async operation settles (§12.4, Blocking #6/#9). If omitted while masked, the toast
   * is suppressed so no memory title can ever appear on a masked screen.
   */
  neutralWhenMasked?: string;
}

export interface AppInitialOptions {
  initialPage?: AppPage;
  initialSettingsSection?: SettingsSectionId;
  initialReflectSubpage?: ReflectSubpageState;
  initialFocusMemoryId?: string | null;
  initialConversationTarget?: ConversationTarget | null;
  initialSearchQuery?: string | null;
  initialBatchMode?: boolean;
  initialBackgroundOnly?: boolean;
  initialEditMode?: boolean;
  initialOutcomeUnknown?: string | null;
  initialPurgeDialog?: PurgeDialogRequest | null;
  initialUndoDialog?: UndoDialogRequest | null;
  initialPurgeBanner?: PurgeBannerState | null;
  initialBackupResult?: BackupBannerOutcome | null;
  initialStashedDraftNotice?: "verifying" | "error" | null;
}

type DraftSlot = "review" | "memory" | "conversation";

interface StashedDraftEntry {
  id: number;
  slot: DraftSlot;
  draft: SavedEditDraft;
  batchId: number;
  status: "verifying" | "error" | "waiting_unmask";
  errorMessage: string | null;
}

interface AppProps {
  transport?: DesktopTransport;
  initialOptions?: AppInitialOptions;
}

function getSystemDark(): boolean {
  if (typeof window === "undefined" || typeof window.matchMedia !== "function") {
    return false;
  }
  return window.matchMedia("(prefers-color-scheme: dark)").matches;
}

function resolveTheme(pref: ThemePreference, systemDark: boolean): "light" | "dark" {
  if (pref === "light") return "light";
  if (pref === "dark") return "dark";
  return systemDark ? "dark" : "light";
}

function pageTitle(page: AppPage): string {
  switch (page) {
    case "review":
      return "待审";
    case "memories":
      return "记忆";
    case "conversations":
      return "对话";
    case "search":
      return "搜索";
    case "settings":
      return "设置";
  }
}

export function App({ transport = defaultTransport, initialOptions }: AppProps) {
  const [page, setPage] = useState<AppPage>(initialOptions?.initialPage ?? "review");
  const [focusPendingMemoryId, setFocusPendingMemoryId] = useState<string | null>(
    initialOptions?.initialFocusMemoryId ?? null,
  );
  const [memoryTarget, setMemoryTarget] = useState<MemoryTarget | null>(null);
  const [conversationTarget, setConversationTarget] = useState<ConversationTarget | null>(
    initialOptions?.initialConversationTarget ?? null,
  );
  const [reviewRestore, setReviewRestore] = useState<ReviewReturnState | null>(null);
  const [memoryRestore, setMemoryRestore] = useState<MemoryReturnState | null>(null);
  const [conversationRestore, setConversationRestore] = useState<ConversationReturnState | null>(
    null,
  );
  const [backStack, setBackStack] = useState<BackEntry[]>([]);

  // In-memory-only Search state (§14.1, §14.6): survives Back navigation without re-querying,
  // never persisted to URL/disk/storage, and completely cleared when presence mask activates.
  const [searchState, setSearchState] = useState<SearchPageState>(() => {
    const base = createInitialSearchState();
    if (initialOptions?.initialSearchQuery) {
      return { ...base, query: initialOptions.initialSearchQuery };
    }
    return base;
  });

  const [themePref, setThemePref] = useState<ThemePreference>("system");
  const [systemDark, setSystemDark] = useState<boolean>(() => getSystemDark());
  const [themeBusy, setThemeBusy] = useState<boolean>(false);

  const [connection, setConnection] = useState<ConnectionStatusView | null>(null);
  const [connecting, setConnecting] = useState<boolean>(true);
  const [reconnecting, setReconnecting] = useState<boolean>(false);
  const [reconnectingBusy, setReconnectingBusy] = useState<boolean>(false);

  const [accessPolicy, setAccessPolicy] = useState<AccessPolicyView | null>(null);
  const [accessPolicyFailed, setAccessPolicyFailed] = useState<boolean>(false);
  const [daemonStatus, setDaemonStatus] = useState<DaemonStatusView | null>(null);
  // Last project list read successfully. Kept apart from `daemonStatus` so that one failed status
  // read does not empty the project filters while the pages still filter by the old project.
  const [knownProjects, setKnownProjects] = useState<DaemonStatusView["projects"] | null>(null);
  const [presence, setPresence] = useState<PresenceStatusView>({
    verified: false,
    expires_at: null,
    remaining_ms: 0,
  });
  const [presenceBusy, setPresenceBusy] = useState<boolean>(false);
  const [presenceGateError, setPresenceGateError] = useState<string | null>(null);
  const [presenceGated, setPresenceGated] = useState<boolean>(false);
  const [maskActivationSeq, setMaskActivationSeq] = useState<number>(0);
  const [pendingTotal, setPendingTotal] = useState<number>(0);

  // D3 Settings section memory & per-provider in-memory-only unsaved online provider drafts (no API key, §18.1, §18.3).
  const [settingsSection, setSettingsSection] = useState<SettingsSectionId>(
    initialOptions?.initialSettingsSection ?? "access",
  );
  const [remoteProviderDrafts, setRemoteProviderDrafts] = useState<RemoteProviderDraftStore>(() =>
    createEmptyRemoteDraftStore(),
  );
  const [remoteStep1Profile, setRemoteStep1Profile] = useState<string | null | undefined>(
    undefined,
  );
  const [settingsPollTick, setSettingsPollTick] = useState<number>(0);
  const [settingsFocusTick, setSettingsFocusTick] = useState<number>(0);

  const handleSetRemoteDraft = useCallback(
    (profile: string | null, draft: RemoteProviderFormDraft) => {
      setRemoteProviderDrafts((prev) => setRemoteDraft(prev, profile, draft));
    },
    [],
  );

  const handleClearRemoteDraft = useCallback((profile: string | null) => {
    setRemoteProviderDrafts((prev) => clearRemoteDraft(prev, profile));
  }, []);

  const [refreshToken, setRefreshToken] = useState<number>(0);
  const [reconnectToken, setReconnectToken] = useState<number>(0);
  // Monotonic content version incremented whenever a hard delete settles (success or unknown) so
  // content pages remount cleanly and late pre-purge responses are discarded (§20.3).
  const [contentVersion, setContentVersion] = useState<number>(0);
  const [statusRefreshing, setStatusRefreshing] = useState<boolean>(false);
  const [unknownBanner, setUnknownBanner] = useState<string | null>(
    initialOptions?.initialOutcomeUnknown ?? null,
  );
  const [toast, setToast] = useState<ToastNotice | null>(null);

  // In-flight mutation lock disables navigation across pages (Blocking #9), while still allowing
  // immediate presence expiry masking.
  const [mutationBusy, setMutationBusy] = useState<boolean>(false);
  const [pendingNavAction, setPendingNavAction] = useState<
    | { kind: "page"; target: AppPage }
    | { kind: "back" }
    | { kind: "retained_memory"; memoryId: string; clearSlots: DraftSlot[] }
    | { kind: "maintenance"; clearSlots: DraftSlot[] }
    | { kind: "undo_pending"; clearSlots: DraftSlot[] }
    | { kind: "restart_purge"; target: PurgeTargetInput; clearSlots: DraftSlot[] }
    | null
  >(null);

  // Unified in-memory-only edit drafts owned by App (§12.4, A8, Blocking #8).
  // Dirty state is derived solely here so unmounting on presence mask can never clear it.
  // Never written to localStorage, sessionStorage, or disk.
  const [reviewDraft, setReviewDraft] = useState<SavedEditDraft | null>(null);
  const [memoryDraft, setMemoryDraft] = useState<SavedEditDraft | null>(null);
  const [conversationDraft, setConversationDraft] = useState<SavedEditDraft | null>(null);

  // Drafts temporarily hidden while verifying whether their memory survived an outcome-unknown
  // purge whose preview was truncated (§20.3). Never discarded silently.
  const stashedSeqRef = useRef<number>(initialOptions?.initialStashedDraftNotice ? 1 : 0);
  const [stashedDrafts, setStashedDrafts] = useState<StashedDraftEntry[]>(() => {
    const mode = initialOptions?.initialStashedDraftNotice;
    if (!mode) return [];
    const placeholderDraft = {
      title: "",
      body: "",
      category: "decision" as const,
      stance: "affirmed" as const,
      reason: "",
      expectedVersion: "ver-0",
      expectedContentHash: "",
    };
    return [
      {
        id: 1,
        slot: "review",
        draft: {
          memoryId: "mem-stashed-demo",
          draft: placeholderDraft,
          baseline: placeholderDraft,
          conflictLatest: null,
        },
        batchId: 1,
        status: mode,
        errorMessage: mode === "error" ? "后台服务暂时无响应，请稍后重试。" : null,
      },
    ];
  });

  // Batch results owned by App so they survive page switches and are cleared on mask (Blocking #9).
  const [batchResult, setBatchResult] = useState<BatchOperationResult | null>(null);
  const [batchResultTitles, setBatchResultTitles] = useState<ReadonlyMap<string, string>>(
    () => new Map(),
  );
  const [reviewInitialBackgroundOnly, setReviewInitialBackgroundOnly] = useState<boolean>(
    initialOptions?.initialBackgroundOnly ?? false,
  );

  // In-memory-only diff display mode preserved during this app session without writing to disk (§15.3).
  const [diffViewMode, setDiffViewMode] = useState<DiffDisplayMode>("split");

  const lastSeqRef = useRef<number | null>(null);
  const toastTimerRef = useRef<number | null>(null);
  const toastSeqRef = useRef<number>(1);
  const wasConnectedRef = useRef<boolean>(false);
  const reconnectingRef = useRef<boolean>(false);
  const connProbeInFlightRef = useRef<boolean>(false);
  const presenceRef = useRef<PresenceStatusView>(presence);
  const accessPolicyRef = useRef<AccessPolicyView | null>(accessPolicy);
  const presenceGatedRef = useRef<boolean>(presenceGated);
  const pageRef = useRef<AppPage>(page);
  // Monotonic masking epoch: incremented whenever masking activates or verification is ended so
  // in-flight metadata/read responses from before masking are discarded (Blocking #6).
  const maskEpochRef = useRef<number>(0);
  const contentVersionRef = useRef<number>(0);
  // Shared monotonic sequence for BOTH daemonStatus read paths so an older read resolving or
  // failing later can never overwrite a newer status read (§20.3).
  const daemonStatusReqSeqRef = useRef<number>(0);
  const daemonStatusAppliedSeqRef = useRef<number>(0);
  const appliedDaemonStatusRef = useRef<DaemonStatusView | null>(null);
  const knownProjectsRef = useRef<DaemonStatusView["projects"] | null>(knownProjects);
  const reviewDraftRef = useRef<SavedEditDraft | null>(reviewDraft);
  const memoryDraftRef = useRef<SavedEditDraft | null>(memoryDraft);
  const conversationDraftRef = useRef<SavedEditDraft | null>(conversationDraft);
  const stashedDraftsRef = useRef<StashedDraftEntry[]>(stashedDrafts);
  const maintenanceBridgeRef = useRef<{
    getCurrentPurgeBatchId: () => number;
    reconcileCleanupStatus: (
      status: DaemonStatusView | null,
      overview: MaintenanceOverviewView | null,
      startedAtBatchId: number,
    ) => void;
    markPurgeBannerDraftDiscarded: (batchId: number) => boolean;
    resetActiveDialog: () => void;
  }>({
    getCurrentPurgeBatchId: () => 0,
    reconcileCleanupStatus: () => {},
    markPurgeBannerDraftDiscarded: () => false,
    resetActiveDialog: () => {},
  });

  // Section C: Sync refs in useLayoutEffect so late async callbacks / event handlers never read
  // stale pre-commit values (especially `presenceGatedRef` on protected mask transitions).
  useLayoutEffect(() => {
    reconnectingRef.current = reconnecting;
  }, [reconnecting]);

  useLayoutEffect(() => {
    presenceRef.current = presence;
  }, [presence]);

  useLayoutEffect(() => {
    accessPolicyRef.current = accessPolicy;
  }, [accessPolicy]);

  useLayoutEffect(() => {
    presenceGatedRef.current = presenceGated;
  }, [presenceGated]);

  useLayoutEffect(() => {
    pageRef.current = page;
  }, [page]);

  useLayoutEffect(() => {
    knownProjectsRef.current = knownProjects;
  }, [knownProjects]);

  useLayoutEffect(() => {
    reviewDraftRef.current = reviewDraft;
    memoryDraftRef.current = memoryDraft;
    conversationDraftRef.current = conversationDraft;
    stashedDraftsRef.current = stashedDrafts;
  }, [reviewDraft, memoryDraft, conversationDraft, stashedDrafts]);

  const resolvedTheme = resolveTheme(themePref, systemDark);

  useEffect(() => {
    document.documentElement.dataset.theme = resolvedTheme;
  }, [resolvedTheme]);

  useEffect(() => {
    if (typeof window === "undefined" || typeof window.matchMedia !== "function") {
      return;
    }
    const mq = window.matchMedia("(prefers-color-scheme: dark)");
    const listener = (e: MediaQueryListEvent) => setSystemDark(e.matches);
    mq.addEventListener("change", listener);
    return () => mq.removeEventListener("change", listener);
  }, []);

  const clearToast = useCallback(() => {
    if (toastTimerRef.current !== null) {
      window.clearTimeout(toastTimerRef.current);
      toastTimerRef.current = null;
    }
    setToast(null);
  }, []);

  const showToast = useCallback(
    (message: string, severity: "success" | "warning" | "error", opts?: ToastOptions) => {
      const effectiveMessage = presenceGatedRef.current ? opts?.neutralWhenMasked : message;
      if (!effectiveMessage) {
        return;
      }
      if (toastTimerRef.current !== null) {
        window.clearTimeout(toastTimerRef.current);
      }
      const id = toastSeqRef.current++;
      setToast({ id, message: effectiveMessage, severity });
      toastTimerRef.current = window.setTimeout(() => {
        setToast((cur) => (cur && cur.id === id ? null : cur));
      }, 5000);
    },
    [],
  );

  useEffect(() => {
    return () => {
      if (toastTimerRef.current !== null) {
        window.clearTimeout(toastTimerRef.current);
      }
    };
  }, []);

  /**
   * Immediately activate the protected screen mask, bump `maskEpochRef` to invalidate any
   * in-flight pre-mask metadata responses, and purge all title-bearing cross-page UI state
   * (toast, confirm nav dialog, batch results). Drafts stay safely in App memory (Blocking #6/#8,
   * Round 3 Blocking #4b: ALWAYS bumps `maskEpochRef` even when already masked!).
   */
  const activateMask = useCallback(
    (opts: { clearPresence?: boolean; preserveNeutralToast?: boolean } = {}) => {
      maskEpochRef.current += 1;
      setMaskActivationSeq((n) => n + 1);
      presenceGatedRef.current = true;
      setPresenceGated(true);
      if (opts.clearPresence) {
        const unverified: PresenceStatusView = {
          verified: false,
          expires_at: null,
          remaining_ms: 0,
        };
        presenceRef.current = unverified;
        setPresence(unverified);
      }
      if (!opts.preserveNeutralToast) {
        clearToast();
      }
      setPendingNavAction(null);
      setBatchResult(null);
      setBatchResultTitles(new Map());
      // §14.6, §14.7: Wipe search query, search results, and jump history immediately on mask so
      // zero query text, titles, or session targets survive while gated.
      setSearchState(createInitialSearchState());
      setBackStack([]);
      setConversationTarget(null);
      setMemoryTarget(null);
      setReviewRestore(null);
      setMemoryRestore(null);
      setConversationRestore(null);
    },
    [clearToast],
  );

  // Blocking #4b: Even when already masked, receiving `presence_required` MUST increment
  // `maskEpochRef` so any earlier in-flight metadata/presence response is discarded, while
  // preserving an already-displayed neutral masked toast.
  const handlePresenceRequired = useCallback(() => {
    activateMask({
      clearPresence: true,
      preserveNeutralToast: presenceGatedRef.current,
    });
  }, [activateMask]);

  // Blocking #4a: Single central presence_required wrapper over every transport method.
  // Handler is wired in useLayoutEffect so it is live before any child effect or transport call.
  const guardedTransportHandle = useMemo(
    () => createPresenceGuardedTransport(transport),
    [transport],
  );
  const guardedTransport = guardedTransportHandle.transport;

  useLayoutEffect(() => {
    guardedTransportHandle.setOnPresenceRequired(handlePresenceRequired);
    guardedTransportHandle.setContentVersionGetter(() => contentVersionRef.current);
    return () => {
      guardedTransportHandle.setOnPresenceRequired(null);
      guardedTransportHandle.setContentVersionGetter(null);
    };
  }, [guardedTransportHandle, handlePresenceRequired]);

  // Single shared helper to apply a fresh DaemonStatusView consistently across both
  // `fetchConnectedMetadata` and `refreshDaemonStatusAuthoritative` (§20.3):
  // - Reconciles cleanup completion for any purge batch settled before this status read started.
  // - Resets SearchPage's projectFilter to "all" if the selected project no longer exists.
  const applyDaemonStatus = useCallback(
    (
      st: DaemonStatusView,
      opts: {
        emitSeqRefresh: boolean;
        forceRefresh?: boolean;
        masked: boolean;
        startedAtPurgeBatchId: number;
        reconcileCleanup?: boolean;
      },
    ) => {
      setDaemonStatus(st);
      knownProjectsRef.current = st.projects;
      setKnownProjects(st.projects);
      if (opts.reconcileCleanup !== false) {
        maintenanceBridgeRef.current.reconcileCleanupStatus(st, null, opts.startedAtPurgeBatchId);
      }
      setSearchState((prev) => {
        if (
          prev.projectFilter !== "all" &&
          prev.projectFilter !== "global" &&
          !st.projects.some((p) => p.project_id === prev.projectFilter)
        ) {
          return { ...prev, projectFilter: "all" };
        }
        return prev;
      });
      const prevSeq = lastSeqRef.current;
      lastSeqRef.current = st.latest_seq;
      if (opts.masked) {
        // Keep daemonStatus for Settings counts (non-protected), but never expose pendingTotal
        // badge or trigger protected content refreshes while masked.
        return;
      }
      setPendingTotal(st.pending_reviews);
      if (
        opts.forceRefresh ||
        (opts.emitSeqRefresh && prevSeq !== null && st.latest_seq !== prevSeq)
      ) {
        setRefreshToken((n) => n + 1);
      }
    },
    [],
  );

  // Single shared helper when `daemonStatus()` cannot be read: withdraw status-dependent
  // `purge_cleanup_pending` reminders without claiming cleanup is complete (§20.3).
  const handleDaemonStatusReadFailure = useCallback(() => {
    setDaemonStatus(null);
  }, []);

  // Single ordering gate shared by `fetchConnectedMetadata` and `refreshDaemonStatusAuthoritative`:
  // any daemonStatus read older than the latest applied seq is ignored (success or failure) and
  // returns the currently effective status instead (§20.3).
  const commitDaemonStatusResult = useCallback(
    (
      reqSeq: number,
      outcome: { ok: true; status: DaemonStatusView } | { ok: false },
      opts: {
        emitSeqRefresh: boolean;
        forceRefresh?: boolean;
        masked: boolean;
        startedAtPurgeBatchId: number;
        reconcileCleanup?: boolean;
      },
    ): DaemonStatusView | null => {
      if (reqSeq < daemonStatusAppliedSeqRef.current) {
        return appliedDaemonStatusRef.current;
      }
      daemonStatusAppliedSeqRef.current = reqSeq;
      if (outcome.ok) {
        appliedDaemonStatusRef.current = outcome.status;
        applyDaemonStatus(outcome.status, opts);
        return outcome.status;
      }
      appliedDaemonStatusRef.current = null;
      handleDaemonStatusReadFailure();
      return null;
    },
    [applyDaemonStatus, handleDaemonStatusReadFailure],
  );

  const fetchConnectedMetadata = useCallback(
    async (
      opts: { emitSeqRefresh?: boolean; forceRefresh?: boolean; reconcileCleanup?: boolean } = {},
    ) => {
      const epochAtStart = maskEpochRef.current;
      const contentVerAtStart = contentVersionRef.current;
      const purgeBatchAtStart = maintenanceBridgeRef.current.getCurrentPurgeBatchId();
      const statusReqSeq = ++daemonStatusReqSeqRef.current;

      const [presRes, policyRes, statusRes] = await Promise.allSettled([
        guardedTransport.presenceStatus(),
        guardedTransport.accessPolicy(),
        guardedTransport.daemonStatus(),
      ]);

      // Discard stale responses if masking, end-verification, or a purge happened while in flight (#6, #4b, §20.3).
      if (epochAtStart !== maskEpochRef.current || contentVerAtStart !== contentVersionRef.current) {
        return [];
      }

      const rejectedErrors = [presRes, policyRes, statusRes]
        .filter((r): r is PromiseRejectedResult => r.status === "rejected")
        .map((r) => toReadError(r.reason));

      if (rejectedErrors.some((e) => e.kind === "presence_required")) {
        handlePresenceRequired();
        return rejectedErrors;
      }

      let nextPolicy = accessPolicyRef.current;
      if (policyRes.status === "fulfilled") {
        nextPolicy = policyRes.value;
        accessPolicyRef.current = policyRes.value;
        setAccessPolicy(policyRes.value);
        setAccessPolicyFailed(false);
      } else {
        setAccessPolicyFailed(true);
      }

      let nextPresence = presenceRef.current;
      if (presRes.status === "fulfilled") {
        nextPresence = presRes.value;
        presenceRef.current = presRes.value;
        setPresence(presRes.value);
      } else if (nextPolicy?.require_terminal) {
        // Fail closed when presence status cannot be read under require_terminal (#6).
        nextPresence = { verified: false, expires_at: null, remaining_ms: 0 };
        presenceRef.current = nextPresence;
        setPresence(nextPresence);
      }

      const expiredNow =
        nextPresence.verified &&
        nextPresence.expires_at !== null &&
        nextPresence.expires_at <= Date.now();
      if (expiredNow) {
        nextPresence = { verified: false, expires_at: null, remaining_ms: 0 };
        presenceRef.current = nextPresence;
        setPresence(nextPresence);
      }

      const gated = Boolean(nextPolicy?.require_terminal && !nextPresence.verified);
      if (gated) {
        if (!presenceGatedRef.current) {
          activateMask();
        }
        commitDaemonStatusResult(
          statusReqSeq,
          statusRes.status === "fulfilled"
            ? { ok: true, status: statusRes.value }
            : { ok: false },
          {
            emitSeqRefresh: false,
            masked: true,
            startedAtPurgeBatchId: purgeBatchAtStart,
            reconcileCleanup: opts.reconcileCleanup,
          },
        );
        return rejectedErrors;
      }

      presenceGatedRef.current = false;
      setPresenceGated(false);

      // An outdated read is dropped, but a forced refresh was still asked for.
      const isStatusOutdated = statusReqSeq < daemonStatusAppliedSeqRef.current;
      commitDaemonStatusResult(
        statusReqSeq,
        statusRes.status === "fulfilled"
          ? { ok: true, status: statusRes.value }
          : { ok: false },
        {
          emitSeqRefresh: opts.emitSeqRefresh === true,
          forceRefresh: opts.forceRefresh === true,
          masked: false,
          startedAtPurgeBatchId: purgeBatchAtStart,
          reconcileCleanup: opts.reconcileCleanup,
        },
      );
      if (opts.forceRefresh && (statusRes.status === "rejected" || isStatusOutdated)) {
        setRefreshToken((n) => n + 1);
      }

      return rejectedErrors;
    },
    [activateMask, commitDaemonStatusResult, guardedTransport, handlePresenceRequired],
  );

  // Re-check connectionStatus() whenever any read/refresh hits a connection or protocol error (A5, #11).
  const probeConnection = useCallback(async () => {
    if (connProbeInFlightRef.current) {
      return;
    }
    connProbeInFlightRef.current = true;
    setReconnectingBusy(true);
    try {
      const nextConn = await guardedTransport.connectionStatus();
      if (nextConn.state === "connected") {
        const wasReconnecting = reconnectingRef.current;
        wasConnectedRef.current = true;
        setConnection(nextConn);
        setReconnecting(false);
        if (wasReconnecting) {
          // Unified open-dialog reset after ordinary `daemon_unavailable` reconnect (§20.3).
          maintenanceBridgeRef.current.resetActiveDialog();
        }
        await fetchConnectedMetadata({
          emitSeqRefresh: false,
          forceRefresh: wasReconnecting,
        });
        // Always signal recovery so any page whose last load failed retries immediately,
        // even if `reconnecting` was never entered (Blocking #11).
        setReconnectToken((n) => n + 1);
      } else if (nextConn.state === "daemon_unavailable" && wasConnectedRef.current) {
        setReconnecting(true);
      } else {
        setReconnecting(false);
        setConnection(nextConn);
      }
    } catch (rawErr) {
      const err = toReadError(rawErr);
      if (wasConnectedRef.current && err.kind === "daemon_unavailable") {
        setReconnecting(true);
      } else {
        setReconnecting(false);
        setConnection({
          state:
            err.kind === "client_outdated" ||
            err.kind === "daemon_outdated" ||
            err.kind === "not_installed"
              ? err.kind
              : "daemon_unavailable",
          data_dir: "",
          is_default_dir: true,
          client_version: "0.1.0-alpha.0",
          client_rpc_version: 1,
          daemon_version: null,
          daemon_rpc_version: null,
          store_schema_version: null,
          message: err.message,
        });
      }
    } finally {
      connProbeInFlightRef.current = false;
      setReconnectingBusy(false);
    }
  }, [fetchConnectedMetadata, guardedTransport]);

  const handleConnectionIssue = useCallback(
    (err: AppError) => {
      if (!isConnectionOrProtocolError(err)) {
        return;
      }
      void probeConnection();
    },
    [probeConnection],
  );

  const syncMetadata = useCallback(
    async (opts: { emitSeqRefresh?: boolean } = {}) => {
      if (reconnectingRef.current) {
        await probeConnection();
        return;
      }

      const rejectedErrors = await fetchConnectedMetadata({
        emitSeqRefresh: opts.emitSeqRefresh,
      });

      const connErr = rejectedErrors.find((e) => isConnectionOrProtocolError(e));
      if (connErr) {
        await probeConnection();
      } else if (rejectedErrors.length === 0) {
        // Also let any previously failed page recover on focus/poll even if seq didn't change (#11).
        setReconnectToken((n) => n + 1);
      }
    },
    [fetchConnectedMetadata, probeConnection],
  );

  const bootstrap = useCallback(async () => {
    setConnecting(true);
    try {
      const [savedTheme, conn] = await Promise.all([
        guardedTransport.getThemePreference().catch((): ThemePreference => "system"),
        guardedTransport.connectionStatus(),
      ]);
      setThemePref(savedTheme);

      if (conn.state === "connected") {
        wasConnectedRef.current = true;
        // Fetch access policy, presence status, and initial daemon_seq BEFORE revealing protected
        // pages so (1) masked startup never briefly mounts protected views, and (2) `lastSeqRef`,
        // `accessPolicyRef`, and `presenceRef` are always populated before child pages mount (Section C).
        const rejectedErrors = await fetchConnectedMetadata({
          emitSeqRefresh: false,
          reconcileCleanup: false,
        });
        setConnection(conn);
        setReconnecting(false);
        const connErr = rejectedErrors.find((e) => isConnectionOrProtocolError(e));
        if (connErr) {
          await probeConnection();
        }
      } else {
        setConnection(conn);
        setReconnecting(false);
      }
    } catch (rawErr) {
      const err = toReadError(rawErr);
      setConnection({
        state: "daemon_unavailable",
        data_dir: "",
        is_default_dir: true,
        client_version: "0.1.0-alpha.0",
        client_rpc_version: 1,
        daemon_version: null,
        daemon_rpc_version: null,
        store_schema_version: null,
        message: err.message,
      });
    } finally {
      setConnecting(false);
    }
  }, [fetchConnectedMetadata, guardedTransport, probeConnection]);

  useEffect(() => {
    let cancelled = false;
    void Promise.resolve().then(() => {
      if (!cancelled) {
        void bootstrap();
      }
    });
    return () => {
      cancelled = true;
    };
  }, [bootstrap]);

  // Visible-only 15-second + focus/visibilitychange polling (§4, §12.4, A5, Blocking #6).
  // Attached in useLayoutEffect so focus/visibility events right after commit are never missed (Section C).
  useLayoutEffect(() => {
    if (connection?.state !== "connected") {
      return;
    }

    const checkExpiryBeforeReveal = () => {
      const pol = accessPolicyRef.current;
      const pres = presenceRef.current;
      if (
        pol?.require_terminal &&
        pres.verified &&
        pres.expires_at !== null &&
        pres.expires_at <= Date.now()
      ) {
        activateMask({ clearPresence: true });
      }
    };

    const pollIfVisible = () => {
      if (document.visibilityState === "visible") {
        checkExpiryBeforeReveal();
        void syncMetadata({ emitSeqRefresh: true });
        if (pageRef.current === "settings") {
          setSettingsPollTick((n) => n + 1);
        }
      }
    };

    const intervalId = window.setInterval(pollIfVisible, POLL_INTERVAL_MS);
    const onVisChange = () => {
      if (document.visibilityState === "hidden") {
        // Mask immediately while hidden under require_terminal so waking/resuming never flashes
        // protected content before re-checking verification (§12.4, Blocking #6).
        if (accessPolicyRef.current?.require_terminal && !presenceGatedRef.current) {
          activateMask();
        }
        return;
      }
      if (document.visibilityState === "visible") {
        if (accessPolicyRef.current?.require_terminal && !presenceGatedRef.current) {
          activateMask();
        } else {
          checkExpiryBeforeReveal();
        }
        void syncMetadata({ emitSeqRefresh: true });
        if (pageRef.current === "settings") {
          setSettingsFocusTick((n) => n + 1);
        }
      }
    };
    const onFocus = () => {
      if (document.visibilityState === "visible") {
        checkExpiryBeforeReveal();
        void syncMetadata({ emitSeqRefresh: true });
        if (pageRef.current === "settings") {
          setSettingsFocusTick((n) => n + 1);
        }
      }
    };

    document.addEventListener("visibilitychange", onVisChange);
    window.addEventListener("focus", onFocus);

    return () => {
      window.clearInterval(intervalId);
      document.removeEventListener("visibilitychange", onVisChange);
      window.removeEventListener("focus", onFocus);
    };
  }, [activateMask, connection?.state, syncMetadata]);

  // Promptly mask at exact `presence.expires_at` AND keep remaining time display updated (#6).
  useEffect(() => {
    if (!presence.verified || connection?.state !== "connected") {
      return;
    }

    const checkPresenceNow = async (epochAtStart: number) => {
      try {
        const next = await guardedTransport.presenceStatus();
        if (epochAtStart !== maskEpochRef.current) {
          return;
        }
        presenceRef.current = next;
        setPresence(next);
        if (accessPolicyRef.current?.require_terminal && !next.verified) {
          activateMask();
        }
      } catch (rawErr) {
        if (epochAtStart !== maskEpochRef.current) {
          return;
        }
        const err = toReadError(rawErr);
        if (accessPolicyRef.current?.require_terminal) {
          activateMask({ clearPresence: true });
        }
        if (isConnectionOrProtocolError(err)) {
          void probeConnection();
        }
      }
    };

    let expiryTimerId: number | null = null;
    if (presence.expires_at !== null) {
      const delayMs = Math.max(0, presence.expires_at - Date.now());
      expiryTimerId = window.setTimeout(() => {
        if (accessPolicyRef.current?.require_terminal) {
          activateMask({ clearPresence: true });
        } else {
          const unverified: PresenceStatusView = {
            verified: false,
            expires_at: null,
            remaining_ms: 0,
          };
          presenceRef.current = unverified;
          setPresence(unverified);
        }
        void checkPresenceNow(maskEpochRef.current);
      }, delayMs);
    }

    const tickId = window.setInterval(() => {
      void checkPresenceNow(maskEpochRef.current);
    }, PRESENCE_TICK_MS);

    return () => {
      if (expiryTimerId !== null) {
        window.clearTimeout(expiryTimerId);
      }
      window.clearInterval(tickId);
    };
  }, [activateMask, connection?.state, guardedTransport, presence.expires_at, presence.verified, probeConnection]);

  const handleChangeTheme = async (next: ThemePreference) => {
    if (themeBusy) return;
    setThemeBusy(true);
    try {
      const saved = await guardedTransport.setThemePreference(next);
      setThemePref(saved);
    } catch (rawErr) {
      showToast(presentAppError(toReadError(rawErr)).body, "error");
    } finally {
      setThemeBusy(false);
    }
  };

  const handleQuickFlipTheme = () => {
    void handleChangeTheme(resolvedTheme === "dark" ? "light" : "dark");
  };

  const handleConsumeFocusMemoryId = useCallback(() => {
    setFocusPendingMemoryId(null);
  }, []);

  const handleConsumeMemoryTarget = useCallback(() => {
    setMemoryTarget(null);
  }, []);

  const handleConsumeConversationTarget = useCallback(() => {
    setConversationTarget(null);
  }, []);

  const handleConsumeReviewRestore = useCallback(() => {
    setReviewRestore(null);
  }, []);

  const handleConsumeMemoryRestore = useCallback(() => {
    setMemoryRestore(null);
  }, []);

  const handleConsumeConversationRestore = useCallback(() => {
    setConversationRestore(null);
  }, []);

  const handlePendingTotalChange = useCallback((total: number) => {
    if (!presenceGatedRef.current) {
      setPendingTotal(total);
    }
  }, []);

  const handleMutationComplete = useCallback(() => {
    void syncMetadata({ emitSeqRefresh: false });
    // Also bump refreshToken so other pages (PendingReviews, Memories, Conversations) reflect
    // cross-page mutations cleanly (§14.5).
    setRefreshToken((n) => n + 1);
  }, [syncMetadata]);

  const handleOutcomeUnknown = useCallback((msg: string) => {
    setUnknownBanner(msg);
  }, []);

  // §15.6.7: Single App-level entry point to drop confirmed-missing events/sessions from the
  // preserved search result cache, and ignore late updates after leaving SearchPage.
  const handleTargetConfirmedGone = useCallback((target: SearchGoneTarget) => {
    setSearchState((prev) => pruneGoneFromSearchState(prev, target));
  }, []);

  const handleSearchStateChange = useCallback(
    (updater: SearchPageState | ((prev: SearchPageState) => SearchPageState)) => {
      if (presenceGatedRef.current || pageRef.current !== "search") {
        return;
      }
      setSearchState(updater);
    },
    [],
  );

  const pushBackEntry = useCallback((entry: BackEntry) => {
    setBackStack((prev) => [...prev, entry]);
  }, []);

  const handleJumpToPendingFromMemories = useCallback(
    (memoryId: string, returnState?: MemoryReturnState) => {
      if (mutationBusy) return;
      if (returnState) {
        pushBackEntry({ page: "memories", state: returnState });
      }
      setReviewRestore(null);
      setFocusPendingMemoryId(memoryId);
      setPage("review");
    },
    [mutationBusy, pushBackEntry],
  );

  const handleJumpToPendingFromConversations = useCallback(
    (memoryId: string, returnState: ConversationReturnState) => {
      if (mutationBusy) return;
      pushBackEntry({ page: "conversations", state: returnState });
      setReviewRestore(null);
      setFocusPendingMemoryId(memoryId);
      setPage("review");
    },
    [mutationBusy, pushBackEntry],
  );

  const handleJumpToPendingFromSearch = useCallback(
    (memoryId: string, scrollTop: number) => {
      if (mutationBusy) return;
      pushBackEntry({ page: "search", scrollTop });
      setReviewRestore(null);
      setFocusPendingMemoryId(memoryId);
      setPage("review");
    },
    [mutationBusy, pushBackEntry],
  );

  const handleJumpToMemoryFromConversations = useCallback(
    (target: MemoryTarget, returnState: ConversationReturnState) => {
      if (mutationBusy) return;
      pushBackEntry({ page: "conversations", state: returnState });
      setMemoryRestore(null);
      setMemoryTarget(target);
      setPage("memories");
    },
    [mutationBusy, pushBackEntry],
  );

  const handleJumpToMemoryFromSearch = useCallback(
    (target: MemoryTarget, scrollTop: number) => {
      if (mutationBusy) return;
      pushBackEntry({ page: "search", scrollTop });
      setMemoryRestore(null);
      setMemoryTarget(target);
      setPage("memories");
    },
    [mutationBusy, pushBackEntry],
  );

  const handleOpenConversationFromReview = useCallback(
    (target: ConversationTarget, returnState: ReviewReturnState) => {
      if (mutationBusy) return;
      pushBackEntry({ page: "review", state: returnState });
      setConversationRestore(null);
      setConversationTarget(target);
      setPage("conversations");
    },
    [mutationBusy, pushBackEntry],
  );

  const handleOpenConversationFromMemories = useCallback(
    (target: ConversationTarget, returnState: MemoryReturnState) => {
      if (mutationBusy) return;
      pushBackEntry({ page: "memories", state: returnState });
      setConversationRestore(null);
      setConversationTarget(target);
      setPage("conversations");
    },
    [mutationBusy, pushBackEntry],
  );

  const handleOpenConversationFromSearch = useCallback(
    (target: ConversationTarget, scrollTop: number) => {
      if (mutationBusy) return;
      pushBackEntry({ page: "search", scrollTop });
      setConversationRestore(null);
      setConversationTarget(target);
      setPage("conversations");
    },
    [mutationBusy, pushBackEntry],
  );

  const handleBatchResultChange = useCallback(
    (result: BatchOperationResult | null, titles?: ReadonlyMap<string, string>) => {
      if (presenceGatedRef.current) {
        setBatchResult(null);
        setBatchResultTitles(new Map());
        return;
      }
      setBatchResult(result);
      if (titles) {
        setBatchResultTitles(titles);
      } else if (result === null) {
        setBatchResultTitles(new Map());
      }
    },
    [],
  );

  const handleConsumeReviewInitialBackgroundOnly = useCallback(() => {
    setReviewInitialBackgroundOnly(false);
  }, []);

  const handleVerifyPresence = async () => {
    if (presenceBusy) return;
    setPresenceBusy(true);
    setPresenceGateError(null);
    const epochAtStart = maskEpochRef.current;
    try {
      const wasGated = presenceGatedRef.current;
      const status = await guardedTransport.verifyPresence();
      if (epochAtStart !== maskEpochRef.current) {
        return;
      }
      presenceRef.current = status;
      setPresence(status);
      if (status.verified) {
        // Round 4 NB #1 (V2): Advance maskEpochRef on successful verification so any earlier
        // in-flight `fetchConnectedMetadata` / `presenceStatus` poll that observed `verified: false`
        // is discarded instead of re-masking the freshly verified screen. Reads triggered AFTER
        // this unmask capture the new epoch and are not affected.
        maskEpochRef.current += 1;
        presenceGatedRef.current = false;
        setPresenceGated(false);
        if (!wasGated) {
          setRefreshToken((n) => n + 1);
        }
        showToast("已通过身份验证，5 分钟内继续改动无需重复验证。", "success");
      }
    } catch (rawErr) {
      const err = toReadError(rawErr);
      if (isConnectionOrProtocolError(err)) {
        void probeConnection();
      }
      const presented = presentAppError(err);
      setPresenceGateError(presented.body);
      showToast(presented.body, err.kind === "presence_cancelled" ? "warning" : "error", {
        neutralWhenMasked: presented.body,
      });
    } finally {
      setPresenceBusy(false);
    }
  };

  const handleEndVerification = async () => {
    if (presenceBusy) return;
    setPresenceBusy(true);
    // Synchronously bump maskEpochRef and mask protected screens BEFORE awaiting IPC so any
    // in-flight metadata/read request from before this click is immediately invalidated (#6).
    if (accessPolicyRef.current?.require_terminal) {
      activateMask({ clearPresence: true });
    } else {
      maskEpochRef.current += 1;
      const unverified: PresenceStatusView = {
        verified: false,
        expires_at: null,
        remaining_ms: 0,
      };
      presenceRef.current = unverified;
      setPresence(unverified);
    }
    try {
      await guardedTransport.endVerification();
      const status = await guardedTransport.presenceStatus();
      presenceRef.current = status;
      setPresence(status);
      if (accessPolicyRef.current?.require_terminal && !status.verified) {
        if (!presenceGatedRef.current) {
          activateMask();
        }
      }
      showToast("已结束验证状态。", "success", {
        neutralWhenMasked: "已结束验证状态。",
      });
    } catch (rawErr) {
      const body = presentAppError(toReadError(rawErr)).body;
      showToast(body, "error", { neutralWhenMasked: body });
    } finally {
      setPresenceBusy(false);
    }
  };

  const handlePresenceSidebarClick = () => {
    if (presence.verified) {
      void handleEndVerification();
    } else {
      void handleVerifyPresence();
    }
  };

  // Single source of truth for unsaved-edit dirty status (Blocking #8).
  const reviewDirty = Boolean(
    reviewDraft && isDraftDirty(reviewDraft.draft, reviewDraft.baseline),
  );
  const memoryDirty = Boolean(
    memoryDraft && isDraftDirty(memoryDraft.draft, memoryDraft.baseline),
  );
  const conversationDirty = Boolean(
    conversationDraft && isDraftDirty(conversationDraft.draft, conversationDraft.baseline),
  );
  const activePageDirty =
    (page === "review" && reviewDirty) ||
    (page === "memories" && memoryDirty) ||
    (page === "conversations" && conversationDirty);

  // B16: Read `backStack` directly instead of calling sibling setStates inside a setBackStack updater.
  const performGoBack = useCallback(() => {
    if (backStack.length === 0) return;
    const entry = backStack[backStack.length - 1]!;
    setBackStack((prev) => (prev.length > 0 ? prev.slice(0, -1) : prev));

    setFocusPendingMemoryId(null);
    setMemoryTarget(null);
    setConversationTarget(null);
    setReviewRestore(null);
    setMemoryRestore(null);
    setConversationRestore(null);

    if (entry.page === "review") {
      setReviewRestore(entry.state);
      setPage("review");
    } else if (entry.page === "memories") {
      setMemoryRestore(entry.state);
      setPage("memories");
    } else if (entry.page === "conversations") {
      setConversationRestore(entry.state);
      setPage("conversations");
    } else if (entry.page === "search") {
      setSearchState((cur) => ({ ...cur, scrollTop: entry.scrollTop }));
      setPage("search");
    }
  }, [backStack]);

  const handleGoBack = () => {
    if (backStack.length === 0 || mutationBusy) return;
    if (activePageDirty && !presenceGated) {
      setPendingNavAction({ kind: "back" });
      return;
    }
    if (page === "review" && !reviewDirty) setReviewDraft(null);
    if (page === "memories" && !memoryDirty) setMemoryDraft(null);
    if (page === "conversations" && !conversationDirty) setConversationDraft(null);
    performGoBack();
  };

  const handleSelectPage = (target: AppPage) => {
    if (target === page || mutationBusy) return;
    // While masked, switching to Settings and back must NEVER wipe in-memory drafts (#8).
    if (presenceGated) {
      setPage(target);
      return;
    }
    if (activePageDirty) {
      setPendingNavAction({ kind: "page", target });
      return;
    }
    // Only an untouched editor on the page being left is closed.
    if (page === "review" && !reviewDirty) {
      setReviewDraft(null);
    }
    if (page === "memories" && !memoryDirty) {
      setMemoryDraft(null);
    }
    if (page === "conversations" && !conversationDirty) {
      setConversationDraft(null);
    }
    // Top-level sidebar navigation starts a fresh context (clears return stack).
    setBackStack([]);
    setPage(target);
  };

  const handleRefreshStatus = async () => {
    setStatusRefreshing(true);
    try {
      await syncMetadata({ emitSeqRefresh: true });
    } finally {
      setStatusRefreshing(false);
    }
  };

  const refreshDaemonStatusAuthoritative = useCallback(async (): Promise<DaemonStatusView | null> => {
    const epochAtStart = maskEpochRef.current;
    const contentVerAtStart = contentVersionRef.current;
    const purgeBatchAtStart = maintenanceBridgeRef.current.getCurrentPurgeBatchId();
    const statusReqSeq = ++daemonStatusReqSeqRef.current;
    try {
      const st = await guardedTransport.daemonStatus();
      if (
        epochAtStart !== maskEpochRef.current ||
        contentVerAtStart !== contentVersionRef.current
      ) {
        // The last applied status predates the mask or purge, so it answers nothing here.
        return null;
      }
      return commitDaemonStatusResult(
        statusReqSeq,
        { ok: true, status: st },
        {
          emitSeqRefresh: true,
          masked: presenceGatedRef.current,
          startedAtPurgeBatchId: purgeBatchAtStart,
        },
      );
    } catch (rawErr) {
      if (
        epochAtStart !== maskEpochRef.current ||
        contentVerAtStart !== contentVersionRef.current
      ) {
        // The last applied status predates the mask or purge, so it answers nothing here.
        return null;
      }
      const err = toReadError(rawErr);
      if (isConnectionOrProtocolError(err)) {
        void probeConnection();
      }
      return commitDaemonStatusResult(
        statusReqSeq,
        { ok: false },
        {
          emitSeqRefresh: true,
          masked: presenceGatedRef.current,
          startedAtPurgeBatchId: purgeBatchAtStart,
        },
      );
    }
  }, [commitDaemonStatusResult, guardedTransport, probeConnection]);

  // Fix #6: When `contentVersion` advances (pages remounted after a purge), if focus was dropped
  // onto `document.body` (e.g., old trigger button unmounted), move focus into the list without
  // stealing focus if the user is already focused on another live control (banner, Settings, etc.).
  useEffect(() => {
    if (contentVersion === 0) return;
    const active = document.activeElement;
    const focusLost =
      !active ||
      active === document.body ||
      active === document.documentElement ||
      !active.isConnected;
    if (!focusLost) return;
    focusFallbackControl();
  }, [contentVersion]);

  const verifyStashedDraftEntry = useCallback(
    async (entry: StashedDraftEntry) => {
      const versionAtStart = contentVersionRef.current;
      try {
        const res = await guardedTransport.memoryDetail({
          memory_id: entry.draft.memoryId,
          version_id: null,
        });
        if (versionAtStart !== contentVersionRef.current) {
          return;
        }
        // Only apply if this stashed entry is still present
        if (!stashedDraftsRef.current.some((e) => e.id === entry.id)) {
          return;
        }
        if (res.outcome === "not_found") {
          setStashedDrafts((prev) => prev.filter((e) => e.id !== entry.id));
          const markedBanner = maintenanceBridgeRef.current.markPurgeBannerDraftDiscarded(
            entry.batchId,
          );
          if (!markedBanner) {
            const msg = "与这次删除相关的未保存修改草稿对应的记忆已不在库里，未保存修改草稿已丢弃。";
            showToast(msg, "warning", { neutralWhenMasked: msg });
          }
          return;
        }

        // Memory is still in the store -> restore the stashed draft untouched. If the user has
        // started another edit in that slot, keep this one stashed instead of dropping either.
        const slotRef =
          entry.slot === "review"
            ? reviewDraftRef
            : entry.slot === "memory"
              ? memoryDraftRef
              : conversationDraftRef;
        if (slotRef.current !== null) {
          setStashedDrafts((prev) =>
            prev.map((e) =>
              e.id === entry.id
                ? {
                    ...e,
                    status: "error",
                    errorMessage: "那一页正在修改另一条，先保存或放弃它，再点重试",
                  }
                : e,
            ),
          );
          return;
        }
        setStashedDrafts((prev) => prev.filter((e) => e.id !== entry.id));
        if (entry.slot === "review") {
          reviewDraftRef.current = entry.draft;
          setReviewDraft(entry.draft);
          setFocusPendingMemoryId(entry.draft.memoryId);
        } else if (entry.slot === "memory") {
          memoryDraftRef.current = entry.draft;
          setMemoryDraft(entry.draft);
          if (pageRef.current === "memories") {
            setMemoryTarget({ memoryId: entry.draft.memoryId, versionId: null });
          }
        } else {
          conversationDraftRef.current = entry.draft;
          setConversationDraft(entry.draft);
        }
      } catch (rawErr) {
        if (versionAtStart !== contentVersionRef.current) {
          return;
        }
        const err = toReadError(rawErr);
        if (err.kind === "presence_required") {
          setStashedDrafts((prev) =>
            prev.map((e) =>
              e.id === entry.id ? { ...e, status: "waiting_unmask", errorMessage: null } : e,
            ),
          );
          return;
        }
        if (isConnectionOrProtocolError(err)) {
          handleConnectionIssue(err);
        }
        setStashedDrafts((prev) =>
          prev.map((e) =>
            e.id === entry.id
              ? { ...e, status: "error", errorMessage: presentAppError(err).body }
              : e,
          ),
        );
      }
    },
    [guardedTransport, handleConnectionIssue, showToast],
  );

  const handleRetryStashedDrafts = useCallback(() => {
    const failed = stashedDraftsRef.current.filter((e) => e.status === "error");
    if (failed.length === 0) return;
    setStashedDrafts((prev) =>
      prev.map((e) =>
        e.status === "error" ? { ...e, status: "verifying", errorMessage: null } : e,
      ),
    );
    for (const entry of failed) {
      void verifyStashedDraftEntry({ ...entry, status: "verifying", errorMessage: null });
    }
  }, [verifyStashedDraftEntry]);

  // Unified post-purge invalidation (§20.3, §20.6):
  // - Bump `contentVersion` so PendingReviews, Memories, Conversations, Search, and open dialogs
  //   remount cleanly and every pre-purge in-flight content read is discarded centrally.
  // - Clear selection/restore targets, backStack, batch results, toasts, and search hits
  //   (preserving query text with 「内容有变，请重新搜索」) and remove the whole merged project group.
  // - Discard confirmed-deleted drafts, keep confirmed-unaffected drafts, and stash uncertain drafts
  //   to verify via `memoryDetail` instead of discarding them silently.
  const handlePurgeSettled = useCallback(
    (payload: PurgeSettledPayload): { discardedDraftCount: number } => {
      contentVersionRef.current += 1;
      setContentVersion((v) => v + 1);
      // Unified open-dialog reset whenever contentVersion advances (§20.3).
      maintenanceBridgeRef.current.resetActiveDialog();

      setFocusPendingMemoryId(null);
      setMemoryTarget(null);
      setConversationTarget(null);
      setReviewRestore(null);
      setMemoryRestore(null);
      setConversationRestore(null);
      setBackStack([]);
      setBatchResult(null);
      setBatchResultTitles(new Map());
      setPendingNavAction(null);
      clearToast();

      let purgedProjectIds: Set<string> | "all" | null = null;
      if (payload.target.kind === "project") {
        const currentProjects = knownProjectsRef.current ?? [];
        const group = collectPurgedProjectIds(
          currentProjects,
          payload.target.id,
          payload.planProjectIds,
        );
        const scopeIncomplete = !payload.planKnown || payload.planProjectsTotal > group.size;
        purgedProjectIds = scopeIncomplete ? "all" : group;
        const remaining = scopeIncomplete
          ? []
          : currentProjects.filter((p) => !group.has(p.project_id));
        knownProjectsRef.current = remaining;
        setKnownProjects(remaining);
      }

      setSearchState((prev) => clearSearchResultsAfterPurge(prev, purgedProjectIds));

      const deletedSet = payload.deletedMemoryIds ? new Set(payload.deletedMemoryIds) : null;
      const planDeletedSet = new Set(payload.planDeletedMemoryIds);
      const planTruncated =
        !payload.planKnown ||
        payload.planDeletedMemoriesTotal > payload.planDeletedMemoryIds.length;

      // §20.3: On `purged`, discard strictly by confirmed `deleted_memory_ids`.
      // On `unknown`, NEVER discard directly: stash every possibly affected draft (direct target,
      // preview-listed, or all drafts when the preview was truncated/unknown) and verify by ID.
      const classifyDraft = (draft: SavedEditDraft): "discard" | "stash" | "keep" => {
        if (deletedSet !== null) {
          return deletedSet.has(draft.memoryId) ? "discard" : "keep";
        }
        if (
          planTruncated ||
          (payload.target.kind === "memory" && payload.target.id === draft.memoryId) ||
          planDeletedSet.has(draft.memoryId)
        ) {
          return "stash";
        }
        return "keep";
      };

      let discardedDraftCount = 0;
      const toVerify: StashedDraftEntry[] = [];
      const nextStashed: StashedDraftEntry[] = [];

      // Re-evaluate already-stashed drafts first
      for (const existing of stashedDraftsRef.current) {
        const verdict = classifyDraft(existing.draft);
        if (verdict === "discard") {
          discardedDraftCount += 1;
        } else {
          // Still needs verification at the new contentVersion
          const updated: StashedDraftEntry = {
            ...existing,
            batchId: payload.batchId,
            status: presenceGatedRef.current ? "waiting_unmask" : "verifying",
            errorMessage: null,
          };
          nextStashed.push(updated);
          if (updated.status === "verifying") {
            toVerify.push(updated);
          }
        }
      }

      const inspectActiveSlot = (
        slot: DraftSlot,
        draft: SavedEditDraft | null,
        clearSlot: () => void,
      ) => {
        if (!draft) return;
        const verdict = classifyDraft(draft);
        if (verdict === "discard") {
          clearSlot();
          discardedDraftCount += 1;
        } else if (verdict === "stash") {
          clearSlot();
          const entry: StashedDraftEntry = {
            id: ++stashedSeqRef.current,
            slot,
            draft,
            batchId: payload.batchId,
            status: presenceGatedRef.current ? "waiting_unmask" : "verifying",
            errorMessage: null,
          };
          nextStashed.push(entry);
          if (entry.status === "verifying") {
            toVerify.push(entry);
          }
        }
      };

      inspectActiveSlot("review", reviewDraftRef.current, () => {
        reviewDraftRef.current = null;
        setReviewDraft(null);
      });
      inspectActiveSlot("memory", memoryDraftRef.current, () => {
        memoryDraftRef.current = null;
        setMemoryDraft(null);
      });
      inspectActiveSlot("conversation", conversationDraftRef.current, () => {
        conversationDraftRef.current = null;
        setConversationDraft(null);
      });

      stashedDraftsRef.current = nextStashed;
      setStashedDrafts(nextStashed);

      if (toVerify.length > 0) {
        void Promise.resolve().then(() => {
          for (const entry of toVerify) {
            void verifyStashedDraftEntry(entry);
          }
        });
      }

      return { discardedDraftCount };
    },
    [clearToast, verifyStashedDraftEntry],
  );

  // §18.2: Turning on "看正文前先验证" while unverified immediately masks other pages.
  const handleAccessPolicyUpdated = useCallback(
    (updated: AccessPolicyView) => {
      accessPolicyRef.current = updated;
      setAccessPolicy(updated);
      setAccessPolicyFailed(false);
      if (updated.require_terminal && !presenceRef.current.verified) {
        activateMask();
      } else if (!updated.require_terminal && presenceGatedRef.current) {
        presenceGatedRef.current = false;
        setPresenceGated(false);
      }
    },
    [activateMask],
  );

  const isConnected = connection?.state === "connected";
  const projects = knownProjects ?? [];
  const projectsKnown = knownProjects !== null;

  // When unmasked and connected, verify any drafts that were stashed while masked.
  useEffect(() => {
    if (!isConnected || presenceGated) return;
    const waiting = stashedDraftsRef.current.filter((e) => e.status === "waiting_unmask");
    if (waiting.length === 0) return;
    setStashedDrafts((prev) =>
      prev.map((e) =>
        e.status === "waiting_unmask" ? { ...e, status: "verifying", errorMessage: null } : e,
      ),
    );
    for (const entry of waiting) {
      void verifyStashedDraftEntry({ ...entry, status: "verifying", errorMessage: null });
    }
  }, [isConnected, presenceGated, verifyStashedDraftEntry]);

  const reflect = useReflectData({
    transport: guardedTransport,
    isConnected,
    settingsVisible: page === "settings",
    reflectSectionActive: page === "settings" && settingsSection === "reflect",
    pollTick: settingsPollTick,
    focusTick: settingsFocusTick,
    reconnectToken,
    onMutationBusyChange: setMutationBusy,
    onSettingsMutationComplete: handleMutationComplete,
    onConnectionIssue: handleConnectionIssue,
    onOutcomeUnknown: handleOutcomeUnknown,
    onToast: showToast,
  });

  const handleGoToPendingFromReflect = useCallback(() => {
    setReviewRestore(null);
    setFocusPendingMemoryId(null);
    setReviewInitialBackgroundOnly(true);
    setBackStack([]);
    setPage("review");
  }, []);

  const maintenance = useMaintenance({
    transport: guardedTransport,
    isConnected,
    presenceGated,
    maskActivationSeq,
    reconnectToken,
    onPurgeSettled: handlePurgeSettled,
    onUndoSettled: handleMutationComplete,
    onRefreshDaemonStatus: refreshDaemonStatusAuthoritative,
    onConnectionIssue: handleConnectionIssue,
    onOutcomeUnknown: handleOutcomeUnknown,
    onToast: showToast,
    initialPurgeDialog: initialOptions?.initialPurgeDialog ?? null,
    initialUndoDialog: initialOptions?.initialUndoDialog ?? null,
    initialPurgeBanner: initialOptions?.initialPurgeBanner ?? null,
    initialBackupResult: initialOptions?.initialBackupResult ?? null,
  });

  useLayoutEffect(() => {
    maintenanceBridgeRef.current = {
      getCurrentPurgeBatchId: maintenance.getCurrentPurgeBatchId,
      reconcileCleanupStatus: maintenance.reconcileCleanupStatus,
      markPurgeBannerDraftDiscarded: maintenance.markPurgeBannerDraftDiscarded,
      resetActiveDialog: maintenance.resetActiveDialog,
    };
  }, [
    maintenance.getCurrentPurgeBatchId,
    maintenance.markPurgeBannerDraftDiscarded,
    maintenance.reconcileCleanupStatus,
    maintenance.resetActiveDialog,
  ]);

  const clearDraftSlots = useCallback((slots: readonly DraftSlot[]) => {
    for (const slot of slots) {
      if (slot === "review") {
        reviewDraftRef.current = null;
        setReviewDraft(null);
      } else if (slot === "memory") {
        memoryDraftRef.current = null;
        setMemoryDraft(null);
      } else {
        conversationDraftRef.current = null;
        setConversationDraft(null);
      }
    }
  }, []);

  const executeMaintenanceNavAction = useCallback(
    (
      action:
        | { kind: "retained_memory"; memoryId: string }
        | { kind: "maintenance" }
        | { kind: "undo_pending" }
        | { kind: "restart_purge"; target: PurgeTargetInput },
    ) => {
      if (action.kind === "retained_memory") {
        setMemoryRestore(null);
        setMemoryTarget({ memoryId: action.memoryId, versionId: null });
        setBackStack([]);
        setPage("memories");
      } else if (action.kind === "maintenance") {
        setSettingsSection("maintenance");
        setBackStack([]);
        setPage("settings");
      } else if (action.kind === "undo_pending") {
        setReviewRestore(null);
        setFocusPendingMemoryId(null);
        setBackStack([]);
        setPage("review");
      } else {
        maintenance.openPurgeDialog(action.target);
      }
    },
    [maintenance],
  );

  // Unified unsaved-edit leave guard shared by all 4 maintenance jump/action entry points:
  // 「点保留记忆」「前往备份与维护」「去待审」「重新走一遍删除」.
  // Prompts whenever the current page has unsaved edits OR the destination page's draft would be
  // overwritten, and discards strictly those affected slot(s) upon confirmation.
  const runMaintenanceActionWithDraftGuard = useCallback(
    (
      action:
        | { kind: "retained_memory"; memoryId: string }
        | { kind: "maintenance" }
        | { kind: "undo_pending" }
        | { kind: "restart_purge"; target: PurgeTargetInput },
    ) => {
      if (mutationBusy) return;
      if (action.kind === "retained_memory" && presenceGatedRef.current) return;

      const dirtySlots = new Set<DraftSlot>();
      const untouchedSlots = new Set<DraftSlot>();

      if (!presenceGatedRef.current) {
        if (page === "review") {
          if (reviewDirty) dirtySlots.add("review");
          else if (reviewDraftRef.current) untouchedSlots.add("review");
        } else if (page === "memories") {
          if (memoryDirty) dirtySlots.add("memory");
          else if (memoryDraftRef.current) untouchedSlots.add("memory");
        } else if (page === "conversations") {
          if (conversationDirty) dirtySlots.add("conversation");
          else if (conversationDraftRef.current) untouchedSlots.add("conversation");
        }
      }

      if (action.kind === "retained_memory") {
        const memDraft = memoryDraftRef.current;
        if (memDraft && memDraft.memoryId !== action.memoryId) {
          if (memoryDirty) dirtySlots.add("memory");
          else untouchedSlots.add("memory");
        }
      } else if (action.kind === "restart_purge" && action.target.kind === "memory") {
        if (reviewDirty && reviewDraftRef.current?.memoryId === action.target.id) {
          dirtySlots.add("review");
        }
        if (memoryDirty && memoryDraftRef.current?.memoryId === action.target.id) {
          dirtySlots.add("memory");
        }
        if (conversationDirty && conversationDraftRef.current?.memoryId === action.target.id) {
          dirtySlots.add("conversation");
        }
      }

      if (dirtySlots.size > 0) {
        setPendingNavAction({ ...action, clearSlots: Array.from(dirtySlots) });
        return;
      }

      if (untouchedSlots.size > 0) {
        clearDraftSlots(Array.from(untouchedSlots));
      }
      executeMaintenanceNavAction(action);
    },
    [
      clearDraftSlots,
      conversationDirty,
      executeMaintenanceNavAction,
      memoryDirty,
      mutationBusy,
      page,
      reviewDirty,
    ],
  );

  const handleOpenMaintenanceSection = useCallback(() => {
    runMaintenanceActionWithDraftGuard({ kind: "maintenance" });
  }, [runMaintenanceActionWithDraftGuard]);

  const handleOpenRetainedMemory = useCallback(
    (memoryId: string) => {
      runMaintenanceActionWithDraftGuard({ kind: "retained_memory", memoryId });
    },
    [runMaintenanceActionWithDraftGuard],
  );

  const handleGoToPendingFromUndo = useCallback(() => {
    runMaintenanceActionWithDraftGuard({ kind: "undo_pending" });
  }, [runMaintenanceActionWithDraftGuard]);

  const handleRestartPurge = useCallback(
    (target: PurgeTargetInput) => {
      runMaintenanceActionWithDraftGuard({ kind: "restart_purge", target });
    },
    [runMaintenanceActionWithDraftGuard],
  );

  const activeDialog = maintenance.activeDialog;
  const stashedVerifyingCount = stashedDrafts.filter((e) => e.status === "verifying").length;
  const stashedErrorEntries = stashedDrafts.filter((e) => e.status === "error");
  const stashedWaitingCount = stashedDrafts.filter((e) => e.status === "waiting_unmask").length;

  return (
    <div className="app-shell">
      <div className="app-body">
        <Sidebar
          activePage={page}
          pendingCount={isConnected && !presenceGated ? pendingTotal : 0}
          presence={presence}
          presenceBusy={presenceBusy}
          navDisabled={mutationBusy}
          onSelectPage={handleSelectPage}
          onPresenceAction={handlePresenceSidebarClick}
        />

        <main className="main-area">
          {connection && !connection.is_default_dir && connection.data_dir && (
            <div className="custom-home-banner" role="status">
              <Icon name="warning" size={16} />
              <span className="bidi-isolate">
                正在使用指定数据目录（SILTBED_HOME）：{connection.data_dir}
              </span>
            </div>
          )}

          <header className="main-header" data-tauri-drag-region>
            {backStack.length > 0 && isConnected && !presenceGated && (
              <button
                type="button"
                className="btn btn-subtle back-nav-btn"
                disabled={mutationBusy}
                onClick={handleGoBack}
              >
                <Icon name="arrow_left" size={16} />
                <span>返回</span>
              </button>
            )}
            <h1 className="main-header-title" data-tauri-drag-region>
              {pageTitle(page)}
            </h1>
            <button
              type="button"
              className="btn btn-subtle btn-icon"
              aria-label={resolvedTheme === "dark" ? "切换到浅色主题" : "切换到深色主题"}
              title={resolvedTheme === "dark" ? "切换到浅色主题" : "切换到深色主题"}
              disabled={themeBusy}
              onClick={handleQuickFlipTheme}
            >
              <Icon name={resolvedTheme === "dark" ? "weather_sunny" : "weather_moon"} />
            </button>
          </header>

          <div className="workspace-surface">
            {isConnected && reconnecting && (
              <ReconnectingBanner
                busy={reconnectingBusy}
                onRetryNow={() => void probeConnection()}
              />
            )}

            {unknownBanner && (
              <OutcomeUnknownBanner
                message={unknownBanner}
                onRefresh={() => {
                  setUnknownBanner(null);
                  void syncMetadata({ emitSeqRefresh: false });
                  setRefreshToken((n) => n + 1);
                }}
                onDismiss={() => setUnknownBanner(null)}
              />
            )}

            {isConnected && (
              <PurgeBanner
                banner={maintenance.purgeBanner}
                daemonStatus={daemonStatus}
                presenceGated={presenceGated}
                scanBusy={maintenance.scanBusy}
                checkDisabled={
                  maintenance.purgeSubmitting ||
                  maintenance.undoSubmitting ||
                  maintenance.isPurgeRunning
                }
                onRetryCleanup={() => void maintenance.runScan({ fromCleanupRetry: true })}
                onCheckUnknown={() => void maintenance.checkUnknownPurge()}
                onRestartPurge={handleRestartPurge}
                onDismissBanner={maintenance.dismissPurgeBanner}
                onOpenRetainedMemory={handleOpenRetainedMemory}
                onOpenMaintenanceSection={handleOpenMaintenanceSection}
              />
            )}

            {isConnected && stashedDrafts.length > 0 && (
              <div className="purge-banner-stack">
                {stashedVerifyingCount > 0 && (
                  <div className="purge-top-banner purge-top-banner-info" role="status">
                    <Icon name="info" />
                    <div className="notice-body">
                      <p className="notice-title">正在核实未保存的修改草稿</p>
                      <p className="muted">
                        正在核实 {stashedVerifyingCount}{" "}
                        份草稿对应的记忆是否还在库里，核实完成前草稿已暂时收起。
                      </p>
                    </div>
                  </div>
                )}
                {stashedErrorEntries.length > 0 && (
                  <div className="purge-top-banner purge-top-banner-warn" role="alert">
                    <Icon name="warning" className="notice-icon-warn" />
                    <div className="notice-body">
                      <p className="notice-title">有未保存的修改还没放回</p>
                      <p className="muted">
                        {stashedErrorEntries.length} 份草稿暂时收起
                        {stashedErrorEntries[0]?.errorMessage
                          ? `（${stashedErrorEntries[0].errorMessage}）`
                          : ""}
                        ，不会丢弃。
                      </p>
                    </div>
                    <div className="purge-banner-actions">
                      <button
                        type="button"
                        className="btn"
                        onClick={handleRetryStashedDrafts}
                      >
                        <Icon name="arrow_sync" size={16} />
                        <span>重试</span>
                      </button>
                    </div>
                  </div>
                )}
                {stashedWaitingCount > 0 && (
                  <div className="purge-top-banner purge-top-banner-info" role="status">
                    <Icon name="info" />
                    <div className="notice-body">
                      <p className="notice-title">
                        有 {stashedWaitingCount} 份未保存的修改草稿已收起
                      </p>
                      <p className="muted">完成身份验证后会自动核实对应的记忆是否还在库里。</p>
                    </div>
                  </div>
                )}
              </div>
            )}

            {connecting && !connection ? (
              <div className="center-state">
                <p className="muted">正在连接 Siltbed 后台服务…</p>
              </div>
            ) : connection && !isConnected ? (
              <ConnectionView
                status={connection}
                retrying={connecting}
                onRetry={() => void bootstrap()}
              />
            ) : page === "settings" && connection ? (
              <SettingsPage
                transport={guardedTransport}
                activeSection={settingsSection}
                onSelectSection={setSettingsSection}
                themePreference={themePref}
                themeBusy={themeBusy}
                connectionStatus={connection}
                daemonStatus={daemonStatus}
                accessPolicy={accessPolicy}
                accessPolicyFailed={accessPolicyFailed}
                refreshing={statusRefreshing}
                presenceGated={presenceGated}
                presenceBusy={presenceBusy}
                presenceGateError={presenceGateError}
                maskActivationSeq={maskActivationSeq}
                contentVersion={contentVersion}
                pollTick={settingsPollTick}
                focusTick={settingsFocusTick}
                reconnectToken={reconnectToken}
                remoteDrafts={remoteProviderDrafts}
                onSetRemoteDraft={handleSetRemoteDraft}
                onClearRemoteDraft={handleClearRemoteDraft}
                remoteStep1Profile={remoteStep1Profile}
                onRemoteStep1ProfileChange={setRemoteStep1Profile}
                onChangeTheme={(pref) => void handleChangeTheme(pref)}
                onRefreshStatus={() => void handleRefreshStatus()}
                onAccessPolicyUpdated={handleAccessPolicyUpdated}
                onMutationBusyChange={setMutationBusy}
                onSettingsMutationComplete={handleMutationComplete}
                onVerifyPresence={() => void handleVerifyPresence()}
                onConnectionIssue={handleConnectionIssue}
                onOutcomeUnknown={handleOutcomeUnknown}
                onToast={showToast}
                maintenanceOverview={maintenance.overview}
                maintenanceOverviewLoading={maintenance.overviewLoading}
                maintenanceOverviewError={maintenance.overviewError}
                backupBusy={maintenance.backupBusy}
                backupResult={maintenance.backupResult}
                scanBusy={maintenance.scanBusy}
                scanResult={maintenance.scanResult}
                cleanupRetryNote={maintenance.cleanupRetryNote}
                onReloadMaintenanceOverview={() => void maintenance.reloadOverview()}
                onCreateBackup={() => void maintenance.runBackup()}
                onTriggerScan={() => void maintenance.runScan()}
                onRetryCleanup={() => void maintenance.runScan({ fromCleanupRetry: true })}
                reflect={reflect}
                initialReflectSubpage={initialOptions?.initialReflectSubpage ?? null}
                onGoToPendingFromReflect={handleGoToPendingFromReflect}
              />
            ) : presenceGated ? (
              <PresenceGateView
                busy={presenceBusy}
                errorMessage={presenceGateError}
                onVerify={() => void handleVerifyPresence()}
              />
            ) : page === "review" ? (
              <PendingReviewsPage
                key={`review-${contentVersion}`}
                transport={guardedTransport}
                projects={projects}
                projectsKnown={projectsKnown}
                refreshToken={refreshToken}
                reconnectToken={reconnectToken}
                initialFocusMemoryId={focusPendingMemoryId}
                onConsumeFocusMemoryId={handleConsumeFocusMemoryId}
                restoreState={reviewRestore}
                onConsumeRestoreState={handleConsumeReviewRestore}
                onOpenConversation={handleOpenConversationFromReview}
                onPendingTotalChange={handlePendingTotalChange}
                onMutationComplete={handleMutationComplete}
                onMutationBusyChange={setMutationBusy}
                onPresenceRequired={handlePresenceRequired}
                onConnectionIssue={handleConnectionIssue}
                onOutcomeUnknown={handleOutcomeUnknown}
                onToast={showToast}
                savedDraft={reviewDraft}
                onSavedDraftChange={setReviewDraft}
                batchResult={batchResult}
                batchResultTitles={batchResultTitles}
                onBatchResultChange={handleBatchResultChange}
                diffViewMode={diffViewMode}
                onDiffViewModeChange={setDiffViewMode}
                initialBatchMode={initialOptions?.initialBatchMode}
                initialBackgroundOnly={reviewInitialBackgroundOnly}
                onConsumeInitialBackgroundOnly={handleConsumeReviewInitialBackgroundOnly}
                initialEditMode={initialOptions?.initialEditMode}
              />
            ) : page === "memories" ? (
              <MemoriesPage
                key={`memories-${contentVersion}`}
                transport={guardedTransport}
                projects={projects}
                projectsKnown={projectsKnown}
                refreshToken={refreshToken}
                reconnectToken={reconnectToken}
                initialMemoryTarget={memoryTarget}
                onConsumeMemoryTarget={handleConsumeMemoryTarget}
                restoreState={memoryRestore}
                onConsumeRestoreState={handleConsumeMemoryRestore}
                onJumpToPending={handleJumpToPendingFromMemories}
                onOpenConversation={handleOpenConversationFromMemories}
                onMutationComplete={handleMutationComplete}
                onMutationBusyChange={setMutationBusy}
                onPresenceRequired={handlePresenceRequired}
                onConnectionIssue={handleConnectionIssue}
                onOutcomeUnknown={handleOutcomeUnknown}
                onToast={showToast}
                savedDraft={memoryDraft}
                onSavedDraftChange={setMemoryDraft}
                onRequestPurge={maintenance.openPurgeDialog}
                onRequestUndoSession={maintenance.openUndoDialog}
              />
            ) : page === "conversations" ? (
              <ConversationsPage
                key={`conversations-${contentVersion}`}
                transport={guardedTransport}
                projects={projects}
                projectsKnown={projectsKnown}
                refreshToken={refreshToken}
                reconnectToken={reconnectToken}
                initialTarget={conversationTarget}
                onConsumeTarget={handleConsumeConversationTarget}
                restoreState={conversationRestore}
                onConsumeRestoreState={handleConsumeConversationRestore}
                savedDraft={conversationDraft}
                onSavedDraftChange={setConversationDraft}
                onMutationComplete={handleMutationComplete}
                onMutationBusyChange={setMutationBusy}
                onPresenceRequired={handlePresenceRequired}
                onConnectionIssue={handleConnectionIssue}
                onOutcomeUnknown={handleOutcomeUnknown}
                onToast={showToast}
                onOpenPendingMemory={handleJumpToPendingFromConversations}
                onOpenMemoryDetail={handleJumpToMemoryFromConversations}
                onTargetConfirmedGone={handleTargetConfirmedGone}
                onRequestPurge={maintenance.openPurgeDialog}
                onRequestUndoSession={maintenance.openUndoDialog}
              />
            ) : (
              <SearchPage
                key={`search-${contentVersion}`}
                transport={guardedTransport}
                projects={projects}
                state={searchState}
                onStateChange={handleSearchStateChange}
                onPresenceRequired={handlePresenceRequired}
                onConnectionIssue={handleConnectionIssue}
                onToast={showToast}
                onOpenConversation={handleOpenConversationFromSearch}
                onOpenPendingMemory={handleJumpToPendingFromSearch}
                onOpenMemoryDetail={handleJumpToMemoryFromSearch}
              />
            )}
          </div>
        </main>
      </div>

      <ToastBanner toast={toast} />

      {activeDialog?.kind === "purge" && isConnected && !presenceGated && (
        <PurgeDialog
          key={`purge:${activeDialog.instanceId}`}
          transport={guardedTransport}
          target={activeDialog.target}
          targetHint={activeDialog.targetHint}
          backupCount={maintenance.overview?.backups_total ?? null}
          submitting={maintenance.purgeSubmitting}
          reconnecting={reconnecting}
          initialNotice={activeDialog.initialNotice}
          initialNotFound={activeDialog.initialNotFound}
          onExecute={(input) =>
            maintenance.executePurge({
              ...input,
              instanceId: activeDialog.instanceId,
            })
          }
          onClose={maintenance.closeActiveDialog}
          onConnectionIssue={handleConnectionIssue}
        />
      )}

      {activeDialog?.kind === "undo" && isConnected && !presenceGated && (
        <UndoSessionDialog
          key={`undo:${activeDialog.instanceId}`}
          transport={guardedTransport}
          provider={activeDialog.provider}
          nativeSessionId={activeDialog.nativeSessionId}
          sessionLabel={activeDialog.sessionLabel}
          submitting={maintenance.undoSubmitting}
          onExecuteUndo={(input) =>
            maintenance.executeUndoSession({
              ...input,
              instanceId: activeDialog.instanceId,
            })
          }
          resumeUnknown={activeDialog.outcomeUnknown === true}
          onPlanReread={(outcomeUnknown) =>
            maintenance.markUndoPlanReread(activeDialog.instanceId, outcomeUnknown)
          }
          onClose={maintenance.closeActiveDialog}
          onGoToPending={handleGoToPendingFromUndo}
          onConnectionIssue={handleConnectionIssue}
        />
      )}

      {pendingNavAction && !presenceGated && (
        <ConfirmDialog
          title="放弃尚未保存的修改？"
          description={
            pendingNavAction.kind === "restart_purge"
              ? "你正在编辑记忆内容，重新发起永久删除会丢掉未保存的内容。"
              : "你正在编辑记忆内容，切换页面会丢掉刚才写的内容。"
          }
          confirmLabel={pendingNavAction.kind === "restart_purge" ? "放弃并继续" : "放弃并切换"}
          cancelLabel="留在当前页"
          onConfirm={() => {
            const act = pendingNavAction;
            setPendingNavAction(null);
            if (act.kind === "back" || act.kind === "page") {
              if (page === "review") setReviewDraft(null);
              if (page === "memories") setMemoryDraft(null);
              if (page === "conversations") setConversationDraft(null);
              if (act.kind === "back") {
                performGoBack();
              } else {
                setBackStack([]);
                setPage(act.target);
              }
              return;
            }
            clearDraftSlots(act.clearSlots);
            executeMaintenanceNavAction(act);
          }}
          onCancel={() => setPendingNavAction(null)}
        />
      )}
    </div>
  );
}
