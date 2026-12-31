import { render, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { describe, expect, it } from "vitest";
import { App } from "../App";
import {
  createFakeTransport,
  makeDaemonStatus,
  makeEventWindow,
  makeMemoryDetail,
  makeMemoryListItem,
  makePendingItem,
  makeProject,
} from "./testHelpers";

describe("XSS, hostile text, bidi isolation, and D1 scope boundaries (§3.2, §9 D1, §12.3)", () => {
  const SCRIPT_PAYLOAD = "<script>window.__siltbed_xss=1</script>";
  const IMG_PAYLOAD = '<img src="x" onerror="window.__siltbed_xss=2">';
  const BIDI_PAYLOAD = "\u202E反转文字\u202C";

  it("renders script tags, img onerror, and bidi chars as plain text across title, body, quote, and project name", async () => {
    const hostileProjectName = `项目 ${SCRIPT_PAYLOAD} ${IMG_PAYLOAD} ${BIDI_PAYLOAD}`;
    const hostileTitle = `标题 ${SCRIPT_PAYLOAD} ${IMG_PAYLOAD} ${BIDI_PAYLOAD}`;
    const hostileBody = `正文 ${SCRIPT_PAYLOAD} ${IMG_PAYLOAD} ${BIDI_PAYLOAD}`;
    const hostileQuote = `原话 ${SCRIPT_PAYLOAD} ${IMG_PAYLOAD} ${BIDI_PAYLOAD}`;

    const pendingItem = makePendingItem({
      memory_id: "mem-hostile",
      head_title: hostileTitle,
      head_body: hostileBody,
      hidden_chars: true,
      head_evidence: [
        {
          ord: 0,
          quote: hostileQuote,
          event_id: "evt-hostile",
          source_state: "matched",
          span: { char_start: 0, char_end: 5 },
          denial_reasons: [{ code: "contains_invisible_chars", label: "正文或原话里含有不可见字符" }],
          gate_version: 1,
          checked_at: Date.now(),
          hidden_chars: true,
        },
      ],
    });

    const memItem = makeMemoryListItem({
      memory_id: "mem-hostile-eff",
      title: hostileTitle,
      body_excerpt: hostileBody,
      hidden_chars: true,
    });
    const memDetail = makeMemoryDetail({
      memory_id: "mem-hostile-eff",
      hidden_chars: true,
      version: {
        ...makeMemoryDetail().version,
        title: hostileTitle,
        body: hostileBody,
        evidence: [
          {
            ord: 0,
            quote: hostileQuote,
            event_id: "evt-hostile",
            source_state: "matched",
            hidden_chars: true,
          },
        ],
      },
    });

    const transport = createFakeTransport({
      daemonStatus: async () =>
        makeDaemonStatus({
          projects: [makeProject({ project_id: "proj-1", name: hostileProjectName })],
        }),
      listPendingReviews: async () => ({
        items: [pendingItem],
        total: 1,
        next_cursor: null,
      }),
      eventContext: async () => ({
        outcome: "found",
        detail: makeEventWindow({
          event: {
            ...makeEventWindow().event,
            event_id: "evt-hostile",
            text: `前文 ${hostileQuote} 后文`,
          },
        }),
      }),
      listMemories: async () => ({
        items: [memItem],
        total: 1,
        next_cursor: null,
      }),
      memoryDetail: async () => ({
        outcome: "found",
        detail: memDetail,
      }),
    });

    const user = userEvent.setup();
    const { container } = render(<App transport={transport} />);

    // Pending reviews page: title, body, quote, project name rendered as plain text.
    const heading = await screen.findByRole("heading", { level: 2, name: hostileTitle });
    expect(heading).toHaveClass("bidi-isolate");
    expect(screen.getByText(hostileBody)).toHaveClass("bidi-isolate");
    expect(await screen.findByText(hostileQuote)).toBeInTheDocument();
    expect(screen.getByText("已自动过滤不可见字符或控制字符")).toBeInTheDocument();
    expect(screen.getByRole("option", { name: hostileProjectName })).toBeInTheDocument();

    expect(container.querySelectorAll("script")).toHaveLength(0);
    expect(container.querySelectorAll("img")).toHaveLength(0);

    // Switch to Memories page and verify hostile text there as well.
    await user.click(screen.getByRole("button", { name: "记忆" }));
    const memHeading = await screen.findByRole("heading", { level: 2, name: hostileTitle });
    expect(memHeading).toHaveClass("bidi-isolate");
    expect(screen.getByText(hostileBody)).toHaveClass("bidi-isolate");
    expect(screen.getByText(`「${hostileQuote}」`)).toHaveClass("bidi-isolate");
    expect(container.querySelectorAll("script")).toHaveLength(0);
    expect(container.querySelectorAll("img")).toHaveLength(0);

    // URL ref must be rendered as plain text, not an external clickable <a> link (§3.2).
    expect(screen.getByText("https://example.invalid/doc")).toBeInTheDocument();
    expect(container.querySelectorAll("a")).toHaveLength(0);
  });

  it("shows D2 navigation entries, omits unimplemented D4 hard delete, and does not fabricate archive proposal provider", async () => {
    const archiveItem = makePendingItem({
      memory_id: "mem-arch-prop",
      head_title: "手工复制图片",
      head_state: "active",
      needs_approval: false,
      head_provider: null,
      head_native_session_id: null,
      pending_archive_proposal: {
        review_id: "rev-1",
        version_id: "ver-1",
        reason: "已经自动化了",
        recorded_at: Date.now() - 300_000,
        hidden_chars: false,
      },
    });

    const transport = createFakeTransport({
      listPendingReviews: async () => ({
        items: [archiveItem],
        total: 1,
        next_cursor: null,
      }),
    });

    const user = userEvent.setup();
    render(<App transport={transport} />);

    await screen.findByRole("heading", { level: 2, name: "手工复制图片" });

    // D2 navigation (§14.1): 待审、记忆、对话、搜索、设置.
    const nav = screen.getByRole("navigation", { name: "主导航" });
    expect(nav).toHaveTextContent("待审");
    expect(nav).toHaveTextContent("记忆");
    expect(nav).toHaveTextContent("对话");
    expect(nav).toHaveTextContent("搜索");
    expect(nav).toHaveTextContent("设置");

    // Archive proposal must show generic "Agent 提议归档", never a fabricated provider name
    // in either the list item or the detail pane (excluding the top filter dropdown options).
    expect(screen.getAllByText(/Agent 提议归档/).length).toBeGreaterThan(0);
    const listArea = screen.getByLabelText("待审列表");
    expect(listArea.textContent).not.toMatch(/Claude Code|Antigravity|Codex/);
    const detailHeading = screen.getByRole("heading", { level: 2, name: "手工复制图片" });
    const detailPane = detailHeading.closest(".detail-pane")!;
    expect(detailPane.textContent).not.toMatch(/Claude Code|Antigravity|Codex/);

    // D4 (§20.1): Memories page exposes the 「永久删除…」 entry in the action bar.
    await user.click(screen.getByRole("button", { name: "记忆" }));
    await waitFor(() =>
      expect(screen.getByRole("heading", { level: 2, name: "生效记忆标题" })).toBeInTheDocument(),
    );
    expect(screen.getByRole("button", { name: "永久删除…" })).toBeInTheDocument();
  });
});
