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
    a.head_supersedes_memory_id !== b.head_supersedes_memory_id ||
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
 * Verifies that a freshly reloaded `PendingReviewItemView` matches EVERY field of the conflict
 * proposal the user just inspected and confirmed (Blocking #2c: version, hash, state, supersede
 * target, validity, reason, archive proposal, and evidence). Any mismatch forces a fresh conflict
 * confirmation so an uninspected version can NEVER silently enter `expected_state`.
 */
export function doesPendingMatchConfirmedConflict(
  confirmedHead: MemoryDetailView,
  confirmedPending: PendingReviewItemView | null,
  freshPending: PendingReviewItemView,
): boolean {
  if (
    confirmedPending !== null &&
    confirmedPending.head_version_id === confirmedHead.version.version_id
  ) {
    return pendingSnapshotsEqual(confirmedPending, freshPending);
  }

  if (
    freshPending.head_version_id !== confirmedHead.version.version_id ||
    freshPending.head_version_id !== confirmedHead.head_version_id ||
    freshPending.head_content_hash !== confirmedHead.version.content_hash ||
    freshPending.head_state !== confirmedHead.head_state ||
    freshPending.effective_version_id !== confirmedHead.effective_version_id ||
    (freshPending.pinned_at !== null) !== (confirmedHead.pinned_at !== null) ||
    freshPending.head_title !== confirmedHead.version.title ||
    freshPending.head_body !== confirmedHead.version.body ||
    freshPending.head_reason !== confirmedHead.version.reason ||
    freshPending.head_category !== confirmedHead.version.category ||
    freshPending.head_stance !== confirmedHead.version.stance ||
    freshPending.head_valid_from !== confirmedHead.version.valid_from ||
    freshPending.head_valid_to !== confirmedHead.version.valid_to ||
    freshPending.head_expires_at !== confirmedHead.version.expires_at ||
    freshPending.hidden_chars !== confirmedHead.hidden_chars
  ) {
    return false;
  }

  const freshArch = freshPending.pending_archive_proposal;
  const confArch = confirmedHead.pending_archive_proposal;
  if (
    (freshArch?.review_id ?? null) !== (confArch?.review_id ?? null) ||
    (freshArch?.reason ?? null) !== (confArch?.reason ?? null)
  ) {
    return false;
  }

  const freshSup = freshPending.pending_supersede;
  const confSup = confirmedHead.pending_supersede;
  if (
    (freshSup?.memory_id ?? null) !== (confSup?.memory_id ?? null) ||
    (freshSup?.head_version_id ?? null) !== (confSup?.head_version_id ?? null) ||
    (freshSup?.effective_version_id ?? null) !== (confSup?.effective_version_id ?? null) ||
    freshPending.head_supersedes_memory_id !== (confSup?.memory_id ?? null)
  ) {
    return false;
  }

  const freshEv = freshPending.head_evidence;
  const confEv = confirmedHead.version.evidence;
  if (freshEv.length !== confEv.length) {
    return false;
  }
  for (let i = 0; i < freshEv.length; i++) {
    const a = freshEv[i]!;
    const b = confEv[i]!;
    if (
      a.ord !== b.ord ||
      a.quote !== b.quote ||
      a.event_id !== b.event_id ||
      a.source_state !== b.source_state ||
      a.hidden_chars !== b.hidden_chars
    ) {
      return false;
    }
  }
  return true;
}

/**
 * Synthesizes a `MemoryDetailView` from a freshly fetched `PendingReviewItemView` so a newly
 * arrived unseen version discovered during conflict rebase can be shown immediately for user
 * inspection without waiting on a second detail fetch (Blocking #2c).
 */
export function synthesizeDetailFromPending(
  pending: PendingReviewItemView,
  sessionId: string | null = null,
): MemoryDetailView {
  return {
    memory_id: pending.memory_id,
    scope: pending.scope,
    project_id: pending.project_id,
    lifecycle: pending.lifecycle,
    topic_key: pending.topic_key,
    head_version_id: pending.head_version_id,
    head_state: pending.head_state,
    effective_version_id: pending.effective_version_id,
    effective_basis: pending.effective_basis,
    has_pending_update: pending.needs_approval && pending.effective_version_id !== null,
    superseded_by: null,
    pinned_at: pending.pinned_at,
    archived_at: null,
    unverified: false,
    pending_archive_proposal: pending.pending_archive_proposal,
    pending_supersede: pending.pending_supersede,
    version: {
      version_id: pending.head_version_id,
      category: pending.head_category,
      stance: pending.head_stance,
      author_kind: "agent",
      recorded_at: pending.head_recorded_at,
      valid_from: pending.head_valid_from,
      valid_to: pending.head_valid_to,
      expires_at: pending.head_expires_at,
      content_hash: pending.head_content_hash,
      title: pending.head_title,
      body: pending.head_body,
      reason: pending.head_reason,
      provider: pending.head_provider,
      native_session_id: pending.head_native_session_id,
      session_id: sessionId,
      refs: [],
      evidence: pending.head_evidence.map((ev) => ({
        ord: ev.ord,
        quote: ev.quote,
        event_id: ev.event_id,
        source_state: ev.source_state,
        hidden_chars: ev.hidden_chars,
      })),
      hidden_chars: pending.hidden_chars,
    },
    versions: [],
    versions_total: 0,
    actions: [],
    actions_total: 0,
    anchor: null,
    hidden_chars: pending.hidden_chars,
  };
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
