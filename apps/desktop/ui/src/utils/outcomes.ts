import type {
  ApproveOutcomeView,
  ArchiveOutcomeView,
  BatchApproveItemStatus,
  BatchApproveSkipReason,
  BatchDismissItemStatus,
  BatchDismissOutcomeView,
  BatchDismissSkipReason,
  DismissArchiveOutcomeView,
  DismissOutcomeView,
  EditAndApproveOutcomeView,
  PinOutcomeView,
  RestoreOutcomeView,
  RevokeOutcomeView,
  SupersedeTargetView,
  UnpinOutcomeView,
} from "../bindings";
import { assertNever } from "./error";

export interface OutcomeFeedback {
  succeeded: boolean;
  needsRefresh: boolean;
  message: string;
  severity: "success" | "warning" | "error";
  keepDraft?: boolean;
  versionConflict?: boolean;
  supersedeTarget?: SupersedeTargetView;
  topicConflictMemoryId?: string;
}

export interface ApproveToastOptions {
  /** Whether the approved version is within its valid_from/valid_to/expires_at window right now. */
  activeNow?: boolean;
}

export function handleApproveOutcome(
  outcome: ApproveOutcomeView,
  title: string,
  opts?: ApproveToastOptions,
): OutcomeFeedback {
  const activeNow = opts?.activeNow !== false;
  switch (outcome.outcome) {
    case "approved":
      if (outcome.detail.superseded_memory_id) {
        return {
          succeeded: true,
          needsRefresh: true,
          severity: "success",
          message: activeNow
            ? `已批准「${title}」，并取代了旧记忆。`
            : `已批准「${title}」，并取代了旧记忆（当前不在有效期内）。`,
        };
      }
      if (outcome.detail.supersede_declined) {
        return {
          succeeded: true,
          needsRefresh: true,
          severity: "success",
          message: activeNow
            ? `已批准「${title}」，保留了原有记忆。`
            : `已批准「${title}」，保留了原有记忆（当前不在有效期内）。`,
        };
      }
      return {
        succeeded: true,
        needsRefresh: true,
        severity: "success",
        message: activeNow
          ? `已批准「${title}」，从下次对话起生效。`
          : `已批准「${title}」（当前不在有效期内）。`,
      };
    case "supersede_confirmation_required":
      return {
        succeeded: false,
        needsRefresh: false,
        severity: "warning",
        supersedeTarget: outcome.detail,
        message: "这条记忆会取代另一条记忆，请明确选择「批准并取代」或「只批准」。",
      };
    case "supersede_target_changed":
      return {
        succeeded: false,
        needsRefresh: true,
        severity: "warning",
        supersedeTarget: outcome.detail,
        message: "将被取代的目标记忆刚刚发生变化，请重新核对后再决定。",
      };
    case "supersede_conflict":
      return {
        succeeded: false,
        needsRefresh: true,
        severity: "warning",
        supersedeTarget: outcome.detail,
        message: "目标记忆已被其他记忆取代，请核对后决定是否只批准当前记忆。",
      };
    case "not_found":
      return {
        succeeded: false,
        needsRefresh: true,
        severity: "warning",
        message: "这条记忆已不存在，已为你刷新列表。",
      };
    case "not_head":
      return {
        succeeded: false,
        needsRefresh: true,
        severity: "warning",
        message: "这条记忆已有更新的版本，本次未批准，请重新查看后再决定。",
      };
    case "content_hash_mismatch":
      return {
        succeeded: false,
        needsRefresh: true,
        severity: "warning",
        message: "这条记忆的内容已发生变化，本次未批准，请重新查看。",
      };
    case "rejected_pinned":
      return {
        succeeded: false,
        needsRefresh: true,
        severity: "warning",
        message: "这条记忆已锁定，需先解除锁定才能批准更改。",
      };
    case "rejected_archived":
      return {
        succeeded: false,
        needsRefresh: true,
        severity: "warning",
        message: "这条记忆已归档，无法批准。",
      };
    case "rejected_superseded":
      return {
        succeeded: false,
        needsRefresh: true,
        severity: "warning",
        message: "这条记忆已被另一条记忆取代，无法批准。",
      };
    case "rejected_purged":
      return {
        succeeded: false,
        needsRefresh: true,
        severity: "error",
        message: "这条记忆已永久删除，无法批准。",
      };
    case "validation_failed":
      return {
        succeeded: false,
        needsRefresh: false,
        severity: "error",
        message: outcome.detail.message,
      };
    default:
      return assertNever(outcome);
  }
}

export function handleEditAndApproveOutcome(
  outcome: EditAndApproveOutcomeView,
  title: string,
  opts?: ApproveToastOptions,
): OutcomeFeedback {
  const activeNow = opts?.activeNow !== false;
  switch (outcome.outcome) {
    case "approved_existing":
      return {
        succeeded: true,
        needsRefresh: true,
        severity: "success",
        message: activeNow
          ? `内容未改动，已直接批准「${title}」。`
          : `内容未改动，已直接批准「${title}」（当前不在有效期内）。`,
      };
    case "edited":
      return {
        succeeded: true,
        needsRefresh: true,
        severity: "success",
        message: outcome.detail.supersede_applied
          ? activeNow
            ? `已保存修改并批准「${title}」，同时取代了旧记忆。`
            : `已保存修改并批准「${title}」，同时取代了旧记忆（当前不在有效期内）。`
          : activeNow
            ? `已保存修改并批准「${title}」，新版本立即生效。`
            : `已保存修改并批准「${title}」（当前不在有效期内）。`,
      };
    case "duplicate":
      return {
        succeeded: false,
        needsRefresh: true,
        keepDraft: true,
        severity: "warning",
        message: "修改后的内容与已有记忆重复，未生成新版本，你的草稿已保留。",
      };
    case "idempotent_replay":
      return {
        succeeded: false,
        needsRefresh: true,
        severity: "warning",
        message: "相同的修改刚刚已提交过，未重复写入。",
      };
    case "idempotency_mismatch":
      return {
        succeeded: false,
        needsRefresh: true,
        keepDraft: true,
        severity: "error",
        message: "提交校验不一致，未写入，你的草稿已保留。",
      };
    case "topic_conflict":
      return {
        succeeded: false,
        needsRefresh: true,
        keepDraft: true,
        topicConflictMemoryId: outcome.detail.memory_id,
        severity: "warning",
        message: "存在同主题的其他记忆冲突，未写入，你的草稿已保留。",
      };
    case "version_required":
    case "version_conflict":
      return {
        succeeded: false,
        needsRefresh: false,
        keepDraft: true,
        versionConflict: true,
        severity: "warning",
        message: "这条记忆刚刚更新到了新版本，你的修改已保留。请对照最新版本后再决定是否提交。",
      };
    case "content_hash_mismatch":
      return {
        succeeded: false,
        needsRefresh: false,
        keepDraft: true,
        versionConflict: true,
        severity: "warning",
        message: "原内容刚刚发生变化，你的修改已保留。请对照最新版本后再决定是否提交。",
      };
    case "supersede_confirmation_required":
      return {
        succeeded: false,
        needsRefresh: false,
        keepDraft: true,
        supersedeTarget: outcome.detail,
        severity: "warning",
        message: "这条记忆声明取代另一条记忆，请选择「保存并取代」或「只保存不取代」。",
      };
    case "supersede_target_changed":
      return {
        succeeded: false,
        needsRefresh: false,
        keepDraft: true,
        supersedeTarget: outcome.detail,
        severity: "warning",
        message: "要取代的目标记忆刚发生变化，你的修改已保留，请重新确认。",
      };
    case "supersede_conflict":
      return {
        succeeded: false,
        needsRefresh: false,
        keepDraft: true,
        supersedeTarget: outcome.detail,
        severity: "warning",
        message: "目标记忆已被其他记忆取代，你的修改已保留，请选择是否只保存当前修改。",
      };
    case "rejected_pinned":
      return {
        succeeded: false,
        needsRefresh: true,
        keepDraft: true,
        severity: "warning",
        message: "这条记忆已锁定，不能修改。请先解除锁定。",
      };
    case "rejected_archived":
      return {
        succeeded: false,
        needsRefresh: true,
        keepDraft: true,
        severity: "warning",
        message: "这条记忆已归档，不能修改。",
      };
    case "rejected_superseded":
      return {
        succeeded: false,
        needsRefresh: true,
        keepDraft: true,
        severity: "warning",
        message: "这条记忆已被取代，不能修改。",
      };
    case "rejected_purged":
      return {
        succeeded: false,
        needsRefresh: true,
        severity: "error",
        message: "这条记忆已永久删除，无法修改。",
      };
    case "not_found":
      return {
        succeeded: false,
        needsRefresh: true,
        severity: "warning",
        message: "这条记忆已不存在。",
      };
    case "validation_failed":
      return {
        succeeded: false,
        needsRefresh: false,
        keepDraft: true,
        severity: "error",
        message: outcome.detail.message,
      };
    case "submitted":
      return {
        succeeded: false,
        needsRefresh: true,
        severity: "warning",
        message: "修改已提交但尚未立即生效，请刷新核对。",
      };
    default:
      return assertNever(outcome);
  }
}

export function handleDismissOutcome(outcome: DismissOutcomeView, title: string): OutcomeFeedback {
  switch (outcome.outcome) {
    case "dismissed":
      return {
        succeeded: true,
        needsRefresh: true,
        severity: "success",
        message: `已驳回「${title}」。`,
      };
    case "not_found":
      return {
        succeeded: false,
        needsRefresh: true,
        severity: "warning",
        message: "这条记忆已不存在，已为你刷新。",
      };
    case "not_head":
      return {
        succeeded: false,
        needsRefresh: true,
        severity: "warning",
        message: "这条记忆已有更新的版本，请重新查看后再操作。",
      };
    case "not_proposed":
      return {
        succeeded: false,
        needsRefresh: true,
        severity: "warning",
        message: "这条提议已在别处处理过，已为你刷新。",
      };
    case "validation_failed":
      return {
        succeeded: false,
        needsRefresh: false,
        severity: "error",
        message: outcome.detail.message,
      };
    default:
      return assertNever(outcome);
  }
}

export function handleBatchDismissOutcome(outcome: BatchDismissOutcomeView): OutcomeFeedback {
  switch (outcome.outcome) {
    case "completed":
      return {
        succeeded: true,
        needsRefresh: true,
        severity: "success",
        message:
          outcome.detail.dismissed_count > 0
            ? `已驳回该会话的 ${outcome.detail.dismissed_count} 条待审提议。`
            : "该会话当前没有需要驳回的待审提议。",
      };
    case "validation_failed":
      return {
        succeeded: false,
        needsRefresh: false,
        severity: "error",
        message: outcome.detail.message,
      };
    default:
      return assertNever(outcome);
  }
}

export function handleArchiveOutcome(outcome: ArchiveOutcomeView, title: string): OutcomeFeedback {
  switch (outcome.outcome) {
    case "archived":
      return {
        succeeded: true,
        needsRefresh: true,
        severity: "success",
        message: `已归档「${title}」。`,
      };
    case "proposed_archive":
      return {
        succeeded: false,
        needsRefresh: true,
        severity: "warning",
        message: `已记录「${title}」的归档提议，尚未归档。`,
      };
    case "already_proposed":
      return {
        succeeded: false,
        needsRefresh: true,
        severity: "warning",
        message: "这条记忆已有待处理的归档提议。",
      };
    case "rejected_pinned":
      return {
        succeeded: false,
        needsRefresh: true,
        severity: "warning",
        message: "这条记忆已锁定，需先解除锁定才能归档。",
      };
    case "version_required":
    case "version_conflict":
      return {
        succeeded: false,
        needsRefresh: true,
        severity: "warning",
        message: "这条记忆刚发生变化，请重新查看后再归档。",
      };
    case "already_archived":
      return {
        succeeded: false,
        needsRefresh: true,
        severity: "warning",
        message: "这条记忆已经处于归档状态。",
      };
    case "not_found":
      return {
        succeeded: false,
        needsRefresh: true,
        severity: "warning",
        message: "这条记忆已不存在。",
      };
    case "validation_failed":
      return {
        succeeded: false,
        needsRefresh: false,
        severity: "error",
        message: outcome.detail.message,
      };
    default:
      return assertNever(outcome);
  }
}

export function handleDismissArchiveOutcome(
  outcome: DismissArchiveOutcomeView,
  title: string,
): OutcomeFeedback {
  switch (outcome.outcome) {
    case "dismissed":
      return {
        succeeded: true,
        needsRefresh: true,
        severity: "success",
        message: `已保留「${title}」，并取消归档提议。`,
      };
    case "no_pending_archive_proposal":
      return {
        succeeded: false,
        needsRefresh: true,
        severity: "warning",
        message: "该归档提议已在别处处理过，已为你刷新。",
      };
    case "not_found":
      return {
        succeeded: false,
        needsRefresh: true,
        severity: "warning",
        message: "这条记忆已不存在。",
      };
    case "validation_failed":
      return {
        succeeded: false,
        needsRefresh: false,
        severity: "error",
        message: outcome.detail.message,
      };
    default:
      return assertNever(outcome);
  }
}

export function handleRevokeOutcome(outcome: RevokeOutcomeView, title: string): OutcomeFeedback {
  switch (outcome.outcome) {
    case "revoked":
      return {
        succeeded: true,
        needsRefresh: true,
        severity: "success",
        message: `已撤销「${title}」的生效状态。`,
      };
    case "not_found":
      return {
        succeeded: false,
        needsRefresh: true,
        severity: "warning",
        message: "这条记忆已不存在。",
      };
    case "no_effective_version":
      return {
        succeeded: false,
        needsRefresh: true,
        severity: "warning",
        message: "这条记忆当前没有生效版本。",
      };
    case "validation_failed":
      return {
        succeeded: false,
        needsRefresh: false,
        severity: "error",
        message: outcome.detail.message,
      };
    default:
      return assertNever(outcome);
  }
}

export function handleRestoreOutcome(outcome: RestoreOutcomeView, title: string): OutcomeFeedback {
  switch (outcome.outcome) {
    case "restored":
      return {
        succeeded: true,
        needsRefresh: true,
        severity: "success",
        message: `已恢复「${title}」。`,
      };
    case "topic_conflict":
      return {
        succeeded: false,
        needsRefresh: true,
        topicConflictMemoryId: outcome.detail.conflicting_memory_id,
        severity: "warning",
        message: "存在同主题的生效记忆，无法直接恢复。",
      };
    case "not_archived_or_superseded":
      return {
        succeeded: false,
        needsRefresh: true,
        severity: "warning",
        message: "这条记忆当前未归档也未被取代，无需恢复。",
      };
    case "not_found":
      return {
        succeeded: false,
        needsRefresh: true,
        severity: "warning",
        message: "这条记忆已不存在。",
      };
    case "validation_failed":
      return {
        succeeded: false,
        needsRefresh: false,
        severity: "error",
        message: outcome.detail.message,
      };
    default:
      return assertNever(outcome);
  }
}

export function handlePinOutcome(outcome: PinOutcomeView, title: string): OutcomeFeedback {
  switch (outcome.outcome) {
    case "pinned":
      return {
        succeeded: true,
        needsRefresh: true,
        severity: "success",
        message: `已锁定「${title}」，Agent 不能自动改动它。`,
      };
    case "no_effective_version":
      return {
        succeeded: false,
        needsRefresh: true,
        severity: "warning",
        message: "只有已生效的记忆才能锁定。",
      };
    case "already_pinned":
      return {
        succeeded: false,
        needsRefresh: true,
        severity: "warning",
        message: "这条记忆已经处于锁定状态。",
      };
    case "rejected_archived":
      return {
        succeeded: false,
        needsRefresh: true,
        severity: "warning",
        message: "已归档的记忆不能锁定。",
      };
    case "rejected_superseded":
      return {
        succeeded: false,
        needsRefresh: true,
        severity: "warning",
        message: "已被取代的记忆不能锁定。",
      };
    case "not_found":
      return {
        succeeded: false,
        needsRefresh: true,
        severity: "warning",
        message: "这条记忆已不存在。",
      };
    case "validation_failed":
      return {
        succeeded: false,
        needsRefresh: false,
        severity: "error",
        message: outcome.detail.message,
      };
    default:
      return assertNever(outcome);
  }
}

export function handleUnpinOutcome(outcome: UnpinOutcomeView, title: string): OutcomeFeedback {
  switch (outcome.outcome) {
    case "unpinned":
      return {
        succeeded: true,
        needsRefresh: true,
        severity: "success",
        message: `已解除「${title}」的锁定。`,
      };
    case "not_pinned":
      return {
        succeeded: false,
        needsRefresh: true,
        severity: "warning",
        message: "这条记忆当前并未锁定。",
      };
    case "not_found":
      return {
        succeeded: false,
        needsRefresh: true,
        severity: "warning",
        message: "这条记忆已不存在。",
      };
    case "validation_failed":
      return {
        succeeded: false,
        needsRefresh: false,
        severity: "error",
        message: outcome.detail.message,
      };
    default:
      return assertNever(outcome);
  }
}

export function batchSkipReasonLabel(reason: BatchApproveSkipReason): string {
  switch (reason) {
    case "not_pending":
      return "已不在待审状态";
    case "content_changed":
      return "内容已变化，需重新查看";
    case "updates_existing_memory":
      return "更新已有记忆，需单独批准";
    case "has_pending_supersede":
      return "会取代另一条记忆，需单独确认";
    case "has_archive_proposal":
      return "包含归档提议，需单独处理";
    default:
      return assertNever(reason);
  }
}

export function describeBatchItemStatus(status: BatchApproveItemStatus): {
  label: string;
  detail: string;
  tone: "success" | "warning" | "error";
} {
  switch (status.status) {
    case "approved":
      return { label: "已批准", detail: "已批准生效", tone: "success" };
    case "skipped":
      return {
        label: "已跳过",
        detail: `${batchSkipReasonLabel(status.reason)}（${status.message}）`,
        tone: "warning",
      };
    case "failed":
      return { label: "未批准", detail: status.message, tone: "error" };
    case "outcome_unknown":
      return {
        label: "结果未知",
        detail: "请求已发出但未收到完整回复，已停止提交后续条目，请刷新核对。",
        tone: "error",
      };
    case "not_submitted":
      return { label: "未提交", detail: status.message, tone: "warning" };
    default:
      return assertNever(status);
  }
}

export function batchDismissSkipReasonLabel(reason: BatchDismissSkipReason): string {
  switch (reason) {
    case "not_pending":
      return "已不在待审状态";
    case "state_changed":
      return "内容或状态已变化，需重新查看";
    case "not_proposed":
      return "当前不是待审提议";
    default:
      return assertNever(reason);
  }
}

export function describeBatchDismissItemStatus(status: BatchDismissItemStatus): {
  label: string;
  detail: string;
  tone: "success" | "warning" | "error";
} {
  switch (status.status) {
    case "dismissed":
      return { label: "已驳回", detail: "已驳回该提议", tone: "success" };
    case "skipped":
      return {
        label: "已跳过",
        detail: `${batchDismissSkipReasonLabel(status.reason)}（${status.message}）`,
        tone: "warning",
      };
    case "failed":
      return { label: "未驳回", detail: status.message, tone: "error" };
    case "outcome_unknown":
      return {
        label: "结果未知",
        detail: "请求已发出但未收到完整回复，已停止提交后续条目，请刷新核对。",
        tone: "error",
      };
    case "not_submitted":
      return { label: "未提交", detail: status.message, tone: "warning" };
    default:
      return assertNever(status);
  }
}
