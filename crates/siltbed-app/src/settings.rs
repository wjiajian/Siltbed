//! Phase 3 D3 Settings operations on [`SiltbedApp`] (`docs/PHASE_3_PLAN.md` §17.4).
//!
//! Every mutating operation follows the strict two-phase freshness protocol:
//! 1. Read live authoritative state and compare against the UI's observed `expected` snapshot
//!    (mismatch -> `DaemonError` with `code = "settings_changed"`, zero side effects, no prompt).
//! 2. Classify the operation tier (`Tighten` / `Mutate` / `Critical`) from the REAL state, and
//!    run presence verification (and native directory picker, if applicable) WITHOUT holding
//!    `settings_lock`.
//! 3. Acquire `settings_lock`, re-read and re-compare against the same `expected` snapshot, and
//!    only then execute the mutation by consuming its compile-time permit.

use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use siltbed_core::api::human::{
    EmbeddingState, EmbeddingStatus, HumanAccessSetRequest, HumanEmbeddingConsentRequest,
    HumanEmbeddingConsentSetRequest, HumanSourceSetRequest, SourceSetAction, SourceStatusItem,
};
use siltbed_core::ids::ProjectId;
use siltbed_core::model::AgentAccessMode;

use crate::app::SiltbedApp;
use crate::d3_types::{
    BuiltinModelFileStateView, ConsentProjectNameView, DaemonReloadStateView, DirectoryPickOutcome,
    DisableEmbeddingInput, EmbeddingActionResultView, EmbeddingCatalogView,
    EmbeddingConfigStateView, EmbeddingConsentPreviewInput, EmbeddingConsentPreviewView,
    EmbeddingConsentStateView, EmbeddingConsentSummaryView, EmbeddingProjectsView,
    EmbeddingStatusView, ExpectedEmbeddingConfigInput, ExpectedSourceStateInput,
    GrantRemoteConsentInput, ModelDownloadStatusView, RemoteProfileView, ResetSourceDirInput,
    RevokeRemoteConsentInput, RevokeRemoteConsentResultView, SaveRemoteProviderInput,
    SetAccessPolicyInput, SetSourceDirInput, SetSourceDirOutcomeView, SetSourceEnabledInput,
    SourceStatusView, SourcesView, StartModelDownloadInput, UseBuiltinModelInput,
    UseRemoteProviderInput,
};
use crate::error::AppError;
use crate::gate::{PromptAction, PromptSpec};
use crate::sanitize::sanitize_for_display;
use crate::silt_runner::{AddRemoteParams, RawConfigSummary, RawListResult, parse_base_url_origin};
use crate::types::{AccessPolicyView, is_scrubbed_project_shell};

const MIN_REMOTE_DIMENSIONS: usize = 1;
const MAX_REMOTE_DIMENSIONS: usize = 4_096;

impl SiltbedApp {
    // -----------------------------------------------------------------------
    // Non-content metadata reads (usable even while `require_terminal` masks content, §17.4)
    // -----------------------------------------------------------------------

    /// Read registered conversation sources and live statistics (`POST /v1/human/sources`).
    pub async fn sources(&self) -> Result<SourcesView, AppError> {
        let resp = self.transport.read_sources().await?;
        Ok(SourcesView {
            sources: resp.sources.into_iter().map(Into::into).collect(),
        })
    }

    /// Read live embedding worker/query/remote status (`POST /v1/human/embedding`).
    pub async fn embedding_status(&self) -> Result<EmbeddingStatusView, AppError> {
        let status = self.transport.read_embedding().await?;
        Ok(status.into())
    }

    /// Read the local model & remote profile catalog (`silt embedding list --json`) combined with
    /// the content-free summary of active remote consent (no project names, §17.4).
    pub async fn embedding_catalog(&self) -> Result<EmbeddingCatalogView, AppError> {
        let raw = self.runner.list().await?;
        let (consent_opt, consent_revision) =
            self.transport.read_embedding_consent_summary().await?;
        build_embedding_catalog_view(raw, consent_opt, consent_revision)
    }

    /// Read ONLY the content-free summary of active remote consent directly from `memoryd`,
    /// without invoking `silt` (so users can always inspect and revoke consent even when
    /// `silt embedding list` fails or `silt` is outdated, §17.4).
    pub async fn embedding_consent_summary(&self) -> Result<EmbeddingConsentStateView, AppError> {
        let (consent_opt, consent_revision) =
            self.transport.read_embedding_consent_summary().await?;
        let consent = consent_opt.map(|c| EmbeddingConsentSummaryView {
            spec_id: c.spec_id,
            endpoint: sanitize_for_display(&c.endpoint).text,
            model: sanitize_for_display(&c.model).text,
            allowed_project_count: c.allowed_projects.len(),
            include_events: c.include_events,
            revision: c.revision,
            granted_at: c.granted_at,
            matched_profile: None,
        });
        Ok(EmbeddingConsentStateView {
            consent,
            consent_revision,
        })
    }

    /// Poll the current background model download status (in-memory, zero I/O, §17.4).
    pub fn download_status(&self) -> ModelDownloadStatusView {
        self.runner.download_status()
    }

    /// Gracefully kill and reap any active model download subprocess (used during clean exit).
    pub async fn shutdown_downloads(&self) {
        self.runner.shutdown_downloads().await;
    }

    /// Gracefully kill and reap any active model download subprocess within `timeout`, falling
    /// back to immediate abort if the deadline elapses (used by desktop shell exit hooks, §17.4).
    pub async fn shutdown_downloads_with_timeout(&self, timeout: Duration) {
        self.runner.shutdown_downloads_with_timeout(timeout).await;
    }

    /// Immediately abort any active model download subprocess without awaiting (used on sync
    /// window close hooks).
    pub fn abort_downloads_now(&self) {
        self.runner.abort_downloads_now();
    }

    // -----------------------------------------------------------------------
    // Content-guarded reads carrying project names (`guarded_content_read`, §17.4)
    // -----------------------------------------------------------------------

    /// List canonical projects with merged children and memory/event counts for remote consent
    /// selection (`POST /v1/human/embedding_projects`, gated by `require_terminal`).
    pub async fn embedding_projects(&self) -> Result<EmbeddingProjectsView, AppError> {
        self.guarded_content_read(|transport, permit| async move {
            let resp = transport.read_embedding_projects(&permit).await?;
            Ok((EmbeddingProjectsView::from(resp), permit))
        })
        .await
    }

    /// Compute authoritative step-3 consent preview (host, full URL, model, dimensions, resolved
    /// project names, and sendable/withheld statistics; gated by `require_terminal`, §17.4, §18.2).
    pub async fn embedding_consent_preview(
        &self,
        input: EmbeddingConsentPreviewInput,
    ) -> Result<EmbeddingConsentPreviewView, AppError> {
        if input.profile.trim().is_empty() {
            return Err(AppError::invalid_request("供应商配置名称不能为空。"));
        }
        let project_ids = dedupe_non_empty_project_ids(&input.project_ids)?;
        let runner = Arc::clone(&self.runner);
        let profile = input.profile;
        let include_events = input.include_events;

        self.guarded_content_read(|transport, permit| async move {
            let list = runner.list().await?;
            let Some(remote) = list.remotes.into_iter().find(|r| r.profile == profile) else {
                return Err(AppError::settings_changed());
            };
            let req = HumanEmbeddingConsentRequest {
                project_ids: Some(project_ids),
                cwd: None,
                git_remote: None,
                git_common_dir: None,
                include_events,
            };
            let resp = transport
                .read_embedding_consent_preview(&permit, &req)
                .await?;
            let projects = resp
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
            let view = EmbeddingConsentPreviewView {
                profile: sanitize_for_display(&remote.profile).text,
                spec_id: remote.spec_id,
                base_url: sanitize_for_display(&remote.base_url).text,
                host: sanitize_for_display(&remote.host).text,
                model: sanitize_for_display(&remote.model).text,
                dimensions: remote.dimensions,
                include_events,
                projects,
                stats: resp.stats.into(),
            };
            Ok((view, permit))
        })
        .await
    }

    // -----------------------------------------------------------------------
    // Agent access policy mutation (§17.4)
    // -----------------------------------------------------------------------

    /// Update global agent access mode and/or `require_terminal` (`POST /v1/human/access_set`).
    ///
    /// Only the field(s) explicitly requested by the caller (`Some(...)`) are evaluated and sent;
    /// omitted (`None`) fields keep the live daemon value and are never overwritten with stale UI
    /// state (§17.4).
    /// - Both fields `None` -> `InvalidRequest`.
    /// - All requested fields already match live state -> succeeds immediately without RPC.
    /// - Any requested field relaxes mode or disables `require_terminal` -> requires full
    ///   `expected` freshness match (before & after fresh `Critical` verification).
    /// - All requested fields tighten -> exempt from stale UI `expected` (re-verified inside
    ///   `settings_lock` before issuing a tighten permit).
    pub async fn set_access_policy(
        &self,
        input: SetAccessPolicyInput,
    ) -> Result<AccessPolicyView, AppError> {
        let requested_mode: Option<AgentAccessMode> = input.agent_mode.map(Into::into);
        let requested_rt: Option<bool> = input.require_terminal;
        if requested_mode.is_none() && requested_rt.is_none() {
            return Err(AppError::invalid_request(
                "请至少指定一项要修改的访问设置。",
            ));
        }

        // Capture whether a purge is already in progress BEFORE reading live access state (§19.3):
        // if this turns out to be a relaxation, it must be rejected even if the purge finishes
        // while `read_access()` is in flight.
        let purge_running_at_start = self.is_purge_in_progress();
        let expected_mode: AgentAccessMode = input.expected.agent_mode.into();
        let live = self.transport.read_access().await?;

        let mode_changes = requested_mode.filter(|&m| m != live.agent_mode);
        let rt_changes = requested_rt.filter(|&rt| rt != live.require_terminal);
        if mode_changes.is_none() && rt_changes.is_none() {
            return Ok(live.into());
        }

        let relaxing_mode = mode_changes.is_some_and(|m| m > live.agent_mode);
        let disabling_terminal = rt_changes.is_some_and(|rt| live.require_terminal && !rt);
        let is_critical = relaxing_mode || disabling_terminal;

        if is_critical {
            if purge_running_at_start || self.is_purge_in_progress() {
                return Err(AppError::purge_in_progress());
            }
            if live.agent_mode != expected_mode
                || live.require_terminal != input.expected.require_terminal
            {
                return Err(AppError::settings_changed());
            }

            let prompt = if let Some(target_mode) = mode_changes.filter(|&m| m > live.agent_mode) {
                PromptSpec::relax_access(agent_mode_label(target_mode), disabling_terminal)
            } else {
                PromptSpec::action_only(PromptAction::CriticalDisableRequireTerminal)
            };
            let permit = self.gate.authorize_critical(prompt).await?;

            let _lock = self.settings_lock.lock().await;
            let live_after = self.transport.read_access().await?;
            if live_after.agent_mode != expected_mode
                || live_after.require_terminal != input.expected.require_terminal
            {
                return Err(AppError::settings_changed());
            }
            let req = HumanAccessSetRequest {
                agent_mode: requested_mode.filter(|&m| m != live_after.agent_mode),
                require_terminal: requested_rt.filter(|&rt| rt != live_after.require_terminal),
            };
            let updated = self
                .transport
                .send_access_set_critical(permit, &req)
                .await?;
            Ok(updated.into())
        } else {
            let _lock = self.settings_lock.lock().await;
            let live_after = self.transport.read_access().await?;
            let req_mode = requested_mode.filter(|&m| m != live_after.agent_mode);
            let req_rt = requested_rt.filter(|&rt| rt != live_after.require_terminal);
            if req_mode.is_none() && req_rt.is_none() {
                return Ok(live_after.into());
            }
            let relaxing_after = req_mode.is_some_and(|m| m > live_after.agent_mode)
                || req_rt.is_some_and(|rt| live_after.require_terminal && !rt);
            if relaxing_after {
                return Err(AppError::settings_changed());
            }

            let permit = self.gate.authorize_tighten();
            let req = HumanAccessSetRequest {
                agent_mode: req_mode,
                require_terminal: req_rt,
            };
            let updated = self.transport.send_access_set_tighten(permit, &req).await?;
            Ok(updated.into())
        }
    }

    // -----------------------------------------------------------------------
    // Conversation source mutations (§17.4)
    // -----------------------------------------------------------------------

    /// Enable (`Mutate`) or disable (`Tighten`, exempt from stale UI) a conversation source
    /// (`POST /v1/human/source_set`).
    pub async fn set_source_enabled(
        &self,
        input: SetSourceEnabledInput,
    ) -> Result<SourceStatusView, AppError> {
        if input.enabled {
            self.ensure_no_purge_in_progress()?;
            let live_sources = self.transport.read_sources().await?;
            let live = find_source(&live_sources.sources, &input.provider)?;
            if !source_matches_expected(live, &input.expected) {
                return Err(AppError::settings_changed());
            }
            if live.enabled {
                return Ok(live.clone().into());
            }

            let permit = self
                .gate
                .authorize_mutate(PromptSpec::enable_source(live.display_name.clone()))
                .await?;
            let _lock = self.settings_lock.lock().await;
            let live_after = self.transport.read_sources().await?;
            let cur = find_source(&live_after.sources, &input.provider)?;
            if !source_matches_expected(cur, &input.expected) {
                return Err(AppError::settings_changed());
            }
            let req = HumanSourceSetRequest {
                provider: cur.provider.clone(),
                action: SourceSetAction::Enable,
                root_dir: None,
            };
            let updated = self.transport.send_source_set_mutate(permit, &req).await?;
            Ok(updated.into())
        } else {
            let _lock = self.settings_lock.lock().await;
            let live_after = self.transport.read_sources().await?;
            let cur = find_source(&live_after.sources, &input.provider)?;
            if !cur.enabled {
                return Ok(cur.clone().into());
            }
            let permit = self.gate.authorize_tighten();
            let req = HumanSourceSetRequest {
                provider: cur.provider.clone(),
                action: SourceSetAction::Disable,
                root_dir: None,
            };
            let updated = self.transport.send_source_set_tighten(permit, &req).await?;
            Ok(updated.into())
        }
    }

    /// Open the native directory picker (never accepting a directory path from the webview),
    /// canonicalize the chosen directory, verify presence with that exact canonical path, and
    /// update the source directory (`POST /v1/human/source_set`, `Mutate`, §17.4).
    pub async fn pick_and_set_source_dir(
        &self,
        input: SetSourceDirInput,
    ) -> Result<SetSourceDirOutcomeView, AppError> {
        self.ensure_no_purge_in_progress()?;
        let live_sources = self.transport.read_sources().await?;
        let live = find_source(&live_sources.sources, &input.provider)?;
        if !source_matches_expected(live, &input.expected) {
            return Err(AppError::settings_changed());
        }

        let initial_dir = live.root_dir.as_deref().map(Path::new);
        let picked = match self.directory_picker.pick_directory(initial_dir).await {
            DirectoryPickOutcome::Selected(p) => p,
            DirectoryPickOutcome::Cancelled => return Ok(SetSourceDirOutcomeView::Cancelled),
            DirectoryPickOutcome::Unavailable => {
                return Err(AppError::invalid_request_code(
                    "directory_picker_unavailable",
                ));
            }
        };

        let canonical_dir = canonicalize_picked_dir(&picked)?;
        if !live.is_default_dir && live.root_dir.as_deref() == Some(canonical_dir.as_str()) {
            return Ok(SetSourceDirOutcomeView::Updated {
                source: live.clone().into(),
            });
        }

        let permit = self
            .gate
            .authorize_mutate(PromptSpec::set_source_dir(
                live.display_name.clone(),
                canonical_dir.clone(),
            ))
            .await?;

        let _lock = self.settings_lock.lock().await;
        let live_after = self.transport.read_sources().await?;
        let cur = find_source(&live_after.sources, &input.provider)?;
        if !source_matches_expected(cur, &input.expected) {
            return Err(AppError::settings_changed());
        }

        let req = HumanSourceSetRequest {
            provider: cur.provider.clone(),
            action: SourceSetAction::SetDir,
            root_dir: Some(canonical_dir),
        };
        let updated = self.transport.send_source_set_mutate(permit, &req).await?;
        Ok(SetSourceDirOutcomeView::Updated {
            source: updated.into(),
        })
    }

    /// Reset a conversation source back to its default directory (`Mutate`, §17.4).
    pub async fn reset_source_dir(
        &self,
        input: ResetSourceDirInput,
    ) -> Result<SourceStatusView, AppError> {
        self.ensure_no_purge_in_progress()?;
        let live_sources = self.transport.read_sources().await?;
        let live = find_source(&live_sources.sources, &input.provider)?;
        if !source_matches_expected(live, &input.expected) {
            return Err(AppError::settings_changed());
        }
        if live.is_default_dir {
            return Ok(live.clone().into());
        }

        let permit = self
            .gate
            .authorize_mutate(PromptSpec::reset_source_dir(live.display_name.clone()))
            .await?;

        let _lock = self.settings_lock.lock().await;
        let live_after = self.transport.read_sources().await?;
        let cur = find_source(&live_after.sources, &input.provider)?;
        if !source_matches_expected(cur, &input.expected) {
            return Err(AppError::settings_changed());
        }

        let req = HumanSourceSetRequest {
            provider: cur.provider.clone(),
            action: SourceSetAction::ResetDir,
            root_dir: None,
        };
        let updated = self.transport.send_source_set_mutate(permit, &req).await?;
        Ok(updated.into())
    }

    // -----------------------------------------------------------------------
    // Built-in embedding model download & switching (§17.4)
    // -----------------------------------------------------------------------

    /// Start or resume downloading a built-in embedding model in the background (`Mutate`, §17.4).
    pub async fn start_model_download(
        &self,
        input: StartModelDownloadInput,
    ) -> Result<ModelDownloadStatusView, AppError> {
        self.ensure_no_purge_in_progress()?;
        self.runner.wait_for_completed_download_follow_up().await;
        if self.runner.is_download_active() {
            return Err(AppError::from_silt_code("model_busy"));
        }

        let list = self.runner.list().await?;
        let model = list
            .models
            .iter()
            .find(|m| m.name == input.model)
            .ok_or_else(|| AppError::invalid_request_code("unknown_model"))?;
        let live_state = parse_builtin_state(&model.state)?;
        if live_state != input.expected_state {
            return Err(AppError::settings_changed());
        }
        if live_state == BuiltinModelFileStateView::Ready {
            return Err(AppError::invalid_request("该内置模型已下载完成。"));
        }

        let permit = self
            .gate
            .authorize_mutate(PromptSpec::download_builtin_model(
                model.name.clone(),
                model.total_bytes,
            ))
            .await?;

        let _lock = self.settings_lock.lock().await;
        if self.runner.is_download_active() {
            return Err(AppError::from_silt_code("model_busy"));
        }
        let list_after = self.runner.list().await?;
        let model_after = list_after
            .models
            .iter()
            .find(|m| m.name == input.model)
            .ok_or_else(AppError::settings_changed)?;
        if parse_builtin_state(&model_after.state)? != input.expected_state {
            return Err(AppError::settings_changed());
        }

        self.runner.start_download(
            permit,
            model_after.name.clone(),
            model_after.downloaded_bytes,
            model_after.total_bytes,
            Arc::clone(&self.transport),
        )
    }

    /// Pause/cancel the active model download (`Tighten`, no verification required, §17.4).
    pub async fn pause_model_download(&self) -> Result<ModelDownloadStatusView, AppError> {
        let permit = self.gate.authorize_tighten();
        Ok(self.runner.pause_download(permit).await)
    }

    /// Switch semantic search to a downloaded built-in model (`Mutate`, §17.4).
    ///
    /// Refuses before prompting if the model is not yet downloaded (`model_missing` /
    /// `model_incomplete`).
    pub async fn use_builtin_model(
        &self,
        input: UseBuiltinModelInput,
    ) -> Result<EmbeddingActionResultView, AppError> {
        self.ensure_no_purge_in_progress()?;
        let list = self.runner.list().await?;
        if !config_matches_expected(&list.config, &input.expected_config) {
            return Err(AppError::settings_changed());
        }
        let model = list
            .models
            .iter()
            .find(|m| m.name == input.model)
            .ok_or_else(|| AppError::invalid_request_code("unknown_model"))?;
        match parse_builtin_state(&model.state)? {
            BuiltinModelFileStateView::Missing => {
                return Err(AppError::invalid_request_code("model_missing"));
            }
            BuiltinModelFileStateView::Incomplete => {
                return Err(AppError::invalid_request_code("model_incomplete"));
            }
            BuiltinModelFileStateView::Ready => {}
        }
        if model.in_use
            && self.transport.read_embedding().await.is_ok_and(|st| {
                live_status_matches_target(&st, LiveEmbeddingTarget::Builtin { model: &model.name })
            })
        {
            return Ok(EmbeddingActionResultView {
                daemon: DaemonReloadStateView::Unchanged,
            });
        }

        let permit = self
            .gate
            .authorize_mutate(PromptSpec::use_builtin_model(
                model.name.clone(),
                model.total_bytes,
            ))
            .await?;

        let _lock = self.settings_lock.lock().await;
        let list_after = self.runner.list().await?;
        if !config_matches_expected(&list_after.config, &input.expected_config) {
            return Err(AppError::settings_changed());
        }
        let model_after = list_after
            .models
            .iter()
            .find(|m| m.name == input.model)
            .ok_or_else(AppError::settings_changed)?;
        if parse_builtin_state(&model_after.state)? != BuiltinModelFileStateView::Ready {
            return Err(AppError::settings_changed());
        }

        let daemon = self.runner.use_builtin(permit, &model_after.name).await?;
        Ok(EmbeddingActionResultView { daemon })
    }

    /// Turn off embeddings and use keyword-only search (`Tighten`, exempt from stale UI, §17.4).
    ///
    /// Never blocked by `list` failures or invalid/unreadable config; returns `Unchanged` ONLY
    /// when both config is already off/absent AND live daemon embedding status is `Off`.
    pub async fn disable_embedding(
        &self,
        _input: DisableEmbeddingInput,
    ) -> Result<EmbeddingActionResultView, AppError> {
        let _lock = self.settings_lock.lock().await;
        if let Ok(list_after) = self.runner.list().await
            && matches!(list_after.config.state.as_str(), "absent" | "off")
            && self
                .transport
                .read_embedding()
                .await
                .is_ok_and(|st| live_status_matches_target(&st, LiveEmbeddingTarget::Off))
        {
            return Ok(EmbeddingActionResultView {
                daemon: DaemonReloadStateView::Unchanged,
            });
        }

        let permit = self.gate.authorize_tighten();
        let daemon = self.runner.off(permit).await?;
        Ok(EmbeddingActionResultView { daemon })
    }

    // -----------------------------------------------------------------------
    // Remote online embedding provider mutations (`Critical` / `Tighten`, §17.4)
    // -----------------------------------------------------------------------

    /// Create or update an online provider configuration (`Critical`, §17.4).
    ///
    /// - Rejects `@`, `?`, `#`, and invalid fields BEFORE prompting or spawning `silt`.
    /// - Automatically chooses `online`, `online-2`, ... when creating a new profile.
    /// - When replacing, allows ONLY profiles listed in `list.remotes` whose `spec_id` matches
    ///   `expected_spec_id` and that are not currently in use.
    /// - Passes any API key exclusively via stdin and drops/zeroes it immediately.
    pub async fn save_remote_provider(
        &self,
        input: SaveRemoteProviderInput,
    ) -> Result<RemoteProfileView, AppError> {
        self.ensure_no_purge_in_progress()?;
        let new_origin =
            parse_base_url_origin(&input.base_url).map_err(AppError::invalid_request_code)?;
        if input.model.trim().is_empty() || input.model.bytes().any(|b| b < 0x20 || b == 0x7f) {
            return Err(AppError::invalid_request_code("invalid_model"));
        }
        if !(MIN_REMOTE_DIMENSIONS..=MAX_REMOTE_DIMENSIONS).contains(&input.dimensions) {
            return Err(AppError::invalid_request_code("invalid_dimensions"));
        }
        if !input.min_similarity.is_finite()
            || input.min_similarity <= 0.0
            || input.min_similarity >= 1.0
        {
            return Err(AppError::invalid_request_code("invalid_min_similarity"));
        }
        if let Some(ref key) = input.api_key
            && key.as_str().trim_end_matches(['\r', '\n']).is_empty()
        {
            return Err(AppError::invalid_request_code("key_empty"));
        }

        let list = self.runner.list().await?;
        let (target_name, is_replace) = if let Some(existing_name) = input.profile.as_deref() {
            let Some(remote) = list.remotes.iter().find(|r| r.profile == existing_name) else {
                return Err(AppError::settings_changed());
            };
            if remote.in_use {
                return Err(AppError::invalid_request_code("profile_in_use"));
            }
            if input.expected_spec_id.as_deref() != Some(remote.spec_id.as_str()) {
                return Err(AppError::settings_changed());
            }
            // Reject origin change without a new API key BEFORE prompting (§17.2, §17.4).
            if input.api_key.is_none()
                && remote.key != "none"
                && parse_base_url_origin(&remote.base_url).ok().as_ref() != Some(&new_origin)
            {
                return Err(AppError::invalid_request_code("key_required"));
            }
            (existing_name.to_string(), true)
        } else {
            if input.expected_spec_id.is_some() {
                return Err(AppError::invalid_request("新建配置不能携带已有规格 ID。"));
            }
            (choose_next_online_profile_name(&list)?, false)
        };

        let permit = self
            .gate
            .authorize_critical(PromptSpec::save_remote_provider(
                new_origin.host.clone(),
                input.model.clone(),
                is_replace,
            ))
            .await?;

        let _lock = self.settings_lock.lock().await;
        let list_after = self.runner.list().await?;
        if is_replace {
            let Some(remote_after) = list_after.remotes.iter().find(|r| r.profile == target_name)
            else {
                return Err(AppError::settings_changed());
            };
            if remote_after.in_use
                || input.expected_spec_id.as_deref() != Some(remote_after.spec_id.as_str())
            {
                return Err(AppError::settings_changed());
            }
            if input.api_key.is_none()
                && remote_after.key != "none"
                && parse_base_url_origin(&remote_after.base_url).ok().as_ref() != Some(&new_origin)
            {
                return Err(AppError::invalid_request_code("key_required"));
            }
        } else if is_profile_name_taken(&list_after, &target_name) {
            return Err(AppError::settings_changed());
        }

        let params = AddRemoteParams {
            profile_name: target_name,
            base_url: input.base_url,
            model: input.model,
            dimensions: input.dimensions,
            min_similarity: input.min_similarity,
            replace: is_replace,
        };
        let saved = self
            .runner
            .add_remote(permit, &params, input.api_key)
            .await?;
        let consented = self
            .transport
            .read_embedding_consent_summary()
            .await
            .ok()
            .and_then(|(c, _)| c)
            .is_some_and(|c| c.spec_id == saved.remote.spec_id);
        let mut view = saved.remote.into_view(consented)?;
        view.old_key_retained = saved.old_key_retained;
        Ok(view)
    }

    /// Grant explicit remote egress consent for a remote profile (`Critical`, §17.4).
    ///
    /// Verifies `spec_id` against `silt embedding list --json` and checks `typed_host.trim() ==
    /// remote.host` in Rust BEFORE prompting; `endpoint`, `model`, and `spec_id` sent to the
    /// daemon always come from `list`, never from the webview.
    pub async fn grant_remote_consent(
        &self,
        input: GrantRemoteConsentInput,
    ) -> Result<EmbeddingConsentSummaryView, AppError> {
        self.ensure_no_purge_in_progress()?;
        let project_ids = dedupe_non_empty_project_ids(&input.project_ids)?;

        let list = self.runner.list().await?;
        let (_, rev) = self.transport.read_embedding_consent_summary().await?;
        if rev != input.expected_consent_revision {
            return Err(AppError::settings_changed());
        }
        let Some(remote) = list.remotes.iter().find(|r| r.profile == input.profile) else {
            return Err(AppError::settings_changed());
        };
        if remote.spec_id != input.expected_spec_id {
            return Err(AppError::settings_changed());
        }
        if input.typed_host.trim() != remote.host {
            return Err(AppError::invalid_request_code("host_mismatch"));
        }

        let permit = self
            .gate
            .authorize_critical(PromptSpec::grant_remote_consent(
                remote.host.clone(),
                remote.model.clone(),
                project_ids.len(),
                input.include_events,
            ))
            .await?;

        let _lock = self.settings_lock.lock().await;
        let list_after = self.runner.list().await?;
        let (_, rev_after) = self.transport.read_embedding_consent_summary().await?;
        if rev_after != input.expected_consent_revision {
            return Err(AppError::settings_changed());
        }
        let Some(remote_after) = list_after
            .remotes
            .iter()
            .find(|r| r.profile == input.profile)
        else {
            return Err(AppError::settings_changed());
        };
        if remote_after.spec_id != input.expected_spec_id
            || input.typed_host.trim() != remote_after.host
        {
            return Err(AppError::settings_changed());
        }

        self.ensure_target_remote_not_active_before_consent(&list_after, &remote_after.spec_id)
            .await?;

        let req = HumanEmbeddingConsentSetRequest {
            spec_id: remote_after.spec_id.clone(),
            endpoint: remote_after.base_url.clone(),
            model: remote_after.model.clone(),
            project_ids,
            include_events: input.include_events,
            expected_revision: Some(input.expected_consent_revision),
        };
        let consent = self
            .transport
            .send_embedding_consent_set(permit, &req)
            .await?;
        Ok(EmbeddingConsentSummaryView {
            spec_id: consent.spec_id,
            endpoint: sanitize_for_display(&consent.endpoint).text,
            model: sanitize_for_display(&consent.model).text,
            allowed_project_count: consent.allowed_projects.len(),
            include_events: consent.include_events,
            revision: consent.revision,
            granted_at: consent.granted_at,
            matched_profile: Some(sanitize_for_display(&remote_after.profile).text),
        })
    }

    /// Switch semantic search to an already-consented online provider (`Critical`, §17.4).
    ///
    /// Verifies both `spec_id` AND `expected_consent_revision` before and after verification,
    /// passing both to `silt embedding use --expect-spec --expect-consent-revision`.
    pub async fn use_remote_provider(
        &self,
        input: UseRemoteProviderInput,
    ) -> Result<EmbeddingActionResultView, AppError> {
        self.ensure_no_purge_in_progress()?;
        let list = self.runner.list().await?;
        if !config_matches_expected(&list.config, &input.expected_config) {
            return Err(AppError::settings_changed());
        }
        let Some(remote) = list.remotes.iter().find(|r| r.profile == input.profile) else {
            return Err(AppError::settings_changed());
        };
        if remote.spec_id != input.expected_spec_id {
            return Err(AppError::settings_changed());
        }
        let (consent_opt, consent_rev) = self.transport.read_embedding_consent_summary().await?;
        if consent_rev != input.expected_consent_revision {
            return Err(AppError::settings_changed());
        }
        if consent_opt
            .as_ref()
            .is_none_or(|c| c.spec_id != remote.spec_id)
        {
            return Err(AppError::invalid_request_code("consent_required"));
        }
        if remote.in_use
            && self.transport.read_embedding().await.is_ok_and(|st| {
                live_status_matches_target(
                    &st,
                    LiveEmbeddingTarget::Remote {
                        spec_id: &remote.spec_id,
                    },
                )
            })
        {
            return Ok(EmbeddingActionResultView {
                daemon: DaemonReloadStateView::Unchanged,
            });
        }

        let permit = self
            .gate
            .authorize_critical(PromptSpec::enable_remote_provider(
                remote.host.clone(),
                remote.model.clone(),
            ))
            .await?;

        let _lock = self.settings_lock.lock().await;
        let list_after = self.runner.list().await?;
        if !config_matches_expected(&list_after.config, &input.expected_config) {
            return Err(AppError::settings_changed());
        }
        let Some(remote_after) = list_after
            .remotes
            .iter()
            .find(|r| r.profile == input.profile)
        else {
            return Err(AppError::settings_changed());
        };
        if remote_after.spec_id != input.expected_spec_id {
            return Err(AppError::settings_changed());
        }
        let (consent_after, rev_after) = self.transport.read_embedding_consent_summary().await?;
        if rev_after != input.expected_consent_revision
            || consent_after
                .as_ref()
                .is_none_or(|c| c.spec_id != remote_after.spec_id)
        {
            return Err(AppError::settings_changed());
        }

        let daemon = self
            .runner
            .use_remote(
                permit,
                &remote_after.profile,
                &remote_after.spec_id,
                rev_after,
            )
            .await?;
        Ok(EmbeddingActionResultView { daemon })
    }

    /// Revoke active remote egress consent (`Tighten`, exempt from stale UI, §17.4).
    ///
    /// Revokes consent FIRST without running `silt` beforehand; then inspects `list` and live
    /// daemon state:
    /// - `list` error, or config state `unreadable` / `invalid` -> reports `off_error`.
    /// - Config state `remote` -> runs `silt embedding off`.
    /// - Config state `off` / `absent` -> checks live daemon status; if unreadable or still
    ///   running a remote provider -> also runs `silt embedding off`.
    pub async fn revoke_remote_consent(
        &self,
        _input: RevokeRemoteConsentInput,
    ) -> Result<RevokeRemoteConsentResultView, AppError> {
        let _lock = self.settings_lock.lock().await;

        let revoke_permit = self.gate.authorize_tighten();
        let revoked_state = self
            .transport
            .send_embedding_consent_revoke(revoke_permit)
            .await?;

        let list = match self.runner.list().await {
            Ok(list) => list,
            Err(err) => {
                return Ok(RevokeRemoteConsentResultView {
                    revoked: true,
                    revision: revoked_state.revision,
                    turned_off: false,
                    daemon: None,
                    off_error: Some(err),
                });
            }
        };

        let should_run_off = match list.config.state.as_str() {
            "remote" => true,
            "unreadable" | "invalid" => {
                let code = list.config.reason.as_deref().unwrap_or("config_unreadable");
                return Ok(RevokeRemoteConsentResultView {
                    revoked: true,
                    revision: revoked_state.revision,
                    turned_off: false,
                    daemon: None,
                    off_error: Some(AppError::from_silt_code(code)),
                });
            }
            "off" | "absent" => match self.transport.read_embedding().await {
                Ok(st) => {
                    !live_status_matches_target(&st, LiveEmbeddingTarget::Off)
                        && st.remote.is_some()
                }
                Err(_) => true,
            },
            _ => {
                // e.g. `builtin`: confirm daemon is not still running a remote provider.
                if let Some(err) = self
                    .check_builtin_revoke_remote_stopped(list.config.active_model.as_deref())
                    .await
                {
                    return Ok(RevokeRemoteConsentResultView {
                        revoked: true,
                        revision: revoked_state.revision,
                        turned_off: false,
                        daemon: None,
                        off_error: Some(err),
                    });
                }
                false
            }
        };

        if !should_run_off {
            return Ok(RevokeRemoteConsentResultView {
                revoked: true,
                revision: revoked_state.revision,
                turned_off: false,
                daemon: None,
                off_error: None,
            });
        }

        let off_permit = self.gate.authorize_tighten();
        match self.runner.off(off_permit).await {
            Ok(daemon) => Ok(RevokeRemoteConsentResultView {
                revoked: true,
                revision: revoked_state.revision,
                turned_off: true,
                daemon: Some(daemon),
                off_error: None,
            }),
            Err(err) => Ok(RevokeRemoteConsentResultView {
                revoked: true,
                revision: revoked_state.revision,
                turned_off: false,
                daemon: None,
                off_error: Some(err),
            }),
        }
    }

    async fn turn_off_and_confirm_remote_stopped(
        &self,
        target_spec_id: &str,
    ) -> Result<(), AppError> {
        let off_permit = self.gate.authorize_tighten();
        if self.runner.off(off_permit).await.is_err() {
            return Err(AppError::remote_still_active());
        }
        let after_off = self.transport.read_embedding().await;
        if classify_live_remote_usage(after_off.as_ref(), target_spec_id)
            != LiveRemoteMatch::NotUsingTarget
        {
            return Err(AppError::remote_still_active());
        }
        Ok(())
    }

    /// Enforce "consent != enabling" (§6.6, §17.4) inside `settings_lock`:
    /// 1. Config selects ANY profile with `spec_id == target_spec_id` -> `off` + confirm stopped.
    /// 2. Config is `off`/`absent` -> check live status; if using target -> `off` + confirm;
    ///    if unknown -> `remote_state_unknown`.
    /// 3. Config selects anything else -> NEVER run `off`; fail with `remote_still_active` if
    ///    using target or `remote_state_unknown` if unknown.
    async fn ensure_target_remote_not_active_before_consent(
        &self,
        list_after: &RawListResult,
        target_spec_id: &str,
    ) -> Result<(), AppError> {
        let config_selects_target_spec = list_after.config.state == "remote"
            && list_after
                .config
                .active_profile
                .as_deref()
                .is_some_and(|active_name| {
                    list_after
                        .remotes
                        .iter()
                        .any(|r| r.profile == active_name && r.spec_id == target_spec_id)
                });
        if config_selects_target_spec {
            return self
                .turn_off_and_confirm_remote_stopped(target_spec_id)
                .await;
        }

        let config_is_off = matches!(list_after.config.state.as_str(), "off" | "absent");
        let live_res = self.transport.read_embedding().await;
        match classify_live_remote_usage(live_res.as_ref(), target_spec_id) {
            LiveRemoteMatch::NotUsingTarget => Ok(()),
            LiveRemoteMatch::UsingTarget if config_is_off => {
                self.turn_off_and_confirm_remote_stopped(target_spec_id)
                    .await
            }
            LiveRemoteMatch::UsingTarget => Err(AppError::remote_still_active()),
            LiveRemoteMatch::Unknown => Err(AppError::remote_state_unknown()),
        }
    }

    async fn check_builtin_revoke_remote_stopped(
        &self,
        active_model: Option<&str>,
    ) -> Option<AppError> {
        match self.transport.read_embedding().await {
            Ok(st)
                if active_model.is_some_and(|m| {
                    live_status_matches_target(&st, LiveEmbeddingTarget::Builtin { model: m })
                }) || st.remote.is_none() =>
            {
                None
            }
            Ok(_) => {
                self.transport.send_embedding_reload_best_effort().await;
                match self.transport.read_embedding().await {
                    Ok(st) if st.remote.is_none() => None,
                    Ok(_) => Some(AppError::remote_still_active()),
                    Err(_) => Some(AppError::remote_state_unknown()),
                }
            }
            Err(_) => Some(AppError::remote_state_unknown()),
        }
    }
}

// ---------------------------------------------------------------------------
// Internal helpers
// ---------------------------------------------------------------------------

/// Desired target to compare against the daemon's live [`EmbeddingStatus`] (§17.4).
#[derive(Debug, Clone, Copy)]
enum LiveEmbeddingTarget<'a> {
    Off,
    Builtin { model: &'a str },
    Remote { spec_id: &'a str },
}

/// Unified check for whether the daemon's live [`EmbeddingStatus`] matches the configured target
/// (`disable_embedding`, `use_builtin_model`, `use_remote_provider`, `revoke_remote_consent`,
/// §17.4):
/// - `Off`: state must be strictly `Off` (not `ConfigInvalid`) with no model or remote.
/// - `Builtin`: active running state, no remote, exact model name match.
/// - `Remote`: active running state (not `AwaitingConsent`), `remote.consented == true`, and exact
///   `remote.spec_id == Some(spec_id)` (never guessing by host+model when `spec_id` is absent).
fn live_status_matches_target(status: &EmbeddingStatus, target: LiveEmbeddingTarget<'_>) -> bool {
    let is_active_running = matches!(
        status.state,
        EmbeddingState::Idle
            | EmbeddingState::Computing
            | EmbeddingState::Waiting
            | EmbeddingState::Paused { .. }
    );
    match target {
        LiveEmbeddingTarget::Off => {
            status.state == EmbeddingState::Off && status.remote.is_none() && status.model.is_none()
        }
        LiveEmbeddingTarget::Builtin { model } => {
            is_active_running && status.remote.is_none() && status.model.as_deref() == Some(model)
        }
        LiveEmbeddingTarget::Remote { spec_id } => {
            is_active_running
                && status
                    .remote
                    .as_ref()
                    .is_some_and(|r| r.consented && r.spec_id.as_deref() == Some(spec_id))
        }
    }
}

/// Tri-state classification of whether the live daemon is currently using a specific remote
/// `spec_id` (in ANY non-Off state, including `AwaitingConsent`, §17.3, §17.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LiveRemoteMatch {
    /// Daemon has this exact remote `spec_id` loaded.
    UsingTarget,
    /// Daemon is definitely not using this remote `spec_id` (Off, Builtin, `ConfigInvalid`, or a
    /// different known `spec_id`).
    NotUsingTarget,
    /// Cannot determine: status read failed, or daemon reports a `remote` with `spec_id: None`
    /// (older daemon; never guess from host+model).
    Unknown,
}

fn classify_live_remote_usage(
    status: Result<&EmbeddingStatus, &AppError>,
    target_spec_id: &str,
) -> LiveRemoteMatch {
    let Ok(st) = status else {
        return LiveRemoteMatch::Unknown;
    };
    if st.state == EmbeddingState::Off {
        return LiveRemoteMatch::NotUsingTarget;
    }
    let Some(remote) = st.remote.as_ref() else {
        return LiveRemoteMatch::NotUsingTarget;
    };
    match remote.spec_id.as_deref() {
        Some(spec) if spec == target_spec_id => LiveRemoteMatch::UsingTarget,
        Some(_) => LiveRemoteMatch::NotUsingTarget,
        None => LiveRemoteMatch::Unknown,
    }
}

const fn agent_mode_label(mode: AgentAccessMode) -> &'static str {
    match mode {
        AgentAccessMode::Full => "可读可写",
        AgentAccessMode::WriteOnly => "只能提交",
        AgentAccessMode::HumanOnly => "仅人类可见",
    }
}

fn find_source<'a>(
    sources: &'a [SourceStatusItem],
    provider: &str,
) -> Result<&'a SourceStatusItem, AppError> {
    sources
        .iter()
        .find(|s| s.provider == provider)
        .ok_or_else(|| AppError::invalid_request("未知的对话来源。"))
}

fn source_matches_expected(item: &SourceStatusItem, expected: &ExpectedSourceStateInput) -> bool {
    if item.enabled != expected.enabled || item.is_default_dir != expected.is_default_dir {
        return false;
    }
    if item.root_dir == expected.root_dir {
        return true;
    }
    item.root_dir
        .as_deref()
        .map(|s| sanitize_for_display(s).text)
        == expected.root_dir
}

fn canonicalize_picked_dir(path: &Path) -> Result<String, AppError> {
    let canon = fs::canonicalize(path).map_err(|err| {
        if err.kind() == io::ErrorKind::PermissionDenied {
            AppError::invalid_request_code("source_dir_unreadable")
        } else {
            AppError::invalid_request_code("source_dir_not_found")
        }
    })?;
    let meta = fs::metadata(&canon).map_err(|err| {
        if err.kind() == io::ErrorKind::PermissionDenied {
            AppError::invalid_request_code("source_dir_unreadable")
        } else {
            AppError::invalid_request_code("source_dir_not_found")
        }
    })?;
    if !meta.is_dir() {
        return Err(AppError::invalid_request_code("source_dir_not_found"));
    }
    canon
        .to_str()
        .map(str::to_owned)
        .ok_or_else(|| AppError::invalid_request_code("source_dir_invalid"))
}

fn parse_builtin_state(raw: &str) -> Result<BuiltinModelFileStateView, AppError> {
    match raw {
        "missing" => Ok(BuiltinModelFileStateView::Missing),
        "incomplete" => Ok(BuiltinModelFileStateView::Incomplete),
        "ready" => Ok(BuiltinModelFileStateView::Ready),
        _ => Err(AppError::from_silt_code("silt_read_failed")),
    }
}

fn config_matches_expected(
    raw: &RawConfigSummary,
    expected: &ExpectedEmbeddingConfigInput,
) -> bool {
    let state_match = matches!(
        (raw.state.as_str(), expected.state),
        ("absent", EmbeddingConfigStateView::Absent)
            | ("off", EmbeddingConfigStateView::Off)
            | ("builtin", EmbeddingConfigStateView::Builtin)
            | ("remote", EmbeddingConfigStateView::Remote)
            | ("invalid", EmbeddingConfigStateView::Invalid)
            | ("unreadable", EmbeddingConfigStateView::Unreadable)
    );
    if !state_match {
        return false;
    }
    let prof_match = raw.active_profile == expected.active_profile
        || raw
            .active_profile
            .as_deref()
            .map(|s| sanitize_for_display(s).text)
            == expected.active_profile;
    let model_match = raw.active_model == expected.active_model
        || raw
            .active_model
            .as_deref()
            .map(|s| sanitize_for_display(s).text)
            == expected.active_model;
    prof_match && model_match
}

pub(crate) fn is_profile_name_taken(list: &RawListResult, candidate: &str) -> bool {
    list.remotes
        .iter()
        .any(|r| r.profile.eq_ignore_ascii_case(candidate))
        || list
            .builtin_profiles
            .iter()
            .any(|p| p.eq_ignore_ascii_case(candidate))
        || list
            .invalid_profiles
            .iter()
            .any(|p| p.name.eq_ignore_ascii_case(candidate))
        || list
            .config
            .active_profile
            .as_deref()
            .is_some_and(|p| p.eq_ignore_ascii_case(candidate))
}

pub(crate) fn choose_next_online_profile_name_with_limit(
    list: &RawListResult,
    max_suffix_exclusive: u32,
) -> Result<String, AppError> {
    if !is_profile_name_taken(list, "online") {
        return Ok("online".to_string());
    }
    for n in 2u32..max_suffix_exclusive {
        let candidate = format!("online-{n}");
        if !is_profile_name_taken(list, &candidate) {
            return Ok(candidate);
        }
    }
    Err(AppError::invalid_request_code("no_available_profile_name"))
}

fn choose_next_online_profile_name(list: &RawListResult) -> Result<String, AppError> {
    choose_next_online_profile_name_with_limit(list, 10_000)
}

fn dedupe_non_empty_project_ids(raw: &[String]) -> Result<Vec<ProjectId>, AppError> {
    let mut seen = HashSet::new();
    let mut out = Vec::with_capacity(raw.len());
    for pid in raw {
        if pid.trim().is_empty() {
            return Err(AppError::invalid_request("项目 ID 不能为空。"));
        }
        if seen.insert(pid.clone()) {
            out.push(ProjectId::from_raw(pid.clone()));
        }
    }
    if out.is_empty() {
        return Err(AppError::invalid_request("请至少选择一个项目。"));
    }
    Ok(out)
}

fn build_embedding_catalog_view(
    raw: RawListResult,
    consent_opt: Option<siltbed_core::api::human::EmbeddingConsent>,
    consent_revision: i64,
) -> Result<EmbeddingCatalogView, AppError> {
    let config = raw.config.into_view()?;
    let models = raw
        .models
        .into_iter()
        .map(crate::silt_runner::RawBuiltinModel::into_view)
        .collect::<Result<Vec<_>, _>>()?;

    let active_spec_id = consent_opt.as_ref().map(|c| c.spec_id.as_str());
    let mut matched_profile: Option<String> = None;
    let mut remotes = Vec::with_capacity(raw.remotes.len());
    for r in raw.remotes {
        let consented = active_spec_id == Some(r.spec_id.as_str());
        let view = r.into_view(consented)?;
        if consented && matched_profile.is_none() {
            matched_profile = Some(view.profile.clone());
        }
        remotes.push(view);
    }

    let invalid_profiles = raw
        .invalid_profiles
        .into_iter()
        .map(crate::silt_runner::RawInvalidProfile::into_view)
        .collect();

    let consent = consent_opt.map(|c| EmbeddingConsentSummaryView {
        spec_id: c.spec_id,
        endpoint: sanitize_for_display(&c.endpoint).text,
        model: sanitize_for_display(&c.model).text,
        allowed_project_count: c.allowed_projects.len(),
        include_events: c.include_events,
        revision: c.revision,
        granted_at: c.granted_at,
        matched_profile,
    });

    Ok(EmbeddingCatalogView {
        config,
        models,
        remotes,
        invalid_profiles,
        consent,
        consent_revision,
    })
}
