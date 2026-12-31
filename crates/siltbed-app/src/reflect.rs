//! Background Reflection (R2) operations on [`SiltbedApp`] (`docs/REFLECT_PLAN.md` §11.2, §11.5).
//!
//! Security & freshness invariants:
//! - Every mutating or critical operation follows the two-phase freshness protocol: read live
//!   state -> compare against UI's observed `engine_id` / `consent_revision` -> verify presence
//!   (without holding `settings_lock`) -> acquire `settings_lock` -> re-read & re-compare ->
//!   execute by consuming an unforgeable compile-time permit.
//! - Content-bearing reads (`reflect_consent_preview`) go through `guarded_content_read`.
//! - `revoke_reflect_consent` is `Tighten`, never runs `silt` first, and works even while a
//!   hard delete is running or when `silt` is broken/outdated.
//! - `test_reflect_engine` is single-instance, 200s bounded, cancellable, and kills its full
//!   process group on cancel, timeout, window close, or exit.

use std::collections::HashSet;
use std::sync::Arc;

use siltbed_core::api::human::{
    HumanReflectConsentSetRequest, HumanReflectConsentSetSource, HumanReflectPreviewRequest,
    HumanReflectRequest, ReflectStatus,
};
use siltbed_core::ids::ProjectId;
use siltbed_core::model::SourceProvider;
use siltbed_core::reflect::REFLECT_DEFAULT_MODEL;

use crate::app::SiltbedApp;
use crate::d3_types::DaemonReloadStateView;
use crate::error::AppError;
use crate::gate::{PromptAction, PromptSpec, ReflectConsentPromptSource};
use crate::reflect_types::{
    AssignReflectSourceInput, GrantReflectConsentInput, ReflectActionResultView,
    ReflectConsentPreviewInput, ReflectConsentPreviewView, ReflectConsentRevokeResultView,
    ReflectConsentView, ReflectEnginesView, ReflectLocalAgentKindView, ReflectRunResultView,
    ReflectSaveApiResultView, ReflectSetAgentResultView, ReflectSourceProviderView,
    ReflectStatusView, ReflectTestResultView, ReflectTestStatusView, SaveReflectApiInput,
    SetReflectAgentInput, TestReflectEngineInput,
};
use crate::silt_runner::{
    AddReflectApiParams, RawReflectEnginesResult, parse_base_url_origin, parse_daemon_reload_state,
};

impl SiltbedApp {
    // -----------------------------------------------------------------------
    // Non-content metadata reads (usable even while `require_terminal` masks content, §11.2)
    // -----------------------------------------------------------------------

    /// Read live background reflection status, counts, approval rate, and per-source pause
    /// reasons (`POST /v1/human/reflect`, empty preview; contains no project names or content).
    pub async fn reflect_status(&self) -> Result<ReflectStatusView, AppError> {
        let status = self.transport.read_reflect_status().await?;
        Ok(status.into())
    }

    /// Read `[reflect]` configuration, detected local agents, and configured API engines
    /// (`silt reflect engines --json`; read-only, never spawns agents or connects to network).
    pub async fn reflect_engines(&self) -> Result<ReflectEnginesView, AppError> {
        let raw = self.runner.reflect_engines().await?;
        raw.into_view()
    }

    /// Poll whether a sample reflection engine test is currently running (in-memory, zero I/O).
    pub fn reflect_test_status(&self) -> ReflectTestStatusView {
        self.runner.reflect_test_status()
    }

    // -----------------------------------------------------------------------
    // Content-guarded read carrying project names (`guarded_content_read`, §11.2)
    // -----------------------------------------------------------------------

    /// Compute authoritative consent preview (resolved project names, session/char counts,
    /// additional-party warnings, and loopback-only flag; gated by `require_terminal`).
    pub async fn reflect_consent_preview(
        &self,
        input: ReflectConsentPreviewInput,
    ) -> Result<ReflectConsentPreviewView, AppError> {
        let project_ids = dedupe_non_empty_project_ids(&input.project_ids)?;
        let sources = match input.sources {
            None => None,
            Some(raw) => Some(dedupe_sources(&raw)?),
        };
        let include_backlog = input.include_backlog;
        let runner = Arc::clone(&self.runner);

        self.guarded_content_read(|transport, permit| async move {
            let req = HumanReflectRequest {
                preview: Some(HumanReflectPreviewRequest {
                    sources,
                    project_ids: Some(project_ids),
                    cwd: None,
                    git_remote: None,
                    git_common_dir: None,
                    include_backlog,
                }),
            };
            let resp = transport.read_reflect_preview(&permit, &req).await?;
            let Some(preview) = resp.preview else {
                return Err(AppError::new(
                    crate::error::AppErrorKind::DaemonError,
                    "守护进程未返回后台整理同意预览。",
                ));
            };
            let all_loopback = compute_all_loopback(&runner, &preview).await;
            let view = ReflectConsentPreviewView::from_wire(
                preview,
                resp.status.consent_revision,
                all_loopback,
            );
            Ok((view, permit))
        })
        .await
    }

    // -----------------------------------------------------------------------
    // Config & source assignment mutations (`Mutate` / `Critical`, §11.2)
    // -----------------------------------------------------------------------

    /// Assign one conversation source to a configured engine or `None` ("不整理") (`Mutate`, §11.2).
    pub async fn assign_reflect_source(
        &self,
        input: AssignReflectSourceInput,
    ) -> Result<ReflectActionResultView, AppError> {
        self.ensure_no_purge_in_progress()?;
        if let Some(ref target) = input.engine_name {
            if target.trim().is_empty() || target.eq_ignore_ascii_case("none") {
                return Err(AppError::invalid_request_code("invalid_engine_name"));
            }
            if input
                .expected_target_engine_id
                .as_deref()
                .is_none_or(|s| s.trim().is_empty())
            {
                return Err(AppError::invalid_request("缺少目标引擎的规格标识。"));
            }
        } else if input.expected_target_engine_id.is_some() {
            return Err(AppError::invalid_request(
                "设为不整理时不能携带目标引擎标识。",
            ));
        }

        let raw = self.runner.reflect_engines().await?;
        let current = current_source_assignment(&raw, input.source);
        if current.name != input.expected_current_engine_name
            || current.engine_id != input.expected_current_engine_id
        {
            return Err(AppError::settings_changed());
        }

        let target_info = match input.engine_name.as_deref() {
            Some(target_name) => {
                let Some(info) = find_valid_engine(&raw, target_name) else {
                    return Err(AppError::settings_changed());
                };
                if input.expected_target_engine_id.as_deref() != Some(info.engine_id.as_str()) {
                    return Err(AppError::settings_changed());
                }
                Some(info)
            }
            None => None,
        };

        // Short-circuit `Unchanged` only when config and live daemon state agree.
        if raw.config.state != "invalid"
            && current.name == input.engine_name
            && self
                .transport
                .read_reflect_status()
                .await
                .is_ok_and(|st| daemon_source_matches(&st, input.source, target_info.as_ref()))
        {
            return Ok(ReflectActionResultView {
                daemon: DaemonReloadStateView::Unchanged,
            });
        }

        let (target_desc, additional_party) = match &target_info {
            Some(info) => (
                Some(info.prompt_label()),
                info.is_additional_party_for(input.source),
            ),
            None => (None, false),
        };
        let permit = self
            .gate
            .authorize_mutate(PromptSpec::assign_reflect_source(
                input.source.display_label(),
                target_desc,
                additional_party,
            ))
            .await?;

        let _lock = self.settings_lock.lock().await;
        let raw_after = self.runner.reflect_engines().await?;
        let current_after = current_source_assignment(&raw_after, input.source);
        if current_after.name != input.expected_current_engine_name
            || current_after.engine_id != input.expected_current_engine_id
        {
            return Err(AppError::settings_changed());
        }
        let target_eid = match input.engine_name.as_deref() {
            Some(target_name) => {
                let Some(info_after) = find_valid_engine(&raw_after, target_name) else {
                    return Err(AppError::settings_changed());
                };
                if input.expected_target_engine_id.as_deref() != Some(info_after.engine_id.as_str())
                {
                    return Err(AppError::settings_changed());
                }
                Some(info_after.engine_id)
            }
            None => None,
        };

        let target_arg = input.engine_name.as_deref().unwrap_or("none");
        let daemon = self
            .runner
            .reflect_assign(
                permit,
                input.source.cli_name(),
                target_arg,
                target_eid.as_deref(),
            )
            .await?;
        Ok(ReflectActionResultView { daemon })
    }

    /// Create or update the local CLI agent (`claude-code` or `codex`) model setting (`Mutate`,
    /// §11.2). Never accepts a program path from the webview; keeps the existing configured path
    /// or uses the detected executable path.
    pub async fn set_reflect_agent(
        &self,
        input: SetReflectAgentInput,
    ) -> Result<ReflectSetAgentResultView, AppError> {
        self.ensure_no_purge_in_progress()?;
        let normalized_model = normalize_agent_model_input(input.model.as_deref())?;

        let raw = self.runner.reflect_engines().await?;
        let entry = find_local_agent_entry(&raw, input.kind)?;
        let current_eid = entry.configured.as_ref().map(|c| c.engine_id.as_str());
        if current_eid != input.expected_engine_id.as_deref() {
            return Err(AppError::settings_changed());
        }
        if entry.configured.is_none() && entry.detected.is_none() {
            return Err(AppError::invalid_request_code("program_missing"));
        }

        let needs_program_repair = entry.configured.as_ref().is_some_and(|cfg| !cfg.executable)
            && entry.detected.is_some();

        if raw.config.state != "invalid"
            && !needs_program_repair
            && let Some(ref cfg) = entry.configured
            && cfg.model.as_deref() == normalized_model.as_deref()
        {
            return Ok(ReflectSetAgentResultView {
                agent: cfg.clone().into_view(),
                daemon: DaemonReloadStateView::Unchanged,
            });
        }

        let permit = self
            .gate
            .authorize_mutate(PromptSpec::set_reflect_agent(
                input.kind.display_label(),
                normalized_model.clone(),
            ))
            .await?;

        let _lock = self.settings_lock.lock().await;
        let raw_after = self.runner.reflect_engines().await?;
        let entry_after = find_local_agent_entry(&raw_after, input.kind)?;
        if entry_after
            .configured
            .as_ref()
            .map(|c| c.engine_id.as_str())
            != input.expected_engine_id.as_deref()
        {
            return Err(AppError::settings_changed());
        }
        if needs_program_repair && entry_after.detected != entry.detected {
            return Err(AppError::settings_changed());
        }
        if entry_after.configured.is_none() && entry_after.detected.is_none() {
            return Err(AppError::invalid_request_code("program_missing"));
        }

        let res = self
            .runner
            .reflect_set_agent(permit, input.kind.as_cli_str(), normalized_model.as_deref())
            .await?;
        let daemon = parse_daemon_reload_state(&res.daemon)?;
        Ok(ReflectSetAgentResultView {
            agent: res.agent.into_view(),
            daemon,
        })
    }

    /// Create or update a custom OpenAI-compatible reflection API engine (`Critical`, §11.2).
    ///
    /// - Validates `base_url` (rejecting `@`, `?`, `#`, non-HTTPS non-loopback), `model`, and
    ///   non-empty `api_key` BEFORE prompting or spawning `silt`.
    /// - Chooses `api`, `api-2`, … automatically in Rust when creating a new engine.
    /// - Rejects host/origin change without a new `api_key` (`key_required`) before prompting.
    /// - Passes any API key exclusively over stdin and drop-zeroes it immediately.
    pub async fn save_reflect_api(
        &self,
        input: SaveReflectApiInput,
    ) -> Result<ReflectSaveApiResultView, AppError> {
        self.ensure_no_purge_in_progress()?;
        let new_origin =
            parse_base_url_origin(&input.base_url).map_err(AppError::invalid_request_code)?;
        if input.model.trim().is_empty() || input.model.bytes().any(|b| b < 0x20 || b == 0x7f) {
            return Err(AppError::invalid_request_code("invalid_model"));
        }
        if let Some(ref key) = input.api_key
            && key.as_str().trim_end_matches(['\r', '\n']).is_empty()
        {
            return Err(AppError::invalid_request_code("key_empty"));
        }

        let raw = self.runner.reflect_engines().await?;
        let (target_name, is_replace) = if let Some(existing_name) = input.name.as_deref() {
            let Some(api) = raw.apis.iter().find(|a| a.name == existing_name) else {
                return Err(AppError::settings_changed());
            };
            if input.expected_engine_id.as_deref() != Some(api.engine_id.as_str()) {
                return Err(AppError::settings_changed());
            }
            if input.api_key.is_none()
                && api.key != "none"
                && parse_base_url_origin(&api.base_url).ok().as_ref() != Some(&new_origin)
            {
                return Err(AppError::invalid_request_code("key_required"));
            }
            (existing_name.to_string(), true)
        } else {
            if input.expected_engine_id.is_some() {
                return Err(AppError::invalid_request("新建接口不能携带已有引擎标识。"));
            }
            (choose_next_api_engine_name(&raw)?, false)
        };

        let permit = self
            .gate
            .authorize_critical(PromptSpec::save_reflect_api(
                new_origin.host.clone(),
                input.model.clone(),
                is_replace,
            ))
            .await?;

        let _lock = self.settings_lock.lock().await;
        let raw_after = self.runner.reflect_engines().await?;
        if is_replace {
            let Some(api_after) = raw_after.apis.iter().find(|a| a.name == target_name) else {
                return Err(AppError::settings_changed());
            };
            if input.expected_engine_id.as_deref() != Some(api_after.engine_id.as_str()) {
                return Err(AppError::settings_changed());
            }
            if input.api_key.is_none()
                && api_after.key != "none"
                && parse_base_url_origin(&api_after.base_url).ok().as_ref() != Some(&new_origin)
            {
                return Err(AppError::invalid_request_code("key_required"));
            }
        } else if is_engine_name_taken(&raw_after, &target_name) {
            return Err(AppError::settings_changed());
        }

        let params = AddReflectApiParams {
            name: target_name,
            base_url: input.base_url,
            model: input.model,
            json_schema: input.json_schema,
            replace: is_replace,
        };
        let res = self
            .runner
            .reflect_add_api(permit, &params, input.api_key)
            .await?;
        let daemon = parse_daemon_reload_state(&res.daemon)?;
        Ok(ReflectSaveApiResultView {
            api: res.api.into_view()?,
            daemon,
            old_key_retained: res.old_key_retained,
        })
    }

    // -----------------------------------------------------------------------
    // Sample engine test (single-instance, 200s timeout, cancellable, §11.2)
    // -----------------------------------------------------------------------

    /// Run a hardcoded-sample test against one configured reflection engine (`Mutate`, §11.2).
    pub async fn test_reflect_engine(
        &self,
        input: TestReflectEngineInput,
    ) -> Result<ReflectTestResultView, AppError> {
        self.ensure_no_purge_in_progress()?;
        if input.engine_name.trim().is_empty() || input.expected_engine_id.trim().is_empty() {
            return Err(AppError::invalid_request("引擎名称和规格标识不能为空。"));
        }

        let mut lease = self.runner.begin_reflect_test(&input.engine_name)?;

        let raw = tokio::select! {
            biased;
            () = lease.wait_cancelled() => return Err(AppError::reflect_test_cancelled()),
            res = self.runner.reflect_engines() => res?,
        };
        if lease.is_cancelled() {
            return Err(AppError::reflect_test_cancelled());
        }
        let Some(target) = find_valid_engine(&raw, &input.engine_name) else {
            return Err(AppError::settings_changed());
        };
        if target.engine_id != input.expected_engine_id {
            return Err(AppError::settings_changed());
        }
        if target.is_local_agent && !target.executable {
            return Err(AppError::invalid_request_code("program_missing"));
        }

        let permit = tokio::select! {
            biased;
            () = lease.wait_cancelled() => return Err(AppError::reflect_test_cancelled()),
            res = self.gate.authorize_mutate(PromptSpec::test_reflect_engine(
                target.is_local_agent,
                target.test_target_desc.clone(),
            )) => res?,
        };
        if lease.is_cancelled() {
            return Err(AppError::reflect_test_cancelled());
        }

        let raw_after = tokio::select! {
            biased;
            () = lease.wait_cancelled() => return Err(AppError::reflect_test_cancelled()),
            res = self.runner.reflect_engines() => res?,
        };
        if lease.is_cancelled() {
            return Err(AppError::reflect_test_cancelled());
        }
        let Some(target_after) = find_valid_engine(&raw_after, &input.engine_name) else {
            return Err(AppError::settings_changed());
        };
        if target_after.engine_id != input.expected_engine_id {
            return Err(AppError::settings_changed());
        }

        self.runner
            .run_reflect_test_with_lease(
                permit,
                &mut lease,
                &input.engine_name,
                &input.expected_engine_id,
            )
            .await
    }

    /// Cancel an active reflection engine test and reap its process group (`Tighten`, §11.2).
    pub async fn cancel_reflect_test(&self) -> Result<ReflectTestStatusView, AppError> {
        let permit = self.gate.authorize_tighten();
        Ok(self.runner.cancel_reflect_test(permit).await)
    }

    // -----------------------------------------------------------------------
    // Consent grant (`Critical`), revoke (`Tighten`), and manual trigger (`Mutate`, §11.2)
    // -----------------------------------------------------------------------

    /// Grant or replace background reflection consent (`Critical`, §11.2).
    ///
    /// Re-reads live status before AND after fresh presence verification; any change to
    /// `consent_revision`, per-source `engine_id`, or project eligibility aborts without
    /// submitting (`settings_changed` or daemon validation error).
    pub async fn grant_reflect_consent(
        &self,
        input: GrantReflectConsentInput,
    ) -> Result<ReflectConsentView, AppError> {
        self.ensure_no_purge_in_progress()?;
        if input.sources.is_empty() {
            return Err(AppError::invalid_request(
                "请至少选择一个要整理的对话来源。",
            ));
        }
        let mut seen_providers = HashSet::new();
        let mut wire_sources = Vec::with_capacity(input.sources.len());
        let mut provider_list = Vec::with_capacity(input.sources.len());
        for src in &input.sources {
            if src.engine_id.trim().is_empty() {
                return Err(AppError::invalid_request("来源对应的引擎标识不能为空。"));
            }
            if !seen_providers.insert(src.provider) {
                return Err(AppError::invalid_request("对话来源列表包含重复项。"));
            }
            let p: SourceProvider = src.provider.into();
            provider_list.push(p);
            wire_sources.push(HumanReflectConsentSetSource {
                provider: p,
                engine_id: src.engine_id.clone(),
            });
        }
        let project_ids = dedupe_non_empty_project_ids(&input.project_ids)?;

        let live = self.transport.read_reflect_status().await?;
        let prompt_sources = verify_consent_sources_against_status(
            &live,
            &input.sources,
            input.expected_consent_revision,
        )?;

        // Pre-validate project eligibility against the daemon before prompting (discards any
        // project names so content masking stays intact, §11.5).
        let scope_check_req = HumanReflectRequest {
            preview: Some(HumanReflectPreviewRequest {
                sources: Some(provider_list.clone()),
                project_ids: Some(project_ids.clone()),
                cwd: None,
                git_remote: None,
                git_common_dir: None,
                include_backlog: input.include_backlog,
            }),
        };
        self.transport
            .validate_reflect_consent_scope(&scope_check_req)
            .await?;

        let permit = self
            .gate
            .authorize_critical(PromptSpec::grant_reflect_consent(
                prompt_sources,
                project_ids.len(),
                input.include_backlog,
            ))
            .await?;

        let _lock = self.settings_lock.lock().await;
        let live_after = self.transport.read_reflect_status().await?;
        let _ = verify_consent_sources_against_status(
            &live_after,
            &input.sources,
            input.expected_consent_revision,
        )?;
        self.transport
            .validate_reflect_consent_scope(&scope_check_req)
            .await?;

        let req = HumanReflectConsentSetRequest {
            sources: wire_sources,
            project_ids,
            include_backlog: input.include_backlog,
            expected_revision: input.expected_consent_revision,
        };
        let consent = self
            .transport
            .send_reflect_consent_set(permit, &req)
            .await?;
        Ok(consent.into())
    }

    /// Revoke background reflection consent immediately (`Tighten`, §11.2).
    ///
    /// Never requires presence verification and never runs `silt` first so revocation works even
    /// when `silt` is outdated/missing or a purge is in flight.
    pub async fn revoke_reflect_consent(&self) -> Result<ReflectConsentRevokeResultView, AppError> {
        let permit = self.gate.authorize_tighten();
        let state = self.transport.send_reflect_consent_revoke(permit).await?;
        Ok(ReflectConsentRevokeResultView {
            revision: state.revision,
        })
    }

    /// Clear engine pauses and trigger one immediate background reflection pass (`Mutate`, §11.2).
    pub async fn run_reflect_now(&self) -> Result<ReflectRunResultView, AppError> {
        self.ensure_no_purge_in_progress()?;
        let permit = self
            .gate
            .authorize_mutate(PromptSpec::action_only(PromptAction::RunReflectNow))
            .await?;
        let resp = self.transport.send_reflect_run(permit).await?;
        Ok(ReflectRunResultView {
            accepted: resp.accepted,
            status: resp.status.into(),
        })
    }
}

// ---------------------------------------------------------------------------
// Internal validation and matching helpers
// ---------------------------------------------------------------------------

fn dedupe_non_empty_project_ids(raw: &[String]) -> Result<Vec<ProjectId>, AppError> {
    if raw.is_empty() {
        return Err(AppError::invalid_request("请至少选择一个项目。"));
    }
    let mut seen = HashSet::new();
    let mut out = Vec::with_capacity(raw.len());
    for item in raw {
        let trimmed = item.trim();
        if trimmed.is_empty() {
            return Err(AppError::invalid_request("项目 ID 不能为空。"));
        }
        if seen.insert(trimmed.to_string()) {
            out.push(ProjectId::from_raw(trimmed.to_string()));
        }
    }
    Ok(out)
}

fn dedupe_sources(raw: &[ReflectSourceProviderView]) -> Result<Vec<SourceProvider>, AppError> {
    if raw.is_empty() {
        return Err(AppError::invalid_request("请至少选择一个对话来源。"));
    }
    let mut seen = HashSet::new();
    let mut out = Vec::with_capacity(raw.len());
    for &item in raw {
        if seen.insert(item) {
            out.push(item.into());
        }
    }
    Ok(out)
}

async fn compute_all_loopback(
    runner: &crate::silt_runner::SiltRunner,
    preview: &siltbed_core::api::human::ReflectConsentPreview,
) -> bool {
    if preview.sources.is_empty() {
        return false;
    }
    if preview
        .sources
        .iter()
        .any(|s| s.engine_kind != siltbed_core::reflect::ReflectEngineKind::OpenAiCompatible)
    {
        return false;
    }
    let Ok(engines) = runner.reflect_engines().await else {
        return false;
    };
    preview.sources.iter().all(|s| {
        engines
            .apis
            .iter()
            .find(|a| a.engine_id == s.engine_id)
            .is_some_and(|a| a.loopback)
    })
}

struct CurrentSourceAssignment {
    name: Option<String>,
    engine_id: Option<String>,
}

fn current_source_assignment(
    raw: &RawReflectEnginesResult,
    source: ReflectSourceProviderView,
) -> CurrentSourceAssignment {
    let name = match source {
        ReflectSourceProviderView::ClaudeCode => raw.config.sources.claude_code.clone(),
        ReflectSourceProviderView::Codex => raw.config.sources.codex.clone(),
        ReflectSourceProviderView::Antigravity => raw.config.sources.antigravity.clone(),
    };
    let engine_id = name
        .as_deref()
        .and_then(|n| find_valid_engine(raw, n))
        .map(|info| info.engine_id);
    CurrentSourceAssignment { name, engine_id }
}

struct ValidEngineInfo {
    name: String,
    engine_id: String,
    kind: &'static str,
    destination: String,
    model: String,
    is_local_agent: bool,
    executable: bool,
    loopback: bool,
    test_target_desc: String,
}

impl ValidEngineInfo {
    fn prompt_label(&self) -> String {
        if self.model == REFLECT_DEFAULT_MODEL {
            format!("{}（{}）", self.name, self.destination)
        } else {
            format!(
                "{}（{}，模型：{}）",
                self.name, self.destination, self.model
            )
        }
    }

    fn is_additional_party_for(&self, source: ReflectSourceProviderView) -> bool {
        match (source, self.kind) {
            (ReflectSourceProviderView::ClaudeCode, "claude-code")
            | (ReflectSourceProviderView::Codex, "codex") => false,
            (_, "openai-compatible") if self.loopback => false,
            _ => true,
        }
    }
}

fn find_valid_engine(raw: &RawReflectEnginesResult, name: &str) -> Option<ValidEngineInfo> {
    for agent in &raw.agents {
        if let Some(ref cfg) = agent.configured
            && cfg.name == name
        {
            let kind = match agent.kind.as_str() {
                "claude-code" => "claude-code",
                "codex" => "codex",
                _ => continue,
            };
            let destination = std::path::Path::new(&cfg.program)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or(&cfg.program)
                .to_owned();
            return Some(ValidEngineInfo {
                name: cfg.name.clone(),
                engine_id: cfg.engine_id.clone(),
                kind,
                destination,
                model: cfg
                    .model
                    .clone()
                    .unwrap_or_else(|| REFLECT_DEFAULT_MODEL.to_owned()),
                is_local_agent: true,
                executable: cfg.executable,
                loopback: false,
                test_target_desc: cfg.program.clone(),
            });
        }
    }
    for api in &raw.apis {
        if api.name == name {
            return Some(ValidEngineInfo {
                name: api.name.clone(),
                engine_id: api.engine_id.clone(),
                kind: "openai-compatible",
                destination: api.host.clone(),
                model: api.model.clone(),
                is_local_agent: false,
                executable: true,
                loopback: api.loopback,
                test_target_desc: api.host.clone(),
            });
        }
    }
    None
}

fn daemon_source_matches(
    status: &ReflectStatus,
    source: ReflectSourceProviderView,
    expected: Option<&ValidEngineInfo>,
) -> bool {
    let provider: SourceProvider = source.into();
    let live = status.sources.iter().find(|s| s.provider == provider);
    match (live, expected) {
        (None, None) => !matches!(
            status.state,
            siltbed_core::api::human::ReflectWorkerState::ConfigInvalid { .. }
        ),
        (Some(s), Some(exp)) => s.engine_name == exp.name && s.engine_id == exp.engine_id,
        _ => false,
    }
}

fn find_local_agent_entry(
    raw: &RawReflectEnginesResult,
    kind: ReflectLocalAgentKindView,
) -> Result<&crate::silt_runner::RawReflectLocalAgent, AppError> {
    raw.agents
        .iter()
        .find(|a| a.kind == kind.as_cli_str())
        .ok_or_else(|| AppError::from_silt_code("silt_read_failed"))
}

fn normalize_agent_model_input(raw: Option<&str>) -> Result<Option<String>, AppError> {
    let Some(m) = raw else {
        return Ok(None);
    };
    if m.trim().is_empty() {
        return Ok(None);
    }
    if m.starts_with('-') || m.bytes().any(|b| b <= 0x20 || b == 0x7f) {
        return Err(AppError::invalid_request_code("invalid_model"));
    }
    if m == REFLECT_DEFAULT_MODEL {
        return Ok(None);
    }
    if m.eq_ignore_ascii_case(REFLECT_DEFAULT_MODEL) {
        return Err(AppError::invalid_request_code("invalid_model"));
    }
    Ok(Some(m.to_owned()))
}

fn is_engine_name_taken(raw: &RawReflectEnginesResult, candidate: &str) -> bool {
    raw.all_engine_names
        .iter()
        .any(|n| n.eq_ignore_ascii_case(candidate))
        || raw
            .agents
            .iter()
            .filter_map(|a| a.configured.as_ref())
            .any(|c| c.name.eq_ignore_ascii_case(candidate))
        || raw
            .apis
            .iter()
            .any(|a| a.name.eq_ignore_ascii_case(candidate))
        || raw
            .invalid_engines
            .iter()
            .any(|e| e.name.eq_ignore_ascii_case(candidate))
}

fn choose_next_api_engine_name(raw: &RawReflectEnginesResult) -> Result<String, AppError> {
    if !is_engine_name_taken(raw, "api") {
        return Ok("api".to_string());
    }
    for n in 2..=999usize {
        let candidate = format!("api-{n}");
        if !is_engine_name_taken(raw, &candidate) {
            return Ok(candidate);
        }
    }
    Err(AppError::invalid_request_code("no_available_engine_name"))
}

fn verify_consent_sources_against_status(
    live: &ReflectStatus,
    requested: &[crate::reflect_types::GrantReflectConsentSourceInput],
    expected_revision: i64,
) -> Result<Vec<ReflectConsentPromptSource>, AppError> {
    if live.consent_revision != expected_revision {
        return Err(AppError::settings_changed());
    }
    let mut prompt_sources = Vec::with_capacity(requested.len());
    for req_src in requested {
        let provider: SourceProvider = req_src.provider.into();
        let Some(live_src) = live.sources.iter().find(|s| s.provider == provider) else {
            return Err(AppError::settings_changed());
        };
        if live_src.engine_id != req_src.engine_id {
            return Err(AppError::settings_changed());
        }
        prompt_sources.push(ReflectConsentPromptSource {
            source_label: req_src.provider.display_label(),
            destination: live_src.destination.clone(),
            model: live_src.model.clone(),
            additional_party: live_src.additional_party,
        });
    }
    Ok(prompt_sources)
}
