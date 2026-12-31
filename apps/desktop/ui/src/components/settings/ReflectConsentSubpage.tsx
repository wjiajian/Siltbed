import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import type { DesktopTransport } from "../../api/types";
import type {
  AppError,
  EmbeddingProjectItemView,
  GrantReflectConsentInput,
  ReflectConsentPreviewView,
  ReflectEnginesView,
  ReflectSourceProviderView,
} from "../../bindings";
import type { GrantReflectConsentOutcome } from "../../hooks/useReflectData";
import { isConnectionOrProtocolError, toReadError } from "../../utils/error";
import {
  formatReflectModelName,
  getConfiguredSourceEngineName,
  REFLECT_SOURCE_ORDER,
  reflectSourceLabel,
  resolveReflectEngineByName,
} from "../../utils/reflectFormat";
import type { ReflectSubpageState } from "../../utils/settingsDraft";
import { expandSelectedProjectIds, formatCount } from "../../utils/settingsFormat";
import { Icon } from "../Icon";

type ConsentSubpageState = Extract<ReflectSubpageState, { kind: "consent" }>;

interface ReflectConsentSubpageProps {
  transport: DesktopTransport;
  state: ConsentSubpageState;
  engines: ReflectEnginesView | null;
  busy: boolean;
  presenceGated: boolean;
  presenceBusy: boolean;
  presenceGateError: string | null;
  maskEpoch: number;
  contentVersion?: number;
  onStateChange(next: ConsentSubpageState): void;
  onGrantConsent(input: GrantReflectConsentInput): Promise<GrantReflectConsentOutcome>;
  onClose(): void;
  onVerifyPresence(): void;
  onConnectionIssue(err: AppError): void;
}

function blockReasonText(reason: "no_egress" | "unsorted"): string {
  return reason === "unsorted"
    ? "不知道属于哪个项目，一律不整理"
    : "已标记禁止外发，不能选择";
}

export function ReflectConsentSubpage({
  transport,
  state,
  engines,
  busy,
  presenceGated,
  presenceBusy,
  presenceGateError,
  maskEpoch,
  contentVersion = 0,
  onStateChange,
  onGrantConsent,
  onClose,
  onVerifyPresence,
  onConnectionIssue,
}: ReflectConsentSubpageProps) {
  const [projects, setProjects] = useState<EmbeddingProjectItemView[] | null>(null);
  const [projectsLoading, setProjectsLoading] = useState<boolean>(false);
  const [projectsError, setProjectsError] = useState<AppError | null>(null);

  const [preview, setPreview] = useState<ReflectConsentPreviewView | null>(null);
  const [previewKeyLoaded, setPreviewKeyLoaded] = useState<string | null>(null);
  const [previewLoading, setPreviewLoading] = useState<boolean>(false);
  const [previewError, setPreviewError] = useState<AppError | null>(null);
  const [acknowledged, setAcknowledged] = useState<boolean>(false);

  const projectsSeqRef = useRef<number>(0);
  const previewSeqRef = useRef<number>(0);
  const maskEpochRef = useRef<number>(maskEpoch);
  const contentVersionRef = useRef<number>(contentVersion);
  const lastContentVersionRef = useRef<number>(contentVersion);
  const presenceGatedRef = useRef<boolean>(presenceGated);
  const stateRef = useRef<ConsentSubpageState>(state);
  const mountedRef = useRef<boolean>(true);

  useLayoutEffect(() => {
    maskEpochRef.current = maskEpoch;
    contentVersionRef.current = contentVersion;
    presenceGatedRef.current = presenceGated;
    stateRef.current = state;
  }, [contentVersion, maskEpoch, presenceGated, state]);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  // Active configured sources to include in consent preview & grant.
  const activeProviders: ReflectSourceProviderView[] = useMemo(() => {
    if (!engines) return [];
    return REFLECT_SOURCE_ORDER.filter((p) => {
      const name = getConfiguredSourceEngineName(engines, p);
      return resolveReflectEngineByName(engines, name) !== null;
    });
  }, [engines]);

  const activeEngineSignature = useMemo(() => {
    if (!engines) return "";
    return activeProviders
      .map((p) => {
        const name = getConfiguredSourceEngineName(engines, p);
        const resolved = resolveReflectEngineByName(engines, name);
        return `${p}:${resolved?.engineId ?? ""}`;
      })
      .join(",");
  }, [activeProviders, engines]);

  const fetchProjects = useCallback(async () => {
    if (presenceGatedRef.current) return;
    const seq = ++projectsSeqRef.current;
    const epochAtStart = maskEpochRef.current;
    const contentVerAtStart = contentVersionRef.current;
    setProjectsLoading(true);
    setProjectsError(null);
    try {
      const resp = await transport.embeddingProjects();
      if (
        !mountedRef.current ||
        seq !== projectsSeqRef.current ||
        epochAtStart !== maskEpochRef.current ||
        contentVerAtStart !== contentVersionRef.current ||
        presenceGatedRef.current
      ) {
        return;
      }
      setProjects(resp.projects);

      // Prune any deleted or newly blocked projects from the selection.
      const cur = stateRef.current;
      const selectableIds = new Set(
        resp.projects.filter((p) => p.blocked === null).map((p) => p.project_id),
      );
      const pruned = cur.selectedCanonicalIds.filter((id) => selectableIds.has(id));
      if (pruned.length !== cur.selectedCanonicalIds.length) {
        onStateChange({
          ...cur,
          step: cur.step === 2 && pruned.length === 0 ? 1 : cur.step,
          selectedCanonicalIds: pruned,
        });
      }
    } catch (rawErr) {
      if (
        !mountedRef.current ||
        seq !== projectsSeqRef.current ||
        epochAtStart !== maskEpochRef.current ||
        contentVerAtStart !== contentVersionRef.current ||
        presenceGatedRef.current
      ) {
        return;
      }
      const err = toReadError(rawErr);
      if (err.kind === "presence_required") {
        setProjects(null);
        return;
      }
      setProjectsError(err);
      if (isConnectionOrProtocolError(err)) {
        onConnectionIssue(err);
      }
    } finally {
      if (
        mountedRef.current &&
        seq === projectsSeqRef.current &&
        epochAtStart === maskEpochRef.current &&
        contentVerAtStart === contentVersionRef.current
      ) {
        setProjectsLoading(false);
      }
    }
  }, [onConnectionIssue, onStateChange, transport]);

  // Discard cached project names & preview whenever a hard delete settles (§20.3).
  useEffect(() => {
    if (contentVersion === lastContentVersionRef.current) return;
    lastContentVersionRef.current = contentVersion;
    projectsSeqRef.current += 1;
    previewSeqRef.current += 1;
    let cancelled = false;
    void Promise.resolve().then(() => {
      if (cancelled) return;
      setProjects(null);
      setProjectsError(null);
      setProjectsLoading(false);
      setPreview(null);
      setPreviewKeyLoaded(null);
      setPreviewError(null);
      setPreviewLoading(false);
      setAcknowledged(false);
    });
    return () => {
      cancelled = true;
    };
  }, [contentVersion]);

  useEffect(() => {
    if (presenceGated || projects !== null || projectsLoading || projectsError) {
      return;
    }
    let cancelled = false;
    void Promise.resolve().then(() => {
      if (!cancelled) {
        void fetchProjects();
      }
    });
    return () => {
      cancelled = true;
    };
  }, [fetchProjects, presenceGated, projects, projectsError, projectsLoading]);

  const expandedProjectIds = useMemo(() => {
    if (!projects) return [];
    return expandSelectedProjectIds(projects, state.selectedCanonicalIds);
  }, [projects, state.selectedCanonicalIds]);

  const expectedPreviewKey = useMemo(() => {
    if (state.step !== 2 || expandedProjectIds.length === 0) {
      return null;
    }
    return JSON.stringify({
      sources: activeEngineSignature,
      projectIds: expandedProjectIds,
      includeBacklog: state.includeBacklog,
    });
  }, [activeEngineSignature, expandedProjectIds, state.includeBacklog, state.step]);

  const fetchPreview = useCallback(async () => {
    if (
      stateRef.current.step !== 2 ||
      presenceGatedRef.current ||
      !expectedPreviewKey ||
      expandedProjectIds.length === 0
    ) {
      return;
    }
    const seq = ++previewSeqRef.current;
    const epochAtStart = maskEpochRef.current;
    const contentVerAtStart = contentVersionRef.current;
    const keyAtStart = expectedPreviewKey;
    setPreviewLoading(true);
    setPreviewError(null);
    setPreview(null);
    setPreviewKeyLoaded(null);
    setAcknowledged(false);
    try {
      const resp = await transport.reflectConsentPreview({
        sources: activeProviders.length > 0 ? activeProviders : null,
        project_ids: expandedProjectIds,
        include_backlog: stateRef.current.includeBacklog,
      });
      if (
        !mountedRef.current ||
        seq !== previewSeqRef.current ||
        epochAtStart !== maskEpochRef.current ||
        contentVerAtStart !== contentVersionRef.current ||
        presenceGatedRef.current
      ) {
        return;
      }
      setPreview(resp);
      setPreviewKeyLoaded(keyAtStart);
    } catch (rawErr) {
      if (
        !mountedRef.current ||
        seq !== previewSeqRef.current ||
        epochAtStart !== maskEpochRef.current ||
        contentVerAtStart !== contentVersionRef.current ||
        presenceGatedRef.current
      ) {
        return;
      }
      const err = toReadError(rawErr);
      if (err.kind === "presence_required") {
        setPreview(null);
        setPreviewKeyLoaded(null);
        return;
      }
      setPreviewError(err);
      if (isConnectionOrProtocolError(err)) {
        onConnectionIssue(err);
      }
    } finally {
      if (
        mountedRef.current &&
        seq === previewSeqRef.current &&
        epochAtStart === maskEpochRef.current &&
        contentVerAtStart === contentVersionRef.current
      ) {
        setPreviewLoading(false);
      }
    }
  }, [activeProviders, expandedProjectIds, expectedPreviewKey, onConnectionIssue, transport]);

  useEffect(() => {
    if (state.step !== 2 || presenceGated || !expectedPreviewKey) {
      return;
    }
    let cancelled = false;
    void Promise.resolve().then(() => {
      if (!cancelled) {
        void fetchPreview();
      }
    });
    return () => {
      cancelled = true;
    };
  }, [expectedPreviewKey, fetchPreview, presenceGated, state.step]);

  const handleToggleProject = (projectId: string) => {
    if (busy) return;
    const exists = state.selectedCanonicalIds.includes(projectId);
    const nextIds = exists
      ? state.selectedCanonicalIds.filter((id) => id !== projectId)
      : [...state.selectedCanonicalIds, projectId];
    onStateChange({ ...state, selectedCanonicalIds: nextIds });
  };

  const previewReady =
    state.step === 2 &&
    preview !== null &&
    previewKeyLoaded === expectedPreviewKey &&
    !previewLoading &&
    !previewError &&
    preview.sources.length > 0 &&
    preview.projects.length > 0;

  const canSubmit = previewReady && acknowledged && !busy;

  const handleAgree = async () => {
    if (!canSubmit || !preview) return;
    const res = await onGrantConsent({
      sources: preview.sources.map((s) => ({
        provider: s.provider,
        engine_id: s.engine_id,
      })),
      project_ids: expandedProjectIds,
      include_backlog: preview.include_backlog,
      expected_consent_revision: preview.consent_revision,
    });
    if (res.ok) {
      onClose();
    } else if (
      res.error &&
      (res.error.code === "settings_changed" ||
        res.error.code === "config_changed" ||
        res.error.code === "reflect_engine_mismatch")
    ) {
      setAcknowledged(false);
      void fetchPreview();
    }
  };

  const renderPresenceGateInSubpage = () => (
    <div className="settings-card">
      <div className="settings-row">
        <Icon name="shield_lock" />
        <div className="settings-row-main">
          <p className="settings-row-title">需要先验证身份才能读取项目名称</p>
          <p className="muted">
            已开启「看正文前先验证」，完成系统身份验证后会在这里显示可选择的项目。
          </p>
          {presenceGateError && (
            <p className="settings-inline-bad" role="alert">
              {presenceGateError}
            </p>
          )}
        </div>
        <button
          type="button"
          className="btn btn-primary"
          disabled={presenceBusy}
          onClick={onVerifyPresence}
        >
          {presenceBusy ? "正在验证…" : "验证后查看"}
        </button>
      </div>
    </div>
  );

  const title =
    state.mode === "edit_scope"
      ? "修改整理范围"
      : state.mode === "reconsent"
        ? "重新确认同意"
        : "选择整理什么";

  const anyHiddenProjectChars = Boolean(
    preview &&
      (preview.projects.some((p) => p.hidden_chars) ||
        preview.additional_party_projects.some((p) => p.hidden_chars)),
  );

  return (
    <div className="settings-section-stack">
      <div className="settings-wizard-head">
        <button
          type="button"
          className="btn btn-subtle settings-wizard-back"
          disabled={busy}
          onClick={onClose}
        >
          <Icon name="arrow_left" size={16} />
          <span>后台整理</span>
        </button>
        <h2 className="settings-title">{title}</h2>
      </div>

      <ol className="settings-stepper" aria-label="同意步骤">
        {[
          { num: 1, label: "选择项目与范围" },
          { num: 2, label: "确认并同意" },
        ].map((st) => {
          const active = state.step === st.num;
          const reached = state.step >= st.num;
          return (
            <li
              key={st.num}
              className={active ? "settings-step settings-step-active" : "settings-step"}
              aria-current={active ? "step" : undefined}
            >
              <span
                className={
                  reached
                    ? "settings-step-circle settings-step-circle-reached"
                    : "settings-step-circle"
                }
                aria-hidden="true"
              >
                {st.num}
              </span>
              <span>{st.label}</span>
            </li>
          );
        })}
      </ol>

      {presenceGated ? (
        renderPresenceGateInSubpage()
      ) : state.step === 1 ? (
        projectsError?.kind === "route_not_found" ? (
          <div className="settings-card">
            <div className="settings-row">
              <Icon name="warning" className="notice-icon-warn" />
              <div className="settings-row-main">
                <p className="settings-row-title">当前后台服务缺少项目列表接口</p>
                <p className="muted">请先在终端运行 silt setup 更新 silt。</p>
              </div>
              <button type="button" className="btn" onClick={() => void fetchProjects()}>
                重试
              </button>
            </div>
          </div>
        ) : projectsError ? (
          <div className="settings-card">
            <div className="settings-row">
              <Icon name="warning" className="notice-icon-warn" />
              <div className="settings-row-main">
                <p className="settings-row-title">没有读到项目列表</p>
                <p className="muted">{projectsError.message}</p>
              </div>
              <button type="button" className="btn" onClick={() => void fetchProjects()}>
                重试
              </button>
            </div>
          </div>
        ) : projectsLoading || projects === null ? (
          <div className="settings-card">
            <div className="settings-row">
              <p className="muted">正在读取项目列表…</p>
            </div>
          </div>
        ) : (
          <>
            <div className="settings-group">
              <h3 className="settings-group-title">整理哪些项目</h3>
              <div className="settings-card">
                {projects.length === 0 ? (
                  <div className="settings-row">
                    <p className="muted">目前没有可选择的项目。</p>
                  </div>
                ) : (
                  projects.map((proj) => {
                    const blocked = proj.blocked !== null;
                    const checked =
                      !blocked && state.selectedCanonicalIds.includes(proj.project_id);
                    return (
                      <label
                        key={proj.project_id}
                        className={
                          blocked
                            ? "settings-row settings-row-compact settings-project-row settings-project-row-blocked"
                            : "settings-row settings-row-compact settings-project-row"
                        }
                      >
                        <input
                          className="settings-checkbox"
                          type="checkbox"
                          checked={checked}
                          disabled={blocked || busy}
                          onChange={() => handleToggleProject(proj.project_id)}
                        />
                        <span className="settings-row-main">
                          <span className="settings-row-title">
                            <span className="bidi-isolate">{proj.name}</span>
                            {proj.merged.length > 0 && (
                              <span className="muted settings-inline-meta">
                                （含已并入的{" "}
                                {proj.merged.map((m, idx) => (
                                  <span key={m.project_id}>
                                    {idx > 0 ? "、" : ""}
                                    <span className="bidi-isolate">{m.name}</span>
                                  </span>
                                ))}
                                ）
                              </span>
                            )}
                          </span>
                          <span className="muted">
                            {blocked
                              ? blockReasonText(proj.blocked!)
                              : `${formatCount(proj.memories)} 条记忆，${formatCount(proj.events)} 条消息`}
                          </span>
                        </span>
                      </label>
                    );
                  })
                )}
              </div>
            </div>

            <div className="settings-group">
              <h3 className="settings-group-title">整理哪些时间段的对话</h3>
              <div className="settings-card">
                <div className="settings-row settings-row-compact">
                  <button
                    type="button"
                    className="settings-radio-row-btn"
                    aria-pressed={!state.includeBacklog}
                    disabled={busy}
                    onClick={() => onStateChange({ ...state, includeBacklog: false })}
                  >
                    <span className="settings-radio-dot" aria-hidden="true" />
                    <span className="settings-row-main">
                      <span className="settings-row-title">只整理以后的对话</span>
                      <span className="muted">同意之前的消息一律不发，会话后来继续了也只看新说的</span>
                    </span>
                  </button>
                </div>

                <div className="settings-row settings-row-compact">
                  <button
                    type="button"
                    className="settings-radio-row-btn"
                    aria-pressed={state.includeBacklog}
                    disabled={busy}
                    onClick={() => onStateChange({ ...state, includeBacklog: true })}
                  >
                    <span className="settings-radio-dot" aria-hidden="true" />
                    <span className="settings-row-main">
                      <span className="settings-row-title">以前的也整理</span>
                      <span className="muted">
                        除以后的对话外，也会把以前符合条件的对话按每日上限慢慢补上
                      </span>
                    </span>
                  </button>
                </div>
              </div>
            </div>

            <div className="settings-wizard-actions">
              <button
                type="button"
                className="btn btn-primary"
                disabled={busy || state.selectedCanonicalIds.length === 0}
                onClick={() => {
                  setAcknowledged(false);
                  onStateChange({ ...state, step: 2 });
                }}
              >
                下一步
              </button>
              <button type="button" className="btn" disabled={busy} onClick={onClose}>
                取消
              </button>
            </div>
          </>
        )
      ) : previewError ? (
        <div className="settings-section-stack">
          <div className="settings-card">
            <div className="settings-row">
              <Icon name="warning" className="notice-icon-warn" />
              <div className="settings-row-main">
                <p className="settings-row-title">没有读到同意预览</p>
                <p className="muted">{previewError.message}</p>
              </div>
              <button type="button" className="btn" onClick={() => void fetchPreview()}>
                重试
              </button>
            </div>
          </div>
          <div className="settings-wizard-actions">
            <button
              type="button"
              className="btn"
              disabled={busy}
              onClick={() => onStateChange({ ...state, step: 1 })}
            >
              上一步
            </button>
            <button type="button" className="btn" disabled={busy} onClick={onClose}>
              取消
            </button>
          </div>
        </div>
      ) : previewLoading || !preview ? (
        <div className="settings-section-stack">
          <div className="settings-card">
            <div className="settings-row">
              <p className="muted">正在统计将要整理的会话与字数…</p>
            </div>
          </div>
          <div className="settings-wizard-actions">
            <button
              type="button"
              className="btn"
              disabled={busy}
              onClick={() => onStateChange({ ...state, step: 1 })}
            >
              上一步
            </button>
            <button type="button" className="btn" disabled={busy} onClick={onClose}>
              取消
            </button>
          </div>
        </div>
      ) : (
        <div className="settings-section-stack">
          {anyHiddenProjectChars && (
            <div className="settings-warn-box" role="status">
              <Icon name="warning" />
              <p>部分项目名称包含不可见字符或控制字符，显示时已自动过滤。</p>
            </div>
          )}

          <div className="settings-card">
            <dl className="settings-consent-dl">
              <div className="settings-consent-row">
                <dt className="muted">交给谁</dt>
                <dd>
                  <ul className="reflect-consent-source-list">
                    {preview.sources.map((src) => {
                      const extra = preview.additional_party_sources.includes(src.provider);
                      return (
                        <li key={src.provider}>
                          <strong>{reflectSourceLabel(src.provider)}</strong> →{" "}
                          <span className="bidi-isolate">{src.destination}</span>（模型：
                          <span className="bidi-isolate">
                            {formatReflectModelName(src.model)}
                          </span>
                          ）
                          {extra && <span className="reflect-inline-warn-tag">多一家会看到</span>}
                        </li>
                      );
                    })}
                  </ul>
                </dd>
              </div>

              <div className="settings-consent-row">
                <dt className="muted">项目</dt>
                <dd>
                  {preview.projects.map((p, idx) => (
                    <span key={p.project_id}>
                      {idx > 0 ? "、" : ""}
                      <span className="bidi-isolate">{p.name}</span>
                    </span>
                  ))}
                </dd>
              </div>

              <div className="settings-consent-row">
                <dt className="muted">范围</dt>
                <dd>{preview.include_backlog ? "包含以前的对话" : "只整理以后的对话"}</dd>
              </div>

              <div className="settings-consent-row">
                <dt className="muted">现在有</dt>
                <dd>
                  {formatCount(preview.sessions)} 个会话，约 {formatCount(preview.chars)} 字
                </dd>
              </div>

              {(preview.additional_party_sources.length > 0 ||
                preview.additional_party_projects.length > 0) && (
                <div className="settings-consent-row">
                  <dt className="muted">多一家看到</dt>
                  <dd>
                    {preview.additional_party_sources.length > 0 && (
                      <p>
                        以下来源的对话会交给原本提供方以外的模型处理：
                        {preview.additional_party_sources.map(reflectSourceLabel).join("、")}。
                      </p>
                    )}
                    {preview.additional_party_projects.length > 0 && (
                      <p className="muted">
                        涉及项目：
                        {preview.additional_party_projects.map((p, idx) => (
                          <span key={p.project_id}>
                            {idx > 0 ? "、" : ""}
                            <span className="bidi-isolate">{p.name}</span>（
                            {formatCount(p.sessions)} 个会话）
                          </span>
                        ))}
                      </p>
                    )}
                  </dd>
                </div>
              )}
            </dl>
          </div>

          {preview.all_loopback ? (
            <div className="settings-card">
              <div className="settings-row">
                <Icon name="info" />
                <div className="settings-row-main">
                  <p className="settings-row-title">不会离开这台 Mac</p>
                  <p className="muted">
                    当前全部交给本机地址的接口，对话不会离开这台 Mac。整理出的提议全部需要你批准才生效，以后随时可以撤销同意。
                  </p>
                </div>
              </div>
            </div>
          ) : (
            <div className="settings-warn-box" role="alert">
              <Icon name="warning" />
              <div className="settings-row-main">
                <p className="settings-row-title">已发出的内容收不回来</p>
                <p>
                  对话交给模型后收不回来，并且会占用你的订阅额度或按量付费。以后随时可以撤销同意，但只能停止继续整理。
                </p>
              </div>
            </div>
          )}

          <label className="reflect-ack-row">
            <input
              className="settings-checkbox"
              type="checkbox"
              checked={acknowledged}
              disabled={busy}
              onChange={(e) => setAcknowledged(e.target.checked)}
            />
            <span>
              {preview.all_loopback
                ? "我知道这些对话会交给上面的本机接口处理"
                : "我知道这些对话会发出去"}
            </span>
          </label>

          <div className="settings-wizard-actions">
            <button
              type="button"
              className="btn btn-primary"
              disabled={!canSubmit}
              onClick={() => void handleAgree()}
            >
              {busy ? "正在提交…" : "同意并开始"}
            </button>
            <button
              type="button"
              className="btn"
              disabled={busy}
              onClick={() => {
                setAcknowledged(false);
                onStateChange({ ...state, step: 1 });
              }}
            >
              上一步
            </button>
            <button type="button" className="btn btn-subtle" disabled={busy} onClick={onClose}>
              取消
            </button>
          </div>
        </div>
      )}
    </div>
  );
}
