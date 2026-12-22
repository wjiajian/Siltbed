//! Pure-function trust gate enforcing separation between immediate search (`recall`)
//! and automatic prompt injection (`bootstrap`).

use crate::model::{AuthorKind, EffectiveBasis, Lifecycle, Scope, SourceState};

/// Minimum non-whitespace character count for a human quote to qualify for `human_verbatim`.
/// Guards against trivial affirmations like "ok" / "好的" being attached to arbitrary summaries.
pub const MIN_VERBATIM_QUOTE_CHARS: usize = 8;

/// Actor issuing a memory write or archive action.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteActor {
    Human,
    Agent,
}

/// Inputs to the pure bootstrap eligibility gate for a newly written L2 version.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BootstrapCandidate<'a> {
    pub scope: Scope,
    pub lifecycle: Lifecycle,
    pub actor: WriteActor,
    pub source_state: SourceState,
    pub evidence_author: Option<AuthorKind>,
    pub quote: Option<&'a str>,
    pub quote_overlaps_pasted_span: bool,
    pub body_matches_verbatim_quote: bool,
    pub allow_global_policy_override: bool,
}

/// Decision produced by the trust gate for a newly created memory version.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BootstrapEligibility {
    /// May become `effective_version_id` immediately under the given basis.
    Eligible(EffectiveBasis),
    /// Only metadata (origin, timestamp, branch, id) may appear in `bootstrap`; body requires `open`.
    MetadataOnlyHandoff,
    /// Remains `proposed`: immediately searchable via `recall`, never auto-injected into `bootstrap`.
    ProposedOnly,
}

/// Evaluate whether a memory version may automatically enter `bootstrap`.
pub fn evaluate_bootstrap_eligibility(c: &BootstrapCandidate<'_>) -> BootstrapEligibility {
    if c.lifecycle == Lifecycle::Handoff && c.actor == WriteActor::Agent {
        return BootstrapEligibility::MetadataOnlyHandoff;
    }

    if c.actor == WriteActor::Human {
        return BootstrapEligibility::Eligible(EffectiveBasis::HumanApproved);
    }

    match c.scope {
        Scope::Global => {
            if c.allow_global_policy_override {
                BootstrapEligibility::Eligible(EffectiveBasis::PolicyOverride)
            } else {
                BootstrapEligibility::ProposedOnly
            }
        }
        Scope::Project => {
            let quote_long_enough = c.quote.is_some_and(|q| {
                q.chars().filter(|ch| !ch.is_whitespace()).count() >= MIN_VERBATIM_QUOTE_CHARS
            });

            if c.source_state == SourceState::Matched
                && c.evidence_author == Some(AuthorKind::Human)
                && !c.quote_overlaps_pasted_span
                && quote_long_enough
                && c.body_matches_verbatim_quote
            {
                BootstrapEligibility::Eligible(EffectiveBasis::HumanVerbatim)
            } else {
                BootstrapEligibility::ProposedOnly
            }
        }
    }
}

/// Result of checking whether an actor may archive or supersede an existing memory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArchivePolicyOutcome {
    /// Apply archive immediately.
    ApplyArchive,
    /// Record an archive proposal without deactivating the human-verified memory.
    ProposeArchiveOnly,
    /// Hard-rejected (e.g. target memory is `pinned`).
    RejectedPinned,
}

/// Evaluate archive authorization against `pinned` and human verification state.
pub fn evaluate_archive_policy(
    actor: WriteActor,
    is_pinned: bool,
    has_human_effective_version: bool,
) -> ArchivePolicyOutcome {
    if is_pinned && actor == WriteActor::Agent {
        return ArchivePolicyOutcome::RejectedPinned;
    }
    if actor == WriteActor::Agent && has_human_effective_version {
        return ArchivePolicyOutcome::ProposeArchiveOnly;
    }
    ArchivePolicyOutcome::ApplyArchive
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base_agent_project_candidate<'a>() -> BootstrapCandidate<'a> {
        BootstrapCandidate {
            scope: Scope::Project,
            lifecycle: Lifecycle::Durable,
            actor: WriteActor::Agent,
            source_state: SourceState::Matched,
            evidence_author: Some(AuthorKind::Human),
            quote: Some("禁止直接 push main，所有改动必须走 PR"),
            quote_overlaps_pasted_span: false,
            body_matches_verbatim_quote: true,
            allow_global_policy_override: false,
        }
    }

    #[test]
    fn quote_spoofing_cannot_enter_bootstrap() {
        let mut c = base_agent_project_candidate();
        c.body_matches_verbatim_quote = false;
        assert_eq!(
            evaluate_bootstrap_eligibility(&c),
            BootstrapEligibility::ProposedOnly
        );
    }

    #[test]
    fn short_affirmation_quote_cannot_enter_bootstrap() {
        let mut c = base_agent_project_candidate();
        c.quote = Some("好的");
        assert_eq!(
            evaluate_bootstrap_eligibility(&c),
            BootstrapEligibility::ProposedOnly
        );
    }

    #[test]
    fn pasted_span_quote_cannot_enter_bootstrap() {
        let mut c = base_agent_project_candidate();
        c.quote_overlaps_pasted_span = true;
        assert_eq!(
            evaluate_bootstrap_eligibility(&c),
            BootstrapEligibility::ProposedOnly
        );
    }

    #[test]
    fn non_human_author_cannot_enter_bootstrap() {
        let mut c = base_agent_project_candidate();
        c.evidence_author = Some(AuthorKind::Agent);
        assert_eq!(
            evaluate_bootstrap_eligibility(&c),
            BootstrapEligibility::ProposedOnly
        );
    }

    #[test]
    fn verified_human_verbatim_project_instruction_is_eligible() {
        let c = base_agent_project_candidate();
        assert_eq!(
            evaluate_bootstrap_eligibility(&c),
            BootstrapEligibility::Eligible(EffectiveBasis::HumanVerbatim)
        );
    }

    #[test]
    fn global_agent_write_never_uses_human_verbatim() {
        let mut c = base_agent_project_candidate();
        c.scope = Scope::Global;
        assert_eq!(
            evaluate_bootstrap_eligibility(&c),
            BootstrapEligibility::ProposedOnly
        );

        c.allow_global_policy_override = true;
        assert_eq!(
            evaluate_bootstrap_eligibility(&c),
            BootstrapEligibility::Eligible(EffectiveBasis::PolicyOverride)
        );
    }

    #[test]
    fn handoff_from_agent_injects_metadata_only() {
        let mut c = base_agent_project_candidate();
        c.lifecycle = Lifecycle::Handoff;
        assert_eq!(
            evaluate_bootstrap_eligibility(&c),
            BootstrapEligibility::MetadataOnlyHandoff
        );
    }

    #[test]
    fn pinned_and_verified_memories_resist_agent_archiving() {
        assert_eq!(
            evaluate_archive_policy(WriteActor::Agent, true, true),
            ArchivePolicyOutcome::RejectedPinned
        );
        assert_eq!(
            evaluate_archive_policy(WriteActor::Agent, false, true),
            ArchivePolicyOutcome::ProposeArchiveOnly
        );
        assert_eq!(
            evaluate_archive_policy(WriteActor::Agent, false, false),
            ArchivePolicyOutcome::ApplyArchive
        );
        assert_eq!(
            evaluate_archive_policy(WriteActor::Human, true, true),
            ArchivePolicyOutcome::ApplyArchive
        );
    }
}
