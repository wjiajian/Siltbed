//! HTTP router, request security middleware, and system routes (`/v1/hello`, `/v1/shutdown`, §3.14).

pub(crate) mod agent;
pub(crate) mod human;

use axum::extract::{DefaultBodyLimit, Request, State};
use axum::http::{HeaderMap, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use siltbed_core::api::limits::{
    DEFAULT_BOOTSTRAP_TOKEN_BUDGET, MAX_BOOTSTRAP_TOKEN_BUDGET, MAX_REQUEST_BODY_BYTES,
};
use siltbed_core::api::read::OpenEventsRequest;
use siltbed_core::api::rpc::{OpenOutcome, OpenTarget, ShutdownRequest, ShutdownResponse};
use siltbed_core::model::AgentAccessMode;
use siltbed_rpc::{HelloResponse, RPC_VERSION, routes};
use siltbed_store::{StoreError, TruthStore};

use crate::error::{HttpError, StrictJson};
use crate::state::AppState;

/// Build the complete `/v1/*` Axum router with strict header/body validation (§3.14).
pub(crate) fn build_router(state: AppState) -> Router {
    Router::new()
        .route(routes::HELLO, get(handle_hello))
        .route(routes::SHUTDOWN, post(handle_upgrade_shutdown))
        // Agent sub-router gated by centralized access-tier middleware (§3.5)
        .nest("/v1/agent", build_agent_router(state.clone()))
        // Human approval & review routes
        .route(routes::HUMAN_REVIEW, post(human::handle_review))
        .route(routes::HUMAN_APPROVE, post(human::handle_approve))
        .route(routes::HUMAN_DISMISS, post(human::handle_dismiss))
        .route(
            routes::HUMAN_DISMISS_SESSION,
            post(human::handle_dismiss_session),
        )
        .route(
            routes::HUMAN_UNDO_SESSION_PLAN,
            post(human::handle_undo_session_plan),
        )
        .route(routes::HUMAN_UNDO_SESSION, post(human::handle_undo_session))
        .route(routes::HUMAN_REVOKE, post(human::handle_revoke))
        .route(routes::HUMAN_ARCHIVE, post(human::handle_archive))
        .route(routes::HUMAN_RESTORE, post(human::handle_restore))
        .route(routes::HUMAN_PIN, post(human::handle_pin))
        .route(routes::HUMAN_UNPIN, post(human::handle_unpin))
        .route(
            routes::HUMAN_DISMISS_ARCHIVE,
            post(human::handle_dismiss_archive),
        )
        // Human read & preview routes
        .route(routes::HUMAN_RECALL, post(human::handle_recall))
        .route(routes::HUMAN_OPEN, post(human::handle_open))
        .route(routes::HUMAN_BOOTSTRAP, post(human::handle_bootstrap))
        .route(
            routes::HUMAN_AGENT_BOOTSTRAP,
            post(human::handle_agent_bootstrap),
        )
        .route(routes::HUMAN_AGENT_RECALL, post(human::handle_agent_recall))
        // Human access policy routes
        .route(routes::HUMAN_ACCESS, post(human::handle_access))
        .route(routes::HUMAN_ACCESS_SET, post(human::handle_access_set))
        // Human embedding routes
        .route(routes::HUMAN_EMBEDDING, post(human::handle_embedding))
        .route(
            routes::HUMAN_EMBEDDING_RELOAD,
            post(human::handle_embedding_reload),
        )
        // Human hard-delete routes
        .route(routes::HUMAN_PURGE_PLAN, post(human::handle_purge_plan))
        .route(routes::HUMAN_PURGE, post(human::handle_purge))
        // Human maintenance routes
        .route(routes::HUMAN_STATUS, post(human::handle_status))
        .route(routes::HUMAN_BACKUP, post(human::handle_backup))
        .route(routes::HUMAN_SCAN, post(human::handle_scan))
        .route(routes::HUMAN_SHUTDOWN, post(human::handle_shutdown))
        .fallback(handle_not_found)
        .method_not_allowed_fallback(handle_method_not_allowed)
        // Enforce the 512 KiB cap in `StrictJson` and middleware so rejections always carry
        // the fixed JSON `ErrorEnvelope` instead of Axum's plain-text 413 response.
        .layer(DefaultBodyLimit::disable())
        .layer(middleware::from_fn_with_state(
            state.clone(),
            enforce_request_guards,
        ))
        .with_state(state)
}

/// Nested `/v1/agent/*` sub-router guarded by [`enforce_agent_access`] (§3.5).
fn build_agent_router(state: AppState) -> Router<AppState> {
    Router::new()
        .route("/access", post(agent::handle_access))
        .route("/bootstrap", post(agent::handle_bootstrap))
        .route("/recall", post(agent::handle_recall))
        .route("/open", post(agent::handle_open))
        .route("/remember", post(agent::handle_remember))
        .route("/archive", post(agent::handle_archive))
        .fallback(handle_not_found)
        .method_not_allowed_fallback(handle_method_not_allowed)
        .layer(middleware::from_fn_with_state(state, enforce_agent_access))
}

/// Centralized minimum [`AgentAccessMode`] for each nested `/v1/agent/*` path (§3.5).
/// Any route not explicitly listed defaults to [`AgentAccessMode::Full`].
pub(crate) fn required_agent_mode(nested_path: &str) -> AgentAccessMode {
    match nested_path {
        "/access" => AgentAccessMode::HumanOnly,
        "/remember" => AgentAccessMode::WriteOnly,
        _ => AgentAccessMode::Full,
    }
}

async fn enforce_agent_access(State(state): State<AppState>, req: Request, next: Next) -> Response {
    let required = required_agent_mode(req.uri().path());
    let entry_mode = state.agent_access_mode();
    if entry_mode < required {
        return HttpError::agent_access_disabled().into_response();
    }

    let response = next.run(req).await;

    // Re-check before sending the response so tightening the access tier while a request is in
    // flight prevents any response body from being returned (§3.5).
    if required > AgentAccessMode::HumanOnly {
        let exit_mode = state.agent_access_mode();
        if exit_mode < entry_mode || exit_mode < required {
            return HttpError::agent_access_disabled().into_response();
        }
    }

    response
}

async fn enforce_request_guards(
    State(state): State<AppState>,
    headers: HeaderMap,
    req: Request,
    next: Next,
) -> Response {
    if headers.contains_key(http::header::ORIGIN) {
        return HttpError::forbidden_origin().into_response();
    }
    if !has_valid_localhost_host(&headers) {
        return HttpError::invalid_host().into_response();
    }
    if let Some(len_header) = headers.get(http::header::CONTENT_LENGTH) {
        let valid_len = len_header
            .to_str()
            .ok()
            .and_then(|s| s.parse::<usize>().ok());
        match valid_len {
            Some(len) if len > MAX_REQUEST_BODY_BYTES => {
                return HttpError::payload_too_large().into_response();
            }
            None => {
                return HttpError::bad_request("invalid Content-Length header").into_response();
            }
            Some(_) => {}
        }
    }
    if state.is_shutting_down() {
        return HttpError::shutting_down().into_response();
    }
    next.run(req).await
}

fn has_valid_localhost_host(headers: &HeaderMap) -> bool {
    let mut hosts = headers.get_all(http::header::HOST).iter();
    let Some(first) = hosts.next() else {
        return false;
    };
    if hosts.next().is_some() {
        return false;
    }
    first
        .to_str()
        .is_ok_and(|val| val.eq_ignore_ascii_case("localhost"))
}

async fn handle_hello(State(state): State<AppState>) -> Json<HelloResponse> {
    Json(HelloResponse {
        service: "siltbed-memoryd".to_string(),
        version: env!("CARGO_PKG_VERSION").to_string(),
        rpc_version: RPC_VERSION,
        store_schema_version: state.store_schema_version,
        sqlite_version: (*state.sqlite_version).clone(),
        pid: state.pid,
    })
}

async fn handle_upgrade_shutdown(
    State(state): State<AppState>,
    StrictJson(req): StrictJson<ShutdownRequest>,
) -> Result<Json<ShutdownResponse>, HttpError> {
    if req.client_rpc_version <= RPC_VERSION {
        return Err(HttpError::upgrade_rejected());
    }
    state.trigger_shutdown();
    Ok(Json(ShutdownResponse { accepted: true }))
}

async fn handle_not_found() -> Response {
    HttpError::not_found().into_response()
}

async fn handle_method_not_allowed() -> Response {
    HttpError::new(
        StatusCode::METHOD_NOT_ALLOWED,
        routes::error_codes::BAD_REQUEST,
        "method not allowed",
    )
    .into_response()
}

pub(crate) fn resolve_bootstrap_budget(budget: Option<usize>) -> Result<usize, HttpError> {
    match budget {
        None => Ok(DEFAULT_BOOTSTRAP_TOKEN_BUDGET),
        Some(n) if n <= MAX_BOOTSTRAP_TOKEN_BUDGET => Ok(n),
        Some(_) => Err(HttpError::bad_request(
            "token_budget exceeds maximum allowed",
        )),
    }
}

pub(crate) fn execute_open_target(
    truth: &TruthStore,
    target: OpenTarget,
    include_human_only: bool,
    now_ms: i64,
) -> Result<OpenOutcome, StoreError> {
    match target {
        OpenTarget::Memory {
            memory_id,
            version_id,
        } => truth.open_memory_outcome(&memory_id, version_id.as_ref(), include_human_only, now_ms),
        OpenTarget::Events {
            event_id,
            session_id,
            before,
            after,
            text_from,
        } => {
            let req = OpenEventsRequest {
                event_id,
                session_id,
                before,
                after,
                text_from,
            };
            Ok(OpenOutcome::Events(truth.open_events(&req)?))
        }
    }
}
