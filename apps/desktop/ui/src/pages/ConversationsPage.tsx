import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import type { ToastOptions } from "../App";
import type { DesktopTransport } from "../api/types";
import type {
  AppError,
  MemoryDetailView,
  MemoryProjectFilterInput,
  PendingReviewItemView,
  ProjectSummaryView,
  PurgeTargetInput,
  SessionListCursorView,
  SessionListItemView,
  SessionMemoryItemView,
} from "../bindings";
import { RouteMissingView } from "../components/ConnectionView";
import { ConfirmDialog } from "../components/ConfirmDialog";
import {
  ConversationMemoryCard,
  isSessionCardPendingVersionMismatch,
  type LocalCardProcessedState,
} from "../components/ConversationMemoryCard";
import { ConversationMessageRow } from "../components/ConversationMessageRow";
import { ConversationPendingDock } from "../components/ConversationPendingDock";
import {
  ConversationSessionList,
  formatSessionDisplayTitle,
  sessionProjectLabel,
  type SessionChildState,
} from "../components/ConversationSessionList";
import { Icon } from "../components/Icon";
import {
  isDraftDirty,
  nextEditSessionId,
  type MemoryEditDraft,
  type SavedEditDraft,
} from "../components/InlineEditor";
import {
  useConversationEvents,
  type OpenSessionOptions,
} from "../hooks/useConversationEvents";
import {
  useConversationScroll,
  type AnchorLock,
  type PendingScrollGoal,
} from "../hooks/useConversationScroll";
import {
  canHandlePendingInConversationDock,
  usePendingReviewSubmit,
} from "../hooks/usePendingReviewSubmit";
import {
  buildTranscriptDisplayItems,
  resolveSessionMemoryAnchors,
  type ResolvedCardAnchor,
} from "../utils/conversationLayout";
import { isConnectionOrProtocolError, presentAppError, toReadError } from "../utils/error";
import {
  doesPendingMatchConfirmedConflict,
  pendingSnapshotsEqual,
  synthesizeDetailFromPending,
} from "../utils/expectedState";
import { formatClockOnly, formatLocalDate, providerLabel } from "../utils/format";
import type {
  ConversationReturnState,
  ConversationTarget,
  MemoryTarget,
  SearchGoneTarget,
} from "../utils/navigation";
import { copyDraftText } from "../utils/copyDraft";
import { draftFromDisplayed, resolveDisplayedVersion } from "../utils/pendingView";
import { reconcileSavedDraftConflictEvidence } from "../utils/purgedEvidence";

const SESSIONS_PAGE_LIMIT = 100;
const CHILDREN_PAGE_LIMIT = 200;
const SESSION_IDS_BATCH_LIMIT = 100;

/**
 * Single shared predicate for whether a session memory card can be edited and submitted directly
 * inside ConversationsPage (Blocking #2f + NB #8). Reused across dock rendering, inline editing,
 * draft restore, and conflict rebase completion.
 */
export function canEditPendingInConversation(item: SessionMemoryItemView | null): boolean {
  if (!item?.pending) {
    return false;
  }
  if (isSessionCardPendingVersionMismatch(item)) {
    return false;
  }
  return canHandlePendingInConversationDock(item.pending);
}

type RebaseState =
  | { kind: "idle" }
  | {
      kind: "loading";
      reqId: number;
      sessionId: string;
      memoryId: string;
      latestHead: MemoryDetailView;
      confirmedPending: PendingReviewItemView | null;
    }
  | {
      kind: "error";
      sessionId: string;
      memoryId: string;
      latestHead: MemoryDetailView;
      confirmedPending: PendingReviewItemView | null;
      message: string;
    };

type PreservedDraftReason =
  | "session_deleted"
  | "load_failed"
  | "restricted_pending"
  | "truncated"
  | "unknown_outcome"
  | "left_pending";

/**
 * Verifies potentially missing session IDs in batches of <= 100 (NB #5 + Blocking #4a).
 * - Only IDs absent from a SUCCEEDING batch are marked as confirmed deleted.
 * - Transient errors on one batch preserve that batch's rows without affecting other batches.
 * - `presence_required` is rethrown immediately so it is never swallowed.
 */
async function fetchSessionsByIdsBatched(
  transport: DesktopTransport,
  ids: readonly string[],
  isCurrent: () => boolean,
): Promise<{
  verifiedById: Map<string, SessionListItemView>;
  confirmedDeleted: Set<string>;
}> {
  const verifiedById = new Map<string, SessionListItemView>();
  const confirmedDeleted = new Set<string>();

  for (let i = 0; i < ids.length; i += SESSION_IDS_BATCH_LIMIT) {
    if (!isCurrent()) break;
    const batch = ids.slice(i, i + SESSION_IDS_BATCH_LIMIT);
    try {
      const res = await transport.listSessions({
        project: null,
        provider: null,
        after: null,
        before: null,
        parent: null,
        limit: null,
        cursor: null,
        session_ids: batch,
      });
      if (!isCurrent()) break;
      const foundInBatch = new Set<string>();
      for (const item of res.items) {
        verifiedById.set(item.session_id, item);
        foundInBatch.add(item.session_id);
      }
      for (const id of batch) {
        if (!foundInBatch.has(id)) {
          confirmedDeleted.add(id);
        }
      }
    } catch (rawErr) {
      if (toReadError(rawErr).kind === "presence_required") {
        throw rawErr;
      }
      // Transient failure for this batch: NEVER mark rows in this batch as deleted.
    }
  }

  return { verifiedById, confirmedDeleted };
}

interface ConversationsPageProps {
  transport: DesktopTransport;
  projects: readonly ProjectSummaryView[];
  projectsKnown?: boolean;
  refreshToken: number;
  reconnectToken: number;
  initialTarget: ConversationTarget | null;
  onConsumeTarget(): void;
  restoreState: ConversationReturnState | null;
  onConsumeRestoreState(): void;
  savedDraft: SavedEditDraft | null;
  onSavedDraftChange(next: SavedEditDraft | null): void;
  onMutationComplete(): void;
  onMutationBusyChange(busy: boolean): void;
  onPresenceRequired(): void;
  onConnectionIssue(err: AppError): void;
  onOutcomeUnknown(message: string): void;
  onToast(
    message: string,
    severity: "success" | "warning" | "error",
    opts?: ToastOptions,
  ): void;
  onOpenPendingMemory(memoryId: string, returnState: ConversationReturnState): void;
  onOpenMemoryDetail(target: MemoryTarget, returnState: ConversationReturnState): void;
  /** §15.6.7: App-level hook called whenever a session or event is confirmed missing/deleted. */
  onTargetConfirmedGone?: (target: SearchGoneTarget) => void;
  onRequestPurge?(target: PurgeTargetInput, targetHint?: string): void;
  onRequestUndoSession?(provider: string, nativeSessionId: string, label?: string): void;
}

function formatSessionHeaderTime(s: SessionListItemView): string {
  const start = s.started_at;
  const end = s.last_event_at;
  if (start !== null && end !== null) {
    const startDay = formatLocalDate(start);
    const endDay = formatLocalDate(end);
    if (startDay === endDay) {
      const startClock = formatClockOnly(start);
      const endClock = formatClockOnly(end);
      return startClock === endClock
        ? `${startDay} ${startClock}`
        : `${startDay} ${startClock} 至 ${endClock}`;
    }
    return `${startDay} ${formatClockOnly(start)} 至 ${endDay} ${formatClockOnly(end)}`;
  }
  const single = end ?? start;
  if (single !== null) {
    return `${formatLocalDate(single)} ${formatClockOnly(single)}`;
  }
  return "时间未知";
}

export function ConversationsPage({
  transport,
  projects,
  projectsKnown = false,
  refreshToken,
  reconnectToken,
  initialTarget,
  onConsumeTarget,
  restoreState,
  onConsumeRestoreState,
  savedDraft,
  onSavedDraftChange,
  onMutationComplete,
  onMutationBusyChange,
  onPresenceRequired,
  onConnectionIssue,
  onOutcomeUnknown,
  onToast,
  onOpenPendingMemory,
  onOpenMemoryDetail,
  onTargetConfirmedGone,
  onRequestPurge,
  onRequestUndoSession,
}: ConversationsPageProps) {
  // Left session list state
  const [rawProjectFilter, setProjectFilter] = useState<string>(
    restoreState?.projectFilter ?? "all",
  );
  const projectFilter =
    projectsKnown &&
    rawProjectFilter !== "all" &&
    rawProjectFilter !== "global" &&
    !projects.some((p) => p.project_id === rawProjectFilter)
      ? "all"
      : rawProjectFilter;
  const [providerFilter, setProviderFilter] = useState<string>(
    restoreState?.providerFilter ?? "all",
  );
  const [sessions, setSessions] = useState<SessionListItemView[]>([]);
  const [nextCursor, setNextCursor] = useState<SessionListCursorView | null>(null);
  const [listLoading, setListLoading] = useState<boolean>(true);
  const [listLoadingMore, setListLoadingMore] = useState<boolean>(false);
  const [listError, setListError] = useState<AppError | null>(null);
  const [routeMissing, setRouteMissing] = useState<boolean>(false);

  const [expandedIds, setExpandedIds] = useState<Set<string>>(() => new Set());
  const [childrenByParent, setChildrenByParent] = useState<Map<string, SessionChildState>>(
    () => new Map(),
  );

  // Per-card seen, per-edit-session editor body-seen (Blocking #1b/#1c), editor visibility,
  // conflict rebase state machine (Blocking #2), and dirty confirmation dialog.
  const [seenCards, setSeenCards] = useState<Set<string>>(() => new Set());
  const [seenCardBodies, setSeenCardBodies] = useState<Set<string>>(() => new Set());
  const [seenEditorBodies, setSeenEditorBodies] = useState<Set<string>>(() => new Set());
  const [visibleEditorMemoryId, setVisibleEditorMemoryId] = useState<string | null>(null);
  const [rebaseState, setRebaseState] = useState<RebaseState>({ kind: "idle" });
  const [pendingConfirm, setPendingConfirm] = useState<
    { kind: "discard_edit"; onProceed: () => void } | null
  >(null);

  // List & cross-hook coordinator refs
  const listReqRef = useRef<number>(0);
  const moreReqRef = useRef<number>(0);
  const selectSeqRef = useRef<number>(0);
  const rebaseReqRef = useRef<number>(0);
  const sessionsRef = useRef<SessionListItemView[]>([]);
  const expandedIdsRef = useRef<Set<string>>(expandedIds);
  const childrenByParentRef = useRef<Map<string, SessionChildState>>(childrenByParent);
  const loadedListPagesRef = useRef<number>(1);
  const lastLoadFailedRef = useRef<boolean>(false);
  const autoRetryUsedRef = useRef<boolean>(false);
  /** The last list load failed in the background, with a conversation still open. */
  const bgListFailedRef = useRef<boolean>(false);
  const lastRefreshTokenRef = useRef<number>(refreshToken);
  const lastReconnectTokenRef = useRef<number>(reconnectToken);

  const pendingTargetRef = useRef<ConversationTarget | null>(initialTarget);
  const pendingRestoreRef = useRef<ConversationReturnState | null>(restoreState);

  const activePendingItemRef = useRef<PendingReviewItemView | null>(null);
  const pendingReviewItemsRef = useRef<readonly PendingReviewItemView[]>([]);

  // Late-bound bridge refs between submit hook, events hook, and scroll hook (B17)
  const eventsCleanupRef = useRef<() => void>(() => {});
  const clearSessionDeletedRef = useRef<(sessionId: string) => void>(() => {});
  const reloadSessionListBgRef = useRef<(force?: boolean) => Promise<void>>(async () => {});
  const reloadMemoriesRef = useRef<
    (opts?: {
      background?: boolean;
      mode?: "reset" | "auto";
      justHandledMemoryId?: string | null;
    }) => Promise<import("../bindings").SessionMemoryItemView[] | null>
  >(async () => null);
  const focusPendingCardRef = useRef<(memoryId: string) => Promise<void>>(async () => {});
  const setLocalProcessedRef = useRef<
    (updater: (prev: Record<string, LocalCardProcessedState>) => Record<string, LocalCardProcessedState>) => void
  >(() => {});
  const setActivePendingIdRef = useRef<(id: string | null) => void>(() => {});

  const scrollActionsRef = useRef<{
    snapshotCurrentAnchor: (opts?: {
      preferHuman?: boolean;
      specificEventId?: string;
    }) => AnchorLock | null;
    lockAnchorNow: (opts?: { preferHuman?: boolean; specificEventId?: string }) => AnchorLock | null;
    restoreAnchorLock: (anchor: AnchorLock | null) => void;
    setScrollGoal: (goal: PendingScrollGoal | null, triggerLayout?: boolean) => void;
    resetScrollForNewSession: () => void;
  }>({
    snapshotCurrentAnchor: () => null,
    lockAnchorNow: () => null,
    restoreAnchorLock: () => {},
    setScrollGoal: () => {},
    resetScrollForNewSession: () => {},
  });

  useLayoutEffect(() => {
    sessionsRef.current = sessions;
  }, [sessions]);

  useLayoutEffect(() => {
    expandedIdsRef.current = expandedIds;
  }, [expandedIds]);

  useLayoutEffect(() => {
    childrenByParentRef.current = childrenByParent;
  }, [childrenByParent]);

  useEffect(() => {
    if (restoreState) {
      pendingRestoreRef.current = restoreState;
      onConsumeRestoreState();
    }
  }, [onConsumeRestoreState, restoreState]);

  // Project / provider filter inputs
  const projectFilterInput: MemoryProjectFilterInput | null = useMemo(() => {
    if (projectFilter === "all") return { kind: "all" };
    if (projectFilter === "global") return { kind: "global" };
    return { kind: "project", project_id: projectFilter };
  }, [projectFilter]);

  const providerFilterInput: string | null = providerFilter === "all" ? null : providerFilter;

  const resetRebaseState = useCallback(() => {
    rebaseReqRef.current += 1;
    setRebaseState({ kind: "idle" });
  }, []);

  // B15: Clear ALL protected session/child/processed/seen state immediately on presence mask.
  const handlePresenceRequiredCleanup = useCallback(() => {
    listReqRef.current += 1;
    moreReqRef.current += 1;
    selectSeqRef.current += 1;
    resetRebaseState();
    sessionsRef.current = [];
    expandedIdsRef.current = new Set();
    childrenByParentRef.current = new Map();
    setSessions([]);
    setNextCursor(null);
    setExpandedIds(new Set());
    setChildrenByParent(new Map());
    setSeenCards(new Set());
    setSeenCardBodies(new Set());
    setSeenEditorBodies(new Set());
    setVisibleEditorMemoryId(null);
    eventsCleanupRef.current();
  }, [resetRebaseState]);

  // A5: Confirmed session deletion removes row, clears child cache, invalidates in-flight detail
  // requests, and clears transcript/cards/dock while preserving any App-held unsaved draft (A4).
  const handleConfirmedSessionDeleted = useCallback(
    (sessionId: string) => {
      selectSeqRef.current += 1;
      resetRebaseState();
      setSessions((prev) => prev.filter((s) => s.session_id !== sessionId));
      setExpandedIds((prev) => {
        if (!prev.has(sessionId)) return prev;
        const next = new Set(prev);
        next.delete(sessionId);
        return next;
      });
      setChildrenByParent((prev) => {
        let changed = prev.has(sessionId);
        const next = new Map<string, SessionChildState>();
        for (const [parentId, state] of prev.entries()) {
          if (parentId === sessionId) continue;
          const filtered = state.items.filter((c) => c.session_id !== sessionId);
          if (filtered.length !== state.items.length) {
            changed = true;
            next.set(parentId, { ...state, items: filtered });
          } else {
            next.set(parentId, state);
          }
        }
        return changed ? next : prev;
      });
      setSeenCards(new Set());
      setSeenCardBodies(new Set());
      setSeenEditorBodies(new Set());
      setVisibleEditorMemoryId(null);
      clearSessionDeletedRef.current(sessionId);
      onTargetConfirmedGone?.({ kind: "session", sessionId });
    },
    [onTargetConfirmedGone, resetRebaseState],
  );

  const handleRefreshAfterError = useCallback(async () => {
    await reloadMemoriesRef.current({ background: false, mode: "auto" });
    await reloadSessionListBgRef.current(true);
  }, []);

  const fetchLatestPendingSingle = useCallback(
    async (memoryId: string): Promise<PendingReviewItemView | null> => {
      const res = await transport.listPendingReviews({
        scope: null,
        project_id: null,
        provider: null,
        native_session_id: null,
        memory_id: memoryId,
        limit: 1,
        cursor: null,
      });
      return res.items.find((x) => x.memory_id === memoryId) ?? null;
    },
    [transport],
  );

  // A3/A4/B4: After approving/editing/dismissing a card, key local processed state by
  // `(memoryId, versionId)`, force-refresh the session list badge (`pending_count`), and advance
  // to the NEXT pending item in pre-mutation order (or previous if last); hide dock cleanly when done.
  const syncAfterCardMutation = useCallback(
    async (memoryId: string, versionId: string, state: LocalCardProcessedState) => {
      const prevIds = pendingReviewItemsRef.current.map((p) => p.memory_id);
      const oldIdx = prevIds.indexOf(memoryId);
      const afterCandidates = oldIdx >= 0 ? prevIds.slice(oldIdx + 1) : [];
      const beforeCandidates = oldIdx > 0 ? prevIds.slice(0, oldIdx).reverse() : [];

      setLocalProcessedRef.current((prev) => ({
        ...prev,
        [`${memoryId}:${versionId}`]: state,
      }));
      // Lock current viewport anchor before reloading so handling the last item keeps scroll steady (A4).
      scrollActionsRef.current.lockAnchorNow();

      // Round 5 Rule 1: Post-mutation reload uses `mode: "auto"` with `justHandledMemoryId` so
      // approving/editing/dismissing card B can NEVER unlock a separately locked card A!
      const freshMemories = await reloadMemoriesRef.current({
        background: false,
        mode: "auto",
        justHandledMemoryId: memoryId,
      });
      // B4: Pass `force: true` so the post-mutation session row `pending_count` badge ALWAYS updates
      // even though `submittingRef.current` is still true inside the mutation callback!
      await reloadSessionListBgRef.current(true);

      if (freshMemories) {
        const freshPendingIds = new Set(
          freshMemories.filter((m) => m.pending !== null).map((m) => m.memory.memory_id),
        );
        const nextId =
          afterCandidates.find((id) => freshPendingIds.has(id)) ??
          beforeCandidates.find((id) => freshPendingIds.has(id)) ??
          freshMemories.find((m) => m.pending !== null)?.memory.memory_id ??
          null;

        if (nextId !== null) {
          await focusPendingCardRef.current(nextId);
        } else {
          // Last pending item handled: dock disappears, viewport stays put (A4).
          setActivePendingIdRef.current(null);
        }
      }
    },
    [],
  );

  const handleSupersedeInDock = useCallback(
    (_target: unknown, item: PendingReviewItemView) => {
      onToast(
        `「${resolveDisplayedVersion(item).title}」涉及取代另一条记忆，请到待审页确认处理。`,
        "warning",
      );
    },
    [onToast],
  );

  // Shared pending review submit logic (exact same code path as PendingReviewsPage, §14.5).
  const {
    submitting,
    submittingRef,
    mountedRef,
    savedDraftRef,
    updateSavedDraft,
    loadConflictProposal,
    submitApprove,
    submitEditAndApprove,
    submitDismiss,
  } = usePendingReviewSubmit({
    transport,
    savedDraft,
    onSavedDraftChange,
    onMutationComplete,
    onMutationBusyChange,
    onPresenceRequired,
    onPresenceRequiredCleanup: handlePresenceRequiredCleanup,
    onConnectionIssue,
    onOutcomeUnknown,
    onToast,
    onRefreshForeground: handleRefreshAfterError,
    fetchLatestPendingByMemoryId: fetchLatestPendingSingle,
    onSupersedeRequired: handleSupersedeInDock,
    onAfterApproveSuccess: async (item) => {
      await syncAfterCardMutation(
        item.memory_id,
        resolveDisplayedVersion(item).versionId,
        "approved",
      );
    },
    onAfterEditSuccess: async (item) => {
      await syncAfterCardMutation(
        item.memory_id,
        resolveDisplayedVersion(item).versionId,
        "edited",
      );
    },
    onAfterDismissSuccess: async (item) => {
      await syncAfterCardMutation(
        item.memory_id,
        resolveDisplayedVersion(item).versionId,
        "dismissed",
      );
    },
  });

  // Stable delegates to scroll hook actions (avoids circular hook call order).
  const snapshotAnchorViaRef = useCallback(
    (opts?: { preferHuman?: boolean; specificEventId?: string }) =>
      scrollActionsRef.current.snapshotCurrentAnchor(opts),
    [],
  );
  const lockAnchorViaRef = useCallback(
    (opts?: { preferHuman?: boolean; specificEventId?: string }) =>
      scrollActionsRef.current.lockAnchorNow(opts),
    [],
  );
  const restoreAnchorViaRef = useCallback((anchor: AnchorLock | null) => {
    scrollActionsRef.current.restoreAnchorLock(anchor);
  }, []);
  const setScrollGoalViaRef = useCallback(
    (goal: PendingScrollGoal | null, triggerLayout?: boolean) => {
      scrollActionsRef.current.setScrollGoal(goal, triggerLayout);
    },
    [],
  );
  const resetScrollViaRef = useCallback(() => {
    scrollActionsRef.current.resetScrollForNewSession();
  }, []);

  const handleMarkRouteMissing = useCallback(() => {
    setRouteMissing(true);
  }, []);

  const handleDeferredListRefresh = useCallback(() => {
    void reloadSessionListBgRef.current(false);
  }, []);

  // B17: Session data loading, bidirectional pagination, memories refresh, and long-text slices.
  const {
    activeSession,
    setActiveSession,
    activeSessionRef,
    missingSessionNotice,
    setMissingSessionNotice,
    locationNotice,
    missingItemNotice,
    onlyHuman,
    onlyHumanRef,
    events,
    eventsTotal,
    hasBefore,
    hasAfter,
    eventsLoading,
    setEventsLoading,
    loadingBefore,
    loadingAfter,
    detailError,
    memories,
    memoriesRef,
    verifiedBases,
    memoriesTotal,
    memoriesPendingTotal,
    memoriesTruncated,
    memoriesLoadStatus,
    lockedPendingIds,
    localProcessedStates,
    setLocalProcessedStates,
    expandedHarnessIds,
    setExpandedHarnessIds,
    rawMessageIds,
    setRawMessageIds,
    ownWordsModeByEvent,
    setOwnWordsModeByEvent,
    searchFocusContext,
    setSearchFocusContext,
    sliceMap,
    focusedEventId,
    activePendingMemoryId,
    setActivePendingMemoryId,
    openSession: openSessionRaw,
    loadBeforeEvents,
    loadAfterEvents,
    handleToggleOnlyHuman,
    reloadActiveSessionMemories,
    fetchActiveSessionMemoriesSnapshot,
    commitSessionMemories,
    refreshVisibleEventsWindow,
    markDeferredRefresh,
    consumeDeferredRefresh,
    retryFailedRefreshes,
    loadWindowForCard,
    handleLoadMoreText,
    handleFillTextGap,
    triggerQuoteAutoSeek,
    clearAllForMask,
    clearActiveSessionAsDeleted,
  } = useConversationEvents({
    transport,
    initialOnlyHuman: restoreState?.onlyHuman ?? false,
    initialLocationNote: initialTarget?.locationNote ?? null,
    initialFocusEventId: initialTarget?.focusEventId ?? null,
    initialFocusMemoryId: initialTarget?.focusMemoryId ?? null,
    mountedRef,
    submitting,
    submittingRef,
    savedDraftRef,
    activePendingItemRef,
    refreshToken,
    snapshotCurrentAnchor: snapshotAnchorViaRef,
    lockAnchorNow: lockAnchorViaRef,
    restoreAnchorLock: restoreAnchorViaRef,
    setScrollGoal: setScrollGoalViaRef,
    resetScrollForNewSession: resetScrollViaRef,
    onUpdateSavedDraft: updateSavedDraft,
    onDeferredListRefresh: handleDeferredListRefresh,
    onSessionDeleted: handleConfirmedSessionDeleted,
    onTargetConfirmedGone,
    onRouteMissing: handleMarkRouteMissing,
    onPresenceRequiredCleanup: handlePresenceRequiredCleanup,
    onPresenceRequired,
    onConnectionIssue,
    onToast,
  });

  const openSession = useCallback(
    async (session: SessionListItemView, opts?: OpenSessionOptions) => {
      selectSeqRef.current += 1;
      resetRebaseState();
      setSeenCards(new Set());
      setSeenCardBodies(new Set());
      setSeenEditorBodies(new Set());
      setVisibleEditorMemoryId(null);
      await openSessionRaw(session, opts);
    },
    [openSessionRaw, resetRebaseState],
  );

  // Derived pending list & active pending item
  const pendingReviewItems = useMemo(
    () =>
      memories
        .map((m) => m.pending)
        .filter((p): p is PendingReviewItemView => p !== null),
    [memories],
  );

  const activePendingIndex = useMemo(() => {
    if (pendingReviewItems.length === 0) return -1;
    // A4 + Round 4 NB #2 (R5): Only pin dock selection to `savedDraft.memoryId` when that memory
    // is actively inline-editable here. If the draft became restricted, do NOT lock the dock so
    // "下一条待审" / "上一条待审" can switch freely while keeping the preserved-draft panel visible.
    if (
      savedDraft &&
      (!savedDraft.sessionId || savedDraft.sessionId === activeSession?.session_id)
    ) {
      const draftMem = memories.find((m) => m.memory.memory_id === savedDraft.memoryId) ?? null;
      if (canEditPendingInConversation(draftMem)) {
        const draftIdx = pendingReviewItems.findIndex((p) => p.memory_id === savedDraft.memoryId);
        if (draftIdx >= 0) return draftIdx;
      }
    }
    if (activePendingMemoryId) {
      const idx = pendingReviewItems.findIndex((p) => p.memory_id === activePendingMemoryId);
      if (idx >= 0) return idx;
    }
    return 0;
  }, [activePendingMemoryId, activeSession?.session_id, memories, pendingReviewItems, savedDraft]);

  const activePendingItem =
    activePendingIndex >= 0 ? pendingReviewItems[activePendingIndex]! : null;
  // Round 4 Blocker #2: User-verified base snapshot for the active pending item.
  const activeVerifiedPendingItem = activePendingItem
    ? (verifiedBases.get(activePendingItem.memory_id) ?? activePendingItem)
    : null;
  const activeSessionMemory = useMemo(
    () =>
      activePendingItem
        ? (memories.find((m) => m.memory.memory_id === activePendingItem.memory_id) ?? null)
        : null,
    [activePendingItem, memories],
  );
  const activeVersionMismatch = Boolean(
    activeSessionMemory && isSessionCardPendingVersionMismatch(activeSessionMemory),
  );
  const activePendingDisplayedVersion = useMemo(
    () => (activeVerifiedPendingItem ? resolveDisplayedVersion(activeVerifiedPendingItem) : null),
    [activeVerifiedPendingItem],
  );

  useLayoutEffect(() => {
    activePendingItemRef.current = activePendingItem;
    pendingReviewItemsRef.current = pendingReviewItems;
  }, [activePendingItem, pendingReviewItems]);

  useLayoutEffect(() => {
    eventsCleanupRef.current = clearAllForMask;
    clearSessionDeletedRef.current = clearActiveSessionAsDeleted;
    reloadMemoriesRef.current = reloadActiveSessionMemories;
    setLocalProcessedRef.current = setLocalProcessedStates;
    setActivePendingIdRef.current = setActivePendingMemoryId;
  }, [
    clearActiveSessionAsDeleted,
    clearAllForMask,
    reloadActiveSessionMemories,
    setActivePendingMemoryId,
    setLocalProcessedStates,
  ]);

  // Derived transcript items & card anchors
  const forceExpandEventIds = useMemo(() => {
    const s = new Set<string>();
    if (focusedEventId) s.add(focusedEventId);
    return s;
  }, [focusedEventId]);

  const displayItems = useMemo(
    () => buildTranscriptDisplayItems(events, expandedHarnessIds, forceExpandEventIds),
    [events, expandedHarnessIds, forceExpandEventIds],
  );

  const { anchored: resolvedAnchors } = useMemo(
    () =>
      resolveSessionMemoryAnchors(displayItems, memories, {
        hasBefore,
        hasAfter,
        onlyHuman,
      }),
    [displayItems, hasAfter, hasBefore, memories, onlyHuman],
  );

  const anchorByMemoryId = useMemo(() => {
    const map = new Map<string, ResolvedCardAnchor>();
    for (const a of resolvedAnchors) {
      map.set(a.memory.memory.memory_id, a);
    }
    return map;
  }, [resolvedAnchors]);

  // Trigger non-canceling quote auto-seek for long messages (A7, §15.1, §15.5).
  useEffect(() => {
    if (!activeSession) return;
    triggerQuoteAutoSeek(resolvedAnchors, ownWordsModeByEvent, searchFocusContext);
  }, [
    activeSession,
    events,
    ownWordsModeByEvent,
    refreshToken,
    resolvedAnchors,
    searchFocusContext,
    triggerQuoteAutoSeek,
  ]);

  // Map message display index -> matched quote, span & active flag (STRICTLY tied cards only!)
  const tiedMessageInfo = useMemo(() => {
    const map = new Map<
      number,
      {
        quote: string | null;
        span: ResolvedCardAnchor["matchedSpan"];
        active: boolean;
        matchedEventId: string | null;
      }
    >();
    const activeMemId = activePendingItem?.memory_id ?? null;
    for (const a of resolvedAnchors) {
      if (!a.tied || a.messageIndex < 0) continue;
      const existing = map.get(a.messageIndex);
      const isActive = activeMemId !== null && a.memory.memory.memory_id === activeMemId;
      if (!existing || isActive) {
        map.set(a.messageIndex, {
          quote: a.matchedQuote ?? existing?.quote ?? null,
          span: a.matchedQuote ? a.matchedSpan : (existing?.span ?? null),
          active: isActive || existing?.active === true,
          matchedEventId: a.matchedEventId ?? existing?.matchedEventId ?? null,
        });
      }
    }
    return map;
  }, [activePendingItem?.memory_id, resolvedAnchors]);

  // B17: Scroll, responsive layout, virtualization, and anchor-stability hook.
  const {
    layoutMode,
    layout,
    layoutRef,
    visibleMessages,
    visibleCards,
    positioningSettled,
    positionSettleTick,
    detailPaneRef,
    scrollerRef,
    stageRef,
    dockRef,
    snapshotCurrentAnchor,
    lockAnchorNow,
    restoreAnchorLock,
    setScrollGoal,
    resetScrollForNewSession,
    handleMessageHeightChange,
    handleCardHeightChange,
    handleDetailScroll,
  } = useConversationScroll({
    activeSessionId: activeSession?.session_id ?? null,
    displayItems,
    resolvedAnchors,
    anchorByMemoryId,
    activePendingMemoryId: activePendingItem?.memory_id ?? null,
    focusedEventId,
    eventsLoading,
    hasBefore,
    hasAfter,
    loadingBefore,
    loadingAfter,
    onReachTop: () => void loadBeforeEvents(),
    onReachBottom: () => void loadAfterEvents(),
  });

  useLayoutEffect(() => {
    scrollActionsRef.current = {
      snapshotCurrentAnchor,
      lockAnchorNow,
      restoreAnchorLock,
      setScrollGoal,
      resetScrollForNewSession,
    };
  }, [
    lockAnchorNow,
    resetScrollForNewSession,
    restoreAnchorLock,
    setScrollGoal,
    snapshotCurrentAnchor,
  ]);

  // A1/A2/A4 + Blocking #2f + NB #8: Dirty state is derived solely from App-owned `savedDraft`,
  // and inline editing is gated by the ONE shared predicate `canEditPendingInConversation`.
  const isDirty = Boolean(savedDraft && isDraftDirty(savedDraft.draft, savedDraft.baseline));
  const activeCanEditHere = canEditPendingInConversation(activeSessionMemory);
  const editing = Boolean(
    activePendingItem &&
      activeCanEditHere &&
      savedDraft &&
      savedDraft.memoryId === activePendingItem.memory_id &&
      (!savedDraft.sessionId || savedDraft.sessionId === activeSession?.session_id),
  );
  const editDraft = editing ? savedDraft!.draft : null;

  const draftMemoryItem = useMemo(
    () =>
      savedDraft
        ? (memories.find((m) => m.memory.memory_id === savedDraft.memoryId) ?? null)
        : null,
    [memories, savedDraft],
  );

  // A4 + NB #3 + Blocking #2f: When a saved draft exists that is NOT actively edited in the
  // conversation card, show the preserved-draft panel with an accurate reason (distinguishing
  // session deletion, load failure, restricted pending proposal, truncation, unknown outcome,
  // and confirmed left-pending).
  const showPreservedDraftPanel = Boolean(
    savedDraft &&
      !editing &&
      (missingSessionNotice !== null ||
        (activeSession !== null &&
          !eventsLoading &&
          !listLoading &&
          memoriesLoadStatus !== "loading")),
  );

  const preservedDraftReason: PreservedDraftReason | null = useMemo(() => {
    if (!showPreservedDraftPanel || !savedDraft) {
      return null;
    }
    if (missingSessionNotice !== null) {
      return "session_deleted";
    }
    if (memoriesLoadStatus === "error" || detailError !== null) {
      return "load_failed";
    }
    if (draftMemoryItem?.pending && !canEditPendingInConversation(draftMemoryItem)) {
      return "restricted_pending";
    }
    if (memoriesTruncated && !draftMemoryItem) {
      return "truncated";
    }
    if (savedDraft.unknownOutcomeNotice) {
      return "unknown_outcome";
    }
    return "left_pending";
  }, [
    detailError,
    draftMemoryItem,
    memoriesLoadStatus,
    memoriesTruncated,
    missingSessionNotice,
    savedDraft,
    showPreservedDraftPanel,
  ]);

  // A1/A2 + Blocking #1b/#1c: Visibility & seen-end checks strictly use the session card's
  // `shown_version`, while editor seen tracks `(memoryId, expectedVersion, editSessionId)`.
  const activeCardVersionKey = activeSessionMemory
    ? `${activeSessionMemory.memory.memory_id}:${activeSessionMemory.memory.version_id}`
    : null;
  const activeCardSeen = Boolean(activeCardVersionKey && seenCards.has(activeCardVersionKey));
  const activeBodySeen = Boolean(
    activeCardVersionKey && seenCardBodies.has(activeCardVersionKey),
  );
  const activeEditorSeenKey =
    editing && savedDraft
      ? `${savedDraft.memoryId}:${savedDraft.draft.expectedVersion}:${savedDraft.editSessionId ?? 0}`
      : null;
  const activeEditorBodySeen = Boolean(
    activeEditorSeenKey && seenEditorBodies.has(activeEditorSeenKey),
  );
  const editorVisible = Boolean(
    editing && activePendingItem && visibleEditorMemoryId === activePendingItem.memory_id,
  );
  const rebaseLocked = rebaseState.kind !== "idle";
  const conflictLocked = Boolean(editing && savedDraft?.conflictLatest !== null);
  // Round 5 Rule 1: Lock state is strictly per-card (`lockedPendingIds`).
  const activeCardLocked = Boolean(
    activePendingItem && lockedPendingIds.has(activePendingItem.memory_id),
  );
  // Round 4 Blocker #2 + Round 5 Rule 2: While editing, draft's expectedVersion,
  // expectedContentHash, AND full `basePending` snapshot MUST match the user-verified base
  // (catches same-version quote purges across remount / re-verification).
  const draftBaseMismatch = Boolean(
    editing &&
      savedDraft &&
      activeVerifiedPendingItem &&
      activePendingDisplayedVersion &&
      (savedDraft.draft.expectedVersion !== activePendingDisplayedVersion.versionId ||
        savedDraft.draft.expectedContentHash !== activePendingDisplayedVersion.contentHash ||
        (savedDraft.basePending != null &&
          !pendingSnapshotsEqual(savedDraft.basePending, activeVerifiedPendingItem))),
  );
  const dockSubmitLocked =
    activeCardLocked || rebaseLocked || conflictLocked || draftBaseMismatch;

  const handleCardSeen = useCallback((memoryId: string, versionId: string) => {
    const key = `${memoryId}:${versionId}`;
    setSeenCards((prev) => {
      if (prev.has(key)) return prev;
      const next = new Set(prev);
      next.add(key);
      return next;
    });
  }, []);

  const handleCardBodyEndSeen = useCallback((memoryId: string, versionId: string) => {
    const key = `${memoryId}:${versionId}`;
    // Seeing a card's body-end sentinel inside the visible scroll area strictly implies the card
    // itself has entered the visible area too.
    setSeenCards((prev) => {
      if (prev.has(key)) return prev;
      const next = new Set(prev);
      next.add(key);
      return next;
    });
    setSeenCardBodies((prev) => {
      if (prev.has(key)) return prev;
      const next = new Set(prev);
      next.add(key);
      return next;
    });
  }, []);

  const handleEditorBodyEndSeen = useCallback((seenKey: string) => {
    setSeenEditorBodies((prev) => {
      if (prev.has(seenKey)) return prev;
      const next = new Set(prev);
      next.add(seenKey);
      return next;
    });
  }, []);

  const handleEditorVisibleChange = useCallback((memoryId: string, visible: boolean) => {
    setVisibleEditorMemoryId((prev) => {
      if (visible) return memoryId;
      return prev === memoryId ? null : prev;
    });
  }, []);

  // Open a session by ID with unified monotonic selection seq (B2) so slow metadata lookups
  // can NEVER overwrite a newer user selection!
  const openSessionById = useCallback(
    async (sessionId: string, opts: OpenSessionOptions = {}) => {
      const seq = ++selectSeqRef.current;
      resetRebaseState();
      const cached =
        sessionsRef.current.find((s) => s.session_id === sessionId) ??
        Array.from(childrenByParentRef.current.values())
          .flatMap((c) => c.items)
          .find((s) => s.session_id === sessionId);
      if (cached) {
        setSeenCards(new Set());
        setSeenCardBodies(new Set());
        setSeenEditorBodies(new Set());
        setVisibleEditorMemoryId(null);
        await openSessionRaw(cached, opts);
        return;
      }
      setEventsLoading(true);
      try {
        const res = await transport.listSessions({
          project: null,
          provider: null,
          after: null,
          before: null,
          parent: null,
          limit: null,
          cursor: null,
          session_ids: [sessionId],
        });
        if (!mountedRef.current || seq !== selectSeqRef.current) {
          return;
        }
        const found = res.items[0] ?? null;
        if (!found) {
          setEventsLoading(false);
          activeSessionRef.current = null;
          setActiveSession(null);
          setOwnWordsModeByEvent(new Map());
          setSearchFocusContext(null);
          setMissingSessionNotice("这条对话已不存在或已删除。");
          onTargetConfirmedGone?.({ kind: "session", sessionId });
          return;
        }
        setSeenCards(new Set());
        setSeenCardBodies(new Set());
        setSeenEditorBodies(new Set());
        setVisibleEditorMemoryId(null);
        await openSessionRaw(found, opts);
      } catch (rawErr) {
        if (!mountedRef.current || seq !== selectSeqRef.current) {
          return;
        }
        setEventsLoading(false);
        const err = toReadError(rawErr);
        if (err.kind === "presence_required") {
          handlePresenceRequiredCleanup();
          onPresenceRequired();
        } else if (err.kind === "route_not_found") {
          setRouteMissing(true);
        } else if (isConnectionOrProtocolError(err)) {
          onConnectionIssue(err);
        } else {
          onToast(presentAppError(err).body, "error");
        }
      }
    },
    [
      activeSessionRef,
      handlePresenceRequiredCleanup,
      mountedRef,
      onConnectionIssue,
      onPresenceRequired,
      onTargetConfirmedGone,
      onToast,
      openSessionRaw,
      resetRebaseState,
      setActiveSession,
      setEventsLoading,
      setMissingSessionNotice,
      setOwnWordsModeByEvent,
      setSearchFocusContext,
      transport,
    ],
  );

  // Load top-level sessions list (A5 confirmed-deletion verification & B4 forced post-mutation sync).
  const loadSessionList = useCallback(
    async (opts: { background?: boolean; force?: boolean; isRetry?: boolean } = {}) => {
      const isBg = opts.background === true;
      if (isBg && submittingRef.current && !opts.force) {
        markDeferredRefresh({ list: true });
        return;
      }
      const reqId = ++listReqRef.current;

      if (!isBg) {
        setListLoading(true);
        setListError(null);
        setRouteMissing(false);
        loadedListPagesRef.current = 1;
      }

      try {
        const pagesToFetch = isBg ? Math.max(1, loadedListPagesRef.current) : 1;
        const merged: SessionListItemView[] = [];
        const seen = new Set<string>();
        let cursor: SessionListCursorView | null = null;
        let lastCursor: SessionListCursorView | null = null;

        for (let p = 0; p < pagesToFetch; p++) {
          const page = await transport.listSessions({
            project: projectFilterInput,
            provider: providerFilterInput,
            after: null,
            before: null,
            parent: { kind: "top_level" },
            limit: SESSIONS_PAGE_LIMIT,
            cursor,
            session_ids: null,
          });
          if (reqId !== listReqRef.current) return;
          for (const it of page.items) {
            if (!seen.has(it.session_id)) {
              seen.add(it.session_id);
              merged.push(it);
            }
          }
          lastCursor = page.next_cursor;
          if (!lastCursor) break;
          cursor = lastCursor;
        }

        lastLoadFailedRef.current = false;
        bgListFailedRef.current = false;
        autoRetryUsedRef.current = false;
        setListError(null);
        setRouteMissing(false);

        if (isBg) {
          const freshById = new Map(merged.map((s) => [s.session_id, s]));
          const curActive = activeSessionRef.current;

          // A5: Collect any displayed rows missing from the refreshed pages (+ active session if
          // missing, e.g. a child session) and verify via `session_ids` before removing!
          const missingIdsSet = new Set<string>();
          for (const old of sessionsRef.current) {
            if (!freshById.has(old.session_id)) {
              missingIdsSet.add(old.session_id);
            }
          }
          if (curActive && !freshById.has(curActive.session_id)) {
            missingIdsSet.add(curActive.session_id);
          }

          let confirmedDeleted = new Set<string>();
          let verifiedById = new Map<string, SessionListItemView>();
          const missingIds = Array.from(missingIdsSet);

          if (missingIds.length > 0) {
            // NB #5 + Blocking #4a: Verify missing IDs in <= 100 batches; rethrow `presence_required`
            // and only remove IDs confirmed missing by a succeeding batch.
            const verified = await fetchSessionsByIdsBatched(
              transport,
              missingIds,
              () => mountedRef.current && reqId === listReqRef.current,
            );
            if (!mountedRef.current || reqId !== listReqRef.current) return;
            verifiedById = verified.verifiedById;
            confirmedDeleted = verified.confirmedDeleted;
          }

          setSessions((prev) => {
            if (prev.length === 0) return merged;
            return prev
              .filter((old) => !confirmedDeleted.has(old.session_id))
              .map((old) => freshById.get(old.session_id) ?? verifiedById.get(old.session_id) ?? old);
          });

          if (confirmedDeleted.size > 0) {
            for (const id of confirmedDeleted) {
              onTargetConfirmedGone?.({ kind: "session", sessionId: id });
            }
            setExpandedIds((prev) => {
              let changed = false;
              const next = new Set(prev);
              for (const id of confirmedDeleted) {
                if (next.delete(id)) changed = true;
              }
              return changed ? next : prev;
            });
            setChildrenByParent((prev) => {
              let changed = false;
              const next = new Map<string, SessionChildState>();
              for (const [parentId, st] of prev.entries()) {
                if (confirmedDeleted.has(parentId)) {
                  changed = true;
                  continue;
                }
                const kept = st.items.filter((c) => !confirmedDeleted.has(c.session_id));
                if (kept.length !== st.items.length) {
                  changed = true;
                  next.set(parentId, { ...st, items: kept });
                } else {
                  next.set(parentId, st);
                }
              }
              return changed ? next : prev;
            });
          }

          if (curActive) {
            if (confirmedDeleted.has(curActive.session_id)) {
              handleConfirmedSessionDeleted(curActive.session_id);
            } else {
              const updatedActive =
                freshById.get(curActive.session_id) ?? verifiedById.get(curActive.session_id);
              if (
                updatedActive &&
                activeSessionRef.current?.session_id === curActive.session_id
              ) {
                const becamePurged = !curActive.text_purged && updatedActive.text_purged;
                activeSessionRef.current = updatedActive;
                setActiveSession(updatedActive);
                if (becamePurged) {
                  // Round 5 Rule 3: If a conflict snapshot is already open and `sessionMemories`
                  // returned before `listSessions`, reconcile conflict evidence under `text_purged`.
                  const curDraft = savedDraftRef.current;
                  if (curDraft && (curDraft.conflictLatest || curDraft.conflictPendingItem)) {
                    const freshCard =
                      memoriesRef.current.find((m) => m.memory.memory_id === curDraft.memoryId) ??
                      null;
                    const reconciled = reconcileSavedDraftConflictEvidence(curDraft, {
                      freshPending: freshCard?.pending ?? null,
                      absentMeansLeftPending: false,
                      sessionTextPurged: true,
                    });
                    if (reconciled !== curDraft) {
                      updateSavedDraft(reconciled);
                    }
                  }
                  // Round 4 Blocker #4 + Round 5 Rule 4: `text_purged` transitioned false -> true;
                  // immediately replace the event window (or queue deferred forceReplace if submitting).
                  void refreshVisibleEventsWindow({ forceReplaceWindow: true });
                }
              }
            }
          }

          // Refresh expanded child rows in place, preserving cursor state and verifying deletions.
          const expandedNow = Array.from(expandedIdsRef.current).filter(
            (id) => !confirmedDeleted.has(id),
          );
          if (expandedNow.length > 0) {
            await Promise.all(
              expandedNow.map(async (parentId) => {
                try {
                  const res = await transport.listSessions({
                    project: projectFilterInput,
                    provider: providerFilterInput,
                    after: null,
                    before: null,
                    parent: { kind: "children_of", session_id: parentId },
                    limit: CHILDREN_PAGE_LIMIT,
                    cursor: null,
                    session_ids: null,
                  });
                  if (!mountedRef.current) return;
                  const freshChildMap = new Map(res.items.map((c) => [c.session_id, c]));
                  const prevChildState = childrenByParentRef.current.get(parentId);
                  let deletedChildren = new Set<string>();
                  let verifiedChildById = new Map<string, SessionListItemView>();
                  if (prevChildState) {
                    const missingChildIds = prevChildState.items
                      .filter((c) => !freshChildMap.has(c.session_id))
                      .map((c) => c.session_id);
                    if (missingChildIds.length > 0) {
                      const verifiedChildren = await fetchSessionsByIdsBatched(
                        transport,
                        missingChildIds,
                        () => mountedRef.current && reqId === listReqRef.current,
                      );
                      deletedChildren = verifiedChildren.confirmedDeleted;
                      verifiedChildById = verifiedChildren.verifiedById;
                    }
                  }
                  if (!mountedRef.current || reqId !== listReqRef.current) return;
                  if (deletedChildren.size > 0) {
                    for (const childId of deletedChildren) {
                      onTargetConfirmedGone?.({ kind: "session", sessionId: childId });
                    }
                  }
                  setChildrenByParent((prev) => {
                    const next = new Map(prev);
                    const old = prev.get(parentId);
                    if (old && (old.items.length > res.items.length || old.nextCursor !== null)) {
                      // NB #5: Merge full verified rows for page-2+ children too so badges stay fresh!
                      const seenChildIds = new Set<string>();
                      const mergedOld = old.items
                        .filter((c) => !deletedChildren.has(c.session_id))
                        .map((c) => {
                          seenChildIds.add(c.session_id);
                          return (
                            freshChildMap.get(c.session_id) ??
                            verifiedChildById.get(c.session_id) ??
                            c
                          );
                        });
                      const newTop = res.items.filter((c) => !seenChildIds.has(c.session_id));
                      next.set(parentId, {
                        ...old,
                        loading: false,
                        error: null,
                        items: [...newTop, ...mergedOld],
                      });
                    } else {
                      next.set(parentId, {
                        loading: false,
                        loadingMore: false,
                        items: res.items,
                        nextCursor: res.next_cursor,
                        error: null,
                      });
                    }
                    return next;
                  });
                } catch (childErr) {
                  // Blocking #4a: Never swallow `presence_required` in background child refresh!
                  if (toReadError(childErr).kind === "presence_required") {
                    handlePresenceRequiredCleanup();
                    onPresenceRequired();
                  }
                }
              }),
            );
          }
          return;
        }

        setSessions(merged);
        setNextCursor(lastCursor);
        setListLoading(false);

        const target = pendingTargetRef.current;
        if (target) {
          pendingTargetRef.current = null;
          onConsumeTarget();
          await openSessionById(target.sessionId, {
            focusEventId: target.focusEventId ?? null,
            focusMemoryId: target.focusMemoryId ?? null,
            locationNote: target.locationNote ?? null,
            searchHit: target.searchHit ?? null,
            onlyHumanOverride: target.focusEventId ? false : undefined,
          });
          return;
        }

        const restore = pendingRestoreRef.current;
        if (restore) {
          pendingRestoreRef.current = null;
          if (restore.sessionId) {
            // A10: Restore exact anchor message + screenY instead of stale raw scrollTop!
            const useAnchor =
              restore.anchorEventId !== null && restore.anchorScreenY !== null;
            const draftForRestore =
              savedDraftRef.current?.sessionId === restore.sessionId
                ? savedDraftRef.current.memoryId
                : null;
            await openSessionById(restore.sessionId, {
              onlyHumanOverride: restore.onlyHuman,
              focusMemoryId: draftForRestore,
              restoreAnchor: useAnchor
                ? {
                    eventId: restore.anchorEventId!,
                    ordinal: restore.anchorOrdinal,
                    screenY: restore.anchorScreenY!,
                    fallbackScrollTop: restore.scrollTop,
                  }
                : null,
              restoreScrollTop: useAnchor ? null : restore.scrollTop,
            });
            return;
          }
        }

        // A4: After re-verification / remount, automatically reopen the draft's owning session
        // and select its memory item so the inline editor restores seamlessly!
        const draftToRestore = savedDraftRef.current;
        if (draftToRestore?.sessionId) {
          await openSessionById(draftToRestore.sessionId, {
            focusMemoryId: draftToRestore.memoryId,
          });
          return;
        }

        const cur = activeSessionRef.current;
        if (cur) {
          const updated = merged.find((s) => s.session_id === cur.session_id);
          if (updated) {
            setActiveSession(updated);
            return;
          }
        }
        if (merged.length > 0) {
          await openSession(merged[0]!);
        } else {
          activeSessionRef.current = null;
          setActiveSession(null);
        }
      } catch (rawErr) {
        if (reqId !== listReqRef.current) return;
        const err = toReadError(rawErr);
        if (err.kind === "presence_required") {
          lastLoadFailedRef.current = false;
          handlePresenceRequiredCleanup();
          onPresenceRequired();
          return;
        }
        if (err.kind === "route_not_found") {
          lastLoadFailedRef.current = true;
          setRouteMissing(true);
          return;
        }
        lastLoadFailedRef.current = true;
        bgListFailedRef.current = isBg && activeSessionRef.current !== null;
        if (isConnectionOrProtocolError(err)) {
          if (!isBg || !activeSessionRef.current) {
            setListError(err);
          }
          if (!opts.isRetry) {
            onConnectionIssue(err);
          }
          return;
        }
        if (!isBg || !activeSessionRef.current) {
          setListError(err);
        }
      } finally {
        if (reqId === listReqRef.current) {
          setListLoading(false);
        }
      }
    },
    [
      activeSessionRef,
      handleConfirmedSessionDeleted,
      handlePresenceRequiredCleanup,
      markDeferredRefresh,
      memoriesRef,
      mountedRef,
      onConnectionIssue,
      onConsumeTarget,
      onPresenceRequired,
      onTargetConfirmedGone,
      openSession,
      openSessionById,
      projectFilterInput,
      providerFilterInput,
      refreshVisibleEventsWindow,
      savedDraftRef,
      setActiveSession,
      submittingRef,
      transport,
      updateSavedDraft,
    ],
  );

  useLayoutEffect(() => {
    reloadSessionListBgRef.current = (force?: boolean) =>
      loadSessionList({ background: true, force });
  }, [loadSessionList]);

  useEffect(() => {
    let cancelled = false;
    autoRetryUsedRef.current = false;
    void Promise.resolve().then(() => {
      if (!cancelled) {
        void loadSessionList({ background: false });
      }
    });
    return () => {
      cancelled = true;
    };
  }, [loadSessionList]);

  // Handle new jump target arriving while ConversationsPage is already mounted.
  useEffect(() => {
    if (!initialTarget) return;
    pendingTargetRef.current = initialTarget;
    let cancelled = false;
    void Promise.resolve().then(() => {
      if (!cancelled && !listLoading) {
        const t = pendingTargetRef.current;
        if (t) {
          pendingTargetRef.current = null;
          onConsumeTarget();
          void openSessionById(t.sessionId, {
            focusEventId: t.focusEventId ?? null,
            focusMemoryId: t.focusMemoryId ?? null,
            locationNote: t.locationNote ?? null,
            searchHit: t.searchHit ?? null,
            onlyHumanOverride: t.focusEventId ? false : undefined,
          });
        }
      }
    });
    return () => {
      cancelled = true;
    };
  }, [initialTarget, listLoading, onConsumeTarget, openSessionById]);

  // Background refresh on refreshToken bump (A5 + Round 5 Rule 4: defer if submitting; coalesce
  // with any deferred forceReplaceWindow when not submitting).
  useEffect(() => {
    if (refreshToken === lastRefreshTokenRef.current) return;
    lastRefreshTokenRef.current = refreshToken;
    if (submittingRef.current) {
      markDeferredRefresh({
        list: true,
        memories: true,
        events: true,
      });
      return;
    }
    const deferred = consumeDeferredRefresh();
    const forceReplace = Boolean(deferred?.forceReplaceWindow);
    let cancelled = false;
    void Promise.resolve().then(() => {
      if (!cancelled) {
        void loadSessionList({ background: true });
        void reloadActiveSessionMemories({ background: true });
        void refreshVisibleEventsWindow({ forceReplaceWindow: forceReplace });
      }
    });
    return () => {
      cancelled = true;
    };
  }, [
    consumeDeferredRefresh,
    loadSessionList,
    markDeferredRefresh,
    refreshToken,
    refreshVisibleEventsWindow,
    reloadActiveSessionMemories,
    submittingRef,
  ]);

  // Recovery signal: a successful probe, or a regular poll / window focus with a healthy daemon.
  // Failed background refreshes are replayed quietly until one succeeds; a failed first load of the
  // list keeps its single visible retry.
  useEffect(() => {
    if (reconnectToken === lastReconnectTokenRef.current) return;
    lastReconnectTokenRef.current = reconnectToken;
    let cancelled = false;
    void Promise.resolve().then(() => {
      if (cancelled) return;
      if (lastLoadFailedRef.current) {
        if (bgListFailedRef.current) {
          void loadSessionList({ background: true, isRetry: true });
        } else if (!autoRetryUsedRef.current) {
          autoRetryUsedRef.current = true;
          void loadSessionList({ background: false });
        }
      }
      retryFailedRefreshes();
    });
    return () => {
      cancelled = true;
    };
  }, [loadSessionList, reconnectToken, retryFailedRefreshes]);

  const loadMoreSessions = useCallback(async () => {
    if (!nextCursor || listLoadingMore || submitting) return;
    const moreId = ++moreReqRef.current;
    const listEpoch = listReqRef.current;
    setListLoadingMore(true);
    try {
      const page = await transport.listSessions({
        project: projectFilterInput,
        provider: providerFilterInput,
        after: null,
        before: null,
        parent: { kind: "top_level" },
        limit: SESSIONS_PAGE_LIMIT,
        cursor: nextCursor,
        session_ids: null,
      });
      if (moreReqRef.current !== moreId || listReqRef.current !== listEpoch) return;
      loadedListPagesRef.current += 1;
      setSessions((prev) => {
        const seen = new Set(prev.map((s) => s.session_id));
        const extra = page.items.filter((s) => !seen.has(s.session_id));
        return [...prev, ...extra];
      });
      setNextCursor(page.next_cursor);
    } catch (rawErr) {
      if (moreReqRef.current !== moreId) return;
      const err = toReadError(rawErr);
      if (err.kind === "presence_required") {
        handlePresenceRequiredCleanup();
        onPresenceRequired();
      } else if (isConnectionOrProtocolError(err)) {
        onConnectionIssue(err);
      } else {
        onToast(presentAppError(err).body, "error");
      }
    } finally {
      if (moreReqRef.current === moreId) {
        setListLoadingMore(false);
      }
    }
  }, [
    handlePresenceRequiredCleanup,
    listLoadingMore,
    nextCursor,
    onConnectionIssue,
    onPresenceRequired,
    onToast,
    projectFilterInput,
    providerFilterInput,
    submitting,
    transport,
  ]);

  const toggleExpandSession = useCallback(
    async (session: SessionListItemView) => {
      const id = session.session_id;
      const alreadyExpanded = expandedIds.has(id);
      setExpandedIds((prev) => {
        const next = new Set(prev);
        if (alreadyExpanded) {
          next.delete(id);
        } else {
          next.add(id);
        }
        return next;
      });
      if (alreadyExpanded || childrenByParent.has(id)) {
        return;
      }

      setChildrenByParent((prev) => {
        const next = new Map(prev);
        next.set(id, {
          loading: true,
          loadingMore: false,
          items: [],
          nextCursor: null,
          error: null,
        });
        return next;
      });
      try {
        const res = await transport.listSessions({
          project: projectFilterInput,
          provider: providerFilterInput,
          after: null,
          before: null,
          parent: { kind: "children_of", session_id: id },
          limit: CHILDREN_PAGE_LIMIT,
          cursor: null,
          session_ids: null,
        });
        if (!mountedRef.current) return;
        setChildrenByParent((prev) => {
          const next = new Map(prev);
          next.set(id, {
            loading: false,
            loadingMore: false,
            items: res.items,
            nextCursor: res.next_cursor,
            error: null,
          });
          return next;
        });
      } catch (rawErr) {
        if (!mountedRef.current) return;
        const err = toReadError(rawErr);
        if (err.kind === "presence_required") {
          handlePresenceRequiredCleanup();
          onPresenceRequired();
          return;
        }
        setChildrenByParent((prev) => {
          const next = new Map(prev);
          next.set(id, {
            loading: false,
            loadingMore: false,
            items: [],
            nextCursor: null,
            error: presentAppError(err).body,
          });
          return next;
        });
      }
    },
    [
      childrenByParent,
      expandedIds,
      handlePresenceRequiredCleanup,
      mountedRef,
      onPresenceRequired,
      projectFilterInput,
      providerFilterInput,
      transport,
    ],
  );

  // B13: Paginate remaining child sessions when a parent has > 200 direct children.
  const loadMoreChildren = useCallback(
    async (parentId: string) => {
      const current = childrenByParentRef.current.get(parentId);
      if (!current || !current.nextCursor || current.loadingMore || current.loading) {
        return;
      }
      const cursor = current.nextCursor;
      setChildrenByParent((prev) => {
        const next = new Map(prev);
        const cur = prev.get(parentId);
        if (cur) {
          next.set(parentId, { ...cur, loadingMore: true, error: null });
        }
        return next;
      });

      try {
        const res = await transport.listSessions({
          project: projectFilterInput,
          provider: providerFilterInput,
          after: null,
          before: null,
          parent: { kind: "children_of", session_id: parentId },
          limit: CHILDREN_PAGE_LIMIT,
          cursor,
          session_ids: null,
        });
        if (!mountedRef.current) return;
        setChildrenByParent((prev) => {
          const next = new Map(prev);
          const cur = prev.get(parentId);
          if (!cur) return prev;
          const seen = new Set(cur.items.map((c) => c.session_id));
          const extra = res.items.filter((c) => !seen.has(c.session_id));
          next.set(parentId, {
            loading: false,
            loadingMore: false,
            items: [...cur.items, ...extra],
            nextCursor: res.next_cursor,
            error: null,
          });
          return next;
        });
      } catch (rawErr) {
        if (!mountedRef.current) return;
        const err = toReadError(rawErr);
        if (err.kind === "presence_required") {
          handlePresenceRequiredCleanup();
          onPresenceRequired();
          return;
        }
        setChildrenByParent((prev) => {
          const next = new Map(prev);
          const cur = prev.get(parentId);
          if (cur) {
            next.set(parentId, { ...cur, loadingMore: false, error: presentAppError(err).body });
          }
          return next;
        });
      }
    },
    [
      handlePresenceRequiredCleanup,
      mountedRef,
      onPresenceRequired,
      projectFilterInput,
      providerFilterInput,
      transport,
    ],
  );

  // Focus & scroll to a specific pending card (loading its event window via `{ kind: "card" }` if
  // not yet loaded, A3/A4/A5/A11).
  const focusPendingCard = useCallback(
    async (memoryId: string) => {
      setActivePendingMemoryId(memoryId);
      const existingBox = layoutRef.current.cards.find((c) => c.id === memoryId);
      if (existingBox) {
        setScrollGoal({ kind: "card", memoryId }, true);
        return;
      }
      await loadWindowForCard(memoryId);
    },
    [layoutRef, loadWindowForCard, setActivePendingMemoryId, setScrollGoal],
  );

  useLayoutEffect(() => {
    focusPendingCardRef.current = focusPendingCard;
  }, [focusPendingCard]);

  const guardDirtyAction = useCallback(
    (proceed: () => void) => {
      if (isDirty) {
        setPendingConfirm({ kind: "discard_edit", onProceed: proceed });
      } else {
        proceed();
      }
    },
    [isDirty],
  );

  const captureReturnState = useCallback((): ConversationReturnState => {
    const snap = snapshotCurrentAnchor();
    return {
      sessionId: activeSessionRef.current?.session_id ?? null,
      projectFilter,
      providerFilter,
      onlyHuman: onlyHumanRef.current,
      anchorEventId: snap?.eventId ?? null,
      anchorOrdinal: snap?.ordinal ?? null,
      anchorScreenY: snap?.screenY ?? null,
      scrollTop: scrollerRef.current?.scrollTop ?? 0,
    };
  }, [activeSessionRef, onlyHumanRef, projectFilter, providerFilter, scrollerRef, snapshotCurrentAnchor]);

  // Dock actions sharing exact `usePendingReviewSubmit` controller (§14.5, A1, A2, A4, Blocking #1/#2, Round 4 #2).
  const handleDockApprove = useCallback(async () => {
    if (!activeVerifiedPendingItem || !activeCanEditHere || !activeCardSeen) {
      return;
    }
    await submitApprove(activeVerifiedPendingItem, {
      decision: null,
      staleLocked: dockSubmitLocked,
      bodySeen: activeBodySeen,
      bodyUnseenMessage: "请先看完整条记忆的正文末尾后再批准。",
    });
  }, [
    activeBodySeen,
    activeCanEditHere,
    activeCardSeen,
    activeVerifiedPendingItem,
    dockSubmitLocked,
    submitApprove,
  ]);

  const handleDockDismiss = useCallback(async () => {
    if (!activeVerifiedPendingItem || !activeCanEditHere || !activeCardSeen) {
      return;
    }
    await submitDismiss(activeVerifiedPendingItem, { staleLocked: dockSubmitLocked });
  }, [
    activeCanEditHere,
    activeCardSeen,
    activeVerifiedPendingItem,
    dockSubmitLocked,
    submitDismiss,
  ]);

  const handleDockStartEdit = useCallback(() => {
    if (
      !activePendingItem ||
      !activePendingDisplayedVersion ||
      !activeCanEditHere ||
      !activeCardSeen ||
      submitting ||
      dockSubmitLocked
    ) {
      return;
    }
    const beginEdit = () => {
      resetRebaseState();
      const d = draftFromDisplayed(activePendingDisplayedVersion);
      setActivePendingMemoryId(activePendingItem.memory_id);
      updateSavedDraft({
        memoryId: activePendingItem.memory_id,
        sessionId: activeSessionRef.current?.session_id ?? null,
        editSessionId: nextEditSessionId(),
        draft: d,
        baseline: d,
        basePending: activeVerifiedPendingItem,
        conflictLatest: null,
      });
      // A1: Always scroll to the card when entering edit mode so the editor comes into view!
      void focusPendingCard(activePendingItem.memory_id);
    };
    // A4: If an unsaved dirty draft for another memory exists, ask before overwriting it!
    if (savedDraft && savedDraft.memoryId !== activePendingItem.memory_id) {
      guardDirtyAction(beginEdit);
    } else {
      beginEdit();
    }
  }, [
    activeCanEditHere,
    activeCardSeen,
    activePendingDisplayedVersion,
    activePendingItem,
    activeSessionRef,
    activeVerifiedPendingItem,
    dockSubmitLocked,
    focusPendingCard,
    guardDirtyAction,
    resetRebaseState,
    savedDraft,
    setActivePendingMemoryId,
    submitting,
    updateSavedDraft,
  ]);

  const handleDockSaveEdit = useCallback(async () => {
    if (
      !activeVerifiedPendingItem ||
      !editDraft ||
      !activeCanEditHere ||
      !editorVisible ||
      dockSubmitLocked
    ) {
      return;
    }
    await submitEditAndApprove(activeVerifiedPendingItem, editDraft, {
      decision: null,
      staleLocked: dockSubmitLocked,
      bodySeen: activeBodySeen,
      editorBodySeen: activeEditorBodySeen,
      bodyUnseenMessage: "请先看完整条记忆的正文末尾（或在编辑框里滚到正文末尾）后再保存。",
    });
  }, [
    activeBodySeen,
    activeCanEditHere,
    activeEditorBodySeen,
    activeVerifiedPendingItem,
    dockSubmitLocked,
    editDraft,
    editorVisible,
    submitEditAndApprove,
  ]);

  // Blocking #2 (2a–2f + NB #8 + #1c): Unified conflict rebase state machine.
  // - Locks submit while reloading while keeping editor inputs editable (2a).
  // - Preserves live typed draft on return, updating ONLY base fields + fresh editSessionId (2b, 1c).
  // - Validates EVERY field against user's inspected conflict; any change surfaces as a new conflict (2c).
  // - On reload failure, stays locked with draft intact and Retry button; never emits switched toast (2d).
  // - Discards late responses if session/memory/draft/mask changed in flight (2e).
  // - If rebased proposal became restricted, preserves draft, removes Save, guides to PendingReviewsPage (2f).
  const runAdoptConflictBase = useCallback(
    async (
      latestHead: MemoryDetailView,
      confirmedPendingOverride?: PendingReviewItemView | null,
    ) => {
      const curSession = activeSessionRef.current;
      const startDraft = savedDraftRef.current;
      if (!curSession || !startDraft) return;

      const sessionId = curSession.session_id;
      const memoryId = startDraft.memoryId;
      const confirmedPending =
        confirmedPendingOverride !== undefined
          ? confirmedPendingOverride
          : (startDraft.conflictPendingItem ?? null);

      const reqId = ++rebaseReqRef.current;
      setRebaseState({
        kind: "loading",
        reqId,
        sessionId,
        memoryId,
        latestHead,
        confirmedPending,
      });

      const snapRes = await fetchActiveSessionMemoriesSnapshot(sessionId);

      // 2e: Discard late result if unmounted, superseded, session switched, draft cleared, or memory changed!
      const liveDraft = savedDraftRef.current;
      if (
        !mountedRef.current ||
        reqId !== rebaseReqRef.current ||
        activeSessionRef.current?.session_id !== sessionId ||
        !liveDraft ||
        liveDraft.memoryId !== memoryId
      ) {
        return;
      }

      if (snapRes.kind === "stale") {
        setRebaseState({ kind: "idle" });
        return;
      }

      if (snapRes.kind === "not_found") {
        setRebaseState({ kind: "idle" });
        handleConfirmedSessionDeleted(sessionId);
        return;
      }

      if (snapRes.kind === "error") {
        // 2d: Keep submit locked, keep draft intact, offer Retry, NEVER toast switched!
        const err = snapRes.error;
        if (err.kind === "presence_required") {
          handlePresenceRequiredCleanup();
          onPresenceRequired();
          return;
        }
        if (isConnectionOrProtocolError(err)) {
          onConnectionIssue(err);
        }
        setRebaseState({
          kind: "error",
          sessionId,
          memoryId,
          latestHead,
          confirmedPending,
          message: presentAppError(err).body,
        });
        return;
      }

      const memRes = snapRes.data;
      const refreshedCard =
        memRes.items.find((m) => m.memory.memory_id === memoryId) ?? null;

      // Case 1: Memory left pending (approved/dismissed/purged elsewhere) -> commit with `mode: "auto"`
      // (drops its base/lock without unlocking sibling cards), clear conflict banner, keep draft!
      if (!refreshedCard || !refreshedCard.pending) {
        commitSessionMemories(memRes, { mode: "auto" });
        setRebaseState({ kind: "idle" });
        updateSavedDraft({
          ...liveDraft,
          conflictLatest: null,
          conflictPendingItem: null,
        });
        return;
      }

      // Case 2 (2f + NB #8): Proposal became restricted (supersede, archive, stale, mismatch) ->
      // commit with `mode: "auto", justHandledMemoryId: memoryId` so the confirmed restricted card
      // replaces the screen immediately while preserving any sibling card locks!
      if (!canEditPendingInConversation(refreshedCard)) {
        commitSessionMemories(memRes, { mode: "auto", justHandledMemoryId: memoryId });
        setRebaseState({ kind: "idle" });
        updateSavedDraft({
          ...liveDraft,
          conflictLatest: null,
          conflictPendingItem: null,
        });
        return;
      }

      // Case 3 (2c + Round 4 NB #4 / R3 + Round 5 Rule 1): Returned proposal differs in ANY field
      // from what the user just inspected & confirmed -> commit with `mode: "auto"` (keeps card
      // locked & verified base unchanged while dropping vanished siblings and purged quotes), and
      // surface the new proposal as a fresh conflict for inspection!
      if (
        !doesPendingMatchConfirmedConflict(latestHead, confirmedPending, refreshedCard.pending)
      ) {
        commitSessionMemories(memRes, { mode: "auto" });
        const nextConflictDetail = synthesizeDetailFromPending(refreshedCard.pending, sessionId);
        updateSavedDraft({
          ...liveDraft,
          conflictLatest: nextConflictDetail,
          conflictPendingItem: refreshedCard.pending,
          unknownOutcomeNotice: false,
        });
        setRebaseState({ kind: "idle" });
        return;
      }

      // Case 4 (2b + 1c + Round 4 Blocker #2 + Round 5 Rule 1/Rule 2): Exact match with confirmed
      // proposal -> accept ONLY this card (other locked cards were not inspected and stay locked),
      // preserve LIVE typed draft text, and update base fields + `basePending` + `editSessionId`!
      const freshDv = resolveDisplayedVersion(refreshedCard.pending);
      commitSessionMemories(memRes, { mode: "auto", justHandledMemoryId: memoryId });
      setRebaseState({ kind: "idle" });
      updateSavedDraft({
        ...liveDraft,
        sessionId,
        editSessionId: nextEditSessionId(),
        draft: {
          ...liveDraft.draft,
          expectedVersion: freshDv.versionId,
          expectedContentHash: freshDv.contentHash,
        },
        baseline: draftFromDisplayed(freshDv),
        basePending: refreshedCard.pending,
        conflictLatest: null,
        conflictPendingItem: null,
        unknownOutcomeNotice: false,
      });
      onToast("已切换到最新版本作为修改基础，可重新提交。", "success");
    },
    [
      activeSessionRef,
      commitSessionMemories,
      fetchActiveSessionMemoriesSnapshot,
      handleConfirmedSessionDeleted,
      handlePresenceRequiredCleanup,
      mountedRef,
      onConnectionIssue,
      onPresenceRequired,
      onToast,
      savedDraftRef,
      updateSavedDraft,
    ],
  );

  // Keyboard shortcuts bound in useLayoutEffect (Section C) and guarded by card/body visibility,
  // rebase/conflict locks, and unified editability predicate (A1, A2, Blocking #1/#2, §14.5).
  useLayoutEffect(() => {
    const onKeyDown = (e: KeyboardEvent) => {
      if (e.repeat || e.metaKey || e.ctrlKey || e.altKey || e.shiftKey) return;
      if (submitting || editing || pendingConfirm !== null || dockSubmitLocked) return;
      if (!activePendingItem || !activeCanEditHere) {
        return;
      }

      const isInteractive = (node: EventTarget | null): boolean => {
        if (!(node instanceof HTMLElement)) return false;
        const tag = node.tagName;
        if (
          tag === "INPUT" ||
          tag === "TEXTAREA" ||
          tag === "SELECT" ||
          tag === "BUTTON" ||
          tag === "A"
        ) {
          return true;
        }
        if (node.isContentEditable) return true;
        return node.closest('[role="dialog"]') !== null;
      };
      if (isInteractive(e.target) || isInteractive(document.activeElement)) {
        return;
      }

      if (e.key === "Enter") {
        if (!activeCardSeen || !activeBodySeen) return;
        e.preventDefault();
        void handleDockApprove();
      } else if (e.key === "Backspace") {
        if (!activeCardSeen) return;
        e.preventDefault();
        void handleDockDismiss();
      }
    };

    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, [
    activeBodySeen,
    activeCanEditHere,
    activeCardSeen,
    activePendingItem,
    dockSubmitLocked,
    editing,
    handleDockApprove,
    handleDockDismiss,
    pendingConfirm,
    submitting,
  ]);

  const knownProviders = useMemo(() => {
    const base = new Set(["claude_code", "codex", "antigravity"]);
    for (const s of sessions) {
      if (s.provider) base.add(s.provider);
    }
    return Array.from(base);
  }, [sessions]);

  if (routeMissing) {
    return (
      <RouteMissingView
        pageLabel="对话"
        onRetry={() => {
          autoRetryUsedRef.current = false;
          void loadSessionList({ background: false });
        }}
      />
    );
  }

  const activeSessionTitle = activeSession ? formatSessionDisplayTitle(activeSession) : "";
  const activeSessionHasHiddenChars = Boolean(
    activeSession?.hidden_chars || events.some((e) => e.hidden_chars),
  );
  const hasDock = pendingReviewItems.length > 0;

  return (
    <section className="panes conv-panes" aria-label="对话">
      <ConversationSessionList
        sessions={sessions}
        childrenByParent={childrenByParent}
        expandedIds={expandedIds}
        selectedSessionId={activeSession?.session_id ?? null}
        projects={projects}
        knownProviders={knownProviders}
        projectFilter={projectFilter}
        providerFilter={providerFilter}
        loading={listLoading}
        loadingMore={listLoadingMore}
        hasMore={nextCursor !== null}
        error={listError}
        disabled={submitting}
        onChangeProjectFilter={(next) =>
          guardDirtyAction(() => {
            resetRebaseState();
            updateSavedDraft(null);
            setExpandedIds(new Set());
            setChildrenByParent(new Map());
            setProjectFilter(next);
          })
        }
        onChangeProviderFilter={(next) =>
          guardDirtyAction(() => {
            resetRebaseState();
            updateSavedDraft(null);
            setExpandedIds(new Set());
            setChildrenByParent(new Map());
            setProviderFilter(next);
          })
        }
        onSelectSession={(s) =>
          guardDirtyAction(() => {
            resetRebaseState();
            updateSavedDraft(null);
            void openSession(s);
          })
        }
        onToggleExpand={(s) => void toggleExpandSession(s)}
        onLoadMoreChildren={(parentId) => void loadMoreChildren(parentId)}
        onLoadMore={() => void loadMoreSessions()}
        onRetry={() => {
          autoRetryUsedRef.current = false;
          void loadSessionList({ background: false });
        }}
      />

      <div ref={detailPaneRef} className="detail-pane conv-detail-pane">
        {showPreservedDraftPanel && savedDraft && preservedDraftReason && (
          <div className="notice-card notice-warning conv-preserved-draft" role="alert">
            <Icon name="warning" className="notice-icon-warn" />
            <div className="notice-body">
              <p className="notice-title">
                {preservedDraftReason === "session_deleted"
                  ? "草稿已为你保留"
                  : preservedDraftReason === "load_failed"
                    ? "暂时未能读取这条记忆的最新待审状态"
                    : preservedDraftReason === "restricted_pending"
                      ? "这条提议已变更，需在待审页处理"
                      : preservedDraftReason === "truncated"
                        ? "这段对话的记忆较多，未载入这条记忆的待审状态"
                        : preservedDraftReason === "unknown_outcome"
                          ? "这条已不在待审里，上次保存结果未知（可能已经保存）"
                          : "这条已不在待审里"}
              </p>
              <p className="muted">
                {preservedDraftReason === "load_failed"
                  ? "你的草稿已完整保留在下方。请重新读取，或先复制文字、前往记忆页核对。"
                  : preservedDraftReason === "restricted_pending"
                    ? "你的草稿已完整保留在下方。这条提议目前包含需在待审页确认的内容，请前往待审页处理，或复制文字后放弃。"
                    : "你的草稿已完整保留在下方。你可以复制文字、前往记忆页核对最新状态，或确认后放弃。"}
              </p>
              <p className="bidi-isolate">标题：{savedDraft.draft.title}</p>
              {savedDraft.draft.reason.trim() && (
                <p className="bidi-isolate">修改理由：{savedDraft.draft.reason}</p>
              )}
              <textarea
                className="field field-textarea"
                aria-label="保留的草稿正文"
                rows={4}
                readOnly
                value={savedDraft.draft.body}
              />
              <div className="notice-actions">
                {preservedDraftReason === "load_failed" && activeSession && (
                  <button
                    type="button"
                    className="btn btn-primary"
                    disabled={submitting}
                    onClick={() => void openSession(activeSession, { focusMemoryId: savedDraft.memoryId })}
                  >
                    重新读取
                  </button>
                )}
                {preservedDraftReason === "restricted_pending" && (
                  <button
                    type="button"
                    className="btn btn-primary"
                    disabled={submitting}
                    onClick={() => {
                      const ret = captureReturnState();
                      onOpenPendingMemory(savedDraft.memoryId, ret);
                    }}
                  >
                    去待审页处理
                  </button>
                )}
                <button
                  type="button"
                  className="btn"
                  onClick={() => copyDraftText(savedDraft.draft.body, onToast)}
                >
                  复制草稿
                </button>
                <button
                  type="button"
                  className="btn"
                  disabled={submitting}
                  onClick={() => {
                    const ret = captureReturnState();
                    onOpenMemoryDetail({ memoryId: savedDraft.memoryId, versionId: null }, ret);
                  }}
                >
                  去记忆页核对
                </button>
                <button
                  type="button"
                  className="btn"
                  disabled={submitting}
                  onClick={() =>
                    setPendingConfirm({
                      kind: "discard_edit",
                      onProceed: () => {
                        resetRebaseState();
                        updateSavedDraft(null);
                      },
                    })
                  }
                >
                  放弃草稿
                </button>
              </div>
            </div>
          </div>
        )}

        {missingSessionNotice ? (
          <div className="center-state">
            <div className="center-state-card">
              <Icon name="chat" size={44} />
              <h2 className="center-state-title">{missingSessionNotice}</h2>
              <p className="muted">你可以从左侧列表选择其他对话继续浏览。</p>
            </div>
          </div>
        ) : !activeSession ? (
          <div className="center-state">
            <div className="center-state-card">
              <Icon name="chat" size={44} />
              <h2 className="center-state-title">
                {listLoading ? "正在读取对话…" : "没有可显示的对话"}
              </h2>
              <p className="muted">
                {listLoading
                  ? "请稍候。"
                  : "换一个项目或来源筛选试试，或等待新的对话采集入库。"}
              </p>
            </div>
          </div>
        ) : (
          <>
            <div
              ref={scrollerRef}
              className={hasDock ? "conv-scroll conv-scroll-with-dock" : "conv-scroll"}
              onScroll={handleDetailScroll}
            >
              <div className="conv-inner">
                <div className="conv-header">
                  <div className="conv-header-main">
                    <h2 className="detail-title bidi-isolate">{activeSessionTitle}</h2>
                    <p className="detail-meta-row">
                      <span>{providerLabel(activeSession.provider)}</span>
                      <span>·</span>
                      <span className="bidi-isolate">
                        {sessionProjectLabel(activeSession.project_id, projects)}
                      </span>
                      <span>·</span>
                      <span>{formatSessionHeaderTime(activeSession)}</span>
                      <span>·</span>
                      <span>{eventsTotal || activeSession.event_count} 条</span>
                      <span>·</span>
                      <span>
                        记下 {memoriesTotal} 条
                        {memoriesPendingTotal > 0 ? `，其中 ${memoriesPendingTotal} 条等你决定` : ""}
                      </span>
                    </p>

                    {(activeSession.parent_session_id !== null ||
                      activeSession.child_count > 0) && (
                      <div className="conv-hierarchy-bar">
                        {activeSession.parent_session_id !== null && (
                          <button
                            type="button"
                            className="link-btn"
                            disabled={submitting}
                            onClick={() =>
                              guardDirtyAction(() => {
                                resetRebaseState();
                                updateSavedDraft(null);
                                void openSessionById(activeSession.parent_session_id!);
                              })
                            }
                          >
                            <Icon name="arrow_left" size={16} />
                            <span>回到父会话</span>
                          </button>
                        )}
                        {activeSession.child_count > 0 && (
                          <button
                            type="button"
                            className="link-btn"
                            disabled={submitting}
                            onClick={() => void toggleExpandSession(activeSession)}
                          >
                            <Icon name="branch_fork" size={16} />
                            <span>{activeSession.child_count} 个子会话</span>
                          </button>
                        )}
                      </div>
                    )}
                  </div>

                  <div className="conv-header-actions">
                    <label className="conv-only-human-toggle">
                      <input
                        type="checkbox"
                        className="checkbox-input"
                        checked={onlyHuman}
                        disabled={eventsLoading || submitting}
                        onChange={() => void handleToggleOnlyHuman()}
                      />
                      <span>只看我说的</span>
                    </label>
                    {onRequestUndoSession &&
                      (memoriesTotal > 0 ||
                        (memoriesLoadStatus !== "loaded" && activeSession.memory_count > 0)) && (
                        <button
                          type="button"
                          className="btn btn-compact"
                          disabled={submitting}
                          onClick={() =>
                            guardDirtyAction(() => {
                              resetRebaseState();
                              updateSavedDraft(null);
                              onRequestUndoSession(
                                activeSession.provider,
                                activeSession.native_session_id,
                                activeSessionTitle,
                              );
                            })
                          }
                        >
                          <Icon name="arrow_undo" size={16} />
                          <span>撤销它写入的记忆…</span>
                        </button>
                      )}
                    {onRequestPurge && (
                      <button
                        type="button"
                        className="btn btn-compact btn-danger-subtle"
                        disabled={submitting}
                        onClick={() =>
                          guardDirtyAction(() => {
                            resetRebaseState();
                            updateSavedDraft(null);
                            onRequestPurge(
                              { kind: "session", id: activeSession.session_id },
                              activeSessionTitle,
                            );
                          })
                        }
                      >
                        <Icon name="delete" size={16} />
                        <span>永久删除这段对话…</span>
                      </button>
                    )}
                  </div>
                </div>

                {locationNotice && (
                  <div className="notice-card notice-warning" role="status">
                    <Icon name="info" className="notice-icon-warn" />
                    <span className="notice-body">{locationNotice}</span>
                  </div>
                )}

                {missingItemNotice && (
                  <div className="notice-card notice-warning" role="status">
                    <Icon name="warning" className="notice-icon-warn" />
                    <span className="notice-body">{missingItemNotice}</span>
                  </div>
                )}

                {memoriesTruncated && (
                  <div className="notice-card notice-warning" role="status">
                    <Icon name="info" className="notice-icon-warn" />
                    <span className="notice-body">
                      这段对话的记忆较多，只显示了前 {memories.length} 条（共 {memoriesTotal} 条）。
                    </span>
                  </div>
                )}

                {(activeCardLocked || draftBaseMismatch) && (
                  <div className="notice-card notice-warning" role="alert">
                    <Icon name="warning" className="notice-icon-warn" />
                    <div className="notice-body">
                      <p className="notice-title">这段对话的待审记忆刚才在别处发生了变化</p>
                      <p className="muted">
                        {editing && (isDirty || draftBaseMismatch)
                          ? "你的修改已完整保留，暂时不能保存。请先核对最新版本，再决定是否接着改。"
                          : "已暂停底部操作栏提交，请重新读取最新状态后再决定。"}
                      </p>
                    </div>
                    <div className="notice-actions">
                      {editing && (isDirty || draftBaseMismatch) && savedDraft && (
                        <button
                          type="button"
                          className="btn"
                          disabled={submitting}
                          onClick={() => void loadConflictProposal(savedDraft.memoryId)}
                        >
                          核对最新版本
                        </button>
                      )}
                      <button
                        type="button"
                        className="btn"
                        disabled={submitting}
                        onClick={() =>
                          guardDirtyAction(() => {
                            resetRebaseState();
                            updateSavedDraft(null);
                            // Accept only the card on the dock; other changed cards stay locked.
                            void reloadActiveSessionMemories({
                              background: false,
                              mode: "auto",
                              justHandledMemoryId: activePendingItem?.memory_id ?? null,
                            });
                          })
                        }
                      >
                        重新读取
                      </button>
                    </div>
                  </div>
                )}

                {activeSession.text_purged && (
                  <div className="notice-card notice-warning" role="status">
                    <Icon name="info" className="notice-icon-warn" />
                    <span className="notice-body">这段对话的正文内容已被清理。</span>
                  </div>
                )}

                {activeSessionHasHiddenChars && (
                  <div className="notice-card notice-warning" role="status">
                    <Icon name="warning" className="notice-icon-warn" />
                    <span className="notice-body">
                      这段对话包含不可见字符或控制字符，显示时已自动过滤。
                    </span>
                  </div>
                )}

                {detailError && (
                  <div className="notice-card notice-danger" role="alert">
                    <Icon name="error_circle" className="notice-icon-bad" />
                    <span className="notice-body">{detailError}</span>
                    <button
                      type="button"
                      className="btn"
                      onClick={() => void openSession(activeSession)}
                    >
                      重试
                    </button>
                  </div>
                )}

                {hasBefore && (
                  <div className="conv-pager-bar">
                    <button
                      type="button"
                      className="btn btn-compact"
                      disabled={loadingBefore || eventsLoading}
                      onClick={() => void loadBeforeEvents()}
                    >
                      {loadingBefore ? "正在加载更早的消息…" : "加载更早的消息"}
                    </button>
                  </div>
                )}

                {eventsLoading && events.length === 0 ? (
                  <p className="list-empty">正在读取对话内容…</p>
                ) : displayItems.length === 0 && resolvedAnchors.length === 0 ? (
                  <div className="conv-empty-session">
                    <Icon name="chat" size={28} />
                    <p className="notice-title">
                      {onlyHuman ? "这段对话里没有你发出的消息" : "这段对话里还没有消息"}
                    </p>
                    <p className="muted">
                      {onlyHuman
                        ? "取消勾选「只看我说的」可以查看完整记录。"
                        : "可能是刚创建的空会话，或内容尚未写入。"}
                    </p>
                  </div>
                ) : (
                  <div
                    key={activeSession.session_id}
                    ref={stageRef}
                    className={
                      layoutMode === "two-column"
                        ? "conv-stage conv-stage-two-col"
                        : "conv-stage conv-stage-single"
                    }
                    data-layout-mode={layoutMode}
                  >
                    {layoutMode === "two-column" && (
                      <svg
                        className="conv-connectors-layer"
                        width={28}
                        height={Math.max(1, Math.ceil(layout.totalHeight))}
                        aria-hidden="true"
                      >
                        {visibleCards.map((cBox) => {
                          if (
                            !cBox.tied ||
                            cBox.connectorFromY === null ||
                            cBox.connectorToY === null
                          ) {
                            return null;
                          }
                          const isActive = activePendingItem?.memory_id === cBox.id;
                          const cls = isActive
                            ? "conv-connector conv-connector-active"
                            : "conv-connector";
                          if (Math.abs(cBox.connectorFromY - cBox.connectorToY) < 1) {
                            return (
                              <line
                                key={cBox.id}
                                x1={0}
                                y1={cBox.connectorFromY}
                                x2={28}
                                y2={cBox.connectorToY}
                                className={cls}
                              />
                            );
                          }
                          return (
                            <path
                              key={cBox.id}
                              d={`M 0 ${cBox.connectorFromY} H 14 V ${cBox.connectorToY} H 28`}
                              className={cls}
                            />
                          );
                        })}
                      </svg>
                    )}

                    {visibleMessages.map((mBox) => {
                      const dItem = displayItems[mBox.index];
                      if (!dItem) return null;
                      const tiedInfo = tiedMessageInfo.get(mBox.index);
                      const isFocused =
                        focusedEventId !== null && dItem.eventIds.includes(focusedEventId);

                      return (
                        <ConversationMessageRow
                          key={dItem.id}
                          item={dItem}
                          top={mBox.top}
                          provider={activeSession.provider}
                          tied={mBox.hasTiedCard}
                          active={tiedInfo?.active === true}
                          focused={isFocused}
                          highlightQuote={tiedInfo?.quote ?? null}
                          highlightSpan={tiedInfo?.span ?? null}
                          rawEnabled={
                            dItem.kind === "message" && rawMessageIds.has(dItem.event.event_id)
                          }
                          ownWordsOverride={
                            dItem.kind === "message"
                              ? ownWordsModeByEvent.get(dItem.event.event_id)
                              : undefined
                          }
                          searchFocus={searchFocusContext}
                          sliceMap={sliceMap}
                          onToggleRaw={(eid) => {
                            lockAnchorNow();
                            setRawMessageIds((prev) => {
                              const next = new Set(prev);
                              if (next.has(eid)) next.delete(eid);
                              else next.add(eid);
                              return next;
                            });
                          }}
                          onSetOwnWordsMode={(eid, mode) => {
                            lockAnchorNow();
                            setOwnWordsModeByEvent((prev) => {
                              const next = new Map(prev);
                              next.set(eid, mode);
                              return next;
                            });
                          }}
                          onToggleHarnessGroup={(gid) => {
                            lockAnchorNow();
                            setExpandedHarnessIds((prev) => {
                              const next = new Set(prev);
                              if (next.has(gid)) next.delete(gid);
                              else next.add(gid);
                              return next;
                            });
                          }}
                          onLoadMoreText={(eid, nextFrom) => void handleLoadMoreText(eid, nextFrom)}
                          onFillTextGap={(eid, gapIdx, startOff, targetOff, targetEnd) =>
                            void handleFillTextGap(eid, gapIdx, startOff, targetOff, targetEnd)
                          }
                          onHeightChange={handleMessageHeightChange}
                          onRequestPurgeEvent={
                            onRequestPurge
                              ? (eid, excerpt) =>
                                  guardDirtyAction(() => {
                                    resetRebaseState();
                                    updateSavedDraft(null);
                                    onRequestPurge({ kind: "event", id: eid }, excerpt);
                                  })
                              : undefined
                          }
                        />
                      );
                    })}

                    {visibleCards.map((cBox) => {
                      const anchor = anchorByMemoryId.get(cBox.id);
                      if (!anchor) return null;
                      const memId = anchor.memory.memory.memory_id;
                      const cardVersionId = anchor.memory.memory.version_id;
                      const isCardActive = activePendingItem?.memory_id === memId;
                      const isCardEditing = editing && isCardActive;

                      return (
                        <ConversationMemoryCard
                          key={memId}
                          anchor={anchor}
                          top={cBox.top}
                          active={isCardActive}
                          localProcessedState={localProcessedStates[`${memId}:${cardVersionId}`]}
                          editing={isCardEditing}
                          savedDraft={isCardEditing ? savedDraft : null}
                          basePending={
                            (isCardEditing ? savedDraft?.basePending : null) ??
                            verifiedBases.get(memId) ??
                            anchor.memory.pending
                          }
                          submitting={submitting}
                          rebaseLoading={isCardEditing && rebaseState.kind === "loading"}
                          rebaseError={
                            isCardEditing && rebaseState.kind === "error"
                              ? rebaseState.message
                              : null
                          }
                          onRetryRebase={
                            isCardEditing && rebaseState.kind === "error"
                              ? () =>
                                  void runAdoptConflictBase(
                                    savedDraftRef.current?.conflictLatest ?? rebaseState.latestHead,
                                    savedDraftRef.current?.conflictPendingItem ??
                                      rebaseState.confirmedPending,
                                  )
                              : undefined
                          }
                          canRecordSeen={positioningSettled}
                          positionSettleTick={positionSettleTick}
                          scrollContainerRef={scrollerRef}
                          dockRef={dockRef}
                          onSelectCard={(id) => {
                            if (submitting) return;
                            if (anchor.memory.pending) {
                              guardDirtyAction(() => {
                                resetRebaseState();
                                updateSavedDraft(null);
                                void focusPendingCard(id);
                              });
                            }
                          }}
                          onDraftChange={(nextDraft: MemoryEditDraft) => {
                            const cur = savedDraftRef.current;
                            if (cur) {
                              updateSavedDraft({ ...cur, draft: nextDraft });
                            }
                          }}
                          onAdoptConflictBase={(latest) => void runAdoptConflictBase(latest)}
                          onOpenInMemories={(id, versionId) =>
                            guardDirtyAction(() => {
                              const ret = captureReturnState();
                              resetRebaseState();
                              updateSavedDraft(null);
                              onOpenMemoryDetail({ memoryId: id, versionId }, ret);
                            })
                          }
                          onOpenEffectiveInMemories={(id, effVersionId) =>
                            guardDirtyAction(() => {
                              const ret = captureReturnState();
                              resetRebaseState();
                              updateSavedDraft(null);
                              onOpenMemoryDetail(
                                {
                                  memoryId: id,
                                  versionId: effVersionId,
                                  preferredState: "effective",
                                },
                                ret,
                              );
                            })
                          }
                          onOpenInPending={(id) =>
                            guardDirtyAction(() => {
                              const ret = captureReturnState();
                              resetRebaseState();
                              updateSavedDraft(null);
                              onOpenPendingMemory(id, ret);
                            })
                          }
                          onCardSeen={handleCardSeen}
                          onBodyEndSeen={handleCardBodyEndSeen}
                          onEditorBodyEndSeen={handleEditorBodyEndSeen}
                          onEditorVisibleChange={handleEditorVisibleChange}
                          onHeightChange={handleCardHeightChange}
                        />
                      );
                    })}
                  </div>
                )}

                {hasAfter && (
                  <div className="conv-pager-bar">
                    <button
                      type="button"
                      className="btn btn-compact"
                      disabled={loadingAfter || eventsLoading}
                      onClick={() => void loadAfterEvents()}
                    >
                      {loadingAfter ? "正在加载后面的消息…" : "加载后面的消息"}
                    </button>
                  </div>
                )}
              </div>
            </div>

            {hasDock && (
              <ConversationPendingDock
                pendingItems={pendingReviewItems}
                activeIndex={activePendingIndex}
                activeCardTitle={activeSessionMemory?.memory.title}
                versionMismatch={activeVersionMismatch}
                submitting={submitting}
                editing={editing}
                staleLocked={dockSubmitLocked}
                activeCardSeen={activeCardSeen}
                activeBodySeen={activeBodySeen}
                editorVisible={editorVisible}
                dockRef={dockRef}
                onPrev={() => {
                  if (pendingReviewItems.length <= 1) return;
                  const nextIdx =
                    (activePendingIndex - 1 + pendingReviewItems.length) %
                    pendingReviewItems.length;
                  void focusPendingCard(pendingReviewItems[nextIdx]!.memory_id);
                }}
                onNext={() => {
                  if (pendingReviewItems.length <= 1) return;
                  const nextIdx = (activePendingIndex + 1) % pendingReviewItems.length;
                  void focusPendingCard(pendingReviewItems[nextIdx]!.memory_id);
                }}
                onJumpToActiveCard={() => {
                  if (activePendingItem) {
                    void focusPendingCard(activePendingItem.memory_id);
                  }
                }}
                onApprove={() => void handleDockApprove()}
                onStartEdit={handleDockStartEdit}
                onSaveEdit={() => void handleDockSaveEdit()}
                onCancelEdit={() =>
                  guardDirtyAction(() => {
                    resetRebaseState();
                    updateSavedDraft(null);
                  })
                }
                onDismiss={() => void handleDockDismiss()}
                onOpenInPendingPage={(id) =>
                  guardDirtyAction(() => {
                    const ret = captureReturnState();
                    resetRebaseState();
                    updateSavedDraft(null);
                    onOpenPendingMemory(id, ret);
                  })
                }
              />
            )}
          </>
        )}
      </div>

      {pendingConfirm?.kind === "discard_edit" && (
        <ConfirmDialog
          title="放弃尚未保存的修改？"
          description="你正在修改这条记忆，现在离开会丢掉刚才写的内容。"
          confirmLabel="放弃修改"
          cancelLabel="继续编辑"
          onConfirm={() => {
            const go = pendingConfirm.onProceed;
            setPendingConfirm(null);
            go();
          }}
          onCancel={() => setPendingConfirm(null)}
        />
      )}
    </section>
  );
}
