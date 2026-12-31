import type {
  AppError,
  ConfiguredReflectAgentView,
  DaemonReloadStateView,
  ReflectApiEngineView,
  ReflectEnginesView,
  ReflectLocalAgentKindView,
  ReflectSourceProviderView,
  ReflectStatusView,
  ReflectWorkerStateView,
} from "../bindings";
import { formatLocalDateTime } from "./format";
import type { ReflectApiFormDraft } from "./settingsDraft";
import { isOriginChanged, type FormattedNotice } from "./settingsFormat";

export const REFLECT_SOURCE_ORDER: readonly ReflectSourceProviderView[] = [
  "claude_code",
  "codex",
  "antigravity",
];

export const REFLECT_DEFAULT_MODEL = "default";

export function reflectSourceLabel(provider: ReflectSourceProviderView): string {
  switch (provider) {
    case "claude_code":
      return "Claude Code";
    case "codex":
      return "Codex";
    case "antigravity":
      return "Antigravity";
  }
}

export function reflectLocalAgentLabel(kind: ReflectLocalAgentKindView): string {
  switch (kind) {
    case "claude-code":
      return "本机 Claude Code";
    case "codex":
      return "本机 Codex";
  }
}

export function formatReflectModelName(model: string | null | undefined): string {
  if (!model || model.trim().length === 0 || model === REFLECT_DEFAULT_MODEL) {
    return "默认模型";
  }
  return model;
}

const REFLECT_ERROR_MESSAGES: Readonly<Record<string, string>> = {
  program_missing: "找不到指定的本机程序，或文件无法执行。",
  program_unsupported: "这个版本的本机程序不支持安全参数，请先更新后再试。",
  not_logged_in: "本机程序尚未登录，请先在终端完成登录。",
  rate_limited: "触发了本机程序的额度或频率限制，稍后会自动再试。",
  timeout: "模型调用超时。",
  exit_failed: "本机程序异常退出。",
  bad_output: "模型返回的内容不符合格式要求。",
  session_left_behind: "整理过程留下了会话文件，已暂停以免循环采集。",
  session_check_incomplete: "没能确认有没有留下会话记录，先暂停。",
  http_unauthorized: "接口密钥验证未通过，请检查密钥。",
  http_rate_limited: "接口触发频率限制，稍后会自动再试。",
  http_rejected: "接口拒绝了这次请求，请检查模型或参数设置。",
  http_server_error: "接口服务暂时出错，稍后会自动再试。",
  http_redirect: "接口发生了重定向，出于安全限制已拒绝。",
  connection_failed: "连不上接口地址，请检查网络或地址。",
  tls_error: "安全证书校验未通过。",
  bad_response: "接口返回内容无效或过大。",
  api_key_missing: "找不到或读不到密钥文件。",
  reflect_engine_mismatch: "后台整理配置刚才变了，请刷新后再确认同意。",
  reflect_test_busy: "已有另一项测试正在进行，请稍候或先取消。",
  reflect_test_cancelled: "测试已取消。",
  invalid_toml: "配置文件格式有误，请检查 config.toml。",
  invalid_reflect_section: "配置文件里的后台整理设置格式有误。",
  invalid_reflect_engines_section: "配置文件里的后台整理引擎列表格式有误。",
  unknown_reflect_key: "配置文件里的后台整理设置包含无法识别的项。",
  invalid_engine_name: "引擎名称不符合要求。",
  missing_reflect_engine: "找不到对应的后台整理引擎。",
  invalid_reflect_engine: "后台整理引擎配置有误。",
  missing_program: "本机程序配置缺少程序路径。",
  invalid_program: "本机程序路径必须是有效的绝对路径。",
  invalid_json_schema: "限定格式选项的值无效。",
  unknown_engine_key: "后台整理引擎配置包含无法识别的字段。",
  engine_exists: "已存在同名的后台整理引擎。",
  engine_not_api: "同名配置不是自定义接口，无法覆盖。",
  no_available_engine_name: "没有可用的自定义接口名称。",
  missing_base_url: "请填写接口地址。",
  invalid_base_url: "接口地址格式无效（不能包含账号密码、查询参数或片段）。",
  insecure_base_url: "非本机地址必须使用 https。",
  missing_model: "请填写模型名称。",
  invalid_model: "模型名称无效，不能包含空白、控制字符或以短横线开头。",
  key_empty: "密钥不能为空。",
  key_in_use: "这个密钥文件正被其他配置使用，不能覆盖。",
  key_required: "换了主机，请重新输入密钥。",
  key_read_failed: "读取密钥失败。",
  invalid_api_key: "密钥配置方式无效。",
  secret_missing: "找不到密钥文件，请重新保存密钥。",
  secret_symlink: "密钥文件不能是符号链接。",
  secret_unsafe_permissions: "密钥文件权限不安全，请检查权限或重新保存。",
  secret_invalid_content: "密钥内容无效。",
  secret_too_large: "密钥文件过大。",
  secret_io_error: "读写密钥文件失败。",
  config_unreadable: "无法读取配置文件，请检查文件权限。",
  config_busy: "另一条命令正在修改配置或密钥，请稍后再试。",
  unsafe_config_path: "配置文件路径不安全（拒绝符号链接）。",
  config_too_large: "配置文件超过大小上限。",
  invalid_utf8: "配置文件不是有效的 UTF-8 文本。",
  settings_changed: "设置在别处变了，请刷新后再操作。",
  config_changed: "配置刚才变了，请刷新后再试。",
  purge_in_progress: "正在执行永久删除，请等删除完成后再操作。",
  silt_outdated: "当前安装的 silt 版本较旧，请先在终端运行 silt setup 更新。",
  daemon_outdated: "当前后台服务版本较旧，请先在终端运行 silt setup 更新。",
};

const SHORT_PAUSE_LABELS: Readonly<Record<string, string>> = {
  program_missing: "找不到程序",
  program_unsupported: "版本不兼容",
  not_logged_in: "尚未登录",
  rate_limited: "额度受限",
  timeout: "调用超时",
  exit_failed: "程序出错",
  bad_output: "返回异常",
  session_left_behind: "有会话残留",
  session_check_incomplete: "残留未查完",
  http_unauthorized: "密钥有误",
  http_rate_limited: "接口限流",
  http_rejected: "请求被拒",
  http_server_error: "接口出错",
  http_redirect: "地址重定向",
  connection_failed: "连接失败",
  tls_error: "证书有误",
  bad_response: "返回异常",
  api_key_missing: "缺少密钥",
};

/**
 * Translate any background reflection error or pause code into plain Chinese (§11.5).
 * Unknown codes always include a generic Chinese explanation plus the raw code verbatim.
 */
export function translateReflectErrorCode(
  code: string | null | undefined,
  fallbackMessage?: string | null,
): string {
  if (!code || code.trim().length === 0) {
    return fallbackMessage && fallbackMessage.trim().length > 0
      ? fallbackMessage
      : "暂时无法完成操作。";
  }
  const known = REFLECT_ERROR_MESSAGES[code];
  if (known) {
    return known;
  }
  return `未能完成整理或请求（错误码：${code}）。`;
}

export function shortReflectPauseReason(code: string | null | undefined): string {
  if (!code || code.trim().length === 0) {
    return "出错";
  }
  return SHORT_PAUSE_LABELS[code] ?? `错误码：${code}`;
}

export function formatRetryTime(retryAtMs: number | null, nowMs?: number): string {
  if (retryAtMs === null) {
    return "稍后可点「现在整理一轮」重试";
  }
  return `下次重试：${formatLocalDateTime(retryAtMs, nowMs)}`;
}

export function formatTestDuration(elapsedMs: number): string {
  if (!Number.isFinite(elapsedMs) || elapsedMs < 0) {
    return "0 毫秒";
  }
  if (elapsedMs < 1000) {
    return `${Math.round(elapsedMs)} 毫秒`;
  }
  return `${(Math.round(elapsedMs / 100) / 10).toFixed(1)} 秒`;
}

export type ResolvedReflectEngine =
  | {
      kind: "local_agent";
      agentKind: ReflectLocalAgentKindView;
      name: string;
      engineId: string;
      program: string;
      model: string | null;
      executable: boolean;
      loopback: false;
    }
  | {
      kind: "api";
      name: string;
      engineId: string;
      baseUrl: string;
      host: string;
      loopback: boolean;
      model: string;
      jsonSchema: boolean;
      key: ReflectApiEngineView["key"];
    };

export function getConfiguredSourceEngineName(
  engines: ReflectEnginesView,
  provider: ReflectSourceProviderView,
): string | null {
  switch (provider) {
    case "claude_code":
      return engines.config.sources.claude_code;
    case "codex":
      return engines.config.sources.codex;
    case "antigravity":
      return engines.config.sources.antigravity;
  }
}

export function resolveReflectEngineByName(
  engines: ReflectEnginesView,
  name: string | null,
): ResolvedReflectEngine | null {
  if (!name) return null;
  for (const agent of engines.agents) {
    if (agent.configured && agent.configured.name === name) {
      return {
        kind: "local_agent",
        agentKind: agent.kind,
        name: agent.configured.name,
        engineId: agent.configured.engine_id,
        program: agent.configured.program,
        model: agent.configured.model,
        executable: agent.configured.executable,
        loopback: false,
      };
    }
  }
  for (const api of engines.apis) {
    if (api.name === name) {
      return {
        kind: "api",
        name: api.name,
        engineId: api.engine_id,
        baseUrl: api.base_url,
        host: api.host,
        loopback: api.loopback,
        model: api.model,
        jsonSchema: api.json_schema,
        key: api.key,
      };
    }
  }
  return null;
}

export interface ReflectEngineTestSnapshot {
  kind: "local_agent" | "api";
  name: string;
  engineId: string;
  /** `baseUrl` for API engines; `program` for local agents. */
  endpoint: string;
  /** Normalized model string (`null` for local agent default model). */
  model: string | null;
  /** `json_schema` for API engines; `null` for local agents. */
  jsonSchema: boolean | null;
}

export function snapshotReflectEngine(engine: ResolvedReflectEngine): ReflectEngineTestSnapshot {
  if (engine.kind === "local_agent") {
    return {
      kind: "local_agent",
      name: engine.name,
      engineId: engine.engineId,
      endpoint: engine.program,
      model: engine.model ?? null,
      jsonSchema: null,
    };
  }
  return {
    kind: "api",
    name: engine.name,
    engineId: engine.engineId,
    endpoint: engine.baseUrl,
    model: engine.model,
    jsonSchema: engine.jsonSchema,
  };
}

export function isReflectEngineSnapshotEqual(
  a: ReflectEngineTestSnapshot,
  b: ReflectEngineTestSnapshot,
): boolean {
  return (
    a.kind === b.kind &&
    a.name === b.name &&
    a.engineId === b.engineId &&
    a.endpoint === b.endpoint &&
    a.model === b.model &&
    a.jsonSchema === b.jsonSchema
  );
}

/**
 * Determine whether a settling `cancelReflectTest()` response still targets the currently active
 * test invocation. A late cancel response for an older test MUST NOT clear a newer test (§11.3).
 */
export function shouldApplyReflectTestCancel(params: {
  targetSeq: number | null;
  currentSeq: number | null;
  targetEngineName: string | null;
  currentEngineName: string | null;
}): boolean {
  const { targetSeq, currentSeq, targetEngineName, currentEngineName } = params;
  if (targetSeq !== null) {
    return currentSeq === targetSeq;
  }
  // Cancelling a test recovered via `reflectTestStatus()` (not started by this hook instance):
  // if a new local test has since started (`currentSeq !== null`), never touch it.
  if (currentSeq !== null) {
    return false;
  }
  if (targetEngineName === null || currentEngineName === null) {
    return currentEngineName !== null;
  }
  return currentEngineName === targetEngineName;
}

/**
 * Collect all unique valid engines currently assigned to at least one source, in deterministic
 * source order (§11.3: "每个用到的引擎有「测试」").
 */
export function collectUsedReflectEngines(
  engines: ReflectEnginesView,
): ResolvedReflectEngine[] {
  const seen = new Set<string>();
  const out: ResolvedReflectEngine[] = [];
  for (const provider of REFLECT_SOURCE_ORDER) {
    const name = getConfiguredSourceEngineName(engines, provider);
    if (!name || seen.has(name)) continue;
    const resolved = resolveReflectEngineByName(engines, name);
    if (resolved) {
      seen.add(name);
      out.push(resolved);
    }
  }
  return out;
}

/**
 * Mirrors `siltbed-app::reflect::ValidEngineInfo::is_additional_party_for`:
 * - Claude Code -> local claude-code: same party
 * - Codex -> local codex: same party
 * - Any -> loopback API: stays on this Mac (not additional party)
 * - Everything else (cross-vendor local agent or remote online API): additional party.
 */
export function isAdditionalPartyAssignment(
  source: ReflectSourceProviderView,
  engine: ResolvedReflectEngine,
): boolean {
  if (engine.kind === "api") {
    return !engine.loopback;
  }
  if (source === "claude_code" && engine.agentKind === "claude-code") {
    return false;
  }
  if (source === "codex" && engine.agentKind === "codex") {
    return false;
  }
  return true;
}

export function isLocalAgentAvailable(
  agent: { detected: string | null; configured: ConfiguredReflectAgentView | null },
): boolean {
  if (agent.configured) {
    return agent.configured.executable || agent.detected !== null;
  }
  return agent.detected !== null;
}

export type ReflectConsentMismatchKind = "none" | "partial" | "all";

export interface ReflectConsentMismatchInfo {
  /** True when ALL daemon sources mismatch consent (or daemon reports `consent_mismatch`). */
  isMismatch: boolean;
  /** Daemon-authoritative mismatch scope: none | partial | all. */
  kind: ReflectConsentMismatchKind;
  /** Daemon sources currently consented & matching. */
  activeProviders: ReflectSourceProviderView[];
  /** Daemon sources stopped because their config does not match current consent. */
  changedProviders: ReflectSourceProviderView[];
  /** True when local `engines` (`config.toml`) disagrees with live daemon `status.sources`. */
  localConfigAhead: boolean;
  /** Providers whose local `engines` config differs from live daemon `status.sources`. */
  aheadProviders: ReflectSourceProviderView[];
  /** True when daemon reports `off` while an older consent row is still stored. */
  offWithOldConsent: boolean;
  hasAnyAssignedSource: boolean;
}

/**
 * Analyzes daemon-authoritative reflection state vs local `config.toml` (`engines`) (§11.3):
 * - Separates all-mismatch, partial-mismatch, off-with-old-consent, and local-config-ahead.
 * - Never extrapolates local config changes as daemon-stopped; reports `localConfigAhead` instead.
 */
export function analyzeReflectConsentMismatch(
  status: ReflectStatusView | null,
  engines: ReflectEnginesView | null,
): ReflectConsentMismatchInfo {
  const assignedInEngines = engines
    ? REFLECT_SOURCE_ORDER.filter((p) => getConfiguredSourceEngineName(engines, p) !== null)
    : [];
  const assignedInStatus = status ? status.sources.map((s) => s.provider) : [];
  const hasAnyAssignedSource =
    engines !== null ? assignedInEngines.length > 0 : assignedInStatus.length > 0;

  if (!status) {
    return {
      isMismatch: false,
      kind: "none",
      activeProviders: [],
      changedProviders: [],
      localConfigAhead: false,
      aheadProviders: [],
      offWithOldConsent: false,
      hasAnyAssignedSource,
    };
  }

  // 1. Compare local `config.toml` (`engines`) against live daemon `status.sources`.
  // Only treat local-ahead as "background may still be running old config" when consent exists
  // or the daemon currently reports an active/running/paused worker state.
  const aheadSet = new Set<ReflectSourceProviderView>();
  const configBroken =
    status.state.state === "config_invalid" ||
    engines?.config.state === "invalid" ||
    engines?.config.state === "unreadable";
  const daemonHasPriorConfig =
    status.consent !== null ||
    status.state.state === "running" ||
    status.state.state === "idle" ||
    status.state.state === "paused" ||
    status.state.state === "paused_pending_limit" ||
    status.state.state === "paused_daily_limit" ||
    status.state.state === "human_only";

  if (engines !== null && !configBroken && daemonHasPriorConfig) {
    const liveByProvider = new Map(status.sources.map((s) => [s.provider, s]));
    for (const provider of REFLECT_SOURCE_ORDER) {
      const cfgName = getConfiguredSourceEngineName(engines, provider);
      const cfgResolved = resolveReflectEngineByName(engines, cfgName);
      const liveSrc = liveByProvider.get(provider) ?? null;

      if (cfgResolved === null && liveSrc === null) {
        continue;
      }
      if (
        cfgResolved !== null &&
        liveSrc !== null &&
        cfgResolved.engineId === liveSrc.engine_id &&
        cfgResolved.name === liveSrc.engine_name
      ) {
        continue;
      }
      aheadSet.add(provider);
    }
  }

  const aheadProviders = REFLECT_SOURCE_ORDER.filter((p) => aheadSet.has(p));
  const localConfigAhead = aheadProviders.length > 0;

  // 2. Partition live daemon sources strictly by daemon-reported consent match.
  const activeSet = new Set<ReflectSourceProviderView>();
  const changedSet = new Set<ReflectSourceProviderView>();

  if (status.consent !== null) {
    for (const src of status.sources) {
      if (src.consent_mismatch || !src.consented) {
        changedSet.add(src.provider);
      } else {
        activeSet.add(src.provider);
      }
    }
  } else {
    for (const src of status.sources) {
      if (src.consent_mismatch) {
        changedSet.add(src.provider);
      }
    }
  }

  let kind: ReflectConsentMismatchKind = "none";
  if (
    status.state.state === "consent_mismatch" ||
    (changedSet.size > 0 && activeSet.size === 0)
  ) {
    kind = "all";
    if (changedSet.size === 0 && status.consent) {
      for (const cs of status.consent.sources) {
        changedSet.add(cs.provider);
      }
    }
  } else if (changedSet.size > 0 && activeSet.size > 0) {
    kind = "partial";
  }

  const offWithOldConsent =
    status.state.state === "off" && status.consent !== null && !localConfigAhead;

  return {
    isMismatch: kind === "all",
    kind,
    activeProviders: REFLECT_SOURCE_ORDER.filter((p) => activeSet.has(p)),
    changedProviders: REFLECT_SOURCE_ORDER.filter((p) => changedSet.has(p)),
    localConfigAhead,
    aheadProviders,
    offWithOldConsent,
    hasAnyAssignedSource,
  };
}

export function describeWorkerPause(
  state: ReflectWorkerStateView,
  nowMs?: number,
): { title: string; detail: string } | null {
  switch (state.state) {
    case "human_only":
      return {
        title: "已暂停：当前处于「仅人类可见」",
        detail: "Agent 访问档位为「仅人类可见」时会自动停止后台整理。",
      };
    case "paused_pending_limit":
      return {
        title: "已暂停：待审提议已满",
        detail: "未处理的后台整理提议达到上限，看过一些后会自动继续。",
      };
    case "paused_daily_limit":
      return {
        title: "已暂停：今天已达到整理上限",
        detail: state.retry_at_ms
          ? `每天最多整理设定数量的会话，${formatRetryTime(state.retry_at_ms, nowMs)}。`
          : "今天已达到每日上限，明天会自动继续。",
      };
    case "paused": {
      const reason = translateReflectErrorCode(state.reason, state.reason_message);
      const retry = formatRetryTime(state.retry_at_ms, nowMs);
      return {
        title: `已暂停：${shortReflectPauseReason(state.reason)}`,
        detail: `${reason} ${retry}`,
      };
    }
    default:
      return null;
  }
}

/**
 * Body text for a partial consent mismatch: sources still running, sources paused, and sources
 * waiting for renewed consent are listed separately so a paused source is never "在整理" (§11.3).
 */
export function describePartialReflectConsent(
  status: ReflectStatusView | null,
  mismatch: ReflectConsentMismatchInfo,
  allPaused: boolean,
): string {
  const paused = new Set(
    (status?.sources ?? []).filter((s) => s.pause_reason !== null).map((s) => s.provider),
  );
  const names = (providers: ReflectSourceProviderView[]) =>
    providers.map(reflectSourceLabel).join("、");
  const running = allPaused ? [] : mismatch.activeProviders.filter((p) => !paused.has(p));
  const halted = mismatch.activeProviders.filter((p) => !running.includes(p));
  const parts: string[] = [];
  if (running.length > 0) parts.push(`还在整理：${names(running)}。`);
  if (halted.length > 0) parts.push(`已同意但暂停中：${names(halted)}。`);
  parts.push(`已停下，要重新同意：${names(mismatch.changedProviders)}。`);
  return parts.join("");
}

/**
 * Left-nav 1-line summary strictly following `docs/REFLECT_PLAN.md` §11.3 priority order:
 * 1. 没有读到
 * 2. 配置有问题
 * 3. 已暂停（原因）
 * 4. 等待同意
 * 5. 整理中
 * 6. 已开启 · 今天 N 个
 * 7. 未开启
 */
export function summarizeReflectSection(params: {
  status: ReflectStatusView | null;
  statusLoading: boolean;
  statusError: AppError | null;
  engines: ReflectEnginesView | null;
  enginesError: AppError | null;
}): string {
  const { status, statusLoading, statusError, engines, enginesError } = params;

  if (statusError !== null || enginesError !== null) {
    return "没有读到";
  }
  if (status === null) {
    return statusLoading ? "正在读取…" : "没有读到";
  }

  if (
    status.state.state === "config_invalid" ||
    engines?.config.state === "invalid" ||
    engines?.config.state === "unreadable"
  ) {
    return "配置有问题";
  }

  const mismatch = analyzeReflectConsentMismatch(status, engines);

  // Worker-level pauses take precedence over awaiting consent / running / idle per §11.3.
  switch (status.state.state) {
    case "human_only":
      return "已暂停（仅人类可见）";
    case "paused_pending_limit":
      return "已暂停（待审已满）";
    case "paused_daily_limit":
      return "已暂停（今日已满）";
    case "paused":
      return `已暂停（${shortReflectPauseReason(status.state.reason)}）`;
    default:
      break;
  }

  // Local config just changed and daemon status has not caught up yet: do not claim enabled or off.
  if (mismatch.localConfigAhead) {
    return "配置刚改过";
  }

  // Overall status strictly follows daemon's reported worker state (§11.3):
  if (
    status.state.state === "awaiting_consent" ||
    status.state.state === "consent_mismatch" ||
    mismatch.kind === "all"
  ) {
    return "等待同意";
  }

  if (status.state.state === "off") {
    return "未开启";
  }

  if (status.state.state === "running") {
    return "整理中";
  }

  // If idle with active consent, check whether every active source is paused.
  const activeConsentedSources = status.sources.filter(
    (s) => s.consented && !s.consent_mismatch,
  );
  const pausedActiveSource = activeConsentedSources.find((s) => s.pause_reason !== null);
  if (pausedActiveSource && activeConsentedSources.every((s) => s.pause_reason !== null)) {
    return `已暂停（${shortReflectPauseReason(pausedActiveSource.pause_reason)}）`;
  }

  if (status.state.state === "idle" && status.consent !== null) {
    return `已开启 · 今天 ${status.reflected_today} 个`;
  }

  return "未开启";
}

export type ReflectApiFormField = "base_url" | "model" | "api_key" | "form";
export type ReflectApiFormErrors = Partial<Record<ReflectApiFormField, string>>;

export function validateReflectApiFormLocal(
  draft: ReflectApiFormDraft,
  opts: {
    existingApi: ReflectApiEngineView | null;
    hasKeyInput: boolean;
  },
): ReflectApiFormErrors {
  const errors: ReflectApiFormErrors = {};
  const baseUrl = draft.baseUrl.trim();
  const model = draft.model.trim();

  if (baseUrl.length === 0) {
    errors.base_url = "请填写接口地址。";
  }
  if (model.length === 0) {
    errors.model = "请填写模型名称。";
  }
  if (
    opts.existingApi &&
    opts.existingApi.key !== "none" &&
    isOriginChanged(opts.existingApi.base_url, baseUrl) &&
    !opts.hasKeyInput
  ) {
    errors.api_key = "换了主机，请重新输入密钥。";
  }
  return errors;
}

export function mapReflectApiErrorToField(code: string | null | undefined): ReflectApiFormField {
  switch (code) {
    case "missing_base_url":
    case "invalid_base_url":
    case "insecure_base_url":
      return "base_url";
    case "missing_model":
    case "invalid_model":
      return "model";
    case "key_empty":
    case "key_in_use":
    case "key_required":
    case "key_read_failed":
    case "invalid_api_key":
    case "invalid_secret_name":
    case "secret_invalid_content":
    case "secret_too_large":
    case "secret_missing":
    case "secret_symlink":
    case "secret_unsafe_permissions":
    case "secret_io_error":
      return "api_key";
    default:
      return "form";
  }
}

export function formatReflectDaemonReloadNotice(
  actionSummary: string,
  daemon: DaemonReloadStateView,
): FormattedNotice {
  switch (daemon) {
    case "reloaded":
      return { message: `${actionSummary}。`, severity: "success" };
    case "unchanged":
      return { message: `${actionSummary}（配置未变化）。`, severity: "success" };
    case "not_running":
      return {
        message: `${actionSummary}，但后台服务未运行，下次启动后生效。`,
        severity: "warning",
      };
    case "outdated":
      return {
        message: `${actionSummary}，但后台服务版本较旧，暂未确认新配置已生效，请先更新 silt。`,
        severity: "warning",
      };
    case "failed":
      return {
        message: `${actionSummary}，但暂未确认新配置已生效，请刷新核对状态。`,
        severity: "warning",
      };
  }
}

/** Append the honest "old key file kept" note when the backend could not confirm the switch (§11.2). */
export function withOldKeyRetainedNote(
  notice: FormattedNotice,
  oldKeyRetained: boolean | undefined,
): FormattedNotice {
  if (oldKeyRetained !== true) return notice;
  return {
    message: `${notice.message}还不能确认后台已换成新配置，原来的密钥文件先留着。`,
    severity: "warning",
  };
}
