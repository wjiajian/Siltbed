import { describe, expect, it } from "vitest";
import type {
  AppErrorKind,
  ApproveOutcomeView,
  ArchiveOutcomeView,
  BatchApproveItemStatus,
  BatchDismissOutcomeView,
  DismissArchiveOutcomeView,
  DismissOutcomeView,
  EditAndApproveOutcomeView,
  PinOutcomeView,
  RememberVersionStateView,
  RestoreOutcomeView,
  RevokeOutcomeView,
  SupersedeTargetView,
  UnpinOutcomeView,
} from "../bindings";
import { computeLineDiff, reconstructFromDiff } from "../utils/diff";
import { presentAppError } from "../utils/error";
import {
  formatLocalDate,
  formatLocalDateTime,
  groupMemoriesLikeProjectPage,
} from "../utils/format";
import { splitQuoteHighlight } from "../utils/highlight";
import {
  describeBatchItemStatus,
  handleApproveOutcome,
  handleArchiveOutcome,
  handleBatchDismissOutcome,
  handleDismissArchiveOutcome,
  handleDismissOutcome,
  handleEditAndApproveOutcome,
  handlePinOutcome,
  handleRestoreOutcome,
  handleRevokeOutcome,
  handleUnpinOutcome,
} from "../utils/outcomes";
import { makeMemoryListItem } from "./testHelpers";

describe("computeLineDiff (§12.6)", () => {
  it("highlights line-level and word-level additions and removals in Chinese text", () => {
    const oldText = "任务失败后重试，最多五次，之后停下。";
    const newText = "任务失败后重试，最多三次，之后停下。";
    const res = computeLineDiff(oldText, newText);
    expect(res.hasChanges).toBe(true);
    expect(res.removedCount).toBe(1);
    expect(res.addedCount).toBe(1);
    const lines = res.blocks.flatMap((b) => b.lines);
    const removed = lines.find((l) => l.kind === "removed")!;
    const added = lines.find((l) => l.kind === "added")!;
    expect(removed.segments?.some((s) => s.kind === "removed" && s.text.includes("五"))).toBe(true);
    expect(added.segments?.some((s) => s.kind === "added" && s.text.includes("三"))).toBe(true);
    expect(reconstructFromDiff(res)).toEqual({ oldText, newText });
  });

  it("handles bodies well over 4000 characters with line diff and folding instead of disabling diff", () => {
    const baseLines = Array.from({ length: 120 }, (_, i) => `第 ${i + 1} 行：${"规则说明内容".repeat(6)}`);
    const oldText = baseLines.join("\n");
    const nextLines = [...baseLines];
    nextLines[60] = `第 61 行：${"修改后的规则内容".repeat(4)}`;
    const newText = nextLines.join("\n");

    expect(oldText.length).toBeGreaterThan(4000);
    const res = computeLineDiff(oldText, newText);
    expect(res.hasChanges).toBe(true);
    expect(res.removedCount).toBe(1);
    expect(res.addedCount).toBe(1);
    expect(res.blocks.some((b) => b.kind === "fold")).toBe(true);
    expect(reconstructFromDiff(res)).toEqual({ oldText, newText });
  });
});

describe("splitQuoteHighlight (§12.4)", () => {
  it("matches substring in displayed message without relying on span offsets", () => {
    const segs = splitQuoteHighlight("前面的话，重试最多三次就停，后面的话。", "重试最多三次就停");
    expect(segs).toEqual([
      { text: "前面的话，", highlighted: false },
      { text: "重试最多三次就停", highlighted: true },
      { text: "，后面的话。", highlighted: false },
    ]);
  });

  it("returns unhighlighted message when quote is missing or empty", () => {
    expect(splitQuoteHighlight("原消息正文", "不存在的原话")).toEqual([
      { text: "原消息正文", highlighted: false },
    ]);
    expect(splitQuoteHighlight("原消息正文", null)).toEqual([
      { text: "原消息正文", highlighted: false },
    ]);
  });
});

describe("groupMemoriesLikeProjectPage (MODULES_AND_ACCESS §9.1)", () => {
  it("orders project before global, fixes category order, puts handoff last, and sorts pinned/topic/time", () => {
    const items = [
      makeMemoryListItem({ memory_id: "g1", scope: "global", project_id: null, category: "fact", title: "全局事实" }),
      makeMemoryListItem({ memory_id: "h1", lifecycle: "handoff", category: "decision", title: "交接" }),
      makeMemoryListItem({ memory_id: "f1", category: "fact", title: "事实" }),
      makeMemoryListItem({ memory_id: "d-old", category: "decision", pinned: false, topic_key: "b-topic", recorded_at: 100 }),
      makeMemoryListItem({ memory_id: "d-new", category: "decision", pinned: false, topic_key: "a-topic", recorded_at: 50 }),
      makeMemoryListItem({ memory_id: "d-notopic", category: "decision", pinned: false, topic_key: null, recorded_at: 999 }),
      makeMemoryListItem({ memory_id: "d-pin", category: "decision", pinned: true, topic_key: null, recorded_at: 10 }),
      makeMemoryListItem({ memory_id: "w1", category: "workflow", title: "流程" }),
    ];

    const sections = groupMemoriesLikeProjectPage(items, "all");
    expect(sections.map((s) => s.key)).toEqual(["project", "global"]);
    expect(sections[0]!.heading).toBe("项目记忆");
    expect(sections[1]!.heading).toBe("全局记忆");

    const projGroups = sections[0]!.groups;
    expect(projGroups.map((g) => g.label)).toEqual(["决定", "流程", "事实", "交接记录"]);
    expect(projGroups[0]!.items.map((x) => x.memory_id)).toEqual([
      "d-pin",
      "d-new",
      "d-old",
      "d-notopic",
    ]);
  });
});

describe("formatLocalDate & formatLocalDateTime (§12.4)", () => {
  it("formats today, yesterday, and earlier dates in local timezone", () => {
    const now = new Date(2026, 11, 26, 15, 30, 0).getTime();
    const today = new Date(2026, 11, 26, 9, 5, 0).getTime();
    const yesterday = new Date(2026, 11, 25, 16, 22, 0).getTime();
    const earlier = new Date(2026, 10, 8, 8, 0, 0).getTime();

    expect(formatLocalDate(today, now)).toBe("今天");
    expect(formatLocalDateTime(today, now)).toBe("今天 09:05");
    expect(formatLocalDateTime(yesterday, now)).toBe("昨天 16:22");
    expect(formatLocalDate(earlier, now)).toBe("11 月 8 日");
  });
});

describe("exhaustive outcome and error handlers (§12.4)", () => {
  const target: SupersedeTargetView = {
    memory_id: "mem-old",
    head_version_id: "ver-old",
    effective_version_id: "ver-old",
    effective_basis: "human_approved",
    is_pinned: false,
    superseded_by: null,
  };

  const remState: RememberVersionStateView = {
    memory_id: "mem-1",
    version_id: "ver-2",
    is_head: true,
    head_state: "active",
    is_effective: true,
    effective_version_id: "ver-2",
    effective_basis: "human_approved",
  };

  it("handles every ApproveOutcomeView variant honestly", () => {
    const cases: ApproveOutcomeView[] = [
      { outcome: "approved", detail: { memory_id: "m", version_id: "v", superseded_memory_id: null, supersede_declined: false } },
      { outcome: "supersede_confirmation_required", detail: target },
      { outcome: "supersede_target_changed", detail: target },
      { outcome: "supersede_conflict", detail: target },
      { outcome: "not_found" },
      { outcome: "not_head", detail: { head_version_id: "v2" } },
      { outcome: "content_hash_mismatch" },
      { outcome: "rejected_pinned" },
      { outcome: "rejected_archived" },
      { outcome: "rejected_superseded" },
      { outcome: "rejected_purged" },
      { outcome: "validation_failed", detail: { message: "标题不能为空" } },
    ];
    for (const c of cases) {
      const fb = handleApproveOutcome(c, "测试");
      expect(fb.message.length).toBeGreaterThan(0);
      expect(fb.succeeded).toBe(c.outcome === "approved");
    }
  });

  it("handles every EditAndApproveOutcomeView variant without treating Duplicate as success", () => {
    const cases: EditAndApproveOutcomeView[] = [
      { outcome: "approved_existing", detail: { memory_id: "m", version_id: "v", superseded_memory_id: null, supersede_declined: false } },
      { outcome: "edited", detail: { state: remState, supersede_applied: false } },
      { outcome: "duplicate", detail: remState },
      { outcome: "idempotent_replay", detail: remState },
      { outcome: "idempotency_mismatch" },
      { outcome: "topic_conflict", detail: { memory_id: "m2", head_version_id: "v2" } },
      { outcome: "version_required", detail: { memory_id: "m", head_version_id: "v2" } },
      { outcome: "version_conflict", detail: { memory_id: "m", head_version_id: "v2" } },
      { outcome: "content_hash_mismatch" },
      { outcome: "supersede_confirmation_required", detail: target },
      { outcome: "supersede_target_changed", detail: target },
      { outcome: "supersede_conflict", detail: target },
      { outcome: "rejected_pinned" },
      { outcome: "rejected_archived" },
      { outcome: "rejected_superseded" },
      { outcome: "rejected_purged" },
      { outcome: "not_found" },
      { outcome: "validation_failed", detail: { message: "正文超长" } },
      { outcome: "submitted" },
    ];
    for (const c of cases) {
      const fb = handleEditAndApproveOutcome(c, "测试");
      expect(fb.message.length).toBeGreaterThan(0);
      const shouldSucceed = c.outcome === "approved_existing" || c.outcome === "edited";
      expect(fb.succeeded).toBe(shouldSucceed);
    }
    expect(handleEditAndApproveOutcome({ outcome: "duplicate", detail: remState }, "测试").keepDraft).toBe(true);
    expect(handleEditAndApproveOutcome({ outcome: "version_conflict", detail: { memory_id: "m", head_version_id: "v2" } }, "测试").versionConflict).toBe(true);
  });

  it("handles dismiss, archive, revoke, restore, pin, unpin, batch status, and all AppErrorKinds", () => {
    const dismissCases: DismissOutcomeView[] = [
      { outcome: "dismissed", detail: { memory_id: "m", version_id: "v", superseded_memories: [] } },
      { outcome: "not_found" },
      { outcome: "not_head", detail: { head_version_id: "v2" } },
      { outcome: "not_proposed", detail: { head_state: "active" } },
      { outcome: "validation_failed", detail: { message: "err" } },
    ];
    expect(dismissCases.filter((c) => handleDismissOutcome(c, "t").succeeded)).toHaveLength(1);

    const batchDismissCases: BatchDismissOutcomeView[] = [
      { outcome: "completed", detail: { dismissed_count: 2, memory_ids: ["a", "b"], superseded_memories: [] } },
      { outcome: "validation_failed", detail: { message: "err" } },
    ];
    expect(batchDismissCases.filter((c) => handleBatchDismissOutcome(c).succeeded)).toHaveLength(1);

    const archiveCases: ArchiveOutcomeView[] = [
      { outcome: "archived", detail: { memory_id: "m", superseded_memories: [] } },
      { outcome: "proposed_archive", detail: { memory_id: "m", version_id: "v" } },
      { outcome: "already_proposed" },
      { outcome: "rejected_pinned" },
      { outcome: "version_required", detail: { head_version_id: "v" } },
      { outcome: "version_conflict", detail: { head_version_id: "v" } },
      { outcome: "already_archived" },
      { outcome: "not_found" },
      { outcome: "validation_failed", detail: { message: "err" } },
    ];
    expect(archiveCases.filter((c) => handleArchiveOutcome(c, "t").succeeded)).toHaveLength(1);

    const dismissArchiveCases: DismissArchiveOutcomeView[] = [
      { outcome: "dismissed", detail: { memory_id: "m" } },
      { outcome: "no_pending_archive_proposal" },
      { outcome: "not_found" },
      { outcome: "validation_failed", detail: { message: "err" } },
    ];
    expect(dismissArchiveCases.filter((c) => handleDismissArchiveOutcome(c, "t").succeeded)).toHaveLength(1);

    const revokeCases: RevokeOutcomeView[] = [
      { outcome: "revoked", detail: { memory_id: "m", revoked_version_id: "v", new_head_state: "dismissed", superseded_memories: [] } },
      { outcome: "not_found" },
      { outcome: "no_effective_version" },
      { outcome: "validation_failed", detail: { message: "err" } },
    ];
    expect(revokeCases.filter((c) => handleRevokeOutcome(c, "t").succeeded)).toHaveLength(1);

    const restoreCases: RestoreOutcomeView[] = [
      { outcome: "restored", detail: { memory_id: "m" } },
      { outcome: "topic_conflict", detail: { conflicting_memory_id: "m2", conflicting_head_version_id: "v2" } },
      { outcome: "not_archived_or_superseded" },
      { outcome: "not_found" },
      { outcome: "validation_failed", detail: { message: "err" } },
    ];
    expect(restoreCases.filter((c) => handleRestoreOutcome(c, "t").succeeded)).toHaveLength(1);

    const pinCases: PinOutcomeView[] = [
      { outcome: "pinned", detail: { memory_id: "m" } },
      { outcome: "no_effective_version" },
      { outcome: "already_pinned" },
      { outcome: "rejected_archived" },
      { outcome: "rejected_superseded" },
      { outcome: "not_found" },
      { outcome: "validation_failed", detail: { message: "err" } },
    ];
    expect(pinCases.filter((c) => handlePinOutcome(c, "t").succeeded)).toHaveLength(1);

    const unpinCases: UnpinOutcomeView[] = [
      { outcome: "unpinned", detail: { memory_id: "m" } },
      { outcome: "not_pinned" },
      { outcome: "not_found" },
      { outcome: "validation_failed", detail: { message: "err" } },
    ];
    expect(unpinCases.filter((c) => handleUnpinOutcome(c, "t").succeeded)).toHaveLength(1);

    const batchStatuses: BatchApproveItemStatus[] = [
      { status: "approved", version_id: "v1" },
      { status: "skipped", reason: "content_changed", message: "变了" },
      { status: "failed", code: "rejected_pinned", message: "已锁定" },
      { status: "outcome_unknown", error: { kind: "outcome_unknown", message: "未知" } },
      { status: "not_submitted", message: "未提交" },
    ];
    for (const st of batchStatuses) {
      expect(describeBatchItemStatus(st).label.length).toBeGreaterThan(0);
    }

    const kinds: AppErrorKind[] = [
      "not_installed",
      "daemon_unavailable",
      "client_outdated",
      "daemon_outdated",
      "route_not_found",
      "presence_required",
      "presence_cancelled",
      "presence_unavailable",
      "invalid_request",
      "daemon_error",
      "outcome_unknown",
    ];
    for (const kind of kinds) {
      const p = presentAppError({ kind, message: "msg" });
      expect(p.title.length).toBeGreaterThan(0);
      expect(p.body.length).toBeGreaterThan(0);
    }
    const changed = presentAppError({ kind: "daemon_error", code: "memory_changed", message: "x" });
    expect(changed.requiresRefresh).toBe(true);
  });
});
