//! Flat, strictly validated MCP tool parameter types with JSON Schema generation (§3.15).

use schemars::JsonSchema;
use serde::Deserialize;
use siltbed_core::api::memory::MemoryRefInput;
use siltbed_core::model::{Category, Lifecycle, RefKind, Scope, Stance};
use siltbed_core::recall::RecallLayer;
use siltbed_core::time::parse_rfc3339_ms;

/// Parameters for the `bootstrap` MCP tool.
#[derive(Debug, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BootstrapParams {
    /// Target scope: `current` (default), `global`, a project ID, or an absolute workspace path.
    #[serde(default)]
    pub project: Option<String>,
    /// Optional token budget for the rendered `<siltbed_memory>` block (default 800, max 32000).
    #[serde(default)]
    pub token_budget: Option<usize>,
}

/// Parameters for the `page` MCP tool (§9.3).
#[derive(Debug, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PageParams {
    /// Target scope: `current` (default), `global`, a project ID, or an absolute workspace path.
    #[serde(default)]
    pub project: Option<String>,
    /// Optional token budget for the rendered `<siltbed_memory>` project page (default 4000, max 12000).
    #[serde(default)]
    pub token_budget: Option<usize>,
}

/// Layer filter for `recall`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RecallLayerParam {
    /// Search both refined L2 memories and L1 conversation transcripts.
    All,
    /// Search only refined L2 memories.
    Refined,
    /// Search only L1 conversation transcripts.
    Transcripts,
}

impl From<RecallLayerParam> for RecallLayer {
    fn from(value: RecallLayerParam) -> Self {
        match value {
            RecallLayerParam::All => Self::All,
            RecallLayerParam::Refined => Self::Refined,
            RecallLayerParam::Transcripts => Self::Transcripts,
        }
    }
}

/// Parameters for the `recall` MCP tool.
#[derive(Debug, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RecallParams {
    /// Search queries (0-8 strings). Prefer pairing a query in the user's language with one using English keywords or identifiers. Omit or leave empty to list recent items.
    #[serde(default)]
    pub queries: Vec<String>,
    /// Layer to search: `all` (default), `refined`, or `transcripts`.
    #[serde(default)]
    pub layer: Option<RecallLayerParam>,
    /// Project filter: `current` (default), `global`, `all`, a project ID, or an absolute workspace path.
    #[serde(default)]
    pub project: Option<String>,
    /// Only include items at or after this UTC timestamp (RFC 3339 or `YYYY-MM-DD`).
    #[serde(default)]
    pub after: Option<String>,
    /// Only include items strictly before this UTC timestamp (RFC 3339 or `YYYY-MM-DD`).
    #[serde(default)]
    pub before: Option<String>,
    /// Evaluate memory validity as of this UTC timestamp (RFC 3339 or `YYYY-MM-DD`).
    #[serde(default)]
    pub as_of: Option<String>,
    /// Whether to include transcripts from the current session (default false).
    #[serde(default)]
    pub include_current_session: bool,
    /// Maximum number of hits to return per page (1-50, default 20).
    #[serde(default)]
    pub limit: Option<usize>,
    /// Opaque pagination cursor returned by a previous `recall` call.
    #[serde(default)]
    pub cursor: Option<String>,
}

/// Parameters for the `open` MCP tool (provide exactly one of `memory_id` or `event_id`).
#[derive(Debug, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct OpenParams {
    /// ID of the L2 memory to expand (mutually exclusive with `event_id`).
    #[serde(default)]
    pub memory_id: Option<String>,
    /// Optional specific version ID to inspect when opening a memory (defaults to effective, or head).
    #[serde(default)]
    pub version_id: Option<String>,
    /// ID of the L1 transcript event to expand (mutually exclusive with `memory_id`).
    #[serde(default)]
    pub event_id: Option<String>,
    /// Optional session ID when opening a transcript event shared across forked sessions.
    #[serde(default)]
    pub session_id: Option<String>,
    /// Number of preceding messages in the same session to include (0-20, default 0).
    #[serde(default)]
    pub before: Option<usize>,
    /// Number of following messages in the same session to include (0-20, default 0).
    #[serde(default)]
    pub after: Option<usize>,
    /// Character offset to resume reading a truncated memory or event body (default 0).
    #[serde(default)]
    pub text_from: Option<usize>,
}

/// Visibility scope for `remember`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ScopeParam {
    /// Applies to the resolved project workspace.
    Project,
    /// Applies across all projects.
    Global,
}

impl From<ScopeParam> for Scope {
    fn from(value: ScopeParam) -> Self {
        match value {
            ScopeParam::Project => Self::Project,
            ScopeParam::Global => Self::Global,
        }
    }
}

/// Taxonomy category for `remember`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CategoryParam {
    /// Standing user preference or style rule.
    Preference,
    /// Architectural or engineering decision.
    Decision,
    /// Durable technical or domain fact.
    Fact,
    /// Lesson learned from an incident or debugging session.
    Lesson,
    /// Repeatable workflow or operational procedure.
    Workflow,
}

impl From<CategoryParam> for Category {
    fn from(value: CategoryParam) -> Self {
        match value {
            CategoryParam::Preference => Self::Preference,
            CategoryParam::Decision => Self::Decision,
            CategoryParam::Fact => Self::Fact,
            CategoryParam::Lesson => Self::Lesson,
            CategoryParam::Workflow => Self::Workflow,
        }
    }
}

/// Lifecycle policy for `remember`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum LifecycleParam {
    /// Long-lived memory that persists until archived or superseded.
    Durable,
    /// Short-lived handoff note (defaults to 14-day expiry; only metadata is injected in bootstrap).
    Handoff,
}

impl From<LifecycleParam> for Lifecycle {
    fn from(value: LifecycleParam) -> Self {
        match value {
            LifecycleParam::Durable => Self::Durable,
            LifecycleParam::Handoff => Self::Handoff,
        }
    }
}

/// Epistemic stance for `remember`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum StanceParam {
    /// Endorsed rule, fact, or decision.
    Affirmed,
    /// Explicitly ruled-out approach so future sessions do not re-propose it.
    Rejected,
}

impl From<StanceParam> for Stance {
    fn from(value: StanceParam) -> Self {
        match value {
            StanceParam::Affirmed => Self::Affirmed,
            StanceParam::Rejected => Self::Rejected,
        }
    }
}

/// Reference kind for `remember.refs`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RefKindParam {
    Tag,
    File,
    Repo,
    Command,
    Symbol,
    Url,
}

impl From<RefKindParam> for RefKind {
    fn from(value: RefKindParam) -> Self {
        match value {
            RefKindParam::Tag => Self::Tag,
            RefKindParam::File => Self::File,
            RefKindParam::Repo => Self::Repo,
            RefKindParam::Command => Self::Command,
            RefKindParam::Symbol => Self::Symbol,
            RefKindParam::Url => Self::Url,
        }
    }
}

/// Typed reference attached to a remembered memory.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MemoryRefParam {
    /// Kind of reference (`tag`, `file`, `repo`, `command`, `symbol`, or `url`).
    pub kind: RefKindParam,
    /// Reference value (never include secrets).
    pub value: String,
}

impl From<MemoryRefParam> for MemoryRefInput {
    fn from(value: MemoryRefParam) -> Self {
        Self {
            kind: value.kind.into(),
            value: value.value,
        }
    }
}

/// Parameters for the `remember` MCP tool.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RememberParams {
    /// Short descriptive title (max 200 chars, no control characters).
    pub title: String,
    /// Full memory body (max 16 KiB). Never include passwords, tokens, or secrets.
    pub body: String,
    /// Visibility scope: `project` or `global`.
    pub scope: ScopeParam,
    /// Memory category: `preference`, `decision`, `fact`, `lesson`, or `workflow`.
    pub category: CategoryParam,
    /// Brief justification for storing or updating this memory (max 500 chars).
    pub reason: String,
    /// Target project: `current` (default), `global`, a project ID, or an absolute workspace path.
    #[serde(default)]
    pub project: Option<String>,
    /// Lifecycle policy: `durable` (default) or `handoff`.
    #[serde(default)]
    pub lifecycle: Option<LifecycleParam>,
    /// Epistemic stance: `affirmed` (default) or `rejected`.
    #[serde(default)]
    pub stance: Option<StanceParam>,
    /// Optional stable slug key (`[a-z0-9][a-z0-9._/-]{0,127}`) to group updates on one topic.
    #[serde(default)]
    pub topic_key: Option<String>,
    /// Existing memory ID when updating an existing memory (requires `expected_version`).
    #[serde(default)]
    pub memory_id: Option<String>,
    /// Current head version ID; required when updating an existing memory or reusing a `topic_key`.
    #[serde(default)]
    pub expected_version: Option<String>,
    /// Optional memory ID that this new memory supersedes.
    #[serde(default)]
    pub supersedes_memory_id: Option<String>,
    /// Exact verbatim sentence from the user's message when they explicitly ask to remember a rule (max 4 KiB).
    #[serde(default)]
    pub quote: Option<String>,
    /// Optional typed references (at most 32).
    #[serde(default)]
    pub refs: Vec<MemoryRefParam>,
    /// Optional confidence score in `[0.0, 1.0]` (default 1.0).
    #[serde(default)]
    pub confidence: Option<f64>,
    /// Optional UTC validity start time (RFC 3339 or `YYYY-MM-DD`).
    #[serde(default)]
    pub valid_from: Option<String>,
    /// Optional UTC exclusive validity end time (RFC 3339 or `YYYY-MM-DD`).
    #[serde(default)]
    pub valid_to: Option<String>,
    /// Optional UTC expiry time (RFC 3339 or `YYYY-MM-DD`).
    #[serde(default)]
    pub expires_at: Option<String>,
    /// Optional caller-chosen key making retries idempotent for 24 hours.
    #[serde(default)]
    pub idempotency_key: Option<String>,
}

/// Parameters for the `archive` MCP tool.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ArchiveParams {
    /// ID of the L2 memory to archive.
    pub memory_id: String,
    /// Current head version ID of the memory (required to prevent clobbering concurrent edits).
    pub expected_version: String,
    /// Brief explanation for archiving this memory (max 500 chars).
    pub reason: String,
}

/// Parse an RFC 3339 timestamp or a UTC `YYYY-MM-DD` date into Unix milliseconds (§3.15).
pub(crate) fn parse_timestamp_ms(raw: &str) -> Option<i64> {
    if let Some(ms) = parse_rfc3339_ms(raw) {
        return Some(ms);
    }
    if raw.len() == 10 {
        let midnight = format!("{raw}T00:00:00Z");
        return parse_rfc3339_ms(&midnight);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timestamp_parsing_accepts_rfc3339_and_date_only() {
        assert_eq!(parse_timestamp_ms("1970-01-01"), Some(0));
        assert_eq!(
            parse_timestamp_ms("2026-12-24"),
            parse_rfc3339_ms("2026-12-24T00:00:00Z")
        );
        assert_eq!(
            parse_timestamp_ms("2026-12-24T08:30:00+08:00"),
            parse_rfc3339_ms("2026-12-24T00:30:00Z")
        );
        assert_eq!(parse_timestamp_ms("2023-02-29"), None);
        assert_eq!(parse_timestamp_ms("not-a-date"), None);
        assert_eq!(parse_timestamp_ms(""), None);
    }

    #[test]
    fn unknown_fields_are_rejected_for_all_tool_params() {
        assert!(serde_json::from_str::<BootstrapParams>(r#"{"extra":1}"#).is_err());
        assert!(serde_json::from_str::<PageParams>(r#"{"extra":1}"#).is_err());
        assert!(serde_json::from_str::<RecallParams>(r#"{"extra":1}"#).is_err());
        assert!(serde_json::from_str::<OpenParams>(r#"{"extra":1}"#).is_err());
        assert!(
            serde_json::from_str::<RememberParams>(
                r#"{"title":"t","body":"b","scope":"global","category":"fact","reason":"r","actor":"human"}"#
            )
            .is_err()
        );
        assert!(
            serde_json::from_str::<ArchiveParams>(
                r#"{"memory_id":"m1","expected_version":"v1","reason":"r","force":true}"#
            )
            .is_err()
        );
    }

    #[test]
    fn recall_queries_schema_recommends_pairing_user_language_with_english_terms() {
        let schema = serde_json::to_value(schemars::schema_for!(RecallParams)).unwrap();
        let desc = schema["properties"]["queries"]["description"]
            .as_str()
            .expect("RecallParams.queries should have a description");
        assert!(desc.contains("user's language"), "unexpected desc: {desc}");
        assert!(desc.contains("English"), "unexpected desc: {desc}");
    }
}
