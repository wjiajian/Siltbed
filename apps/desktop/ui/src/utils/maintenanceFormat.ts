import type {
  AppError,
  CleanupStepStatusView,
  DaemonStatusView,
  DeletedMemoryReasonView,
  MaintenanceOverviewView,
  ProjectSummaryView,
  PurgeCleanupDetailsView,
  PurgeTargetInput,
  RetainedMemoryReasonView,
  ScanResultView,
  UndoActionView,
  UndoSessionReportView,
  UndoSkipReasonView,
} from "../bindings";
import { assertNever } from "./error";
import { formatLocalDateTime, providerLabel } from "./format";

export function purgeTargetKindLabel(kind: PurgeTargetInput["kind"]): string {
  switch (kind) {
    case "memory":
      return "记忆";
    case "event":
      return "消息";
    case "session":
      return "对话";
    case "project":
      return "项目";
    default:
      return assertNever(kind);
  }
}

export function purgeDialogTitle(kind: PurgeTargetInput["kind"]): string {
  switch (kind) {
    case "memory":
      return "永久删除这条记忆";
    case "event":
      return "永久删除这条消息";
    case "session":
      return "永久删除这段对话";
    case "project":
      return "永久删除整个项目";
    default:
      return assertNever(kind);
  }
}

/**
 * Target-specific fixed warning sentence (§20.2 item 5).
 */
export function purgeTargetFixedNote(kind: PurgeTargetInput["kind"]): string {
  switch (kind) {
    case "memory":
      return "对话里的原话还在。";
    case "event":
      return "别的会话里的同一条也一起删，重新采集也不会回来。";
    case "session":
      return "子会话会留下；这个会话以后的新内容也不再采集。";
    case "project":
      return "和它合并在一起的项目会一起删，包括它并入的那个；以后在同一目录开的新会话，会当作新项目重新采集。";
    default:
      return assertNever(kind);
  }
}

export function deletedMemoryReasonLabel(reason: DeletedMemoryReasonView): string {
  switch (reason) {
    case "direct_target":
      return "删除目标";
    case "project_scope":
      return "属于要删的项目";
    case "event_evidence_bound":
      return "依据了要删的消息";
    case "event_text_copy":
      return "正文包含要删的消息文字";
    default:
      return assertNever(reason);
  }
}

/**
 * Exact retained-memory explanations (§20.2 item 3).
 */
export function retainedMemoryReasonLabel(reason: RetainedMemoryReasonView): string {
  switch (reason) {
    case "human_confirmed_copy":
      return "你确认过，所以保留；里面可能还有这段原文，要删得另外删。";
    case "evidence_bound_elsewhere":
      return "在别的消息里另有依据。";
    case "global_origin_project_purged":
      return "全局记忆，来自这个项目。";
    default:
      return assertNever(reason);
  }
}

export type CleanupStepKey =
  | "index_caught_up"
  | "truth_wal_truncated"
  | "index_wal_truncated"
  | "vectors_cleaned"
  | "new_backup"
  | "old_backups_removed"
  | "pending_flag_cleared"
  | "quarantine_listed";

interface CleanupStepMeta {
  key: CleanupStepKey;
  label: string;
  whereDataMayRemain: string;
}

const CLEANUP_STEPS: readonly CleanupStepMeta[] = [
  {
    key: "index_caught_up",
    label: "更新搜索索引",
    whereDataMayRemain: "旧内容可能还留在搜索索引里",
  },
  {
    key: "truth_wal_truncated",
    label: "清理主库临时日志",
    whereDataMayRemain: "旧内容可能还留在主库的临时日志（WAL）里",
  },
  {
    key: "index_wal_truncated",
    label: "清理索引临时日志",
    whereDataMayRemain: "旧内容可能还留在搜索索引的临时日志（WAL）里",
  },
  {
    key: "vectors_cleaned",
    label: "清理向量文件",
    whereDataMayRemain: "旧内容可能还留在语义向量文件里",
  },
  {
    key: "new_backup",
    label: "生成新备份",
    whereDataMayRemain: "尚未生成不含已删内容的新备份，因此旧备份尚未删除",
  },
  {
    key: "old_backups_removed",
    label: "删除旧备份",
    whereDataMayRemain: "旧内容可能还留在未删掉的旧备份文件里",
  },
  {
    key: "pending_flag_cleared",
    label: "清除待清理标记",
    whereDataMayRemain: "待清理标记尚未清除，后台还会继续检查",
  },
  {
    key: "quarantine_listed",
    label: "检查隔离目录",
    whereDataMayRemain: "未能读取隔离目录，无法确认隔离目录里是否还有旧内容",
  },
];

export function cleanupStepReasonLabel(reason: string): string {
  switch (reason) {
    case "nothing_pending":
      return "没有待清理项";
    case "not_reported":
      return "后台服务较旧，没有报告这一步的结果";
    case "cleanup_check_failed":
      return "清理前的检查没有通过，这一步还没做";
    case "new_backup_not_created":
      return "新备份未生成，为保护数据跳过删除旧备份";
    case "previous_steps_incomplete":
      return "前面有步骤未完成，跳过这一步";
    case "backup_delete_failed":
      return "部分旧备份文件删除失败";
    case "wal_checkpoint_busy":
      return "数据库临时日志正在被占用，未能截断";
    case "source_corrupt":
    case "store_corrupt":
      return "本地库文件检测到损坏";
    case "vector_store_error":
      return "清理向量文件时出错";
    case "index_mismatch":
    case "invalid_index_path":
    case "index_read_only":
      return "搜索索引不可写或状态不一致";
    case "unsafe_path":
      return "文件路径不安全（拒绝符号链接）";
    case "io_error":
      return "本地磁盘读写失败";
    case "sqlite_busy":
      return "数据库暂时忙碌";
    case "sqlite_error":
      return "数据库执行失败";
    default:
      return `原因代码：${reason}`;
  }
}

export interface IncompleteCleanupStep {
  key: CleanupStepKey;
  label: string;
  outcomeLabel: "失败" | "跳过";
  reasonText: string;
  whereDataMayRemain: string;
}

export function collectIncompleteCleanupSteps(
  details: PurgeCleanupDetailsView,
): IncompleteCleanupStep[] {
  const out: IncompleteCleanupStep[] = [];
  for (const meta of CLEANUP_STEPS) {
    const step: CleanupStepStatusView = details[meta.key];
    if (step.outcome === "done") {
      continue;
    }
    if (
      meta.key === "vectors_cleaned" &&
      step.outcome === "skipped" &&
      step.detail.reason === "not_reported"
    ) {
      continue;
    }
    let reasonText = cleanupStepReasonLabel(step.detail.reason);
    if (
      meta.key === "old_backups_removed" &&
      details.backups_unverified &&
      details.undeleted_backups.length === 0 &&
      step.detail.reason === "backup_delete_failed"
    ) {
      reasonText = "没能确认旧备份是否都删掉了";
    }
    out.push({
      key: meta.key,
      label: meta.label,
      outcomeLabel: step.outcome === "failed" ? "失败" : "跳过",
      reasonText,
      whereDataMayRemain: meta.whereDataMayRemain,
    });
  }
  return out;
}

export function formatPurgeCountsSummary(counts: {
  sessions: number;
  events: number;
  memories: number;
  projects?: number;
}): string {
  const parts: string[] = [];
  if (counts.sessions > 0) {
    parts.push(`${counts.sessions} 段对话`);
  }
  if (counts.events > 0) {
    parts.push(`${counts.events} 条消息`);
  }
  if (counts.memories > 0) {
    parts.push(`${counts.memories} 条记忆`);
  }
  if (counts.projects && counts.projects > 0) {
    parts.push(`清空 ${counts.projects} 个项目`);
  }
  if (parts.length === 0) {
    return "0 项内容";
  }
  return parts.join("、");
}

/**
 * Undo action labels (§20.4).
 */
export function undoActionLabel(action: UndoActionView): string {
  switch (action.outcome) {
    case "revoke_effective":
      return "停止生效";
    case "archive":
      return "归档";
    case "dismiss_head":
      return "驳回这次提交";
    case "write_compensating_version":
      return "写一个恢复到之前内容的新版本，要你重新批准";
    case "restore_superseded":
      return "恢复被它取代的那条";
    default:
      return assertNever(action);
  }
}

/**
 * Undo skip reason labels (§20.4).
 */
export function undoSkipReasonLabel(reason: UndoSkipReasonView): string {
  switch (reason) {
    case "human_confirmed":
      return "你确认过";
    case "later_version":
      return "后来别处又改过";
    case "already_archived":
      return "已归档";
    case "already_superseded":
      return "已被取代";
    case "already_dismissed":
      return "已驳回";
    case "topic_conflict":
      return "主题与另一条冲突";
    default:
      return assertNever(reason);
  }
}

export function formatUndoReportParts(report: UndoSessionReportView): string[] {
  const parts: string[] = [];
  if (report.revoked_count > 0) {
    parts.push(`停止生效 ${report.revoked_count} 条`);
  }
  if (report.archived_count > 0) {
    parts.push(`归档 ${report.archived_count} 条`);
  }
  if (report.dismissed_count > 0) {
    parts.push(`驳回提交 ${report.dismissed_count} 条`);
  }
  if (report.compensated_count > 0) {
    parts.push(`写入恢复版本 ${report.compensated_count} 条`);
  }
  if (report.restored_count > 0) {
    parts.push(`恢复被取代记忆 ${report.restored_count} 条`);
  }
  return parts;
}

/**
 * Shared content-free undo result summary used by both `UndoSessionDialog` and detached toast
 * notices so counts (including `skipped_count` and `needs_approval_count`) never diverge (§20.4).
 */
export function formatUndoSummarySentence(report: UndoSessionReportView): string {
  const parts = formatUndoReportParts(report);
  const segments: string[] = [parts.length > 0 ? `${parts.join("，")}。` : "已处理完成。"];
  if (report.skipped_count > 0) {
    segments.push(`另有 ${report.skipped_count} 条未改动。`);
  }
  if (report.needs_approval_count > 0) {
    segments.push(`有 ${report.needs_approval_count} 条恢复版本需要你重新批准。`);
  }
  return segments.join("");
}

/**
 * Computes the complete merged-project group (connected component via `merged_into`) containing
 * `targetProjectId` and any project IDs listed in the purge plan (§20.3).
 */
export function collectPurgedProjectIds(
  projects: readonly ProjectSummaryView[],
  targetProjectId: string,
  planProjectIds: readonly string[],
): Set<string> {
  const group = new Set<string>([targetProjectId, ...planProjectIds]);
  let changed = true;
  while (changed) {
    changed = false;
    for (const p of projects) {
      if (group.has(p.project_id) && p.merged_into && !group.has(p.merged_into)) {
        group.add(p.merged_into);
        changed = true;
      }
      if (p.merged_into && group.has(p.merged_into) && !group.has(p.project_id)) {
        group.add(p.project_id);
        changed = true;
      }
    }
  }
  return group;
}

export interface FormattedScanSummary {
  headline: string;
  importNote: string | null;
  errorLines: string[];
}

/**
 * Formats an immediate scan result truthfully (§20.5, Fix #9):
 * - `sources_scanned` counts scanned conversation files, NOT providers.
 * - Whether any source is enabled comes from `transport.sources()` (`hasEnabledSources`), NEVER
 *   inferred from `sources_scanned === 0`. When `hasEnabledSources === null` (unreadable), does
 *   not assert whether any source is enabled and only reports the file count.
 * - `batches_ingested` is used ONLY as a boolean for whether new content arrived (never shows 「批」).
 * - Source errors are deduplicated by provider (counting 「N 家出错」) with codes merged per provider.
 */
export function formatScanResultSummary(
  report: ScanResultView,
  hasEnabledSources: boolean | null = null,
): FormattedScanSummary {
  const errorsByProvider = new Map<string, string[]>();
  for (const err of report.source_errors) {
    const existing = errorsByProvider.get(err.provider);
    if (existing) {
      if (!existing.includes(err.error_code)) {
        existing.push(err.error_code);
      }
    } else {
      errorsByProvider.set(err.provider, [err.error_code]);
    }
  }

  const erroredProviderCount = errorsByProvider.size;
  const errorLines = Array.from(errorsByProvider.entries()).map(
    ([provider, codes]) => `${providerLabel(provider)} 出错（错误码：${codes.join("、")}）`,
  );

  let headline: string;
  if (hasEnabledSources === false) {
    headline = "没有启用的来源。";
  } else {
    const pieces: string[] = [];
    if (report.sources_scanned === 0 && hasEnabledSources === true) {
      pieces.push("没有读到会话文件");
    } else {
      pieces.push(`读了 ${report.sources_scanned} 个会话文件`);
    }

    if (report.batches_ingested > 0) {
      pieces.push("有新内容");
    } else if (erroredProviderCount === 0) {
      pieces.push("没有新内容");
    }

    if (report.attributions_updated > 0) {
      pieces.push(`更新归属 ${report.attributions_updated} 条`);
    }
    if (report.verifications_run > 0) {
      pieces.push(`核验 ${report.verifications_run} 条`);
    }
    if (erroredProviderCount > 0) {
      pieces.push(`${erroredProviderCount} 家出错`);
    }
    headline = `${pieces.join("，")}。`;
  }

  const imp = report.memory_imports;
  const impParts: string[] = [];
  if (imp.imported > 0) impParts.push(`新导入 ${imp.imported} 个`);
  if (imp.updated > 0) impParts.push(`更新 ${imp.updated} 个`);
  if (imp.project_unknown > 0) impParts.push(`未识别项目 ${imp.project_unknown} 个`);
  if (imp.too_large > 0) impParts.push(`文件过大 ${imp.too_large} 个`);
  if (imp.invalid_format > 0) impParts.push(`格式无效 ${imp.invalid_format} 个`);
  if (imp.blocked > 0) impParts.push(`已拦截 ${imp.blocked} 个`);
  if (imp.unreadable > 0) impParts.push(`无法读取 ${imp.unreadable} 个`);
  if (imp.rejected > 0) impParts.push(`已拒绝 ${imp.rejected} 个`);

  const importNote =
    impParts.length > 0 ? `导入 Claude 记忆文件：${impParts.join("，")}。` : null;

  return { headline, importNote, errorLines };
}

export function formatMaintenanceDirError(
  code: string | null,
  fallbackMessage: string | null,
): string {
  if (fallbackMessage && fallbackMessage.trim().length > 0) {
    return fallbackMessage;
  }
  if (code) {
    return `读取目录失败（错误码：${code}）。`;
  }
  return "无法读取目录。";
}

/**
 * Left-nav summary for Settings · 备份与维护 (§20.5 strict priority order):
 * 1. 有删除没清理完
 * 2. 没有读到
 * 3. 还没有备份
 * 4. 上次备份的时间
 */
export function summarizeMaintenanceSection(params: {
  daemonStatus: DaemonStatusView | null;
  overview: MaintenanceOverviewView | null;
  overviewLoading: boolean;
  overviewError: AppError | null;
  nowMs?: number;
}): string {
  const { daemonStatus, overview, overviewLoading, overviewError, nowMs } = params;
  if (
    daemonStatus?.purge_cleanup_pending === true ||
    (overview !== null && overview.cleanup_pending_since !== null)
  ) {
    return "有删除没清理完";
  }
  if (overviewError !== null) {
    return "没有读到";
  }
  if (overview === null) {
    return overviewLoading ? "正在读取…" : "没有读到";
  }
  if (overview.backups === null) {
    return "没有读到";
  }
  if (overview.backups.length === 0) {
    return "还没有备份";
  }
  return formatLocalDateTime(overview.backups[0]!.timestamp_ms, nowMs);
}
