//! Shared RPC protocol envelopes, selectors, and `bootstrap` / `open` payloads (§3.14).

use serde::{Deserialize, Serialize};

use crate::api::read::{MemoryDetail, OpenEventsOutcome};
use crate::ids::{EventId, MemoryId, ProjectId, SessionId, VersionId};

/// Wire protocol version checked on first connection to `memoryd` (§3.14).
pub const RPC_VERSION: u32 = 1;

/// Response returned by `GET /v1/hello`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HelloResponse {
    pub service: String,
    pub version: String,
    pub rpc_version: u32,
    pub store_schema_version: u32,
    pub sqlite_version: String,
    pub pid: u32,
}

/// Request sent to `POST /v1/shutdown` when a newer client replaces an older daemon (§3.14).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ShutdownRequest {
    pub client_rpc_version: u32,
}

/// Response returned by `POST /v1/shutdown` and `POST /v1/human/shutdown`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShutdownResponse {
    pub accepted: bool,
}

/// Empty JSON object `{}` used for parameterless POST routes (`/v1/human/status`, `/v1/human/scan`, etc.).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EmptyRequest {}

/// Fixed-message error body returned by `memoryd` on HTTP 4xx/5xx (§3.14).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErrorBody {
    pub code: String,
    pub message: String,
}

/// Wire error envelope: `{ "error": { "code": "...", "message": "..." } }` (§3.14).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErrorEnvelope {
    pub error: ErrorBody,
}

/// Project selector for read operations (`recall`), supporting `Current`, `Global`, `All`, or explicit `Id` (§3.14).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", content = "detail", rename_all = "snake_case")]
pub enum ReadProjectSelector {
    #[default]
    Current,
    Global,
    All,
    Id(ProjectId),
}

/// Project selector for `bootstrap` and `remember`, where `All` is not meaningful (§3.14).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", content = "detail", rename_all = "snake_case")]
pub enum BootstrapProjectSelector {
    #[default]
    Current,
    Global,
    Id(ProjectId),
}

/// Target for `open`: either an L2 memory (optional specific version) or an L1 conversation window (§3.14).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "outcome",
    content = "detail",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum OpenTarget {
    Memory {
        memory_id: MemoryId,
        #[serde(default)]
        version_id: Option<VersionId>,
    },
    Events {
        event_id: EventId,
        #[serde(default)]
        session_id: Option<SessionId>,
        #[serde(default)]
        before: usize,
        #[serde(default)]
        after: usize,
        #[serde(default)]
        text_from: usize,
    },
}

/// Business outcome of `open` for both memory and transcript targets (§3.14).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "outcome", content = "detail", rename_all = "snake_case")]
pub enum OpenOutcome {
    Memory(Box<MemoryDetail>),
    Events(OpenEventsOutcome),
    MemoryNotFound,
    VersionNotFound,
    /// The selected memory version was dismissed by a human and is hidden from agents.
    VersionDismissed,
}

/// Response returned by `/v1/agent/bootstrap` and `/v1/human/bootstrap`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BootstrapResponse {
    pub text: String,
    pub project_id: Option<ProjectId>,
    pub estimated_tokens: usize,
}

/// Response returned by `/v1/agent/page` and `/v1/human/page` (§9).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PageResponse {
    pub text: String,
    pub project_id: Option<ProjectId>,
    pub project_name: Option<String>,
    pub entry_count: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_reviews: Option<usize>,
    pub estimated_tokens: usize,
}
