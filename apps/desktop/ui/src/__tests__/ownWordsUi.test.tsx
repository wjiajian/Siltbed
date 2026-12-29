import { act, render, renderHook, screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { describe, expect, it } from "vitest";
import { App } from "../App";
import type { DesktopTransport } from "../api/types";
import type {
  OwnWordsView,
  SessionEventItemView,
  SessionListItemView,
  SessionMemoryItemView,
} from "../bindings";
import { useConversationEvents } from "../hooks/useConversationEvents";
import {
  countUnicodeChars,
  highlightQuoteAcrossPieces,
  highlightQuoteInPiece,
} from "../utils/highlight";
import {
  chunksToDisplayPieces,
  hasQuoteInOwnWords,
  isSearchHitInOwnWords,
  mergeTextSlice,
  type LongMessageChunks,
} from "../utils/longMessage";
import {
  createFakeTransport,
  makeAccessPolicy,
  makeDaemonStatus,
  makePendingItem,
  makePresence,
} from "./testHelpers";

const NOW = Date.now();

function makeSession(overrides: Partial<SessionListItemView> = {}): SessionListItemView {
  return {
    session_id: "silt-ses-ow",
    provider: "claude_code",
    native_session_id: "nat-ow",
    title: "原话视图测试会话",
    title_source: "native",
    project_id: "proj-1",
    started_at: NOW - 600_000,
    last_event_at: NOW - 60_000,
    event_count: 1,
    human_count: 1,
    child_count: 0,
    parent_session_id: null,
    memory_count: 0,
    pending_count: 0,
    text_purged: false,
    hidden_chars: false,
    ...overrides,
  };
}

function makeEvent(overrides: Partial<SessionEventItemView> = {}): SessionEventItemView {
  return {
    event_id: "evt-ow-1",
    ordinal: 0,
    role: "user",
    author_kind: "human",
    occurred_at: NOW - 120_000,
    text: "原始消息内容",
    text_from: 0,
    total_chars: 6,
    next_text_from: null,
    inherited: false,
    own_words: null,
    text_hidden_chars: false,
    hidden_chars: false,
    ...overrides,
  };
}

function makeMatchedMemory(
  eventId: string,
  quote: string,
  memId = "mem-ow-1",
): SessionMemoryItemView {
  const pending = makePendingItem({
    memory_id: memId,
    head_version_id: `${memId}-v1`,
    head_title: "原话规则",
    head_body: "导出文件统一用 UTF-8。",
    head_evidence: [
      {
        ord: 0,
        quote,
        event_id: eventId,
        source_state: "matched",
        span: { char_start: 0, char_end: quote.length },
        denial_reasons: [{ code: "body_does_not_match_quote", label: "正文和你的原话不完全一样" }],
        gate_version: 1,
        checked_at: NOW - 30_000,
        hidden_chars: false,
      },
    ],
  });
  return {
    memory: {
      memory_id: memId,
      version_id: `${memId}-v1`,
      scope: "project",
      project_id: "proj-1",
      lifecycle: "durable",
      topic_key: "ow-rule",
      category: "preference",
      stance: "affirmed",
      title: "原话规则",
      body_excerpt: "导出文件统一用 UTF-8。",
      body_chars: 14,
      head_state: "proposed",
      effective_basis: null,
      has_pending_update: false,
      pinned: false,
      archived_at: null,
      superseded_by: null,
      valid_from: null,
      valid_to: null,
      expires_at: null,
      active_now: true,
      recorded_at: NOW - 30_000,
      approved_at: null,
      provider: "claude_code",
      hidden_chars: false,
    },
    body: "导出文件统一用 UTF-8。",
    is_head: true,
    is_effective: false,
    head_state: "proposed",
    submitted_here: true,
    submitted_provider: "claude_code",
    submitted_native_session_id: "nat-ow",
    effective_body: null,
    evidence: [
      {
        evidence: pending.head_evidence[0]!,
        in_session: true,
        ordinal: 0,
      },
    ],
    placement: null,
    pending,
    hidden_chars: false,
  };
}

describe("own_words & quote-position pure helpers (§15.1, §15.5)", () => {
  it("highlights quotes strictly by raw position when span is present, handles hidden_chars and spanless uniqueness", () => {
    // 1. Clean piece with span pointing to the SECOND occurrence (plus emoji before it)
    const cleanText = "🚀 固定 UTF-8 间隔 固定 UTF-8 结尾";
    const secondStart = Array.from("🚀 固定 UTF-8 间隔 ").length;
    const quote = "固定 UTF-8";
    const secondEnd = secondStart + Array.from(quote).length;
    const res = highlightQuoteInPiece({
      displayText: cleanText,
      rawRange: { charStart: 100, charEnd: 100 + Array.from(cleanText).length },
      hiddenChars: false,
      quote,
      span: { char_start: 100 + secondStart, char_end: 100 + secondEnd },
    });
    expect(res.matched).toBe(true);
    expect(res.segments).toEqual([
      { text: "🚀 固定 UTF-8 间隔 ", highlighted: false },
      { text: "固定 UTF-8", highlighted: true },
      { text: " 结尾", highlighted: false },
    ]);

    // 2. Mismatched text at span offset -> does NOT highlight!
    const mismatch = highlightQuoteInPiece({
      displayText: cleanText,
      rawRange: { charStart: 100, charEnd: 100 + Array.from(cleanText).length },
      hiddenChars: false,
      quote: "其他文字",
      span: { char_start: 100 + secondStart, char_end: 100 + secondEnd },
    });
    expect(mismatch.matched).toBe(false);

    // 3. Span outside piece range -> does NOT highlight even though text contains quote!
    const outside = highlightQuoteInPiece({
      displayText: cleanText,
      rawRange: { charStart: 0, charEnd: Array.from(cleanText).length },
      hiddenChars: false,
      quote,
      span: { char_start: 500, char_end: 500 + Array.from(quote).length },
    });
    expect(outside.matched).toBe(false);

    // 4. Sanitized piece (hiddenChars=true): highlights ONLY when quote occurs exactly once in piece!
    const sanUnique = highlightQuoteInPiece({
      displayText: "前文 固定 UTF-8 后文",
      rawRange: { charStart: 100, charEnd: 120 },
      hiddenChars: true,
      quote,
      span: { char_start: 103, char_end: 112 },
    });
    expect(sanUnique.matched).toBe(true);
    const sanDup = highlightQuoteInPiece({
      displayText: "固定 UTF-8 又 固定 UTF-8",
      rawRange: { charStart: 100, charEnd: 125 },
      hiddenChars: true,
      quote,
      span: { char_start: 100, char_end: 109 },
    });
    expect(sanDup.matched).toBe(false);

    // 5. No span: highlights ONLY when unique across all loaded text (totalLoadedOccurrences === 1)
    const noSpanUnique = highlightQuoteInPiece({
      displayText: "只有一次 固定 UTF-8",
      rawRange: null,
      hiddenChars: false,
      quote,
      span: null,
      totalLoadedOccurrences: 1,
    });
    expect(noSpanUnique.matched).toBe(true);
    const noSpanDupAcrossParts = highlightQuoteInPiece({
      displayText: "只有一次 固定 UTF-8",
      rawRange: null,
      hiddenChars: false,
      quote,
      span: null,
      totalLoadedOccurrences: 2,
    });
    expect(noSpanDupAcrossParts.matched).toBe(false);

    const ow: OwnWordsView = {
      parts: [
        { type: "added", kind: "t3", chars: 4000 },
        { type: "text", text: "请把导出编码固定为 UTF-8。", char_start: 4000, char_end: 4016, hidden_chars: false },
        { type: "added", kind: "pasted", chars: 800 },
        { type: "text", text: "不要带 BOM。", char_start: 4816, char_end: 4824, hidden_chars: false },
      ],
      truncated: false,
    };
    expect(hasQuoteInOwnWords(ow, "固定为 UTF-8", { char_start: 4006, char_end: 4015 })).toBe(true);
    expect(hasQuoteInOwnWords(ow, "不要带 BOM", { char_start: 4816, char_end: 4823 })).toBe(true);
    expect(hasQuoteInOwnWords(ow, "UTF-8。不要带", null)).toBe(false);
    expect(hasQuoteInOwnWords(null, "UTF-8", null)).toBe(false);
  });

  it("checks whether a search hit falls inside own_words strictly by raw position (keyword, semantic, sanitized)", () => {
    const ownText = "请把报表导出编码固定为 UTF-8";
    const ownLen = Array.from(ownText).length;
    const ow: OwnWordsView = {
      parts: [
        { type: "added", kind: "t3", chars: 5000 },
        { type: "text", text: ownText, char_start: 5000, char_end: 5000 + ownLen, hidden_chars: false },
      ],
      truncated: false,
    };

    // Keyword hit inside own_words -> true
    expect(
      isSearchHitInOwnWords(ow, {
        snippet: ownText,
        charStart: 5000,
        charEnd: 5000 + ownLen,
        highlights: [{ char_start: 12, char_end: 17 }],
        hiddenChars: false,
      }),
    ).toBe(true);

    // Same text inside T3 wrapper [10, 27) -> false!
    expect(
      isSearchHitInOwnWords(ow, {
        snippet: ownText,
        charStart: 10,
        charEnd: 10 + ownLen,
        highlights: [{ char_start: 12, char_end: 17 }],
        hiddenChars: false,
      }),
    ).toBe(false);

    // Semantic hit (no highlights): overlaps text part -> true; outside -> false!
    expect(
      isSearchHitInOwnWords(ow, {
        snippet: "尾部</t3>\n请把报表导出编码",
        charStart: 4992,
        charEnd: 5008,
        highlights: [],
        hiddenChars: false,
      }),
    ).toBe(true);
    expect(
      isSearchHitInOwnWords(ow, {
        snippet: "仅在说明里的语义片段",
        charStart: 100,
        charEnd: 110,
        highlights: [],
        hiddenChars: false,
      }),
    ).toBe(false);

    // Sanitized snippet (hiddenChars=true or length mismatch) -> always false (show full raw)!
    expect(
      isSearchHitInOwnWords(ow, {
        snippet: ownText,
        charStart: 5000,
        charEnd: 5000 + ownLen,
        highlights: [{ char_start: 12, char_end: 17 }],
        hiddenChars: true,
      }),
    ).toBe(false);
    expect(
      isSearchHitInOwnWords(ow, {
        snippet: ownText,
        charStart: 5000,
        charEnd: 5000 + ownLen + 2,
        highlights: [{ char_start: 12, char_end: 17 }],
        hiddenChars: false,
      }),
    ).toBe(false);
  });

  it("highlights exact quote text and raw positions across 2,500 randomized texts, cuts, read orders, and spans (§15.6.2)", () => {
    let seed = 0x517b1562;
    const nextInt = (bound: number): number => {
      seed = (Math.imul(seed, 1664525) + 1013904223) >>> 0;
      return seed % bound;
    };
    const alphabet = [
      "a",
      "b",
      " ",
      "中",
      "文",
      "UTF-8",
      "🚀",
      "导出",
      "规则",
      "\n",
    ];

    let coveredCleanCount = 0;
    let uncoveredCount = 0;

    for (let trial = 0; trial < 2500; trial++) {
      // 1. Build random Unicode text (with repeated tokens & astral emoji) of 24..180 chars.
      const pieceCount = 12 + nextInt(45);
      let raw = "";
      for (let i = 0; i < pieceCount; i++) {
        raw += alphabet[nextInt(alphabet.length)]!;
      }
      const rawChars = Array.from(raw);
      const total = rawChars.length;

      // 2. Pick a random non-empty span [sStart, sEnd).
      const sStart = nextInt(total);
      const maxSpanLen = Math.min(24, total - sStart);
      const sEnd = sStart + 1 + nextInt(maxSpanLen);
      const quote = rawChars.slice(sStart, sEnd).join("");

      // 3. Build random overlapping/non-overlapping slices (sometimes leaving gaps, sometimes full).
      const sliceCount = 2 + nextInt(7);
      const rawSlices: Array<{
        textFrom: number;
        text: string;
        nextTextFrom: number | null;
        hiddenChars: boolean;
      }> = [];
      const forceCover = trial % 3 !== 0;
      if (forceCover) {
        // Cover the entire document (or at least the span) with random cuts, plus optional overlaps.
        const cutSet = new Set<number>([0, total]);
        const extraCuts = 1 + nextInt(6);
        for (let c = 0; c < extraCuts; c++) {
          cutSet.add(1 + nextInt(total - 1));
        }
        // Frequently place a cut strictly inside [sStart, sEnd) to stress cross-slice highlighting!
        if (sEnd - sStart >= 2 && nextInt(2) === 0) {
          cutSet.add(sStart + 1 + nextInt(sEnd - sStart - 1));
        }
        const cuts = Array.from(cutSet).sort((a, b) => a - b);
        for (let i = 0; i < cuts.length - 1; i++) {
          const baseStart = cuts[i]!;
          const baseEnd = cuts[i + 1]!;
          // Occasionally extend overlap backwards into previous slice.
          const overlapBack = i > 0 && nextInt(3) === 0 ? nextInt(Math.min(6, baseStart)) : 0;
          const st = baseStart - overlapBack;
          const en = baseEnd;
          // Optionally drop one random slice that doesn't touch the span on some trials.
          if (nextInt(8) === 0 && (en <= sStart || st >= sEnd)) {
            continue;
          }
          // Occasionally mark an unrelated slice outside [sStart, sEnd) as sanitized!
          const unrelatedSanitized = nextInt(4) === 0 && (en <= sStart || st >= sEnd);
          rawSlices.push({
            textFrom: st,
            text: rawChars.slice(st, en).join(""),
            nextTextFrom: en < total ? en : null,
            hiddenChars: unrelatedSanitized,
          });
        }
      } else {
        for (let i = 0; i < sliceCount; i++) {
          const st = nextInt(total);
          const len = 1 + nextInt(Math.max(1, Math.min(60, total - st)));
          const en = Math.min(total, st + len);
          rawSlices.push({
            textFrom: st,
            text: rawChars.slice(st, en).join(""),
            nextTextFrom: en < total ? en : null,
            hiddenChars: false,
          });
        }
      }
      if (rawSlices.length === 0) {
        rawSlices.push({
          textFrom: 0,
          text: raw,
          nextTextFrom: null,
          hiddenChars: false,
        });
      }

      // 4. Shuffle slice read order randomly and feed sequentially into `mergeTextSlice`.
      for (let i = rawSlices.length - 1; i > 0; i--) {
        const j = nextInt(i + 1);
        const tmp = rawSlices[i]!;
        rawSlices[i] = rawSlices[j]!;
        rawSlices[j] = tmp;
      }

      let chunks: LongMessageChunks = {
        slices: [rawSlices[0]!],
        totalChars: total,
      };
      for (let i = 1; i < rawSlices.length; i++) {
        chunks = mergeTextSlice(chunks, rawSlices[i]!, total);
      }

      // 5. Compute ground truth: is every char in [sStart, sEnd) covered by clean loaded slices?
      const covered = new Uint8Array(total);
      const dirty = new Uint8Array(total);
      for (const sl of chunks.slices) {
        const end = sl.nextTextFrom ?? total;
        for (let pos = sl.textFrom; pos < end; pos++) {
          covered[pos] = 1;
          if (sl.hiddenChars) dirty[pos] = 1;
        }
      }
      let spanCovered = true;
      let spanClean = true;
      for (let pos = sStart; pos < sEnd; pos++) {
        if (!covered[pos]) spanCovered = false;
        if (dirty[pos]) spanClean = false;
      }

      const pieces = chunksToDisplayPieces(chunks);
      const res = highlightQuoteAcrossPieces({
        pieces,
        quote,
        span: { char_start: sStart, char_end: sEnd },
      });

      if (spanCovered && spanClean) {
        coveredCleanCount += 1;
        expect(res.matched, `trial ${trial} expected match`).toBe(true);

        // Verify highlighted substrings reconstruct exact `quote` AND exact raw char positions [sStart, sEnd)!
        let reconstructed = "";
        let prevEnd: number | null = null;
        let firstStart: number | null = null;
        for (let i = 0; i < pieces.length; i++) {
          const sp = res.spansByPiece[i];
          if (!sp) continue;
          const piece = pieces[i]!;
          const beforeChars = countUnicodeChars(piece.text.slice(0, sp.utf16Start));
          const partText = piece.text.slice(sp.utf16Start, sp.utf16End);
          const partChars = countUnicodeChars(partText);
          const absStart = piece.rawRange!.charStart + beforeChars;
          const absEnd = absStart + partChars;
          if (firstStart === null) {
            firstStart = absStart;
          } else {
            expect(absStart, `trial ${trial} non-contiguous highlighted raw start`).toBe(prevEnd);
          }
          prevEnd = absEnd;
          reconstructed += partText;
        }
        expect(reconstructed, `trial ${trial} text mismatch`).toBe(quote);
        expect(firstStart, `trial ${trial} raw start mismatch`).toBe(sStart);
        expect(prevEnd, `trial ${trial} raw end mismatch`).toBe(sEnd);

        // A mismatched quote at the same clean span MUST NEVER highlight!
        const wrong = highlightQuoteAcrossPieces({
          pieces,
          quote: quote === "a" ? "b" : "a",
          span: { char_start: sStart, char_end: sEnd },
        });
        expect(wrong.matched, `trial ${trial} mismatched quote must not highlight`).toBe(false);
      } else if (!spanCovered) {
        uncoveredCount += 1;
        expect(res.matched, `trial ${trial} uncovered span must not highlight`).toBe(false);
        expect(res.spansByPiece.every((s) => s === null)).toBe(true);
      }
    }

    expect(coveredCleanCount).toBeGreaterThan(1500);
    expect(uncoveredCount).toBeGreaterThan(100);
  });

  it("highlights only exact span positions when random invisible characters are inserted across 2,500 randomized cases (§15.6.9)", () => {
    let seed = 0x517b1569;
    const nextInt = (bound: number): number => {
      seed = (Math.imul(seed, 1664525) + 1013904223) >>> 0;
      return seed % bound;
    };
    const tokens = ["a", "b", " ", "中", "文", "UTF-8", "⚠️", "导出", "规则", "\n"];
    const invisibles = ["\u200B", "\uFE0F", "\uFEFF"];
    const isInvisible = (ch: string): boolean =>
      ch === "\u200B" || ch === "\uFE0F" || ch === "\uFEFF";

    let matchedSanitizedCount = 0;
    let rejectedFalseCopyCount = 0;

    for (let trial = 0; trial < 2500; trial++) {
      // 1. Build random text with randomly injected invisible characters.
      const pieceCount = 14 + nextInt(40);
      let raw = "";
      for (let i = 0; i < pieceCount; i++) {
        raw += tokens[nextInt(tokens.length)]!;
        if (nextInt(5) === 0) {
          raw += invisibles[nextInt(invisibles.length)]!;
        }
      }
      const rawChars = Array.from(raw);
      const total = rawChars.length;

      // 2. Pick a random non-empty span whose sanitized text is non-empty.
      const sStart = nextInt(total);
      const maxLen = Math.min(20, total - sStart);
      const sEnd = sStart + 1 + nextInt(maxLen);
      const expectedSurvivingRawIndices: number[] = [];
      let sanitizedQuote = "";
      for (let pos = sStart; pos < sEnd; pos++) {
        const ch = rawChars[pos]!;
        if (!isInvisible(ch)) {
          expectedSurvivingRawIndices.push(pos);
          sanitizedQuote += ch;
        }
      }
      if (sanitizedQuote.length === 0) continue;

      // 3. Cut into random contiguous slices (including cuts inside [sStart, sEnd)).
      const cutSet = new Set<number>([0, total]);
      const extraCuts = 1 + nextInt(5);
      for (let c = 0; c < extraCuts; c++) {
        cutSet.add(1 + nextInt(total - 1));
      }
      if (sEnd - sStart >= 2 && nextInt(2) === 0) {
        cutSet.add(sStart + 1 + nextInt(sEnd - sStart - 1));
      }
      const cuts = Array.from(cutSet).sort((a, b) => a - b);

      // Build display pieces + exact mapping from each piece's display char index -> raw char index.
      const pieces: Array<{
        text: string;
        rawRange: { charStart: number; charEnd: number };
        hiddenChars: boolean;
      }> = [];
      const displayToRawByPiece: number[][] = [];
      for (let i = 0; i < cuts.length - 1; i++) {
        const st = cuts[i]!;
        const en = cuts[i + 1]!;
        let disp = "";
        const map: number[] = [];
        let hidden = false;
        for (let pos = st; pos < en; pos++) {
          const ch = rawChars[pos]!;
          if (isInvisible(ch)) {
            hidden = true;
          } else {
            disp += ch;
            map.push(pos);
          }
        }
        pieces.push({
          text: disp,
          rawRange: { charStart: st, charEnd: en },
          hiddenChars: hidden,
        });
        displayToRawByPiece.push(map);
      }

      // 4. Positive check: whenever highlightQuoteAcrossPieces highlights, EVERY highlighted display
      //    char MUST map back to the EXACT surviving raw indices of [sStart, sEnd)!
      const res = highlightQuoteAcrossPieces({
        pieces,
        quote: sanitizedQuote,
        span: { char_start: sStart, char_end: sEnd },
      });
      if (res.matched) {
        matchedSanitizedCount += 1;
        const highlightedRawIndices: number[] = [];
        let reconstructed = "";
        for (let i = 0; i < pieces.length; i++) {
          const sp = res.spansByPiece[i];
          if (!sp) continue;
          const piece = pieces[i]!;
          const beforeChars = countUnicodeChars(piece.text.slice(0, sp.utf16Start));
          const partText = piece.text.slice(sp.utf16Start, sp.utf16End);
          const partChars = countUnicodeChars(partText);
          reconstructed += partText;
          for (let k = 0; k < partChars; k++) {
            highlightedRawIndices.push(displayToRawByPiece[i]![beforeChars + k]!);
          }
        }
        expect(reconstructed, `trial ${trial} text mismatch`).toBe(sanitizedQuote);
        expect(highlightedRawIndices, `trial ${trial} raw index mismatch`).toEqual(
          expectedSurvivingRawIndices,
        );
      }

      // 5. Negative check (pasted-copy displacement > deletedChars): prepend a unique fake quote
      //    at the start of a sanitized run while pointing span far past it -> MUST NEVER highlight!
      if (trial % 5 === 0) {
        const fakeQuote = `唯一伪造句_${trial}`;
        const rawNeg = `\uFE0F${fakeQuote}${"隔".repeat(25)}不同正文`;
        const negChars = Array.from(rawNeg);
        const fakeSpanStart = 1 + Array.from(fakeQuote).length + 25;
        const fakeSpanEnd = negChars.length;
        const negPieces = [
          {
            text: rawNeg.replace(/\uFE0F/g, ""),
            rawRange: { charStart: 0, charEnd: negChars.length },
            hiddenChars: true,
          },
        ];
        const negRes = highlightQuoteAcrossPieces({
          pieces: negPieces,
          quote: fakeQuote,
          span: { char_start: fakeSpanStart, char_end: fakeSpanEnd },
        });
        expect(negRes.matched, `trial ${trial} displaced copy must not highlight`).toBe(false);
        rejectedFalseCopyCount += 1;
      }
    }

    expect(matchedSanitizedCount).toBeGreaterThan(1000);
    expect(rejectedFalseCopyCount).toBeGreaterThan(450);
  });
});

describe("ConversationMessageRow own_words UI (§15.1)", () => {
  it("shows own words with inline pasted/tool chips and merged T3 footer, and toggles full raw with 只看原话", async () => {
    const rawFirstPage = "<t3_code_instructions>长说明开头…</t3_code_instructions> 原始全文片段";
    const ev = makeEvent({
      event_id: "evt-t3-mix",
      text: rawFirstPage,
      total_chars: 8200,
      next_text_from: 4000,
      own_words: {
        parts: [
          { type: "added", kind: "t3", chars: 4000 },
          { type: "text", text: "先看这段报错日志", char_start: 4000, char_end: 4008, hidden_chars: false },
          { type: "added", kind: "pasted", chars: 1204 },
          { type: "text", text: "再检查下面这个工具输出", char_start: 5212, char_end: 5223, hidden_chars: false },
          { type: "added", kind: "tool", chars: 318 },
          { type: "added", kind: "t3", chars: 1812 },
        ],
        truncated: false,
      },
    });

    const transport = createFakeTransport({
      listSessions: async () => ({ items: [makeSession()], total: 1, next_cursor: null }),
      sessionEvents: async () => ({
        outcome: "found",
        detail: {
          items: [ev],
          total: 1,
          human_total: 1,
          has_before: false,
          has_after: false,
          hidden_chars: false,
        },
      }),
      sessionMemories: async () => ({
        outcome: "found",
        detail: { items: [], total: 0, pending_total: 0, next_cursor: null },
      }),
    });

    const user = userEvent.setup();
    render(<App transport={transport} initialOptions={{ initialPage: "conversations" }} />);

    const row = await screen.findByTestId("conv-msg-evt-t3-mix");
    expect(within(row).getByText("先看这段报错日志")).toBeInTheDocument();
    expect(within(row).getByText("再检查下面这个工具输出")).toBeInTheDocument();
    expect(within(row).getByRole("button", { name: "粘贴的内容 1,204 字" })).toBeInTheDocument();
    expect(within(row).getByRole("button", { name: "工具附加的内容 318 字" })).toBeInTheDocument();
    expect(
      within(row).getByRole("button", { name: "T3 Code 附加的说明 5,812 字，已收起" }),
    ).toBeInTheDocument();
    expect(within(row).queryByText(/长说明开头/)).toBeNull();
    expect(within(row).queryByRole("button", { name: "只看原话" })).toBeNull();

    // Clicking T3 summary switches to full raw view with existing continuation button and 只看原话!
    await user.click(
      within(row).getByRole("button", { name: "T3 Code 附加的说明 5,812 字，已收起" }),
    );
    expect(within(row).getByText(/长说明开头/)).toBeInTheDocument();
    expect(within(row).getByRole("button", { name: /继续显示/ })).toBeInTheDocument();
    const backBtn = within(row).getByRole("button", { name: "只看原话" });
    expect(backBtn).toBeInTheDocument();

    // Clicking 只看原话 switches back to own words view.
    await user.click(backBtn);
    expect(within(row).getByText("先看这段报错日志")).toBeInTheDocument();
    expect(within(row).queryByText(/长说明开头/)).toBeNull();

    // Clicking pasted chip also switches to full raw view.
    await user.click(within(row).getByRole("button", { name: "粘贴的内容 1,204 字" }));
    expect(within(row).getByText(/长说明开头/)).toBeInTheDocument();
  });

  it("shows truncation note and 看完整原文 button when own_words.truncated is true", async () => {
    const ev = makeEvent({
      event_id: "evt-trunc",
      text: "完整原始全文内容",
      own_words: {
        parts: [
          { type: "added", kind: "t3", chars: 500 },
          { type: "text", text: "被截断的用户原话开头", char_start: 500, char_end: 510, hidden_chars: false },
        ],
        truncated: true,
      },
    });
    const transport = createFakeTransport({
      listSessions: async () => ({ items: [makeSession()], total: 1, next_cursor: null }),
      sessionEvents: async () => ({
        outcome: "found",
        detail: {
          items: [ev],
          total: 1,
          human_total: 1,
          has_before: false,
          has_after: false,
          hidden_chars: false,
        },
      }),
      sessionMemories: async () => ({
        outcome: "found",
        detail: { items: [], total: 0, pending_total: 0, next_cursor: null },
      }),
    });

    const user = userEvent.setup();
    render(<App transport={transport} initialOptions={{ initialPage: "conversations" }} />);

    const row = await screen.findByTestId("conv-msg-evt-trunc");
    expect(within(row).getByText("还有没显示完的")).toBeInTheDocument();
    await user.click(within(row).getByRole("button", { name: "看完整原文" }));
    expect(within(row).getByText("完整原始全文内容")).toBeInTheDocument();
    expect(within(row).getByRole("button", { name: "只看原话" })).toBeInTheDocument();
  });

  it("highlights evidence quote inside own_words, auto-expands only when quote is only in raw text, and respects manual override", async () => {
    const evInOwn = makeEvent({
      event_id: "evt-q-own",
      ordinal: 0,
      text: "T".repeat(4000),
      total_chars: 6050,
      next_text_from: 4000,
      own_words: {
        parts: [
          { type: "added", kind: "t3", chars: 6000 },
          { type: "text", text: "请记住：导出文件统一用 UTF-8。", char_start: 6000, char_end: 6018, hidden_chars: false },
        ],
        truncated: false,
      },
    });
    const evOnlyRaw = makeEvent({
      event_id: "evt-q-raw",
      ordinal: 1,
      text: "<pasted_content>引文只在粘贴块里出现</pasted_content>\n用户的简短补充",
      total_chars: 46,
      next_text_from: null,
      own_words: {
        parts: [
          { type: "added", kind: "pasted", chars: 38 },
          { type: "text", text: "用户的简短补充", char_start: 39, char_end: 46, hidden_chars: false },
        ],
        truncated: false,
      },
    });

    const mem1 = makeMatchedMemory("evt-q-own", "导出文件统一用 UTF-8。", "mem-q-1");
    mem1.evidence[0]!.evidence.span = { char_start: 6004, char_end: 6018 };
    const mem2 = makeMatchedMemory("evt-q-raw", "引文只在粘贴块里出现", "mem-q-2");
    mem2.evidence[0]!.evidence.span = { char_start: 16, char_end: 26 };
    mem2.evidence[0]!.ordinal = 1;

    const transport = createFakeTransport({
      listSessions: async () => ({
        items: [makeSession({ event_count: 2, human_count: 2, memory_count: 2, pending_count: 2 })],
        total: 1,
        next_cursor: null,
      }),
      sessionEvents: async () => ({
        outcome: "found",
        detail: {
          items: [evInOwn, evOnlyRaw],
          total: 2,
          human_total: 2,
          has_before: false,
          has_after: false,
          hidden_chars: false,
        },
      }),
      sessionMemories: async () => ({
        outcome: "found",
        detail: { items: [mem1, mem2], total: 2, pending_total: 2, next_cursor: null },
      }),
    });

    const user = userEvent.setup();
    render(<App transport={transport} initialOptions={{ initialPage: "conversations" }} />);

    // Message 1: quote found in own_words -> stays in own_words view AND highlights quote!
    const row1 = await screen.findByTestId("conv-msg-evt-q-own");
    expect(row1.querySelector("mark.quote-mark")?.textContent).toBe("导出文件统一用 UTF-8。");
    expect(within(row1).queryByRole("button", { name: "只看原话" })).toBeNull();
    expect(
      within(row1).getByRole("button", { name: "T3 Code 附加的说明 6,000 字，已收起" }),
    ).toBeInTheDocument();

    // Message 2: quote NOT in own_words, IS in raw text -> auto-expands to full raw + highlights!
    const row2 = await screen.findByTestId("conv-msg-evt-q-raw");
    expect(row2.querySelector("mark.quote-mark")?.textContent).toBe("引文只在粘贴块里出现");
    const backBtn = within(row2).getByRole("button", { name: "只看原话" });
    expect(backBtn).toBeInTheDocument();

    // User manually clicks 只看原话 -> manual choice overrides auto-expand!
    await user.click(backBtn);
    expect(within(row2).getByText("用户的简短补充")).toBeInTheDocument();
    expect(within(row2).getByRole("button", { name: "粘贴的内容 38 字" })).toBeInTheDocument();
    expect(row2.querySelector("mark.quote-mark")).toBeNull();
  });

  it("auto-expands when jumping from Search if hit snippet lies outside own_words, and stays collapsed when inside", async () => {
    const ev = makeEvent({
      event_id: "evt-search-ow",
      text: "<t3_code_instructions>隐含说明 ALPHA_TOKEN</t3_code_instructions>\n用户的正常原话 BETA_TOKEN",
      total_chars: 72,
      own_words: {
        parts: [
          { type: "added", kind: "t3", chars: 58 },
          { type: "text", text: "用户的正常原话 BETA_TOKEN", char_start: 59, char_end: 77, hidden_chars: false },
        ],
        truncated: false,
      },
    });
    const session = makeSession({ session_id: "silt-ses-search" });

    const transport = createFakeTransport({
      search: async (input) => {
        const hitOutside = input.query.includes("ALPHA");
        const snippet = hitOutside
          ? "<t3_code_instructions>隐含说明 ALPHA_TOKEN</t3_code_instructions>"
          : "用户的正常原话 BETA_TOKEN";
        const token = hitOutside ? "ALPHA_TOKEN" : "BETA_TOKEN";
        const snippetStart = hitOutside ? 0 : 59;
        const idx = Array.from(snippet.slice(0, snippet.indexOf(token))).length;
        return {
          hits: [
            {
              kind: "event",
              detail: {
                event_id: ev.event_id,
                sessions: [
                  {
                    session_id: session.session_id,
                    provider: session.provider,
                    native_session_id: session.native_session_id,
                    project_id: session.project_id,
                    ordinal: 0,
                    session_title: session.title,
                    session_title_source: "native",
                    hidden_chars: false,
                  },
                ],
                role: "user",
                author_kind: "human",
                occurred_at: ev.occurred_at,
                recorded_at: NOW - 100_000,
                snippet,
                char_start: snippetStart,
                char_end: snippetStart + Array.from(snippet).length,
                highlights: [{ char_start: idx, char_end: idx + token.length }],
                snippet_hidden_chars: false,
                hidden_chars: false,
              },
            },
          ],
          match_quality: "strong",
          next_cursor: null,
          semantic_mode: "disabled",
          index_lagging: false,
          index_lag: 0,
        };
      },
      listSessions: async () => ({ items: [session], total: 1, next_cursor: null }),
      sessionEvents: async () => ({
        outcome: "found",
        detail: {
          items: [ev],
          total: 1,
          human_total: 1,
          has_before: false,
          has_after: false,
          hidden_chars: false,
        },
      }),
      sessionMemories: async () => ({
        outcome: "found",
        detail: { items: [], total: 0, pending_total: 0, next_cursor: null },
      }),
    });

    const user = userEvent.setup();
    render(
      <App
        transport={transport}
        initialOptions={{ initialPage: "search", initialSearchQuery: "ALPHA_TOKEN" }}
      />,
    );

    const hitOutsideBtn = await screen.findByRole("button", { name: /ALPHA_TOKEN/ });
    await user.click(hitOutsideBtn);

    // Snippet was outside own_words -> auto-expanded to full raw!
    const row = await screen.findByTestId("conv-msg-evt-search-ow");
    expect(within(row).getByText(/隐含说明 ALPHA_TOKEN/)).toBeInTheDocument();
    expect(within(row).getByRole("button", { name: "只看原话" })).toBeInTheDocument();

    // Go back to search, search BETA_TOKEN (inside own_words), jump again -> stays collapsed!
    await user.click(screen.getByRole("button", { name: "返回" }));
    const searchInput = await screen.findByRole("searchbox");
    await user.clear(searchInput);
    await user.type(searchInput, "BETA_TOKEN{Enter}");
    const hitInsideBtn = await screen.findByRole("button", { name: /BETA_TOKEN/ });
    await user.click(hitInsideBtn);

    const row2 = await screen.findByTestId("conv-msg-evt-search-ow");
    expect(within(row2).getByText("用户的正常原话 BETA_TOKEN")).toBeInTheDocument();
    expect(within(row2).queryByText(/隐含说明 ALPHA_TOKEN/)).toBeNull();
    expect(
      within(row2).getByRole("button", { name: "T3 Code 附加的说明 58 字，已收起" }),
    ).toBeInTheDocument();
  });

  it("collapses own_words for other-agent user messages and unknown-author messages while keeping labels", async () => {
    const otherAgentEv = makeEvent({
      event_id: "evt-other-agent-ow",
      ordinal: 0,
      role: "user",
      author_kind: "agent",
      text: "<t3_code_instructions>委派说明</t3_code_instructions>\n请继续执行回归验证",
      own_words: {
        parts: [
          { type: "added", kind: "t3", chars: 48 },
          { type: "text", text: "请继续执行**回归验证**", char_start: 49, char_end: 61, hidden_chars: false },
        ],
        truncated: false,
      },
    });
    const unknownEv = makeEvent({
      event_id: "evt-unknown-ow",
      ordinal: 1,
      role: "user",
      author_kind: "unknown",
      text: "<t3_code_instructions>未知前缀</t3_code_instructions>\n<user_request>\n未知发件人内容\n</user_request>",
      own_words: {
        parts: [
          { type: "added", kind: "t3", chars: 62 },
          { type: "text", text: "未知发件人内容", char_start: 63, char_end: 70, hidden_chars: false },
        ],
        truncated: false,
      },
    });

    const transport = createFakeTransport({
      listSessions: async () => ({
        items: [makeSession({ event_count: 2, human_count: 0 })],
        total: 1,
        next_cursor: null,
      }),
      sessionEvents: async () => ({
        outcome: "found",
        detail: {
          items: [otherAgentEv, unknownEv],
          total: 2,
          human_total: 0,
          has_before: false,
          has_after: false,
          hidden_chars: false,
        },
      }),
      sessionMemories: async () => ({
        outcome: "found",
        detail: { items: [], total: 0, pending_total: 0, next_cursor: null },
      }),
    });

    render(<App transport={transport} initialOptions={{ initialPage: "conversations" }} />);

    const agentRow = await screen.findByTestId("conv-msg-evt-other-agent-ow");
    expect(within(agentRow).getByText("由另一个 Agent 发来")).toBeInTheDocument();
    expect(within(agentRow).getByText("非本人消息")).toBeInTheDocument();
    // Another agent's prompt keeps the Markdown rendering it had before §15.1.
    expect(within(agentRow).getByText("回归验证").tagName).toBe("STRONG");
    expect(
      within(agentRow).getByRole("button", { name: "T3 Code 附加的说明 48 字，已收起" }),
    ).toBeInTheDocument();

    const unkRow = await screen.findByTestId("conv-msg-evt-unknown-ow");
    expect(within(unkRow).getByText("来历不明")).toBeInTheDocument();
    expect(within(unkRow).getByText("未知发件人内容")).toBeInTheDocument();
    expect(
      within(unkRow).getByRole("button", { name: "T3 Code 附加的说明 62 字，已收起" }),
    ).toBeInTheDocument();
  });

  it("clears expanded own_words state when switching sessions or when presence mask activates", async () => {
    const sesA = makeSession({ session_id: "ses-a", title: "会话甲", last_event_at: NOW - 10_000 });
    const sesB = makeSession({ session_id: "ses-b", title: "会话乙", last_event_at: NOW - 20_000 });
    const evA = makeEvent({
      event_id: "evt-a-1",
      text: "<t3_code_instructions>甲前缀</t3_code_instructions>\n甲自己的话",
      own_words: {
        parts: [
          { type: "added", kind: "t3", chars: 46 },
          { type: "text", text: "甲自己的话", char_start: 47, char_end: 52, hidden_chars: false },
        ],
        truncated: false,
      },
    });
    const evB = makeEvent({ event_id: "evt-b-1", text: "乙普通消息" });

    let verified = true;
    const transport = createFakeTransport({
      accessPolicy: async () => makeAccessPolicy({ require_terminal: true }),
      presenceStatus: async () =>
        makePresence({
          verified,
          expires_at: verified ? Date.now() + 300_000 : null,
          remaining_ms: verified ? 300_000 : 0,
        }),
      verifyPresence: async () => {
        verified = true;
        return makePresence({
          verified: true,
          expires_at: Date.now() + 300_000,
          remaining_ms: 300_000,
        });
      },
      endVerification: async () => {
        verified = false;
      },
      listSessions: async (input) => {
        const all = [sesA, sesB];
        const filtered = input.session_ids
          ? all.filter((s) => input.session_ids!.includes(s.session_id))
          : all;
        return { items: filtered, total: filtered.length, next_cursor: null };
      },
      sessionEvents: async (input) => ({
        outcome: "found",
        detail: {
          items: input.session_id === "ses-a" ? [evA] : [evB],
          total: 1,
          human_total: 1,
          has_before: false,
          has_after: false,
          hidden_chars: false,
        },
      }),
      sessionMemories: async () => ({
        outcome: "found",
        detail: { items: [], total: 0, pending_total: 0, next_cursor: null },
      }),
    });

    const user = userEvent.setup();
    render(<App transport={transport} initialOptions={{ initialPage: "conversations" }} />);

    // 1. Expand in session A -> switch to B -> switch back to A -> collapsed again!
    const rowA = await screen.findByTestId("conv-msg-evt-a-1");
    await user.click(within(rowA).getByRole("button", { name: "T3 Code 附加的说明 46 字，已收起" }));
    expect(within(rowA).getByText(/甲前缀/)).toBeInTheDocument();

    await user.click(screen.getByRole("button", { name: /会话乙/ }));
    await screen.findByTestId("conv-msg-evt-b-1");

    await user.click(screen.getByRole("button", { name: /会话甲/ }));
    const rowA2 = await screen.findByTestId("conv-msg-evt-a-1");
    expect(within(rowA2).queryByText(/甲前缀/)).toBeNull();

    // 2. Expand again -> end verification (mask) -> re-verify -> collapsed again!
    await user.click(
      within(rowA2).getByRole("button", { name: "T3 Code 附加的说明 46 字，已收起" }),
    );
    expect(within(rowA2).getByText(/甲前缀/)).toBeInTheDocument();

    await user.click(screen.getByRole("button", { name: /已验证/ }));
    await screen.findByRole("button", { name: "验证后查看" });
    expect(screen.queryByText(/甲前缀/)).toBeNull();
    expect(screen.queryByText("甲自己的话")).toBeNull();

    await user.click(screen.getByRole("button", { name: "验证后查看" }));
    await waitFor(() => {
      expect(screen.getByTestId("conv-msg-evt-a-1")).toBeInTheDocument();
    });
    const rowA3 = screen.getByTestId("conv-msg-evt-a-1");
    expect(within(rowA3).queryByText(/甲前缀/)).toBeNull();
  });

  it("clears expanded own_words state when session becomes text_purged during background refresh", async () => {
    let purged = false;
    let seq = 10;
    const ev = makeEvent({
      event_id: "evt-purge-ow",
      text: "<t3_code_instructions>待清理前缀</t3_code_instructions>\n待清理原话",
      own_words: {
        parts: [
          { type: "added", kind: "t3", chars: 48 },
          { type: "text", text: "待清理原话", char_start: 49, char_end: 54, hidden_chars: false },
        ],
        truncated: false,
      },
    });
    const purgedEv = makeEvent({
      event_id: "evt-purge-ow",
      text: "[已清理]",
      total_chars: 5,
      own_words: null,
    });

    const transport = createFakeTransport({
      daemonStatus: async () => ({
        version: "0.1.0-alpha.0",
        rpc_version: 1,
        pid: 1,
        sources: 1,
        sessions: 1,
        events: 1,
        active_memories: 0,
        pending_reviews: 0,
        issues: [],
        latest_seq: seq,
        verified_seq: seq,
        purge_cleanup_pending: false,
        index_ready: true,
        index_applied_seq: seq,
        index_lag: 0,
        writes_halted_reason: null,
        source_errors: [],
        projects: [],
        access_policy: makeAccessPolicy(),
      }),
      listSessions: async () => ({
        items: [makeSession({ session_id: "ses-purge", text_purged: purged })],
        total: 1,
        next_cursor: null,
      }),
      sessionEvents: async () => ({
        outcome: "found",
        detail: {
          items: [purged ? purgedEv : ev],
          total: 1,
          human_total: 1,
          has_before: false,
          has_after: false,
          hidden_chars: false,
        },
      }),
      sessionMemories: async () => ({
        outcome: "found",
        detail: { items: [], total: 0, pending_total: 0, next_cursor: null },
      }),
    });

    const user = userEvent.setup();
    render(<App transport={transport} initialOptions={{ initialPage: "conversations" }} />);

    const row = await screen.findByTestId("conv-msg-evt-purge-ow");
    await user.click(within(row).getByRole("button", { name: "T3 Code 附加的说明 48 字，已收起" }));
    expect(within(row).getByText(/待清理前缀/)).toBeInTheDocument();

    purged = true;
    seq = 11;
    window.dispatchEvent(new Event("focus"));

    await waitFor(() => {
      expect(screen.queryByText(/待清理前缀/)).toBeNull();
      expect(screen.getByText("[已清理]")).toBeInTheDocument();
    });
  });

  it("Blocker 2: highlights ONLY the exact evidence span in own_words and full raw when pasted or another paragraph repeats the same sentence (§15.5)", async () => {
    const dup = "导出统一用 UTF-8。";
    const p1 = `<pasted_content>${dup}</pasted_content>`;
    const p2 = "<pasted_content>间隔</pasted_content>";
    const raw = `${p1}\n${dup}\n${p2}\n${dup}`;
    const p1Len = Array.from(p1).length;
    const dupLen = Array.from(dup).length;
    const own1Start = p1Len + 1;
    const own1End = own1Start + dupLen;
    const p2Start = own1End + 1;
    const p2Len = Array.from(p2).length;
    const own2Start = p2Start + p2Len + 1;
    const own2End = own2Start + dupLen;

    const ev = makeEvent({
      event_id: "evt-dup-span",
      text: raw,
      total_chars: Array.from(raw).length,
      own_words: {
        parts: [
          { type: "added", kind: "pasted", chars: p1Len },
          { type: "text", text: dup, char_start: own1Start, char_end: own1End, hidden_chars: false },
          { type: "added", kind: "pasted", chars: p2Len },
          { type: "text", text: dup, char_start: own2Start, char_end: own2End, hidden_chars: false },
        ],
        truncated: false,
      },
    });

    // Evidence points strictly to the SECOND own-words paragraph (3rd occurrence in raw)!
    const mem = makeMatchedMemory("evt-dup-span", dup, "mem-dup-span");
    mem.evidence[0]!.evidence.span = { char_start: own2Start, char_end: own2End };

    const transport = createFakeTransport({
      listSessions: async () => ({
        items: [makeSession({ memory_count: 1, pending_count: 1 })],
        total: 1,
        next_cursor: null,
      }),
      sessionEvents: async () => ({
        outcome: "found",
        detail: {
          items: [ev],
          total: 1,
          human_total: 1,
          has_before: false,
          has_after: false,
          hidden_chars: false,
        },
      }),
      sessionMemories: async () => ({
        outcome: "found",
        detail: { items: [mem], total: 1, pending_total: 1, next_cursor: null },
      }),
    });

    const user = userEvent.setup();
    render(<App transport={transport} initialOptions={{ initialPage: "conversations" }} />);

    const row = await screen.findByTestId("conv-msg-evt-dup-span");
    // In own-words view: ONLY 1 mark, inside the SECOND text paragraph (NOT the first)!
    const marksOwn = row.querySelectorAll("mark.quote-mark");
    expect(marksOwn).toHaveLength(1);
    const paragraphs = row.querySelectorAll("p.conv-msg-text");
    expect(paragraphs).toHaveLength(2);
    expect(paragraphs[0]!.querySelector("mark.quote-mark")).toBeNull();
    expect(paragraphs[1]!.querySelector("mark.quote-mark")?.textContent).toBe(dup);

    // Expand to full raw: ONLY 1 mark, at the 3rd occurrence (NOT inside <pasted_content> or 2nd)!
    const chipBtns = within(row).getAllByRole("button", { name: /粘贴的内容/ });
    await user.click(chipBtns[0]!);
    const marksRaw = row.querySelectorAll("mark.quote-mark");
    expect(marksRaw).toHaveLength(1);
    const rawPara = row.querySelector("p.conv-msg-text")!;
    const beforeMark = rawPara.firstChild?.textContent ?? "";
    expect(beforeMark).toContain(p1);
    expect(beforeMark).toContain(p2);
    expect(marksRaw[0]!.textContent).toBe(dup);
  });

  it("Suggestion 2: jumping from Search to an outside-own_words hit on a long message triggers quote auto-seek for its tied evidence (§15.5)", async () => {
    const t3Head = "<t3_code_instructions>ALPHA_HIT " + "说".repeat(4970) + "</t3_code_instructions>";
    const ownText = "最终约定：导出的报表固定用 UTF-8。";
    const fullRaw = `${t3Head}\n${ownText}`;
    const t3Chars = Array.from(t3Head).length;
    const ownStart = t3Chars + 1;
    const ownEnd = ownStart + Array.from(ownText).length;
    const quote = "导出的报表固定用 UTF-8。";
    const qStart = ownStart + Array.from("最终约定：").length;
    const qEnd = qStart + Array.from(quote).length;

    const firstChunk = Array.from(fullRaw).slice(0, 4000).join("");
    const ev = makeEvent({
      event_id: "evt-s2-long",
      text: firstChunk,
      text_from: 0,
      total_chars: Array.from(fullRaw).length,
      next_text_from: 4000,
      own_words: {
        parts: [
          { type: "added", kind: "t3", chars: t3Chars },
          { type: "text", text: ownText, char_start: ownStart, char_end: ownEnd, hidden_chars: false },
        ],
        truncated: false,
      },
    });
    const mem = makeMatchedMemory("evt-s2-long", quote, "mem-s2");
    mem.evidence[0]!.evidence.span = { char_start: qStart, char_end: qEnd };
    const session = makeSession({ session_id: "silt-ses-s2", memory_count: 1, pending_count: 1 });

    let eventContextCalls = 0;
    const transport = createFakeTransport({
      search: async () => ({
        hits: [
          {
            kind: "event",
            detail: {
              event_id: ev.event_id,
              sessions: [
                {
                  session_id: session.session_id,
                  provider: session.provider,
                  native_session_id: session.native_session_id,
                  project_id: session.project_id,
                  ordinal: 0,
                  session_title: session.title,
                  session_title_source: "native",
                  hidden_chars: false,
                },
              ],
              role: "user",
              author_kind: "human",
              occurred_at: ev.occurred_at,
              recorded_at: NOW - 100_000,
              snippet: "<t3_code_instructions>ALPHA_HIT 说说",
              char_start: 0,
              char_end: 34,
              highlights: [{ char_start: 22, char_end: 31 }],
              snippet_hidden_chars: false,
              hidden_chars: false,
            },
          },
        ],
        match_quality: "strong",
        next_cursor: null,
        semantic_mode: "disabled",
        index_lagging: false,
        index_lag: 0,
      }),
      listSessions: async () => ({ items: [session], total: 1, next_cursor: null }),
      sessionEvents: async () => ({
        outcome: "found",
        detail: {
          items: [ev],
          total: 1,
          human_total: 1,
          has_before: false,
          has_after: false,
          hidden_chars: false,
        },
      }),
      sessionMemories: async () => ({
        outcome: "found",
        detail: { items: [mem], total: 1, pending_total: 1, next_cursor: null },
      }),
      eventContext: async (input) => {
        eventContextCalls += 1;
        const rawChars = Array.from(fullRaw);
        const start = input.text_from ?? 0;
        const end = Math.min(rawChars.length, start + 4000);
        return {
          outcome: "found",
          detail: {
            session_id: session.session_id,
            provider: session.provider,
            native_session_id: session.native_session_id,
            project_id: session.project_id,
            before: [],
            event: {
              event_id: ev.event_id,
              ordinal: 0,
              role: "user",
              author_kind: "human",
              occurred_at: ev.occurred_at,
              text: rawChars.slice(start, end).join(""),
              text_from: start,
              total_chars: rawChars.length,
              next_text_from: end < rawChars.length ? end : null,
              hidden_chars: false,
            },
            after: [],
            hidden_chars: false,
          },
        };
      },
    });

    const user = userEvent.setup();
    render(
      <App
        transport={transport}
        initialOptions={{ initialPage: "search", initialSearchQuery: "ALPHA_HIT" }}
      />,
    );
    await user.click(await screen.findByRole("button", { name: /ALPHA_HIT/ }));

    const row = await screen.findByTestId("conv-msg-evt-s2-long");
    expect(within(row).getByRole("button", { name: "只看原话" })).toBeInTheDocument();
    await waitFor(() => {
      expect(eventContextCalls).toBeGreaterThanOrEqual(1);
      expect(row.querySelector("mark.quote-mark")?.textContent).toBe(quote);
    });
  });

  it("Suggestion 3: expands when a search hit matches identical text inside a pasted wrapper rather than the user's own words (§15.5)", async () => {
    const dup = "固定用 UTF-8 编码";
    const pasted = `<pasted_content>${dup}</pasted_content>`;
    const raw = `${pasted}\n${dup}`;
    const pastedChars = Array.from(pasted).length;
    const ownStart = pastedChars + 1;
    const ownEnd = ownStart + Array.from(dup).length;
    const ev = makeEvent({
      event_id: "evt-s3-pos",
      text: raw,
      total_chars: Array.from(raw).length,
      own_words: {
        parts: [
          { type: "added", kind: "pasted", chars: pastedChars },
          { type: "text", text: dup, char_start: ownStart, char_end: ownEnd, hidden_chars: false },
        ],
        truncated: false,
      },
    });
    const session = makeSession({ session_id: "silt-ses-s3" });

    const transport = createFakeTransport({
      search: async () => ({
        hits: [
          {
            kind: "event",
            detail: {
              event_id: ev.event_id,
              sessions: [
                {
                  session_id: session.session_id,
                  provider: session.provider,
                  native_session_id: session.native_session_id,
                  project_id: session.project_id,
                  ordinal: 0,
                  session_title: session.title,
                  session_title_source: "native",
                  hidden_chars: false,
                },
              ],
              role: "user",
              author_kind: "human",
              occurred_at: ev.occurred_at,
              recorded_at: NOW - 100_000,
              snippet: dup,
              char_start: 16,
              char_end: 16 + Array.from(dup).length,
              highlights: [{ char_start: 4, char_end: 9 }],
              snippet_hidden_chars: false,
              hidden_chars: false,
            },
          },
        ],
        match_quality: "strong",
        next_cursor: null,
        semantic_mode: "disabled",
        index_lagging: false,
        index_lag: 0,
      }),
      listSessions: async () => ({ items: [session], total: 1, next_cursor: null }),
      sessionEvents: async () => ({
        outcome: "found",
        detail: {
          items: [ev],
          total: 1,
          human_total: 1,
          has_before: false,
          has_after: false,
          hidden_chars: false,
        },
      }),
      sessionMemories: async () => ({
        outcome: "found",
        detail: { items: [], total: 0, pending_total: 0, next_cursor: null },
      }),
    });

    const user = userEvent.setup();
    render(
      <App
        transport={transport}
        initialOptions={{ initialPage: "search", initialSearchQuery: "UTF-8" }}
      />,
    );
    await user.click(await screen.findByRole("button", { name: /UTF-8/ }));

    const row = await screen.findByTestId("conv-msg-evt-s3-pos");
    expect(within(row).getByRole("button", { name: "只看原话" })).toBeInTheDocument();
  });

  it("Suggestion 4: preserves manual own_words choice across toggling 只看我说的 and re-opening the same session (§15.5)", async () => {
    const evHuman = makeEvent({
      event_id: "evt-s4-h",
      ordinal: 0,
      author_kind: "human",
      text: "人类消息",
    });
    const evUnknown = makeEvent({
      event_id: "evt-s4-u",
      ordinal: 1,
      author_kind: "unknown",
      text: "<t3_code_instructions>未知附加</t3_code_instructions>\n未知正文",
      total_chars: 52,
      own_words: {
        parts: [
          { type: "added", kind: "t3", chars: 47 },
          { type: "text", text: "未知正文", char_start: 48, char_end: 52, hidden_chars: false },
        ],
        truncated: false,
      },
    });
    const session = makeSession({
      session_id: "silt-ses-s4",
      title: "保留手动选择会话",
      event_count: 2,
      human_count: 1,
    });

    const transport = createFakeTransport({
      listSessions: async () => ({ items: [session], total: 1, next_cursor: null }),
      sessionEvents: async (input) => ({
        outcome: "found",
        detail: {
          items: input.only_human ? [evHuman] : [evHuman, evUnknown],
          total: 2,
          human_total: 1,
          has_before: false,
          has_after: false,
          hidden_chars: false,
        },
      }),
      sessionMemories: async () => ({
        outcome: "found",
        detail: { items: [], total: 0, pending_total: 0, next_cursor: null },
      }),
    });

    const user = userEvent.setup();
    render(<App transport={transport} initialOptions={{ initialPage: "conversations" }} />);

    const unkRow = await screen.findByTestId("conv-msg-evt-s4-u");
    await user.click(
      within(unkRow).getByRole("button", { name: "T3 Code 附加的说明 47 字，已收起" }),
    );
    expect(within(unkRow).getByRole("button", { name: "只看原话" })).toBeInTheDocument();

    const onlyHumanBox = screen.getByRole("checkbox", { name: "只看我说的" });
    await user.click(onlyHumanBox);
    await waitFor(() => expect(screen.queryByTestId("conv-msg-evt-s4-u")).toBeNull());
    await user.click(onlyHumanBox);

    const unkRowBack = await screen.findByTestId("conv-msg-evt-s4-u");
    expect(within(unkRowBack).getByRole("button", { name: "只看原话" })).toBeInTheDocument();

    await user.click(screen.getByRole("button", { name: /保留手动选择会话/ }));
    const unkRowReopen = await screen.findByTestId("conv-msg-evt-s4-u");
    expect(within(unkRowReopen).getByRole("button", { name: "只看原话" })).toBeInTheDocument();
  });

  it("Suggestion 5: immediately drops searchFocusContext when event_not_in_session happens on jump (§15.5)", async () => {
    const ev = makeEvent({
      event_id: "evt-s5-race",
      text: "<t3_code_instructions>WRAPPER_TOKEN</t3_code_instructions>\n自己的原话",
      total_chars: 64,
      own_words: {
        parts: [
          { type: "added", kind: "t3", chars: 58 },
          { type: "text", text: "自己的原话", char_start: 59, char_end: 64, hidden_chars: false },
        ],
        truncated: false,
      },
    });
    const session = makeSession({ session_id: "silt-ses-s5" });

    const transport = createFakeTransport({
      search: async () => ({
        hits: [
          {
            kind: "event",
            detail: {
              event_id: ev.event_id,
              sessions: [
                {
                  session_id: session.session_id,
                  provider: session.provider,
                  native_session_id: session.native_session_id,
                  project_id: session.project_id,
                  ordinal: 0,
                  session_title: session.title,
                  session_title_source: "native",
                  hidden_chars: false,
                },
              ],
              role: "user",
              author_kind: "human",
              occurred_at: ev.occurred_at,
              recorded_at: NOW - 100_000,
              snippet: "<t3_code_instructions>WRAPPER_TOKEN</t3_code_instructions>",
              char_start: 0,
              char_end: 58,
              highlights: [{ char_start: 22, char_end: 35 }],
              snippet_hidden_chars: false,
              hidden_chars: false,
            },
          },
        ],
        match_quality: "strong",
        next_cursor: null,
        semantic_mode: "disabled",
        index_lagging: false,
        index_lag: 0,
      }),
      listSessions: async () => ({ items: [session], total: 1, next_cursor: null }),
      sessionEvents: async (input) => {
        if (input.position.kind === "around") {
          return { outcome: "event_not_in_session" };
        }
        return {
          outcome: "found",
          detail: {
            items: [ev],
            total: 1,
            human_total: 1,
            has_before: false,
            has_after: false,
            hidden_chars: false,
          },
        };
      },
      sessionMemories: async () => ({
        outcome: "found",
        detail: { items: [], total: 0, pending_total: 0, next_cursor: null },
      }),
    });

    const user = userEvent.setup();
    render(
      <App
        transport={transport}
        initialOptions={{ initialPage: "search", initialSearchQuery: "WRAPPER_TOKEN" }}
      />,
    );
    await user.click(await screen.findByRole("button", { name: /WRAPPER_TOKEN/ }));

    const row = await screen.findByTestId("conv-msg-evt-s5-race");
    expect(within(row).queryByRole("button", { name: "只看原话" })).toBeNull();
    expect(within(row).getByText("自己的原话")).toBeInTheDocument();
  });

  it("Blocker 2 (multi-slice): seeks past chunk-0 pasted duplicate and highlights boundary-crossing span at most once (§15.5)", async () => {
    const dup = "导出文件固定用 UTF-8。";
    const pastedPrefix = `<pasted_content>${dup}</pasted_content>` + "甲".repeat(3900);
    const padToBoundary = "乙".repeat(3995 - Array.from(pastedPrefix).length);
    const fullRaw = `${pastedPrefix}${padToBoundary}${dup}结尾说明`;
    const rawChars = Array.from(fullRaw);
    const realStart = 3995;
    const realEnd = realStart + Array.from(dup).length;

    const ev = makeEvent({
      event_id: "evt-b2-boundary",
      text: rawChars.slice(0, 4000).join(""),
      text_from: 0,
      total_chars: rawChars.length,
      next_text_from: 4000,
      own_words: null,
    });
    const mem = makeMatchedMemory("evt-b2-boundary", dup, "mem-b2-boundary");
    mem.evidence[0]!.evidence.span = { char_start: realStart, char_end: realEnd };

    let contextCalls = 0;
    const transport = createFakeTransport({
      listSessions: async () => ({
        items: [makeSession({ memory_count: 1, pending_count: 1 })],
        total: 1,
        next_cursor: null,
      }),
      sessionEvents: async () => ({
        outcome: "found",
        detail: {
          items: [ev],
          total: 1,
          human_total: 1,
          has_before: false,
          has_after: false,
          hidden_chars: false,
        },
      }),
      sessionMemories: async () => ({
        outcome: "found",
        detail: { items: [mem], total: 1, pending_total: 1, next_cursor: null },
      }),
      eventContext: async (input) => {
        contextCalls += 1;
        const start = input.text_from ?? 0;
        const end = Math.min(rawChars.length, start + 4000);
        return {
          outcome: "found",
          detail: {
            session_id: "silt-ses-ow",
            provider: "claude_code",
            native_session_id: "nat-ow",
            project_id: "proj-1",
            before: [],
            event: {
              event_id: ev.event_id,
              ordinal: 0,
              role: "user",
              author_kind: "human",
              occurred_at: ev.occurred_at,
              text: rawChars.slice(start, end).join(""),
              text_from: start,
              total_chars: rawChars.length,
              next_text_from: end < rawChars.length ? end : null,
              hidden_chars: false,
            },
            after: [],
            hidden_chars: false,
          },
        };
      },
    });

    render(<App transport={transport} initialOptions={{ initialPage: "conversations" }} />);
    const row = await screen.findByTestId("conv-msg-evt-b2-boundary");

    // Must NOT stop at chunk 0's pasted duplicate; must fetch overlapping slice covering [3995, 4009)
    // and highlight strictly ONCE in the second slice!
    await waitFor(() => {
      expect(contextCalls).toBeGreaterThanOrEqual(1);
      const marks = row.querySelectorAll("mark.quote-mark");
      expect(marks).toHaveLength(1);
      expect(marks[0]!.textContent).toBe(dup);
    });
    const paras = row.querySelectorAll("p.conv-msg-text");
    expect(paras.length).toBeGreaterThanOrEqual(2);
    expect(paras[0]!.querySelector("mark.quote-mark")).toBeNull();
    expect(paras[1]!.querySelector("mark.quote-mark")?.textContent).toBe(dup);
  });

  it("Blocker 2 (spanless): refuses to guess when a spanless quote appears in both own_words and loaded pasted text (§15.5)", async () => {
    const dup = "导出统一用 UTF-8。";
    const pasted = `<pasted_content>${dup}</pasted_content>`;
    const raw = `${pasted}\n${dup}`;
    const pastedLen = Array.from(pasted).length;
    const ownStart = pastedLen + 1;
    const ownEnd = ownStart + Array.from(dup).length;

    const ev = makeEvent({
      event_id: "evt-spanless-ambig",
      text: raw,
      total_chars: Array.from(raw).length,
      own_words: {
        parts: [
          { type: "added", kind: "pasted", chars: pastedLen },
          { type: "text", text: dup, char_start: ownStart, char_end: ownEnd, hidden_chars: false },
        ],
        truncated: false,
      },
    });
    const mem = makeMatchedMemory("evt-spanless-ambig", dup, "mem-spanless-ambig");
    mem.evidence[0]!.evidence.span = null;

    const transport = createFakeTransport({
      listSessions: async () => ({
        items: [makeSession({ memory_count: 1, pending_count: 1 })],
        total: 1,
        next_cursor: null,
      }),
      sessionEvents: async () => ({
        outcome: "found",
        detail: {
          items: [ev],
          total: 1,
          human_total: 1,
          has_before: false,
          has_after: false,
          hidden_chars: false,
        },
      }),
      sessionMemories: async () => ({
        outcome: "found",
        detail: { items: [mem], total: 1, pending_total: 1, next_cursor: null },
      }),
    });

    const user = userEvent.setup();
    render(<App transport={transport} initialOptions={{ initialPage: "conversations" }} />);

    const row = await screen.findByTestId("conv-msg-evt-spanless-ambig");
    // Ambiguous across loaded raw text -> no mark in own_words view, and still tied/linked.
    expect(row.getAttribute("data-tied")).toBe("true");
    expect(row.querySelectorAll("mark.quote-mark")).toHaveLength(0);

    // Expanding to full raw also refuses to highlight either duplicate.
    await user.click(within(row).getByRole("button", { name: /粘贴的内容/ }));
    expect(row.querySelectorAll("mark.quote-mark")).toHaveLength(0);
  });

  it("Suggestion 5 (session_not_found): immediately drops searchFocusContext when target session is missing (§15.5)", async () => {
    const t3 = "<t3_code_instructions>GONE_SES_TOKEN</t3_code_instructions>";
    const own = "会话消失后的原话";
    const fullRaw = `${t3}\n${own}`;
    const t3Len = Array.from(t3).length;
    const ownStart = t3Len + 1;
    const ownEnd = ownStart + Array.from(own).length;
    const hitStart = Array.from("<t3_code_instructions>").length;
    const hitEnd = hitStart + "GONE_SES_TOKEN".length;

    let sessionGone = true;
    const ev = makeEvent({
      event_id: "evt-s5-gone",
      text: fullRaw,
      total_chars: Array.from(fullRaw).length,
      own_words: {
        parts: [
          { type: "added", kind: "t3", chars: t3Len },
          { type: "text", text: own, char_start: ownStart, char_end: ownEnd, hidden_chars: false },
        ],
        truncated: false,
      },
    });

    const session = makeSession({ session_id: "silt-ses-ow", title: "测试会话" });
    const transport = createFakeTransport({
      search: async () => ({
        hits: [
          {
            kind: "event",
            detail: {
              event_id: ev.event_id,
              sessions: [
                {
                  session_id: session.session_id,
                  provider: session.provider,
                  native_session_id: session.native_session_id,
                  project_id: session.project_id,
                  ordinal: 0,
                  session_title: session.title,
                  session_title_source: "native",
                  hidden_chars: false,
                },
              ],
              role: "user",
              author_kind: "human",
              occurred_at: ev.occurred_at,
              recorded_at: NOW - 100_000,
              snippet: t3,
              char_start: 0,
              char_end: t3Len,
              highlights: [{ char_start: hitStart, char_end: hitEnd }],
              snippet_hidden_chars: false,
              hidden_chars: false,
            },
          },
        ],
        match_quality: "strong",
        next_cursor: null,
        semantic_mode: "disabled",
        index_lagging: false,
        index_lag: 0,
      }),
      listSessions: async () => ({
        items: [session],
        total: 1,
        next_cursor: null,
      }),
      sessionEvents: async () => {
        if (sessionGone) {
          return { outcome: "session_not_found" as const };
        }
        return {
          outcome: "found" as const,
          detail: {
            items: [ev],
            total: 1,
            human_total: 1,
            has_before: false,
            has_after: false,
            hidden_chars: false,
          },
        };
      },
      sessionMemories: async () => ({
        outcome: "found" as const,
        detail: { items: [], total: 0, pending_total: 0, next_cursor: null },
      }),
    });

    const user = userEvent.setup();
    render(
      <App
        transport={transport}
        initialOptions={{ initialPage: "search", initialSearchQuery: "GONE_SES_TOKEN" }}
      />,
    );
    await user.click(await screen.findByRole("button", { name: /GONE_SES_TOKEN/ }));
    expect(await screen.findByText("这条对话已不存在或已删除。")).toBeInTheDocument();

    // If the session is clicked afterwards (without a search jump), stale searchFocusContext must NOT remain!
    sessionGone = false;
    await user.click(screen.getByRole("button", { name: /测试会话/ }));
    const row = await screen.findByTestId("conv-msg-evt-s5-gone");
    expect(within(row).queryByRole("button", { name: "只看原话" })).toBeNull();
    expect(within(row).getByText(own)).toBeInTheDocument();
  });

  it("Re-review #2 (§15.6.1): pasted copy + double-spaced user sentence + ZWC at char 4041 never highlights pasted block", async () => {
    const pastedSentence = "以后统一使用 UTF-8。";
    const userSentence = "以后统一使用  UTF-8。"; // two spaces -> does NOT match single-space evidence!
    const pastedBlock = `<pasted_content>${pastedSentence}</pasted_content>`;
    const chunk0Prefix = `${pastedBlock}\n${userSentence}\n`;
    const chunk0Pad = "文".repeat(4000 - Array.from(chunk0Prefix).length);
    const chunk0 = `${chunk0Prefix}${chunk0Pad}`;
    const tailClean = "补充四十字符" + "甲".repeat(35) + "零宽字符在此后" + "乙".repeat(30);
    const userStart = Array.from(pastedBlock).length + 1;
    const userEnd = userStart + Array.from(userSentence).length;

    // Raw chunk 0 is 100% clean (`text_hidden_chars: false`), while char 4041 in `own_words`
    // had a zero-width char stripped (`hidden_chars: true` on the total event & on part[2]).
    const ev = makeEvent({
      event_id: "evt-rr2-zwc4041",
      text: chunk0,
      text_from: 0,
      total_chars: 4000 + Array.from(tailClean).length + 1,
      next_text_from: 4000,
      text_hidden_chars: false,
      hidden_chars: true,
      own_words: {
        parts: [
          { type: "added", kind: "pasted", chars: Array.from(pastedBlock).length },
          {
            type: "text",
            text: userSentence,
            char_start: userStart,
            char_end: userEnd,
            hidden_chars: false,
          },
          {
            type: "text",
            text: tailClean,
            char_start: 4000,
            char_end: 4000 + Array.from(tailClean).length + 1,
            hidden_chars: true,
          },
        ],
        truncated: false,
      },
    });

    const mem = makeMatchedMemory("evt-rr2-zwc4041", pastedSentence, "mem-rr2-zwc");
    mem.evidence[0]!.evidence.span = { char_start: userStart, char_end: userEnd };

    const transport = createFakeTransport({
      listSessions: async () => ({
        items: [makeSession({ memory_count: 1, pending_count: 1 })],
        total: 1,
        next_cursor: null,
      }),
      sessionEvents: async () => ({
        outcome: "found",
        detail: {
          items: [ev],
          total: 1,
          human_total: 1,
          has_before: false,
          has_after: false,
          hidden_chars: true,
        },
      }),
      sessionMemories: async () => ({
        outcome: "found",
        detail: { items: [mem], total: 1, pending_total: 1, next_cursor: null },
      }),
    });

    const user = userEvent.setup();
    render(<App transport={transport} initialOptions={{ initialPage: "conversations" }} />);

    const row = await screen.findByTestId("conv-msg-evt-rr2-zwc4041");
    // In own-words view: user sentence has two spaces -> does NOT highlight.
    expect(row.querySelectorAll("mark.quote-mark")).toHaveLength(0);

    // Expand to full raw: chunk 0 is clean (`text_hidden_chars: false`), so exact offset check at
    // `span` sees double-space !== single-space and MUST NOT fall back to highlighting the pasted copy!
    const pastedBtn = within(row).queryByRole("button", { name: /粘贴的内容/ });
    if (pastedBtn) {
      await user.click(pastedBtn);
    }
    expect(row.querySelectorAll("mark.quote-mark")).toHaveLength(0);
  });

  it("Re-review #3 (§15.6.2): 25k plain message with two cards [3990,4008) and [4115,4122) keeps first card highlighted regardless of read order", async () => {
    const q1 = "第一张卡片跨界依据一二三四五六七八九"; // 18 chars -> [3990, 4008)
    const q2 = "第二卡片依据七"; // 7 chars -> [4115, 4122)
    expect(Array.from(q1)).toHaveLength(18);
    expect(Array.from(q2)).toHaveLength(7);

    const rawChars = Array.from(
      "甲".repeat(3990) + q1 + "乙".repeat(4115 - 4008) + q2 + "丙".repeat(25000 - 4122),
    );
    expect(rawChars).toHaveLength(25000);

    for (const order of ["card1-first", "card2-first"] as const) {
      const ev = makeEvent({
        event_id: "evt-rr3-25k",
        text: rawChars.slice(0, 4000).join(""),
        text_from: 0,
        total_chars: rawChars.length,
        next_text_from: 4000,
        own_words: null,
      });

      const mem1 = makeMatchedMemory("evt-rr3-25k", q1, "mem-rr3-1");
      mem1.evidence[0]!.evidence.span = { char_start: 3990, char_end: 4008 };
      const mem2 = makeMatchedMemory("evt-rr3-25k", q2, "mem-rr3-2");
      mem2.evidence[0]!.evidence.span = { char_start: 4115, char_end: 4122 };
      mem2.pending = null; // keep mem1 as the active pending card highlighted on the message

      type CtxResult = Awaited<ReturnType<DesktopTransport["eventContext"]>>;
      const pendingCalls: Array<{
        textFrom: number;
        resolve: (v: CtxResult) => void;
      }> = [];

      const makeSliceRes = (start: number): CtxResult => {
        const end = Math.min(rawChars.length, start + 4000);
        return {
          outcome: "found",
          detail: {
            session_id: "silt-ses-ow",
            provider: "claude_code",
            native_session_id: "nat-ow",
            project_id: "proj-1",
            before: [],
            event: {
              event_id: ev.event_id,
              ordinal: 0,
              role: "user",
              author_kind: "human",
              occurred_at: ev.occurred_at,
              text: rawChars.slice(start, end).join(""),
              text_from: start,
              total_chars: rawChars.length,
              next_text_from: end < rawChars.length ? end : null,
              hidden_chars: false,
            },
            after: [],
            hidden_chars: false,
          },
        };
      };

      const transport = createFakeTransport({
        listSessions: async () => ({
          items: [makeSession({ memory_count: 2, pending_count: 1 })],
          total: 1,
          next_cursor: null,
        }),
        sessionEvents: async () => ({
          outcome: "found",
          detail: {
            items: [ev],
            total: 1,
            human_total: 1,
            has_before: false,
            has_after: false,
            hidden_chars: false,
          },
        }),
        sessionMemories: async () => ({
          outcome: "found",
          detail: { items: [mem1, mem2], total: 2, pending_total: 1, next_cursor: null },
        }),
        eventContext: (input) =>
          new Promise<CtxResult>((resolve) => {
            pendingCalls.push({ textFrom: input.text_from ?? 0, resolve });
          }),
      });

      const view = render(
        <App transport={transport} initialOptions={{ initialPage: "conversations" }} />,
      );
      const row = await screen.findByTestId("conv-msg-evt-rr3-25k");

      await waitFor(() => expect(pendingCalls.length).toBeGreaterThanOrEqual(2));
      const c1 = pendingCalls[0]!;
      const c2 = pendingCalls[1]!;

      if (order === "card1-first") {
        c1.resolve(makeSliceRes(c1.textFrom));
        await waitFor(() => {
          const text = Array.from(row.querySelectorAll("mark.quote-mark"))
            .map((m) => m.textContent)
            .join("");
          expect(text).toBe(q1);
        });
        c2.resolve(makeSliceRes(c2.textFrom));
      } else {
        c2.resolve(makeSliceRes(c2.textFrom));
        c1.resolve(makeSliceRes(c1.textFrom));
      }

      // After BOTH slices have merged (splitting [3990, 4008) across slice boundaries!),
      // Card 1's highlighted text MUST remain intact and equal `q1` verbatim!
      await waitFor(() => {
        const marks = Array.from(row.querySelectorAll("mark.quote-mark"));
        expect(marks.length).toBeGreaterThanOrEqual(1);
        expect(marks.map((m) => m.textContent).join("")).toBe(q1);
      });

      view.unmount();
    }
  });

  it("Re-review #4 (§15.6.3): re-clicking the same session, toggling 只看我说的, or paging away and back re-seeks and restores highlight at char 6000", async () => {
    const quote = "第六千字处的持久化依据说明";
    const rawChars = Array.from(
      "甲".repeat(6000) + quote + "乙".repeat(2000),
    );
    const qStart = 6000;
    const qEnd = qStart + Array.from(quote).length;

    const agentEv = makeEvent({
      event_id: "evt-rr4-agent6k",
      ordinal: 0,
      role: "assistant",
      author_kind: "agent",
      text: rawChars.slice(0, 4000).join(""),
      text_from: 0,
      total_chars: rawChars.length,
      next_text_from: 4000,
      own_words: null,
    });
    const humanEv = makeEvent({
      event_id: "evt-rr4-human",
      ordinal: 1,
      role: "user",
      author_kind: "human",
      text: "收到，请继续。",
      text_from: 0,
      total_chars: 7,
      next_text_from: null,
      own_words: null,
    });
    const laterEv = makeEvent({
      event_id: "evt-rr4-later",
      ordinal: 100,
      role: "user",
      author_kind: "human",
      text: "远端分页窗口里的消息。",
      text_from: 0,
      total_chars: 11,
      next_text_from: null,
      own_words: null,
    });

    const mem = makeMatchedMemory("evt-rr4-agent6k", quote, "mem-rr4-6k");
    mem.evidence[0]!.evidence.span = { char_start: qStart, char_end: qEnd };
    const memLater = makeMatchedMemory("evt-rr4-later", "远端分页窗口里的消息。", "mem-rr4-later");
    memLater.memory.title = "远端分页记忆";
    memLater.pending!.head_title = "远端分页记忆";
    memLater.placement = { event_id: "evt-rr4-later", ordinal: 100 };
    memLater.evidence[0]!.evidence.span = { char_start: 0, char_end: 11 };

    const session = makeSession({
      session_id: "ses-rr4",
      title: "重开会话复现",
      memory_count: 2,
      pending_count: 2,
    });

    let ctxCalls = 0;
    const transport = createFakeTransport({
      listSessions: async () => ({ items: [session], total: 1, next_cursor: null }),
      sessionEvents: async (input) => {
        if (input.position.kind === "around" && input.position.event_id === "evt-rr4-later") {
          return {
            outcome: "found",
            detail: {
              items: [laterEv],
              total: 3,
              human_total: 2,
              has_before: true,
              has_after: false,
              hidden_chars: false,
            },
          };
        }
        return {
          outcome: "found",
          detail: {
            items: input.only_human ? [humanEv] : [agentEv, humanEv],
            total: 3,
            human_total: 2,
            has_before: false,
            has_after: true,
            hidden_chars: false,
          },
        };
      },
      sessionMemories: async () => ({
        outcome: "found",
        detail: { items: [mem, memLater], total: 2, pending_total: 2, next_cursor: null },
      }),
      eventContext: async (input) => {
        ctxCalls += 1;
        const start = input.text_from ?? 0;
        const end = Math.min(rawChars.length, start + 4000);
        return {
          outcome: "found",
          detail: {
            session_id: session.session_id,
            provider: session.provider,
            native_session_id: session.native_session_id,
            project_id: session.project_id,
            before: [],
            event: {
              event_id: agentEv.event_id,
              ordinal: 0,
              role: "assistant",
              author_kind: "agent",
              occurred_at: agentEv.occurred_at,
              text: rawChars.slice(start, end).join(""),
              text_from: start,
              total_chars: rawChars.length,
              next_text_from: end < rawChars.length ? end : null,
              hidden_chars: false,
            },
            after: [],
            hidden_chars: false,
          },
        };
      },
    });

    const user = userEvent.setup();
    render(<App transport={transport} initialOptions={{ initialPage: "conversations" }} />);

    // 1. Initial load auto-seeks char 6000 and highlights it.
    await waitFor(() => {
      const row = screen.getByTestId("conv-msg-evt-rr4-agent6k");
      expect(row.querySelector("mark.quote-mark")?.textContent).toBe(quote);
    });
    const callsAfterInit = ctxCalls;

    // 2. Click the SAME session row in the left sidebar -> slices reset -> MUST re-seek and highlight!
    await user.click(screen.getByRole("button", { name: /重开会话复现/ }));
    await waitFor(() => {
      expect(ctxCalls).toBeGreaterThan(callsAfterInit);
      const row = screen.getByTestId("conv-msg-evt-rr4-agent6k");
      expect(row.querySelector("mark.quote-mark")?.textContent).toBe(quote);
    });
    const callsAfterReopen = ctxCalls;

    // 3. Toggle 只看我说的 ON (removes agentEv & its slices) then OFF (agentEv returns without slices) -> MUST re-seek!
    const onlyHumanBox = screen.getByRole("checkbox", { name: "只看我说的" });
    await user.click(onlyHumanBox);
    await waitFor(() => expect(screen.queryByTestId("conv-msg-evt-rr4-agent6k")).toBeNull());

    await user.click(onlyHumanBox);
    await waitFor(() => {
      expect(ctxCalls).toBeGreaterThan(callsAfterReopen);
      const row = screen.getByTestId("conv-msg-evt-rr4-agent6k");
      expect(row.querySelector("mark.quote-mark")?.textContent).toBe(quote);
    });
    const callsAfterFilter = ctxCalls;

    // 4. Page away to a distant window (removing agentEv & its slices) then jump back -> MUST re-seek!
    await user.click(screen.getByRole("button", { name: "下一条待审" }));
    await waitFor(() => {
      expect(screen.queryByTestId("conv-msg-evt-rr4-agent6k")).toBeNull();
      expect(screen.getByTestId("conv-msg-evt-rr4-later")).toBeInTheDocument();
    });
    await user.click(screen.getByRole("button", { name: "上一条待审" }));
    await waitFor(() => {
      expect(ctxCalls).toBeGreaterThan(callsAfterFilter);
      const row = screen.getByTestId("conv-msg-evt-rr4-agent6k");
      expect(row.querySelector("mark.quote-mark")?.textContent).toBe(quote);
    });
  });

  it("Re-review #5 (§15.6.2 & §15.6.3): seeks spanless quote past char 9000 behind 5000-char tool prefix and counts boundary-crossing duplicate as 2", async () => {
    // Part A: 5000-char tool prefix + 5000-char user text (own_words truncated at 4000 -> [5000, 9000)),
    // unique evidence at char 9100 with `span: null` -> MUST seek and highlight!
    const toolPrefix = "<tool_context>" + "工".repeat(5000 - 29) + "</tool_context>";
    expect(Array.from(toolPrefix)).toHaveLength(5000);
    const quote9k = "第九千一百字的唯一无区间依据";
    const ownPart = "话".repeat(4100) + quote9k + "尾".repeat(900 - Array.from(quote9k).length);
    const rawCharsA = Array.from(toolPrefix + ownPart);
    expect(rawCharsA).toHaveLength(10000);

    const evA = makeEvent({
      event_id: "evt-rr5-9k",
      text: rawCharsA.slice(0, 4000).join(""),
      text_from: 0,
      total_chars: rawCharsA.length,
      next_text_from: 4000,
      own_words: {
        parts: [
          { type: "added", kind: "tool", chars: 5000 },
          {
            type: "text",
            text: rawCharsA.slice(5000, 9000).join(""),
            char_start: 5000,
            char_end: 9000,
            hidden_chars: false,
          },
        ],
        truncated: true,
      },
    });
    const memA = makeMatchedMemory("evt-rr5-9k", quote9k, "mem-rr5-9k");
    memA.evidence[0]!.evidence.span = null;

    let ctxCallsA = 0;
    const transportA = createFakeTransport({
      listSessions: async () => ({
        items: [makeSession({ memory_count: 1, pending_count: 1 })],
        total: 1,
        next_cursor: null,
      }),
      sessionEvents: async () => ({
        outcome: "found",
        detail: {
          items: [evA],
          total: 1,
          human_total: 1,
          has_before: false,
          has_after: false,
          hidden_chars: false,
        },
      }),
      sessionMemories: async () => ({
        outcome: "found",
        detail: { items: [memA], total: 1, pending_total: 1, next_cursor: null },
      }),
      eventContext: async (input) => {
        ctxCallsA += 1;
        const start = input.text_from ?? 0;
        const end = Math.min(rawCharsA.length, start + 4000);
        return {
          outcome: "found",
          detail: {
            session_id: "silt-ses-ow",
            provider: "claude_code",
            native_session_id: "nat-ow",
            project_id: "proj-1",
            before: [],
            event: {
              event_id: evA.event_id,
              ordinal: 0,
              role: "user",
              author_kind: "human",
              occurred_at: evA.occurred_at,
              text: rawCharsA.slice(start, end).join(""),
              text_from: start,
              total_chars: rawCharsA.length,
              next_text_from: end < rawCharsA.length ? end : null,
              hidden_chars: false,
            },
            after: [],
            hidden_chars: false,
          },
        };
      },
    });

    const viewA = render(
      <App transport={transportA} initialOptions={{ initialPage: "conversations" }} />,
    );
    await waitFor(() => {
      expect(ctxCallsA).toBeGreaterThanOrEqual(1);
      const row = screen.getByTestId("conv-msg-evt-rr5-9k");
      expect(row.querySelector("mark.quote-mark")?.textContent).toBe(quote9k);
    });
    viewA.unmount();

    // Part B: Spanless quote appears twice — once inside [0, 4000) and a SECOND time crossing
    // the 4000-char boundary [3995, 4005). Once [4000, 8000) is loaded, joined run sees 2
    // occurrences -> MUST NOT highlight!
    const dup = "固定用 UTF-8。"; // 10 chars
    const rawCharsB = Array.from(
      "头".repeat(100) +
        dup +
        "中".repeat(3995 - 100 - Array.from(dup).length) +
        dup +
        "尾".repeat(3995),
    );
    const evB = makeEvent({
      event_id: "evt-rr5-dup4k",
      text: rawCharsB.slice(0, 4000).join(""),
      text_from: 0,
      total_chars: rawCharsB.length,
      next_text_from: 4000,
      own_words: null,
    });
    const memB = makeMatchedMemory("evt-rr5-dup4k", dup, "mem-rr5-dup4k");
    memB.evidence[0]!.evidence.span = null;

    const transportB = createFakeTransport({
      listSessions: async () => ({
        items: [makeSession({ memory_count: 1, pending_count: 1 })],
        total: 1,
        next_cursor: null,
      }),
      sessionEvents: async () => ({
        outcome: "found",
        detail: {
          items: [evB],
          total: 1,
          human_total: 1,
          has_before: false,
          has_after: false,
          hidden_chars: false,
        },
      }),
      sessionMemories: async () => ({
        outcome: "found",
        detail: { items: [memB], total: 1, pending_total: 1, next_cursor: null },
      }),
      eventContext: async (input) => {
        const start = input.text_from ?? 0;
        const end = Math.min(rawCharsB.length, start + 4000);
        return {
          outcome: "found",
          detail: {
            session_id: "silt-ses-ow",
            provider: "claude_code",
            native_session_id: "nat-ow",
            project_id: "proj-1",
            before: [],
            event: {
              event_id: evB.event_id,
              ordinal: 0,
              role: "user",
              author_kind: "human",
              occurred_at: evB.occurred_at,
              text: rawCharsB.slice(start, end).join(""),
              text_from: start,
              total_chars: rawCharsB.length,
              next_text_from: end < rawCharsB.length ? end : null,
              hidden_chars: false,
            },
            after: [],
            hidden_chars: false,
          },
        };
      },
    });

    const user = userEvent.setup();
    const viewB = render(
      <App transport={transportB} initialOptions={{ initialPage: "conversations" }} />,
    );
    const rowB = await screen.findByTestId("conv-msg-evt-rr5-dup4k");
    // Load the rest past char 4000 so both occurrences are now contiguous in memory!
    await user.click(within(rowB).getByRole("button", { name: /继续显示/ }));
    await waitFor(() => {
      expect(within(rowB).queryByRole("button", { name: /继续显示/ })).toBeNull();
    });
    expect(rowB.querySelectorAll("mark.quote-mark")).toHaveLength(0);
    viewB.unmount();
  });

  it("Re-review #6 (§15.6.1): clean search snippet inside own_words stays collapsed even when session title has hidden_chars", async () => {
    const t3 = "<t3_code_instructions>工具说明</t3_code_instructions>";
    const own = "把日志统一改成 JSONL 格式。";
    const fullRaw = `${t3}\n${own}`;
    const t3Len = Array.from(t3).length;
    const ownStart = t3Len + 1;
    const ownEnd = ownStart + Array.from(own).length;
    const kwStart = Array.from("把日志统一改成 ").length;
    const kwEnd = kwStart + "JSONL".length;

    const session = makeSession({
      session_id: "ses-rr6",
      title: "带隐藏字符的标题",
      hidden_chars: true,
    });
    const ev = makeEvent({
      event_id: "evt-rr6",
      text: fullRaw,
      total_chars: Array.from(fullRaw).length,
      own_words: {
        parts: [
          { type: "added", kind: "t3", chars: t3Len },
          { type: "text", text: own, char_start: ownStart, char_end: ownEnd, hidden_chars: false },
        ],
        truncated: false,
      },
    });

    const hitDetail = {
      event_id: ev.event_id,
      sessions: [
        {
          session_id: session.session_id,
          provider: session.provider,
          native_session_id: session.native_session_id,
          project_id: session.project_id,
          ordinal: 0,
          session_title: session.title,
          session_title_source: "native" as const,
          hidden_chars: true,
        },
      ],
      role: "user" as const,
      author_kind: "human" as const,
      occurred_at: ev.occurred_at,
      recorded_at: NOW - 100_000,
      snippet: own,
      char_start: ownStart,
      char_end: ownEnd,
      highlights: [{ char_start: kwStart, char_end: kwEnd }],
      snippet_hidden_chars: false,
      hidden_chars: true, // dirty ONLY because session title had zero-width char!
    };

    const transport = createFakeTransport({
      search: async () => ({
        hits: [{ kind: "event", detail: hitDetail }],
        match_quality: "strong",
        next_cursor: null,
        semantic_mode: "disabled",
        index_lagging: false,
        index_lag: 0,
      }),
      listSessions: async () => ({ items: [session], total: 1, next_cursor: null }),
      sessionEvents: async () => ({
        outcome: "found",
        detail: {
          items: [ev],
          total: 1,
          human_total: 1,
          has_before: false,
          has_after: false,
          hidden_chars: false,
        },
      }),
      sessionMemories: async () => ({
        outcome: "found",
        detail: { items: [], total: 0, pending_total: 0, next_cursor: null },
      }),
    });

    const user = userEvent.setup();
    render(
      <App
        transport={transport}
        initialOptions={{ initialPage: "search", initialSearchQuery: "JSONL" }}
      />,
    );
    await user.click(await screen.findByRole("button", { name: /JSONL/ }));

    const row = await screen.findByTestId("conv-msg-evt-rr6");
    expect(row.getAttribute("data-own-words-view")).toBe("own");
    expect(within(row).queryByRole("button", { name: "只看原话" })).toBeNull();
  });

  it("Re-review #7 (§15.6.5): preserves manual expand on surviving message in already text_purged session across 只看我说的, reopen, and background refresh", async () => {
    const t3 = "<t3_code_instructions>旧提示词内容</t3_code_instructions>";
    const own = "幸存消息自己的话";
    const fullRaw = `${t3}\n${own}`;
    const t3Len = Array.from(t3).length;
    const ownStart = t3Len + 1;
    const ownEnd = ownStart + Array.from(own).length;

    const survivor = makeEvent({
      event_id: "evt-rr7-survivor",
      ordinal: 1,
      text: fullRaw,
      total_chars: Array.from(fullRaw).length,
      own_words: {
        parts: [
          { type: "added", kind: "t3", chars: t3Len },
          { type: "text", text: own, char_start: ownStart, char_end: ownEnd, hidden_chars: false },
        ],
        truncated: false,
      },
    });
    const purgedEv = makeEvent({
      event_id: "evt-rr7-purged",
      ordinal: 0,
      role: "assistant",
      author_kind: "agent",
      text: "[已清理]",
      total_chars: 5,
      own_words: null,
    });

    let seq = 20;
    const session = makeSession({
      session_id: "ses-rr7-purged",
      title: "历史清理过的会话",
      text_purged: true,
    });

    const transport = createFakeTransport({
      daemonStatus: async () => makeDaemonStatus({ latest_seq: seq }),
      listSessions: async () => ({ items: [session], total: 1, next_cursor: null }),
      sessionEvents: async (input) => ({
        outcome: "found",
        detail: {
          items: input.only_human ? [survivor] : [purgedEv, survivor],
          total: 2,
          human_total: 1,
          has_before: false,
          has_after: false,
          hidden_chars: false,
        },
      }),
      sessionMemories: async () => ({
        outcome: "found",
        detail: { items: [], total: 0, pending_total: 0, next_cursor: null },
      }),
    });

    const user = userEvent.setup();
    render(<App transport={transport} initialOptions={{ initialPage: "conversations" }} />);

    // Manually expand surviving message.
    const row = await screen.findByTestId("conv-msg-evt-rr7-survivor");
    await user.click(within(row).getByRole("button", { name: /T3 Code 附加的说明/ }));
    expect(within(row).getByRole("button", { name: "只看原话" })).toBeInTheDocument();

    // 1. Toggle 只看我说的 ON then OFF -> MUST preserve manual expand!
    const onlyHuman = screen.getByRole("checkbox", { name: "只看我说的" });
    await user.click(onlyHuman);
    await waitFor(() =>
      expect(
        within(screen.getByTestId("conv-msg-evt-rr7-survivor")).getByRole("button", {
          name: "只看原话",
        }),
      ).toBeInTheDocument(),
    );
    await user.click(onlyHuman);
    await waitFor(() =>
      expect(
        within(screen.getByTestId("conv-msg-evt-rr7-survivor")).getByRole("button", {
          name: "只看原话",
        }),
      ).toBeInTheDocument(),
    );

    // 2. Click same session in sidebar -> MUST preserve manual expand!
    await user.click(screen.getByRole("button", { name: /历史清理过的会话/ }));
    await waitFor(() =>
      expect(
        within(screen.getByTestId("conv-msg-evt-rr7-survivor")).getByRole("button", {
          name: "只看原话",
        }),
      ).toBeInTheDocument(),
    );

    // 3. Background refresh (`focus` + bumped seq, still `text_purged: true`) -> MUST preserve!
    seq = 21;
    window.dispatchEvent(new Event("focus"));
    await waitFor(() =>
      expect(
        within(screen.getByTestId("conv-msg-evt-rr7-survivor")).getByRole("button", {
          name: "只看原话",
        }),
      ).toBeInTheDocument(),
    );
  });

  it("Re-review #8 (§15.6.6): clears searchFocusContext immediately on event_not_in_session or session_not_found even if sessionMemories rejects/delays, without clobbering a newer open", async () => {
    const t3 = "<t3_code_instructions>RACE_WRAPPER</t3_code_instructions>";
    const ownA = "会话A原话";
    const fullRawA = `${t3}\n${ownA}`;
    const t3Len = Array.from(t3).length;
    const hitStart = Array.from("<t3_code_instructions>").length;
    const hitEnd = hitStart + "RACE_WRAPPER".length;

    const sesA = makeSession({ session_id: "ses-rr8-a", title: "竞态会话A" });
    const sesB = makeSession({ session_id: "ses-rr8-b", title: "竞态会话B" });
    const evA = makeEvent({
      event_id: "evt-rr8-a",
      text: fullRawA,
      total_chars: Array.from(fullRawA).length,
      own_words: {
        parts: [
          { type: "added", kind: "t3", chars: t3Len },
          {
            type: "text",
            text: ownA,
            char_start: t3Len + 1,
            char_end: t3Len + 1 + Array.from(ownA).length,
            hidden_chars: false,
          },
        ],
        truncated: false,
      },
    });
    const ownB = "会话B原话";
    const fullRawB = `${t3}\n${ownB}`;
    const evB = makeEvent({
      event_id: "evt-rr8-b",
      text: fullRawB,
      total_chars: Array.from(fullRawB).length,
      own_words: {
        parts: [
          { type: "added", kind: "t3", chars: t3Len },
          {
            type: "text",
            text: ownB,
            char_start: t3Len + 1,
            char_end: t3Len + 1 + Array.from(ownB).length,
            hidden_chars: false,
          },
        ],
        truncated: false,
      },
    });

    // Part A: For BOTH `event_not_in_session` and `session_not_found`, as soon as `sessionEvents`
    // resolves with the missing outcome while `sessionMemories` is still pending (and later
    // rejects), `searchFocusContext` MUST become `null` immediately without waiting for memories!
    const user = userEvent.setup();
    const hitA = {
      eventId: evA.event_id,
      snippet: t3,
      charStart: 0,
      charEnd: t3Len,
      highlights: [{ char_start: hitStart, char_end: hitEnd }],
      hiddenChars: false,
    };
    const hitB = {
      eventId: evB.event_id,
      snippet: t3,
      charStart: 0,
      charEnd: t3Len,
      highlights: [{ char_start: hitStart, char_end: hitEnd }],
      hiddenChars: false,
    };

    for (const missingOutcome of ["event_not_in_session", "session_not_found"] as const) {
      let rejectMemA: ((err: Error) => void) | null = null;
      let resolveEvA:
        | ((v: Awaited<ReturnType<DesktopTransport["sessionEvents"]>>) => void)
        | null = null;
      const hookTransport = createFakeTransport({
        sessionEvents: (input) => {
          if (input.position.kind === "around") {
            return new Promise((resolve) => {
              resolveEvA = resolve;
            });
          }
          return Promise.resolve({
            outcome: "found" as const,
            detail: {
              items: [evA],
              total: 1,
              human_total: 1,
              has_before: false,
              has_after: false,
              hidden_chars: false,
            },
          });
        },
        sessionMemories: () =>
          new Promise((_resolve, reject) => {
            rejectMemA = reject;
          }),
      });

      const mountedRef = { current: true };
      const submittingRef = { current: false };
      const savedDraftRef = { current: null };
      const activePendingItemRef = { current: null };
      const { result, unmount } = renderHook(() =>
        useConversationEvents({
          transport: hookTransport,
          initialOnlyHuman: false,
          initialLocationNote: null,
          initialFocusEventId: null,
          initialFocusMemoryId: null,
          mountedRef,
          submitting: false,
          submittingRef,
          savedDraftRef,
          activePendingItemRef,
          refreshToken: 0,
          snapshotCurrentAnchor: () => null,
          lockAnchorNow: () => null,
          restoreAnchorLock: () => {},
          setScrollGoal: () => {},
          resetScrollForNewSession: () => {},
          onUpdateSavedDraft: () => {},
          onDeferredListRefresh: () => {},
          onSessionDeleted: () => {},
          onRouteMissing: () => {},
          onPresenceRequiredCleanup: () => {},
          onPresenceRequired: () => {},
          onConnectionIssue: () => {},
          onToast: () => {},
        }),
      );

      let openPromise!: Promise<void>;
      act(() => {
        openPromise = result.current.openSession(sesA, {
          focusEventId: evA.event_id,
          searchHit: hitA,
        });
      });
      expect(result.current.searchFocusContext).toEqual(hitA);
      await waitFor(() => {
        expect(resolveEvA).not.toBeNull();
        expect(rejectMemA).not.toBeNull();
      });

      // Resolve ONLY sessionEvents with missingOutcome while sessionMemories is STILL PENDING!
      await act(async () => {
        resolveEvA!({ outcome: missingOutcome });
        await Promise.resolve();
        await Promise.resolve();
      });
      expect(result.current.searchFocusContext).toBeNull();

      // Now reject sessionMemories -> searchFocusContext MUST stay null!
      await act(async () => {
        rejectMemA!(new Error("memories timeout"));
        await openPromise;
      });
      expect(result.current.searchFocusContext).toBeNull();
      unmount();
    }

    // Part A2: Stale `event_not_in_session` AND `session_not_found` from sesA arriving AFTER sesB
    // opened MUST NOT clear sesB's searchFocusContext!
    for (const staleOutcome of ["event_not_in_session", "session_not_found"] as const) {
      let resolveEvA:
        | ((v: Awaited<ReturnType<DesktopTransport["sessionEvents"]>>) => void)
        | null = null;
      let resolveMemA:
        | ((v: Awaited<ReturnType<DesktopTransport["sessionMemories"]>>) => void)
        | null = null;
      const raceTransport = createFakeTransport({
        sessionEvents: (input) => {
          if (input.session_id === sesA.session_id) {
            return new Promise((resolve) => {
              resolveEvA = resolve;
            });
          }
          return Promise.resolve({
            outcome: "found" as const,
            detail: {
              items: [evB],
              total: 1,
              human_total: 1,
              has_before: false,
              has_after: false,
              hidden_chars: false,
            },
          });
        },
        sessionMemories: (input) => {
          if (input.session_id === sesA.session_id) {
            return new Promise((resolve) => {
              resolveMemA = resolve;
            });
          }
          return Promise.resolve({
            outcome: "found" as const,
            detail: { items: [], total: 0, pending_total: 0, next_cursor: null },
          });
        },
      });
      const mountedRef = { current: true };
      const submittingRef = { current: false };
      const savedDraftRef = { current: null };
      const activePendingItemRef = { current: null };
      const { result, unmount } = renderHook(() =>
        useConversationEvents({
          transport: raceTransport,
          initialOnlyHuman: false,
          initialLocationNote: null,
          initialFocusEventId: null,
          initialFocusMemoryId: null,
          mountedRef,
          submitting: false,
          submittingRef,
          savedDraftRef,
          activePendingItemRef,
          refreshToken: 0,
          snapshotCurrentAnchor: () => null,
          lockAnchorNow: () => null,
          restoreAnchorLock: () => {},
          setScrollGoal: () => {},
          resetScrollForNewSession: () => {},
          onUpdateSavedDraft: () => {},
          onDeferredListRefresh: () => {},
          onSessionDeleted: () => {},
          onRouteMissing: () => {},
          onPresenceRequiredCleanup: () => {},
          onPresenceRequired: () => {},
          onConnectionIssue: () => {},
          onToast: () => {},
        }),
      );

      let pA!: Promise<void>;
      act(() => {
        pA = result.current.openSession(sesA, { focusEventId: evA.event_id, searchHit: hitA });
      });
      await waitFor(() => expect(resolveEvA).not.toBeNull());

      // Open sesB with hitB BEFORE sesA settles!
      await act(async () => {
        await result.current.openSession(sesB, { focusEventId: evB.event_id, searchHit: hitB });
      });
      expect(result.current.searchFocusContext).toEqual(hitB);

      // Now sesA's stale missing outcome resolves -> MUST NOT clobber sesB's hitB!
      await act(async () => {
        resolveEvA!({ outcome: staleOutcome });
        resolveMemA!({ outcome: "session_not_found" });
        await pA;
      });
      expect(result.current.searchFocusContext).toEqual(hitB);
      unmount();
    }

    // Part B: Stale `event_not_in_session` from session A MUST NOT clear a newer Search jump to session B!
    let resolveStaleEvA:
      | ((v: Awaited<ReturnType<DesktopTransport["sessionEvents"]>>) => void)
      | null = null;
    const transportB = createFakeTransport({
      search: async () => ({
        hits: [
          {
            kind: "event",
            detail: {
              event_id: evA.event_id,
              sessions: [
                {
                  session_id: sesA.session_id,
                  provider: sesA.provider,
                  native_session_id: sesA.native_session_id,
                  project_id: sesA.project_id,
                  ordinal: 0,
                  session_title: sesA.title,
                  session_title_source: "native",
                  hidden_chars: false,
                },
              ],
              role: "user",
              author_kind: "human",
              occurred_at: evA.occurred_at,
              recorded_at: NOW - 100_000,
              snippet: t3,
              char_start: 0,
              char_end: t3Len,
              highlights: [{ char_start: hitStart, char_end: hitEnd }],
              snippet_hidden_chars: false,
              hidden_chars: false,
            },
          },
          {
            kind: "event",
            detail: {
              event_id: evB.event_id,
              sessions: [
                {
                  session_id: sesB.session_id,
                  provider: sesB.provider,
                  native_session_id: sesB.native_session_id,
                  project_id: sesB.project_id,
                  ordinal: 0,
                  session_title: sesB.title,
                  session_title_source: "native",
                  hidden_chars: false,
                },
              ],
              role: "user",
              author_kind: "human",
              occurred_at: evB.occurred_at,
              recorded_at: NOW - 90_000,
              snippet: t3,
              char_start: 0,
              char_end: t3Len,
              highlights: [{ char_start: hitStart, char_end: hitEnd }],
              snippet_hidden_chars: false,
              hidden_chars: false,
            },
          },
        ],
        match_quality: "strong",
        next_cursor: null,
        semantic_mode: "disabled",
        index_lagging: false,
        index_lag: 0,
      }),
      listSessions: async (input) => {
        const all = [sesA, sesB];
        const filtered = input.session_ids
          ? all.filter((s) => input.session_ids!.includes(s.session_id))
          : all;
        return { items: filtered, total: filtered.length, next_cursor: null };
      },
      sessionEvents: (input) => {
        if (input.session_id === sesA.session_id) {
          return new Promise((resolve) => {
            resolveStaleEvA = resolve;
          });
        }
        return Promise.resolve({
          outcome: "found" as const,
          detail: {
            items: [evB],
            total: 1,
            human_total: 1,
            has_before: false,
            has_after: false,
            hidden_chars: false,
          },
        });
      },
      sessionMemories: async () => ({
        outcome: "found" as const,
        detail: { items: [], total: 0, pending_total: 0, next_cursor: null },
      }),
    });

    const viewB = render(
      <App
        transport={transportB}
        initialOptions={{ initialPage: "search", initialSearchQuery: "RACE_WRAPPER" }}
      />,
    );
    const hitBtnA = await screen.findByRole("button", { name: /竞态会话A/ });
    // 1. Open sesA from Search (its sessionEvents stays in-flight).
    await user.click(hitBtnA);
    await waitFor(() => expect(resolveStaleEvA).not.toBeNull());

    // 2. Immediately go back to Search and open sesB (its hit IS outside own_words -> expands!).
    await user.click(screen.getByRole("button", { name: /^搜索$/ }));
    await user.click(await screen.findByRole("button", { name: /竞态会话B/ }));
    const rowB = await screen.findByTestId("conv-msg-evt-rr8-b");
    expect(rowB.getAttribute("data-own-words-view")).toBe("full");

    // 3. Now sesA's stale `event_not_in_session` arrives late -> MUST NOT clear sesB's expansion!
    await act(async () => {
      resolveStaleEvA!({ outcome: "event_not_in_session" });
      await Promise.resolve();
      await Promise.resolve();
    });
    expect(screen.getByTestId("conv-msg-evt-rr8-b").getAttribute("data-own-words-view")).toBe(
      "full",
    );
    viewB.unmount();
  });

  it("Final review #1 (§15.6.7): returning to Search drops confirmed-gone event and session hits while keeping shared-session hit, other hits, query, and filters", async () => {
    const user = userEvent.setup();

    // --- Part A: Event confirmed gone (`event_not_in_session`) ---
    {
      const sesA = makeSession({ session_id: "ses-fr1-a", title: "会话A标题" });
      const sesOther = makeSession({ session_id: "ses-fr1-other", title: "其他会话标题" });
      const evFallback = makeEvent({
        event_id: "evt-fr1-survive",
        text: "留存消息正文",
        total_chars: 6,
      });

      const transport = createFakeTransport({
        search: async () => ({
          hits: [
            {
              kind: "event",
              detail: {
                event_id: "evt-fr1-gone",
                sessions: [
                  {
                    session_id: sesA.session_id,
                    provider: sesA.provider,
                    native_session_id: sesA.native_session_id,
                    project_id: sesA.project_id,
                    ordinal: 0,
                    session_title: sesA.title,
                    session_title_source: "native",
                    hidden_chars: false,
                  },
                ],
                role: "user",
                author_kind: "human",
                occurred_at: NOW - 100_000,
                recorded_at: NOW - 100_000,
                snippet: "已被清理的旧消息片段 ALPHA_GONE",
                char_start: 0,
                char_end: 21,
                highlights: [{ char_start: 11, char_end: 21 }],
                snippet_hidden_chars: false,
                hidden_chars: false,
              },
            },
            {
              kind: "event",
              detail: {
                event_id: "evt-fr1-keep",
                sessions: [
                  {
                    session_id: sesOther.session_id,
                    provider: sesOther.provider,
                    native_session_id: sesOther.native_session_id,
                    project_id: sesOther.project_id,
                    ordinal: 0,
                    session_title: sesOther.title,
                    session_title_source: "native",
                    hidden_chars: false,
                  },
                ],
                role: "user",
                author_kind: "human",
                occurred_at: NOW - 90_000,
                recorded_at: NOW - 90_000,
                snippet: "仍然存在的保留命中片段 ALPHA_KEEP",
                char_start: 0,
                char_end: 21,
                highlights: [{ char_start: 11, char_end: 21 }],
                snippet_hidden_chars: false,
                hidden_chars: false,
              },
            },
          ],
          match_quality: "strong",
          next_cursor: null,
          semantic_mode: "disabled",
          index_lagging: false,
          index_lag: 0,
        }),
        listSessions: async (input) => {
          const all = [sesA, sesOther];
          const filtered = input.session_ids
            ? all.filter((s) => input.session_ids!.includes(s.session_id))
            : all;
          return { items: filtered, total: filtered.length, next_cursor: null };
        },
        sessionEvents: async (input) => {
          if (input.position.kind === "around" && input.position.event_id === "evt-fr1-gone") {
            return { outcome: "event_not_in_session" };
          }
          return {
            outcome: "found",
            detail: {
              items: [evFallback],
              total: 1,
              human_total: 1,
              has_before: false,
              has_after: false,
              hidden_chars: false,
            },
          };
        },
        sessionMemories: async () => ({
          outcome: "found",
          detail: { items: [], total: 0, pending_total: 0, next_cursor: null },
        }),
      });

      const view = render(
        <App
          transport={transport}
          initialOptions={{ initialPage: "search", initialSearchQuery: "ALPHA" }}
        />,
      );
      await screen.findByText(/已被清理的旧消息片段/);
      expect(screen.getByText("已显示 2 条。")).toBeInTheDocument();

      // Switch to non-default filter (`对话` + `近 7 天`) to verify filters survive pruning & Back!
      const layerGroup = screen.getByRole("group", { name: "按内容类型筛选" });
      await user.click(within(layerGroup).getByRole("button", { name: "对话" }));
      await user.selectOptions(
        screen.getByRole("combobox", { name: "按时间筛选搜索结果" }),
        "7d",
      );
      await screen.findByText(/已被清理的旧消息片段/);

      // Click the gone event hit -> enters Conversations -> receives `event_not_in_session` -> Back!
      await user.click(screen.getByRole("button", { name: /已被清理的旧消息片段/ }));
      await screen.findByText(/未在这段对话里找到对应的消息/);
      await user.click(screen.getByRole("button", { name: "返回" }));

      // Back on Search: gone hit MUST be pruned, other hit + count + query + filters MUST remain!
      expect(screen.queryByText(/已被清理的旧消息片段/)).toBeNull();
      expect(screen.getByText(/仍然存在的保留命中片段/)).toBeInTheDocument();
      expect(screen.getByText("已显示 1 条。")).toBeInTheDocument();
      expect((screen.getByRole("searchbox") as HTMLInputElement).value).toBe("ALPHA");
      expect(
        within(screen.getByRole("group", { name: "按内容类型筛选" })).getByRole("button", {
          name: "对话",
        }),
      ).toHaveAttribute("aria-pressed", "true");
      expect(
        (screen.getByRole("combobox", { name: "按时间筛选搜索结果" }) as HTMLSelectElement).value,
      ).toBe("7d");
      view.unmount();
    }

    // --- Part B: Session confirmed gone (`session_not_found` AND `openSessionById` missing) ---
    // Tests both a single-session hit (dropped wholly with its title) AND a two-session hit
    // (keeps the hit under the surviving session while dropping the deleted session's title).
    for (const mode of ["session_not_found", "open_by_id_missing"] as const) {
      const sesGone = makeSession({ session_id: "ses-fr1-gone", title: "已删除的旧会话标题" });
      const sesAlive = makeSession({ session_id: "ses-fr1-alive", title: "仍然幸存的共享会话" });
      const sesOther = makeSession({ session_id: "ses-fr1-other2", title: "另一条独立保留会话" });

      const transport = createFakeTransport({
        search: async () => ({
          hits: [
            {
              kind: "event",
              detail: {
                event_id: "evt-fr1-only-gone-ses",
                sessions: [
                  {
                    session_id: sesGone.session_id,
                    provider: sesGone.provider,
                    native_session_id: sesGone.native_session_id,
                    project_id: sesGone.project_id,
                    ordinal: 0,
                    session_title: sesGone.title,
                    session_title_source: "native",
                    hidden_chars: false,
                  },
                ],
                role: "user",
                author_kind: "human",
                occurred_at: NOW - 100_000,
                recorded_at: NOW - 100_000,
                snippet: "只属于已删会话的旧原文 BETA_ONLY_GONE",
                char_start: 0,
                char_end: 25,
                highlights: [{ char_start: 11, char_end: 25 }],
                snippet_hidden_chars: false,
                hidden_chars: false,
              },
            },
            {
              kind: "event",
              detail: {
                event_id: "evt-fr1-shared",
                sessions: [
                  {
                    session_id: sesGone.session_id,
                    provider: sesGone.provider,
                    native_session_id: sesGone.native_session_id,
                    project_id: sesGone.project_id,
                    ordinal: 1,
                    session_title: sesGone.title,
                    session_title_source: "native",
                    hidden_chars: false,
                  },
                  {
                    session_id: sesAlive.session_id,
                    provider: sesAlive.provider,
                    native_session_id: sesAlive.native_session_id,
                    project_id: sesAlive.project_id,
                    ordinal: 0,
                    session_title: sesAlive.title,
                    session_title_source: "native",
                    hidden_chars: false,
                  },
                ],
                role: "user",
                author_kind: "human",
                occurred_at: NOW - 95_000,
                recorded_at: NOW - 95_000,
                snippet: "两个会话共享的命中片段 BETA_SHARED",
                char_start: 0,
                char_end: 22,
                highlights: [{ char_start: 11, char_end: 22 }],
                snippet_hidden_chars: false,
                hidden_chars: false,
              },
            },
            {
              kind: "event",
              detail: {
                event_id: "evt-fr1-independent",
                sessions: [
                  {
                    session_id: sesOther.session_id,
                    provider: sesOther.provider,
                    native_session_id: sesOther.native_session_id,
                    project_id: sesOther.project_id,
                    ordinal: 0,
                    session_title: sesOther.title,
                    session_title_source: "native",
                    hidden_chars: false,
                  },
                ],
                role: "user",
                author_kind: "human",
                occurred_at: NOW - 90_000,
                recorded_at: NOW - 90_000,
                snippet: "独立保留的命中片段 BETA_KEEP",
                char_start: 0,
                char_end: 19,
                highlights: [{ char_start: 10, char_end: 19 }],
                snippet_hidden_chars: false,
                hidden_chars: false,
              },
            },
          ],
          match_quality: "strong",
          next_cursor: null,
          semantic_mode: "disabled",
          index_lagging: false,
          index_lag: 0,
        }),
        listSessions: async (input) => {
          if (mode === "open_by_id_missing") {
            const alive = [sesAlive, sesOther];
            const filtered = input.session_ids
              ? alive.filter((s) => input.session_ids!.includes(s.session_id))
              : alive;
            return { items: filtered, total: filtered.length, next_cursor: null };
          }
          const all = [sesGone, sesAlive, sesOther];
          const filtered = input.session_ids
            ? all.filter((s) => input.session_ids!.includes(s.session_id))
            : all;
          return { items: filtered, total: filtered.length, next_cursor: null };
        },
        sessionEvents: async (input) => {
          if (input.session_id === sesGone.session_id) {
            return { outcome: "session_not_found" };
          }
          return {
            outcome: "found",
            detail: {
              items: [makeEvent({ event_id: "evt-alive", text: "幸存正文", total_chars: 4 })],
              total: 1,
              human_total: 1,
              has_before: false,
              has_after: false,
              hidden_chars: false,
            },
          };
        },
        sessionMemories: async (input) => {
          if (input.session_id === sesGone.session_id) {
            return { outcome: "session_not_found" };
          }
          return {
            outcome: "found",
            detail: { items: [], total: 0, pending_total: 0, next_cursor: null },
          };
        },
      });

      const view = render(
        <App
          transport={transport}
          initialOptions={{ initialPage: "search", initialSearchQuery: "BETA" }}
        />,
      );
      await screen.findByText(/只属于已删会话的旧原文/);
      expect(screen.getByText("已显示 3 条。")).toBeInTheDocument();

      // Click the hit belonging only to `sesGone` -> confirmed missing -> return to Search!
      await user.click(screen.getByRole("button", { name: /只属于已删会话的旧原文/ }));
      await screen.findByText("这条对话已不存在或已删除。");
      await user.click(screen.getByRole("button", { name: "返回" }));

      // Gone single-session hit & deleted session title MUST be completely absent!
      expect(screen.queryByText(/只属于已删会话的旧原文/)).toBeNull();
      expect(screen.queryByText(/已删除的旧会话标题/)).toBeNull();
      // Shared two-session hit MUST remain under the surviving session!
      expect(screen.getByText(/两个会话共享的命中片段/)).toBeInTheDocument();
      expect(screen.getByText(/仍然幸存的共享会话/)).toBeInTheDocument();
      expect(screen.queryByText(/另出现在 1 段会话/)).toBeNull();
      // Independent hit & synced count & query remain!
      expect(screen.getByText(/独立保留的命中片段/)).toBeInTheDocument();
      expect(screen.getByText("已显示 2 条。")).toBeInTheDocument();
      expect((screen.getByRole("searchbox") as HTMLInputElement).value).toBe("BETA");
      view.unmount();
    }

    // --- Part C: Late pre-navigation search response cannot write back pruned hit (§15.6.7) ---
    {
      const sesLate = makeSession({ session_id: "ses-fr1-late", title: "迟到请求会话" });
      type SearchRes = Awaited<ReturnType<DesktopTransport["search"]>>;
      let searchCall = 0;
      let resolveLateMore: ((v: SearchRes) => void) | null = null;
      const goneHit = {
        kind: "event" as const,
        detail: {
          event_id: "evt-fr1-late-gone",
          sessions: [
            {
              session_id: sesLate.session_id,
              provider: sesLate.provider,
              native_session_id: sesLate.native_session_id,
              project_id: sesLate.project_id,
              ordinal: 0,
              session_title: sesLate.title,
              session_title_source: "native" as const,
              hidden_chars: false,
            },
          ],
          role: "user" as const,
          author_kind: "human" as const,
          occurred_at: NOW - 100_000,
          recorded_at: NOW - 100_000,
          snippet: "迟到旧响应绝不可写回的片段 GAMMA_LATE",
          char_start: 0,
          char_end: 24,
          highlights: [{ char_start: 14, char_end: 24 }],
          snippet_hidden_chars: false,
          hidden_chars: false,
        },
      };

      const transportLate = createFakeTransport({
        search: () => {
          searchCall += 1;
          if (searchCall === 1) {
            return Promise.resolve({
              hits: [goneHit],
              match_quality: "strong",
              next_cursor: "cur-2",
              semantic_mode: "disabled",
              index_lagging: false,
              index_lag: 0,
            });
          }
          return new Promise<SearchRes>((resolve) => {
            resolveLateMore = resolve;
          });
        },
        listSessions: async () => ({ items: [sesLate], total: 1, next_cursor: null }),
        sessionEvents: async () => ({ outcome: "session_not_found" }),
        sessionMemories: async () => ({ outcome: "session_not_found" }),
      });

      const viewLate = render(
        <App
          transport={transportLate}
          initialOptions={{ initialPage: "search", initialSearchQuery: "GAMMA" }}
        />,
      );
      await screen.findByText(/迟到旧响应绝不可写回的片段/);
      // Start "加载更多" (in-flight), then immediately click the gone hit -> pruned!
      await user.click(screen.getByRole("button", { name: "加载更多" }));
      await waitFor(() => expect(resolveLateMore).not.toBeNull());
      await user.click(screen.getByRole("button", { name: /迟到旧响应绝不可写回的片段/ }));
      await screen.findByText("这条对话已不存在或已删除。");

      // Late pre-navigation search response arrives AFTER pruning -> MUST NOT restore `goneHit`!
      await act(async () => {
        resolveLateMore!({
          hits: [goneHit],
          match_quality: "strong",
          next_cursor: null,
          semantic_mode: "disabled",
          index_lagging: false,
          index_lag: 0,
        });
        await Promise.resolve();
        await Promise.resolve();
      });

      await user.click(screen.getByRole("button", { name: "返回" }));
      expect(screen.queryByText(/迟到旧响应绝不可写回的片段/)).toBeNull();
      expect(screen.queryByText(/迟到请求会话/)).toBeNull();
      expect(screen.getByText("已显示 0 条。")).toBeInTheDocument();
      viewLate.unmount();
    }
  });

  it("Final review #2 (§15.6.8): re-clicking the same session invalidates in-flight seek from old window when new window arrives first, and late old seek cannot clobber the new seek", async () => {
    const quote = "第六千字处的延迟竞态依据";
    const rawChars = Array.from("甲".repeat(6000) + quote + "乙".repeat(2000));
    const qStart = 6000;
    const qEnd = qStart + Array.from(quote).length;

    const longEv = makeEvent({
      event_id: "evt-fr2-6k",
      ordinal: 0,
      role: "user",
      author_kind: "human",
      text: rawChars.slice(0, 4000).join(""),
      text_from: 0,
      total_chars: rawChars.length,
      next_text_from: 4000,
      own_words: null,
    });
    const mem = makeMatchedMemory("evt-fr2-6k", quote, "mem-fr2-6k");
    mem.evidence[0]!.evidence.span = { char_start: qStart, char_end: qEnd };
    const session = makeSession({
      session_id: "ses-fr2-race",
      title: "同会话重开分段竞态",
      memory_count: 1,
      pending_count: 1,
    });

    type EvPageRes = Awaited<ReturnType<DesktopTransport["sessionEvents"]>>;
    type CtxRes = Awaited<ReturnType<DesktopTransport["eventContext"]>>;

    const makeCtxRes = (start: number): CtxRes => {
      const end = Math.min(rawChars.length, start + 4000);
      return {
        outcome: "found",
        detail: {
          session_id: session.session_id,
          provider: session.provider,
          native_session_id: session.native_session_id,
          project_id: session.project_id,
          before: [],
          event: {
            event_id: longEv.event_id,
            ordinal: 0,
            role: "user",
            author_kind: "human",
            occurred_at: longEv.occurred_at,
            text: rawChars.slice(start, end).join(""),
            text_from: start,
            total_chars: rawChars.length,
            next_text_from: end < rawChars.length ? end : null,
            hidden_chars: false,
          },
          after: [],
          hidden_chars: false,
        },
      };
    };

    const user = userEvent.setup();
    for (const settleOrder of ["stale-first", "fresh-first"] as const) {
      let deferReopenEvents = false;
      let deferContext = false;
      let resolveReopenEvents: ((v: EvPageRes) => void) | null = null;
      const deferredCtxCalls: Array<{ textFrom: number; resolve: (v: CtxRes) => void }> = [];

      const transport = createFakeTransport({
        listSessions: async () => ({ items: [session], total: 1, next_cursor: null }),
        sessionEvents: () => {
          const page: EvPageRes = {
            outcome: "found",
            detail: {
              items: [longEv],
              total: 1,
              human_total: 1,
              has_before: false,
              has_after: false,
              hidden_chars: false,
            },
          };
          if (deferReopenEvents) {
            return new Promise<EvPageRes>((resolve) => {
              resolveReopenEvents = resolve;
            });
          }
          return Promise.resolve(page);
        },
        sessionMemories: async () => ({
          outcome: "found",
          detail: { items: [mem], total: 1, pending_total: 1, next_cursor: null },
        }),
        eventContext: (input) => {
          const start = input.text_from ?? 0;
          if (deferContext) {
            return new Promise<CtxRes>((resolve) => {
              deferredCtxCalls.push({ textFrom: start, resolve });
            });
          }
          return Promise.resolve(makeCtxRes(start));
        },
      });

      const view = render(
        <App transport={transport} initialOptions={{ initialPage: "conversations" }} />,
      );

      // 1. Initial load highlights char 6000 cleanly.
      await waitFor(() => {
        expect(screen.getByTestId("conv-msg-evt-fr2-6k").querySelector("mark.quote-mark")?.textContent).toBe(
          quote,
        );
      });

      // 2. Re-click the SAME session with BOTH sessionEvents and eventContext deferred!
      //    Old `longEv` is still in the window while slices reset, so old-epoch Seek #1 starts first!
      deferReopenEvents = true;
      deferContext = true;
      await user.click(screen.getByRole("button", { name: /同会话重开分段竞态/ }));

      await waitFor(() => {
        expect(resolveReopenEvents).not.toBeNull();
        expect(deferredCtxCalls).toHaveLength(1); // stale Seek #1 in-flight on old window!
      });

      // 3. New window arrives BEFORE Seek #1 finishes -> MUST invalidate old in-flight record and start Seek #2!
      await act(async () => {
        resolveReopenEvents!({
          outcome: "found",
          detail: {
            items: [longEv],
            total: 1,
            human_total: 1,
            has_before: false,
            has_after: false,
            hidden_chars: false,
          },
        });
      });

      await waitFor(() => {
        expect(deferredCtxCalls).toHaveLength(2); // fresh Seek #2 launched without being blocked!
      });

      const staleSeek = deferredCtxCalls[0]!;
      const freshSeek = deferredCtxCalls[1]!;

      if (settleOrder === "stale-first") {
        await act(async () => {
          staleSeek.resolve(makeCtxRes(staleSeek.textFrom));
          await Promise.resolve();
          await Promise.resolve();
        });
        await act(async () => {
          freshSeek.resolve(makeCtxRes(freshSeek.textFrom));
        });
      } else {
        await act(async () => {
          freshSeek.resolve(makeCtxRes(freshSeek.textFrom));
        });
        await waitFor(() => {
          expect(screen.getByTestId("conv-msg-evt-fr2-6k").querySelector("mark.quote-mark")?.textContent).toBe(
            quote,
          );
        });
        await act(async () => {
          staleSeek.resolve(makeCtxRes(staleSeek.textFrom));
          await Promise.resolve();
          await Promise.resolve();
        });
      }

      // Highlight MUST appear and remain intact!
      await waitFor(() => {
        expect(screen.getByTestId("conv-msg-evt-fr2-6k").querySelector("mark.quote-mark")?.textContent).toBe(
          quote,
        );
      });
      view.unmount();
    }
  });

  it("Final review #3 (§15.6.9): sanitized position bound rejects pasted copy with ⚠️ variation selector while preserving valid single-slice and cross-slice sanitized highlights", async () => {
    const pastedSentence = "以后统一使用 UTF-8。";
    const userSentence = "以后统一使用  UTF-8。"; // two spaces
    // Raw message: `<pasted_content>⚠️ 以后统一使用 UTF-8。</pasted_content>\n以后统一使用  UTF-8。`
    // where ⚠️ is U+26A0 + U+FE0F (variation selector stripped -> 1 deleted char).
    const rawPasted = `<pasted_content>\u26A0\uFE0F ${pastedSentence}</pasted_content>`;
    const rawFull = `${rawPasted}\n${userSentence}`;
    const rawChars = Array.from(rawFull);
    const pastedLen = Array.from(rawPasted).length;
    const userStart = pastedLen + 1;
    const userEnd = userStart + Array.from(userSentence).length;
    const displayFull = rawFull.replace(/\uFE0F/g, ""); // 1 char deleted

    const ev = makeEvent({
      event_id: "evt-fr3-vs16",
      text: displayFull,
      text_from: 0,
      total_chars: rawChars.length,
      next_text_from: null,
      text_hidden_chars: true,
      hidden_chars: true,
      own_words: {
        parts: [
          { type: "added", kind: "pasted", chars: pastedLen },
          {
            type: "text",
            text: userSentence,
            char_start: userStart,
            char_end: userEnd,
            hidden_chars: false,
          },
        ],
        truncated: false,
      },
    });
    const mem = makeMatchedMemory("evt-fr3-vs16", pastedSentence, "mem-fr3-vs16");
    mem.evidence[0]!.evidence.span = { char_start: userStart, char_end: userEnd };

    const transport = createFakeTransport({
      listSessions: async () => ({
        items: [makeSession({ memory_count: 1, pending_count: 1 })],
        total: 1,
        next_cursor: null,
      }),
      sessionEvents: async () => ({
        outcome: "found",
        detail: {
          items: [ev],
          total: 1,
          human_total: 1,
          has_before: false,
          has_after: false,
          hidden_chars: true,
        },
      }),
      sessionMemories: async () => ({
        outcome: "found",
        detail: { items: [mem], total: 1, pending_total: 1, next_cursor: null },
      }),
    });

    const user = userEvent.setup();
    render(<App transport={transport} initialOptions={{ initialPage: "conversations" }} />);

    const row = await screen.findByTestId("conv-msg-evt-fr3-vs16");
    expect(row.querySelectorAll("mark.quote-mark")).toHaveLength(0);

    // Expand to full raw: sanitized chunk has deletedChars=1, pasted copy sits 32 chars before
    // `span.char_start` -> MUST NOT highlight pasted copy!
    await user.click(within(row).getByRole("button", { name: /粘贴的内容/ }));
    expect(row.querySelectorAll("mark.quote-mark")).toHaveLength(0);

    // Positive single-slice case: sanitized piece with ⚠️ (1 deleted char) where span ACTUALLY
    // points to `以后统一使用 UTF-8。` right after `⚠️ ` (delta = 1 <= deletedChars = 1) -> MUST highlight!
    const validSpanStart = Array.from("<pasted_content>\u26A0\uFE0F ").length;
    const validSpanEnd = validSpanStart + Array.from(pastedSentence).length;
    const posSingle = highlightQuoteAcrossPieces({
      pieces: [
        {
          text: displayFull,
          rawRange: { charStart: 0, charEnd: rawChars.length },
          hiddenChars: true,
        },
      ],
      quote: pastedSentence,
      span: { char_start: validSpanStart, char_end: validSpanEnd },
    });
    expect(posSingle.matched).toBe(true);
    expect(
      displayFull.slice(posSingle.spansByPiece[0]!.utf16Start, posSingle.spansByPiece[0]!.utf16End),
    ).toBe(pastedSentence);

    // Positive cross-slice case: sanitized slice 0 [0, 26) + sanitized slice 1 [26, total)
    // splitting `以后统一使用 UTF-8。` across boundary 26 -> MUST highlight both halves cleanly!
    const cut = validSpanStart + 6;
    const s0Raw = rawChars.slice(0, cut).join("");
    const s1Raw = rawChars.slice(cut).join("");
    const s0Disp = s0Raw.replace(/\uFE0F/g, "");
    const s1Disp = s1Raw.replace(/\uFE0F/g, "");
    const posCross = highlightQuoteAcrossPieces({
      pieces: [
        { text: s0Disp, rawRange: { charStart: 0, charEnd: cut }, hiddenChars: true },
        { text: s1Disp, rawRange: { charStart: cut, charEnd: rawChars.length }, hiddenChars: false },
      ],
      quote: pastedSentence,
      span: { char_start: validSpanStart, char_end: validSpanEnd },
    });
    expect(posCross.matched).toBe(true);
    expect(posCross.spansByPiece[0]).not.toBeNull();
    expect(posCross.spansByPiece[1]).not.toBeNull();
    const joinedCross =
      s0Disp.slice(posCross.spansByPiece[0]!.utf16Start, posCross.spansByPiece[0]!.utf16End) +
      s1Disp.slice(posCross.spansByPiece[1]!.utf16Start, posCross.spansByPiece[1]!.utf16End);
    expect(joinedCross).toBe(pastedSentence);
  });
});
