import { act, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { App } from "../App";
import type {
  PendingReviewItemView,
  SessionEventItemView,
  SessionListItemView,
  SessionMemoryItemView,
} from "../bindings";
import { eventWindowReducer } from "../hooks/useConversationEvents";
import {
  createFakeTransport,
  makeAccessPolicy,
  makeDaemonStatus,
  makeMemoryDetail,
  makePendingItem,
  makePresence,
} from "./testHelpers";

const FIXTURE_NOW = 1_766_800_000_000;

function deferred<T>() {
  let resolve!: (val: T) => void;
  let reject!: (err: unknown) => void;
  const promise = new Promise<T>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

function makeRect(top: number, height: number, width = 520): DOMRect {
  return {
    top,
    bottom: top + height,
    height,
    width,
    left: 0,
    right: width,
    x: 0,
    y: top,
    toJSON: () => ({}),
  } as DOMRect;
}

function makeSession(overrides: Partial<SessionListItemView> = {}): SessionListItemView {
  return {
    session_id: "ses-r4-1",
    provider: "claude_code",
    native_session_id: "nat-r4-1",
    title: "第四轮测试会话",
    title_source: "native",
    project_id: "proj-1",
    started_at: FIXTURE_NOW - 300_000,
    last_event_at: FIXTURE_NOW - 10_000,
    event_count: 10,
    human_count: 5,
    child_count: 0,
    parent_session_id: null,
    memory_count: 1,
    pending_count: 1,
    text_purged: false,
    hidden_chars: false,
    ...overrides,
  };
}

function makeEvent(
  ordinal: number,
  overrides: Partial<SessionEventItemView> = {},
): SessionEventItemView {
  const isHuman = ordinal % 2 === 0;
  return {
    event_id: `evt-r4-${ordinal}`,
    ordinal,
    role: isHuman ? "user" : "assistant",
    author_kind: isHuman ? "human" : "agent",
    occurred_at: FIXTURE_NOW - (200 - ordinal) * 1000,
    text: isHuman ? `第 ${ordinal} 条用户消息` : `第 ${ordinal} 条助手回复`,
    text_from: 0,
    total_chars: 12,
    next_text_from: null,
    inherited: false,
    own_words: null,
    text_hidden_chars: false,
    hidden_chars: false,
    ...overrides,
  };
}

const range = (a: number, b: number) => Array.from({ length: b - a }, (_, i) => makeEvent(a + i));

function makeSessionMemory(
  id: string,
  ordinal: number,
  eventId: string,
  opts: {
    title?: string;
    body?: string;
    versionId?: string;
    contentHash?: string;
    quote?: string;
    reason?: string;
    category?: PendingReviewItemView["head_category"];
    stance?: PendingReviewItemView["head_stance"];
    validFrom?: number | null;
    validTo?: number | null;
    expiresAt?: number | null;
    sourceState?: "matched" | "unmatched" | "purged";
    pendingOverride?: PendingReviewItemView | null;
    hiddenChars?: boolean;
  } = {},
): SessionMemoryItemView {
  const title = opts.title ?? `记忆标题 ${id}`;
  const body = opts.body ?? `记忆正文 ${id}`;
  const versionId = opts.versionId ?? `ver-${id}-1`;
  const contentHash = opts.contentHash ?? `${id}-hash-1`.padEnd(64, "a");
  const quote = opts.quote ?? `第 ${ordinal} 条用户消息`;
  const category = opts.category ?? "preference";
  const stance = opts.stance ?? "affirmed";
  const hiddenChars = opts.hiddenChars ?? false;
  const pending: PendingReviewItemView | null =
    opts.pendingOverride !== undefined
      ? opts.pendingOverride
      : makePendingItem({
          memory_id: id,
          head_version_id: versionId,
          head_content_hash: contentHash,
          head_title: title,
          head_body: body,
          head_category: category,
          head_stance: stance,
          head_reason: opts.reason ?? "提议理由",
          head_valid_from: opts.validFrom ?? null,
          head_valid_to: opts.validTo ?? null,
          head_expires_at: opts.expiresAt ?? null,
          head_recorded_at: FIXTURE_NOW - (50 - ordinal) * 1000,
          hidden_chars: hiddenChars,
          head_evidence: [
            {
              ord: 0,
              quote: opts.sourceState === "purged" ? null : quote,
              event_id: opts.sourceState === "purged" ? null : eventId,
              source_state: opts.sourceState ?? "matched",
              span: opts.sourceState === "purged" ? null : { char_start: 0, char_end: quote.length },
              denial_reasons:
                opts.sourceState === "purged"
                  ? []
                  : [{ code: "body_does_not_match_quote", label: "正文和原话不同" }],
              gate_version: opts.sourceState === "purged" ? null : 1,
              checked_at: FIXTURE_NOW,
              hidden_chars: hiddenChars,
            },
          ],
        });

  return {
    memory: {
      memory_id: id,
      version_id: versionId,
      scope: "project",
      project_id: "proj-1",
      lifecycle: "durable",
      topic_key: id,
      category,
      stance,
      title,
      body_excerpt: body.slice(0, 80),
      body_chars: Array.from(body).length,
      head_state: pending ? "proposed" : "active",
      effective_basis: pending ? null : "human_approved",
      has_pending_update: false,
      pinned: false,
      archived_at: null,
      superseded_by: null,
      valid_from: opts.validFrom ?? null,
      valid_to: opts.validTo ?? null,
      expires_at: opts.expiresAt ?? null,
      active_now: true,
      recorded_at: FIXTURE_NOW - (50 - ordinal) * 1000,
      approved_at: pending ? null : FIXTURE_NOW,
      provider: "claude_code",
      hidden_chars: hiddenChars,
    },
    body,
    is_head: true,
    is_effective: !pending,
    head_state: pending ? "proposed" : "active",
    submitted_here: true,
    submitted_provider: "claude_code",
    submitted_native_session_id: "nat-r4-1",
    effective_body: null,
    evidence: [
      {
        evidence: {
          ord: 0,
          quote: opts.sourceState === "purged" ? null : quote,
          event_id: opts.sourceState === "purged" ? null : eventId,
          source_state: opts.sourceState ?? "matched",
          span: opts.sourceState === "purged" ? null : { char_start: 0, char_end: quote.length },
          denial_reasons:
            opts.sourceState === "purged"
              ? []
              : [{ code: "body_does_not_match_quote", label: "正文和原话不同" }],
          gate_version: opts.sourceState === "purged" ? null : 1,
          checked_at: FIXTURE_NOW,
          hidden_chars: hiddenChars,
        },
        in_session: opts.sourceState !== "purged",
        ordinal: opts.sourceState === "purged" ? null : ordinal,
      },
    ],
    placement: opts.sourceState === "purged" ? null : { event_id: eventId, ordinal },
    pending,
    hidden_chars: hiddenChars,
  };
}

const evtPage = (
  items: SessionEventItemView[],
  extra: Partial<{
    total: number;
    human_total: number;
    has_before: boolean;
    has_after: boolean;
  }> = {},
) => ({
  outcome: "found" as const,
  detail: {
    items,
    total: extra.total ?? items.length,
    human_total: extra.human_total ?? items.filter((e) => e.author_kind === "human").length,
    has_before: extra.has_before ?? false,
    has_after: extra.has_after ?? false,
    hidden_chars: false,
  },
});

const memPage = (...items: SessionMemoryItemView[]) => ({
  outcome: "found" as const,
  detail: {
    items,
    total: items.length,
    pending_total: items.filter((m) => m.pending !== null).length,
    next_cursor: null,
  },
});

function renderConversations(overrides: Parameters<typeof createFakeTransport>[0] = {}) {
  const s = makeSession();
  const m = makeSessionMemory("A", 0, "evt-r4-0");
  const t = createFakeTransport({
    listSessions: async () => ({ items: [s], total: 1, next_cursor: null }),
    sessionEvents: async () => evtPage([makeEvent(0)]),
    sessionMemories: async () => memPage(m),
    ...overrides,
  });
  const view = render(<App transport={t} initialOptions={{ initialPage: "conversations" }} />);
  return { t, s, m, ...view };
}

const findBtn = (name: string | RegExp) => screen.findByRole("button", { name });

function installDynamicStageRects(
  seenAt: number[],
  opts: { stageTopOffset?: number; onSentinelObserve?: (stageHeight: number) => void } = {},
) {
  const stageTopOffset = opts.stageTopOffset ?? 105;
  const orig = HTMLElement.prototype.getBoundingClientRect;
  return vi.spyOn(HTMLElement.prototype, "getBoundingClientRect").mockImplementation(function (
    this: HTMLElement,
  ) {
    const y = this.closest(".conv-scroll")?.scrollTop ?? 0;
    if (this.classList.contains("conv-scroll")) {
      Object.defineProperties(this, {
        clientHeight: { value: 520, configurable: true },
        scrollHeight: {
          get() {
            return Number.parseFloat(this.querySelector(".conv-stage")?.style.height || "0") + 260;
          },
          configurable: true,
        },
      });
      return makeRect(0, 520);
    }
    if (this.classList.contains("conv-stage")) {
      return makeRect(stageTopOffset - y, Number.parseFloat(this.style.height) || 6000);
    }
    if (this.classList.contains("conv-dock")) return makeRect(425, 80);
    const card = this.closest(".conv-card-slot") as HTMLElement | null;
    const cardTop = stageTopOffset + (Number.parseFloat(card?.style.transform.slice(11) ?? "") || 0) - y;
    if (this.classList.contains("conv-card-slot")) return makeRect(cardTop, 170);
    if (this.classList.contains("body-end-sentinel")) {
      seenAt.push(y);
      if (opts.onSentinelObserve) {
        const st = document.querySelector(".conv-stage") as HTMLElement | null;
        opts.onSentinelObserve(Number.parseFloat(st?.style.height || "0"));
      }
      return makeRect(cardTop + 105, 1);
    }
    return orig.call(this);
  });
}

afterEach(() => {
  vi.restoreAllMocks();
  vi.useRealTimers();
});

// =============================================================================
// Blocker #1: Derive positioningSettled from settledLayout === layout
// =============================================================================

describe("Round 4 Blocker #1 — Layout-derived positioningSettled (S1 + append/refresh/expand/grow)", () => {
  it("1-S1: prepending older page does NOT observe pre-compensation scrollTop=0 and keeps off-screen card Approve disabled", async () => {
    const seenAt: number[] = [];
    installDynamicStageRects(seenAt);

    const before = deferred<ReturnType<typeof evtPage>>();
    const { t } = renderConversations({
      sessionEvents: async ({ position }) =>
        position.kind === "before"
          ? before.promise
          : evtPage(range(60, 120), { total: 120, has_before: true }),
    });

    const button = await findBtn("加载更早的消息");
    expect(screen.queryByTestId("conv-card-A")).toBeNull();
    expect(await findBtn("批准")).toBeDisabled();

    const root = document.querySelector(".conv-scroll")!;
    root.scrollTop = 0;
    fireEvent.scroll(root);
    if (!button.hasAttribute("disabled")) fireEvent.click(button);

    await act(async () => before.resolve(evtPage(range(0, 60), { total: 120, has_after: true })));

    expect(root.scrollTop).toBeGreaterThan(520);
    expect(seenAt).not.toContain(0);
    expect(document.querySelector(".body-end-sentinel")!.getBoundingClientRect().bottom).toBeLessThan(0);
    expect(screen.getByRole("button", { name: "批准" })).toBeDisabled();
    fireEvent.click(screen.getByRole("button", { name: "批准" }));
    expect(t.approve).not.toHaveBeenCalled();
  });

  it("1-append: appending newer page settles new layout before observing newly mounted card", async () => {
    const seenAt: number[] = [];
    const stageHeightsAtObserve: number[] = [];
    installDynamicStageRects(seenAt, {
      onSentinelObserve: (h) => stageHeightsAtObserve.push(h),
    });

    const after = deferred<ReturnType<typeof evtPage>>();
    const cardAtEnd = makeSessionMemory("A", 119, "evt-r4-119");
    renderConversations({
      sessionMemories: async () => memPage(cardAtEnd),
      sessionEvents: async ({ position }) =>
        position.kind === "after"
          ? after.promise
          : evtPage(range(0, 60), { total: 120, has_after: true }),
    });

    const btn = await findBtn("加载后面的消息");
    // Scroll to top before loading newer events so card 119 is far below viewport.
    const root = document.querySelector(".conv-scroll")!;
    root.scrollTop = 0;
    fireEvent.scroll(root);
    fireEvent.click(btn);
    stageHeightsAtObserve.length = 0;

    await act(async () => after.resolve(evtPage(range(60, 120), { total: 120, has_before: true })));
    await screen.findByTestId("conv-card-A");
    // Stage height must already reflect all 120 events before sentinel is ever measured!
    expect(stageHeightsAtObserve.length).toBeGreaterThan(0);
    expect(stageHeightsAtObserve.every((h) => h > 6000)).toBe(true);
    expect(screen.getByRole("button", { name: "批准" })).toBeDisabled();
  });

  it("1-bg-refresh: background event window refresh does NOT mark unseen card at pre-compensation scrollTop", async () => {
    const seenAt: number[] = [];
    installDynamicStageRects(seenAt);

    let seq = 1;
    const refreshDefer = deferred<ReturnType<typeof evtPage>>();
    renderConversations({
      daemonStatus: async () => makeDaemonStatus({ latest_seq: seq }),
      sessionEvents: async ({ position }) => {
        if (position.kind === "around") return refreshDefer.promise;
        return evtPage(range(60, 120), { total: 120, has_before: true });
      },
    });

    await findBtn("加载更早的消息");
    const root = document.querySelector(".conv-scroll")!;
    root.scrollTop = 0;
    fireEvent.scroll(root);

    seq = 2;
    fireEvent(window, new Event("focus"));
    // Refresh adds events 0..59 above current anchor 60 -> parent compensates scrollTop > 520.
    await act(async () =>
      refreshDefer.resolve(evtPage(range(0, 61), { total: 120, has_before: false, has_after: true })),
    );

    expect(root.scrollTop).toBeGreaterThan(520);
    expect(seenAt).not.toContain(0);
    expect(screen.getByRole("button", { name: "批准" })).toBeDisabled();
  });

  it("1-long-expand: expanding a long message above viewed anchor settles anchor compensation before recording seen", async () => {
    const seenAt: number[] = [];
    const orig = HTMLElement.prototype.getBoundingClientRect;
    let expandedHeight = 140;
    let roCallback: (() => void) | null = null;

    class MockRO {
      private cb: ResizeObserverCallback;
      constructor(cb: ResizeObserverCallback) {
        this.cb = cb;
      }
      observe(el: Element) {
        if (el.getAttribute("data-msg-id") === "evt-r4-0") {
          roCallback = () => this.cb([], this as unknown as ResizeObserver);
        }
      }
      unobserve() {}
      disconnect() {}
    }
    vi.stubGlobal("ResizeObserver", MockRO);

    vi.spyOn(HTMLElement.prototype, "getBoundingClientRect").mockImplementation(function (
      this: HTMLElement,
    ) {
      const y = this.closest(".conv-scroll")?.scrollTop ?? 0;
      if (this.classList.contains("conv-scroll")) {
        Object.defineProperties(this, {
          clientHeight: { value: 520, configurable: true },
          scrollHeight: {
            get() {
              return Number.parseFloat(this.querySelector(".conv-stage")?.style.height || "0") + 260;
            },
            configurable: true,
          },
        });
        return makeRect(0, 520);
      }
      if (this.classList.contains("conv-stage")) {
        return makeRect(105 - y, Number.parseFloat(this.style.height) || 3000);
      }
      if (this.classList.contains("conv-dock")) return makeRect(425, 80);
      if (this.getAttribute("data-msg-id") === "evt-r4-0") {
        return makeRect(105 - y, expandedHeight);
      }
      const card = this.closest(".conv-card-slot") as HTMLElement | null;
      const cardTop = 105 + (Number.parseFloat(card?.style.transform.slice(11) ?? "") || 0) - y;
      if (this.classList.contains("conv-card-slot")) return makeRect(cardTop, 170);
      if (this.classList.contains("body-end-sentinel")) {
        seenAt.push(y);
        return makeRect(cardTop + 105, 1);
      }
      return orig.call(this);
    });

    const longEv = makeEvent(0, { text: "首段很长", next_text_from: 4000, total_chars: 9000 });
    const more = range(1, 30);
    const cardOnLast = makeSessionMemory("A", 0, "evt-r4-0");
    renderConversations({
      sessionEvents: async () => evtPage([longEv, ...more]),
      sessionMemories: async () => memPage(cardOnLast),
      eventContext: async () => ({
        outcome: "found",
        detail: {
          session_id: "ses-r4-1",
          provider: "claude_code",
          native_session_id: "nat-r4-1",
          project_id: "proj-1",
          before: [],
          event: {
            ...longEv,
            text_from: 4000,
            text: "续段内容".repeat(400),
            next_text_from: null,
          },
          after: [],
          hidden_chars: false,
        },
      }),
    });

    await screen.findByTestId("conv-card-A");
    const root = document.querySelector(".conv-scroll")!;
    // Scroll down to message 8 so card A at message 0 is off screen (above viewport).
    root.scrollTop = 600;
    fireEvent.scroll(root);
    seenAt.length = 0;

    // Trigger ResizeObserver height growth on message 0 (simulating long-message continuation):
    // scrollTop compensates upward by +2000px; card A must NEVER be measured at pre-compensation 600!
    expandedHeight = 2140;
    await act(async () => {
      roCallback?.();
    });
    expect(root.scrollTop).toBeGreaterThan(2000);
    expect(seenAt).not.toContain(600);
    expect(screen.getByRole("button", { name: "批准" })).toBeDisabled();
  });

  it("1-card-grow: growing an upper card does NOT record a below-card at pre-compensation scrollTop", async () => {
    const seenAt: number[] = [];
    const orig = HTMLElement.prototype.getBoundingClientRect;
    let upperCardHeight = 160;
    const upperRoCbs: Array<() => void> = [];

    class MockRO {
      private cb: ResizeObserverCallback;
      constructor(cb: ResizeObserverCallback) {
        this.cb = cb;
      }
      observe(el: Element) {
        if (el.getAttribute("data-card-id") === "UPPER") {
          upperRoCbs.push(() => this.cb([], this as unknown as ResizeObserver));
        }
      }
      unobserve() {}
      disconnect() {}
    }
    vi.stubGlobal("ResizeObserver", MockRO);

    vi.spyOn(HTMLElement.prototype, "getBoundingClientRect").mockImplementation(function (
      this: HTMLElement,
    ) {
      const y = this.closest(".conv-scroll")?.scrollTop ?? 0;
      if (this.classList.contains("conv-scroll")) {
        Object.defineProperties(this, {
          clientHeight: { value: 520, configurable: true },
          scrollHeight: {
            get() {
              return Number.parseFloat(this.querySelector(".conv-stage")?.style.height || "0") + 260;
            },
            configurable: true,
          },
        });
        return makeRect(0, 520);
      }
      if (this.classList.contains("conv-stage")) {
        return makeRect(105 - y, Number.parseFloat(this.style.height) || 3000);
      }
      if (this.classList.contains("conv-dock")) return makeRect(425, 80);
      const card = this.closest(".conv-card-slot") as HTMLElement | null;
      const cardId = card?.getAttribute("data-card-id");
      const cardTop = 105 + (Number.parseFloat(card?.style.transform.slice(11) ?? "") || 0) - y;
      if (this.classList.contains("conv-card-slot")) {
        return makeRect(cardTop, cardId === "UPPER" ? upperCardHeight : 160);
      }
      if (this.classList.contains("body-end-sentinel") && cardId === "UPPER") {
        seenAt.push(y);
        return makeRect(cardTop + 105, 1);
      }
      return orig.call(this);
    });

    const upper = makeSessionMemory("UPPER", 0, "evt-r4-0");
    // Place a second card at message 2 so growing UPPER pushes message 2 & lower messages down!
    const lower = makeSessionMemory("LOWER", 2, "evt-r4-2", { pendingOverride: null });
    renderConversations({
      sessionEvents: async () => evtPage(range(0, 30)),
      sessionMemories: async () => memPage(upper, lower),
    });

    await screen.findByTestId("conv-card-UPPER");
    const root = document.querySelector(".conv-scroll")!;
    root.scrollTop = 600;
    fireEvent.scroll(root);
    seenAt.length = 0;

    // Grow UPPER card significantly so layout changes & anchor compensation adjusts scrollTop!
    upperCardHeight = 1400;
    await act(async () => {
      for (const cb of upperRoCbs) cb();
    });
    expect(root.scrollTop).toBeGreaterThan(1500);
    // Must not observe sentinel at pre-compensation 600 before the new layout settles!
    expect(seenAt).not.toContain(600);
    expect(screen.getByRole("button", { name: "批准" })).toBeDisabled();
  });
});

// =============================================================================
// Blocker #2: Separate User-Verified Base Snapshot + Mixed-Version Submit Guard
// =============================================================================

describe("Round 4 Blocker #2 — Verified base snapshot & mixed-version submit guard", () => {
  it.each([true, false])(
    "2-R4: background refreshes keep edit locked after purged-quote card swap (sameVersion=%s)",
    async (sameVersion) => {
      let seq = 1;
      const old = makeSessionMemory("A", 0, "evt-r4-0", {
        versionId: "v1",
        quote: "替换前原话",
        sourceState: "unmatched",
      });
      const changed = sameVersion
        ? makeSessionMemory("A", 0, "evt-r4-0", {
            versionId: "v1",
            sourceState: "purged",
          })
        : makeSessionMemory("A", 0, "evt-r4-0", {
            versionId: "v2",
            contentHash: "2".repeat(64),
            quote: "不同的原话",
            body: "新版正文没有出现过",
          });

      const submit = vi.fn(async () => ({
        outcome: "version_conflict" as const,
        detail: { memory_id: "A", head_version_id: "v2" },
      }));
      renderConversations({
        sessionMemories: async () => memPage(seq === 1 ? old : changed),
        daemonStatus: async () => makeDaemonStatus({ latest_seq: seq }),
        editAndApprove: submit,
      });

      fireEvent.click(await findBtn("改后批准"));
      fireEvent.change(await screen.findByLabelText("正文"), { target: { value: "保留旧草稿" } });

      // Refresh #1: quote gone -> drops old quote & locks Save
      seq += 1;
      fireEvent(window, new Event("focus"));
      await screen.findByText("这段对话的待审记忆刚才在别处发生了变化");
      expect(await findBtn("保存并批准")).toBeDisabled();
      expect(document.body.textContent).not.toContain("替换前原话");

      // Refresh #2 & #3: STILL different from user-verified base -> MUST stay locked!
      seq += 1;
      fireEvent(window, new Event("focus"));
      seq += 1;
      fireEvent(window, new Event("focus"));
      await act(async () => {
        await new Promise((r) => setTimeout(r, 30));
      });
      expect(screen.getByText("这段对话的待审记忆刚才在别处发生了变化")).toBeInTheDocument();
      expect(screen.getByRole("button", { name: "保存并批准" })).toBeDisabled();
      fireEvent.click(screen.getByRole("button", { name: "保存并批准" }));
      expect(submit).not.toHaveBeenCalled();
    },
  );

  it("2-revert-unlock: unlocks automatically ONLY when fresh server snapshot returns to exact match with user-verified base", async () => {
    let seq = 1;
    let state: "v1" | "v2" = "v1";
    const v1 = makeSessionMemory("A", 0, "evt-r4-0", {
      versionId: "v1",
      quote: "最初原话",
      sourceState: "unmatched",
    });
    const v2 = makeSessionMemory("A", 0, "evt-r4-0", {
      versionId: "v2",
      contentHash: "2".repeat(64),
      quote: "变更原话",
      body: "变更正文",
    });

    renderConversations({
      sessionMemories: async () => memPage(state === "v1" ? v1 : v2),
      daemonStatus: async () => makeDaemonStatus({ latest_seq: seq }),
    });

    fireEvent.click(await findBtn("改后批准"));
    fireEvent.change(await screen.findByLabelText("正文"), { target: { value: "用户草稿" } });

    state = "v2";
    seq += 1;
    fireEvent(window, new Event("focus"));
    await screen.findByText("这段对话的待审记忆刚才在别处发生了变化");
    expect(screen.getByRole("button", { name: "保存并批准" })).toBeDisabled();

    // Still v2 on next refresh -> stays locked
    seq += 1;
    fireEvent(window, new Event("focus"));
    await act(async () => {
      await new Promise((r) => setTimeout(r, 20));
    });
    expect(screen.getByRole("button", { name: "保存并批准" })).toBeDisabled();

    // Reverts to exact v1 -> unlocks cleanly!
    state = "v1";
    seq += 1;
    fireEvent(window, new Event("focus"));
    await waitFor(() => expect(screen.getByRole("button", { name: "保存并批准" })).toBeEnabled());
  });

  it("2-mixed-version-blocked: refuses to send editAndApprove when draft expectedVersion differs from current item head_version_id on BOTH ConversationsPage and PendingReviewsPage", async () => {
    // Part 1: PendingReviewsPage — remount after presence mask restores draft(v1) while server now has v2
    let verified = true;
    let ver = "v1";
    const submitPr = vi.fn(async () => ({
      outcome: "version_conflict" as const,
      detail: { memory_id: "mem-mix", head_version_id: "v2" },
    }));
    const prItem = () =>
      makePendingItem({
        memory_id: "mem-mix",
        head_version_id: ver,
        head_content_hash: (ver === "v1" ? "1" : "2").repeat(64),
        head_title: "混用测试",
        head_body: ver === "v1" ? "第一版短正文" : "第二版短正文",
      });
    const tPr = createFakeTransport({
      accessPolicy: async () => makeAccessPolicy({ require_terminal: true }),
      presenceStatus: async () =>
        makePresence({ verified, expires_at: verified ? Date.now() + 300_000 : null }),
      endVerification: async () => {
        verified = false;
      },
      verifyPresence: async () => {
        verified = true;
        ver = "v2";
        return makePresence({ verified: true, expires_at: Date.now() + 300_000 });
      },
      listPendingReviews: async () => ({ items: [prItem()], total: 1, next_cursor: null }),
      editAndApprove: submitPr,
      memoryDetail: async () => ({
        outcome: "found",
        detail: makeMemoryDetail({
          memory_id: "mem-mix",
          head_version_id: "v2",
          head_state: "proposed",
          effective_version_id: null,
          effective_basis: null,
          version: {
            ...makeMemoryDetail().version,
            version_id: "v2",
            content_hash: "2".repeat(64),
            title: "混用测试",
            body: "第二版短正文",
          },
        }),
      }),
    });

    const prView = render(<App transport={tPr} />);
    fireEvent.click(await findBtn("改后批准"));
    fireEvent.change(await screen.findByLabelText("正文"), { target: { value: "我的短草稿" } });
    fireEvent.click(await findBtn(/点击手动结束验证/));
    fireEvent.click(await findBtn("验证后查看"));
    await screen.findByDisplayValue("我的短草稿");

    // Draft has expectedVersion=v1 while restored item is v2 -> MUST send ZERO requests & open conflict!
    fireEvent.click(await findBtn("保存并批准"));
    await screen.findByText("第二版短正文");
    expect(submitPr).not.toHaveBeenCalled();
    prView.unmount();

    // Part 2: ConversationsPage — remount after presence mask restores draft(v1) while session now has v2
    verified = true;
    ver = "v1";
    const submitConv = vi.fn(async () => ({
      outcome: "version_conflict" as const,
      detail: { memory_id: "A", head_version_id: "v2" },
    }));
    renderConversations({
      accessPolicy: async () => makeAccessPolicy({ require_terminal: true }),
      presenceStatus: async () =>
        makePresence({ verified, expires_at: verified ? Date.now() + 300_000 : null }),
      endVerification: async () => {
        verified = false;
      },
      verifyPresence: async () => {
        verified = true;
        ver = "v2";
        return makePresence({ verified: true, expires_at: Date.now() + 300_000 });
      },
      sessionMemories: async () =>
        memPage(
          makeSessionMemory("A", 0, "evt-r4-0", {
            versionId: ver,
            contentHash: (ver === "v1" ? "1" : "2").repeat(64),
            body: ver === "v1" ? "第一版短正文" : "第二版短正文",
          }),
        ),
      editAndApprove: submitConv,
    });

    fireEvent.click(await findBtn("改后批准"));
    fireEvent.change(await screen.findByLabelText("正文"), { target: { value: "对话页草稿" } });
    fireEvent.click(await findBtn(/点击手动结束验证/));
    fireEvent.click(await findBtn("验证后查看"));
    await screen.findByDisplayValue("对话页草稿");
    expect(screen.getByRole("button", { name: "保存并批准" })).toBeDisabled();
    fireEvent.click(screen.getByRole("button", { name: "保存并批准" }));
    expect(submitConv).not.toHaveBeenCalled();
  });
});

// =============================================================================
// Blocker #3: Complete Conflict Panel in InlineEditor (Conversations + PendingReviews)
// =============================================================================

describe("Round 4 Blocker #3 — Complete conflict panel with changed markers (R2 + PendingReviews)", () => {
  it("3-R2-conv: displays new reason, 2038 validity, category/stance, evidence, supersede, archive, hidden chars and marks changed items BEFORE rebase confirmation", async () => {
    const v1 = makeSessionMemory("A", 0, "evt-r4-0", {
      versionId: "v1",
      body: "原始正文",
      reason: "旧理由",
      category: "preference",
      stance: "affirmed",
    });
    const v2 = makeSessionMemory("A", 0, "evt-r4-0", {
      versionId: "v2",
      contentHash: "2".repeat(64),
      body: "已看到的第二版",
      reason: "第二版理由",
    });
    const v3 = makeSessionMemory("A", 0, "evt-r4-0", {
      versionId: "v3",
      contentHash: "3".repeat(64),
      body: v2.body,
      reason: "本次需要核对的新理由",
      category: "decision",
      stance: "rejected",
      validFrom: Date.UTC(2038, 1, 2),
      hiddenChars: true,
    });
    v3.evidence = [];
    v3.pending!.head_evidence = [];

    let stage = 0;
    const delayed = deferred<ReturnType<typeof memPage>>();
    renderConversations({
      sessionMemories: async () => (stage === 0 ? memPage(v1) : delayed.promise),
      editAndApprove: async () => {
        stage += 1;
        return { outcome: "version_conflict", detail: { memory_id: "A", head_version_id: "v2" } };
      },
      listPendingReviews: async () => ({ items: [v2.pending!], total: 1, next_cursor: null }),
      memoryDetail: async () => ({
        outcome: "found",
        detail: makeMemoryDetail({
          memory_id: "A",
          head_version_id: "v2",
          head_state: "proposed",
          effective_version_id: null,
          effective_basis: null,
          version: {
            ...makeMemoryDetail().version,
            version_id: "v2",
            content_hash: "2".repeat(64),
            title: v2.memory.title,
            body: v2.body,
            reason: "第二版理由",
          },
        }),
      }),
    });

    fireEvent.click(await findBtn("改后批准"));
    fireEvent.change(await screen.findByLabelText("正文"), { target: { value: "我的修改" } });
    fireEvent.click(await findBtn("保存并批准"));
    await screen.findByText("已看到的第二版");
    fireEvent.click(await findBtn("基于此最新版本继续提交我的修改"));

    await act(async () => delayed.resolve(memPage(v3)));
    expect(await findBtn("保存并批准")).toBeDisabled();

    // BEFORE confirming v3, ALL changed fields MUST be visible and marked "有变化"!
    const conflictAlert = screen.getByText("这条记忆刚刚更新了新版本，你的草稿已完整保留").closest(
      '[role="alert"]',
    ) as HTMLElement;
    expect(conflictAlert.textContent).toContain("本次需要核对的新理由");
    expect(conflictAlert.textContent).toContain("2038");
    expect(conflictAlert.textContent).toContain("不限");
    expect(conflictAlert.textContent).toContain("决定");
    expect(conflictAlert.textContent).toContain("不要采用");
    expect(conflictAlert.textContent).toContain("没有依据");
    expect(conflictAlert.textContent).toContain("已自动过滤不可见字符");
    expect(within(conflictAlert).getAllByText("有变化").length).toBeGreaterThanOrEqual(4);
  });

  it("3-pending: PendingReviewsPage conflict panel also shows full fields and changed markers", async () => {
    const v1 = makePendingItem({
      memory_id: "mem-pr-c",
      head_version_id: "v1",
      head_content_hash: "1".repeat(64),
      head_title: "待审冲突标题",
      head_body: "待审冲突正文",
      head_category: "preference",
      head_stance: "affirmed",
      head_reason: "旧理由",
    });
    const v2Detail = makeMemoryDetail({
      memory_id: "mem-pr-c",
      head_version_id: "v2",
      head_state: "proposed",
      effective_version_id: null,
      effective_basis: null,
      pending_archive_proposal: {
        review_id: "rev-arch-1",
        version_id: "v2",
        reason: "已有替代方案，建议归档",
        recorded_at: FIXTURE_NOW,
        hidden_chars: false,
      },
      pending_supersede: {
        memory_id: "mem-old-target",
        head_version_id: "ver-old-1",
        effective_version_id: "ver-old-1",
        effective_basis: "human_approved",
        is_pinned: false,
        superseded_by: null,
      },
      version: {
        ...makeMemoryDetail().version,
        version_id: "v2",
        content_hash: "2".repeat(64),
        category: "workflow",
        stance: "rejected",
        title: "待审冲突标题",
        body: "待审冲突正文",
        reason: "待审页新理由",
        valid_from: Date.UTC(2038, 4, 10),
        evidence: [],
      },
    });

    const t = createFakeTransport({
      listPendingReviews: async () => ({ items: [v1], total: 1, next_cursor: null }),
      editAndApprove: async () => ({
        outcome: "version_conflict",
        detail: { memory_id: "mem-pr-c", head_version_id: "v2" },
      }),
      memoryDetail: async () => ({ outcome: "found", detail: v2Detail }),
    });

    render(<App transport={t} />);
    fireEvent.click(await findBtn("改后批准"));
    fireEvent.change(await screen.findByLabelText("正文"), { target: { value: "待审页修改" } });
    fireEvent.click(await findBtn("保存并批准"));

    const conflictAlert = (
      await screen.findByText("这条记忆刚刚更新了新版本，你的草稿已完整保留")
    ).closest('[role="alert"]') as HTMLElement;
    expect(conflictAlert.textContent).toContain("待审页新理由");
    expect(conflictAlert.textContent).toContain("2038");
    expect(conflictAlert.textContent).toContain("不限");
    expect(conflictAlert.textContent).toContain("流程");
    expect(conflictAlert.textContent).toContain("不要采用");
    expect(conflictAlert.textContent).toContain("没有依据");
    expect(conflictAlert.textContent).toContain("mem-old-target");
    expect(conflictAlert.textContent).toContain("已有替代方案，建议归档");
    expect(within(conflictAlert).getAllByText("有变化").length).toBeGreaterThanOrEqual(5);
  });
});

// =============================================================================
// Blocker #4: Purged Sessions Drop Out-of-Window Pages + Unshrunk Pagination Count
// =============================================================================

describe("Round 4 Blocker #4 — Purged session replacement & unshrunk pagination counts (P3, P4, P5)", () => {
  it("4-P3: pagination with reduced total NEVER shrinks stored total so next refresh drops out-of-window purged row", () => {
    const base = { epoch: 2, events: range(60, 120), total: 120, humanTotal: 60, hasBefore: true, hasAfter: false };
    const pre = eventWindowReducer(base, {
      type: "prepend_before",
      expectedEpoch: 2,
      items: range(0, 60),
      total: 119,
      humanTotal: 59,
      hasBefore: false,
    });
    expect(pre.total).toBe(120);
    expect(pre.humanTotal).toBe(60);

    const next = eventWindowReducer(pre, {
      type: "merge_refresh",
      expectedEpoch: 2,
      fresh: evtPage(range(0, 60), { total: 119, human_total: 59, has_after: true }).detail,
      onlyHuman: false,
    });
    expect(next.events.map((e) => e.ordinal)).not.toContain(100);
    expect(next.events).toHaveLength(60);
    expect(next.hasAfter).toBe(true);
    expect(next.epoch).toBe(3);
  });

  it("4-P4: out-of-window human deletion + assistant append drops unverified pages when humanTotal decreases", () => {
    const base = { epoch: 2, events: range(0, 120), total: 120, humanTotal: 60, hasBefore: false, hasAfter: false };
    const live = [
      ...base.events.filter((e) => e.ordinal !== 100),
      makeEvent(120, { role: "assistant", author_kind: "agent" }),
    ];
    const next = eventWindowReducer(base, {
      type: "merge_refresh",
      expectedEpoch: 2,
      fresh: evtPage(live.slice(0, 60), {
        total: live.length,
        human_total: live.filter((e) => e.author_kind === "human").length,
        has_after: true,
      }).detail,
      onlyHuman: false,
    });
    expect(next.events.some((e) => e.ordinal === 100)).toBe(false);
    expect(next.hasAfter).toBe(true);
    expect(next.epoch).toBe(3);
  });

  it("4-P5: real component drops purged #100 after pagination received reduced total and refresh ran", async () => {
    let gone = false;
    const live = range(0, 120).filter((ev) => ev.ordinal !== 100);
    const api = vi.fn(async ({ position }: { position: { kind: string; event_id?: string } }) => {
      if (position.kind === "end") return evtPage(range(60, 120), { total: 120, human_total: 60, has_before: true });
      if (position.kind === "before") return evtPage(live.slice(0, 60), { total: live.length, human_total: 59, has_after: true });
      const anchor = Number(position.event_id!.split("-").at(-1));
      const start = Math.max(0, anchor - 29);
      return evtPage(live.slice(start, start + 60), {
        has_before: start > 0,
        total: live.length,
        human_total: 59,
        has_after: true,
      });
    });

    renderConversations({
      sessionEvents: api,
      sessionMemories: async () => memPage(),
      daemonStatus: async () => makeDaemonStatus({ latest_seq: gone ? 2 : 1 }),
      listSessions: async () => ({
        items: [
          makeSession({
            title: gone ? null : "旧会话",
            event_count: gone ? 119 : 120,
            human_count: gone ? 59 : 60,
            text_purged: gone,
          }),
        ],
        total: 1,
        next_cursor: null,
      }),
    });

    const btn = await findBtn("加载更早的消息");
    gone = true;
    fireEvent.click(btn);
    await screen.findByText("第 0 条用户消息");

    fireEvent(window, new Event("focus"));
    await screen.findByText("这段对话的正文内容已被清理。");

    const scroller = document.querySelector(".conv-scroll")!;
    const height = Number.parseFloat((document.querySelector(".conv-stage") as HTMLElement).style.height);
    scroller.scrollTop = height * 0.82;
    fireEvent.scroll(scroller);
    expect(screen.queryByText("第 100 条用户消息")).toBeNull();
  });

  it("4-text-purged-immediate: flipping active session text_purged from false to true immediately replaces window without waiting for another seq", async () => {
    let purged = false;
    let listCalls = 0;
    const listGate = deferred<{ items: SessionListItemView[]; total: number; next_cursor: null }>();
    const live = range(0, 120).filter((e) => e.ordinal !== 100);
    let seq = 1;

    const api = vi.fn(async ({ position }: { position: { kind: string; event_id?: string } }) => {
      if (position.kind === "end") return evtPage(range(60, 120), { total: 120, human_total: 60, has_before: true });
      if (position.kind === "before") return evtPage(range(0, 60), { total: 120, human_total: 60, has_after: true });
      // When refresh runs BEFORE listSessions finishes, return same total/humanTotal to prove
      // `text_purged: false -> true` itself triggers the immediate replacement refresh!
      if (!purged) return evtPage(range(0, 60), { total: 120, human_total: 60, has_after: true });
      return evtPage(live.slice(0, 60), { total: 120, human_total: 60, has_after: true });
    });

    renderConversations({
      sessionEvents: api,
      sessionMemories: async () => memPage(),
      daemonStatus: async () => makeDaemonStatus({ latest_seq: seq }),
      listSessions: async () => {
        listCalls += 1;
        if (listCalls === 1) return { items: [makeSession({ event_count: 120, text_purged: false })], total: 1, next_cursor: null };
        return listGate.promise;
      },
    });

    fireEvent.click(await findBtn("加载更早的消息"));
    await screen.findByText("第 0 条用户消息");

    // Focus bumps seq: refresh runs while listSessions is still deferred (text_purged still false)
    seq = 2;
    fireEvent(window, new Event("focus"));
    await waitFor(() => expect(listCalls).toBe(2));

    // Now listSessions resolves with text_purged=true (WITHOUT any seq=3!) -> MUST refresh & drop [60..119]!
    purged = true;
    await act(async () =>
      listGate.resolve({
        items: [makeSession({ event_count: 120, text_purged: true })],
        total: 1,
        next_cursor: null,
      }),
    );
    await screen.findByText("这段对话的正文内容已被清理。");
    await waitFor(() =>
      expect(api.mock.calls.filter((c) => c[0].position.kind === "around").length).toBeGreaterThanOrEqual(2),
    );
    const scroller = document.querySelector(".conv-scroll")!;
    const height = Number.parseFloat((document.querySelector(".conv-stage") as HTMLElement).style.height);
    scroller.scrollTop = height * 0.85;
    fireEvent.scroll(scroller);
    expect(screen.queryByText("第 100 条用户消息")).toBeNull();
  });

  it("4-text-purged-late-page: in a text_purged session, a late pagination response from before refresh cannot resurrect dropped messages", async () => {
    const lateBefore = deferred<ReturnType<typeof evtPage>>();
    let seq = 1;
    renderConversations({
      daemonStatus: async () => makeDaemonStatus({ latest_seq: seq }),
      listSessions: async () => ({
        items: [makeSession({ event_count: 120, text_purged: true })],
        total: 1,
        next_cursor: null,
      }),
      sessionMemories: async () => memPage(),
      sessionEvents: async ({ position }) => {
        if (position.kind === "before") return lateBefore.promise;
        return evtPage(range(60, 120), { total: 120, has_before: true, has_after: false });
      },
    });

    fireEvent.click(await findBtn("加载更早的消息"));
    // Trigger refresh on text_purged session -> replaces window and bumps epoch!
    seq = 2;
    fireEvent(window, new Event("focus"));
    await act(async () => {
      await new Promise((r) => setTimeout(r, 30));
    });

    // Late pre-refresh pagination resolves -> MUST be discarded!
    await act(async () =>
      lateBefore.resolve(evtPage(range(0, 60), { total: 120, has_before: false, has_after: true })),
    );
    expect(screen.queryByText("第 0 条用户消息")).toBeNull();
  });
});

// =============================================================================
// Blocker #5: Single Unified handleEventGone(eventId) (P1, P2, P6)
// =============================================================================

describe("Round 4 Blocker #5 — Unified handleEventGone (P1, P2, P6)", () => {
  it("5-P1: only_human toggle removes missing anchor immediately BEFORE fallback end call fails", async () => {
    let stage = 0;
    const api = vi.fn(async ({ position }: { position: { kind: string; event_id?: string } }) => {
      if (!stage) return evtPage([makeEvent(0)]);
      if (position.kind === "around") return { outcome: "event_not_in_session" as const };
      throw { kind: "daemon_error", message: "读取失败" };
    });

    renderConversations({ sessionEvents: api, sessionMemories: async () => memPage() });
    await screen.findByText("第 0 条用户消息");
    stage += 1;
    fireEvent.click(screen.getByLabelText("只看我说的"));
    await waitFor(() => expect(api).toHaveBeenCalledTimes(3));
    expect(screen.queryByText("第 0 条用户消息")).toBeNull();
  });

  it("5-P2: gap fill receiving event_not_found immediately removes event and ALL rendered slices", async () => {
    const ev = makeEvent(0, { text: "已经清理的首段", next_text_from: 4000, total_chars: 11000 });
    const m = makeSessionMemory("A", 0, ev.event_id, { quote: "已经清理的末段" });
    m.evidence[0]!.evidence.span = { char_start: 9000, char_end: 9007 };
    const api = vi.fn(async ({ text_from }: { text_from?: number }) =>
      text_from === 4000
        ? ({ outcome: "event_not_found" as const })
        : ({
            outcome: "found" as const,
            detail: {
              session_id: "ses-r4-1",
              provider: "claude_code",
              native_session_id: "nat-r4-1",
              project_id: "proj-1",
              before: [],
              event: {
                ...ev,
                text_from: text_from ?? 0,
                text: "已经清理的末段-切片正文",
                next_text_from: null,
              },
              after: [],
              hidden_chars: false,
            },
          }),
    );

    renderConversations({
      sessionEvents: async () => evtPage([ev]),
      sessionMemories: async () => memPage(m),
      eventContext: api,
    });
    await findBtn("补齐跳过的文字");
    expect(document.querySelector(".conv-msg-slot")?.textContent).toContain("已经清理的末段-切片正文");
    fireEvent.click(screen.getByRole("button", { name: "补齐跳过的文字" }));
    await waitFor(() => expect(api).toHaveBeenCalledTimes(2));
    await waitFor(() => expect(document.querySelector(".conv-msg-slot")).toBeNull());
    expect(document.body.textContent).not.toContain("已经清理的首段");
    expect(document.body.textContent).not.toContain("已经清理的末段-切片正文");
  });

  it("5-P6: automatic quote seek receiving event_not_found immediately removes event and first chunk", async () => {
    const ev = makeEvent(0, { text: "首段还留在屏幕里", next_text_from: 4000, total_chars: 11000 });
    const m = makeSessionMemory("A", 0, ev.event_id, { quote: "原话在末段" });
    const api = vi.fn(async () => ({ outcome: "event_not_found" as const }));

    renderConversations({
      sessionEvents: async () => evtPage([ev]),
      sessionMemories: async () => memPage(m),
      eventContext: api,
    });
    await waitFor(() => expect(api).toHaveBeenCalledTimes(1));
    await waitFor(() => expect(document.body.textContent).not.toContain(ev.text));
  });
});

// =============================================================================
// Non-blocking #1 (V2), #2 (R5), #4 (R3)
// =============================================================================

describe("Round 4 Non-blocking fixes (#1 V2, #2 R5, #4 R3)", () => {
  it("NB1-V2: successful verification bumps mask epoch so pre-verification poll cannot re-mask screen", async () => {
    const delayed = deferred<ReturnType<typeof makeDaemonStatus>>();
    let phase = 0;
    const status = vi.fn(async () => (phase === 1 ? delayed.promise : makeDaemonStatus()));
    const valid = () =>
      makePresence({ verified: true, expires_at: Date.now() + 300_000, remaining_ms: 300_000 });

    renderConversations({
      accessPolicy: async () => makeAccessPolicy({ require_terminal: true }),
      presenceStatus: async () => (phase === 2 ? valid() : makePresence()),
      verifyPresence: async () => valid(),
      daemonStatus: status,
    });

    await findBtn("验证后查看");
    phase = 1;
    fireEvent(window, new Event("focus"));
    await waitFor(() => expect(status).toHaveBeenCalledTimes(2));

    phase = 2;
    fireEvent.click(await findBtn("验证后查看"));
    await screen.findByText("记忆正文 A");

    // Pre-verification poll settles AFTER verification succeeded -> MUST NOT re-mask!
    await act(async () => delayed.resolve(makeDaemonStatus()));
    expect(screen.queryByRole("button", { name: "验证后查看" })).toBeNull();
    expect(screen.getByText("记忆正文 A")).toBeInTheDocument();
  });

  it("NB2-R5: restricted draft does NOT lock dock selection — clicking Next switches to B while keeping A draft preserved", async () => {
    const v1 = makeSessionMemory("A", 0, "evt-r4-0", { versionId: "v1", body: "原始正文" });
    const v2 = makeSessionMemory("A", 0, "evt-r4-0", {
      versionId: "v2",
      contentHash: "2".repeat(64),
      body: "已看到的第二版",
    });
    v2.pending!.head_supersedes_memory_id = "X";
    const cardB = makeSessionMemory("B", 0, "evt-r4-0");

    let stage = 0;
    const delayed = deferred<ReturnType<typeof memPage>>();
    renderConversations({
      sessionMemories: async () => (stage === 0 ? memPage(v1) : delayed.promise),
      editAndApprove: async () => {
        stage += 1;
        return { outcome: "version_conflict", detail: { memory_id: "A", head_version_id: "v2" } };
      },
      listPendingReviews: async () => ({ items: [v2.pending!], total: 1, next_cursor: null }),
      memoryDetail: async () => ({
        outcome: "found",
        detail: makeMemoryDetail({
          memory_id: "A",
          head_version_id: "v2",
          head_state: "proposed",
          effective_version_id: null,
          effective_basis: null,
          version: {
            ...makeMemoryDetail().version,
            version_id: "v2",
            content_hash: "2".repeat(64),
            title: v2.memory.title,
            body: v2.body,
          },
        }),
      }),
    });

    fireEvent.click(await findBtn("改后批准"));
    fireEvent.change(await screen.findByLabelText("正文"), { target: { value: "第一次修改" } });
    fireEvent.click(await findBtn("保存并批准"));
    await screen.findByText("已看到的第二版");
    fireEvent.click(await findBtn("基于此最新版本继续提交我的修改"));

    await act(async () => delayed.resolve(memPage(v2, cardB)));
    expect(await screen.findByLabelText("保留的草稿正文")).toHaveValue("第一次修改");

    fireEvent.click(await findBtn("下一条待审"));
    const dock = screen.getByRole("toolbar");
    expect(dock.textContent).toContain("第 2 条待审，共 2 条");
    expect(dock.textContent).toContain("记忆标题 B");
    expect(within(dock).getByRole("button", { name: "批准" })).toBeInTheDocument();
    expect(screen.getByLabelText("保留的草稿正文")).toHaveValue("第一次修改");
  });

  it("NB4-R3: new conflict during rebase updates screen to remove vanished sibling and purged quote before locking submit", async () => {
    const old = makeSessionMemory("A", 0, "evt-r4-0", {
      quote: "冲突前旧引文",
      sourceState: "unmatched",
    });
    const sibling = makeSessionMemory("B", 0, "evt-r4-0", { body: "已删除的相邻卡" });
    const v2 = makeSessionMemory("A", 0, "evt-r4-0", {
      versionId: "v2",
      body: "待核对第二版",
      contentHash: "2".repeat(64),
      quote: "冲突前旧引文",
      sourceState: "unmatched",
    });
    const next = makeSessionMemory("A", 0, "evt-r4-0", {
      versionId: "v2",
      body: "待核对第二版",
      contentHash: "2".repeat(64),
      sourceState: "purged",
    });

    let first = true;
    renderConversations({
      sessionMemories: async () => (first ? memPage(old, sibling) : memPage(next)),
      editAndApprove: async () => ({
        outcome: "version_conflict",
        detail: { memory_id: "A", head_version_id: "v2" },
      }),
      listPendingReviews: async () => ({ items: [v2.pending!], total: 1, next_cursor: null }),
      memoryDetail: async () => ({
        outcome: "found",
        detail: makeMemoryDetail({
          memory_id: "A",
          head_version_id: "v2",
          head_state: "proposed",
          effective_version_id: null,
          effective_basis: null,
          version: {
            ...makeMemoryDetail().version,
            version_id: "v2",
            body: v2.body,
            title: v2.memory.title,
            content_hash: "2".repeat(64),
          },
        }),
      }),
    });

    fireEvent.click(await findBtn("改后批准"));
    fireEvent.change(await screen.findByLabelText("正文"), { target: { value: "正常草稿" } });
    fireEvent.click(await findBtn("保存并批准"));
    await screen.findByText(v2.body);

    first = false;
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "基于此最新版本继续提交我的修改" }));
    });

    expect(await findBtn("保存并批准")).toBeDisabled();
    expect(document.body.textContent).not.toContain("冲突前旧引文");
    expect(document.body.textContent).not.toContain("已删除的相邻卡");
    expect(screen.getByLabelText("正文")).toHaveValue("正常草稿");
  });
});
