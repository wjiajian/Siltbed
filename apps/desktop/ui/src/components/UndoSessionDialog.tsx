import { useCallback, useEffect, useRef, useState } from "react";
import type { DesktopTransport } from "../api/types";
import type {
  AppError,
  UndoPlanView,
  UndoSessionReportView,
  UndoSkippedMemoryView,
} from "../bindings";
import type { UndoDialogSubmitResult } from "../hooks/useMaintenance";
import { useDialogFocus } from "../utils/dialogFocus";
import { isConnectionOrProtocolError, presentAppError, toReadError } from "../utils/error";
import { providerLabel } from "../utils/format";
import {
  formatUndoSummarySentence,
  undoActionLabel,
  undoSkipReasonLabel,
} from "../utils/maintenanceFormat";
import { Icon } from "./Icon";

export interface UndoSessionDialogProps {
  transport: DesktopTransport;
  provider: string;
  nativeSessionId: string;
  sessionLabel?: string;
  submitting: boolean;
  onExecuteUndo(input: {
    provider: string;
    nativeSessionId: string;
    planToken: string;
  }): Promise<UndoDialogSubmitResult>;
  /** Rebuilt while checking an unknown outcome: keep saying so instead of offering a new plan. */
  resumeUnknown: boolean;
  /** After an unknown outcome the dialog reads the plan again, so it stops showing a final result. */
  onPlanReread(outcomeUnknown: boolean): void;
  onClose(): void;
  onGoToPending(): void;
  onConnectionIssue(err: AppError): void;
}

type UndoDialogState =
  | { kind: "loading" }
  | { kind: "error"; message: string }
  | { kind: "nothing_to_undo"; skipped: UndoSkippedMemoryView[] }
  | { kind: "planned"; plan: UndoPlanView }
  | { kind: "undone"; report: UndoSessionReportView }
  | {
      kind: "unknown";
      checkStatus: "idle" | "checking" | "checked" | "error";
      remainingUndoable: number | null;
      checkError: string | null;
    };

export function UndoSessionDialog({
  transport,
  provider,
  nativeSessionId,
  sessionLabel,
  submitting,
  onExecuteUndo,
  resumeUnknown,
  onPlanReread,
  onClose,
  onGoToPending,
  onConnectionIssue,
}: UndoSessionDialogProps) {
  // Only the value at mount matters; later changes come from this dialog itself.
  const [startUnknown] = useState(resumeUnknown);
  const [state, setState] = useState<UndoDialogState>({ kind: "loading" });
  const [notice, setNotice] = useState<{
    tone: "warning" | "error";
    text: string;
  } | null>(null);

  const dialogRef = useRef<HTMLDivElement | null>(null);
  const closeBtnRef = useRef<HTMLButtonElement | null>(null);
  const reqSeqRef = useRef<number>(0);
  const mountedRef = useRef<boolean>(true);

  useDialogFocus({
    dialogRef,
    initialFocusRef: closeBtnRef,
    busy: submitting,
    onClose,
  });

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
      reqSeqRef.current += 1;
    };
  }, []);

  const loadPlan = useCallback(
    async (opts: { keepNotice?: boolean } = {}) => {
      const seq = ++reqSeqRef.current;
      if (!opts.keepNotice) {
        setNotice(null);
      }
      setState({ kind: "loading" });

      try {
        const res = await transport.undoSessionPlan({
          provider,
          native_session_id: nativeSessionId,
        });
        if (!mountedRef.current || seq !== reqSeqRef.current) return;
        if (res.outcome === "nothing_to_undo") {
          setState({ kind: "nothing_to_undo", skipped: res.detail.skipped });
          return;
        }
        setState({ kind: "planned", plan: res.detail });
      } catch (rawErr) {
        if (!mountedRef.current || seq !== reqSeqRef.current) return;
        const err = toReadError(rawErr);
        if (isConnectionOrProtocolError(err)) {
          onConnectionIssue(err);
        }
        setState({ kind: "error", message: presentAppError(err).body });
      }
    },
    [nativeSessionId, onConnectionIssue, provider, transport],
  );

  // §20.4: 结果未知时「查一下」重读计划，只说现在还有几条可撤，不断言刚才成功。
  const checkUnknown = useCallback(async () => {
    const seq = ++reqSeqRef.current;
    setState({
      kind: "unknown",
      checkStatus: "checking",
      remainingUndoable: null,
      checkError: null,
    });
    try {
      const res = await transport.undoSessionPlan({
        provider,
        native_session_id: nativeSessionId,
      });
      if (!mountedRef.current || seq !== reqSeqRef.current) return;
      const remaining = res.outcome === "planned" ? res.detail.memories.length : 0;
      setState({
        kind: "unknown",
        checkStatus: "checked",
        remainingUndoable: remaining,
        checkError: null,
      });
    } catch (rawErr) {
      if (!mountedRef.current || seq !== reqSeqRef.current) return;
      const err = toReadError(rawErr);
      if (isConnectionOrProtocolError(err)) {
        onConnectionIssue(err);
      }
      setState({
        kind: "unknown",
        checkStatus: "error",
        remainingUndoable: null,
        checkError: presentAppError(err).body,
      });
    }
  }, [nativeSessionId, onConnectionIssue, provider, transport]);

  useEffect(() => {
    let cancelled = false;
    void Promise.resolve().then(() => {
      if (!cancelled) {
        void (startUnknown ? checkUnknown() : loadPlan());
      }
    });
    return () => {
      cancelled = true;
    };
  }, [checkUnknown, loadPlan, startUnknown]);

  const handleConfirmUndo = async () => {
    if (state.kind !== "planned" || submitting) return;
    setNotice(null);
    const outcome = await onExecuteUndo({
      provider,
      nativeSessionId,
      planToken: state.plan.plan_token,
    });
    if (!mountedRef.current) return;

    if (outcome.status === "plan_changed") {
      setNotice({
        tone: "warning",
        text: "内容刚才变了，什么都没撤销。请重新看一遍。",
      });
      void loadPlan({ keepNotice: true });
      return;
    }
    if (outcome.status === "undone") {
      setState({ kind: "undone", report: outcome.report });
      return;
    }
    if (outcome.status === "cancelled") {
      setNotice({
        tone: "warning",
        text: "已取消验证，什么都没撤销。",
      });
      return;
    }
    if (outcome.status === "detached") {
      return;
    }
    if (outcome.status === "unknown") {
      setState({
        kind: "unknown",
        checkStatus: "idle",
        remainingUndoable: null,
        checkError: null,
      });
      return;
    }
    setNotice({
      tone: "error",
      text: presentAppError(outcome.error).body,
    });
  };

  const anyHiddenChars =
    (state.kind === "planned" &&
      (state.plan.memories.some((m) => m.hidden_chars) ||
        state.plan.skipped.some((s) => s.hidden_chars))) ||
    (state.kind === "nothing_to_undo" && state.skipped.some((s) => s.hidden_chars));

  return (
    <div className="confirm-backdrop" role="presentation">
      <div
        ref={dialogRef}
        role="dialog"
        aria-modal="true"
        aria-labelledby="undo-dialog-title"
        tabIndex={-1}
        className="flyout maintenance-dialog"
      >
        <div className="maintenance-dialog-head">
          <div className="maintenance-dialog-title-row">
            <Icon name="arrow_undo" />
            <h2 id="undo-dialog-title" className="maintenance-dialog-title">
              撤销会话写入的记忆
            </h2>
          </div>
          <button
            ref={closeBtnRef}
            type="button"
            className="btn btn-subtle btn-icon"
            aria-label="关闭对话框"
            disabled={submitting}
            onClick={onClose}
          >
            <Icon name="dismiss" size={16} />
          </button>
        </div>

        <div className="maintenance-dialog-scroll">
          <p className="muted bidi-isolate">
            来源：{providerLabel(provider)}
            {sessionLabel ? ` · ${sessionLabel}` : ` · 会话 ${nativeSessionId}`}
          </p>

          {notice && (
            <div
              className={
                notice.tone === "error"
                  ? "notice-card notice-danger"
                  : "notice-card notice-warning"
              }
              role="alert"
            >
              <Icon
                name={notice.tone === "error" ? "error_circle" : "warning"}
                className={notice.tone === "error" ? "notice-icon-bad" : "notice-icon-warn"}
              />
              <span className="notice-body">{notice.text}</span>
            </div>
          )}

          {anyHiddenChars && (
            <div className="notice-card notice-warning" role="status">
              <Icon name="warning" className="notice-icon-warn" />
              <span className="notice-body">
                部分记忆标题包含不可见字符或控制字符，显示时已自动过滤。
              </span>
            </div>
          )}

          {state.kind === "loading" ? (
            <div className="maintenance-dialog-state">
              <p className="muted">正在读取撤销计划…</p>
            </div>
          ) : state.kind === "error" ? (
            <div className="maintenance-dialog-state">
              <p className="tone-error">{state.message}</p>
              <button type="button" className="btn" onClick={() => void loadPlan()}>
                <Icon name="arrow_sync" size={16} />
                <span>重试</span>
              </button>
            </div>
          ) : state.kind === "nothing_to_undo" ? (
            <div className="purge-plan-sections">
              <div className="notice-card" role="status">
                <Icon name="info" />
                <span className="notice-body">没有可以撤销的记忆。</span>
              </div>

              {state.skipped.length > 0 && (
                <section className="purge-section" aria-label="不会动的记忆">
                  <h3 className="purge-section-title">
                    不会动（{state.skipped.length} 条）
                  </h3>
                  <div className="purge-group-box">
                    <ul className="purge-preview-list">
                      {state.skipped.map((s) => (
                        <li key={s.memory_id} className="purge-preview-row">
                          <span className="bidi-isolate">
                            {s.title || s.memory_id}
                            {(s.background ?? false) && (
                              <span className="reflect-badge reflect-badge-inline">后台整理</span>
                            )}
                          </span>
                          <span className="muted">{undoSkipReasonLabel(s.reason)}</span>
                        </li>
                      ))}
                    </ul>
                  </div>
                </section>
              )}

              <p className="muted">
                不删除任何内容，归档的以后可以恢复；对话原文不受影响。撤销后，以后也不再从这段对话整理。
              </p>
            </div>
          ) : state.kind === "planned" ? (
            <div className="purge-plan-sections">
              <section className="purge-section" aria-label="将要撤销的记忆">
                <h3 className="purge-section-title">
                  将要撤销（{state.plan.memories.length} 条）
                </h3>
                {state.plan.needs_approval_count > 0 && (
                  <p className="muted">
                    其中 {state.plan.needs_approval_count}{" "}
                    条会写入恢复到之前内容的新版本，需要你去待审页重新批准。
                  </p>
                )}
                <div className="purge-group-box">
                  <ul className="purge-preview-list">
                    {state.plan.memories.map((m) => (
                      <li key={m.memory_id} className="purge-preview-row">
                        <span className="bidi-isolate">
                          {m.title || m.memory_id}
                          {(m.background ?? false) && (
                            <span className="reflect-badge reflect-badge-inline">后台整理</span>
                          )}
                        </span>
                        <span className="muted">
                          {m.actions.map(undoActionLabel).join("；")}
                        </span>
                      </li>
                    ))}
                  </ul>
                </div>
              </section>

              {state.plan.skipped.length > 0 && (
                <section className="purge-section" aria-label="不会动的记忆">
                  <h3 className="purge-section-title">
                    不会动（{state.plan.skipped.length} 条）
                  </h3>
                  <div className="purge-group-box">
                    <ul className="purge-preview-list">
                      {state.plan.skipped.map((s) => (
                        <li key={s.memory_id} className="purge-preview-row">
                          <span className="bidi-isolate">
                            {s.title || s.memory_id}
                            {(s.background ?? false) && (
                              <span className="reflect-badge reflect-badge-inline">后台整理</span>
                            )}
                          </span>
                          <span className="muted">{undoSkipReasonLabel(s.reason)}</span>
                        </li>
                      ))}
                    </ul>
                  </div>
                </section>
              )}

              <p className="muted">
                不删除任何内容，归档的以后可以恢复；对话原文不受影响。撤销后，以后也不再从这段对话整理。
              </p>
            </div>
          ) : state.kind === "undone" ? (
            <div className="purge-plan-sections">
              <div className="notice-card" role="status">
                <Icon name="checkmark_circle" />
                <div className="notice-body">
                  <p className="notice-title">已完成撤销</p>
                  <p>{formatUndoSummarySentence(state.report)}</p>
                </div>
              </div>
            </div>
          ) : (
            <div className="purge-plan-sections">
              <div className="notice-card notice-danger" role="alert">
                <Icon name="warning" className="notice-icon-bad" />
                <div className="notice-body">
                  <p className="notice-title">不知道有没有撤销成功</p>
                  {state.checkStatus === "checked" ? (
                    <p>
                      {state.remainingUndoable === 0
                        ? "重新核对后，现在没有可以撤销的记忆（无法断定刚才的操作是否成功）。"
                        : `重新核对后，现在还有 ${state.remainingUndoable} 条可以撤销。`}
                    </p>
                  ) : state.checkStatus === "error" ? (
                    <p>核对失败：{state.checkError ?? "暂时无法读取"}。</p>
                  ) : (
                    <p className="muted">
                      撤销请求已发出，但没有收到完整回复。系统不会自动重试，请点「查一下」查看当前还有几条可撤。
                    </p>
                  )}
                </div>
              </div>
            </div>
          )}
        </div>

        <div className="confirm-actions">
          {state.kind === "planned" ? (
            <>
              <button type="button" className="btn" disabled={submitting} onClick={onClose}>
                取消
              </button>
              <button
                type="button"
                className="btn btn-primary"
                disabled={submitting}
                onClick={() => void handleConfirmUndo()}
              >
                <span>{submitting ? "正在撤销…" : "确认撤销"}</span>
              </button>
            </>
          ) : state.kind === "undone" ? (
            <>
              {state.report.needs_approval_count > 0 && (
                <button
                  type="button"
                  className="btn btn-primary"
                  onClick={() => {
                    onClose();
                    onGoToPending();
                  }}
                >
                  <span>去待审</span>
                </button>
              )}
              <button type="button" className="btn" onClick={onClose}>
                关闭
              </button>
            </>
          ) : state.kind === "unknown" ? (
            <>
              <button
                type="button"
                className="btn"
                disabled={state.checkStatus === "checking"}
                onClick={() => {
                  onPlanReread(true);
                  void checkUnknown();
                }}
              >
                <span>{state.checkStatus === "checking" ? "正在核对…" : "查一下"}</span>
              </button>
              {state.checkStatus === "checked" &&
                state.remainingUndoable !== null &&
                state.remainingUndoable > 0 && (
                  <button
                    type="button"
                    className="btn"
                    onClick={() => {
                      onPlanReread(false);
                      void loadPlan();
                    }}
                  >
                    重新查看计划
                  </button>
                )}
              <button type="button" className="btn btn-subtle" onClick={onClose}>
                关闭
              </button>
            </>
          ) : (
            <button type="button" className="btn" onClick={onClose}>
              关闭
            </button>
          )}
        </div>
      </div>
    </div>
  );
}
