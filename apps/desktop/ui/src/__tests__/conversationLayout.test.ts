import { describe, expect, it } from "vitest";
import type { SessionEventItemView, SessionMemoryItemView, SourceStateView } from "../bindings";
import {
  buildTranscriptDisplayItems,
  classifySessionMemoryEvidence,
  computeConversationLayout,
  MIN_CARD_GAP,
  resolveSessionMemoryAnchors,
  type LayoutCardInput,
  type LayoutMessageInput,
} from "../utils/conversationLayout";
import {
  countUnicodeChars,
  MAX_SEARCH_QUERY_CHARS,
  splitUnicodeHighlightSpans,
  validateSearchQuery,
} from "../utils/highlight";
import {
  concatenateSlices,
  getSliceGap,
  getTrailingRemaining,
  initLongMessageChunks,
  mergeTextSlice,
  stitchGapFill,
} from "../utils/longMessage";

// Deterministic xorshift32 PRNG for reproducible fuzzing (>= 2500 cases, §14.7 requires >= 2000).
function makeRng(seed: number) {
  let state = seed >>> 0;
  return () => {
    state ^= state << 13;
    state ^= state >>> 17;
    state ^= state << 5;
    return (state >>> 0) / 0x1_0000_0000;
  };
}

function makeEvent(
  eventId: string,
  ordinal: number,
  overrides: Partial<SessionEventItemView> = {},
): SessionEventItemView {
  return {
    event_id: eventId,
    ordinal,
    role: "user",
    author_kind: "human",
    occurred_at: 1_766_800_000_000 + ordinal * 1000,
    text: `消息 ${ordinal}`,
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

function makeSessionMemory(
  id: string,
  overrides: Partial<SessionMemoryItemView> = {},
): SessionMemoryItemView {
  return {
    memory: {
      memory_id: id,
      version_id: `ver-${id}`,
      scope: "project",
      project_id: "proj-1",
      lifecycle: "durable",
      topic_key: id,
      category: "decision",
      stance: "affirmed",
      title: `记忆 ${id}`,
      body_excerpt: "正文",
      body_chars: 2,
      head_state: "active",
      effective_basis: "human_approved",
      has_pending_update: false,
      pinned: false,
      archived_at: null,
      superseded_by: null,
      valid_from: null,
      valid_to: null,
      expires_at: null,
      active_now: true,
      recorded_at: 1_766_800_000_000,
      approved_at: null,
      provider: "claude_code",
      hidden_chars: false,
    },
    body: "正文",
    is_head: true,
    is_effective: true,
    head_state: "active",
    submitted_here: true,
    submitted_provider: "claude_code",
    submitted_native_session_id: "ses-1",
    effective_body: null,
    evidence: [],
    placement: null,
    pending: null,
    hidden_chars: false,
    ...overrides,
  };
}

describe("computeConversationLayout randomized fuzzing (§14.4, §14.7)", () => {
  it("satisfies zero-overlap, >=12px card gap, zero-loss, order, and alignment invariants across 2,500 random trials", () => {
    const rand = makeRng(0x5117bed2);

    for (let trial = 0; trial < 2500; trial++) {
      const mode = trial % 3 === 0 ? "single-column" : "two-column";
      const msgCount = trial < 10 ? trial : Math.floor(rand() * 45);
      const cardCount = msgCount === 0 ? Math.floor(rand() * 5) : Math.floor(rand() * 35);

      const messages: LayoutMessageInput[] = Array.from({ length: msgCount }, (_, i) => ({
        id: `m-${i}`,
        height: 20 + Math.floor(rand() * 500),
      }));

      const cards: LayoutCardInput[] = Array.from({ length: cardCount }, (_, j) => ({
        id: `c-${j}`,
        messageIndex: msgCount === 0 ? -1 : Math.floor(rand() * msgCount),
        height: 30 + Math.floor(rand() * 650),
        orderKey: Math.floor(rand() * 10_000),
        tied: rand() > 0.4,
      }));

      const res = computeConversationLayout({ messages, cards, mode });

      // 1. Zero lost messages or cards.
      expect(res.messages).toHaveLength(msgCount);
      expect(res.cards).toHaveLength(cardCount);
      expect(new Set(res.cards.map((c) => c.id)).size).toBe(cardCount);

      // 2. Messages never overlap and preserve strict conversation order.
      for (let i = 0; i < res.messages.length; i++) {
        const m = res.messages[i]!;
        expect(m.index).toBe(i);
        expect(m.bottom).toBeCloseTo(m.top + m.height, 6);
        if (i > 0) {
          expect(m.top).toBeGreaterThanOrEqual(res.messages[i - 1]!.bottom);
        }
      }

      // 3. Cards never overlap, maintain >= 12px gap, and match (messageIndex, orderKey, id) order.
      const cardInputById = new Map(cards.map((c) => [c.id, c]));
      for (let j = 0; j < res.cards.length; j++) {
        const c = res.cards[j]!;
        expect(c.bottom).toBeCloseTo(c.top + c.height, 6);
        if (j > 0) {
          const prev = res.cards[j - 1]!;
          expect(c.top - prev.bottom).toBeGreaterThanOrEqual(MIN_CARD_GAP - 1e-9);
          expect(c.messageIndex).toBeGreaterThanOrEqual(prev.messageIndex);
          if (c.messageIndex === prev.messageIndex) {
            const a = cardInputById.get(prev.id)!;
            const b = cardInputById.get(c.id)!;
            if (a.orderKey !== b.orderKey) {
              expect(b.orderKey).toBeGreaterThan(a.orderKey);
            } else {
              expect(a.id.localeCompare(b.id)).toBeLessThan(0);
            }
          }
        }

        if (mode === "two-column") {
          if (c.tied && msgCount > 0) {
            expect(c.connectorFromY).not.toBeNull();
            expect(c.connectorToY).not.toBeNull();
          } else {
            expect(c.connectorFromY).toBeNull();
            expect(c.connectorToY).toBeNull();
          }
        } else {
          // Single-column: NEVER draw connectors; card sits directly beneath its message and
          // strictly above the following message.
          expect(c.connectorFromY).toBeNull();
          expect(c.connectorToY).toBeNull();
          if (msgCount > 0) {
            const targetMsg = res.messages[c.messageIndex]!;
            expect(c.top).toBeGreaterThanOrEqual(targetMsg.bottom);
            const nextMsg = res.messages[c.messageIndex + 1];
            if (nextMsg) {
              expect(c.bottom).toBeLessThanOrEqual(nextMsg.top);
            }
          }
        }
      }

      // 4. Two-column exact top alignment of each message's first card.
      if (mode === "two-column" && msgCount > 0) {
        const seenMsg = new Set<number>();
        for (const c of res.cards) {
          if (!seenMsg.has(c.messageIndex)) {
            seenMsg.add(c.messageIndex);
            expect(c.top).toBe(res.messages[c.messageIndex]!.top);
          }
        }
      }

      // 5. Total height covers every message and card.
      const maxMsg = res.messages.reduce((acc, m) => Math.max(acc, m.bottom), 0);
      const maxCard = res.cards.reduce((acc, c) => Math.max(acc, c.bottom), 0);
      expect(res.totalHeight).toBeGreaterThanOrEqual(Math.max(maxMsg, maxCard));
    }
  }, 30_000); // ~0.6 s alone; the default 5 s is too tight on a busy machine

  it("lets a tall card extend alongside cardless messages and pushes down only the next message that has a card (§6.4, §14.4)", () => {
    const res = computeConversationLayout({
      mode: "two-column",
      messages: [
        { id: "m0", height: 60 },
        { id: "m1", height: 60 },
        { id: "m2", height: 60 },
        { id: "m3", height: 60 },
      ],
      cards: [
        { id: "c0", messageIndex: 0, height: 300, orderKey: 1, tied: true },
        { id: "c3", messageIndex: 3, height: 80, orderKey: 2, tied: true },
      ],
      messageGap: 8,
      cardGap: 12,
    });

    // m1 and m2 sit right below m0 alongside tall c0 (not pushed below 312).
    expect(res.messages[0]!.top).toBe(0);
    expect(res.messages[1]!.top).toBe(68);
    expect(res.messages[2]!.top).toBe(136);
    // m3 has card c3, so m3 is pushed to c0.bottom + 12 = 312 to align with c3 cleanly!
    expect(res.messages[3]!.top).toBe(312);
    expect(res.cards[1]!.top).toBe(312);
  });

  it("stacks multiple cards on the same message by submission time with >= 12px gap", () => {
    const res = computeConversationLayout({
      mode: "two-column",
      messages: [{ id: "m0", height: 70 }],
      cards: [
        { id: "late", messageIndex: 0, height: 90, orderKey: 200, tied: true },
        { id: "early", messageIndex: 0, height: 100, orderKey: 100, tied: true },
      ],
    });

    expect(res.cards.map((c) => c.id)).toEqual(["early", "late"]);
    expect(res.cards[0]!.top).toBe(0);
    expect(res.cards[1]!.top).toBe(112);
  });
});

describe("resolveSessionMemoryAnchors & evidence classification (§14.3, §14.4, §14.7)", () => {
  it("marks ONLY matched + in_session as tied across all six SourceStateView values plus cross-session matched", () => {
    const allStates: Array<{
      id: string;
      state: SourceStateView;
      inSession: boolean;
      expectTied: boolean;
    }> = [
      { id: "matched-in", state: "matched", inSession: true, expectTied: true },
      { id: "matched-out", state: "matched", inSession: false, expectTied: false },
      { id: "unmatched", state: "unmatched", inSession: false, expectTied: false },
      { id: "ambiguous", state: "ambiguous", inSession: false, expectTied: false },
      { id: "pending", state: "pending", inSession: false, expectTied: false },
      { id: "stale", state: "stale", inSession: false, expectTied: false },
      { id: "purged", state: "purged", inSession: false, expectTied: false },
    ];

    const events = [makeEvent("e0", 0), makeEvent("e1", 1)];
    const displayItems = buildTranscriptDisplayItems(events, new Set());

    const memories = allStates.map((tc, idx) =>
      makeSessionMemory(tc.id, {
        evidence: [
          {
            evidence: {
              ord: 0,
              quote: "测试原话",
              event_id: tc.state === "matched" ? (tc.inSession ? "e0" : "e-other") : null,
              source_state: tc.state,
              span: null,
              denial_reasons: [],
              gate_version: 1,
              checked_at: 1_766_800_000_000 + idx,
              hidden_chars: false,
            },
            in_session: tc.inSession,
            ordinal: tc.inSession ? 0 : null,
          },
        ],
        placement: { event_id: "e1", ordinal: 1 },
      }),
    );

    const { anchored } = resolveSessionMemoryAnchors(displayItems, memories, {
      hasBefore: false,
      hasAfter: false,
      onlyHuman: false,
    });

    for (const tc of allStates) {
      const a = anchored.find((x) => x.memory.memory.memory_id === tc.id)!;
      expect(a.tied).toBe(tc.expectTied);
      if (tc.expectTied) {
        expect(a.messageIndex).toBe(0);
        expect(a.matchedEventId).toBe("e0");
      } else {
        expect(a.messageIndex).toBe(1);
        expect(a.matchedEventId).toBeNull();
      }
    }
  });

  it("picks earliest ordinal when multiple matched-in-session evidences exist and waits for unloaded targets", () => {
    const memMulti = makeSessionMemory("multi-ev", {
      evidence: [
        {
          evidence: {
            ord: 0,
            quote: "后一句",
            event_id: "e5",
            source_state: "matched",
            span: null,
            denial_reasons: [],
            gate_version: 1,
            checked_at: 1,
            hidden_chars: false,
          },
          in_session: true,
          ordinal: 5,
        },
        {
          evidence: {
            ord: 1,
            quote: "前一句",
            event_id: "e2",
            source_state: "matched",
            span: null,
            denial_reasons: [],
            gate_version: 1,
            checked_at: 1,
            hidden_chars: false,
          },
          in_session: true,
          ordinal: 2,
        },
      ],
    });

    expect(classifySessionMemoryEvidence(memMulti).matchedEvidence?.evidence.event_id).toBe("e2");

    // When only ordinals [4..6] are loaded and `hasBefore: true`, memMulti (ordinal 2) waits!
    const loadedLate = buildTranscriptDisplayItems([makeEvent("e4", 4), makeEvent("e5", 5)], new Set());
    const waitingRes = resolveSessionMemoryAnchors(loadedLate, [memMulti], {
      hasBefore: true,
      hasAfter: false,
      onlyHuman: false,
    });
    expect(waitingRes.anchored).toHaveLength(0);
    expect(waitingRes.waiting).toHaveLength(1);
  });

  it("places card next to nearest preceding visible message without tying when target is hidden under only_human", () => {
    // Human messages at ord 0 and 4; agent message at ord 2 was hidden by only_human.
    const humanOnlyItems = buildTranscriptDisplayItems(
      [makeEvent("e0", 0), makeEvent("e4", 4)],
      new Set(),
    );
    const agentQuotedMem = makeSessionMemory("agent-quote", {
      evidence: [
        {
          evidence: {
            ord: 0,
            quote: "助手说的话",
            event_id: "e2-agent",
            source_state: "matched",
            span: null,
            denial_reasons: [],
            gate_version: 1,
            checked_at: 1,
            hidden_chars: false,
          },
          in_session: true,
          ordinal: 2,
        },
      ],
      placement: { event_id: "e2-agent", ordinal: 2 },
    });

    const { anchored } = resolveSessionMemoryAnchors(humanOnlyItems, [agentQuotedMem], {
      hasBefore: false,
      hasAfter: false,
      onlyHuman: true,
    });

    expect(anchored).toHaveLength(1);
    expect(anchored[0]!.messageIndex).toBe(0); // preceding visible human message e0
    expect(anchored[0]!.tied).toBe(false); // MUST NOT frame e0 as quote source!
    expect(anchored[0]!.fallbackFromHidden).toBe(true);
  });

  it("merges consecutive program-inserted events (harness, compaction, system) and auto-expands targeted event", () => {
    const events = [
      makeEvent("u0", 0),
      makeEvent("h1", 1, { author_kind: "harness", role: "system" }),
      makeEvent("c2", 2, { author_kind: "compaction", role: "system" }),
      makeEvent("s3", 3, { author_kind: "agent", role: "system" }),
      makeEvent("a4", 4, { author_kind: "agent", role: "assistant" }),
    ];

    const collapsed = buildTranscriptDisplayItems(events, new Set());
    expect(collapsed).toHaveLength(3);
    expect(collapsed[1]!.kind).toBe("harness_group");
    if (collapsed[1]!.kind === "harness_group") {
      expect(collapsed[1]!.events).toHaveLength(3);
      expect(collapsed[1]!.expanded).toBe(false);
    }

    const forced = buildTranscriptDisplayItems(events, new Set(), new Set(["c2"]));
    if (forced[1]!.kind === "harness_group") {
      expect(forced[1]!.expanded).toBe(true);
    }
  });
});

describe("Unicode search highlights & 512-char query validation (brief, §13.4, §14.6)", () => {
  it("converts Unicode scalar spans cleanly when emoji/surrogate pairs precede and sit inside matches", () => {
    // '🚀' is 2 UTF-16 code units in JS but 1 Unicode scalar in Rust!
    // Indices in Rust chars:
    // 0:'🚀' 1:' ' 2:'导' 3:'出' 4:' ' 5:'🎉' 6:'U' 7:'T' 8:'F' 9:'-' 10:'8' 11:' ' 12:'𠀀' 13:'完'
    const snippet = "🚀 导出 🎉UTF-8 𠀀完";
    const segments = splitUnicodeHighlightSpans(snippet, [
      { char_start: 2, char_end: 4 }, // "导出"
      { char_start: 6, char_end: 11 }, // "UTF-8"
      { char_start: 13, char_end: 14 }, // "完"
    ]);

    expect(segments.map((s) => s.text).join("")).toBe(snippet);
    expect(segments.filter((s) => s.highlighted).map((s) => s.text)).toEqual([
      "导出",
      "UTF-8",
      "完",
    ]);
  });

  it("merges overlapping/unsorted spans and clamps out-of-range offsets without losing text", () => {
    const snippet = "😀你好世界";
    const segments = splitUnicodeHighlightSpans(snippet, [
      { char_start: 2, char_end: 99 },
      { char_start: 1, char_end: 3 },
      { char_start: 5, char_end: 2 }, // invalid reversed span ignored
    ]);
    expect(segments.map((s) => s.text).join("")).toBe(snippet);
    expect(segments).toEqual([
      { text: "😀", highlighted: false },
      { text: "你好世界", highlighted: true },
    ]);
  });

  it("enforces 512 Unicode scalar character query limit (counting emoji as 1 char, not 2 UTF-16 units)", () => {
    const exactly512Emoji = "🚀".repeat(MAX_SEARCH_QUERY_CHARS);
    expect(exactly512Emoji.length).toBe(1024); // UTF-16 units
    expect(countUnicodeChars(exactly512Emoji)).toBe(512);
    expect(validateSearchQuery(exactly512Emoji).valid).toBe(true);

    const over512Emoji = "🚀".repeat(MAX_SEARCH_QUERY_CHARS + 1);
    const invalid = validateSearchQuery(over512Emoji);
    expect(invalid.valid).toBe(false);
    if (!invalid.valid) {
      expect(invalid.reason).toBe("too_long");
      expect(invalid.charCount).toBe(513);
    }

    const withNul = validateSearchQuery("abc\0def");
    expect(withNul.valid).toBe(false);
  });
});

describe("longMessage chunk reconstruction via next_text_from (brief, §14.3, §14.7)", () => {
  it("reconstructs a 110,000+ char message containing stripped invisible chars strictly using next_text_from", () => {
    // Every 50 chars has an invisible U+200B in raw storage -> displayed slices are SHORTER than raw!
    const rawPieces: string[] = [];
    for (let i = 0; i < 2400; i++) {
      rawPieces.push(`段${String(i).padStart(4, "0")}_内容记录_abcdefghijklmnopqrstuvwxyz0123456789\u200B`);
    }
    const rawFull = rawPieces.join("");
    const rawChars = Array.from(rawFull);
    expect(rawChars.length).toBeGreaterThan(110_000);
    const expectedCleanFull = rawFull.replace(/\u200B/g, "");

    const readChunk = (from: number) => {
      const end = Math.min(rawChars.length, from + 4000);
      const rawSlice = rawChars.slice(from, end).join("");
      const cleaned = rawSlice.replace(/\u200B/g, "");
      return {
        textFrom: from,
        text: cleaned,
        nextTextFrom: end < rawChars.length ? end : null,
        hiddenChars: cleaned.length !== rawSlice.length,
      };
    };

    const first = readChunk(0);
    // Displayed slice is shorter than raw delta 4000!
    expect(Array.from(first.text).length).toBeLessThan(4000);

    let state = initLongMessageChunks({
      text: first.text,
      text_from: first.textFrom,
      total_chars: rawChars.length,
      next_text_from: first.nextTextFrom,
      hidden_chars: first.hiddenChars,
    });

    while (true) {
      const rem = getTrailingRemaining(state);
      if (!rem) break;
      const nextSlice = readChunk(rem.nextTextFrom);
      state = mergeTextSlice(state, nextSlice, rawChars.length);
    }

    expect(concatenateSlices(state)).toBe(expectedCleanFull);
  });

  it("computes skipped gap and stitches filled chunks without duplication", () => {
    const s0 = { textFrom: 0, text: "开头", nextTextFrom: 4000, hiddenChars: false };
    const sJump = { textFrom: 12000, text: "命中段", nextTextFrom: 16000, hiddenChars: false };
    let state = initLongMessageChunks({
      text: s0.text,
      text_from: s0.textFrom,
      total_chars: 20000,
      next_text_from: s0.nextTextFrom,
      hidden_chars: false,
    });
    state = mergeTextSlice(state, sJump, 20000);
    expect(state.slices).toHaveLength(2);
    expect(getSliceGap(state.slices[0]!, state.slices[1]!)).toBe(8000);

    state = stitchGapFill(
      state,
      0,
      [
        { textFrom: 4000, text: "中段一", nextTextFrom: 8000, hiddenChars: false },
        { textFrom: 8000, text: "中段二", nextTextFrom: 12000, hiddenChars: false },
      ],
      20000,
    );
    expect(state.slices).toHaveLength(4);
    expect(concatenateSlices(state)).toBe("开头中段一中段二命中段");
  });
});
