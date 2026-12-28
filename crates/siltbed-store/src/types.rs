//! Request, query, and business-outcome types for the L2 memory state machine.
//!
//! Wire-facing types live in `siltbed_core::api::memory` and are re-exported here
//! so existing `siltbed_store` paths remain unchanged (§3.14). Store-internal
//! verification types stay private to this crate.

pub use siltbed_core::api::memory::{
    ApproveOutcome, ArchiveOutcome, ArchiveRequest, BatchDismissOutcome, BootstrapQuery,
    DismissArchiveOutcome, DismissOutcome, EffectiveVersionReviewInfo, EvidenceSummary,
    ExpectedMemoryState, ExpectedSupersedeTarget, MemoryRefInput, PendingArchiveProposal,
    PendingReviewFilter, PendingReviewItem, PinOutcome, RememberOutcome, RememberRequest,
    RememberVersionState, RestoreOutcome, RevokeOutcome, SupersedeDecision,
    SupersedeTargetSnapshot, UnpinOutcome, ValidationFailure,
};

#[cfg(test)]
use siltbed_core::ids::{EventId, MemoryId, VersionId};
#[cfg(test)]
use siltbed_core::model::SourceState;
#[cfg(test)]
use siltbed_core::trust::PromotionDenialReason;

/// Candidate match supplied to internal `TruthStore::apply_evidence_verification`.
///
/// Store-internal only (`#[cfg(test)]`): external callers must not assert candidate uniqueness
/// or supply individual candidates directly, and instead go through the three automatic
/// verification entry points on [`TruthStore`](crate::TruthStore) (§3.9).
#[cfg(test)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum EvidenceMatchInput {
    /// Unique candidate L1 event ID to verify against §3.9 and §3.1.
    Matched { event_id: EventId },
    /// Multiple candidate events matched the quote.
    Ambiguous,
    /// No candidate event matched within the verification window.
    Unmatched,
}

/// Input to store-internal `TruthStore::apply_evidence_verification`.
///
/// Store-internal only (`#[cfg(test)]`) so external callers cannot bypass candidate uniqueness
/// checking (§3.9).
#[cfg(test)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ApplyEvidenceVerificationRequest {
    pub version_id: VersionId,
    pub ord: i64,
    pub outcome: EvidenceMatchInput,
}

/// Reason a candidate L1 event was rejected by §3.9 source verification (zero writes).
///
/// Store-internal only: only returned by internal evidence examination and test-only verification
/// helpers, never exposed across the crate boundary (§3.9).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SourceMismatchReason {
    NotUserRole,
    NotHumanAuthor,
    OutsideTimeWindow,
    ProviderMismatch,
    SessionMismatch,
    ProjectMismatch,
    QuoteNotFoundInEvent,
}

/// Business outcomes of store-internal `TruthStore::apply_evidence_verification`.
///
/// Store-internal only (`#[cfg(test)]`); production verification goes through
/// [`VerifyBatchReport`](crate::VerifyBatchReport) via the three automatic entry points (§3.9).
#[cfg(test)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum VerifyEvidenceOutcome {
    /// Evidence matched and passed §3.1 trust gate; promoted to `human_verbatim`.
    Promoted {
        memory_id: MemoryId,
        version_id: VersionId,
        commit_seq: i64,
    },
    /// Evidence matched in L1, but automatic promotion was denied by §3.1; denial reasons persisted.
    MatchedNotPromoted {
        memory_id: MemoryId,
        version_id: VersionId,
        denial_reasons: Vec<PromotionDenialReason>,
        commit_seq: i64,
    },
    /// Evidence matched, but version is no longer the memory's `proposed` head (or memory is inactive).
    MatchedNotProposedHead {
        memory_id: MemoryId,
        version_id: VersionId,
        denial_reasons: Vec<PromotionDenialReason>,
        commit_seq: i64,
    },
    /// Evidence was already `matched` with a still-valid fingerprint; no-op with zero writes (§3.9, M1-02).
    AlreadyMatchedValid {
        memory_id: MemoryId,
        version_id: VersionId,
    },
    /// Active `human_verbatim` version re-verified after event update and remained valid.
    RefreshedValid {
        memory_id: MemoryId,
        version_id: VersionId,
        commit_seq: i64,
    },
    /// Active `human_verbatim` version failed §3.1 on re-verification and was revoked atomically.
    RevokedOnReverify {
        memory_id: MemoryId,
        version_id: VersionId,
        denial_reasons: Vec<PromotionDenialReason>,
        superseded_memories: Vec<MemoryId>,
        commit_seq: i64,
    },
    /// Recorded `ambiguous` or `unmatched` without revoking any active verbatim version.
    RecordedNonMatch {
        memory_id: MemoryId,
        version_id: VersionId,
        source_state: SourceState,
        commit_seq: i64,
    },
    /// Active `human_verbatim` became `ambiguous`/`unmatched` and was atomically revoked by `daemon` (M1-10).
    RevokedNonMatch {
        memory_id: MemoryId,
        version_id: VersionId,
        source_state: SourceState,
        superseded_memories: Vec<MemoryId>,
        commit_seq: i64,
    },
    /// Requested state already matched stored state; no-op with zero writes (§3.9).
    Unchanged {
        memory_id: MemoryId,
        version_id: VersionId,
        source_state: SourceState,
    },
    /// Active `human_verbatim` version whose prior binding drifted and whose re-verification
    /// candidate also failed §3.9 source constraints was atomically revoked by `daemon` (M1-27).
    RevokedSourceMismatch {
        memory_id: MemoryId,
        version_id: VersionId,
        reason: SourceMismatchReason,
        superseded_memories: Vec<MemoryId>,
        commit_seq: i64,
    },
    /// Active `human_approved` version whose prior matched binding drifted and whose
    /// re-verification candidate failed §3.9; stays effective and enters review (§3.9, M1-45).
    MarkedStaleNeedsReview {
        memory_id: MemoryId,
        version_id: VersionId,
        reason: SourceMismatchReason,
        commit_seq: i64,
    },
    /// Non-effective or `policy_override` version whose prior matched binding drifted and
    /// whose candidate failed §3.9; evidence marked `stale` (§3.9, M1-45).
    MarkedStale {
        memory_id: MemoryId,
        version_id: VersionId,
        reason: SourceMismatchReason,
        commit_seq: i64,
    },
    /// Candidate event violated §3.9 source constraints or did not contain quote; zero writes (M1-07).
    SourceMismatch(SourceMismatchReason),
    NotFound,
    EventNotFound,
    EvidencePurged,
}

/// Business outcomes of store-internal `TruthStore::recheck_evidence` (§3.9).
///
/// Store-internal only (`#[cfg(test)]`); production verification goes through
/// [`VerifyBatchReport`](crate::VerifyBatchReport) via the three automatic entry points (§3.9).
#[cfg(test)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RecheckEvidenceOutcome {
    /// Current binding is still valid (fingerprint and source constraints match); zero writes.
    StillValid {
        memory_id: MemoryId,
        version_id: VersionId,
    },
    /// Event fingerprint changed, but source constraints and quote still hold; stamp & span refreshed.
    RefreshedValid {
        memory_id: MemoryId,
        version_id: VersionId,
        commit_seq: i64,
    },
    /// Event fingerprint changed on a proposed head and now satisfies §3.1; promoted to `human_verbatim`.
    Promoted {
        memory_id: MemoryId,
        version_id: VersionId,
        commit_seq: i64,
    },
    /// Active `human_verbatim` version's binding became invalid; marked `stale` and revoked by `daemon`.
    RevokedVerbatim {
        memory_id: MemoryId,
        version_id: VersionId,
        superseded_memories: Vec<MemoryId>,
        commit_seq: i64,
    },
    /// Active `human_approved` version's binding became invalid; stays effective, enters review.
    MarkedStaleNeedsReview {
        memory_id: MemoryId,
        version_id: VersionId,
        commit_seq: i64,
    },
    /// Non-effective or `policy_override` version's binding became invalid; marked `stale`.
    MarkedStale {
        memory_id: MemoryId,
        version_id: VersionId,
        commit_seq: i64,
    },
    /// Evidence was never bound (`pending`) or already invalidated (`stale`/`ambiguous`/`unmatched`); zero writes.
    NoChange {
        memory_id: MemoryId,
        version_id: VersionId,
        source_state: SourceState,
    },
    /// Evidence is already `purged` (terminal state, M1-10); zero writes.
    EvidencePurged,
    NotFound,
}
