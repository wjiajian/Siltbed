import { useCallback, useEffect, useLayoutEffect, useRef, useState } from "react";
import type { ToastOptions } from "../App";
import { fetchHeadDetail } from "../api/headDetail";
import type { DesktopTransport } from "../api/types";
import type {
  AppError,
  ApproveInput,
  DismissInput,
  EditAndApproveInput,
  MemoryDetailView,
  PendingReviewItemView,
  SupersedeDecisionInput,
  SupersedeTargetView,
} from "../bindings";
import {
  CONFLICT_LATEST_UNREADABLE,
  nextEditSessionId,
  type MemoryEditDraft,
  type SavedEditDraft,
} from "../components/InlineEditor";
import {
  isConnectionOrProtocolError,
  isMemoryChangedError,
  presentAppError,
  toMutationError,
  toReadError,
} from "../utils/error";
import {
  expectedStateFromPending,
  isEffectiveActiveNow,
  pendingSnapshotsEqual,
} from "../utils/expectedState";
import {
  handleApproveOutcome,
  handleDismissOutcome,
  handleEditAndApproveOutcome,
} from "../utils/outcomes";
import {
  draftFromDisplayed,
  resolveDisplayedVersion,
  synthesizePendingItemFromHeadDetail,
} from "../utils/pendingView";

/**
 * Whether a pending item can be acted on directly in the Conversations page bottom dock (§14.5).
 * Items that supersede another memory, carry an archive proposal, or have stale effective evidence
 * must be handled on the Pending Reviews page instead.
 */
export function canHandlePendingInConversationDock(item: PendingReviewItemView): boolean {
  if (item.pending_supersede !== null || item.head_supersedes_memory_id !== null) {
    return false;
  }
  if (item.pending_archive_proposal !== null) {
    return false;
  }
  if (item.effective_evidence_stale || !item.needs_approval) {
    return false;
  }
  return true;
}

/**
 * Shared request builder for approving a pending review item (§11.4, §14.5).
 * Both PendingReviewsPage and ConversationsPage call this exact function so payloads match field
 * for field.
 */
export function buildApproveRequest(
  item: PendingReviewItemView,
  decision: SupersedeDecisionInput | null,
): ApproveInput {
  const dv = resolveDisplayedVersion(item);
  return {
    memory_id: item.memory_id,
    version_id: dv.versionId,
    content_hash: dv.contentHash,
    expected_state: expectedStateFromPending(item),
    supersede_decision: decision,
    reason: null,
  };
}

/**
 * Shared request builder for edit-and-approve (§11.4, §14.5).
 */
export function buildEditAndApproveRequest(
  item: PendingReviewItemView,
  draft: MemoryEditDraft,
  decision: SupersedeDecisionInput | null,
): EditAndApproveInput {
  return {
    memory_id: item.memory_id,
    expected_version: draft.expectedVersion,
    expected_content_hash: draft.expectedContentHash,
    expected_state: expectedStateFromPending(item),
    category: draft.category,
    stance: draft.stance,
    title: draft.title,
    body: draft.body,
    reason: draft.reason,
    supersede_decision: decision,
  };
}

/**
 * Shared request builder for dismissing a pending review item (§11.4, §14.5).
 */
export function buildDismissRequest(item: PendingReviewItemView): DismissInput {
  const dv = resolveDisplayedVersion(item);
  return {
    memory_id: item.memory_id,
    version_id: dv.versionId,
    expected_state: expectedStateFromPending(item),
    reason: null,
  };
}

/**
 * Rebase an active edit draft onto a freshly fetched head proposal after a version conflict,
 * discarding any prior supersede target/decision while keeping user text intact (§12.4).
 */
export function buildRebasedConflictDraft(
  previousItem: PendingReviewItemView,
  editDraft: MemoryEditDraft,
  latestHead: MemoryDetailView,
  conflictPendingItem: PendingReviewItemView | null,
  sessionId?: string | null,
): {
  fullLatestItem: PendingReviewItemView;
  nextSavedDraft: SavedEditDraft;
} {
  const fullLatestItem =
    conflictPendingItem && conflictPendingItem.head_version_id === latestHead.version.version_id
      ? conflictPendingItem
      : synthesizePendingItemFromHeadDetail(previousItem, latestHead);

  const nextDv = resolveDisplayedVersion(fullLatestItem);
  return {
    fullLatestItem,
    nextSavedDraft: {
      memoryId: fullLatestItem.memory_id,
      ...(sessionId !== undefined ? { sessionId } : {}),
      editSessionId: nextEditSessionId(),
      draft: {
        ...editDraft,
        expectedVersion: nextDv.versionId,
        expectedContentHash: nextDv.contentHash,
      },
      baseline: draftFromDisplayed(nextDv),
      basePending: fullLatestItem,
      conflictLatest: null,
      conflictPendingItem: null,
      unknownOutcomeNotice: false,
    },
  };
}

export interface UsePendingReviewSubmitParams {
  transport: DesktopTransport;
  savedDraft: SavedEditDraft | null;
  onSavedDraftChange(next: SavedEditDraft | null): void;
  onMutationComplete(): void;
  onMutationBusyChange(busy: boolean): void;
  onPresenceRequired(): void;
  onPresenceRequiredCleanup(): void;
  onConnectionIssue(err: AppError): void;
  onOutcomeUnknown(message: string): void;
  onToast(
    message: string,
    severity: "success" | "warning" | "error",
    opts?: ToastOptions,
  ): void;
  onRefreshForeground(): Promise<void> | void;
  fetchLatestPendingByMemoryId?(memoryId: string): Promise<PendingReviewItemView | null>;
  onSelfHandled?(memoryId: string): void;
  onSupersedeRequired?(target: SupersedeTargetView, item: PendingReviewItemView): void;
  onAfterApproveSuccess?(item: PendingReviewItemView): Promise<void> | void;
  onAfterEditSuccess?(item: PendingReviewItemView): Promise<void> | void;
  onAfterDismissSuccess?(item: PendingReviewItemView): Promise<void> | void;
}

export interface SubmitApproveOptions {
  decision: SupersedeDecisionInput | null;
  staleLocked: boolean;
  bodySeen: boolean;
  bodyUnseenMessage?: string;
  supersedeApplyDisabledReason?: string | null;
}

export interface SubmitEditOptions {
  decision: SupersedeDecisionInput | null;
  staleLocked: boolean;
  /** Whether the user has scrolled to / viewed the original body end (Blocking #1b). */
  bodySeen: boolean;
  /** Whether the user has seen the body end inside the current editor session (Blocking #1b/#1c). */
  editorBodySeen: boolean;
  bodyUnseenMessage?: string;
  supersedeApplyDisabledReason?: string | null;
}

export interface SubmitDismissOptions {
  staleLocked: boolean;
}

/**
 * Shared pending-review mutation controller used by BOTH PendingReviewsPage and ConversationsPage
 * (§14.5): presence verification error handling, `expected_state`, conflict preservation & rebase,
 * `outcome_unknown` (never retried), in-memory draft handling, and full-body-seen enforcement.
 */
export function usePendingReviewSubmit({
  transport,
  savedDraft,
  onSavedDraftChange,
  onMutationComplete,
  onMutationBusyChange,
  onPresenceRequired,
  onPresenceRequiredCleanup,
  onConnectionIssue,
  onOutcomeUnknown,
  onToast,
  onRefreshForeground,
  fetchLatestPendingByMemoryId,
  onSelfHandled,
  onSupersedeRequired,
  onAfterApproveSuccess,
  onAfterEditSuccess,
  onAfterDismissSuccess,
}: UsePendingReviewSubmitParams) {
  const [submitting, setSubmitting] = useState<boolean>(false);
  const submittingRef = useRef<boolean>(false);
  const mountedRef = useRef<boolean>(true);
  const savedDraftRef = useRef<SavedEditDraft | null>(savedDraft);

  // Section C: Track mount state in useLayoutEffect so unmount on mask synchronously sets
  // `mountedRef.current = false` before any settling async mutation can fire post-unmount reads!
  useLayoutEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  useEffect(() => {
    return () => {
      onMutationBusyChange(false);
    };
  }, [onMutationBusyChange]);

  useLayoutEffect(() => {
    submittingRef.current = submitting;
  }, [submitting]);

  useEffect(() => {
    onMutationBusyChange(submitting);
  }, [onMutationBusyChange, submitting]);

  useLayoutEffect(() => {
    savedDraftRef.current = savedDraft;
  }, [savedDraft]);

  const updateSavedDraft = useCallback(
    (next: SavedEditDraft | null) => {
      savedDraftRef.current = next;
      onSavedDraftChange(next);
    },
    [onSavedDraftChange],
  );

  const handleOperationError = useCallback(
    (
      rawErr: unknown,
      opts: { isEditSave?: boolean; editMemoryId?: string } = {},
    ) => {
      const err = toMutationError(rawErr);
      if (err.kind === "presence_required") {
        onPresenceRequiredCleanup();
        onPresenceRequired();
        return;
      }
      if (err.kind === "outcome_unknown") {
        if (opts.isEditSave && opts.editMemoryId) {
          onSelfHandled?.(opts.editMemoryId);
          const curDraft = savedDraftRef.current;
          if (curDraft && curDraft.memoryId === opts.editMemoryId) {
            updateSavedDraft({ ...curDraft, unknownOutcomeNotice: true });
          }
        }
        onOutcomeUnknown(presentAppError(err).body);
        if (mountedRef.current) {
          void onRefreshForeground();
        }
        return;
      }
      if (isConnectionOrProtocolError(err)) {
        onConnectionIssue(err);
      }
      const presented = presentAppError(err);
      onToast(presented.body, err.kind === "presence_cancelled" ? "warning" : "error", {
        neutralWhenMasked: presented.body,
      });
      if (
        mountedRef.current &&
        presented.requiresRefresh &&
        !isConnectionOrProtocolError(err) &&
        !opts.isEditSave
      ) {
        void onRefreshForeground();
      }
    },
    [
      onConnectionIssue,
      onOutcomeUnknown,
      onPresenceRequired,
      onPresenceRequiredCleanup,
      onRefreshForeground,
      onSelfHandled,
      onToast,
      updateSavedDraft,
    ],
  );

  const loadConflictProposal = useCallback(
    async (memoryId: string) => {
      try {
        const [latestHead, latestPending] = await Promise.all([
          fetchHeadDetail(transport, memoryId),
          fetchLatestPendingByMemoryId
            ? fetchLatestPendingByMemoryId(memoryId).catch((err) => {
                if (toReadError(err).kind === "presence_required") {
                  throw err;
                }
                return null;
              })
            : Promise.resolve(null),
        ]);
        if (!mountedRef.current) return;
        if (!latestHead) {
          onToast(CONFLICT_LATEST_UNREADABLE, "warning");
          return;
        }
        const curDraft = savedDraftRef.current;
        if (curDraft && curDraft.memoryId === memoryId) {
          updateSavedDraft({
            ...curDraft,
            conflictLatest: latestHead,
            conflictPendingItem: latestPending,
            unknownOutcomeNotice: false,
          });
        }
      } catch (rawErr) {
        if (!mountedRef.current) return;
        if (toReadError(rawErr).kind === "presence_required") {
          onPresenceRequired();
          return;
        }
        onToast(CONFLICT_LATEST_UNREADABLE, "warning");
      }
    },
    [fetchLatestPendingByMemoryId, onPresenceRequired, onToast, transport, updateSavedDraft],
  );

  const submitApprove = useCallback(
    async (item: PendingReviewItemView, opts: SubmitApproveOptions): Promise<boolean> => {
      if (submittingRef.current || opts.staleLocked) {
        return false;
      }
      if (!opts.bodySeen) {
        onToast(opts.bodyUnseenMessage ?? "请先看完整段正文后再批准。", "warning");
        return false;
      }
      if (opts.decision?.kind === "apply" && opts.supersedeApplyDisabledReason !== null && opts.supersedeApplyDisabledReason !== undefined) {
        onToast(opts.supersedeApplyDisabledReason, "warning");
        return false;
      }

      const targetVersion = resolveDisplayedVersion(item);
      setSubmitting(true);
      submittingRef.current = true;
      try {
        const outcome = await transport.approve(buildApproveRequest(item, opts.decision));
        const activeNow = isEffectiveActiveNow(
          targetVersion.validFrom,
          targetVersion.validTo,
          targetVersion.expiresAt,
        );
        const fb = handleApproveOutcome(outcome, targetVersion.title, { activeNow });
        onToast(fb.message, fb.severity, {
          neutralWhenMasked: fb.succeeded
            ? "批准已完成，验证后可查看最新状态。"
            : "未能完成批准，验证后可查看详情。",
        });
        if (!mountedRef.current) return fb.succeeded;
        if (fb.supersedeTarget) {
          onSupersedeRequired?.(fb.supersedeTarget, item);
        }
        if (fb.succeeded) {
          onSelfHandled?.(item.memory_id);
          onMutationComplete();
          await onAfterApproveSuccess?.(item);
          return true;
        }
        if (fb.needsRefresh) {
          await onRefreshForeground();
        }
        return false;
      } catch (err) {
        handleOperationError(err);
        return false;
      } finally {
        submittingRef.current = false;
        if (mountedRef.current) {
          setSubmitting(false);
        }
      }
    },
    [
      handleOperationError,
      onAfterApproveSuccess,
      onMutationComplete,
      onRefreshForeground,
      onSelfHandled,
      onSupersedeRequired,
      onToast,
      transport,
    ],
  );

  const submitEditAndApprove = useCallback(
    async (
      item: PendingReviewItemView,
      draft: MemoryEditDraft,
      opts: SubmitEditOptions,
    ): Promise<boolean> => {
      if (submittingRef.current || opts.staleLocked) {
        return false;
      }
      if (opts.decision?.kind === "apply" && opts.supersedeApplyDisabledReason !== null && opts.supersedeApplyDisabledReason !== undefined) {
        onToast(opts.supersedeApplyDisabledReason, "warning");
        return false;
      }
      if (!draft.title.trim() || !draft.body.trim()) {
        onToast("标题和正文不能为空。", "error");
        return false;
      }

      const targetVersion = resolveDisplayedVersion(item);
      const expectedState = expectedStateFromPending(item);
      const curSavedDraft = savedDraftRef.current;
      const draftBasePending =
        curSavedDraft && curSavedDraft.memoryId === item.memory_id
          ? (curSavedDraft.basePending ?? null)
          : null;
      // Round 4 Blocker #2 + Round 5 Rule 2 (shared by PendingReviewsPage & ConversationsPage):
      // Refuse to send mixed-version or stale-base requests if expectedVersion, expectedContentHash,
      // `expected_state.head_version_id`, or `savedDraft.basePending` differs from `item`; handle
      // as conflict immediately without calling `editAndApprove`.
      if (
        draft.expectedVersion !== targetVersion.versionId ||
        draft.expectedContentHash !== targetVersion.contentHash ||
        (item.needs_approval && draft.expectedVersion !== expectedState.head_version_id) ||
        (draftBasePending !== null && !pendingSnapshotsEqual(draftBasePending, item))
      ) {
        onToast("这条记忆刚刚发生变化，你的修改已保留。请核对最新版本后再决定。", "warning", {
          neutralWhenMasked: "记忆刚发生变化，修改未提交。",
        });
        if (mountedRef.current) {
          await loadConflictProposal(item.memory_id);
        }
        return false;
      }

      // Blocking #1b (shared by PendingReviewsPage & ConversationsPage, plus NB #2):
      // Saving edit-and-approve ALWAYS requires seeing the body end (either on the original
      // proposal OR inside the editor textarea for the current edit session), regardless of
      // whether the body was edited!
      if (!opts.bodySeen && !opts.editorBodySeen) {
        onToast(
          opts.bodyUnseenMessage ?? "请先看完正文末尾（或在编辑框里滚到正文末尾）后再保存。",
          "warning",
        );
        return false;
      }

      setSubmitting(true);
      submittingRef.current = true;
      try {
        const outcome = await transport.editAndApprove(
          buildEditAndApproveRequest(item, draft, opts.decision),
        );
        const activeNow = isEffectiveActiveNow(
          targetVersion.validFrom,
          targetVersion.validTo,
          targetVersion.expiresAt,
        );
        const fb = handleEditAndApproveOutcome(outcome, draft.title, { activeNow });
        onToast(fb.message, fb.severity, {
          neutralWhenMasked: fb.succeeded
            ? "修改已保存并批准，验证后可查看最新状态。"
            : "未能保存修改，验证后可查看详情。",
        });
        if (!mountedRef.current) return fb.succeeded;
        if (fb.supersedeTarget) {
          onSupersedeRequired?.(fb.supersedeTarget, item);
        }
        if (fb.succeeded) {
          onSelfHandled?.(item.memory_id);
          updateSavedDraft(null);
          onMutationComplete();
          await onAfterEditSuccess?.(item);
          return true;
        }
        if (fb.versionConflict) {
          await loadConflictProposal(item.memory_id);
          return false;
        }
        if (fb.needsRefresh && !fb.keepDraft) {
          await onRefreshForeground();
        }
        return false;
      } catch (rawErr) {
        const err = toMutationError(rawErr);
        if (isMemoryChangedError(err)) {
          onToast("这条记忆刚刚发生变化，你的修改已保留。请核对最新版本后再决定。", "warning", {
            neutralWhenMasked: "记忆刚发生变化，修改未提交。",
          });
          if (mountedRef.current) {
            await loadConflictProposal(item.memory_id);
          }
          return false;
        }
        handleOperationError(rawErr, { isEditSave: true, editMemoryId: item.memory_id });
        return false;
      } finally {
        submittingRef.current = false;
        if (mountedRef.current) {
          setSubmitting(false);
        }
      }
    },
    [
      handleOperationError,
      loadConflictProposal,
      onAfterEditSuccess,
      onMutationComplete,
      onRefreshForeground,
      onSelfHandled,
      onSupersedeRequired,
      onToast,
      transport,
      updateSavedDraft,
    ],
  );

  const submitDismiss = useCallback(
    async (item: PendingReviewItemView, opts: SubmitDismissOptions): Promise<boolean> => {
      if (submittingRef.current || opts.staleLocked) {
        return false;
      }
      const targetVersion = resolveDisplayedVersion(item);
      setSubmitting(true);
      submittingRef.current = true;
      try {
        const outcome = await transport.dismiss(buildDismissRequest(item));
        const fb = handleDismissOutcome(outcome, targetVersion.title);
        onToast(fb.message, fb.severity, {
          neutralWhenMasked: fb.succeeded
            ? "驳回已完成，验证后可查看最新状态。"
            : "未能完成驳回，验证后可查看详情。",
        });
        if (!mountedRef.current) return fb.succeeded;
        if (fb.succeeded) {
          onSelfHandled?.(item.memory_id);
          onMutationComplete();
          await onAfterDismissSuccess?.(item);
          return true;
        }
        if (fb.needsRefresh) {
          await onRefreshForeground();
        }
        return false;
      } catch (err) {
        handleOperationError(err);
        return false;
      } finally {
        submittingRef.current = false;
        if (mountedRef.current) {
          setSubmitting(false);
        }
      }
    },
    [
      handleOperationError,
      onAfterDismissSuccess,
      onMutationComplete,
      onRefreshForeground,
      onSelfHandled,
      onToast,
      transport,
    ],
  );

  return {
    submitting,
    setSubmitting,
    submittingRef,
    mountedRef,
    savedDraftRef,
    updateSavedDraft,
    handleOperationError,
    loadConflictProposal,
    submitApprove,
    submitEditAndApprove,
    submitDismiss,
  };
}
