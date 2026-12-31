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
  SessionListItemView,
  UndoPlanView,
  UndoSessionOutcomeView,
} from "../bindings";
import {
  createFakeTransport,
  makeAccessPolicy,
  makeDaemonStatus,
  makeMemoryDetail,
  makeMemoryListItem,
  makePresence,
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

function makePlan(overrides: Partial<PurgePlanView> = {}): PurgePlanView {
  return {
    plan_token: "fix3-tok-1",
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
    plan_token: "undo-fix3-tok",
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

const button = (name: string | RegExp) => screen.findByRole("button", { name });
const focus = () =>
  act(async () => {
    window.dispatchEvent(new Event("focus"));
  });

async function submitPurge(user: ReturnType<typeof userEvent.setup>) {
  await user.type(await screen.findByPlaceholderText("delete"), "delete");
  await user.click(await button("永久删除"));
}

afterEach(() => {
  vi.useRealTimers();
});

describe("D4 UI second-round review fixes (ui4-fix3)", () => {
  // -------------------------------------------------------------------------
  // Fix #1: Unknown purge outcome NEVER directly discards drafts; verifies every
  //         possibly affected draft (including preview-listed & target) via memoryDetail
  // -------------------------------------------------------------------------
  it("Fix #1: unknown purge outcome stashes and verifies preview-listed draft via memoryDetail, restoring it when still present", async () => {
    const task = makeDeferred<PurgeExecuteOutcomeView>();
    const user = userEvent.setup();
    const plan = makePlan({
      projects_to_scrub: 1,
      projects_total: 1,
      projects: [{ project_id: "proj-1", name: "示例项目", hidden_chars: false }],
      deleted_memories: [
        { ...makePlan().deleted_memories[0]!, memory_id: "mem-1", reason: "project_scope" },
      ],
      deleted_memories_total: 1,
    });
    const t = createFakeTransport({
      purgePlan: async () => ({ outcome: "planned", detail: plan }),
      purge: () => task.promise,
      maintenanceActivity: async () => ({ purge: true, backup: false, scan: false }),
      memoryDetail: vi.fn(async () => ({
        outcome: "found" as const,
        detail: makeMemoryDetail({ memory_id: "mem-1" }),
      })),
    });

    render(
      <App
        transport={t}
        initialOptions={{
          initialPage: "review",
          initialPurgeDialog: { target: { kind: "project", id: "proj-1" } },
        }}
      />,
    );
    await submitPurge(user);
    await screen.findByText(/正在永久删除…/);
    await user.click(await button("改后批准"));
    await user.type(screen.getByLabelText("标题"), "重要改动");

    await act(async () => {
      task.reject({ kind: "outcome_unknown", message: "未知" });
    });

    // Verified by memoryDetail -> still exists -> restored untouched, NOT discarded!
    expect(await screen.findByDisplayValue("默认标题重要改动")).toBeInTheDocument();
    expect(screen.queryByText(/未保存修改草稿已丢弃/)).toBeNull();
    expect(t.memoryDetail).toHaveBeenCalledWith({ memory_id: "mem-1", version_id: null });
  });

  // -------------------------------------------------------------------------
  // Fix #2: Unified unsaved-edit leave guard (destination overwrite + restart purge)
  // -------------------------------------------------------------------------
  it("Fix #2a: jumping to a retained memory from Settings prompts when MemoriesPage has an unsaved draft that would be overwritten", async () => {
    const user = userEvent.setup();
    let verified = true;
    const t = createFakeTransport({
      accessPolicy: async () => makeAccessPolicy({ require_terminal: true }),
      presenceStatus: async () =>
        verified
          ? makePresence({ verified: true, remaining_ms: 300_000, expires_at: Date.now() + 300_000 })
          : makePresence({ verified: false }),
      daemonStatus: async () => makeDaemonStatus({ purge_cleanup_pending: true }),
      memoryDetail: async (input) => ({
        outcome: "found",
        detail: makeMemoryDetail({
          memory_id: input.memory_id,
          version: {
            ...makeMemoryDetail().version,
            title: input.memory_id === "mem-keep-1" ? "保留的记忆标题" : "原稿标题",
          },
        }),
      }),
    });

    render(
      <App
        transport={t}
        initialOptions={{ initialPage: "memories", initialPurgeBanner: INCOMPLETE_BANNER }}
      />,
    );
    await user.click(await button("修改"));
    await user.type(screen.getByLabelText("标题"), "重要改动");

    // Mask, navigate to Settings, then unmask (memoryDraft for mem-eff-1 is still dirty!)
    verified = false;
    await focus();
    await user.click(await button("设置"));
    verified = true;
    await focus();

    // Clicking retained memory B must prompt because MemoriesPage's dirty draft for A would be overwritten
    await user.click(await button("mem-keep-1"));
    expect(await screen.findByRole("dialog")).toHaveTextContent(/放弃尚未保存的修改/);

    // Cancel keeps us on Settings and preserves the draft when returning to Memories
    await user.click(await button("留在当前页"));
    await user.click(await button("记忆"));
    expect(await screen.findByDisplayValue("原稿标题重要改动")).toBeInTheDocument();

    // Confirming discard clears memoryDraft and opens mem-keep-1
    await user.click(await button("mem-keep-1"));
    expect(await screen.findByRole("dialog")).toHaveTextContent(/放弃尚未保存的修改/);
    await user.click(await button("放弃并切换"));
    expect(await screen.findByText("保留的记忆标题")).toBeInTheDocument();
  });

  it("Fix #2b: clicking restart purge asks before discarding unsaved edits on the current page", async () => {
    const user = userEvent.setup();
    let deleted = false;
    const t = createFakeTransport({
      purgePlan: async () => ({ outcome: "planned", detail: makePlan() }),
      purge: async () => {
        deleted = true;
        return { outcome: "purged", detail: makeCompleteResult({ deleted_memory_ids: ["mem-eff-1"] }) };
      },
      listMemories: async () => ({
        items: deleted ? [] : [makeMemoryListItem()],
        total: deleted ? 0 : 1,
        next_cursor: null,
      }),
    });

    render(
      <App
        transport={t}
        initialOptions={{
          initialPage: "memories",
          initialPurgeBanner: { ...UNKNOWN_BANNER, checkStatus: "still_there" },
        }}
      />,
    );
    await user.click(await button("修改"));
    await user.type(screen.getByLabelText("标题"), "重要改动");

    await user.click(await button("重新走一遍删除"));
    expect(await screen.findByRole("dialog")).toHaveTextContent(/放弃尚未保存的修改/);

    // Cancelling preserves draft and does not open PurgeDialog
    await user.click(await button("留在当前页"));
    expect(screen.getByDisplayValue(/重要改动/)).toBeInTheDocument();
    expect(screen.queryByPlaceholderText("delete")).toBeNull();

    // Confirming clears the draft and opens PurgeDialog
    await user.click(await button("重新走一遍删除"));
    await user.click(await button("放弃并继续"));
    expect(await screen.findByPlaceholderText("delete")).toBeInTheDocument();
    expect(screen.queryByDisplayValue(/重要改动/)).toBeNull();
  });

  // -------------------------------------------------------------------------
  // Fix #3: Unified open-dialog reset on contentVersion change or reconnect
  //         (submitting -> close & app toast; idle -> new instanceId, strip stale hints/labels, reload)
  // -------------------------------------------------------------------------
  it("Fix #3a: when checkUnknownPurge confirms session gone, rebuilt UndoSessionDialog strips stale sessionLabel", async () => {
    const user = userEvent.setup();
    const check = makeDeferred<PurgePlanOutcomeView>();
    let gone = false;
    const transport = createFakeTransport({
      listSessions: async () => ({
        items: gone ? [] : [makeSessionItem()],
        total: gone ? 0 : 1,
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
      purgePlan: () => check.promise,
      undoSessionPlan: vi.fn(async () =>
        gone
          ? { outcome: "nothing_to_undo" as const, detail: { skipped: [] } }
          : { outcome: "planned" as const, detail: makeUndoPlan({ native_session_id: "nat-ses-1" }) },
      ),
    });

    render(
      <App
        transport={transport}
        initialOptions={{
          initialPage: "conversations",
          initialPurgeBanner: { ...UNKNOWN_BANNER, target: { kind: "session", id: "silt-ses-1" } },
        }}
      />,
    );

    await user.click(await button("查一下"));
    await user.click(await button("撤销它写入的记忆…"));
    await button("确认撤销");
    expect(screen.getByRole("dialog")).toHaveTextContent("示例对话标题");

    gone = true;
    await act(async () => {
      check.resolve({ outcome: "not_found" });
    });

    await screen.findByText("它已经不在库里了。");
    await screen.findByText("没有可以撤销的记忆。");
    expect(transport.undoSessionPlan).toHaveBeenCalledTimes(2);
    // Deleted session title MUST be gone from the rebuilt dialog!
    expect(screen.getByRole("dialog")).not.toHaveTextContent("示例对话标题");
    expect(screen.getByRole("dialog")).toHaveTextContent("nat-ses-1");
  });

  it("Fix #3b: when checkUnknownPurge settles while UndoSessionDialog is submitting, closes old dialog and App displays full undo notice", async () => {
    const check = makeDeferred<PurgePlanOutcomeView>();
    const undo = makeDeferred<UndoSessionOutcomeView>();
    const user = userEvent.setup();
    const detail = makeMemoryDetail({
      versions: [{ ...makeMemoryDetail().versions[0]!, session_id: null, native_session_id: "nat-1" }],
    });
    const t = createFakeTransport({
      memoryDetail: async () => ({ outcome: "found", detail }),
      purgePlan: () => check.promise,
      undoSessionPlan: vi.fn(async () => ({ outcome: "planned" as const, detail: makeUndoPlan() })),
      undoSession: vi.fn(() => undo.promise),
    });

    render(
      <App
        transport={t}
        initialOptions={{
          initialPage: "memories",
          initialPurgeBanner: { ...UNKNOWN_BANNER, target: { kind: "memory", id: "other" } },
        }}
      />,
    );
    await user.click(await button("查一下"));
    await user.click(await button("撤销这次会话写入的记忆…"));
    await user.click(await button("确认撤销"));

    // Check resolves while undo is submitting -> closes the submitting dialog (no fresh undo dialog)
    await act(async () => {
      check.resolve({ outcome: "not_found" });
    });
    await screen.findByText("它已经不在库里了。");
    expect(screen.queryByRole("dialog")).toBeNull();

    // When undo finishes, App emits content-free toast with skipped & needs-approval counts
    await act(async () => {
      undo.resolve({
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
    expect(notice).toHaveTextContent(/另有 2 条未改动/);
    expect(notice).toHaveTextContent(/有 1 条恢复版本需要你重新批准/);
    expect(t.undoSession).toHaveBeenCalledTimes(1);
  });

  it("Fix #3c: ordinary daemon_unavailable reconnect rebuilds open PurgeDialog, clearing delete input and re-fetching plan", async () => {
    const user = userEvent.setup();
    let connected = true;
    const t = createFakeTransport({
      purgePlan: vi.fn(async () => ({ outcome: "planned" as const, detail: makePlan() })),
      daemonStatus: async () => {
        if (!connected) throw { kind: "daemon_unavailable", message: "断线" };
        return makeDaemonStatus();
      },
    });
    const conn = await t.connectionStatus();
    t.connectionStatus.mockImplementation(async () =>
      connected ? conn : { ...conn, state: "daemon_unavailable" },
    );

    render(<App transport={t} initialOptions={{ initialPage: "memories" }} />);
    await user.click(await button("永久删除…"));
    await user.type(await screen.findByPlaceholderText("delete"), "delete");
    expect(await button("永久删除")).toBeEnabled();

    // Enter daemon_unavailable (reconnecting = true)
    connected = false;
    await focus();
    await waitFor(() => expect(t.connectionStatus.mock.calls.length).toBeGreaterThanOrEqual(2));

    // Reconnect -> dialog rebuilds with fresh plan and cleared confirm input!
    connected = true;
    await focus();
    await waitFor(() => expect(t.purgePlan).toHaveBeenCalledTimes(2));
    expect(await screen.findByPlaceholderText("delete")).toHaveValue("");
    expect(await button("永久删除")).toBeDisabled();
  });

  // -------------------------------------------------------------------------
  // Fix #4: Invalidating an in-flight checkUnknownPurge resets banner to idle (clickable)
  // -------------------------------------------------------------------------
  it("Fix #4: starting a new purge and cancelling restores the previous unknown banner button from checking back to idle", async () => {
    const check = makeDeferred<PurgePlanOutcomeView>();
    const user = userEvent.setup();
    let n = 0;
    const t = createFakeTransport({
      purgePlan: async () =>
        ++n === 1 ? check.promise : { outcome: "planned", detail: makePlan() },
      purge: async () => {
        throw { kind: "presence_cancelled", message: "取消验证" };
      },
    });

    render(
      <App
        transport={t}
        initialOptions={{ initialPage: "memories", initialPurgeBanner: UNKNOWN_BANNER }}
      />,
    );
    await user.click(await button("查一下"));
    await user.click(await button("永久删除…"));
    await submitPurge(user);
    await screen.findByText(/已取消验证/);
    await user.keyboard("{Escape}");

    await act(async () => {
      check.resolve({ outcome: "not_found" });
    });

    expect(screen.queryByRole("dialog")).toBeNull();
    // Stale check was invalidated AND button is restored to clickable 「查一下」!
    expect(await button("查一下")).toBeEnabled();
    expect(screen.queryByText("它已经不在库里了。")).toBeNull();
  });

  // -------------------------------------------------------------------------
  // Fix #5: Monotonic daemonStatus read sequence, runScan awaits status+overview
  //         before sources, and completed banner refuses stale incomplete notes
  // -------------------------------------------------------------------------
  it("Fix #5a: older daemonStatus resolving after a newer complete status never resurrects cleanup-pending reminder", async () => {
    const user = userEvent.setup();
    const oldStatus = makeDeferred<ReturnType<typeof makeDaemonStatus>>();
    let pending = true;
    let n = 0;
    const t = createFakeTransport({
      createBackup: async () => ({
        outcome: "created",
        detail: { file_name: "b.db", timestamp_ms: NOW, size_bytes: 4500 },
      }),
      daemonStatus: async () =>
        ++n === 2 ? oldStatus.promise : makeDaemonStatus({ purge_cleanup_pending: pending }),
      maintenanceOverview: async () => makeOverview({ cleanup_pending_since: pending ? 10 : null }),
      triggerScan: async () => {
        pending = false;
        return makeScanReport({ sources_scanned: 15 });
      },
    });

    render(
      <App
        transport={t}
        initialOptions={{
          initialPage: "settings",
          initialSettingsSection: "maintenance",
          initialPurgeBanner: INCOMPLETE_BANNER,
        }}
      />,
    );
    await user.click(await button("立即备份"));
    expect(n).toBe(2);

    await user.click(await button("立即采集"));
    await screen.findByText(/清理已完成/);
    expect(screen.queryByText("未完成的删除清理")).toBeNull();

    // Late older daemonStatus resolves with purge_cleanup_pending: true -> MUST be ignored!
    await act(async () => {
      oldStatus.resolve(makeDaemonStatus({ purge_cleanup_pending: true }));
    });

    expect(screen.getByText(/清理已完成/)).toBeInTheDocument();
    expect(screen.queryByText("未完成的删除清理")).toBeNull();
    expect(screen.queryByRole("button", { name: "前往备份与维护" })).toBeNull();
  });

  it("Fix #5b: runScan processes cleanup before awaiting sources, and completed banner never accepts stale incomplete retry note", async () => {
    const sources = makeDeferred<{ sources: [] }>();
    const user = userEvent.setup();
    let pending = true;
    const t = createFakeTransport({
      triggerScan: async () => makeScanReport(),
      sources: vi.fn(() => sources.promise),
      daemonStatus: async () => makeDaemonStatus({ purge_cleanup_pending: pending }),
      maintenanceOverview: async () => makeOverview({ cleanup_pending_since: pending ? 10 : null }),
    });

    render(
      <App
        transport={t}
        initialOptions={{ initialPage: "memories", initialPurgeBanner: INCOMPLETE_BANNER }}
      />,
    );
    await user.click(await button("再清理一次"));
    await waitFor(() => expect(t.sources).toHaveBeenCalled());

    // Meanwhile status refresh confirms cleanup completed!
    pending = false;
    await focus();
    await screen.findByText(/清理已完成/);

    // Now sources() finishes -> MUST NOT append 「还没清理完」 onto the completed banner!
    await act(async () => {
      sources.resolve({ sources: [] });
    });

    expect(screen.getByText(/清理已完成/)).toBeInTheDocument();
    expect(screen.queryByText(/还没清理完，后台每小时会再试/)).toBeNull();
  });

  // -------------------------------------------------------------------------
  // Fix #6: Synchronous purgeBannerRef update so immediate post-purge status
  //         upgrades deferred banner to complete with quarantine entries
  // -------------------------------------------------------------------------
  it("Fix #6: deferred purge followed immediately by clean daemonStatus & overview upgrades banner to complete with quarantine list", async () => {
    const user = userEvent.setup();
    const t = createFakeTransport({
      daemonStatus: async () => makeDaemonStatus({ purge_cleanup_pending: false }),
      maintenanceOverview: async () => makeOverview({ quarantine: ["q-dir"] }),
      purgePlan: async () => ({ outcome: "planned", detail: makePlan() }),
      purge: async () => ({ outcome: "purged", detail: DEFERRED_BANNER.result }),
    });

    render(<App transport={t} initialOptions={{ initialPage: "memories" }} />);
    await user.click(await button("永久删除…"));
    await submitPurge(user);

    expect(await screen.findByText(/清理已完成/)).toBeInTheDocument();
    expect(await screen.findByText("q-dir")).toBeInTheDocument();
    expect(screen.queryByText(/清理还没开始/)).toBeNull();
  });

  // -------------------------------------------------------------------------
  // Fix #7: Undo returning presence_required emits content-free notice
  // -------------------------------------------------------------------------
  it("Fix #7: undoSession returning presence_required masks screen and shows clear content-free notice", async () => {
    const user = userEvent.setup();
    const t = createFakeTransport({
      undoSessionPlan: async () => ({ outcome: "planned", detail: makeUndoPlan() }),
      undoSession: async () => {
        throw { kind: "presence_required", message: "过期" };
      },
    });

    render(
      <App
        transport={t}
        initialOptions={{
          initialPage: "memories",
          initialUndoDialog: { provider: "claude_code", nativeSessionId: "nat-1" },
        }}
      />,
    );
    await user.click(await button("确认撤销"));

    expect(screen.queryByRole("dialog")).toBeNull();
    expect(await screen.findByText("需要先完成身份验证，什么都没撤销。")).toBeInTheDocument();
  });
});

describe("D4 second-round follow-ups", () => {
  it("giving up an edit by re-selecting the same memory closes the editor", async () => {
    const user = userEvent.setup();
    render(<App transport={createFakeTransport()} initialOptions={{ initialPage: "memories" }} />);
    await user.click(await button("修改"));
    await user.type(screen.getByLabelText("标题"), "不要了");
    const row = document.querySelector<HTMLElement>('[aria-current="true"], [aria-selected="true"]');
    expect(row).not.toBeNull();
    await user.click(row!);
    await user.click(await button("放弃修改"));
    await waitFor(() => expect(screen.queryByDisplayValue(/不要了/)).toBeNull());
  });

  it("a reconnect still reloads the page when its own status read is overtaken by a newer one", async () => {
    const user = userEvent.setup();
    const slowStatus = makeDeferred<ReturnType<typeof makeDaemonStatus>>();
    let connected = true;
    let holdNext = false;
    const t = createFakeTransport({
      daemonStatus: async () => {
        if (!connected) throw { kind: "daemon_unavailable", message: "断线" };
        if (holdNext) {
          holdNext = false;
          return slowStatus.promise;
        }
        return makeDaemonStatus({ purge_cleanup_pending: true });
      },
      maintenanceOverview: async () => makeOverview({ cleanup_pending_since: 10 }),
      triggerScan: async () => makeScanReport(),
    });
    const view = await t.connectionStatus();
    t.connectionStatus.mockImplementation(async () =>
      connected ? view : { ...view, state: "daemon_unavailable" },
    );
    render(
      <App
        transport={t}
        initialOptions={{ initialPage: "memories", initialPurgeBanner: INCOMPLETE_BANNER }}
      />,
    );
    await button("再清理一次");
    connected = false;
    await focus();
    connected = true;
    holdNext = true;
    await focus();
    await waitFor(() => expect(holdNext).toBe(false));

    const loadsBefore = t.listMemories.mock.calls.length;
    await user.click(await button("再清理一次"));
    await screen.findByText(/还没清理完/);
    expect(t.listMemories.mock.calls.length).toBe(loadsBefore);
    await act(async () => slowStatus.resolve(makeDaemonStatus({ purge_cleanup_pending: true })));
    await waitFor(() => expect(t.listMemories.mock.calls.length).toBeGreaterThan(loadsBefore));
  });
});

// ---------------------------------------------------------------------------
// 4 disturbances × 6 operations = 24-cell table-driven matrix test
// Every cell asserts:
//   1. Result is not lost
//   2. Request is not duplicated (called exactly once)
//   3. At most one dialog is visible at any time
//   4. Action button is clickable again after settlement
// ---------------------------------------------------------------------------
type Disturbance = "mask" | "reconnect" | "switch_page" | "double_click";
type Operation = "purge" | "undo" | "check_unknown" | "retry_cleanup" | "scan" | "backup";

const DISTURBANCES: readonly Disturbance[] = ["mask", "reconnect", "switch_page", "double_click"];
const OPERATIONS: readonly Operation[] = [
  "purge",
  "undo",
  "check_unknown",
  "retry_cleanup",
  "scan",
  "backup",
];
const MATRIX_CASES: Array<[Disturbance, Operation]> = DISTURBANCES.flatMap((d) =>
  OPERATIONS.map((op): [Disturbance, Operation] => [d, op]),
);

describe("D4 4×6 disturbance × operation matrix", () => {
  it.each(MATRIX_CASES)(
    "[%s × %s]: keeps result, never double-submits, <= 1 dialog, and leaves action button usable",
    async (disturbance, operation) => {
      const user = userEvent.setup();
      let verified = true;
      let connected = true;
      let cleanupPending = operation === "retry_cleanup";

      const purgeTask = makeDeferred<PurgeExecuteOutcomeView>();
      const undoTask = makeDeferred<UndoSessionOutcomeView>();
      const checkTask = makeDeferred<PurgePlanOutcomeView>();
      const scanTask = makeDeferred<ScanResultView>();
      const backupTask = makeDeferred<{
        outcome: "created";
        detail: { file_name: string; timestamp_ms: number; size_bytes: number };
      }>();

      const detailWithSession = makeMemoryDetail({
        versions: [
          { ...makeMemoryDetail().versions[0]!, session_id: null, native_session_id: "nat-1" },
        ],
      });

      const t = createFakeTransport({
        accessPolicy: async () =>
          makeAccessPolicy({ require_terminal: disturbance === "mask" }),
        presenceStatus: async () =>
          verified
            ? makePresence({
                verified: true,
                expires_at: Date.now() + 300_000,
                remaining_ms: 300_000,
              })
            : makePresence({ verified: false }),
        daemonStatus: async () => {
          if (!connected) {
            throw { kind: "daemon_unavailable", message: "断线" };
          }
          return makeDaemonStatus({ purge_cleanup_pending: cleanupPending });
        },
        maintenanceOverview: async () =>
          makeOverview({ cleanup_pending_since: cleanupPending ? NOW - 60_000 : null }),
        maintenanceActivity: async () => ({
          purge: operation === "purge" && disturbance === "switch_page",
          backup: false,
          scan: false,
        }),
        memoryDetail: async () => ({ outcome: "found", detail: detailWithSession }),
        purgePlan: vi.fn(async () => {
          if (operation === "check_unknown") {
            return checkTask.promise;
          }
          return { outcome: "planned" as const, detail: makePlan() };
        }),
        purge: vi.fn(() => purgeTask.promise),
        undoSessionPlan: async () => ({ outcome: "planned", detail: makeUndoPlan() }),
        undoSession: vi.fn(() => undoTask.promise),
        triggerScan: vi.fn(() => scanTask.promise),
        createBackup: vi.fn(() => backupTask.promise),
      });

      const connectedView = await t.connectionStatus();
      t.connectionStatus.mockImplementation(async () =>
        connected ? connectedView : { ...connectedView, state: "daemon_unavailable" },
      );

      const initialOptions =
        operation === "scan" || operation === "backup"
          ? {
              initialPage: "settings" as const,
              initialSettingsSection: "maintenance" as const,
            }
          : operation === "check_unknown"
            ? {
                initialPage: "memories" as const,
                initialPurgeBanner: UNKNOWN_BANNER,
              }
            : operation === "retry_cleanup"
              ? {
                  initialPage: "memories" as const,
                  initialPurgeBanner: INCOMPLETE_BANNER,
                }
              : {
                  initialPage: "memories" as const,
                };

      render(<App transport={t} initialOptions={initialOptions} />);

      const assertAtMostOneDialog = () => {
        expect(screen.queryAllByRole("dialog").length).toBeLessThanOrEqual(1);
      };

      // 1. Trigger operation (with rapid double-click when disturbance === "double_click")
      if (operation === "purge") {
        await user.click(await button("永久删除…"));
        await user.type(await screen.findByPlaceholderText("delete"), "delete");
        const submitBtn = await button("永久删除");
        if (disturbance === "double_click") {
          await user.dblClick(submitBtn);
        } else {
          await user.click(submitBtn);
        }
        if (disturbance === "switch_page") {
          await screen.findByText(/正在永久删除…/);
        }
      } else if (operation === "undo") {
        await user.click(await button("撤销这次会话写入的记忆…"));
        const confirmBtn = await button("确认撤销");
        if (disturbance === "double_click") {
          await user.dblClick(confirmBtn);
        } else {
          await user.click(confirmBtn);
        }
      } else if (operation === "check_unknown") {
        const checkBtn = await button("查一下");
        if (disturbance === "double_click") {
          await user.dblClick(checkBtn);
        } else {
          await user.click(checkBtn);
        }
      } else if (operation === "retry_cleanup") {
        const retryBtn = await button("再清理一次");
        if (disturbance === "double_click") {
          await user.dblClick(retryBtn);
        } else {
          await user.click(retryBtn);
        }
      } else if (operation === "scan") {
        const scanBtn = await button("立即采集");
        if (disturbance === "double_click") {
          await user.dblClick(scanBtn);
        } else {
          await user.click(scanBtn);
        }
      } else {
        const backupBtn = await button("立即备份");
        if (disturbance === "double_click") {
          await user.dblClick(backupBtn);
        } else {
          await user.click(backupBtn);
        }
      }

      assertAtMostOneDialog();

      // 2. Apply disturbance while request is in flight
      if (disturbance === "mask") {
        verified = false;
        await focus();
        assertAtMostOneDialog();
      } else if (disturbance === "reconnect") {
        connected = false;
        await focus();
        assertAtMostOneDialog();
      } else if (disturbance === "switch_page") {
        if (operation === "scan" || operation === "backup") {
          await user.click(await button("记忆"));
        } else {
          await user.click(await button("搜索"));
        }
        assertAtMostOneDialog();
      }

      // 3. Settle the in-flight operation
      if (operation === "purge") {
        await act(async () => {
          purgeTask.resolve({
            outcome: "purged",
            detail: makeCompleteResult({
              sessions_deleted: 0,
              events_deleted: 0,
              memories_deleted: 1,
            }),
          });
        });
      } else if (operation === "undo") {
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
      } else if (operation === "check_unknown") {
        await act(async () => {
          checkTask.resolve({ outcome: "planned", detail: makePlan() });
        });
      } else if (operation === "retry_cleanup") {
        cleanupPending = false;
        await act(async () => {
          scanTask.resolve(makeScanReport({ sources_scanned: 19 }));
        });
      } else if (operation === "scan") {
        await act(async () => {
          scanTask.resolve(makeScanReport({ sources_scanned: 37 }));
        });
      } else {
        await act(async () => {
          backupTask.resolve({
            outcome: "created",
            detail: { file_name: "matrix.db", timestamp_ms: NOW, size_bytes: 8192 },
          });
        });
      }

      assertAtMostOneDialog();

      const navButton = (name: string | RegExp) =>
        within(screen.getByRole("navigation", { name: "主导航" })).getByRole("button", { name });

      // 4. Recover from disturbance (unmask / reconnect / return to original page)
      if (disturbance === "mask") {
        verified = true;
        await focus();
      } else if (disturbance === "reconnect") {
        connected = true;
        await focus();
      } else if (disturbance === "switch_page") {
        if (operation === "scan" || operation === "backup") {
          await user.click(navButton("设置"));
        } else if (operation === "purge" || operation === "undo") {
          if (operation === "undo") {
            // The dialog stayed open over the page, so its own summary carries the result.
            expect(
              await within(screen.getByRole("dialog")).findByText(/另有 2 条未改动/),
            ).toHaveTextContent(/有 1 条恢复版本需要你重新批准/);
          }
          if (screen.queryByRole("dialog")) {
            await user.click(await button("关闭"));
          }
          await user.click(navButton("记忆"));
        }
      }

      assertAtMostOneDialog();

      // 5. Verify all 4 invariants: result preserved, called once, <= 1 dialog, button usable
      if (operation === "purge") {
        expect(await screen.findByText(/已永久删除：1 条记忆。清理已完成/)).toBeInTheDocument();
        expect(t.purge).toHaveBeenCalledTimes(1);
        expect(await button("永久删除…")).toBeEnabled();
      } else if (operation === "undo") {
        if (disturbance === "switch_page") {
          // Dialog stayed open over the page and already showed undo summary before we closed it
          expect(t.undoSession).toHaveBeenCalledTimes(1);
          expect(await button("撤销这次会话写入的记忆…")).toBeEnabled();
        } else if (disturbance === "mask") {
          expect(await screen.findByText(/已完成会话撤销/)).toHaveTextContent(/另有 2 条未改动/);
          expect(t.undoSession).toHaveBeenCalledTimes(1);
          expect(await button("撤销这次会话写入的记忆…")).toBeEnabled();
        } else {
          // Dialog stayed open (double_click or reconnect before reconnect reset) OR closed on reconnect
          expect(t.undoSession).toHaveBeenCalledTimes(1);
          const summaryEl = await screen.findByText(/另有 2 条未改动/);
          expect(summaryEl).toBeInTheDocument();
          if (screen.queryByRole("dialog")) {
            await user.click(await button("关闭"));
          }
          expect(await button("撤销这次会话写入的记忆…")).toBeEnabled();
        }
      } else if (operation === "check_unknown") {
        expect(await screen.findByText(/它还在库里/)).toBeInTheDocument();
        expect(t.purgePlan).toHaveBeenCalledTimes(1);
        expect(await button("再查一下")).toBeEnabled();
      } else if (operation === "retry_cleanup") {
        expect(await screen.findByText(/清理已完成/)).toBeInTheDocument();
        expect(t.triggerScan).toHaveBeenCalledTimes(1);
        await user.click(navButton("设置"));
        await user.click(await button(/备份与维护/));
        expect(await button("立即采集")).toBeEnabled();
      } else if (operation === "scan") {
        expect(await screen.findByText(/读了 37 个会话文件/)).toBeInTheDocument();
        expect(t.triggerScan).toHaveBeenCalledTimes(1);
        expect(await button("立即采集")).toBeEnabled();
      } else {
        expect(await screen.findByText("matrix.db")).toBeInTheDocument();
        expect(t.createBackup).toHaveBeenCalledTimes(1);
        expect(await button("立即备份")).toBeEnabled();
      }

      assertAtMostOneDialog();
    },
  );
});

describe("D4 UI third-round review fixes", () => {
  const otherRow = () =>
    makeMemoryListItem({ memory_id: "other", version_id: "other-v", title: "另一条列表" });
  const detailOf = (memoryId: string) => ({
    outcome: "found" as const,
    detail: makeMemoryDetail({
      memory_id: memoryId,
      version: {
        ...makeMemoryDetail().version,
        title: memoryId === "other" ? "另一条详情" : "待改内容",
      },
    }),
  });

  /** Leaves an edited draft of `mem-eff-1` preserved while its own detail cannot be read. */
  async function renderDraftWithUnreadableDetail(user: ReturnType<typeof userEvent.setup>) {
    const purgeTask = makeDeferred<PurgeExecuteOutcomeView>();
    const reads = { failing: false, verified: false };
    const t = createFakeTransport({
      purgePlan: async () => ({ outcome: "planned", detail: makePlan() }),
      maintenanceActivity: async () => ({ purge: true, backup: false, scan: false }),
      purge: () => purgeTask.promise,
      listMemories: async () => ({
        items: [makeMemoryListItem(), otherRow()],
        total: 2,
        next_cursor: null,
      }),
      memoryDetail: async (input) => {
        if (input.memory_id === "mem-eff-1" && reads.failing) {
          if (input.version_id === null && !reads.verified) {
            reads.verified = true;
          } else {
            throw { kind: "daemon_error", message: "读取出错" };
          }
        }
        return detailOf(input.memory_id);
      },
    });
    render(<App transport={t} initialOptions={{ initialPage: "memories" }} />);
    await user.click(await button("永久删除…"));
    await submitPurge(user);
    await screen.findByText(/正在永久删除…/);
    await user.click(await button("修改"));
    await user.type(screen.getByLabelText("标题"), "重要改动");
    reads.failing = true;
    await act(async () => {
      purgeTask.reject({ kind: "outcome_unknown", message: "未知" });
    });
    expect(reads.verified).toBe(true);
    await screen.findByText("读取详情失败");
    reads.failing = false;
    return t;
  }

  it("asks before leaving a preserved draft whose detail failed to load, and keeps it on cancel", async () => {
    const user = userEvent.setup();
    await renderDraftWithUnreadableDetail(user);

    await user.click(await button(/另一条列表/));
    expect(await screen.findByRole("dialog")).toHaveTextContent("放弃尚未保存的修改");
    await user.click(within(screen.getByRole("dialog")).getByRole("button", { name: /继续编辑|留在/ }));
    expect(screen.queryByText("另一条详情")).toBeNull();

    // Re-selecting the draft's own memory gives nothing up, so it neither asks nor drops it.
    await user.click(await button(/生效记忆标题/));
    expect(screen.queryByRole("dialog")).toBeNull();
    expect(await screen.findByLabelText("标题")).toHaveValue("待改内容重要改动");
  });

  it("asks before a filter change drops a preserved draft whose detail failed to load", async () => {
    const user = userEvent.setup();
    await renderDraftWithUnreadableDetail(user);

    await user.selectOptions(screen.getByLabelText("按项目筛选记忆"), "global");
    expect(await screen.findByRole("dialog")).toHaveTextContent("放弃尚未保存的修改");
    expect(screen.getByLabelText("按项目筛选记忆")).toHaveValue("all");
  });

  it("keeps a restored review draft copyable when its proposal already left the queue", async () => {
    const task = makeDeferred<PurgeExecuteOutcomeView>();
    const user = userEvent.setup();
    const plan = makePlan({
      projects_to_scrub: 1,
      projects_total: 1,
      projects: [{ project_id: "proj-1", name: "示例项目", hidden_chars: false }],
      deleted_memories: [
        { ...makePlan().deleted_memories[0]!, memory_id: "mem-1", reason: "project_scope" },
      ],
    });
    const t = createFakeTransport({
      purgePlan: async () => ({ outcome: "planned", detail: plan }),
      purge: () => task.promise,
      maintenanceActivity: async () => ({ purge: true, backup: false, scan: false }),
      memoryDetail: async () => detailOf("mem-1"),
    });
    render(
      <App
        transport={t}
        initialOptions={{
          initialPage: "review",
          initialPurgeDialog: { target: { kind: "project", id: "proj-1" } },
        }}
      />,
    );
    await submitPurge(user);
    await screen.findByText(/正在永久删除…/);
    await user.click(await button("改后批准"));
    await user.type(screen.getByLabelText("标题"), "重要改动");
    t.listPendingReviews.mockResolvedValue({ items: [], total: 0, next_cursor: null });
    await act(async () => {
      task.reject({ kind: "outcome_unknown", message: "未知" });
    });

    expect(await screen.findByText(/你的草稿已完整保留/)).toBeInTheDocument();
    expect(screen.getByText(/^标题：.*重要改动$/)).toBeInTheDocument();
    await user.click(await button("设置"));
    expect(await screen.findByRole("dialog")).toHaveTextContent("放弃尚未保存的修改");
  });

  it("rebuilds a plan reopened after an unknown undo outcome when the daemon reconnects", async () => {
    const user = userEvent.setup();
    let connected = true;
    let changed = false;
    const t = createFakeTransport({
      daemonStatus: async () => {
        if (!connected) throw { kind: "daemon_unavailable", message: "断线" };
        return makeDaemonStatus();
      },
      undoSessionPlan: async () =>
        changed
          ? { outcome: "nothing_to_undo", detail: { skipped: [] } }
          : { outcome: "planned", detail: makeUndoPlan() },
      undoSession: async () => {
        throw { kind: "outcome_unknown", message: "未知" };
      },
    });
    const connectedView = await t.connectionStatus();
    t.connectionStatus.mockImplementation(async () =>
      connected ? connectedView : { ...connectedView, state: "daemon_unavailable" },
    );
    render(
      <App
        transport={t}
        initialOptions={{
          initialPage: "memories",
          initialUndoDialog: {
            provider: "claude_code",
            nativeSessionId: "nat-1",
            sessionLabel: "旧会话名称",
          },
        }}
      />,
    );
    await user.click(await button("确认撤销"));
    await user.click(await button("查一下"));
    await user.click(await button("重新查看计划"));
    await button("确认撤销");

    connected = false;
    await focus();
    changed = true;
    connected = true;
    await focus();

    await waitFor(() => expect(t.undoSessionPlan).toHaveBeenCalledTimes(4));
    expect(await screen.findByRole("dialog")).not.toHaveTextContent("旧会话名称");
    expect(screen.queryByRole("button", { name: "确认撤销" })).toBeNull();
  });

  it("keeps an unchecked unknown undo outcome across a reconnect but drops the old session label", async () => {
    const user = userEvent.setup();
    let connected = true;
    const t = createFakeTransport({
      daemonStatus: async () => {
        if (!connected) throw { kind: "daemon_unavailable", message: "断线" };
        return makeDaemonStatus();
      },
      undoSessionPlan: async () => ({ outcome: "planned", detail: makeUndoPlan() }),
      undoSession: async () => {
        throw { kind: "outcome_unknown", message: "未知" };
      },
    });
    const connectedView = await t.connectionStatus();
    t.connectionStatus.mockImplementation(async () =>
      connected ? connectedView : { ...connectedView, state: "daemon_unavailable" },
    );
    render(
      <App
        transport={t}
        initialOptions={{
          initialPage: "memories",
          initialUndoDialog: {
            provider: "claude_code",
            nativeSessionId: "nat-1",
            sessionLabel: "旧会话名称",
          },
        }}
      />,
    );
    await user.click(await button("确认撤销"));
    await screen.findByText("不知道有没有撤销成功");

    connected = false;
    await focus();
    connected = true;
    await focus();

    expect(await screen.findByText("不知道有没有撤销成功")).toBeInTheDocument();
    expect(screen.getByRole("dialog")).not.toHaveTextContent("旧会话名称");
  });

  it("still says the undo outcome is unknown when its check is cut off by a disconnect", async () => {
    const user = userEvent.setup();
    let connected = true;
    const t = createFakeTransport({
      daemonStatus: async () => {
        if (!connected) throw { kind: "daemon_unavailable", message: "断线" };
        return makeDaemonStatus();
      },
      undoSessionPlan: async () => {
        if (!connected) throw { kind: "daemon_unavailable", message: "断线" };
        return { outcome: "planned", detail: makeUndoPlan() };
      },
      undoSession: async () => {
        throw { kind: "outcome_unknown", message: "未知" };
      },
    });
    const connectedView = await t.connectionStatus();
    t.connectionStatus.mockImplementation(async () =>
      connected ? connectedView : { ...connectedView, state: "daemon_unavailable" },
    );
    render(
      <App
        transport={t}
        initialOptions={{
          initialPage: "memories",
          initialUndoDialog: {
            provider: "claude_code",
            nativeSessionId: "nat-1",
            sessionLabel: "旧会话名称",
          },
        }}
      />,
    );
    await user.click(await button("确认撤销"));
    const check = await button("查一下");
    connected = false;
    await user.click(check);
    connected = true;
    await focus();

    expect(await screen.findByText("不知道有没有撤销成功")).toBeInTheDocument();
    expect(await screen.findByText(/现在还有 1 条可以撤销/)).toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "确认撤销" })).toBeNull();
    expect(screen.getByRole("dialog")).not.toHaveTextContent("旧会话名称");

    await user.click(await button("重新查看计划"));
    expect(await button("确认撤销")).toBeEnabled();
    expect(t.undoSession).toHaveBeenCalledTimes(1);
  });

  it("does not leave the undo check stuck when a purge check settles first", async () => {
    const user = userEvent.setup();
    const purgeCheck = makeDeferred<PurgePlanOutcomeView>();
    let planReads = 0;
    const t = createFakeTransport({
      memoryDetail: async () => ({
        outcome: "found",
        detail: makeMemoryDetail({
          versions: [
            { ...makeMemoryDetail().versions[0]!, session_id: null, native_session_id: "nat-1" },
          ],
        }),
      }),
      purgePlan: () => purgeCheck.promise,
      undoSessionPlan: async () => {
        planReads += 1;
        if (planReads === 1) return { outcome: "planned", detail: makeUndoPlan() };
        if (planReads === 2) return new Promise<never>(() => {});
        return { outcome: "nothing_to_undo", detail: { skipped: [] } };
      },
      undoSession: async () => {
        throw { kind: "outcome_unknown", message: "未知" };
      },
    });
    render(
      <App
        transport={t}
        initialOptions={{
          initialPage: "memories",
          initialPurgeBanner: { ...UNKNOWN_BANNER, target: { kind: "memory", id: "other" } },
        }}
      />,
    );
    await user.click(await button("查一下"));
    await user.click(await button("撤销这次会话写入的记忆…"));
    await user.click(await button("确认撤销"));
    await user.click(await button("查一下"));
    expect(planReads).toBe(2);

    await act(async () => {
      purgeCheck.resolve({ outcome: "not_found" });
    });
    await waitFor(() => expect(planReads).toBe(3));
    expect(screen.queryByRole("button", { name: "正在核对…" })).toBeNull();
  });
});
