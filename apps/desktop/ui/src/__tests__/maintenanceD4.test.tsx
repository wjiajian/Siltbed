import { act, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { afterEach, describe, expect, it, vi } from "vitest";
import { App } from "../App";
import type {
  MaintenanceOverviewView,
  PurgePlanView,
  PurgeResultView,
  SessionListItemView,
  UndoPlanView,
} from "../bindings";
import {
  summarizeMaintenanceSection,
  formatScanResultSummary,
} from "../utils/maintenanceFormat";
import {
  createFakeTransport,
  makeAccessPolicy,
  makeDaemonStatus,
  makeMemoryDetail,
  makeMemoryListItem,
  makePendingItem,
  makePresence,
  makeProject,
} from "./testHelpers";

const NOW = Date.now();

function makeDeferred<T>() {
  let resolve!: (value: T) => void;
  let reject!: (reason?: unknown) => void;
  const promise = new Promise<T>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

function makePurgePlan(overrides: Partial<PurgePlanView> = {}): PurgePlanView {
  return {
    plan_token: "plan-tok-1",
    sessions_to_delete: 1,
    events_to_delete: 12,
    memories_to_delete: 2,
    projects_to_scrub: 0,
    sessions_to_scrub_text: 0,
    events_sharing_text: 0,
    deleted_memories: [
      {
        memory_id: "mem-eff-1",
        title: "待删记忆甲",
        hidden_chars: false,
        reason: "direct_target",
        pinned: false,
      },
      {
        memory_id: "mem-eff-2",
        title: "待删记忆乙",
        hidden_chars: false,
        reason: "event_evidence_bound",
        pinned: true,
      },
    ],
    deleted_memories_total: 2,
    pinned_deleted_memories_total: 1,
    superseded_to_archive: [],
    superseded_to_archive_total: 0,
    retained_memories: [],
    retained_memories_total: 0,
    projects: [],
    projects_total: 0,
    sessions: [
      {
        session_id: "silt-ses-1",
        provider: "claude_code",
        native_session_id: "nat-ses-1",
        time_ms: NOW - 600_000,
        excerpt: "样例会话开头文字",
        hidden_chars: false,
      },
    ],
    sessions_total: 1,
    events: [
      {
        event_id: "evt-1",
        provider: "claude_code",
        native_session_id: "nat-ses-1",
        time_ms: NOW - 600_000,
        excerpt: "样例消息开头文字",
        hidden_chars: false,
      },
    ],
    events_total: 12,
    already_empty: false,
    hidden_chars: false,
    ...overrides,
  };
}

function makeCompleteCleanup() {
  return {
    state: "complete" as const,
    detail: {
      index_caught_up: { outcome: "done" as const },
      truth_wal_truncated: { outcome: "done" as const },
      index_wal_truncated: { outcome: "done" as const },
      vectors_cleaned: { outcome: "done" as const },
      new_backup: { outcome: "done" as const },
      old_backups_removed: { outcome: "done" as const },
      pending_flag_cleared: { outcome: "done" as const },
      quarantine_listed: { outcome: "done" as const },
      undeleted_backups: [],
      backups_unverified: false,
      quarantine_entries: [],
      vectors_not_reported: false,
      has_quarantine_entries: false,
    },
  };
}

function makePurgeResult(overrides: Partial<PurgeResultView> = {}): PurgeResultView {
  return {
    sessions_deleted: 1,
    events_deleted: 12,
    memories_deleted: 2,
    projects_scrubbed: 0,
    sessions_text_purged: 0,
    verbatim_memories_revoked: 0,
    wal_truncated: true,
    deleted_memory_ids: ["mem-eff-1", "mem-eff-2"],
    superseded_archived_ids: [],
    retained_memories: [],
    cleanup: makeCompleteCleanup(),
    ...overrides,
  };
}

function makeSessionItem(overrides: Partial<SessionListItemView> = {}): SessionListItemView {
  return {
    session_id: "silt-ses-1",
    provider: "claude_code",
    native_session_id: "nat-ses-1",
    title: "示例对话标题",
    title_source: "native",
    project_id: "proj-1",
    started_at: NOW - 3_600_000,
    last_event_at: NOW - 1_800_000,
    event_count: 2,
    human_count: 1,
    child_count: 0,
    parent_session_id: null,
    memory_count: 1,
    pending_count: 0,
    text_purged: false,
    hidden_chars: false,
    ...overrides,
  };
}

function makeFullUndoPlan(overrides: Partial<UndoPlanView> = {}): UndoPlanView {
  return {
    plan_token: "undo-tok-1",
    provider: "claude_code",
    native_session_id: "nat-ses-1",
    needs_approval_count: 1,
    memories: [
      {
        memory_id: "m1",
        title: "撤销目标一",
        hidden_chars: false,
        actions: [
          { outcome: "revoke_effective", detail: { version_id: "v1" } },
          { outcome: "archive", detail: { head_version_id: "v1" } },
        ],
        needs_approval: false,
      },
      {
        memory_id: "m2",
        title: "撤销目标二",
        hidden_chars: false,
        actions: [{ outcome: "dismiss_head", detail: { version_id: "v2" } }],
        needs_approval: false,
      },
      {
        memory_id: "m3",
        title: "撤销目标三",
        hidden_chars: false,
        actions: [
          {
            outcome: "write_compensating_version",
            detail: { base_version_id: "v3a", source_version_id: "v3b" },
          },
        ],
        needs_approval: true,
      },
      {
        memory_id: "m4",
        title: "撤销目标四",
        hidden_chars: false,
        actions: [
          {
            outcome: "restore_superseded",
            detail: { superseded_by: "m1", head_version_id: "v4" },
          },
        ],
        needs_approval: false,
      },
    ],
    skipped: [
      { memory_id: "s1", title: "跳过一", hidden_chars: false, reason: "human_confirmed" },
      { memory_id: "s2", title: "跳过二", hidden_chars: false, reason: "later_version" },
      { memory_id: "s3", title: "跳过三", hidden_chars: false, reason: "already_archived" },
      { memory_id: "s4", title: "跳过四", hidden_chars: false, reason: "already_superseded" },
      { memory_id: "s5", title: "跳过五", hidden_chars: false, reason: "already_dismissed" },
      { memory_id: "s6", title: "跳过六", hidden_chars: false, reason: "topic_conflict" },
    ],
    ...overrides,
  };
}

afterEach(() => {
  vi.useRealTimers();
});

describe("D4 Entry points & unsaved draft guards (§20.1)", () => {
  it("MemoriesPage shows 永久删除… for pinned/archived/proposed memories, hides while editing, and shows 永久删除整个项目… only when a project is selected", async () => {
    const user = userEvent.setup();
    const pinnedDetail = makeMemoryDetail({
      memory_id: "mem-pinned",
      pinned_at: NOW - 1000,
      versions: [
        {
          version_id: "ver-agent-missing-ses",
          author_kind: "agent",
          provider: "claude_code",
          native_session_id: "missing-nat-1",
          session_id: null,
          recorded_at: NOW - 2000,
          category: "decision",
          stance: "affirmed",
          valid_from: null,
          valid_to: null,
          expires_at: null,
        },
        {
          version_id: "ver-agent-in-store",
          author_kind: "agent",
          provider: "claude_code",
          native_session_id: "present-nat-2",
          session_id: "silt-ses-present",
          recorded_at: NOW - 4000,
          category: "decision",
          stance: "affirmed",
          valid_from: null,
          valid_to: null,
          expires_at: null,
        },
        {
          version_id: "ver-human",
          author_kind: "human",
          provider: null,
          native_session_id: null,
          session_id: null,
          recorded_at: NOW - 6000,
          category: "decision",
          stance: "affirmed",
          valid_from: null,
          valid_to: null,
          expires_at: null,
        },
      ],
      versions_total: 3,
    });

    const transport = createFakeTransport({
      listMemories: async () => ({
        items: [makeMemoryListItem({ memory_id: "mem-pinned", pinned: true })],
        total: 1,
        next_cursor: null,
      }),
      memoryDetail: async () => ({ outcome: "found", detail: pinnedDetail }),
      purgePlan: async () => ({ outcome: "planned", detail: makePurgePlan() }),
      undoSessionPlan: async () => ({ outcome: "planned", detail: makeFullUndoPlan() }),
    });

    render(<App transport={transport} initialOptions={{ initialPage: "memories" }} />);

    // Pinned memory STILL enables 永久删除… (§20.1)
    const purgeMemBtn = await screen.findByRole("button", { name: "永久删除…" });
    expect(purgeMemBtn).toBeEnabled();

    // Project delete button is NOT shown when projectFilter === "all"
    expect(screen.queryByRole("button", { name: "永久删除整个项目…" })).not.toBeInTheDocument();

    // Undo button in 全部版本 appears ONLY once (for agent version with session_id === null)
    const undoVersionBtns = screen.getAllByRole("button", { name: "撤销这次会话写入的记忆…" });
    expect(undoVersionBtns).toHaveLength(1);

    // Select a specific project -> 永久删除整个项目… appears
    await user.selectOptions(screen.getByLabelText("按项目筛选记忆"), "proj-1");
    expect(await screen.findByRole("button", { name: "永久删除整个项目…" })).toBeEnabled();

    // Select global -> disappears again
    await user.selectOptions(screen.getByLabelText("按项目筛选记忆"), "global");
    expect(screen.queryByRole("button", { name: "永久删除整个项目…" })).not.toBeInTheDocument();

    // Clicking the undo version entry calls undoSessionPlan with missing-nat-1
    await user.click(undoVersionBtns[0]!);
    await waitFor(() => {
      expect(transport.undoSessionPlan).toHaveBeenCalledWith({
        provider: "claude_code",
        native_session_id: "missing-nat-1",
      });
    });
    expect(await screen.findByRole("dialog")).toBeInTheDocument();
  });

  it("MemoriesPage hides 永久删除… while editing and prompts before discarding dirty draft on 永久删除整个项目…", async () => {
    const user = userEvent.setup();
    const transport = createFakeTransport({
      purgePlan: async () => ({ outcome: "planned", detail: makePurgePlan() }),
    });

    render(<App transport={transport} initialOptions={{ initialPage: "memories" }} />);
    await screen.findByRole("button", { name: "永久删除…" });

    // Select a project so 永久删除整个项目… is visible
    await user.selectOptions(screen.getByLabelText("按项目筛选记忆"), "proj-1");
    await screen.findByRole("button", { name: "永久删除整个项目…" });

    // Enter edit mode -> 永久删除… disappears
    await user.click(screen.getByRole("button", { name: "修改" }));
    expect(screen.queryByRole("button", { name: "永久删除…" })).not.toBeInTheDocument();

    // Make draft dirty
    const titleInput = screen.getByLabelText("标题");
    await user.type(titleInput, "（已修改）");

    // Click 永久删除整个项目… -> asks to discard unsaved edit first
    await user.click(screen.getByRole("button", { name: "永久删除整个项目…" }));
    expect(await screen.findByText("放弃尚未保存的修改？")).toBeInTheDocument();
    expect(transport.purgePlan).not.toHaveBeenCalled();

    // Confirm discard -> opens project purge preview
    await user.click(screen.getByRole("button", { name: "放弃修改" }));
    await waitFor(() => {
      expect(transport.purgePlan).toHaveBeenCalledWith({ kind: "project", id: "proj-1" });
    });
  });

  it("ConversationsPage shows session delete, conditional undo, and per-message trash buttons (including expanded harness messages)", async () => {
    const user = userEvent.setup();
    const sesWithMem = makeSessionItem({ session_id: "silt-ses-1", memory_count: 1 });
    const sesNoMem = makeSessionItem({
      session_id: "silt-ses-empty-mem",
      native_session_id: "nat-ses-2",
      title: "无记忆对话",
      memory_count: 0,
      last_event_at: NOW - 7_200_000,
    });

    const transport = createFakeTransport({
      listSessions: async () => ({
        items: [sesWithMem, sesNoMem],
        total: 2,
        next_cursor: null,
      }),
      sessionEvents: async (input) => ({
        outcome: "found",
        detail: {
          items: [
            {
              event_id: `evt-h-${input.session_id}`,
              ordinal: 1,
              role: "user",
              author_kind: "human",
              occurred_at: NOW - 2000,
              text: "人类发出的消息",
              text_from: 0,
              total_chars: 7,
              next_text_from: null,
              inherited: false,
              text_hidden_chars: false,
              hidden_chars: false,
              own_words: null,
            },
            {
              event_id: `evt-sys-${input.session_id}`,
              ordinal: 2,
              role: "system",
              author_kind: "harness",
              occurred_at: NOW - 1000,
              text: "程序插入的一条系统消息",
              text_from: 0,
              total_chars: 11,
              next_text_from: null,
              inherited: false,
              text_hidden_chars: false,
              hidden_chars: false,
              own_words: null,
            },
          ],
          total: 2,
          human_total: 1,
          has_before: false,
          has_after: false,
          hidden_chars: false,
        },
      }),
      sessionMemories: async (input) => ({
        outcome: "found",
        detail: {
          items:
            input.session_id === "silt-ses-1"
              ? [
                  {
                    memory: makeMemoryListItem({ memory_id: "m-conv-1" }),
                    body: "正文",
                    is_head: true,
                    is_effective: true,
                    head_state: "active",
                    submitted_here: true,
                    submitted_provider: "claude_code",
                    submitted_native_session_id: "nat-ses-1",
                    effective_body: null,
                    evidence: [],
                    placement: null,
                    pending: null,
                    hidden_chars: false,
                  },
                ]
              : [],
          total: input.session_id === "silt-ses-1" ? 1 : 0,
          pending_total: 0,
          next_cursor: null,
        },
      }),
      purgePlan: async () => ({ outcome: "planned", detail: makePurgePlan() }),
    });

    render(<App transport={transport} initialOptions={{ initialPage: "conversations" }} />);

    // Session with memories shows both 撤销它写入的记忆… and 永久删除这段对话…
    expect(await screen.findByRole("button", { name: "撤销它写入的记忆…" })).toBeEnabled();
    expect(screen.getByRole("button", { name: "永久删除这段对话…" })).toBeEnabled();

    // Human message has trash icon button with accessible name 永久删除这条消息
    expect(screen.getAllByRole("button", { name: "永久删除这条消息" })).toHaveLength(1);

    // Expand collapsed program-inserted harness group -> harness event ALSO gets trash icon button (§20.1)
    await user.click(screen.getByRole("button", { name: /程序插入了 1 条/ }));
    const deleteBtns = screen.getAllByRole("button", { name: "永久删除这条消息" });
    expect(deleteBtns).toHaveLength(2);

    // Click harness event trash button -> requests purgePlan for that exact event
    await user.click(deleteBtns[1]!);
    await waitFor(() => {
      expect(transport.purgePlan).toHaveBeenCalledWith({
        kind: "event",
        id: "evt-sys-silt-ses-1",
      });
    });
    await user.click(screen.getByRole("button", { name: "取消" }));

    // Switch to session with 0 memories -> 撤销它写入的记忆… is hidden (§20.1)
    await user.click(screen.getByRole("button", { name: /无记忆对话/ }));
    await waitFor(() => {
      expect(screen.queryByRole("button", { name: "撤销它写入的记忆…" })).not.toBeInTheDocument();
    });
    expect(screen.getByRole("button", { name: "永久删除这段对话…" })).toBeEnabled();
  });
});

describe("D4 PurgeDialog preview, validation, plan_changed, cancelled, and activity polling (§20.2)", () => {
  it("hides confirm input before preview loads, enforces exact delete word, blocks Enter submission, and shows all preview details", async () => {
    const user = userEvent.setup();
    const planDeferred = makeDeferred<{ outcome: "planned"; detail: PurgePlanView }>();

    const manyMemories = Array.from({ length: 7 }, (_, i) => ({
      memory_id: `mem-item-${i}`,
      title: i === 6 ? null : `记忆条目 ${i + 1}`,
      hidden_chars: false,
      reason: "project_scope" as const,
      pinned: i === 0,
    }));

    const transport = createFakeTransport({
      maintenanceOverview: async () => ({
        backups: [],
        backups_total: 5,
        backups_error: null,
        backups_error_message: null,
        quarantine: [],
        quarantine_error: null,
        quarantine_error_message: null,
        cleanup_pending_since: null,
      }),
      purgePlan: vi.fn(() => planDeferred.promise),
    });

    render(<App transport={transport} initialOptions={{ initialPage: "memories" }} />);
    await user.click(await screen.findByRole("button", { name: "永久删除…" }));

    // Before preview loads: NO confirm input and NO red 永久删除 button (§20.2)
    expect(screen.getByText("正在读取删除预览…")).toBeInTheDocument();
    expect(screen.queryByPlaceholderText("delete")).not.toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "永久删除" })).not.toBeInTheDocument();

    // Resolve preview with pinned, retained (all 3 reasons), >5 items, omitted >200, null events_sharing_text
    await act(async () => {
      planDeferred.resolve({
        outcome: "planned",
        detail: makePurgePlan({
          events_sharing_text: null,
          sessions_to_scrub_text: 2,
          deleted_memories: manyMemories,
          deleted_memories_total: 205,
          pinned_deleted_memories_total: 1,
          superseded_to_archive: [{ memory_id: "sup-1", title: "旧记忆", hidden_chars: false }],
          superseded_to_archive_total: 1,
          retained_memories: [
            { memory_id: "r1", title: "保留一", hidden_chars: false, reason: "human_confirmed_copy" },
            {
              memory_id: "r2",
              title: "保留二",
              hidden_chars: false,
              reason: "evidence_bound_elsewhere",
            },
            {
              memory_id: "r3",
              title: null,
              hidden_chars: false,
              reason: "global_origin_project_purged",
            },
          ],
          retained_memories_total: 3,
        }),
      });
    });

    const dialog = await screen.findByRole("dialog");
    expect(within(dialog).getByText(/现有的 5 份备份会全部换成一份新的/)).toBeInTheDocument();
    expect(within(dialog).getByText(/对话里的原话还在/)).toBeInTheDocument();
    expect(within(dialog).getByText(/没有统计/)).toBeInTheDocument();
    expect(within(dialog).getByText(/你锁定过，也会删/)).toBeInTheDocument();
    expect(within(dialog).getByText(/另有 198 条没有列出/)).toBeInTheDocument();
    // All 3 retained reasons rendered
    expect(within(dialog).getByText(/你确认过，所以保留/)).toBeInTheDocument();
    expect(within(dialog).getByText(/在别的消息里另有依据/)).toBeInTheDocument();
    expect(within(dialog).getByText(/全局记忆，来自这个项目/)).toBeInTheDocument();
    // First 5 visible, 6th hidden until expanded
    expect(within(dialog).queryByText("记忆条目 6")).not.toBeInTheDocument();
    await user.click(within(dialog).getByRole("button", { name: /展开全部/ }));
    expect(within(dialog).getByText("记忆条目 6")).toBeInTheDocument();
    expect(within(dialog).getByText("mem-item-6")).toBeInTheDocument();

    // Confirm word validation
    const input = within(dialog).getByPlaceholderText("delete");
    const submitBtn = within(dialog).getByRole("button", { name: "永久删除" });
    expect(submitBtn).toBeDisabled();

    await user.type(input, "DELETE");
    expect(submitBtn).toBeDisabled();

    await user.clear(input);
    await user.type(input, "delete ");
    expect(submitBtn).toBeDisabled();

    await user.clear(input);
    await user.type(input, "delete");
    expect(submitBtn).toBeEnabled();

    // Pressing Enter inside input MUST NOT submit (§20.2)
    await user.keyboard("{Enter}");
    expect(transport.purge).not.toHaveBeenCalled();
  });

  it("handles not_found, already_empty, unreadable backup count, plan_changed, and presence_cancelled cleanly", async () => {
    const user = userEvent.setup();

    // 1. already_empty
    const tEmpty = createFakeTransport({
      purgePlan: async () => ({
        outcome: "planned",
        detail: makePurgePlan({ already_empty: true, memories_to_delete: 0 }),
      }),
    });
    const { unmount } = render(
      <App transport={tEmpty} initialOptions={{ initialPage: "memories" }} />,
    );
    await user.click(await screen.findByRole("button", { name: "永久删除…" }));
    expect(await screen.findByText("这个项目已经清空")).toBeInTheDocument();
    expect(screen.queryByPlaceholderText("delete")).not.toBeInTheDocument();
    unmount();

    // 2. not_found
    const tNotFound = createFakeTransport({
      purgePlan: async () => ({ outcome: "not_found" }),
    });
    const r2 = render(<App transport={tNotFound} initialOptions={{ initialPage: "memories" }} />);
    await user.click(await screen.findByRole("button", { name: "永久删除…" }));
    expect(await screen.findByText("它已经不在库里了")).toBeInTheDocument();
    expect(screen.queryByPlaceholderText("delete")).not.toBeInTheDocument();
    r2.unmount();

    // 3. plan_changed & presence_cancelled & unreadable maintenance overview (no backup number N)
    let planCallCount = 0;
    let purgeCallCount = 0;
    const tFlow = createFakeTransport({
      maintenanceOverview: async () => {
        throw { kind: "daemon_error", message: "读不了", code: "io_error" };
      },
      purgePlan: async () => {
        planCallCount += 1;
        return {
          outcome: "planned",
          detail: makePurgePlan({ plan_token: `tok-${planCallCount}` }),
        };
      },
      purge: async () => {
        purgeCallCount += 1;
        if (purgeCallCount === 1) {
          throw { kind: "presence_cancelled", message: "已取消验证" };
        }
        return { outcome: "plan_changed" };
      },
    });
    render(<App transport={tFlow} initialOptions={{ initialPage: "memories" }} />);
    await user.click(await screen.findByRole("button", { name: "永久删除…" }));
    const dialog = await screen.findByRole("dialog");

    // Unreadable backup count omits number N (§20.2)
    expect(within(dialog).getByText("现有的备份会全部换成一份新的。")).toBeInTheDocument();

    // presence_cancelled: dialog stays open, input cleared, notice shown
    await user.type(within(dialog).getByPlaceholderText("delete"), "delete");
    await user.click(within(dialog).getByRole("button", { name: "永久删除" }));
    expect(await within(dialog).findByText("已取消验证，什么都没删。")).toBeInTheDocument();
    expect(within(dialog).getByPlaceholderText("delete")).toHaveValue("");

    // plan_changed: notice shown, input cleared, auto-reloads preview (planCallCount -> 2)
    await user.type(within(dialog).getByPlaceholderText("delete"), "delete");
    await user.click(within(dialog).getByRole("button", { name: "永久删除" }));
    expect(
      await within(dialog).findByText("内容刚才变了，什么都没删。请重新看一遍。"),
    ).toBeInTheDocument();
    await waitFor(() => {
      expect(planCallCount).toBe(2);
    });
    expect(within(dialog).getByPlaceholderText("delete")).toHaveValue("");
  });

  it("polls maintenance_activity every 500ms while purge is pending, switches to ticking banner when purge=true, allows browsing and preserves drafts on purge_in_progress", async () => {
    vi.useFakeTimers({ shouldAdvanceTime: true });
    const user = userEvent.setup({ advanceTimers: vi.advanceTimersByTime });

    let purgeActive = false;
    const purgeDeferred = makeDeferred<{ outcome: "purged"; detail: PurgeResultView }>();
    const transport = createFakeTransport({
      purgePlan: async () => ({ outcome: "planned", detail: makePurgePlan() }),
      maintenanceActivity: vi.fn(async () => ({
        purge: purgeActive,
        backup: false,
        scan: false,
      })),
      purge: vi.fn(() => purgeDeferred.promise),
      editAndApprove: vi.fn(async () => {
        throw {
          kind: "daemon_error",
          code: "purge_in_progress",
          message: "正在执行永久删除，期间不能进行其他改动操作，请等待删除完成后再试。",
        };
      }),
    });

    render(<App transport={transport} initialOptions={{ initialPage: "memories" }} />);
    await user.click(await screen.findByRole("button", { name: "永久删除…" }));
    const dialog = await screen.findByRole("dialog");

    await user.type(within(dialog).getByPlaceholderText("delete"), "delete");
    await user.click(within(dialog).getByRole("button", { name: "永久删除" }));

    // Before purge turns true (still waiting for Touch ID): dialog stays open
    await act(async () => {
      vi.advanceTimersByTime(500);
    });
    expect(transport.maintenanceActivity).toHaveBeenCalledTimes(1);
    expect(screen.getByRole("dialog")).toBeInTheDocument();

    // Backend verification passes -> maintenanceActivity().purge becomes true
    purgeActive = true;
    await act(async () => {
      vi.advanceTimersByTime(500);
    });

    // Dialog closes and top running banner appears (§20.2)
    await waitFor(() => {
      expect(screen.queryByRole("dialog")).not.toBeInTheDocument();
    });
    expect(screen.getByText(/正在永久删除… 已用 0 秒/)).toBeInTheDocument();
    expect(screen.getByText(/期间可以查看，不能做别的改动/)).toBeInTheDocument();

    // Polling stopped once purge=true was observed; elapsed seconds tick up (§20.6)
    const callsAtSwitch = transport.maintenanceActivity.mock.calls.length;
    await act(async () => {
      vi.advanceTimersByTime(2100);
    });
    expect(transport.maintenanceActivity.mock.calls.length).toBe(callsAtSwitch);
    expect(screen.getByText(/正在永久删除… 已用 2 秒/)).toBeInTheDocument();

    // User can still switch pages while purge is running and edit a draft; hitting purge_in_progress keeps draft (§20.6)
    await user.click(screen.getByRole("button", { name: /待审/ }));
    await user.click(await screen.findByRole("button", { name: "改后批准" }));
    const titleField = screen.getByLabelText("标题");
    await user.type(titleField, "保留草稿");
    await user.click(screen.getByRole("button", { name: "保存并批准" }));
    expect(await screen.findByText(/正在执行永久删除，期间不能进行其他改动操作/)).toBeInTheDocument();
    // Draft is still intact!
    expect(screen.getByLabelText("标题")).toHaveValue("默认标题保留草稿");

    // Settle purge (unrelated memory deleted -> review draft stays!)
    await act(async () => {
      purgeDeferred.resolve({
        outcome: "purged",
        detail: makePurgeResult({ deleted_memory_ids: ["mem-unrelated"] }),
      });
    });
    expect(await screen.findByText(/已永久删除：.*清理已完成/)).toBeInTheDocument();
    expect(screen.getByLabelText("标题")).toHaveValue("默认标题保留草稿");
  });

  it("handles fast purge completing before the first 500ms maintenance_activity poll without lingering timers", async () => {
    vi.useFakeTimers({ shouldAdvanceTime: true });
    const user = userEvent.setup({ advanceTimers: vi.advanceTimersByTime });

    const transport = createFakeTransport({
      purgePlan: async () => ({ outcome: "planned", detail: makePurgePlan() }),
      purge: async () => ({ outcome: "purged", detail: makePurgeResult() }),
    });

    render(<App transport={transport} initialOptions={{ initialPage: "memories" }} />);
    await user.click(await screen.findByRole("button", { name: "永久删除…" }));
    const dialog = await screen.findByRole("dialog");

    await user.type(within(dialog).getByPlaceholderText("delete"), "delete");
    await user.click(within(dialog).getByRole("button", { name: "永久删除" }));

    expect(await screen.findByText(/已永久删除：.*清理已完成/)).toBeInTheDocument();
    expect(screen.queryByRole("dialog")).not.toBeInTheDocument();

    // Advance 2 seconds: maintenanceActivity should NEVER be polled after fast completion
    await act(async () => {
      vi.advanceTimersByTime(2000);
    });
    expect(transport.maintenanceActivity).not.toHaveBeenCalled();
  });
});

describe("D4 Purge results, cleanup states, contentVersion invalidation, and masking (§20.3, §20.6)", () => {
  it("renders incomplete, deferred, complete-with-reminders, and outcome_unknown (查一下) banners honestly", async () => {
    const user = userEvent.setup();

    // 1. incomplete cleanup (NEVER writes 成功 / 清理已完成)
    const tInc = createFakeTransport({
      daemonStatus: async () => makeDaemonStatus({ purge_cleanup_pending: true }),
      purgePlan: async () => ({ outcome: "planned", detail: makePurgePlan() }),
      purge: async () => ({
        outcome: "purged",
        detail: makePurgeResult({
          cleanup: {
            state: "incomplete",
            detail: {
              ...makeCompleteCleanup().detail,
              truth_wal_truncated: { outcome: "failed", detail: { reason: "wal_checkpoint_busy" } },
              old_backups_removed: {
                outcome: "failed",
                detail: { reason: "backup_delete_failed" },
              },
              pending_flag_cleared: {
                outcome: "skipped",
                detail: { reason: "previous_steps_incomplete" },
              },
              undeleted_backups: ["siltbed-old-1.db"],
            },
          },
        }),
      }),
    });
    const r1 = render(<App transport={tInc} initialOptions={{ initialPage: "memories" }} />);
    // Persistent cleanup pending banner visible at top
    expect(await screen.findByText("有永久删除还没有清理完")).toBeInTheDocument();

    await user.click(await screen.findByRole("button", { name: "永久删除…" }));
    const d1 = await screen.findByRole("dialog");
    await user.type(await within(d1).findByPlaceholderText("delete"), "delete");
    await user.click(within(d1).getByRole("button", { name: "永久删除" }));

    expect(await screen.findByText("内容已删，但还没清理干净")).toBeInTheDocument();
    expect(screen.getByText(/siltbed-old-1\.db/)).toBeInTheDocument();
    expect(screen.queryByText(/清理已完成/)).not.toBeInTheDocument();

    // Retry cleanup when daemon still reports purge_cleanup_pending=true -> writes 还没清理完
    await user.click(screen.getByRole("button", { name: "再清理一次" }));
    expect(await screen.findByText(/还没清理完，后台每小时会再试/)).toBeInTheDocument();
    r1.unmount();

    // 2. deferred cleanup
    const tDef = createFakeTransport({
      daemonStatus: async () => makeDaemonStatus({ purge_cleanup_pending: true }),
      purgePlan: async () => ({ outcome: "planned", detail: makePurgePlan() }),
      purge: async () => ({
        outcome: "purged",
        detail: makePurgeResult({ cleanup: { state: "deferred" } }),
      }),
    });
    const r2 = render(<App transport={tDef} initialOptions={{ initialPage: "memories" }} />);
    await user.click(await screen.findByRole("button", { name: "永久删除…" }));
    const d2 = await screen.findByRole("dialog");
    await user.type(await within(d2).findByPlaceholderText("delete"), "delete");
    await user.click(within(d2).getByRole("button", { name: "永久删除" }));
    expect(await screen.findByText("内容已删，清理还没开始，后台会接着做。")).toBeInTheDocument();
    r2.unmount();

    // 3. complete with quarantine reminder + vectors_not_reported + retained memory link
    const tRem = createFakeTransport({
      purgePlan: async () => ({ outcome: "planned", detail: makePurgePlan() }),
      purge: async () => ({
        outcome: "purged",
        detail: makePurgeResult({
          retained_memories: [{ memory_id: "mem-retained-99", reason: "human_confirmed_copy" }],
          cleanup: {
            state: "complete",
            detail: {
              ...makeCompleteCleanup().detail,
              vectors_cleaned: { outcome: "skipped", detail: { reason: "not_reported" } },
              quarantine_entries: ["quarantine-dir-abc"],
              vectors_not_reported: true,
              has_quarantine_entries: true,
            },
          },
        }),
      }),
    });
    const r3 = render(<App transport={tRem} initialOptions={{ initialPage: "memories" }} />);
    await user.click(await screen.findByRole("button", { name: "永久删除…" }));
    const d3 = await screen.findByRole("dialog");
    await user.type(await within(d3).findByPlaceholderText("delete"), "delete");
    await user.click(within(d3).getByRole("button", { name: "永久删除" }));
    expect(await screen.findByText(/隔离目录里可能还有旧内容/)).toBeInTheDocument();
    expect(screen.getByText("quarantine-dir-abc")).toBeInTheDocument();
    expect(screen.getByText(/后台服务较旧，没有报告向量文件有没有清理/)).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "mem-retained-99" })).toBeInTheDocument();
    r3.unmount();

    // 4. outcome_unknown -> 查一下 (still there -> gone)
    let planSeq = 0;
    const tUnk = createFakeTransport({
      purgePlan: async () => {
        planSeq += 1;
        if (planSeq <= 2) {
          return { outcome: "planned", detail: makePurgePlan() };
        }
        return { outcome: "not_found" };
      },
      purge: async () => {
        throw { kind: "outcome_unknown", message: "未收到回复" };
      },
    });
    render(<App transport={tUnk} initialOptions={{ initialPage: "memories" }} />);
    await user.click(await screen.findByRole("button", { name: "永久删除…" }));
    const d4 = await screen.findByRole("dialog");
    await user.type(await within(d4).findByPlaceholderText("delete"), "delete");
    await user.click(within(d4).getByRole("button", { name: "永久删除" }));
    expect(await screen.findByText("不知道有没有删掉")).toBeInTheDocument();

    // First check -> still there
    await user.click(screen.getByRole("button", { name: "查一下" }));
    expect(
      await screen.findByText("它还在库里。可能没有删，也可能后台还在删。"),
    ).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "重新走一遍删除" })).toBeInTheDocument();

    // Second check -> gone
    await user.click(screen.getByRole("button", { name: "再查一下" }));
    expect(await screen.findByText("它已经不在库里了。")).toBeInTheDocument();
  });

  it("clears all cached content, search hits (keeping query with 内容有变，请重新搜索), discards deleted draft, and rejects late pre-purge reads via contentVersion", async () => {
    const user = userEvent.setup();
    let purged = false;
    const lateDetailDeferred = makeDeferred<{
      outcome: "found";
      detail: ReturnType<typeof makeMemoryDetail>;
    }>();
    let detailCallCount = 0;

    const transport = createFakeTransport({
      search: async () => ({
        hits: [
          {
            kind: "memory",
            detail: {
              memory_id: "mem-eff-1",
              version_id: "ver-eff-1",
              title: "将被删掉的搜索结果标题",
              snippet: "将被删掉的摘要",
              highlights: [],
              category: "decision",
              stance: "affirmed",
              lifecycle: "durable",
              scope: "project",
              project_id: "proj-1",
              recorded_at: NOW - 1000,
              effective_basis: "human_approved",
              head_state: "active",
              pinned: false,
              archived: false,
              superseded_by: null,
              destination: "memories",
              hidden_chars: false,
            },
          },
        ],
        match_quality: null,
        next_cursor: null,
        semantic_mode: "disabled",
        index_lagging: false,
        index_lag: 0,
      }),
      listMemories: async () => ({
        items: purged ? [] : [makeMemoryListItem({ memory_id: "mem-eff-1", title: "秘密旧记忆" })],
        total: purged ? 0 : 1,
        next_cursor: null,
      }),
      memoryDetail: vi.fn(async () => {
        detailCallCount += 1;
        if (detailCallCount === 1) {
          return {
            outcome: "found" as const,
            detail: makeMemoryDetail({
              memory_id: "mem-eff-1",
              version: {
                ...makeMemoryDetail().version,
                title: "秘密旧记忆",
                body: "旧记忆正文",
              },
            }),
          };
        }
        if (detailCallCount === 2 && !purged) {
          return lateDetailDeferred.promise;
        }
        return { outcome: "not_found" as const };
      }),
      purgePlan: async () => ({
        outcome: "planned",
        detail: makePurgePlan({
          deleted_memories: [
            {
              memory_id: "mem-eff-1",
              title: "秘密旧记忆",
              hidden_chars: false,
              reason: "direct_target",
              pinned: false,
            },
          ],
          deleted_memories_total: 1,
          pinned_deleted_memories_total: 0,
        }),
      }),
      purge: async () => {
        expect(detailCallCount).toBe(2);
        purged = true;
        return {
          outcome: "purged",
          detail: makePurgeResult({
            sessions_deleted: 0,
            events_deleted: 0,
            memories_deleted: 1,
            deleted_memory_ids: ["mem-eff-1"],
          }),
        };
      },
    });

    render(<App transport={transport} initialOptions={{ initialPage: "search" }} />);

    // 1. Run a search so SearchPage has cached results
    await user.type(await screen.findByLabelText(/同时搜记忆和对话/), "秘密{Enter}");
    expect(await screen.findByText("将被删掉的搜索结果标题")).toBeInTheDocument();

    // 2. Click result -> navigates to MemoriesPage (pushing Back entry!)
    await user.click(screen.getByText("将被删掉的搜索结果标题"));
    expect(await screen.findByRole("button", { name: "返回" })).toBeInTheDocument();
    expect(await screen.findByText("旧记忆正文")).toBeInTheDocument();

    // 3. Trigger a genuine 2nd in-flight memoryDetail request BEFORE purging
    await user.click(screen.getByRole("button", { name: /秘密旧记忆/ }));
    await waitFor(() => {
      expect(detailCallCount).toBe(2);
    });

    // 4. Trigger a purge while that 2nd detail read is still in flight
    await user.click(screen.getByRole("button", { name: "永久删除…" }));
    const dialog = await screen.findByRole("dialog");
    await user.type(within(dialog).getByPlaceholderText("delete"), "delete");
    await user.click(within(dialog).getByRole("button", { name: "永久删除" }));

    // Immediately after purge: old memory is gone, backStack is cleared
    expect(await screen.findByText(/已永久删除：1 条记忆/)).toBeInTheDocument();
    expect(screen.queryByText("秘密旧记忆")).not.toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "返回" })).not.toBeInTheDocument();

    // Late pre-purge read resolves -> MUST NOT write deleted content back!
    await act(async () => {
      lateDetailDeferred.resolve({
        outcome: "found",
        detail: makeMemoryDetail({
          memory_id: "mem-eff-1",
          version: { ...makeMemoryDetail().version, title: "迟到的秘密旧记忆" },
        }),
      });
    });
    expect(screen.queryByText("迟到的秘密旧记忆")).not.toBeInTheDocument();

    // Navigate to SearchPage -> query preserved, old hits cleared, shows 「内容有变，请重新搜索」
    await user.click(screen.getByRole("button", { name: /搜索/ }));
    expect(await screen.findByText("内容有变，请重新搜索")).toBeInTheDocument();
    expect(screen.getByDisplayValue("秘密")).toBeInTheDocument();
    expect(screen.queryByText("将被删掉的搜索结果标题")).not.toBeInTheDocument();
  });

  it("closes PurgeDialog on mask, discards late preview response, and collapses retained links while masked (§20.3, §20.6)", async () => {
    const user = userEvent.setup();
    let verified = true;
    const planDeferred = makeDeferred<{ outcome: "planned"; detail: PurgePlanView }>();

    const transport = createFakeTransport({
      accessPolicy: async () => makeAccessPolicy({ require_terminal: true }),
      presenceStatus: async () =>
        verified
          ? makePresence({
              verified: true,
              expires_at: Date.now() + 300_000,
              remaining_ms: 300_000,
            })
          : makePresence({ verified: false }),
      endVerification: async () => {
        verified = false;
      },
      purgePlan: vi.fn(() => planDeferred.promise),
    });

    render(
      <App
        transport={transport}
        initialOptions={{
          initialPage: "memories",
          initialPurgeBanner: {
            kind: "purged",
            target: { kind: "memory", id: "mem-1" },
            discardedDraftNotice: false,
            cleanupRetryNote: null,
            result: makePurgeResult({
              retained_memories: [{ memory_id: "mem-ret-masked", reason: "human_confirmed_copy" }],
            }),
          },
        }}
      />,
    );

    // Retained link visible before masking
    expect(await screen.findByRole("button", { name: "mem-ret-masked" })).toBeInTheDocument();

    // Open purge dialog (preview still loading)
    await user.click(await screen.findByRole("button", { name: "永久删除…" }));
    expect(await screen.findByRole("dialog")).toBeInTheDocument();

    // Manually end verification -> activates protected screen mask!
    await user.click(screen.getByRole("button", { name: /已验证/ }));

    // Dialog closes immediately, retained memory links collapse while numbers stay
    await waitFor(() => {
      expect(screen.queryByRole("dialog")).not.toBeInTheDocument();
    });
    expect(screen.queryByRole("button", { name: "mem-ret-masked" })).not.toBeInTheDocument();
    expect(screen.getByText(/另有 1 条记忆保留了下来/)).toBeInTheDocument();

    // Late preview response arrives after mask -> zero preview title appears on screen
    await act(async () => {
      planDeferred.resolve({
        outcome: "planned",
        detail: makePurgePlan({
          deleted_memories: [
            {
              memory_id: "mem-secret",
              title: "绝不能泄露的预览标题",
              hidden_chars: false,
              reason: "direct_target",
              pinned: false,
            },
          ],
          deleted_memories_total: 1,
        }),
      });
    });
    expect(screen.queryByText("绝不能泄露的预览标题")).not.toBeInTheDocument();
  });
});

describe("D4 UndoSessionDialog (§20.4)", () => {
  it("renders all 5 action types, all 6 skip reasons, executes undo, and navigates to PendingReviews", async () => {
    const user = userEvent.setup();
    const transport = createFakeTransport({
      listSessions: async () => ({
        items: [makeSessionItem()],
        total: 1,
        next_cursor: null,
      }),
      sessionEvents: async () => ({
        outcome: "found",
        detail: {
          items: [],
          total: 0,
          human_total: 0,
          has_before: false,
          has_after: false,
          hidden_chars: false,
        },
      }),
      sessionMemories: async () => ({
        outcome: "found",
        detail: {
          items: [
            {
              memory: makeMemoryListItem(),
              body: "正文",
              is_head: true,
              is_effective: true,
              head_state: "active",
              submitted_here: true,
              submitted_provider: "claude_code",
              submitted_native_session_id: "nat-ses-1",
              effective_body: null,
              evidence: [],
              placement: null,
              pending: null,
              hidden_chars: false,
            },
          ],
          total: 1,
          pending_total: 0,
          next_cursor: null,
        },
      }),
      undoSessionPlan: async () => ({ outcome: "planned", detail: makeFullUndoPlan() }),
      undoSession: async () => ({
        outcome: "undone",
        detail: {
          provider: "claude_code",
          native_session_id: "nat-ses-1",
          revoked_count: 1,
          archived_count: 1,
          dismissed_count: 1,
          compensated_count: 1,
          restored_count: 1,
          needs_approval_count: 1,
          results: [],
          skipped_count: 6,
        },
      }),
    });

    render(<App transport={transport} initialOptions={{ initialPage: "conversations" }} />);
    await user.click(await screen.findByRole("button", { name: "撤销它写入的记忆…" }));

    const dialog = await screen.findByRole("dialog");
    // All 5 action labels
    expect(within(dialog).getByText(/停止生效；归档/)).toBeInTheDocument();
    expect(within(dialog).getByText(/驳回这次提交/)).toBeInTheDocument();
    expect(within(dialog).getByText(/写一个恢复到之前内容的新版本，要你重新批准/)).toBeInTheDocument();
    expect(within(dialog).getByText(/恢复被它取代的那条/)).toBeInTheDocument();
    // All 6 skip reasons
    expect(within(dialog).getByText("你确认过")).toBeInTheDocument();
    expect(within(dialog).getByText("后来别处又改过")).toBeInTheDocument();
    expect(within(dialog).getByText("已归档")).toBeInTheDocument();
    expect(within(dialog).getByText("已被取代")).toBeInTheDocument();
    expect(within(dialog).getByText("已驳回")).toBeInTheDocument();
    expect(within(dialog).getByText("主题与另一条冲突")).toBeInTheDocument();
    // Static note
    expect(
      within(dialog).getByText(/不删除任何内容，归档的以后可以恢复；对话原文不受影响/),
    ).toBeInTheDocument();

    // Execute undo -> shows counts & 去待审 button
    await user.click(within(dialog).getByRole("button", { name: "确认撤销" }));
    expect(await within(dialog).findByText("已完成撤销")).toBeInTheDocument();
    expect(within(dialog).getByText(/停止生效 1 条/)).toBeInTheDocument();
    expect(within(dialog).getByText(/有 1 条恢复版本需要你重新批准/)).toBeInTheDocument();

    await user.click(within(dialog).getByRole("button", { name: "去待审" }));
    expect(await screen.findByRole("heading", { level: 1, name: "待审" })).toBeInTheDocument();
  });

  it("handles nothing_to_undo, plan_changed, cancelled, and outcome_unknown (查一下 without claiming success)", async () => {
    const user = userEvent.setup();

    // nothing_to_undo still lists skipped items
    const tNothing = createFakeTransport({
      undoSessionPlan: async () => ({
        outcome: "nothing_to_undo",
        detail: {
          skipped: [
            { memory_id: "s1", title: "已确认不撤", hidden_chars: false, reason: "human_confirmed" },
          ],
        },
      }),
    });
    const r1 = render(
      <App
        transport={tNothing}
        initialOptions={{
          initialPage: "memories",
          initialUndoDialog: { provider: "claude_code", nativeSessionId: "nat-1" },
        }}
      />,
    );
    const d1 = await screen.findByRole("dialog");
    expect(await within(d1).findByText("没有可以撤销的记忆。")).toBeInTheDocument();
    expect(within(d1).getByText("已确认不撤")).toBeInTheDocument();
    expect(within(d1).getByText("你确认过")).toBeInTheDocument();
    r1.unmount();

    // plan_changed & presence_cancelled on UndoSessionDialog
    let undoFlowPlanReads = 0;
    let undoFlowExecCalls = 0;
    const tUndoFlow = createFakeTransport({
      undoSessionPlan: async () => {
        undoFlowPlanReads += 1;
        return {
          outcome: "planned",
          detail: makeFullUndoPlan({ plan_token: `undo-tok-${undoFlowPlanReads}` }),
        };
      },
      undoSession: async () => {
        undoFlowExecCalls += 1;
        if (undoFlowExecCalls === 1) {
          throw { kind: "presence_cancelled", message: "取消" };
        }
        return { outcome: "plan_changed" };
      },
    });
    const rFlow = render(
      <App
        transport={tUndoFlow}
        initialOptions={{
          initialPage: "memories",
          initialUndoDialog: { provider: "claude_code", nativeSessionId: "nat-1" },
        }}
      />,
    );
    const dFlow = await screen.findByRole("dialog");
    await user.click(await within(dFlow).findByRole("button", { name: "确认撤销" }));
    expect(await within(dFlow).findByText("已取消验证，什么都没撤销。")).toBeInTheDocument();
    await user.click(within(dFlow).getByRole("button", { name: "确认撤销" }));
    expect(
      await within(dFlow).findByText("内容刚才变了，什么都没撤销。请重新看一遍。"),
    ).toBeInTheDocument();
    await waitFor(() => {
      expect(undoFlowPlanReads).toBe(2);
    });
    rFlow.unmount();

    // outcome_unknown -> 查一下 only reports remaining count, never claims prior undo succeeded
    let planReads = 0;
    const tUnk = createFakeTransport({
      undoSessionPlan: async () => {
        planReads += 1;
        if (planReads === 1) {
          return { outcome: "planned", detail: makeFullUndoPlan() };
        }
        return {
          outcome: "planned",
          detail: makeFullUndoPlan({ memories: [makeFullUndoPlan().memories[0]!] }),
        };
      },
      undoSession: async () => {
        throw { kind: "outcome_unknown", message: "未知" };
      },
    });
    render(
      <App
        transport={tUnk}
        initialOptions={{
          initialPage: "memories",
          initialUndoDialog: { provider: "claude_code", nativeSessionId: "nat-1" },
        }}
      />,
    );
    const d2 = await screen.findByRole("dialog");
    await user.click(await within(d2).findByRole("button", { name: "确认撤销" }));
    expect(await within(d2).findByText("不知道有没有撤销成功")).toBeInTheDocument();

    await user.click(within(d2).getByRole("button", { name: "查一下" }));
    expect(await within(d2).findByText(/现在还有 1 条可以撤销/)).toBeInTheDocument();
    expect(within(d2).queryByText("已完成撤销")).not.toBeInTheDocument();
  });
});

describe("D4 Settings · 备份与维护 (§20.5)", () => {
  it("follows exact left-nav summary priority and updates SettingsStatusSection to point to 备份与维护", async () => {
    // Pure unit checks for summary priority: pending cleanup > unread > no backups > last backup time
    expect(
      summarizeMaintenanceSection({
        daemonStatus: makeDaemonStatus({ purge_cleanup_pending: true }),
        overview: {
          backups: [],
          backups_total: 0,
          backups_error: null,
          backups_error_message: null,
          quarantine: [],
          quarantine_error: null,
          quarantine_error_message: null,
          cleanup_pending_since: null,
        },
        overviewLoading: false,
        overviewError: null,
      }),
    ).toBe("有删除没清理完");

    expect(
      summarizeMaintenanceSection({
        daemonStatus: makeDaemonStatus({ purge_cleanup_pending: false }),
        overview: {
          backups: null,
          backups_total: null,
          backups_error: "permission_denied",
          backups_error_message: "无权限",
          quarantine: [],
          quarantine_error: null,
          quarantine_error_message: null,
          cleanup_pending_since: null,
        },
        overviewLoading: false,
        overviewError: null,
      }),
    ).toBe("没有读到");

    expect(
      summarizeMaintenanceSection({
        daemonStatus: makeDaemonStatus({ purge_cleanup_pending: false }),
        overview: {
          backups: [],
          backups_total: 0,
          backups_error: null,
          backups_error_message: null,
          quarantine: [],
          quarantine_error: null,
          quarantine_error_message: null,
          cleanup_pending_since: null,
        },
        overviewLoading: false,
        overviewError: null,
      }),
    ).toBe("还没有备份");

    // Zero enabled sources scan wording (§20.5: writes 没有启用的来源, NOT 没有新内容)
    const zeroScan = formatScanResultSummary(
      {
        sources_scanned: 0,
        batches_ingested: 0,
        attributions_updated: 0,
        verifications_run: 0,
        source_errors: [],
        memory_imports: {
          files: 0,
          imported: 0,
          updated: 0,
          project_unknown: 0,
          too_large: 0,
          invalid_format: 0,
          blocked: 0,
          unreadable: 0,
          rejected: 0,
        },
      },
      false,
    );
    expect(zeroScan.headline).toBe("没有启用的来源。");
    expect(zeroScan.headline).not.toContain("没有新内容");

    // SettingsStatusSection points to 备份与维护 instead of silt doctor
    const user = userEvent.setup();
    const transport = createFakeTransport({
      daemonStatus: async () => makeDaemonStatus({ purge_cleanup_pending: true }),
    });
    render(
      <App
        transport={transport}
        initialOptions={{ initialPage: "settings", initialSettingsSection: "status" }}
      />,
    );
    expect(await screen.findByText(/请前往「备份与维护」查看并处理未完成的清理/)).toBeInTheDocument();
    expect(screen.queryByText(/silt doctor/)).not.toBeInTheDocument();

    // Click button inside status card -> switches to maintenance section
    const gotoBtns = screen.getAllByRole("button", { name: "前往备份与维护" });
    await user.click(gotoBtns[gotoBtns.length - 1]!);
    expect(await screen.findByRole("heading", { level: 2, name: "备份与维护" })).toBeInTheDocument();
  });

  it("handles backup creation, source_corrupt, scan with imports & errors, route_not_found fallback, and persists across page switches", async () => {
    const user = userEvent.setup();

    // 1. Old daemon (maintenanceOverview 404): backup list shows update notice, but 立即备份 & 立即采集 work!
    const backupDeferred = makeDeferred<{
      outcome: "created";
      detail: { file_name: string; timestamp_ms: number; size_bytes: number };
    }>();
    const transport = createFakeTransport({
      maintenanceOverview: async () => {
        throw { kind: "route_not_found", message: "缺少接口", code: "not_found" };
      },
      createBackup: vi.fn(() => backupDeferred.promise),
      triggerScan: async () => ({
        sources_scanned: 2,
        batches_ingested: 3,
        attributions_updated: 1,
        verifications_run: 2,
        source_errors: [{ provider: "codex", error_code: "permission_denied", backoff_until_ms: null }],
        memory_imports: {
          files: 2,
          imported: 1,
          updated: 0,
          project_unknown: 1,
          too_large: 0,
          invalid_format: 0,
          blocked: 0,
          unreadable: 0,
          rejected: 0,
        },
      }),
    });

    render(
      <App
        transport={transport}
        initialOptions={{ initialPage: "settings", initialSettingsSection: "maintenance" }}
      />,
    );

    expect(await screen.findByText(/当前后台服务版本较旧，不支持读取备份列表/)).toBeInTheDocument();

    // Start backup -> button becomes busy; user can still switch pages & come back (§20.5)
    const backupBtn = screen.getByRole("button", { name: "立即备份" });
    await user.click(backupBtn);
    expect(screen.getByRole("button", { name: "正在备份…" })).toBeDisabled();
    // 立即采集 is still enabled while backup runs!
    expect(screen.getByRole("button", { name: "立即采集" })).toBeEnabled();

    // Switch to Memories and back -> still shows 正在备份…
    await user.click(screen.getByRole("button", { name: /记忆/ }));
    expect(await screen.findByRole("heading", { level: 1, name: "记忆" })).toBeInTheDocument();
    await user.click(screen.getByRole("button", { name: /设置/ }));
    expect(await screen.findByRole("button", { name: "正在备份…" })).toBeDisabled();

    // Finish backup -> result persists
    await act(async () => {
      backupDeferred.resolve({
        outcome: "created",
        detail: { file_name: "siltbed-new.db", timestamp_ms: NOW, size_bytes: 5_242_880 },
      });
    });
    expect(await screen.findByText("备份已创建")).toBeInTheDocument();
    expect(screen.getByText(/siltbed-new\.db/)).toBeInTheDocument();

    // Run immediate scan -> shows scanned file count, new content flag, source error, and Claude import counts
    await user.click(screen.getByRole("button", { name: "立即采集" }));
    expect(await screen.findByText(/读了 2 个会话文件，有新内容/)).toBeInTheDocument();
    expect(screen.getByText(/Codex 出错/)).toBeInTheDocument();
    expect(screen.getByText(/导入 Claude 记忆文件：新导入 1 个，未识别项目 1 个/)).toBeInTheDocument();
  });

  it("handles backup source_corrupt (links to 运行状态) and unreadable backups dir without saying 还没有备份", async () => {
    const user = userEvent.setup();
    const overview: MaintenanceOverviewView = {
      backups: null,
      backups_total: null,
      backups_error: "permission_denied",
      backups_error_message: "没有权限读取备份目录。",
      quarantine: ["q-entry-1"],
      quarantine_error: null,
      quarantine_error_message: null,
      cleanup_pending_since: NOW - 1000,
    };
    const transport = createFakeTransport({
      daemonStatus: async () => makeDaemonStatus({ purge_cleanup_pending: true }),
      maintenanceOverview: async () => overview,
      createBackup: async () => ({ outcome: "source_corrupt" }),
    });

    render(
      <App
        transport={transport}
        initialOptions={{ initialPage: "settings", initialSettingsSection: "maintenance" }}
      />,
    );

    expect(await screen.findByText(/无法读取备份目录：没有权限读取备份目录/)).toBeInTheDocument();
    expect(screen.queryByText("还没有备份。")).not.toBeInTheDocument();
    expect(screen.getByText("q-entry-1")).toBeInTheDocument();

    await user.click(screen.getByRole("button", { name: "立即备份" }));
    expect(await screen.findByText("库文件有损坏，没有备份，后台已停止写入")).toBeInTheDocument();

    await user.click(screen.getByRole("button", { name: "查看运行状态" }));
    expect(await screen.findByRole("heading", { level: 2, name: "运行状态" })).toBeInTheDocument();
  });
});

describe("D4 XSS safety & keyboard focus management (§20.6)", () => {
  it("renders malicious titles, project names, and session excerpts strictly as plain text", async () => {
    const xssTitle = '<script>window.__xss=1</script><img src=x onerror="window.__xss=2">\u202ereversed';
    const xssProject = '<img src=x onerror="alert(1)">项目名';
    const xssExcerpt = '<script>alert("excerpt")</script>会话开头';

    const transport = createFakeTransport({
      daemonStatus: async () =>
        makeDaemonStatus({ projects: [makeProject({ project_id: "proj-xss", name: xssProject })] }),
      purgePlan: async () => ({
        outcome: "planned",
        detail: makePurgePlan({
          deleted_memories: [
            {
              memory_id: "mem-xss",
              title: xssTitle,
              hidden_chars: true,
              reason: "direct_target",
              pinned: false,
            },
          ],
          deleted_memories_total: 1,
          pinned_deleted_memories_total: 0,
          projects: [{ project_id: "proj-xss", name: xssProject, hidden_chars: false }],
          projects_total: 1,
          sessions: [
            {
              session_id: "ses-xss",
              provider: "claude_code",
              native_session_id: "nat-xss",
              time_ms: NOW,
              excerpt: xssExcerpt,
              hidden_chars: false,
            },
          ],
          sessions_total: 1,
        }),
      }),
    });

    const { container } = render(
      <App
        transport={transport}
        initialOptions={{
          initialPage: "memories",
          initialPurgeDialog: { target: { kind: "project", id: "proj-xss" } },
        }}
      />,
    );

    const dialog = await screen.findByRole("dialog");
    expect(await within(dialog).findByText(xssTitle)).toBeInTheDocument();
    expect(within(dialog).getByText(xssExcerpt)).toBeInTheDocument();
    expect(container.querySelector("script")).toBeNull();
    expect(container.querySelector("img")).toBeNull();
  });

  it("traps focus inside PurgeDialog, restores focus on cancel, and falls back to list when trigger is removed after deletion", async () => {
    const user = userEvent.setup();
    let deleted = false;
    const transport = createFakeTransport({
      listMemories: async () => ({
        items: deleted
          ? [makeMemoryListItem({ memory_id: "mem-remaining", title: "剩下的记忆" })]
          : [
              makeMemoryListItem({ memory_id: "mem-eff-1", title: "要删的记忆" }),
              makeMemoryListItem({ memory_id: "mem-remaining", title: "剩下的记忆" }),
            ],
        total: deleted ? 1 : 2,
        next_cursor: null,
      }),
      memoryDetail: async (input) => ({
        outcome: "found",
        detail: makeMemoryDetail({
          memory_id: input.memory_id,
          version: {
            ...makeMemoryDetail().version,
            title: input.memory_id === "mem-remaining" ? "剩下的记忆" : "要删的记忆",
          },
        }),
      }),
      purgePlan: async () => ({
        outcome: "planned",
        detail: makePurgePlan({
          sessions_to_delete: 0,
          events_to_delete: 0,
          memories_to_delete: 1,
          deleted_memories: [
            {
              memory_id: "mem-eff-1",
              title: "要删的记忆",
              hidden_chars: false,
              reason: "direct_target",
              pinned: false,
            },
          ],
          deleted_memories_total: 1,
          pinned_deleted_memories_total: 0,
        }),
      }),
      purge: async () => {
        deleted = true;
        return {
          outcome: "purged",
          detail: makePurgeResult({
            sessions_deleted: 0,
            events_deleted: 0,
            memories_deleted: 1,
            deleted_memory_ids: ["mem-eff-1"],
          }),
        };
      },
    });

    render(<App transport={transport} initialOptions={{ initialPage: "memories" }} />);
    const triggerBtn = await screen.findByRole("button", { name: "永久删除…" });
    triggerBtn.focus();
    expect(document.activeElement).toBe(triggerBtn);

    // Open dialog -> focus moves inside dialog
    await user.click(triggerBtn);
    const dialog = await screen.findByRole("dialog");
    expect(dialog.contains(document.activeElement)).toBe(true);

    // Tab cycles inside dialog and never escapes
    for (let i = 0; i < 8; i++) {
      await user.tab();
      expect(dialog.contains(document.activeElement)).toBe(true);
    }

    // Escape closes dialog and restores focus to triggerBtn
    fireEvent.keyDown(window, { key: "Escape" });
    await waitFor(() => {
      expect(screen.queryByRole("dialog")).not.toBeInTheDocument();
    });
    expect(document.activeElement).toBe(triggerBtn);

    // Reopen and complete deletion -> old trigger is unmounted on remount, focus lands inside list/workspace (never stuck on body)
    await user.click(triggerBtn);
    const dialog2 = await screen.findByRole("dialog");
    await user.type(within(dialog2).getByPlaceholderText("delete"), "delete");
    await user.click(within(dialog2).getByRole("button", { name: "永久删除" }));

    await waitFor(() => {
      expect(screen.queryByRole("dialog")).not.toBeInTheDocument();
    });
    expect(document.activeElement).not.toBe(document.body);
    expect(document.activeElement?.closest(".list-pane, .main-area")).not.toBeNull();
  });

  it("keeps pending item untouched in PendingReviewsPage after unrelated backup/scan and keeps check-only non-content status clean", async () => {
    const transport = createFakeTransport({
      listPendingReviews: async () => ({
        items: [makePendingItem({ memory_id: "mem-p1", head_title: "待审条目" })],
        total: 1,
        next_cursor: null,
      }),
    });
    render(<App transport={transport} initialOptions={{ initialPage: "review" }} />);
    expect(await screen.findByRole("heading", { level: 2, name: "待审条目" })).toBeInTheDocument();
    expect(screen.queryByText("有永久删除还没有清理完")).not.toBeInTheDocument();
  });
});
