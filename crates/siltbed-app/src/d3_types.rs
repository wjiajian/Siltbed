//! Independent UI-facing display and input types for Phase 3 D3 Settings (§17.4, §18).
//!
//! Security & typing invariants:
//! - [`SecretInput`] never implements `Serialize`, redacts `Debug`, and volatile-zeroes its bytes
//!   on `Drop`.
//! - [`SetSourceDirInput`] deliberately has NO directory field so the webview can never supply an
//!   arbitrary path; directories are chosen exclusively through [`DirectoryPicker`] in Rust.
//! - Every timestamp, byte count, and integer count maps to TypeScript `number` (never `bigint`).
//! - External strings (project names, source display names, directories, URLs, model names) are
//!   sanitized through [`crate::sanitize::sanitize_for_display`] before returning to the UI.

use std::fmt;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;

use serde::{Deserialize, Serialize};
use siltbed_core::api::human::{
    EgressScopeStats, EmbeddingProjectBlockReason, EmbeddingProjectItem, EmbeddingQueryState,
    EmbeddingRemoteStatus, EmbeddingState, EmbeddingStatus, HumanEmbeddingProjectsResponse,
    MergedEmbeddingProject, SourceStatusItem,
};

use crate::error::{AppError, translate_error_code};
use crate::sanitize::sanitize_for_display;
use crate::types::AgentAccessModeView;

impl From<AgentAccessModeView> for siltbed_core::model::AgentAccessMode {
    fn from(value: AgentAccessModeView) -> Self {
        match value {
            AgentAccessModeView::Full => Self::Full,
            AgentAccessModeView::WriteOnly => Self::WriteOnly,
            AgentAccessModeView::HumanOnly => Self::HumanOnly,
        }
    }
}

// ---------------------------------------------------------------------------
// Drop-zeroing secret input (§17.4)
// ---------------------------------------------------------------------------

/// Write-only API key input passed from the UI to `silt embedding add --key-stdin` (§17.4).
///
/// Never implements `Serialize`, never prints its contents in `Debug`, and volatile-zeroes its
/// buffer on drop.
#[derive(Deserialize)]
#[serde(transparent)]
pub struct SecretInput {
    value: String,
}

impl SecretInput {
    pub fn new(value: String) -> Self {
        Self { value }
    }

    pub(crate) fn as_str(&self) -> &str {
        &self.value
    }
}

impl fmt::Debug for SecretInput {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SecretInput([REDACTED])")
    }
}

impl Drop for SecretInput {
    fn drop(&mut self) {
        // SAFETY: Setting every byte to 0 produces valid UTF-8 (all NULs) before `clear()`.
        #[allow(unsafe_code)]
        let bytes = unsafe { self.value.as_bytes_mut() };
        for byte in bytes {
            #[allow(unsafe_code)]
            unsafe {
                std::ptr::write_volatile(byte, 0);
            }
        }
        self.value.clear();
    }
}

// ---------------------------------------------------------------------------
// System directory picker trait (§17.4)
// ---------------------------------------------------------------------------

/// Result returned by the platform directory picker (`NSOpenPanel` on macOS, §17.4).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DirectoryPickOutcome {
    Selected(PathBuf),
    Cancelled,
    Unavailable,
}

/// Boxed future returned by [`DirectoryPicker::pick_directory`].
pub type DirectoryPickFuture<'a> = Pin<Box<dyn Future<Output = DirectoryPickOutcome> + Send + 'a>>;

/// Asynchronous native directory picker implemented by the desktop shell (§17.4).
///
/// The webview never passes a directory path directly; Rust invokes this picker starting at the
/// source's current directory (with hidden directories visible), canonicalizes the result, and
/// displays the exact canonical path inside the presence verification prompt.
pub trait DirectoryPicker: Send + Sync {
    fn pick_directory<'a>(&'a self, initial_dir: Option<&'a Path>) -> DirectoryPickFuture<'a>;
}

/// Fallback directory picker that always returns [`DirectoryPickOutcome::Unavailable`].
#[derive(Debug, Default)]
pub struct UnavailableDirectoryPicker;

impl DirectoryPicker for UnavailableDirectoryPicker {
    fn pick_directory<'a>(&'a self, _initial_dir: Option<&'a Path>) -> DirectoryPickFuture<'a> {
        Box::pin(async { DirectoryPickOutcome::Unavailable })
    }
}

// ---------------------------------------------------------------------------
// Agent access settings (§17.4)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ExpectedAccessPolicyInput {
    pub agent_mode: AgentAccessModeView,
    pub require_terminal: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct SetAccessPolicyInput {
    pub expected: ExpectedAccessPolicyInput,
    #[serde(default)]
    pub agent_mode: Option<AgentAccessModeView>,
    #[serde(default)]
    pub require_terminal: Option<bool>,
}

// ---------------------------------------------------------------------------
// Conversation sources (§17.4)
// ---------------------------------------------------------------------------

#[allow(clippy::struct_excessive_bools)]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct SourceStatusView {
    pub provider: String,
    pub display_name: String,
    pub enabled: bool,
    pub root_dir: Option<String>,
    pub is_default_dir: bool,
    pub dir_exists: bool,
    #[cfg_attr(test, ts(type = "number"))]
    pub sessions: usize,
    #[cfg_attr(test, ts(type = "number"))]
    pub events: usize,
    #[cfg_attr(test, ts(type = "number | null"))]
    pub last_ok_at: Option<i64>,
    #[cfg_attr(test, ts(type = "number"))]
    pub error_count: usize,
    #[cfg_attr(test, ts(type = "number"))]
    pub updated_at: i64,
    pub hidden_chars: bool,
}

impl From<SourceStatusItem> for SourceStatusView {
    fn from(item: SourceStatusItem) -> Self {
        let dn = sanitize_for_display(&item.display_name);
        let (root_dir, root_hidden) = match item.root_dir {
            Some(raw) => {
                let s = sanitize_for_display(&raw);
                (Some(s.text), s.hidden_chars)
            }
            None => (None, false),
        };
        Self {
            provider: item.provider,
            display_name: dn.text,
            enabled: item.enabled,
            root_dir,
            is_default_dir: item.is_default_dir,
            dir_exists: item.dir_exists,
            sessions: item.sessions,
            events: item.events,
            last_ok_at: item.last_ok_at,
            error_count: item.error_count,
            updated_at: item.updated_at,
            hidden_chars: dn.hidden_chars || root_hidden,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct SourcesView {
    pub sources: Vec<SourceStatusView>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ExpectedSourceStateInput {
    pub enabled: bool,
    #[serde(default)]
    pub root_dir: Option<String>,
    pub is_default_dir: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct SetSourceEnabledInput {
    pub provider: String,
    pub enabled: bool,
    pub expected: ExpectedSourceStateInput,
}

/// Input to open the native directory picker and update one source's directory (§17.4).
///
/// Deliberately contains NO `root_dir` field: the webview can never supply a directory path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct SetSourceDirInput {
    pub provider: String,
    pub expected: ExpectedSourceStateInput,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum SetSourceDirOutcomeView {
    Updated { source: SourceStatusView },
    Cancelled,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ResetSourceDirInput {
    pub provider: String,
    pub expected: ExpectedSourceStateInput,
}

// ---------------------------------------------------------------------------
// Semantic search catalog, status, download, and actions (§17.4, §18)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum EmbeddingConfigStateView {
    Absent,
    Off,
    Builtin,
    Remote,
    Invalid,
    Unreadable,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct EmbeddingConfigSummaryView {
    pub state: EmbeddingConfigStateView,
    pub reason: Option<String>,
    pub reason_message: Option<String>,
    pub active_profile: Option<String>,
    pub active_model: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ExpectedEmbeddingConfigInput {
    pub state: EmbeddingConfigStateView,
    #[serde(default)]
    pub active_profile: Option<String>,
    #[serde(default)]
    pub active_model: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum BuiltinModelFileStateView {
    Missing,
    Incomplete,
    Ready,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct BuiltinModelView {
    pub name: String,
    #[cfg_attr(test, ts(type = "number"))]
    pub dimensions: usize,
    #[cfg_attr(test, ts(type = "number"))]
    pub total_bytes: u64,
    #[cfg_attr(test, ts(type = "number"))]
    pub downloaded_bytes: u64,
    pub state: BuiltinModelFileStateView,
    pub in_use: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum RemoteKeyStateView {
    None,
    Ready,
    Missing,
    Unsafe,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct RemoteProfileView {
    pub profile: String,
    pub base_url: String,
    pub host: String,
    pub model: String,
    #[cfg_attr(test, ts(type = "number"))]
    pub dimensions: usize,
    pub min_similarity: f64,
    pub spec_id: String,
    pub key: RemoteKeyStateView,
    pub in_use: bool,
    pub consented: bool,
    #[serde(default)]
    #[cfg_attr(test, ts(as = "Option<bool>", optional))]
    pub old_key_retained: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct InvalidEmbeddingProfileView {
    pub name: String,
    pub reason: String,
    pub reason_message: String,
}

/// Content-free summary of active remote consent (no project names, §17.4).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct EmbeddingConsentSummaryView {
    pub spec_id: String,
    pub endpoint: String,
    pub model: String,
    #[cfg_attr(test, ts(type = "number"))]
    pub allowed_project_count: usize,
    pub include_events: bool,
    #[cfg_attr(test, ts(type = "number"))]
    pub revision: i64,
    #[cfg_attr(test, ts(type = "number"))]
    pub granted_at: i64,
    pub matched_profile: Option<String>,
}

/// Independent remote consent summary returned without running `silt` (§17.4).
///
/// `consent.matched_profile` is always `None` because this endpoint never inspects `config.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct EmbeddingConsentStateView {
    pub consent: Option<EmbeddingConsentSummaryView>,
    #[cfg_attr(test, ts(type = "number"))]
    pub consent_revision: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct EmbeddingCatalogView {
    pub config: EmbeddingConfigSummaryView,
    pub models: Vec<BuiltinModelView>,
    pub remotes: Vec<RemoteProfileView>,
    pub invalid_profiles: Vec<InvalidEmbeddingProfileView>,
    pub consent: Option<EmbeddingConsentSummaryView>,
    #[cfg_attr(test, ts(type = "number"))]
    pub consent_revision: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum EmbeddingWorkerStateView {
    Off,
    ConfigInvalid {
        reason: String,
        reason_message: String,
    },
    AwaitingConsent,
    Idle,
    Computing,
    Waiting,
    Paused {
        reason: String,
        reason_message: String,
        #[cfg_attr(test, ts(type = "number | null"))]
        retry_at_ms: Option<i64>,
    },
}

impl From<EmbeddingState> for EmbeddingWorkerStateView {
    fn from(value: EmbeddingState) -> Self {
        match value {
            EmbeddingState::Off => Self::Off,
            EmbeddingState::ConfigInvalid { reason } => {
                let reason_message = translate_error_code(&reason);
                Self::ConfigInvalid {
                    reason,
                    reason_message,
                }
            }
            EmbeddingState::AwaitingConsent => Self::AwaitingConsent,
            EmbeddingState::Idle => Self::Idle,
            EmbeddingState::Computing => Self::Computing,
            EmbeddingState::Waiting => Self::Waiting,
            EmbeddingState::Paused {
                reason,
                retry_at_ms,
            } => {
                let reason_message = translate_error_code(&reason);
                Self::Paused {
                    reason,
                    reason_message,
                    retry_at_ms,
                }
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum EmbeddingQueryStateView {
    Ready,
    Uncalibrated,
    Paused {
        reason: String,
        reason_message: String,
        #[cfg_attr(test, ts(type = "number | null"))]
        retry_at_ms: Option<i64>,
    },
}

impl From<EmbeddingQueryState> for EmbeddingQueryStateView {
    fn from(value: EmbeddingQueryState) -> Self {
        match value {
            EmbeddingQueryState::Ready => Self::Ready,
            EmbeddingQueryState::Uncalibrated => Self::Uncalibrated,
            EmbeddingQueryState::Paused {
                reason,
                retry_at_ms,
            } => {
                let reason_message = translate_error_code(&reason);
                Self::Paused {
                    reason,
                    reason_message,
                    retry_at_ms,
                }
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct EmbeddingRemoteStatusView {
    pub host: String,
    pub spec_id: Option<String>,
    pub consented: bool,
    #[cfg_attr(test, ts(type = "number"))]
    pub allowed_projects: usize,
    pub include_events: bool,
    #[cfg_attr(test, ts(type = "number"))]
    pub withheld_unapproved: usize,
    #[cfg_attr(test, ts(type = "number"))]
    pub withheld_secret: usize,
    #[cfg_attr(test, ts(type = "number"))]
    pub requests_sent: u64,
    #[cfg_attr(test, ts(type = "number"))]
    pub chars_sent: u64,
}

impl From<EmbeddingRemoteStatus> for EmbeddingRemoteStatusView {
    fn from(value: EmbeddingRemoteStatus) -> Self {
        Self {
            host: sanitize_for_display(&value.host).text,
            spec_id: value.spec_id,
            consented: value.consented,
            allowed_projects: value.allowed_projects,
            include_events: value.include_events,
            withheld_unapproved: value.withheld_unapproved,
            withheld_secret: value.withheld_secret,
            requests_sent: value.requests_sent,
            chars_sent: value.chars_sent,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct EmbeddingStatusView {
    pub state: EmbeddingWorkerStateView,
    pub model: Option<String>,
    #[cfg_attr(test, ts(type = "number | null"))]
    pub dimensions: Option<usize>,
    #[cfg_attr(test, ts(type = "number"))]
    pub vectors_stored: usize,
    #[cfg_attr(test, ts(type = "number"))]
    pub entities_stored: usize,
    #[cfg_attr(test, ts(type = "number"))]
    pub pending_memories: usize,
    #[cfg_attr(test, ts(type = "number"))]
    pub pending_events: usize,
    #[cfg_attr(test, ts(type = "number"))]
    pub skipped_entities: usize,
    #[cfg_attr(test, ts(type = "number"))]
    pub file_bytes: u64,
    pub query_state: Option<EmbeddingQueryStateView>,
    pub remote: Option<EmbeddingRemoteStatusView>,
}

impl From<EmbeddingStatus> for EmbeddingStatusView {
    fn from(value: EmbeddingStatus) -> Self {
        Self {
            state: value.state.into(),
            model: value.model.map(|m| sanitize_for_display(&m).text),
            dimensions: value.dimensions,
            vectors_stored: value.vectors_stored,
            entities_stored: value.entities_stored,
            pending_memories: value.pending_memories,
            pending_events: value.pending_events,
            skipped_entities: value.skipped_entities,
            file_bytes: value.file_bytes,
            query_state: value.query_state.map(Into::into),
            remote: value.remote.map(Into::into),
        }
    }
}

// ---------------------------------------------------------------------------
// Content-guarded project picker & consent preview (§17.4, §18.2)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum EmbeddingProjectBlockReasonView {
    NoEgress,
    Unsorted,
}

impl From<EmbeddingProjectBlockReason> for EmbeddingProjectBlockReasonView {
    fn from(value: EmbeddingProjectBlockReason) -> Self {
        match value {
            EmbeddingProjectBlockReason::NoEgress => Self::NoEgress,
            EmbeddingProjectBlockReason::Unsorted => Self::Unsorted,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct MergedEmbeddingProjectView {
    pub project_id: String,
    pub name: String,
    pub hidden_chars: bool,
}

impl From<MergedEmbeddingProject> for MergedEmbeddingProjectView {
    fn from(value: MergedEmbeddingProject) -> Self {
        let name = sanitize_for_display(&value.name);
        Self {
            project_id: value.project_id.as_str().to_string(),
            name: name.text,
            hidden_chars: name.hidden_chars,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct EmbeddingProjectItemView {
    pub project_id: String,
    pub name: String,
    pub hidden_chars: bool,
    pub merged: Vec<MergedEmbeddingProjectView>,
    #[cfg_attr(test, ts(type = "number"))]
    pub memories: usize,
    #[cfg_attr(test, ts(type = "number"))]
    pub events: usize,
    pub blocked: Option<EmbeddingProjectBlockReasonView>,
}

impl From<EmbeddingProjectItem> for EmbeddingProjectItemView {
    fn from(value: EmbeddingProjectItem) -> Self {
        let name = sanitize_for_display(&value.name);
        Self {
            project_id: value.project_id.as_str().to_string(),
            name: name.text,
            hidden_chars: name.hidden_chars,
            merged: value
                .merged
                .into_iter()
                .filter(|m| !m.name.is_empty())
                .map(Into::into)
                .collect(),
            memories: value.memories,
            events: value.events,
            blocked: value.blocked.map(Into::into),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct EmbeddingProjectsView {
    pub projects: Vec<EmbeddingProjectItemView>,
}

impl From<HumanEmbeddingProjectsResponse> for EmbeddingProjectsView {
    fn from(value: HumanEmbeddingProjectsResponse) -> Self {
        // Hide scrubbed empty-shell projects left behind after a project hard delete (§19.2).
        Self {
            projects: value
                .projects
                .into_iter()
                .filter(|p| !p.name.is_empty())
                .map(Into::into)
                .collect(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct EmbeddingConsentPreviewInput {
    pub profile: String,
    pub project_ids: Vec<String>,
    pub include_events: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ConsentProjectNameView {
    pub project_id: String,
    pub name: String,
    pub hidden_chars: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct EgressScopeStatsView {
    #[cfg_attr(test, ts(type = "number"))]
    pub memories: usize,
    #[cfg_attr(test, ts(type = "number"))]
    pub memory_chars: usize,
    #[cfg_attr(test, ts(type = "number"))]
    pub events: usize,
    #[cfg_attr(test, ts(type = "number"))]
    pub event_chars: usize,
    #[cfg_attr(test, ts(type = "number"))]
    pub withheld_unapproved: usize,
    #[cfg_attr(test, ts(type = "number"))]
    pub withheld_secret: usize,
}

impl From<EgressScopeStats> for EgressScopeStatsView {
    fn from(value: EgressScopeStats) -> Self {
        Self {
            memories: value.memories,
            memory_chars: value.memory_chars,
            events: value.events,
            event_chars: value.event_chars,
            withheld_unapproved: value.withheld_unapproved,
            withheld_secret: value.withheld_secret,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct EmbeddingConsentPreviewView {
    pub profile: String,
    pub spec_id: String,
    pub base_url: String,
    pub host: String,
    pub model: String,
    #[cfg_attr(test, ts(type = "number"))]
    pub dimensions: usize,
    pub include_events: bool,
    pub projects: Vec<ConsentProjectNameView>,
    pub stats: EgressScopeStatsView,
}

// ---------------------------------------------------------------------------
// Embedding mutations & downloads (§17.4)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum DaemonReloadStateView {
    Reloaded,
    NotRunning,
    Outdated,
    Failed,
    Unchanged,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct EmbeddingActionResultView {
    pub daemon: DaemonReloadStateView,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct StartModelDownloadInput {
    pub model: String,
    pub expected_state: BuiltinModelFileStateView,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ModelDownloadStatusView {
    Idle,
    Downloading {
        model: String,
        #[cfg_attr(test, ts(type = "number"))]
        downloaded_bytes: u64,
        #[cfg_attr(test, ts(type = "number"))]
        total_bytes: u64,
    },
    Completed {
        model: String,
        #[cfg_attr(test, ts(type = "number"))]
        total_bytes: u64,
    },
    Failed {
        model: String,
        code: String,
        message: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct UseBuiltinModelInput {
    pub model: String,
    pub expected_config: ExpectedEmbeddingConfigInput,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct DisableEmbeddingInput {
    #[serde(default)]
    pub expected_config: Option<ExpectedEmbeddingConfigInput>,
}

#[derive(Debug, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct SaveRemoteProviderInput {
    #[serde(default)]
    pub profile: Option<String>,
    #[serde(default)]
    pub expected_spec_id: Option<String>,
    pub base_url: String,
    pub model: String,
    #[cfg_attr(test, ts(type = "number"))]
    pub dimensions: usize,
    pub min_similarity: f64,
    #[serde(default)]
    #[cfg_attr(test, ts(type = "string | null"))]
    pub api_key: Option<SecretInput>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct GrantRemoteConsentInput {
    pub profile: String,
    pub expected_spec_id: String,
    #[cfg_attr(test, ts(type = "number"))]
    pub expected_consent_revision: i64,
    pub project_ids: Vec<String>,
    pub include_events: bool,
    pub typed_host: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct UseRemoteProviderInput {
    pub profile: String,
    pub expected_spec_id: String,
    #[cfg_attr(test, ts(type = "number"))]
    pub expected_consent_revision: i64,
    pub expected_config: ExpectedEmbeddingConfigInput,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct RevokeRemoteConsentInput {
    #[serde(default)]
    #[cfg_attr(test, ts(type = "number | null"))]
    pub expected_consent_revision: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct RevokeRemoteConsentResultView {
    pub revoked: bool,
    #[cfg_attr(test, ts(type = "number"))]
    pub revision: i64,
    pub turned_off: bool,
    pub daemon: Option<DaemonReloadStateView>,
    pub off_error: Option<AppError>,
}
