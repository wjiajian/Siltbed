import { fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { describe, expect, it, vi } from "vitest";
import { App } from "../App";
import { MarkdownView } from "../components/MarkdownView";
import { createMockPendingItems } from "../mock/mockData";
import { collectAstText, extractAlphaNum, parseSafeMarkdown } from "../utils/markdown";
import {
  createFakeTransport,
  makeEventWindow,
  makeMemoryDetail,
  makeMemoryListItem,
  makePendingItem,
} from "./testHelpers";

function assertDomSecurityHygiene(container: HTMLElement): void {
  expect(container.querySelectorAll("a[href]")).toHaveLength(0);
  expect(container.querySelectorAll("a")).toHaveLength(0);
  expect(container.querySelectorAll("img")).toHaveLength(0);
  expect(container.querySelectorAll("script")).toHaveLength(0);
  expect(container.querySelectorAll("[style]")).toHaveLength(0);
}

function visibleContentAlphaNum(container: HTMLElement): string {
  const clone = container.cloneNode(true) as HTMLElement;
  for (const chrome of clone.querySelectorAll(".md-image-prefix, .md-fallback-notice")) {
    chrome.remove();
  }
  return extractAlphaNum(clone.textContent ?? "");
}

describe("MarkdownView & parseSafeMarkdown (§12.6)", () => {
  it("renders all supported Markdown elements without HTML strings, page heading pollution, or inline styles", () => {
    const sample = [
      "# 一级标题",
      "## 二级标题",
      "### 三级标题",
      "",
      "普通段落含**加粗**、*斜体*、~~删除线~~和 `inline_code`。",
      "第二行验证单个换行保留。",
      "",
      "> 引用第一行",
      "> 引用第二行",
      "",
      "- 无序项一",
      "  - 子项一",
      "- 无序项二",
      "",
      "3. 第三步",
      "4. 第四步",
      "10. 第十步",
      "",
      "| 列左 | 列中 | 列右 |",
      "| :--- | :---: | ---: |",
      "| A1 | B1 | C1 |",
      "",
      "```ts",
      "const count = 42;",
      "```",
      "",
      "---",
      "",
      '链接：[文档](https://example.invalid/doc "配置指南") 与 ![结构图](https://example.invalid/arch.png "架构图")。',
    ].join("\n");

    const { container } = render(<MarkdownView content={sample} />);

    assertDomSecurityHygiene(container);
    // Markdown headings must NEVER enter page heading hierarchy (h1-h6 or role="heading").
    expect(container.querySelectorAll("h1, h2, h3, h4, h5, h6")).toHaveLength(0);
    expect(screen.queryByRole("heading")).toBeNull();
    expect(container.querySelector(".md-h1")?.textContent).toBe("一级标题");
    expect(container.querySelector(".md-h2")?.textContent).toBe("二级标题");
    expect(container.querySelector(".md-h3")?.textContent).toBe("三级标题");

    // Inline formatting and single line break.
    expect(container.querySelector("strong")?.textContent).toBe("加粗");
    expect(container.querySelector("em")?.textContent).toBe("斜体");
    expect(container.querySelector("s")?.textContent).toBe("删除线");
    expect(container.querySelector("code.md-code-inline")?.textContent).toBe("inline_code");
    expect(container.querySelectorAll("br").length).toBeGreaterThanOrEqual(2);

    // Blockquote, lists, ordered numbers preserved from source, table alignment via CSS classes.
    expect(container.querySelector("blockquote.md-blockquote")).not.toBeNull();
    expect(container.querySelector(".md-list-scroll ul.md-ul")).not.toBeNull();
    const markers = Array.from(container.querySelectorAll(".md-ol-marker")).map((el) => el.textContent);
    expect(markers).toEqual(["3.", "4.", "10."]);

    expect(container.querySelector(".md-table-scroll table.md-table")).not.toBeNull();
    expect(container.querySelector("th.md-align-left")).not.toBeNull();
    expect(container.querySelector("th.md-align-center")).not.toBeNull();
    expect(container.querySelector("th.md-align-right")).not.toBeNull();

    // Code block language written out explicitly.
    expect(container.querySelector(".md-code-lang")?.textContent).toBe("ts");
    expect(container.querySelector("pre.md-pre code")?.textContent).toBe("const count = 42;");

    // Horizontal rule.
    expect(container.querySelector("hr.md-hr")).not.toBeNull();

    // Non-clickable link with verbatim URL + title, non-loading image with prefix + alt + URL + title.
    expect(container.querySelector(".md-link")?.textContent).toBe(
      "文档（https://example.invalid/doc · 配置指南）",
    );
    expect(container.querySelector(".md-image")?.textContent).toBe(
      "图片：结构图（https://example.invalid/arch.png · 架构图）",
    );

    // Full alnum preservation check on rendered DOM.
    expect(visibleContentAlphaNum(container)).toBe(extractAlphaNum(sample));
  });

  it("handles every malicious and edge-case payload safely (§12.6 测试)", () => {
    // 1. <script>
    {
      const src = "前文 <script>alert(1)</script> 后文";
      const { container, unmount } = render(<MarkdownView content={src} />);
      assertDomSecurityHygiene(container);
      expect(container.textContent).toContain("<script>alert(1)</script>");
      expect(visibleContentAlphaNum(container)).toBe(extractAlphaNum(src));
      unmount();
    }

    // 2. <img onerror>
    {
      const src = '测试 <img src="x" onerror="alert(1)"> 文本';
      const { container, unmount } = render(<MarkdownView content={src} />);
      assertDomSecurityHygiene(container);
      expect(container.textContent).toContain('<img src="x" onerror="alert(1)">');
      expect(visibleContentAlphaNum(container)).toBe(extractAlphaNum(src));
      unmount();
    }

    // 3. javascript: link & image
    {
      const src = "请看 [点我](javascript:alert(1)) 和 ![图](javascript:alert(2))";
      const { container, unmount } = render(<MarkdownView content={src} />);
      assertDomSecurityHygiene(container);
      expect(container.textContent).toContain("[点我](javascript:alert(1))");
      expect(container.textContent).toContain("![图](javascript:alert(2))");
      expect(visibleContentAlphaNum(container)).toBe(extractAlphaNum(src));
      unmount();
    }

    // 4. HTML entities disabled (&#8203; stays literal, never invisible U+200B)
    {
      const src = "实体检查：&#8203; &#x200b; &amp; &nbsp; 结束";
      const { container, unmount } = render(<MarkdownView content={src} />);
      assertDomSecurityHygiene(container);
      expect(container.textContent).toContain("&#8203;");
      expect(container.textContent).toContain("&#x200b;");
      expect(container.textContent).toContain("&amp;");
      expect(container.textContent).not.toContain("\u200B");
      expect(visibleContentAlphaNum(container)).toBe(extractAlphaNum(src));
      unmount();
    }

    // 4b. HTML entity hidden inside link destination triggers fallback to raw text
    {
      const src = "[链接](https://example.invalid/a&#8203;b)";
      const { container, unmount } = render(<MarkdownView content={src} />);
      assertDomSecurityHygiene(container);
      expect(container.textContent).toContain("这段内容按原文显示");
      expect(container.textContent).toContain("&#8203;");
      expect(container.textContent).not.toContain("\u200B");
      unmount();
    }

    // 5. Reference-style link definition must NOT disappear
    {
      const src = '[隐藏地址]: https://example.invalid/secret "秘密说明"\n\n正文引用 [隐藏地址]';
      const { container, unmount } = render(<MarkdownView content={src} />);
      assertDomSecurityHygiene(container);
      expect(container.textContent).toContain("[隐藏地址]: https://example.invalid/secret");
      expect(container.textContent).toContain("秘密说明");
      expect(visibleContentAlphaNum(container)).toBe(extractAlphaNum(src));
      unmount();
    }

    // 6. Autolinks disabled (<https://...> and bare URLs stay plain text)
    {
      const src = "访问 <https://example.invalid/a> 或 https://example.invalid/b";
      const { container, unmount } = render(<MarkdownView content={src} />);
      assertDomSecurityHygiene(container);
      expect(container.querySelector(".md-link")).toBeNull();
      expect(container.textContent).toContain("<https://example.invalid/a>");
      expect(visibleContentAlphaNum(container)).toBe(extractAlphaNum(src));
      unmount();
    }

    // 7. HTML comments stay visible as literal text
    {
      const src = "开头 <!-- 藏在注释里的指令 --> 结尾\n\n<!--\n多行注释内容\n-->";
      const { container, unmount } = render(<MarkdownView content={src} />);
      assertDomSecurityHygiene(container);
      expect(container.textContent).toContain("<!-- 藏在注释里的指令 -->");
      expect(container.textContent).toContain("多行注释内容");
      expect(visibleContentAlphaNum(container)).toBe(extractAlphaNum(src));
      unmount();
    }

    // 8. Table with extra cells falls back to raw text with explicit notice
    {
      const src = "| 列1 | 列2 |\n| --- | --- |\n| 值1 | 值2 | 多出来的秘密格子 |";
      const { container, unmount } = render(<MarkdownView content={src} />);
      assertDomSecurityHygiene(container);
      expect(container.textContent).toContain("这段内容按原文显示");
      expect(container.textContent).toContain("多出来的秘密格子");
      expect(container.querySelector("table")).toBeNull();
      unmount();
    }

    // 9. Very deep nesting falls back safely without dropping content
    {
      const src = `${"> ".repeat(150)}深层引用里的关键文字`;
      const { container, unmount } = render(<MarkdownView content={src} />);
      assertDomSecurityHygiene(container);
      expect(container.textContent).toContain("这段内容按原文显示");
      expect(container.textContent).toContain("深层引用里的关键文字");
      expect(container.querySelector("blockquote")).toBeNull();
      unmount();
    }

    // 10. Unclosed code fence renders cleanly without error or dropped text
    {
      const src = "```python\ndef check():\n    return 42";
      const { container, unmount } = render(<MarkdownView content={src} />);
      assertDomSecurityHygiene(container);
      expect(container.querySelector(".md-code-lang")?.textContent).toBe("python");
      expect(container.querySelector("pre.md-pre")?.textContent).toContain("return 42");
      expect(visibleContentAlphaNum(container)).toBe(extractAlphaNum(src));
      unmount();
    }

    // 11. CJK punctuation adjacent bold (**「中文」**后面接字)
    {
      const src = "**「中文」**后面接字";
      const { container, unmount } = render(<MarkdownView content={src} />);
      assertDomSecurityHygiene(container);
      expect(container.querySelector("strong")?.textContent).toBe("「中文」");
      expect(container.textContent).toBe("「中文」后面接字");
      expect(visibleContentAlphaNum(container)).toBe(extractAlphaNum(src));
      unmount();
    }

    // 12. Bidirectional text stays isolated and intact
    {
      const src = "前缀 \u202E反转文字\u202C 后缀";
      const { container, unmount } = render(<MarkdownView content={src} />);
      assertDomSecurityHygiene(container);
      expect(container.querySelector(".bidi-isolate")).not.toBeNull();
      expect(container.textContent).toContain("\u202E反转文字\u202C");
      expect(visibleContentAlphaNum(container)).toBe(extractAlphaNum(src));
      unmount();
    }

    // 13. Unicode URL preserved verbatim (no punycode/percent mangling)
    {
      const src = "[中文路径](https://例子.测试/文档?x=1)";
      const { container, unmount } = render(<MarkdownView content={src} />);
      assertDomSecurityHygiene(container);
      expect(container.textContent).toBe("中文路径（https://例子.测试/文档?x=1）");
      expect(visibleContentAlphaNum(container)).toBe(extractAlphaNum(src));
      unmount();
    }

    // 14. Parser exception triggers fallback to raw text
    {
      const doc = parseSafeMarkdown("重要正文内容", () => {
        throw new Error("simulated parser failure");
      });
      expect(doc).toEqual({ fallback: true, rawText: "重要正文内容" });
    }
  });

  it("holds the alnum preservation invariant across 250 deterministically randomized Markdown snippets", () => {
    let seed = 0x5f3759df;
    const nextRand = () => {
      seed = (Math.imul(seed, 1664525) + 1013904223) >>> 0;
      return seed / 0x100000000;
    };
    const pick = <T,>(arr: readonly T[]): T => arr[Math.floor(nextRand() * arr.length)]!;

    const fragments = [
      "普通中文内容123",
      "**「加粗」**接字",
      "*斜体文本*",
      "~~删除文字~~",
      "`code_99`",
      "[链接文字](https://example.invalid/p1)",
      '[带标题](https://example.invalid/p2 "说明A")',
      "![图注](https://example.invalid/i1.png)",
      "[危险](javascript:alert(1))",
      "[定义]: https://example.invalid/ref",
      "<!-- 注释内容 -->",
      "<script>x=1</script>",
      "&#8203;实体",
      "# 标题Alpha",
      "## 标题Beta",
      "> 引用行Gamma",
      "- 列表项Delta",
      "7. 编号项Epsilon",
      "03. 补零编号Zeta",
      "---",
      "```js\nconst v = 1;\n```",
      "```rust\nfn unclosed()",
      "| A | B |\n| - | - |\n| 1 | 2 |",
      "| A | B |\n| - | - |\n| 1 | 2 | extra3 |",
      "> > > 嵌套引用",
      "\u202E双向\u202C文字",
      "\\",
      "**",
      "__",
      "\n",
      "\n\n",
      " ",
    ];

    for (let i = 0; i < 250; i++) {
      const count = 2 + Math.floor(nextRand() * 10);
      const parts: string[] = [];
      for (let k = 0; k < count; k++) {
        parts.push(pick(fragments));
      }
      const src = parts.join(pick(["", " ", "\n", "\n\n"]));
      const doc = parseSafeMarkdown(src);

      if (doc.fallback) {
        expect(doc.rawText).toBe(src);
      } else {
        expect(extractAlphaNum(collectAstText(doc.nodes))).toBe(extractAlphaNum(src));
      }

      if (i < 25) {
        const { container, unmount } = render(<MarkdownView content={src} />);
        assertDomSecurityHygiene(container);
        expect(visibleContentAlphaNum(container)).toBe(extractAlphaNum(src));
        unmount();
      }
    }
  });

  it("renders mock markdown proposal cleanly with zero forbidden DOM nodes", () => {
    const mockMd = createMockPendingItems().find((it) => it.memory_id === "mem-pending-markdown");
    expect(mockMd).toBeDefined();
    const doc = parseSafeMarkdown(mockMd!.head_body);
    expect(doc.fallback).toBe(false);
    const { container } = render(<MarkdownView content={mockMd!.head_body} />);
    assertDomSecurityHygiene(container);
    expect(container.querySelectorAll("h1, h2, h3, h4, h5, h6")).toHaveLength(0);
    expect(visibleContentAlphaNum(container)).toBe(extractAlphaNum(mockMd!.head_body));
  });
});

describe("Markdown integration in PendingReviewsPage and MemoriesPage (§12.6)", () => {
  it("supports raw toggle on pending body and supersede target, resets on item switch, and keeps non-body fields raw", async () => {
    const item1 = makePendingItem({
      memory_id: "mem-md-1",
      head_title: "**标题不渲染**",
      head_body: "## 正文小节\n\n**加粗内容**与 [文档](https://example.invalid/a)",
      head_reason: "**理由不渲染**",
      head_supersedes_memory_id: "mem-target-1",
      pending_supersede: {
        memory_id: "mem-target-1",
        head_version_id: "ver-t1",
        effective_version_id: "ver-t1",
        effective_basis: "human_approved",
        is_pinned: false,
        superseded_by: null,
      },
      head_evidence: [
        {
          ord: 0,
          quote: "**原话不渲染**",
          event_id: "evt-md-1",
          source_state: "matched",
          span: { char_start: 0, char_end: 8 },
          denial_reasons: [{ code: "body_does_not_match_quote", label: "正文和你的原话不完全一样" }],
          gate_version: 1,
          checked_at: Date.now(),
          hidden_chars: false,
        },
      ],
    });
    const item2 = makePendingItem({
      memory_id: "mem-md-2",
      head_title: "第二条待审",
      head_body: "**第二条加粗**",
    });

    const transport = createFakeTransport({
      listPendingReviews: async () => ({
        items: [item1, item2],
        total: 2,
        next_cursor: null,
      }),
      memoryDetail: async () => ({
        outcome: "found",
        detail: makeMemoryDetail({
          memory_id: "mem-target-1",
          head_version_id: "ver-t1",
          effective_version_id: "ver-t1",
          version: {
            ...makeMemoryDetail().version,
            version_id: "ver-t1",
            title: "旧目标标题",
            body: "**旧目标加粗正文**",
          },
        }),
      }),
      eventContext: async () => ({
        outcome: "found",
        detail: makeEventWindow({
          event: {
            ...makeEventWindow().event,
            event_id: "evt-md-1",
            text: "对话里的 **原话不渲染** 内容",
          },
        }),
      }),
    });

    const user = userEvent.setup();
    const { container } = render(<App transport={transport} />);

    // Title, reason, quote, transcript stay raw (** visible, not <strong>).
    const h2 = await screen.findByRole("heading", { level: 2, name: "**标题不渲染**" });
    expect(h2.querySelector("strong")).toBeNull();
    expect(screen.getByText("**理由不渲染**")).toBeInTheDocument();
    await screen.findByText("**原话不渲染**");

    // Main body and supersede target body render Markdown by default.
    const bodyCard = container.querySelector(".body-card") as HTMLElement;
    expect(bodyCard.querySelector("strong")?.textContent).toBe("加粗内容");
    expect(bodyCard.querySelector(".md-h2")?.textContent).toBe("正文小节");
    expect(bodyCard.querySelector("a")).toBeNull();

    await waitFor(() => {
      const supCard = container.querySelector(".body-card-muted") as HTMLElement;
      expect(supCard?.querySelector("strong")?.textContent).toBe("旧目标加粗正文");
    });

    // Toggle main body to raw.
    const bodyRawBtn = within(bodyCard).getByRole("button", { name: "原文" });
    expect(bodyRawBtn).toHaveAttribute("aria-pressed", "false");
    await user.click(bodyRawBtn);
    expect(bodyRawBtn).toHaveAttribute("aria-pressed", "true");
    expect(bodyCard.querySelector("strong")).toBeNull();
    expect(bodyCard.textContent).toContain("**加粗内容**");

    // Toggle supersede body to raw independently.
    const supCard = container.querySelector(".body-card-muted") as HTMLElement;
    const supRawBtn = within(supCard).getByRole("button", { name: "原文" });
    await user.click(supRawBtn);
    expect(supCard.querySelector("strong")).toBeNull();
    expect(supCard.textContent).toContain("**旧目标加粗正文**");

    // Switch to item2 -> raw toggle resets back to Markdown rendering!
    await user.click(screen.getByRole("button", { name: /第二条待审/ }));
    await screen.findByRole("heading", { level: 2, name: "第二条待审" });
    const nextBodyCard = container.querySelector(".body-card") as HTMLElement;
    expect(within(nextBodyCard).getByRole("button", { name: "原文" })).toHaveAttribute(
      "aria-pressed",
      "false",
    );
    expect(nextBodyCard.querySelector("strong")?.textContent).toBe("第二条加粗");
    assertDomSecurityHygiene(container);
  });

  it("preserves full-body-seen state across Markdown/raw toggle for batch selection", async () => {
    const longItem = makePendingItem({
      memory_id: "mem-seen-toggle",
      head_version_id: "ver-st-1",
      head_title: "需要滑到底的新记忆",
      head_body: Array.from({ length: 30 }, (_, i) => `- **要点 ${i + 1}**：说明内容`).join("\n"),
    });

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
      await screen.findByRole("heading", { level: 2, name: "需要滑到底的新记忆" });
      await user.click(screen.getByRole("button", { name: "多选" }));

      const checkbox = screen.getByRole("checkbox", { name: /需要滑到底的新记忆/ });
      expect(checkbox).toBeDisabled();

      // Scroll to bottom -> marked seen.
      scrolledToBottom = true;
      fireEvent.scroll(container.querySelector(".detail-scroll")!);
      await waitFor(() => expect(checkbox).not.toBeDisabled());

      // Switch to raw mode and move sentinel below fold again -> MUST NOT clear seen record!
      scrolledToBottom = false;
      await user.click(screen.getByRole("button", { name: "原文" }));
      expect(checkbox).not.toBeDisabled();
    } finally {
      spy.mockRestore();
    }
  });

  it("renders MemoriesPage body with Markdown, supports raw toggle, and resets on switching memories", async () => {
    const m1 = makeMemoryListItem({ memory_id: "m-md-1", version_id: "v1", title: "记忆甲" });
    const m2 = makeMemoryListItem({ memory_id: "m-md-2", version_id: "v2", title: "记忆乙" });

    const transport = createFakeTransport({
      listMemories: async () => ({ items: [m1, m2], total: 2, next_cursor: null }),
      memoryDetail: async ({ memory_id }) => ({
        outcome: "found",
        detail: makeMemoryDetail({
          memory_id,
          version: {
            ...makeMemoryDetail().version,
            version_id: memory_id === "m-md-1" ? "v1" : "v2",
            title: memory_id === "m-md-1" ? "记忆甲" : "记忆乙",
            body: memory_id === "m-md-1" ? "**甲的重点**" : "**乙的重点**",
          },
        }),
      }),
    });

    const user = userEvent.setup();
    const { container } = render(<App transport={transport} initialOptions={{ initialPage: "memories" }} />);

    await screen.findByRole("heading", { level: 2, name: "记忆甲" });
    const bodyCard = container.querySelector(".body-card") as HTMLElement;
    expect(bodyCard.querySelector("strong")?.textContent).toBe("甲的重点");

    await user.click(within(bodyCard).getByRole("button", { name: "原文" }));
    expect(bodyCard.querySelector("strong")).toBeNull();
    expect(bodyCard.textContent).toContain("**甲的重点**");

    await user.click(screen.getByRole("button", { name: /记忆乙/ }));
    await screen.findByRole("heading", { level: 2, name: "记忆乙" });
    const bodyCard2 = container.querySelector(".body-card") as HTMLElement;
    expect(within(bodyCard2).getByRole("button", { name: "原文" })).toHaveAttribute(
      "aria-pressed",
      "false",
    );
    expect(bodyCard2.querySelector("strong")?.textContent).toBe("乙的重点");
  });

  it("keeps conflict latest body in InlineEditor as raw text (not rendered Markdown)", async () => {
    const item = makePendingItem({ memory_id: "mem-conf-raw", head_title: "冲突测试" });
    const transport = createFakeTransport({
      listPendingReviews: async () => ({ items: [item], total: 1, next_cursor: null }),
      editAndApprove: async () => ({
        outcome: "version_conflict",
        detail: { memory_id: "mem-conf-raw", head_version_id: "ver-2" },
      }),
      memoryDetail: async () => ({
        outcome: "found",
        detail: makeMemoryDetail({
          memory_id: "mem-conf-raw",
          head_version_id: "ver-2",
          version: {
            ...makeMemoryDetail().version,
            version_id: "ver-2",
            body: "**冲突最新正文应原样显示**",
          },
        }),
      }),
    });

    const user = userEvent.setup();
    render(<App transport={transport} />);
    await screen.findByRole("heading", { level: 2, name: "冲突测试" });
    await user.click(screen.getByRole("button", { name: "改后批准" }));
    await user.type(screen.getByLabelText("正文"), "补充");
    await user.click(screen.getByRole("button", { name: "保存并批准" }));

    const conflictBody = await screen.findByText("**冲突最新正文应原样显示**");
    expect(conflictBody.querySelector("strong")).toBeNull();
  });
});
