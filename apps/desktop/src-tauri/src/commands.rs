//! Typed Tauri commands mapped 1-to-1 to [`SiltbedApp`] methods plus desktop theme preference
//! (§12.1).
//!
//! Security invariants:
//! - Every domain operation delegates straight to [`SiltbedApp`]; the shell never issues direct
//!   RPC requests, never accepts presence results from the webview, and never accepts prompt text
//!   from the webview.
//! - Logs record ONLY command name, duration, and error `kind` (never titles, bodies, quotes,
//!   reasons, or error messages).

use std::future::Future;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use siltbed_app::{
    AccessPolicyView, AppError, AppErrorKind, ApproveInput, ApproveOutcomeView, ArchiveInput,
    ArchiveOutcomeView, BatchApproveInput, BatchApproveResultView, BatchDismissOutcomeView,
    ConnectionStatusView, DaemonStatusView, DismissArchiveOutcomeView, DismissInput,
    DismissOutcomeView, DismissSessionInput, EditAndApproveInput, EditAndApproveOutcomeView,
    EventContextInput, EventContextOutcomeView, ListMemoriesInput, ListSessionsInput,
    MemoriesPageView, MemoryDetailInput, MemoryDetailOutcomeView, MemoryIdReasonInput,
    PendingReviewsPageView, PinOutcomeView, PresenceStatusView, RestoreOutcomeView,
    ReviewFilterInput, RevokeOutcomeView, SearchInput, SearchResultView, SessionEventsInput,
    SessionEventsOutcomeView, SessionMemoriesInput, SessionMemoriesOutcomeView, SessionsPageView,
    SiltbedApp, UnpinOutcomeView,
};
use tauri::{State, WebviewWindow};

use crate::presence::PlatformPresenceCheck;
use crate::theme::{ThemePreference, load_theme, save_theme};

/// Managed Tauri state shared across all commands.
pub struct DesktopState {
    pub app: Arc<SiltbedApp>,
    pub presence: Arc<PlatformPresenceCheck>,
    pub config_dir: PathBuf,
}

async fn run_logged<T, Fut>(command: &'static str, fut: Fut) -> Result<T, AppError>
where
    Fut: Future<Output = Result<T, AppError>>,
{
    let started = Instant::now();
    let result = fut.await;
    let elapsed_ms = started.elapsed().as_millis();
    match &result {
        Ok(_) => tracing::info!(command, elapsed_ms, "ok"),
        Err(err) => tracing::warn!(command, elapsed_ms, error_kind = ?err.kind, "err"),
    }
    result
}

#[tauri::command]
pub async fn connection_status(
    state: State<'_, DesktopState>,
) -> Result<ConnectionStatusView, AppError> {
    let started = Instant::now();
    let status = state.app.connection_status().await;
    tracing::info!(
        command = "connection_status",
        elapsed_ms = started.elapsed().as_millis(),
        "ok"
    );
    Ok(status)
}

#[tauri::command]
pub async fn presence_status(
    state: State<'_, DesktopState>,
) -> Result<PresenceStatusView, AppError> {
    let started = Instant::now();
    let status = state.app.presence_status();
    tracing::info!(
        command = "presence_status",
        elapsed_ms = started.elapsed().as_millis(),
        "ok"
    );
    Ok(status)
}

#[tauri::command]
pub async fn end_verification(state: State<'_, DesktopState>) -> Result<(), AppError> {
    let started = Instant::now();
    state.app.end_verification();
    state.presence.invalidate_all();
    tracing::info!(
        command = "end_verification",
        elapsed_ms = started.elapsed().as_millis(),
        "ok"
    );
    Ok(())
}

#[tauri::command]
pub async fn verify_presence(
    state: State<'_, DesktopState>,
) -> Result<PresenceStatusView, AppError> {
    run_logged("verify_presence", state.app.verify_presence()).await
}

#[tauri::command]
pub async fn access_policy(state: State<'_, DesktopState>) -> Result<AccessPolicyView, AppError> {
    run_logged("access_policy", state.app.access_policy()).await
}

#[tauri::command]
pub async fn daemon_status(state: State<'_, DesktopState>) -> Result<DaemonStatusView, AppError> {
    run_logged("daemon_status", state.app.daemon_status()).await
}

#[tauri::command]
pub async fn list_pending_reviews(
    state: State<'_, DesktopState>,
    input: ReviewFilterInput,
) -> Result<PendingReviewsPageView, AppError> {
    run_logged(
        "list_pending_reviews",
        state.app.list_pending_reviews(input),
    )
    .await
}

#[tauri::command]
pub async fn list_memories(
    state: State<'_, DesktopState>,
    input: ListMemoriesInput,
) -> Result<MemoriesPageView, AppError> {
    run_logged("list_memories", state.app.list_memories(input)).await
}

#[tauri::command]
pub async fn memory_detail(
    state: State<'_, DesktopState>,
    input: MemoryDetailInput,
) -> Result<MemoryDetailOutcomeView, AppError> {
    run_logged("memory_detail", state.app.memory_detail(input)).await
}

#[tauri::command]
pub async fn event_context(
    state: State<'_, DesktopState>,
    input: EventContextInput,
) -> Result<EventContextOutcomeView, AppError> {
    run_logged("event_context", state.app.event_context(input)).await
}

#[tauri::command]
pub async fn list_sessions(
    state: State<'_, DesktopState>,
    input: ListSessionsInput,
) -> Result<SessionsPageView, AppError> {
    run_logged("list_sessions", state.app.list_sessions(input)).await
}

#[tauri::command]
pub async fn session_events(
    state: State<'_, DesktopState>,
    input: SessionEventsInput,
) -> Result<SessionEventsOutcomeView, AppError> {
    run_logged("session_events", state.app.session_events(input)).await
}

#[tauri::command]
pub async fn session_memories(
    state: State<'_, DesktopState>,
    input: SessionMemoriesInput,
) -> Result<SessionMemoriesOutcomeView, AppError> {
    run_logged("session_memories", state.app.session_memories(input)).await
}

#[tauri::command]
pub async fn search(
    state: State<'_, DesktopState>,
    input: SearchInput,
) -> Result<SearchResultView, AppError> {
    run_logged("search", state.app.search(input)).await
}

#[tauri::command]
pub async fn approve(
    state: State<'_, DesktopState>,
    input: ApproveInput,
) -> Result<ApproveOutcomeView, AppError> {
    run_logged("approve", state.app.approve(input)).await
}

#[tauri::command]
pub async fn batch_approve(
    state: State<'_, DesktopState>,
    input: BatchApproveInput,
) -> Result<BatchApproveResultView, AppError> {
    run_logged("batch_approve", state.app.batch_approve(input)).await
}

#[tauri::command]
pub async fn edit_and_approve(
    state: State<'_, DesktopState>,
    input: EditAndApproveInput,
) -> Result<EditAndApproveOutcomeView, AppError> {
    run_logged("edit_and_approve", state.app.edit_and_approve(input)).await
}

#[tauri::command]
pub async fn dismiss(
    state: State<'_, DesktopState>,
    input: DismissInput,
) -> Result<DismissOutcomeView, AppError> {
    run_logged("dismiss", state.app.dismiss(input)).await
}

#[tauri::command]
pub async fn dismiss_session(
    state: State<'_, DesktopState>,
    input: DismissSessionInput,
) -> Result<BatchDismissOutcomeView, AppError> {
    run_logged("dismiss_session", state.app.dismiss_session(input)).await
}

#[tauri::command]
pub async fn archive(
    state: State<'_, DesktopState>,
    input: ArchiveInput,
) -> Result<ArchiveOutcomeView, AppError> {
    run_logged("archive", state.app.archive(input)).await
}

#[tauri::command]
pub async fn dismiss_archive(
    state: State<'_, DesktopState>,
    input: MemoryIdReasonInput,
) -> Result<DismissArchiveOutcomeView, AppError> {
    run_logged("dismiss_archive", state.app.dismiss_archive(input)).await
}

#[tauri::command]
pub async fn revoke(
    state: State<'_, DesktopState>,
    input: MemoryIdReasonInput,
) -> Result<RevokeOutcomeView, AppError> {
    run_logged("revoke", state.app.revoke(input)).await
}

#[tauri::command]
pub async fn restore(
    state: State<'_, DesktopState>,
    input: MemoryIdReasonInput,
) -> Result<RestoreOutcomeView, AppError> {
    run_logged("restore", state.app.restore(input)).await
}

#[tauri::command]
pub async fn pin(
    state: State<'_, DesktopState>,
    input: MemoryIdReasonInput,
) -> Result<PinOutcomeView, AppError> {
    run_logged("pin", state.app.pin(input)).await
}

#[tauri::command]
pub async fn unpin(
    state: State<'_, DesktopState>,
    input: MemoryIdReasonInput,
) -> Result<UnpinOutcomeView, AppError> {
    run_logged("unpin", state.app.unpin(input)).await
}

#[tauri::command]
pub async fn get_theme_preference(
    state: State<'_, DesktopState>,
) -> Result<ThemePreference, AppError> {
    let started = Instant::now();
    let pref = load_theme(&state.config_dir);
    tracing::info!(
        command = "get_theme_preference",
        elapsed_ms = started.elapsed().as_millis(),
        "ok"
    );
    Ok(pref)
}

#[tauri::command]
pub async fn set_theme_preference(
    window: WebviewWindow,
    state: State<'_, DesktopState>,
    theme: ThemePreference,
) -> Result<ThemePreference, AppError> {
    let started = Instant::now();
    let res = save_theme(&state.config_dir, theme).map_err(|_| AppError {
        kind: AppErrorKind::InvalidRequest,
        message: "保存外观设置失败，请检查应用配置目录权限。".to_string(),
        code: Some("theme_save_failed".to_string()),
    });
    if let Err(err) = res {
        tracing::warn!(
            command = "set_theme_preference",
            elapsed_ms = started.elapsed().as_millis(),
            error_kind = ?err.kind,
            "err"
        );
        return Err(err);
    }

    if window.set_theme(theme.to_tauri_theme()).is_err() {
        tracing::warn!(
            command = "set_theme_preference",
            elapsed_ms = started.elapsed().as_millis(),
            error_kind = "window_theme_failed",
            "err"
        );
    } else {
        tracing::info!(
            command = "set_theme_preference",
            elapsed_ms = started.elapsed().as_millis(),
            "ok"
        );
    }
    Ok(theme)
}
