import type {
  MemoryListStateInput,
  SearchInput,
  SearchLayerInput,
  SearchMemoryHitView,
  SearchResultView,
} from "../bindings";
import type { SearchHitLocation } from "./longMessage";

export type AppPage = "review" | "memories" | "conversations" | "search" | "settings";

export type SearchTimeRange = "all" | "7d" | "30d" | "1y";

export interface ReviewTarget {
  memoryId: string;
}

export interface MemoryTarget {
  memoryId: string;
  versionId?: string | null;
  preferredState?: MemoryListStateInput;
}

export interface ConversationTarget {
  sessionId: string;
  focusEventId?: string | null;
  focusMemoryId?: string | null;
  /** Shown when jumping via placement/anchor without a matched source quote (§14.1). */
  locationNote?: string | null;
  /** Search hit location that opened this event, for §15.5 position-based own_words auto-expand. */
  searchHit?: SearchHitLocation | null;
}

export interface ReviewReturnState {
  memoryId: string | null;
  projectFilter: string;
  providerFilter: string;
  backgroundOnly?: boolean;
  scrollTop: number;
}

export interface MemoryReturnState {
  memoryId: string | null;
  versionId: string | null;
  projectFilter: string;
  stateFilter: MemoryListStateInput;
  scrollTop: number;
}

export interface ConversationReturnState {
  sessionId: string | null;
  projectFilter: string;
  providerFilter: string;
  onlyHuman: boolean;
  anchorEventId: string | null;
  /** Anchor message ordinal for fallback when exact event is absent (A10). */
  anchorOrdinal: number | null;
  /** Anchor message top offset relative to scroll viewport top in px (A10). */
  anchorScreenY: number | null;
  scrollTop: number;
}

export type FrozenSearchRequest = Omit<SearchInput, "cursor">;

export interface SubmittedSearchFilters {
  layer: SearchLayerInput;
  projectFilter: string;
  timeRange: SearchTimeRange;
  includeHumanOnlyStates: boolean;
}

export interface SearchPageState {
  query: string;
  lastSubmittedQuery: string;
  /** Exact query params (including frozen `after` ms) that produced `result` (A9). */
  lastSearchRequest: FrozenSearchRequest | null;
  lastSubmittedFilters: SubmittedSearchFilters | null;
  layer: SearchLayerInput;
  projectFilter: string;
  timeRange: SearchTimeRange;
  includeHumanOnlyStates: boolean;
  result: SearchResultView | null;
  hasSearched: boolean;
  /** True after a hard delete cleared cached results while preserving the query (§20.3). */
  staleAfterPurge?: boolean;
  selectedIndex: number;
  scrollTop: number;
}

export type BackEntry =
  | { page: "review"; state: ReviewReturnState }
  | { page: "memories"; state: MemoryReturnState }
  | { page: "conversations"; state: ConversationReturnState }
  | { page: "search"; scrollTop: number };

export function createInitialSearchState(): SearchPageState {
  return {
    query: "",
    lastSubmittedQuery: "",
    lastSearchRequest: null,
    lastSubmittedFilters: null,
    layer: "all",
    projectFilter: "all",
    timeRange: "all",
    includeHumanOnlyStates: false,
    result: null,
    hasSearched: false,
    staleAfterPurge: false,
    selectedIndex: -1,
    scrollTop: 0,
  };
}

/**
 * Clears cached search hits after a hard delete settles while preserving the typed query and
 * unaffected filters so the user sees 「内容有变，请重新搜索」 (§20.3).
 * If `purgedProjectIds` is provided, resets `projectFilter` to `"all"` when the selected project
 * was purged (or `"all"` when purged project scope could not be determined).
 */
export function clearSearchResultsAfterPurge(
  state: SearchPageState,
  purgedProjectIds?: ReadonlySet<string> | "all" | null,
): SearchPageState {
  const shouldMarkStale =
    state.hasSearched || state.result !== null || state.query.trim().length > 0;
  let nextProjectFilter = state.projectFilter;
  if (
    nextProjectFilter !== "all" &&
    nextProjectFilter !== "global" &&
    (purgedProjectIds === "all" ||
      (purgedProjectIds instanceof Set && purgedProjectIds.has(nextProjectFilter)))
  ) {
    nextProjectFilter = "all";
  }
  return {
    ...state,
    projectFilter: nextProjectFilter,
    lastSubmittedQuery: "",
    lastSearchRequest: null,
    lastSubmittedFilters: null,
    result: null,
    hasSearched: false,
    staleAfterPurge: shouldMarkStale,
    selectedIndex: -1,
    scrollTop: 0,
  };
}

/**
 * Determine which `MemoriesPage` state bucket will list a non-pending search memory hit (§11.1).
 */
export function inferMemoryListStateFromSearchHit(
  hit: SearchMemoryHitView,
): MemoryListStateInput {
  if (hit.archived) return "archived";
  if (hit.superseded_by !== null) return "superseded";
  if (hit.effective_basis !== null) return "effective";
  if (hit.head_state === "proposed") return "proposed";
  return "dismissed";
}

export type SearchGoneTarget =
  | { kind: "event"; eventId: string }
  | { kind: "session"; sessionId: string };

/**
 * Removes confirmed-missing events or sessions from the App-held search results while preserving
 * query text, filters, other hits, and scroll position (§15.6.7).
 * - Confirmed missing event: drops that event hit.
 * - Confirmed missing session: strips that session (and its title) from every event hit, dropping
 *   an event hit completely only when zero sessions remain on it.
 */
export function pruneGoneFromSearchState(
  state: SearchPageState,
  target: SearchGoneTarget,
): SearchPageState {
  const result = state.result;
  if (!result || result.hits.length === 0) {
    return state;
  }

  let changed = false;
  const nextHits: SearchResultView["hits"] = [];

  for (const hit of result.hits) {
    if (hit.kind !== "event") {
      nextHits.push(hit);
      continue;
    }

    if (target.kind === "event") {
      if (hit.detail.event_id === target.eventId) {
        changed = true;
        continue;
      }
      nextHits.push(hit);
      continue;
    }

    const keptSessions = hit.detail.sessions.filter((s) => s.session_id !== target.sessionId);
    if (keptSessions.length === hit.detail.sessions.length) {
      nextHits.push(hit);
      continue;
    }
    changed = true;
    if (keptSessions.length === 0) {
      continue;
    }
    nextHits.push({
      kind: "event",
      detail: {
        ...hit.detail,
        sessions: keptSessions,
        hidden_chars:
          hit.detail.snippet_hidden_chars || keptSessions.some((s) => s.hidden_chars),
      },
    });
  }

  if (!changed) {
    return state;
  }

  const nextSelectedIndex =
    nextHits.length === 0
      ? -1
      : state.selectedIndex >= 0
        ? Math.min(state.selectedIndex, nextHits.length - 1)
        : -1;

  return {
    ...state,
    result: {
      ...result,
      hits: nextHits,
    },
    selectedIndex: nextSelectedIndex,
  };
}
