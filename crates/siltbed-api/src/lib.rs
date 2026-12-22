//! Local `/v1/*` RPC contract and HTTP-over-UDS client for Siltbed.
//!
//! Privilege separation is enforced at the Rust type boundary:
//! - [`agent::AgentClient`] exposes only Agent-safe endpoints and is the sole client
//!   surface consumed by `siltbed-mcp`.
//! - [`human::HumanClient`] exposes administrative human endpoints (`review`, `pin`, `purge`)
//!   for `silt` CLI and the future Tauri desktop app.

use std::path::Path;

use http::{Method, Request, StatusCode};
use http_body_util::{BodyExt, Empty};
use hyper::body::Bytes;
use hyper_util::rt::TokioIo;
use serde::{Deserialize, Serialize};
use siltbed_core::paths::PathError;
use thiserror::Error;

pub const RPC_VERSION: u32 = 1;

/// Response returned by `GET /v1/hello`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HelloResponse {
    pub service: String,
    pub version: String,
    pub rpc_version: u32,
    pub store_schema_version: u32,
    pub sqlite_version: String,
    pub pid: u32,
}

#[derive(Debug, Error)]
pub enum ApiError {
    #[error(transparent)]
    Path(#[from] PathError),
    #[error("failed to connect to memoryd socket {socket}: {source}")]
    Connect {
        socket: String,
        #[source]
        source: std::io::Error,
    },
    #[error("HTTP transport error: {0}")]
    Hyper(#[from] hyper::Error),
    #[error("HTTP request construction error: {0}")]
    Http(#[from] http::Error),
    #[error("daemon returned HTTP {status}: {body}")]
    RemoteStatus { status: StatusCode, body: String },
    #[error("failed to deserialize RPC response: {0}")]
    Json(#[from] serde_json::Error),
    #[error("UDS transport is only supported on Unix platforms in Phase 0/1A")]
    UnsupportedPlatform,
}

/// Low-level HTTP/1.1 GET over Unix Domain Socket (no proxy, no redirects).
#[cfg(unix)]
async fn get_json_uds<T: for<'de> Deserialize<'de>>(
    socket_path: &Path,
    uri_path: &str,
) -> Result<T, ApiError> {
    let stream = tokio::net::UnixStream::connect(socket_path)
        .await
        .map_err(|source| ApiError::Connect {
            socket: socket_path.display().to_string(),
            source,
        })?;
    let io = TokioIo::new(stream);
    let (mut sender, conn) = hyper::client::conn::http1::handshake(io).await?;

    tokio::spawn(async move {
        let _ = conn.await;
    });

    let req = Request::builder()
        .method(Method::GET)
        .uri(uri_path)
        .header(http::header::HOST, "localhost")
        .body(Empty::<Bytes>::new())?;

    let resp = sender.send_request(req).await?;
    let status = resp.status();
    let body_bytes = resp.into_body().collect().await?.to_bytes();

    if !status.is_success() {
        return Err(ApiError::RemoteStatus {
            status,
            body: String::from_utf8_lossy(&body_bytes).into_owned(),
        });
    }

    Ok(serde_json::from_slice(&body_bytes)?)
}

#[cfg(not(unix))]
async fn get_json_uds<T: for<'de> Deserialize<'de>>(
    _socket_path: &Path,
    _uri_path: &str,
) -> Result<T, ApiError> {
    Err(ApiError::UnsupportedPlatform)
}

/// Agent-safe RPC surface. `siltbed-mcp` may import **only** this module.
pub mod agent {
    use siltbed_core::paths::SiltbedPaths;

    use super::{ApiError, HelloResponse, get_json_uds};

    #[derive(Debug, Clone)]
    pub struct AgentClient {
        paths: SiltbedPaths,
    }

    impl AgentClient {
        pub fn new(paths: SiltbedPaths) -> Self {
            Self { paths }
        }

        pub fn paths(&self) -> &SiltbedPaths {
            &self.paths
        }

        /// Probe daemon readiness and protocol compatibility via `GET /v1/hello`.
        pub async fn hello(&self) -> Result<HelloResponse, ApiError> {
            let sock = self.paths.validated_daemon_socket()?;
            get_json_uds(&sock, "/v1/hello").await
        }
    }
}

/// Human administrative RPC surface (CLI and future Tauri desktop app only).
pub mod human {
    use siltbed_core::paths::SiltbedPaths;

    use super::{ApiError, HelloResponse, get_json_uds};

    #[derive(Debug, Clone)]
    pub struct HumanClient {
        paths: SiltbedPaths,
    }

    impl HumanClient {
        pub fn new(paths: SiltbedPaths) -> Self {
            Self { paths }
        }

        pub fn paths(&self) -> &SiltbedPaths {
            &self.paths
        }

        pub async fn hello(&self) -> Result<HelloResponse, ApiError> {
            let sock = self.paths.validated_daemon_socket()?;
            get_json_uds(&sock, "/v1/hello").await
        }
    }
}
