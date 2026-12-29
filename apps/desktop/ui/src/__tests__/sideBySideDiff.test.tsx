import { act, fireEvent, render, screen, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { describe, expect, it, vi } from "vitest";
import { App } from "../App";
import { DiffBodyView, isBodyDiffLayoutSettled } from "../components/DiffBodyView";
import { computeLineDiff, type DiffLine } from "../utils/diff";
import {
  alignDiffLinesToSideBySideRows,
  buildSideBySideBlocks,
  reconstructFromSideBySideBlocks,
} from "../utils/sideBySideDiff";
import { createFakeTransport, makePendingItem } from "./testHelpers";

describe("explicit diff pairing & side-by-side pure row aligner (§15.3)", () => {
  it("emits explicit pairId from computeLineDiff and aligns paired lines on the same row without guessing", () => {
    const oldText = [
      "完全不同的删除行一",
      "任务失败后最多重试五次。",
      "多余的删除行二",
      "多余的删除行三",
    ].join("\n");
    const newText = [
      "全新插入行甲",
      "全新插入行乙",
      "任务失败后最多重试三次。",
      "全新插入行丙",
    ].join("\n");

    const diff = computeLineDiff(oldText, newText);
    const lines = diff.blocks.flatMap((b) => b.lines);
    const pairedRem = lines.find((l) => l.kind === "removed" && l.text.includes("五次"))!;
    const pairedAdd = lines.find((l) => l.kind === "added" && l.text.includes("三次"))!;
    expect(pairedRem.pairId).toBeDefined();
    expect(pairedRem.pairId).toBe(pairedAdd.pairId);

    const rows = alignDiffLinesToSideBySideRows(lines);
    // Before pair: 1 removed vs 2 added -> row 0 (rem0, add0), row 1 (null, add1)
    expect(rows[0]!.left?.text).toBe("完全不同的删除行一");
    expect(rows[0]!.right?.text).toBe("全新插入行甲");
    expect(rows[1]!.left).toBeNull();
    expect(rows[1]!.right?.text).toBe("全新插入行乙");
    // Word-level pair aligned on exact same row!
    expect(rows[2]!.left?.pairId).toBe(pairedRem.pairId);
    expect(rows[2]!.right?.pairId).toBe(pairedAdd.pairId);
    // After pair: 2 removed vs 1 added -> row 3 (rem2, add3), row 4 (rem3, null)
    expect(rows[3]!.left?.text).toBe("多余的删除行二");
    expect(rows[3]!.right?.text).toBe("全新插入行丙");
    expect(rows[4]!.left?.text).toBe("多余的删除行三");
    expect(rows[4]!.right).toBeNull();
  });

  it("relies strictly on explicit pairId rather than text similarity", () => {
    // Craft synthetic lines with identical text on rem1 & add0, but explicit pairId linking rem0 <-> add1.
    const synthetic: DiffLine[] = [
      { kind: "removed", oldLineNo: 1, newLineNo: null, raw: "alpha\n", text: "alpha", eol: "\n", pairId: 7 },
      { kind: "removed", oldLineNo: 2, newLineNo: null, raw: "same-looking\n", text: "same-looking", eol: "\n" },
      { kind: "added", oldLineNo: null, newLineNo: 1, raw: "same-looking\n", text: "same-looking", eol: "\n" },
      { kind: "added", oldLineNo: null, newLineNo: 2, raw: "omega\n", text: "omega", eol: "\n", pairId: 7 },
    ];
    const rows = alignDiffLinesToSideBySideRows(synthetic);
    // Row 0: unpaired gap before pair 7 -> (null, add0 "same-looking")
    // Row 1: pair 7 -> (rem0 "alpha", add1 "omega")
    // Row 2: trailing gap -> (rem1 "same-looking", null)
    expect(rows).toHaveLength(3);
    expect(rows[0]!.left).toBeNull();
    expect(rows[0]!.right?.text).toBe("same-looking");
    expect(rows[1]!.left?.text).toBe("alpha");
    expect(rows[1]!.right?.text).toBe("omega");
    expect(rows[2]!.left?.text).toBe("same-looking");
    expect(rows[2]!.right).toBeNull();
  });

  it("preserves exact left=oldText and right=newText across 2,500 randomized cases (empty lines, EOL-only, duplicates, over-budget)", () => {
    let seed = 0x517bed53;
    const nextRand = () => {
      seed = (Math.imul(seed, 1664525) + 1013904223) >>> 0;
      return seed / 0x100000000;
    };

    const pool = [
      "",
      "相同行",
      "相同行",
      "重试最多三次",
      "重试最多五次",
      "  缩进空格  ",
      "\t制表符",
      "alpha beta gamma",
      "alpha delta gamma",
      "重复行 A",
      "重复行 A",
    ];
    const eols = ["\n", "\r\n", "\r", "\n"];

    const verifyDocPair = (oldText: string, newText: string, label: string) => {
      const diff = computeLineDiff(oldText, newText);
      const sbs = buildSideBySideBlocks(diff.blocks);

      for (const blk of sbs) {
        if (blk.kind === "fold") {
          expect(blk.lines.every((l) => l.kind === "same"), label).toBe(true);
          continue;
        }
        for (const row of blk.rows) {
          if (row.left !== null) {
            expect(row.left.kind === "same" || row.left.kind === "removed", label).toBe(true);
          }
          if (row.right !== null) {
            expect(row.right.kind === "same" || row.right.kind === "added", label).toBe(true);
          }
          if (row.left?.kind === "same" || row.right?.kind === "same") {
            expect(row.left, label).toBe(row.right);
          }
        }
      }

      expect(reconstructFromSideBySideBlocks(sbs), label).toEqual({ oldText, newText });
    };

    // Targeted edge cases: empty, EOL-only, duplicates, over-budget long texts
    verifyDocPair("", "", "both-empty");
    verifyDocPair("", "\n\n", "empty-to-blank-lines");
    verifyDocPair("a\nb", "a\nb\n", "trailing-eol");
    verifyDocPair("a\r\nb\r\n", "a\nb\n", "crlf-to-lf");
    verifyDocPair("dup\ndup\ndup\n", "dup\nx\ndup\n", "duplicates");
    verifyDocPair(
      `${"甲乙丙丁".repeat(1200)}旧结尾\n第二行`,
      `${"甲乙丙丁".repeat(1200)}新结尾\n第二行`,
      "over-inline-budget-single-line",
    );
    verifyDocPair(
      Array.from({ length: 120 }, (_, i) => `old-line-${i}\n`).join(""),
      Array.from({ length: 120 }, (_, i) => `new-line-${i}\n`).join(""),
      "over-pair-block-budget",
    );

    // 2,500 randomized inputs
    for (let t = 0; t < 2_500; t++) {
      const oldLen = Math.floor(nextRand() * 24);
      const newLen = Math.floor(nextRand() * 24);
      const makeDoc = (n: number) => {
        let out = "";
        for (let i = 0; i < n; i++) {
          const line = pool[Math.floor(nextRand() * pool.length)]!;
          const eol =
            i === n - 1 && nextRand() < 0.4 ? "" : eols[Math.floor(nextRand() * eols.length)]!;
          out += line + eol;
        }
        return out;
      };
      verifyDocPair(makeDoc(oldLen), makeDoc(newLen), `rand-${t}`);
    }
  });
});

describe("DiffBodyView side-by-side UI (§15.3)", () => {
  it("defaults to 左右对照 with 改前/改后 column headers, independent line numbers, sr-only labels, aria-hidden empty cells, and full-width fold bars", async () => {
    const oldLines = Array.from({ length: 20 }, (_, i) => `第 ${i + 1} 行保留`);
    oldLines[9] = "第 10 行：最多重试五次";
    const newLines = [...oldLines];
    newLines[9] = "第 10 行：最多重试三次";
    newLines.splice(10, 0, "新增第 11 行：立即告警");

    const user = userEvent.setup();
    const { container } = render(
      <DiffBodyView oldBody={oldLines.join("\n")} newBody={newLines.join("\n")} />,
    );

    // Toolbar has 左右对照 (default pressed), 上下对照, 改后全文
    expect(screen.getByRole("button", { name: "左右对照" })).toHaveAttribute("aria-pressed", "true");
    expect(screen.getByRole("button", { name: "上下对照" })).toHaveAttribute("aria-pressed", "false");
    expect(screen.getByRole("button", { name: "改后全文" })).toHaveAttribute("aria-pressed", "false");

    // Column headers: 改前 / 改后
    expect(container.querySelector(".diff-sbs-head-left")?.textContent).toBe("改前");
    expect(container.querySelector(".diff-sbs-head-right")?.textContent).toBe("改后");

    // Paired line renders word-level del/ins on the same row; extra added line leaves left cell empty & aria-hidden!
    const rows = container.querySelectorAll(".diff-sbs-row");
    expect(rows.length).toBeGreaterThan(0);
    expect(container.querySelector(".diff-sbs-cell-del .sr-only")?.textContent).toBe("删除：");
    expect(container.querySelector(".diff-sbs-cell-add .sr-only")?.textContent).toBe("新增：");
    const emptyCell = container.querySelector(".diff-sbs-cell-empty");
    expect(emptyCell).not.toBeNull();
    expect(emptyCell).toHaveAttribute("aria-hidden", "true");

    // Fold bar spans across both columns and expands cleanly.
    const foldBtns = screen.getAllByRole("button", { name: /展开未改动的 \d+ 行/ });
    expect(foldBtns.length).toBe(2);
    await user.click(foldBtns[0]!);
    expect(screen.getAllByText("第 1 行保留").length).toBeGreaterThan(0);

    // Switch to 上下对照 -> single-column diff rows render!
    await user.click(screen.getByRole("button", { name: "上下对照" }));
    expect(screen.getByRole("button", { name: "上下对照" })).toHaveAttribute("aria-pressed", "true");
    expect(container.querySelector(".diff-sbs-head")).toBeNull();
    expect(container.querySelectorAll(".diff-row").length).toBeGreaterThan(0);
  });

  it("auto-switches to 上下对照 when card width < 640px, disables 左右对照 with hint, and restores choice when widened", () => {
    let roCallback: ResizeObserverCallback | null = null;
    const origRO = globalThis.ResizeObserver;
    class MockResizeObserver {
      constructor(cb: ResizeObserverCallback) {
        roCallback = cb;
      }
      observe() {}
      unobserve() {}
      disconnect() {}
    }
    globalThis.ResizeObserver = MockResizeObserver as unknown as typeof ResizeObserver;

    try {
      const { container } = render(
        <DiffBodyView oldBody="旧的一行" newBody="新的一行" />,
      );
      const card = container.querySelector(".diff-card") as HTMLElement;
      expect(screen.getByRole("button", { name: "左右对照" })).toHaveAttribute("aria-pressed", "true");

      // Shrink below 640px -> auto unified, 左右对照 disabled with narrow hint
      act(() => {
        roCallback?.(
          [{ target: card, contentRect: { width: 520 } } as unknown as ResizeObserverEntry],
          {} as ResizeObserver,
        );
      });
      expect(screen.getByRole("button", { name: "左右对照" })).toBeDisabled();
      expect(screen.getByRole("button", { name: "上下对照" })).toHaveAttribute("aria-pressed", "true");
      expect(screen.getByText(/窗口太窄/)).toBeInTheDocument();
      expect(container.querySelector(".diff-sbs-head")).toBeNull();

      // Widen back to >= 640px -> automatically restores user's 左右对照 choice!
      act(() => {
        roCallback?.(
          [{ target: card, contentRect: { width: 760 } } as unknown as ResizeObserverEntry],
          {} as ResizeObserver,
        );
      });
      expect(screen.getByRole("button", { name: "左右对照" })).not.toBeDisabled();
      expect(screen.getByRole("button", { name: "左右对照" })).toHaveAttribute("aria-pressed", "true");
      expect(container.querySelector(".diff-sbs-head")).not.toBeNull();
    } finally {
      globalThis.ResizeObserver = origRO;
    }
  });

  it("measures one width everywhere so a 640–642px card never stays unsettled", () => {
    let roCallback: ResizeObserverCallback | null = null;
    const origRO = globalThis.ResizeObserver;
    class MockResizeObserver {
      constructor(cb: ResizeObserverCallback) {
        roCallback = cb;
      }
      observe() {}
      unobserve() {}
      disconnect() {}
    }
    globalThis.ResizeObserver = MockResizeObserver as unknown as typeof ResizeObserver;
    const origRect = Element.prototype.getBoundingClientRect;
    const spy = vi
      .spyOn(Element.prototype, "getBoundingClientRect")
      .mockImplementation(function (this: Element) {
        return this.classList.contains("diff-card")
          ? ({ width: 641, height: 100, top: 0, bottom: 100, left: 0, right: 641 } as DOMRect)
          : origRect.call(this);
      });
    try {
      const { container } = render(<DiffBodyView oldBody="旧的一行" newBody="新的一行" />);
      const card = container.querySelector(".diff-card") as HTMLElement;
      // The observer reports the content box, which leaves out the 1px border on each side.
      act(() => {
        roCallback?.(
          [{ target: card, contentRect: { width: 639 } } as unknown as ResizeObserverEntry],
          {} as ResizeObserver,
        );
      });
      expect(card).toHaveAttribute("data-diff-mode", "split");
      expect(isBodyDiffLayoutSettled(container)).toBe(true);
    } finally {
      spy.mockRestore();
      globalThis.ResizeObserver = origRO;
    }
  });

  it("compact mode stays unified and hides 左右对照/上下对照 buttons", () => {
    const { container } = render(
      <DiffBodyView compact oldBody="旧的一行" newBody="新的一行" />,
    );
    expect(screen.queryByRole("button", { name: "左右对照" })).toBeNull();
    expect(screen.queryByRole("button", { name: "上下对照" })).toBeNull();
    expect(screen.getByRole("button", { name: "改动" })).toHaveAttribute("aria-pressed", "true");
    expect(container.querySelector(".diff-sbs-head")).toBeNull();
  });

  it("isolates drag-selection to the clicked column and copies only that column's text without line numbers or signs", () => {
    const { container } = render(
      <DiffBodyView
        oldBody={"第一行旧\n第二行旧\n第三行旧"}
        newBody={"第一行新\n第三行新"}
      />,
    );

    const leftCells = container.querySelectorAll(".diff-sbs-cell-left");
    const rightCells = container.querySelectorAll(".diff-sbs-cell-right");
    const body = container.querySelector(".diff-sbs-body") as HTMLElement;

    fireEvent.mouseDown(leftCells[0]!);
    expect(body).toHaveClass("diff-sbs-select-left");
    expect(body).not.toHaveClass("diff-sbs-select-right");

    // Simulate dragging across left column from row 0 to row 2 and firing copy event
    const leftCodes = container.querySelectorAll('[data-sbs-code="left"]');
    const range = document.createRange();
    range.setStart(leftCodes[0]!, 0);
    const lastLeft = leftCodes[leftCodes.length - 1]!;
    range.setEnd(lastLeft, lastLeft.childNodes.length);
    const sel = window.getSelection();
    sel?.removeAllRanges();
    sel?.addRange(range);

    let copiedText = "";
    const copyEvent = new Event("copy", { bubbles: true, cancelable: true }) as ClipboardEvent;
    Object.defineProperty(copyEvent, "clipboardData", {
      value: {
        setData: vi.fn((type: string, data: string) => {
          if (type === "text/plain") copiedText = data;
        }),
      },
    });
    fireEvent(body, copyEvent);
    expect(copiedText).toBe("第一行旧\n第二行旧\n第三行旧");
    expect(copiedText).not.toContain("第一行新");
    expect(copiedText).not.toContain("删除：");

    // Switch to right side click
    fireEvent.mouseDown(rightCells[0]!);
    expect(body).toHaveClass("diff-sbs-select-right");
    sel?.removeAllRanges();
  });

  it("leaves copying alone when the selection reaches outside the diff", () => {
    const { container } = render(
      <div>
        <DiffBodyView oldBody={"第一行旧"} newBody={"第一行新"} />
        <p data-testid="after">对照后面的说明</p>
      </div>,
    );
    fireEvent.mouseDown(container.querySelector(".diff-sbs-cell-left")!);
    const range = document.createRange();
    range.setStart(container.querySelector('[data-sbs-code="left"]')!, 0);
    range.setEnd(screen.getByTestId("after"), 1);
    const sel = window.getSelection();
    sel?.removeAllRanges();
    sel?.addRange(range);

    const setData = vi.fn();
    const copyEvent = new Event("copy", { bubbles: true, cancelable: true });
    Object.defineProperty(copyEvent, "clipboardData", { value: { setData } });
    fireEvent(container.querySelector(".diff-sbs-body")!, copyEvent);
    expect(setData).not.toHaveBeenCalled();
    expect(copyEvent.defaultPrevented).toBe(false);
    sel?.removeAllRanges();
  });

  it("preserves diff display mode across pending item switches without resetting or writing to storage, and keeps seen-end rules intact", async () => {
    const upd1 = makePendingItem({
      memory_id: "mem-sbs-1",
      head_version_id: "v2",
      head_title: "对照条目一",
      head_body: "新版一 **加粗**",
      effective_version_id: "v1",
      effective_basis: "human_approved",
      effective_detail: {
        version_id: "v1",
        category: "decision",
        stance: "affirmed",
        title: "对照条目一",
        body: "旧版一 **加粗**",
        reason: "",
        recorded_at: Date.now() - 86_400_000,
        valid_from: null,
        valid_to: null,
        expires_at: null,
        content_hash: "44".repeat(32),
        evidence: [],
        hidden_chars: false,
      },
    });
    const upd2 = makePendingItem({
      memory_id: "mem-sbs-2",
      head_version_id: "v4",
      head_title: "对照条目二",
      head_body: "新版二内容",
      effective_version_id: "v3",
      effective_basis: "human_approved",
      effective_detail: {
        version_id: "v3",
        category: "decision",
        stance: "affirmed",
        title: "对照条目二",
        body: "旧版二内容",
        reason: "",
        recorded_at: Date.now() - 86_400_000,
        valid_from: null,
        valid_to: null,
        expires_at: null,
        content_hash: "55".repeat(32),
        evidence: [],
        hidden_chars: false,
      },
    });

    const lsSpy = vi.spyOn(Storage.prototype, "setItem");
    const transport = createFakeTransport({
      listPendingReviews: async () => ({ items: [upd1, upd2], total: 2, next_cursor: null }),
    });

    const user = userEvent.setup();
    render(<App transport={transport} />);
    await screen.findByRole("heading", { level: 2, name: "对照条目一" });

    // Default is 左右对照
    expect(screen.getByRole("button", { name: "左右对照" })).toHaveAttribute("aria-pressed", "true");

    // Switch to 上下对照, then switch to item 2 -> 上下对照 is preserved!
    await user.click(screen.getByRole("button", { name: "上下对照" }));
    expect(screen.getByRole("button", { name: "上下对照" })).toHaveAttribute("aria-pressed", "true");

    await user.click(screen.getByRole("button", { name: /对照条目二/ }));
    await screen.findByRole("heading", { level: 2, name: "对照条目二" });
    const diffCard = screen
      .getByRole("region", { name: "正文逐行对照" })
      .closest(".diff-card") as HTMLElement;
    expect(within(diffCard).getByRole("button", { name: "上下对照" })).toHaveAttribute(
      "aria-pressed",
      "true",
    );

    // Body-end sentinel still sits after DiffBodyView inside .body-sentinel-wrap!
    const wrap = diffCard.parentElement!;
    expect(wrap.classList.contains("body-sentinel-wrap")).toBe(true);
    expect(wrap.lastElementChild?.classList.contains("body-end-sentinel")).toBe(true);

    // Never writes to disk/localStorage/sessionStorage!
    expect(lsSpy).not.toHaveBeenCalled();
    lsSpy.mockRestore();
  });

  it("keeps wide line-number column class for 1000+ line documents and neither falsely unlocks nor clears body-end seen across mode switches", async () => {
    const oldLines = Array.from({ length: 1005 }, (_, i) => `第 ${i + 1} 行内容`);
    const newLines = [...oldLines];
    newLines[1002] = "第 1003 行已修改";

    const { container, unmount } = render(
      <DiffBodyView oldBody={oldLines.join("\n")} newBody={newLines.join("\n")} />,
    );
    expect(container.querySelector(".diff-sbs-body")).toHaveClass("diff-body-wide");
    unmount();

    // Whitespace-only difference keeps visible whitespace marks in side-by-side mode.
    const wsRender = render(
      <DiffBodyView oldBody={"  缩进内容\t"} newBody={"    缩进内容 "} />,
    );
    expect(wsRender.container.querySelectorAll(".diff-ws-mark").length).toBeGreaterThan(0);
    wsRender.unmount();

    // Verify body-end seen guard: when sentinel is below viewport, switching across all 3 modes
    // NEVER falsely unlocks Approve; once sentinel becomes visible, switching modes NEVER clears seen!
    const upd = makePendingItem({
      memory_id: "mem-seen-modes",
      head_version_id: "v2",
      head_title: "翻到底校验",
      head_body: "新版正文内容",
      effective_version_id: "v1",
      effective_basis: "human_approved",
      effective_detail: {
        version_id: "v1",
        category: "decision",
        stance: "affirmed",
        title: "翻到底校验",
        body: "旧版正文内容",
        reason: "",
        recorded_at: Date.now() - 86_400_000,
        valid_from: null,
        valid_to: null,
        expires_at: null,
        content_hash: "66".repeat(32),
        evidence: [],
        hidden_chars: false,
      },
    });

    let sentinelBottom = 1400;
    const origRect = Element.prototype.getBoundingClientRect;
    const rectSpy = vi
      .spyOn(Element.prototype, "getBoundingClientRect")
      .mockImplementation(function (this: Element) {
        if (this.classList.contains("detail-scroll")) {
          return {
            top: 0,
            bottom: 600,
            left: 0,
            right: 800,
            width: 800,
            height: 600,
            x: 0,
            y: 0,
            toJSON: () => ({}),
          } as DOMRect;
        }
        if (this.classList.contains("body-end-sentinel")) {
          return {
            top: sentinelBottom - 1,
            bottom: sentinelBottom,
            left: 0,
            right: 700,
            width: 700,
            height: 1,
            x: 0,
            y: sentinelBottom - 1,
            toJSON: () => ({}),
          } as DOMRect;
        }
        if (this.classList.contains("diff-card")) {
          return {
            top: 0,
            bottom: 400,
            left: 0,
            right: 760,
            width: 760,
            height: 400,
            x: 0,
            y: 0,
            toJSON: () => ({}),
          } as DOMRect;
        }
        return origRect.call(this);
      });

    try {
      const approveSpy = vi.fn(async () => ({
        outcome: "approved" as const,
        detail: {
          memory_id: "mem-seen-modes",
          version_id: "v2",
          superseded_memory_id: null,
          supersede_declined: false,
        },
      }));
      const transport = createFakeTransport({
        listPendingReviews: async () => ({ items: [upd], total: 1, next_cursor: null }),
        approve: approveSpy,
      });
      const user = userEvent.setup();
      render(<App transport={transport} />);
      await screen.findByRole("heading", { level: 2, name: "翻到底校验" });

      const approveBtn = () => screen.getByRole("button", { name: "批准" });

      // While sentinel is off-screen, clicking 批准 in any of the 3 modes MUST be blocked!
      await user.click(approveBtn());
      expect(approveSpy).not.toHaveBeenCalled();
      expect(await screen.findByText("请先看完正文末尾后再批准。")).toBeInTheDocument();

      await user.click(screen.getByRole("button", { name: "上下对照" }));
      await user.click(approveBtn());
      expect(approveSpy).not.toHaveBeenCalled();

      await user.click(screen.getByRole("button", { name: "改后全文" }));
      await user.click(approveBtn());
      expect(approveSpy).not.toHaveBeenCalled();

      await user.click(screen.getByRole("button", { name: "左右对照" }));
      await user.click(approveBtn());
      expect(approveSpy).not.toHaveBeenCalled();

      // Scroll sentinel into view -> records body-end seen!
      sentinelBottom = 500;
      const scroller = document.querySelector(".detail-scroll") as HTMLElement;
      fireEvent.scroll(scroller);

      // Move sentinel back off-screen and switch across all 3 modes -> seen record MUST NOT be cleared!
      sentinelBottom = 1400;
      await user.click(screen.getByRole("button", { name: "上下对照" }));
      await user.click(screen.getByRole("button", { name: "改后全文" }));
      await user.click(screen.getByRole("button", { name: "左右对照" }));

      await user.click(approveBtn());
      expect(approveSpy).toHaveBeenCalledTimes(1);
    } finally {
      rectSpy.mockRestore();
    }
  });

  it("Blocker 1: never marks seen on narrow initial open or wide-to-narrow resize across scroll/resize/IO/RO when split fits but unified overflows, and re-checks short unified once settled (§15.5)", async () => {
    const upd = makePendingItem({
      memory_id: "mem-narrow-race",
      head_version_id: "v2",
      head_title: "窄屏布局竞态校验",
      head_body: Array.from({ length: 10 }, (_, i) => `规则 ${i + 1}：新阈值 ${i + 20}`).join("\n"),
      effective_version_id: "v1",
      effective_basis: "human_approved",
      effective_detail: {
        version_id: "v1",
        category: "decision",
        stance: "affirmed",
        title: "窄屏布局竞态校验",
        body: Array.from({ length: 10 }, (_, i) => `规则 ${i + 1}：旧阈值 ${i + 10}`).join("\n"),
        reason: "",
        recorded_at: Date.now() - 86_400_000,
        valid_from: null,
        valid_to: null,
        expires_at: null,
        content_hash: "77".repeat(32),
        evidence: [],
        hidden_chars: false,
      },
    });

    const origRO = globalThis.ResizeObserver;
    const origIO = globalThis.IntersectionObserver;
    const origRect = Element.prototype.getBoundingClientRect;

    const roInstances: Array<{ cb: ResizeObserverCallback; targets: Element[] }> = [];
    const ioInstances: Array<{ cb: IntersectionObserverCallback; targets: Element[] }> = [];

    class FakeRO {
      cb: ResizeObserverCallback;
      targets: Element[] = [];
      constructor(cb: ResizeObserverCallback) {
        this.cb = cb;
        roInstances.push(this);
      }
      observe(el: Element) {
        this.targets.push(el);
      }
      unobserve(el: Element) {
        this.targets = this.targets.filter((t) => t !== el);
      }
      disconnect() {
        this.targets = [];
      }
    }

    class FakeIO {
      cb: IntersectionObserverCallback;
      targets: Element[] = [];
      constructor(cb: IntersectionObserverCallback) {
        this.cb = cb;
        ioInstances.push(this);
      }
      observe(el: Element) {
        this.targets.push(el);
      }
      unobserve(el: Element) {
        this.targets = this.targets.filter((t) => t !== el);
      }
      disconnect() {
        this.targets = [];
      }
      takeRecords() {
        return [];
      }
    }

    globalThis.ResizeObserver = FakeRO as unknown as typeof ResizeObserver;
    globalThis.IntersectionObserver = FakeIO as unknown as typeof IntersectionObserver;

    let cardWidth = 480;
    let viewportBottom = 520;
    let splitSentinelBottom = 420;
    let unifiedSentinelBottom = 760;
    let scrolledToEnd = false;

    const rectSpy = vi
      .spyOn(Element.prototype, "getBoundingClientRect")
      .mockImplementation(function (this: Element) {
        if (this.classList.contains("detail-scroll")) {
          return {
            top: 0,
            bottom: viewportBottom,
            left: 0,
            right: cardWidth + 48,
            width: cardWidth + 48,
            height: viewportBottom,
            x: 0,
            y: 0,
            toJSON: () => ({}),
          } as DOMRect;
        }
        if (this.classList.contains("diff-card")) {
          return {
            top: 80,
            bottom: 400,
            left: 0,
            right: cardWidth,
            width: cardWidth,
            height: 320,
            x: 0,
            y: 80,
            toJSON: () => ({}),
          } as DOMRect;
        }
        if (this.classList.contains("body-end-sentinel")) {
          const card = document.querySelector(".diff-card");
          const mode = card?.getAttribute("data-diff-mode") ?? "split";
          const bot = scrolledToEnd
            ? viewportBottom - 20
            : mode === "unified"
              ? unifiedSentinelBottom
              : splitSentinelBottom;
          return {
            top: bot - 1,
            bottom: bot,
            left: 0,
            right: cardWidth,
            width: cardWidth,
            height: 1,
            x: 0,
            y: bot - 1,
            toJSON: () => ({}),
          } as DOMRect;
        }
        return origRect.call(this);
      });

    try {
      // --- Part A: Direct narrow open (cardWidth = 480 < 640, split=420 fits, unified=760 overflows) ---
      const approveSpyA = vi.fn(async () => ({
        outcome: "approved" as const,
        detail: {
          memory_id: "mem-narrow-race",
          version_id: "v2",
          superseded_memory_id: null,
          supersede_declined: false,
        },
      }));
      const transportA = createFakeTransport({
        listPendingReviews: async () => ({ items: [upd], total: 1, next_cursor: null }),
        approve: approveSpyA,
      });
      const user = userEvent.setup();
      const firstRender = render(<App transport={transportA} />);
      await screen.findByRole("heading", { level: 2, name: "窄屏布局竞态校验" });
      expect(document.querySelector(".diff-card")?.getAttribute("data-diff-mode")).toBe("unified");

      // Even if a stale IntersectionObserver entry (computed before switching to unified!) arrives now,
      // Approve MUST remain blocked!
      act(() => {
        for (const inst of ioInstances) {
          if (inst.targets.length > 0) {
            inst.cb(
              [{ isIntersecting: true, target: inst.targets[0]! } as IntersectionObserverEntry],
              inst as unknown as IntersectionObserver,
            );
          }
        }
      });

      await user.click(screen.getByRole("button", { name: "批准" }));
      expect(approveSpyA).not.toHaveBeenCalled();
      expect(await screen.findByText("请先看完正文末尾后再批准。")).toBeInTheDocument();

      // Scroll to bottom -> now Approve succeeds!
      scrolledToEnd = true;
      fireEvent.scroll(document.querySelector(".detail-scroll")!);
      await user.click(screen.getByRole("button", { name: "批准" }));
      expect(approveSpyA).toHaveBeenCalledTimes(1);
      firstRender.unmount();

      // --- Part B: Wide-to-narrow resize on the SAME item (all 4 paths guarded while unsettled) ---
      roInstances.length = 0;
      ioInstances.length = 0;
      cardWidth = 760;
      viewportBottom = 350; // split (420) doesn't fit yet -> unseen in wide!
      scrolledToEnd = false;

      const approveSpyB = vi.fn(async () => ({
        outcome: "approved" as const,
        detail: {
          memory_id: "mem-narrow-race",
          version_id: "v2",
          superseded_memory_id: null,
          supersede_declined: false,
        },
      }));
      const transportB = createFakeTransport({
        listPendingReviews: async () => ({ items: [upd], total: 1, next_cursor: null }),
        approve: approveSpyB,
      });
      const secondRender = render(<App transport={transportB} />);
      await screen.findByRole("heading", { level: 2, name: "窄屏布局竞态校验" });
      expect(document.querySelector(".diff-card")?.getAttribute("data-diff-mode")).toBe("split");

      // Shrink cardWidth < 640 and enlarge viewport so split (420) WOULD fit, unified (760) does NOT!
      // Fire scroll, parent ResizeObserver, and stale IntersectionObserver BEFORE DiffBodyView switches!
      cardWidth = 480;
      viewportBottom = 520;
      act(() => {
        fireEvent.scroll(document.querySelector(".detail-scroll")!);
        for (const inst of roInstances) {
          for (const t of inst.targets) {
            if (t.classList.contains("body-sentinel-wrap")) {
              inst.cb(
                [{ target: t, contentRect: { width: cardWidth } } as unknown as ResizeObserverEntry],
                inst as unknown as ResizeObserver,
              );
            }
          }
        }
        for (const inst of ioInstances) {
          if (inst.targets.length > 0) {
            inst.cb(
              [{ isIntersecting: true, target: inst.targets[0]! } as IntersectionObserverEntry],
              inst as unknown as IntersectionObserver,
            );
          }
        }
      });

      // Now let window.resize / DiffBodyView's ResizeObserver settle the mode to unified!
      act(() => {
        window.dispatchEvent(new Event("resize"));
        for (const inst of roInstances) {
          for (const t of inst.targets) {
            if (t.classList.contains("diff-card")) {
              inst.cb(
                [{ target: t, contentRect: { width: cardWidth } } as unknown as ResizeObserverEntry],
                inst as unknown as ResizeObserver,
              );
            }
          }
        }
      });
      expect(document.querySelector(".diff-card")?.getAttribute("data-diff-mode")).toBe("unified");

      await user.click(screen.getByRole("button", { name: "批准" }));
      expect(approveSpyB).not.toHaveBeenCalled();

      // Scroll to bottom -> Approve succeeds!
      scrolledToEnd = true;
      fireEvent.scroll(document.querySelector(".detail-scroll")!);
      await user.click(screen.getByRole("button", { name: "批准" }));
      expect(approveSpyB).toHaveBeenCalledTimes(1);
      secondRender.unmount();

      // --- Part C: Short unified diff fitting in one narrow screen unlocks Approve once settled ---
      roInstances.length = 0;
      ioInstances.length = 0;
      cardWidth = 480;
      viewportBottom = 520;
      splitSentinelBottom = 260;
      unifiedSentinelBottom = 420; // fits in 520 even after switching to unified!
      scrolledToEnd = false;

      const approveSpyC = vi.fn(async () => ({
        outcome: "approved" as const,
        detail: {
          memory_id: "mem-narrow-race",
          version_id: "v2",
          superseded_memory_id: null,
          supersede_declined: false,
        },
      }));
      const transportC = createFakeTransport({
        listPendingReviews: async () => ({ items: [upd], total: 1, next_cursor: null }),
        approve: approveSpyC,
      });
      const thirdRender = render(<App transport={transportC} />);
      await screen.findByRole("heading", { level: 2, name: "窄屏布局竞态校验" });
      expect(document.querySelector(".diff-card")?.getAttribute("data-diff-mode")).toBe("unified");

      // Without any manual scroll, Approve works immediately because settled unified diff fits!
      await user.click(screen.getByRole("button", { name: "批准" }));
      expect(approveSpyC).toHaveBeenCalledTimes(1);
      thirdRender.unmount();
    } finally {
      rectSpy.mockRestore();
      globalThis.ResizeObserver = origRO;
      globalThis.IntersectionObserver = origIO;
    }
  });

  it("Re-review #1 (§15.6.4): narrow switch while manually in unified or full waits for narrow-hint settling before marking seen", async () => {
    const makeUpd = (id: string, title: string, oldBody: string, newBody: string) =>
      makePendingItem({
        memory_id: id,
        head_version_id: `${id}-v2`,
        head_title: title,
        head_body: newBody,
        effective_version_id: `${id}-v1`,
        effective_basis: "human_approved",
        effective_detail: {
          version_id: `${id}-v1`,
          category: "decision",
          stance: "affirmed",
          title,
          body: oldBody,
          reason: "",
          recorded_at: Date.now() - 86_400_000,
          valid_from: null,
          valid_to: null,
          expires_at: null,
          content_hash: "88".repeat(32),
          evidence: [],
          hidden_chars: false,
        },
      });

    const upd1 = makeUpd("mem-nr-1", "窄屏第一条更新", "旧一", "新一");
    const upd2 = makeUpd(
      "mem-nr-2",
      "窄屏第二条更新",
      Array.from({ length: 8 }, (_, i) => `旧条 ${i + 1}`).join("\n"),
      Array.from({ length: 8 }, (_, i) => `新条 ${i + 1}`).join("\n"),
    );

    const origRect = Element.prototype.getBoundingClientRect;
    for (const manualModeLabel of ["上下对照", "改后全文"] as const) {
      let scrolledToEnd = false;
      const rectSpy = vi
        .spyOn(Element.prototype, "getBoundingClientRect")
        .mockImplementation(function (this: Element) {
          if (this.classList.contains("detail-scroll")) {
            return {
              top: 0,
              bottom: 500,
              left: 0,
              right: 520,
              width: 520,
              height: 500,
              x: 0,
              y: 0,
              toJSON: () => ({}),
            } as DOMRect;
          }
          if (this.classList.contains("diff-card")) {
            return {
              top: 80,
              bottom: 420,
              left: 0,
              right: 480,
              width: 480,
              height: 340,
              x: 0,
              y: 80,
              toJSON: () => ({}),
            } as DOMRect;
          }
          if (this.classList.contains("body-end-sentinel")) {
            // Before `.diff-narrow-hint` renders and wraps, sentinel fits inside 500px (480);
            // once `.diff-narrow-hint` is rendered on the narrow card, sentinel is pushed out (540)!
            const hasHint = document.querySelector(".diff-card .diff-narrow-hint") !== null;
            const bot = scrolledToEnd ? 470 : hasHint ? 540 : 480;
            return {
              top: bot - 1,
              bottom: bot,
              left: 0,
              right: 480,
              width: 480,
              height: 1,
              x: 0,
              y: bot - 1,
              toJSON: () => ({}),
            } as DOMRect;
          }
          return origRect.call(this);
        });

      try {
        const approveSpy = vi.fn(async () => ({
          outcome: "approved" as const,
          detail: {
            memory_id: "mem-nr-2",
            version_id: "mem-nr-2-v2",
            superseded_memory_id: null,
            supersede_declined: false,
          },
        }));
        const transport = createFakeTransport({
          listPendingReviews: async () => ({ items: [upd1, upd2], total: 2, next_cursor: null }),
          approve: approveSpy,
        });

        const user = userEvent.setup();
        const view = render(<App transport={transport} />);
        await screen.findByRole("heading", { level: 2, name: "窄屏第一条更新" });

        // Explicitly pick manual mode ("上下对照" or "改后全文") in the narrow window.
        await user.click(screen.getByRole("button", { name: manualModeLabel }));
        expect(document.querySelector(".diff-card .diff-narrow-hint")).not.toBeNull();

        // Switch to the second update (remounts DiffBodyView with tooNarrowForSplit=false initially!).
        await user.click(screen.getByRole("button", { name: /窄屏第二条更新/ }));
        await screen.findByRole("heading", { level: 2, name: "窄屏第二条更新" });
        expect(document.querySelector(".diff-card .diff-narrow-hint")).not.toBeNull();

        // Sentinel is now at 540 > 500 because the narrow hint pushed it down -> MUST NOT approve!
        await user.click(screen.getByRole("button", { name: "批准" }));
        expect(approveSpy).not.toHaveBeenCalled();
        expect(await screen.findByText("请先看完正文末尾后再批准。")).toBeInTheDocument();

        // Scrolling sentinel into view unlocks Approve.
        scrolledToEnd = true;
        fireEvent.scroll(document.querySelector(".detail-scroll")!);
        await user.click(screen.getByRole("button", { name: "批准" }));
        expect(approveSpy).toHaveBeenCalledTimes(1);

        view.unmount();
      } finally {
        rectSpy.mockRestore();
      }
    }
  });
});
