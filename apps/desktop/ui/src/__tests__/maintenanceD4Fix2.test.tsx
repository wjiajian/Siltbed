import { act, render, screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { afterEach, describe, expect, it, vi } from "vitest";
import { App } from "../App";
import type {
  MaintenanceOverviewView,
  PurgeExecuteOutcomeView,
  PurgePlanOutcomeView,
  PurgePlanView,
  PurgeResultView,
  ScanResultView,
  UndoPlanView,
  UndoSessionOutcomeView,
} from "../bindings";
import {
  createFakeTransport,
  makeAccessPolicy,
  makeDaemonStatus,
  makeMemoryDetail,
  makeMemoryListItem,
  makePendingItem,
  makePresence,
} from "./testHelpers";

function makeDeferred<T>() {
  let resolve!: (value: T) => void;
  let reject!: (reason?: unknown) => void;
  const promise = new Promise<T>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

function makePlan(overrides: Partial<PurgePlanView> = {}): PurgePlanView {
  return {
    plan_token: "fix2-tok-1",
    sessions_to_delete: 0,
    events_to_delete: 0,
    memories_to_delete: 1,
    projects_to_scrub: 0,
    sessions_to_scrub_text: 0,
    events_sharing_text: 0,
    deleted_memories: [
      {
        memory_id: "mem-eff-1",
        title: "待删记忆",
        hidden_chars: false,
        reason: "direct_target",
        pinned: false,
      },
    ],
    deleted_memories_total: 1,
    pinned_deleted_memories_total: 0,
    superseded_to_archive: [],
    superseded_to_archive_total: 0,
    retained_memories: [],
    retained_memories_total: 0,
    projects: [],
    projects_total: 0,
    sessions: [],
    sessions_total: 0,
    events: [],
    events_total: 0,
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

function makeIncompleteCleanupDetail() {
  return {
    index_caught_up: { outcome: "done" as const },
    truth_wal_truncated: { outcome: "failed" as const, detail: { reason: "wal_checkpoint_busy" } },
    index_wal_truncated: { outcome: "done" as const },
    vectors_cleaned: { outcome: "done" as const },
    new_backup: { outcome: "done" as const },
    old_backups_removed: { outcome: "failed" as const, detail: { reason: "backup_delete_failed" } },
    pending_flag_cleared: {
      outcome: "skipped" as const,
      detail: { reason: "previous_steps_incomplete" },
    },
    quarantine_listed: { outcome: "done" as const },
    undeleted_backups: ["siltbed-old-1.db"],
    backups_unverified: false,
    quarantine_entries: ["quarantine-keep-me"],
    vectors_not_reported: false,
    has_quarantine_entries: true,
  };
}

function makeIncompleteResult(overrides: Partial<PurgeResultView> = {}): PurgeResultView {
  return {
    sessions_deleted: 1,
    events_deleted: 20,
    memories_deleted: 2,
    projects_scrubbed: 0,
    sessions_text_purged: 0,
    verbatim_memories_revoked: 0,
    wal_truncated: false,
    deleted_memory_ids: ["mem-eff-1", "mem-eff-2"],
    superseded_archived_ids: [],
    retained_memories: [{ memory_id: "mem-keep-1", reason: "human_confirmed_copy" }],
    cleanup: {
      state: "incomplete",
      detail: makeIncompleteCleanupDetail(),
    },
    ...overrides,
  };
}

function makeCompleteResult(overrides: Partial<PurgeResultView> = {}): PurgeResultView {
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

function makeUndoPlan(overrides: Partial<UndoPlanView> = {}): UndoPlanView {
  return {
    plan_token: "undo-fix2-tok",
    provider: "claude_code",
    native_session_id: "nat-1",
    needs_approval_count: 1,
    memories: [
      {
        memory_id: "m-undo-1",
        title: "需要撤销的记忆",
        hidden_chars: false,
        actions: [
          {
            outcome: "write_compensating_version",
            detail: { base_version_id: "v0", source_version_id: "v1" },
          },
        ],
        needs_approval: true,
      },
    ],
    skipped: [],
    ...overrides,
  };
}

function makeScanReport(overrides: Partial<ScanResultView> = {}): ScanResultView {
  return {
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
    ...overrides,
  };
}

function makeOverview(
  overrides: Partial<MaintenanceOverviewView> = {},
): MaintenanceOverviewView {
  return {
    backups: [],
    backups_total: 0,
    backups_error: null,
    backups_error_message: null,
    quarantine: [],
    quarantine_error: null,
    quarantine_error_message: null,
    cleanup_pending_since: null,
    ...overrides,
  };
}

const INCOMPLETE_BANNER = {
  kind: "purged" as const,
  target: { kind: "session" as const, id: "sess" },
  result: makeIncompleteResult(),
  discardedDraftNotice: false,
  cleanupRetryNote: null,
};

const DEFERRED_BANNER = {
  kind: "purged" as const,
  target: { kind: "event" as const, id: "evt-1" },
  result: makeCompleteResult({
    sessions_deleted: 0,
    events_deleted: 1,
    memories_deleted: 1,
    cleanup: { state: "deferred" },
  }),
  discardedDraftNotice: false,
  cleanupRetryNote: null,
};

const UNKNOWN_BANNER = {
  kind: "unknown" as const,
  target: { kind: "memory" as const, id: "mem-eff-1" },
  checkStatus: "idle" as const,
  checkError: null,
  discardedDraftNotice: false,
};

afterEach(() => {
  vi.useRealTimers();
});

describe("D4 UI review fixes (ui4-fix2)", () => {
  // -------------------------------------------------------------------------
  // Fix #1: Merged project scope wording, full group listing, exact ID lookup
  // -------------------------------------------------------------------------
  it("Fix #1a: selecting a merged-in project describes the full merged group accurately without reversing direction", async () => {
    const user = userEvent.setup();
    const projects = [
      {
        project_id: "proj-1",
        name: "主项目",
        kind: "repo" as const,
        merged_into: null,
        path_aliases: [],
      },
      {
        project_id: "proj-2",
        name: "已并入的旧项目",
        kind: "repo" as const,
        merged_into: "proj-1",
        path_aliases: [],
      },
    ];
    const transport = createFakeTransport({
      daemonStatus: async () => makeDaemonStatus({ projects }),
      purgePlan: async () => ({
        outcome: "planned",
        detail: makePlan({
          projects_total: 2,
          projects_to_scrub: 2,
          projects: projects.map(({ project_id, name }) => ({
            project_id,
            name,
            hidden_chars: false,
          })),
        }),
      }),
    });

    render(<App transport={transport} initialOptions={{ initialPage: "memories" }} />);
    await user.selectOptions(await screen.findByLabelText("按项目筛选记忆"), "proj-2");
    await user.click(await screen.findByRole("button", { name: "永久删除整个项目…" }));

    const dialog = await screen.findByRole("dialog");
    const card = within(dialog).getByRole("region", { name: "要删什么" });
    expect(card).toHaveTextContent("已并入的旧项目");
    expect(card).toHaveTextContent("连同合并在一起的 1 个项目");
    expect(card).not.toHaveTextContent("含已并入的");

    // Full group names are visible inside the dialog without needing to expand
    expect(within(dialog).getByText("主项目")).toBeInTheDocument();
    expect(within(dialog).getAllByText("已并入的旧项目").length).toBeGreaterThanOrEqual(1);

    // Fixed warning sentence explains the whole merged group including the target it merged into
    expect(
      within(dialog).getByText(
        "和它合并在一起的项目会一起删，包括它并入的那个；以后在同一目录开的新会话，会当作新项目重新采集。",
      ),
    ).toBeInTheDocument();
    expect(within(dialog).queryByText(/并入它的项目一起删/)).not.toBeInTheDocument();
  });

  it("Fix #1b: when target is missing from preview arrays (>20 items), uses targetHint or target.id instead of array[0] and shows 另有 N 个", async () => {
    const user = userEvent.setup();
    const transport = createFakeTransport({
      purgePlan: async () => ({
        outcome: "planned",
        detail: makePlan({
          projects_total: 23,
          projects_to_scrub: 23,
          projects: Array.from({ length: 20 }, (_, i) => ({
            project_id: `other-${i}`,
            name: `同组项目${i}`,
            hidden_chars: false,
          })),
        }),
      }),
    });

    render(<App transport={transport} initialOptions={{ initialPage: "memories" }} />);
    await user.selectOptions(await screen.findByLabelText("按项目筛选记忆"), "proj-1");
    await user.click(await screen.findByRole("button", { name: "永久删除整个项目…" }));

    const dialog = await screen.findByRole("dialog");
    const card = within(dialog).getByRole("region", { name: "要删什么" });
    // Uses targetHint ("示例项目"), NOT projects[0] ("同组项目0")
    expect(card).toHaveTextContent("示例项目");
    expect(card).not.toHaveTextContent("同组项目0");
    expect(card).toHaveTextContent("连同合并在一起的 22 个项目");
    // Lists all 20 from plan and writes 「另有 3 个」
    expect(within(dialog).getByText("同组项目0")).toBeInTheDocument();
    expect(within(dialog).getByText("同组项目19")).toBeInTheDocument();
    expect(within(dialog).getByText(/另有 3 个/)).toBeInTheDocument();
  });

  it("Fix #1c: session and event targets never fall back to plan.sessions[0] / plan.events[0] when target ID is absent", async () => {
    const transport = createFakeTransport({
      purgePlan: async () => ({
        outcome: "planned",
        detail: makePlan({
          sessions_total: 1,
          sessions_to_delete: 1,
          sessions: [
            {
              session_id: "unrelated-sess",
              provider: "claude_code",
              native_session_id: "nat-unrelated",
              time_ms: Date.now(),
              excerpt: "不该冒充目标的会话摘要",
              hidden_chars: false,
            },
          ],
          events_total: 1,
          events_to_delete: 1,
          events: [
            {
              event_id: "unrelated-evt",
              provider: "claude_code",
              native_session_id: "nat-unrelated",
              time_ms: Date.now(),
              excerpt: "不该冒充目标的消息摘要",
              hidden_chars: false,
            },
          ],
        }),
      }),
    });

    const { unmount } = render(
      <App
        transport={transport}
        initialOptions={{
          initialPage: "memories",
          initialPurgeDialog: { target: { kind: "session", id: "target-sess-99" } },
        }}
      />,
    );
    const sessCard = await screen.findByRole("region", { name: "要删什么" });
    expect(sessCard).toHaveTextContent("target-sess-99");
    expect(sessCard).not.toHaveTextContent("不该冒充目标的会话摘要");
    unmount();

    render(
      <App
        transport={transport}
        initialOptions={{
          initialPage: "memories",
          initialPurgeDialog: { target: { kind: "event", id: "target-evt-99" } },
        }}
      />,
    );
    const evtCard = await screen.findByRole("region", { name: "要删什么" });
    expect(evtCard).toHaveTextContent("target-evt-99");
    expect(evtCard).not.toHaveTextContent("不该冒充目标的消息摘要");
  });

  // -------------------------------------------------------------------------
  // Fix #2: Truncated unknown purge stashes draft, verifies by memoryDetail,
  //         restores if found, discards if not_found, keeps stashed + retry on error
  // -------------------------------------------------------------------------
  it("Fix #2a: truncated unknown purge hides unrelated draft during verification, then restores it untouched when memoryDetail finds it", async () => {
    const user = userEvent.setup();
    const purgeTask = makeDeferred<PurgeExecuteOutcomeView>();
    const verifyTask = makeDeferred<
      { outcome: "found"; detail: ReturnType<typeof makeMemoryDetail> } | { outcome: "not_found" }
    >();
    const plan = makePlan({
      projects_to_scrub: 1,
      deleted_memories_total: 201,
      memories_to_delete: 201,
      deleted_memories: Array.from({ length: 200 }, (_, i) => ({
        memory_id: `other-${i}`,
        title: null,
        hidden_chars: false,
        reason: "project_scope" as const,
        pinned: false,
      })),
    });

    const transport = createFakeTransport({
      purgePlan: async () => ({ outcome: "planned", detail: plan }),
      purge: () => purgeTask.promise,
      maintenanceActivity: async () => ({ purge: true, backup: false, scan: false }),
      memoryDetail: vi.fn(async (input) => {
        if (input.memory_id === "mem-1") {
          return verifyTask.promise;
        }
        return { outcome: "found" as const, detail: makeMemoryDetail({ memory_id: input.memory_id }) };
      }),
    });

    render(
      <App
        transport={transport}
        initialOptions={{
          initialPage: "memories",
          initialPurgeDialog: { target: { kind: "project", id: "proj-2" } },
        }}
      />,
    );
    await user.type(await screen.findByPlaceholderText("delete"), "delete");
    await user.click(screen.getByRole("button", { name: "永久删除" }));
    await screen.findByText(/正在永久删除…/);

    // Switch to pending reviews and edit an unrelated memory
    await user.click(screen.getByRole("button", { name: /待审/ }));
    await user.click(await screen.findByRole("button", { name: "改后批准" }));
    await user.type(screen.getByLabelText("标题"), "无关草稿");
    expect(screen.getByLabelText("标题")).toHaveValue("默认标题无关草稿");

    // Purge settles as outcome_unknown with truncated plan
    await act(async () => {
      purgeTask.reject({ kind: "outcome_unknown", message: "未知" });
    });

    // While verifying via memoryDetail: draft is hidden (stashed), NOT silently discarded
    await waitFor(() => {
      expect(screen.queryByDisplayValue("默认标题无关草稿")).toBeNull();
    });
    expect(screen.getByText("正在核实未保存的修改草稿")).toBeInTheDocument();
    expect(screen.queryByText(/未保存修改草稿已丢弃/)).toBeNull();
    expect(transport.memoryDetail).toHaveBeenCalledWith({
      memory_id: "mem-1",
      version_id: null,
    });

    // Verification confirms the memory is still present -> draft is restored untouched!
    await act(async () => {
      verifyTask.resolve({
        outcome: "found",
        detail: makeMemoryDetail({ memory_id: "mem-1" }),
      });
    });

    expect(await screen.findByDisplayValue("默认标题无关草稿")).toBeInTheDocument();
    expect(screen.queryByText(/未保存修改草稿已丢弃/)).toBeNull();
  });

  it("Fix #2b: stashed draft stays hidden with retry button on memoryDetail error, and discards with notice when retry confirms not_found", async () => {
    const user = userEvent.setup();
    const purgeTask = makeDeferred<PurgeExecuteOutcomeView>();
    let verifyAttempt = 0;

    const plan = makePlan({
      projects_to_scrub: 1,
      deleted_memories_total: 201,
      memories_to_delete: 201,
      deleted_memories: Array.from({ length: 200 }, (_, i) => ({
        memory_id: `other-${i}`,
        title: null,
        hidden_chars: false,
        reason: "project_scope" as const,
        pinned: false,
      })),
    });

    const transport = createFakeTransport({
      purgePlan: async () => ({ outcome: "planned", detail: plan }),
      purge: () => purgeTask.promise,
      maintenanceActivity: async () => ({ purge: true, backup: false, scan: false }),
      memoryDetail: vi.fn(async (input) => {
        if (input.memory_id === "mem-1") {
          verifyAttempt += 1;
          if (verifyAttempt === 1) {
            throw { kind: "daemon_error", message: "后台暂时忙碌" };
          }
          return { outcome: "not_found" as const };
        }
        return { outcome: "found" as const, detail: makeMemoryDetail({ memory_id: input.memory_id }) };
      }),
    });

    render(
      <App
        transport={transport}
        initialOptions={{
          initialPage: "memories",
          initialPurgeDialog: { target: { kind: "project", id: "proj-2" } },
        }}
      />,
    );
    await user.type(await screen.findByPlaceholderText("delete"), "delete");
    await user.click(screen.getByRole("button", { name: "永久删除" }));
    await screen.findByText(/正在永久删除…/);

    await user.click(screen.getByRole("button", { name: /待审/ }));
    await user.click(await screen.findByRole("button", { name: "改后批准" }));
    await user.type(screen.getByLabelText("标题"), "待核实草稿");

    await act(async () => {
      purgeTask.reject({ kind: "outcome_unknown", message: "未知" });
    });

    // Verification failed -> draft stays stashed, NOT discarded, shows retry button
    expect(await screen.findByRole("button", { name: "重试" })).toBeInTheDocument();
    expect(screen.queryByDisplayValue("默认标题待核实草稿")).toBeNull();
    expect(screen.queryByText(/已丢弃/)).toBeNull();

    // Retry verification -> returns not_found -> discards draft and explains it
    await user.click(screen.getByRole("button", { name: "重试" }));
    expect(await screen.findByText(/未保存修改草稿已丢弃/)).toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "重试" })).toBeNull();
    expect(screen.queryByDisplayValue("默认标题待核实草稿")).toBeNull();
  });

  // -------------------------------------------------------------------------
  // Fix #3: Batch-isolated cleanup transitions + unified daemonStatus handler
  // -------------------------------------------------------------------------
  it("Fix #3a: late cleanup retry callback from previous purge never overwrites a newer failed purge banner", async () => {
    const user = userEvent.setup();
    const sourcesDeferred = makeDeferred<{ sources: [] }>();
    let pending = true;
    const transport = createFakeTransport({
      daemonStatus: async () => makeDaemonStatus({ purge_cleanup_pending: pending }),
      triggerScan: async () => {
        pending = false;
        return makeScanReport();
      },
      sources: () => sourcesDeferred.promise,
      purgePlan: async () => ({ outcome: "planned", detail: makePlan() }),
      purge: async () => {
        pending = true;
        return {
          outcome: "purged",
          detail: makeIncompleteResult({
            sessions_deleted: 0,
            events_deleted: 0,
            memories_deleted: 1,
          }),
        };
      },
    });

    render(
      <App
        transport={transport}
        initialOptions={{ initialPage: "memories", initialPurgeBanner: INCOMPLETE_BANNER }}
      />,
    );

    await user.click(await screen.findByRole("button", { name: "再清理一次" }));
    await waitFor(() => expect(transport.sources).toHaveBeenCalled());

    // Start and finish a second purge whose cleanup is incomplete
    await user.click(await screen.findByRole("button", { name: "永久删除…" }));
    await user.type(await screen.findByPlaceholderText("delete"), "delete");
    await user.click(screen.getByRole("button", { name: "永久删除" }));
    expect(await screen.findByText(/已删掉：1 条记忆/)).toBeInTheDocument();

    // Old cleanup retry's late sources() finishes -> MUST NOT overwrite the second purge's banner!
    await act(async () => {
      sourcesDeferred.resolve({ sources: [] });
    });

    expect(screen.getByText("内容已删，但还没清理干净")).toBeInTheDocument();
    expect(screen.queryByText(/清理已完成/)).toBeNull();
  });

  it("Fix #3b: regular immediate scan clearing purge_cleanup_pending transitions incomplete AND deferred banners to complete", async () => {
    const user = userEvent.setup();
    let pending = true;
    const transport = createFakeTransport({
      daemonStatus: async () => makeDaemonStatus({ purge_cleanup_pending: pending }),
      triggerScan: async () => {
        pending = false;
        return makeScanReport({ sources_scanned: 41 });
      },
    });

    const { unmount } = render(
      <App
        transport={transport}
        initialOptions={{
          initialPage: "settings",
          initialSettingsSection: "maintenance",
          initialPurgeBanner: INCOMPLETE_BANNER,
        }}
      />,
    );

    await user.click(await screen.findByRole("button", { name: "立即采集" }));
    expect(await screen.findByText(/读了 41 个会话文件/)).toBeInTheDocument();
    expect(screen.getByText(/已永久删除：.*清理已完成/)).toBeInTheDocument();
    expect(screen.queryByText("内容已删，但还没清理干净")).toBeNull();
    unmount();

    // Same for deferred banner via ordinary status refresh!
    pending = true;
    const t2 = createFakeTransport({
      daemonStatus: async () => makeDaemonStatus({ purge_cleanup_pending: pending }),
    });
    render(
      <App
        transport={t2}
        initialOptions={{
          initialPage: "settings",
          initialSettingsSection: "status",
          initialPurgeBanner: DEFERRED_BANNER,
        }}
      />,
    );
    expect(await screen.findByText("内容已删，清理还没开始，后台会接着做。")).toBeInTheDocument();
    pending = false;
    await user.click(screen.getByRole("button", { name: "刷新状态" }));
    expect(await screen.findByText(/已永久删除：.*清理已完成/)).toBeInTheDocument();
    expect(screen.queryByText("内容已删，清理还没开始，后台会接着做。")).toBeNull();
  });

  it("Fix #3c: when daemonStatus fails to read, withdraws stale cleanup-pending reminder without claiming cleaned", async () => {
    const user = userEvent.setup();
    let statusShouldFail = false;
    const transport = createFakeTransport({
      daemonStatus: async () => {
        if (statusShouldFail) {
          throw { kind: "daemon_error", message: "读取失败" };
        }
        return makeDaemonStatus({ purge_cleanup_pending: true });
      },
      triggerScan: async () => {
        statusShouldFail = true;
        return makeScanReport({ sources_scanned: 41 });
      },
    });

    render(
      <App
        transport={transport}
        initialOptions={{
          initialPage: "settings",
          initialSettingsSection: "maintenance",
        }}
      />,
    );
    expect(await screen.findByRole("button", { name: "前往备份与维护" })).toBeInTheDocument();

    await user.click(await screen.findByRole("button", { name: "立即采集" }));
    expect(await screen.findByText(/读了 41 个会话文件/)).toBeInTheDocument();

    // Status failed -> withdraw the status-dependent reminder, and do NOT claim "已清理"
    expect(screen.queryByRole("button", { name: "前往备份与维护" })).toBeNull();
    expect(screen.queryByText(/清理已完成/)).toBeNull();
  });

  // -------------------------------------------------------------------------
  // Fix #4: contentVersion remounts open purge/undo dialogs; check disabled
  //         while submitting; starting new purge invalidates in-flight check
  // -------------------------------------------------------------------------
  it("Fix #4a: checkUnknownPurge confirming not_found remounts open PurgeDialog (clears delete word and reloads fresh plan)", async () => {
    const user = userEvent.setup();
    const checkDeferred = makeDeferred<PurgePlanOutcomeView>();
    let n = 0;
    const transport = createFakeTransport({
      purgePlan: () => {
        n += 1;
        if (n === 1) return checkDeferred.promise;
        if (n === 2) return Promise.resolve({ outcome: "planned", detail: makePlan() });
        return Promise.resolve({ outcome: "not_found" });
      },
    });

    render(
      <App
        transport={transport}
        initialOptions={{ initialPage: "memories", initialPurgeBanner: UNKNOWN_BANNER }}
      />,
    );
    await user.click(await screen.findByRole("button", { name: "查一下" }));
    await user.click(await screen.findByRole("button", { name: "永久删除…" }));
    await user.type(await screen.findByPlaceholderText("delete"), "delete");
    expect(screen.getByRole("button", { name: "永久删除" })).toBeEnabled();

    await act(async () => {
      checkDeferred.resolve({ outcome: "not_found" });
    });

    expect(await screen.findByText("它已经不在库里了。")).toBeInTheDocument();
    // Open dialog remounted -> reloaded fresh plan (call #3) -> shows not_found, NO enabled submit!
    const dialog = await screen.findByRole("dialog");
    expect(await within(dialog).findByText("它已经不在库里了")).toBeInTheDocument();
    expect(within(dialog).queryByRole("button", { name: "永久删除" })).toBeNull();
    expect(n).toBe(3);
  });

  it("Fix #4b: checkUnknownPurge resolving not_found while PurgeDialog is still loading remounts it instead of hanging forever", async () => {
    const user = userEvent.setup();
    const checkDeferred = makeDeferred<PurgePlanOutcomeView>();
    const stalePlanDeferred = makeDeferred<PurgePlanOutcomeView>();
    let n = 0;
    const transport = createFakeTransport({
      purgePlan: () => {
        n += 1;
        if (n === 1) return checkDeferred.promise;
        if (n === 2) return stalePlanDeferred.promise;
        return Promise.resolve({ outcome: "not_found" });
      },
    });

    render(
      <App
        transport={transport}
        initialOptions={{ initialPage: "memories", initialPurgeBanner: UNKNOWN_BANNER }}
      />,
    );
    await user.click(await screen.findByRole("button", { name: "查一下" }));
    await user.click(await screen.findByRole("button", { name: "永久删除…" }));
    expect(await screen.findByText("正在读取删除预览…")).toBeInTheDocument();
    expect(n).toBe(2);

    await act(async () => {
      checkDeferred.resolve({ outcome: "not_found" });
    });

    expect(await screen.findByText("它已经不在库里了。")).toBeInTheDocument();
    // Dialog remounted and issued call #3 -> shows not_found cleanly, NOT stuck on loading!
    const dialog = await screen.findByRole("dialog");
    expect(await within(dialog).findByText("它已经不在库里了")).toBeInTheDocument();
    expect(n).toBe(3);

    // Late resolution of stale call #2 does not corrupt dialog
    await act(async () => {
      stalePlanDeferred.resolve({ outcome: "planned", detail: makePlan() });
    });
    expect(within(dialog).getByText("它已经不在库里了")).toBeInTheDocument();
  });

  it("Fix #4c: check button is disabled while purge is submitting, and starting a new purge invalidates any in-flight check", async () => {
    const user = userEvent.setup();
    const checkDeferred = makeDeferred<PurgePlanOutcomeView>();
    const purgeDeferred = makeDeferred<PurgeExecuteOutcomeView>();
    let planCalls = 0;
    const transport = createFakeTransport({
      purgePlan: () => {
        planCalls += 1;
        if (planCalls === 1) return checkDeferred.promise;
        return Promise.resolve({ outcome: "planned", detail: makePlan() });
      },
      purge: () => purgeDeferred.promise,
      maintenanceActivity: async () => ({ purge: false, backup: false, scan: false }),
    });

    render(
      <App
        transport={transport}
        initialOptions={{ initialPage: "memories", initialPurgeBanner: UNKNOWN_BANNER }}
      />,
    );

    // Start in-flight check, then open dialog and submit a new purge
    await user.click(await screen.findByRole("button", { name: "查一下" }));
    await user.click(await screen.findByRole("button", { name: "永久删除…" }));
    await user.type(await screen.findByPlaceholderText("delete"), "delete");
    await user.click(screen.getByRole("button", { name: "永久删除" }));

    // Resolve the stale in-flight check -> MUST be ignored (no "它已经不在库里了。" banner change, no dialog remount!)
    await act(async () => {
      checkDeferred.resolve({ outcome: "not_found" });
    });
    expect(screen.queryByText("它已经不在库里了。")).toBeNull();
    expect(screen.getByRole("dialog")).toBeInTheDocument();

    await act(async () => {
      purgeDeferred.resolve({
        outcome: "purged",
        detail: makeCompleteResult({ sessions_deleted: 0, events_deleted: 0, memories_deleted: 1 }),
      });
    });
    expect(await screen.findByText(/已永久删除：1 条记忆/)).toBeInTheDocument();
  });

  // -------------------------------------------------------------------------
  // Fix #5: Merged project group removal & filter reset across Search & pages
  // -------------------------------------------------------------------------
  it("Fix #5a: purging a project resets SearchPage projectFilter to all so re-searching sends kind=all", async () => {
    const user = userEvent.setup();
    let deleted = false;
    const transport = createFakeTransport({
      daemonStatus: async () =>
        makeDaemonStatus(deleted ? { projects: [], purge_cleanup_pending: true } : {}),
      purgePlan: async () => ({
        outcome: "planned",
        detail: makePlan({
          projects_total: 1,
          projects_to_scrub: 1,
          projects: [{ project_id: "proj-1", name: "示例项目", hidden_chars: false }],
        }),
      }),
      purge: async () => {
        deleted = true;
        return { outcome: "purged", detail: makeIncompleteResult({ projects_scrubbed: 1 }) };
      },
    });

    render(<App transport={transport} initialOptions={{ initialPage: "search" }} />);
    await user.selectOptions(await screen.findByLabelText("按项目筛选搜索结果"), "proj-1");
    await user.type(screen.getByLabelText(/同时搜记忆和对话/), "关键字{Enter}");

    await user.click(within(screen.getByRole("navigation")).getByRole("button", { name: /记忆/ }));
    await user.selectOptions(await screen.findByLabelText("按项目筛选记忆"), "proj-1");
    await user.click(await screen.findByRole("button", { name: "永久删除整个项目…" }));
    await user.type(await screen.findByPlaceholderText("delete"), "delete");
    await user.click(screen.getByRole("button", { name: "永久删除" }));
    expect(await screen.findByText("内容已删，但还没清理干净")).toBeInTheDocument();

    await user.click(screen.getByRole("button", { name: /搜索/ }));
    expect(await screen.findByLabelText("按项目筛选搜索结果")).toHaveValue("all");
    transport.search.mockClear();
    await user.click(screen.getByRole("button", { name: "重新搜索" }));
    expect(transport.search.mock.calls[0]?.[0].project).toEqual({ kind: "all" });
  });

  it("Fix #5b: purging a merged project group removes all merged projects (and primary) even when daemonStatus refresh fails", async () => {
    const user = userEvent.setup();
    let deleted = false;
    const projects = [
      {
        project_id: "proj-1",
        name: "选中主项目",
        kind: "repo" as const,
        merged_into: null,
        path_aliases: [],
      },
      {
        project_id: "proj-2",
        name: "已清空的并入项目",
        kind: "repo" as const,
        merged_into: "proj-1",
        path_aliases: [],
      },
      {
        project_id: "proj-keep",
        name: "无关保留项目",
        kind: "repo" as const,
        merged_into: null,
        path_aliases: [],
      },
    ];
    const transport = createFakeTransport({
      daemonStatus: async () => {
        if (deleted) throw { kind: "daemon_error", message: "读取失败" };
        return makeDaemonStatus({ projects });
      },
      purgePlan: async () => ({
        outcome: "planned",
        detail: makePlan({
          projects_total: 2,
          projects_to_scrub: 2,
          projects: [
            { project_id: "proj-1", name: "选中主项目", hidden_chars: false },
            { project_id: "proj-2", name: "已清空的并入项目", hidden_chars: false },
          ],
        }),
      }),
      purge: async () => {
        deleted = true;
        return { outcome: "purged", detail: makeCompleteResult({ projects_scrubbed: 2 }) };
      },
    });

    render(<App transport={transport} initialOptions={{ initialPage: "memories" }} />);
    await user.selectOptions(await screen.findByLabelText("按项目筛选记忆"), "proj-2");
    await user.click(await screen.findByRole("button", { name: "永久删除整个项目…" }));
    await user.type(await screen.findByPlaceholderText("delete"), "delete");
    await user.click(screen.getByRole("button", { name: "永久删除" }));
    expect(await screen.findByText(/清理已完成/)).toBeInTheDocument();

    // Neither primary nor merged-in project remains in the dropdown
    expect(screen.queryByRole("option", { name: "选中主项目" })).toBeNull();
    expect(screen.queryByRole("option", { name: "已清空的并入项目" })).toBeNull();
    expect(screen.getByLabelText("按项目筛选记忆")).toHaveValue("all");
  });

  // -------------------------------------------------------------------------
  // Fix #6: Mutual exclusion during submit, instance ownership, shared undo summary
  // -------------------------------------------------------------------------
  it("Fix #6a: in-flight undo blocks opening another dialog after mask/unmask and emits content-free notice with skipped count", async () => {
    const user = userEvent.setup();
    const undoTask = makeDeferred<UndoSessionOutcomeView>();
    let verified = true;

    const undoPlan = makeUndoPlan({
      skipped: [1, 2].map((i) => ({
        memory_id: `skip-${i}`,
        title: `跳过${i}`,
        hidden_chars: false,
        reason: "later_version" as const,
      })),
    });
    const detail = makeMemoryDetail({
      versions: [
        { ...makeMemoryDetail().versions[0]!, session_id: null, native_session_id: "nat-1" },
      ],
    });

    const transport = createFakeTransport({
      accessPolicy: async () => makeAccessPolicy({ require_terminal: true }),
      presenceStatus: async () =>
        verified
          ? makePresence({ verified: true, expires_at: Date.now() + 300_000, remaining_ms: 300_000 })
          : makePresence({ verified: false }),
      memoryDetail: async () => ({ outcome: "found", detail }),
      undoSessionPlan: async () => ({ outcome: "planned", detail: undoPlan }),
      undoSession: () => undoTask.promise,
    });

    render(
      <App
        transport={transport}
        initialOptions={{
          initialPage: "memories",
          initialUndoDialog: { provider: "claude_code", nativeSessionId: "nat-1" },
        }}
      />,
    );

    await user.click(await screen.findByRole("button", { name: "确认撤销" }));

    // Mask then unmask while undoSession is still in flight
    verified = false;
    await act(async () => {
      window.dispatchEvent(new Event("focus"));
    });
    expect(screen.queryByRole("dialog")).toBeNull();

    verified = true;
    await act(async () => {
      window.dispatchEvent(new Event("focus"));
    });

    // Cannot open another undo or purge dialog while undo is submitting
    await user.click(await screen.findByRole("button", { name: "撤销这次会话写入的记忆…" }));
    expect(screen.queryByRole("dialog")).toBeNull();
    expect(await screen.findByText(/正在撤销会话记忆/)).toBeInTheDocument();

    await user.click(screen.getByRole("button", { name: "永久删除…" }));
    expect(screen.queryByRole("dialog")).toBeNull();

    // Original undo settles -> detached instance emits content-free notice including skipped count (2 条)!
    await act(async () => {
      undoTask.resolve({
        outcome: "undone",
        detail: {
          provider: "claude_code",
          native_session_id: "nat-1",
          revoked_count: 0,
          archived_count: 0,
          dismissed_count: 0,
          compensated_count: 1,
          restored_count: 0,
          needs_approval_count: 1,
          results: [],
          skipped_count: 2,
        },
      });
    });

    const notice = await screen.findByText(/已完成会话撤销/);
    expect(notice).toHaveTextContent(/写入恢复版本 1 条/);
    expect(notice).toHaveTextContent(/另有 2 条未改动/);
    expect(notice).toHaveTextContent(/1 条.*重新批准/);
  });

  it("Fix #6b: in-flight purge blocks opening undo after mask/unmask and emits content-free notice on plan_changed without stacking dialogs", async () => {
    const user = userEvent.setup();
    const purgeTask = makeDeferred<PurgeExecuteOutcomeView>();
    const pollTask = makeDeferred<{ purge: boolean; backup: boolean; scan: boolean }>();
    let verified = true;

    const detail = makeMemoryDetail({
      versions: [
        { ...makeMemoryDetail().versions[0]!, session_id: null, native_session_id: "nat-1" },
      ],
    });

    const transport = createFakeTransport({
      accessPolicy: async () => makeAccessPolicy({ require_terminal: true }),
      presenceStatus: async () =>
        verified
          ? makePresence({ verified: true, expires_at: Date.now() + 300_000, remaining_ms: 300_000 })
          : makePresence({ verified: false }),
      memoryDetail: async () => ({ outcome: "found", detail }),
      undoSessionPlan: async () => ({ outcome: "planned", detail: makeUndoPlan() }),
      purgePlan: async () => ({ outcome: "planned", detail: makePlan() }),
      purge: () => purgeTask.promise,
      maintenanceActivity: () => pollTask.promise,
    });

    render(
      <App
        transport={transport}
        initialOptions={{
          initialPage: "memories",
          initialPurgeDialog: { target: { kind: "memory", id: "mem-eff-1" } },
        }}
      />,
    );

    await user.type(await screen.findByPlaceholderText("delete"), "delete");
    await user.click(screen.getByRole("button", { name: "永久删除" }));

    // Mask then unmask while purge is still submitting (before banner transition)
    verified = false;
    await act(async () => {
      window.dispatchEvent(new Event("focus"));
    });
    expect(screen.queryByRole("dialog")).toBeNull();

    verified = true;
    await act(async () => {
      window.dispatchEvent(new Event("focus"));
    });

    // Attempting to open UndoSessionDialog while purge is submitting is blocked with clear reason
    await user.click(await screen.findByRole("button", { name: "撤销这次会话写入的记忆…" }));
    expect(screen.queryByRole("dialog")).toBeNull();
    expect(await screen.findByText(/正在执行永久删除/)).toBeInTheDocument();

    await waitFor(() => expect(transport.maintenanceActivity).toHaveBeenCalled());
    await act(async () => {
      pollTask.resolve({ purge: true, backup: false, scan: false });
    });

    // Purge resolves with plan_changed -> original dialog is gone -> content-free notice, NO stacked dialogs!
    await act(async () => {
      purgeTask.resolve({ outcome: "plan_changed" });
    });

    expect(screen.queryAllByRole("dialog").length).toBeLessThanOrEqual(1);
    expect(await screen.findByText(/内容刚才变了，什么都没删/)).toBeInTheDocument();
  });

  // -------------------------------------------------------------------------
  // Fix #7: Retained memory link loads immediately on MemoriesPage & confirms dirty edits
  // -------------------------------------------------------------------------
  it("Fix #7a: clicking retained memory link while already on MemoriesPage loads that memory immediately", async () => {
    const user = userEvent.setup();
    const transport = createFakeTransport({
      memoryDetail: vi.fn(async (input) => ({
        outcome: "found" as const,
        detail: makeMemoryDetail({
          memory_id: input.memory_id,
          version: {
            ...makeMemoryDetail().version,
            title: input.memory_id === "mem-keep-1" ? "保留的记忆标题" : "默认记忆标题",
          },
        }),
      })),
    });

    render(
      <App
        transport={transport}
        initialOptions={{ initialPage: "memories", initialPurgeBanner: INCOMPLETE_BANNER }}
      />,
    );
    await screen.findByRole("button", { name: "永久删除…" });

    await user.click(screen.getByRole("button", { name: "mem-keep-1" }));

    expect(await screen.findByText("保留的记忆标题")).toBeInTheDocument();
    expect(transport.memoryDetail.mock.calls.at(-1)?.[0].memory_id).toBe("mem-keep-1");
  });

  it("Fix #7b: clicking retained memory link asks before discarding unsaved edits on both MemoriesPage and PendingReviewsPage", async () => {
    const user = userEvent.setup();
    const transport = createFakeTransport({
      listPendingReviews: async () => ({
        items: [makePendingItem({ memory_id: "mem-pending-1" })],
        total: 1,
        next_cursor: null,
      }),
      listMemories: async () => ({
        items: [makeMemoryListItem({ memory_id: "mem-eff-1", title: "当前生效记忆" })],
        total: 1,
        next_cursor: null,
      }),
      memoryDetail: vi.fn(async (input) => ({
        outcome: "found" as const,
        detail: makeMemoryDetail({
          memory_id: input.memory_id,
          version: {
            ...makeMemoryDetail().version,
            title: input.memory_id === "mem-keep-1" ? "保留的记忆标题" : "当前生效记忆",
          },
        }),
      })),
    });

    // Case 1: already on MemoriesPage with unsaved edit
    const { unmount } = render(
      <App
        transport={transport}
        initialOptions={{ initialPage: "memories", initialPurgeBanner: INCOMPLETE_BANNER }}
      />,
    );
    await user.click(await screen.findByRole("button", { name: "修改" }));
    await user.type(screen.getByLabelText("标题"), "未保存");

    await user.click(screen.getByRole("button", { name: "mem-keep-1" }));
    // Must prompt before discarding unsaved edits!
    const confirmDialog = await screen.findByRole("dialog");
    expect(confirmDialog).toHaveTextContent(/放弃尚未保存的修改/);
    await user.click(within(confirmDialog).getByRole("button", { name: "留在当前页" }));
    expect(screen.getByDisplayValue("当前生效记忆未保存")).toBeInTheDocument();

    // Click again and confirm discard -> loads mem-keep-1 immediately
    await user.click(screen.getByRole("button", { name: "mem-keep-1" }));
    await user.click(await screen.findByRole("button", { name: "放弃并切换" }));
    expect(await screen.findByText("保留的记忆标题")).toBeInTheDocument();
    unmount();

    // Case 2: on PendingReviewsPage with unsaved edit
    render(
      <App
        transport={transport}
        initialOptions={{ initialPage: "review", initialPurgeBanner: INCOMPLETE_BANNER }}
      />,
    );
    await user.click(await screen.findByRole("button", { name: "改后批准" }));
    await user.type(screen.getByLabelText("标题"), "待审未保存");

    await user.click(screen.getByRole("button", { name: "mem-keep-1" }));
    expect(await screen.findByRole("dialog")).toHaveTextContent(/放弃尚未保存的修改/);
    await user.click(screen.getByRole("button", { name: "放弃并切换" }));
    expect(await screen.findByText("保留的记忆标题")).toBeInTheDocument();
  });

  // -------------------------------------------------------------------------
  // Fix #8: maintenanceActivity backoff polling & backup unknown 3-state copy
  // -------------------------------------------------------------------------
  it("Fix #8a: maintenanceActivity retries with backoff on transient failure until purge() settles", async () => {
    vi.useFakeTimers({ shouldAdvanceTime: true });
    const user = userEvent.setup({ advanceTimers: vi.advanceTimersByTime });
    const purgeTask = makeDeferred<PurgeExecuteOutcomeView>();
    let n = 0;

    const transport = createFakeTransport({
      purgePlan: async () => ({ outcome: "planned", detail: makePlan() }),
      purge: () => purgeTask.promise,
      maintenanceActivity: async () => {
        n += 1;
        if (n <= 2) {
          throw new Error("临时失败");
        }
        return { purge: true, scan: false, backup: false };
      },
    });

    render(
      <App
        transport={transport}
        initialOptions={{
          initialPage: "memories",
          initialPurgeDialog: { target: { kind: "memory", id: "mem-eff-1" } },
        }}
      />,
    );
    await user.type(await screen.findByPlaceholderText("delete"), "delete");
    await user.click(screen.getByRole("button", { name: "永久删除" }));

    // Poll 1 at 500ms fails -> retries after backoff -> poll 2 fails -> poll 3 succeeds & switches to banner!
    await act(async () => {
      await vi.advanceTimersByTimeAsync(2500);
    });
    expect(n).toBe(3);
    expect(screen.getByText(/正在永久删除…/)).toBeInTheDocument();
    expect(screen.queryByRole("dialog")).toBeNull();

    await act(async () => {
      purgeTask.resolve({ outcome: "not_found" });
    });
  });

  it("Fix #8b: backup outcome_unknown distinguishes loading, loaded, and failed backup-list refresh states", async () => {
    const user = userEvent.setup();
    let backupAttempt = 0;
    let overviewDeferred = makeDeferred<MaintenanceOverviewView>();

    const transport = createFakeTransport({
      createBackup: async () => {
        backupAttempt += 1;
        throw { kind: "outcome_unknown", message: "未知" };
      },
      maintenanceOverview: async () => {
        if (backupAttempt === 0) {
          return makeOverview();
        }
        return overviewDeferred.promise;
      },
    });

    render(
      <App
        transport={transport}
        initialOptions={{ initialPage: "settings", initialSettingsSection: "maintenance" }}
      />,
    );

    // 1. Trigger backup -> outcome_unknown -> while overview is loading, says "正在重新读取备份列表…"
    await user.click(await screen.findByRole("button", { name: "立即备份" }));
    expect(await screen.findByText(/正在重新读取备份列表/)).toBeInTheDocument();
    expect(screen.queryByText(/已重新读取备份列表/)).toBeNull();

    // 2. Overview fails -> explicitly says list refresh failed, NEVER claims "已重新读取备份列表"
    await act(async () => {
      overviewDeferred.reject({ kind: "daemon_error", message: "无法读取目录" });
    });
    expect(await screen.findByText(/重新读取备份列表失败/)).toBeInTheDocument();
    expect(screen.queryByText(/已重新读取备份列表/)).toBeNull();

    // 3. Trigger again -> overview succeeds -> says "已重新读取备份列表"
    overviewDeferred = makeDeferred<MaintenanceOverviewView>();
    await user.click(screen.getByRole("button", { name: "立即备份" }));
    expect(await screen.findByText(/正在重新读取备份列表/)).toBeInTheDocument();
    await act(async () => {
      overviewDeferred.resolve(makeOverview());
    });
    expect(await screen.findByText(/已重新读取备份列表/)).toBeInTheDocument();
  });

  // -------------------------------------------------------------------------
  // Fix #9: Expand buttons have aria-expanded and group-scoped accessible names
  // -------------------------------------------------------------------------
  it("Fix #9: expand buttons in PurgeDialog and PurgeBanner expose aria-expanded and distinct group labels", async () => {
    const user = userEvent.setup();
    const transport = createFakeTransport({
      purgePlan: async () => ({
        outcome: "planned",
        detail: makePlan({
          deleted_memories_total: 6,
          memories_to_delete: 6,
          deleted_memories: Array.from({ length: 6 }, (_, i) => ({
            memory_id: `m-${i}`,
            title: `记忆 ${i}`,
            hidden_chars: false,
            reason: "project_scope" as const,
            pinned: false,
          })),
          retained_memories_total: 6,
          retained_memories: Array.from({ length: 6 }, (_, i) => ({
            memory_id: `r-${i}`,
            title: `保留 ${i}`,
            hidden_chars: false,
            reason: "human_confirmed_copy" as const,
          })),
        }),
      }),
    });

    const { unmount } = render(
      <App
        transport={transport}
        initialOptions={{
          initialPage: "memories",
          initialPurgeDialog: { target: { kind: "project", id: "proj-1" } },
        }}
      />,
    );

    const dialog = await screen.findByRole("dialog");
    const memExpandBtn = await within(dialog).findByRole("button", {
      name: /展开全部.*记忆（6 条）/,
    });
    const retExpandBtn = within(dialog).getByRole("button", { name: /展开全部.*会保留/ });
    expect(memExpandBtn).toHaveAttribute("aria-expanded", "false");
    expect(retExpandBtn).toHaveAttribute("aria-expanded", "false");

    await user.click(memExpandBtn);
    expect(
      within(dialog).getByRole("button", { name: /收起.*记忆（6 条）/ }),
    ).toHaveAttribute("aria-expanded", "true");
    unmount();

    // Also check PurgeBanner expand buttons
    const manyBanner = {
      kind: "purged" as const,
      target: { kind: "project" as const, id: "proj-1" },
      discardedDraftNotice: false,
      cleanupRetryNote: null,
      result: makeIncompleteResult({
        retained_memories: Array.from({ length: 6 }, (_, i) => ({
          memory_id: `ret-${i}`,
          reason: "human_confirmed_copy" as const,
        })),
        cleanup: {
          state: "incomplete",
          detail: {
            ...makeIncompleteCleanupDetail(),
            undeleted_backups: Array.from({ length: 6 }, (_, i) => `bk-${i}.db`),
            backups_unverified: false,
            quarantine_entries: Array.from({ length: 6 }, (_, i) => `q-${i}`),
          },
        },
      }),
    };
    render(
      <App
        transport={transport}
        initialOptions={{ initialPage: "memories", initialPurgeBanner: manyBanner }}
      />,
    );
    const bkBtn = await screen.findByRole("button", { name: /展开全部.*旧备份/ });
    const qBtn = screen.getByRole("button", { name: /展开全部.*隔离目录/ });
    const rBtn = screen.getByRole("button", { name: /展开全部.*保留.*记忆/ });
    expect(bkBtn).toHaveAttribute("aria-expanded", "false");
    expect(qBtn).toHaveAttribute("aria-expanded", "false");
    expect(rBtn).toHaveAttribute("aria-expanded", "false");
  });

  // -------------------------------------------------------------------------
  // Cross-cutting audit: Disconnect + reconnect never resurrects stale dialog;
  //                      Rapid double-click cannot fire purge twice
  // -------------------------------------------------------------------------
  it("Audit: disconnect and reconnect closes any open non-submitting maintenance dialog instead of resurrecting it", async () => {
    const user = userEvent.setup();
    let connected = true;
    const transport = createFakeTransport({
      connectionStatus: async () =>
        connected
          ? {
              state: "connected",
              data_dir: "/tmp/mock",
              is_default_dir: true,
              client_version: "0.1.0-alpha.0",
              client_rpc_version: 1,
              daemon_version: "0.1.0-alpha.0",
              daemon_rpc_version: 1,
              store_schema_version: 1,
              message: null,
            }
          : {
              state: "not_installed",
              data_dir: "/tmp/mock",
              is_default_dir: true,
              client_version: "0.1.0-alpha.0",
              client_rpc_version: 1,
              daemon_version: null,
              daemon_rpc_version: null,
              store_schema_version: null,
              message: "服务断开",
            },
      daemonStatus: async () => {
        if (!connected) {
          throw { kind: "daemon_unavailable", message: "服务断开" };
        }
        return makeDaemonStatus();
      },
      purgePlan: async () => ({ outcome: "planned", detail: makePlan() }),
    });

    render(
      <App
        transport={transport}
        initialOptions={{
          initialPage: "memories",
          initialPurgeDialog: { target: { kind: "memory", id: "mem-eff-1" } },
        }}
      />,
    );
    expect(await screen.findByRole("dialog")).toBeInTheDocument();

    // Disconnect (triggering focus metadata sync -> probeConnection -> not_installed)
    connected = false;
    await act(async () => {
      window.dispatchEvent(new Event("focus"));
    });
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());

    // Reconnect -> old dialog MUST NOT pop back up!
    connected = true;
    await user.click(await screen.findByRole("button", { name: "重新检查" }));
    await screen.findByRole("button", { name: "永久删除…" });
    expect(screen.queryByRole("dialog")).toBeNull();
  });

  it("Audit: rapid double-click on permanent delete only invokes transport.purge once, and check button is disabled while submitting", async () => {
    const user = userEvent.setup();
    const purgeTask = makeDeferred<PurgeExecuteOutcomeView>();
    const transport = createFakeTransport({
      purgePlan: async () => ({ outcome: "planned", detail: makePlan() }),
      purge: vi.fn(() => purgeTask.promise),
      maintenanceActivity: async () => ({ purge: false, backup: false, scan: false }),
    });

    render(
      <App
        transport={transport}
        initialOptions={{
          initialPage: "memories",
          initialPurgeBanner: UNKNOWN_BANNER,
          initialPurgeDialog: { target: { kind: "memory", id: "mem-eff-1" } },
        }}
      />,
    );

    await user.type(await screen.findByPlaceholderText("delete"), "delete");
    const submitBtn = screen.getByRole("button", { name: "永久删除" });
    await user.dblClick(submitBtn);

    expect(transport.purge).toHaveBeenCalledTimes(1);
    expect(screen.getByRole("button", { name: "查一下" })).toBeDisabled();

    await act(async () => {
      purgeTask.resolve({
        outcome: "purged",
        detail: makeCompleteResult({ sessions_deleted: 0, events_deleted: 0, memories_deleted: 1 }),
      });
    });
    expect(await screen.findByText(/已永久删除：1 条记忆/)).toBeInTheDocument();
  });

  // -------------------------------------------------------------------------
  // Follow-ups found while reviewing the fixes above
  // -------------------------------------------------------------------------
  it("Follow-up: a status read sent while a purge was still running never completes that purge's cleanup", async () => {
    const user = userEvent.setup();
    const scanTask = makeDeferred<ScanResultView>();
    const purgeTask = makeDeferred<PurgeExecuteOutcomeView>();
    const sourcesTask = makeDeferred<{ sources: [] }>();
    let pending = true;
    const transport = createFakeTransport({
      daemonStatus: async () => makeDaemonStatus({ purge_cleanup_pending: pending }),
      triggerScan: () => scanTask.promise,
      sources: () => sourcesTask.promise,
      purgePlan: async () => ({ outcome: "planned", detail: makePlan() }),
      purge: () => purgeTask.promise,
    });
    render(
      <App
        transport={transport}
        initialOptions={{ initialPage: "memories", initialPurgeBanner: INCOMPLETE_BANNER }}
      />,
    );
    await user.click(await screen.findByRole("button", { name: "再清理一次" }));
    await user.click(await screen.findByRole("button", { name: "永久删除…" }));
    await user.type(await screen.findByPlaceholderText("delete"), "delete");
    await user.click(screen.getByRole("button", { name: "永久删除" }));

    // The scan ends and the status is read while the second purge has no result yet.
    pending = false;
    await act(async () => scanTask.resolve(makeScanReport()));
    await waitFor(() => expect(transport.sources).toHaveBeenCalled());

    pending = true;
    await act(async () =>
      purgeTask.resolve({
        outcome: "purged",
        detail: makeIncompleteResult({
          sessions_deleted: 0,
          events_deleted: 0,
          memories_deleted: 1,
        }),
      }),
    );
    expect(await screen.findByText(/已删掉：1 条记忆/)).toBeInTheDocument();
    await act(async () => sourcesTask.resolve({ sources: [] }));

    expect(screen.getByText("内容已删，但还没清理干净")).toBeInTheDocument();
    expect(screen.queryByText(/清理已完成/)).toBeNull();
  });

  it("Follow-up: a deferred cleanup that finishes later still names what is left in quarantine", async () => {
    const user = userEvent.setup();
    let pending = true;
    let overviewFails = false;
    const transport = createFakeTransport({
      daemonStatus: async () => makeDaemonStatus({ purge_cleanup_pending: pending }),
      maintenanceOverview: async () => {
        if (overviewFails) throw { kind: "daemon_error", message: "读取失败" };
        return makeOverview({
          quarantine: ["old-store-1"],
          cleanup_pending_since: pending ? 1 : null,
        });
      },
    });
    render(
      <App
        transport={transport}
        initialOptions={{
          initialPage: "settings",
          initialSettingsSection: "status",
          initialPurgeBanner: DEFERRED_BANNER,
        }}
      />,
    );
    await screen.findByText("内容已删，清理还没开始，后台会接着做。");

    // Nobody could list the quarantine: do not claim completion without that reminder.
    pending = false;
    overviewFails = true;
    await user.click(screen.getByRole("button", { name: "刷新状态" }));
    await waitFor(() => expect(transport.maintenanceOverview.mock.calls.length).toBeGreaterThan(1));
    expect(screen.queryByText(/清理已完成/)).toBeNull();

    overviewFails = false;
    await user.click(await screen.findByRole("button", { name: "刷新状态" }));
    expect(await screen.findByText(/清理已完成/)).toBeInTheDocument();
    expect(screen.getByText("old-store-1")).toBeInTheDocument();
  });

  it("Follow-up: one failed status read keeps the project list and the chosen filter", async () => {
    const user = userEvent.setup();
    let statusFails = false;
    const transport = createFakeTransport({
      daemonStatus: async () => {
        if (statusFails) throw { kind: "daemon_error", message: "读取失败" };
        return makeDaemonStatus();
      },
      purgePlan: async () => ({ outcome: "planned", detail: makePlan() }),
      purge: async () => {
        statusFails = true;
        return { outcome: "purged", detail: makeCompleteResult() };
      },
    });
    render(<App transport={transport} initialOptions={{ initialPage: "memories" }} />);
    await user.click(await screen.findByRole("button", { name: "永久删除…" }));
    await user.type(await screen.findByPlaceholderText("delete"), "delete");
    await user.click(screen.getByRole("button", { name: "永久删除" }));
    expect(await screen.findByText(/清理已完成/)).toBeInTheDocument();

    const filter = await screen.findByLabelText("按项目筛选记忆");
    await user.selectOptions(filter, "proj-1");
    expect(filter).toHaveValue("proj-1");
  });

  it("Follow-up: a verified draft whose slot is taken by a newer edit stays stashed", async () => {
    const user = userEvent.setup();
    const purgeTask = makeDeferred<PurgeExecuteOutcomeView>();
    let firstCheck = true;
    const transport = createFakeTransport({
      purgePlan: async () => ({
        outcome: "planned",
        detail: makePlan({ deleted_memories: [], deleted_memories_total: 201 }),
      }),
      purge: () => purgeTask.promise,
      maintenanceActivity: async () => ({ purge: true, backup: false, scan: false }),
      memoryDetail: async (input) => {
        if (firstCheck) {
          firstCheck = false;
          throw { kind: "daemon_error", message: "后台暂时忙碌" };
        }
        return {
          outcome: "found" as const,
          detail: makeMemoryDetail({ memory_id: input.memory_id }),
        };
      },
    });
    render(
      <App
        transport={transport}
        initialOptions={{
          initialPage: "review",
          initialPurgeDialog: { target: { kind: "project", id: "proj-2" } },
        }}
      />,
    );
    await user.type(await screen.findByPlaceholderText("delete"), "delete");
    await user.click(screen.getByRole("button", { name: "永久删除" }));
    await screen.findByText(/正在永久删除…/);
    await user.click(await screen.findByRole("button", { name: "改后批准" }));
    await user.type(screen.getByLabelText("标题"), "旧草稿");
    await act(async () => purgeTask.reject({ kind: "outcome_unknown", message: "未知" }));
    const retry = await screen.findByRole("button", { name: "重试" });

    await user.click(await screen.findByRole("button", { name: "改后批准" }));
    await user.type(screen.getByLabelText("标题"), "新草稿");
    await user.click(retry);

    expect(await screen.findByText(/那一页正在修改另一条/)).toBeInTheDocument();
    expect(screen.getByDisplayValue(/新草稿/)).toBeInTheDocument();

    // Giving up the newer edit makes room for the older one.
    await user.click(screen.getByRole("button", { name: "取消修改" }));
    const discard = screen.queryByRole("button", { name: "放弃修改" });
    if (discard) await user.click(discard);
    await user.click(await screen.findByRole("button", { name: "重试" }));
    expect(await screen.findByDisplayValue(/旧草稿/)).toBeInTheDocument();
  });
});
