import type { BatchApproveResultView } from "../bindings";
import { describeBatchItemStatus } from "../utils/outcomes";
import { Icon } from "./Icon";

interface BatchResultPanelProps {
  result: BatchApproveResultView;
  titlesById: ReadonlyMap<string, string>;
  onClose(): void;
}

export function BatchResultPanel({ result, titlesById, onClose }: BatchResultPanelProps) {
  const approvedCount = result.results.filter((r) => r.result.status === "approved").length;
  const totalCount = result.results.length;

  return (
    <section className="batch-results" aria-label="批量批准结果">
      <div className="detail-section-header">
        <h3 className="detail-section-title">
          批量批准结果：共 {totalCount} 条，成功 {approvedCount} 条
        </h3>
        <button type="button" className="btn btn-subtle" onClick={onClose}>
          <Icon name="dismiss" size={16} />
          <span>关闭</span>
        </button>
      </div>

      {result.stopped_on_unknown && (
        <div className="notice-card notice-danger" role="alert">
          <Icon name="warning" className="notice-icon-bad" />
          <div className="notice-body">
            <p className="notice-title">中途遇到结果未知，已停止提交后续条目</p>
            <p className="muted">系统不会自动重试，请刷新并亲自核对每一条的状态。</p>
          </div>
        </div>
      )}

      <ul className="batch-result-list">
        {result.results.map((entry) => {
          const desc = describeBatchItemStatus(entry.result);
          const title = titlesById.get(entry.memory_id) ?? entry.memory_id;
          const toneClass =
            desc.tone === "success"
              ? "tone-success"
              : desc.tone === "warning"
                ? "tone-warning"
                : "tone-error";
          return (
            <li key={entry.memory_id} className="batch-result-item">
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
