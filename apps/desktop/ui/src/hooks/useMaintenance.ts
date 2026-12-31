import { useCallback, useEffect, useLayoutEffect, useRef, useState } from "react";
import type { DesktopTransport } from "../api/types";
import type { ToastOptions } from "../App";
import type {
  AppError,
  DaemonStatusView,
  MaintenanceOverviewView,
  PurgePlanView,
  PurgeResultView,
  PurgeTargetInput,
  ScanResultView,
  UndoSessionReportView,
} from "../bindings";
import {
  isConnectionOrProtocolError,
  presentAppError,
  toMutationError,
  toReadError,
} from "../utils/error";
import {
  formatMaintenanceDirError,
  formatUndoSummarySentence,
} from "../utils/maintenanceFormat";

const PURGE_ACTIVITY_POLL_MS = 500;
const PURGE_ACTIVITY_ERROR_BACKOFF_MS = [500, 1000, 2000, 3000] as const;
const PURGE_ELAPSED_TICK_MS = 1000;

export interface PurgeDialogRequest {
  target: PurgeTargetInput;
  targetHint?: string;
  initialNotice?: "plan_changed" | null;
  initialNotFound?: boolean;
}

export interface UndoDialogRequest {
  provider: string;
  nativeSessionId: string;
  sessionLabel?: string;
}

export type ActiveMaintenanceDialog =
  | (PurgeDialogRequest & {
      kind: "purge";
      instanceId: number;
      openedAtMaskSeq: number;
    })
  | (UndoDialogRequest & {
      kind: "undo";
      instanceId: number;
      openedAtMaskSeq: number;
      settled?: boolean;
      /** The last undo has an unknown outcome and the dialog is only checking what is left. */
      outcomeUnknown?: boolean;
    });

export type PurgeBannerState =
  | {
      kind: "running";
      batchId?: number;
      target: PurgeTargetInput;
      startedAtMs: number;
      elapsedSeconds: number;
    }
  | {
      kind: "purged";
      batchId?: number;
      target: PurgeTargetInput;
      result: PurgeResultView;
      discardedDraftNotice: boolean;
      cleanupRetryNote: string | null;
    }
  | {
      kind: "unknown";
      batchId?: number;
      target: PurgeTargetInput;
      checkStatus: "idle" | "checking" | "still_there" | "gone" | "error";
      checkError: string | null;
      discardedDraftNotice: boolean;
      /** Preview snapshots so confirming `gone` later can handle affected drafts & merged projects. */
      planDeletedMemoryIds?: readonly string[];
      planDeletedMemoriesTotal?: number;
      planProjectIds?: readonly string[];
      planProjectsTotal?: number;
    };

export type BackupBannerOutcome =
  | {
      kind: "created";
      fileName: string;
      timestampMs: number;
      sizeBytes: number;
    }
  | { kind: "source_corrupt" }
  | {
      kind: "unknown";
      listRefresh: "loading" | "loaded" | "failed";
      listRefreshError: string | null;
    }
  | { kind: "error"; message: string; code: string | null };

export type ScanBannerOutcome =
  | { kind: "done"; report: ScanResultView; hasEnabledSources: boolean | null }
  | { kind: "unknown" }
  | { kind: "error"; message: string; code: string | null };

export type PurgeDialogSubmitResult =
  | { status: "purged" }
  | { status: "unknown" }
  | { status: "plan_changed" }
  | { status: "not_found" }
  | { status: "cancelled" }
  | { status: "already_empty" }
  | { status: "detached" }
  | { status: "error"; error: AppError };

export type UndoDialogSubmitResult =
  | { status: "undone"; report: UndoSessionReportView }
  | { status: "plan_changed" }
  | { status: "cancelled" }
  | { status: "unknown" }
  | { status: "detached" }
  | { status: "error"; error: AppError };

export interface PurgeSettledPayload {
  batchId: number;
  kind: "purged" | "unknown";
  target: PurgeTargetInput;
  deletedMemoryIds: readonly string[] | null;
  planKnown: boolean;
  planDeletedMemoryIds: readonly string[];
  planDeletedMemoriesTotal: number;
  planProjectIds: readonly string[];
  planProjectsTotal: number;
}

type ActiveSubmission =
  | { kind: "purge"; instanceId: number }
  | { kind: "undo"; instanceId: number };

type OverviewReloadOutcome =
  | { ok: true; data: MaintenanceOverviewView }
  | { ok: false; error: AppError };

export interface UseMaintenanceParams {
  transport: DesktopTransport;
  isConnected: boolean;
  presenceGated: boolean;
  maskActivationSeq: number;
  reconnectToken: number;
  onPurgeSettled(payload: PurgeSettledPayload): { discardedDraftCount: number };
  onUndoSettled(): void;
  onRefreshDaemonStatus(): Promise<DaemonStatusView | null>;
  onConnectionIssue(err: AppError): void;
  onOutcomeUnknown(message: string): void;
  onToast(
    message: string,
    severity: "success" | "warning" | "error",
    opts?: ToastOptions,
  ): void;
  initialPurgeDialog?: PurgeDialogRequest | null;
  initialUndoDialog?: UndoDialogRequest | null;
  initialPurgeBanner?: PurgeBannerState | null;
  initialBackupResult?: BackupBannerOutcome | null;
}

/**
 * What the quarantine holds now, or `null` if nobody has managed to list it: then the reminder to
 * remove it by hand would silently get lost, so the banner must not turn into "complete" yet.
 */
function knownQuarantineEntries(
  banner: PurgeBannerState | null,
  freshOverview: MaintenanceOverviewView | null,
): string[] | null {
  if (freshOverview !== null && freshOverview.quarantine !== null) {
    return freshOverview.quarantine;
  }
  if (banner?.kind !== "purged" || banner.result.cleanup.state === "deferred") {
    return null;
  }
  const detail = banner.result.cleanup.detail;
  return detail.quarantine_listed.outcome === "done" ? detail.quarantine_entries : null;
}

function transitionPurgeBannerToComplete(
  cur: PurgeBannerState | null,
  startedAtBatchId: number,
  freshOverview: MaintenanceOverviewView | null,
): PurgeBannerState | null {
  if (!cur || cur.kind !== "purged") return cur;
  const bannerBatchId = cur.batchId ?? 0;
  if (startedAtBatchId < bannerBatchId) return cur;
  if (cur.result.cleanup.state === "complete") return cur;

  const prevDetail = cur.result.cleanup.state === "incomplete" ? cur.result.cleanup.detail : null;
  const nextQuarantine = knownQuarantineEntries(cur, freshOverview);
  if (nextQuarantine === null) return cur;
  const vectorsNotReported = prevDetail?.vectors_not_reported ?? false;

  return {
    ...cur,
    cleanupRetryNote: null,
    result: {
      ...cur.result,
      cleanup: {
        state: "complete",
        detail: {
          index_caught_up: { outcome: "done" },
          truth_wal_truncated: { outcome: "done" },
          index_wal_truncated: { outcome: "done" },
          vectors_cleaned: vectorsNotReported
            ? { outcome: "skipped", detail: { reason: "not_reported" } }
            : { outcome: "done" },
          new_backup: { outcome: "done" },
          old_backups_removed: { outcome: "done" },
          pending_flag_cleared: { outcome: "done" },
          quarantine_listed: { outcome: "done" },
          undeleted_backups: [],
          backups_unverified: false,
          quarantine_entries: nextQuarantine,
          vectors_not_reported: vectorsNotReported,
          has_quarantine_entries: nextQuarantine.length > 0,
        },
      },
    },
  };
}

export function useMaintenance({
  transport,
  isConnected,
  presenceGated,
  maskActivationSeq,
  reconnectToken,
  onPurgeSettled,
  onUndoSettled,
  onRefreshDaemonStatus,
  onConnectionIssue,
  onOutcomeUnknown,
  onToast,
  initialPurgeDialog = null,
  initialUndoDialog = null,
  initialPurgeBanner = null,
  initialBackupResult = null,
}: UseMaintenanceParams) {
  const [overview, setOverview] = useState<MaintenanceOverviewView | null>(null);
  const [overviewLoading, setOverviewLoading] = useState<boolean>(false);
  const [overviewError, setOverviewError] = useState<AppError | null>(null);

  const dialogInstanceSeqRef = useRef<number>(initialPurgeDialog || initialUndoDialog ? 1 : 0);
  const purgeBatchSeqRef = useRef<number>(initialPurgeBanner ? 1 : 0);
  // The last purge that has a result. A status read belongs to a purge only if it was sent after
  // that purge settled; one sent while the purge was still running says nothing about its cleanup.
  const settledPurgeBatchRef = useRef<number>(initialPurgeBanner ? 1 : 0);

  // Single discriminated union guarantees at most one maintenance dialog exists at any time (§20.3).
  const [activeDialogEntry, setActiveDialogEntry] = useState<ActiveMaintenanceDialog | null>(() => {
    if (initialPurgeDialog) {
      return {
        ...initialPurgeDialog,
        kind: "purge",
        instanceId: 1,
        openedAtMaskSeq: maskActivationSeq,
      };
    }
    if (initialUndoDialog) {
      return {
        ...initialUndoDialog,
        kind: "undo",
        instanceId: 1,
        openedAtMaskSeq: maskActivationSeq,
      };
    }
    return null;
  });

  const [activeSubmission, setActiveSubmission] = useState<ActiveSubmission | null>(null);
  const [purgeBanner, setPurgeBanner] = useState<PurgeBannerState | null>(() =>
    initialPurgeBanner ? { ...initialPurgeBanner, batchId: initialPurgeBanner.batchId ?? 1 } : null,
  );

  const [backupBusy, setBackupBusy] = useState<boolean>(false);
  const [backupResult, setBackupResult] = useState<BackupBannerOutcome | null>(
    initialBackupResult,
  );

  const [scanBusy, setScanBusy] = useState<boolean>(false);
  const [scanResult, setScanResult] = useState<ScanBannerOutcome | null>(null);
  const [cleanupRetryNote, setCleanupRetryNote] = useState<string | null>(null);

  const mountedRef = useRef<boolean>(true);
  const maskSeqRef = useRef<number>(maskActivationSeq);
  const presenceGatedRef = useRef<boolean>(presenceGated);
  const isConnectedRef = useRef<boolean>(isConnected);

  const overviewSeqRef = useRef<number>(0);
  const overviewErrorRef = useRef<AppError | null>(null);
  const activeSubmissionRef = useRef<ActiveSubmission | null>(null);
  const activeDialogEntryRef = useRef<ActiveMaintenanceDialog | null>(activeDialogEntry);
  const purgeBannerRef = useRef<PurgeBannerState | null>(purgeBanner);
  const activityPollTimerRef = useRef<number | null>(null);
  const unknownCheckSeqRef = useRef<number>(0);
  const unknownCheckBusyRef = useRef<boolean>(false);
  const backupBusyRef = useRef<boolean>(false);
  const backupSeqRef = useRef<number>(0);
  const scanBusyRef = useRef<boolean>(false);
  const didInitialOverviewRef = useRef<boolean>(false);
  const hadConnectedRef = useRef<boolean>(isConnected);
  const lastReconnectRef = useRef<number>(reconnectToken);

  // Synchronous setter for `purgeBanner` so immediate post-purge status reads always observe the
  // newly settled banner before React commits the next render.
  const updatePurgeBanner = useCallback(
    (
      next:
        | PurgeBannerState
        | null
        | ((cur: PurgeBannerState | null) => PurgeBannerState | null),
    ) => {
      const resolved = typeof next === "function" ? next(purgeBannerRef.current) : next;
      purgeBannerRef.current = resolved;
      setPurgeBanner(resolved);
    },
    [],
  );

  // Synchronous setter for `activeDialogEntry` so instance checks and resets never race a render.
  const updateActiveDialogEntry = useCallback(
    (
      next:
        | ActiveMaintenanceDialog
        | null
        | ((cur: ActiveMaintenanceDialog | null) => ActiveMaintenanceDialog | null),
    ) => {
      const resolved = typeof next === "function" ? next(activeDialogEntryRef.current) : next;
      activeDialogEntryRef.current = resolved;
      setActiveDialogEntry(resolved);
    },
    [],
  );

  // Synchronous derivation: any open dialog unmounts on the exact render that masking activates
  // or connection drops, clearing all preview titles, excerpts, and inputs (§20.3).
  const activeDialog: ActiveMaintenanceDialog | null =
    isConnected &&
    activeDialogEntry !== null &&
    activeDialogEntry.openedAtMaskSeq === maskActivationSeq
      ? activeDialogEntry
      : null;

  useLayoutEffect(() => {
    maskSeqRef.current = maskActivationSeq;
    presenceGatedRef.current = presenceGated;
    isConnectedRef.current = isConnected;
    activeDialogEntryRef.current = activeDialogEntry;
    purgeBannerRef.current = purgeBanner;
  }, [activeDialogEntry, isConnected, maskActivationSeq, presenceGated, purgeBanner]);

  useEffect(() => {
    overviewErrorRef.current = overviewError;
  }, [overviewError]);

  // Clear stored dialog entry when an active connection drops so reconnecting never resurrects a
  // stale pre-disconnect dialog (do NOT clear during initial bootstrap before first connection).
  useEffect(() => {
    if (isConnected) {
      hadConnectedRef.current = true;
    } else if (hadConnectedRef.current) {
      updateActiveDialogEntry(null);
    }
  }, [isConnected, updateActiveDialogEntry]);

  const stopActivityPoll = useCallback(() => {
    if (activityPollTimerRef.current !== null) {
      window.clearTimeout(activityPollTimerRef.current);
      activityPollTimerRef.current = null;
    }
  }, []);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
      stopActivityPoll();
    };
  }, [stopActivityPoll]);

  const isDialogInstanceAlive = useCallback((instanceId: number): boolean => {
    const cur = activeDialogEntryRef.current;
    return Boolean(
      cur !== null &&
        cur.instanceId === instanceId &&
        cur.openedAtMaskSeq === maskSeqRef.current &&
        isConnectedRef.current &&
        !presenceGatedRef.current,
    );
  }, []);

  /**
   * Single unified handler for an open dialog when `contentVersion` changes or after a reconnect
   * (including ordinary `daemon_unavailable` recovery, §20.3):
   * - If the dialog is currently submitting, close it (its in-flight request will report its
   *   result via App-level content-free notices because its instanceId is no longer alive).
   * - If idle, mint a fresh `instanceId` and strip `targetHint`, `sessionLabel`, `initialNotice`,
   *   and `initialNotFound` so React remounts it cleanly, clears input, and reloads the plan.
   */
  const resetActiveDialog = useCallback(
    () => {
      updateActiveDialogEntry((cur) => {
        if (!cur) return null;
        if (activeSubmissionRef.current?.instanceId === cur.instanceId) {
          return null;
        }
        // Keep an already-settled undo result visible across reconnect/content change, but strip
        // the possibly stale `sessionLabel` without unmounting the report.
        if (cur.kind === "undo" && cur.settled) {
          return { ...cur, sessionLabel: undefined };
        }
        const nextInstanceId = ++dialogInstanceSeqRef.current;
        if (cur.kind === "purge") {
          return {
            kind: "purge",
            instanceId: nextInstanceId,
            openedAtMaskSeq: cur.openedAtMaskSeq,
            target: cur.target,
            targetHint: undefined,
            initialNotice: null,
            initialNotFound: false,
          };
        }
        return {
          kind: "undo",
          instanceId: nextInstanceId,
          openedAtMaskSeq: cur.openedAtMaskSeq,
          provider: cur.provider,
          nativeSessionId: cur.nativeSessionId,
          sessionLabel: undefined,
          outcomeUnknown: cur.outcomeUnknown,
        };
      });
    },
    [updateActiveDialogEntry],
  );

  /**
   * Single place to invalidate any in-flight `checkUnknownPurge`: bumps the sequence, clears the
   * busy ref, and restores a banner stuck in `checking` back to `idle` so it can be clicked again.
   */
  const invalidateUnknownCheck = useCallback(() => {
    unknownCheckSeqRef.current += 1;
    unknownCheckBusyRef.current = false;
    updatePurgeBanner((cur) =>
      cur && cur.kind === "unknown" && cur.checkStatus === "checking"
        ? { ...cur, checkStatus: "idle", checkError: null }
        : cur,
    );
  }, [updatePurgeBanner]);

  const getCurrentPurgeBatchId = useCallback((): number => settledPurgeBatchRef.current, []);

  const markPurgeBannerDraftDiscarded = useCallback(
    (batchId: number): boolean => {
      const cur = purgeBannerRef.current;
      const matchesCurrentBanner =
        cur !== null &&
        (cur.kind === "purged" || cur.kind === "unknown") &&
        (cur.batchId ?? 0) === batchId;
      if (!matchesCurrentBanner) {
        return false;
      }
      updatePurgeBanner((prev) => {
        if (
          !prev ||
          (prev.kind !== "purged" && prev.kind !== "unknown") ||
          (prev.batchId ?? 0) !== batchId
        ) {
          return prev;
        }
        return { ...prev, discardedDraftNotice: true };
      });
      return true;
    },
    [updatePurgeBanner],
  );

  const reloadOverview = useCallback(async (): Promise<OverviewReloadOutcome> => {
    const seq = ++overviewSeqRef.current;
    const backupSeqAtStart = backupSeqRef.current;
    setOverviewLoading(true);
    setBackupResult((cur) =>
      cur && cur.kind === "unknown"
        ? { ...cur, listRefresh: "loading", listRefreshError: null }
        : cur,
    );
    try {
      const data = await transport.maintenanceOverview();
      if (!mountedRef.current || seq !== overviewSeqRef.current) {
        return { ok: true, data };
      }
      setOverview(data);
      setOverviewError(null);
      if (backupSeqAtStart === backupSeqRef.current) {
        setBackupResult((cur) => {
          if (!cur || cur.kind !== "unknown") return cur;
          if (data.backups !== null) {
            return { kind: "unknown", listRefresh: "loaded", listRefreshError: null };
          }
          return {
            kind: "unknown",
            listRefresh: "failed",
            listRefreshError: formatMaintenanceDirError(
              data.backups_error,
              data.backups_error_message,
            ),
          };
        });
      }
      return { ok: true, data };
    } catch (rawErr) {
      const err = toReadError(rawErr);
      if (!mountedRef.current || seq !== overviewSeqRef.current) {
        return { ok: false, error: err };
      }
      setOverview(null);
      setOverviewError(err);
      if (backupSeqAtStart === backupSeqRef.current) {
        setBackupResult((cur) =>
          cur && cur.kind === "unknown"
            ? {
                kind: "unknown",
                listRefresh: "failed",
                listRefreshError: presentAppError(err).body,
              }
            : cur,
        );
      }
      if (isConnectionOrProtocolError(err)) {
        onConnectionIssue(err);
      }
      return { ok: false, error: err };
    } finally {
      if (mountedRef.current && seq === overviewSeqRef.current) {
        setOverviewLoading(false);
      }
    }
  }, [onConnectionIssue, transport]);

  /**
   * Single unified cleanup-status reconciliation entry point (§20.3):
   * Whenever ANY authoritative `daemonStatus` call sent AFTER the current purge batch settled
   * reports `purge_cleanup_pending === false` (whether from 「再清理一次」, normal 「立即采集」, or
   * ordinary status refresh/poll), transitions the matching `incomplete` or `deferred` banner
   * cleanly to `complete`. Callers without an overview get one read for them, because the banner
   * still has to name what is left in quarantine.
   */
  const reconcileCleanupStatus = useCallback(
    (
      status: DaemonStatusView | null,
      freshOverview: MaintenanceOverviewView | null,
      startedAtBatchId: number,
    ) => {
      if (
        !status ||
        status.purge_cleanup_pending ||
        startedAtBatchId < settledPurgeBatchRef.current
      ) {
        return;
      }
      const finish = (overviewNow: MaintenanceOverviewView | null) => {
        if (overviewNow !== null && overviewNow.cleanup_pending_since !== null) {
          return;
        }
        if (startedAtBatchId >= settledPurgeBatchRef.current) {
          setCleanupRetryNote(null);
        }
        updatePurgeBanner((cur) =>
          transitionPurgeBannerToComplete(cur, startedAtBatchId, overviewNow),
        );
      };
      const banner = purgeBannerRef.current;
      const isWaitingForCleanup =
        banner?.kind === "purged" && banner.result.cleanup.state !== "complete";
      if (freshOverview === null && isWaitingForCleanup) {
        void reloadOverview().then((res) => {
          if (mountedRef.current) finish(res.ok ? res.data : null);
        });
        return;
      }
      finish(freshOverview);
    },
    [reloadOverview, updatePurgeBanner],
  );

  // Load overview once connected so PurgeDialog backup count & Settings summary are ready.
  useEffect(() => {
    if (!isConnected) {
      didInitialOverviewRef.current = false;
      return;
    }
    if (didInitialOverviewRef.current) return;
    didInitialOverviewRef.current = true;
    let cancelled = false;
    void Promise.resolve().then(() => {
      if (!cancelled) {
        void reloadOverview();
      }
    });
    return () => {
      cancelled = true;
    };
  }, [isConnected, reloadOverview]);

  // Retry failed overview read on reconnect recovery.
  useEffect(() => {
    if (reconnectToken === lastReconnectRef.current) return;
    lastReconnectRef.current = reconnectToken;
    if (isConnected && overviewErrorRef.current) {
      void reloadOverview();
    }
  }, [isConnected, reconnectToken, reloadOverview]);

  // Tick elapsed seconds while purge banner is in "running" state (§20.2, §20.6).
  const isPurgeRunning = purgeBanner?.kind === "running";
  useEffect(() => {
    if (!isPurgeRunning) {
      return;
    }
    const id = window.setInterval(() => {
      updatePurgeBanner((cur) => {
        if (!cur || cur.kind !== "running") return cur;
        const elapsed = Math.max(0, Math.floor((Date.now() - cur.startedAtMs) / 1000));
        if (elapsed === cur.elapsedSeconds) return cur;
        return { ...cur, elapsedSeconds: elapsed };
      });
    }, PURGE_ELAPSED_TICK_MS);
    return () => window.clearInterval(id);
  }, [isPurgeRunning, updatePurgeBanner]);

  const checkCannotOpenDialogReason = useCallback(
    (requested: "purge" | "undo"): string | null => {
      const sub = activeSubmissionRef.current;
      if (sub?.kind === "purge" || purgeBannerRef.current?.kind === "running") {
        return requested === "purge"
          ? "正在执行永久删除，请等待当前删除完成后再发起新的删除。"
          : "正在执行永久删除，期间不能进行其他改动操作，请等待删除完成后再试。";
      }
      if (sub?.kind === "undo") {
        return requested === "purge"
          ? "正在撤销会话记忆，请等待当前撤销完成后再发起永久删除。"
          : "正在撤销会话记忆，请等待当前撤销完成后再打开新的撤销对话框。";
      }
      return null;
    },
    [],
  );

  const openPurgeDialog = useCallback(
    (target: PurgeTargetInput, targetHint?: string) => {
      const blocked = checkCannotOpenDialogReason("purge");
      if (blocked) {
        onToast(blocked, "warning", { neutralWhenMasked: blocked });
        return;
      }
      void reloadOverview();
      const instanceId = ++dialogInstanceSeqRef.current;
      updateActiveDialogEntry({
        kind: "purge",
        instanceId,
        target,
        targetHint,
        openedAtMaskSeq: maskSeqRef.current,
        initialNotice: null,
        initialNotFound: false,
      });
    },
    [checkCannotOpenDialogReason, onToast, reloadOverview, updateActiveDialogEntry],
  );

  const openUndoDialog = useCallback(
    (provider: string, nativeSessionId: string, sessionLabel?: string) => {
      const blocked = checkCannotOpenDialogReason("undo");
      if (blocked) {
        onToast(blocked, "warning", { neutralWhenMasked: blocked });
        return;
      }
      const instanceId = ++dialogInstanceSeqRef.current;
      updateActiveDialogEntry({
        kind: "undo",
        instanceId,
        provider,
        nativeSessionId,
        sessionLabel,
        openedAtMaskSeq: maskSeqRef.current,
      });
    },
    [checkCannotOpenDialogReason, onToast, updateActiveDialogEntry],
  );

  const closeActiveDialog = useCallback(() => {
    if (activeSubmissionRef.current !== null) return;
    updateActiveDialogEntry(null);
  }, [updateActiveDialogEntry]);

  /**
   * The undo dialog is reading a plan again after an unknown outcome: it no longer shows a final
   * result, so a content change or reconnect must rebuild it like any other open plan. While it
   * is only checking what is left, the rebuilt dialog must still say the outcome is unknown.
   */
  const markUndoPlanReread = useCallback(
    (instanceId: number, outcomeUnknown: boolean) => {
      updateActiveDialogEntry((cur) =>
        cur && cur.kind === "undo" && cur.instanceId === instanceId
          ? { ...cur, settled: false, outcomeUnknown }
          : cur,
      );
    },
    [updateActiveDialogEntry],
  );

  /**
   * Executes a confirmed session undo owned by App (`useMaintenance`):
   * - Synchronously mutually exclusive with any other purge/undo submission.
   * - Tracks the originating dialog `instanceId`; if that dialog unmounted (masking or
   *   disconnect), still refreshes App state and emits a content-free notice using the exact
   *   same summary helper as the dialog (including skipped count).
   */
  const executeUndoSession = useCallback(
    async (input: {
      instanceId: number;
      provider: string;
      nativeSessionId: string;
      planToken: string;
    }): Promise<UndoDialogSubmitResult> => {
      if (activeSubmissionRef.current !== null || purgeBannerRef.current?.kind === "running") {
        return {
          status: "error",
          error: {
            kind: "daemon_error",
            code: "maintenance_busy",
            message: "已有维护操作正在进行中，请稍候。",
          },
        };
      }
      const sub: ActiveSubmission = { kind: "undo", instanceId: input.instanceId };
      activeSubmissionRef.current = sub;
      setActiveSubmission(sub);

      try {
        const res = await transport.undoSession({
          provider: input.provider,
          native_session_id: input.nativeSessionId,
          plan_token: input.planToken,
          reason: null,
        });
        if (!mountedRef.current) {
          return { status: "detached" };
        }

        const alive = isDialogInstanceAlive(input.instanceId);

        if (res.outcome === "plan_changed") {
          if (!alive) {
            const msg = "撤销计划刚才变了，什么都没撤销。";
            onToast(msg, "warning", { neutralWhenMasked: msg });
            return { status: "detached" };
          }
          return { status: "plan_changed" };
        }

        // `outcome === "undone"`
        onUndoSettled();
        if (!alive) {
          const msg = `已完成会话撤销：${formatUndoSummarySentence(res.detail)}`;
          onToast(msg, "success", { neutralWhenMasked: msg });
          return { status: "detached" };
        }
        updateActiveDialogEntry((cur) =>
          cur && cur.kind === "undo" && cur.instanceId === input.instanceId
            ? { ...cur, settled: true }
            : cur,
        );
        return { status: "undone", report: res.detail };
      } catch (rawErr) {
        if (!mountedRef.current) {
          return { status: "detached" };
        }
        const err = toMutationError(rawErr);
        const alive = isDialogInstanceAlive(input.instanceId);

        if (err.kind === "presence_cancelled") {
          if (!alive) {
            const msg = "已取消验证，什么都没撤销。";
            onToast(msg, "warning", { neutralWhenMasked: msg });
            return { status: "detached" };
          }
          return { status: "cancelled" };
        }
        if (err.kind === "presence_required") {
          updateActiveDialogEntry((cur) => (cur && cur.instanceId === input.instanceId ? null : cur));
          const msg = "需要先完成身份验证，什么都没撤销。";
          onToast(msg, "warning", { neutralWhenMasked: msg });
          return { status: "detached" };
        }
        if (err.kind === "outcome_unknown") {
          onUndoSettled();
          if (!alive) {
            onOutcomeUnknown(
              "撤销会话请求已发出，但没有收到完整回复，操作结果未知。系统不会自动重试，请刷新核对当前状态。",
            );
            return { status: "detached" };
          }
          updateActiveDialogEntry((cur) =>
            cur && cur.kind === "undo" && cur.instanceId === input.instanceId
              ? { ...cur, settled: true }
              : cur,
          );
          return { status: "unknown" };
        }
        if (isConnectionOrProtocolError(err)) {
          onConnectionIssue(err);
        }
        if (!alive) {
          const body = `撤销会话未能完成：${presentAppError(err).body}`;
          onToast(body, "error", { neutralWhenMasked: body });
          return { status: "detached" };
        }
        return { status: "error", error: err };
      } finally {
        if (activeSubmissionRef.current?.instanceId === input.instanceId) {
          activeSubmissionRef.current = null;
          if (mountedRef.current) {
            setActiveSubmission(null);
          }
        }
      }
    },
    [
      isDialogInstanceAlive,
      onConnectionIssue,
      onOutcomeUnknown,
      onToast,
      onUndoSettled,
      transport,
      updateActiveDialogEntry,
    ],
  );

  /**
   * Executes a confirmed hard delete (§19.2, §19.3, §20.2, §20.3):
   * - Synchronously mutually exclusive with any other purge/undo submission.
   * - Invalidates any in-flight `checkUnknownPurge` immediately upon starting.
   * - Polls `maintenance_activity` via stepped-backoff timeout (500ms -> 1s -> 2s -> 3s on error)
   *   until `activity.purge` turns true or `purge()` settles.
   * - Assigns a unique monotonic `batchId` so no earlier callback can ever mutate this purge's banner.
   * - Tracks the originating dialog `instanceId`; if the dialog is gone (switched to banner, masked,
   *   or disconnected), emits content-free notices on `plan_changed` / `not_found` / `already_empty`
   *   / `cancelled` / `error` without stacking dialogs.
   */
  const executePurge = useCallback(
    async (input: {
      instanceId: number;
      target: PurgeTargetInput;
      planToken: string;
      confirmWord: string;
      plan: PurgePlanView;
    }): Promise<PurgeDialogSubmitResult> => {
      if (activeSubmissionRef.current !== null || purgeBannerRef.current?.kind === "running") {
        return {
          status: "error",
          error: {
            kind: "daemon_error",
            code: "maintenance_busy",
            message: "已有维护操作正在进行中，请稍候。",
          },
        };
      }

      const sub: ActiveSubmission = { kind: "purge", instanceId: input.instanceId };
      activeSubmissionRef.current = sub;
      setActiveSubmission(sub);

      // Starting a new purge invalidates any in-flight "查一下" and restores its banner to idle.
      invalidateUnknownCheck();

      const batchId = ++purgeBatchSeqRef.current;
      let settled = false;
      let switchedToBanner = false;
      let pollErrorCount = 0;

      const clearOurRunningBanner = () => {
        if (!switchedToBanner) return;
        updatePurgeBanner((cur) =>
          cur && cur.kind === "running" && (cur.batchId ?? 0) === batchId ? null : cur,
        );
      };

      const closeOurDialog = () => {
        updateActiveDialogEntry((cur) =>
          cur && cur.instanceId === input.instanceId ? null : cur,
        );
      };

      const scheduleActivityPoll = (delayMs: number) => {
        stopActivityPoll();
        if (settled || switchedToBanner || !mountedRef.current) return;
        activityPollTimerRef.current = window.setTimeout(() => {
          activityPollTimerRef.current = null;
          void pollActivity();
        }, delayMs);
      };

      const pollActivity = async () => {
        if (settled || switchedToBanner || !mountedRef.current) return;
        try {
          const activity = await transport.maintenanceActivity();
          if (settled || switchedToBanner || !mountedRef.current) return;
          pollErrorCount = 0;
          if (activity.purge) {
            switchedToBanner = true;
            stopActivityPoll();
            closeOurDialog();
            updatePurgeBanner({
              kind: "running",
              batchId,
              target: input.target,
              startedAtMs: Date.now(),
              elapsedSeconds: 0,
            });
            return;
          }
          scheduleActivityPoll(PURGE_ACTIVITY_POLL_MS);
        } catch {
          if (settled || switchedToBanner || !mountedRef.current) return;
          const idx = Math.min(pollErrorCount, PURGE_ACTIVITY_ERROR_BACKOFF_MS.length - 1);
          const nextDelay = PURGE_ACTIVITY_ERROR_BACKOFF_MS[idx]!;
          pollErrorCount += 1;
          scheduleActivityPoll(nextDelay);
        }
      };

      scheduleActivityPoll(PURGE_ACTIVITY_POLL_MS);

      const planDeletedMemoryIds = input.plan.deleted_memories.map((m) => m.memory_id);
      const planDeletedMemoriesTotal = input.plan.deleted_memories_total;
      const planProjectIds = input.plan.projects.map((p) => p.project_id);
      const planProjectsTotal = input.plan.projects_total;

      try {
        const outcome = await transport.purge({
          target: input.target,
          plan_token: input.planToken,
          confirm_word: input.confirmWord,
        });
        settled = true;
        stopActivityPoll();
        if (!mountedRef.current) {
          return { status: "detached" };
        }

        if (outcome.outcome === "purged") {
          closeOurDialog();
          settledPurgeBatchRef.current = batchId;
          const { discardedDraftCount } = onPurgeSettled({
            batchId,
            kind: "purged",
            target: input.target,
            deletedMemoryIds: outcome.detail.deleted_memory_ids,
            planKnown: true,
            planDeletedMemoryIds,
            planDeletedMemoriesTotal,
            planProjectIds,
            planProjectsTotal,
          });
          updatePurgeBanner({
            kind: "purged",
            batchId,
            target: input.target,
            result: outcome.detail,
            discardedDraftNotice: discardedDraftCount > 0,
            cleanupRetryNote: null,
          });
          setCleanupRetryNote(null);
          void onRefreshDaemonStatus();
          void reloadOverview();
          return { status: "purged" };
        }

        const alive = !switchedToBanner && isDialogInstanceAlive(input.instanceId);

        if (outcome.outcome === "plan_changed") {
          clearOurRunningBanner();
          if (alive) {
            return { status: "plan_changed" };
          }
          const msg = "内容刚才变了，什么都没删。请重新打开删除预览查看最新范围。";
          onToast(msg, "warning", { neutralWhenMasked: "内容刚才变了，什么都没删。" });
          return { status: "detached" };
        }

        // `outcome === "not_found"`
        clearOurRunningBanner();
        void onRefreshDaemonStatus();
        if (alive) {
          return { status: "not_found" };
        }
        const msg = "要删除的内容已经不在库里了，没有执行删除。";
        onToast(msg, "warning", { neutralWhenMasked: msg });
        return { status: "detached" };
      } catch (rawErr) {
        settled = true;
        stopActivityPoll();
        if (!mountedRef.current) {
          return { status: "detached" };
        }

        const err = toMutationError(rawErr);
        const alive = !switchedToBanner && isDialogInstanceAlive(input.instanceId);

        if (err.kind === "presence_cancelled") {
          clearOurRunningBanner();
          if (alive) {
            return { status: "cancelled" };
          }
          const msg = "已取消验证，什么都没删。";
          onToast(msg, "warning", { neutralWhenMasked: msg });
          return { status: "detached" };
        }

        if (err.kind === "presence_required") {
          clearOurRunningBanner();
          closeOurDialog();
          const msg = "需要先完成身份验证，什么都没删。";
          onToast(msg, "warning", { neutralWhenMasked: msg });
          return { status: "detached" };
        }

        if (err.kind === "outcome_unknown") {
          closeOurDialog();
          settledPurgeBatchRef.current = batchId;
          const { discardedDraftCount } = onPurgeSettled({
            batchId,
            kind: "unknown",
            target: input.target,
            deletedMemoryIds: null,
            planKnown: true,
            planDeletedMemoryIds,
            planDeletedMemoriesTotal,
            planProjectIds,
            planProjectsTotal,
          });
          updatePurgeBanner({
            kind: "unknown",
            batchId,
            target: input.target,
            checkStatus: "idle",
            checkError: null,
            discardedDraftNotice: discardedDraftCount > 0,
            planDeletedMemoryIds,
            planDeletedMemoriesTotal,
            planProjectIds,
            planProjectsTotal,
          });
          void onRefreshDaemonStatus();
          void reloadOverview();
          return { status: "unknown" };
        }

        if (err.code === "project_already_empty") {
          clearOurRunningBanner();
          if (alive) {
            return { status: "already_empty" };
          }
          const msg = "这个项目已经清空，没有可删除的内容。";
          onToast(msg, "warning", { neutralWhenMasked: msg });
          return { status: "detached" };
        }

        if (isConnectionOrProtocolError(err)) {
          onConnectionIssue(err);
        }

        clearOurRunningBanner();
        if (alive) {
          return { status: "error", error: err };
        }
        const body = `永久删除未能完成：${presentAppError(err).body}`;
        onToast(body, "error", { neutralWhenMasked: body });
        return { status: "detached" };
      } finally {
        settled = true;
        stopActivityPoll();
        if (activeSubmissionRef.current?.instanceId === input.instanceId) {
          activeSubmissionRef.current = null;
          if (mountedRef.current) {
            setActiveSubmission(null);
          }
        }
      }
    },
    [
      invalidateUnknownCheck,
      isDialogInstanceAlive,
      onConnectionIssue,
      onPurgeSettled,
      onRefreshDaemonStatus,
      onToast,
      reloadOverview,
      stopActivityPoll,
      transport,
      updateActiveDialogEntry,
      updatePurgeBanner,
    ],
  );

  const checkUnknownPurge = useCallback(async () => {
    const curBanner = purgeBannerRef.current;
    if (
      !curBanner ||
      curBanner.kind !== "unknown" ||
      activeSubmissionRef.current !== null ||
      unknownCheckBusyRef.current
    ) {
      return;
    }
    const target = curBanner.target;
    const bannerBatchId = curBanner.batchId ?? 0;
    const planKnown = curBanner.planDeletedMemoriesTotal !== undefined;
    const planDeletedMemoryIds = curBanner.planDeletedMemoryIds ?? [];
    const planDeletedMemoriesTotal = curBanner.planDeletedMemoriesTotal ?? 0;
    const planProjectIds = curBanner.planProjectIds ?? [];
    const planProjectsTotal = curBanner.planProjectsTotal ?? 0;

    unknownCheckBusyRef.current = true;
    const checkSeq = ++unknownCheckSeqRef.current;
    updatePurgeBanner((cur) =>
      cur && cur.kind === "unknown" && (cur.batchId ?? 0) === bannerBatchId
        ? { ...cur, checkStatus: "checking", checkError: null }
        : cur,
    );
    try {
      const res = await transport.purgePlan(target);
      if (!mountedRef.current || checkSeq !== unknownCheckSeqRef.current) return;
      if (res.outcome === "not_found" || res.detail.already_empty) {
        const { discardedDraftCount } = onPurgeSettled({
          batchId: bannerBatchId,
          kind: "unknown",
          target,
          deletedMemoryIds: null,
          planKnown,
          planDeletedMemoryIds,
          planDeletedMemoriesTotal,
          planProjectIds,
          planProjectsTotal,
        });
        updatePurgeBanner((cur) =>
          cur && cur.kind === "unknown" && (cur.batchId ?? 0) === bannerBatchId
            ? {
                ...cur,
                checkStatus: "gone",
                checkError: null,
                discardedDraftNotice: cur.discardedDraftNotice || discardedDraftCount > 0,
              }
            : cur,
        );
      } else {
        updatePurgeBanner((cur) =>
          cur && cur.kind === "unknown" && (cur.batchId ?? 0) === bannerBatchId
            ? { ...cur, checkStatus: "still_there", checkError: null }
            : cur,
        );
      }
      void onRefreshDaemonStatus();
      void reloadOverview();
    } catch (rawErr) {
      if (!mountedRef.current || checkSeq !== unknownCheckSeqRef.current) return;
      const err = toReadError(rawErr);
      if (err.kind === "presence_required") {
        updatePurgeBanner((cur) =>
          cur && cur.kind === "unknown" && (cur.batchId ?? 0) === bannerBatchId
            ? { ...cur, checkStatus: "idle", checkError: null }
            : cur,
        );
        return;
      }
      if (isConnectionOrProtocolError(err)) {
        onConnectionIssue(err);
      }
      updatePurgeBanner((cur) =>
        cur && cur.kind === "unknown" && (cur.batchId ?? 0) === bannerBatchId
          ? { ...cur, checkStatus: "error", checkError: presentAppError(err).body }
          : cur,
      );
    } finally {
      if (checkSeq === unknownCheckSeqRef.current) {
        unknownCheckBusyRef.current = false;
      }
    }
  }, [
    onConnectionIssue,
    onPurgeSettled,
    onRefreshDaemonStatus,
    reloadOverview,
    transport,
    updatePurgeBanner,
  ]);

  const dismissPurgeBanner = useCallback(() => {
    invalidateUnknownCheck();
    updatePurgeBanner((cur) => (cur?.kind === "running" ? cur : null));
  }, [invalidateUnknownCheck, updatePurgeBanner]);

  const runBackup = useCallback(async () => {
    if (backupBusyRef.current) return;
    backupBusyRef.current = true;
    const backupSeq = ++backupSeqRef.current;
    setBackupBusy(true);
    setBackupResult(null);
    try {
      const res = await transport.createBackup();
      if (!mountedRef.current || backupSeq !== backupSeqRef.current) return;
      if (res.outcome === "created") {
        setBackupResult({
          kind: "created",
          fileName: res.detail.file_name,
          timestampMs: res.detail.timestamp_ms,
          sizeBytes: res.detail.size_bytes,
        });
        void reloadOverview();
        void onRefreshDaemonStatus();
      } else {
        setBackupResult({ kind: "source_corrupt" });
        void onRefreshDaemonStatus();
      }
    } catch (rawErr) {
      if (!mountedRef.current || backupSeq !== backupSeqRef.current) return;
      const err = toMutationError(rawErr);
      if (err.kind === "presence_cancelled") {
        return;
      }
      if (err.kind === "outcome_unknown") {
        setBackupResult({
          kind: "unknown",
          listRefresh: "loading",
          listRefreshError: null,
        });
        void onRefreshDaemonStatus();
        void reloadOverview();
        return;
      }
      if (isConnectionOrProtocolError(err)) {
        onConnectionIssue(err);
      }
      setBackupResult({
        kind: "error",
        message: presentAppError(err).body,
        code: err.code ?? null,
      });
    } finally {
      backupBusyRef.current = false;
      if (mountedRef.current) {
        setBackupBusy(false);
      }
    }
  }, [onConnectionIssue, onRefreshDaemonStatus, reloadOverview, transport]);

  const runScan = useCallback(
    async (opts: { fromCleanupRetry?: boolean } = {}) => {
      if (scanBusyRef.current) return;
      if (opts.fromCleanupRetry && purgeBannerRef.current?.kind === "running") {
        return;
      }
      const retryBatchId =
        opts.fromCleanupRetry && purgeBannerRef.current?.kind === "purged"
          ? (purgeBannerRef.current.batchId ?? 0)
          : null;

      scanBusyRef.current = true;
      setScanBusy(true);
      setScanResult(null);
      if (opts.fromCleanupRetry) {
        setCleanupRetryNote(null);
      }
      try {
        const report = await transport.triggerScan();
        if (!mountedRef.current) return;

        // Kick off sources() in parallel, but resolve status + overview and reconcile cleanup
        // FIRST so slow sources() never blocks cleanup updates or overwrites a completed banner.
        const sourcesPromise = transport.sources().catch(() => null);
        const batchAtRefreshStart = settledPurgeBatchRef.current;
        const [freshStatus, freshOverviewOutcome] = await Promise.all([
          onRefreshDaemonStatus(),
          reloadOverview(),
        ]);
        if (!mountedRef.current) return;

        const freshOverview = freshOverviewOutcome.ok ? freshOverviewOutcome.data : null;

        // Reconcile cleanup completion via the single unified handler (covers both retry & scan).
        reconcileCleanupStatus(freshStatus, freshOverview, batchAtRefreshStart);

        if (opts.fromCleanupRetry) {
          const stillPending =
            freshStatus?.purge_cleanup_pending === true ||
            (freshOverview !== null && freshOverview.cleanup_pending_since !== null);
          const confirmedComplete =
            freshStatus !== null &&
            !stillPending &&
            (retryBatchId === null ||
              knownQuarantineEntries(purgeBannerRef.current, freshOverview) !== null);

          if (!confirmedComplete) {
            const note = stillPending
              ? "还没清理完，后台每小时会再试。"
              : "已运行清理，但没能读到最新状态，无法确认是否已清理完。";
            const bannerAlreadyComplete =
              retryBatchId !== null &&
              purgeBannerRef.current?.kind === "purged" &&
              (purgeBannerRef.current.batchId ?? 0) === retryBatchId &&
              purgeBannerRef.current.result.cleanup.state === "complete";
            if (
              !bannerAlreadyComplete &&
              (retryBatchId === null || retryBatchId === purgeBatchSeqRef.current)
            ) {
              setCleanupRetryNote(note);
            }
            if (retryBatchId !== null) {
              updatePurgeBanner((cur) =>
                cur &&
                cur.kind === "purged" &&
                cur.result.cleanup.state !== "complete" &&
                (cur.batchId ?? 0) === retryBatchId
                  ? { ...cur, cleanupRetryNote: note }
                  : cur,
              );
            }
          }
        }

        const freshSources = await sourcesPromise;
        if (!mountedRef.current) return;
        const hasEnabledSources =
          freshSources !== null ? freshSources.sources.some((s) => s.enabled) : null;
        setScanResult({ kind: "done", report, hasEnabledSources });
      } catch (rawErr) {
        if (!mountedRef.current) return;
        const err = toMutationError(rawErr);
        if (err.kind === "outcome_unknown") {
          setScanResult({ kind: "unknown" });
          if (opts.fromCleanupRetry) {
            const note = "不知道清理有没有完成，请刷新核对状态。";
            const bannerAlreadyComplete =
              retryBatchId !== null &&
              purgeBannerRef.current?.kind === "purged" &&
              (purgeBannerRef.current.batchId ?? 0) === retryBatchId &&
              purgeBannerRef.current.result.cleanup.state === "complete";
            if (
              !bannerAlreadyComplete &&
              (retryBatchId === null || retryBatchId === purgeBatchSeqRef.current)
            ) {
              setCleanupRetryNote(note);
            }
            if (retryBatchId !== null) {
              updatePurgeBanner((cur) =>
                cur &&
                cur.kind === "purged" &&
                cur.result.cleanup.state !== "complete" &&
                (cur.batchId ?? 0) === retryBatchId
                  ? { ...cur, cleanupRetryNote: note }
                  : cur,
              );
            }
          }
          void onRefreshDaemonStatus();
          void reloadOverview();
          return;
        }
        if (isConnectionOrProtocolError(err)) {
          onConnectionIssue(err);
        }
        const msg = presentAppError(err).body;
        setScanResult({
          kind: "error",
          message: msg,
          code: err.code ?? null,
        });
        if (opts.fromCleanupRetry) {
          const bannerAlreadyComplete =
            retryBatchId !== null &&
            purgeBannerRef.current?.kind === "purged" &&
            (purgeBannerRef.current.batchId ?? 0) === retryBatchId &&
            purgeBannerRef.current.result.cleanup.state === "complete";
          if (
            !bannerAlreadyComplete &&
            (retryBatchId === null || retryBatchId === purgeBatchSeqRef.current)
          ) {
            setCleanupRetryNote(msg);
          }
          if (retryBatchId !== null) {
            updatePurgeBanner((cur) =>
              cur &&
              cur.kind === "purged" &&
              cur.result.cleanup.state !== "complete" &&
              (cur.batchId ?? 0) === retryBatchId
                ? { ...cur, cleanupRetryNote: msg }
                : cur,
            );
          }
        }
      } finally {
        scanBusyRef.current = false;
        if (mountedRef.current) {
          setScanBusy(false);
        }
      }
    },
    [
      onConnectionIssue,
      onRefreshDaemonStatus,
      reconcileCleanupStatus,
      reloadOverview,
      transport,
      updatePurgeBanner,
    ],
  );

  const purgeSubmitting = activeSubmission?.kind === "purge";
  const undoSubmitting = activeSubmission?.kind === "undo";

  return {
    overview,
    overviewLoading,
    overviewError,
    reloadOverview,
    activeDialog,
    purgeSubmitting,
    undoSubmitting,
    openPurgeDialog,
    openUndoDialog,
    closeActiveDialog,
    resetActiveDialog,
    executePurge,
    executeUndoSession,
    markUndoPlanReread,
    purgeBanner,
    isPurgeRunning,
    getCurrentPurgeBatchId,
    reconcileCleanupStatus,
    markPurgeBannerDraftDiscarded,
    checkUnknownPurge,
    dismissPurgeBanner,
    backupBusy,
    backupResult,
    runBackup,
    scanBusy,
    scanResult,
    cleanupRetryNote,
    runScan,
  };
}
