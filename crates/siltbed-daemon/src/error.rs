//! Daemon startup/lifecycle errors and fixed-message HTTP RPC error responses (§3.13, §3.14).

use std::io;
use std::path::PathBuf;

use axum::Json;
use axum::body::to_bytes;
use axum::extract::{FromRequest, Request};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde::de::DeserializeOwned;
use siltbed_core::api::limits::MAX_REQUEST_BODY_BYTES;
use siltbed_core::api::rpc::{ErrorBody, ErrorEnvelope};
use siltbed_core::paths::PathError;
use siltbed_rpc::routes::error_codes;
use siltbed_store::StoreError;
use thiserror::Error;

use crate::collect::CollectError;
use crate::writer::WriterError;

#[derive(Debug, Error)]
pub enum DaemonError {
    #[error(transparent)]
    Path(#[from] PathError),
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error(transparent)]
    Writer(#[from] WriterError),
    #[error(transparent)]
    Collect(#[from] CollectError),
    #[error("another memoryd instance already holds lock {lock_path}")]
    AlreadyRunning { lock_path: PathBuf },
    #[error("directory {path} is owned by uid {actual_uid}, expected current uid {expected_uid}")]
    InvalidDirOwner {
        path: PathBuf,
        actual_uid: u32,
        expected_uid: u32,
    },
    #[error("daemon I/O error: {0}")]
    Io(#[from] io::Error),
    #[error("Unix Domain Socket daemon is only supported on Unix platforms in Phase 0/1A")]
    UnsupportedPlatform,
}

impl DaemonError {
    /// Stable, content-free error code suitable for daemon startup logs (§3.13).
    pub fn error_code(&self) -> &'static str {
        match self {
            Self::Path(_) => "invalid_path",
            Self::Store(err)
            | Self::Writer(WriterError::Store(err))
            | Self::Collect(CollectError::Store(err)) => store_error_code(err),
            Self::Writer(WriterError::Halted) => error_codes::STORE_CORRUPT,
            Self::Writer(WriterError::ShuttingDown) => error_codes::SHUTTING_DOWN,
            Self::Writer(WriterError::JobPanicked) => "writer_job_panicked",
            Self::Collect(CollectError::Stopped) => "collector_stopped",
            Self::AlreadyRunning { .. } => "already_running",
            Self::InvalidDirOwner { .. } => "invalid_dir_owner",
            Self::Io(_) => "io_error",
            Self::UnsupportedPlatform => "unsupported_platform",
        }
    }
}

pub(crate) fn store_error_code(err: &StoreError) -> &'static str {
    if err.corruption().is_some() {
        return error_codes::STORE_CORRUPT;
    }
    match err {
        StoreError::SqliteTooOld { .. } => "sqlite_too_old",
        StoreError::UnsupportedSchemaVersion { .. } => "unsupported_schema_version",
        StoreError::RandomFailed(_) => "random_failed",
        StoreError::RedactionFailed(_) => "redaction_failed",
        StoreError::CorruptData { .. } => "corrupt_data",
        StoreError::WalModeFailed { .. } => "wal_mode_failed",
        StoreError::IndexMismatch { .. } | StoreError::InvalidIndexPath { .. } => {
            error_codes::INDEX_NOT_READY
        }
        StoreError::IndexReadOnly => "index_read_only",
        StoreError::VectorStore { .. } => "vector_store_error",
        StoreError::StoreCorrupt { .. } => error_codes::STORE_CORRUPT,
        StoreError::StoreMissing => "store_missing",
        StoreError::StoreAlreadyExists => "store_already_exists",
        StoreError::UnsafePath { .. } => "unsafe_path",
        StoreError::InvalidTimestamp { .. } => "invalid_timestamp",
        StoreError::MemoryChanged => error_codes::MEMORY_CHANGED,
        StoreError::Io(_) => "io_error",
        StoreError::Sqlite(_) => "sqlite_error",
    }
}

/// Structured HTTP error response whose `message` never contains request content (§3.14).
#[derive(Debug)]
pub(crate) struct HttpError {
    status: StatusCode,
    code: &'static str,
    message: String,
}

impl HttpError {
    pub(crate) fn new(status: StatusCode, code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status,
            code,
            message: message.into(),
        }
    }

    pub(crate) fn forbidden_origin() -> Self {
        Self::new(
            StatusCode::FORBIDDEN,
            error_codes::FORBIDDEN_ORIGIN,
            "browser Origin header is forbidden on local UDS API",
        )
    }

    pub(crate) fn invalid_host() -> Self {
        Self::new(
            StatusCode::FORBIDDEN,
            error_codes::INVALID_HOST,
            "Host header must be localhost",
        )
    }

    pub(crate) fn payload_too_large() -> Self {
        Self::new(
            StatusCode::PAYLOAD_TOO_LARGE,
            error_codes::PAYLOAD_TOO_LARGE,
            "request body exceeds maximum allowed size",
        )
    }

    pub(crate) fn bad_request(message: &'static str) -> Self {
        Self::new(StatusCode::BAD_REQUEST, error_codes::BAD_REQUEST, message)
    }

    pub(crate) fn project_required() -> Self {
        Self::new(
            StatusCode::BAD_REQUEST,
            error_codes::PROJECT_REQUIRED,
            "project-scoped memory requires a resolvable project",
        )
    }

    pub(crate) fn agent_access_disabled() -> Self {
        Self::new(
            StatusCode::FORBIDDEN,
            error_codes::AGENT_ACCESS_DISABLED,
            "agent access is disabled by local access policy",
        )
    }

    pub(crate) fn read_access_required() -> Self {
        Self::new(
            StatusCode::FORBIDDEN,
            error_codes::READ_ACCESS_REQUIRED,
            "updating or superseding existing memories requires read access",
        )
    }

    pub(crate) fn upgrade_rejected() -> Self {
        Self::new(
            StatusCode::FORBIDDEN,
            error_codes::UPGRADE_REJECTED,
            "shutdown requires a newer client rpc_version",
        )
    }

    pub(crate) fn not_found() -> Self {
        Self::new(
            StatusCode::NOT_FOUND,
            error_codes::NOT_FOUND,
            "route not found",
        )
    }

    pub(crate) fn memory_changed() -> Self {
        Self::new(
            StatusCode::CONFLICT,
            error_codes::MEMORY_CHANGED,
            "memory state changed since caller observed it",
        )
    }

    pub(crate) fn index_not_ready() -> Self {
        Self::new(
            StatusCode::SERVICE_UNAVAILABLE,
            error_codes::INDEX_NOT_READY,
            "search index is not ready",
        )
    }

    pub(crate) fn store_corrupt() -> Self {
        Self::new(
            StatusCode::SERVICE_UNAVAILABLE,
            error_codes::STORE_CORRUPT,
            "truth store is corrupt",
        )
    }

    pub(crate) fn shutting_down() -> Self {
        Self::new(
            StatusCode::SERVICE_UNAVAILABLE,
            error_codes::SHUTTING_DOWN,
            "daemon is shutting down",
        )
    }

    pub(crate) fn internal() -> Self {
        Self::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            error_codes::INTERNAL,
            "internal daemon error",
        )
    }

    pub(crate) fn from_store(err: &StoreError) -> Self {
        if err.corruption().is_some() {
            return Self::store_corrupt();
        }
        match err {
            StoreError::MemoryChanged => Self::memory_changed(),
            StoreError::IndexMismatch { .. } | StoreError::InvalidIndexPath { .. } => {
                Self::index_not_ready()
            }
            _ => Self::internal(),
        }
    }

    pub(crate) fn from_writer(err: &WriterError) -> Self {
        match err {
            WriterError::Halted => Self::store_corrupt(),
            WriterError::ShuttingDown => Self::shutting_down(),
            WriterError::JobPanicked => Self::internal(),
            WriterError::Store(store_err) => Self::from_store(store_err),
        }
    }
}

impl IntoResponse for HttpError {
    fn into_response(self) -> Response {
        (
            self.status,
            Json(ErrorEnvelope {
                error: ErrorBody {
                    code: self.code.to_string(),
                    message: self.message,
                },
            }),
        )
            .into_response()
    }
}

/// JSON extractor enforcing the 512 KiB body cap and returning only line/column numbers on error
/// so no request text, field name, or secret ever leaks into the error response (§3.14).
pub(crate) struct StrictJson<T>(pub(crate) T);

impl<S, T> FromRequest<S> for StrictJson<T>
where
    S: Send + Sync,
    T: DeserializeOwned,
{
    type Rejection = HttpError;

    async fn from_request(req: Request, _state: &S) -> Result<Self, Self::Rejection> {
        let bytes = to_bytes(req.into_body(), MAX_REQUEST_BODY_BYTES)
            .await
            .map_err(|_| HttpError::payload_too_large())?;

        match serde_json::from_slice::<T>(&bytes) {
            Ok(value) => Ok(Self(value)),
            Err(err) => {
                let line = err.line();
                let column = err.column();
                // Inspect the message only to classify `deny_unknown_fields` vs general invalid JSON;
                // never copy the serde error string (which contains field names or values) into
                // either the HTTP response or logs.
                if err.is_data() && err.to_string().starts_with("unknown field ") {
                    Err(HttpError::new(
                        StatusCode::BAD_REQUEST,
                        error_codes::UNKNOWN_FIELD,
                        format!("unknown field at line {line}, column {column}"),
                    ))
                } else {
                    Err(HttpError::new(
                        StatusCode::BAD_REQUEST,
                        error_codes::INVALID_JSON,
                        format!("invalid JSON at line {line}, column {column}"),
                    ))
                }
            }
        }
    }
}
