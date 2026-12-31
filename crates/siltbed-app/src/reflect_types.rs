//! Independent UI-facing display and input types for Background Reflection (R2, §11.1–§11.5).
//!
//! Security & typing invariants:
//! - Every timestamp, duration, and count maps to TypeScript `number` (never `bigint`).
//! - External strings (engine names, programs, hosts, URLs, models, project names) are sanitized
//!   through [`crate::sanitize::sanitize_for_display`] before returning to the UI.
//! - API keys reuse [`crate::d3_types::SecretInput`] (no `Serialize`, redacted `Debug`,
//!   drop-zeroed).
//! - Every pause reason and config invalid reason includes a Rust-translated Chinese message
//!   via [`crate::error::translate_error_code`] (unknown codes receive the generic explanation
//!   plus the raw code, §11.5).

use serde::{Deserialize, Serialize};
use siltbed_core::api::human::{
    ReflectAdditionalPartyProject, ReflectConsentPreview, ReflectSourceStatus, ReflectStatus,
    ReflectWorkerState,
};
use siltbed_core::model::SourceProvider;
use siltbed_core::reflect::{ReflectConsent, ReflectConsentSource, ReflectEngineKind};

use crate::d3_types::{
    ConsentProjectNameView, DaemonReloadStateView, RemoteKeyStateView, SecretInput,
};
use crate::error::translate_error_code;
use crate::sanitize::sanitize_for_display;
use crate::types::is_scrubbed_project_shell;

// ---------------------------------------------------------------------------
// Core enums for reflection sources and engines
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum ReflectSourceProviderView {
    ClaudeCode,
    Codex,
    Antigravity,
}

impl ReflectSourceProviderView {
    pub const fn cli_name(self) -> &'static str {
        match self {
            Self::ClaudeCode => "claude-code",
            Self::Codex => "codex",
            Self::Antigravity => "antigravity",
        }
    }

    pub const fn display_label(self) -> &'static str {
        match self {
            Self::ClaudeCode => "Claude Code",
            Self::Codex => "Codex",
            Self::Antigravity => "Antigravity",
        }
    }
}

impl From<SourceProvider> for ReflectSourceProviderView {
    fn from(value: SourceProvider) -> Self {
        match value {
            SourceProvider::ClaudeCode => Self::ClaudeCode,
            SourceProvider::Codex => Self::Codex,
            SourceProvider::Antigravity => Self::Antigravity,
        }
    }
}

impl From<ReflectSourceProviderView> for SourceProvider {
    fn from(value: ReflectSourceProviderView) -> Self {
        match value {
            ReflectSourceProviderView::ClaudeCode => Self::ClaudeCode,
            ReflectSourceProviderView::Codex => Self::Codex,
            ReflectSourceProviderView::Antigravity => Self::Antigravity,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "kebab-case")]
pub enum ReflectEngineKindView {
    ClaudeCode,
    Codex,
    OpenaiCompatible,
}

impl From<ReflectEngineKind> for ReflectEngineKindView {
    fn from(value: ReflectEngineKind) -> Self {
        match value {
            ReflectEngineKind::ClaudeCode => Self::ClaudeCode,
            ReflectEngineKind::Codex => Self::Codex,
            ReflectEngineKind::OpenAiCompatible => Self::OpenaiCompatible,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "kebab-case")]
pub enum ReflectLocalAgentKindView {
    ClaudeCode,
    Codex,
}

impl ReflectLocalAgentKindView {
    pub const fn as_cli_str(self) -> &'static str {
        match self {
            Self::ClaudeCode => "claude-code",
            Self::Codex => "codex",
        }
    }

    pub const fn display_label(self) -> &'static str {
        match self {
            Self::ClaudeCode => "Claude Code",
            Self::Codex => "Codex",
        }
    }
}

// ---------------------------------------------------------------------------
// Engine catalog (`silt reflect engines --json`, §11.1, §11.2)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum ReflectConfigStateView {
    Absent,
    Off,
    Enabled,
    Invalid,
    Unreadable,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ReflectConfigSourcesView {
    pub claude_code: Option<String>,
    pub codex: Option<String>,
    pub antigravity: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ReflectConfigSummaryView {
    pub state: ReflectConfigStateView,
    pub reason: Option<String>,
    pub reason_message: Option<String>,
    pub sources: ReflectConfigSourcesView,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ConfiguredReflectAgentView {
    pub name: String,
    pub program: String,
    pub model: Option<String>,
    pub engine_id: String,
    pub executable: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ReflectLocalAgentView {
    pub kind: ReflectLocalAgentKindView,
    pub detected: Option<String>,
    pub configured: Option<ConfiguredReflectAgentView>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ReflectApiEngineView {
    pub name: String,
    pub base_url: String,
    pub host: String,
    pub loopback: bool,
    pub model: String,
    pub json_schema: bool,
    pub key: RemoteKeyStateView,
    pub engine_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct InvalidReflectEngineView {
    pub name: String,
    pub reason: String,
    pub reason_message: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ReflectEnginesView {
    pub config: ReflectConfigSummaryView,
    pub agents: Vec<ReflectLocalAgentView>,
    pub apis: Vec<ReflectApiEngineView>,
    pub invalid_engines: Vec<InvalidReflectEngineView>,
}

// ---------------------------------------------------------------------------
// Daemon reflection status (`POST /v1/human/reflect`, §10.5, §11.2, §11.5)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ReflectWorkerStateView {
    Off,
    ConfigInvalid {
        reason: String,
        reason_message: String,
    },
    AwaitingConsent,
    ConsentMismatch,
    HumanOnly,
    PausedPendingLimit,
    PausedDailyLimit {
        #[cfg_attr(test, ts(type = "number | null"))]
        retry_at_ms: Option<i64>,
    },
    Paused {
        reason: String,
        reason_message: String,
        #[cfg_attr(test, ts(type = "number | null"))]
        retry_at_ms: Option<i64>,
    },
    Running,
    Idle,
}

impl From<ReflectWorkerState> for ReflectWorkerStateView {
    fn from(value: ReflectWorkerState) -> Self {
        match value {
            ReflectWorkerState::Off => Self::Off,
            ReflectWorkerState::ConfigInvalid { reason } => {
                let reason_message = translate_error_code(&reason);
                Self::ConfigInvalid {
                    reason,
                    reason_message,
                }
            }
            ReflectWorkerState::AwaitingConsent => Self::AwaitingConsent,
            ReflectWorkerState::ConsentMismatch => Self::ConsentMismatch,
            ReflectWorkerState::HumanOnly => Self::HumanOnly,
            ReflectWorkerState::PausedPendingLimit => Self::PausedPendingLimit,
            ReflectWorkerState::PausedDailyLimit { retry_at_ms } => {
                Self::PausedDailyLimit { retry_at_ms }
            }
            ReflectWorkerState::Paused {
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
            ReflectWorkerState::Running => Self::Running,
            ReflectWorkerState::Idle => Self::Idle,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ReflectSourceStatusView {
    pub provider: ReflectSourceProviderView,
    pub engine_name: String,
    pub engine_id: String,
    pub engine_kind: ReflectEngineKindView,
    pub destination: String,
    pub model: String,
    pub additional_party: bool,
    pub consented: bool,
    pub consent_mismatch: bool,
    pub pause_reason: Option<String>,
    pub pause_reason_message: Option<String>,
    #[cfg_attr(test, ts(type = "number | null"))]
    pub retry_at_ms: Option<i64>,
}

impl From<ReflectSourceStatus> for ReflectSourceStatusView {
    fn from(value: ReflectSourceStatus) -> Self {
        let pause_reason_message = value.pause_reason.as_deref().map(translate_error_code);
        Self {
            provider: value.provider.into(),
            engine_name: sanitize_for_display(&value.engine_name).text,
            engine_id: value.engine_id,
            engine_kind: value.engine_kind.into(),
            destination: sanitize_for_display(&value.destination).text,
            model: sanitize_for_display(&value.model).text,
            additional_party: value.additional_party,
            consented: value.consented,
            consent_mismatch: value.consent_mismatch,
            pause_reason: value.pause_reason,
            pause_reason_message,
            retry_at_ms: value.retry_at_ms,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ReflectConsentSourceView {
    pub provider: ReflectSourceProviderView,
    pub engine_id: String,
    pub engine_kind: ReflectEngineKindView,
    pub destination: String,
    pub model: String,
}

impl From<ReflectConsentSource> for ReflectConsentSourceView {
    fn from(value: ReflectConsentSource) -> Self {
        Self {
            provider: value.provider.into(),
            engine_id: value.engine_id,
            engine_kind: value.engine_kind.into(),
            destination: sanitize_for_display(&value.destination).text,
            model: sanitize_for_display(&value.model).text,
        }
    }
}

/// Content-free summary of active background reflection consent (no project names, §11.2).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ReflectConsentView {
    #[cfg_attr(test, ts(type = "number"))]
    pub revision: i64,
    #[cfg_attr(test, ts(type = "number"))]
    pub granted_at: i64,
    pub include_backlog: bool,
    pub sources: Vec<ReflectConsentSourceView>,
    pub allowed_project_ids: Vec<String>,
    #[cfg_attr(test, ts(type = "number"))]
    pub allowed_project_count: usize,
}

impl From<ReflectConsent> for ReflectConsentView {
    fn from(value: ReflectConsent) -> Self {
        let allowed_project_count = value.allowed_projects.len();
        Self {
            revision: value.revision,
            granted_at: value.granted_at,
            include_backlog: value.include_backlog,
            sources: value.sources.into_iter().map(Into::into).collect(),
            allowed_project_ids: value
                .allowed_projects
                .into_iter()
                .map(|id| id.as_str().to_string())
                .collect(),
            allowed_project_count,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ReflectStatusView {
    pub state: ReflectWorkerStateView,
    pub consent: Option<ReflectConsentView>,
    #[cfg_attr(test, ts(type = "number"))]
    pub consent_revision: i64,
    pub sources: Vec<ReflectSourceStatusView>,
    #[cfg_attr(test, ts(type = "number"))]
    pub daily_limit: usize,
    #[cfg_attr(test, ts(type = "number"))]
    pub pending_limit: usize,
    #[cfg_attr(test, ts(type = "number"))]
    pub reflected_today: usize,
    #[cfg_attr(test, ts(type = "number"))]
    pub waiting_sessions: usize,
    #[cfg_attr(test, ts(type = "number"))]
    pub waiting_new_sessions: usize,
    #[cfg_attr(test, ts(type = "number"))]
    pub waiting_backlog_sessions: usize,
    #[cfg_attr(test, ts(type = "number"))]
    pub pending_proposals: usize,
    #[cfg_attr(test, ts(type = "number"))]
    pub approved_proposals: usize,
    #[cfg_attr(test, ts(type = "number"))]
    pub dismissed_proposals: usize,
    #[cfg_attr(test, ts(type = "number"))]
    pub total_proposals: usize,
    pub approval_rate: Option<f64>,
    #[cfg_attr(test, ts(type = "number"))]
    pub blocked_sessions: usize,
    #[cfg_attr(test, ts(type = "number"))]
    pub failed_sessions: usize,
}

impl From<ReflectStatus> for ReflectStatusView {
    fn from(value: ReflectStatus) -> Self {
        Self {
            state: value.state.into(),
            consent: value.consent.map(Into::into),
            consent_revision: value.consent_revision,
            sources: value.sources.into_iter().map(Into::into).collect(),
            daily_limit: value.daily_limit,
            pending_limit: value.pending_limit,
            reflected_today: value.reflected_today,
            waiting_sessions: value.waiting_sessions,
            waiting_new_sessions: value.waiting_new_sessions,
            waiting_backlog_sessions: value.waiting_backlog_sessions,
            pending_proposals: value.pending_proposals,
            approved_proposals: value.approved_proposals,
            dismissed_proposals: value.dismissed_proposals,
            total_proposals: value.total_proposals,
            approval_rate: value.approval_rate,
            blocked_sessions: value.blocked_sessions,
            failed_sessions: value.failed_sessions,
        }
    }
}

// ---------------------------------------------------------------------------
// Content-guarded consent preview (`guarded_content_read`, §11.2, §11.3)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ReflectConsentPreviewInput {
    #[serde(default)]
    pub sources: Option<Vec<ReflectSourceProviderView>>,
    pub project_ids: Vec<String>,
    pub include_backlog: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ReflectAdditionalPartyProjectView {
    pub project_id: String,
    pub name: String,
    pub hidden_chars: bool,
    pub sources: Vec<ReflectSourceProviderView>,
    #[cfg_attr(test, ts(type = "number"))]
    pub sessions: usize,
}

impl From<ReflectAdditionalPartyProject> for ReflectAdditionalPartyProjectView {
    fn from(value: ReflectAdditionalPartyProject) -> Self {
        let name = sanitize_for_display(&value.name);
        Self {
            project_id: value.project_id.as_str().to_string(),
            name: name.text,
            hidden_chars: name.hidden_chars,
            sources: value.sources.into_iter().map(Into::into).collect(),
            sessions: value.sessions,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ReflectConsentPreviewView {
    pub sources: Vec<ReflectConsentSourceView>,
    pub additional_party_sources: Vec<ReflectSourceProviderView>,
    pub projects: Vec<ConsentProjectNameView>,
    pub include_backlog: bool,
    #[cfg_attr(test, ts(type = "number"))]
    pub sessions: usize,
    #[cfg_attr(test, ts(type = "number"))]
    pub chars: usize,
    pub additional_party_projects: Vec<ReflectAdditionalPartyProjectView>,
    #[cfg_attr(test, ts(type = "number"))]
    pub consent_revision: i64,
    /// True when every selected source routes strictly to a loopback HTTP server ("不会离开这台 Mac", §11.3).
    pub all_loopback: bool,
}

impl ReflectConsentPreviewView {
    pub(crate) fn from_wire(
        preview: ReflectConsentPreview,
        consent_revision: i64,
        all_loopback: bool,
    ) -> Self {
        let projects = preview
            .resolved_projects
            .into_iter()
            .filter(|p| !is_scrubbed_project_shell(p))
            .map(|p| {
                let name = sanitize_for_display(&p.name);
                ConsentProjectNameView {
                    project_id: p.project_id.as_str().to_string(),
                    name: name.text,
                    hidden_chars: name.hidden_chars,
                }
            })
            .collect();
        let additional_party_projects = preview
            .additional_party_projects
            .into_iter()
            .filter(|p| !p.name.is_empty())
            .map(Into::into)
            .collect();
        Self {
            sources: preview.sources.into_iter().map(Into::into).collect(),
            additional_party_sources: preview
                .additional_party_sources
                .into_iter()
                .map(Into::into)
                .collect(),
            projects,
            include_backlog: preview.include_backlog,
            sessions: preview.sessions,
            chars: preview.chars,
            additional_party_projects,
            consent_revision,
            all_loopback,
        }
    }
}

// ---------------------------------------------------------------------------
// Mutation inputs and results (§11.2)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct AssignReflectSourceInput {
    pub source: ReflectSourceProviderView,
    /// Target engine name, or `None` to disable reflection for this source.
    #[serde(default)]
    pub engine_name: Option<String>,
    /// Current assigned engine name observed by the UI.
    #[serde(default)]
    pub expected_current_engine_name: Option<String>,
    /// Current assigned engine's `engine_id` observed by the UI.
    #[serde(default)]
    pub expected_current_engine_id: Option<String>,
    /// Target engine's `engine_id` observed by the UI (required when `engine_name` is `Some`).
    #[serde(default)]
    pub expected_target_engine_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct SetReflectAgentInput {
    pub kind: ReflectLocalAgentKindView,
    /// Desired explicit model name, or `None` / blank to use the agent's own default model.
    #[serde(default)]
    pub model: Option<String>,
    /// Current configured `engine_id` observed by the UI (`None` if not yet configured).
    #[serde(default)]
    pub expected_engine_id: Option<String>,
}

#[derive(Debug, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct SaveReflectApiInput {
    /// Existing API engine name when editing, or `None` to create a new one (`api`, `api-2`, …).
    #[serde(default)]
    pub name: Option<String>,
    /// Observed `engine_id` when editing an existing API engine (`None` when creating).
    #[serde(default)]
    pub expected_engine_id: Option<String>,
    pub base_url: String,
    pub model: String,
    pub json_schema: bool,
    #[serde(default)]
    #[cfg_attr(test, ts(type = "string | null"))]
    pub api_key: Option<SecretInput>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct TestReflectEngineInput {
    pub engine_name: String,
    pub expected_engine_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct GrantReflectConsentSourceInput {
    pub provider: ReflectSourceProviderView,
    pub engine_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct GrantReflectConsentInput {
    pub sources: Vec<GrantReflectConsentSourceInput>,
    pub project_ids: Vec<String>,
    pub include_backlog: bool,
    #[cfg_attr(test, ts(type = "number"))]
    pub expected_consent_revision: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ReflectActionResultView {
    pub daemon: DaemonReloadStateView,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ReflectSetAgentResultView {
    pub agent: ConfiguredReflectAgentView,
    pub daemon: DaemonReloadStateView,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ReflectSaveApiResultView {
    pub api: ReflectApiEngineView,
    pub daemon: DaemonReloadStateView,
    #[serde(default)]
    #[cfg_attr(test, ts(as = "Option<bool>", optional))]
    pub old_key_retained: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ReflectTestStatusView {
    Idle,
    Running { engine_name: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ReflectTestResultView {
    pub engine_name: String,
    pub engine_id: String,
    #[cfg_attr(test, ts(type = "number"))]
    pub elapsed_ms: u64,
    #[cfg_attr(test, ts(type = "number"))]
    pub proposals: usize,
    #[cfg_attr(test, ts(type = "number"))]
    pub dropped: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ReflectConsentRevokeResultView {
    #[cfg_attr(test, ts(type = "number"))]
    pub revision: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ReflectRunResultView {
    pub accepted: bool,
    pub status: ReflectStatusView,
}
