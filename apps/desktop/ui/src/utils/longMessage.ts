import type { DesktopTransport } from "../api/types";
import type { EventTextView, QuotedSpanView, SessionEventItemView } from "../bindings";
import { splitQuoteHighlight } from "./highlight";

export interface TextSlice {
  textFrom: number;
  text: string;
  /** Raw character offset of the next unread slice (or null once EOF is reached). */
  nextTextFrom: number | null;
  hiddenChars: boolean;
}

export interface LongMessageChunks {
  slices: TextSlice[];
  totalChars: number;
}

export function initLongMessageChunks(
  ev: Pick<
    SessionEventItemView | EventTextView,
    "text" | "text_from" | "total_chars" | "next_text_from" | "hidden_chars"
  >,
): LongMessageChunks {
  return {
    slices: [
      {
        textFrom: ev.text_from,
        text: ev.text,
        nextTextFrom: ev.next_text_from,
        hiddenChars: ev.hidden_chars,
      },
    ],
    totalChars: ev.total_chars,
  };
}

export function sliceFromEventText(ev: EventTextView): TextSlice {
  return {
    textFrom: ev.text_from,
    text: ev.text,
    nextTextFrom: ev.next_text_from,
    hiddenChars: ev.hidden_chars,
  };
}

/**
 * Returns the raw end offset (`nextTextFrom`) of the contiguous chain of loaded slices starting
 * at `startIndex` (or `null` if that chain already reaches EOF). Used by gap-fill so periodic
 * text with stripped hidden chars walks cleanly past the whole contiguous run without overlap.
 */
export function getContiguousRunEnd(
  state: LongMessageChunks,
  startIndex: number,
): number | null {
  let cur = state.slices[startIndex];
  if (!cur) return null;
  for (let i = startIndex + 1; i < state.slices.length; i++) {
    const next = state.slices[i]!;
    if (cur.nextTextFrom === null) return null;
    if (next.textFrom > cur.nextTextFrom) {
      break;
    }
    cur = next;
  }
  return cur.nextTextFrom;
}

/**
 * Raw-character gap between two adjacent displayed slices (0 when contiguous or overlapping).
 * Strictly uses `nextTextFrom` returned by the backend — NEVER derived from `slice.text.length`.
 */
export function getSliceGap(prev: TextSlice, next: TextSlice): number {
  if (prev.nextTextFrom === null) {
    return 0;
  }
  return Math.max(0, next.textFrom - prev.nextTextFrom);
}

/**
 * Returns the remaining raw characters after the last loaded slice, or null when fully loaded.
 */
export function getTrailingRemaining(
  state: LongMessageChunks,
): { nextTextFrom: number; remainingChars: number } | null {
  const last = state.slices[state.slices.length - 1];
  if (!last || last.nextTextFrom === null) {
    return null;
  }
  return {
    nextTextFrom: last.nextTextFrom,
    remainingChars: Math.max(0, state.totalChars - last.nextTextFrom),
  };
}

function suffixEqualsPrefix(
  prevChars: readonly string[],
  nextChars: readonly string[],
  k: number,
): boolean {
  const offset = prevChars.length - k;
  for (let i = 0; i < k; i++) {
    if (prevChars[offset + i] !== nextChars[i]) {
      return false;
    }
  }
  return true;
}

/**
 * Trims the overlapping tail from `prev` when `prev.textFrom < next.textFrom < prev.nextTextFrom`
 * and sets `prev.nextTextFrom = next.textFrom` so `next` stays 100% intact (preserving any
 * boundary-crossing quote in `next`) with ZERO duplicated characters.
 *
 * Raw character offsets come strictly from backend `textFrom`/`nextTextFrom`, never from displayed
 * text lengths. When `prev.hiddenChars` is false, zero characters were stripped in `prev` so the
 * sanitized overlap equals `rawOverlap` exactly. When `prev.hiddenChars` is true, the stripped
 * count inside `prev` is bounded above by `maxHiddenInPrev = rawPrevLen - prevChars.length`, so
 * the true sanitized overlap `k` lies strictly in `[rawOverlap - maxHiddenInPrev, rawOverlap]`
 * and matches `prev`'s suffix against `next`'s prefix.
 */
function trimOverlapFromPrev(prev: TextSlice, next: TextSlice): TextSlice {
  if (prev.nextTextFrom === null || next.textFrom >= prev.nextTextFrom) {
    return prev;
  }
  const rawOverlap = prev.nextTextFrom - next.textFrom;
  const prevChars = Array.from(prev.text);
  const nextChars = Array.from(next.text);

  if (rawOverlap <= 0) {
    return { ...prev, nextTextFrom: next.textFrom };
  }

  let trimChars: number | null = null;
  if (!prev.hiddenChars) {
    const exact = Math.min(rawOverlap, prevChars.length);
    if (exact <= nextChars.length && suffixEqualsPrefix(prevChars, nextChars, exact)) {
      trimChars = exact;
    }
  }

  if (trimChars === null) {
    const rawPrevLen = prev.nextTextFrom - prev.textFrom;
    const maxHiddenInPrev = Math.max(0, rawPrevLen - prevChars.length);
    const minPossible = Math.max(0, rawOverlap - maxHiddenInPrev);
    const maxPossible = Math.min(rawOverlap, prevChars.length, nextChars.length);

    for (let k = maxPossible; k >= minPossible; k--) {
      if (suffixEqualsPrefix(prevChars, nextChars, k)) {
        trimChars = k;
        break;
      }
    }
    if (trimChars === null) {
      for (let k = minPossible - 1; k >= 0; k--) {
        if (suffixEqualsPrefix(prevChars, nextChars, k)) {
          trimChars = k;
          break;
        }
      }
    }
  }

  const cut = trimChars ?? 0;
  const trimmedText =
    cut > 0 ? prevChars.slice(0, Math.max(0, prevChars.length - cut)).join("") : prev.text;

  return {
    ...prev,
    text: trimmedText,
    nextTextFrom: next.textFrom,
  };
}

/**
 * Normalizes an array of slices sorted by `textFrom` so that NO two adjacent slices ever overlap:
 * - Same `textFrom`: keeps the slice that extends further (or the later-supplied slice on tie).
 * - Fully subsumed slice (`prev` reaches EOF or `sl.nextTextFrom <= prev.nextTextFrom`): dropped.
 * - Partial overlap (`prev.textFrom < sl.textFrom < prev.nextTextFrom`): trims overlap from the
 *   end of `prev` and sets `prev.nextTextFrom = sl.textFrom`, keeping `sl` intact.
 */
function normalizeSlices(rawSlices: readonly TextSlice[]): TextSlice[] {
  // Collapse exact duplicate `textFrom` entries, preferring whichever reaches further.
  const byStart = new Map<number, TextSlice>();
  for (const sl of rawSlices) {
    const existing = byStart.get(sl.textFrom);
    if (!existing) {
      byStart.set(sl.textFrom, sl);
    } else if (
      sl.nextTextFrom === null ||
      (existing.nextTextFrom !== null && sl.nextTextFrom >= existing.nextTextFrom)
    ) {
      byStart.set(sl.textFrom, sl);
    }
  }

  const sorted = Array.from(byStart.values()).sort((a, b) => a.textFrom - b.textFrom);
  const cleaned: TextSlice[] = [];

  for (const sl of sorted) {
    const prev = cleaned[cleaned.length - 1];
    if (!prev) {
      cleaned.push(sl);
      continue;
    }
    if (prev.nextTextFrom === null) {
      // Previous slice already covers to EOF -> later slice is fully redundant.
      continue;
    }
    if (sl.textFrom < prev.nextTextFrom) {
      // If `prev` already covers all of `sl`, drop `sl`.
      if (sl.nextTextFrom !== null && sl.nextTextFrom <= prev.nextTextFrom) {
        continue;
      }
      // Partial overlap: trim overlap from tail of `prev`, preserving `sl` (and any quote in `sl`).
      const trimmedPrev = trimOverlapFromPrev(prev, sl);
      if (trimmedPrev.text.length === 0 && trimmedPrev.textFrom === trimmedPrev.nextTextFrom) {
        cleaned.pop();
      } else {
        cleaned[cleaned.length - 1] = trimmedPrev;
      }
      cleaned.push(sl);
      continue;
    }
    cleaned.push(sl);
  }

  return cleaned;
}

/**
 * Inserts a newly fetched slice (sequential continuation OR jump-to-quote slice) into
 * `LongMessageChunks` without duplicating or dropping any characters (A8).
 */
export function mergeTextSlice(
  state: LongMessageChunks,
  incoming: TextSlice,
  totalChars: number = state.totalChars,
): LongMessageChunks {
  const nextTotal = Math.max(state.totalChars, totalChars);
  const existing = state.slices.filter((s) => s.textFrom !== incoming.textFrom);
  const cleaned = normalizeSlices([...existing, incoming]);

  return {
    slices: cleaned,
    totalChars: nextTotal,
  };
}

/**
 * Replaces a gap between `slices[gapIndex]` and `slices[gapIndex + 1]` after filling slices from
 * `slices[gapIndex].nextTextFrom` forward up to or through `slices[gapIndex + 1]`, trimming any
 * boundary overlap cleanly so no characters are duplicated or lost (A8).
 */
export function stitchGapFill(
  state: LongMessageChunks,
  gapIndex: number,
  filledSlices: readonly TextSlice[],
  totalChars: number = state.totalChars,
): LongMessageChunks {
  if (filledSlices.length === 0 || gapIndex < 0 || gapIndex >= state.slices.length - 1) {
    return state;
  }
  const before = state.slices.slice(0, gapIndex + 1);
  const lastFilled = filledSlices[filledSlices.length - 1]!;
  // Keep all trailing slices that extend past `lastFilled` (normalizeSlices trims any overlap!).
  const after = state.slices.slice(gapIndex + 1).filter((s) => {
    if (lastFilled.nextTextFrom === null) {
      return false;
    }
    if (s.nextTextFrom === null) {
      return true;
    }
    return s.nextTextFrom > lastFilled.nextTextFrom;
  });

  return {
    slices: normalizeSlices([...before, ...filledSlices, ...after]),
    totalChars: Math.max(state.totalChars, totalChars),
  };
}

export function concatenateSlices(state: LongMessageChunks): string {
  return state.slices.map((s) => s.text).join("");
}

export function hasQuoteInChunks(state: LongMessageChunks, quote: string): boolean {
  if (!quote) return false;
  return state.slices.some((s) => splitQuoteHighlight(s.text, quote).some((seg) => seg.highlighted));
}

const MAX_QUOTE_SEEK_STEPS = 32;

export type QuoteSliceFetchResult =
  | { status: "found"; slice: TextSlice; totalChars: number }
  | { status: "not_found" }
  | { status: "event_gone" };

export type GapFillFetchResult =
  | { status: "ok"; slices: TextSlice[]; totalChars: number }
  | { status: "event_gone" };

/**
 * Fetches the slice containing a matched quote that falls beyond (or straddles) the initial
 * 4000-char chunk (§6.4, §14.3, A8, Round 4 Blocker #5). Clearly separates confirmed
 * `event_not_found` (`event_gone`) from `not_found` (quote absent in loaded chunks).
 */
export async function fetchLongEventQuoteSlice(
  transport: DesktopTransport,
  params: {
    sessionId: string;
    eventId: string;
    initial: LongMessageChunks;
    quote: string;
    span: QuotedSpanView | null;
    isCurrent?: () => boolean;
  },
): Promise<QuoteSliceFetchResult> {
  if (!params.quote || hasQuoteInChunks(params.initial, params.quote)) {
    return { status: "not_found" };
  }

  const firstSlice = params.initial.slices[0];
  if (!firstSlice || firstSlice.nextTextFrom === null) {
    return { status: "not_found" };
  }

  // 1. Try direct hint from `span.char_start` when the span reaches past chunk 0 (including
  //    quotes that start slightly before `firstSlice.nextTextFrom` and cross the 4000 boundary!).
  if (
    params.span &&
    (params.span.char_start > firstSlice.nextTextFrom ||
      params.span.char_end > firstSlice.nextTextFrom)
  ) {
    const rawHint = Math.max(firstSlice.textFrom + 1, params.span.char_start - 120);
    // Avoid gratuitous overlap when `span.char_start` is comfortably past chunk 0.
    const hintStart =
      params.span.char_start > firstSlice.nextTextFrom
        ? Math.max(firstSlice.nextTextFrom, rawHint)
        : rawHint;
    const hintRes = await transport.eventContext({
      event_id: params.eventId,
      session_id: params.sessionId,
      before: 0,
      after: 0,
      text_from: hintStart,
    });
    if (params.isCurrent && !params.isCurrent()) {
      return { status: "not_found" };
    }
    if (hintRes.outcome === "event_not_found") {
      return { status: "event_gone" };
    }
    if (hintRes.outcome === "found") {
      const ev = hintRes.detail.event;
      if (splitQuoteHighlight(ev.text, params.quote).some((seg) => seg.highlighted)) {
        return { status: "found", slice: sliceFromEventText(ev), totalChars: ev.total_chars };
      }
    }
  }

  // 2. Fallback: scan forward strictly using `next_text_from` (with small overlap for boundary quotes).
  const quoteChars = Array.from(params.quote).length;
  let cursor: number | null = firstSlice.nextTextFrom;
  let prevRawChunk = firstSlice.nextTextFrom - firstSlice.textFrom;

  for (let step = 0; step < MAX_QUOTE_SEEK_STEPS && cursor !== null; step++) {
    if (params.isCurrent && !params.isCurrent()) {
      return { status: "not_found" };
    }
    const overlap = Math.min(quoteChars, Math.floor(Math.max(0, prevRawChunk) / 2));
    const reqOffset = step === 0 ? Math.max(firstSlice.textFrom + 1, cursor - overlap) : cursor;

    const res = await transport.eventContext({
      event_id: params.eventId,
      session_id: params.sessionId,
      before: 0,
      after: 0,
      text_from: reqOffset,
    });
    if (params.isCurrent && !params.isCurrent()) {
      return { status: "not_found" };
    }
    if (res.outcome === "event_not_found") {
      return { status: "event_gone" };
    }
    if (res.outcome !== "found") {
      return { status: "not_found" };
    }
    const ev = res.detail.event;
    if (splitQuoteHighlight(ev.text, params.quote).some((seg) => seg.highlighted)) {
      return { status: "found", slice: sliceFromEventText(ev), totalChars: ev.total_chars };
    }
    if (ev.next_text_from === null || ev.next_text_from <= reqOffset) {
      return { status: "not_found" };
    }
    prevRawChunk = ev.next_text_from - ev.text_from;
    const nextOverlap = Math.min(quoteChars, Math.floor(prevRawChunk / 2));
    cursor = Math.max(reqOffset + 1, ev.next_text_from - nextOverlap);
  }

  return { status: "not_found" };
}

/**
 * Walks sequentially from `startOffset` using `next_text_from` until reaching or passing
 * `targetOffset`, filling a skipped gap without duplicating or losing any characters.
 * Clearly distinguishes `event_not_found` (`event_gone`) from normal completion (Round 4 Blocker #5).
 */
export async function fetchGapFillSlices(
  transport: DesktopTransport,
  params: {
    sessionId: string;
    eventId: string;
    startOffset: number;
    targetOffset: number;
    targetEndOffset: number | null;
    isCurrent?: () => boolean;
  },
): Promise<GapFillFetchResult> {
  const collected: TextSlice[] = [];
  let cursor: number | null = params.startOffset;
  let totalChars = 0;

  // Cap at 128 chunks (~512 KiB of chars) to guard against buggy infinite servers.
  for (let step = 0; step < 128 && cursor !== null; step++) {
    if (params.isCurrent && !params.isCurrent()) {
      return { status: "ok", slices: [], totalChars };
    }
    const res = await transport.eventContext({
      event_id: params.eventId,
      session_id: params.sessionId,
      before: 0,
      after: 0,
      text_from: cursor,
    });
    if (params.isCurrent && !params.isCurrent()) {
      return { status: "ok", slices: [], totalChars };
    }
    if (res.outcome === "event_not_found") {
      return { status: "event_gone" };
    }
    if (res.outcome !== "found") {
      break;
    }
    const ev = res.detail.event;
    totalChars = Math.max(totalChars, ev.total_chars);
    const slice = sliceFromEventText(ev);
    collected.push(slice);

    if (slice.nextTextFrom === null || slice.nextTextFrom <= cursor) {
      break;
    }
    cursor = slice.nextTextFrom;
    // Stop as soon as we reach or overlap `targetOffset` cleanly: `stitchGapFill` trims the
    // overlap off the tail of `slice` (or if `targetOffset` was cleanly hit, zero overlap exists).
    if (cursor >= params.targetOffset) {
      // If `slice.hiddenChars` is true AND `cursor > targetOffset` AND `targetEndOffset` is known,
      // walk cleanly through `targetEndOffset` ONLY when `targetEndOffset` is within 1 chunk so
      // even periodic repeated text with stripped hidden chars avoids ambiguity.
      if (
        slice.hiddenChars &&
        cursor > params.targetOffset &&
        params.targetEndOffset !== null &&
        cursor < params.targetEndOffset
      ) {
        continue;
      }
      break;
    }
  }

  return { status: "ok", slices: collected, totalChars };
}
