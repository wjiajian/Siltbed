import type {
  MaintenanceOverviewView,
  PurgeExecuteOutcomeView,
  PurgePlanOutcomeView,
  PurgePlanView,
  PurgeTargetInput,
  ScanResultView,
  UndoSessionPlanOutcomeView,
} from "../bindings";

const NOW = Date.now();
const HOUR = 3_600_000;
const DAY = 86_400_000;

export function createMockMaintenanceOverview(scenario: string): MaintenanceOverviewView {
  if (scenario === "d4-settings-maintenance-error") {
    return {
      backups: null,
      backups_total: null,
      backups_error: "permission_denied",
      backups_error_message: "没有权限读取备份目录，请检查目录权限。",
      quarantine: ["quarantine-20261224-corrupt-index", "quarantine-20261226-old-wal"],
      quarantine_error: null,
      quarantine_error_message: null,
      cleanup_pending_since: NOW - 2 * HOUR,
    };
  }
  if (scenario === "d4-result-incomplete") {
    return {
      backups: [
        {
          file_name: "siltbed-20261228-040000.db",
          timestamp_ms: NOW - DAY,
          size_bytes: 18_432_000,
        },
        {
          file_name: "siltbed-20261227-040000.db",
          timestamp_ms: NOW - 2 * DAY,
          size_bytes: 17_910_000,
        },
      ],
      backups_total: 2,
      backups_error: null,
      backups_error_message: null,
      quarantine: ["quarantine-20261220-legacy"],
      quarantine_error: null,
      quarantine_error_message: null,
      cleanup_pending_since: NOW - 35 * 60_000,
    };
  }
  return {
    backups: [
      {
        file_name: "siltbed-20261229-040000.db",
        timestamp_ms: NOW - 4 * HOUR,
        size_bytes: 21_504_000,
      },
      {
        file_name: "siltbed-20261228-040000.db",
        timestamp_ms: NOW - DAY - 4 * HOUR,
        size_bytes: 20_971_520,
      },
      {
        file_name: "siltbed-20261227-040000.db",
        timestamp_ms: NOW - 2 * DAY - 4 * HOUR,
        size_bytes: 19_840_000,
      },
      {
        file_name: "siltbed-20261226-040000.db",
        timestamp_ms: NOW - 3 * DAY - 4 * HOUR,
        size_bytes: 19_120_000,
      },
    ],
    backups_total: 4,
    backups_error: null,
    backups_error_message: null,
    quarantine: [],
    quarantine_error: null,
    quarantine_error_message: null,
    cleanup_pending_since: null,
  };
}

export function createMockPurgePlan(
  target: PurgeTargetInput,
  scenario: string,
): PurgePlanOutcomeView {
  if (scenario === "d4-preview-retained-pinned") {
    const plan: PurgePlanView = {
      plan_token: "tok-retained-pinned-1",
      sessions_to_delete: 1,
      events_to_delete: 24,
      memories_to_delete: 7,
      projects_to_scrub: 0,
      sessions_to_scrub_text: 2,
      events_sharing_text: 3,
      deleted_memories: [
        {
          memory_id: "mem-pin-1",
          title: "导出的 CSV 必须带 UTF-8 BOM",
          hidden_chars: false,
          reason: "event_evidence_bound",
          pinned: true,
        },
        {
          memory_id: "mem-pin-2",
          title: "发布脚本一律跳过交互确认",
          hidden_chars: false,
          reason: "event_text_copy",
          pinned: true,
        },
        {
          memory_id: "mem-del-3",
          title: "报表图表按季度自动归档",
          hidden_chars: false,
          reason: "event_evidence_bound",
          pinned: false,
        },
        {
          memory_id: "mem-del-4",
          title: "模板目录固定在 reports/templates",
          hidden_chars: false,
          reason: "event_evidence_bound",
          pinned: false,
        },
        {
          memory_id: "mem-del-5",
          title: "日志时间统一用本地时区",
          hidden_chars: false,
          reason: "event_text_copy",
          pinned: false,
        },
        {
          memory_id: "mem-del-6",
          title: "测试样例不写入真实配置目录",
          hidden_chars: false,
          reason: "event_evidence_bound",
          pinned: false,
        },
        {
          memory_id: "mem-del-7",
          title: null,
          hidden_chars: false,
          reason: "event_text_copy",
          pinned: false,
        },
      ],
      deleted_memories_total: 7,
      pinned_deleted_memories_total: 2,
      superseded_to_archive: [
        {
          memory_id: "mem-sup-1",
          title: "旧版报表导出编码约定（GBK）",
          hidden_chars: false,
        },
      ],
      superseded_to_archive_total: 1,
      retained_memories: [
        {
          memory_id: "mem-ret-1",
          title: "手工核对后的客户对账字段清单",
          hidden_chars: false,
          reason: "human_confirmed_copy",
        },
        {
          memory_id: "mem-ret-2",
          title: "所有批处理任务统一记录耗时",
          hidden_chars: false,
          reason: "evidence_bound_elsewhere",
        },
        {
          memory_id: "mem-ret-3",
          title: "回复一律使用简体中文",
          hidden_chars: false,
          reason: "global_origin_project_purged",
        },
      ],
      retained_memories_total: 3,
      projects: [],
      projects_total: 0,
      sessions: [
        {
          session_id: "silt-ses-1",
          provider: "claude_code",
          native_session_id: "ses-mock-001",
          time_ms: NOW - 3 * HOUR,
          excerpt: "帮我查一下晨间报表导出的 CSV 乱码问题，Excel 打开一直不对",
          hidden_chars: false,
        },
      ],
      sessions_total: 1,
      events: [
        {
          event_id: "evt-mock-utf8",
          provider: "claude_code",
          native_session_id: "ses-mock-001",
          time_ms: NOW - 3 * HOUR,
          excerpt: "导出的 CSV 记得都带 UTF-8 BOM，不然同事用 Excel 打开会乱码。",
          hidden_chars: false,
        },
      ],
      events_total: 24,
      already_empty: false,
      hidden_chars: false,
    };
    return { outcome: "planned", detail: plan };
  }

  if (target.kind === "memory") {
    return {
      outcome: "planned",
      detail: {
        plan_token: `tok-mem-${target.id}`,
        sessions_to_delete: 0,
        events_to_delete: 0,
        memories_to_delete: 1,
        projects_to_scrub: 0,
        sessions_to_scrub_text: 0,
        events_sharing_text: 0,
        deleted_memories: [
          {
            memory_id: target.id,
            title: "导出的 CSV 必须带 UTF-8 BOM",
            hidden_chars: false,
            reason: "direct_target",
            pinned: false,
          },
        ],
        deleted_memories_total: 1,
        pinned_deleted_memories_total: 0,
        superseded_to_archive: [
          {
            memory_id: "mem-old-gbk",
            title: "旧版导出编码说明",
            hidden_chars: false,
          },
        ],
        superseded_to_archive_total: 1,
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
      },
    };
  }

  if (target.kind === "event") {
    return {
      outcome: "planned",
      detail: {
        plan_token: `tok-evt-${target.id}`,
        sessions_to_delete: 0,
        events_to_delete: 1,
        memories_to_delete: 1,
        projects_to_scrub: 0,
        sessions_to_scrub_text: 1,
        events_sharing_text: 2,
        deleted_memories: [
          {
            memory_id: "mem-evt-bound-1",
            title: "临时测试令牌放在本机环境变量",
            hidden_chars: false,
            reason: "event_evidence_bound",
            pinned: false,
          },
        ],
        deleted_memories_total: 1,
        pinned_deleted_memories_total: 0,
        superseded_to_archive: [],
        superseded_to_archive_total: 0,
        retained_memories: [
          {
            memory_id: "mem-confirmed-copy-1",
            title: "开发环境变量命名规范",
            hidden_chars: false,
            reason: "human_confirmed_copy",
          },
        ],
        retained_memories_total: 1,
        projects: [],
        projects_total: 0,
        sessions: [],
        sessions_total: 0,
        events: [
          {
            event_id: target.id,
            provider: "claude_code",
            native_session_id: "ses-mock-001",
            time_ms: NOW - 2 * HOUR,
            excerpt: "这段消息里不小心贴了一段临时测试配置，请帮我从本机记录里彻底删掉。",
            hidden_chars: false,
          },
        ],
        events_total: 1,
        already_empty: false,
        hidden_chars: false,
      },
    };
  }

  if (target.kind === "session") {
    return {
      outcome: "planned",
      detail: {
        plan_token: `tok-ses-${target.id}`,
        sessions_to_delete: 1,
        events_to_delete: 34,
        memories_to_delete: 2,
        projects_to_scrub: 0,
        sessions_to_scrub_text: 0,
        events_sharing_text: null,
        deleted_memories: [
          {
            memory_id: "mem-ses-del-1",
            title: "导出报表前自动校验编码",
            hidden_chars: false,
            reason: "event_evidence_bound",
            pinned: true,
          },
          {
            memory_id: "mem-ses-del-2",
            title: "周报生成改为增量更新",
            hidden_chars: false,
            reason: "event_text_copy",
            pinned: false,
          },
        ],
        deleted_memories_total: 2,
        pinned_deleted_memories_total: 1,
        superseded_to_archive: [],
        superseded_to_archive_total: 0,
        retained_memories: [
          {
            memory_id: "mem-ses-ret-1",
            title: "图片导出目录固定为 dist/charts",
            hidden_chars: false,
            reason: "evidence_bound_elsewhere",
          },
        ],
        retained_memories_total: 1,
        projects: [],
        projects_total: 0,
        sessions: [
          {
            session_id: target.id,
            provider: "claude_code",
            native_session_id: "ses-mock-001",
            time_ms: NOW - 3 * HOUR,
            excerpt: "晨间报表导出 UTF-8 BOM 与图表自动化调整",
            hidden_chars: false,
          },
        ],
        sessions_total: 1,
        events: [
          {
            event_id: "evt-mock-utf8",
            provider: "claude_code",
            native_session_id: "ses-mock-001",
            time_ms: NOW - 3 * HOUR,
            excerpt: "导出的 CSV 记得都带 UTF-8 BOM，不然同事用 Excel 打开会乱码。",
            hidden_chars: false,
          },
          {
            event_id: "evt-mock-2",
            provider: "claude_code",
            native_session_id: "ses-mock-001",
            time_ms: NOW - 3 * HOUR + 60_000,
            excerpt: "好的，我把报表导出脚本的编码改成 utf-8-sig，并补充了单测。",
            hidden_chars: false,
          },
        ],
        events_total: 34,
        already_empty: false,
        hidden_chars: false,
      },
    };
  }

  // project target
  return {
    outcome: "planned",
    detail: {
      plan_token: `tok-proj-${target.id}`,
      sessions_to_delete: 18,
      events_to_delete: 426,
      memories_to_delete: 215,
      projects_to_scrub: 3,
      sessions_to_scrub_text: 1,
      events_sharing_text: null,
      deleted_memories: [
        {
          memory_id: "mem-proj-pin-1",
          title: "晨间报表汇总接口一律只读主库",
          hidden_chars: false,
          reason: "project_scope",
          pinned: true,
        },
        {
          memory_id: "mem-proj-2",
          title: "导出的 CSV 必须带 UTF-8 BOM",
          hidden_chars: false,
          reason: "project_scope",
          pinned: false,
        },
        {
          memory_id: "mem-proj-3",
          title: "周末跳过自动邮件投递",
          hidden_chars: false,
          reason: "project_scope",
          pinned: false,
        },
        {
          memory_id: "mem-proj-4",
          title: "汇总图表字体固定使用系统无衬线",
          hidden_chars: false,
          reason: "project_scope",
          pinned: false,
        },
        {
          memory_id: "mem-proj-5",
          title: "超时阈值设为 30 秒",
          hidden_chars: false,
          reason: "project_scope",
          pinned: false,
        },
        {
          memory_id: "mem-proj-6",
          title: "临时缓存目录在每次运行后清理",
          hidden_chars: false,
          reason: "project_scope",
          pinned: false,
        },
      ],
      deleted_memories_total: 215,
      pinned_deleted_memories_total: 1,
      superseded_to_archive: [],
      superseded_to_archive_total: 0,
      retained_memories: [
        {
          memory_id: "mem-global-origin-1",
          title: "技术文档里优先使用表格汇总对比",
          hidden_chars: false,
          reason: "global_origin_project_purged",
        },
      ],
      retained_memories_total: 1,
      projects: [
        {
          project_id: "proj-morning-report",
          name: "晨间报表（主项目）",
          hidden_chars: false,
        },
        {
          project_id: "proj-morning-legacy",
          name: "旧版报表脚本（已并入）",
          hidden_chars: false,
        },
        {
          project_id: "proj-morning-charts",
          name: "报表图表原型（已并入）",
          hidden_chars: false,
        },
      ],
      projects_total: 3,
      sessions: [
        {
          session_id: "silt-ses-1",
          provider: "claude_code",
          native_session_id: "ses-mock-001",
          time_ms: NOW - 3 * HOUR,
          excerpt: "晨间报表导出 UTF-8 BOM 与图表自动化调整",
          hidden_chars: false,
        },
        {
          session_id: "silt-ses-2",
          provider: "codex",
          native_session_id: "ses-codex-002",
          time_ms: NOW - DAY,
          excerpt: "排查周一早间定时任务跳过发送的原因",
          hidden_chars: false,
        },
      ],
      sessions_total: 18,
      events: [],
      events_total: 426,
      already_empty: false,
      hidden_chars: false,
    },
  };
}

export function createMockPurgeResult(scenario: string): PurgeExecuteOutcomeView {
  if (scenario === "d4-result-incomplete") {
    return {
      outcome: "purged",
      detail: {
        sessions_deleted: 1,
        events_deleted: 34,
        memories_deleted: 2,
        projects_scrubbed: 0,
        sessions_text_purged: 0,
        verbatim_memories_revoked: 0,
        wal_truncated: false,
        deleted_memory_ids: ["mem-ses-del-1", "mem-ses-del-2"],
        superseded_archived_ids: [],
        retained_memories: [],
        cleanup: {
          state: "incomplete",
          detail: {
            index_caught_up: { outcome: "done" },
            truth_wal_truncated: {
              outcome: "failed",
              detail: { reason: "wal_checkpoint_busy" },
            },
            index_wal_truncated: { outcome: "done" },
            vectors_cleaned: { outcome: "done" },
            new_backup: { outcome: "done" },
            old_backups_removed: {
              outcome: "failed",
              detail: { reason: "backup_delete_failed" },
            },
            pending_flag_cleared: {
              outcome: "skipped",
              detail: { reason: "previous_steps_incomplete" },
            },
            quarantine_listed: { outcome: "done" },
            undeleted_backups: ["siltbed-20261228-040000.db"],
            backups_unverified: false,
            quarantine_entries: ["quarantine-20261220-legacy"],
            vectors_not_reported: false,
            has_quarantine_entries: true,
          },
        },
      },
    };
  }
  if (scenario === "d4-result-deferred") {
    return {
      outcome: "purged",
      detail: {
        sessions_deleted: 0,
        events_deleted: 1,
        memories_deleted: 1,
        projects_scrubbed: 0,
        sessions_text_purged: 0,
        verbatim_memories_revoked: 0,
        wal_truncated: true,
        deleted_memory_ids: ["mem-evt-bound-1"],
        superseded_archived_ids: [],
        retained_memories: [],
        cleanup: { state: "deferred" },
      },
    };
  }
  if (scenario === "d4-result-complete-reminder") {
    return {
      outcome: "purged",
      detail: {
        sessions_deleted: 1,
        events_deleted: 34,
        memories_deleted: 2,
        projects_scrubbed: 0,
        sessions_text_purged: 0,
        verbatim_memories_revoked: 0,
        wal_truncated: true,
        deleted_memory_ids: ["mem-ses-del-1", "mem-ses-del-2"],
        superseded_archived_ids: [],
        retained_memories: [
          {
            memory_id: "mem-eff-utf8",
            reason: "human_confirmed_copy",
          },
          {
            memory_id: "mem-eff-charts",
            reason: "evidence_bound_elsewhere",
          },
        ],
        cleanup: {
          state: "complete",
          detail: {
            index_caught_up: { outcome: "done" },
            truth_wal_truncated: { outcome: "done" },
            index_wal_truncated: { outcome: "done" },
            vectors_cleaned: { outcome: "skipped", detail: { reason: "not_reported" } },
            new_backup: { outcome: "done" },
            old_backups_removed: { outcome: "done" },
            pending_flag_cleared: { outcome: "done" },
            quarantine_listed: { outcome: "done" },
            undeleted_backups: [],
            backups_unverified: false,
            quarantine_entries: ["quarantine-20261224-old-store"],
            vectors_not_reported: true,
            has_quarantine_entries: true,
          },
        },
      },
    };
  }
  return {
    outcome: "purged",
    detail: {
      sessions_deleted: 1,
      events_deleted: 34,
      memories_deleted: 2,
      projects_scrubbed: 0,
      sessions_text_purged: 0,
      verbatim_memories_revoked: 0,
      wal_truncated: true,
      deleted_memory_ids: ["mem-ses-del-1", "mem-ses-del-2"],
      superseded_archived_ids: [],
      retained_memories: [],
      cleanup: {
        state: "complete",
        detail: {
          index_caught_up: { outcome: "done" },
          truth_wal_truncated: { outcome: "done" },
          index_wal_truncated: { outcome: "done" },
          vectors_cleaned: { outcome: "done" },
          new_backup: { outcome: "done" },
          old_backups_removed: { outcome: "done" },
          pending_flag_cleared: { outcome: "done" },
          quarantine_listed: { outcome: "done" },
          undeleted_backups: [],
          backups_unverified: false,
          quarantine_entries: [],
          vectors_not_reported: false,
          has_quarantine_entries: false,
        },
      },
    },
  };
}

export function createMockUndoSessionPlan(
  provider: string,
  nativeSessionId: string,
): UndoSessionPlanOutcomeView {
  return {
    outcome: "planned",
    detail: {
      plan_token: `undo-tok-${nativeSessionId}`,
      provider,
      native_session_id: nativeSessionId,
      needs_approval_count: 1,
      memories: [
        {
          memory_id: "mem-undo-1",
          title: "导出的 CSV 必须带 UTF-8 BOM",
          hidden_chars: false,
          actions: [
            { outcome: "revoke_effective", detail: { version_id: "ver-u1" } },
            { outcome: "archive", detail: { head_version_id: "ver-u1" } },
          ],
          needs_approval: false,
        },
        {
          memory_id: "mem-undo-2",
          title: "报表图表默认按周汇总",
          hidden_chars: false,
          actions: [{ outcome: "dismiss_head", detail: { version_id: "ver-u2" } }],
          needs_approval: false,
          background: true,
        },
        {
          memory_id: "mem-undo-3",
          title: "接口超时配置从 15 秒改为 30 秒",
          hidden_chars: false,
          actions: [
            {
              outcome: "write_compensating_version",
              detail: { base_version_id: "ver-u3-old", source_version_id: "ver-u3-new" },
            },
          ],
          needs_approval: true,
        },
        {
          memory_id: "mem-undo-4",
          title: "旧版手工汇总步骤",
          hidden_chars: false,
          actions: [
            {
              outcome: "restore_superseded",
              detail: { superseded_by: "mem-undo-1", head_version_id: "ver-u4" },
            },
          ],
          needs_approval: false,
        },
      ],
      skipped: [
        {
          memory_id: "mem-skip-1",
          title: "你已手工确认过的发布检查单",
          hidden_chars: false,
          reason: "human_confirmed",
        },
        {
          memory_id: "mem-skip-2",
          title: "后来在别处改过的命名规范",
          hidden_chars: false,
          reason: "later_version",
        },
        {
          memory_id: "mem-skip-3",
          title: "与现有主题冲突的定时任务策略",
          hidden_chars: false,
          reason: "topic_conflict",
        },
      ],
    },
  };
}

export function createMockScanResult(scenario: string): ScanResultView {
  if (scenario === "d4-settings-maintenance-error") {
    return {
      sources_scanned: 214,
      batches_ingested: 0,
      attributions_updated: 0,
      verifications_run: 0,
      source_errors: [
        {
          provider: "codex",
          error_code: "permission_denied",
          backoff_until_ms: NOW + 300_000,
        },
        {
          provider: "codex",
          error_code: "io_error",
          backoff_until_ms: NOW + 300_000,
        },
      ],
      memory_imports: {
        files: 2,
        imported: 0,
        updated: 0,
        project_unknown: 1,
        too_large: 0,
        invalid_format: 1,
        blocked: 0,
        unreadable: 0,
        rejected: 0,
      },
    };
  }
  return {
    sources_scanned: 386,
    batches_ingested: 2,
    attributions_updated: 4,
    verifications_run: 3,
    source_errors: [],
    memory_imports: {
      files: 1,
      imported: 1,
      updated: 0,
      project_unknown: 0,
      too_large: 0,
      invalid_format: 0,
      blocked: 0,
      unreadable: 0,
      rejected: 0,
    },
  };
}
