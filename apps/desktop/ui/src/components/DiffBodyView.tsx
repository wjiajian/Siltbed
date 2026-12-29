import {
  Fragment,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
  type ClipboardEvent,
  type ReactNode,
} from "react";
import { computeLineDiff, type DiffLine } from "../utils/diff";
import { buildSideBySideBlocks, type SideBySideRow } from "../utils/sideBySideDiff";
import { MarkdownView } from "./MarkdownView";

export type DiffDisplayMode = "split" | "unified" | "full";

/** Minimum `.diff-card` width (px) required to display side-by-side columns (§15.3). */
export const SPLIT_DIFF_MIN_WIDTH = 640;

/**
 * Checks whether any non-compact `DiffBodyView` inside `container` has already settled to the
 * display mode required by its current measured card width (§15.5).
 *
 * Reads live DOM width and attributes directly without depending on parent/child effect ordering.
 * Environments where layout width cannot be measured (`width <= 0`, e.g. unmocked jsdom) count as
 * settled.
 */
export function isBodyDiffLayoutSettled(container: HTMLElement | null): boolean {
  if (!container) return true;
  const card = container.matches(".diff-card:not(.diff-card-compact)")
    ? container
    : container.querySelector<HTMLElement>(".diff-card:not(.diff-card-compact)");
  if (!card) return true;
  const width = card.getBoundingClientRect().width;
  if (!(width > 0)) return true;

  const renderedMode = card.getAttribute("data-diff-mode");
  const preferredMode = card.getAttribute("data-diff-preferred-mode");
  if (!renderedMode || !preferredMode) return true;

  const expectedNarrow = width < SPLIT_DIFF_MIN_WIDTH;
  const renderedNarrowAttr = card.getAttribute("data-diff-narrow");
  if (renderedNarrowAttr !== null && (renderedNarrowAttr === "true") !== expectedNarrow) {
    return false;
  }

  const expectedMode: DiffDisplayMode =
    preferredMode === "split" && expectedNarrow
      ? "unified"
      : (preferredMode as DiffDisplayMode);

  return renderedMode === expectedMode;
}

interface DiffBodyViewProps {
  oldBody: string;
  newBody: string;
  oldCaption?: string | null;
  /** Compact narrow layout for conversation memory cards (§14.4). */
  compact?: boolean;
  /** Optional controlled display mode (retained in memory across items, §15.3). */
  mode?: DiffDisplayMode;
  onModeChange?: (next: DiffDisplayMode) => void;
  /** Fired right after `effectiveMode` changes on commit so parents can re-check visibility (§15.5). */
  onLayoutSettled?: () => void;
}

function renderDiffLineCode(line: DiffLine): ReactNode {
  if (!line.segments || line.segments.length === 0) {
    return line.text;
  }

  return line.segments.map((seg, idx) => {
    if (seg.kind === "removed") {
      return (
        <del
          key={idx}
          className={seg.whitespace ? "diff-word-del diff-ws-mark" : "diff-word-del"}
        >
          {seg.text}
        </del>
      );
    }
    if (seg.kind === "added") {
      return (
        <ins
          key={idx}
          className={seg.whitespace ? "diff-word-add diff-ws-mark" : "diff-word-add"}
        >
          {seg.text}
        </ins>
      );
    }
    return <Fragment key={idx}>{seg.text}</Fragment>;
  });
}

function renderUnifiedRow(line: DiffLine, key: string): ReactNode {
  const rowClass =
    line.kind === "removed"
      ? "diff-row diff-row-del"
      : line.kind === "added"
        ? "diff-row diff-row-add"
        : "diff-row diff-row-same";

  const sign = line.kind === "removed" ? "-" : line.kind === "added" ? "+" : " ";
  const signClass =
    line.kind === "removed"
      ? "diff-sign diff-sign-del"
      : line.kind === "added"
        ? "diff-sign diff-sign-add"
        : "diff-sign";

  return (
    <div key={key} className={rowClass}>
      <span className="diff-ln diff-ln-old" aria-hidden="true">
        {line.oldLineNo ?? ""}
      </span>
      <span className="diff-ln diff-ln-new" aria-hidden="true">
        {line.newLineNo ?? ""}
      </span>
      <span className={signClass} aria-hidden="true">
        {sign}
      </span>
      <span className="diff-code bidi-isolate">
        {line.kind === "removed" && <span className="sr-only diff-sr-label">删除：</span>}
        {line.kind === "added" && <span className="sr-only diff-sr-label">新增：</span>}
        <span className="diff-code-text">{renderDiffLineCode(line)}</span>
      </span>
    </div>
  );
}

function renderSplitCell(
  line: DiffLine | null,
  side: "left" | "right",
  onSelectSide: (side: "left" | "right") => void,
): ReactNode {
  const sideClass = side === "left" ? "diff-sbs-cell-left" : "diff-sbs-cell-right";

  if (!line) {
    return (
      <div
        className={`diff-sbs-cell ${sideClass} diff-sbs-cell-empty`}
        aria-hidden="true"
        onMouseDown={() => onSelectSide(side)}
      >
        <span className="diff-ln" />
        <span className="diff-sign" />
        <span className="diff-code" />
      </div>
    );
  }

  const toneClass =
    line.kind === "removed"
      ? "diff-sbs-cell-del"
      : line.kind === "added"
        ? "diff-sbs-cell-add"
        : "diff-sbs-cell-same";
  const lineNo = side === "left" ? line.oldLineNo : line.newLineNo;
  const sign = line.kind === "removed" ? "-" : line.kind === "added" ? "+" : " ";
  const signClass =
    line.kind === "removed"
      ? "diff-sign diff-sign-del"
      : line.kind === "added"
        ? "diff-sign diff-sign-add"
        : "diff-sign";

  return (
    <div
      className={`diff-sbs-cell ${sideClass} ${toneClass}`}
      onMouseDown={() => onSelectSide(side)}
    >
      <span className="diff-ln" aria-hidden="true">
        {lineNo ?? ""}
      </span>
      <span className={signClass} aria-hidden="true">
        {sign}
      </span>
      <span className="diff-code bidi-isolate">
        {line.kind === "removed" && <span className="sr-only diff-sr-label">删除：</span>}
        {line.kind === "added" && <span className="sr-only diff-sr-label">新增：</span>}
        <span className="diff-code-text" data-sbs-code={side}>
          {renderDiffLineCode(line)}
        </span>
      </span>
    </div>
  );
}

function renderSplitRow(
  row: SideBySideRow,
  key: string,
  onSelectSide: (side: "left" | "right") => void,
): ReactNode {
  return (
    <div key={key} className="diff-sbs-row">
      {renderSplitCell(row.left, "left", onSelectSide)}
      {renderSplitCell(row.right, "right", onSelectSide)}
    </div>
  );
}

function extractColumnSelectionText(
  container: HTMLElement,
  side: "left" | "right",
): string | null {
  const sel = window.getSelection();
  if (!sel || sel.rangeCount === 0 || sel.isCollapsed) {
    return null;
  }
  const range = sel.getRangeAt(0);
  // A selection that reaches past the diff keeps the browser's own copy, so nothing is dropped.
  if (!container.contains(range.startContainer) || !container.contains(range.endContainer)) {
    return null;
  }

  const codeNodes = container.querySelectorAll<HTMLElement>(`[data-sbs-code="${side}"]`);
  const parts: string[] = [];

  for (const codeEl of codeNodes) {
    if (!range.intersectsNode(codeEl)) {
      continue;
    }
    const sub = document.createRange();
    sub.selectNodeContents(codeEl);
    if (range.compareBoundaryPoints(Range.START_TO_START, sub) > 0) {
      sub.setStart(range.startContainer, range.startOffset);
    }
    if (range.compareBoundaryPoints(Range.END_TO_END, sub) < 0) {
      sub.setEnd(range.endContainer, range.endOffset);
    }
    parts.push(sub.toString());
  }

  return parts.length > 0 ? parts.join("\n") : null;
}

export function DiffBodyView({
  oldBody,
  newBody,
  oldCaption,
  compact = false,
  mode: controlledMode,
  onModeChange,
  onLayoutSettled,
}: DiffBodyViewProps) {
  const diff = useMemo(() => computeLineDiff(oldBody, newBody), [oldBody, newBody]);
  const sbsBlocks = useMemo(() => buildSideBySideBlocks(diff.blocks), [diff.blocks]);

  const [internalMode, setInternalMode] = useState<DiffDisplayMode>(compact ? "unified" : "split");
  const [tooNarrowForSplit, setTooNarrowForSplit] = useState<boolean>(false);
  const [selectSide, setSelectSide] = useState<"left" | "right" | null>(null);
  const [fullRaw, setFullRaw] = useState<boolean>(false);
  const [expandedFolds, setExpandedFolds] = useState<ReadonlySet<string>>(() => new Set());

  const cardRef = useRef<HTMLDivElement | null>(null);
  const sbsBodyRef = useRef<HTMLDivElement | null>(null);

  const preferredMode: DiffDisplayMode = compact
    ? controlledMode === "full"
      ? "full"
      : internalMode === "full"
        ? "full"
        : "unified"
    : (controlledMode ?? internalMode);

  const updateMode = (next: DiffDisplayMode) => {
    if (controlledMode === undefined) {
      setInternalMode(next);
    }
    onModeChange?.(next);
  };

  useLayoutEffect(() => {
    if (compact) return;
    const el = cardRef.current;
    if (!el) return;

    // Same border-box width as `isBodyDiffLayoutSettled`; the observer's content box is 2px
    // narrower and only stands in where the box cannot be measured.
    const measure = (contentWidth = 0) => {
      const w = el.getBoundingClientRect().width || contentWidth;
      if (w > 0) {
        setTooNarrowForSplit(w < SPLIT_DIFF_MIN_WIDTH);
      }
    };

    measure();
    const onResize = () => measure();
    window.addEventListener("resize", onResize);
    if (typeof ResizeObserver === "undefined") {
      return () => window.removeEventListener("resize", onResize);
    }
    const ro = new ResizeObserver((entries) => {
      measure(entries[0]?.contentRect.width);
    });
    ro.observe(el);
    return () => {
      window.removeEventListener("resize", onResize);
      ro.disconnect();
    };
  }, [compact, diff.hasChanges]);

  const effectiveMode: DiffDisplayMode = compact
    ? preferredMode === "full"
      ? "full"
      : "unified"
    : preferredMode === "split" && tooNarrowForSplit
      ? "unified"
      : preferredMode;

  const prevLayoutRef = useRef<{ mode: DiffDisplayMode; narrow: boolean }>({
    mode: effectiveMode,
    narrow: tooNarrowForSplit,
  });
  useLayoutEffect(() => {
    if (
      prevLayoutRef.current.mode !== effectiveMode ||
      prevLayoutRef.current.narrow !== tooNarrowForSplit
    ) {
      prevLayoutRef.current = { mode: effectiveMode, narrow: tooNarrowForSplit };
      onLayoutSettled?.();
    }
  }, [effectiveMode, tooNarrowForSplit, onLayoutSettled]);

  const maxLineNo = useMemo(() => {
    let max = 0;
    for (const block of diff.blocks) {
      for (const line of block.lines) {
        if (line.oldLineNo !== null && line.oldLineNo > max) max = line.oldLineNo;
        if (line.newLineNo !== null && line.newLineNo > max) max = line.newLineNo;
      }
    }
    return max;
  }, [diff.blocks]);

  const foldIds = useMemo(
    () => diff.blocks.filter((b) => b.kind === "fold").map((b) => b.id),
    [diff.blocks],
  );
  const hasCollapsedFolds = foldIds.some((id) => !expandedFolds.has(id));

  const expandFold = (id: string) => {
    setExpandedFolds((prev) => {
      if (prev.has(id)) return prev;
      const next = new Set(prev);
      next.add(id);
      return next;
    });
  };

  const expandAllFolds = () => {
    setExpandedFolds(new Set(foldIds));
  };

  const collapseAllFolds = () => {
    setExpandedFolds(new Set());
  };

  const handleSplitCopy = (e: ClipboardEvent<HTMLDivElement>) => {
    if (!sbsBodyRef.current || !e.clipboardData) {
      return;
    }
    let activeSide = selectSide;
    if (!activeSide) {
      const anchor = window.getSelection()?.anchorNode;
      const anchorEl =
        anchor instanceof HTMLElement ? anchor : (anchor?.parentElement ?? null);
      if (anchorEl?.closest(".diff-sbs-cell-left")) {
        activeSide = "left";
      } else if (anchorEl?.closest(".diff-sbs-cell-right")) {
        activeSide = "right";
      }
    }
    if (!activeSide) {
      return;
    }
    const extracted = extractColumnSelectionText(sbsBodyRef.current, activeSide);
    if (extracted !== null) {
      e.clipboardData.setData("text/plain", extracted);
      e.preventDefault();
    }
  };

  if (!diff.hasChanges) {
    return (
      <div ref={cardRef} className="body-card">
        <div className="body-card-header">
          <div className="diff-summary-group">
            <span className="diff-summary">正文没有变化</span>
            {oldCaption && <span className="muted">· {oldCaption}</span>}
          </div>
          <div className="diff-toolbar-actions">
            <button
              type="button"
              className={fullRaw ? "btn btn-compact btn-selected" : "btn btn-compact"}
              aria-pressed={fullRaw}
              onClick={() => setFullRaw((prev) => !prev)}
            >
              原文
            </button>
          </div>
        </div>
        <MarkdownView content={newBody} raw={fullRaw} />
      </div>
    );
  }

  const splitBodyClasses = [
    "diff-body",
    "diff-sbs-body",
    maxLineNo >= 1000 ? "diff-body-wide" : "",
    selectSide === "left"
      ? "diff-sbs-select-left"
      : selectSide === "right"
        ? "diff-sbs-select-right"
        : "",
  ]
    .filter(Boolean)
    .join(" ");

  return (
    <div
      ref={cardRef}
      className={compact ? "diff-card diff-card-compact" : "diff-card"}
      data-diff-mode={effectiveMode}
      data-diff-preferred-mode={preferredMode}
      data-diff-narrow={tooNarrowForSplit ? "true" : "false"}
    >
      <div className="diff-toolbar">
        <div className="diff-summary-group">
          <span className="diff-summary">
            删 <span className="diff-stat-del">{diff.removedCount}</span> 行，增{" "}
            <span className="diff-stat-add">{diff.addedCount}</span> 行
          </span>
          {oldCaption && <span className="muted">· {oldCaption}</span>}
          {!compact && tooNarrowForSplit && (
            <span className="diff-narrow-hint muted">窗口太窄，已自动用上下对照</span>
          )}
        </div>

        <div className="diff-toolbar-actions">
          {effectiveMode !== "full" && foldIds.length > 0 && (
            <button
              type="button"
              className="btn btn-compact btn-subtle"
              onClick={hasCollapsedFolds ? expandAllFolds : collapseAllFolds}
            >
              {hasCollapsedFolds ? "全部展开" : "收起未改动行"}
            </button>
          )}

          {compact ? (
            <div className="diff-mode-group" role="group" aria-label="正文显示方式">
              <button
                type="button"
                className={
                  effectiveMode === "unified"
                    ? "btn btn-compact btn-selected"
                    : "btn btn-compact btn-subtle"
                }
                aria-pressed={effectiveMode === "unified"}
                onClick={() => updateMode("unified")}
              >
                改动
              </button>
              <button
                type="button"
                className={
                  effectiveMode === "full"
                    ? "btn btn-compact btn-selected"
                    : "btn btn-compact btn-subtle"
                }
                aria-pressed={effectiveMode === "full"}
                onClick={() => updateMode("full")}
              >
                改后全文
              </button>
            </div>
          ) : (
            <div className="diff-mode-group" role="group" aria-label="正文显示方式">
              <button
                type="button"
                className={
                  effectiveMode === "split"
                    ? "btn btn-compact btn-selected"
                    : "btn btn-compact btn-subtle"
                }
                aria-pressed={effectiveMode === "split"}
                disabled={tooNarrowForSplit}
                title={tooNarrowForSplit ? "窗口太窄，无法使用左右对照" : undefined}
                onClick={() => updateMode("split")}
              >
                左右对照
              </button>
              <button
                type="button"
                className={
                  effectiveMode === "unified"
                    ? "btn btn-compact btn-selected"
                    : "btn btn-compact btn-subtle"
                }
                aria-pressed={effectiveMode === "unified"}
                onClick={() => updateMode("unified")}
              >
                上下对照
              </button>
              <button
                type="button"
                className={
                  effectiveMode === "full"
                    ? "btn btn-compact btn-selected"
                    : "btn btn-compact btn-subtle"
                }
                aria-pressed={effectiveMode === "full"}
                onClick={() => updateMode("full")}
              >
                改后全文
              </button>
            </div>
          )}

          {effectiveMode === "full" && (
            <button
              type="button"
              className={fullRaw ? "btn btn-compact btn-selected" : "btn btn-compact"}
              aria-pressed={fullRaw}
              onClick={() => setFullRaw((prev) => !prev)}
            >
              原文
            </button>
          )}
        </div>
      </div>

      {effectiveMode === "split" ? (
        <div
          ref={sbsBodyRef}
          className={splitBodyClasses}
          role="region"
          aria-label="正文逐行对照"
          onCopy={handleSplitCopy}
        >
          <div className="diff-sbs-head" aria-hidden="true">
            <span className="diff-sbs-head-cell diff-sbs-head-left">改前</span>
            <span className="diff-sbs-head-cell diff-sbs-head-right">改后</span>
          </div>

          {sbsBlocks.map((block) => {
            if (block.kind === "fold" && !expandedFolds.has(block.id)) {
              return (
                <div key={block.id} className="diff-fold-row">
                  <button
                    type="button"
                    className="diff-fold-btn focus-inset"
                    onClick={() => expandFold(block.id)}
                  >
                    展开未改动的 {block.lines.length} 行
                  </button>
                </div>
              );
            }
            if (block.kind === "fold") {
              return (
                <Fragment key={block.id}>
                  {block.lines.map((line, idx) =>
                    renderSplitRow({ left: line, right: line }, `${block.id}-${idx}`, setSelectSide),
                  )}
                </Fragment>
              );
            }
            return (
              <Fragment key={block.id}>
                {block.rows.map((row, idx) =>
                  renderSplitRow(row, `${block.id}-${idx}`, setSelectSide),
                )}
              </Fragment>
            );
          })}
        </div>
      ) : effectiveMode === "unified" ? (
        <div
          className={maxLineNo >= 1000 ? "diff-body diff-body-wide" : "diff-body"}
          role="region"
          aria-label="正文逐行对照"
        >
          {diff.blocks.map((block) => {
            if (block.kind === "fold" && !expandedFolds.has(block.id)) {
              return (
                <div key={block.id} className="diff-fold-row">
                  <button
                    type="button"
                    className="diff-fold-btn focus-inset"
                    onClick={() => expandFold(block.id)}
                  >
                    展开未改动的 {block.lines.length} 行
                  </button>
                </div>
              );
            }
            return (
              <Fragment key={block.id}>
                {block.lines.map((line, idx) => renderUnifiedRow(line, `${block.id}-${idx}`))}
              </Fragment>
            );
          })}
        </div>
      ) : (
        <div className="diff-full-body">
          <MarkdownView content={newBody} raw={fullRaw} />
        </div>
      )}
    </div>
  );
}
