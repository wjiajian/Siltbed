import { act, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { App } from "../App";
import type {
  PendingReviewItemView,
  SessionEventItemView,
  SessionListItemView,
  SessionMemoryItemView,
} from "../bindings";
import {
  createFakeTransport,
  makeAccessPolicy,
  makeConnection,
  makeDaemonStatus,
  makeEventWindow,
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
    session_id: "ses-r5-1",
    provider: "claude_code",
    native_session_id: "nat-r5-1",
    title: "第五轮测试会话",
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
    event_id: `evt-r5-${ordinal}`,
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
    submitted_native_session_id: "nat-r5-1",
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

function clearedCard(m: SessionMemoryItemView): SessionMemoryItemView {
  const cleared = {
    ...m.evidence[0]!.evidence,
    quote: null,
    event_id: null,
    span: null,
    source_state: "purged" as const,
    denial_reasons: [],
    gate_version: null,
    hidden_chars: false,
  };
  return {
    ...m,
    placement: null,
    evidence: [{ evidence: cleared, in_session: false, ordinal: null }],
    pending: m.pending ? { ...m.pending, head_evidence: [cleared] } : null,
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
  const m = makeSessionMemory("A", 0, "evt-r5-0");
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

const bump = async () => {
  await act(async () => {
    fireEvent(window, new Event("focus"));
  });
};

afterEach(() => {
  vi.restoreAllMocks();
  vi.useRealTimers();
});

// =============================================================================
// Rule 1: Per-card lockedPendingIds & single commitSessionMemories (D2 + extras)
// =============================================================================

describe("Round 5 Rule 1 — Per-card lockedPendingIds (D2)", () => {
  it("D2: navigating to B and triggering unrelated refresh NEVER unlocks locked card A", async () => {
    let seq = 1;
    const oldA = makeSessionMemory("A", 0, "evt-r5-0", { effectiveBody: "已获人工批准的旧正文" });
    const changedA = clearedCard(oldA);
    const cardB = makeSessionMemory("B", 2, "evt-r5-2");
    const mem = vi.fn(async () => memPage(seq === 1 ? oldA : changedA, cardB));
    const approve = vi.fn(async (input) => ({
      outcome: "approved" as const,
      detail: {
        memory_id: input.memory_id,
        version_id: input.version_id,
        superseded_memory_id: null,
        supersede_declined: false,
      },
    }));

    renderConversations({
      sessionMemories: mem,
      daemonStatus: async () => makeDaemonStatus({ latest_seq: seq }),
      approve,
      listSessions: async () => ({
        items: [makeSession({ text_purged: seq !== 1, pending_count: 2 })],
        total: 1,
        next_cursor: null,
      }),
      sessionEvents: async () =>
        evtPage(seq === 1 ? [makeEvent(0), makeEvent(2)] : [makeEvent(2)]),
    });

    expect(await findBtn("批准")).toBeEnabled();
    seq += 1;
    await bump();
    await screen.findByText("这段对话的待审记忆刚才在别处发生了变化");
    expect(await findBtn("批准")).toBeDisabled();

    // Switch to unchanged card B -> B is NOT locked and can be acted on!
    fireEvent.click(await findBtn("下一条待审"));
    expect(screen.getByRole("toolbar").textContent).toContain("记忆标题 B");
    expect(screen.queryByText("这段对话的待审记忆刚才在别处发生了变化")).toBeNull();
    expect(await findBtn("批准")).toBeEnabled();

    // Unrelated seq refresh while on B
    seq += 1;
    await bump();
    await waitFor(() => expect(mem).toHaveBeenCalledTimes(3));

    // Switch back to A -> A MUST STILL BE LOCKED!
    fireEvent.click(await findBtn("上一条待审"));
    expect(screen.getByRole("toolbar").textContent).toContain("记忆标题 A");
    expect(screen.getByText("这段对话的待审记忆刚才在别处发生了变化")).toBeInTheDocument();
    expect(await findBtn("批准")).toBeDisabled();

    fireEvent.click(await findBtn("批准"));
    expect(approve).not.toHaveBeenCalled();
  });

  it("R1-approve-B-keeps-A-locked-and-revert-unlocks: approving B keeps A locked, then reverting A to its base auto-unlocks A", async () => {
    let seq = 1;
    let aPurged = false;
    let bApproved = false;
    const oldA = makeSessionMemory("A", 0, "evt-r5-0", { effectiveBody: "已获人工批准的旧正文" });
    const changedA = clearedCard(oldA);
    const cardB = makeSessionMemory("B", 2, "evt-r5-2");
    const doneB = makeSessionMemory("B", 2, "evt-r5-2", { pendingOverride: null });

    const mem = vi.fn(async () =>
      memPage(aPurged ? changedA : structuredClone(oldA), bApproved ? doneB : cardB),
    );
    const approve = vi.fn(async (input) => {
      if (input.memory_id === "B") bApproved = true;
      return {
        outcome: "approved" as const,
        detail: {
          memory_id: input.memory_id,
          version_id: input.version_id,
          superseded_memory_id: null,
          supersede_declined: false,
        },
      };
    });

    renderConversations({
      sessionMemories: mem,
      daemonStatus: async () => makeDaemonStatus({ latest_seq: seq }),
      approve,
      listSessions: async () => ({
        items: [makeSession({ pending_count: bApproved ? 1 : 2 })],
        total: 1,
        next_cursor: null,
      }),
      sessionEvents: async () => evtPage([makeEvent(0), makeEvent(2)]),
    });

    expect(await findBtn("批准")).toBeEnabled();
    // Lock A via same-version quote purge
    aPurged = true;
    seq += 1;
    await bump();
    await screen.findByText("这段对话的待审记忆刚才在别处发生了变化");
    expect(await findBtn("批准")).toBeDisabled();

    // Switch to B and approve B
    fireEvent.click(await findBtn("下一条待审"));
    expect(screen.getByRole("toolbar").textContent).toContain("记忆标题 B");
    expect(await findBtn("批准")).toBeEnabled();
    await act(async () => {
      fireEvent.click(await findBtn("批准"));
    });
    await waitFor(() => expect(approve).toHaveBeenCalledTimes(1));
    expect(approve.mock.calls[0]![0].memory_id).toBe("B");

    // Dock auto-advances back to A -> A MUST STILL BE LOCKED!
    await waitFor(() =>
      expect(screen.getByRole("toolbar").textContent).toContain("记忆标题 A"),
    );
    expect(screen.getByText("这段对话的待审记忆刚才在别处发生了变化")).toBeInTheDocument();
    expect(await findBtn("批准")).toBeDisabled();

    // Now revert A back to exact verified base -> sole automatic unlock!
    aPurged = false;
    seq += 1;
    await bump();
    await waitFor(() =>
      expect(screen.queryByText("这段对话的待审记忆刚才在别处发生了变化")).toBeNull(),
    );
    expect(await findBtn("批准")).toBeEnabled();
  });

  it("R1-reload-B-keeps-A-locked: re-reading for card B accepts only B, never another locked card", async () => {
    let seq = 1;
    const oldA = makeSessionMemory("A", 0, "evt-r5-0", { effectiveBody: "已获人工批准的旧正文" });
    const oldB = makeSessionMemory("B", 2, "evt-r5-2", { effectiveBody: "另一条旧正文" });
    const mem = vi.fn(async () =>
      seq === 1 ? memPage(oldA, oldB) : memPage(clearedCard(oldA), clearedCard(oldB)),
    );
    renderConversations({
      sessionMemories: mem,
      daemonStatus: async () => makeDaemonStatus({ latest_seq: seq }),
      listSessions: async () => ({
        items: [makeSession({ text_purged: seq !== 1, pending_count: 2 })],
        total: 1,
        next_cursor: null,
      }),
      sessionEvents: async () =>
        evtPage(seq === 1 ? [makeEvent(0), makeEvent(1), makeEvent(2)] : [makeEvent(1)]),
    });

    expect(await findBtn("批准")).toBeEnabled();
    seq += 1;
    await bump();
    await screen.findByText("这段对话的待审记忆刚才在别处发生了变化");

    fireEvent.click(await findBtn("下一条待审"));
    expect(screen.getByRole("toolbar").textContent).toContain("记忆标题 B");
    expect(await findBtn("批准")).toBeDisabled();
    fireEvent.click(await findBtn("重新读取"));
    await waitFor(() =>
      expect(screen.queryByText("这段对话的待审记忆刚才在别处发生了变化")).toBeNull(),
    );
    expect(screen.getByRole("toolbar").textContent).toContain("记忆标题 B");

    fireEvent.click(await findBtn("上一条待审"));
    expect(screen.getByRole("toolbar").textContent).toContain("记忆标题 A");
    expect(screen.getByText("这段对话的待审记忆刚才在别处发生了变化")).toBeInTheDocument();
    expect(await findBtn("批准")).toBeDisabled();
  });

  it("R1-non-active-same-version-purge-locks: purging quote on non-active card locks it so switching to it shows locked state", async () => {
    let seq = 1;
    const cardA = makeSessionMemory("A", 0, "evt-r5-0");
    const cardB = makeSessionMemory("B", 2, "evt-r5-2", { effectiveBody: "旧生效正文" });
    const purgedB = clearedCard(cardB);

    const mem = vi.fn(async () => memPage(cardA, seq === 1 ? cardB : purgedB));
    renderConversations({
      sessionMemories: mem,
      daemonStatus: async () => makeDaemonStatus({ latest_seq: seq }),
      listSessions: async () => ({
        items: [makeSession({ pending_count: 2 })],
        total: 1,
        next_cursor: null,
      }),
      sessionEvents: async () => evtPage([makeEvent(0), makeEvent(2)]),
    });

    // Staying on A (active card)
    expect(await findBtn("批准")).toBeEnabled();
    expect(screen.getByRole("toolbar").textContent).toContain("记忆标题 A");

    // Background refresh purges quote on non-active card B (same version!)
    seq += 1;
    await bump();
    await waitFor(() => expect(mem).toHaveBeenCalledTimes(2));

    // A itself is NOT locked!
    expect(screen.queryByText("这段对话的待审记忆刚才在别处发生了变化")).toBeNull();
    expect(await findBtn("批准")).toBeEnabled();

    // Switch to B -> B MUST be locked!
    fireEvent.click(await findBtn("下一条待审"));
    expect(screen.getByRole("toolbar").textContent).toContain("记忆标题 B");
    expect(screen.getByText("这段对话的待审记忆刚才在别处发生了变化")).toBeInTheDocument();
    expect(await findBtn("批准")).toBeDisabled();
  });

  it("R1-non-active-new-version-unseen: new version on non-active card updates base without stale lock, but requires seeing new version before approving", async () => {
    let seq = 1;
    let bVisible = false;
    const origRect = HTMLElement.prototype.getBoundingClientRect;
    vi.spyOn(HTMLElement.prototype, "getBoundingClientRect").mockImplementation(function (
      this: HTMLElement,
    ) {
      if (this.classList.contains("conv-scroll")) return makeRect(0, 600);
      if (this.classList.contains("conv-dock")) return makeRect(600, 60);
      const card = this.closest('[data-testid^="conv-card-"]');
      if (card?.getAttribute("data-testid") === "conv-card-B") {
        return bVisible ? makeRect(100, 120) : makeRect(1400, 120);
      }
      if (card?.getAttribute("data-testid") === "conv-card-A") {
        return makeRect(40, 120);
      }
      return origRect.call(this);
    });

    const cardA = makeSessionMemory("A", 0, "evt-r5-0");
    const cardBv1 = makeSessionMemory("B", 2, "evt-r5-2", {
      versionId: "ver-B-1",
      body: "B 第一版正文",
    });
    const cardBv2 = makeSessionMemory("B", 2, "evt-r5-2", {
      versionId: "ver-B-2",
      contentHash: "b2".repeat(32),
      body: "B 第二版全新正文",
    });

    const mem = vi.fn(async () => memPage(cardA, seq === 1 ? cardBv1 : cardBv2));
    const approve = vi.fn(async (input) => ({
      outcome: "approved" as const,
      detail: {
        memory_id: input.memory_id,
        version_id: input.version_id,
        superseded_memory_id: null,
        supersede_declined: false,
      },
    }));

    renderConversations({
      sessionMemories: mem,
      daemonStatus: async () => makeDaemonStatus({ latest_seq: seq }),
      approve,
      listSessions: async () => ({
        items: [makeSession({ pending_count: 2 })],
        total: 1,
        next_cursor: null,
      }),
      sessionEvents: async () => evtPage([makeEvent(0), makeEvent(2)]),
    });

    // Initially on A; make B v1 seen first to prove v2 invalidates seen state!
    expect(await findBtn("批准")).toBeEnabled();
    bVisible = true;
    const scroller = document.querySelector(".conv-scroll") as HTMLElement;
    fireEvent.scroll(scroller);
    // Scroll B back off screen while still on A
    bVisible = false;
    fireEvent.scroll(scroller);

    // Non-active B updates to a NEW version v2
    seq += 1;
    await bump();
    await waitFor(() => expect(mem).toHaveBeenCalledTimes(2));

    // Switch to B while B is off-screen: NOT stale-locked, shows v2, but Approve disabled (unseen v2)!
    fireEvent.click(await findBtn("下一条待审"));
    expect(screen.getByRole("toolbar").textContent).toContain("记忆标题 B");
    expect(screen.queryByText("这段对话的待审记忆刚才在别处发生了变化")).toBeNull();
    expect(screen.getByText("B 第二版全新正文")).toBeInTheDocument();
    expect(await findBtn("批准")).toBeDisabled();

    // Bring B v2 into viewport -> Approve unlocks and submits v2!
    bVisible = true;
    fireEvent.scroll(scroller);
    await waitFor(() => expect(screen.getByRole("button", { name: "批准" })).toBeEnabled());
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "批准" }));
    });
    expect(approve).toHaveBeenCalledTimes(1);
    expect(approve.mock.calls[0]![0].version_id).toBe("ver-B-2");
  });
});

// =============================================================================
// Rule 2: Draft carries its own verified basePending (D5 + Pending + Unchanged)
// =============================================================================

describe("Round 5 Rule 2 — Draft carries basePending (D5)", () => {
  it("D5: re-verification after same-version quote purge locks dirty draft and lets user inspect, rebase, and save without losing text", async () => {
    let seq = 1;
    let verified = true;
    const oldA = makeSessionMemory("A", 0, "evt-r5-0", { effectiveBody: "已获人工批准的旧正文" });
    const changedA = clearedCard(oldA);

    const { t } = renderConversations({
      sessionMemories: async () => memPage(seq === 1 ? oldA : changedA),
      daemonStatus: async () => makeDaemonStatus({ latest_seq: seq }),
      listSessions: async () => ({
        items: [makeSession({ text_purged: seq !== 1 })],
        total: 1,
        next_cursor: null,
      }),
      sessionEvents: async () =>
        evtPage(seq === 1 ? [makeEvent(0), makeEvent(1)] : [makeEvent(1)]),
      listPendingReviews: async () => ({
        items: [changedA.pending!],
        total: 1,
        next_cursor: null,
      }),
      memoryDetail: async () => ({
        outcome: "found",
        detail: makeMemoryDetail({
          memory_id: "A",
          head_version_id: changedA.memory.version_id,
          head_state: "proposed",
          effective_version_id: "eff-A",
          effective_basis: "human_approved",
          version: {
            ...makeMemoryDetail().version,
            version_id: changedA.memory.version_id,
            title: changedA.memory.title,
            body: changedA.body,
            reason: changedA.pending!.head_reason,
            content_hash: changedA.pending!.head_content_hash,
            evidence: changedA.pending!.head_evidence.map((ev) => ({
              ord: ev.ord,
              quote: ev.quote,
              event_id: ev.event_id,
              source_state: ev.source_state,
              hidden_chars: ev.hidden_chars,
            })),
          },
        }),
      }),
      accessPolicy: async () => makeAccessPolicy({ require_terminal: true }),
      presenceStatus: async () =>
        makePresence({ verified, expires_at: verified ? Date.now() + 300_000 : null }),
      endVerification: async () => {
        verified = false;
      },
      verifyPresence: async () => {
        verified = true;
        return makePresence({ verified: true, expires_at: Date.now() + 300_000 });
      },
    });

    fireEvent.click(await findBtn("改后批准"));
    fireEvent.change(await screen.findByLabelText("正文"), { target: { value: "草稿不可丢" } });

    // Purge quote on same version -> locked
    seq += 1;
    await bump();
    await screen.findByText("这段对话的待审记忆刚才在别处发生了变化");
    expect(await findBtn("保存并批准")).toBeDisabled();

    // End verification & re-verify -> reopened with draft intact, MUST STILL BE LOCKED!
    fireEvent.click(await findBtn(/点击手动结束验证/));
    fireEvent.click(await findBtn("验证后查看"));
    await screen.findByDisplayValue("草稿不可丢");
    expect(screen.getByText("这段对话的待审记忆刚才在别处发生了变化")).toBeInTheDocument();
    expect(await findBtn("保存并批准")).toBeDisabled();
    fireEvent.click(await findBtn("保存并批准"));
    expect(t.editAndApprove).not.toHaveBeenCalled();

    // Inspect latest version & confirm rebase -> draft intact, Save unlocks and submits!
    fireEvent.click(await findBtn("核对最新版本"));
    const confirmBtn = await findBtn("基于此最新版本继续提交我的修改");
    expect(document.querySelector(".conflict-fields")?.textContent).toContain("有变化");
    fireEvent.click(confirmBtn);
    await waitFor(() => expect(screen.getByRole("button", { name: "保存并批准" })).toBeEnabled());
    expect(screen.getByLabelText("正文")).toHaveValue("草稿不可丢");

    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "保存并批准" }));
    });
    expect(t.editAndApprove).toHaveBeenCalledTimes(1);
    expect(t.editAndApprove.mock.calls[0]![0].body).toBe("草稿不可丢");
  });

  it("R2-pending-reverify-purged: PendingReviewsPage blocks direct save after re-verification when same-version quote was purged", async () => {
    let seq = 1;
    let verified = true;
    const oldItem = makeSessionMemory("A", 0, "evt-r5-0", {
      effectiveBody: "已获人工批准的旧正文",
    }).pending!;
    const purgedItem = clearedCard(
      makeSessionMemory("A", 0, "evt-r5-0", { effectiveBody: "已获人工批准的旧正文" }),
    ).pending!;

    const t = createFakeTransport({
      daemonStatus: async () => makeDaemonStatus({ latest_seq: seq }),
      listPendingReviews: async () => ({
        items: [seq === 1 ? structuredClone(oldItem) : structuredClone(purgedItem)],
        total: 1,
        next_cursor: null,
      }),
      memoryDetail: async () => ({
        outcome: "found",
        detail: makeMemoryDetail({
          memory_id: "A",
          head_version_id: purgedItem.head_version_id,
          head_state: "proposed",
          effective_version_id: "eff-A",
          effective_basis: "human_approved",
          version: {
            ...makeMemoryDetail().version,
            version_id: purgedItem.head_version_id,
            title: purgedItem.head_title,
            body: purgedItem.head_body,
            reason: purgedItem.head_reason,
            content_hash: purgedItem.head_content_hash,
            evidence: purgedItem.head_evidence.map((ev) => ({
              ord: ev.ord,
              quote: ev.quote,
              event_id: ev.event_id,
              source_state: ev.source_state,
              hidden_chars: ev.hidden_chars,
            })),
          },
        }),
      }),
      accessPolicy: async () => makeAccessPolicy({ require_terminal: true }),
      presenceStatus: async () =>
        makePresence({ verified, expires_at: verified ? Date.now() + 300_000 : null }),
      endVerification: async () => {
        verified = false;
      },
      verifyPresence: async () => {
        verified = true;
        return makePresence({ verified: true, expires_at: Date.now() + 300_000 });
      },
    });

    render(<App transport={t} />);
    fireEvent.click(await findBtn("改后批准"));
    fireEvent.change(await screen.findByLabelText("正文"), { target: { value: "待审页保留草稿" } });

    // Quote purged while unverified -> end verification & re-verify
    seq += 1;
    fireEvent.click(await findBtn(/点击手动结束验证/));
    fireEvent.click(await findBtn("验证后查看"));
    await screen.findByDisplayValue("待审页保留草稿");

    // Must NOT send editAndApprove directly — shared submitEditAndApprove guard blocks it
    // and opens the conflict panel showing the changed evidence!
    fireEvent.click(await findBtn("保存并批准"));
    const confirmBtn = await findBtn("基于此最新版本继续提交我的修改");
    expect(t.editAndApprove).not.toHaveBeenCalled();
    expect(document.querySelector(".conflict-fields")?.textContent).toContain("有变化");

    // Adopt latest -> now Save works cleanly with draft intact!
    fireEvent.click(confirmBtn);
    await waitFor(() =>
      expect(screen.queryByRole("button", { name: "基于此最新版本继续提交我的修改" })).toBeNull(),
    );
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "保存并批准" }));
    });
    expect(t.editAndApprove).toHaveBeenCalledTimes(1);
    expect(t.editAndApprove.mock.calls[0]![0].body).toBe("待审页保留草稿");
  });

  it.each(["conversations", "pending"] as const)(
    "R2-reverify-unchanged-direct-save (%s): unchanged proposal saves directly after re-verification without extra confirmation",
    async (page) => {
      let verified = true;
      const oldA = makeSessionMemory("A", 0, "evt-r5-0", { effectiveBody: "已获人工批准的旧正文" });
      const t = createFakeTransport({
        listSessions: async () => ({ items: [makeSession()], total: 1, next_cursor: null }),
        sessionEvents: async () => evtPage([makeEvent(0)]),
        sessionMemories: async () => memPage(structuredClone(oldA)),
        listPendingReviews: async () => ({
          items: [structuredClone(oldA.pending!)],
          total: 1,
          next_cursor: null,
        }),
        accessPolicy: async () => makeAccessPolicy({ require_terminal: true }),
        presenceStatus: async () =>
          makePresence({ verified, expires_at: verified ? Date.now() + 300_000 : null }),
        endVerification: async () => {
          verified = false;
        },
        verifyPresence: async () => {
          verified = true;
          return makePresence({ verified: true, expires_at: Date.now() + 300_000 });
        },
      });

      render(
        <App
          transport={t}
          initialOptions={page === "conversations" ? { initialPage: "conversations" } : {}}
        />,
      );
      fireEvent.click(await findBtn("改后批准"));
      fireEvent.change(await screen.findByLabelText("正文"), { target: { value: "未变化直接保存" } });

      fireEvent.click(await findBtn(/点击手动结束验证/));
      fireEvent.click(await findBtn("验证后查看"));
      await screen.findByDisplayValue("未变化直接保存");

      const saveBtn = await findBtn("保存并批准");
      expect(saveBtn).toBeEnabled();
      await act(async () => {
        fireEvent.click(saveBtn);
      });
      expect(t.editAndApprove).toHaveBeenCalledTimes(1);
      expect(t.editAndApprove.mock.calls[0]![0].body).toBe("未变化直接保存");
    },
  );
});

// =============================================================================
// Rule 3: Event gone -> scrub all evidence everywhere + conflict scrub (D1, D3, D6)
// =============================================================================

describe("Round 5 Rule 3 — Unified purged evidence scrubbing (D1, D3, D6)", () => {
  it.each(["gap", "auto", "continue"] as const)(
    "D1-%s: event_not_found scrubs card quotes & placement immediately, locks card, and triggers memory re-read",
    async (mode) => {
      const quote = "应清理的唯一原话";
      const ev = makeEvent(0, {
        text: (mode === "continue" ? `${quote}前文` : "已经清理的首段").padEnd(4000, "文"),
        next_text_from: 4000,
        total_chars: 11000,
      });
      const m = makeSessionMemory("A", 0, ev.event_id, { quote });
      m.evidence[0]!.evidence.span = {
        char_start: mode === "continue" ? 0 : 9000,
        char_end: mode === "continue" ? quote.length : 9000 + quote.length,
      };

      const memReReadGate = deferred<void>();
      let memCalls = 0;
      const mem = vi.fn(async () => {
        memCalls += 1;
        if (memCalls === 1) return memPage(m);
        await memReReadGate.promise;
        return memPage(clearedCard(m));
      });
      const api = vi.fn(async ({ text_from }: { text_from?: number | null }) =>
        mode !== "gap" || text_from === 4000
          ? { outcome: "event_not_found" as const }
          : {
              outcome: "found" as const,
              detail: makeEventWindow({
                event: {
                  ...ev,
                  text_from: text_from ?? 0,
                  text: `${quote}片段后缀`,
                  next_text_from: null,
                },
              }),
            },
      );

      renderConversations({
        sessionEvents: async () => evtPage([ev, makeEvent(1)]),
        sessionMemories: mem,
        eventContext: api,
      });

      if (mode !== "auto") {
        fireEvent.click(await findBtn(mode === "gap" ? "补齐跳过的文字" : /继续显示/));
      }
      await waitFor(() => expect(api).toHaveBeenCalledTimes(mode === "gap" ? 2 : 1));
      await waitFor(() => expect(document.body.textContent).not.toContain(ev.text));

      // Even BEFORE the background memory re-read resolves:
      // 1) Message & slices gone
      expect(document.body.textContent).not.toContain("片段后缀");
      expect(document.querySelector('[data-msg-id="evt-r5-0"]')).toBeNull();
      // 2) Card quote is scrubbed immediately (no "它写的是「...」"!)
      expect(document.body.textContent).not.toContain(quote);
      expect(document.querySelector(".conv-card-untied-footer")?.textContent ?? "").not.toContain(
        `它写的是「${quote}」`,
      );
      // 3) Affected pending card is locked immediately
      expect(await findBtn("批准")).toBeDisabled();
      expect(screen.getByText("这段对话的待审记忆刚才在别处发生了变化")).toBeInTheDocument();
      // 4) Background memory re-read was triggered immediately
      await waitFor(() => expect(mem).toHaveBeenCalledTimes(2));

      // Server confirms purged card -> stays scrubbed and locked!
      await act(async () => {
        memReReadGate.resolve();
      });
      expect(document.body.textContent).not.toContain(quote);
      expect(await findBtn("批准")).toBeDisabled();
    },
  );

  it("D1-false-alarm: false-alarm handleEventGone recovers quote and unlocks automatically when memory re-read matches verified base", async () => {
    const quote = "误判后应恢复的原话";
    const ev = makeEvent(0, {
      text: `${quote}前文`.padEnd(4000, "文"),
      next_text_from: 4000,
      total_chars: 11000,
    });
    const m = makeSessionMemory("A", 0, ev.event_id, { quote });
    m.evidence[0]!.evidence.span = { char_start: 0, char_end: quote.length };

    const memReReadGate = deferred<void>();
    let memCalls = 0;
    const mem = vi.fn(async () => {
      memCalls += 1;
      if (memCalls === 1) return memPage(structuredClone(m));
      await memReReadGate.promise;
      // False alarm: server still has exact unchanged memory!
      return memPage(structuredClone(m));
    });

    renderConversations({
      sessionEvents: async () => evtPage([ev, makeEvent(1)]),
      sessionMemories: mem,
      eventContext: vi.fn(async () => ({ outcome: "event_not_found" as const })),
    });

    fireEvent.click(await findBtn(/继续显示/));
    await waitFor(() => expect(mem).toHaveBeenCalledTimes(2));

    // Immediately scrubbed & locked while re-read is in flight
    expect(document.body.textContent).not.toContain(quote);
    expect(await findBtn("批准")).toBeDisabled();

    // Re-read returns exact verified base -> recovers & unlocks!
    await act(async () => {
      memReReadGate.resolve();
    });
    await waitFor(() => expect(screen.getByRole("button", { name: "批准" })).toBeEnabled());
    expect(screen.queryByText("这段对话的待审记忆刚才在别处发生了变化")).toBeNull();
    expect(document.body.textContent).toContain(quote);
  });

  it("D3: conflict panel scrubs purged v2 quote on refresh while keeping panel & draft intact, and confirm + save succeeds", async () => {
    let seq = 1;
    const v1 = makeSessionMemory("A", 0, "evt-r5-0", {
      effectiveBody: "已获人工批准的旧正文",
      versionId: "v1",
    });
    const quote = "只在冲突里显示的引文";
    const v2 = makeSessionMemory("A", 0, "evt-r5-0", {
      effectiveBody: "已获人工批准的旧正文",
      versionId: "v2",
      contentHash: "2".repeat(64),
      body: "待核对第二版",
      quote,
    });
    const purgedV2 = clearedCard(v2);

    const mem = vi.fn(async () => memPage(seq === 1 ? v1 : purgedV2));
    let conflictThrown = false;
    const editAndApprove = vi.fn(async (input) => {
      if (!conflictThrown) {
        conflictThrown = true;
        return {
          outcome: "version_conflict" as const,
          detail: { memory_id: "A", head_version_id: "v2" },
        };
      }
      return {
        outcome: "edited" as const,
        detail: {
          state: {
            memory_id: input.memory_id,
            version_id: "v3",
            head_state: "active" as const,
            effective_version_id: "v3",
            effective_basis: "human_approved" as const,
            is_head: true,
            is_effective: true,
          },
          supersede_applied: false,
        },
      };
    });

    renderConversations({
      sessionMemories: mem,
      daemonStatus: async () => makeDaemonStatus({ latest_seq: seq }),
      listSessions: async () => ({
        items: [makeSession({ text_purged: seq !== 1 })],
        total: 1,
        next_cursor: null,
      }),
      sessionEvents: async () =>
        evtPage(seq === 1 ? [makeEvent(0, { text: quote }), makeEvent(1)] : [makeEvent(1)]),
      editAndApprove,
      listPendingReviews: async () => ({ items: [v2.pending!], total: 1, next_cursor: null }),
      memoryDetail: async () => ({
        outcome: "found",
        detail: makeMemoryDetail({
          memory_id: "A",
          head_version_id: "v2",
          head_state: "proposed",
          effective_version_id: "eff-A",
          effective_basis: "human_approved",
          version: {
            ...makeMemoryDetail().version,
            version_id: "v2",
            body: v2.body,
            title: v2.memory.title,
            reason: v2.pending!.head_reason,
            content_hash: "2".repeat(64),
            evidence: v2.pending!.head_evidence.map((ev) => ({
              ord: ev.ord,
              quote: ev.quote,
              event_id: ev.event_id,
              source_state: ev.source_state,
              hidden_chars: ev.hidden_chars,
            })),
          },
        }),
      }),
    });

    fireEvent.click(await findBtn("改后批准"));
    fireEvent.change(await screen.findByLabelText("正文"), { target: { value: "正常草稿" } });
    fireEvent.click(await findBtn("保存并批准"));
    await screen.findByText(v2.body);
    expect(document.querySelector(".conflict-evidence-list")?.textContent).toContain(quote);

    // Purge refresh runs: quote disappears from message AND conflict panel; panel stays open & draft intact!
    seq += 1;
    await bump();
    await screen.findByText("这段对话的正文内容已被清理。");
    await waitFor(() =>
      expect(document.querySelector(".conflict-evidence-list")?.textContent).not.toContain(quote),
    );
    expect(document.querySelector(".conv-msg-slot")?.textContent).not.toContain(quote);
    expect(screen.getByText(v2.body)).toBeInTheDocument();
    expect(screen.getByLabelText("正文")).toHaveValue("正常草稿");

    // Confirm scrubbed conflict -> converges on first try, then Save succeeds!
    fireEvent.click(await findBtn("基于此最新版本继续提交我的修改"));
    await waitFor(() => expect(screen.getByRole("button", { name: "保存并批准" })).toBeEnabled());
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "保存并批准" }));
    });
    expect(editAndApprove).toHaveBeenCalledTimes(2);
    expect(editAndApprove.mock.calls[1]![0].expected_version).toBe("v2");
    expect(editAndApprove.mock.calls[1]![0].body).toBe("正常草稿");
  });

  it("D6: ordinary review of v2 then purge scrubs quote from conflict panel across refreshes, and confirm + save succeeds", async () => {
    let seq = 1;
    const quote = "只在冲突里残留的引文";
    const v1 = makeSessionMemory("A", 0, "evt-r5-0", {
      effectiveBody: "已获人工批准的旧正文",
      versionId: "v1",
      quote,
    });
    const v2 = makeSessionMemory("A", 0, "evt-r5-0", {
      effectiveBody: "已获人工批准的旧正文",
      versionId: "v2",
      contentHash: "2".repeat(64),
      body: "核对中的第二版",
      quote,
    });
    const purgedV2 = clearedCard(v2);

    const mem = vi.fn(async () => memPage(seq === 1 ? v1 : seq === 2 ? v2 : purgedV2));
    const { t } = renderConversations({
      sessionMemories: mem,
      daemonStatus: async () => makeDaemonStatus({ latest_seq: seq }),
      listSessions: async () => ({
        items: [makeSession({ text_purged: seq >= 3 })],
        total: 1,
        next_cursor: null,
      }),
      sessionEvents: async () =>
        evtPage(seq < 3 ? [makeEvent(0, { text: quote }), makeEvent(1)] : [makeEvent(1)]),
      listPendingReviews: async () => ({
        items: [seq >= 3 ? purgedV2.pending! : v2.pending!],
        total: 1,
        next_cursor: null,
      }),
      memoryDetail: async () => ({
        outcome: "found",
        detail: makeMemoryDetail({
          memory_id: "A",
          head_version_id: "v2",
          head_state: "proposed",
          effective_version_id: "eff-A",
          effective_basis: "human_approved",
          version: {
            ...makeMemoryDetail().version,
            version_id: "v2",
            body: v2.body,
            title: v2.memory.title,
            reason: v2.pending!.head_reason,
            content_hash: "2".repeat(64),
            evidence: (seq >= 3 ? purgedV2.pending!.head_evidence : v2.pending!.head_evidence).map(
              (ev) => ({
                ord: ev.ord,
                quote: ev.quote,
                event_id: ev.event_id,
                source_state: ev.source_state,
                hidden_chars: ev.hidden_chars,
              }),
            ),
          },
        }),
      }),
    });

    fireEvent.click(await findBtn("改后批准"));
    fireEvent.change(await screen.findByLabelText("正文"), { target: { value: "草稿内容" } });

    seq += 1;
    await bump();
    fireEvent.click(await findBtn("核对最新版本"));
    await screen.findByText(v2.body);
    expect(document.querySelector(".conflict-evidence-list")?.textContent).toContain(quote);

    // Purge arrives across two refreshes: quote MUST vanish from everywhere including conflict panel!
    for (let i = 0; i < 2; i++) {
      seq += 1;
      await bump();
      await screen.findByText("这段对话的正文内容已被清理。");
      await waitFor(() => expect(mem).toHaveBeenCalledTimes(seq));
      expect(document.querySelector(".conv-msg-slot")?.textContent).not.toContain(quote);
      expect(document.querySelector(".conv-card-untied-footer")?.textContent ?? "").not.toContain(
        quote,
      );
      expect(document.querySelector(".conflict-evidence-list")?.textContent).not.toContain(quote);
      expect(screen.getByLabelText("正文")).toHaveValue("草稿内容");
    }

    // Confirm scrubbed conflict -> rebase succeeds -> Save succeeds!
    fireEvent.click(await findBtn("基于此最新版本继续提交我的修改"));
    await waitFor(() => expect(screen.getByRole("button", { name: "保存并批准" })).toBeEnabled());
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "保存并批准" }));
    });
    expect(t.editAndApprove).toHaveBeenCalledTimes(1);
    expect(t.editAndApprove.mock.calls[0]![0].expected_version).toBe("v2");
    expect(t.editAndApprove.mock.calls[0]![0].body).toBe("草稿内容");
  });

  it("R3-pending-conflict-scrub: PendingReviewsPage scrubs purged quote from conflict panel on same-version refresh, but leaves untouched if absent from list", async () => {
    let seq = 1;
    const quote = "待审页冲突原话";
    const v1 = makeSessionMemory("A", 0, "evt-r5-0", {
      effectiveBody: "旧正文",
      versionId: "v1",
      quote,
    }).pending!;
    const v2 = makeSessionMemory("A", 0, "evt-r5-0", {
      effectiveBody: "旧正文",
      versionId: "v2",
      contentHash: "2".repeat(64),
      body: "待审页第二版",
      quote,
    }).pending!;
    const purgedV2 = clearedCard(
      makeSessionMemory("A", 0, "evt-r5-0", {
        effectiveBody: "旧正文",
        versionId: "v2",
        contentHash: "2".repeat(64),
        body: "待审页第二版",
        quote,
      }),
    ).pending!;
    const otherItem = makeSessionMemory("B", 2, "evt-r5-2").pending!;

    const t = createFakeTransport({
      daemonStatus: async () => makeDaemonStatus({ latest_seq: seq }),
      listPendingReviews: async (input) => {
        if (input.memory_id === "A") {
          return {
            items: [seq === 1 ? v1 : seq <= 3 ? v2 : purgedV2],
            total: 1,
            next_cursor: null,
          };
        }
        // seq=1: v1; seq=2: v2; seq=3: A not on page 1 (simulate pagination); seq=4: purgedV2 in list!
        if (seq === 1) return { items: [v1], total: 1, next_cursor: null };
        if (seq === 2) return { items: [v2], total: 1, next_cursor: null };
        if (seq === 3) return { items: [otherItem], total: 2, next_cursor: null };
        return { items: [purgedV2], total: 1, next_cursor: null };
      },
      memoryDetail: async () => ({
        outcome: "found",
        detail: makeMemoryDetail({
          memory_id: "A",
          head_version_id: "v2",
          head_state: "proposed",
          effective_version_id: "eff-A",
          effective_basis: "human_approved",
          version: {
            ...makeMemoryDetail().version,
            version_id: "v2",
            body: v2.head_body,
            title: v2.head_title,
            reason: v2.head_reason,
            content_hash: "2".repeat(64),
            evidence: v2.head_evidence.map((ev) => ({
              ord: ev.ord,
              quote: ev.quote,
              event_id: ev.event_id,
              source_state: ev.source_state,
              hidden_chars: ev.hidden_chars,
            })),
          },
        }),
      }),
    });

    render(<App transport={t} />);
    fireEvent.click(await findBtn("改后批准"));
    fireEvent.change(await screen.findByLabelText("正文"), { target: { value: "待审草稿" } });

    seq = 2;
    await bump();
    fireEvent.click(await findBtn("核对最新版本"));
    await screen.findByText("待审页第二版");
    expect(document.querySelector(".conflict-evidence-list")?.textContent).toContain(quote);

    // seq=3: A absent from page 1 -> conflict panel quote stays untouched (may just be on page 2)
    seq = 3;
    await bump();
    await act(async () => {
      await new Promise((r) => setTimeout(r, 20));
    });
    expect(document.querySelector(".conflict-evidence-list")?.textContent).toContain(quote);

    // seq=4: same-version purgedV2 returns in list -> quote scrubbed immediately!
    seq = 4;
    await bump();
    await waitFor(() =>
      expect(document.querySelector(".conflict-evidence-list")?.textContent).not.toContain(quote),
    );
    expect(screen.getByLabelText("正文")).toHaveValue("待审草稿");
  });
});

// =============================================================================
// Rule 4: Deferred refreshes during submitting + forceReplaceWindow retry (D7)
// =============================================================================

describe("Round 5 Rule 4 — Deferred refresh queue during submit (D7)", () => {
  it.each([false, true])(
    "D7 (separate=%s): approving unrelated card after purge replays deferred force-replace refresh and drops deleted message",
    async (separate) => {
      let seq = 1;
      const old = makeSessionMemory("A", 0, "evt-r5-0");
      const deleted = makeEvent(1, { text: "这条与批准无关，已被清理" });
      const events = vi.fn(async () => evtPage(seq === 1 ? [makeEvent(0), deleted] : [makeEvent(0)]));
      const after = deferred<void>();
      const mem = vi.fn(async () => {
        if (seq === 1) return memPage(old);
        if (separate) await after.promise;
        return memPage(makeSessionMemory("A", 0, "evt-r5-0", { pendingOverride: null }));
      });

      renderConversations({
        daemonStatus: vi.fn(async () => makeDaemonStatus({ latest_seq: seq })),
        listSessions: async () => ({
          items: [
            makeSession({
              text_purged: seq !== 1,
              event_count: seq === 1 ? 2 : 1,
              pending_count: seq === 1 ? 1 : 0,
              title: seq === 1 ? "清理前" : null,
            }),
          ],
          total: 1,
          next_cursor: null,
        }),
        sessionEvents: events,
        sessionMemories: mem,
        approve: vi.fn(async (input) => {
          seq = 3;
          return {
            outcome: "approved" as const,
            detail: {
              memory_id: input.memory_id,
              version_id: input.version_id,
              superseded_memory_id: null,
              supersede_declined: false,
            },
          };
        }),
      });

      await screen.findByText(deleted.text);
      const button = await findBtn("批准");
      expect(button).toBeEnabled();
      seq = 2;
      fireEvent.click(button);
      await waitFor(() => expect(mem).toHaveBeenCalledTimes(2));
      if (separate) {
        await act(async () => {
          after.resolve();
        });
      }
      await screen.findByText("这段对话的正文内容已被清理。");
      expect(screen.queryByRole("toolbar")).toBeNull();

      // Deferred refresh runs automatically once submit ends -> deleted message MUST be gone!
      await waitFor(() => expect(screen.queryByText(deleted.text)).toBeNull());
      expect(events).toHaveBeenCalledTimes(2);
    },
  );

  it("R4-refreshToken-during-submit: refreshToken bump while submit is in flight replays once submit finishes", async () => {
    let seq = 1;
    const old = makeSessionMemory("A", 0, "evt-r5-0");
    const approveGate = deferred<void>();
    const newMsg = makeEvent(2, { text: "提交期间新写入的消息" });
    const events = vi.fn(async () =>
      evtPage(seq === 1 ? [makeEvent(0)] : [makeEvent(0), newMsg]),
    );

    renderConversations({
      daemonStatus: vi.fn(async () => makeDaemonStatus({ latest_seq: seq })),
      listSessions: async () => ({
        items: [makeSession({ event_count: seq === 1 ? 1 : 2, pending_count: 1 })],
        total: 1,
        next_cursor: null,
      }),
      sessionEvents: events,
      sessionMemories: async () => memPage(old),
      approve: vi.fn(async () => {
        // User cancels Touch ID after an external refreshToken arrived during submit, so
        // onMutationComplete does NOT fire — ONLY the deferred refresh queue can replay it!
        await approveGate.promise;
        throw { kind: "presence_cancelled", message: "已取消验证" };
      }),
    });

    await screen.findByText("第 0 条用户消息");
    fireEvent.click(await findBtn("批准"));

    // While approve is still in-flight, external seq bump triggers refreshToken!
    seq = 2;
    await bump();
    await act(async () => {
      await new Promise((r) => setTimeout(r, 20));
    });
    // Still submitting -> events refresh has NOT run yet
    expect(events).toHaveBeenCalledTimes(1);

    // Finish approve (cancelled, no onMutationComplete) -> deferred refresh MUST replay!
    await act(async () => {
      approveGate.resolve();
    });
    await screen.findByText(newMsg.text);
    expect(events).toHaveBeenCalledTimes(2);
  });

  it("R4-forceReplaceWindow-transient-failure-retries-on-reconnect: failed forceReplaceWindow retries on reconnect even without another seq bump", async () => {
    let seq = 1;
    let eventsShouldFail = false;
    let memShouldFail = false;
    const probeGate = deferred<void>();
    let gateProbe = false;
    const deleted = makeEvent(1, { text: "临时失败后重连时应清理的消息" });

    const events = vi.fn(async () => {
      if (eventsShouldFail) {
        throw { kind: "daemon_unavailable", message: "临时断开" };
      }
      return evtPage(seq === 1 ? [makeEvent(0), deleted] : [makeEvent(0)]);
    });

    const mem = vi.fn(async () => {
      if (memShouldFail) {
        memShouldFail = false;
        throw { kind: "daemon_unavailable", message: "临时断开" };
      }
      return memPage();
    });

    renderConversations({
      connectionStatus: async () => {
        if (gateProbe) {
          await probeGate.promise;
        }
        return makeConnection({ state: "connected" });
      },
      daemonStatus: vi.fn(async () => makeDaemonStatus({ latest_seq: seq })),
      listSessions: async () => ({
        items: [
          makeSession({
            text_purged: seq >= 2,
            event_count: seq === 1 ? 2 : 1,
            pending_count: 0,
          }),
        ],
        total: 1,
        next_cursor: null,
      }),
      sessionEvents: events,
      sessionMemories: mem,
    });

    await screen.findByText(deleted.text);

    // seq=2: text_purged flips false -> true; forceReplaceWindow fails transiently while
    // connectionStatus stays "connected" (so reconnectToken fires WITHOUT a refreshToken bump!).
    eventsShouldFail = true;
    memShouldFail = true;
    gateProbe = true;
    seq = 2;
    await bump();
    await screen.findByText("这段对话的正文内容已被清理。");
    await act(async () => {
      await new Promise((r) => setTimeout(r, 40));
    });
    // Still present because forceReplaceWindow failed transiently (no self-timed retry!)
    expect(screen.getByText(deleted.text)).toBeInTheDocument();

    // Daemon recovers -> probe resolves connected -> reconnectToken increments (seq stays 2!)
    eventsShouldFail = false;
    gateProbe = false;
    await act(async () => {
      probeGate.resolve();
    });
    await waitFor(() => expect(screen.queryByText(deleted.text)).toBeNull());
  });

  it("R4-persistent-failure-does-not-loop: a refresh that keeps failing is retried once per reconnect signal, not endlessly", async () => {
    let seq = 1;
    const events = vi.fn(async () => {
      if (seq > 1) throw { kind: "daemon_unavailable", message: "一直失败" };
      return evtPage([makeEvent(0), makeEvent(1)]);
    });
    renderConversations({
      connectionStatus: async () => makeConnection({ state: "connected" }),
      daemonStatus: async () => makeDaemonStatus({ latest_seq: seq }),
      listSessions: async () => ({
        items: [makeSession({ text_purged: seq >= 2, pending_count: 0 })],
        total: 1,
        next_cursor: null,
      }),
      sessionEvents: events,
      sessionMemories: async () => memPage(),
    });
    await screen.findByText("第 1 条助手回复");
    seq = 2;
    await bump();
    await screen.findByText("这段对话的正文内容已被清理。");
    await act(async () => {
      await new Promise((r) => setTimeout(r, 300));
    });
    expect(events.mock.calls.length).toBeLessThanOrEqual(5);
  });
});

// =============================================================================
// Recovery after a failed refresh, and drafts whose proposal left the queue
// =============================================================================

describe("Failed background refreshes are replayed until one succeeds", () => {
  const purgedNotice = "这段对话的正文内容已被清理。";

  it.each(["daemon_unavailable", "daemon_error"] as const)(
    "E5 %s: a purged window that failed to refresh twice is replaced on the next focus",
    async (kind) => {
      let seq = 1;
      let failing = false;
      const deleted = makeEvent(1, { text: "恢复后不应继续显示的原文" });
      const events = vi.fn(async () => {
        if (failing) throw { kind, message: "读取原文暂时失败" };
        return evtPage(seq === 1 ? [makeEvent(0), deleted] : [makeEvent(0)]);
      });
      renderConversations({
        sessionEvents: events,
        sessionMemories: async () => memPage(),
        connectionStatus: async () => makeConnection({ state: "connected" }),
        daemonStatus: async () => makeDaemonStatus({ latest_seq: seq }),
        listSessions: async () => ({
          items: [makeSession({ text_purged: seq > 1, pending_count: 0 })],
          total: 1,
          next_cursor: null,
        }),
      });
      await screen.findByText(deleted.text);
      seq += 1;
      failing = true;
      await bump();
      await screen.findByText(purgedNotice);
      await bump();
      expect(screen.getByText(deleted.text)).toBeInTheDocument();
      failing = false;
      await bump();
      await waitFor(() => expect(screen.queryByText(deleted.text)).toBeNull());
      const settled = events.mock.calls.length;
      await bump();
      expect(events).toHaveBeenCalledTimes(settled);
    },
  );

  it.each([1, 2])(
    "E1: memories that failed %s time(s) during a purge are re-read, dropping the quote and locking the card",
    async (failures) => {
      let seq = 1;
      let left = failures;
      const quote = "被清理的第三条原话";
      const card = makeSessionMemory("A", 2, "evt-r5-2", { quote, effectiveBody: "已批准的旧版" });
      const deleted = makeEvent(2, { text: quote });
      const safe = [makeEvent(0), makeEvent(1), makeEvent(3)];
      const mem = vi.fn(async () => {
        if (seq === 1) return memPage(card);
        if (left > 0) {
          left -= 1;
          throw { kind: "daemon_unavailable", message: "临时错误" };
        }
        return memPage(clearedCard(card));
      });
      renderConversations({
        sessionMemories: mem,
        connectionStatus: async () => makeConnection({ state: "connected" }),
        sessionEvents: async () =>
          evtPage(seq === 1 ? [safe[0]!, safe[1]!, deleted, safe[2]!] : safe),
        daemonStatus: async () => makeDaemonStatus({ latest_seq: seq }),
        listSessions: async () => ({
          items: [makeSession({ text_purged: seq > 1 })],
          total: 1,
          next_cursor: null,
        }),
      });
      await screen.findByText(quote);
      seq += 1;
      await bump();
      await screen.findByText(purgedNotice);
      await bump();
      await waitFor(() => expect(document.body.textContent).not.toContain(quote));
      expect(await findBtn("批准")).toBeDisabled();
    },
  );

  it("list: a background list refresh that failed twice still learns about the purge on the next focus", async () => {
    let seq = 1;
    let failing = false;
    renderConversations({
      connectionStatus: async () => makeConnection({ state: "connected" }),
      daemonStatus: async () => makeDaemonStatus({ latest_seq: seq }),
      listSessions: async () => {
        if (failing) throw { kind: "daemon_unavailable", message: "临时错误" };
        return {
          items: [makeSession({ text_purged: seq > 1 })],
          total: 1,
          next_cursor: null,
        };
      },
    });
    await findBtn("批准");
    seq += 1;
    failing = true;
    await bump();
    await bump();
    expect(screen.queryByText(purgedNotice)).toBeNull();
    failing = false;
    await bump();
    await screen.findByText(purgedNotice);
  });
});

describe("Pending page keeps a draft whose proposal was handled while masked (E2)", () => {
  const draftText = "我新写的草稿，不应消失";

  async function editThenVerifyAgain(
    overrides: Parameters<typeof createFakeTransport>[0],
    reason?: string,
  ) {
    let verified = true;
    const t = createFakeTransport({
      accessPolicy: async () => makeAccessPolicy({ require_terminal: true }),
      presenceStatus: async () =>
        makePresence({ verified, expires_at: verified ? Date.now() + 300_000 : null }),
      endVerification: async () => {
        verified = false;
      },
      verifyPresence: async () => {
        verified = true;
        return makePresence({ verified: true, expires_at: Date.now() + 300_000 });
      },
      ...overrides,
    });
    render(<App transport={t} initialOptions={{}} />);
    fireEvent.click(await findBtn("改后批准"));
    fireEvent.change(await screen.findByLabelText("正文"), { target: { value: draftText } });
    if (reason) {
      fireEvent.change(screen.getByLabelText(/^修改理由/), { target: { value: reason } });
    }
    fireEvent.click(await findBtn(/点击手动结束验证/));
    return { t, verify: await findBtn("验证后查看") };
  }

  it("keeps the text through refreshes, asks before discarding, and restores the editor if the proposal returns", async () => {
    let removed = false;
    let seq = 1;
    const a = makeSessionMemory("A", 0, "evt-r5-0").pending!;
    const b = makeSessionMemory("B", 2, "evt-r5-2").pending!;
    const { verify } = await editThenVerifyAgain({
      daemonStatus: async () => makeDaemonStatus({ latest_seq: seq }),
      listPendingReviews: async (input) => {
        const items = (removed ? [b] : [a, b]).filter(
          (x) => !input.memory_id || x.memory_id === input.memory_id,
        );
        return { items, total: items.length, next_cursor: null };
      },
    });
    removed = true;
    fireEvent.click(verify);
    expect(await screen.findByLabelText("保留的草稿正文")).toHaveValue(draftText);
    screen.getByText("这条提议已在别处处理完");

    seq += 1;
    await bump();
    expect(screen.getByLabelText("保留的草稿正文")).toHaveValue(draftText);

    // Choosing another proposal must ask first.
    fireEvent.click(screen.getByRole("button", { name: /记忆标题 B/ }));
    fireEvent.click(await findBtn("继续编辑"));
    expect(screen.getByLabelText("保留的草稿正文")).toHaveValue(draftText);

    removed = false;
    seq += 1;
    await bump();
    await waitFor(() => expect(screen.getByLabelText("正文")).toHaveValue(draftText));

    removed = true;
    fireEvent.click(await findBtn(/点击手动结束验证/));
    fireEvent.click(await findBtn("验证后查看"));
    await screen.findByLabelText("保留的草稿正文");
    fireEvent.click(await findBtn("放弃草稿"));
    fireEvent.click(await findBtn("放弃修改"));
    await findBtn("改后批准");
    expect(screen.queryByDisplayValue(draftText)).toBeNull();
  });

  it.each(["ArrowDown", "ArrowUp"])(
    "%s asks before discarding a preserved draft, and the panel shows the edited reason",
    async (key) => {
      let removed = false;
      const a = makeSessionMemory("A", 0, "evt-r5-0").pending!;
      const b = makeSessionMemory("B", 2, "evt-r5-2").pending!;
      const { verify } = await editThenVerifyAgain(
        {
          listPendingReviews: async (input) => {
            const items = (removed ? [b] : [a, b]).filter(
              (x) => !input.memory_id || x.memory_id === input.memory_id,
            );
            return { items, total: items.length, next_cursor: null };
          },
        },
        "手工写的修改理由",
      );
      removed = true;
      fireEvent.click(verify);
      await screen.findByLabelText("保留的草稿正文");
      screen.getByText("修改理由：手工写的修改理由");
      fireEvent.keyDown(document.body, { key });
      fireEvent.click(await findBtn("继续编辑"));
      expect(screen.getByLabelText("保留的草稿正文")).toHaveValue(draftText);
      fireEvent.keyDown(document.body, { key });
      fireEvent.click(await findBtn("放弃修改"));
      await findBtn("改后批准");
    },
  );

  it("a late lookup of a discarded draft never marks the next draft as handled", async () => {
    let removed = false;
    let seq = 1;
    let slow: Promise<void> | null = null;
    const a = makeSessionMemory("A", 0, "evt-r5-0").pending!;
    const b = makeSessionMemory("B", 2, "evt-r5-2").pending!;
    const gate = deferred<void>();
    const single = vi.fn();
    const { verify } = await editThenVerifyAgain({
      daemonStatus: async () => makeDaemonStatus({ latest_seq: seq }),
      listPendingReviews: async (input) => {
        if (input.memory_id === "A") {
          single();
          if (slow) await slow;
        }
        const items = (removed ? [b] : [a, b]).filter(
          (x) => !input.memory_id || x.memory_id === input.memory_id,
        );
        return { items, total: items.length, next_cursor: null };
      },
    });
    removed = true;
    fireEvent.click(verify);
    await screen.findByLabelText("保留的草稿正文");
    slow = gate.promise;
    const before = single.mock.calls.length;
    seq += 1;
    await bump();
    await waitFor(() => expect(single.mock.calls.length).toBeGreaterThan(before));
    fireEvent.click(await findBtn("放弃草稿"));
    fireEvent.click(await findBtn("放弃修改"));
    fireEvent.click(await findBtn("改后批准"));
    fireEvent.change(await screen.findByLabelText("正文"), { target: { value: "B 的新草稿" } });
    await act(async () => gate.resolve());
    expect(screen.getByLabelText("正文")).toHaveValue("B 的新草稿");
    expect(screen.queryByText("这条提议已在别处处理完")).toBeNull();
  });

  it("never claims the proposal was handled when the list simply failed to load", async () => {
    let failing = false;
    const a = makeSessionMemory("A", 0, "evt-r5-0").pending!;
    const { verify } = await editThenVerifyAgain({
      listPendingReviews: async () => {
        if (failing) throw { kind: "daemon_error", message: "暂时失败" };
        return { items: [a], total: 1, next_cursor: null };
      },
    });
    failing = true;
    fireEvent.click(verify);
    const retry = await findBtn(/重试|重新加载|重新读取/);
    expect(screen.queryByText("这条提议已在别处处理完")).toBeNull();
    failing = false;
    fireEvent.click(retry);
    await waitFor(() => expect(screen.getByLabelText("正文")).toHaveValue(draftText));
  });
});
