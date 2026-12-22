use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Coarse role recorded in a vendor transcript.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TranscriptRole {
    User,
    Assistant,
    System,
}

/// Verified or classified author of an L1 `MessageEvent`.
///
/// Protocol `role = user` does **not** imply `Human` (delegated prompts,
/// compaction summaries, and task notifications share the `user` transport role).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthorKind {
    Human,
    Agent,
    Harness,
    Compaction,
    Unknown,
}

/// How an event entered its originating session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OriginKind {
    Direct,
    Delegated,
    Unknown,
}

/// Kind of logical project container.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProjectKind {
    Repo,
    Dir,
    Unsorted,
}

/// Visibility scope of an L2 refined memory.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Scope {
    Global,
    Project,
}

/// Lifecycle policy of an L2 refined memory (orthogonal to `Scope`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Lifecycle {
    Durable,
    Handoff,
}

/// Fixed taxonomy of L2 refined memories.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Category {
    Preference,
    Decision,
    Fact,
    Lesson,
    Workflow,
}

/// Epistemic stance of an L2 memory version.
///
/// Separate from review state (`HeadState::Dismissed`): a `Rejected` stance records
/// an explicitly ruled-out approach so future sessions do not re-propose it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Stance {
    Affirmed,
    Rejected,
}

/// Review state of a memory's latest (`head`) version.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HeadState {
    Proposed,
    Active,
    Dismissed,
}

/// Basis authorizing a version to occupy `effective_version_id` (eligible for `bootstrap`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EffectiveBasis {
    HumanApproved,
    HumanVerbatim,
    PolicyOverride,
}

/// Verification state of an L2 -> L1 evidence link.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SourceState {
    Pending,
    Matched,
    Ambiguous,
    Unmatched,
    Stale,
    Purged,
}

/// Qualitative confidence band returned by `recall`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MatchQuality {
    Strong,
    Weak,
    None,
}

/// Typed exact-match reference attached to an L2 memory version (`memory_refs`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RefKind {
    Tag,
    File,
    Repo,
    Command,
    Symbol,
    Url,
}

/// Half-open validity interval `[valid_from, valid_to)` in UTC milliseconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ValidInterval {
    pub valid_from: Option<i64>,
    pub valid_to: Option<i64>,
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum DomainError {
    #[error(
        "invalid validity interval: valid_to ({valid_to}) must be strictly greater than valid_from ({valid_from})"
    )]
    InvalidValidInterval { valid_from: i64, valid_to: i64 },
    #[error("global scope memory cannot specify a project_id")]
    GlobalWithProjectId,
    #[error("project scope memory requires a project_id")]
    ProjectMissingProjectId,
    #[error("handoff memory requires expires_at")]
    HandoffMissingExpiry,
    #[error("memory title must not be empty")]
    EmptyTitle,
}

impl ValidInterval {
    pub fn new(valid_from: Option<i64>, valid_to: Option<i64>) -> Result<Self, DomainError> {
        if let (Some(from), Some(to)) = (valid_from, valid_to)
            && to <= from
        {
            return Err(DomainError::InvalidValidInterval {
                valid_from: from,
                valid_to: to,
            });
        }
        Ok(Self {
            valid_from,
            valid_to,
        })
    }

    /// Returns whether the fact is valid at timestamp `as_of_ms` under `[valid_from, valid_to)`.
    pub fn contains(&self, as_of_ms: i64) -> bool {
        let after_start = self.valid_from.is_none_or(|from| as_of_ms >= from);
        let before_end = self.valid_to.is_none_or(|to| as_of_ms < to);
        after_start && before_end
    }
}

/// Validate core scope/lifecycle/title invariants for a memory write.
pub fn validate_memory_envelope(
    scope: Scope,
    project_id: Option<&str>,
    lifecycle: Lifecycle,
    expires_at: Option<i64>,
    title: &str,
) -> Result<(), DomainError> {
    match (scope, project_id) {
        (Scope::Global, Some(_)) => return Err(DomainError::GlobalWithProjectId),
        (Scope::Project, None) => return Err(DomainError::ProjectMissingProjectId),
        _ => {}
    }
    if lifecycle == Lifecycle::Handoff && expires_at.is_none() {
        return Err(DomainError::HandoffMissingExpiry);
    }
    if title.trim().is_empty() {
        return Err(DomainError::EmptyTitle);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn valid_interval_is_half_open() {
        let interval = ValidInterval::new(Some(100), Some(200)).unwrap();
        assert!(!interval.contains(99));
        assert!(interval.contains(100));
        assert!(interval.contains(199));
        assert!(!interval.contains(200));
    }

    #[test]
    fn valid_interval_rejects_inverted_bounds() {
        assert_eq!(
            ValidInterval::new(Some(200), Some(200)),
            Err(DomainError::InvalidValidInterval {
                valid_from: 200,
                valid_to: 200,
            })
        );
        assert_eq!(
            ValidInterval::new(Some(300), Some(200)),
            Err(DomainError::InvalidValidInterval {
                valid_from: 300,
                valid_to: 200,
            })
        );
    }

    #[test]
    fn memory_envelope_enforces_scope_and_handoff_rules() {
        assert_eq!(
            validate_memory_envelope(Scope::Global, Some("proj-1"), Lifecycle::Durable, None, "t"),
            Err(DomainError::GlobalWithProjectId)
        );
        assert_eq!(
            validate_memory_envelope(Scope::Project, None, Lifecycle::Durable, None, "t"),
            Err(DomainError::ProjectMissingProjectId)
        );
        assert_eq!(
            validate_memory_envelope(
                Scope::Project,
                Some("proj-1"),
                Lifecycle::Handoff,
                None,
                "t"
            ),
            Err(DomainError::HandoffMissingExpiry)
        );
        assert_eq!(
            validate_memory_envelope(Scope::Global, None, Lifecycle::Durable, None, "   "),
            Err(DomainError::EmptyTitle)
        );
        assert!(
            validate_memory_envelope(
                Scope::Project,
                Some("proj-1"),
                Lifecycle::Handoff,
                Some(9_999),
                "handoff title"
            )
            .is_ok()
        );
    }
}
