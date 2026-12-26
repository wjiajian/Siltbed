//! Human administrative RPC handlers (`/v1/human/*`, §3.14).

use std::cmp::Reverse;
use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;

use axum::Json;
use axum::extract::State;
use siltbed_core::api::agent::{AgentBootstrapRequest, AgentRecallRequest};
use siltbed_core::api::human::{
    AccessPolicy, DaemonStatus, EgressScopeStats, EmbeddingConsent, EmbeddingConsentState,
    EmbeddingStatus, HumanAccessSetRequest, HumanApproveRequest, HumanArchiveRequest,
    HumanBackupRequest, HumanBackupResponse, HumanBootstrapRequest, HumanDismissArchiveRequest,
    HumanDismissRequest, HumanDismissSessionRequest, HumanEmbeddingConsentRequest,
    HumanEmbeddingConsentResponse, HumanEmbeddingConsentSetRequest, HumanOpenRequest,
    HumanPinRequest, HumanPurgePlanRequest, HumanPurgePlanResponse, HumanPurgeRequest,
    HumanPurgeResponse, HumanRecallRequest, HumanRestoreRequest, HumanReviewRequest,
    HumanReviewResponse, HumanRevokeRequest, HumanUnpinRequest, ReviewCursor, ScanReport,
};
use siltbed_core::api::limits::{MAX_PENDING_REVIEWS_LIMIT, REVIEW_PAGE_BYTES};
use siltbed_core::api::memory::{
    ApproveOutcome, ArchiveOutcome, ArchiveRequest, BatchDismissOutcome, BootstrapQuery,
    DismissArchiveOutcome, DismissOutcome, PendingReviewItem, PinOutcome, RestoreOutcome,
    RevokeOutcome, UnpinOutcome,
};
use siltbed_core::api::purge::{PurgeOutcome, PurgePlanOutcome};
use siltbed_core::api::rpc::{BootstrapResponse, EmptyRequest, OpenOutcome, ShutdownResponse};
use siltbed_core::api::search::RecallOutcome;
use siltbed_core::api::undo::{
    HumanUndoSessionPlanRequest, HumanUndoSessionRequest, UndoSessionOutcome,
    UndoSessionPlanOutcome,
};
use siltbed_core::bootstrap::render_bootstrap;
use siltbed_core::budget::estimate_tokens;
use siltbed_core::ids::MemoryId;
use siltbed_core::trust::WriteActor;
use siltbed_rpc::RPC_VERSION;
use siltbed_store::{
    ConsentValidationError, ProjectIdentity, compute_egress_scope_stats, count_events_sharing_text,
    finish_purge, validate_consent_projects,
};
use tracing::warn;

use crate::collect::CollectError;
use crate::error::{HttpError, StrictJson, store_error_code};
use crate::maintenance::halt_if_cleanup_saw_corruption;
use crate::routes::{
    DaemonRecallInput, RecallProjectSpec, agent, execute_open_target, execute_recall,
    resolve_bootstrap_budget,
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
    let filter = req.filter;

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
            truth.approve(
                &req.memory_id,
                &req.version_id,
                &req.content_hash,
                req.supersede_decision.as_ref(),
                req.reason.as_deref(),
                now_ms,
            )
        })
        .await
        .map_err(|err| HttpError::from_writer(&err))?;

    if let ApproveOutcome::Approved { commit_seq, .. } = &outcome {
        state.record_api_write_seq(*commit_seq);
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
            truth.dismiss(
                &req.memory_id,
                &req.version_id,
                req.reason.as_deref(),
                now_ms,
            )
        })
        .await
        .map_err(|err| HttpError::from_writer(&err))?;

    if let DismissOutcome::Dismissed { commit_seq, .. } = &outcome {
        state.record_api_write_seq(*commit_seq);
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
    let now_ms = state.now_ms();
    let outcome = state
        .writer
        .run(Priority::High, move |truth| {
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

    if let UndoSessionOutcome::Undone(ref report) = outcome
        && let Some(seq) = report.commit_seq
    {
        state.record_api_write_seq(seq);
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
            truth.revoke(&req.memory_id, req.reason.as_deref(), now_ms)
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
    let now_ms = state.now_ms();
    let store_req = ArchiveRequest {
        memory_id: req.memory_id,
        actor: WriteActor::Human,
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

pub(crate) async fn handle_restore(
    State(state): State<AppState>,
    StrictJson(req): StrictJson<HumanRestoreRequest>,
) -> Result<Json<RestoreOutcome>, HttpError> {
    let now_ms = state.now_ms();
    let outcome = state
        .writer
        .run(Priority::High, move |truth| {
            truth.restore(&req.memory_id, req.reason.as_deref(), now_ms)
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
            truth.pin(&req.memory_id, req.reason.as_deref(), now_ms)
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
            truth.unpin(&req.memory_id, req.reason.as_deref(), now_ms)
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
            truth.dismiss_archive(&req.memory_id, req.reason.as_deref(), now_ms)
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
    let now_ms = state.now_ms();
    let policy_cell = Arc::clone(&state.access_policy);
    let updated = state
        .writer
        .run(Priority::High, move |truth| {
            let next = truth.set_access_policy(req.agent_mode, req.require_terminal, now_ms)?;
            policy_cell.set(next);
            Ok(next)
        })
        .await
        .map_err(|err| HttpError::from_writer(&err))?;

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
        ConsentValidationError::Store(_) => HttpError::internal(),
    }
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
    }))
}

pub(crate) async fn handle_purge(
    State(state): State<AppState>,
    StrictJson(req): StrictJson<HumanPurgeRequest>,
) -> Result<Json<HumanPurgeResponse>, HttpError> {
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
                                None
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

    if let PurgeOutcome::Purged(ref report) = response.outcome
        && let Some(seq) = report.commit_seq
    {
        state.record_api_write_seq(seq);
    }

    Ok(Json(response))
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
