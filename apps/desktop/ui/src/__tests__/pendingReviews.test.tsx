import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { describe, expect, it, vi } from "vitest";
import { App } from "../App";
import type { ApproveOutcomeView, PendingReviewItemView } from "../bindings";
import {
  createFakeTransport,
  makeDaemonStatus,
  makeEventWindow,
  makeMemoryDetail,
  makePendingItem,
} from "./testHelpers";

describe("PendingReviewsPage (§6.2, §9 D1, §12.4)", () => {
  it("disables all mutations when background refresh detects change, and reloads only after explicit click", async () => {
    const v1 = makePendingItem({
      memory_id: "mem-snap",
      head_version_id: "ver-displayed-1",
      head_content_hash: "11".repeat(32),
      head_title: "屏幕显示的版本",
      head_body: "屏幕上看到的正文。",
    });
    const v2 = makePendingItem({
      memory_id: "mem-snap",
      head_version_id: "ver-newer-2",
      head_content_hash: "22".repeat(32),
      head_title: "后台新版本",
      head_body: "后台刚改过的正文。",
    });

    let currentList: PendingReviewItemView[] = [v1];
    let seq = 10;

    const transport = createFakeTransport({
      daemonStatus: async () => makeDaemonStatus({ latest_seq: seq, pending_reviews: 1 }),
      listPendingReviews: async () => ({
        items: currentList,
        total: currentList.length,
        next_cursor: null,
      }),
    });

    const user = userEvent.setup();
    render(<App transport={transport} />);

    await screen.findByRole("heading", { level: 2, name: "屏幕显示的版本" });

    // Background daemon change happens -> focus triggers status check -> latest_seq advances.
    currentList = [v2];
    seq = 11;
    fireEvent(window, new Event("focus"));

    // Must NOT silently replace displayed v1; must show change notice banner and disable mutations (§12.4).
    await screen.findByText("这条记忆刚才在别处发生了变化");
    expect(screen.getByRole("heading", { level: 2, name: "屏幕显示的版本" })).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "批准" })).toBeDisabled();
    expect(screen.getByRole("button", { name: "改后批准" })).toBeDisabled();
    expect(screen.getByRole("button", { name: "驳回" })).toBeDisabled();

    // Keyboard shortcuts (Enter/Backspace) must also be blocked while staleNotice is active.
    fireEvent.keyDown(window, { key: "Enter" });
    fireEvent.keyDown(window, { key: "Backspace" });
    expect(transport.approve).not.toHaveBeenCalled();
    expect(transport.dismiss).not.toHaveBeenCalled();

    // Clicking "加载最新内容" loads v2 and re-enables actions.
    await user.click(screen.getByRole("button", { name: "加载最新内容" }));
    await screen.findByRole("heading", { level: 2, name: "后台新版本" });
    expect(screen.getByRole("button", { name: "批准" })).toBeEnabled();
  });

  it("submits displayed version_id, content_hash, and expected_state on approve and reloads on content mismatch", async () => {
    const v1 = makePendingItem({
      memory_id: "mem-snap-race",
      head_version_id: "ver-displayed-1",
      head_content_hash: "11".repeat(32),
      head_title: "屏幕显示的版本",
      head_body: "屏幕上看到的正文。",
    });
    const v2 = makePendingItem({
      memory_id: "mem-snap-race",
      head_version_id: "ver-newer-2",
      head_content_hash: "22".repeat(32),
      head_title: "后台新版本",
      head_body: "后台刚改过的正文。",
    });

    let currentList: PendingReviewItemView[] = [v1];
    const transport = createFakeTransport({
      listPendingReviews: async () => ({
        items: currentList,
        total: currentList.length,
        next_cursor: null,
      }),
      approve: async () => {
        currentList = [v2];
        return { outcome: "content_hash_mismatch" };
      },
    });

    const user = userEvent.setup();
    render(<App transport={transport} />);

    await screen.findByRole("heading", { level: 2, name: "屏幕显示的版本" });
    await user.click(screen.getByRole("button", { name: "批准" }));
    expect(transport.approve).toHaveBeenCalledWith({
      memory_id: "mem-snap-race",
      version_id: "ver-displayed-1",
      content_hash: "11".repeat(32),
      expected_state: {
        head_version_id: "ver-displayed-1",
        head_state: "proposed",
        effective_version_id: null,
        archive_proposal_review_id: null,
        pinned: false,
        archived: false,
        superseded_by: null,
        supersede_target: null,
      },
      supersede_decision: null,
      reason: null,
    });

    await screen.findByText(/内容已发生变化，本次未批准/);
    await screen.findByRole("heading", { level: 2, name: "后台新版本" });
  });

  it("handles presence cancelled and unavailable without reporting success", async () => {
    const transport = createFakeTransport({
      approve: async () => {
        throw {
          kind: "presence_cancelled",
          message: "系统身份验证已取消，未执行任何改动。",
        };
      },
    });

    const user = userEvent.setup();
    render(<App transport={transport} />);

    await screen.findByRole("heading", { level: 2, name: "默认标题" });
    await user.click(screen.getByRole("button", { name: "批准" }));

    await screen.findByText("未完成身份验证，没有做任何改动。");
    expect(screen.getByRole("heading", { level: 2, name: "默认标题" })).toBeInTheDocument();
  });

  it("ignores repeated Enter keydown events (key hold) and in-flight duplicate presses, and completes keyboard-only approval", async () => {
    const item1 = makePendingItem({ memory_id: "mem-k1", head_title: "第一条待审" });
    const item2 = makePendingItem({ memory_id: "mem-k2", head_title: "第二条待审" });

    let remaining = [item1, item2];
    let resolveApprove: ((v: ApproveOutcomeView) => void) | null = null;

    const transport = createFakeTransport({
      listPendingReviews: async () => ({
        items: remaining,
        total: remaining.length,
        next_cursor: null,
      }),
      approve: vi.fn(
        (input) =>
          new Promise<ApproveOutcomeView>((resolve) => {
            resolveApprove = (v) => {
              remaining = remaining.filter((x) => x.memory_id !== input.memory_id);
              resolve(v);
            };
          }),
      ),
    });

    render(<App transport={transport} />);
    await screen.findByRole("heading", { level: 2, name: "第一条待审" });

    // ArrowDown moves selection to item2; ArrowUp moves back to item1.
    fireEvent.keyDown(window, { key: "ArrowDown" });
    await screen.findByRole("heading", { level: 2, name: "第二条待审" });
    fireEvent.keyDown(window, { key: "ArrowUp" });
    await screen.findByRole("heading", { level: 2, name: "第一条待审" });

    // Repeated Enter (key hold) must be completely ignored!
    fireEvent.keyDown(window, { key: "Enter", repeat: true });
    expect(transport.approve).toHaveBeenCalledTimes(0);

    // Real Enter approves once; while in-flight, repeated & second Enter are ignored.
    fireEvent.keyDown(window, { key: "Enter", repeat: false });
    fireEvent.keyDown(window, { key: "Enter", repeat: true });
    fireEvent.keyDown(window, { key: "Enter", repeat: false });
    expect(transport.approve).toHaveBeenCalledTimes(1);

    // Action buttons are disabled while submitting.
    expect(screen.getByRole("button", { name: "批准" })).toBeDisabled();

    resolveApprove!({
      outcome: "approved",
      detail: {
        memory_id: "mem-k1",
        version_id: "ver-1",
        superseded_memory_id: null,
        supersede_declined: false,
      },
    });

    // Auto-advances to next item and announces via aria-live polite region.
    await screen.findByRole("heading", { level: 2, name: "第二条待审" });
    expect(screen.getByRole("status")).toHaveTextContent("已批准「第一条待审」");
  });

  it("highlights matched quote by substring (ignoring wrong span) and shows no highlight when unmatched", async () => {
    const matchedItem = makePendingItem({
      memory_id: "mem-match",
      head_title: "已核对条目",
      head_evidence: [
        {
          ord: 0,
          quote: "最多三次就停",
          event_id: "evt-m",
          source_state: "matched",
          // Deliberately invalid offsets to prove UI never relies on span offsets (§12.4).
          span: { char_start: 999, char_end: 1050 },
          denial_reasons: [{ code: "body_does_not_match_quote", label: "正文和你的原话不完全一样" }],
          gate_version: 1,
          checked_at: Date.now(),
          hidden_chars: false,
        },
      ],
    });
    const unmatchedItem = makePendingItem({
      memory_id: "mem-unmatch",
      head_title: "未核对条目",
      head_evidence: [
        {
          ord: 0,
          quote: "不存在的原话",
          event_id: null,
          source_state: "unmatched",
          span: null,
          denial_reasons: [{ code: "evidence_not_matched", label: "没有在对话记录里核对到对应的原话" }],
          gate_version: 1,
          checked_at: Date.now(),
          hidden_chars: false,
        },
      ],
    });

    const transport = createFakeTransport({
      listPendingReviews: async () => ({
        items: [matchedItem, unmatchedItem],
        total: 2,
        next_cursor: null,
      }),
      memoryDetail: async () => ({
        outcome: "found",
        detail: makeMemoryDetail({
          memory_id: "mem-unmatch",
          anchor: { session_id: "silt-ses-u", event_id: "evt-anchor" },
        }),
      }),
      eventContext: async (input) => ({
        outcome: "found",
        detail: makeEventWindow({
          event: {
            ...makeEventWindow().event,
            event_id: input.event_id,
            text:
              input.event_id === "evt-m"
                ? "请记住：最多三次就停，不要继续。"
                : "这是提交前的一条普通对话消息。",
          },
        }),
      }),
    });

    const user = userEvent.setup();
    const { container } = render(<App transport={transport} />);

    // Matched item: <mark> highlights exact quote despite bogus span.
    const mark = await waitFor(() => {
      const m = container.querySelector("mark.quote-mark");
      expect(m).not.toBeNull();
      return m!;
    });
    expect(mark.textContent).toBe("最多三次就停");
    expect(screen.getByText("已核对，是你说的")).toBeInTheDocument();

    // Expanding loads +/- 20 surrounding messages (§12.3).
    await user.click(screen.getByRole("button", { name: "查看更多前后对话" }));
    await waitFor(() =>
      expect(transport.eventContext).toHaveBeenCalledWith(
        expect.objectContaining({ event_id: "evt-m", before: 20, after: 20 }),
      ),
    );

    // Switch to unmatched item: shows warning + prior messages, ZERO highlights!
    await user.click(screen.getByRole("button", { name: /未核对条目/ }));
    await screen.findByText("没有核对上，对话里找不到这句话");
    await screen.findByText("这是提交前的一条普通对话消息。");
    expect(container.querySelector("mark.quote-mark")).toBeNull();
    expect(screen.queryByText("已核对，是你说的")).not.toBeInTheDocument();
  });

  it("preserves user draft on edit-and-approve version conflict and asks confirmation when leaving dirty edit", async () => {
    const item1 = makePendingItem({
      memory_id: "mem-edit",
      head_version_id: "ver-1",
      head_content_hash: "11".repeat(32),
      head_title: "原标题",
      head_body: "原正文。",
    });
    const item2 = makePendingItem({ memory_id: "mem-other", head_title: "另一条" });

    const transport = createFakeTransport({
      listPendingReviews: async () => ({
        items: [item1, item2],
        total: 2,
        next_cursor: null,
      }),
      editAndApprove: async () => ({
        outcome: "version_conflict",
        detail: { memory_id: "mem-edit", head_version_id: "ver-2" },
      }),
      memoryDetail: async () => ({
        outcome: "found",
        detail: makeMemoryDetail({
          memory_id: "mem-edit",
          head_version_id: "ver-2",
          version: {
            ...makeMemoryDetail().version,
            version_id: "ver-2",
            content_hash: "99".repeat(32),
            title: "别人刚改的新标题",
            body: "别人刚改的新正文。",
          },
        }),
      }),
    });

    const user = userEvent.setup();
    render(<App transport={transport} />);

    await screen.findByRole("heading", { level: 2, name: "原标题" });
    await user.click(screen.getByRole("button", { name: "改后批准" }));

    const bodyInput = screen.getByLabelText("正文") as HTMLTextAreaElement;
    await user.clear(bodyInput);
    await user.type(bodyInput, "我辛苦写的修改正文");

    // Keyboard shortcut Backspace/Enter must not trigger while typing inside textarea.
    expect(transport.dismiss).not.toHaveBeenCalled();

    // Submit -> version conflict -> draft MUST remain intact, and latest version displayed alongside!
    await user.click(screen.getByRole("button", { name: "保存并批准" }));
    await screen.findByText("这条记忆刚刚更新了新版本，你的草稿已完整保留");
    expect(screen.getByText("别人刚改的新正文。")).toBeInTheDocument();
    expect((screen.getByLabelText("正文") as HTMLTextAreaElement).value).toBe("我辛苦写的修改正文");

    // Attempting to switch to another item while dirty must ask confirmation!
    await user.click(screen.getByRole("button", { name: /另一条/ }));
    await screen.findByText("放弃尚未保存的修改？");
    await user.click(screen.getByRole("button", { name: "继续编辑" }));
    expect((screen.getByLabelText("正文") as HTMLTextAreaElement).value).toBe("我辛苦写的修改正文");
  });

  it("shows prominent OutcomeUnknown alert and never retries the mutation", async () => {
    const transport = createFakeTransport({
      approve: async () => {
        throw {
          kind: "outcome_unknown",
          message: "改动请求已发出，但未收到完整回复，操作结果未知。",
        };
      },
    });

    const user = userEvent.setup();
    render(<App transport={transport} />);

    await screen.findByRole("heading", { level: 2, name: "默认标题" });
    await user.click(screen.getByRole("button", { name: "批准" }));

    const alert = await screen.findByRole("alert");
    expect(alert).toHaveTextContent("不知道有没有成功");
    expect(transport.approve).toHaveBeenCalledTimes(1);
  });

  it("enforces batch selection rules (seen body end, no updates/supersedes/archive) and renders per-item results", async () => {
    const plainNew = makePendingItem({
      memory_id: "mem-plain",
      head_version_id: "ver-p1",
      head_title: "普通新记忆",
      head_body: "这是一条可以批量批准的普通新记忆。",
    });
    const updateItem = makePendingItem({
      memory_id: "mem-upd",
      head_version_id: "ver-u2",
      head_title: "更新已有记忆条目",
      effective_version_id: "ver-u1",
      effective_basis: "human_approved",
    });
    const supersedeItem = makePendingItem({
      memory_id: "mem-sup",
      head_version_id: "ver-s1",
      head_title: "取代条目",
      pending_supersede: {
        memory_id: "mem-old",
        head_version_id: "ver-o1",
        effective_version_id: "ver-o1",
        effective_basis: "human_approved",
        is_pinned: false,
        superseded_by: null,
      },
    });
    const archiveItem = makePendingItem({
      memory_id: "mem-arch",
      head_version_id: "ver-a1",
      head_title: "归档提议条目",
      needs_approval: false,
      pending_archive_proposal: {
        review_id: "rev-a1",
        version_id: "ver-a1",
        reason: "过时了",
        recorded_at: Date.now(),
        hidden_chars: false,
      },
    });

    const transport = createFakeTransport({
      listPendingReviews: async () => ({
        items: [plainNew, updateItem, supersedeItem, archiveItem],
        total: 4,
        next_cursor: null,
      }),
      batchApprove: async () => ({
        results: [
          { memory_id: "mem-plain", result: { status: "approved", version_id: "ver-p1" } },
        ],
        stopped_on_unknown: false,
      }),
    });

    const user = userEvent.setup();
    render(<App transport={transport} />);

    await screen.findByRole("heading", { level: 2, name: "普通新记忆" });
    await user.click(screen.getByRole("button", { name: "多选" }));

    // Plain new item (currently viewed) is enabled; update/supersede/archive are all disabled!
    const plainBox = screen.getByRole("checkbox", { name: /普通新记忆/ });
    const updBox = screen.getByRole("checkbox", { name: /更新已有记忆条目/ });
    const supBox = screen.getByRole("checkbox", { name: /取代条目/ });
    const archBox = screen.getByRole("checkbox", { name: /归档提议条目/ });

    expect(plainBox).not.toBeDisabled();
    expect(updBox).toBeDisabled();
    expect(supBox).toBeDisabled();
    expect(archBox).toBeDisabled();

    await user.click(plainBox);
    await user.click(screen.getByRole("button", { name: "批准所选 1 条" }));

    await screen.findByText(/批量批准结果：共 1 条，成功 1 条/);
  });

  it("disables batch checkbox until long body end is scrolled into view", async () => {
    const longItem = makePendingItem({
      memory_id: "mem-long",
      head_version_id: "ver-long-1",
      head_title: "很长的新记忆",
      head_body: "超长正文内容。".repeat(300),
    });

    // Simulate a scroll container where sentinel starts below the visible fold until scrolled.
    let scrolledToBottom = false;
    const origGetRect = HTMLElement.prototype.getBoundingClientRect;
    const spy = vi.spyOn(HTMLElement.prototype, "getBoundingClientRect").mockImplementation(function (
      this: HTMLElement,
    ) {
      if (this.classList.contains("detail-scroll")) {
        return { top: 0, bottom: 500, left: 0, right: 600, width: 600, height: 500, x: 0, y: 0, toJSON: () => ({}) };
      }
      if (this.classList.contains("body-end-sentinel")) {
        const y = scrolledToBottom ? 450 : 1200;
        return { top: y, bottom: y + 1, left: 0, right: 600, width: 600, height: 1, x: 0, y, toJSON: () => ({}) };
      }
      return origGetRect.call(this);
    });

    try {
      const transport = createFakeTransport({
        listPendingReviews: async () => ({ items: [longItem], total: 1, next_cursor: null }),
      });

      const user = userEvent.setup();
      const { container } = render(<App transport={transport} />);
      await screen.findByRole("heading", { level: 2, name: "很长的新记忆" });
      await user.click(screen.getByRole("button", { name: "多选" }));

      const checkbox = screen.getByRole("checkbox", { name: /很长的新记忆/ });
      expect(checkbox).toBeDisabled();
      expect(checkbox.getAttribute("title")).toContain("看完这条记忆的正文末尾");

      // Scroll body end into visible region -> checkbox becomes enabled!
      scrolledToBottom = true;
      const scroller = container.querySelector(".detail-scroll")!;
      fireEvent.scroll(scroller);

      await waitFor(() => expect(checkbox).not.toBeDisabled());
    } finally {
      spy.mockRestore();
    }
  });

  it("displays target memory for pending supersede and submits explicit apply or decline decision", async () => {
    const supItem = makePendingItem({
      memory_id: "mem-new-sup",
      head_version_id: "ver-new-sup",
      head_title: "新规则替代旧规则",
      head_supersedes_memory_id: "mem-old-target",
      pending_supersede: {
        memory_id: "mem-old-target",
        head_version_id: "ver-old-1",
        effective_version_id: "ver-old-1",
        effective_basis: "human_approved",
        is_pinned: false,
        superseded_by: null,
      },
    });

    const transport = createFakeTransport({
      listPendingReviews: async () => ({ items: [supItem], total: 1, next_cursor: null }),
      memoryDetail: async () => ({
        outcome: "found",
        detail: makeMemoryDetail({
          memory_id: "mem-old-target",
          head_version_id: "ver-old-1",
          effective_version_id: "ver-old-1",
          version: {
            ...makeMemoryDetail().version,
            version_id: "ver-old-1",
            title: "将被取代的旧规则",
            body: "旧规则的正文内容。",
          },
        }),
      }),
    });

    const user = userEvent.setup();
    render(<App transport={transport} />);

    await screen.findByText("将被取代的旧规则");
    await screen.findByText("旧规则的正文内容。");

    await user.click(screen.getByRole("button", { name: "批准并取代" }));
    expect(transport.approve).toHaveBeenCalledWith(
      expect.objectContaining({
        memory_id: "mem-new-sup",
        supersede_decision: {
          kind: "apply",
          expected_target_effective_version: "ver-old-1",
        },
      }),
    );
  });
});
