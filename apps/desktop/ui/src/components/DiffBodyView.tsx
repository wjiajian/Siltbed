import { useMemo } from "react";
import { computeWordDiff } from "../utils/diff";

interface DiffBodyViewProps {
  oldBody: string;
  newBody: string;
  oldCaption?: string | null;
}

export function DiffBodyView({ oldBody, newBody, oldCaption }: DiffBodyViewProps) {
  const diff = useMemo(() => computeWordDiff(oldBody, newBody), [oldBody, newBody]);

  return (
    <div className="detail-section">
      {diff.tooLong && (
        <p className="muted">内容超过 4000 字，仅并排对照显示，不标出逐词差异。</p>
      )}
      <div className="diff-grid">
        <div className="body-card-muted">
          <h3 className="muted">现在生效的</h3>
          <p className="body-text body-text-old bidi-isolate">
            {diff.tooLong
              ? oldBody
              : diff.oldSegments.map((seg, idx) =>
                  seg.kind === "removed" ? (
                    <del key={idx} className="diff-del">
                      <span className="sr-only">删除：</span>
                      {seg.text}
                    </del>
                  ) : (
                    <span key={idx}>{seg.text}</span>
                  ),
                )}
          </p>
          {oldCaption && <p className="muted">{oldCaption}</p>}
        </div>

        <div className="body-card">
          <h3 className="muted">批准后改成</h3>
          <p className="body-text bidi-isolate">
            {diff.tooLong
              ? newBody
              : diff.newSegments.map((seg, idx) =>
                  seg.kind === "added" ? (
                    <ins key={idx} className="diff-add">
                      <span className="sr-only">新增：</span>
                      {seg.text}
                    </ins>
                  ) : (
                    <span key={idx}>{seg.text}</span>
                  ),
                )}
          </p>
        </div>
      </div>
    </div>
  );
}
