import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import type { DesktopTransport } from "../api/types";
import type { AppError, MemoryDetailView, SupersedeTargetView } from "../bindings";
import { isConnectionOrProtocolError, presentAppError, toReadError } from "../utils/error";

export interface SupersedeLoadState {
  status: "idle" | "loading" | "loaded" | "error";
  targetMemoryId: string | null;
  targetVersionId: string | null;
  detail: MemoryDetailView | null;
  error: string | null;
}

const IDLE_SUPERSEDE: SupersedeLoadState = {
  status: "idle",
  targetMemoryId: null,
  targetVersionId: null,
  detail: null,
  error: null,
};

interface UseSupersedeTargetParams {
  transport: DesktopTransport;
  target: SupersedeTargetView | null;
  selectionEpoch: number;
  onPresenceRequired: () => void;
  onConnectionIssue: (err: AppError) => void;
}

/**
 * Loads and verifies the supersede target's exact memory ID & version ID (A3, Blocking #1).
 * Clears immediately whenever the target or selection changes so a stale target can never be
 * displayed or confirmed.
 */
export function useSupersedeTarget({
  transport,
  target,
  selectionEpoch,
  onPresenceRequired,
  onConnectionIssue,
}: UseSupersedeTargetParams) {
  const [state, setState] = useState<SupersedeLoadState>(IDLE_SUPERSEDE);
  const [retryTick, setRetryTick] = useState<number>(0);
  const reqRef = useRef<number>(0);
  const onPresenceRequiredRef = useRef(onPresenceRequired);
  const onConnectionIssueRef = useRef(onConnectionIssue);

  useEffect(() => {
    onPresenceRequiredRef.current = onPresenceRequired;
    onConnectionIssueRef.current = onConnectionIssue;
  }, [onConnectionIssue, onPresenceRequired]);

  const targetMemoryId = target?.memory_id ?? null;
  const targetVersionId = target ? (target.effective_version_id ?? target.head_version_id) : null;

  useEffect(() => {
    let cancelled = false;
    const reqId = ++reqRef.current;

    void Promise.resolve().then(async () => {
      if (cancelled || reqId !== reqRef.current) return;
      if (!targetMemoryId || !targetVersionId) {
        setState(IDLE_SUPERSEDE);
        return;
      }

      setState({
        status: "loading",
        targetMemoryId,
        targetVersionId,
        detail: null,
        error: null,
      });

      try {
        const res = await transport.memoryDetail({
          memory_id: targetMemoryId,
          version_id: targetVersionId,
        });
        if (cancelled || reqId !== reqRef.current) return;

        if (res.outcome === "found") {
          if (
            res.detail.memory_id === targetMemoryId &&
            res.detail.version.version_id === targetVersionId
          ) {
            setState({
              status: "loaded",
              targetMemoryId,
              targetVersionId,
              detail: res.detail,
              error: null,
            });
          } else {
            setState({
              status: "error",
              targetMemoryId,
              targetVersionId,
              detail: null,
              error: "目标记忆版本与待审记录不一致，请刷新后重新核对。",
            });
          }
        } else {
          setState({
            status: "error",
            targetMemoryId,
            targetVersionId,
            detail: null,
            error: "没有读到要取代的目标记忆，无法确认取代对象。",
          });
        }
      } catch (rawErr) {
        if (cancelled || reqId !== reqRef.current) return;
        const err = toReadError(rawErr);
        if (err.kind === "presence_required") {
          onPresenceRequiredRef.current();
          return;
        }
        if (isConnectionOrProtocolError(err)) {
          onConnectionIssueRef.current(err);
        }
        setState({
          status: "error",
          targetMemoryId,
          targetVersionId,
          detail: null,
          error: presentAppError(err).body,
        });
      }
    });

    return () => {
      cancelled = true;
    };
  }, [retryTick, selectionEpoch, targetMemoryId, targetVersionId, transport]);

  const verifiedDetail = useMemo(() => {
    if (!target || !targetVersionId || state.status !== "loaded" || !state.detail) {
      return null;
    }
    if (
      state.detail.memory_id !== target.memory_id ||
      state.detail.version.version_id !== targetVersionId
    ) {
      return null;
    }
    return state.detail;
  }, [state, target, targetVersionId]);

  const applyDisabledReason = useMemo(() => {
    if (!target) return null;
    if (target.is_pinned || (verifiedDetail !== null && verifiedDetail.pinned_at !== null)) {
      return "目标记忆已锁定，需先解除锁定才能取代";
    }
    if (state.status === "loading") {
      return "正在读取目标记忆内容，读取完成后才能批准并取代";
    }
    if (!verifiedDetail) {
      return "未读到目标记忆内容，不能执行取代；你可以先重试读取或选择「只批准」";
    }
    return null;
  }, [state.status, target, verifiedDetail]);

  const retry = useCallback(() => {
    setRetryTick((n) => n + 1);
  }, []);

  const reset = useCallback(() => {
    reqRef.current += 1;
    setState(IDLE_SUPERSEDE);
  }, []);

  return {
    supersedeState: state,
    verifiedSupersedeDetail: verifiedDetail,
    supersedeApplyDisabledReason: applyDisabledReason,
    retrySupersedeTarget: retry,
    resetSupersedeTarget: reset,
  };
}
