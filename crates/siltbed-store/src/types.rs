//! Request, query, and business-outcome types for the L2 memory state machine.

use siltbed_core::ids::{EventId, MemoryId, ProjectId, ReviewId, VersionId};
use siltbed_core::model::{
    Category, DomainError, EffectiveBasis, HeadState, Lifecycle, QuotedSpan, RefKind, Scope,
    SourceState, Stance,
};
use siltbed_core::trust::{PromotionDenialReason, WriteActor};

/// Reference pair attached to an L2 memory version (`memory_refs`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoryRefInput {
    pub kind: RefKind,
    pub value: String,
}

/// Request payload for creating or updating an L2 memory via `TruthStore::remember`.
#[derive(Debug, Clone, PartialEq)]
pub struct RememberRequest {
    pub actor: WriteActor,
    pub scope: Scope,
    pub project_id: Option<ProjectId>,
    /// Originating project stored per version (`memory_versions.origin_project_id`).
    /// For `Scope::Project`, defaults to `project_id` and must not differ from it (§3.3).
    pub origin_project_id: Option<ProjectId>,
    pub lifecycle: Lifecycle,
    pub topic_key: Option<String>,
    pub memory_id: Option<MemoryId>,
    pub expected_version: Option<VersionId>,
    pub supersedes_memory_id: Option<MemoryId>,
    /// Required for `WriteActor::Human` direct writes targeting a protected memory
    /// (human-verified effective version or `pinned`) per §3.3 (M1-62).
    pub supersede_decision: Option<SupersedeDecision>,
    pub category: Category,
    pub stance: Stance,
    pub title: String,
    pub body: String,
    pub reason: String,
    pub quote: Option<String>,
    pub refs: Vec<MemoryRefInput>,
    pub provider: Option<String>,
    pub native_session_id: Option<String>,
    pub git_branch: Option<String>,
    pub confidence: f64,
    pub valid_from: Option<i64>,
    pub valid_to: Option<i64>,
    /// Optional explicit version expiry. For `Lifecycle::Handoff`, defaults to `now_ms + 14 days`.
    pub expires_at: Option<i64>,
    pub idempotency_key: Option<String>,
    pub allow_global_policy_override: bool,
}

/// Business validation failure returned as a typed outcome (not `Err`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ValidationFailure {
    Domain(DomainError),
    ImmutableAttributeChanged,
    ProjectNotFound,
    OriginProjectNotFound,
    OriginProjectMismatch,
    SupersedeTargetNotFound,
    SupersedeScopeMismatch,
    SupersedeTargetAlreadySuperseded,
    SupersedeSelfReference,
    UnexpectedExpectedVersion,
    InvalidExpiryOverflow,
}

/// Version-scoped status returned uniformly by `Written`, `Duplicate`, and
/// `IdempotentReplay` (§3.3, M1-30, M1-49).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RememberVersionState {
    pub memory_id: MemoryId,
    pub version_id: VersionId,
    /// Whether `version_id` is currently the memory's `head_version_id`.
    pub is_head: bool,
    pub head_state: HeadState,
    /// Whether `version_id` itself is currently the memory's `effective_version_id`.
    pub is_effective: bool,
    /// The memory's currently effective version (if any — may differ from `version_id`).
    pub effective_version_id: Option<VersionId>,
    /// Basis of `effective_version_id` (if any).
    pub effective_basis: Option<EffectiveBasis>,
}

/// Expected business outcomes of `TruthStore::remember`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RememberOutcome {
    Written {
        state: RememberVersionState,
        source_state: Option<SourceState>,
        supersede_applied: bool,
        commit_seq: i64,
    },
    /// Same `(provider, native_session_id, project_id, idempotency_key)` with identical
    /// request content within 24h; describes the returned version's current status (M1-30, M1-49).
    IdempotentReplay(RememberVersionState),
    /// Same `idempotency_key` within 24h carrying different request content.
    /// Deliberately omits existing IDs so cross-context callers cannot probe them (M1-13).
    IdempotencyMismatch,
    /// Active deduplication hit (matched version is currently `head` or `effective` on a
    /// non-archived, non-superseded memory, M1-12); describes the returned version (M1-30, M1-49).
    Duplicate(RememberVersionState),
    TopicConflict {
        memory_id: MemoryId,
        head_version_id: VersionId,
    },
    VersionRequired {
        memory_id: MemoryId,
        head_version_id: VersionId,
    },
    VersionConflict {
        memory_id: MemoryId,
        head_version_id: VersionId,
    },
    RejectedPinned,
    RejectedArchived,
    RejectedSuperseded,
    /// Matches a hard-deleted memory tombstone (`HMAC(memory_id)` or `HMAC(dedupe_hash)`, §3.10); zero writes.
    RejectedPurged,
    /// Human direct write targeted a protected memory without supplying `supersede_decision` (M1-62).
    SupersedeConfirmationRequired(SupersedeTargetSnapshot),
    /// Human direct write supplied `SupersedeDecision::Apply`, but the target's effective
    /// version changed since review (M1-62).
    SupersedeTargetChanged(SupersedeTargetSnapshot),
    /// Human direct write attempted to apply a supersede on a target already superseded by another memory (M1-62, M1-63).
    SupersedeConflict(SupersedeTargetSnapshot),
    NotFound,
    ValidationFailed(ValidationFailure),
}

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

/// Explicit human decision required when approving a version with a pending supersede (§3.3, M1-19).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SupersedeDecision {
    /// Apply the pending supersede, verifying that the target's `effective_version_id`
    /// still matches what the reviewer observed.
    Apply {
        expected_target_effective_version: Option<VersionId>,
    },
    /// Approve the new version while declining to supersede the target (`decline_supersede` audit).
    Decline,
}

/// Current state of a pending supersede target returned when confirmation is required, stale,
/// or conflicted (§3.3, M1-63).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SupersedeTargetSnapshot {
    pub memory_id: MemoryId,
    pub head_version_id: VersionId,
    pub effective_version_id: Option<VersionId>,
    pub effective_basis: Option<EffectiveBasis>,
    pub is_pinned: bool,
    /// Non-`None` if the target has already been superseded by another memory (M1-63).
    pub superseded_by: Option<MemoryId>,
}

/// Business outcomes of human `approve`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApproveOutcome {
    Approved {
        memory_id: MemoryId,
        version_id: VersionId,
        superseded_memory_id: Option<MemoryId>,
        supersede_declined: bool,
        commit_seq: i64,
    },
    /// Version has a pending supersede and caller did not supply [`SupersedeDecision`]; zero writes.
    SupersedeConfirmationRequired(SupersedeTargetSnapshot),
    /// Target's `effective_version_id` changed since review; zero writes (M1-19).
    SupersedeTargetChanged(SupersedeTargetSnapshot),
    /// Target was already superseded by a third party (or scope/self conflict); carries current target state, zero writes (M1-63).
    SupersedeConflict(SupersedeTargetSnapshot),
    NotFound,
    NotHead {
        head_version_id: VersionId,
    },
    ContentHashMismatch,
    /// Memory is currently pinned and caller attempted to switch to another version (§3.3, M1-39).
    RejectedPinned,
    RejectedArchived,
    RejectedSuperseded,
    /// Matches a hard-deleted memory tombstone (`HMAC(memory_id)` or `HMAC(dedupe_hash)`, §3.10); zero writes.
    RejectedPurged,
    ValidationFailed(ValidationFailure),
}

/// Business outcomes of human `dismiss`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DismissOutcome {
    Dismissed {
        memory_id: MemoryId,
        version_id: VersionId,
        /// Memories currently superseded by this memory (not auto-restored, §3.3).
        superseded_memories: Vec<MemoryId>,
        commit_seq: i64,
    },
    NotFound,
    NotHead {
        head_version_id: VersionId,
    },
    NotProposed {
        head_state: HeadState,
    },
    ValidationFailed(ValidationFailure),
}

/// Business outcomes of human batch `dismiss_by_session`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BatchDismissOutcome {
    Completed {
        dismissed_count: usize,
        memory_ids: Vec<MemoryId>,
        superseded_memories: Vec<MemoryId>,
        commit_seq: Option<i64>,
    },
    ValidationFailed(ValidationFailure),
}

/// Business outcomes of human `revoke` (§3.3: daemon cannot revoke `human_approved`/`policy_override`, M1-09).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RevokeOutcome {
    Revoked {
        memory_id: MemoryId,
        revoked_version_id: VersionId,
        new_head_state: HeadState,
        /// Memories currently superseded by this memory (not auto-restored, §3.3).
        superseded_memories: Vec<MemoryId>,
        commit_seq: i64,
    },
    NotFound,
    NoEffectiveVersion,
    ValidationFailed(ValidationFailure),
}

/// Request payload for `TruthStore::archive` (both Agent and Human).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArchiveRequest {
    pub memory_id: MemoryId,
    pub actor: WriteActor,
    pub expected_version: Option<VersionId>,
    pub reason: String,
}

/// Business outcomes of `archive`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ArchiveOutcome {
    Archived {
        memory_id: MemoryId,
        /// Memories currently superseded by this memory (not auto-restored, §3.3).
        superseded_memories: Vec<MemoryId>,
        commit_seq: i64,
    },
    ProposedArchive {
        memory_id: MemoryId,
        version_id: VersionId,
        commit_seq: i64,
    },
    /// An open archive proposal already exists on this memory; zero writes (§3.3, M1-34).
    AlreadyProposed,
    RejectedPinned,
    VersionRequired {
        head_version_id: VersionId,
    },
    VersionConflict {
        head_version_id: VersionId,
    },
    AlreadyArchived,
    NotFound,
    ValidationFailed(ValidationFailure),
}

/// Business outcomes of human `restore` (applies to archived and/or superseded memories, §3.3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RestoreOutcome {
    Restored {
        memory_id: MemoryId,
        commit_seq: i64,
    },
    TopicConflict {
        conflicting_memory_id: MemoryId,
        conflicting_head_version_id: VersionId,
    },
    /// Memory is neither archived nor superseded.
    NotArchivedOrSuperseded,
    NotFound,
    ValidationFailed(ValidationFailure),
}

/// Business outcomes of human `pin`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PinOutcome {
    Pinned {
        memory_id: MemoryId,
        commit_seq: i64,
    },
    NoEffectiveVersion,
    AlreadyPinned,
    RejectedArchived,
    RejectedSuperseded,
    NotFound,
    ValidationFailed(ValidationFailure),
}

/// Business outcomes of human `unpin`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UnpinOutcome {
    Unpinned {
        memory_id: MemoryId,
        commit_seq: i64,
    },
    NotPinned,
    NotFound,
    ValidationFailed(ValidationFailure),
}

/// Business outcomes of human `dismiss_archive`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DismissArchiveOutcome {
    Dismissed {
        memory_id: MemoryId,
        commit_seq: i64,
    },
    NoPendingArchiveProposal,
    NotFound,
    ValidationFailed(ValidationFailure),
}

/// Persisted evidence state summary attached to a review queue item (§3.1, S-06).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EvidenceSummary {
    pub ord: i64,
    pub quote: Option<String>,
    pub event_id: Option<EventId>,
    pub source_state: SourceState,
    pub span: Option<QuotedSpan>,
    /// Persisted denial reasons from the last gate evaluation (not re-derived).
    pub denial_reasons: Vec<PromotionDenialReason>,
    pub gate_version: Option<u32>,
    pub checked_at: Option<i64>,
}

/// Open archive proposal waiting for human confirmation or dismissal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingArchiveProposal {
    pub review_id: ReviewId,
    pub version_id: VersionId,
    pub reason: Option<String>,
    pub recorded_at: i64,
}

/// Filter options for `TruthStore::list_pending_reviews`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PendingReviewFilter {
    pub scope: Option<Scope>,
    pub project_id: Option<ProjectId>,
    pub provider: Option<String>,
    pub native_session_id: Option<String>,
}

/// Snapshot of the currently effective version attached to a review queue item so
/// humans can inspect and re-approve a non-head effective version via public APIs alone (§3.3, M1-43).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EffectiveVersionReviewInfo {
    pub version_id: VersionId,
    pub title: String,
    pub body: String,
    pub content_hash: [u8; 32],
    pub evidence: Vec<EvidenceSummary>,
}

/// Single entry in the human review queue.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingReviewItem {
    pub memory_id: MemoryId,
    pub scope: Scope,
    pub project_id: Option<ProjectId>,
    pub lifecycle: Lifecycle,
    pub topic_key: Option<String>,
    pub head_version_id: VersionId,
    pub head_state: HeadState,
    pub head_category: Category,
    pub head_stance: Stance,
    pub head_title: String,
    pub head_body: String,
    pub head_reason: String,
    pub head_content_hash: [u8; 32],
    pub head_recorded_at: i64,
    pub head_supersedes_memory_id: Option<MemoryId>,
    pub effective_version_id: Option<VersionId>,
    pub effective_basis: Option<EffectiveBasis>,
    pub effective_detail: Option<EffectiveVersionReviewInfo>,
    pub pinned_at: Option<i64>,
    pub needs_approval: bool,
    pub pending_archive_proposal: Option<PendingArchiveProposal>,
    pub pending_supersede: Option<SupersedeTargetSnapshot>,
    pub head_evidence: Vec<EvidenceSummary>,
    pub effective_evidence_stale: bool,
}

/// Scope filter for querying `bootstrap` candidates from `store.db`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BootstrapQuery {
    /// When `Some`, includes both `global` and that project's memories.
    /// When `None`, includes only `global` memories.
    pub project_id: Option<ProjectId>,
}
