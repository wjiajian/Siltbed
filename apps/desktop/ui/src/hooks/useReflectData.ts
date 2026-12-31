import { useCallback, useEffect, useLayoutEffect, useRef, useState } from "react";
import type { DesktopTransport } from "../api/types";
import type { ToastOptions } from "../App";
import type {
  AppError,
  GrantReflectConsentInput,
  ReflectApiEngineView,
  ReflectEnginesView,
  ReflectLocalAgentKindView,
  ReflectSourceProviderView,
  ReflectStatusView,
  SaveReflectApiInput,
} from "../bindings";
import {
  isConnectionOrProtocolError,
  presentAppError,
  toMutationError,
  toReadError,
} from "../utils/error";
import {
  formatReflectDaemonReloadNotice,
  withOldKeyRetainedNote,
  getConfiguredSourceEngineName,
  isReflectEngineSnapshotEqual,
  reflectLocalAgentLabel,
  reflectSourceLabel,
  resolveReflectEngineByName,
  shouldApplyReflectTestCancel,
  snapshotReflectEngine,
  translateReflectErrorCode,
  type ReflectEngineTestSnapshot,
} from "../utils/reflectFormat";
import {
  clearReflectApiDraft,
  createEmptyReflectApiDraftStore,
  setReflectApiDraft,
  type ReflectApiDraftStore,
  type ReflectApiFormDraft,
} from "../utils/settingsDraft";

const RUNNING_POLL_INTERVAL_MS = 3_000;

export type ReflectSourceTarget =
  | { kind: "none" }
  | { kind: "local_agent"; agentKind: ReflectLocalAgentKindView }
  | { kind: "api"; name: string; engineId: string };

export interface ReflectTestRecord {
  engineId: string;
  /** Visible engine configuration snapshot at test start; any external change invalidates it. */
  snapshot: ReflectEngineTestSnapshot | null;
  outcome:
    | {
        kind: "ok";
        elapsedMs: number;
        proposals: number;
        dropped: number;
      }
    | {
        kind: "error";
        code: string | null;
        message: string;
      }
    | {
        kind: "stale";
        message: string;
      };
}

export interface SaveReflectApiOutcome {
  ok: boolean;
  api?: ReflectApiEngineView;
  error?: AppError;
}

export interface GrantReflectConsentOutcome {
  ok: boolean;
  error?: AppError;
}

export interface UpdateAgentModelOutcome {
  ok: boolean;
  error?: AppError;
}

export interface UseReflectDataParams {
  transport: DesktopTransport;
  isConnected: boolean;
  settingsVisible: boolean;
  reflectSectionActive: boolean;
  pollTick: number;
  focusTick: number;
  reconnectToken: number;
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

function pruneStaleTestResults(
  prev: Record<string, ReflectTestRecord>,
  engines: ReflectEnginesView,
): Record<string, ReflectTestRecord> {
  const keys = Object.keys(prev);
  if (keys.length === 0) return prev;

  let changed = false;
  const next: Record<string, ReflectTestRecord> = {};
  for (const name of keys) {
    const rec = prev[name];
    if (!rec) continue;
    const current = resolveReflectEngineByName(engines, name);
    if (!current) {
      changed = true;
      continue;
    }
    const curSnapshot = snapshotReflectEngine(current);
    if (rec.outcome.kind === "stale") {
      if (
        rec.engineId !== current.engineId ||
        rec.snapshot === null ||
        !isReflectEngineSnapshotEqual(rec.snapshot, curSnapshot)
      ) {
        next[name] = { ...rec, engineId: current.engineId, snapshot: curSnapshot };
        changed = true;
      } else {
        next[name] = rec;
      }
    } else if (
      current.engineId === rec.engineId &&
      rec.snapshot !== null &&
      isReflectEngineSnapshotEqual(rec.snapshot, curSnapshot)
    ) {
      next[name] = rec;
    } else {
      changed = true;
    }
  }
  return changed ? next : prev;
}

function applyRevokedFloorToStatus(
  raw: ReflectStatusView,
  revokedFloor: number,
): ReflectStatusView {
  if (revokedFloor <= 0 || raw.consent_revision > revokedFloor) {
    return raw;
  }
  const hasSources = raw.sources.length > 0;
  return {
    ...raw,
    consent: null,
    consent_revision: Math.max(raw.consent_revision, revokedFloor),
    state:
      raw.state.state === "config_invalid"
        ? raw.state
        : hasSources
          ? { state: "awaiting_consent" }
          : { state: "off" },
    sources: raw.sources.map((s) => ({
      ...s,
      consented: false,
      consent_mismatch: false,
    })),
  };
}

function describeRunRejectedState(status: ReflectStatusView): string {
  switch (status.state.state) {
    case "off":
      return "尚未开启后台整理";
    case "config_invalid":
      return "配置有误";
    case "awaiting_consent":
      return "尚未同意后台整理";
    case "consent_mismatch":
      return "配置与当前同意不一致，请重新同意";
    case "human_only":
      return "当前处于「仅人类可见」模式";
    case "paused_pending_limit":
      return "待审提议已满，请先处理一些待审内容";
    case "paused_daily_limit":
      return "今天已达到每日整理上限";
    case "running":
      return "后台正在整理中";
    case "paused":
      return translateReflectErrorCode(status.state.reason, status.state.reason_message);
    case "idle":
      return "当前没有需要立即整理的会话";
  }
}

export function useReflectData({
  transport,
  isConnected,
  settingsVisible,
  reflectSectionActive,
  pollTick,
  focusTick,
  reconnectToken,
  onMutationBusyChange,
  onSettingsMutationComplete,
  onConnectionIssue,
  onOutcomeUnknown,
  onToast,
}: UseReflectDataParams) {
  const [status, setStatus] = useState<ReflectStatusView | null>(null);
  const [statusLoading, setStatusLoading] = useState<boolean>(false);
  const [statusError, setStatusError] = useState<AppError | null>(null);

  const [engines, setEngines] = useState<ReflectEnginesView | null>(null);
  const [enginesLoading, setEnginesLoading] = useState<boolean>(false);
  const [enginesError, setEnginesError] = useState<AppError | null>(null);

  const [mutating, setMutating] = useState<boolean>(false);
  const [testingEngine, setTestingEngine] = useState<{
    name: string;
    engineId: string | null;
  } | null>(null);
  const [cancellingTest, setCancellingTest] = useState<boolean>(false);
  const [testResults, setTestResults] = useState<Record<string, ReflectTestRecord>>({});
  const [apiDrafts, setApiDrafts] = useState<ReflectApiDraftStore>(() =>
    createEmptyReflectApiDraftStore(),
  );

  const statusSeqRef = useRef<number>(0);
  const enginesSeqRef = useRef<number>(0);
  const testStatusSeqRef = useRef<number>(0);
  const testCallSeqRef = useRef<number>(0);
  const activeTestSeqRef = useRef<number | null>(null);
  const activeTestStartSnapshotRef = useRef<{
    name: string;
    snapshot: ReflectEngineTestSnapshot | null;
  } | null>(null);
  const cancellingTestRef = useRef<boolean>(false);
  const engineChangeGenRef = useRef<Record<string, number>>({});
  const hasStatusRef = useRef<boolean>(false);
  const hasEnginesRef = useRef<boolean>(false);
  const mutatingRef = useRef<boolean>(false);
  const testingEngineRef = useRef<{ name: string; engineId: string | null } | null>(null);
  const revokedFloorRef = useRef<number>(0);
  const enginesRef = useRef<ReflectEnginesView | null>(null);
  const statusErrorRef = useRef<AppError | null>(null);
  const enginesErrorRef = useRef<AppError | null>(null);
  const mountedRef = useRef<boolean>(true);
  const reflectSectionActiveRef = useRef<boolean>(reflectSectionActive);

  useLayoutEffect(() => {
    enginesRef.current = engines;
  }, [engines]);

  useLayoutEffect(() => {
    testingEngineRef.current = testingEngine;
  }, [testingEngine]);

  useLayoutEffect(() => {
    statusErrorRef.current = statusError;
    enginesErrorRef.current = enginesError;
    reflectSectionActiveRef.current = reflectSectionActive;
  }, [enginesError, reflectSectionActive, statusError]);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
      if (mutatingRef.current) {
        mutatingRef.current = false;
        onMutationBusyChange(false);
      }
    };
  }, [onMutationBusyChange]);

  const setBusy = useCallback(
    (next: boolean) => {
      mutatingRef.current = next;
      if (mountedRef.current) {
        setMutating(next);
      }
      onMutationBusyChange(next);
    },
    [onMutationBusyChange],
  );

  const loadStatus = useCallback(async () => {
    const seq = ++statusSeqRef.current;
    if (!hasStatusRef.current) {
      setStatusLoading(true);
    }
    try {
      const raw = await transport.reflectStatus();
      if (!mountedRef.current || seq !== statusSeqRef.current) return;
      hasStatusRef.current = true;
      setStatus(applyRevokedFloorToStatus(raw, revokedFloorRef.current));
      setStatusError(null);
    } catch (rawErr) {
      if (!mountedRef.current || seq !== statusSeqRef.current) return;
      const err = toReadError(rawErr);
      setStatus(null);
      setStatusError(err);
      if (isConnectionOrProtocolError(err)) {
        onConnectionIssue(err);
      }
    } finally {
      if (mountedRef.current && seq === statusSeqRef.current) {
        setStatusLoading(false);
      }
    }
  }, [onConnectionIssue, transport]);

  const loadEngines = useCallback(async () => {
    const seq = ++enginesSeqRef.current;
    if (!hasEnginesRef.current) {
      setEnginesLoading(true);
    }
    try {
      const data = await transport.reflectEngines();
      if (!mountedRef.current || seq !== enginesSeqRef.current) return;
      hasEnginesRef.current = true;
      enginesRef.current = data;
      // If an in-flight test is running and external config changed any visible field, bump
      // its change generation immediately so even a transient A -> B -> A change invalidates it.
      const activeStart = activeTestStartSnapshotRef.current;
      if (activeStart && activeStart.snapshot !== null) {
        const liveNow = resolveReflectEngineByName(data, activeStart.name);
        if (
          liveNow === null ||
          !isReflectEngineSnapshotEqual(activeStart.snapshot, snapshotReflectEngine(liveNow))
        ) {
          engineChangeGenRef.current[activeStart.name] =
            (engineChangeGenRef.current[activeStart.name] ?? 0) + 1;
        }
      }
      setEngines(data);
      setEnginesError(null);
      setTestResults((prev) => pruneStaleTestResults(prev, data));
    } catch (rawErr) {
      if (!mountedRef.current || seq !== enginesSeqRef.current) return;
      const err = toReadError(rawErr);
      setEngines(null);
      setEnginesError(err);
      if (isConnectionOrProtocolError(err)) {
        onConnectionIssue(err);
      }
    } finally {
      if (mountedRef.current && seq === enginesSeqRef.current) {
        setEnginesLoading(false);
      }
    }
  }, [onConnectionIssue, transport]);

  const syncTestStatus = useCallback(async () => {
    const seq = ++testStatusSeqRef.current;
    try {
      const st = await transport.reflectTestStatus();
      if (!mountedRef.current || seq !== testStatusSeqRef.current) return;
      if (st.state === "running") {
        setTestingEngine((prev) =>
          prev && prev.name === st.engine_name
            ? prev
            : { name: st.engine_name, engineId: null },
        );
      } else if (activeTestSeqRef.current === null) {
        setTestingEngine(null);
      }
    } catch {
      // Non-fatal: older daemon/client builds or transient reads don't override active UI test.
    }
  }, [transport]);

  // Load status whenever Settings becomes visible while connected.
  // `reflectEngines` (`silt reflect engines --json`) is ONLY fetched when entering the "reflect"
  // section so opening Settings -> Agent 访问 never spawns `silt reflect` unnecessarily (§11.5).
  const prevSettingsVisibleRef = useRef<boolean>(false);
  useEffect(() => {
    if (!isConnected || !settingsVisible) {
      prevSettingsVisibleRef.current = false;
      return;
    }
    if (!prevSettingsVisibleRef.current) {
      prevSettingsVisibleRef.current = true;
      void loadStatus();
    }
  }, [isConnected, loadStatus, settingsVisible]);

  const prevReflectActiveRef = useRef<boolean>(false);
  useEffect(() => {
    if (!isConnected || !settingsVisible || !reflectSectionActive) {
      prevReflectActiveRef.current = false;
      return;
    }
    if (!prevReflectActiveRef.current) {
      prevReflectActiveRef.current = true;
      void loadStatus();
      void loadEngines();
      void syncTestStatus();
    }
  }, [isConnected, loadEngines, loadStatus, reflectSectionActive, settingsVisible, syncTestStatus]);

  // 15s Settings poll tick: refresh status while Settings is visible.
  const lastPollTickRef = useRef<number>(pollTick);
  useEffect(() => {
    if (pollTick === lastPollTickRef.current) return;
    lastPollTickRef.current = pollTick;
    if (!isConnected || !settingsVisible) return;
    void loadStatus();
  }, [isConnected, loadStatus, pollTick, settingsVisible]);

  // Focus tick: refresh status (+ engines & testStatus if reflect section is active).
  const lastFocusTickRef = useRef<number>(focusTick);
  useEffect(() => {
    if (focusTick === lastFocusTickRef.current) return;
    lastFocusTickRef.current = focusTick;
    if (!isConnected || !settingsVisible) return;
    void loadStatus();
    if (reflectSectionActiveRef.current) {
      void loadEngines();
      void syncTestStatus();
    }
  }, [focusTick, isConnected, loadEngines, loadStatus, settingsVisible, syncTestStatus]);

  // Reconnect recovery: only retry endpoints that previously failed.
  const lastReconnectRef = useRef<number>(reconnectToken);
  useEffect(() => {
    if (reconnectToken === lastReconnectRef.current) return;
    lastReconnectRef.current = reconnectToken;
    if (!isConnected || !settingsVisible) return;
    if (statusErrorRef.current) {
      void loadStatus();
    }
    if (reflectSectionActiveRef.current && enginesErrorRef.current) {
      void loadEngines();
    }
  }, [isConnected, loadEngines, loadStatus, reconnectToken, settingsVisible]);

  // Poll status every 3s while actively running and viewing the reflect section.
  const isRunning = status?.state.state === "running";
  useEffect(() => {
    if (!isConnected || !settingsVisible || !reflectSectionActive || !isRunning) {
      return;
    }
    const id = window.setInterval(() => {
      void loadStatus();
    }, RUNNING_POLL_INTERVAL_MS);
    return () => window.clearInterval(id);
  }, [isConnected, isRunning, loadStatus, reflectSectionActive, settingsVisible]);

  const handleMutationError = useCallback(
    (
      rawErr: unknown,
      opts: { suppressToastForInvalid?: boolean } = {},
    ): AppError => {
      const err = toMutationError(rawErr);

      if (err.kind === "presence_cancelled") {
        return err;
      }

      if (err.kind === "outcome_unknown") {
        const msg = presentAppError(err).body;
        onOutcomeUnknown(msg);
        onSettingsMutationComplete();
        void loadStatus();
        if (reflectSectionActiveRef.current) {
          void loadEngines();
        }
        return err;
      }

      if (
        err.code === "settings_changed" ||
        err.code === "config_changed" ||
        err.code === "reflect_engine_mismatch"
      ) {
        const msg = "设置在别处变了，已重新读取最新状态，请核对后再操作。";
        onToast(msg, "warning", { neutralWhenMasked: msg });
        onSettingsMutationComplete();
        void loadStatus();
        if (reflectSectionActiveRef.current) {
          void loadEngines();
        }
        return err;
      }

      if (isConnectionOrProtocolError(err)) {
        onConnectionIssue(err);
      }

      if (opts.suppressToastForInvalid && err.kind === "invalid_request") {
        return err;
      }

      const body =
        err.code && err.kind !== "route_not_found"
          ? translateReflectErrorCode(err.code, err.message)
          : presentAppError(err).body;
      onToast(body, err.kind === "route_not_found" ? "warning" : "error", {
        neutralWhenMasked: body,
      });
      return err;
    },
    [
      loadEngines,
      loadStatus,
      onConnectionIssue,
      onOutcomeUnknown,
      onSettingsMutationComplete,
      onToast,
    ],
  );

  const getEngineChangeGen = useCallback((engineName: string): number => {
    return engineChangeGenRef.current[engineName] ?? 0;
  }, []);

  const bumpEngineChangeGen = useCallback((engineName: string): void => {
    engineChangeGenRef.current[engineName] = (engineChangeGenRef.current[engineName] ?? 0) + 1;
    setTestResults((prev) => {
      if (!Object.prototype.hasOwnProperty.call(prev, engineName)) return prev;
      const next = { ...prev };
      delete next[engineName];
      return next;
    });
  }, []);

  // -------------------------------------------------------------------------
  // Mutations (§11.2, §11.3)
  // -------------------------------------------------------------------------

  const assignSource = useCallback(
    async (provider: ReflectSourceProviderView, target: ReflectSourceTarget): Promise<boolean> => {
      const curEngines = enginesRef.current;
      if (mutatingRef.current || !curEngines) return false;

      const curName = getConfiguredSourceEngineName(curEngines, provider);
      const curResolved = resolveReflectEngineByName(curEngines, curName);

      setBusy(true);
      try {
        let targetEngineName: string | null = null;
        let targetEngineId: string | null = null;
        let targetLabel = "不整理";

        if (target.kind === "local_agent") {
          const agentEntry = curEngines.agents.find((a) => a.kind === target.agentKind);
          if (!agentEntry) {
            return false;
          }
          if (agentEntry.configured) {
            targetEngineName = agentEntry.configured.name;
            targetEngineId = agentEntry.configured.engine_id;
          } else if (agentEntry.detected) {
            // Agent is installed locally but not yet written into config.toml: create it first.
            bumpEngineChangeGen(target.agentKind);
            const created = await transport.setReflectAgent({
              kind: target.agentKind,
              model: null,
              expected_engine_id: null,
            });
            if (created.agent.name !== target.agentKind) {
              bumpEngineChangeGen(created.agent.name);
            }
            targetEngineName = created.agent.name;
            targetEngineId = created.agent.engine_id;
          } else {
            return false;
          }
          targetLabel = reflectLocalAgentLabel(target.agentKind);
        } else if (target.kind === "api") {
          targetEngineName = target.name;
          targetEngineId = target.engineId;
          const api = curEngines.apis.find((a) => a.name === target.name);
          targetLabel = api ? api.host : target.name;
        }

        const res = await transport.assignReflectSource({
          source: provider,
          engine_name: targetEngineName,
          expected_current_engine_name: curName,
          expected_current_engine_id: curResolved?.engineId ?? null,
          expected_target_engine_id: targetEngineId,
        });

        const summary =
          targetEngineName === null
            ? `${reflectSourceLabel(provider)} 已改为不整理`
            : `${reflectSourceLabel(provider)} 已改交给 ${targetLabel}`;
        const notice = formatReflectDaemonReloadNotice(summary, res.daemon);
        onToast(notice.message, notice.severity, { neutralWhenMasked: notice.message });
        onSettingsMutationComplete();
        await Promise.all([loadEngines(), loadStatus()]);
        return true;
      } catch (rawErr) {
        handleMutationError(rawErr);
        // Reload in case step 1 (setReflectAgent) succeeded before step 2 failed/cancelled.
        if (target.kind === "local_agent") {
          void loadEngines();
          void loadStatus();
        }
        return false;
      } finally {
        setBusy(false);
      }
    },
    [
      bumpEngineChangeGen,
      handleMutationError,
      loadEngines,
      loadStatus,
      onSettingsMutationComplete,
      onToast,
      setBusy,
      transport,
    ],
  );

  const updateLocalAgentModel = useCallback(
    async (
      agentKind: ReflectLocalAgentKindView,
      rawModel: string,
    ): Promise<UpdateAgentModelOutcome> => {
      const curEngines = enginesRef.current;
      if (mutatingRef.current || !curEngines) {
        return { ok: false };
      }
      const entry = curEngines.agents.find((a) => a.kind === agentKind);
      if (!entry) {
        return { ok: false };
      }
      const trimmed = rawModel.trim();
      const modelParam = trimmed.length === 0 ? null : trimmed;
      const targetEngineName = entry.configured?.name ?? agentKind;

      // Record change & clear any displayed result BEFORE awaiting so failed/unknown edits
      // also invalidate in-flight or prior test results (§11.3 fix1).
      bumpEngineChangeGen(targetEngineName);

      setBusy(true);
      try {
        const res = await transport.setReflectAgent({
          kind: agentKind,
          model: modelParam,
          expected_engine_id: entry.configured?.engine_id ?? null,
        });
        if (res.agent.name !== targetEngineName) {
          bumpEngineChangeGen(res.agent.name);
        }
        const label = reflectLocalAgentLabel(agentKind);
        const summary = modelParam
          ? `${label} 模型设置已保存`
          : `${label} 默认模型设置已保存`;
        const notice = formatReflectDaemonReloadNotice(summary, res.daemon);
        onToast(notice.message, notice.severity, { neutralWhenMasked: notice.message });
        onSettingsMutationComplete();
        await Promise.all([loadEngines(), loadStatus()]);
        return { ok: true };
      } catch (rawErr) {
        const err = handleMutationError(rawErr, { suppressToastForInvalid: true });
        return { ok: false, error: err };
      } finally {
        setBusy(false);
      }
    },
    [
      bumpEngineChangeGen,
      handleMutationError,
      loadEngines,
      loadStatus,
      onSettingsMutationComplete,
      onToast,
      setBusy,
      transport,
    ],
  );

  const saveApi = useCallback(
    async (input: SaveReflectApiInput): Promise<SaveReflectApiOutcome> => {
      if (mutatingRef.current) {
        return { ok: false };
      }
      // Record change & clear any displayed result BEFORE awaiting so toggling json_schema,
      // rotating key only, or failed/outcome_unknown saves all invalidate stale test results.
      if (input.name) {
        bumpEngineChangeGen(input.name);
      }
      setBusy(true);
      try {
        const res = await transport.saveReflectApi(input);
        if (res.api.name !== input.name) {
          bumpEngineChangeGen(res.api.name);
        }
        const summary = input.name
          ? `自定义接口 ${res.api.host} 已保存`
          : `自定义接口 ${res.api.host} 已添加`;
        const notice = withOldKeyRetainedNote(
          formatReflectDaemonReloadNotice(summary, res.daemon),
          res.old_key_retained,
        );
        onToast(notice.message, notice.severity, { neutralWhenMasked: notice.message });
        onSettingsMutationComplete();
        await Promise.all([loadEngines(), loadStatus()]);
        return { ok: true, api: res.api };
      } catch (rawErr) {
        const err = handleMutationError(rawErr, { suppressToastForInvalid: true });
        return { ok: false, error: err };
      } finally {
        setBusy(false);
      }
    },
    [
      bumpEngineChangeGen,
      handleMutationError,
      loadEngines,
      loadStatus,
      onSettingsMutationComplete,
      onToast,
      setBusy,
      transport,
    ],
  );

  const grantConsent = useCallback(
    async (input: GrantReflectConsentInput): Promise<GrantReflectConsentOutcome> => {
      if (mutatingRef.current) {
        return { ok: false };
      }
      setBusy(true);
      try {
        await transport.grantReflectConsent(input);
        // Never preemptively claim background reflection is enabled (e.g. human_only pauses it);
        // re-read live status and let the page show the authoritative daemon state (§11.3).
        const msg = "同意已保存。";
        onToast(msg, "success", { neutralWhenMasked: msg });
        onSettingsMutationComplete();
        await Promise.all([loadStatus(), loadEngines()]);
        return { ok: true };
      } catch (rawErr) {
        const err = handleMutationError(rawErr);
        return { ok: false, error: err };
      } finally {
        setBusy(false);
      }
    },
    [
      handleMutationError,
      loadEngines,
      loadStatus,
      onSettingsMutationComplete,
      onToast,
      setBusy,
      transport,
    ],
  );

  const revokeConsent = useCallback(async (): Promise<boolean> => {
    if (mutatingRef.current) return false;
    setBusy(true);
    try {
      const res = await transport.revokeReflectConsent();
      revokedFloorRef.current = Math.max(revokedFloorRef.current, res.revision);
      setStatus((prev) =>
        prev ? applyRevokedFloorToStatus(prev, revokedFloorRef.current) : prev,
      );
      const msg = "已撤销后台整理同意。";
      onToast(msg, "success", { neutralWhenMasked: msg });
      onSettingsMutationComplete();
      void loadStatus();
      if (reflectSectionActiveRef.current) {
        void loadEngines();
      }
      return true;
    } catch (rawErr) {
      handleMutationError(rawErr);
      return false;
    } finally {
      setBusy(false);
    }
  }, [
    handleMutationError,
    loadEngines,
    loadStatus,
    onSettingsMutationComplete,
    onToast,
    setBusy,
    transport,
  ]);

  const runNow = useCallback(async (): Promise<boolean> => {
    if (mutatingRef.current) return false;
    setBusy(true);
    try {
      const res = await transport.runReflectNow();
      const nextStatus = applyRevokedFloorToStatus(res.status, revokedFloorRef.current);
      hasStatusRef.current = true;
      setStatus(nextStatus);
      setStatusError(null);
      if (res.accepted) {
        const msg = "已开始整理一轮，结果以当前状态为准。";
        onToast(msg, "success", { neutralWhenMasked: msg });
      } else {
        const msg = `当前无法开始整理：${describeRunRejectedState(nextStatus)}。`;
        onToast(msg, "warning", { neutralWhenMasked: msg });
      }
      onSettingsMutationComplete();
      return res.accepted;
    } catch (rawErr) {
      handleMutationError(rawErr);
      return false;
    } finally {
      setBusy(false);
    }
  }, [handleMutationError, onSettingsMutationComplete, onToast, setBusy, transport]);

  // -------------------------------------------------------------------------
  // Engine sample test (does NOT block section/page navigation, §11.2, §11.3)
  // -------------------------------------------------------------------------

  const runEngineTest = useCallback(
    async (engineName: string, engineId: string): Promise<void> => {
      if (
        testingEngineRef.current !== null ||
        mutatingRef.current ||
        cancellingTestRef.current
      ) {
        return;
      }
      const callSeq = ++testCallSeqRef.current;
      const startChangeGen = getEngineChangeGen(engineName);
      const startResolved = enginesRef.current
        ? resolveReflectEngineByName(enginesRef.current, engineName)
        : null;
      const startSnapshot = startResolved ? snapshotReflectEngine(startResolved) : null;
      activeTestSeqRef.current = callSeq;
      activeTestStartSnapshotRef.current = { name: engineName, snapshot: startSnapshot };
      testingEngineRef.current = { name: engineName, engineId };
      setTestingEngine({ name: engineName, engineId });
      setTestResults((prev) => {
        const existing = prev[engineName];
        if (!existing || existing.outcome.kind !== "stale") return prev;
        const next = { ...prev };
        delete next[engineName];
        return next;
      });

      try {
        const res = await transport.testReflectEngine({
          engine_name: engineName,
          expected_engine_id: engineId,
        });
        if (!mountedRef.current || activeTestSeqRef.current !== callSeq) return;
        const live = enginesRef.current
          ? resolveReflectEngineByName(enginesRef.current, res.engine_name)
          : null;
        const liveSnapshot = live ? snapshotReflectEngine(live) : null;
        const snapshotChanged =
          startSnapshot !== null &&
          (liveSnapshot === null || !isReflectEngineSnapshotEqual(startSnapshot, liveSnapshot));
        // Discard late result if engine was edited locally or externally during test
        // (including json_schema / model / endpoint / engine_id changes, §11.3).
        if (
          getEngineChangeGen(engineName) !== startChangeGen ||
          (live !== null && live.engineId !== res.engine_id) ||
          snapshotChanged
        ) {
          setTestResults((prev) => ({
            ...prev,
            [res.engine_name]: {
              engineId: live?.engineId ?? res.engine_id,
              snapshot: liveSnapshot ?? startSnapshot,
              outcome: {
                kind: "stale",
                message: "配置改过了，请重新测试。",
              },
            },
          }));
          return;
        }
        setTestResults((prev) => ({
          ...prev,
          [res.engine_name]: {
            engineId: res.engine_id,
            snapshot: startSnapshot ?? liveSnapshot,
            outcome: {
              kind: "ok",
              elapsedMs: res.elapsed_ms,
              proposals: res.proposals,
              dropped: res.dropped,
            },
          },
        }));
      } catch (rawErr) {
        if (!mountedRef.current || activeTestSeqRef.current !== callSeq) return;
        const err = toMutationError(rawErr);
        if (err.kind === "presence_cancelled") {
          return;
        }
        if (err.code === "reflect_test_cancelled") {
          const msg = "已取消测试。";
          onToast(msg, "warning", { neutralWhenMasked: msg });
          return;
        }
        const live = enginesRef.current
          ? resolveReflectEngineByName(enginesRef.current, engineName)
          : null;
        const liveSnapshot = live ? snapshotReflectEngine(live) : null;
        const snapshotChanged =
          startSnapshot !== null &&
          (liveSnapshot === null || !isReflectEngineSnapshotEqual(startSnapshot, liveSnapshot));
        if (
          getEngineChangeGen(engineName) !== startChangeGen ||
          (live !== null && live.engineId !== engineId) ||
          snapshotChanged
        ) {
          setTestResults((prev) => ({
            ...prev,
            [engineName]: {
              engineId: live?.engineId ?? engineId,
              snapshot: liveSnapshot ?? startSnapshot,
              outcome: {
                kind: "stale",
                message: "配置改过了，请重新测试。",
              },
            },
          }));
          return;
        }
        if (err.kind === "outcome_unknown") {
          onOutcomeUnknown(presentAppError(err).body);
          return;
        }
        if (err.code === "settings_changed" || err.code === "config_changed") {
          const msg = "设置在别处变了，已重新读取最新状态，请核对后再测试。";
          onToast(msg, "warning", { neutralWhenMasked: msg });
          void loadEngines();
          void loadStatus();
          return;
        }
        if (isConnectionOrProtocolError(err)) {
          onConnectionIssue(err);
        }
        setTestResults((prev) => ({
          ...prev,
          [engineName]: {
            engineId,
            snapshot: startSnapshot ?? liveSnapshot,
            outcome: {
              kind: "error",
              code: err.code ?? null,
              message:
                err.code && err.kind !== "route_not_found"
                  ? translateReflectErrorCode(err.code, err.message)
                  : presentAppError(err).body,
            },
          },
        }));
      } finally {
        if (activeTestSeqRef.current === callSeq) {
          activeTestSeqRef.current = null;
          activeTestStartSnapshotRef.current = null;
          testingEngineRef.current = null;
          if (mountedRef.current) {
            setTestingEngine(null);
          }
        }
      }
    },
    [
      getEngineChangeGen,
      loadEngines,
      loadStatus,
      onConnectionIssue,
      onOutcomeUnknown,
      onToast,
      transport,
    ],
  );

  const cancelEngineTest = useCallback(async (): Promise<void> => {
    if (cancellingTestRef.current) return;
    cancellingTestRef.current = true;
    setCancellingTest(true);
    const targetSeq = activeTestSeqRef.current;
    const targetEngineName = testingEngineRef.current?.name ?? null;
    // Invalidate any in-flight syncTestStatus read started before cancel.
    ++testStatusSeqRef.current;
    try {
      const st = await transport.cancelReflectTest();
      if (!mountedRef.current) return;
      ++testStatusSeqRef.current;
      // Scope this cancel response strictly to the test invocation it targeted so a late
      // cancel reply can never clear a newer test (§11.3 fix2).
      const stillTargetsCurrent = shouldApplyReflectTestCancel({
        targetSeq,
        currentSeq: activeTestSeqRef.current,
        targetEngineName,
        currentEngineName: testingEngineRef.current?.name ?? null,
      });
      if (!stillTargetsCurrent) {
        return;
      }
      if (st.state === "idle") {
        // Immediately exit testing state and invalidate any late response from the cancelled test
        // (including tests cancelled while reading config or waiting for presence verification).
        activeTestSeqRef.current = null;
        activeTestStartSnapshotRef.current = null;
        testingEngineRef.current = null;
        setTestingEngine(null);
        const msg = "已取消测试。";
        onToast(msg, "warning", { neutralWhenMasked: msg });
      } else {
        testingEngineRef.current = { name: st.engine_name, engineId: null };
        setTestingEngine({ name: st.engine_name, engineId: null });
      }
    } catch (rawErr) {
      const err = toMutationError(rawErr);
      if (isConnectionOrProtocolError(err)) {
        onConnectionIssue(err);
      }
      const msg = presentAppError(err).body;
      onToast(msg, "error", { neutralWhenMasked: msg });
    } finally {
      cancellingTestRef.current = false;
      if (mountedRef.current) {
        setCancellingTest(false);
      }
    }
  }, [onConnectionIssue, onToast, transport]);

  const setApiDraft = useCallback((name: string | null, draft: ReflectApiFormDraft) => {
    setApiDrafts((prev) => setReflectApiDraft(prev, name, draft));
  }, []);

  const clearApiDraft = useCallback((name: string | null) => {
    setApiDrafts((prev) => clearReflectApiDraft(prev, name));
  }, []);

  const reloadAll = useCallback(() => {
    void loadStatus();
    void loadEngines();
    void syncTestStatus();
  }, [loadEngines, loadStatus, syncTestStatus]);

  return {
    status,
    statusLoading,
    statusError,
    engines,
    enginesLoading,
    enginesError,
    mutating,
    testingEngine,
    cancellingTest,
    testResults,
    apiDrafts,
    setApiDraft,
    clearApiDraft,
    reloadAll,
    reloadStatus: loadStatus,
    reloadEngines: loadEngines,
    assignSource,
    updateLocalAgentModel,
    saveApi,
    grantConsent,
    revokeConsent,
    runNow,
    runEngineTest,
    cancelEngineTest,
  };
}

export type ReflectDataController = ReturnType<typeof useReflectData>;
