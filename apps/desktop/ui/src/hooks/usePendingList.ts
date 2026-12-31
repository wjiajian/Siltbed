import { useCallback, useEffect, useLayoutEffect, useRef, useState } from "react";
import type { DesktopTransport } from "../api/types";
import type { AppError, PendingReviewItemView, ReviewCursorView } from "../bindings";
import { isConnectionOrProtocolError, presentAppError, toReadError } from "../utils/error";

export const PENDING_PAGE_LIMIT = 100;
export const PENDING_MAX_REFRESH_PAGES = 10;

export interface PendingLoadOptions {
  background?: boolean;
  selectNextAfterId?: string;
  stayOnMemoryId?: string;
}

export interface PendingListFetchedEvent {
  items: PendingReviewItemView[];
  total: number;
  isBg: boolean;
  selectNextAfterId?: string;
  stayOnMemoryId?: string;
  isCurrent: () => boolean;
}

interface UsePendingListParams {
  transport: DesktopTransport;
  projectFilter: string;
  providerFilter: string;
  backgroundOnly?: boolean;
  refreshToken: number;
  reconnectToken: number;
  submittingRef: React.RefObject<boolean>;
  hasDisplayedItem: () => boolean;
  onFetched: (event: PendingListFetchedEvent) => Promise<void> | void;
  onBackgroundFilterUnsupported?: () => void;
  onPresenceRequired: () => void;
  onConnectionIssue: (err: AppError) => void;
  onToast: (message: string, severity: "success" | "warning" | "error") => void;
}

/**
 * Manages pending review queue fetching, pagination, multi-page background refresh, single-active
 * request settling (Blocking #11), and automatic recovery when connection restores after failure.
 */
export function usePendingList({
  transport,
  projectFilter,
  providerFilter,
  backgroundOnly = false,
  refreshToken,
  reconnectToken,
  submittingRef,
  hasDisplayedItem,
  onFetched,
  onBackgroundFilterUnsupported,
  onPresenceRequired,
  onConnectionIssue,
  onToast,
}: UsePendingListParams) {
  const [items, setItems] = useState<PendingReviewItemView[]>([]);
  const [nextCursor, setNextCursor] = useState<ReviewCursorView | null>(null);
  const [loading, setLoading] = useState<boolean>(true);
  const [loadingMore, setLoadingMore] = useState<boolean>(false);
  const [pageError, setPageError] = useState<AppError | null>(null);
  const [routeMissing, setRouteMissing] = useState<boolean>(false);
  const [backgroundFilterUnsupported, setBackgroundFilterUnsupported] = useState<boolean>(false);

  const itemsRef = useRef<PendingReviewItemView[]>([]);
  const listReqRef = useRef<number>(0);
  const moreReqRef = useRef<number>(0);
  const loadedPagesRef = useRef<number>(1);
  const bgInFlightRef = useRef<boolean>(false);
  const pendingBgRefreshRef = useRef<boolean>(false);
  const lastLoadFailedRef = useRef<boolean>(false);
  const autoRetryUsedRef = useRef<boolean>(false);
  const lastRefreshTokenRef = useRef<number>(refreshToken);
  const lastReconnectTokenRef = useRef<number>(reconnectToken);
  const onFetchedRef = useRef(onFetched);
  const onBackgroundFilterUnsupportedRef = useRef(onBackgroundFilterUnsupported);
  const hasDisplayedItemRef = useRef(hasDisplayedItem);
  const onPresenceRequiredRef = useRef(onPresenceRequired);
  const onConnectionIssueRef = useRef(onConnectionIssue);
  const onToastRef = useRef(onToast);

  useLayoutEffect(() => {
    itemsRef.current = items;
  }, [items]);

  useLayoutEffect(() => {
    onFetchedRef.current = onFetched;
    onBackgroundFilterUnsupportedRef.current = onBackgroundFilterUnsupported;
  }, [onBackgroundFilterUnsupported, onFetched]);

  useLayoutEffect(() => {
    hasDisplayedItemRef.current = hasDisplayedItem;
  }, [hasDisplayedItem]);

  useLayoutEffect(() => {
    onPresenceRequiredRef.current = onPresenceRequired;
    onConnectionIssueRef.current = onConnectionIssue;
    onToastRef.current = onToast;
  }, [onConnectionIssue, onPresenceRequired, onToast]);

  const buildFilterInput = useCallback(
    (cursor: ReviewCursorView | null) => {
      const scope =
        projectFilter === "global"
          ? ("global" as const)
          : projectFilter === "all"
            ? null
            : ("project" as const);
      const project_id =
        projectFilter !== "all" && projectFilter !== "global" ? projectFilter : null;
      return {
        scope,
        project_id,
        provider: providerFilter === "all" ? null : providerFilter,
        native_session_id: null,
        ...(backgroundOnly ? { background_only: true } : {}),
        memory_id: null,
        limit: PENDING_PAGE_LIMIT,
        cursor,
      };
    },
    [backgroundOnly, projectFilter, providerFilter],
  );

  const fetchPages = useCallback(
    async (
      maxPages: number,
    ): Promise<{
      items: PendingReviewItemView[];
      total: number;
      nextCursor: ReviewCursorView | null;
      pagesFetched: number;
    }> => {
      const targetPages = Math.min(PENDING_MAX_REFRESH_PAGES, Math.max(1, maxPages));
      const merged: PendingReviewItemView[] = [];
      const seen = new Set<string>();
      let cursor: ReviewCursorView | null = null;
      let total = 0;
      let lastCursor: ReviewCursorView | null = null;
      let pagesFetched = 0;

      for (let i = 0; i < targetPages; i++) {
        const page = await transport.listPendingReviews(buildFilterInput(cursor));
        pagesFetched += 1;
        if (i === 0) {
          total = page.total;
        }
        for (const it of page.items) {
          if (
            !seen.has(it.memory_id) &&
            merged.length < PENDING_MAX_REFRESH_PAGES * PENDING_PAGE_LIMIT
          ) {
            seen.add(it.memory_id);
            merged.push(it);
          }
        }
        lastCursor = page.next_cursor;
        if (!lastCursor || merged.length >= PENDING_MAX_REFRESH_PAGES * PENDING_PAGE_LIMIT) {
          break;
        }
        cursor = lastCursor;
      }

      return { items: merged, total, nextCursor: lastCursor, pagesFetched };
    },
    [buildFilterInput, transport],
  );

  const fetchSingleByMemoryId = useCallback(
    async (memoryId: string): Promise<PendingReviewItemView | null> => {
      const res = await transport.listPendingReviews({
        scope: null,
        project_id: null,
        provider: null,
        native_session_id: null,
        memory_id: memoryId,
        limit: 1,
        cursor: null,
      });
      return res.items.find((it) => it.memory_id === memoryId) ?? null;
    },
    [transport],
  );

  const loadList = useCallback(
    async (opts: PendingLoadOptions = {}) => {
      const isBg = opts.background === true;
      if (isBg && submittingRef.current) {
        return;
      }
      // Coalesce overlapping background polls into a single trailing refresh.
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
        setPageError(null);
        setRouteMissing(false);
        setBackgroundFilterUnsupported(false);
        loadedPagesRef.current = 1;
      }

      let runOptions = opts;
      try {
        while (true) {
          const currentIsBg = runOptions.background === true;
          const pageCount = currentIsBg ? loadedPagesRef.current : 1;
          const fetched = await fetchPages(pageCount);
          if (reqId !== listReqRef.current) {
            return;
          }

          loadedPagesRef.current = Math.max(1, fetched.pagesFetched);
          lastLoadFailedRef.current = false;
          autoRetryUsedRef.current = false;
          setPageError(null);
          setRouteMissing(false);
          setBackgroundFilterUnsupported(false);
          setItems(fetched.items);
          setNextCursor(fetched.nextCursor);
          // Settle loading as soon as the latest effective request resolves (even if background
          // superseded an earlier slow foreground request — Blocking #11).
          setLoading(false);

          await onFetchedRef.current({
            items: fetched.items,
            total: fetched.total,
            isBg: currentIsBg,
            selectNextAfterId: runOptions.selectNextAfterId,
            stayOnMemoryId: runOptions.stayOnMemoryId,
            isCurrent: () => reqId === listReqRef.current,
          });

          if (currentIsBg && pendingBgRefreshRef.current && reqId === listReqRef.current) {
            pendingBgRefreshRef.current = false;
            runOptions = { background: true };
            continue;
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
          onPresenceRequiredRef.current();
          return;
        }
        if (err.kind === "route_not_found") {
          lastLoadFailedRef.current = true;
          if (backgroundOnly) {
            setItems([]);
            setNextCursor(null);
            setBackgroundFilterUnsupported(true);
            onBackgroundFilterUnsupportedRef.current?.();
          } else {
            setRouteMissing(true);
          }
          return;
        }
        lastLoadFailedRef.current = true;
        if (isConnectionOrProtocolError(err)) {
          if (!isBg || !hasDisplayedItemRef.current()) {
            setPageError(err);
          }
          onConnectionIssueRef.current(err);
          return;
        }
        if (!isBg || !hasDisplayedItemRef.current()) {
          setPageError(err);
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
    [backgroundOnly, fetchPages, submittingRef],
  );

  // Initial load & filter changes.
  useEffect(() => {
    let cancelled = false;
    autoRetryUsedRef.current = false;
    void Promise.resolve().then(() => {
      if (!cancelled) {
        void loadList({ background: false });
      }
    });
    return () => {
      cancelled = true;
    };
  }, [loadList]);

  // Background refresh triggered when refreshToken advances after mount.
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

  // Reconnect recovery (Blocking #11): whenever connection probe succeeds, retry if last load
  // failed, regardless of whether App ever entered the `reconnecting` banner state.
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

  const loadMore = useCallback(async () => {
    if (!nextCursor || loadingMore || submittingRef.current) {
      return;
    }
    const baseListReq = listReqRef.current;
    const moreId = ++moreReqRef.current;
    setLoadingMore(true);
    try {
      const page = await transport.listPendingReviews(buildFilterInput(nextCursor));
      if (listReqRef.current !== baseListReq || moreReqRef.current !== moreId) {
        return;
      }
      loadedPagesRef.current = Math.min(PENDING_MAX_REFRESH_PAGES, loadedPagesRef.current + 1);
      setItems((prev) => {
        const existing = new Set(prev.map((x) => x.memory_id));
        return [...prev, ...page.items.filter((x) => !existing.has(x.memory_id))];
      });
      setNextCursor(page.next_cursor);
    } catch (rawErr) {
      if (listReqRef.current !== baseListReq || moreReqRef.current !== moreId) {
        return;
      }
      const err = toReadError(rawErr);
      if (err.kind === "presence_required") {
        setItems([]);
        onPresenceRequiredRef.current();
      } else if (isConnectionOrProtocolError(err)) {
        onConnectionIssueRef.current(err);
      } else {
        onToastRef.current(presentAppError(err).body, "error");
      }
    } finally {
      if (moreReqRef.current === moreId) {
        setLoadingMore(false);
      }
    }
  }, [buildFilterInput, loadingMore, nextCursor, submittingRef, transport]);

  const prependIfMissing = useCallback((item: PendingReviewItemView) => {
    setItems((prev) => (prev.some((it) => it.memory_id === item.memory_id) ? prev : [item, ...prev]));
  }, []);

  const replaceItemInList = useCallback((updated: PendingReviewItemView) => {
    setItems((prev) =>
      prev.map((it) => (it.memory_id === updated.memory_id ? updated : it)),
    );
  }, []);

  const clearList = useCallback(() => {
    listReqRef.current += 1;
    setItems([]);
    setNextCursor(null);
  }, []);

  const retryLoad = useCallback(() => {
    autoRetryUsedRef.current = false;
    void loadList({ background: false });
  }, [loadList]);

  return {
    items,
    itemsRef,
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
  };
}
