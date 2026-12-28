import { vi, type Mock } from "vitest";
import type { DesktopTransport, ThemePreference } from "../api/types";
import type {
  AccessPolicyView,
  ConnectionStatusView,
  DaemonStatusView,
  EventWindowView,
  MemoryDetailView,
  MemoryListItemView,
  PendingReviewItemView,
  PresenceStatusView,
  ProjectSummaryView,
} from "../bindings";

/**
 * One clock reading for all fixtures: two rows built a millisecond apart would otherwise sort by
 * recency in the opposite order from the one the test wrote down.
 */
const FIXTURE_NOW = Date.now();

export type MockedTransport = {
  [K in keyof DesktopTransport]: Mock<DesktopTransport[K]>;
};

export function makeProject(overrides: Partial<ProjectSummaryView> = {}): ProjectSummaryView {
  return {
    project_id: "proj-1",
    name: "示例项目",
    kind: "repo",
    merged_into: null,
    path_aliases: [],
    ...overrides,
  };
}

export function makeConnection(overrides: Partial<ConnectionStatusView> = {}): ConnectionStatusView {
  return {
    state: "connected",
    data_dir: "/tmp/test-siltbed",
    is_default_dir: true,
    client_version: "0.1.0-alpha.0",
    client_rpc_version: 1,
    daemon_version: "0.1.0-alpha.0",
    daemon_rpc_version: 1,
    store_schema_version: 5,
    message: null,
    ...overrides,
  };
}

export function makeAccessPolicy(overrides: Partial<AccessPolicyView> = {}): AccessPolicyView {
  return {
    agent_mode: "full",
    require_terminal: false,
    updated_at: 1_766_700_000_000,
    ...overrides,
  };
}

export function makeDaemonStatus(overrides: Partial<DaemonStatusView> = {}): DaemonStatusView {
  return {
    version: "0.1.0-alpha.0",
    rpc_version: 1,
    pid: 12345,
    sources: 3,
    sessions: 10,
    events: 100,
    active_memories: 5,
    pending_reviews: 1,
    issues: [],
    latest_seq: 10,
    verified_seq: 10,
    purge_cleanup_pending: false,
    index_ready: true,
    index_applied_seq: 10,
    index_lag: 0,
    writes_halted_reason: null,
    source_errors: [],
    projects: [makeProject()],
    access_policy: makeAccessPolicy(),
    ...overrides,
  };
}

export function makePresence(overrides: Partial<PresenceStatusView> = {}): PresenceStatusView {
  return {
    verified: false,
    expires_at: null,
    remaining_ms: 0,
    ...overrides,
  };
}

export function makePendingItem(
  overrides: Partial<PendingReviewItemView> = {},
): PendingReviewItemView {
  return {
    memory_id: "mem-1",
    scope: "project",
    project_id: "proj-1",
    lifecycle: "durable",
    topic_key: "topic-1",
    head_version_id: "ver-1",
    head_state: "proposed",
    head_category: "decision",
    head_stance: "affirmed",
    head_title: "默认标题",
    head_body: "默认正文内容。",
    head_reason: "测试原因",
    head_content_hash: "11".repeat(32),
    head_recorded_at: FIXTURE_NOW - 60_000,
    head_valid_from: null,
    head_valid_to: null,
    head_expires_at: null,
    head_supersedes_memory_id: null,
    head_provider: "claude_code",
    head_native_session_id: "ses-1",
    effective_version_id: null,
    effective_basis: null,
    effective_detail: null,
    pinned_at: null,
    needs_approval: true,
    pending_archive_proposal: null,
    pending_supersede: null,
    head_evidence: [
      {
        ord: 0,
        quote: "这是核对到的原话",
        event_id: "evt-1",
        source_state: "matched",
        span: { char_start: 0, char_end: 8 },
        denial_reasons: [
          { code: "body_does_not_match_quote", label: "正文和你的原话不完全一样" },
        ],
        gate_version: 1,
        checked_at: FIXTURE_NOW - 60_000,
        hidden_chars: false,
      },
    ],
    effective_evidence_stale: false,
    hidden_chars: false,
    ...overrides,
  };
}

export function makeMemoryListItem(
  overrides: Partial<MemoryListItemView> = {},
): MemoryListItemView {
  return {
    memory_id: "mem-eff-1",
    version_id: "ver-eff-1",
    scope: "project",
    project_id: "proj-1",
    lifecycle: "durable",
    topic_key: "topic-eff",
    category: "decision",
    stance: "affirmed",
    title: "生效记忆标题",
    body_excerpt: "生效记忆正文。",
    body_chars: 7,
    head_state: "active",
    effective_basis: "human_approved",
    has_pending_update: false,
    pinned: false,
    archived_at: null,
    superseded_by: null,
    valid_from: null,
    valid_to: null,
    expires_at: null,
    active_now: true,
    recorded_at: FIXTURE_NOW - 3_600_000,
    approved_at: FIXTURE_NOW - 3_500_000,
    provider: "claude_code",
    hidden_chars: false,
    ...overrides,
  };
}

export function makeMemoryDetail(overrides: Partial<MemoryDetailView> = {}): MemoryDetailView {
  const baseRecorded = FIXTURE_NOW - 3_600_000;
  return {
    memory_id: "mem-eff-1",
    scope: "project",
    project_id: "proj-1",
    lifecycle: "durable",
    topic_key: "topic-eff",
    head_version_id: "ver-eff-1",
    head_state: "active",
    effective_version_id: "ver-eff-1",
    effective_basis: "human_approved",
    has_pending_update: false,
    superseded_by: null,
    pinned_at: null,
    archived_at: null,
    unverified: false,
    pending_archive_proposal: null,
    pending_supersede: null,
    version: {
      version_id: "ver-eff-1",
      category: "decision",
      stance: "affirmed",
      author_kind: "agent",
      recorded_at: baseRecorded,
      valid_from: null,
      valid_to: null,
      expires_at: null,
      content_hash: "aa".repeat(32),
      title: "生效记忆标题",
      body: "生效记忆正文。",
      reason: "测试提交",
      provider: "claude_code",
      native_session_id: "ses-1",
      session_id: "silt-ses-1",
      refs: [{ kind: "url", value: "https://example.invalid/doc", hidden_chars: false }],
      evidence: [
        {
          ord: 0,
          quote: "这是核对到的原话",
          event_id: "evt-1",
          source_state: "matched",
          hidden_chars: false,
        },
      ],
      hidden_chars: false,
    },
    versions: [
      {
        version_id: "ver-eff-1",
        author_kind: "agent",
        provider: "claude_code",
        native_session_id: "ses-1",
        session_id: "silt-ses-1",
        recorded_at: baseRecorded,
        category: "decision",
        stance: "affirmed",
        valid_from: null,
        valid_to: null,
        expires_at: null,
      },
    ],
    versions_total: 1,
    actions: [
      {
        action: "approve",
        actor: "human",
        version_id: "ver-eff-1",
        reason: null,
        recorded_at: baseRecorded + 100_000,
        hidden_chars: false,
      },
    ],
    actions_total: 1,
    anchor: { session_id: "silt-ses-1", event_id: "evt-1" },
    hidden_chars: false,
    ...overrides,
  };
}

export function makeEventWindow(overrides: Partial<EventWindowView> = {}): EventWindowView {
  return {
    session_id: "silt-ses-1",
    provider: "claude_code",
    native_session_id: "ses-1",
    project_id: "proj-1",
    before: [],
    event: {
      event_id: "evt-1",
      ordinal: 1,
      role: "user",
      author_kind: "human",
      occurred_at: FIXTURE_NOW - 120_000,
      text: "前缀文字，这是核对到的原话，后缀文字。",
      text_from: 0,
      total_chars: 19,
      next_text_from: null,
      hidden_chars: false,
    },
    after: [],
    hidden_chars: false,
    ...overrides,
  };
}

export function createFakeTransport(
  overrides: Partial<DesktopTransport> = {},
): MockedTransport {
  let theme: ThemePreference = "system";

  const base: MockedTransport = {
    connectionStatus: vi.fn(async () => makeConnection()),
    presenceStatus: vi.fn(async () => makePresence()),
    endVerification: vi.fn(async () => {}),
    verifyPresence: vi.fn(async () =>
      makePresence({ verified: true, expires_at: Date.now() + 300_000, remaining_ms: 300_000 }),
    ),
    accessPolicy: vi.fn(async () => makeAccessPolicy()),
    daemonStatus: vi.fn(async () => makeDaemonStatus()),
    listPendingReviews: vi.fn(async () => ({
      items: [makePendingItem()],
      total: 1,
      next_cursor: null,
    })),
    listMemories: vi.fn(async () => ({
      items: [makeMemoryListItem()],
      total: 1,
      next_cursor: null,
    })),
    memoryDetail: vi.fn(async () => ({
      outcome: "found" as const,
      detail: makeMemoryDetail(),
    })),
    eventContext: vi.fn(async () => ({
      outcome: "found" as const,
      detail: makeEventWindow(),
    })),
    listSessions: vi.fn(async () => ({
      items: [],
      total: 0,
      next_cursor: null,
    })),
    sessionEvents: vi.fn(async () => ({
      outcome: "session_not_found" as const,
    })),
    sessionMemories: vi.fn(async () => ({
      outcome: "session_not_found" as const,
    })),
    search: vi.fn(async () => ({
      hits: [],
      match_quality: "none" as const,
      next_cursor: null,
      semantic_mode: "disabled" as const,
      index_lagging: false,
      index_lag: 0,
    })),
    approve: vi.fn(async (input) => ({
      outcome: "approved" as const,
      detail: {
        memory_id: input.memory_id,
        version_id: input.version_id,
        superseded_memory_id: null,
        supersede_declined: false,
      },
    })),
    batchApprove: vi.fn(async (input) => ({
      results: input.items.map((it) => ({
        memory_id: it.memory_id,
        result: { status: "approved" as const, version_id: it.version_id },
      })),
      stopped_on_unknown: false,
    })),
    editAndApprove: vi.fn(async (input) => ({
      outcome: "edited" as const,
      detail: {
        state: {
          memory_id: input.memory_id,
          version_id: "ver-edited",
          is_head: true,
          head_state: "active" as const,
          is_effective: true,
          effective_version_id: "ver-edited",
          effective_basis: "human_approved" as const,
        },
        supersede_applied: false,
      },
    })),
    dismiss: vi.fn(async (input) => ({
      outcome: "dismissed" as const,
      detail: {
        memory_id: input.memory_id,
        version_id: input.version_id,
        superseded_memories: [],
      },
    })),
    dismissSession: vi.fn(async () => ({
      outcome: "completed" as const,
      detail: { dismissed_count: 1, memory_ids: ["mem-1"], superseded_memories: [] },
    })),
    archive: vi.fn(async (input) => ({
      outcome: "archived" as const,
      detail: { memory_id: input.memory_id, superseded_memories: [] },
    })),
    dismissArchive: vi.fn(async (input) => ({
      outcome: "dismissed" as const,
      detail: { memory_id: input.memory_id },
    })),
    revoke: vi.fn(async (input) => ({
      outcome: "revoked" as const,
      detail: {
        memory_id: input.memory_id,
        revoked_version_id: "ver-eff-1",
        new_head_state: "dismissed" as const,
        superseded_memories: [],
      },
    })),
    restore: vi.fn(async (input) => ({
      outcome: "restored" as const,
      detail: { memory_id: input.memory_id },
    })),
    pin: vi.fn(async (input) => ({
      outcome: "pinned" as const,
      detail: { memory_id: input.memory_id },
    })),
    unpin: vi.fn(async (input) => ({
      outcome: "unpinned" as const,
      detail: { memory_id: input.memory_id },
    })),
    getThemePreference: vi.fn(async () => theme),
    setThemePreference: vi.fn(async (next) => {
      theme = next;
      return theme;
    }),
  };

  for (const [key, fn] of Object.entries(overrides)) {
    if (fn) {
      (base as Record<string, unknown>)[key] = vi.fn(fn as (...args: unknown[]) => unknown);
    }
  }
  return base;
}
