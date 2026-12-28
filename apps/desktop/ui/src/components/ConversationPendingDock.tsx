import type { RefObject } from "react";
import type { PendingReviewItemView } from "../bindings";
import { canHandlePendingInConversationDock } from "../hooks/usePendingReviewSubmit";
import { classifyPendingKind, resolveDisplayedVersion } from "../utils/pendingView";
import { Icon } from "./Icon";

interface ConversationPendingDockProps {
  pendingItems: readonly PendingReviewItemView[];
  activeIndex: number;
  /** Title of the session card's `shown_version` (A2: never leak a mismatched pending head's title). */
  activeCardTitle?: string;
  /** True when `item.pending` targets a different version than the session card's `shown_version` (A2). */
  versionMismatch?: boolean;
  submitting: boolean;
  editing: boolean;
  staleLocked: boolean;
  /** True once the card itself has entered the visible viewport above the dock (A1). */
  activeCardSeen: boolean;
  /** True once the expanded body end has entered the visible viewport above the dock (A1). */
  activeBodySeen: boolean;
  /** True when the inline editor is currently mounted AND in the visible viewport (A1). */
  editorVisible: boolean;
  dockRef?: RefObject<HTMLDivElement | null>;
  onPrev(): void;
  onNext(): void;
  onJumpToActiveCard(): void;
  onApprove(): void;
  onStartEdit(): void;
  onSaveEdit(): void;
  onCancelEdit(): void;
  onDismiss(): void;
  onOpenInPendingPage(memoryId: string): void;
}

export function ConversationPendingDock({
  pendingItems,
  activeIndex,
  activeCardTitle,
  versionMismatch = false,
  submitting,
  editing,
  staleLocked,
  activeCardSeen,
  activeBodySeen,
  editorVisible,
  dockRef,
  onPrev,
  onNext,
  onJumpToActiveCard,
  onApprove,
  onStartEdit,
  onSaveEdit,
  onCancelEdit,
  onDismiss,
  onOpenInPendingPage,
}: ConversationPendingDockProps) {
  if (pendingItems.length === 0) {
    return null;
  }

  const safeIdx = Math.max(0, Math.min(pendingItems.length - 1, activeIndex));
  const activeItem = pendingItems[safeIdx]!;
  const dv = resolveDisplayedVersion(activeItem);
  const displayTitle = activeCardTitle ?? dv.title;
  const canHandleHere = !versionMismatch && canHandlePendingInConversationDock(activeItem);
  const single = pendingItems.length <= 1;

  const redirectReason = !canHandleHere
    ? versionMismatch
      ? "还有一版更新的提议在等你决定"
      : activeItem.pending_supersede !== null || activeItem.head_supersedes_memory_id !== null
        ? "会取代另一条记忆"
        : activeItem.pending_archive_proposal !== null
          ? "包含归档提议"
          : classifyPendingKind(activeItem) === "stale_effective"
            ? "原话依据已失效"
            : "需在待审页处理"
    : null;

  return (
    <div className="conv-dock-wrap">
      <div
        ref={dockRef}
        className="flyout conv-dock"
        role="toolbar"
        aria-label="处理这段对话的待审"
      >
        <div className="conv-dock-nav">
          <button
            type="button"
            className="btn btn-subtle btn-icon"
            aria-label="上一条待审"
            title="上一条待审"
            disabled={single || submitting || editing}
            onClick={onPrev}
          >
            <Icon name="arrow_up" />
          </button>
          <button
            type="button"
            className="btn btn-subtle btn-icon"
            aria-label="下一条待审"
            title="下一条待审"
            disabled={single || submitting || editing}
            onClick={onNext}
          >
            <Icon name="arrow_down" />
          </button>
        </div>

        <div className="conv-dock-info">
          <span className="conv-dock-title ellipsis bidi-isolate">{displayTitle}</span>
          <span className="muted ellipsis">
            这段对话的第 {safeIdx + 1} 条待审，共 {pendingItems.length} 条
            {redirectReason ? ` · ${redirectReason}` : ""}
          </span>
        </div>

        <div className="conv-dock-actions">
          {!canHandleHere ? (
            <button
              type="button"
              className="btn btn-primary"
              disabled={submitting}
              onClick={() => onOpenInPendingPage(activeItem.memory_id)}
            >
              <span>去待审页处理</span>
              <Icon name="arrow_right" size={16} />
            </button>
          ) : editing ? (
            <>
              {!editorVisible && (
                <button
                  type="button"
                  className="btn"
                  disabled={submitting}
                  onClick={onJumpToActiveCard}
                >
                  看这条记忆
                </button>
              )}
              <button
                type="button"
                className="btn"
                disabled={submitting}
                onClick={onCancelEdit}
              >
                取消修改
              </button>
              <button
                type="button"
                className="btn btn-primary"
                disabled={submitting || staleLocked || !editorVisible}
                title={!editorVisible ? "请先让编辑框出现在可见区域后再保存" : undefined}
                onClick={onSaveEdit}
              >
                {submitting ? "正在保存…" : "保存并批准"}
              </button>
            </>
          ) : (
            <>
              {(!activeCardSeen || !activeBodySeen) && (
                <button
                  type="button"
                  className="btn"
                  disabled={submitting}
                  onClick={onJumpToActiveCard}
                >
                  看这条记忆
                </button>
              )}
              <button
                type="button"
                className="btn"
                disabled={submitting || staleLocked || !activeCardSeen}
                title={!activeCardSeen ? "请先看到这条记忆卡片后再驳回" : undefined}
                onClick={onDismiss}
              >
                驳回
              </button>
              <button
                type="button"
                className="btn"
                disabled={submitting || staleLocked || !activeCardSeen}
                title={!activeCardSeen ? "请先看到这条记忆卡片后再修改" : undefined}
                onClick={onStartEdit}
              >
                改后批准
              </button>
              <button
                type="button"
                className="btn btn-primary btn-wide"
                disabled={submitting || staleLocked || !activeBodySeen}
                title={
                  !activeBodySeen
                    ? "请先看完整条记忆的正文末尾后再批准"
                    : undefined
                }
                onClick={onApprove}
              >
                批准
              </button>
            </>
          )}
        </div>
      </div>
    </div>
  );
}
