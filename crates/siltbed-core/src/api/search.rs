//! Wire-serializable retrieval request and hit types (§3.6, §3.14).

use serde::{Deserialize, Serialize};

use crate::api::limits::DEFAULT_RECALL_LIMIT;
use crate::ids::{EventId, MemoryId, ProjectId, SessionId, VersionId};
use crate::model::{
    AuthorKind, Category, EffectiveBasis, HeadState, Lifecycle, MatchQuality, Scope, Stance,
    TranscriptRole,
};
use crate::recall::{
    ExcludeSession, RecallInvalidReason, RecallLayer, RecallProjectFilter, RecallTrustTier, Snippet,
};

const fn default_recall_layer() -> RecallLayer {
    RecallLayer::All
}

const fn default_recall_projects() -> RecallProjectFilter {
    RecallProjectFilter::All
}

const fn default_recall_limit() -> usize {
    DEFAULT_RECALL_LIMIT
}

/// Input specification for `recall` (§3.6).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecallRequest {
    #[serde(default)]
    pub queries: Vec<String>,
    #[serde(default = "default_recall_layer")]
    pub layer: RecallLayer,
    #[serde(default = "default_recall_projects")]
    pub projects: RecallProjectFilter,
    #[serde(default)]
    pub after: Option<i64>,
    #[serde(default)]
    pub before: Option<i64>,
    #[serde(default)]
    pub as_of: Option<i64>,
    #[serde(default)]
    pub include_human_only_states: bool,
    #[serde(default)]
    pub exclude_session: Option<ExcludeSession>,
    #[serde(default = "default_recall_limit")]
    pub limit: usize,
    #[serde(default)]
    pub cursor: Option<String>,
}

impl Default for RecallRequest {
    fn default() -> Self {
        Self {
            queries: Vec::new(),
            layer: RecallLayer::All,
            projects: RecallProjectFilter::All,
            after: None,
            before: None,
            as_of: None,
            include_human_only_states: false,
            exclude_session: None,
            limit: DEFAULT_RECALL_LIMIT,
            cursor: None,
        }
    }
}

/// Business outcome of `recall` (§2, §3.6).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "outcome", content = "detail", rename_all = "snake_case")]
pub enum RecallOutcome {
    Ok(RecallResult),
    InvalidRequest(RecallInvalidReason),
}

/// Successful retrieval or queryless enumeration result (§3.6, §4.6).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RecallResult {
    pub hits: Vec<RecallHit>,
    /// `None` when enumerating without queries; `Some(Strong | Weak | None)` for search queries.
    pub match_quality: Option<MatchQuality>,
    pub next_cursor: Option<String>,
    /// `max(change_log.seq) - index.applied_seq()` observed at the query snapshot.
    pub index_lag: i64,
    /// Project matched by `Current` or selected via `Id`; `None` for `Global`, `All`, or unrecognized `Current`.
    #[serde(default)]
    pub project_id: Option<ProjectId>,
    /// `None` when no embedding model is configured (or queryless enumeration); `Some(true)`
    /// when semantic vectors participated; `Some(false)` when search fell back to keywords only (§4.6).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub semantic: Option<bool>,
}

/// One scored or enumerated retrieval hit (§3.6).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RecallHit {
    pub item: RecallHitItem,
    pub score: f64,
    pub coverage: f64,
}

/// Payload of a single `recall` hit (L2 memory or L1 event, §3.6).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", content = "detail", rename_all = "snake_case")]
pub enum RecallHitItem {
    Memory(MemoryHit),
    Event(EventHit),
}

/// Re-hydrated L2 memory hit returned by `recall` (§3.6).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryHit {
    pub memory_id: MemoryId,
    pub version_id: VersionId,
    pub scope: Scope,
    pub project_id: Option<ProjectId>,
    pub title: String,
    pub category: Category,
    pub stance: Stance,
    pub lifecycle: Lifecycle,
    pub trust_tier: RecallTrustTier,
    pub head_state: HeadState,
    pub effective_basis: Option<EffectiveBasis>,
    pub pinned: bool,
    pub archived: bool,
    pub supersedes_memory_id: Option<MemoryId>,
    pub superseded_by: Option<MemoryId>,
    pub recorded_at: i64,
    pub snippet: Snippet,
}

/// Session membership metadata attached to an [`EventHit`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventSessionRef {
    pub session_id: SessionId,
    pub provider: String,
    pub native_session_id: String,
    pub project_id: Option<ProjectId>,
    pub ordinal: i64,
}

/// Re-hydrated L1 transcript event hit returned by `recall` (§3.6).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventHit {
    pub event_id: EventId,
    pub sessions: Vec<EventSessionRef>,
    pub role: TranscriptRole,
    pub author_kind: AuthorKind,
    pub occurred_at: Option<i64>,
    pub recorded_at: i64,
    pub snippet: Snippet,
}
