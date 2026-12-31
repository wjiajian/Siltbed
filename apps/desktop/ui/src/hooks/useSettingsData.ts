import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import type { DesktopTransport } from "../api/types";
import type { ToastOptions } from "../App";
import type {
  AccessPolicyView,
  AgentAccessModeView,
  AppError,
  BuiltinModelView,
  EmbeddingCatalogView,
  EmbeddingConsentStateView,
  EmbeddingConsentSummaryView,
  EmbeddingStatusView,
  ExpectedEmbeddingConfigInput,
  GrantRemoteConsentInput,
  ModelDownloadStatusView,
  RemoteProfileView,
  SaveRemoteProviderInput,
  SourceStatusView,
  SourcesView,
} from "../bindings";
import {
  isConnectionOrProtocolError,
  presentAppError,
  toMutationError,
  toReadError,
} from "../utils/error";
import { agentAccessModeLabel } from "../utils/format";
import type { SettingsSectionId } from "../utils/settingsDraft";
import {
  analyzeEmbeddingRuntimeSync,
  formatDaemonReloadNotice,
  formatRevokeConsentNotice,
  isKeywordOnlyConfirmed,
} from "../utils/settingsFormat";
import { withOldKeyRetainedNote } from "../utils/reflectFormat";

const DOWNLOAD_POLL_INTERVAL_MS = 500;

export interface UseSettingsDataParams {
  transport: DesktopTransport;
  activeSection: SettingsSectionId;
  accessPolicy: AccessPolicyView | null;
  pollTick: number;
  focusTick: number;
  reconnectToken: number;
  onAccessPolicyUpdated(policy: AccessPolicyView): void;
  onMutationBusyChange(busy: boolean): void;
  onSettingsMutationComplete(): void;
  onConnectionIssue(err: AppError): void;
  onOutcomeUnknown(message: string): void;
  onToast(
    message: string,
    severity: "success" | "warning" | "error",
    opts?: ToastOptions,
  ): void;
}

export interface SaveRemoteOutcome {
  ok: boolean;
  remote?: RemoteProfileView;
  error?: AppError;
}

export function useSettingsData({
  transport,
  activeSection,
  accessPolicy,
  pollTick,
  focusTick,
  reconnectToken,
  onAccessPolicyUpdated,
  onMutationBusyChange,
  onSettingsMutationComplete,
  onConnectionIssue,
  onOutcomeUnknown,
  onToast,
}: UseSettingsDataParams) {
  const [sources, setSources] = useState<SourcesView | null>(null);
  const [sourcesLoading, setSourcesLoading] = useState<boolean>(true);
  const [sourcesError, setSourcesError] = useState<AppError | null>(null);

  const [embeddingStatus, setEmbeddingStatus] = useState<EmbeddingStatusView | null>(null);
  const [embeddingStatusLoading, setEmbeddingStatusLoading] = useState<boolean>(true);
  const [embeddingStatusError, setEmbeddingStatusError] = useState<AppError | null>(null);
  const [reloadingRuntime, setReloadingRuntime] = useState<boolean>(false);

  const [embeddingCatalog, setEmbeddingCatalog] = useState<EmbeddingCatalogView | null>(null);
  const [embeddingCatalogLoading, setEmbeddingCatalogLoading] = useState<boolean>(false);
  const [embeddingCatalogError, setEmbeddingCatalogError] = useState<AppError | null>(null);

  // Independent consent summary read (does not run `silt`, Blocker 2).
  const [consentState, setConsentState] = useState<EmbeddingConsentStateView | null>(null);
  const [consentLoading, setConsentLoading] = useState<boolean>(true);
  const [consentError, setConsentError] = useState<AppError | null>(null);

  const [downloadStatus, setDownloadStatus] = useState<ModelDownloadStatusView>({
    state: "idle",
  });
  const [settingsBusy, setSettingsBusy] = useState<boolean>(false);

  const sourcesSeqRef = useRef<number>(0);
  const statusSeqRef = useRef<number>(0);
  const catalogSeqRef = useRef<number>(0);
  const consentSeqRef = useRef<number>(0);
  const downloadSeqRef = useRef<number>(0);
  const hasSourcesRef = useRef<boolean>(false);
  const hasStatusRef = useRef<boolean>(false);
  const hasConsentRef = useRef<boolean>(false);
  const prevDownloadStateRef = useRef<ModelDownloadStatusView["state"]>("idle");
  const busyRef = useRef<boolean>(false);
  const mountedRef = useRef<boolean>(true);
  const activeSectionRef = useRef<SettingsSectionId>(activeSection);

  // Tracks the latest confirmed revocation revision so stale/late reads can never resurrect
  // revoked consent on screen (Blocker 3, §18.3).
  const revokedFloorRef = useRef<number>(0);
  const [revokedFloor, setRevokedFloor] = useState<number>(0);

  useEffect(() => {
    activeSectionRef.current = activeSection;
  }, [activeSection]);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
      if (busyRef.current) {
        busyRef.current = false;
        onMutationBusyChange(false);
      }
    };
  }, [onMutationBusyChange]);

  const setBusy = useCallback(
    (next: boolean) => {
      busyRef.current = next;
      if (mountedRef.current) {
        setSettingsBusy(next);
      }
      onMutationBusyChange(next);
    },
    [onMutationBusyChange],
  );

  const loadSources = useCallback(async () => {
    const seq = ++sourcesSeqRef.current;
    if (!hasSourcesRef.current) {
      setSourcesLoading(true);
    }
    try {
      const data = await transport.sources();
      if (!mountedRef.current || seq !== sourcesSeqRef.current) return;
      hasSourcesRef.current = true;
      setSources(data);
      setSourcesError(null);
    } catch (rawErr) {
      if (!mountedRef.current || seq !== sourcesSeqRef.current) return;
      const err = toReadError(rawErr);
      setSourcesError(err);
      if (isConnectionOrProtocolError(err)) {
        onConnectionIssue(err);
      }
    } finally {
      if (mountedRef.current && seq === sourcesSeqRef.current) {
        setSourcesLoading(false);
      }
    }
  }, [onConnectionIssue, transport]);

  const loadEmbeddingStatus = useCallback(
    async (opts: { markReloading?: boolean } = {}) => {
      const seq = ++statusSeqRef.current;
      if (opts.markReloading) {
        setReloadingRuntime(true);
      }
      if (!hasStatusRef.current) {
        setEmbeddingStatusLoading(true);
      }
      try {
        const data = await transport.embeddingStatus();
        if (!mountedRef.current || seq !== statusSeqRef.current) return;
        hasStatusRef.current = true;
        setEmbeddingStatus(data);
        setEmbeddingStatusError(null);
      } catch (rawErr) {
        if (!mountedRef.current || seq !== statusSeqRef.current) return;
        const err = toReadError(rawErr);
        // Blocker 3: never keep stale progress or sent counters after a failed refresh.
        setEmbeddingStatus(null);
        setEmbeddingStatusError(err);
        if (isConnectionOrProtocolError(err)) {
          onConnectionIssue(err);
        }
      } finally {
        if (mountedRef.current && seq === statusSeqRef.current) {
          setEmbeddingStatusLoading(false);
          setReloadingRuntime(false);
        }
      }
    },
    [onConnectionIssue, transport],
  );

  const loadConsentSummary = useCallback(async () => {
    const seq = ++consentSeqRef.current;
    if (!hasConsentRef.current) {
      setConsentLoading(true);
    }
    try {
      const data = await transport.embeddingConsentSummary();
      if (!mountedRef.current || seq !== consentSeqRef.current) return;
      hasConsentRef.current = true;
      const sanitized: EmbeddingConsentStateView =
        data.consent_revision <= revokedFloorRef.current
          ? { consent: null, consent_revision: Math.max(data.consent_revision, revokedFloorRef.current) }
          : data;
      setConsentState(sanitized);
      setConsentError(null);
    } catch (rawErr) {
      if (!mountedRef.current || seq !== consentSeqRef.current) return;
      const err = toReadError(rawErr);
      setConsentError(err);
      if (isConnectionOrProtocolError(err)) {
        onConnectionIssue(err);
      }
    } finally {
      if (mountedRef.current && seq === consentSeqRef.current) {
        setConsentLoading(false);
      }
    }
  }, [onConnectionIssue, transport]);

  const loadEmbeddingCatalog = useCallback(async () => {
    const seq = ++catalogSeqRef.current;
    setEmbeddingCatalogLoading(true);
    try {
      const raw = await transport.embeddingCatalog();
      if (!mountedRef.current || seq !== catalogSeqRef.current) return;
      const data: EmbeddingCatalogView =
        raw.consent_revision <= revokedFloorRef.current
          ? {
              ...raw,
              consent: null,
              consent_revision: Math.max(raw.consent_revision, revokedFloorRef.current),
              remotes: raw.remotes.map((r) => ({ ...r, consented: false })),
            }
          : raw;
      setEmbeddingCatalog(data);
      setEmbeddingCatalogError(null);
    } catch (rawErr) {
      if (!mountedRef.current || seq !== catalogSeqRef.current) return;
      const err = toReadError(rawErr);
      setEmbeddingCatalogError(err);
      if (isConnectionOrProtocolError(err)) {
        onConnectionIssue(err);
      }
    } finally {
      if (mountedRef.current && seq === catalogSeqRef.current) {
        setEmbeddingCatalogLoading(false);
      }
    }
  }, [onConnectionIssue, transport]);

  const loadDownloadStatus = useCallback(async () => {
    const seq = ++downloadSeqRef.current;
    try {
      const next = await transport.downloadStatus();
      if (!mountedRef.current || seq !== downloadSeqRef.current) return;
      const prev = prevDownloadStateRef.current;
      prevDownloadStateRef.current = next.state;
      setDownloadStatus(next);

      if (prev === "downloading" && next.state !== "downloading") {
        // §18.3: `silt embedding list` runs after download finishes.
        void loadEmbeddingCatalog();
        void loadEmbeddingStatus();
        if (next.state === "completed") {
          onToast(`${next.model} 已下载完成，核对无误。`, "success", {
            neutralWhenMasked: `${next.model} 已下载完成，核对无误。`,
          });
        } else if (next.state === "failed") {
          onToast(`${next.model} 下载失败：${next.message}`, "error", {
            neutralWhenMasked: `${next.model} 下载失败：${next.message}`,
          });
        }
      }
    } catch (rawErr) {
      if (!mountedRef.current || seq !== downloadSeqRef.current) return;
      const err = toReadError(rawErr);
      if (isConnectionOrProtocolError(err)) {
        onConnectionIssue(err);
      }
    }
  }, [loadEmbeddingCatalog, loadEmbeddingStatus, onConnectionIssue, onToast, transport]);

  // Initial load on Settings mount: sources + embeddingStatus + downloadStatus + consentSummary.
  // `embeddingCatalog` (`silt embedding list`) is ONLY fetched when entering "search" (§18.3).
  const didInitRef = useRef<boolean>(false);
  useEffect(() => {
    if (didInitRef.current) return;
    didInitRef.current = true;
    void loadSources();
    void loadEmbeddingStatus();
    void loadDownloadStatus();
    void loadConsentSummary();
    if (activeSectionRef.current === "search") {
      void loadEmbeddingCatalog();
    }
  }, [
    loadConsentSummary,
    loadDownloadStatus,
    loadEmbeddingCatalog,
    loadEmbeddingStatus,
    loadSources,
  ]);

  // Enter "search" section -> run `silt embedding list`, consent summary & download status (§18.3).
  const prevSectionRef = useRef<SettingsSectionId>(activeSection);
  useEffect(() => {
    const prev = prevSectionRef.current;
    prevSectionRef.current = activeSection;
    if (activeSection === "search" && prev !== "search") {
      void loadEmbeddingCatalog();
      void loadConsentSummary();
      void loadDownloadStatus();
    }
  }, [activeSection, loadConsentSummary, loadDownloadStatus, loadEmbeddingCatalog]);

  // 15-second visible refresh from App: only refresh sources + embeddingStatus (§18.3).
  const lastPollTickRef = useRef<number>(pollTick);
  useEffect(() => {
    if (pollTick === lastPollTickRef.current) return;
    lastPollTickRef.current = pollTick;
    void loadSources();
    void loadEmbeddingStatus();
  }, [loadEmbeddingStatus, loadSources, pollTick]);

  // Window focus / becoming visible: refresh sources + status + download, plus catalog & consent if in "search" (§18.3).
  const lastFocusTickRef = useRef<number>(focusTick);
  useEffect(() => {
    if (focusTick === lastFocusTickRef.current) return;
    lastFocusTickRef.current = focusTick;
    void loadSources();
    void loadEmbeddingStatus();
    void loadDownloadStatus();
    if (activeSectionRef.current === "search") {
      void loadEmbeddingCatalog();
      void loadConsentSummary();
    }
  }, [
    focusTick,
    loadConsentSummary,
    loadDownloadStatus,
    loadEmbeddingCatalog,
    loadEmbeddingStatus,
    loadSources,
  ]);

  const sourcesErrorRef = useRef<AppError | null>(null);
  const statusErrorRef = useRef<AppError | null>(null);
  const catalogErrorRef = useRef<AppError | null>(null);
  const consentErrorRef = useRef<AppError | null>(null);

  useEffect(() => {
    sourcesErrorRef.current = sourcesError;
  }, [sourcesError]);

  useEffect(() => {
    statusErrorRef.current = embeddingStatusError;
  }, [embeddingStatusError]);

  useEffect(() => {
    catalogErrorRef.current = embeddingCatalogError;
  }, [embeddingCatalogError]);

  useEffect(() => {
    consentErrorRef.current = consentError;
  }, [consentError]);

  // Recovery after reconnect/poll: ONLY retry endpoints that previously failed so the 15s
  // metadata poll does not double-fetch healthy reads or spawn `silt embedding list` (§18.3).
  const lastReconnectRef = useRef<number>(reconnectToken);
  useEffect(() => {
    if (reconnectToken === lastReconnectRef.current) return;
    lastReconnectRef.current = reconnectToken;
    if (sourcesErrorRef.current) {
      void loadSources();
    }
    if (statusErrorRef.current) {
      void loadEmbeddingStatus();
    }
    if (consentErrorRef.current) {
      void loadConsentSummary();
    }
    if (activeSectionRef.current === "search" && catalogErrorRef.current) {
      void loadEmbeddingCatalog();
    }
  }, [
    loadConsentSummary,
    loadEmbeddingCatalog,
    loadEmbeddingStatus,
    loadSources,
    reconnectToken,
  ]);

  // Poll download progress every 500 ms while downloading (§18.3).
  useEffect(() => {
    if (downloadStatus.state !== "downloading") {
      return;
    }
    const id = window.setInterval(() => {
      void loadDownloadStatus();
    }, DOWNLOAD_POLL_INTERVAL_MS);
    return () => window.clearInterval(id);
  }, [downloadStatus.state, loadDownloadStatus]);

  // Single source of truth for active consent (§18.3): pick the higher revision across
  // `consentState` (independent summary) and `embeddingCatalog` (`list`), enforcing `revokedFloor`.
  const { effectiveConsent: cachedConsent, effectiveConsentRevision } = useMemo((): {
    effectiveConsent: EmbeddingConsentSummaryView | null;
    effectiveConsentRevision: number | null;
  } => {
    const fromSummary = consentState
      ? {
          consent: consentState.consent_revision > revokedFloor ? consentState.consent : null,
          revision: consentState.consent_revision,
        }
      : null;
    const fromCatalog = embeddingCatalog
      ? {
          consent:
            embeddingCatalog.consent_revision > revokedFloor ? embeddingCatalog.consent : null,
          revision: embeddingCatalog.consent_revision,
        }
      : null;

    if (fromSummary && fromCatalog) {
      if (fromSummary.revision > fromCatalog.revision) {
        return {
          effectiveConsent: fromSummary.consent,
          effectiveConsentRevision: fromSummary.revision,
        };
      }
      if (fromCatalog.revision > fromSummary.revision) {
        return {
          effectiveConsent: fromCatalog.consent,
          effectiveConsentRevision: fromCatalog.revision,
        };
      }
      return {
        effectiveConsent: fromSummary.consent ?? fromCatalog.consent,
        effectiveConsentRevision: fromSummary.revision,
      };
    }
    if (fromSummary) {
      return {
        effectiveConsent: fromSummary.consent,
        effectiveConsentRevision: fromSummary.revision,
      };
    }
    if (fromCatalog) {
      return {
        effectiveConsent: fromCatalog.consent,
        effectiveConsentRevision: fromCatalog.revision,
      };
    }
    return { effectiveConsent: null, effectiveConsentRevision: null };
  }, [consentState, embeddingCatalog, revokedFloor]);

  // When neither the summary nor the list could be read this time, a cached consent must not be
  // shown as current. A revocation confirmed by this client stays in effect.
  const consentUnknown = useMemo(() => {
    if (consentError === null) return false;
    if (embeddingCatalog !== null && embeddingCatalogError === null) return false;
    const newestSeen = Math.max(
      consentState?.consent_revision ?? 0,
      embeddingCatalog?.consent_revision ?? 0,
    );
    return !(revokedFloor > 0 && newestSeen <= revokedFloor);
  }, [consentError, consentState, embeddingCatalog, embeddingCatalogError, revokedFloor]);
  const effectiveConsent = consentUnknown ? null : cachedConsent;

  // Synthesize the one catalog view passed downstream: every remote's `consented` flag and the
  // catalog's consent summary are derived solely from `effectiveConsent` by `spec_id` (§18.3).
  const derivedCatalog = useMemo<EmbeddingCatalogView | null>(() => {
    if (!embeddingCatalog) return null;
    return {
      ...embeddingCatalog,
      consent: effectiveConsent,
      consent_revision: effectiveConsentRevision ?? embeddingCatalog.consent_revision,
      remotes: embeddingCatalog.remotes.map((r) => ({
        ...r,
        consented: effectiveConsent !== null && r.spec_id === effectiveConsent.spec_id,
      })),
    };
  }, [effectiveConsent, effectiveConsentRevision, embeddingCatalog]);

  const runtimeSync = useMemo(
    () =>
      analyzeEmbeddingRuntimeSync({
        catalog: derivedCatalog,
        catalogError: embeddingCatalogError,
        status: embeddingStatusError ? null : embeddingStatus,
        statusLoading: embeddingStatusLoading,
        statusError: embeddingStatusError,
        reloadingRuntime,
        consentUnknown,
      }),
    [
      consentUnknown,
      derivedCatalog,
      embeddingCatalogError,
      embeddingStatus,
      embeddingStatusError,
      embeddingStatusLoading,
      reloadingRuntime,
    ],
  );

  const handleMutationError = useCallback(
    (
      rawErr: unknown,
      opts: {
        refreshSources?: boolean;
        refreshEmbedding?: boolean;
        suppressToastForInvalid?: boolean;
      } = {},
    ): AppError => {
      const err = toMutationError(rawErr);

      // §18.3: 取消验证：不报错，保持原样。
      if (err.kind === "presence_cancelled") {
        return err;
      }

      if (err.kind === "outcome_unknown") {
        const msg = presentAppError(err).body;
        onOutcomeUnknown(msg);
        onSettingsMutationComplete();
        if (opts.refreshSources) void loadSources();
        if (opts.refreshEmbedding) {
          void loadEmbeddingCatalog();
          void loadEmbeddingStatus();
          void loadConsentSummary();
        }
        return err;
      }

      if (err.code === "remote_still_active") {
        const msg = "没能先停用当前在线供应商，没有提交同意，可以刷新后重试。";
        onToast(msg, "warning", { neutralWhenMasked: msg });
        onSettingsMutationComplete();
        if (opts.refreshEmbedding) {
          void loadEmbeddingCatalog();
          void loadEmbeddingStatus();
          void loadConsentSummary();
        }
        return err;
      }

      if (err.code === "remote_state_unknown") {
        const msg = "没能确认后台服务现在有没有在用这个供应商，没有提交同意，可以刷新后再试。";
        onToast(msg, "warning", { neutralWhenMasked: msg });
        onSettingsMutationComplete();
        if (opts.refreshEmbedding) {
          void loadEmbeddingCatalog();
          void loadEmbeddingStatus();
          void loadConsentSummary();
        }
        return err;
      }

      if (err.code === "settings_changed" || err.code === "config_changed") {
        const msg = "设置在别处变了，已重新读取最新状态，请核对后再操作。";
        onToast(msg, "warning", { neutralWhenMasked: msg });
        onSettingsMutationComplete();
        if (opts.refreshSources) void loadSources();
        if (opts.refreshEmbedding) {
          void loadEmbeddingCatalog();
          void loadEmbeddingStatus();
          void loadConsentSummary();
        }
        return err;
      }

      if (isConnectionOrProtocolError(err)) {
        onConnectionIssue(err);
      }

      if (opts.suppressToastForInvalid && err.kind === "invalid_request") {
        return err;
      }

      const presented = presentAppError(err);
      onToast(presented.body, err.kind === "route_not_found" ? "warning" : "error", {
        neutralWhenMasked: presented.body,
      });
      return err;
    },
    [
      loadConsentSummary,
      loadEmbeddingCatalog,
      loadEmbeddingStatus,
      loadSources,
      onConnectionIssue,
      onOutcomeUnknown,
      onSettingsMutationComplete,
      onToast,
    ],
  );

  // -------------------------------------------------------------------------
  // Mutations (§17.4, §18.2, §18.3)
  // -------------------------------------------------------------------------

  // Blocker 6: send ONLY the field the user clicked (`null` for the untouched field).
  const updateAccessPolicy = useCallback(
    async (patch: {
      agent_mode: AgentAccessModeView | null;
      require_terminal: boolean | null;
    }) => {
      if (busyRef.current || !accessPolicy) return;
      if (patch.agent_mode === null && patch.require_terminal === null) return;
      if (
        (patch.agent_mode === null || patch.agent_mode === accessPolicy.agent_mode) &&
        (patch.require_terminal === null ||
          patch.require_terminal === accessPolicy.require_terminal)
      ) {
        return;
      }
      setBusy(true);
      try {
        const updated = await transport.setAccessPolicy({
          expected: {
            agent_mode: accessPolicy.agent_mode,
            require_terminal: accessPolicy.require_terminal,
          },
          agent_mode: patch.agent_mode,
          require_terminal: patch.require_terminal,
        });
        onAccessPolicyUpdated(updated);
        onSettingsMutationComplete();

        let msg: string;
        if (patch.agent_mode !== null && updated.agent_mode !== accessPolicy.agent_mode) {
          msg = `Agent 现在是「${agentAccessModeLabel(updated.agent_mode)}」。`;
        } else if (
          patch.require_terminal !== null &&
          updated.require_terminal !== accessPolicy.require_terminal
        ) {
          msg = updated.require_terminal
            ? "已开启「看正文前先验证」。"
            : "已关闭「看正文前先验证」。";
        } else {
          msg = "访问设置已是当前状态，没有改动。";
        }
        onToast(msg, "success", { neutralWhenMasked: msg });
      } catch (rawErr) {
        handleMutationError(rawErr);
      } finally {
        setBusy(false);
      }
    },
    [
      accessPolicy,
      handleMutationError,
      onAccessPolicyUpdated,
      onSettingsMutationComplete,
      onToast,
      setBusy,
      transport,
    ],
  );

  const toggleSourceEnabled = useCallback(
    async (src: SourceStatusView) => {
      if (busyRef.current) return;
      const targetEnabled = !src.enabled;
      setBusy(true);
      try {
        const updated = await transport.setSourceEnabled({
          provider: src.provider,
          enabled: targetEnabled,
          expected: {
            enabled: src.enabled,
            root_dir: src.root_dir,
            is_default_dir: src.is_default_dir,
          },
        });
        setSources((prev) =>
          prev
            ? {
                sources: prev.sources.map((item) =>
                  item.provider === updated.provider ? updated : item,
                ),
              }
            : prev,
        );
        onSettingsMutationComplete();
        void loadSources();
        const msg = updated.enabled
          ? `${updated.display_name} 已启用，正在补上停用期间的对话。`
          : `${updated.display_name} 已停用，旧对话仍然能搜。`;
        onToast(msg, "success", { neutralWhenMasked: msg });
      } catch (rawErr) {
        handleMutationError(rawErr, { refreshSources: true });
      } finally {
        setBusy(false);
      }
    },
    [handleMutationError, loadSources, onSettingsMutationComplete, onToast, setBusy, transport],
  );

  const pickSourceDir = useCallback(
    async (src: SourceStatusView) => {
      if (busyRef.current) return;
      setBusy(true);
      try {
        const outcome = await transport.pickAndSetSourceDir({
          provider: src.provider,
          expected: {
            enabled: src.enabled,
            root_dir: src.root_dir,
            is_default_dir: src.is_default_dir,
          },
        });
        if (outcome.outcome === "cancelled") {
          return;
        }
        const updated = outcome.source;
        setSources((prev) =>
          prev
            ? {
                sources: prev.sources.map((item) =>
                  item.provider === updated.provider ? updated : item,
                ),
              }
            : prev,
        );
        onSettingsMutationComplete();
        void loadSources();
        const msg = `${updated.display_name} 目录已改，旧对话都还在。`;
        onToast(msg, "success", { neutralWhenMasked: msg });
      } catch (rawErr) {
        handleMutationError(rawErr, { refreshSources: true });
      } finally {
        setBusy(false);
      }
    },
    [handleMutationError, loadSources, onSettingsMutationComplete, onToast, setBusy, transport],
  );

  const resetSourceDir = useCallback(
    async (src: SourceStatusView) => {
      if (busyRef.current) return;
      setBusy(true);
      try {
        const updated = await transport.resetSourceDir({
          provider: src.provider,
          expected: {
            enabled: src.enabled,
            root_dir: src.root_dir,
            is_default_dir: src.is_default_dir,
          },
        });
        setSources((prev) =>
          prev
            ? {
                sources: prev.sources.map((item) =>
                  item.provider === updated.provider ? updated : item,
                ),
              }
            : prev,
        );
        onSettingsMutationComplete();
        void loadSources();
        const msg = `${updated.display_name} 已恢复默认目录。`;
        onToast(msg, "success", { neutralWhenMasked: msg });
      } catch (rawErr) {
        handleMutationError(rawErr, { refreshSources: true });
      } finally {
        setBusy(false);
      }
    },
    [handleMutationError, loadSources, onSettingsMutationComplete, onToast, setBusy, transport],
  );

  const expectedEmbeddingConfig = useCallback((): ExpectedEmbeddingConfigInput | null => {
    if (!derivedCatalog) return null;
    return {
      state: derivedCatalog.config.state,
      active_profile: derivedCatalog.config.active_profile,
      active_model: derivedCatalog.config.active_model,
    };
  }, [derivedCatalog]);

  // Blocker 8: invalidate in-flight downloadStatus polls both on send and on response arrival.
  const startModelDownload = useCallback(
    async (model: BuiltinModelView) => {
      if (busyRef.current) return;
      setBusy(true);
      downloadSeqRef.current += 1;
      try {
        const nextStatus = await transport.startModelDownload({
          model: model.name,
          expected_state: model.state,
        });
        downloadSeqRef.current += 1;
        prevDownloadStateRef.current = nextStatus.state;
        setDownloadStatus(nextStatus);
        onSettingsMutationComplete();

        if (nextStatus.state === "completed") {
          void loadEmbeddingCatalog();
          void loadEmbeddingStatus();
          const msg = `${nextStatus.model} 已下载完成，核对无误。`;
          onToast(msg, "success", { neutralWhenMasked: msg });
        } else if (nextStatus.state === "failed") {
          void loadEmbeddingCatalog();
          const msg = `${nextStatus.model} 下载失败：${nextStatus.message}`;
          onToast(msg, "error", { neutralWhenMasked: msg });
        } else {
          const msg =
            model.state === "incomplete"
              ? `已继续下载 ${model.name}。`
              : `开始下载 ${model.name}。`;
          onToast(msg, "success", { neutralWhenMasked: msg });
        }
      } catch (rawErr) {
        handleMutationError(rawErr, { refreshEmbedding: true });
      } finally {
        setBusy(false);
      }
    },
    [
      handleMutationError,
      loadEmbeddingCatalog,
      loadEmbeddingStatus,
      onSettingsMutationComplete,
      onToast,
      setBusy,
      transport,
    ],
  );

  // Blocker 8: invalidate stale polls before & after pause; show a single truthful toast per state.
  const pauseModelDownload = useCallback(async () => {
    if (busyRef.current) return;
    setBusy(true);
    downloadSeqRef.current += 1;
    try {
      const nextStatus = await transport.pauseModelDownload();
      downloadSeqRef.current += 1;
      prevDownloadStateRef.current = nextStatus.state;
      setDownloadStatus(nextStatus);
      void loadEmbeddingCatalog();

      if (nextStatus.state === "completed") {
        void loadEmbeddingStatus();
        const msg = `${nextStatus.model} 已下载完成，核对无误。`;
        onToast(msg, "success", { neutralWhenMasked: msg });
      } else if (nextStatus.state === "failed") {
        const msg = `${nextStatus.model} 下载失败：${nextStatus.message}`;
        onToast(msg, "error", { neutralWhenMasked: msg });
      } else if (nextStatus.state === "downloading") {
        const msg = "下载仍在进行中。";
        onToast(msg, "warning", { neutralWhenMasked: msg });
      } else {
        const msg = "已暂停下载，之后可以接着下。";
        onToast(msg, "success", { neutralWhenMasked: msg });
      }
    } catch (rawErr) {
      handleMutationError(rawErr, { refreshEmbedding: true });
    } finally {
      setBusy(false);
    }
  }, [
    handleMutationError,
    loadEmbeddingCatalog,
    loadEmbeddingStatus,
    onToast,
    setBusy,
    transport,
  ]);

  const useBuiltinModel = useCallback(
    async (model: BuiltinModelView) => {
      if (busyRef.current) return;
      if (model.state !== "ready") {
        const msg = "要先下载这个模型，下载完成后再启用。";
        onToast(msg, "warning", { neutralWhenMasked: msg });
        return;
      }
      // Allow retrying if config selects this model while daemon runtime is out of sync (Blocker 3).
      if (model.in_use && runtimeSync.kind === "matched") return;
      const expected = expectedEmbeddingConfig();
      if (!expected) return;
      setBusy(true);
      try {
        const res = await transport.useBuiltinModel({
          model: model.name,
          expected_config: expected,
        });
        const notice = formatDaemonReloadNotice("builtin", model.name, res.daemon);
        onToast(notice.message, notice.severity, { neutralWhenMasked: notice.message });
        onSettingsMutationComplete();
        void loadEmbeddingCatalog();
        void loadEmbeddingStatus({ markReloading: res.daemon === "reloaded" });
      } catch (rawErr) {
        handleMutationError(rawErr, { refreshEmbedding: true });
      } finally {
        setBusy(false);
      }
    },
    [
      expectedEmbeddingConfig,
      handleMutationError,
      loadEmbeddingCatalog,
      loadEmbeddingStatus,
      onSettingsMutationComplete,
      onToast,
      runtimeSync.kind,
      setBusy,
      transport,
    ],
  );

  // Blocker 3: only skip if BOTH config AND runtime confirm off; works even when list failed (`expected_config: null`).
  const disableEmbedding = useCallback(async () => {
    if (busyRef.current) return;
    if (
      isKeywordOnlyConfirmed(
        derivedCatalog,
        embeddingStatusError ? null : embeddingStatus,
        embeddingStatusError,
      )
    ) {
      return;
    }
    const expected = expectedEmbeddingConfig();
    setBusy(true);
    try {
      const res = await transport.disableEmbedding({ expected_config: expected });
      const notice = formatDaemonReloadNotice("disable", "", res.daemon);
      onToast(notice.message, notice.severity, { neutralWhenMasked: notice.message });
      onSettingsMutationComplete();
      void loadEmbeddingCatalog();
      void loadEmbeddingStatus({ markReloading: res.daemon === "reloaded" });
    } catch (rawErr) {
      handleMutationError(rawErr, { refreshEmbedding: true });
    } finally {
      setBusy(false);
    }
  }, [
    derivedCatalog,
    embeddingStatus,
    embeddingStatusError,
    expectedEmbeddingConfig,
    handleMutationError,
    loadEmbeddingCatalog,
    loadEmbeddingStatus,
    onSettingsMutationComplete,
    onToast,
    setBusy,
    transport,
  ]);

  const saveRemoteProvider = useCallback(
    async (input: SaveRemoteProviderInput): Promise<SaveRemoteOutcome> => {
      if (busyRef.current) {
        return { ok: false };
      }
      setBusy(true);
      try {
        const saved = await transport.saveRemoteProvider(input);
        onSettingsMutationComplete();
        await loadEmbeddingCatalog();
        const notice = withOldKeyRetainedNote(
          { message: "配置已保存，还没有联网。", severity: "success" },
          saved.old_key_retained,
        );
        onToast(notice.message, notice.severity, { neutralWhenMasked: notice.message });
        return { ok: true, remote: saved };
      } catch (rawErr) {
        const err = handleMutationError(rawErr, {
          refreshEmbedding: true,
          suppressToastForInvalid: true,
        });
        return { ok: false, error: err };
      } finally {
        setBusy(false);
      }
    },
    [
      handleMutationError,
      loadEmbeddingCatalog,
      onSettingsMutationComplete,
      onToast,
      setBusy,
      transport,
    ],
  );

  // Blocker 1: consent NEVER starts sending automatically; toast is always "已同意，还没有启用。".
  const grantRemoteConsent = useCallback(
    async (input: GrantRemoteConsentInput): Promise<boolean> => {
      if (busyRef.current) return false;
      setBusy(true);
      try {
        const summary = await transport.grantRemoteConsent(input);
        catalogSeqRef.current += 1;
        statusSeqRef.current += 1;
        consentSeqRef.current += 1;
        const nextFloor = Math.min(revokedFloorRef.current, summary.revision - 1);
        revokedFloorRef.current = nextFloor;
        setRevokedFloor(nextFloor);
        setConsentState({ consent: summary, consent_revision: summary.revision });
        setConsentError(null);
        onSettingsMutationComplete();
        await loadEmbeddingCatalog();
        void loadEmbeddingStatus({ markReloading: true });
        void loadConsentSummary();
        const msg = "已同意，还没有启用。";
        onToast(msg, "success", { neutralWhenMasked: msg });
        return true;
      } catch (rawErr) {
        handleMutationError(rawErr, { refreshEmbedding: true });
        return false;
      } finally {
        setBusy(false);
      }
    },
    [
      handleMutationError,
      loadConsentSummary,
      loadEmbeddingCatalog,
      loadEmbeddingStatus,
      onSettingsMutationComplete,
      onToast,
      setBusy,
      transport,
    ],
  );

  // Task 7: bind `expected_consent_revision` shown to the user.
  const useRemoteProvider = useCallback(
    async (remote: RemoteProfileView) => {
      if (busyRef.current) return;
      const expected = expectedEmbeddingConfig();
      const consentRev = effectiveConsentRevision ?? derivedCatalog?.consent_revision ?? null;
      if (!expected || consentRev === null) return;
      setBusy(true);
      try {
        const res = await transport.useRemoteProvider({
          profile: remote.profile,
          expected_spec_id: remote.spec_id,
          expected_consent_revision: consentRev,
          expected_config: expected,
        });
        const notice = formatDaemonReloadNotice("remote", remote.host, res.daemon);
        onToast(notice.message, notice.severity, { neutralWhenMasked: notice.message });
        onSettingsMutationComplete();
        void loadEmbeddingCatalog();
        void loadEmbeddingStatus({ markReloading: res.daemon === "reloaded" });
        void loadConsentSummary();
      } catch (rawErr) {
        handleMutationError(rawErr, { refreshEmbedding: true });
      } finally {
        setBusy(false);
      }
    },
    [
      derivedCatalog?.consent_revision,
      effectiveConsentRevision,
      expectedEmbeddingConfig,
      handleMutationError,
      loadConsentSummary,
      loadEmbeddingCatalog,
      loadEmbeddingStatus,
      onSettingsMutationComplete,
      onToast,
      setBusy,
      transport,
    ],
  );

  // Blocker 2 & Blocker 3: always callable (even if list/consent read failed), applies confirmed
  // revocation immediately, and discards any earlier in-flight responses.
  const revokeRemoteConsent = useCallback(async () => {
    if (busyRef.current) return;
    setBusy(true);
    try {
      const res = await transport.revokeRemoteConsent({
        expected_consent_revision: effectiveConsentRevision,
      });

      if (res.revoked) {
        // Invalidate every earlier in-flight read and record revision floor so stale data never
        // overwrites the confirmed revocation (§18.3).
        catalogSeqRef.current += 1;
        statusSeqRef.current += 1;
        consentSeqRef.current += 1;
        const nextFloor = Math.max(revokedFloorRef.current, res.revision);
        revokedFloorRef.current = nextFloor;
        setRevokedFloor(nextFloor);

        setConsentState({ consent: null, consent_revision: res.revision });
        setConsentError(null);
        setEmbeddingCatalog((prev) =>
          prev
            ? {
                ...prev,
                consent: null,
                consent_revision: res.revision,
                config: res.turned_off
                  ? {
                      state: "off",
                      reason: null,
                      reason_message: null,
                      active_profile: null,
                      active_model: null,
                    }
                  : prev.config,
                remotes: prev.remotes.map((r) => ({
                  ...r,
                  consented: false,
                  in_use: res.turned_off ? false : r.in_use,
                })),
              }
            : prev,
        );
        setEmbeddingStatus((prev) => {
          if (!prev) return prev;
          if (res.turned_off && res.daemon === "reloaded") {
            return {
              ...prev,
              state: { state: "off" },
              model: null,
              dimensions: null,
              remote: null,
            };
          }
          // The daemon has not confirmed that it stopped: treat its state as unknown until the
          // refresh below answers, rather than assuming it is already waiting for consent.
          return prev.remote ? null : prev;
        });
      }

      const notice = formatRevokeConsentNotice(res);
      onToast(notice.message, notice.severity, { neutralWhenMasked: notice.message });
      onSettingsMutationComplete();
      void loadConsentSummary();
      void loadEmbeddingCatalog();
      void loadEmbeddingStatus({
        markReloading: Boolean(res.turned_off && res.daemon === "reloaded"),
      });
    } catch (rawErr) {
      handleMutationError(rawErr, { refreshEmbedding: true });
    } finally {
      setBusy(false);
    }
  }, [
    effectiveConsentRevision,
    handleMutationError,
    loadConsentSummary,
    loadEmbeddingCatalog,
    loadEmbeddingStatus,
    onSettingsMutationComplete,
    onToast,
    setBusy,
    transport,
  ]);

  return {
    sources,
    sourcesLoading,
    sourcesError,
    embeddingStatus,
    embeddingStatusLoading,
    embeddingStatusError,
    reloadingRuntime,
    runtimeSync,
    embeddingCatalog: derivedCatalog,
    embeddingCatalogLoading,
    embeddingCatalogError,
    consentState,
    consentLoading,
    consentError,
    consentUnknown,
    effectiveConsent,
    effectiveConsentRevision,
    downloadStatus,
    settingsBusy,
    reloadSources: loadSources,
    reloadEmbeddingCatalog: loadEmbeddingCatalog,
    reloadEmbeddingStatus: loadEmbeddingStatus,
    reloadConsentSummary: loadConsentSummary,
    updateAccessPolicy,
    toggleSourceEnabled,
    pickSourceDir,
    resetSourceDir,
    startModelDownload,
    pauseModelDownload,
    useBuiltinModel,
    disableEmbedding,
    saveRemoteProvider,
    grantRemoteConsent,
    useRemoteProvider,
    revokeRemoteConsent,
  };
}
