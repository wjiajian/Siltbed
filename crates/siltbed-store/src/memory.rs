//! L2 refined memory state machine (revised §3.3 & §3.9) with single-transaction
//! atomicity, mandatory redaction, strict identifier validation, scoped idempotency,
//! active-only deduplication, self-verifying evidence checks, and full audit trail.

use std::collections::BTreeSet;

use rusqlite::{Connection, OptionalExtension, Transaction, params};
use siltbed_core::api::human::HumanEditRequest;
use siltbed_core::hash::{
    ContentHashInput, DedupeHashInput, IdempotencyRequestInput, content_hash, dedupe_hash,
    idempotency_key_hash, idempotency_request_hash, tombstone_memory_dedupe_hmac,
    tombstone_memory_id_hmac,
};
use siltbed_core::ids::{MemoryId, ProjectId, ReviewId, VersionId};
use siltbed_core::model::{
    DomainError, EffectiveBasis, HANDOFF_DEFAULT_TTL_MS, HeadState, IDEMPOTENCY_TTL_MS, Lifecycle,
    MAX_QUOTE_BYTES, QuotedSpan, RefKind, Scope, SourceState, Stance, ValidInterval,
    is_valid_git_branch, is_valid_native_session_id, is_valid_provider, validate_memory_envelope,
    validate_no_nul, validate_reason_limit, validate_remember_limits,
};
use siltbed_core::quote::locate_quote;
use siltbed_core::redact::{REDACTOR_VERSION, RedactorConfig};
use siltbed_core::trust::{
    ArchivePolicyOutcome, BootstrapCandidate, BootstrapDecision, BootstrapEligibility,
    MemoryGuardState, PromotionDenialReason, TRUST_GATE_VERSION, WriteActor,
    evaluate_archive_policy, evaluate_bootstrap_eligibility,
};

use crate::evidence::{
    CandidateSearchResult, EVIDENCE_WINDOW_BEFORE_MS, QuoteOrigin, Reading, Testimony,
    examine_message, find_candidate_events, message_of_event,
};
use crate::ingest::is_session_tombstoned;
use crate::queries::load_open_archive_proposal;
use crate::truth::{TruthStore, load_tombstone_hmac_key, redact_text_with};
#[cfg(test)]
use crate::types::{
    ApplyEvidenceVerificationRequest, EvidenceMatchInput, RecheckEvidenceOutcome,
    SourceMismatchReason, VerifyEvidenceOutcome,
};
use crate::types::{
    ApproveOutcome, ArchiveOutcome, ArchiveRequest, BatchDismissOutcome, DismissArchiveOutcome,
    DismissOutcome, ExpectedMemoryState, ExpectedSupersedeTarget, MemoryRefInput, PinOutcome,
    RememberOutcome, RememberRequest, RememberVersionState, RestoreOutcome, RevokeOutcome,
    SupersedeDecision, SupersedeTargetSnapshot, UnpinOutcome, ValidationFailure,
};
use crate::{StoreError, parse_stored};

/// Maximum expired `idempotency_keys` rows pruned opportunistically per write (§3.3).
const IDEMPOTENCY_PRUNE_LIMIT: i64 = 100;

#[derive(Debug, Clone)]
pub(crate) struct SupersedeTargetInfo {
    pub id: String,
    pub scope: Scope,
    pub project_id: Option<String>,
    pub head_version_id: String,
    pub effective_version_id: Option<String>,
    pub effective_basis: Option<EffectiveBasis>,
    pub pinned_at: Option<i64>,
    pub superseded_by: Option<String>,
}

impl SupersedeTargetInfo {
    pub(crate) fn to_snapshot(&self) -> SupersedeTargetSnapshot {
        SupersedeTargetSnapshot {
            memory_id: MemoryId::from_raw(self.id.clone()),
            head_version_id: VersionId::from_raw(self.head_version_id.clone()),
            effective_version_id: self
                .effective_version_id
                .as_ref()
                .map(|v| VersionId::from_raw(v.clone())),
            effective_basis: self.effective_basis,
            is_pinned: self.pinned_at.is_some(),
            superseded_by: self
                .superseded_by
                .as_ref()
                .map(|s| MemoryId::from_raw(s.clone())),
        }
    }
}

/// Result of the single authoritative version supersede status calculation (§3.3).
#[derive(Debug, Clone)]
pub(crate) enum VersionSupersedeStatus {
    /// No supersede declared, or target memory no longer exists.
    None,
    /// Permanent historical `apply_supersede` audit record exists on this version.
    Applied,
    /// Permanent historical `decline_supersede` (actor=human) audit record exists.
    Declined,
    /// Unresolved pending supersede pointing to an existing target memory.
    Pending(SupersedeTargetInfo),
}

/// Single authoritative supersede-status evaluator shared by the trust gate,
/// `approve`, and `list_pending_reviews` (§3.3, M1-40/M1-41/M1-47).
///
/// Order (first match wins):
/// 1. No declaration -> `None`
/// 2. `apply_supersede` audit row -> `Applied`
/// 3. `decline_supersede` (`human`) audit row -> `Declined`
/// 4. Target memory does not exist -> `None`
/// 5. Otherwise -> `Pending(target)`
pub(crate) fn compute_version_supersede_status(
    conn: &Connection,
    memory_id: &str,
    version_id: &str,
    supersedes_memory_id: Option<&str>,
) -> Result<VersionSupersedeStatus, StoreError> {
    let Some(target_id) = supersedes_memory_id else {
        return Ok(VersionSupersedeStatus::None);
    };

    let applied: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM memory_reviews
             WHERE memory_id = ?1 AND version_id = ?2
               AND action = 'apply_supersede'
             LIMIT 1",
            params![memory_id, version_id],
            |r| r.get(0),
        )
        .optional()?;
    if applied.is_some() {
        return Ok(VersionSupersedeStatus::Applied);
    }

    let declined: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM memory_reviews
             WHERE memory_id = ?1 AND version_id = ?2
               AND action = 'decline_supersede' AND actor = 'human'
             LIMIT 1",
            params![memory_id, version_id],
            |r| r.get(0),
        )
        .optional()?;
    if declined.is_some() {
        return Ok(VersionSupersedeStatus::Declined);
    }

    let Some(target) = load_supersede_target_info(conn, target_id)? else {
        return Ok(VersionSupersedeStatus::None);
    };

    Ok(VersionSupersedeStatus::Pending(target))
}

/// Authoritative undecided supersede target for a memory's current head (§11.1, §11.4).
///
/// Only a `proposed` head can carry an undecided supersede declaration; dismissed or active heads
/// never expose or inherit a pending supersede.
pub(crate) fn load_active_pending_supersede(
    conn: &Connection,
    mem: &MemoryRow,
) -> Result<Option<SupersedeTargetSnapshot>, StoreError> {
    if mem.head_state != HeadState::Proposed {
        return Ok(None);
    }
    let Some(head_ver) = load_version(conn, &mem.head_version_id)? else {
        return Err(StoreError::CorruptData {
            context: "memories.head_version_id",
        });
    };
    match compute_version_supersede_status(
        conn,
        &mem.id,
        &head_ver.id,
        head_ver.supersedes_memory_id.as_deref(),
    )? {
        VersionSupersedeStatus::Pending(target) => Ok(Some(target.to_snapshot())),
        VersionSupersedeStatus::None
        | VersionSupersedeStatus::Applied
        | VersionSupersedeStatus::Declined => Ok(None),
    }
}

/// Single shared pre-write state guard for all single-memory mutations (§11.4).
///
/// Runs inside the caller's `IMMEDIATE` write transaction before any write or business mutation.
/// Returns `Ok(())` when `expected` is `None` (preserving CLI/Agent compatibility), or
/// `Err(StoreError::MemoryChanged)` with zero writes if any field differs or the memory vanished.
fn check_expected_memory_state(
    tx: &Transaction<'_>,
    memory_id: &str,
    expected: Option<&ExpectedMemoryState>,
) -> Result<(), StoreError> {
    let Some(expected) = expected else {
        return Ok(());
    };
    let Some(mem) = load_memory(tx, memory_id)? else {
        return Err(StoreError::MemoryChanged);
    };

    let archive_proposal_review_id = if mem.archived_at.is_some() {
        None
    } else {
        load_open_archive_proposal(tx, &mem.id)?.map(|p| p.review_id)
    };
    let supersede_target =
        load_active_pending_supersede(tx, &mem)?.map(|t| ExpectedSupersedeTarget {
            memory_id: t.memory_id,
            head_version_id: t.head_version_id,
            effective_version_id: t.effective_version_id,
        });

    let actual = ExpectedMemoryState {
        head_version_id: VersionId::from_raw(mem.head_version_id),
        head_state: mem.head_state,
        effective_version_id: mem.effective_version_id.map(VersionId::from_raw),
        archive_proposal_review_id,
        pinned: mem.pinned_at.is_some(),
        archived: mem.archived_at.is_some(),
        superseded_by: mem.superseded_by.map(MemoryId::from_raw),
        supersede_target,
    };

    if actual != *expected {
        return Err(StoreError::MemoryChanged);
    }
    Ok(())
}

fn load_supersede_target_info(
    conn: &Connection,
    target_id: &str,
) -> Result<Option<SupersedeTargetInfo>, StoreError> {
    let raw = conn
        .query_row(
            "SELECT id, scope, project_id, head_version_id,
                    effective_version_id, effective_basis, pinned_at, superseded_by
             FROM memories
             WHERE id = ?1",
            params![target_id],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Option<String>>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, Option<String>>(4)?,
                    r.get::<_, Option<String>>(5)?,
                    r.get::<_, Option<i64>>(6)?,
                    r.get::<_, Option<String>>(7)?,
                ))
            },
        )
        .optional()?;

    let Some((
        id,
        scope_s,
        project_id,
        head_version_id,
        effective_version_id,
        effective_basis_s,
        pinned_at,
        superseded_by,
    )) = raw
    else {
        return Ok(None);
    };

    let scope = parse_stored::<Scope>(&scope_s, "memories.scope")?;
    let effective_basis = effective_basis_s
        .as_deref()
        .map(|s| parse_stored::<EffectiveBasis>(s, "memories.effective_basis"))
        .transpose()?;

    Ok(Some(SupersedeTargetInfo {
        id,
        scope,
        project_id,
        head_version_id,
        effective_version_id,
        effective_basis,
        pinned_at,
        superseded_by,
    }))
}

#[derive(Debug, Clone)]
pub(crate) struct MemoryRow {
    pub(crate) id: String,
    pub(crate) scope: Scope,
    pub(crate) project_id: Option<String>,
    pub(crate) lifecycle: Lifecycle,
    pub(crate) topic_key: Option<String>,
    pub(crate) head_version_id: String,
    pub(crate) head_state: HeadState,
    pub(crate) effective_version_id: Option<String>,
    pub(crate) effective_basis: Option<EffectiveBasis>,
    pub(crate) superseded_by: Option<String>,
    pub(crate) pinned_at: Option<i64>,
    pub(crate) archived_at: Option<i64>,
}

impl MemoryRow {
    fn version_state(&self, version_id: String) -> RememberVersionState {
        RememberVersionState {
            memory_id: MemoryId::from_raw(self.id.clone()),
            is_head: self.head_version_id == version_id,
            head_state: self.head_state,
            is_effective: self.effective_version_id.as_deref() == Some(version_id.as_str()),
            effective_version_id: self
                .effective_version_id
                .as_ref()
                .map(|v| VersionId::from_raw(v.clone())),
            effective_basis: self.effective_basis,
            version_id: VersionId::from_raw(version_id),
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct VersionRow {
    pub(crate) id: String,
    pub(crate) memory_id: String,
    pub(crate) supersedes_memory_id: Option<String>,
    pub(crate) origin_project_id: Option<String>,
    pub(crate) stance: Stance,
    pub(crate) body: String,
    pub(crate) provider: Option<String>,
    pub(crate) native_session_id: Option<String>,
    pub(crate) recorded_at: i64,
    /// Anchor timestamp from `reflect_outputs.anchor_at` when produced by background reflection (§10.1, §10.2).
    pub(crate) reflect_anchor_at: Option<i64>,
    pub(crate) content_hash: [u8; 32],
}

impl VersionRow {
    pub(crate) const fn is_background_reflection(&self) -> bool {
        self.reflect_anchor_at.is_some()
    }

    pub(crate) fn quote_origin<'a>(&'a self, mem: &'a MemoryRow) -> QuoteOrigin<'a> {
        QuoteOrigin {
            scope: mem.scope,
            project_id: mem.project_id.as_deref(),
            origin_project_id: self.origin_project_id.as_deref(),
            provider: self.provider.as_deref(),
            native_session_id: self.native_session_id.as_deref(),
            recorded_at: self.reflect_anchor_at.unwrap_or(self.recorded_at),
        }
    }
}

#[derive(Debug, Clone)]
struct EvidenceRow {
    quote: Option<String>,
    event_id: Option<String>,
    source_state: SourceState,
    evidence_stamp: Option<Vec<u8>>,
    stale_reviewed_at: Option<i64>,
}

pub(crate) struct RedactedRemember {
    pub(crate) title: String,
    pub(crate) body: String,
    pub(crate) reason: String,
    pub(crate) quote: Option<String>,
    pub(crate) unverified_quote: Option<String>,
    pub(crate) refs: Vec<(RefKind, String)>,
    pub(crate) sanitized_git_branch: Option<String>,
    pub(crate) effective_expires_at: Option<i64>,
    pub(crate) effective_origin_project_id: Option<ProjectId>,
}

impl RedactedRemember {
    /// Quote used for deduplication and idempotency fingerprinting (`quote` takes precedence over
    /// `unverified_quote` so existing memories' hashes never change, §3.5).
    fn quote_for_hashing(&self) -> Option<&str> {
        self.quote.as_deref().or(self.unverified_quote.as_deref())
    }
}

enum TargetPlan {
    Create {
        dedupe: [u8; 32],
    },
    Update {
        existing: Box<MemoryRow>,
        base_version_id: VersionId,
        dedupe: [u8; 32],
    },
    EarlyReturn(RememberOutcome),
}

enum SupersedePlan {
    ApplyImmediate(String),
    DeclineImmediate,
    Pending,
}

struct RememberCommitArgs<'a> {
    req: &'a RememberRequest,
    redacted: &'a RedactedRemember,
    target_existing: Option<&'a MemoryRow>,
    base_version_id: Option<&'a str>,
    content_hash: &'a [u8; 32],
    dedupe_hash: &'a [u8; 32],
    supersede_target: Option<SupersedePlan>,
    key_scope: (&'a str, &'a str, &'a str),
    idempotency_hashes: Option<([u8; 32], [u8; 32])>,
    now_ms: i64,
}

pub(crate) struct ReviewInsert<'a> {
    pub(crate) memory_id: &'a str,
    pub(crate) version_id: &'a str,
    pub(crate) action: &'a str,
    pub(crate) actor: &'a str,
    pub(crate) content_hash: &'a [u8; 32],
    pub(crate) reason: Option<&'a str>,
    pub(crate) recorded_at: i64,
}

#[cfg(test)]
struct MatchedEvidenceCtx<'a> {
    mem: &'a MemoryRow,
    ver: &'a VersionRow,
    ev_row: &'a EvidenceRow,
    ord: i64,
    event_id: &'a str,
    now_ms: i64,
}

impl TruthStore {
    /// Create or update an L2 memory following the revised §3.3 state machine.
    pub fn remember(
        &mut self,
        req: &RememberRequest,
        now_ms: i64,
    ) -> Result<RememberOutcome, StoreError> {
        let redacted = match validate_and_redact_remember(self.redactor_override(), req, now_ms)? {
            Ok(r) => r,
            Err(failure) => return Ok(RememberOutcome::ValidationFailed(failure)),
        };
        let tx = self.write_tx()?;
        let outcome = remember_in_tx(&tx, req, &redacted, now_ms)?;
        if matches!(outcome, RememberOutcome::Written { .. }) {
            tx.commit()?;
        }
        Ok(outcome)
    }

    /// Edit an existing memory by creating a new `WriteActor::Human` version through the
    /// canonical `remember` state machine in a single atomic transaction (§11.1).
    ///
    /// Preserves scope, project, lifecycle, topic key, and origin project; copies `refs` and
    /// validity window from `expected_version`; omits `quote`, `provider`, and session; and
    /// carries forward any unresolved pending supersede on the current head version.
    ///
    /// When the head is a dismissed update, `expected_version` may also name the effective
    /// version: that is what the person sees and edits, so its refs and validity are copied and
    /// nothing from the dismissed version leaks into the result.
    #[allow(clippy::too_many_lines)]
    pub fn edit_memory(
        &mut self,
        req: &HumanEditRequest,
        now_ms: i64,
    ) -> Result<RememberOutcome, StoreError> {
        let redactor_override = self.redactor_override();
        let tx = self.write_tx()?;
        check_expected_memory_state(&tx, req.memory_id.as_str(), req.expected_state.as_ref())?;

        let (rem_req, require_supersede_decision) = match load_memory(&tx, req.memory_id.as_str())?
        {
            None => (
                RememberRequest {
                    actor: WriteActor::Human,
                    scope: Scope::Global,
                    project_id: None,
                    origin_project_id: None,
                    lifecycle: Lifecycle::Durable,
                    topic_key: None,
                    memory_id: Some(req.memory_id.clone()),
                    expected_version: Some(req.expected_version.clone()),
                    supersedes_memory_id: None,
                    supersede_decision: req.supersede_decision.clone(),
                    category: req.category,
                    stance: req.stance,
                    title: req.title.clone(),
                    body: req.body.clone(),
                    reason: req.reason.clone(),
                    quote: None,
                    unverified_quote: None,
                    refs: Vec::new(),
                    provider: None,
                    native_session_id: None,
                    git_branch: None,
                    confidence: 1.0,
                    valid_from: None,
                    valid_to: None,
                    expires_at: None,
                    idempotency_key: None,
                    allow_global_policy_override: false,
                },
                false,
            ),
            Some(mem) => {
                let Some(head_ver) = load_version(&tx, &mem.head_version_id)? else {
                    return Err(StoreError::CorruptData {
                        context: "memories.head_version_id",
                    });
                };

                let edits_effective_behind_dismissed_head = mem.head_state == HeadState::Dismissed
                    && mem.effective_version_id.as_deref() == Some(req.expected_version.as_str());
                let expected_head = if edits_effective_behind_dismissed_head {
                    VersionId::from_raw(mem.head_version_id.clone())
                } else {
                    req.expected_version.clone()
                };

                let base_row =
                    load_version_edit_metadata(&tx, &mem.id, req.expected_version.as_str())?;
                let (origin_project_id, valid_from, valid_to, expires_at, refs) =
                    if let Some(base) = base_row {
                        let refs = load_version_ref_inputs(&tx, req.expected_version.as_str())?;
                        (
                            base.origin_project_id,
                            base.valid_from,
                            base.valid_to,
                            base.expires_at,
                            refs,
                        )
                    } else {
                        let head_meta = load_version_edit_metadata(&tx, &mem.id, &head_ver.id)?
                            .ok_or(StoreError::CorruptData {
                                context: "memories.head_version_id",
                            })?;
                        (
                            head_meta.origin_project_id,
                            None,
                            None,
                            head_meta.expires_at,
                            Vec::new(),
                        )
                    };

                // §11.1: a dismissed head's supersede declaration is discarded with the dismissal
                // and must never be inherited when editing.
                let pending_supersede_id =
                    load_active_pending_supersede(&tx, &mem)?.map(|target| target.memory_id);
                let require_decision = pending_supersede_id.is_some();

                (
                    RememberRequest {
                        actor: WriteActor::Human,
                        scope: mem.scope,
                        project_id: mem.project_id.as_deref().map(ProjectId::from_raw),
                        origin_project_id: origin_project_id.map(ProjectId::from_raw),
                        lifecycle: mem.lifecycle,
                        topic_key: mem.topic_key.clone(),
                        memory_id: Some(req.memory_id.clone()),
                        expected_version: Some(expected_head),
                        supersedes_memory_id: pending_supersede_id,
                        supersede_decision: req.supersede_decision.clone(),
                        category: req.category,
                        stance: req.stance,
                        title: req.title.clone(),
                        body: req.body.clone(),
                        reason: req.reason.clone(),
                        quote: None,
                        unverified_quote: None,
                        refs,
                        provider: None,
                        native_session_id: None,
                        git_branch: None,
                        confidence: 1.0,
                        valid_from,
                        valid_to,
                        expires_at,
                        idempotency_key: None,
                        allow_global_policy_override: false,
                    },
                    require_decision,
                )
            }
        };

        let redacted = match validate_and_redact_remember(redactor_override, &rem_req, now_ms)? {
            Ok(r) => r,
            Err(failure) => return Ok(RememberOutcome::ValidationFailed(failure)),
        };

        let outcome =
            remember_in_tx_inner(&tx, &rem_req, &redacted, now_ms, require_supersede_decision)?;
        if matches!(outcome, RememberOutcome::Written { .. }) {
            tx.commit()?;
        }
        Ok(outcome)
    }

    /// Apply a candidate L1 evidence match result to a `memory_evidence` row (§3.9).
    ///
    /// Kept store-internal (`#[cfg(test)] pub(crate)`) because candidate uniqueness must be
    /// decided by the store itself; exposing this publicly would let callers bypass uniqueness
    /// checks. Production verification drives the same commit helpers through
    /// [`TruthStore::verify_written_version`], [`TruthStore::verify_changed_events`], and
    /// [`TruthStore::sweep_evidence`].
    #[cfg(test)]
    pub(crate) fn apply_evidence_verification(
        &mut self,
        req: &ApplyEvidenceVerificationRequest,
        now_ms: i64,
    ) -> Result<VerifyEvidenceOutcome, StoreError> {
        let tx = self.write_tx()?;

        let Some(ev_row) = load_evidence_row(&tx, req.version_id.as_str(), req.ord)? else {
            return Ok(VerifyEvidenceOutcome::NotFound);
        };
        if ev_row.source_state == SourceState::Purged {
            return Ok(VerifyEvidenceOutcome::EvidencePurged);
        }

        let Some(ver) = load_version(&tx, req.version_id.as_str())? else {
            return Ok(VerifyEvidenceOutcome::NotFound);
        };
        let Some(mem) = load_memory(&tx, &ver.memory_id)? else {
            return Ok(VerifyEvidenceOutcome::NotFound);
        };

        let is_effective = mem.effective_version_id.as_deref() == Some(ver.id.as_str());
        let is_effective_verbatim =
            is_effective && mem.effective_basis == Some(EffectiveBasis::HumanVerbatim);

        // §3.9: inspect live binding FIRST regardless of caller's candidate/outcome.
        let binding = classify_current_binding(&tx, &mem, &ver, &ev_row, is_effective_verbatim)?;
        match binding {
            CurrentBindingStatus::StillValid => {
                return Ok(VerifyEvidenceOutcome::AlreadyMatchedValid {
                    memory_id: MemoryId::from_raw(mem.id),
                    version_id: req.version_id.clone(),
                });
            }
            CurrentBindingStatus::StillValidNeedsRepoint { preferred_event_id } => {
                commit_repoint_event_id_tx(
                    tx,
                    &mem.id,
                    &ver.id,
                    req.ord,
                    &preferred_event_id,
                    now_ms,
                )?;
                return Ok(VerifyEvidenceOutcome::AlreadyMatchedValid {
                    memory_id: MemoryId::from_raw(mem.id),
                    version_id: req.version_id.clone(),
                });
            }
            CurrentBindingStatus::StampChangedStillValid { verdict } => {
                return commit_verify_stamp_refresh_tx(
                    tx,
                    &mem,
                    &ver,
                    req.ord,
                    verdict,
                    is_effective_verbatim,
                    now_ms,
                );
            }
            CurrentBindingStatus::Invalidated { .. }
            | CurrentBindingStatus::NeverBound
            | CurrentBindingStatus::AlreadyInvalidated => {}
        }

        match &req.outcome {
            EvidenceMatchInput::Ambiguous => Ok(apply_non_match_evidence_tx(
                tx,
                &mem,
                &ver,
                &ev_row,
                req.ord,
                SourceState::Ambiguous,
                now_ms,
            )?
            .detail),
            EvidenceMatchInput::Unmatched => Ok(apply_non_match_evidence_tx(
                tx,
                &mem,
                &ver,
                &ev_row,
                req.ord,
                SourceState::Unmatched,
                now_ms,
            )?
            .detail),
            EvidenceMatchInput::Matched { event_id } => apply_matched_evidence_tx(
                tx,
                &MatchedEvidenceCtx {
                    mem: &mem,
                    ver: &ver,
                    ev_row: &ev_row,
                    ord: req.ord,
                    event_id: event_id.as_str(),
                    now_ms,
                },
                matches!(binding, CurrentBindingStatus::Invalidated { .. }),
            ),
        }
    }

    /// Re-check the current L1 binding of a `memory_evidence` row inside an `IMMEDIATE`
    /// write transaction (§3.9).
    ///
    /// Kept store-internal (`#[cfg(test)] pub(crate)`) so external callers only drive
    /// verification through the three automatic entry points that enforce round boundaries
    /// and candidate uniqueness.
    #[cfg(test)]
    pub(crate) fn recheck_evidence(
        &mut self,
        version_id: &VersionId,
        ord: i64,
        now_ms: i64,
    ) -> Result<RecheckEvidenceOutcome, StoreError> {
        let tx = self.write_tx()?;
        let Some(ev_row) = load_evidence_row(&tx, version_id.as_str(), ord)? else {
            return Ok(RecheckEvidenceOutcome::NotFound);
        };
        if ev_row.source_state == SourceState::Purged {
            return Ok(RecheckEvidenceOutcome::EvidencePurged);
        }

        let Some(ver) = load_version(&tx, version_id.as_str())? else {
            return Ok(RecheckEvidenceOutcome::NotFound);
        };
        let Some(mem) = load_memory(&tx, &ver.memory_id)? else {
            return Ok(RecheckEvidenceOutcome::NotFound);
        };

        let is_effective = mem.effective_version_id.as_deref() == Some(ver.id.as_str());
        let is_effective_verbatim =
            is_effective && mem.effective_basis == Some(EffectiveBasis::HumanVerbatim);
        let is_effective_approved =
            is_effective && mem.effective_basis == Some(EffectiveBasis::HumanApproved);

        match classify_current_binding(&tx, &mem, &ver, &ev_row, is_effective_verbatim)? {
            CurrentBindingStatus::StillValid => Ok(RecheckEvidenceOutcome::StillValid {
                memory_id: MemoryId::from_raw(mem.id),
                version_id: version_id.clone(),
            }),
            CurrentBindingStatus::StillValidNeedsRepoint { preferred_event_id } => {
                commit_repoint_event_id_tx(tx, &mem.id, &ver.id, ord, &preferred_event_id, now_ms)?;
                Ok(RecheckEvidenceOutcome::StillValid {
                    memory_id: MemoryId::from_raw(mem.id),
                    version_id: version_id.clone(),
                })
            }
            CurrentBindingStatus::NeverBound | CurrentBindingStatus::AlreadyInvalidated => {
                Ok(RecheckEvidenceOutcome::NoChange {
                    memory_id: MemoryId::from_raw(mem.id),
                    version_id: version_id.clone(),
                    source_state: ev_row.source_state,
                })
            }
            CurrentBindingStatus::StampChangedStillValid { verdict } => {
                Ok(commit_recheck_refresh_tx(
                    tx,
                    &RecheckRefreshArgs {
                        mem: &mem,
                        ver: &ver,
                        ord,
                        verdict: &verdict,
                        is_effective,
                        now_ms,
                    },
                )?
                .detail)
            }
            CurrentBindingStatus::Invalidated { denial_reasons, .. } => {
                Ok(commit_recheck_invalidation_tx(
                    tx,
                    &RecheckInvalidationArgs {
                        mem: &mem,
                        ver: &ver,
                        ord,
                        denial_reasons: &denial_reasons,
                        is_effective_verbatim,
                        is_effective_approved,
                        now_ms,
                    },
                )?
                .detail)
            }
        }
    }

    /// Human `approve(version, content_hash, supersede_decision)` per revised §3.3.
    ///
    /// - When a pending supersede exists, requires explicit [`SupersedeDecision::Apply`]
    ///   (bound to the reviewer's observed target `effective_version_id`) or [`SupersedeDecision::Decline`].
    /// - Re-approving a `human_approved` version with `stale` evidence marks that evidence reviewed.
    pub fn approve(
        &mut self,
        memory_id: &MemoryId,
        version_id: &VersionId,
        expected_content_hash: &[u8; 32],
        supersede_decision: Option<&SupersedeDecision>,
        reason: Option<&str>,
        now_ms: i64,
    ) -> Result<ApproveOutcome, StoreError> {
        self.approve_with_expected_state(
            memory_id,
            version_id,
            expected_content_hash,
            supersede_decision,
            reason,
            None,
            now_ms,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn approve_with_expected_state(
        &mut self,
        memory_id: &MemoryId,
        version_id: &VersionId,
        expected_content_hash: &[u8; 32],
        supersede_decision: Option<&SupersedeDecision>,
        reason: Option<&str>,
        expected_state: Option<&ExpectedMemoryState>,
        now_ms: i64,
    ) -> Result<ApproveOutcome, StoreError> {
        let redacted_reason = match self.validate_and_redact_optional_reason(reason)? {
            Ok(r) => r,
            Err(failure) => return Ok(ApproveOutcome::ValidationFailed(failure)),
        };

        let tx = self.write_tx()?;
        check_expected_memory_state(&tx, memory_id.as_str(), expected_state)?;
        let Some(mem) = load_memory(&tx, memory_id.as_str())? else {
            return Ok(ApproveOutcome::NotFound);
        };
        let Some(ver) = load_version(&tx, version_id.as_str())? else {
            return Ok(ApproveOutcome::NotFound);
        };
        if ver.memory_id != mem.id {
            return Ok(ApproveOutcome::NotFound);
        }
        if mem.archived_at.is_some() {
            return Ok(ApproveOutcome::RejectedArchived);
        }
        if mem.superseded_by.is_some() {
            return Ok(ApproveOutcome::RejectedSuperseded);
        }

        let is_current_effective = mem.effective_version_id.as_deref() == Some(ver.id.as_str());
        if mem.head_version_id != ver.id {
            // §3.3 / M1-32: approving the currently effective (non-head) version acts solely
            // as review confirmation: upgrades basis to `human_approved`, marks stale evidence
            // reviewed, and leaves `head` / supersedes untouched. Allowed even while `pinned`.
            if is_current_effective {
                if &ver.content_hash != expected_content_hash {
                    return Ok(ApproveOutcome::ContentHashMismatch);
                }
                return approve_non_head_effective_tx(
                    tx,
                    &mem,
                    &ver,
                    redacted_reason.as_deref(),
                    now_ms,
                );
            }
            return Ok(ApproveOutcome::NotHead {
                head_version_id: VersionId::from_raw(mem.head_version_id),
            });
        }
        // §3.3 / M1-39: while pinned, switching `effective` to any other version requires unpin
        // first (zero writes). Re-approving the currently effective version itself is allowed.
        if mem.pinned_at.is_some() && !is_current_effective {
            return Ok(ApproveOutcome::RejectedPinned);
        }
        if &ver.content_hash != expected_content_hash {
            return Ok(ApproveOutcome::ContentHashMismatch);
        }

        let (newly_superseded, supersede_declined) =
            match resolve_approve_supersede(&tx, &mem, &ver, supersede_decision)? {
                Ok(res) => res,
                Err(early_outcome) => return Ok(early_outcome),
            };

        commit_head_approval_tx(
            tx,
            &mem,
            &ver,
            newly_superseded,
            supersede_declined,
            redacted_reason.as_deref(),
            now_ms,
        )
    }

    /// Human `dismiss(version)` per §3.3.
    pub fn dismiss(
        &mut self,
        memory_id: &MemoryId,
        version_id: &VersionId,
        reason: Option<&str>,
        now_ms: i64,
    ) -> Result<DismissOutcome, StoreError> {
        self.dismiss_with_expected_state(memory_id, version_id, reason, None, now_ms)
    }

    pub fn dismiss_with_expected_state(
        &mut self,
        memory_id: &MemoryId,
        version_id: &VersionId,
        reason: Option<&str>,
        expected_state: Option<&ExpectedMemoryState>,
        now_ms: i64,
    ) -> Result<DismissOutcome, StoreError> {
        let redacted_reason = match self.validate_and_redact_optional_reason(reason)? {
            Ok(r) => r,
            Err(failure) => return Ok(DismissOutcome::ValidationFailed(failure)),
        };

        let tx = self.write_tx()?;
        check_expected_memory_state(&tx, memory_id.as_str(), expected_state)?;
        let Some(mem) = load_memory(&tx, memory_id.as_str())? else {
            return Ok(DismissOutcome::NotFound);
        };
        let Some(ver) = load_version(&tx, version_id.as_str())? else {
            return Ok(DismissOutcome::NotFound);
        };
        if ver.memory_id != mem.id {
            return Ok(DismissOutcome::NotFound);
        }
        if mem.head_version_id != ver.id {
            return Ok(DismissOutcome::NotHead {
                head_version_id: VersionId::from_raw(mem.head_version_id),
            });
        }
        if mem.head_state != HeadState::Proposed {
            return Ok(DismissOutcome::NotProposed {
                head_state: mem.head_state,
            });
        }

        tx.execute(
            "UPDATE memories SET head_state = 'dismissed' WHERE id = ?1",
            params![mem.id],
        )?;
        insert_review(
            &tx,
            &ReviewInsert {
                memory_id: &mem.id,
                version_id: &ver.id,
                action: "dismiss",
                actor: "human",
                content_hash: &ver.content_hash,
                reason: redacted_reason.as_deref(),
                recorded_at: now_ms,
            },
        )?;
        let superseded_memories = list_superseded_by(&tx, &mem.id)?;
        let commit_seq = append_change_log(&tx, "memory", &mem.id, "upsert")?;
        tx.commit()?;

        Ok(DismissOutcome::Dismissed {
            memory_id: memory_id.clone(),
            version_id: version_id.clone(),
            superseded_memories,
            commit_seq,
        })
    }

    /// Human batch `dismiss` of all `proposed` heads originating from `(provider, native_session_id)`.
    pub fn dismiss_by_session(
        &mut self,
        provider: &str,
        native_session_id: &str,
        reason: Option<&str>,
        now_ms: i64,
    ) -> Result<BatchDismissOutcome, StoreError> {
        if let Err(err) = validate_no_nul("provider", provider)
            .and_then(|()| validate_no_nul("native_session_id", native_session_id))
        {
            return Ok(BatchDismissOutcome::ValidationFailed(
                ValidationFailure::Domain(err),
            ));
        }
        let redacted_reason = match self.validate_and_redact_optional_reason(reason)? {
            Ok(r) => r,
            Err(failure) => return Ok(BatchDismissOutcome::ValidationFailed(failure)),
        };

        let tx = self.write_tx()?;
        // §3.3: dismiss ALL `proposed` heads produced by this session, including on archived
        // or superseded memories so stale proposals do not resurface after `restore`.
        let targets: Vec<(String, String, [u8; 32])> = {
            let mut stmt = tx.prepare(
                "SELECT m.id, m.head_version_id, mv.content_hash
                 FROM memory_versions mv
                 JOIN memories m ON m.id = mv.memory_id AND m.head_version_id = mv.id
                 WHERE mv.provider = ?1
                   AND mv.native_session_id = ?2
                   AND m.head_state = 'proposed'
                 ORDER BY m.id ASC",
            )?;
            let rows = stmt.query_map(params![provider, native_session_id], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Vec<u8>>(2)?,
                ))
            })?;
            let mut out = Vec::new();
            for row in rows {
                let (mid, vid, blob) = row?;
                let hash = blob_to_hash32(&blob, "memory_versions.content_hash")?;
                out.push((mid, vid, hash));
            }
            out
        };

        if targets.is_empty() {
            return Ok(BatchDismissOutcome::Completed {
                dismissed_count: 0,
                memory_ids: Vec::new(),
                superseded_memories: Vec::new(),
                commit_seq: None,
            });
        }

        let mut memory_ids = Vec::with_capacity(targets.len());
        let mut superseded_set: BTreeSet<String> = BTreeSet::new();
        let mut last_seq = None;
        for (mid, vid, c_hash) in targets {
            tx.execute(
                "UPDATE memories SET head_state = 'dismissed' WHERE id = ?1",
                params![mid],
            )?;
            insert_review(
                &tx,
                &ReviewInsert {
                    memory_id: &mid,
                    version_id: &vid,
                    action: "dismiss",
                    actor: "human",
                    content_hash: &c_hash,
                    reason: redacted_reason.as_deref(),
                    recorded_at: now_ms,
                },
            )?;
            for sid in list_superseded_by(&tx, &mid)? {
                superseded_set.insert(sid.as_str().to_string());
            }
            last_seq = Some(append_change_log(&tx, "memory", &mid, "upsert")?);
            memory_ids.push(MemoryId::from_raw(mid));
        }

        tx.commit()?;
        Ok(BatchDismissOutcome::Completed {
            dismissed_count: memory_ids.len(),
            memory_ids,
            superseded_memories: superseded_set.into_iter().map(MemoryId::from_raw).collect(),
            commit_seq: last_seq,
        })
    }

    /// Human `revoke` of a memory's current `effective` version (§3.3, M1-09).
    ///
    /// Permanently prevents the revoked version from auto-promoting again via `human_verbatim`
    /// (enforced via the `memory_reviews` `revoke/human` audit record). Daemon revocation of
    /// `human_approved` or `policy_override` is deliberately not exposed.
    pub fn revoke(
        &mut self,
        memory_id: &MemoryId,
        reason: Option<&str>,
        now_ms: i64,
    ) -> Result<RevokeOutcome, StoreError> {
        self.revoke_with_expected_state(memory_id, reason, None, now_ms)
    }

    pub fn revoke_with_expected_state(
        &mut self,
        memory_id: &MemoryId,
        reason: Option<&str>,
        expected_state: Option<&ExpectedMemoryState>,
        now_ms: i64,
    ) -> Result<RevokeOutcome, StoreError> {
        let redacted_reason = match self.validate_and_redact_optional_reason(reason)? {
            Ok(r) => r,
            Err(failure) => return Ok(RevokeOutcome::ValidationFailed(failure)),
        };

        let tx = self.write_tx()?;
        check_expected_memory_state(&tx, memory_id.as_str(), expected_state)?;
        let Some(mem) = load_memory(&tx, memory_id.as_str())? else {
            return Ok(RevokeOutcome::NotFound);
        };
        let Some(eff_vid) = mem.effective_version_id.as_deref() else {
            return Ok(RevokeOutcome::NoEffectiveVersion);
        };
        let Some(eff_ver) = load_version(&tx, eff_vid)? else {
            return Err(StoreError::CorruptData {
                context: "memories.effective_version_id",
            });
        };

        let new_head_state = revoke_effective_in_tx(
            &tx,
            &mem,
            &eff_ver,
            "human",
            redacted_reason.as_deref(),
            now_ms,
        )?;
        let superseded_memories = list_superseded_by(&tx, &mem.id)?;
        let commit_seq = append_change_log(&tx, "memory", &mem.id, "upsert")?;
        tx.commit()?;

        Ok(RevokeOutcome::Revoked {
            memory_id: memory_id.clone(),
            revoked_version_id: VersionId::from_raw(eff_ver.id),
            new_head_state,
            superseded_memories,
            commit_seq,
        })
    }

    /// Archive (or propose archiving) a memory per `evaluate_archive_policy` (§3.3).
    pub fn archive(
        &mut self,
        req: &ArchiveRequest,
        now_ms: i64,
    ) -> Result<ArchiveOutcome, StoreError> {
        self.archive_with_expected_state(req, None, now_ms)
    }

    /// Archive (or propose archiving) a memory with an optional atomic `expected_state` guard (§11.4).
    pub fn archive_with_expected_state(
        &mut self,
        req: &ArchiveRequest,
        expected_state: Option<&ExpectedMemoryState>,
        now_ms: i64,
    ) -> Result<ArchiveOutcome, StoreError> {
        if let Err(err) = validate_reason_limit(&req.reason) {
            return Ok(ArchiveOutcome::ValidationFailed(ValidationFailure::Domain(
                err,
            )));
        }
        let redacted_reason = self.redact_text(&req.reason)?.text;

        let tx = self.write_tx()?;
        check_expected_memory_state(&tx, req.memory_id.as_str(), expected_state)?;
        let Some(mem) = load_memory(&tx, req.memory_id.as_str())? else {
            return Ok(ArchiveOutcome::NotFound);
        };
        if req.actor == WriteActor::Agent
            && crate::reflect::is_memory_hidden_from_agent(
                &tx,
                &mem.id,
                mem.effective_version_id.as_deref(),
            )?
        {
            return Ok(ArchiveOutcome::NotFound);
        }
        if mem.archived_at.is_some() {
            return Ok(ArchiveOutcome::AlreadyArchived);
        }

        match (req.actor, req.expected_version.as_ref()) {
            (WriteActor::Agent, None) => {
                return Ok(ArchiveOutcome::VersionRequired {
                    head_version_id: VersionId::from_raw(mem.head_version_id),
                });
            }
            (_, Some(ev)) if ev.as_str() != mem.head_version_id => {
                return Ok(ArchiveOutcome::VersionConflict {
                    head_version_id: VersionId::from_raw(mem.head_version_id),
                });
            }
            _ => {}
        }

        // §3.3 / M1-44: open-proposal check runs BEFORE archive policy evaluation so a
        // subsequent revoke cannot turn a duplicate Agent proposal into a direct archive.
        if req.actor == WriteActor::Agent && has_open_archive_proposal(&tx, &mem.id)? {
            return Ok(ArchiveOutcome::AlreadyProposed);
        }

        let Some(head_ver) = load_version(&tx, &mem.head_version_id)? else {
            return Err(StoreError::CorruptData {
                context: "memories.head_version_id",
            });
        };

        let has_human_effective = mem
            .effective_basis
            .is_some_and(EffectiveBasis::is_human_verified);
        let policy =
            evaluate_archive_policy(req.actor, mem.pinned_at.is_some(), has_human_effective);

        match policy {
            ArchivePolicyOutcome::RejectedPinned => Ok(ArchiveOutcome::RejectedPinned),
            ArchivePolicyOutcome::ProposeArchiveOnly => {
                insert_review(
                    &tx,
                    &ReviewInsert {
                        memory_id: &mem.id,
                        version_id: &head_ver.id,
                        action: "propose_archive",
                        actor: "agent",
                        content_hash: &head_ver.content_hash,
                        reason: Some(&redacted_reason),
                        recorded_at: now_ms,
                    },
                )?;
                let commit_seq = append_change_log(&tx, "memory", &mem.id, "upsert")?;
                tx.commit()?;
                Ok(ArchiveOutcome::ProposedArchive {
                    memory_id: req.memory_id.clone(),
                    version_id: VersionId::from_raw(head_ver.id),
                    commit_seq,
                })
            }
            ArchivePolicyOutcome::ApplyArchive => {
                tx.execute(
                    "UPDATE memories SET archived_at = ?1 WHERE id = ?2",
                    params![now_ms, mem.id],
                )?;
                insert_review(
                    &tx,
                    &ReviewInsert {
                        memory_id: &mem.id,
                        version_id: &head_ver.id,
                        action: "archive",
                        actor: req.actor.as_str(),
                        content_hash: &head_ver.content_hash,
                        reason: Some(&redacted_reason),
                        recorded_at: now_ms,
                    },
                )?;
                let superseded_memories = list_superseded_by(&tx, &mem.id)?;
                let commit_seq = append_change_log(&tx, "memory", &mem.id, "upsert")?;
                tx.commit()?;
                Ok(ArchiveOutcome::Archived {
                    memory_id: req.memory_id.clone(),
                    superseded_memories,
                    commit_seq,
                })
            }
        }
    }

    /// Human `restore` of an archived and/or superseded memory (§3.3).
    /// Returns `TopicConflict` with zero writes if its `topic_key` is currently occupied.
    pub fn restore(
        &mut self,
        memory_id: &MemoryId,
        reason: Option<&str>,
        now_ms: i64,
    ) -> Result<RestoreOutcome, StoreError> {
        self.restore_with_expected_state(memory_id, reason, None, now_ms)
    }

    pub fn restore_with_expected_state(
        &mut self,
        memory_id: &MemoryId,
        reason: Option<&str>,
        expected_state: Option<&ExpectedMemoryState>,
        now_ms: i64,
    ) -> Result<RestoreOutcome, StoreError> {
        let redacted_reason = match self.validate_and_redact_optional_reason(reason)? {
            Ok(r) => r,
            Err(failure) => return Ok(RestoreOutcome::ValidationFailed(failure)),
        };

        let tx = self.write_tx()?;
        check_expected_memory_state(&tx, memory_id.as_str(), expected_state)?;
        let Some(mem) = load_memory(&tx, memory_id.as_str())? else {
            return Ok(RestoreOutcome::NotFound);
        };
        if mem.archived_at.is_none() && mem.superseded_by.is_none() {
            return Ok(RestoreOutcome::NotArchivedOrSuperseded);
        }

        if let Some(tk) = mem.topic_key.as_deref()
            && let Some(conflict) =
                find_active_by_topic(&tx, mem.scope, mem.project_id.as_deref(), tk)?
            && conflict.id != mem.id
        {
            return Ok(RestoreOutcome::TopicConflict {
                conflicting_memory_id: MemoryId::from_raw(conflict.id),
                conflicting_head_version_id: VersionId::from_raw(conflict.head_version_id),
            });
        }

        let Some(head_ver) = load_version(&tx, &mem.head_version_id)? else {
            return Err(StoreError::CorruptData {
                context: "memories.head_version_id",
            });
        };

        tx.execute(
            "UPDATE memories SET archived_at = NULL, superseded_by = NULL WHERE id = ?1",
            params![mem.id],
        )?;
        insert_review(
            &tx,
            &ReviewInsert {
                memory_id: &mem.id,
                version_id: &head_ver.id,
                action: "restore",
                actor: "human",
                content_hash: &head_ver.content_hash,
                reason: redacted_reason.as_deref(),
                recorded_at: now_ms,
            },
        )?;
        let commit_seq = append_change_log(&tx, "memory", &mem.id, "upsert")?;
        tx.commit()?;

        Ok(RestoreOutcome::Restored {
            memory_id: memory_id.clone(),
            commit_seq,
        })
    }

    /// Human `pin`; requires an active `effective` version and non-archived/non-superseded state.
    pub fn pin(
        &mut self,
        memory_id: &MemoryId,
        reason: Option<&str>,
        now_ms: i64,
    ) -> Result<PinOutcome, StoreError> {
        self.pin_with_expected_state(memory_id, reason, None, now_ms)
    }

    pub fn pin_with_expected_state(
        &mut self,
        memory_id: &MemoryId,
        reason: Option<&str>,
        expected_state: Option<&ExpectedMemoryState>,
        now_ms: i64,
    ) -> Result<PinOutcome, StoreError> {
        let redacted_reason = match self.validate_and_redact_optional_reason(reason)? {
            Ok(r) => r,
            Err(failure) => return Ok(PinOutcome::ValidationFailed(failure)),
        };

        let tx = self.write_tx()?;
        check_expected_memory_state(&tx, memory_id.as_str(), expected_state)?;
        let Some(mem) = load_memory(&tx, memory_id.as_str())? else {
            return Ok(PinOutcome::NotFound);
        };
        if mem.archived_at.is_some() {
            return Ok(PinOutcome::RejectedArchived);
        }
        if mem.superseded_by.is_some() {
            return Ok(PinOutcome::RejectedSuperseded);
        }
        let Some(eff_vid) = mem.effective_version_id else {
            return Ok(PinOutcome::NoEffectiveVersion);
        };
        if mem.pinned_at.is_some() {
            return Ok(PinOutcome::AlreadyPinned);
        }

        let Some(eff_ver) = load_version(&tx, &eff_vid)? else {
            return Err(StoreError::CorruptData {
                context: "memories.effective_version_id",
            });
        };

        tx.execute(
            "UPDATE memories SET pinned_at = ?1 WHERE id = ?2",
            params![now_ms, mem.id],
        )?;
        insert_review(
            &tx,
            &ReviewInsert {
                memory_id: &mem.id,
                version_id: &eff_ver.id,
                action: "pin",
                actor: "human",
                content_hash: &eff_ver.content_hash,
                reason: redacted_reason.as_deref(),
                recorded_at: now_ms,
            },
        )?;
        let commit_seq = append_change_log(&tx, "memory", &mem.id, "upsert")?;
        tx.commit()?;

        Ok(PinOutcome::Pinned {
            memory_id: memory_id.clone(),
            commit_seq,
        })
    }

    /// Human `unpin`.
    pub fn unpin(
        &mut self,
        memory_id: &MemoryId,
        reason: Option<&str>,
        now_ms: i64,
    ) -> Result<UnpinOutcome, StoreError> {
        self.unpin_with_expected_state(memory_id, reason, None, now_ms)
    }

    pub fn unpin_with_expected_state(
        &mut self,
        memory_id: &MemoryId,
        reason: Option<&str>,
        expected_state: Option<&ExpectedMemoryState>,
        now_ms: i64,
    ) -> Result<UnpinOutcome, StoreError> {
        let redacted_reason = match self.validate_and_redact_optional_reason(reason)? {
            Ok(r) => r,
            Err(failure) => return Ok(UnpinOutcome::ValidationFailed(failure)),
        };

        let tx = self.write_tx()?;
        check_expected_memory_state(&tx, memory_id.as_str(), expected_state)?;
        let Some(mem) = load_memory(&tx, memory_id.as_str())? else {
            return Ok(UnpinOutcome::NotFound);
        };
        if mem.pinned_at.is_none() {
            return Ok(UnpinOutcome::NotPinned);
        }

        let audit_vid = mem
            .effective_version_id
            .as_deref()
            .unwrap_or(&mem.head_version_id);
        let Some(audit_ver) = load_version(&tx, audit_vid)? else {
            return Err(StoreError::CorruptData {
                context: "memories.head_version_id",
            });
        };

        tx.execute(
            "UPDATE memories SET pinned_at = NULL WHERE id = ?1",
            params![mem.id],
        )?;
        insert_review(
            &tx,
            &ReviewInsert {
                memory_id: &mem.id,
                version_id: &audit_ver.id,
                action: "unpin",
                actor: "human",
                content_hash: &audit_ver.content_hash,
                reason: redacted_reason.as_deref(),
                recorded_at: now_ms,
            },
        )?;
        let commit_seq = append_change_log(&tx, "memory", &mem.id, "upsert")?;
        tx.commit()?;

        Ok(UnpinOutcome::Unpinned {
            memory_id: memory_id.clone(),
            commit_seq,
        })
    }

    /// Human `dismiss_archive` closing an open `propose_archive` proposal.
    pub fn dismiss_archive(
        &mut self,
        memory_id: &MemoryId,
        reason: Option<&str>,
        now_ms: i64,
    ) -> Result<DismissArchiveOutcome, StoreError> {
        self.dismiss_archive_with_expected_state(memory_id, reason, None, now_ms)
    }

    pub fn dismiss_archive_with_expected_state(
        &mut self,
        memory_id: &MemoryId,
        reason: Option<&str>,
        expected_state: Option<&ExpectedMemoryState>,
        now_ms: i64,
    ) -> Result<DismissArchiveOutcome, StoreError> {
        let redacted_reason = match self.validate_and_redact_optional_reason(reason)? {
            Ok(r) => r,
            Err(failure) => return Ok(DismissArchiveOutcome::ValidationFailed(failure)),
        };

        let tx = self.write_tx()?;
        check_expected_memory_state(&tx, memory_id.as_str(), expected_state)?;
        let Some(mem) = load_memory(&tx, memory_id.as_str())? else {
            return Ok(DismissArchiveOutcome::NotFound);
        };
        if mem.archived_at.is_some() || !has_open_archive_proposal(&tx, &mem.id)? {
            return Ok(DismissArchiveOutcome::NoPendingArchiveProposal);
        }

        let Some(head_ver) = load_version(&tx, &mem.head_version_id)? else {
            return Err(StoreError::CorruptData {
                context: "memories.head_version_id",
            });
        };

        insert_review(
            &tx,
            &ReviewInsert {
                memory_id: &mem.id,
                version_id: &head_ver.id,
                action: "dismiss_archive",
                actor: "human",
                content_hash: &head_ver.content_hash,
                reason: redacted_reason.as_deref(),
                recorded_at: now_ms,
            },
        )?;
        let commit_seq = append_change_log(&tx, "memory", &mem.id, "upsert")?;
        tx.commit()?;

        Ok(DismissArchiveOutcome::Dismissed {
            memory_id: memory_id.clone(),
            commit_seq,
        })
    }

    pub(crate) fn validate_and_redact_optional_reason(
        &self,
        reason: Option<&str>,
    ) -> Result<Result<Option<String>, ValidationFailure>, StoreError> {
        let Some(r) = reason else {
            return Ok(Ok(None));
        };
        if let Err(err) = validate_reason_limit(r) {
            return Ok(Err(ValidationFailure::Domain(err)));
        }
        let redacted = self.redact_text(r)?.text;
        Ok(Ok(Some(redacted)))
    }
}

/// Execute the L2 `remember` state machine inside an already-open `IMMEDIATE` transaction without
/// committing it, so callers such as [`TruthStore::import_memory`] can compose additional writes
/// atomically in the same transaction.
pub(crate) fn remember_in_tx(
    tx: &Transaction<'_>,
    req: &RememberRequest,
    redacted: &RedactedRemember,
    now_ms: i64,
) -> Result<RememberOutcome, StoreError> {
    remember_in_tx_inner(tx, req, redacted, now_ms, false)
}

fn remember_in_tx_inner(
    tx: &Transaction<'_>,
    req: &RememberRequest,
    redacted: &RedactedRemember,
    now_ms: i64,
    require_supersede_decision: bool,
) -> Result<RememberOutcome, StoreError> {
    let key_scope = (
        req.provider.as_deref().unwrap_or(""),
        req.native_session_id.as_deref().unwrap_or(""),
        req.project_id.as_ref().map_or("", ProjectId::as_str),
    );
    let idempotency_hashes = compute_idempotency_hashes(req, redacted);
    let c_hash = content_hash(&ContentHashInput {
        category: req.category,
        stance: req.stance,
        title: &redacted.title,
        body: &redacted.body,
        valid_from: req.valid_from,
        valid_to: req.valid_to,
        expires_at: redacted.effective_expires_at,
    });

    // 1. Idempotency check (scoped by provider + native_session_id + project_id, 24h TTL).
    if let Some((k_hash, r_hash)) = idempotency_hashes
        && let Some(outcome) = check_idempotency(tx, key_scope, &k_hash, &r_hash, now_ms)?
    {
        return Ok(outcome);
    }

    // 1.5 Memory tombstone check (§3.10): runs AFTER idempotency and BEFORE target resolution;
    // applies equally to Agent and Human writes (zero writes on match).
    if is_remember_tombstoned(tx, req, redacted)? {
        return Ok(RememberOutcome::RejectedPurged);
    }

    // 2. Verify referenced projects exist.
    if let Some(failure) = verify_referenced_projects(
        tx,
        req.project_id.as_ref(),
        redacted.effective_origin_project_id.as_ref(),
    )? {
        return Ok(RememberOutcome::ValidationFailed(failure));
    }

    // 3. Locate target -> permissions (archived/superseded/pinned) -> active dedupe -> conflicts.
    let (target_existing, base_version_id, dedupe) =
        match resolve_remember_target(tx, req, redacted)? {
            TargetPlan::EarlyReturn(outcome) => return Ok(outcome),
            TargetPlan::Create { dedupe } => (None, None, dedupe),
            TargetPlan::Update {
                existing,
                base_version_id,
                dedupe,
            } => (Some(*existing), Some(base_version_id), dedupe),
        };

    // 4. Validate supersedes target (same scope & project, human confirmation for protected targets, M1-62).
    let supersede_target = match validate_supersede_on_remember(
        tx,
        req,
        target_existing.as_ref().map(|m| m.id.as_str()),
        require_supersede_decision,
    )? {
        Ok(t) => t,
        Err(early_outcome) => return Ok(early_outcome),
    };

    // 5. Write rows inside `tx` (with opportunistic pruning of up to 100 expired idempotency keys).
    write_remember_in_tx(
        tx,
        &RememberCommitArgs {
            req,
            redacted,
            target_existing: target_existing.as_ref(),
            base_version_id: base_version_id.as_ref().map(VersionId::as_str),
            content_hash: &c_hash,
            dedupe_hash: &dedupe,
            supersede_target,
            key_scope,
            idempotency_hashes,
            now_ms,
        },
    )
}

pub(crate) fn validate_and_redact_remember(
    redactor_override: Option<RedactorConfig>,
    req: &RememberRequest,
    now_ms: i64,
) -> Result<Result<RedactedRemember, ValidationFailure>, StoreError> {
    let effective_expires_at = match req.lifecycle {
        Lifecycle::Handoff => match req.expires_at {
            Some(exp) => Some(exp),
            None => match now_ms.checked_add(HANDOFF_DEFAULT_TTL_MS) {
                Some(exp) => Some(exp),
                None => return Ok(Err(ValidationFailure::InvalidExpiryOverflow)),
            },
        },
        Lifecycle::Durable => req.expires_at,
    };

    if let Err(err) = validate_memory_envelope(
        req.scope,
        req.project_id.as_ref().map(ProjectId::as_str),
        req.lifecycle,
        effective_expires_at,
        &req.title,
    ) {
        return Ok(Err(ValidationFailure::Domain(err)));
    }
    if let Err(err) = ValidInterval::new(req.valid_from, req.valid_to) {
        return Ok(Err(ValidationFailure::Domain(err)));
    }
    if let Err(err) = validate_remember_limits(
        &req.title,
        &req.body,
        &req.reason,
        req.quote.as_deref(),
        req.refs.len(),
        req.confidence,
        req.topic_key.as_deref(),
    ) {
        return Ok(Err(ValidationFailure::Domain(err)));
    }
    if let Some(uq) = req.unverified_quote.as_deref() {
        if let Err(err) = validate_no_nul("quote", uq) {
            return Ok(Err(ValidationFailure::Domain(err)));
        }
        if uq.len() > MAX_QUOTE_BYTES {
            return Ok(Err(ValidationFailure::Domain(DomainError::QuoteTooLong {
                actual: uq.len(),
                limit: MAX_QUOTE_BYTES,
            })));
        }
    }

    // Check project origin constraint (§3.3): project-scoped memories must originate in their project.
    let effective_origin_project_id = match req.scope {
        Scope::Project => match (&req.project_id, &req.origin_project_id) {
            (Some(pid), Some(opid)) if pid != opid => {
                return Ok(Err(ValidationFailure::OriginProjectMismatch));
            }
            (Some(pid), _) => Some(pid.clone()),
            (None, _) => None,
        },
        Scope::Global => req.origin_project_id.clone(),
    };

    // Validate NUL and identifier grammar + redactor checks on metadata fields (M1-05, M1-23).
    if let Err(failure) = validate_remember_metadata(redactor_override, req)? {
        return Ok(Err(failure));
    }

    // Sanitize auxiliary `git_branch` (§3.3): out-of-pattern or secret-bearing -> NULL.
    let sanitized_git_branch = match req.git_branch.as_deref() {
        Some(branch) => {
            if let Err(err) = validate_no_nul("git_branch", branch) {
                return Ok(Err(ValidationFailure::Domain(err)));
            }
            if is_valid_git_branch(branch)
                && redact_text_with(redactor_override, branch)?.redaction_count() == 0
            {
                Some(branch.to_string())
            } else {
                None
            }
        }
        None => None,
    };

    // Redact all free-text fields before hashing or persisting.
    let title = redact_text_with(redactor_override, &req.title)?.text;
    let body = redact_text_with(redactor_override, &req.body)?.text;
    let reason = redact_text_with(redactor_override, &req.reason)?.text;
    let quote = redact_optional_quote(redactor_override, req.quote.as_deref())?;
    let unverified_quote =
        redact_optional_quote(redactor_override, req.unverified_quote.as_deref())?;
    let mut refs = Vec::with_capacity(req.refs.len());
    for r in &req.refs {
        if let Err(err) = validate_no_nul("refs", &r.value) {
            return Ok(Err(ValidationFailure::Domain(err)));
        }
        let redacted_val = redact_text_with(redactor_override, &r.value)?.text;
        refs.push((r.kind, redacted_val));
    }

    Ok(Ok(RedactedRemember {
        title,
        body,
        reason,
        quote,
        unverified_quote,
        refs,
        sanitized_git_branch,
        effective_expires_at,
        effective_origin_project_id,
    }))
}

fn redact_optional_quote(
    redactor_override: Option<RedactorConfig>,
    raw: Option<&str>,
) -> Result<Option<String>, StoreError> {
    match raw.filter(|q| !q.trim().is_empty()) {
        Some(q) => Ok(Some(redact_text_with(redactor_override, q)?.text)),
        None => Ok(None),
    }
}

fn validate_remember_metadata(
    redactor_override: Option<RedactorConfig>,
    req: &RememberRequest,
) -> Result<Result<(), ValidationFailure>, StoreError> {
    if let Some(p) = req.provider.as_deref() {
        if let Err(err) = validate_no_nul("provider", p) {
            return Ok(Err(ValidationFailure::Domain(err)));
        }
        if !is_valid_provider(p) || redact_text_with(redactor_override, p)?.redaction_count() > 0 {
            return Ok(Err(ValidationFailure::Domain(
                DomainError::InvalidIdentifier { field: "provider" },
            )));
        }
    }
    if let Some(sid) = req.native_session_id.as_deref() {
        if let Err(err) = validate_no_nul("native_session_id", sid) {
            return Ok(Err(ValidationFailure::Domain(err)));
        }
        if !is_valid_native_session_id(sid)
            || redact_text_with(redactor_override, sid)?.redaction_count() > 0
        {
            return Ok(Err(ValidationFailure::Domain(
                DomainError::InvalidIdentifier {
                    field: "native_session_id",
                },
            )));
        }
    }
    if let Some(tk) = req.topic_key.as_deref()
        && redact_text_with(redactor_override, tk)?.redaction_count() > 0
    {
        return Ok(Err(ValidationFailure::Domain(
            DomainError::InvalidIdentifier { field: "topic_key" },
        )));
    }
    if let Some(ik) = req.idempotency_key.as_deref()
        && let Err(err) = validate_no_nul("idempotency_key", ik)
    {
        return Ok(Err(ValidationFailure::Domain(err)));
    }
    Ok(Ok(()))
}

fn compute_idempotency_hashes(
    req: &RememberRequest,
    redacted: &RedactedRemember,
) -> Option<([u8; 32], [u8; 32])> {
    req.idempotency_key.as_deref().map(|key| {
        let k_hash = idempotency_key_hash(key);
        let (supersede_decision_kind, supersede_expected_target_version) =
            match req.supersede_decision.as_ref() {
                None => (None, None),
                Some(SupersedeDecision::Decline) => (Some("decline"), None),
                Some(SupersedeDecision::Apply {
                    expected_target_effective_version,
                }) => (
                    Some("apply"),
                    expected_target_effective_version
                        .as_ref()
                        .map(VersionId::as_str),
                ),
            };
        let r_hash = idempotency_request_hash(&IdempotencyRequestInput {
            actor: req.actor.as_str(),
            scope: req.scope,
            project_id: req.project_id.as_ref().map(ProjectId::as_str),
            origin_project_id: redacted
                .effective_origin_project_id
                .as_ref()
                .map(ProjectId::as_str),
            lifecycle: req.lifecycle,
            topic_key: req.topic_key.as_deref(),
            memory_id: req.memory_id.as_ref().map(MemoryId::as_str),
            expected_version: req.expected_version.as_ref().map(VersionId::as_str),
            supersedes_memory_id: req.supersedes_memory_id.as_ref().map(MemoryId::as_str),
            supersede_decision_kind,
            supersede_expected_target_version,
            category: req.category,
            stance: req.stance,
            title: &redacted.title,
            body: &redacted.body,
            reason: &redacted.reason,
            quote: redacted.quote_for_hashing(),
            git_branch: redacted.sanitized_git_branch.as_deref(),
            confidence: req.confidence,
            valid_from: req.valid_from,
            valid_to: req.valid_to,
            expires_at: req.expires_at,
            allow_global_policy_override: req.allow_global_policy_override,
            refs: &redacted.refs,
        });
        (k_hash, r_hash)
    })
}

fn verify_referenced_projects(
    tx: &Transaction<'_>,
    project_id: Option<&ProjectId>,
    origin_project_id: Option<&ProjectId>,
) -> Result<Option<ValidationFailure>, StoreError> {
    if let Some(pid) = project_id
        && !project_exists(tx, pid.as_str())?
    {
        return Ok(Some(ValidationFailure::ProjectNotFound));
    }
    if let Some(opid) = origin_project_id
        && !project_exists(tx, opid.as_str())?
    {
        return Ok(Some(ValidationFailure::OriginProjectNotFound));
    }
    Ok(None)
}

pub(crate) fn has_memory_tombstone(conn: &Connection, mac: &[u8; 32]) -> Result<bool, StoreError> {
    let found: Option<i64> = conn
        .prepare_cached(
            "SELECT 1 FROM tombstones
             WHERE target = 'memory' AND provider = '' AND key_hmac = ?1",
        )?
        .query_row(params![mac.as_slice()], |r| r.get(0))
        .optional()?;
    Ok(found.is_some())
}

/// Whether the request would bring back a deleted memory (§3.10) or originates from a
/// hard-deleted agent session (§3.13): by memory ID when named, otherwise by content.
/// Human writes are unaffected by session tombstones.
fn is_remember_tombstoned(
    tx: &Transaction<'_>,
    req: &RememberRequest,
    redacted: &RedactedRemember,
) -> Result<bool, StoreError> {
    let hmac_key = load_tombstone_hmac_key(tx)?;
    if req.actor == WriteActor::Agent
        && let (Some(provider), Some(native_session_id)) =
            (req.provider.as_deref(), req.native_session_id.as_deref())
        && is_session_tombstoned(tx, &hmac_key, provider, native_session_id)?
    {
        return Ok(true);
    }
    let mac = if let Some(memory_id) = &req.memory_id {
        tombstone_memory_id_hmac(&hmac_key, memory_id.as_str())
    } else if let (Some(topic), Some(_)) = (&req.topic_key, &req.expected_version)
        && let project_id = req.project_id.as_ref().map(ProjectId::as_str)
        && let Some(existing) = find_active_by_topic(tx, req.scope, project_id, topic)?
    {
        tombstone_memory_id_hmac(&hmac_key, &existing.id)
    } else {
        let dedupe = compute_dedupe(req, redacted, req.topic_key.as_deref(), None, None);
        tombstone_memory_dedupe_hmac(&hmac_key, &dedupe)
    };
    has_memory_tombstone(tx, &mac)
}

fn check_idempotency(
    tx: &Transaction<'_>,
    key_scope: (&str, &str, &str),
    key_hash: &[u8; 32],
    request_hash: &[u8; 32],
    now_ms: i64,
) -> Result<Option<RememberOutcome>, StoreError> {
    let row: Option<(Vec<u8>, String, String, i64)> = tx
        .query_row(
            "SELECT request_hash, memory_id, version_id, created_at
             FROM idempotency_keys
             WHERE provider = ?1
               AND native_session_id = ?2
               AND project_id = ?3
               AND key_hash = ?4",
            params![key_scope.0, key_scope.1, key_scope.2, key_hash.as_slice()],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()?;

    let Some((stored_req_hash, memory_id, version_id, created_at)) = row else {
        return Ok(None);
    };

    if now_ms.saturating_sub(created_at) >= IDEMPOTENCY_TTL_MS {
        return Ok(None);
    }

    if stored_req_hash.as_slice() == request_hash.as_slice() {
        let Some(mem) = load_memory(tx, &memory_id)? else {
            return Err(StoreError::CorruptData {
                context: "idempotency_keys.memory_id",
            });
        };
        Ok(Some(RememberOutcome::IdempotentReplay(
            mem.version_state(version_id),
        )))
    } else {
        // M1-13: never disclose existing IDs on idempotency mismatch.
        Ok(Some(RememberOutcome::IdempotencyMismatch))
    }
}

fn resolve_remember_target(
    tx: &Transaction<'_>,
    req: &RememberRequest,
    redacted: &RedactedRemember,
) -> Result<TargetPlan, StoreError> {
    if let Some(mid) = req.memory_id.as_ref() {
        let Some(existing) = load_memory(tx, mid.as_str())? else {
            return Ok(TargetPlan::EarlyReturn(RememberOutcome::NotFound));
        };
        if req.actor == WriteActor::Agent
            && crate::reflect::is_memory_hidden_from_agent(
                tx,
                &existing.id,
                existing.effective_version_id.as_deref(),
            )?
        {
            return Ok(TargetPlan::EarlyReturn(RememberOutcome::NotFound));
        }
        return plan_update(tx, req, redacted, existing);
    }

    if let Some(tk) = req.topic_key.as_deref() {
        let existing = find_active_by_topic(
            tx,
            req.scope,
            req.project_id.as_ref().map(ProjectId::as_str),
            tk,
        )?;
        match (existing, req.expected_version.as_ref()) {
            (Some(mem), Some(_)) => {
                return plan_update(tx, req, redacted, mem);
            }
            (Some(owner), None) => {
                // M1-12: dedupe ONLY if the matched version is currently head/effective on the active owner!
                let d_hash = compute_dedupe(req, redacted, Some(tk), None, None);
                if let Some(dup) = find_active_dedupe_on_memory(tx, &owner, &d_hash, req.actor)? {
                    return Ok(TargetPlan::EarlyReturn(dup));
                }
                return Ok(TargetPlan::EarlyReturn(RememberOutcome::TopicConflict {
                    memory_id: MemoryId::from_raw(owner.id),
                    head_version_id: VersionId::from_raw(owner.head_version_id),
                }));
            }
            (None, Some(_)) => {
                return Ok(TargetPlan::EarlyReturn(RememberOutcome::ValidationFailed(
                    ValidationFailure::UnexpectedExpectedVersion,
                )));
            }
            (None, None) => {
                let d_hash = compute_dedupe(req, redacted, Some(tk), None, None);
                if let Some(dup) = find_any_active_dedupe(tx, &d_hash, req.actor)? {
                    return Ok(TargetPlan::EarlyReturn(dup));
                }
                return Ok(TargetPlan::Create { dedupe: d_hash });
            }
        }
    }

    if req.expected_version.is_some() {
        return Ok(TargetPlan::EarlyReturn(RememberOutcome::ValidationFailed(
            ValidationFailure::UnexpectedExpectedVersion,
        )));
    }
    let d_hash = compute_dedupe(req, redacted, None, None, None);
    if let Some(dup) = find_any_active_dedupe(tx, &d_hash, req.actor)? {
        return Ok(TargetPlan::EarlyReturn(dup));
    }
    Ok(TargetPlan::Create { dedupe: d_hash })
}

fn plan_update(
    tx: &Transaction<'_>,
    req: &RememberRequest,
    redacted: &RedactedRemember,
    existing: MemoryRow,
) -> Result<TargetPlan, StoreError> {
    // Immutable memory-level attributes (§3.3, M1-04): scope, project_id, lifecycle, topic_key.
    if existing.scope != req.scope
        || existing.project_id.as_deref() != req.project_id.as_ref().map(ProjectId::as_str)
        || existing.lifecycle != req.lifecycle
        || existing.topic_key != req.topic_key
    {
        return Ok(TargetPlan::EarlyReturn(RememberOutcome::ValidationFailed(
            ValidationFailure::ImmutableAttributeChanged,
        )));
    }

    // Permissions BEFORE dedupe and version checks (§3.3, M1-12, M1-39).
    // Pinned memories reject ALL updates (Agent AND Human) until explicitly unpinned.
    if existing.archived_at.is_some() {
        return Ok(TargetPlan::EarlyReturn(RememberOutcome::RejectedArchived));
    }
    if existing.superseded_by.is_some() {
        return Ok(TargetPlan::EarlyReturn(RememberOutcome::RejectedSuperseded));
    }
    if existing.pinned_at.is_some() {
        return Ok(TargetPlan::EarlyReturn(RememberOutcome::RejectedPinned));
    }

    let Some(ev) = req.expected_version.as_ref() else {
        return Ok(TargetPlan::EarlyReturn(RememberOutcome::VersionRequired {
            memory_id: MemoryId::from_raw(existing.id),
            head_version_id: VersionId::from_raw(existing.head_version_id),
        }));
    };

    let d_hash = compute_dedupe(
        req,
        redacted,
        existing.topic_key.as_deref(),
        Some(&existing.id),
        Some(ev.as_str()),
    );

    // Active-only dedupe: only matches a version that is STILL head or effective on `existing` (M1-12).
    if let Some(dup) = find_active_dedupe_on_memory(tx, &existing, &d_hash, req.actor)? {
        return Ok(TargetPlan::EarlyReturn(dup));
    }

    if ev.as_str() != existing.head_version_id {
        return Ok(TargetPlan::EarlyReturn(RememberOutcome::VersionConflict {
            memory_id: MemoryId::from_raw(existing.id),
            head_version_id: VersionId::from_raw(existing.head_version_id),
        }));
    }

    Ok(TargetPlan::Update {
        existing: Box::new(existing),
        base_version_id: ev.clone(),
        dedupe: d_hash,
    })
}

fn compute_dedupe(
    req: &RememberRequest,
    redacted: &RedactedRemember,
    topic_key: Option<&str>,
    memory_id: Option<&str>,
    base_version_id: Option<&str>,
) -> [u8; 32] {
    dedupe_hash(&DedupeHashInput {
        provider: req.provider.as_deref(),
        native_session_id: req.native_session_id.as_deref(),
        scope: req.scope,
        project_id: req.project_id.as_ref().map(ProjectId::as_str),
        topic_key,
        memory_id,
        base_version_id,
        supersedes_memory_id: req.supersedes_memory_id.as_ref().map(MemoryId::as_str),
        origin_project_id: redacted
            .effective_origin_project_id
            .as_ref()
            .map(ProjectId::as_str),
        category: req.category,
        stance: req.stance,
        lifecycle: req.lifecycle,
        title: &redacted.title,
        body: &redacted.body,
        quote: redacted.quote_for_hashing(),
        refs: &redacted.refs,
        valid_from: req.valid_from,
        valid_to: req.valid_to,
        requested_expires_at: req.expires_at,
    })
}

/// Active-only dedupe check restricted to `mem`'s current `head` or `effective` version.
fn find_active_dedupe_on_memory(
    tx: &Transaction<'_>,
    mem: &MemoryRow,
    dedupe: &[u8; 32],
    actor: WriteActor,
) -> Result<Option<RememberOutcome>, StoreError> {
    if mem.archived_at.is_some() || mem.superseded_by.is_some() {
        return Ok(None);
    }
    let matched_vid: Option<String> = tx
        .query_row(
            concat!(
                "SELECT v.id
                 FROM memory_versions v
                 JOIN memories m ON m.id = v.memory_id
                 WHERE v.dedupe_hash = ?1
                   AND v.memory_id = ?2
                   AND (v.id = ?3 OR v.id = ?4)
                   AND (?5 OR ",
                crate::reflect::agent_visible_version_sql!(),
                ")
                 LIMIT 1"
            ),
            params![
                dedupe.as_slice(),
                mem.id,
                mem.head_version_id,
                mem.effective_version_id.as_deref().unwrap_or(""),
                actor == WriteActor::Human,
            ],
            |r| r.get(0),
        )
        .optional()?;

    Ok(matched_vid.map(|vid| RememberOutcome::Duplicate(mem.version_state(vid))))
}

/// Active-only dedupe check across non-archived, non-superseded memories whose current
/// `head` or `effective` version carries `dedupe`.
fn find_any_active_dedupe(
    tx: &Transaction<'_>,
    dedupe: &[u8; 32],
    actor: WriteActor,
) -> Result<Option<RememberOutcome>, StoreError> {
    let row: Option<(String, String)> = tx
        .query_row(
            concat!(
                "SELECT m.id, v.id
                 FROM memory_versions v
                 JOIN memories m ON m.id = v.memory_id
                 WHERE v.dedupe_hash = ?1
                   AND m.archived_at IS NULL
                   AND m.superseded_by IS NULL
                   AND (v.id = m.head_version_id OR v.id = m.effective_version_id)
                   AND (?2 OR ",
                crate::reflect::agent_visible_version_sql!(),
                ")
                 ORDER BY v.recorded_at DESC, v.id ASC
                 LIMIT 1"
            ),
            params![dedupe.as_slice(), actor == WriteActor::Human],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;

    let Some((mid, vid)) = row else {
        return Ok(None);
    };
    let Some(mem) = load_memory(tx, &mid)? else {
        return Err(StoreError::CorruptData {
            context: "memory_versions.memory_id",
        });
    };
    Ok(Some(RememberOutcome::Duplicate(mem.version_state(vid))))
}

fn validate_supersede_on_remember(
    tx: &Transaction<'_>,
    req: &RememberRequest,
    current_memory_id: Option<&str>,
    require_supersede_decision: bool,
) -> Result<Result<Option<SupersedePlan>, RememberOutcome>, StoreError> {
    let Some(target_id) = req.supersedes_memory_id.as_ref().map(MemoryId::as_str) else {
        return Ok(Ok(None));
    };

    if current_memory_id == Some(target_id) {
        return Ok(Err(RememberOutcome::ValidationFailed(
            ValidationFailure::SupersedeSelfReference,
        )));
    }

    let Some(target) = load_supersede_target_info(tx, target_id)? else {
        return Ok(Err(RememberOutcome::ValidationFailed(
            ValidationFailure::SupersedeTargetNotFound,
        )));
    };
    if req.actor == WriteActor::Agent
        && crate::reflect::is_memory_hidden_from_agent(
            tx,
            &target.id,
            target.effective_version_id.as_deref(),
        )?
    {
        return Ok(Err(RememberOutcome::ValidationFailed(
            ValidationFailure::SupersedeTargetNotFound,
        )));
    }
    // M1-19 / §3.3: both memories must share identical scope and project_id.
    if target.scope != req.scope
        || target.project_id.as_deref() != req.project_id.as_ref().map(ProjectId::as_str)
    {
        return Ok(Err(RememberOutcome::ValidationFailed(
            ValidationFailure::SupersedeScopeMismatch,
        )));
    }

    // §3.3 / M1-41 & M1-62 & M1-63: target already superseded cannot be superseded again.
    if target.superseded_by.is_some() {
        return match req.actor {
            WriteActor::Agent => Ok(Err(RememberOutcome::ValidationFailed(
                ValidationFailure::SupersedeTargetAlreadySuperseded,
            ))),
            WriteActor::Human => match req.supersede_decision.as_ref() {
                Some(SupersedeDecision::Decline) => Ok(Ok(Some(SupersedePlan::DeclineImmediate))),
                Some(SupersedeDecision::Apply { .. }) => Ok(Err(
                    RememberOutcome::SupersedeConflict(target.to_snapshot()),
                )),
                None => Ok(Err(RememberOutcome::SupersedeConfirmationRequired(
                    target.to_snapshot(),
                ))),
            },
        };
    }

    let target_protected = target
        .effective_basis
        .is_some_and(EffectiveBasis::is_human_verified)
        || target.pinned_at.is_some();

    match req.actor {
        WriteActor::Agent => {
            if target_protected {
                Ok(Ok(Some(SupersedePlan::Pending)))
            } else {
                Ok(Ok(Some(SupersedePlan::ApplyImmediate(target.id))))
            }
        }
        WriteActor::Human => {
            // §3.3 / M1-62: Human direct writes targeting a protected memory (or carrying forward
            // an undecided supersede during `edit`, §11.1) MUST carry an explicit
            // `SupersedeDecision` (same contract as `approve`), never creating `pending`.
            match req.supersede_decision.as_ref() {
                None if target_protected || require_supersede_decision => Ok(Err(
                    RememberOutcome::SupersedeConfirmationRequired(target.to_snapshot()),
                )),
                None => Ok(Ok(Some(SupersedePlan::ApplyImmediate(target.id)))),
                Some(SupersedeDecision::Decline) => Ok(Ok(Some(SupersedePlan::DeclineImmediate))),
                Some(SupersedeDecision::Apply {
                    expected_target_effective_version,
                }) => {
                    let expected = expected_target_effective_version
                        .as_ref()
                        .map(VersionId::as_str);
                    if target.effective_version_id.as_deref() != expected {
                        return Ok(Err(RememberOutcome::SupersedeTargetChanged(
                            target.to_snapshot(),
                        )));
                    }
                    Ok(Ok(Some(SupersedePlan::ApplyImmediate(target.id))))
                }
            }
        }
    }
}

/// Evaluates `approve`-time supersede handling using the single unified
/// `compute_version_supersede_status` function (§3.3, M1-28, M1-40, M1-41, M1-47, M1-63).
fn resolve_approve_supersede(
    tx: &Transaction<'_>,
    mem: &MemoryRow,
    ver: &VersionRow,
    decision: Option<&SupersedeDecision>,
) -> Result<Result<(Option<MemoryId>, bool), ApproveOutcome>, StoreError> {
    match compute_version_supersede_status(
        tx,
        &mem.id,
        &ver.id,
        ver.supersedes_memory_id.as_deref(),
    )? {
        VersionSupersedeStatus::None
        | VersionSupersedeStatus::Applied
        | VersionSupersedeStatus::Declined => Ok(Ok((None, false))),
        VersionSupersedeStatus::Pending(target) => {
            if target.id == mem.id {
                return Ok(Err(ApproveOutcome::SupersedeConflict(target.to_snapshot())));
            }
            // Target superseded by a third party: Decline still works, Apply returns conflict with snapshot (M1-63).
            if target.superseded_by.is_some() {
                return match decision {
                    Some(SupersedeDecision::Decline) => Ok(Ok((None, true))),
                    Some(SupersedeDecision::Apply { .. }) => {
                        Ok(Err(ApproveOutcome::SupersedeConflict(target.to_snapshot())))
                    }
                    None => Ok(Err(ApproveOutcome::SupersedeConfirmationRequired(
                        target.to_snapshot(),
                    ))),
                };
            }
            match decision {
                None => Ok(Err(ApproveOutcome::SupersedeConfirmationRequired(
                    target.to_snapshot(),
                ))),
                Some(SupersedeDecision::Decline) => Ok(Ok((None, true))),
                Some(SupersedeDecision::Apply {
                    expected_target_effective_version,
                }) => {
                    if target.scope != mem.scope || target.project_id != mem.project_id {
                        return Ok(Err(ApproveOutcome::SupersedeConflict(target.to_snapshot())));
                    }
                    let expected = expected_target_effective_version
                        .as_ref()
                        .map(VersionId::as_str);
                    if target.effective_version_id.as_deref() != expected {
                        return Ok(Err(ApproveOutcome::SupersedeTargetChanged(
                            target.to_snapshot(),
                        )));
                    }
                    Ok(Ok((Some(MemoryId::from_raw(target.id)), false)))
                }
            }
        }
    }
}

fn commit_head_approval_tx(
    tx: Transaction<'_>,
    mem: &MemoryRow,
    ver: &VersionRow,
    newly_superseded: Option<MemoryId>,
    supersede_declined: bool,
    reason: Option<&str>,
    now_ms: i64,
) -> Result<ApproveOutcome, StoreError> {
    if let Some(target_id) = newly_superseded.as_ref() {
        tx.execute(
            "UPDATE memories SET superseded_by = ?1 WHERE id = ?2",
            params![mem.id, target_id.as_str()],
        )?;
        insert_review(
            &tx,
            &ReviewInsert {
                memory_id: &mem.id,
                version_id: &ver.id,
                action: "apply_supersede",
                actor: "human",
                content_hash: &ver.content_hash,
                reason,
                recorded_at: now_ms,
            },
        )?;
        append_change_log(&tx, "memory", target_id.as_str(), "upsert")?;
    }
    if supersede_declined {
        insert_review(
            &tx,
            &ReviewInsert {
                memory_id: &mem.id,
                version_id: &ver.id,
                action: "decline_supersede",
                actor: "human",
                content_hash: &ver.content_hash,
                reason,
                recorded_at: now_ms,
            },
        )?;
    }

    tx.execute(
        "UPDATE memories
         SET effective_version_id = ?1,
             effective_basis = 'human_approved',
             head_state = 'active'
         WHERE id = ?2",
        params![ver.id, mem.id],
    )?;
    // Mark any stale / non-matched evidence rows on this version as reviewed by human re-approval (S-04).
    tx.execute(
        "UPDATE memory_evidence
         SET stale_reviewed_at = ?1
         WHERE version_id = ?2
           AND source_state IN ('stale', 'ambiguous', 'unmatched')",
        params![now_ms, ver.id],
    )?;
    insert_review(
        &tx,
        &ReviewInsert {
            memory_id: &mem.id,
            version_id: &ver.id,
            action: "approve",
            actor: "human",
            content_hash: &ver.content_hash,
            reason,
            recorded_at: now_ms,
        },
    )?;
    let commit_seq = append_change_log(&tx, "memory", &mem.id, "upsert")?;
    tx.commit()?;

    Ok(ApproveOutcome::Approved {
        memory_id: MemoryId::from_raw(mem.id.clone()),
        version_id: VersionId::from_raw(ver.id.clone()),
        superseded_memory_id: newly_superseded,
        supersede_declined,
        commit_seq,
    })
}

fn approve_non_head_effective_tx(
    tx: Transaction<'_>,
    mem: &MemoryRow,
    ver: &VersionRow,
    reason: Option<&str>,
    now_ms: i64,
) -> Result<ApproveOutcome, StoreError> {
    tx.execute(
        "UPDATE memories SET effective_basis = 'human_approved' WHERE id = ?1",
        params![mem.id],
    )?;
    tx.execute(
        "UPDATE memory_evidence
         SET stale_reviewed_at = ?1
         WHERE version_id = ?2
           AND source_state IN ('stale', 'ambiguous', 'unmatched')",
        params![now_ms, ver.id],
    )?;
    insert_review(
        &tx,
        &ReviewInsert {
            memory_id: &mem.id,
            version_id: &ver.id,
            action: "approve",
            actor: "human",
            content_hash: &ver.content_hash,
            reason,
            recorded_at: now_ms,
        },
    )?;
    let commit_seq = append_change_log(&tx, "memory", &mem.id, "upsert")?;
    tx.commit()?;
    Ok(ApproveOutcome::Approved {
        memory_id: MemoryId::from_raw(mem.id.clone()),
        version_id: VersionId::from_raw(ver.id.clone()),
        superseded_memory_id: None,
        supersede_declined: false,
        commit_seq,
    })
}

fn compute_next_memory_state(
    req: &RememberRequest,
    version_id: &VersionId,
    current_eff_vid: Option<String>,
    current_eff_basis: Option<EffectiveBasis>,
    has_pending_supersede: bool,
) -> (HeadState, Option<String>, Option<EffectiveBasis>) {
    match req.actor {
        WriteActor::Human => (
            HeadState::Active,
            Some(version_id.as_str().to_string()),
            Some(EffectiveBasis::HumanApproved),
        ),
        WriteActor::Agent => {
            if req.scope == Scope::Global
                && req.lifecycle == Lifecycle::Durable
                && req.allow_global_policy_override
                && !has_pending_supersede
                && !current_eff_basis.is_some_and(EffectiveBasis::is_human_verified)
            {
                (
                    HeadState::Active,
                    Some(version_id.as_str().to_string()),
                    Some(EffectiveBasis::PolicyOverride),
                )
            } else {
                (HeadState::Proposed, current_eff_vid, current_eff_basis)
            }
        }
    }
}

fn write_remember_in_tx(
    tx: &Transaction<'_>,
    args: &RememberCommitArgs<'_>,
) -> Result<RememberOutcome, StoreError> {
    let device_id: String =
        tx.query_row("SELECT value FROM meta WHERE key = 'device_id'", [], |r| {
            r.get(0)
        })?;

    let version_id = VersionId::new();
    let (memory_id, current_eff_vid, current_eff_basis) = match args.target_existing {
        Some(existing) => (
            MemoryId::from_raw(existing.id.clone()),
            existing.effective_version_id.clone(),
            existing.effective_basis,
        ),
        None => (MemoryId::new(), None, None),
    };

    let has_pending_supersede = matches!(args.supersede_target, Some(SupersedePlan::Pending));

    let (head_state, next_eff_vid, next_eff_basis) = compute_next_memory_state(
        args.req,
        &version_id,
        current_eff_vid,
        current_eff_basis,
        has_pending_supersede,
    );

    upsert_memory_header(
        tx,
        args,
        &memory_id,
        &version_id,
        head_state,
        next_eff_vid.as_deref(),
        next_eff_basis,
    )?;
    insert_memory_version_row(tx, args, &memory_id, &version_id, &device_id)?;
    insert_memory_refs_rows(tx, &version_id, &args.redacted.refs)?;

    let source_state =
        insert_pending_evidence_if_quoted(tx, &version_id, args.redacted.quote.as_deref())?;

    if args.req.actor == WriteActor::Human {
        insert_review(
            tx,
            &ReviewInsert {
                memory_id: memory_id.as_str(),
                version_id: version_id.as_str(),
                action: "approve",
                actor: "human",
                content_hash: args.content_hash,
                reason: Some(&args.redacted.reason),
                recorded_at: args.now_ms,
            },
        )?;
    }

    let supersede_applied = apply_immediate_supersede_if_ready(tx, args, &memory_id, &version_id)?;

    prune_expired_idempotency_keys(tx, args.now_ms)?;
    persist_idempotency_key(tx, args, &memory_id, &version_id)?;

    let commit_seq = append_change_log(tx, "memory", memory_id.as_str(), "upsert")?;

    let is_effective = next_eff_vid.as_deref() == Some(version_id.as_str());
    Ok(RememberOutcome::Written {
        state: RememberVersionState {
            memory_id,
            version_id,
            is_head: true,
            head_state,
            is_effective,
            effective_version_id: next_eff_vid.map(VersionId::from_raw),
            effective_basis: next_eff_basis,
        },
        source_state,
        supersede_applied,
        commit_seq,
    })
}

pub(crate) fn insert_memory_refs_rows(
    tx: &Transaction<'_>,
    version_id: &VersionId,
    refs: &[(RefKind, String)],
) -> Result<(), StoreError> {
    let unique_refs: BTreeSet<(&'static str, &str)> =
        refs.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
    for (kind, value) in unique_refs {
        tx.execute(
            "INSERT INTO memory_refs (version_id, kind, value) VALUES (?1, ?2, ?3)",
            params![version_id.as_str(), kind, value],
        )?;
    }
    Ok(())
}

fn insert_pending_evidence_if_quoted(
    tx: &Transaction<'_>,
    version_id: &VersionId,
    quote: Option<&str>,
) -> Result<Option<SourceState>, StoreError> {
    if let Some(q) = quote {
        tx.execute(
            "INSERT INTO memory_evidence (version_id, ord, quote, source_state)
             VALUES (?1, 0, ?2, 'pending')",
            params![version_id.as_str(), q],
        )?;
        Ok(Some(SourceState::Pending))
    } else {
        Ok(None)
    }
}

fn apply_immediate_supersede_if_ready(
    tx: &Transaction<'_>,
    args: &RememberCommitArgs<'_>,
    memory_id: &MemoryId,
    version_id: &VersionId,
) -> Result<bool, StoreError> {
    match args.supersede_target.as_ref() {
        Some(SupersedePlan::ApplyImmediate(target_id)) => {
            tx.execute(
                "UPDATE memories SET superseded_by = ?1 WHERE id = ?2",
                params![memory_id.as_str(), target_id],
            )?;
            insert_review(
                tx,
                &ReviewInsert {
                    memory_id: memory_id.as_str(),
                    version_id: version_id.as_str(),
                    action: "apply_supersede",
                    actor: args.req.actor.as_str(),
                    content_hash: args.content_hash,
                    reason: Some(&args.redacted.reason),
                    recorded_at: args.now_ms,
                },
            )?;
            append_change_log(tx, "memory", target_id, "upsert")?;
            Ok(true)
        }
        Some(SupersedePlan::DeclineImmediate) => {
            insert_review(
                tx,
                &ReviewInsert {
                    memory_id: memory_id.as_str(),
                    version_id: version_id.as_str(),
                    action: "decline_supersede",
                    actor: "human",
                    content_hash: args.content_hash,
                    reason: Some(&args.redacted.reason),
                    recorded_at: args.now_ms,
                },
            )?;
            Ok(false)
        }
        Some(SupersedePlan::Pending) | None => Ok(false),
    }
}

fn persist_idempotency_key(
    tx: &Transaction<'_>,
    args: &RememberCommitArgs<'_>,
    memory_id: &MemoryId,
    version_id: &VersionId,
) -> Result<(), StoreError> {
    if let Some((k_hash, r_hash)) = args.idempotency_hashes {
        tx.execute(
            "INSERT OR REPLACE INTO idempotency_keys (
                provider, native_session_id, project_id, key_hash, request_hash,
                memory_id, version_id, created_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                args.key_scope.0,
                args.key_scope.1,
                args.key_scope.2,
                k_hash.as_slice(),
                r_hash.as_slice(),
                memory_id.as_str(),
                version_id.as_str(),
                args.now_ms,
            ],
        )?;
    }
    Ok(())
}

fn upsert_memory_header(
    tx: &Transaction<'_>,
    args: &RememberCommitArgs<'_>,
    memory_id: &MemoryId,
    version_id: &VersionId,
    head_state: HeadState,
    next_eff_vid: Option<&str>,
    next_eff_basis: Option<EffectiveBasis>,
) -> Result<(), StoreError> {
    if let Some(existing) = args.target_existing {
        // Never mutates scope, project_id, lifecycle, topic_key, or expires_at (M1-04).
        tx.execute(
            "UPDATE memories
             SET head_version_id = ?1,
                 head_state = ?2,
                 effective_version_id = ?3,
                 effective_basis = ?4
             WHERE id = ?5",
            params![
                version_id.as_str(),
                head_state.as_str(),
                next_eff_vid,
                next_eff_basis.map(EffectiveBasis::as_str),
                existing.id,
            ],
        )?;
    } else {
        tx.execute(
            "INSERT INTO memories (
                id, scope, project_id, lifecycle, topic_key,
                head_version_id, head_state, effective_version_id, effective_basis,
                created_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![
                memory_id.as_str(),
                args.req.scope.as_str(),
                args.req.project_id.as_ref().map(ProjectId::as_str),
                args.req.lifecycle.as_str(),
                args.req.topic_key.as_deref(),
                version_id.as_str(),
                head_state.as_str(),
                next_eff_vid,
                next_eff_basis.map(EffectiveBasis::as_str),
                args.now_ms,
            ],
        )?;
    }
    Ok(())
}

pub(crate) struct MemoryVersionInsert<'a> {
    pub(crate) id: &'a str,
    pub(crate) memory_id: &'a str,
    pub(crate) base_version_id: Option<&'a str>,
    pub(crate) supersedes_memory_id: Option<&'a str>,
    pub(crate) origin_project_id: Option<&'a str>,
    pub(crate) category: &'a str,
    pub(crate) stance: &'a str,
    pub(crate) title: &'a str,
    pub(crate) body: &'a str,
    pub(crate) reason: &'a str,
    pub(crate) author_kind: &'a str,
    pub(crate) provider: Option<&'a str>,
    pub(crate) native_session_id: Option<&'a str>,
    pub(crate) git_branch: Option<&'a str>,
    pub(crate) device_id: &'a str,
    pub(crate) confidence: f64,
    pub(crate) valid_from: Option<i64>,
    pub(crate) valid_to: Option<i64>,
    pub(crate) expires_at: Option<i64>,
    pub(crate) recorded_at: i64,
    pub(crate) redactor_version: i64,
    pub(crate) content_hash: &'a [u8; 32],
    pub(crate) dedupe_hash: &'a [u8; 32],
}

pub(crate) fn insert_memory_version_columns(
    tx: &Transaction<'_>,
    row: &MemoryVersionInsert<'_>,
) -> Result<(), StoreError> {
    tx.execute(
        "INSERT INTO memory_versions (
            id, memory_id, base_version_id, supersedes_memory_id, origin_project_id,
            category, stance, title, body, reason, author_kind,
            provider, native_session_id, git_branch, device_id,
            confidence, valid_from, valid_to, expires_at, recorded_at, redactor_version,
            content_hash, dedupe_hash
         ) VALUES (
            ?1, ?2, ?3, ?4, ?5,
            ?6, ?7, ?8, ?9, ?10, ?11,
            ?12, ?13, ?14, ?15,
            ?16, ?17, ?18, ?19, ?20, ?21,
            ?22, ?23
         )",
        params![
            row.id,
            row.memory_id,
            row.base_version_id,
            row.supersedes_memory_id,
            row.origin_project_id,
            row.category,
            row.stance,
            row.title,
            row.body,
            row.reason,
            row.author_kind,
            row.provider,
            row.native_session_id,
            row.git_branch,
            row.device_id,
            row.confidence,
            row.valid_from,
            row.valid_to,
            row.expires_at,
            row.recorded_at,
            row.redactor_version,
            row.content_hash.as_slice(),
            row.dedupe_hash.as_slice(),
        ],
    )?;
    Ok(())
}

fn insert_memory_version_row(
    tx: &Transaction<'_>,
    args: &RememberCommitArgs<'_>,
    memory_id: &MemoryId,
    version_id: &VersionId,
    device_id: &str,
) -> Result<(), StoreError> {
    insert_memory_version_columns(
        tx,
        &MemoryVersionInsert {
            id: version_id.as_str(),
            memory_id: memory_id.as_str(),
            base_version_id: args.base_version_id,
            supersedes_memory_id: args.req.supersedes_memory_id.as_ref().map(MemoryId::as_str),
            origin_project_id: args
                .redacted
                .effective_origin_project_id
                .as_ref()
                .map(ProjectId::as_str),
            category: args.req.category.as_str(),
            stance: args.req.stance.as_str(),
            title: &args.redacted.title,
            body: &args.redacted.body,
            reason: &args.redacted.reason,
            author_kind: args.req.actor.as_str(),
            provider: args.req.provider.as_deref(),
            native_session_id: args.req.native_session_id.as_deref(),
            git_branch: args.redacted.sanitized_git_branch.as_deref(),
            device_id,
            confidence: args.req.confidence,
            valid_from: args.req.valid_from,
            valid_to: args.req.valid_to,
            expires_at: args.redacted.effective_expires_at,
            recorded_at: args.now_ms,
            redactor_version: i64::from(REDACTOR_VERSION),
            content_hash: args.content_hash,
            dedupe_hash: args.dedupe_hash,
        },
    )
}

fn prune_expired_idempotency_keys(tx: &Transaction<'_>, now_ms: i64) -> Result<(), StoreError> {
    // M1-66: avoid underflow at extreme timestamps (`i64::MIN`) that would prune fresh keys.
    let Some(cutoff) = now_ms.checked_sub(IDEMPOTENCY_TTL_MS) else {
        return Ok(());
    };
    let expired: Vec<(String, String, String, Vec<u8>)> = {
        let mut stmt = tx.prepare(
            "SELECT provider, native_session_id, project_id, key_hash
             FROM idempotency_keys
             WHERE created_at <= ?1
             ORDER BY created_at ASC
             LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![cutoff, IDEMPOTENCY_PRUNE_LIMIT], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        out
    };

    for (prov, sess, proj, k_hash) in expired {
        tx.execute(
            "DELETE FROM idempotency_keys
             WHERE provider = ?1 AND native_session_id = ?2 AND project_id = ?3 AND key_hash = ?4",
            params![prov, sess, proj, k_hash],
        )?;
    }
    Ok(())
}

struct VerifyCommit {
    outcome: AutoVerifyRowOutcome,
    #[cfg(test)]
    detail: VerifyEvidenceOutcome,
}

struct RecheckCommit {
    outcome: AutoVerifyRowOutcome,
    #[cfg(test)]
    detail: RecheckEvidenceOutcome,
}

fn apply_non_match_evidence_tx(
    tx: Transaction<'_>,
    mem: &MemoryRow,
    ver: &VersionRow,
    ev_row: &EvidenceRow,
    ord: i64,
    new_state: SourceState,
    now_ms: i64,
) -> Result<VerifyCommit, StoreError> {
    let is_effective = mem.effective_version_id.as_deref() == Some(ver.id.as_str());
    let is_effective_verbatim =
        is_effective && mem.effective_basis == Some(EffectiveBasis::HumanVerbatim);
    let is_effective_approved =
        is_effective && mem.effective_basis == Some(EffectiveBasis::HumanApproved);

    if ev_row.source_state == new_state && !is_effective_verbatim {
        return Ok(VerifyCommit {
            outcome: AutoVerifyRowOutcome::Unchanged,
            #[cfg(test)]
            detail: VerifyEvidenceOutcome::Unchanged {
                memory_id: MemoryId::from_raw(mem.id.clone()),
                version_id: VersionId::from_raw(ver.id.clone()),
                source_state: new_state,
            },
        });
    }

    // §3.3: preserve `stale_reviewed_at` across stale / ambiguous / unmatched
    // transitions so completed re-reviews are never re-triggered until a fresh match occurs.
    // Approved while still `pending` (no prior match) marks reviewed immediately.
    let stale_reviewed_at = match ev_row.source_state {
        SourceState::Stale | SourceState::Ambiguous | SourceState::Unmatched => {
            ev_row.stale_reviewed_at
        }
        SourceState::Pending if is_effective_approved => Some(now_ms),
        SourceState::Pending | SourceState::Matched | SourceState::Purged => None,
    };

    // §3.9: preserve `event_id` on mismatch transitions (cleared only on `purged`).
    let denial_json = serialize_denial_reasons(&[PromotionDenialReason::EvidenceNotMatched])?;
    tx.execute(
        "UPDATE memory_evidence
         SET source_state = ?1,
             evidence_stamp = NULL,
             span_start = NULL,
             span_end = NULL,
             denial_reasons = ?2,
             gate_version = ?3,
             stale_reviewed_at = ?4,
             checked_at = ?5
         WHERE version_id = ?6 AND ord = ?7",
        params![
            new_state.as_str(),
            denial_json,
            i64::from(TRUST_GATE_VERSION),
            stale_reviewed_at,
            now_ms,
            ver.id,
            ord
        ],
    )?;

    if is_effective_verbatim {
        // §3.3: active human_verbatim turning ambiguous/unmatched revokes in same tx.
        revoke_effective_in_tx(&tx, mem, ver, "daemon", None, now_ms)?;
        #[cfg(test)]
        let superseded_memories = list_superseded_by(&tx, &mem.id)?;
        let commit_seq = append_change_log(&tx, "memory", &mem.id, "upsert")?;
        #[cfg(not(test))]
        let _ = commit_seq;
        tx.commit()?;
        Ok(VerifyCommit {
            outcome: AutoVerifyRowOutcome::RevokedNonMatch(new_state),
            #[cfg(test)]
            detail: VerifyEvidenceOutcome::RevokedNonMatch {
                memory_id: MemoryId::from_raw(mem.id.clone()),
                version_id: VersionId::from_raw(ver.id.clone()),
                source_state: new_state,
                superseded_memories,
                commit_seq,
            },
        })
    } else {
        let commit_seq = append_change_log(&tx, "memory", &mem.id, "upsert")?;
        #[cfg(not(test))]
        let _ = commit_seq;
        tx.commit()?;
        Ok(VerifyCommit {
            outcome: AutoVerifyRowOutcome::RecordedNonMatch(new_state),
            #[cfg(test)]
            detail: VerifyEvidenceOutcome::RecordedNonMatch {
                memory_id: MemoryId::from_raw(mem.id.clone()),
                version_id: VersionId::from_raw(ver.id.clone()),
                source_state: new_state,
                commit_seq,
            },
        })
    }
}

#[cfg(test)]
fn apply_matched_evidence_tx(
    tx: Transaction<'_>,
    ctx: &MatchedEvidenceCtx<'_>,
    prior_binding_invalidated: bool,
) -> Result<VerifyEvidenceOutcome, StoreError> {
    let mem = ctx.mem;
    let ver = ctx.ver;

    let is_effective = mem.effective_version_id.as_deref() == Some(ver.id.as_str());
    let is_effective_verbatim =
        is_effective && mem.effective_basis == Some(EffectiveBasis::HumanVerbatim);
    let is_effective_approved =
        is_effective && mem.effective_basis == Some(EffectiveBasis::HumanApproved);

    let Some((provider, dedupe_key)) = message_of_event(&tx, ctx.event_id)? else {
        if prior_binding_invalidated {
            return handle_drifted_binding_mismatch_tx(
                tx,
                ctx,
                is_effective_verbatim,
                is_effective_approved,
                SourceMismatchReason::QuoteNotFoundInEvent,
            );
        }
        return Ok(VerifyEvidenceOutcome::EventNotFound);
    };

    // §3.9: independently validate ALL source constraints and locate the quote span BEFORE
    // invoking the promotion gate so evidence binding never depends on whether the gate promotes.
    let origin = ver.quote_origin(mem);
    let quote = ctx.ev_row.quote.as_deref();
    let testimony =
        examine_message(&tx, &origin, (&provider, &dedupe_key), quote)?.and_then(|testimony| {
            match testimony.reading(ctx.event_id) {
                Some(_) => Ok(testimony),
                // Only other sessions read the message like this.
                None if ver.native_session_id.is_some() => {
                    Err(SourceMismatchReason::SessionMismatch)
                }
                None => Err(SourceMismatchReason::ProjectMismatch),
            }
        });
    let testimony = match testimony {
        Ok(testimony) => testimony,
        Err(mismatch) => {
            if prior_binding_invalidated {
                return handle_drifted_binding_mismatch_tx(
                    tx,
                    ctx,
                    is_effective_verbatim,
                    is_effective_approved,
                    mismatch,
                );
            }
            return Ok(VerifyEvidenceOutcome::SourceMismatch(mismatch));
        }
    };

    Ok(apply_matched_testimony_tx(
        tx,
        mem,
        ver,
        ctx.ev_row,
        ctx.ord,
        &testimony,
        is_effective_verbatim,
        ctx.now_ms,
    )?
    .detail)
}

#[allow(clippy::too_many_arguments)]
fn apply_matched_testimony_tx(
    tx: Transaction<'_>,
    mem: &MemoryRow,
    ver: &VersionRow,
    ev_row: &EvidenceRow,
    ord: i64,
    testimony: &Testimony,
    is_effective_verbatim: bool,
    now_ms: i64,
) -> Result<VerifyCommit, StoreError> {
    let Verdict {
        event_id,
        stamp,
        span,
        decision,
    } = put_to_gate(&tx, mem, ver, ev_row, testimony, is_effective_verbatim)?;
    let denial_json = serialize_denial_reasons(&decision.reasons)?;
    update_matched_evidence(
        &tx,
        &MatchedEvidenceUpdate {
            version_id: &ver.id,
            ord,
            event_id: &event_id,
            stamp: &stamp,
            span,
            denial_reasons_json: &denial_json,
            gate_version: decision.gate_version,
            checked_at: now_ms,
        },
    )?;

    if is_effective_verbatim {
        return finish_reverify_verbatim_tx(tx, mem, ver, &decision, now_ms);
    }

    finish_candidate_promotion_tx(tx, mem, ver, &decision, now_ms)
}

/// Live classification of an evidence row's current binding shared by BOTH
/// `recheck_evidence` and `apply_evidence_verification` (§3.9, M1-60, M1-64).
enum CurrentBindingStatus {
    /// Never bound (`pending`).
    NeverBound,
    /// `matched`, live event exists, stamp matches a qualifying reading, and `event_id`
    /// already equals that reading's preferred event ID.
    StillValid,
    /// `matched`, stamp matches a qualifying reading, but `event_id` differs from its
    /// preferred event ID (repair `event_id` and `checked_at` only; never re-run gate).
    StillValidNeedsRepoint { preferred_event_id: String },
    /// `matched`, live event exists, stamp changed, BUT §3.9 source constraints + quote
    /// still hold (and §3.1 text gate still passes if active `human_verbatim`).
    StampChangedStillValid { verdict: Verdict },
    /// Current binding is genuinely broken (deleted/source-drifted/quote-removed/verbatim-gate-failed).
    Invalidated {
        denial_reasons: Vec<PromotionDenialReason>,
    },
    /// Already in `stale`/`ambiguous`/`unmatched` (and not active `human_verbatim`).
    AlreadyInvalidated,
}

fn classify_current_binding(
    conn: &Connection,
    mem: &MemoryRow,
    ver: &VersionRow,
    ev_row: &EvidenceRow,
    is_effective_verbatim: bool,
) -> Result<CurrentBindingStatus, StoreError> {
    match ev_row.source_state {
        SourceState::Pending => {
            if is_effective_verbatim {
                Ok(CurrentBindingStatus::Invalidated {
                    denial_reasons: vec![PromotionDenialReason::EvidenceNotMatched],
                })
            } else {
                Ok(CurrentBindingStatus::NeverBound)
            }
        }
        SourceState::Stale | SourceState::Ambiguous | SourceState::Unmatched => {
            if is_effective_verbatim {
                Ok(CurrentBindingStatus::Invalidated {
                    denial_reasons: vec![PromotionDenialReason::EvidenceNotMatched],
                })
            } else {
                Ok(CurrentBindingStatus::AlreadyInvalidated)
            }
        }
        SourceState::Purged => Ok(CurrentBindingStatus::AlreadyInvalidated),
        SourceState::Matched => {
            let (Some(bound_eid), Some(stored_stamp)) =
                (ev_row.event_id.as_deref(), ev_row.evidence_stamp.as_deref())
            else {
                return Ok(CurrentBindingStatus::Invalidated {
                    denial_reasons: vec![PromotionDenialReason::EvidenceNotMatched],
                });
            };
            let broken = || CurrentBindingStatus::Invalidated {
                denial_reasons: vec![PromotionDenialReason::EvidenceNotMatched],
            };
            let Some((provider, dedupe_key)) = message_of_event(conn, bound_eid)? else {
                return Ok(broken());
            };
            let Ok(testimony) = examine_message(
                conn,
                &ver.quote_origin(mem),
                (&provider, &dedupe_key),
                ev_row.quote.as_deref(),
            )?
            else {
                return Ok(broken());
            };
            if let Some(matched_reading) = testimony.reading_matching_stamp(stored_stamp) {
                let preferred = matched_reading.preferred_event_id();
                if preferred == bound_eid {
                    return Ok(CurrentBindingStatus::StillValid);
                }
                return Ok(CurrentBindingStatus::StillValidNeedsRepoint {
                    preferred_event_id: preferred.to_string(),
                });
            }

            // Fingerprint changed while source constraints + quote still hold (§3.9).
            let verdict = put_to_gate(conn, mem, ver, ev_row, &testimony, is_effective_verbatim)?;
            if is_effective_verbatim && !verdict.is_verbatim() {
                return Ok(CurrentBindingStatus::Invalidated {
                    denial_reasons: verdict.decision.reasons,
                });
            }

            Ok(CurrentBindingStatus::StampChangedStillValid { verdict })
        }
    }
}

struct RecheckRefreshArgs<'a> {
    mem: &'a MemoryRow,
    ver: &'a VersionRow,
    ord: i64,
    verdict: &'a Verdict,
    is_effective: bool,
    now_ms: i64,
}

struct RecheckInvalidationArgs<'a> {
    mem: &'a MemoryRow,
    ver: &'a VersionRow,
    ord: i64,
    denial_reasons: &'a [PromotionDenialReason],
    is_effective_verbatim: bool,
    is_effective_approved: bool,
    now_ms: i64,
}

/// Repair `memory_evidence.event_id` (and `checked_at`) without re-running the promotion
/// gate when a qualifying reading still matches the stored stamp (§3.9).
fn commit_repoint_event_id_tx(
    tx: Transaction<'_>,
    mem_id: &str,
    version_id: &str,
    ord: i64,
    preferred_event_id: &str,
    now_ms: i64,
) -> Result<i64, StoreError> {
    tx.execute(
        "UPDATE memory_evidence
         SET event_id = ?1,
             checked_at = ?2
         WHERE version_id = ?3 AND ord = ?4",
        params![preferred_event_id, now_ms, version_id, ord],
    )?;
    let commit_seq = append_change_log(&tx, "memory", mem_id, "upsert")?;
    tx.commit()?;
    Ok(commit_seq)
}

fn commit_recheck_refresh_tx(
    tx: Transaction<'_>,
    args: &RecheckRefreshArgs<'_>,
) -> Result<RecheckCommit, StoreError> {
    let mem = args.mem;
    let ver = args.ver;
    let decision = &args.verdict.decision;
    let denial_json = serialize_denial_reasons(&decision.reasons)?;
    update_matched_evidence(
        &tx,
        &MatchedEvidenceUpdate {
            version_id: &ver.id,
            ord: args.ord,
            event_id: &args.verdict.event_id,
            stamp: &args.verdict.stamp,
            span: args.verdict.span,
            denial_reasons_json: &denial_json,
            gate_version: decision.gate_version,
            checked_at: args.now_ms,
        },
    )?;

    let can_promote = !args.is_effective
        && mem.archived_at.is_none()
        && mem.superseded_by.is_none()
        && mem.head_version_id == ver.id
        && mem.head_state == HeadState::Proposed
        && args.verdict.is_verbatim();

    if can_promote {
        tx.execute(
            "UPDATE memories
             SET effective_version_id = ?1,
                 effective_basis = 'human_verbatim',
                 head_state = 'active'
             WHERE id = ?2",
            params![ver.id, mem.id],
        )?;
        insert_review(
            &tx,
            &ReviewInsert {
                memory_id: &mem.id,
                version_id: &ver.id,
                action: "auto_verify",
                actor: "daemon",
                content_hash: &ver.content_hash,
                reason: None,
                recorded_at: args.now_ms,
            },
        )?;
        let commit_seq = append_change_log(&tx, "memory", &mem.id, "upsert")?;
        #[cfg(not(test))]
        let _ = commit_seq;
        tx.commit()?;
        return Ok(RecheckCommit {
            outcome: AutoVerifyRowOutcome::Promoted,
            #[cfg(test)]
            detail: RecheckEvidenceOutcome::Promoted {
                memory_id: MemoryId::from_raw(mem.id.clone()),
                version_id: VersionId::from_raw(ver.id.clone()),
                commit_seq,
            },
        });
    }

    let commit_seq = append_change_log(&tx, "memory", &mem.id, "upsert")?;
    #[cfg(not(test))]
    let _ = commit_seq;
    tx.commit()?;
    Ok(RecheckCommit {
        outcome: AutoVerifyRowOutcome::RefreshedValid,
        #[cfg(test)]
        detail: RecheckEvidenceOutcome::RefreshedValid {
            memory_id: MemoryId::from_raw(mem.id.clone()),
            version_id: VersionId::from_raw(ver.id.clone()),
            commit_seq,
        },
    })
}

fn commit_recheck_invalidation_tx(
    tx: Transaction<'_>,
    args: &RecheckInvalidationArgs<'_>,
) -> Result<RecheckCommit, StoreError> {
    let mem = args.mem;
    let ver = args.ver;
    let denial_json = serialize_denial_reasons(args.denial_reasons)?;
    // §3.9: preserve `event_id` on invalidation (cleared only on `purged`).
    tx.execute(
        "UPDATE memory_evidence
         SET source_state = 'stale',
             evidence_stamp = NULL,
             span_start = NULL,
             span_end = NULL,
             denial_reasons = ?1,
             gate_version = ?2,
             stale_reviewed_at = NULL,
             checked_at = ?3
         WHERE version_id = ?4 AND ord = ?5",
        params![
            denial_json,
            i64::from(TRUST_GATE_VERSION),
            args.now_ms,
            ver.id,
            args.ord
        ],
    )?;

    let res = if args.is_effective_verbatim {
        revoke_effective_in_tx(&tx, mem, ver, "daemon", None, args.now_ms)?;
        #[cfg(test)]
        let superseded_memories = list_superseded_by(&tx, &mem.id)?;
        let commit_seq = append_change_log(&tx, "memory", &mem.id, "upsert")?;
        #[cfg(not(test))]
        let _ = commit_seq;
        RecheckCommit {
            outcome: AutoVerifyRowOutcome::RevokedVerbatim,
            #[cfg(test)]
            detail: RecheckEvidenceOutcome::RevokedVerbatim {
                memory_id: MemoryId::from_raw(mem.id.clone()),
                version_id: VersionId::from_raw(ver.id.clone()),
                superseded_memories,
                commit_seq,
            },
        }
    } else {
        let commit_seq = append_change_log(&tx, "memory", &mem.id, "upsert")?;
        #[cfg(not(test))]
        let _ = (commit_seq, args.is_effective_approved);
        RecheckCommit {
            outcome: AutoVerifyRowOutcome::MarkedStale,
            #[cfg(test)]
            detail: if args.is_effective_approved {
                RecheckEvidenceOutcome::MarkedStaleNeedsReview {
                    memory_id: MemoryId::from_raw(mem.id.clone()),
                    version_id: VersionId::from_raw(ver.id.clone()),
                    commit_seq,
                }
            } else {
                RecheckEvidenceOutcome::MarkedStale {
                    memory_id: MemoryId::from_raw(mem.id.clone()),
                    version_id: VersionId::from_raw(ver.id.clone()),
                    commit_seq,
                }
            },
        }
    };

    tx.commit()?;
    Ok(res)
}

/// Handle a drifted/expired prior `matched` binding whose re-verification candidate also
/// failed §3.9 source constraints: mark `stale` (preserving `event_id`) and either revoke
/// `human_verbatim` or prompt human review on `human_approved`.
#[cfg(test)]
fn handle_drifted_binding_mismatch_tx(
    tx: Transaction<'_>,
    ctx: &MatchedEvidenceCtx<'_>,
    is_effective_verbatim: bool,
    is_effective_approved: bool,
    reason: SourceMismatchReason,
) -> Result<VerifyEvidenceOutcome, StoreError> {
    let mem = ctx.mem;
    let ver = ctx.ver;
    let denial_json = serialize_denial_reasons(&[PromotionDenialReason::EvidenceNotMatched])?;
    tx.execute(
        "UPDATE memory_evidence
         SET source_state = 'stale',
             evidence_stamp = NULL,
             span_start = NULL,
             span_end = NULL,
             denial_reasons = ?1,
             gate_version = ?2,
             stale_reviewed_at = NULL,
             checked_at = ?3
         WHERE version_id = ?4 AND ord = ?5",
        params![
            denial_json,
            i64::from(TRUST_GATE_VERSION),
            ctx.now_ms,
            ver.id,
            ctx.ord
        ],
    )?;

    if is_effective_verbatim {
        revoke_effective_in_tx(&tx, mem, ver, "daemon", None, ctx.now_ms)?;
        let superseded_memories = list_superseded_by(&tx, &mem.id)?;
        let commit_seq = append_change_log(&tx, "memory", &mem.id, "upsert")?;
        tx.commit()?;
        return Ok(VerifyEvidenceOutcome::RevokedSourceMismatch {
            memory_id: MemoryId::from_raw(mem.id.clone()),
            version_id: VersionId::from_raw(ver.id.clone()),
            reason,
            superseded_memories,
            commit_seq,
        });
    }

    let commit_seq = append_change_log(&tx, "memory", &mem.id, "upsert")?;
    tx.commit()?;
    if is_effective_approved {
        Ok(VerifyEvidenceOutcome::MarkedStaleNeedsReview {
            memory_id: MemoryId::from_raw(mem.id.clone()),
            version_id: VersionId::from_raw(ver.id.clone()),
            reason,
            commit_seq,
        })
    } else {
        Ok(VerifyEvidenceOutcome::MarkedStale {
            memory_id: MemoryId::from_raw(mem.id.clone()),
            version_id: VersionId::from_raw(ver.id.clone()),
            reason,
            commit_seq,
        })
    }
}

/// What the trust gate makes of a message, going by the reading of it that has the most against it.
struct Verdict {
    event_id: String,
    stamp: [u8; 32],
    span: QuotedSpan,
    decision: BootstrapDecision,
}

impl Verdict {
    fn is_verbatim(&self) -> bool {
        self.decision.eligibility == BootstrapEligibility::Eligible(EffectiveBasis::HumanVerbatim)
    }
}

/// Put all readings of a message to the trust gate. Each of them has to pass.
fn put_to_gate(
    conn: &Connection,
    mem: &MemoryRow,
    ver: &VersionRow,
    ev_row: &EvidenceRow,
    testimony: &Testimony,
    is_effective_verbatim: bool,
) -> Result<Verdict, StoreError> {
    // §3.9 / M1-40: re-verifying an ALREADY effective `human_verbatim` version evaluates
    // ONLY evidence validity, never re-checking first-promotion guards (supersede/pin/existing).
    let (current_effective_basis, guards) = if is_effective_verbatim {
        (None, MemoryGuardState::default())
    } else {
        let has_human_revoke = has_human_revoke_on_version(conn, &mem.id, &ver.id)?;
        let has_pending_supersede = matches!(
            compute_version_supersede_status(
                conn,
                &mem.id,
                &ver.id,
                ver.supersedes_memory_id.as_deref(),
            )?,
            VersionSupersedeStatus::Pending(_)
        );
        (
            mem.effective_basis,
            MemoryGuardState {
                is_pinned: mem.pinned_at.is_some(),
                has_human_revoke_on_version: has_human_revoke,
                has_pending_supersede,
            },
        )
    };

    let quote = ev_row.quote.as_deref();
    let mut worst: Option<(&Reading, QuotedSpan, BootstrapDecision)> = None;
    for reading in &testimony.readings {
        let decision = evaluate_bootstrap_eligibility(&BootstrapCandidate {
            scope: mem.scope,
            lifecycle: mem.lifecycle,
            stance: ver.stance,
            actor: WriteActor::Agent,
            current_effective_basis,
            guards,
            source_state: SourceState::Matched,
            evidence_author: Some(reading.author_kind),
            event_text: Some(&reading.text),
            event_quoted_spans: &reading.quoted_spans,
            quote,
            body: &ver.body,
            allow_global_policy_override: false,
            background_reflection: ver.is_background_reflection(),
        });
        let first_match =
            || quote.and_then(|quote| locate_quote(&reading.text, quote).into_iter().next());
        let span = decision.verified_span.or(decision.located_span);
        let Some(span) = span.or_else(first_match) else {
            continue;
        };
        let against = |d: &BootstrapDecision| {
            (
                d.eligibility != BootstrapEligibility::Eligible(EffectiveBasis::HumanVerbatim),
                d.reasons.len(),
            )
        };
        if worst
            .as_ref()
            .is_none_or(|(_, _, prev)| against(&decision) > against(prev))
        {
            worst = Some((reading, span, decision));
        }
    }
    let (reading, span, decision) = worst.ok_or(StoreError::CorruptData {
        context: "memory_evidence.quote",
    })?;
    Ok(Verdict {
        event_id: reading.preferred_event_id().to_string(),
        stamp: testimony.stamp_for(reading),
        span,
        decision,
    })
}

/// Directly bind a newly written background-reflection version's evidence row (`ord = 0`) to a
/// known verified event inside the caller's write transaction, running `put_to_gate` so the
/// `background_reflection` denial reason and `gate_version` are persisted through the single
/// canonical trust-gate entry point (`docs/REFLECT_PLAN.md` §10.2).
pub(crate) fn bind_reflect_evidence_in_tx(
    tx: &Transaction<'_>,
    mem: &MemoryRow,
    ver: &VersionRow,
    testimony: &Testimony,
    event_id: &str,
    verified_span: QuotedSpan,
    now_ms: i64,
) -> Result<(), StoreError> {
    let Some(ev_row) = load_evidence_row(tx, &ver.id, 0)? else {
        return Err(StoreError::CorruptData {
            context: "reflect.memory_evidence",
        });
    };
    let verdict = put_to_gate(tx, mem, ver, &ev_row, testimony, false)?;
    debug_assert_eq!(
        verdict.decision.eligibility,
        BootstrapEligibility::ProposedOnly
    );
    debug_assert!(
        verdict
            .decision
            .reasons
            .contains(&PromotionDenialReason::BackgroundReflection)
    );
    let reading = testimony
        .readings
        .iter()
        .find(|r| r.events.iter().any(|(id, _)| id == event_id))
        .ok_or(StoreError::CorruptData {
            context: "reflect.testimony_reading",
        })?;
    let stamp = testimony.stamp_for(reading);
    let denial_json = serialize_denial_reasons(&verdict.decision.reasons)?;
    update_matched_evidence(
        tx,
        &MatchedEvidenceUpdate {
            version_id: &ver.id,
            ord: 0,
            event_id: reading.preferred_event_id(),
            stamp: &stamp,
            span: verified_span,
            denial_reasons_json: &denial_json,
            gate_version: verdict.decision.gate_version,
            checked_at: now_ms,
        },
    )
}

fn finish_reverify_verbatim_tx(
    tx: Transaction<'_>,
    mem: &MemoryRow,
    ver: &VersionRow,
    decision: &BootstrapDecision,
    now_ms: i64,
) -> Result<VerifyCommit, StoreError> {
    if decision.eligibility == BootstrapEligibility::Eligible(EffectiveBasis::HumanVerbatim) {
        let commit_seq = append_change_log(&tx, "memory", &mem.id, "upsert")?;
        #[cfg(not(test))]
        let _ = commit_seq;
        tx.commit()?;
        return Ok(VerifyCommit {
            outcome: AutoVerifyRowOutcome::RefreshedValid,
            #[cfg(test)]
            detail: VerifyEvidenceOutcome::RefreshedValid {
                memory_id: MemoryId::from_raw(mem.id.clone()),
                version_id: VersionId::from_raw(ver.id.clone()),
                commit_seq,
            },
        });
    }
    // Re-verification failed on active human_verbatim -> revoke atomically in same tx.
    revoke_effective_in_tx(&tx, mem, ver, "daemon", None, now_ms)?;
    #[cfg(test)]
    let superseded_memories = list_superseded_by(&tx, &mem.id)?;
    let commit_seq = append_change_log(&tx, "memory", &mem.id, "upsert")?;
    #[cfg(not(test))]
    let _ = commit_seq;
    tx.commit()?;
    Ok(VerifyCommit {
        outcome: AutoVerifyRowOutcome::RevokedOnReverify,
        #[cfg(test)]
        detail: VerifyEvidenceOutcome::RevokedOnReverify {
            memory_id: MemoryId::from_raw(mem.id.clone()),
            version_id: VersionId::from_raw(ver.id.clone()),
            denial_reasons: decision.reasons.clone(),
            superseded_memories,
            commit_seq,
        },
    })
}

fn finish_candidate_promotion_tx(
    tx: Transaction<'_>,
    mem: &MemoryRow,
    ver: &VersionRow,
    decision: &BootstrapDecision,
    now_ms: i64,
) -> Result<VerifyCommit, StoreError> {
    let is_proposed_active_head = mem.archived_at.is_none()
        && mem.superseded_by.is_none()
        && mem.head_version_id == ver.id
        && mem.head_state == HeadState::Proposed;

    if !is_proposed_active_head {
        let commit_seq = append_change_log(&tx, "memory", &mem.id, "upsert")?;
        #[cfg(not(test))]
        let _ = commit_seq;
        tx.commit()?;
        return Ok(VerifyCommit {
            outcome: AutoVerifyRowOutcome::MatchedNotPromoted,
            #[cfg(test)]
            detail: VerifyEvidenceOutcome::MatchedNotProposedHead {
                memory_id: MemoryId::from_raw(mem.id.clone()),
                version_id: VersionId::from_raw(ver.id.clone()),
                denial_reasons: decision.reasons.clone(),
                commit_seq,
            },
        });
    }

    if decision.eligibility == BootstrapEligibility::Eligible(EffectiveBasis::HumanVerbatim) {
        tx.execute(
            "UPDATE memories
             SET effective_version_id = ?1,
                 effective_basis = 'human_verbatim',
                 head_state = 'active'
             WHERE id = ?2",
            params![ver.id, mem.id],
        )?;
        insert_review(
            &tx,
            &ReviewInsert {
                memory_id: &mem.id,
                version_id: &ver.id,
                action: "auto_verify",
                actor: "daemon",
                content_hash: &ver.content_hash,
                reason: None,
                recorded_at: now_ms,
            },
        )?;
        let commit_seq = append_change_log(&tx, "memory", &mem.id, "upsert")?;
        #[cfg(not(test))]
        let _ = commit_seq;
        tx.commit()?;
        Ok(VerifyCommit {
            outcome: AutoVerifyRowOutcome::Promoted,
            #[cfg(test)]
            detail: VerifyEvidenceOutcome::Promoted {
                memory_id: MemoryId::from_raw(mem.id.clone()),
                version_id: VersionId::from_raw(ver.id.clone()),
                commit_seq,
            },
        })
    } else {
        let commit_seq = append_change_log(&tx, "memory", &mem.id, "upsert")?;
        #[cfg(not(test))]
        let _ = commit_seq;
        tx.commit()?;
        Ok(VerifyCommit {
            outcome: AutoVerifyRowOutcome::MatchedNotPromoted,
            #[cfg(test)]
            detail: VerifyEvidenceOutcome::MatchedNotPromoted {
                memory_id: MemoryId::from_raw(mem.id.clone()),
                version_id: VersionId::from_raw(ver.id.clone()),
                denial_reasons: decision.reasons.clone(),
                commit_seq,
            },
        })
    }
}

pub(crate) fn revoke_effective_in_tx(
    tx: &Transaction<'_>,
    mem: &MemoryRow,
    eff_ver: &VersionRow,
    actor: &str,
    reason: Option<&str>,
    now_ms: i64,
) -> Result<HeadState, StoreError> {
    // §3.3 / M1-46: when `daemon` revokes an effective version while `head` is a
    // different `dismissed` version, move `head` back to the revoked version as
    // `proposed` so it reappears in the review queue without overturning the
    // dismissed version's audit record. Human `revoke` does not apply this rule.
    let move_head_back = actor == "daemon"
        && mem.head_version_id != eff_ver.id
        && mem.head_state == HeadState::Dismissed;

    let (new_head_vid, new_head_state) = if move_head_back {
        (eff_ver.id.as_str(), HeadState::Proposed)
    } else if mem.head_state == HeadState::Active {
        (mem.head_version_id.as_str(), HeadState::Proposed)
    } else {
        (mem.head_version_id.as_str(), mem.head_state)
    };

    tx.execute(
        "UPDATE memories
         SET effective_version_id = NULL,
             effective_basis = NULL,
             pinned_at = NULL,
             head_version_id = ?1,
             head_state = ?2
         WHERE id = ?3",
        params![new_head_vid, new_head_state.as_str(), mem.id],
    )?;
    insert_review(
        tx,
        &ReviewInsert {
            memory_id: &mem.id,
            version_id: &eff_ver.id,
            action: "revoke",
            actor,
            content_hash: &eff_ver.content_hash,
            reason,
            recorded_at: now_ms,
        },
    )?;
    Ok(new_head_state)
}

struct MatchedEvidenceUpdate<'a> {
    version_id: &'a str,
    ord: i64,
    event_id: &'a str,
    stamp: &'a [u8; 32],
    span: QuotedSpan,
    denial_reasons_json: &'a str,
    gate_version: u32,
    checked_at: i64,
}

fn update_matched_evidence(
    tx: &Transaction<'_>,
    upd: &MatchedEvidenceUpdate<'_>,
) -> Result<(), StoreError> {
    let span_start = i64::try_from(upd.span.char_start).map_err(|_| StoreError::CorruptData {
        context: "memory_evidence.span_start",
    })?;
    let span_end = i64::try_from(upd.span.char_end).map_err(|_| StoreError::CorruptData {
        context: "memory_evidence.span_end",
    })?;

    tx.execute(
        "UPDATE memory_evidence
         SET source_state = 'matched',
             event_id = ?1,
             evidence_stamp = ?2,
             span_start = ?3,
             span_end = ?4,
             denial_reasons = ?5,
             gate_version = ?6,
             stale_reviewed_at = NULL,
             checked_at = ?7
         WHERE version_id = ?8 AND ord = ?9",
        params![
            upd.event_id,
            upd.stamp.as_slice(),
            span_start,
            span_end,
            upd.denial_reasons_json,
            i64::from(upd.gate_version),
            upd.checked_at,
            upd.version_id,
            upd.ord,
        ],
    )?;
    Ok(())
}

fn serialize_denial_reasons(reasons: &[PromotionDenialReason]) -> Result<String, StoreError> {
    serde_json::to_string(reasons).map_err(|_| StoreError::CorruptData {
        context: "memory_evidence.denial_reasons",
    })
}

pub(crate) fn insert_review(
    tx: &Transaction<'_>,
    review: &ReviewInsert<'_>,
) -> Result<(), StoreError> {
    let review_id = ReviewId::new();
    tx.execute(
        "INSERT INTO memory_reviews (
            id, memory_id, version_id, action, actor, content_hash, reason, recorded_at
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![
            review_id.as_str(),
            review.memory_id,
            review.version_id,
            review.action,
            review.actor,
            review.content_hash.as_slice(),
            review.reason,
            review.recorded_at,
        ],
    )?;
    Ok(())
}

pub(crate) fn append_change_log(
    tx: &Transaction<'_>,
    entity: &str,
    entity_id: &str,
    op: &str,
) -> Result<i64, StoreError> {
    tx.execute(
        "INSERT INTO change_log (entity, entity_id, op) VALUES (?1, ?2, ?3)",
        params![entity, entity_id, op],
    )?;
    Ok(tx.last_insert_rowid())
}

fn list_superseded_by(tx: &Transaction<'_>, memory_id: &str) -> Result<Vec<MemoryId>, StoreError> {
    let mut stmt = tx.prepare(
        "SELECT id FROM memories
         WHERE superseded_by = ?1 AND superseded_by IS NOT NULL
         ORDER BY id ASC",
    )?;
    let rows = stmt.query_map(params![memory_id], |r| r.get::<_, String>(0))?;
    let mut out = Vec::new();
    for row in rows {
        out.push(MemoryId::from_raw(row?));
    }
    Ok(out)
}

fn project_exists(tx: &Transaction<'_>, project_id: &str) -> Result<bool, StoreError> {
    let found: Option<i64> = tx
        .query_row(
            "SELECT 1 FROM projects WHERE id = ?1",
            params![project_id],
            |r| r.get(0),
        )
        .optional()?;
    Ok(found.is_some())
}

pub(crate) fn find_active_by_topic(
    conn: &Connection,
    scope: Scope,
    project_id: Option<&str>,
    topic_key: &str,
) -> Result<Option<MemoryRow>, StoreError> {
    let row_id: Option<String> = conn
        .query_row(
            "SELECT id FROM memories
             WHERE scope = ?1
               AND ifnull(project_id, '') = ?2
               AND topic_key = ?3
               AND topic_key IS NOT NULL
               AND archived_at IS NULL
               AND superseded_by IS NULL",
            params![scope.as_str(), project_id.unwrap_or(""), topic_key],
            |r| r.get(0),
        )
        .optional()?;

    match row_id {
        Some(id) => load_memory(conn, &id),
        None => Ok(None),
    }
}

fn has_open_archive_proposal(tx: &Transaction<'_>, memory_id: &str) -> Result<bool, StoreError> {
    // §3.3 / M1-50: order strictly by monotonic autoincrement `seq`, immune to clock rollback.
    let latest_action: Option<String> = tx
        .query_row(
            "SELECT action FROM memory_reviews
             WHERE memory_id = ?1
               AND action IN ('propose_archive', 'dismiss_archive', 'archive', 'restore')
             ORDER BY seq DESC
             LIMIT 1",
            params![memory_id],
            |r| r.get(0),
        )
        .optional()?;
    Ok(latest_action.as_deref() == Some("propose_archive"))
}

fn has_human_revoke_on_version(
    conn: &Connection,
    memory_id: &str,
    version_id: &str,
) -> Result<bool, StoreError> {
    let found: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM memory_reviews
             WHERE memory_id = ?1 AND version_id = ?2
               AND action = 'revoke' AND actor = 'human'
             LIMIT 1",
            params![memory_id, version_id],
            |r| r.get(0),
        )
        .optional()?;
    Ok(found.is_some())
}

pub(crate) fn load_memory(
    conn: &Connection,
    memory_id: &str,
) -> Result<Option<MemoryRow>, StoreError> {
    let raw = conn
        .query_row(
            "SELECT id, scope, project_id, lifecycle, topic_key,
                    head_version_id, head_state, effective_version_id, effective_basis,
                    superseded_by, pinned_at, archived_at
             FROM memories
             WHERE id = ?1",
            params![memory_id],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Option<String>>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, Option<String>>(4)?,
                    r.get::<_, String>(5)?,
                    r.get::<_, String>(6)?,
                    r.get::<_, Option<String>>(7)?,
                    r.get::<_, Option<String>>(8)?,
                    r.get::<_, Option<String>>(9)?,
                    r.get::<_, Option<i64>>(10)?,
                    r.get::<_, Option<i64>>(11)?,
                ))
            },
        )
        .optional()?;

    let Some((
        id,
        scope_s,
        project_id,
        lifecycle_s,
        topic_key,
        head_version_id,
        head_state_s,
        effective_version_id,
        effective_basis_s,
        superseded_by,
        pinned_at,
        archived_at,
    )) = raw
    else {
        return Ok(None);
    };

    let scope = parse_stored::<Scope>(&scope_s, "memories.scope")?;
    let lifecycle = parse_stored::<Lifecycle>(&lifecycle_s, "memories.lifecycle")?;
    let head_state = parse_stored::<HeadState>(&head_state_s, "memories.head_state")?;
    let effective_basis = effective_basis_s
        .as_deref()
        .map(|s| parse_stored::<EffectiveBasis>(s, "memories.effective_basis"))
        .transpose()?;

    Ok(Some(MemoryRow {
        id,
        scope,
        project_id,
        lifecycle,
        topic_key,
        head_version_id,
        head_state,
        effective_version_id,
        effective_basis,
        superseded_by,
        pinned_at,
        archived_at,
    }))
}

pub(crate) fn load_version(
    conn: &Connection,
    version_id: &str,
) -> Result<Option<VersionRow>, StoreError> {
    let raw = conn
        .query_row(
            "SELECT mv.id, mv.memory_id, mv.supersedes_memory_id, mv.origin_project_id, mv.stance, mv.body,
                    mv.provider, mv.native_session_id, mv.recorded_at, mv.content_hash,
                    ro.anchor_at
             FROM memory_versions mv
             LEFT JOIN reflect_outputs ro ON ro.version_id = mv.id
             WHERE mv.id = ?1",
            params![version_id],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Option<String>>(2)?,
                    r.get::<_, Option<String>>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, String>(5)?,
                    r.get::<_, Option<String>>(6)?,
                    r.get::<_, Option<String>>(7)?,
                    r.get::<_, i64>(8)?,
                    r.get::<_, Vec<u8>>(9)?,
                    r.get::<_, Option<i64>>(10)?,
                ))
            },
        )
        .optional()?;

    let Some((
        id,
        memory_id,
        supersedes_memory_id,
        origin_project_id,
        stance_s,
        body,
        provider,
        native_session_id,
        recorded_at,
        hash_blob,
        reflect_anchor_at,
    )) = raw
    else {
        return Ok(None);
    };

    let stance = parse_stored::<Stance>(&stance_s, "memory_versions.stance")?;
    let content_hash = blob_to_hash32(&hash_blob, "memory_versions.content_hash")?;

    Ok(Some(VersionRow {
        id,
        memory_id,
        supersedes_memory_id,
        origin_project_id,
        stance,
        body,
        provider,
        native_session_id,
        recorded_at,
        reflect_anchor_at,
        content_hash,
    }))
}

fn load_evidence_row(
    conn: &Connection,
    version_id: &str,
    ord: i64,
) -> Result<Option<EvidenceRow>, StoreError> {
    let raw = conn
        .query_row(
            "SELECT quote, event_id, source_state, evidence_stamp, stale_reviewed_at
             FROM memory_evidence
             WHERE version_id = ?1 AND ord = ?2",
            params![version_id, ord],
            |r| {
                Ok((
                    r.get::<_, Option<String>>(0)?,
                    r.get::<_, Option<String>>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, Option<Vec<u8>>>(3)?,
                    r.get::<_, Option<i64>>(4)?,
                ))
            },
        )
        .optional()?;

    let Some((quote, event_id, state_s, evidence_stamp, stale_reviewed_at)) = raw else {
        return Ok(None);
    };
    let source_state = parse_stored::<SourceState>(&state_s, "memory_evidence.source_state")?;

    Ok(Some(EvidenceRow {
        quote,
        event_id,
        source_state,
        evidence_stamp,
        stale_reviewed_at,
    }))
}

pub(crate) fn blob_to_hash32(blob: &[u8], context: &'static str) -> Result<[u8; 32], StoreError> {
    blob.try_into()
        .map_err(|_| StoreError::CorruptData { context })
}

/// Result of verifying a single evidence row inside one `IMMEDIATE` transaction for the
/// automatic verification driver (`verify.rs`).
#[derive(Debug, Clone, Copy)]
pub(crate) enum AutoVerifyRowOutcome {
    /// Row disappeared or is already `purged`.
    Skipped,
    StillValid,
    RefreshedValid,
    Promoted,
    MatchedNotPromoted,
    RevokedVerbatim,
    RevokedOnReverify,
    RevokedNonMatch(SourceState),
    RecordedNonMatch(SourceState),
    MarkedStale,
    Pending,
    Unchanged,
}

impl TruthStore {
    /// Verify one evidence row in a single `BEGIN IMMEDIATE` transaction, forwarding the
    /// examined `Testimony` and `CurrentBindingStatus` directly to the commit step so the same
    /// message is never re-read or re-examined twice (§3.9).
    pub(crate) fn verify_evidence_row_auto(
        &mut self,
        version_id: &str,
        ord: i64,
        search_on_invalidation: bool,
        allow_age_out: bool,
        now_ms: i64,
    ) -> Result<AutoVerifyRowOutcome, StoreError> {
        let tx = self.write_tx()?;
        let Some(ev_row) = load_evidence_row(&tx, version_id, ord)? else {
            return Ok(AutoVerifyRowOutcome::Skipped);
        };
        if ev_row.source_state == SourceState::Purged {
            return Ok(AutoVerifyRowOutcome::Skipped);
        }
        let Some(ver) = load_version(&tx, version_id)? else {
            return Ok(AutoVerifyRowOutcome::Skipped);
        };
        let Some(mem) = load_memory(&tx, &ver.memory_id)? else {
            return Ok(AutoVerifyRowOutcome::Skipped);
        };

        let ctx = AutoVerifyCtx {
            mem: &mem,
            ver: &ver,
            ev_row: &ev_row,
            ord,
            search_on_invalidation,
            allow_age_out,
            now_ms,
        };

        match ev_row.source_state {
            SourceState::Purged => Ok(AutoVerifyRowOutcome::Skipped),
            // §3.9: `ambiguous` is never automatically retried; a human resolves it.
            SourceState::Ambiguous => Ok(AutoVerifyRowOutcome::Unchanged),
            SourceState::Matched => auto_verify_matched_row_tx(tx, &ctx),
            SourceState::Pending | SourceState::Unmatched | SourceState::Stale => {
                auto_verify_search_row_tx(tx, &ctx)
            }
        }
    }
}

struct AutoVerifyCtx<'a> {
    mem: &'a MemoryRow,
    ver: &'a VersionRow,
    ev_row: &'a EvidenceRow,
    ord: i64,
    search_on_invalidation: bool,
    allow_age_out: bool,
    now_ms: i64,
}

impl AutoVerifyCtx<'_> {
    fn is_effective(&self) -> bool {
        self.mem.effective_version_id.as_deref() == Some(self.ver.id.as_str())
    }

    fn is_effective_verbatim(&self) -> bool {
        self.is_effective() && self.mem.effective_basis == Some(EffectiveBasis::HumanVerbatim)
    }

    fn is_effective_approved(&self) -> bool {
        self.is_effective() && self.mem.effective_basis == Some(EffectiveBasis::HumanApproved)
    }

    fn search_eligible(&self) -> bool {
        let is_dismissed_head =
            self.mem.head_version_id == self.ver.id && self.mem.head_state == HeadState::Dismissed;
        self.mem.archived_at.is_none() && self.mem.superseded_by.is_none() && !is_dismissed_head
    }
}

#[cfg(test)]
fn commit_verify_stamp_refresh_tx(
    tx: Transaction<'_>,
    mem: &MemoryRow,
    ver: &VersionRow,
    ord: i64,
    verdict: Verdict,
    is_effective_verbatim: bool,
    now_ms: i64,
) -> Result<VerifyEvidenceOutcome, StoreError> {
    let Verdict {
        event_id,
        stamp,
        span,
        decision,
    } = verdict;
    let denial_json = serialize_denial_reasons(&decision.reasons)?;
    update_matched_evidence(
        &tx,
        &MatchedEvidenceUpdate {
            version_id: &ver.id,
            ord,
            event_id: &event_id,
            stamp: &stamp,
            span,
            denial_reasons_json: &denial_json,
            gate_version: decision.gate_version,
            checked_at: now_ms,
        },
    )?;
    if is_effective_verbatim {
        let commit_seq = append_change_log(&tx, "memory", &mem.id, "upsert")?;
        tx.commit()?;
        return Ok(VerifyEvidenceOutcome::RefreshedValid {
            memory_id: MemoryId::from_raw(mem.id.clone()),
            version_id: VersionId::from_raw(ver.id.clone()),
            commit_seq,
        });
    }
    Ok(finish_candidate_promotion_tx(tx, mem, ver, &decision, now_ms)?.detail)
}

fn auto_verify_matched_row_tx(
    tx: Transaction<'_>,
    ctx: &AutoVerifyCtx<'_>,
) -> Result<AutoVerifyRowOutcome, StoreError> {
    let is_effective_verbatim = ctx.is_effective_verbatim();
    match classify_current_binding(&tx, ctx.mem, ctx.ver, ctx.ev_row, is_effective_verbatim)? {
        CurrentBindingStatus::StillValid => Ok(AutoVerifyRowOutcome::StillValid),
        CurrentBindingStatus::StillValidNeedsRepoint { preferred_event_id } => {
            commit_repoint_event_id_tx(
                tx,
                &ctx.mem.id,
                &ctx.ver.id,
                ctx.ord,
                &preferred_event_id,
                ctx.now_ms,
            )?;
            Ok(AutoVerifyRowOutcome::StillValid)
        }
        CurrentBindingStatus::StampChangedStillValid { verdict } => Ok(commit_recheck_refresh_tx(
            tx,
            &RecheckRefreshArgs {
                mem: ctx.mem,
                ver: ctx.ver,
                ord: ctx.ord,
                verdict: &verdict,
                is_effective: ctx.is_effective(),
                now_ms: ctx.now_ms,
            },
        )?
        .outcome),
        CurrentBindingStatus::Invalidated { denial_reasons } => {
            if ctx.search_on_invalidation && ctx.search_eligible() {
                match find_candidate_events(
                    &tx,
                    &ctx.ver.quote_origin(ctx.mem),
                    ctx.ev_row.quote.as_deref(),
                )? {
                    CandidateSearchResult::Unique(testimony) => {
                        return Ok(apply_matched_testimony_tx(
                            tx,
                            ctx.mem,
                            ctx.ver,
                            ctx.ev_row,
                            ctx.ord,
                            &testimony,
                            is_effective_verbatim,
                            ctx.now_ms,
                        )?
                        .outcome);
                    }
                    CandidateSearchResult::Multiple => {
                        return Ok(apply_non_match_evidence_tx(
                            tx,
                            ctx.mem,
                            ctx.ver,
                            ctx.ev_row,
                            ctx.ord,
                            SourceState::Ambiguous,
                            ctx.now_ms,
                        )?
                        .outcome);
                    }
                    CandidateSearchResult::None => {}
                }
            }
            Ok(commit_recheck_invalidation_tx(
                tx,
                &RecheckInvalidationArgs {
                    mem: ctx.mem,
                    ver: ctx.ver,
                    ord: ctx.ord,
                    denial_reasons: &denial_reasons,
                    is_effective_verbatim,
                    is_effective_approved: ctx.is_effective_approved(),
                    now_ms: ctx.now_ms,
                },
            )?
            .outcome)
        }
        CurrentBindingStatus::NeverBound | CurrentBindingStatus::AlreadyInvalidated => {
            Ok(AutoVerifyRowOutcome::Unchanged)
        }
    }
}

fn auto_verify_search_row_tx(
    tx: Transaction<'_>,
    ctx: &AutoVerifyCtx<'_>,
) -> Result<AutoVerifyRowOutcome, StoreError> {
    if !ctx.search_eligible() {
        return Ok(AutoVerifyRowOutcome::Unchanged);
    }
    match find_candidate_events(
        &tx,
        &ctx.ver.quote_origin(ctx.mem),
        ctx.ev_row.quote.as_deref(),
    )? {
        CandidateSearchResult::Unique(testimony) => Ok(apply_matched_testimony_tx(
            tx,
            ctx.mem,
            ctx.ver,
            ctx.ev_row,
            ctx.ord,
            &testimony,
            ctx.is_effective_verbatim(),
            ctx.now_ms,
        )?
        .outcome),
        CandidateSearchResult::Multiple => Ok(apply_non_match_evidence_tx(
            tx,
            ctx.mem,
            ctx.ver,
            ctx.ev_row,
            ctx.ord,
            SourceState::Ambiguous,
            ctx.now_ms,
        )?
        .outcome),
        CandidateSearchResult::None => {
            // §3.9: only periodic Sweep transitions >= 24h `pending` to `unmatched`;
            // overflow on `recorded_at + 24h` means the window has not elapsed.
            let aged_out = ctx.allow_age_out
                && ctx
                    .ver
                    .recorded_at
                    .checked_add(EVIDENCE_WINDOW_BEFORE_MS)
                    .is_some_and(|deadline| ctx.now_ms >= deadline);
            if ctx.ev_row.source_state == SourceState::Pending && aged_out {
                Ok(apply_non_match_evidence_tx(
                    tx,
                    ctx.mem,
                    ctx.ver,
                    ctx.ev_row,
                    ctx.ord,
                    SourceState::Unmatched,
                    ctx.now_ms,
                )?
                .outcome)
            } else if ctx.ev_row.source_state == SourceState::Pending {
                Ok(AutoVerifyRowOutcome::Pending)
            } else {
                Ok(AutoVerifyRowOutcome::Unchanged)
            }
        }
    }
}

/// Live §3.9 binding check reused by `purge` (`EvidenceBoundElsewhere`): returns
/// `true` iff `(version_id, ord)` is currently `matched` on a live event whose source
/// constraints, time window, quote match, and (for active `human_verbatim`) §3.1 text gate
/// STILL hold right now (read-only, zero writes).
pub(crate) fn is_evidence_binding_live_valid(
    conn: &Connection,
    version_id: &str,
    ord: i64,
) -> Result<bool, StoreError> {
    let Some(ev_row) = load_evidence_row(conn, version_id, ord)? else {
        return Ok(false);
    };
    let Some(ver) = load_version(conn, version_id)? else {
        return Ok(false);
    };
    let Some(mem) = load_memory(conn, &ver.memory_id)? else {
        return Ok(false);
    };
    let is_effective_verbatim = mem.effective_version_id.as_deref() == Some(ver.id.as_str())
        && mem.effective_basis == Some(EffectiveBasis::HumanVerbatim);
    Ok(matches!(
        classify_current_binding(conn, &mem, &ver, &ev_row, is_effective_verbatim)?,
        CurrentBindingStatus::StillValid
            | CurrentBindingStatus::StillValidNeedsRepoint { .. }
            | CurrentBindingStatus::StampChangedStillValid { .. }
    ))
}

/// Revoke a retained `HumanConfirmedCopy` memory whose current `effective` version relied
/// on `human_verbatim` and just lost its evidence during `purge` (§3.10).
/// Reuses `revoke_effective_in_tx` (clears `effective`, clears `pinned_at`, writes daemon
/// revoke review, and restores `head` if `head` was a different dismissed version).
pub(crate) fn revoke_effective_for_purged_evidence(
    tx: &Transaction<'_>,
    memory_id: &str,
    now_ms: i64,
) -> Result<bool, StoreError> {
    let Some(mem) = load_memory(tx, memory_id)? else {
        return Ok(false);
    };
    if mem.effective_basis != Some(EffectiveBasis::HumanVerbatim) {
        return Ok(false);
    }
    let Some(eff_vid) = mem.effective_version_id.as_deref() else {
        return Ok(false);
    };
    let Some(eff_ver) = load_version(tx, eff_vid)? else {
        return Ok(false);
    };
    revoke_effective_in_tx(tx, &mem, &eff_ver, "daemon", None, now_ms)?;
    Ok(true)
}

struct VersionEditMetadata {
    origin_project_id: Option<String>,
    valid_from: Option<i64>,
    valid_to: Option<i64>,
    expires_at: Option<i64>,
}

fn load_version_edit_metadata(
    conn: &Connection,
    memory_id: &str,
    version_id: &str,
) -> Result<Option<VersionEditMetadata>, StoreError> {
    conn.query_row(
        "SELECT origin_project_id, valid_from, valid_to, expires_at
         FROM memory_versions
         WHERE memory_id = ?1 AND id = ?2",
        params![memory_id, version_id],
        |r| {
            Ok(VersionEditMetadata {
                origin_project_id: r.get(0)?,
                valid_from: r.get(1)?,
                valid_to: r.get(2)?,
                expires_at: r.get(3)?,
            })
        },
    )
    .optional()
    .map_err(StoreError::from)
}

fn load_version_ref_inputs(
    conn: &Connection,
    version_id: &str,
) -> Result<Vec<MemoryRefInput>, StoreError> {
    let mut stmt = conn.prepare(
        "SELECT kind, value
         FROM memory_refs
         WHERE version_id = ?1
         ORDER BY kind ASC, value ASC",
    )?;
    let rows = stmt.query_map(params![version_id], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (kind_s, value) = row?;
        let kind = parse_stored::<RefKind>(&kind_s, "memory_refs.kind")?;
        out.push(MemoryRefInput { kind, value });
    }
    Ok(out)
}
