import { useCallback, useEffect, useRef, useState } from "react";
import type { DesktopTransport } from "../api/types";
import type {
  AppError,
  EventWindowView,
  EvidenceSummaryView,
  PendingReviewItemView,
} from "../bindings";
import { isConnectionOrProtocolError, isMemoryChangedError, toReadError } from "../utils/error";
import { fetchEventWindowForQuote } from "../utils/eventContextLoader";
import type { DisplayedPendingVersion } from "../utils/pendingView";

export interface EvidenceContextSlot {
  open: boolean;
  expanded: boolean;
  loading: boolean;
  window: EventWindowView | null;
  message: string | null;
}

interface UseEvidenceContextsParams {
  transport: DesktopTransport;
  displayedItem: PendingReviewItemView | null;
  displayedVersion: DisplayedPendingVersion | null;
  selectionEpoch: number;
  onPresenceRequired: () => void;
  onConnectionIssue: (err: AppError) => void;
  onMemoryChanged: () => void;
}

/**
 * Manages per-evidence transcript windows for the currently displayed pending version.
 * - Matched evidence: fetches surrounding messages and follows `text_from` chunks on long messages
 *   when the quote is past the initial slice (Blocking #10).
 * - Unmatched evidence: resolves anchor strictly for `displayedVersion.versionId`; states clearly
 *   when prior conversation for this version cannot be located (Blocking #10).
 */
export function useEvidenceContexts({
  transport,
  displayedItem,
  displayedVersion,
  selectionEpoch,
  onPresenceRequired,
  onConnectionIssue,
  onMemoryChanged,
}: UseEvidenceContextsParams) {
  const [contexts, setContexts] = useState<Record<number, EvidenceContextSlot>>({});
  const sessionRef = useRef<number>(0);
  const ordReqRef = useRef<Map<number, number>>(new Map());
  const onPresenceRequiredRef = useRef(onPresenceRequired);
  const onConnectionIssueRef = useRef(onConnectionIssue);
  const onMemoryChangedRef = useRef(onMemoryChanged);

  useEffect(() => {
    onPresenceRequiredRef.current = onPresenceRequired;
    onConnectionIssueRef.current = onConnectionIssue;
    onMemoryChangedRef.current = onMemoryChanged;
  }, [onConnectionIssue, onMemoryChanged, onPresenceRequired]);

  const reset = useCallback(() => {
    sessionRef.current += 1;
    ordReqRef.current.clear();
    setContexts({});
  }, []);

  const loadEvidenceContext = useCallback(
    async (
      item: PendingReviewItemView,
      dv: DisplayedPendingVersion,
      ev: EvidenceSummaryView,
      expanded: boolean,
    ) => {
      const sessionAtStart = sessionRef.current;
      const reqId = (ordReqRef.current.get(ev.ord) ?? 0) + 1;
      ordReqRef.current.set(ev.ord, reqId);

      const isCurrent = () =>
        sessionRef.current === sessionAtStart && ordReqRef.current.get(ev.ord) === reqId;

      setContexts((prev) => ({
        ...prev,
        [ev.ord]: {
          open: true,
          expanded,
          loading: true,
          window: prev[ev.ord]?.window ?? null,
          message: null,
        },
      }));

      try {
        if (ev.source_state === "matched" && ev.event_id) {
          const outcome = await fetchEventWindowForQuote(transport, {
            eventId: ev.event_id,
            sessionId: null,
            before: expanded ? 20 : 2,
            after: expanded ? 20 : 2,
            quote: ev.quote,
            isCurrent,
          });
          if (!isCurrent()) return;
          if (outcome.outcome === "found") {
            setContexts((prev) => ({
              ...prev,
              [ev.ord]: {
                open: true,
                expanded,
                loading: false,
                window: outcome.detail,
                message: null,
              },
            }));
          } else {
            setContexts((prev) => ({
              ...prev,
              [ev.ord]: {
                open: true,
                expanded,
                loading: false,
                window: null,
                message: "该会话尚未入库或原话对应的消息已删除，无法显示前后对话。",
              },
            }));
          }
          return;
        }

        // Unmatched / non-matched: look up version-scoped anchor using displayed versionId (A1, #10).
        const detailOutcome = await transport.memoryDetail({
          memory_id: item.memory_id,
          version_id: dv.versionId,
        });
        if (!isCurrent()) return;
        if (detailOutcome.outcome !== "found" || !detailOutcome.detail.anchor) {
          setContexts((prev) => ({
            ...prev,
            [ev.ord]: {
              open: true,
              expanded,
              loading: false,
              window: null,
              message: "无法定位这一版提交前的对话（该会话尚未入库、已删除或未记录会话信息）。",
            },
          }));
          return;
        }

        const anchor = detailOutcome.detail.anchor;
        const ctxOutcome = await transport.eventContext({
          event_id: anchor.event_id,
          session_id: anchor.session_id,
          before: expanded ? 20 : 4,
          after: expanded ? 20 : 0,
          text_from: 0,
        });
        if (!isCurrent()) return;
        if (ctxOutcome.outcome === "found") {
          setContexts((prev) => ({
            ...prev,
            [ev.ord]: {
              open: true,
              expanded,
              loading: false,
              window: ctxOutcome.detail,
              message: null,
            },
          }));
        } else {
          setContexts((prev) => ({
            ...prev,
            [ev.ord]: {
              open: true,
              expanded,
              loading: false,
              window: null,
              message: "无法定位这一版提交前的对话（对应消息已删除或尚未入库）。",
            },
          }));
        }
      } catch (rawErr) {
        if (!isCurrent()) return;
        const err = toReadError(rawErr);
        if (err.kind === "presence_required") {
          onPresenceRequiredRef.current();
        } else if (isConnectionOrProtocolError(err)) {
          onConnectionIssueRef.current(err);
          setContexts((prev) => ({
            ...prev,
            [ev.ord]: {
              open: true,
              expanded,
              loading: false,
              window: null,
              message: "暂时无法连接后台服务，无法读取前后对话。",
            },
          }));
        } else if (isMemoryChangedError(err)) {
          onMemoryChangedRef.current();
          setContexts((prev) => ({
            ...prev,
            [ev.ord]: {
              open: true,
              expanded,
              loading: false,
              window: null,
              message: "记忆内容已变化，请重新加载后再看。",
            },
          }));
        } else {
          setContexts((prev) => ({
            ...prev,
            [ev.ord]: {
              open: true,
              expanded,
              loading: false,
              window: null,
              message: "暂时无法读取前后对话。",
            },
          }));
        }
      }
    },
    [transport],
  );

  const collapseEvidenceContext = useCallback((ord: number) => {
    setContexts((prev) => ({
      ...prev,
      [ord]: {
        open: false,
        expanded: false,
        loading: false,
        window: prev[ord]?.window ?? null,
        message: prev[ord]?.message ?? null,
      },
    }));
  }, []);

  // Auto-reset and auto-open the first evidence item whenever selection/version changes (B3).
  useEffect(() => {
    let cancelled = false;
    sessionRef.current += 1;
    ordReqRef.current.clear();

    void Promise.resolve().then(() => {
      if (cancelled) return;
      setContexts({});
      if (!displayedItem || !displayedVersion) {
        return;
      }
      const firstEvidence = displayedVersion.evidence[0];
      if (!firstEvidence) {
        return;
      }
      void loadEvidenceContext(displayedItem, displayedVersion, firstEvidence, false);
    });

    return () => {
      cancelled = true;
    };
  }, [displayedItem, displayedVersion, loadEvidenceContext, selectionEpoch]);

  return {
    evidenceContexts: contexts,
    loadEvidenceContext,
    collapseEvidenceContext,
    resetEvidenceContexts: reset,
  };
}
