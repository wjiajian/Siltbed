//! Agent RPC handlers (`/v1/agent/*`, §3.14).
//!
//! All write routes unconditionally force `actor = WriteActor::Agent` and forbid privileged
//! overrides. Read routes are strictly read-only (`bootstrap` registers Git-backed projects
//! asynchronously after answering).

use axum::Json;
use axum::extract::State;
use siltbed_core::api::agent::{
    AgentArchiveRequest, AgentBootstrapRequest, AgentOpenRequest, AgentRecallRequest,
    AgentRememberRequest,
};
use siltbed_core::api::memory::{
    ArchiveOutcome, ArchiveRequest, BootstrapQuery, RememberOutcome, RememberRequest,
};
use siltbed_core::api::rpc::{
    BootstrapProjectSelector, BootstrapResponse, OpenOutcome, ReadProjectSelector,
};
use siltbed_core::api::search::{RecallOutcome, RecallRequest};
use siltbed_core::bootstrap::render_bootstrap;
use siltbed_core::budget::estimate_tokens;
use siltbed_core::model::Scope;
use siltbed_core::recall::{ExcludeSession, RecallProjectFilter};
use siltbed_core::trust::WriteActor;
use siltbed_store::{EnsureProjectOutcome, StoreError, recall};
use tracing::warn;

use crate::error::{HttpError, StrictJson, store_error_code};
use crate::routes::{execute_open_target, resolve_bootstrap_budget};
use crate::state::{AppState, RECALL_INDEX_WAIT_TIMEOUT};
use crate::writer::Priority;

pub(crate) async fn handle_bootstrap(
    State(state): State<AppState>,
    StrictJson(req): StrictJson<AgentBootstrapRequest>,
) -> Result<Json<BootstrapResponse>, HttpError> {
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

    // §3.13: `bootstrap` is read-only; when Git metadata is present, register the project
    // asynchronously after building the response so session startup never waits on writes.
    if matches!(req.project, BootstrapProjectSelector::Current)
        && resolved.has_git_info
        && state.writer.halted_reason().is_none()
        && !state.is_shutting_down()
    {
        let writer = state.writer.clone();
        let identity = resolved.identity;
        let provider = req.context.provider;
        let native_session_id = resolved.native_session_id;
        tokio::spawn(async move {
            let _ = writer
                .run(Priority::Low, move |truth| {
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

    Ok(Json(BootstrapResponse {
        text,
        project_id,
        estimated_tokens,
    }))
}

pub(crate) async fn handle_recall(
    State(state): State<AppState>,
    StrictJson(req): StrictJson<AgentRecallRequest>,
) -> Result<Json<RecallOutcome>, HttpError> {
    let resolved = state.resolve_agent_context(&req.context).await?;

    // Wait up to 500 ms for the index to catch up to the latest API write (§3.14).
    let Some(progress) = state
        .index
        .wait_for_seq(state.last_api_write_seq(), RECALL_INDEX_WAIT_TIMEOUT)
        .await
    else {
        return Err(HttpError::index_not_ready());
    };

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

    let now_ms = state.now_ms();
    let project_selector = req.project;
    let identity = resolved.identity;

    let outcome = state
        .readers
        .with_truth_and_index(progress.generation, move |truth, index| {
            let (projects, resolved_project_id) = match project_selector {
                ReadProjectSelector::Global => (RecallProjectFilter::GlobalOnly, None),
                ReadProjectSelector::All => (RecallProjectFilter::All, None),
                ReadProjectSelector::Id(pid) => (RecallProjectFilter::Only(pid.clone()), Some(pid)),
                ReadProjectSelector::Current => match truth.find_project(&identity)? {
                    Some(pid) => (RecallProjectFilter::Only(pid.clone()), Some(pid)),
                    None => (RecallProjectFilter::GlobalOnly, None),
                },
            };
            let store_req = RecallRequest {
                queries: req.queries,
                layer: req.layer,
                projects,
                after: req.after,
                before: req.before,
                as_of: req.as_of,
                include_human_only_states: false,
                exclude_session,
                limit: req.limit,
                cursor: req.cursor,
            };
            let mut outcome = recall(truth, index, &store_req, now_ms)?;
            if let RecallOutcome::Ok(ref mut result) = outcome {
                result.project_id = resolved_project_id;
            }
            Ok(outcome)
        })
        .await
        .map_err(|err| state.map_read_error(err))?;

    Ok(Json(outcome))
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

    Ok(Json(outcome))
}

pub(crate) async fn handle_remember(
    State(state): State<AppState>,
    StrictJson(req): StrictJson<AgentRememberRequest>,
) -> Result<Json<RememberOutcome>, HttpError> {
    let resolved = state.resolve_agent_context(&req.context).await?;
    let now_ms = state.now_ms();

    let result = state
        .writer
        .run(Priority::High, move |truth| {
            run_agent_remember_job(truth, req, resolved, now_ms)
        })
        .await
        .map_err(|err| HttpError::from_writer(&err))?;

    let Ok(outcome) = result else {
        return Err(HttpError::project_required());
    };

    if let RememberOutcome::Written { commit_seq, .. } = &outcome {
        state.record_api_write_seq(*commit_seq);
    }

    Ok(Json(outcome))
}

fn run_agent_remember_job(
    truth: &mut siltbed_store::TruthStore,
    req: AgentRememberRequest,
    resolved: crate::state::ResolvedAgentContext,
    now_ms: i64,
) -> Result<Result<RememberOutcome, ()>, StoreError> {
    // §3.13: a hard-deleted session must never re-register a project or replay memories.
    if let Some(native_session_id) = resolved.native_session_id.as_deref()
        && truth.is_session_tombstoned(&req.context.provider, native_session_id)?
    {
        return Ok(Ok(RememberOutcome::RejectedPurged));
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
        return Ok(Err(()));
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
        return Ok(Ok(outcome));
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

    Ok(Ok(RememberOutcome::Written {
        state,
        source_state,
        supersede_applied,
        commit_seq,
    }))
}

pub(crate) async fn handle_archive(
    State(state): State<AppState>,
    StrictJson(req): StrictJson<AgentArchiveRequest>,
) -> Result<Json<ArchiveOutcome>, HttpError> {
    let _ = state.resolve_agent_context(&req.context).await?;
    let now_ms = state.now_ms();

    let store_req = ArchiveRequest {
        memory_id: req.memory_id,
        actor: WriteActor::Agent,
        expected_version: req.expected_version,
        reason: req.reason,
    };

    let outcome = state
        .writer
        .run(Priority::High, move |truth| {
            truth.archive(&store_req, now_ms)
        })
        .await
        .map_err(|err| HttpError::from_writer(&err))?;

    match &outcome {
        ArchiveOutcome::Archived { commit_seq, .. }
        | ArchiveOutcome::ProposedArchive { commit_seq, .. } => {
            state.record_api_write_seq(*commit_seq);
        }
        _ => {}
    }

    Ok(Json(outcome))
}
