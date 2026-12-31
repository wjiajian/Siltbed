//! Wire-serializable request, plan, report, outcome types, and `plan_token` for `undo-session`
//! (`PHASE_1B_PLAN.md` §2.4).

use serde::{Deserialize, Serialize};

use crate::api::memory::ValidationFailure;
use crate::api::serde_ext::encode_hex32;
use crate::hash::CanonicalHasher;
use crate::ids::{MemoryId, VersionId};
use crate::model::{EffectiveBasis, HeadState};

const DOMAIN_UNDO_PLAN_TOKEN: &str = "siltbed:undo_plan_token:v2";

/// Request payload for `POST /v1/human/undo_session_plan`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HumanUndoSessionPlanRequest {
    pub provider: String,
    pub native_session_id: String,
}

/// Request payload for `POST /v1/human/undo_session`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HumanUndoSessionRequest {
    pub provider: String,
    pub native_session_id: String,
    pub plan_token: String,
    #[serde(default)]
    pub reason: Option<String>,
}

/// Individual atomic undo step planned or executed on a memory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", content = "detail", rename_all = "snake_case")]
pub enum UndoAction {
    /// Revoke an unconfirmed agent-written `effective` version (`actor = human`).
    RevokeEffective { version_id: VersionId },
    /// Archive a memory whose entire version chain from `head` belongs to the undone session.
    Archive { head_version_id: VersionId },
    /// Dismiss a `proposed` head belonging to the undone session.
    DismissHead { version_id: VersionId },
    /// Append a `proposed` compensating version copying `source_version_id` on top of `base_version_id`.
    WriteCompensatingVersion {
        base_version_id: VersionId,
        source_version_id: VersionId,
    },
    /// Clear `superseded_by` on a memory superseded via an agent `apply_supersede` from the undone session.
    RestoreSuperseded {
        superseded_by: MemoryId,
        head_version_id: VersionId,
    },
}

/// Reason a memory touched by (or superseded by) the session is left untouched.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UndoSkipReason {
    /// Human-authored or human-confirmed (`approve` / `pin`) version is never undone.
    HumanConfirmed,
    /// A later version from outside the undone session is now `head` (and `effective` is unaffected).
    LaterVersion,
    /// Memory is already archived.
    AlreadyArchived,
    /// Memory is already superseded by another memory that is not being undone here.
    AlreadySuperseded,
    /// The session's `head` version was already dismissed and no other action applies.
    AlreadyDismissed,
    /// Restoring a superseded memory would collide with an active memory holding the same `topic_key`.
    TopicConflict,
}

impl UndoSkipReason {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::HumanConfirmed => "human_confirmed",
            Self::LaterVersion => "later_version",
            Self::AlreadyArchived => "already_archived",
            Self::AlreadySuperseded => "already_superseded",
            Self::AlreadyDismissed => "already_dismissed",
            Self::TopicConflict => "topic_conflict",
        }
    }
}

/// Planned undo actions for one memory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UndoMemoryPlan {
    pub memory_id: MemoryId,
    /// Display title for preview only (never hashed into `plan_token`).
    pub title: String,
    /// Observed `head_version_id` when planning (hashed into `plan_token`).
    pub head_version_id: VersionId,
    /// Observed `head_state` when planning (hashed into `plan_token`).
    pub head_state: HeadState,
    /// Observed `effective_version_id` when planning (hashed into `plan_token`).
    #[serde(default)]
    pub effective_version_id: Option<VersionId>,
    /// Observed `effective_basis` when planning (hashed into `plan_token`).
    #[serde(default)]
    pub effective_basis: Option<EffectiveBasis>,
    /// Observed `pinned_at` timestamp when planning (hashed into `plan_token`).
    #[serde(default)]
    pub pinned_at: Option<i64>,
    /// Observed `archived_at` timestamp when planning (hashed into `plan_token`).
    #[serde(default)]
    pub archived_at: Option<i64>,
    /// Observed `superseded_by` memory ID when planning (hashed into `plan_token`).
    #[serde(default)]
    pub superseded_by: Option<MemoryId>,
    /// Latest `memory_reviews.seq` observed on this memory when planning (hashed into `plan_token`).
    #[serde(default)]
    pub latest_review_seq: Option<i64>,
    /// Ordered steps that will execute on this memory.
    pub actions: Vec<UndoAction>,
    /// True when undo writes a `proposed` compensating version that must be re-approved in `silt review`.
    pub needs_approval: bool,
    /// True when this memory's undone session version(s) came from background reflection (§10.2).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub background: bool,
}

/// Untouched memory surfaced in the preview with the reason it will not be modified.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UndoSkippedMemory {
    pub memory_id: MemoryId,
    /// Display title for preview only (never hashed into `plan_token`).
    pub title: String,
    pub reason: UndoSkipReason,
    /// Observed `head_version_id` when planning (hashed into `plan_token`).
    pub head_version_id: VersionId,
    /// Observed `head_state` when planning (hashed into `plan_token`).
    pub head_state: HeadState,
    /// Observed `effective_version_id` when planning (hashed into `plan_token`).
    #[serde(default)]
    pub effective_version_id: Option<VersionId>,
    /// Observed `effective_basis` when planning (hashed into `plan_token`).
    #[serde(default)]
    pub effective_basis: Option<EffectiveBasis>,
    /// Observed `pinned_at` timestamp when planning (hashed into `plan_token`).
    #[serde(default)]
    pub pinned_at: Option<i64>,
    /// Observed `archived_at` timestamp when planning (hashed into `plan_token`).
    #[serde(default)]
    pub archived_at: Option<i64>,
    /// Observed `superseded_by` memory ID when planning (hashed into `plan_token`).
    #[serde(default)]
    pub superseded_by: Option<MemoryId>,
    /// Latest `memory_reviews.seq` observed on this memory when planning (hashed into `plan_token`).
    #[serde(default)]
    pub latest_review_seq: Option<i64>,
    /// True when this skipped memory's session version(s) came from background reflection (§10.2).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub background: bool,
}

/// Dry-run preview produced by `TruthStore::plan_undo_session`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UndoPlan {
    pub plan_token: String,
    pub provider: String,
    pub native_session_id: String,
    pub memories: Vec<UndoMemoryPlan>,
    pub skipped: Vec<UndoSkippedMemory>,
    pub needs_approval_count: usize,
}

/// Compute the canonical SHA-256 hex token binding the target session, every planned memory's
/// full observed state and actions, and every skipped memory's full observed state and reason.
///
/// Display titles are deliberately excluded from the token.
pub fn compute_undo_plan_token(plan: &UndoPlan) -> String {
    let mut h = CanonicalHasher::new(DOMAIN_UNDO_PLAN_TOKEN);
    h.update_str(&plan.provider);
    h.update_str(&plan.native_session_id);
    h.update_u64(u64::try_from(plan.needs_approval_count).unwrap_or(u64::MAX));

    h.update_list_len(plan.memories.len());
    for item in &plan.memories {
        h.update_str(item.memory_id.as_str());
        h.update_str(item.head_version_id.as_str());
        h.update_str(item.head_state.as_str());
        h.update_opt_str(item.effective_version_id.as_ref().map(VersionId::as_str));
        h.update_opt_str(item.effective_basis.map(EffectiveBasis::as_str));
        h.update_opt_i64(item.pinned_at);
        h.update_opt_i64(item.archived_at);
        h.update_opt_str(item.superseded_by.as_ref().map(MemoryId::as_str));
        h.update_opt_i64(item.latest_review_seq);
        h.update_bool(item.needs_approval);
        h.update_list_len(item.actions.len());
        for action in &item.actions {
            match action {
                UndoAction::RevokeEffective { version_id } => {
                    h.update_str("revoke_effective");
                    h.update_str(version_id.as_str());
                }
                UndoAction::Archive { head_version_id } => {
                    h.update_str("archive");
                    h.update_str(head_version_id.as_str());
                }
                UndoAction::DismissHead { version_id } => {
                    h.update_str("dismiss_head");
                    h.update_str(version_id.as_str());
                }
                UndoAction::WriteCompensatingVersion {
                    base_version_id,
                    source_version_id,
                } => {
                    h.update_str("write_compensating_version");
                    h.update_str(base_version_id.as_str());
                    h.update_str(source_version_id.as_str());
                }
                UndoAction::RestoreSuperseded {
                    superseded_by,
                    head_version_id,
                } => {
                    h.update_str("restore_superseded");
                    h.update_str(superseded_by.as_str());
                    h.update_str(head_version_id.as_str());
                }
            }
        }
    }

    h.update_list_len(plan.skipped.len());
    for item in &plan.skipped {
        h.update_str(item.memory_id.as_str());
        h.update_str(item.reason.as_str());
        h.update_str(item.head_version_id.as_str());
        h.update_str(item.head_state.as_str());
        h.update_opt_str(item.effective_version_id.as_ref().map(VersionId::as_str));
        h.update_opt_str(item.effective_basis.map(EffectiveBasis::as_str));
        h.update_opt_i64(item.pinned_at);
        h.update_opt_i64(item.archived_at);
        h.update_opt_str(item.superseded_by.as_ref().map(MemoryId::as_str));
        h.update_opt_i64(item.latest_review_seq);
    }

    encode_hex32(&h.finalize())
}

/// Outcome of `TruthStore::plan_undo_session`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", content = "detail", rename_all = "snake_case")]
pub enum UndoSessionPlanOutcome {
    Planned(UndoPlan),
    NothingToUndo {
        #[serde(default)]
        skipped: Vec<UndoSkippedMemory>,
    },
    ValidationFailed(ValidationFailure),
}

/// Per-memory execution result inside [`UndoSessionReport`] (contains no titles or text).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UndoMemoryResult {
    pub memory_id: MemoryId,
    pub actions: Vec<UndoAction>,
    #[serde(default)]
    pub compensating_version_id: Option<VersionId>,
    pub needs_approval: bool,
    /// True when this memory's undone session version(s) came from background reflection (§10.2).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub background: bool,
}

/// Execution report returned by `TruthStore::undo_session` (contains no titles or text).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UndoSessionReport {
    pub provider: String,
    pub native_session_id: String,
    pub revoked_count: usize,
    pub archived_count: usize,
    pub dismissed_count: usize,
    pub compensated_count: usize,
    pub restored_count: usize,
    pub needs_approval_count: usize,
    pub results: Vec<UndoMemoryResult>,
    pub skipped_count: usize,
    pub commit_seq: Option<i64>,
}

/// Business outcome of `TruthStore::undo_session`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", content = "detail", rename_all = "snake_case")]
pub enum UndoSessionOutcome {
    Undone(UndoSessionReport),
    /// Re-planning inside the write transaction produced a different `plan_token`; zero writes.
    PlanChanged(UndoPlan),
    NothingToUndo {
        #[serde(default)]
        skipped: Vec<UndoSkippedMemory>,
    },
    ValidationFailed(ValidationFailure),
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_plan() -> UndoPlan {
        UndoPlan {
            plan_token: String::new(),
            provider: "claude_code".to_string(),
            native_session_id: "sess-1".to_string(),
            memories: vec![UndoMemoryPlan {
                memory_id: MemoryId::from_raw("m-1"),
                title: "Original title".to_string(),
                head_version_id: VersionId::from_raw("v-2"),
                head_state: HeadState::Active,
                effective_version_id: Some(VersionId::from_raw("v-2")),
                effective_basis: Some(EffectiveBasis::HumanVerbatim),
                pinned_at: None,
                archived_at: None,
                superseded_by: None,
                latest_review_seq: Some(11),
                actions: vec![
                    UndoAction::RevokeEffective {
                        version_id: VersionId::from_raw("v-2"),
                    },
                    UndoAction::DismissHead {
                        version_id: VersionId::from_raw("v-2"),
                    },
                    UndoAction::WriteCompensatingVersion {
                        base_version_id: VersionId::from_raw("v-2"),
                        source_version_id: VersionId::from_raw("v-1"),
                    },
                ],
                needs_approval: true,
                background: false,
            }],
            skipped: vec![UndoSkippedMemory {
                memory_id: MemoryId::from_raw("m-2"),
                title: "Confirmed title".to_string(),
                reason: UndoSkipReason::HumanConfirmed,
                head_version_id: VersionId::from_raw("v-9"),
                head_state: HeadState::Active,
                effective_version_id: Some(VersionId::from_raw("v-9")),
                effective_basis: Some(EffectiveBasis::HumanApproved),
                pinned_at: Some(500),
                archived_at: None,
                superseded_by: None,
                latest_review_seq: Some(22),
                background: false,
            }],
            needs_approval_count: 1,
        }
    }

    #[test]
    fn plan_token_excludes_titles_but_binds_full_state_and_actions() {
        let base = sample_plan();
        let t_base = compute_undo_plan_token(&base);
        assert_eq!(t_base.len(), 64);

        let mut diff_title = base.clone();
        diff_title.memories[0].title = "Completely different title".to_string();
        diff_title.skipped[0].title = "Another skipped title".to_string();
        assert_eq!(compute_undo_plan_token(&diff_title), t_base);

        let mut diff_ver = base.clone();
        diff_ver.memories[0].actions[2] = UndoAction::WriteCompensatingVersion {
            base_version_id: VersionId::from_raw("v-2"),
            source_version_id: VersionId::from_raw("v-other"),
        };
        assert_ne!(compute_undo_plan_token(&diff_ver), t_base);

        let mut diff_head = base.clone();
        diff_head.memories[0].head_version_id = VersionId::from_raw("v-3");
        assert_ne!(compute_undo_plan_token(&diff_head), t_base);

        let mut diff_head_state = base.clone();
        diff_head_state.memories[0].head_state = HeadState::Dismissed;
        assert_ne!(compute_undo_plan_token(&diff_head_state), t_base);

        let mut diff_basis = base.clone();
        diff_basis.memories[0].effective_basis = Some(EffectiveBasis::HumanApproved);
        assert_ne!(compute_undo_plan_token(&diff_basis), t_base);

        let mut diff_pin = base.clone();
        diff_pin.memories[0].pinned_at = Some(999);
        assert_ne!(compute_undo_plan_token(&diff_pin), t_base);

        let mut diff_arch = base.clone();
        diff_arch.memories[0].archived_at = Some(1234);
        assert_ne!(compute_undo_plan_token(&diff_arch), t_base);

        let mut diff_sup = base.clone();
        diff_sup.memories[0].superseded_by = Some(MemoryId::from_raw("m-99"));
        assert_ne!(compute_undo_plan_token(&diff_sup), t_base);

        let mut diff_seq = base.clone();
        diff_seq.memories[0].latest_review_seq = Some(12);
        assert_ne!(compute_undo_plan_token(&diff_seq), t_base);

        let mut diff_skipped_ver = base.clone();
        diff_skipped_ver.skipped[0].head_version_id = VersionId::from_raw("v-10");
        assert_ne!(compute_undo_plan_token(&diff_skipped_ver), t_base);

        let mut diff_skipped_state = base.clone();
        diff_skipped_state.skipped[0].head_state = HeadState::Dismissed;
        assert_ne!(compute_undo_plan_token(&diff_skipped_state), t_base);

        let mut diff_skipped_basis = base.clone();
        diff_skipped_basis.skipped[0].effective_basis = None;
        assert_ne!(compute_undo_plan_token(&diff_skipped_basis), t_base);

        let mut diff_skipped_pin = base.clone();
        diff_skipped_pin.skipped[0].pinned_at = None;
        assert_ne!(compute_undo_plan_token(&diff_skipped_pin), t_base);

        let mut diff_skipped_arch = base.clone();
        diff_skipped_arch.skipped[0].archived_at = Some(777);
        assert_ne!(compute_undo_plan_token(&diff_skipped_arch), t_base);

        let mut diff_skipped_sup = base.clone();
        diff_skipped_sup.skipped[0].superseded_by = Some(MemoryId::from_raw("m-88"));
        assert_ne!(compute_undo_plan_token(&diff_skipped_sup), t_base);

        let mut diff_skipped_seq = base.clone();
        diff_skipped_seq.skipped[0].latest_review_seq = Some(23);
        assert_ne!(compute_undo_plan_token(&diff_skipped_seq), t_base);

        let mut diff_session = base;
        diff_session.native_session_id = "sess-2".to_string();
        assert_ne!(compute_undo_plan_token(&diff_session), t_base);
    }

    #[test]
    fn undo_wire_types_round_trip_and_reject_unknown_request_fields() {
        let mut plan = sample_plan();
        plan.plan_token = compute_undo_plan_token(&plan);

        let plan_outcome = UndoSessionPlanOutcome::Planned(plan.clone());
        let json = serde_json::to_string(&plan_outcome).unwrap();
        let parsed: UndoSessionPlanOutcome = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, plan_outcome);

        let exec_outcome = UndoSessionOutcome::PlanChanged(plan);
        let json = serde_json::to_string(&exec_outcome).unwrap();
        let parsed: UndoSessionOutcome = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, exec_outcome);

        let bad_req = r#"{"provider":"claude_code","native_session_id":"s1","extra":1}"#;
        assert!(serde_json::from_str::<HumanUndoSessionPlanRequest>(bad_req).is_err());

        let bad_exec = r#"{"provider":"claude_code","native_session_id":"s1","plan_token":"aa","actor":"human"}"#;
        assert!(serde_json::from_str::<HumanUndoSessionRequest>(bad_exec).is_err());
    }
}
