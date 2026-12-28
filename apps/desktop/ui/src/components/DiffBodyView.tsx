import { Fragment, useMemo, useState, type ReactNode } from "react";
import { computeLineDiff, type DiffLine } from "../utils/diff";
import { MarkdownView } from "./MarkdownView";

interface DiffBodyViewProps {
  oldBody: string;
  newBody: string;
  oldCaption?: string | null;
  /** Compact narrow layout for conversation memory cards (§14.4). */
  compact?: boolean;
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

function renderDiffRow(line: DiffLine, key: string): ReactNode {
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
        {line.kind === "removed" && <span className="sr-only">删除：</span>}
        {line.kind === "added" && <span className="sr-only">新增：</span>}
        {renderDiffLineCode(line)}
      </span>
    </div>
  );
}

export function DiffBodyView({
  oldBody,
  newBody,
  oldCaption,
  compact = false,
}: DiffBodyViewProps) {
  const diff = useMemo(() => computeLineDiff(oldBody, newBody), [oldBody, newBody]);
  const [mode, setMode] = useState<"diff" | "full">("diff");
  const [fullRaw, setFullRaw] = useState<boolean>(false);
  const [expandedFolds, setExpandedFolds] = useState<ReadonlySet<string>>(() => new Set());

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

  if (!diff.hasChanges) {
    return (
      <div className="body-card">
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

  return (
    <div className={compact ? "diff-card diff-card-compact" : "diff-card"}>
      <div className="diff-toolbar">
        <div className="diff-summary-group">
          <span className="diff-summary">
            删 <span className="diff-stat-del">{diff.removedCount}</span> 行，增{" "}
            <span className="diff-stat-add">{diff.addedCount}</span> 行
          </span>
          {oldCaption && <span className="muted">· {oldCaption}</span>}
        </div>

        <div className="diff-toolbar-actions">
          {mode === "diff" && foldIds.length > 0 && (
            <button
              type="button"
              className="btn btn-compact btn-subtle"
              onClick={hasCollapsedFolds ? expandAllFolds : collapseAllFolds}
            >
              {hasCollapsedFolds ? "全部展开" : "收起未改动行"}
            </button>
          )}

          <div className="diff-mode-group" role="group" aria-label="正文显示方式">
            <button
              type="button"
              className={
                mode === "diff" ? "btn btn-compact btn-selected" : "btn btn-compact btn-subtle"
              }
              aria-pressed={mode === "diff"}
              onClick={() => setMode("diff")}
            >
              改动
            </button>
            <button
              type="button"
              className={
                mode === "full" ? "btn btn-compact btn-selected" : "btn btn-compact btn-subtle"
              }
              aria-pressed={mode === "full"}
              onClick={() => setMode("full")}
            >
              改后全文
            </button>
          </div>

          {mode === "full" && (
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

      {mode === "diff" ? (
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
                {block.lines.map((line, idx) => renderDiffRow(line, `${block.id}-${idx}`))}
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
