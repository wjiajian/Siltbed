//! `rmcp` stdio MCP server for Siltbed.
//!
//! Architectural invariants:
//! - Terminates the MCP protocol inside `silt mcp`; communicates with `memoryd` strictly
//!   via [`siltbed_api::agent::AgentClient`] over UDS `/v1/*`.
//! - Never imports `siltbed_api::human` or `siltbed-store`.
//! - Completes `initialize` cleanly even when `memoryd` is not running.
//! - Registers **zero fake tools** during initialization; each of the 5 planned tools
//!   (`bootstrap`, `recall`, `open`, `remember`, `archive`) is registered only once backed
//!   by a real implementation.

use rmcp::model::{Implementation, ServerCapabilities, ServerConfig};
use rmcp::{ServerHandler, ServiceExt};
use siltbed_api::agent::AgentClient;
use siltbed_core::paths::SiltbedPaths;
use thiserror::Error;
use tracing::info;

#[derive(Debug, Error)]
pub enum McpError {
    #[error("MCP server transport error: {0}")]
    Transport(String),
}

#[derive(Clone)]
pub struct SiltbedMcpServer {
    _agent_client: AgentClient,
}

impl SiltbedMcpServer {
    pub fn new(paths: SiltbedPaths) -> Self {
        Self {
            _agent_client: AgentClient::new(paths),
        }
    }
}

impl ServerHandler for SiltbedMcpServer {
    fn get_info(&self) -> ServerConfig {
        let mut info = ServerConfig::new(ServerCapabilities::default());
        info.server_info = Implementation::new("siltbed", env!("CARGO_PKG_VERSION"));
        info.instructions = Some(
            "Siltbed pre-alpha MCP server initialized. Memory tools are registered progressively in Phase 1A."
                .to_string(),
        );
        info
    }
}

/// Serve MCP over stdio (`stdin`/`stdout`). All logs must go to `stderr`.
pub async fn serve_stdio(paths: SiltbedPaths) -> Result<(), McpError> {
    info!("starting siltbed MCP stdio server");
    let server = SiltbedMcpServer::new(paths);
    let service = server
        .serve(rmcp::transport::stdio())
        .await
        .map_err(|err| McpError::Transport(err.to_string()))?;
    service
        .waiting()
        .await
        .map_err(|err| McpError::Transport(err.to_string()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn server_info_exposes_no_fake_tools_before_phase_1a() {
        let srv = SiltbedMcpServer::new(SiltbedPaths::from_root("/tmp/sb-unit"));
        let info = srv.get_info();
        assert_eq!(info.server_info.name, "siltbed");
        assert!(info.capabilities.tools.is_none());
    }
}
