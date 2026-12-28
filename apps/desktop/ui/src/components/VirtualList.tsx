import { useLayoutEffect, useRef, type ReactNode } from "react";
import { useVirtualizer, type Rect } from "@tanstack/react-virtual";

const VIRTUALIZE_THRESHOLD = 40;

interface VirtualRowBoxProps {
  offset: number;
  index: number;
  measureElement: (el: HTMLDivElement | null) => void;
  children: ReactNode;
}

function VirtualRowBox({ offset, index, measureElement, children }: VirtualRowBoxProps) {
  const rowRef = useRef<HTMLDivElement | null>(null);

  useLayoutEffect(() => {
    const el = rowRef.current;
    if (el) {
      el.style.transform = `translateY(${offset}px)`;
    }
  }, [offset]);

  return (
    <div
      ref={(el) => {
        rowRef.current = el;
        measureElement(el);
      }}
      data-index={index}
      className="virtual-list-row"
    >
      {children}
    </div>
  );
}

interface VirtualListProps<T> {
  items: readonly T[];
  estimateSize: number;
  getKey(item: T, index: number): string;
  renderItem(item: T, index: number): ReactNode;
  ariaLabel?: string;
  footer?: ReactNode;
}

function observeScrollRect(
  el: HTMLDivElement,
  cb: (rect: Rect, sync: boolean) => void,
): (() => void) | void {
  const report = (sync: boolean) => {
    const rect = el.getBoundingClientRect();
    cb(
      {
        width: rect.width > 0 ? rect.width : 320,
        height: rect.height > 0 ? rect.height : 800,
      },
      sync,
    );
  };
  report(true);

  if (typeof ResizeObserver === "undefined") {
    return undefined;
  }
  const ro = new ResizeObserver(() => report(false));
  ro.observe(el);
  return () => ro.disconnect();
}

function VirtualizedBody<T>({
  items,
  estimateSize,
  getKey,
  renderItem,
  ariaLabel,
  footer,
}: VirtualListProps<T>) {
  const scrollRef = useRef<HTMLDivElement | null>(null);
  const innerRef = useRef<HTMLDivElement | null>(null);

  // eslint-disable-next-line react-hooks/incompatible-library
  const virtualizer = useVirtualizer({
    count: items.length,
    getScrollElement: () => scrollRef.current,
    estimateSize: () => estimateSize,
    overscan: 6,
    initialRect: { width: 320, height: 800 },
    observeElementRect: (instance, cb) => {
      const el = instance.scrollElement;
      if (!el) return undefined;
      return observeScrollRect(el, cb);
    },
    measureElement: (el) => {
      const h = el.getBoundingClientRect().height;
      return h > 0 ? h : estimateSize;
    },
  });

  const totalSize = virtualizer.getTotalSize();

  useLayoutEffect(() => {
    const el = innerRef.current;
    if (el) {
      el.style.height = `${totalSize}px`;
    }
  }, [totalSize]);

  const virtualItems = virtualizer.getVirtualItems();

  return (
    <div ref={scrollRef} className="list-scroll" aria-label={ariaLabel}>
      <div ref={innerRef} className="virtual-list-inner">
        {virtualItems.map((vRow) => {
          const item = items[vRow.index];
          if (item === undefined) {
            return null;
          }
          return (
            <VirtualRowBox
              key={getKey(item, vRow.index)}
              offset={vRow.start}
              index={vRow.index}
              measureElement={virtualizer.measureElement}
            >
              {renderItem(item, vRow.index)}
            </VirtualRowBox>
          );
        })}
      </div>
      {footer}
    </div>
  );
}

/**
 * Scrollable list backed by `@tanstack/react-virtual` for long lists (> 40 rows).
 * Applies container height and row `translateY` strictly via CSSOM refs (zero JSX `style`
 * attributes) so it stays 100% compatible with strict `style-src 'self'` CSP.
 */
export function VirtualList<T>(props: VirtualListProps<T>) {
  if (props.items.length <= VIRTUALIZE_THRESHOLD) {
    return (
      <div className="list-scroll" aria-label={props.ariaLabel}>
        {props.items.map((item, idx) => (
          <div key={props.getKey(item, idx)}>{props.renderItem(item, idx)}</div>
        ))}
        {props.footer}
      </div>
    );
  }
  return <VirtualizedBody {...props} />;
}
