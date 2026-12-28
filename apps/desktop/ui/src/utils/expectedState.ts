import type {
  EvidenceBriefView,
  EvidenceSummaryView,
  ExpectedMemoryStateInput,
  MemoryDetailView,
  PendingReviewItemView,
} from "../bindings";

/**
 * Build the atomic `expected_state` payload from the exact pending item displayed on screen (§11.4).
 */
export function expectedStateFromPending(item: PendingReviewItemView): ExpectedMemoryStateInput {
  return {
    head_version_id: item.head_version_id,
    head_state: item.head_state,
    effective_version_id: item.effective_version_id,
    archive_proposal_review_id: item.pending_archive_proposal?.review_id ?? null,
    pinned: item.pinned_at !== null,
    archived: false,
    superseded_by: null,
    supersede_target: item.pending_supersede
      ? {
          memory_id: item.pending_supersede.memory_id,
          head_version_id: item.pending_supersede.head_version_id,
          effective_version_id: item.pending_supersede.effective_version_id,
        }
      : null,
  };
}

/**
 * Build the atomic `expected_state` payload from the exact memory detail displayed on screen (§11.4).
 */
export function expectedStateFromMemoryDetail(detail: MemoryDetailView): ExpectedMemoryStateInput {
  return {
    head_version_id: detail.head_version_id,
    head_state: detail.head_state,
    effective_version_id: detail.effective_version_id,
    archive_proposal_review_id: detail.pending_archive_proposal?.review_id ?? null,
    pinned: detail.pinned_at !== null,
    archived: detail.archived_at !== null,
    superseded_by: detail.superseded_by,
    supersede_target: detail.pending_supersede
      ? {
          memory_id: detail.pending_supersede.memory_id,
          head_version_id: detail.pending_supersede.head_version_id,
          effective_version_id: detail.pending_supersede.effective_version_id,
        }
      : null,
  };
}

export function expectedStatesEqual(
  a: ExpectedMemoryStateInput,
  b: ExpectedMemoryStateInput,
): boolean {
  if (
    a.head_version_id !== b.head_version_id ||
    a.head_state !== b.head_state ||
    a.effective_version_id !== b.effective_version_id ||
    a.archive_proposal_review_id !== b.archive_proposal_review_id ||
    a.pinned !== b.pinned ||
    a.archived !== b.archived ||
    a.superseded_by !== b.superseded_by
  ) {
    return false;
  }
  const ta = a.supersede_target;
  const tb = b.supersede_target;
  if (ta === null || tb === null) {
    return ta === tb;
  }
  return (
    ta.memory_id === tb.memory_id &&
    ta.head_version_id === tb.head_version_id &&
    ta.effective_version_id === tb.effective_version_id
  );
}

export function evidenceSummariesEqual(
  a: readonly EvidenceSummaryView[],
  b: readonly EvidenceSummaryView[],
): boolean {
  if (a.length !== b.length) return false;
  for (let i = 0; i < a.length; i++) {
    const ea = a[i]!;
    const eb = b[i]!;
    if (
      ea.ord !== eb.ord ||
      ea.quote !== eb.quote ||
      ea.event_id !== eb.event_id ||
      ea.source_state !== eb.source_state ||
      ea.hidden_chars !== eb.hidden_chars ||
      ea.denial_reasons.length !== eb.denial_reasons.length
    ) {
      return false;
    }
    for (let j = 0; j < ea.denial_reasons.length; j++) {
      if (ea.denial_reasons[j]!.code !== eb.denial_reasons[j]!.code) {
        return false;
      }
    }
  }
  return true;
}

export function evidenceBriefsEqual(
  a: readonly EvidenceBriefView[],
  b: readonly EvidenceBriefView[],
): boolean {
  if (a.length !== b.length) return false;
  for (let i = 0; i < a.length; i++) {
    const ea = a[i]!;
    const eb = b[i]!;
    if (
      ea.ord !== eb.ord ||
      ea.quote !== eb.quote ||
      ea.event_id !== eb.event_id ||
      ea.source_state !== eb.source_state ||
      ea.hidden_chars !== eb.hidden_chars
    ) {
      return false;
    }
  }
  return true;
}

/**
 * Complete snapshot equality for PendingReviewItemView: compares full `expected_state`
 * (including pinned, archive_proposal_review_id, supersede_target head/effective versions) plus
 * content hashes, metadata, and evidence state.
 */
export function pendingSnapshotsEqual(
  a: PendingReviewItemView,
  b: PendingReviewItemView,
): boolean {
  if (!expectedStatesEqual(expectedStateFromPending(a), expectedStateFromPending(b))) {
    return false;
  }
  if (
    a.head_content_hash !== b.head_content_hash ||
    a.head_title !== b.head_title ||
    a.head_body !== b.head_body ||
    a.head_reason !== b.head_reason ||
    a.head_category !== b.head_category ||
    a.head_stance !== b.head_stance ||
    a.head_valid_from !== b.head_valid_from ||
    a.head_valid_to !== b.head_valid_to ||
    a.head_expires_at !== b.head_expires_at ||
    a.needs_approval !== b.needs_approval ||
    a.effective_evidence_stale !== b.effective_evidence_stale ||
    a.hidden_chars !== b.hidden_chars ||
    a.pending_archive_proposal?.reason !== b.pending_archive_proposal?.reason ||
    a.pending_supersede?.is_pinned !== b.pending_supersede?.is_pinned ||
    a.pending_supersede?.superseded_by !== b.pending_supersede?.superseded_by
  ) {
    return false;
  }
  if (!evidenceSummariesEqual(a.head_evidence, b.head_evidence)) {
    return false;
  }
  const ea = a.effective_detail;
  const eb = b.effective_detail;
  if (ea === null || eb === null) {
    return ea === eb;
  }
  return (
    ea.version_id === eb.version_id &&
    ea.content_hash === eb.content_hash &&
    ea.title === eb.title &&
    ea.body === eb.body &&
    evidenceSummariesEqual(ea.evidence, eb.evidence)
  );
}

/**
 * Complete snapshot equality for MemoryDetailView: compares full `expected_state` (including
 * pinned, archived, superseded_by, archive proposal, supersede target) plus opened version hash,
 * pending update flag, and evidence state.
 */
export function memoryDetailSnapshotsEqual(
  a: MemoryDetailView,
  b: MemoryDetailView,
): boolean {
  if (!expectedStatesEqual(expectedStateFromMemoryDetail(a), expectedStateFromMemoryDetail(b))) {
    return false;
  }
  return (
    a.version.version_id === b.version.version_id &&
    a.version.content_hash === b.version.content_hash &&
    a.effective_basis === b.effective_basis &&
    a.has_pending_update === b.has_pending_update &&
    a.hidden_chars === b.hidden_chars &&
    evidenceBriefsEqual(a.version.evidence, b.version.evidence)
  );
}

/**
 * Mirrors `siltbed_core::bootstrap::is_memory_active_at` so approval toasts never claim
 * "从下次对话起生效" when a memory's validity window hasn't started or has already expired.
 */
export function isEffectiveActiveNow(
  validFrom: number | null,
  validTo: number | null,
  expiresAt: number | null,
  nowMs: number = Date.now(),
): boolean {
  if (expiresAt !== null && expiresAt <= nowMs) {
    return false;
  }
  if (validTo !== null && validTo <= nowMs) {
    return false;
  }
  if (validFrom !== null && validFrom > nowMs) {
    return false;
  }
  return true;
}
