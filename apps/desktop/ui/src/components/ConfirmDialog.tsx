import { useEffect, useRef } from "react";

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

const FOCUSABLE_SELECTOR =
  'button:not([disabled]), input:not([disabled]), textarea:not([disabled]), select:not([disabled]), a[href], [tabindex]:not([tabindex="-1"])';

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
  const onCancelRef = useRef(onCancel);
  const busyRef = useRef(busy);

  useEffect(() => {
    onCancelRef.current = onCancel;
  }, [onCancel]);

  useEffect(() => {
    busyRef.current = busy;
  }, [busy]);

  // Set focus ONCE on open, trap Tab inside dialog, handle Escape via latest ref,
  // and restore focus to the triggering control on close (Blocking #13).
  useEffect(() => {
    const previouslyFocused =
      document.activeElement instanceof HTMLElement ? document.activeElement : null;

    if (inputRef.current) {
      inputRef.current.focus();
    } else {
      cancelBtnRef.current?.focus();
    }

    const onKeyDown = (e: KeyboardEvent) => {
      if (e.key === "Escape") {
        if (!busyRef.current) {
          e.preventDefault();
          onCancelRef.current();
        }
        return;
      }

      if (e.key === "Tab") {
        const container = dialogRef.current;
        if (!container) return;
        const focusables = Array.from(
          container.querySelectorAll<HTMLElement>(FOCUSABLE_SELECTOR),
        );
        if (focusables.length === 0) {
          e.preventDefault();
          return;
        }
        const first = focusables[0]!;
        const last = focusables[focusables.length - 1]!;
        const active = document.activeElement;
        if (e.shiftKey) {
          if (active === first || !container.contains(active)) {
            e.preventDefault();
            last.focus();
          }
        } else if (active === last || !container.contains(active)) {
          e.preventDefault();
          first.focus();
        }
      }
    };

    window.addEventListener("keydown", onKeyDown);
    return () => {
      window.removeEventListener("keydown", onKeyDown);
      if (previouslyFocused && previouslyFocused.isConnected) {
        previouslyFocused.focus();
      }
    };
  }, []);

  return (
    <div className="confirm-backdrop" role="presentation">
      <div
        ref={dialogRef}
        role="dialog"
        aria-modal="true"
        aria-labelledby="confirm-dialog-title"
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
