import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import {
  computeConversationLayout,
  TWO_COLUMN_MIN_CONTENT_WIDTH,
  type ConversationLayoutMode,
  type ConversationLayoutResult,
  type LayoutCardInput,
  type LayoutMessageInput,
  type ResolvedCardAnchor,
  type TranscriptDisplayItem,
} from "../utils/conversationLayout";

const VIRTUAL_OVERSCAN_PX = 700;
const MAX_RENDERED_MESSAGES = 120;

export interface AnchorLock {
  msgId: string | null;
  eventId: string;
  ordinal: number;
  screenY: number;
}

export type PendingScrollGoal =
  | { kind: "end" }
  | { kind: "event"; eventId: string; fallbackOrdinal?: number | null }
  | { kind: "card"; memoryId: string }
  | {
      kind: "restore_anchor";
      eventId: string;
      ordinal: number | null;
      screenY: number;
      fallbackScrollTop: number;
    }
  | { kind: "top"; scrollTop: number };

function estimateMessageHeight(item: TranscriptDisplayItem): number {
  if (item.kind === "harness_group") {
    return item.expanded ? 44 + item.events.length * 64 : 44;
  }
  const ow = item.event.own_words;
  if (ow) {
    let lines = 0;
    let chips = 0;
    let hasT3 = false;
    for (const part of ow.parts) {
      if (part.type === "text") {
        lines += Math.max(
          1,
          Math.min(28, Math.ceil(part.text.length / 52) + (part.text.match(/\n/g)?.length ?? 0)),
        );
      } else if (part.kind === "t3") {
        hasT3 = true;
      } else {
        chips += 1;
      }
    }
    const extra = chips * 34 + (hasT3 ? 28 : 0) + (ow.truncated ? 34 : 0);
    return 44 + Math.max(1, lines) * 22 + extra;
  }
  const len = item.event.text.length;
  const lines = Math.max(
    1,
    Math.min(28, Math.ceil(len / 52) + (item.event.text.match(/\n/g)?.length ?? 0)),
  );
  const extra = item.event.next_text_from !== null ? 36 : 0;
  return 44 + lines * 22 + extra;
}

function estimateCardHeight(anchor: ResolvedCardAnchor): number {
  const bodyLen = Math.min(220, anchor.memory.body.length);
  const lines = Math.max(1, Math.min(8, Math.ceil(bodyLen / 28)));
  const footer = anchor.memory.pending !== null || !anchor.tied ? 76 : 24;
  return 96 + lines * 20 + footer;
}

function pickInitialLayoutMode(): ConversationLayoutMode {
  if (typeof window !== "undefined" && window.innerWidth > 0 && window.innerWidth < 1240) {
    return "single-column";
  }
  return "two-column";
}

interface UseConversationScrollOptions {
  activeSessionId: string | null;
  displayItems: readonly TranscriptDisplayItem[];
  resolvedAnchors: readonly ResolvedCardAnchor[];
  anchorByMemoryId: ReadonlyMap<string, ResolvedCardAnchor>;
  activePendingMemoryId: string | null;
  focusedEventId: string | null;
  eventsLoading: boolean;
  hasBefore: boolean;
  hasAfter: boolean;
  loadingBefore: boolean;
  loadingAfter: boolean;
  onReachTop(): void;
  onReachBottom(): void;
}

/**
 * Manages conversation transcript layout measurement, two-column/single-column responsive switch,
 * virtualized window (< 200 DOM messages), scroll goals (including anchor-restored Back & card
 * targeting), and pre-paint scroll-anchor stability (B17, A10, A11, §14.3–§14.4).
 */
export function useConversationScroll({
  activeSessionId,
  displayItems,
  resolvedAnchors,
  anchorByMemoryId,
  activePendingMemoryId,
  focusedEventId,
  eventsLoading,
  hasBefore,
  hasAfter,
  loadingBefore,
  loadingAfter,
  onReachTop,
  onReachBottom,
}: UseConversationScrollOptions) {
  const [layoutMode, setLayoutMode] = useState<ConversationLayoutMode>(pickInitialLayoutMode);
  const [measuredHeights, setMeasuredHeights] = useState<Map<string, number>>(() => new Map());
  const [scrollGoalTick, setScrollGoalTick] = useState<number>(0);
  // Round 4 Blocker #1: Derive `positioningSettled` directly from `settledLayout === layout`
  // (plus `!eventsLoading && !hasPendingGoal`), eliminating manual on/off lock toggles.
  const [settledLayout, setSettledLayout] = useState<ConversationLayoutResult | null>(null);
  const [hasPendingGoal, setHasPendingGoal] = useState<boolean>(false);
  const [positionSettleTick, setPositionSettleTick] = useState<number>(0);
  const [viewportMetrics, setViewportMetrics] = useState<{
    scrollTop: number;
    height: number;
    stageOffset: number;
  }>({
    scrollTop: 0,
    height: 900,
    stageOffset: 0,
  });

  const detailPaneRef = useRef<HTMLDivElement | null>(null);
  const scrollerRef = useRef<HTMLDivElement | null>(null);
  const stageRef = useRef<HTMLDivElement | null>(null);
  const dockRef = useRef<HTMLDivElement | null>(null);

  const layoutRef = useRef<ConversationLayoutResult>({
    mode: layoutMode,
    messages: [],
    cards: [],
    totalHeight: 0,
  });
  const displayItemsRef = useRef<readonly TranscriptDisplayItem[]>([]);
  const anchorLockRef = useRef<AnchorLock | null>(null);
  const anchorLockTimerRef = useRef<number | null>(null);
  const pendingScrollGoalRef = useRef<PendingScrollGoal | null>(null);
  const settledLayoutRef = useRef<ConversationLayoutResult | null>(null);
  const hasPendingGoalRef = useRef<boolean>(false);
  const lastAppliedScrollTopRef = useRef<number | null>(null);

  // Measure content pane width -> two-column (>= 900px) vs single-column (< 900px) (§14.4).
  useLayoutEffect(() => {
    const pane = detailPaneRef.current;
    if (!pane) return;

    const updateMode = () => {
      const w = pane.getBoundingClientRect().width;
      if (w > 0) {
        const next: ConversationLayoutMode =
          w >= TWO_COLUMN_MIN_CONTENT_WIDTH ? "two-column" : "single-column";
        setLayoutMode((prev) => (prev === next ? prev : next));
      }
    };

    updateMode();
    if (typeof ResizeObserver === "undefined") {
      window.addEventListener("resize", updateMode);
      return () => window.removeEventListener("resize", updateMode);
    }
    const ro = new ResizeObserver(updateMode);
    ro.observe(pane);
    return () => ro.disconnect();
  }, [activeSessionId]);

  const getStageOffsetTop = useCallback((): number => {
    const scroller = scrollerRef.current;
    const stage = stageRef.current;
    if (!scroller || !stage) return 0;
    const sRect = scroller.getBoundingClientRect();
    const stRect = stage.getBoundingClientRect();
    if (sRect.height === 0 && stRect.top === 0) {
      return stage.offsetTop;
    }
    return stRect.top - sRect.top + scroller.scrollTop;
  }, []);

  const scheduleAnchorLockClear = useCallback(() => {
    if (anchorLockTimerRef.current !== null) {
      window.clearTimeout(anchorLockTimerRef.current);
    }
    anchorLockTimerRef.current = window.setTimeout(() => {
      anchorLockRef.current = null;
      anchorLockTimerRef.current = null;
    }, 450);
  }, []);

  useEffect(() => {
    return () => {
      if (anchorLockTimerRef.current !== null) {
        window.clearTimeout(anchorLockTimerRef.current);
      }
    };
  }, []);

  const snapshotCurrentAnchor = useCallback(
    (opts: { preferHuman?: boolean; specificEventId?: string } = {}): AnchorLock | null => {
      const scroller = scrollerRef.current;
      const curLayout = layoutRef.current;
      const dItems = displayItemsRef.current;
      if (!scroller || curLayout.messages.length === 0 || dItems.length === 0) {
        return null;
      }

      const stageOffset = getStageOffsetTop();
      const stageScrollTop = scroller.scrollTop - stageOffset;
      const viewHeight = scroller.clientHeight > 0 ? scroller.clientHeight : 900;

      if (opts.specificEventId) {
        const idx = dItems.findIndex((it) => it.eventIds.includes(opts.specificEventId!));
        if (idx >= 0 && curLayout.messages[idx]) {
          const box = curLayout.messages[idx]!;
          const item = dItems[idx]!;
          return {
            msgId: item.id,
            eventId: opts.specificEventId,
            ordinal: item.minOrdinal,
            screenY: stageOffset + box.top - scroller.scrollTop,
          };
        }
      }

      const visibleIndices: number[] = [];
      for (let i = 0; i < curLayout.messages.length; i++) {
        const box = curLayout.messages[i]!;
        if (box.bottom > stageScrollTop + 8 && box.top < stageScrollTop + viewHeight) {
          visibleIndices.push(i);
        }
      }
      if (visibleIndices.length === 0) {
        let bestIdx = 0;
        let bestDist = Infinity;
        for (let i = 0; i < curLayout.messages.length; i++) {
          const dist = Math.abs(curLayout.messages[i]!.top - stageScrollTop);
          if (dist < bestDist) {
            bestDist = dist;
            bestIdx = i;
          }
        }
        visibleIndices.push(bestIdx);
      }

      let chosenIdx = visibleIndices[0]!;
      const firstBox = curLayout.messages[chosenIdx]!;
      if (firstBox.top < stageScrollTop - 2 && visibleIndices.length > 1) {
        const secondIdx = visibleIndices[1]!;
        const secondBox = curLayout.messages[secondIdx]!;
        if (secondBox.top - stageScrollTop < viewHeight * 0.45) {
          chosenIdx = secondIdx;
        }
      }

      if (opts.preferHuman) {
        const visibleHuman = visibleIndices.find((idx) => {
          const it = dItems[idx];
          return (
            it?.kind === "message" &&
            it.event.author_kind === "human" &&
            it.event.role === "user"
          );
        });
        if (visibleHuman !== undefined) {
          chosenIdx = visibleHuman;
        }
      }

      const item = dItems[chosenIdx]!;
      const box = curLayout.messages[chosenIdx]!;
      return {
        msgId: item.id,
        eventId: item.eventIds[0]!,
        ordinal: item.minOrdinal,
        screenY: stageOffset + box.top - scroller.scrollTop,
      };
    },
    [getStageOffsetTop],
  );

  const lockAnchorNow = useCallback(
    (opts: { preferHuman?: boolean; specificEventId?: string } = {}): AnchorLock | null => {
      const snap = snapshotCurrentAnchor(opts);
      if (snap) {
        anchorLockRef.current = snap;
        scheduleAnchorLockClear();
      }
      return snap;
    },
    [scheduleAnchorLockClear, snapshotCurrentAnchor],
  );

  const restoreAnchorLock = useCallback(
    (anchor: AnchorLock | null) => {
      anchorLockRef.current = anchor;
      if (anchor) {
        scheduleAnchorLockClear();
      }
    },
    [scheduleAnchorLockClear],
  );

  const setScrollGoal = useCallback((goal: PendingScrollGoal | null, triggerLayout = false) => {
    pendingScrollGoalRef.current = goal;
    if (goal) {
      anchorLockRef.current = null;
      hasPendingGoalRef.current = true;
      setHasPendingGoal(true);
    } else {
      hasPendingGoalRef.current = false;
      setHasPendingGoal(false);
    }
    if (triggerLayout) {
      setScrollGoalTick((n) => n + 1);
    }
  }, []);

  const resetScrollForNewSession = useCallback(() => {
    setMeasuredHeights(new Map());
    anchorLockRef.current = null;
    pendingScrollGoalRef.current = null;
    hasPendingGoalRef.current = false;
    setHasPendingGoal(false);
    settledLayoutRef.current = null;
    setSettledLayout(null);
    lastAppliedScrollTopRef.current = null;
  }, []);

  const layout = useMemo<ConversationLayoutResult>(() => {
    const msgInputs: LayoutMessageInput[] = displayItems.map((it) => ({
      id: it.id,
      height: measuredHeights.get(`m:${it.id}`) ?? estimateMessageHeight(it),
    }));
    const cardInputs: LayoutCardInput[] = resolvedAnchors.map((a) => ({
      id: a.memory.memory.memory_id,
      messageIndex: a.messageIndex,
      height: measuredHeights.get(`c:${a.memory.memory.memory_id}`) ?? estimateCardHeight(a),
      orderKey: a.orderKey,
      tied: a.tied,
    }));
    return computeConversationLayout({
      messages: msgInputs,
      cards: cardInputs,
      mode: layoutMode,
    });
  }, [displayItems, layoutMode, measuredHeights, resolvedAnchors]);

  // Keep refs updated in layout effect before scroll compensation runs.
  useLayoutEffect(() => {
    layoutRef.current = layout;
    displayItemsRef.current = displayItems;
  }, [displayItems, layout]);

  // Apply stage height + exact scroll goal OR pre-paint anchor compensation (A10, A11, §14.7).
  useLayoutEffect(() => {
    const stage = stageRef.current;
    const scroller = scrollerRef.current;
    if (stage) {
      stage.style.height = `${layout.totalHeight}px`;
    }
    if (!scroller) return;

    const stageOffset = getStageOffsetTop();
    const goal = pendingScrollGoalRef.current;

    const applyScrollTop = (targetTop: number) => {
      const maxScroll = Math.max(0, scroller.scrollHeight - scroller.clientHeight);
      const clamped = Math.max(0, Math.min(maxScroll > 0 ? maxScroll : targetTop, targetTop));
      scroller.scrollTop = clamped;
      lastAppliedScrollTopRef.current = scroller.scrollTop;
      setViewportMetrics({
        scrollTop: scroller.scrollTop,
        height: scroller.clientHeight > 0 ? scroller.clientHeight : 900,
        stageOffset,
      });
    };

    const findNearestByOrdinal = (ordinal: number): number => {
      let bestIdx = 0;
      let bestDist = Infinity;
      for (let i = 0; i < displayItems.length; i++) {
        const d = Math.abs(displayItems[i]!.minOrdinal - ordinal);
        if (d < bestDist) {
          bestDist = d;
          bestIdx = i;
        }
      }
      return bestIdx;
    };

    const markSettled = (forceTick = false) => {
      const goalWasPending = hasPendingGoalRef.current;
      const layoutChanged = settledLayoutRef.current !== layout;
      hasPendingGoalRef.current = false;
      settledLayoutRef.current = layout;
      if (goalWasPending) {
        setHasPendingGoal(false);
      }
      if (layoutChanged) {
        setSettledLayout(layout);
      }
      if (goalWasPending || layoutChanged || forceTick) {
        setPositionSettleTick((n) => n + 1);
      }
    };

    if (goal) {
      if (goal.kind === "end") {
        if (eventsLoading) return;
        if (layout.totalHeight > 0) {
          const target = Math.max(0, scroller.scrollHeight - scroller.clientHeight);
          applyScrollTop(target);
          pendingScrollGoalRef.current = null;
          markSettled(true);
        } else if (displayItems.length === 0) {
          pendingScrollGoalRef.current = null;
          markSettled(true);
        }
        return;
      }

      if (goal.kind === "top") {
        if (eventsLoading) return;
        applyScrollTop(goal.scrollTop);
        pendingScrollGoalRef.current = null;
        markSettled(true);
        return;
      }

      if (goal.kind === "restore_anchor") {
        // Wait until events finish loading before resolving or falling back (A10).
        if (eventsLoading) {
          return;
        }
        if (displayItems.length === 0 || layout.messages.length === 0) {
          applyScrollTop(goal.fallbackScrollTop);
          pendingScrollGoalRef.current = null;
          markSettled(true);
          return;
        }
        let idx = displayItems.findIndex((it) => it.eventIds.includes(goal.eventId));
        if (idx < 0 && goal.ordinal !== null) {
          idx = findNearestByOrdinal(goal.ordinal);
        }
        const box = idx >= 0 ? layout.messages[idx] : undefined;
        if (box) {
          const desired = Math.max(0, stageOffset + box.top - goal.screenY);
          applyScrollTop(desired);
          pendingScrollGoalRef.current = null;
          anchorLockRef.current = {
            msgId: displayItems[idx]!.id,
            eventId: displayItems[idx]!.eventIds[0] ?? goal.eventId,
            ordinal: displayItems[idx]!.minOrdinal,
            screenY: stageOffset + box.top - scroller.scrollTop,
          };
          scheduleAnchorLockClear();
          markSettled(true);
          return;
        }
        applyScrollTop(goal.fallbackScrollTop);
        pendingScrollGoalRef.current = null;
        markSettled(true);
        return;
      }

      if (goal.kind === "event") {
        if (eventsLoading) return;
        let idx = displayItems.findIndex((it) => it.eventIds.includes(goal.eventId));
        if (idx < 0 && displayItems.length > 0) {
          // Target event may be hidden by `only_human` or deleted (A11): fall back cleanly and
          // ALWAYS clear pendingScrollGoal so future anchor compensation is never blocked!
          idx =
            goal.fallbackOrdinal !== undefined && goal.fallbackOrdinal !== null
              ? findNearestByOrdinal(goal.fallbackOrdinal)
              : 0;
        }
        const box = idx >= 0 ? layout.messages[idx] : undefined;
        if (box) {
          const desired =
            idx === 0 && stageOffset + box.top < 220 ? 0 : Math.max(0, stageOffset + box.top - 72);
          applyScrollTop(desired);
          pendingScrollGoalRef.current = null;
          anchorLockRef.current = {
            msgId: displayItems[idx]!.id,
            eventId: displayItems[idx]!.eventIds[0] ?? goal.eventId,
            ordinal: displayItems[idx]!.minOrdinal,
            screenY: stageOffset + box.top - scroller.scrollTop,
          };
          scheduleAnchorLockClear();
          markSettled(true);
          return;
        }
        if (displayItems.length === 0) {
          pendingScrollGoalRef.current = null;
          markSettled(true);
        }
        return;
      }

      if (goal.kind === "card") {
        if (eventsLoading) return;
        const cardBox = layout.cards.find((c) => c.id === goal.memoryId);
        if (cardBox) {
          // Place the card comfortably in view above the floating dock (A3, A11).
          const viewH = scroller.clientHeight > 0 ? scroller.clientHeight : 900;
          const dockH = dockRef.current?.getBoundingClientRect().height ?? 84;
          const usableH = Math.max(180, viewH - dockH - 24);
          let desired: number;
          if (cardBox.top < 12 && stageOffset + cardBox.bottom <= usableH) {
            desired = 0;
          } else if (cardBox.height <= usableH - 48) {
            desired = Math.max(0, stageOffset + cardBox.top - 48);
          } else {
            // Card taller than viewport above dock -> align top near top so user reads downward.
            desired = Math.max(0, stageOffset + cardBox.top - 24);
          }
          applyScrollTop(desired);
          pendingScrollGoalRef.current = null;
          const msgIdx = cardBox.messageIndex;
          const msgBox = msgIdx >= 0 ? layout.messages[msgIdx] : undefined;
          const msgItem = msgIdx >= 0 ? displayItems[msgIdx] : undefined;
          if (msgBox && msgItem) {
            anchorLockRef.current = {
              msgId: msgItem.id,
              eventId: msgItem.eventIds[0]!,
              ordinal: msgItem.minOrdinal,
              screenY: stageOffset + msgBox.top - scroller.scrollTop,
            };
            scheduleAnchorLockClear();
          }
          markSettled(true);
          return;
        }
        // Card not present in current layout once loaded -> clear goal so it never blocks (A11).
        pendingScrollGoalRef.current = null;
        markSettled(true);
        return;
      }
      return;
    }

    const lock = anchorLockRef.current;
    if (lock && displayItems.length > 0 && layout.messages.length > 0) {
      let idx = lock.msgId ? displayItems.findIndex((it) => it.id === lock.msgId) : -1;
      if (idx < 0) {
        idx = displayItems.findIndex((it) => it.eventIds.includes(lock.eventId));
      }
      if (idx < 0) {
        idx = findNearestByOrdinal(lock.ordinal);
      }
      const box = layout.messages[idx];
      if (box) {
        const maxScroll = Math.max(0, scroller.scrollHeight - scroller.clientHeight);
        const desired = Math.max(0, Math.min(maxScroll, stageOffset + box.top - lock.screenY));
        if (Math.abs(scroller.scrollTop - desired) > 0.25) {
          scroller.scrollTop = desired;
          lastAppliedScrollTopRef.current = scroller.scrollTop;
          setViewportMetrics((prev) =>
            Math.abs(prev.scrollTop - scroller.scrollTop) > 1 ||
            Math.abs(prev.stageOffset - stageOffset) > 1
              ? {
                  scrollTop: scroller.scrollTop,
                  height: scroller.clientHeight > 0 ? scroller.clientHeight : prev.height,
                  stageOffset,
                }
              : prev,
          );
        }
      }
    }

    if (!eventsLoading) {
      markSettled();
    }
  }, [
    activeSessionId,
    displayItems,
    eventsLoading,
    getStageOffsetTop,
    layout,
    scheduleAnchorLockClear,
    scrollGoalTick,
  ]);

  // Height update callbacks: snapshot anchor BEFORE triggering layout recomputation (§14.4, §14.7).
  const handleMessageHeightChange = useCallback(
    (id: string, height: number) => {
      if (!pendingScrollGoalRef.current && !anchorLockRef.current) {
        lockAnchorNow();
      } else if (anchorLockRef.current) {
        scheduleAnchorLockClear();
      }
      setMeasuredHeights((prev) => {
        const key = `m:${id}`;
        const existing = prev.get(key);
        if (existing !== undefined && Math.abs(existing - height) <= 0.5) {
          return prev;
        }
        const next = new Map(prev);
        next.set(key, height);
        return next;
      });
    },
    [lockAnchorNow, scheduleAnchorLockClear],
  );

  const handleCardHeightChange = useCallback(
    (memoryId: string, height: number) => {
      if (!pendingScrollGoalRef.current && !anchorLockRef.current) {
        lockAnchorNow();
      } else if (anchorLockRef.current) {
        scheduleAnchorLockClear();
      }
      setMeasuredHeights((prev) => {
        const key = `c:${memoryId}`;
        const existing = prev.get(key);
        if (existing !== undefined && Math.abs(existing - height) <= 0.5) {
          return prev;
        }
        const next = new Map(prev);
        next.set(key, height);
        return next;
      });
    },
    [lockAnchorNow, scheduleAnchorLockClear],
  );

  const handleDetailScroll = useCallback(() => {
    const scroller = scrollerRef.current;
    if (!scroller) return;

    const currentTop = scroller.scrollTop;
    const isProgrammatic =
      lastAppliedScrollTopRef.current !== null &&
      Math.abs(currentTop - lastAppliedScrollTopRef.current) <= 1.5;

    if (!isProgrammatic) {
      anchorLockRef.current = null;
      pendingScrollGoalRef.current = null;
      lastAppliedScrollTopRef.current = null;
      if (hasPendingGoalRef.current) {
        hasPendingGoalRef.current = false;
        setHasPendingGoal(false);
        setPositionSettleTick((n) => n + 1);
      }
      if (settledLayoutRef.current !== layoutRef.current) {
        settledLayoutRef.current = layoutRef.current;
        setSettledLayout(layoutRef.current);
        setPositionSettleTick((n) => n + 1);
      }
    }

    setViewportMetrics({
      scrollTop: currentTop,
      height: scroller.clientHeight > 0 ? scroller.clientHeight : 900,
      stageOffset: getStageOffsetTop(),
    });

    if (!isProgrammatic && !eventsLoading) {
      if (hasBefore && !loadingBefore && currentTop < 260) {
        onReachTop();
      } else if (
        hasAfter &&
        !loadingAfter &&
        scroller.scrollHeight - currentTop - scroller.clientHeight < 260
      ) {
        onReachBottom();
      }
    }
  }, [
    eventsLoading,
    getStageOffsetTop,
    hasAfter,
    hasBefore,
    loadingAfter,
    loadingBefore,
    onReachBottom,
    onReachTop,
  ]);

  // Compute virtualized visible window strictly capping DOM messages < 200 (§14.3).
  const { visibleMessages, visibleCards } = useMemo(() => {
    const viewTop = Math.max(0, viewportMetrics.scrollTop - viewportMetrics.stageOffset);
    const viewHeight = viewportMetrics.height > 0 ? viewportMetrics.height : 900;
    const minY = viewTop - VIRTUAL_OVERSCAN_PX;
    const maxY = viewTop + viewHeight + VIRTUAL_OVERSCAN_PX;

    const msgIndexSet = new Set<number>();
    for (const box of layout.messages) {
      if (box.bottom >= minY && box.top <= maxY) {
        msgIndexSet.add(box.index);
      }
    }

    if (activePendingMemoryId) {
      const activeAnchor = anchorByMemoryId.get(activePendingMemoryId);
      if (activeAnchor && activeAnchor.messageIndex >= 0) {
        msgIndexSet.add(activeAnchor.messageIndex);
      }
    }
    if (focusedEventId) {
      const focusIdx = displayItems.findIndex((it) => it.eventIds.includes(focusedEventId));
      if (focusIdx >= 0) msgIndexSet.add(focusIdx);
    }

    if (msgIndexSet.size === 0 && layout.messages.length > 0) {
      const start = Math.max(0, layout.messages.length - 40);
      for (let i = start; i < layout.messages.length; i++) {
        msgIndexSet.add(i);
      }
    }

    let indices = Array.from(msgIndexSet).sort((a, b) => a - b);
    if (indices.length > MAX_RENDERED_MESSAGES) {
      const centerY = viewTop + viewHeight / 2;
      indices = indices
        .sort(
          (a, b) =>
            Math.abs((layout.messages[a]?.top ?? 0) - centerY) -
            Math.abs((layout.messages[b]?.top ?? 0) - centerY),
        )
        .slice(0, MAX_RENDERED_MESSAGES)
        .sort((a, b) => a - b);
    }
    const finalMsgSet = new Set(indices);

    const visMsgs = indices.map((i) => layout.messages[i]!);
    const visCards = layout.cards.filter(
      (c) =>
        (c.bottom >= minY && c.top <= maxY) ||
        finalMsgSet.has(c.messageIndex) ||
        (activePendingMemoryId !== null && c.id === activePendingMemoryId),
    );

    return { visibleMessages: visMsgs, visibleCards: visCards };
  }, [
    activePendingMemoryId,
    anchorByMemoryId,
    displayItems,
    focusedEventId,
    layout.cards,
    layout.messages,
    viewportMetrics.height,
    viewportMetrics.scrollTop,
    viewportMetrics.stageOffset,
  ]);

  return {
    layoutMode,
    layout,
    layoutRef,
    visibleMessages,
    visibleCards,
    positioningSettled: !eventsLoading && !hasPendingGoal && settledLayout === layout,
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
  };
}
