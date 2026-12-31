import type { BatchApproveResultView, BatchDismissResultView } from "../bindings";
import { describeBatchDismissItemStatus, describeBatchItemStatus } from "../utils/outcomes";
import { Icon } from "./Icon";

export type BatchOperationResult =
  | { kind: "approve"; result: BatchApproveResultView }
  | { kind: "dismiss"; result: BatchDismissResultView };

interface BatchResultPanelProps {
  result: BatchOperationResult;
  titlesById: ReadonlyMap<string, string>;
  onClose(): void;
}

export function BatchResultPanel({ result, titlesById, onClose }: BatchResultPanelProps) {
  const isDismiss = result.kind === "dismiss";
  const entries = isDismiss
    ? result.result.results.map((entry) => ({
        memory_id: entry.memory_id,
        desc: describeBatchDismissItemStatus(entry.result),
        ok: entry.result.status === "dismissed",
      }))
    : result.result.results.map((entry) => ({
        memory_id: entry.memory_id,
        desc: describeBatchItemStatus(entry.result),
        ok: entry.result.status === "approved",
      }));

  const okCount = entries.filter((e) => e.ok).length;
  const totalCount = entries.length;
  const sectionLabel = isDismiss ? "批量驳回结果" : "批量批准结果";

  return (
    <section className="batch-results" aria-label={sectionLabel}>
      <div className="detail-section-header">
        <h3 className="detail-section-title">
          {sectionLabel}：共 {totalCount} 条，成功 {okCount} 条
        </h3>
        <button type="button" className="btn btn-subtle" onClick={onClose}>
          <Icon name="dismiss" size={16} />
          <span>关闭</span>
        </button>
      </div>

      {result.result.stopped_on_unknown && (
        <div className="notice-card notice-danger" role="alert">
          <Icon name="warning" className="notice-icon-bad" />
          <div className="notice-body">
            <p className="notice-title">中途遇到结果未知，已停止提交后续条目</p>
            <p className="muted">系统不会自动重试，请刷新并亲自核对每一条的状态。</p>
          </div>
        </div>
      )}

      <ul className="batch-result-list">
        {entries.map(({ memory_id, desc }) => {
          const title = titlesById.get(memory_id) ?? memory_id;
          const toneClass =
            desc.tone === "success"
              ? "tone-success"
              : desc.tone === "warning"
                ? "tone-warning"
                : "tone-error";
          return (
            <li key={memory_id} className="batch-result-item">
              <span className={toneClass}>{desc.label}</span>
              <span className="bidi-isolate">{title}</span>
              <span className="muted">{desc.detail}</span>
            </li>
          );
        })}
      </ul>
    </section>
  );
}
