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
    ArchiveOutcomeView, AssignReflectSourceInput, BackupResultView, BatchApproveInput,
    BatchApproveResultView, BatchDismissInput, BatchDismissOutcomeView, BatchDismissResultView,
    ConnectionStatusView, DaemonStatusView, DisableEmbeddingInput, DismissArchiveOutcomeView,
    DismissInput, DismissOutcomeView, DismissSessionInput, EditAndApproveInput,
    EditAndApproveOutcomeView, EmbeddingActionResultView, EmbeddingCatalogView,
    EmbeddingConsentPreviewInput, EmbeddingConsentPreviewView, EmbeddingConsentStateView,
    EmbeddingConsentSummaryView, EmbeddingProjectsView, EmbeddingStatusView, EventContextInput,
    EventContextOutcomeView, GrantReflectConsentInput, GrantRemoteConsentInput, ListMemoriesInput,
    ListSessionsInput, MaintenanceActivityView, MaintenanceOverviewView, MemoriesPageView,
    MemoryDetailInput, MemoryDetailOutcomeView, MemoryIdReasonInput, ModelDownloadStatusView,
    PendingReviewsPageView, PinOutcomeView, PresenceStatusView, PurgeExecuteInput,
    PurgeExecuteOutcomeView, PurgePlanOutcomeView, PurgeTargetInput, ReflectActionResultView,
    ReflectConsentPreviewInput, ReflectConsentPreviewView, ReflectConsentRevokeResultView,
    ReflectConsentView, ReflectEnginesView, ReflectRunResultView, ReflectSaveApiResultView,
    ReflectSetAgentResultView, ReflectStatusView, ReflectTestResultView, ReflectTestStatusView,
    RemoteProfileView, ResetSourceDirInput, RestoreOutcomeView, ReviewFilterInput,
    RevokeOutcomeView, RevokeRemoteConsentInput, RevokeRemoteConsentResultView,
    SaveReflectApiInput, SaveRemoteProviderInput, ScanResultView, SearchInput, SearchResultView,
    SessionEventsInput, SessionEventsOutcomeView, SessionMemoriesInput, SessionMemoriesOutcomeView,
    SessionsPageView, SetAccessPolicyInput, SetReflectAgentInput, SetSourceDirInput,
    SetSourceDirOutcomeView, SetSourceEnabledInput, SiltbedApp, SourceStatusView, SourcesView,
    StartModelDownloadInput, TestReflectEngineInput, UndoSessionExecuteInput,
    UndoSessionOutcomeView, UndoSessionPlanInput, UndoSessionPlanOutcomeView, UnpinOutcomeView,
    UseBuiltinModelInput, UseRemoteProviderInput,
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
pub async fn batch_dismiss(
    state: State<'_, DesktopState>,
    input: BatchDismissInput,
) -> Result<BatchDismissResultView, AppError> {
    run_logged("batch_dismiss", state.app.batch_dismiss(input)).await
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

// ---------------------------------------------------------------------------
// D3 Settings commands (§17.4, §17.5)
// ---------------------------------------------------------------------------

#[tauri::command]
pub async fn sources(state: State<'_, DesktopState>) -> Result<SourcesView, AppError> {
    run_logged("sources", state.app.sources()).await
}

#[tauri::command]
pub async fn embedding_status(
    state: State<'_, DesktopState>,
) -> Result<EmbeddingStatusView, AppError> {
    run_logged("embedding_status", state.app.embedding_status()).await
}

#[tauri::command]
pub async fn embedding_catalog(
    state: State<'_, DesktopState>,
) -> Result<EmbeddingCatalogView, AppError> {
    run_logged("embedding_catalog", state.app.embedding_catalog()).await
}

#[tauri::command]
pub async fn embedding_consent_summary(
    state: State<'_, DesktopState>,
) -> Result<EmbeddingConsentStateView, AppError> {
    run_logged(
        "embedding_consent_summary",
        state.app.embedding_consent_summary(),
    )
    .await
}

#[tauri::command]
pub async fn download_status(
    state: State<'_, DesktopState>,
) -> Result<ModelDownloadStatusView, AppError> {
    let started = Instant::now();
    let status = state.app.download_status();
    tracing::info!(
        command = "download_status",
        elapsed_ms = started.elapsed().as_millis(),
        "ok"
    );
    Ok(status)
}

#[tauri::command]
pub async fn embedding_projects(
    state: State<'_, DesktopState>,
) -> Result<EmbeddingProjectsView, AppError> {
    run_logged("embedding_projects", state.app.embedding_projects()).await
}

#[tauri::command]
pub async fn embedding_consent_preview(
    state: State<'_, DesktopState>,
    input: EmbeddingConsentPreviewInput,
) -> Result<EmbeddingConsentPreviewView, AppError> {
    run_logged(
        "embedding_consent_preview",
        state.app.embedding_consent_preview(input),
    )
    .await
}

#[tauri::command]
pub async fn set_access_policy(
    state: State<'_, DesktopState>,
    input: SetAccessPolicyInput,
) -> Result<AccessPolicyView, AppError> {
    run_logged("set_access_policy", state.app.set_access_policy(input)).await
}

#[tauri::command]
pub async fn set_source_enabled(
    state: State<'_, DesktopState>,
    input: SetSourceEnabledInput,
) -> Result<SourceStatusView, AppError> {
    run_logged("set_source_enabled", state.app.set_source_enabled(input)).await
}

#[tauri::command]
pub async fn pick_and_set_source_dir(
    state: State<'_, DesktopState>,
    input: SetSourceDirInput,
) -> Result<SetSourceDirOutcomeView, AppError> {
    run_logged(
        "pick_and_set_source_dir",
        state.app.pick_and_set_source_dir(input),
    )
    .await
}

#[tauri::command]
pub async fn reset_source_dir(
    state: State<'_, DesktopState>,
    input: ResetSourceDirInput,
) -> Result<SourceStatusView, AppError> {
    run_logged("reset_source_dir", state.app.reset_source_dir(input)).await
}

#[tauri::command]
pub async fn start_model_download(
    state: State<'_, DesktopState>,
    input: StartModelDownloadInput,
) -> Result<ModelDownloadStatusView, AppError> {
    run_logged(
        "start_model_download",
        state.app.start_model_download(input),
    )
    .await
}

#[tauri::command]
pub async fn pause_model_download(
    state: State<'_, DesktopState>,
) -> Result<ModelDownloadStatusView, AppError> {
    run_logged("pause_model_download", state.app.pause_model_download()).await
}

#[tauri::command]
pub async fn use_builtin_model(
    state: State<'_, DesktopState>,
    input: UseBuiltinModelInput,
) -> Result<EmbeddingActionResultView, AppError> {
    run_logged("use_builtin_model", state.app.use_builtin_model(input)).await
}

#[tauri::command]
pub async fn disable_embedding(
    state: State<'_, DesktopState>,
    input: DisableEmbeddingInput,
) -> Result<EmbeddingActionResultView, AppError> {
    run_logged("disable_embedding", state.app.disable_embedding(input)).await
}

#[tauri::command]
pub async fn save_remote_provider(
    state: State<'_, DesktopState>,
    input: SaveRemoteProviderInput,
) -> Result<RemoteProfileView, AppError> {
    run_logged(
        "save_remote_provider",
        state.app.save_remote_provider(input),
    )
    .await
}

#[tauri::command]
pub async fn grant_remote_consent(
    state: State<'_, DesktopState>,
    input: GrantRemoteConsentInput,
) -> Result<EmbeddingConsentSummaryView, AppError> {
    run_logged(
        "grant_remote_consent",
        state.app.grant_remote_consent(input),
    )
    .await
}

#[tauri::command]
pub async fn use_remote_provider(
    state: State<'_, DesktopState>,
    input: UseRemoteProviderInput,
) -> Result<EmbeddingActionResultView, AppError> {
    run_logged("use_remote_provider", state.app.use_remote_provider(input)).await
}

#[tauri::command]
pub async fn revoke_remote_consent(
    state: State<'_, DesktopState>,
    input: RevokeRemoteConsentInput,
) -> Result<RevokeRemoteConsentResultView, AppError> {
    run_logged(
        "revoke_remote_consent",
        state.app.revoke_remote_consent(input),
    )
    .await
}

// ---------------------------------------------------------------------------
// D4 Hard delete, undo session, backup, and maintenance commands (§19.2–§19.4)
// ---------------------------------------------------------------------------

#[tauri::command]
pub async fn maintenance_overview(
    state: State<'_, DesktopState>,
) -> Result<MaintenanceOverviewView, AppError> {
    run_logged("maintenance_overview", state.app.maintenance_overview()).await
}

#[tauri::command]
pub async fn maintenance_activity(
    state: State<'_, DesktopState>,
) -> Result<MaintenanceActivityView, AppError> {
    // Local flags only; polled while a purge is pending, so it is deliberately not logged.
    Ok(state.app.maintenance_activity())
}

#[tauri::command]
pub async fn purge_plan(
    state: State<'_, DesktopState>,
    input: PurgeTargetInput,
) -> Result<PurgePlanOutcomeView, AppError> {
    run_logged("purge_plan", state.app.purge_plan(input)).await
}

#[tauri::command]
pub async fn purge(
    state: State<'_, DesktopState>,
    input: PurgeExecuteInput,
) -> Result<PurgeExecuteOutcomeView, AppError> {
    run_logged("purge", state.app.purge(input)).await
}

#[tauri::command]
pub async fn undo_session_plan(
    state: State<'_, DesktopState>,
    input: UndoSessionPlanInput,
) -> Result<UndoSessionPlanOutcomeView, AppError> {
    run_logged("undo_session_plan", state.app.undo_session_plan(input)).await
}

#[tauri::command]
pub async fn undo_session(
    state: State<'_, DesktopState>,
    input: UndoSessionExecuteInput,
) -> Result<UndoSessionOutcomeView, AppError> {
    run_logged("undo_session", state.app.undo_session(input)).await
}

#[tauri::command]
pub async fn create_backup(state: State<'_, DesktopState>) -> Result<BackupResultView, AppError> {
    run_logged("create_backup", state.app.create_backup()).await
}

#[tauri::command]
pub async fn trigger_scan(state: State<'_, DesktopState>) -> Result<ScanResultView, AppError> {
    run_logged("trigger_scan", state.app.trigger_scan()).await
}

// ---------------------------------------------------------------------------
// R2 Background reflection commands (`docs/REFLECT_PLAN.md` §11.2)
// ---------------------------------------------------------------------------

#[tauri::command]
pub async fn reflect_status(state: State<'_, DesktopState>) -> Result<ReflectStatusView, AppError> {
    run_logged("reflect_status", state.app.reflect_status()).await
}

#[tauri::command]
pub async fn reflect_engines(
    state: State<'_, DesktopState>,
) -> Result<ReflectEnginesView, AppError> {
    run_logged("reflect_engines", state.app.reflect_engines()).await
}

#[tauri::command]
pub async fn reflect_test_status(
    state: State<'_, DesktopState>,
) -> Result<ReflectTestStatusView, AppError> {
    Ok(state.app.reflect_test_status())
}

#[tauri::command]
pub async fn reflect_consent_preview(
    state: State<'_, DesktopState>,
    input: ReflectConsentPreviewInput,
) -> Result<ReflectConsentPreviewView, AppError> {
    run_logged(
        "reflect_consent_preview",
        state.app.reflect_consent_preview(input),
    )
    .await
}

#[tauri::command]
pub async fn assign_reflect_source(
    state: State<'_, DesktopState>,
    input: AssignReflectSourceInput,
) -> Result<ReflectActionResultView, AppError> {
    run_logged(
        "assign_reflect_source",
        state.app.assign_reflect_source(input),
    )
    .await
}

#[tauri::command]
pub async fn set_reflect_agent(
    state: State<'_, DesktopState>,
    input: SetReflectAgentInput,
) -> Result<ReflectSetAgentResultView, AppError> {
    run_logged("set_reflect_agent", state.app.set_reflect_agent(input)).await
}

#[tauri::command]
pub async fn save_reflect_api(
    state: State<'_, DesktopState>,
    input: SaveReflectApiInput,
) -> Result<ReflectSaveApiResultView, AppError> {
    run_logged("save_reflect_api", state.app.save_reflect_api(input)).await
}

#[tauri::command]
pub async fn test_reflect_engine(
    state: State<'_, DesktopState>,
    input: TestReflectEngineInput,
) -> Result<ReflectTestResultView, AppError> {
    run_logged("test_reflect_engine", state.app.test_reflect_engine(input)).await
}

#[tauri::command]
pub async fn cancel_reflect_test(
    state: State<'_, DesktopState>,
) -> Result<ReflectTestStatusView, AppError> {
    run_logged("cancel_reflect_test", state.app.cancel_reflect_test()).await
}

#[tauri::command]
pub async fn grant_reflect_consent(
    state: State<'_, DesktopState>,
    input: GrantReflectConsentInput,
) -> Result<ReflectConsentView, AppError> {
    run_logged(
        "grant_reflect_consent",
        state.app.grant_reflect_consent(input),
    )
    .await
}

#[tauri::command]
pub async fn revoke_reflect_consent(
    state: State<'_, DesktopState>,
) -> Result<ReflectConsentRevokeResultView, AppError> {
    run_logged("revoke_reflect_consent", state.app.revoke_reflect_consent()).await
}

#[tauri::command]
pub async fn run_reflect_now(
    state: State<'_, DesktopState>,
) -> Result<ReflectRunResultView, AppError> {
    run_logged("run_reflect_now", state.app.run_reflect_now()).await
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
