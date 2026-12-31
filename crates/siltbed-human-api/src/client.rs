//! Human administrative RPC surface (CLI and future Tauri desktop app only, §3.14).

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use siltbed_core::api::agent::{AgentBootstrapRequest, AgentRecallRequest};
use siltbed_core::api::human::{
    AccessPolicy, DaemonStatus, EmbeddingConsent, EmbeddingConsentState, EmbeddingStatus,
    HumanAccessSetRequest, HumanApproveRequest, HumanArchiveRequest, HumanBackupRequest,
    HumanBackupResponse, HumanBootstrapRequest, HumanDismissArchiveRequest, HumanDismissRequest,
    HumanDismissSessionRequest, HumanEditRequest, HumanEmbeddingConsentRequest,
    HumanEmbeddingConsentResponse, HumanEmbeddingConsentSetRequest, HumanEmbeddingProjectsResponse,
    HumanMaintenanceResponse, HumanMemoriesRequest, HumanMemoriesResponse,
    HumanMemoryHistoryRequest, HumanOpenRequest, HumanPageRequest, HumanPinRequest,
    HumanPurgePlanRequest, HumanPurgePlanResponse, HumanPurgeRequest, HumanPurgeResponse,
    HumanRecallRequest, HumanReflectConsentSetRequest, HumanReflectRequest, HumanReflectResponse,
    HumanReflectRunResponse, HumanRestoreRequest, HumanReviewRequest, HumanReviewResponse,
    HumanRevokeRequest, HumanSessionEventsRequest, HumanSessionMemoriesRequest,
    HumanSessionsRequest, HumanSessionsResponse, HumanSourceSetRequest, HumanSourcesResponse,
    HumanUnpinRequest, MemoryHistoryOutcome, ReflectStatus, ScanReport, SessionEventsOutcome,
    SessionMemoriesOutcome, SourceStatusItem,
};
use siltbed_core::api::memory::{
    ApproveOutcome, ArchiveOutcome, BatchDismissOutcome, DismissArchiveOutcome, DismissOutcome,
    PinOutcome, RememberOutcome, RestoreOutcome, RevokeOutcome, UnpinOutcome,
};
use siltbed_core::api::rpc::{
    BootstrapResponse, EmptyRequest, HelloResponse, OpenOutcome, PageResponse, ShutdownResponse,
};
use siltbed_core::api::search::{RecallOutcome, RecallRequest};
use siltbed_core::api::undo::{
    HumanUndoSessionPlanRequest, HumanUndoSessionRequest, UndoSessionOutcome,
    UndoSessionPlanOutcome,
};
use siltbed_core::paths::SiltbedPaths;
use siltbed_core::reflect::{ReflectConsent, ReflectConsentState};
use siltbed_rpc::{ApiError, Connector, routes};

#[derive(Debug, Clone)]
pub struct HumanClient {
    connector: Arc<Connector>,
}

impl HumanClient {
    pub fn new(paths: SiltbedPaths) -> Self {
        Self {
            connector: Arc::new(Connector::new(paths)),
        }
    }

    /// Enable on-demand daemon spawning using `executable` (`silt daemon --detached`).
    #[must_use]
    pub fn with_daemon_executable(self, executable: impl Into<PathBuf>) -> Self {
        Self {
            connector: Arc::new(self.connector.with_daemon_executable(executable.into())),
        }
    }

    /// Spawn `executable` (`silt daemon --detached`) only when no daemon is running; never shut
    /// down an older running daemon (returns [`ApiError::DaemonOutdated`], §11.2).
    #[must_use]
    pub fn with_daemon_executable_if_absent(self, executable: impl Into<PathBuf>) -> Self {
        Self {
            connector: Arc::new(
                self.connector
                    .with_daemon_executable_if_absent(executable.into()),
            ),
        }
    }

    /// Connect only to an already-running daemon without spawning and without replacing an older
    /// daemon (returns [`ApiError::DaemonOutdated`] if the daemon is older, §11.2).
    #[must_use]
    pub fn with_no_replace(self) -> Self {
        Self {
            connector: Arc::new(self.connector.with_no_replace()),
        }
    }

    /// Override the per-request timeout for bounded RPCs (default 10 s; `purge`, `backup`, `scan` stay unlimited).
    #[must_use]
    pub fn with_request_timeout(self, timeout: Duration) -> Self {
        Self {
            connector: Arc::new(self.connector.with_request_timeout(timeout)),
        }
    }

    /// Override the deadline for on-demand daemon startup (default 5 s).
    #[must_use]
    pub fn with_spawn_timeout(self, timeout: Duration) -> Self {
        Self {
            connector: Arc::new(self.connector.with_spawn_timeout(timeout)),
        }
    }

    pub fn paths(&self) -> &SiltbedPaths {
        self.connector.paths()
    }

    pub async fn hello(&self) -> Result<HelloResponse, ApiError> {
        self.connector.hello().await
    }

    /// Ensure the daemon is reachable and `rpc_version` is verified without re-running `/v1/hello`
    /// when already verified.
    pub async fn ensure_ready(&self) -> Result<(), ApiError> {
        self.connector.ensure_ready().await
    }

    pub async fn review(&self, req: &HumanReviewRequest) -> Result<HumanReviewResponse, ApiError> {
        self.connector.post_json(routes::HUMAN_REVIEW, req).await
    }

    pub async fn memories(
        &self,
        req: &HumanMemoriesRequest,
    ) -> Result<HumanMemoriesResponse, ApiError> {
        self.connector.post_json(routes::HUMAN_MEMORIES, req).await
    }

    pub async fn memory_history(
        &self,
        req: &HumanMemoryHistoryRequest,
    ) -> Result<MemoryHistoryOutcome, ApiError> {
        self.connector
            .post_json(routes::HUMAN_MEMORY_HISTORY, req)
            .await
    }

    pub async fn sessions(
        &self,
        req: &HumanSessionsRequest,
    ) -> Result<HumanSessionsResponse, ApiError> {
        self.connector.post_json(routes::HUMAN_SESSIONS, req).await
    }

    pub async fn session_events(
        &self,
        req: &HumanSessionEventsRequest,
    ) -> Result<SessionEventsOutcome, ApiError> {
        self.connector
            .post_json(routes::HUMAN_SESSION_EVENTS, req)
            .await
    }

    pub async fn session_memories(
        &self,
        req: &HumanSessionMemoriesRequest,
    ) -> Result<SessionMemoriesOutcome, ApiError> {
        self.connector
            .post_json(routes::HUMAN_SESSION_MEMORIES, req)
            .await
    }

    pub async fn edit(&self, req: &HumanEditRequest) -> Result<RememberOutcome, ApiError> {
        self.connector.post_json(routes::HUMAN_EDIT, req).await
    }

    pub async fn approve(&self, req: &HumanApproveRequest) -> Result<ApproveOutcome, ApiError> {
        self.connector.post_json(routes::HUMAN_APPROVE, req).await
    }

    pub async fn dismiss(&self, req: &HumanDismissRequest) -> Result<DismissOutcome, ApiError> {
        self.connector.post_json(routes::HUMAN_DISMISS, req).await
    }

    pub async fn dismiss_session(
        &self,
        req: &HumanDismissSessionRequest,
    ) -> Result<BatchDismissOutcome, ApiError> {
        self.connector
            .post_json(routes::HUMAN_DISMISS_SESSION, req)
            .await
    }

    pub async fn undo_session_plan(
        &self,
        req: &HumanUndoSessionPlanRequest,
    ) -> Result<UndoSessionPlanOutcome, ApiError> {
        self.connector
            .post_json(routes::HUMAN_UNDO_SESSION_PLAN, req)
            .await
    }

    pub async fn undo_session(
        &self,
        req: &HumanUndoSessionRequest,
    ) -> Result<UndoSessionOutcome, ApiError> {
        self.connector
            .post_json(routes::HUMAN_UNDO_SESSION, req)
            .await
    }

    pub async fn revoke(&self, req: &HumanRevokeRequest) -> Result<RevokeOutcome, ApiError> {
        self.connector.post_json(routes::HUMAN_REVOKE, req).await
    }

    pub async fn archive(&self, req: &HumanArchiveRequest) -> Result<ArchiveOutcome, ApiError> {
        self.connector.post_json(routes::HUMAN_ARCHIVE, req).await
    }

    pub async fn restore(&self, req: &HumanRestoreRequest) -> Result<RestoreOutcome, ApiError> {
        self.connector.post_json(routes::HUMAN_RESTORE, req).await
    }

    pub async fn pin(&self, req: &HumanPinRequest) -> Result<PinOutcome, ApiError> {
        self.connector.post_json(routes::HUMAN_PIN, req).await
    }

    pub async fn unpin(&self, req: &HumanUnpinRequest) -> Result<UnpinOutcome, ApiError> {
        self.connector.post_json(routes::HUMAN_UNPIN, req).await
    }

    pub async fn dismiss_archive(
        &self,
        req: &HumanDismissArchiveRequest,
    ) -> Result<DismissArchiveOutcome, ApiError> {
        self.connector
            .post_json(routes::HUMAN_DISMISS_ARCHIVE, req)
            .await
    }

    pub async fn recall(&self, req: &RecallRequest) -> Result<RecallOutcome, ApiError> {
        self.connector.post_json(routes::HUMAN_RECALL, req).await
    }

    /// Execute a human recall carrying the caller's workspace identity for remote embedding
    /// egress checks via `POST /v1/human/recall` (§4.7).
    pub async fn recall_with_caller(
        &self,
        req: &HumanRecallRequest,
    ) -> Result<RecallOutcome, ApiError> {
        self.connector.post_json(routes::HUMAN_RECALL, req).await
    }

    pub async fn open(&self, req: &HumanOpenRequest) -> Result<OpenOutcome, ApiError> {
        self.connector.post_json(routes::HUMAN_OPEN, req).await
    }

    pub async fn bootstrap(
        &self,
        req: &HumanBootstrapRequest,
    ) -> Result<BootstrapResponse, ApiError> {
        self.connector.post_json(routes::HUMAN_BOOTSTRAP, req).await
    }

    /// Render the human Chinese Markdown Project Page via `POST /v1/human/page` (§9.3).
    pub async fn page(&self, req: &HumanPageRequest) -> Result<PageResponse, ApiError> {
        self.connector.post_json(routes::HUMAN_PAGE, req).await
    }

    /// Preview agent bootstrap via `POST /v1/human/agent_bootstrap` (unaffected by agent access
    /// mode and never registers projects, §3.5).
    pub async fn agent_bootstrap(
        &self,
        req: &AgentBootstrapRequest,
    ) -> Result<BootstrapResponse, ApiError> {
        self.connector
            .post_json(routes::HUMAN_AGENT_BOOTSTRAP, req)
            .await
    }

    /// Execute agent-equivalent recall via `POST /v1/human/agent_recall` (unaffected by agent
    /// access mode and never registers projects, §3.5).
    pub async fn agent_recall(&self, req: &AgentRecallRequest) -> Result<RecallOutcome, ApiError> {
        self.connector
            .post_json(routes::HUMAN_AGENT_RECALL, req)
            .await
    }

    /// Read the current global access policy via `POST /v1/human/access` (§3.5).
    pub async fn access(&self) -> Result<AccessPolicy, ApiError> {
        self.connector
            .post_json(routes::HUMAN_ACCESS, &EmptyRequest {})
            .await
    }

    /// Update the global access policy via `POST /v1/human/access_set` (§3.5).
    pub async fn access_set(&self, req: &HumanAccessSetRequest) -> Result<AccessPolicy, ApiError> {
        self.connector
            .post_json(routes::HUMAN_ACCESS_SET, req)
            .await
    }

    /// Read the current background embedding worker status via `POST /v1/human/embedding` (§4.5).
    pub async fn embedding(&self) -> Result<EmbeddingStatus, ApiError> {
        self.connector
            .post_json(routes::HUMAN_EMBEDDING, &EmptyRequest {})
            .await
    }

    /// Ask the daemon to re-read `config.toml` and reload the embedding worker via
    /// `POST /v1/human/embedding_reload` (§4.5).
    pub async fn embedding_reload(&self) -> Result<EmbeddingStatus, ApiError> {
        self.connector
            .post_json(routes::HUMAN_EMBEDDING_RELOAD, &EmptyRequest {})
            .await
    }

    /// Read current remote embedding consent and preview sendable scope statistics via
    /// `POST /v1/human/embedding_consent` (§4.7).
    pub async fn embedding_consent(
        &self,
        req: &HumanEmbeddingConsentRequest,
    ) -> Result<HumanEmbeddingConsentResponse, ApiError> {
        self.connector
            .post_json(routes::HUMAN_EMBEDDING_CONSENT, req)
            .await
    }

    /// Grant/replace remote embedding consent via `POST /v1/human/embedding_consent_set` (§4.7).
    pub async fn embedding_consent_set(
        &self,
        req: &HumanEmbeddingConsentSetRequest,
    ) -> Result<EmbeddingConsent, ApiError> {
        self.connector
            .post_json(routes::HUMAN_EMBEDDING_CONSENT_SET, req)
            .await
    }

    /// Revoke active remote embedding consent via `POST /v1/human/embedding_consent_revoke` (§4.7).
    pub async fn embedding_consent_revoke(&self) -> Result<EmbeddingConsentState, ApiError> {
        self.connector
            .post_json(routes::HUMAN_EMBEDDING_CONSENT_REVOKE, &EmptyRequest {})
            .await
    }

    /// List canonical projects with merged children and counts for remote embedding consent
    /// selection via `POST /v1/human/embedding_projects` (§17.3).
    pub async fn embedding_projects(&self) -> Result<HumanEmbeddingProjectsResponse, ApiError> {
        self.connector
            .post_json(routes::HUMAN_EMBEDDING_PROJECTS, &EmptyRequest {})
            .await
    }

    /// Read background reflection status and optional consent preview via `POST /v1/human/reflect` (§10.5, §10.6).
    pub async fn reflect(
        &self,
        req: &HumanReflectRequest,
    ) -> Result<HumanReflectResponse, ApiError> {
        self.connector.post_json(routes::HUMAN_REFLECT, req).await
    }

    /// Grant/replace background reflection consent via `POST /v1/human/reflect_consent_set` (§10.6).
    pub async fn reflect_consent_set(
        &self,
        req: &HumanReflectConsentSetRequest,
    ) -> Result<ReflectConsent, ApiError> {
        self.connector
            .post_json(routes::HUMAN_REFLECT_CONSENT_SET, req)
            .await
    }

    /// Revoke active background reflection consent via `POST /v1/human/reflect_consent_revoke` (§10.6).
    pub async fn reflect_consent_revoke(&self) -> Result<ReflectConsentState, ApiError> {
        self.connector
            .post_json(routes::HUMAN_REFLECT_CONSENT_REVOKE, &EmptyRequest {})
            .await
    }

    /// Clear engine pauses and trigger an immediate background reflection pass via `POST /v1/human/reflect_run` (§10.6).
    pub async fn reflect_run(&self) -> Result<HumanReflectRunResponse, ApiError> {
        self.connector
            .post_json(routes::HUMAN_REFLECT_RUN, &EmptyRequest {})
            .await
    }

    /// Re-read `[reflect]` from `config.toml` and reload the reflection worker via `POST /v1/human/reflect_reload` (§10.6).
    pub async fn reflect_reload(&self) -> Result<ReflectStatus, ApiError> {
        self.connector
            .post_json(routes::HUMAN_REFLECT_RELOAD, &EmptyRequest {})
            .await
    }

    /// List registered conversation sources, their settings, and live statistics via
    /// `POST /v1/human/sources` (§8.5).
    pub async fn sources(&self) -> Result<HumanSourcesResponse, ApiError> {
        self.connector
            .post_json(routes::HUMAN_SOURCES, &EmptyRequest {})
            .await
    }

    /// Update one conversation source's enabled flag or root directory via
    /// `POST /v1/human/source_set` (§8.5).
    pub async fn source_set(
        &self,
        req: &HumanSourceSetRequest,
    ) -> Result<SourceStatusItem, ApiError> {
        self.connector
            .post_json(routes::HUMAN_SOURCE_SET, req)
            .await
    }

    pub async fn purge_plan(
        &self,
        req: &HumanPurgePlanRequest,
    ) -> Result<HumanPurgePlanResponse, ApiError> {
        self.connector
            .post_json(routes::HUMAN_PURGE_PLAN, req)
            .await
    }

    /// Execute a planned hard delete (`POST /v1/human/purge`); no request timeout (§3.14).
    pub async fn purge(&self, req: &HumanPurgeRequest) -> Result<HumanPurgeResponse, ApiError> {
        self.connector
            .post_json_unlimited(routes::HUMAN_PURGE, req)
            .await
    }

    pub async fn status(&self) -> Result<DaemonStatus, ApiError> {
        self.connector
            .post_json(routes::HUMAN_STATUS, &EmptyRequest {})
            .await
    }

    /// Read backup list, quarantine entry names, and pending purge-cleanup timestamp without
    /// acquiring the maintenance lock (`POST /v1/human/maintenance`, §19.1).
    pub async fn maintenance(&self) -> Result<HumanMaintenanceResponse, ApiError> {
        self.connector
            .post_json(routes::HUMAN_MAINTENANCE, &EmptyRequest {})
            .await
    }

    /// Create a verified backup (`POST /v1/human/backup`); no request timeout (§3.14).
    pub async fn backup(&self, req: &HumanBackupRequest) -> Result<HumanBackupResponse, ApiError> {
        self.connector
            .post_json_unlimited(routes::HUMAN_BACKUP, req)
            .await
    }

    /// Trigger an immediate collector scan (`POST /v1/human/scan`); no request timeout (§3.14).
    pub async fn scan(&self) -> Result<ScanReport, ApiError> {
        self.connector
            .post_json_unlimited(routes::HUMAN_SCAN, &EmptyRequest {})
            .await
    }

    pub async fn shutdown(&self) -> Result<ShutdownResponse, ApiError> {
        self.connector
            .post_json(routes::HUMAN_SHUTDOWN, &EmptyRequest {})
            .await
    }
}
