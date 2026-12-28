import { act, fireEvent, render, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { describe, expect, it, vi } from "vitest";
import { App } from "../App";
import type {
  ApproveOutcomeView,
  DaemonStatusView,
  PendingReviewsPageView,
  PresenceStatusView,
} from "../bindings";
import {
  createFakeTransport,
  makeAccessPolicy,
  makeConnection,
  makeDaemonStatus,
  makeEventWindow,
  makeMemoryDetail,
  makeMemoryListItem,
  makePendingItem,
  makePresence,
} from "./testHelpers";

function deferred<T>() {
  let resolve!: (v: T) => void;
  let reject!: (e: unknown) => void;
  const promise = new Promise<T>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

const triggerFocus = () => fireEvent(window, new Event("focus"));
const clickBtn = (name: string | RegExp) =>
  fireEvent.click(screen.getByRole("button", { name }));
const verifiedPresence = () =>
  makePresence({ verified: true, expires_at: Date.now() + 300_000, remaining_ms: 300_000 });
const protectedPolicy = () => makeAccessPolicy({ require_terminal: true });
const waitDefaultHeading = () => screen.findByRole("heading", { name: "默认标题" });

describe("Independent review blocking probes (Blocking #1–#4, #6–#13)", () => {
  // Probe 1 (Blocking #6 & #9)
  it("probe #1: late approval toast does not expose title on protected masked screen", async () => {
    let verified = true;
    const p = deferred<ApproveOutcomeView>();
    const tr = createFakeTransport({
      accessPolicy: async () => protectedPolicy(),
      presenceStatus: async () => (verified ? verifiedPresence() : makePresence()),
      approve: () => p.promise,
    });
    render(<App transport={tr} />);
    await waitDefaultHeading();

    clickBtn("批准");
    verified = false;
    triggerFocus();
    await screen.findByText("验证后查看");

    tr.listPendingReviews.mockRejectedValue({ kind: "presence_required", message: "need" });
    await act(async () =>
      p.resolve({
        outcome: "approved",
        detail: {
          memory_id: "mem-1",
          version_id: "ver-1",
          superseded_memory_id: null,
          supersede_declined: false,
        },
      }),
    );

    const toastText = document.querySelector(".toast-container")?.textContent ?? "";
    expect(toastText).not.toContain("默认标题");
    expect(toastText).toContain("批准已完成");
  });

  // Probe 2 (Blocking #6)
  it("probe #2: stale pre-mask metadata response cannot undo manual end-verification or restore pending badge", async () => {
    let verified = true;
    const p = deferred<DaemonStatusView>();
    const tr = createFakeTransport({
      accessPolicy: async () => protectedPolicy(),
      presenceStatus: async () => (verified ? verifiedPresence() : makePresence()),
      endVerification: async () => {
        verified = false;
      },
    });
    render(<App transport={tr} />);
    await waitDefaultHeading();

    tr.daemonStatus.mockImplementationOnce(() => p.promise);
    triggerFocus();
    clickBtn(/点击手动结束/);
    await screen.findByText("验证后查看");

    const slowRead = deferred<PendingReviewsPageView>();
    tr.listPendingReviews.mockImplementation(() => slowRead.promise);

    await act(async () => p.resolve(makeDaemonStatus({ pending_reviews: 42 })));
    expect(screen.getByText("验证后查看")).toBeInTheDocument();
    expect(document.querySelector(".count-badge")).toBeNull();
  });

  // Probe 2b (Blocking #6: exact expiry timer masks promptly without waiting 10s interval)
  it("probe #2b: presence expiry timer masks protected screen at expires_at promptly", async () => {
    vi.useFakeTimers();
    try {
      const startNow = Date.now();
      let verified = true;
      const tr = createFakeTransport({
        accessPolicy: async () => protectedPolicy(),
        presenceStatus: async () =>
          verified
            ? makePresence({ verified: true, expires_at: startNow + 2_500, remaining_ms: 2_500 })
            : makePresence(),
      });
      render(<App transport={tr} />);
      await act(async () => {
        await vi.advanceTimersByTimeAsync(50);
      });
      expect(screen.getByRole("heading", { name: "默认标题" })).toBeInTheDocument();

      // Advance exactly past 2.5s expiry (well under the 10s display tick!).
      verified = false;
      await act(async () => {
        await vi.advanceTimersByTimeAsync(2_600);
      });
      expect(screen.getByText("验证后查看")).toBeInTheDocument();
      expect(document.body.textContent).not.toContain("默认正文内容");
    } finally {
      vi.useRealTimers();
    }
  });

  // Probe 3 (Blocking #8)
  it("probe #3: navigating to Settings and back while masked keeps the App-held draft", async () => {
    let verified = true;
    const tr = createFakeTransport({
      accessPolicy: async () => protectedPolicy(),
      presenceStatus: async () => (verified ? verifiedPresence() : makePresence()),
      verifyPresence: async () => {
        verified = true;
        return verifiedPresence();
      },
    });
    render(<App transport={tr} />);
    await waitDefaultHeading();

    clickBtn("改后批准");
    fireEvent.change(screen.getByLabelText("正文"), { target: { value: "keep my draft" } });

    verified = false;
    triggerFocus();
    await screen.findByText("验证后查看");

    clickBtn("设置");
    clickBtn(/^待审/);
    clickBtn("验证后查看");
    await waitDefaultHeading();

    expect((document.querySelector("textarea") as HTMLTextAreaElement | null)?.value).toBe(
      "keep my draft",
    );
  });

  // Probe 4 (Blocking #8)
  it("probe #4: an external change noticed while editing never costs the draft and can be rebased and saved", async () => {
    const latest = makeMemoryDetail({
      head_version_id: "v2",
      head_state: "proposed",
      effective_version_id: null,
      effective_basis: null,
      version: { ...makeMemoryDetail().version, version_id: "v2", title: "New", body: "body-v2" },
    });
    const tr = createFakeTransport({
      memoryDetail: async () => ({ outcome: "found", detail: latest }),
    });
    render(<App transport={tr} />);
    await waitDefaultHeading();

    clickBtn("改后批准");
    fireEvent.change(screen.getByLabelText("正文"), { target: { value: "keep my draft" } });

    tr.daemonStatus.mockResolvedValue(makeDaemonStatus({ latest_seq: 11 }));
    tr.listPendingReviews.mockResolvedValue({
      items: [makePendingItem({ head_version_id: "v2", head_title: "New" })],
      total: 1,
      next_cursor: null,
    });
    triggerFocus();
    const draftText = () =>
      (document.querySelector("textarea") as HTMLTextAreaElement | null)?.value;
    await screen.findByRole("button", { name: "核对最新版本" });
    expect(screen.getByRole("button", { name: "保存并批准" })).toBeDisabled();

    // A failed read says so and leaves everything in place.
    tr.memoryDetail.mockRejectedValueOnce({ kind: "daemon_error", message: "x" });
    clickBtn("核对最新版本");
    await screen.findByText(/暂时读不到最新版本/);
    expect(draftText()).toBe("keep my draft");

    clickBtn("核对最新版本");
    await screen.findByText("body-v2");
    expect(screen.queryByText("放弃尚未保存的修改？")).toBeNull();
    expect(draftText()).toBe("keep my draft");
    expect(screen.getByRole("button", { name: "保存并批准" })).toBeDisabled();

    clickBtn("基于此最新版本继续提交我的修改");
    await waitFor(() => expect(screen.getByRole("button", { name: "保存并批准" })).toBeEnabled());
    expect(draftText()).toBe("keep my draft");
    clickBtn("保存并批准");
    await waitFor(() => expect(tr.editAndApprove).toHaveBeenCalledTimes(1));
    expect(tr.editAndApprove.mock.calls[0]![0]).toMatchObject({
      expected_version: "v2",
      body: "keep my draft",
      expected_state: { head_version_id: "v2" },
    });
  });

  it("probe #4b: MemoriesPage keeps and rebases a draft when a background refresh notices a change", async () => {
    const base = makeMemoryDetail();
    const changed = makeMemoryDetail({
      head_version_id: "v2",
      effective_version_id: "v2",
      version: { ...base.version, version_id: "v2", body: "body-v2" },
    });
    const tr = createFakeTransport({
      listMemories: async () => ({ items: [makeMemoryListItem()], total: 1, next_cursor: null }),
      memoryDetail: async () => ({ outcome: "found", detail: base }),
    });
    render(<App transport={tr} initialOptions={{ initialPage: "memories" }} />);
    await waitFor(() => expect(screen.getByRole("button", { name: "修改" })).toBeEnabled());
    clickBtn("修改");
    fireEvent.change(screen.getByLabelText("正文"), { target: { value: "my text" } });

    tr.daemonStatus.mockResolvedValue(makeDaemonStatus({ latest_seq: 11 }));
    tr.memoryDetail.mockResolvedValue({ outcome: "found", detail: changed });
    triggerFocus();
    await screen.findByRole("button", { name: "核对最新版本" });
    expect(screen.getByRole("button", { name: "保存修改" })).toBeDisabled();
    clickBtn("核对最新版本");
    await screen.findByText("body-v2");
    expect(screen.queryByText("放弃尚未保存的修改？")).toBeNull();
    clickBtn("基于此最新版本继续提交我的修改");
    await waitFor(() => expect(screen.getByRole("button", { name: "保存修改" })).toBeEnabled());
    clickBtn("保存修改");
    await waitFor(() => expect(tr.editAndApprove).toHaveBeenCalledTimes(1));
    expect(tr.editAndApprove.mock.calls[0]![0]).toMatchObject({
      expected_version: "v2",
      body: "my text",
      expected_state: { head_version_id: "v2", effective_version_id: "v2" },
    });
  });

  // Probe 5 (Blocking #2)
  it("probe #5: proposal removed elsewhere disables approve button and sends zero approve requests", async () => {
    const tr = createFakeTransport();
    render(<App transport={tr} />);
    await waitDefaultHeading();

    tr.daemonStatus.mockResolvedValue(makeDaemonStatus({ latest_seq: 11 }));
    tr.listPendingReviews.mockResolvedValue({ items: [], total: 0, next_cursor: null });
    triggerFocus();
    await screen.findByText("这条提议已在别处处理完");

    const approveBtn = screen.getByRole("button", { name: "批准" });
    expect(approveBtn).toBeDisabled();
    await act(async () => {
      fireEvent.click(approveBtn);
    });
    expect(tr.approve).toHaveBeenCalledTimes(0);
  });

  // Probe 6 (Blocking #13)
  it("probe #6: archive reason dialog accepts continuous typing, traps Tab focus, and restores focus on close", async () => {
    const u = userEvent.setup();
    const tr = createFakeTransport();
    render(<App transport={tr} initialOptions={{ initialPage: "memories" }} />);
    await screen.findByText("生效记忆正文。");

    const archiveTrigger = screen.getByRole("button", { name: "归档" });
    await u.click(archiveTrigger);

    const input = screen.getByLabelText("归档理由（选填）") as HTMLInputElement;
    expect(document.activeElement).toBe(input);
    await u.type(input, "abc");
    expect(input.value).toBe("abc");

    // Tab stays trapped inside dialog.
    const cancelBtn = screen.getByRole("button", { name: "取消" });
    const confirmBtn = screen.getByRole("button", { name: "确认归档" });
    await u.tab();
    expect(document.activeElement).toBe(cancelBtn);
    await u.tab();
    expect(document.activeElement).toBe(confirmBtn);
    await u.tab();
    expect(document.activeElement).toBe(input);

    // Escape closes dialog and restores focus to triggering button.
    await u.keyboard("{Escape}");
    expect(screen.queryByRole("dialog")).toBeNull();
    expect(document.activeElement).toBe(archiveTrigger);
  });

  // Probe 7 (Blocking #4)
  it("probe #7: MemoriesPage non-effective proposed version never inherits approval basis, disables pin/revoke, and offers viewing effective version", async () => {
    const base = makeMemoryDetail();
    const tr = createFakeTransport({
      listMemories: async ({ state }) => ({
        items:
          state === "proposed"
            ? [
                makeMemoryListItem({
                  head_state: "proposed",
                  version_id: "v2",
                  title: "new",
                  has_pending_update: true,
                }),
              ]
            : [],
        total: state === "proposed" ? 1 : 0,
        next_cursor: null,
      }),
      memoryDetail: async ({ version_id }) => ({
        outcome: "found",
        detail:
          version_id === "ver-eff-1"
            ? makeMemoryDetail({
                head_state: "proposed",
                head_version_id: "v2",
                effective_version_id: "ver-eff-1",
                has_pending_update: true,
              })
            : makeMemoryDetail({
                head_state: "proposed",
                head_version_id: "v2",
                effective_version_id: "ver-eff-1",
                has_pending_update: true,
                version: { ...base.version, version_id: "v2", title: "new", body: "pending only" },
              }),
      }),
    });

    render(<App transport={tr} initialOptions={{ initialPage: "memories" }} />);
    await screen.findByText("没有符合当前条件的记忆。");
    fireEvent.change(screen.getByLabelText("按状态筛选记忆"), { target: { value: "proposed" } });
    await screen.findByText("pending only");

    const content = document.querySelector(".detail-content")?.textContent ?? "";
    expect(content).toContain("这一版还没有生效");
    expect(content).not.toContain("你批准的");
    expect(screen.getByRole("button", { name: "撤销生效" })).toBeDisabled();
    expect(screen.getByRole("button", { name: "锁定" })).toBeDisabled();
    expect(screen.getByRole("button", { name: "修改" })).toBeDisabled();

    // Clicking "看生效的那一版" switches cleanly to the effective version and enables actions.
    clickBtn("看生效的那一版");
    await screen.findByText("生效记忆正文。");
    expect(screen.getByRole("button", { name: "撤销生效" })).toBeEnabled();
    expect(screen.getByRole("button", { name: "锁定" })).toBeEnabled();
  });

  // Probe 8 (Blocking #10)
  it("probe #8: matching event id without quote in displayed text is not marked verified, and long messages paginate via text_from", async () => {
    // Part A: quote completely absent -> never says "已核对，是你说的".
    const winMissing = makeEventWindow();
    winMissing.event.text = "其他内容";
    winMissing.event.total_chars = 4;
    const trMissing = createFakeTransport({
      eventContext: async () => ({ outcome: "found", detail: winMissing }),
    });
    const { unmount } = render(<App transport={trMissing} />);
    await screen.findByText("其他内容");
    expect(screen.queryByText("已核对，是你说的")).toBeNull();
    unmount();

    // Part B: long message where quote is past initial slice -> fetches via text_from > 0 and verifies!
    const longPrefix = "前\u200b".repeat(150);
    const quote = "这是核对到的原话";
    const fullText = `${longPrefix}${quote}后缀`;
    const trLong = createFakeTransport({
      eventContext: async (input) => {
        const win = makeEventWindow();
        // The backend cuts raw text, then drops invisible characters: displayed text is shorter.
        const end = Math.min(input.text_from + 80, fullText.length);
        win.event.text = fullText.slice(input.text_from, end).replaceAll("\u200b", "");
        win.event.text_from = input.text_from;
        win.event.total_chars = fullText.length;
        win.event.next_text_from = end < fullText.length ? end : null;
        return { outcome: "found", detail: win };
      },
    });
    render(<App transport={trLong} />);
    await screen.findByText("已核对，是你说的");
    expect(trLong.eventContext).toHaveBeenCalledWith(
      expect.objectContaining({ text_from: expect.any(Number) }),
    );
    expect(
      trLong.eventContext.mock.calls.some(([arg]) => arg.text_from > 0),
    ).toBe(true);
  });

  // Probe 9 (Blocking #11)
  it("probe #9: background refresh superseding slow initial load settles loading state cleanly", async () => {
    const p = deferred<PendingReviewsPageView>();
    const tr = createFakeTransport();
    tr.listPendingReviews.mockImplementationOnce(() => p.promise);
    render(<App transport={tr} />);
    await screen.findByText("正在读取待审列表…");

    tr.daemonStatus.mockResolvedValue(makeDaemonStatus({ latest_seq: 11 }));
    triggerFocus();
    await waitDefaultHeading();

    await act(async () => p.resolve({ items: [], total: 0, next_cursor: null }));
    expect(screen.queryByText("正在读取待审列表…")).toBeNull();
  });

  // Probe 10 (Blocking #1)
  it("probe #10: conflict base switch replaces full proposal and discards previous supersede target", async () => {
    const oldTarget = {
      memory_id: "T",
      head_version_id: "t1",
      effective_version_id: null,
      effective_basis: null,
      is_pinned: false,
      superseded_by: null,
    };
    const item = makePendingItem({
      head_supersedes_memory_id: "T",
      pending_supersede: oldTarget,
    });
    const tr = createFakeTransport({
      listPendingReviews: async () => ({ items: [item], total: 1, next_cursor: null }),
      memoryDetail: async ({ memory_id }) => ({
        outcome: "found",
        detail: makeMemoryDetail({
          memory_id,
          head_version_id: memory_id === "T" ? "t1" : "v2",
          head_state: "proposed",
          effective_version_id: null,
          effective_basis: null,
          pending_supersede: null,
          version: {
            ...makeMemoryDetail().version,
            version_id: memory_id === "T" ? "t1" : "v2",
            title: memory_id === "T" ? "target-T" : "new head",
            body: memory_id === "T" ? "body-T" : "body-v2",
          },
        }),
      }),
    });
    tr.editAndApprove.mockResolvedValueOnce({
      outcome: "version_conflict",
      detail: { memory_id: item.memory_id, head_version_id: "v2" },
    });

    render(<App transport={tr} />);
    await screen.findByText("target-T");
    clickBtn("改后批准");
    fireEvent.change(screen.getByLabelText("正文"), { target: { value: "mine" } });
    clickBtn("保存并取代");
    await screen.findByText("body-v2");
    clickBtn("基于此最新版本继续提交我的修改");

    await waitFor(() => expect(screen.queryByText("target-T")).toBeNull());
    // Draft text is preserved and old supersede buttons are replaced by plain save.
    expect((screen.getByLabelText("正文") as HTMLTextAreaElement).value).toBe("mine");
    expect(screen.getByRole("button", { name: "保存并批准" })).toBeInTheDocument();
  });

  // Probe 11 (Blocking #9, per §12.4: navigation/row switching disabled while mutation in flight)
  it("probe #11: in-flight mutation disables row switching, filters, multi-select, and sidebar navigation", async () => {
    const p = deferred<ApproveOutcomeView>();
    const a = makePendingItem();
    const b = makePendingItem({ memory_id: "B", head_version_id: "b", head_title: "Beta" });
    const c = makePendingItem({ memory_id: "C", head_version_id: "c", head_title: "Gamma" });
    const tr = createFakeTransport({
      listPendingReviews: async () => ({ items: [a, b, c], total: 3, next_cursor: null }),
      approve: () => p.promise,
    });
    render(<App transport={tr} />);
    await waitDefaultHeading();

    clickBtn("批准");

    // Switching items, filters, multi-select, and sidebar nav are all disabled while in flight.
    expect(screen.getByRole("button", { name: /Gamma/ })).toBeDisabled();
    expect(screen.getByLabelText("按项目筛选待审")).toBeDisabled();
    expect(screen.getByLabelText("按来源筛选待审")).toBeDisabled();
    expect(screen.getByRole("button", { name: "多选" })).toBeDisabled();
    expect(screen.getByRole("button", { name: "设置" })).toBeDisabled();
    expect(screen.getByRole("button", { name: "记忆" })).toBeDisabled();

    // Clicking disabled Gamma does not switch away from A.
    fireEvent.click(screen.getByRole("button", { name: /Gamma/ }));
    expect(document.querySelector(".detail-title")?.textContent).toBe("默认标题");

    // Resolving A advances cleanly to B and re-enables navigation.
    tr.listPendingReviews.mockResolvedValue({ items: [b, c], total: 2, next_cursor: null });
    await act(async () =>
      p.resolve({
        outcome: "approved",
        detail: {
          memory_id: "mem-1",
          version_id: "ver-1",
          superseded_memory_id: null,
          supersede_declined: false,
        },
      }),
    );
    await screen.findByRole("heading", { name: "Beta" });
    expect(screen.getByRole("button", { name: "设置" })).toBeEnabled();
  });

  // Probe 12 (Blocking #7)
  it("probe #12: entering edit exits batch mode so batch cannot approve pre-edit version or lose draft", async () => {
    const tr = createFakeTransport();
    render(<App transport={tr} />);
    await waitDefaultHeading();

    clickBtn("多选");
    fireEvent.click(screen.getByRole("checkbox"));
    clickBtn("改后批准");
    fireEvent.change(screen.getByLabelText("正文"), { target: { value: "mine" } });

    // Batch mode exited and multi-select button is disabled during editing.
    expect(screen.queryByRole("button", { name: /批准所选/ })).toBeNull();
    expect(screen.getByRole("button", { name: "多选" })).toBeDisabled();
    expect(tr.batchApprove).toHaveBeenCalledTimes(0);
    expect((document.querySelector("textarea") as HTMLTextAreaElement | null)?.value).toBe("mine");
  });

  // Probe 13 (Blocking #8)
  it("probe #13: outcome_unknown during edit save preserves draft and never claims handled elsewhere", async () => {
    const tr = createFakeTransport();
    render(<App transport={tr} />);
    await waitDefaultHeading();

    clickBtn("改后批准");
    fireEvent.change(screen.getByLabelText("正文"), { target: { value: "mine" } });

    tr.editAndApprove.mockRejectedValueOnce({ kind: "outcome_unknown", message: "unknown" });
    tr.listPendingReviews.mockResolvedValue({ items: [], total: 0, next_cursor: null });

    await act(async () => {
      clickBtn("保存并批准");
    });

    const toastText = document.querySelector(".toast-container")?.textContent ?? "";
    expect(toastText).not.toContain("别处处理完");
    expect(document.querySelector(".unknown-banner")).not.toBeNull();
    expect(screen.getByText(/上次保存结果未知，可能已经保存/)).toBeInTheDocument();
    expect((document.querySelector("textarea") as HTMLTextAreaElement | null)?.value).toBe("mine");
  });

  // Probe 14 (Blocking #11)
  it("probe #14: failed list load recovers on immediate reconnect and on delayed reconnect without seq change", async () => {
    // Part A: transient failure when connectionStatus already returns connected -> recovers automatically.
    const trImmediate = createFakeTransport();
    trImmediate.listPendingReviews.mockRejectedValueOnce({
      kind: "daemon_unavailable",
      message: "offline",
    });
    const { unmount } = render(<App transport={trImmediate} />);
    await waitDefaultHeading();
    expect(trImmediate.connectionStatus.mock.calls.length).toBeGreaterThanOrEqual(2);
    expect(trImmediate.listPendingReviews.mock.calls.length).toBeGreaterThanOrEqual(2);
    unmount();

    // Part B: daemon offline during probe -> stays on retry until daemon returns on focus (even with same seq!).
    let daemonOnline = true;
    const trDelayed = createFakeTransport({
      connectionStatus: async () =>
        daemonOnline ? makeConnection() : makeConnection({ state: "daemon_unavailable" }),
    });
    trDelayed.listPendingReviews.mockImplementationOnce(async () => {
      daemonOnline = false;
      throw { kind: "daemon_unavailable", message: "offline" };
    });
    render(<App transport={trDelayed} />);
    await screen.findByText("重试");

    daemonOnline = true;
    await act(async () => {
      triggerFocus();
    });
    await waitDefaultHeading();
    expect(trDelayed.listPendingReviews.mock.calls.length).toBeGreaterThanOrEqual(2);
  });

  // Probe 15 (Blocking #12)
  it("probe #15: unstructured IPC rejection on mutation shows outcome_unknown banner", async () => {
    const tr = createFakeTransport();
    render(<App transport={tr} />);
    await waitDefaultHeading();

    tr.approve.mockRejectedValueOnce(new Error("response lost"));
    await act(async () => {
      clickBtn("批准");
    });
    expect(document.querySelector(".unknown-banner")).not.toBeNull();
  });

  // Probe 16 (Blocking #9 & #6)
  it("probe #16: batch results survive navigating to Settings and back, and are cleared when masked", async () => {
    let verified = true;
    const tr = createFakeTransport({
      accessPolicy: async () => protectedPolicy(),
      presenceStatus: async () => (verified ? verifiedPresence() : makePresence()),
      verifyPresence: async () => {
        verified = true;
        return verifiedPresence();
      },
    });
    render(<App transport={tr} />);
    await waitDefaultHeading();

    clickBtn("多选");
    fireEvent.click(screen.getByRole("checkbox"));
    await act(async () => {
      clickBtn("批准所选 1 条");
    });
    await screen.findByText(/批量批准结果：/);

    // Switch to Settings and back -> batch results are preserved in App state.
    clickBtn("设置");
    clickBtn(/^待审/);
    await screen.findByText(/批量批准结果：/);

    // Masking clears batch results so titles/results never leak across verification boundary.
    verified = false;
    triggerFocus();
    await screen.findByText("验证后查看");
    clickBtn("验证后查看");
    await waitDefaultHeading();
    expect(screen.queryByText(/批量批准结果：/)).toBeNull();
  });

  // Visibility wake check-before-reveal (Blocking #6 & §12.4)
  it("probe #18: under require_terminal, visibilitychange re-verifies before revealing even if expires_at is still in future", async () => {
    const checkDeferred = deferred<PresenceStatusView>();
    let useDeferred = false;
    const tr = createFakeTransport({
      accessPolicy: async () => protectedPolicy(),
      presenceStatus: async () => (useDeferred ? checkDeferred.promise : verifiedPresence()),
    });

    render(<App transport={tr} />);
    await waitDefaultHeading();
    expect(document.body.textContent).toContain("默认正文内容。");

    // Simulate waking from sleep (e.g. clock rolled backwards so expires_at > Date.now(), yet
    // Rust PresenceGate invalidated verification).
    useDeferred = true;
    await act(async () => {
      document.dispatchEvent(new Event("visibilitychange"));
    });

    // While presenceStatus() is still in flight, protected content must already be absent!
    expect(document.body.textContent).not.toContain("默认正文内容。");
    expect(screen.getByText("验证后查看")).toBeInTheDocument();

    // Resolving as unverified keeps the mask up.
    await act(async () => {
      checkDeferred.resolve(makePresence());
      await Promise.resolve();
    });
    expect(document.body.textContent).not.toContain("默认正文内容。");
    expect(screen.getByText("验证后查看")).toBeInTheDocument();
  });
});
