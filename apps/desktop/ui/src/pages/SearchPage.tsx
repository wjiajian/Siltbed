import {
  Fragment,
  useCallback,
  useEffect,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
  type KeyboardEvent,
} from "react";
import type { ToastOptions } from "../App";
import type { DesktopTransport } from "../api/types";
import type {
  AppError,
  MemoryProjectFilterInput,
  ProjectSummaryView,
  SearchEventHitView,
  SearchHitView,
  SearchLayerInput,
  SearchMemoryHitView,
  SearchSemanticModeView,
} from "../bindings";
import { RouteMissingView } from "../components/ConnectionView";
import { Icon } from "../components/Icon";
import { isConnectionOrProtocolError, presentAppError, toReadError } from "../utils/error";
import {
  categoryIcon,
  effectiveBasisLabel,
  formatLocalDateTime,
  projectDisplayName,
  providerLabel,
} from "../utils/format";
import {
  MAX_SEARCH_QUERY_CHARS,
  splitUnicodeHighlightSpans,
  validateSearchQuery,
} from "../utils/highlight";
import {
  inferMemoryListStateFromSearchHit,
  type ConversationTarget,
  type FrozenSearchRequest,
  type MemoryTarget,
  type SearchPageState,
  type SearchTimeRange,
  type SubmittedSearchFilters,
} from "../utils/navigation";

const SEARCH_DEBOUNCE_MS = 300;
const DAY_MS = 86_400_000;

interface SearchPageProps {
  transport: DesktopTransport;
  projects: readonly ProjectSummaryView[];
  state: SearchPageState;
  onStateChange(updater: (prev: SearchPageState) => SearchPageState): void;
  onPresenceRequired(): void;
  onConnectionIssue(err: AppError): void;
  onToast(
    message: string,
    severity: "success" | "warning" | "error",
    opts?: ToastOptions,
  ): void;
  onOpenConversation(target: ConversationTarget, scrollTop: number): void;
  onOpenPendingMemory(memoryId: string, scrollTop: number): void;
  onOpenMemoryDetail(target: MemoryTarget, scrollTop: number): void;
}

function toProjectFilterInput(projectFilter: string): MemoryProjectFilterInput {
  if (projectFilter === "all") return { kind: "all" };
  if (projectFilter === "global") return { kind: "global" };
  return { kind: "project", project_id: projectFilter };
}

function timeRangeToAfterMs(range: SearchTimeRange, nowMs: number): number | null {
  switch (range) {
    case "all":
      return null;
    case "7d":
      return nowMs - 7 * DAY_MS;
    case "30d":
      return nowMs - 30 * DAY_MS;
    case "1y":
      return nowMs - 365 * DAY_MS;
  }
}

export function semanticModeDescription(mode: SearchSemanticModeView): string {
  switch (mode) {
    case "merged":
      return "已合并语义搜索。";
    case "disabled":
      return "没启用语义模型，当前只用关键词。";
    case "keyword_fallback":
      return "这次只用了关键词（使用在线语义供应商时，为免把查询文字发出去，这里只用关键词；本地模型暂不可用时也会回退）。";
  }
}

function searchEventSpeakerText(ev: SearchEventHitView, provider?: string | null): string {
  if (ev.author_kind === "human") return "你说的";
  if (ev.author_kind === "agent") {
    return ev.role === "user"
      ? "由另一个 Agent 发来"
      : `${provider ? providerLabel(provider) : "Agent"} 说的`;
  }
  if (ev.author_kind === "unknown") return "来历不明";
  if (ev.author_kind === "compaction") return "会话压缩";
  if (ev.role === "system") return "系统消息";
  return "程序插入";
}

function memoryHitStateLabel(m: SearchMemoryHitView): string {
  if (m.destination === "pending_reviews") return "待审";
  if (m.archived) return "已归档";
  if (m.superseded_by !== null) return "已被取代";
  // B6: A version that is still effective MUST show its effective basis even if a newer head was dismissed!
  if (m.effective_basis !== null) return effectiveBasisLabel(m.effective_basis);
  if (m.head_state === "dismissed") return "已驳回";
  return "生效中";
}

function hitKey(hit: SearchHitView): string {
  if (hit.kind === "memory") {
    return `mem:${hit.detail.memory_id}:${hit.detail.version_id}`;
  }
  return `evt:${hit.detail.event_id}`;
}

export function SearchPage({
  transport,
  projects,
  state,
  onStateChange,
  onPresenceRequired,
  onConnectionIssue,
  onToast,
  onOpenConversation,
  onOpenPendingMemory,
  onOpenMemoryDetail,
}: SearchPageProps) {
  const [searching, setSearching] = useState<boolean>(false);
  const [loadingMore, setLoadingMore] = useState<boolean>(false);
  const [searchError, setSearchError] = useState<AppError | null>(null);
  const [routeMissing, setRouteMissing] = useState<boolean>(false);

  const scrollRef = useRef<HTMLDivElement | null>(null);
  const inputRef = useRef<HTMLInputElement | null>(null);
  const hitRefs = useRef<Map<number, HTMLButtonElement>>(new Map());
  const debounceTimerRef = useRef<number | null>(null);
  const isComposingRef = useRef<boolean>(false);
  const requestSeqRef = useRef<number>(0);
  const stateRef = useRef<SearchPageState>(state);
  const restoredScrollRef = useRef<boolean>(false);

  useLayoutEffect(() => {
    stateRef.current = state;
  }, [state]);

  // Restore scroll position when returning via "返回" without re-running search (§14.1).
  useLayoutEffect(() => {
    if (restoredScrollRef.current) return;
    restoredScrollRef.current = true;
    const scroller = scrollRef.current;
    if (scroller && state.scrollTop > 0) {
      scroller.scrollTop = state.scrollTop;
    }
  }, [state.scrollTop]);

  useLayoutEffect(() => {
    return () => {
      if (debounceTimerRef.current !== null) {
        window.clearTimeout(debounceTimerRef.current);
      }
      // Synchronously invalidate any in-flight request when unmounting (including on presence mask).
      requestSeqRef.current += 1;
    };
  }, []);

  const validation = useMemo(() => validateSearchQuery(state.query), [state.query]);
  const queryError =
    !validation.valid && validation.reason !== "empty" ? validation.message : null;

  // A9: Track whether current input/filters differ from the frozen request that produced `result`.
  const controlsDirtySinceSearch = useMemo(() => {
    if (!state.hasSearched || !state.lastSearchRequest || !state.lastSubmittedFilters) {
      return true;
    }
    const trimmed = state.query.trim();
    const f = state.lastSubmittedFilters;
    return (
      trimmed !== state.lastSubmittedQuery ||
      state.layer !== f.layer ||
      state.projectFilter !== f.projectFilter ||
      state.timeRange !== f.timeRange ||
      state.includeHumanOnlyStates !== f.includeHumanOnlyStates
    );
  }, [
    state.hasSearched,
    state.includeHumanOnlyStates,
    state.lastSearchRequest,
    state.lastSubmittedFilters,
    state.lastSubmittedQuery,
    state.layer,
    state.projectFilter,
    state.query,
    state.timeRange,
  ]);

  const cancelPendingDebounce = useCallback(() => {
    if (debounceTimerRef.current !== null) {
      window.clearTimeout(debounceTimerRef.current);
      debounceTimerRef.current = null;
    }
  }, []);

  const executeSearch = useCallback(
    async (
      overrides?: Partial<
        Pick<
          SearchPageState,
          "query" | "layer" | "projectFilter" | "timeRange" | "includeHumanOnlyStates"
        >
      >,
      opts: { appendCursor?: string | null } = {},
    ) => {
      const cur = stateRef.current;
      const isAppend = Boolean(opts.appendCursor);

      let frozenReq: FrozenSearchRequest;
      let submittedFilters: SubmittedSearchFilters;

      if (isAppend) {
        // A9: Pagination MUST reuse the exact frozen request (including `after` ms) that produced
        // the current cursor, and refuse if controls diverged since the search ran!
        const savedReq = cur.lastSearchRequest;
        const savedFilters = cur.lastSubmittedFilters;
        if (
          !savedReq ||
          !savedFilters ||
          cur.query.trim() !== cur.lastSubmittedQuery ||
          cur.layer !== savedFilters.layer ||
          cur.projectFilter !== savedFilters.projectFilter ||
          cur.timeRange !== savedFilters.timeRange ||
          cur.includeHumanOnlyStates !== savedFilters.includeHumanOnlyStates
        ) {
          return;
        }
        frozenReq = savedReq;
        submittedFilters = savedFilters;
      } else {
        const rawQuery = overrides?.query ?? cur.query;
        const layer = overrides?.layer ?? cur.layer;
        const projectFilter = overrides?.projectFilter ?? cur.projectFilter;
        const timeRange = overrides?.timeRange ?? cur.timeRange;
        const includeHumanOnlyStates =
          overrides?.includeHumanOnlyStates ?? cur.includeHumanOnlyStates;

        const check = validateSearchQuery(rawQuery);
        if (!check.valid) {
          // Invalidate any in-flight search so stale responses can never land over empty/invalid input.
          requestSeqRef.current += 1;
          setSearching(false);
          setLoadingMore(false);
          setSearchError(null);
          if (check.reason === "empty") {
            onStateChange((prev) => ({
              ...prev,
              lastSubmittedQuery: "",
              lastSearchRequest: null,
              lastSubmittedFilters: null,
              result: null,
              hasSearched: false,
              staleAfterPurge: false,
              selectedIndex: -1,
            }));
          }
          return;
        }

        frozenReq = {
          query: check.trimmed,
          layer,
          project: toProjectFilterInput(projectFilter),
          after: timeRangeToAfterMs(timeRange, Date.now()),
          before: null,
          include_human_only_states: includeHumanOnlyStates,
        };
        submittedFilters = {
          layer,
          projectFilter,
          timeRange,
          includeHumanOnlyStates,
        };
      }

      const seq = ++requestSeqRef.current;
      setSearchError(null);
      setRouteMissing(false);
      if (isAppend) {
        setLoadingMore(true);
      } else {
        setSearching(true);
      }

      try {
        const res = await transport.search({
          ...frozenReq,
          cursor: opts.appendCursor ?? null,
        });
        // Discard stale response if a newer search started while this one was in flight (§14.6).
        if (seq !== requestSeqRef.current) {
          return;
        }
        onStateChange((prev) => {
          if (isAppend && prev.result) {
            const seen = new Set(prev.result.hits.map(hitKey));
            const mergedHits = [
              ...prev.result.hits,
              ...res.hits.filter((h) => !seen.has(hitKey(h))),
            ];
            return {
              ...prev,
              lastSubmittedQuery: frozenReq.query,
              lastSearchRequest: frozenReq,
              lastSubmittedFilters: submittedFilters,
              result: { ...res, hits: mergedHits },
              hasSearched: true,
              staleAfterPurge: false,
            };
          }
          return {
            ...prev,
            lastSubmittedQuery: frozenReq.query,
            lastSearchRequest: frozenReq,
            lastSubmittedFilters: submittedFilters,
            result: res,
            hasSearched: true,
            staleAfterPurge: false,
            selectedIndex: res.hits.length > 0 ? 0 : -1,
            scrollTop: 0,
          };
        });
      } catch (rawErr) {
        if (seq !== requestSeqRef.current) {
          return;
        }
        const err = toReadError(rawErr);
        if (err.kind === "presence_required") {
          onPresenceRequired();
          return;
        }
        if (err.kind === "route_not_found") {
          setRouteMissing(true);
          return;
        }
        if (isConnectionOrProtocolError(err)) {
          onConnectionIssue(err);
        }
        setSearchError(err);
      } finally {
        if (seq === requestSeqRef.current) {
          setSearching(false);
          setLoadingMore(false);
        }
      }
    },
    [onConnectionIssue, onPresenceRequired, onStateChange, transport],
  );

  // If mounted with a pre-filled query (mock screenshot scenario) and no result yet, execute once
  // on mount ONLY — never on user typing or IME composition.
  const initialMountQueryRef = useRef<string>(state.query);
  const initialMountHasSearchedRef = useRef<boolean>(state.hasSearched);
  const initialMountHasResultRef = useRef<boolean>(state.result !== null);
  const initialMountStaleAfterPurgeRef = useRef<boolean>(Boolean(state.staleAfterPurge));
  const initialAutoRanRef = useRef<boolean>(false);
  useEffect(() => {
    if (
      !initialAutoRanRef.current &&
      !initialMountStaleAfterPurgeRef.current &&
      initialMountQueryRef.current.trim().length > 0 &&
      !initialMountHasSearchedRef.current &&
      !initialMountHasResultRef.current
    ) {
      initialAutoRanRef.current = true;
      void Promise.resolve().then(() => {
        void executeSearch({ query: initialMountQueryRef.current });
      });
    }
  }, [executeSearch]);

  const scheduleDebouncedSearch = useCallback(
    (nextQuery: string) => {
      cancelPendingDebounce();
      // B7: Immediately invalidate any in-flight search request as soon as input changes so a
      // stale response arriving during the 300ms debounce window can NEVER overwrite the screen!
      requestSeqRef.current += 1;
      setSearching(false);
      setLoadingMore(false);
      const check = validateSearchQuery(nextQuery);
      if (!check.valid) {
        void executeSearch({ query: nextQuery });
        return;
      }
      debounceTimerRef.current = window.setTimeout(() => {
        debounceTimerRef.current = null;
        if (!isComposingRef.current) {
          void executeSearch({ query: nextQuery });
        }
      }, SEARCH_DEBOUNCE_MS);
    },
    [cancelPendingDebounce, executeSearch],
  );

  const openHit = useCallback(
    (hit: SearchHitView) => {
      // §15.6.7: Invalidate any in-flight search request immediately on navigation so a late
      // pre-navigation response can never restore hits pruned while away.
      cancelPendingDebounce();
      requestSeqRef.current += 1;
      const currentScroll = scrollRef.current?.scrollTop ?? 0;
      onStateChange((prev) => ({ ...prev, scrollTop: currentScroll }));

      if (hit.kind === "memory") {
        const m = hit.detail;
        if (m.destination === "pending_reviews") {
          onOpenPendingMemory(m.memory_id, currentScroll);
        } else {
          onOpenMemoryDetail(
            {
              memoryId: m.memory_id,
              versionId: m.version_id,
              preferredState: inferMemoryListStateFromSearchHit(m),
            },
            currentScroll,
          );
        }
        return;
      }

      const ev = hit.detail;
      const primarySession = ev.sessions[0];
      if (!primarySession) {
        onToast("找不到这条消息所属的对话会话。", "warning");
        return;
      }
      onOpenConversation(
        {
          sessionId: primarySession.session_id,
          focusEventId: ev.event_id,
          locationNote: null,
          searchHit: {
            eventId: ev.event_id,
            snippet: ev.snippet,
            charStart: ev.char_start,
            charEnd: ev.char_end,
            highlights: ev.highlights,
            hiddenChars: ev.snippet_hidden_chars,
          },
        },
        currentScroll,
      );
    },
    [
      cancelPendingDebounce,
      onOpenConversation,
      onOpenMemoryDetail,
      onOpenPendingMemory,
      onStateChange,
      onToast,
    ],
  );

  const hits = state.result?.hits ?? [];

  const moveSelection = useCallback(
    (delta: 1 | -1) => {
      if (hits.length === 0) return;
      const curIdx = stateRef.current.selectedIndex;
      const nextIdx =
        curIdx < 0
          ? delta > 0
            ? 0
            : hits.length - 1
          : Math.max(0, Math.min(hits.length - 1, curIdx + delta));
      onStateChange((prev) => ({ ...prev, selectedIndex: nextIdx }));
      const el = hitRefs.current.get(nextIdx);
      if (el && typeof el.scrollIntoView === "function") {
        el.scrollIntoView({ block: "nearest" });
      }
    },
    [hits.length, onStateChange],
  );

  const handleInputKeyDown = (e: KeyboardEvent<HTMLInputElement>) => {
    if (e.nativeEvent.isComposing || isComposingRef.current) {
      return;
    }
    if (e.key === "ArrowDown") {
      if (hits.length > 0) {
        e.preventDefault();
        moveSelection(1);
      }
      return;
    }
    if (e.key === "ArrowUp") {
      if (hits.length > 0) {
        e.preventDefault();
        moveSelection(-1);
      }
      return;
    }
    if (e.key === "Enter") {
      e.preventDefault();
      cancelPendingDebounce();
      const check = validateSearchQuery(state.query);
      if (!check.valid) {
        void executeSearch({ query: state.query });
        return;
      }
      const queryUnchanged = !controlsDirtySinceSearch && !searching;
      if (queryUnchanged && state.selectedIndex >= 0 && hits[state.selectedIndex]) {
        openHit(hits[state.selectedIndex]!);
      } else {
        void executeSearch({ query: state.query });
      }
    }
  };

  const handleResultKeyDown = (e: KeyboardEvent<HTMLButtonElement>, idx: number, hit: SearchHitView) => {
    if (e.key === "ArrowDown") {
      e.preventDefault();
      moveSelection(1);
      hitRefs.current.get(Math.min(hits.length - 1, idx + 1))?.focus();
    } else if (e.key === "ArrowUp") {
      e.preventDefault();
      if (idx === 0) {
        inputRef.current?.focus();
      } else {
        moveSelection(-1);
        hitRefs.current.get(idx - 1)?.focus();
      }
    } else if (e.key === "Enter") {
      e.preventDefault();
      openHit(hit);
    }
  };

  const updateFilterAndSearch = (
    patch: Partial<
      Pick<SearchPageState, "layer" | "projectFilter" | "timeRange" | "includeHumanOnlyStates">
    >,
  ) => {
    cancelPendingDebounce();
    onStateChange((prev) => ({ ...prev, ...patch }));
    if (validateSearchQuery(stateRef.current.query).valid) {
      void executeSearch(patch);
    }
  };

  if (routeMissing) {
    return (
      <RouteMissingView
        pageLabel="搜索"
        onRetry={() => {
          setRouteMissing(false);
          void executeSearch();
        }}
      />
    );
  }

  const layers: ReadonlyArray<{ id: SearchLayerInput; label: string }> = [
    { id: "all", label: "全部" },
    { id: "memories", label: "记忆" },
    { id: "conversations", label: "对话" },
  ];

  return (
    <section
      ref={scrollRef}
      className="search-scroll"
      aria-label="搜索"
      onScroll={() => {
        const top = scrollRef.current?.scrollTop ?? 0;
        if (Math.abs(top - stateRef.current.scrollTop) > 8) {
          onStateChange((prev) => ({ ...prev, scrollTop: top }));
        }
      }}
    >
      <div className="search-content">
        <div className="search-header">
          <h2 className="detail-title">搜索</h2>
          <label htmlFor="siltbed-search-input" className="muted">
            同时搜记忆和对话，多个词用空格隔开（最多 {MAX_SEARCH_QUERY_CHARS} 字）
          </label>
          <div className="search-input-row">
            <input
              ref={inputRef}
              id="siltbed-search-input"
              type="search"
              className={queryError ? "field search-input search-input-invalid" : "field search-input"}
              placeholder="输入关键词按回车或停顿后搜索…"
              value={state.query}
              aria-invalid={queryError ? "true" : undefined}
              aria-describedby={queryError ? "siltbed-search-error" : undefined}
              onCompositionStart={() => {
                isComposingRef.current = true;
                cancelPendingDebounce();
                requestSeqRef.current += 1;
                setSearching(false);
                setLoadingMore(false);
              }}
              onCompositionEnd={(e) => {
                isComposingRef.current = false;
                const val = e.currentTarget.value;
                onStateChange((prev) => ({ ...prev, query: val }));
                scheduleDebouncedSearch(val);
              }}
              onChange={(e) => {
                const val = e.target.value;
                onStateChange((prev) => ({ ...prev, query: val }));
                if (!isComposingRef.current) {
                  scheduleDebouncedSearch(val);
                }
              }}
              onKeyDown={handleInputKeyDown}
            />
            {state.query.length > 0 && (
              <button
                type="button"
                className="btn btn-subtle"
                onClick={() => {
                  cancelPendingDebounce();
                  requestSeqRef.current += 1;
                  setSearching(false);
                  setLoadingMore(false);
                  setSearchError(null);
                  onStateChange((prev) => ({
                    ...prev,
                    query: "",
                    lastSubmittedQuery: "",
                    lastSearchRequest: null,
                    lastSubmittedFilters: null,
                    result: null,
                    hasSearched: false,
                    staleAfterPurge: false,
                    selectedIndex: -1,
                  }));
                  inputRef.current?.focus();
                }}
              >
                清空
              </button>
            )}
          </div>
          {queryError && (
            <p id="siltbed-search-error" className="tone-error search-validation-msg" role="alert">
              {queryError}
            </p>
          )}
        </div>

        <div className="search-filters">
          <div className="search-layer-group" role="group" aria-label="按内容类型筛选">
            {layers.map((item) => (
              <button
                key={item.id}
                type="button"
                className={state.layer === item.id ? "btn btn-selected" : "btn"}
                aria-pressed={state.layer === item.id}
                onClick={() => updateFilterAndSearch({ layer: item.id })}
              >
                {item.label}
              </button>
            ))}
          </div>

          <label className="filter-group">
            <span className="muted">项目</span>
            <select
              className="field field-compact"
              aria-label="按项目筛选搜索结果"
              value={state.projectFilter}
              onChange={(e) => updateFilterAndSearch({ projectFilter: e.target.value })}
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
            <span className="muted">时间</span>
            <select
              className="field field-compact"
              aria-label="按时间筛选搜索结果"
              value={state.timeRange}
              onChange={(e) =>
                updateFilterAndSearch({ timeRange: e.target.value as SearchTimeRange })
              }
            >
              <option value="all">不限</option>
              <option value="7d">近 7 天</option>
              <option value="30d">近 30 天</option>
              <option value="1y">近一年</option>
            </select>
          </label>

          <label className="search-checkbox-label">
            <input
              type="checkbox"
              className="checkbox-input"
              checked={state.includeHumanOnlyStates}
              onChange={(e) =>
                updateFilterAndSearch({ includeHumanOnlyStates: e.target.checked })
              }
            />
            <span>包括已驳回和已归档的</span>
          </label>
        </div>

        {state.result && (
          <div className="search-status-bar" role="status">
            <span className="search-status-count">已显示 {hits.length} 条。</span>
            <span className="muted">{semanticModeDescription(state.result.semantic_mode)}</span>
          </div>
        )}

        {state.result?.index_lagging && (
          <div className="notice-card notice-warning" role="status">
            <Icon name="info" className="notice-icon-warn" />
            <span className="notice-body">
              搜索索引稍有落后（滞后 {state.result.index_lag} 条），刚刚新增的对话或记忆可能暂时还搜不到。
            </span>
          </div>
        )}

        {searchError && (
          <div className="notice-card notice-danger" role="alert">
            <Icon name="error_circle" className="notice-icon-bad" />
            <span className="notice-body">{presentAppError(searchError).body}</span>
            <button type="button" className="btn" onClick={() => void executeSearch()}>
              重试
            </button>
          </div>
        )}

        {searching && !state.result ? (
          <p className="muted">正在搜索…</p>
        ) : state.staleAfterPurge && !state.hasSearched ? (
          <div className="notice-card notice-warning" role="status">
            <Icon name="info" className="notice-icon-warn" />
            <div className="notice-body">
              <p className="notice-title">内容有变，请重新搜索</p>
              <p className="muted">刚才执行过永久删除，已清空旧的搜索结果，搜索词仍为你保留。</p>
            </div>
            {validation.valid && (
              <button type="button" className="btn" onClick={() => void executeSearch()}>
                重新搜索
              </button>
            )}
          </div>
        ) : !state.hasSearched ? (
          <div className="search-idle-card">
            <Icon name="search" size={28} />
            <p className="notice-title">输入关键词开始搜索</p>
            <p className="muted">
              支持同时检索本机记忆与全部对话。查询文字只保留在内存里，不会发给在线语义供应商。
            </p>
          </div>
        ) : (
          <div className="search-results-card" role="region" aria-label="搜索结果">
            {searching && (
              <p className="search-refreshing-note muted">正在更新搜索结果…</p>
            )}

            {hits.length === 0 ? (
              <div className="search-empty-row">
                <p className="notice-title">没有找到匹配的内容</p>
                <p className="muted">换个说法、减少几个词，或放宽项目与时间筛选试试。</p>
              </div>
            ) : (
              <>
                {hits.map((hit, idx) => {
                  const isSelected = state.selectedIndex === idx;
                  const segments = splitUnicodeHighlightSpans(
                    hit.detail.snippet,
                    hit.detail.highlights,
                  );

                  if (hit.kind === "memory") {
                    const m = hit.detail;
                    const projName = projectDisplayName(m.scope, m.project_id, projects);
                    return (
                      <button
                        key={hitKey(hit)}
                        ref={(el) => {
                          if (el) hitRefs.current.set(idx, el);
                          else hitRefs.current.delete(idx);
                        }}
                        type="button"
                        className="list-row search-hit-row focus-inset"
                        aria-current={isSelected ? "true" : undefined}
                        onClick={() => openHit(hit)}
                        onMouseEnter={() =>
                          onStateChange((prev) =>
                            prev.selectedIndex === idx ? prev : { ...prev, selectedIndex: idx },
                          )
                        }
                        onKeyDown={(e) => handleResultKeyDown(e, idx, hit)}
                      >
                        <Icon name={categoryIcon(m.category)} />
                        <span className="search-hit-main">
                          <span className="search-hit-title-row">
                            <span className="search-hit-title bidi-isolate">{m.title}</span>
                            {m.stance === "rejected" && (
                              <span className="rejected-tag">
                                <Icon name="prohibited" size={16} />
                                <span>不要采用</span>
                              </span>
                            )}
                          </span>
                          <span className="search-hit-snippet bidi-isolate">
                            {segments.map((seg, sIdx) =>
                              seg.highlighted ? (
                                <mark key={sIdx} className="search-hit-mark">
                                  {seg.text}
                                </mark>
                              ) : (
                                <Fragment key={sIdx}>{seg.text}</Fragment>
                              ),
                            )}
                          </span>
                          <span className="list-row-meta bidi-isolate">
                            记忆 · {memoryHitStateLabel(m)} · {projName} ·{" "}
                            {formatLocalDateTime(m.recorded_at)}
                          </span>
                        </span>
                      </button>
                    );
                  }

                  const ev = hit.detail;
                  const primarySession = ev.sessions[0] ?? null;
                  const ts = ev.occurred_at ?? ev.recorded_at;
                  const convTitle =
                    primarySession?.session_title && primarySession.session_title.trim().length > 0
                      ? primarySession.session_title
                      : `${providerLabel(primarySession?.provider)}，${formatLocalDateTime(ts)}`;
                  const projName = primarySession?.project_id
                    ? projectDisplayName("project", primarySession.project_id, projects)
                    : "全局";

                  return (
                    <button
                      key={hitKey(hit)}
                      ref={(el) => {
                        if (el) hitRefs.current.set(idx, el);
                        else hitRefs.current.delete(idx);
                      }}
                      type="button"
                      className="list-row search-hit-row focus-inset"
                      aria-current={isSelected ? "true" : undefined}
                      onClick={() => openHit(hit)}
                      onMouseEnter={() =>
                        onStateChange((prev) =>
                          prev.selectedIndex === idx ? prev : { ...prev, selectedIndex: idx },
                        )
                      }
                      onKeyDown={(e) => handleResultKeyDown(e, idx, hit)}
                    >
                      <Icon name="chat" />
                      <span className="search-hit-main">
                        <span className="search-hit-title bidi-isolate">{convTitle}</span>
                        <span className="search-hit-snippet bidi-isolate">
                          {segments.map((seg, sIdx) =>
                            seg.highlighted ? (
                              <mark key={sIdx} className="search-hit-mark">
                                {seg.text}
                              </mark>
                            ) : (
                              <Fragment key={sIdx}>{seg.text}</Fragment>
                            ),
                          )}
                        </span>
                        <span className="list-row-meta bidi-isolate">
                          对话 · {searchEventSpeakerText(ev, primarySession?.provider)} · {projName}{" "}
                          · {formatLocalDateTime(ts)}
                          {ev.sessions.length > 1
                            ? ` · 另出现在 ${ev.sessions.length - 1} 段会话`
                            : ""}
                        </span>
                      </span>
                    </button>
                  );
                })}

                {state.result?.next_cursor && (
                  <div className="search-load-more">
                    <button
                      type="button"
                      className="btn"
                      disabled={loadingMore || searching || controlsDirtySinceSearch}
                      title={
                        controlsDirtySinceSearch
                          ? "搜索条件已改变，请先按回车或等待重新搜索"
                          : undefined
                      }
                      onClick={() =>
                        void executeSearch(undefined, {
                          appendCursor: state.result?.next_cursor ?? null,
                        })
                      }
                    >
                      {loadingMore ? "正在加载更多…" : "加载更多"}
                    </button>
                  </div>
                )}
              </>
            )}
          </div>
        )}
      </div>
    </section>
  );
}
