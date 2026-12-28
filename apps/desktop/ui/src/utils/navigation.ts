import type {
  MemoryListStateInput,
  SearchInput,
  SearchLayerInput,
  SearchMemoryHitView,
  SearchResultView,
} from "../bindings";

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
}

export interface ReviewReturnState {
  memoryId: string | null;
  projectFilter: string;
  providerFilter: string;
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
