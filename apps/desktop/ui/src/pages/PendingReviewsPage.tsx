import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import type { ToastOptions } from "../App";
import type { DesktopTransport } from "../api/types";
import type {
  AppError,
  EvidenceSummaryView,
  MemoryDetailView,
  PendingReviewItemView,
  ProjectSummaryView,
  SupersedeDecisionInput,
  SupersedeTargetView,
} from "../bindings";
import { BatchResultPanel, type BatchOperationResult } from "../components/BatchResultPanel";
import { RouteMissingView } from "../components/ConnectionView";
import { ConfirmDialog } from "../components/ConfirmDialog";
import {
  DiffBodyView,
  isBodyDiffLayoutSettled,
  type DiffDisplayMode,
} from "../components/DiffBodyView";
import { EventContextBlock } from "../components/EventContextBlock";
import { Icon } from "../components/Icon";
import { MarkdownView } from "../components/MarkdownView";
import {
  InlineEditor,
  isDraftDirty,
  nextEditSessionId,
  type SavedEditDraft,
} from "../components/InlineEditor";
import { VirtualList } from "../components/VirtualList";
import { useEvidenceContexts } from "../hooks/useEvidenceContexts";
import { usePendingList, type PendingListFetchedEvent } from "../hooks/usePendingList";
import {
  buildRebasedConflictDraft,
  usePendingReviewSubmit,
} from "../hooks/usePendingReviewSubmit";
import { useSupersedeTarget } from "../hooks/useSupersedeTarget";
import { presentAppError, toReadError } from "../utils/error";
import type { ConversationTarget, ReviewReturnState } from "../utils/navigation";
import { expectedStateFromPending, pendingSnapshotsEqual } from "../utils/expectedState";
import { reconcileSavedDraftConflictEvidence } from "../utils/purgedEvidence";
import {
  categoryIcon,
  categoryLabel,
  formatLocalDate,
  formatLocalDateTime,
  projectDisplayName,
  providerLabel,
  sourceStateLabel,
} from "../utils/format";
import {
  handleArchiveOutcome,
  handleBatchDismissOutcome,
  handleDismissArchiveOutcome,
  handleRevokeOutcome,
} from "../utils/outcomes";
import { copyDraftText } from "../utils/copyDraft";
import {
  batchDisableReason,
  batchDismissDisableReason,
  checkBodyEndVisible,
  classifyPendingKind,
  collectWhyReasons,
  computeUpdateFieldDiffs,
  draftFromDisplayed,
  evidenceHasNonHumanAuthor,
  hasEvidenceWarning,
  evidenceWarningTitle,
  pendingKindLabel,
  pruneBatchDismissSelection,
  pruneBatchSelection,
  resolveDisplayedVersion,
  type BatchSnapshot,
} from "../utils/pendingView";

interface PendingReviewsPageProps {
  transport: DesktopTransport;
  projects: readonly ProjectSummaryView[];
  projectsKnown?: boolean;
  refreshToken: number;
  reconnectToken: number;
  initialFocusMemoryId: string | null;
  onConsumeFocusMemoryId(): void;
  onPendingTotalChange(total: number): void;
  onMutationComplete(): void;
  onMutationBusyChange(busy: boolean): void;
  onPresenceRequired(): void;
  onConnectionIssue(err: AppError): void;
  onOutcomeUnknown(message: string): void;
  onToast(
    message: string,
    severity: "success" | "warning" | "error",
    opts?: ToastOptions,
  ): void;
  savedDraft: SavedEditDraft | null;
  onSavedDraftChange(next: SavedEditDraft | null): void;
  batchResult: BatchOperationResult | null;
  batchResultTitles: ReadonlyMap<string, string>;
  onBatchResultChange(
    result: BatchOperationResult | null,
    titles?: ReadonlyMap<string, string>,
  ): void;
  diffViewMode?: DiffDisplayMode;
  onDiffViewModeChange?(mode: DiffDisplayMode): void;
  initialBatchMode?: boolean;
  initialBackgroundOnly?: boolean;
  onConsumeInitialBackgroundOnly?(): void;
  initialEditMode?: boolean;
  restoreState?: ReviewReturnState | null;
  onConsumeRestoreState?(): void;
  onOpenConversation?(target: ConversationTarget, returnState: ReviewReturnState): void;
}

export function PendingReviewsPage({
  transport,
  projects,
  projectsKnown = false,
  refreshToken,
  reconnectToken,
  initialFocusMemoryId,
  onConsumeFocusMemoryId,
  onPendingTotalChange,
  onMutationComplete,
  onMutationBusyChange,
  onPresenceRequired,
  onConnectionIssue,
  onOutcomeUnknown,
  onToast,
  savedDraft,
  onSavedDraftChange,
  batchResult,
  batchResultTitles,
  onBatchResultChange,
  diffViewMode,
  onDiffViewModeChange,
  initialBatchMode = false,
  initialBackgroundOnly = false,
  onConsumeInitialBackgroundOnly,
  initialEditMode = false,
  restoreState = null,
  onConsumeRestoreState,
  onOpenConversation,
}: PendingReviewsPageProps) {
  const [rawProjectFilter, setProjectFilter] = useState<string>(
    restoreState?.projectFilter ?? "all",
  );
  const projectFilter =
    projectsKnown &&
    rawProjectFilter !== "all" &&
    rawProjectFilter !== "global" &&
    !projects.some((p) => p.project_id === rawProjectFilter)
      ? "all"
      : rawProjectFilter;
  const [providerFilter, setProviderFilter] = useState<string>(
    restoreState?.providerFilter ?? "all",
  );
  const [backgroundOnly, setBackgroundOnly] = useState<boolean>(
    restoreState?.backgroundOnly ?? initialBackgroundOnly,
  );
  const pendingRestoreScrollRef = useRef<number | null>(restoreState?.scrollTop ?? null);
  const restoreTargetMemoryIdRef = useRef<string | null>(restoreState?.memoryId ?? null);

  // Snapshot currently displayed in the detail pane (never silently swapped by background refresh).
  const [displayedItem, setDisplayedItem] = useState<PendingReviewItemView | null>(null);
  const [staleNotice, setStaleNotice] = useState<"changed" | "removed" | null>(null);
  const [latestReplacement, setLatestReplacement] = useState<PendingReviewItemView | null>(null);
  /** The saved draft's memory was looked up and is no longer pending, with nothing on screen. */
  const [draftLeftPending, setDraftLeftPending] = useState<boolean>(false);
  const [missingFocusNotice, setMissingFocusNotice] = useState<string | null>(null);
  // Bumped on every selection so per-item reads restart even for the same item or target.
  const [selectionEpoch, setSelectionEpoch] = useState<number>(0);

  // Full-body-seen tracking keyed by `${memory_id}:${displayed.versionId}` (§12.4)
  // and per-edit-session editor body-seen tracking keyed by `${memoryId}:${expectedVersion}:${editSessionId}` (Blocking #1b/#1c).
  const [seenVersions, setSeenVersions] = useState<Set<string>>(() => new Set());
  const [seenEditorBodies, setSeenEditorBodies] = useState<Set<string>>(() => new Set());
  const [diffLayoutTick, setDiffLayoutTick] = useState<number>(0);
  const handleDiffLayoutSettled = useCallback(() => {
    setDiffLayoutTick((n) => n + 1);
  }, []);

  // Multi-select batch approval or batch dismiss state (mutually exclusive with each other and editing).
  const [batchMode, setBatchMode] = useState<null | "approve" | "dismiss">(
    initialBatchMode ? "approve" : null,
  );
  const batchModeRef = useRef<null | "approve" | "dismiss">(batchMode);
  const [selectedSnapshots, setSelectedSnapshots] = useState<Map<string, BatchSnapshot>>(
    () => new Map(),
  );

  const [pendingSupersedeOverride, setPendingSupersedeOverride] =
    useState<SupersedeTargetView | null>(null);
  const [bodyRaw, setBodyRaw] = useState<boolean>(false);
  const [supersedeRaw, setSupersedeRaw] = useState<boolean>(false);

  // Operation state & confirmation dialogs.
  const [pendingConfirm, setPendingConfirm] = useState<
    | { kind: "discard_edit"; onProceed: () => void }
    | { kind: "dismiss_session"; provider: string; nativeSessionId: string }
    | { kind: "batch_dismiss" }
    | null
  >(null);

  const detailScrollRef = useRef<HTMLDivElement | null>(null);
  const bodyEndRef = useRef<HTMLDivElement | null>(null);
  const initialEditAppliedRef = useRef<boolean>(false);
  const displayedItemRef = useRef<PendingReviewItemView | null>(null);
  const selectedSnapshotsRef = useRef<Map<string, BatchSnapshot>>(selectedSnapshots);
  const seenVersionsRef = useRef<Set<string>>(seenVersions);
  const selfHandledIdsRef = useRef<Set<string>>(new Set());
  const handledFocusIdRef = useRef<string | null>(null);
  const initialFocusRef = useRef<string | null>(initialFocusMemoryId);
  const listItemsRef = useRef<PendingReviewItemView[]>([]);
  const listActionsRef = useRef<{
    loadList: (opts?: {
      background?: boolean;
      selectNextAfterId?: string;
      stayOnMemoryId?: string;
    }) => Promise<void>;
    fetchSingleByMemoryId: (id: string) => Promise<PendingReviewItemView | null>;
    prependIfMissing: (item: PendingReviewItemView) => void;
    clearList: () => void;
  } | null>(null);
  const applySelectionRef = useRef<
    (
      nextItem: PendingReviewItemView | null,
      opts?: { preserveSavedDraft?: boolean; clearMissingFocus?: boolean },
    ) => void
  >(() => {});

  const handlePresenceRequiredCleanup = useCallback(() => {
    listActionsRef.current?.clearList();
    applySelectionRef.current(null, { preserveSavedDraft: true });
  }, []);

  const handleRefreshForeground = useCallback(async () => {
    await listActionsRef.current?.loadList({ background: false });
  }, []);

  const handleFetchLatestPending = useCallback(async (memoryId: string) => {
    return listActionsRef.current ? listActionsRef.current.fetchSingleByMemoryId(memoryId) : null;
  }, []);

  const handleSelfHandled = useCallback((memoryId: string) => {
    selfHandledIdsRef.current.add(memoryId);
  }, []);

  const handleSupersedeRequired = useCallback((target: SupersedeTargetView) => {
    setPendingSupersedeOverride(target);
  }, []);

  const handleAfterPendingSuccess = useCallback(async (item: PendingReviewItemView) => {
    await listActionsRef.current?.loadList({ selectNextAfterId: item.memory_id });
  }, []);

  const {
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
  } = usePendingReviewSubmit({
    transport,
    savedDraft,
    onSavedDraftChange,
    onMutationComplete,
    onMutationBusyChange,
    onPresenceRequired,
    onPresenceRequiredCleanup: handlePresenceRequiredCleanup,
    onConnectionIssue,
    onOutcomeUnknown,
    onToast,
    onRefreshForeground: handleRefreshForeground,
    fetchLatestPendingByMemoryId: handleFetchLatestPending,
    onSelfHandled: handleSelfHandled,
    onSupersedeRequired: handleSupersedeRequired,
    onAfterApproveSuccess: handleAfterPendingSuccess,
    onAfterEditSuccess: handleAfterPendingSuccess,
    onAfterDismissSuccess: handleAfterPendingSuccess,
  });

  useLayoutEffect(() => {
    displayedItemRef.current = displayedItem;
  }, [displayedItem]);

  useEffect(() => {
    if (restoreState) {
      onConsumeRestoreState?.();
    }
  }, [onConsumeRestoreState, restoreState]);

  useEffect(() => {
    if (initialBackgroundOnly) {
      onConsumeInitialBackgroundOnly?.();
    }
  }, [initialBackgroundOnly, onConsumeInitialBackgroundOnly]);

  useLayoutEffect(() => {
    batchModeRef.current = batchMode;
  }, [batchMode]);

  useLayoutEffect(() => {
    initialFocusRef.current = initialFocusMemoryId ?? restoreTargetMemoryIdRef.current;
  }, [initialFocusMemoryId]);

  useLayoutEffect(() => {
    selectedSnapshotsRef.current = selectedSnapshots;
  }, [selectedSnapshots]);

  useLayoutEffect(() => {
    seenVersionsRef.current = seenVersions;
  }, [seenVersions]);

  // Unified editing state derived directly from App-owned `savedDraft` (Blocking #8).
  const editing = Boolean(
    displayedItem && savedDraft && savedDraft.memoryId === displayedItem.memory_id,
  );
  const editDraft = editing ? savedDraft!.draft : null;
  const editBaseline = editing ? savedDraft!.baseline : null;
  const conflictLatest = editing ? savedDraft!.conflictLatest : null;
  const conflictPendingItem = editing ? (savedDraft!.conflictPendingItem ?? null) : null;
  const unknownOutcomeNotice = editing ? Boolean(savedDraft!.unknownOutcomeNotice) : false;
  /** Unsaved text whose proposal is confirmed no longer pending; nothing is selected meanwhile. */
  const orphanDraft = !displayedItem && draftLeftPending ? savedDraft : null;
  const isDirty = Boolean(
    savedDraft &&
      (editing || !displayedItem) &&
      isDraftDirty(savedDraft.draft, savedDraft.baseline),
  );

  const markVersionSeen = useCallback((memoryId: string, versionId: string) => {
    const key = `${memoryId}:${versionId}`;
    setSeenVersions((prev) => {
      if (prev.has(key)) return prev;
      const next = new Set(prev);
      next.add(key);
      return next;
    });
  }, []);

  const markEditorBodySeen = useCallback((seenKey: string) => {
    setSeenEditorBodies((prev) => {
      if (prev.has(seenKey)) return prev;
      const next = new Set(prev);
      next.add(seenKey);
      return next;
    });
  }, []);

  const displayedVersion = useMemo(
    () => (displayedItem ? resolveDisplayedVersion(displayedItem) : null),
    [displayedItem],
  );

  const activeSupersedeTarget = pendingSupersedeOverride ?? displayedItem?.pending_supersede ?? null;

  const handleEvidenceMemoryChanged = useCallback(() => {
    setStaleNotice("changed");
    onToast("记忆内容刚发生变化，请重新加载核对。", "warning");
  }, [onToast]);

  const {
    evidenceContexts,
    loadEvidenceContext,
    collapseEvidenceContext,
    resetEvidenceContexts,
  } = useEvidenceContexts({
    transport,
    displayedItem,
    displayedVersion,
    selectionEpoch,
    onPresenceRequired,
    onConnectionIssue,
    onMemoryChanged: handleEvidenceMemoryChanged,
  });

  const {
    supersedeState,
    verifiedSupersedeDetail,
    supersedeApplyDisabledReason,
    retrySupersedeTarget,
    resetSupersedeTarget,
  } = useSupersedeTarget({
    transport,
    target: activeSupersedeTarget,
    selectionEpoch,
    onPresenceRequired,
    onConnectionIssue,
  });

  const applySelection = useCallback(
    (
      nextItem: PendingReviewItemView | null,
      opts: { preserveSavedDraft?: boolean; clearMissingFocus?: boolean } = {},
    ) => {
      if (nextItem) {
        selfHandledIdsRef.current.delete(nextItem.memory_id);
      }
      resetEvidenceContexts();
      resetSupersedeTarget();

      setDisplayedItem(nextItem);
      setSelectionEpoch((n) => n + 1);
      setBodyRaw(false);
      setSupersedeRaw(false);
      setStaleNotice(null);
      setLatestReplacement(null);
      setDraftLeftPending(false);
      if (opts.clearMissingFocus !== false) {
        setMissingFocusNotice(null);
      }
      if (!opts.preserveSavedDraft && savedDraftRef.current !== null) {
        updateSavedDraft(null);
      }
      setPendingSupersedeOverride(null);
    },
    [resetEvidenceContexts, resetSupersedeTarget, savedDraftRef, updateSavedDraft],
  );

  useLayoutEffect(() => {
    applySelectionRef.current = applySelection;
  }, [applySelection]);

  const handleListFetched = useCallback(
    async (event: PendingListFetchedEvent) => {
      const { items: fetchedItems, total, isBg, selectNextAfterId, stayOnMemoryId, isCurrent } =
        event;

      if (projectFilter === "all" && providerFilter === "all" && !backgroundOnly) {
        onPendingTotalChange(total);
      }

      // Blocking #7 & §11.4: Prune any batch selections whose version, hash, or expected_state changed.
      const pruned =
        batchModeRef.current === "dismiss"
          ? pruneBatchDismissSelection(selectedSnapshotsRef.current, fetchedItems)
          : pruneBatchSelection(
              selectedSnapshotsRef.current,
              fetchedItems,
              seenVersionsRef.current,
            );
      if (pruned.removedTitles.length > 0) {
        setSelectedSnapshots(pruned.next);
        onToast(
          `有 ${pruned.removedTitles.length} 条已勾选的记忆已变化或不再符合批量条件，已自动取消勾选。`,
          "warning",
        );
      }

      const fetchSingle = listActionsRef.current?.fetchSingleByMemoryId;
      const prependIfMissing = listActionsRef.current?.prependIfMissing;
      const current = displayedItemRef.current;

      // Round 5 Rule 3: Synchronously scrub purged quotes from any open conflict snapshot when the
      // same memory appears in the refreshed list with the same version (if absent from the list,
      // leave untouched because it may simply be on a later page).
      const activeDraftForConflict = savedDraftRef.current;
      if (
        activeDraftForConflict &&
        (activeDraftForConflict.conflictLatest || activeDraftForConflict.conflictPendingItem)
      ) {
        const freshInList =
          fetchedItems.find((it) => it.memory_id === activeDraftForConflict.memoryId) ?? null;
        const reconciled = reconcileSavedDraftConflictEvidence(activeDraftForConflict, {
          freshPending: freshInList,
          absentMeansLeftPending: false,
          sessionTextPurged: false,
        });
        if (reconciled !== activeDraftForConflict) {
          updateSavedDraft(reconciled);
        }
      }

      // C3: Explicit jump target from MemoriesPage ("去看提议"), SearchPage, or Back restore.
      const focusId = initialFocusRef.current;
      if (focusId) {
        handledFocusIdRef.current = focusId;
        const wasRestore = restoreTargetMemoryIdRef.current === focusId;
        restoreTargetMemoryIdRef.current = null;
        let target = fetchedItems.find((it) => it.memory_id === focusId) ?? null;
        if (!target && fetchSingle) {
          target = await fetchSingle(focusId);
          if (!isCurrent()) return;
        }
        onConsumeFocusMemoryId();
        if (target) {
          prependIfMissing?.(target);
          applySelection(target, {
            preserveSavedDraft: savedDraftRef.current?.memoryId === target.memory_id,
          });
          if (wasRestore && pendingRestoreScrollRef.current !== null) {
            const targetScroll = pendingRestoreScrollRef.current;
            pendingRestoreScrollRef.current = null;
            window.requestAnimationFrame(() => {
              if (detailScrollRef.current) {
                detailScrollRef.current.scrollTop = targetScroll;
              }
            });
          }
        } else {
          pendingRestoreScrollRef.current = null;
          const saved = savedDraftRef.current;
          if (
            saved?.memoryId === focusId &&
            (saved.unknownOutcomeNotice || isDraftDirty(saved.draft, saved.baseline))
          ) {
            // The proposal is gone but its unsaved text is not: let the user copy or discard it.
            applySelection(null, { preserveSavedDraft: true });
            setDraftLeftPending(true);
            return;
          }
          applySelection(null, { clearMissingFocus: false });
          setMissingFocusNotice("这条提议已处理");
        }
        return;
      }

      // A8 & Blocking #8: Restore an unfinished App-held draft after foreground reload/re-verify.
      const pendingSaved = savedDraftRef.current;
      // With nothing on screen (remounted after re-verification) a background refresh must follow
      // the same path, or it would select another item and drop the preserved draft.
      if (pendingSaved && (!isBg || !current)) {
        let target = fetchedItems.find((it) => it.memory_id === pendingSaved.memoryId) ?? null;
        if (!target && fetchSingle) {
          target = await fetchSingle(pendingSaved.memoryId);
          if (!isCurrent()) return;
          // The user discarded this draft (and may be editing another one) while it was looked up.
          if (savedDraftRef.current?.memoryId !== pendingSaved.memoryId) return;
        }
        if (target) {
          prependIfMissing?.(target);
          setBatchMode(null);
          setSelectedSnapshots(new Map());
          applySelection(target, { preserveSavedDraft: true });
          return;
        }
        // If our own save hit outcome_unknown, NEVER claim "已在别处处理完" and keep draft! (#8)
        if (pendingSaved.unknownOutcomeNotice) {
          if (current && current.memory_id === pendingSaved.memoryId) {
            return;
          }
          // Even if remounted, do not wipe draft or emit a misleading "handled elsewhere" toast.
          applySelection(null, { preserveSavedDraft: true });
          setDraftLeftPending(true);
          return;
        }
        // Only clear an untouched draft; if dirty, keep the displayed item, or with nothing on
        // screen the preserved-draft panel, so the user decides.
        if (isDraftDirty(pendingSaved.draft, pendingSaved.baseline)) {
          if (current && current.memory_id === pendingSaved.memoryId) {
            setStaleNotice("removed");
            setLatestReplacement(fetchedItems[0] ?? null);
          } else {
            applySelection(null, { preserveSavedDraft: true });
            setDraftLeftPending(true);
          }
          return;
        }
        onToast("之前正在编辑的待审提议已在别处处理完。", "warning");
        updateSavedDraft(null);
      }

      // B4: Stay on the same item after dismissing only its archive proposal.
      if (stayOnMemoryId) {
        let updated = fetchedItems.find((it) => it.memory_id === stayOnMemoryId) ?? null;
        if (!updated && fetchSingle) {
          updated = await fetchSingle(stayOnMemoryId);
          if (!isCurrent()) return;
        }
        if (updated) {
          applySelection(updated);
          return;
        }
      }

      if (selectNextAfterId) {
        const prevList = listItemsRef.current;
        const prevIdx = prevList.findIndex((it) => it.memory_id === selectNextAfterId);
        const candidateIds =
          prevIdx >= 0
            ? [
                ...prevList.slice(prevIdx + 1).map((it) => it.memory_id),
                ...prevList.slice(0, prevIdx).map((it) => it.memory_id),
              ]
            : [];
        const nextFound =
          candidateIds
            .map((id) => fetchedItems.find((it) => it.memory_id === id))
            .find((it): it is PendingReviewItemView => it !== undefined) ??
          fetchedItems[0] ??
          null;
        applySelection(nextFound);
        return;
      }

      if (current) {
        if (isBg && selfHandledIdsRef.current.has(current.memory_id)) {
          return;
        }

        let updated = fetchedItems.find((it) => it.memory_id === current.memory_id) ?? null;

        // C1: Verify with targeted lookup before concluding removed on background refresh.
        if (!updated && isBg && fetchSingle) {
          updated = await fetchSingle(current.memory_id);
          if (!isCurrent()) return;
        }

        if (!updated) {
          if (isBg) {
            if (!selfHandledIdsRef.current.has(current.memory_id)) {
              setStaleNotice("removed");
              setLatestReplacement(fetchedItems[0] ?? null);
            }
          } else {
            applySelection(fetchedItems[0] ?? null);
          }
        } else if (!pendingSnapshotsEqual(current, updated)) {
          if (isBg) {
            setStaleNotice("changed");
            setLatestReplacement(updated);
          } else {
            applySelection(updated);
          }
        }
      } else {
        const first = fetchedItems[0] ?? null;
        applySelection(first);
        if (first && initialEditMode && !initialEditAppliedRef.current) {
          initialEditAppliedRef.current = true;
          const d = draftFromDisplayed(resolveDisplayedVersion(first));
          setBatchMode(null);
          setSelectedSnapshots(new Map());
          updateSavedDraft({
            memoryId: first.memory_id,
            editSessionId: nextEditSessionId(),
            draft: d,
            baseline: d,
            basePending: first,
            conflictLatest: null,
          });
        }
      }
    },
    [
      applySelection,
      backgroundOnly,
      initialEditMode,
      onConsumeFocusMemoryId,
      onPendingTotalChange,
      onToast,
      projectFilter,
      providerFilter,
      savedDraftRef,
      updateSavedDraft,
    ],
  );

  const handlePresenceRequiredList = useCallback(() => {
    applySelection(null, { preserveSavedDraft: true });
    onPresenceRequired();
  }, [applySelection, onPresenceRequired]);

  const handleBackgroundFilterUnsupported = useCallback(() => {
    applySelection(null, { preserveSavedDraft: true });
  }, [applySelection]);

  const {
    items,
    nextCursor,
    loading,
    loadingMore,
    pageError,
    routeMissing,
    backgroundFilterUnsupported,
    loadList,
    loadMore,
    retryLoad,
    fetchSingleByMemoryId,
    prependIfMissing,
    replaceItemInList,
    clearList,
  } = usePendingList({
    transport,
    projectFilter,
    providerFilter,
    backgroundOnly,
    refreshToken,
    reconnectToken,
    submittingRef,
    hasDisplayedItem: () => displayedItemRef.current !== null,
    onFetched: handleListFetched,
    onBackgroundFilterUnsupported: handleBackgroundFilterUnsupported,
    onPresenceRequired: handlePresenceRequiredList,
    onConnectionIssue,
    onToast,
  });

  useLayoutEffect(() => {
    listItemsRef.current = items;
  }, [items]);

  useLayoutEffect(() => {
    listActionsRef.current = {
      loadList,
      fetchSingleByMemoryId,
      prependIfMissing,
      clearList,
    };
  }, [clearList, fetchSingleByMemoryId, loadList, prependIfMissing]);

  // Handle a new jump target arriving while PendingReviewsPage is already mounted (C3).
  useEffect(() => {
    if (!initialFocusMemoryId || initialFocusMemoryId === handledFocusIdRef.current) {
      return;
    }
    let cancelled = false;
    void Promise.resolve().then(() => {
      if (!cancelled) {
        void loadList({ background: false });
      }
    });
    return () => {
      cancelled = true;
    };
  }, [initialFocusMemoryId, loadList]);

  // Track body-end visibility for the displayed version (§12.4).
  useLayoutEffect(() => {
    if (!displayedItem || !displayedVersion || editing) {
      return;
    }
    const root = detailScrollRef.current;
    const sentinel = bodyEndRef.current;
    if (!root || !sentinel) {
      return;
    }

    const memId = displayedItem.memory_id;
    const verId = displayedVersion.versionId;
    const wrap = sentinel.parentElement;

    const checkNow = () => {
      if (!isBodyDiffLayoutSettled(wrap)) {
        return;
      }
      if (checkBodyEndVisible(root, sentinel)) {
        markVersionSeen(memId, verId);
      }
    };

    checkNow();
    root.addEventListener("scroll", checkNow, { passive: true });
    window.addEventListener("resize", checkNow);

    let observer: IntersectionObserver | null = null;
    if (typeof IntersectionObserver !== "undefined") {
      observer = new IntersectionObserver(
        (entries) => {
          if (entries.some((e) => e.isIntersecting)) {
            checkNow();
          }
        },
        { root, threshold: 0.1 },
      );
      observer.observe(sentinel);
    }

    let resizeObserver: ResizeObserver | null = null;
    if (wrap && typeof ResizeObserver !== "undefined") {
      resizeObserver = new ResizeObserver(checkNow);
      resizeObserver.observe(wrap);
    }

    return () => {
      root.removeEventListener("scroll", checkNow);
      window.removeEventListener("resize", checkNow);
      observer?.disconnect();
      resizeObserver?.disconnect();
    };
  }, [
    bodyRaw,
    diffLayoutTick,
    diffViewMode,
    displayedItem,
    displayedVersion,
    editing,
    markVersionSeen,
  ]);

  const guardDirtyAction = useCallback(
    (proceed: () => void) => {
      if (isDirty) {
        setPendingConfirm({ kind: "discard_edit", onProceed: proceed });
      } else {
        proceed();
      }
    },
    [isDirty],
  );

  const staleLocked = staleNotice !== null;
  const isCurrentBodySeen = Boolean(
    displayedItem &&
      displayedVersion &&
      seenVersions.has(`${displayedItem.memory_id}:${displayedVersion.versionId}`),
  );
  const currentEditorSeenKey =
    editing && savedDraft
      ? `${savedDraft.memoryId}:${savedDraft.draft.expectedVersion}:${savedDraft.editSessionId ?? 0}`
      : null;
  const isCurrentEditorBodySeen = Boolean(
    currentEditorSeenKey && seenEditorBodies.has(currentEditorSeenKey),
  );

  const doApprove = useCallback(
    async (decision: SupersedeDecisionInput | null) => {
      if (!displayedItem || !displayedVersion) {
        return;
      }
      await submitApprove(displayedItem, {
        decision,
        staleLocked,
        bodySeen: isCurrentBodySeen,
        bodyUnseenMessage: "请先看完正文末尾后再批准。",
        supersedeApplyDisabledReason,
      });
    },
    [
      displayedItem,
      displayedVersion,
      isCurrentBodySeen,
      staleLocked,
      submitApprove,
      supersedeApplyDisabledReason,
    ],
  );

  const doDismiss = useCallback(async () => {
    if (!displayedItem || !displayedVersion) {
      return;
    }
    await submitDismiss(displayedItem, { staleLocked });
  }, [displayedItem, displayedVersion, staleLocked, submitDismiss]);

  const doConfirmArchive = useCallback(async () => {
    if (!displayedItem || !displayedVersion || submitting || staleLocked) {
      return;
    }
    const targetItem = displayedItem;
    const targetVersion = displayedVersion;
    setSubmitting(true);
    try {
      const outcome = await transport.archive({
        memory_id: targetItem.memory_id,
        expected_version: targetItem.head_version_id,
        expected_state: expectedStateFromPending(targetItem),
        reason: targetItem.pending_archive_proposal?.reason ?? "确认归档提议",
      });
      const fb = handleArchiveOutcome(outcome, targetVersion.title);
      onToast(fb.message, fb.severity, {
        neutralWhenMasked: fb.succeeded
          ? "归档已完成，验证后可查看最新状态。"
          : "未能完成归档，验证后可查看详情。",
      });
      if (!mountedRef.current) return;
      if (fb.succeeded) {
        selfHandledIdsRef.current.add(targetItem.memory_id);
        onMutationComplete();
        await loadList({ selectNextAfterId: targetItem.memory_id });
      } else if (fb.needsRefresh) {
        await loadList({ background: false });
      }
    } catch (err) {
      handleOperationError(err);
    } finally {
      if (mountedRef.current) {
        setSubmitting(false);
      }
    }
  }, [
    displayedItem,
    displayedVersion,
    handleOperationError,
    loadList,
    mountedRef,
    onMutationComplete,
    onToast,
    setSubmitting,
    staleLocked,
    submitting,
    transport,
  ]);

  const doKeepArchive = useCallback(
    async (stayOnItem = false) => {
      if (!displayedItem || !displayedVersion || submitting || staleLocked) {
        return;
      }
      const targetItem = displayedItem;
      const targetVersion = displayedVersion;
      setSubmitting(true);
      try {
        const outcome = await transport.dismissArchive({
          memory_id: targetItem.memory_id,
          expected_state: expectedStateFromPending(targetItem),
          reason: null,
        });
        const fb = handleDismissArchiveOutcome(outcome, targetVersion.title);
        onToast(fb.message, fb.severity, {
          neutralWhenMasked: fb.succeeded
            ? "已取消归档提议，验证后可查看最新状态。"
            : "未能取消归档提议，验证后可查看详情。",
        });
        if (!mountedRef.current) return;
        if (fb.succeeded) {
          if (!stayOnItem) {
            selfHandledIdsRef.current.add(targetItem.memory_id);
          }
          onMutationComplete();
          if (stayOnItem) {
            await loadList({ stayOnMemoryId: targetItem.memory_id });
          } else {
            await loadList({ selectNextAfterId: targetItem.memory_id });
          }
        } else if (fb.needsRefresh) {
          await loadList({ background: false });
        }
      } catch (err) {
        handleOperationError(err);
      } finally {
        if (mountedRef.current) {
          setSubmitting(false);
        }
      }
    },
    [
      displayedItem,
      displayedVersion,
      handleOperationError,
      loadList,
      mountedRef,
      onMutationComplete,
      onToast,
      setSubmitting,
      staleLocked,
      submitting,
      transport,
    ],
  );

  const doRevokeStale = useCallback(async () => {
    if (!displayedItem || !displayedVersion || submitting || staleLocked) {
      return;
    }
    const targetItem = displayedItem;
    const targetVersion = displayedVersion;
    setSubmitting(true);
    try {
      const outcome = await transport.revoke({
        memory_id: targetItem.memory_id,
        expected_state: expectedStateFromPending(targetItem),
        reason: "原话依据已失效，撤销生效",
      });
      const fb = handleRevokeOutcome(outcome, targetVersion.title);
      onToast(fb.message, fb.severity, {
        neutralWhenMasked: fb.succeeded
          ? "已撤销生效，验证后可查看最新状态。"
          : "未能撤销生效，验证后可查看详情。",
      });
      if (!mountedRef.current) return;
      if (fb.succeeded) {
        selfHandledIdsRef.current.add(targetItem.memory_id);
        onMutationComplete();
        await loadList({ selectNextAfterId: targetItem.memory_id });
      } else if (fb.needsRefresh) {
        await loadList({ background: false });
      }
    } catch (err) {
      handleOperationError(err);
    } finally {
      if (mountedRef.current) {
        setSubmitting(false);
      }
    }
  }, [
    displayedItem,
    displayedVersion,
    handleOperationError,
    loadList,
    mountedRef,
    onMutationComplete,
    onToast,
    setSubmitting,
    staleLocked,
    submitting,
    transport,
  ]);

  const doSaveEdit = useCallback(
    async (decision: SupersedeDecisionInput | null) => {
      if (!displayedItem || !displayedVersion || !editDraft) {
        return;
      }
      await submitEditAndApprove(displayedItem, editDraft, {
        decision,
        staleLocked,
        bodySeen: isCurrentBodySeen,
        editorBodySeen: isCurrentEditorBodySeen,
        bodyUnseenMessage: "请先看完正文末尾（或在编辑框里滚到正文末尾）后再保存。",
        supersedeApplyDisabledReason,
      });
    },
    [
      displayedItem,
      displayedVersion,
      editDraft,
      isCurrentBodySeen,
      isCurrentEditorBodySeen,
      staleLocked,
      submitEditAndApprove,
      supersedeApplyDisabledReason,
    ],
  );

  // Blocking #1: Switch conflict base to the FULL latest proposal, discarding any prior supersede
  // target/decision and reloading evidence & supersede target while preserving user's draft text.
  const handleAdoptConflictBase = useCallback(
    (latestHead: MemoryDetailView) => {
      if (!displayedItem || !savedDraft || !editDraft) return;
      const { fullLatestItem, nextSavedDraft } = buildRebasedConflictDraft(
        displayedItem,
        editDraft,
        latestHead,
        conflictPendingItem,
      );
      replaceItemInList(fullLatestItem);
      applySelection(fullLatestItem, { preserveSavedDraft: true });
      updateSavedDraft(nextSavedDraft);
      onToast(
        fullLatestItem.pending_supersede
          ? "已切换到完整最新版本作为基础，请重新核对取代目标后再提交。"
          : "已切换到完整最新版本作为修改基础，可重新提交。",
        "success",
      );
    },
    [
      applySelection,
      conflictPendingItem,
      displayedItem,
      editDraft,
      onToast,
      replaceItemInList,
      savedDraft,
      updateSavedDraft,
    ],
  );

  const doBatchApprove = async () => {
    if (selectedSnapshots.size === 0 || submitting || editing) {
      return;
    }
    const entries = Array.from(selectedSnapshots.values());
    const titles = new Map(entries.map((e) => [e.memory_id, e.title]));
    setSubmitting(true);
    try {
      const result = await transport.batchApprove({
        items: entries.map((e) => ({
          memory_id: e.memory_id,
          version_id: e.version_id,
          content_hash: e.content_hash,
          expected_state: e.expected_state,
        })),
        reason: null,
      });
      for (const r of result.results) {
        if (r.result.status === "approved") {
          selfHandledIdsRef.current.add(r.memory_id);
        }
      }
      onBatchResultChange({ kind: "approve", result }, titles);
      if (result.stopped_on_unknown) {
        onOutcomeUnknown("批量批准中途出现结果未知，已停止提交剩余条目，请核对结果。");
      } else {
        const okCount = result.results.filter((r) => r.result.status === "approved").length;
        const msg = `批量处理完成：已批准 ${okCount} / ${result.results.length} 条。`;
        onToast(msg, "success", { neutralWhenMasked: msg });
      }
      if (!mountedRef.current) return;
      setSelectedSnapshots(new Map());
      onMutationComplete();
      await loadList({ background: false });
    } catch (err) {
      handleOperationError(err);
    } finally {
      if (mountedRef.current) {
        setSubmitting(false);
      }
    }
  };

  const doBatchDismiss = async () => {
    if (selectedSnapshots.size === 0 || submitting || editing || batchMode !== "dismiss") {
      return;
    }
    const entries = Array.from(selectedSnapshots.values());
    const titles = new Map(entries.map((e) => [e.memory_id, e.title]));
    setSubmitting(true);
    try {
      const result = await transport.batchDismiss({
        items: entries.map((e) => ({
          memory_id: e.memory_id,
          version_id: e.version_id,
          expected_state: e.expected_state,
        })),
        reason: null,
      });
      for (const r of result.results) {
        if (r.result.status === "dismissed") {
          selfHandledIdsRef.current.add(r.memory_id);
        }
      }
      onBatchResultChange({ kind: "dismiss", result }, titles);
      if (result.stopped_on_unknown) {
        onOutcomeUnknown("批量驳回中途出现结果未知，已停止提交剩余条目，请核对结果。");
      } else {
        const okCount = result.results.filter((r) => r.result.status === "dismissed").length;
        const msg = `批量驳回完成：已驳回 ${okCount} / ${result.results.length} 条。`;
        onToast(msg, "success", { neutralWhenMasked: msg });
      }
      if (!mountedRef.current) return;
      setSelectedSnapshots(new Map());
      onMutationComplete();
      await loadList({ background: false });
    } catch (err) {
      handleOperationError(err);
    } finally {
      if (mountedRef.current) {
        setSubmitting(false);
        setPendingConfirm(null);
      }
    }
  };

  const doDismissSession = async (provider: string, nativeSessionId: string) => {
    if (submitting || staleLocked) return;
    setSubmitting(true);
    try {
      const outcome = await transport.dismissSession({
        provider,
        native_session_id: nativeSessionId,
        reason: null,
      });
      const fb = handleBatchDismissOutcome(outcome);
      onToast(fb.message, fb.severity, { neutralWhenMasked: fb.message });
      if (!mountedRef.current) return;
      if (fb.succeeded) {
        if (outcome.outcome === "completed") {
          for (const id of outcome.detail.memory_ids) {
            selfHandledIdsRef.current.add(id);
          }
        }
        onMutationComplete();
        await loadList({ background: false });
      }
    } catch (err) {
      handleOperationError(err);
    } finally {
      if (mountedRef.current) {
        setSubmitting(false);
        setPendingConfirm(null);
      }
    }
  };

  // Keyboard shortcuts (§6.2, §12.4): ArrowUp/Down, Enter (approve), Backspace (dismiss).
  // Bound in useLayoutEffect so staleNotice/submitting locks take effect immediately on commit
  // with zero post-commit race window (Section C).
  useLayoutEffect(() => {
    const onKeyDown = (e: KeyboardEvent) => {
      if (e.repeat || e.metaKey || e.ctrlKey || e.altKey || e.shiftKey) {
        return;
      }
      if (submitting || editing || pendingConfirm !== null || batchMode !== null) {
        return;
      }
      const checkEl = (node: EventTarget | null): boolean => {
        if (!(node instanceof HTMLElement)) return false;
        const tag = node.tagName;
        if (
          tag === "INPUT" ||
          tag === "TEXTAREA" ||
          tag === "SELECT" ||
          tag === "BUTTON" ||
          tag === "A"
        ) {
          return true;
        }
        if (node.isContentEditable) {
          return true;
        }
        return node.closest('[role="dialog"]') !== null;
      };
      if (checkEl(e.target) || checkEl(document.activeElement)) {
        return;
      }

      if (e.key === "ArrowDown" || e.key === "ArrowUp") {
        if (items.length === 0) return;
        e.preventDefault();
        const curIdx = displayedItem
          ? items.findIndex((it) => it.memory_id === displayedItem.memory_id)
          : -1;
        const delta = e.key === "ArrowDown" ? 1 : -1;
        const nextIdx =
          curIdx < 0 ? 0 : Math.max(0, Math.min(items.length - 1, curIdx + delta));
        const nextItem = items[nextIdx];
        if (nextItem && nextItem.memory_id !== displayedItem?.memory_id) {
          // A preserved draft is unsaved text too: same confirmation as clicking the row.
          guardDirtyAction(() => applySelection(nextItem));
        }
        return;
      }

      if (!displayedItem || staleNotice !== null) {
        return;
      }
      const kind = classifyPendingKind(displayedItem);
      if (
        e.key === "Enter" &&
        displayedItem.needs_approval &&
        kind !== "archive" &&
        !activeSupersedeTarget
      ) {
        e.preventDefault();
        void doApprove(null);
      } else if (e.key === "Backspace" && displayedItem.needs_approval && kind !== "archive") {
        e.preventDefault();
        void doDismiss();
      }
    };

    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, [
    activeSupersedeTarget,
    applySelection,
    batchMode,
    displayedItem,
    doApprove,
    doDismiss,
    editing,
    guardDirtyAction,
    items,
    pendingConfirm,
    staleNotice,
    submitting,
  ]);

  const knownProviders = useMemo(() => {
    const base = new Set(["claude_code", "codex", "antigravity"]);
    for (const it of items) {
      if (it.head_provider) base.add(it.head_provider);
    }
    return Array.from(base);
  }, [items]);

  const captureReturnState = useCallback((): ReviewReturnState => {
    return {
      memoryId: displayedItemRef.current?.memory_id ?? null,
      projectFilter,
      providerFilter,
      backgroundOnly,
      scrollTop: detailScrollRef.current?.scrollTop ?? 0,
    };
  }, [backgroundOnly, projectFilter, providerFilter]);

  const handleOpenEvidenceConversation = useCallback(
    async (ev: EvidenceSummaryView | null) => {
      if (!displayedItem || !displayedVersion || !onOpenConversation) return;
      const ret = captureReturnState();
      const slot = ev ? evidenceContexts[ev.ord] : undefined;

      // Matched evidence: jump straight to the exact matched event in its session (§14.1).
      if (ev && ev.source_state === "matched" && ev.event_id) {
        let sessionId = slot?.window?.session_id ?? null;
        if (!sessionId) {
          try {
            const res = await transport.eventContext({
              event_id: ev.event_id,
              session_id: null,
              before: 0,
              after: 0,
              text_from: 0,
            });
            if (res.outcome === "found") {
              sessionId = res.detail.session_id;
            }
          } catch (rawErr) {
            const err = toReadError(rawErr);
            if (err.kind === "presence_required") {
              onPresenceRequired();
              return;
            }
            onToast(presentAppError(err).body, "error");
            return;
          }
        }
        if (sessionId) {
          onOpenConversation(
            {
              sessionId,
              focusEventId: ev.event_id,
              focusMemoryId: displayedItem.memory_id,
              locationNote: null,
            },
            ret,
          );
          return;
        }
      }

      // Unmatched / non-matched / no evidence: locate by anchor or submitting session with explicit
      // non-source notice (§14.1).
      const nonSourceNote =
        "原话没有核对上，这里只按提交时的位置定位，不代表这条消息是原话出处。";
      if (slot?.window) {
        onOpenConversation(
          {
            sessionId: slot.window.session_id,
            focusEventId: slot.window.event.event_id,
            focusMemoryId: displayedItem.memory_id,
            locationNote: nonSourceNote,
          },
          ret,
        );
        return;
      }

      try {
        const detailRes = await transport.memoryDetail({
          memory_id: displayedItem.memory_id,
          version_id: displayedVersion.versionId,
        });
        if (detailRes.outcome === "found") {
          if (detailRes.detail.anchor) {
            onOpenConversation(
              {
                sessionId: detailRes.detail.anchor.session_id,
                focusEventId: detailRes.detail.anchor.event_id,
                focusMemoryId: displayedItem.memory_id,
                locationNote: nonSourceNote,
              },
              ret,
            );
            return;
          }
          if (detailRes.detail.version.session_id) {
            onOpenConversation(
              {
                sessionId: detailRes.detail.version.session_id,
                focusEventId: null,
                focusMemoryId: displayedItem.memory_id,
                locationNote: nonSourceNote,
              },
              ret,
            );
            return;
          }
        }
        onToast("找不到对应的对话会话（会话尚未入库、已删除或未记录会话信息）。", "warning");
      } catch (rawErr) {
        const err = toReadError(rawErr);
        if (err.kind === "presence_required") {
          onPresenceRequired();
          return;
        }
        onToast(presentAppError(err).body, "error");
      }
    },
    [
      captureReturnState,
      displayedItem,
      displayedVersion,
      evidenceContexts,
      onOpenConversation,
      onPresenceRequired,
      onToast,
      transport,
    ],
  );

  if (routeMissing) {
    return <RouteMissingView pageLabel="待审" onRetry={retryLoad} />;
  }

  const currentKind = displayedItem ? classifyPendingKind(displayedItem) : null;
  const whyReasons =
    displayedItem && displayedVersion ? collectWhyReasons(displayedItem, displayedVersion) : [];
  const updateFieldDiffs =
    displayedItem && displayedVersion
      ? computeUpdateFieldDiffs(displayedItem, displayedVersion)
      : [];
  const hasConcurrentArchiveProposal = Boolean(
    displayedItem &&
      displayedItem.needs_approval &&
      displayedItem.pending_archive_proposal !== null,
  );
  const singleEvidence =
    displayedVersion && displayedVersion.evidence.length === 1
      ? displayedVersion.evidence[0]!
      : null;
  const singleEvidenceSlot = singleEvidence ? evidenceContexts[singleEvidence.ord] : undefined;

  return (
    <section className="panes" aria-label="待审">
      <div className="list-pane">
        <div className="list-toolbar">
          <label className="filter-group">
            <span className="muted">项目</span>
            <select
              className="field field-compact"
              aria-label="按项目筛选待审"
              disabled={submitting}
              value={projectFilter}
              onChange={(e) => {
                const next = e.target.value;
                guardDirtyAction(() => {
                  updateSavedDraft(null);
                  if (selectedSnapshots.size > 0) {
                    setSelectedSnapshots(new Map());
                    onToast("筛选条件已变化，已清空先前的多选勾选。", "warning");
                  }
                  setProjectFilter(next);
                });
              }}
            >
              <option value="all">全部</option>
              <option value="global">全局</option>
              {projects.map((p) => (
                <option key={p.project_id} value={p.project_id}>
                  {p.name}
                </option>
              ))}
            </select>
          </label>

          <label className="filter-group">
            <span className="muted">来源</span>
            <select
              className="field field-compact"
              aria-label="按来源筛选待审"
              disabled={submitting}
              value={providerFilter}
              onChange={(e) => {
                const next = e.target.value;
                guardDirtyAction(() => {
                  updateSavedDraft(null);
                  if (selectedSnapshots.size > 0) {
                    setSelectedSnapshots(new Map());
                    onToast("筛选条件已变化，已清空先前的多选勾选。", "warning");
                  }
                  setProviderFilter(next);
                });
              }}
            >
              <option value="all">全部</option>
              {knownProviders.map((prov) => (
                <option key={prov} value={prov}>
                  {providerLabel(prov)}
                </option>
              ))}
            </select>
          </label>

          <button
            type="button"
            className="btn btn-subtle reflect-filter-btn"
            aria-pressed={backgroundOnly}
            disabled={submitting}
            onClick={() => {
              const next = !backgroundOnly;
              guardDirtyAction(() => {
                updateSavedDraft(null);
                if (selectedSnapshots.size > 0) {
                  setSelectedSnapshots(new Map());
                  onToast("筛选条件已变化，已清空先前的多选勾选。", "warning");
                }
                if (!next && batchMode === "dismiss") {
                  setBatchMode(null);
                }
                setBackgroundOnly(next);
              });
            }}
          >
            后台整理
          </button>

          <span className="list-toolbar-spacer" />

          {backgroundOnly && (
            <button
              type="button"
              className="btn btn-subtle"
              aria-pressed={batchMode === "dismiss"}
              disabled={
                submitting ||
                editing ||
                batchMode === "approve" ||
                backgroundFilterUnsupported
              }
              title={
                editing
                  ? "正在修改记忆，不能开启批量驳回"
                  : batchMode === "approve"
                    ? "正在多选批准，不能同时批量驳回"
                    : undefined
              }
              onClick={() => {
                if (editing || submitting || batchMode === "approve") return;
                setBatchMode((prev) => (prev === "dismiss" ? null : "dismiss"));
                setSelectedSnapshots(new Map());
              }}
            >
              {batchMode === "dismiss" ? "退出批量驳回" : "批量驳回"}
            </button>
          )}

          <button
            type="button"
            className="btn btn-subtle"
            aria-pressed={batchMode === "approve"}
            disabled={submitting || editing || batchMode === "dismiss"}
            title={
              editing
                ? "正在修改记忆，不能开启多选"
                : batchMode === "dismiss"
                  ? "正在批量驳回，不能同时多选批准"
                  : undefined
            }
            onClick={() => {
              if (editing || submitting || batchMode === "dismiss") return;
              setBatchMode((prev) => (prev === "approve" ? null : "approve"));
              setSelectedSnapshots(new Map());
            }}
          >
            {batchMode === "approve" ? "退出多选" : "多选"}
          </button>
        </div>

        {loading ? (
          <p className="list-empty">正在读取待审列表…</p>
        ) : backgroundFilterUnsupported ? (
          <div className="list-empty">
            <p className="tone-error">
              当前后台服务版本较旧，不支持按「后台整理」筛选。请先运行 silt setup 更新。
            </p>
            <button
              type="button"
              className="btn"
              onClick={() => {
                setBatchMode(null);
                setSelectedSnapshots(new Map());
                setBackgroundOnly(false);
              }}
            >
              查看全部待审
            </button>
          </div>
        ) : pageError ? (
          <div className="list-empty">
            <p className="tone-error">{presentAppError(pageError).body}</p>
            <button type="button" className="btn" onClick={retryLoad}>
              重试
            </button>
          </div>
        ) : items.length === 0 ? (
          <p className="list-empty">这里没有待审的内容。</p>
        ) : (
          <VirtualList
            items={items}
            estimateSize={84}
            ariaLabel="待审列表"
            getKey={(item) => item.memory_id}
            renderItem={(item) => {
              const kind = classifyPendingKind(item);
              const dv = resolveDisplayedVersion(item);
              const isBackground = item.background ?? false;
              const isSelected = selectedSnapshots.has(item.memory_id);
              const disableReason =
                batchMode === "dismiss"
                  ? batchDismissDisableReason(item, selectedSnapshots.size, isSelected)
                  : batchDisableReason(item, seenVersions, selectedSnapshots.size, isSelected);
              const isCurrent = displayedItem?.memory_id === item.memory_id;
              const projName = projectDisplayName(item.scope, item.project_id, projects);
              const submitterLine =
                kind === "archive" && item.pending_archive_proposal
                  ? `Agent 提议归档，${formatLocalDateTime(item.pending_archive_proposal.recorded_at)}`
                  : kind === "stale_effective" && dv.fromEffective
                    ? `已生效版本，${formatLocalDateTime(dv.recordedAt)}`
                    : `${providerLabel(dv.provider)}，${formatLocalDateTime(dv.recordedAt)}`;

              return (
                <div className="list-row-wrap">
                  {batchMode !== null && !editing && (
                    <input
                      type="checkbox"
                      className="checkbox-input"
                      checked={isSelected}
                      disabled={disableReason !== null || submitting || editing}
                      title={disableReason ?? `选中「${dv.title}」`}
                      aria-label={
                        disableReason
                          ? `${dv.title}（不可选：${disableReason}）`
                          : `选中「${dv.title}」`
                      }
                      onChange={() => {
                        if (editing || submitting) return;
                        setSelectedSnapshots((prev) => {
                          const next = new Map(prev);
                          if (next.has(item.memory_id)) {
                            next.delete(item.memory_id);
                          } else {
                            next.set(item.memory_id, {
                              memory_id: item.memory_id,
                              version_id: dv.versionId,
                              content_hash: dv.contentHash,
                              expected_state: expectedStateFromPending(item),
                              title: dv.title,
                            });
                          }
                          return next;
                        });
                      }}
                    />
                  )}
                  <button
                    type="button"
                    className="list-row"
                    disabled={submitting}
                    aria-current={isCurrent ? "true" : undefined}
                    onClick={() => {
                      if (submitting) return;
                      guardDirtyAction(() => applySelection(item));
                    }}
                  >
                    <Icon name={kind === "archive" ? "archive" : categoryIcon(dv.category)} />
                    <span className="list-row-main">
                      <span className="list-row-title ellipsis bidi-isolate">{dv.title}</span>
                      <span className="list-row-meta ellipsis bidi-isolate">
                        {pendingKindLabel(kind)}，{projName}
                      </span>
                      <span className="list-row-meta list-row-meta-with-badge">
                        <span className="list-row-meta-text">{submitterLine}</span>
                        {isBackground && <span className="reflect-badge">后台整理</span>}
                      </span>
                    </span>
                    {hasEvidenceWarning(item) && (
                      <span
                        className="list-row-trailing list-row-warning"
                        title={evidenceWarningTitle(item)}
                      >
                        <Icon name="warning" size={16} />
                      </span>
                    )}
                  </button>
                </div>
              );
            }}
            footer={
              nextCursor ? (
                <div className="list-load-more">
                  <button
                    type="button"
                    className="btn"
                    disabled={loadingMore || submitting}
                    onClick={() => void loadMore()}
                  >
                    {loadingMore ? "正在加载…" : "加载更多"}
                  </button>
                </div>
              ) : null
            }
          />
        )}

        {batchMode === "approve" && !editing && (
          <div className="batch-footer">
            <p className="muted">
              看完正文末尾的新记忆才能勾选，一次最多 20 条。更新已有记忆、取代或归档提议需单独处理。
            </p>
            <button
              type="button"
              className="btn btn-primary"
              disabled={selectedSnapshots.size === 0 || submitting || editing}
              onClick={() => void doBatchApprove()}
            >
              {submitting ? "正在提交…" : `批准所选 ${selectedSnapshots.size} 条`}
            </button>
          </div>
        )}

        {batchMode === "dismiss" && !editing && (
          <div className="batch-footer">
            <p className="muted">
              勾选要一起驳回的后台整理提议，一次最多 20 条，逐条提交并报告结果。
            </p>
            <button
              type="button"
              className="btn btn-danger"
              disabled={selectedSnapshots.size === 0 || submitting || editing}
              onClick={() => setPendingConfirm({ kind: "batch_dismiss" })}
            >
              {submitting ? "正在提交…" : `驳回所选 ${selectedSnapshots.size} 条`}
            </button>
          </div>
        )}
      </div>

      {displayedItem && displayedVersion ? (
        <div className="detail-pane">
          <div ref={detailScrollRef} className="detail-scroll" tabIndex={-1}>
            <div className="detail-content">
              {batchResult && (
                <BatchResultPanel
                  result={batchResult}
                  titlesById={batchResultTitles}
                  onClose={() => onBatchResultChange(null)}
                />
              )}

              {staleNotice && (
                <div className="notice-card notice-warning" role="alert">
                  <Icon name="warning" className="notice-icon-warn" />
                  <div className="notice-body">
                    <p className="notice-title">
                      {staleNotice === "changed"
                        ? "这条记忆刚才在别处发生了变化"
                        : "这条提议已在别处处理完"}
                    </p>
                    <p className="muted">
                      {staleNotice === "changed" && isDirty
                        ? "你的修改已完整保留，暂时不能保存。请先核对最新版本，再决定是否接着改。"
                        : staleNotice === "changed"
                          ? "当前仍保留你刚才看到的内容，已暂停此条操作，请重新加载最新内容后再决定。"
                          : "当前仍保留你刚才看到的内容，已暂停此条操作，可切换到下一条待审。"}
                    </p>
                  </div>
                  <button
                    type="button"
                    className="btn"
                    disabled={submitting}
                    onClick={() => {
                      // §12.4: a refresh never costs the user unfinished text. Show the latest
                      // version next to the draft instead of asking to discard it.
                      if (staleNotice === "changed" && isDirty) {
                        void loadConflictProposal(displayedItem.memory_id);
                        return;
                      }
                      guardDirtyAction(() => {
                        if (latestReplacement) {
                          applySelection(latestReplacement);
                        } else {
                          updateSavedDraft(null);
                          void loadList({ background: false });
                        }
                      });
                    }}
                  >
                    {staleNotice !== "changed"
                      ? "查看下一条"
                      : isDirty
                        ? "核对最新版本"
                        : "加载最新内容"}
                  </button>
                </div>
              )}

              {hasConcurrentArchiveProposal && displayedItem.pending_archive_proposal && (
                <div className="notice-card notice-warning" role="status">
                  <Icon name="archive" className="notice-icon-warn" />
                  <div className="notice-body">
                    <p className="notice-title">同时有一条归档提议</p>
                    <p className="muted bidi-isolate">
                      Agent 提议归档这条记忆（
                      {formatLocalDateTime(displayedItem.pending_archive_proposal.recorded_at)}）。
                      {displayedItem.pending_archive_proposal.reason
                        ? `理由：${displayedItem.pending_archive_proposal.reason}`
                        : "未附带归档理由。"}
                    </p>
                  </div>
                  <div className="notice-actions">
                    <button
                      type="button"
                      className="btn"
                      disabled={submitting || staleLocked}
                      onClick={() => void doKeepArchive(true)}
                    >
                      保留
                    </button>
                    <button
                      type="button"
                      className="btn"
                      disabled={submitting || staleLocked}
                      onClick={() => void doConfirmArchive()}
                    >
                      确认归档
                    </button>
                  </div>
                </div>
              )}

              <div className="detail-header">
                <h2 className="detail-title bidi-isolate">{displayedVersion.title}</h2>
                <p className="detail-meta-row">
                  <span className="bidi-isolate">
                    {projectDisplayName(displayedItem.scope, displayedItem.project_id, projects)}的
                    {categoryLabel(displayedVersion.category)}
                  </span>
                  <span>·</span>
                  <span>{pendingKindLabel(currentKind!)}</span>
                  <span>·</span>
                  <span>
                    {currentKind === "archive" && displayedItem.pending_archive_proposal
                      ? `Agent 提议归档（${formatLocalDateTime(displayedItem.pending_archive_proposal.recorded_at)}）`
                      : currentKind === "stale_effective" && displayedVersion.fromEffective
                        ? `当前生效版本（${formatLocalDateTime(displayedVersion.recordedAt)} 记录）`
                        : `${providerLabel(displayedVersion.provider)} ${formatLocalDateTime(displayedVersion.recordedAt)} 提交`}
                  </span>
                  {(displayedItem.background ?? false) && (
                    <>
                      <span>·</span>
                      <span className="reflect-badge">后台整理</span>
                    </>
                  )}
                </p>

                {(displayedItem.background ?? false) && (
                  <p className="muted reflect-detail-note">
                    这条提议是后台整理归纳的，下面是你当时的原话。
                  </p>
                )}

                {displayedVersion.stance === "rejected" && (
                  <p className="rejected-banner">
                    <Icon name="prohibited" />
                    <span>不要采用。这是一条标记为否定的做法。</span>
                  </p>
                )}
              </div>

              {displayedVersion.hiddenChars && (
                <div className="notice-card notice-warning" role="status">
                  <Icon name="warning" className="notice-icon-warn" />
                  <div className="notice-body">
                    <p className="notice-title">已自动过滤不可见字符或控制字符</p>
                    <p className="muted">
                      原始数据里包含隐藏字符，显示时已去除，请在批准前仔细核对正文与原话。
                    </p>
                  </div>
                </div>
              )}

              {!editing && updateFieldDiffs.length > 0 && (
                <div className="field-diff-card" aria-label="其他字段变化">
                  <h3 className="detail-section-title">除正文外的改动</h3>
                  {updateFieldDiffs.map((row) => (
                    <div
                      key={row.label}
                      className={row.danger ? "field-diff-row field-diff-danger" : "field-diff-row"}
                    >
                      <span className="field-diff-label">{row.label}</span>
                      {row.danger && <Icon name="prohibited" size={16} />}
                      <span className="bidi-isolate">原来：{row.before}</span>
                      <span>→</span>
                      <span className="bidi-isolate">改成：{row.after}</span>
                      {row.note && <span>（{row.note}）</span>}
                    </div>
                  ))}
                </div>
              )}

              <div className="body-sentinel-wrap">
                {editing && editDraft && editBaseline ? (
                  <InlineEditor
                    draft={editDraft}
                    baseline={editBaseline}
                    basePending={savedDraft?.basePending ?? displayedItem}
                    disabled={submitting}
                    conflictLatest={conflictLatest}
                    conflictPendingItem={conflictPendingItem}
                    unknownOutcomeNotice={unknownOutcomeNotice}
                    scrollContainerRef={detailScrollRef}
                    seenKey={currentEditorSeenKey ?? undefined}
                    onBodyEndSeen={() => {
                      if (currentEditorSeenKey) {
                        markEditorBodySeen(currentEditorSeenKey);
                      }
                    }}
                    onChange={(nextDraft) => {
                      updateSavedDraft({
                        ...savedDraft!,
                        draft: nextDraft,
                      });
                    }}
                    onAdoptConflictBase={handleAdoptConflictBase}
                  />
                ) : displayedItem.effective_detail && currentKind === "update" ? (
                  <DiffBodyView
                    key={`${displayedItem.memory_id}:${displayedVersion.versionId}:${selectionEpoch}`}
                    oldBody={displayedItem.effective_detail.body}
                    newBody={displayedVersion.body}
                    oldCaption={`${formatLocalDate(displayedItem.effective_detail.recorded_at)}生效的版本`}
                    mode={diffViewMode}
                    onModeChange={onDiffViewModeChange}
                    onLayoutSettled={handleDiffLayoutSettled}
                  />
                ) : (
                  <div className="body-card">
                    <div className="body-card-header">
                      <h3 className="muted">正文</h3>
                      <button
                        type="button"
                        className={
                          bodyRaw ? "btn btn-compact btn-selected" : "btn btn-compact"
                        }
                        aria-pressed={bodyRaw}
                        onClick={() => setBodyRaw((prev) => !prev)}
                      >
                        原文
                      </button>
                    </div>
                    <MarkdownView content={displayedVersion.body} raw={bodyRaw} />
                  </div>
                )}

                <div ref={bodyEndRef} className="body-end-sentinel" aria-hidden="true" />
              </div>

              {activeSupersedeTarget && (
                <div className="detail-section">
                  <h3 className="detail-section-title">将会取代以下记忆</h3>
                  <div className="body-card-muted">
                    {supersedeState.status === "loading" ? (
                      <p className="muted">正在读取目标记忆内容…</p>
                    ) : verifiedSupersedeDetail ? (
                      <>
                        <div className="body-card-header">
                          <p className="notice-title bidi-isolate">
                            {verifiedSupersedeDetail.version.title}
                          </p>
                          <button
                            type="button"
                            className={
                              supersedeRaw ? "btn btn-compact btn-selected" : "btn btn-compact"
                            }
                            aria-pressed={supersedeRaw}
                            onClick={() => setSupersedeRaw((prev) => !prev)}
                          >
                            原文
                          </button>
                        </div>
                        <MarkdownView
                          content={verifiedSupersedeDetail.version.body}
                          raw={supersedeRaw}
                          className="md-muted"
                        />
                        <p className="muted">
                          {verifiedSupersedeDetail.pinned_at !== null
                            ? "已锁定，需先解除锁定才能被取代。"
                            : "批准时可选择「批准并取代」或「只批准」。"}
                        </p>
                      </>
                    ) : (
                      <>
                        <p className="tone-error">
                          {supersedeState.error ?? "未读到目标记忆内容，无法确认取代对象。"}
                        </p>
                        <p className="muted">
                          目标记忆尚未读到，暂不能点击「批准并取代」；你可以重试读取，或选择「只批准」。
                        </p>
                        <div>
                          <button
                            type="button"
                            className="btn"
                            disabled={submitting}
                            onClick={retrySupersedeTarget}
                          >
                            重试读取目标记忆
                          </button>
                        </div>
                      </>
                    )}
                  </div>
                </div>
              )}

              {displayedVersion.reason.trim().length > 0 && (
                <div className="detail-section">
                  <h3 className="detail-section-title">提交时写的理由</h3>
                  <p className="bidi-isolate">{displayedVersion.reason}</p>
                </div>
              )}

              <div className="detail-section">
                <h3 className="detail-section-title">为什么要你来定</h3>
                {whyReasons.length === 1 ? (
                  <p className="bidi-isolate">{whyReasons[0]}</p>
                ) : (
                  <ul className="reason-list">
                    {whyReasons.map((reason, idx) => (
                      <li key={idx} className="bidi-isolate">
                        {reason}
                      </li>
                    ))}
                  </ul>
                )}
              </div>

              <div className="detail-section">
                <div className="detail-section-header">
                  <h3 className="detail-section-title">
                    依据的原话
                    {displayedVersion.evidence.length > 1
                      ? `（共 ${displayedVersion.evidence.length} 条）`
                      : ""}
                  </h3>
                  <div className="notice-actions">
                    {onOpenConversation && (singleEvidence || displayedVersion.evidence.length === 0) && (
                      <button
                        type="button"
                        className="link-btn"
                        disabled={submitting}
                        onClick={() =>
                          guardDirtyAction(() => {
                            void handleOpenEvidenceConversation(singleEvidence);
                          })
                        }
                      >
                        查看整段对话
                      </button>
                    )}
                    {singleEvidence && singleEvidenceSlot?.open && singleEvidenceSlot.window && (
                      <button
                        type="button"
                        className="link-btn"
                        onClick={() =>
                          void loadEvidenceContext(
                            displayedItem,
                            displayedVersion,
                            singleEvidence,
                            !singleEvidenceSlot.expanded,
                          )
                        }
                      >
                        {singleEvidenceSlot.expanded ? "收起前后对话" : "查看更多前后对话"}
                      </button>
                    )}
                  </div>
                </div>

                {displayedVersion.evidence.length === 0 ? (
                  <p className="muted">提交时没有附带原话。</p>
                ) : (
                  <div className="evidence-item-stack">
                    {displayedVersion.evidence.map((ev, idx) => {
                      const slot = evidenceContexts[ev.ord];
                      const isOpen = slot?.open === true;
                      const isExpanded = slot?.expanded === true;
                      const isNonHuman = evidenceHasNonHumanAuthor(ev);
                      const isMatched = ev.source_state === "matched";
                      const showQuoteHeader =
                        !isMatched || !isOpen || (isNonHuman && !slot?.window);

                      return (
                        <div key={ev.ord} className="evidence-box">
                          {displayedVersion.evidence.length > 1 && (
                            <div className="evidence-subbar">
                              <span className="muted">
                                依据 {idx + 1}
                                {!isOpen ? ` · ${sourceStateLabel(ev.source_state)}` : ""}
                              </span>
                              <div className="notice-actions">
                                {onOpenConversation && (
                                  <button
                                    type="button"
                                    className="link-btn"
                                    disabled={submitting}
                                    onClick={() =>
                                      guardDirtyAction(() => {
                                        void handleOpenEvidenceConversation(ev);
                                      })
                                    }
                                  >
                                    查看整段对话
                                  </button>
                                )}
                                {isOpen && slot?.window && (
                                  <button
                                    type="button"
                                    className="link-btn"
                                    onClick={() =>
                                      void loadEvidenceContext(
                                        displayedItem,
                                        displayedVersion,
                                        ev,
                                        !isExpanded,
                                      )
                                    }
                                  >
                                    {isExpanded ? "收起更多前后对话" : "查看更多前后对话"}
                                  </button>
                                )}
                                <button
                                  type="button"
                                  className="link-btn"
                                  onClick={() => {
                                    if (isOpen) {
                                      collapseEvidenceContext(ev.ord);
                                    } else {
                                      void loadEvidenceContext(
                                        displayedItem,
                                        displayedVersion,
                                        ev,
                                        false,
                                      );
                                    }
                                  }}
                                >
                                  {isOpen ? "收起前后对话" : "查看前后对话"}
                                </button>
                              </div>
                            </div>
                          )}

                          {showQuoteHeader && (
                            <div className="evidence-quote-header">
                              <p className="muted">
                                {displayedVersion.fromEffective
                                  ? "记忆依据的原话"
                                  : (displayedItem.background ?? false)
                                    ? "后台整理依据的原话"
                                    : `${providerLabel(displayedVersion.provider)} 提交时写的原话`}
                              </p>
                              {ev.quote && (
                                <p className="evidence-quote-text bidi-isolate">「{ev.quote}」</p>
                              )}
                              {!isMatched ? (
                                <p className="evidence-status-row">
                                  <Icon name="warning" className="notice-icon-warn" />
                                  <span>{sourceStateLabel(ev.source_state)}</span>
                                </p>
                              ) : isNonHuman ? (
                                <p className="warning-caption">
                                  <Icon name="warning" size={16} className="notice-icon-warn" />
                                  <span>原话对得上，但这句不是你说的</span>
                                </p>
                              ) : (
                                <p className="muted">{sourceStateLabel(ev.source_state)}</p>
                              )}
                            </div>
                          )}

                          {isOpen &&
                            (slot?.loading ? (
                              <p className="list-empty">正在读取前后对话…</p>
                            ) : slot?.window ? (
                              <EventContextBlock
                                window={slot.window}
                                highlightMatchedEventId={isMatched ? ev.event_id : null}
                                highlightQuote={isMatched ? ev.quote : null}
                              />
                            ) : (
                              <p className="list-empty">
                                {slot?.message ?? "无法加载对应的前后对话。"}
                              </p>
                            ))}
                        </div>
                      );
                    })}
                  </div>
                )}
              </div>
            </div>
          </div>

          <div className="action-bar">
            {editing ? (
              activeSupersedeTarget ? (
                <>
                  <button
                    type="button"
                    className="btn btn-primary"
                    disabled={submitting || staleLocked || supersedeApplyDisabledReason !== null}
                    title={supersedeApplyDisabledReason ?? undefined}
                    onClick={() =>
                      void doSaveEdit({
                        kind: "apply",
                        expected_target_effective_version:
                          activeSupersedeTarget.effective_version_id,
                      })
                    }
                  >
                    保存并取代
                  </button>
                  <button
                    type="button"
                    className="btn"
                    disabled={submitting || staleLocked}
                    onClick={() => void doSaveEdit({ kind: "decline" })}
                  >
                    只保存不取代
                  </button>
                  <button
                    type="button"
                    className="btn"
                    disabled={submitting}
                    onClick={() => guardDirtyAction(() => updateSavedDraft(null))}
                  >
                    取消修改
                  </button>
                </>
              ) : (
                <>
                  <button
                    type="button"
                    className="btn btn-primary"
                    disabled={submitting || staleLocked}
                    onClick={() => void doSaveEdit(null)}
                  >
                    {submitting ? "正在保存…" : "保存并批准"}
                  </button>
                  <button
                    type="button"
                    className="btn"
                    disabled={submitting}
                    onClick={() => guardDirtyAction(() => updateSavedDraft(null))}
                  >
                    取消修改
                  </button>
                </>
              )
            ) : currentKind === "archive" ? (
              <>
                <button
                  type="button"
                  className="btn btn-primary btn-wide"
                  disabled={submitting || staleLocked}
                  onClick={() => void doConfirmArchive()}
                >
                  确认归档
                </button>
                <button
                  type="button"
                  className="btn"
                  disabled={submitting || staleLocked}
                  onClick={() => void doKeepArchive(false)}
                >
                  保留
                </button>
              </>
            ) : currentKind === "stale_effective" ? (
              <>
                <button
                  type="button"
                  className="btn btn-primary btn-wide"
                  disabled={submitting || staleLocked}
                  onClick={() => void doApprove(null)}
                >
                  重新确认
                </button>
                <button
                  type="button"
                  className="btn"
                  disabled={submitting || staleLocked}
                  onClick={() => void doRevokeStale()}
                >
                  撤销生效
                </button>
              </>
            ) : (
              <>
                {activeSupersedeTarget ? (
                  <>
                    <button
                      type="button"
                      className="btn btn-primary"
                      disabled={submitting || staleLocked || supersedeApplyDisabledReason !== null}
                      title={supersedeApplyDisabledReason ?? undefined}
                      onClick={() =>
                        void doApprove({
                          kind: "apply",
                          expected_target_effective_version:
                            activeSupersedeTarget.effective_version_id,
                        })
                      }
                    >
                      批准并取代
                    </button>
                    <button
                      type="button"
                      className="btn"
                      disabled={submitting || staleLocked}
                      onClick={() => void doApprove({ kind: "decline" })}
                    >
                      只批准
                    </button>
                  </>
                ) : (
                  <button
                    type="button"
                    className="btn btn-primary btn-wide"
                    disabled={submitting || staleLocked}
                    onClick={() => void doApprove(null)}
                  >
                    批准
                  </button>
                )}

                <button
                  type="button"
                  className="btn"
                  disabled={submitting || staleLocked}
                  onClick={() => {
                    const d = draftFromDisplayed(displayedVersion);
                    // Blocking #7: entering edit exits batch mode and clears batch checkboxes.
                    setBatchMode(null);
                    setSelectedSnapshots(new Map());
                    updateSavedDraft({
                      memoryId: displayedItem.memory_id,
                      editSessionId: nextEditSessionId(),
                      draft: d,
                      baseline: d,
                      basePending: displayedItem,
                      conflictLatest: null,
                    });
                  }}
                >
                  改后批准
                </button>

                <button
                  type="button"
                  className="btn"
                  disabled={submitting || staleLocked}
                  onClick={() => void doDismiss()}
                >
                  驳回
                </button>

                <span className="action-bar-spacer" />

                {displayedVersion.provider && displayedVersion.nativeSessionId && (
                  <button
                    type="button"
                    className="btn btn-subtle"
                    disabled={submitting || staleLocked}
                    onClick={() =>
                      setPendingConfirm({
                        kind: "dismiss_session",
                        provider: displayedVersion.provider!,
                        nativeSessionId: displayedVersion.nativeSessionId!,
                      })
                    }
                  >
                    驳回同会话全部待审
                  </button>
                )}
              </>
            )}
          </div>
        </div>
      ) : orphanDraft ? (
        <div className="detail-pane">
          <div className="detail-scroll" tabIndex={-1}>
            <div className="detail-content">
              {batchResult && (
                <BatchResultPanel
                  result={batchResult}
                  titlesById={batchResultTitles}
                  onClose={() => onBatchResultChange(null)}
                />
              )}
              <div className="notice-card notice-warning" role="alert">
                <Icon name="warning" className="notice-icon-warn" />
                <div className="notice-body">
                  <p className="notice-title">
                    {orphanDraft.unknownOutcomeNotice
                      ? "这条已不在待审里，上次保存结果未知（可能已经保存）"
                      : "这条提议已在别处处理完"}
                  </p>
                  <p className="muted">
                    你的草稿已完整保留在下方。你可以复制文字，或确认后放弃，再处理其他待审。
                  </p>
                  <p className="bidi-isolate">标题：{orphanDraft.draft.title}</p>
                  {orphanDraft.draft.reason.trim() && (
                    <p className="bidi-isolate">修改理由：{orphanDraft.draft.reason}</p>
                  )}
                  <textarea
                    className="field field-textarea"
                    aria-label="保留的草稿正文"
                    rows={8}
                    readOnly
                    value={orphanDraft.draft.body}
                  />
                  <div className="notice-actions">
                    <button
                      type="button"
                      className="btn"
                      onClick={() => copyDraftText(orphanDraft.draft.body, onToast)}
                    >
                      复制草稿
                    </button>
                    <button
                      type="button"
                      className="btn"
                      disabled={submitting}
                      onClick={() =>
                        setPendingConfirm({
                          kind: "discard_edit",
                          onProceed: () => applySelection(items[0] ?? null),
                        })
                      }
                    >
                      放弃草稿
                    </button>
                  </div>
                </div>
              </div>
            </div>
          </div>
        </div>
      ) : missingFocusNotice ? (
        <div className="center-state">
          <div className="center-state-card">
            <Icon name="checkmark_circle" size={44} />
            <h2 className="center-state-title">{missingFocusNotice}</h2>
            <p className="muted">这条记忆当前没有待审提议，可能刚被批准、驳回或归档。</p>
            {items.length > 0 && (
              <div className="center-state-actions">
                <button
                  type="button"
                  className="btn btn-primary"
                  onClick={() => applySelection(items[0] ?? null)}
                >
                  查看待审列表
                </button>
              </div>
            )}
          </div>
        </div>
      ) : (
        <div className="center-state">
          <div className="center-state-card">
            <Icon name="checkmark_circle" size={44} />
            <h2 className="center-state-title">都处理完了</h2>
            <p className="muted">Agent 有新的提议时，会出现在这里。</p>
            {batchResult && (
              <BatchResultPanel
                result={batchResult}
                titlesById={batchResultTitles}
                onClose={() => onBatchResultChange(null)}
              />
            )}
          </div>
        </div>
      )}

      {pendingConfirm?.kind === "discard_edit" && (
        <ConfirmDialog
          title="放弃尚未保存的修改？"
          description="你正在修改这条记忆，现在离开会丢掉刚才写的内容。"
          confirmLabel="放弃修改"
          cancelLabel="继续编辑"
          onConfirm={() => {
            const go = pendingConfirm.onProceed;
            setPendingConfirm(null);
            go();
          }}
          onCancel={() => setPendingConfirm(null)}
        />
      )}

      {pendingConfirm?.kind === "dismiss_session" && (
        <ConfirmDialog
          title="驳回同一段对话里的全部待审？"
          description={`将一次性驳回来自 ${providerLabel(pendingConfirm.provider)} 这段对话的所有待审提议。`}
          confirmLabel="确认全部驳回"
          busy={submitting}
          onConfirm={() =>
            void doDismissSession(pendingConfirm.provider, pendingConfirm.nativeSessionId)
          }
          onCancel={() => setPendingConfirm(null)}
        />
      )}
      {pendingConfirm?.kind === "batch_dismiss" && (
        <ConfirmDialog
          title={`驳回所选的 ${selectedSnapshots.size} 条待审提议？`}
          description="将逐条驳回所选的后台整理提议，并显示每一条的结果；遇到结果未知会立刻停止。"
          confirmLabel="确认批量驳回"
          busy={submitting}
          onConfirm={() => void doBatchDismiss()}
          onCancel={() => setPendingConfirm(null)}
        />
      )}
    </section>
  );
}
