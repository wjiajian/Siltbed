import type { ThemePreference } from "../api/types";
import type { AccessPolicyView, ConnectionStatusView, DaemonStatusView } from "../bindings";
import { Icon } from "../components/Icon";
import { agentAccessModeLabel, formatLocalDateTime, providerLabel } from "../utils/format";

interface SettingsPageProps {
  themePreference: ThemePreference;
  themeBusy: boolean;
  connectionStatus: ConnectionStatusView;
  daemonStatus: DaemonStatusView | null;
  accessPolicy: AccessPolicyView | null;
  refreshing: boolean;
  onChangeTheme(pref: ThemePreference): void;
  onRefreshStatus(): void;
}

const THEME_OPTIONS: readonly { id: ThemePreference; label: string }[] = [
  { id: "system", label: "跟随系统" },
  { id: "light", label: "浅色" },
  { id: "dark", label: "深色" },
];

export function SettingsPage({
  themePreference,
  themeBusy,
  connectionStatus,
  daemonStatus,
  accessPolicy,
  refreshing,
  onChangeTheme,
  onRefreshStatus,
}: SettingsPageProps) {
  const issueTotal =
    (daemonStatus?.source_errors.length ?? 0) + (daemonStatus?.issues.length ?? 0);

  return (
    <section className="settings-scroll" aria-label="设置">
      <div className="settings-content">
        <h2 className="settings-title">设置</h2>

        <div className="settings-group">
          <h3 className="detail-section-title">外观</h3>
          <div className="settings-card">
            <div className="settings-row">
              <Icon name="weather_moon" />
              <div className="settings-row-main">
                <p className="settings-row-title">主题</p>
                <p className="muted">默认跟随系统，手动选择后会保存并在下次打开时沿用</p>
              </div>
              <div className="theme-segmented" role="group" aria-label="选择主题">
                {THEME_OPTIONS.map((opt) => {
                  const active = themePreference === opt.id;
                  return (
                    <button
                      key={opt.id}
                      type="button"
                      className={active ? "btn btn-selected" : "btn"}
                      aria-pressed={active}
                      disabled={themeBusy}
                      onClick={() => onChangeTheme(opt.id)}
                    >
                      {opt.label}
                    </button>
                  );
                })}
              </div>
            </div>
          </div>
        </div>

        <div className="settings-group">
          <div className="detail-section-header">
            <h3 className="detail-section-title">运行状态</h3>
            <button
              type="button"
              className="btn"
              disabled={refreshing}
              onClick={onRefreshStatus}
            >
              <Icon name="arrow_sync" size={16} />
              <span>{refreshing ? "正在刷新…" : "刷新状态"}</span>
            </button>
          </div>

          <div className="settings-card">
            <div className="settings-row">
              <Icon
                name={
                  !daemonStatus || daemonStatus.writes_halted_reason || issueTotal > 0
                    ? "warning"
                    : "checkmark_circle"
                }
                className={
                  !daemonStatus || daemonStatus.writes_halted_reason || issueTotal > 0
                    ? "notice-icon-warn"
                    : undefined
                }
              />
              <div className="settings-row-main">
                <p className="settings-row-title">后台服务</p>
                <p className="muted">
                  {daemonStatus
                    ? `版本 ${daemonStatus.version} · 协议 v${daemonStatus.rpc_version} · 进程 ${daemonStatus.pid}`
                    : "没有读到后台服务状态，无法判断"}
                </p>
              </div>
              <span className="muted">
                {connectionStatus.store_schema_version !== null
                  ? `库结构 v${connectionStatus.store_schema_version}`
                  : `客户端 ${connectionStatus.client_version}`}
              </span>
            </div>

            <div className="settings-row">
              <Icon name={daemonStatus?.index_ready ? "checkmark_circle" : "info"} />
              <div className="settings-row-main">
                <p className="settings-row-title">搜索索引</p>
                <p className="muted">
                  {daemonStatus
                    ? daemonStatus.index_ready
                      ? daemonStatus.index_lag && daemonStatus.index_lag > 0
                        ? `已就绪，正在追赶最近 ${daemonStatus.index_lag} 条变更`
                        : "已就绪，已追平最新记录"
                      : "正在准备索引"
                    : "没有读到后台服务状态，无法判断"}
                </p>
              </div>
              {daemonStatus && (
                <span className="muted">
                  序号 {daemonStatus.latest_seq} / 已核验 {daemonStatus.verified_seq}
                </span>
              )}
            </div>

            <div className="settings-row">
              <Icon name="book" />
              <div className="settings-row-main">
                <p className="settings-row-title">数据目录</p>
                <p className="muted mono bidi-isolate">{connectionStatus.data_dir}</p>
              </div>
              <span className="muted">
                {connectionStatus.is_default_dir ? "默认目录" : "由 SILTBED_HOME 指定"}
              </span>
            </div>

            {accessPolicy && (
              <div className="settings-row">
                <Icon name="shield_checkmark" />
                <div className="settings-row-main">
                  <p className="settings-row-title">当前访问保护</p>
                  <p className="muted">
                    Agent 权限：{agentAccessModeLabel(accessPolicy.agent_mode)} ·
                    读取前验证：{accessPolicy.require_terminal ? "已开启" : "未开启"}
                  </p>
                </div>
              </div>
            )}

            {daemonStatus && (
              <div className="status-kv-grid" aria-label="数据统计">
                <div className="status-kv">
                  <span className="muted">对话来源</span>
                  <span className="status-kv-val">{daemonStatus.sources}</span>
                </div>
                <div className="status-kv">
                  <span className="muted">会话数</span>
                  <span className="status-kv-val">{daemonStatus.sessions}</span>
                </div>
                <div className="status-kv">
                  <span className="muted">消息数</span>
                  <span className="status-kv-val">{daemonStatus.events}</span>
                </div>
                <div className="status-kv">
                  <span className="muted">生效记忆</span>
                  <span className="status-kv-val">{daemonStatus.active_memories}</span>
                </div>
                <div className="status-kv">
                  <span className="muted">待审条数</span>
                  <span className="status-kv-val">{daemonStatus.pending_reviews}</span>
                </div>
              </div>
            )}
          </div>
        </div>

        <div className="settings-group">
          <h3 className="detail-section-title">待处理的错误</h3>
          <div className="settings-card">
            {daemonStatus?.writes_halted_reason && (
              <div className="settings-row">
                <Icon name="error_circle" className="notice-icon-bad" />
                <div className="settings-row-main">
                  <p className="settings-row-title">写入已暂停</p>
                  <p className="muted bidi-isolate">{daemonStatus.writes_halted_reason}</p>
                </div>
              </div>
            )}

            {daemonStatus?.purge_cleanup_pending && (
              <div className="settings-row">
                <Icon name="warning" className="notice-icon-warn" />
                <div className="settings-row-main">
                  <p className="settings-row-title">有尚未完成的永久删除清理</p>
                  <p className="muted">请在终端运行 silt doctor 检查清理进度。</p>
                </div>
              </div>
            )}

            {daemonStatus &&
              daemonStatus.source_errors.map((err, idx) => (
                <div key={`${err.provider}-${err.error_code}-${idx}`} className="settings-row">
                  <Icon name="warning" className="notice-icon-warn" />
                  <div className="settings-row-main">
                    <p className="settings-row-title">
                      {providerLabel(err.provider)} 采集遇到问题
                    </p>
                    <p className="muted">
                      错误码：{err.error_code}
                      {err.backoff_until_ms
                        ? ` · 下次重试：${formatLocalDateTime(err.backoff_until_ms)}`
                        : ""}
                    </p>
                  </div>
                </div>
              ))}

            {daemonStatus &&
              daemonStatus.issues.map((issue, idx) => (
                <div key={`${issue.code}-${idx}`} className="settings-row">
                  <Icon name="warning" className="notice-icon-warn" />
                  <div className="settings-row-main">
                    <p className="settings-row-title">存储检查提示</p>
                    <p className="muted">
                      {issue.code}（{issue.count} 项）
                    </p>
                  </div>
                </div>
              ))}

            {!daemonStatus ? (
              <div className="settings-row">
                <Icon name="warning" className="notice-icon-warn" />
                <div className="settings-row-main">
                  <p className="settings-row-title">没有读到后台服务状态，无法判断</p>
                  <p className="muted">请点击上方「刷新状态」重试，或稍后再查看。</p>
                </div>
              </div>
            ) : (
              !daemonStatus.writes_halted_reason &&
              !daemonStatus.purge_cleanup_pending &&
              issueTotal === 0 && (
                <div className="settings-row">
                  <Icon name="checkmark_circle" />
                  <div className="settings-row-main">
                    <p className="settings-row-title">没有待处理的错误</p>
                    <p className="muted">后台服务、索引与采集均正常。</p>
                  </div>
                </div>
              )
            )}
          </div>
        </div>
      </div>
    </section>
  );
}
