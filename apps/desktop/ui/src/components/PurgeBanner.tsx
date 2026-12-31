import { useState } from "react";
import type { DaemonStatusView, PurgeTargetInput } from "../bindings";
import type { PurgeBannerState } from "../hooks/useMaintenance";
import {
  collectIncompleteCleanupSteps,
  formatPurgeCountsSummary,
  retainedMemoryReasonLabel,
} from "../utils/maintenanceFormat";
import { Icon } from "./Icon";

const BANNER_FOLD_LIMIT = 5;

export interface PurgeBannerProps {
  banner: PurgeBannerState | null;
  daemonStatus: DaemonStatusView | null;
  presenceGated: boolean;
  scanBusy: boolean;
  checkDisabled?: boolean;
  onRetryCleanup(): void;
  onCheckUnknown(): void;
  onRestartPurge(target: PurgeTargetInput): void;
  onDismissBanner(): void;
  onOpenRetainedMemory(memoryId: string): void;
  onOpenMaintenanceSection(): void;
}

export function PurgeBanner({
  banner,
  daemonStatus,
  presenceGated,
  scanBusy,
  checkDisabled = false,
  onRetryCleanup,
  onCheckUnknown,
  onRestartPurge,
  onDismissBanner,
  onOpenRetainedMemory,
  onOpenMaintenanceSection,
}: PurgeBannerProps) {
  const showingIncompleteResult =
    banner?.kind === "purged" && banner.result.cleanup.state === "incomplete";
  const showPendingCleanupBar =
    daemonStatus !== null &&
    daemonStatus.purge_cleanup_pending === true &&
    banner?.kind !== "running" &&
    !showingIncompleteResult;

  if (!banner && !showPendingCleanupBar) {
    return null;
  }

  return (
    <div className="purge-banner-stack">
      {showPendingCleanupBar && (
        <div className="purge-top-banner purge-top-banner-warn" role="alert">
          <Icon name="warning" className="notice-icon-warn" />
          <div className="notice-body purge-banner-scroll">
            <p className="notice-title">有永久删除还没有清理完</p>
            <p className="muted">
              旧内容可能仍留在临时日志、索引或旧备份里，后台每小时会再试，也可以现在手动清理。
            </p>
          </div>
          <div className="purge-banner-actions">
            <button type="button" className="btn" onClick={onOpenMaintenanceSection}>
              <span>前往备份与维护</span>
            </button>
          </div>
        </div>
      )}

      {banner?.kind === "running" && (
        <div className="purge-top-banner purge-top-banner-info" role="status" aria-live="polite">
          <Icon name="info" />
          <div className="notice-body purge-banner-scroll">
            <p className="notice-title">
              正在永久删除… 已用 {banner.elapsedSeconds} 秒。
            </p>
            <p className="muted">期间可以查看，不能做别的改动。</p>
          </div>
        </div>
      )}

      {banner?.kind === "unknown" && (
        <div className="purge-top-banner purge-top-banner-danger" role="alert">
          <Icon name="warning" className="notice-icon-bad" />
          <div className="notice-body purge-banner-scroll">
            <p className="notice-title">不知道有没有删掉</p>
            {banner.checkStatus === "gone" ? (
              <p>它已经不在库里了。</p>
            ) : banner.checkStatus === "still_there" ? (
              <p>它还在库里。可能没有删，也可能后台还在删。</p>
            ) : banner.checkStatus === "error" ? (
              <p>核对失败：{banner.checkError ?? "暂时无法读取"}。仍然不知道有没有删掉。</p>
            ) : (
              <p className="muted">
                永久删除请求已发出，但没有收到完整回复。系统不会自动重试，请点「查一下」确认。
              </p>
            )}
            {banner.discardedDraftNotice && (
              <p className="muted">与这次删除相关的未保存修改草稿已丢弃。</p>
            )}
          </div>
          <div className="purge-banner-actions">
            {banner.checkStatus === "still_there" ? (
              <>
                <button
                  type="button"
                  className="btn"
                  disabled={checkDisabled}
                  onClick={onCheckUnknown}
                >
                  <span>再查一下</span>
                </button>
                <button
                  type="button"
                  className="btn btn-danger-subtle"
                  disabled={checkDisabled}
                  onClick={() => onRestartPurge(banner.target)}
                >
                  <span>重新走一遍删除</span>
                </button>
              </>
            ) : banner.checkStatus !== "gone" ? (
              <button
                type="button"
                className="btn"
                disabled={checkDisabled || banner.checkStatus === "checking"}
                onClick={onCheckUnknown}
              >
                <span>{banner.checkStatus === "checking" ? "正在核对…" : "查一下"}</span>
              </button>
            ) : null}
            <button type="button" className="btn btn-subtle" onClick={onDismissBanner}>
              <span>知道了</span>
            </button>
          </div>
        </div>
      )}

      {banner?.kind === "purged" && (
        <PurgedResultBanner
          banner={banner}
          presenceGated={presenceGated}
          scanBusy={scanBusy}
          onRetryCleanup={onRetryCleanup}
          onDismissBanner={onDismissBanner}
          onOpenRetainedMemory={onOpenRetainedMemory}
          onOpenMaintenanceSection={onOpenMaintenanceSection}
        />
      )}
    </div>
  );
}

function PurgedResultBanner({
  banner,
  presenceGated,
  scanBusy,
  onRetryCleanup,
  onDismissBanner,
  onOpenRetainedMemory,
  onOpenMaintenanceSection,
}: {
  banner: Extract<PurgeBannerState, { kind: "purged" }>;
  presenceGated: boolean;
  scanBusy: boolean;
  onRetryCleanup(): void;
  onDismissBanner(): void;
  onOpenRetainedMemory(memoryId: string): void;
  onOpenMaintenanceSection(): void;
}) {
  const [expandedBackups, setExpandedBackups] = useState<boolean>(false);
  const [expandedQuarantine, setExpandedQuarantine] = useState<boolean>(false);
  const [expandedRetained, setExpandedRetained] = useState<boolean>(false);

  const { result, discardedDraftNotice, cleanupRetryNote } = banner;
  const countsText = formatPurgeCountsSummary({
    sessions: result.sessions_deleted,
    events: result.events_deleted,
    memories: result.memories_deleted,
    projects: result.projects_scrubbed,
  });

  const cleanup = result.cleanup;
  const incompleteSteps =
    cleanup.state === "incomplete" ? collectIncompleteCleanupSteps(cleanup.detail) : [];
  const quarantineEntries =
    cleanup.state !== "deferred" && cleanup.detail.has_quarantine_entries
      ? cleanup.detail.quarantine_entries
      : [];
  const undeletedBackups =
    cleanup.state !== "deferred" ? cleanup.detail.undeleted_backups : [];
  const backupsUnverified =
    cleanup.state !== "deferred" && cleanup.detail.backups_unverified;
  const vectorsNotReported =
    cleanup.state !== "deferred" && cleanup.detail.vectors_not_reported;

  const isIncomplete = cleanup.state === "incomplete";
  const isDeferred = cleanup.state === "deferred";
  const hasCompleteReminder =
    cleanup.state === "complete" && (quarantineEntries.length > 0 || vectorsNotReported);

  const bannerClass = isIncomplete
    ? "purge-top-banner purge-top-banner-danger"
    : isDeferred || hasCompleteReminder
      ? "purge-top-banner purge-top-banner-warn"
      : "purge-top-banner purge-top-banner-ok";

  const visibleBackups = expandedBackups
    ? undeletedBackups
    : undeletedBackups.slice(0, BANNER_FOLD_LIMIT);
  const visibleQuarantine = expandedQuarantine
    ? quarantineEntries
    : quarantineEntries.slice(0, BANNER_FOLD_LIMIT);
  const visibleRetained = expandedRetained
    ? result.retained_memories
    : result.retained_memories.slice(0, BANNER_FOLD_LIMIT);

  return (
    <div className={bannerClass} role={isIncomplete ? "alert" : "status"}>
      <Icon
        name={
          isIncomplete
            ? "error_circle"
            : isDeferred || hasCompleteReminder
              ? "warning"
              : "checkmark_circle"
        }
        className={
          isIncomplete
            ? "notice-icon-bad"
            : isDeferred || hasCompleteReminder
              ? "notice-icon-warn"
              : undefined
        }
      />
      <div className="notice-body purge-banner-scroll">
        {cleanup.state === "complete" ? (
          <p className="notice-title">已永久删除：{countsText}。清理已完成。</p>
        ) : cleanup.state === "deferred" ? (
          <>
            <p className="notice-title">内容已删，清理还没开始，后台会接着做。</p>
            <p className="muted">已删掉：{countsText}。</p>
          </>
        ) : (
          <>
            <p className="notice-title">内容已删，但还没清理干净</p>
            <p>已删掉：{countsText}。以下清理步骤没有完成，后台每小时会再试：</p>
            {incompleteSteps.length > 0 && (
              <ul className="purge-step-list">
                {incompleteSteps.map((step) => (
                  <li key={step.key}>
                    <strong>
                      {step.label}（{step.outcomeLabel}）
                    </strong>
                    ：{step.reasonText}。{step.whereDataMayRemain}。
                  </li>
                ))}
              </ul>
            )}
            {undeletedBackups.length > 0 && (
              <div className="purge-detail-note">
                <div className="purge-banner-group-head">
                  <span>未删掉的旧备份（{undeletedBackups.length} 份）：</span>
                  {undeletedBackups.length > BANNER_FOLD_LIMIT && (
                    <button
                      type="button"
                      className="link-btn"
                      aria-expanded={expandedBackups}
                      aria-label={
                        expandedBackups
                          ? "收起未删掉的旧备份"
                          : `展开全部未删掉的旧备份（共 ${undeletedBackups.length} 份）`
                      }
                      onClick={() => setExpandedBackups((prev) => !prev)}
                    >
                      {expandedBackups
                        ? "收起"
                        : `展开全部（共 ${undeletedBackups.length} 份）`}
                    </button>
                  )}
                </div>
                <ul className="purge-inline-names">
                  {visibleBackups.map((name, idx) => (
                    <li key={`${name}-${idx}`} className="mono bidi-isolate">
                      {name}
                    </li>
                  ))}
                </ul>
              </div>
            )}
            {backupsUnverified && (
              <p className="purge-detail-note">没能确认旧备份是否都删掉了。</p>
            )}
          </>
        )}

        {quarantineEntries.length > 0 && (
          <div className="purge-detail-note">
            <div className="purge-banner-group-head">
              <span>
                隔离目录里可能还有旧内容，要你自己删（{quarantineEntries.length} 项）：
              </span>
              {quarantineEntries.length > BANNER_FOLD_LIMIT && (
                <button
                  type="button"
                  className="link-btn"
                  aria-expanded={expandedQuarantine}
                  aria-label={
                    expandedQuarantine
                      ? "收起隔离目录条目"
                      : `展开全部隔离目录条目（共 ${quarantineEntries.length} 项）`
                  }
                  onClick={() => setExpandedQuarantine((prev) => !prev)}
                >
                  {expandedQuarantine
                    ? "收起"
                    : `展开全部（共 ${quarantineEntries.length} 项）`}
                </button>
              )}
            </div>
            <ul className="purge-inline-names">
              {visibleQuarantine.map((name, idx) => (
                <li key={`${name}-${idx}`} className="mono bidi-isolate">
                  {name}
                </li>
              ))}
            </ul>
          </div>
        )}

        {vectorsNotReported && (
          <p className="purge-detail-note">后台服务较旧，没有报告向量文件有没有清理。</p>
        )}

        {discardedDraftNotice && (
          <p className="purge-detail-note">
            正在编辑的记忆已被永久删除，未保存的修改草稿已丢弃。
          </p>
        )}

        {cleanupRetryNote && <p className="purge-detail-note">{cleanupRetryNote}</p>}

        {result.retained_memories.length > 0 && (
          <div className="purge-retained-box">
            {presenceGated ? (
              <p className="muted">
                另有 {result.retained_memories.length} 条记忆保留了下来，完成验证后可展开查看链接。
              </p>
            ) : (
              <>
                <div className="purge-banner-group-head">
                  <p className="purge-retained-heading">
                    以下 {result.retained_memories.length} 条记忆保留了下来，请注意核对：
                  </p>
                  {result.retained_memories.length > BANNER_FOLD_LIMIT && (
                    <button
                      type="button"
                      className="link-btn"
                      aria-expanded={expandedRetained}
                      aria-label={
                        expandedRetained
                          ? "收起保留下来的记忆"
                          : `展开全部保留下来的记忆（共 ${result.retained_memories.length} 条）`
                      }
                      onClick={() => setExpandedRetained((prev) => !prev)}
                    >
                      {expandedRetained
                        ? "收起"
                        : `展开全部（共 ${result.retained_memories.length} 条）`}
                    </button>
                  )}
                </div>
                <ul className="purge-retained-list">
                  {visibleRetained.map((mem) => (
                    <li key={mem.memory_id} className="purge-retained-item">
                      <button
                        type="button"
                        className="link-btn mono"
                        onClick={() => onOpenRetainedMemory(mem.memory_id)}
                      >
                        {mem.memory_id}
                      </button>
                      <span className="muted">
                        （{retainedMemoryReasonLabel(mem.reason)}）
                      </span>
                    </li>
                  ))}
                </ul>
              </>
            )}
          </div>
        )}
      </div>

      <div className="purge-banner-actions">
        {isIncomplete && (
          <>
            <button
              type="button"
              className="btn"
              disabled={scanBusy}
              onClick={onRetryCleanup}
            >
              <Icon name="arrow_sync" size={16} />
              <span>{scanBusy ? "正在清理…" : "再清理一次"}</span>
            </button>
            <button type="button" className="btn" onClick={onOpenMaintenanceSection}>
              <span>备份与维护</span>
            </button>
          </>
        )}
        <button type="button" className="btn btn-subtle" onClick={onDismissBanner}>
          <span>知道了</span>
        </button>
      </div>
    </div>
  );
}
