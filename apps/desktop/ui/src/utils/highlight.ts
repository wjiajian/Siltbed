import type { QuotedSpanView, SearchHighlightSpanView } from "../bindings";

export const MAX_SEARCH_QUERY_CHARS = 512;

export interface HighlightSegment {
  text: string;
  highlighted: boolean;
}

export interface RawCharRange {
  charStart: number;
  charEnd: number;
}

export interface QuoteHighlightResult {
  segments: HighlightSegment[];
  matched: boolean;
}

export interface DisplayTextPiece {
  text: string;
  /** Half-open raw Unicode char range `[charStart, charEnd)`, or `null` for synthesized slash-command text. */
  rawRange: RawCharRange | null;
  hiddenChars: boolean;
}

export interface PieceHighlightSpan {
  /** UTF-16 offset into `piece.text` (`text.slice(utf16Start, utf16End)`). */
  utf16Start: number;
  utf16End: number;
}

export interface PiecesQuoteHighlightResult {
  spansByPiece: Array<PieceHighlightSpan | null>;
  matched: boolean;
}

/**
 * Counts occurrences of `needle` inside `haystack`, capping at 2 so callers can check uniqueness
 * (`=== 1`) in linear time without scanning past the second match (§15.5).
 */
export function countQuoteOccurrences(haystack: string, needle: string): number {
  if (!needle || !haystack || needle.length > haystack.length) {
    return 0;
  }
  let count = 0;
  let from = 0;
  while (from <= haystack.length - needle.length) {
    const idx = haystack.indexOf(needle, from);
    if (idx === -1) break;
    count += 1;
    if (count >= 2) return count;
    from = idx + 1;
  }
  return count;
}

function unicodeCharOffsetsToUtf16(
  text: string,
  startChar: number,
  endChar: number,
): { utf16Start: number; utf16End: number } | null {
  if (startChar < 0 || endChar <= startChar) {
    return null;
  }
  let charIdx = 0;
  let utf16Idx = 0;
  let utf16Start = -1;
  let utf16End = -1;
  while (utf16Idx < text.length) {
    if (charIdx === startChar) {
      utf16Start = utf16Idx;
    }
    const cp = text.codePointAt(utf16Idx)!;
    utf16Idx += cp > 0xffff ? 2 : 1;
    charIdx += 1;
    if (charIdx === endChar) {
      utf16End = utf16Idx;
      break;
    }
  }
  if (utf16Start === -1 || utf16End === -1) {
    return null;
  }
  return { utf16Start, utf16End };
}

function buildSingleHighlightSegments(
  text: string,
  utf16Start: number,
  utf16End: number,
): HighlightSegment[] {
  const segments: HighlightSegment[] = [];
  if (utf16Start > 0) {
    segments.push({ text: text.slice(0, utf16Start), highlighted: false });
  }
  segments.push({ text: text.slice(utf16Start, utf16End), highlighted: true });
  if (utf16End < text.length) {
    segments.push({ text: text.slice(utf16End), highlighted: false });
  }
  return segments;
}

export function applyPieceHighlightSpan(
  text: string,
  span: PieceHighlightSpan | null,
): HighlightSegment[] {
  if (text.length === 0) {
    return [];
  }
  if (!span || span.utf16Start < 0 || span.utf16End <= span.utf16Start || span.utf16End > text.length) {
    return [{ text, highlighted: false }];
  }
  return buildSingleHighlightSegments(text, span.utf16Start, span.utf16End);
}

interface ContiguousRunMember {
  pieceIndex: number;
  piece: DisplayTextPiece;
  rawStart: number | null;
  rawEnd: number | null;
}

interface ContiguousRun {
  rawStart: number | null;
  rawEnd: number | null;
  members: ContiguousRunMember[];
}

function buildContiguousRuns(pieces: readonly DisplayTextPiece[]): ContiguousRun[] {
  const ranged: ContiguousRunMember[] = [];
  const unranged: ContiguousRunMember[] = [];

  for (let i = 0; i < pieces.length; i++) {
    const piece = pieces[i]!;
    const r = piece.rawRange;
    if (r && r.charStart < r.charEnd) {
      ranged.push({
        pieceIndex: i,
        piece,
        rawStart: r.charStart,
        rawEnd: r.charEnd,
      });
    } else if (piece.text.length > 0) {
      unranged.push({
        pieceIndex: i,
        piece,
        rawStart: null,
        rawEnd: null,
      });
    }
  }

  ranged.sort((a, b) =>
    a.rawStart !== b.rawStart
      ? a.rawStart! - b.rawStart!
      : a.pieceIndex - b.pieceIndex,
  );

  const runs: ContiguousRun[] = [];
  for (const m of ranged) {
    const prev = runs[runs.length - 1];
    if (prev && prev.rawEnd !== null && prev.rawEnd === m.rawStart) {
      prev.members.push(m);
      prev.rawEnd = m.rawEnd;
    } else {
      runs.push({
        rawStart: m.rawStart,
        rawEnd: m.rawEnd,
        members: [m],
      });
    }
  }

  for (const m of unranged) {
    runs.push({
      rawStart: null,
      rawEnd: null,
      members: [m],
    });
  }

  return runs;
}

function projectRunMatchOntoSpans(
  run: ContiguousRun,
  matchStart: number,
  matchEnd: number,
  spansByPiece: Array<PieceHighlightSpan | null>,
): boolean {
  let matched = false;
  let offset = 0;
  for (const m of run.members) {
    const len = m.piece.text.length;
    const mStart = offset;
    const mEnd = offset + len;
    offset = mEnd;
    if (mStart < matchEnd && mEnd > matchStart) {
      const localStart = Math.max(matchStart, mStart) - mStart;
      const localEnd = Math.min(matchEnd, mEnd) - mStart;
      if (localEnd > localStart) {
        spansByPiece[m.pieceIndex] = { utf16Start: localStart, utf16End: localEnd };
        matched = true;
      }
    }
  }
  return matched;
}

function trimSanitizedOverlapTail(
  prevText: string,
  nextText: string,
  rawOverlap: number,
): string {
  const prevChars = Array.from(prevText);
  const nextChars = Array.from(nextText);
  const maxPossible = Math.min(rawOverlap, prevChars.length, nextChars.length);
  for (let k = maxPossible; k >= 0; k--) {
    let ok = true;
    const pOff = prevChars.length - k;
    for (let i = 0; i < k; i++) {
      if (prevChars[pOff + i] !== nextChars[i]) {
        ok = false;
        break;
      }
    }
    if (ok) {
      return nextChars.slice(k).join("");
    }
  }
  return nextText;
}

/**
 * Counts occurrences of `quote` across the non-overlapping contiguous union of all loaded pieces
 * (e.g., `chunks.slices` combined with any uncovered `own_words` text parts), capped at 2 (§15.6.2).
 */
export function countQuoteOccurrencesInAllLoadedRuns(
  primaryPieces: readonly DisplayTextPiece[],
  secondaryPieces: readonly DisplayTextPiece[],
  quote: string | null | undefined,
): number {
  if (!quote || quote.length === 0) {
    return 0;
  }

  const ranged: DisplayTextPiece[] = [];
  const unranged: DisplayTextPiece[] = [];
  const collect = (list: readonly DisplayTextPiece[]) => {
    for (const p of list) {
      if (p.rawRange && p.rawRange.charStart < p.rawRange.charEnd) {
        ranged.push(p);
      } else if (p.text.length > 0) {
        unranged.push(p);
      }
    }
  };
  collect(primaryPieces);
  collect(secondaryPieces);

  ranged.sort((a, b) =>
    a.rawRange!.charStart !== b.rawRange!.charStart
      ? a.rawRange!.charStart - b.rawRange!.charStart
      : b.rawRange!.charEnd - a.rawRange!.charEnd,
  );

  const nonOverlapping: DisplayTextPiece[] = [];
  let coveredEnd = -1;
  for (const p of ranged) {
    const start = p.rawRange!.charStart;
    const end = p.rawRange!.charEnd;
    if (end <= coveredEnd) {
      continue;
    }
    if (start >= coveredEnd) {
      nonOverlapping.push(p);
      coveredEnd = end;
      continue;
    }
    // Partial overlap: trim the already-covered prefix [start, coveredEnd) off `p`.
    const rawOverlap = coveredEnd - start;
    if (!p.hiddenChars) {
      const utf16 = unicodeCharOffsetsToUtf16(p.text, rawOverlap, end - start);
      if (utf16) {
        nonOverlapping.push({
          text: p.text.slice(utf16.utf16Start, utf16.utf16End),
          rawRange: { charStart: coveredEnd, charEnd: end },
          hiddenChars: false,
        });
        coveredEnd = end;
        continue;
      }
    }
    const prev = nonOverlapping[nonOverlapping.length - 1];
    const trimmed = prev ? trimSanitizedOverlapTail(prev.text, p.text, rawOverlap) : p.text;
    if (trimmed.length > 0) {
      nonOverlapping.push({
        text: trimmed,
        rawRange: { charStart: coveredEnd, charEnd: end },
        hiddenChars: p.hiddenChars,
      });
    }
    coveredEnd = end;
  }

  const runs = buildContiguousRuns([...nonOverlapping, ...unranged]);
  let total = 0;
  for (const run of runs) {
    const runText = run.members.map((m) => m.piece.text).join("");
    total += countQuoteOccurrences(runText, quote);
    if (total >= 2) {
      return 2;
    }
  }
  return total;
}

/**
 * Unified contiguous-run quote highlighter shared by rendering, `hasQuote…`, and auto-seek (§15.6.2):
 * 1. Joins pieces whose raw ranges meet head-to-tail into contiguous runs (gaps stay separate).
 * 2. With `span`: finds the run covering `span`.
 *    - If all involved pieces are clean (`!hiddenChars`), slices exact Unicode offsets across the
 *      involved pieces and highlights ONLY if their concatenation equals `quote` verbatim.
 *    - If any involved piece is sanitized (`hiddenChars`), highlights ONLY if `quote` occurs
 *      strictly once in the whole contiguous run AND lands within the involved pieces' extent.
 * 3. Without `span`: highlights ONLY if `quote` occurs strictly once across ALL loaded contiguous
 *    runs (`pieces` plus any `extraLoadedPieces`, without double-counting overlapping ranges).
 */
export function highlightQuoteAcrossPieces(params: {
  pieces: readonly DisplayTextPiece[];
  quote: string | null | undefined;
  span: QuotedSpanView | null | undefined;
  extraLoadedPieces?: readonly DisplayTextPiece[];
}): PiecesQuoteHighlightResult {
  const { pieces, quote, span, extraLoadedPieces } = params;
  const emptySpans = (): Array<PieceHighlightSpan | null> => pieces.map(() => null);
  if (!quote || quote.length === 0 || pieces.length === 0) {
    return { spansByPiece: emptySpans(), matched: false };
  }

  const runs = buildContiguousRuns(pieces);

  if (span) {
    if (span.char_start < 0 || span.char_start >= span.char_end) {
      return { spansByPiece: emptySpans(), matched: false };
    }
    const targetRun = runs.find(
      (r) =>
        r.rawStart !== null &&
        r.rawEnd !== null &&
        r.rawStart <= span.char_start &&
        span.char_end <= r.rawEnd,
    );
    if (!targetRun) {
      return { spansByPiece: emptySpans(), matched: false };
    }

    const involved = targetRun.members.filter(
      (m) => m.rawStart !== null && m.rawEnd !== null && m.rawStart < span.char_end && m.rawEnd > span.char_start,
    );
    if (involved.length === 0) {
      return { spansByPiece: emptySpans(), matched: false };
    }

    const anyInvolvedHidden = involved.some((m) => m.piece.hiddenChars);
    if (!anyInvolvedHidden) {
      const planned: Array<{ pieceIndex: number; utf16Start: number; utf16End: number }> = [];
      let combined = "";
      for (const m of involved) {
        const subStart = Math.max(m.rawStart!, span.char_start);
        const subEnd = Math.min(m.rawEnd!, span.char_end);
        const utf16 = unicodeCharOffsetsToUtf16(
          m.piece.text,
          subStart - m.rawStart!,
          subEnd - m.rawStart!,
        );
        if (!utf16) {
          return { spansByPiece: emptySpans(), matched: false };
        }
        combined += m.piece.text.slice(utf16.utf16Start, utf16.utf16End);
        planned.push({
          pieceIndex: m.pieceIndex,
          utf16Start: utf16.utf16Start,
          utf16End: utf16.utf16End,
        });
      }
      if (combined !== quote) {
        return { spansByPiece: emptySpans(), matched: false };
      }
      const spansByPiece = emptySpans();
      for (const p of planned) {
        spansByPiece[p.pieceIndex] = { utf16Start: p.utf16Start, utf16End: p.utf16End };
      }
      return { spansByPiece, matched: true };
    }

    // At least one involved piece was sanitized: require exactly one occurrence in the whole
    // contiguous run, landing within the UTF-16 span of the involved pieces, AND satisfying the
    // §15.6.9 monotonic deletion position bound (`0 <= span.char_start - candRawPos <= deletedChars`).
    const involvedIndices = new Set(involved.map((m) => m.pieceIndex));
    let runText = "";
    let involvedUtf16Start = Number.POSITIVE_INFINITY;
    let involvedUtf16End = -1;
    for (const m of targetRun.members) {
      const start = runText.length;
      runText += m.piece.text;
      const end = runText.length;
      if (involvedIndices.has(m.pieceIndex)) {
        if (start < involvedUtf16Start) involvedUtf16Start = start;
        if (end > involvedUtf16End) involvedUtf16End = end;
      }
    }
    const runRawLen = targetRun.rawEnd! - targetRun.rawStart!;
    const deletedChars = runRawLen - countUnicodeChars(runText);
    if (deletedChars < 0) {
      return { spansByPiece: emptySpans(), matched: false };
    }
    if (countQuoteOccurrences(runText, quote) !== 1) {
      return { spansByPiece: emptySpans(), matched: false };
    }
    const matchStart = runText.indexOf(quote);
    const matchEnd = matchStart + quote.length;
    if (matchStart < involvedUtf16Start || matchEnd > involvedUtf16End) {
      return { spansByPiece: emptySpans(), matched: false };
    }
    const candRawPos = targetRun.rawStart! + countUnicodeChars(runText.slice(0, matchStart));
    const startDelta = span.char_start - candRawPos;
    if (startDelta < 0 || startDelta > deletedChars) {
      return { spansByPiece: emptySpans(), matched: false };
    }
    const spansByPiece = emptySpans();
    const matched = projectRunMatchOntoSpans(targetRun, matchStart, matchEnd, spansByPiece);
    return { spansByPiece, matched };
  }

  // Spanless: require exactly one occurrence across all rendered runs AND across all loaded runs.
  let renderedTotal = 0;
  let winningRun: ContiguousRun | null = null;
  let winningStart = -1;
  let winningEnd = -1;

  for (const run of runs) {
    const runText = run.members.map((m) => m.piece.text).join("");
    const occ = countQuoteOccurrences(runText, quote);
    if (occ === 0) continue;
    renderedTotal += occ;
    if (renderedTotal >= 2) {
      return { spansByPiece: emptySpans(), matched: false };
    }
    winningRun = run;
    winningStart = runText.indexOf(quote);
    winningEnd = winningStart + quote.length;
  }

  if (renderedTotal !== 1 || !winningRun) {
    return { spansByPiece: emptySpans(), matched: false };
  }

  if (extraLoadedPieces && extraLoadedPieces.length > 0) {
    const globalTotal = countQuoteOccurrencesInAllLoadedRuns(pieces, extraLoadedPieces, quote);
    if (globalTotal !== 1) {
      return { spansByPiece: emptySpans(), matched: false };
    }
  }

  const spansByPiece = emptySpans();
  const matched = projectRunMatchOntoSpans(winningRun, winningStart, winningEnd, spansByPiece);
  return { spansByPiece, matched };
}

/**
 * Single-piece convenience wrapper over `highlightQuoteAcrossPieces` (§15.5, §15.6.2).
 */
export function highlightQuoteInPiece(params: {
  displayText: string;
  rawRange: RawCharRange | null;
  hiddenChars: boolean;
  quote: string | null | undefined;
  span: QuotedSpanView | null | undefined;
  totalLoadedOccurrences?: number;
}): QuoteHighlightResult {
  const { displayText, rawRange, hiddenChars, quote, span, totalLoadedOccurrences } = params;
  if (!span && totalLoadedOccurrences !== undefined && totalLoadedOccurrences !== 1) {
    return {
      segments: displayText.length > 0 ? [{ text: displayText, highlighted: false }] : [],
      matched: false,
    };
  }
  const res = highlightQuoteAcrossPieces({
    pieces: [{ text: displayText, rawRange, hiddenChars }],
    quote,
    span,
  });
  return {
    segments: applyPieceHighlightSpan(displayText, res.spansByPiece[0] ?? null),
    matched: res.matched,
  };
}

/**
 * Counts Unicode scalar values (`char`s in Rust), NOT JavaScript UTF-16 code units.
 * Emoji and astral characters count as 1 character each, matching `siltbed-app::search`.
 */
export function countUnicodeChars(text: string): number {
  return Array.from(text).length;
}

export type SearchQueryValidation =
  | { valid: true; trimmed: string; charCount: number }
  | {
      valid: false;
      reason: "empty" | "too_long" | "nul_char";
      charCount: number;
      message: string;
    };

export function validateSearchQuery(rawQuery: string): SearchQueryValidation {
  const trimmed = rawQuery.trim();
  const charCount = countUnicodeChars(trimmed);
  if (charCount === 0) {
    return { valid: false, reason: "empty", charCount: 0, message: "" };
  }
  if (trimmed.includes("\0")) {
    return {
      valid: false,
      reason: "nul_char",
      charCount,
      message: "查询文字不能包含空字符。",
    };
  }
  if (charCount > MAX_SEARCH_QUERY_CHARS) {
    return {
      valid: false,
      reason: "too_long",
      charCount,
      message: `查询文字不能超过 ${MAX_SEARCH_QUERY_CHARS} 字（当前 ${charCount} 字），请精简后再搜索。`,
    };
  }
  return { valid: true, trimmed, charCount };
}

/**
 * Highlights a quoted snippet inside displayed message text strictly by substring search,
 * NEVER using `span.char_start`/`char_end` offsets (§12.4).
 * If the quote is absent or empty, returns the full message unhighlighted.
 */
export function splitQuoteHighlight(
  messageText: string,
  quote: string | null | undefined,
): HighlightSegment[] {
  if (!quote || quote.length === 0 || messageText.length === 0) {
    return [{ text: messageText, highlighted: false }];
  }

  const index = messageText.indexOf(quote);
  if (index === -1) {
    return [{ text: messageText, highlighted: false }];
  }

  const segments: HighlightSegment[] = [];
  if (index > 0) {
    segments.push({ text: messageText.slice(0, index), highlighted: false });
  }
  segments.push({
    text: messageText.slice(index, index + quote.length),
    highlighted: true,
  });
  const end = index + quote.length;
  if (end < messageText.length) {
    segments.push({ text: messageText.slice(end), highlighted: false });
  }
  return segments;
}

/**
 * Splits a sanitized search snippet using Unicode scalar (`char`) spans returned by the backend
 * (`SearchHighlightSpanView`), converting safely across astral characters (emoji, CJK Ext B) so
 * surrogate pairs are never split or misaligned (§13.4).
 */
export function splitUnicodeHighlightSpans(
  text: string,
  spans: readonly SearchHighlightSpanView[],
): HighlightSegment[] {
  if (text.length === 0) {
    return [];
  }
  if (!spans || spans.length === 0) {
    return [{ text, highlighted: false }];
  }

  const chars = Array.from(text);
  const total = chars.length;

  const validSpans: Array<{ start: number; end: number }> = [];
  for (const sp of spans) {
    const start = Math.max(0, Math.min(total, Math.trunc(sp.char_start)));
    const end = Math.max(0, Math.min(total, Math.trunc(sp.char_end)));
    if (start < end) {
      validSpans.push({ start, end });
    }
  }

  if (validSpans.length === 0) {
    return [{ text, highlighted: false }];
  }

  validSpans.sort((a, b) => (a.start !== b.start ? a.start - b.start : a.end - b.end));

  const merged: Array<{ start: number; end: number }> = [];
  for (const sp of validSpans) {
    const prev = merged[merged.length - 1];
    if (prev && sp.start <= prev.end) {
      if (sp.end > prev.end) {
        prev.end = sp.end;
      }
    } else {
      merged.push({ ...sp });
    }
  }

  const segments: HighlightSegment[] = [];
  let cursor = 0;
  for (const sp of merged) {
    if (sp.start > cursor) {
      segments.push({
        text: chars.slice(cursor, sp.start).join(""),
        highlighted: false,
      });
    }
    segments.push({
      text: chars.slice(sp.start, sp.end).join(""),
      highlighted: true,
    });
    cursor = sp.end;
  }
  if (cursor < total) {
    segments.push({
      text: chars.slice(cursor).join(""),
      highlighted: false,
    });
  }
  return segments;
}
