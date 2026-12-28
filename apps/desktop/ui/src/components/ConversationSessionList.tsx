import { useMemo, useRef, useState, type KeyboardEvent, type MouseEvent } from "react";
import type {
  AppError,
  ProjectSummaryView,
  SessionListCursorView,
  SessionListItemView,
} from "../bindings";
import { presentAppError } from "../utils/error";
import {
  formatClockOnly,
  formatLocalDate,
  formatLocalDateTime,
  providerLabel,
} from "../utils/format";
import { Icon } from "./Icon";

export interface SessionChildState {
  loading: boolean;
  loadingMore: boolean;
  items: SessionListItemView[];
  nextCursor: SessionListCursorView | null;
  error: string | null;
}

export type SessionRowEntry =
  | { kind: "day"; key: string; label: string }
  | {
      kind: "session";
      key: string;
      session: SessionListItemView;
      depth: number;
      parentId: string | null;
      expanded: boolean;
      loadingChildren: boolean;
      childError: string | null;
    }
  | {
      kind: "load_more_children";
      key: string;
      parentId: string;
      depth: number;
      loadingMore: boolean;
    };

export function sessionSortTime(s: Pick<SessionListItemView, "last_event_at" | "started_at">): number {
  return s.last_event_at ?? s.started_at ?? 0;
}

export function formatSessionDisplayTitle(
  s: Pick<SessionListItemView, "title" | "provider" | "last_event_at" | "started_at">,
): string {
  if (s.title && s.title.trim().length > 0) {
    return s.title;
  }
  const ts = sessionSortTime(s);
  return ts > 0
    ? `${providerLabel(s.provider)}，${formatLocalDateTime(ts)}`
    : `${providerLabel(s.provider)}，时间未知`;
}

export function sessionProjectLabel(
  projectId: string | null,
  projects: readonly ProjectSummaryView[],
): string {
  if (!projectId) {
    return "全局";
  }
  const found = projects.find((p) => p.project_id === projectId);
  return found ? found.name : projectId;
}

interface ConversationSessionListProps {
  sessions: readonly SessionListItemView[];
  childrenByParent: ReadonlyMap<string, SessionChildState>;
  expandedIds: ReadonlySet<string>;
  selectedSessionId: string | null;
  projects: readonly ProjectSummaryView[];
  knownProviders: readonly string[];
  projectFilter: string;
  providerFilter: string;
  loading: boolean;
  loadingMore: boolean;
  hasMore: boolean;
  error: AppError | null;
  disabled: boolean;
  onChangeProjectFilter(next: string): void;
  onChangeProviderFilter(next: string): void;
  onSelectSession(session: SessionListItemView): void;
  onToggleExpand(session: SessionListItemView): void;
  onLoadMoreChildren(parentId: string): void;
  onLoadMore(): void;
  onRetry(): void;
}

export function ConversationSessionList({
  sessions,
  childrenByParent,
  expandedIds,
  selectedSessionId,
  projects,
  knownProviders,
  projectFilter,
  providerFilter,
  loading,
  loadingMore,
  hasMore,
  error,
  disabled,
  onChangeProjectFilter,
  onChangeProviderFilter,
  onSelectSession,
  onToggleExpand,
  onLoadMoreChildren,
  onLoadMore,
  onRetry,
}: ConversationSessionListProps) {
  const scrollRef = useRef<HTMLDivElement | null>(null);
  const rowRefs = useRef<Map<string, HTMLButtonElement>>(new Map());
  const [renderNowMs] = useState<number>(() => Date.now());

  const flatRows = useMemo<SessionRowEntry[]>(() => {
    const out: SessionRowEntry[] = [];
    let currentDay: string | null = null;
    const visited = new Set<string>();

    const appendSessionWithChildren = (
      s: SessionListItemView,
      depth: number,
      parentId: string | null,
    ) => {
      if (visited.has(s.session_id)) return;
      visited.add(s.session_id);

      const expanded = expandedIds.has(s.session_id);
      const childState = childrenByParent.get(s.session_id);
      out.push({
        kind: "session",
        key: `ses-${s.session_id}`,
        session: s,
        depth: Math.min(2, depth),
        parentId,
        expanded,
        loadingChildren: childState?.loading === true,
        childError: childState?.error ?? null,
      });

      if (expanded && childState && childState.items.length > 0) {
        for (const child of childState.items) {
          appendSessionWithChildren(child, depth + 1, s.session_id);
        }
        if (childState.nextCursor !== null) {
          out.push({
            kind: "load_more_children",
            key: `more-children-${s.session_id}`,
            parentId: s.session_id,
            depth: Math.min(2, depth + 1),
            loadingMore: childState.loadingMore,
          });
        }
      }
    };

    for (const s of sessions) {
      const ts = sessionSortTime(s);
      const dayLabel = ts > 0 ? formatLocalDate(ts, renderNowMs) : "时间未知";
      if (dayLabel !== currentDay) {
        currentDay = dayLabel;
        out.push({ kind: "day", key: `day-${dayLabel}-${out.length}`, label: dayLabel });
      }
      appendSessionWithChildren(s, 0, null);
    }

    return out;
  }, [childrenByParent, expandedIds, renderNowMs, sessions]);

  const sessionRows = useMemo(
    () => flatRows.filter((r): r is Extract<SessionRowEntry, { kind: "session" }> => r.kind === "session"),
    [flatRows],
  );

  const handleScroll = () => {
    if (!hasMore || loadingMore || disabled) return;
    const el = scrollRef.current;
    if (!el) return;
    if (el.scrollHeight - el.scrollTop - el.clientHeight < 200) {
      onLoadMore();
    }
  };

  const focusSessionById = (sessionId: string) => {
    rowRefs.current.get(sessionId)?.focus();
  };

  const handleRowKeyDown = (
    e: KeyboardEvent<HTMLButtonElement>,
    row: Extract<SessionRowEntry, { kind: "session" }>,
    idxInSessions: number,
  ) => {
    if (e.metaKey || e.ctrlKey || e.altKey) return;

    if (e.key === "ArrowRight") {
      if (row.session.child_count > 0) {
        e.preventDefault();
        if (!row.expanded) {
          onToggleExpand(row.session);
        } else {
          const next = sessionRows[idxInSessions + 1];
          if (next && next.parentId === row.session.session_id) {
            focusSessionById(next.session.session_id);
          }
        }
      }
      return;
    }

    if (e.key === "ArrowLeft") {
      if (row.session.child_count > 0 && row.expanded) {
        e.preventDefault();
        onToggleExpand(row.session);
      } else if (row.parentId) {
        e.preventDefault();
        focusSessionById(row.parentId);
      }
      return;
    }

    if (e.key === "ArrowDown") {
      const next = sessionRows[idxInSessions + 1];
      if (next) {
        e.preventDefault();
        focusSessionById(next.session.session_id);
      }
      return;
    }

    if (e.key === "ArrowUp") {
      const prev = sessionRows[idxInSessions - 1];
      if (prev) {
        e.preventDefault();
        focusSessionById(prev.session.session_id);
      }
    }
  };

  const handleRowClick = (
    e: MouseEvent<HTMLButtonElement>,
    row: Extract<SessionRowEntry, { kind: "session" }>,
  ) => {
    if (disabled) return;
    const target = e.target;
    if (
      row.session.child_count > 0 &&
      target instanceof Element &&
      target.closest("[data-expand-toggle='true']") !== null
    ) {
      e.preventDefault();
      onToggleExpand(row.session);
      return;
    }
    onSelectSession(row.session);
  };

  let sessionCursor = 0;

  return (
    <div className="list-pane conv-list-pane">
      <div className="list-toolbar">
        <label className="filter-group">
          <span className="muted">项目</span>
          <select
            className="field field-compact"
            aria-label="按项目筛选对话"
            disabled={disabled}
            value={projectFilter}
            onChange={(e) => onChangeProjectFilter(e.target.value)}
          >
            <option value="all">全部</option>
            <option value="global">全局</option>
            {projects.map((p) => (
              <option key={p.project_id} value={p.project_id}>
                {p.name}
              </option>
            ))}
          </select>
        </label>

        <label className="filter-group">
          <span className="muted">来源</span>
          <select
            className="field field-compact"
            aria-label="按来源筛选对话"
            disabled={disabled}
            value={providerFilter}
            onChange={(e) => onChangeProviderFilter(e.target.value)}
          >
            <option value="all">全部</option>
            {knownProviders.map((prov) => (
              <option key={prov} value={prov}>
                {providerLabel(prov)}
              </option>
            ))}
          </select>
        </label>
      </div>

      {loading ? (
        <p className="list-empty">正在读取对话列表…</p>
      ) : error ? (
        <div className="list-empty">
          <p className="tone-error">{presentAppError(error).body}</p>
          <button type="button" className="btn" onClick={onRetry}>
            重试
          </button>
        </div>
      ) : sessions.length === 0 ? (
        <p className="list-empty">没有符合当前条件的对话。</p>
      ) : (
        <div
          ref={scrollRef}
          className="list-scroll"
          aria-label="对话列表"
          onScroll={handleScroll}
        >
          {flatRows.map((row) => {
            if (row.kind === "day") {
              return (
                <h3 key={row.key} className="list-group-heading">
                  {row.label}
                </h3>
              );
            }

            if (row.kind === "load_more_children") {
              const depthClass =
                row.depth === 1
                  ? "conv-session-depth-1"
                  : row.depth >= 2
                    ? "conv-session-depth-2"
                    : "";
              return (
                <div key={row.key} className={`conv-child-more ${depthClass}`.trim()}>
                  <button
                    type="button"
                    className="link-btn"
                    disabled={row.loadingMore || disabled}
                    onClick={() => onLoadMoreChildren(row.parentId)}
                  >
                    {row.loadingMore ? "正在读取更多子会话…" : "再显示一些子会话"}
                  </button>
                </div>
              );
            }

            const idx = sessionCursor++;
            const s = row.session;
            const isSelected = selectedSessionId === s.session_id;
            const title = formatSessionDisplayTitle(s);
            const ts = sessionSortTime(s);
            const proj = sessionProjectLabel(s.project_id, projects);
            const timeText = ts > 0 ? formatClockOnly(ts) : "";
            const depthClass =
              row.depth === 1
                ? "conv-session-depth-1"
                : row.depth >= 2
                  ? "conv-session-depth-2"
                  : "";

            return (
              <div key={row.key} className="conv-session-row-group">
                <button
                  ref={(el) => {
                    if (el) {
                      rowRefs.current.set(s.session_id, el);
                    } else {
                      rowRefs.current.delete(s.session_id);
                    }
                  }}
                  type="button"
                  className={`list-row conv-session-row ${depthClass}`.trim()}
                  disabled={disabled}
                  aria-current={isSelected ? "true" : undefined}
                  aria-expanded={s.child_count > 0 ? row.expanded : undefined}
                  onClick={(e) => handleRowClick(e, row)}
                  onKeyDown={(e) => handleRowKeyDown(e, row, idx)}
                >
                  {s.child_count > 0 ? (
                    <span
                      className="conv-expand-indicator"
                      data-expand-toggle="true"
                      title={
                        row.expanded
                          ? `收起 ${s.child_count} 个子会话`
                          : `展开 ${s.child_count} 个子会话`
                      }
                    >
                      <Icon
                        name={row.expanded ? "chevron_down" : "chevron_right"}
                        size={16}
                      />
                    </span>
                  ) : null}

                  <Icon name={row.depth > 0 ? "branch_fork" : "chat"} />

                  <span className="list-row-main">
                    <span className="list-row-title ellipsis bidi-isolate">{title}</span>
                    <span className="list-row-meta ellipsis bidi-isolate">
                      {providerLabel(s.provider)}，{proj}
                      {timeText ? ` · ${timeText}` : ""}
                      {s.child_count > 0 ? ` · ${s.child_count} 个子会话` : ""}
                    </span>
                  </span>

                  {s.pending_count > 0 && (
                    <span
                      className="count-badge"
                      title={`${s.pending_count} 条待审`}
                      aria-label={`待审 ${s.pending_count} 条`}
                    >
                      {s.pending_count}
                    </span>
                  )}
                </button>

                {row.expanded && row.loadingChildren && (
                  <p className={`conv-child-status muted ${depthClass}`}>正在读取子会话…</p>
                )}
                {row.expanded && row.childError && (
                  <p className={`conv-child-status tone-error ${depthClass}`}>{row.childError}</p>
                )}
              </div>
            );
          })}

          {hasMore && (
            <div className="list-load-more">
              <button
                type="button"
                className="btn"
                disabled={loadingMore || disabled}
                onClick={onLoadMore}
              >
                {loadingMore ? "正在加载…" : "加载更多"}
              </button>
            </div>
          )}
        </div>
      )}
    </div>
  );
}
