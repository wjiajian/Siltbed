import { Icon } from "./Icon";

export interface ToastNotice {
  id: number;
  message: string;
  severity: "success" | "warning" | "error";
}

interface ToastBannerProps {
  toast: ToastNotice | null;
}

export function ToastBanner({ toast }: ToastBannerProps) {
  return (
    <div className="toast-container" aria-live="polite" aria-atomic="true">
      {toast && (
        <div className="flyout toast-pill" role="status">
          <Icon
            name={
              toast.severity === "success"
                ? "checkmark_circle"
                : toast.severity === "warning"
                  ? "warning"
                  : "error_circle"
            }
            size={20}
            className={
              toast.severity === "error"
                ? "notice-icon-bad"
                : toast.severity === "warning"
                  ? "notice-icon-warn"
                  : undefined
            }
          />
          <span className="bidi-isolate">{toast.message}</span>
        </div>
      )}
    </div>
  );
}

interface OutcomeUnknownBannerProps {
  message: string;
  onRefresh(): void;
  onDismiss(): void;
}

export function OutcomeUnknownBanner({
  message,
  onRefresh,
  onDismiss,
}: OutcomeUnknownBannerProps) {
  return (
    <div className="unknown-banner" role="alert">
      <Icon name="warning" className="notice-icon-bad" />
      <div className="notice-body">
        <p className="notice-title">不知道有没有成功</p>
        <p className="muted">{message}</p>
      </div>
      <button type="button" className="btn" onClick={onRefresh}>
        <Icon name="arrow_sync" size={16} />
        <span>刷新核对</span>
      </button>
      <button type="button" className="btn btn-subtle" onClick={onDismiss}>
        <span>知道了</span>
      </button>
    </div>
  );
}

interface ReconnectingBannerProps {
  busy: boolean;
  onRetryNow(): void;
}

export function ReconnectingBanner({ busy, onRetryNow }: ReconnectingBannerProps) {
  return (
    <div className="reconnect-banner" role="status" aria-live="polite">
      <Icon name="plug_disconnected" className="notice-icon-warn" />
      <div className="notice-body">
        <p className="notice-title">正在重新连接后台服务…</p>
        <p className="muted">
          当前页面内容和正在编辑的草稿已保留，系统每 15 秒自动重试连接，不会自动重发任何改动。
        </p>
      </div>
      <button type="button" className="btn" disabled={busy} onClick={onRetryNow}>
        <Icon name="arrow_sync" size={16} />
        <span>{busy ? "正在重试…" : "立即重试"}</span>
      </button>
    </div>
  );
}
