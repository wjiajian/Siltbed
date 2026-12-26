//! Agent RPC handlers (`/v1/agent/*`, §3.14, §3.5).
//!
//! All write routes unconditionally force `actor = WriteActor::Agent` and forbid privileged
//! overrides. Read routes are strictly read-only (`bootstrap` registers Git-backed projects
//! asynchronously after answering, and re-checks the access tier inside the writer job).

use std::sync::Arc;

use axum::Json;
use axum::extract::State;
use siltbed_core::api::agent::{
    AgentAccessResponse, AgentArchiveRequest, AgentBootstrapRequest, AgentOpenRequest,
    AgentPageRequest, AgentRecallRequest, AgentRememberRequest,
};
use siltbed_core::api::memory::{
    ArchiveOutcome, ArchiveRequest, BootstrapQuery, RememberOutcome, RememberRequest,
    ValidationFailure,
};
use siltbed_core::api::rpc::{
    BootstrapProjectSelector, BootstrapResponse, EmptyRequest, OpenOutcome, PageResponse,
};
use siltbed_core::api::search::RecallOutcome;
use siltbed_core::bootstrap::render_bootstrap;
use siltbed_core::budget::estimate_tokens;
use siltbed_core::model::{
    AgentAccessMode, DomainError, HANDOFF_DEFAULT_TTL_MS, Lifecycle, MAX_REASON_CHARS, Scope,
    ValidInterval, is_valid_native_session_id, is_valid_provider, validate_no_nul,
    validate_remember_limits,
};
use siltbed_core::page::render_page_agent;
use siltbed_core::recall::ExcludeSession;
use siltbed_core::redact::redact;
use siltbed_core::trust::WriteActor;
use siltbed_store::{EnsureProjectOutcome, ProjectIdentity, StoreError};
use tracing::warn;

use crate::error::{HttpError, StrictJson, store_error_code};
use crate::routes::{
    DaemonRecallInput, RecallProjectSpec, build_page_target, execute_open_target, execute_recall,
    resolve_bootstrap_budget, resolve_page_budget,
};
use crate::state::{AccessPolicyCell, AppState, ResolvedAgentContext};
use crate::writer::Priority;

pub(crate) async fn handle_access(
    State(state): State<AppState>,
    StrictJson(_req): StrictJson<EmptyRequest>,
) -> Json<AgentAccessResponse> {
    Json(AgentAccessResponse {
        agent_mode: state.agent_access_mode(),
    })
}

pub(crate) async fn handle_bootstrap(
    State(state): State<AppState>,
    StrictJson(req): StrictJson<AgentBootstrapRequest>,
) -> Result<Json<BootstrapResponse>, HttpError> {
    let resp = run_agent_bootstrap(&state, req, true).await?;
    Ok(Json(resp))
}

pub(crate) async fn handle_page(
    State(state): State<AppState>,
    StrictJson(req): StrictJson<AgentPageRequest>,
) -> Result<Json<PageResponse>, HttpError> {
    let budget = resolve_page_budget(req.token_budget)?;
    let resolved = state.resolve_agent_context(&req.context).await?;
    let now_ms = state.now_ms();
    let selector = req.project.clone();
    let selector_for_read = selector.clone();
    let identity_for_read = resolved.identity;

    let snapshot = state
        .readers
        .with_truth(move |truth| {
            let project_id = match selector_for_read {
                BootstrapProjectSelector::Global => None,
                BootstrapProjectSelector::Id(pid) => Some(pid),
                BootstrapProjectSelector::Current => truth.find_project(&identity_for_read)?,
            };
            truth.query_page_snapshot(project_id.as_ref(), now_ms, false)
        })
        .await
        .map_err(|err| state.map_read_error(err))?;

    let target = build_page_target(
        &selector,
        snapshot.project_id.as_ref(),
        snapshot.project_name.as_deref(),
    );
    let rendered = render_page_agent(&snapshot.entries, &target, budget, now_ms);

    #[cfg(test)]
    state.test_gate.pause_if_armed("agent_page").await;

    Ok(Json(PageResponse {
        text: rendered.text,
        project_id: snapshot.project_id,
        project_name: snapshot.project_name,
        entry_count: rendered.entry_count,
        pending_reviews: None,
        estimated_tokens: rendered.estimated_tokens,
    }))
}

/// Shared bootstrap implementation used by both `/v1/agent/bootstrap` (with async Git project
/// registration) and `/v1/human/agent_bootstrap` (`register_git_project = false`, §3.5).
pub(crate) async fn run_agent_bootstrap(
    state: &AppState,
    req: AgentBootstrapRequest,
    register_git_project: bool,
) -> Result<BootstrapResponse, HttpError> {
    let budget = resolve_bootstrap_budget(req.token_budget)?;
    let resolved = state.resolve_agent_context(&req.context).await?;
    let now_ms = state.now_ms();
    let selector = req.project.clone();
    let identity_for_read = resolved.identity.clone();

    let (project_id, entries) = state
        .readers
        .with_truth(move |truth| {
            let project_id = match selector {
                BootstrapProjectSelector::Global => None,
                BootstrapProjectSelector::Id(pid) => Some(pid),
                BootstrapProjectSelector::Current => truth.find_project(&identity_for_read)?,
            };
            let entries = truth.query_bootstrap_candidates(
                &BootstrapQuery {
                    project_id: project_id.clone(),
                },
                now_ms,
            )?;
            Ok((project_id, entries))
        })
        .await
        .map_err(|err| state.map_read_error(err))?;

    let text = render_bootstrap(&entries, budget, now_ms);
    let estimated_tokens = estimate_tokens(&text);

    // §3.13 / §3.5: `bootstrap` is read-only; when Git metadata is present on the agent route,
    // register the project asynchronously after building the response and re-check the access tier
    // inside the writer job so tightening policy cancels queued registrations.
    if register_git_project
        && matches!(req.project, BootstrapProjectSelector::Current)
        && resolved.has_git_info
        && state.writer.halted_reason().is_none()
        && !state.is_shutting_down()
    {
        let writer = state.writer.clone();
        let policy = Arc::clone(&state.access_policy);
        let identity = resolved.identity;
        let provider = req.context.provider;
        let native_session_id = resolved.native_session_id;
        tokio::spawn(async move {
            let _ = writer
                .run(Priority::Low, move |truth| {
                    if policy.agent_mode() < AgentAccessMode::Full {
                        return Ok(());
                    }
                    if let Some(sid) = native_session_id.as_deref()
                        && truth.is_session_tombstoned(&provider, sid)?
                    {
                        return Ok(());
                    }
                    truth.ensure_project(&identity, now_ms).map(|_| ())
                })
                .await;
        });
    }

    Ok(BootstrapResponse {
        text,
        project_id,
        estimated_tokens,
    })
}

pub(crate) async fn handle_recall(
    State(state): State<AppState>,
    StrictJson(req): StrictJson<AgentRecallRequest>,
) -> Result<Json<RecallOutcome>, HttpError> {
    let outcome = run_agent_recall(&state, req).await?;
    #[cfg(test)]
    state.test_gate.pause_if_armed("agent_recall").await;
    Ok(Json(outcome))
}

/// Shared recall implementation used by both `/v1/agent/recall` and `/v1/human/agent_recall` (§3.5, §4.6).
pub(crate) async fn run_agent_recall(
    state: &AppState,
    req: AgentRecallRequest,
) -> Result<RecallOutcome, HttpError> {
    let resolved = state.resolve_agent_context(&req.context).await?;
    let caller = state.resolve_caller_identity(req.caller.as_ref())?;

    let exclude_session = if req.include_current_session {
        None
    } else {
        resolved
            .native_session_id
            .map(|native_session_id| ExcludeSession {
                provider: req.context.provider.clone(),
                native_session_id,
            })
    };

    execute_recall(
        state,
        DaemonRecallInput {
            queries: req.queries,
            layer: req.layer,
            project: RecallProjectSpec::Agent {
                selector: req.project,
                identity: resolved.identity,
                caller,
            },
            after: req.after,
            before: req.before,
            as_of: req.as_of,
            include_human_only_states: false,
            exclude_session,
            limit: req.limit,
            cursor: req.cursor,
        },
    )
    .await
}

pub(crate) async fn handle_open(
    State(state): State<AppState>,
    StrictJson(req): StrictJson<AgentOpenRequest>,
) -> Result<Json<OpenOutcome>, HttpError> {
    let _ = state.resolve_agent_context(&req.context).await?;
    let now_ms = state.now_ms();
    let target = req.target;

    let outcome = state
        .readers
        .with_truth(move |truth| execute_open_target(truth, target, false, now_ms))
        .await
        .map_err(|err| state.map_read_error(err))?;

    #[cfg(test)]
    state.test_gate.pause_if_armed("agent_open").await;

    Ok(Json(outcome))
}

enum RememberJobResult {
    Outcome {
        outcome: RememberOutcome,
        commit_seq: Option<i64>,
    },
    ProjectRequired,
    AccessDisabled,
    ReadAccessRequired,
}

pub(crate) async fn handle_remember(
    State(state): State<AppState>,
    StrictJson(req): StrictJson<AgentRememberRequest>,
) -> Result<Json<RememberOutcome>, HttpError> {
    // §3.5: in `write_only` mode, reject update/supersede requests immediately without querying
    // T3 or the truth store.
    if state.agent_access_mode() == AgentAccessMode::WriteOnly && has_write_only_forbidden_ref(&req)
    {
        return Err(HttpError::read_access_required());
    }

    let resolved = state.resolve_agent_context(&req.context).await?;
    #[cfg(test)]
    state
        .test_gate
        .pause_if_armed("agent_remember_before_enqueue")
        .await;
    let now_ms = state.now_ms();
    let policy = Arc::clone(&state.access_policy);

    let result = state
        .writer
        .run(Priority::High, move |truth| {
            run_agent_remember_job(truth, &policy, req, resolved, now_ms)
        })
        .await
        .map_err(|err| HttpError::from_writer(&err))?;

    match result {
        RememberJobResult::Outcome {
            outcome,
            commit_seq,
        } => {
            if let Some(seq) = commit_seq {
                state.record_api_write_seq(seq);
            }
            Ok(Json(outcome))
        }
        RememberJobResult::ProjectRequired => Err(HttpError::project_required()),
        RememberJobResult::AccessDisabled => Err(HttpError::agent_access_disabled()),
        RememberJobResult::ReadAccessRequired => Err(HttpError::read_access_required()),
    }
}

fn has_write_only_forbidden_ref(req: &AgentRememberRequest) -> bool {
    req.memory_id.is_some() || req.expected_version.is_some() || req.supersedes_memory_id.is_some()
}

fn run_agent_remember_job(
    truth: &mut siltbed_store::TruthStore,
    policy: &AccessPolicyCell,
    req: AgentRememberRequest,
    resolved: ResolvedAgentContext,
    now_ms: i64,
) -> Result<RememberJobResult, StoreError> {
    match policy.agent_mode() {
        AgentAccessMode::HumanOnly => Ok(RememberJobResult::AccessDisabled),
        AgentAccessMode::WriteOnly => run_write_only_remember(truth, req, resolved, now_ms),
        AgentAccessMode::Full => run_full_remember(truth, req, resolved, now_ms),
    }
}

fn run_full_remember(
    truth: &mut siltbed_store::TruthStore,
    req: AgentRememberRequest,
    resolved: ResolvedAgentContext,
    now_ms: i64,
) -> Result<RememberJobResult, StoreError> {
    // §3.13: a hard-deleted session must never re-register a project or replay memories.
    if let Some(native_session_id) = resolved.native_session_id.as_deref()
        && truth.is_session_tombstoned(&req.context.provider, native_session_id)?
    {
        return Ok(RememberJobResult::Outcome {
            outcome: RememberOutcome::RejectedPurged,
            commit_seq: None,
        });
    }

    let resolved_project = match req.project {
        BootstrapProjectSelector::Global => None,
        BootstrapProjectSelector::Id(pid) => Some(pid),
        BootstrapProjectSelector::Current => {
            match truth.ensure_project(&resolved.identity, now_ms)? {
                EnsureProjectOutcome::Resolved(rep) => Some(rep.project_id),
                EnsureProjectOutcome::InvalidIdentity => None,
            }
        }
    };

    if req.scope == Scope::Project && resolved_project.is_none() {
        return Ok(RememberJobResult::ProjectRequired);
    }

    let (project_id, origin_project_id) = match req.scope {
        Scope::Project => (resolved_project.clone(), resolved_project),
        Scope::Global => (None, resolved_project),
    };

    let store_req = RememberRequest {
        actor: WriteActor::Agent,
        scope: req.scope,
        project_id,
        origin_project_id,
        lifecycle: req.lifecycle,
        topic_key: req.topic_key,
        memory_id: req.memory_id,
        expected_version: req.expected_version,
        supersedes_memory_id: req.supersedes_memory_id,
        supersede_decision: None,
        category: req.category,
        stance: req.stance,
        title: req.title,
        body: req.body,
        reason: req.reason,
        quote: req.quote,
        unverified_quote: None,
        refs: req.refs,
        provider: Some(req.context.provider),
        native_session_id: resolved.native_session_id,
        git_branch: req.context.git_branch,
        confidence: req.confidence,
        valid_from: req.valid_from,
        valid_to: req.valid_to,
        expires_at: req.expires_at,
        idempotency_key: req.idempotency_key,
        allow_global_policy_override: false,
    };

    let outcome = truth.remember(&store_req, now_ms)?;
    let RememberOutcome::Written {
        mut state,
        mut source_state,
        supersede_applied,
        mut commit_seq,
    } = outcome
    else {
        return Ok(RememberJobResult::Outcome {
            outcome,
            commit_seq: None,
        });
    };

    // Run immediate verification in the same writer job so the response reflects
    // post-verification promotion state rather than stale `proposed`.
    match truth.verify_written_version(&state.version_id, now_ms) {
        Ok(Some(_)) => {
            if let Some(detail) =
                truth.open_memory(&state.memory_id, Some(&state.version_id), true, now_ms)?
            {
                state.is_head = detail.head_version_id == state.version_id;
                state.head_state = detail.head_state;
                state.is_effective =
                    detail.effective_version_id.as_ref() == Some(&state.version_id);
                state.effective_version_id = detail.effective_version_id;
                state.effective_basis = detail.effective_basis;
                source_state = detail.version.evidence.first().map(|e| e.source_state);
            }
            commit_seq = commit_seq.max(truth.max_change_seq()?);
        }
        Ok(None) => {}
        Err(err) if err.corruption().is_some() => return Err(err),
        Err(err) => {
            warn!(
                code = store_error_code(&err),
                "verify_written_version failed after remember commit"
            );
        }
    }

    Ok(RememberJobResult::Outcome {
        outcome: RememberOutcome::Written {
            state,
            source_state,
            supersede_applied,
            commit_seq,
        },
        commit_seq: Some(commit_seq),
    })
}

/// Execute `remember` under `write_only` mode (§3.5):
/// - Rejects update/supersede references without querying the store (`read_access_required`).
/// - Moves any `quote` into `reason` as an unverified note (truncated to `MAX_REASON_CHARS`)
///   so no `memory_evidence` row is stored and background verification can never auto-promote it.
/// - Retries once without `topic_key` on `TopicConflict` so user intent is not lost.
/// - Never calls `verify_written_version`.
/// - Returns only request-determined rejections; collapses every store-dependent outcome
///   (new, duplicate, replay, conflict, tombstone, missing project ID) to `Submitted`.
fn run_write_only_remember(
    truth: &mut siltbed_store::TruthStore,
    req: AgentRememberRequest,
    resolved: ResolvedAgentContext,
    now_ms: i64,
) -> Result<RememberJobResult, StoreError> {
    if has_write_only_forbidden_ref(&req) {
        return Ok(RememberJobResult::ReadAccessRequired);
    }

    // Validate all purely request-determined fields BEFORE moving/truncating `quote` into `reason`
    // or checking session tombstones so invalid requests fail identically regardless of store state.
    if let Some(failure) =
        validate_write_only_request_only(&req, resolved.native_session_id.as_deref(), now_ms)?
    {
        return Ok(RememberJobResult::Outcome {
            outcome: RememberOutcome::ValidationFailed(failure),
            commit_seq: None,
        });
    }

    // Check purely request-determined project absence before consulting session tombstones.
    if req.scope == Scope::Project
        && (matches!(req.project, BootstrapProjectSelector::Global)
            || (matches!(req.project, BootstrapProjectSelector::Current)
                && !has_any_identity_hint(&resolved.identity)))
    {
        return Ok(RememberJobResult::ProjectRequired);
    }

    // Redact `quote` BEFORE appending and truncating into `reason` so truncation cannot slice a
    // credential in half and bypass redaction. Preserve the full raw quote in `unverified_quote`
    // so `TruthStore::remember` applies identical redaction and hashes the full redacted quote
    // for deduplication/idempotency without writing `memory_evidence` (§3.5).
    let (reason, unverified_quote) = match req.quote.filter(|q| !q.trim().is_empty()) {
        Some(raw_quote) => {
            let redacted_quote = redact(&raw_quote)?.text;
            let reason = append_unverified_quote_to_reason(&req.reason, &redacted_quote);
            (reason, Some(raw_quote))
        }
        None => (req.reason, None),
    };

    // §3.13: tombstoned sessions must never re-register projects; in `write_only` mode return
    // `Submitted` so tombstone existence is not disclosed.
    if let Some(native_session_id) = resolved.native_session_id.as_deref()
        && truth.is_session_tombstoned(&req.context.provider, native_session_id)?
    {
        return Ok(RememberJobResult::Outcome {
            outcome: RememberOutcome::Submitted,
            commit_seq: None,
        });
    }

    let resolved_project = match req.project {
        BootstrapProjectSelector::Global => None,
        BootstrapProjectSelector::Id(pid) => Some(pid),
        BootstrapProjectSelector::Current => {
            match truth.ensure_project(&resolved.identity, now_ms)? {
                EnsureProjectOutcome::Resolved(rep) => Some(rep.project_id),
                EnsureProjectOutcome::InvalidIdentity => None,
            }
        }
    };

    if req.scope == Scope::Project && resolved_project.is_none() {
        return Ok(RememberJobResult::ProjectRequired);
    }

    let (project_id, origin_project_id) = match req.scope {
        Scope::Project => (resolved_project.clone(), resolved_project),
        Scope::Global => (None, resolved_project),
    };

    let mut store_req = RememberRequest {
        actor: WriteActor::Agent,
        scope: req.scope,
        project_id,
        origin_project_id,
        lifecycle: req.lifecycle,
        topic_key: req.topic_key,
        memory_id: None,
        expected_version: None,
        supersedes_memory_id: None,
        supersede_decision: None,
        category: req.category,
        stance: req.stance,
        title: req.title,
        body: req.body,
        reason,
        quote: None,
        unverified_quote,
        refs: req.refs,
        provider: Some(req.context.provider),
        native_session_id: resolved.native_session_id,
        git_branch: req.context.git_branch,
        confidence: req.confidence,
        valid_from: req.valid_from,
        valid_to: req.valid_to,
        expires_at: req.expires_at,
        idempotency_key: req.idempotency_key,
        allow_global_policy_override: false,
    };

    let mut outcome = truth.remember(&store_req, now_ms)?;
    if matches!(outcome, RememberOutcome::TopicConflict { .. }) {
        store_req.topic_key = None;
        outcome = truth.remember(&store_req, now_ms)?;
    }

    Ok(map_write_only_outcome(outcome))
}

fn map_write_only_outcome(outcome: RememberOutcome) -> RememberJobResult {
    match outcome {
        RememberOutcome::Written { commit_seq, .. } => RememberJobResult::Outcome {
            outcome: RememberOutcome::Submitted,
            commit_seq: Some(commit_seq),
        },
        RememberOutcome::ValidationFailed(failure)
            if is_request_only_validation_failure(&failure) =>
        {
            RememberJobResult::Outcome {
                outcome: RememberOutcome::ValidationFailed(failure),
                commit_seq: None,
            }
        }
        RememberOutcome::IdempotentReplay(_)
        | RememberOutcome::IdempotencyMismatch
        | RememberOutcome::Duplicate(_)
        | RememberOutcome::TopicConflict { .. }
        | RememberOutcome::VersionRequired { .. }
        | RememberOutcome::VersionConflict { .. }
        | RememberOutcome::RejectedPinned
        | RememberOutcome::RejectedArchived
        | RememberOutcome::RejectedSuperseded
        | RememberOutcome::RejectedPurged
        | RememberOutcome::SupersedeConfirmationRequired(_)
        | RememberOutcome::SupersedeTargetChanged(_)
        | RememberOutcome::SupersedeConflict(_)
        | RememberOutcome::NotFound
        | RememberOutcome::ValidationFailed(_)
        | RememberOutcome::Submitted => RememberJobResult::Outcome {
            outcome: RememberOutcome::Submitted,
            commit_seq: None,
        },
    }
}

/// Classify `ValidationFailure` variants into purely request-determined failures (which may be
/// returned directly in `write_only` mode) versus store-content-dependent failures (which must be
/// collapsed to `Submitted` so existing projects/memories cannot be probed, §3.5).
fn is_request_only_validation_failure(failure: &ValidationFailure) -> bool {
    matches!(
        failure,
        ValidationFailure::Domain(_)
            | ValidationFailure::InvalidExpiryOverflow
            | ValidationFailure::OriginProjectMismatch
    )
}

fn validate_write_only_request_only(
    req: &AgentRememberRequest,
    native_session_id: Option<&str>,
    now_ms: i64,
) -> Result<Option<ValidationFailure>, StoreError> {
    if req.lifecycle == Lifecycle::Handoff
        && req.expires_at.is_none()
        && now_ms.checked_add(HANDOFF_DEFAULT_TTL_MS).is_none()
    {
        return Ok(Some(ValidationFailure::InvalidExpiryOverflow));
    }
    if let Err(err) = ValidInterval::new(req.valid_from, req.valid_to) {
        return Ok(Some(ValidationFailure::Domain(err)));
    }
    if let Err(err) = validate_remember_limits(
        &req.title,
        &req.body,
        &req.reason,
        req.quote.as_deref(),
        req.refs.len(),
        req.confidence,
        req.topic_key.as_deref(),
    ) {
        return Ok(Some(ValidationFailure::Domain(err)));
    }
    if let Err(err) = validate_no_nul("provider", &req.context.provider) {
        return Ok(Some(ValidationFailure::Domain(err)));
    }
    if !is_valid_provider(&req.context.provider)
        || redact(&req.context.provider)?.redaction_count() > 0
    {
        return Ok(Some(ValidationFailure::Domain(
            DomainError::InvalidIdentifier { field: "provider" },
        )));
    }
    if let Some(sid) = native_session_id {
        if let Err(err) = validate_no_nul("native_session_id", sid) {
            return Ok(Some(ValidationFailure::Domain(err)));
        }
        if !is_valid_native_session_id(sid) || redact(sid)?.redaction_count() > 0 {
            return Ok(Some(ValidationFailure::Domain(
                DomainError::InvalidIdentifier {
                    field: "native_session_id",
                },
            )));
        }
    }
    if let Some(tk) = req.topic_key.as_deref()
        && redact(tk)?.redaction_count() > 0
    {
        return Ok(Some(ValidationFailure::Domain(
            DomainError::InvalidIdentifier { field: "topic_key" },
        )));
    }
    if let Some(ik) = req.idempotency_key.as_deref()
        && let Err(err) = validate_no_nul("idempotency_key", ik)
    {
        return Ok(Some(ValidationFailure::Domain(err)));
    }
    if let Some(branch) = req.context.git_branch.as_deref()
        && let Err(err) = validate_no_nul("git_branch", branch)
    {
        return Ok(Some(ValidationFailure::Domain(err)));
    }
    for r in &req.refs {
        if let Err(err) = validate_no_nul("refs", &r.value) {
            return Ok(Some(ValidationFailure::Domain(err)));
        }
    }
    Ok(None)
}

fn has_any_identity_hint(id: &ProjectIdentity) -> bool {
    id.git_remote.as_deref().is_some_and(|s| !s.is_empty())
        || id.git_common_dir.as_deref().is_some_and(|s| !s.is_empty())
        || id.t3_workspace.as_deref().is_some_and(|s| !s.is_empty())
        || id.cwd.as_deref().is_some_and(|s| !s.is_empty())
}

fn append_unverified_quote_to_reason(reason: &str, redacted_quote: &str) -> String {
    let combined = if reason.trim().is_empty() {
        format!("[unverified quote: {redacted_quote}]")
    } else {
        format!("{reason} [unverified quote: {redacted_quote}]")
    };
    truncate_to_max_chars(&combined, MAX_REASON_CHARS)
}

fn truncate_to_max_chars(text: &str, max_chars: usize) -> String {
    match text.char_indices().nth(max_chars) {
        Some((byte_idx, _)) => text.get(..byte_idx).unwrap_or(text).to_string(),
        None => text.to_string(),
    }
}

pub(crate) async fn handle_archive(
    State(state): State<AppState>,
    StrictJson(req): StrictJson<AgentArchiveRequest>,
) -> Result<Json<ArchiveOutcome>, HttpError> {
    let _ = state.resolve_agent_context(&req.context).await?;
    let now_ms = state.now_ms();
    let policy = Arc::clone(&state.access_policy);

    let store_req = ArchiveRequest {
        memory_id: req.memory_id,
        actor: WriteActor::Agent,
        expected_version: req.expected_version,
        reason: req.reason,
    };

    let outcome = state
        .writer
        .run(Priority::High, move |truth| {
            if policy.agent_mode() < AgentAccessMode::Full {
                return Ok(None);
            }
            truth.archive(&store_req, now_ms).map(Some)
        })
        .await
        .map_err(|err| HttpError::from_writer(&err))?;

    let Some(outcome) = outcome else {
        return Err(HttpError::agent_access_disabled());
    };

    match &outcome {
        ArchiveOutcome::Archived { commit_seq, .. }
        | ArchiveOutcome::ProposedArchive { commit_seq, .. } => {
            state.record_api_write_seq(*commit_seq);
        }
        _ => {}
    }

    Ok(Json(outcome))
}
