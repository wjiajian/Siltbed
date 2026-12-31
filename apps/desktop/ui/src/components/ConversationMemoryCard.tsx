import { useLayoutEffect, useMemo, useRef, useState, type RefObject } from "react";
import type {
  MemoryDetailView,
  PendingReviewItemView,
  SessionMemoryItemView,
} from "../bindings";
import type { FluentIconName } from "../icons/fluentIcons";
import type { ResolvedCardAnchor } from "../utils/conversationLayout";
import { categoryIcon, categoryLabel, sourceStateLabel } from "../utils/format";
import {
  classifyPendingKind,
  collectWhyReasons,
  pendingKindLabel,
  resolveDisplayedVersion,
} from "../utils/pendingView";
import { DiffBodyView } from "./DiffBodyView";
import { Icon } from "./Icon";
import { InlineEditor, type MemoryEditDraft, type SavedEditDraft } from "./InlineEditor";
import { MarkdownView } from "./MarkdownView";

export type LocalCardProcessedState = "approved" | "dismissed" | "edited" | "kept" | "archived";

const COLLAPSE_LINE_LIMIT = 6;
const COLLAPSE_CHAR_THRESHOLD = 180;

export function shouldCollapseCardBody(body: string): boolean {
  const lines = body.split(/\r?\n/);
  if (lines.length > COLLAPSE_LINE_LIMIT) {
    return true;
  }
  return Array.from(body).length > COLLAPSE_CHAR_THRESHOLD;
}

/**
 * Checks whether an element (card or inline editor) has entered the visible scroll area
 * WITHOUT being obstructed by the floating bottom pending dock (A1).
 */
export function checkElementInVisibleScrollArea(
  scroller: HTMLElement,
  el: HTMLElement,
  dockEl: HTMLElement | null,
): boolean {
  const rootRect = scroller.getBoundingClientRect();
  const elRect = el.getBoundingClientRect();
  if (rootRect.height > 0) {
    if (elRect.height <= 0) {
      return false;
    }
    const dockRect = dockEl?.getBoundingClientRect();
    const effectiveBottom =
      dockRect && dockRect.height > 0 ? Math.min(rootRect.bottom, dockRect.top) : rootRect.bottom;
    return elRect.bottom > rootRect.top + 4 && elRect.top < effectiveBottom - 4;
  }
  // Unmocked jsdom fallback (all rects are 0x0): a mounted element in an un-scrolled viewport is visible.
  if (scroller.scrollHeight > scroller.clientHeight) {
    return scroller.scrollTop + scroller.clientHeight >= scroller.scrollHeight - 4;
  }
  return true;
}

/**
 * True when `item.pending` targets a DIFFERENT version than the session card's `shown_version`
 * (`item.memory.version_id`), e.g. M2 where the session holds v1 evidence while pending holds v2 (A2).
 */
export function isSessionCardPendingVersionMismatch(item: SessionMemoryItemView): boolean {
  if (!item.pending) {
    return false;
  }
  const dv = resolveDisplayedVersion(item.pending);
  if (dv.versionId !== item.memory.version_id) {
    return true;
  }
  if (item.pending.needs_approval && item.pending.head_version_id !== item.memory.version_id) {
    return true;
  }
  return false;
}

/**
 * Checks whether a conversation card's body-end sentinel has entered the visible scroll area
 * WITHOUT being obstructed by the floating bottom pending dock (A1/A3, mirroring PendingReviewsPage).
 */
export function checkConversationCardBodyEndVisible(
  scroller: HTMLElement,
  sentinel: HTMLElement,
  dockEl: HTMLElement | null,
): boolean {
  const rootRect = scroller.getBoundingClientRect();
  const sentRect = sentinel.getBoundingClientRect();
  if (rootRect.height > 0) {
    const dockRect = dockEl?.getBoundingClientRect();
    const effectiveBottom =
      dockRect && dockRect.height > 0 ? Math.min(rootRect.bottom, dockRect.top) : rootRect.bottom;
    return sentRect.top >= rootRect.top - 4 && sentRect.bottom <= effectiveBottom + 4;
  }
  // Unmocked jsdom fallback (all rects are 0x0): match PendingReviewsPage's `checkBodyEndVisible`.
  if (scroller.scrollHeight > scroller.clientHeight) {
    return scroller.scrollTop + scroller.clientHeight >= scroller.scrollHeight - 4;
  }
  return true;
}

function describeCardStatus(
  item: SessionMemoryItemView,
  pendingVersionMismatch: boolean,
  localState?: LocalCardProcessedState,
): {
  icon: FluentIconName;
  label: string;
  isPending: boolean;
  showEffectiveVersionLink: boolean;
} {
  if (item.pending && !pendingVersionMismatch) {
    const kind = classifyPendingKind(item.pending);
    const kindSuffix =
      kind === "new" ? `新${categoryLabel(item.memory.category)}` : pendingKindLabel(kind);
    return {
      icon: kind === "archive" ? "archive" : categoryIcon(item.memory.category),
      label: `等你决定，${kindSuffix}`,
      isPending: true,
      showEffectiveVersionLink: false,
    };
  }
  if (localState === "kept") {
    return {
      icon: "checkmark_circle",
      label: "已保留",
      isPending: false,
      showEffectiveVersionLink: false,
    };
  }
  if (item.memory.archived_at !== null || localState === "archived") {
    return {
      icon: "archive",
      label: "已归档",
      isPending: false,
      showEffectiveVersionLink: false,
    };
  }
  if (item.memory.superseded_by !== null) {
    return {
      icon: "info",
      label: "已被取代",
      isPending: false,
      showEffectiveVersionLink: false,
    };
  }
  // A3: Edit-and-approve creates a new version while the session card may still display the
  // original non-effective proposal version -> label explicitly as modified original proposal!
  if (localState === "edited") {
    if (item.is_effective) {
      return {
        icon: "checkmark_circle",
        label: "已批准，从下次对话起生效",
        isPending: false,
        showEffectiveVersionLink: false,
      };
    }
    return {
      icon: "checkmark_circle",
      label: "原提议，已修改后批准",
      isPending: false,
      showEffectiveVersionLink: true,
    };
  }
  if (
    localState === "dismissed" ||
    (item.is_head && item.head_state === "dismissed" && !item.is_effective)
  ) {
    return {
      icon: "dismiss",
      label: "已驳回",
      isPending: false,
      showEffectiveVersionLink: false,
    };
  }
  if (localState === "approved") {
    // Non-blocking #1: Rely strictly on `is_effective`; a formerly approved version that is no
    // longer effective MUST NOT claim "已批准，从下次对话起生效".
    if (item.is_effective) {
      return {
        icon: "checkmark_circle",
        label: "已批准，从下次对话起生效",
        isPending: false,
        showEffectiveVersionLink: false,
      };
    }
    if (item.memory.effective_basis !== null || item.effective_body !== null) {
      return {
        icon: "info",
        label: "旧版本，现在生效的是另一版",
        isPending: false,
        showEffectiveVersionLink: true,
      };
    }
    return {
      icon: "info",
      label: "曾批准（当前未生效）",
      isPending: false,
      showEffectiveVersionLink: false,
    };
  }
  // A3: ONLY use `effective_basis` when `item.is_effective` is strictly true!
  if (item.is_effective) {
    if (item.memory.effective_basis === "human_verbatim") {
      return {
        icon: "checkmark_circle",
        label: "已生效，正文就是你的原话",
        isPending: false,
        showEffectiveVersionLink: false,
      };
    }
    if (item.memory.effective_basis === "human_approved") {
      return {
        icon: "checkmark_circle",
        label: "已批准",
        isPending: false,
        showEffectiveVersionLink: false,
      };
    }
    if (item.memory.effective_basis === "policy_override") {
      return {
        icon: "checkmark_circle",
        label: "已生效，策略生效",
        isPending: false,
        showEffectiveVersionLink: false,
      };
    }
    return {
      icon: "checkmark_circle",
      label: "已生效",
      isPending: false,
      showEffectiveVersionLink: false,
    };
  }
  // A3: Non-effective version of a memory that has another effective version!
  if (item.memory.effective_basis !== null || item.effective_body !== null) {
    return {
      icon: "info",
      label: "旧版本，现在生效的是另一版",
      isPending: false,
      showEffectiveVersionLink: true,
    };
  }
  return {
    icon: categoryIcon(item.memory.category),
    label: "已记录",
    isPending: false,
    showEffectiveVersionLink: false,
  };
}

function describeUntiedExplanation(anchor: ResolvedCardAnchor): {
  reason: string;
  claimedQuote: string | null;
  placementNote: string;
} {
  const claimedQuote = anchor.primaryEvidence?.evidence.quote ?? null;
  if (anchor.fallbackFromHidden && anchor.evidenceStatus === "matched_in_session") {
    return {
      reason: "原话对应的消息当前被「只看我说的」隐藏了。",
      claimedQuote,
      placementNote: "暂排在前一条可见消息旁，不连线、不标出出处。",
    };
  }
  switch (anchor.evidenceStatus) {
    case "matched_other_session":
      return {
        reason: "依据的原话在另一段对话里，不在这段对话中。",
        claimedQuote,
        placementNote: "按提交时间放在这里，不连线、不标出出处。",
      };
    case "no_evidence":
      return {
        reason: "提交时没有附带对话原话。",
        claimedQuote: null,
        placementNote: "不知道对应哪一句，所以按提交时间放在这里。",
      };
    case "unmatched":
      return {
        reason: "没有核对上，对话里找不到这句话",
        claimedQuote,
        placementNote: "不知道对应哪一句，所以按提交时间放在这里。",
      };
    case "ambiguous":
      return {
        reason: sourceStateLabel("ambiguous"),
        claimedQuote,
        placementNote: "不知道对应哪一句，所以按提交时间放在这里。",
      };
    case "pending":
      return {
        reason: sourceStateLabel("pending"),
        claimedQuote,
        placementNote: "不知道对应哪一句，所以按提交时间放在这里。",
      };
    case "stale":
      return {
        reason: sourceStateLabel("stale"),
        claimedQuote,
        placementNote: "不知道对应哪一句，所以按提交时间放在这里。",
      };
    case "purged":
      return {
        reason: sourceStateLabel("purged"),
        claimedQuote,
        placementNote: "不知道对应哪一句，所以按提交时间放在这里。",
      };
    default:
      return {
        reason: "未核对到本段对话中的原话出处。",
        claimedQuote,
        placementNote: "按提交时间放在这里，不连线、不标出出处。",
      };
  }
}

interface ConversationMemoryCardProps {
  anchor: ResolvedCardAnchor;
  top: number;
  active: boolean;
  localProcessedState?: LocalCardProcessedState;
  editing: boolean;
  savedDraft: SavedEditDraft | null;
  basePending?: PendingReviewItemView | null;
  submitting: boolean;
  rebaseLoading?: boolean;
  rebaseError?: string | null;
  onRetryRebase?(): void;
  canRecordSeen: boolean;
  positionSettleTick: number;
  scrollContainerRef: RefObject<HTMLDivElement | null>;
  dockRef: RefObject<HTMLDivElement | null>;
  onSelectCard(memoryId: string): void;
  onDraftChange(next: MemoryEditDraft): void;
  onAdoptConflictBase(latest: MemoryDetailView): void;
  onOpenInMemories(memoryId: string, versionId: string): void;
  onOpenEffectiveInMemories(memoryId: string, effectiveVersionId: string | null): void;
  onOpenInPending(memoryId: string): void;
  onCardSeen(memoryId: string, versionId: string): void;
  onBodyEndSeen(memoryId: string, versionId: string): void;
  onEditorBodyEndSeen(seenKey: string): void;
  onEditorVisibleChange(memoryId: string, visible: boolean): void;
  onHeightChange(memoryId: string, height: number): void;
}

export function ConversationMemoryCard({
  anchor,
  top,
  active,
  localProcessedState,
  editing,
  savedDraft,
  basePending = null,
  submitting,
  rebaseLoading = false,
  rebaseError = null,
  onRetryRebase,
  canRecordSeen,
  positionSettleTick,
  scrollContainerRef,
  dockRef,
  onSelectCard,
  onDraftChange,
  onAdoptConflictBase,
  onOpenInMemories,
  onOpenEffectiveInMemories,
  onOpenInPending,
  onCardSeen,
  onBodyEndSeen,
  onEditorBodyEndSeen,
  onEditorVisibleChange,
  onHeightChange,
}: ConversationMemoryCardProps) {
  const slotRef = useRef<HTMLDivElement | null>(null);
  const bodyEndRef = useRef<HTMLSpanElement | null>(null);
  const editorWrapRef = useRef<HTMLDivElement | null>(null);
  const lastReportedHeightRef = useRef<number>(-1);
  const [expanded, setExpanded] = useState<boolean>(false);
  const [bodyRaw, setBodyRaw] = useState<boolean>(false);

  const item = anchor.memory;
  const memoryId = item.memory.memory_id;
  // A2: Card display, connectors, frames, and "seen" records MUST strictly use the session card's
  // own `shown_version` (`item.memory.version_id` / `item.body` / `item.evidence`), never another
  // version from `item.pending`!
  const pendingVersionMismatch = useMemo(
    () => isSessionCardPendingVersionMismatch(item),
    [item],
  );
  const versionId = item.memory.version_id;
  const title = item.memory.title;
  const body = item.body;
  const stance = item.memory.stance;
  const isUpdateDiff = Boolean(
    !pendingVersionMismatch &&
      item.effective_body &&
      item.pending &&
      classifyPendingKind(item.pending) === "update",
  );
  const collapsible = !isUpdateDiff && shouldCollapseCardBody(body);
  const isBodyFullyExpanded = !collapsible || expanded;

  useLayoutEffect(() => {
    const el = slotRef.current;
    if (!el) return;
    el.style.transform = `translateY(${top}px)`;
  }, [top]);

  useLayoutEffect(() => {
    const el = slotRef.current;
    if (!el) return;

    const report = () => {
      const h = el.getBoundingClientRect().height;
      if (h > 0 && Math.abs(h - lastReportedHeightRef.current) > 0.5) {
        lastReportedHeightRef.current = h;
        onHeightChange(memoryId, h);
      }
    };

    report();
    if (typeof ResizeObserver === "undefined") {
      return;
    }
    const ro = new ResizeObserver(report);
    ro.observe(el);
    return () => ro.disconnect();
  }, [memoryId, onHeightChange]);

  // A1 / Blocking #1a: Track whether the card itself has entered the visible viewport above the
  // dock — strictly gated on `canRecordSeen` so initial / jump / anchor positioning settles first!
  useLayoutEffect(() => {
    if (!canRecordSeen || !item.pending || pendingVersionMismatch) {
      return;
    }
    const cardEl = slotRef.current;
    if (!cardEl) {
      return;
    }
    const root =
      scrollContainerRef.current ?? (cardEl.closest(".conv-scroll") as HTMLElement | null);
    if (!root) {
      return;
    }
    const getDockEl = () =>
      dockRef.current ?? (root.parentElement?.querySelector(".conv-dock") as HTMLElement | null);

    const checkNow = () => {
      if (checkElementInVisibleScrollArea(root, cardEl, getDockEl())) {
        onCardSeen(memoryId, versionId);
      }
    };

    checkNow();
    root.addEventListener("scroll", checkNow, { passive: true });
    window.addEventListener("resize", checkNow);

    let observer: IntersectionObserver | null = null;
    if (typeof IntersectionObserver !== "undefined") {
      observer = new IntersectionObserver(
        () => {
          checkNow();
        },
        { root, threshold: 0.05 },
      );
      observer.observe(cardEl);
    }

    let ro: ResizeObserver | null = null;
    const dockEl = getDockEl();
    if (dockEl && typeof ResizeObserver !== "undefined") {
      ro = new ResizeObserver(checkNow);
      ro.observe(dockEl);
    }

    return () => {
      root.removeEventListener("scroll", checkNow);
      window.removeEventListener("resize", checkNow);
      observer?.disconnect();
      ro?.disconnect();
    };
  }, [
    canRecordSeen,
    dockRef,
    item.pending,
    memoryId,
    onCardSeen,
    pendingVersionMismatch,
    positionSettleTick,
    scrollContainerRef,
    top,
    versionId,
  ]);

  // A1/A3 / Blocking #1a: Track REAL viewport visibility of the card's body-end sentinel (deducting
  // floating dock obstruction), gated on `canRecordSeen` so pre-scroll layouts never mark seen!
  useLayoutEffect(() => {
    if (!canRecordSeen || !item.pending || pendingVersionMismatch || editing || !isBodyFullyExpanded) {
      return;
    }
    const sentinel = bodyEndRef.current;
    if (!sentinel) {
      return;
    }
    // Resolve ancestor scroller via DOM fallback when child layout effect runs before parent ref attaches.
    const root =
      scrollContainerRef.current ?? (sentinel.closest(".conv-scroll") as HTMLElement | null);
    if (!root) {
      return;
    }
    const getDockEl = () =>
      dockRef.current ?? (root.parentElement?.querySelector(".conv-dock") as HTMLElement | null);

    const checkNow = () => {
      if (checkConversationCardBodyEndVisible(root, sentinel, getDockEl())) {
        onBodyEndSeen(memoryId, versionId);
      }
    };

    checkNow();
    root.addEventListener("scroll", checkNow, { passive: true });
    window.addEventListener("resize", checkNow);

    let observer: IntersectionObserver | null = null;
    if (typeof IntersectionObserver !== "undefined") {
      observer = new IntersectionObserver(
        () => {
          checkNow();
        },
        { root, threshold: 0.1 },
      );
      observer.observe(sentinel);
    }

    let ro: ResizeObserver | null = null;
    const dockEl = getDockEl();
    if (dockEl && typeof ResizeObserver !== "undefined") {
      ro = new ResizeObserver(checkNow);
      ro.observe(dockEl);
    }

    return () => {
      root.removeEventListener("scroll", checkNow);
      window.removeEventListener("resize", checkNow);
      observer?.disconnect();
      ro?.disconnect();
    };
  }, [
    bodyRaw,
    canRecordSeen,
    dockRef,
    editing,
    isBodyFullyExpanded,
    item.pending,
    memoryId,
    onBodyEndSeen,
    pendingVersionMismatch,
    positionSettleTick,
    scrollContainerRef,
    top,
    versionId,
  ]);

  // A1 / Blocking #1a: Track live visibility of the mounted inline editor; "保存并批准" only
  // unlocks when visible after positioning settles.
  useLayoutEffect(() => {
    if (!editing || !savedDraft || !canRecordSeen) {
      onEditorVisibleChange(memoryId, false);
      return;
    }
    const editorEl = editorWrapRef.current;
    if (!editorEl) {
      onEditorVisibleChange(memoryId, false);
      return;
    }
    const root =
      scrollContainerRef.current ?? (editorEl.closest(".conv-scroll") as HTMLElement | null);
    if (!root) {
      onEditorVisibleChange(memoryId, false);
      return;
    }
    const getDockEl = () =>
      dockRef.current ?? (root.parentElement?.querySelector(".conv-dock") as HTMLElement | null);

    const checkNow = () => {
      onEditorVisibleChange(memoryId, checkElementInVisibleScrollArea(root, editorEl, getDockEl()));
    };

    checkNow();
    root.addEventListener("scroll", checkNow, { passive: true });
    window.addEventListener("resize", checkNow);

    let observer: IntersectionObserver | null = null;
    if (typeof IntersectionObserver !== "undefined") {
      observer = new IntersectionObserver(
        () => {
          checkNow();
        },
        { root, threshold: 0.05 },
      );
      observer.observe(editorEl);
    }

    let ro: ResizeObserver | null = null;
    const dockEl = getDockEl();
    if (typeof ResizeObserver !== "undefined") {
      ro = new ResizeObserver(checkNow);
      ro.observe(editorEl);
      if (dockEl) {
        ro.observe(dockEl);
      }
    }

    return () => {
      root.removeEventListener("scroll", checkNow);
      window.removeEventListener("resize", checkNow);
      observer?.disconnect();
      ro?.disconnect();
      onEditorVisibleChange(memoryId, false);
    };
  }, [
    canRecordSeen,
    dockRef,
    editing,
    memoryId,
    onEditorVisibleChange,
    positionSettleTick,
    savedDraft,
    scrollContainerRef,
    top,
  ]);

  const statusInfo = describeCardStatus(item, pendingVersionMismatch, localProcessedState);
  const whyReasons = useMemo(
    () =>
      item.pending && !pendingVersionMismatch
        ? collectWhyReasons(item.pending, resolveDisplayedVersion(item.pending))
        : [],
    [item.pending, pendingVersionMismatch],
  );
  const untiedInfo = useMemo(
    () => (!anchor.tied ? describeUntiedExplanation(anchor) : null),
    [anchor],
  );

  const cardClasses = [
    "conv-card",
    anchor.tied ? "conv-card-solid" : "conv-card-dashed",
    active ? "conv-card-active" : "",
    statusInfo.isPending ? "conv-card-pending" : "conv-card-settled",
  ]
    .filter(Boolean)
    .join(" ");

  return (
    <div
      ref={slotRef}
      className="conv-card-slot"
      data-card-id={memoryId}
      data-tied={anchor.tied ? "true" : "false"}
      data-evidence-status={anchor.evidenceStatus}
      data-testid={`conv-card-${memoryId}`}
    >
      <article className={cardClasses} aria-label={title}>
        <div className="conv-card-top">
          <button
            type="button"
            className="conv-card-select-header"
            disabled={submitting}
            onClick={() => {
              if (submitting) return;
              onSelectCard(memoryId);
            }}
          >
            <span className="conv-card-status">
              <Icon name={statusInfo.icon} size={16} />
              <span>{statusInfo.label}</span>
              {(item.pending?.background ?? item.memory.background ?? false) && (
                <span className="reflect-badge">后台整理</span>
              )}
            </span>
            <span className="conv-card-title bidi-isolate">{title}</span>
          </button>

          {!editing && !isUpdateDiff && (
            <button
              type="button"
              className={bodyRaw ? "btn btn-compact btn-selected" : "btn btn-compact btn-subtle"}
              aria-pressed={bodyRaw}
              onClick={() => setBodyRaw((prev) => !prev)}
            >
              原文
            </button>
          )}
        </div>

        {stance === "rejected" && (
          <p className="rejected-tag conv-card-rejected">
            <Icon name="prohibited" size={16} />
            <span>不要采用</span>
          </p>
        )}

        {item.hidden_chars && (
          <p className="warning-caption conv-card-hidden-warn">
            <Icon name="warning" size={16} className="notice-icon-warn" />
            <span>已自动过滤不可见字符</span>
          </p>
        )}

        {editing && savedDraft ? (
          <div ref={editorWrapRef} className="conv-card-editor">
            <InlineEditor
              draft={savedDraft.draft}
              baseline={savedDraft.baseline}
              basePending={basePending ?? item.pending}
              disabled={submitting}
              adoptDisabled={rebaseLoading}
              conflictLatest={savedDraft.conflictLatest}
              conflictPendingItem={savedDraft.conflictPendingItem ?? null}
              unknownOutcomeNotice={Boolean(savedDraft.unknownOutcomeNotice)}
              rebaseLoading={rebaseLoading}
              rebaseError={rebaseError}
              onRetryRebase={onRetryRebase}
              scrollContainerRef={scrollContainerRef}
              dockRef={dockRef}
              canRecordSeen={canRecordSeen}
              positionSettleTick={positionSettleTick}
              seenKey={`${savedDraft.memoryId}:${savedDraft.draft.expectedVersion}:${savedDraft.editSessionId ?? 0}`}
              onBodyEndSeen={() =>
                onEditorBodyEndSeen(
                  `${savedDraft.memoryId}:${savedDraft.draft.expectedVersion}:${savedDraft.editSessionId ?? 0}`,
                )
              }
              onChange={onDraftChange}
              onAdoptConflictBase={onAdoptConflictBase}
            />
          </div>
        ) : isUpdateDiff && item.effective_body ? (
          <div className="conv-card-diff">
            <DiffBodyView
              compact
              oldBody={item.effective_body.body}
              newBody={body}
              oldCaption="当前生效版本"
            />
            <span ref={bodyEndRef} className="body-end-sentinel" aria-hidden="true" />
          </div>
        ) : (
          <div className="conv-card-body-wrap">
            <div className={collapsible && !expanded ? "conv-card-body-clamped" : "conv-card-body"}>
              <MarkdownView content={body} raw={bodyRaw} />
              {isBodyFullyExpanded && (
                <span ref={bodyEndRef} className="body-end-sentinel" aria-hidden="true" />
              )}
            </div>
            {collapsible && (
              <button
                type="button"
                className="link-btn conv-card-expand-btn"
                aria-expanded={expanded}
                onClick={() => setExpanded((prev) => !prev)}
              >
                {expanded ? "收起正文" : "展开全文"}
              </button>
            )}
          </div>
        )}

        {pendingVersionMismatch && (
          <div className="conv-card-footer">
            <Icon name="info" size={16} className="notice-icon-warn conv-card-footer-icon" />
            <div className="conv-card-footer-text">
              <p>还有一版更新的提议在等你决定</p>
              <p className="muted">此处展示的是这段对话里的版本，请前往待审页查看并处理新提议。</p>
            </div>
          </div>
        )}

        {whyReasons.length > 0 && !editing && (
          <div className="conv-card-footer">
            <Icon name="info" size={16} className="conv-card-footer-icon" />
            <div className="conv-card-footer-text">
              {whyReasons.map((reason, idx) => (
                <p key={idx} className="bidi-isolate">
                  {reason}
                </p>
              ))}
            </div>
          </div>
        )}

        {untiedInfo && (
          <div className="conv-card-footer conv-card-untied-footer">
            <Icon name="warning" size={16} className="notice-icon-warn conv-card-footer-icon" />
            <div className="conv-card-footer-text">
              <p className="conv-card-untied-reason">{untiedInfo.reason}</p>
              {untiedInfo.claimedQuote && (
                <p className="bidi-isolate">它写的是「{untiedInfo.claimedQuote}」</p>
              )}
              <p className="muted">{untiedInfo.placementNote}</p>
            </div>
          </div>
        )}

        <div className="conv-card-links">
          {item.pending ? (
            <button
              type="button"
              className="link-btn"
              disabled={submitting}
              onClick={() => onOpenInPending(memoryId)}
            >
              {pendingVersionMismatch ? "去待审页处理" : "在待审页打开"}
            </button>
          ) : (
            <>
              {statusInfo.showEffectiveVersionLink && (
                <button
                  type="button"
                  className="link-btn"
                  disabled={submitting}
                  onClick={() =>
                    onOpenEffectiveInMemories(memoryId, item.effective_body?.version_id ?? null)
                  }
                >
                  查看生效版本
                </button>
              )}
              <button
                type="button"
                className="link-btn"
                disabled={submitting}
                onClick={() => onOpenInMemories(memoryId, item.memory.version_id)}
              >
                查看记忆详情
              </button>
            </>
          )}
        </div>
      </article>
    </div>
  );
}
