import { useEffect, useRef, type RefObject } from "react";

export const DIALOG_FOCUSABLE_SELECTOR =
  'button:not([disabled]), input:not([disabled]), textarea:not([disabled]), select:not([disabled]), a[href], [tabindex]:not([tabindex="-1"])';

export const LIST_FALLBACK_SELECTORS: readonly string[] = [
  '.list-pane button.list-row[aria-current="true"]:not([disabled])',
  '.list-pane button.list-row:not([disabled])',
  '.list-pane select:not([disabled])',
  '.list-pane button:not([disabled])',
  '.main-area button:not([disabled])',
];

/**
 * Focuses the highest-priority fallback control in order (list row -> list filter -> workspace),
 * avoiding DOM-order traps where a header button appears before `.list-pane`.
 */
export function focusFallbackControl(
  selectors: readonly string[] = LIST_FALLBACK_SELECTORS,
): boolean {
  for (const sel of selectors) {
    const el = document.querySelector<HTMLElement>(sel);
    if (el && el.isConnected) {
      el.focus();
      return true;
    }
  }
  return false;
}

export interface UseDialogFocusOptions {
  dialogRef: RefObject<HTMLElement | null>;
  initialFocusRef?: RefObject<HTMLElement | null>;
  busy?: boolean;
  onClose(): void;
  /**
   * Ordered fallback selectors used when the previously focused trigger element has been removed
   * from the DOM (e.g., after the targeted memory/session/event was deleted, §20.6).
   */
  fallbackFocusSelectors?: readonly string[];
}

/**
 * Shared modal dialog focus trap, Escape-to-close, and focus restoration (§12.4, §20.6).
 *
 * Used by `ConfirmDialog`, `PurgeDialog`, and `UndoSessionDialog`.
 */
export function useDialogFocus({
  dialogRef,
  initialFocusRef,
  busy = false,
  onClose,
  fallbackFocusSelectors = LIST_FALLBACK_SELECTORS,
}: UseDialogFocusOptions): void {
  const onCloseRef = useRef(onClose);
  const busyRef = useRef(busy);
  const fallbackSelectorsRef = useRef(fallbackFocusSelectors);

  useEffect(() => {
    onCloseRef.current = onClose;
  }, [onClose]);

  useEffect(() => {
    busyRef.current = busy;
  }, [busy]);

  useEffect(() => {
    fallbackSelectorsRef.current = fallbackFocusSelectors;
  }, [fallbackFocusSelectors]);

  useEffect(() => {
    const previouslyFocused =
      document.activeElement instanceof HTMLElement ? document.activeElement : null;

    const focusInitial = () => {
      const preferred = initialFocusRef?.current;
      if (preferred && !preferred.hasAttribute("disabled")) {
        preferred.focus();
        return;
      }
      const container = dialogRef.current;
      if (!container) return;
      const firstFocusable = container.querySelector<HTMLElement>(DIALOG_FOCUSABLE_SELECTOR);
      if (firstFocusable) {
        firstFocusable.focus();
      } else {
        container.focus();
      }
    };

    focusInitial();

    const onKeyDown = (e: KeyboardEvent) => {
      if (e.key === "Escape") {
        if (!busyRef.current) {
          e.preventDefault();
          onCloseRef.current();
        }
        return;
      }

      if (e.key === "Tab") {
        const container = dialogRef.current;
        if (!container) return;
        const focusables = Array.from(
          container.querySelectorAll<HTMLElement>(DIALOG_FOCUSABLE_SELECTOR),
        );
        if (focusables.length === 0) {
          e.preventDefault();
          container.focus();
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
      if (
        previouslyFocused &&
        previouslyFocused.isConnected &&
        !previouslyFocused.hasAttribute("disabled")
      ) {
        previouslyFocused.focus();
        return;
      }
      focusFallbackControl(fallbackSelectorsRef.current);
    };
  }, [dialogRef, initialFocusRef]);
}
