import { StrictMode } from "react";
import { act, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { afterEach, describe, expect, it, vi } from "vitest";
import { App } from "../App";
import type {
  PendingReviewItemView,
  SearchInput,
  SearchResultView,
  SessionEventItemView,
  SessionListItemView,
  SessionMemoryItemView,
} from "../bindings";
import { runMockSearch, sliceMockRawEvent, type MockRawEvent } from "../mock/mockSessions";
import {
  concatenateSlices,
  fetchGapFillSlices,
  fetchLongEventQuoteSlice,
  getContiguousRunEnd,
  initLongMessageChunks,
  mergeTextSlice,
  sliceFromEventText,
  stitchGapFill,
} from "../utils/longMessage";
import {
  createFakeTransport,
  makeAccessPolicy,
  makeDaemonStatus,
  makePendingItem,
  makePresence,
} from "./testHelpers";

function deferred<T>() {
  let resolve!: (val: T) => void;
  let reject!: (err: unknown) => void;
  const promise = new Promise<T>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

function makeSession(overrides: Partial<SessionListItemView> = {}): SessionListItemView {
  const now = Date.now();
  return {
    session_id: "ses-fix-1",
    provider: "claude_code",
    native_session_id: "nat-fix-1",
    title: "回归测试会话",
    title_source: "native",
    project_id: "proj-1",
    started_at: now - 300_000,
    last_event_at: now - 10_000,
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
    event_id: `evt-fix-${ordinal}`,
    ordinal,
    role: isHuman ? "user" : "assistant",
    author_kind: isHuman ? "human" : "agent",
    occurred_at: Date.now() - (100 - ordinal) * 1000,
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

function makeSessionPendingMemory(
  id: string,
  ordinal: number,
  eventId: string,
  opts: {
    title?: string;
    body?: string;
    versionId?: string;
    contentHash?: string;
    quote?: string;
    effectiveBody?: string | null;
    inSession?: boolean;
    sourceState?: "matched" | "unmatched";
    pendingOverride?: PendingReviewItemView | null;
  } = {},
): SessionMemoryItemView {
  const title = opts.title ?? `记忆标题 ${id}`;
  const body = opts.body ?? `记忆正文 ${id}`;
  const versionId = opts.versionId ?? `ver-${id}-1`;
  const contentHash = opts.contentHash ?? `${id}-hash-1`.padEnd(64, "a");
  const quote = opts.quote ?? `第 ${ordinal} 条用户消息`;
  const pending: PendingReviewItemView | null =
    opts.pendingOverride !== undefined
      ? opts.pendingOverride
      : makePendingItem({
          memory_id: id,
          head_version_id: versionId,
          head_content_hash: contentHash,
          head_title: title,
          head_body: body,
          head_recorded_at: Date.now() - (50 - ordinal) * 1000,
          effective_version_id: opts.effectiveBody ? `eff-${id}` : null,
          effective_basis: opts.effectiveBody ? "human_approved" : null,
          effective_detail: opts.effectiveBody
            ? {
                version_id: `eff-${id}`,
                title,
                body: opts.effectiveBody,
                category: "preference",
                stance: "affirmed",
                reason: "旧版本",
                content_hash: "e".repeat(64),
                recorded_at: Date.now() - 86_400_000,
                valid_from: null,
                valid_to: null,
                expires_at: null,
                evidence: [],
                hidden_chars: false,
              }
            : null,
          head_evidence: [
            {
              ord: 0,
              quote,
              event_id: eventId,
              source_state: opts.sourceState ?? "matched",
              span: { char_start: 0, char_end: quote.length },
              denial_reasons: [{ code: "body_does_not_match_quote", label: "正文和原话不同" }],
              gate_version: 1,
              checked_at: Date.now(),
              hidden_chars: false,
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
      category: "preference",
      stance: "affirmed",
      title,
      body_excerpt: body.slice(0, 80),
      body_chars: Array.from(body).length,
      head_state: pending ? "proposed" : "active",
      effective_basis: pending ? (opts.effectiveBody ? "human_approved" : null) : "human_approved",
      has_pending_update: Boolean(pending && opts.effectiveBody),
      pinned: false,
      archived_at: null,
      superseded_by: null,
      valid_from: null,
      valid_to: null,
      expires_at: null,
      active_now: true,
      recorded_at: Date.now() - (50 - ordinal) * 1000,
      approved_at: pending ? null : Date.now(),
      provider: "claude_code",
      hidden_chars: false,
    },
    body,
    is_head: true,
    is_effective: !pending,
    head_state: pending ? "proposed" : "active",
    submitted_here: true,
    submitted_provider: "claude_code",
    submitted_native_session_id: "nat-fix-1",
    effective_body: opts.effectiveBody
      ? { version_id: `eff-${id}`, body: opts.effectiveBody, hidden_chars: false }
      : null,
    evidence: [
      {
        evidence: {
          ord: 0,
          quote,
          event_id: eventId,
          source_state: opts.sourceState ?? "matched",
          span: { char_start: 0, char_end: quote.length },
          denial_reasons: [{ code: "body_does_not_match_quote", label: "正文和原话不同" }],
          gate_version: 1,
          checked_at: Date.now(),
          hidden_chars: false,
        },
        in_session: opts.inSession ?? true,
        ordinal,
      },
    ],
    placement: { event_id: eventId, ordinal },
    pending,
    hidden_chars: false,
  };
}

afterEach(() => {
  vi.restoreAllMocks();
  vi.useRealTimers();
});

describe("D2 review fixes (A1-A11)", () => {
  // ---------------------------------------------------------------------------
  // A1: Background change check must watch actual activePendingItem (even when
  // activePendingMemoryId === null) and the edited draft memory.
  // ---------------------------------------------------------------------------
  it("A1: locks and refuses silent replacement when default first pending item changes on background refresh", async () => {
    const ses = makeSession();
    const events = [makeEvent(0), makeEvent(1)];
    let version = 1;
    let latestSeq = 100;

    const transport = createFakeTransport({
      daemonStatus: async () =>
        makeDaemonStatus({
          latest_seq: latestSeq,
          pending_reviews: 1,
        }),
      listSessions: async () => ({ items: [ses], total: 1, next_cursor: null }),
      sessionEvents: async () => ({
        outcome: "found",
        detail: {
          items: events,
          total: 2,
          human_total: 1,
          has_before: false,
          has_after: false,
          hidden_chars: false,
        },
      }),
      sessionMemories: async () => {
        const mem = makeSessionPendingMemory("mem-a1", 0, "evt-fix-0", {
          title: "默认第一条待审",
          body: version === 1 ? "原始版本正文 V1" : "别处偷偷修改的新正文 V2",
          versionId: `ver-a1-${version}`,
          contentHash: `${version}`.repeat(64),
        });
        return {
          outcome: "found",
          detail: { items: [mem], total: 1, pending_total: 1, next_cursor: null },
        };
      },
    });

    render(
      <App
        transport={transport}
        initialOptions={{ initialPage: "conversations" }}
      />,
    );

    // Wait for default first item (activePendingMemoryId is null!) to render.
    await screen.findByText("原始版本正文 V1");

    // Simulate external change + background refresh via focus event bumping latest_seq.
    version = 2;
    latestSeq = 101;
    fireEvent(window, new Event("focus"));

    // Must lock with stale warning AND keep V1 displayed (never silently swap in V2!).
    await screen.findByText("这段对话的待审记忆刚才在别处发生了变化");
    expect(screen.getByText("原始版本正文 V1")).toBeInTheDocument();
    expect(screen.queryByText("别处偷偷修改的新正文 V2")).not.toBeInTheDocument();
    expect(screen.getByRole("button", { name: "批准" })).toBeDisabled();

    // Re-read V2, start editing while activePendingMemoryId is STILL null, then trigger V3 externally:
    // draft must stay intact and save button must lock!
    const user = userEvent.setup();
    await user.click(screen.getByRole("button", { name: "重新读取" }));
    await screen.findByText("别处偷偷修改的新正文 V2");
    await user.click(screen.getByRole("button", { name: "改后批准" }));
    const bodyBox = screen.getByLabelText("正文") as HTMLTextAreaElement;
    await user.clear(bodyBox);
    await user.type(bodyBox, "用户正在编辑的草稿");

    version = 3;
    latestSeq = 102;
    fireEvent(window, new Event("focus"));
    await screen.findByText("这段对话的待审记忆刚才在别处发生了变化");
    expect((screen.getByLabelText("正文") as HTMLTextAreaElement).value).toBe("用户正在编辑的草稿");
    expect(screen.getByRole("button", { name: "保存并批准" })).toBeDisabled();

    // Re-reading would drop the draft, so it must ask first.
    await user.click(screen.getByRole("button", { name: "重新读取" }));
    await screen.findByText("放弃尚未保存的修改？");
    expect((screen.getByLabelText("正文") as HTMLTextAreaElement).value).toBe("用户正在编辑的草稿");
  });

  // Opening another conversation must never keep showing (or let the user act on) the previous
  // conversation's cards, even when a background refresh lands while the new one is loading.
  it("A1b: switching sessions hides old cards at once and a mid-open refresh cannot keep them", async () => {
    const sesA = makeSession({ session_id: "ses-a", title: "会话甲" });
    const sesB = makeSession({ session_id: "ses-b", title: "会话乙" });
    let latestSeq = 100;
    const gateB = deferred<void>();
    let gated = true;

    const transport = createFakeTransport({
      daemonStatus: async () => makeDaemonStatus({ latest_seq: latestSeq, pending_reviews: 2 }),
      listSessions: async () => ({ items: [sesA, sesB], total: 2, next_cursor: null }),
      sessionEvents: async (input) => {
        if (input.session_id === "ses-b" && gated) await gateB.promise;
        return {
          outcome: "found",
          detail: {
            items: [makeEvent(0)],
            total: 1,
            human_total: 1,
            has_before: false,
            has_after: false,
            hidden_chars: false,
          },
        };
      },
      sessionMemories: async (input) => {
        const isB = input.session_id === "ses-b";
        const mem = makeSessionPendingMemory(isB ? "mem-b" : "mem-a", 0, "evt-fix-0", {
          title: isB ? "乙的待审" : "甲的待审",
          body: isB ? "乙的正文" : "甲的正文",
        });
        return {
          outcome: "found",
          detail: { items: [mem], total: 1, pending_total: 1, next_cursor: null },
        };
      },
    });

    render(<App transport={transport} initialOptions={{ initialPage: "conversations" }} />);
    await screen.findByText("甲的正文");

    const user = userEvent.setup();
    await user.click(screen.getByRole("button", { name: /会话乙/ }));
    expect(screen.queryByText("甲的正文")).not.toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "批准" })).not.toBeInTheDocument();

    latestSeq = 101;
    fireEvent(window, new Event("focus"));
    await act(async () => {
      await new Promise((r) => setTimeout(r, 50));
    });
    gated = false;
    await act(async () => {
      gateB.resolve();
    });

    await screen.findByText("乙的正文");
    expect(screen.queryByText("甲的正文")).not.toBeInTheDocument();
    expect(
      screen.queryByText("这段对话的待审记忆刚才在别处发生了变化"),
    ).not.toBeInTheDocument();
  });

  // ---------------------------------------------------------------------------
  // A2: Background reloadActiveSessionMemories must have seq tracking and skip
  // during submit so a slow earlier background response cannot revert an approved card.
  // ---------------------------------------------------------------------------
  it("A2: discards stale in-flight background sessionMemories response that resolves after approve", async () => {
    const ses = makeSession();
    const events = [makeEvent(0)];
    let approved = false;
    let latestSeq = 200;
    let bgCallDeferred: ReturnType<typeof deferred<Awaited<ReturnType<typeof transport.sessionMemories>>>> | null =
      null;
    let memCallCount = 0;

    const transport = createFakeTransport({
      daemonStatus: async () =>
        makeDaemonStatus({
          latest_seq: latestSeq,
          pending_reviews: approved ? 0 : 1,
        }),
      listSessions: async () => ({
        items: [{ ...ses, pending_count: approved ? 0 : 1 }],
        total: 1,
        next_cursor: null,
      }),
      sessionEvents: async () => ({
        outcome: "found",
        detail: {
          items: events,
          total: 1,
          human_total: 1,
          has_before: false,
          has_after: false,
          hidden_chars: false,
        },
      }),
      sessionMemories: async () => {
        memCallCount += 1;
        // 2nd call is triggered by background focus refresh right before approve!
        if (memCallCount === 2) {
          bgCallDeferred = deferred();
          return bgCallDeferred.promise;
        }
        const mem = makeSessionPendingMemory("mem-a2", 0, "evt-fix-0", {
          title: "测试并发刷新记忆",
          body: "短正文",
          pendingOverride: approved ? null : undefined,
        });
        return {
          outcome: "found",
          detail: {
            items: [mem],
            total: 1,
            pending_total: approved ? 0 : 1,
            next_cursor: null,
          },
        };
      },
      approve: async (input) => {
        approved = true;
        return {
          outcome: "approved",
          detail: {
            memory_id: input.memory_id,
            version_id: input.version_id,
            superseded_memory_id: null,
            supersede_declined: false,
          },
        };
      },
    });

    const user = userEvent.setup();
    render(
      <App
        transport={transport}
        initialOptions={{ initialPage: "conversations" }}
      />,
    );

    await screen.findByTestId("conv-card-mem-a2");
    expect(memCallCount).toBe(1);

    // Trigger a slow background refresh BEFORE clicking Approve.
    latestSeq = 201;
    fireEvent(window, new Event("focus"));
    await waitFor(() => expect(bgCallDeferred).not.toBeNull());

    // Now approve -> succeeds & foreground refresh runs (memCallCount === 3).
    await user.click(screen.getByRole("button", { name: "批准" }));
    await waitFor(() =>
      expect(screen.queryByRole("toolbar", { name: "处理这段对话的待审" })).not.toBeInTheDocument(),
    );

    // Now the stale earlier background response resolves with the OLD pending snapshot!
    const staleMem = makeSessionPendingMemory("mem-a2", 0, "evt-fix-0", {
      title: "测试并发刷新记忆",
      body: "短正文",
    });
    await act(async () => {
      bgCallDeferred!.resolve({
        outcome: "found",
        detail: { items: [staleMem], total: 1, pending_total: 1, next_cursor: null },
      });
    });

    // Must NOT revert back to pending or re-show the dock!
    expect(screen.queryByRole("toolbar", { name: "处理这段对话的待审" })).not.toBeInTheDocument();
    expect(screen.queryByText("等你决定，新偏好")).not.toBeInTheDocument();
  });

  // ---------------------------------------------------------------------------
  // A3: Dock must block approve & Enter until card body end actually enters the
  // visible viewport (minus dock height), showing "看这条记忆" button.
  // ---------------------------------------------------------------------------
  it("A3: blocks approve and Enter when card body end is off-screen or behind dock, offers '看这条记忆', and covers update diff cards", async () => {
    const ses = makeSession({ pending_count: 1 });
    const events = [makeEvent(0), makeEvent(1)];
    const updateMem = makeSessionPendingMemory("mem-a3", 0, "evt-fix-0", {
      title: "屏幕外更新卡片",
      body: "新正文内容",
      effectiveBody: "旧正文内容",
    });
    const approveSpy = vi.fn();

    const transport = createFakeTransport({
      listSessions: async () => ({ items: [ses], total: 1, next_cursor: null }),
      sessionEvents: async () => ({
        outcome: "found",
        detail: {
          items: events,
          total: 2,
          human_total: 1,
          has_before: false,
          has_after: false,
          hidden_chars: false,
        },
      }),
      sessionMemories: async () => ({
        outcome: "found",
        detail: { items: [updateMem], total: 1, pending_total: 1, next_cursor: null },
      }),
      approve: async (input) => {
        approveSpy(input);
        return {
          outcome: "approved",
          detail: {
            memory_id: input.memory_id,
            version_id: input.version_id,
            superseded_memory_id: null,
            supersede_declined: false,
          },
        };
      },
    });

    // Mock viewport geometry: scroller [0..600], dock [520..600], card body sentinel initially
    // behind the dock at [540..542]!
    let sentinelY = 540;
    const origRect = HTMLElement.prototype.getBoundingClientRect;
    vi.spyOn(HTMLElement.prototype, "getBoundingClientRect").mockImplementation(function (
      this: HTMLElement,
    ) {
      if (this.classList.contains("conv-scroll")) {
        return {
          top: 0,
          bottom: 600,
          left: 0,
          right: 920,
          width: 920,
          height: 600,
          x: 0,
          y: 0,
          toJSON: () => ({}),
        } as DOMRect;
      }
      if (this.classList.contains("conv-dock")) {
        return {
          top: 520,
          bottom: 590,
          left: 20,
          right: 900,
          width: 880,
          height: 70,
          x: 20,
          y: 520,
          toJSON: () => ({}),
        } as DOMRect;
      }
      if (this.classList.contains("body-end-sentinel")) {
        return {
          top: sentinelY,
          bottom: sentinelY + 2,
          left: 500,
          right: 800,
          width: 300,
          height: 2,
          x: 500,
          y: sentinelY,
          toJSON: () => ({}),
        } as DOMRect;
      }
      return origRect.call(this);
    });

    const user = userEvent.setup();
    render(
      <App
        transport={transport}
        initialOptions={{ initialPage: "conversations" }}
      />,
    );

    const dock = await screen.findByRole("toolbar", { name: "处理这段对话的待审" });
    const approveBtn = within(dock).getByRole("button", { name: "批准" });

    // Body end is hidden behind the dock (y=540 > dock.top=520) -> MUST be disabled & show "看这条记忆"!
    expect(approveBtn).toBeDisabled();
    const jumpBtn = within(dock).getByRole("button", { name: "看这条记忆" });
    expect(jumpBtn).toBeInTheDocument();

    // Pressing Enter on body MUST NOT approve either!
    fireEvent.keyDown(document.body, { key: "Enter" });
    expect(approveSpy).not.toHaveBeenCalled();

    // Now simulate scrolling so body end enters visible region above the dock (y=360 <= 520).
    sentinelY = 360;
    const scroller = document.querySelector(".conv-scroll")!;
    fireEvent.scroll(scroller);

    await waitFor(() => expect(approveBtn).not.toBeDisabled());
    expect(within(dock).queryByRole("button", { name: "看这条记忆" })).not.toBeInTheDocument();

    await user.click(approveBtn);
    await waitFor(() => expect(approveSpy).toHaveBeenCalledTimes(1));
  });

  // ---------------------------------------------------------------------------
  // A4: Handling an item auto-advances to the NEXT item (or previous if last),
  // never jumping back to index 0, and stays put when all are handled.
  // ---------------------------------------------------------------------------
  it("A4: auto-advances to the next pending item after approving middle item, then previous when last", async () => {
    const ses = makeSession({ memory_count: 3, pending_count: 3 });
    const events = [makeEvent(0), makeEvent(2), makeEvent(4)];
    const pendingSet = new Set(["mem-1", "mem-2", "mem-3"]);

    const buildMems = () => [
      makeSessionPendingMemory("mem-1", 0, "evt-fix-0", {
        title: "第一条待审",
        pendingOverride: pendingSet.has("mem-1") ? undefined : null,
      }),
      makeSessionPendingMemory("mem-2", 2, "evt-fix-2", {
        title: "第二条待审",
        pendingOverride: pendingSet.has("mem-2") ? undefined : null,
      }),
      makeSessionPendingMemory("mem-3", 4, "evt-fix-4", {
        title: "第三条待审",
        pendingOverride: pendingSet.has("mem-3") ? undefined : null,
      }),
    ];

    const transport = createFakeTransport({
      listSessions: async () => ({
        items: [{ ...ses, pending_count: pendingSet.size }],
        total: 1,
        next_cursor: null,
      }),
      sessionEvents: async () => ({
        outcome: "found",
        detail: {
          items: events,
          total: 3,
          human_total: 3,
          has_before: false,
          has_after: false,
          hidden_chars: false,
        },
      }),
      sessionMemories: async () => ({
        outcome: "found",
        detail: {
          items: buildMems(),
          total: 3,
          pending_total: pendingSet.size,
          next_cursor: null,
        },
      }),
      approve: async (input) => {
        pendingSet.delete(input.memory_id);
        return {
          outcome: "approved",
          detail: {
            memory_id: input.memory_id,
            version_id: input.version_id,
            superseded_memory_id: null,
            supersede_declined: false,
          },
        };
      },
    });

    const user = userEvent.setup();
    render(
      <App
        transport={transport}
        initialOptions={{ initialPage: "conversations" }}
      />,
    );

    const dock = await screen.findByRole("toolbar", { name: "处理这段对话的待审" });
    expect(within(dock).getByText("第一条待审")).toBeInTheDocument();

    // Move to 2nd pending item ("第二条待审")
    await user.click(within(dock).getByRole("button", { name: "下一条待审" }));
    await within(dock).findByText("第二条待审");

    // Approve 2nd item -> MUST advance to 3rd item ("第三条待审"), NOT jump back to "第一条待审"!
    await user.click(within(dock).getByRole("button", { name: "批准" }));
    await waitFor(() => {
      expect(within(dock).getByText("第三条待审")).toBeInTheDocument();
      expect(within(dock).getByText(/第 2 条待审，共 2 条/)).toBeInTheDocument();
    });

    // Approve 3rd item (now the last) -> MUST fall back to previous ("第一条待审")!
    await user.click(within(dock).getByRole("button", { name: "批准" }));
    await waitFor(() => {
      expect(within(dock).getByText("第一条待审")).toBeInTheDocument();
      expect(within(dock).getByText(/第 1 条待审，共 1 条/)).toBeInTheDocument();
    });
  });

  // ---------------------------------------------------------------------------
  // A5: Separate before/after paging seqs + window epoch invalidation on
  // toggle only_human and focusPendingCard window replacement.
  // ---------------------------------------------------------------------------
  it("A5: separates before/after paging locks and invalidates stale in-flight pages on only_human toggle and focusPendingCard jump", async () => {
    const ses = makeSession({ event_count: 100, pending_count: 2 });
    const allEvents = Array.from({ length: 100 }, (_, i) => makeEvent(i));
    const memEarly = makeSessionPendingMemory("mem-early", 4, "evt-fix-4", { title: "前段待审" });
    const memLate = makeSessionPendingMemory("mem-late", 80, "evt-fix-80", { title: "后段待审" });

    let beforeDef: ReturnType<typeof deferred<Awaited<ReturnType<typeof transport.sessionEvents>>>> | null =
      null;
    let afterDef: ReturnType<typeof deferred<Awaited<ReturnType<typeof transport.sessionEvents>>>> | null =
      null;
    let beforeCallNum = 0;

    const transport = createFakeTransport({
      listSessions: async () => ({ items: [ses], total: 1, next_cursor: null }),
      sessionMemories: async () => ({
        outcome: "found",
        detail: {
          items: [memLate, memEarly],
          total: 2,
          pending_total: 2,
          next_cursor: null,
        },
      }),
      sessionEvents: async (input) => {
        if (input.position.kind === "end") {
          return {
            outcome: "found",
            detail: {
              items: allEvents.slice(70, 90),
              total: 100,
              human_total: 50,
              has_before: true,
              has_after: true,
              hidden_chars: false,
            },
          };
        }
        if (input.position.kind === "before") {
          beforeCallNum += 1;
          beforeDef = deferred();
          return beforeDef.promise;
        }
        if (input.position.kind === "after") {
          afterDef = deferred();
          return afterDef.promise;
        }
        if (input.position.kind === "around") {
          if (input.position.event_id === "evt-fix-4") {
            return {
              outcome: "found",
              detail: {
                items: allEvents.slice(0, 20),
                total: 100,
                human_total: 50,
                has_before: false,
                has_after: true,
                hidden_chars: false,
              },
            };
          }
          const items = input.only_human
            ? allEvents.slice(70, 90).filter((e) => e.author_kind === "human")
            : allEvents.slice(70, 90);
          return {
            outcome: "found",
            detail: {
              items,
              total: 100,
              human_total: 50,
              has_before: true,
              has_after: true,
              hidden_chars: false,
            },
          };
        }
        return { outcome: "session_not_found" };
      },
    });

    const user = userEvent.setup();
    render(
      <App
        transport={transport}
        initialOptions={{ initialPage: "conversations" }}
      />,
    );

    // Initially loaded events 70..89 with BOTH "加载更早的消息" and "加载后面的消息".
    const beforeBtn = await screen.findByRole("button", { name: "加载更早的消息" });
    const afterBtn = await screen.findByRole("button", { name: "加载后面的消息" });

    // (a) Trigger BOTH before and after concurrently!
    await user.click(beforeBtn);
    await user.click(afterBtn);
    expect(beforeDef).not.toBeNull();
    expect(afterDef).not.toBeNull();

    // Resolve both -> NEITHER button may remain stuck in loading!
    await act(async () => {
      beforeDef!.resolve({
        outcome: "found",
        detail: {
          items: allEvents.slice(60, 70),
          total: 100,
          human_total: 50,
          has_before: true,
          has_after: true,
          hidden_chars: false,
        },
      });
      afterDef!.resolve({
        outcome: "found",
        detail: {
          items: allEvents.slice(90, 95),
          total: 100,
          human_total: 50,
          has_before: true,
          has_after: true,
          hidden_chars: false,
        },
      });
    });

    await waitFor(() => {
      expect(screen.getByRole("button", { name: "加载更早的消息" })).not.toBeDisabled();
      expect(screen.getByRole("button", { name: "加载后面的消息" })).not.toBeDisabled();
    });

    // (b) Trigger loadBefore, then toggle "只看我说的" while loadBefore is in flight!
    const prevBeforeCount = beforeCallNum;
    beforeDef = null;
    await user.click(screen.getByRole("button", { name: "加载更早的消息" }));
    await waitFor(() => expect(beforeCallNum).toBe(prevBeforeCount + 1));
    const staleBefore1 = beforeDef!;

    await user.click(screen.getByRole("checkbox", { name: "只看我说的" }));
    await waitFor(() =>
      expect(screen.getByRole("checkbox", { name: "只看我说的" })).toBeChecked(),
    );

    // Resolve stale loadBefore from before toggle -> loadingBefore MUST NOT be stuck!
    await act(async () => {
      staleBefore1.resolve({
        outcome: "found",
        detail: {
          items: [makeEvent(55, { text: "旧窗口残留消息55" })],
          total: 100,
          human_total: 50,
          has_before: true,
          has_after: true,
          hidden_chars: false,
        },
      });
    });
    expect(screen.queryByText("旧窗口残留消息55")).not.toBeInTheDocument();
    expect(screen.getByRole("button", { name: "加载更早的消息" })).not.toBeDisabled();

    // Toggle back off so all messages return, then test (c): loadBefore in flight when
    // focusPendingCard jumps to unloaded earlier window (evt-fix-4)!
    await user.click(screen.getByRole("checkbox", { name: "只看我说的" }));
    await waitFor(() =>
      expect(screen.getByRole("checkbox", { name: "只看我说的" })).not.toBeChecked(),
    );

    beforeDef = null;
    await user.click(screen.getByRole("button", { name: "加载更早的消息" }));
    await waitFor(() => expect(beforeDef).not.toBeNull());
    const staleBefore2 = beforeDef!;

    // Jump via dock from mem-late (index 0, loaded) to mem-early (index 1, anchored at evt-fix-4 -> replaces window with 0..19)
    const dock = screen.getByRole("toolbar", { name: "处理这段对话的待审" });
    await user.click(within(dock).getByRole("button", { name: "下一条待审" }));
    await screen.findByText("第 4 条用户消息");

    // Resolve stale loadBefore from the OLD 70..89 window -> MUST NOT merge into 0..19!
    await act(async () => {
      staleBefore2.resolve({
        outcome: "found",
        detail: {
          items: [makeEvent(58, { text: "旧窗口窜入消息58" })],
          total: 100,
          human_total: 50,
          has_before: true,
          has_after: true,
          hidden_chars: false,
        },
      });
    });
    expect(screen.queryByText("旧窗口窜入消息58")).not.toBeInTheDocument();
  });

  // ---------------------------------------------------------------------------
  // A6: handleToggleOnlyHuman rollback on error + session_not_found / event_not_in_session
  // ---------------------------------------------------------------------------
  it("A6: rolls back only_human checkbox on error and handles session_not_found / event_not_in_session", async () => {
    const ses = makeSession({ pending_count: 0, memory_count: 0 });
    const events = [makeEvent(0), makeEvent(1)];
    let toggleBehavior: "throw" | "event_missing" | "session_missing" = "throw";

    const transport = createFakeTransport({
      listSessions: async () => ({ items: [ses], total: 1, next_cursor: null }),
      sessionMemories: async () => ({
        outcome: "found",
        detail: { items: [], total: 0, pending_total: 0, next_cursor: null },
      }),
      sessionEvents: async (input) => {
        if (!input.only_human && input.position.kind === "end") {
          return {
            outcome: "found",
            detail: {
              items: events,
              total: 2,
              human_total: 1,
              has_before: false,
              has_after: false,
              hidden_chars: false,
            },
          };
        }
        if (toggleBehavior === "throw") {
          throw { kind: "internal", code: "db_error", message: "切换失败" };
        }
        if (toggleBehavior === "event_missing") {
          if (input.position.kind === "around") {
            return { outcome: "event_not_in_session" };
          }
          return {
            outcome: "found",
            detail: {
              items: [events[0]!],
              total: 2,
              human_total: 1,
              has_before: false,
              has_after: false,
              hidden_chars: false,
            },
          };
        }
        return { outcome: "session_not_found" };
      },
    });

    const user = userEvent.setup();
    render(
      <App
        transport={transport}
        initialOptions={{ initialPage: "conversations" }}
      />,
    );

    const checkbox = await screen.findByRole("checkbox", { name: "只看我说的" });
    await screen.findByText("第 1 条助手回复");

    // 1. Error -> checkbox MUST roll back to unchecked!
    await user.click(checkbox);
    await waitFor(() => expect(checkbox).not.toBeChecked());
    expect(screen.getByText("第 1 条助手回复")).toBeInTheDocument();

    // 2. event_not_in_session -> falls back to `end` and shows missing-event notice!
    toggleBehavior = "event_missing";
    await user.click(checkbox);
    await waitFor(() => expect(checkbox).toBeChecked());
    await screen.findByText("未在这段对话里找到对应的消息（可能已被删除）。");
    expect(screen.queryByText("第 1 条助手回复")).not.toBeInTheDocument();

    // 3. session_not_found -> shows missing-session notice!
    toggleBehavior = "session_missing";
    await user.click(checkbox);
    await screen.findByText("这条对话已不存在或已删除。");
  });

  // ---------------------------------------------------------------------------
  // A7: Auto-seek quotes for MULTIPLE long messages doesn't cancel siblings,
  // catches errors without unhandled rejection, and allows retry once.
  // ---------------------------------------------------------------------------
  it("A7: completes auto-seek for two long messages in one session and catches/retries errors", async () => {
    const ses = makeSession({ event_count: 2, memory_count: 2, pending_count: 0 });
    const q1 = "第一条长消息深处的关键原话";
    const q2 = "第二条长消息深处的关键原话";
    const raw1 = `${"甲".repeat(5000)}${q1}${"甲".repeat(1000)}`;
    const raw2 = `${"乙".repeat(5000)}${q2}${"乙".repeat(1000)}`;
    const ev1Raw: MockRawEvent = {
      event_id: "evt-long-1",
      ordinal: 0,
      role: "user",
      author_kind: "human",
      occurred_at: Date.now() - 20_000,
      rawText: raw1,
      inherited: false,
    };
    const ev2Raw: MockRawEvent = {
      event_id: "evt-long-2",
      ordinal: 1,
      role: "user",
      author_kind: "human",
      occurred_at: Date.now() - 10_000,
      rawText: raw2,
      inherited: false,
    };

    const m1 = makeSessionPendingMemory("mem-l1", 0, "evt-long-1", {
      title: "长消息记忆1",
      quote: q1,
      pendingOverride: null,
    });
    m1.evidence[0]!.evidence.span = { char_start: 5000, char_end: 5000 + q1.length };
    const m2 = makeSessionPendingMemory("mem-l2", 1, "evt-long-2", {
      title: "长消息记忆2",
      quote: q2,
      pendingOverride: null,
    });
    m2.evidence[0]!.evidence.span = { char_start: 5000, char_end: 5000 + q2.length };

    const d1 = deferred<Awaited<ReturnType<typeof transport.eventContext>>>();
    const d2First = deferred<Awaited<ReturnType<typeof transport.eventContext>>>();
    let ev2Attempts = 0;
    let latestSeq = 300;

    const transport = createFakeTransport({
      daemonStatus: async () =>
        makeDaemonStatus({
          latest_seq: latestSeq,
          pending_reviews: 0,
        }),
      listSessions: async () => ({ items: [ses], total: 1, next_cursor: null }),
      sessionEvents: async () => ({
        outcome: "found",
        detail: {
          items: [sliceMockRawEvent(ev1Raw, 0), sliceMockRawEvent(ev2Raw, 0)],
          total: 2,
          human_total: 2,
          has_before: false,
          has_after: false,
          hidden_chars: false,
        },
      }),
      sessionMemories: async () => ({
        outcome: "found",
        detail: { items: [m1, m2], total: 2, pending_total: 0, next_cursor: null },
      }),
      eventContext: async (input) => {
        if (input.event_id === "evt-long-1") {
          return d1.promise;
        }
        ev2Attempts += 1;
        if (ev2Attempts === 1) {
          return d2First.promise;
        }
        return {
          outcome: "found",
          detail: {
            session_id: ses.session_id,
            provider: "claude_code",
            native_session_id: "nat-fix-1",
            project_id: "proj-1",
            before: [],
            event: sliceMockRawEvent(ev2Raw, input.text_from ?? 0),
            after: [],
            hidden_chars: false,
          },
        };
      },
    });

    render(
      <App
        transport={transport}
        initialOptions={{ initialPage: "conversations" }}
      />,
    );

    await screen.findByText("长消息记忆1");
    await screen.findByText("长消息记忆2");

    // Resolve long message #1 FIRST (which updates sliceMap while #2 is still in flight!).
    await act(async () => {
      d1.resolve({
        outcome: "found",
        detail: {
          session_id: ses.session_id,
          provider: "claude_code",
          native_session_id: "nat-fix-1",
          project_id: "proj-1",
          before: [],
          event: sliceMockRawEvent(ev1Raw, 4800),
          after: [],
          hidden_chars: false,
        },
      });
    });

    await screen.findByText(q1);

    // Reject #2's first attempt -> MUST be caught (no unhandled rejection) and allow 1 retry!
    await act(async () => {
      d2First.reject({ kind: "internal", code: "temp_err", message: "短暂失败" });
    });

    // Trigger a refresh -> #2 must retry once and display q2!
    latestSeq = 301;
    fireEvent(window, new Event("focus"));

    await screen.findByText(q2);
    expect(ev2Attempts).toBe(2);
  });

  // ---------------------------------------------------------------------------
  // A8: Boundary-crossing quote overlap must NOT duplicate text (with or
  // without hidden invisible chars) and continue / gap-fill stay exact.
  // ---------------------------------------------------------------------------
  it("A8: removes overlap when a quote crosses the 4000-char boundary (including with stripped hidden chars) without duplicating or losing characters", async () => {
    // 1. Plain boundary-crossing quote (raw [3985..4025])
    const prefix = "前段内容_".repeat(797); // 5 * 797 = 3985 chars
    const quote = "跨边界的完整原话必须只出现一次并且完整高亮";
    const suffix = "后段内容_".repeat(1200); // 6000 chars
    const fullRaw = `${prefix}${quote}${suffix}`;

    const rawEv: MockRawEvent = {
      event_id: "evt-boundary",
      ordinal: 0,
      role: "user",
      author_kind: "human",
      occurred_at: 1000,
      rawText: fullRaw,
      inherited: false,
    };

    const transport = createFakeTransport({
      eventContext: async (input) => ({
        outcome: "found",
        detail: {
          session_id: "ses-b",
          provider: "claude_code",
          native_session_id: "nat-b",
          project_id: null,
          before: [],
          event: sliceMockRawEvent(rawEv, input.text_from ?? 0),
          after: [],
          hidden_chars: false,
        },
      }),
    });

    let chunks = initLongMessageChunks(sliceMockRawEvent(rawEv, 0));
    const sought = await fetchLongEventQuoteSlice(transport, {
      sessionId: "ses-b",
      eventId: "evt-boundary",
      initial: chunks,
      quote,
      span: { char_start: 3985, char_end: 3985 + quote.length },
    });
    expect(sought.status).toBe("found");
    if (sought.status !== "found") throw new Error("expected quote slice");
    chunks = mergeTextSlice(chunks, sought.slice, sought.totalChars);

    // Must contain quote ONCE, and combined text must match the exact prefix of fullRaw!
    const joinedAfterSeek = concatenateSlices(chunks);
    expect(joinedAfterSeek.split(quote).length - 1).toBe(1);
    const lastEnd = chunks.slices[chunks.slices.length - 1]!.nextTextFrom!;
    expect(joinedAfterSeek).toBe(Array.from(fullRaw).slice(0, lastEnd).join(""));

    // Continue to EOF -> must match fullRaw byte-for-byte with ZERO duplicates!
    while (chunks.slices[chunks.slices.length - 1]!.nextTextFrom !== null) {
      const nextFrom = chunks.slices[chunks.slices.length - 1]!.nextTextFrom!;
      const res = await transport.eventContext({
        event_id: "evt-boundary",
        session_id: "ses-b",
        before: 0,
        after: 0,
        text_from: nextFrom,
      });
      if (res.outcome !== "found") break;
      chunks = mergeTextSlice(chunks, sliceFromEventText(res.detail.event), res.detail.event.total_chars);
    }
    expect(concatenateSlices(chunks)).toBe(fullRaw);

    // 2. With hidden zero-width chars stripped in chunk 0 AND gap-fill after continue!
    const hiddenRaw = `${"带隐字\u200B".repeat(1000)}${quote}${"后续字\u200B".repeat(2500)}`;
    const expectedClean = hiddenRaw.replace(/\u200B/g, "");
    const hiddenEv: MockRawEvent = {
      event_id: "evt-boundary-hidden",
      ordinal: 0,
      role: "user",
      author_kind: "human",
      occurred_at: 1000,
      rawText: hiddenRaw,
      inherited: false,
    };
    const hiddenTransport = createFakeTransport({
      eventContext: async (input) => ({
        outcome: "found",
        detail: {
          session_id: "ses-h",
          provider: "claude_code",
          native_session_id: "nat-h",
          project_id: null,
          before: [],
          event: sliceMockRawEvent(hiddenEv, input.text_from ?? 0),
          after: [],
          hidden_chars: true,
        },
      }),
    });

    // Jump to middle (e.g. offset 6000), click continue once, THEN fill the gap from 4000..6000!
    let hChunks = initLongMessageChunks(sliceMockRawEvent(hiddenEv, 0));
    hChunks = mergeTextSlice(hChunks, sliceFromEventText(sliceMockRawEvent(hiddenEv, 6000)), Array.from(hiddenRaw).length);
    const nextAfterJump = hChunks.slices[hChunks.slices.length - 1]!.nextTextFrom!;
    hChunks = mergeTextSlice(
      hChunks,
      sliceFromEventText(sliceMockRawEvent(hiddenEv, nextAfterJump)),
      Array.from(hiddenRaw).length,
    );
    const filled = await fetchGapFillSlices(hiddenTransport, {
      sessionId: "ses-h",
      eventId: "evt-boundary-hidden",
      startOffset: hChunks.slices[0]!.nextTextFrom!,
      targetOffset: hChunks.slices[1]!.textFrom,
      targetEndOffset: getContiguousRunEnd(hChunks, 1),
    });
    expect(filled.status).toBe("ok");
    if (filled.status !== "ok") throw new Error("expected gap fill ok");
    hChunks = stitchGapFill(hChunks, 0, filled.slices, filled.totalChars);
    // Continue to EOF
    while (hChunks.slices[hChunks.slices.length - 1]!.nextTextFrom !== null) {
      const nextFrom = hChunks.slices[hChunks.slices.length - 1]!.nextTextFrom!;
      const res = await hiddenTransport.eventContext({
        event_id: "evt-boundary-hidden",
        session_id: "ses-h",
        before: 0,
        after: 0,
        text_from: nextFrom,
      });
      if (res.outcome !== "found") break;
      hChunks = mergeTextSlice(hChunks, sliceFromEventText(res.detail.event), res.detail.event.total_chars);
    }
    expect(concatenateSlices(hChunks)).toBe(expectedClean);
  });

  // ---------------------------------------------------------------------------
  // A9: SearchPage freezes query snapshot (including `after`) for "加载更多",
  // disables/hides "加载更多" when input changed, works after Back, and
  // mockSearch enforces cursor fingerprint check.
  // ---------------------------------------------------------------------------
  it("A9: freezes search params (including after) for Load More, blocks stale pagination on edited input, and enforces cursor fingerprint in mockSearch", async () => {
    const searchCalls: SearchInput[] = [];
    const makeHit = (idx: number): SearchResultView["hits"][number] => ({
      kind: "event",
      detail: {
        event_id: `evt-s-${idx}`,
        sessions: [
          {
            session_id: "ses-s-1",
            provider: "claude_code",
            native_session_id: "nat-s-1",
            project_id: "proj-1",
            ordinal: idx,
            session_title: "搜索翻页会话",
            session_title_source: "native",
            hidden_chars: false,
          },
        ],
        role: "user",
        author_kind: "human",
        occurred_at: Date.now() - idx * 1000,
        recorded_at: Date.now() - idx * 1000,
        snippet: `命中片段 #${idx}`,
        char_start: 0,
        char_end: Array.from(`命中片段 #${idx}`).length,
        highlights: [],
        snippet_hidden_chars: false,
        hidden_chars: false,
      },
    });

    const ses = makeSession({ session_id: "ses-s-1", title: "搜索翻页会话", pending_count: 0 });
    let firstAfter: number | null = null;
    const transport = createFakeTransport({
      listSessions: async () => ({ items: [ses], total: 1, next_cursor: null }),
      sessionEvents: async () => ({
        outcome: "found",
        detail: {
          items: [makeEvent(0, { event_id: "evt-s-1" })],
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
      search: async (input) => {
        searchCalls.push(input);
        if (input.cursor) {
          // Simulate backend recall_query_hash check: `after` & `query` MUST match page 1!
          if (input.after !== firstAfter || input.query !== "翻页词") {
            throw {
              kind: "invalid_request",
              code: "cursor_query_mismatch",
              message: "cursor_query_mismatch",
            };
          }
          return {
            hits: [makeHit(2)],
            match_quality: "strong",
            next_cursor: null,
            semantic_mode: "merged",
            index_lagging: false,
            index_lag: 0,
          };
        }
        firstAfter = input.after;
        return {
          hits: [makeHit(1)],
          match_quality: "strong",
          next_cursor: "cur-page-2",
          semantic_mode: "merged",
          index_lagging: false,
          index_lag: 0,
        };
      },
    });

    const user = userEvent.setup();
    render(
      <App
        transport={transport}
        initialOptions={{ initialPage: "search" }}
      />,
    );

    const input = await screen.findByLabelText(/同时搜记忆和对话/);
    await user.selectOptions(screen.getByLabelText("按时间筛选搜索结果"), "7d");
    await user.type(input, "翻页词{Enter}");
    await screen.findByText("命中片段 #1");
    expect(firstAfter).not.toBeNull();

    // Edit input WITHOUT waiting for debounce -> "加载更多" must be disabled or hidden!
    fireEvent.change(input, { target: { value: "翻页词改" } });
    const loadMoreWhileDirty = screen.queryByRole("button", { name: "加载更多" });
    if (loadMoreWhileDirty) {
      expect(loadMoreWhileDirty).toBeDisabled();
    }

    // Restore original text before debounce fires, open result & click Back, wait >= 10ms, then Load More!
    fireEvent.change(input, { target: { value: "翻页词" } });
    await user.click(screen.getByRole("button", { name: /命中片段 #1/ }));
    await screen.findByRole("button", { name: "返回" });
    await new Promise((r) => setTimeout(r, 15));
    await user.click(screen.getByRole("button", { name: "返回" }));

    const loadMoreAfterBack = await screen.findByRole("button", { name: "加载更多" });
    expect(loadMoreAfterBack).not.toBeDisabled();
    await user.click(loadMoreAfterBack);

    await screen.findByText("命中片段 #2");
    expect(searchCalls[searchCalls.length - 1]!.after).toBe(firstAfter);

    // Also verify runMockSearch itself rejects mismatched cursor fingerprint!
    const mockBundle = {
      session: ses,
      events: Array.from({ length: 25 }, (_, i) => ({
        event_id: `me-${i}`,
        ordinal: i,
        role: "user" as const,
        author_kind: "human" as const,
        occurred_at: Date.now() - i * 1000,
        rawText: `共同关键词 样例文本 ${i}`,
        inherited: false,
      })),
      memories: [],
    };
    const p1 = runMockSearch(
      {
        query: "共同关键词",
        layer: "all",
        project: { kind: "all" },
        after: 1_700_000_000_000,
        before: null,
        include_human_only_states: false,
        cursor: null,
      },
      [mockBundle],
      "search-results",
    );
    expect(p1.next_cursor).not.toBeNull();
    expect(() =>
      runMockSearch(
        {
          query: "共同关键词",
          layer: "all",
          project: { kind: "all" },
          after: 1_700_000_000_999, // shifted timestamp -> MUST reject!
          before: null,
          include_human_only_states: false,
          cursor: p1.next_cursor,
        },
        [mockBundle],
        "search-results",
      ),
    ).toThrow(/cursor_query_mismatch/);
  });

  // ---------------------------------------------------------------------------
  // A10: Returning to ConversationsPage aligns by saved anchor + screenY,
  // NOT by applying stale scrollTop to a newly loaded smaller window.
  // ---------------------------------------------------------------------------
  it("A10: restores anchor message screen position on Back instead of applying stale raw scrollTop", async () => {
    const ses = makeSession({ event_count: 80, pending_count: 1 });
    const allEvents = Array.from({ length: 80 }, (_, i) => makeEvent(i));
    const mem = makeSessionPendingMemory("mem-a10", 60, "evt-fix-60", {
      title: "跳转后返回的记忆",
    });

    const transport = createFakeTransport({
      listSessions: async () => ({ items: [ses], total: 1, next_cursor: null }),
      listPendingReviews: async () => ({
        items: [mem.pending!],
        total: 1,
        next_cursor: null,
      }),
      sessionMemories: async () => ({
        outcome: "found",
        detail: { items: [mem], total: 1, pending_total: 1, next_cursor: null },
      }),
      sessionEvents: async (input) => {
        if (input.position.kind === "end") {
          return {
            outcome: "found",
            detail: {
              items: allEvents.slice(50, 80),
              total: 80,
              human_total: 40,
              has_before: true,
              has_after: false,
              hidden_chars: false,
            },
          };
        }
        if (input.position.kind === "before") {
          return {
            outcome: "found",
            detail: {
              items: allEvents.slice(0, 50),
              total: 80,
              human_total: 40,
              has_before: false,
              has_after: false,
              hidden_chars: false,
            },
          };
        }
        // On Back return, server returns a 20-event window centered on the anchor!
        if (input.position.kind === "around") {
          const aroundId = input.position.event_id;
          const idx = allEvents.findIndex((e) => e.event_id === aroundId);
          const start = Math.max(0, idx - 10);
          return {
            outcome: "found",
            detail: {
              items: allEvents.slice(start, Math.min(80, start + 20)),
              total: 80,
              human_total: 40,
              has_before: start > 0,
              has_after: start + 20 < 80,
              hidden_chars: false,
            },
          };
        }
        return { outcome: "session_not_found" };
      },
    });

    const user = userEvent.setup();
    render(
      <App
        transport={transport}
        initialOptions={{ initialPage: "conversations" }}
      />,
    );

    // Load the 50 older messages above so evt-fix-60 sits deep down (~4500px+) in the stage.
    const loadBeforeBtn = await screen.findByRole("button", { name: "加载更早的消息" });
    await user.click(loadBeforeBtn);
    await screen.findByText("第 0 条用户消息");

    const scroller = document.querySelector(".conv-scroll") as HTMLDivElement;
    // Simulate scrolled down to evt-fix-60 deep in the 80-message stage (scrollTop ~ 4600).
    Object.defineProperty(scroller, "clientHeight", { configurable: true, value: 800 });
    Object.defineProperty(scroller, "scrollHeight", { configurable: true, value: 9000 });
    const msg60 = screen.getByTestId("conv-msg-evt-fix-60");
    const initialTransform = msg60.style.transform;
    const matchY = /translateY\(([-\d.]+)px\)/.exec(initialTransform);
    const msg60TopBefore = matchY ? Number(matchY[1]) : 4500;
    const desiredScreenY = 140;
    scroller.scrollTop = Math.max(0, msg60TopBefore - desiredScreenY);
    fireEvent.scroll(scroller);

    // Leave to PendingReviewsPage via "在待审页打开"
    await user.click(screen.getByRole("button", { name: "在待审页打开" }));
    await screen.findByRole("button", { name: "返回" });

    // Return via "返回" -> reloads smaller 20-event window around evt-fix-60!
    await user.click(screen.getByRole("button", { name: "返回" }));
    const restoredMsg60 = await screen.findByTestId("conv-msg-evt-fix-60");

    await waitFor(() => {
      const restoredScroller = document.querySelector(".conv-scroll") as HTMLDivElement;
      const m = /translateY\(([-\d.]+)px\)/.exec(restoredMsg60.style.transform);
      const restoredTop = m ? Number(m[1]) : 0;
      // The restored scrollTop MUST align restoredMsg60 to `desiredScreenY` (~140px),
      // NOT blindly reuse the old ~4500px scrollTop!
      const restoredScreenY = restoredTop - restoredScroller.scrollTop;
      expect(Math.abs(restoredScreenY - desiredScreenY)).toBeLessThanOrEqual(2);
    });
  });

  // ---------------------------------------------------------------------------
  // A11: Target hidden by `only_human` must NOT leave PendingScrollGoal stuck,
  // and jumping to a card uses `{ kind: "card" }`.
  // ---------------------------------------------------------------------------
  it("A11: clears scroll goal cleanly when target event is hidden by only_human and focuses card via card box", async () => {
    const ses = makeSession({ event_count: 6, pending_count: 2 });
    const allEvents = [
      makeEvent(0), // human
      makeEvent(1), // agent (hidden under only_human!)
      makeEvent(2), // human
      makeEvent(3), // agent
      makeEvent(4), // human
      makeEvent(5), // agent
    ];
    // Card 1 is placed at agent event evt-fix-1 (unmatched -> placement on agent event, hidden when only_human!)
    const mem1 = makeSessionPendingMemory("mem-h1", 1, "evt-fix-1", {
      title: "挂在隐藏消息上的卡片",
      sourceState: "unmatched",
      inSession: false,
    });
    const mem2 = makeSessionPendingMemory("mem-h2", 4, "evt-fix-4", {
      title: "挂在末尾人类消息的卡片",
    });

    const transport = createFakeTransport({
      listSessions: async () => ({ items: [ses], total: 1, next_cursor: null }),
      sessionMemories: async () => ({
        outcome: "found",
        detail: { items: [mem1, mem2], total: 2, pending_total: 2, next_cursor: null },
      }),
      sessionEvents: async (input) => {
        if (input.only_human) {
          // Suppose end window only loaded evt-fix-4 first, and jumping around evt-fix-1 loads evt-fix-0 & evt-fix-2.
          if (input.position.kind === "around" && input.position.event_id === "evt-fix-1") {
            return {
              outcome: "found",
              detail: {
                items: [allEvents[0]!, allEvents[2]!],
                total: 6,
                human_total: 3,
                has_before: false,
                has_after: true,
                hidden_chars: false,
              },
            };
          }
          return {
            outcome: "found",
            detail: {
              items: [allEvents[4]!],
              total: 6,
              human_total: 3,
              has_before: true,
              has_after: false,
              hidden_chars: false,
            },
          };
        }
        return {
          outcome: "found",
          detail: {
            items: [allEvents[4]!, allEvents[5]!],
            total: 6,
            human_total: 3,
            has_before: true,
            has_after: false,
            hidden_chars: false,
          },
        };
      },
    });

    const user = userEvent.setup();
    render(
      <App
        transport={transport}
        initialOptions={{
          initialPage: "conversations",
          initialConversationTarget: {
            sessionId: ses.session_id,
            focusEventId: "evt-fix-4",
            focusMemoryId: "mem-h2",
          },
        }}
      />,
    );

    // Toggle "只看我说的" ON while viewing mem-h2 at evt-fix-4, then jump via dock to mem-h1
    // (whose placement event evt-fix-1 is hidden under only_human!).
    const cb = await screen.findByRole("checkbox", { name: "只看我说的" });
    await screen.findByTestId("conv-card-mem-h2");
    await user.click(cb);
    await waitFor(() => expect(cb).toBeChecked());

    const scroller = document.querySelector(".conv-scroll") as HTMLDivElement;
    Object.defineProperty(scroller, "clientHeight", { configurable: true, value: 400 });
    Object.defineProperty(scroller, "scrollHeight", { configurable: true, value: 2000 });
    // Start scrolled far down before jumping to mem-h1 (placed at hidden evt-fix-1).
    scroller.scrollTop = 900;
    fireEvent.scroll(scroller);

    const dock = screen.getByRole("toolbar", { name: "处理这段对话的待审" });
    // mem-h1 isn't loaded in end window ([evt-fix-4]) yet, clicking prev loads around evt-fix-1!
    await user.click(within(dock).getByRole("button", { name: "上一条待审" }));
    // Wait for mem-h1's card to appear (anchored to preceding visible human event evt-fix-0).
    await screen.findByTestId("conv-card-mem-h1");

    // Must scroll to mem-h1's card box (top ~0) instead of staying stuck at scrollTop=900
    // waiting forever for hidden evt-fix-1!
    await waitFor(() => {
      expect(scroller.scrollTop).toBeLessThan(100);
    });
    expect(screen.getByTestId("conv-card-mem-h1")).toHaveAttribute("data-tied", "false");
    expect(screen.getByTestId("conv-msg-evt-fix-0")).toBeInTheDocument();
  });

  // ---------------------------------------------------------------------------
  // B12: Program-inserted / compaction messages > 4000 chars show "继续显示"
  // ---------------------------------------------------------------------------
  it("B12: supports continuing long program-inserted compaction messages via next_text_from", async () => {
    const ses = makeSession({ event_count: 1, pending_count: 0, memory_count: 0 });
    const longCompaction: MockRawEvent = {
      event_id: "evt-compact-long",
      ordinal: 0,
      role: "system",
      author_kind: "compaction",
      occurred_at: Date.now() - 5000,
      rawText: `${"压缩摘要前段".repeat(700)}压缩摘要尾段独特标记`,
      inherited: false,
    };

    const transport = createFakeTransport({
      listSessions: async () => ({ items: [ses], total: 1, next_cursor: null }),
      sessionMemories: async () => ({
        outcome: "found",
        detail: { items: [], total: 0, pending_total: 0, next_cursor: null },
      }),
      sessionEvents: async () => ({
        outcome: "found",
        detail: {
          items: [sliceMockRawEvent(longCompaction, 0)],
          total: 1,
          human_total: 0,
          has_before: false,
          has_after: false,
          hidden_chars: false,
        },
      }),
      eventContext: async (input) => ({
        outcome: "found",
        detail: {
          session_id: ses.session_id,
          provider: "claude_code",
          native_session_id: "nat-fix-1",
          project_id: "proj-1",
          before: [],
          event: sliceMockRawEvent(longCompaction, input.text_from ?? 0),
          after: [],
          hidden_chars: false,
        },
      }),
    });

    const user = userEvent.setup();
    render(
      <App
        transport={transport}
        initialOptions={{ initialPage: "conversations" }}
      />,
    );

    await user.click(await screen.findByRole("button", { name: /程序插入了 1 条，已收起/ }));
    const continueBtn = await screen.findByRole("button", { name: /继续显示（还有 \d+ 字）/ });
    await user.click(continueBtn);
    await screen.findByText(/压缩摘要尾段独特标记/);
  });

  // ---------------------------------------------------------------------------
  // B13: Paginating child sessions when next_cursor is non-null
  // ---------------------------------------------------------------------------
  it("B13: shows '再显示一些子会话' and appends next page of children when next_cursor is returned", async () => {
    const parent = makeSession({ session_id: "ses-parent", title: "父会话", child_count: 250, pending_count: 0 });
    const child1 = makeSession({ session_id: "ses-c1", title: "子会话页1", parent_session_id: "ses-parent", pending_count: 0 });
    const child2 = makeSession({ session_id: "ses-c2", title: "子会话页2", parent_session_id: "ses-parent", pending_count: 0 });

    const transport = createFakeTransport({
      listSessions: async (input) => {
        if (input.parent?.kind === "children_of") {
          if (!input.cursor) {
            return {
              items: [child1],
              total: 250,
              next_cursor: { sort_time: 1000, session_id: "ses-c1" },
            };
          }
          return { items: [child2], total: 250, next_cursor: null };
        }
        return { items: [parent], total: 1, next_cursor: null };
      },
      sessionEvents: async () => ({
        outcome: "found",
        detail: {
          items: [makeEvent(0)],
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
        initialOptions={{ initialPage: "conversations" }}
      />,
    );

    const parentRow = await screen.findByRole("button", { name: /父会话/ });
    parentRow.focus();
    fireEvent.keyDown(parentRow, { key: "ArrowRight" });

    await screen.findByText("子会话页1");
    const moreChildrenBtn = await screen.findByRole("button", { name: "再显示一些子会话" });
    await user.click(moreChildrenBtn);
    await screen.findByText("子会话页2");
    expect(screen.queryByRole("button", { name: "再显示一些子会话" })).not.toBeInTheDocument();
  });

  // ---------------------------------------------------------------------------
  // B14: session_memories truncated after 5 pages displays clear notice
  // ---------------------------------------------------------------------------
  it("B14: displays truncation notice when session_memories exceeds 5 pages", async () => {
    const ses = makeSession({ memory_count: 1050, pending_count: 0 });
    let pageCalls = 0;

    const transport = createFakeTransport({
      listSessions: async () => ({ items: [ses], total: 1, next_cursor: null }),
      sessionEvents: async () => ({
        outcome: "found",
        detail: {
          items: [makeEvent(0)],
          total: 1,
          human_total: 1,
          has_before: false,
          has_after: false,
          hidden_chars: false,
        },
      }),
      sessionMemories: async () => {
        pageCalls += 1;
        const m = makeSessionPendingMemory(`mem-p-${pageCalls}`, 0, "evt-fix-0", {
          title: `分页记忆 ${pageCalls}`,
          pendingOverride: null,
        });
        return {
          outcome: "found",
          detail: {
            items: [m],
            total: 1050,
            pending_total: 0,
            next_cursor: { recorded_at: pageCalls * 1000, memory_id: `mem-p-${pageCalls}` },
          },
        };
      },
    });

    render(
      <App
        transport={transport}
        initialOptions={{ initialPage: "conversations" }}
      />,
    );

    await screen.findByText(/只显示了前 5 条（共 1050 条）/);
    expect(pageCalls).toBe(5);
  });

  // ---------------------------------------------------------------------------
  // B15 + B16: Presence mask wipes childrenByParent/child titles & Back works
  // cleanly in StrictMode without nested setState updater side effects.
  // ---------------------------------------------------------------------------
  it("B15 & B16: wipes expanded child titles on mask and performs Back cleanly in StrictMode", async () => {
    const parent = makeSession({ session_id: "ses-p-mask", title: "秘密父会话", child_count: 1, pending_count: 0 });
    const child = makeSession({ session_id: "ses-c-mask", title: "机密子会话标题", parent_session_id: "ses-p-mask", pending_count: 0 });
    let verified = true;

    const transport = createFakeTransport({
      accessPolicy: async () => makeAccessPolicy({ require_terminal: true }),
      presenceStatus: async () =>
        makePresence({
          verified,
          expires_at: verified ? Date.now() + 300_000 : null,
          remaining_ms: verified ? 300_000 : 0,
        }),
      endVerification: async () => {
        verified = false;
      },
      listSessions: async (input) => {
        if (!verified) throw { kind: "presence_required", message: "need auth" };
        if (input.parent?.kind === "children_of") {
          return { items: [child], total: 1, next_cursor: null };
        }
        return { items: [parent], total: 1, next_cursor: null };
      },
      sessionEvents: async () => {
        if (!verified) throw { kind: "presence_required", message: "need auth" };
        return {
          outcome: "found",
          detail: {
            items: [makeEvent(0)],
            total: 1,
            human_total: 1,
            has_before: false,
            has_after: false,
            hidden_chars: false,
          },
        };
      },
      sessionMemories: async () => {
        if (!verified) throw { kind: "presence_required", message: "need auth" };
        const m = makeSessionPendingMemory("mem-b16", 0, "evt-fix-0", {
          title: "跳转测试记忆",
          pendingOverride: null,
        });
        return {
          outcome: "found",
          detail: { items: [m], total: 1, pending_total: 0, next_cursor: null },
        };
      },
    });

    const user = userEvent.setup();
    render(
      <StrictMode>
        <App
          transport={transport}
          initialOptions={{ initialPage: "conversations" }}
        />
      </StrictMode>,
    );

    const parentRow = await screen.findByRole("button", { name: /秘密父会话/ });
    parentRow.focus();
    fireEvent.keyDown(parentRow, { key: "ArrowRight" });
    await screen.findByText("机密子会话标题");

    // Jump to MemoriesPage and click "返回" in StrictMode (B16) -> must pop cleanly!
    await user.click(screen.getByRole("button", { name: "查看记忆详情" }));
    const backBtn = await screen.findByRole("button", { name: "返回" });
    await user.click(backBtn);
    await screen.findByRole("button", { name: /秘密父会话/ });
    expect(screen.queryByRole("button", { name: "返回" })).not.toBeInTheDocument();

    // End verification -> mask activates and child title MUST disappear completely (B15)!
    await user.click(screen.getByRole("button", { name: /点击手动结束验证/ }));
    await screen.findByRole("button", { name: "验证后查看" });
    expect(screen.queryByText("机密子会话标题")).not.toBeInTheDocument();
    expect(screen.queryByText("秘密父会话")).not.toBeInTheDocument();
  });
});
