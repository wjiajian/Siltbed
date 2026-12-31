import { useState } from "react";
import type { AppError, DaemonStatusView, MaintenanceOverviewView } from "../../bindings";
import type { BackupBannerOutcome, ScanBannerOutcome } from "../../hooks/useMaintenance";
import { presentAppError } from "../../utils/error";
import { formatLocalDateTime } from "../../utils/format";
import {
  formatMaintenanceDirError,
  formatScanResultSummary,
} from "../../utils/maintenanceFormat";
import { formatBytes } from "../../utils/settingsFormat";
import { Icon } from "../Icon";

export interface SettingsMaintenanceSectionProps {
  daemonStatus: DaemonStatusView | null;
  overview: MaintenanceOverviewView | null;
  overviewLoading: boolean;
  overviewError: AppError | null;
  backupBusy: boolean;
  backupResult: BackupBannerOutcome | null;
  scanBusy: boolean;
  scanResult: ScanBannerOutcome | null;
  cleanupRetryNote: string | null;
  onReloadOverview(): void;
  onCreateBackup(): void;
  onTriggerScan(): void;
  onRetryCleanup(): void;
  onOpenStatusSection(): void;
}

export function SettingsMaintenanceSection({
  daemonStatus,
  overview,
  overviewLoading,
  overviewError,
  backupBusy,
  backupResult,
  scanBusy,
  scanResult,
  cleanupRetryNote,
  onReloadOverview,
  onCreateBackup,
  onTriggerScan,
  onRetryCleanup,
  onOpenStatusSection,
}: SettingsMaintenanceSectionProps) {
  const [backupsExpanded, setBackupsExpanded] = useState<boolean>(false);

  const hasCleanupPending =
    daemonStatus?.purge_cleanup_pending === true ||
    (overview !== null && overview.cleanup_pending_since !== null);
  const cleanupSince = overview?.cleanup_pending_since ?? null;

  const isRouteMissing = overviewError?.kind === "route_not_found";
  const backups = overview?.backups ?? null;
  const latestBackup = backups && backups.length > 0 ? backups[0]! : null;
  const backupsTotal = overview?.backups_total ?? backups?.length ?? 0;

  const scanFormatted =
    scanResult?.kind === "done"
      ? formatScanResultSummary(scanResult.report, scanResult.hasEnabledSources)
      : null;

  return (
    <div className="settings-section-stack">
      <div className="settings-section-head-row">
        <div className="settings-section-head">
          <h2 className="settings-title">备份与维护</h2>
          <p className="muted">管理本地备份、立即采集对话，以及处理未完成的删除清理。</p>
        </div>
        <button
          type="button"
          className="btn"
          disabled={overviewLoading}
          onClick={onReloadOverview}
        >
          <Icon name="arrow_sync" size={16} />
          <span>{overviewLoading ? "正在刷新…" : "刷新"}</span>
        </button>
      </div>

      {/* 没清理完（有才显示，§20.5） */}
      {hasCleanupPending && (
        <div className="settings-group">
          <h3 className="settings-group-title">未完成的删除清理</h3>
          <div className="settings-warn-box" role="alert">
            <Icon name="warning" className="notice-icon-warn" />
            <div className="settings-row-main">
              <p className="settings-row-title">有永久删除还没有清理完</p>
              <p className="muted">
                {cleanupSince !== null
                  ? `开始于 ${formatLocalDateTime(cleanupSince)}。`
                  : "存在尚未完成的清理任务。"}
                后台每小时会自动再试一次，你也可以现在手动再清理一次。
              </p>
              {cleanupRetryNote && <p className="settings-inline-note">{cleanupRetryNote}</p>}
            </div>
            <div className="settings-row-actions">
              <button
                type="button"
                className="btn"
                disabled={scanBusy}
                onClick={onRetryCleanup}
              >
                <Icon name="arrow_sync" size={16} />
                <span>{scanBusy ? "正在清理…" : "再清理一次"}</span>
              </button>
            </div>
          </div>
        </div>
      )}

      {/* 备份（§20.5） */}
      <div className="settings-group">
        <h3 className="settings-group-title">备份</h3>
        <div className="settings-card">
          <div className="settings-row">
            <Icon
              name={
                overviewError || (overview !== null && overview.backups === null)
                  ? "warning"
                  : "database"
              }
              className={
                overviewError || (overview !== null && overview.backups === null)
                  ? "notice-icon-warn"
                  : undefined
              }
            />
            <div className="settings-row-main">
              <p className="settings-row-title">本地备份</p>
              {isRouteMissing ? (
                <p className="muted">
                  当前后台服务版本较旧，不支持读取备份列表，请先运行{" "}
                  <code className="mono">silt setup</code> 更新{" "}
                  <code className="mono">silt</code>。「立即备份」和「立即采集」仍可正常使用。
                </p>
              ) : overviewError ? (
                <p className="tone-error">{presentAppError(overviewError).body}</p>
              ) : overviewLoading && overview === null ? (
                <p className="muted">正在读取备份信息…</p>
              ) : overview === null ? (
                <p className="muted">没有读到备份信息。</p>
              ) : overview.backups === null ? (
                <p className="tone-error">
                  无法读取备份目录：
                  {formatMaintenanceDirError(
                    overview.backups_error,
                    overview.backups_error_message,
                  )}
                </p>
              ) : latestBackup === null ? (
                <p className="muted">还没有备份。</p>
              ) : (
                <p className="muted">
                  上次备份：{formatLocalDateTime(latestBackup.timestamp_ms)}（
                  {formatBytes(latestBackup.size_bytes)}）· 共 {backupsTotal} 份
                </p>
              )}
            </div>
            <div className="settings-row-actions">
              {!isRouteMissing && backups && backups.length > 0 && (
                <button
                  type="button"
                  className="btn btn-subtle"
                  aria-expanded={backupsExpanded}
                  onClick={() => setBackupsExpanded((prev) => !prev)}
                >
                  <span>{backupsExpanded ? "收起列表" : "查看列表"}</span>
                  <Icon name={backupsExpanded ? "chevron_up" : "chevron_down"} size={16} />
                </button>
              )}
              <button
                type="button"
                className="btn btn-primary"
                disabled={backupBusy}
                onClick={onCreateBackup}
              >
                <span>{backupBusy ? "正在备份…" : "立即备份"}</span>
              </button>
            </div>
          </div>

          {backupsExpanded && backups && backups.length > 0 && (
            <div className="maintenance-backup-list-wrap">
              <ul className="maintenance-backup-list" aria-label="备份列表">
                {backups.map((b) => (
                  <li key={b.file_name} className="maintenance-backup-item">
                    <span className="mono bidi-isolate">{b.file_name}</span>
                    <span className="muted">
                      {formatLocalDateTime(b.timestamp_ms)} · {formatBytes(b.size_bytes)}
                    </span>
                  </li>
                ))}
              </ul>
              {backupsTotal > backups.length && (
                <p className="muted maintenance-list-footnote">
                  共 {backupsTotal} 份备份，仅显示最新的 {backups.length} 份。
                </p>
              )}
            </div>
          )}

          {backupResult && (
            <div className="settings-row">
              <Icon
                name={
                  backupResult.kind === "created"
                    ? "checkmark_circle"
                    : backupResult.kind === "source_corrupt" || backupResult.kind === "error"
                      ? "error_circle"
                      : "warning"
                }
                className={
                  backupResult.kind === "source_corrupt" || backupResult.kind === "error"
                    ? "notice-icon-bad"
                    : backupResult.kind === "unknown"
                      ? "notice-icon-warn"
                      : undefined
                }
              />
              <div className="settings-row-main" role={backupResult.kind === "created" ? "status" : "alert"}>
                {backupResult.kind === "created" ? (
                  <>
                    <p className="settings-row-title">备份已创建</p>
                    <p className="muted">
                      {formatLocalDateTime(backupResult.timestampMs)} ·{" "}
                      {formatBytes(backupResult.sizeBytes)} ·{" "}
                      <span className="mono bidi-isolate">{backupResult.fileName}</span>
                    </p>
                  </>
                ) : backupResult.kind === "source_corrupt" ? (
                  <>
                    <p className="settings-row-title tone-error">
                      库文件有损坏，没有备份，后台已停止写入
                    </p>
                    <p className="muted">请查看运行状态了解详情。</p>
                  </>
                ) : backupResult.kind === "unknown" ? (
                  <>
                    <p className="settings-row-title">不知道有没有备份成功</p>
                    <p className="muted">
                      {backupResult.listRefresh === "loading"
                        ? "备份请求已发出，但没有收到完整回复。正在重新读取备份列表…"
                        : backupResult.listRefresh === "loaded"
                          ? "备份请求已发出，但没有收到完整回复。已重新读取备份列表，请对照上方列表确认。"
                          : `备份请求已发出，但没有收到完整回复。重新读取备份列表失败${backupResult.listRefreshError ? `（${backupResult.listRefreshError}）` : ""}，暂时无法核对，请稍后刷新查看。`}
                    </p>
                  </>
                ) : (
                  <>
                    <p className="settings-row-title tone-error">备份失败</p>
                    <p className="muted">{backupResult.message}</p>
                  </>
                )}
              </div>
              {backupResult.kind === "source_corrupt" && (
                <div className="settings-row-actions">
                  <button type="button" className="btn" onClick={onOpenStatusSection}>
                    查看运行状态
                  </button>
                </div>
              )}
            </div>
          )}

          <div className="settings-row">
            <Icon name="info" />
            <div className="settings-row-main">
              <ul className="maintenance-notes-list">
                <li>每天自动备份一次，自动备份时只留最新的 7 份。</li>
                <li>备份是整个库的拷贝，没有加密。</li>
                <li>永久删除会把旧备份全部换掉。</li>
                <li>目前还不能在客户端里用备份恢复。</li>
              </ul>
            </div>
          </div>
        </div>
      </div>

      {/* 隔离目录（有内容或读取失败时显示） */}
      {overview &&
        (overview.quarantine_error !== null ||
          (overview.quarantine !== null && overview.quarantine.length > 0)) && (
          <div className="settings-group">
            <h3 className="settings-group-title">隔离目录</h3>
            <div className="settings-warn-box" role="status">
              <Icon name="warning" className="notice-icon-warn" />
              <div className="settings-row-main">
                {overview.quarantine_error !== null ? (
                  <>
                    <p className="settings-row-title">无法读取隔离目录</p>
                    <p className="muted">
                      {formatMaintenanceDirError(
                        overview.quarantine_error,
                        overview.quarantine_error_message,
                      )}
                    </p>
                  </>
                ) : (
                  <>
                    <p className="settings-row-title">隔离目录里还有旧文件，需要你自己删</p>
                    <p className="muted">
                      这些目录可能包含以前删除过的内容，系统不会自动清理：
                    </p>
                    <ul className="purge-inline-names">
                      {overview.quarantine!.map((name, idx) => (
                        <li key={`${name}-${idx}`} className="mono bidi-isolate">
                          {name}
                        </li>
                      ))}
                    </ul>
                  </>
                )}
              </div>
            </div>
          </div>
        )}

      {/* 立即采集（§20.5） */}
      <div className="settings-group">
        <h3 className="settings-group-title">立即采集</h3>
        <div className="settings-card">
          <div className="settings-row">
            <Icon name="arrow_sync" />
            <div className="settings-row-main">
              <p className="settings-row-title">马上读取一次对话来源</p>
              <p className="muted">平时会自动采集，这里只是马上做一次。</p>
            </div>
            <div className="settings-row-actions">
              <button
                type="button"
                className="btn"
                disabled={scanBusy}
                onClick={onTriggerScan}
              >
                <Icon name="arrow_sync" size={16} />
                <span>{scanBusy ? "正在采集…" : "立即采集"}</span>
              </button>
            </div>
          </div>

          {scanResult && (
            <div className="settings-row">
              <Icon
                name={
                  scanResult.kind === "done"
                    ? scanFormatted && scanFormatted.errorLines.length > 0
                      ? "warning"
                      : "checkmark_circle"
                    : scanResult.kind === "unknown"
                      ? "warning"
                      : "error_circle"
                }
                className={
                  scanResult.kind === "error"
                    ? "notice-icon-bad"
                    : scanResult.kind === "unknown" ||
                        (scanFormatted && scanFormatted.errorLines.length > 0)
                      ? "notice-icon-warn"
                      : undefined
                }
              />
              <div
                className="settings-row-main"
                role={scanResult.kind === "done" ? "status" : "alert"}
              >
                {scanResult.kind === "done" ? (
                  <>
                    <p className="settings-row-title">{scanFormatted?.headline}</p>
                    {scanFormatted?.importNote && (
                      <p className="muted">{scanFormatted.importNote}</p>
                    )}
                    {scanFormatted && scanFormatted.errorLines.length > 0 && (
                      <ul className="maintenance-error-list">
                        {scanFormatted.errorLines.map((line, idx) => (
                          <li key={idx} className="tone-error">
                            {line}
                          </li>
                        ))}
                      </ul>
                    )}
                  </>
                ) : scanResult.kind === "unknown" ? (
                  <>
                    <p className="settings-row-title">不知道采集有没有完成</p>
                    <p className="muted">请求未收到完整回复，请稍后刷新查看最新对话与状态。</p>
                  </>
                ) : (
                  <>
                    <p className="settings-row-title tone-error">采集失败</p>
                    <p className="muted">{scanResult.message}</p>
                  </>
                )}
              </div>
            </div>
          )}
        </div>
      </div>

      {/* 永久删除入口说明（§20.5） */}
      <div className="settings-group">
        <h3 className="settings-group-title">永久删除</h3>
        <div className="settings-card">
          <div className="settings-row">
            <Icon name="delete" className="notice-icon-bad" />
            <div className="settings-row-main">
              <p className="muted">
                要永久删除记忆、消息、对话或整个项目，请前往「记忆」页（单条记忆底部操作栏，或按项目筛选后）或「对话」页（会话标题旁、每条消息的标题行）进入。
              </p>
            </div>
          </div>
        </div>
      </div>
    </div>
  );
}
