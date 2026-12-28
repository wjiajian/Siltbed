import type { PresenceStatusView } from "../bindings";
import { formatRemainingPresence } from "../utils/format";
import type { AppPage } from "../utils/navigation";
import { Icon } from "./Icon";

export type { AppPage };

interface SidebarProps {
  activePage: AppPage;
  pendingCount: number;
  presence: PresenceStatusView;
  presenceBusy: boolean;
  navDisabled?: boolean;
  onSelectPage(page: AppPage): void;
  onPresenceAction(): void;
}

export function Sidebar({
  activePage,
  pendingCount,
  presence,
  presenceBusy,
  navDisabled = false,
  onSelectPage,
  onPresenceAction,
}: SidebarProps) {
  return (
    <nav className="acrylic sidebar" aria-label="主导航">
      <div className="sidebar-brand" data-tauri-drag-region>
        <span className="sidebar-brand-name" data-tauri-drag-region>
          Siltbed
        </span>
      </div>

      <button
        type="button"
        className="nav-item"
        disabled={navDisabled}
        aria-current={activePage === "review" ? "page" : undefined}
        onClick={() => onSelectPage("review")}
      >
        <Icon name="clipboard_checkmark" />
        <span className="nav-label">待审</span>
        {pendingCount > 0 && (
          <span className="count-badge" aria-label={`待审 ${pendingCount} 条`}>
            {pendingCount}
          </span>
        )}
      </button>

      <button
        type="button"
        className="nav-item"
        disabled={navDisabled}
        aria-current={activePage === "memories" ? "page" : undefined}
        onClick={() => onSelectPage("memories")}
      >
        <Icon name="book" />
        <span className="nav-label">记忆</span>
      </button>

      <button
        type="button"
        className="nav-item"
        disabled={navDisabled}
        aria-current={activePage === "conversations" ? "page" : undefined}
        onClick={() => onSelectPage("conversations")}
      >
        <Icon name="chat" />
        <span className="nav-label">对话</span>
      </button>

      <button
        type="button"
        className="nav-item"
        disabled={navDisabled}
        aria-current={activePage === "search" ? "page" : undefined}
        onClick={() => onSelectPage("search")}
      >
        <Icon name="search" />
        <span className="nav-label">搜索</span>
      </button>

      <div className="sidebar-spacer" />

      <button
        type="button"
        className="nav-item"
        disabled={navDisabled}
        aria-current={activePage === "settings" ? "page" : undefined}
        onClick={() => onSelectPage("settings")}
      >
        <Icon name="settings" />
        <span className="nav-label">设置</span>
      </button>

      <div className="sidebar-presence">
        <button
          type="button"
          className="nav-item presence-btn"
          disabled={presenceBusy}
          onClick={onPresenceAction}
          aria-label={presence.verified ? "已验证，点击手动结束验证" : "未验证，点击开始身份验证"}
        >
          <Icon name={presence.verified ? "shield_checkmark" : "fingerprint"} />
          <span className="presence-text">
            <span className="presence-title">{presence.verified ? "已验证" : "未验证"}</span>
            <span className="presence-sub">
              {presence.verified
                ? formatRemainingPresence(presence.remaining_ms)
                : "第一次改动时用触控 ID"}
            </span>
          </span>
        </button>
      </div>
    </nav>
  );
}
