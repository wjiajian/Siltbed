import { vi, type Mock } from "vitest";
import type { DesktopTransport, ThemePreference } from "../api/types";
import type {
  AccessPolicyView,
  ConnectionStatusView,
  DaemonStatusView,
  EmbeddingCatalogView,
  EmbeddingConsentPreviewView,
  EmbeddingProjectsView,
  EmbeddingStatusView,
  EventWindowView,
  MemoryDetailView,
  MemoryListItemView,
  ModelDownloadStatusView,
  PendingReviewItemView,
  PresenceStatusView,
  ProjectSummaryView,
  ReflectConsentPreviewView,
  ReflectEnginesView,
  ReflectStatusView,
  RemoteProfileView,
  SourceStatusView,
  SourcesView,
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

export function makeSourceStatus(
  overrides: Partial<SourceStatusView> = {},
): SourceStatusView {
  return {
    provider: "claude_code",
    display_name: "Claude Code",
    enabled: true,
    root_dir: "/tmp/mock-claude",
    is_default_dir: true,
    dir_exists: true,
    sessions: 12,
    events: 240,
    last_ok_at: FIXTURE_NOW - 120_000,
    error_count: 0,
    updated_at: FIXTURE_NOW - 120_000,
    hidden_chars: false,
    ...overrides,
  };
}

export function makeSourcesView(overrides: Partial<SourcesView> = {}): SourcesView {
  return {
    sources: [
      makeSourceStatus({ provider: "claude_code", display_name: "Claude Code" }),
      makeSourceStatus({
        provider: "codex",
        display_name: "Codex",
        root_dir: "/tmp/mock-codex",
        sessions: 8,
      }),
      makeSourceStatus({
        provider: "antigravity",
        display_name: "Antigravity",
        root_dir: "/tmp/mock-gemini",
        sessions: 5,
      }),
    ],
    ...overrides,
  };
}

export function makeRemoteProfile(
  overrides: Partial<RemoteProfileView> = {},
): RemoteProfileView {
  return {
    profile: "online",
    base_url: "https://api.example.com/v1",
    host: "api.example.com",
    model: "example-embedding",
    dimensions: 1024,
    min_similarity: 0.5,
    spec_id: "spec-online-1",
    key: "ready",
    in_use: false,
    consented: false,
    ...overrides,
  };
}

export function makeEmbeddingCatalog(
  overrides: Partial<EmbeddingCatalogView> = {},
): EmbeddingCatalogView {
  return {
    config: {
      state: "builtin",
      reason: null,
      reason_message: null,
      active_profile: "qwen3-embedding-0.6b",
      active_model: "qwen3-embedding-0.6b",
    },
    models: [
      {
        name: "qwen3-embedding-0.6b",
        dimensions: 1024,
        total_bytes: 1_288_490_188,
        downloaded_bytes: 1_288_490_188,
        state: "ready",
        in_use: true,
      },
      {
        name: "multilingual-e5-small",
        dimensions: 384,
        total_bytes: 511_705_088,
        downloaded_bytes: 0,
        state: "missing",
        in_use: false,
      },
    ],
    remotes: [],
    invalid_profiles: [],
    consent: null,
    consent_revision: 1,
    ...overrides,
  };
}

export function makeEmbeddingStatus(
  overrides: Partial<EmbeddingStatusView> = {},
): EmbeddingStatusView {
  return {
    state: { state: "idle" },
    model: "qwen3-embedding-0.6b",
    dimensions: 1024,
    vectors_stored: 100,
    entities_stored: 50,
    pending_memories: 0,
    pending_events: 0,
    skipped_entities: 0,
    file_bytes: 4_194_304,
    query_state: { state: "ready" },
    remote: null,
    ...overrides,
  };
}

export function makeEmbeddingProjects(
  overrides: Partial<EmbeddingProjectsView> = {},
): EmbeddingProjectsView {
  return {
    projects: [
      {
        project_id: "proj-alpha",
        name: "示例项目甲",
        hidden_chars: false,
        merged: [{ project_id: "proj-alpha-old", name: "旧项目甲", hidden_chars: false }],
        memories: 20,
        events: 300,
        blocked: null,
      },
      {
        project_id: "proj-beta",
        name: "示例项目乙",
        hidden_chars: false,
        merged: [],
        memories: 10,
        events: 150,
        blocked: null,
      },
      {
        project_id: "proj-blocked",
        name: "禁止外发项目",
        hidden_chars: false,
        merged: [],
        memories: 5,
        events: 40,
        blocked: "no_egress",
      },
      {
        project_id: "proj-unsorted",
        name: "未分类",
        hidden_chars: false,
        merged: [],
        memories: 3,
        events: 20,
        blocked: "unsorted",
      },
    ],
    ...overrides,
  };
}

export function makeConsentPreview(
  overrides: Partial<EmbeddingConsentPreviewView> = {},
): EmbeddingConsentPreviewView {
  return {
    profile: "online",
    spec_id: "spec-online-1",
    base_url: "https://api.example.com/v1",
    host: "api.example.com",
    model: "example-embedding",
    dimensions: 1024,
    include_events: false,
    projects: [
      { project_id: "proj-alpha", name: "示例项目甲", hidden_chars: false },
      { project_id: "proj-alpha-old", name: "旧项目甲", hidden_chars: false },
    ],
    stats: {
      memories: 20,
      memory_chars: 3200,
      events: 0,
      event_chars: 0,
      withheld_unapproved: 2,
      withheld_secret: 1,
    },
    ...overrides,
  };
}

export function makeReflectEngines(
  overrides: Partial<ReflectEnginesView> = {},
): ReflectEnginesView {
  return {
    config: {
      state: "off",
      reason: null,
      reason_message: null,
      sources: { claude_code: null, codex: null, antigravity: null },
    },
    agents: [
      { kind: "claude-code", detected: "/opt/homebrew/bin/claude", configured: null },
      { kind: "codex", detected: null, configured: null },
    ],
    apis: [],
    invalid_engines: [],
    ...overrides,
  };
}

export function makeReflectStatus(
  overrides: Partial<ReflectStatusView> = {},
): ReflectStatusView {
  return {
    state: { state: "off" },
    consent: null,
    consent_revision: 0,
    sources: [],
    daily_limit: 20,
    pending_limit: 20,
    reflected_today: 0,
    waiting_sessions: 0,
    waiting_new_sessions: 0,
    waiting_backlog_sessions: 0,
    pending_proposals: 0,
    approved_proposals: 0,
    dismissed_proposals: 0,
    total_proposals: 0,
    approval_rate: null,
    blocked_sessions: 0,
    failed_sessions: 0,
    ...overrides,
  };
}

export function makeReflectConsentPreview(
  overrides: Partial<ReflectConsentPreviewView> = {},
): ReflectConsentPreviewView {
  return {
    sources: [
      {
        provider: "claude_code",
        engine_id: "eid-claude-1",
        engine_kind: "claude-code",
        destination: "claude",
        model: "sonnet",
      },
    ],
    additional_party_sources: [],
    projects: [
      { project_id: "proj-alpha", name: "示例项目甲", hidden_chars: false },
      { project_id: "proj-alpha-old", name: "旧项目甲", hidden_chars: false },
    ],
    include_backlog: false,
    sessions: 5,
    chars: 12400,
    additional_party_projects: [],
    consent_revision: 1,
    all_loopback: false,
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
    batchDismiss: vi.fn(async (input) => ({
      results: input.items.map((it) => ({
        memory_id: it.memory_id,
        result: { status: "dismissed" as const, version_id: it.version_id },
      })),
      stopped_on_unknown: false,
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
    sources: vi.fn(async () => makeSourcesView()),
    embeddingStatus: vi.fn(async () => makeEmbeddingStatus()),
    embeddingCatalog: vi.fn(async () => makeEmbeddingCatalog()),
    embeddingConsentSummary: vi.fn(async () => ({
      consent: null,
      consent_revision: 1,
    })),
    downloadStatus: vi.fn(async (): Promise<ModelDownloadStatusView> => ({ state: "idle" })),
    embeddingProjects: vi.fn(async () => makeEmbeddingProjects()),
    embeddingConsentPreview: vi.fn(async () => makeConsentPreview()),
    setAccessPolicy: vi.fn(async (input) =>
      makeAccessPolicy({
        agent_mode: input.agent_mode ?? input.expected.agent_mode,
        require_terminal: input.require_terminal ?? input.expected.require_terminal,
      }),
    ),
    setSourceEnabled: vi.fn(async (input) =>
      makeSourceStatus({ provider: input.provider, enabled: input.enabled }),
    ),
    pickAndSetSourceDir: vi.fn(async (input) => ({
      outcome: "updated" as const,
      source: makeSourceStatus({
        provider: input.provider,
        root_dir: `/tmp/picked-${input.provider}`,
        is_default_dir: false,
      }),
    })),
    resetSourceDir: vi.fn(async (input) =>
      makeSourceStatus({ provider: input.provider, is_default_dir: true }),
    ),
    startModelDownload: vi.fn(
      async (input): Promise<ModelDownloadStatusView> => ({
        state: "downloading",
        model: input.model,
        downloaded_bytes: 0,
        total_bytes: 511_705_088,
      }),
    ),
    pauseModelDownload: vi.fn(async (): Promise<ModelDownloadStatusView> => ({ state: "idle" })),
    useBuiltinModel: vi.fn(async () => ({ daemon: "reloaded" as const })),
    disableEmbedding: vi.fn(async () => ({ daemon: "reloaded" as const })),
    saveRemoteProvider: vi.fn(async (input) =>
      makeRemoteProfile({
        profile: input.profile ?? "online",
        base_url: input.base_url,
        model: input.model,
        dimensions: input.dimensions,
        min_similarity: input.min_similarity,
        key: input.api_key ? "ready" : "none",
      }),
    ),
    grantRemoteConsent: vi.fn(async (input) => ({
      spec_id: input.expected_spec_id,
      endpoint: "https://api.example.com/v1",
      model: "example-embedding",
      allowed_project_count: input.project_ids.length,
      include_events: input.include_events,
      revision: input.expected_consent_revision + 1,
      granted_at: FIXTURE_NOW,
      matched_profile: input.profile,
    })),
    useRemoteProvider: vi.fn(async () => ({ daemon: "reloaded" as const })),
    revokeRemoteConsent: vi.fn(async (input) => ({
      revoked: true,
      revision: (input.expected_consent_revision ?? 1) + 1,
      turned_off: true,
      daemon: "reloaded" as const,
      off_error: null,
    })),
    maintenanceOverview: vi.fn(async () => ({
      backups: [
        {
          file_name: "siltbed-20261229-090000.db",
          timestamp_ms: FIXTURE_NOW - 3_600_000,
          size_bytes: 2_621_440,
        },
      ],
      backups_total: 1,
      backups_error: null,
      backups_error_message: null,
      quarantine: [],
      quarantine_error: null,
      quarantine_error_message: null,
      cleanup_pending_since: null,
    })),
    maintenanceActivity: vi.fn(async () => ({
      purge: false,
      backup: false,
      scan: false,
    })),
    purgePlan: vi.fn(async () => ({
      outcome: "not_found" as const,
    })),
    purge: vi.fn(async () => ({
      outcome: "not_found" as const,
    })),
    undoSessionPlan: vi.fn(async () => ({
      outcome: "nothing_to_undo" as const,
      detail: { skipped: [] },
    })),
    undoSession: vi.fn(async () => ({
      outcome: "plan_changed" as const,
    })),
    createBackup: vi.fn(async () => ({
      outcome: "created" as const,
      detail: {
        file_name: "siltbed-20261229-180000.db",
        timestamp_ms: FIXTURE_NOW,
        size_bytes: 2_750_000,
      },
    })),
    triggerScan: vi.fn(async () => ({
      sources_scanned: 3,
      batches_ingested: 0,
      attributions_updated: 0,
      verifications_run: 0,
      source_errors: [],
      memory_imports: {
        files: 0,
        imported: 0,
        updated: 0,
        project_unknown: 0,
        too_large: 0,
        invalid_format: 0,
        blocked: 0,
        unreadable: 0,
        rejected: 0,
      },
    })),
    reflectStatus: vi.fn(async () => ({
      state: { state: "off" as const },
      consent: null,
      consent_revision: 0,
      sources: [],
      daily_limit: 20,
      pending_limit: 20,
      reflected_today: 0,
      waiting_sessions: 0,
      waiting_new_sessions: 0,
      waiting_backlog_sessions: 0,
      pending_proposals: 0,
      approved_proposals: 0,
      dismissed_proposals: 0,
      total_proposals: 0,
      approval_rate: null,
      blocked_sessions: 0,
      failed_sessions: 0,
    })),
    reflectEngines: vi.fn(async () => ({
      config: {
        state: "off" as const,
        reason: null,
        reason_message: null,
        sources: { claude_code: null, codex: null, antigravity: null },
      },
      agents: [
        { kind: "claude-code" as const, detected: null, configured: null },
        { kind: "codex" as const, detected: null, configured: null },
      ],
      apis: [],
      invalid_engines: [],
    })),
    reflectTestStatus: vi.fn(async () => ({ state: "idle" as const })),
    reflectConsentPreview: vi.fn(async (input) => ({
      sources: [],
      additional_party_sources: [],
      projects: [],
      include_backlog: input.include_backlog,
      sessions: 0,
      chars: 0,
      additional_party_projects: [],
      consent_revision: 0,
      all_loopback: false,
    })),
    assignReflectSource: vi.fn(async () => ({ daemon: "reloaded" as const })),
    setReflectAgent: vi.fn(async (input) => ({
      agent: {
        name: input.kind,
        program: "/opt/homebrew/bin/claude",
        model: input.model,
        engine_id: "fake-engine-id",
        executable: true,
      },
      daemon: "reloaded" as const,
    })),
    saveReflectApi: vi.fn(async (input) => ({
      api: {
        name: input.name ?? "api",
        base_url: input.base_url,
        host: "api.example.com",
        loopback: false,
        model: input.model,
        json_schema: input.json_schema,
        key: input.api_key ? ("ready" as const) : ("none" as const),
        engine_id: "fake-api-engine-id",
      },
      daemon: "reloaded" as const,
    })),
    testReflectEngine: vi.fn(async (input) => ({
      engine_name: input.engine_name,
      engine_id: input.expected_engine_id,
      elapsed_ms: 100,
      proposals: 1,
      dropped: 0,
    })),
    cancelReflectTest: vi.fn(async () => ({ state: "idle" as const })),
    grantReflectConsent: vi.fn(async (input) => ({
      revision: input.expected_consent_revision + 1,
      granted_at: FIXTURE_NOW,
      include_backlog: input.include_backlog,
      sources: [],
      allowed_project_ids: input.project_ids,
      allowed_project_count: input.project_ids.length,
    })),
    revokeReflectConsent: vi.fn(async () => ({ revision: 1 })),
    runReflectNow: vi.fn(async () => ({
      accepted: false,
      status: {
        state: { state: "off" as const },
        consent: null,
        consent_revision: 0,
        sources: [],
        daily_limit: 20,
        pending_limit: 20,
        reflected_today: 0,
        waiting_sessions: 0,
        waiting_new_sessions: 0,
        waiting_backlog_sessions: 0,
        pending_proposals: 0,
        approved_proposals: 0,
        dismissed_proposals: 0,
        total_proposals: 0,
        approval_rate: null,
        blocked_sessions: 0,
        failed_sessions: 0,
      },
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
