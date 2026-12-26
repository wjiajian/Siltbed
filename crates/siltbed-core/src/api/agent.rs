//! Strictly scoped Agent RPC request types (§3.14).
//!
//! All types in this module use `#[serde(deny_unknown_fields)]` and deliberately omit
//! privileged fields (`actor`, `allow_global_policy_override`, `include_human_only_states`,
//! `dismissed`, `supersede_decision`, etc.). The daemon unconditionally sets `actor = Agent`.

use serde::{Deserialize, Serialize};

use crate::api::limits::DEFAULT_RECALL_LIMIT;
use crate::api::memory::MemoryRefInput;
use crate::api::rpc::{BootstrapProjectSelector, OpenTarget, ReadProjectSelector};
use crate::ids::{MemoryId, VersionId};
use crate::model::{AgentAccessMode, Category, Lifecycle, Scope, Stance};
use crate::recall::RecallLayer;

const fn default_recall_layer() -> RecallLayer {
    RecallLayer::All
}

const fn default_recall_limit() -> usize {
    DEFAULT_RECALL_LIMIT
}

const fn default_lifecycle() -> Lifecycle {
    Lifecycle::Durable
}

const fn default_stance() -> Stance {
    Stance::Affirmed
}

const fn default_confidence() -> f64 {
    1.0
}

/// Caller-supplied local context carried on every Agent RPC request (§3.14).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentContext {
    pub provider: String,
    #[serde(default)]
    pub native_session_id: Option<String>,
    #[serde(default)]
    pub t3_thread_id: Option<String>,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub git_remote: Option<String>,
    #[serde(default)]
    pub git_common_dir: Option<String>,
    #[serde(default)]
    pub git_branch: Option<String>,
}

/// Real caller workspace identity carried separately from any target `project` selector so remote
/// embedding egress checks verify the caller's actual workspace (§4.7).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CallerIdentity {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_remote: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_common_dir: Option<String>,
}

/// Request payload for `POST /v1/agent/bootstrap`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentBootstrapRequest {
    pub context: AgentContext,
    #[serde(default)]
    pub project: BootstrapProjectSelector,
    #[serde(default)]
    pub token_budget: Option<usize>,
}

/// Request payload for `POST /v1/agent/page` (§9.3).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentPageRequest {
    pub context: AgentContext,
    #[serde(default)]
    pub project: BootstrapProjectSelector,
    #[serde(default)]
    pub token_budget: Option<usize>,
}

/// Request payload for `POST /v1/agent/recall`.
///
/// Excludes the current session's transcript by default unless `include_current_session` is true (§3.14).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentRecallRequest {
    pub context: AgentContext,
    #[serde(default)]
    pub queries: Vec<String>,
    #[serde(default = "default_recall_layer")]
    pub layer: RecallLayer,
    #[serde(default)]
    pub project: ReadProjectSelector,
    #[serde(default)]
    pub after: Option<i64>,
    #[serde(default)]
    pub before: Option<i64>,
    #[serde(default)]
    pub as_of: Option<i64>,
    #[serde(default)]
    pub include_current_session: bool,
    #[serde(default = "default_recall_limit")]
    pub limit: usize,
    #[serde(default)]
    pub cursor: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caller: Option<CallerIdentity>,
}

/// Request payload for `POST /v1/agent/open`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentOpenRequest {
    pub context: AgentContext,
    pub target: OpenTarget,
}

/// Request payload for `POST /v1/agent/remember`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentRememberRequest {
    pub context: AgentContext,
    pub scope: Scope,
    #[serde(default)]
    pub project: BootstrapProjectSelector,
    #[serde(default = "default_lifecycle")]
    pub lifecycle: Lifecycle,
    #[serde(default)]
    pub topic_key: Option<String>,
    #[serde(default)]
    pub memory_id: Option<MemoryId>,
    #[serde(default)]
    pub expected_version: Option<VersionId>,
    #[serde(default)]
    pub supersedes_memory_id: Option<MemoryId>,
    pub category: Category,
    #[serde(default = "default_stance")]
    pub stance: Stance,
    pub title: String,
    pub body: String,
    pub reason: String,
    #[serde(default)]
    pub quote: Option<String>,
    #[serde(default)]
    pub refs: Vec<MemoryRefInput>,
    #[serde(default = "default_confidence")]
    pub confidence: f64,
    #[serde(default)]
    pub valid_from: Option<i64>,
    #[serde(default)]
    pub valid_to: Option<i64>,
    #[serde(default)]
    pub expires_at: Option<i64>,
    #[serde(default)]
    pub idempotency_key: Option<String>,
}

/// Request payload for `POST /v1/agent/archive`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentArchiveRequest {
    pub context: AgentContext,
    pub memory_id: MemoryId,
    #[serde(default)]
    pub expected_version: Option<VersionId>,
    pub reason: String,
}

/// Response payload for `POST /v1/agent/access` (§3.5).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentAccessResponse {
    pub agent_mode: AgentAccessMode,
}
