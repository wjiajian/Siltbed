import type {
  EvidenceBriefView,
  EvidenceSummaryView,
  MemoryDetailView,
  PendingReviewItemView,
  SessionMemoryEvidenceView,
  SessionMemoryItemView,
} from "../bindings";
import type { SavedEditDraft } from "../components/InlineEditor";

/**
 * Pure transformations mirroring `crates/siltbed-store/src/purge.rs` (`UPDATE memory_evidence SET
 * quote=NULL, event_id=NULL, source_state='purged', span_start=NULL, span_end=NULL,
 * denial_reasons=NULL, gate_version=NULL`) and `crates/siltbed-app/src/types.rs` (`hidden_chars: false`
 * when `quote` is `None`).
 */

export function purgeEvidenceSummary(ev: EvidenceSummaryView): EvidenceSummaryView {
  return {
    ...ev,
    quote: null,
    event_id: null,
    source_state: "purged",
    span: null,
    denial_reasons: [],
    gate_version: null,
    hidden_chars: false,
  };
}

export function purgeEvidenceBrief(ev: EvidenceBriefView): EvidenceBriefView {
  return {
    ...ev,
    quote: null,
    event_id: null,
    source_state: "purged",
    hidden_chars: false,
  };
}

export function purgeSessionMemoryEvidence(
  ev: SessionMemoryEvidenceView,
): SessionMemoryEvidenceView {
  return {
    evidence: purgeEvidenceSummary(ev.evidence),
    in_session: false,
    ordinal: null,
  };
}

function isAlreadyPurgedSummary(ev: EvidenceSummaryView): boolean {
  return (
    ev.source_state === "purged" &&
    ev.quote === null &&
    ev.event_id === null &&
    ev.span === null &&
    ev.denial_reasons.length === 0 &&
    ev.gate_version === null &&
    ev.hidden_chars === false
  );
}

function isAlreadyPurgedBrief(ev: EvidenceBriefView): boolean {
  return (
    ev.source_state === "purged" &&
    ev.quote === null &&
    ev.event_id === null &&
    ev.hidden_chars === false
  );
}

function evidenceListLostQuote(
  oldList: readonly { event_id: string | null; quote: string | null }[] | undefined,
  newList: readonly { event_id: string | null; quote: string | null }[] | undefined,
): boolean {
  if (!oldList || oldList.length === 0) return false;
  const next = newList ?? [];
  return oldList.some(
    (old) =>
      old.quote !== null &&
      !next.some((cur) => cur.event_id === old.event_id && cur.quote === old.quote),
  );
}

/**
 * Checks whether ANY of the three evidence locations on a conversation memory card
 * (`evidence`, `pending.head_evidence`, `pending.effective_detail.evidence`) lost a quote (Rule 1).
 */
export function cardLostAnyQuote(
  oldCard: SessionMemoryItemView,
  newCard: SessionMemoryItemView,
): boolean {
  return (
    evidenceListLostQuote(
      oldCard.evidence.map((e) => e.evidence),
      newCard.evidence.map((e) => e.evidence),
    ) ||
    evidenceListLostQuote(oldCard.pending?.head_evidence, newCard.pending?.head_evidence) ||
    evidenceListLostQuote(
      oldCard.pending?.effective_detail?.evidence,
      newCard.pending?.effective_detail?.evidence,
    )
  );
}

function scrubEventFromEvidenceSummaryList(
  list: readonly EvidenceSummaryView[],
  eventId: string,
): { list: EvidenceSummaryView[]; changed: boolean } {
  let changed = false;
  const next = list.map((ev) => {
    if (ev.event_id === eventId && !isAlreadyPurgedSummary(ev)) {
      changed = true;
      return purgeEvidenceSummary(ev);
    }
    return ev;
  });
  return { list: changed ? next : (list as EvidenceSummaryView[]), changed };
}

export function scrubEventFromPendingItem(
  item: PendingReviewItemView,
  eventId: string,
): { item: PendingReviewItemView; changed: boolean } {
  const headRes = scrubEventFromEvidenceSummaryList(item.head_evidence, eventId);
  const effRes = item.effective_detail
    ? scrubEventFromEvidenceSummaryList(item.effective_detail.evidence, eventId)
    : { list: [], changed: false };
  if (!headRes.changed && !effRes.changed) {
    return { item, changed: false };
  }
  return {
    changed: true,
    item: {
      ...item,
      head_evidence: headRes.list,
      effective_detail: item.effective_detail
        ? effRes.changed
          ? { ...item.effective_detail, evidence: effRes.list }
          : item.effective_detail
        : null,
    },
  };
}

export function scrubEventFromMemoryDetail(
  detail: MemoryDetailView,
  eventId: string,
): { detail: MemoryDetailView; changed: boolean } {
  let changed = false;
  const nextEv = detail.version.evidence.map((ev) => {
    if (ev.event_id === eventId && !isAlreadyPurgedBrief(ev)) {
      changed = true;
      return purgeEvidenceBrief(ev);
    }
    return ev;
  });
  if (!changed) {
    return { detail, changed: false };
  }
  return {
    changed: true,
    detail: {
      ...detail,
      version: {
        ...detail.version,
        evidence: nextEv,
      },
    },
  };
}

/**
 * Scrubs every reference to `eventId` across ALL three evidence locations on a session memory card
 * (`evidence`, `pending.head_evidence`, `pending.effective_detail.evidence`) AND clears `placement`
 * if it pointed to `eventId` (Rule 3).
 */
export function scrubEventFromSessionMemory(
  card: SessionMemoryItemView,
  eventId: string,
): { card: SessionMemoryItemView; changed: boolean } {
  let evChanged = false;
  const nextEvidence = card.evidence.map((entry) => {
    if (entry.evidence.event_id === eventId) {
      evChanged = true;
      return purgeSessionMemoryEvidence(entry);
    }
    return entry;
  });

  const placementChanged = card.placement?.event_id === eventId;
  const pendingRes = card.pending
    ? scrubEventFromPendingItem(card.pending, eventId)
    : { item: null, changed: false };

  if (!evChanged && !placementChanged && !pendingRes.changed) {
    return { card, changed: false };
  }

  return {
    changed: true,
    card: {
      ...card,
      evidence: evChanged ? nextEvidence : card.evidence,
      placement: placementChanged ? null : card.placement,
      pending: pendingRes.item,
    },
  };
}

/**
 * Scrubs any evidence referencing `eventId` inside an active draft's conflict snapshots
 * (`conflictLatest` and `conflictPendingItem`), keeping user-typed draft text and `basePending`
 * untouched (Rule 3).
 */
export function scrubEventFromSavedDraft(
  draft: SavedEditDraft | null,
  eventId: string,
): SavedEditDraft | null {
  if (!draft) return null;
  const latestRes = draft.conflictLatest
    ? scrubEventFromMemoryDetail(draft.conflictLatest, eventId)
    : { detail: null, changed: false };
  const pendingRes = draft.conflictPendingItem
    ? scrubEventFromPendingItem(draft.conflictPendingItem, eventId)
    : { item: draft.conflictPendingItem, changed: false };
  if (!latestRes.changed && !pendingRes.changed) {
    return draft;
  }
  return {
    ...draft,
    conflictLatest: latestRes.detail,
    conflictPendingItem: pendingRes.item,
  };
}

export interface ReconcileConflictEvidenceOptions {
  /** Fresh pending item for `draft.memoryId` if present in the refreshed snapshot, else `null`. */
  freshPending: PendingReviewItemView | null;
  /**
   * Whether `freshPending === null` confirms the memory is no longer pending
   * (`true` on ConversationsPage when session memories were not truncated; `false` on
   * PendingReviewsPage list refresh where the item may simply be on a later page).
   */
  absentMeansLeftPending: boolean;
  /** Whether the owning session is marked `text_purged` (`false` on PendingReviewsPage). */
  sessionTextPurged?: boolean;
}

function hasMatchingQuoteInList(
  freshList: readonly { event_id: string | null; quote: string | null }[],
  eventId: string | null,
  quote: string,
): boolean {
  return freshList.some((cur) => cur.event_id === eventId && cur.quote === quote);
}

/**
 * Unified conflict-snapshot evidence reconciliation shared by ConversationsPage and
 * PendingReviewsPage (Rule 3):
 * For every quoted evidence row in `conflictLatest` / `conflictPendingItem`, if the refreshed
 * pending item no longer contains the same `(event_id, quote)` AND one of:
 *   - same version ID,
 *   - memory left pending (`absentMeansLeftPending && freshPending === null`), or
 *   - session has `text_purged === true`,
 * scrub that evidence row to the purged shape while keeping the conflict panel open and draft text
 * untouched.
 */
export function reconcileSavedDraftConflictEvidence(
  draft: SavedEditDraft | null,
  opts: ReconcileConflictEvidenceOptions,
): SavedEditDraft | null {
  if (!draft || (!draft.conflictLatest && !draft.conflictPendingItem)) {
    return draft;
  }

  const { freshPending, absentMeansLeftPending, sessionTextPurged = false } = opts;
  const leftPending = freshPending === null && absentMeansLeftPending;

  const shouldCheckVersion = (snapshotVersionId: string): boolean => {
    if (leftPending || sessionTextPurged) return true;
    if (!freshPending) return false;
    return (
      freshPending.head_version_id === snapshotVersionId ||
      freshPending.effective_detail?.version_id === snapshotVersionId
    );
  };

  const freshEvidenceForVersion = (
    snapshotVersionId: string,
    preferEffective = false,
  ): readonly EvidenceSummaryView[] => {
    if (!freshPending) return [];
    if (preferEffective) {
      if (freshPending.effective_detail?.version_id === snapshotVersionId) {
        return freshPending.effective_detail.evidence;
      }
      return [];
    }
    if (freshPending.head_version_id === snapshotVersionId) {
      return freshPending.head_evidence;
    }
    if (freshPending.effective_detail?.version_id === snapshotVersionId) {
      return freshPending.effective_detail.evidence;
    }
    return [];
  };

  let nextConflictLatest = draft.conflictLatest;
  let latestChanged = false;
  if (draft.conflictLatest && shouldCheckVersion(draft.conflictLatest.version.version_id)) {
    const freshList = freshEvidenceForVersion(draft.conflictLatest.version.version_id, false);
    const scrubbed = draft.conflictLatest.version.evidence.map((ev) => {
      if (
        ev.quote !== null &&
        !hasMatchingQuoteInList(freshList, ev.event_id, ev.quote) &&
        !isAlreadyPurgedBrief(ev)
      ) {
        latestChanged = true;
        return purgeEvidenceBrief(ev);
      }
      return ev;
    });
    if (latestChanged) {
      nextConflictLatest = {
        ...draft.conflictLatest,
        version: {
          ...draft.conflictLatest.version,
          evidence: scrubbed,
        },
      };
    }
  }

  let nextConflictPending = draft.conflictPendingItem;
  let pendingChanged = false;
  if (draft.conflictPendingItem) {
    const cp = draft.conflictPendingItem;
    let nextHeadEv = cp.head_evidence;
    let headChanged = false;
    if (shouldCheckVersion(cp.head_version_id)) {
      const freshHeadList = freshEvidenceForVersion(cp.head_version_id, false);
      const scrubbedHead = cp.head_evidence.map((ev) => {
        if (
          ev.quote !== null &&
          !hasMatchingQuoteInList(freshHeadList, ev.event_id, ev.quote) &&
          !isAlreadyPurgedSummary(ev)
        ) {
          headChanged = true;
          return purgeEvidenceSummary(ev);
        }
        return ev;
      });
      if (headChanged) {
        nextHeadEv = scrubbedHead;
      }
    }

    let nextEffDetail = cp.effective_detail;
    let effChanged = false;
    if (cp.effective_detail && shouldCheckVersion(cp.effective_detail.version_id)) {
      const freshEffList = freshEvidenceForVersion(cp.effective_detail.version_id, true);
      const scrubbedEff = cp.effective_detail.evidence.map((ev) => {
        if (
          ev.quote !== null &&
          !hasMatchingQuoteInList(freshEffList, ev.event_id, ev.quote) &&
          !isAlreadyPurgedSummary(ev)
        ) {
          effChanged = true;
          return purgeEvidenceSummary(ev);
        }
        return ev;
      });
      if (effChanged) {
        nextEffDetail = {
          ...cp.effective_detail,
          evidence: scrubbedEff,
        };
      }
    }

    if (headChanged || effChanged) {
      pendingChanged = true;
      nextConflictPending = {
        ...cp,
        head_evidence: nextHeadEv,
        effective_detail: nextEffDetail,
      };
    }
  }

  if (!latestChanged && !pendingChanged) {
    return draft;
  }

  return {
    ...draft,
    conflictLatest: nextConflictLatest,
    conflictPendingItem: nextConflictPending,
  };
}
