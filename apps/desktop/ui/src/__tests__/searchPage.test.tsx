import { act, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { describe, expect, it, vi } from "vitest";
import { App } from "../App";
import type { SearchInput, SearchResultView } from "../bindings";
import {
  createFakeTransport,
  makeAccessPolicy,
  makeMemoryDetail,
  makeMemoryListItem,
  makePendingItem,
  makePresence,
} from "./testHelpers";

function makeSearchResult(overrides: Partial<SearchResultView> = {}): SearchResultView {
  return {
    hits: [
      {
        kind: "memory",
        detail: {
          memory_id: "mem-s-1",
          version_id: "ver-s-1",
          scope: "project",
          project_id: "proj-1",
          title: "导出文件统一用 UTF-8",
          category: "preference",
          stance: "affirmed",
          lifecycle: "durable",
          head_state: "proposed",
          effective_basis: null,
          pinned: false,
          archived: false,
          superseded_by: null,
          recorded_at: Date.now() - 60_000,
          snippet: "🚀 导出文件统一用 UTF-8 编码。",
          // Rust char offsets: 0:'🚀' 1:' ' 2:'导' 3:'出' 4:'文' 5:'件' 6:'统' 7:'一' 8:'用' 9:' ' 10:'U'..14:'8'
          highlights: [
            { char_start: 2, char_end: 4 },
            { char_start: 10, char_end: 15 },
          ],
          destination: "pending_reviews",
          hidden_chars: false,
        },
      },
      {
        kind: "event",
        detail: {
          event_id: "evt-hit-1",
          sessions: [
            {
              session_id: "silt-ses-hit",
              provider: "claude_code",
              native_session_id: "ses-hit",
              project_id: "proj-1",
              ordinal: 0,
              session_title: "给报表加导出按钮",
              session_title_source: "native",
              hidden_chars: false,
            },
          ],
          role: "user",
          author_kind: "human",
          occurred_at: Date.now() - 120_000,
          recorded_at: Date.now() - 120_000,
          snippet: "请把导出文件编码改成 UTF-8。",
          char_start: 0,
          char_end: 17,
          highlights: [{ char_start: 2, char_end: 4 }],
          snippet_hidden_chars: false,
          hidden_chars: false,
        },
      },
    ],
    match_quality: "strong",
    next_cursor: null,
    semantic_mode: "merged",
    index_lagging: false,
    index_lag: 0,
    ...overrides,
  };
}

describe("SearchPage (§6.5, §14.1, §14.6, §14.7)", () => {
  it("debounces 300ms, ignores IME composition, discards stale out-of-order responses, and renders emoji highlights cleanly", async () => {
    let resolveFirst: ((v: SearchResultView) => void) | null = null;
    let resolveSecond: ((v: SearchResultView) => void) | null = null;
    const searchSpy = vi.fn(
      (input) =>
        new Promise<SearchResultView>((resolve) => {
          if (input.query === "旧查询") {
            resolveFirst = resolve;
          } else {
            resolveSecond = resolve;
          }
        }),
    );

    const transport = createFakeTransport({ search: searchSpy });

    vi.useFakeTimers();
    try {
      const { container } = render(
        <App transport={transport} initialOptions={{ initialPage: "search" }} />,
      );
      await act(async () => {
        await vi.advanceTimersByTimeAsync(50);
      });

      const input = screen.getByLabelText(/同时搜记忆和对话/);

      // IME composition: MUST NOT query while composing, even after 400ms or Enter!
      fireEvent.compositionStart(input);
      fireEvent.change(input, { target: { value: "daochu" } });
      fireEvent.keyDown(input, { key: "Enter" });
      await act(async () => {
        await vi.advanceTimersByTimeAsync(400);
      });
      expect(searchSpy).not.toHaveBeenCalled();

      // Composition ends -> 300ms debounce triggers first search.
      fireEvent.compositionEnd(input, { target: { value: "旧查询" } });
      await act(async () => {
        await vi.advanceTimersByTimeAsync(320);
      });
      expect(searchSpy).toHaveBeenCalledTimes(1);
      expect(searchSpy).toHaveBeenLastCalledWith(expect.objectContaining({ query: "旧查询" }));

      // User immediately searches "导出" via Enter while "旧查询" is still in flight.
      fireEvent.change(input, { target: { value: "导出" } });
      fireEvent.keyDown(input, { key: "Enter" });
      expect(searchSpy).toHaveBeenCalledTimes(2);
      expect(searchSpy).toHaveBeenLastCalledWith(expect.objectContaining({ query: "导出" }));

      // Newer response resolves first!
      await act(async () => {
        resolveSecond!(makeSearchResult());
        await Promise.resolve();
      });
      expect(screen.getByText("已显示 2 条。")).toBeInTheDocument();
      expect(screen.getByText("已合并语义搜索。")).toBeInTheDocument();

      // Stale earlier response resolves LATE -> MUST NOT overwrite newer results!
      await act(async () => {
        resolveFirst!(
          makeSearchResult({
            hits: [],
            semantic_mode: "disabled",
          }),
        );
        await Promise.resolve();
      });
      expect(screen.getByText("已显示 2 条。")).toBeInTheDocument();

      // Emoji-offset highlights in <mark> are exact ("导出" and "UTF-8", NOT shifted by surrogate pair!).
      const marks = Array.from(container.querySelectorAll("mark.search-hit-mark")).map(
        (m) => m.textContent,
      );
      expect(marks).toEqual(["导出", "UTF-8", "导出"]);
    } finally {
      vi.useRealTimers();
    }
  });

  it("blocks queries exceeding 512 Unicode chars with inline explanation and sends zero requests", async () => {
    const searchSpy = vi.fn(async () => makeSearchResult());
    const transport = createFakeTransport({ search: searchSpy });

    render(<App transport={transport} initialOptions={{ initialPage: "search" }} />);
    const input = await screen.findByLabelText(/同时搜记忆和对话/);

    // 513 emojis -> error beside input, ZERO requests!
    fireEvent.change(input, { target: { value: "😀".repeat(513) } });
    fireEvent.keyDown(input, { key: "Enter" });

    expect(await screen.findByRole("alert")).toHaveTextContent(/不能超过 512 字/);
    expect(searchSpy).not.toHaveBeenCalled();

    // 512 emojis -> valid (512 Unicode scalar chars), sends request on Enter!
    fireEvent.change(input, { target: { value: "😀".repeat(512) } });
    fireEvent.keyDown(input, { key: "Enter" });
    await waitFor(() => expect(searchSpy).toHaveBeenCalledTimes(1));
  });

  it("jumps to ConversationsPage / PendingReviewsPage / MemoriesPage and restores SearchPage on '返回' WITHOUT re-querying", async () => {
    const searchSpy = vi.fn(async (_input: SearchInput) =>
      makeSearchResult({
        semantic_mode: "keyword_fallback",
        index_lagging: true,
        index_lag: 5,
        hits: [
          ...makeSearchResult().hits,
          {
            kind: "memory",
            detail: {
              memory_id: "mem-eff-arch",
              version_id: "ver-arch-1",
              scope: "project",
              project_id: "proj-1",
              title: "已归档的旧方案",
              category: "workflow",
              stance: "affirmed",
              lifecycle: "durable",
              head_state: "active",
              effective_basis: "human_approved",
              pinned: false,
              archived: true,
              superseded_by: null,
              recorded_at: Date.now() - 90_000,
              snippet: "旧方案说明",
              highlights: [],
              destination: "memories",
              hidden_chars: false,
            },
          },
        ],
      }),
    );

    const transport = createFakeTransport({
      search: searchSpy,
      listSessions: async () => ({
        items: [
          {
            session_id: "silt-ses-hit",
            provider: "claude_code",
            native_session_id: "ses-hit",
            title: "给报表加导出按钮",
            title_source: "native",
            project_id: "proj-1",
            started_at: Date.now() - 120_000,
            last_event_at: Date.now() - 60_000,
            event_count: 1,
            human_count: 1,
            child_count: 0,
            parent_session_id: null,
            memory_count: 0,
            pending_count: 0,
            text_purged: false,
            hidden_chars: false,
          },
        ],
        total: 1,
        next_cursor: null,
      }),
      sessionEvents: async () => ({
        outcome: "found",
        detail: {
          items: [
            {
              event_id: "evt-hit-1",
              ordinal: 0,
              role: "user",
              author_kind: "human",
              occurred_at: Date.now() - 120_000,
              text: "请把导出文件编码改成 UTF-8。",
              text_from: 0,
              total_chars: 15,
              next_text_from: null,
              inherited: false,
              own_words: null,
              text_hidden_chars: false,
              hidden_chars: false,
            },
          ],
          total: 1,
          human_total: 1,
          has_before: false,
          has_after: false,
          hidden_chars: false,
        },
      }),
      sessionMemories: async () => ({
        outcome: "found",
        detail: { items: [], total: 0, pending_total: 0, next_cursor: null },
      }),
      listPendingReviews: async () => ({
        items: [makePendingItem({ memory_id: "mem-s-1", head_title: "导出文件统一用 UTF-8" })],
        total: 1,
        next_cursor: null,
      }),
      listMemories: async () => ({
        items: [
          makeMemoryListItem({
            memory_id: "mem-eff-arch",
            title: "已归档的旧方案",
            archived_at: Date.now() - 50_000,
          }),
        ],
        total: 1,
        next_cursor: null,
      }),
      memoryDetail: async () => ({
        outcome: "found",
        detail: makeMemoryDetail({
          memory_id: "mem-eff-arch",
          archived_at: Date.now() - 50_000,
          version: { ...makeMemoryDetail().version, title: "已归档的旧方案" },
        }),
      }),
    });

    const user = userEvent.setup();
    render(<App transport={transport} initialOptions={{ initialPage: "search" }} />);

    const input = await screen.findByLabelText(/同时搜记忆和对话/);
    await user.type(input, "导出{Enter}");

    // Shows keyword_fallback + online-egress explanation + index lag notice + "已显示 3 条" (no total!).
    await screen.findByText("已显示 3 条。");
    expect(screen.getByText(/为免把查询文字发出去，这里只用关键词/)).toBeInTheDocument();
    expect(screen.getByText(/搜索索引稍有落后/)).toBeInTheDocument();
    expect(searchSpy).toHaveBeenCalledTimes(1);

    // 1. Click conversation hit -> ConversationsPage -> Back returns WITHOUT re-querying!
    await user.click(screen.getByRole("button", { name: /给报表加导出按钮/ }));
    await screen.findByRole("heading", { level: 2, name: "给报表加导出按钮" });
    await user.click(screen.getByRole("button", { name: "返回" }));

    await screen.findByText("已显示 3 条。");
    expect((screen.getByLabelText(/同时搜记忆和对话/) as HTMLInputElement).value).toBe("导出");
    expect(searchSpy).toHaveBeenCalledTimes(1); // ZERO re-query!

    // 2. Click pending memory hit -> PendingReviewsPage -> Back!
    await user.click(screen.getByRole("button", { name: /导出文件统一用 UTF-8/ }));
    await screen.findByRole("heading", { level: 2, name: "导出文件统一用 UTF-8" });
    await user.click(screen.getByRole("button", { name: "返回" }));
    await screen.findByText("已显示 3 条。");
    expect(searchSpy).toHaveBeenCalledTimes(1);

    // 3. Click archived memory hit -> MemoriesPage!
    await user.click(screen.getByRole("button", { name: /已归档的旧方案/ }));
    await screen.findByRole("heading", { level: 2, name: "已归档的旧方案" });
  });

  it("wipes search query and results immediately on presence mask and never writes query to URL or storage", async () => {
    const secretQuery = "机密检索词_secret_987";
    let verified = true;
    const transport = createFakeTransport({
      accessPolicy: async () => makeAccessPolicy({ require_terminal: true }),
      presenceStatus: async () =>
        verified
          ? makePresence({ verified: true, expires_at: Date.now() + 300_000, remaining_ms: 300_000 })
          : makePresence({ verified: false }),
      endVerification: async () => {
        verified = false;
      },
      search: async () =>
        makeSearchResult({
          hits: [
            {
              kind: "memory",
              detail: {
                ...makeSearchResult().hits[0]!.detail,
                title: "包含机密结果的记忆",
                snippet: `命中了 ${secretQuery}`,
                highlights: [],
              } as Extract<SearchResultView["hits"][number], { kind: "memory" }>["detail"],
            },
          ],
        }),
    });

    const user = userEvent.setup();
    render(<App transport={transport} initialOptions={{ initialPage: "search" }} />);

    const input = await screen.findByLabelText(/同时搜记忆和对话/);
    await user.type(input, `${secretQuery}{Enter}`);
    await screen.findByText("包含机密结果的记忆");

    // Verify query is NOT leaked into URL or web storage.
    expect(window.location.href).not.toContain(secretQuery);
    expect(window.localStorage.length).toBe(0);
    expect(window.sessionStorage.length).toBe(0);

    // End verification -> immediately masks and wipes BOTH query text and results from DOM!
    await user.click(screen.getByRole("button", { name: /已验证，点击手动结束验证/ }));
    await screen.findByRole("button", { name: "验证后查看" });
    expect(document.body.textContent).not.toContain(secretQuery);
    expect(document.body.textContent).not.toContain("包含机密结果的记忆");
  });

  it("passes layer, project, timeRange, and include_human_only_states filters, supports ArrowDown/Enter keyboard open, and renders hostile text safely", async () => {
    const searchSpy = vi.fn(async (_input: SearchInput) =>
      makeSearchResult({
        hits: [
          {
            kind: "memory",
            detail: {
              ...(makeSearchResult().hits[0]!.detail as Extract<
                SearchResultView["hits"][number],
                { kind: "memory" }
              >["detail"]),
              memory_id: "mem-kbd-1",
              title: "恶意 <script>x=1</script> 记忆",
              snippet: "含 <img src=x onerror=alert(1)> 片段",
              highlights: [],
              destination: "pending_reviews",
            },
          },
        ],
      }),
    );

    const transport = createFakeTransport({
      search: searchSpy,
      listPendingReviews: async () => ({
        items: [makePendingItem({ memory_id: "mem-kbd-1", head_title: "恶意 <script>x=1</script> 记忆" })],
        total: 1,
        next_cursor: null,
      }),
    });

    const user = userEvent.setup();
    const { container } = render(
      <App transport={transport} initialOptions={{ initialPage: "search" }} />,
    );

    const input = await screen.findByLabelText(/同时搜记忆和对话/);
    await user.type(input, "测试{Enter}");
    await screen.findByText("已显示 1 条。");

    // Hostile HTML rendered strictly as text; zero <script> or <img> nodes!
    expect(container.querySelectorAll("script")).toHaveLength(0);
    expect(container.querySelectorAll("img")).toHaveLength(0);
    expect(screen.getByText(/含 <img src=x onerror=alert\(1\)> 片段/)).toBeInTheDocument();

    // Change filters -> passes exact params to transport.search.
    const layerGroup = screen.getByRole("group", { name: "按内容类型筛选" });
    await user.click(within(layerGroup).getByRole("button", { name: "记忆" }));
    await user.selectOptions(screen.getByLabelText("按项目筛选搜索结果"), "global");
    await user.selectOptions(screen.getByLabelText("按时间筛选搜索结果"), "7d");
    await user.click(screen.getByRole("checkbox", { name: "包括已驳回和已归档的" }));

    await waitFor(() =>
      expect(searchSpy).toHaveBeenLastCalledWith(
        expect.objectContaining({
          query: "测试",
          layer: "memories",
          project: { kind: "global" },
          include_human_only_states: true,
        }),
      ),
    );
    const lastCall = searchSpy.mock.calls[searchSpy.mock.calls.length - 1]?.[0];
    expect(lastCall?.after).not.toBeNull();

    // ArrowDown selects hit 0 and Enter opens it!
    fireEvent.keyDown(input, { key: "ArrowDown" });
    fireEvent.keyDown(input, { key: "Enter" });
    await screen.findByRole("heading", { level: 2, name: "恶意 <script>x=1</script> 记忆" });
  });

  it("shows per-page update notice on route_not_found", async () => {
    const transport = createFakeTransport({
      search: async () => {
        throw { kind: "route_not_found", code: "not_found", message: "缺少接口" };
      },
    });

    const user = userEvent.setup();
    render(<App transport={transport} initialOptions={{ initialPage: "search" }} />);
    const input = await screen.findByLabelText(/同时搜记忆和对话/);
    await user.type(input, "测试{Enter}");

    await screen.findByText(/当前后台服务缺少「搜索」所需接口/);
  });
});
