//! Agent-safe RPC client surface (§3.14).
//!
//! `siltbed-mcp` may import **only** this module. Administrative human operations
//! (`review`, `approve`, `dismiss`, `revoke`, `restore`, `pin`, `unpin`, `purge`,
//! `backup`, `scan`, `shutdown`) do not exist on [`AgentClient`].
//!
//! # Compile-time privilege boundary
//!
//! ```compile_fail
//! use siltbed_api::agent::AgentClient;
//! use siltbed_core::paths::SiltbedPaths;
//!
//! let client = AgentClient::new(SiltbedPaths::from_root("/tmp/sb-doc"));
//! let _ = client.approve();
//! ```
//!
//! ```compile_fail
//! use siltbed_api::agent::AgentClient;
//! use siltbed_core::paths::SiltbedPaths;
//!
//! let client = AgentClient::new(SiltbedPaths::from_root("/tmp/sb-doc"));
//! let _ = client.pin();
//! ```
//!
//! ```compile_fail
//! use siltbed_api::agent::AgentClient;
//! use siltbed_core::paths::SiltbedPaths;
//!
//! let client = AgentClient::new(SiltbedPaths::from_root("/tmp/sb-doc"));
//! let _ = client.purge();
//! ```
//!
//! ```compile_fail
//! use siltbed_api::agent::AgentClient;
//! use siltbed_core::paths::SiltbedPaths;
//!
//! let client = AgentClient::new(SiltbedPaths::from_root("/tmp/sb-doc"));
//! let _ = client.review();
//! ```

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use siltbed_core::api::agent::{
    AgentArchiveRequest, AgentBootstrapRequest, AgentOpenRequest, AgentRecallRequest,
    AgentRememberRequest,
};
use siltbed_core::api::memory::{ArchiveOutcome, RememberOutcome};
use siltbed_core::api::rpc::{BootstrapResponse, HelloResponse, OpenOutcome};
use siltbed_core::api::search::RecallOutcome;
use siltbed_core::paths::SiltbedPaths;
use siltbed_rpc::{ApiError, Connector, routes};

#[derive(Debug, Clone)]
pub struct AgentClient {
    connector: Arc<Connector>,
}

impl AgentClient {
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

    /// Override the per-request timeout (default 10 s).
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

    /// Probe daemon readiness and protocol compatibility via `GET /v1/hello`.
    pub async fn hello(&self) -> Result<HelloResponse, ApiError> {
        self.connector.hello().await
    }

    /// Request rendered `<siltbed_memory>` bootstrap context via `POST /v1/agent/bootstrap`.
    pub async fn bootstrap(
        &self,
        req: &AgentBootstrapRequest,
    ) -> Result<BootstrapResponse, ApiError> {
        self.connector.post_json(routes::AGENT_BOOTSTRAP, req).await
    }

    /// Search memories and transcripts via `POST /v1/agent/recall`.
    pub async fn recall(&self, req: &AgentRecallRequest) -> Result<RecallOutcome, ApiError> {
        self.connector.post_json(routes::AGENT_RECALL, req).await
    }

    /// Expand a memory or transcript window via `POST /v1/agent/open`.
    pub async fn open(&self, req: &AgentOpenRequest) -> Result<OpenOutcome, ApiError> {
        self.connector.post_json(routes::AGENT_OPEN, req).await
    }

    /// Propose or update a refined L2 memory via `POST /v1/agent/remember`.
    pub async fn remember(&self, req: &AgentRememberRequest) -> Result<RememberOutcome, ApiError> {
        self.connector.post_json(routes::AGENT_REMEMBER, req).await
    }

    /// Archive or propose archiving an L2 memory via `POST /v1/agent/archive`.
    pub async fn archive(&self, req: &AgentArchiveRequest) -> Result<ArchiveOutcome, ApiError> {
        self.connector.post_json(routes::AGENT_ARCHIVE, req).await
    }
}
