import { act, fireEvent, render, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { describe, expect, it, vi } from "vitest";
import { App } from "../App";
import type { ConnectionState } from "../bindings";
import {
  createFakeTransport,
  makeAccessPolicy,
  makeConnection,
  makeDaemonStatus,
  makeMemoryDetail,
  makeMemoryListItem,
  makePendingItem,
  makePresence,
} from "./testHelpers";

describe("Connection states, PresenceRequired gate, Memories, and Settings (§4, §6.3, §9 D1)", () => {
  it.each<[ConnectionState, RegExp]>([
    ["not_installed", /还没有安装 Siltbed 后台服务/],
    ["daemon_unavailable", /连不上后台服务/],
    ["client_outdated", /客户端较旧，请更新客户端/],
    ["daemon_outdated", /后台服务较旧，请先更新 silt/],
  ])("renders dedicated screen for connection state %s", async (state, expectedText) => {
    const transport = createFakeTransport({
      connectionStatus: async () =>
        makeConnection({
          state,
          daemon_rpc_version: state === "client_outdated" ? 2 : state === "daemon_outdated" ? 0 : null,
        }),
    });

    render(<App transport={transport} />);
    await screen.findByText(expectedText);
    expect(transport.listPendingReviews).not.toHaveBeenCalled();
  });

  it("handles per-page 404 route_not_found on Memories while Pending Reviews remains usable", async () => {
    const transport = createFakeTransport({
      listMemories: async () => {
        throw { kind: "route_not_found", code: "not_found", message: "缺少接口" };
      },
    });

    const user = userEvent.setup();
    render(<App transport={transport} />);

    // Pending reviews works normally.
    await screen.findByRole("heading", { level: 2, name: "默认标题" });

    // Switch to Memories -> shows only per-page 404 notice.
    await user.click(screen.getByRole("button", { name: "记忆" }));
    await screen.findByText(/当前后台服务缺少「记忆」所需接口/);

    // Switching back to Pending Reviews still works!
    await user.click(screen.getByRole("button", { name: /待审/ }));
    await screen.findByRole("heading", { level: 2, name: "默认标题" });
  });

  it("masks all content with zero body text in DOM when require_terminal is enabled and re-masks on endVerification", async () => {
    const secretTitle = "机密标题-验证前绝不可见";
    const secretBody = "机密正文-验证前绝不可出现在页面里";
    let verified = false;

    const transport = createFakeTransport({
      accessPolicy: async () => makeAccessPolicy({ require_terminal: true }),
      presenceStatus: async () =>
        verified
          ? makePresence({ verified: true, expires_at: Date.now() + 300_000, remaining_ms: 300_000 })
          : makePresence({ verified: false, expires_at: null, remaining_ms: 0 }),
      verifyPresence: async () => {
        verified = true;
        return makePresence({ verified: true, expires_at: Date.now() + 300_000, remaining_ms: 300_000 });
      },
      endVerification: async () => {
        verified = false;
      },
      listPendingReviews: async () => {
        if (!verified) {
          throw { kind: "presence_required", message: "需要先验证" };
        }
        return {
          items: [makePendingItem({ head_title: secretTitle, head_body: secretBody })],
          total: 1,
          next_cursor: null,
        };
      },
    });

    const user = userEvent.setup();
    render(<App transport={transport} />);

    // Before verification: gate screen shown, ZERO content in DOM!
    await screen.findByRole("button", { name: "验证后查看" });
    expect(document.body.textContent).not.toContain(secretTitle);
    expect(document.body.textContent).not.toContain(secretBody);

    // Verify -> content loads.
    await user.click(screen.getByRole("button", { name: "验证后查看" }));
    await screen.findByRole("heading", { level: 2, name: secretTitle });
    expect(document.body.textContent).toContain(secretBody);

    // Manually end verification -> immediately re-masks and wipes content from DOM!
    await user.click(screen.getByRole("button", { name: /已验证，点击手动结束验证/ }));
    await screen.findByRole("button", { name: "验证后查看" });
    expect(document.body.textContent).not.toContain(secretTitle);
    expect(document.body.textContent).not.toContain(secretBody);
  });

  it("displays non-default SILTBED_HOME banner and persists theme choice across reloads", async () => {
    let savedTheme: "system" | "light" | "dark" = "system";
    const transport = createFakeTransport({
      connectionStatus: async () =>
        makeConnection({
          is_default_dir: false,
          data_dir: "/tmp/custom-siltbed-lab",
        }),
      getThemePreference: async () => savedTheme,
      setThemePreference: async (t) => {
        savedTheme = t;
        return t;
      },
    });

    const user = userEvent.setup();
    const { unmount } = render(<App transport={transport} />);

    await screen.findByText(/\/tmp\/custom-siltbed-lab/);
    await user.click(screen.getByRole("button", { name: "设置" }));
    await user.click(screen.getByRole("button", { name: /外观/ }));
    await user.click(screen.getByRole("button", { name: "深色" }));

    expect(transport.setThemePreference).toHaveBeenCalledWith("dark");
    expect(document.documentElement.dataset.theme).toBe("dark");

    // Simulate closing and reopening the app: persisted theme is restored.
    unmount();
    render(<App transport={transport} />);
    await waitFor(() => expect(document.documentElement.dataset.theme).toBe("dark"));
  });

  it("renders Memories page with rejected stance, pinned disabled actions, unified submit+approve version, and jump to pending", async () => {
    const pinnedMem = makeMemoryListItem({
      memory_id: "mem-pin",
      title: "已锁定记忆",
      pinned: true,
      has_pending_update: true,
      stance: "rejected",
    });

    const detail = makeMemoryDetail({
      memory_id: "mem-pin",
      pinned_at: Date.now() - 10_000,
      has_pending_update: true,
      version: {
        ...makeMemoryDetail().version,
        title: "已锁定记忆",
        stance: "rejected",
      },
    });

    const pendingTarget = makePendingItem({
      memory_id: "mem-pin",
      head_title: "已锁定记忆的更新提议",
    });

    const transport = createFakeTransport({
      daemonStatus: async () => makeDaemonStatus({ pending_reviews: 1 }),
      listMemories: async () => ({ items: [pinnedMem], total: 1, next_cursor: null }),
      memoryDetail: async () => ({ outcome: "found", detail }),
      listPendingReviews: async () => ({ items: [pendingTarget], total: 1, next_cursor: null }),
    });

    const user = userEvent.setup();
    render(<App transport={transport} initialOptions={{ initialPage: "memories" }} />);

    await screen.findByRole("heading", { level: 2, name: "已锁定记忆" });
    expect(screen.getByText(/不要采用。这是试过之后否定的做法/)).toBeInTheDocument();

    // Pinned disables 修改, 撤销生效, 归档 with explanatory titles.
    expect(screen.getByRole("button", { name: "修改" })).toBeDisabled();
    expect(screen.getByRole("button", { name: "撤销生效" })).toBeDisabled();
    expect(screen.getByRole("button", { name: "归档" })).toBeDisabled();
    expect(screen.getByRole("button", { name: "解除锁定" })).not.toBeDisabled();

    // Submission + approval appear on ONE version row (versions_total = 1), not two.
    expect(screen.getByText(/第 1 版（当前生效）/)).toBeInTheDocument();
    expect(screen.getByText(/Claude Code 提交.*你批准/)).toBeInTheDocument();

    // Clicking "查看前后对话" fetches +/- 20 messages (§6.3).
    await user.click(screen.getByRole("button", { name: "查看前后对话" }));
    await waitFor(() =>
      expect(transport.eventContext).toHaveBeenCalledWith(
        expect.objectContaining({ event_id: "evt-1", before: 20, after: 20 }),
      ),
    );

    // Clicking "去看提议" jumps to Pending Reviews focused on that memory.
    await user.click(screen.getByRole("button", { name: "去看提议" }));
    await screen.findByRole("heading", { level: 2, name: "已锁定记忆的更新提议" });
  });

  it("virtualizes large lists (> 40 items) and supports restore on archived memories", async () => {
    const manyItems = Array.from({ length: 120 }, (_, i) =>
      makeMemoryListItem({
        memory_id: `mem-arch-${i}`,
        title: `已归档条目 ${i}`,
        archived_at: Date.now() - i * 1000,
      }),
    );

    const transport = createFakeTransport({
      listMemories: async () => ({ items: manyItems, total: manyItems.length, next_cursor: null }),
      memoryDetail: async (input) => ({
        outcome: "found",
        detail: makeMemoryDetail({
          memory_id: input.memory_id,
          archived_at: Date.now() - 1000,
          version: { ...makeMemoryDetail().version, title: "已归档条目 0" },
        }),
      }),
    });

    const user = userEvent.setup();
    render(<App transport={transport} initialOptions={{ initialPage: "memories" }} />);

    await screen.findByRole("heading", { level: 2, name: "已归档条目 0" });
    const listArea = screen.getByLabelText("记忆列表");
    const renderedRows = listArea.querySelectorAll(".virtual-list-row");
    // Virtualizer must render only a visible window, far fewer than all 120 items.
    expect(renderedRows.length).toBeGreaterThan(0);
    expect(renderedRows.length).toBeLessThan(60);

    // Restore button works on archived memory and sends observed expected_state.
    await user.click(screen.getByRole("button", { name: "恢复" }));
    expect(transport.restore).toHaveBeenCalledWith({
      memory_id: "mem-arch-0",
      expected_state: {
        head_version_id: "ver-eff-1",
        head_state: "active",
        effective_version_id: "ver-eff-1",
        archive_proposal_review_id: null,
        pinned: false,
        archived: true,
        superseded_by: null,
        supersede_target: null,
      },
      reason: null,
    });
    await screen.findByText(/已恢复「已归档条目 0」/);
  });

  it("pauses 15s polling across a full interval when hidden and resumes without interrupting active edits when visible", async () => {
    let seq = 10;
    const transport = createFakeTransport({
      daemonStatus: async () => makeDaemonStatus({ latest_seq: seq, pending_reviews: 1 }),
    });

    const origVis = Object.getOwnPropertyDescriptor(document, "visibilityState");
    let visState: DocumentVisibilityState = "hidden";
    Object.defineProperty(document, "visibilityState", {
      configurable: true,
      get: () => visState,
    });

    vi.useFakeTimers();
    try {
      render(<App transport={transport} />);
      await act(async () => {
        await vi.advanceTimersByTimeAsync(50);
      });
      expect(screen.getByRole("heading", { level: 2, name: "默认标题" })).toBeInTheDocument();

      // Start editing a draft.
      fireEvent.click(screen.getByRole("button", { name: "改后批准" }));
      const bodyArea = screen.getByLabelText("正文") as HTMLTextAreaElement;
      fireEvent.change(bodyArea, { target: { value: "正在输入中的草稿" } });

      const callsBefore = transport.daemonStatus.mock.calls.length;

      // Cross a full 15s polling period + focus while hidden: MUST NOT poll daemonStatus (§4).
      fireEvent(window, new Event("focus"));
      await act(async () => {
        await vi.advanceTimersByTimeAsync(16_000);
      });
      expect(transport.daemonStatus.mock.calls.length).toBe(callsBefore);

      // Become visible + advance across a full 15s polling period with new latest_seq ->
      // polls daemonStatus, refreshes in background, and preserves the active draft (§12.4)!
      visState = "visible";
      seq = 11;
      await act(async () => {
        await vi.advanceTimersByTimeAsync(15_500);
      });
      expect(transport.daemonStatus.mock.calls.length).toBeGreaterThan(callsBefore);
      expect((screen.getByLabelText("正文") as HTMLTextAreaElement).value).toBe("正在输入中的草稿");
    } finally {
      vi.useRealTimers();
      if (origVis) {
        Object.defineProperty(document, "visibilityState", origVis);
      } else {
        delete (document as unknown as Record<string, unknown>)["visibilityState"];
      }
    }
  });
});
