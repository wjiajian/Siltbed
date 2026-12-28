import type {
  SessionEventItemView,
  SessionMemoryEvidenceView,
  SessionMemoryItemView,
} from "../bindings";

export const MIN_CARD_GAP = 12;
export const DEFAULT_MESSAGE_GAP = 8;
export const DEFAULT_SINGLE_COL_CARD_OFFSET = 8;
export const TWO_COLUMN_MIN_CONTENT_WIDTH = 900;

export type ConversationLayoutMode = "two-column" | "single-column";

/**
 * Program-inserted messages merged into a single collapsible row by default (§14.3).
 */
export function isProgramInsertedEvent(
  ev: Pick<SessionEventItemView, "author_kind" | "role">,
): boolean {
  return ev.author_kind === "harness" || ev.author_kind === "compaction" || ev.role === "system";
}

export type TranscriptDisplayItem =
  | {
      kind: "message";
      id: string;
      event: SessionEventItemView;
      eventIds: readonly string[];
      minOrdinal: number;
      maxOrdinal: number;
      minEventId: string;
      maxEventId: string;
    }
  | {
      kind: "harness_group";
      id: string;
      events: readonly SessionEventItemView[];
      eventIds: readonly string[];
      minOrdinal: number;
      maxOrdinal: number;
      minEventId: string;
      maxEventId: string;
      expanded: boolean;
    };

function compareEventPos(ordA: number, idA: string, ordB: number, idB: string): number {
  if (ordA !== ordB) return ordA - ordB;
  return idA.localeCompare(idB);
}

/**
 * Merges consecutive program-inserted (`harness`, `compaction`, `system`) events into collapsible
 * rows while keeping all other events in exact conversation order (§14.3).
 */
export function buildTranscriptDisplayItems(
  events: readonly SessionEventItemView[],
  expandedGroupIds: ReadonlySet<string>,
  forceExpandEventIds?: ReadonlySet<string>,
): TranscriptDisplayItem[] {
  const out: TranscriptDisplayItem[] = [];
  let i = 0;

  while (i < events.length) {
    const ev = events[i]!;
    if (!isProgramInsertedEvent(ev)) {
      out.push({
        kind: "message",
        id: ev.event_id,
        event: ev,
        eventIds: [ev.event_id],
        minOrdinal: ev.ordinal,
        maxOrdinal: ev.ordinal,
        minEventId: ev.event_id,
        maxEventId: ev.event_id,
      });
      i += 1;
      continue;
    }

    const run: SessionEventItemView[] = [ev];
    let j = i + 1;
    while (j < events.length && isProgramInsertedEvent(events[j]!)) {
      run.push(events[j]!);
      j += 1;
    }

    const groupId = `harness:${run[0]!.event_id}`;
    const eventIds = run.map((r) => r.event_id);
    const minOrdinal = run[0]!.ordinal;
    const maxOrdinal = run[run.length - 1]!.ordinal;
    const minEventId = run[0]!.event_id;
    const maxEventId = run[run.length - 1]!.event_id;
    const forced =
      forceExpandEventIds !== undefined && eventIds.some((id) => forceExpandEventIds.has(id));

    out.push({
      kind: "harness_group",
      id: groupId,
      events: run,
      eventIds,
      minOrdinal,
      maxOrdinal,
      minEventId,
      maxEventId,
      expanded: forced || expandedGroupIds.has(groupId),
    });
    i = j;
  }

  return out;
}

export type CardEvidenceLinkStatus =
  | "matched_in_session"
  | "matched_other_session"
  | "unmatched"
  | "ambiguous"
  | "pending"
  | "stale"
  | "purged"
  | "no_evidence";

export interface ClassifiedCardEvidence {
  status: CardEvidenceLinkStatus;
  /** Non-null ONLY when `status === "matched_in_session"`. */
  matchedEvidence: SessionMemoryEvidenceView | null;
  primaryEvidence: SessionMemoryEvidenceView | null;
}

/**
 * Classifies a session memory's evidence strictly according to §14.4:
 * ONLY `source_state === "matched" && in_session && event_id !== null` produces
 * `matched_in_session` (which alone may draw a connector line and frame a message).
 * When multiple matched-in-session evidences exist, selects the earliest ordinal.
 */
export function classifySessionMemoryEvidence(
  item: SessionMemoryItemView,
): ClassifiedCardEvidence {
  const matchedInSession = item.evidence
    .filter(
      (e) =>
        e.evidence.source_state === "matched" && e.in_session && e.evidence.event_id !== null,
    )
    .sort((a, b) => {
      const ordA = a.ordinal ?? Number.MAX_SAFE_INTEGER;
      const ordB = b.ordinal ?? Number.MAX_SAFE_INTEGER;
      if (ordA !== ordB) return ordA - ordB;
      return a.evidence.ord - b.evidence.ord;
    });

  if (matchedInSession.length > 0) {
    const best = matchedInSession[0]!;
    return {
      status: "matched_in_session",
      matchedEvidence: best,
      primaryEvidence: best,
    };
  }

  if (item.evidence.length === 0) {
    return {
      status: "no_evidence",
      matchedEvidence: null,
      primaryEvidence: null,
    };
  }

  const primary = item.evidence[0]!;
  if (primary.evidence.source_state === "matched") {
    return {
      status: "matched_other_session",
      matchedEvidence: null,
      primaryEvidence: primary,
    };
  }

  return {
    status: primary.evidence.source_state,
    matchedEvidence: null,
    primaryEvidence: primary,
  };
}

export interface ResolvedCardAnchor {
  memory: SessionMemoryItemView;
  /** Index into `displayItems` (or `-1` only when session has zero messages and nothing left to load). */
  messageIndex: number;
  /** Strictly true ONLY when matched-in-session AND directly targeting a visible message. */
  tied: boolean;
  evidenceStatus: CardEvidenceLinkStatus;
  matchedEventId: string | null;
  matchedQuote: string | null;
  matchedSpan: SessionMemoryEvidenceView["evidence"]["span"];
  primaryEvidence: SessionMemoryEvidenceView | null;
  /** True when the card's target message was hidden by `only_human` and fell back to preceding visible msg. */
  fallbackFromHidden: boolean;
  orderKey: number;
}

export interface ResolvedAnchorsResult {
  anchored: ResolvedCardAnchor[];
  /** Cards whose target message has not yet been loaded into the current scroll window (§14.4). */
  waiting: SessionMemoryItemView[];
}

export interface AnchorResolutionOptions {
  hasBefore: boolean;
  hasAfter: boolean;
  onlyHuman: boolean;
}

/**
 * Resolves each session memory card to its target display row index (§6.4, §14.4):
 * - Matched-in-session evidence -> that message (`tied: true`).
 * - Otherwise -> `placement` message (`tied: false`).
 * - Neither -> start of conversation (index 0 once `!hasBefore`; waiting while `hasBefore`).
 * - Target outside loaded window -> waiting until that page is loaded.
 * - Target hidden under `only_human` -> nearest preceding visible message (`tied: false`,
 *   never framing a different message as the quote source).
 */
export function resolveSessionMemoryAnchors(
  displayItems: readonly TranscriptDisplayItem[],
  memories: readonly SessionMemoryItemView[],
  opts: AnchorResolutionOptions,
): ResolvedAnchorsResult {
  const anchored: ResolvedCardAnchor[] = [];
  const waiting: SessionMemoryItemView[] = [];

  const eventIdToIndex = new Map<string, number>();
  for (let i = 0; i < displayItems.length; i++) {
    for (const eid of displayItems[i]!.eventIds) {
      eventIdToIndex.set(eid, i);
    }
  }

  const firstPos =
    displayItems.length > 0
      ? { ordinal: displayItems[0]!.minOrdinal, eventId: displayItems[0]!.minEventId }
      : null;
  const lastPos =
    displayItems.length > 0
      ? {
          ordinal: displayItems[displayItems.length - 1]!.maxOrdinal,
          eventId: displayItems[displayItems.length - 1]!.maxEventId,
        }
      : null;

  for (const mem of memories) {
    const classified = classifySessionMemoryEvidence(mem);
    const isMatchedInSession =
      classified.status === "matched_in_session" && classified.matchedEvidence !== null;

    const rawEventId = isMatchedInSession
      ? classified.matchedEvidence!.evidence.event_id
      : (mem.placement?.event_id ?? null);
    const rawOrdinal = isMatchedInSession
      ? classified.matchedEvidence!.ordinal
      : (mem.placement?.ordinal ?? null);

    // Case 0: Empty display list.
    if (displayItems.length === 0) {
      if (opts.hasBefore || opts.hasAfter) {
        waiting.push(mem);
      } else {
        anchored.push({
          memory: mem,
          messageIndex: -1,
          tied: false,
          evidenceStatus: classified.status,
          matchedEventId: null,
          matchedQuote: null,
          matchedSpan: null,
          primaryEvidence: classified.primaryEvidence,
          fallbackFromHidden: opts.onlyHuman && rawEventId !== null,
          orderKey: mem.memory.recorded_at,
        });
      }
      continue;
    }

    // Case 1: Neither matched-in-session evidence nor placement -> place at start of session.
    if (rawEventId === null) {
      if (opts.hasBefore) {
        waiting.push(mem);
      } else {
        anchored.push({
          memory: mem,
          messageIndex: 0,
          tied: false,
          evidenceStatus: classified.status,
          matchedEventId: null,
          matchedQuote: null,
          matchedSpan: null,
          primaryEvidence: classified.primaryEvidence,
          fallbackFromHidden: false,
          orderKey: mem.memory.recorded_at,
        });
      }
      continue;
    }

    // Case 2: Direct match against a currently loaded display item.
    const directIdx = eventIdToIndex.get(rawEventId);
    if (directIdx !== undefined) {
      const targetItem = displayItems[directIdx]!;
      // Only a real visible message (not a collapsed harness summary) can show a highlighted frame;
      // if matched event is in a harness_group, keep tied true so expanding highlights it.
      const directTied =
        isMatchedInSession && (targetItem.kind === "message" || targetItem.expanded);
      anchored.push({
        memory: mem,
        messageIndex: directIdx,
        tied: directTied,
        evidenceStatus: classified.status,
        matchedEventId: directTied ? rawEventId : null,
        matchedQuote: directTied ? classified.matchedEvidence!.evidence.quote : null,
        matchedSpan: directTied ? classified.matchedEvidence!.evidence.span : null,
        primaryEvidence: classified.primaryEvidence,
        fallbackFromHidden: false,
        orderKey: mem.memory.recorded_at,
      });
      continue;
    }

    // Case 3: Not directly in `displayItems` — check if outside loaded window vs hidden by only_human.
    // B5: Compare window bounds & preceding message by `(ordinal, event_id)` tuple; when
    // `!opts.onlyHuman`, any unloaded target while more pages exist (`hasBefore || hasAfter`)
    // waits instead of falsely falling back as hidden!
    if (rawOrdinal !== null && firstPos !== null && lastPos !== null) {
      if (compareEventPos(rawOrdinal, rawEventId, firstPos.ordinal, firstPos.eventId) < 0 && opts.hasBefore) {
        waiting.push(mem);
        continue;
      }
      if (compareEventPos(rawOrdinal, rawEventId, lastPos.ordinal, lastPos.eventId) > 0 && opts.hasAfter) {
        waiting.push(mem);
        continue;
      }
      if (!opts.onlyHuman && (opts.hasBefore || opts.hasAfter)) {
        waiting.push(mem);
        continue;
      }

      // Hidden under `only_human` (or all pages loaded and event missing): fall back to nearest
      // preceding visible message by `(ordinal, event_id)` (or index 0 if none precedes it).
      // NEVER draw a connector line or frame another message.
      let precedingIdx = -1;
      for (let i = displayItems.length - 1; i >= 0; i--) {
        const dItem = displayItems[i]!;
        if (compareEventPos(dItem.minOrdinal, dItem.minEventId, rawOrdinal, rawEventId) <= 0) {
          precedingIdx = i;
          break;
        }
      }
      const fallbackIdx = precedingIdx >= 0 ? precedingIdx : 0;
      anchored.push({
        memory: mem,
        messageIndex: fallbackIdx,
        tied: false,
        evidenceStatus: classified.status,
        matchedEventId: null,
        matchedQuote: null,
        matchedSpan: null,
        primaryEvidence: classified.primaryEvidence,
        fallbackFromHidden: opts.onlyHuman,
        orderKey: mem.memory.recorded_at,
      });
      continue;
    }

    // Defensive fallback when ordinal is missing: wait if unloaded pages exist, else index 0.
    if (opts.hasBefore || (!opts.onlyHuman && opts.hasAfter)) {
      waiting.push(mem);
    } else {
      anchored.push({
        memory: mem,
        messageIndex: 0,
        tied: false,
        evidenceStatus: classified.status,
        matchedEventId: null,
        matchedQuote: null,
        matchedSpan: null,
        primaryEvidence: classified.primaryEvidence,
        fallbackFromHidden: opts.onlyHuman,
        orderKey: mem.memory.recorded_at,
      });
    }
  }

  return { anchored, waiting };
}

export interface LayoutMessageInput {
  id: string;
  height: number;
}

export interface LayoutCardInput {
  id: string;
  /** Target message index in `[0, messages.length)` (or `-1` if `messages.length === 0`). */
  messageIndex: number;
  height: number;
  /** Sort key within the same message (typically submission `recorded_at`, ascending). */
  orderKey: number;
  tied: boolean;
}

export interface ConversationLayoutInput {
  messages: readonly LayoutMessageInput[];
  cards: readonly LayoutCardInput[];
  mode: ConversationLayoutMode;
  messageGap?: number;
  cardGap?: number;
  singleColumnCardOffset?: number;
}

export interface LayoutMessageBox {
  id: string;
  index: number;
  top: number;
  height: number;
  bottom: number;
  hasTiedCard: boolean;
}

export interface LayoutCardBox {
  id: string;
  messageIndex: number;
  top: number;
  height: number;
  bottom: number;
  tied: boolean;
  /** Stage Y where connector leaves message's right edge (two-column + tied only). */
  connectorFromY: number | null;
  /** Stage Y where connector meets card's left edge (two-column + tied only). */
  connectorToY: number | null;
}

export interface ConversationLayoutResult {
  mode: ConversationLayoutMode;
  messages: LayoutMessageBox[];
  cards: LayoutCardBox[];
  totalHeight: number;
}

function sanitizeHeight(h: number): number {
  if (!Number.isFinite(h) || h < 1) {
    return 1;
  }
  return h;
}

function compareCardsInBucket(a: LayoutCardInput, b: LayoutCardInput): number {
  if (a.orderKey !== b.orderKey) {
    return a.orderKey - b.orderKey;
  }
  return a.id.localeCompare(b.id);
}

/**
 * Pure, DOM-free conversation & memory-card layout engine (§6.4, §14.4, §14.7).
 *
 * Guarantees in BOTH modes:
 * - Zero overlap between any two messages; strict conversation order.
 * - Zero overlap between any two cards; separation strictly >= 12px (`MIN_CARD_GAP`).
 * - Card vertical order matches `(messageIndex asc, orderKey asc, id asc)`.
 * - Zero lost cards: every card with valid `messageIndex` appears exactly once.
 * - Two-column mode:
 *   - First card of message `i` aligns its top edge to `message[i].top`.
 *   - Tall cards extend naturally alongside subsequent cardless messages.
 *   - Whenever a later message also has cards that would collide with an earlier tall card, that
 *     later message is pushed down just enough to keep `>= cardGap` clearance while preserving top
 *     alignment with its own first card.
 *   - Connector coordinates are emitted ONLY for `tied === true` cards.
 * - Single-column mode:
 *   - Each message's cards stack directly beneath that message in order; zero connectors.
 */
export function computeConversationLayout(
  input: ConversationLayoutInput,
): ConversationLayoutResult {
  const messageGap = Math.max(0, input.messageGap ?? DEFAULT_MESSAGE_GAP);
  const cardGap = Math.max(MIN_CARD_GAP, input.cardGap ?? MIN_CARD_GAP);
  const singleColOffset = Math.max(0, input.singleColumnCardOffset ?? DEFAULT_SINGLE_COL_CARD_OFFSET);

  const msgCount = input.messages.length;

  // Special case: empty conversation (0 messages) that still has unanchored cards.
  if (msgCount === 0) {
    const sorted = [...input.cards].sort(compareCardsInBucket);
    const cardBoxes: LayoutCardBox[] = [];
    let y = 0;
    for (const c of sorted) {
      const h = sanitizeHeight(c.height);
      cardBoxes.push({
        id: c.id,
        messageIndex: -1,
        top: y,
        height: h,
        bottom: y + h,
        tied: false,
        connectorFromY: null,
        connectorToY: null,
      });
      y += h + cardGap;
    }
    return {
      mode: input.mode,
      messages: [],
      cards: cardBoxes,
      totalHeight: cardBoxes.length > 0 ? y - cardGap : 0,
    };
  }

  // Group cards by clamped message index and sort each bucket by submission time then ID.
  const buckets: LayoutCardInput[][] = Array.from({ length: msgCount }, () => []);
  for (const c of input.cards) {
    const clampedIdx = Math.max(0, Math.min(msgCount - 1, Math.trunc(c.messageIndex)));
    buckets[clampedIdx]!.push({ ...c, messageIndex: clampedIdx });
  }
  for (const bucket of buckets) {
    if (bucket.length > 1) {
      bucket.sort(compareCardsInBucket);
    }
  }

  const messageBoxes: LayoutMessageBox[] = [];
  const cardBoxes: LayoutCardBox[] = [];

  if (input.mode === "two-column") {
    let msgCursor = 0;
    let cardCursor = 0;

    for (let i = 0; i < msgCount; i++) {
      const m = input.messages[i]!;
      const msgHeight = sanitizeHeight(m.height);
      const bucket = buckets[i]!;
      const hasTied = bucket.some((c) => c.tied);

      if (bucket.length === 0) {
        const top = msgCursor;
        const bottom = top + msgHeight;
        messageBoxes.push({
          id: m.id,
          index: i,
          top,
          height: msgHeight,
          bottom,
          hasTiedCard: false,
        });
        msgCursor = bottom + messageGap;
        continue;
      }

      // Push message down only when needed so its first card clears prior cards by >= cardGap.
      const top = Math.max(msgCursor, cardCursor);
      const msgBottom = top + msgHeight;
      messageBoxes.push({
        id: m.id,
        index: i,
        top,
        height: msgHeight,
        bottom: msgBottom,
        hasTiedCard: hasTied,
      });
      msgCursor = msgBottom + messageGap;

      const msgAnchorY = top + Math.min(24, msgHeight / 2);
      let y = top;
      for (const c of bucket) {
        const cardHeight = sanitizeHeight(c.height);
        const cardBottom = y + cardHeight;
        cardBoxes.push({
          id: c.id,
          messageIndex: i,
          top: y,
          height: cardHeight,
          bottom: cardBottom,
          tied: c.tied,
          connectorFromY: c.tied ? msgAnchorY : null,
          connectorToY: c.tied ? y + Math.min(24, cardHeight / 2) : null,
        });
        y = cardBottom + cardGap;
      }
      cardCursor = y;
    }

    const lastMsgBottom = messageBoxes.length > 0 ? messageBoxes[messageBoxes.length - 1]!.bottom : 0;
    const lastCardBottom = cardBoxes.length > 0 ? cardBoxes[cardBoxes.length - 1]!.bottom : 0;
    return {
      mode: "two-column",
      messages: messageBoxes,
      cards: cardBoxes,
      totalHeight: Math.max(lastMsgBottom, lastCardBottom),
    };
  }

  // Single-column mode: cards render directly beneath their message, in order, with zero connectors.
  let cursor = 0;
  let lastCardBottom = -Infinity;

  for (let i = 0; i < msgCount; i++) {
    const m = input.messages[i]!;
    const msgHeight = sanitizeHeight(m.height);
    const bucket = buckets[i]!;
    const hasTied = bucket.some((c) => c.tied);

    const msgTop = cursor;
    const msgBottom = msgTop + msgHeight;
    messageBoxes.push({
      id: m.id,
      index: i,
      top: msgTop,
      height: msgHeight,
      bottom: msgBottom,
      hasTiedCard: hasTied,
    });

    if (bucket.length === 0) {
      cursor = msgBottom + messageGap;
      continue;
    }

    // Ensure at least `cardGap` clearance from any earlier card even when an intervening message is tiny.
    let y = Math.max(msgBottom + singleColOffset, lastCardBottom + cardGap);
    for (const c of bucket) {
      const cardHeight = sanitizeHeight(c.height);
      const cardBottom = y + cardHeight;
      cardBoxes.push({
        id: c.id,
        messageIndex: i,
        top: y,
        height: cardHeight,
        bottom: cardBottom,
        tied: c.tied,
        connectorFromY: null,
        connectorToY: null,
      });
      lastCardBottom = cardBottom;
      y = cardBottom + cardGap;
    }
    cursor = Math.max(lastCardBottom + messageGap, lastCardBottom + cardGap);
  }

  const finalMsgBottom = messageBoxes[messageBoxes.length - 1]!.bottom;
  const finalCardBottom = cardBoxes.length > 0 ? cardBoxes[cardBoxes.length - 1]!.bottom : 0;

  return {
    mode: "single-column",
    messages: messageBoxes,
    cards: cardBoxes,
    totalHeight: Math.max(finalMsgBottom, finalCardBottom),
  };
}
