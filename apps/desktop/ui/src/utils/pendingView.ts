import type {
  EvidenceSummaryView,
  ExpectedMemoryStateInput,
  MemoryCategoryView,
  MemoryDetailView,
  MemoryStanceView,
  PendingReviewItemView,
} from "../bindings";
import type { MemoryEditDraft } from "../components/InlineEditor";
import { expectedStateFromPending, expectedStatesEqual } from "./expectedState";
import { categoryLabel, formatLocalDateTime } from "./format";

export const MAX_BATCH_SELECT = 20;

export type PendingKind = "archive" | "update" | "stale_effective" | "new";

export interface DisplayedPendingVersion {
  versionId: string;
  contentHash: string;
  title: string;
  body: string;
  category: MemoryCategoryView;
  stance: MemoryStanceView;
  reason: string;
  validFrom: number | null;
  validTo: number | null;
  expiresAt: number | null;
  recordedAt: number;
  evidence: readonly EvidenceSummaryView[];
  hiddenChars: boolean;
  provider: string | null;
  nativeSessionId: string | null;
  fromEffective: boolean;
}

export interface FieldDiffRow {
  label: string;
  before: string;
  after: string;
  danger?: boolean;
  note?: string;
}

export interface BatchSnapshot {
  memory_id: string;
  version_id: string;
  content_hash: string;
  expected_state: ExpectedMemoryStateInput;
  title: string;
}

export function classifyPendingKind(item: PendingReviewItemView): PendingKind {
  if (item.pending_archive_proposal !== null && !item.needs_approval) {
    return "archive";
  }
  if (item.effective_evidence_stale && !item.needs_approval) {
    return "stale_effective";
  }
  if (item.effective_version_id !== null) {
    return "update";
  }
  return "new";
}

export function pendingKindLabel(kind: PendingKind): string {
  switch (kind) {
    case "archive":
      return "归档提议";
    case "update":
      return "更新已有记忆";
    case "stale_effective":
      return "依据已失效";
    case "new":
      return "新记忆";
  }
}

/**
 * Single source of truth for the exact version displayed on screen and operated on (A1).
 */
export function resolveDisplayedVersion(item: PendingReviewItemView): DisplayedPendingVersion {
  const kind = classifyPendingKind(item);
  if ((kind === "stale_effective" || kind === "archive") && item.effective_detail !== null) {
    const eff = item.effective_detail;
    const sameAsHead = eff.version_id === item.head_version_id;
    return {
      versionId: eff.version_id,
      contentHash: eff.content_hash,
      title: eff.title,
      body: eff.body,
      category: eff.category,
      stance: eff.stance,
      reason: eff.reason,
      validFrom: eff.valid_from,
      validTo: eff.valid_to,
      expiresAt: eff.expires_at,
      recordedAt: eff.recorded_at,
      evidence: eff.evidence,
      hiddenChars: eff.hidden_chars || item.pending_archive_proposal?.hidden_chars === true,
      provider: sameAsHead ? item.head_provider : null,
      nativeSessionId: sameAsHead ? item.head_native_session_id : null,
      fromEffective: true,
    };
  }
  return {
    versionId: item.head_version_id,
    contentHash: item.head_content_hash,
    title: item.head_title,
    body: item.head_body,
    category: item.head_category,
    stance: item.head_stance,
    reason: item.head_reason,
    validFrom: item.head_valid_from,
    validTo: item.head_valid_to,
    expiresAt: item.head_expires_at,
    recordedAt: item.head_recorded_at,
    evidence: item.head_evidence,
    hiddenChars: item.hidden_chars || item.pending_archive_proposal?.hidden_chars === true,
    provider: item.head_provider,
    nativeSessionId: item.head_native_session_id,
    fromEffective: false,
  };
}

export function evidenceHasNonHumanAuthor(ev: EvidenceSummaryView): boolean {
  return ev.denial_reasons.some((r) => r.code === "non_human_author");
}

export function hasEvidenceWarning(item: PendingReviewItemView): boolean {
  const dv = resolveDisplayedVersion(item);
  if (item.effective_evidence_stale || dv.hiddenChars) {
    return true;
  }
  return dv.evidence.some((e) => e.source_state !== "matched" || evidenceHasNonHumanAuthor(e));
}

export function evidenceWarningTitle(item: PendingReviewItemView): string {
  const dv = resolveDisplayedVersion(item);
  if (dv.hiddenChars) {
    return "原内容含已过滤的不可见字符";
  }
  if (item.effective_evidence_stale) {
    return "依据的原话已失效";
  }
  if (dv.evidence.some((e) => evidenceHasNonHumanAuthor(e))) {
    return "匹配到的原话不是你说的";
  }
  return "原话没有核对上";
}

function stanceLabel(stance: MemoryStanceView): string {
  return stance === "rejected" ? "不要采用" : "采用";
}

function formatOptionalTime(ts: number | null): string {
  return ts !== null ? formatLocalDateTime(ts) : "未设置";
}

export function computeUpdateFieldDiffs(
  item: PendingReviewItemView,
  dv: DisplayedPendingVersion,
): FieldDiffRow[] {
  if (classifyPendingKind(item) !== "update" || !item.effective_detail) {
    return [];
  }
  const oldVer = item.effective_detail;
  const rows: FieldDiffRow[] = [];

  if (oldVer.title !== dv.title) {
    rows.push({ label: "标题", before: oldVer.title, after: dv.title });
  }
  if (oldVer.category !== dv.category) {
    rows.push({
      label: "类别",
      before: categoryLabel(oldVer.category),
      after: categoryLabel(dv.category),
    });
  }
  if (oldVer.stance !== dv.stance) {
    const flippedToRejected = oldVer.stance === "affirmed" && dv.stance === "rejected";
    rows.push({
      label: "立场",
      before: stanceLabel(oldVer.stance),
      after: stanceLabel(dv.stance),
      danger: flippedToRejected,
      note: flippedToRejected ? "立场将从采用改为不要采用" : undefined,
    });
  }
  if (oldVer.valid_from !== dv.validFrom) {
    rows.push({
      label: "生效开始",
      before: formatOptionalTime(oldVer.valid_from),
      after: formatOptionalTime(dv.validFrom),
    });
  }
  if (oldVer.valid_to !== dv.validTo) {
    rows.push({
      label: "生效结束",
      before: formatOptionalTime(oldVer.valid_to),
      after: formatOptionalTime(dv.validTo),
    });
  }
  if (oldVer.expires_at !== dv.expiresAt) {
    rows.push({
      label: "过期时间",
      before: formatOptionalTime(oldVer.expires_at),
      after: formatOptionalTime(dv.expiresAt),
    });
  }
  return rows;
}

export function batchDisableReason(
  item: PendingReviewItemView,
  seenVersions: ReadonlySet<string>,
  selectedCount: number,
  isSelected: boolean,
): string | null {
  if (item.pending_archive_proposal !== null) {
    return "归档提议需单独处理";
  }
  if (item.effective_version_id !== null) {
    return "更新已有记忆需单独批准";
  }
  if (item.pending_supersede !== null || item.head_supersedes_memory_id !== null) {
    return "会取代另一条记忆，需单独确认";
  }
  if (!item.needs_approval) {
    return "此条目不处于待批准状态";
  }
  const dv = resolveDisplayedVersion(item);
  const seenKey = `${item.memory_id}:${dv.versionId}`;
  if (!seenVersions.has(seenKey)) {
    return "请先看完这条记忆的正文末尾才能勾选";
  }
  if (!isSelected && selectedCount >= MAX_BATCH_SELECT) {
    return `一次最多批量批准 ${MAX_BATCH_SELECT} 条`;
  }
  return null;
}

export function batchDismissDisableReason(
  item: PendingReviewItemView,
  selectedCount: number,
  isSelected: boolean,
): string | null {
  if (!item.needs_approval || item.head_state !== "proposed") {
    return "此条目不处于待驳回的提议状态";
  }
  if (!isSelected && selectedCount >= MAX_BATCH_SELECT) {
    return `一次最多批量驳回 ${MAX_BATCH_SELECT} 条`;
  }
  return null;
}

/**
 * Prune batch-dismiss selections against the currently visible list (§11.4, §11.5):
 * drops any entry whose memory vanished from the current filter/list, is no longer dismissible,
 * or whose version or `expected_state` changed.
 */
export function pruneBatchDismissSelection(
  selected: ReadonlyMap<string, BatchSnapshot>,
  items: readonly PendingReviewItemView[],
): { next: Map<string, BatchSnapshot>; removedTitles: string[] } {
  if (selected.size === 0) {
    return { next: new Map(), removedTitles: [] };
  }
  const byId = new Map(items.map((it) => [it.memory_id, it]));
  const next = new Map<string, BatchSnapshot>();
  const removedTitles: string[] = [];

  for (const [id, snap] of selected.entries()) {
    const live = byId.get(id);
    if (!live) {
      removedTitles.push(snap.title);
      continue;
    }
    const dv = resolveDisplayedVersion(live);
    const liveState = expectedStateFromPending(live);
    const eligible = batchDismissDisableReason(live, next.size, true) === null;
    if (
      !eligible ||
      dv.versionId !== snap.version_id ||
      !expectedStatesEqual(liveState, snap.expected_state)
    ) {
      removedTitles.push(snap.title);
      continue;
    }
    next.set(id, snap);
  }
  return { next, removedTitles };
}

/**
 * Prune batch-selected snapshots against the currently visible list (Blocking #7):
 * drops any entry whose memory vanished from the current filter/list, is no longer batch-eligible,
 * or whose version, content hash, or `expected_state` changed.
 */
export function pruneBatchSelection(
  selected: ReadonlyMap<string, BatchSnapshot>,
  items: readonly PendingReviewItemView[],
  seenVersions: ReadonlySet<string>,
): { next: Map<string, BatchSnapshot>; removedTitles: string[] } {
  if (selected.size === 0) {
    return { next: new Map(), removedTitles: [] };
  }
  const byId = new Map(items.map((it) => [it.memory_id, it]));
  const next = new Map<string, BatchSnapshot>();
  const removedTitles: string[] = [];

  for (const [id, snap] of selected.entries()) {
    const live = byId.get(id);
    if (!live) {
      removedTitles.push(snap.title);
      continue;
    }
    const dv = resolveDisplayedVersion(live);
    const liveState = expectedStateFromPending(live);
    const eligible = batchDisableReason(live, seenVersions, next.size, true) === null;
    if (
      !eligible ||
      dv.versionId !== snap.version_id ||
      dv.contentHash !== snap.content_hash ||
      !expectedStatesEqual(liveState, snap.expected_state)
    ) {
      removedTitles.push(snap.title);
      continue;
    }
    next.set(id, snap);
  }
  return { next, removedTitles };
}

export function checkBodyEndVisible(root: HTMLElement, sentinel: HTMLElement): boolean {
  const rootRect = root.getBoundingClientRect();
  const sentinelRect = sentinel.getBoundingClientRect();
  if (rootRect.height > 0) {
    return sentinelRect.top >= rootRect.top - 4 && sentinelRect.bottom <= rootRect.bottom + 4;
  }
  if (root.scrollHeight > root.clientHeight) {
    return root.scrollTop + root.clientHeight >= root.scrollHeight - 4;
  }
  return true;
}

export function draftFromDisplayed(dv: DisplayedPendingVersion): MemoryEditDraft {
  return {
    title: dv.title,
    body: dv.body,
    category: dv.category,
    stance: dv.stance,
    reason: "",
    expectedVersion: dv.versionId,
    expectedContentHash: dv.contentHash,
  };
}

export function collectWhyReasons(
  item: PendingReviewItemView,
  dv: DisplayedPendingVersion,
): string[] {
  const out: string[] = [];
  const seenCodes = new Set<string>();

  if (item.pending_archive_proposal) {
    const r = item.pending_archive_proposal.reason;
    out.push(r ? `Agent 提议归档这条记忆，理由：${r}` : "Agent 提议归档这条记忆。");
  }
  if (item.effective_evidence_stale) {
    out.push("这条已生效记忆所依据的原话记录已发生变化，需要重新确认或撤销生效。");
  }
  for (const ev of dv.evidence) {
    for (const dr of ev.denial_reasons) {
      if (!seenCodes.has(dr.code)) {
        seenCodes.add(dr.code);
        out.push(dr.label);
      }
    }
  }
  if ((item.background ?? false) && !seenCodes.has("background_reflection")) {
    out.push("这条提议是后台整理归纳的，不会自动生效，需要你批准。");
  }
  if (out.length === 0) {
    if (item.effective_version_id !== null && item.needs_approval) {
      out.push("它会改动一条已经生效的记忆。");
    } else if (item.pending_supersede !== null) {
      out.push("它声明取代另一条已有记忆，需要你亲自决定。");
    } else if (item.scope === "global") {
      out.push("全局记忆对所有项目生效，每一条都需要你批准。");
    } else {
      out.push("这条提议需要你核对后批准生效。");
    }
  }
  return out;
}

/**
 * Rebuild a complete `PendingReviewItemView` from a fresh `MemoryDetailView` (opened at head)
 * when rebasing after a version conflict so stale `pending_supersede`, `reason`, `evidence`,
 * validity, or state from the previous head can NEVER survive into the new base (Blocking #1).
 */
export function synthesizePendingItemFromHeadDetail(
  previous: PendingReviewItemView,
  latestHead: MemoryDetailView,
): PendingReviewItemView {
  const headEvidence: EvidenceSummaryView[] = latestHead.version.evidence.map((ev) => ({
    ord: ev.ord,
    quote: ev.quote,
    event_id: ev.event_id,
    source_state: ev.source_state,
    span: null,
    denial_reasons: [],
    gate_version: null,
    checked_at: null,
    hidden_chars: ev.hidden_chars,
  }));

  const effectiveUnchanged =
    latestHead.effective_version_id !== null &&
    latestHead.effective_version_id === previous.effective_detail?.version_id;

  return {
    memory_id: latestHead.memory_id,
    scope: latestHead.scope,
    project_id: latestHead.project_id,
    lifecycle: latestHead.lifecycle,
    topic_key: latestHead.topic_key,
    head_version_id: latestHead.head_version_id,
    head_state: latestHead.head_state,
    head_category: latestHead.version.category,
    head_stance: latestHead.version.stance,
    head_title: latestHead.version.title,
    head_body: latestHead.version.body,
    head_reason: latestHead.version.reason,
    head_content_hash: latestHead.version.content_hash,
    head_recorded_at: latestHead.version.recorded_at,
    head_valid_from: latestHead.version.valid_from,
    head_valid_to: latestHead.version.valid_to,
    head_expires_at: latestHead.version.expires_at,
    head_supersedes_memory_id: latestHead.pending_supersede?.memory_id ?? null,
    head_provider: latestHead.version.provider,
    head_native_session_id: latestHead.version.native_session_id,
    effective_version_id: latestHead.effective_version_id,
    effective_basis: latestHead.effective_basis,
    effective_detail: effectiveUnchanged ? previous.effective_detail : null,
    pinned_at: latestHead.pinned_at,
    needs_approval: latestHead.head_state === "proposed",
    pending_archive_proposal: latestHead.pending_archive_proposal,
    pending_supersede: latestHead.pending_supersede,
    head_evidence: headEvidence,
    effective_evidence_stale: false,
    hidden_chars: latestHead.hidden_chars,
  };
}
