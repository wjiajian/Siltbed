import { Icon } from "./Icon";

interface PresenceGateViewProps {
  busy: boolean;
  errorMessage: string | null;
  onVerify(): void;
}

export function PresenceGateView({ busy, errorMessage, onVerify }: PresenceGateViewProps) {
  return (
    <section className="center-state" aria-label="需要验证后查看">
      <div className="center-state-card">
        <Icon name="shield_lock" size={44} />
        <h2 className="center-state-title">需要先验证身份才能查看内容</h2>
        <p className="muted">
          当前已开启「读取要在终端里」保护，验证通过前不会显示任何记忆标题、正文或对话原话。验证失效后会再次遮住。
        </p>
        {errorMessage && (
          <p className="tone-error" role="alert">
            {errorMessage}
          </p>
        )}
        <div className="center-state-actions">
          <button
            type="button"
            className="btn btn-primary btn-wide"
            disabled={busy}
            onClick={onVerify}
          >
            <Icon name="fingerprint" size={16} />
            <span>{busy ? "正在验证…" : "验证后查看"}</span>
          </button>
        </div>
      </div>
    </section>
  );
}
