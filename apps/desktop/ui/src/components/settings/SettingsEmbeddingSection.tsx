import { useLayoutEffect, useRef } from "react";
import type {
  AppError,
  BuiltinModelView,
  EmbeddingCatalogView,
  EmbeddingConsentSummaryView,
  EmbeddingStatusView,
  ModelDownloadStatusView,
  RemoteProfileView,
} from "../../bindings";
import { formatLocalDateTime } from "../../utils/format";
import {
  extractEndpointHost,
  formatBytes,
  formatCount,
  isKeywordOnlyConfirmed,
  type EmbeddingRetryAction,
  type EmbeddingRuntimeSyncResult,
} from "../../utils/settingsFormat";
import { Icon } from "../Icon";

interface SettingsEmbeddingSectionProps {
  catalog: EmbeddingCatalogView | null;
  catalogLoading: boolean;
  catalogError: AppError | null;
  embeddingStatus: EmbeddingStatusView | null;
  embeddingStatusError: AppError | null;
  runtimeSync: EmbeddingRuntimeSyncResult;
  effectiveConsent: EmbeddingConsentSummaryView | null;
  consentError: AppError | null;
  consentUnknown: boolean;
  downloadStatus: ModelDownloadStatusView;
  busy: boolean;
  onDisableEmbedding(): void;
  onUseBuiltin(model: BuiltinModelView): void;
  onStartDownload(model: BuiltinModelView): void;
  onPauseDownload(): void;
  onOpenAddRemote(): void;
  onOpenEditRemote(remote: RemoteProfileView): void;
  onOpenSelectScope(remote: RemoteProfileView): void;
  onUseRemote(remote: RemoteProfileView): void;
  onRevokeConsent(): void;
  onRetrySyncAction(action: EmbeddingRetryAction): void;
  onRetry(): void;
}

function ProgressBar({ percent, label }: { percent: number; label: string }) {
  const fillRef = useRef<HTMLDivElement | null>(null);
  const clamped = Math.max(0, Math.min(100, Math.round(percent)));

  useLayoutEffect(() => {
    if (fillRef.current) {
      fillRef.current.style.width = `${clamped}%`;
    }
  }, [clamped]);

  return (
    <div
      className="settings-progress-track"
      role="progressbar"
      aria-label={label}
      aria-valuenow={clamped}
      aria-valuemin={0}
      aria-valuemax={100}
    >
      <div ref={fillRef} className="settings-progress-fill" />
    </div>
  );
}

function describeActiveWorkerProgress(
  status: EmbeddingStatusView | null,
  statusError: AppError | null,
  reloading: boolean,
): string {
  if (reloading) {
    return "正在读取计算进度…";
  }
  if (statusError !== null) {
    return "没有读到计算进度";
  }
  if (!status) {
    return "正在读取计算进度…";
  }
  const remaining = status.pending_memories + status.pending_events;
  const skippedPart =
    status.skipped_entities > 0 ? `，跳过 ${formatCount(status.skipped_entities)} 条` : "";

  switch (status.state.state) {
    case "idle":
      return `全部内容都已算完${skippedPart}`;
    case "computing":
    case "waiting":
      return `已算 ${formatCount(status.entities_stored)} 条，还剩 ${formatCount(remaining)} 条${skippedPart}`;
    case "paused": {
      const retryPart = status.state.retry_at_ms
        ? `，预计 ${formatLocalDateTime(status.state.retry_at_ms)} 重试`
        : "";
      const remPart = remaining > 0 ? `，还剩 ${formatCount(remaining)} 条` : "";
      return `已暂停（${status.state.reason_message}${retryPart}）${remPart}${skippedPart}`;
    }
    case "config_invalid":
      return `配置有误（${status.state.reason_message}）`;
    case "awaiting_consent":
      return "等待同意后开始发送";
    case "off":
      return "后台服务尚未加载该模型";
  }
}

function describeBuiltinModelSub(
  model: BuiltinModelView,
  status: EmbeddingStatusView | null,
  statusError: AppError | null,
  reloading: boolean,
): string {
  const sizeText = formatBytes(model.total_bytes);
  if (model.in_use) {
    return `在本机运行，${sizeText}，${describeActiveWorkerProgress(status, statusError, reloading)}`;
  }
  switch (model.state) {
    case "ready":
      return `在本机运行，${sizeText}，已下载`;
    case "incomplete":
      return `在本机运行，${sizeText}，还没下载完`;
    case "missing":
      return `在本机运行，${sizeText}，没有下载`;
  }
}

export function SettingsEmbeddingSection({
  catalog,
  catalogLoading,
  catalogError,
  embeddingStatus,
  embeddingStatusError,
  runtimeSync,
  effectiveConsent,
  consentError,
  consentUnknown,
  downloadStatus,
  busy,
  onDisableEmbedding,
  onUseBuiltin,
  onStartDownload,
  onPauseDownload,
  onOpenAddRemote,
  onOpenEditRemote,
  onOpenSelectScope,
  onUseRemote,
  onRevokeConsent,
  onRetrySyncAction,
  onRetry,
}: SettingsEmbeddingSectionProps) {
  const isAnyDownloading = downloadStatus.state === "downloading";
  const freshStatus = embeddingStatusError ? null : embeddingStatus;
  const isReloading = runtimeSync.kind === "loading";
  const isKeywordOnly = isKeywordOnlyConfirmed(catalog, freshStatus, embeddingStatusError);
  const hasInlineStatusRow =
    catalog !== null &&
    (catalog.models.some((m) => m.in_use) ||
      catalog.remotes.some((r) => r.in_use && r.consented));

  // §18.2 随时能撤销: show standalone revoke row whenever an active consent has no matching
  // row in the loaded profile list, OR when the profile list could not be read, OR when neither
  // consent source could be read. Never duplicate if a remote row already shows it.
  const consentMatchedInList =
    catalog !== null &&
    effectiveConsent !== null &&
    catalog.remotes.some((r) => r.consented && r.spec_id === effectiveConsent.spec_id);

  const showStandaloneConsent =
    (effectiveConsent !== null && !consentMatchedInList) ||
    consentUnknown;

  const renderRuntimeSyncBanner = () => {
    if (runtimeSync.kind === "loading") {
      return (
        <div className="settings-info-note" role="status">
          <Icon name="info" />
          <p className="muted">正在读取后台运行状态…</p>
        </div>
      );
    }
    if (runtimeSync.kind === "remote_spec_unknown") {
      return (
        <div className="settings-warn-box" role="alert">
          <Icon name="warning" />
          <div className="settings-row-main">
            <p className="settings-row-title">{runtimeSync.title}</p>
            <p>{runtimeSync.detail}</p>
          </div>
          <button type="button" className="btn" disabled={busy} onClick={onRetry}>
            刷新
          </button>
        </div>
      );
    }
    if (runtimeSync.kind === "mismatch") {
      return (
        <div className="settings-warn-box" role="alert">
          <Icon name="warning" />
          <div className="settings-row-main">
            <p className="settings-row-title">{runtimeSync.title}</p>
            <p className="bidi-isolate">{runtimeSync.detail}</p>
          </div>
          {runtimeSync.retryAction && (
            <button
              type="button"
              className="btn"
              disabled={busy}
              onClick={() => onRetrySyncAction(runtimeSync.retryAction!)}
            >
              {runtimeSync.retryLabel}
            </button>
          )}
        </div>
      );
    }
    if (runtimeSync.kind === "status_unknown" && !hasInlineStatusRow) {
      return (
        <div className="settings-warn-box" role="alert">
          <Icon name="warning" />
          <div className="settings-row-main">
            <p className="settings-row-title">没有读到计算进度</p>
            <p>{runtimeSync.message}</p>
          </div>
          {!catalog ? (
            <button type="button" className="btn" disabled={busy} onClick={onDisableEmbedding}>
              停用向量
            </button>
          ) : (
            <button type="button" className="btn" disabled={busy} onClick={onRetry}>
              重试
            </button>
          )}
        </div>
      );
    }
    return null;
  };

  const renderStandaloneConsentRow = () => {
    if (!showStandaloneConsent) {
      return null;
    }
    if (effectiveConsent) {
      const host = extractEndpointHost(effectiveConsent.endpoint);
      return (
        <div className="settings-row">
          <Icon name="warning" className="notice-icon-warn" />
          <div className="settings-row-main">
            <p className="settings-row-title">
              仍然同意向 <span className="bidi-isolate">{host}</span> 发送
            </p>
            <p className="muted">
              模型 <span className="bidi-isolate">{effectiveConsent.model}</span>，
              {formatCount(effectiveConsent.allowed_project_count)} 个项目（
              {effectiveConsent.include_events ? "含对话" : "只发记忆"}）
              {catalog !== null ? "；在当前配置列表里找不到对应项" : ""}
            </p>
          </div>
          <div className="settings-row-actions">
            <button
              type="button"
              className="btn"
              disabled={busy}
              onClick={onRevokeConsent}
            >
              撤销同意
            </button>
          </div>
        </div>
      );
    }
    return (
      <div className="settings-row">
        <Icon name="warning" className="notice-icon-warn" />
        <div className="settings-row-main">
          <p className="settings-row-title">外发同意状态：没有读到</p>
          <p className="muted">
            {consentError?.message ?? "无法确认当前是否仍有外发同意。"}
            如果不确定，可以直接撤销。
          </p>
        </div>
        <div className="settings-row-actions">
          <button
            type="button"
            className="btn"
            disabled={busy}
            onClick={onRevokeConsent}
          >
            撤销同意
          </button>
        </div>
      </div>
    );
  };

  const catalogUnavailable = !catalog && catalogError !== null;

  return (
    <div className="settings-section-stack">
      <div className="settings-section-head">
        <h2 className="settings-title">语义搜索</h2>
        <p className="muted">用词不一样时，也能找到意思相近的记忆和对话。</p>
      </div>

      {renderRuntimeSyncBanner()}

      {catalogUnavailable ? (
        <>
          <div className="settings-card">
            <div className="settings-row">
              <Icon name="warning" className="notice-icon-warn" />
              <div className="settings-row-main">
                <p className="settings-row-title">
                  {catalogError.kind === "route_not_found"
                    ? "当前安装的 silt 版本较旧"
                    : "没有读到语义搜索配置"}
                </p>
                <p className="muted">
                  {catalogError.kind === "route_not_found"
                    ? "请先在终端运行 silt setup 更新 silt，即可在这里管理语义搜索。其他设置分区仍可正常使用。"
                    : catalogError.message}
                </p>
              </div>
              <div className="settings-row-actions">
                {runtimeSync.kind !== "mismatch" && runtimeSync.kind !== "status_unknown" && (
                  <button
                    type="button"
                    className="btn btn-subtle"
                    disabled={busy}
                    onClick={onDisableEmbedding}
                  >
                    停用向量
                  </button>
                )}
                <button
                  type="button"
                  className="btn"
                  disabled={catalogLoading}
                  onClick={onRetry}
                >
                  {catalogError.kind === "route_not_found" ? "重新检查" : "重试"}
                </button>
              </div>
            </div>
          </div>

          {showStandaloneConsent && (
            <div className="settings-group">
              <h3 className="settings-group-title">发到网上算</h3>
              <div className="settings-card">{renderStandaloneConsentRow()}</div>
            </div>
          )}
        </>
      ) : catalogLoading && !catalog ? (
        <div className="settings-card">
          <div className="settings-row">
            <p className="muted">正在读取语义搜索配置…</p>
          </div>
        </div>
      ) : catalog ? (
        <>
          {catalog.config.state === "unreadable" && (
            <div className="settings-warn-box" role="alert">
              <Icon name="warning" />
              <div className="settings-row-main">
                <p className="settings-row-title">无法读取配置文件</p>
                <p>
                  {catalog.config.reason_message ??
                    "无法读取 config.toml，无法确认向量搜索当前配置状态。"}
                </p>
              </div>
            </div>
          )}

          {catalog.config.state === "invalid" && (
            <div className="settings-warn-box" role="alert">
              <Icon name="warning" />
              <div className="settings-row-main">
                <p className="settings-row-title">向量配置有误</p>
                <p>
                  {catalog.config.reason_message ??
                    "配置文件无法解析，请检查 config.toml 或改回只用关键词。"}
                </p>
              </div>
            </div>
          )}

          {catalogError && (
            <div className="settings-warn-box" role="alert">
              <Icon name="warning" />
              <div className="settings-row-main">
                <p className="settings-row-title">刷新配置失败</p>
                <p>{catalogError.message}</p>
              </div>
              <button type="button" className="btn" onClick={onRetry}>
                重试
              </button>
            </div>
          )}

          <div className="settings-group">
            <h3 className="settings-group-title">在这台 Mac 上算</h3>
            <div className="settings-card">
              <div className="settings-model-wrap">
                <div className="settings-row">
                  <button
                    type="button"
                    className="settings-radio-row-btn"
                    aria-pressed={isKeywordOnly}
                    disabled={busy}
                    onClick={onDisableEmbedding}
                  >
                    <span className="settings-radio-dot" aria-hidden="true" />
                    <span className="settings-row-main">
                      <span className="settings-row-title">只用关键词</span>
                      <span className="muted">不加载模型，也不联网</span>
                    </span>
                  </button>
                </div>
              </div>

              {catalog.models.map((model) => {
                const downloadingThis =
                  downloadStatus.state === "downloading" && downloadStatus.model === model.name;
                const failedThis =
                  downloadStatus.state === "failed" && downloadStatus.model === model.name;

                const doneBytes = downloadingThis
                  ? downloadStatus.downloaded_bytes
                  : model.downloaded_bytes;
                const totalBytes = downloadingThis ? downloadStatus.total_bytes : model.total_bytes;
                const pct = totalBytes > 0 ? Math.min(100, (doneBytes / totalBytes) * 100) : 0;
                const verifying = downloadingThis && totalBytes > 0 && doneBytes >= totalBytes;

                const showProgress = downloadingThis || model.state === "incomplete";

                return (
                  <div key={model.name} className="settings-model-wrap">
                    <div className="settings-row">
                      <button
                        type="button"
                        className="settings-radio-row-btn"
                        aria-pressed={model.in_use && runtimeSync.kind === "matched"}
                        disabled={busy}
                        onClick={() => onUseBuiltin(model)}
                      >
                        <span className="settings-radio-dot" aria-hidden="true" />
                        <span className="settings-row-main">
                          <span className="settings-row-title bidi-isolate">{model.name}</span>
                          <span className="muted">
                            {describeBuiltinModelSub(
                              model,
                              freshStatus,
                              embeddingStatusError,
                              isReloading,
                            )}
                          </span>
                        </span>
                      </button>

                      {downloadingThis ? (
                        <button
                          type="button"
                          className="btn settings-model-action"
                          disabled={busy}
                          onClick={onPauseDownload}
                        >
                          暂停
                        </button>
                      ) : model.state !== "ready" ? (
                        <button
                          type="button"
                          className="btn settings-model-action"
                          disabled={busy || isAnyDownloading}
                          onClick={() => onStartDownload(model)}
                        >
                          <Icon name="arrow_download" size={16} />
                          <span>{model.state === "incomplete" ? "继续下载" : "下载"}</span>
                        </button>
                      ) : null}
                    </div>

                    {showProgress && (
                      <div className="settings-progress-area">
                        <ProgressBar percent={pct} label={`${model.name} 下载进度`} />
                        <p className="muted">
                          {verifying
                            ? `正在核对（${formatBytes(doneBytes)} / ${formatBytes(totalBytes)}）`
                            : downloadingThis
                              ? `正在下载，${formatBytes(doneBytes)} / ${formatBytes(totalBytes)}`
                              : `已暂停，${formatBytes(doneBytes)} / ${formatBytes(totalBytes)}，可以接着下`}
                        </p>
                      </div>
                    )}

                    {failedThis && (
                      <div className="settings-progress-area" role="alert">
                        <p className="settings-inline-bad">
                          <Icon name="error_circle" size={16} className="notice-icon-bad" />
                          <span>下载失败：{downloadStatus.message}</span>
                        </p>
                      </div>
                    )}
                  </div>
                );
              })}
            </div>
          </div>

          <div className="settings-group">
            <div className="settings-group-head-row">
              <h3 className="settings-group-title">发到网上算</h3>
              {catalog.remotes.length > 0 && (
                <button
                  type="button"
                  className="btn btn-subtle"
                  disabled={busy}
                  onClick={onOpenAddRemote}
                >
                  添加…
                </button>
              )}
            </div>

            <div className="settings-card">
              {catalog.remotes.length === 0 ? (
                <div className="settings-row">
                  <Icon name="cloud" />
                  <div className="settings-row-main">
                    <p className="settings-row-title">在线供应商</p>
                    <p className="muted">
                      {runtimeSync.kind === "matched"
                        ? "没有配置，不会发出任何内容"
                        : "没有配置在线供应商"}
                    </p>
                  </div>
                  <button
                    type="button"
                    className="btn"
                    disabled={busy}
                    onClick={onOpenAddRemote}
                  >
                    添加…
                  </button>
                </div>
              ) : (
                catalog.remotes.map((remote) => {
                  const activeRemoteStats =
                    remote.in_use &&
                    remote.consented &&
                    runtimeSync.kind === "matched" &&
                    freshStatus?.remote !== null &&
                    freshStatus?.remote !== undefined &&
                    freshStatus.remote.spec_id === remote.spec_id
                      ? freshStatus.remote
                      : null;
                  const runtimeOnThisSpec =
                    freshStatus?.remote !== null &&
                    freshStatus?.remote !== undefined &&
                    freshStatus.remote.spec_id !== null &&
                    freshStatus.remote.spec_id === remote.spec_id;
                  // Another name for the same spec: consent and runtime are shared between them.
                  const selectedTwin = remote.in_use
                    ? null
                    : (catalog.remotes.find((r) => r.in_use && r.spec_id === remote.spec_id) ??
                      null);
                  const runtimeStillRunningThis =
                    !remote.in_use && selectedTwin === null && runtimeOnThisSpec;
                  const withheldTotal = activeRemoteStats
                    ? activeRemoteStats.withheld_unapproved + activeRemoteStats.withheld_secret
                    : 0;
                  const consentProjectsCount =
                    effectiveConsent && effectiveConsent.spec_id === remote.spec_id
                      ? effectiveConsent.allowed_project_count
                      : null;

                  return (
                    <div key={remote.profile} className="settings-row">
                      <Icon name="cloud" />
                      <div className="settings-row-main">
                        <p className="settings-row-title">
                          <span className="bidi-isolate">{remote.host}</span>
                          <span className="muted settings-inline-meta bidi-isolate">
                            {remote.profile} · {remote.model}（{remote.dimensions} 维）
                          </span>
                        </p>

                        {remote.in_use && consentUnknown ? (
                          <p className="settings-inline-warn">
                            <Icon name="warning" size={16} className="notice-icon-warn" />
                            <span>已选用，但没有读到现有的外发同意</span>
                          </p>
                        ) : remote.in_use && !remote.consented ? (
                          <p className="settings-inline-warn">
                            <Icon name="warning" size={16} className="notice-icon-warn" />
                            <span>
                              {runtimeSync.kind === "matched"
                                ? "已选用，但还没有同意发送，现在不会发出任何内容"
                                : runtimeOnThisSpec && freshStatus?.remote?.consented
                                  ? "已选用，但没有相符的外发同意；后台服务的状态还没有跟上，没能确认已停止发送"
                                  : "已选用，但还没有同意发送"}
                            </span>
                          </p>
                        ) : remote.in_use && runtimeSync.kind === "remote_spec_unknown" ? (
                          <p className="settings-inline-warn">
                            <Icon name="warning" size={16} className="notice-icon-warn" />
                            <span>已选用，但没能确认后台在用哪一份</span>
                          </p>
                        ) : remote.in_use && runtimeSync.kind === "mismatch" ? (
                          <p className="settings-inline-warn">
                            <Icon name="warning" size={16} className="notice-icon-warn" />
                            <span>
                              {freshStatus?.remote?.spec_id === remote.spec_id &&
                              (freshStatus.state.state === "awaiting_consent" ||
                                !freshStatus.remote.consented)
                                ? "配置选着它且已有同意，但后台服务仍在等待同意"
                                : "配置选着它，但后台服务现在没有在用"}
                            </span>
                          </p>
                        ) : remote.in_use ? (
                          <>
                            <p className="muted">
                              {runtimeSync.kind === "matched" ? "正在使用" : "已选用"}，内容会发到{" "}
                              <span className="bidi-isolate">{remote.host}</span> ·{" "}
                              {describeActiveWorkerProgress(
                                freshStatus,
                                embeddingStatusError,
                                isReloading,
                              )}
                            </p>
                            {activeRemoteStats && (
                              <p className="muted">
                                已发出 {formatCount(activeRemoteStats.requests_sent)} 次请求，约{" "}
                                {formatCount(activeRemoteStats.chars_sent)} 字；
                                {withheldTotal > 0
                                  ? `${formatCount(withheldTotal)} 条没有发（待审 ${formatCount(activeRemoteStats.withheld_unapproved)}，含敏感信息 ${formatCount(activeRemoteStats.withheld_secret)}）`
                                  : "0 条没有发"}
                              </p>
                            )}
                          </>
                        ) : runtimeStillRunningThis ? (
                          <p className="settings-inline-warn">
                            <Icon name="warning" size={16} className="notice-icon-warn" />
                            <span>
                              {catalog.config.state === "off" || catalog.config.state === "absent"
                                ? "配置已停用，但后台服务仍在运行这个供应商"
                                : "配置没有选用它，但后台服务仍在运行这个供应商"}
                            </span>
                          </p>
                        ) : selectedTwin ? (
                          <p className="muted">
                            和已选用的「
                            <span className="bidi-isolate">{selectedTwin.profile}</span>
                            」是同一份配置，外发同意也是同一份
                          </p>
                        ) : consentUnknown ? (
                          <p className="muted">已保存配置，没有读到现有的外发同意</p>
                        ) : remote.consented ? (
                          <p className="muted">
                            已同意发送
                            {consentProjectsCount !== null
                              ? ` ${formatCount(consentProjectsCount)} 个项目`
                              : ""}
                            ，还没有启用
                          </p>
                        ) : (
                          <p className="muted">已保存配置，还没有同意发送</p>
                        )}

                        {remote.key === "missing" && (
                          <p className="settings-inline-warn">
                            <Icon name="warning" size={16} className="notice-icon-warn" />
                            <span>密钥文件缺失，请编辑配置重新输入密钥</span>
                          </p>
                        )}
                        {remote.key === "unsafe" && (
                          <p className="settings-inline-warn">
                            <Icon name="warning" size={16} className="notice-icon-warn" />
                            <span>密钥文件权限不安全，请检查文件权限或重新保存</span>
                          </p>
                        )}
                      </div>

                      <div className="settings-row-actions">
                        {!remote.in_use && (
                          <button
                            type="button"
                            className="btn btn-subtle"
                            disabled={busy}
                            onClick={() => onOpenEditRemote(remote)}
                          >
                            编辑
                          </button>
                        )}

                        {consentUnknown ? null : remote.in_use && !remote.consented ? (
                          <button
                            type="button"
                            className="btn"
                            disabled={busy}
                            onClick={() => onOpenSelectScope(remote)}
                          >
                            选择发什么…
                          </button>
                        ) : remote.in_use ? (
                          <>
                            <span className="settings-active-tag">
                              {runtimeSync.kind === "matched" ? "使用中" : "已选用"}
                            </span>
                            <button
                              type="button"
                              className="btn btn-subtle"
                              disabled={busy}
                              onClick={onRevokeConsent}
                            >
                              撤销同意
                            </button>
                          </>
                        ) : remote.consented ? (
                          <>
                            <button
                              type="button"
                              className="btn btn-subtle"
                              disabled={busy}
                              onClick={onRevokeConsent}
                            >
                              撤销同意
                            </button>
                            <button
                              type="button"
                              className="btn"
                              disabled={busy}
                              onClick={() => onUseRemote(remote)}
                            >
                              改用它
                            </button>
                          </>
                        ) : (
                          <button
                            type="button"
                            className="btn"
                            disabled={busy}
                            onClick={() => onOpenSelectScope(remote)}
                          >
                            选择发什么…
                          </button>
                        )}
                      </div>
                    </div>
                  );
                })
              )}

              {renderStandaloneConsentRow()}

              {catalog.invalid_profiles.map((inv) => (
                <div key={inv.name} className="settings-row">
                  <Icon name="warning" className="notice-icon-warn" />
                  <div className="settings-row-main">
                    <p className="settings-row-title bidi-isolate">{inv.name}</p>
                    <p className="muted">配置无效：{inv.reason_message}</p>
                  </div>
                </div>
              ))}
            </div>

            <p className="muted settings-note">
              用在线供应商时，客户端里的搜索只用关键词，你在这里输入的文字不会发出。
            </p>
          </div>
        </>
      ) : null}
    </div>
  );
}
