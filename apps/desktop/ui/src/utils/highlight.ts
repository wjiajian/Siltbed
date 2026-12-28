import type { SearchHighlightSpanView } from "../bindings";

export const MAX_SEARCH_QUERY_CHARS = 512;

export interface HighlightSegment {
  text: string;
  highlighted: boolean;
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
