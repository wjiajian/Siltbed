//! What `open`, `status` and the project list return.

use serde::{Deserialize, Serialize};

use crate::api::serde_ext;
use crate::ids::{EventId, MemoryId, ProjectId, SessionId, VersionId};
use crate::ingest::ProjectAliasKind;
use crate::model::{
    AuthorKind, Category, EffectiveBasis, HeadState, Lifecycle, ProjectKind, RefKind, Scope,
    SourceState, Stance, TranscriptRole,
};

/// The most versions listed next to the opened one.
pub const MAX_OTHER_VERSIONS: usize = 50;
/// The most messages returned on each side of the opened one.
pub const MAX_NEIGHBOR_EVENTS: usize = 20;
pub const MAX_NEIGHBOR_CHARS: usize = 2_000;
pub const MAX_OPEN_EVENT_CHARS: usize = 20_000;

/// One memory with the full text of one of its versions.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MemoryDetail {
    pub memory_id: MemoryId,
    pub scope: Scope,
    pub project_id: Option<ProjectId>,
    pub lifecycle: Lifecycle,
    pub topic_key: Option<String>,
    pub head_version_id: VersionId,
    pub head_state: HeadState,
    pub effective_version_id: Option<VersionId>,
    pub effective_basis: Option<EffectiveBasis>,
    pub superseded_by: Option<MemoryId>,
    pub pinned_at: Option<i64>,
    pub archived_at: Option<i64>,
    pub version: VersionDetail,
    /// The version may not be taken for something that the user confirmed.
    pub unverified: bool,
    /// The other versions, newest first, at most [`MAX_OTHER_VERSIONS`].
    pub other_versions: Vec<VersionMeta>,
    pub other_versions_total: usize,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VersionDetail {
    pub meta: VersionMeta,
    /// What an approval of this version has to repeat.
    #[serde(with = "serde_ext::hex32")]
    pub content_hash: [u8; 32],
    pub title: String,
    pub body: String,
    pub reason: String,
    pub refs: Vec<MemoryRef>,
    pub evidence: Vec<EvidenceBrief>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VersionMeta {
    pub version_id: VersionId,
    pub category: Category,
    pub stance: Stance,
    pub author_kind: AuthorKind,
    pub recorded_at: i64,
    pub valid_from: Option<i64>,
    pub valid_to: Option<i64>,
    pub expires_at: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryRef {
    pub kind: RefKind,
    pub value: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvidenceBrief {
    pub ord: i64,
    pub quote: Option<String>,
    pub event_id: Option<EventId>,
    pub source_state: SourceState,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OpenEventsRequest {
    pub event_id: EventId,
    /// Which of the sessions that contain the message to show; `None` prefers an uninherited one.
    pub session_id: Option<SessionId>,
    pub before: usize,
    pub after: usize,
    /// Where to start in the text of the opened message, in characters.
    pub text_from: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", content = "detail", rename_all = "snake_case")]
pub enum OpenEventsOutcome {
    Found(Box<EventWindow>),
    EventNotFound,
    /// The message is not part of the requested session.
    NotInSession,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventWindow {
    pub session_id: SessionId,
    pub provider: String,
    pub native_session_id: String,
    pub project_id: Option<ProjectId>,
    /// In the order of the conversation, neither including the opened message.
    pub before: Vec<EventText>,
    pub event: EventText,
    pub after: Vec<EventText>,
}

/// A message, or the part of it that fits.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventText {
    pub event_id: EventId,
    pub ordinal: i64,
    pub role: TranscriptRole,
    pub author_kind: AuthorKind,
    pub occurred_at: Option<i64>,
    pub text: String,
    /// Where `text` starts in the whole message, in characters.
    pub text_from: usize,
    pub total_chars: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoreStatus {
    pub sources: usize,
    pub sessions: usize,
    pub events: usize,
    pub active_memories: usize,
    pub pending_reviews: usize,
    pub issues: Vec<IssueCount>,
    pub latest_seq: i64,
    pub verified_seq: i64,
    pub purge_cleanup_pending: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IssueCount {
    pub code: String,
    pub count: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectSummary {
    pub project_id: ProjectId,
    pub name: String,
    pub kind: ProjectKind,
    pub merged_into: Option<ProjectId>,
    pub path_aliases: Vec<ProjectPathAlias>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectPathAlias {
    pub kind: ProjectAliasKind,
    pub path: String,
}
