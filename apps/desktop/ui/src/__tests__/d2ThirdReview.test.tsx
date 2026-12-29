import { act, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { App } from "../App";
import type {
  PendingReviewItemView,
  SessionEventItemView,
  SessionListItemView,
  SessionMemoryItemView,
} from "../bindings";
import { eventWindowReducer, mergeRefreshedEventWindow } from "../hooks/useConversationEvents";
import {
  createFakeTransport,
  makeAccessPolicy,
  makeDaemonStatus,
  makeMemoryDetail,
  makeMemoryListItem,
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
    session_id: "ses-r3-1",
    provider: "claude_code",
    native_session_id: "nat-r3-1",
    title: "第三轮测试会话",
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
    event_id: `evt-r3-${ordinal}`,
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
          head_reason: opts.reason ?? "提议理由",
          head_recorded_at: FIXTURE_NOW - (50 - ordinal) * 1000,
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
                recorded_at: FIXTURE_NOW - 86_400_000,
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
              checked_at: FIXTURE_NOW,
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
      recorded_at: FIXTURE_NOW - (50 - ordinal) * 1000,
      approved_at: pending ? null : FIXTURE_NOW,
      provider: "claude_code",
      hidden_chars: false,
    },
    body,
    is_head: true,
    is_effective: !pending,
    head_state: pending ? "proposed" : "active",
    submitted_here: true,
    submitted_provider: "claude_code",
    submitted_native_session_id: "nat-r3-1",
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
          checked_at: FIXTURE_NOW,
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
  const m = makeSessionMemory("A", 0, "evt-r3-0");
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

afterEach(() => {
  vi.restoreAllMocks();
  vi.useRealTimers();
});

// =============================================================================
// Blocking #1: Seen tracking (1a, 1b, 1c + Non-blocking #2)
// =============================================================================

describe("Round 3 Blocking #1 — Seen tracking (1a, 1b, 1c + NB #2)", () => {
  it("1a: does NOT record seen before initial scroll-to-end settles; unlocks Approve only after jumping to card", async () => {
    const orig = HTMLElement.prototype.getBoundingClientRect;
    vi.spyOn(HTMLElement.prototype, "getBoundingClientRect").mockImplementation(function (
      this: HTMLElement,
    ) {
      const root = this.closest(".conv-scroll") as HTMLDivElement | null;
      const y = root?.scrollTop ?? 0;
      if (this.classList.contains("conv-scroll")) {
        Object.defineProperties(this, {
          clientHeight: { value: 520, configurable: true },
          scrollHeight: { value: this.querySelector(".conv-stage") ? 6000 : 520, configurable: true },
        });
        return makeRect(0, 520);
      }
      if (this.classList.contains("conv-dock")) return makeRect(425, 80);
      if (this.classList.contains("conv-stage")) return makeRect(100 - y, 5700);
      if (this.classList.contains("conv-card-slot")) return makeRect(200 - y, 140);
      if (this.classList.contains("body-end-sentinel")) return makeRect(310 - y, 1);
      return orig.call(this);
    });

    const { t } = renderConversations({
      sessionEvents: async () => evtPage(Array.from({ length: 60 }, (_, i) => makeEvent(i))),
    });

    await screen.findByTestId("conv-card-A");
    const root = document.querySelector(".conv-scroll")!;
    expect(root.scrollTop).toBe(5480);

    // Card 0 is way above viewport after settling at bottom -> Approve/Edit/Dismiss MUST be disabled!
    expect(screen.getByRole("button", { name: "批准" })).toBeDisabled();
    expect(screen.getByRole("button", { name: "改后批准" })).toBeDisabled();
    expect(screen.getByRole("button", { name: "驳回" })).toBeDisabled();

    // Clicking "看这条记忆" scrolls to card 0 -> settles -> Approve becomes enabled!
    fireEvent.click(screen.getByRole("button", { name: "看这条记忆" }));
    await waitFor(() => expect(screen.getByRole("button", { name: "批准" })).toBeEnabled());
    fireEvent.click(screen.getByRole("button", { name: "批准" }));
    await waitFor(() => expect(t.approve).toHaveBeenCalledTimes(1));
  });

  it("1b: blocks edit-and-approve when first line is edited without seeing long body tail, on BOTH ConversationsPage and PendingReviewsPage", async () => {
    const longBody = "开头\n" + "测试行\n".repeat(88) + "末行";

    // Part 1: ConversationsPage
    const m = makeSessionMemory("A", 0, "evt-r3-0", { body: longBody });
    const conv = renderConversations({ sessionMemories: async () => memPage(m) });
    fireEvent.click(await findBtn("改后批准"));
    const convArea = await screen.findByLabelText("正文");
    Object.defineProperties(convArea, {
      scrollHeight: { value: 1000, configurable: true },
      clientHeight: { value: 100, configurable: true },
      scrollTop: { value: 0, configurable: true },
    });
    fireEvent.change(convArea, { target: { value: "改" + longBody } });
    fireEvent.click(await findBtn("保存并批准"));
    expect(conv.t.editAndApprove).not.toHaveBeenCalled();

    // Scrolling textarea to bottom unlocks saving!
    Object.defineProperty(convArea, "scrollTop", { value: 900, configurable: true });
    fireEvent.scroll(convArea);
    fireEvent.click(await findBtn("保存并批准"));
    await waitFor(() => expect(conv.t.editAndApprove).toHaveBeenCalledTimes(1));
    conv.unmount();

    // Part 2: PendingReviewsPage (body-end below fold)
    const orig = HTMLElement.prototype.getBoundingClientRect;
    vi.spyOn(HTMLElement.prototype, "getBoundingClientRect").mockImplementation(function (
      this: HTMLElement,
    ) {
      if (this.classList.contains("detail-scroll")) return makeRect(0, 400);
      if (this.classList.contains("body-end-sentinel")) return makeRect(1500, 1);
      if (this.tagName === "TEXTAREA") return makeRect(100, 120);
      return orig.call(this);
    });
    const prItem = makePendingItem({
      memory_id: "mem-pr-1b",
      head_title: "待审长文",
      head_body: longBody,
    });
    const tPr = createFakeTransport({
      listPendingReviews: async () => ({ items: [prItem], total: 1, next_cursor: null }),
    });
    render(<App transport={tPr} />);
    await screen.findByRole("heading", { level: 2, name: "待审长文" });
    fireEvent.click(await findBtn("改后批准"));
    const prArea = await screen.findByLabelText("正文");
    Object.defineProperties(prArea, {
      scrollHeight: { value: 1000, configurable: true },
      clientHeight: { value: 100, configurable: true },
      scrollTop: { value: 0, configurable: true },
    });
    fireEvent.change(prArea, { target: { value: "改" + longBody } });
    fireEvent.click(await findBtn("保存并批准"));
    expect(tPr.editAndApprove).not.toHaveBeenCalled();

    Object.defineProperty(prArea, "scrollTop", { value: 900, configurable: true });
    fireEvent.scroll(prArea);
    fireEvent.click(await findBtn("保存并批准"));
    await waitFor(() => expect(tPr.editAndApprove).toHaveBeenCalledTimes(1));
  });

  it("1b + NB #2: allows saving title-only edit once editor textarea is scrolled to bottom AND its bottom edge is visible above dock", async () => {
    let taBottom = 490; // initially behind dock (dock top = 420)
    const orig = HTMLElement.prototype.getBoundingClientRect;
    vi.spyOn(HTMLElement.prototype, "getBoundingClientRect").mockImplementation(function (
      this: HTMLElement,
    ) {
      if (this.classList.contains("conv-scroll")) return makeRect(0, 500);
      if (this.classList.contains("conv-dock")) return makeRect(420, 80);
      if (this.classList.contains("conv-card-slot")) return makeRect(60, 320);
      if (this.classList.contains("conv-card-editor")) return makeRect(80, 300);
      if (this.tagName === "TEXTAREA") return makeRect(taBottom - 120, 120);
      return orig.call(this);
    });

    const m = makeSessionMemory("A", 0, "evt-r3-0", { body: "测试行\n".repeat(88) });
    const { t } = renderConversations({ sessionMemories: async () => memPage(m) });

    fireEvent.click(await findBtn("改后批准"));
    fireEvent.change(await screen.findByLabelText("标题"), { target: { value: "只改标题" } });
    const area = screen.getByLabelText("正文");
    Object.defineProperties(area, {
      scrollHeight: { value: 1000, configurable: true },
      clientHeight: { value: 100, configurable: true },
      scrollTop: { value: 900, configurable: true },
    });
    // Textarea scrolled to bottom, BUT bottom edge (490) is obstructed by dock (420) -> STILL blocked!
    fireEvent.scroll(area);
    fireEvent.click(await findBtn("保存并批准"));
    expect(t.editAndApprove).not.toHaveBeenCalled();

    // Bring textarea bottom edge above dock (350 <= 420) -> now seen -> title-only save succeeds!
    taBottom = 350;
    fireEvent.scroll(document.querySelector(".conv-scroll")!);
    fireEvent.click(await findBtn("保存并批准"));
    await waitFor(() => expect(t.editAndApprove).toHaveBeenCalledTimes(1));
  });

  it("1c: clears editor-body-seen after rebasing onto a new version", async () => {
    const longV1 = "第一版\n" + "测试行\n".repeat(88);
    const longV2 = "第二版\n" + "新测试行\n".repeat(88);
    const v1 = makeSessionMemory("A", 0, "evt-r3-0", { versionId: "v1", body: longV1 });
    const v2 = makeSessionMemory("A", 0, "evt-r3-0", {
      versionId: "v2",
      contentHash: "2".repeat(64),
      body: longV2,
    });
    let stage = 0;
    const submit = vi.fn(async () => {
      stage += 1;
      if (stage === 1) {
        return {
          outcome: "version_conflict" as const,
          detail: { memory_id: "A", head_version_id: "v2" },
        };
      }
      return {
        outcome: "approved_existing" as const,
        detail: {
          memory_id: "A",
          version_id: "v2",
          superseded_memory_id: null,
          supersede_declined: false,
        },
      };
    });

    renderConversations({
      sessionMemories: async () => (stage === 0 ? memPage(v1) : memPage(v2)),
      editAndApprove: submit,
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
            title: "记忆标题 A",
            body: longV2,
          },
        }),
      }),
    });

    fireEvent.click(await findBtn("改后批准"));
    const area = await screen.findByLabelText("正文");
    Object.defineProperties(area, {
      scrollHeight: { value: 1000, configurable: true },
      clientHeight: { value: 100, configurable: true },
      scrollTop: { value: 900, configurable: true },
    });
    fireEvent.scroll(area);
    fireEvent.click(await findBtn("保存并批准"));
    await screen.findByText(/第二版/);

    // Reset textarea scroll to top BEFORE rebasing onto v2!
    Object.defineProperty(area, "scrollTop", { value: 0, configurable: true });
    fireEvent.click(await findBtn("基于此最新版本继续提交我的修改"));
    await waitFor(() => expect(screen.getByRole("button", { name: "保存并批准" })).toBeEnabled());

    // Editor seen from v1 MUST have been cleared on rebase -> cannot save v2 until scrolled again!
    fireEvent.click(screen.getByRole("button", { name: "保存并批准" }));
    expect(submit).toHaveBeenCalledTimes(1);

    Object.defineProperty(area, "scrollTop", { value: 900, configurable: true });
    fireEvent.scroll(area);
    fireEvent.click(screen.getByRole("button", { name: "保存并批准" }));
    await waitFor(() => expect(submit).toHaveBeenCalledTimes(2));
  });
});

// =============================================================================
// Blocking #2: Rebase state machine (2a–2f + Non-blocking #8)
// =============================================================================

describe("Round 3 Blocking #2 — Conflict rebase state machine (2a–2f + NB #8)", () => {
  function setupConflict() {
    const v1 = makeSessionMemory("A", 0, "evt-r3-0", { versionId: "v1", body: "原始正文" });
    const v2 = makeSessionMemory("A", 0, "evt-r3-0", {
      versionId: "v2",
      contentHash: "2".repeat(64),
      body: "已看到的第二版",
    });
    const v3 = makeSessionMemory("A", 0, "evt-r3-0", {
      versionId: "v3",
      contentHash: "3".repeat(64),
      body: "未看到的第三版",
    });
    let delayed = deferred<ReturnType<typeof memPage>>();
    let stage = 0;
    const submit = vi.fn(async () => {
      stage += 1;
      return {
        outcome: "version_conflict" as const,
        detail: { memory_id: "A", head_version_id: "v2" },
      };
    });
    const view = renderConversations({
      sessionMemories: async () => (stage === 0 ? memPage(v1) : delayed.promise),
      editAndApprove: submit,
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
            title: "记忆标题 A",
            body: v2.body,
          },
        }),
      }),
    });
    return {
      ...view,
      v1,
      v2,
      v3,
      submit,
      getDelayed: () => delayed,
      resetDelayed: () => {
        delayed = deferred<ReturnType<typeof memPage>>();
        return delayed;
      },
    };
  }

  async function triggerAdopt() {
    fireEvent.click(await findBtn("改后批准"));
    fireEvent.change(await screen.findByLabelText("正文"), { target: { value: "第一次修改" } });
    fireEvent.click(await findBtn("保存并批准"));
    await screen.findByText("已看到的第二版");
    fireEvent.click(await findBtn("基于此最新版本继续提交我的修改"));
  }

  it("2a + 2b: locks submit while reloading, lets user keep typing, and preserves latest typed draft on rebase resolve", async () => {
    const { v2, getDelayed } = setupConflict();
    await triggerAdopt();

    // 2a: Submit button locked while reload is in flight, textarea stays editable!
    expect(screen.getByRole("button", { name: "保存并批准" })).toBeDisabled();
    const box = screen.getByLabelText("正文");
    expect(box).toBeEnabled();
    fireEvent.change(box, { target: { value: "重读期间继续写的文字" } });

    // 2b: Resolving reload keeps the LIVE draft, never overwriting with "第一次修改"!
    await act(async () => getDelayed().resolve(memPage(v2)));
    expect(screen.getByLabelText("正文")).toHaveValue("重读期间继续写的文字");
    await waitFor(() => expect(screen.getByRole("button", { name: "保存并批准" })).toBeEnabled());
  });

  it("2c: surfaces unseen v3 returned during rebase as a new conflict instead of silently putting v3 into expected_state", async () => {
    const { v3, getDelayed, submit } = setupConflict();
    await triggerAdopt();

    await act(async () => getDelayed().resolve(memPage(v3)));

    // Unseen v3 MUST be displayed as a new conflict and Save MUST remain locked!
    await screen.findByText("未看到的第三版");
    expect(screen.getByRole("button", { name: "保存并批准" })).toBeDisabled();
    expect(submit).toHaveBeenCalledTimes(1);
  });

  it("2d: keeps submit locked and draft intact with a Retry button when rebase reload fails (no false switched toast)", async () => {
    const { v2, getDelayed, resetDelayed } = setupConflict();
    await triggerAdopt();

    await act(async () => getDelayed().reject({ kind: "daemon_error", message: "读取失败" }));

    expect(screen.getByRole("button", { name: "保存并批准" })).toBeDisabled();
    expect(screen.getByLabelText("正文")).toHaveValue("第一次修改");
    expect(document.body.textContent).not.toContain("已切换到最新版本作为修改基础");

    const retryBtn = await findBtn("重试切换基础");
    const nextDeferred = resetDelayed();
    fireEvent.click(retryBtn);
    await act(async () => nextDeferred.resolve(memPage(v2)));
    await waitFor(() => expect(screen.getByRole("button", { name: "保存并批准" })).toBeEnabled());
  });

  it("2e: invalidates late rebase reload if masked or switched away while in flight while preserving draft", async () => {
    let verified = true;
    const s1 = makeSession({ session_id: "ses-1", title: "会话甲" });
    const s2 = makeSession({ session_id: "ses-2", title: "会话乙" });
    const v1 = makeSessionMemory("A", 0, "evt-r3-0", { versionId: "v1", body: "原始正文" });
    const v2 = makeSessionMemory("A", 0, "evt-r3-0", {
      versionId: "v2",
      contentHash: "2".repeat(64),
      body: "已看到的第二版",
    });
    const delayed = deferred<ReturnType<typeof memPage>>();
    let stage = 0;

    renderConversations({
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
      verifyPresence: async () => {
        verified = true;
        return makePresence({ verified: true, expires_at: Date.now() + 300_000, remaining_ms: 300_000 });
      },
      listSessions: async (input) => {
        if (input.session_ids?.includes("ses-1")) return { items: [s1], total: 1, next_cursor: null };
        return { items: [s1, s2], total: 2, next_cursor: null };
      },
      sessionMemories: async (input) => {
        if (input.session_id === "ses-2") return memPage();
        return stage === 0 ? memPage(v1) : stage === 1 ? delayed.promise : memPage(v2);
      },
      editAndApprove: async () => {
        stage = 1;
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
            title: "记忆标题 A",
            body: v2.body,
          },
        }),
      }),
    });

    await triggerAdopt();
    // Switch to session B and confirm discarding edit while rebase reload is in flight!
    fireEvent.click(screen.getByRole("button", { name: /会话乙/ }));
    await screen.findByText("放弃尚未保存的修改？");
    fireEvent.click(screen.getByRole("button", { name: "放弃修改" }));
    await waitFor(() => expect(screen.queryByLabelText("正文")).toBeNull());

    // Late rebase resolve from ses-1 MUST be discarded: NO switched toast & NO restored draft on ses-2!
    await act(async () => delayed.resolve(memPage(v2)));
    expect(document.body.textContent).not.toContain("已切换到最新版本作为修改基础");
    expect(screen.queryByDisplayValue("第一次修改")).toBeNull();
  });

  it("2f + NB #8: disables Save, preserves draft, and guides to PendingReviewsPage when rebased proposal becomes restricted", async () => {
    const { v2, getDelayed, submit } = setupConflict();
    v2.pending!.head_supersedes_memory_id = "X";

    await triggerAdopt();
    await act(async () => getDelayed().resolve(memPage(v2)));

    // Draft MUST be preserved, Save button MUST NOT be available, dock/panel guides to 待审页!
    await screen.findByDisplayValue("第一次修改");
    expect(screen.queryByRole("button", { name: "保存并批准" })).toBeNull();
    expect(screen.getAllByRole("button", { name: "去待审页处理" }).length).toBeGreaterThan(0);
    expect(submit).toHaveBeenCalledTimes(1);
  });
});

// =============================================================================
// Blocking #3: Purge & cleanup residuals (3a, 3b, 3c + Non-blocking #4)
// =============================================================================

describe("Round 3 Blocking #3 — Cleanup residuals & event reducer (3a–3c + NB #4)", () => {
  it("3a: immediately drops event_not_in_session events and falls back to end page after consecutive misses", async () => {
    let gone = false;
    const api = vi.fn(async (input: { position: { kind: string; event_id?: string } }) =>
      gone
        ? input.position.kind === "around"
          ? ({ outcome: "event_not_in_session" as const })
          : evtPage([])
        : evtPage([makeEvent(0), makeEvent(1)]),
    );

    renderConversations({
      daemonStatus: async () => makeDaemonStatus({ latest_seq: gone ? 9 : 8 }),
      sessionEvents: api,
      sessionMemories: async () => memPage(),
      listSessions: async () => ({
        items: [makeSession({ text_purged: gone, title: gone ? null : "原会话", event_count: gone ? 0 : 2 })],
        total: 1,
        next_cursor: null,
      }),
    });

    await screen.findByText("第 0 条用户消息");
    expect(screen.getByText("第 1 条助手回复")).toBeInTheDocument();

    gone = true;
    fireEvent(window, new Event("focus"));
    await screen.findByText("这段对话的正文内容已被清理。");

    await waitFor(() => expect(screen.queryByText("第 0 条用户消息")).toBeNull());
    expect(screen.queryByText("第 1 条助手回复")).toBeNull();
  });

  it("3b: clears old purged cards and quotes when sessionMemories returns empty, preserving only user draft", async () => {
    let gone = false;
    renderConversations({
      daemonStatus: async () => makeDaemonStatus({ latest_seq: gone ? 9 : 8 }),
      sessionEvents: async () => (gone ? evtPage([]) : evtPage([makeEvent(0)])),
      sessionMemories: async () =>
        gone ? memPage() : memPage(makeSessionMemory("A", 0, "evt-r3-0")),
      listSessions: async () => ({
        items: [makeSession({ text_purged: gone, title: gone ? null : "原会话", event_count: gone ? 0 : 1 })],
        total: 1,
        next_cursor: null,
      }),
    });

    await screen.findByText("记忆正文 A");
    fireEvent.click(await findBtn("改后批准"));
    fireEvent.change(await screen.findByLabelText("正文"), { target: { value: "我自己的草稿" } });

    gone = true;
    fireEvent(window, new Event("focus"));
    await screen.findByText("这段对话的正文内容已被清理。");

    await waitFor(() => expect(screen.queryByTestId("conv-card-A")).toBeNull());
    expect(screen.queryByText("记忆正文 A")).toBeNull();
    expect(screen.getByDisplayValue("我自己的草稿")).toBeInTheDocument();
  });

  it("3b: drops a purged quote from the watched card even while its changed proposal is locked", async () => {
    let purged = false;
    const before = makeSessionMemory("Q", 0, "evt-r3-0", {
      quote: "会被清理的原话",
      sourceState: "unmatched",
    });
    const after: SessionMemoryItemView = {
      ...before,
      evidence: [],
      placement: null,
      pending: { ...before.pending!, head_evidence: [] },
    };
    renderConversations({
      daemonStatus: async () => makeDaemonStatus({ latest_seq: purged ? 9 : 8 }),
      sessionEvents: async () => evtPage([makeEvent(purged ? 2 : 0)]),
      sessionMemories: async () => memPage(purged ? after : before),
    });

    await screen.findByText("记忆正文 Q");
    expect(document.body.textContent).toContain("会被清理的原话");

    purged = true;
    fireEvent(window, new Event("focus"));
    await waitFor(() => expect(document.body.textContent).not.toContain("会被清理的原话"));
    expect(screen.getByText("记忆正文 Q")).toBeInTheDocument();
    expect(await findBtn("批准")).toBeDisabled();
  });

  it("3c: a surviving long message can keep loading after a purge discarded its in-flight slice", async () => {
    let purged = false;
    const slice = deferred<never>();
    const long = makeEvent(0, { text: "很长的消息", total_chars: 9000, next_text_from: 4000 });
    renderConversations({
      daemonStatus: async () => makeDaemonStatus({ latest_seq: purged ? 9 : 8 }),
      sessionEvents: async () => evtPage(purged ? [long] : [long, makeEvent(1)]),
      sessionMemories: async () => memPage(),
      eventContext: () => slice.promise,
    });

    fireEvent.click(await findBtn(/^继续显示/));
    expect(await findBtn(/^正在继续读取/)).toBeDisabled();
    purged = true;
    fireEvent(window, new Event("focus"));
    await waitFor(() => expect(screen.queryByText("第 1 条助手回复")).toBeNull());
    expect(await findBtn(/^继续显示/)).toBeEnabled();
  });

  it("3c: a shrunken total drops pages outside the refreshed window and blocks older pagination", () => {
    const all120 = Array.from({ length: 120 }, (_, i) => makeEvent(i));
    const loaded = eventWindowReducer(
      { epoch: 4, events: [], total: 0, humanTotal: 0, hasBefore: false, hasAfter: false },
      {
        type: "replace_window",
        items: all120,
        total: 120,
        humanTotal: 60,
        hasBefore: false,
        hasAfter: false,
      },
    );
    // Events 0..9 were purged; the refreshed window only covers 40..99.
    const refreshed = eventWindowReducer(loaded, {
      type: "merge_refresh",
      expectedEpoch: loaded.epoch,
      fresh: {
        items: all120.slice(40, 100),
        total: 110,
        human_total: 55,
        has_before: true,
        has_after: true,
      },
      onlyHuman: false,
    });
    expect(refreshed.events.map((e) => e.ordinal)).toEqual(
      all120.slice(40, 100).map((e) => e.ordinal),
    );
    expect(refreshed.hasBefore).toBe(true);
    expect(refreshed.hasAfter).toBe(true);
    // A page requested before the purge must not bring the deleted messages back.
    const late = eventWindowReducer(refreshed, {
      type: "prepend_before",
      expectedEpoch: loaded.epoch,
      items: all120.slice(0, 40),
      total: 120,
      humanTotal: 60,
      hasBefore: false,
    });
    expect(late).toBe(refreshed);
  });

  it("3c + NB #4: simultaneous loadBefore and refresh preserves older page, late pre-purge pagination cannot resurrect deleted messages, and retained tail updates hasAfter", async () => {
    // Part 1 (NB #4b): mergeRefreshedEventWindow retaining trailing events must not keep stale hasAfter=false
    const all120 = Array.from({ length: 120 }, (_, i) => makeEvent(i));
    const r = mergeRefreshedEventWindow(
      all120,
      { items: all120.slice(0, 60), has_before: false, has_after: true },
      { prevHasBefore: false, prevHasAfter: false },
    );
    expect(r.items).toHaveLength(120);
    expect(r.hasAfter).toBe(true);

    // Part 2 (NB #4a): simultaneous loadBefore + refresh in same tick preserves [0..59]
    const older = deferred<ReturnType<typeof evtPage>>();
    const fresh = deferred<ReturnType<typeof evtPage>>();
    let seq = 0;
    const slice = (a: number, b: number) => Array.from({ length: b - a }, (_, i) => makeEvent(i + a));
    const api = vi.fn(async (input: { position: { kind: string; event_id?: string } }) =>
      input.position.kind === "end"
        ? evtPage(slice(60, 120), { has_before: true, total: 120 })
        : input.position.kind === "before"
          ? older.promise
          : fresh.promise,
    );
    const view1 = renderConversations({
      daemonStatus: async () => makeDaemonStatus({ latest_seq: seq }),
      sessionEvents: api,
      sessionMemories: async () => memPage(),
    });
    fireEvent.click(await findBtn("加载更早的消息"));
    seq += 1;
    fireEvent(window, new Event("focus"));
    await waitFor(() => expect(api).toHaveBeenCalledTimes(3));
    const anchor = Number(api.mock.calls[2]![0].position.event_id!.split("-").at(-1));
    const start = Math.min(60, anchor - 29);
    await act(async () => {
      older.resolve(evtPage(slice(0, 60), { has_before: false, has_after: true, total: 120 }));
      fresh.resolve(
        evtPage(slice(start, start + 60), { has_before: true, has_after: start < 60, total: 120 }),
      );
    });
    expect(screen.queryByRole("button", { name: "加载更早的消息" })).toBeNull();
    expect(screen.getByText("第 0 条用户消息")).toBeInTheDocument();
    view1.unmount();

    // Part 3 (3c): late pre-purge loadBefore MUST NOT resurrect purged messages!
    const lateOlder = deferred<ReturnType<typeof evtPage>>();
    let purged = false;
    let seq2 = 0;
    renderConversations({
      daemonStatus: async () => makeDaemonStatus({ latest_seq: seq2 }),
      sessionEvents: async (input) => {
        if (input.position.kind === "before") return lateOlder.promise;
        if (purged) return evtPage([], { has_before: false, has_after: false, total: 0 });
        return evtPage([makeEvent(10)], { has_before: true, has_after: false, total: 11 });
      },
      sessionMemories: async () => memPage(),
    });
    fireEvent.click(await findBtn("加载更早的消息"));
    purged = true;
    seq2 += 1;
    fireEvent(window, new Event("focus"));
    await waitFor(() => expect(screen.queryByText("第 10 条用户消息")).toBeNull());

    await act(async () =>
      lateOlder.resolve(evtPage([makeEvent(0)], { has_before: false, has_after: true, total: 11 })),
    );
    expect(screen.queryByText("第 0 条用户消息")).toBeNull();
  });
});

// =============================================================================
// Blocking #4: Unified presence_required guard & mask epoch (4a, 4b)
// =============================================================================

describe("Round 3 Blocking #4 — Presence invalidation & mask epoch (4a, 4b)", () => {
  it("4a: masks immediately when presence_required occurs in by-id recheck OR MemoriesPage background verify", async () => {
    // Part 1: ConversationsPage by-id recheck
    let phase = 0;
    const confirm = deferred<{ items: SessionListItemView[]; total: number; next_cursor: null }>();
    const sessions = vi.fn(async (input: { session_ids?: string[] | null }) =>
      input.session_ids
        ? confirm.promise
        : {
            items: phase === 0 ? [makeSession()] : [makeSession({ session_id: "OTHER", title: "其他" })],
            total: 1,
            next_cursor: null,
          },
    );
    const v1 = renderConversations({
      accessPolicy: async () => makeAccessPolicy({ require_terminal: true }),
      presenceStatus: async () =>
        makePresence({
          verified: phase !== 2,
          expires_at: Date.now() + 300_000,
          remaining_ms: 300_000,
        }),
      daemonStatus: async () => makeDaemonStatus({ latest_seq: phase + 5 }),
      listSessions: sessions,
    });
    await screen.findByText("记忆正文 A");
    fireEvent.click(await findBtn("改后批准"));
    fireEvent.change(await screen.findByLabelText("正文"), { target: { value: "未遮住的草稿" } });
    phase = 1;
    fireEvent(window, new Event("focus"));
    await waitFor(() => expect(sessions.mock.calls.some((c) => c[0].session_ids?.includes("ses-r3-1"))).toBe(true));
    phase = 2;
    await act(async () => confirm.reject({ kind: "presence_required", message: "验证失效" }));
    await findBtn("验证后查看");
    expect(screen.queryByText("第 0 条用户消息")).toBeNull();
    v1.unmount();

    // Part 2: MemoriesPage background verify catching presence_required
    let memPhase = 0;
    const tMem = createFakeTransport({
      accessPolicy: async () => makeAccessPolicy({ require_terminal: true }),
      presenceStatus: async () =>
        makePresence({
          verified: memPhase !== 2,
          expires_at: Date.now() + 300_000,
          remaining_ms: 300_000,
        }),
      daemonStatus: async () => makeDaemonStatus({ latest_seq: memPhase + 1 }),
      listMemories: async () => ({
        items: [makeMemoryListItem({ memory_id: "mem-1", version_id: "v1", title: "机密记忆" })],
        total: 1,
        next_cursor: null,
      }),
      memoryDetail: async () => {
        if (memPhase === 1) {
          memPhase = 2;
          throw { kind: "presence_required", message: "验证失效" };
        }
        return {
          outcome: "found",
          detail: makeMemoryDetail({
            memory_id: "mem-1",
            version: { ...makeMemoryDetail().version, version_id: "v1", title: "机密记忆", body: "机密正文" },
          }),
        };
      },
    });
    render(<App transport={tMem} initialOptions={{ initialPage: "memories" }} />);
    await screen.findByText("机密正文");
    memPhase = 1;
    fireEvent(window, new Event("focus"));
    await findBtn("验证后查看");
    expect(screen.queryByText("机密正文")).toBeNull();
  });

  it("4b: presence_required while already masked bumps mask epoch and discards earlier in-flight metadata", async () => {
    const firstRead = deferred<{ items: SessionListItemView[]; total: number; next_cursor: null }>();
    const guard = deferred<ReturnType<typeof makeDaemonStatus>>();
    const secondRead = deferred<{ items: SessionListItemView[]; total: number; next_cursor: null }>();
    let phase = 0;
    const sessions = vi.fn(async () => (phase === 0 ? firstRead.promise : secondRead.promise));
    const pres = vi.fn(async () =>
      makePresence({
        verified: phase !== 2,
        expires_at: Date.now() + 300_000,
        remaining_ms: 300_000,
      }),
    );

    renderConversations({
      listSessions: sessions,
      accessPolicy: async () => makeAccessPolicy({ require_terminal: true }),
      presenceStatus: pres,
      daemonStatus: async () => (phase === 0 ? makeDaemonStatus() : guard.promise),
    });

    await waitFor(() => expect(sessions).toHaveBeenCalledTimes(1));
    phase = 1;
    fireEvent(document, new Event("visibilitychange"));
    await findBtn("验证后查看");

    // First read fails with presence_required while already masked -> MUST bump mask epoch!
    phase = 2;
    await act(async () => firstRead.reject({ kind: "presence_required", message: "need" }));

    // Earlier in-flight metadata resolves -> MUST be discarded; screen stays masked and no 2nd read!
    await act(async () => guard.resolve(makeDaemonStatus({ pending_reviews: 7 })));
    expect(screen.getByRole("button", { name: "验证后查看" })).toBeInTheDocument();
    expect(sessions).toHaveBeenCalledTimes(1);
    expect(document.querySelector(".count-badge")).toBeNull();
  });
});

// =============================================================================
// Non-blocking #1, #3, #5
// =============================================================================

describe("Round 3 Non-blocking fixes (#1, #3, #5)", () => {
  it("NB #1: revoked formerly-approved version no longer claims '从下次对话起生效'", async () => {
    let phase = 0;
    const m = makeSessionMemory("A", 0, "evt-r3-0");
    const approved = makeSessionMemory("A", 0, "evt-r3-0", { pendingOverride: null });
    const revoked: SessionMemoryItemView = {
      ...approved,
      hidden_chars: true,
      is_effective: false,
      is_head: false,
      head_state: "proposed",
      memory: {
        ...approved.memory,
        effective_basis: null,
        head_state: "proposed",
        active_now: false,
      },
    };
    const fake = createFakeTransport();
    renderConversations({
      daemonStatus: async () => makeDaemonStatus({ latest_seq: phase + 10 }),
      sessionMemories: async () => memPage([m, approved, revoked][phase]!),
      approve: async (input) => {
        phase = 1;
        return fake.approve(input);
      },
    });

    fireEvent.click(await findBtn("批准"));
    await screen.findByText("已批准，从下次对话起生效");
    await waitFor(() => expect(screen.queryByRole("toolbar")).toBeNull());

    phase = 2;
    fireEvent(window, new Event("focus"));
    await screen.findByText("已自动过滤不可见字符");
    expect(screen.queryByText("已批准，从下次对话起生效")).toBeNull();
    expect(screen.getByText(/曾批准/)).toBeInTheDocument();
  });

  it("NB #3: distinguishes sessionMemories load error from confirmed left-pending in preserved draft panel", async () => {
    let verified = true;
    let fail = false;
    renderConversations({
      accessPolicy: async () => makeAccessPolicy({ require_terminal: true }),
      presenceStatus: async () =>
        makePresence({ verified, expires_at: verified ? Date.now() + 300_000 : null }),
      endVerification: async () => {
        verified = false;
      },
      verifyPresence: async () => {
        verified = true;
        fail = true;
        return makePresence({ verified, expires_at: Date.now() + 300_000 });
      },
      sessionMemories: async () => {
        if (fail) throw { kind: "invalid_request", message: "读取失败" };
        return memPage(makeSessionMemory("A", 0, "evt-r3-0"));
      },
    });

    fireEvent.click(await findBtn("改后批准"));
    fireEvent.change(await screen.findByLabelText("正文"), { target: { value: "私密草稿" } });
    fireEvent.click(await findBtn(/点击手动结束验证/));
    await findBtn("验证后查看");

    fireEvent.click(await findBtn("验证后查看"));
    await screen.findByDisplayValue("私密草稿");
    expect(screen.queryByText("这条已不在待审里")).toBeNull();
    expect(screen.getByText(/未能读取/)).toBeInTheDocument();
  });

  it("NB #5: merges full verified child row on page 2 AND batches session_ids <= 100 per call", async () => {
    // Part 1: page-2 child pending badge updates via full verified row
    let done = false;
    const top = makeSession({ child_count: 2, session_id: "P", pending_count: 0 });
    const first = makeSession({
      session_id: "C1",
      title: "子会话一",
      parent_session_id: "P",
      pending_count: 0,
    });
    const child = () =>
      makeSession({
        session_id: "C2",
        title: "子会话二",
        parent_session_id: "P",
        pending_count: done ? 0 : 1,
      });
    const base = createFakeTransport();
    const queried = vi.fn(async (input: { session_ids?: string[] | null; parent?: { kind: string } | null; cursor?: unknown }) => {
      if (input.session_ids) return { items: [child()], next_cursor: null, total: 1 };
      if (input.parent?.kind === "children_of") {
        return {
          items: input.cursor ? [child()] : [first],
          total: 2,
          next_cursor: input.cursor ? null : { session_id: "C1", sort_time: 1 },
        };
      }
      return { items: [top], total: 1, next_cursor: null };
    });

    const v1 = renderConversations({
      listSessions: queried as never,
      sessionMemories: async (input) =>
        input.session_id === "C2" && !done ? memPage(makeSessionMemory("A", 0, "evt-r3-0")) : memPage(),
      approve: async (input) => {
        done = true;
        return base.approve(input);
      },
    });
    fireEvent.keyDown(await findBtn(/第三轮测试会话/), { key: "ArrowRight" });
    fireEvent.click(await findBtn("再显示一些子会话"));
    fireEvent.click(await findBtn(/子会话二/));
    fireEvent.click(await findBtn("批准"));
    await waitFor(() => expect(screen.queryByRole("toolbar")).toBeNull());
    await waitFor(() =>
      expect(within(screen.getByRole("button", { name: /子会话二/ })).queryByTitle("1 条待审")).toBeNull(),
    );
    v1.unmount();

    // Part 2: > 100 missing rows split into <= 100 batches; failed batch keeps rows, succeeded batch removes confirmed-missing
    const rows120 = Array.from({ length: 120 }, (_, i) =>
      makeSession({ session_id: `ses-b-${i}`, title: `批量会话-${i}`, pending_count: 0 }),
    );
    let seq = 10;
    const batchCalls: number[] = [];
    renderConversations({
      daemonStatus: async () => makeDaemonStatus({ latest_seq: seq }),
      sessionMemories: async () => memPage(),
      listSessions: async (input) => {
        if (input.session_ids) {
          batchCalls.push(input.session_ids.length);
          expect(input.session_ids.length).toBeLessThanOrEqual(100);
          // Batch 1 succeeds (ses-b-1 deleted, rest kept); Batch 2 fails!
          if (input.session_ids.includes("ses-b-1")) {
            return {
              items: rows120.filter(
                (r) => input.session_ids!.includes(r.session_id) && r.session_id !== "ses-b-1",
              ),
              total: 99,
              next_cursor: null,
            };
          }
          throw { kind: "daemon_error", message: "第二批超时" };
        }
        if (seq === 10) {
          return input.cursor
            ? { items: rows120.slice(100), total: 120, next_cursor: null }
            : { items: rows120.slice(0, 100), total: 120, next_cursor: { session_id: "ses-b-99", sort_time: 1 } };
        }
        // Background refresh returns only ses-b-0 -> 119 rows missing -> must query in 2 batches (100 + 19)!
        return { items: [rows120[0]!], total: 1, next_cursor: null };
      },
    });
    await screen.findByRole("button", { name: /批量会话-0/ });
    fireEvent.click(await findBtn("加载更多"));
    await screen.findByRole("button", { name: /批量会话-119/ });

    seq = 11;
    fireEvent(window, new Event("focus"));
    await waitFor(() => expect(batchCalls.length).toBeGreaterThanOrEqual(2));
    expect(batchCalls.every((n) => n <= 100)).toBe(true);
    // Batch 1 succeeded -> confirmed-deleted ses-b-1 removed!
    await waitFor(() => expect(screen.queryByRole("button", { name: /批量会话-1\b/ })).toBeNull());
    // Batch 2 failed -> ses-b-119 MUST NOT be removed!
    expect(screen.getByRole("button", { name: /批量会话-119/ })).toBeInTheDocument();
  });
});
