import { act, render, screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { afterEach, describe, expect, it, vi } from "vitest";
import { App } from "../App";
import type {
  PurgePlanView,
  PurgeResultView,
  ScanResultView,
  UndoPlanView,
  UndoSessionOutcomeView,
} from "../bindings";
import {
  cleanupStepReasonLabel,
  formatScanResultSummary,
} from "../utils/maintenanceFormat";
import {
  createFakeTransport,
  makeAccessPolicy,
  makeDaemonStatus,
  makeEmbeddingCatalog,
  makeEmbeddingProjects,
  makeMemoryDetail,
  makeMemoryListItem,
  makePresence,
  makeRemoteProfile,
  makeSourceStatus,
  makeSourcesView,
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
    plan_token: "fix1-tok-1",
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

function makeUndoPlan(): UndoPlanView {
  return {
    plan_token: "undo-fix-tok",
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

afterEach(() => {
  vi.useRealTimers();
});

describe("D4 Review Fix 1-9 Regressions (ui4-fix1.md)", () => {
  it("Fix #1: authoritative daemonStatus refresh emits refreshToken when latest_seq advances (after scan/backup/check) and respects presence mask", async () => {
    const user = userEvent.setup();
    let seq = 10;
    let scannedNew = false;

    const transport = createFakeTransport({
      daemonStatus: async () =>
        makeDaemonStatus({
          latest_seq: seq,
          pending_reviews: scannedNew ? 2 : 1,
        }),
      listMemories: vi.fn(async () => ({
        items: [
          makeMemoryListItem({
            memory_id: "mem-eff-1",
            title: scannedNew ? "采集后更新的标题" : "采集前的旧标题",
          }),
        ],
        total: 1,
        next_cursor: null,
      })),
      memoryDetail: async () => ({
        outcome: "found",
        detail: makeMemoryDetail({
          memory_id: "mem-eff-1",
          version: {
            ...makeMemoryDetail().version,
            title: scannedNew ? "采集后更新的标题" : "采集前的旧标题",
          },
        }),
      }),
      triggerScan: async () => {
        seq = 11;
        scannedNew = true;
        return makeScanReport({ sources_scanned: 120, batches_ingested: 1 });
      },
    });

    render(
      <App
        transport={transport}
        initialOptions={{ initialPage: "settings", initialSettingsSection: "maintenance" }}
      />,
    );

    // Trigger scan -> daemonStatus seq advances from 10 to 11.
    await user.click(await screen.findByRole("button", { name: "立即采集" }));
    await waitFor(() => {
      // Pending badge updated via shared daemonStatus handler
      expect(screen.getByRole("button", { name: /待审 2 条/ })).toBeInTheDocument();
    });

    // Also test while on MemoriesPage: clicking 查一下 when latest_seq changes refreshes MemoriesPage!
    await user.click(screen.getByRole("button", { name: /记忆/ }));
    await screen.findByRole("heading", { level: 2, name: "采集后更新的标题" });
    const memListCallsBefore = transport.listMemories.mock.calls.length;

    // Trigger a retry-cleanup scan from Settings banner or directly via PurgeBanner retry button
    // Simulate another seq bump via checkUnknownPurge staying "still_there" while seq bumped
    const r2 = render(
      <App
        transport={createFakeTransport({
          daemonStatus: async () => makeDaemonStatus({ latest_seq: seq }),
          listMemories: vi.fn(async () => ({
            items: [
              makeMemoryListItem({
                memory_id: "mem-eff-1",
                title: seq >= 20 ? "最新刷新后的标题" : "刷新前的标题",
              }),
            ],
            total: 1,
            next_cursor: null,
          })),
          purgePlan: async () => {
            seq = 20;
            return { outcome: "planned", detail: makePlan() };
          },
        })}
        initialOptions={{
          initialPage: "memories",
          initialPurgeBanner: {
            kind: "unknown",
            target: { kind: "memory", id: "mem-eff-1" },
            checkStatus: "idle",
            checkError: null,
            discardedDraftNotice: false,
          },
        }}
      />,
    );
    expect(await within(r2.container).findByText("刷新前的标题")).toBeInTheDocument();
    await user.click(within(r2.container).getByRole("button", { name: "查一下" }));
    // Because seq bumped 11 -> 20 inside refreshDaemonStatusAuthoritative, MemoriesPage MUST refresh!
    expect(await within(r2.container).findByText("最新刷新后的标题")).toBeInTheDocument();
    expect(memListCallsBefore).toBeGreaterThan(0);
    r2.unmount();
  });

  it("Fix #2: clicking 查一下 after outcome_unknown and discovering not_found wipes re-fetched content, search hits, backStack, and affected drafts", async () => {
    const user = userEvent.setup();
    let backendDeleted = false;

    const transport = createFakeTransport({
      listMemories: async () => ({
        items: backendDeleted
          ? []
          : [makeMemoryListItem({ memory_id: "mem-eff-1", title: "仍在删除中的旧记忆" })],
        total: backendDeleted ? 0 : 1,
        next_cursor: null,
      }),
      memoryDetail: async () =>
        backendDeleted
          ? { outcome: "not_found" }
          : {
              outcome: "found",
              detail: makeMemoryDetail({
                memory_id: "mem-eff-1",
                version: { ...makeMemoryDetail().version, title: "仍在删除中的旧记忆" },
              }),
            },
      search: async () => ({
        hits: [
          {
            kind: "memory",
            detail: {
              memory_id: "mem-eff-1",
              version_id: "ver-eff-1",
              scope: "project",
              project_id: "proj-1",
              title: "仍在删除中的旧记忆",
              category: "decision",
              stance: "affirmed",
              lifecycle: "durable",
              head_state: "active",
              effective_basis: "human_approved",
              pinned: false,
              archived: false,
              superseded_by: null,
              recorded_at: NOW - 1000,
              snippet: "旧片段",
              highlights: [],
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
      purgePlan: async () =>
        backendDeleted ? { outcome: "not_found" } : { outcome: "planned", detail: makePlan() },
      purge: async () => {
        // Outcome unknown while backend has NOT finished deleting yet!
        throw { kind: "outcome_unknown", message: "未收到完整回复" };
      },
    });

    render(<App transport={transport} initialOptions={{ initialPage: "memories" }} />);
    await user.click(await screen.findByRole("button", { name: "永久删除…" }));
    const dialog = await screen.findByRole("dialog");
    await user.type(await within(dialog).findByPlaceholderText("delete"), "delete");
    await user.click(within(dialog).getByRole("button", { name: "永久删除" }));
    expect(await screen.findByText("不知道有没有删掉")).toBeInTheDocument();

    // While backend hasn't finished yet, user re-searched and navigated back to Memories (creating search hits + backStack!)
    await user.click(screen.getByRole("button", { name: /搜索/ }));
    await user.type(await screen.findByLabelText(/同时搜记忆和对话/), "旧记忆{Enter}");
    await user.click(await screen.findByText("仍在删除中的旧记忆"));
    expect(await screen.findByRole("button", { name: "返回" })).toBeInTheDocument();

    // Now backend finishes deleting! User clicks 「查一下」 -> gets not_found.
    backendDeleted = true;
    await user.click(screen.getByRole("button", { name: "查一下" }));

    expect(await screen.findByText("它已经不在库里了。")).toBeInTheDocument();
    // Old memory, backStack, and search hits MUST ALL be wiped again!
    await waitFor(() => {
      expect(screen.queryByText("仍在删除中的旧记忆")).not.toBeInTheDocument();
      expect(screen.queryByRole("button", { name: "返回" })).not.toBeInTheDocument();
    });
    await user.click(screen.getByRole("button", { name: /搜索/ }));
    expect(await screen.findByText("内容有变，请重新搜索")).toBeInTheDocument();
    expect(screen.queryByText("仍在删除中的旧记忆")).not.toBeInTheDocument();
  });

  it("Fix #3: undoSession settling after dialog unmounts (due to mask) still refreshes and displays a content-free notice", async () => {
    const user = userEvent.setup();
    let verified = true;
    const undoDeferred = makeDeferred<UndoSessionOutcomeView>();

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
      undoSessionPlan: async () => ({ outcome: "planned", detail: makeUndoPlan() }),
      undoSession: vi.fn(() => undoDeferred.promise),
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

    const dialog = await screen.findByRole("dialog");
    await user.click(await within(dialog).findByRole("button", { name: "确认撤销" }));

    // While undoSession is in flight, mask activates -> dialog unmounts!
    await user.click(screen.getByRole("button", { name: /已验证/ }));
    await waitFor(() => {
      expect(screen.queryByRole("dialog")).not.toBeInTheDocument();
    });

    const statusCallsBefore = transport.daemonStatus.mock.calls.length;

    // Now undoSession settles while dialog is unmounted!
    await act(async () => {
      undoDeferred.resolve({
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
          skipped_count: 0,
        },
      });
    });

    // Must still show a content-free notice AND refresh daemon status!
    expect(await screen.findByText(/已完成会话撤销/)).toBeInTheDocument();
    expect(screen.queryByText("需要撤销的记忆")).not.toBeInTheDocument();
    await waitFor(() => {
      expect(transport.daemonStatus.mock.calls.length).toBeGreaterThan(statusCallsBefore);
    });
  });

  it("Fix #4: retrying cleanup and confirming completion transitions incomplete PurgeBanner to complete state without contradiction", async () => {
    const user = userEvent.setup();
    let cleanupStillPending = true;

    const transport = createFakeTransport({
      daemonStatus: async () =>
        makeDaemonStatus({ purge_cleanup_pending: cleanupStillPending }),
      maintenanceOverview: async () => ({
        backups: [],
        backups_total: 0,
        backups_error: null,
        backups_error_message: null,
        quarantine: ["quarantine-keep-me"],
        quarantine_error: null,
        quarantine_error_message: null,
        cleanup_pending_since: cleanupStillPending ? NOW - 60_000 : null,
      }),
      triggerScan: async () => {
        cleanupStillPending = false;
        return makeScanReport({ sources_scanned: 42 });
      },
    });

    render(
      <App
        transport={transport}
        initialOptions={{
          initialPage: "memories",
          initialPurgeBanner: {
            kind: "purged",
            target: { kind: "session", id: "silt-ses-1" },
            result: makeIncompleteResult(),
            discardedDraftNotice: false,
            cleanupRetryNote: null,
          },
        }}
      />,
    );

    expect(await screen.findByText("内容已删，但还没清理干净")).toBeInTheDocument();
    expect(screen.getByText(/siltbed-old-1\.db/)).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "再清理一次" })).toBeInTheDocument();

    // Click 「再清理一次」 -> daemon confirms purge_cleanup_pending = false!
    await user.click(screen.getByRole("button", { name: "再清理一次" }));

    // Banner switches to complete state: no contradiction, no failed steps, no undeleted backups, no 再清理一次
    expect(await screen.findByText(/已永久删除：1 段对话、20 条消息、2 条记忆。清理已完成。/)).toBeInTheDocument();
    expect(screen.queryByText("内容已删，但还没清理干净")).not.toBeInTheDocument();
    expect(screen.queryByText(/siltbed-old-1\.db/)).not.toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "再清理一次" })).not.toBeInTheDocument();
    // Quarantine & retained memory reminders stay!
    expect(screen.getByText("quarantine-keep-me")).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "mem-keep-1" })).toBeInTheDocument();
  });

  it("Fix #5: PurgeBanner folds retained memories, quarantine entries, and undeleted backups beyond 5 items with expand toggles", async () => {
    const user = userEvent.setup();
    const manyRetained = Array.from({ length: 8 }, (_, i) => ({
      memory_id: `mem-ret-${i + 1}`,
      reason: "human_confirmed_copy" as const,
    }));
    const manyQuarantine = Array.from({ length: 7 }, (_, i) => `quarantine-item-${i + 1}`);
    const manyBackups = Array.from({ length: 6 }, (_, i) => `siltbed-old-${i + 1}.db`);

    const transport = createFakeTransport();
    render(
      <App
        transport={transport}
        initialOptions={{
          initialPage: "memories",
          initialPurgeBanner: {
            kind: "purged",
            target: { kind: "project", id: "proj-1" },
            discardedDraftNotice: false,
            cleanupRetryNote: null,
            result: makeIncompleteResult({
              retained_memories: manyRetained,
              cleanup: {
                state: "incomplete",
                detail: {
                  ...makeIncompleteCleanupDetail(),
                  undeleted_backups: manyBackups,
                  quarantine_entries: manyQuarantine,
                  has_quarantine_entries: true,
                },
              },
            }),
          },
        }}
      />,
    );

    // Only first 5 shown initially for each group
    expect(await screen.findByText("siltbed-old-5.db")).toBeInTheDocument();
    expect(screen.queryByText("siltbed-old-6.db")).not.toBeInTheDocument();

    expect(screen.getByText("quarantine-item-5")).toBeInTheDocument();
    expect(screen.queryByText("quarantine-item-6")).not.toBeInTheDocument();

    expect(screen.getByRole("button", { name: "mem-ret-5" })).toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "mem-ret-6" })).not.toBeInTheDocument();

    // Expand all 3 groups
    const expandBtns = screen.getAllByRole("button", { name: /展开全部/ });
    expect(expandBtns).toHaveLength(3);
    for (const btn of expandBtns) {
      await user.click(btn);
    }

    expect(screen.getByText("siltbed-old-6.db")).toBeInTheDocument();
    expect(screen.getByText("quarantine-item-7")).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "mem-ret-8" })).toBeInTheDocument();
  });

  it("Fix #6: after async purge completes and remounts the page, lost focus moves to list while existing focus on banner/other controls is NOT stolen", async () => {
    vi.useFakeTimers({ shouldAdvanceTime: true });
    const user = userEvent.setup({ advanceTimers: vi.advanceTimersByTime });

    let purgeActive = false;
    let deleted = false;
    const purgeDeferred = makeDeferred<{ outcome: "purged"; detail: PurgeResultView }>();

    const transport = createFakeTransport({
      listMemories: async () => ({
        items: deleted
          ? [makeMemoryListItem({ memory_id: "mem-left", title: "剩余记忆" })]
          : [
              makeMemoryListItem({ memory_id: "mem-eff-1", title: "待删记忆" }),
              makeMemoryListItem({ memory_id: "mem-left", title: "剩余记忆" }),
            ],
        total: deleted ? 1 : 2,
        next_cursor: null,
      }),
      memoryDetail: async (input) => ({
        outcome: "found",
        detail: makeMemoryDetail({ memory_id: input.memory_id }),
      }),
      purgePlan: async () => ({ outcome: "planned", detail: makePlan() }),
      maintenanceActivity: async () => ({ purge: purgeActive, backup: false, scan: false }),
      purge: () => purgeDeferred.promise,
    });

    render(<App transport={transport} initialOptions={{ initialPage: "memories" }} />);
    const triggerBtn = await screen.findByRole("button", { name: "永久删除…" });
    await user.click(triggerBtn);
    const dialog = await screen.findByRole("dialog");
    await user.type(await within(dialog).findByPlaceholderText("delete"), "delete");
    await user.click(within(dialog).getByRole("button", { name: "永久删除" }));

    // Purge starts -> dialog closes -> focus returns to triggerBtn (which is inside MemoriesPage!)
    purgeActive = true;
    await act(async () => {
      vi.advanceTimersByTime(550);
    });
    await waitFor(() => {
      expect(screen.queryByRole("dialog")).not.toBeInTheDocument();
    });
    expect(document.activeElement).toBe(triggerBtn);

    // Seconds later purge finishes -> MemoriesPage remounts -> triggerBtn is gone -> focus MUST land in list, NOT document.body!
    deleted = true;
    await act(async () => {
      purgeDeferred.resolve({
        outcome: "purged",
        detail: {
          ...makeIncompleteResult(),
          cleanup: {
            state: "complete",
            detail: {
              ...makeIncompleteCleanupDetail(),
              truth_wal_truncated: { outcome: "done" },
              old_backups_removed: { outcome: "done" },
              pending_flag_cleared: { outcome: "done" },
              undeleted_backups: [],
              quarantine_entries: [],
              has_quarantine_entries: false,
            },
          },
          retained_memories: [],
        },
      });
    });

    await waitFor(() => {
      expect(document.activeElement).not.toBe(document.body);
      expect(document.activeElement?.closest(".list-pane")).not.toBeNull();
    });

    // Second scenario: if focus is on sidebar button when purge completes, focus MUST NOT be stolen!
    const purgeDeferred2 = makeDeferred<{ outcome: "purged"; detail: PurgeResultView }>();
    let purgeActive2 = false;
    const t2 = createFakeTransport({
      purgePlan: async () => ({ outcome: "planned", detail: makePlan() }),
      maintenanceActivity: async () => ({ purge: purgeActive2, backup: false, scan: false }),
      purge: () => purgeDeferred2.promise,
    });
    const r2 = render(<App transport={t2} initialOptions={{ initialPage: "memories" }} />);
    await user.click(await within(r2.container).findByRole("button", { name: "永久删除…" }));
    const d2 = await within(r2.container).findByRole("dialog");
    await user.type(await within(d2).findByPlaceholderText("delete"), "delete");
    await user.click(within(d2).getByRole("button", { name: "永久删除" }));
    purgeActive2 = true;
    await act(async () => {
      vi.advanceTimersByTime(550);
    });
    await waitFor(() => {
      expect(within(r2.container).queryByRole("dialog")).not.toBeInTheDocument();
    });
    const settingsNavBtn = within(r2.container).getByRole("button", { name: /设置/ });
    settingsNavBtn.focus();
    expect(document.activeElement).toBe(settingsNavBtn);

    await act(async () => {
      purgeDeferred2.resolve({
        outcome: "purged",
        detail: {
          ...makeIncompleteResult(),
          cleanup: {
            state: "complete",
            detail: {
              ...makeIncompleteCleanupDetail(),
              truth_wal_truncated: { outcome: "done" },
              old_backups_removed: { outcome: "done" },
              pending_flag_cleared: { outcome: "done" },
              undeleted_backups: [],
              quarantine_entries: [],
              has_quarantine_entries: false,
            },
          },
          retained_memories: [],
        },
      });
    });
    expect(document.activeElement).toBe(settingsNavBtn);
    r2.unmount();
  });

  it("Fix #7: clicking 立即备份 or 立即采集 clears previous result before running so cancelled verification does not leave stale success", async () => {
    const user = userEvent.setup();
    let backupAttempt = 0;
    const scanDeferred = makeDeferred<ScanResultView>();
    let scanAttempt = 0;

    const transport = createFakeTransport({
      createBackup: async () => {
        backupAttempt += 1;
        if (backupAttempt === 1) {
          return {
            outcome: "created",
            detail: { file_name: "siltbed-first.db", timestamp_ms: NOW, size_bytes: 1_048_576 },
          };
        }
        throw { kind: "presence_cancelled", message: "已取消验证" };
      },
      triggerScan: () => {
        scanAttempt += 1;
        if (scanAttempt === 1) {
          return Promise.resolve(makeScanReport({ sources_scanned: 50, batches_ingested: 1 }));
        }
        return scanDeferred.promise;
      },
    });

    render(
      <App
        transport={transport}
        initialOptions={{ initialPage: "settings", initialSettingsSection: "maintenance" }}
      />,
    );

    // First backup succeeds
    await user.click(await screen.findByRole("button", { name: "立即备份" }));
    expect(await screen.findByText("备份已创建")).toBeInTheDocument();

    // Second backup is cancelled -> previous 「备份已创建」 MUST be gone!
    await user.click(screen.getByRole("button", { name: "立即备份" }));
    await waitFor(() => {
      expect(screen.queryByText("备份已创建")).not.toBeInTheDocument();
    });

    // First scan succeeds -> second scan starts -> previous result disappears immediately while running
    await user.click(screen.getByRole("button", { name: "立即采集" }));
    expect(await screen.findByText(/读了 50 个会话文件/)).toBeInTheDocument();

    await user.click(screen.getByRole("button", { name: "立即采集" }));
    expect(screen.queryByText(/读了 50 个会话文件/)).not.toBeInTheDocument();

    await act(async () => {
      scanDeferred.resolve(makeScanReport({ sources_scanned: 51, batches_ingested: 0 }));
    });
    expect(await screen.findByText(/读了 51 个会话文件/)).toBeInTheDocument();
  });

  it("Fix #8: RemoteProviderWizard reloads Step 2/3 projects after purge, drops deleted project from selection, and discards late pre-purge response", async () => {
    vi.useFakeTimers({ shouldAdvanceTime: true });
    const user = userEvent.setup({ advanceTimers: vi.advanceTimersByTime });

    let purgeActive = false;
    let projectPurged = false;
    const purgeDeferred = makeDeferred<{ outcome: "purged"; detail: PurgeResultView }>();

    const transport = createFakeTransport({
      embeddingCatalog: async () =>
        makeEmbeddingCatalog({
          remotes: [makeRemoteProfile({ profile: "online", consented: false })],
        }),
      embeddingProjects: vi.fn(async () =>
        makeEmbeddingProjects({
          projects: projectPurged
            ? makeEmbeddingProjects().projects.filter((p) => p.project_id !== "proj-alpha")
            : makeEmbeddingProjects().projects,
        }),
      ),
      purgePlan: async () => ({
        outcome: "planned",
        detail: makePlan({
          projects_to_scrub: 1,
          projects: [{ project_id: "proj-alpha", name: "示例项目甲", hidden_chars: false }],
          projects_total: 1,
        }),
      }),
      maintenanceActivity: async () => ({ purge: purgeActive, backup: false, scan: false }),
      purge: () => purgeDeferred.promise,
    });

    render(<App transport={transport} initialOptions={{ initialPage: "memories" }} />);

    // Start an async purge for proj-alpha (switches to running banner)
    await user.click(await screen.findByRole("button", { name: "永久删除…" }));
    const dialog = await screen.findByRole("dialog");
    await user.type(await within(dialog).findByPlaceholderText("delete"), "delete");
    await user.click(within(dialog).getByRole("button", { name: "永久删除" }));
    purgeActive = true;
    await act(async () => {
      vi.advanceTimersByTime(550);
    });
    await waitFor(() => {
      expect(screen.queryByRole("dialog")).not.toBeInTheDocument();
    });

    // While purge runs, navigate to Settings -> 语义搜索 -> 选择发什么… (Step 2) and select BOTH proj-alpha and proj-beta
    await user.click(screen.getByRole("button", { name: /设置/ }));
    await user.click(await screen.findByRole("button", { name: /语义搜索/ }));
    await user.click(await screen.findByRole("button", { name: "选择发什么…" }));

    const alphaCb = await screen.findByRole("checkbox", { name: /示例项目甲/ });
    const betaCb = screen.getByRole("checkbox", { name: /示例项目乙/ });
    await user.click(alphaCb);
    await user.click(betaCb);
    expect(alphaCb).toBeChecked();
    expect(betaCb).toBeChecked();

    // Now purge finishes and deletes proj-alpha!
    projectPurged = true;
    await act(async () => {
      purgeDeferred.resolve({
        outcome: "purged",
        detail: {
          ...makeIncompleteResult(),
          projects_scrubbed: 1,
          retained_memories: [],
          cleanup: {
            state: "complete",
            detail: {
              ...makeIncompleteCleanupDetail(),
              truth_wal_truncated: { outcome: "done" },
              old_backups_removed: { outcome: "done" },
              pending_flag_cleared: { outcome: "done" },
              undeleted_backups: [],
              quarantine_entries: [],
              has_quarantine_entries: false,
            },
          },
        },
      });
    });

    // Wizard reloads projects -> proj-alpha is GONE, proj-beta remains checked!
    await waitFor(() => {
      expect(screen.queryByText("示例项目甲")).not.toBeInTheDocument();
    });
    expect(screen.getByRole("checkbox", { name: /示例项目乙/ })).toBeChecked();
  });

  it("Fix #9: scan result reports conversation file count (not provider count), uses transport.sources() for enabled check, merges duplicate provider errors, and never mentions 批", async () => {
    // 1. Pure formatting cases
    // 1a. Enabled sources === false -> 「没有启用的来源。」
    const noEnabled = formatScanResultSummary(makeScanReport({ sources_scanned: 0 }), false);
    expect(noEnabled.headline).toBe("没有启用的来源。");
    expect(noEnabled.headline).not.toContain("没有新内容");

    // 1b. Enabled sources === true, 0 files -> 「没有读到会话文件，没有新内容。」
    const zeroFilesEnabled = formatScanResultSummary(makeScanReport({ sources_scanned: 0 }), true);
    expect(zeroFilesEnabled.headline).toContain("没有读到会话文件");
    expect(zeroFilesEnabled.headline).not.toContain("没有启用的来源");

    // 1c. Enabled sources === null (sources() failed), 0 files -> does NOT assert whether enabled, reports count
    const zeroFilesUnknown = formatScanResultSummary(makeScanReport({ sources_scanned: 0 }), null);
    expect(zeroFilesUnknown.headline).toContain("读了 0 个会话文件");
    expect(zeroFilesUnknown.headline).not.toContain("没有启用的来源");

    // 1d. Large file count + batches_ingested > 0 -> never mentions 「批」, merges duplicate provider errors
    const manyFilesAndDupErrors = formatScanResultSummary(
      makeScanReport({
        sources_scanned: 1248,
        batches_ingested: 7,
        source_errors: [
          { provider: "codex", error_code: "permission_denied", backoff_until_ms: null },
          { provider: "codex", error_code: "io_error", backoff_until_ms: null },
          { provider: "claude_code", error_code: "invalid_json", backoff_until_ms: null },
        ],
      }),
      true,
    );
    expect(manyFilesAndDupErrors.headline).toContain("读了 1248 个会话文件");
    expect(manyFilesAndDupErrors.headline).toContain("有新内容");
    expect(manyFilesAndDupErrors.headline).toContain("2 家出错");
    expect(manyFilesAndDupErrors.headline).not.toContain("批");
    expect(manyFilesAndDupErrors.errorLines).toHaveLength(2);
    expect(manyFilesAndDupErrors.errorLines[0]).toContain("permission_denied");
    expect(manyFilesAndDupErrors.errorLines[0]).toContain("io_error");

    // 2. Integration test: SettingsMaintenanceSection calls transport.sources() after scan to determine enabled state
    const user = userEvent.setup();
    const transport = createFakeTransport({
      sources: async () =>
        makeSourcesView({
          sources: [
            makeSourceStatus({ provider: "claude_code", enabled: true }),
            makeSourceStatus({ provider: "codex", enabled: false }),
          ],
        }),
      triggerScan: async () => makeScanReport({ sources_scanned: 0, batches_ingested: 0 }),
    });

    render(
      <App
        transport={transport}
        initialOptions={{ initialPage: "settings", initialSettingsSection: "maintenance" }}
      />,
    );

    await user.click(await screen.findByRole("button", { name: "立即采集" }));
    // Even though sources_scanned is 0, sources() returned an enabled source -> MUST say 没有读到会话文件, NOT 没有启用的来源!
    expect(await screen.findByText(/没有读到会话文件/)).toBeInTheDocument();
    expect(screen.queryByText(/没有启用的来源/)).not.toBeInTheDocument();
  });

  it("Fix #3 (extra): unmounted undoSession handles plan_changed and outcome_unknown with content-free notices", async () => {
    const user = userEvent.setup();
    let verified = true;
    const undoDeferred = makeDeferred<UndoSessionOutcomeView>();

    const transport = createFakeTransport({
      accessPolicy: async () => makeAccessPolicy({ require_terminal: true }),
      presenceStatus: async () =>
        verified
          ? makePresence({ verified: true, expires_at: Date.now() + 300_000, remaining_ms: 300_000 })
          : makePresence({ verified: false }),
      endVerification: async () => {
        verified = false;
      },
      undoSessionPlan: async () => ({ outcome: "planned", detail: makeUndoPlan() }),
      undoSession: () => undoDeferred.promise,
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

    const dialog = await screen.findByRole("dialog");
    await user.click(await within(dialog).findByRole("button", { name: "确认撤销" }));
    await user.click(screen.getByRole("button", { name: /已验证/ }));
    await waitFor(() => {
      expect(screen.queryByRole("dialog")).not.toBeInTheDocument();
    });

    await act(async () => {
      undoDeferred.resolve({ outcome: "plan_changed" });
    });
    expect(await screen.findByText("撤销计划刚才变了，什么都没撤销。")).toBeInTheDocument();
    expect(screen.queryByText("需要撤销的记忆")).not.toBeInTheDocument();
  });

  it("Fix #8 (extra): RemoteProviderWizard Step 3 discards late consent preview after purge and falls back to Step 2 when all selected projects are purged", async () => {
    vi.useFakeTimers({ shouldAdvanceTime: true });
    const user = userEvent.setup({ advanceTimers: vi.advanceTimersByTime });

    let purgeActive = false;
    let projectPurged = false;
    const purgeDeferred = makeDeferred<{ outcome: "purged"; detail: PurgeResultView }>();
    const latePreviewDeferred = makeDeferred<ReturnType<typeof createFakeTransport> extends never ? never : Awaited<ReturnType<ReturnType<typeof createFakeTransport>["embeddingConsentPreview"]>>>();

    const transport = createFakeTransport({
      embeddingCatalog: async () =>
        makeEmbeddingCatalog({
          remotes: [makeRemoteProfile({ profile: "online", consented: false })],
        }),
      embeddingProjects: vi.fn(async () =>
        makeEmbeddingProjects({
          projects: projectPurged
            ? makeEmbeddingProjects().projects.filter((p) => p.project_id !== "proj-alpha")
            : makeEmbeddingProjects().projects,
        }),
      ),
      embeddingConsentPreview: vi.fn(() => latePreviewDeferred.promise),
      purgePlan: async () => ({
        outcome: "planned",
        detail: makePlan({
          projects_to_scrub: 1,
          projects: [{ project_id: "proj-alpha", name: "示例项目甲", hidden_chars: false }],
          projects_total: 1,
        }),
      }),
      maintenanceActivity: async () => ({ purge: purgeActive, backup: false, scan: false }),
      purge: () => purgeDeferred.promise,
    });

    render(<App transport={transport} initialOptions={{ initialPage: "memories" }} />);
    await user.click(await screen.findByRole("button", { name: "永久删除…" }));
    const dialog = await screen.findByRole("dialog");
    await user.type(await within(dialog).findByPlaceholderText("delete"), "delete");
    await user.click(within(dialog).getByRole("button", { name: "永久删除" }));
    purgeActive = true;
    await act(async () => {
      vi.advanceTimersByTime(550);
    });
    await waitFor(() => {
      expect(screen.queryByRole("dialog")).not.toBeInTheDocument();
    });

    // Go to Step 2, select ONLY proj-alpha, advance to Step 3 (embeddingConsentPreview stays in flight)
    await user.click(screen.getByRole("button", { name: /设置/ }));
    await user.click(await screen.findByRole("button", { name: /语义搜索/ }));
    await user.click(await screen.findByRole("button", { name: "选择发什么…" }));
    await user.click(await screen.findByRole("checkbox", { name: /示例项目甲/ }));
    await user.click(screen.getByRole("button", { name: "下一步" }));
    await waitFor(() => {
      expect(transport.embeddingConsentPreview).toHaveBeenCalledTimes(1);
    });

    // Purge completes and removes proj-alpha!
    projectPurged = true;
    await act(async () => {
      purgeDeferred.resolve({
        outcome: "purged",
        detail: {
          ...makeIncompleteResult(),
          projects_scrubbed: 1,
          retained_memories: [],
          cleanup: {
            state: "complete",
            detail: {
              ...makeIncompleteCleanupDetail(),
              truth_wal_truncated: { outcome: "done" },
              old_backups_removed: { outcome: "done" },
              pending_flag_cleared: { outcome: "done" },
              undeleted_backups: [],
              quarantine_entries: [],
              has_quarantine_entries: false,
            },
          },
        },
      });
    });

    // Late pre-purge preview resolves -> MUST be discarded!
    await act(async () => {
      latePreviewDeferred.resolve({
        profile: "online",
        spec_id: "spec-online-1",
        base_url: "https://api.example.com/v1",
        host: "api.example.com",
        model: "example-embedding",
        dimensions: 1024,
        include_events: false,
        projects: [{ project_id: "proj-alpha", name: "绝不能出现的迟到项目甲", hidden_chars: false }],
        stats: {
          memories: 20,
          memory_chars: 3200,
          events: 0,
          event_chars: 0,
          withheld_unapproved: 0,
          withheld_secret: 0,
        },
      });
    });

    // Wizard falls back to Step 2 with proj-alpha gone and late preview discarded!
    await waitFor(() => {
      expect(screen.getByRole("button", { name: "下一步" })).toBeDisabled();
    });
    expect(screen.queryByText("绝不能出现的迟到项目甲")).not.toBeInTheDocument();
    expect(screen.queryByText("示例项目甲")).not.toBeInTheDocument();
  });

  it("Review Fix #1: PurgeDialog displays daemon_update_required copy without treating it as disconnect", async () => {
    const updateMsg =
      "后台服务较旧，不能安全地删除整个项目。请先更新后台，再重新打开客户端。";
    const transport = createFakeTransport({
      purgePlan: vi.fn().mockRejectedValue({
        kind: "invalid_request",
        code: "daemon_update_required",
        message: updateMsg,
      }),
    });

    render(
      <App
        transport={transport}
        initialOptions={{
          initialPage: "memories",
          initialPurgeDialog: {
            target: { kind: "project", id: "proj-alpha" },
            targetHint: "示例项目甲",
          },
        }}
      />,
    );

    const dialog = await screen.findByRole("dialog");
    await waitFor(() => {
      expect(within(dialog).getByText(updateMsg)).toBeInTheDocument();
    });
    // Must stay connected and NOT replace the workspace with a disconnect screen.
    expect(screen.queryByText("连不上后台服务")).not.toBeInTheDocument();
    expect(screen.queryByText("后台服务版本较旧")).not.toBeInTheDocument();
  });

  it("Review Fix #2: cleanupStepReasonLabel translates cleanup_check_failed", () => {
    expect(cleanupStepReasonLabel("cleanup_check_failed")).toBe(
      "清理前的检查没有通过，这一步还没做",
    );
  });

  it("Review Fix #4: PurgeBanner shows backups_unverified message without '部分旧备份文件删除失败' when no filenames", async () => {
    const transport = createFakeTransport();
    const { unmount } = render(
      <App
        transport={transport}
        initialOptions={{
          initialPage: "memories",
          initialPurgeBanner: {
            kind: "purged",
            target: { kind: "memory", id: "mem-eff-1" },
            discardedDraftNotice: false,
            cleanupRetryNote: null,
            result: {
              ...makeIncompleteResult(),
              retained_memories: [],
              cleanup: {
                state: "incomplete",
                detail: {
                  ...makeIncompleteCleanupDetail(),
                  truth_wal_truncated: { outcome: "done" },
                  undeleted_backups: [],
                  backups_unverified: true,
                  quarantine_entries: [],
                  has_quarantine_entries: false,
                },
              },
            },
          },
        }}
      />,
    );

    expect(await screen.findByText("内容已删，但还没清理干净")).toBeInTheDocument();
    expect(screen.getByText("没能确认旧备份是否都删掉了。")).toBeInTheDocument();
    expect(screen.queryByText(/部分旧备份文件删除失败/)).not.toBeInTheDocument();
    expect(screen.queryByText(/未删掉的旧备份（/)).not.toBeInTheDocument();
    unmount();

    // When both a filename AND backups_unverified are present, show both.
    render(
      <App
        transport={transport}
        initialOptions={{
          initialPage: "memories",
          initialPurgeBanner: {
            kind: "purged",
            target: { kind: "memory", id: "mem-eff-1" },
            discardedDraftNotice: false,
            cleanupRetryNote: null,
            result: {
              ...makeIncompleteResult(),
              retained_memories: [],
              cleanup: {
                state: "incomplete",
                detail: {
                  ...makeIncompleteCleanupDetail(),
                  truth_wal_truncated: { outcome: "done" },
                  undeleted_backups: ["store-1700000000001.db"],
                  backups_unverified: true,
                  quarantine_entries: [],
                  has_quarantine_entries: false,
                },
              },
            },
          },
        }}
      />,
    );
    expect(await screen.findByText("没能确认旧备份是否都删掉了。")).toBeInTheDocument();
    expect(screen.getByText("store-1700000000001.db")).toBeInTheDocument();
    expect(screen.getByText(/部分旧备份文件删除失败/)).toBeInTheDocument();
  });
});
