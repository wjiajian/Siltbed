import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import type { ToastOptions } from "../App";
import { fetchHeadDetail } from "../api/headDetail";
import type { DesktopTransport } from "../api/types";
import type {
  AppError,
  EventWindowView,
  MemoryDetailView,
  MemoryListCursorView,
  MemoryListItemView,
  MemoryListStateInput,
  MemoryProjectFilterInput,
  ProjectSummaryView,
  PurgeTargetInput,
  ReviewActionItemView,
} from "../bindings";
import { RouteMissingView } from "../components/ConnectionView";
import { ConfirmDialog } from "../components/ConfirmDialog";
import { EventContextBlock } from "../components/EventContextBlock";
import { Icon } from "../components/Icon";
import { MarkdownView } from "../components/MarkdownView";
import {
  CONFLICT_LATEST_UNREADABLE,
  InlineEditor,
  isDraftDirty,
  type MemoryEditDraft,
  type SavedEditDraft,
} from "../components/InlineEditor";
import { VirtualList } from "../components/VirtualList";
import {
  isConnectionOrProtocolError,
  isMemoryChangedError,
  presentAppError,
  toMutationError,
  toReadError,
} from "../utils/error";
import type {
  ConversationTarget,
  MemoryReturnState,
  MemoryTarget,
} from "../utils/navigation";
import { fetchEventWindowForQuote } from "../utils/eventContextLoader";
import {
  expectedStateFromMemoryDetail,
  isEffectiveActiveNow,
  memoryDetailSnapshotsEqual,
} from "../utils/expectedState";
import {
  categoryIcon,
  categoryLabel,
  effectiveBasisLabel,
  formatLocalDate,
  formatLocalDateTime,
  groupMemoriesLikeProjectPage,
  memoryListStateLabel,
  projectDisplayName,
  providerLabel,
  refKindLabel,
  reviewActionLabel,
  reviewActorLabel,
  sourceStateLabel,
} from "../utils/format";
import {
  handleArchiveOutcome,
  handleEditAndApproveOutcome,
  handlePinOutcome,
  handleRestoreOutcome,
  handleRevokeOutcome,
  handleUnpinOutcome,
} from "../utils/outcomes";

const MEMORY_STATES: readonly MemoryListStateInput[] = [
  "effective",
  "proposed",
  "dismissed",
  "archived",
  "superseded",
];

const PAGE_LIMIT = 100;
const MAX_REFRESH_PAGES = 10;

type FlatMemoryRow =
  | { kind: "section"; key: string; label: string }
  | { kind: "group"; key: string; label: string }
  | { kind: "item"; key: string; item: MemoryListItemView };

interface MemoriesPageProps {
  transport: DesktopTransport;
  projects: readonly ProjectSummaryView[];
  projectsKnown?: boolean;
  refreshToken: number;
  reconnectToken: number;
  initialMemoryTarget?: MemoryTarget | null;
  onConsumeMemoryTarget?(): void;
  restoreState?: MemoryReturnState | null;
  onConsumeRestoreState?(): void;
  onJumpToPending(memoryId: string, returnState?: MemoryReturnState): void;
  onOpenConversation?(target: ConversationTarget, returnState: MemoryReturnState): void;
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
  onRequestPurge?(target: PurgeTargetInput, targetHint?: string): void;
  onRequestUndoSession?(provider: string, nativeSessionId: string, label?: string): void;
}

function findApprovalActionForVersion(
  actions: readonly ReviewActionItemView[],
  versionId: string,
): ReviewActionItemView | undefined {
  return actions.find(
    (a) => a.version_id === versionId && (a.action === "approve" || a.action === "auto_verify"),
  );
}

function draftFromDetail(detail: MemoryDetailView): MemoryEditDraft {
  return {
    title: detail.version.title,
    body: detail.version.body,
    category: detail.version.category,
    stance: detail.version.stance,
    reason: "",
    expectedVersion: detail.version.version_id,
    expectedContentHash: detail.version.content_hash,
  };
}

export function MemoriesPage({
  transport,
  projects,
  projectsKnown = false,
  refreshToken,
  reconnectToken,
  initialMemoryTarget = null,
  onConsumeMemoryTarget,
  restoreState = null,
  onConsumeRestoreState,
  onJumpToPending,
  onOpenConversation,
  onMutationComplete,
  onMutationBusyChange,
  onPresenceRequired,
  onConnectionIssue,
  onOutcomeUnknown,
  onToast,
  savedDraft,
  onSavedDraftChange,
  onRequestPurge,
  onRequestUndoSession,
}: MemoriesPageProps) {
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
  const [stateFilter, setStateFilter] = useState<MemoryListStateInput>(
    initialMemoryTarget?.preferredState ?? restoreState?.stateFilter ?? "effective",
  );
  const detailScrollRef = useRef<HTMLDivElement | null>(null);
  const pendingTargetRef = useRef<MemoryTarget | null>(
    initialMemoryTarget ??
      (restoreState?.memoryId
        ? { memoryId: restoreState.memoryId, versionId: restoreState.versionId }
        : null),
  );
  const pendingRestoreScrollRef = useRef<number | null>(restoreState?.scrollTop ?? null);

  const [items, setItems] = useState<MemoryListItemView[]>([]);
  const [nextCursor, setNextCursor] = useState<MemoryListCursorView | null>(null);
  const [loading, setLoading] = useState<boolean>(true);
  const [loadingMore, setLoadingMore] = useState<boolean>(false);
  const [listError, setListError] = useState<AppError | null>(null);
  const [routeMissing, setRouteMissing] = useState<boolean>(false);

  const [selectedId, setSelectedId] = useState<string | null>(null);
  const [selectedVersionId, setSelectedVersionId] = useState<string | null>(null);
  const [detail, setDetail] = useState<MemoryDetailView | null>(null);
  const [detailLoading, setDetailLoading] = useState<boolean>(false);
  const [detailError, setDetailError] = useState<string | null>(null);
  const [staleBanner, setStaleBanner] = useState<boolean>(false);
  const [bodyRaw, setBodyRaw] = useState<boolean>(false);

  // Expanded evidence transcript snippets keyed by evidence ord.
  const [openEvidenceOrd, setOpenEvidenceOrd] = useState<number | null>(null);
  const [evidenceWindow, setEvidenceWindow] = useState<EventWindowView | null>(null);
  const [evidenceLoading, setEvidenceLoading] = useState<boolean>(false);
  const [evidenceMsg, setEvidenceMsg] = useState<string | null>(null);

  // Actions & confirmation modals.
  const [submitting, setSubmitting] = useState<boolean>(false);
  const [archiveReason, setArchiveReason] = useState<string>("");
  const [pendingConfirm, setPendingConfirm] = useState<
    | { kind: "discard_edit"; onProceed: () => void }
    | { kind: "archive" }
    | { kind: "revoke" }
    | null
  >(null);

  const selectedIdRef = useRef<string | null>(null);
  const detailRef = useRef<MemoryDetailView | null>(null);
  const savedDraftRef = useRef<SavedEditDraft | null>(savedDraft);
  const submittingRef = useRef<boolean>(false);
  const loadingRef = useRef<boolean>(loading);
  const mountedRef = useRef<boolean>(true);
  const hasMountedRef = useRef<boolean>(false);

  const listReqRef = useRef<number>(0);
  const moreReqRef = useRef<number>(0);
  const detailReqRef = useRef<number>(0);
  const evidenceReqRef = useRef<number>(0);
  const loadedPagesRef = useRef<number>(1);
  const bgInFlightRef = useRef<boolean>(false);
  const pendingBgRefreshRef = useRef<boolean>(false);
  const lastLoadFailedRef = useRef<boolean>(false);
  const autoRetryUsedRef = useRef<boolean>(false);
  const lastRefreshTokenRef = useRef<number>(refreshToken);
  const lastReconnectTokenRef = useRef<number>(reconnectToken);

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
    selectedIdRef.current = selectedId;
    detailRef.current = detail;
  }, [selectedId, detail]);

  useLayoutEffect(() => {
    savedDraftRef.current = savedDraft;
  }, [savedDraft]);

  useLayoutEffect(() => {
    submittingRef.current = submitting;
    loadingRef.current = loading;
  }, [loading, submitting]);

  useEffect(() => {
    onMutationBusyChange(submitting);
  }, [onMutationBusyChange, submitting]);

  // Unified editing state derived directly from App-owned `savedDraft` (Blocking #8).
  const editing = Boolean(detail && savedDraft && savedDraft.memoryId === detail.memory_id);
  const editDraft = editing ? savedDraft!.draft : null;
  const editBaseline = editing ? savedDraft!.baseline : null;
  const conflictLatest = editing ? savedDraft!.conflictLatest : null;
  const unknownOutcomeNotice = editing ? Boolean(savedDraft!.unknownOutcomeNotice) : false;
  const isDirty = Boolean(editDraft && editBaseline && isDraftDirty(editDraft, editBaseline));
  /** Also true while the draft's own detail is loading or failed to load, so it is never dropped silently. */
  const hasUnsavedDraft = Boolean(
    savedDraft && isDraftDirty(savedDraft.draft, savedDraft.baseline),
  );

  const updateSavedDraft = useCallback(
    (next: SavedEditDraft | null) => {
      savedDraftRef.current = next;
      onSavedDraftChange(next);
    },
    [onSavedDraftChange],
  );

  const projectFilterInput: MemoryProjectFilterInput = useMemo(() => {
    if (projectFilter === "all") return { kind: "all" };
    if (projectFilter === "global") return { kind: "global" };
    return { kind: "project", project_id: projectFilter };
  }, [projectFilter]);

  const flatRows: FlatMemoryRow[] = useMemo(() => {
    const sections = groupMemoriesLikeProjectPage(items, projectFilterInput.kind);
    const out: FlatMemoryRow[] = [];
    for (const sec of sections) {
      if (sec.heading) {
        out.push({ kind: "section", key: `sec-${sec.key}`, label: sec.heading });
      }
      for (const grp of sec.groups) {
        out.push({ kind: "group", key: `grp-${grp.key}`, label: grp.label });
        for (const item of grp.items) {
          out.push({ kind: "item", key: `item-${item.memory_id}`, item });
        }
      }
    }
    return out;
  }, [items, projectFilterInput.kind]);

  useEffect(() => {
    if (restoreState) {
      onConsumeRestoreState?.();
    }
  }, [onConsumeRestoreState, restoreState]);

  const loadDetail = useCallback(
    async (
      memoryId: string,
      versionId: string | null = null,
      opts: { keepExisting?: boolean } = {},
    ) => {
      const reqId = ++detailReqRef.current;
      evidenceReqRef.current += 1;

      const isSameItemReload =
        opts.keepExisting === true && detailRef.current?.memory_id === memoryId;
      const isSameVersionReload =
        isSameItemReload &&
        (versionId === null || detailRef.current?.version.version_id === versionId);

      setSelectedVersionId(versionId);
      setDetailLoading(true);
      setDetailError(null);
      setStaleBanner(false);
      setOpenEvidenceOrd(null);
      setEvidenceWindow(null);
      setEvidenceMsg(null);
      if (!isSameVersionReload) {
        setBodyRaw(false);
      }
      if (!isSameItemReload) {
        setDetail(null);
      }

      try {
        const res = await transport.memoryDetail({
          memory_id: memoryId,
          version_id: versionId,
        });
        if (reqId !== detailReqRef.current) {
          return;
        }
        if (res.outcome === "found") {
          setDetail(res.detail);
        } else if (res.outcome === "not_found") {
          setDetail(null);
          setDetailError("这条记忆已不存在。");
        } else {
          setDetail(null);
          setDetailError("找不到对应的记忆版本。");
        }
      } catch (rawErr) {
        if (reqId !== detailReqRef.current) {
          return;
        }
        const err = toReadError(rawErr);
        if (err.kind === "presence_required") {
          setItems([]);
          setDetail(null);
          onPresenceRequired();
        } else if (err.kind === "route_not_found") {
          setRouteMissing(true);
        } else if (isConnectionOrProtocolError(err)) {
          onConnectionIssue(err);
          setDetailError(presentAppError(err).body);
        } else if (isMemoryChangedError(err)) {
          setStaleBanner(true);
          onToast("记忆内容刚发生变化，请重新读取。", "warning");
        } else {
          setDetailError(presentAppError(err).body);
        }
      } finally {
        if (reqId === detailReqRef.current) {
          setDetailLoading(false);
        }
      }
    },
    [onConnectionIssue, onPresenceRequired, onToast, transport],
  );

  useEffect(() => {
    const isInitialMount = !hasMountedRef.current;
    hasMountedRef.current = true;
    if (!initialMemoryTarget) return;
    const nextState = initialMemoryTarget.preferredState;
    let cancelled = false;
    void Promise.resolve().then(() => {
      if (cancelled) return;
      if (nextState && nextState !== stateFilter) {
        pendingTargetRef.current = initialMemoryTarget;
        setStateFilter(nextState);
      } else if (isInitialMount || loadingRef.current) {
        pendingTargetRef.current = initialMemoryTarget;
      } else {
        pendingTargetRef.current = null;
        setSelectedId(initialMemoryTarget.memoryId);
        void loadDetail(initialMemoryTarget.memoryId, initialMemoryTarget.versionId ?? null);
      }
      onConsumeMemoryTarget?.();
    });
    return () => {
      cancelled = true;
    };
  }, [initialMemoryTarget, loadDetail, onConsumeMemoryTarget, stateFilter]);

  const fetchPages = useCallback(
    async (
      maxPages: number,
    ): Promise<{
      items: MemoryListItemView[];
      nextCursor: MemoryListCursorView | null;
      pagesFetched: number;
    }> => {
      const targetPages = Math.min(MAX_REFRESH_PAGES, Math.max(1, maxPages));
      const merged: MemoryListItemView[] = [];
      const seen = new Set<string>();
      let cursor: MemoryListCursorView | null = null;
      let lastCursor: MemoryListCursorView | null = null;
      let pagesFetched = 0;

      for (let i = 0; i < targetPages; i++) {
        const page = await transport.listMemories({
          state: stateFilter,
          project: projectFilterInput,
          limit: PAGE_LIMIT,
          cursor,
        });
        pagesFetched += 1;
        for (const it of page.items) {
          if (!seen.has(it.memory_id) && merged.length < MAX_REFRESH_PAGES * PAGE_LIMIT) {
            seen.add(it.memory_id);
            merged.push(it);
          }
        }
        lastCursor = page.next_cursor;
        if (!lastCursor || merged.length >= MAX_REFRESH_PAGES * PAGE_LIMIT) {
          break;
        }
        cursor = lastCursor;
      }

      return { items: merged, nextCursor: lastCursor, pagesFetched };
    },
    [projectFilterInput, stateFilter, transport],
  );

  const loadList = useCallback(
    async (opts: { background?: boolean } = {}) => {
      const isBg = opts.background === true;
      if (isBg && submittingRef.current) {
        return;
      }
      if (isBg && bgInFlightRef.current) {
        pendingBgRefreshRef.current = true;
        return;
      }

      const reqId = ++listReqRef.current;
      if (isBg) {
        bgInFlightRef.current = true;
      } else {
        pendingBgRefreshRef.current = false;
        setLoading(true);
        setListError(null);
        setRouteMissing(false);
        loadedPagesRef.current = 1;
      }

      try {
        while (true) {
          const pageCount = isBg ? loadedPagesRef.current : 1;
          const fetched = await fetchPages(pageCount);
          if (reqId !== listReqRef.current) {
            return;
          }

          loadedPagesRef.current = Math.max(1, fetched.pagesFetched);
          lastLoadFailedRef.current = false;
          autoRetryUsedRef.current = false;
          setListError(null);
          setRouteMissing(false);
          setItems(fetched.items);
          setNextCursor(fetched.nextCursor);
          // Settle loading as soon as the latest effective request finishes (Blocking #11).
          setLoading(false);

          const curId = selectedIdRef.current;
          const curDetail = detailRef.current;

          const pendingTarget = pendingTargetRef.current;
          if (!isBg && pendingTarget) {
            pendingTargetRef.current = null;
            setSelectedId(pendingTarget.memoryId);
            const matchingRow = fetched.items.find((x) => x.memory_id === pendingTarget.memoryId);
            const targetVer = pendingTarget.versionId ?? matchingRow?.version_id ?? null;
            const scrollTarget = pendingRestoreScrollRef.current;
            pendingRestoreScrollRef.current = null;
            void loadDetail(pendingTarget.memoryId, targetVer).then(() => {
              if (scrollTarget !== null) {
                window.requestAnimationFrame(() => {
                  if (detailScrollRef.current) {
                    detailScrollRef.current.scrollTop = scrollTarget;
                  }
                });
              }
            });
            return;
          }

          const pendingSaved = savedDraftRef.current;
          if (!isBg && pendingSaved) {
            const matchingRow = fetched.items.find((x) => x.memory_id === pendingSaved.memoryId);
            setSelectedId(pendingSaved.memoryId);
            void loadDetail(pendingSaved.memoryId, matchingRow?.version_id ?? null);
            return;
          }

          if (curId && isBg) {
            // Verify full snapshot (pinned, archived, superseded_by, pending_archive_proposal,
            // supersede_target, evidence — not only version_id!).
            try {
              const verifyRes = await transport.memoryDetail({
                memory_id: curId,
                version_id: curDetail?.version.version_id ?? null,
              });
              if (reqId !== listReqRef.current) {
                return;
              }
              if (verifyRes.outcome !== "found") {
                setStaleBanner(true);
              } else if (curDetail && !memoryDetailSnapshotsEqual(curDetail, verifyRes.detail)) {
                setStaleBanner(true);
              }
            } catch (verifyErr) {
              const err = toReadError(verifyErr);
              if (err.kind === "presence_required") {
                lastLoadFailedRef.current = false;
                setItems([]);
                setDetail(null);
                onPresenceRequired();
                return;
              }
              if (reqId !== listReqRef.current) {
                return;
              }
              if (isConnectionOrProtocolError(err)) {
                onConnectionIssue(err);
              }
            }
            if (pendingBgRefreshRef.current && reqId === listReqRef.current) {
              pendingBgRefreshRef.current = false;
              continue;
            }
            return;
          }

          const stillPresent = curId ? fetched.items.find((x) => x.memory_id === curId) : undefined;
          // The server orders by recency, the list by category: pick the first *displayed* row.
          const nextSelection =
            stillPresent ??
            groupMemoriesLikeProjectPage(fetched.items, projectFilterInput.kind)[0]?.groups[0]
              ?.items[0] ??
            null;
          if (nextSelection) {
            const sameAsCurrent = nextSelection.memory_id === curId;
            setSelectedId(nextSelection.memory_id);
            void loadDetail(nextSelection.memory_id, nextSelection.version_id, {
              keepExisting: sameAsCurrent,
            });
          } else {
            detailReqRef.current += 1;
            setSelectedId(null);
            setSelectedVersionId(null);
            setDetail(null);
            setDetailError(null);
          }
          break;
        }
      } catch (rawErr) {
        if (reqId !== listReqRef.current) {
          return;
        }
        const err = toReadError(rawErr);
        if (err.kind === "presence_required") {
          lastLoadFailedRef.current = false;
          setItems([]);
          setDetail(null);
          onPresenceRequired();
          return;
        }
        if (err.kind === "route_not_found") {
          lastLoadFailedRef.current = true;
          setRouteMissing(true);
          return;
        }
        lastLoadFailedRef.current = true;
        if (isConnectionOrProtocolError(err)) {
          if (!isBg || !detailRef.current) {
            setListError(err);
          }
          onConnectionIssue(err);
          return;
        }
        if (!isBg || !detailRef.current) {
          setListError(err);
        }
      } finally {
        if (isBg) {
          bgInFlightRef.current = false;
        }
        if (reqId === listReqRef.current) {
          setLoading(false);
        }
      }
    },
    [
      fetchPages,
      loadDetail,
      onConnectionIssue,
      onPresenceRequired,
      projectFilterInput.kind,
      transport,
    ],
  );

  useEffect(() => {
    let cancelled = false;
    autoRetryUsedRef.current = false;
    void Promise.resolve().then(() => {
      if (cancelled) return;
      void loadList({ background: false });
    });
    return () => {
      cancelled = true;
    };
  }, [loadList]);

  useEffect(() => {
    if (refreshToken === lastRefreshTokenRef.current) return;
    lastRefreshTokenRef.current = refreshToken;
    autoRetryUsedRef.current = false;
    let cancelled = false;
    void Promise.resolve().then(() => {
      if (!cancelled) {
        void loadList({ background: !lastLoadFailedRef.current });
      }
    });
    return () => {
      cancelled = true;
    };
  }, [loadList, refreshToken]);

  // Reconnect recovery (Blocking #11).
  useEffect(() => {
    if (reconnectToken === lastReconnectTokenRef.current) return;
    lastReconnectTokenRef.current = reconnectToken;
    if (!lastLoadFailedRef.current || autoRetryUsedRef.current) {
      return;
    }
    autoRetryUsedRef.current = true;
    let cancelled = false;
    void Promise.resolve().then(() => {
      if (!cancelled) {
        void loadList({ background: false });
      }
    });
    return () => {
      cancelled = true;
    };
  }, [loadList, reconnectToken]);

  const loadMore = async () => {
    if (!nextCursor || loadingMore || submitting) return;
    const baseListReq = listReqRef.current;
    const moreId = ++moreReqRef.current;
    setLoadingMore(true);
    try {
      const page = await transport.listMemories({
        state: stateFilter,
        project: projectFilterInput,
        limit: PAGE_LIMIT,
        cursor: nextCursor,
      });
      if (listReqRef.current !== baseListReq || moreReqRef.current !== moreId) {
        return;
      }
      loadedPagesRef.current = Math.min(MAX_REFRESH_PAGES, loadedPagesRef.current + 1);
      setItems((prev) => {
        const seen = new Set(prev.map((x) => x.memory_id));
        return [...prev, ...page.items.filter((x) => !seen.has(x.memory_id))];
      });
      setNextCursor(page.next_cursor);
    } catch (rawErr) {
      if (listReqRef.current !== baseListReq || moreReqRef.current !== moreId) {
        return;
      }
      const err = toReadError(rawErr);
      if (err.kind === "presence_required") {
        setItems([]);
        setDetail(null);
        onPresenceRequired();
      } else if (isConnectionOrProtocolError(err)) {
        onConnectionIssue(err);
      } else {
        onToast(presentAppError(err).body, "error");
      }
    } finally {
      if (moreReqRef.current === moreId) {
        setLoadingMore(false);
      }
    }
  };

  const guardDirtyAction = useCallback(
    (proceed: () => void) => {
      if (hasUnsavedDraft) {
        setPendingConfirm({ kind: "discard_edit", onProceed: proceed });
      } else {
        proceed();
      }
    },
    [hasUnsavedDraft],
  );

  const selectMemory = (item: MemoryListItemView) => {
    if (submitting) return;
    const open = () => {
      const sameItem = item.memory_id === selectedIdRef.current;
      setSelectedId(item.memory_id);
      void loadDetail(item.memory_id, item.version_id, { keepExisting: sameItem });
    };
    // Going back to the memory whose draft is not on screen yet gives nothing up.
    if (!editing && savedDraftRef.current?.memoryId === item.memory_id) {
      open();
      return;
    }
    guardDirtyAction(() => {
      updateSavedDraft(null);
      open();
    });
  };

  const captureReturnState = useCallback((): MemoryReturnState => {
    return {
      memoryId: selectedIdRef.current,
      versionId: detailRef.current?.version.version_id ?? selectedVersionId,
      projectFilter,
      stateFilter,
      scrollTop: detailScrollRef.current?.scrollTop ?? 0,
    };
  }, [projectFilter, selectedVersionId, stateFilter]);

  const handleOpenEvidenceConversation = useCallback(
    async (ev: { ord: number; event_id: string | null; source_state: string } | null) => {
      if (!detail || !onOpenConversation) return;
      const ret = captureReturnState();

      if (ev && ev.source_state === "matched" && ev.event_id) {
        let sessionId =
          openEvidenceOrd === ev.ord && evidenceWindow ? evidenceWindow.session_id : null;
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
              focusMemoryId: detail.memory_id,
              locationNote: null,
            },
            ret,
          );
          return;
        }
      }

      const nonSourceNote =
        "原话没有核对上，这里只按提交时的位置定位，不代表这条消息是原话出处。";
      if (detail.anchor) {
        onOpenConversation(
          {
            sessionId: detail.anchor.session_id,
            focusEventId: detail.anchor.event_id,
            focusMemoryId: detail.memory_id,
            locationNote: nonSourceNote,
          },
          ret,
        );
        return;
      }
      if (detail.version.session_id) {
        onOpenConversation(
          {
            sessionId: detail.version.session_id,
            focusEventId: null,
            focusMemoryId: detail.memory_id,
            locationNote: nonSourceNote,
          },
          ret,
        );
        return;
      }
      onToast("找不到对应的对话会话（会话尚未入库、已删除或未记录会话信息）。", "warning");
    },
    [
      captureReturnState,
      detail,
      evidenceWindow,
      onOpenConversation,
      onPresenceRequired,
      onToast,
      openEvidenceOrd,
      transport,
    ],
  );

  const toggleEvidenceContext = async (ord: number, eventId: string, quote: string | null) => {
    if (openEvidenceOrd === ord) {
      evidenceReqRef.current += 1;
      setOpenEvidenceOrd(null);
      setEvidenceWindow(null);
      setEvidenceMsg(null);
      setEvidenceLoading(false);
      return;
    }
    const reqId = ++evidenceReqRef.current;
    const expectedMemoryId = detail?.memory_id ?? null;
    const isCurrent = () =>
      reqId === evidenceReqRef.current && detailRef.current?.memory_id === expectedMemoryId;

    setOpenEvidenceOrd(ord);
    setEvidenceLoading(true);
    setEvidenceWindow(null);
    setEvidenceMsg(null);
    try {
      const res = await fetchEventWindowForQuote(transport, {
        eventId,
        sessionId: detail?.version.session_id ?? null,
        before: 20,
        after: 20,
        quote,
        isCurrent,
      });
      if (!isCurrent()) {
        return;
      }
      if (res.outcome === "found") {
        setEvidenceWindow(res.detail);
      } else {
        setEvidenceMsg("对应的对话消息已删除或尚未入库。");
      }
    } catch (rawErr) {
      if (!isCurrent()) {
        return;
      }
      const err = toReadError(rawErr);
      if (err.kind === "presence_required") {
        setItems([]);
        setDetail(null);
        onPresenceRequired();
      } else if (isConnectionOrProtocolError(err)) {
        onConnectionIssue(err);
        setEvidenceMsg(presentAppError(err).body);
      } else {
        setEvidenceMsg(presentAppError(err).body);
      }
    } finally {
      if (reqId === evidenceReqRef.current) {
        setEvidenceLoading(false);
      }
    }
  };

  const handleMutationErr = (
    rawErr: unknown,
    opts: { isEditSave?: boolean; editMemoryId?: string } = {},
  ) => {
    const err = toMutationError(rawErr);
    if (err.kind === "presence_required") {
      setItems([]);
      setDetail(null);
      onPresenceRequired();
      return;
    }
    if (err.kind === "outcome_unknown") {
      if (opts.isEditSave && opts.editMemoryId) {
        const curDraft = savedDraftRef.current;
        if (curDraft && curDraft.memoryId === opts.editMemoryId) {
          updateSavedDraft({ ...curDraft, unknownOutcomeNotice: true });
        }
      }
      onOutcomeUnknown(presentAppError(err).body);
      if (mountedRef.current) {
        void loadList({ background: false });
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
      void loadList({ background: false });
    }
  };

  const doPinToggle = async () => {
    if (!detail || submitting || detailLoading || staleBanner) return;
    const targetDetail = detail;
    setSubmitting(true);
    try {
      const expected_state = expectedStateFromMemoryDetail(targetDetail);
      if (targetDetail.pinned_at !== null) {
        const res = await transport.unpin({
          memory_id: targetDetail.memory_id,
          expected_state,
          reason: null,
        });
        const fb = handleUnpinOutcome(res, targetDetail.version.title);
        onToast(fb.message, fb.severity, {
          neutralWhenMasked: fb.succeeded ? "已解除锁定。" : "未能解除锁定。",
        });
        if (!mountedRef.current) return;
        if (fb.succeeded || fb.needsRefresh) {
          onMutationComplete();
          await loadList({ background: false });
        }
      } else {
        const res = await transport.pin({
          memory_id: targetDetail.memory_id,
          expected_state,
          reason: null,
        });
        const fb = handlePinOutcome(res, targetDetail.version.title);
        onToast(fb.message, fb.severity, {
          neutralWhenMasked: fb.succeeded ? "已锁定记忆。" : "未能锁定记忆。",
        });
        if (!mountedRef.current) return;
        if (fb.succeeded || fb.needsRefresh) {
          onMutationComplete();
          await loadList({ background: false });
        }
      }
    } catch (err) {
      handleMutationErr(err);
    } finally {
      if (mountedRef.current) {
        setSubmitting(false);
      }
    }
  };

  const doRevoke = async () => {
    if (!detail || submitting || detailLoading || staleBanner) return;
    const targetDetail = detail;
    setSubmitting(true);
    try {
      const res = await transport.revoke({
        memory_id: targetDetail.memory_id,
        expected_state: expectedStateFromMemoryDetail(targetDetail),
        reason: null,
      });
      const fb = handleRevokeOutcome(res, targetDetail.version.title);
      onToast(fb.message, fb.severity, {
        neutralWhenMasked: fb.succeeded ? "已撤销生效。" : "未能撤销生效。",
      });
      if (!mountedRef.current) return;
      if (fb.succeeded || fb.needsRefresh) {
        onMutationComplete();
        await loadList({ background: false });
      }
    } catch (err) {
      handleMutationErr(err);
    } finally {
      if (mountedRef.current) {
        setSubmitting(false);
        setPendingConfirm(null);
      }
    }
  };

  const doArchive = async () => {
    if (!detail || submitting || detailLoading || staleBanner) return;
    const targetDetail = detail;
    setSubmitting(true);
    try {
      const res = await transport.archive({
        memory_id: targetDetail.memory_id,
        expected_version: targetDetail.head_version_id,
        expected_state: expectedStateFromMemoryDetail(targetDetail),
        reason: archiveReason.trim() || "手动归档",
      });
      const fb = handleArchiveOutcome(res, targetDetail.version.title);
      onToast(fb.message, fb.severity, {
        neutralWhenMasked: fb.succeeded ? "已归档记忆。" : "未能归档记忆。",
      });
      if (!mountedRef.current) return;
      if (fb.succeeded || fb.needsRefresh) {
        onMutationComplete();
        await loadList({ background: false });
      }
    } catch (err) {
      handleMutationErr(err);
    } finally {
      if (mountedRef.current) {
        setSubmitting(false);
        setPendingConfirm(null);
        setArchiveReason("");
      }
    }
  };

  const doRestore = async () => {
    if (!detail || submitting || detailLoading || staleBanner) return;
    const targetDetail = detail;
    setSubmitting(true);
    try {
      const res = await transport.restore({
        memory_id: targetDetail.memory_id,
        expected_state: expectedStateFromMemoryDetail(targetDetail),
        reason: null,
      });
      const fb = handleRestoreOutcome(res, targetDetail.version.title);
      onToast(fb.message, fb.severity, {
        neutralWhenMasked: fb.succeeded ? "已恢复记忆。" : "未能恢复记忆。",
      });
      if (!mountedRef.current) return;
      if (fb.succeeded || fb.needsRefresh) {
        onMutationComplete();
        await loadList({ background: false });
      }
    } catch (err) {
      handleMutationErr(err);
    } finally {
      if (mountedRef.current) {
        setSubmitting(false);
      }
    }
  };

  const loadConflictLatest = async (memoryId: string) => {
    try {
      const latest = await fetchHeadDetail(transport, memoryId);
      if (!mountedRef.current) return;
      if (!latest) {
        onToast(CONFLICT_LATEST_UNREADABLE, "warning");
        return;
      }
      const curDraft = savedDraftRef.current;
      if (curDraft && curDraft.memoryId === memoryId) {
        updateSavedDraft({
          ...curDraft,
          conflictLatest: latest,
          unknownOutcomeNotice: false,
        });
      }
    } catch (rawErr) {
      // Preserve user draft regardless.
      if (!mountedRef.current) return;
      if (toReadError(rawErr).kind === "presence_required") {
        onPresenceRequired();
        return;
      }
      onToast(CONFLICT_LATEST_UNREADABLE, "warning");
    }
  };

  const doSaveEdit = async () => {
    if (!detail || !editDraft || submitting || detailLoading || staleBanner) return;
    if (!editDraft.title.trim() || !editDraft.body.trim()) {
      onToast("标题和正文不能为空。", "error");
      return;
    }
    const targetDetail = detail;
    setSubmitting(true);
    try {
      const res = await transport.editAndApprove({
        memory_id: targetDetail.memory_id,
        expected_version: editDraft.expectedVersion,
        expected_content_hash: editDraft.expectedContentHash,
        expected_state: expectedStateFromMemoryDetail(targetDetail),
        category: editDraft.category,
        stance: editDraft.stance,
        title: editDraft.title,
        body: editDraft.body,
        reason: editDraft.reason,
        supersede_decision: null,
      });
      const activeNow = isEffectiveActiveNow(
        targetDetail.version.valid_from,
        targetDetail.version.valid_to,
        targetDetail.version.expires_at,
      );
      const fb = handleEditAndApproveOutcome(res, editDraft.title, { activeNow });
      onToast(fb.message, fb.severity, {
        neutralWhenMasked: fb.succeeded ? "修改已保存。" : "未能保存修改。",
      });
      if (!mountedRef.current) return;
      if (fb.succeeded) {
        updateSavedDraft(null);
        onMutationComplete();
        await loadList({ background: false });
      } else if (fb.versionConflict) {
        await loadConflictLatest(targetDetail.memory_id);
      } else if (fb.needsRefresh && !fb.keepDraft) {
        await loadList({ background: false });
      }
    } catch (rawErr) {
      const err = toMutationError(rawErr);
      if (isMemoryChangedError(err)) {
        onToast("这条记忆刚刚发生变化，你的修改已保留。请核对最新版本后再决定。", "warning", {
          neutralWhenMasked: "记忆刚发生变化，修改未提交。",
        });
        if (mountedRef.current) {
          await loadConflictLatest(targetDetail.memory_id);
        }
        return;
      }
      handleMutationErr(rawErr, { isEditSave: true, editMemoryId: targetDetail.memory_id });
    } finally {
      if (mountedRef.current) {
        setSubmitting(false);
      }
    }
  };

  if (routeMissing) {
    return (
      <RouteMissingView
        pageLabel="记忆"
        onRetry={() => {
          autoRetryUsedRef.current = false;
          void loadList({ background: false });
        }}
      />
    );
  }

  // Action availability & reasons (§6.3, §12.4 Blocking #4).
  const contentChanged = Boolean(
    editDraft &&
      editBaseline &&
      isDraftDirty({ ...editDraft, reason: editBaseline.reason }, editBaseline),
  );
  const actionsLocked = submitting || detailLoading || detailError !== null || staleBanner;
  const isPinned = detail?.pinned_at !== null && detail !== null;
  const isArchived = detail?.archived_at !== null && detail !== null;
  const isSuperseded = detail?.superseded_by !== null && detail !== null;
  const hasEffective = detail?.effective_version_id !== null && detail !== null;
  const isViewingEffective = Boolean(
    detail &&
      detail.effective_version_id !== null &&
      detail.version.version_id === detail.effective_version_id,
  );
  const isViewingProposed = Boolean(
    detail &&
      detail.head_state === "proposed" &&
      detail.version.version_id === detail.head_version_id,
  );

  const pinDisabledReason = !detail
    ? null
    : !isViewingEffective
      ? hasEffective
        ? "当前显示的不是生效版本，请先切到生效版本再锁定或解除锁定"
        : "没有生效版本，不能锁定"
      : isPinned
        ? null
        : isArchived
          ? "已归档，不能锁定"
          : isSuperseded
            ? "已被取代，不能锁定"
            : null;

  const editDisabledReason = !detail
    ? null
    : isViewingProposed
      ? "待审版本请前往待审页处理"
      : isPinned
        ? "已锁定，需先解除锁定才能修改"
        : isArchived
          ? "已归档，需先恢复才能修改"
          : isSuperseded
            ? "已被取代，不能修改"
            : detail.head_state === "proposed" &&
                detail.version.version_id !== detail.head_version_id
              ? "有一条待审提议要改动它，先处理提议才能修改"
              : null;

  const revokeDisabledReason = !detail
    ? null
    : !isViewingEffective
      ? hasEffective
        ? "当前显示的不是生效版本，请先切到生效版本再撤销"
        : "当前没有生效版本"
      : isPinned
        ? "已锁定，需先解除锁定才能撤销生效"
        : isArchived
          ? "已归档"
          : isSuperseded
            ? "已被取代"
            : null;

  const archiveDisabledReason = !detail
    ? null
    : isViewingProposed
      ? "待审版本请前往待审页处理"
      : isPinned
        ? "已锁定，需先解除锁定才能归档"
        : isArchived
          ? "已处于归档状态"
          : null;

  const restoreDisabledReason = !detail
    ? null
    : !isArchived && !isSuperseded
      ? "仅已归档或被取代的记忆可以恢复"
      : null;

  const disabledHint = [
    detailLoading ? "正在重新读取最新内容，完成后即可操作。" : null,
    staleBanner ? "记忆已发生变化，请先重新读取后再操作。" : null,
    isViewingProposed ? "待审版本请在待审页批准、改后批准或驳回。" : null,
    isPinned && isViewingEffective ? "已锁定，需先解除锁定才能修改、撤销或归档。" : null,
    isArchived ? "已归档，可点击「恢复」重新启用。" : null,
    isSuperseded ? "已被另一条记忆取代，可点击「恢复」尝试恢复。" : null,
  ]
    .filter(Boolean)
    .join(" ");

  const approvalForCurrent = detail
    ? findApprovalActionForVersion(detail.actions, detail.version.version_id)
    : undefined;

  return (
    <section className="panes" aria-label="记忆">
      <div className="list-pane">
        <div className="list-toolbar">
          <label className="filter-group">
            <span className="muted">项目</span>
            <select
              className="field field-compact"
              aria-label="按项目筛选记忆"
              disabled={submitting}
              value={projectFilter}
              onChange={(e) => {
                const next = e.target.value;
                guardDirtyAction(() => {
                  updateSavedDraft(null);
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
            <span className="muted">状态</span>
            <select
              className="field field-compact"
              aria-label="按状态筛选记忆"
              disabled={submitting}
              value={stateFilter}
              onChange={(e) => {
                const next = e.target.value as MemoryListStateInput;
                guardDirtyAction(() => {
                  updateSavedDraft(null);
                  setStateFilter(next);
                });
              }}
            >
              {MEMORY_STATES.map((st) => (
                <option key={st} value={st}>
                  {memoryListStateLabel(st)}
                </option>
              ))}
            </select>
          </label>
        </div>

        {onRequestPurge && projectFilter !== "all" && projectFilter !== "global" && (
          <div className="list-project-purge-bar">
            <button
              type="button"
              className="btn btn-compact btn-danger-subtle"
              disabled={submitting}
              onClick={() => {
                const projName =
                  projects.find((p) => p.project_id === projectFilter)?.name ?? projectFilter;
                guardDirtyAction(() => {
                  updateSavedDraft(null);
                  onRequestPurge({ kind: "project", id: projectFilter }, projName);
                });
              }}
            >
              <Icon name="delete" size={16} />
              <span>永久删除整个项目…</span>
            </button>
          </div>
        )}

        {loading ? (
          <p className="list-empty">正在读取记忆…</p>
        ) : listError ? (
          <div className="list-empty">
            <p className="tone-error">{presentAppError(listError).body}</p>
            <button
              type="button"
              className="btn"
              onClick={() => {
                autoRetryUsedRef.current = false;
                void loadList({ background: false });
              }}
            >
              重试
            </button>
          </div>
        ) : flatRows.length === 0 ? (
          <p className="list-empty">没有符合当前条件的记忆。</p>
        ) : (
          <VirtualList
            items={flatRows}
            estimateSize={72}
            ariaLabel="记忆列表"
            getKey={(row) => row.key}
            renderItem={(row) => {
              if (row.kind === "section") {
                return <div className="list-section-heading">{row.label}</div>;
              }
              if (row.kind === "group") {
                return <h3 className="list-group-heading">{row.label}</h3>;
              }
              const m = row.item;
              const isCurrent = selectedId === m.memory_id;
              const projName = projectDisplayName(m.scope, m.project_id, projects);
              const dateText = formatLocalDate(m.approved_at ?? m.recorded_at);
              const basisOrState =
                stateFilter === "effective"
                  ? effectiveBasisLabel(m.effective_basis)
                  : memoryListStateLabel(stateFilter);

              return (
                <button
                  type="button"
                  className="list-row"
                  disabled={submitting}
                  aria-current={isCurrent ? "true" : undefined}
                  onClick={() => selectMemory(m)}
                >
                  <Icon name={categoryIcon(m.category)} />
                  <span className="list-row-main">
                    <span className="list-row-title ellipsis bidi-isolate">{m.title}</span>
                    {m.stance === "rejected" && (
                      <span className="rejected-tag">
                        <Icon name="prohibited" size={16} />
                        <span>不要采用</span>
                      </span>
                    )}
                    <span className="list-row-meta list-row-meta-with-badge bidi-isolate">
                      <span className="list-row-meta-text">
                        {basisOrState}，{dateText}
                        {projectFilter === "all" ? ` · ${projName}` : ""}
                        {!m.active_now && stateFilter === "effective" ? " · 不在有效期内" : ""}
                        {m.has_pending_update ? " · 有待审更新" : ""}
                      </span>
                      {(m.background ?? false) && <span className="reflect-badge">后台整理</span>}
                    </span>
                  </span>
                  {m.pinned && (
                    <span className="list-row-trailing" title="已锁定">
                      <Icon name="lock_closed" size={16} />
                    </span>
                  )}
                </button>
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
      </div>

      {detailLoading && !detail ? (
        <div className="center-state">
          <p className="muted">正在读取记忆详情…</p>
        </div>
      ) : detailError && !detail ? (
        <div className="center-state">
          <div className="center-state-card">
            <Icon name="warning" size={44} />
            <h2 className="center-state-title">读取详情失败</h2>
            <p className="muted">{detailError}</p>
            {selectedId && (
              <div className="center-state-actions">
                <button
                  type="button"
                  className="btn"
                  onClick={() => void loadDetail(selectedId, selectedVersionId)}
                >
                  重试
                </button>
              </div>
            )}
          </div>
        </div>
      ) : detail ? (
        <div className="detail-pane">
          <div ref={detailScrollRef} className="detail-scroll">
            <div className="detail-content">
              {detailError && (
                <div className="notice-card notice-danger" role="alert">
                  <Icon name="error_circle" className="notice-icon-bad" />
                  <div className="notice-body">
                    <p className="notice-title">读取最新详情失败</p>
                    <p className="muted">{detailError}</p>
                  </div>
                  <button
                    type="button"
                    className="btn"
                    onClick={() =>
                      void loadDetail(detail.memory_id, selectedVersionId, { keepExisting: true })
                    }
                  >
                    重试
                  </button>
                </div>
              )}

              {staleBanner && (
                <div className="notice-card notice-warning" role="alert">
                  <Icon name="warning" className="notice-icon-warn" />
                  <div className="notice-body">
                    <p className="notice-title">这条记忆刚在别处发生变化</p>
                    <p className="muted">
                      {isDirty
                        ? "你的修改已完整保留，暂时不能保存。请先核对最新版本，再决定是否接着改。"
                        : "已暂停此条操作，请先重新读取最新内容。"}
                    </p>
                  </div>
                  <button
                    type="button"
                    className="btn"
                    disabled={detailLoading || submitting}
                    onClick={() => {
                      // §12.4: a refresh never costs the user unfinished text.
                      if (isDirty) {
                        void loadConflictLatest(detail.memory_id);
                        return;
                      }
                      updateSavedDraft(null);
                      void loadDetail(detail.memory_id, null, { keepExisting: true });
                    }}
                  >
                    {isDirty ? "核对最新版本" : "重新读取"}
                  </button>
                </div>
              )}

              <div className="detail-header">
                <h2 className="detail-title bidi-isolate">{detail.version.title}</h2>
                <p className="detail-meta-row">
                  <span>{categoryLabel(detail.version.category)}</span>
                  <span>·</span>
                  <span className="bidi-isolate">
                    {projectDisplayName(detail.scope, detail.project_id, projects)}
                  </span>
                  {detail.lifecycle === "handoff" && (
                    <>
                      <span>·</span>
                      <span>交接记录</span>
                    </>
                  )}
                  {detail.topic_key && (
                    <>
                      <span>·</span>
                      <span className="bidi-isolate">主题：{detail.topic_key}</span>
                    </>
                  )}
                  {isPinned && (
                    <>
                      <span>·</span>
                      <span>已锁定</span>
                    </>
                  )}
                  {isArchived && (
                    <>
                      <span>·</span>
                      <span>已归档</span>
                    </>
                  )}
                  {isSuperseded && (
                    <>
                      <span>·</span>
                      <span>已被取代</span>
                    </>
                  )}
                  {(detail.version.background ?? false) && (
                    <>
                      <span>·</span>
                      <span className="reflect-badge">后台整理</span>
                    </>
                  )}
                </p>

                {detail.version.stance === "rejected" && (
                  <p className="rejected-banner">
                    <Icon name="prohibited" />
                    <span>不要采用。这是试过之后否定的做法。</span>
                  </p>
                )}
              </div>

              {detail.hidden_chars && (
                <div className="notice-card notice-warning" role="status">
                  <Icon name="warning" className="notice-icon-warn" />
                  <div className="notice-body">
                    <p className="notice-title">已自动过滤不可见字符或控制字符</p>
                    <p className="muted">原始记录里包含隐藏字符，显示时已自动去除。</p>
                  </div>
                </div>
              )}

              {isViewingProposed && (
                <div className="notice-card">
                  <Icon name="info" />
                  <span className="notice-body">
                    这是待审中的新提议，还没有生效。请前往待审页处理。
                  </span>
                  <div className="notice-actions">
                    {detail.effective_version_id && (
                      <button
                        type="button"
                        className="btn"
                        disabled={submitting || detailLoading}
                        onClick={() =>
                          guardDirtyAction(() => {
                            updateSavedDraft(null);
                            void loadDetail(detail.memory_id, detail.effective_version_id, {
                              keepExisting: true,
                            });
                          })
                        }
                      >
                        看生效的那一版
                      </button>
                    )}
                    <button
                      type="button"
                      className="btn"
                      disabled={submitting}
                      onClick={() =>
                        guardDirtyAction(() => {
                          const ret = captureReturnState();
                          updateSavedDraft(null);
                          onJumpToPending(detail.memory_id, ret);
                        })
                      }
                    >
                      去看提议
                    </button>
                  </div>
                </div>
              )}

              {detail.has_pending_update && isViewingEffective && (
                <div className="notice-card">
                  <Icon name="info" />
                  <span className="notice-body">有一条提议要改动它，正在等你决定。</span>
                  <button
                    type="button"
                    className="btn"
                    disabled={submitting}
                    onClick={() =>
                      guardDirtyAction(() => {
                        const ret = captureReturnState();
                        updateSavedDraft(null);
                        onJumpToPending(detail.memory_id, ret);
                      })
                    }
                  >
                    去看提议
                  </button>
                </div>
              )}

              {editing && editDraft && editBaseline ? (
                <InlineEditor
                  draft={editDraft}
                  disabled={submitting || detailLoading}
                  conflictLatest={conflictLatest}
                  unknownOutcomeNotice={unknownOutcomeNotice}
                  onChange={(nextDraft) => {
                    updateSavedDraft({
                      ...savedDraft!,
                      draft: nextDraft,
                    });
                  }}
                  onAdoptConflictBase={(latest) => {
                    setDetail(latest);
                    setStaleBanner(false);
                    updateSavedDraft({
                      memoryId: latest.memory_id,
                      draft: {
                        ...editDraft,
                        expectedVersion: latest.version.version_id,
                        expectedContentHash: latest.version.content_hash,
                      },
                      baseline: draftFromDetail(latest),
                      conflictLatest: null,
                      unknownOutcomeNotice: false,
                    });
                    onToast("已切换到最新版本作为修改基础，可重新保存。", "success");
                  }}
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
                  <MarkdownView content={detail.version.body} raw={bodyRaw} />
                </div>
              )}

              <div className="detail-section">
                <h3 className="detail-section-title">为什么生效</h3>
                {isViewingEffective && detail.effective_basis ? (
                  <p>
                    {effectiveBasisLabel(detail.effective_basis)}，
                    {formatLocalDateTime(
                      approvalForCurrent?.recorded_at ?? detail.version.recorded_at,
                    )}
                    。
                    {isPinned
                      ? " 已锁定，Agent 不能改动。先解除锁定，才能修改、撤销或归档。"
                      : ""}
                    {detail.version.expires_at !== null
                      ? ` 过期时间：${formatLocalDateTime(detail.version.expires_at)}。`
                      : ""}
                  </p>
                ) : (
                  <div>
                    <p>
                      这一版还没有生效。
                      {detail.version.expires_at !== null
                        ? ` 过期时间：${formatLocalDateTime(detail.version.expires_at)}。`
                        : ""}
                    </p>
                    {detail.effective_version_id && !isViewingProposed && (
                      <div>
                        <button
                          type="button"
                          className="btn"
                          disabled={submitting || detailLoading}
                          onClick={() =>
                            guardDirtyAction(() => {
                              updateSavedDraft(null);
                              void loadDetail(detail.memory_id, detail.effective_version_id, {
                                keepExisting: true,
                              });
                            })
                          }
                        >
                          看生效的那一版
                        </button>
                      </div>
                    )}
                  </div>
                )}
              </div>

              <div className="detail-section">
                <div className="detail-section-header">
                  <h3 className="detail-section-title">依据的原话</h3>
                  {onOpenConversation &&
                    detail.version.evidence.length === 0 &&
                    (detail.anchor !== null || detail.version.session_id !== null) && (
                      <button
                        type="button"
                        className="link-btn"
                        disabled={submitting}
                        onClick={() =>
                          guardDirtyAction(() => {
                            void handleOpenEvidenceConversation(null);
                          })
                        }
                      >
                        查看整段对话
                      </button>
                    )}
                </div>
                {detail.version.evidence.length === 0 ? (
                  <p className="muted">这条记忆没有附带对话原话。</p>
                ) : (
                  <div className="evidence-item-stack">
                    {detail.version.evidence.map((ev) => {
                      const isOpen = openEvidenceOrd === ev.ord;
                      return (
                        <div key={ev.ord} className="evidence-box">
                          <div className="evidence-quote-header">
                            {ev.quote ? (
                              <p className="evidence-quote-text bidi-isolate">「{ev.quote}」</p>
                            ) : (
                              <p className="muted">未记录原话文字</p>
                            )}
                            <div className="detail-meta-row">
                              <span>{sourceStateLabel(ev.source_state)}</span>
                              {detail.version.provider && (
                                <>
                                  <span>·</span>
                                  <span>
                                    {formatLocalDate(detail.version.recorded_at)}，
                                    {providerLabel(detail.version.provider)}
                                  </span>
                                </>
                              )}
                              {onOpenConversation &&
                                (ev.event_id !== null ||
                                  detail.anchor !== null ||
                                  detail.version.session_id !== null) && (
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
                              {ev.event_id && (
                                <button
                                  type="button"
                                  className="link-btn"
                                  onClick={() =>
                                    void toggleEvidenceContext(ev.ord, ev.event_id!, ev.quote)
                                  }
                                >
                                  {isOpen ? "收起前后对话" : "查看前后对话"}
                                </button>
                              )}
                            </div>
                          </div>

                          {isOpen &&
                            (evidenceLoading ? (
                              <p className="list-empty">正在读取前后对话…</p>
                            ) : evidenceWindow ? (
                              <EventContextBlock
                                window={evidenceWindow}
                                highlightMatchedEventId={
                                  ev.source_state === "matched" ? ev.event_id : null
                                }
                                highlightQuote={ev.source_state === "matched" ? ev.quote : null}
                              />
                            ) : (
                              <p className="list-empty">
                                {evidenceMsg ?? "无法读取对应的前后对话。"}
                              </p>
                            ))}
                        </div>
                      );
                    })}
                  </div>
                )}
              </div>

              <div className="detail-section">
                <div className="detail-section-header">
                  <h3 className="detail-section-title">全部版本</h3>
                  {detail.versions_total > detail.versions.length && (
                    <span className="muted">
                      共 {detail.versions_total} 个版本，仅显示最近 {detail.versions.length} 个
                    </span>
                  )}
                </div>
                <div className="detail-list-card">
                  {detail.versions.map((ver, idx) => {
                    const isEffective = detail.effective_version_id === ver.version_id;
                    const isHead = detail.head_version_id === ver.version_id;
                    const approval = findApprovalActionForVersion(detail.actions, ver.version_id);
                    const submitter =
                      ver.author_kind === "human"
                        ? "你直接写入"
                        : `${providerLabel(ver.provider)} 提交`;
                    const verNum = detail.versions_total - idx;

                    const canUndoMissingSession = Boolean(
                      onRequestUndoSession &&
                        ver.author_kind === "agent" &&
                        ver.session_id === null &&
                        ver.provider &&
                        ver.native_session_id,
                    );

                    return (
                      <div key={ver.version_id} className="detail-list-row">
                        <p className={isEffective ? "detail-list-row-primary" : undefined}>
                          第 {verNum} 版
                          {isEffective ? "（当前生效）" : isHead ? "（最新）" : ""}
                          {ver.category ? ` · ${categoryLabel(ver.category)}` : ""}
                          {(ver.background ?? false) && (
                            <span className="reflect-badge reflect-badge-inline">后台整理</span>
                          )}
                        </p>
                        <p className="muted">
                          {formatLocalDateTime(ver.recorded_at)}，{submitter}
                          {approval
                            ? `；${formatLocalDateTime(approval.recorded_at)}，${reviewActorLabel(approval.actor)}${reviewActionLabel(approval.action)}`
                            : ""}
                        </p>
                        {canUndoMissingSession && (
                          <div className="version-undo-row">
                            <button
                              type="button"
                              className="link-btn"
                              disabled={submitting}
                              onClick={() =>
                                guardDirtyAction(() => {
                                  updateSavedDraft(null);
                                  onRequestUndoSession!(ver.provider!, ver.native_session_id!);
                                })
                              }
                            >
                              撤销这次会话写入的记忆…
                            </button>
                          </div>
                        )}
                      </div>
                    );
                  })}
                </div>
              </div>

              <div className="detail-section">
                <div className="detail-section-header">
                  <h3 className="detail-section-title">处理记录</h3>
                  {detail.actions_total > detail.actions.length && (
                    <span className="muted">
                      共 {detail.actions_total} 条，仅显示最近 {detail.actions.length} 条
                    </span>
                  )}
                </div>
                {detail.actions.length === 0 ? (
                  <p className="muted">还没有处理记录。</p>
                ) : (
                  <div className="detail-list-card">
                    {detail.actions.map((act, idx) => (
                      <div
                        key={`${act.version_id}-${act.recorded_at}-${idx}`}
                        className="detail-list-row"
                      >
                        <p>
                          {formatLocalDateTime(act.recorded_at)} · {reviewActorLabel(act.actor)}
                          {reviewActionLabel(act.action)}
                        </p>
                        {act.reason && <p className="muted bidi-isolate">理由：{act.reason}</p>}
                      </div>
                    ))}
                  </div>
                )}
              </div>

              <div className="detail-section">
                <h3 className="detail-section-title">引用</h3>
                {detail.version.refs.length === 0 ? (
                  <p className="muted">没有附带引用。</p>
                ) : (
                  <div className="detail-list-card">
                    {detail.version.refs.map((ref, idx) => (
                      <div key={`${ref.kind}-${idx}`} className="detail-list-row">
                        <div className="ref-row">
                          <span className="ref-kind-tag">{refKindLabel(ref.kind)}</span>
                          <span className="mono bidi-isolate">{ref.value}</span>
                        </div>
                      </div>
                    ))}
                  </div>
                )}
              </div>
            </div>
          </div>

          <div className="action-bar">
            {editing ? (
              <>
                <button
                  type="button"
                  className="btn btn-primary"
                  disabled={actionsLocked || !contentChanged}
                  title={contentChanged ? undefined : "内容还没有改动"}
                  onClick={() => void doSaveEdit()}
                >
                  {submitting ? "正在保存…" : "保存修改"}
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
                  className="btn"
                  disabled={actionsLocked || pinDisabledReason !== null}
                  title={pinDisabledReason ?? undefined}
                  onClick={() => void doPinToggle()}
                >
                  <Icon name={isPinned ? "lock_open" : "lock_closed"} size={16} />
                  <span>{isPinned ? "解除锁定" : "锁定"}</span>
                </button>

                <button
                  type="button"
                  className="btn"
                  disabled={actionsLocked || editDisabledReason !== null}
                  title={editDisabledReason ?? undefined}
                  onClick={() => {
                    const d = draftFromDetail(detail);
                    updateSavedDraft({
                      memoryId: detail.memory_id,
                      draft: d,
                      baseline: d,
                      conflictLatest: null,
                    });
                  }}
                >
                  <Icon name="edit" size={16} />
                  <span>修改</span>
                </button>

                <button
                  type="button"
                  className="btn"
                  disabled={actionsLocked || revokeDisabledReason !== null}
                  title={revokeDisabledReason ?? undefined}
                  onClick={() => setPendingConfirm({ kind: "revoke" })}
                >
                  <Icon name="arrow_undo" size={16} />
                  <span>撤销生效</span>
                </button>

                <button
                  type="button"
                  className="btn"
                  disabled={actionsLocked || archiveDisabledReason !== null}
                  title={archiveDisabledReason ?? undefined}
                  onClick={() => {
                    setArchiveReason("");
                    setPendingConfirm({ kind: "archive" });
                  }}
                >
                  <Icon name="archive" size={16} />
                  <span>归档</span>
                </button>

                {(isArchived || isSuperseded) && (
                  <button
                    type="button"
                    className="btn btn-primary"
                    disabled={actionsLocked || restoreDisabledReason !== null}
                    title={restoreDisabledReason ?? undefined}
                    onClick={() => void doRestore()}
                  >
                    <span>恢复</span>
                  </button>
                )}

                {onRequestPurge && (
                  <button
                    type="button"
                    className="btn btn-danger-subtle action-bar-purge"
                    disabled={submitting}
                    onClick={() =>
                      onRequestPurge({ kind: "memory", id: detail.memory_id }, detail.version.title)
                    }
                  >
                    <Icon name="delete" size={16} />
                    <span>永久删除…</span>
                  </button>
                )}

                {disabledHint && <p className="action-bar-hint">{disabledHint}</p>}
              </>
            )}
          </div>
        </div>
      ) : (
        <div className="center-state">
          <div className="center-state-card">
            <Icon name="book" size={44} />
            <h2 className="center-state-title">没有可显示的记忆</h2>
            <p className="muted">换一个项目或状态筛选试试。</p>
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

      {pendingConfirm?.kind === "archive" && detail && (
        <ConfirmDialog
          title="归档这条记忆？"
          description={`将归档「${detail.version.title}」。归档后不再参与生效，以后可以随时恢复。`}
          confirmLabel="确认归档"
          busy={submitting}
          reasonInput={{
            label: "归档理由（选填）",
            value: archiveReason,
            placeholder: "例如：已改为自动处理，不再需要",
            onChange: setArchiveReason,
          }}
          onConfirm={() => void doArchive()}
          onCancel={() => setPendingConfirm(null)}
        />
      )}

      {pendingConfirm?.kind === "revoke" && detail && (
        <ConfirmDialog
          title="撤销这条记忆的生效状态？"
          description={`撤销后，「${detail.version.title}」将不再对后续对话生效，内容仍会保留。`}
          confirmLabel="确认撤销生效"
          busy={submitting}
          onConfirm={() => void doRevoke()}
          onCancel={() => setPendingConfirm(null)}
        />
      )}
    </section>
  );
}
