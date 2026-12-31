import { useRef } from "react";
import { useDialogFocus } from "../utils/dialogFocus";

interface ConfirmDialogProps {
  title: string;
  description: string;
  confirmLabel: string;
  cancelLabel?: string;
  reasonInput?: {
    label: string;
    value: string;
    placeholder?: string;
    onChange(value: string): void;
  };
  busy?: boolean;
  onConfirm(): void;
  onCancel(): void;
}

export function ConfirmDialog({
  title,
  description,
  confirmLabel,
  cancelLabel = "取消",
  reasonInput,
  busy = false,
  onConfirm,
  onCancel,
}: ConfirmDialogProps) {
  const dialogRef = useRef<HTMLDivElement | null>(null);
  const inputRef = useRef<HTMLInputElement | null>(null);
  const cancelBtnRef = useRef<HTMLButtonElement | null>(null);

  useDialogFocus({
    dialogRef,
    initialFocusRef: reasonInput ? inputRef : cancelBtnRef,
    busy,
    onClose: onCancel,
  });

  return (
    <div className="confirm-backdrop" role="presentation">
      <div
        ref={dialogRef}
        role="dialog"
        aria-modal="true"
        aria-labelledby="confirm-dialog-title"
        tabIndex={-1}
        className="flyout confirm-dialog"
      >
        <div className="confirm-body">
          <h2 id="confirm-dialog-title" className="center-state-title">
            {title}
          </h2>
          <p className="bidi-isolate">{description}</p>
          {reasonInput && (
            <label className="editor-field">
              <span className="editor-label">{reasonInput.label}</span>
              <input
                ref={inputRef}
                type="text"
                className="field"
                value={reasonInput.value}
                placeholder={reasonInput.placeholder}
                disabled={busy}
                onChange={(e) => reasonInput.onChange(e.target.value)}
              />
            </label>
          )}
        </div>
        <div className="confirm-actions">
          <button
            ref={cancelBtnRef}
            type="button"
            className="btn"
            disabled={busy}
            onClick={onCancel}
          >
            {cancelLabel}
          </button>
          <button
            type="button"
            className="btn btn-primary"
            disabled={busy}
            onClick={onConfirm}
          >
            {confirmLabel}
          </button>
        </div>
      </div>
    </div>
  );
}
