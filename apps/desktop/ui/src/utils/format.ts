import type {
  AgentAccessModeView,
  AuthorKindView,
  EffectiveBasisView,
  MemoryCategoryView,
  MemoryListItemView,
  MemoryListStateInput,
  MemoryProjectFilterInput,
  ProjectSummaryView,
  RefKindView,
  ReviewActionKindView,
  ReviewActorView,
  SourceStateView,
  TranscriptRoleView,
} from "../bindings";
import type { FluentIconName } from "../icons/fluentIcons";
import { assertNever } from "./error";

function pad2(n: number): string {
  return String(n).padStart(2, "0");
}

function dayStartLocal(d: Date): number {
  return new Date(d.getFullYear(), d.getMonth(), d.getDate()).getTime();
}

export function formatClockOnly(ms: number): string {
  const d = new Date(ms);
  return `${pad2(d.getHours())}:${pad2(d.getMinutes())}`;
}

export function formatLocalDate(ms: number, nowMs: number = Date.now()): string {
  const target = new Date(ms);
  const now = new Date(nowMs);
  const diffDays = Math.round((dayStartLocal(now) - dayStartLocal(target)) / 86_400_000);
  if (diffDays === 0) {
    return "今天";
  }
  if (diffDays === 1) {
    return "昨天";
  }
  if (target.getFullYear() === now.getFullYear()) {
    return `${target.getMonth() + 1} 月 ${target.getDate()} 日`;
  }
  return `${target.getFullYear()} 年 ${target.getMonth() + 1} 月 ${target.getDate()} 日`;
}

export function formatLocalDateTime(ms: number, nowMs: number = Date.now()): string {
  return `${formatLocalDate(ms, nowMs)} ${formatClockOnly(ms)}`;
}

export function formatRemainingPresence(remainingMs: number): string {
  if (remainingMs <= 0) {
    return "即将失效";
  }
  const minutes = Math.ceil(remainingMs / 60_000);
  if (minutes <= 1) {
    return "还剩不到 1 分钟，点一下结束";
  }
  return `还剩约 ${minutes} 分钟，点一下结束`;
}

export function categoryLabel(category: MemoryCategoryView): string {
  switch (category) {
    case "decision":
      return "决定";
    case "preference":
      return "偏好";
    case "workflow":
      return "流程";
    case "lesson":
      return "教训";
    case "fact":
      return "事实";
    default:
      return assertNever(category);
  }
}

export function categoryIcon(category: MemoryCategoryView): FluentIconName {
  switch (category) {
    case "decision":
      return "target";
    case "preference":
      return "heart";
    case "workflow":
      return "flowchart";
    case "lesson":
      return "lightbulb";
    case "fact":
      return "document_text";
    default:
      return assertNever(category);
  }
}

export function providerLabel(provider: string | null | undefined): string {
  if (!provider) {
    return "未知来源";
  }
  switch (provider.toLowerCase()) {
    case "claude_code":
    case "claude-code":
      return "Claude Code";
    case "codex":
      return "Codex";
    case "antigravity":
      return "Antigravity";
    default:
      return provider;
  }
}

export function projectDisplayName(
  scope: "global" | "project",
  projectId: string | null,
  projects: readonly ProjectSummaryView[],
): string {
  if (scope === "global" || !projectId) {
    return "全局";
  }
  const found = projects.find((p) => p.project_id === projectId);
  return found ? found.name : projectId;
}

export function memoryListStateLabel(state: MemoryListStateInput): string {
  switch (state) {
    case "effective":
      return "生效中";
    case "proposed":
      return "待审";
    case "dismissed":
      return "已驳回";
    case "archived":
      return "已归档";
    case "superseded":
      return "已被取代";
    default:
      return assertNever(state);
  }
}

export function effectiveBasisLabel(basis: EffectiveBasisView | null | undefined): string {
  if (!basis) {
    return "尚未生效";
  }
  switch (basis) {
    case "human_approved":
      return "你批准的";
    case "human_verbatim":
      return "原话生效";
    case "policy_override":
      return "策略生效";
    default:
      return assertNever(basis);
  }
}

export function sourceStateLabel(state: SourceStateView): string {
  switch (state) {
    case "matched":
      return "原话已核对上";
    case "unmatched":
      return "没有核对上，对话里找不到这句话";
    case "ambiguous":
      return "原话在对话里出现多次，无法确定对应哪一句";
    case "pending":
      return "原话核对尚未完成";
    case "stale":
      return "原话对应的对话记录已变动";
    case "purged":
      return "原话对应的对话记录已永久删除";
    default:
      return assertNever(state);
  }
}

export function reviewActionLabel(action: ReviewActionKindView): string {
  switch (action) {
    case "approve":
      return "批准";
    case "dismiss":
      return "驳回";
    case "auto_verify":
      return "自动核验生效";
    case "revoke":
      return "撤销生效";
    case "pin":
      return "锁定";
    case "unpin":
      return "解除锁定";
    case "archive":
      return "归档";
    case "propose_archive":
      return "提议归档";
    case "dismiss_archive":
      return "取消归档提议";
    case "apply_supersede":
      return "确认取代";
    case "decline_supersede":
      return "拒绝取代";
    case "restore":
      return "恢复";
    default:
      return assertNever(action);
  }
}

export function reviewActorLabel(actor: ReviewActorView): string {
  switch (actor) {
    case "human":
      return "你";
    case "agent":
      return "Agent";
    case "daemon":
      return "后台服务";
    default:
      return assertNever(actor);
  }
}

export function refKindLabel(kind: RefKindView): string {
  switch (kind) {
    case "tag":
      return "标签";
    case "file":
      return "文件";
    case "repo":
      return "仓库";
    case "command":
      return "命令";
    case "symbol":
      return "符号";
    case "url":
      return "链接";
    default:
      return assertNever(kind);
  }
}

export function agentAccessModeLabel(mode: AgentAccessModeView): string {
  switch (mode) {
    case "full":
      return "可读可写";
    case "write_only":
      return "只能提交";
    case "human_only":
      return "仅人类可见";
    default:
      return assertNever(mode);
  }
}

export function transcriptSpeakerLabel(
  authorKind: AuthorKindView,
  role: TranscriptRoleView,
  provider?: string | null,
): string {
  switch (authorKind) {
    case "human":
      return "你";
    case "agent":
      return provider ? providerLabel(provider) : "Agent";
    case "harness":
      return "程序插入";
    case "compaction":
      return "会话压缩";
    case "unknown":
      return role === "user" ? "来历不明（用户侧）" : "来历不明";
    default:
      return assertNever(authorKind);
  }
}

const CATEGORY_ORDER: readonly MemoryCategoryView[] = [
  "decision",
  "preference",
  "workflow",
  "lesson",
  "fact",
];

function compareMemoryWithinGroup(a: MemoryListItemView, b: MemoryListItemView): number {
  if (a.pinned !== b.pinned) {
    return a.pinned ? -1 : 1;
  }
  const aTopic = a.topic_key;
  const bTopic = b.topic_key;
  if (aTopic !== bTopic) {
    if (aTopic === null) return 1;
    if (bTopic === null) return -1;
    if (aTopic < bTopic) return -1;
    if (aTopic > bTopic) return 1;
  }
  if (a.recorded_at !== b.recorded_at) {
    return b.recorded_at - a.recorded_at;
  }
  return a.memory_id.localeCompare(b.memory_id);
}

export interface MemoryGroup {
  key: string;
  label: string;
  items: MemoryListItemView[];
}

export interface MemorySection {
  key: string;
  heading: string | null;
  groups: MemoryGroup[];
}

function groupByProjectPageOrder(items: readonly MemoryListItemView[], prefix: string): MemoryGroup[] {
  const durable = items.filter((m) => m.lifecycle === "durable");
  const handoffs = items.filter((m) => m.lifecycle === "handoff");

  const groups: MemoryGroup[] = [];
  for (const cat of CATEGORY_ORDER) {
    const matched = durable.filter((m) => m.category === cat).sort(compareMemoryWithinGroup);
    if (matched.length > 0) {
      groups.push({
        key: `${prefix}-${cat}`,
        label: categoryLabel(cat),
        items: matched,
      });
    }
  }
  if (handoffs.length > 0) {
    groups.push({
      key: `${prefix}-handoff`,
      label: "交接记录",
      items: [...handoffs].sort(compareMemoryWithinGroup),
    });
  }
  return groups;
}

/**
 * Groups and sorts memories matching `MODULES_AND_ACCESS.md` §9.1:
 * - Project items before Global items (when viewing `all` and both exist)
 * - Fixed category order: 决定、偏好、流程、教训、事实; 交接记录 last; empty groups omitted
 * - Within each group: pinned first, then topic_key (nulls last), then recorded_at desc, then id asc.
 */
export function groupMemoriesLikeProjectPage(
  items: readonly MemoryListItemView[],
  projectFilterKind: MemoryProjectFilterInput["kind"],
): MemorySection[] {
  if (projectFilterKind === "all") {
    const projectItems = items.filter((m) => m.scope === "project");
    const globalItems = items.filter((m) => m.scope === "global");
    const hasBoth = projectItems.length > 0 && globalItems.length > 0;
    const sections: MemorySection[] = [];
    if (projectItems.length > 0) {
      sections.push({
        key: "project",
        heading: hasBoth ? "项目记忆" : null,
        groups: groupByProjectPageOrder(projectItems, "project"),
      });
    }
    if (globalItems.length > 0) {
      sections.push({
        key: "global",
        heading: hasBoth ? "全局记忆" : null,
        groups: groupByProjectPageOrder(globalItems, "global"),
      });
    }
    return sections;
  }

  const groups = groupByProjectPageOrder(items, projectFilterKind);
  if (groups.length === 0) {
    return [];
  }
  return [{ key: projectFilterKind, heading: null, groups }];
}
