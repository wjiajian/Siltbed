import {
  useCallback,
  useEffect,
  useLayoutEffect,
  useReducer,
  useRef,
  useState,
  type MutableRefObject,
} from "react";
import type { ToastOptions } from "../App";
import type { DesktopTransport } from "../api/types";
import type {
  AppError,
  PendingReviewItemView,
  SessionEventItemView,
  SessionListItemView,
  SessionMemoryItemView,
} from "../bindings";
import type { LocalCardProcessedState } from "../components/ConversationMemoryCard";
import type { MessageSliceControl } from "../components/ConversationMessageRow";
import type { SavedEditDraft } from "../components/InlineEditor";
import type { SearchGoneTarget } from "../utils/navigation";
import {
  classifySessionMemoryEvidence,
  type ResolvedCardAnchor,
} from "../utils/conversationLayout";
import { isConnectionOrProtocolError, presentAppError, toReadError } from "../utils/error";
import { pendingSnapshotsEqual } from "../utils/expectedState";
import { resolveDisplayedVersion } from "../utils/pendingView";
import {
  cardLostAnyQuote,
  reconcileSavedDraftConflictEvidence,
  scrubEventFromSavedDraft,
  scrubEventFromSessionMemory,
} from "../utils/purgedEvidence";
import {
  fetchGapFillSlices,
  fetchLongEventQuoteSlice,
  hasQuoteInChunks,
  initLongMessageChunks,
  mergeTextSlice,
  resolveMessageDisplayMode,
  sliceFromEventText,
  stitchGapFill,
  type LongMessageChunks,
  type OwnWordsDisplayMode,
  type SearchHitLocation,
} from "../utils/longMessage";
import type { AnchorLock, PendingScrollGoal } from "./useConversationScroll";

const EVENTS_PAGE_LIMIT = 60;
const MEMORIES_PAGE_LIMIT = 200;
const MAX_MEMORIES_PAGES = 5;

export type MemoriesLoadStatus = "idle" | "loading" | "loaded" | "error";

export interface FetchedSessionMemories {
  found: boolean;
  items: SessionMemoryItemView[];
  total: number;
  pendingTotal: number;
  truncated: boolean;
}

export interface CommitSessionMemoriesOptions {
  mode: "reset" | "auto";
  isBackground?: boolean;
  justHandledMemoryId?: string | null;
}

export interface DeferredRefreshFlags {
  memories: boolean;
  events: boolean;
  forceReplaceWindow: boolean;
  list: boolean;
}

export type SessionMemoriesSnapshotResult =
  | { kind: "ok"; data: FetchedSessionMemories }
  | { kind: "not_found" }
  | { kind: "stale" }
  | { kind: "error"; error: AppError };

function compareEventKey(
  a: Pick<SessionEventItemView, "ordinal" | "event_id">,
  b: Pick<SessionEventItemView, "ordinal" | "event_id">,
): number {
  if (a.ordinal !== b.ordinal) return a.ordinal - b.ordinal;
  return a.event_id.localeCompare(b.event_id);
}

function mergeDeduplicatedEvents(
  existing: readonly SessionEventItemView[],
  incoming: readonly SessionEventItemView[],
): SessionEventItemView[] {
  const byKey = new Map<string, SessionEventItemView>();
  for (const ev of existing) {
    byKey.set(`${ev.ordinal}:${ev.event_id}`, ev);
  }
  for (const ev of incoming) {
    byKey.set(`${ev.ordinal}:${ev.event_id}`, ev);
  }
  return Array.from(byKey.values()).sort(compareEventKey);
}

/**
 * Merges a freshly fetched visible event window into existing paginated events (A5, NB #4b):
 * - Events INSIDE the refreshed window range `[winFirst, winLast]` are replaced by `fresh.items`,
 *   removing any events that were deleted.
 * - Already-loaded older/newer pages strictly OUTSIDE the refreshed window are preserved whenever
 *   `fresh.has_before` / `fresh.has_after` indicate events still exist beyond that edge.
 * - When trailing events are retained (`afterKept.length > 0`) and `fresh.has_after` is true,
 *   `hasAfter` stays `true` unless the server's total proves all events are already loaded!
 */
export function mergeRefreshedEventWindow(
  prev: readonly SessionEventItemView[],
  fresh: {
    items: readonly SessionEventItemView[];
    has_before: boolean;
    has_after: boolean;
    total?: number;
    human_total?: number;
  },
  opts: {
    prevHasBefore: boolean;
    prevHasAfter: boolean;
    onlyHuman?: boolean;
    deletedAnchorId?: string | null;
    deletedEventIds?: readonly string[];
  },
): {
  items: SessionEventItemView[];
  hasBefore: boolean;
  hasAfter: boolean;
  removedEventIds: string[];
} {
  const deletedSet = new Set<string>();
  if (opts.deletedAnchorId) {
    deletedSet.add(opts.deletedAnchorId);
  }
  if (opts.deletedEventIds) {
    for (const id of opts.deletedEventIds) {
      deletedSet.add(id);
    }
  }

  if (fresh.items.length === 0) {
    if (!fresh.has_before && !fresh.has_after) {
      return {
        items: [],
        hasBefore: false,
        hasAfter: false,
        removedEventIds: prev.map((e) => e.event_id),
      };
    }
    const kept =
      deletedSet.size > 0 ? prev.filter((e) => !deletedSet.has(e.event_id)) : [...prev];
    const removed =
      deletedSet.size > 0
        ? prev.filter((e) => deletedSet.has(e.event_id)).map((e) => e.event_id)
        : [];
    return {
      items: kept,
      hasBefore: opts.prevHasBefore,
      hasAfter: opts.prevHasAfter || fresh.has_after,
      removedEventIds: removed,
    };
  }

  const sortedFresh = [...fresh.items].sort(compareEventKey);
  const winFirst = sortedFresh[0]!;
  const winLast = sortedFresh[sortedFresh.length - 1]!;

  const beforeKept = fresh.has_before
    ? prev.filter((e) => compareEventKey(e, winFirst) < 0 && !deletedSet.has(e.event_id))
    : [];
  const afterKept = fresh.has_after
    ? prev.filter((e) => compareEventKey(e, winLast) > 0 && !deletedSet.has(e.event_id))
    : [];

  const merged = mergeDeduplicatedEvents([...beforeKept, ...afterKept], sortedFresh);
  const mergedIds = new Set(merged.map((e) => e.event_id));
  const removedEventIds = prev
    .filter((e) => !mergedIds.has(e.event_id))
    .map((e) => e.event_id);

  const nextHasBefore = beforeKept.length > 0 ? opts.prevHasBefore : fresh.has_before;
  const effectiveTotal = opts.onlyHuman ? fresh.human_total : fresh.total;
  let nextHasAfter: boolean;
  if (!fresh.has_after) {
    nextHasAfter = false;
  } else if (afterKept.length === 0) {
    nextHasAfter = fresh.has_after;
  } else if (
    !nextHasBefore &&
    effectiveTotal !== undefined &&
    merged.length >= effectiveTotal
  ) {
    nextHasAfter = false;
  } else {
    // NB #4b: New tail events may have been appended beyond `afterKept` when `fresh.has_after`
    // is true and we do not have proof that all events are already in `merged`.
    nextHasAfter = opts.prevHasAfter || fresh.has_after;
  }

  return {
    items: merged,
    hasBefore: nextHasBefore,
    hasAfter: nextHasAfter,
    removedEventIds,
  };
}

export interface EventWindowState {
  epoch: number;
  events: SessionEventItemView[];
  total: number;
  humanTotal: number;
  hasBefore: boolean;
  hasAfter: boolean;
}

export type EventWindowAction =
  | { type: "reset" }
  | {
      type: "replace_window";
      items: SessionEventItemView[];
      total: number;
      humanTotal: number;
      hasBefore: boolean;
      hasAfter: boolean;
    }
  | {
      type: "prepend_before";
      expectedEpoch: number;
      items: SessionEventItemView[];
      total: number;
      humanTotal: number;
      hasBefore: boolean;
    }
  | {
      type: "append_after";
      expectedEpoch: number;
      items: SessionEventItemView[];
      total: number;
      humanTotal: number;
      hasAfter: boolean;
    }
  | {
      type: "remove_events";
      expectedEpoch: number;
      eventIds: readonly string[];
    }
  | {
      type: "merge_refresh";
      expectedEpoch: number;
      fresh: {
        items: readonly SessionEventItemView[];
        total: number;
        human_total: number;
        has_before: boolean;
        has_after: boolean;
      };
      onlyHuman: boolean;
      deletedEventIds?: readonly string[];
      /** True when the session has `text_purged === true` (Round 4 Blocker #4): drop all out-of-window pages & advance epoch. */
      replaceAll?: boolean;
    };

const INITIAL_EVENT_WINDOW: EventWindowState = {
  epoch: 0,
  events: [],
  total: 0,
  humanTotal: 0,
  hasBefore: false,
  hasAfter: false,
};

/**
 * Single unified reducer for ALL event-window mutations (Blocking #3c + NB #4a/#4b):
 * - Composes concurrent `prepend_before` / `append_after` and `merge_refresh` sequentially
 *   against the live `state.events` so older pages are never dropped.
 * - Bumps `epoch` on reset, window replacement, event removal, and purges/deletions so any
 *   older in-flight pagination from before a purge can NEVER resurrect deleted messages.
 */
export function eventWindowReducer(
  state: EventWindowState,
  action: EventWindowAction,
): EventWindowState {
  switch (action.type) {
    case "reset":
      return {
        epoch: state.epoch + 1,
        events: [],
        total: 0,
        humanTotal: 0,
        hasBefore: false,
        hasAfter: false,
      };
    case "replace_window":
      return {
        epoch: state.epoch + 1,
        events: [...action.items].sort(compareEventKey),
        total: action.total,
        humanTotal: action.humanTotal,
        hasBefore: action.hasBefore,
        hasAfter: action.hasAfter,
      };
    case "prepend_before": {
      if (action.expectedEpoch !== state.epoch) {
        return state;
      }
      // Round 4 Blocker #4: Pagination MUST NEVER shrink `total` or `humanTotal` so an
      // out-of-window purge cannot be hidden from the next refresh check.
      return {
        ...state,
        events: mergeDeduplicatedEvents(action.items, state.events),
        total: Math.max(state.total, action.total),
        humanTotal: Math.max(state.humanTotal, action.humanTotal),
        hasBefore: action.hasBefore,
      };
    }
    case "append_after": {
      if (action.expectedEpoch !== state.epoch) {
        return state;
      }
      return {
        ...state,
        events: mergeDeduplicatedEvents(state.events, action.items),
        total: Math.max(state.total, action.total),
        humanTotal: Math.max(state.humanTotal, action.humanTotal),
        hasAfter: action.hasAfter,
      };
    }
    case "remove_events": {
      if (action.expectedEpoch !== state.epoch) {
        return state;
      }
      const removeSet = new Set(action.eventIds);
      const nextEvents = state.events.filter((e) => !removeSet.has(e.event_id));
      return {
        ...state,
        epoch: state.epoch + 1,
        events: nextEvents,
      };
    }
    case "merge_refresh": {
      if (action.expectedEpoch !== state.epoch) {
        return state;
      }
      // Round 4 Blocker #4: Purged sessions (`text_purged === true`) NEVER retain out-of-window
      // pages; replace the entire window with the freshly verified slice and bump `epoch`.
      if (action.replaceAll) {
        return {
          epoch: state.epoch + 1,
          events: [...action.fresh.items].sort(compareEventKey),
          total: action.fresh.total,
          humanTotal: action.fresh.human_total,
          hasBefore: action.fresh.has_before,
          hasAfter: action.fresh.has_after,
        };
      }
      const merged = mergeRefreshedEventWindow(state.events, action.fresh, {
        prevHasBefore: state.hasBefore,
        prevHasAfter: state.hasAfter,
        onlyHuman: action.onlyHuman,
        deletedEventIds: action.deletedEventIds,
      });
      const removedIds = new Set([...merged.removedEventIds, ...(action.deletedEventIds ?? [])]);
      const prevById = new Map(state.events.map((e) => [e.event_id, e]));
      let removedHumanCount = 0;
      for (const id of removedIds) {
        const oldEv = prevById.get(id);
        if (oldEv && oldEv.author_kind === "human") {
          removedHumanCount += 1;
        }
      }
      const totalDropUnexplained = state.total - action.fresh.total > removedIds.size;
      const humanDropUnexplained =
        state.humanTotal - action.fresh.human_total > removedHumanCount;
      if (totalDropUnexplained || humanDropUnexplained) {
        // More total OR human messages are gone than this window accounts for, so pages outside
        // it may still hold purged text. Keep only what the server just confirmed and bump epoch.
        return {
          epoch: state.epoch + 1,
          events: [...action.fresh.items].sort(compareEventKey),
          total: action.fresh.total,
          humanTotal: action.fresh.human_total,
          hasBefore: action.fresh.has_before,
          hasAfter: action.fresh.has_after,
        };
      }
      const purgedOrDeleted =
        merged.removedEventIds.length > 0 || merged.items.length === 0;
      return {
        epoch: purgedOrDeleted ? state.epoch + 1 : state.epoch,
        events: merged.items,
        total: action.fresh.total,
        humanTotal: action.fresh.human_total,
        hasBefore: merged.hasBefore,
        hasAfter: merged.hasAfter,
      };
    }
  }
}

/**
 * Drops slices of messages that are gone and clears `loading` on the rest: their in-flight
 * responses were just invalidated, so nothing else would ever clear it.
 */
function settleSliceMap(
  prev: Map<string, MessageSliceControl>,
  isLive: (eventId: string) => boolean,
): Map<string, MessageSliceControl> {
  const next = new Map<string, MessageSliceControl>();
  let changed = false;
  for (const [id, control] of prev) {
    if (!isLive(id)) {
      changed = true;
    } else if (control.loading) {
      changed = true;
      next.set(id, { ...control, loading: false });
    } else {
      next.set(id, control);
    }
  }
  return changed ? next : prev;
}

export type SearchFocusContext = SearchHitLocation;

export interface OpenSessionOptions {
  focusEventId?: string | null;
  focusMemoryId?: string | null;
  locationNote?: string | null;
  searchHit?: SearchHitLocation | null;
  onlyHumanOverride?: boolean;
  restoreAnchor?: {
    eventId: string;
    ordinal: number | null;
    screenY: number;
    fallbackScrollTop: number;
  } | null;
  restoreScrollTop?: number | null;
}

interface QuoteSeekRecord {
  eventId: string;
  status: "in_flight" | "done" | "failed";
  attempts: number;
  /** Signature of loaded slices when this seek was recorded, so slice removal invalidates it (§15.6.3). */
  chunksSig: string;
  /** `sliceEpochRef.current` when this seek was launched (§15.6.8). */
  sliceEpoch: number;
}

function chunksSignature(chunks: LongMessageChunks): string {
  return chunks.slices.map((s) => `${s.textFrom}:${s.nextTextFrom ?? "eof"}`).join(",");
}

interface UseConversationEventsOptions {
  transport: DesktopTransport;
  initialOnlyHuman: boolean;
  initialLocationNote: string | null;
  initialFocusEventId: string | null;
  initialFocusMemoryId: string | null;
  mountedRef: MutableRefObject<boolean>;
  submitting: boolean;
  submittingRef: MutableRefObject<boolean>;
  savedDraftRef: MutableRefObject<SavedEditDraft | null>;
  activePendingItemRef: MutableRefObject<PendingReviewItemView | null>;
  refreshToken: number;
  snapshotCurrentAnchor(opts?: {
    preferHuman?: boolean;
    specificEventId?: string;
  }): AnchorLock | null;
  lockAnchorNow(opts?: { preferHuman?: boolean; specificEventId?: string }): AnchorLock | null;
  restoreAnchorLock(anchor: AnchorLock | null): void;
  setScrollGoal(goal: PendingScrollGoal | null, triggerLayout?: boolean): void;
  resetScrollForNewSession(): void;
  onUpdateSavedDraft(next: SavedEditDraft | null): void;
  onDeferredListRefresh(): void;
  onSessionDeleted(sessionId: string): void;
  onTargetConfirmedGone?: (target: SearchGoneTarget) => void;
  onRouteMissing(): void;
  onPresenceRequiredCleanup(): void;
  onPresenceRequired(): void;
  onConnectionIssue(err: AppError): void;
  onToast(
    message: string,
    severity: "success" | "warning" | "error",
    opts?: ToastOptions,
  ): void;
}

/**
 * Manages conversation detail loading, unified epoch-guarded event window pagination & refresh,
 * `only_human` switching, session memories loading/refreshing with per-card stale-change locks,
 * deferred refresh replay after submission, and long-message slice fetching.
 */
export function useConversationEvents({
  transport,
  initialOnlyHuman,
  initialLocationNote,
  initialFocusEventId,
  initialFocusMemoryId,
  mountedRef,
  submitting,
  submittingRef,
  savedDraftRef,
  activePendingItemRef,
  refreshToken,
  snapshotCurrentAnchor,
  lockAnchorNow,
  restoreAnchorLock,
  setScrollGoal,
  resetScrollForNewSession,
  onUpdateSavedDraft,
  onDeferredListRefresh,
  onSessionDeleted,
  onTargetConfirmedGone,
  onRouteMissing,
  onPresenceRequiredCleanup,
  onPresenceRequired,
  onConnectionIssue,
  onToast,
}: UseConversationEventsOptions) {
  const [activeSession, setActiveSession] = useState<SessionListItemView | null>(null);
  const [missingSessionNotice, setMissingSessionNotice] = useState<string | null>(null);
  const [locationNotice, setLocationNotice] = useState<string | null>(initialLocationNote);
  const [missingItemNotice, setMissingItemNotice] = useState<string | null>(null);

  const [onlyHuman, setOnlyHuman] = useState<boolean>(initialOnlyHuman);
  const [eventWindow, dispatchEventWindow] = useReducer(
    eventWindowReducer,
    INITIAL_EVENT_WINDOW,
  );
  const events = eventWindow.events;
  const eventsTotal = eventWindow.total;
  const hasBefore = eventWindow.hasBefore;
  const hasAfter = eventWindow.hasAfter;

  const [eventsLoading, setEventsLoading] = useState<boolean>(false);
  const [loadingBefore, setLoadingBefore] = useState<boolean>(false);
  const [loadingAfter, setLoadingAfter] = useState<boolean>(false);
  const [suspiciousRefreshTick, setSuspiciousRefreshTick] = useState<number>(0);
  const [detailError, setDetailError] = useState<string | null>(null);

  const [memories, setMemories] = useState<SessionMemoryItemView[]>([]);
  // Round 4 Blocker #2: Separate map of user-verified pending baselines (memoryId -> PendingReviewItemView).
  // Updated ONLY on session open, foreground reload ("重新读取"), rebase success, or unlocked background sync.
  const [verifiedBases, setVerifiedBases] = useState<Map<string, PendingReviewItemView>>(
    () => new Map(),
  );
  const [memoriesTotal, setMemoriesTotal] = useState<number>(0);
  const [memoriesPendingTotal, setMemoriesPendingTotal] = useState<number>(0);
  const [memoriesTruncated, setMemoriesTruncated] = useState<boolean>(false);
  const [memoriesLoadStatus, setMemoriesLoadStatus] = useState<MemoriesLoadStatus>("idle");
  // Round 5 Rule 1: Per-card lock set replacing the old global `stalePendingNotice` boolean.
  const [lockedPendingIds, setLockedPendingIds] = useState<ReadonlySet<string>>(() => new Set());
  const [deferredRefreshTick, setDeferredRefreshTick] = useState<number>(0);
  const [localProcessedStates, setLocalProcessedStates] = useState<
    Record<string, LocalCardProcessedState>
  >({});

  const [expandedHarnessIds, setExpandedHarnessIds] = useState<Set<string>>(() => new Set());
  const [rawMessageIds, setRawMessageIds] = useState<Set<string>>(() => new Set());
  const [ownWordsModeByEvent, setOwnWordsModeByEvent] = useState<
    Map<string, OwnWordsDisplayMode>
  >(() => new Map());
  const [searchFocusContext, setSearchFocusContext] = useState<SearchFocusContext | null>(null);
  const [sliceMap, setSliceMap] = useState<Map<string, MessageSliceControl>>(() => new Map());
  const [focusedEventId, setFocusedEventId] = useState<string | null>(initialFocusEventId);
  const [activePendingMemoryId, setActivePendingMemoryId] = useState<string | null>(
    initialFocusMemoryId,
  );

  // Refs for race-free async coordination (A1, A2, A5, A6, A7, Blocking #3, Round 4 #2/#4/#5, Round 5 R1–R4)
  const activeSessionRef = useRef<SessionListItemView | null>(null);
  const eventWindowRef = useRef<EventWindowState>(eventWindow);
  const eventsRef = useRef<SessionEventItemView[]>(events);
  const memoriesRef = useRef<SessionMemoryItemView[]>([]);
  const verifiedBasesRef = useRef<Map<string, PendingReviewItemView>>(new Map());
  const lockedPendingIdsRef = useRef<ReadonlySet<string>>(new Set());
  const onlyHumanRef = useRef<boolean>(onlyHuman);
  const sliceMapRef = useRef<Map<string, MessageSliceControl>>(sliceMap);

  // Round 5 Rule 4: Deferred refreshes skipped/discarded while `submittingRef.current === true`,
  // plus which refreshes failed with a transient error. Failed ones are replayed on every later
  // recovery signal (`refreshToken`, or `reconnectToken` from focus / the regular poll) until one
  // succeeds, never on a self-timer.
  const deferredRefreshRef = useRef<DeferredRefreshFlags>({
    memories: false,
    events: false,
    forceReplaceWindow: false,
    list: false,
  });
  const failedRefreshRef = useRef({ memories: false, events: false, forceReplaceWindow: false });
  /** Request ids of the memory / event refresh in flight (0 = none), so a retry never doubles it. */
  const memoriesInFlightRef = useRef<number>(0);
  const eventsInFlightRef = useRef<number>(0);

  const detailReqRef = useRef<number>(0);
  const clientEpochRef = useRef<number>(0);
  const sliceEpochRef = useRef<number>(0);
  const lastSyncedWindowEpochRef = useRef<number>(0);
  const beforeReqRef = useRef<number>(0);
  const afterReqRef = useRef<number>(0);
  const bgEventsReqRef = useRef<number>(0);
  const memReqRef = useRef<number>(0);
  /** `detailReqRef` id of the session open still loading, or 0. It loads memories itself. */
  const openingReqRef = useRef<number>(0);
  const seekEpochRef = useRef<number>(0);
  const quoteSeekStateRef = useRef<Map<string, QuoteSeekRecord>>(new Map());
  /** Tracks the last committed `(sessionId, textPurged)` so `text_purged` clears manual choices ONLY on `false -> true` (§15.6.5). */
  const lastSessionPurgedRef = useRef<{ sessionId: string; textPurged: boolean } | null>(null);

  const pruneQuoteSeekState = useCallback((keep: (rec: QuoteSeekRecord) => boolean) => {
    for (const [key, rec] of quoteSeekStateRef.current) {
      if (!keep(rec)) {
        quoteSeekStateRef.current.delete(key);
      }
    }
  }, []);

  const resetAllSlicesAndSeeks = useCallback(() => {
    seekEpochRef.current += 1;
    sliceEpochRef.current += 1;
    quoteSeekStateRef.current.clear();
    sliceMapRef.current = new Map();
    setSliceMap(new Map());
  }, []);

  useLayoutEffect(() => {
    activeSessionRef.current = activeSession;
    if (!activeSession) {
      lastSessionPurgedRef.current = null;
      return;
    }
    const prev = lastSessionPurgedRef.current;
    if (
      prev &&
      prev.sessionId === activeSession.session_id &&
      !prev.textPurged &&
      activeSession.text_purged
    ) {
      setOwnWordsModeByEvent(new Map());
      setSearchFocusContext(null);
    }
    lastSessionPurgedRef.current = {
      sessionId: activeSession.session_id,
      textPurged: activeSession.text_purged,
    };
  }, [activeSession]);

  useLayoutEffect(() => {
    eventWindowRef.current = eventWindow;
    eventsRef.current = eventWindow.events;

    // Blocking #3c + §15.6.3 + §15.6.8: Whenever the event window epoch advances (reset,
    // replacement, removal, purge), bump `sliceEpochRef`, prune `sliceMap` entries outside the
    // live window, drop quote-seek records for removed events, AND invalidate any `in_flight`
    // seek from an earlier slice epoch so the new window can seek immediately!
    if (eventWindow.epoch !== lastSyncedWindowEpochRef.current) {
      lastSyncedWindowEpochRef.current = eventWindow.epoch;
      const nextSliceEpoch = ++sliceEpochRef.current;
      const liveIds = new Set(eventWindow.events.map((e) => e.event_id));
      setSliceMap((prev) => settleSliceMap(prev, (id) => liveIds.has(id)));
      pruneQuoteSeekState(
        (rec) =>
          liveIds.has(rec.eventId) &&
          (rec.status !== "in_flight" || rec.sliceEpoch === nextSliceEpoch),
      );
    }
  }, [eventWindow, pruneQuoteSeekState]);

  useLayoutEffect(() => {
    memoriesRef.current = memories;
  }, [memories]);

  useLayoutEffect(() => {
    verifiedBasesRef.current = verifiedBases;
  }, [verifiedBases]);

  useLayoutEffect(() => {
    lockedPendingIdsRef.current = lockedPendingIds;
  }, [lockedPendingIds]);

  useLayoutEffect(() => {
    onlyHumanRef.current = onlyHuman;
  }, [onlyHuman]);

  useLayoutEffect(() => {
    sliceMapRef.current = sliceMap;
  }, [sliceMap]);

  const clearDeferredRefresh = useCallback(() => {
    deferredRefreshRef.current = {
      memories: false,
      events: false,
      forceReplaceWindow: false,
      list: false,
    };
    failedRefreshRef.current = { memories: false, events: false, forceReplaceWindow: false };
  }, []);

  const markDeferredRefresh = useCallback((flags: Partial<DeferredRefreshFlags>) => {
    const cur = deferredRefreshRef.current;
    const next: DeferredRefreshFlags = {
      memories: cur.memories || Boolean(flags.memories),
      events: cur.events || Boolean(flags.events),
      forceReplaceWindow: cur.forceReplaceWindow || Boolean(flags.forceReplaceWindow),
      list: cur.list || Boolean(flags.list),
    };
    if (
      next.memories !== cur.memories ||
      next.events !== cur.events ||
      next.forceReplaceWindow !== cur.forceReplaceWindow ||
      next.list !== cur.list
    ) {
      deferredRefreshRef.current = next;
      setDeferredRefreshTick((n) => n + 1);
    }
  }, []);

  const markEventsRefreshed = useCallback(() => {
    failedRefreshRef.current.events = false;
    failedRefreshRef.current.forceReplaceWindow = false;
  }, []);

  const consumeDeferredRefresh = useCallback((): DeferredRefreshFlags | null => {
    const cur = deferredRefreshRef.current;
    if (!cur.memories && !cur.events && !cur.forceReplaceWindow && !cur.list) {
      return null;
    }
    deferredRefreshRef.current = {
      memories: false,
      events: false,
      forceReplaceWindow: false,
      list: false,
    };
    return cur;
  }, []);

  // Increment seekEpoch ONLY when activeSession changes or component unmounts (A7, Section C),
  // and clear any deferred refresh flags on unmount (Rule 4).
  const activeSessionId = activeSession?.session_id ?? null;
  useLayoutEffect(() => {
    seekEpochRef.current += 1;
    quoteSeekStateRef.current.clear();
    return () => {
      seekEpochRef.current += 1;
      clearDeferredRefresh();
    };
  }, [activeSessionId, clearDeferredRefresh]);

  const invalidateEventWindow = useCallback(
    (opts: { clearEvents?: boolean } = {}) => {
      clientEpochRef.current += 1;
      const nextSliceEpoch = ++sliceEpochRef.current;
      beforeReqRef.current += 1;
      afterReqRef.current += 1;
      bgEventsReqRef.current += 1;
      setLoadingBefore(false);
      setLoadingAfter(false);
      setSliceMap((prev) => settleSliceMap(prev, () => true));
      pruneQuoteSeekState(
        (rec) => rec.status !== "in_flight" || rec.sliceEpoch === nextSliceEpoch,
      );
      if (opts.clearEvents) {
        eventsRef.current = [];
        dispatchEventWindow({ type: "reset" });
      }
    },
    [pruneQuoteSeekState],
  );

  const clearAllForMask = useCallback(() => {
    detailReqRef.current += 1;
    memReqRef.current += 1;
    openingReqRef.current = 0;
    seekEpochRef.current += 1;
    quoteSeekStateRef.current.clear();
    clearDeferredRefresh();
    invalidateEventWindow({ clearEvents: true });
    activeSessionRef.current = null;
    memoriesRef.current = [];
    verifiedBasesRef.current = new Map();
    lockedPendingIdsRef.current = new Set();
    setActiveSession(null);
    setMissingSessionNotice(null);
    setLocationNotice(null);
    setMissingItemNotice(null);
    setEventsLoading(false);
    setDetailError(null);
    setMemories([]);
    setVerifiedBases(new Map());
    setMemoriesTotal(0);
    setMemoriesPendingTotal(0);
    setMemoriesTruncated(false);
    setMemoriesLoadStatus("idle");
    setLockedPendingIds(new Set());
    setLocalProcessedStates({});
    setExpandedHarnessIds(new Set());
    setRawMessageIds(new Set());
    setOwnWordsModeByEvent(new Map());
    setSearchFocusContext(null);
    setSliceMap(new Map());
    setFocusedEventId(null);
    setActivePendingMemoryId(null);
  }, [clearDeferredRefresh, invalidateEventWindow]);

  // A5: Clear active session details & invalidate in-flight requests when confirmed deleted,
  // showing "这条对话已不存在或已删除。" while leaving any App-held unsaved draft intact (A4).
  const clearActiveSessionAsDeleted = useCallback(
    (sessionId: string) => {
      onTargetConfirmedGone?.({ kind: "session", sessionId });
      if (activeSessionRef.current?.session_id !== sessionId) {
        return;
      }
      detailReqRef.current += 1;
      memReqRef.current += 1;
      openingReqRef.current = 0;
      seekEpochRef.current += 1;
      quoteSeekStateRef.current.clear();
      clearDeferredRefresh();
      invalidateEventWindow({ clearEvents: true });
      activeSessionRef.current = null;
      memoriesRef.current = [];
      verifiedBasesRef.current = new Map();
      lockedPendingIdsRef.current = new Set();
      setActiveSession(null);
      setLocationNotice(null);
      setMissingItemNotice(null);
      setEventsLoading(false);
      setDetailError(null);
      setMemories([]);
      setVerifiedBases(new Map());
      setMemoriesTotal(0);
      setMemoriesPendingTotal(0);
      setMemoriesTruncated(false);
      setMemoriesLoadStatus("idle");
      setLockedPendingIds(new Set());
      setLocalProcessedStates({});
      setExpandedHarnessIds(new Set());
      setRawMessageIds(new Set());
      setOwnWordsModeByEvent(new Map());
      setSearchFocusContext(null);
      setSliceMap(new Map());
      setFocusedEventId(null);
      setActivePendingMemoryId(null);
      setMissingSessionNotice("这条对话已不存在或已删除。");
    },
    [clearDeferredRefresh, invalidateEventWindow, onTargetConfirmedGone],
  );

  // Fetch session memories paginated cleanly up to MAX_MEMORIES_PAGES, noting truncation (B14).
  const fetchAllSessionMemories = useCallback(
    async (sessionId: string): Promise<FetchedSessionMemories> => {
      const merged: SessionMemoryItemView[] = [];
      const seen = new Set<string>();
      let cursor = null;
      let total = 0;
      let pendingTotal = 0;
      let truncated = false;

      for (let p = 0; p < MAX_MEMORIES_PAGES; p++) {
        const res = await transport.sessionMemories({
          session_id: sessionId,
          limit: MEMORIES_PAGE_LIMIT,
          cursor,
        });
        if (res.outcome === "session_not_found") {
          return { found: false, items: [], total: 0, pendingTotal: 0, truncated: false };
        }
        total = res.detail.total;
        pendingTotal = res.detail.pending_total;
        for (const item of res.detail.items) {
          if (!seen.has(item.memory.memory_id)) {
            seen.add(item.memory.memory_id);
            merged.push(item);
          }
        }
        if (!res.detail.next_cursor) {
          truncated = false;
          break;
        }
        cursor = res.detail.next_cursor;
        if (p === MAX_MEMORIES_PAGES - 1) {
          truncated = true;
        }
      }

      return { found: true, items: merged, total, pendingTotal, truncated };
    },
    [transport],
  );

  // Round 5 Rule 1 + Rule 3: Single unified commit path for all `sessionMemories` writes.
  // - `mode: "reset"`: session open only (seen records are cleared too) -> replace all bases &
  //   clear all locks.
  // - `mode: "auto"`: everything else -> evaluate every card individually so locking or handling
  //   one card can NEVER unlock another card. `justHandledMemoryId` names the one card the user
  //   just handled, re-read ("重新读取"), or confirmed in the conflict panel.
  // Always reconciles any open conflict snapshot on `savedDraft` to drop purged quotes.
  const commitSessionMemories = useCallback(
    (
      data: FetchedSessionMemories,
      opts: CommitSessionMemoriesOptions = { mode: "reset" },
    ): SessionMemoryItemView[] => {
      const oldMemoriesById = new Map(
        memoriesRef.current.map((m) => [m.memory.memory_id, m]),
      );
      const oldBases = verifiedBasesRef.current;
      const oldLocked = lockedPendingIdsRef.current;
      const activeSessionIdNow = activeSessionRef.current?.session_id ?? null;
      const curDraft = savedDraftRef.current;
      const editingMemoryId =
        curDraft && (!curDraft.sessionId || curDraft.sessionId === activeSessionIdNow)
          ? curDraft.memoryId
          : null;
      const activeMemoryId = activePendingItemRef.current?.memory_id ?? null;

      let nextMemories: SessionMemoryItemView[];
      const nextBases = new Map<string, PendingReviewItemView>();
      const nextLocked = new Set<string>();

      if (opts.mode === "reset") {
        nextMemories = data.items;
        for (const item of data.items) {
          if (item.pending) {
            nextBases.set(item.memory.memory_id, item.pending);
          }
        }
      } else {
        const isBg = opts.isBackground === true;
        const justHandledId = opts.justHandledMemoryId ?? null;

        nextMemories = data.items.map((newCard) => {
          const id = newCard.memory.memory_id;
          const newPending = newCard.pending;

          // Sub-rule 1: No longer pending -> drop base & lock, immediately show new card.
          if (!newPending) {
            return newCard;
          }

          const oldBase = oldBases.get(id) ?? null;

          // Sub-rule 5: Newly discovered pending card -> record base, unlocked, show new card.
          if (!oldBase) {
            nextBases.set(id, newPending);
            return newCard;
          }

          // Sub-rule 2: Exact match with verified base -> sole automatic unlock, keep base.
          if (pendingSnapshotsEqual(oldBase, newPending)) {
            nextBases.set(id, oldBase);
            return newCard;
          }

          // Different from verified base:
          const wasLocked = oldLocked.has(id);
          const isEditingCard = editingMemoryId === id;
          const isActiveCard = activeMemoryId === id;
          const isJustHandled = justHandledId === id;
          const sameVersion =
            oldBase.head_version_id === newPending.head_version_id ||
            resolveDisplayedVersion(oldBase).versionId ===
              resolveDisplayedVersion(newPending).versionId;

          // Sub-rule 3: Already locked, editing, active during background refresh, or same version
          // with changed content (e.g. purged quote) -> lock this card, keep base unchanged.
          // Exempt the card just successfully handled by the user (falls into Sub-rule 4).
          if (
            !isJustHandled &&
            (wasLocked || isEditingCard || (isBg && isActiveCard) || sameVersion)
          ) {
            nextLocked.add(id);
            nextBases.set(id, oldBase);
            const oldCard = oldMemoriesById.get(id);
            const keepOldOnScreen = Boolean(
              oldCard && (isEditingCard || isActiveCard) && !cardLostAnyQuote(oldCard, newCard),
            );
            return keepOldOnScreen ? oldCard! : newCard;
          }

          // Sub-rule 4: Otherwise (not being worked on & version changed, or just handled) ->
          // update base to new pending, do not lock, show new card.
          nextBases.set(id, newPending);
          return newCard;
        });
      }

      verifiedBasesRef.current = nextBases;
      setVerifiedBases(nextBases);
      lockedPendingIdsRef.current = nextLocked;
      setLockedPendingIds(nextLocked);
      memoriesRef.current = nextMemories;
      setMemories(nextMemories);
      setMemoriesTotal(data.total);
      setMemoriesPendingTotal(data.pendingTotal);
      setMemoriesTruncated(data.truncated);
      setMemoriesLoadStatus("loaded");

      // Round 5 Rule 3: Synchronously reconcile active draft's conflict snapshots against freshly
      // committed memories (keeping conflict panel open & user draft text intact).
      if (curDraft && (curDraft.conflictLatest || curDraft.conflictPendingItem)) {
        const freshCard =
          data.items.find((m) => m.memory.memory_id === curDraft.memoryId) ?? null;
        const reconciled = reconcileSavedDraftConflictEvidence(curDraft, {
          freshPending: freshCard?.pending ?? null,
          absentMeansLeftPending: !data.truncated,
          sessionTextPurged: activeSessionRef.current?.text_purged === true,
        });
        if (reconciled !== curDraft) {
          onUpdateSavedDraft(reconciled);
        }
      }

      return nextMemories;
    },
    [activePendingItemRef, onUpdateSavedDraft, savedDraftRef],
  );

  // Blocking #2: Fetch a fresh snapshot of the active session's memories WITHOUT committing it to
  // state yet, so conflict rebase can verify `doesPendingMatchConfirmedConflict` first and never
  // silently place an uninspected version into `expected_state`.
  const fetchActiveSessionMemoriesSnapshot = useCallback(
    async (sessionId: string): Promise<SessionMemoriesSnapshotResult> => {
      const reqId = ++memReqRef.current;
      try {
        const memRes = await fetchAllSessionMemories(sessionId);
        if (
          !mountedRef.current ||
          reqId !== memReqRef.current ||
          activeSessionRef.current?.session_id !== sessionId
        ) {
          return { kind: "stale" };
        }
        if (!memRes.found) {
          return { kind: "not_found" };
        }
        return { kind: "ok", data: memRes };
      } catch (rawErr) {
        if (
          !mountedRef.current ||
          reqId !== memReqRef.current ||
          activeSessionRef.current?.session_id !== sessionId
        ) {
          return { kind: "stale" };
        }
        const err = toReadError(rawErr);
        return { kind: "error", error: err };
      }
    },
    [fetchAllSessionMemories, mountedRef],
  );

  // Reload memories for the active session with seq guard, submit guard (deferring per Rule 4),
  // per-card Rule 1 lock management, and immediate purge/removal cleanup.
  const reloadActiveSessionMemories = useCallback(
    async (
      opts: {
        background?: boolean;
        mode?: "reset" | "auto";
        justHandledMemoryId?: string | null;
        /** Replays an earlier failure: failing again must not report a connection issue, or the
         * probe it starts would signal recovery and trigger the next retry at once, forever. */
        isRetry?: boolean;
      } = {},
    ): Promise<SessionMemoryItemView[] | null> => {
      const curSession = activeSessionRef.current;
      if (!curSession) return null;
      const isBg = opts.background === true;
      if (isBg && openingReqRef.current !== 0) {
        return null;
      }
      if (isBg && submittingRef.current) {
        markDeferredRefresh({ memories: true });
        return null;
      }

      const commitMode: "reset" | "auto" = opts.mode ?? (isBg ? "auto" : "reset");
      const reqId = ++memReqRef.current;
      memoriesInFlightRef.current = reqId;
      const sessionAtStart = curSession.session_id;
      if (!isBg) {
        setMemoriesLoadStatus("loading");
      }

      try {
        const memRes = await fetchAllSessionMemories(sessionAtStart);
        if (
          !mountedRef.current ||
          reqId !== memReqRef.current ||
          activeSessionRef.current?.session_id !== sessionAtStart
        ) {
          return null;
        }
        if (isBg && submittingRef.current) {
          markDeferredRefresh({ memories: true });
          return null;
        }
        if (!memRes.found) {
          // A5: Confirmed `session_not_found` -> clear active session & remove list row!
          onSessionDeleted(sessionAtStart);
          return null;
        }

        failedRefreshRef.current.memories = false;
        return commitSessionMemories(memRes, {
          mode: commitMode,
          isBackground: isBg,
          justHandledMemoryId: opts.justHandledMemoryId ?? null,
        });
      } catch (rawErr) {
        if (!mountedRef.current || reqId !== memReqRef.current) {
          return null;
        }
        const err = toReadError(rawErr);
        if (err.kind === "presence_required") {
          onPresenceRequiredCleanup();
          onPresenceRequired();
        } else {
          failedRefreshRef.current.memories = true;
          if (!isBg) {
            setMemoriesLoadStatus("error");
          }
          if (!opts.isRetry && isConnectionOrProtocolError(err)) {
            onConnectionIssue(err);
          }
        }
        return null;
      } finally {
        if (memoriesInFlightRef.current === reqId) {
          memoriesInFlightRef.current = 0;
        }
      }
    },
    [
      commitSessionMemories,
      fetchAllSessionMemories,
      markDeferredRefresh,
      mountedRef,
      onConnectionIssue,
      onPresenceRequired,
      onPresenceRequiredCleanup,
      onSessionDeleted,
      submittingRef,
    ],
  );

  // Round 4 Blocker #5 + Round 5 Rule 3: Single unified entry point whenever ANY event read,
  // continuation, gap-fill, auto quote seek, refresh, or `only_human` toggle receives
  // `event_not_found` or `event_not_in_session`:
  // 1. Removes the event, clears its slices, bumps epoch, and invalidates in-flight paging;
  // 2. Scrubs all 3 evidence locations + placement referencing `eventId` on every card;
  // 3. Locks every affected pending card per Rule 1 (leaving `verifiedBases` intact);
  // 4. Scrubs active draft conflict snapshots (`conflictLatest`, `conflictPendingItem`);
  // 5. Invalidates earlier memory reads and immediately triggers a background memories re-read.
  const handleEventGone = useCallback(
    (eventId: string, expectedEpoch?: number) => {
      const targetEpoch = expectedEpoch ?? eventWindowRef.current.epoch;
      const nextSliceEpoch = ++sliceEpochRef.current;
      beforeReqRef.current += 1;
      afterReqRef.current += 1;
      setLoadingBefore(false);
      setLoadingAfter(false);
      eventsRef.current = eventsRef.current.filter((e) => e.event_id !== eventId);
      dispatchEventWindow({
        type: "remove_events",
        expectedEpoch: targetEpoch,
        eventIds: [eventId],
      });
      setSliceMap((prev) => settleSliceMap(prev, (id) => id !== eventId));
      pruneQuoteSeekState(
        (rec) =>
          rec.eventId !== eventId &&
          (rec.status !== "in_flight" || rec.sliceEpoch === nextSliceEpoch),
      );
      setOwnWordsModeByEvent((prev) => {
        if (!prev.has(eventId)) return prev;
        const next = new Map(prev);
        next.delete(eventId);
        return next;
      });
      setSearchFocusContext((prev) => (prev && prev.eventId === eventId ? null : prev));
      onTargetConfirmedGone?.({ kind: "event", eventId });

      const curMemories = memoriesRef.current;
      const affectedPendingIds: string[] = [];
      let anyCardChanged = false;
      const scrubbedMemories = curMemories.map((card) => {
        const res = scrubEventFromSessionMemory(card, eventId);
        if (res.changed) {
          anyCardChanged = true;
          if (card.pending !== null) {
            affectedPendingIds.push(card.memory.memory_id);
          }
          return res.card;
        }
        return card;
      });
      if (anyCardChanged) {
        memoriesRef.current = scrubbedMemories;
        setMemories(scrubbedMemories);
      }
      if (affectedPendingIds.length > 0) {
        const nextLocked = new Set(lockedPendingIdsRef.current);
        let lockChanged = false;
        for (const id of affectedPendingIds) {
          if (!nextLocked.has(id)) {
            nextLocked.add(id);
            lockChanged = true;
          }
        }
        if (lockChanged) {
          lockedPendingIdsRef.current = nextLocked;
          setLockedPendingIds(nextLocked);
        }
      }

      const curDraft = savedDraftRef.current;
      if (curDraft) {
        const scrubbedDraft = scrubEventFromSavedDraft(curDraft, eventId);
        if (scrubbedDraft !== curDraft) {
          onUpdateSavedDraft(scrubbedDraft);
        }
      }

      memReqRef.current += 1;
      void reloadActiveSessionMemories({ background: true });
    },
    [onTargetConfirmedGone, onUpdateSavedDraft, pruneQuoteSeekState, reloadActiveSessionMemories, savedDraftRef],
  );

  // A5 + Blocking #3a/#3c + Round 4 Blocker #4/#5 + Round 5 Rule 4: Refresh the currently
  // visible event window around the viewed anchor. Defers via Rule 4 if skipped/discarded while
  // submitting, and remembers failed `forceReplaceWindow` refreshes for retry on next signal.
  const refreshVisibleEventsWindow = useCallback(
    async (opts: { forceReplaceWindow?: boolean; isRetry?: boolean } = {}) => {
      const curSession = activeSessionRef.current;
      const curEvents = eventsRef.current;
      if (!curSession || openingReqRef.current !== 0) {
        return;
      }
      const wantsForceReplace = Boolean(
        opts.forceReplaceWindow ||
          curSession.text_purged ||
          failedRefreshRef.current.forceReplaceWindow,
      );
      if (submittingRef.current) {
        markDeferredRefresh({
          events: true,
          forceReplaceWindow: wantsForceReplace,
        });
        return;
      }
      if (curEvents.length === 0) {
        return;
      }

      const sessionAtStart = curSession.session_id;
      const clientEpoch = clientEpochRef.current;
      let expectedEpoch = eventWindowRef.current.epoch;
      const reqId = ++bgEventsReqRef.current;
      eventsInFlightRef.current = reqId;
      const onlyHumanAtStart = onlyHumanRef.current;

      const checkStillValidOrDefer = (): boolean => {
        if (
          !mountedRef.current ||
          clientEpoch !== clientEpochRef.current ||
          reqId !== bgEventsReqRef.current ||
          activeSessionRef.current?.session_id !== sessionAtStart ||
          onlyHumanRef.current !== onlyHumanAtStart
        ) {
          return false;
        }
        if (submittingRef.current) {
          markDeferredRefresh({
            events: true,
            forceReplaceWindow: Boolean(
              wantsForceReplace || activeSessionRef.current?.text_purged,
            ),
          });
          return false;
        }
        return true;
      };

      const snap = snapshotCurrentAnchor();
      const anchorEventId = snap?.eventId ?? curEvents[curEvents.length - 1]!.event_id;
      const deletedIds: string[] = [];

      try {
        let res = await transport.sessionEvents({
          session_id: sessionAtStart,
          position: { kind: "around", event_id: anchorEventId },
          only_human: onlyHumanAtStart,
          limit: EVENTS_PAGE_LIMIT,
        });
        if (!checkStillValidOrDefer()) return;

        if (res.outcome === "session_not_found") {
          onSessionDeleted(sessionAtStart);
          return;
        }

        if (res.outcome === "event_not_in_session") {
          // Blocking #3a + Round 4 Blocker #5 + Round 5 Rule 3: Use unified `handleEventGone`.
          const prevEventsSnapshot = eventsRef.current;
          const origIdx = prevEventsSnapshot.findIndex((e) => e.event_id === anchorEventId);
          deletedIds.push(anchorEventId);
          handleEventGone(anchorEventId, expectedEpoch);
          expectedEpoch += 1;

          const remaining = prevEventsSnapshot.filter((e) => e.event_id !== anchorEventId);
          const neighbor =
            (origIdx > 0 ? prevEventsSnapshot[origIdx - 1] : null) ??
            (origIdx >= 0 && origIdx + 1 < prevEventsSnapshot.length
              ? prevEventsSnapshot[origIdx + 1]
              : null) ??
            remaining[remaining.length - 1] ??
            null;

          if (neighbor) {
            res = await transport.sessionEvents({
              session_id: sessionAtStart,
              position: { kind: "around", event_id: neighbor.event_id },
              only_human: onlyHumanAtStart,
              limit: EVENTS_PAGE_LIMIT,
            });
            if (!checkStillValidOrDefer()) return;
            if (res.outcome === "session_not_found") {
              onSessionDeleted(sessionAtStart);
              return;
            }
            if (res.outcome === "event_not_in_session") {
              // Consecutive miss -> remove neighbor via `handleEventGone` AND fall back to `end`!
              deletedIds.push(neighbor.event_id);
              handleEventGone(neighbor.event_id, expectedEpoch);
              expectedEpoch += 1;

              const endRes = await transport.sessionEvents({
                session_id: sessionAtStart,
                position: { kind: "end" },
                only_human: onlyHumanAtStart,
                limit: EVENTS_PAGE_LIMIT,
              });
              if (!checkStillValidOrDefer()) return;
              if (endRes.outcome === "session_not_found") {
                onSessionDeleted(sessionAtStart);
                return;
              }
              if (endRes.outcome === "found") {
                markEventsRefreshed();
                sliceEpochRef.current += 1;
                dispatchEventWindow({
                  type: "replace_window",
                  items: endRes.detail.items,
                  total: endRes.detail.total,
                  humanTotal: endRes.detail.human_total,
                  hasBefore: endRes.detail.has_before,
                  hasAfter: endRes.detail.has_after,
                });
                setScrollGoal({ kind: "end" });
              }
              return;
            }
          } else {
            // No surviving neighbor left -> fall back directly to `end`!
            const endRes = await transport.sessionEvents({
              session_id: sessionAtStart,
              position: { kind: "end" },
              only_human: onlyHumanAtStart,
              limit: EVENTS_PAGE_LIMIT,
            });
            if (!checkStillValidOrDefer()) return;
            if (endRes.outcome === "session_not_found") {
              onSessionDeleted(sessionAtStart);
              return;
            }
            if (endRes.outcome === "found") {
              markEventsRefreshed();
              sliceEpochRef.current += 1;
              dispatchEventWindow({
                type: "replace_window",
                items: endRes.detail.items,
                total: endRes.detail.total,
                humanTotal: endRes.detail.human_total,
                hasBefore: endRes.detail.has_before,
                hasAfter: endRes.detail.has_after,
              });
              setScrollGoal({ kind: "end" });
            }
            return;
          }
        }

        if (res.outcome !== "found") {
          return;
        }

        const freshIds = new Set(res.detail.items.map((e) => e.event_id));
        const latestSnap = snapshotCurrentAnchor();
        if (latestSnap && freshIds.has(latestSnap.eventId)) {
          lockAnchorNow({ specificEventId: latestSnap.eventId });
        } else {
          lockAnchorNow();
        }

        const replaceAll = Boolean(
          wantsForceReplace || activeSessionRef.current?.text_purged,
        );
        markEventsRefreshed();
        dispatchEventWindow({
          type: "merge_refresh",
          expectedEpoch,
          fresh: res.detail,
          onlyHuman: onlyHumanAtStart,
          deletedEventIds: deletedIds,
          replaceAll,
        });
      } catch (rawErr) {
        if (
          !mountedRef.current ||
          clientEpoch !== clientEpochRef.current ||
          reqId !== bgEventsReqRef.current
        ) {
          return;
        }
        const err = toReadError(rawErr);
        if (err.kind === "presence_required") {
          onPresenceRequiredCleanup();
          onPresenceRequired();
          return;
        }
        // Round 5 Rule 4: Remember the failure so the next recovery signal replays it.
        failedRefreshRef.current.events = true;
        if (wantsForceReplace || activeSessionRef.current?.text_purged) {
          failedRefreshRef.current.forceReplaceWindow = true;
        }
        if (!opts.isRetry && isConnectionOrProtocolError(err)) {
          onConnectionIssue(err);
        }
        // On transient/network/daemon errors, keep existing events untouched (A5).
      } finally {
        if (eventsInFlightRef.current === reqId) {
          eventsInFlightRef.current = 0;
        }
      }
    },
    [
      handleEventGone,
      lockAnchorNow,
      markDeferredRefresh,
      markEventsRefreshed,
      mountedRef,
      onConnectionIssue,
      onPresenceRequired,
      onPresenceRequiredCleanup,
      onSessionDeleted,
      setScrollGoal,
      snapshotCurrentAnchor,
      submittingRef,
      transport,
    ],
  );

  // Replay whatever failed earlier, unless a newer refresh of the same kind is already running.
  const retryFailedRefreshes = useCallback(() => {
    const failed = failedRefreshRef.current;
    if (failed.memories && memoriesInFlightRef.current === 0) {
      void reloadActiveSessionMemories({ background: true, isRetry: true });
    }
    if (failed.events && eventsInFlightRef.current === 0) {
      void refreshVisibleEventsWindow({ isRetry: true });
    }
  }, [refreshVisibleEventsWindow, reloadActiveSessionMemories]);

  // Round 5 Rule 4: Replay any refreshes skipped/discarded during `submitting` once `submitting`
  // becomes `false`. Scheduled in a microtask so same-commit `refreshToken` handlers can coalesce
  // with `consumeDeferredRefresh()` without duplicate calls.
  useEffect(() => {
    if (submitting || submittingRef.current) return;
    let cancelled = false;
    void Promise.resolve().then(() => {
      if (cancelled || !mountedRef.current || submittingRef.current) return;
      const pending = consumeDeferredRefresh();
      if (!pending) return;
      if (pending.list) {
        onDeferredListRefresh();
      }
      if (pending.memories) {
        void reloadActiveSessionMemories({ background: true });
      }
      if (pending.events || pending.forceReplaceWindow) {
        void refreshVisibleEventsWindow({
          forceReplaceWindow: pending.forceReplaceWindow,
        });
      }
    });
    return () => {
      cancelled = true;
    };
  }, [
    consumeDeferredRefresh,
    deferredRefreshTick,
    mountedRef,
    onDeferredListRefresh,
    refreshVisibleEventsWindow,
    reloadActiveSessionMemories,
    submitting,
    submittingRef,
  ]);

  // Open a session cleanly at `end`, `around(eventId)`, `start`, or restore anchor (A5, A10, A11).
  const openSession = useCallback(
    async (session: SessionListItemView, opts: OpenSessionOptions = {}) => {
      const reqId = ++detailReqRef.current;
      const memId = ++memReqRef.current;
      openingReqRef.current = reqId;
      const prevSession = activeSessionRef.current;
      const switchingSession = prevSession?.session_id !== session.session_id;
      const becamePurged = !switchingSession && !prevSession?.text_purged && session.text_purged;
      invalidateEventWindow({ clearEvents: switchingSession });
      resetScrollForNewSession();
      if (switchingSession) {
        clearDeferredRefresh();
        // Never leave the previous conversation's messages or cards on screen under the new title:
        // they would stay actionable, and a failed open would keep them there for good.
        memoriesRef.current = [];
        verifiedBasesRef.current = new Map();
        lockedPendingIdsRef.current = new Set();
        setMemories([]);
        setVerifiedBases(new Map());
        setLockedPendingIds(new Set());
        setMemoriesTotal(0);
        setMemoriesPendingTotal(0);
      }

      const nextOnlyHuman = opts.onlyHumanOverride ?? onlyHumanRef.current;
      activeSessionRef.current = session;
      lastSessionPurgedRef.current = {
        sessionId: session.session_id,
        textPurged: session.text_purged,
      };
      setActiveSession(session);
      setMissingSessionNotice(null);
      setLocationNotice(opts.locationNote ?? null);
      setMissingItemNotice(null);
      setDetailError(null);
      setEventsLoading(true);
      setMemoriesLoadStatus("loading");
      setLocalProcessedStates({});
      setExpandedHarnessIds(new Set());
      setRawMessageIds(new Set());
      // §15.5 + §15.6.5: Preserve manual own_words choices on same-session reopen, even when the
      // session already had `text_purged: true`; only clear on session switch or `false -> true`.
      if (switchingSession || becamePurged) {
        setOwnWordsModeByEvent(new Map());
      }
      setSearchFocusContext(
        opts.focusEventId && opts.searchHit && opts.searchHit.eventId === opts.focusEventId
          ? opts.searchHit
          : null,
      );
      // §15.6.3: Clearing slices on session open/reopen MUST also clear quote-seek records so
      // long messages re-seek cleanly when re-opening the same session.
      resetAllSlicesAndSeeks();
      setMemoriesTruncated(false);
      setFocusedEventId(opts.focusEventId ?? null);
      setActivePendingMemoryId(opts.focusMemoryId ?? null);
      if (opts.onlyHumanOverride !== undefined) {
        onlyHumanRef.current = opts.onlyHumanOverride;
        setOnlyHuman(opts.onlyHumanOverride);
      }

      try {
        // §15.6.6: Clear searchFocusContext immediately upon confirmed missing target without
        // waiting for sibling requests (even if they delay or reject), guarded by `detailReqRef`.
        const clearSearchIfCurrent = () => {
          if (mountedRef.current && reqId === detailReqRef.current) {
            setSearchFocusContext(null);
          }
        };
        const memPromise = fetchAllSessionMemories(session.session_id).then((res) => {
          if (!res.found) {
            clearSearchIfCurrent();
            if (mountedRef.current) {
              onTargetConfirmedGone?.({ kind: "session", sessionId: session.session_id });
            }
          }
          return res;
        });

        let targetEventId = opts.focusEventId ?? opts.restoreAnchor?.eventId ?? null;
        let useStartPosition = false;
        let memResult: FetchedSessionMemories | null = null;

        if (!targetEventId && opts.focusMemoryId) {
          memResult = await memPromise;
          if (reqId !== detailReqRef.current) return;
          if (!memResult.found) {
            setMissingSessionNotice("这条对话已不存在或已删除。");
            activeSessionRef.current = null;
            setActiveSession(null);
            invalidateEventWindow({ clearEvents: true });
            setMemories([]);
            setMemoriesLoadStatus("idle");
            setOwnWordsModeByEvent(new Map());
            setSearchFocusContext(null);
            return;
          }
          const foundMem = memResult.items.find(
            (m) => m.memory.memory_id === opts.focusMemoryId,
          );
          if (foundMem) {
            const cls = classifySessionMemoryEvidence(foundMem);
            if (cls.matchedEvidence?.evidence.event_id) {
              targetEventId = cls.matchedEvidence.evidence.event_id;
            } else if (foundMem.placement) {
              targetEventId = foundMem.placement.event_id;
            } else {
              useStartPosition = true;
            }
          } else {
            setMissingItemNotice("未在这段对话里找到对应的记忆卡片。");
          }
        }

        const position = targetEventId
          ? ({ kind: "around", event_id: targetEventId } as const)
          : useStartPosition
            ? ({ kind: "start" } as const)
            : ({ kind: "end" } as const);

        const evPromise = transport
          .sessionEvents({
            session_id: session.session_id,
            position,
            only_human: nextOnlyHuman,
            limit: EVENTS_PAGE_LIMIT,
          })
          .then((res) => {
            if (res.outcome === "session_not_found") {
              clearSearchIfCurrent();
              if (mountedRef.current) {
                onTargetConfirmedGone?.({ kind: "session", sessionId: session.session_id });
              }
            } else if (res.outcome === "event_not_in_session") {
              clearSearchIfCurrent();
              if (targetEventId && mountedRef.current) {
                onTargetConfirmedGone?.({ kind: "event", eventId: targetEventId });
              }
            }
            return res;
          });

        const [evOutcome, resolvedMem] = await Promise.all([
          evPromise,
          memResult ? Promise.resolve(memResult) : memPromise,
        ]);

        if (reqId !== detailReqRef.current) return;

        if (evOutcome.outcome === "session_not_found" || !resolvedMem.found) {
          setMissingSessionNotice("这条对话已不存在或已删除。");
          activeSessionRef.current = null;
          setActiveSession(null);
          invalidateEventWindow({ clearEvents: true });
          setMemories([]);
          setMemoriesLoadStatus("idle");
          setOwnWordsModeByEvent(new Map());
          setSearchFocusContext(null);
          return;
        }

        let finalPage = evOutcome.outcome === "found" ? evOutcome.detail : null;
        if (evOutcome.outcome === "event_not_in_session") {
          // §15.5: Drop search snippet immediately when the targeted event is gone from the session.
          setSearchFocusContext(null);
          setMissingItemNotice("未在这段对话里找到对应的消息（可能已被删除）。");
          const fallback = await transport.sessionEvents({
            session_id: session.session_id,
            position: { kind: "end" },
            only_human: nextOnlyHuman,
            limit: EVENTS_PAGE_LIMIT,
          });
          if (reqId !== detailReqRef.current) return;
          if (fallback.outcome === "session_not_found") {
            onTargetConfirmedGone?.({ kind: "session", sessionId: session.session_id });
            setMissingSessionNotice("这条对话已不存在或已删除。");
            activeSessionRef.current = null;
            setActiveSession(null);
            invalidateEventWindow({ clearEvents: true });
            setMemories([]);
            setMemoriesLoadStatus("idle");
            setOwnWordsModeByEvent(new Map());
            setSearchFocusContext(null);
            return;
          }
          if (fallback.outcome === "found") {
            finalPage = fallback.detail;
          }
        }

        if (finalPage) {
          dispatchEventWindow({
            type: "replace_window",
            items: finalPage.items,
            total: finalPage.total,
            humanTotal: finalPage.human_total,
            hasBefore: finalPage.has_before,
            hasAfter: finalPage.has_after,
          });
        } else {
          dispatchEventWindow({ type: "reset" });
        }

        if (memId === memReqRef.current) {
          commitSessionMemories(resolvedMem, { mode: "reset" });
          failedRefreshRef.current.memories = false;
        }

        if (opts.restoreAnchor) {
          setScrollGoal({
            kind: "restore_anchor",
            eventId: opts.restoreAnchor.eventId,
            ordinal: opts.restoreAnchor.ordinal,
            screenY: opts.restoreAnchor.screenY,
            fallbackScrollTop: opts.restoreAnchor.fallbackScrollTop,
          });
        } else if (opts.restoreScrollTop !== undefined && opts.restoreScrollTop !== null) {
          setScrollGoal({ kind: "top", scrollTop: opts.restoreScrollTop });
        } else if (opts.focusMemoryId && !opts.focusEventId) {
          setScrollGoal({ kind: "card", memoryId: opts.focusMemoryId });
        } else if (targetEventId && evOutcome.outcome === "found") {
          setScrollGoal({ kind: "event", eventId: targetEventId });
        } else if (opts.focusMemoryId && useStartPosition) {
          setScrollGoal({ kind: "card", memoryId: opts.focusMemoryId });
        } else {
          setScrollGoal({ kind: "end" });
        }
      } catch (rawErr) {
        if (reqId !== detailReqRef.current) return;
        const err = toReadError(rawErr);
        if (err.kind === "presence_required") {
          onPresenceRequiredCleanup();
          onPresenceRequired();
        } else if (err.kind === "route_not_found") {
          setMemoriesLoadStatus("error");
          onRouteMissing();
        } else if (isConnectionOrProtocolError(err)) {
          setMemoriesLoadStatus("error");
          onConnectionIssue(err);
          setDetailError(presentAppError(err).body);
        } else {
          setMemoriesLoadStatus("error");
          setDetailError(presentAppError(err).body);
        }
      } finally {
        if (openingReqRef.current === reqId) {
          openingReqRef.current = 0;
        }
        if (reqId === detailReqRef.current) {
          setEventsLoading(false);
        }
      }
    },
    [
      clearDeferredRefresh,
      commitSessionMemories,
      fetchAllSessionMemories,
      invalidateEventWindow,
      mountedRef,
      onConnectionIssue,
      onPresenceRequired,
      onPresenceRequiredCleanup,
      onRouteMissing,
      onTargetConfirmedGone,
      resetAllSlicesAndSeeks,
      resetScrollForNewSession,
      setScrollGoal,
      transport,
    ],
  );

  // Load older events above (`has_before`) via unified `eventWindowReducer` (A5, Blocking #3c, NB #4a).
  const loadBeforeEvents = useCallback(async () => {
    const session = activeSessionRef.current;
    const curWindow = eventWindowRef.current;
    if (!session || !curWindow.hasBefore || loadingBefore || curWindow.events.length === 0) return;

    const first = curWindow.events[0]!;
    const clientEpoch = clientEpochRef.current;
    const expectedEpoch = curWindow.epoch;
    const reqId = ++beforeReqRef.current;
    const sessionAtStart = session.session_id;
    setLoadingBefore(true);
    lockAnchorNow();

    try {
      const res = await transport.sessionEvents({
        session_id: sessionAtStart,
        position: {
          kind: "before",
          cursor: { ordinal: first.ordinal, event_id: first.event_id },
        },
        only_human: onlyHumanRef.current,
        limit: EVENTS_PAGE_LIMIT,
      });
      if (
        !mountedRef.current ||
        clientEpoch !== clientEpochRef.current ||
        reqId !== beforeReqRef.current ||
        activeSessionRef.current?.session_id !== sessionAtStart
      ) {
        return;
      }
      if (res.outcome === "session_not_found") {
        onSessionDeleted(sessionAtStart);
        return;
      }
      if (res.outcome === "found") {
        lockAnchorNow();
        const suspiciousShrink =
          res.detail.total < curWindow.total || res.detail.human_total < curWindow.humanTotal;
        dispatchEventWindow({
          type: "prepend_before",
          expectedEpoch,
          items: res.detail.items,
          total: res.detail.total,
          humanTotal: res.detail.human_total,
          hasBefore: res.detail.has_before,
        });
        if (suspiciousShrink) {
          // Round 4 Blocker #4: Count shrank during pagination -> trigger refresh right after
          // React commits the new eventWindow so anchor snapshot & reducer state are up to date!
          setSuspiciousRefreshTick((n) => n + 1);
        }
      }
    } catch (rawErr) {
      if (clientEpoch !== clientEpochRef.current || reqId !== beforeReqRef.current) return;
      const err = toReadError(rawErr);
      if (err.kind === "presence_required") {
        onPresenceRequiredCleanup();
        onPresenceRequired();
      } else if (isConnectionOrProtocolError(err)) {
        onConnectionIssue(err);
      } else {
        onToast(presentAppError(err).body, "error");
      }
    } finally {
      if (clientEpoch === clientEpochRef.current && reqId === beforeReqRef.current) {
        setLoadingBefore(false);
      }
    }
  }, [
    loadingBefore,
    lockAnchorNow,
    mountedRef,
    onConnectionIssue,
    onPresenceRequired,
    onPresenceRequiredCleanup,
    onSessionDeleted,
    onToast,
    transport,
  ]);

  // Load newer events below (`has_after`) via unified `eventWindowReducer` (A5, Blocking #3c, Round 4 #4).
  const loadAfterEvents = useCallback(async () => {
    const session = activeSessionRef.current;
    const curWindow = eventWindowRef.current;
    if (!session || !curWindow.hasAfter || loadingAfter || curWindow.events.length === 0) return;

    const last = curWindow.events[curWindow.events.length - 1]!;
    const clientEpoch = clientEpochRef.current;
    const expectedEpoch = curWindow.epoch;
    const reqId = ++afterReqRef.current;
    const sessionAtStart = session.session_id;
    setLoadingAfter(true);

    try {
      const res = await transport.sessionEvents({
        session_id: sessionAtStart,
        position: {
          kind: "after",
          cursor: { ordinal: last.ordinal, event_id: last.event_id },
        },
        only_human: onlyHumanRef.current,
        limit: EVENTS_PAGE_LIMIT,
      });
      if (
        !mountedRef.current ||
        clientEpoch !== clientEpochRef.current ||
        reqId !== afterReqRef.current ||
        activeSessionRef.current?.session_id !== sessionAtStart
      ) {
        return;
      }
      if (res.outcome === "session_not_found") {
        onSessionDeleted(sessionAtStart);
        return;
      }
      if (res.outcome === "found") {
        const suspiciousShrink =
          res.detail.total < curWindow.total || res.detail.human_total < curWindow.humanTotal;
        dispatchEventWindow({
          type: "append_after",
          expectedEpoch,
          items: res.detail.items,
          total: res.detail.total,
          humanTotal: res.detail.human_total,
          hasAfter: res.detail.has_after,
        });
        if (suspiciousShrink) {
          // Round 4 Blocker #4: Count shrank during pagination -> trigger refresh right after
          // React commits the new eventWindow so anchor snapshot & reducer state are up to date!
          setSuspiciousRefreshTick((n) => n + 1);
        }
      }
    } catch (rawErr) {
      if (clientEpoch !== clientEpochRef.current || reqId !== afterReqRef.current) return;
      const err = toReadError(rawErr);
      if (err.kind === "presence_required") {
        onPresenceRequiredCleanup();
        onPresenceRequired();
      } else if (isConnectionOrProtocolError(err)) {
        onConnectionIssue(err);
      } else {
        onToast(presentAppError(err).body, "error");
      }
    } finally {
      if (clientEpoch === clientEpochRef.current && reqId === afterReqRef.current) {
        setLoadingAfter(false);
      }
    }
  }, [
    loadingAfter,
    mountedRef,
    onConnectionIssue,
    onPresenceRequired,
    onPresenceRequiredCleanup,
    onSessionDeleted,
    onToast,
    transport,
  ]);

  // Round 4 Blocker #4: When pagination detects a suspicious total/humanTotal shrink, run a
  // window refresh immediately after the commit so unverified out-of-window pages are dropped.
  useEffect(() => {
    if (suspiciousRefreshTick === 0) return;
    void refreshVisibleEventsWindow();
  }, [refreshVisibleEventsWindow, suspiciousRefreshTick]);

  // Toggle "只看我说的" via `only_human`, rolling back on failure and handling non-found outcomes
  // cleanly (A5, A6, §14.3, §14.7).
  const handleToggleOnlyHuman = useCallback(async () => {
    const session = activeSessionRef.current;
    if (!session || eventsLoading) return;

    const prevOnlyHuman = onlyHumanRef.current;
    const nextOnlyHuman = !prevOnlyHuman;
    const anchor = lockAnchorNow({ preferHuman: nextOnlyHuman });
    const reqId = ++detailReqRef.current;
    invalidateEventWindow();

    onlyHumanRef.current = nextOnlyHuman;
    setOnlyHuman(nextOnlyHuman);
    setEventsLoading(true);
    setMissingItemNotice(null);

    try {
      const position = anchor
        ? ({ kind: "around", event_id: anchor.eventId } as const)
        : ({ kind: "end" } as const);

      const res = await transport.sessionEvents({
        session_id: session.session_id,
        position,
        only_human: nextOnlyHuman,
        limit: EVENTS_PAGE_LIMIT,
      });
      if (reqId !== detailReqRef.current) return;

      if (res.outcome === "session_not_found") {
        onSessionDeleted(session.session_id);
        return;
      }

      let finalPage = res.outcome === "found" ? res.detail : null;
      let fellBackToEnd = false;

      if (res.outcome === "event_not_in_session") {
        // Round 4 Blocker #5 + NB #5 + §15.5: Immediately remove the confirmed-missing anchor and
        // drop any search focus context BEFORE attempting the `end` fallback!
        setSearchFocusContext(null);
        if (anchor) {
          handleEventGone(anchor.eventId);
        }
        setMissingItemNotice("未在这段对话里找到对应的消息（可能已被删除）。");
        fellBackToEnd = true;
        const fallback = await transport.sessionEvents({
          session_id: session.session_id,
          position: { kind: "end" },
          only_human: nextOnlyHuman,
          limit: EVENTS_PAGE_LIMIT,
        });
        if (reqId !== detailReqRef.current) return;
        if (fallback.outcome === "session_not_found") {
          onSessionDeleted(session.session_id);
          return;
        }
        if (fallback.outcome === "found") {
          finalPage = fallback.detail;
        }
      }

      if (finalPage) {
        if (!fellBackToEnd && anchor) {
          restoreAnchorLock(anchor);
        } else {
          setScrollGoal({ kind: "end" });
        }
        dispatchEventWindow({
          type: "replace_window",
          items: finalPage.items,
          total: finalPage.total,
          humanTotal: finalPage.human_total,
          hasBefore: finalPage.has_before,
          hasAfter: finalPage.has_after,
        });
      } else {
        // Unexpected non-found outcome -> revert checkbox so UI never lies!
        onlyHumanRef.current = prevOnlyHuman;
        setOnlyHuman(prevOnlyHuman);
      }
    } catch (rawErr) {
      if (reqId !== detailReqRef.current) return;
      // Roll back checkbox to match still-displayed events (A6)!
      onlyHumanRef.current = prevOnlyHuman;
      setOnlyHuman(prevOnlyHuman);
      const err = toReadError(rawErr);
      if (err.kind === "presence_required") {
        onPresenceRequiredCleanup();
        onPresenceRequired();
      } else if (err.kind === "route_not_found") {
        onRouteMissing();
      } else if (isConnectionOrProtocolError(err)) {
        onConnectionIssue(err);
      } else {
        onToast(presentAppError(err).body, "error");
      }
    } finally {
      if (reqId === detailReqRef.current) {
        setEventsLoading(false);
      }
    }
  }, [
    eventsLoading,
    handleEventGone,
    invalidateEventWindow,
    lockAnchorNow,
    onConnectionIssue,
    onPresenceRequired,
    onPresenceRequiredCleanup,
    onRouteMissing,
    onSessionDeleted,
    onToast,
    restoreAnchorLock,
    setScrollGoal,
    transport,
  ]);

  // Load event window for an unloaded pending card, invalidating in-flight paging and targeting
  // `{ kind: "card", memoryId }` so hidden `only_human` targets never block scroll (A5, A11).
  const loadWindowForCard = useCallback(
    async (memoryId: string) => {
      const session = activeSessionRef.current;
      const mem = memoriesRef.current.find((m) => m.memory.memory_id === memoryId);
      if (!session || !mem) return;

      const cls = classifySessionMemoryEvidence(mem);
      const targetEventId =
        cls.matchedEvidence?.evidence.event_id ?? mem.placement?.event_id ?? null;
      const position = targetEventId
        ? ({ kind: "around", event_id: targetEventId } as const)
        : ({ kind: "start" } as const);

      const reqId = ++detailReqRef.current;
      invalidateEventWindow();
      setEventsLoading(true);

      try {
        const res = await transport.sessionEvents({
          session_id: session.session_id,
          position,
          only_human: onlyHumanRef.current,
          limit: EVENTS_PAGE_LIMIT,
        });
        if (reqId !== detailReqRef.current) return;
        if (res.outcome === "session_not_found") {
          onSessionDeleted(session.session_id);
          return;
        }
        if (res.outcome === "found") {
          dispatchEventWindow({
            type: "replace_window",
            items: res.detail.items,
            total: res.detail.total,
            humanTotal: res.detail.human_total,
            hasBefore: res.detail.has_before,
            hasAfter: res.detail.has_after,
          });
          // A11: ALWAYS scroll to `{ kind: "card" }` (not `{ kind: "event" }`!) so cards
          // anchored to hidden non-human events still scroll to the card box cleanly!
          setScrollGoal({ kind: "card", memoryId }, true);
        } else if (res.outcome === "event_not_in_session") {
          if (targetEventId) {
            handleEventGone(targetEventId);
          }
          setMissingItemNotice("未在这段对话里找到对应的消息（可能已被删除）。");
          setScrollGoal({ kind: "card", memoryId }, true);
        }
      } catch (rawErr) {
        if (reqId !== detailReqRef.current) return;
        const err = toReadError(rawErr);
        if (err.kind === "presence_required") {
          onPresenceRequiredCleanup();
          onPresenceRequired();
        } else {
          onToast(presentAppError(err).body, "error");
        }
      } finally {
        if (reqId === detailReqRef.current) {
          setEventsLoading(false);
        }
      }
    },
    [
      handleEventGone,
      invalidateEventWindow,
      onPresenceRequired,
      onPresenceRequiredCleanup,
      onSessionDeleted,
      onToast,
      setScrollGoal,
      transport,
    ],
  );

  // Long message continuation strictly via `next_text_from` with unified `handleEventGone` (§14.3, B12, Blocker #5).
  const handleLoadMoreText = useCallback(
    async (eventId: string, nextTextFrom: number) => {
      const session = activeSessionRef.current;
      const ev = eventsRef.current.find((e) => e.event_id === eventId);
      if (!session || !ev) return;

      const sliceEpoch = sliceEpochRef.current;
      const expectedWindowEpoch = eventWindowRef.current.epoch;
      lockAnchorNow();
      setSliceMap((prev) => {
        const next = new Map(prev);
        const cur = next.get(eventId)?.chunks ?? initLongMessageChunks(ev);
        next.set(eventId, { chunks: cur, loading: true, error: null });
        return next;
      });

      try {
        const res = await transport.eventContext({
          event_id: eventId,
          session_id: session.session_id,
          before: 0,
          after: 0,
          text_from: nextTextFrom,
        });
        if (
          !mountedRef.current ||
          sliceEpoch !== sliceEpochRef.current ||
          activeSessionRef.current?.session_id !== session.session_id ||
          !eventsRef.current.some((e) => e.event_id === eventId)
        ) {
          return;
        }
        if (res.outcome === "event_not_found") {
          handleEventGone(eventId, expectedWindowEpoch);
          return;
        }
        if (res.outcome !== "found") {
          setSliceMap((prev) => {
            const next = new Map(prev);
            const cur = next.get(eventId)?.chunks ?? initLongMessageChunks(ev);
            next.set(eventId, {
              chunks: cur,
              loading: false,
              error: "无法继续读取该消息的后续内容。",
            });
            return next;
          });
          return;
        }
        const slice = sliceFromEventText(res.detail.event);
        setSliceMap((prev) => {
          const next = new Map(prev);
          const cur = next.get(eventId)?.chunks ?? initLongMessageChunks(ev);
          next.set(eventId, {
            chunks: mergeTextSlice(cur, slice, res.detail.event.total_chars),
            loading: false,
            error: null,
          });
          return next;
        });
      } catch (rawErr) {
        if (
          !mountedRef.current ||
          sliceEpoch !== sliceEpochRef.current ||
          !eventsRef.current.some((e) => e.event_id === eventId)
        ) {
          return;
        }
        const err = toReadError(rawErr);
        if (err.kind === "presence_required") {
          onPresenceRequiredCleanup();
          onPresenceRequired();
          return;
        }
        setSliceMap((prev) => {
          const next = new Map(prev);
          const cur = next.get(eventId)?.chunks ?? initLongMessageChunks(ev);
          next.set(eventId, {
            chunks: cur,
            loading: false,
            error: presentAppError(err).body,
          });
          return next;
        });
      }
    },
    [handleEventGone, lockAnchorNow, mountedRef, onPresenceRequired, onPresenceRequiredCleanup, transport],
  );

  // Fill skipped gap between chunk 0 and a jumped-to quote slice (§14.3, A8, Round 4 Blocker #5).
  const handleFillTextGap = useCallback(
    async (
      eventId: string,
      gapIndex: number,
      startOffset: number,
      targetOffset: number,
      targetEndOffset: number | null,
    ) => {
      const session = activeSessionRef.current;
      const ev = eventsRef.current.find((e) => e.event_id === eventId);
      if (!session || !ev) return;

      const sliceEpoch = sliceEpochRef.current;
      const expectedWindowEpoch = eventWindowRef.current.epoch;
      lockAnchorNow();
      setSliceMap((prev) => {
        const next = new Map(prev);
        const cur = next.get(eventId)?.chunks ?? initLongMessageChunks(ev);
        next.set(eventId, { chunks: cur, loading: true, error: null });
        return next;
      });

      const isCurrent = () =>
        mountedRef.current &&
        sliceEpoch === sliceEpochRef.current &&
        activeSessionRef.current?.session_id === session.session_id &&
        eventsRef.current.some((e) => e.event_id === eventId);

      try {
        const filled = await fetchGapFillSlices(transport, {
          sessionId: session.session_id,
          eventId,
          startOffset,
          targetOffset,
          targetEndOffset,
          isCurrent,
        });
        if (!isCurrent()) {
          return;
        }
        if (filled.status === "event_gone") {
          // Round 4 Blocker #5 (P2): Gap fill confirmed event missing -> unified removal!
          handleEventGone(eventId, expectedWindowEpoch);
          return;
        }
        setSliceMap((prev) => {
          const next = new Map(prev);
          const cur = next.get(eventId)?.chunks ?? initLongMessageChunks(ev);
          next.set(eventId, {
            chunks: stitchGapFill(cur, gapIndex, filled.slices, filled.totalChars),
            loading: false,
            error: null,
          });
          return next;
        });
      } catch (rawErr) {
        if (!isCurrent()) return;
        const err = toReadError(rawErr);
        if (err.kind === "presence_required") {
          onPresenceRequiredCleanup();
          onPresenceRequired();
          return;
        }
        setSliceMap((prev) => {
          const next = new Map(prev);
          const cur = next.get(eventId)?.chunks ?? initLongMessageChunks(ev);
          next.set(eventId, {
            chunks: cur,
            loading: false,
            error: presentAppError(err).body,
          });
          return next;
        });
      }
    },
    [handleEventGone, lockAnchorNow, mountedRef, onPresenceRequired, onPresenceRequiredCleanup, transport],
  );

  // Auto-seek quotes past 4000 chars for tied memories on truncated long messages (A7, Blocker #5).
  // Never cancels sibling in-flight seeks on unrelated state updates; catches all rejections,
  // allows one retry on subsequent refresh, and routes `event_gone` to unified `handleEventGone`.
  const triggerQuoteAutoSeek = useCallback(
    (
      resolvedAnchors: readonly ResolvedCardAnchor[],
      ownWordsOverrides?: ReadonlyMap<string, OwnWordsDisplayMode>,
      searchFocus?: SearchHitLocation | null,
    ) => {
      const session = activeSessionRef.current;
      if (!session) return;
      const sessionId = session.session_id;
      const epochAtStart = seekEpochRef.current;

      for (const anchor of resolvedAnchors) {
        if (!anchor.tied || !anchor.matchedEventId || !anchor.matchedQuote) continue;
        const ev = eventsRef.current.find((e) => e.event_id === anchor.matchedEventId);
        if (!ev || ev.next_text_from === null) continue;

        const existing = sliceMapRef.current.get(ev.event_id)?.chunks ?? initLongMessageChunks(ev);
        // §15.5: Use the single shared display-mode resolver so Search auto-expand, manual toggle,
        // and evidence auto-expand all drive quote-slice fetching identically.
        const displayMode = resolveMessageDisplayMode({
          event: ev,
          chunks: existing,
          manualMode: ownWordsOverrides?.get(ev.event_id),
          evidenceQuote: anchor.matchedQuote,
          evidenceSpan: anchor.matchedSpan,
          searchFocus,
        });
        if (displayMode === "own") {
          continue;
        }

        if (hasQuoteInChunks(existing, anchor.matchedQuote, anchor.matchedSpan, ev.own_words)) {
          continue;
        }

        const curSig = chunksSignature(existing);
        const curSliceEpoch = sliceEpochRef.current;
        const seekKey = `${sessionId}:${ev.event_id}:${anchor.matchedQuote}:${anchor.matchedSpan ? `${anchor.matchedSpan.char_start}-${anchor.matchedSpan.char_end}` : "nospan"}`;
        const prevRec = quoteSeekStateRef.current.get(seekKey);
        if (prevRec) {
          // §15.6.8: Only an `in_flight` record from the CURRENT slice epoch blocks a new seek.
          if (prevRec.status === "in_flight") {
            if (prevRec.sliceEpoch === curSliceEpoch) continue;
          } else if (prevRec.chunksSig === curSig) {
            if (prevRec.status === "done") continue;
            // Allow exactly one automatic retry after an earlier error (attempts < 2).
            if (prevRec.status === "failed" && prevRec.attempts >= 2) continue;
          }
        }

        const attempts =
          prevRec && prevRec.status !== "in_flight" && prevRec.chunksSig === curSig
            ? prevRec.attempts + 1
            : 1;
        const targetEventId = ev.event_id;
        const targetQuote = anchor.matchedQuote;
        const targetSpan = anchor.matchedSpan;
        const targetOwnWords = ev.own_words;
        const sliceEpochAtStart = curSliceEpoch;
        const myRec: QuoteSeekRecord = {
          eventId: ev.event_id,
          status: "in_flight",
          attempts,
          chunksSig: curSig,
          sliceEpoch: sliceEpochAtStart,
        };
        quoteSeekStateRef.current.set(seekKey, myRec);

        const isOwnRecord = () => quoteSeekStateRef.current.get(seekKey) === myRec;
        const isCurrent = () =>
          mountedRef.current &&
          seekEpochRef.current === epochAtStart &&
          sliceEpochRef.current === sliceEpochAtStart &&
          activeSessionRef.current?.session_id === sessionId &&
          eventsRef.current.some((e) => e.event_id === targetEventId);

        void fetchLongEventQuoteSlice(transport, {
          sessionId,
          eventId: targetEventId,
          initial: existing,
          quote: targetQuote,
          span: targetSpan,
          ownWords: targetOwnWords,
          isCurrent,
        })
          .then((result) => {
            if (!isCurrent()) {
              // §15.6.8: Only touch our own record so a stale request never removes a newer seek!
              if (isOwnRecord()) {
                quoteSeekStateRef.current.delete(seekKey);
              }
              return;
            }
            if (result.status === "event_gone") {
              // Round 4 Blocker #5 (P6): Auto quote seek confirmed event missing -> unified removal!
              if (isOwnRecord()) {
                quoteSeekStateRef.current.delete(seekKey);
              }
              handleEventGone(targetEventId);
              return;
            }
            if (result.status !== "found") {
              if (isOwnRecord()) {
                quoteSeekStateRef.current.set(seekKey, {
                  ...myRec,
                  status: "done",
                });
              }
              return;
            }
            lockAnchorNow();
            let mergedSig = curSig;
            setSliceMap((prev) => {
              const next = new Map(prev);
              const cur = next.get(targetEventId)?.chunks ?? existing;
              const merged = mergeTextSlice(cur, result.slice, result.totalChars);
              mergedSig = chunksSignature(merged);
              next.set(targetEventId, {
                chunks: merged,
                loading: false,
                error: null,
              });
              return next;
            });
            if (isOwnRecord()) {
              quoteSeekStateRef.current.set(seekKey, {
                ...myRec,
                status: "done",
                chunksSig: mergedSig,
              });
            }
          })
          .catch((rawErr) => {
            if (!isCurrent()) {
              if (isOwnRecord()) {
                quoteSeekStateRef.current.delete(seekKey);
              }
              return;
            }
            if (isOwnRecord()) {
              quoteSeekStateRef.current.set(seekKey, {
                ...myRec,
                status: "failed",
              });
            }
            const err = toReadError(rawErr);
            if (err.kind === "presence_required") {
              onPresenceRequiredCleanup();
              onPresenceRequired();
            }
          });
      }
    },
    [handleEventGone, lockAnchorNow, mountedRef, onPresenceRequired, onPresenceRequiredCleanup, transport],
  );

  // Expose refreshToken so ConversationsPage's seek effect retries failed seeks once on refresh.
  void refreshToken;

  return {
    activeSession,
    setActiveSession,
    activeSessionRef,
    missingSessionNotice,
    setMissingSessionNotice,
    locationNotice,
    setLocationNotice,
    missingItemNotice,
    setMissingItemNotice,
    onlyHuman,
    onlyHumanRef,
    events,
    eventsRef,
    eventsTotal,
    hasBefore,
    hasAfter,
    eventsLoading,
    setEventsLoading,
    loadingBefore,
    loadingAfter,
    detailError,
    memories,
    setMemories,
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
    setFocusedEventId,
    activePendingMemoryId,
    setActivePendingMemoryId,
    openSession,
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
  };
}
