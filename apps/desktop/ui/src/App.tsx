import { useCallback, useEffect, useRef, useState } from "react";
import { defaultTransport, type DesktopTransport, type ThemePreference } from "./api/client";
import type {
  AccessPolicyView,
  AppError,
  BatchApproveResultView,
  ConnectionStatusView,
  DaemonStatusView,
  PresenceStatusView,
} from "./bindings";
import { ConfirmDialog } from "./components/ConfirmDialog";
import { ConnectionView } from "./components/ConnectionView";
import { Icon } from "./components/Icon";
import { isDraftDirty, type SavedEditDraft } from "./components/InlineEditor";
import { PresenceGateView } from "./components/PresenceGateView";
import { Sidebar, type AppPage } from "./components/Sidebar";
import {
  OutcomeUnknownBanner,
  ReconnectingBanner,
  ToastBanner,
  type ToastNotice,
} from "./components/ToastBanner";
import { MemoriesPage } from "./pages/MemoriesPage";
import { PendingReviewsPage } from "./pages/PendingReviewsPage";
import { SettingsPage } from "./pages/SettingsPage";
import { isConnectionOrProtocolError, presentAppError, toReadError } from "./utils/error";

const POLL_INTERVAL_MS = 15_000;
const PRESENCE_TICK_MS = 10_000;

export interface ToastOptions {
  /**
   * Title-free message shown instead of `message` if the protected screen mask is currently active
   * when a late async operation settles (§12.4, Blocking #6/#9). If omitted while masked, the toast
   * is suppressed so no memory title can ever appear on a masked screen.
   */
  neutralWhenMasked?: string;
}

export interface AppInitialOptions {
  initialPage?: AppPage;
  initialFocusMemoryId?: string | null;
  initialBatchMode?: boolean;
  initialEditMode?: boolean;
  initialOutcomeUnknown?: string | null;
}

interface AppProps {
  transport?: DesktopTransport;
  initialOptions?: AppInitialOptions;
}

function getSystemDark(): boolean {
  if (typeof window === "undefined" || typeof window.matchMedia !== "function") {
    return false;
  }
  return window.matchMedia("(prefers-color-scheme: dark)").matches;
}

function resolveTheme(pref: ThemePreference, systemDark: boolean): "light" | "dark" {
  if (pref === "light") return "light";
  if (pref === "dark") return "dark";
  return systemDark ? "dark" : "light";
}

function pageTitle(page: AppPage): string {
  switch (page) {
    case "review":
      return "待审";
    case "memories":
      return "记忆";
    case "settings":
      return "设置";
  }
}

export function App({ transport = defaultTransport, initialOptions }: AppProps) {
  const [page, setPage] = useState<AppPage>(initialOptions?.initialPage ?? "review");
  const [focusPendingMemoryId, setFocusPendingMemoryId] = useState<string | null>(
    initialOptions?.initialFocusMemoryId ?? null,
  );

  const [themePref, setThemePref] = useState<ThemePreference>("system");
  const [systemDark, setSystemDark] = useState<boolean>(() => getSystemDark());
  const [themeBusy, setThemeBusy] = useState<boolean>(false);

  const [connection, setConnection] = useState<ConnectionStatusView | null>(null);
  const [connecting, setConnecting] = useState<boolean>(true);
  const [reconnecting, setReconnecting] = useState<boolean>(false);
  const [reconnectingBusy, setReconnectingBusy] = useState<boolean>(false);

  const [accessPolicy, setAccessPolicy] = useState<AccessPolicyView | null>(null);
  const [daemonStatus, setDaemonStatus] = useState<DaemonStatusView | null>(null);
  const [presence, setPresence] = useState<PresenceStatusView>({
    verified: false,
    expires_at: null,
    remaining_ms: 0,
  });
  const [presenceBusy, setPresenceBusy] = useState<boolean>(false);
  const [presenceGateError, setPresenceGateError] = useState<string | null>(null);
  const [presenceGated, setPresenceGated] = useState<boolean>(false);
  const [pendingTotal, setPendingTotal] = useState<number>(0);

  const [refreshToken, setRefreshToken] = useState<number>(0);
  const [reconnectToken, setReconnectToken] = useState<number>(0);
  const [statusRefreshing, setStatusRefreshing] = useState<boolean>(false);
  const [unknownBanner, setUnknownBanner] = useState<string | null>(
    initialOptions?.initialOutcomeUnknown ?? null,
  );
  const [toast, setToast] = useState<ToastNotice | null>(null);

  // In-flight mutation lock disables navigation across pages (Blocking #9), while still allowing
  // immediate presence expiry masking.
  const [mutationBusy, setMutationBusy] = useState<boolean>(false);
  const [pendingNavPage, setPendingNavPage] = useState<AppPage | null>(null);

  // Unified in-memory-only edit drafts owned by App (§12.4, A8, Blocking #8).
  // Dirty state is derived solely here so unmounting on presence mask can never clear it.
  // Never written to localStorage, sessionStorage, or disk.
  const [reviewDraft, setReviewDraft] = useState<SavedEditDraft | null>(null);
  const [memoryDraft, setMemoryDraft] = useState<SavedEditDraft | null>(null);

  // Batch results owned by App so they survive page switches and are cleared on mask (Blocking #9).
  const [batchResult, setBatchResult] = useState<BatchApproveResultView | null>(null);
  const [batchResultTitles, setBatchResultTitles] = useState<ReadonlyMap<string, string>>(
    () => new Map(),
  );

  const lastSeqRef = useRef<number | null>(null);
  const toastTimerRef = useRef<number | null>(null);
  const toastSeqRef = useRef<number>(1);
  const wasConnectedRef = useRef<boolean>(false);
  const reconnectingRef = useRef<boolean>(false);
  const connProbeInFlightRef = useRef<boolean>(false);
  const presenceRef = useRef<PresenceStatusView>(presence);
  const accessPolicyRef = useRef<AccessPolicyView | null>(accessPolicy);
  const presenceGatedRef = useRef<boolean>(presenceGated);
  // Monotonic masking epoch: incremented whenever masking activates or verification is ended so
  // in-flight metadata/read responses from before masking are discarded (Blocking #6).
  const maskEpochRef = useRef<number>(0);

  useEffect(() => {
    reconnectingRef.current = reconnecting;
  }, [reconnecting]);

  useEffect(() => {
    presenceRef.current = presence;
  }, [presence]);

  useEffect(() => {
    accessPolicyRef.current = accessPolicy;
  }, [accessPolicy]);

  useEffect(() => {
    presenceGatedRef.current = presenceGated;
  }, [presenceGated]);

  const resolvedTheme = resolveTheme(themePref, systemDark);

  useEffect(() => {
    document.documentElement.dataset.theme = resolvedTheme;
  }, [resolvedTheme]);

  useEffect(() => {
    if (typeof window === "undefined" || typeof window.matchMedia !== "function") {
      return;
    }
    const mq = window.matchMedia("(prefers-color-scheme: dark)");
    const listener = (e: MediaQueryListEvent) => setSystemDark(e.matches);
    mq.addEventListener("change", listener);
    return () => mq.removeEventListener("change", listener);
  }, []);

  const clearToast = useCallback(() => {
    if (toastTimerRef.current !== null) {
      window.clearTimeout(toastTimerRef.current);
      toastTimerRef.current = null;
    }
    setToast(null);
  }, []);

  const showToast = useCallback(
    (message: string, severity: "success" | "warning" | "error", opts?: ToastOptions) => {
      const effectiveMessage = presenceGatedRef.current ? opts?.neutralWhenMasked : message;
      if (!effectiveMessage) {
        return;
      }
      if (toastTimerRef.current !== null) {
        window.clearTimeout(toastTimerRef.current);
      }
      const id = toastSeqRef.current++;
      setToast({ id, message: effectiveMessage, severity });
      toastTimerRef.current = window.setTimeout(() => {
        setToast((cur) => (cur && cur.id === id ? null : cur));
      }, 5000);
    },
    [],
  );

  useEffect(() => {
    return () => {
      if (toastTimerRef.current !== null) {
        window.clearTimeout(toastTimerRef.current);
      }
    };
  }, []);

  /**
   * Immediately activate the protected screen mask, bump `maskEpochRef` to invalidate any
   * in-flight pre-mask metadata responses, and purge all title-bearing cross-page UI state
   * (toast, confirm nav dialog, batch results). Drafts stay safely in App memory (Blocking #6/#8).
   */
  const activateMask = useCallback(
    (opts: { clearPresence?: boolean } = {}) => {
      maskEpochRef.current += 1;
      presenceGatedRef.current = true;
      setPresenceGated(true);
      if (opts.clearPresence) {
        const unverified: PresenceStatusView = {
          verified: false,
          expires_at: null,
          remaining_ms: 0,
        };
        presenceRef.current = unverified;
        setPresence(unverified);
      }
      clearToast();
      setPendingNavPage(null);
      setBatchResult(null);
      setBatchResultTitles(new Map());
    },
    [clearToast],
  );

  const fetchConnectedMetadata = useCallback(
    async (opts: { emitSeqRefresh?: boolean; forceRefresh?: boolean } = {}) => {
      const epochAtStart = maskEpochRef.current;

      const [presRes, policyRes, statusRes] = await Promise.allSettled([
        transport.presenceStatus(),
        transport.accessPolicy(),
        transport.daemonStatus(),
      ]);

      // Discard stale responses if masking or manual end-verification happened while in flight (#6).
      if (epochAtStart !== maskEpochRef.current) {
        return [];
      }

      const rejectedErrors = [presRes, policyRes, statusRes]
        .filter((r): r is PromiseRejectedResult => r.status === "rejected")
        .map((r) => toReadError(r.reason));

      let nextPolicy = accessPolicyRef.current;
      if (policyRes.status === "fulfilled") {
        nextPolicy = policyRes.value;
        accessPolicyRef.current = policyRes.value;
        setAccessPolicy(policyRes.value);
      }

      let nextPresence = presenceRef.current;
      if (presRes.status === "fulfilled") {
        nextPresence = presRes.value;
        presenceRef.current = presRes.value;
        setPresence(presRes.value);
      } else if (nextPolicy?.require_terminal) {
        // Fail closed when presence status cannot be read under require_terminal (#6).
        nextPresence = { verified: false, expires_at: null, remaining_ms: 0 };
        presenceRef.current = nextPresence;
        setPresence(nextPresence);
      }

      const expiredNow =
        nextPresence.verified &&
        nextPresence.expires_at !== null &&
        nextPresence.expires_at <= Date.now();
      if (expiredNow) {
        nextPresence = { verified: false, expires_at: null, remaining_ms: 0 };
        presenceRef.current = nextPresence;
        setPresence(nextPresence);
      }

      const gated = Boolean(nextPolicy?.require_terminal && !nextPresence.verified);
      if (gated) {
        if (!presenceGatedRef.current) {
          activateMask();
        }
        // Still keep daemonStatus for SettingsPage counts (non-protected), but do NOT expose
        // pendingTotal badge or trigger protected content refreshes while masked.
        if (statusRes.status === "fulfilled") {
          setDaemonStatus(statusRes.value);
          lastSeqRef.current = statusRes.value.latest_seq;
        }
        return rejectedErrors;
      }

      presenceGatedRef.current = false;
      setPresenceGated(false);

      if (statusRes.status === "fulfilled") {
        const st = statusRes.value;
        setDaemonStatus(st);
        setPendingTotal(st.pending_reviews);
        const prevSeq = lastSeqRef.current;
        lastSeqRef.current = st.latest_seq;
        if (
          opts.forceRefresh ||
          (opts.emitSeqRefresh && prevSeq !== null && st.latest_seq !== prevSeq)
        ) {
          setRefreshToken((n) => n + 1);
        }
      } else if (opts.forceRefresh) {
        setRefreshToken((n) => n + 1);
      }

      return rejectedErrors;
    },
    [activateMask, transport],
  );

  // Re-check connectionStatus() whenever any read/refresh hits a connection or protocol error (A5, #11).
  const probeConnection = useCallback(async () => {
    if (connProbeInFlightRef.current) {
      return;
    }
    connProbeInFlightRef.current = true;
    setReconnectingBusy(true);
    try {
      const nextConn = await transport.connectionStatus();
      if (nextConn.state === "connected") {
        const wasReconnecting = reconnectingRef.current;
        wasConnectedRef.current = true;
        setConnection(nextConn);
        setReconnecting(false);
        await fetchConnectedMetadata({
          emitSeqRefresh: false,
          forceRefresh: wasReconnecting,
        });
        // Always signal recovery so any page whose last load failed retries immediately,
        // even if `reconnecting` was never entered (Blocking #11).
        setReconnectToken((n) => n + 1);
      } else if (nextConn.state === "daemon_unavailable" && wasConnectedRef.current) {
        setReconnecting(true);
      } else {
        setReconnecting(false);
        setConnection(nextConn);
      }
    } catch (rawErr) {
      const err = toReadError(rawErr);
      if (wasConnectedRef.current && err.kind === "daemon_unavailable") {
        setReconnecting(true);
      } else {
        setReconnecting(false);
        setConnection({
          state:
            err.kind === "client_outdated" ||
            err.kind === "daemon_outdated" ||
            err.kind === "not_installed"
              ? err.kind
              : "daemon_unavailable",
          data_dir: "",
          is_default_dir: true,
          client_version: "0.1.0-alpha.0",
          client_rpc_version: 1,
          daemon_version: null,
          daemon_rpc_version: null,
          store_schema_version: null,
          message: err.message,
        });
      }
    } finally {
      connProbeInFlightRef.current = false;
      setReconnectingBusy(false);
    }
  }, [fetchConnectedMetadata, transport]);

  const handleConnectionIssue = useCallback(
    (err: AppError) => {
      if (!isConnectionOrProtocolError(err)) {
        return;
      }
      void probeConnection();
    },
    [probeConnection],
  );

  const syncMetadata = useCallback(
    async (opts: { emitSeqRefresh?: boolean } = {}) => {
      if (reconnectingRef.current) {
        await probeConnection();
        return;
      }

      const rejectedErrors = await fetchConnectedMetadata({
        emitSeqRefresh: opts.emitSeqRefresh,
      });

      const connErr = rejectedErrors.find((e) => isConnectionOrProtocolError(e));
      if (connErr) {
        await probeConnection();
      } else if (rejectedErrors.length === 0) {
        // Also let any previously failed page recover on focus/poll even if seq didn't change (#11).
        setReconnectToken((n) => n + 1);
      }
    },
    [fetchConnectedMetadata, probeConnection],
  );

  const bootstrap = useCallback(async () => {
    setConnecting(true);
    try {
      const [savedTheme, conn] = await Promise.all([
        transport.getThemePreference().catch((): ThemePreference => "system"),
        transport.connectionStatus(),
      ]);
      setThemePref(savedTheme);
      setConnection(conn);
      setReconnecting(false);

      if (conn.state === "connected") {
        wasConnectedRef.current = true;
        const rejectedErrors = await fetchConnectedMetadata({ emitSeqRefresh: false });
        const connErr = rejectedErrors.find((e) => isConnectionOrProtocolError(e));
        if (connErr) {
          await probeConnection();
        }
      }
    } catch (rawErr) {
      const err = toReadError(rawErr);
      setConnection({
        state: "daemon_unavailable",
        data_dir: "",
        is_default_dir: true,
        client_version: "0.1.0-alpha.0",
        client_rpc_version: 1,
        daemon_version: null,
        daemon_rpc_version: null,
        store_schema_version: null,
        message: err.message,
      });
    } finally {
      setConnecting(false);
    }
  }, [fetchConnectedMetadata, probeConnection, transport]);

  useEffect(() => {
    let cancelled = false;
    void Promise.resolve().then(() => {
      if (!cancelled) {
        void bootstrap();
      }
    });
    return () => {
      cancelled = true;
    };
  }, [bootstrap]);

  // Visible-only 15-second + focus/visibilitychange polling (§4, §12.4, A5, Blocking #6).
  useEffect(() => {
    if (connection?.state !== "connected") {
      return;
    }

    const checkExpiryBeforeReveal = () => {
      const pol = accessPolicyRef.current;
      const pres = presenceRef.current;
      if (
        pol?.require_terminal &&
        pres.verified &&
        pres.expires_at !== null &&
        pres.expires_at <= Date.now()
      ) {
        activateMask({ clearPresence: true });
      }
    };

    const pollIfVisible = () => {
      if (document.visibilityState === "visible") {
        checkExpiryBeforeReveal();
        void syncMetadata({ emitSeqRefresh: true });
      }
    };

    const intervalId = window.setInterval(pollIfVisible, POLL_INTERVAL_MS);
    const onVisChange = () => {
      if (document.visibilityState === "hidden") {
        // Mask immediately while hidden under require_terminal so waking/resuming never flashes
        // protected content before re-checking verification (§12.4, Blocking #6).
        if (accessPolicyRef.current?.require_terminal && !presenceGatedRef.current) {
          activateMask();
        }
        return;
      }
      if (document.visibilityState === "visible") {
        if (accessPolicyRef.current?.require_terminal && !presenceGatedRef.current) {
          activateMask();
        } else {
          checkExpiryBeforeReveal();
        }
        void syncMetadata({ emitSeqRefresh: true });
      }
    };
    const onFocus = () => {
      if (document.visibilityState === "visible") {
        checkExpiryBeforeReveal();
        void syncMetadata({ emitSeqRefresh: true });
      }
    };

    document.addEventListener("visibilitychange", onVisChange);
    window.addEventListener("focus", onFocus);

    return () => {
      window.clearInterval(intervalId);
      document.removeEventListener("visibilitychange", onVisChange);
      window.removeEventListener("focus", onFocus);
    };
  }, [activateMask, connection?.state, syncMetadata]);

  // Promptly mask at exact `presence.expires_at` AND keep remaining time display updated (#6).
  useEffect(() => {
    if (!presence.verified || connection?.state !== "connected") {
      return;
    }

    const checkPresenceNow = async (epochAtStart: number) => {
      try {
        const next = await transport.presenceStatus();
        if (epochAtStart !== maskEpochRef.current) {
          return;
        }
        presenceRef.current = next;
        setPresence(next);
        if (accessPolicyRef.current?.require_terminal && !next.verified) {
          activateMask();
        }
      } catch (rawErr) {
        if (epochAtStart !== maskEpochRef.current) {
          return;
        }
        const err = toReadError(rawErr);
        if (accessPolicyRef.current?.require_terminal) {
          activateMask({ clearPresence: true });
        }
        if (isConnectionOrProtocolError(err)) {
          void probeConnection();
        }
      }
    };

    let expiryTimerId: number | null = null;
    if (presence.expires_at !== null) {
      const delayMs = Math.max(0, presence.expires_at - Date.now());
      expiryTimerId = window.setTimeout(() => {
        if (accessPolicyRef.current?.require_terminal) {
          activateMask({ clearPresence: true });
        } else {
          const unverified: PresenceStatusView = {
            verified: false,
            expires_at: null,
            remaining_ms: 0,
          };
          presenceRef.current = unverified;
          setPresence(unverified);
        }
        void checkPresenceNow(maskEpochRef.current);
      }, delayMs);
    }

    const tickId = window.setInterval(() => {
      void checkPresenceNow(maskEpochRef.current);
    }, PRESENCE_TICK_MS);

    return () => {
      if (expiryTimerId !== null) {
        window.clearTimeout(expiryTimerId);
      }
      window.clearInterval(tickId);
    };
  }, [activateMask, connection?.state, presence.expires_at, presence.verified, probeConnection, transport]);

  const handleChangeTheme = async (next: ThemePreference) => {
    if (themeBusy) return;
    setThemeBusy(true);
    try {
      const saved = await transport.setThemePreference(next);
      setThemePref(saved);
    } catch (rawErr) {
      showToast(presentAppError(toReadError(rawErr)).body, "error");
    } finally {
      setThemeBusy(false);
    }
  };

  const handleQuickFlipTheme = () => {
    void handleChangeTheme(resolvedTheme === "dark" ? "light" : "dark");
  };

  const handleConsumeFocusMemoryId = useCallback(() => {
    setFocusPendingMemoryId(null);
  }, []);

  const handlePendingTotalChange = useCallback((total: number) => {
    if (!presenceGatedRef.current) {
      setPendingTotal(total);
    }
  }, []);

  const handleMutationComplete = useCallback(() => {
    void syncMetadata({ emitSeqRefresh: false });
  }, [syncMetadata]);

  const handlePresenceRequired = useCallback(() => {
    activateMask({ clearPresence: true });
  }, [activateMask]);

  const handleOutcomeUnknown = useCallback((msg: string) => {
    setUnknownBanner(msg);
  }, []);

  const handleJumpToPending = useCallback(
    (memoryId: string) => {
      if (mutationBusy) return;
      setFocusPendingMemoryId(memoryId);
      setPage("review");
    },
    [mutationBusy],
  );

  const handleBatchResultChange = useCallback(
    (result: BatchApproveResultView | null, titles?: ReadonlyMap<string, string>) => {
      if (presenceGatedRef.current) {
        setBatchResult(null);
        setBatchResultTitles(new Map());
        return;
      }
      setBatchResult(result);
      if (titles) {
        setBatchResultTitles(titles);
      } else if (result === null) {
        setBatchResultTitles(new Map());
      }
    },
    [],
  );

  const handleVerifyPresence = async () => {
    if (presenceBusy) return;
    setPresenceBusy(true);
    setPresenceGateError(null);
    const epochAtStart = maskEpochRef.current;
    try {
      const wasGated = presenceGatedRef.current;
      const status = await transport.verifyPresence();
      if (epochAtStart !== maskEpochRef.current) {
        return;
      }
      presenceRef.current = status;
      setPresence(status);
      if (status.verified) {
        presenceGatedRef.current = false;
        setPresenceGated(false);
        if (!wasGated) {
          setRefreshToken((n) => n + 1);
        }
        showToast("已通过身份验证，5 分钟内继续改动无需重复验证。", "success");
      }
    } catch (rawErr) {
      const err = toReadError(rawErr);
      if (isConnectionOrProtocolError(err)) {
        void probeConnection();
      }
      const presented = presentAppError(err);
      setPresenceGateError(presented.body);
      showToast(presented.body, err.kind === "presence_cancelled" ? "warning" : "error", {
        neutralWhenMasked: presented.body,
      });
    } finally {
      setPresenceBusy(false);
    }
  };

  const handleEndVerification = async () => {
    if (presenceBusy) return;
    setPresenceBusy(true);
    // Synchronously bump maskEpochRef and mask protected screens BEFORE awaiting IPC so any
    // in-flight metadata/read request from before this click is immediately invalidated (#6).
    if (accessPolicyRef.current?.require_terminal) {
      activateMask({ clearPresence: true });
    } else {
      maskEpochRef.current += 1;
      const unverified: PresenceStatusView = {
        verified: false,
        expires_at: null,
        remaining_ms: 0,
      };
      presenceRef.current = unverified;
      setPresence(unverified);
    }
    try {
      await transport.endVerification();
      const status = await transport.presenceStatus();
      presenceRef.current = status;
      setPresence(status);
      if (accessPolicyRef.current?.require_terminal && !status.verified) {
        if (!presenceGatedRef.current) {
          activateMask();
        }
      }
      showToast("已结束验证状态。", "success", {
        neutralWhenMasked: "已结束验证状态。",
      });
    } catch (rawErr) {
      const body = presentAppError(toReadError(rawErr)).body;
      showToast(body, "error", { neutralWhenMasked: body });
    } finally {
      setPresenceBusy(false);
    }
  };

  const handlePresenceSidebarClick = () => {
    if (presence.verified) {
      void handleEndVerification();
    } else {
      void handleVerifyPresence();
    }
  };

  // Single source of truth for unsaved-edit dirty status (Blocking #8).
  const reviewDirty = Boolean(
    reviewDraft && isDraftDirty(reviewDraft.draft, reviewDraft.baseline),
  );
  const memoryDirty = Boolean(
    memoryDraft && isDraftDirty(memoryDraft.draft, memoryDraft.baseline),
  );
  const activePageDirty =
    (page === "review" && reviewDirty) || (page === "memories" && memoryDirty);

  const handleSelectPage = (target: AppPage) => {
    if (target === page || mutationBusy) return;
    // While masked, switching to Settings and back must NEVER wipe in-memory drafts (#8).
    if (presenceGated) {
      setPage(target);
      return;
    }
    if (activePageDirty) {
      setPendingNavPage(target);
      return;
    }
    // Only an untouched editor on the page being left is closed.
    if (page === "review" && !reviewDirty) {
      setReviewDraft(null);
    }
    if (page === "memories" && !memoryDirty) {
      setMemoryDraft(null);
    }
    setPage(target);
  };

  const handleRefreshStatus = async () => {
    setStatusRefreshing(true);
    try {
      await syncMetadata({ emitSeqRefresh: true });
    } finally {
      setStatusRefreshing(false);
    }
  };

  const isConnected = connection?.state === "connected";
  const projects = daemonStatus?.projects ?? [];

  return (
    <div className="app-shell">
      <div className="app-body">
        <Sidebar
          activePage={page}
          pendingCount={isConnected && !presenceGated ? pendingTotal : 0}
          presence={presence}
          presenceBusy={presenceBusy}
          navDisabled={mutationBusy}
          onSelectPage={handleSelectPage}
          onPresenceAction={handlePresenceSidebarClick}
        />

        <main className="main-area">
          {connection && !connection.is_default_dir && connection.data_dir && (
            <div className="custom-home-banner" role="status">
              <Icon name="warning" size={16} />
              <span className="bidi-isolate">
                正在使用指定数据目录（SILTBED_HOME）：{connection.data_dir}
              </span>
            </div>
          )}

          <header className="main-header" data-tauri-drag-region>
            <h1 className="main-header-title" data-tauri-drag-region>
              {pageTitle(page)}
            </h1>
            <button
              type="button"
              className="btn btn-subtle btn-icon"
              aria-label={resolvedTheme === "dark" ? "切换到浅色主题" : "切换到深色主题"}
              title={resolvedTheme === "dark" ? "切换到浅色主题" : "切换到深色主题"}
              disabled={themeBusy}
              onClick={handleQuickFlipTheme}
            >
              <Icon name={resolvedTheme === "dark" ? "weather_sunny" : "weather_moon"} />
            </button>
          </header>

          <div className="workspace-surface">
            {isConnected && reconnecting && (
              <ReconnectingBanner
                busy={reconnectingBusy}
                onRetryNow={() => void probeConnection()}
              />
            )}

            {unknownBanner && (
              <OutcomeUnknownBanner
                message={unknownBanner}
                onRefresh={() => {
                  setUnknownBanner(null);
                  void syncMetadata({ emitSeqRefresh: false });
                  setRefreshToken((n) => n + 1);
                }}
                onDismiss={() => setUnknownBanner(null)}
              />
            )}

            {connecting && !connection ? (
              <div className="center-state">
                <p className="muted">正在连接 Siltbed 后台服务…</p>
              </div>
            ) : connection && !isConnected ? (
              <ConnectionView
                status={connection}
                retrying={connecting}
                onRetry={() => void bootstrap()}
              />
            ) : page === "settings" && connection ? (
              <SettingsPage
                themePreference={themePref}
                themeBusy={themeBusy}
                connectionStatus={connection}
                daemonStatus={daemonStatus}
                accessPolicy={accessPolicy}
                refreshing={statusRefreshing}
                onChangeTheme={(pref) => void handleChangeTheme(pref)}
                onRefreshStatus={() => void handleRefreshStatus()}
              />
            ) : presenceGated ? (
              <PresenceGateView
                busy={presenceBusy}
                errorMessage={presenceGateError}
                onVerify={() => void handleVerifyPresence()}
              />
            ) : page === "review" ? (
              <PendingReviewsPage
                transport={transport}
                projects={projects}
                refreshToken={refreshToken}
                reconnectToken={reconnectToken}
                initialFocusMemoryId={focusPendingMemoryId}
                onConsumeFocusMemoryId={handleConsumeFocusMemoryId}
                onPendingTotalChange={handlePendingTotalChange}
                onMutationComplete={handleMutationComplete}
                onMutationBusyChange={setMutationBusy}
                onPresenceRequired={handlePresenceRequired}
                onConnectionIssue={handleConnectionIssue}
                onOutcomeUnknown={handleOutcomeUnknown}
                onToast={showToast}
                savedDraft={reviewDraft}
                onSavedDraftChange={setReviewDraft}
                batchResult={batchResult}
                batchResultTitles={batchResultTitles}
                onBatchResultChange={handleBatchResultChange}
                initialBatchMode={initialOptions?.initialBatchMode}
                initialEditMode={initialOptions?.initialEditMode}
              />
            ) : (
              <MemoriesPage
                transport={transport}
                projects={projects}
                refreshToken={refreshToken}
                reconnectToken={reconnectToken}
                onJumpToPending={handleJumpToPending}
                onMutationComplete={handleMutationComplete}
                onMutationBusyChange={setMutationBusy}
                onPresenceRequired={handlePresenceRequired}
                onConnectionIssue={handleConnectionIssue}
                onOutcomeUnknown={handleOutcomeUnknown}
                onToast={showToast}
                savedDraft={memoryDraft}
                onSavedDraftChange={setMemoryDraft}
              />
            )}
          </div>
        </main>
      </div>

      <ToastBanner toast={toast} />

      {pendingNavPage && !presenceGated && (
        <ConfirmDialog
          title="放弃尚未保存的修改？"
          description="你正在编辑记忆内容，切换页面会丢掉刚才写的内容。"
          confirmLabel="放弃并切换"
          cancelLabel="留在当前页"
          onConfirm={() => {
            const next = pendingNavPage;
            setPendingNavPage(null);
            if (page === "review") setReviewDraft(null);
            if (page === "memories") setMemoryDraft(null);
            setPage(next);
          }}
          onCancel={() => setPendingNavPage(null)}
        />
      )}
    </div>
  );
}
