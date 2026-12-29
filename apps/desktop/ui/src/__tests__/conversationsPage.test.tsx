import { fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { describe, expect, it, vi } from "vitest";
import { App } from "../App";
import type {
  ApproveInput,
  SessionEventItemView,
  SessionListItemView,
  SessionMemoryItemView,
  SourceStateView,
} from "../bindings";
import {
  createFakeTransport,
  makeAccessPolicy,
  makeDaemonStatus,
  makeEventWindow,
  makeMemoryDetail,
  makePendingItem,
  makePresence,
} from "./testHelpers";

function makeSession(overrides: Partial<SessionListItemView> = {}): SessionListItemView {
  return {
    session_id: "silt-ses-1",
    provider: "claude_code",
    native_session_id: "ses-1",
    title: "测试会话",
    title_source: "native",
    project_id: "proj-1",
    started_at: Date.now() - 300_000,
    last_event_at: Date.now() - 60_000,
    event_count: 3,
    human_count: 1,
    child_count: 0,
    parent_session_id: null,
    memory_count: 1,
    pending_count: 1,
    text_purged: false,
    hidden_chars: false,
    ...overrides,
  };
}

function makeSesEvent(overrides: Partial<SessionEventItemView> = {}): SessionEventItemView {
  return {
    event_id: "evt-1",
    ordinal: 0,
    role: "user",
    author_kind: "human",
    occurred_at: Date.now() - 120_000,
    text: "默认用户原话",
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

function makeSesMemory(overrides: Partial<SessionMemoryItemView> = {}): SessionMemoryItemView {
  const id = overrides.memory?.memory_id ?? "mem-1";
  return {
    memory: {
      memory_id: id,
      version_id: "ver-1",
      scope: "project",
      project_id: "proj-1",
      lifecycle: "durable",
      topic_key: "topic-1",
      category: "decision",
      stance: "affirmed",
      title: "默认标题",
      body_excerpt: "默认正文内容。",
      body_chars: 7,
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
      recorded_at: Date.now() - 60_000,
      approved_at: null,
      provider: "claude_code",
      hidden_chars: false,
    },
    body: "默认正文内容。",
    is_head: true,
    is_effective: false,
    head_state: "proposed",
    submitted_here: true,
    submitted_provider: "claude_code",
    submitted_native_session_id: "ses-1",
    effective_body: null,
    evidence: [
      {
        evidence: {
          ord: 0,
          quote: "默认用户原话",
          event_id: "evt-1",
          source_state: "matched",
          span: { char_start: 0, char_end: 6 },
          denial_reasons: [{ code: "body_does_not_match_quote", label: "正文和你的原话不完全一样" }],
          gate_version: 1,
          checked_at: Date.now() - 60_000,
          hidden_chars: false,
        },
        in_session: true,
        ordinal: 0,
      },
    ],
    placement: { event_id: "evt-1", ordinal: 0 },
    pending: makePendingItem({ memory_id: id }),
    hidden_chars: false,
    ...overrides,
  };
}

describe("ConversationsPage (§6.4, §14.1–14.5, §14.7)", () => {
  it("renders all 6 SourceStateView states: ONLY matched + in_session has connector and framed message", async () => {
    const events = [
      makeSesEvent({ event_id: "e0", ordinal: 0, text: "核对上的用户原话" }),
      makeSesEvent({ event_id: "e1", ordinal: 1, text: "后续普通消息" }),
    ];

    const states: Array<{ id: string; state: SourceStateView; inSession: boolean }> = [
      { id: "c-matched", state: "matched", inSession: true },
      { id: "c-other-ses", state: "matched", inSession: false },
      { id: "c-unmatched", state: "unmatched", inSession: false },
      { id: "c-ambiguous", state: "ambiguous", inSession: false },
      { id: "c-pending", state: "pending", inSession: false },
      { id: "c-stale", state: "stale", inSession: false },
      { id: "c-purged", state: "purged", inSession: false },
    ];

    const memories = states.map((s, idx) =>
      makeSesMemory({
        memory: {
          ...makeSesMemory().memory,
          memory_id: s.id,
          title: `卡片-${s.id}`,
          head_state: "active",
          effective_basis: "human_approved",
          recorded_at: Date.now() - 60_000 + idx * 1000,
        },
        is_effective: true,
        head_state: "active",
        pending: null,
        evidence: [
          {
            evidence: {
              ord: 0,
              quote: s.inSession ? "核对上的用户原话" : "找不到的引用",
              event_id: s.state === "matched" ? (s.inSession ? "e0" : "e-remote") : null,
              source_state: s.state,
              span: null,
              denial_reasons: [],
              gate_version: 1,
              checked_at: Date.now(),
              hidden_chars: false,
            },
            in_session: s.inSession,
            ordinal: s.inSession ? 0 : null,
          },
        ],
        placement: { event_id: "e1", ordinal: 1 },
      }),
    );

    const transport = createFakeTransport({
      listSessions: async () => ({ items: [makeSession({ pending_count: 0 })], total: 1, next_cursor: null }),
      sessionEvents: async () => ({
        outcome: "found",
        detail: { items: events, total: 2, human_total: 2, has_before: false, has_after: false, hidden_chars: false },
      }),
      sessionMemories: async () => ({
        outcome: "found",
        detail: { items: memories, total: memories.length, pending_total: 0, next_cursor: null },
      }),
    });

    const origWidth = window.innerWidth;
    Object.defineProperty(window, "innerWidth", { configurable: true, value: 1440 });
    try {
      const { container } = render(
        <App transport={transport} initialOptions={{ initialPage: "conversations" }} />,
      );

      await screen.findByText("卡片-c-matched");
      await screen.findByText("卡片-c-purged");

      // ONLY c-matched has data-tied="true" and solid border; ALL 6 others are dashed & untied!
      const matchedSlot = screen.getByTestId("conv-card-c-matched");
      expect(matchedSlot).toHaveAttribute("data-tied", "true");
      expect(matchedSlot.querySelector(".conv-card-solid")).not.toBeNull();
      expect(matchedSlot.querySelector(".conv-card-dashed")).toBeNull();

      for (const s of states.slice(1)) {
        const slot = screen.getByTestId(`conv-card-${s.id}`);
        expect(slot).toHaveAttribute("data-tied", "false");
        expect(slot.querySelector(".conv-card-dashed")).not.toBeNull();
      }

      // Message e0 is framed (tied), message e1 is NOT framed despite 6 untied cards placed beside it!
      expect(screen.getByTestId("conv-msg-e0")).toHaveAttribute("data-tied", "true");
      expect(screen.getByTestId("conv-msg-e1")).toHaveAttribute("data-tied", "false");

      // Connector SVG has strictly ONE line (for c-matched) and ZERO for the 6 untied cards.
      const connectors = container.querySelectorAll(".conv-connector");
      expect(connectors).toHaveLength(1);
    } finally {
      Object.defineProperty(window, "innerWidth", { configurable: true, value: origWidth });
    }
  });

  it("renders all 4 speaker kinds accurately, collapses harness runs, and switches to single-column below 900px", async () => {
    const events: SessionEventItemView[] = [
      makeSesEvent({ event_id: "e-human", ordinal: 0, role: "user", author_kind: "human", text: "你好" }),
      makeSesEvent({ event_id: "e-h1", ordinal: 1, role: "system", author_kind: "harness", text: "系统上下文1" }),
      makeSesEvent({ event_id: "e-h2", ordinal: 2, role: "system", author_kind: "compaction", text: "压缩摘要2" }),
      makeSesEvent({
        event_id: "e-agent",
        ordinal: 3,
        role: "assistant",
        author_kind: "agent",
        text: "这是 **加粗回复**",
      }),
      makeSesEvent({
        event_id: "e-other-agent",
        ordinal: 4,
        role: "user",
        author_kind: "agent",
        text: "来自另一个代理的说明",
      }),
      makeSesEvent({
        event_id: "e-unknown",
        ordinal: 5,
        role: "user",
        author_kind: "unknown",
        text: "神秘来源字段",
      }),
    ];

    const transport = createFakeTransport({
      listSessions: async () => ({ items: [makeSession({ pending_count: 0 })], total: 1, next_cursor: null }),
      sessionEvents: async () => ({
        outcome: "found",
        detail: { items: events, total: events.length, human_total: 1, has_before: false, has_after: false, hidden_chars: false },
      }),
      sessionMemories: async () => ({
        outcome: "found",
        detail: { items: [], total: 0, pending_total: 0, next_cursor: null },
      }),
    });

    const origWidth = window.innerWidth;
    Object.defineProperty(window, "innerWidth", { configurable: true, value: 960 });

    const user = userEvent.setup();
    try {
      const { container } = render(
        <App transport={transport} initialOptions={{ initialPage: "conversations" }} />,
      );

      await screen.findByText("你好");
      expect(screen.getByText("由另一个 Agent 发来")).toBeInTheDocument();
      expect(screen.getByText("来历不明")).toBeInTheDocument();

      // Unknown message MUST NOT be labeled "你"!
      const unknownSlot = screen.getByTestId("conv-msg-e-unknown");
      expect(unknownSlot.textContent).not.toContain("你 ");

      // Harness + compaction collapsed into 1 row, expandable on click.
      const harnessBtn = screen.getByRole("button", { name: "程序插入了 2 条，已收起" });
      expect(screen.queryByText("系统上下文1")).not.toBeInTheDocument();
      await user.click(harnessBtn);
      expect(screen.getByText("系统上下文1")).toBeInTheDocument();
      expect(screen.getByText("压缩摘要2")).toBeInTheDocument();

      // Agent message renders Markdown with raw toggle.
      const agentSlot = screen.getByTestId("conv-msg-e-agent");
      expect(agentSlot.querySelector("strong")?.textContent).toBe("加粗回复");
      await user.click(within(agentSlot).getByRole("button", { name: "原文" }));
      expect(agentSlot.textContent).toContain("**加粗回复**");

      // Narrow width -> single-column layout with ZERO connector SVG.
      const stage = container.querySelector(".conv-stage");
      expect(stage).toHaveAttribute("data-layout-mode", "single-column");
      expect(container.querySelector(".conv-connectors-layer")).toBeNull();
    } finally {
      Object.defineProperty(window, "innerWidth", { configurable: true, value: origWidth });
    }
  });

  it("sends byte-for-byte identical ApproveInput in ConversationsPage and PendingReviewsPage, and enforces expand-before-approve, conflict, cancel, and outcome_unknown", async () => {
    const sharedPending = makePendingItem({
      memory_id: "mem-parity",
      head_version_id: "ver-parity-1",
      head_content_hash: "ab".repeat(32),
      head_title: "同源审批条目",
      head_body: "简短正文。",
    });

    const recordedCalls: ApproveInput[] = [];
    const buildTransport = () =>
      createFakeTransport({
        listPendingReviews: async () => ({ items: [sharedPending], total: 1, next_cursor: null }),
        listSessions: async () => ({ items: [makeSession({ pending_count: 1 })], total: 1, next_cursor: null }),
        sessionEvents: async () => ({
          outcome: "found",
          detail: {
            items: [makeSesEvent({ event_id: "evt-1", text: "这是核对到的原话" })],
            total: 1,
            human_total: 1,
            has_before: false,
            has_after: false,
            hidden_chars: false,
          },
        }),
        sessionMemories: async () => ({
          outcome: "found",
          detail: {
            items: [
              makeSesMemory({
                memory: {
                  ...makeSesMemory().memory,
                  memory_id: "mem-parity",
                  version_id: "ver-parity-1",
                  title: "同源审批条目",
                },
                body: "简短正文。",
                pending: sharedPending,
              }),
            ],
            total: 1,
            pending_total: 1,
            next_cursor: null,
          },
        }),
        approve: async (input) => {
          recordedCalls.push(input);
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

    // 1. Approve on PendingReviewsPage
    const r1 = render(<App transport={buildTransport()} initialOptions={{ initialPage: "review" }} />);
    await screen.findByRole("heading", { level: 2, name: "同源审批条目" });
    await user.click(screen.getByRole("button", { name: "批准" }));
    await waitFor(() => expect(recordedCalls).toHaveLength(1));
    r1.unmount();

    // 2. Approve same item on ConversationsPage
    const r2 = render(
      <App transport={buildTransport()} initialOptions={{ initialPage: "conversations" }} />,
    );
    await screen.findByRole("toolbar", { name: "处理这段对话的待审" });
    await user.click(screen.getByRole("button", { name: "批准" }));
    await waitFor(() => expect(recordedCalls).toHaveLength(2));
    expect(recordedCalls[1]).toEqual(recordedCalls[0]);
    r2.unmount();

    // 3. Collapsed long card (> 6 lines) MUST disable Approve until expanded!
    const longBody = Array.from({ length: 9 }, (_, i) => `第 ${i + 1} 行很长的规则说明`).join("\n");
    const longPending = makePendingItem({
      memory_id: "mem-long-card",
      head_title: "需展开的卡片",
      head_body: longBody,
    });
    const transportLong = createFakeTransport({
      listSessions: async () => ({ items: [makeSession({ pending_count: 1 })], total: 1, next_cursor: null }),
      sessionEvents: async () => ({
        outcome: "found",
        detail: {
          items: [makeSesEvent({ event_id: "evt-1" })],
          total: 1,
          human_total: 1,
          has_before: false,
          has_after: false,
          hidden_chars: false,
        },
      }),
      sessionMemories: async () => ({
        outcome: "found",
        detail: {
          items: [
            makeSesMemory({
              memory: { ...makeSesMemory().memory, memory_id: "mem-long-card", title: "需展开的卡片" },
              body: longBody,
              pending: longPending,
            }),
          ],
          total: 1,
          pending_total: 1,
          next_cursor: null,
        },
      }),
      approve: async () => {
        throw { kind: "outcome_unknown", message: "结果未知" };
      },
    });

    render(<App transport={transportLong} initialOptions={{ initialPage: "conversations" }} />);
    await screen.findByRole("toolbar", { name: "处理这段对话的待审" });

    // Before expanding: Approve disabled AND Enter key sends ZERO requests.
    expect(screen.getByRole("button", { name: "批准" })).toBeDisabled();
    fireEvent.keyDown(window, { key: "Enter" });
    expect(transportLong.approve).not.toHaveBeenCalled();

    // Expand full text -> Approve becomes enabled -> outcome_unknown shown & never retried!
    await user.click(screen.getByRole("button", { name: "展开全文" }));
    await waitFor(() => expect(screen.getByRole("button", { name: "批准" })).toBeEnabled());
    await user.click(screen.getByRole("button", { name: "批准" }));

    const alert = await screen.findByRole("alert");
    expect(alert).toHaveTextContent("不知道有没有成功");
    expect(transportLong.approve).toHaveBeenCalledTimes(1);
  });

  it("redirects supersede/archive/stale items to PendingReviewsPage and renders < 200 DOM nodes for 300-message session", async () => {
    const events300 = Array.from({ length: 300 }, (_, i) =>
      makeSesEvent({ event_id: `e300-${i}`, ordinal: i, text: `第 ${i + 1} 条消息内容` }),
    );
    const supPending = makePendingItem({
      memory_id: "mem-sup-dock",
      head_title: "取代旧规则",
      head_supersedes_memory_id: "mem-old",
      pending_supersede: {
        memory_id: "mem-old",
        head_version_id: "v1",
        effective_version_id: "v1",
        effective_basis: "human_approved",
        is_pinned: false,
        superseded_by: null,
      },
    });

    const transport = createFakeTransport({
      listPendingReviews: async () => ({ items: [supPending], total: 1, next_cursor: null }),
      listSessions: async () => ({
        items: [makeSession({ event_count: 300, pending_count: 1 })],
        total: 1,
        next_cursor: null,
      }),
      sessionEvents: async () => ({
        outcome: "found",
        detail: {
          items: events300,
          total: 300,
          human_total: 300,
          has_before: false,
          has_after: false,
          hidden_chars: false,
        },
      }),
      sessionMemories: async () => ({
        outcome: "found",
        detail: {
          items: [
            makeSesMemory({
              memory: { ...makeSesMemory().memory, memory_id: "mem-sup-dock", title: "取代旧规则" },
              evidence: [
                {
                  evidence: {
                    ord: 0,
                    quote: "第 300 条消息内容",
                    event_id: "e300-299",
                    source_state: "matched",
                    span: null,
                    denial_reasons: [],
                    gate_version: 1,
                    checked_at: Date.now(),
                    hidden_chars: false,
                  },
                  in_session: true,
                  ordinal: 299,
                },
              ],
              placement: { event_id: "e300-299", ordinal: 299 },
              pending: supPending,
            }),
          ],
          total: 1,
          pending_total: 1,
          next_cursor: null,
        },
      }),
    });

    const user = userEvent.setup();
    const { container } = render(
      <App transport={transport} initialOptions={{ initialPage: "conversations" }} />,
    );

    const dock = await screen.findByRole("toolbar", { name: "处理这段对话的待审" });
    // Virtualization hard ceiling: strictly fewer than 200 message nodes in DOM (§14.3)!
    const renderedMsgs = container.querySelectorAll(".conv-msg-slot");
    expect(renderedMsgs.length).toBeGreaterThan(0);
    expect(renderedMsgs.length).toBeLessThan(200);

    // Supersede item shows ONLY "去待审页处理", no direct 批准 button.
    expect(within(dock).queryByRole("button", { name: "批准" })).not.toBeInTheDocument();
    await user.click(within(dock).getByRole("button", { name: "去待审页处理" }));

    // Navigates to PendingReviewsPage with "返回" button in header!
    await screen.findByRole("heading", { level: 2, name: "取代旧规则" });
    expect(screen.getByRole("button", { name: "返回" })).toBeInTheDocument();
  });

  it("lazy-loads child sessions on ArrowRight expand, reads 110k-char long message completely via next_text_from, and masks on presence end", async () => {
    const parent = makeSession({ session_id: "s-parent", title: "父会话标题", child_count: 1, pending_count: 0 });
    const child = makeSession({
      session_id: "s-child",
      title: "子会话标题",
      parent_session_id: "s-parent",
      child_count: 0,
      pending_count: 0,
    });

    // 110k-char raw message split across slices with invisible chars stripped.
    const rawStr = ("日志记录ABCDE01234\u200B").repeat(9200); // > 110,000 raw chars
    const rawChars = Array.from(rawStr);
    const cleanFull = rawStr.replace(/\u200B/g, "");
    const sliceAt = (from: number) => {
      const end = Math.min(rawChars.length, from + 30_000);
      const rawSlice = rawChars.slice(from, end).join("");
      return {
        text: rawSlice.replace(/\u200B/g, ""),
        text_from: from,
        total_chars: rawChars.length,
        next_text_from: end < rawChars.length ? end : null,
        hidden_chars: true,
      };
    };

    let verified = true;
    const listSessionsSpy = vi.fn(async (input) => {
      if (!verified) throw { kind: "presence_required", message: "需验证" };
      if (input.parent?.kind === "children_of") {
        return { items: [child], total: 1, next_cursor: null };
      }
      return { items: [parent], total: 1, next_cursor: null };
    });

    const transport = createFakeTransport({
      accessPolicy: async () => makeAccessPolicy({ require_terminal: true }),
      presenceStatus: async () =>
        verified
          ? makePresence({ verified: true, expires_at: Date.now() + 300_000, remaining_ms: 300_000 })
          : makePresence({ verified: false }),
      endVerification: async () => {
        verified = false;
      },
      listSessions: listSessionsSpy,
      sessionEvents: async () => ({
        outcome: "found",
        detail: {
          items: [makeSesEvent({ event_id: "e-110k", ordinal: 0, ...sliceAt(0) })],
          total: 1,
          human_total: 1,
          has_before: false,
          has_after: false,
          hidden_chars: true,
        },
      }),
      sessionMemories: async () => ({
        outcome: "found",
        detail: { items: [], total: 0, pending_total: 0, next_cursor: null },
      }),
      eventContext: async (input) => ({
        outcome: "found",
        detail: makeEventWindow({
          session_id: "s-parent",
          event: { ...makeEventWindow().event, event_id: input.event_id, ...sliceAt(input.text_from) },
        }),
      }),
    });

    const user = userEvent.setup();
    render(<App transport={transport} initialOptions={{ initialPage: "conversations" }} />);

    await screen.findByRole("heading", { level: 2, name: "父会话标题" });
    // Children NOT fetched until expanded!
    expect(listSessionsSpy).toHaveBeenCalledTimes(1);

    // ArrowRight on parent row expands and lazy-loads child session.
    const parentRow = screen.getByRole("button", { name: /父会话标题/ });
    parentRow.focus();
    fireEvent.keyDown(parentRow, { key: "ArrowRight" });
    await screen.findByRole("button", { name: /子会话标题/ });

    // Read entire 110k-char message via "继续显示" strictly using `next_text_from`!
    while (true) {
      const btn = screen.queryByRole("button", { name: /继续显示/ });
      if (!btn) break;
      await user.click(btn);
      await waitFor(() => expect(screen.queryByText("正在继续读取…")).not.toBeInTheDocument());
    }
    const msgEl = screen.getByTestId("conv-msg-e-110k");
    const renderedText = Array.from(msgEl.querySelectorAll(".conv-msg-text"))
      .map((p) => p.textContent ?? "")
      .join("");
    expect(renderedText).toBe(cleanFull);

    // End verification -> immediately masks conversation content from DOM!
    await user.click(screen.getByRole("button", { name: /已验证，点击手动结束验证/ }));
    await screen.findByRole("button", { name: "验证后查看" });
    expect(document.body.textContent).not.toContain("父会话标题");
    expect(document.body.textContent).not.toContain("日志记录ABCDE01234");
  });

  it("jumps from PendingReviewsPage '查看整段对话' to ConversationsPage (with non-source notice when unmatched) and returns via '返回'", async () => {
    const unmatchedItem = makePendingItem({
      memory_id: "mem-unm-jump",
      head_title: "无匹配跳转条目",
      head_evidence: [
        {
          ord: 0,
          quote: "未核对上的句子",
          event_id: null,
          source_state: "unmatched",
          span: null,
          denial_reasons: [{ code: "evidence_not_matched", label: "没有核对上" }],
          gate_version: 1,
          checked_at: Date.now(),
          hidden_chars: false,
        },
      ],
    });

    const targetSes = makeSession({ session_id: "silt-ses-u", title: "锚点目标对话", pending_count: 0 });
    const transport = createFakeTransport({
      daemonStatus: async () => makeDaemonStatus({ pending_reviews: 1 }),
      listPendingReviews: async () => ({ items: [unmatchedItem], total: 1, next_cursor: null }),
      memoryDetail: async () => ({
        outcome: "found",
        detail: makeMemoryDetail({
          memory_id: "mem-unm-jump",
          anchor: { session_id: "silt-ses-u", event_id: "evt-anchor-1" },
        }),
      }),
      eventContext: async () => ({
        outcome: "found",
        detail: makeEventWindow({
          session_id: "silt-ses-u",
          event: { ...makeEventWindow().event, event_id: "evt-anchor-1", text: "提交前的一句话" },
        }),
      }),
      listSessions: async () => ({ items: [targetSes], total: 1, next_cursor: null }),
      sessionEvents: async () => ({
        outcome: "found",
        detail: {
          items: [makeSesEvent({ event_id: "evt-anchor-1", ordinal: 0, text: "提交前的一句话" })],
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
    render(<App transport={transport} initialOptions={{ initialPage: "review" }} />);

    await screen.findByRole("heading", { level: 2, name: "无匹配跳转条目" });
    await user.click(screen.getByRole("button", { name: "查看整段对话" }));

    await screen.findByRole("heading", { level: 2, name: "锚点目标对话" });
    expect(screen.getByText(/不代表这条消息是原话出处/)).toBeInTheDocument();

    await user.click(screen.getByRole("button", { name: "返回" }));
    await screen.findByRole("heading", { level: 2, name: "无匹配跳转条目" });
  });

  it("handles conflict, presence_cancelled, empty session, missing session, and hostile XSS safely", async () => {
    const item = makePendingItem({
      memory_id: "mem-conv-conflict",
      head_title: "冲突测试 <script>alert(1)</script>",
      head_body: "原正文 <img src=x onerror=alert(1)>",
    });

    let failMode: "cancel" | "conflict" = "cancel";
    const transport = createFakeTransport({
      listSessions: async () => ({
        items: [
          makeSession({
            session_id: "s-conflict",
            title: "含 XSS <script>bad()</script> 会话",
            pending_count: 1,
          }),
          makeSession({
            session_id: "s-empty",
            title: null,
            title_source: "none",
            event_count: 0,
            human_count: 0,
            memory_count: 0,
            pending_count: 0,
          }),
        ],
        total: 2,
        next_cursor: null,
      }),
      sessionEvents: async (input) => {
        if (input.session_id === "s-empty") {
          return {
            outcome: "found",
            detail: { items: [], total: 0, human_total: 0, has_before: false, has_after: false, hidden_chars: false },
          };
        }
        return {
          outcome: "found",
          detail: {
            items: [makeSesEvent({ event_id: "evt-1", text: "用户消息 <img src=x onerror=bad()>" })],
            total: 1,
            human_total: 1,
            has_before: false,
            has_after: false,
            hidden_chars: false,
          },
        };
      },
      sessionMemories: async (input) => {
        if (input.session_id === "s-empty") {
          return {
            outcome: "found",
            detail: { items: [], total: 0, pending_total: 0, next_cursor: null },
          };
        }
        return {
          outcome: "found",
          detail: {
            items: [
              makeSesMemory({
                memory: {
                  ...makeSesMemory().memory,
                  memory_id: "mem-conv-conflict",
                  title: "冲突测试 <script>alert(1)</script>",
                },
                body: "原正文 <img src=x onerror=alert(1)>",
                pending: item,
              }),
            ],
            total: 1,
            pending_total: 1,
            next_cursor: null,
          },
        };
      },
      approve: async () => {
        if (failMode === "cancel") {
          throw { kind: "presence_cancelled", message: "用户取消验证" };
        }
        return { outcome: "content_hash_mismatch" };
      },
      editAndApprove: async () => {
        throw { kind: "daemon_error", code: "memory_changed", message: "记忆刚变过" };
      },
      memoryDetail: async () => ({
        outcome: "found",
        detail: makeMemoryDetail({
          memory_id: "mem-conv-conflict",
          head_version_id: "ver-latest-2",
          version: {
            ...makeMemoryDetail().version,
            version_id: "ver-latest-2",
            title: "别人改过的最新版",
            body: "别人改过的最新正文。",
          },
        }),
      }),
    });

    const user = userEvent.setup();
    const { container } = render(
      <App transport={transport} initialOptions={{ initialPage: "conversations" }} />,
    );

    await screen.findByRole("heading", { level: 2, name: "含 XSS <script>bad()</script> 会话" });
    expect(container.querySelectorAll("script")).toHaveLength(0);
    expect(container.querySelectorAll("img")).toHaveLength(0);
    expect(container.querySelectorAll("a[href]")).toHaveLength(0);

    // 1. Presence cancelled -> warning toast, card stays pending.
    await user.click(screen.getByRole("button", { name: "批准" }));
    await screen.findByText("未完成身份验证，没有做任何改动。");

    // 2. Edit-and-approve hits `memory_changed` -> preserves draft and shows latest version!
    failMode = "conflict";
    await user.click(screen.getByRole("button", { name: "改后批准" }));
    const bodyInput = screen.getByLabelText("正文") as HTMLTextAreaElement;
    await user.clear(bodyInput);
    await user.type(bodyInput, "我的保留草稿");
    await user.click(screen.getByRole("button", { name: "保存并批准" }));

    await screen.findByText("这条记忆刚刚更新了新版本，你的草稿已完整保留");
    expect((screen.getByLabelText("正文") as HTMLTextAreaElement).value).toBe("我的保留草稿");
    expect(screen.getByText("别人改过的最新正文。")).toBeInTheDocument();

    // Abandon edit and switch to empty session (with fallback "来源，时间" title).
    await user.click(screen.getByRole("button", { name: "取消修改" }));
    await user.click(screen.getByRole("button", { name: "放弃修改" }));
    await user.click(screen.getByRole("button", { name: /Claude Code，今天/ }));
    await screen.findByText("这段对话里还没有消息");
  });

  it("shows clear notice instead of blank screen when target session does not exist", async () => {
    const transport = createFakeTransport({
      listSessions: async () => ({ items: [], total: 0, next_cursor: null }),
    });

    render(
      <App
        transport={transport}
        initialOptions={{
          initialPage: "conversations",
          initialConversationTarget: { sessionId: "silt-ses-deleted" },
        }}
      />,
    );
    await screen.findByText("这条对话已不存在或已删除。");
  });

  it("shows per-page update notice when daemon returns route_not_found for conversations", async () => {
    const transport = createFakeTransport({
      listSessions: async () => {
        throw { kind: "route_not_found", code: "not_found", message: "缺少接口" };
      },
    });

    render(<App transport={transport} initialOptions={{ initialPage: "conversations" }} />);
    await screen.findByText(/当前后台服务缺少「对话」所需接口/);
  });
});
