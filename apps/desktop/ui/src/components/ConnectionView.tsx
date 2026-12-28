import type { ConnectionStatusView } from "../bindings";
import { assertNever } from "../utils/error";
import { Icon } from "./Icon";

interface ConnectionViewProps {
  status: ConnectionStatusView;
  retrying: boolean;
  onRetry(): void;
}

export function ConnectionView({ status, retrying, onRetry }: ConnectionViewProps) {
  let title: string;
  let description: string;
  let hint: string | null;
  let iconName: "plug_disconnected" | "warning" | "error_circle";
  let retryLabel = "重新检查";

  switch (status.state) {
    case "not_installed":
      iconName = "plug_disconnected";
      title = "还没有安装 Siltbed 后台服务";
      description = "客户端需要连接本机的 Siltbed 后台服务，不会自动代为安装。";
      hint = "请在终端运行 silt setup 完成安装，然后回到这里重新检查。";
      break;
    case "daemon_unavailable":
      iconName = "plug_disconnected";
      title = "连不上后台服务";
      description = status.message ?? "暂时无法连接到本机 Siltbed 后台服务。";
      hint = "请确认后台服务未被系统限制，或稍后重试。";
      retryLabel = "重试连接";
      break;
    case "client_outdated":
      iconName = "warning";
      title = "客户端较旧，请更新客户端";
      description = `当前后台服务协议版本（v${status.daemon_rpc_version ?? "?"}）高于本客户端（v${status.client_rpc_version}）。`;
      hint = "请重新构建并替换新版 Siltbed 客户端后再打开。";
      break;
    case "daemon_outdated":
      iconName = "warning";
      title = "后台服务较旧，请先更新 silt";
      description = `后台服务协议版本（v${status.daemon_rpc_version ?? "?"}）低于本客户端（v${status.client_rpc_version}）。客户端不会擅自停掉正在运行的服务。`;
      hint = "请先在终端运行 silt setup 更新后台服务，再重新打开客户端。";
      break;
    case "connected":
      return null;
    default:
      return assertNever(status.state);
  }

  return (
    <section className="center-state" aria-label="连接状态">
      <div className="center-state-card">
        <Icon name={iconName} size={44} />
        <h2 className="center-state-title">{title}</h2>
        <p>{description}</p>
        {hint && <p className="muted">{hint}</p>}
        <p className="muted mono bidi-isolate">数据目录：{status.data_dir}</p>
        <div className="center-state-actions">
          <button
            type="button"
            className="btn btn-primary"
            disabled={retrying}
            onClick={onRetry}
          >
            <Icon name="arrow_sync" size={16} />
            <span>{retrying ? "正在检查…" : retryLabel}</span>
          </button>
        </div>
      </div>
    </section>
  );
}

interface RouteMissingViewProps {
  pageLabel: string;
  onRetry(): void;
}

export function RouteMissingView({ pageLabel, onRetry }: RouteMissingViewProps) {
  return (
    <section className="center-state" aria-label={`${pageLabel}需要更新后台服务`}>
      <div className="center-state-card">
        <Icon name="warning" size={44} />
        <h2 className="center-state-title">当前后台服务缺少「{pageLabel}」所需接口</h2>
        <p className="muted">
          请先在终端运行 silt setup 更新 silt，再重新尝试。其他页面仍可正常使用。
        </p>
        <div className="center-state-actions">
          <button type="button" className="btn btn-primary" onClick={onRetry}>
            <Icon name="arrow_sync" size={16} />
            <span>重新读取</span>
          </button>
        </div>
      </div>
    </section>
  );
}
