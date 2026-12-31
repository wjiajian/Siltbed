//! Human administrative RPC handlers (`/v1/human/*`, §3.14).

use std::cmp::Reverse;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use siltbed_adapters::{SOURCES, VendorHomes};
use siltbed_core::api::agent::{AgentBootstrapRequest, AgentRecallRequest, CallerIdentity};
use siltbed_core::api::human::{
    AccessPolicy, DaemonStatus, EgressScopeStats, EmbeddingConsent, EmbeddingConsentState,
    EmbeddingStatus, HumanAccessSetRequest, HumanApproveRequest, HumanArchiveRequest,
    HumanBackupRequest, HumanBackupResponse, HumanBootstrapRequest, HumanDismissArchiveRequest,
    HumanDismissRequest, HumanDismissSessionRequest, HumanEditRequest,
    HumanEmbeddingConsentRequest, HumanEmbeddingConsentResponse, HumanEmbeddingConsentSetRequest,
    HumanEmbeddingProjectsResponse, HumanMaintenanceResponse, HumanMemoriesRequest,
    HumanMemoriesResponse, HumanMemoryHistoryRequest, HumanOpenRequest, HumanPageRequest,
    HumanPinRequest, HumanPurgePlanRequest, HumanPurgePlanResponse, HumanPurgeRequest,
    HumanPurgeResponse, HumanRecallRequest, HumanReflectConsentSetRequest, HumanReflectRequest,
    HumanReflectResponse, HumanReflectRunResponse, HumanRestoreRequest, HumanReviewRequest,
    HumanReviewResponse, HumanRevokeRequest, HumanSessionEventsRequest,
    HumanSessionMemoriesRequest, HumanSessionsRequest, HumanSessionsResponse,
    HumanSourceSetRequest, HumanSourcesResponse, HumanUnpinRequest, MAX_MAINTENANCE_BACKUPS,
    MaintenanceBackupItem, MemoryHistoryOutcome, ReflectAdditionalPartyProject,
    ReflectConsentPreview, ReflectStatus, ReviewCursor, ScanReport, SessionEventsOutcome,
    SessionMemoriesOutcome, SourceSetAction, SourceSetting, SourceStatusItem,
};
use siltbed_core::api::limits::{MAX_PENDING_REVIEWS_LIMIT, REVIEW_PAGE_BYTES};
use siltbed_core::api::maintenance::PurgeCleanupReport;
use siltbed_core::api::memory::{
    ApproveOutcome, ArchiveOutcome, ArchiveRequest, BatchDismissOutcome, BootstrapQuery,
    DismissArchiveOutcome, DismissOutcome, PendingReviewItem, PinOutcome, RememberOutcome,
    RestoreOutcome, RevokeOutcome, UnpinOutcome,
};
use siltbed_core::api::purge::{PurgeOutcome, PurgePlanOutcome};
use siltbed_core::api::rpc::{
    BootstrapProjectSelector, BootstrapResponse, EmptyRequest, OpenOutcome, PageResponse,
    ShutdownResponse,
};
use siltbed_core::api::search::RecallOutcome;
use siltbed_core::api::undo::{
    HumanUndoSessionPlanRequest, HumanUndoSessionRequest, UndoSessionOutcome,
    UndoSessionPlanOutcome,
};
use siltbed_core::bootstrap::render_bootstrap;
use siltbed_core::budget::estimate_tokens;
use siltbed_core::ids::MemoryId;
use siltbed_core::model::{AgentAccessMode, SourceProvider};
use siltbed_core::page::render_page_human;
use siltbed_core::paths::SiltbedPaths;
use siltbed_core::reflect::{
    REFLECT_MAX_SESSION_FAILURES, ReflectConsent, ReflectConsentSetRequest, ReflectConsentSource,
    ReflectConsentState, ReflectConsentValidationError,
};
use siltbed_core::trust::WriteActor;
use siltbed_reflect::config::ReflectChoice;
use siltbed_rpc::RPC_VERSION;
use siltbed_rpc::routes::error_codes;
use siltbed_store::{
    ConsentValidationError, ProjectIdentity, SourceProviderStats, StoreError, TruthStore,
    compute_egress_scope_stats, count_events_sharing_text, finish_purge, list_backups,
    list_embedding_projects, list_quarantine_names, validate_consent_projects,
};
use tracing::warn;

use crate::collect::CollectError;
use crate::error::{HttpError, StrictJson, store_error_code};
use crate::maintenance::halt_if_cleanup_saw_corruption;
use crate::routes::{
    DaemonRecallInput, RecallProjectSpec, agent, build_page_target, execute_open_target,
    execute_recall, resolve_bootstrap_budget,
};
use crate::state::AppState;
use crate::writer::Priority;

pub(crate) async fn handle_review(
    State(state): State<AppState>,
    StrictJson(req): StrictJson<HumanReviewRequest>,
) -> Result<Json<HumanReviewResponse>, HttpError> {
    let limit = req
        .limit
        .unwrap_or(MAX_PENDING_REVIEWS_LIMIT)
        .min(MAX_PENDING_REVIEWS_LIMIT);
    let mut filter = req.filter;
    if req.background_only {
        filter.background_only = true;
    }

    let items = state
        .readers
        .with_truth(move |truth| truth.list_pending_reviews(&filter))
        .await
        .map_err(|err| state.map_read_error(err))?;

    Ok(Json(review_page(
        items,
        req.memory_id.as_ref(),
        req.cursor.as_ref(),
        limit,
    )))
}

pub(crate) async fn handle_memories(
    State(state): State<AppState>,
    StrictJson(req): StrictJson<HumanMemoriesRequest>,
) -> Result<Json<HumanMemoriesResponse>, HttpError> {
    let now_ms = state.now_ms();
    let resp = state
        .readers
        .with_truth(move |truth| truth.list_memories(&req, now_ms))
        .await
        .map_err(|err| state.map_read_error(err))?;

    Ok(Json(resp))
}

pub(crate) async fn handle_memory_history(
    State(state): State<AppState>,
    StrictJson(req): StrictJson<HumanMemoryHistoryRequest>,
) -> Result<Json<MemoryHistoryOutcome>, HttpError> {
    let outcome = state
        .readers
        .with_truth(move |truth| {
            truth.memory_history_for_version(&req.memory_id, req.version_id.as_ref())
        })
        .await
        .map_err(|err| state.map_read_error(err))?;

    Ok(Json(outcome))
}

pub(crate) async fn handle_sessions(
    State(state): State<AppState>,
    StrictJson(req): StrictJson<HumanSessionsRequest>,
) -> Result<Json<HumanSessionsResponse>, HttpError> {
    req.validate().map_err(HttpError::bad_request)?;
    let resp = state
        .readers
        .with_truth(move |truth| truth.list_sessions(&req))
        .await
        .map_err(|err| state.map_read_error(err))?;

    Ok(Json(resp))
}

pub(crate) async fn handle_session_events(
    State(state): State<AppState>,
    StrictJson(req): StrictJson<HumanSessionEventsRequest>,
) -> Result<Json<SessionEventsOutcome>, HttpError> {
    let outcome = state
        .readers
        .with_truth(move |truth| truth.session_events(&req))
        .await
        .map_err(|err| state.map_read_error(err))?;

    Ok(Json(outcome))
}

pub(crate) async fn handle_session_memories(
    State(state): State<AppState>,
    StrictJson(req): StrictJson<HumanSessionMemoriesRequest>,
) -> Result<Json<SessionMemoriesOutcome>, HttpError> {
    let now_ms = state.now_ms();
    let outcome = state
        .readers
        .with_truth(move |truth| truth.session_memories(&req, now_ms))
        .await
        .map_err(|err| state.map_read_error(err))?;

    Ok(Json(outcome))
}

pub(crate) async fn handle_edit(
    State(state): State<AppState>,
    StrictJson(req): StrictJson<HumanEditRequest>,
) -> Result<Json<RememberOutcome>, HttpError> {
    let now_ms = state.now_ms();
    let outcome = state
        .writer
        .run(Priority::High, move |truth| truth.edit_memory(&req, now_ms))
        .await
        .map_err(|err| HttpError::from_writer(&err))?;

    if let RememberOutcome::Written { commit_seq, .. } = &outcome {
        state.record_api_write_seq(*commit_seq);
    }
    Ok(Json(outcome))
}

/// Cut one page out of the whole queue, which is sorted newest first and then by ID.
fn review_page(
    mut items: Vec<PendingReviewItem>,
    memory_id: Option<&MemoryId>,
    cursor: Option<&ReviewCursor>,
    limit: usize,
) -> HumanReviewResponse {
    if let Some(wanted) = memory_id {
        items.retain(|item| item.memory_id == *wanted);
    }
    let total = items.len();
    if let Some(last) = cursor {
        items.retain(|item| {
            (Reverse(item.head_recorded_at), &item.memory_id)
                > (Reverse(last.head_recorded_at), &last.memory_id)
        });
    }
    let mut bytes = 0;
    let fitting = items
        .iter()
        .take(limit.max(1))
        .take_while(|item| {
            let first = bytes == 0;
            bytes += serde_json::to_vec(item).map_or(0, |json| json.len());
            first || bytes <= REVIEW_PAGE_BYTES
        })
        .count();
    let more = fitting < items.len();
    items.truncate(fitting);
    let next_cursor = items.last().filter(|_| more).map(|item| ReviewCursor {
        head_recorded_at: item.head_recorded_at,
        memory_id: item.memory_id.clone(),
    });
    HumanReviewResponse {
        items,
        total,
        next_cursor,
    }
}

pub(crate) async fn handle_approve(
    State(state): State<AppState>,
    StrictJson(req): StrictJson<HumanApproveRequest>,
) -> Result<Json<ApproveOutcome>, HttpError> {
    let now_ms = state.now_ms();
    let outcome = state
        .writer
        .run(Priority::High, move |truth| {
            truth.approve_with_expected_state(
                &req.memory_id,
                &req.version_id,
                &req.content_hash,
                req.supersede_decision.as_ref(),
                req.reason.as_deref(),
                req.expected_state.as_ref(),
                now_ms,
            )
        })
        .await
        .map_err(|err| HttpError::from_writer(&err))?;

    if let ApproveOutcome::Approved { commit_seq, .. } = &outcome {
        state.record_api_write_seq(*commit_seq);
        state.reflect.wake();
    }
    Ok(Json(outcome))
}

pub(crate) async fn handle_dismiss(
    State(state): State<AppState>,
    StrictJson(req): StrictJson<HumanDismissRequest>,
) -> Result<Json<DismissOutcome>, HttpError> {
    let now_ms = state.now_ms();
    let outcome = state
        .writer
        .run(Priority::High, move |truth| {
            truth.dismiss_with_expected_state(
                &req.memory_id,
                &req.version_id,
                req.reason.as_deref(),
                req.expected_state.as_ref(),
                now_ms,
            )
        })
        .await
        .map_err(|err| HttpError::from_writer(&err))?;

    if let DismissOutcome::Dismissed { commit_seq, .. } = &outcome {
        state.record_api_write_seq(*commit_seq);
        state.reflect.wake();
    }
    Ok(Json(outcome))
}

pub(crate) async fn handle_dismiss_session(
    State(state): State<AppState>,
    StrictJson(req): StrictJson<HumanDismissSessionRequest>,
) -> Result<Json<BatchDismissOutcome>, HttpError> {
    let now_ms = state.now_ms();
    let outcome = state
        .writer
        .run(Priority::High, move |truth| {
            truth.dismiss_by_session(
                &req.provider,
                &req.native_session_id,
                req.reason.as_deref(),
                now_ms,
            )
        })
        .await
        .map_err(|err| HttpError::from_writer(&err))?;

    if let BatchDismissOutcome::Completed {
        commit_seq: Some(seq),
        ..
    } = &outcome
    {
        state.record_api_write_seq(*seq);
        state.reflect.wake();
    }
    Ok(Json(outcome))
}

pub(crate) async fn handle_undo_session_plan(
    State(state): State<AppState>,
    StrictJson(req): StrictJson<HumanUndoSessionPlanRequest>,
) -> Result<Json<UndoSessionPlanOutcome>, HttpError> {
    let now_ms = state.now_ms();
    let outcome = state
        .readers
        .with_truth(move |truth| {
            truth.plan_undo_session(&req.provider, &req.native_session_id, now_ms)
        })
        .await
        .map_err(|err| state.map_read_error(err))?;

    Ok(Json(outcome))
}

pub(crate) async fn handle_undo_session(
    State(state): State<AppState>,
    StrictJson(req): StrictJson<HumanUndoSessionRequest>,
) -> Result<Json<UndoSessionOutcome>, HttpError> {
    let send_guard = state.reflect.pause_sending_and_cancel();
    let stop_wait = send_guard.stop_wait();
    let now_ms = state.now_ms();
    let outcome = state
        .writer
        .run(Priority::High, move |truth| {
            let _send_guard = send_guard;
            truth.undo_session(
                &req.provider,
                &req.native_session_id,
                &req.plan_token,
                req.reason.as_deref(),
                now_ms,
            )
        })
        .await
        .map_err(|err| HttpError::from_writer(&err))?;

    if let UndoSessionOutcome::Undone(ref report) = outcome {
        if let Some(seq) = report.commit_seq {
            state.record_api_write_seq(seq);
        }
        let _ = stop_wait.wait().await;
    }
    Ok(Json(outcome))
}

pub(crate) async fn handle_revoke(
    State(state): State<AppState>,
    StrictJson(req): StrictJson<HumanRevokeRequest>,
) -> Result<Json<RevokeOutcome>, HttpError> {
    let now_ms = state.now_ms();
    let outcome = state
        .writer
        .run(Priority::High, move |truth| {
            truth.revoke_with_expected_state(
                &req.memory_id,
                req.reason.as_deref(),
                req.expected_state.as_ref(),
                now_ms,
            )
        })
        .await
        .map_err(|err| HttpError::from_writer(&err))?;

    if let RevokeOutcome::Revoked { commit_seq, .. } = &outcome {
        state.record_api_write_seq(*commit_seq);
    }
    Ok(Json(outcome))
}

pub(crate) async fn handle_archive(
    State(state): State<AppState>,
    StrictJson(req): StrictJson<HumanArchiveRequest>,
) -> Result<Json<ArchiveOutcome>, HttpError> {
    let send_guard = state.reflect.pause_sending_and_cancel();
    let stop_wait = send_guard.stop_wait();
    let now_ms = state.now_ms();
    let store_req = ArchiveRequest {
        memory_id: req.memory_id,
        actor: WriteActor::Human,
        expected_version: req.expected_version,
        reason: req.reason,
    };
    let expected_state = req.expected_state;

    let outcome = state
        .writer
        .run(Priority::High, move |truth| {
            let _send_guard = send_guard;
            truth.archive_with_expected_state(&store_req, expected_state.as_ref(), now_ms)
        })
        .await
        .map_err(|err| HttpError::from_writer(&err))?;

    match &outcome {
        ArchiveOutcome::Archived { commit_seq, .. }
        | ArchiveOutcome::ProposedArchive { commit_seq, .. } => {
            state.record_api_write_seq(*commit_seq);
            let _ = stop_wait.wait().await;
        }
        _ => {}
    }
    Ok(Json(outcome))
}

pub(crate) async fn handle_restore(
    State(state): State<AppState>,
    StrictJson(req): StrictJson<HumanRestoreRequest>,
) -> Result<Json<RestoreOutcome>, HttpError> {
    let now_ms = state.now_ms();
    let outcome = state
        .writer
        .run(Priority::High, move |truth| {
            truth.restore_with_expected_state(
                &req.memory_id,
                req.reason.as_deref(),
                req.expected_state.as_ref(),
                now_ms,
            )
        })
        .await
        .map_err(|err| HttpError::from_writer(&err))?;

    if let RestoreOutcome::Restored { commit_seq, .. } = &outcome {
        state.record_api_write_seq(*commit_seq);
    }
    Ok(Json(outcome))
}

pub(crate) async fn handle_pin(
    State(state): State<AppState>,
    StrictJson(req): StrictJson<HumanPinRequest>,
) -> Result<Json<PinOutcome>, HttpError> {
    let now_ms = state.now_ms();
    let outcome = state
        .writer
        .run(Priority::High, move |truth| {
            truth.pin_with_expected_state(
                &req.memory_id,
                req.reason.as_deref(),
                req.expected_state.as_ref(),
                now_ms,
            )
        })
        .await
        .map_err(|err| HttpError::from_writer(&err))?;

    if let PinOutcome::Pinned { commit_seq, .. } = &outcome {
        state.record_api_write_seq(*commit_seq);
    }
    Ok(Json(outcome))
}

pub(crate) async fn handle_unpin(
    State(state): State<AppState>,
    StrictJson(req): StrictJson<HumanUnpinRequest>,
) -> Result<Json<UnpinOutcome>, HttpError> {
    let now_ms = state.now_ms();
    let outcome = state
        .writer
        .run(Priority::High, move |truth| {
            truth.unpin_with_expected_state(
                &req.memory_id,
                req.reason.as_deref(),
                req.expected_state.as_ref(),
                now_ms,
            )
        })
        .await
        .map_err(|err| HttpError::from_writer(&err))?;

    if let UnpinOutcome::Unpinned { commit_seq, .. } = &outcome {
        state.record_api_write_seq(*commit_seq);
    }
    Ok(Json(outcome))
}

pub(crate) async fn handle_dismiss_archive(
    State(state): State<AppState>,
    StrictJson(req): StrictJson<HumanDismissArchiveRequest>,
) -> Result<Json<DismissArchiveOutcome>, HttpError> {
    let now_ms = state.now_ms();
    let outcome = state
        .writer
        .run(Priority::High, move |truth| {
            truth.dismiss_archive_with_expected_state(
                &req.memory_id,
                req.reason.as_deref(),
                req.expected_state.as_ref(),
                now_ms,
            )
        })
        .await
        .map_err(|err| HttpError::from_writer(&err))?;

    if let DismissArchiveOutcome::Dismissed { commit_seq, .. } = &outcome {
        state.record_api_write_seq(*commit_seq);
    }
    Ok(Json(outcome))
}

pub(crate) async fn handle_recall(
    State(state): State<AppState>,
    StrictJson(req): StrictJson<HumanRecallRequest>,
) -> Result<Json<RecallOutcome>, HttpError> {
    let (recall_req, caller_raw) = req.into_recall_and_caller();
    let caller = state.resolve_caller_identity(caller_raw.as_ref())?;
    let outcome = execute_recall(
        &state,
        DaemonRecallInput {
            queries: recall_req.queries,
            layer: recall_req.layer,
            project: RecallProjectSpec::Filter {
                filter: recall_req.projects,
                caller,
            },
            after: recall_req.after,
            before: recall_req.before,
            as_of: recall_req.as_of,
            include_human_only_states: recall_req.include_human_only_states,
            exclude_session: recall_req.exclude_session,
            limit: recall_req.limit,
            cursor: recall_req.cursor,
        },
    )
    .await?;

    Ok(Json(outcome))
}

pub(crate) async fn handle_open(
    State(state): State<AppState>,
    StrictJson(req): StrictJson<HumanOpenRequest>,
) -> Result<Json<OpenOutcome>, HttpError> {
    let now_ms = state.now_ms();
    let outcome = state
        .readers
        .with_truth(move |truth| {
            execute_open_target(truth, req.target, req.include_human_only_states, now_ms)
        })
        .await
        .map_err(|err| state.map_read_error(err))?;

    Ok(Json(outcome))
}

pub(crate) async fn handle_bootstrap(
    State(state): State<AppState>,
    StrictJson(req): StrictJson<HumanBootstrapRequest>,
) -> Result<Json<BootstrapResponse>, HttpError> {
    let budget = resolve_bootstrap_budget(req.token_budget)?;
    let now_ms = state.now_ms();
    let project_id = req.project_id;
    let query_pid = project_id.clone();

    let entries = state
        .readers
        .with_truth(move |truth| {
            truth.query_bootstrap_candidates(
                &BootstrapQuery {
                    project_id: query_pid,
                },
                now_ms,
            )
        })
        .await
        .map_err(|err| state.map_read_error(err))?;

    let text = render_bootstrap(&entries, budget, now_ms);
    let estimated_tokens = estimate_tokens(&text);

    Ok(Json(BootstrapResponse {
        text,
        project_id,
        estimated_tokens,
    }))
}

pub(crate) async fn handle_page(
    State(state): State<AppState>,
    StrictJson(req): StrictJson<HumanPageRequest>,
) -> Result<Json<PageResponse>, HttpError> {
    let caller_raw = CallerIdentity {
        cwd: req.cwd,
        git_remote: req.git_remote,
        git_common_dir: req.git_common_dir,
    };
    let identity = state
        .resolve_caller_identity(Some(&caller_raw))?
        .unwrap_or_default();
    let now_ms = state.now_ms();
    let selector = req.project;
    let selector_for_read = selector.clone();

    let snapshot = state
        .readers
        .with_truth(move |truth| {
            let project_id = match selector_for_read {
                BootstrapProjectSelector::Global => None,
                BootstrapProjectSelector::Id(pid) => Some(pid),
                BootstrapProjectSelector::Current => truth.find_project(&identity)?,
            };
            truth.query_page_snapshot(project_id.as_ref(), now_ms, true)
        })
        .await
        .map_err(|err| state.map_read_error(err))?;

    let target = build_page_target(
        &selector,
        snapshot.project_id.as_ref(),
        snapshot.project_name.as_deref(),
    );
    let rendered = render_page_human(&snapshot.entries, &target, snapshot.pending_reviews, now_ms);

    Ok(Json(PageResponse {
        text: rendered.text,
        project_id: snapshot.project_id,
        project_name: snapshot.project_name,
        entry_count: rendered.entry_count,
        pending_reviews: Some(snapshot.pending_reviews),
        estimated_tokens: rendered.estimated_tokens,
    }))
}

pub(crate) async fn handle_agent_bootstrap(
    State(state): State<AppState>,
    StrictJson(req): StrictJson<AgentBootstrapRequest>,
) -> Result<Json<BootstrapResponse>, HttpError> {
    let resp = agent::run_agent_bootstrap(&state, req, false).await?;
    Ok(Json(resp))
}

pub(crate) async fn handle_agent_recall(
    State(state): State<AppState>,
    StrictJson(req): StrictJson<AgentRecallRequest>,
) -> Result<Json<RecallOutcome>, HttpError> {
    let outcome = agent::run_agent_recall(&state, req).await?;
    Ok(Json(outcome))
}

pub(crate) async fn handle_access(
    State(state): State<AppState>,
    StrictJson(_req): StrictJson<EmptyRequest>,
) -> Json<AccessPolicy> {
    Json(state.access_policy())
}

pub(crate) async fn handle_access_set(
    State(state): State<AppState>,
    StrictJson(req): StrictJson<HumanAccessSetRequest>,
) -> Result<Json<AccessPolicy>, HttpError> {
    if req.agent_mode.is_none() && req.require_terminal.is_none() {
        return Err(HttpError::bad_request(
            "at least one access policy field must be specified",
        ));
    }
    let send_guard = (req.agent_mode == Some(AgentAccessMode::HumanOnly))
        .then(|| state.reflect.pause_sending_and_cancel());
    let mut stop_wait = send_guard
        .as_ref()
        .map(crate::reflect_thread::ReflectSendPauseGuard::stop_wait)
        .unwrap_or_default();
    let now_ms = state.now_ms();
    let policy_cell = Arc::clone(&state.access_policy);
    let reflect = state.reflect.clone();
    let (updated, extra_wait) = state
        .writer
        .run(Priority::High, move |truth| {
            let _send_guard = send_guard;
            let next = truth.set_access_policy(req.agent_mode, req.require_terminal, now_ms)?;
            policy_cell.set(next);
            let extra = if next.agent_mode == AgentAccessMode::HumanOnly {
                Some(reflect.cancel_in_flight_and_wake())
            } else {
                reflect.wake();
                None
            };
            Ok((next, extra))
        })
        .await
        .map_err(|err| HttpError::from_writer(&err))?;

    if let Some(extra) = extra_wait {
        stop_wait = stop_wait.merge(extra);
    }
    if updated.agent_mode == AgentAccessMode::HumanOnly {
        let _ = stop_wait.wait().await;
    }

    Ok(Json(updated))
}

pub(crate) async fn handle_embedding(
    State(state): State<AppState>,
    StrictJson(_req): StrictJson<EmptyRequest>,
) -> Json<EmbeddingStatus> {
    Json(state.vectors.status())
}

pub(crate) async fn handle_embedding_reload(
    State(state): State<AppState>,
    StrictJson(_req): StrictJson<EmptyRequest>,
) -> Json<EmbeddingStatus> {
    Json(state.vectors.reload().await)
}

pub(crate) async fn handle_embedding_consent(
    State(state): State<AppState>,
    StrictJson(req): StrictJson<HumanEmbeddingConsentRequest>,
) -> Result<Json<HumanEmbeddingConsentResponse>, HttpError> {
    let outcome = state
        .readers
        .with_truth(move |truth| {
            let consent_state = truth.embedding_consent()?;
            let mut validation_err: Option<ConsentValidationError> = None;

            let (resolved_projects, allowed_set, include_events) = if let Some(ref project_ids) =
                req.project_ids
            {
                match validate_consent_projects(truth, project_ids) {
                    Ok(summaries) => {
                        let set: BTreeSet<String> = summaries
                            .iter()
                            .map(|p| p.project_id.as_str().to_owned())
                            .collect();
                        (summaries, set, req.include_events)
                    }
                    Err(err) => {
                        validation_err = Some(err);
                        (Vec::new(), BTreeSet::new(), false)
                    }
                }
            } else if req.cwd.is_some() || req.git_remote.is_some() || req.git_common_dir.is_some()
            {
                let identity = ProjectIdentity {
                    name: None,
                    git_remote: req.git_remote.clone(),
                    git_common_dir: req.git_common_dir.clone(),
                    t3_workspace: None,
                    cwd: req.cwd.clone(),
                };
                if let Some(pid) = truth.find_project(&identity)? {
                    match validate_consent_projects(truth, &[pid]) {
                        Ok(summaries) => {
                            let set: BTreeSet<String> = summaries
                                .iter()
                                .map(|p| p.project_id.as_str().to_owned())
                                .collect();
                            (summaries, set, req.include_events)
                        }
                        Err(err) => {
                            validation_err = Some(err);
                            (Vec::new(), BTreeSet::new(), false)
                        }
                    }
                } else {
                    (Vec::new(), BTreeSet::new(), req.include_events)
                }
            } else if let Some(ref active) = consent_state.active {
                let all_projects = truth.list_projects()?;
                let by_id: HashMap<String, _> = all_projects
                    .into_iter()
                    .map(|p| (p.project_id.as_str().to_owned(), p))
                    .collect();
                let summaries: Vec<_> = active
                    .allowed_projects
                    .iter()
                    .filter_map(|pid| by_id.get(pid.as_str()).cloned())
                    .collect();
                let set: BTreeSet<String> = active
                    .allowed_projects
                    .iter()
                    .map(|p| p.as_str().to_owned())
                    .collect();
                (summaries, set, active.include_events)
            } else {
                (Vec::new(), BTreeSet::new(), false)
            };

            if let Some(err) = validation_err {
                return Ok(Err(err));
            }

            let scope_stats = if allowed_set.is_empty() {
                EgressScopeStats::default()
            } else {
                compute_egress_scope_stats(truth, &allowed_set, include_events)?
            };

            Ok(Ok(HumanEmbeddingConsentResponse {
                consent: consent_state.active,
                revision: consent_state.revision,
                resolved_projects,
                stats: scope_stats,
            }))
        })
        .await
        .map_err(|err| state.map_read_error(err))?;

    match outcome {
        Ok(resp) => Ok(Json(resp)),
        Err(err) => Err(map_consent_validation_error(&err)),
    }
}

pub(crate) async fn handle_embedding_consent_set(
    State(state): State<AppState>,
    StrictJson(req): StrictJson<HumanEmbeddingConsentSetRequest>,
) -> Result<Json<EmbeddingConsent>, HttpError> {
    let now_ms = state.now_ms();
    let vectors = state.vectors.clone();
    let res = state
        .writer
        .run(Priority::High, move |truth| {
            match truth.set_embedding_consent(&req, now_ms) {
                Ok(consent) => {
                    vectors.notify_consent_updated(consent.revision);
                    Ok(Ok(consent))
                }
                Err(err) => Ok(Err(err)),
            }
        })
        .await
        .map_err(|err| HttpError::from_writer(&err))?;

    match res {
        Ok(consent) => {
            state.vectors.sync_consent_applied().await;
            Ok(Json(consent))
        }
        Err(err) => Err(map_consent_validation_error(&err)),
    }
}

pub(crate) async fn handle_embedding_consent_revoke(
    State(state): State<AppState>,
    StrictJson(_req): StrictJson<EmptyRequest>,
) -> Result<Json<EmbeddingConsentState>, HttpError> {
    let now_ms = state.now_ms();
    let vectors = state.vectors.clone();
    let revoked = state
        .writer
        .run(Priority::High, move |truth| {
            let next = truth.revoke_embedding_consent(now_ms)?;
            vectors.notify_consent_revoked(next.revision);
            Ok(next)
        })
        .await
        .map_err(|err| HttpError::from_writer(&err))?;

    state.vectors.sync_consent_applied().await;
    Ok(Json(revoked))
}

pub(crate) async fn handle_embedding_projects(
    State(state): State<AppState>,
    StrictJson(_req): StrictJson<EmptyRequest>,
) -> Result<Json<HumanEmbeddingProjectsResponse>, HttpError> {
    let resp = state
        .readers
        .with_truth(list_embedding_projects)
        .await
        .map_err(|err| state.map_read_error(err))?;
    Ok(Json(resp))
}

#[allow(clippy::too_many_lines)]
pub(crate) async fn handle_reflect(
    State(state): State<AppState>,
    StrictJson(req): StrictJson<HumanReflectRequest>,
) -> Result<Json<HumanReflectResponse>, HttpError> {
    let reflect = state.reflect.clone();
    let now_ms = state.now_ms();
    let choice = reflect.current_choice();
    let run_dir = reflect.reflect_run_dir().to_owned();

    let result = state
        .readers
        .with_truth(move |truth| {
            let status = reflect.status_from_truth(truth)?;
            let Some(preview_req) = req.preview else {
                return Ok(Ok(HumanReflectResponse {
                    status,
                    preview: None,
                }));
            };

            let ReflectChoice::Enabled(selection) = choice else {
                return Ok(Err(HttpError::bad_request(
                    "background reflection is not configured",
                )));
            };

            // Select requested sources (or all configured sources when omitted).
            let chosen_providers: Vec<SourceProvider> = match preview_req.sources {
                Some(list) => {
                    if list.is_empty() {
                        return Ok(Err(HttpError::bad_request(
                            "at least one reflection source is required",
                        )));
                    }
                    let mut seen = BTreeSet::new();
                    let mut uniq = Vec::with_capacity(list.len());
                    for p in list {
                        if seen.insert(p) {
                            uniq.push(p);
                        }
                    }
                    uniq
                }
                None => selection.sources().keys().copied().collect(),
            };

            let mut preview_sources = Vec::with_capacity(chosen_providers.len());
            let mut provider_set = HashSet::with_capacity(chosen_providers.len());
            let mut additional_party_sources = Vec::new();
            let mut additional_party_set = HashSet::new();
            for provider in chosen_providers {
                let Some(cfg) = selection.get(provider) else {
                    return Ok(Err(HttpError::bad_request(
                        "requested source is not configured under [reflect]",
                    )));
                };
                if cfg.is_additional_party_for(provider) {
                    additional_party_sources.push(provider);
                    additional_party_set.insert(provider);
                }
                provider_set.insert(provider);
                preview_sources.push(ReflectConsentSource {
                    provider,
                    engine_id: cfg.engine_id(),
                    engine_kind: cfg.kind(),
                    destination: cfg.destination(),
                    model: cfg.effective_model().to_owned(),
                });
            }

            // Resolve candidate projects identically to `handle_embedding_consent`.
            let (resolved_projects, allowed_set) =
                if let Some(ref project_ids) = preview_req.project_ids {
                    match validate_consent_projects(truth, project_ids) {
                        Ok(summaries) => {
                            let set: BTreeSet<String> = summaries
                                .iter()
                                .map(|p| p.project_id.as_str().to_owned())
                                .collect();
                            (summaries, set)
                        }
                        Err(err) => return Ok(Err(map_consent_validation_error(&err))),
                    }
                } else if preview_req.cwd.is_some()
                    || preview_req.git_remote.is_some()
                    || preview_req.git_common_dir.is_some()
                {
                    let identity = ProjectIdentity {
                        name: None,
                        git_remote: preview_req.git_remote.clone(),
                        git_common_dir: preview_req.git_common_dir.clone(),
                        t3_workspace: None,
                        cwd: preview_req.cwd.clone(),
                    };
                    if let Some(pid) = truth.find_project(&identity)? {
                        match validate_consent_projects(truth, &[pid]) {
                            Ok(summaries) => {
                                let set: BTreeSet<String> = summaries
                                    .iter()
                                    .map(|p| p.project_id.as_str().to_owned())
                                    .collect();
                                (summaries, set)
                            }
                            Err(err) => return Ok(Err(map_consent_validation_error(&err))),
                        }
                    } else {
                        (Vec::new(), BTreeSet::new())
                    }
                } else if let Some(ref active) = status.consent {
                    let all_projects = truth.list_projects()?;
                    let by_id: HashMap<String, _> = all_projects
                        .into_iter()
                        .map(|p| (p.project_id.as_str().to_owned(), p))
                        .collect();
                    let summaries: Vec<_> = active
                        .allowed_projects
                        .iter()
                        .filter_map(|pid| by_id.get(pid.as_str()).cloned())
                        .collect();
                    let set: BTreeSet<String> = active
                        .allowed_projects
                        .iter()
                        .map(|p| p.as_str().to_owned())
                        .collect();
                    (summaries, set)
                } else {
                    (Vec::new(), BTreeSet::new())
                };

            let scope_stats = if allowed_set.is_empty() {
                siltbed_store::ReflectPreviewScopeStats::default()
            } else {
                truth.preview_reflect_scope(
                    &provider_set,
                    &additional_party_set,
                    &allowed_set,
                    preview_req.include_backlog,
                    now_ms,
                    REFLECT_MAX_SESSION_FAILURES,
                    Some(&run_dir),
                )?
            };

            let additional_party_projects = if additional_party_sources.is_empty() {
                Vec::new()
            } else {
                resolved_projects
                    .iter()
                    .map(|p| ReflectAdditionalPartyProject {
                        project_id: p.project_id.clone(),
                        name: p.name.clone(),
                        sources: additional_party_sources.clone(),
                        sessions: scope_stats
                            .additional_party_sessions_by_project
                            .get(p.project_id.as_str())
                            .copied()
                            .unwrap_or(0),
                    })
                    .collect()
            };

            Ok(Ok(HumanReflectResponse {
                status,
                preview: Some(ReflectConsentPreview {
                    sources: preview_sources,
                    additional_party_sources,
                    resolved_projects,
                    include_backlog: preview_req.include_backlog,
                    sessions: scope_stats.sessions,
                    chars: scope_stats.chars,
                    additional_party_projects,
                }),
            }))
        })
        .await
        .map_err(|err| state.map_read_error(err))?;

    result.map(Json)
}

pub(crate) async fn handle_reflect_consent_set(
    State(state): State<AppState>,
    StrictJson(req): StrictJson<HumanReflectConsentSetRequest>,
) -> Result<Json<ReflectConsent>, HttpError> {
    if req.sources.is_empty() {
        return Err(HttpError::bad_request(
            "at least one reflection source is required",
        ));
    }

    let ReflectChoice::Enabled(selection) = state.reflect.current_choice() else {
        return Err(HttpError::new(
            StatusCode::CONFLICT,
            error_codes::REFLECT_ENGINE_MISMATCH,
            "reflection configuration does not match requested engine_id",
        ));
    };

    let mut seen = BTreeSet::new();
    let mut store_sources = Vec::with_capacity(req.sources.len());
    for entry in req.sources {
        if !seen.insert(entry.provider) {
            return Err(HttpError::bad_request("duplicate reflection source"));
        }
        let Some(cfg) = selection.get(entry.provider) else {
            return Err(HttpError::new(
                StatusCode::CONFLICT,
                error_codes::REFLECT_ENGINE_MISMATCH,
                "reflection source is not configured in daemon",
            ));
        };
        let live_id = cfg.engine_id();
        if live_id != entry.engine_id {
            return Err(HttpError::new(
                StatusCode::CONFLICT,
                error_codes::REFLECT_ENGINE_MISMATCH,
                "reflection engine_id does not match current daemon configuration",
            ));
        }
        store_sources.push(ReflectConsentSource {
            provider: entry.provider,
            engine_id: live_id,
            engine_kind: cfg.kind(),
            destination: cfg.destination(),
            model: cfg.effective_model().to_owned(),
        });
    }

    let store_req = ReflectConsentSetRequest {
        sources: store_sources,
        project_ids: req.project_ids,
        include_backlog: req.include_backlog,
        expected_revision: Some(req.expected_revision),
    };
    let now_ms = state.now_ms();
    let reflect = state.reflect.clone();
    let res = state
        .writer
        .run(Priority::High, move |truth| {
            match truth.set_reflect_consent(&store_req, now_ms) {
                Ok(consent) => {
                    let stop_wait = reflect.notify_consent_updated();
                    let _ = reflect.status_from_truth(truth);
                    Ok(Ok((consent, stop_wait)))
                }
                Err(err) => Ok(Err(err)),
            }
        })
        .await
        .map_err(|err| HttpError::from_writer(&err))?;

    match res {
        Ok((consent, stop_wait)) => {
            let _ = stop_wait.wait().await;
            Ok(Json(consent))
        }
        Err(err) => Err(map_reflect_consent_validation_error(&err)),
    }
}

pub(crate) async fn handle_reflect_consent_revoke(
    State(state): State<AppState>,
    StrictJson(_req): StrictJson<EmptyRequest>,
) -> Result<Json<ReflectConsentState>, HttpError> {
    // Pause new reflect sends and cancel any in-flight run atomically BEFORE queueing on writer.
    let send_guard = state.reflect.pause_sending_and_cancel();
    let stop_wait = send_guard.stop_wait();
    let now_ms = state.now_ms();
    let reflect = state.reflect.clone();
    let (revoked, extra_wait) = state
        .writer
        .run(Priority::High, move |truth| {
            let _send_guard = send_guard;
            let next = truth.revoke_reflect_consent(now_ms)?;
            let extra = reflect.notify_consent_revoked();
            let _ = reflect.status_from_truth(truth);
            Ok((next, extra))
        })
        .await
        .map_err(|err| HttpError::from_writer(&err))?;

    let _ = stop_wait.merge(extra_wait).wait().await;
    Ok(Json(revoked))
}

pub(crate) async fn handle_reflect_run(
    State(state): State<AppState>,
    StrictJson(_req): StrictJson<EmptyRequest>,
) -> Json<HumanReflectRunResponse> {
    let (accepted, status) = state.reflect.run_now().await;
    Json(HumanReflectRunResponse { accepted, status })
}

pub(crate) async fn handle_reflect_reload(
    State(state): State<AppState>,
    StrictJson(_req): StrictJson<EmptyRequest>,
) -> Json<ReflectStatus> {
    Json(state.reflect.reload().await)
}

fn map_reflect_consent_validation_error(err: &ReflectConsentValidationError) -> HttpError {
    match err {
        ReflectConsentValidationError::NoSources => {
            HttpError::bad_request("at least one reflection source is required")
        }
        ReflectConsentValidationError::DuplicateSource(_) => {
            HttpError::bad_request("duplicate reflection source")
        }
        ReflectConsentValidationError::InvalidEngineId => {
            HttpError::bad_request("invalid reflection engine_id")
        }
        ReflectConsentValidationError::InvalidDestination => {
            HttpError::bad_request("invalid reflection destination")
        }
        ReflectConsentValidationError::InvalidModel => {
            HttpError::bad_request("invalid reflection model")
        }
        ReflectConsentValidationError::NoProjects => {
            HttpError::bad_request("at least one eligible project must be specified")
        }
        ReflectConsentValidationError::ProjectNotFound(_) => {
            HttpError::bad_request("referenced project does not exist")
        }
        ReflectConsentValidationError::ProjectNotEligible { reason, .. } => {
            HttpError::bad_request(reason)
        }
        ReflectConsentValidationError::ConsentChanged => HttpError::new(
            StatusCode::CONFLICT,
            error_codes::CONSENT_CHANGED,
            "reflection consent changed before write",
        ),
        ReflectConsentValidationError::Store(_) => HttpError::internal(),
    }
}

fn map_consent_validation_error(err: &ConsentValidationError) -> HttpError {
    match err {
        ConsentValidationError::InvalidSpecId => HttpError::bad_request("invalid spec_id"),
        ConsentValidationError::InvalidEndpoint => HttpError::bad_request("invalid endpoint"),
        ConsentValidationError::InvalidModel => HttpError::bad_request("invalid model"),
        ConsentValidationError::NoProjects => {
            HttpError::bad_request("at least one eligible project must be specified")
        }
        ConsentValidationError::ProjectNotFound(_) => {
            HttpError::bad_request("referenced project does not exist")
        }
        ConsentValidationError::ProjectNotEligible { reason, .. } => HttpError::bad_request(reason),
        ConsentValidationError::ConsentChanged => HttpError::new(
            StatusCode::CONFLICT,
            error_codes::CONSENT_CHANGED,
            "embedding consent changed before write",
        ),
        ConsentValidationError::Store(_) => HttpError::internal(),
    }
}

pub(crate) async fn handle_sources(
    State(state): State<AppState>,
    StrictJson(_req): StrictJson<EmptyRequest>,
) -> Result<Json<HumanSourcesResponse>, HttpError> {
    let (settings, counts_by_provider) = state
        .readers
        .with_truth(|truth| Ok((truth.source_settings()?, truth.source_stats()?)))
        .await
        .map_err(|err| state.map_read_error(err))?;

    let errors = state.collector.source_errors();
    let sources = SOURCES
        .iter()
        .map(|desc| {
            let setting = settings
                .iter()
                .find(|s| s.provider == desc.provider_id)
                .cloned()
                .unwrap_or_else(|| SourceSetting::default_for(desc.provider_id));
            build_source_status_item(
                desc.provider_id,
                desc.display_name,
                &setting,
                &state.homes,
                counts_by_provider.get(desc.provider_id),
                errors
                    .iter()
                    .filter(|e| e.provider == desc.provider_id)
                    .count(),
            )
        })
        .collect();

    Ok(Json(HumanSourcesResponse { sources }))
}

pub(crate) async fn handle_source_set(
    State(state): State<AppState>,
    StrictJson(req): StrictJson<HumanSourceSetRequest>,
) -> Result<Json<SourceStatusItem>, HttpError> {
    let Some(provider) = SourceProvider::parse_cli(&req.provider) else {
        return Err(HttpError::bad_request(
            "unknown conversation source provider",
        ));
    };
    validate_source_set_request(req.action, req.root_dir.as_deref())?;

    let now_ms = state.now_ms();
    let home = state.home.clone();
    let homes = state.homes.clone();
    let paths = state.paths.clone();
    let action = req.action;
    let raw_dir = req.root_dir;

    let res = state
        .writer
        .run(Priority::High, move |truth| {
            truth.update_source_setting_atomic(|current| {
                compute_next_source_setting(
                    provider,
                    action,
                    raw_dir.as_deref(),
                    now_ms,
                    home.as_deref(),
                    &paths,
                    &homes,
                    current,
                )
            })
        })
        .await
        .map_err(|err| HttpError::from_writer(&err))?;

    let (updated, all_settings) = match res {
        Ok(pair) => pair,
        Err((code, msg)) => return Err(HttpError::new(StatusCode::BAD_REQUEST, code, msg)),
    };

    let trigger_round = match action {
        SourceSetAction::Disable => false,
        SourceSetAction::Enable => true,
        SourceSetAction::SetDir | SourceSetAction::ResetDir => updated.enabled,
    };
    state
        .collector
        .notify_settings_changed(&all_settings, trigger_round);

    let counts_by_provider = state
        .readers
        .with_truth(siltbed_store::TruthStore::source_stats)
        .await
        .map_err(|err| state.map_read_error(err))?;
    let errors = state.collector.source_errors();
    let item = build_source_status_item(
        provider.as_str(),
        provider.display_name(),
        &updated,
        &state.homes,
        counts_by_provider.get(provider.as_str()),
        errors
            .iter()
            .filter(|e| e.provider == provider.as_str())
            .count(),
    );

    Ok(Json(item))
}

fn validate_source_set_request(
    action: SourceSetAction,
    root_dir: Option<&str>,
) -> Result<(), HttpError> {
    match action {
        SourceSetAction::SetDir if root_dir.is_none() => Err(HttpError::bad_request(
            "root_dir is required for set_dir action",
        )),
        SourceSetAction::Enable | SourceSetAction::Disable | SourceSetAction::ResetDir
            if root_dir.is_some() =>
        {
            Err(HttpError::bad_request(
                "root_dir is only valid for set_dir action",
            ))
        }
        _ => Ok(()),
    }
}

#[allow(clippy::too_many_arguments)]
fn compute_next_source_setting(
    provider: SourceProvider,
    action: SourceSetAction,
    raw_dir: Option<&str>,
    now_ms: i64,
    home: Option<&Path>,
    paths: &SiltbedPaths,
    homes: &VendorHomes,
    current: &[SourceSetting],
) -> Result<SourceSetting, (&'static str, &'static str)> {
    let existing = current
        .iter()
        .find(|s| s.provider == provider.as_str())
        .cloned()
        .unwrap_or_else(|| SourceSetting::default_for(provider.as_str()));
    match action {
        SourceSetAction::Enable => Ok(SourceSetting {
            enabled: true,
            updated_at: now_ms,
            ..existing
        }),
        SourceSetAction::Disable => Ok(SourceSetting {
            enabled: false,
            updated_at: now_ms,
            ..existing
        }),
        SourceSetAction::SetDir => {
            let raw = raw_dir.ok_or((
                error_codes::SOURCE_DIR_INVALID,
                "root_dir is required for set_dir action",
            ))?;
            let canon = validate_source_root_dir(provider, raw, home, paths, homes, current)?;
            Ok(SourceSetting {
                root_dir: Some(canon),
                updated_at: now_ms,
                ..existing
            })
        }
        SourceSetAction::ResetDir => {
            if let Some(default_dir) = homes.root_for(provider.as_str()) {
                let default_norm = normalize_path_with_existing_prefix(default_dir);
                check_no_source_overlap(provider, &default_norm, homes, current)?;
            }
            Ok(SourceSetting {
                root_dir: None,
                updated_at: now_ms,
                ..existing
            })
        }
    }
}

fn build_source_status_item(
    provider: &str,
    display_name: &str,
    setting: &SourceSetting,
    homes: &VendorHomes,
    stats: Option<&SourceProviderStats>,
    error_count: usize,
) -> SourceStatusItem {
    let is_default_dir = setting.root_dir.is_none();
    let effective_path = setting
        .root_dir
        .as_deref()
        .map(PathBuf::from)
        .or_else(|| homes.root_for(provider).map(Path::to_path_buf));
    let dir_exists = effective_path
        .as_deref()
        .is_some_and(|p| fs::metadata(p).is_ok_and(|m| m.is_dir()));
    let root_dir = effective_path.map(|p| p.display().to_string());
    let stats = stats.cloned().unwrap_or_default();

    SourceStatusItem {
        provider: provider.to_owned(),
        display_name: display_name.to_owned(),
        enabled: setting.enabled,
        root_dir,
        is_default_dir,
        dir_exists,
        sessions: stats.sessions,
        events: stats.events,
        last_ok_at: stats.last_ok_at,
        error_count,
        updated_at: setting.updated_at,
    }
}

/// Validate a custom `root_dir` against every §8.4 rejection rule and return its canonical path,
/// with granular §17.3 error codes and unchanged human-readable messages.
fn validate_source_root_dir(
    provider: SourceProvider,
    raw: &str,
    home: Option<&Path>,
    paths: &SiltbedPaths,
    homes: &VendorHomes,
    current_settings: &[SourceSetting],
) -> Result<String, (&'static str, &'static str)> {
    if raw.is_empty() || raw.contains('\0') {
        return Err((
            error_codes::SOURCE_DIR_INVALID,
            "root_dir must be a non-empty absolute path",
        ));
    }
    let path = Path::new(raw);
    if !path.is_absolute() {
        return Err((
            error_codes::SOURCE_DIR_NOT_ABSOLUTE,
            "root_dir must be an absolute path",
        ));
    }
    let canon = fs::canonicalize(path).map_err(|err| {
        let code = if err.kind() == io::ErrorKind::PermissionDenied {
            error_codes::SOURCE_DIR_UNREADABLE
        } else {
            error_codes::SOURCE_DIR_NOT_FOUND
        };
        (code, "root_dir does not exist or cannot be canonicalized")
    })?;
    let meta = fs::metadata(&canon).map_err(|err| {
        let code = if err.kind() == io::ErrorKind::PermissionDenied {
            error_codes::SOURCE_DIR_UNREADABLE
        } else {
            error_codes::SOURCE_DIR_NOT_FOUND
        };
        (code, "root_dir cannot be inspected")
    })?;
    if !meta.is_dir() {
        return Err((
            error_codes::SOURCE_DIR_NOT_FOUND,
            "root_dir must be an existing directory",
        ));
    }
    fs::read_dir(&canon).map_err(|_| {
        (
            error_codes::SOURCE_DIR_UNREADABLE,
            "root_dir must be a readable directory",
        )
    })?;

    let canon_str = canon
        .to_str()
        .ok_or((
            error_codes::SOURCE_DIR_INVALID,
            "root_dir path must be valid UTF-8",
        ))?
        .to_owned();

    if canon.parent().is_none() {
        return Err((
            error_codes::SOURCE_DIR_TOO_BROAD,
            "root_dir cannot be the filesystem root '/'",
        ));
    }
    if let Some(home_dir) = home {
        let canon_home = normalize_path_with_existing_prefix(home_dir);
        if canon == canon_home {
            return Err((
                error_codes::SOURCE_DIR_TOO_BROAD,
                "root_dir cannot be the user home directory",
            ));
        }
    }
    let canon_siltbed = normalize_path_with_existing_prefix(paths.root());
    if canon == canon_siltbed
        || canon.starts_with(&canon_siltbed)
        || canon_siltbed.starts_with(&canon)
    {
        return Err((
            error_codes::SOURCE_DIR_TOO_BROAD,
            "root_dir cannot be SILTBED_HOME or any ancestor or descendant of it",
        ));
    }

    check_no_source_overlap(provider, &canon, homes, current_settings)?;
    Ok(canon_str)
}

fn check_no_source_overlap(
    target: SourceProvider,
    candidate: &Path,
    homes: &VendorHomes,
    current_settings: &[SourceSetting],
) -> Result<(), (&'static str, &'static str)> {
    for desc in SOURCES {
        if desc.provider_id == target.as_str() {
            continue;
        }
        let other_raw = current_settings
            .iter()
            .find(|s| s.provider == desc.provider_id)
            .and_then(|s| s.root_dir.as_deref())
            .map(PathBuf::from)
            .or_else(|| homes.root_for(desc.provider_id).map(Path::to_path_buf));
        let Some(other_raw) = other_raw else {
            continue;
        };
        let other = normalize_path_with_existing_prefix(&other_raw);
        if candidate == other || candidate.starts_with(&other) || other.starts_with(candidate) {
            return Err((
                error_codes::SOURCE_DIR_OVERLAP,
                "root_dir cannot match or overlap another source's directory",
            ));
        }
    }
    Ok(())
}

/// Canonicalize `path` if it exists, or canonicalize its longest existing ancestor and append the
/// remaining components so macOS symlinks (e.g. `/tmp` -> `/private/tmp`) compare consistently even
/// for default directories that have not been created yet.
fn normalize_path_with_existing_prefix(path: &Path) -> PathBuf {
    if let Ok(canon) = fs::canonicalize(path) {
        return canon;
    }
    let mut tail = Vec::new();
    let mut cur = path;
    while let Some(parent) = cur.parent() {
        if let Some(name) = cur.file_name() {
            tail.push(name.to_os_string());
        }
        if let Ok(mut base) = fs::canonicalize(parent) {
            for part in tail.into_iter().rev() {
                base.push(part);
            }
            return base;
        }
        cur = parent;
    }
    path.to_path_buf()
}

pub(crate) async fn handle_purge_plan(
    State(state): State<AppState>,
    StrictJson(req): StrictJson<HumanPurgePlanRequest>,
) -> Result<Json<HumanPurgePlanResponse>, HttpError> {
    let target = req.target;
    let (outcome, events_sharing_text) = state
        .readers
        .with_truth(move |truth| {
            let outcome = truth.plan_purge(&target)?;
            let sharing = match &outcome {
                PurgePlanOutcome::Planned(_) => count_events_sharing_text(truth, &target)?,
                PurgePlanOutcome::NotFound => None,
            };
            Ok((outcome, sharing))
        })
        .await
        .map_err(|err| state.map_read_error(err))?;

    Ok(Json(HumanPurgePlanResponse {
        outcome,
        events_sharing_text,
        token_binds_project_names: true,
    }))
}

pub(crate) async fn handle_purge(
    State(state): State<AppState>,
    StrictJson(req): StrictJson<HumanPurgeRequest>,
) -> Result<Json<HumanPurgeResponse>, HttpError> {
    // A received purge runs to the end even if the client disconnects while it is still waiting
    // for the maintenance lock: dropping this handler must not drop the request (§19.4).
    tokio::spawn(run_purge(state, req))
        .await
        .map_err(|_| HttpError::internal())?
        .map(Json)
}

async fn run_purge(
    state: AppState,
    req: HumanPurgeRequest,
) -> Result<HumanPurgeResponse, HttpError> {
    // Hold pause-sending guard and cancel any in-flight reflection BEFORE acquiring locks/writer.
    let send_guard = state.reflect.pause_sending_and_cancel();
    let stop_wait = send_guard.stop_wait();
    // Lock order (§3.13, §4.5): maintenance_lock -> writer job -> index_lock -> vectors_lock.
    let guard = state.maintenance.lock().await;
    let now_ms = state.now_ms();
    let paths = state.paths.clone();
    let index = state.index.clone();
    let vectors = state.vectors.clone();
    let writer_for_corrupt = state.writer.clone();

    let response = state
        .writer
        .run(Priority::High, move |truth| {
            let _send_guard = send_guard;
            let _guard = guard;
            let outcome = truth.purge_planned(&req.target, &req.plan_token, now_ms)?;
            let cleanup = if matches!(&outcome, PurgeOutcome::Purged(_)) {
                index.borrow_for_cleanup(|idx_opt| match idx_opt.as_mut() {
                    Some(idx) => vectors.borrow_for_cleanup(|vec_opt| {
                        match finish_purge(truth, idx, vec_opt, &paths, now_ms) {
                            Ok(report) => {
                                halt_if_cleanup_saw_corruption(&writer_for_corrupt, &report);
                                Some(report)
                            }
                            Err(err) => {
                                if let Some(reason) = err.corruption() {
                                    writer_for_corrupt.halt(reason);
                                }
                                warn!(
                                    code = store_error_code(&err),
                                    "finish_purge failed after purge commit"
                                );
                                Some(PurgeCleanupReport::preflight_check_failed())
                            }
                        }
                    }),
                    // Index not open yet: leave cleanup to startup/maintenance retry (§3.13).
                    None => None,
                })
            } else {
                None
            };
            Ok(HumanPurgeResponse { outcome, cleanup })
        })
        .await
        .map_err(|err| HttpError::from_writer(&err))?;

    if let PurgeOutcome::Purged(ref report) = response.outcome {
        if let Some(seq) = report.commit_seq {
            state.record_api_write_seq(seq);
        }
        let _ = stop_wait.wait().await;
    }

    Ok(response)
}

pub(crate) async fn handle_status(
    State(state): State<AppState>,
    StrictJson(_req): StrictJson<EmptyRequest>,
) -> Result<Json<DaemonStatus>, HttpError> {
    let (store, projects) = state
        .readers
        .with_truth(|truth| Ok((truth.store_status()?, truth.list_projects()?)))
        .await
        .map_err(|err| state.map_read_error(err))?;

    let idx = state.index.progress();
    let index_lag = idx
        .applied_seq
        .map(|applied| store.latest_seq.saturating_sub(applied));

    Ok(Json(DaemonStatus {
        version: env!("CARGO_PKG_VERSION").to_string(),
        rpc_version: RPC_VERSION,
        pid: state.pid,
        store,
        index_ready: idx.ready,
        index_applied_seq: idx.applied_seq,
        index_lag,
        writes_halted_reason: state.writer.halted_reason().map(str::to_string),
        source_errors: state.collector.source_errors(),
        projects,
        memory_imports: state.collector.memory_imports(),
        access_policy: Some(state.access_policy()),
        embedding: Some(state.vectors.status()),
    }))
}

fn maintenance_dir_error_code(err: &StoreError) -> &'static str {
    match err {
        StoreError::Io(io_err) if io_err.kind() == io::ErrorKind::PermissionDenied => {
            "permission_denied"
        }
        other => store_error_code(other),
    }
}

/// Read-only maintenance overview (`POST /v1/human/maintenance`, §19.1).
///
/// Deliberately does NOT acquire `state.maintenance.lock()` so it returns promptly even while a
/// long purge or backup is running. Directory read failures are isolated per directory and never
/// conflated with an empty list.
pub(crate) async fn handle_maintenance(
    State(state): State<AppState>,
    StrictJson(_req): StrictJson<EmptyRequest>,
) -> Result<Json<HumanMaintenanceResponse>, HttpError> {
    let paths = state.paths.clone();
    let (backups_res, quarantine_res) =
        tokio::task::spawn_blocking(move || (list_backups(&paths), list_quarantine_names(&paths)))
            .await
            .map_err(|_| HttpError::internal())?;

    let cleanup_pending_since = state
        .readers
        .with_truth(TruthStore::purge_cleanup_pending)
        .await
        .map_err(|err| state.map_read_error(err))?;

    let (backups, backups_total, backups_error) = match backups_res {
        Ok(list) => {
            let total = list.len();
            let items = list
                .into_iter()
                .take(MAX_MAINTENANCE_BACKUPS)
                .map(|b| MaintenanceBackupItem {
                    file_name: b.file_name,
                    timestamp_ms: b.timestamp_ms,
                    size_bytes: b.size_bytes,
                })
                .collect();
            (Some(items), Some(total), None)
        }
        Err(err) => {
            let code = maintenance_dir_error_code(&err);
            warn!(code, "maintenance backups directory read failed");
            (None, None, Some(code.to_string()))
        }
    };

    let (quarantine, quarantine_error) = match quarantine_res {
        Ok(names) => (Some(names), None),
        Err(err) => {
            let code = maintenance_dir_error_code(&err);
            warn!(code, "maintenance quarantine directory read failed");
            (None, Some(code.to_string()))
        }
    };

    Ok(Json(HumanMaintenanceResponse {
        backups,
        backups_total,
        backups_error,
        quarantine,
        quarantine_error,
        cleanup_pending_since,
    }))
}

pub(crate) async fn handle_backup(
    State(state): State<AppState>,
    StrictJson(req): StrictJson<HumanBackupRequest>,
) -> Result<Json<HumanBackupResponse>, HttpError> {
    let resp = state.maintenance.run_backup(req.rotate_keep).await?;
    Ok(Json(resp))
}

pub(crate) async fn handle_scan(
    State(state): State<AppState>,
    StrictJson(_req): StrictJson<EmptyRequest>,
) -> Result<Json<ScanReport>, HttpError> {
    match state.collector.scan().await {
        Ok(report) => {
            let _ = state.maintenance.retry_pending_purge_cleanup().await;
            Ok(Json(report))
        }
        Err(CollectError::Stopped) => {
            if state.writer.halted_reason().is_some() {
                Err(HttpError::store_corrupt())
            } else if state.is_shutting_down() {
                Err(HttpError::shutting_down())
            } else {
                Err(HttpError::internal())
            }
        }
        Err(CollectError::Store(err)) => {
            if let Some(reason) = err.corruption() {
                state.writer.halt(reason);
            }
            Err(HttpError::from_store(&err))
        }
    }
}

pub(crate) async fn handle_shutdown(
    State(state): State<AppState>,
    StrictJson(_req): StrictJson<EmptyRequest>,
) -> Json<ShutdownResponse> {
    state.trigger_shutdown();
    Json(ShutdownResponse { accepted: true })
}
