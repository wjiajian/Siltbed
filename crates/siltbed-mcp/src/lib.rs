//! `rmcp` stdio MCP server for Siltbed (§3.15).
//!
//! Architectural invariants:
//! - Terminates the MCP protocol inside `silt mcp`; communicates with `memoryd` strictly
//!   via [`siltbed_api::agent::AgentClient`] over UDS `/v1/*`.
//! - Depends neither on `siltbed-human-api` nor on `siltbed-rpc` or `siltbed-store`, so approval,
//!   locking and hard delete cannot be called from here:
//!
//! ```compile_fail,E0432
//! use siltbed_human_api::HumanClient;
//! ```
//!
//! ```compile_fail,E0432
//! use siltbed_rpc::Connector;
//! ```
//!
//! - Probes an already-running `memoryd` for up to 300 ms during `initialize` and `tools/list`
//!   without spawning it, filtering tools/instructions per the active access tier (§3.5);
//!   spawns/connects lazily on the first tool call.
//! - Exposes the exact 6 orthogonal tools (`bootstrap`, `page`, `recall`, `open`, `remember`, `archive`).

mod params;
mod render;

use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{
    CacheScope, CallToolResult, ContentBlock, Implementation, InitializeRequestParams,
    InitializeResult, ListToolsResult, PaginatedRequestParams, ProtocolVersion, ResultType,
    ServerCapabilities, ServerConfig,
};
use rmcp::service::{RequestContext, RoleServer};
use rmcp::{ErrorData as RmcpError, ServerHandler, ServiceExt, tool, tool_handler, tool_router};
use siltbed_api::ApiError;
use siltbed_api::agent::AgentClient;
use siltbed_api::routes::error_codes;
use siltbed_api::scene::{
    MAX_CHILD_REPO_CANDIDATES, collect_from_process, infer_client_name, list_child_git_repos,
};
use siltbed_core::api::agent::{
    AgentArchiveRequest, AgentBootstrapRequest, AgentContext, AgentOpenRequest, AgentPageRequest,
    AgentRecallRequest, AgentRememberRequest, CallerIdentity,
};
use siltbed_core::api::limits::DEFAULT_RECALL_LIMIT;
use siltbed_core::api::memory::{ArchiveOutcome, RememberOutcome, ValidationFailure};
use siltbed_core::api::read::OpenEventsOutcome;
use siltbed_core::api::rpc::{
    BootstrapProjectSelector, OpenOutcome, OpenTarget, ReadProjectSelector,
};
use siltbed_core::api::search::RecallOutcome;
use siltbed_core::budget::DEFAULT_TOOL_RESPONSE_TOKEN_BUDGET;
use siltbed_core::ids::{EventId, MemoryId, ProjectId, SessionId, VersionId};
use siltbed_core::model::{AgentAccessMode, Lifecycle, Scope, Stance};
use siltbed_core::paths::SiltbedPaths;
use siltbed_core::recall::{RecallInvalidReason, RecallLayer};
use thiserror::Error;
use tracing::info;

use crate::params::{
    ArchiveParams, BootstrapParams, OpenParams, PageParams, RecallParams, RememberParams,
    parse_timestamp_ms,
};

/// Hard cap on probing a running daemon during `initialize` and `tools/list` (§3.5).
const ACCESS_PROBE_TIMEOUT: Duration = Duration::from_millis(300);

const SERVER_INSTRUCTIONS_FULL: &str = "Siltbed stores durable user preferences, project decisions, and past coding conversations locally. Use `page` when you want a comprehensive overview of active decisions and rules for a project, `recall` when you need specific prior decisions, preferences, or past sessions not already in view, and `open` to read full details. Use `remember` when the user asks you to save a durable preference, decision, or handoff (include the user's exact sentence in `quote`), and never store passwords or secrets.";

const SERVER_INSTRUCTIONS_WRITE_ONLY: &str = "Siltbed agent read access is disabled by the user (write-only mode). You may use `remember` when the user asks you to save a durable preference, decision, or handoff for human review, and never store passwords or secrets. Do not attempt to read memories or transcripts by other means.";

const SERVER_INSTRUCTIONS_HUMAN_ONLY: &str = "Siltbed agent access is disabled by the user. Do not call memory tools or attempt to read Siltbed data by other means.";

const fn instructions_for_mode(mode: AgentAccessMode) -> &'static str {
    match mode {
        AgentAccessMode::Full => SERVER_INSTRUCTIONS_FULL,
        AgentAccessMode::WriteOnly => SERVER_INSTRUCTIONS_WRITE_ONLY,
        AgentAccessMode::HumanOnly => SERVER_INSTRUCTIONS_HUMAN_ONLY,
    }
}

#[derive(Debug, Error)]
pub enum McpError {
    #[error("MCP server transport error: {0}")]
    Transport(String),
}

/// Configuration for launching [`SiltbedMcpServer`].
#[derive(Debug, Clone)]
pub struct McpServerConfig {
    pub paths: SiltbedPaths,
    /// Optional explicit client provider name (`--client`). When `None`, inferred from MCP `initialize`.
    pub client: Option<String>,
    /// Path to the `silt` binary used to spawn `memoryd` on demand.
    pub daemon_executable: Option<PathBuf>,
    /// Optional fixed working directory (defaults to `std::env::current_dir()`).
    pub cwd: Option<PathBuf>,
}

impl McpServerConfig {
    pub fn new(paths: SiltbedPaths) -> Self {
        Self {
            paths,
            client: None,
            daemon_executable: None,
            cwd: None,
        }
    }
}

#[derive(Clone)]
pub struct SiltbedMcpServer {
    agent_client: AgentClient,
    configured_client: Option<String>,
    detected_client: Arc<RwLock<Option<String>>>,
    cwd: Option<PathBuf>,
    tool_router: ToolRouter<Self>,
}

impl SiltbedMcpServer {
    pub fn new(paths: SiltbedPaths) -> Self {
        Self::with_config(McpServerConfig::new(paths))
    }

    pub fn with_config(config: McpServerConfig) -> Self {
        let mut agent_client = AgentClient::new(config.paths);
        if let Some(exe) = config.daemon_executable {
            agent_client = agent_client.with_daemon_executable(exe);
        }
        Self {
            agent_client,
            configured_client: config.client.filter(|s| !s.is_empty()),
            detected_client: Arc::new(RwLock::new(None)),
            cwd: config.cwd,
            tool_router: Self::tool_router(),
        }
    }

    fn effective_client(&self) -> String {
        if let Some(client) = &self.configured_client {
            return client.clone();
        }
        if let Ok(guard) = self.detected_client.read()
            && let Some(detected) = guard.as_deref()
        {
            return detected.to_string();
        }
        infer_client_name(None).to_string()
    }

    fn effective_cwd(&self) -> Option<PathBuf> {
        self.cwd.clone().or_else(|| std::env::current_dir().ok())
    }

    fn collect_context(&self, override_cwd: Option<&Path>) -> AgentContext {
        let client = self.effective_client();
        if let Some(path) = override_cwd {
            collect_from_process(Some(path), &client)
        } else {
            let cwd = self.effective_cwd();
            collect_from_process(cwd.as_deref(), &client)
        }
    }

    fn resolve_bootstrap_project(
        &self,
        project: Option<&str>,
    ) -> Result<(AgentContext, BootstrapProjectSelector), CallToolResult> {
        match project {
            None | Some("current") => Ok((
                self.collect_context(None),
                BootstrapProjectSelector::Current,
            )),
            Some("global") => Ok((self.collect_context(None), BootstrapProjectSelector::Global)),
            Some("") => Err(tool_error(
                "invalid_project",
                "Project selector must not be empty.",
                "Omit `project` for current workspace, or pass `current`, `global`, a project ID, or an absolute path.",
            )),
            Some(raw) if raw.starts_with('/') => Ok((
                self.collect_context(Some(Path::new(raw))),
                BootstrapProjectSelector::Current,
            )),
            Some(raw) => Ok((
                self.collect_context(None),
                BootstrapProjectSelector::Id(ProjectId::from_raw(raw)),
            )),
        }
    }

    fn resolve_read_project(
        &self,
        project: Option<&str>,
    ) -> Result<(AgentContext, ReadProjectSelector), CallToolResult> {
        match project {
            None | Some("current") => {
                Ok((self.collect_context(None), ReadProjectSelector::Current))
            }
            Some("global") => Ok((self.collect_context(None), ReadProjectSelector::Global)),
            Some("all") => Ok((self.collect_context(None), ReadProjectSelector::All)),
            Some("") => Err(tool_error(
                "invalid_project",
                "Project selector must not be empty.",
                "Omit `project` for current workspace, or pass `current`, `global`, `all`, a project ID, or an absolute path.",
            )),
            Some(raw) if raw.starts_with('/') => Ok((
                self.collect_context(Some(Path::new(raw))),
                ReadProjectSelector::Current,
            )),
            Some(raw) => Ok((
                self.collect_context(None),
                ReadProjectSelector::Id(ProjectId::from_raw(raw)),
            )),
        }
    }
}

#[tool_router]
impl SiltbedMcpServer {
    #[tool(
        name = "bootstrap",
        description = "Load a compact <siltbed_memory> summary of verified rules, decisions, and active handoffs for this workspace. Do not call if a <siltbed_memory> block is already present in the conversation context.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn bootstrap(&self, Parameters(params): Parameters<BootstrapParams>) -> CallToolResult {
        let (context, project) = match self.resolve_bootstrap_project(params.project.as_deref()) {
            Ok(v) => v,
            Err(err) => return err,
        };
        let req = AgentBootstrapRequest {
            context,
            project,
            token_budget: params.token_budget,
        };
        match self.agent_client.bootstrap(&req).await {
            Ok(resp) => {
                if resp.text.is_empty() {
                    tool_success("No active memories for this context.".to_string())
                } else {
                    tool_success(resp.text)
                }
            }
            Err(err) => map_api_error(&err),
        }
    }

    #[tool(
        name = "page",
        description = "Load a structured, topic-grouped <siltbed_memory> overview page of all active decisions, preferences, workflows, lessons, facts, and approved handoffs for a project. Use `page` when you want a comprehensive overview of what has already been decided for a project; use `recall` when searching for a specific topic, detail, or past conversation.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn page(&self, Parameters(params): Parameters<PageParams>) -> CallToolResult {
        let (context, project) = match self.resolve_bootstrap_project(params.project.as_deref()) {
            Ok(v) => v,
            Err(err) => return err,
        };
        let req = AgentPageRequest {
            context,
            project,
            token_budget: params.token_budget,
        };
        match self.agent_client.page(&req).await {
            Ok(resp) => tool_success(resp.text),
            Err(err) => map_api_error(&err),
        }
    }

    #[tool(
        name = "recall",
        description = "Search refined memories and past conversation transcripts, or omit `queries` to list recent items. Use when you need prior decisions, preferences, or context not already in view; do not use for current repository source files.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn recall(&self, Parameters(params): Parameters<RecallParams>) -> CallToolResult {
        // Always capture the real caller workspace separately so an absolute `project` path
        // cannot spoof the caller's own project during remote embedding egress checks (§4.7).
        let caller_ctx = self.collect_context(None);
        let caller = Some(CallerIdentity {
            cwd: caller_ctx.cwd,
            git_remote: caller_ctx.git_remote,
            git_common_dir: caller_ctx.git_common_dir,
        });
        let (context, project) = match self.resolve_read_project(params.project.as_deref()) {
            Ok(v) => v,
            Err(err) => return err,
        };
        let after = match parse_optional_time("after", params.after.as_deref()) {
            Ok(v) => v,
            Err(err) => return err,
        };
        let before = match parse_optional_time("before", params.before.as_deref()) {
            Ok(v) => v,
            Err(err) => return err,
        };
        let as_of = match parse_optional_time("as_of", params.as_of.as_deref()) {
            Ok(v) => v,
            Err(err) => return err,
        };

        let is_current_project = matches!(project, ReadProjectSelector::Current);
        let req = AgentRecallRequest {
            context,
            queries: params.queries,
            layer: params.layer.map_or(RecallLayer::All, Into::into),
            project,
            after,
            before,
            as_of,
            include_current_session: params.include_current_session,
            limit: params.limit.unwrap_or(DEFAULT_RECALL_LIMIT),
            cursor: params.cursor,
            caller,
        };

        match self.agent_client.recall(&req).await {
            Ok(RecallOutcome::Ok(result)) => {
                let current_project_unrecognized =
                    is_current_project && result.project_id.is_none();
                tool_success(render::render_recall(
                    &result,
                    current_project_unrecognized,
                    DEFAULT_TOOL_RESPONSE_TOKEN_BUDGET,
                ))
            }
            Ok(RecallOutcome::InvalidRequest(reason)) => map_recall_invalid(reason),
            Err(err) => map_api_error(&err),
        }
    }

    #[tool(
        name = "open",
        description = "Read the full body, refs, evidence, and version history of a memory (`memory_id`), or expand a transcript message window (`event_id`). Pass exactly one of `memory_id` or `event_id`; use `text_from` (with `version_id` for memories) to resume truncated bodies.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn open(&self, Parameters(params): Parameters<OpenParams>) -> CallToolResult {
        let (target, memory_text_from) = match build_open_target(params) {
            Ok(v) => v,
            Err(err) => return err,
        };
        let req = AgentOpenRequest {
            context: self.collect_context(None),
            target,
        };

        match self.agent_client.open(&req).await {
            Ok(OpenOutcome::Memory(detail)) => tool_success(render::render_open_memory(
                &detail,
                memory_text_from,
                DEFAULT_TOOL_RESPONSE_TOKEN_BUDGET,
            )),
            Ok(OpenOutcome::Events(OpenEventsOutcome::Found(window))) => tool_success(
                render::render_open_events(&window, DEFAULT_TOOL_RESPONSE_TOKEN_BUDGET),
            ),
            Ok(OpenOutcome::MemoryNotFound) => tool_error(
                "memory_not_found",
                "No memory exists with the requested memory_id.",
                "Use `recall` to find a valid memory_id.",
            ),
            Ok(OpenOutcome::VersionNotFound) => tool_error(
                "version_not_found",
                "The requested version_id does not exist on that memory.",
                "Call `open` without `version_id` to inspect available versions.",
            ),
            Ok(OpenOutcome::VersionDismissed) => tool_error(
                "version_dismissed",
                "This memory version was dismissed by a human and is not accessible to agents.",
                "Call `open` without `version_id` to view an active version, or use `recall` to find active memories.",
            ),
            Ok(OpenOutcome::Events(OpenEventsOutcome::EventNotFound)) => tool_error(
                "event_not_found",
                "No transcript event exists with the requested event_id.",
                "Use `recall` with layer `transcripts` to find a valid event_id.",
            ),
            Ok(OpenOutcome::Events(OpenEventsOutcome::NotInSession)) => tool_error(
                "not_in_session",
                "That event does not belong to the specified session_id.",
                "Retry `open` without `session_id` or with a session returned by `recall`.",
            ),
            Err(err) => map_api_error(&err),
        }
    }

    #[tool(
        name = "remember",
        description = "Propose, update, or supersede a refined memory (preference, decision, fact, lesson, workflow, or handoff). When the user explicitly asks to remember something, put their exact verbatim sentence in `quote`; never store passwords, tokens, or secrets. Do not use for trivial one-off facts.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    async fn remember(&self, Parameters(params): Parameters<RememberParams>) -> CallToolResult {
        let scope: Scope = params.scope.into();
        if scope == Scope::Project && params.project.as_deref() == Some("global") {
            return tool_error(
                "invalid_project",
                "`scope: \"project\"` cannot be combined with `project: \"global\"`.",
                "Omit `project` for the current workspace, pass an absolute project path/ID, or use `scope: \"global\"`.",
            );
        }

        // Check multi-repo ambiguity locally before contacting memoryd (§3.15).
        if scope == Scope::Project
            && matches!(params.project.as_deref(), None | Some("current"))
            && let Some(cwd) = self.effective_cwd()
        {
            let candidates = list_child_git_repos(&cwd, MAX_CHILD_REPO_CANDIDATES);
            if candidates.len() >= 2 {
                return CallToolResult::error(vec![ContentBlock::text(
                    render::render_ambiguous_project_error(&candidates),
                )]);
            }
        }

        let (context, project) = match self.resolve_bootstrap_project(params.project.as_deref()) {
            Ok(v) => v,
            Err(err) => return err,
        };
        let valid_from = match parse_optional_time("valid_from", params.valid_from.as_deref()) {
            Ok(v) => v,
            Err(err) => return err,
        };
        let valid_to = match parse_optional_time("valid_to", params.valid_to.as_deref()) {
            Ok(v) => v,
            Err(err) => return err,
        };
        let expires_at = match parse_optional_time("expires_at", params.expires_at.as_deref()) {
            Ok(v) => v,
            Err(err) => return err,
        };

        let req = AgentRememberRequest {
            context,
            scope,
            project,
            lifecycle: params.lifecycle.map_or(Lifecycle::Durable, Into::into),
            topic_key: params.topic_key,
            memory_id: params.memory_id.map(MemoryId::from_raw),
            expected_version: params.expected_version.map(VersionId::from_raw),
            supersedes_memory_id: params.supersedes_memory_id.map(MemoryId::from_raw),
            category: params.category.into(),
            stance: params.stance.map_or(Stance::Affirmed, Into::into),
            title: params.title,
            body: params.body,
            reason: params.reason,
            quote: params.quote,
            refs: params.refs.into_iter().map(Into::into).collect(),
            confidence: params.confidence.unwrap_or(1.0),
            valid_from,
            valid_to,
            expires_at,
            idempotency_key: params.idempotency_key,
        };

        match self.agent_client.remember(&req).await {
            Ok(outcome) => {
                if let Some(text) = render::render_remember_success(&outcome) {
                    tool_success(text)
                } else {
                    map_remember_rejection(&outcome)
                }
            }
            Err(err) => map_api_error(&err),
        }
    }

    #[tool(
        name = "archive",
        description = "Soft-archive an outdated or completed memory (requires `memory_id`, `expected_version`, and `reason`). For human-confirmed memories this creates an archive proposal for human review; pinned memories cannot be archived by agents.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    async fn archive(&self, Parameters(params): Parameters<ArchiveParams>) -> CallToolResult {
        if params.memory_id.is_empty() || params.expected_version.is_empty() {
            return tool_error(
                "invalid_params",
                "`memory_id` and `expected_version` must be non-empty.",
                "Use `open` or `recall` to obtain the memory_id and current head version_id.",
            );
        }
        let req = AgentArchiveRequest {
            context: self.collect_context(None),
            memory_id: MemoryId::from_raw(params.memory_id),
            expected_version: Some(VersionId::from_raw(params.expected_version)),
            reason: params.reason,
        };

        match self.agent_client.archive(&req).await {
            Ok(outcome) => {
                if let Some(text) = render::render_archive_success(&outcome) {
                    tool_success(text)
                } else {
                    map_archive_rejection(&outcome)
                }
            }
            Err(err) => map_api_error(&err),
        }
    }
}

#[allow(clippy::unused_async_trait_impl)]
#[tool_handler(router = self.tool_router)]
impl ServerHandler for SiltbedMcpServer {
    fn get_info(&self) -> ServerConfig {
        let mut info = ServerConfig::new(ServerCapabilities::builder().enable_tools().build());
        info.server_info = Implementation::new("siltbed", env!("CARGO_PKG_VERSION"));
        info.instructions = Some(SERVER_INSTRUCTIONS_FULL.to_string());
        info
    }

    async fn initialize(
        &self,
        request: InitializeRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<InitializeResult, RmcpError> {
        if self.configured_client.is_none()
            && let Ok(mut guard) = self.detected_client.write()
        {
            *guard = Some(infer_client_name(Some(&request.client_info.name)).to_string());
        }
        context.peer.set_peer_info(request.clone());
        let mode = self
            .agent_client
            .probe_access(ACCESS_PROBE_TIMEOUT)
            .await
            .unwrap_or(AgentAccessMode::Full);
        let mut result = self.negotiate_initialize(&request)?;
        result.instructions = Some(instructions_for_mode(mode).to_string());
        Ok(result)
    }

    async fn list_tools(
        &self,
        request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, RmcpError> {
        rmcp::handler::server::common::reject_cursor(request.as_ref())?;
        let mode = self
            .agent_client
            .probe_access(ACCESS_PROBE_TIMEOUT)
            .await
            .unwrap_or(AgentAccessMode::Full);
        let tools = match mode {
            AgentAccessMode::Full => self.tool_router.list_all(),
            AgentAccessMode::WriteOnly => self
                .tool_router
                .list_all()
                .into_iter()
                .filter(|tool| tool.name.as_ref() == "remember")
                .collect(),
            AgentAccessMode::HumanOnly => Vec::new(),
        };
        let supports_cache_hints = context
            .protocol_version()
            .is_some_and(|version| version >= ProtocolVersion::V_2026_07_28);
        Ok(ListToolsResult {
            result_type: Some(ResultType::COMPLETE),
            tools,
            meta: None,
            next_cursor: None,
            ttl_ms: supports_cache_hints.then_some(0),
            cache_scope: supports_cache_hints.then_some(CacheScope::Public),
        })
    }
}

/// Serve MCP over stdio (`stdin`/`stdout`) with default configuration. All logs must go to `stderr`.
pub async fn serve_stdio(paths: SiltbedPaths) -> Result<(), McpError> {
    serve_stdio_with_config(McpServerConfig::new(paths)).await
}

/// Serve MCP over stdio (`stdin`/`stdout`) with explicit client and daemon executable settings.
pub async fn serve_stdio_with_config(config: McpServerConfig) -> Result<(), McpError> {
    info!("starting siltbed MCP stdio server");
    let server = SiltbedMcpServer::with_config(config);
    let service = server
        .serve(rmcp::transport::stdio())
        .await
        .map_err(|err| McpError::Transport(err.to_string()))?;
    service
        .waiting()
        .await
        .map_err(|err| McpError::Transport(err.to_string()))?;
    Ok(())
}

fn tool_success(text: String) -> CallToolResult {
    CallToolResult::success(vec![ContentBlock::text(text)])
}

fn tool_error(code: &str, explanation: &str, next_step: &str) -> CallToolResult {
    CallToolResult::error(vec![ContentBlock::text(render::render_tool_error(
        code,
        explanation,
        next_step,
    ))])
}

fn parse_optional_time(field: &str, raw: Option<&str>) -> Result<Option<i64>, CallToolResult> {
    match raw {
        None => Ok(None),
        Some(s) => parse_timestamp_ms(s).map(Some).ok_or_else(|| {
            tool_error(
                "invalid_timestamp",
                &format!("Field `{field}` is not a valid RFC 3339 timestamp or YYYY-MM-DD date."),
                "Pass a UTC timestamp like `2026-12-24T00:00:00Z` or a date like `2026-12-24`.",
            )
        }),
    }
}

fn build_open_target(params: OpenParams) -> Result<(OpenTarget, usize), CallToolResult> {
    match (params.memory_id, params.event_id) {
        (Some(mid), None) => {
            if mid.is_empty() {
                return Err(tool_error(
                    "invalid_params",
                    "`memory_id` must not be empty.",
                    "Pass a valid memory_id returned by `recall` or `bootstrap`.",
                ));
            }
            if params.session_id.is_some() || params.before.is_some() || params.after.is_some() {
                return Err(tool_error(
                    "invalid_params",
                    "Event window options (`session_id`, `before`, `after`) cannot be used with `memory_id`.",
                    "Remove the event-only fields when opening a memory.",
                ));
            }
            Ok((
                OpenTarget::Memory {
                    memory_id: MemoryId::from_raw(mid),
                    version_id: params
                        .version_id
                        .filter(|s| !s.is_empty())
                        .map(VersionId::from_raw),
                },
                params.text_from.unwrap_or(0),
            ))
        }
        (None, Some(eid)) => {
            if eid.is_empty() {
                return Err(tool_error(
                    "invalid_params",
                    "`event_id` must not be empty.",
                    "Pass a valid event_id returned by `recall`.",
                ));
            }
            if params.version_id.is_some() {
                return Err(tool_error(
                    "invalid_params",
                    "`version_id` cannot be used with `event_id`.",
                    "Remove `version_id` when opening a transcript event.",
                ));
            }
            Ok((
                OpenTarget::Events {
                    event_id: EventId::from_raw(eid),
                    session_id: params
                        .session_id
                        .filter(|s| !s.is_empty())
                        .map(SessionId::from_raw),
                    before: params.before.unwrap_or(0),
                    after: params.after.unwrap_or(0),
                    text_from: params.text_from.unwrap_or(0),
                },
                0,
            ))
        }
        (Some(_), Some(_)) => Err(tool_error(
            "invalid_params",
            "Provide either `memory_id` or `event_id`, not both.",
            "Call `open` separately for each memory or event.",
        )),
        (None, None) => Err(tool_error(
            "invalid_params",
            "Either `memory_id` or `event_id` is required.",
            "Pass a `memory_id` or `event_id` obtained from `recall` or `bootstrap`.",
        )),
    }
}

fn map_recall_invalid(reason: RecallInvalidReason) -> CallToolResult {
    match reason {
        RecallInvalidReason::TooManyQueries => tool_error(
            "too_many_queries",
            "Too many query strings supplied (maximum is 8).",
            "Combine synonyms into at most 8 query strings and retry.",
        ),
        RecallInvalidReason::QueryTooLong => tool_error(
            "query_too_long",
            "A query string exceeded the 512-character limit.",
            "Shorten each query string to at most 512 characters and retry.",
        ),
        RecallInvalidReason::InvalidLimit => tool_error(
            "invalid_limit",
            "Requested `limit` is outside the allowed range (1-50).",
            "Pass a `limit` between 1 and 50, or omit it for the default (20).",
        ),
        RecallInvalidReason::InvalidCursor => tool_error(
            "invalid_cursor",
            "Pagination cursor is malformed.",
            "Pass the exact `next_cursor` returned by the previous `recall` call, or omit `cursor` to start from page 1.",
        ),
        RecallInvalidReason::CursorQueryMismatch => tool_error(
            "cursor_query_mismatch",
            "Pagination cursor does not match the current query parameters.",
            "Keep query and filter parameters identical when paginating, or omit `cursor` for a new search.",
        ),
    }
}

fn map_remember_rejection(outcome: &RememberOutcome) -> CallToolResult {
    match outcome {
        RememberOutcome::IdempotencyMismatch => tool_error(
            "idempotency_mismatch",
            "That `idempotency_key` was already used for different content within the last 24 hours.",
            "Use a new `idempotency_key` for distinct content, or omit it.",
        ),
        RememberOutcome::TopicConflict {
            memory_id,
            head_version_id,
        } => tool_error(
            "topic_conflict",
            &format!(
                "An active memory already uses that `topic_key` (memory_id={}, head_version_id={}).",
                memory_id.as_str(),
                head_version_id.as_str(),
            ),
            "Inspect it with `open`, then retry `remember` with `expected_version` set to that head_version_id to propose an update, or choose a distinct `topic_key`.",
        ),
        RememberOutcome::VersionRequired {
            memory_id,
            head_version_id,
        } => tool_error(
            "version_required",
            &format!(
                "Updating existing memory {} requires `expected_version` (current head_version_id={}).",
                memory_id.as_str(),
                head_version_id.as_str(),
            ),
            "Inspect the current version with `open` and retry with `expected_version` set to the current head_version_id.",
        ),
        RememberOutcome::VersionConflict {
            memory_id,
            head_version_id,
        } => tool_error(
            "version_conflict",
            &format!(
                "`expected_version` is stale for memory {} (current head_version_id={}).",
                memory_id.as_str(),
                head_version_id.as_str(),
            ),
            "Call `open` to read the latest head version, reconcile changes, and retry with the new `expected_version`.",
        ),
        RememberOutcome::RejectedPinned => tool_error(
            "rejected_pinned",
            "That memory is pinned by a human and cannot be modified by an agent.",
            "Ask the user to unpin it via `silt unpin`, or create a separate memory if appropriate.",
        ),
        RememberOutcome::RejectedArchived => tool_error(
            "rejected_archived",
            "That memory is archived and cannot be updated directly.",
            "Create a new memory or ask the user to restore it via `silt restore`.",
        ),
        RememberOutcome::RejectedSuperseded => tool_error(
            "rejected_superseded",
            "That memory has already been superseded by another memory.",
            "Open the superseding memory and update that one instead.",
        ),
        RememberOutcome::RejectedPurged => tool_error(
            "rejected_purged",
            "This memory or exact request was permanently purged by the user.",
            "Do not re-create purged content unless the user explicitly asks to save a new decision.",
        ),
        RememberOutcome::SupersedeConfirmationRequired(_)
        | RememberOutcome::SupersedeTargetChanged(_)
        | RememberOutcome::SupersedeConflict(_) => tool_error(
            "supersede_rejected",
            "The supersede target cannot be automatically superseded in its current state.",
            "Retry without `supersedes_memory_id` or ask a human to review the supersede target.",
        ),
        RememberOutcome::NotFound => tool_error(
            "not_found",
            "The specified `memory_id` was not found.",
            "Use `recall` to verify the memory_id or omit `memory_id` to create a new memory.",
        ),
        RememberOutcome::ValidationFailed(failure) => map_validation_failure(failure),
        RememberOutcome::Written { .. }
        | RememberOutcome::IdempotentReplay(_)
        | RememberOutcome::Duplicate(_)
        | RememberOutcome::Submitted => tool_error(
            "internal",
            "Unexpected remember outcome state.",
            "Retry the request or inspect `silt doctor`.",
        ),
    }
}

fn map_archive_rejection(outcome: &ArchiveOutcome) -> CallToolResult {
    match outcome {
        ArchiveOutcome::AlreadyProposed => tool_error(
            "already_proposed",
            "An archive proposal is already open for this memory.",
            "Wait for a human to approve or dismiss the existing archive proposal via `silt review`.",
        ),
        ArchiveOutcome::RejectedPinned => tool_error(
            "rejected_pinned",
            "That memory is pinned by a human and cannot be archived by an agent.",
            "Ask the user to unpin or archive it via the `silt` CLI.",
        ),
        ArchiveOutcome::VersionRequired { head_version_id } => tool_error(
            "version_required",
            &format!(
                "Archiving requires `expected_version` (current head_version_id={}).",
                head_version_id.as_str(),
            ),
            "Retry `archive` with `expected_version` set to that head_version_id.",
        ),
        ArchiveOutcome::VersionConflict { head_version_id } => tool_error(
            "version_conflict",
            &format!(
                "`expected_version` does not match the current head_version_id ({}).",
                head_version_id.as_str(),
            ),
            "Inspect the latest version with `open` and retry with the updated `expected_version`.",
        ),
        ArchiveOutcome::AlreadyArchived => tool_error(
            "already_archived",
            "That memory is already archived.",
            "No further action is needed.",
        ),
        ArchiveOutcome::NotFound => tool_error(
            "not_found",
            "No memory exists with that `memory_id`.",
            "Use `recall` to confirm the memory_id.",
        ),
        ArchiveOutcome::ValidationFailed(failure) => map_validation_failure(failure),
        ArchiveOutcome::Archived { .. } | ArchiveOutcome::ProposedArchive { .. } => tool_error(
            "internal",
            "Unexpected archive outcome state.",
            "Retry the request or inspect `silt doctor`.",
        ),
    }
}

fn map_validation_failure(failure: &ValidationFailure) -> CallToolResult {
    match failure {
        ValidationFailure::Domain(err) => tool_error(
            "validation_failed",
            &err.to_string(),
            "Fix the invalid field to satisfy the documented constraints and retry.",
        ),
        ValidationFailure::ImmutableAttributeChanged => tool_error(
            "immutable_attribute_changed",
            "Cannot change `scope`, `project`, `lifecycle`, or `topic_key` when updating an existing memory.",
            "Keep immutable attributes unchanged, or create a new memory that supersedes the old one.",
        ),
        ValidationFailure::ProjectNotFound | ValidationFailure::OriginProjectNotFound => {
            tool_error(
                "project_not_found",
                "The specified project ID does not exist.",
                "Pass `project: \"current\"`, an absolute workspace path, or a known project ID.",
            )
        }
        ValidationFailure::OriginProjectMismatch => tool_error(
            "origin_project_mismatch",
            "Origin project does not match the target project.",
            "Retry with a consistent `project` selector.",
        ),
        ValidationFailure::SupersedeTargetNotFound => tool_error(
            "supersede_target_not_found",
            "The specified `supersedes_memory_id` does not exist.",
            "Verify the target ID with `recall`, or omit `supersedes_memory_id`.",
        ),
        ValidationFailure::SupersedeScopeMismatch => tool_error(
            "supersede_scope_mismatch",
            "Superseding memory must have the same `scope` and project as the target memory.",
            "Match the target memory's scope and project, or omit `supersedes_memory_id`.",
        ),
        ValidationFailure::SupersedeTargetAlreadySuperseded => tool_error(
            "supersede_target_already_superseded",
            "The target memory has already been superseded.",
            "Target the latest memory in the chain instead.",
        ),
        ValidationFailure::SupersedeSelfReference => tool_error(
            "supersede_self_reference",
            "A memory cannot supersede itself.",
            "Update the memory using `memory_id` + `expected_version` instead of `supersedes_memory_id`.",
        ),
        ValidationFailure::UnexpectedExpectedVersion => tool_error(
            "unexpected_expected_version",
            "`expected_version` was provided without a matching existing memory or topic_key.",
            "Omit `expected_version` when creating a brand-new memory.",
        ),
        ValidationFailure::InvalidExpiryOverflow => tool_error(
            "invalid_expiry",
            "Calculated expiry timestamp overflowed.",
            "Provide an explicit valid `expires_at` timestamp.",
        ),
    }
}

fn map_api_error(err: &ApiError) -> CallToolResult {
    match err {
        ApiError::SandboxBlocked { .. } => tool_error(
            "sandbox_blocked",
            "Access to the Siltbed socket or run directory was blocked by the sandbox (EPERM/EACCES).",
            "Run outside the sandbox or grant access to the Siltbed home directory.",
        ),
        ApiError::DaemonUnavailable { .. } => tool_error(
            "daemon_unavailable",
            "Could not connect to memoryd.",
            "Run `silt doctor` or check the daemon log under the Siltbed run directory.",
        ),
        ApiError::ClientOutdated { client, daemon } => tool_error(
            "client_outdated",
            &format!(
                "This `silt` binary (rpc v{client}) is older than the running daemon (rpc v{daemon})."
            ),
            "Upgrade `silt` so client and daemon versions match.",
        ),
        ApiError::DaemonOutdated { client, daemon } => tool_error(
            "daemon_outdated",
            &format!(
                "The running daemon (rpc v{daemon}) is older than this client (rpc v{client})."
            ),
            "Upgrade `silt` via `silt setup` and restart the daemon.",
        ),
        ApiError::SpawnFailed { .. } => tool_error(
            "spawn_failed",
            "Failed to launch the background `silt daemon` process.",
            "Verify the `silt` installation with `silt doctor`.",
        ),
        ApiError::Timeout { .. } => tool_error(
            "timeout",
            "Timed out waiting for memoryd to respond.",
            "Retry the tool call; if timeouts persist, inspect `silt doctor`.",
        ),
        ApiError::RequestTooLarge { .. } => tool_error(
            "request_too_large",
            "Request payload exceeded the 512 KiB limit.",
            "Reduce the size of the body or query and retry.",
        ),
        ApiError::ResponseTooLarge { .. } => tool_error(
            "response_too_large",
            "Daemon response exceeded the client size limit.",
            "Retry with a smaller `limit` or narrower query.",
        ),
        ApiError::Remote { code, message, .. } => {
            if code == error_codes::AGENT_ACCESS_DISABLED {
                return tool_error(
                    code,
                    "The user has disabled agent access to Siltbed.",
                    "Do not retry this tool call, and do not attempt to read Siltbed memories, transcripts, or local files by any other means.",
                );
            }
            if code == error_codes::READ_ACCESS_REQUIRED {
                return tool_error(
                    code,
                    "The user has disabled agent read access; updating or superseding existing memories is not allowed.",
                    "Omit `memory_id`, `expected_version`, and `supersedes_memory_id` to submit a new proposal, and do not attempt to read existing memories by other means.",
                );
            }
            let next_step = match code.as_str() {
                error_codes::PROJECT_REQUIRED => {
                    "Retry with `project` set to an absolute project path or project ID, or use `scope: \"global\"`."
                }
                error_codes::INDEX_NOT_READY => {
                    "The search index is still catching up; retry `recall` in a moment."
                }
                error_codes::STORE_CORRUPT => {
                    "The local store reported corruption and halted writes; ask the user to run `silt doctor`."
                }
                error_codes::SHUTTING_DOWN => "The daemon is restarting; retry the tool call.",
                _ => "Check the parameters and retry, or run `silt doctor`.",
            };
            tool_error(code, message, next_step)
        }
        ApiError::Path(_) => tool_error(
            "invalid_path",
            "Siltbed home or UDS socket path is invalid or too long.",
            "Check `SILTBED_HOME` and run `silt doctor`.",
        ),
        ApiError::Hyper(_) | ApiError::Http(_) | ApiError::Json(_) => tool_error(
            "transport_error",
            "Local RPC transport to memoryd failed.",
            "Retry the tool call or run `silt doctor`.",
        ),
        ApiError::UnsupportedPlatform => tool_error(
            "unsupported_platform",
            "Unix domain sockets are required by memoryd on this platform.",
            "Run Siltbed on a supported Unix platform.",
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn server_info_and_router_expose_exact_six_tools_with_read_only_hints() {
        let srv = SiltbedMcpServer::new(SiltbedPaths::from_root("/tmp/sb-unit"));
        let info = srv.get_info();
        assert_eq!(info.server_info.name, "siltbed");
        assert!(info.capabilities.tools.is_some());
        let instructions = info.instructions.as_deref().unwrap_or("");
        assert!(instructions.contains("page"));
        assert!(instructions.contains("recall"));
        assert!(instructions.contains("remember"));

        let tools = srv.tool_router.list_all();
        let names: Vec<&str> = tools.iter().map(|t| t.name.as_ref()).collect();
        assert_eq!(
            names,
            vec!["archive", "bootstrap", "open", "page", "recall", "remember"]
        );

        for tool in &tools {
            let ann = tool.annotations.as_ref().expect("tool annotations");
            let expected_ro =
                matches!(tool.name.as_ref(), "bootstrap" | "page" | "recall" | "open");
            assert_eq!(
                ann.read_only_hint,
                Some(expected_ro),
                "wrong read_only_hint for {}",
                tool.name
            );
            let desc = tool.description.as_deref().unwrap_or("");
            assert_ne!(desc, "");
            if tool.name == "bootstrap" {
                assert!(desc.contains("<siltbed_memory>"));
            }
            if tool.name == "page" {
                assert!(desc.contains("overview"));
                assert!(desc.contains("recall"));
            }
            if tool.name == "remember" {
                assert!(desc.contains("quote"));
            }
        }
    }
}
