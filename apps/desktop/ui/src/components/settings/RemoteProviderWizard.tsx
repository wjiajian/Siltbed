import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import type { DesktopTransport } from "../../api/types";
import type {
  AppError,
  EmbeddingCatalogView,
  EmbeddingConsentPreviewView,
  EmbeddingProjectItemView,
  GrantRemoteConsentInput,
  RemoteProfileView,
  SaveRemoteProviderInput,
} from "../../bindings";
import type { SaveRemoteOutcome } from "../../hooks/useSettingsData";
import { isConnectionOrProtocolError, toReadError } from "../../utils/error";
import type { RemoteProviderFormDraft, RemoteWizardState } from "../../utils/settingsDraft";
import {
  expandSelectedProjectIds,
  formatCount,
  isOriginChanged,
  mapRemoteErrorToField,
  urlHasPortOrPath,
  validateRemoteFormLocal,
  type RemoteFormErrors,
} from "../../utils/settingsFormat";
import { Icon } from "../Icon";

interface RemoteProviderWizardProps {
  transport: DesktopTransport;
  wizard: Exclude<RemoteWizardState, null>;
  catalog: EmbeddingCatalogView;
  consentRevision: number;
  draft: RemoteProviderFormDraft;
  busy: boolean;
  presenceGated: boolean;
  presenceBusy: boolean;
  presenceGateError: string | null;
  maskEpoch: number;
  contentVersion?: number;
  onDraftChange(next: RemoteProviderFormDraft): void;
  onClearDraft(): void;
  onBackToEditStep1(remote: RemoteProfileView): void;
  onWizardChange(next: RemoteWizardState): void;
  onSaveRemote(input: SaveRemoteProviderInput): Promise<SaveRemoteOutcome>;
  onGrantConsent(input: GrantRemoteConsentInput): Promise<boolean>;
  onVerifyPresence(): void;
  onConnectionIssue(err: AppError): void;
}

function blockReasonText(reason: "no_egress" | "unsorted"): string {
  return reason === "unsorted"
    ? "不知道属于哪个项目，一律不发"
    : "已标记禁止外发，不能选择";
}

export function RemoteProviderWizard({
  transport,
  wizard,
  catalog,
  consentRevision,
  draft,
  busy,
  presenceGated,
  presenceBusy,
  presenceGateError,
  maskEpoch,
  contentVersion = 0,
  onDraftChange,
  onClearDraft,
  onBackToEditStep1,
  onWizardChange,
  onSaveRemote,
  onGrantConsent,
  onVerifyPresence,
  onConnectionIssue,
}: RemoteProviderWizardProps) {
  // Strictly uncontrolled password input: NEVER enters React state, drafts, or logs (§18.3).
  const keyInputRef = useRef<HTMLInputElement | null>(null);
  const [formErrors, setFormErrors] = useState<RemoteFormErrors>({});

  // Content-guarded project list (Step 2) & consent preview (Step 3).
  const [projects, setProjects] = useState<EmbeddingProjectItemView[] | null>(null);
  const [projectsLoading, setProjectsLoading] = useState<boolean>(false);
  const [projectsError, setProjectsError] = useState<AppError | null>(null);

  const [preview, setPreview] = useState<EmbeddingConsentPreviewView | null>(null);
  const [previewKeyLoaded, setPreviewKeyLoaded] = useState<string | null>(null);
  const [previewLoading, setPreviewLoading] = useState<boolean>(false);
  const [previewError, setPreviewError] = useState<AppError | null>(null);
  const [typedHost, setTypedHost] = useState<string>("");

  const projectsSeqRef = useRef<number>(0);
  const previewSeqRef = useRef<number>(0);
  const maskEpochRef = useRef<number>(maskEpoch);
  const contentVersionRef = useRef<number>(contentVersion);
  const lastContentVersionRef = useRef<number>(contentVersion);
  const presenceGatedRef = useRef<boolean>(presenceGated);
  const wizardRef = useRef<Exclude<RemoteWizardState, null>>(wizard);
  const mountedRef = useRef<boolean>(true);

  useLayoutEffect(() => {
    maskEpochRef.current = maskEpoch;
    contentVersionRef.current = contentVersion;
    presenceGatedRef.current = presenceGated;
    wizardRef.current = wizard;
  }, [contentVersion, maskEpoch, presenceGated, wizard]);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  const activeRemote: RemoteProfileView | null = useMemo(() => {
    if (wizard.profile === null) return null;
    return catalog.remotes.find((r) => r.profile === wizard.profile) ?? null;
  }, [catalog.remotes, wizard.profile]);
  // Consent is per spec, so the backend stops whichever selected profile shares this spec.
  const selectedSameSpec = activeRemote
    ? (catalog.remotes.find((r) => r.in_use && r.spec_id === activeRemote.spec_id) ?? null)
    : null;

  const editingRemote: RemoteProfileView | null = useMemo(() => {
    if (wizard.step !== 1 || draft.profile === null) return null;
    return catalog.remotes.find((r) => r.profile === draft.profile) ?? null;
  }, [catalog.remotes, draft.profile, wizard.step]);

  const originChanged = useMemo(() => {
    if (!editingRemote || editingRemote.key === "none") return false;
    return isOriginChanged(editingRemote.base_url, draft.baseUrl);
  }, [draft.baseUrl, editingRemote]);

  // Load projects when entering Step 2 (or reloading Step 2/3 after a purge or unmask).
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

      // Fix #8: Drop any deleted or newly blocked projects from the wizard selection while
      // preserving remaining selections and `includeEvents`.
      const curWizard = wizardRef.current;
      if (curWizard.step === 2 || curWizard.step === 3) {
        const selectableIds = new Set(
          resp.projects.filter((p) => p.blocked === null).map((p) => p.project_id),
        );
        const pruned = curWizard.selectedCanonicalIds.filter((id) => selectableIds.has(id));
        if (pruned.length !== curWizard.selectedCanonicalIds.length) {
          if (curWizard.step === 3 && pruned.length === 0) {
            onWizardChange({
              step: 2,
              entry: curWizard.entry,
              profile: curWizard.profile,
              selectedCanonicalIds: [],
              includeEvents: curWizard.includeEvents,
            });
          } else {
            onWizardChange({
              ...curWizard,
              selectedCanonicalIds: pruned,
            });
          }
        }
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
  }, [onConnectionIssue, onWizardChange, transport]);

  // Fix #8: When a hard delete settles (`contentVersion` advances), discard cached Step 2/3
  // project names & consent preview immediately so fresh reads run (Step 1 non-secret draft stays).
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
      setTypedHost("");
    });
    return () => {
      cancelled = true;
    };
  }, [contentVersion]);

  useEffect(() => {
    if (
      (wizard.step !== 2 && wizard.step !== 3) ||
      presenceGated ||
      projects !== null ||
      projectsLoading ||
      projectsError
    ) {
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
  }, [fetchProjects, presenceGated, projects, projectsError, projectsLoading, wizard.step]);

  // Compute expanded project IDs (canonical + merged children, §17.3/§17.6) for Step 3 preview & consent.
  const expandedProjectIds = useMemo(() => {
    if (wizard.step !== 3 || !projects) return [];
    return expandSelectedProjectIds(projects, wizard.selectedCanonicalIds);
  }, [projects, wizard]);

  const expectedPreviewKey = useMemo(() => {
    if (wizard.step !== 3 || !activeRemote || expandedProjectIds.length === 0) {
      return null;
    }
    return JSON.stringify({
      profile: activeRemote.profile,
      specId: activeRemote.spec_id,
      projectIds: expandedProjectIds,
      includeEvents: wizard.includeEvents,
    });
  }, [activeRemote, expandedProjectIds, wizard]);

  const fetchPreview = useCallback(async () => {
    if (
      wizard.step !== 3 ||
      presenceGatedRef.current ||
      !activeRemote ||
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
    try {
      const resp = await transport.embeddingConsentPreview({
        profile: activeRemote.profile,
        project_ids: expandedProjectIds,
        include_events: wizard.includeEvents,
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
  }, [activeRemote, expandedProjectIds, expectedPreviewKey, onConnectionIssue, transport, wizard]);

  // §18.2: Re-read Step 3 stats whenever projects, content scope, or provider config changes.
  useEffect(() => {
    if (wizard.step !== 3 || presenceGated || !expectedPreviewKey) {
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
  }, [expectedPreviewKey, fetchPreview, presenceGated, wizard.step]);

  const handleStep1Submit = async (e: React.FormEvent) => {
    e.preventDefault();
    if (busy) return;

    // Read uncontrolled key ONCE and clear the DOM input immediately regardless of outcome (§18.3).
    const rawKey = keyInputRef.current ? keyInputRef.current.value : "";
    if (keyInputRef.current) {
      keyInputRef.current.value = "";
    }
    const trimmedKey = rawKey.replace(/[\r\n]+$/g, "");
    const hasKeyInput = trimmedKey.length > 0;

    const local = validateRemoteFormLocal(draft, {
      existingRemote: editingRemote,
      hasKeyInput,
    });
    if (
      Object.keys(local.errors).length > 0 ||
      local.parsedDimensions === null ||
      local.parsedMinSimilarity === null
    ) {
      setFormErrors(local.errors);
      return;
    }

    setFormErrors({});
    const outcome = await onSaveRemote({
      profile: draft.profile,
      expected_spec_id: draft.expectedSpecId,
      base_url: draft.baseUrl.trim(),
      model: draft.model.trim(),
      dimensions: local.parsedDimensions,
      min_similarity: local.parsedMinSimilarity,
      api_key: hasKeyInput ? trimmedKey : null,
    });

    if (outcome.ok && outcome.remote) {
      onClearDraft();
      setProjects(null);
      setProjectsError(null);
      onWizardChange({
        step: 2,
        entry: wizard.entry,
        profile: outcome.remote.profile,
        selectedCanonicalIds: [],
        includeEvents: false,
      });
    } else if (outcome.error && outcome.error.kind !== "presence_cancelled") {
      const field = mapRemoteErrorToField(outcome.error.code);
      setFormErrors({ [field]: outcome.error.message });
    }
  };

  const handleCancelWizard = () => {
    if (keyInputRef.current) {
      keyInputRef.current.value = "";
    }
    onClearDraft();
    setFormErrors({});
    setTypedHost("");
    onWizardChange(null);
  };

  const handleBackToOverview = () => {
    if (keyInputRef.current) {
      keyInputRef.current.value = "";
    }
    // Keep non-secret Step 1 draft in App memory if leaving via top-left back link (§18.3).
    setTypedHost("");
    onWizardChange(null);
  };

  const handleToggleProject = (projectId: string) => {
    if (wizard.step !== 2) return;
    const exists = wizard.selectedCanonicalIds.includes(projectId);
    const nextIds = exists
      ? wizard.selectedCanonicalIds.filter((id) => id !== projectId)
      : [...wizard.selectedCanonicalIds, projectId];
    onWizardChange({ ...wizard, selectedCanonicalIds: nextIds });
  };

  const handleGrantConsent = async () => {
    if (
      wizard.step !== 3 ||
      !preview ||
      previewKeyLoaded !== expectedPreviewKey ||
      previewLoading ||
      typedHost.trim() !== preview.host ||
      busy
    ) {
      return;
    }
    const ok = await onGrantConsent({
      profile: preview.profile,
      expected_spec_id: preview.spec_id,
      expected_consent_revision: consentRevision,
      project_ids: expandedProjectIds,
      include_events: preview.include_events,
      typed_host: typedHost,
    });
    if (ok) {
      setTypedHost("");
      onWizardChange(null);
    }
  };

  const previewReady =
    wizard.step === 3 &&
    preview !== null &&
    previewKeyLoaded === expectedPreviewKey &&
    !previewLoading &&
    !previewError;

  const canAgree = previewReady && typedHost.trim() === preview.host && !busy;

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

  const stepNum = wizard.step;
  const wizardTitle =
    (wizard.step === 1 && draft.profile !== null) || wizard.entry === "edit"
      ? "编辑在线供应商"
      : wizard.entry === "scope"
        ? "选择发什么"
        : "添加在线供应商";

  return (
    <div className="settings-section-stack">
      <div className="settings-wizard-head">
        <button
          type="button"
          className="btn btn-subtle settings-wizard-back"
          disabled={busy}
          onClick={handleBackToOverview}
        >
          <Icon name="arrow_left" size={16} />
          <span>语义搜索</span>
        </button>
        <h2 className="settings-title">{wizardTitle}</h2>
      </div>

      <ol className="settings-stepper" aria-label="配置步骤">
        {[
          { num: 1, label: "填写配置" },
          { num: 2, label: "选择发什么" },
          { num: 3, label: "确认同意" },
        ].map((st) => {
          const active = stepNum === st.num;
          const reached = stepNum >= st.num;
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

      {wizard.step === 1 && (
        <form className="settings-section-stack" onSubmit={(e) => void handleStep1Submit(e)} noValidate>
          <div className="settings-card settings-form-card">
            {formErrors.form && (
              <div className="settings-warn-box" role="alert">
                <Icon name="warning" />
                <p>{formErrors.form}</p>
              </div>
            )}

            <div className="settings-form-row">
              <label className="settings-field">
                <span className="settings-field-label">接口地址</span>
                <input
                  className="text-input"
                  type="text"
                  value={draft.baseUrl}
                  autoComplete="off"
                  spellCheck={false}
                  disabled={busy}
                  aria-invalid={Boolean(formErrors.base_url)}
                  onChange={(e) => {
                    onDraftChange({ ...draft, baseUrl: e.target.value });
                    if (formErrors.base_url || formErrors.api_key) {
                      setFormErrors((prev) => ({
                        ...prev,
                        base_url: undefined,
                        api_key: undefined,
                      }));
                    }
                  }}
                />
                <span className="muted">要用 https，本机地址除外</span>
                {formErrors.base_url && (
                  <span className="settings-field-error" role="alert">
                    {formErrors.base_url}
                  </span>
                )}
              </label>

              <label className="settings-field">
                <span className="settings-field-label">模型名称</span>
                <input
                  className="text-input"
                  type="text"
                  value={draft.model}
                  autoComplete="off"
                  spellCheck={false}
                  disabled={busy}
                  aria-invalid={Boolean(formErrors.model)}
                  onChange={(e) => {
                    onDraftChange({ ...draft, model: e.target.value });
                    if (formErrors.model) {
                      setFormErrors((prev) => ({ ...prev, model: undefined }));
                    }
                  }}
                />
                {formErrors.model && (
                  <span className="settings-field-error" role="alert">
                    {formErrors.model}
                  </span>
                )}
              </label>
            </div>

            <div className="settings-form-row">
              <label className="settings-field settings-field-narrow">
                <span className="settings-field-label">维度</span>
                <input
                  className="text-input"
                  type="text"
                  inputMode="numeric"
                  value={draft.dimensions}
                  autoComplete="off"
                  spellCheck={false}
                  disabled={busy}
                  aria-invalid={Boolean(formErrors.dimensions)}
                  onChange={(e) => {
                    onDraftChange({ ...draft, dimensions: e.target.value });
                    if (formErrors.dimensions) {
                      setFormErrors((prev) => ({ ...prev, dimensions: undefined }));
                    }
                  }}
                />
                <span className="muted">1 到 4096</span>
                {formErrors.dimensions && (
                  <span className="settings-field-error" role="alert">
                    {formErrors.dimensions}
                  </span>
                )}
              </label>

              <label className="settings-field settings-field-narrow">
                <span className="settings-field-label">相似度门槛</span>
                <input
                  className="text-input"
                  type="text"
                  inputMode="decimal"
                  value={draft.minSimilarity}
                  autoComplete="off"
                  spellCheck={false}
                  disabled={busy}
                  aria-invalid={Boolean(formErrors.min_similarity)}
                  onChange={(e) => {
                    onDraftChange({ ...draft, minSimilarity: e.target.value });
                    if (formErrors.min_similarity) {
                      setFormErrors((prev) => ({ ...prev, min_similarity: undefined }));
                    }
                  }}
                />
                <span className="muted">0 到 1，按模型来定</span>
                {formErrors.min_similarity && (
                  <span className="settings-field-error" role="alert">
                    {formErrors.min_similarity}
                  </span>
                )}
              </label>
            </div>

            <div className="settings-form-row">
              <label className="settings-field">
                <span className="settings-field-label">
                  {editingRemote && editingRemote.key !== "none"
                    ? originChanged
                      ? "密钥（换了主机，必填）"
                      : "密钥（可不填）"
                    : "密钥（可不填）"}
                </span>
                <input
                  ref={keyInputRef}
                  className="text-input"
                  type="password"
                  defaultValue=""
                  autoComplete="off"
                  autoCorrect="off"
                  autoCapitalize="off"
                  spellCheck={false}
                  disabled={busy}
                  placeholder={
                    editingRemote && editingRemote.key !== "none"
                      ? originChanged
                        ? "换了主机，请重新输入密钥"
                        : "已保存，留空就不改"
                      : ""
                  }
                  aria-invalid={Boolean(formErrors.api_key)}
                />
                {editingRemote && editingRemote.key !== "none" ? (
                  originChanged ? (
                    <span className="settings-inline-warn">
                      <Icon name="warning" size={16} className="notice-icon-warn" />
                      <span>换了主机，请重新输入密钥</span>
                    </span>
                  ) : (
                    <span className="muted">已保存，留空就不改；单独存放，以后不再显示</span>
                  )
                ) : (
                  <span className="muted">单独存放，以后不再显示，也不进备份</span>
                )}
                {formErrors.api_key && (
                  <span className="settings-field-error" role="alert">
                    {formErrors.api_key}
                  </span>
                )}
              </label>
            </div>
          </div>

          <div className="settings-wizard-actions">
            <button type="submit" className="btn btn-primary" disabled={busy}>
              保存，下一步
            </button>
            <button type="button" className="btn" disabled={busy} onClick={handleCancelWizard}>
              取消
            </button>
            <p className="muted settings-wizard-hint">这一步只保存配置，不联网</p>
          </div>
        </form>
      )}

      {wizard.step === 2 && (
        <div className="settings-section-stack">
          {presenceGated ? (
            renderPresenceGateInSubpage()
          ) : projectsError?.kind === "route_not_found" ? (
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
                <p className="settings-row-title">发哪些项目</p>
                <div className="settings-card">
                  {projects.length === 0 ? (
                    <div className="settings-row">
                      <p className="muted">目前没有可选择的项目。</p>
                    </div>
                  ) : (
                    projects.map((proj) => {
                      const blocked = proj.blocked !== null;
                      const checked =
                        !blocked && wizard.selectedCanonicalIds.includes(proj.project_id);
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
                                  （含并入：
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
                              {blocked && proj.blocked
                                ? blockReasonText(proj.blocked)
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
                <p className="settings-row-title">发什么内容</p>
                <div className="theme-segmented" role="group" aria-label="发什么内容">
                  <button
                    type="button"
                    className={!wizard.includeEvents ? "btn btn-selected" : "btn"}
                    aria-pressed={!wizard.includeEvents}
                    disabled={busy}
                    onClick={() => onWizardChange({ ...wizard, includeEvents: false })}
                  >
                    只发记忆
                  </button>
                  <button
                    type="button"
                    className={wizard.includeEvents ? "btn btn-selected" : "btn"}
                    aria-pressed={wizard.includeEvents}
                    disabled={busy}
                    onClick={() => onWizardChange({ ...wizard, includeEvents: true })}
                  >
                    记忆和对话都发
                  </button>
                </div>
              </div>

              <div className="settings-wizard-actions">
                <button
                  type="button"
                  className="btn btn-primary"
                  disabled={busy || wizard.selectedCanonicalIds.length === 0}
                  onClick={() =>
                    onWizardChange({
                      step: 3,
                      entry: wizard.entry,
                      profile: wizard.profile,
                      selectedCanonicalIds: wizard.selectedCanonicalIds,
                      includeEvents: wizard.includeEvents,
                    })
                  }
                >
                  下一步
                </button>
                {activeRemote && !activeRemote.in_use ? (
                  <button
                    type="button"
                    className="btn"
                    disabled={busy}
                    onClick={() => onBackToEditStep1(activeRemote)}
                  >
                    上一步
                  </button>
                ) : (
                  <button
                    type="button"
                    className="btn"
                    disabled={busy}
                    onClick={handleBackToOverview}
                  >
                    返回
                  </button>
                )}
              </div>
            </>
          )}
        </div>
      )}

      {wizard.step === 3 && (
        <div className="settings-section-stack">
          {presenceGated ? (
            renderPresenceGateInSubpage()
          ) : !activeRemote ? (
            <div className="settings-card">
              <div className="settings-row">
                <Icon name="warning" className="notice-icon-warn" />
                <div className="settings-row-main">
                  <p className="settings-row-title">找不到对应的在线供应商配置</p>
                  <p className="muted">配置可能在别处已被修改，请返回语义搜索重新选择。</p>
                </div>
                <button type="button" className="btn" onClick={handleBackToOverview}>
                  返回语义搜索
                </button>
              </div>
            </div>
          ) : previewError ? (
            <div className="settings-card">
              <div className="settings-row">
                <Icon name="warning" className="notice-icon-warn" />
                <div className="settings-row-main">
                  <p className="settings-row-title">没有读到外发统计，暂时不能同意</p>
                  <p className="muted">{previewError.message}</p>
                </div>
                <button type="button" className="btn" onClick={() => void fetchPreview()}>
                  重试
                </button>
              </div>
            </div>
          ) : !previewReady || !preview ? (
            <div className="settings-card">
              <div className="settings-row">
                <p className="muted">正在核对要发送的条数与字数…</p>
              </div>
            </div>
          ) : (
            <>
              <dl className="settings-card settings-consent-dl">
                <div className="settings-consent-row">
                  <dt className="muted">发到</dt>
                  <dd>
                    <span className="settings-row-title bidi-isolate">{preview.host}</span>
                    {urlHasPortOrPath(preview.base_url) && (
                      <p className="muted mono bidi-isolate">
                        完整地址：{preview.base_url}
                      </p>
                    )}
                  </dd>
                </div>

                <div className="settings-consent-row">
                  <dt className="muted">模型</dt>
                  <dd>
                    <span className="bidi-isolate">{preview.model}</span>，{preview.dimensions} 维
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
                  <dt className="muted">内容</dt>
                  <dd>{preview.include_events ? "记忆和对话" : "只有记忆，不发对话"}</dd>
                </div>

                <div className="settings-consent-row">
                  <dt className="muted">现在有</dt>
                  <dd>
                    {formatCount(preview.stats.memories)} 条记忆，约{" "}
                    {formatCount(preview.stats.memory_chars)} 字
                    {preview.include_events
                      ? `；${formatCount(preview.stats.events)} 条消息，约 ${formatCount(preview.stats.event_chars)} 字`
                      : ""}
                  </dd>
                </div>

                <div className="settings-consent-row">
                  <dt className="muted">不会发</dt>
                  <dd>
                    {preview.stats.withheld_unapproved + preview.stats.withheld_secret > 0
                      ? (() => {
                          const total =
                            preview.stats.withheld_unapproved + preview.stats.withheld_secret;
                          const reasons: string[] = [];
                          if (preview.stats.withheld_unapproved > 0) {
                            reasons.push(
                              `尚未批准的记忆 ${formatCount(preview.stats.withheld_unapproved)} 条`,
                            );
                          }
                          if (preview.stats.withheld_secret > 0) {
                            reasons.push(
                              `疑似含敏感信息 ${formatCount(preview.stats.withheld_secret)} 条`,
                            );
                          }
                          return `${formatCount(total)} 条（${reasons.join("；")}）`;
                        })()
                      : "0 条（所选范围内没有待审或含敏感信息的条目）"}
                  </dd>
                </div>
              </dl>

              {selectedSameSpec && (
                <div className="settings-info-note" role="note">
                  <Icon name="info" />
                  <p className="muted">
                    {selectedSameSpec.profile === activeRemote.profile ? (
                      "该供应商目前在配置里已被选中：同意时会先停用它"
                    ) : (
                      <>
                        已选用的「<span className="bidi-isolate">{selectedSameSpec.profile}</span>
                        」和它是同一份配置：同意时会先停用「
                        <span className="bidi-isolate">{selectedSameSpec.profile}</span>」
                      </>
                    )}
                    ，不会立即开始发送；同意之后需要再点「改用它」才会开始发送。
                  </p>
                </div>
              )}

              <div className="settings-warn-box">
                <Icon name="warning" />
                <div className="settings-row-main">
                  <p className="settings-row-title">发出去的内容收不回来</p>
                  <p>
                    Agent 和命令行在这些项目里搜索时，输入的文字也会发出。以后可以撤销同意，但只能停止继续发送。
                  </p>
                </div>
              </div>

              <div className="settings-host-confirm">
                <label className="settings-field">
                  <span className="settings-field-label">
                    输入 <span className="bidi-isolate">{preview.host}</span> 表示你看清楚了
                  </span>
                  <input
                    className="text-input"
                    type="text"
                    value={typedHost}
                    autoComplete="off"
                    spellCheck={false}
                    disabled={busy}
                    onChange={(e) => setTypedHost(e.target.value)}
                  />
                </label>
              </div>
            </>
          )}

          <div className="settings-wizard-actions">
            <button
              type="button"
              className="btn btn-primary"
              disabled={!canAgree}
              onClick={() => void handleGrantConsent()}
            >
              同意发送…
            </button>
            <button
              type="button"
              className="btn"
              disabled={busy}
              onClick={() => {
                previewSeqRef.current += 1;
                setPreview(null);
                setPreviewKeyLoaded(null);
                setPreviewError(null);
                setTypedHost("");
                onWizardChange({
                  step: 2,
                  entry: wizard.entry,
                  profile: wizard.profile,
                  selectedCanonicalIds: wizard.selectedCanonicalIds,
                  includeEvents: wizard.includeEvents,
                });
              }}
            >
              上一步
            </button>
          </div>
        </div>
      )}
    </div>
  );
}
