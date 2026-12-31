import { useCallback, useEffect, useRef, useState } from "react";
import type { DesktopTransport } from "../api/types";
import type { AppError, PurgePlanView, PurgeTargetInput } from "../bindings";
import type { PurgeDialogSubmitResult } from "../hooks/useMaintenance";
import { useDialogFocus } from "../utils/dialogFocus";
import { isConnectionOrProtocolError, presentAppError, toReadError } from "../utils/error";
import { formatLocalDateTime, providerLabel } from "../utils/format";
import {
  deletedMemoryReasonLabel,
  purgeDialogTitle,
  purgeTargetFixedNote,
  retainedMemoryReasonLabel,
} from "../utils/maintenanceFormat";
import { Icon } from "./Icon";

const COLLAPSED_GROUP_LIMIT = 5;

export interface PurgeDialogProps {
  transport: DesktopTransport;
  target: PurgeTargetInput;
  targetHint?: string;
  /** Number of current backups from `maintenanceOverview`, or `null` if unread (§20.2). */
  backupCount: number | null;
  submitting: boolean;
  reconnecting?: boolean;
  initialNotice?: "plan_changed" | null;
  initialNotFound?: boolean;
  onExecute(input: {
    target: PurgeTargetInput;
    planToken: string;
    confirmWord: string;
    plan: PurgePlanView;
  }): Promise<PurgeDialogSubmitResult>;
  onClose(): void;
  onConnectionIssue(err: AppError): void;
}

type PlanLoadState =
  | { kind: "loading" }
  | { kind: "error"; message: string }
  | { kind: "not_found" }
  | { kind: "already_empty" }
  | { kind: "ready"; plan: PurgePlanView };

type ExpandGroupKey = "memories" | "sessions" | "events" | "projects" | "retained" | "superseded";

function describeTargetHeading(
  target: PurgeTargetInput,
  plan: PurgePlanView,
  targetHint?: string,
): { primary: string; meta: string | null } {
  if (target.kind === "memory") {
    const found = plan.deleted_memories.find((m) => m.memory_id === target.id);
    const title = found?.title || targetHint || target.id;
    const meta = found?.title ? `记忆 ID：${target.id}` : null;
    return { primary: title, meta };
  }
  if (target.kind === "project") {
    const found = plan.projects.find((p) => p.project_id === target.id);
    const name = found?.name || targetHint || target.id;
    const extraCount = Math.max(0, plan.projects_total - 1);
    const meta =
      extraCount > 0 ? `连同合并在一起的 ${extraCount} 个项目` : `项目 ID：${target.id}`;
    return { primary: name, meta };
  }
  if (target.kind === "session") {
    const found = plan.sessions.find((s) => s.session_id === target.id);
    const primary = found?.excerpt || targetHint || found?.native_session_id || target.id;
    const parts: string[] = [];
    if (found?.provider) parts.push(providerLabel(found.provider));
    if (found?.time_ms !== null && found?.time_ms !== undefined) {
      parts.push(formatLocalDateTime(found.time_ms));
    }
    return { primary, meta: parts.length > 0 ? parts.join(" · ") : null };
  }
  // event
  const found = plan.events.find((e) => e.event_id === target.id);
  const primary = found?.excerpt || targetHint || target.id;
  const parts: string[] = [];
  if (found?.provider) parts.push(providerLabel(found.provider));
  if (found?.time_ms !== undefined) {
    parts.push(formatLocalDateTime(found.time_ms));
  }
  return { primary, meta: parts.length > 0 ? parts.join(" · ") : null };
}

export function PurgeDialog({
  transport,
  target,
  targetHint,
  backupCount,
  submitting,
  reconnecting = false,
  initialNotice = null,
  initialNotFound = false,
  onExecute,
  onClose,
  onConnectionIssue,
}: PurgeDialogProps) {
  const [loadState, setLoadState] = useState<PlanLoadState>(() =>
    initialNotFound ? { kind: "not_found" } : { kind: "loading" },
  );
  const [confirmWord, setConfirmWord] = useState<string>("");
  const [notice, setNotice] = useState<{
    tone: "warning" | "error";
    text: string;
  } | null>(() =>
    initialNotice === "plan_changed"
      ? { tone: "warning", text: "内容刚才变了，什么都没删。请重新看一遍。" }
      : null,
  );
  const [expandedGroups, setExpandedGroups] = useState<Record<ExpandGroupKey, boolean>>({
    memories: false,
    sessions: false,
    events: false,
    projects: false,
    retained: false,
    superseded: false,
  });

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
      // §20.2: 预览每次重读，输入都清空。
      setConfirmWord("");
      if (!opts.keepNotice) {
        setNotice(null);
      }
      setLoadState({ kind: "loading" });

      try {
        const res = await transport.purgePlan(target);
        if (!mountedRef.current || seq !== reqSeqRef.current) return;
        if (res.outcome === "not_found") {
          setLoadState({ kind: "not_found" });
          return;
        }
        if (res.detail.already_empty) {
          setLoadState({ kind: "already_empty" });
          return;
        }
        setLoadState({ kind: "ready", plan: res.detail });
      } catch (rawErr) {
        if (!mountedRef.current || seq !== reqSeqRef.current) return;
        const err = toReadError(rawErr);
        if (isConnectionOrProtocolError(err)) {
          onConnectionIssue(err);
        }
        setLoadState({ kind: "error", message: presentAppError(err).body });
      }
    },
    [onConnectionIssue, target, transport],
  );

  useEffect(() => {
    if (initialNotFound) return;
    let cancelled = false;
    void Promise.resolve().then(() => {
      if (!cancelled) {
        void loadPlan({ keepNotice: initialNotice === "plan_changed" });
      }
    });
    return () => {
      cancelled = true;
    };
  }, [initialNotFound, initialNotice, loadPlan]);

  const toggleGroup = (key: ExpandGroupKey) => {
    setExpandedGroups((prev) => ({ ...prev, [key]: !prev[key] }));
  };

  const handleConfirmDelete = async () => {
    if (loadState.kind !== "ready" || confirmWord !== "delete" || submitting) {
      return;
    }
    setNotice(null);
    const outcome = await onExecute({
      target,
      planToken: loadState.plan.plan_token,
      confirmWord,
      plan: loadState.plan,
    });
    if (!mountedRef.current) return;

    if (outcome.status === "plan_changed") {
      setConfirmWord("");
      setNotice({
        tone: "warning",
        text: "内容刚才变了，什么都没删。请重新看一遍。",
      });
      void loadPlan({ keepNotice: true });
      return;
    }
    if (outcome.status === "cancelled") {
      setConfirmWord("");
      setNotice({
        tone: "warning",
        text: "已取消验证，什么都没删。",
      });
      return;
    }
    if (outcome.status === "not_found") {
      setConfirmWord("");
      setLoadState({ kind: "not_found" });
      return;
    }
    if (outcome.status === "already_empty") {
      setConfirmWord("");
      setLoadState({ kind: "already_empty" });
      return;
    }
    if (outcome.status === "error") {
      setConfirmWord("");
      setNotice({
        tone: "error",
        text: presentAppError(outcome.error).body,
      });
    }
  };

  const canSubmit =
    loadState.kind === "ready" && confirmWord === "delete" && !submitting && !reconnecting;

  const targetHeading =
    loadState.kind === "ready"
      ? describeTargetHeading(target, loadState.plan, targetHint)
      : null;

  return (
    <div className="confirm-backdrop" role="presentation">
      <div
        ref={dialogRef}
        role="dialog"
        aria-modal="true"
        aria-labelledby="purge-dialog-title"
        tabIndex={-1}
        className="flyout maintenance-dialog"
      >
        <div className="maintenance-dialog-head">
          <div className="maintenance-dialog-title-row">
            <Icon name="delete" className="notice-icon-bad" />
            <h2 id="purge-dialog-title" className="maintenance-dialog-title">
              {purgeDialogTitle(target.kind)}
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

          {loadState.kind === "loading" ? (
            <div className="maintenance-dialog-state">
              <p className="muted">正在读取删除预览…</p>
            </div>
          ) : loadState.kind === "error" ? (
            <div className="maintenance-dialog-state">
              <p className="tone-error">{loadState.message}</p>
              <button type="button" className="btn" onClick={() => void loadPlan()}>
                <Icon name="arrow_sync" size={16} />
                <span>重试</span>
              </button>
            </div>
          ) : loadState.kind === "not_found" ? (
            <div className="maintenance-dialog-state">
              <p className="notice-title">它已经不在库里了</p>
              <p className="muted">没有可删除的内容。</p>
            </div>
          ) : loadState.kind === "already_empty" ? (
            <div className="maintenance-dialog-state">
              <p className="notice-title">这个项目已经清空</p>
              <p className="muted">这个项目下已经没有任何会话、消息或记忆可删除。</p>
            </div>
          ) : (
            <div className="purge-plan-sections">
              {loadState.plan.hidden_chars && (
                <div className="notice-card notice-warning" role="status">
                  <Icon name="warning" className="notice-icon-warn" />
                  <span className="notice-body">
                    预览文字里包含不可见字符或控制字符，显示时已自动过滤。
                  </span>
                </div>
              )}

              {/* 1. 要删什么 */}
              <section className="purge-section" aria-label="要删什么">
                <h3 className="purge-section-title">要删什么</h3>
                <div className="purge-target-card">
                  <p className="purge-target-primary bidi-isolate">{targetHeading?.primary}</p>
                  {targetHeading?.meta && (
                    <p className="muted bidi-isolate">{targetHeading.meta}</p>
                  )}
                </div>
              </section>

              {/* 2. 一共删掉 */}
              <section className="purge-section" aria-label="一共删掉">
                <h3 className="purge-section-title">一共删掉</h3>
                <div className="purge-counts-grid">
                  <div className="purge-count-cell">
                    <span className="muted">会话</span>
                    <span className="purge-count-num">{loadState.plan.sessions_to_delete}</span>
                  </div>
                  <div className="purge-count-cell">
                    <span className="muted">消息</span>
                    <span className="purge-count-num">{loadState.plan.events_to_delete}</span>
                  </div>
                  <div className="purge-count-cell">
                    <span className="muted">记忆</span>
                    <span className="purge-count-num">{loadState.plan.memories_to_delete}</span>
                  </div>
                  {loadState.plan.projects_to_scrub > 0 && (
                    <div className="purge-count-cell">
                      <span className="muted">清空项目</span>
                      <span className="purge-count-num">{loadState.plan.projects_to_scrub}</span>
                    </div>
                  )}
                </div>

                {loadState.plan.pinned_deleted_memories_total > 0 && (
                  <div className="notice-card notice-danger" role="status">
                    <Icon name="lock_closed" className="notice-icon-bad" />
                    <span className="notice-body">
                      其中有 {loadState.plan.pinned_deleted_memories_total}{" "}
                      条你锁定过的记忆，也会一并永久删除。
                    </span>
                  </div>
                )}

                {loadState.plan.projects.length > 0 && (
                  <CollapsiblePreviewGroup
                    title={`项目（${loadState.plan.projects_total} 个）`}
                    unit="个"
                    collapseLimit={20}
                    items={loadState.plan.projects}
                    total={loadState.plan.projects_total}
                    expanded={expandedGroups.projects}
                    onToggle={() => toggleGroup("projects")}
                    renderRow={(p) => (
                      <li key={p.project_id} className="purge-preview-row">
                        <span className="bidi-isolate">{p.name || p.project_id}</span>
                      </li>
                    )}
                  />
                )}

                {loadState.plan.deleted_memories.length > 0 && (
                  <CollapsiblePreviewGroup
                    title={`记忆（${loadState.plan.deleted_memories_total} 条）`}
                    items={loadState.plan.deleted_memories}
                    total={loadState.plan.deleted_memories_total}
                    expanded={expandedGroups.memories}
                    onToggle={() => toggleGroup("memories")}
                    renderRow={(m) => (
                      <li key={m.memory_id} className="purge-preview-row">
                        <div className="purge-preview-main">
                          <span className={m.title ? "bidi-isolate" : "mono bidi-isolate"}>
                            {m.title ?? m.memory_id}
                          </span>
                          {m.pinned && (
                            <span className="purge-pinned-tag">你锁定过，也会删</span>
                          )}
                        </div>
                        <span className="muted">{deletedMemoryReasonLabel(m.reason)}</span>
                      </li>
                    )}
                  />
                )}

                {loadState.plan.sessions.length > 0 && (
                  <CollapsiblePreviewGroup
                    title={`会话（${loadState.plan.sessions_total} 段）`}
                    unit="段"
                    items={loadState.plan.sessions}
                    total={loadState.plan.sessions_total}
                    expanded={expandedGroups.sessions}
                    onToggle={() => toggleGroup("sessions")}
                    renderRow={(s) => (
                      <li key={s.session_id} className="purge-preview-row">
                        <span className="bidi-isolate">
                          {s.excerpt || s.native_session_id || s.session_id}
                        </span>
                        <span className="muted">
                          {providerLabel(s.provider)}
                          {s.time_ms !== null ? ` · ${formatLocalDateTime(s.time_ms)}` : ""}
                        </span>
                      </li>
                    )}
                  />
                )}

                {loadState.plan.events.length > 0 && (
                  <CollapsiblePreviewGroup
                    title={`消息（${loadState.plan.events_total} 条）`}
                    unit="条"
                    items={loadState.plan.events}
                    total={loadState.plan.events_total}
                    expanded={expandedGroups.events}
                    onToggle={() => toggleGroup("events")}
                    renderRow={(e) => (
                      <li key={e.event_id} className="purge-preview-row">
                        <span className="bidi-isolate">{e.excerpt || e.event_id}</span>
                        <span className="muted">
                          {providerLabel(e.provider)} · {formatLocalDateTime(e.time_ms)}
                        </span>
                      </li>
                    )}
                  />
                )}
              </section>

              {/* 3. 会保留，但要你留意 */}
              {loadState.plan.retained_memories_total > 0 && (
                <section className="purge-section" aria-label="会保留，但要你留意">
                  <h3 className="purge-section-title">会保留，但要你留意</h3>
                  <CollapsiblePreviewGroup
                    title={`共 ${loadState.plan.retained_memories_total} 条`}
                    accessibleGroupName={`会保留的记忆（共 ${loadState.plan.retained_memories_total} 条）`}
                    items={loadState.plan.retained_memories}
                    total={loadState.plan.retained_memories_total}
                    expanded={expandedGroups.retained}
                    onToggle={() => toggleGroup("retained")}
                    renderRow={(r) => (
                      <li key={r.memory_id} className="purge-preview-row">
                        <span className={r.title ? "bidi-isolate" : "mono bidi-isolate"}>
                          {r.title ?? r.memory_id}
                        </span>
                        <span className="muted">{retainedMemoryReasonLabel(r.reason)}</span>
                      </li>
                    )}
                  />
                </section>
              )}

              {/* 4. 其他影响 */}
              <section className="purge-section" aria-label="其他影响">
                <h3 className="purge-section-title">其他影响</h3>
                {loadState.plan.superseded_to_archive_total > 0 && (
                  <CollapsiblePreviewGroup
                    title={`会被归档的记忆（原被要删的那条取代，共 ${loadState.plan.superseded_to_archive_total} 条）`}
                    items={loadState.plan.superseded_to_archive}
                    total={loadState.plan.superseded_to_archive_total}
                    expanded={expandedGroups.superseded}
                    onToggle={() => toggleGroup("superseded")}
                    renderRow={(s) => (
                      <li key={s.memory_id} className="purge-preview-row">
                        <span className={s.title ? "bidi-isolate" : "mono bidi-isolate"}>
                          {s.title ?? s.memory_id}
                        </span>
                      </li>
                    )}
                  />
                )}
                <div className="purge-impact-card">
                  {loadState.plan.sessions_to_scrub_text > 0 && (
                    <p>
                      另有 {loadState.plan.sessions_to_scrub_text}{" "}
                      段会话会清掉标题或摘要文字。
                    </p>
                  )}
                  <p>
                    {loadState.plan.events_sharing_text === null
                      ? "其他消息里是否还有相同文字：没有统计。"
                      : loadState.plan.events_sharing_text > 0
                        ? `另有 ${loadState.plan.events_sharing_text} 条其他消息含有相同文字，不会删。`
                        : "其他消息里没有找到相同文字。"}
                  </p>
                </div>
              </section>

              {/* 5. 固定说明 */}
              <section className="purge-section" aria-label="注意事项">
                <h3 className="purge-section-title">固定说明</h3>
                <ul className="purge-fixed-notes">
                  <li>永久删除后不能恢复。</li>
                  <li>
                    {backupCount !== null
                      ? `现有的 ${backupCount} 份备份会全部换成一份新的。`
                      : "现有的备份会全部换成一份新的。"}
                  </li>
                  <li>Claude、Codex、Antigravity 自己的日志不会删。</li>
                  <li>{purgeTargetFixedNote(target.kind)}</li>
                </ul>
              </section>

              {/* Confirmation input */}
              <div className="purge-confirm-box">
                <label className="editor-field">
                  <span className="editor-label">
                    输入 <code className="mono">delete</code> 以确认永久删除
                  </span>
                  <input
                    type="text"
                    className="field"
                    value={confirmWord}
                    placeholder="delete"
                    autoComplete="off"
                    autoCorrect="off"
                    autoCapitalize="off"
                    spellCheck={false}
                    disabled={submitting}
                    onChange={(e) => setConfirmWord(e.target.value)}
                    onKeyDown={(e) => {
                      if (e.key === "Enter") {
                        e.preventDefault();
                      }
                    }}
                  />
                </label>
              </div>
            </div>
          )}
        </div>

        <div className="confirm-actions">
          <button type="button" className="btn" disabled={submitting} onClick={onClose}>
            {loadState.kind === "ready" ? "取消" : "关闭"}
          </button>
          {loadState.kind === "ready" && (
            <button
              type="button"
              className="btn btn-danger"
              disabled={!canSubmit}
              onClick={() => void handleConfirmDelete()}
            >
              <Icon name="delete" size={16} />
              <span>{submitting ? "等待验证…" : "永久删除"}</span>
            </button>
          )}
        </div>
      </div>
    </div>
  );
}

function CollapsiblePreviewGroup<T>({
  title,
  accessibleGroupName,
  unit = "条",
  collapseLimit = COLLAPSED_GROUP_LIMIT,
  items,
  total,
  expanded,
  onToggle,
  renderRow,
}: {
  title: string;
  accessibleGroupName?: string;
  unit?: "条" | "段" | "个";
  collapseLimit?: number;
  items: readonly T[];
  total: number;
  expanded: boolean;
  onToggle(): void;
  renderRow(item: T): React.ReactNode;
}) {
  const visible = expanded ? items : items.slice(0, collapseLimit);
  const canToggle = items.length > collapseLimit;
  const omitted = Math.max(0, total - items.length);
  const groupLabel = accessibleGroupName ?? title;

  return (
    <div className="purge-group-box">
      <div className="purge-group-head">
        <span className="purge-group-title">{title}</span>
        {canToggle && (
          <button
            type="button"
            className="link-btn"
            aria-expanded={expanded}
            aria-label={
              expanded
                ? `收起${groupLabel}`
                : `展开全部${groupLabel}（已列出 ${items.length} ${unit}）`
            }
            onClick={onToggle}
          >
            {expanded ? "收起" : `展开全部（已列出 ${items.length} ${unit}）`}
          </button>
        )}
      </div>
      <ul className="purge-preview-list">{visible.map(renderRow)}</ul>
      {omitted > 0 && (
        <p className="muted purge-omitted-note">
          另有 {omitted} {unit}没有列出。
        </p>
      )}
    </div>
  );
}
