import { render, screen, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { describe, expect, it } from "vitest";
import { App } from "../App";
import { DiffBodyView } from "../components/DiffBodyView";
import { createMockPendingItems } from "../mock/mockData";
import { computeLineDiff, reconstructFromDiff } from "../utils/diff";
import { createFakeTransport, makePendingItem } from "./testHelpers";

describe("computeLineDiff & reconstructFromDiff (§12.6)", () => {
  it("pairs similar lines with Intl.Segmenter word highlights and leaves dissimilar lines whole-line", () => {
    const oldText = [
      "任务失败后重试，最多五次，之后停下并报错。",
      "旧方案：每周手工导入 CSV 到本地文件夹。",
    ].join("\n");
    const newText = [
      "任务失败后重试，最多三次，之后停下并报错。",
      "全新架构：改用事件流实时写入对象存储。",
    ].join("\n");

    const diff = computeLineDiff(oldText, newText);
    expect(diff.hasChanges).toBe(true);
    expect(diff.removedCount).toBe(2);
    expect(diff.addedCount).toBe(2);

    const lines = diff.blocks.flatMap((b) => b.lines);
    const rem0 = lines[0]!;
    const rem1 = lines[1]!;
    const add0 = lines[2]!;
    const add1 = lines[3]!;

    // First line pair is similar -> inline word diff highlights 五 / 三.
    expect(rem0.segments?.some((s) => s.kind === "removed" && s.text.includes("五"))).toBe(true);
    expect(add0.segments?.some((s) => s.kind === "added" && s.text.includes("三"))).toBe(true);

    // Second line pair is dissimilar -> no inline word segments (whole-line highlight).
    expect(rem1.segments).toBeUndefined();
    expect(add1.segments).toBeUndefined();

    expect(reconstructFromDiff(diff)).toEqual({ oldText, newText });
  });

  it("renders visible whitespace symbols for whitespace-only edits (spaces, tabs, trailing EOL)", () => {
    // Space count change
    const spaceDiff = computeLineDiff("导出命名：a b.csv", "导出命名：a  b.csv");
    const spaceLines = spaceDiff.blocks.flatMap((b) => b.lines);
    const spaceAdd = spaceLines.find((l) => l.kind === "added")!;
    expect(spaceAdd.whitespaceOnly).toBe(true);
    expect(spaceAdd.segments?.some((s) => s.kind === "added" && s.whitespace && s.text === "·")).toBe(
      true,
    );
    expect(reconstructFromDiff(spaceDiff)).toEqual({
      oldText: "导出命名：a b.csv",
      newText: "导出命名：a  b.csv",
    });

    // Tab vs space
    const tabDiff = computeLineDiff("col1\tcol2", "col1 col2");
    const tabLines = tabDiff.blocks.flatMap((b) => b.lines);
    expect(
      tabLines
        .find((l) => l.kind === "removed")!
        .segments?.some((s) => s.kind === "removed" && s.whitespace && s.text === "⇥"),
    ).toBe(true);
    expect(
      tabLines
        .find((l) => l.kind === "added")!
        .segments?.some((s) => s.kind === "added" && s.whitespace && s.text === "·"),
    ).toBe(true);
    expect(reconstructFromDiff(tabDiff)).toEqual({ oldText: "col1\tcol2", newText: "col1 col2" });

    // Trailing newline added
    const eolDiff = computeLineDiff("第一行\n第二行", "第一行\n第二行\n");
    const eolLines = eolDiff.blocks.flatMap((b) => b.lines);
    const eolAdd = eolLines.find((l) => l.kind === "added")!;
    expect(eolAdd.whitespaceOnly).toBe(true);
    expect(eolAdd.segments?.some((s) => s.kind === "added" && s.whitespace && s.text === "↵")).toBe(
      true,
    );
    expect(reconstructFromDiff(eolDiff)).toEqual({
      oldText: "第一行\n第二行",
      newText: "第一行\n第二行\n",
    });
  });

  it("folds only 100% identical unchanged lines outside +-3 context lines", () => {
    const base = Array.from({ length: 30 }, (_, i) => `第 ${i + 1} 行内容`);
    const updated = [...base];
    updated[15] = "第 16 行已修改";

    const diff = computeLineDiff(base.join("\n"), updated.join("\n"));
    const folds = diff.blocks.filter((b) => b.kind === "fold");
    expect(folds.length).toBe(2);
    // Lines 1..12 folded (12 lines before 3-line context 13..15), lines 20..30 folded (11 lines after 17..19).
    expect(folds[0]!.lines.length).toBe(12);
    expect(folds[1]!.lines.length).toBe(11);
    for (const fold of folds) {
      for (const line of fold.lines) {
        expect(line.kind).toBe("same");
      }
    }
    expect(reconstructFromDiff(diff)).toEqual({
      oldText: base.join("\n"),
      newText: updated.join("\n"),
    });
  });

  it("reconstructs exact oldText and newText across edge cases and 120 randomized inputs", () => {
    const edgeCases: Array<[string, string]> = [
      ["", ""],
      ["", "新增一行"],
      ["删除一行", ""],
      ["a", "a\n"],
      ["a\r\nb\r\n", "a\nb\n"],
      ["a\rb\r", "a\nc\r"],
      ["\n\n\n", "\n"],
      ["x\ny\nz", "x\nz"],
    ];

    for (const [oldText, newText] of edgeCases) {
      const diff = computeLineDiff(oldText, newText);
      expect(reconstructFromDiff(diff)).toEqual({ oldText, newText });
    }

    let seed = 0x12345678;
    const nextRand = () => {
      seed = (Math.imul(seed, 1664525) + 1013904223) >>> 0;
      return seed / 0x100000000;
    };
    const pool = [
      "相同行 A",
      "相同行 B",
      "规则：最多三次",
      "规则：最多五次",
      "  缩进空格  ",
      "\t制表符行",
      "",
      "line with English words",
      "line with updated words",
    ];
    const eols = ["\n", "\r\n", "\n", "\n"];

    for (let t = 0; t < 120; t++) {
      const oldLen = Math.floor(nextRand() * 40);
      const newLen = Math.floor(nextRand() * 40);
      const makeDoc = (n: number) => {
        let out = "";
        for (let i = 0; i < n; i++) {
          const line = pool[Math.floor(nextRand() * pool.length)]!;
          const eol = i === n - 1 && nextRand() < 0.5 ? "" : eols[Math.floor(nextRand() * eols.length)]!;
          out += line + eol;
        }
        return out;
      };
      const oldText = makeDoc(oldLen);
      const newText = makeDoc(newLen);
      const diff = computeLineDiff(oldText, newText);
      for (const block of diff.blocks) {
        if (block.kind === "fold") {
          expect(block.lines.every((l) => l.kind === "same")).toBe(true);
        }
      }
      expect(reconstructFromDiff(diff)).toEqual({ oldText, newText });
    }
  });

  it("finishes worst-case 16 KiB all-different and 10,000+ short-line diffs within 200ms with lossless reconstruction", () => {
    // 1. 16 KiB of all-different unique short lines (~8192 lines)
    const oldDisjoint = Array.from({ length: 4096 }, (_, i) => `o${i.toString(36)}\n`).join("");
    const newDisjoint = Array.from({ length: 4096 }, (_, i) => `n${i.toString(36)}\n`).join("");
    expect(new TextEncoder().encode(oldDisjoint).length).toBeGreaterThanOrEqual(16_000);

    // 2. 10,000+ short lines all-different (2 bytes per line -> ~20 KiB)
    const oldMany = Array.from({ length: 10_000 }, (_, i) => (i % 2 === 0 ? "a\n" : "b\n")).join("");
    const newMany = Array.from({ length: 10_000 }, (_, i) => (i % 2 === 0 ? "c\n" : "d\n")).join("");

    // 3. Adversarial shuffled ~4000 unique lines (~16 KiB, every line exists on both sides)
    const arr = Array.from({ length: 3800 }, (_, i) => `${i.toString(36)}\n`);
    const oldShuffled = arr.join("");
    const newShuffled = arr.map((_, i) => arr[(i * 2654435761) % arr.length]!).join("");

    // 4. 16 KiB similar single-line pair exceeding inline word-diff budget (falls back to whole-line highlight)
    const oldSingle = `${"甲乙丙丁戊己庚辛".repeat(650)}旧版结尾`;
    const newSingle = `${"甲乙丙丁戊己庚辛".repeat(650)}新版结尾`;

    const cases: Array<[string, string, string]> = [
      ["16KiB disjoint", oldDisjoint, newDisjoint],
      ["10000 short lines", oldMany, newMany],
      ["16KiB shuffled", oldShuffled, newShuffled],
      ["16KiB single-line inline budget", oldSingle, newSingle],
    ];

    for (const [_name, a, b] of cases) {
      const t0 = performance.now();
      const diff = computeLineDiff(a, b);
      const elapsed = performance.now() - t0;

      expect(elapsed).toBeLessThan(200);
      expect(diff.hasChanges).toBe(true);
      expect(reconstructFromDiff(diff)).toEqual({ oldText: a, newText: b });
    }

    // Inline budget exceeded falls back to whole-line highlight, not side-by-side.
    const singleDiff = computeLineDiff(oldSingle, newSingle);
    expect(singleDiff.inlineBudgetExceeded).toBe(true);
    expect(singleDiff.removedCount).toBe(1);
    expect(singleDiff.addedCount).toBe(1);
    expect(singleDiff.blocks.flatMap((b) => b.lines).every((l) => l.segments === undefined)).toBe(
      true,
    );
  });

  it("verifies mock long update fixture exceeds 4000 characters with concise hunks", () => {
    const longItem = createMockPendingItems().find(
      (it) => it.memory_id === "mem-pending-long-update",
    );
    expect(longItem).toBeDefined();
    expect(longItem!.effective_detail).not.toBeNull();
    expect(longItem!.effective_detail!.body.length).toBeGreaterThan(4000);
    expect(longItem!.head_body.length).toBeGreaterThan(4000);

    const diff = computeLineDiff(longItem!.effective_detail!.body, longItem!.head_body);
    expect(diff.hasChanges).toBe(true);
    expect(diff.removedCount).toBe(3);
    expect(diff.addedCount).toBe(5);
    expect(diff.blocks.filter((b) => b.kind === "fold").length).toBeGreaterThanOrEqual(3);
    expect(reconstructFromDiff(diff)).toEqual({
      oldText: longItem!.effective_detail!.body,
      newText: longItem!.head_body,
    });
  });
});

describe("DiffBodyView component (§12.6)", () => {
  it("displays stats, +/- signs, sr-only labels, raw Markdown diff, fold expansion, and full Markdown toggle", async () => {
    const linesOld = Array.from({ length: 24 }, (_, i) => `第 ${i + 1} 行：保留内容`);
    linesOld[11] = "第 12 行：**最多重试五次**";
    const linesNew = [...linesOld];
    linesNew[11] = "第 12 行：**最多重试三次**";
    linesNew.splice(12, 0, "新增第 13 行：超时立即报错");

    const user = userEvent.setup();
    const { container } = render(
      <DiffBodyView
        oldBody={linesOld.join("\n")}
        newBody={linesNew.join("\n")}
        oldCaption="12 月 7 日生效的版本"
      />,
    );

    // Top stats & caption
    expect(container.querySelector(".diff-summary")?.textContent).toBe("删 1 行，增 2 行");
    expect(screen.getByText(/12 月 7 日生效的版本/)).toBeInTheDocument();

    // Diff compares raw text (not rendered Markdown), shows -/+ and screen-reader labels.
    expect(container.querySelector(".diff-sbs-cell-del .diff-sign")?.textContent).toBe("-");
    expect(container.querySelector(".diff-sbs-cell-add .diff-sign")?.textContent).toBe("+");
    expect(container.querySelector(".diff-sbs-cell-del .sr-only")?.textContent).toBe("删除：");
    expect(container.querySelector(".diff-sbs-cell-add .sr-only")?.textContent).toBe("新增：");
    expect(container.querySelector(".diff-body strong")).toBeNull();
    expect(container.querySelector(".diff-body")?.textContent).toContain("**最多重试");
    expect(container.querySelector("del.diff-word-del")?.textContent).toContain("五");
    expect(container.querySelector("ins.diff-word-add")?.textContent).toContain("三");

    // Context folds appear; clicking one expands only that fold; clicking 全部展开 expands the rest.
    const foldBtns = screen.getAllByRole("button", { name: /展开未改动的 \d+ 行/ });
    expect(foldBtns).toHaveLength(2);
    expect(screen.queryByText("第 1 行：保留内容")).toBeNull();

    await user.click(foldBtns[0]!);
    expect(screen.getAllByText("第 1 行：保留内容").length).toBeGreaterThan(0);
    expect(screen.queryByText("第 24 行：保留内容")).toBeNull();

    await user.click(screen.getByRole("button", { name: "全部展开" }));
    expect(screen.getAllByText("第 24 行：保留内容").length).toBeGreaterThan(0);

    // Switch to 改后全文 -> renders Markdown, offers 原文 toggle.
    await user.click(screen.getByRole("button", { name: "改后全文" }));
    expect(container.querySelector(".diff-full-body strong")?.textContent).toBe("最多重试三次");
    expect(container.querySelectorAll("a[href], img, [style]")).toHaveLength(0);

    const rawBtn = screen.getByRole("button", { name: "原文" });
    await user.click(rawBtn);
    expect(container.querySelector(".diff-full-body strong")).toBeNull();
    expect(container.querySelector(".diff-full-body")?.textContent).toContain("**最多重试三次**");
  });

  it("shows '正文没有变化' and directly renders Markdown full text when oldBody === newBody", async () => {
    const user = userEvent.setup();
    const { container } = render(
      <DiffBodyView oldBody="**完全相同的正文**" newBody="**完全相同的正文**" />,
    );

    expect(screen.getByText("正文没有变化")).toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "改动" })).toBeNull();
    expect(container.querySelector("strong")?.textContent).toBe("完全相同的正文");

    await user.click(screen.getByRole("button", { name: "原文" }));
    expect(container.querySelector("strong")).toBeNull();
    expect(container.textContent).toContain("**完全相同的正文**");
  });

  it("keeps DiffBodyView display mode across pending update items while resetting raw toggle (§15.3)", async () => {
    const upd1 = makePendingItem({
      memory_id: "mem-u1",
      head_version_id: "v2",
      head_title: "更新一",
      head_body: "新版一 **加粗**",
      effective_version_id: "v1",
      effective_basis: "human_approved",
      effective_detail: {
        version_id: "v1",
        category: "decision",
        stance: "affirmed",
        title: "更新一",
        body: "旧版一 **加粗**",
        reason: "",
        recorded_at: Date.now() - 86_400_000,
        valid_from: null,
        valid_to: null,
        expires_at: null,
        content_hash: "22".repeat(32),
        evidence: [],
        hidden_chars: false,
      },
    });
    const upd2 = makePendingItem({
      memory_id: "mem-u2",
      head_version_id: "v4",
      head_title: "更新二",
      head_body: "新版二",
      effective_version_id: "v3",
      effective_basis: "human_approved",
      effective_detail: {
        version_id: "v3",
        category: "decision",
        stance: "affirmed",
        title: "更新二",
        body: "旧版二",
        reason: "",
        recorded_at: Date.now() - 86_400_000,
        valid_from: null,
        valid_to: null,
        expires_at: null,
        content_hash: "33".repeat(32),
        evidence: [],
        hidden_chars: false,
      },
    });

    const transport = createFakeTransport({
      listPendingReviews: async () => ({ items: [upd1, upd2], total: 2, next_cursor: null }),
    });

    const user = userEvent.setup();
    render(<App transport={transport} />);
    await screen.findByRole("heading", { level: 2, name: "更新一" });

    await user.click(screen.getByRole("button", { name: "改后全文" }));
    expect(screen.getByRole("button", { name: "改后全文" })).toHaveAttribute("aria-pressed", "true");
    await user.click(screen.getByRole("button", { name: "原文" }));
    expect(screen.getByRole("button", { name: "原文" })).toHaveAttribute("aria-pressed", "true");

    await user.click(screen.getByRole("button", { name: /更新二/ }));
    await screen.findByRole("heading", { level: 2, name: "更新二" });
    const diffCard = screen.getByRole("button", { name: "改后全文" }).closest(".diff-card") as HTMLElement;
    expect(within(diffCard).getByRole("button", { name: "改后全文" })).toHaveAttribute(
      "aria-pressed",
      "true",
    );
    // Raw toggle inside 改后全文 resets per item (§12.6), while display mode persists (§15.3).
    expect(within(diffCard).getByRole("button", { name: "原文" })).toHaveAttribute(
      "aria-pressed",
      "false",
    );
  });
});
