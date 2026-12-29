import type { AccessPolicyView, AgentAccessModeView } from "../../bindings";
import { Icon } from "../Icon";

interface SettingsAccessSectionProps {
  accessPolicy: AccessPolicyView | null;
  busy: boolean;
  refreshing: boolean;
  onUpdatePolicy(patch: {
    agent_mode: AgentAccessModeView | null;
    require_terminal: boolean | null;
  }): void;
  onRetry(): void;
}

interface TierSpec {
  id: AgentAccessModeView;
  name: string;
  capabilities: readonly { text: string; allowed: boolean }[];
}

const TIERS: readonly TierSpec[] = [
  {
    id: "full",
    name: "可读可写",
    capabilities: [
      { text: "搜索和读取记忆、对话", allowed: true },
      { text: "开始对话时自动带上记忆", allowed: true },
      { text: "提交新记忆", allowed: true },
      { text: "归档记忆", allowed: true },
    ],
  },
  {
    id: "write_only",
    name: "只能提交",
    capabilities: [
      { text: "搜索和读取记忆、对话", allowed: false },
      { text: "开始对话时自动带上记忆", allowed: false },
      { text: "提交新记忆，只进待审", allowed: true },
      { text: "归档记忆", allowed: false },
    ],
  },
  {
    id: "human_only",
    name: "仅人类可见",
    capabilities: [
      { text: "搜索和读取记忆、对话", allowed: false },
      { text: "开始对话时自动带上记忆", allowed: false },
      { text: "提交新记忆", allowed: false },
      { text: "归档记忆", allowed: false },
    ],
  },
];

export function SettingsAccessSection({
  accessPolicy,
  busy,
  refreshing,
  onUpdatePolicy,
  onRetry,
}: SettingsAccessSectionProps) {
  return (
    <div className="settings-section-stack">
      <div className="settings-section-head">
        <h2 className="settings-title">Agent 访问</h2>
        <p className="muted">决定 Claude Code、Codex 和 Antigravity 能不能用你的记忆。</p>
      </div>

      {!accessPolicy ? (
        <div className="settings-card">
          <div className="settings-row">
            <Icon name="warning" className="notice-icon-warn" />
            <div className="settings-row-main">
              <p className="settings-row-title">没有读到访问设置</p>
              <p className="muted">当前无法确认 Agent 权限档位，请重试读取。</p>
            </div>
            <button type="button" className="btn" disabled={refreshing} onClick={onRetry}>
              <Icon name="arrow_sync" size={16} />
              <span>{refreshing ? "正在读取…" : "重试"}</span>
            </button>
          </div>
        </div>
      ) : (
        <>
          <div className="tier-grid" role="group" aria-label="Agent 权限档位">
            {TIERS.map((tier) => {
              const selected = accessPolicy.agent_mode === tier.id;
              return (
                <button
                  key={tier.id}
                  type="button"
                  className={selected ? "tier-card tier-card-selected" : "tier-card"}
                  aria-pressed={selected}
                  disabled={busy}
                  onClick={() => {
                    if (!selected) {
                      onUpdatePolicy({ agent_mode: tier.id, require_terminal: null });
                    }
                  }}
                >
                  <span className="settings-radio-dot" aria-hidden="true" />
                  <span className="tier-card-title">{tier.name}</span>
                  <span className="tier-cap-list">
                    {tier.capabilities.map((cap) => (
                      <span
                        key={cap.text}
                        className={cap.allowed ? "tier-cap-item" : "tier-cap-item muted"}
                      >
                        <Icon
                          name={cap.allowed ? "checkmark" : "dismiss"}
                          size={20}
                          className="tier-cap-icon"
                        />
                        <span>{cap.text}</span>
                      </span>
                    ))}
                  </span>
                </button>
              );
            })}
          </div>

          <p className="muted settings-note">
            不管选哪一档，你自己都能查看和审批，对话也照常读取。收紧马上生效，放宽每次都要用触控
            ID。
          </p>

          <div className="settings-card">
            <div className="settings-row">
              <Icon name="eye" />
              <div className="settings-row-main">
                <p className="settings-row-title">看正文前先验证</p>
                <p className="muted">
                  打开客户端要先用触控 ID 才显示正文，命令行只能在终端里读取
                </p>
              </div>
              <button
                type="button"
                role="switch"
                className="settings-switch"
                aria-checked={accessPolicy.require_terminal}
                aria-label="看正文前先验证"
                disabled={busy}
                onClick={() =>
                  onUpdatePolicy({
                    agent_mode: null,
                    require_terminal: !accessPolicy.require_terminal,
                  })
                }
              >
                <span className="muted">{accessPolicy.require_terminal ? "开" : "关"}</span>
                <span className="settings-switch-track" aria-hidden="true" />
              </button>
            </div>
          </div>

          <div className="settings-info-note">
            <Icon name="info" />
            <p className="muted">
              这里挡得住误用和自动读取，挡不住能在本机运行命令、又存心绕过的 Agent。
            </p>
          </div>
        </>
      )}
    </div>
  );
}
