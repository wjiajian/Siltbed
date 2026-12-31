//! Wire-serializable request, query, and business-outcome types for the L2 memory state machine.

use serde::{Deserialize, Serialize};

use crate::api::serde_ext;
use crate::ids::{EventId, MemoryId, ProjectId, ReviewId, VersionId};
use crate::model::{
    Category, DomainError, EffectiveBasis, HeadState, Lifecycle, QuotedSpan, RefKind, Scope,
    SourceState, Stance,
};
use crate::trust::{PromotionDenialReason, WriteActor};

/// Reference pair attached to an L2 memory version (`memory_refs`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryRefInput {
    pub kind: RefKind,
    pub value: String,
}

/// Request payload for creating or updating an L2 memory via `TruthStore::remember`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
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
    /// (human-verified effective version or `pinned`) per §3.3.
    pub supersede_decision: Option<SupersedeDecision>,
    pub category: Category,
    pub stance: Stance,
    pub title: String,
    pub body: String,
    pub reason: String,
    pub quote: Option<String>,
    /// Optional unverified quote used solely for deduplication and idempotency fingerprinting when
    /// no `memory_evidence` row may be written (e.g. `write_only` mode, §3.5). Never persisted to
    /// `memory_evidence`, never verified, and never returned in responses.
    #[serde(default)]
    pub unverified_quote: Option<String>,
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
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", content = "detail", rename_all = "snake_case")]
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
/// `IdempotentReplay` (§3.3).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", content = "detail", rename_all = "snake_case")]
pub enum RememberOutcome {
    Written {
        state: RememberVersionState,
        source_state: Option<SourceState>,
        supersede_applied: bool,
        commit_seq: i64,
    },
    /// Same `(provider, native_session_id, project_id, idempotency_key)` with identical
    /// request content within 24h; describes the returned version's current status.
    IdempotentReplay(RememberVersionState),
    /// Same `idempotency_key` within 24h carrying different request content.
    /// Deliberately omits existing IDs so cross-context callers cannot probe them.
    IdempotencyMismatch,
    /// Active deduplication hit (matched version is currently `head` or `effective` on a
    /// non-archived, non-superseded memory); describes the returned version.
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
    /// Human direct write targeted a protected memory without supplying `supersede_decision`.
    SupersedeConfirmationRequired(SupersedeTargetSnapshot),
    /// Human direct write supplied `SupersedeDecision::Apply`, but the target's effective
    /// version changed since review.
    SupersedeTargetChanged(SupersedeTargetSnapshot),
    /// Human direct write attempted to apply a supersede on a target already superseded by another memory.
    SupersedeConflict(SupersedeTargetSnapshot),
    NotFound,
    ValidationFailed(ValidationFailure),
    /// Accepted in `write_only` agent access mode without revealing any memory ID, duplicate,
    /// conflict, or tombstone state (§3.5).
    Submitted,
}

/// Explicit human decision required when approving a version with a pending supersede (§3.3).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", content = "detail", rename_all = "snake_case")]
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
/// or conflicted (§3.3).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SupersedeTargetSnapshot {
    pub memory_id: MemoryId,
    pub head_version_id: VersionId,
    pub effective_version_id: Option<VersionId>,
    pub effective_basis: Option<EffectiveBasis>,
    pub is_pinned: bool,
    /// Non-`None` if the target has already been superseded by another memory.
    pub superseded_by: Option<MemoryId>,
}

/// Business outcomes of human `approve`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", content = "detail", rename_all = "snake_case")]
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
    /// Target's `effective_version_id` changed since review; zero writes.
    SupersedeTargetChanged(SupersedeTargetSnapshot),
    /// Target was already superseded by a third party (or scope/self conflict); carries current target state, zero writes.
    SupersedeConflict(SupersedeTargetSnapshot),
    NotFound,
    NotHead {
        head_version_id: VersionId,
    },
    ContentHashMismatch,
    /// Memory is currently pinned and caller attempted to switch to another version (§3.3).
    RejectedPinned,
    RejectedArchived,
    RejectedSuperseded,
    /// Matches a hard-deleted memory tombstone (`HMAC(memory_id)` or `HMAC(dedupe_hash)`, §3.10); zero writes.
    RejectedPurged,
    ValidationFailed(ValidationFailure),
}

/// Business outcomes of human `dismiss`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", content = "detail", rename_all = "snake_case")]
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
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", content = "detail", rename_all = "snake_case")]
pub enum BatchDismissOutcome {
    Completed {
        dismissed_count: usize,
        memory_ids: Vec<MemoryId>,
        superseded_memories: Vec<MemoryId>,
        commit_seq: Option<i64>,
    },
    ValidationFailed(ValidationFailure),
}

/// Business outcomes of human `revoke` (§3.3: daemon cannot revoke `human_approved`/`policy_override`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", content = "detail", rename_all = "snake_case")]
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

/// Expected state of an undecided supersede target observed by a human reviewer (§11.4).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExpectedSupersedeTarget {
    pub memory_id: MemoryId,
    pub head_version_id: VersionId,
    #[serde(default)]
    pub effective_version_id: Option<VersionId>,
}

/// Snapshot of a memory's state observed by a human reviewer, verified atomically inside the
/// write transaction before any mutation runs (§11.4).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExpectedMemoryState {
    pub head_version_id: VersionId,
    pub head_state: HeadState,
    #[serde(default)]
    pub effective_version_id: Option<VersionId>,
    #[serde(default)]
    pub archive_proposal_review_id: Option<ReviewId>,
    pub pinned: bool,
    pub archived: bool,
    #[serde(default)]
    pub superseded_by: Option<MemoryId>,
    #[serde(default)]
    pub supersede_target: Option<ExpectedSupersedeTarget>,
}

/// Request payload for `TruthStore::archive` (both Agent and Human).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArchiveRequest {
    pub memory_id: MemoryId,
    pub actor: WriteActor,
    pub expected_version: Option<VersionId>,
    pub reason: String,
}

/// Business outcomes of `archive`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", content = "detail", rename_all = "snake_case")]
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
    /// An open archive proposal already exists on this memory; zero writes (§3.3).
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
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", content = "detail", rename_all = "snake_case")]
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
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", content = "detail", rename_all = "snake_case")]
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
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", content = "detail", rename_all = "snake_case")]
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
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", content = "detail", rename_all = "snake_case")]
pub enum DismissArchiveOutcome {
    Dismissed {
        memory_id: MemoryId,
        commit_seq: i64,
    },
    NoPendingArchiveProposal,
    NotFound,
    ValidationFailed(ValidationFailure),
}

/// Persisted evidence state summary attached to a review queue item (§3.1).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingArchiveProposal {
    pub review_id: ReviewId,
    pub version_id: VersionId,
    pub reason: Option<String>,
    pub recorded_at: i64,
}

/// Filter options for `TruthStore::list_pending_reviews`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingReviewFilter {
    #[serde(default)]
    pub scope: Option<Scope>,
    #[serde(default)]
    pub project_id: Option<ProjectId>,
    #[serde(default)]
    pub provider: Option<String>,
    #[serde(default)]
    pub native_session_id: Option<String>,
    /// When true, include only pending items produced by background reflection (§11.2, §11.4).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub background_only: bool,
}

/// Snapshot of the currently effective version attached to a review queue item so
/// humans can inspect and re-approve a non-head effective version via public APIs alone (§3.3).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EffectiveVersionReviewInfo {
    pub version_id: VersionId,
    pub category: Category,
    pub stance: Stance,
    pub title: String,
    pub body: String,
    pub reason: String,
    pub recorded_at: i64,
    pub valid_from: Option<i64>,
    pub valid_to: Option<i64>,
    pub expires_at: Option<i64>,
    #[serde(with = "serde_ext::hex32")]
    pub content_hash: [u8; 32],
    pub evidence: Vec<EvidenceSummary>,
}

/// Single entry in the human review queue.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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
    #[serde(with = "serde_ext::hex32")]
    pub head_content_hash: [u8; 32],
    pub head_recorded_at: i64,
    pub head_valid_from: Option<i64>,
    pub head_valid_to: Option<i64>,
    pub head_expires_at: Option<i64>,
    pub head_supersedes_memory_id: Option<MemoryId>,
    #[serde(default)]
    pub head_provider: Option<String>,
    #[serde(default)]
    pub head_native_session_id: Option<String>,
    pub effective_version_id: Option<VersionId>,
    pub effective_basis: Option<EffectiveBasis>,
    pub effective_detail: Option<EffectiveVersionReviewInfo>,
    pub pinned_at: Option<i64>,
    pub needs_approval: bool,
    pub pending_archive_proposal: Option<PendingArchiveProposal>,
    pub pending_supersede: Option<SupersedeTargetSnapshot>,
    pub head_evidence: Vec<EvidenceSummary>,
    pub effective_evidence_stale: bool,
    /// True when produced by background reflection (`docs/REFLECT_PLAN.md` §10.6).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub background: bool,
}

/// Scope filter for querying `bootstrap` candidates from `store.db`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BootstrapQuery {
    /// When `Some`, includes both `global` and that project's memories.
    /// When `None`, includes only `global` memories.
    #[serde(default)]
    pub project_id: Option<ProjectId>,
}
