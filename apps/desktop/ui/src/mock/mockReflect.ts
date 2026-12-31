import type {
  EmbeddingProjectsView,
  ReflectConsentPreviewView,
  ReflectEnginesView,
  ReflectSourceProviderView,
  ReflectStatusView,
} from "../bindings";

const NOW = Date.now();
const MIN = 60_000;
const HOUR = 60 * MIN;

export function createMockReflectEngines(scenario: string): ReflectEnginesView {
  if (scenario === "reflect-off" || scenario === "reflect-off-old-consent") {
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
    };
  }

  if (scenario === "reflect-error" || scenario === "reflect-local-broken-running") {
    return {
      config: {
        state: "invalid",
        reason: "invalid_reflect_section",
        reason_message: "config.toml 中的 [reflect] 段格式不正确。",
        sources: { claude_code: null, codex: null, antigravity: null },
      },
      agents: [
        { kind: "claude-code", detected: "/opt/homebrew/bin/claude", configured: null },
        { kind: "codex", detected: "/opt/homebrew/bin/codex", configured: null },
      ],
      apis: [],
      invalid_engines: [
        {
          name: "broken-api",
          reason: "insecure_base_url",
          reason_message: "非本机回环地址必须使用 https://。",
        },
      ],
    };
  }

  if (scenario === "reflect-subpage-consent-loopback") {
    return {
      config: {
        state: "enabled",
        reason: null,
        reason_message: null,
        sources: {
          claude_code: "local-ollama",
          codex: null,
          antigravity: null,
        },
      },
      agents: [
        { kind: "claude-code", detected: "/opt/homebrew/bin/claude", configured: null },
        { kind: "codex", detected: null, configured: null },
      ],
      apis: [
        {
          name: "local-ollama",
          base_url: "http://127.0.0.1:11434/v1",
          host: "127.0.0.1",
          loopback: true,
          model: "qwen2.5:14b",
          json_schema: true,
          key: "none",
          engine_id: "eid-local-ollama-1",
        },
      ],
      invalid_engines: [],
    };
  }

  const codexAssigned =
    scenario === "reflect-mismatch" || scenario === "reflect-partial-mismatch" ? "api" : "codex";
  const claudeModel =
    scenario === "reflect-mismatch" || scenario === "reflect-local-ahead" ? "opus" : "sonnet";
  const claudeEngineId =
    scenario === "reflect-mismatch" || scenario === "reflect-local-ahead"
      ? "eid-claude-opus"
      : "eid-claude-sonnet";

  return {
    config: {
      state: "enabled",
      reason: null,
      reason_message: null,
      sources: {
        claude_code: "claude-code",
        codex: codexAssigned,
        antigravity:
          scenario === "reflect-awaiting" || scenario === "reflect-subpage-consent-step2"
            ? "api"
            : null,
      },
    },
    agents: [
      {
        kind: "claude-code",
        detected: "/opt/homebrew/bin/claude",
        configured: {
          name: "claude-code",
          program: "/opt/homebrew/bin/claude",
          model: claudeModel,
          engine_id: claudeEngineId,
          executable: true,
        },
      },
      {
        kind: "codex",
        detected: "/opt/homebrew/bin/codex",
        configured: {
          name: "codex",
          program: "/opt/homebrew/bin/codex",
          model: null,
          engine_id: "eid-codex-default",
          executable: true,
        },
      },
    ],
    apis: [
      {
        name: "api",
        base_url: "https://api.example.com/v1",
        host: "api.example.com",
        loopback: false,
        model: "example-chat-mini",
        json_schema: true,
        key: "ready",
        engine_id: "eid-api-example",
      },
      {
        name: "local-ollama",
        base_url: "http://127.0.0.1:11434/v1",
        host: "127.0.0.1",
        loopback: true,
        model: "qwen2.5:14b",
        json_schema: false,
        key: "none",
        engine_id: "eid-local-ollama-1",
      },
    ],
    invalid_engines: [],
  };
}

export function createMockReflectStatus(scenario: string): ReflectStatusView {
  const baseEmpty: ReflectStatusView = {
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
  };

  if (scenario === "reflect-off") {
    return baseEmpty;
  }

  if (scenario === "reflect-error") {
    return {
      ...baseEmpty,
      state: {
        state: "config_invalid",
        reason: "invalid_reflect_section",
        reason_message: "config.toml 中的 [reflect] 段格式不正确。",
      },
    };
  }

  if (scenario === "reflect-local-broken-running") {
    return {
      ...baseEmpty,
      state: { state: "running" },
      consent_revision: 3,
      consent: {
        revision: 3,
        granted_at: NOW - 18 * HOUR,
        include_backlog: false,
        sources: [
          {
            provider: "claude_code",
            engine_id: "eid-claude-sonnet",
            engine_kind: "claude-code",
            destination: "claude",
            model: "sonnet",
          },
          {
            provider: "codex",
            engine_id: "eid-codex-default",
            engine_kind: "codex",
            destination: "codex",
            model: "default",
          },
        ],
        allowed_project_ids: ["proj-morning-report", "proj-mini-site"],
        allowed_project_count: 2,
      },
      sources: [
        {
          provider: "claude_code",
          engine_name: "claude-code",
          engine_id: "eid-claude-sonnet",
          engine_kind: "claude-code",
          destination: "claude",
          model: "sonnet",
          additional_party: false,
          consented: true,
          consent_mismatch: false,
          pause_reason: null,
          pause_reason_message: null,
          retry_at_ms: null,
        },
        {
          provider: "codex",
          engine_name: "codex",
          engine_id: "eid-codex-default",
          engine_kind: "codex",
          destination: "codex",
          model: "default",
          additional_party: false,
          consented: true,
          consent_mismatch: false,
          pause_reason: null,
          pause_reason_message: null,
          retry_at_ms: null,
        },
      ],
      reflected_today: 5,
      waiting_sessions: 3,
      waiting_new_sessions: 3,
      waiting_backlog_sessions: 0,
      pending_proposals: 4,
      approved_proposals: 12,
      dismissed_proposals: 3,
      total_proposals: 19,
      approval_rate: 12 / 15,
    };
  }

  if (
    scenario === "reflect-awaiting" ||
    scenario === "reflect-subpage-api" ||
    scenario === "reflect-subpage-consent-step1" ||
    scenario === "reflect-subpage-consent-step2" ||
    scenario === "reflect-subpage-consent-loopback"
  ) {
    return {
      ...baseEmpty,
      state: { state: "awaiting_consent" },
      consent_revision: 1,
      sources: [
        {
          provider: "claude_code",
          engine_name: "claude-code",
          engine_id: "eid-claude-sonnet",
          engine_kind: "claude-code",
          destination: "claude",
          model: "sonnet",
          additional_party: false,
          consented: false,
          consent_mismatch: false,
          pause_reason: null,
          pause_reason_message: null,
          retry_at_ms: null,
        },
        {
          provider: "codex",
          engine_name: "codex",
          engine_id: "eid-codex-default",
          engine_kind: "codex",
          destination: "codex",
          model: "default",
          additional_party: false,
          consented: false,
          consent_mismatch: false,
          pause_reason: null,
          pause_reason_message: null,
          retry_at_ms: null,
        },
        {
          provider: "antigravity",
          engine_name: "api",
          engine_id: "eid-api-example",
          engine_kind: "openai-compatible",
          destination: "api.example.com",
          model: "example-chat-mini",
          additional_party: true,
          consented: false,
          consent_mismatch: false,
          pause_reason: null,
          pause_reason_message: null,
          retry_at_ms: null,
        },
      ],
    };
  }

  if (scenario === "reflect-mismatch") {
    return {
      ...baseEmpty,
      state: { state: "consent_mismatch" },
      consent_revision: 4,
      consent: {
        revision: 4,
        granted_at: NOW - 24 * HOUR,
        include_backlog: false,
        sources: [
          {
            provider: "claude_code",
            engine_id: "eid-claude-sonnet",
            engine_kind: "claude-code",
            destination: "claude",
            model: "sonnet",
          },
          {
            provider: "codex",
            engine_id: "eid-codex-default",
            engine_kind: "codex",
            destination: "codex",
            model: "default",
          },
        ],
        allowed_project_ids: ["proj-morning-report", "proj-mini-site"],
        allowed_project_count: 2,
      },
      sources: [
        {
          provider: "claude_code",
          engine_name: "claude-code",
          engine_id: "eid-claude-opus",
          engine_kind: "claude-code",
          destination: "claude",
          model: "opus",
          additional_party: false,
          consented: false,
          consent_mismatch: true,
          pause_reason: null,
          pause_reason_message: null,
          retry_at_ms: null,
        },
        {
          provider: "codex",
          engine_name: "api",
          engine_id: "eid-api-example",
          engine_kind: "openai-compatible",
          destination: "api.example.com",
          model: "example-chat-mini",
          additional_party: true,
          consented: false,
          consent_mismatch: true,
          pause_reason: null,
          pause_reason_message: null,
          retry_at_ms: null,
        },
      ],
      reflected_today: 3,
      waiting_sessions: 5,
      waiting_new_sessions: 5,
      pending_proposals: 4,
      approved_proposals: 11,
      dismissed_proposals: 3,
      total_proposals: 18,
      approval_rate: 11 / 14,
    };
  }

  if (scenario === "reflect-partial-mismatch") {
    return {
      ...baseEmpty,
      state: { state: "running" },
      consent_revision: 4,
      consent: {
        revision: 4,
        granted_at: NOW - 24 * HOUR,
        include_backlog: false,
        sources: [
          {
            provider: "claude_code",
            engine_id: "eid-claude-sonnet",
            engine_kind: "claude-code",
            destination: "claude",
            model: "sonnet",
          },
          {
            provider: "codex",
            engine_id: "eid-codex-default",
            engine_kind: "codex",
            destination: "codex",
            model: "default",
          },
        ],
        allowed_project_ids: ["proj-morning-report", "proj-mini-site"],
        allowed_project_count: 2,
      },
      sources: [
        {
          provider: "claude_code",
          engine_name: "claude-code",
          engine_id: "eid-claude-sonnet",
          engine_kind: "claude-code",
          destination: "claude",
          model: "sonnet",
          additional_party: false,
          consented: true,
          consent_mismatch: false,
          pause_reason: null,
          pause_reason_message: null,
          retry_at_ms: null,
        },
        {
          provider: "codex",
          engine_name: "api",
          engine_id: "eid-api-example",
          engine_kind: "openai-compatible",
          destination: "api.example.com",
          model: "example-chat-mini",
          additional_party: true,
          consented: false,
          consent_mismatch: true,
          pause_reason: null,
          pause_reason_message: null,
          retry_at_ms: null,
        },
      ],
      reflected_today: 4,
      waiting_sessions: 3,
      waiting_new_sessions: 3,
      pending_proposals: 4,
      approved_proposals: 11,
      dismissed_proposals: 3,
      total_proposals: 18,
      approval_rate: 11 / 14,
    };
  }

  if (scenario === "reflect-off-old-consent") {
    return {
      ...baseEmpty,
      state: { state: "off" },
      consent_revision: 4,
      consent: {
        revision: 4,
        granted_at: NOW - 72 * HOUR,
        include_backlog: false,
        sources: [
          {
            provider: "claude_code",
            engine_id: "eid-claude-sonnet",
            engine_kind: "claude-code",
            destination: "claude",
            model: "sonnet",
          },
        ],
        allowed_project_ids: ["proj-morning-report", "proj-mini-site"],
        allowed_project_count: 2,
      },
      sources: [],
    };
  }

  if (scenario === "reflect-human-only") {
    return {
      ...baseEmpty,
      state: { state: "human_only" },
      consent_revision: 5,
      consent: {
        revision: 5,
        granted_at: NOW - 36 * HOUR,
        include_backlog: false,
        sources: [
          {
            provider: "claude_code",
            engine_id: "eid-claude-sonnet",
            engine_kind: "claude-code",
            destination: "claude",
            model: "sonnet",
          },
          {
            provider: "codex",
            engine_id: "eid-codex-default",
            engine_kind: "codex",
            destination: "codex",
            model: "default",
          },
        ],
        allowed_project_ids: ["proj-morning-report", "proj-mini-site"],
        allowed_project_count: 2,
      },
      sources: [
        {
          provider: "claude_code",
          engine_name: "claude-code",
          engine_id: "eid-claude-sonnet",
          engine_kind: "claude-code",
          destination: "claude",
          model: "sonnet",
          additional_party: false,
          consented: true,
          consent_mismatch: false,
          pause_reason: null,
          pause_reason_message: null,
          retry_at_ms: null,
        },
        {
          provider: "codex",
          engine_name: "codex",
          engine_id: "eid-codex-default",
          engine_kind: "codex",
          destination: "codex",
          model: "default",
          additional_party: false,
          consented: true,
          consent_mismatch: false,
          pause_reason: null,
          pause_reason_message: null,
          retry_at_ms: null,
        },
      ],
      reflected_today: 2,
      waiting_sessions: 3,
      waiting_new_sessions: 3,
      pending_proposals: 5,
      approved_proposals: 14,
      dismissed_proposals: 4,
      total_proposals: 23,
      approval_rate: 14 / 18,
    };
  }

  if (scenario === "reflect-paused") {
    return {
      ...baseEmpty,
      state: { state: "paused_pending_limit" },
      consent_revision: 5,
      consent: {
        revision: 5,
        granted_at: NOW - 48 * HOUR,
        include_backlog: true,
        sources: [
          {
            provider: "claude_code",
            engine_id: "eid-claude-sonnet",
            engine_kind: "claude-code",
            destination: "claude",
            model: "sonnet",
          },
          {
            provider: "codex",
            engine_id: "eid-codex-default",
            engine_kind: "codex",
            destination: "codex",
            model: "default",
          },
        ],
        allowed_project_ids: ["proj-morning-report", "proj-mini-site"],
        allowed_project_count: 2,
      },
      sources: [
        {
          provider: "claude_code",
          engine_name: "claude-code",
          engine_id: "eid-claude-sonnet",
          engine_kind: "claude-code",
          destination: "claude",
          model: "sonnet",
          additional_party: false,
          consented: true,
          consent_mismatch: false,
          pause_reason: "not_logged_in",
          pause_reason_message: "本机 Agent 尚未登录，请先在终端完成登录。",
          retry_at_ms: NOW + 25 * MIN,
        },
        {
          provider: "codex",
          engine_name: "codex",
          engine_id: "eid-codex-default",
          engine_kind: "codex",
          destination: "codex",
          model: "default",
          additional_party: false,
          consented: true,
          consent_mismatch: false,
          pause_reason: "rate_limited",
          pause_reason_message: "触发了本机 Agent 的速率或额度限制，稍后会自动重试。",
          retry_at_ms: NOW + 40 * MIN,
        },
      ],
      reflected_today: 8,
      waiting_sessions: 12,
      waiting_new_sessions: 4,
      waiting_backlog_sessions: 8,
      pending_proposals: 20,
      approved_proposals: 19,
      dismissed_proposals: 6,
      total_proposals: 45,
      approval_rate: 19 / 25,
    };
  }

  // Default / reflect-enabled / reflect-local-ahead (status still reports sonnet while local engines switched to opus)
  return {
    ...baseEmpty,
    state: { state: "idle" },
    consent_revision: 3,
    consent: {
      revision: 3,
      granted_at: NOW - 18 * HOUR,
      include_backlog: false,
      sources: [
        {
          provider: "claude_code",
          engine_id: "eid-claude-sonnet",
          engine_kind: "claude-code",
          destination: "claude",
          model: "sonnet",
        },
        {
          provider: "codex",
          engine_id: "eid-codex-default",
          engine_kind: "codex",
          destination: "codex",
          model: "default",
        },
      ],
      allowed_project_ids: ["proj-morning-report", "proj-mini-site"],
      allowed_project_count: 2,
    },
    sources: [
      {
        provider: "claude_code",
        engine_name: "claude-code",
        engine_id: "eid-claude-sonnet",
        engine_kind: "claude-code",
        destination: "claude",
        model: "sonnet",
        additional_party: false,
        consented: true,
        consent_mismatch: false,
        pause_reason: null,
        pause_reason_message: null,
        retry_at_ms: null,
      },
      {
        provider: "codex",
        engine_name: "codex",
        engine_id: "eid-codex-default",
        engine_kind: "codex",
        destination: "codex",
        model: "default",
        additional_party: false,
        consented: true,
        consent_mismatch: false,
        pause_reason: null,
        pause_reason_message: null,
        retry_at_ms: null,
      },
    ],
    reflected_today: 6,
    waiting_sessions: 4,
    waiting_new_sessions: 4,
    waiting_backlog_sessions: 0,
    pending_proposals: 5,
    approved_proposals: 14,
    dismissed_proposals: 4,
    total_proposals: 23,
    approval_rate: 14 / 18,
  };
}

export function buildMockReflectConsentPreview(
  engines: ReflectEnginesView,
  projects: EmbeddingProjectsView,
  projectIds: readonly string[],
  includeBacklog: boolean,
  consentRevision: number,
  requestedSources?: readonly ReflectSourceProviderView[] | null,
): ReflectConsentPreviewView {
  const providers: ReflectSourceProviderView[] = requestedSources
    ? [...requestedSources]
    : (["claude_code", "codex", "antigravity"] as const).filter(
        (p) => engines.config.sources[p] !== null,
      );

  const sources: ReflectConsentPreviewView["sources"] = [];
  const additionalPartySources: ReflectSourceProviderView[] = [];
  let allLoopback = providers.length > 0;

  for (const provider of providers) {
    const engineName = engines.config.sources[provider];
    if (!engineName) continue;
    const agent = engines.agents.find((a) => a.configured?.name === engineName);
    if (agent?.configured) {
      allLoopback = false;
      sources.push({
        provider,
        engine_id: agent.configured.engine_id,
        engine_kind: agent.kind,
        destination: agent.kind === "claude-code" ? "claude" : "codex",
        model: agent.configured.model ?? "default",
      });
      if (
        !(provider === "claude_code" && agent.kind === "claude-code") &&
        !(provider === "codex" && agent.kind === "codex")
      ) {
        additionalPartySources.push(provider);
      }
      continue;
    }
    const api = engines.apis.find((a) => a.name === engineName);
    if (api) {
      if (!api.loopback) {
        allLoopback = false;
        additionalPartySources.push(provider);
      }
      sources.push({
        provider,
        engine_id: api.engine_id,
        engine_kind: "openai-compatible",
        destination: api.host,
        model: api.model,
      });
    }
  }

  const idSet = new Set(projectIds);
  const resolvedProjects: ReflectConsentPreviewView["projects"] = [];
  const additionalPartyProjects: ReflectConsentPreviewView["additional_party_projects"] = [];
  let sessions = 0;

  for (const proj of projects.projects) {
    if (proj.blocked !== null) continue;
    if (idSet.has(proj.project_id)) {
      resolvedProjects.push({
        project_id: proj.project_id,
        name: proj.name,
        hidden_chars: proj.hidden_chars,
      });
      const projSessions = includeBacklog ? 14 : 3;
      sessions += projSessions;
      if (additionalPartySources.length > 0) {
        additionalPartyProjects.push({
          project_id: proj.project_id,
          name: proj.name,
          hidden_chars: proj.hidden_chars,
          sources: [...additionalPartySources],
          sessions: Math.max(1, Math.floor(projSessions / 2)),
        });
      }
      for (const m of proj.merged) {
        if (idSet.has(m.project_id)) {
          resolvedProjects.push({
            project_id: m.project_id,
            name: m.name,
            hidden_chars: m.hidden_chars,
          });
        }
      }
    }
  }

  return {
    sources,
    additional_party_sources: additionalPartySources,
    projects: resolvedProjects,
    include_backlog: includeBacklog,
    sessions,
    chars: sessions * 2480,
    additional_party_projects: additionalPartyProjects,
    consent_revision: consentRevision,
    all_loopback: sources.length > 0 && allLoopback,
  };
}
