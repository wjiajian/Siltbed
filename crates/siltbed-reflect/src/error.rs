//! Fixed-code error type for background reflection (`docs/REFLECT_PLAN.md` §10.4).
//!
//! Error messages are intentionally static and never contain conversation text,
//! stdout/stderr fragments, HTTP response bodies, API keys, or full URLs.

use std::time::Duration;

use siltbed_embed::HttpClientError;
use thiserror::Error;

/// Fixed-code error returned by reflection engines and output parsing (§10.4, §4.7).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum ReflectError {
    #[error("reflection program is missing or not executable")]
    ProgramMissing,
    #[error("reflection program changed before input was sent")]
    ProgramChanged,
    #[error("reflection program version does not support required isolation flags")]
    ProgramUnsupported,
    #[error("reflection agent is not logged in")]
    NotLoggedIn,
    #[error("reflection agent is rate limited")]
    RateLimited,
    #[error("reflection request timed out")]
    Timeout,
    #[error("reflection agent process exited with an error")]
    ExitFailed,
    #[error("reflection engine returned invalid output")]
    BadOutput,
    #[error("reflection request was cancelled")]
    Cancelled,
    #[error("reflection agent left a session file behind")]
    SessionLeftBehind,
    #[error("could not finish checking whether the reflection agent left a session file behind")]
    SessionCheckIncomplete,
    #[error("remote reflection endpoint rejected credentials")]
    HttpUnauthorized,
    #[error("remote reflection endpoint rate limited the request")]
    HttpRateLimited { retry_after: Option<Duration> },
    #[error("remote reflection endpoint rejected the request")]
    HttpRejected,
    #[error("remote reflection endpoint returned a server error")]
    HttpServerError,
    #[error("remote reflection endpoint attempted an HTTP redirect")]
    HttpRedirect,
    #[error("failed to connect to remote reflection endpoint")]
    ConnectionFailed,
    #[error("TLS verification failed for remote reflection endpoint")]
    TlsError,
    #[error("remote reflection endpoint returned an invalid response")]
    BadResponse,
    #[error("remote reflection API key file is missing or invalid")]
    ApiKeyMissing,
}

impl ReflectError {
    /// Stable machine-readable error code (§10.4, §4.7).
    pub const fn code(&self) -> &'static str {
        match self {
            Self::ProgramMissing => "program_missing",
            Self::ProgramChanged => "program_changed",
            Self::ProgramUnsupported => "program_unsupported",
            Self::NotLoggedIn => "not_logged_in",
            Self::RateLimited => "rate_limited",
            Self::Timeout => "timeout",
            Self::ExitFailed => "exit_failed",
            Self::BadOutput => "bad_output",
            Self::Cancelled => "cancelled",
            Self::SessionLeftBehind => "session_left_behind",
            Self::SessionCheckIncomplete => "session_check_incomplete",
            Self::HttpUnauthorized => "http_unauthorized",
            Self::HttpRateLimited { .. } => "http_rate_limited",
            Self::HttpRejected => "http_rejected",
            Self::HttpServerError => "http_server_error",
            Self::HttpRedirect => "http_redirect",
            Self::ConnectionFailed => "connection_failed",
            Self::TlsError => "tls_error",
            Self::BadResponse => "bad_response",
            Self::ApiKeyMissing => "api_key_missing",
        }
    }

    pub const fn retry_after(&self) -> Option<Duration> {
        match self {
            Self::HttpRateLimited { retry_after } => *retry_after,
            _ => None,
        }
    }
}

impl From<HttpClientError> for ReflectError {
    fn from(err: HttpClientError) -> Self {
        match err {
            HttpClientError::Unauthorized => Self::HttpUnauthorized,
            HttpClientError::RateLimited { retry_after } => Self::HttpRateLimited { retry_after },
            HttpClientError::Rejected => Self::HttpRejected,
            HttpClientError::ServerError => Self::HttpServerError,
            HttpClientError::Redirect => Self::HttpRedirect,
            HttpClientError::Timeout => Self::Timeout,
            HttpClientError::ConnectionFailed => Self::ConnectionFailed,
            HttpClientError::TlsError => Self::TlsError,
            HttpClientError::BadResponse => Self::BadResponse,
            HttpClientError::ApiKeyMissing => Self::ApiKeyMissing,
            HttpClientError::Cancelled => Self::Cancelled,
        }
    }
}
