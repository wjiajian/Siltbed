//! Compile-time permit-gated wrapper around [`HumanClient`] (§4, §11.2, §11.3).
//!
//! Security invariants enforced here:
//! - [`HumanClient`] stays strictly private to this module; callers cannot send any mutation RPC
//!   without handing over a [`MutatePermit`] minted by [`crate::gate::PresenceGate`].
//! - Content-bearing read RPCs require a [`ContentReadPermit`] minted by the unified
//!   `require_terminal` read guard.
//! - Uses `with_daemon_executable_if_absent` / `with_no_replace` exclusively, so the desktop app
//!   NEVER shuts down or replaces a running daemon.
//! - Calls `ensure_ready()` before every mutation RPC so pre-connection errors map cleanly to
//!   `NotInstalled`/`DaemonUnavailable`/`DaemonOutdated`/`ClientOutdated`, while post-send
//!   disconnect/timeout/decode failures map to [`crate::error::AppErrorKind::OutcomeUnknown`]
//!   without retrying.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use siltbed_core::api::human::{
    AccessPolicy, DaemonStatus, EmbeddingConsent, EmbeddingConsentState, EmbeddingStatus,
    HumanAccessSetRequest, HumanApproveRequest, HumanArchiveRequest, HumanBackupRequest,
    HumanBackupResponse, HumanDismissArchiveRequest, HumanDismissRequest,
    HumanDismissSessionRequest, HumanEditRequest, HumanEmbeddingConsentRequest,
    HumanEmbeddingConsentResponse, HumanEmbeddingConsentSetRequest, HumanEmbeddingProjectsResponse,
    HumanMaintenanceResponse, HumanMemoriesRequest, HumanMemoriesResponse,
    HumanMemoryHistoryRequest, HumanOpenRequest, HumanPinRequest, HumanPurgePlanRequest,
    HumanPurgePlanResponse, HumanPurgeRequest, HumanPurgeResponse, HumanReflectConsentSetRequest,
    HumanReflectRequest, HumanReflectResponse, HumanReflectRunResponse, HumanRestoreRequest,
    HumanReviewRequest, HumanReviewResponse, HumanRevokeRequest, HumanSessionEventsRequest,
    HumanSessionMemoriesRequest, HumanSessionsRequest, HumanSessionsResponse,
    HumanSourceSetRequest, HumanSourcesResponse, HumanUnpinRequest, MemoryHistoryOutcome,
    ReflectStatus, ScanReport, SessionEventsOutcome, SessionMemoriesOutcome, SourceStatusItem,
};
use siltbed_core::api::limits::{DEFAULT_REQUEST_TIMEOUT_MS, DEFAULT_SPAWN_TIMEOUT_MS};
use siltbed_core::api::memory::{
    ApproveOutcome, ArchiveOutcome, BatchDismissOutcome, DismissArchiveOutcome, DismissOutcome,
    PinOutcome, RememberOutcome, RestoreOutcome, RevokeOutcome, UnpinOutcome,
};
use siltbed_core::api::rpc::{HelloResponse, OpenOutcome, OpenTarget};
use siltbed_core::api::search::{RecallOutcome, RecallRequest};
use siltbed_core::api::undo::{
    HumanUndoSessionPlanRequest, HumanUndoSessionRequest, UndoSessionOutcome,
    UndoSessionPlanOutcome,
};
use siltbed_core::ids::{MemoryId, VersionId};
use siltbed_core::paths::SiltbedPaths;
use siltbed_core::reflect::{ReflectConsent, ReflectConsentState};
use siltbed_human_api::HumanClient;
use siltbed_rpc::ApiError;
use tokio::sync::Mutex;

use crate::error::AppError;
use crate::gate::{ContentReadPermit, CriticalPermit, MutatePermit, TightenPermit};
use crate::maintenance::PurgeGuard;

struct CachedClient {
    spawn_executable: Option<PathBuf>,
    client: HumanClient,
}

pub(crate) struct RpcTransport {
    paths: SiltbedPaths,
    request_timeout: Duration,
    spawn_timeout: Duration,
    cached: Mutex<CachedClient>,
    purge_in_progress: Arc<AtomicBool>,
}

impl RpcTransport {
    pub(crate) fn new(
        paths: SiltbedPaths,
        request_timeout: Option<Duration>,
        spawn_timeout: Option<Duration>,
        purge_in_progress: Arc<AtomicBool>,
    ) -> Self {
        let req_timeout =
            request_timeout.unwrap_or(Duration::from_millis(DEFAULT_REQUEST_TIMEOUT_MS));
        let spn_timeout = spawn_timeout.unwrap_or(Duration::from_millis(DEFAULT_SPAWN_TIMEOUT_MS));
        let spawn_executable = installed_silt_binary(&paths);
        let client = build_client(&paths, spawn_executable.clone(), req_timeout, spn_timeout);
        Self {
            paths,
            request_timeout: req_timeout,
            spawn_timeout: spn_timeout,
            cached: Mutex::new(CachedClient {
                spawn_executable,
                client,
            }),
            purge_in_progress,
        }
    }

    fn ensure_no_purge_in_progress(&self) -> Result<(), AppError> {
        if self.purge_in_progress.load(Ordering::SeqCst) {
            Err(AppError::purge_in_progress())
        } else {
            Ok(())
        }
    }

    pub(crate) fn paths(&self) -> &SiltbedPaths {
        &self.paths
    }

    async fn current_client(&self) -> (HumanClient, bool) {
        let desired = installed_silt_binary(&self.paths);
        let installed = desired.is_some();
        let mut guard = self.cached.lock().await;
        if guard.spawn_executable != desired {
            guard.client = build_client(
                &self.paths,
                desired.clone(),
                self.request_timeout,
                self.spawn_timeout,
            );
            guard.spawn_executable = desired;
        }
        (guard.client.clone(), installed)
    }

    // -----------------------------------------------------------------------
    // Non-content metadata reads (no titles, bodies, quotes, or reasons)
    // -----------------------------------------------------------------------

    pub(crate) async fn hello(&self) -> Result<HelloResponse, (ApiError, bool)> {
        let (client, installed) = self.current_client().await;
        client.hello().await.map_err(|err| (err, installed))
    }

    pub(crate) async fn read_access(&self) -> Result<AccessPolicy, AppError> {
        let (client, installed) = self.current_client().await;
        client
            .access()
            .await
            .map_err(|err| AppError::from_read_api_error(&err, installed))
    }

    pub(crate) async fn read_status(&self) -> Result<DaemonStatus, AppError> {
        let (client, installed) = self.current_client().await;
        client
            .status()
            .await
            .map_err(|err| AppError::from_read_api_error(&err, installed))
    }

    pub(crate) async fn read_maintenance(&self) -> Result<HumanMaintenanceResponse, AppError> {
        let (client, installed) = self.current_client().await;
        client
            .maintenance()
            .await
            .map_err(|err| AppError::from_read_api_error(&err, installed))
    }

    pub(crate) async fn read_sources(&self) -> Result<HumanSourcesResponse, AppError> {
        let (client, installed) = self.current_client().await;
        client
            .sources()
            .await
            .map_err(|err| AppError::from_read_api_error(&err, installed))
    }

    pub(crate) async fn read_embedding(&self) -> Result<EmbeddingStatus, AppError> {
        let (client, installed) = self.current_client().await;
        client
            .embedding()
            .await
            .map_err(|err| AppError::from_read_api_error(&err, installed))
    }

    /// Read content-free background reflection worker status (`POST /v1/human/reflect`, empty
    /// preview; contains no project names, titles, bodies, or quotes, §11.2).
    pub(crate) async fn read_reflect_status(&self) -> Result<ReflectStatus, AppError> {
        let (client, installed) = self.current_client().await;
        let resp = client
            .reflect(&HumanReflectRequest::default())
            .await
            .map_err(|err| AppError::from_read_api_error(&err, installed))?;
        Ok(resp.status)
    }

    /// Validate candidate reflection consent projects/sources against the daemon before prompting
    /// without returning any project names or statistics to callers (content-free gate, §11.2, §11.5).
    pub(crate) async fn validate_reflect_consent_scope(
        &self,
        req: &HumanReflectRequest,
    ) -> Result<(), AppError> {
        let (client, installed) = self.current_client().await;
        let _ = client
            .reflect(req)
            .await
            .map_err(|err| AppError::from_read_api_error(&err, installed))?;
        Ok(())
    }

    /// Read ONLY the content-free summary of active remote embedding consent (empty request;
    /// discards any `resolved_projects` names so settings stay usable while content is masked,
    /// §17.4).
    pub(crate) async fn read_embedding_consent_summary(
        &self,
    ) -> Result<(Option<EmbeddingConsent>, i64), AppError> {
        let (client, installed) = self.current_client().await;
        let resp = client
            .embedding_consent(&HumanEmbeddingConsentRequest::default())
            .await
            .map_err(|err| AppError::from_read_api_error(&err, installed))?;
        Ok((resp.consent, resp.revision))
    }

    /// Best-effort reload notification after a background model download finishes for an already
    /// active built-in model (§17.4).
    pub(crate) async fn send_embedding_reload_best_effort(&self) {
        let (client, _) = self.current_client().await;
        let _ = client.embedding_reload().await;
    }

    /// Best-effort fetch of a stored memory title purely to display inside a Rust-generated
    /// system presence dialog when `require_terminal` is OFF. Never returns text if
    /// `require_terminal` is ON or cannot be read, and never returns anything to callers.
    pub(crate) async fn peek_stored_title_for_prompt(
        &self,
        memory_id: &MemoryId,
        version_id: Option<&VersionId>,
    ) -> Option<String> {
        let policy = self.read_access().await.ok()?;
        if policy.require_terminal {
            return None;
        }
        let (client, _) = self.current_client().await;
        let outcome = client
            .open(&HumanOpenRequest {
                target: OpenTarget::Memory {
                    memory_id: memory_id.clone(),
                    version_id: version_id.cloned(),
                },
                include_human_only_states: true,
            })
            .await
            .ok()?;
        match outcome {
            OpenOutcome::Memory(detail) => Some(detail.version.title),
            _ => None,
        }
    }

    // -----------------------------------------------------------------------
    // Content-bearing reads (compile-time gated by `&ContentReadPermit`)
    // -----------------------------------------------------------------------

    pub(crate) async fn read_review(
        &self,
        _permit: &ContentReadPermit,
        req: &HumanReviewRequest,
    ) -> Result<HumanReviewResponse, AppError> {
        let (client, installed) = self.current_client().await;
        client
            .review(req)
            .await
            .map_err(|err| AppError::from_read_api_error(&err, installed))
    }

    pub(crate) async fn read_memories(
        &self,
        _permit: &ContentReadPermit,
        req: &HumanMemoriesRequest,
    ) -> Result<HumanMemoriesResponse, AppError> {
        let (client, installed) = self.current_client().await;
        client
            .memories(req)
            .await
            .map_err(|err| AppError::from_read_api_error(&err, installed))
    }

    pub(crate) async fn read_open(
        &self,
        _permit: &ContentReadPermit,
        req: &HumanOpenRequest,
    ) -> Result<OpenOutcome, AppError> {
        let (client, installed) = self.current_client().await;
        client
            .open(req)
            .await
            .map_err(|err| AppError::from_read_api_error(&err, installed))
    }

    pub(crate) async fn read_memory_history(
        &self,
        _permit: &ContentReadPermit,
        req: &HumanMemoryHistoryRequest,
    ) -> Result<MemoryHistoryOutcome, AppError> {
        let (client, installed) = self.current_client().await;
        client
            .memory_history(req)
            .await
            .map_err(|err| AppError::from_read_api_error(&err, installed))
    }

    pub(crate) async fn read_sessions(
        &self,
        _permit: &ContentReadPermit,
        req: &HumanSessionsRequest,
    ) -> Result<HumanSessionsResponse, AppError> {
        let (client, installed) = self.current_client().await;
        client
            .sessions(req)
            .await
            .map_err(|err| AppError::from_read_api_error(&err, installed))
    }

    pub(crate) async fn read_session_events(
        &self,
        _permit: &ContentReadPermit,
        req: &HumanSessionEventsRequest,
    ) -> Result<SessionEventsOutcome, AppError> {
        let (client, installed) = self.current_client().await;
        client
            .session_events(req)
            .await
            .map_err(|err| AppError::from_read_api_error(&err, installed))
    }

    pub(crate) async fn read_session_memories(
        &self,
        _permit: &ContentReadPermit,
        req: &HumanSessionMemoriesRequest,
    ) -> Result<SessionMemoriesOutcome, AppError> {
        let (client, installed) = self.current_client().await;
        client
            .session_memories(req)
            .await
            .map_err(|err| AppError::from_read_api_error(&err, installed))
    }

    /// Execute `/v1/human/recall` WITHOUT `caller`, guaranteeing zero egress to remote online
    /// embedding providers (§6.5, §13.3).
    pub(crate) async fn read_recall(
        &self,
        _permit: &ContentReadPermit,
        req: &RecallRequest,
    ) -> Result<RecallOutcome, AppError> {
        let (client, installed) = self.current_client().await;
        client
            .recall(req)
            .await
            .map_err(|err| AppError::from_read_api_error(&err, installed))
    }

    pub(crate) async fn read_embedding_projects(
        &self,
        _permit: &ContentReadPermit,
    ) -> Result<HumanEmbeddingProjectsResponse, AppError> {
        let (client, installed) = self.current_client().await;
        client
            .embedding_projects()
            .await
            .map_err(|err| AppError::from_read_api_error(&err, installed))
    }

    pub(crate) async fn read_embedding_consent_preview(
        &self,
        _permit: &ContentReadPermit,
        req: &HumanEmbeddingConsentRequest,
    ) -> Result<HumanEmbeddingConsentResponse, AppError> {
        let (client, installed) = self.current_client().await;
        client
            .embedding_consent(req)
            .await
            .map_err(|err| AppError::from_read_api_error(&err, installed))
    }

    /// Read background reflection consent preview including project names and session/char counts
    /// (gated by `&ContentReadPermit`, §11.2).
    pub(crate) async fn read_reflect_preview(
        &self,
        _permit: &ContentReadPermit,
        req: &HumanReflectRequest,
    ) -> Result<HumanReflectResponse, AppError> {
        let (client, installed) = self.current_client().await;
        client
            .reflect(req)
            .await
            .map_err(|err| AppError::from_read_api_error(&err, installed))
    }

    pub(crate) async fn read_purge_plan(
        &self,
        _permit: &ContentReadPermit,
        req: &HumanPurgePlanRequest,
    ) -> Result<HumanPurgePlanResponse, AppError> {
        let (client, installed) = self.current_client().await;
        client
            .purge_plan(req)
            .await
            .map_err(|err| AppError::from_read_api_error(&err, installed))
    }

    pub(crate) async fn read_undo_session_plan(
        &self,
        _permit: &ContentReadPermit,
        req: &HumanUndoSessionPlanRequest,
    ) -> Result<UndoSessionPlanOutcome, AppError> {
        let (client, installed) = self.current_client().await;
        client
            .undo_session_plan(req)
            .await
            .map_err(|err| AppError::from_read_api_error(&err, installed))
    }

    // -----------------------------------------------------------------------
    // Mutations (compile-time gated by consuming `MutatePermit` / `CriticalPermit`!)
    // -----------------------------------------------------------------------

    async fn prepare_mutation(&self) -> Result<(HumanClient, bool), AppError> {
        let (client, installed) = self.current_client().await;
        client
            .ensure_ready()
            .await
            .map_err(|err| AppError::from_read_api_error(&err, installed))?;
        Ok((client, installed))
    }

    /// Second-line defense before sending any non-tighten mutation: rejects immediately if a
    /// hard delete is already in flight, both before and after `ensure_ready()` (§19.3).
    async fn prepare_non_tighten_mutation(&self) -> Result<(HumanClient, bool), AppError> {
        self.ensure_no_purge_in_progress()?;
        let pair = self.prepare_mutation().await?;
        self.ensure_no_purge_in_progress()?;
        Ok(pair)
    }

    pub(crate) async fn send_approve(
        &self,
        _permit: MutatePermit,
        req: &HumanApproveRequest,
    ) -> Result<ApproveOutcome, AppError> {
        let (client, installed) = self.prepare_non_tighten_mutation().await?;
        client
            .approve(req)
            .await
            .map_err(|err| AppError::from_mutation_api_error(&err, installed))
    }

    pub(crate) async fn send_edit(
        &self,
        _permit: MutatePermit,
        req: &HumanEditRequest,
    ) -> Result<RememberOutcome, AppError> {
        let (client, installed) = self.prepare_non_tighten_mutation().await?;
        client
            .edit(req)
            .await
            .map_err(|err| AppError::from_mutation_api_error(&err, installed))
    }

    pub(crate) async fn send_dismiss(
        &self,
        _permit: MutatePermit,
        req: &HumanDismissRequest,
    ) -> Result<DismissOutcome, AppError> {
        let (client, installed) = self.prepare_non_tighten_mutation().await?;
        client
            .dismiss(req)
            .await
            .map_err(|err| AppError::from_mutation_api_error(&err, installed))
    }

    pub(crate) async fn send_dismiss_session(
        &self,
        _permit: MutatePermit,
        req: &HumanDismissSessionRequest,
    ) -> Result<BatchDismissOutcome, AppError> {
        let (client, installed) = self.prepare_non_tighten_mutation().await?;
        client
            .dismiss_session(req)
            .await
            .map_err(|err| AppError::from_mutation_api_error(&err, installed))
    }

    pub(crate) async fn send_archive(
        &self,
        _permit: MutatePermit,
        req: &HumanArchiveRequest,
    ) -> Result<ArchiveOutcome, AppError> {
        let (client, installed) = self.prepare_non_tighten_mutation().await?;
        client
            .archive(req)
            .await
            .map_err(|err| AppError::from_mutation_api_error(&err, installed))
    }

    pub(crate) async fn send_dismiss_archive(
        &self,
        _permit: MutatePermit,
        req: &HumanDismissArchiveRequest,
    ) -> Result<DismissArchiveOutcome, AppError> {
        let (client, installed) = self.prepare_non_tighten_mutation().await?;
        client
            .dismiss_archive(req)
            .await
            .map_err(|err| AppError::from_mutation_api_error(&err, installed))
    }

    pub(crate) async fn send_revoke(
        &self,
        _permit: MutatePermit,
        req: &HumanRevokeRequest,
    ) -> Result<RevokeOutcome, AppError> {
        let (client, installed) = self.prepare_non_tighten_mutation().await?;
        client
            .revoke(req)
            .await
            .map_err(|err| AppError::from_mutation_api_error(&err, installed))
    }

    pub(crate) async fn send_restore(
        &self,
        _permit: MutatePermit,
        req: &HumanRestoreRequest,
    ) -> Result<RestoreOutcome, AppError> {
        let (client, installed) = self.prepare_non_tighten_mutation().await?;
        client
            .restore(req)
            .await
            .map_err(|err| AppError::from_mutation_api_error(&err, installed))
    }

    pub(crate) async fn send_pin(
        &self,
        _permit: MutatePermit,
        req: &HumanPinRequest,
    ) -> Result<PinOutcome, AppError> {
        let (client, installed) = self.prepare_non_tighten_mutation().await?;
        client
            .pin(req)
            .await
            .map_err(|err| AppError::from_mutation_api_error(&err, installed))
    }

    pub(crate) async fn send_unpin(
        &self,
        _permit: MutatePermit,
        req: &HumanUnpinRequest,
    ) -> Result<UnpinOutcome, AppError> {
        let (client, installed) = self.prepare_non_tighten_mutation().await?;
        client
            .unpin(req)
            .await
            .map_err(|err| AppError::from_mutation_api_error(&err, installed))
    }

    // -----------------------------------------------------------------------
    // D3 settings mutations (compile-time gated by Tighten / Mutate / Critical permits)
    // -----------------------------------------------------------------------

    pub(crate) async fn send_access_set_tighten(
        &self,
        _permit: TightenPermit,
        req: &HumanAccessSetRequest,
    ) -> Result<AccessPolicy, AppError> {
        let (client, installed) = self.prepare_mutation().await?;
        client
            .access_set(req)
            .await
            .map_err(|err| AppError::from_mutation_api_error(&err, installed))
    }

    pub(crate) async fn send_access_set_critical(
        &self,
        _permit: CriticalPermit,
        req: &HumanAccessSetRequest,
    ) -> Result<AccessPolicy, AppError> {
        let (client, installed) = self.prepare_non_tighten_mutation().await?;
        client
            .access_set(req)
            .await
            .map_err(|err| AppError::from_mutation_api_error(&err, installed))
    }

    pub(crate) async fn send_source_set_tighten(
        &self,
        _permit: TightenPermit,
        req: &HumanSourceSetRequest,
    ) -> Result<SourceStatusItem, AppError> {
        let (client, installed) = self.prepare_mutation().await?;
        client
            .source_set(req)
            .await
            .map_err(|err| AppError::from_mutation_api_error(&err, installed))
    }

    pub(crate) async fn send_source_set_mutate(
        &self,
        _permit: MutatePermit,
        req: &HumanSourceSetRequest,
    ) -> Result<SourceStatusItem, AppError> {
        let (client, installed) = self.prepare_non_tighten_mutation().await?;
        client
            .source_set(req)
            .await
            .map_err(|err| AppError::from_mutation_api_error(&err, installed))
    }

    pub(crate) async fn send_embedding_consent_set(
        &self,
        _permit: CriticalPermit,
        req: &HumanEmbeddingConsentSetRequest,
    ) -> Result<EmbeddingConsent, AppError> {
        let (client, installed) = self.prepare_non_tighten_mutation().await?;
        client
            .embedding_consent_set(req)
            .await
            .map_err(|err| AppError::from_mutation_api_error(&err, installed))
    }

    pub(crate) async fn send_embedding_consent_revoke(
        &self,
        _permit: TightenPermit,
    ) -> Result<EmbeddingConsentState, AppError> {
        let (client, installed) = self.prepare_mutation().await?;
        client
            .embedding_consent_revoke()
            .await
            .map_err(|err| AppError::from_mutation_api_error(&err, installed))
    }

    // -----------------------------------------------------------------------
    // R2 background reflection mutations (compile-time permit gated, §11.2)
    // -----------------------------------------------------------------------

    pub(crate) async fn send_reflect_consent_set(
        &self,
        _permit: CriticalPermit,
        req: &HumanReflectConsentSetRequest,
    ) -> Result<ReflectConsent, AppError> {
        let (client, installed) = self.prepare_non_tighten_mutation().await?;
        client
            .reflect_consent_set(req)
            .await
            .map_err(|err| AppError::from_mutation_api_error(&err, installed))
    }

    /// Revoke background reflection consent directly (`Tighten`, never runs `silt` first,
    /// allowed even during active purge, §11.2).
    pub(crate) async fn send_reflect_consent_revoke(
        &self,
        _permit: TightenPermit,
    ) -> Result<ReflectConsentState, AppError> {
        let (client, installed) = self.prepare_mutation().await?;
        client
            .reflect_consent_revoke()
            .await
            .map_err(|err| AppError::from_mutation_api_error(&err, installed))
    }

    pub(crate) async fn send_reflect_run(
        &self,
        _permit: MutatePermit,
    ) -> Result<HumanReflectRunResponse, AppError> {
        let (client, installed) = self.prepare_non_tighten_mutation().await?;
        client
            .reflect_run()
            .await
            .map_err(|err| AppError::from_mutation_api_error(&err, installed))
    }

    // -----------------------------------------------------------------------
    // D4 hard delete, undo session, backup, and scan (compile-time permit gated, §19.2, §19.3)
    // -----------------------------------------------------------------------

    /// Execute hard delete (`POST /v1/human/purge`, unlimited timeout).
    ///
    /// Requires both a fresh [`CriticalPermit`] AND an active [`PurgeGuard`] at compile time.
    /// Any 5xx / disconnect / decode failure maps to [`AppErrorKind::OutcomeUnknown`] without
    /// retrying (§19.2).
    pub(crate) async fn send_purge(
        &self,
        _permit: CriticalPermit,
        _guard: &PurgeGuard,
        req: &HumanPurgeRequest,
    ) -> Result<HumanPurgeResponse, AppError> {
        let (client, installed) = self.prepare_mutation().await?;
        client
            .purge(req)
            .await
            .map_err(|err| AppError::from_purge_api_error(&err, installed))
    }

    /// Execute session undo (`POST /v1/human/undo_session`, `MutatePermit` required).
    pub(crate) async fn send_undo_session(
        &self,
        _permit: MutatePermit,
        req: &HumanUndoSessionRequest,
    ) -> Result<UndoSessionOutcome, AppError> {
        let (client, installed) = self.prepare_non_tighten_mutation().await?;
        client
            .undo_session(req)
            .await
            .map_err(|err| AppError::from_mutation_api_error(&err, installed))
    }

    /// Create a verified backup without rotating old backups (`POST /v1/human/backup`,
    /// `MutatePermit` required, unlimited timeout, §19.2).
    pub(crate) async fn send_backup(
        &self,
        _permit: MutatePermit,
    ) -> Result<HumanBackupResponse, AppError> {
        let (client, installed) = self.prepare_non_tighten_mutation().await?;
        client
            .backup(&HumanBackupRequest { rotate_keep: None })
            .await
            .map_err(|err| AppError::from_mutation_api_error(&err, installed))
    }

    /// Trigger an immediate scan (`POST /v1/human/scan`, `TightenPermit`, unlimited timeout,
    /// allowed during active purge, §19.2).
    pub(crate) async fn send_scan(&self, _permit: TightenPermit) -> Result<ScanReport, AppError> {
        let (client, installed) = self.prepare_mutation().await?;
        client
            .scan()
            .await
            .map_err(|err| AppError::from_mutation_api_error(&err, installed))
    }
}

fn build_client(
    paths: &SiltbedPaths,
    spawn_executable: Option<PathBuf>,
    request_timeout: Duration,
    spawn_timeout: Duration,
) -> HumanClient {
    let base = HumanClient::new(paths.clone());
    let configured = match spawn_executable {
        Some(exe) => base.with_daemon_executable_if_absent(exe),
        None => base.with_no_replace(),
    };
    configured
        .with_request_timeout(request_timeout)
        .with_spawn_timeout(spawn_timeout)
}

/// Locate `<root>/bin/silt` when it exists as a regular file (following symlinks created by
/// `silt setup`, §4, §11.3).
pub(crate) fn installed_silt_binary(paths: &SiltbedPaths) -> Option<PathBuf> {
    let candidate = paths.root().join("bin").join("silt");
    if is_regular_file(&candidate) {
        Some(candidate)
    } else {
        None
    }
}

fn is_regular_file(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|meta| meta.is_file())
}
