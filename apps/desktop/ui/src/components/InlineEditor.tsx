import { useLayoutEffect, useRef, type RefObject } from "react";
import type {
  EvidenceBriefView,
  EvidenceSummaryView,
  MemoryCategoryView,
  MemoryDetailView,
  MemoryStanceView,
  PendingReviewItemView,
} from "../bindings";
import { categoryLabel, formatLocalDateTime, sourceStateLabel } from "../utils/format";
import { resolveDisplayedVersion } from "../utils/pendingView";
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
  /** Owning conversation session ID when editing inside ConversationsPage (A4). */
  sessionId?: string | null;
  /** Monotonic per-edit-session counter so editor "seen" clears on rebase / restart (Blocking #1c). */
  editSessionId?: number;
  draft: MemoryEditDraft;
  baseline: MemoryEditDraft;
  /** Full user-verified pending snapshot when editing started or rebased (Round 5 Rule 2). */
  basePending?: PendingReviewItemView | null;
  conflictLatest: MemoryDetailView | null;
  conflictPendingItem?: PendingReviewItemView | null;
  unknownOutcomeNotice?: boolean;
}

let editSessionSeq = 1;

export function nextEditSessionId(): number {
  return editSessionSeq++;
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

const SHORT_TEXTAREA_LINES = 5;
const SHORT_TEXTAREA_CHARS = 180;

/**
 * Unified check for whether the user has seen the end of the body inside the inline editor
 * textarea (Blocking #1b + NB #2):
 * 1. Inner scroll check: the textarea either fits without vertical overflow OR has been scrolled
 *    to its bottom (`scrollTop + clientHeight >= scrollHeight - 4`). In unmocked jsdom (0x0),
 *    only short bodies (<= 5 lines and <= 180 chars) count as fitting without scroll.
 * 2. Outer viewport check: when inside a scroll container, the textarea's bottom edge must enter
 *    the visible viewport above any floating bottom dock.
 */
export function checkTextareaBodyEndVisible(
  textarea: HTMLTextAreaElement,
  scroller: HTMLElement | null,
  dockEl: HTMLElement | null,
): boolean {
  const hasMetrics = textarea.scrollHeight > 0 || textarea.clientHeight > 0;
  if (hasMetrics) {
    const fitsWithoutScroll = textarea.scrollHeight <= textarea.clientHeight + 4;
    const scrolledToBottom =
      textarea.scrollTop + textarea.clientHeight >= textarea.scrollHeight - 4;
    if (!fitsWithoutScroll && !scrolledToBottom) {
      return false;
    }
  } else {
    const value = textarea.value;
    const lineCount = value.split(/\r?\n/).length;
    const charCount = Array.from(value).length;
    if (lineCount > SHORT_TEXTAREA_LINES || charCount > SHORT_TEXTAREA_CHARS) {
      return false;
    }
  }

  if (!scroller) {
    return true;
  }

  const rootRect = scroller.getBoundingClientRect();
  if (rootRect.height > 0) {
    const dockRect = dockEl?.getBoundingClientRect();
    const effectiveBottom =
      dockRect && dockRect.height > 0 ? Math.min(rootRect.bottom, dockRect.top) : rootRect.bottom;

    const taRect = textarea.getBoundingClientRect();
    const editorFormRect = textarea.closest(".editor-form")?.getBoundingClientRect() ?? null;
    const cardEditorRect = textarea.closest(".conv-card-editor")?.getBoundingClientRect() ?? null;
    const measuredRect =
      taRect.height > 0
        ? taRect
        : editorFormRect && editorFormRect.height > 0
          ? editorFormRect
          : cardEditorRect && cardEditorRect.height > 0
            ? cardEditorRect
            : null;

    if (measuredRect) {
      return (
        measuredRect.bottom >= rootRect.top + 4 && measuredRect.bottom <= effectiveBottom + 4
      );
    }

    // Unmocked jsdom element inside a mocked scroll container: ensure not hidden by CSS.
    if (typeof window !== "undefined" && typeof window.getComputedStyle === "function") {
      const style = window.getComputedStyle(textarea);
      if (style.display === "none" || style.visibility === "hidden") {
        return false;
      }
    }
    if (scroller.scrollHeight > scroller.clientHeight) {
      return scroller.scrollTop + scroller.clientHeight >= scroller.scrollHeight - 4;
    }
    return true;
  }

  if (scroller.scrollHeight > scroller.clientHeight) {
    return scroller.scrollTop + scroller.clientHeight >= scroller.scrollHeight - 4;
  }
  return true;
}

function evidenceDiffersFromBase(
  latest: readonly EvidenceBriefView[],
  base: readonly EvidenceSummaryView[] | null,
): boolean {
  if (!base) return false;
  if (latest.length !== base.length) return true;
  for (let i = 0; i < latest.length; i++) {
    const a = latest[i]!;
    const b = base[i]!;
    if (
      a.ord !== b.ord ||
      a.quote !== b.quote ||
      a.event_id !== b.event_id ||
      a.source_state !== b.source_state ||
      a.hidden_chars !== b.hidden_chars
    ) {
      return true;
    }
  }
  return false;
}

function formatOptionalLimitTime(ts: number | null): string {
  return ts !== null ? formatLocalDateTime(ts) : "不限";
}

function stanceText(stance: MemoryStanceView): string {
  return stance === "rejected" ? "不要采用" : "采用";
}

const CATEGORIES: readonly MemoryCategoryView[] = [
  "decision",
  "preference",
  "workflow",
  "lesson",
  "fact",
];

interface InlineEditorProps {
  draft: MemoryEditDraft;
  baseline?: MemoryEditDraft;
  /** User-verified base proposal used to mark changed conflict fields (Round 4 Blocker #3). */
  basePending?: PendingReviewItemView | null;
  disabled: boolean;
  adoptDisabled?: boolean;
  conflictLatest: MemoryDetailView | null;
  conflictPendingItem?: PendingReviewItemView | null;
  unknownOutcomeNotice?: boolean;
  rebaseLoading?: boolean;
  rebaseError?: string | null;
  onRetryRebase?(): void;
  scrollContainerRef?: RefObject<HTMLDivElement | null>;
  dockRef?: RefObject<HTMLDivElement | null>;
  canRecordSeen?: boolean;
  positionSettleTick?: number;
  seenKey?: string;
  onBodyEndSeen?(): void;
  onChange(next: MemoryEditDraft): void;
  onAdoptConflictBase(latest: MemoryDetailView): void;
}

export function InlineEditor({
  draft,
  baseline,
  basePending = null,
  disabled,
  adoptDisabled = false,
  conflictLatest,
  conflictPendingItem = null,
  unknownOutcomeNotice = false,
  rebaseLoading = false,
  rebaseError = null,
  onRetryRebase,
  scrollContainerRef,
  dockRef,
  canRecordSeen = true,
  positionSettleTick = 0,
  seenKey,
  onBodyEndSeen,
  onChange,
  onAdoptConflictBase,
}: InlineEditorProps) {
  const bodyTextareaRef = useRef<HTMLTextAreaElement | null>(null);

  // Blocking #1b / #1c: Shared textarea bottom-seen observer for both PendingReviews & Conversations.
  useLayoutEffect(() => {
    if (!onBodyEndSeen || !canRecordSeen) {
      return;
    }
    const ta = bodyTextareaRef.current;
    if (!ta) {
      return;
    }
    const root =
      scrollContainerRef?.current ??
      (ta.closest(".conv-scroll, .detail-scroll") as HTMLElement | null);
    const getDockEl = () =>
      dockRef?.current ??
      (root?.parentElement?.querySelector(".conv-dock") as HTMLElement | null) ??
      null;

    const checkNow = () => {
      if (checkTextareaBodyEndVisible(ta, root, getDockEl())) {
        onBodyEndSeen();
      }
    };

    checkNow();
    ta.addEventListener("scroll", checkNow, { passive: true });
    root?.addEventListener("scroll", checkNow, { passive: true });
    window.addEventListener("resize", checkNow);

    let observer: IntersectionObserver | null = null;
    if (root && typeof IntersectionObserver !== "undefined") {
      observer = new IntersectionObserver(
        () => {
          checkNow();
        },
        { root, threshold: [0, 0.1, 1] },
      );
      observer.observe(ta);
    }

    let ro: ResizeObserver | null = null;
    const dockEl = getDockEl();
    if (typeof ResizeObserver !== "undefined") {
      ro = new ResizeObserver(checkNow);
      ro.observe(ta);
      if (dockEl) {
        ro.observe(dockEl);
      }
    }

    return () => {
      ta.removeEventListener("scroll", checkNow);
      root?.removeEventListener("scroll", checkNow);
      window.removeEventListener("resize", checkNow);
      observer?.disconnect();
      ro?.disconnect();
    };
  }, [
    canRecordSeen,
    dockRef,
    draft.body,
    onBodyEndSeen,
    positionSettleTick,
    scrollContainerRef,
    seenKey,
  ]);

  // Round 4 Blocker #3: Compute complete conflict metadata + per-field changed indicators
  // against the user's verified base (shared by both ConversationsPage and PendingReviewsPage).
  const conflictComparison = (() => {
    if (!conflictLatest) return null;
    const baseDv = basePending ? resolveDisplayedVersion(basePending) : null;
    const v = conflictLatest.version;
    const latestSupersedeId =
      conflictLatest.pending_supersede?.memory_id ??
      conflictPendingItem?.pending_supersede?.memory_id ??
      conflictPendingItem?.head_supersedes_memory_id ??
      null;
    const latestArchive =
      conflictLatest.pending_archive_proposal ?? conflictPendingItem?.pending_archive_proposal ?? null;
    const baseSupersedeId = basePending
      ? (basePending.pending_supersede?.memory_id ?? basePending.head_supersedes_memory_id)
      : undefined;
    const baseArchive = basePending ? basePending.pending_archive_proposal : undefined;

    const titleChanged =
      (baseDv?.title ?? baseline?.title ?? v.title) !== v.title;
    const bodyChanged =
      (baseDv?.body ?? baseline?.body ?? v.body) !== v.body;
    const categoryOrStanceChanged =
      (baseDv?.category ?? baseline?.category ?? v.category) !== v.category ||
      (baseDv?.stance ?? baseline?.stance ?? v.stance) !== v.stance;
    const reasonChanged = baseDv !== null && baseDv.reason !== v.reason;
    const validityChanged =
      baseDv !== null &&
      (baseDv.validFrom !== v.valid_from ||
        baseDv.validTo !== v.valid_to ||
        baseDv.expiresAt !== v.expires_at);
    const evidenceChanged = evidenceDiffersFromBase(v.evidence, baseDv?.evidence ?? null);
    const supersedeChanged =
      baseSupersedeId !== undefined && baseSupersedeId !== latestSupersedeId;
    const archiveChanged =
      baseArchive !== undefined &&
      ((baseArchive?.review_id ?? null) !== (latestArchive?.review_id ?? null) ||
        (baseArchive?.reason ?? null) !== (latestArchive?.reason ?? null));
    const hasHiddenChars = Boolean(
      conflictLatest.hidden_chars ||
        v.hidden_chars ||
        conflictPendingItem?.hidden_chars ||
        v.evidence.some((e) => e.hidden_chars),
    );

    return {
      latestSupersedeId,
      latestArchive,
      titleChanged,
      bodyChanged,
      categoryOrStanceChanged,
      reasonChanged,
      validityChanged,
      evidenceChanged,
      supersedeChanged,
      archiveChanged,
      hasHiddenChars,
    };
  })();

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

      {rebaseError && (
        <div className="notice-card notice-warning" role="alert">
          <Icon name="warning" className="notice-icon-warn" />
          <div className="notice-body">
            <p className="notice-title">切换基础失败，你的草稿已完整保留</p>
            <p className="muted bidi-isolate">{rebaseError}</p>
            {onRetryRebase && (
              <div>
                <button
                  type="button"
                  className="btn"
                  disabled={disabled || rebaseLoading}
                  onClick={onRetryRebase}
                >
                  重试切换基础
                </button>
              </div>
            )}
          </div>
        </div>
      )}

      {conflictLatest && conflictComparison && (
        <div className="notice-card notice-warning" role="alert">
          <Icon name="warning" className="notice-icon-warn" />
          <div className="notice-body">
            <p className="notice-title">这条记忆刚刚更新了新版本，你的草稿已完整保留</p>

            {conflictComparison.hasHiddenChars && (
              <p className="warning-caption">
                <Icon name="warning" size={16} className="notice-icon-warn" />
                <span>已自动过滤不可见字符</span>
              </p>
            )}

            <dl className="conflict-fields">
              <div className="conflict-field-row">
                <dt className="conflict-field-label">
                  <span>最新版本标题</span>
                  {conflictComparison.titleChanged && (
                    <span className="conflict-changed-tag">有变化</span>
                  )}
                </dt>
                <dd className="conflict-field-value bidi-isolate">
                  {conflictLatest.version.title}（
                  {formatLocalDateTime(conflictLatest.version.recorded_at)}）
                </dd>
              </div>

              <div className="conflict-field-row">
                <dt className="conflict-field-label">
                  <span>类别与立场</span>
                  {conflictComparison.categoryOrStanceChanged && (
                    <span className="conflict-changed-tag">有变化</span>
                  )}
                </dt>
                <dd className="conflict-field-value">
                  {categoryLabel(conflictLatest.version.category)} ·{" "}
                  {stanceText(conflictLatest.version.stance)}
                </dd>
              </div>

              <div className="conflict-field-row">
                <dt className="conflict-field-label">
                  <span>提交理由</span>
                  {conflictComparison.reasonChanged && (
                    <span className="conflict-changed-tag">有变化</span>
                  )}
                </dt>
                <dd className="conflict-field-value bidi-isolate">
                  {conflictLatest.version.reason.trim() ? conflictLatest.version.reason : "无"}
                </dd>
              </div>

              <div className="conflict-field-row">
                <dt className="conflict-field-label">
                  <span>生效与到期时间</span>
                  {conflictComparison.validityChanged && (
                    <span className="conflict-changed-tag">有变化</span>
                  )}
                </dt>
                <dd className="conflict-field-value">
                  生效开始：{formatOptionalLimitTime(conflictLatest.version.valid_from)} · 生效结束：
                  {formatOptionalLimitTime(conflictLatest.version.valid_to)} · 过期时间：
                  {formatOptionalLimitTime(conflictLatest.version.expires_at)}
                </dd>
              </div>

              <div className="conflict-field-row">
                <dt className="conflict-field-label">
                  <span>依据的原话</span>
                  {conflictComparison.evidenceChanged && (
                    <span className="conflict-changed-tag">有变化</span>
                  )}
                </dt>
                <dd className="conflict-field-value bidi-isolate">
                  {conflictLatest.version.evidence.length === 0 ? (
                    "没有依据"
                  ) : (
                    <ul className="conflict-evidence-list">
                      {conflictLatest.version.evidence.map((ev) => (
                        <li key={ev.ord} className="bidi-isolate">
                          {ev.quote ? `「${ev.quote}」` : "（无原话文本）"}（
                          {sourceStateLabel(ev.source_state)}
                          {ev.hidden_chars ? "，含已过滤不可见字符" : ""}）
                        </li>
                      ))}
                    </ul>
                  )}
                </dd>
              </div>

              <div className="conflict-field-row">
                <dt className="conflict-field-label">
                  <span>取代目标</span>
                  {conflictComparison.supersedeChanged && (
                    <span className="conflict-changed-tag">有变化</span>
                  )}
                </dt>
                <dd className="conflict-field-value bidi-isolate">
                  {conflictComparison.latestSupersedeId
                    ? `会取代记忆 ${conflictComparison.latestSupersedeId}`
                    : "无"}
                </dd>
              </div>

              <div className="conflict-field-row">
                <dt className="conflict-field-label">
                  <span>是否提议归档</span>
                  {conflictComparison.archiveChanged && (
                    <span className="conflict-changed-tag">有变化</span>
                  )}
                </dt>
                <dd className="conflict-field-value bidi-isolate">
                  {conflictComparison.latestArchive
                    ? `是（${conflictComparison.latestArchive.reason?.trim() || "无理由"}）`
                    : "否"}
                </dd>
              </div>

              <div className="conflict-field-row">
                <dt className="conflict-field-label">
                  <span>最新版本正文</span>
                  {conflictComparison.bodyChanged && (
                    <span className="conflict-changed-tag">有变化</span>
                  )}
                </dt>
                <dd className="conflict-field-value body-text bidi-isolate">
                  {conflictLatest.version.body}
                </dd>
              </div>
            </dl>

            <div>
              <button
                type="button"
                className="btn"
                disabled={disabled || adoptDisabled || rebaseLoading}
                onClick={() => onAdoptConflictBase(conflictLatest)}
              >
                {rebaseLoading ? "正在切换基础…" : "基于此最新版本继续提交我的修改"}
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
          ref={bodyTextareaRef}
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
