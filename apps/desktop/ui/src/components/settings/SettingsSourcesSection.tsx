import type { AppError, SourceStatusView, SourcesView } from "../../bindings";
import { formatCount, formatRelativeTime } from "../../utils/settingsFormat";
import { Icon } from "../Icon";

interface SettingsSourcesSectionProps {
  sources: SourcesView | null;
  loading: boolean;
  error: AppError | null;
  busy: boolean;
  onToggleEnabled(src: SourceStatusView): void;
  onPickDir(src: SourceStatusView): void;
  onResetDir(src: SourceStatusView): void;
  onRetry(): void;
}

function formatSourceStatusLine(src: SourceStatusView): string {
  const sessionsText = `${formatCount(src.sessions)} 个会话`;
  const timeText = src.last_ok_at !== null ? formatRelativeTime(src.last_ok_at) : null;
  const readSuffix =
    timeText === null
      ? "尚未读取"
      : /\d$/.test(timeText)
        ? `${timeText} 读取`
        : `${timeText}读取`;
  return src.enabled
    ? `${sessionsText}，${readSuffix}`
    : `${sessionsText}，已停止读取，旧对话仍然能搜`;
}

export function SettingsSourcesSection({
  sources,
  loading,
  error,
  busy,
  onToggleEnabled,
  onPickDir,
  onResetDir,
  onRetry,
}: SettingsSourcesSectionProps) {
  return (
    <div className="settings-section-stack">
      <div className="settings-section-head">
        <h2 className="settings-title">对话来源</h2>
        <p className="muted">
          从哪几家读对话。停用后，旧对话仍然能搜；重新启用时，会补上停用期间的对话。
        </p>
      </div>

      {error?.kind === "route_not_found" ? (
        <div className="settings-card">
          <div className="settings-row">
            <Icon name="warning" className="notice-icon-warn" />
            <div className="settings-row-main">
              <p className="settings-row-title">当前后台服务不支持管理对话来源</p>
              <p className="muted">
                请先在终端运行 silt setup 更新 silt，其他设置分区仍可正常使用。
              </p>
            </div>
            <button type="button" className="btn" onClick={onRetry}>
              重新检查
            </button>
          </div>
        </div>
      ) : error && !sources ? (
        <div className="settings-card">
          <div className="settings-row">
            <Icon name="warning" className="notice-icon-warn" />
            <div className="settings-row-main">
              <p className="settings-row-title">没有读到对话来源</p>
              <p className="muted">{error.message}</p>
            </div>
            <button type="button" className="btn" disabled={loading} onClick={onRetry}>
              <Icon name="arrow_sync" size={16} />
              <span>重试</span>
            </button>
          </div>
        </div>
      ) : loading && !sources ? (
        <div className="settings-card">
          <div className="settings-row">
            <p className="muted">正在读取对话来源…</p>
          </div>
        </div>
      ) : !sources || sources.sources.length === 0 ? (
        <div className="settings-card">
          <div className="settings-row">
            <Icon name="info" />
            <div className="settings-row-main">
              <p className="settings-row-title">暂无已登记的对话来源</p>
              <p className="muted">后台服务未返回可管理的对话来源。</p>
            </div>
          </div>
        </div>
      ) : (
        <>
          {error && (
            <div className="settings-warn-box" role="alert">
              <Icon name="warning" />
              <div className="settings-row-main">
                <p className="settings-row-title">刷新对话来源失败</p>
                <p>{error.message}</p>
              </div>
              <button type="button" className="btn" onClick={onRetry}>
                重试
              </button>
            </div>
          )}

          <div className="settings-card-list">
            {sources.sources.map((src) => (
              <div key={src.provider} className="settings-card">
                <div className="settings-row">
                  <Icon name="chat" />
                  <div className="settings-row-main">
                    <p className="settings-row-title bidi-isolate">{src.display_name}</p>
                    <p className="muted">{formatSourceStatusLine(src)}</p>
                    {!src.dir_exists && (
                      <p className="settings-inline-warn">
                        <Icon name="warning" size={16} className="notice-icon-warn" />
                        <span>目录不存在，目前无法读取新对话</span>
                      </p>
                    )}
                    {src.error_count > 0 && (
                      <p className="settings-inline-warn">
                        <Icon name="warning" size={16} className="notice-icon-warn" />
                        <span>
                          有 {formatCount(src.error_count)} 个文件读取出错，可在运行状态查看详情
                        </span>
                      </p>
                    )}
                  </div>
                  <button
                    type="button"
                    role="switch"
                    className="settings-switch"
                    aria-checked={src.enabled}
                    aria-label={`读取 ${src.display_name}`}
                    disabled={busy}
                    onClick={() => onToggleEnabled(src)}
                  >
                    <span className="muted">{src.enabled ? "读取" : "停用"}</span>
                    <span className="settings-switch-track" aria-hidden="true" />
                  </button>
                </div>

                <div className="settings-row settings-row-compact">
                  <Icon name="folder" />
                  <p className="mono settings-path-text bidi-isolate">
                    {src.root_dir ?? "未配置目录"}
                  </p>
                  <div className="settings-row-actions">
                    {!src.is_default_dir && (
                      <button
                        type="button"
                        className="btn btn-subtle"
                        disabled={busy}
                        onClick={() => onResetDir(src)}
                      >
                        恢复默认
                      </button>
                    )}
                    <button
                      type="button"
                      className="btn"
                      disabled={busy}
                      onClick={() => onPickDir(src)}
                    >
                      改目录…
                    </button>
                  </div>
                </div>
              </div>
            ))}
          </div>
        </>
      )}
    </div>
  );
}
