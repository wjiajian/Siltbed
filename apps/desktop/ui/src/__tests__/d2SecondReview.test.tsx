import { act, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { App } from "../App";
import type {
  PendingReviewItemView,
  SearchResultView,
  SessionEventItemView,
  SessionListItemView,
  SessionMemoryItemView,
} from "../bindings";
import { MarkdownView } from "../components/MarkdownView";
import {
  buildTranscriptDisplayItems,
  resolveSessionMemoryAnchors,
} from "../utils/conversationLayout";
import { computeLineDiff, reconstructFromDiff } from "../utils/diff";
import { parseSafeMarkdown } from "../utils/markdown";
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

function makeSession(overrides: Partial<SessionListItemView> = {}): SessionListItemView {
  return {
    session_id: "ses-r2-1",
    provider: "claude_code",
    native_session_id: "nat-r2-1",
    title: "复审测试会话",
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
    event_id: `evt-r2-${ordinal}`,
    ordinal,
    role: isHuman ? "user" : "assistant",
    author_kind: isHuman ? "human" : "agent",
    occurred_at: FIXTURE_NOW - (100 - ordinal) * 1000,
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
    submitted_native_session_id: "nat-r2-1",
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

function renderConversations(
  overrides: Parameters<typeof createFakeTransport>[0] = {},
) {
  const s = makeSession();
  const m = makeSessionMemory("A", 0, "evt-r2-0");
  const t = createFakeTransport({
    listSessions: async () => ({ items: [s], total: 1, next_cursor: null }),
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
      detail: { items: [m], total: 1, pending_total: 1, next_cursor: null },
    }),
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
// A. Blocking regressions (A1–A5)
// =============================================================================

describe("D2 second review — Blocking fixes (A1–A5)", () => {
  // ---------------------------------------------------------------------------
  // A1: Unseen body cannot be approved, edited, or dismissed blindly
  // ---------------------------------------------------------------------------
  it("A1: disables approve, edit, dismiss and keyboard shortcuts when card is not loaded/visible; enables only jump", async () => {
    const longBody = "A\n".repeat(300);
    const m = makeSessionMemory("A", 0, "evt-r2-0", {
      contentHash: "a".repeat(64),
      body: longBody,
    });
    const { t } = renderConversations({
      sessionEvents: async (input) => {
        if (input.position.kind === "around" && input.position.event_id === "evt-r2-0") {
          return {
            outcome: "found",
            detail: {
              items: [makeEvent(0)],
              total: 10,
              human_total: 5,
              has_before: false,
              has_after: true,
              hidden_chars: false,
            },
          };
        }
        return {
          outcome: "found",
          detail: {
            items: [makeEvent(9)],
            total: 10,
            human_total: 5,
            has_before: true,
            has_after: false,
            hidden_chars: false,
          },
        };
      },
      sessionMemories: async () => ({
        outcome: "found",
        detail: { items: [m], total: 1, pending_total: 1, next_cursor: null },
      }),
    });

    const dock = await screen.findByRole("toolbar");
    expect(screen.queryByTestId("conv-card-A")).toBeNull();
    expect(within(dock).getByRole("button", { name: "看这条记忆" })).toBeEnabled();
    expect(within(dock).getByRole("button", { name: "批准" })).toBeDisabled();
    expect(within(dock).getByRole("button", { name: "改后批准" })).toBeDisabled();
    expect(within(dock).getByRole("button", { name: "驳回" })).toBeDisabled();

    // Keyboard shortcuts must also be blocked when card is unseen!
    fireEvent.keyDown(window, { key: "Enter" });
    fireEvent.keyDown(window, { key: "Backspace" });
    expect(t.approve).not.toHaveBeenCalled();
    expect(t.dismiss).not.toHaveBeenCalled();

    // Clicking "看这条记忆" loads and brings card into view -> Dismiss & Edit unlock,
    // while Approve stays disabled because the 300-line body is still collapsed!
    fireEvent.click(within(dock).getByRole("button", { name: "看这条记忆" }));
    await screen.findByTestId("conv-card-A");
    await waitFor(() => {
      expect(within(dock).getByRole("button", { name: "驳回" })).toBeEnabled();
      expect(within(dock).getByRole("button", { name: "改后批准" })).toBeEnabled();
    });
    expect(within(dock).getByRole("button", { name: "批准" })).toBeDisabled();
  });

  it("A1: disables Save in ConversationsPage while inline editor is outside visible viewport", async () => {
    let editorInView = false;
    const origGetRect = HTMLElement.prototype.getBoundingClientRect;
    vi.spyOn(HTMLElement.prototype, "getBoundingClientRect").mockImplementation(function (
      this: HTMLElement,
    ) {
      if (this.classList.contains("conv-scroll")) {
        return {
          top: 0,
          bottom: 500,
          left: 0,
          right: 1000,
          width: 1000,
          height: 500,
          x: 0,
          y: 0,
          toJSON: () => ({}),
        };
      }
      if (this.classList.contains("conv-dock")) {
        return {
          top: 430,
          bottom: 500,
          left: 0,
          right: 1000,
          width: 1000,
          height: 70,
          x: 0,
          y: 430,
          toJSON: () => ({}),
        };
      }
      if (this.classList.contains("conv-card-editor")) {
        const y = editorInView ? 80 : 1400;
        return {
          top: y,
          bottom: y + 200,
          left: 500,
          right: 900,
          width: 400,
          height: 200,
          x: 500,
          y,
          toJSON: () => ({}),
        };
      }
      if (this.classList.contains("conv-card-slot") || this.classList.contains("body-end-sentinel")) {
        return {
          top: 80,
          bottom: 220,
          left: 500,
          right: 900,
          width: 400,
          height: 140,
          x: 500,
          y: 80,
          toJSON: () => ({}),
        };
      }
      return origGetRect.call(this);
    });

    const { container } = renderConversations();
    await screen.findByTestId("conv-card-A");
    fireEvent.click(await findBtn("改后批准"));
    await screen.findByLabelText("正文");

    // Editor mounted off-screen -> Save must be disabled!
    expect(screen.getByRole("button", { name: "保存并批准" })).toBeDisabled();

    // Bring editor into visible scroll area -> Save unlocks!
    editorInView = true;
    fireEvent.scroll(container.querySelector(".conv-scroll")!);
    await waitFor(() =>
      expect(screen.getByRole("button", { name: "保存并批准" })).toBeEnabled(),
    );
  });

  it("A1: blocks saving unchanged body when body end was never seen on BOTH ConversationsPage and PendingReviewsPage, allows saving modified body", async () => {
    // Part 1: ConversationsPage collapsed long body (card visible, body end unseen)
    const longBody = Array.from({ length: 25 }, (_, i) => `第 ${i + 1} 行较长正文内容`).join("\n");
    const m = makeSessionMemory("A", 0, "evt-r2-0", { body: longBody });
    const conv = renderConversations({
      sessionMemories: async () => ({
        outcome: "found",
        detail: { items: [m], total: 1, pending_total: 1, next_cursor: null },
      }),
    });
    await screen.findByTestId("conv-card-A");
    await waitFor(() => expect(screen.getByRole("button", { name: "改后批准" })).toBeEnabled());
    expect(screen.getByRole("button", { name: "批准" })).toBeDisabled();

    fireEvent.click(screen.getByRole("button", { name: "改后批准" }));
    const convBox = await screen.findByLabelText("正文");
    expect(convBox).toHaveValue(longBody);

    // Save with unchanged body -> blocked by shared usePendingReviewSubmit!
    fireEvent.click(screen.getByRole("button", { name: "保存并批准" }));
    expect(conv.t.editAndApprove).not.toHaveBeenCalled();

    // Modify body -> allowed without requiring prior body-end seen!
    fireEvent.change(convBox, { target: { value: "用户改写后的新正文" } });
    fireEvent.click(screen.getByRole("button", { name: "保存并批准" }));
    await waitFor(() => expect(conv.t.editAndApprove).toHaveBeenCalledTimes(1));
    conv.unmount();

    // Part 2: PendingReviewsPage long body below fold (body end unseen)
    const origGetRect = HTMLElement.prototype.getBoundingClientRect;
    vi.spyOn(HTMLElement.prototype, "getBoundingClientRect").mockImplementation(function (
      this: HTMLElement,
    ) {
      if (this.classList.contains("detail-scroll")) {
        return {
          top: 0,
          bottom: 400,
          left: 0,
          right: 600,
          width: 600,
          height: 400,
          x: 0,
          y: 0,
          toJSON: () => ({}),
        };
      }
      if (this.classList.contains("body-end-sentinel")) {
        return {
          top: 1500,
          bottom: 1501,
          left: 0,
          right: 600,
          width: 600,
          height: 1,
          x: 0,
          y: 1500,
          toJSON: () => ({}),
        };
      }
      return origGetRect.call(this);
    });

    const longPending = makePendingItem({
      memory_id: "mem-pr-long",
      head_title: "待审长正文",
      head_body: longBody,
    });
    const tPr = createFakeTransport({
      listPendingReviews: async () => ({ items: [longPending], total: 1, next_cursor: null }),
    });
    render(<App transport={tPr} />);
    await screen.findByRole("heading", { level: 2, name: "待审长正文" });

    fireEvent.click(screen.getByRole("button", { name: "改后批准" }));
    const prBox = await screen.findByLabelText("正文");
    fireEvent.click(screen.getByRole("button", { name: "保存并批准" }));
    expect(tPr.editAndApprove).not.toHaveBeenCalled();

    // Modifying body unlocks saving!
    fireEvent.change(prBox, { target: { value: "待审页改写后的正文" } });
    fireEvent.click(screen.getByRole("button", { name: "保存并批准" }));
    await waitFor(() => expect(tPr.editAndApprove).toHaveBeenCalledTimes(1));
  });

  // ---------------------------------------------------------------------------
  // A2: Card & dock strictly display session's shown_version; version mismatch
  //     only offers "去待审页处理"; conflict rebase reloads full session card.
  // ---------------------------------------------------------------------------
  it("A2: renders session shown_version (v1) with mismatch notice and redirects dock to PendingReviewsPage on M2", async () => {
    const m = makeSessionMemory("M2", 0, "evt-r2-0", {
      title: "甲提交的标题",
      body: "甲的原文",
      pendingOverride: null,
    });
    m.is_head = false;
    m.is_effective = true;
    m.head_state = "proposed";
    m.memory.head_state = "proposed";
    m.memory.effective_basis = "human_approved";
    m.pending = makePendingItem({
      memory_id: "M2",
      head_version_id: "v2",
      head_title: "丙的标题",
      head_body: "丙的新正文",
      head_evidence: [],
      needs_approval: true,
      effective_version_id: m.memory.version_id,
      effective_basis: "human_approved",
      effective_detail: {
        version_id: m.memory.version_id,
        body: m.body,
        title: m.memory.title,
        evidence: [m.evidence[0]!.evidence],
        category: "preference",
        stance: "affirmed",
        reason: "",
        content_hash: "a".repeat(64),
        recorded_at: FIXTURE_NOW - 20_000,
        valid_from: null,
        valid_to: null,
        expires_at: null,
        hidden_chars: false,
      },
      pending_archive_proposal: null,
    });

    const { t } = renderConversations({
      sessionMemories: async () => ({
        outcome: "found",
        detail: { items: [m], total: 1, pending_total: 1, next_cursor: null },
      }),
    });

    const card = await screen.findByTestId("conv-card-M2");
    expect(card).toHaveTextContent("甲的原文");
    expect(card).not.toHaveTextContent("丙的新正文");
    expect(card).toHaveTextContent("还有一版更新的提议在等你决定");

    const dock = screen.getByRole("toolbar");
    expect(within(dock).getByRole("button", { name: "去待审页处理" })).toBeInTheDocument();
    expect(within(dock).queryByRole("button", { name: "批准" })).toBeNull();
    expect(within(dock).queryByRole("button", { name: "改后批准" })).toBeNull();
    expect(within(dock).queryByRole("button", { name: "驳回" })).toBeNull();

    // Keyboard shortcuts cannot act on version-mismatched item either!
    fireEvent.keyDown(window, { key: "Enter" });
    fireEvent.keyDown(window, { key: "Backspace" });
    expect(t.approve).not.toHaveBeenCalled();
    expect(t.dismiss).not.toHaveBeenCalled();
  });

  it("A2: conflict rebase reloads full session card via sessionMemories instead of only patching pending", async () => {
    const v1 = makeSessionMemory("A", 0, "evt-r2-0", {
      versionId: "v1",
      title: "旧标题",
      body: "旧正文",
    });
    const v2 = makeSessionMemory("A", 0, "evt-r2-0", {
      versionId: "v2",
      contentHash: "b".repeat(64),
      title: "新标题",
      body: "后端重读的新正文",
      sourceState: "unmatched",
    });
    let step = 1;
    const sessionMemoriesMock = vi.fn(async () => ({
      outcome: "found" as const,
      detail: { items: [step === 1 ? v1 : v2], total: 1, pending_total: 1, next_cursor: null },
    }));

    renderConversations({
      sessionMemories: sessionMemoriesMock,
      editAndApprove: async () => {
        step = 2;
        return { outcome: "version_conflict", detail: { memory_id: "A", head_version_id: "v2" } };
      },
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
            category: v2.pending!.head_category,
            stance: v2.pending!.head_stance,
            content_hash: "b".repeat(64),
            title: "新标题",
            body: "后端重读的新正文",
            reason: v2.pending!.head_reason,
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

    await screen.findByTestId("conv-card-A");
    fireEvent.click(await findBtn("改后批准"));
    fireEvent.change(await screen.findByLabelText("正文"), { target: { value: "我的修改" } });
    const callsBeforeRebase = sessionMemoriesMock.mock.calls.length;

    fireEvent.click(await findBtn("保存并批准"));
    const adoptBtn = await findBtn("基于此最新版本继续提交我的修改");
    fireEvent.click(adoptBtn);

    await waitFor(() =>
      expect(sessionMemoriesMock.mock.calls.length).toBeGreaterThan(callsBeforeRebase),
    );
    // The full session card reloaded: its evidence became unmatched (untied)!
    await waitFor(() =>
      expect(screen.getByTestId("conv-card-A")).toHaveAttribute("data-tied", "false"),
    );
  });

  // ---------------------------------------------------------------------------
  // A3: Strict is_effective status & per-(memoryId, versionId) edit-approve label
  // ---------------------------------------------------------------------------
  it("A3: labels non-effective old version with another effective version honestly and links to effective version", async () => {
    const m = makeSessionMemory("A", 0, "evt-r2-0", {
      body: "旧提议与用户原话不同",
      effectiveBody: "另一段会话里生效的新正文",
      pendingOverride: null,
    });
    m.is_head = false;
    m.is_effective = false;
    m.head_state = "active";
    m.memory.head_state = "active";
    m.memory.effective_basis = "human_verbatim";
    m.evidence = [];

    const { t } = renderConversations({
      sessionMemories: async () => ({
        outcome: "found",
        detail: { items: [m], total: 1, pending_total: 0, next_cursor: null },
      }),
    });

    await screen.findByText("旧提议与用户原话不同");
    expect(screen.queryByText("已生效，正文就是你的原话")).toBeNull();
    expect(screen.getByText("旧版本，现在生效的是另一版")).toBeInTheDocument();

    // Link opens MemoriesPage targeting the effective version!
    fireEvent.click(screen.getByRole("button", { name: "查看生效版本" }));
    await waitFor(() =>
      expect(t.memoryDetail).toHaveBeenCalledWith(
        expect.objectContaining({ memory_id: "A", version_id: "eff-A" }),
      ),
    );
  });

  it("A3: marks edit-and-approved original proposal as '原提议，已修改后批准' instead of '已批准，从下次对话起生效'", async () => {
    const m = makeSessionMemory("A", 0, "evt-r2-0", { versionId: "ver-A-orig" });
    const originalAfterEdit: SessionMemoryItemView = {
      ...m,
      memory: {
        ...m.memory,
        head_state: "active",
        effective_basis: "human_approved",
      },
      is_head: false,
      is_effective: false,
      head_state: "active",
      effective_body: { version_id: "ver-A-edited", body: "修改后的正文", hidden_chars: false },
      pending: null,
    };
    let done = false;
    const base = createFakeTransport();
    renderConversations({
      sessionMemories: async () => ({
        outcome: "found",
        detail: {
          items: [done ? originalAfterEdit : m],
          total: 1,
          pending_total: done ? 0 : 1,
          next_cursor: null,
        },
      }),
      editAndApprove: async (i) => {
        done = true;
        return base.editAndApprove(i);
      },
    });

    await screen.findByTestId("conv-card-A");
    fireEvent.click(await findBtn("改后批准"));
    fireEvent.change(await screen.findByLabelText("正文"), { target: { value: "修改后的正文" } });
    fireEvent.click(await findBtn("保存并批准"));

    await screen.findByText("原提议，已修改后批准");
    expect(screen.queryByText("已批准，从下次对话起生效")).toBeNull();
    expect(screen.getByRole("button", { name: "查看生效版本" })).toBeInTheDocument();
  });

  // ---------------------------------------------------------------------------
  // A4: Draft never silently lost across mask/re-verify, reorder, unknown outcome,
  //     switching, or background change while editing
  // ---------------------------------------------------------------------------
  it("A4: restores owning session, active item, and edit draft automatically after mask and re-verify", async () => {
    const s1 = makeSession({ session_id: "ses-1", title: "第一会话" });
    const s2 = makeSession({ session_id: "ses-2", title: "第二会话" });
    const a = makeSessionMemory("A", 0, "evt-r2-0");
    const b = makeSessionMemory("B", 0, "evt-r2-0");
    let verified = true;
    const status = () =>
      makePresence({
        verified,
        expires_at: verified ? Date.now() + 300_000 : null,
        remaining_ms: verified ? 300_000 : 0,
      });

    renderConversations({
      accessPolicy: async () => makeAccessPolicy({ require_terminal: true }),
      presenceStatus: async () => status(),
      verifyPresence: async () => {
        verified = true;
        return status();
      },
      endVerification: async () => {
        verified = false;
      },
      listSessions: async (input) => {
        if (input.session_ids?.includes("ses-2")) {
          return { items: [s2], total: 1, next_cursor: null };
        }
        return { items: [s1, s2], total: 2, next_cursor: null };
      },
      sessionMemories: async (input) => ({
        outcome: "found",
        detail:
          input.session_id === "ses-2"
            ? { items: [a, b], total: 2, pending_total: 2, next_cursor: null }
            : { items: [], total: 0, pending_total: 0, next_cursor: null },
      }),
    });

    // Open 2nd session, switch to 2nd pending item B, edit its body!
    fireEvent.click(await findBtn(/第二会话/));
    await screen.findByText("记忆正文 A");
    fireEvent.click(await findBtn("下一条待审"));
    fireEvent.click(await findBtn("改后批准"));
    const box = await screen.findByLabelText("正文");
    expect(box).toHaveValue("记忆正文 B");
    fireEvent.change(box, { target: { value: "跨遮罩保留的草稿" } });

    // End verification (mask) -> re-verify -> MUST automatically restore ses-2, B, and editor!
    fireEvent.click(await findBtn(/点击手动结束验证/));
    fireEvent.click(await findBtn("验证后查看"));

    await waitFor(() =>
      expect(screen.getByLabelText("正文")).toHaveValue("跨遮罩保留的草稿"),
    );
    expect(screen.getByRole("toolbar")).toHaveTextContent("记忆标题 B");
  });

  it("A4: keeps currently edited item active when background refresh inserts an earlier pending item", async () => {
    let seq = 12;
    const a = makeSessionMemory("A", 0, "evt-r2-0");
    const b = makeSessionMemory("B", 0, "evt-r2-0");
    renderConversations({
      daemonStatus: async () => makeDaemonStatus({ latest_seq: seq }),
      sessionMemories: async () => ({
        outcome: "found",
        detail: {
          items: seq === 12 ? [b] : [a, b],
          total: seq === 12 ? 1 : 2,
          pending_total: seq === 12 ? 1 : 2,
          next_cursor: null,
        },
      }),
    });

    fireEvent.click(await findBtn("改后批准"));
    fireEvent.change(await screen.findByLabelText("正文"), { target: { value: "草稿B" } });

    seq++;
    fireEvent(window, new Event("focus"));
    await screen.findByText("记忆正文 A");

    // B stays active and editor stays mounted with "草稿B"!
    expect(screen.getByLabelText("正文")).toHaveValue("草稿B");
    expect(screen.getByRole("toolbar")).toHaveTextContent("记忆标题 B");
  });

  it("A4: preserves draft after outcome_unknown when item leaves pending, never claims '已在别处处理', offers copy/check/confirm-discard, and guards new edit", async () => {
    const a = makeSessionMemory("A", 0, "evt-r2-0");
    const b = makeSessionMemory("B", 0, "evt-r2-0");
    let done = false;

    const writeTextMock = vi.fn(async () => {});
    Object.defineProperty(navigator, "clipboard", {
      value: { writeText: writeTextMock },
      configurable: true,
    });

    renderConversations({
      sessionMemories: async () => ({
        outcome: "found",
        detail: {
          items: done ? [b] : [a, b],
          total: done ? 1 : 2,
          pending_total: done ? 1 : 2,
          next_cursor: null,
        },
      }),
      editAndApprove: async () => {
        done = true;
        throw { kind: "outcome_unknown", message: "结果未知" };
      },
    });

    fireEvent.click(await findBtn("改后批准"));
    fireEvent.change(await screen.findByLabelText("正文"), {
      target: { value: "保留我的草稿" },
    });
    fireEvent.click(await findBtn("保存并批准"));

    // Preserved-draft panel MUST keep the text, say "这条已不在待审里", and NOT say "已在别处处理"!
    await screen.findByText(/这条已不在待审里/);
    expect(screen.getByDisplayValue("保留我的草稿")).toBeInTheDocument();
    expect(document.body.textContent).not.toContain("已在别处处理");

    // Copy works
    fireEvent.click(screen.getByRole("button", { name: "复制草稿" }));
    expect(writeTextMock).toHaveBeenCalledWith("保留我的草稿");

    // Trying to start editing B while dirty preserved draft exists MUST ask confirmation!
    fireEvent.click(await findBtn("改后批准"));
    await screen.findByText("放弃尚未保存的修改？");
    fireEvent.click(screen.getByRole("button", { name: "继续编辑" }));
    expect(screen.getByDisplayValue("保留我的草稿")).toBeInTheDocument();

    // Jumping to MemoriesPage via "去记忆页核对" preserves draft across Back!
    fireEvent.click(screen.getByRole("button", { name: "去记忆页核对" }));
    fireEvent.click(await findBtn("返回"));
    await screen.findByDisplayValue("保留我的草稿");

    // Discard requires confirmation dialog!
    fireEvent.click(screen.getByRole("button", { name: "放弃草稿" }));
    await screen.findByText("放弃尚未保存的修改？");
    fireEvent.click(screen.getByRole("button", { name: "放弃修改" }));
    expect(screen.queryByDisplayValue("保留我的草稿")).toBeNull();
  });

  it("A4: prompts before switching session, changing filter, or leaving page whenever a dirty draft exists (even detached)", async () => {
    const s1 = makeSession({ session_id: "ses-1", title: "会话甲" });
    const s2 = makeSession({ session_id: "ses-2", title: "会话乙" });
    const a = makeSessionMemory("A", 0, "evt-r2-0");
    let removed = false;

    renderConversations({
      listSessions: async () => ({ items: [s1, s2], total: 2, next_cursor: null }),
      sessionMemories: async () => ({
        outcome: "found",
        detail: {
          items: removed ? [] : [a],
          total: removed ? 0 : 1,
          pending_total: removed ? 0 : 1,
          next_cursor: null,
        },
      }),
      editAndApprove: async () => {
        removed = true;
        throw { kind: "outcome_unknown", message: "结果未知" };
      },
    });

    fireEvent.click(await findBtn("改后批准"));
    fireEvent.change(await screen.findByLabelText("正文"), { target: { value: "未保存的脱离草稿" } });
    fireEvent.click(await findBtn("保存并批准"));
    await screen.findByDisplayValue("未保存的脱离草稿");

    // 1. Switching session prompts
    fireEvent.click(screen.getByRole("button", { name: /会话乙/ }));
    await screen.findByText("放弃尚未保存的修改？");
    fireEvent.click(screen.getByRole("button", { name: "继续编辑" }));

    // 2. Changing filter prompts
    fireEvent.change(screen.getByLabelText("按项目筛选对话"), { target: { value: "global" } });
    await screen.findByText("放弃尚未保存的修改？");
    fireEvent.click(screen.getByRole("button", { name: "继续编辑" }));

    // 3. Leaving page via sidebar prompts
    fireEvent.click(screen.getByRole("button", { name: "设置" }));
    await screen.findByText("放弃尚未保存的修改？");
    fireEvent.click(screen.getByRole("button", { name: "留在当前页" }));
    expect(screen.getByDisplayValue("未保存的脱离草稿")).toBeInTheDocument();
  });

  it("A4: offers '核对最新版本' to preserve and rebase dirty draft when background refresh detects change while editing", async () => {
    let seq = 10;
    const v1 = makeSessionMemory("A", 0, "evt-r2-0", { versionId: "v1", body: "原正文" });
    const v2 = makeSessionMemory("A", 0, "evt-r2-0", {
      versionId: "v2",
      contentHash: "2".repeat(64),
      body: "别处更新的新正文",
    });

    renderConversations({
      daemonStatus: async () => makeDaemonStatus({ latest_seq: seq }),
      sessionMemories: async () => ({
        outcome: "found",
        detail: { items: [seq === 10 ? v1 : v2], total: 1, pending_total: 1, next_cursor: null },
      }),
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
            body: "别处更新的新正文",
          },
        }),
      }),
    });

    fireEvent.click(await findBtn("改后批准"));
    fireEvent.change(await screen.findByLabelText("正文"), { target: { value: "我的珍贵草稿" } });

    seq = 11;
    fireEvent(window, new Event("focus"));

    const inspectBtn = await findBtn("核对最新版本");
    expect(screen.getByLabelText("正文")).toHaveValue("我的珍贵草稿");

    fireEvent.click(inspectBtn);
    await screen.findByText("别处更新的新正文");
    expect(screen.getByLabelText("正文")).toHaveValue("我的珍贵草稿");
  });

  // ---------------------------------------------------------------------------
  // A5: Confirmed session deletion clears row/detail/cards/dock while preserving
  //     draft; transient error does NOT delete; single-event deletion refreshes
  //     visible window without losing older paginated pages.
  // ---------------------------------------------------------------------------
  it("A5: clears row, transcript, cards, and dock on confirmed session deletion while preserving dirty draft", async () => {
    let deleted = false;
    let seq = 10;
    const { t } = renderConversations({
      daemonStatus: async () => makeDaemonStatus({ latest_seq: seq }),
      listSessions: vi.fn(async () => ({
        items: deleted ? [] : [makeSession()],
        total: deleted ? 0 : 1,
        next_cursor: null,
      })),
      sessionMemories: vi.fn(async () =>
        deleted
          ? { outcome: "session_not_found" as const }
          : {
              outcome: "found" as const,
              detail: {
                items: [makeSessionMemory("A", 0, "evt-r2-0")],
                total: 1,
                pending_total: 1,
                next_cursor: null,
              },
            },
      ),
      sessionEvents: vi.fn(async () =>
        deleted
          ? { outcome: "session_not_found" as const }
          : {
              outcome: "found" as const,
              detail: {
                items: [makeEvent(0)],
                total: 1,
                human_total: 1,
                has_before: false,
                has_after: false,
                hidden_chars: false,
              },
            },
      ),
    });

    await screen.findByText("记忆正文 A");
    fireEvent.click(await findBtn("改后批准"));
    fireEvent.change(await screen.findByLabelText("正文"), { target: { value: "删除前写下的草稿" } });

    // Confirm deletion on background refresh!
    deleted = true;
    seq = 11;
    fireEvent(window, new Event("focus"));

    await screen.findByText(/这条对话已不存在或已删除/);
    expect(screen.queryByText("第 0 条用户消息")).toBeNull();
    expect(screen.queryByTestId("conv-card-A")).toBeNull();
    expect(screen.queryByRole("toolbar")).toBeNull();
    expect(screen.queryByRole("button", { name: /复审测试会话/ })).toBeNull();
    // Unsaved draft MUST still be preserved per A4!
    expect(screen.getByDisplayValue("删除前写下的草稿")).toBeInTheDocument();
    expect(t.sessionMemories).toHaveBeenCalled();
  });

  it("A5: does NOT treat transient listSessions/sessionMemories error as deleted, and verifies missing rows via session_ids", async () => {
    const s1 = makeSession({ session_id: "ses-1", title: "仍在的会话" });
    const s2 = makeSession({ session_id: "ses-2", title: "被删掉的旁行会话" });
    let phase: "init" | "error" | "s2_deleted" = "init";
    let seq = 10;

    renderConversations({
      daemonStatus: async () => makeDaemonStatus({ latest_seq: seq }),
      listSessions: vi.fn(async (input) => {
        if (phase === "error") {
          throw { kind: "daemon_error", message: "临时超时" };
        }
        if (input.session_ids) {
          const kept = [s1, ...(phase === "s2_deleted" ? [] : [s2])].filter((s) =>
            input.session_ids!.includes(s.session_id),
          );
          return { items: kept, total: kept.length, next_cursor: null };
        }
        const rows = phase === "s2_deleted" ? [s1] : [s1, s2];
        return { items: rows, total: rows.length, next_cursor: null };
      }),
      sessionMemories: vi.fn(async () => {
        if (phase === "error") {
          throw { kind: "daemon_error", message: "临时超时" };
        }
        return {
          outcome: "found" as const,
          detail: {
            items: [makeSessionMemory("A", 0, "evt-r2-0")],
            total: 1,
            pending_total: 1,
            next_cursor: null,
          },
        };
      }),
    });

    await screen.findByText("第 0 条用户消息");
    expect(screen.getByRole("button", { name: /被删掉的旁行会话/ })).toBeInTheDocument();

    // Transient error -> MUST keep active session & rows untouched!
    phase = "error";
    seq = 11;
    fireEvent(window, new Event("focus"));
    await act(async () => {
      await new Promise((r) => setTimeout(r, 30));
    });
    expect(screen.getByText("第 0 条用户消息")).toBeInTheDocument();
    expect(screen.queryByText(/已不存在或已删除/)).toBeNull();

    // Now s2 is genuinely deleted on a clean background refresh (no prior error) ->
    // confirmed missing via session_ids -> s2 row removed, s1 stays!
    phase = "s2_deleted";
    seq = 12;
    fireEvent(window, new Event("focus"));
    await waitFor(() =>
      expect(screen.queryByRole("button", { name: /被删掉的旁行会话/ })).toBeNull(),
    );
    expect(screen.getByRole("button", { name: /仍在的会话/ })).toBeInTheDocument();
    expect(screen.getByText("第 0 条用户消息")).toBeInTheDocument();
  });

  it("A5: removes another confirmed-deleted row on pure background refresh via session_ids without dropping unconfirmed rows", async () => {
    const s1 = makeSession({ session_id: "ses-1", title: "保留会话甲" });
    const s2 = makeSession({ session_id: "ses-2", title: "被删旁行乙" });
    const s3 = makeSession({ session_id: "ses-3", title: "仍在但滑出首屏丙" });
    let deletedS2 = false;
    let seq = 10;

    renderConversations({
      daemonStatus: async () => makeDaemonStatus({ latest_seq: seq }),
      listSessions: vi.fn(async (input) => {
        if (input.session_ids) {
          const all = deletedS2 ? [s1, s3] : [s1, s2, s3];
          const kept = all.filter((s) => input.session_ids!.includes(s.session_id));
          return { items: kept, total: kept.length, next_cursor: null };
        }
        const rows = deletedS2 ? [s1] : [s1, s2, s3];
        return { items: rows, total: rows.length, next_cursor: null };
      }),
    });

    await screen.findByRole("button", { name: /被删旁行乙/ });
    expect(screen.getByRole("button", { name: /仍在但滑出首屏丙/ })).toBeInTheDocument();

    deletedS2 = true;
    seq = 11;
    fireEvent(window, new Event("focus"));

    await waitFor(() => expect(screen.queryByRole("button", { name: /被删旁行乙/ })).toBeNull());
    // s3 still exists in session_ids lookup -> kept in place without jumping!
    expect(screen.getByRole("button", { name: /仍在但滑出首屏丙/ })).toBeInTheDocument();
    expect(screen.getByRole("button", { name: /保留会话甲/ })).toBeInTheDocument();
  });

  it("A5: removes deleted event from visible window on latest_seq change without discarding older paginated pages", async () => {
    let seq = 10;
    let deletedEvt3 = false;
    const allEvents = () =>
      [0, 1, 2, 3, 4]
        .filter((o) => !(deletedEvt3 && o === 3))
        .map((o) => makeEvent(o, { text: `独特消息内容-${o}` }));

    renderConversations({
      daemonStatus: async () => makeDaemonStatus({ latest_seq: seq }),
      sessionMemories: async () => ({
        outcome: "found",
        detail: { items: [], total: 0, pending_total: 0, next_cursor: null },
      }),
      sessionEvents: async (input) => {
        const list = allEvents();
        if (input.position.kind === "end") {
          return {
            outcome: "found",
            detail: {
              items: list.slice(-3), // [2, 3, 4]
              total: list.length,
              human_total: list.filter((e) => e.author_kind === "human").length,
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
              items: list.slice(0, 2), // [0, 1]
              total: list.length,
              human_total: list.filter((e) => e.author_kind === "human").length,
              has_before: false,
              has_after: true,
              hidden_chars: false,
            },
          };
        }
        // `around` refresh of visible window [2..4] (now without 3)
        const windowItems = list.filter((e) => e.ordinal >= 2);
        return {
          outcome: "found",
          detail: {
            items: windowItems,
            total: list.length,
            human_total: list.filter((e) => e.author_kind === "human").length,
            has_before: true,
            has_after: false,
            hidden_chars: false,
          },
        };
      },
    });

    await screen.findByText("独特消息内容-3");
    // User paginates upward to load older events [0, 1]
    fireEvent.click(await findBtn("加载更早的消息"));
    await screen.findByText("独特消息内容-0");

    // Single event #3 gets deleted in backend & latest_seq advances!
    deletedEvt3 = true;
    seq = 11;
    fireEvent(window, new Event("focus"));

    await waitFor(() => expect(screen.queryByText("独特消息内容-3")).toBeNull());
    // Older paginated page [0, 1] MUST still be intact!
    expect(screen.getByText("独特消息内容-0")).toBeInTheDocument();
    expect(screen.getByText("独特消息内容-4")).toBeInTheDocument();
  });
});

// =============================================================================
// B. Non-blocking regressions (B2–B8, B10)
// =============================================================================

describe("D2 second review — Non-blocking fixes (B2–B8, B10)", () => {
  it("B2: slow parent session lookup cannot overwrite a newer user selection", async () => {
    const a = makeSession({ session_id: "A", title: "甲对话", parent_session_id: "P" });
    const b = makeSession({ session_id: "B", title: "乙对话" });
    const p = makeSession({ session_id: "P", title: "父对话" });
    const wait = deferred<{ items: SessionListItemView[]; total: number; next_cursor: null }>();

    renderConversations({
      listSessions: async (input) =>
        input.session_ids?.[0] === "P"
          ? wait.promise
          : { items: [a, b], total: 2, next_cursor: null },
      sessionEvents: async (input) => ({
        outcome: "found",
        detail: {
          items: [makeEvent(0, { text: `消息${input.session_id}` })],
          total: 1,
          human_total: 1,
          has_before: false,
          has_after: false,
          hidden_chars: false,
        },
      }),
    });

    fireEvent.click(await findBtn("回到父会话"));
    fireEvent.click(await findBtn(/乙对话/));
    await screen.findByText("消息B");

    await act(async () => wait.resolve({ items: [p], total: 1, next_cursor: null }));
    expect(screen.getByText("消息B")).toBeInTheDocument();
    expect(screen.queryByText("消息P")).toBeNull();
  });

  it("B3: disables switching to another card via its title button during in-flight submit", async () => {
    const a = makeSessionMemory("A", 0, "evt-r2-0");
    const b = makeSessionMemory("B", 0, "evt-r2-0");
    const delayed = deferred<never>();

    renderConversations({
      sessionMemories: async () => ({
        outcome: "found",
        detail: { items: [a, b], total: 2, pending_total: 2, next_cursor: null },
      }),
      approve: () => delayed.promise,
    });

    await screen.findByTestId("conv-card-B");
    fireEvent.click(await findBtn("批准"));

    const cardBBtn = within(screen.getByTestId("conv-card-B")).getByRole("button", {
      name: /记忆标题 B/,
    });
    expect(cardBBtn).toBeDisabled();
    fireEvent.click(cardBBtn);
    expect(screen.getByRole("toolbar")).toHaveTextContent("记忆标题 A");
  });

  it("B4: updates session row pending count badge after approve even when sessionMemories is delayed", async () => {
    let done = false;
    const base = createFakeTransport();

    renderConversations({
      listSessions: vi.fn(async () => ({
        items: [makeSession({ pending_count: done ? 0 : 1 })],
        total: 1,
        next_cursor: null,
      })),
      sessionMemories: async () => {
        if (done) {
          await new Promise((r) => setTimeout(r, 35));
        }
        return {
          outcome: "found",
          detail: {
            items: [
              makeSessionMemory("A", 0, "evt-r2-0", {
                pendingOverride: done ? null : undefined,
              }),
            ],
            total: 1,
            pending_total: done ? 0 : 1,
            next_cursor: null,
          },
        };
      },
      approve: async (input) => {
        await new Promise((r) => setTimeout(r, 40));
        done = true;
        return base.approve(input);
      },
    });

    await screen.findByTitle("1 条待审");
    fireEvent.click(await findBtn("批准"));
    await waitFor(() => expect(screen.queryByRole("toolbar")).toBeNull());
    await waitFor(() => expect(screen.queryByTitle("1 条待审")).toBeNull());
  });

  it("B5: compares (ordinal, event_id) across page boundaries and keeps unloaded targets waiting when onlyHuman is off", () => {
    const itemA = makeSessionMemory("A", 0, "event-a");
    const display = buildTranscriptDisplayItems(
      [makeEvent(0, { event_id: "event-b" })],
      new Set(),
      new Set(),
    );
    const res = resolveSessionMemoryAnchors(display, [itemA], {
      onlyHuman: false,
      hasBefore: true,
      hasAfter: false,
    });
    expect(res.waiting).toHaveLength(1);
    expect(res.waiting[0]!.memory.memory_id).toBe("A");
    expect(res.anchored).toHaveLength(0);

    // Same ordinal under onlyHuman: preceding message compares (ordinal, event_id) too!
    const displayTwo = buildTranscriptDisplayItems(
      [makeEvent(0, { event_id: "event-a" }), makeEvent(0, { event_id: "event-c" })],
      new Set(),
      new Set(),
    );
    const itemB = makeSessionMemory("B", 0, "event-b");
    const resHidden = resolveSessionMemoryAnchors(displayTwo, [itemB], {
      onlyHuman: true,
      hasBefore: false,
      hasAfter: false,
    });
    expect(resHidden.anchored).toHaveLength(1);
    expect(resHidden.anchored[0]!.messageIndex).toBe(0); // precedes event-b (event-a, NOT event-c!)
    expect(resHidden.anchored[0]!.fallbackFromHidden).toBe(true);
  });

  it("B6: SearchPage labels an effective memory version by effective_basis even when head_state is dismissed", async () => {
    const detail = {
      memory_id: "A",
      version_id: "v1",
      scope: "project" as const,
      project_id: "proj-1",
      title: "有效版本",
      category: "preference" as const,
      stance: "affirmed" as const,
      lifecycle: "durable" as const,
      head_state: "dismissed" as const,
      effective_basis: "human_approved" as const,
      pinned: false,
      archived: false,
      superseded_by: null,
      recorded_at: FIXTURE_NOW - 120_000,
      snippet: "v1",
      highlights: [],
      destination: "memories" as const,
      hidden_chars: false,
    };
    const t = createFakeTransport({
      search: async () => ({
        hits: [{ kind: "memory", detail }],
        semantic_mode: "disabled",
        next_cursor: null,
        index_lagging: false,
        index_lag: 0,
        match_quality: "strong",
      }),
    });

    render(
      <App
        transport={t}
        initialOptions={{ initialPage: "search", initialSearchQuery: "有效版本" }}
      />,
    );
    const row = await findBtn(/有效版本/);
    expect(row).not.toHaveTextContent("已驳回");
    expect(row).toHaveTextContent("你批准的");
  });

  it("B7: changing SearchPage input immediately invalidates in-flight search during 300ms debounce window", async () => {
    const wait = deferred<SearchResultView>();
    const t = createFakeTransport({ search: vi.fn(() => wait.promise) });
    render(<App transport={t} initialOptions={{ initialPage: "search" }} />);

    const box = await screen.findByRole("searchbox");
    fireEvent.change(box, { target: { value: "第一条" } });
    fireEvent.keyDown(box, { key: "Enter" });
    fireEvent.change(box, { target: { value: "第二条" } });

    await act(async () =>
      wait.resolve({
        hits: [
          {
            kind: "event",
            detail: {
              event_id: "ev",
              role: "user",
              author_kind: "human",
              sessions: [],
              snippet: "第一条对应结果",
              char_start: 0,
              char_end: 7,
              occurred_at: FIXTURE_NOW,
              recorded_at: FIXTURE_NOW,
              highlights: [],
              snippet_hidden_chars: false,
              hidden_chars: false,
            },
          },
        ],
        semantic_mode: "disabled",
        next_cursor: null,
        index_lagging: false,
        index_lag: 0,
        match_quality: "strong",
      }),
    );

    expect(box).toHaveValue("第二条");
    expect(screen.queryByText("第一条对应结果")).toBeNull();
  });

  it("B8: MarkdownView falls back to raw when table drops symbol-only extra cell or parser drops semantic symbols", () => {
    const cases = [
      { src: "|任务|\n|---|\n|发布|❌|", mustKeep: "❌" },
      { src: "|任务|\n|---|\n|发布|!|", mustKeep: "!" },
      { src: "|任务|\n|---|\n|发布|✅|", mustKeep: "✅" },
      { src: "|任务|\n|---|\n|发布|-|", mustKeep: "-" },
    ];
    for (const tc of cases) {
      const { container, unmount } = render(<MarkdownView content={tc.src} />);
      expect(container.querySelector("table")).toBeNull();
      expect(container).toHaveTextContent("这段内容按原文显示");
      expect(container).toHaveTextContent(tc.mustKeep);
      unmount();
    }

    // Valid Markdown containing emojis, negation symbols, and images must still parse cleanly!
    const valid = "禁止操作 ❌，必须校验 ✅，注意 `x ≠ y` 且预算 ≤ ¥100！![图](https://example.invalid/a.png)";
    const doc = parseSafeMarkdown(valid);
    expect(doc.fallback).toBe(false);

    // Dropping non-alnum semantic symbols (❌, !, ≠) during parsing MUST trigger fallback to raw!
    for (const sym of ["❌", "✅", "!", "≠", "¥"]) {
      const src = `规则${sym}内容`;
      const dropped = parseSafeMarkdown(src, () => [
        { type: "paragraph_open", hidden: false, tag: "p", nesting: 1 } as never,
        {
          type: "inline",
          content: "规则内容",
          children: [{ type: "text", content: "规则内容" } as never],
        } as never,
        { type: "paragraph_close", hidden: false, tag: "p", nesting: -1 } as never,
      ]);
      expect(dropped).toEqual({ fallback: true, rawText: src });
    }
  });

  it("B10: computeLineDiff marks pure-whitespace added and removed lines with visible space/tab symbols", () => {
    const addSpace = computeLineDiff("a\n", "a\n \n");
    const spaceLine = addSpace.blocks[0]!.lines[1]!;
    expect(spaceLine.kind).toBe("added");
    expect(spaceLine.segments).toEqual([{ text: "·", kind: "added", whitespace: true }]);
    expect(reconstructFromDiff(addSpace)).toEqual({ oldText: "a\n", newText: "a\n \n" });

    const addTab = computeLineDiff("a\n", "a\n\t\n");
    const tabLine = addTab.blocks[0]!.lines[1]!;
    expect(tabLine.kind).toBe("added");
    expect(tabLine.segments).toEqual([{ text: "⇥", kind: "added", whitespace: true }]);
    expect(reconstructFromDiff(addTab)).toEqual({ oldText: "a\n", newText: "a\n\t\n" });

    const remMixed = computeLineDiff("a\n \t\n", "a\n");
    const remLine = remMixed.blocks[0]!.lines[1]!;
    expect(remLine.kind).toBe("removed");
    expect(remLine.segments).toEqual([{ text: "·⇥", kind: "removed", whitespace: true }]);
    expect(reconstructFromDiff(remMixed)).toEqual({ oldText: "a\n \t\n", newText: "a\n" });
  });
});
