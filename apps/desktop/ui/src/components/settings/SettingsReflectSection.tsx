import { useState } from "react";
import type {
  ReflectApiEngineView,
  ReflectLocalAgentKindView,
  ReflectSourceProviderView,
} from "../../bindings";
import type { ReflectDataController, ReflectSourceTarget } from "../../hooks/useReflectData";
import { formatLocalDateTime } from "../../utils/format";
import {
  analyzeReflectConsentMismatch,
  describePartialReflectConsent,
  collectUsedReflectEngines,
  describeWorkerPause,
  formatReflectModelName,
  formatRetryTime,
  formatTestDuration,
  getConfiguredSourceEngineName,
  isAdditionalPartyAssignment,
  isLocalAgentAvailable,
  isReflectEngineSnapshotEqual,
  REFLECT_SOURCE_ORDER,
  reflectLocalAgentLabel,
  reflectSourceLabel,
  resolveReflectEngineByName,
  snapshotReflectEngine,
  translateReflectErrorCode,
} from "../../utils/reflectFormat";
import { formatCount } from "../../utils/settingsFormat";
import { Icon } from "../Icon";

interface SettingsReflectSectionProps {
  reflect: ReflectDataController;
  busy: boolean;
  onOpenAddApi(): void;
  onOpenEditApi(api: ReflectApiEngineView): void;
  onOpenConsent(mode: "initial" | "edit_scope" | "reconsent"): void;
  onGoToPendingReviews(): void;
}

function encodeSourceSelectValue(
  engines: NonNullable<ReflectDataController["engines"]>,
  provider: ReflectSourceProviderView,
): string {
  const name = getConfiguredSourceEngineName(engines, provider);
  if (!name) return "";
  const resolved = resolveReflectEngineByName(engines, name);
  if (!resolved) return "";
  if (resolved.kind === "local_agent") {
    return `agent:${resolved.agentKind}`;
  }
  return `api:${resolved.name}`;
}

export function SettingsReflectSection({
  reflect,
  busy,
  onOpenAddApi,
  onOpenEditApi,
  onOpenConsent,
  onGoToPendingReviews,
}: SettingsReflectSectionProps) {
  const { status, statusLoading, statusError, engines, enginesLoading, enginesError } = reflect;

  // Per-local-agent inline model drafts (keyed by agent kind, cleared when synced).
  const [modelDrafts, setModelDrafts] = useState<Partial<Record<ReflectLocalAgentKindView, string>>>(
    {},
  );
  const [modelErrors, setModelErrors] = useState<Partial<Record<ReflectLocalAgentKindView, string>>>(
    {},
  );

  const isOutdated =
    statusError?.kind === "route_not_found" || enginesError?.kind === "route_not_found";
  const daemonConfigBroken = status?.state.state === "config_invalid";
  const localConfigBroken =
    engines?.config.state === "invalid" || engines?.config.state === "unreadable";
  const configBroken = daemonConfigBroken || localConfigBroken;

  const mismatch = analyzeReflectConsentMismatch(status, engines);
  const usedEngines = engines ? collectUsedReflectEngines(engines) : [];
  const workerPause = status ? describeWorkerPause(status.state) : null;
  const pausedSources = status ? status.sources.filter((s) => s.pause_reason !== null) : [];
  const pendingFull =
    status !== null &&
    (status.state.state === "paused_pending_limit" ||
      status.pending_proposals >= status.pending_limit);

  const isRunning = status?.state.state === "running";
  // Broken local config.toml does NOT imply the live daemon stopped: keep showing daemon
  // runtime & per-source state unless the daemon itself reports `config_invalid` (§11.3).
  const showRuntimeCard =
    status !== null &&
    statusError === null &&
    status.consent !== null &&
    !daemonConfigBroken &&
    !mismatch.offWithOldConsent &&
    mismatch.kind !== "all" &&
    status.state.state !== "awaiting_consent";

  const canRevoke =
    statusError !== null ||
    enginesError !== null ||
    status?.consent !== null ||
    mismatch.kind !== "none" ||
    mismatch.localConfigAhead;

  const handleSelectSourceTarget = (
    provider: ReflectSourceProviderView,
    encoded: string,
  ) => {
    if (!engines || busy) return;
    let target: ReflectSourceTarget;
    if (encoded === "") {
      target = { kind: "none" };
    } else if (encoded.startsWith("agent:")) {
      const agentKind = encoded.slice("agent:".length) as ReflectLocalAgentKindView;
      target = { kind: "local_agent", agentKind };
    } else if (encoded.startsWith("api:")) {
      const apiName = encoded.slice("api:".length);
      const api = engines.apis.find((a) => a.name === apiName);
      if (!api) return;
      target = { kind: "api", name: api.name, engineId: api.engine_id };
    } else {
      return;
    }
    void reflect.assignSource(provider, target);
  };

  const handleSaveAgentModel = async (
    agentKind: ReflectLocalAgentKindView,
    currentModel: string | null,
  ) => {
    const draft = modelDrafts[agentKind] ?? currentModel ?? "";
    const trimmed = draft.trim();
    if (
      trimmed.length > 0 &&
      (trimmed.startsWith("-") || /\s/.test(trimmed))
    ) {
      setModelErrors((prev) => ({
        ...prev,
        [agentKind]: "模型名称不能包含空格，也不能以短横线开头。",
      }));
      return;
    }
    setModelErrors((prev) => ({ ...prev, [agentKind]: undefined }));
    const res = await reflect.updateLocalAgentModel(agentKind, trimmed);
    if (res.ok) {
      setModelDrafts((prev) => {
        const next = { ...prev };
        delete next[agentKind];
        return next;
      });
    } else if (res.error && res.error.kind !== "presence_cancelled") {
      setModelErrors((prev) => ({
        ...prev,
        [agentKind]: translateReflectErrorCode(res.error?.code, res.error?.message),
      }));
    }
  };

  // The daemon itself says nothing is being processed: only report the broken local file.
  const daemonNotReflecting =
    status?.state.state === "off" ||
    status?.state.state === "awaiting_consent" ||
    status?.state.state === "consent_mismatch";
  const configBrokenTitle = daemonConfigBroken
    ? "配置有问题，现在没有在整理"
    : status !== null && statusError === null && !daemonNotReflecting
      ? "配置有问题，后台可能还在按原来的整理"
      : "本地配置有问题";

  const showRevokeOnConfigBrokenBanner =
    canRevoke &&
    !statusError &&
    !showRuntimeCard &&
    !(mismatch.offWithOldConsent && status?.consent);

  const configBrokenMessage = (() => {
    if (engines?.config.state === "unreadable" || engines?.config.state === "invalid") {
      return translateReflectErrorCode(engines.config.reason, engines.config.reason_message);
    }
    if (status?.state.state === "config_invalid") {
      return translateReflectErrorCode(status.state.reason, status.state.reason_message);
    }
    return "配置文件有误，请检查 config.toml。";
  })();

  return (
    <div className="settings-section-stack">
      <div className="settings-section-head">
        <h2 className="settings-title">后台整理</h2>
        <p className="muted">
          安静 2 小时后，从你说过的话里提出偏好、决定和流程，全部要你批准才生效；批准前 Agent
          看不到。
        </p>
      </div>

      {isOutdated && (
        <div className="settings-card">
          <div className="settings-row">
            <Icon name="warning" className="notice-icon-warn" />
            <div className="settings-row-main">
              <p className="settings-row-title">当前安装的 silt 或后台服务版本较旧</p>
              <p className="muted">
                请先在终端运行 silt setup 更新，即可在这里配置和管理后台整理。其他设置分区仍可正常使用。
              </p>
            </div>
            <div className="settings-row-actions">
              <button
                type="button"
                className="btn btn-subtle"
                disabled={busy}
                onClick={() => void reflect.revokeConsent()}
              >
                撤销同意
              </button>
              <button
                type="button"
                className="btn"
                disabled={statusLoading || enginesLoading}
                onClick={reflect.reloadAll}
              >
                重新检查
              </button>
            </div>
          </div>
        </div>
      )}

      {!isOutdated && statusError && (
        <div className="settings-warn-box" role="alert">
          <Icon name="warning" />
          <div className="settings-row-main">
            <p className="settings-row-title">没有读到后台整理状态</p>
            <p>{statusError.message}</p>
          </div>
          <div className="settings-row-actions">
            <button
              type="button"
              className="btn"
              disabled={busy}
              onClick={() => void reflect.revokeConsent()}
            >
              撤销同意
            </button>
            <button
              type="button"
              className="btn"
              disabled={statusLoading}
              onClick={reflect.reloadAll}
            >
              重试
            </button>
          </div>
        </div>
      )}

      {!isOutdated && enginesError && (
        <div className="settings-warn-box" role="alert">
          <Icon name="warning" />
          <div className="settings-row-main">
            <p className="settings-row-title">没有读到后台整理配置</p>
            <p>{enginesError.message}</p>
          </div>
          <div className="settings-row-actions">
            {canRevoke && !statusError && (
              <button
                type="button"
                className="btn"
                disabled={busy}
                onClick={() => void reflect.revokeConsent()}
              >
                撤销同意
              </button>
            )}
            <button
              type="button"
              className="btn"
              disabled={enginesLoading}
              onClick={reflect.reloadAll}
            >
              重试
            </button>
          </div>
        </div>
      )}

      {!isOutdated && configBroken && (
        <div className="settings-warn-box" role="alert">
          <Icon name="warning" />
          <div className="settings-row-main">
            <p className="settings-row-title">{configBrokenTitle}</p>
            <p>{configBrokenMessage}</p>
          </div>
          {showRevokeOnConfigBrokenBanner && (
            <button
              type="button"
              className="btn"
              disabled={busy}
              onClick={() => void reflect.revokeConsent()}
            >
              撤销同意
            </button>
          )}
        </div>
      )}

      {!isOutdated && !configBroken && mismatch.localConfigAhead && (
        <div className="settings-warn-box" role="alert">
          <Icon name="warning" />
          <div className="settings-row-main">
            <p className="settings-row-title">配置刚改过，后台可能还在按原来的整理</p>
            <p>
              {mismatch.aheadProviders.length > 0
                ? `${mismatch.aheadProviders.map(reflectSourceLabel).join("、")} 的本地配置与后台当前状态还不一致，暂时无法确认新配置是否已生效或已停止。`
                : "本地配置与后台当前状态还不一致，暂时无法确认新配置是否已生效或已停止。"}
            </p>
          </div>
          <div className="settings-row-actions">
            <button
              type="button"
              className="btn"
              disabled={busy || statusLoading || enginesLoading}
              onClick={reflect.reloadAll}
            >
              刷新
            </button>
            {canRevoke && (
              <button
                type="button"
                className="btn"
                disabled={busy}
                onClick={() => void reflect.revokeConsent()}
              >
                撤销同意
              </button>
            )}
          </div>
        </div>
      )}

      {!isOutdated && !configBroken && !mismatch.localConfigAhead && mismatch.kind === "all" && (
        <div className="settings-warn-box" role="alert">
          <Icon name="warning" />
          <div className="settings-row-main">
            <p className="settings-row-title">配置与同意对不上，现在没有在整理</p>
            <p>
              {mismatch.changedProviders.length > 0
                ? `${mismatch.changedProviders.map(reflectSourceLabel).join("、")} 的配置与当前同意不一致，需要重新同意后才会继续整理。`
                : "当前配置与上次同意不一致，需要重新同意后才会继续整理。"}
            </p>
          </div>
          <div className="settings-row-actions">
            {mismatch.hasAnyAssignedSource && (
              <button
                type="button"
                className="btn btn-primary"
                disabled={busy}
                onClick={() => onOpenConsent("reconsent")}
              >
                重新同意…
              </button>
            )}
            <button
              type="button"
              className="btn"
              disabled={busy}
              onClick={() => void reflect.revokeConsent()}
            >
              撤销同意
            </button>
          </div>
        </div>
      )}

      {!isOutdated && !configBroken && !mismatch.localConfigAhead && mismatch.kind === "partial" && (
        <div className="settings-warn-box" role="alert">
          <Icon name="warning" />
          <div className="settings-row-main">
            <p className="settings-row-title">部分来源要重新同意</p>
            <p>
              {describePartialReflectConsent(status, mismatch, workerPause !== null)}
            </p>
          </div>
          <div className="settings-row-actions">
            <button
              type="button"
              className="btn btn-primary"
              disabled={busy}
              onClick={() => onOpenConsent("reconsent")}
            >
              重新同意…
            </button>
            <button
              type="button"
              className="btn"
              disabled={busy}
              onClick={() => void reflect.revokeConsent()}
            >
              撤销同意
            </button>
          </div>
        </div>
      )}

      {/* Status & consent summary (daemon-authoritative, §11.3) */}
      {!isOutdated && !statusError && statusLoading && !status ? (
        <div className="settings-card">
          <div className="settings-row">
            <p className="muted">正在读取后台整理状态…</p>
          </div>
        </div>
      ) : !isOutdated && !statusError && status && mismatch.offWithOldConsent && status.consent ? (
        <div className="settings-group">
          <div className="settings-card">
            <div className="settings-row">
              <Icon name="sparkle" />
              <div className="settings-row-main">
                <p className="settings-row-title">后台整理未开启</p>
                <p className="muted">
                  当前没有来源需要整理。以前的同意还留着（放行{" "}
                  {formatCount(status.consent.allowed_project_count)} 个项目 ·{" "}
                  {status.consent.include_backlog ? "包含以前的对话" : "只整理以后的对话"} · 同意于{" "}
                  {formatLocalDateTime(status.consent.granted_at)}）。
                </p>
              </div>
              <div className="settings-row-actions">
                <button
                  type="button"
                  className="btn"
                  disabled={busy}
                  onClick={() => void reflect.revokeConsent()}
                >
                  撤销同意
                </button>
              </div>
            </div>
          </div>
        </div>
      ) : !isOutdated && !statusError && status && showRuntimeCard && status.consent ? (
        <div className="settings-group">
          <h3 className="settings-group-title">运行情况</h3>
          <div className="settings-card">
            <div className="settings-row">
              <div className="settings-row-main">
                <p className="settings-row-title">
                  {mismatch.localConfigAhead
                    ? "后台当前状态（配置刚改过）"
                    : isRunning
                      ? "正在整理中"
                      : workerPause
                        ? "后台整理已暂停"
                        : status.state.state === "idle"
                          ? "已开启后台整理"
                          : "后台整理状态"}
                </p>
                <p className="muted">
                  放行 {formatCount(status.consent.allowed_project_count)} 个项目 ·{" "}
                  {status.consent.include_backlog ? "包含以前的对话" : "只整理以后的对话"} ·{" "}
                  同意于 {formatLocalDateTime(status.consent.granted_at)}
                </p>
              </div>
              <div className="settings-row-actions">
                <button
                  type="button"
                  className="btn btn-subtle"
                  disabled={busy}
                  onClick={() => onOpenConsent("edit_scope")}
                >
                  改范围…
                </button>
                <button
                  type="button"
                  className="btn"
                  disabled={busy}
                  onClick={() => void reflect.revokeConsent()}
                >
                  撤销同意
                </button>
              </div>
            </div>

            <div className="reflect-kv-grid" aria-label="后台整理统计">
              <div className="status-kv">
                <span className="muted">今天</span>
                <span className="status-kv-val">
                  {formatCount(status.reflected_today)} / {formatCount(status.daily_limit)}
                </span>
              </div>
              <div className="status-kv">
                <span className="muted">等着整理</span>
                <span className="status-kv-val">{formatCount(status.waiting_sessions)} 个</span>
              </div>
              <div className="status-kv">
                <span className="muted">待审</span>
                <span className="status-kv-val">
                  {formatCount(status.pending_proposals)} / {formatCount(status.pending_limit)}
                </span>
              </div>
              <div className="status-kv">
                <span className="muted">批准率</span>
                <span className="status-kv-val">
                  {status.approval_rate === null
                    ? "还没有"
                    : `${Math.round(status.approval_rate * 100)}%`}
                </span>
                {status.approved_proposals + status.dismissed_proposals > 0 && (
                  <span className="muted reflect-kv-sub">
                    批准 {formatCount(status.approved_proposals)}，驳回{" "}
                    {formatCount(status.dismissed_proposals)}
                  </span>
                )}
              </div>
            </div>

            {workerPause && (
              <div className="settings-row">
                <Icon name="warning" className="notice-icon-warn" />
                <div className="settings-row-main">
                  <p className="settings-row-title">{workerPause.title}</p>
                  <p className="muted">{workerPause.detail}</p>
                </div>
                {pendingFull && (
                  <div className="settings-row-actions">
                    <button
                      type="button"
                      className="btn btn-primary"
                      disabled={busy}
                      onClick={onGoToPendingReviews}
                    >
                      去待审
                    </button>
                  </div>
                )}
              </div>
            )}

            {!workerPause && pendingFull && (
              <div className="settings-row">
                <Icon name="warning" className="notice-icon-warn" />
                <div className="settings-row-main">
                  <p className="settings-row-title">待审提议已满</p>
                  <p className="muted">
                    未处理的后台整理提议达到 {formatCount(status.pending_limit)} 条，看过一些后会继续整理。
                  </p>
                </div>
                <div className="settings-row-actions">
                  <button
                    type="button"
                    className="btn btn-primary"
                    disabled={busy}
                    onClick={onGoToPendingReviews}
                  >
                    去待审
                  </button>
                </div>
              </div>
            )}

            {status.sources.length > 0 && !mismatch.localConfigAhead && (
              <div className="reflect-pause-list" role="region" aria-label="各来源运行状态">
                {status.sources.map((src) => {
                  const label = reflectSourceLabel(src.provider);
                  if (src.consent_mismatch || !src.consented) {
                    return (
                      <div key={src.provider} className="settings-row settings-row-compact">
                        <Icon name="warning" className="notice-icon-warn" />
                        <div className="settings-row-main">
                          <p className="settings-row-title">{label}：已停下，要重新同意</p>
                          <p className="muted">配置已与上次同意不一致，重新同意后才会继续整理。</p>
                        </div>
                      </div>
                    );
                  }
                  if (src.pause_reason !== null) {
                    return (
                      <div key={src.provider} className="settings-row settings-row-compact">
                        <Icon name="warning" className="notice-icon-warn" />
                        <div className="settings-row-main">
                          <p className="settings-row-title">{label} 已暂停</p>
                          <p className="muted">
                            {translateReflectErrorCode(src.pause_reason, src.pause_reason_message)}{" "}
                            {formatRetryTime(src.retry_at_ms)}
                          </p>
                        </div>
                      </div>
                    );
                  }
                  if (workerPause !== null) {
                    return (
                      <div key={src.provider} className="settings-row settings-row-compact">
                        <Icon name="warning" className="notice-icon-warn" />
                        <div className="settings-row-main">
                          <p className="settings-row-title">{label}：已暂停</p>
                          <p className="muted">随整体状态暂停。</p>
                        </div>
                      </div>
                    );
                  }
                  return (
                    <div key={src.provider} className="settings-row settings-row-compact">
                      <Icon name="checkmark_circle" />
                      <div className="settings-row-main">
                        <p className="settings-row-title">{label}：在整理</p>
                        <p className="muted bidi-isolate">
                          {src.destination} · {formatReflectModelName(src.model)}
                        </p>
                      </div>
                    </div>
                  );
                })}
              </div>
            )}

            {mismatch.localConfigAhead && pausedSources.length > 0 && (
              <div className="reflect-pause-list" role="region" aria-label="各来源暂停原因">
                {pausedSources.map((src) => (
                  <div key={src.provider} className="settings-row settings-row-compact">
                    <Icon name="warning" className="notice-icon-warn" />
                    <div className="settings-row-main">
                      <p className="settings-row-title">
                        {reflectSourceLabel(src.provider)} 已暂停
                      </p>
                      <p className="muted">
                        {translateReflectErrorCode(src.pause_reason, src.pause_reason_message)}{" "}
                        {formatRetryTime(src.retry_at_ms)}
                      </p>
                    </div>
                  </div>
                ))}
              </div>
            )}

            <div className="settings-row settings-row-compact">
              <div className="settings-row-main">
                <p className="muted">
                  {isRunning
                    ? "正在后台整理会话，完成后会出现在待审页。"
                    : workerPause
                      ? "当前已暂停，恢复后会继续自动整理。"
                      : "平时会在对话安静 2 小时后自动整理；点右侧可立即开始一轮。"}
                </p>
              </div>
              <div className="settings-row-actions">
                <button
                  type="button"
                  className="btn"
                  disabled={busy || isRunning || status.state.state === "human_only"}
                  onClick={() => void reflect.runNow()}
                >
                  {isRunning ? "正在整理…" : "现在整理一轮"}
                </button>
              </div>
            </div>
          </div>
        </div>
      ) : !isOutdated &&
        !statusError &&
        status &&
        !configBroken &&
        mismatch.kind !== "all" &&
        (status.consent === null || status.state.state === "awaiting_consent") ? (
        <div className="settings-group">
          <div className="settings-card">
            <div className="settings-row">
              <Icon name="sparkle" />
              <div className="settings-row-main">
                <p className="settings-row-title">
                  {mismatch.hasAnyAssignedSource ? "等待同意后开启" : "后台整理尚未开启"}
                </p>
                <p className="muted">
                  {mismatch.hasAnyAssignedSource
                    ? "已选好模型，但还没有同意；同意前不会启动程序，也不会发送任何内容。"
                    : "先在下方为至少一个对话来源选好模型，再选择整理范围并同意。"}
                </p>
              </div>
              <div className="settings-row-actions">
                {status.consent !== null && (
                  <button
                    type="button"
                    className="btn"
                    disabled={busy}
                    onClick={() => void reflect.revokeConsent()}
                  >
                    撤销同意
                  </button>
                )}
                <button
                  type="button"
                  className="btn btn-primary"
                  disabled={busy || !mismatch.hasAnyAssignedSource || configBroken}
                  onClick={() => onOpenConsent("initial")}
                >
                  选择整理什么…
                </button>
              </div>
            </div>
          </div>
        </div>
      ) : null}

      {/* Engine assignment & local/API configuration */}
      {!isOutdated && enginesLoading && !engines ? (
        <div className="settings-card">
          <div className="settings-row">
            <p className="muted">正在读取可用模型与接口…</p>
          </div>
        </div>
      ) : !isOutdated && engines ? (
        <>
          <div className="settings-group">
            <h3 className="settings-group-title">交给谁</h3>
            <div className="settings-card">
              {REFLECT_SOURCE_ORDER.map((provider) => {
                const assignedName = getConfiguredSourceEngineName(engines, provider);
                const resolved = resolveReflectEngineByName(engines, assignedName);
                const selectVal = encodeSourceSelectValue(engines, provider);
                const additionalParty =
                  resolved !== null && isAdditionalPartyAssignment(provider, resolved);
                const isLoopback = resolved !== null && resolved.kind === "api" && resolved.loopback;

                return (
                  <div key={provider} className="settings-row">
                    <div className="settings-row-main">
                      <p className="settings-row-title">{reflectSourceLabel(provider)}</p>
                      {!resolved ? (
                        <p className="muted">不整理这个来源的对话</p>
                      ) : additionalParty ? (
                        <p className="settings-inline-warn">
                          <Icon name="warning" size={16} className="notice-icon-warn" />
                          <span>多一家会看到</span>
                        </p>
                      ) : isLoopback ? (
                        <p className="muted">只在这台 Mac 上</p>
                      ) : (
                        <p className="muted">用原本这家本机程序，不多一家看到</p>
                      )}
                      {resolved && resolved.kind === "local_agent" && !resolved.executable && (
                        <p className="settings-inline-bad">
                          <Icon name="error_circle" size={16} className="notice-icon-bad" />
                          <span>没有找到可执行程序，暂时无法运行</span>
                        </p>
                      )}
                    </div>

                    <div className="settings-row-actions">
                      <select
                        className="field reflect-source-select"
                        aria-label={`${reflectSourceLabel(provider)} 交给谁`}
                        disabled={busy || configBroken}
                        value={selectVal}
                        onChange={(e) => handleSelectSourceTarget(provider, e.target.value)}
                      >
                        <option value="">不整理</option>
                        {engines.agents.map((agent) => {
                          const available = isLocalAgentAvailable(agent);
                          const label = reflectLocalAgentLabel(agent.kind);
                          return (
                            <option
                              key={agent.kind}
                              value={`agent:${agent.kind}`}
                              disabled={!available}
                            >
                              {available ? label : `${label}（没有找到）`}
                            </option>
                          );
                        })}
                        {engines.apis.map((api) => (
                          <option key={api.name} value={`api:${api.name}`}>
                            {api.host} · {api.model}
                            {api.loopback ? "（本机）" : ""}
                          </option>
                        ))}
                      </select>
                    </div>
                  </div>
                );
              })}
            </div>
          </div>

          {usedEngines.length > 0 && (
            <div className="settings-group">
              <h3 className="settings-group-title">已选引擎与测试</h3>
              <div className="settings-card">
                {usedEngines.map((engine) => {
                  const testingThis = reflect.testingEngine?.name === engine.name;
                  const anotherTesting =
                    reflect.testingEngine !== null && reflect.testingEngine.name !== engine.name;
                  const rawTestRec = reflect.testResults[engine.name];
                  const currentSnapshot = snapshotReflectEngine(engine);
                  const testRec =
                    rawTestRec &&
                    rawTestRec.engineId === engine.engineId &&
                    (rawTestRec.outcome.kind === "stale" ||
                      (rawTestRec.snapshot !== null &&
                        isReflectEngineSnapshotEqual(rawTestRec.snapshot, currentSnapshot)))
                      ? rawTestRec
                      : null;

                  if (engine.kind === "local_agent") {
                    const currentModel = engine.model ?? "";
                    const draftModel = modelDrafts[engine.agentKind] ?? currentModel;
                    const modelDirty = draftModel.trim() !== currentModel;
                    const modelErr = modelErrors[engine.agentKind];

                    return (
                      <div key={engine.name} className="reflect-engine-block">
                        <div className="settings-row">
                          <div className="settings-row-main">
                            <p className="settings-row-title">
                              {reflectLocalAgentLabel(engine.agentKind)}
                              <span className="muted settings-inline-meta bidi-isolate">
                                {formatReflectModelName(engine.model)}
                              </span>
                            </p>
                            <p className="muted">
                              测试会运行本机程序{" "}
                              <span className="mono bidi-isolate">{engine.program}</span>
                              ，只发写死的样例，不发你的对话。
                            </p>
                          </div>
                          <div className="settings-row-actions">
                            {testingThis ? (
                              <>
                                <span className="muted">正在测试…</span>
                                <button
                                  type="button"
                                  className="btn"
                                  disabled={reflect.cancellingTest}
                                  onClick={() => void reflect.cancelEngineTest()}
                                >
                                  {reflect.cancellingTest ? "正在取消…" : "取消测试"}
                                </button>
                              </>
                            ) : (
                              <button
                                type="button"
                                className="btn"
                                disabled={
                                  busy ||
                                  anotherTesting ||
                                  reflect.cancellingTest ||
                                  !engine.executable
                                }
                                onClick={() =>
                                  void reflect.runEngineTest(engine.name, engine.engineId)
                                }
                              >
                                测试
                              </button>
                            )}
                          </div>
                        </div>

                        <div className="reflect-agent-model-row">
                          <label className="reflect-model-field">
                            <span className="settings-field-label">模型（选填）</span>
                            <input
                              type="text"
                              className="text-input"
                              placeholder="留空使用它自己的默认模型"
                              aria-label={`${reflectLocalAgentLabel(engine.agentKind)} 模型`}
                              value={draftModel}
                              autoComplete="off"
                              spellCheck={false}
                              disabled={busy || configBroken}
                              aria-invalid={Boolean(modelErr)}
                              onChange={(e) => {
                                const val = e.target.value;
                                setModelDrafts((prev) => ({ ...prev, [engine.agentKind]: val }));
                                if (modelErr) {
                                  setModelErrors((prev) => ({
                                    ...prev,
                                    [engine.agentKind]: undefined,
                                  }));
                                }
                              }}
                            />
                          </label>
                          <button
                            type="button"
                            className="btn"
                            disabled={busy || configBroken || !modelDirty}
                            onClick={() =>
                              void handleSaveAgentModel(engine.agentKind, engine.model)
                            }
                          >
                            保存模型
                          </button>
                        </div>

                        {modelErr && (
                          <p className="reflect-test-result settings-field-error" role="alert">
                            {modelErr}
                          </p>
                        )}

                        {testRec && (
                          <p
                            className={
                              testRec.outcome.kind === "ok"
                                ? "reflect-test-result reflect-test-ok"
                                : testRec.outcome.kind === "stale"
                                  ? "reflect-test-result settings-inline-warn"
                                  : "reflect-test-result settings-inline-bad"
                            }
                            role={testRec.outcome.kind === "error" ? "alert" : "status"}
                          >
                            <Icon
                              name={
                                testRec.outcome.kind === "ok"
                                  ? "checkmark_circle"
                                  : testRec.outcome.kind === "stale"
                                    ? "warning"
                                    : "error_circle"
                              }
                              size={16}
                              className={
                                testRec.outcome.kind === "ok"
                                  ? undefined
                                  : testRec.outcome.kind === "stale"
                                    ? "notice-icon-warn"
                                    : "notice-icon-bad"
                              }
                            />
                            <span>
                              {testRec.outcome.kind === "ok"
                                ? `测试成功，耗时 ${formatTestDuration(testRec.outcome.elapsedMs)}（返回 ${testRec.outcome.proposals} 条有效样例）`
                                : testRec.outcome.kind === "stale"
                                  ? testRec.outcome.message
                                  : `测试失败：${testRec.outcome.message}`}
                            </span>
                          </p>
                        )}
                      </div>
                    );
                  }

                  return (
                    <div key={engine.name} className="reflect-engine-block">
                      <div className="settings-row">
                        <div className="settings-row-main">
                          <p className="settings-row-title">
                            <span className="bidi-isolate">{engine.host}</span>
                            <span className="muted settings-inline-meta bidi-isolate">
                              {engine.model}
                              {engine.loopback ? " · 只在这台 Mac 上" : ""}
                            </span>
                          </p>
                          <p className="muted">
                            测试会连接 <span className="bidi-isolate">{engine.host}</span>
                            ，只发写死的样例，不发你的对话。
                          </p>
                        </div>
                        <div className="settings-row-actions">
                          {testingThis ? (
                            <>
                              <span className="muted">正在测试…</span>
                              <button
                                type="button"
                                className="btn"
                                disabled={reflect.cancellingTest}
                                onClick={() => void reflect.cancelEngineTest()}
                              >
                                {reflect.cancellingTest ? "正在取消…" : "取消测试"}
                              </button>
                            </>
                          ) : (
                            <button
                              type="button"
                              className="btn"
                              disabled={busy || anotherTesting || reflect.cancellingTest}
                              onClick={() =>
                                void reflect.runEngineTest(engine.name, engine.engineId)
                              }
                            >
                              测试
                            </button>
                          )}
                        </div>
                      </div>

                      {testRec && (
                        <p
                          className={
                            testRec.outcome.kind === "ok"
                              ? "reflect-test-result reflect-test-ok"
                              : testRec.outcome.kind === "stale"
                                ? "reflect-test-result settings-inline-warn"
                                : "reflect-test-result settings-inline-bad"
                          }
                          role={testRec.outcome.kind === "error" ? "alert" : "status"}
                        >
                          <Icon
                            name={
                              testRec.outcome.kind === "ok"
                                ? "checkmark_circle"
                                : testRec.outcome.kind === "stale"
                                  ? "warning"
                                  : "error_circle"
                            }
                            size={16}
                            className={
                              testRec.outcome.kind === "ok"
                                ? undefined
                                : testRec.outcome.kind === "stale"
                                  ? "notice-icon-warn"
                                  : "notice-icon-bad"
                            }
                          />
                          <span>
                            {testRec.outcome.kind === "ok"
                              ? `测试成功，耗时 ${formatTestDuration(testRec.outcome.elapsedMs)}（返回 ${testRec.outcome.proposals} 条有效样例）`
                              : testRec.outcome.kind === "stale"
                                ? testRec.outcome.message
                                : `测试失败：${testRec.outcome.message}`}
                          </span>
                        </p>
                      )}
                    </div>
                  );
                })}
              </div>
            </div>
          )}

          <div className="settings-group">
            <div className="settings-group-head-row">
              <h3 className="settings-group-title">自定义接口</h3>
              {engines.apis.length > 0 && (
                <button
                  type="button"
                  className="btn btn-subtle"
                  disabled={busy}
                  onClick={onOpenAddApi}
                >
                  添加…
                </button>
              )}
            </div>

            <div className="settings-card">
              {engines.apis.length === 0 ? (
                <div className="settings-row">
                  <Icon name="cloud" />
                  <div className="settings-row-main">
                    <p className="settings-row-title">OpenAI 兼容接口</p>
                    <p className="muted">
                      可填写在线服务，或本机的 Ollama、LM Studio。只保存配置，不会自动联网。
                    </p>
                  </div>
                  <button
                    type="button"
                    className="btn"
                    disabled={busy}
                    onClick={onOpenAddApi}
                  >
                    添加…
                  </button>
                </div>
              ) : (
                engines.apis.map((api) => (
                  <div key={api.name} className="settings-row">
                    <Icon name="cloud" />
                    <div className="settings-row-main">
                      <p className="settings-row-title">
                        <span className="bidi-isolate">{api.host}</span>
                        <span className="muted settings-inline-meta bidi-isolate">
                          {api.model}
                        </span>
                      </p>
                      <p className="muted">
                        {api.loopback ? "只在这台 Mac 上" : "在线接口"}
                        {api.json_schema ? " · 限定返回格式" : ""}
                      </p>
                      {api.key === "missing" && (
                        <p className="settings-inline-warn">
                          <Icon name="warning" size={16} className="notice-icon-warn" />
                          <span>密钥文件缺失，请编辑配置重新输入密钥</span>
                        </p>
                      )}
                      {api.key === "unsafe" && (
                        <p className="settings-inline-warn">
                          <Icon name="warning" size={16} className="notice-icon-warn" />
                          <span>密钥文件权限不安全，请检查文件权限或重新保存</span>
                        </p>
                      )}
                    </div>
                    <div className="settings-row-actions">
                      <button
                        type="button"
                        className="btn btn-subtle"
                        disabled={busy}
                        onClick={() => onOpenEditApi(api)}
                      >
                        编辑
                      </button>
                    </div>
                  </div>
                ))
              )}

              {engines.invalid_engines.map((inv) => (
                <div key={inv.name} className="settings-row">
                  <Icon name="warning" className="notice-icon-warn" />
                  <div className="settings-row-main">
                    <p className="settings-row-title bidi-isolate">{inv.name}</p>
                    <p className="muted">
                      配置无效：{translateReflectErrorCode(inv.reason, inv.reason_message)}
                    </p>
                  </div>
                </div>
              ))}
            </div>
          </div>
        </>
      ) : null}
    </div>
  );
}
