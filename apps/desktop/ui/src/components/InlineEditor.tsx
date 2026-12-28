import type {
  MemoryCategoryView,
  MemoryDetailView,
  MemoryStanceView,
  PendingReviewItemView,
} from "../bindings";
import { categoryLabel, formatLocalDateTime } from "../utils/format";
import { Icon } from "./Icon";

export interface MemoryEditDraft {
  title: string;
  body: string;
  category: MemoryCategoryView;
  stance: MemoryStanceView;
  reason: string;
  expectedVersion: string;
  expectedContentHash: string;
}

export interface SavedEditDraft {
  memoryId: string;
  draft: MemoryEditDraft;
  baseline: MemoryEditDraft;
  conflictLatest: MemoryDetailView | null;
  conflictPendingItem?: PendingReviewItemView | null;
  unknownOutcomeNotice?: boolean;
}

export function isDraftDirty(draft: MemoryEditDraft, baseline: MemoryEditDraft): boolean {
  return (
    draft.title !== baseline.title ||
    draft.body !== baseline.body ||
    draft.category !== baseline.category ||
    draft.stance !== baseline.stance ||
    draft.reason !== baseline.reason
  );
}

export const CONFLICT_LATEST_UNREADABLE = "暂时读不到最新版本，你的修改仍保留，请稍后再试。";

const CATEGORIES: readonly MemoryCategoryView[] = [
  "decision",
  "preference",
  "workflow",
  "lesson",
  "fact",
];

interface InlineEditorProps {
  draft: MemoryEditDraft;
  disabled: boolean;
  conflictLatest: MemoryDetailView | null;
  unknownOutcomeNotice?: boolean;
  onChange(next: MemoryEditDraft): void;
  onAdoptConflictBase(latest: MemoryDetailView): void;
}

export function InlineEditor({
  draft,
  disabled,
  conflictLatest,
  unknownOutcomeNotice = false,
  onChange,
  onAdoptConflictBase,
}: InlineEditorProps) {
  return (
    <div className="editor-form" aria-label="修改记忆内容">
      {unknownOutcomeNotice && (
        <div className="notice-card notice-warning" role="alert">
          <Icon name="warning" className="notice-icon-warn" />
          <div className="notice-body">
            <p className="notice-title">上次保存结果未知，可能已经保存</p>
            <p className="muted">
              你的草稿仍保留在下方。请先刷新核对最新内容，确认是否已保存后再决定是否继续提交或放弃。
            </p>
          </div>
        </div>
      )}

      {conflictLatest && (
        <div className="notice-card notice-warning" role="alert">
          <Icon name="warning" className="notice-icon-warn" />
          <div className="notice-body">
            <p className="notice-title">这条记忆刚刚更新了新版本，你的草稿已完整保留</p>
            <p className="muted bidi-isolate">
              最新版本标题：{conflictLatest.version.title}（
              {formatLocalDateTime(conflictLatest.version.recorded_at)}）
            </p>
            <p className="body-text bidi-isolate">{conflictLatest.version.body}</p>
            <div>
              <button
                type="button"
                className="btn"
                disabled={disabled}
                onClick={() => onAdoptConflictBase(conflictLatest)}
              >
                基于此最新版本继续提交我的修改
              </button>
            </div>
          </div>
        </div>
      )}

      <label className="editor-field">
        <span className="editor-label">标题</span>
        <input
          type="text"
          className="field"
          value={draft.title}
          disabled={disabled}
          onChange={(e) => onChange({ ...draft, title: e.target.value })}
        />
      </label>

      <label className="editor-field">
        <span className="editor-label">正文</span>
        <textarea
          className="field field-textarea"
          rows={5}
          value={draft.body}
          disabled={disabled}
          onChange={(e) => onChange({ ...draft, body: e.target.value })}
        />
      </label>

      <div className="editor-row-2">
        <label className="editor-field">
          <span className="editor-label">类别</span>
          <select
            className="field"
            value={draft.category}
            disabled={disabled}
            onChange={(e) =>
              onChange({ ...draft, category: e.target.value as MemoryCategoryView })
            }
          >
            {CATEGORIES.map((cat) => (
              <option key={cat} value={cat}>
                {categoryLabel(cat)}
              </option>
            ))}
          </select>
        </label>

        <label className="editor-field">
          <span className="editor-label">立场</span>
          <select
            className="field"
            value={draft.stance}
            disabled={disabled}
            onChange={(e) =>
              onChange({ ...draft, stance: e.target.value as MemoryStanceView })
            }
          >
            <option value="affirmed">采用</option>
            <option value="rejected">不要采用</option>
          </select>
        </label>
      </div>

      <label className="editor-field">
        <span className="editor-label">修改理由（选填）</span>
        <input
          type="text"
          className="field"
          value={draft.reason}
          disabled={disabled}
          placeholder="说明为什么这样改"
          onChange={(e) => onChange({ ...draft, reason: e.target.value })}
        />
      </label>
    </div>
  );
}
