//! Independent UI-facing display and input types for Phase 3 D2: sessions, session events,
//! session memories, and search (§13.4).
//!
//! All text coming from the truth store is sanitized through [`crate::sanitize::sanitize_for_display`]
//! before entering these types, and every timestamp/ordinal field maps to TypeScript `number`
//! (never `bigint`).

use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};
use siltbed_core::api::human::{
    AddedKind, HumanSessionEventsRequest, HumanSessionMemoriesRequest, HumanSessionsRequest,
    HumanSessionsResponse, MemoryListCursor, OwnWords, OwnWordsPart, SessionEventCursor,
    SessionEventItem, SessionEventsOutcome, SessionEventsPage, SessionEventsPosition,
    SessionListCursor, SessionListItem, SessionMemoriesOutcome, SessionMemoriesPage,
    SessionMemoryEffectiveBody, SessionMemoryEvidence, SessionMemoryItem, SessionMemoryPlacement,
    SessionParentFilter, SessionTitleSource,
};
use siltbed_core::api::search::{
    EventHit, EventSessionRef, MemoryHit, RecallHitItem, RecallResult,
};
use siltbed_core::ids::{EventId, MemoryId, SessionId};
use siltbed_core::lexical::{FtsColumn, build_fts_query, tokenize};
use siltbed_core::model::{HeadState, MatchQuality, QuotedSpan, merge_quoted_spans};
use siltbed_core::recall::RecallLayer;

use crate::sanitize::sanitize_for_display;
use crate::types::{
    AuthorKindView, EffectiveBasisView, EvidenceSummaryView, HeadStateView, MemoryCategoryView,
    MemoryLifecycleView, MemoryListCursorView, MemoryListItemView, MemoryProjectFilterInput,
    MemoryScopeView, MemoryStanceView, PendingReviewItemView, TranscriptRoleView, next_text_from,
};

// ---------------------------------------------------------------------------
// Sessions list (`list_sessions`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum SessionTitleSourceView {
    Native,
    FirstHuman,
    None,
}

impl From<SessionTitleSource> for SessionTitleSourceView {
    fn from(value: SessionTitleSource) -> Self {
        match value {
            SessionTitleSource::Native => Self::Native,
            SessionTitleSource::FirstHuman => Self::FirstHuman,
            SessionTitleSource::None => Self::None,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SessionParentFilterInput {
    #[default]
    TopLevel,
    ChildrenOf {
        session_id: String,
    },
}

impl From<SessionParentFilterInput> for SessionParentFilter {
    fn from(value: SessionParentFilterInput) -> Self {
        match value {
            SessionParentFilterInput::TopLevel => Self::TopLevel,
            SessionParentFilterInput::ChildrenOf { session_id } => Self::ChildrenOf {
                session_id: SessionId::from_raw(session_id),
            },
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct SessionListCursorView {
    #[cfg_attr(test, ts(type = "number"))]
    pub sort_time: i64,
    pub session_id: String,
}

impl From<SessionListCursor> for SessionListCursorView {
    fn from(c: SessionListCursor) -> Self {
        Self {
            sort_time: c.sort_time,
            session_id: c.session_id.as_str().to_string(),
        }
    }
}

impl From<SessionListCursorView> for SessionListCursor {
    fn from(c: SessionListCursorView) -> Self {
        Self {
            sort_time: c.sort_time,
            session_id: SessionId::from_raw(c.session_id),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ListSessionsInput {
    #[serde(default)]
    pub project: Option<MemoryProjectFilterInput>,
    #[serde(default)]
    pub provider: Option<String>,
    #[serde(default)]
    #[cfg_attr(test, ts(type = "number | null"))]
    pub after: Option<i64>,
    #[serde(default)]
    #[cfg_attr(test, ts(type = "number | null"))]
    pub before: Option<i64>,
    #[serde(default)]
    pub parent: Option<SessionParentFilterInput>,
    #[serde(default)]
    pub limit: Option<usize>,
    #[serde(default)]
    pub cursor: Option<SessionListCursorView>,
    #[serde(default)]
    pub session_ids: Option<Vec<String>>,
}

impl From<ListSessionsInput> for HumanSessionsRequest {
    fn from(input: ListSessionsInput) -> Self {
        Self {
            project: input.project.map(Into::into),
            provider: input.provider,
            after: input.after,
            before: input.before,
            parent: input.parent.map(Into::into),
            limit: input.limit,
            cursor: input.cursor.map(Into::into),
            session_ids: input
                .session_ids
                .map(|ids| ids.into_iter().map(SessionId::from_raw).collect()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct SessionListItemView {
    pub session_id: String,
    pub provider: String,
    pub native_session_id: String,
    pub title: Option<String>,
    pub title_source: SessionTitleSourceView,
    pub project_id: Option<String>,
    #[cfg_attr(test, ts(type = "number | null"))]
    pub started_at: Option<i64>,
    #[cfg_attr(test, ts(type = "number | null"))]
    pub last_event_at: Option<i64>,
    pub event_count: usize,
    pub human_count: usize,
    pub child_count: usize,
    pub parent_session_id: Option<String>,
    pub memory_count: usize,
    pub pending_count: usize,
    pub text_purged: bool,
    pub hidden_chars: bool,
}

impl From<SessionListItem> for SessionListItemView {
    fn from(item: SessionListItem) -> Self {
        let (title, hidden_chars) = match item.title {
            Some(raw) => {
                let s = sanitize_for_display(&raw);
                (Some(s.text), s.hidden_chars)
            }
            None => (None, false),
        };
        Self {
            session_id: item.session_id.as_str().to_string(),
            provider: item.provider,
            native_session_id: item.native_session_id,
            title,
            title_source: item.title_source.into(),
            project_id: item.project_id.map(|id| id.as_str().to_string()),
            started_at: item.started_at,
            last_event_at: item.last_event_at,
            event_count: item.event_count,
            human_count: item.human_count,
            child_count: item.child_count,
            parent_session_id: item.parent_session_id.map(|id| id.as_str().to_string()),
            memory_count: item.memory_count,
            pending_count: item.pending_count,
            text_purged: item.text_purged,
            hidden_chars,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct SessionsPageView {
    pub items: Vec<SessionListItemView>,
    pub total: usize,
    pub next_cursor: Option<SessionListCursorView>,
}

impl From<HumanSessionsResponse> for SessionsPageView {
    fn from(resp: HumanSessionsResponse) -> Self {
        Self {
            items: resp.items.into_iter().map(Into::into).collect(),
            total: resp.total,
            next_cursor: resp.next_cursor.map(Into::into),
        }
    }
}

// ---------------------------------------------------------------------------
// Session events (`session_events`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct SessionEventCursorView {
    #[cfg_attr(test, ts(type = "number"))]
    pub ordinal: i64,
    pub event_id: String,
}

impl From<SessionEventCursorView> for SessionEventCursor {
    fn from(c: SessionEventCursorView) -> Self {
        Self {
            ordinal: c.ordinal,
            event_id: EventId::from_raw(c.event_id),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SessionEventsPositionInput {
    #[default]
    Start,
    End,
    Around {
        event_id: String,
    },
    After {
        cursor: SessionEventCursorView,
    },
    Before {
        cursor: SessionEventCursorView,
    },
}

impl From<SessionEventsPositionInput> for SessionEventsPosition {
    fn from(pos: SessionEventsPositionInput) -> Self {
        match pos {
            SessionEventsPositionInput::Start => Self::Start,
            SessionEventsPositionInput::End => Self::End,
            SessionEventsPositionInput::Around { event_id } => Self::Around {
                event_id: EventId::from_raw(event_id),
            },
            SessionEventsPositionInput::After { cursor } => Self::After {
                cursor: cursor.into(),
            },
            SessionEventsPositionInput::Before { cursor } => Self::Before {
                cursor: cursor.into(),
            },
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct SessionEventsInput {
    pub session_id: String,
    #[serde(default)]
    pub position: SessionEventsPositionInput,
    #[serde(default)]
    pub only_human: bool,
    #[serde(default)]
    pub limit: Option<usize>,
}

impl From<SessionEventsInput> for HumanSessionEventsRequest {
    fn from(input: SessionEventsInput) -> Self {
        Self {
            session_id: SessionId::from_raw(input.session_id),
            position: input.position.into(),
            only_human: input.only_human,
            limit: input.limit,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum AddedKindView {
    T3,
    Pasted,
    Tool,
}

impl From<AddedKind> for AddedKindView {
    fn from(kind: AddedKind) -> Self {
        match kind {
            AddedKind::T3 => Self::T3,
            AddedKind::Pasted => Self::Pasted,
            AddedKind::Tool => Self::Tool,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum OwnWordsPartView {
    Text {
        text: String,
        char_start: Option<usize>,
        char_end: Option<usize>,
        hidden_chars: bool,
    },
    Added {
        kind: AddedKindView,
        chars: usize,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct OwnWordsView {
    pub parts: Vec<OwnWordsPartView>,
    pub truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct SessionEventItemView {
    pub event_id: String,
    #[cfg_attr(test, ts(type = "number"))]
    pub ordinal: i64,
    pub role: TranscriptRoleView,
    pub author_kind: AuthorKindView,
    #[cfg_attr(test, ts(type = "number | null"))]
    pub occurred_at: Option<i64>,
    pub text: String,
    pub text_from: usize,
    pub total_chars: usize,
    /// Raw offset of the next unread slice, or `None` once the message is fully read. Sanitizing
    /// can shorten `text`, so the UI must not derive this from the displayed length.
    pub next_text_from: Option<usize>,
    pub inherited: bool,
    pub own_words: Option<OwnWordsView>,
    /// Whether the first-chunk `text` field itself had invisible characters stripped (§15.6.1).
    pub text_hidden_chars: bool,
    pub hidden_chars: bool,
}

fn sanitize_own_words(own_words: OwnWords) -> (Option<OwnWordsView>, bool) {
    let mut hidden_chars = false;
    let mut parts: Vec<OwnWordsPartView> = Vec::with_capacity(own_words.parts.len());
    let mut has_text = false;

    for part in own_words.parts {
        match part {
            OwnWordsPart::Text {
                text,
                char_start,
                char_end,
            } => {
                let cleaned = sanitize_for_display(&text);
                hidden_chars |= cleaned.hidden_chars;
                if !cleaned.text.trim().is_empty() {
                    has_text = true;
                    parts.push(OwnWordsPartView::Text {
                        text: cleaned.text,
                        char_start,
                        char_end,
                        hidden_chars: cleaned.hidden_chars,
                    });
                }
            }
            OwnWordsPart::Added { kind, chars } => {
                let view_kind = AddedKindView::from(kind);
                if let Some(OwnWordsPartView::Added {
                    kind: prev_kind,
                    chars: prev_chars,
                }) = parts.last_mut()
                    && *prev_kind == view_kind
                {
                    *prev_chars += chars;
                } else {
                    parts.push(OwnWordsPartView::Added {
                        kind: view_kind,
                        chars,
                    });
                }
            }
        }
    }

    if !has_text {
        return (None, hidden_chars);
    }

    (
        Some(OwnWordsView {
            parts,
            truncated: own_words.truncated,
        }),
        hidden_chars,
    )
}

impl From<SessionEventItem> for SessionEventItemView {
    fn from(item: SessionEventItem) -> Self {
        let text = sanitize_for_display(&item.text);
        let (own_words, own_words_hidden) = match item.own_words {
            Some(ow) => sanitize_own_words(ow),
            None => (None, false),
        };
        Self {
            event_id: item.event_id.as_str().to_string(),
            ordinal: item.ordinal,
            role: item.role.into(),
            author_kind: item.author_kind.into(),
            occurred_at: item.occurred_at,
            text: text.text,
            text_from: item.text_from,
            total_chars: item.total_chars,
            next_text_from: next_text_from(&item.text, item.text_from, item.total_chars),
            inherited: item.inherited,
            own_words,
            text_hidden_chars: text.hidden_chars,
            hidden_chars: text.hidden_chars || own_words_hidden,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct SessionEventsPageView {
    pub items: Vec<SessionEventItemView>,
    pub total: usize,
    pub human_total: usize,
    pub has_before: bool,
    pub has_after: bool,
    pub hidden_chars: bool,
}

impl From<SessionEventsPage> for SessionEventsPageView {
    fn from(page: SessionEventsPage) -> Self {
        let items: Vec<SessionEventItemView> = page.items.into_iter().map(Into::into).collect();
        let hidden_chars = items.iter().any(|it| it.hidden_chars);
        Self {
            items,
            total: page.total,
            human_total: page.human_total,
            has_before: page.has_before,
            has_after: page.has_after,
            hidden_chars,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(tag = "outcome", content = "detail", rename_all = "snake_case")]
pub enum SessionEventsOutcomeView {
    Found(SessionEventsPageView),
    SessionNotFound,
    EventNotInSession,
}

impl From<SessionEventsOutcome> for SessionEventsOutcomeView {
    fn from(outcome: SessionEventsOutcome) -> Self {
        match outcome {
            SessionEventsOutcome::Found(page) => Self::Found(page.into()),
            SessionEventsOutcome::SessionNotFound => Self::SessionNotFound,
            SessionEventsOutcome::EventNotInSession => Self::EventNotInSession,
        }
    }
}

// ---------------------------------------------------------------------------
// Session memories (`session_memories`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct SessionMemoriesInput {
    pub session_id: String,
    #[serde(default)]
    pub limit: Option<usize>,
    #[serde(default)]
    pub cursor: Option<MemoryListCursorView>,
}

impl From<SessionMemoriesInput> for HumanSessionMemoriesRequest {
    fn from(input: SessionMemoriesInput) -> Self {
        Self {
            session_id: SessionId::from_raw(input.session_id),
            limit: input.limit,
            cursor: input.cursor.map(|c| MemoryListCursor {
                recorded_at: c.recorded_at,
                memory_id: MemoryId::from_raw(c.memory_id),
            }),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct SessionMemoryEffectiveBodyView {
    pub version_id: String,
    pub body: String,
    pub hidden_chars: bool,
}

impl From<SessionMemoryEffectiveBody> for SessionMemoryEffectiveBodyView {
    fn from(eff: SessionMemoryEffectiveBody) -> Self {
        let body = sanitize_for_display(&eff.body);
        Self {
            version_id: eff.version_id.as_str().to_string(),
            body: body.text,
            hidden_chars: body.hidden_chars,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct SessionMemoryEvidenceView {
    pub evidence: EvidenceSummaryView,
    pub in_session: bool,
    #[cfg_attr(test, ts(type = "number | null"))]
    pub ordinal: Option<i64>,
}

impl From<SessionMemoryEvidence> for SessionMemoryEvidenceView {
    fn from(ev: SessionMemoryEvidence) -> Self {
        Self {
            evidence: ev.evidence.into(),
            in_session: ev.in_session,
            ordinal: ev.ordinal,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct SessionMemoryPlacementView {
    pub event_id: String,
    #[cfg_attr(test, ts(type = "number"))]
    pub ordinal: i64,
}

impl From<SessionMemoryPlacement> for SessionMemoryPlacementView {
    fn from(p: SessionMemoryPlacement) -> Self {
        Self {
            event_id: p.event_id.as_str().to_string(),
            ordinal: p.ordinal,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[allow(clippy::struct_excessive_bools)]
pub struct SessionMemoryItemView {
    pub memory: MemoryListItemView,
    pub body: String,
    pub is_head: bool,
    pub is_effective: bool,
    pub head_state: HeadStateView,
    pub submitted_here: bool,
    pub submitted_provider: Option<String>,
    pub submitted_native_session_id: Option<String>,
    pub effective_body: Option<SessionMemoryEffectiveBodyView>,
    pub evidence: Vec<SessionMemoryEvidenceView>,
    pub placement: Option<SessionMemoryPlacementView>,
    pub pending: Option<PendingReviewItemView>,
    pub hidden_chars: bool,
}

impl From<SessionMemoryItem> for SessionMemoryItemView {
    fn from(item: SessionMemoryItem) -> Self {
        let memory = MemoryListItemView::from(item.memory);
        let body = sanitize_for_display(&item.body);
        let effective_body = item
            .effective_body
            .map(SessionMemoryEffectiveBodyView::from);
        let evidence: Vec<SessionMemoryEvidenceView> =
            item.evidence.into_iter().map(Into::into).collect();
        let pending = item.pending.map(PendingReviewItemView::from);

        let hidden_chars = memory.hidden_chars
            || body.hidden_chars
            || effective_body.as_ref().is_some_and(|e| e.hidden_chars)
            || evidence.iter().any(|e| e.evidence.hidden_chars)
            || pending.as_ref().is_some_and(|p| p.hidden_chars);

        Self {
            memory,
            body: body.text,
            is_head: item.is_head,
            is_effective: item.is_effective,
            head_state: item.head_state.into(),
            submitted_here: item.submitted_here,
            submitted_provider: item.submitted_provider,
            submitted_native_session_id: item.submitted_native_session_id,
            effective_body,
            evidence,
            placement: item.placement.map(Into::into),
            pending,
            hidden_chars,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct SessionMemoriesPageView {
    pub items: Vec<SessionMemoryItemView>,
    pub total: usize,
    pub pending_total: usize,
    pub next_cursor: Option<MemoryListCursorView>,
}

impl From<SessionMemoriesPage> for SessionMemoriesPageView {
    fn from(page: SessionMemoriesPage) -> Self {
        Self {
            items: page.items.into_iter().map(Into::into).collect(),
            total: page.total,
            pending_total: page.pending_total,
            next_cursor: page.next_cursor.map(Into::into),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(tag = "outcome", content = "detail", rename_all = "snake_case")]
pub enum SessionMemoriesOutcomeView {
    Found(SessionMemoriesPageView),
    SessionNotFound,
}

impl From<SessionMemoriesOutcome> for SessionMemoriesOutcomeView {
    fn from(outcome: SessionMemoriesOutcome) -> Self {
        match outcome {
            SessionMemoriesOutcome::Found(page) => Self::Found(page.into()),
            SessionMemoriesOutcome::SessionNotFound => Self::SessionNotFound,
        }
    }
}

// ---------------------------------------------------------------------------
// Search (`search`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum SearchLayerInput {
    #[default]
    All,
    Memories,
    Conversations,
}

impl From<SearchLayerInput> for RecallLayer {
    fn from(layer: SearchLayerInput) -> Self {
        match layer {
            SearchLayerInput::All => Self::All,
            SearchLayerInput::Memories => Self::Refined,
            SearchLayerInput::Conversations => Self::Transcripts,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct SearchInput {
    pub query: String,
    #[serde(default)]
    pub layer: SearchLayerInput,
    #[serde(default)]
    pub project: MemoryProjectFilterInput,
    #[serde(default)]
    #[cfg_attr(test, ts(type = "number | null"))]
    pub after: Option<i64>,
    #[serde(default)]
    #[cfg_attr(test, ts(type = "number | null"))]
    pub before: Option<i64>,
    #[serde(default)]
    pub include_human_only_states: bool,
    #[serde(default)]
    pub cursor: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum SearchSemanticModeView {
    Disabled,
    Merged,
    KeywordFallback,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum SearchMatchQualityView {
    Strong,
    Weak,
    None,
}

impl From<MatchQuality> for SearchMatchQualityView {
    fn from(value: MatchQuality) -> Self {
        match value {
            MatchQuality::Strong => Self::Strong,
            MatchQuality::Weak => Self::Weak,
            MatchQuality::None => Self::None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum SearchMemoryDestinationView {
    PendingReviews,
    Memories,
}

/// Half-open Unicode scalar (`char`) range `[char_start, char_end)` inside a sanitized search
/// snippet (§13.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct SearchHighlightSpanView {
    pub char_start: usize,
    pub char_end: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct SearchMemoryHitView {
    pub memory_id: String,
    pub version_id: String,
    pub scope: MemoryScopeView,
    pub project_id: Option<String>,
    pub title: String,
    pub category: MemoryCategoryView,
    pub stance: MemoryStanceView,
    pub lifecycle: MemoryLifecycleView,
    pub head_state: HeadStateView,
    pub effective_basis: Option<EffectiveBasisView>,
    pub pinned: bool,
    pub archived: bool,
    pub superseded_by: Option<String>,
    #[cfg_attr(test, ts(type = "number"))]
    pub recorded_at: i64,
    pub snippet: String,
    pub highlights: Vec<SearchHighlightSpanView>,
    pub destination: SearchMemoryDestinationView,
    pub hidden_chars: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct SearchEventSessionView {
    pub session_id: String,
    pub provider: String,
    pub native_session_id: String,
    pub project_id: Option<String>,
    #[cfg_attr(test, ts(type = "number"))]
    pub ordinal: i64,
    pub session_title: Option<String>,
    pub session_title_source: SessionTitleSourceView,
    pub hidden_chars: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct SearchEventHitView {
    pub event_id: String,
    pub sessions: Vec<SearchEventSessionView>,
    pub role: TranscriptRoleView,
    pub author_kind: AuthorKindView,
    #[cfg_attr(test, ts(type = "number | null"))]
    pub occurred_at: Option<i64>,
    #[cfg_attr(test, ts(type = "number"))]
    pub recorded_at: i64,
    pub snippet: String,
    pub char_start: usize,
    pub char_end: usize,
    pub highlights: Vec<SearchHighlightSpanView>,
    /// Whether `snippet` itself had invisible characters stripped, independent of session titles (§15.6.1).
    pub snippet_hidden_chars: bool,
    pub hidden_chars: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(tag = "kind", content = "detail", rename_all = "snake_case")]
pub enum SearchHitView {
    Memory(SearchMemoryHitView),
    Event(SearchEventHitView),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct SearchResultView {
    pub hits: Vec<SearchHitView>,
    pub match_quality: Option<SearchMatchQualityView>,
    pub next_cursor: Option<String>,
    pub semantic_mode: SearchSemanticModeView,
    pub index_lagging: bool,
    #[cfg_attr(test, ts(type = "number"))]
    pub index_lag: i64,
}

/// Sanitized session title metadata resolved in one batch for event search hits.
pub(crate) struct ResolvedSessionTitle {
    pub(crate) title: Option<String>,
    pub(crate) title_source: SessionTitleSourceView,
    pub(crate) hidden_chars: bool,
}

impl SearchResultView {
    pub(crate) fn from_recall(
        result: RecallResult,
        query: &str,
        session_titles: &HashMap<String, ResolvedSessionTitle>,
    ) -> Self {
        let query_terms: HashSet<(FtsColumn, String)> = build_fts_query(query)
            .map(|q| {
                q.terms
                    .into_iter()
                    .map(|t| (t.column, t.term))
                    .collect::<HashSet<_>>()
            })
            .unwrap_or_default();

        let hits = result
            .hits
            .into_iter()
            .map(|hit| match hit.item {
                RecallHitItem::Memory(mem) => {
                    SearchHitView::Memory(build_memory_hit_view(mem, &query_terms))
                }
                RecallHitItem::Event(ev) => {
                    SearchHitView::Event(build_event_hit_view(ev, &query_terms, session_titles))
                }
            })
            .collect();

        let semantic_mode = match result.semantic {
            None => SearchSemanticModeView::Disabled,
            Some(true) => SearchSemanticModeView::Merged,
            Some(false) => SearchSemanticModeView::KeywordFallback,
        };

        Self {
            hits,
            match_quality: result.match_quality.map(Into::into),
            next_cursor: result.next_cursor,
            semantic_mode,
            index_lagging: result.index_lag > 0,
            index_lag: result.index_lag,
        }
    }
}

fn build_memory_hit_view(
    mem: MemoryHit,
    query_terms: &HashSet<(FtsColumn, String)>,
) -> SearchMemoryHitView {
    let title = sanitize_for_display(&mem.title);
    let snippet = sanitize_for_display(&mem.snippet.text);
    let highlights = compute_sanitized_highlights(&snippet.text, query_terms);
    let destination =
        if !mem.archived && mem.superseded_by.is_none() && mem.head_state == HeadState::Proposed {
            SearchMemoryDestinationView::PendingReviews
        } else {
            SearchMemoryDestinationView::Memories
        };

    SearchMemoryHitView {
        memory_id: mem.memory_id.as_str().to_string(),
        version_id: mem.version_id.as_str().to_string(),
        scope: mem.scope.into(),
        project_id: mem.project_id.map(|id| id.as_str().to_string()),
        title: title.text,
        category: mem.category.into(),
        stance: mem.stance.into(),
        lifecycle: mem.lifecycle.into(),
        head_state: mem.head_state.into(),
        effective_basis: mem.effective_basis.map(Into::into),
        pinned: mem.pinned,
        archived: mem.archived,
        superseded_by: mem.superseded_by.map(|id| id.as_str().to_string()),
        recorded_at: mem.recorded_at,
        snippet: snippet.text,
        highlights,
        destination,
        hidden_chars: title.hidden_chars || snippet.hidden_chars,
    }
}

fn build_event_hit_view(
    ev: EventHit,
    query_terms: &HashSet<(FtsColumn, String)>,
    session_titles: &HashMap<String, ResolvedSessionTitle>,
) -> SearchEventHitView {
    let snippet = sanitize_for_display(&ev.snippet.text);
    let highlights = compute_sanitized_highlights(&snippet.text, query_terms);
    let sessions: Vec<SearchEventSessionView> = ev
        .sessions
        .into_iter()
        .map(|s| build_event_session_view(s, session_titles))
        .collect();
    let hidden_chars = snippet.hidden_chars || sessions.iter().any(|s| s.hidden_chars);

    SearchEventHitView {
        event_id: ev.event_id.as_str().to_string(),
        sessions,
        role: ev.role.into(),
        author_kind: ev.author_kind.into(),
        occurred_at: ev.occurred_at,
        recorded_at: ev.recorded_at,
        snippet: snippet.text,
        char_start: ev.snippet.char_start,
        char_end: ev.snippet.char_end,
        highlights,
        snippet_hidden_chars: snippet.hidden_chars,
        hidden_chars,
    }
}

fn build_event_session_view(
    s: EventSessionRef,
    session_titles: &HashMap<String, ResolvedSessionTitle>,
) -> SearchEventSessionView {
    let sid = s.session_id.as_str().to_string();
    let (session_title, session_title_source, hidden_chars) = match session_titles.get(&sid) {
        Some(resolved) => (
            resolved.title.clone(),
            resolved.title_source,
            resolved.hidden_chars,
        ),
        None => (None, SessionTitleSourceView::None, false),
    };
    SearchEventSessionView {
        session_id: sid,
        provider: s.provider,
        native_session_id: s.native_session_id,
        project_id: s.project_id.map(|id| id.as_str().to_string()),
        ordinal: s.ordinal,
        session_title,
        session_title_source,
        hidden_chars,
    }
}

/// Recompute highlight spans directly on `sanitized_snippet` using the lexical tokenizer (§13.4).
///
/// Only emits spans whose exact UTF-8 byte offsets map cleanly onto valid char boundaries of
/// `sanitized_snippet`; merges overlapping/adjacent spans (e.g. CJK bigrams) in ascending order.
/// When no query term matches cleanly in `sanitized_snippet`, returns an empty vec rather than
/// guessing approximate offsets.
pub(crate) fn compute_sanitized_highlights(
    sanitized_snippet: &str,
    query_terms: &HashSet<(FtsColumn, String)>,
) -> Vec<SearchHighlightSpanView> {
    if sanitized_snippet.is_empty() || query_terms.is_empty() {
        return Vec::new();
    }

    let mut byte_offsets: Vec<usize> = sanitized_snippet.char_indices().map(|(i, _)| i).collect();
    let char_count = byte_offsets.len();
    byte_offsets.push(sanitized_snippet.len());

    let mut raw_spans: Vec<QuotedSpan> = Vec::new();
    for tok in tokenize(sanitized_snippet) {
        if !query_terms.contains(&(tok.column, tok.term)) {
            continue;
        }
        let Ok(char_start) = byte_offsets.binary_search(&tok.bytes.start) else {
            continue;
        };
        let Ok(char_end) = byte_offsets.binary_search(&tok.bytes.end) else {
            continue;
        };
        if char_start < char_end && char_end <= char_count {
            raw_spans.push(QuotedSpan::new(char_start, char_end));
        }
    }

    merge_quoted_spans(&raw_spans)
        .into_iter()
        .map(|s| SearchHighlightSpanView {
            char_start: s.char_start,
            char_end: s.char_end,
        })
        .collect()
}
