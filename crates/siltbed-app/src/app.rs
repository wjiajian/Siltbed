//! Top-level Siltbed desktop application service (`SiltbedApp`, §11.3).
//!
//! Coordinates:
//! - Unified `require_terminal` read enforcement (`guarded_content_read`) for every content read.
//! - Compile-time presence-gated mutations via [`PresenceGate`] and [`RpcTransport`].
//! - Memory detail assembly (`open` + `memory_history` with single retry on head drift).
//! - Batch approval validation, per-item freshness checks, skip reasons, and stop-on-unknown.
//! - Edit-and-approve routing (unchanged -> `approve`; changed -> `edit`).
//! - Connection status reporting (`Connected`, `NotInstalled`, `DaemonUnavailable`,
//!   `ClientOutdated`, `DaemonOutdated`).

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use siltbed_core::api::decode_hex32;
use siltbed_core::api::human::{
    HumanApproveRequest, HumanArchiveRequest, HumanDismissArchiveRequest, HumanDismissRequest,
    HumanDismissSessionRequest, HumanEditRequest, HumanMemoriesRequest, HumanMemoryHistoryRequest,
    HumanOpenRequest, HumanPinRequest, HumanRestoreRequest, HumanReviewRequest, HumanRevokeRequest,
    HumanSessionEventsRequest, HumanSessionMemoriesRequest, HumanSessionsRequest,
    HumanUnpinRequest, MemoryHistoryOutcome,
};
use siltbed_core::api::limits::{
    DEFAULT_RECALL_LIMIT, MAX_RECALL_QUERY_CHARS, MAX_SESSION_IDS_LOOKUP,
};
use siltbed_core::api::memory::{
    ApproveOutcome, DismissOutcome, ExpectedMemoryState, ExpectedSupersedeTarget,
    PendingReviewFilter,
};
use siltbed_core::api::read::OpenEventsOutcome;
use siltbed_core::api::rpc::{OpenOutcome, OpenTarget, RPC_VERSION};
use siltbed_core::api::search::{RecallHitItem, RecallOutcome, RecallRequest};
use siltbed_core::ids::{EventId, MemoryId, ProjectId, SessionId, VersionId};
use siltbed_core::model::HeadState;
use siltbed_core::paths::{SILTBED_HOME_ENV, SiltbedPaths};
use siltbed_core::recall::{RecallInvalidReason, RecallProjectFilter};
use siltbed_rpc::ApiError;

use crate::d2_types::{
    ListSessionsInput, ResolvedSessionTitle, SearchInput, SearchResultView, SessionEventsInput,
    SessionEventsOutcomeView, SessionEventsPositionInput, SessionMemoriesInput,
    SessionMemoriesOutcomeView, SessionParentFilterInput, SessionsPageView,
};

use crate::d3_types::{DirectoryPicker, UnavailableDirectoryPicker};
use crate::error::{AppError, AppErrorKind};
use crate::gate::{
    ContentReadPermit, MAX_BATCH_APPROVE_ITEMS, PresenceCheck, PresenceGate, PresenceStatusView,
    PromptAction, PromptSpec, SystemWallClock, WallClock,
};
use crate::sanitize::sanitize_for_display;
use crate::silt_runner::SiltRunner;
use crate::transport::RpcTransport;
use crate::types::{
    AccessPolicyView, ApproveInput, ApproveOutcomeView, ArchiveInput, ArchiveOutcomeView,
    BatchApproveInput, BatchApproveItemResult, BatchApproveItemStatus, BatchApproveResultView,
    BatchApproveSkipReason, BatchDismissInput, BatchDismissItemResult, BatchDismissItemStatus,
    BatchDismissOutcomeView, BatchDismissResultView, BatchDismissSkipReason, ConnectionState,
    ConnectionStatusView, DaemonStatusView, DismissArchiveOutcomeView, DismissInput,
    DismissOutcomeView, DismissSessionInput, EditAndApproveInput, EditAndApproveOutcomeView,
    EventContextInput, EventContextOutcomeView, ExpectedMemoryStateInput, ListMemoriesInput,
    MemoriesPageView, MemoryDetailInput, MemoryDetailOutcomeView, MemoryDetailView,
    MemoryIdReasonInput, PendingReviewsPageView, PinOutcomeView, RestoreOutcomeView,
    ReviewFilterInput, RevokeOutcomeView, UnpinOutcomeView, describe_approve_failure,
};

/// Configuration used to construct [`SiltbedApp`].
#[derive(Debug, Clone)]
pub struct AppConfig {
    pub paths: SiltbedPaths,
    pub is_default_dir: bool,
    pub request_timeout: Option<Duration>,
    pub spawn_timeout: Option<Duration>,
    pub silt_timeout: Option<Duration>,
    pub reflect_test_timeout: Option<Duration>,
}

impl AppConfig {
    /// Build configuration from explicit paths and whether they represent the default `~/.siltbed`.
    pub fn new(paths: SiltbedPaths, is_default_dir: bool) -> Self {
        Self {
            paths,
            is_default_dir,
            request_timeout: None,
            spawn_timeout: None,
            silt_timeout: None,
            reflect_test_timeout: None,
        }
    }

    /// Resolve paths from `SILTBED_HOME` / `HOME`, flagging `is_default_dir = false` whenever
    /// `SILTBED_HOME` is explicitly set (§4, §11.3).
    pub fn from_env() -> Result<Self, AppError> {
        let siltbed_home = std::env::var(SILTBED_HOME_ENV).ok();
        let home = std::env::var("HOME").ok();
        let is_default_dir = siltbed_home.as_deref().is_none_or(|v| v.trim().is_empty());
        let paths = SiltbedPaths::resolve_from_env(siltbed_home.as_deref(), home.as_deref())
            .map_err(|_| {
                AppError::invalid_request("无法确定 Siltbed 数据目录，请检查环境变量。")
            })?;
        Ok(Self::new(paths, is_default_dir))
    }

    #[must_use]
    pub fn with_request_timeout(mut self, timeout: Duration) -> Self {
        self.request_timeout = Some(timeout);
        self
    }

    #[must_use]
    pub fn with_spawn_timeout(mut self, timeout: Duration) -> Self {
        self.spawn_timeout = Some(timeout);
        self
    }

    #[must_use]
    pub fn with_silt_timeout(mut self, timeout: Duration) -> Self {
        self.silt_timeout = Some(timeout);
        self
    }

    #[must_use]
    pub fn with_reflect_test_timeout(mut self, timeout: Duration) -> Self {
        self.reflect_test_timeout = Some(timeout);
        self
    }
}

/// Core Siltbed desktop application service (Tauri-free, §3, §11.3, §17.4, §19).
pub struct SiltbedApp {
    is_default_dir: bool,
    pub(crate) transport: Arc<RpcTransport>,
    pub(crate) runner: Arc<SiltRunner>,
    pub(crate) gate: PresenceGate,
    pub(crate) directory_picker: Arc<dyn DirectoryPicker>,
    pub(crate) settings_lock: tokio::sync::Mutex<()>,
    pub(crate) purge_in_progress: Arc<AtomicBool>,
    pub(crate) backup_in_progress: Arc<AtomicBool>,
    pub(crate) scan_in_progress: Arc<AtomicBool>,
}

impl SiltbedApp {
    /// Create a new [`SiltbedApp`] backed by the system wall clock, the platform
    /// [`PresenceCheck`], and the platform [`DirectoryPicker`] supplied by the desktop shell.
    pub fn new(
        config: AppConfig,
        presence: Arc<dyn PresenceCheck>,
        directory_picker: Arc<dyn DirectoryPicker>,
    ) -> Self {
        Self::with_picker_and_clock(
            config,
            presence,
            directory_picker,
            Arc::new(SystemWallClock),
        )
    }

    /// Create a [`SiltbedApp`] with an injected [`WallClock`] and default unavailable picker
    /// (for deterministic D1/D2 tests).
    pub fn with_clock(
        config: AppConfig,
        presence: Arc<dyn PresenceCheck>,
        clock: Arc<dyn WallClock>,
    ) -> Self {
        Self::with_picker_and_clock(
            config,
            presence,
            Arc::new(UnavailableDirectoryPicker),
            clock,
        )
    }

    /// Create a [`SiltbedApp`] with injected [`DirectoryPicker`] and [`WallClock`].
    pub fn with_picker_and_clock(
        config: AppConfig,
        presence: Arc<dyn PresenceCheck>,
        directory_picker: Arc<dyn DirectoryPicker>,
        clock: Arc<dyn WallClock>,
    ) -> Self {
        let purge_in_progress = Arc::new(AtomicBool::new(false));
        let runner = Arc::new(SiltRunner::new(
            config.paths.clone(),
            config.silt_timeout,
            config.reflect_test_timeout,
            Arc::clone(&purge_in_progress),
        ));
        let transport = Arc::new(RpcTransport::new(
            config.paths,
            config.request_timeout,
            config.spawn_timeout,
            Arc::clone(&purge_in_progress),
        ));
        let gate = PresenceGate::with_purge_flag(presence, clock, Arc::clone(&purge_in_progress));
        Self {
            is_default_dir: config.is_default_dir,
            transport,
            runner,
            gate,
            directory_picker,
            settings_lock: tokio::sync::Mutex::new(()),
            purge_in_progress,
            backup_in_progress: Arc::new(AtomicBool::new(false)),
            scan_in_progress: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Access the underlying presence gate (e.g. for sidebar status display or critical checks).
    pub fn gate(&self) -> &PresenceGate {
        &self.gate
    }

    /// Query current presence verification status without extending the 5-minute idle window.
    pub fn presence_status(&self) -> PresenceStatusView {
        self.gate.status()
    }

    /// Manually end verification immediately; any waiting check fails as cancelled and any
    /// in-flight reflection sample test is cancelled across all phases (§2.3, §11.2, §11.3).
    pub fn end_verification(&self) {
        self.gate.end_verification();
        self.runner.request_cancel_reflect_test();
    }

    /// Prompt system presence verification to unlock reading/editing (e.g. when `require_terminal`
    /// is enabled, §2.3).
    pub async fn verify_presence(&self) -> Result<PresenceStatusView, AppError> {
        self.gate.verify_for_read_unlock().await
    }

    /// Probe or connect to `memoryd` (spawning `<root>/bin/silt` only if absent and installed;
    /// never shutting down an older daemon) and report connection/version/directory status (§11.3).
    pub async fn connection_status(&self) -> ConnectionStatusView {
        let data_dir = self.transport.paths().root().display().to_string();
        let client_version = env!("CARGO_PKG_VERSION").to_string();

        match self.transport.hello().await {
            Ok(hello) => ConnectionStatusView {
                state: ConnectionState::Connected,
                data_dir,
                is_default_dir: self.is_default_dir,
                client_version,
                client_rpc_version: RPC_VERSION,
                daemon_version: Some(hello.version),
                daemon_rpc_version: Some(hello.rpc_version),
                store_schema_version: Some(hello.store_schema_version),
                message: None,
            },
            Err((api_err, silt_installed)) => {
                let mapped_err = AppError::from_read_api_error(&api_err, silt_installed);
                let (state, daemon_rpc_version) = match &api_err {
                    ApiError::ClientOutdated { daemon, .. } => {
                        (ConnectionState::ClientOutdated, Some(*daemon))
                    }
                    ApiError::DaemonOutdated { daemon, .. } => {
                        (ConnectionState::DaemonOutdated, Some(*daemon))
                    }
                    ApiError::DaemonUnavailable { .. } if !silt_installed => {
                        (ConnectionState::NotInstalled, None)
                    }
                    _ => (ConnectionState::DaemonUnavailable, None),
                };
                ConnectionStatusView {
                    state,
                    data_dir,
                    is_default_dir: self.is_default_dir,
                    client_version,
                    client_rpc_version: RPC_VERSION,
                    daemon_version: None,
                    daemon_rpc_version,
                    store_schema_version: None,
                    message: Some(mapped_err.message),
                }
            }
        }
    }

    // -----------------------------------------------------------------------
    // Non-content metadata reads
    // -----------------------------------------------------------------------

    /// Read the current global access policy (`POST /v1/human/access`).
    pub async fn access_policy(&self) -> Result<AccessPolicyView, AppError> {
        let policy = self.transport.read_access().await?;
        Ok(policy.into())
    }

    /// Read live daemon status and counts (`POST /v1/human/status`).
    pub async fn daemon_status(&self) -> Result<DaemonStatusView, AppError> {
        let status = self.transport.read_status().await?;
        Ok(status.into())
    }

    // -----------------------------------------------------------------------
    // Unified `require_terminal` choke point for ALL content-bearing reads
    // -----------------------------------------------------------------------

    /// Execute a content-bearing read under the single centralized `require_terminal` guard:
    /// 1. Reads live access policy; fails closed with zero content if unreadable.
    /// 2. If `require_terminal` is on and unverified, returns `PresenceRequired` immediately.
    /// 3. Runs `op` with a [`ContentReadPermit`] (required by every content read on [`RpcTransport`]).
    /// 4. Re-checks verification before returning so mid-read expiry/rollback/manual-end discards
    ///    all content. Never extends the 5-minute window.
    pub(crate) async fn guarded_content_read<'a, T, F, Fut>(&'a self, op: F) -> Result<T, AppError>
    where
        F: FnOnce(&'a RpcTransport, ContentReadPermit) -> Fut,
        Fut: Future<Output = Result<(T, ContentReadPermit), AppError>>,
    {
        let policy = self.transport.read_access().await?;
        let permit = self.gate.begin_content_read(policy.require_terminal)?;
        let (value, permit) = op(&self.transport, permit).await?;
        self.gate.finish_content_read(permit)?;
        Ok(value)
    }

    // -----------------------------------------------------------------------
    // Content-bearing reads
    // -----------------------------------------------------------------------

    /// Gracefully stop and reap all managed child subprocesses (model downloads and reflection
    /// sample tests) within `timeout`, falling back to immediate abort (§17.4, §11.2).
    pub async fn shutdown_subprocesses_with_timeout(&self, timeout: Duration) {
        self.runner.shutdown_all_with_timeout(timeout).await;
    }

    /// Immediately abort all managed child subprocesses without awaiting.
    pub fn abort_subprocesses_now(&self) {
        self.runner.abort_all_now();
    }

    /// List pending review items (`POST /v1/human/review`).
    ///
    /// When `input.background_only` is `true`, sends `background_only: true` on the top-level
    /// `deny_unknown_fields` request so an older daemon rejects it with `unknown_field` instead of
    /// silently returning unfiltered items (§11.2).
    pub async fn list_pending_reviews(
        &self,
        input: ReviewFilterInput,
    ) -> Result<PendingReviewsPageView, AppError> {
        let background_only = input.background_only;
        let req = HumanReviewRequest {
            filter: PendingReviewFilter {
                scope: input.scope.map(Into::into),
                project_id: input.project_id.map(ProjectId::from_raw),
                provider: input.provider,
                native_session_id: input.native_session_id,
                background_only: false,
            },
            background_only,
            memory_id: input.memory_id.map(MemoryId::from_raw),
            limit: input.limit,
            cursor: input.cursor.map(Into::into),
        };
        self.guarded_content_read(|transport, permit| async move {
            let resp = match transport.read_review(&permit, &req).await {
                Ok(r) => r,
                Err(err)
                    if background_only
                        && err.code.as_deref() == Some(siltbed_rpc::routes::error_codes::UNKNOWN_FIELD) =>
                {
                    return Err(AppError::with_code(
                        AppErrorKind::RouteNotFound,
                        "daemon_outdated",
                        "当前守护进程版本较旧，不支持按「后台整理」筛选，请先运行 `silt setup` 更新 `silt`。",
                    ));
                }
                Err(err) => return Err(err),
            };
            Ok((PendingReviewsPageView::from(resp), permit))
        })
        .await
    }

    /// List memories filtered by state and project (`POST /v1/human/memories`).
    pub async fn list_memories(
        &self,
        input: ListMemoriesInput,
    ) -> Result<MemoriesPageView, AppError> {
        let req = HumanMemoriesRequest {
            state: input.state.into(),
            project: input.project.into(),
            limit: input.limit,
            cursor: input.cursor.map(Into::into),
        };
        self.guarded_content_read(|transport, permit| async move {
            let resp = transport.read_memories(&permit, &req).await?;
            Ok((MemoriesPageView::from(resp), permit))
        })
        .await
    }

    /// Fetch full memory detail by combining `open` and `memory_history` (§11.3).
    ///
    /// If the head version changed between the two reads, re-reads both once.
    pub async fn memory_detail(
        &self,
        input: MemoryDetailInput,
    ) -> Result<MemoryDetailOutcomeView, AppError> {
        if input.memory_id.trim().is_empty() {
            return Err(AppError::invalid_request("记忆 ID 不能为空。"));
        }
        let memory_id = MemoryId::from_raw(input.memory_id);
        let version_id = input.version_id.map(VersionId::from_raw);

        self.guarded_content_read(|transport, permit| async move {
            let outcome =
                fetch_combined_memory_detail(transport, &permit, &memory_id, version_id.as_ref())
                    .await?;
            Ok((outcome, permit))
        })
        .await
    }

    /// Fetch surrounding transcript messages for an event (`POST /v1/human/open`).
    pub async fn event_context(
        &self,
        input: EventContextInput,
    ) -> Result<EventContextOutcomeView, AppError> {
        if input.event_id.trim().is_empty() {
            return Err(AppError::invalid_request("消息 ID 不能为空。"));
        }
        let req = HumanOpenRequest {
            target: OpenTarget::Events {
                event_id: EventId::from_raw(input.event_id),
                session_id: input.session_id.map(SessionId::from_raw),
                before: input.before,
                after: input.after,
                text_from: input.text_from,
            },
            include_human_only_states: true,
        };

        self.guarded_content_read(|transport, permit| async move {
            let outcome = transport.read_open(&permit, &req).await?;
            let view = match outcome {
                OpenOutcome::Events(OpenEventsOutcome::Found(win)) => {
                    EventContextOutcomeView::Found(Box::new((*win).into()))
                }
                OpenOutcome::Events(OpenEventsOutcome::EventNotFound) => {
                    EventContextOutcomeView::EventNotFound
                }
                OpenOutcome::Events(OpenEventsOutcome::NotInSession) => {
                    EventContextOutcomeView::NotInSession
                }
                _ => {
                    return Err(AppError::new(
                        AppErrorKind::DaemonError,
                        "守护进程返回了意外的响应类型。",
                    ));
                }
            };
            Ok((view, permit))
        })
        .await
    }

    /// List sessions with filters/hierarchy pagination or batch `session_ids` lookup
    /// (`POST /v1/human/sessions`, §13.2, §13.4).
    pub async fn list_sessions(
        &self,
        input: ListSessionsInput,
    ) -> Result<SessionsPageView, AppError> {
        if let Some(SessionParentFilterInput::ChildrenOf { ref session_id }) = input.parent
            && session_id.trim().is_empty()
        {
            return Err(AppError::invalid_request("父会话 ID 不能为空。"));
        }
        let req = HumanSessionsRequest::from(input);
        req.validate().map_err(|_| {
            AppError::invalid_request(
                "按会话 ID 批量查询时需提供 1 到 100 个 ID，且不能与其他筛选条件同时使用。",
            )
        })?;
        self.guarded_content_read(|transport, permit| async move {
            let resp = transport.read_sessions(&permit, &req).await?;
            Ok((SessionsPageView::from(resp), permit))
        })
        .await
    }

    /// Read a window of messages from a session (`POST /v1/human/session_events`, §13.2, §13.4).
    pub async fn session_events(
        &self,
        input: SessionEventsInput,
    ) -> Result<SessionEventsOutcomeView, AppError> {
        if input.session_id.trim().is_empty() {
            return Err(AppError::invalid_request("会话 ID 不能为空。"));
        }
        match &input.position {
            SessionEventsPositionInput::Around { event_id } if event_id.trim().is_empty() => {
                return Err(AppError::invalid_request("消息 ID 不能为空。"));
            }
            SessionEventsPositionInput::After { cursor }
            | SessionEventsPositionInput::Before { cursor }
                if cursor.event_id.trim().is_empty() =>
            {
                return Err(AppError::invalid_request("翻页游标中的消息 ID 不能为空。"));
            }
            _ => {}
        }
        let req = HumanSessionEventsRequest::from(input);
        self.guarded_content_read(|transport, permit| async move {
            let outcome = transport.read_session_events(&permit, &req).await?;
            Ok((SessionEventsOutcomeView::from(outcome), permit))
        })
        .await
    }

    /// Read memories associated with a session (`POST /v1/human/session_memories`, §13.2, §13.4).
    pub async fn session_memories(
        &self,
        input: SessionMemoriesInput,
    ) -> Result<SessionMemoriesOutcomeView, AppError> {
        if input.session_id.trim().is_empty() {
            return Err(AppError::invalid_request("会话 ID 不能为空。"));
        }
        let req = HumanSessionMemoriesRequest::from(input);
        self.guarded_content_read(|transport, permit| async move {
            let outcome = transport.read_session_memories(&permit, &req).await?;
            Ok((SessionMemoriesOutcomeView::from(outcome), permit))
        })
        .await
    }

    /// Search memories and conversations via `/v1/human/recall` without `caller` (zero online
    /// embedding egress, §6.5, §13.3, §13.4), enriching conversation hits with session titles
    /// in a single best-effort `/v1/human/sessions` batch lookup.
    pub async fn search(&self, input: SearchInput) -> Result<SearchResultView, AppError> {
        let trimmed = input.query.trim();
        let char_len = trimmed.chars().count();
        if char_len == 0 || char_len > MAX_RECALL_QUERY_CHARS || trimmed.contains('\0') {
            return Err(AppError::invalid_request(
                "搜索关键词不能为空，且长度不能超过 512 个字符。",
            ));
        }
        let query = trimmed.to_string();
        let projects = match input.project {
            crate::types::MemoryProjectFilterInput::All => RecallProjectFilter::All,
            crate::types::MemoryProjectFilterInput::Global => RecallProjectFilter::GlobalOnly,
            crate::types::MemoryProjectFilterInput::Project(pid) => {
                RecallProjectFilter::Only(ProjectId::from_raw(pid))
            }
        };
        let recall_req = RecallRequest {
            queries: vec![query.clone()],
            layer: input.layer.into(),
            projects,
            after: input.after,
            before: input.before,
            as_of: None,
            include_human_only_states: input.include_human_only_states,
            exclude_session: None,
            limit: DEFAULT_RECALL_LIMIT,
            cursor: input.cursor,
        };

        self.guarded_content_read(|transport, permit| async move {
            let outcome = transport.read_recall(&permit, &recall_req).await?;
            let result = match outcome {
                RecallOutcome::Ok(res) => res,
                RecallOutcome::InvalidRequest(reason) => {
                    return Err(map_recall_invalid_reason(reason));
                }
            };

            // Collect up to 100 unique session IDs from event hits and fetch titles in one call.
            let mut seen_sids = HashSet::new();
            let mut session_ids = Vec::new();
            for hit in &result.hits {
                if let RecallHitItem::Event(ev) = &hit.item {
                    for s in &ev.sessions {
                        if session_ids.len() >= MAX_SESSION_IDS_LOOKUP {
                            break;
                        }
                        if seen_sids.insert(s.session_id.as_str().to_string()) {
                            session_ids.push(s.session_id.clone());
                        }
                    }
                }
            }

            let mut session_titles: HashMap<String, ResolvedSessionTitle> = HashMap::new();
            if !session_ids.is_empty() {
                let batch_req = HumanSessionsRequest {
                    session_ids: Some(session_ids),
                    ..HumanSessionsRequest::default()
                };
                // Best-effort title lookup: failure never breaks search results (§13.4).
                if let Ok(resp) = transport.read_sessions(&permit, &batch_req).await {
                    for item in resp.items {
                        let (title, hidden_chars) = match item.title {
                            Some(raw) => {
                                let s = sanitize_for_display(&raw);
                                (Some(s.text), s.hidden_chars)
                            }
                            None => (None, false),
                        };
                        session_titles.insert(
                            item.session_id.as_str().to_string(),
                            ResolvedSessionTitle {
                                title,
                                title_source: item.title_source.into(),
                                hidden_chars,
                            },
                        );
                    }
                }
            }

            let view = SearchResultView::from_recall(result, &query, &session_titles);
            Ok((view, permit))
        })
        .await
    }

    // -----------------------------------------------------------------------
    // Presence-gated mutations
    // -----------------------------------------------------------------------

    /// Title of the version being acted on. `version_id` must be given whenever the operation names
    /// one: an update's proposed title can differ from the effective one the daemon opens by default.
    async fn best_effort_prompt_title(
        &self,
        memory_id: &MemoryId,
        version_id: Option<&VersionId>,
    ) -> Option<String> {
        if self.is_purge_in_progress() || self.gate.is_verified() {
            return None;
        }
        self.transport
            .peek_stored_title_for_prompt(memory_id, version_id)
            .await
    }

    /// Approve a proposed head version or reconfirm an existing effective version (§11.3, §11.4).
    pub async fn approve(&self, input: ApproveInput) -> Result<ApproveOutcomeView, AppError> {
        if input.memory_id.trim().is_empty() || input.version_id.trim().is_empty() {
            return Err(AppError::invalid_request("记忆 ID 与版本 ID 不能为空。"));
        }
        let content_hash = decode_hex32(&input.content_hash)
            .map_err(|_| AppError::invalid_request("内容指纹格式无效。"))?;
        let expected_state = parse_expected_state(input.expected_state)?;
        let memory_id = MemoryId::from_raw(input.memory_id);
        let version_id = VersionId::from_raw(input.version_id);

        let stored_title = self
            .best_effort_prompt_title(&memory_id, Some(&version_id))
            .await;
        let permit = self
            .gate
            .authorize_mutate(PromptSpec::single(PromptAction::Approve, stored_title))
            .await?;

        let req = HumanApproveRequest {
            memory_id,
            version_id,
            content_hash,
            supersede_decision: input.supersede_decision.map(Into::into),
            reason: input.reason,
            expected_state: Some(expected_state),
        };
        let outcome = self.transport.send_approve(permit, &req).await?;
        Ok(outcome.into())
    }

    /// Batch-approve 1–20 distinct pending items with a single presence check (§6.2, §11.3, §11.4).
    ///
    /// Re-fetches each item's latest pending state before submitting, skips items whose version,
    /// hash, or observed `expected_state` changed or that update an existing effective memory /
    /// supersede another memory / carry an archive proposal, submits each approval bound to the
    /// user's observed `expected_state` (never replaced by the pre-read), continues across per-item
    /// business failures, and stops immediately upon [`AppErrorKind::OutcomeUnknown`] or a lost
    /// connection (marking remaining items `NotSubmitted`), so an unreachable daemon is not retried
    /// once per item.
    #[allow(clippy::too_many_lines)]
    pub async fn batch_approve(
        &self,
        input: BatchApproveInput,
    ) -> Result<BatchApproveResultView, AppError> {
        if input.items.is_empty() || input.items.len() > MAX_BATCH_APPROVE_ITEMS {
            return Err(AppError::invalid_request(
                "批量批准一次必须选择 1 到 20 条记忆。",
            ));
        }

        let mut seen = HashSet::with_capacity(input.items.len());
        let mut parsed = Vec::with_capacity(input.items.len());
        for item in input.items {
            if item.memory_id.trim().is_empty() || item.version_id.trim().is_empty() {
                return Err(AppError::invalid_request("记忆 ID 与版本 ID 不能为空。"));
            }
            if !seen.insert(item.memory_id.clone()) {
                return Err(AppError::invalid_request("批量批准列表包含重复的记忆。"));
            }
            let hash = decode_hex32(&item.content_hash)
                .map_err(|_| AppError::invalid_request("内容指纹格式无效。"))?;
            let expected_state = parse_expected_state(item.expected_state)?;
            parsed.push((
                MemoryId::from_raw(item.memory_id),
                VersionId::from_raw(item.version_id),
                hash,
                expected_state,
            ));
        }

        let mut batch_permit = self
            .gate
            .authorize_mutate_batch(
                PromptSpec::batch(PromptAction::BatchApprove, parsed.len()),
                parsed.len(),
            )
            .await?;

        let mut results = Vec::with_capacity(parsed.len());
        let mut stopped_on_unknown = false;
        let mut stop_message: Option<&'static str> = None;

        for (memory_id, version_id, content_hash, expected_state) in parsed {
            let mid_str = memory_id.as_str().to_string();
            if let Some(message) = stop_message {
                results.push(BatchApproveItemResult {
                    memory_id: mid_str,
                    result: BatchApproveItemStatus::NotSubmitted {
                        message: message.to_string(),
                    },
                });
                continue;
            }

            if let Some((reason, message)) =
                batch_expected_state_skip_reason(&expected_state, &version_id)
            {
                results.push(BatchApproveItemResult {
                    memory_id: mid_str,
                    result: BatchApproveItemStatus::Skipped {
                        reason,
                        message: message.to_string(),
                    },
                });
                continue;
            }

            let read_permit = ContentReadPermit::from_batch(&batch_permit);
            let latest_resp = match self
                .transport
                .read_review(
                    &read_permit,
                    &HumanReviewRequest {
                        memory_id: Some(memory_id.clone()),
                        limit: Some(1),
                        ..HumanReviewRequest::default()
                    },
                )
                .await
            {
                Ok(r) => r,
                Err(err) => {
                    if is_connection_failure(err.kind) {
                        stop_message = Some(BATCH_STOPPED_DISCONNECTED);
                    }
                    results.push(BatchApproveItemResult {
                        memory_id: mid_str,
                        result: BatchApproveItemStatus::Failed {
                            code: err
                                .code
                                .unwrap_or_else(|| "review_fetch_failed".to_string()),
                            message: err.message,
                        },
                    });
                    continue;
                }
            };

            let Some(latest) = latest_resp.items.into_iter().next() else {
                results.push(BatchApproveItemResult {
                    memory_id: mid_str,
                    result: BatchApproveItemStatus::Skipped {
                        reason: BatchApproveSkipReason::NotPending,
                        message: "该记忆已不在待审列表中。".to_string(),
                    },
                });
                continue;
            };

            if let Some((reason, message)) =
                batch_skip_reason(&latest, &version_id, &content_hash, &expected_state)
            {
                results.push(BatchApproveItemResult {
                    memory_id: mid_str,
                    result: BatchApproveItemStatus::Skipped {
                        reason,
                        message: message.to_string(),
                    },
                });
                continue;
            }

            let Some(item_permit) = batch_permit.take_one() else {
                results.push(BatchApproveItemResult {
                    memory_id: mid_str,
                    result: BatchApproveItemStatus::NotSubmitted {
                        message: "批量许可额度已用尽，未提交。".to_string(),
                    },
                });
                continue;
            };

            let req = HumanApproveRequest {
                memory_id,
                version_id: version_id.clone(),
                content_hash,
                supersede_decision: None,
                reason: input.reason.clone(),
                expected_state: Some(expected_state),
            };
            match self.transport.send_approve(item_permit, &req).await {
                Ok(ApproveOutcome::Approved { version_id, .. }) => {
                    results.push(BatchApproveItemResult {
                        memory_id: mid_str,
                        result: BatchApproveItemStatus::Approved {
                            version_id: version_id.as_str().to_string(),
                        },
                    });
                }
                Ok(other) => {
                    let (code, message) = describe_approve_failure(&other);
                    results.push(BatchApproveItemResult {
                        memory_id: mid_str,
                        result: BatchApproveItemStatus::Failed { code, message },
                    });
                }
                Err(err) if err.kind == AppErrorKind::OutcomeUnknown => {
                    stopped_on_unknown = true;
                    stop_message = Some(BATCH_STOPPED_UNKNOWN);
                    results.push(BatchApproveItemResult {
                        memory_id: mid_str,
                        result: BatchApproveItemStatus::OutcomeUnknown { error: err },
                    });
                }
                Err(err) => {
                    if err.code.as_deref() == Some("purge_in_progress") {
                        stop_message = Some(BATCH_STOPPED_PURGE);
                    } else if is_connection_failure(err.kind) {
                        stop_message = Some(BATCH_STOPPED_DISCONNECTED);
                    }
                    results.push(BatchApproveItemResult {
                        memory_id: mid_str,
                        result: BatchApproveItemStatus::Failed {
                            code: err.code.unwrap_or_else(|| "request_failed".to_string()),
                            message: err.message,
                        },
                    });
                }
            }
        }

        Ok(BatchApproveResultView {
            results,
            stopped_on_unknown,
        })
    }

    /// Batch-dismiss up to 20 selected pending proposals one by one under a single presence
    /// verification (`Mutate`, §11.4, §11.5).
    ///
    /// Re-fetches each item's current pending state before dismissing, skips changed/non-pending
    /// items cleanly, and immediately stops submitting remaining items on `OutcomeUnknown`,
    /// disconnect, or an active hard delete.
    #[allow(clippy::too_many_lines)]
    pub async fn batch_dismiss(
        &self,
        input: BatchDismissInput,
    ) -> Result<BatchDismissResultView, AppError> {
        self.ensure_no_purge_in_progress()?;
        if input.items.is_empty() {
            return Err(AppError::invalid_request("请选择至少一条待审记忆。"));
        }
        if input.items.len() > MAX_BATCH_APPROVE_ITEMS {
            return Err(AppError::invalid_request(
                "单次批量驳回最多支持 20 条记忆。",
            ));
        }

        let mut seen = HashSet::with_capacity(input.items.len());
        let mut parsed = Vec::with_capacity(input.items.len());
        for item in input.items {
            if item.memory_id.trim().is_empty() || item.version_id.trim().is_empty() {
                return Err(AppError::invalid_request("记忆 ID 与版本 ID 不能为空。"));
            }
            if !seen.insert(item.memory_id.clone()) {
                return Err(AppError::invalid_request("批量驳回列表包含重复的记忆。"));
            }
            let expected_state = parse_expected_state(item.expected_state)?;
            parsed.push((
                MemoryId::from_raw(item.memory_id),
                VersionId::from_raw(item.version_id),
                expected_state,
            ));
        }

        let mut batch_permit = self
            .gate
            .authorize_mutate_batch(
                PromptSpec::batch(PromptAction::BatchDismiss, parsed.len()),
                parsed.len(),
            )
            .await?;

        let mut results = Vec::with_capacity(parsed.len());
        let mut stopped_on_unknown = false;
        let mut stop_message: Option<&'static str> = None;

        for (memory_id, version_id, expected_state) in parsed {
            let mid_str = memory_id.as_str().to_string();
            if let Some(message) = stop_message {
                results.push(BatchDismissItemResult {
                    memory_id: mid_str,
                    result: BatchDismissItemStatus::NotSubmitted {
                        message: message.to_string(),
                    },
                });
                continue;
            }

            let read_permit = ContentReadPermit::from_batch(&batch_permit);
            let latest_resp = match self
                .transport
                .read_review(
                    &read_permit,
                    &HumanReviewRequest {
                        memory_id: Some(memory_id.clone()),
                        limit: Some(1),
                        ..HumanReviewRequest::default()
                    },
                )
                .await
            {
                Ok(r) => r,
                Err(err) => {
                    if is_connection_failure(err.kind) {
                        stop_message = Some(BATCH_STOPPED_DISCONNECTED);
                    }
                    results.push(BatchDismissItemResult {
                        memory_id: mid_str,
                        result: BatchDismissItemStatus::Failed {
                            code: err
                                .code
                                .unwrap_or_else(|| "review_fetch_failed".to_string()),
                            message: err.message,
                        },
                    });
                    continue;
                }
            };

            let Some(latest) = latest_resp.items.into_iter().next() else {
                results.push(BatchDismissItemResult {
                    memory_id: mid_str,
                    result: BatchDismissItemStatus::Skipped {
                        reason: BatchDismissSkipReason::NotPending,
                        message: "该记忆已不在待审列表中。".to_string(),
                    },
                });
                continue;
            };

            if latest.head_state != HeadState::Proposed {
                results.push(BatchDismissItemResult {
                    memory_id: mid_str,
                    result: BatchDismissItemStatus::Skipped {
                        reason: BatchDismissSkipReason::NotProposed,
                        message: "当前头版本不是待审提议，已跳过。".to_string(),
                    },
                });
                continue;
            }

            if latest.head_version_id != version_id
                || latest.head_version_id != expected_state.head_version_id
                || latest.head_state != expected_state.head_state
                || latest.effective_version_id != expected_state.effective_version_id
                || latest.pinned_at.is_some() != expected_state.pinned
                || latest
                    .pending_archive_proposal
                    .as_ref()
                    .map(|p| &p.review_id)
                    != expected_state.archive_proposal_review_id.as_ref()
            {
                results.push(BatchDismissItemResult {
                    memory_id: mid_str,
                    result: BatchDismissItemStatus::Skipped {
                        reason: BatchDismissSkipReason::StateChanged,
                        message: "该记忆在打开后发生了变化，已跳过。".to_string(),
                    },
                });
                continue;
            }

            let Some(item_permit) = batch_permit.take_one() else {
                results.push(BatchDismissItemResult {
                    memory_id: mid_str,
                    result: BatchDismissItemStatus::NotSubmitted {
                        message: "批量许可额度已用尽，未提交。".to_string(),
                    },
                });
                continue;
            };

            let req = HumanDismissRequest {
                memory_id,
                version_id: version_id.clone(),
                reason: input.reason.clone(),
                expected_state: Some(expected_state),
            };
            match self.transport.send_dismiss(item_permit, &req).await {
                Ok(DismissOutcome::Dismissed { version_id, .. }) => {
                    results.push(BatchDismissItemResult {
                        memory_id: mid_str,
                        result: BatchDismissItemStatus::Dismissed {
                            version_id: version_id.as_str().to_string(),
                        },
                    });
                }
                Ok(DismissOutcome::NotFound) => {
                    results.push(BatchDismissItemResult {
                        memory_id: mid_str,
                        result: BatchDismissItemStatus::Skipped {
                            reason: BatchDismissSkipReason::NotPending,
                            message: "该记忆已不存在或已不在待审列表中。".to_string(),
                        },
                    });
                }
                Ok(DismissOutcome::NotHead { .. } | DismissOutcome::NotProposed { .. }) => {
                    results.push(BatchDismissItemResult {
                        memory_id: mid_str,
                        result: BatchDismissItemStatus::Skipped {
                            reason: BatchDismissSkipReason::StateChanged,
                            message: "该记忆的待审状态已变化，已跳过。".to_string(),
                        },
                    });
                }
                Ok(DismissOutcome::ValidationFailed(_)) => {
                    results.push(BatchDismissItemResult {
                        memory_id: mid_str,
                        result: BatchDismissItemStatus::Failed {
                            code: "validation_failed".to_string(),
                            message: "驳回参数校验未通过。".to_string(),
                        },
                    });
                }
                Err(err) if err.kind == AppErrorKind::OutcomeUnknown => {
                    stopped_on_unknown = true;
                    stop_message = Some(BATCH_STOPPED_UNKNOWN);
                    results.push(BatchDismissItemResult {
                        memory_id: mid_str,
                        result: BatchDismissItemStatus::OutcomeUnknown { error: err },
                    });
                }
                Err(err) => {
                    if err.code.as_deref() == Some("purge_in_progress") {
                        stop_message = Some(BATCH_STOPPED_PURGE);
                    } else if is_connection_failure(err.kind) {
                        stop_message = Some(BATCH_STOPPED_DISCONNECTED);
                    }
                    results.push(BatchDismissItemResult {
                        memory_id: mid_str,
                        result: BatchDismissItemStatus::Failed {
                            code: err.code.unwrap_or_else(|| "request_failed".to_string()),
                            message: err.message,
                        },
                    });
                }
            }
        }

        Ok(BatchDismissResultView {
            results,
            stopped_on_unknown,
        })
    }

    /// Edit and approve a memory version (§11.3, §11.4).
    ///
    /// Verifies the opened header against the caller's observed `expected_state` before checking
    /// whether `title`, `body`, `category`, and `stance` are identical to `expected_version`. If
    /// unchanged, routes to plain `approve` with the user's `expected_state`; otherwise routes to
    /// `POST /v1/human/edit` with the user's `expected_state` and returns all `RememberOutcome`
    /// variants (including `Duplicate`) honestly.
    pub async fn edit_and_approve(
        &self,
        input: EditAndApproveInput,
    ) -> Result<EditAndApproveOutcomeView, AppError> {
        if input.memory_id.trim().is_empty() || input.expected_version.trim().is_empty() {
            return Err(AppError::invalid_request("记忆 ID 与版本 ID 不能为空。"));
        }
        let expected_hash = decode_hex32(&input.expected_content_hash)
            .map_err(|_| AppError::invalid_request("内容指纹格式无效。"))?;
        let expected_state = parse_expected_state(input.expected_state)?;
        let memory_id = MemoryId::from_raw(input.memory_id);
        let expected_version = VersionId::from_raw(input.expected_version);

        // Prompt uses stored title from daemon (never caller-supplied `input.title`/`body`/`reason`).
        let stored_title = self
            .best_effort_prompt_title(&memory_id, Some(&expected_version))
            .await;
        let permit = self
            .gate
            .authorize_mutate(PromptSpec::single(
                PromptAction::EditAndApprove,
                stored_title,
            ))
            .await?;

        let read_permit = ContentReadPermit::from_mutate(&permit);
        let opened = self
            .transport
            .read_open(
                &read_permit,
                &HumanOpenRequest {
                    target: OpenTarget::Memory {
                        memory_id: memory_id.clone(),
                        version_id: Some(expected_version.clone()),
                    },
                    include_human_only_states: true,
                },
            )
            .await?;

        match opened {
            OpenOutcome::MemoryNotFound
            | OpenOutcome::VersionNotFound
            | OpenOutcome::VersionDismissed => Err(AppError::memory_changed()),
            OpenOutcome::Memory(detail) => {
                if !open_header_matches_expected(&detail, &expected_state) {
                    return Err(AppError::memory_changed());
                }
                if detail.version.content_hash != expected_hash {
                    return Ok(EditAndApproveOutcomeView::ContentHashMismatch);
                }
                let title_unchanged = input.title == detail.version.title
                    || input.title == sanitize_for_display(&detail.version.title).text;
                let body_unchanged = input.body == detail.version.body
                    || input.body == sanitize_for_display(&detail.version.body).text;
                let unchanged = title_unchanged
                    && body_unchanged
                    && detail.version.meta.category == input.category.into()
                    && detail.version.meta.stance == input.stance.into();

                if unchanged {
                    let approve_req = HumanApproveRequest {
                        memory_id,
                        version_id: expected_version,
                        content_hash: expected_hash,
                        supersede_decision: input.supersede_decision.map(Into::into),
                        reason: (!input.reason.trim().is_empty()).then_some(input.reason),
                        expected_state: Some(expected_state),
                    };
                    let outcome = self.transport.send_approve(permit, &approve_req).await?;
                    Ok(EditAndApproveOutcomeView::from_approve(
                        &approve_req.memory_id,
                        outcome,
                    ))
                } else {
                    let edit_req = HumanEditRequest {
                        memory_id,
                        expected_version,
                        category: input.category.into(),
                        stance: input.stance.into(),
                        title: input.title,
                        body: input.body,
                        reason: input.reason,
                        supersede_decision: input.supersede_decision.map(Into::into),
                        expected_state: Some(expected_state),
                    };
                    let outcome = self.transport.send_edit(permit, &edit_req).await?;
                    Ok(EditAndApproveOutcomeView::from_remember(outcome))
                }
            }
            OpenOutcome::Events(_) => Err(AppError::new(
                AppErrorKind::DaemonError,
                "守护进程返回了意外的响应类型。",
            )),
        }
    }

    /// Dismiss a single proposed version (`POST /v1/human/dismiss`).
    pub async fn dismiss(&self, input: DismissInput) -> Result<DismissOutcomeView, AppError> {
        if input.memory_id.trim().is_empty() || input.version_id.trim().is_empty() {
            return Err(AppError::invalid_request("记忆 ID 与版本 ID 不能为空。"));
        }
        let expected_state = parse_expected_state(input.expected_state)?;
        let memory_id = MemoryId::from_raw(input.memory_id);
        let version_id = VersionId::from_raw(input.version_id);
        let stored_title = self
            .best_effort_prompt_title(&memory_id, Some(&version_id))
            .await;
        let permit = self
            .gate
            .authorize_mutate(PromptSpec::single(PromptAction::Dismiss, stored_title))
            .await?;

        let outcome = self
            .transport
            .send_dismiss(
                permit,
                &HumanDismissRequest {
                    memory_id,
                    version_id,
                    reason: input.reason,
                    expected_state: Some(expected_state),
                },
            )
            .await?;
        Ok(outcome.into())
    }

    /// Dismiss all proposed heads from a session (`POST /v1/human/dismiss_session`).
    pub async fn dismiss_session(
        &self,
        input: DismissSessionInput,
    ) -> Result<BatchDismissOutcomeView, AppError> {
        if input.provider.trim().is_empty() || input.native_session_id.trim().is_empty() {
            return Err(AppError::invalid_request("来源与会话 ID 不能为空。"));
        }
        let permit = self
            .gate
            .authorize_mutate(PromptSpec::action_only(PromptAction::DismissSession))
            .await?;

        let outcome = self
            .transport
            .send_dismiss_session(
                permit,
                &HumanDismissSessionRequest {
                    provider: input.provider,
                    native_session_id: input.native_session_id,
                    reason: input.reason,
                },
            )
            .await?;
        Ok(outcome.into())
    }

    /// Archive a memory (`POST /v1/human/archive`).
    pub async fn archive(&self, input: ArchiveInput) -> Result<ArchiveOutcomeView, AppError> {
        if input.memory_id.trim().is_empty() {
            return Err(AppError::invalid_request("记忆 ID 不能为空。"));
        }
        let expected_state = parse_expected_state(input.expected_state)?;
        let memory_id = MemoryId::from_raw(input.memory_id);
        let expected_version = input.expected_version.map(VersionId::from_raw);
        let stored_title = self
            .best_effort_prompt_title(&memory_id, expected_version.as_ref())
            .await;
        let permit = self
            .gate
            .authorize_mutate(PromptSpec::single(PromptAction::Archive, stored_title))
            .await?;

        let outcome = self
            .transport
            .send_archive(
                permit,
                &HumanArchiveRequest {
                    memory_id,
                    expected_version,
                    reason: input.reason,
                    expected_state: Some(expected_state),
                },
            )
            .await?;
        Ok(outcome.into())
    }

    /// Keep a memory and dismiss its pending archive proposal (`POST /v1/human/dismiss_archive`).
    pub async fn dismiss_archive(
        &self,
        input: MemoryIdReasonInput,
    ) -> Result<DismissArchiveOutcomeView, AppError> {
        if input.memory_id.trim().is_empty() {
            return Err(AppError::invalid_request("记忆 ID 不能为空。"));
        }
        let expected_state = parse_expected_state(input.expected_state)?;
        let memory_id = MemoryId::from_raw(input.memory_id);
        let stored_title = self.best_effort_prompt_title(&memory_id, None).await;
        let permit = self
            .gate
            .authorize_mutate(PromptSpec::single(
                PromptAction::DismissArchive,
                stored_title,
            ))
            .await?;

        let outcome = self
            .transport
            .send_dismiss_archive(
                permit,
                &HumanDismissArchiveRequest {
                    memory_id,
                    reason: input.reason,
                    expected_state: Some(expected_state),
                },
            )
            .await?;
        Ok(outcome.into())
    }

    /// Revoke the effective status of a memory (`POST /v1/human/revoke`).
    pub async fn revoke(&self, input: MemoryIdReasonInput) -> Result<RevokeOutcomeView, AppError> {
        if input.memory_id.trim().is_empty() {
            return Err(AppError::invalid_request("记忆 ID 不能为空。"));
        }
        let expected_state = parse_expected_state(input.expected_state)?;
        let memory_id = MemoryId::from_raw(input.memory_id);
        let stored_title = self.best_effort_prompt_title(&memory_id, None).await;
        let permit = self
            .gate
            .authorize_mutate(PromptSpec::single(PromptAction::Revoke, stored_title))
            .await?;

        let outcome = self
            .transport
            .send_revoke(
                permit,
                &HumanRevokeRequest {
                    memory_id,
                    reason: input.reason,
                    expected_state: Some(expected_state),
                },
            )
            .await?;
        Ok(outcome.into())
    }

    /// Restore an archived or superseded memory (`POST /v1/human/restore`).
    pub async fn restore(
        &self,
        input: MemoryIdReasonInput,
    ) -> Result<RestoreOutcomeView, AppError> {
        if input.memory_id.trim().is_empty() {
            return Err(AppError::invalid_request("记忆 ID 不能为空。"));
        }
        let expected_state = parse_expected_state(input.expected_state)?;
        let memory_id = MemoryId::from_raw(input.memory_id);
        let stored_title = self.best_effort_prompt_title(&memory_id, None).await;
        let permit = self
            .gate
            .authorize_mutate(PromptSpec::single(PromptAction::Restore, stored_title))
            .await?;

        let outcome = self
            .transport
            .send_restore(
                permit,
                &HumanRestoreRequest {
                    memory_id,
                    reason: input.reason,
                    expected_state: Some(expected_state),
                },
            )
            .await?;
        Ok(outcome.into())
    }

    /// Pin an effective memory (`POST /v1/human/pin`).
    pub async fn pin(&self, input: MemoryIdReasonInput) -> Result<PinOutcomeView, AppError> {
        if input.memory_id.trim().is_empty() {
            return Err(AppError::invalid_request("记忆 ID 不能为空。"));
        }
        let expected_state = parse_expected_state(input.expected_state)?;
        let memory_id = MemoryId::from_raw(input.memory_id);
        let stored_title = self.best_effort_prompt_title(&memory_id, None).await;
        let permit = self
            .gate
            .authorize_mutate(PromptSpec::single(PromptAction::Pin, stored_title))
            .await?;

        let outcome = self
            .transport
            .send_pin(
                permit,
                &HumanPinRequest {
                    memory_id,
                    reason: input.reason,
                    expected_state: Some(expected_state),
                },
            )
            .await?;
        Ok(outcome.into())
    }

    /// Unpin a pinned memory (`POST /v1/human/unpin`).
    pub async fn unpin(&self, input: MemoryIdReasonInput) -> Result<UnpinOutcomeView, AppError> {
        if input.memory_id.trim().is_empty() {
            return Err(AppError::invalid_request("记忆 ID 不能为空。"));
        }
        let expected_state = parse_expected_state(input.expected_state)?;
        let memory_id = MemoryId::from_raw(input.memory_id);
        let stored_title = self.best_effort_prompt_title(&memory_id, None).await;
        let permit = self
            .gate
            .authorize_mutate(PromptSpec::single(PromptAction::Unpin, stored_title))
            .await?;

        let outcome = self
            .transport
            .send_unpin(
                permit,
                &HumanUnpinRequest {
                    memory_id,
                    reason: input.reason,
                    expected_state: Some(expected_state),
                },
            )
            .await?;
        Ok(outcome.into())
    }
}

async fn fetch_combined_memory_detail(
    transport: &RpcTransport,
    permit: &ContentReadPermit,
    memory_id: &MemoryId,
    version_id: Option<&VersionId>,
) -> Result<MemoryDetailOutcomeView, AppError> {
    for attempt in 0..2 {
        let open_outcome = transport
            .read_open(
                permit,
                &HumanOpenRequest {
                    target: OpenTarget::Memory {
                        memory_id: memory_id.clone(),
                        version_id: version_id.cloned(),
                    },
                    include_human_only_states: true,
                },
            )
            .await?;

        let detail = match open_outcome {
            OpenOutcome::Memory(d) => *d,
            OpenOutcome::MemoryNotFound => return Ok(MemoryDetailOutcomeView::NotFound),
            OpenOutcome::VersionNotFound | OpenOutcome::VersionDismissed => {
                return Ok(MemoryDetailOutcomeView::VersionNotFound);
            }
            OpenOutcome::Events(_) => {
                return Err(AppError::new(
                    AppErrorKind::DaemonError,
                    "守护进程返回了意外的响应类型。",
                ));
            }
        };

        let hist_outcome = transport
            .read_memory_history(
                permit,
                &HumanMemoryHistoryRequest {
                    memory_id: memory_id.clone(),
                    version_id: Some(detail.version.meta.version_id.clone()),
                },
            )
            .await?;

        let history = match hist_outcome {
            MemoryHistoryOutcome::Found(h) => h,
            MemoryHistoryOutcome::NotFound => return Ok(MemoryDetailOutcomeView::NotFound),
        };

        if detail.head_version_id != history.head_version_id {
            if attempt == 0 {
                // Head version changed between `open` and `memory_history`: retry once (§11.3).
                continue;
            }
            return Err(AppError::memory_changed());
        }

        return Ok(MemoryDetailOutcomeView::Found(Box::new(
            MemoryDetailView::from_open_and_history(detail, history),
        )));
    }

    unreachable!("loop always returns on attempt 1")
}

fn map_recall_invalid_reason(reason: RecallInvalidReason) -> AppError {
    match reason {
        RecallInvalidReason::TooManyQueries => AppError::with_code(
            AppErrorKind::InvalidRequest,
            "too_many_queries",
            "搜索条件过多。",
        ),
        RecallInvalidReason::QueryTooLong => AppError::with_code(
            AppErrorKind::InvalidRequest,
            "query_too_long",
            "搜索关键词过长，请控制在 512 个字符以内。",
        ),
        RecallInvalidReason::InvalidLimit => AppError::with_code(
            AppErrorKind::InvalidRequest,
            "invalid_limit",
            "分页大小不合法。",
        ),
        RecallInvalidReason::InvalidCursor => AppError::with_code(
            AppErrorKind::InvalidRequest,
            "invalid_cursor",
            "翻页游标无效，请重新搜索。",
        ),
        RecallInvalidReason::CursorQueryMismatch => AppError::with_code(
            AppErrorKind::InvalidRequest,
            "cursor_query_mismatch",
            "搜索条件或模型已变化，请重新搜索。",
        ),
    }
}

fn parse_expected_state(input: ExpectedMemoryStateInput) -> Result<ExpectedMemoryState, AppError> {
    if input.head_version_id.trim().is_empty() {
        return Err(AppError::invalid_request(
            "预期状态的最新版本 ID 不能为空。",
        ));
    }
    if let Some(ref target) = input.supersede_target
        && (target.memory_id.trim().is_empty() || target.head_version_id.trim().is_empty())
    {
        return Err(AppError::invalid_request("预期状态的取代目标信息不完整。"));
    }
    Ok(input.into())
}

fn open_header_matches_expected(
    detail: &siltbed_core::api::read::MemoryDetail,
    expected: &ExpectedMemoryState,
) -> bool {
    detail.head_version_id == expected.head_version_id
        && detail.head_state == expected.head_state
        && detail.effective_version_id == expected.effective_version_id
        && detail.pinned_at.is_some() == expected.pinned
        && detail.archived_at.is_some() == expected.archived
        && detail.superseded_by == expected.superseded_by
}

fn expected_state_from_review_item(
    item: &siltbed_core::api::memory::PendingReviewItem,
) -> ExpectedMemoryState {
    ExpectedMemoryState {
        head_version_id: item.head_version_id.clone(),
        head_state: item.head_state,
        effective_version_id: item.effective_version_id.clone(),
        archive_proposal_review_id: item
            .pending_archive_proposal
            .as_ref()
            .map(|p| p.review_id.clone()),
        pinned: item.pinned_at.is_some(),
        archived: false,
        superseded_by: None,
        supersede_target: item
            .pending_supersede
            .as_ref()
            .map(|t| ExpectedSupersedeTarget {
                memory_id: t.memory_id.clone(),
                head_version_id: t.head_version_id.clone(),
                effective_version_id: t.effective_version_id.clone(),
            }),
    }
}

fn batch_expected_state_skip_reason(
    expected_state: &ExpectedMemoryState,
    expected_version: &VersionId,
) -> Option<(BatchApproveSkipReason, &'static str)> {
    if expected_state.archive_proposal_review_id.is_some() {
        return Some((
            BatchApproveSkipReason::HasArchiveProposal,
            "包含待处理的归档提议，不能批量批准。",
        ));
    }
    if expected_state.supersede_target.is_some() {
        return Some((
            BatchApproveSkipReason::HasPendingSupersede,
            "会取代另一条记忆，请单独确认。",
        ));
    }
    if expected_state.effective_version_id.is_some() {
        return Some((
            BatchApproveSkipReason::UpdatesExistingMemory,
            "属于对已有生效记忆的更新，不能批量批准。",
        ));
    }
    if expected_state.archived
        || expected_state.superseded_by.is_some()
        || expected_state.head_state != HeadState::Proposed
    {
        return Some((
            BatchApproveSkipReason::NotPending,
            "当前版本不处于待审状态。",
        ));
    }
    if expected_state.head_version_id != *expected_version {
        return Some((
            BatchApproveSkipReason::ContentChanged,
            "版本或内容已发生变化，请重新查看。",
        ));
    }
    None
}

const BATCH_STOPPED_UNKNOWN: &str = "前一条改动结果未知，此条未提交。";
const BATCH_STOPPED_DISCONNECTED: &str = "与守护进程的连接已中断，此条未提交。";
const BATCH_STOPPED_PURGE: &str = "正在执行永久删除，此条未提交。";

/// Failures that will repeat for every following request, so a batch must stop at the first one.
const fn is_connection_failure(kind: AppErrorKind) -> bool {
    matches!(
        kind,
        AppErrorKind::NotInstalled
            | AppErrorKind::DaemonUnavailable
            | AppErrorKind::ClientOutdated
            | AppErrorKind::DaemonOutdated
    )
}

fn batch_skip_reason(
    latest: &siltbed_core::api::memory::PendingReviewItem,
    expected_version: &VersionId,
    expected_hash: &[u8; 32],
    expected_state: &ExpectedMemoryState,
) -> Option<(BatchApproveSkipReason, &'static str)> {
    if latest.head_version_id != *expected_version || latest.head_content_hash != *expected_hash {
        return Some((
            BatchApproveSkipReason::ContentChanged,
            "版本或内容已发生变化，请重新查看。",
        ));
    }
    if latest.pending_archive_proposal.is_some() {
        return Some((
            BatchApproveSkipReason::HasArchiveProposal,
            "包含待处理的归档提议，不能批量批准。",
        ));
    }
    if latest.pending_supersede.is_some() {
        return Some((
            BatchApproveSkipReason::HasPendingSupersede,
            "会取代另一条记忆，请单独确认。",
        ));
    }
    if latest.effective_version_id.is_some() {
        return Some((
            BatchApproveSkipReason::UpdatesExistingMemory,
            "属于对已有生效记忆的更新，不能批量批准。",
        ));
    }
    if !latest.needs_approval {
        return Some((
            BatchApproveSkipReason::NotPending,
            "当前版本不处于待审状态。",
        ));
    }
    if expected_state_from_review_item(latest) != *expected_state {
        return Some((
            BatchApproveSkipReason::ContentChanged,
            "记忆状态已发生变化，请重新查看。",
        ));
    }
    None
}
