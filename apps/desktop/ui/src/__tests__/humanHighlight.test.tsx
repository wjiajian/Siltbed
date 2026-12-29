import fs from "node:fs";
import path from "node:path";
import { render, within } from "@testing-library/react";
import { describe, expect, it } from "vitest";
import type { SessionEventItemView } from "../bindings";
import { ConversationMessageRow } from "../components/ConversationMessageRow";
import type { TranscriptDisplayItem } from "../utils/conversationLayout";

const TOKENS_CSS = fs.readFileSync(path.resolve(__dirname, "../styles/tokens.css"), "utf8");
const APP_CSS = fs.readFileSync(path.resolve(__dirname, "../styles/app.css"), "utf8");

function makeEvent(overrides: Partial<SessionEventItemView> = {}): SessionEventItemView {
  return {
    event_id: "evt-hl-1",
    ordinal: 0,
    role: "user",
    author_kind: "human",
    occurred_at: 1_766_800_000_000,
    text: "测试消息正文",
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

interface Rgba {
  r: number;
  g: number;
  b: number;
  a: number;
}

function parseColor(raw: string): Rgba {
  const s = raw.trim();
  const hex = /^#([0-9a-f]{6})$/i.exec(s);
  if (hex) {
    const n = Number.parseInt(hex[1]!, 16);
    return { r: (n >> 16) & 255, g: (n >> 8) & 255, b: n & 255, a: 1 };
  }
  const rgba = /^rgba?\(\s*([\d.]+)\s*,\s*([\d.]+)\s*,\s*([\d.]+)(?:\s*,\s*([\d.]+))?\s*\)$/i.exec(s);
  if (rgba) {
    return {
      r: Number(rgba[1]),
      g: Number(rgba[2]),
      b: Number(rgba[3]),
      a: rgba[4] !== undefined ? Number(rgba[4]) : 1,
    };
  }
  throw new Error(`Unsupported CSS color: ${raw}`);
}

function compositeOver(fg: Rgba, bg: Rgba): Rgba {
  const a = fg.a;
  return {
    r: fg.r * a + bg.r * (1 - a),
    g: fg.g * a + bg.g * (1 - a),
    b: fg.b * a + bg.b * (1 - a),
    a: 1,
  };
}

function relativeLuminance(c: Rgba): number {
  const lin = (v: number) => {
    const s = v / 255;
    return s <= 0.03928 ? s / 12.92 : ((s + 0.055) / 1.055) ** 2.4;
  };
  return 0.2126 * lin(c.r) + 0.7152 * lin(c.g) + 0.0722 * lin(c.b);
}

function contrastRatio(c1: Rgba, c2: Rgba): number {
  const l1 = relativeLuminance(c1);
  const l2 = relativeLuminance(c2);
  const hi = Math.max(l1, l2);
  const lo = Math.min(l1, l2);
  return (hi + 0.05) / (lo + 0.05);
}

function extractThemeBlock(css: string, selector: string): string {
  const idx = css.indexOf(selector);
  if (idx < 0) throw new Error(`Missing selector ${selector}`);
  const open = css.indexOf("{", idx);
  const close = css.indexOf("}", open);
  return css.slice(open + 1, close);
}

function readVar(block: string, name: string): string {
  const re = new RegExp(`${name.replace("-", "\\-")}\\s*:\\s*([^;]+);`);
  const m = re.exec(block);
  if (!m) throw new Error(`Missing CSS variable ${name}`);
  return m[1]!.trim();
}

function extractCssRule(css: string, selector: string): string {
  const escaped = selector.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
  const re = new RegExp(`(?:^|\\n)${escaped}\\s*\\{([^}]*)\\}`, "m");
  const m = re.exec(css);
  if (!m) throw new Error(`Missing CSS rule ${selector}`);
  return m[1]!;
}

describe("Human message highlighting (§15.2)", () => {
  it("applies conv-msg-human and conv-msg-speaker-human ONLY to author_kind=human", () => {
    const noop = () => {};
    const sliceMap = new Map();

    const msgItem = (
      id: string,
      ordinal: number,
      overrides: Partial<SessionEventItemView>,
    ): TranscriptDisplayItem => ({
      kind: "message",
      id,
      minOrdinal: ordinal,
      maxOrdinal: ordinal,
      minEventId: id,
      maxEventId: id,
      eventIds: [id],
      event: makeEvent({ event_id: id, ordinal, ...overrides }),
    });

    const cases: Array<{
      label: string;
      item: TranscriptDisplayItem;
      expectHuman: boolean;
    }> = [
      {
        label: "human user",
        item: msgItem("evt-h", 0, { role: "user", author_kind: "human" }),
        expectHuman: true,
      },
      {
        label: "other agent user",
        item: msgItem("evt-oa", 1, { role: "user", author_kind: "agent" }),
        expectHuman: false,
      },
      {
        label: "assistant agent",
        item: msgItem("evt-a", 2, { role: "assistant", author_kind: "agent" }),
        expectHuman: false,
      },
      {
        label: "unknown user",
        item: msgItem("evt-u", 3, { role: "user", author_kind: "unknown" }),
        expectHuman: false,
      },
      {
        label: "harness group",
        item: {
          kind: "harness_group",
          id: "hg-1",
          minOrdinal: 4,
          maxOrdinal: 4,
          minEventId: "evt-sys",
          maxEventId: "evt-sys",
          eventIds: ["evt-sys"],
          expanded: true,
          events: [makeEvent({ event_id: "evt-sys", role: "system", author_kind: "harness" })],
        },
        expectHuman: false,
      },
    ];

    for (const c of cases) {
      const { container, unmount } = render(
        <ConversationMessageRow
          item={c.item}
          top={0}
          provider="claude_code"
          tied={false}
          active={false}
          focused={false}
          highlightQuote={null}
          rawEnabled={false}
          sliceMap={sliceMap}
          onToggleRaw={noop}
          onToggleHarnessGroup={noop}
          onLoadMoreText={noop}
          onFillTextGap={noop}
          onHeightChange={noop}
        />,
      );

      if (c.expectHuman) {
        expect(container.querySelector(".conv-msg-human"), c.label).not.toBeNull();
        const speaker = container.querySelector(".conv-msg-speaker-human");
        expect(speaker, c.label).not.toBeNull();
        expect(speaker?.textContent).toBe("你");
      } else {
        expect(container.querySelector(".conv-msg-human"), c.label).toBeNull();
        expect(container.querySelector(".conv-msg-speaker-human"), c.label).toBeNull();
      }
      unmount();
    }
  });

  it("keeps conv-msg-human class alongside tied, active, and focused overlay states", () => {
    const noop = () => {};
    const sliceMap = new Map();
    const item: TranscriptDisplayItem = {
      kind: "message",
      id: "evt-ov",
      minOrdinal: 0,
      maxOrdinal: 0,
      minEventId: "evt-ov",
      maxEventId: "evt-ov",
      eventIds: ["evt-ov"],
      event: makeEvent({ event_id: "evt-ov" }),
    };

    const { container, rerender } = render(
      <ConversationMessageRow
        item={item}
        top={0}
        provider="claude_code"
        tied={true}
        active={false}
        focused={false}
        highlightQuote={null}
        rawEnabled={false}
        sliceMap={sliceMap}
        onToggleRaw={noop}
        onToggleHarnessGroup={noop}
        onLoadMoreText={noop}
        onFillTextGap={noop}
        onHeightChange={noop}
      />,
    );
    const box = within(container).getByTestId("conv-msg-evt-ov").querySelector(".conv-msg-box")!;
    expect(box).toHaveClass("conv-msg-human", "conv-msg-tied");

    rerender(
      <ConversationMessageRow
        item={item}
        top={0}
        provider="claude_code"
        tied={true}
        active={true}
        focused={false}
        highlightQuote={null}
        rawEnabled={false}
        sliceMap={sliceMap}
        onToggleRaw={noop}
        onToggleHarnessGroup={noop}
        onLoadMoreText={noop}
        onFillTextGap={noop}
        onHeightChange={noop}
      />,
    );
    expect(box).toHaveClass("conv-msg-human", "conv-msg-tied", "conv-msg-active");

    rerender(
      <ConversationMessageRow
        item={item}
        top={0}
        provider="claude_code"
        tied={false}
        active={false}
        focused={true}
        highlightQuote={null}
        rawEnabled={false}
        sliceMap={sliceMap}
        onToggleRaw={noop}
        onToggleHarnessGroup={noop}
        onLoadMoreText={noop}
        onFillTextGap={noop}
        onHeightChange={noop}
      />,
    );
    expect(box).toHaveClass("conv-msg-human", "conv-msg-focused");
  });

  it("defines light & dark tokens with >= 4.5 contrast and keeps non-human transparent with no shadow/gradient/left-bar", () => {
    const lightBlock = extractThemeBlock(TOKENS_CSS, ':root[data-theme="light"]');
    const darkBlock = extractThemeBlock(TOKENS_CSS, ':root[data-theme="dark"]');

    for (const [themeName, block] of [
      ["light", lightBlock],
      ["dark", darkBlock],
    ] as const) {
      const mica = parseColor(readVar(block, "--mica"));
      const layer = parseColor(readVar(block, "--layer"));
      const pageBg = compositeOver(layer, mica);
      const humanBgRaw = parseColor(readVar(block, "--human-bg"));
      const humanBg = compositeOver(humanBgRaw, pageBg);
      const ink = parseColor(readVar(block, "--ink"));
      const speaker = parseColor(readVar(block, "--human-speaker"));

      // Verify required tokens exist
      expect(readVar(block, "--human-edge")).toBeTruthy();
      expect(readVar(block, "--human-edge-tied")).toBeTruthy();
      expect(readVar(block, "--human-focus-ring")).toBeTruthy();

      expect(
        contrastRatio(ink, humanBg),
        `${themeName}: body ink vs --human-bg contrast must be >= 4.5`,
      ).toBeGreaterThanOrEqual(4.5);
      expect(
        contrastRatio(speaker, humanBg),
        `${themeName}: --human-speaker vs --human-bg contrast must be >= 4.5`,
      ).toBeGreaterThanOrEqual(4.5);
    }

    const humanRule = extractCssRule(APP_CSS, ".conv-msg-human");
    const agentRule = extractCssRule(APP_CSS, ".conv-msg-agent");
    const unknownRule = extractCssRule(APP_CSS, ".conv-msg-unknown");
    const tiedRule = extractCssRule(APP_CSS, ".conv-msg-tied");
    const activeRule = extractCssRule(APP_CSS, ".conv-msg-active");
    const focusedRule = extractCssRule(APP_CSS, ".conv-msg-focused");
    const speakerRule = extractCssRule(APP_CSS, ".conv-msg-human .conv-msg-speaker-human");

    // Human message has tinted background + matching hairline border, no left bar / gradient / shadow.
    expect(humanRule).toContain("var(--human-bg)");
    expect(humanRule).toContain("var(--human-edge)");
    expect(humanRule).not.toMatch(/gradient|box-shadow|border-left/);

    // Speaker "你" uses primary accent token and bold weight.
    expect(speakerRule).toContain("var(--human-speaker)");
    expect(speakerRule).toMatch(/font-weight:\s*(600|700|bold)/);

    // Other messages have NO background fill.
    expect(agentRule).toContain("background: transparent");
    expect(unknownRule).toContain("background: transparent");

    // Overlay states MUST NOT override background and MUST NOT use box-shadow or gradients.
    for (const [name, rule] of [
      ["tied", tiedRule],
      ["active", activeRule],
      ["focused", focusedRule],
    ] as const) {
      expect(rule, `${name} must not override background`).not.toMatch(/background\s*:/);
      expect(rule, `${name} must not use box-shadow or gradient`).not.toMatch(
        /box-shadow|gradient/,
      );
    }

    // All three overlay states remain mutually distinguishable via border/outline.
    expect(tiedRule).not.toContain("outline:");
    expect(activeRule).toContain("outline:");
    expect(focusedRule).toContain("outline:");
    expect(activeRule).not.toBe(focusedRule);
  });
});
