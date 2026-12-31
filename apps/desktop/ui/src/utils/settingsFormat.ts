import type { ThemePreference } from "../api/types";
import type {
  AccessPolicyView,
  AppError,
  DaemonReloadStateView,
  DaemonStatusView,
  EmbeddingCatalogView,
  EmbeddingProjectItemView,
  EmbeddingStatusView,
  RemoteProfileView,
  RevokeRemoteConsentResultView,
  SourcesView,
} from "../bindings";
import { agentAccessModeLabel, formatLocalDateTime } from "./format";
import type { RemoteProviderFormDraft } from "./settingsDraft";

const SCHEME_SEP = "://";
const MIN_DIMENSIONS = 1;
const MAX_DIMENSIONS = 4096;

export interface ParsedBaseUrlOrigin {
  scheme: "http" | "https";
  host: string;
  port: number;
  hasExplicitPort: boolean;
  hasNonTrivialPath: boolean;
}

/**
 * Mirrors `siltbed-app::silt_runner::parse_base_url_origin` without literal URL schemes in source
 * (keeping `audit-security.mjs` strict zero-URL policy intact).
 */
export function parseBaseUrlOrigin(raw: string): ParsedBaseUrlOrigin | null {
  if (raw.length === 0) {
    return null;
  }
  for (let i = 0; i < raw.length; i++) {
    const code = raw.charCodeAt(i);
    if (
      code <= 0x20 ||
      code === 0x7f ||
      raw[i] === "@" ||
      raw[i] === "?" ||
      raw[i] === "#" ||
      raw[i] === "\\"
    ) {
      return null;
    }
  }

  const sepIdx = raw.indexOf(SCHEME_SEP);
  if (sepIdx <= 0) {
    return null;
  }
  const schemeRaw = raw.slice(0, sepIdx).toLowerCase();
  if (schemeRaw !== "https" && schemeRaw !== "http") {
    return null;
  }
  const defaultPort = schemeRaw === "https" ? 443 : 80;
  const rest = raw.slice(sepIdx + SCHEME_SEP.length);
  const slashIdx = rest.indexOf("/");
  const authority = slashIdx >= 0 ? rest.slice(0, slashIdx) : rest;
  const pathPart = slashIdx >= 0 ? rest.slice(slashIdx) : "";
  if (authority.length === 0) {
    return null;
  }

  let hostLower: string;
  let explicitPort: number | null = null;

  if (authority.startsWith("[")) {
    const closeIdx = authority.indexOf("]");
    if (closeIdx <= 1) {
      return null;
    }
    const ipv6Inner = authority.slice(1, closeIdx);
    if (!/^[0-9a-fA-F:.]+$/.test(ipv6Inner)) {
      return null;
    }
    const tail = authority.slice(closeIdx + 1);
    if (tail.length > 0) {
      const parsedPort = parseOptionalPort(tail);
      if (parsedPort === null) return null;
      explicitPort = parsedPort;
    }
    hostLower = `[${ipv6Inner.toLowerCase()}]`;
  } else {
    const colonIdx = authority.indexOf(":");
    const hostRaw = colonIdx >= 0 ? authority.slice(0, colonIdx) : authority;
    const portTail = colonIdx >= 0 ? authority.slice(colonIdx) : "";
    if (
      hostRaw.length === 0 ||
      hostRaw.startsWith(".") ||
      hostRaw.endsWith(".") ||
      hostRaw.includes("..") ||
      !/^[a-zA-Z0-9.-]+$/.test(hostRaw)
    ) {
      return null;
    }
    if (portTail.length > 0) {
      const parsedPort = parseOptionalPort(portTail);
      if (parsedPort === null) return null;
      explicitPort = parsedPort;
    }
    hostLower = hostRaw.toLowerCase();
  }

  return {
    scheme: schemeRaw,
    host: hostLower,
    port: explicitPort ?? defaultPort,
    hasExplicitPort: explicitPort !== null,
    hasNonTrivialPath: pathPart.length > 0 && pathPart !== "/",
  };
}

function parseOptionalPort(tail: string): number | null {
  if (!tail.startsWith(":")) {
    return null;
  }
  const digits = tail.slice(1);
  if (digits.length === 0 || !/^\d+$/.test(digits)) {
    return null;
  }
  const port = Number(digits);
  if (!Number.isInteger(port) || port < 1 || port > 65535) {
    return null;
  }
  return port;
}

/**
 * Returns true if `newUrl` parses to a valid origin whose scheme, host, or effective port
 * differs from `oldUrl` (§17.2, §18.2).
 */
export function isOriginChanged(oldUrl: string, newUrl: string): boolean {
  const prev = parseBaseUrlOrigin(oldUrl.trim());
  const next = parseBaseUrlOrigin(newUrl.trim());
  if (!prev || !next) {
    return false;
  }
  return prev.scheme !== next.scheme || prev.host !== next.host || prev.port !== next.port;
}

/**
 * Returns true if Step 3 consent summary should show the full URL alongside the host (§18.2:
 * "主机（地址带端口或路径时把完整地址也写出来）").
 */
export function urlHasPortOrPath(rawUrl: string): boolean {
  const parsed = parseBaseUrlOrigin(rawUrl.trim());
  if (!parsed) {
    return rawUrl.trim().length > 0;
  }
  return parsed.hasExplicitPort || parsed.hasNonTrivialPath;
}

export type RemoteFormField =
  | "base_url"
  | "model"
  | "dimensions"
  | "min_similarity"
  | "api_key"
  | "form";

export type RemoteFormErrors = Partial<Record<RemoteFormField, string>>;

export interface LocalRemoteValidationResult {
  errors: RemoteFormErrors;
  parsedDimensions: number | null;
  parsedMinSimilarity: number | null;
}

/**
 * Local required-field, numeric-range, and host-change key checks before invoking `silt` (§18.2).
 * Full URL/prefix/secret rules are validated authoritatively by `silt`.
 */
export function validateRemoteFormLocal(
  draft: RemoteProviderFormDraft,
  opts: {
    existingRemote: RemoteProfileView | null;
    hasKeyInput: boolean;
  },
): LocalRemoteValidationResult {
  const errors: RemoteFormErrors = {};
  const baseUrl = draft.baseUrl.trim();
  const model = draft.model.trim();
  const dimsText = draft.dimensions.trim();
  const simText = draft.minSimilarity.trim();

  if (baseUrl.length === 0) {
    errors.base_url = "请填写接口地址。";
  }

  if (model.length === 0) {
    errors.model = "请填写模型名称。";
  }

  let parsedDimensions: number | null = null;
  if (dimsText.length === 0) {
    errors.dimensions = "请填写向量维度。";
  } else if (!/^\d+$/.test(dimsText)) {
    errors.dimensions = "维度必须是 1 到 4096 之间的整数。";
  } else {
    const n = Number(dimsText);
    if (!Number.isSafeInteger(n) || n < MIN_DIMENSIONS || n > MAX_DIMENSIONS) {
      errors.dimensions = "维度必须是 1 到 4096 之间的整数。";
    } else {
      parsedDimensions = n;
    }
  }

  let parsedMinSimilarity: number | null = null;
  if (simText.length === 0) {
    errors.min_similarity = "请填写相似度门槛。";
  } else {
    const n = Number(simText);
    if (!Number.isFinite(n) || n <= 0 || n >= 1) {
      errors.min_similarity = "相似度门槛必须在 0 到 1 之间（不含 0 和 1）。";
    } else {
      parsedMinSimilarity = n;
    }
  }

  if (
    opts.existingRemote &&
    opts.existingRemote.key !== "none" &&
    isOriginChanged(opts.existingRemote.base_url, baseUrl) &&
    !opts.hasKeyInput
  ) {
    errors.api_key = "换了主机，请重新输入密钥。";
  }

  return { errors, parsedDimensions, parsedMinSimilarity };
}

export function mapRemoteErrorToField(code: string | null | undefined): RemoteFormField {
  switch (code) {
    case "missing_base_url":
    case "invalid_base_url":
    case "insecure_base_url":
      return "base_url";
    case "missing_model":
    case "invalid_model":
      return "model";
    case "missing_dimensions":
    case "invalid_dimensions":
      return "dimensions";
    case "missing_min_similarity":
    case "invalid_min_similarity":
      return "min_similarity";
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

export function formatCount(n: number): string {
  return n.toLocaleString("en-US");
}

export function formatBytes(bytes: number): string {
  if (!Number.isFinite(bytes) || bytes <= 0) {
    return "0 B";
  }
  const kb = 1024;
  const mb = kb * 1024;
  const gb = mb * 1024;
  if (bytes >= gb) {
    return `${(bytes / gb).toFixed(1)} GB`;
  }
  if (bytes >= mb) {
    const val = bytes / mb;
    return val >= 10 ? `${Math.round(val)} MB` : `${val.toFixed(1)} MB`;
  }
  if (bytes >= kb) {
    return `${Math.round(bytes / kb)} KB`;
  }
  return `${Math.round(bytes)} B`;
}

export function formatRelativeTime(ms: number, nowMs: number = Date.now()): string {
  const diff = nowMs - ms;
  if (diff >= 0 && diff < 60_000) {
    return "刚刚";
  }
  if (diff >= 60_000 && diff < 3_600_000) {
    return `${Math.floor(diff / 60_000)} 分钟前`;
  }
  return formatLocalDateTime(ms, nowMs);
}

/**
 * Expand selected canonical projects into the exact `project_ids` array expected by
 * `embedding_consent_preview` and `grant_remote_consent` (§17.3, §17.6: canonical ID + all
 * eligible `merged` child IDs).
 */
export function expandSelectedProjectIds(
  projects: readonly EmbeddingProjectItemView[],
  selectedCanonicalIds: readonly string[],
): string[] {
  const selectedSet = new Set(selectedCanonicalIds);
  const seen = new Set<string>();
  const out: string[] = [];
  for (const project of projects) {
    if (project.blocked !== null || !selectedSet.has(project.project_id)) {
      continue;
    }
    if (!seen.has(project.project_id)) {
      seen.add(project.project_id);
      out.push(project.project_id);
    }
    for (const merged of project.merged) {
      if (!seen.has(merged.project_id)) {
        seen.add(merged.project_id);
        out.push(merged.project_id);
      }
    }
  }
  return out;
}

export interface FormattedNotice {
  message: string;
  severity: "success" | "warning" | "error";
}

export function formatDaemonReloadNotice(
  action: "disable" | "builtin" | "remote",
  targetLabel: string,
  daemon: DaemonReloadStateView,
): FormattedNotice {
  const subject =
    action === "disable"
      ? "只用关键词"
      : action === "builtin"
        ? targetLabel
        : `在线供应商 ${targetLabel}`;

  switch (daemon) {
    case "reloaded":
      return {
        message: action === "disable" ? "已改成只用关键词。" : `已改用 ${subject}。`,
        severity: "success",
      };
    case "unchanged":
      return {
        message:
          action === "disable"
            ? "本来就是只用关键词，没有重新加载。"
            : `本来就在使用${subject}，没有重新加载。`,
        severity: "success",
      };
    case "not_running":
      return {
        message: `配置已改为${subject}，但后台服务未运行，下次启动后生效。`,
        severity: "warning",
      };
    case "outdated":
      return {
        message: `配置已改为${subject}，但后台服务版本较旧，暂未确认新配置已生效，请先更新 silt。`,
        severity: "warning",
      };
    case "failed":
      return {
        message: `配置已改为${subject}，但暂未确认新配置已生效，请刷新核对状态。`,
        severity: "warning",
      };
  }
}

/**
 * Truthfully separates `revoked`, `turned_off`, `daemon`, and `off_error` (§17.4).
 */
export function formatRevokeConsentNotice(
  result: RevokeRemoteConsentResultView,
): FormattedNotice {
  if (!result.revoked) {
    return {
      message: "未能确认撤销外发同意，请刷新核对状态。",
      severity: "warning",
    };
  }
  if (result.off_error !== null) {
    return {
      message: `已撤销外发同意，但没能确认已停用在线供应商（${result.off_error.message}），请刷新核对当前状态。`,
      severity: "warning",
    };
  }
  if (!result.turned_off) {
    return {
      message: "已撤销外发同意（当前未启用在线供应商，未改动搜索配置）。",
      severity: "success",
    };
  }

  switch (result.daemon) {
    case "reloaded":
    case null:
      return {
        message: "已撤销外发同意，并已停用在线供应商，不再发送任何内容。",
        severity: "success",
      };
    case "unchanged":
      return {
        message: "已撤销外发同意，在线供应商本来就已停用，没有重新加载。",
        severity: "success",
      };
    case "not_running":
      return {
        message: "已撤销外发同意并已停用配置，但后台服务未运行，下次启动后生效。",
        severity: "warning",
      };
    case "outdated":
      return {
        message:
          "已撤销外发同意并已停用配置，但后台服务版本较旧，暂未确认新配置已生效，请先更新 silt。",
        severity: "warning",
      };
    case "failed":
      return {
        message:
          "已撤销外发同意并已停用配置，但暂未确认新配置已生效，请刷新核对状态。",
        severity: "warning",
      };
  }
}

export function extractEndpointHost(endpoint: string): string {
  const parsed = parseBaseUrlOrigin(endpoint.trim());
  return parsed ? parsed.host : endpoint;
}

export type EmbeddingRetryAction =
  | { kind: "disable" }
  | { kind: "use_builtin"; model: string }
  | { kind: "use_remote"; profile: string };

export type EmbeddingRuntimeSyncResult =
  | { kind: "loading" }
  | { kind: "unloaded" }
  | { kind: "status_unknown"; message: string }
  | { kind: "remote_spec_unknown"; title: string; detail: string }
  | { kind: "matched" }
  | {
      kind: "mismatch";
      title: string;
      detail: string;
      retryAction: EmbeddingRetryAction | null;
      retryLabel: string;
    };

export interface EmbeddingRuntimeSyncInput {
  catalog: EmbeddingCatalogView | null;
  catalogError?: AppError | null;
  status: EmbeddingStatusView | null;
  statusLoading: boolean;
  statusError: AppError | null;
  reloadingRuntime: boolean;
  /** Neither consent source could be read: do not claim consent is present or absent. */
  consentUnknown?: boolean;
}

function isRuntimeStrictlyOff(status: EmbeddingStatusView): boolean {
  return status.state.state === "off" && status.model === null && status.remote === null;
}

function isRuntimeRunningAnyProvider(status: EmbeddingStatusView): boolean {
  return status.model !== null || status.remote !== null;
}

function describeRuntimeActual(status: EmbeddingStatusView): string {
  if (status.remote !== null) {
    return status.model
      ? `在线供应商 ${status.remote.host}（${status.model}）`
      : `在线供应商 ${status.remote.host}`;
  }
  if (status.model !== null) {
    return `模型 ${status.model}`;
  }
  if (status.state.state === "off") {
    return "只用关键词（未启用模型）";
  }
  if (status.state.state === "config_invalid") {
    return "配置有误";
  }
  return "当前模型";
}

/**
 * Pure comparison between persisted `config.toml` (`catalog.config`) and live daemon runtime
 * (`embeddingStatus`), per §17.4 / §18.2 / §18.3.
 *
 * Caller MUST pass the unified catalog whose `remote.consented` flags were derived from the single
 * effective consent source.
 */
export function analyzeEmbeddingRuntimeSync(
  input: EmbeddingRuntimeSyncInput,
): EmbeddingRuntimeSyncResult {
  const {
    catalog,
    catalogError = null,
    status,
    statusLoading,
    statusError,
    reloadingRuntime,
    consentUnknown = false,
  } = input;

  if (reloadingRuntime || (statusLoading && status === null && statusError === null)) {
    return { kind: "loading" };
  }

  if (statusError !== null || status === null) {
    return {
      kind: "status_unknown",
      message: "无法读取后台服务运行状态，暂时无法确认当前实际使用的模型。",
    };
  }

  const runtimeStrictlyOff = isRuntimeStrictlyOff(status);
  const runtimeRunning = isRuntimeRunningAnyProvider(status);
  const runtimeLabel = describeRuntimeActual(status);

  if (catalog === null) {
    // §18.3: Do not judge matched/mismatched before `silt embedding list` has been read.
    if (catalogError === null) {
      return { kind: "unloaded" };
    }
    if (runtimeRunning) {
      return {
        kind: "mismatch",
        title: "没有读到向量配置，但后台服务仍在运行",
        detail: `后台服务当前实际在使用${runtimeLabel}。`,
        retryAction: { kind: "disable" },
        retryLabel: "停用向量",
      };
    }
    return { kind: "unloaded" };
  }

  switch (catalog.config.state) {
    case "unreadable":
      if (runtimeRunning) {
        return {
          kind: "mismatch",
          title: "配置文件无法读取，后台服务仍在运行",
          detail: `后台服务当前实际在使用${runtimeLabel}，无法确认当前配置状态。`,
          retryAction: { kind: "disable" },
          retryLabel: "停用向量",
        };
      }
      return { kind: "matched" };

    case "invalid":
      if (runtimeRunning) {
        return {
          kind: "mismatch",
          title: "配置文件有误，但后台服务仍在运行",
          detail: `配置无法解析，但后台服务实际还在用${runtimeLabel}。`,
          retryAction: { kind: "disable" },
          retryLabel: "停用向量",
        };
      }
      return { kind: "matched" };

    case "absent":
    case "off":
      // §17.4: When config is off, runtime MUST be strictly `off` (`config_invalid` does not match).
      if (!runtimeStrictlyOff) {
        if (status.state.state === "config_invalid") {
          return {
            kind: "mismatch",
            title: "配置已停用，但后台服务报告配置有误",
            detail: `配置已设为只用关键词，但后台服务当前实际状态是配置有误（${status.state.reason_message}）。`,
            retryAction: { kind: "disable" },
            retryLabel: "再试一次",
          };
        }
        return {
          kind: "mismatch",
          title: "配置已停用，但后台服务还在运行",
          detail: `配置已设为只用关键词，但后台服务实际还在用${runtimeLabel}。`,
          retryAction: { kind: "disable" },
          retryLabel: "再试一次",
        };
      }
      return { kind: "matched" };

    case "builtin": {
      const targetModel = catalog.config.active_model;
      const runtimeMatches =
        targetModel !== null &&
        status.remote === null &&
        status.model === targetModel &&
        status.state.state !== "off" &&
        status.state.state !== "config_invalid" &&
        status.state.state !== "awaiting_consent";
      if (!runtimeMatches) {
        return {
          kind: "mismatch",
          title: "配置与后台实际运行不一致",
          detail: `配置选着内置模型 ${targetModel ?? "未知模型"}，但后台服务实际在用${runtimeLabel}。`,
          retryAction: targetModel ? { kind: "use_builtin", model: targetModel } : null,
          retryLabel: "再试一次",
        };
      }
      return { kind: "matched" };
    }

    case "remote": {
      const expectedRemote =
        catalog.remotes.find((r) => r.profile === catalog.config.active_profile) ??
        catalog.remotes.find((r) => r.in_use) ??
        null;
      const targetDesc = expectedRemote
        ? `在线供应商 ${expectedRemote.host}`
        : (catalog.config.active_profile ?? "在线供应商");

      // §17.3 / §17.4: Older daemon omits `spec_id` (null) -> treat as unknown without guessing.
      if (status.remote !== null && status.remote.spec_id === null) {
        return {
          kind: "remote_spec_unknown",
          title: "没能确认后台在用哪一份",
          detail:
            "后台服务没有返回当前在线供应商的规格编号（可能是旧版后台服务），没能确认后台在用哪一份在线配置。",
        };
      }

      if (!expectedRemote) {
        return {
          kind: "mismatch",
          title: "配置与后台实际运行不一致",
          detail: `配置选着${targetDesc}，但在配置列表里找不到对应项。`,
          retryAction: { kind: "disable" },
          retryLabel: "停用向量",
        };
      }

      if (status.remote === null || status.remote.spec_id !== expectedRemote.spec_id) {
        const canRetryUse = expectedRemote.consented;
        return {
          kind: "mismatch",
          title: "配置与后台实际运行不一致",
          detail: `配置选着${targetDesc}，但后台服务实际在用${runtimeLabel}。`,
          retryAction: canRetryUse
            ? { kind: "use_remote", profile: expectedRemote.profile }
            : { kind: "disable" },
          retryLabel: canRetryUse ? "再试一次" : "停用向量",
        };
      }

      // Same `spec_id`: verify consent/running state against derived `expectedRemote.consented`.
      if (expectedRemote.consented) {
        if (status.state.state === "awaiting_consent" || !status.remote.consented) {
          return {
            kind: "mismatch",
            title: "配置与后台实际运行不一致",
            detail: `配置选着${targetDesc}且已有同意，但后台服务仍在等待同意，尚未开始发送。`,
            retryAction: { kind: "use_remote", profile: expectedRemote.profile },
            retryLabel: "再试一次",
          };
        }
        if (status.state.state === "off" || status.state.state === "config_invalid") {
          return {
            kind: "mismatch",
            title: "配置与后台实际运行不一致",
            detail: `配置选着${targetDesc}，但后台服务实际状态为${runtimeLabel}。`,
            retryAction: { kind: "use_remote", profile: expectedRemote.profile },
            retryLabel: "再试一次",
          };
        }
        return { kind: "matched" };
      }

      // Consent could not be read: the same spec is running, and nothing more can be judged.
      if (
        consentUnknown &&
        status.state.state !== "off" &&
        status.state.state !== "config_invalid"
      ) {
        return { kind: "matched" };
      }

      // §17.4: Selected remote without matching consent while daemon is awaiting consent is normal.
      if (status.state.state === "awaiting_consent" && !status.remote.consented) {
        return { kind: "matched" };
      }
      if (status.remote.consented) {
        return {
          kind: "mismatch",
          title: "配置与后台实际运行不一致",
          detail: `当前没有与${targetDesc}相符的外发同意，但后台服务仍按已同意的状态运行，没能确认已停止发送。`,
          retryAction: { kind: "disable" },
          retryLabel: "停用向量",
        };
      }
      return {
        kind: "mismatch",
        title: "配置与后台实际运行不一致",
        detail: `配置选着${targetDesc}，但后台服务实际状态为${runtimeLabel}。`,
        retryAction: { kind: "disable" },
        retryLabel: "停用向量",
      };
    }
  }
}

/**
 * Keyword-only is considered selected (and non-clickable) ONLY when BOTH persisted config and
 * fresh live daemon runtime confirm embeddings are strictly `off` (§17.4).
 */
export function isKeywordOnlyConfirmed(
  catalog: EmbeddingCatalogView | null,
  status: EmbeddingStatusView | null,
  statusError: AppError | null,
): boolean {
  if (!catalog || statusError !== null || status === null) {
    return false;
  }
  if (catalog.config.state !== "absent" && catalog.config.state !== "off") {
    return false;
  }
  return isRuntimeStrictlyOff(status);
}

export function themeLabel(pref: ThemePreference): string {
  switch (pref) {
    case "system":
      return "跟随系统";
    case "light":
      return "浅色";
    case "dark":
      return "深色";
  }
}

export function summarizeAccessSection(
  policy: AccessPolicyView | null,
  failed: boolean,
): string {
  if (failed) {
    return "没有读到";
  }
  return policy ? agentAccessModeLabel(policy.agent_mode) : "正在读取…";
}

export function summarizeSourcesSection(
  sources: SourcesView | null,
  loading: boolean,
  error: AppError | null,
): string {
  if (error) {
    return "没有读到";
  }
  if (!sources) {
    return loading ? "正在读取…" : "没有读到";
  }
  const total = sources.sources.length;
  if (total === 0) {
    return "没有来源";
  }
  const enabled = sources.sources.filter((s) => s.enabled).length;
  if (enabled === total) {
    return `${total} 家都在读取`;
  }
  if (enabled === 0) {
    return "全部已停用";
  }
  return `${enabled} 家在读取，${total - enabled} 家停用`;
}

export function summarizeEmbeddingSection(
  catalog: EmbeddingCatalogView | null,
  status: EmbeddingStatusView | null,
  loading: boolean,
  catalogError: AppError | null,
  statusError: AppError | null,
  runtimeSync?: EmbeddingRuntimeSyncResult,
): string {
  // Any status read failure or failed catalog refresh must report "没有读到" (§18.1, §18.3).
  if (statusError !== null || (catalog && catalogError !== null)) {
    return "没有读到";
  }
  if (runtimeSync?.kind === "mismatch") {
    return "配置与运行不一致";
  }
  if (catalogError !== null) {
    return "没有读到";
  }
  if (catalog) {
    switch (catalog.config.state) {
      case "absent":
      case "off":
        return "只用关键词";
      case "builtin":
        return "内置模型";
      case "remote":
        return "在线供应商";
      case "invalid":
        return "配置有误";
      case "unreadable":
        return "配置无法读取";
    }
  }
  if (status) {
    if (status.state.state === "off") {
      return "只用关键词";
    }
    if (status.state.state === "config_invalid") {
      return "配置有误";
    }
    if (status.remote !== null || status.state.state === "awaiting_consent") {
      return "在线供应商";
    }
    if (status.model !== null) {
      return "内置模型";
    }
  }
  return loading ? "正在读取…" : "没有读到";
}

export function summarizeStatusSection(daemonStatus: DaemonStatusView | null): string {
  if (!daemonStatus) {
    return "没有读到";
  }
  if (daemonStatus.writes_halted_reason) {
    return "写入已暂停";
  }
  if (daemonStatus.purge_cleanup_pending) {
    return "有待完成的清理";
  }
  const issueTotal = daemonStatus.source_errors.length + daemonStatus.issues.length;
  if (issueTotal > 0) {
    return `${issueTotal} 项待处理`;
  }
  if (!daemonStatus.index_ready) {
    return "正在准备索引";
  }
  return "一切正常";
}
