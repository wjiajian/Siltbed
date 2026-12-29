import type {
  AccessPolicyView,
  EmbeddingCatalogView,
  EmbeddingConsentPreviewView,
  EmbeddingProjectsView,
  EmbeddingStatusView,
  ModelDownloadStatusView,
  RemoteProfileView,
  SourcesView,
} from "../bindings";

const NOW = Date.now();
const MB = 1024 * 1024;

export function createMockSettingsAccessPolicy(scenario: string): AccessPolicyView {
  if (scenario === "settings-search-masked" || scenario === "presence-gate") {
    return {
      agent_mode: "write_only",
      require_terminal: true,
      updated_at: NOW - 3_600_000,
    };
  }
  if (scenario === "settings-search-downloading") {
    return {
      agent_mode: "write_only",
      require_terminal: false,
      updated_at: NOW - 3_600_000,
    };
  }
  return {
    agent_mode: "full",
    require_terminal: false,
    updated_at: NOW - 3_600_000,
  };
}

export function createMockSources(scenario: string): SourcesView {
  if (scenario === "settings-sources-empty") {
    return { sources: [] };
  }
  if (scenario === "settings-sources-issues") {
    return {
      sources: [
        {
          provider: "claude_code",
          display_name: "Claude Code",
          enabled: true,
          root_dir: "/Volumes/Work/example-claude",
          is_default_dir: false,
          dir_exists: true,
          sessions: 120,
          events: 4820,
          last_ok_at: NOW - 120_000,
          error_count: 2,
          updated_at: NOW - 120_000,
          hidden_chars: false,
        },
        {
          provider: "codex",
          display_name: "Codex",
          enabled: false,
          root_dir: "/Users/example/.codex",
          is_default_dir: true,
          dir_exists: true,
          sessions: 135,
          events: 3910,
          last_ok_at: NOW - 7_200_000,
          error_count: 0,
          updated_at: NOW - 7_200_000,
          hidden_chars: false,
        },
        {
          provider: "antigravity",
          display_name: "Antigravity",
          enabled: true,
          root_dir: "/Volumes/MissingDrive/antigravity",
          is_default_dir: false,
          dir_exists: false,
          sessions: 64,
          events: 1480,
          last_ok_at: NOW - 86_400_000,
          error_count: 1,
          updated_at: NOW - 300_000,
          hidden_chars: false,
        },
      ],
    };
  }
  return {
    sources: [
      {
        provider: "claude_code",
        display_name: "Claude Code",
        enabled: true,
        root_dir: "/Users/example/.claude",
        is_default_dir: true,
        dir_exists: true,
        sessions: 120,
        events: 4820,
        last_ok_at: NOW - 120_000,
        error_count: 0,
        updated_at: NOW - 120_000,
        hidden_chars: false,
      },
      {
        provider: "codex",
        display_name: "Codex",
        enabled: scenario !== "settings-search-downloading",
        root_dir: "/Users/example/.codex",
        is_default_dir: true,
        dir_exists: true,
        sessions: 135,
        events: 3910,
        last_ok_at: NOW - 180_000,
        error_count: 0,
        updated_at: NOW - 180_000,
        hidden_chars: false,
      },
      {
        provider: "antigravity",
        display_name: "Antigravity",
        enabled: true,
        root_dir: "/Users/example/.gemini",
        is_default_dir: true,
        dir_exists: true,
        sessions: 64,
        events: 1480,
        last_ok_at: NOW - 300_000,
        error_count: 0,
        updated_at: NOW - 300_000,
        hidden_chars: false,
      },
    ],
  };
}

export function createMockEmbeddingCatalog(scenario: string): EmbeddingCatalogView {
  const qwenBytes = Math.round(1.2 * 1024 * MB);
  const e5Bytes = 488 * MB;

  if (scenario === "settings-search-mismatch") {
    const staleRemote: RemoteProfileView = {
      profile: "online",
      base_url: "https://api.example.com/v1",
      host: "api.example.com",
      model: "example-embedding-v2",
      dimensions: 1024,
      min_similarity: 0.5,
      spec_id: "spec-online-v1",
      key: "ready",
      in_use: false,
      consented: true,
    };
    return {
      config: {
        state: "off",
        reason: null,
        reason_message: null,
        active_profile: null,
        active_model: null,
      },
      models: [
        {
          name: "qwen3-embedding-0.6b",
          dimensions: 1024,
          total_bytes: qwenBytes,
          downloaded_bytes: qwenBytes,
          state: "ready",
          in_use: false,
        },
        {
          name: "multilingual-e5-small",
          dimensions: 384,
          total_bytes: e5Bytes,
          downloaded_bytes: 0,
          state: "missing",
          in_use: false,
        },
      ],
      remotes: [staleRemote],
      invalid_profiles: [],
      consent: {
        spec_id: "spec-online-v1",
        endpoint: "https://api.example.com/v1",
        model: "example-embedding-v2",
        allowed_project_count: 2,
        include_events: false,
        revision: 3,
        granted_at: NOW - 86_400_000,
        matched_profile: "online",
      },
      consent_revision: 3,
    };
  }

  if (scenario === "settings-search-unmatched-consent") {
    return {
      config: {
        state: "off",
        reason: null,
        reason_message: null,
        active_profile: null,
        active_model: null,
      },
      models: [
        {
          name: "qwen3-embedding-0.6b",
          dimensions: 1024,
          total_bytes: qwenBytes,
          downloaded_bytes: qwenBytes,
          state: "ready",
          in_use: false,
        },
      ],
      remotes: [],
      invalid_profiles: [],
      consent: {
        spec_id: "spec-removed-remote",
        endpoint: "https://legacy.example.com/v1",
        model: "legacy-embedding-v1",
        allowed_project_count: 2,
        include_events: false,
        revision: 4,
        granted_at: NOW - 86_400_000,
        matched_profile: null,
      },
      consent_revision: 4,
    };
  }

  if (scenario === "settings-search-invalid") {
    return {
      config: {
        state: "invalid",
        reason: "invalid_toml",
        reason_message: "config.toml 语法无效，请检查配置文件。",
        active_profile: null,
        active_model: null,
      },
      models: [
        {
          name: "qwen3-embedding-0.6b",
          dimensions: 1024,
          total_bytes: qwenBytes,
          downloaded_bytes: qwenBytes,
          state: "ready",
          in_use: false,
        },
        {
          name: "multilingual-e5-small",
          dimensions: 384,
          total_bytes: e5Bytes,
          downloaded_bytes: 0,
          state: "missing",
          in_use: false,
        },
      ],
      remotes: [],
      invalid_profiles: [
        {
          name: "broken-cloud",
          reason: "insecure_base_url",
          reason_message: "非本机回环地址必须使用 https://。",
        },
      ],
      consent: null,
      consent_revision: 1,
    };
  }

  if (
    scenario === "settings-search-remote" ||
    scenario === "settings-search-remote-spec-unknown"
  ) {
    const activeRemote: RemoteProfileView = {
      profile: "online",
      base_url: "https://api.example.com/v1",
      host: "api.example.com",
      model: "example-embedding-v2",
      dimensions: 1024,
      min_similarity: 0.5,
      spec_id: "spec-online-v1",
      key: "ready",
      in_use: true,
      consented: true,
    };
    const pendingRemote: RemoteProfileView = {
      profile: "online-2",
      base_url: "https://embed.lab.example:8443/v1",
      host: "embed.lab.example",
      model: "lab-embed-small",
      dimensions: 512,
      min_similarity: 0.45,
      spec_id: "spec-online-v2",
      key: "missing",
      in_use: false,
      consented: false,
    };
    return {
      config: {
        state: "remote",
        reason: null,
        reason_message: null,
        active_profile: "online",
        active_model: "example-embedding-v2",
      },
      models: [
        {
          name: "qwen3-embedding-0.6b",
          dimensions: 1024,
          total_bytes: qwenBytes,
          downloaded_bytes: qwenBytes,
          state: "ready",
          in_use: false,
        },
        {
          name: "multilingual-e5-small",
          dimensions: 384,
          total_bytes: e5Bytes,
          downloaded_bytes: 0,
          state: "missing",
          in_use: false,
        },
      ],
      remotes: [activeRemote, pendingRemote],
      invalid_profiles: [],
      consent: {
        spec_id: "spec-online-v1",
        endpoint: "https://api.example.com/v1",
        model: "example-embedding-v2",
        allowed_project_count: 2,
        include_events: false,
        revision: 3,
        granted_at: NOW - 86_400_000,
        matched_profile: "online",
      },
      consent_revision: 3,
    };
  }

  if (scenario === "settings-search-wizard" || scenario === "settings-search-masked") {
    const savedRemote: RemoteProfileView = {
      profile: "online",
      base_url: "https://api.example.com/v1",
      host: "api.example.com",
      model: "example-embedding",
      dimensions: 1024,
      min_similarity: 0.5,
      spec_id: "spec-online-wizard",
      key: "ready",
      in_use: false,
      consented: false,
    };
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
          total_bytes: qwenBytes,
          downloaded_bytes: qwenBytes,
          state: "ready",
          in_use: true,
        },
        {
          name: "multilingual-e5-small",
          dimensions: 384,
          total_bytes: e5Bytes,
          downloaded_bytes: 181 * MB,
          state: "incomplete",
          in_use: false,
        },
      ],
      remotes: [savedRemote],
      invalid_profiles: [],
      consent: null,
      consent_revision: 1,
    };
  }

  const isDownloading = scenario === "settings-search-downloading";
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
        total_bytes: qwenBytes,
        downloaded_bytes: qwenBytes,
        state: "ready",
        in_use: true,
      },
      {
        name: "multilingual-e5-small",
        dimensions: 384,
        total_bytes: e5Bytes,
        downloaded_bytes: isDownloading ? 181 * MB : 181 * MB,
        state: "incomplete",
        in_use: false,
      },
    ],
    remotes: [],
    invalid_profiles: [],
    consent: null,
    consent_revision: 1,
  };
}

export function createMockEmbeddingStatus(scenario: string): EmbeddingStatusView {
  if (scenario === "settings-search-invalid") {
    return {
      state: {
        state: "config_invalid",
        reason: "invalid_toml",
        reason_message: "config.toml 语法无效，请检查配置文件。",
      },
      model: null,
      dimensions: null,
      vectors_stored: 0,
      entities_stored: 0,
      pending_memories: 0,
      pending_events: 0,
      skipped_entities: 0,
      file_bytes: 0,
      query_state: null,
      remote: null,
    };
  }

  if (
    scenario === "settings-search-remote" ||
    scenario === "settings-search-remote-spec-unknown" ||
    scenario === "settings-search-mismatch" ||
    scenario === "settings-search-list-error-with-consent"
  ) {
    return {
      state: { state: "computing" },
      model: "example-embedding-v2",
      dimensions: 1024,
      vectors_stored: 118,
      entities_stored: 54,
      pending_memories: 5,
      pending_events: 0,
      skipped_entities: 1,
      file_bytes: 18 * MB,
      query_state: { state: "ready" },
      remote: {
        spec_id: scenario === "settings-search-remote-spec-unknown" ? null : "spec-online-v1",
        host: "api.example.com",
        consented: true,
        allowed_projects: 2,
        include_events: false,
        withheld_unapproved: 3,
        withheld_secret: 1,
        requests_sent: 14,
        chars_sent: 19_420,
      },
    };
  }

  if (scenario === "settings-search-unmatched-consent") {
    return {
      state: { state: "off" },
      model: null,
      dimensions: null,
      vectors_stored: 0,
      entities_stored: 0,
      pending_memories: 0,
      pending_events: 0,
      skipped_entities: 0,
      file_bytes: 0,
      query_state: null,
      remote: null,
    };
  }

  return {
    state: { state: "idle" },
    model: "qwen3-embedding-0.6b",
    dimensions: 1024,
    vectors_stored: 4820,
    entities_stored: 2140,
    pending_memories: 0,
    pending_events: 0,
    skipped_entities: 0,
    file_bytes: 42 * MB,
    query_state: { state: "ready" },
    remote: null,
  };
}

export function createMockDownloadStatus(scenario: string): ModelDownloadStatusView {
  if (scenario === "settings-search-downloading") {
    return {
      state: "downloading",
      model: "multilingual-e5-small",
      downloaded_bytes: 181 * MB,
      total_bytes: 488 * MB,
    };
  }
  return { state: "idle" };
}

export function createMockEmbeddingProjects(): EmbeddingProjectsView {
  return {
    projects: [
      {
        project_id: "proj-morning-report",
        name: "晨间报表",
        hidden_chars: false,
        merged: [
          {
            project_id: "proj-morning-legacy",
            name: "旧版报表脚本",
            hidden_chars: false,
          },
        ],
        memories: 38,
        events: 1204,
        blocked: null,
      },
      {
        project_id: "proj-mini-site",
        name: "小站",
        hidden_chars: false,
        merged: [],
        memories: 21,
        events: 860,
        blocked: null,
      },
      {
        project_id: "proj-private-notes",
        name: "私人备忘",
        hidden_chars: false,
        merged: [],
        memories: 15,
        events: 210,
        blocked: "no_egress",
      },
      {
        project_id: "proj-unsorted",
        name: "未分类",
        hidden_chars: false,
        merged: [],
        memories: 9,
        events: 144,
        blocked: "unsorted",
      },
    ],
  };
}

export function buildMockConsentPreview(
  remote: RemoteProfileView,
  projects: EmbeddingProjectsView,
  projectIds: readonly string[],
  includeEvents: boolean,
): EmbeddingConsentPreviewView {
  const idSet = new Set(projectIds);
  const resolved: EmbeddingConsentPreviewView["projects"] = [];
  let memories = 0;
  let events = 0;

  for (const proj of projects.projects) {
    if (proj.blocked !== null) continue;
    if (idSet.has(proj.project_id)) {
      resolved.push({
        project_id: proj.project_id,
        name: proj.name,
        hidden_chars: proj.hidden_chars,
      });
      memories += proj.memories;
      events += proj.events;
      for (const m of proj.merged) {
        if (idSet.has(m.project_id)) {
          resolved.push({
            project_id: m.project_id,
            name: m.name,
            hidden_chars: m.hidden_chars,
          });
        }
      }
    }
  }

  return {
    profile: remote.profile,
    spec_id: remote.spec_id,
    base_url: remote.base_url,
    host: remote.host,
    model: remote.model,
    dimensions: remote.dimensions,
    include_events: includeEvents,
    projects: resolved,
    stats: {
      memories,
      memory_chars: memories * 164,
      events: includeEvents ? events : 0,
      event_chars: includeEvents ? events * 380 : 0,
      withheld_unapproved: 2,
      withheld_secret: 1,
    },
  };
}
