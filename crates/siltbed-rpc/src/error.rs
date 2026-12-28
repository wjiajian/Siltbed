//! Error types for the Siltbed local RPC client (§3.14).

use std::path::PathBuf;
use std::time::Duration;

use http::StatusCode;
use siltbed_core::paths::PathError;
use thiserror::Error;

/// Client-side RPC error covering transport, sandboxing, version mismatch, limits, and remote errors.
#[derive(Debug, Error)]
pub enum ApiError {
    #[error(transparent)]
    Path(#[from] PathError),
    #[error("daemon is unavailable; check log at {}", log.display())]
    DaemonUnavailable { log: PathBuf },
    #[error(
        "daemon socket or run directory access blocked by sandbox (EPERM/EACCES): {}; run outside the sandbox",
        path.display()
    )]
    SandboxBlocked { path: PathBuf },
    #[error(
        "client rpc_version ({client}) is older than running daemon rpc_version ({daemon}); upgrade silt"
    )]
    ClientOutdated { client: u32, daemon: u32 },
    #[error(
        "running daemon rpc_version ({daemon}) is older than client rpc_version ({client}); upgrade silt"
    )]
    DaemonOutdated { client: u32, daemon: u32 },
    #[error("failed to launch daemon executable {}: {source}", executable.display())]
    SpawnFailed {
        executable: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("daemon returned error {status} ({code}): {message}")]
    Remote {
        status: StatusCode,
        code: String,
        message: String,
    },
    #[error("RPC request timed out after {timeout:?}")]
    Timeout { timeout: Duration },
    #[error("RPC response exceeded maximum allowed size ({limit} bytes)")]
    ResponseTooLarge { limit: usize },
    #[error("RPC request body exceeded maximum allowed size ({actual} > {limit} bytes)")]
    RequestTooLarge { actual: usize, limit: usize },
    #[error("HTTP transport error: {0}")]
    Hyper(#[from] hyper::Error),
    #[error("HTTP request construction error: {0}")]
    Http(#[from] http::Error),
    #[error("failed to serialize or deserialize RPC payload: {0}")]
    Json(#[from] serde_json::Error),
    #[error("UDS transport is only supported on Unix platforms in Phase 0/1A")]
    UnsupportedPlatform,
}
