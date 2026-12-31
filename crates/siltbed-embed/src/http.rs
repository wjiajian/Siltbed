//! OpenAI-compatible HTTP embeddings client (`docs/MODULES_AND_ACCESS.md` §4.7).
//!
//! Security invariants:
//! - User content can ONLY be sent through [`HttpEmbedder::embed`], which requires a
//!   [`VerifiedEgressTexts`] produced by `siltbed-store`'s live egress check with a matching
//!   `spec_id`.
//! - `silt embedding test` uses [`HttpEmbedder::embed_static_samples`], which only accepts
//!   compile-time `&'static str` literals.
//! - Zero redirects (`max_redirects(0)`), environment proxies explicitly disabled (`proxy(None)`),
//!   fixed `User-Agent: siltbed`, bounded response size, and fixed error codes that never echo
//!   response bodies, request text, API keys, or full URLs.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use siltbed_core::embedding::{EmbedKind, EmbedSpec, VerifiedEgressTexts, check_and_normalize};
use thiserror::Error;
use ureq::unversioned::resolver::DefaultResolver;
use ureq::unversioned::transport::{
    Buffers, ConnectionDetails, Connector, NextTimeout, RustlsConnector, TcpConnector, Transport,
};

use crate::EmbedError;
use crate::config::OpenAiCompatibleConfig;
use crate::secrets;

const HTTP_USER_AGENT: &str = "siltbed";
const MAX_RETRY_AFTER: Duration = Duration::from_hours(1);
const CANCEL_READ_SLICE: Duration = Duration::from_millis(100);
const BASE_RESPONSE_OVERHEAD_BYTES: usize = 64 * 1024;
const PER_ITEM_OVERHEAD_BYTES: usize = 256;
const BYTES_PER_FLOAT_BOUND: usize = 32;

/// Fixed-code error returned by the shared OpenAI-compatible JSON HTTP client (`docs/MODULES_AND_ACCESS.md` §4.7).
///
/// Messages are intentionally static and never contain response bodies, request payloads,
/// API keys, or full endpoint URLs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum HttpClientError {
    #[error("remote endpoint rejected credentials")]
    Unauthorized,
    #[error("remote endpoint rate limited the request")]
    RateLimited { retry_after: Option<Duration> },
    #[error("remote endpoint rejected the request")]
    Rejected,
    #[error("remote endpoint returned a server error")]
    ServerError,
    #[error("remote endpoint attempted an HTTP redirect")]
    Redirect,
    #[error("remote request timed out")]
    Timeout,
    #[error("failed to connect to remote endpoint")]
    ConnectionFailed,
    #[error("TLS verification failed for remote endpoint")]
    TlsError,
    #[error("remote endpoint returned an invalid response")]
    BadResponse,
    #[error("remote API key file is missing or invalid")]
    ApiKeyMissing,
    #[error("remote request was cancelled")]
    Cancelled,
}

impl HttpClientError {
    /// Stable machine-readable error code matching §4.7 verbatim.
    pub const fn code(&self) -> &'static str {
        match self {
            Self::Unauthorized => "http_unauthorized",
            Self::RateLimited { .. } => "http_rate_limited",
            Self::Rejected => "http_rejected",
            Self::ServerError => "http_server_error",
            Self::Redirect => "http_redirect",
            Self::Timeout => "timeout",
            Self::ConnectionFailed => "connection_failed",
            Self::TlsError => "tls_error",
            Self::BadResponse => "bad_response",
            Self::ApiKeyMissing => "api_key_missing",
            Self::Cancelled => "cancelled",
        }
    }

    pub const fn retry_after(&self) -> Option<Duration> {
        match self {
            Self::RateLimited { retry_after } => *retry_after,
            _ => None,
        }
    }
}

/// Target endpoint and authentication settings for [`post_json`].
#[derive(Debug, Clone, Copy)]
pub struct HttpJsonEndpoint<'a> {
    pub url: &'a str,
    pub is_loopback_http: bool,
    pub api_key_name: Option<&'a str>,
    pub secrets_dir: &'a Path,
}

/// TCP-level connector sitting directly below [`RustlsConnector`] so cancellation checks and
/// short read slices apply uniformly to TLS handshakes, HTTP response headers, fixed-length bodies,
/// and chunked bodies (`docs/REFLECT_PLAN.md` §10.8).
struct CancellableTcpConnector {
    inner: TcpConnector,
    cancel: Arc<AtomicBool>,
    slice_reads: bool,
    deadline: Instant,
    #[cfg(test)]
    after_connect_hook: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl std::fmt::Debug for CancellableTcpConnector {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CancellableTcpConnector")
            .field("inner", &self.inner)
            .finish_non_exhaustive()
    }
}

impl CancellableTcpConnector {
    fn new(cancel: Arc<AtomicBool>, slice_reads: bool, deadline: Instant) -> Self {
        Self {
            inner: TcpConnector::default(),
            cancel,
            slice_reads,
            deadline,
            #[cfg(test)]
            after_connect_hook: None,
        }
    }
}

struct CancellableTransport<T: Transport> {
    inner: T,
    cancel: Arc<AtomicBool>,
    slice_reads: bool,
    deadline: Instant,
}

impl<T: Transport> std::fmt::Debug for CancellableTransport<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CancellableTransport")
            .field("inner", &self.inner)
            .finish_non_exhaustive()
    }
}

fn cancelled_io_err() -> ureq::Error {
    // Use `ConnectionAborted` (NEVER `Interrupted`, which `std::io::Read::read_to_end` and
    // `rustls` retry in a tight spin loop instead of aborting).
    ureq::Error::Io(std::io::Error::new(
        std::io::ErrorKind::ConnectionAborted,
        "cancelled",
    ))
}

fn is_io_timeout(err: &std::io::Error) -> bool {
    matches!(
        err.kind(),
        std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
    ) || err
        .get_ref()
        .and_then(|inner| inner.downcast_ref::<ureq::Error>())
        .is_some_and(|inner| matches!(inner, ureq::Error::Timeout(_)))
}

fn is_slice_timeout_error(err: &ureq::Error) -> bool {
    match err {
        ureq::Error::Timeout(_) => true,
        ureq::Error::Io(e) => is_io_timeout(e),
        _ => false,
    }
}

impl Connector<()> for CancellableTcpConnector {
    type Out = CancellableTransport<<TcpConnector as Connector<()>>::Out>;

    fn connect(
        &self,
        details: &ConnectionDetails,
        chained: Option<()>,
    ) -> Result<Option<Self::Out>, ureq::Error> {
        if self.cancel.load(Ordering::SeqCst) {
            return Err(cancelled_io_err());
        }
        let Some(transport) = self.inner.connect(details, chained)? else {
            return Ok(None);
        };
        #[cfg(test)]
        if let Some(ref hook) = self.after_connect_hook {
            hook();
        }
        if self.cancel.load(Ordering::SeqCst) {
            return Err(cancelled_io_err());
        }
        Ok(Some(CancellableTransport {
            inner: transport,
            cancel: Arc::clone(&self.cancel),
            slice_reads: self.slice_reads,
            deadline: self.deadline,
        }))
    }
}

impl<T: Transport> Transport for CancellableTransport<T> {
    fn buffers(&mut self) -> &mut dyn Buffers {
        self.inner.buffers()
    }

    fn transmit_output(&mut self, amount: usize, timeout: NextTimeout) -> Result<(), ureq::Error> {
        if self.cancel.load(Ordering::SeqCst) {
            return Err(cancelled_io_err());
        }
        self.inner.transmit_output(amount, timeout)
    }

    fn await_input(&mut self, timeout: NextTimeout) -> Result<bool, ureq::Error> {
        if self.cancel.load(Ordering::SeqCst) {
            return Err(cancelled_io_err());
        }
        if !self.slice_reads {
            return self.inner.await_input(timeout);
        }
        let call_deadline = match timeout.after {
            ureq::unversioned::transport::time::Duration::Exact(d) => {
                (Instant::now() + d).min(self.deadline)
            }
            ureq::unversioned::transport::time::Duration::NotHappening => self.deadline,
        };
        loop {
            if self.cancel.load(Ordering::SeqCst) {
                return Err(cancelled_io_err());
            }
            let Some(rem) = call_deadline.checked_duration_since(Instant::now()) else {
                return Err(ureq::Error::Timeout(timeout.reason));
            };
            if rem.is_zero() {
                return Err(ureq::Error::Timeout(timeout.reason));
            }
            let slice = rem.min(CANCEL_READ_SLICE);
            let slice_timeout = NextTimeout {
                after: ureq::unversioned::transport::time::Duration::Exact(slice),
                reason: timeout.reason,
                per_read: None,
                per_write: timeout.per_write,
            };
            match self.inner.await_input(slice_timeout) {
                Ok(has_data) => return Ok(has_data),
                Err(err) if is_slice_timeout_error(&err) => {
                    if self.cancel.load(Ordering::SeqCst) {
                        return Err(cancelled_io_err());
                    }
                    if Instant::now() >= call_deadline {
                        return Err(ureq::Error::Timeout(timeout.reason));
                    }
                }
                Err(other) => return Err(other),
            }
        }
    }

    fn is_open(&mut self) -> bool {
        !self.cancel.load(Ordering::SeqCst) && self.inner.is_open()
    }

    fn is_tls(&self) -> bool {
        self.inner.is_tls()
    }
}

/// Send an HTTP `POST` request with a JSON body using Siltbed's hardened HTTP policy (§4.7):
/// - Zero redirects (`max_redirects(0)`)
/// - Environment proxies disabled (`proxy(None)`)
/// - Fixed `User-Agent: siltbed`
/// - HTTPS-only unless explicitly marked `is_loopback_http`
/// - Lazy secret file loading with permission/symlink checks before opening any socket
/// - Bounded response size (`max_response_bytes`) and global `deadline`
/// - Fixed error codes that never echo response bodies, request payloads, keys, or URLs
pub fn post_json(
    endpoint: &HttpJsonEndpoint<'_>,
    body_bytes: &[u8],
    max_response_bytes: usize,
    deadline: Instant,
    on_send: impl FnOnce(),
) -> Result<Vec<u8>, HttpClientError> {
    post_json_with_connector(
        endpoint,
        body_bytes,
        max_response_bytes,
        deadline,
        CancellableTcpConnector::new(Arc::new(AtomicBool::new(false)), false, deadline),
        on_send,
    )
}

/// Like [`post_json`], additionally checking `cancel` before loading secrets, before connecting,
/// before writing request bytes, and in short read slices below TLS (covering TLS handshake,
/// response headers, fixed-length bodies, and chunked bodies) so cancellation ends both the worker
/// thread and TCP connection promptly (`docs/REFLECT_PLAN.md` §10.8).
pub fn post_json_cancellable(
    endpoint: &HttpJsonEndpoint<'_>,
    body_bytes: &[u8],
    max_response_bytes: usize,
    deadline: Instant,
    cancel: Arc<AtomicBool>,
    on_send: impl FnOnce(),
) -> Result<Vec<u8>, HttpClientError> {
    post_json_with_connector(
        endpoint,
        body_bytes,
        max_response_bytes,
        deadline,
        CancellableTcpConnector::new(cancel, true, deadline),
        on_send,
    )
}

fn post_json_with_connector(
    endpoint: &HttpJsonEndpoint<'_>,
    body_bytes: &[u8],
    max_response_bytes: usize,
    deadline: Instant,
    connector: CancellableTcpConnector,
    on_send: impl FnOnce(),
) -> Result<Vec<u8>, HttpClientError> {
    let cancel = Arc::clone(&connector.cancel);
    if cancel.load(Ordering::SeqCst) {
        return Err(HttpClientError::Cancelled);
    }

    let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
        return Err(HttpClientError::Timeout);
    };
    if remaining.is_zero() {
        return Err(HttpClientError::Timeout);
    }

    // Load API key lazily right before the request; reject before opening any socket.
    let secret = match endpoint.api_key_name {
        Some(name) => Some(
            secrets::read_secret(endpoint.secrets_dir, name)
                .map_err(|_| HttpClientError::ApiKeyMissing)?,
        ),
        None => None,
    };

    if cancel.load(Ordering::SeqCst) {
        return Err(HttpClientError::Cancelled);
    }

    let config = ureq::Agent::config_builder()
        .proxy(None)
        .max_redirects(0)
        .http_status_as_error(false)
        .user_agent(HTTP_USER_AGENT)
        .https_only(!endpoint.is_loopback_http)
        .timeout_global(Some(remaining))
        .no_delay(true)
        .build();
    let chained_connector = ().chain(connector).chain(RustlsConnector::default());
    let agent = ureq::Agent::with_parts(config, chained_connector, DefaultResolver::default());

    let mut req = agent
        .post(endpoint.url)
        .header("Content-Type", "application/json");
    if let Some(ref key) = secret {
        req = req.header("Authorization", &format!("Bearer {}", key.as_str()));
    }

    on_send();

    if cancel.load(Ordering::SeqCst) {
        return Err(HttpClientError::Cancelled);
    }

    let response = req.send(body_bytes).map_err(|err| {
        if cancel.load(Ordering::SeqCst) {
            HttpClientError::Cancelled
        } else {
            classify_ureq_error(&err)
        }
    })?;

    if cancel.load(Ordering::SeqCst) {
        return Err(HttpClientError::Cancelled);
    }

    let status = response.status().as_u16();
    match status {
        200 => {}
        300..=399 => return Err(HttpClientError::Redirect),
        401 | 403 => return Err(HttpClientError::Unauthorized),
        429 => {
            let retry_after = parse_retry_after(
                response
                    .headers()
                    .get("retry-after")
                    .and_then(|v| v.to_str().ok()),
            );
            return Err(HttpClientError::RateLimited { retry_after });
        }
        400..=499 => return Err(HttpClientError::Rejected),
        500..=599 => return Err(HttpClientError::ServerError),
        _ => return Err(HttpClientError::BadResponse),
    }

    if let Some(cl) = response
        .headers()
        .get("content-length")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<u64>().ok())
        && cl > max_response_bytes as u64
    {
        return Err(HttpClientError::BadResponse);
    }

    let mut body_buf = Vec::new();
    let mut reader = response
        .into_body()
        .into_reader()
        .take((max_response_bytes as u64).saturating_add(1));
    reader.read_to_end(&mut body_buf).map_err(|err| {
        if cancel.load(Ordering::SeqCst) {
            HttpClientError::Cancelled
        } else if is_io_timeout(&err) || Instant::now() >= deadline {
            HttpClientError::Timeout
        } else {
            HttpClientError::BadResponse
        }
    })?;
    if body_buf.len() > max_response_bytes {
        return Err(HttpClientError::BadResponse);
    }

    Ok(body_buf)
}

/// Fixed-code error returned by [`HttpEmbedder`] (§4.7).
///
/// Messages are intentionally static and never contain response bodies, request payloads,
/// API keys, or full endpoint URLs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum HttpEmbedError {
    #[error("remote embedding endpoint rejected credentials")]
    Unauthorized,
    #[error("remote embedding endpoint rate limited the request")]
    RateLimited { retry_after: Option<Duration> },
    #[error("remote embedding endpoint rejected the request")]
    Rejected,
    #[error("remote embedding endpoint returned a server error")]
    ServerError,
    #[error("remote embedding endpoint attempted an HTTP redirect")]
    Redirect,
    #[error("remote embedding request timed out")]
    Timeout,
    #[error("failed to connect to remote embedding endpoint")]
    ConnectionFailed,
    #[error("TLS verification failed for remote embedding endpoint")]
    TlsError,
    #[error("remote embedding endpoint returned an invalid response")]
    BadResponse,
    #[error("remote embedding API key file is missing or invalid")]
    ApiKeyMissing,
    #[error("embedding input exceeds configured byte limit")]
    InputTooLong,
    #[error("egress permit spec_id does not match this HTTP embedder")]
    ConsentSpecMismatch,
}

impl From<HttpClientError> for HttpEmbedError {
    fn from(err: HttpClientError) -> Self {
        match err {
            HttpClientError::Unauthorized => Self::Unauthorized,
            HttpClientError::RateLimited { retry_after } => Self::RateLimited { retry_after },
            HttpClientError::Rejected => Self::Rejected,
            HttpClientError::ServerError => Self::ServerError,
            HttpClientError::Redirect => Self::Redirect,
            HttpClientError::Timeout | HttpClientError::Cancelled => Self::Timeout,
            HttpClientError::ConnectionFailed => Self::ConnectionFailed,
            HttpClientError::TlsError => Self::TlsError,
            HttpClientError::BadResponse => Self::BadResponse,
            HttpClientError::ApiKeyMissing => Self::ApiKeyMissing,
        }
    }
}

impl HttpEmbedError {
    /// Stable machine-readable error code matching §4.7 verbatim.
    pub const fn code(&self) -> &'static str {
        match self {
            Self::Unauthorized => "http_unauthorized",
            Self::RateLimited { .. } => "http_rate_limited",
            Self::Rejected => "http_rejected",
            Self::ServerError => "http_server_error",
            Self::Redirect => "http_redirect",
            Self::Timeout => "timeout",
            Self::ConnectionFailed => "connection_failed",
            Self::TlsError => "tls_error",
            Self::BadResponse => "bad_response",
            Self::ApiKeyMissing => "api_key_missing",
            Self::InputTooLong => "input_too_long",
            Self::ConsentSpecMismatch => "consent_spec_mismatch",
        }
    }

    pub const fn retry_after(&self) -> Option<Duration> {
        match self {
            Self::RateLimited { retry_after } => *retry_after,
            _ => None,
        }
    }
}

/// OpenAI-compatible HTTP embedding client (§4.7).
pub struct HttpEmbedder {
    config: OpenAiCompatibleConfig,
    spec: EmbedSpec,
    spec_id: String,
    secrets_dir: PathBuf,
}

impl HttpEmbedder {
    pub fn new(config: OpenAiCompatibleConfig, secrets_dir: PathBuf) -> Self {
        let spec = config.spec();
        let spec_id = spec.id();
        Self {
            config,
            spec,
            spec_id,
            secrets_dir,
        }
    }

    pub fn config(&self) -> &OpenAiCompatibleConfig {
        &self.config
    }

    pub fn spec(&self) -> &EmbedSpec {
        &self.spec
    }

    pub fn spec_id(&self) -> &str {
        &self.spec_id
    }

    /// Split `text` into contiguous UTF-8 slices so `document_prefix.len() + slice.len() <= max_tokens`
    /// without losing any characters (§4.7). Whitespace-only input returns an empty vector.
    pub fn split<'a>(&self, text: &'a str) -> Result<Vec<&'a str>, EmbedError> {
        if text.trim().is_empty() {
            return Ok(Vec::new());
        }
        let Some(budget) = self
            .spec
            .max_tokens
            .checked_sub(self.spec.document_prefix.len())
            .filter(|&b| b >= 4)
        else {
            return Err(EmbedError::ModelInvalid {
                reason: "invalid_prefix_length",
            });
        };
        Ok(split_by_utf8_bytes(text, budget))
    }

    /// Compute unit-normalized embeddings for user texts that passed `siltbed-store`'s live
    /// egress check (§4.7). Refuses with zero network activity if `spec_id` does not match.
    pub fn embed(
        &self,
        verified: &VerifiedEgressTexts,
        deadline: Instant,
    ) -> Result<Vec<Vec<f32>>, HttpEmbedError> {
        self.embed_with_meter(verified, deadline, || {})
    }

    /// Like [`Self::embed`], additionally invoking `on_send` immediately before dispatching the
    /// HTTP request over the network (after all local preflight checks such as `spec_id`, byte
    /// limits, deadline, and API key file loading have succeeded, §4.7).
    pub fn embed_with_meter(
        &self,
        verified: &VerifiedEgressTexts,
        deadline: Instant,
        on_send: impl FnOnce(),
    ) -> Result<Vec<Vec<f32>>, HttpEmbedError> {
        if verified.spec_id() != self.spec_id {
            return Err(HttpEmbedError::ConsentSpecMismatch);
        }
        let slices: Vec<&str> = verified.texts().iter().map(String::as_str).collect();
        self.send_request(verified.kind(), &slices, deadline, true, on_send)
    }

    /// Compute embeddings for compile-time hardcoded sample texts ONLY (`silt embedding test`, §4.7).
    /// Intentionally omits configured `query_prefix` / `document_prefix` so test probes send only
    /// the static literals.
    pub fn embed_static_samples(
        &self,
        kind: EmbedKind,
        texts: &[&'static str],
        deadline: Instant,
    ) -> Result<Vec<Vec<f32>>, HttpEmbedError> {
        self.send_request(kind, texts, deadline, false, || {})
    }

    fn send_request(
        &self,
        kind: EmbedKind,
        texts: &[&str],
        deadline: Instant,
        apply_prefix: bool,
        on_send: impl FnOnce(),
    ) -> Result<Vec<Vec<f32>>, HttpEmbedError> {
        if texts.is_empty() {
            return Ok(Vec::new());
        }

        let inputs = self.prepare_inputs(kind, texts, apply_prefix)?;

        let url = format!("{}/embeddings", self.config.base_url);
        let payload = EmbeddingsRequestBody {
            model: &self.config.model,
            input: &inputs,
            encoding_format: "float",
            dimensions: self.config.send_dimensions.then_some(self.spec.dimensions),
        };
        let body_bytes = serde_json::to_vec(&payload).map_err(|_| HttpEmbedError::BadResponse)?;
        let max_bytes = max_response_bytes(texts.len(), self.spec.dimensions);

        let endpoint = HttpJsonEndpoint {
            url: &url,
            is_loopback_http: self.config.is_loopback_http,
            api_key_name: self.config.api_key_name.as_deref(),
            secrets_dir: &self.secrets_dir,
        };
        let body_buf = post_json(&endpoint, &body_bytes, max_bytes, deadline, on_send)?;

        parse_and_align_response(&body_buf, texts.len(), self.spec.dimensions)
    }

    fn prepare_inputs(
        &self,
        kind: EmbedKind,
        texts: &[&str],
        apply_prefix: bool,
    ) -> Result<Vec<String>, HttpEmbedError> {
        let prefix = if apply_prefix {
            self.spec.prefix(kind)
        } else {
            ""
        };
        let max_bytes = self.spec.max_tokens;
        let Some(budget) = max_bytes.checked_sub(prefix.len()) else {
            return Err(HttpEmbedError::InputTooLong);
        };
        let mut out = Vec::with_capacity(texts.len());
        for raw in texts {
            let trimmed = raw.trim();
            match kind {
                EmbedKind::Document => {
                    if trimmed.len() > budget {
                        return Err(HttpEmbedError::InputTooLong);
                    }
                    let mut s = String::with_capacity(prefix.len() + trimmed.len());
                    s.push_str(prefix);
                    s.push_str(trimmed);
                    out.push(s);
                }
                EmbedKind::Query => {
                    let cut = floor_char_boundary(trimmed, budget);
                    let mut s = String::with_capacity(prefix.len() + cut);
                    s.push_str(prefix);
                    s.push_str(&trimmed[..cut]);
                    out.push(s);
                }
            }
        }
        Ok(out)
    }
}

#[derive(Serialize)]
struct EmbeddingsRequestBody<'a> {
    model: &'a str,
    input: &'a [String],
    encoding_format: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    dimensions: Option<usize>,
}

#[derive(Deserialize)]
struct EmbeddingsResponseBody {
    data: Vec<EmbeddingItem>,
}

#[derive(Deserialize)]
struct EmbeddingItem {
    index: usize,
    embedding: Vec<f32>,
}

fn parse_and_align_response(
    body: &[u8],
    expected_count: usize,
    dimensions: usize,
) -> Result<Vec<Vec<f32>>, HttpEmbedError> {
    let parsed: EmbeddingsResponseBody =
        serde_json::from_slice(body).map_err(|_| HttpEmbedError::BadResponse)?;
    if parsed.data.len() != expected_count {
        return Err(HttpEmbedError::BadResponse);
    }

    let mut slots: Vec<Option<Vec<f32>>> = vec![None; expected_count];
    for item in parsed.data {
        let Some(slot) = slots.get_mut(item.index) else {
            return Err(HttpEmbedError::BadResponse);
        };
        if slot.is_some() {
            return Err(HttpEmbedError::BadResponse);
        }
        *slot = Some(item.embedding);
    }

    let mut aligned = Vec::with_capacity(expected_count);
    for slot in slots {
        let Some(vec) = slot else {
            return Err(HttpEmbedError::BadResponse);
        };
        aligned.push(vec);
    }

    check_and_normalize(aligned, expected_count, dimensions)
        .map_err(|_| HttpEmbedError::BadResponse)
}

fn max_response_bytes(count: usize, dimensions: usize) -> usize {
    let per_item = dimensions
        .saturating_mul(BYTES_PER_FLOAT_BOUND)
        .saturating_add(PER_ITEM_OVERHEAD_BYTES);
    BASE_RESPONSE_OVERHEAD_BYTES.saturating_add(count.saturating_mul(per_item))
}

fn parse_retry_after(header: Option<&str>) -> Option<Duration> {
    let raw = header?.trim();
    if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let secs = raw.parse::<u64>().ok()?;
    Some(Duration::from_secs(secs).min(MAX_RETRY_AFTER))
}

fn classify_ureq_error(err: &ureq::Error) -> HttpClientError {
    match err {
        ureq::Error::Timeout(_) | ureq::Error::BodyStalled => HttpClientError::Timeout,
        ureq::Error::TooManyRedirects | ureq::Error::RedirectFailed => HttpClientError::Redirect,
        ureq::Error::Tls(_)
        | ureq::Error::Rustls(_)
        | ureq::Error::Pem(_)
        | ureq::Error::TlsRequired => HttpClientError::TlsError,
        ureq::Error::ConnectionFailed | ureq::Error::HostNotFound => {
            HttpClientError::ConnectionFailed
        }
        ureq::Error::Io(io_err) if is_io_timeout(io_err) => HttpClientError::Timeout,
        ureq::Error::Io(_) => HttpClientError::ConnectionFailed,
        _ => HttpClientError::BadResponse,
    }
}

/// Split `text` into contiguous slices each of UTF-8 byte length `<= max_bytes`, without losing
/// any characters, preferring newline / sentence / whitespace boundaries.
fn split_by_utf8_bytes(text: &str, max_bytes: usize) -> Vec<&str> {
    if text.len() <= max_bytes {
        return vec![text];
    }
    let mut parts = Vec::new();
    let mut start = 0usize;
    while start < text.len() {
        let remaining = &text[start..];
        if remaining.len() <= max_bytes {
            parts.push(remaining);
            break;
        }
        let hard_end = floor_char_boundary(remaining, max_bytes);
        let candidate = &remaining[..hard_end];
        let cut = choose_preferred_break(candidate).unwrap_or(hard_end);
        let cut = if cut == 0 { hard_end } else { cut };
        parts.push(&remaining[..cut]);
        start += cut;
    }
    parts
}

fn choose_preferred_break(slice: &str) -> Option<usize> {
    // Prefer breaking in the second half so we do not produce tiny degenerate fragments.
    let min_offset = slice.len() / 2;

    if let Some(idx) = slice.rfind('\n') {
        let end = idx + 1;
        if end >= min_offset {
            return Some(end);
        }
    }

    let mut best_sentence: Option<usize> = None;
    let mut best_space: Option<usize> = None;
    for (idx, ch) in slice.char_indices() {
        let end = idx + ch.len_utf8();
        if end < min_offset {
            continue;
        }
        if matches!(ch, '.' | '!' | '?' | '。' | '！' | '？') {
            best_sentence = Some(end);
        } else if ch.is_whitespace() {
            best_space = Some(end);
        }
    }
    best_sentence.or(best_space)
}

fn floor_char_boundary(s: &str, max_bytes: usize) -> usize {
    if max_bytes >= s.len() {
        return s.len();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    end
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::thread;

    use super::*;
    use crate::config::{self, EmbeddingChoice};

    fn make_config(
        base_url: &str,
        send_dimensions: bool,
        api_key: Option<&str>,
    ) -> OpenAiCompatibleConfig {
        let key_line = api_key
            .map(|k| format!("api_key = \"file:{k}\"\n"))
            .unwrap_or_default();
        let toml = format!(
            "version = 1\n[retrieval]\nembedding = \"r\"\n[embedding.r]\nkind = \"openai-compatible\"\nbase_url = \"{base_url}\"\nmodel = \"demo-model\"\ndimensions = 3\nmin_similarity = 0.5\nmax_tokens = 64\nsend_dimensions = {send_dimensions}\n{key_line}"
        );
        match config::parse(&toml) {
            EmbeddingChoice::OpenAiCompatible(c) => c,
            other => panic!("unexpected parse result: {other:?}"),
        }
    }

    struct CapturedRequest {
        raw: String,
    }

    struct OneShotServer {
        base_url: String,
        connections: Arc<AtomicUsize>,
        captured: Arc<Mutex<Vec<CapturedRequest>>>,
        handle: thread::JoinHandle<()>,
    }

    fn spawn_one_shot_server(response_bytes: Vec<u8>, delay: Duration) -> OneShotServer {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let connections = Arc::new(AtomicUsize::new(0));
        let captured = Arc::new(Mutex::new(Vec::new()));
        let conn_c = Arc::clone(&connections);
        let cap_c = Arc::clone(&captured);

        let handle = thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                conn_c.fetch_add(1, Ordering::SeqCst);
                let _ = stream.set_nonblocking(false);
                let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                let mut req_buf = Vec::new();
                let mut tmp = [0u8; 4096];
                let mut content_len = None;
                let mut chunked = false;
                let mut header_end = None;
                loop {
                    match stream.read(&mut tmp) {
                        Ok(0) => break,
                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                        Err(e) => panic!("test HTTP server read failed: {e}"),
                        Ok(n) => {
                            req_buf.extend_from_slice(&tmp[..n]);
                            if header_end.is_none()
                                && let Some(pos) = req_buf.windows(4).position(|w| w == b"\r\n\r\n")
                            {
                                header_end = Some(pos + 4);
                                let hdr_text = String::from_utf8_lossy(&req_buf[..pos]);
                                for line in hdr_text.lines() {
                                    if let Some((k, v)) = line.split_once(':') {
                                        if k.eq_ignore_ascii_case("content-length") {
                                            content_len = v.trim().parse::<usize>().ok();
                                        } else if k.eq_ignore_ascii_case("transfer-encoding")
                                            && v.to_ascii_lowercase().contains("chunked")
                                        {
                                            chunked = true;
                                        }
                                    }
                                }
                            }
                            if let Some(hend) = header_end {
                                if let Some(cl) = content_len {
                                    if req_buf.len() >= hend + cl {
                                        break;
                                    }
                                } else if chunked {
                                    if req_buf[hend..].windows(5).any(|w| w == b"0\r\n\r\n") {
                                        break;
                                    }
                                } else {
                                    break;
                                }
                            }
                        }
                    }
                }
                let hend = header_end.expect("test HTTP server did not receive full headers");
                if let Some(cl) = content_len {
                    assert_eq!(
                        req_buf.len() - hend,
                        cl,
                        "test HTTP server read truncated body"
                    );
                }
                cap_c.lock().unwrap().push(CapturedRequest {
                    raw: String::from_utf8_lossy(&req_buf).into_owned(),
                });
                if !delay.is_zero() {
                    thread::sleep(delay);
                }
                let _ = stream.write_all(&response_bytes);
                let _ = stream.flush();
            }
        });

        OneShotServer {
            base_url: format!("http://{addr}/v1"),
            connections,
            captured,
            handle,
        }
    }

    #[test]
    fn byte_split_preserves_every_character_across_ascii_cjk_and_emoji() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = make_config("http://127.0.0.1:1/v1", false, None);
        let emb = HttpEmbedder::new(cfg, tmp.path().to_path_buf());

        assert_eq!(emb.split("   \n\t  ").unwrap(), Vec::<&str>::new());

        let text = "Hello world. 这是一段中文测试句子，包含很多字。🚀✨🎉 More text after emoji\nsecond line here with words.";
        let parts = emb.split(text).unwrap();
        assert!(parts.len() >= 2);
        assert_eq!(parts.concat(), text);
        for p in &parts {
            assert!(p.len() <= emb.spec().max_tokens);
        }
    }

    #[test]
    fn http_embedder_aligns_indices_normalizes_and_checks_headers() {
        let tmp = tempfile::tempdir().unwrap();
        let secrets_dir = tmp.path().join("secrets");
        let demo_key = ["sk-", "demo-key-", "httpunit1234567890"].concat();
        secrets::write_secret(&secrets_dir, "k1", &demo_key).unwrap();

        let body = r#"{"data":[{"index":1,"embedding":[0.0,3.0,4.0]},{"index":0,"embedding":[3.0,4.0,0.0]}]}"#;
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let OneShotServer {
            base_url,
            connections: conns,
            captured,
            handle,
        } = spawn_one_shot_server(resp.into_bytes(), Duration::ZERO);

        let cfg = make_config(&base_url, false, Some("k1"));
        let emb = HttpEmbedder::new(cfg, secrets_dir);
        let verified = VerifiedEgressTexts::from_store_egress_check(
            emb.spec_id().to_owned(),
            1,
            EmbedKind::Document,
            vec!["alpha".into(), "beta".into()],
        );

        let vecs = emb
            .embed(&verified, Instant::now() + Duration::from_secs(5))
            .unwrap();
        handle.join().unwrap();

        assert_eq!(conns.load(Ordering::SeqCst), 1);
        assert_eq!(vecs.len(), 2);
        assert!((vecs[0][0] - 0.6).abs() < 1e-6 && (vecs[0][1] - 0.8).abs() < 1e-6);
        assert!((vecs[1][1] - 0.6).abs() < 1e-6 && (vecs[1][2] - 0.8).abs() < 1e-6);

        let raw_req = &captured.lock().unwrap()[0].raw;
        assert!(raw_req.starts_with("POST /v1/embeddings HTTP/1.1\r\n"));
        assert!(
            raw_req
                .to_ascii_lowercase()
                .contains("user-agent: siltbed\r\n")
        );
        assert!(raw_req.contains(&format!("Bearer {demo_key}")));
        assert!(raw_req.contains("\"encoding_format\":\"float\""));
        assert!(!raw_req.contains("\"dimensions\""));
    }

    #[test]
    fn http_embedder_rejects_mismatched_spec_and_missing_key_with_zero_connections() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();

        let tmp = tempfile::tempdir().unwrap();
        let cfg = make_config(&format!("http://{addr}/v1"), false, Some("missing-key"));
        let emb = HttpEmbedder::new(cfg, tmp.path().join("secrets"));

        // Wrong spec_id -> ConsentSpecMismatch, zero connections.
        let wrong_spec = VerifiedEgressTexts::from_store_egress_check(
            "0".repeat(64),
            1,
            EmbedKind::Query,
            vec!["hello".into()],
        );
        assert_eq!(
            emb.embed(&wrong_spec, Instant::now() + Duration::from_secs(5)),
            Err(HttpEmbedError::ConsentSpecMismatch)
        );

        // Matching spec_id but missing API key -> ApiKeyMissing, zero connections.
        let right_spec = VerifiedEgressTexts::from_store_egress_check(
            emb.spec_id().to_owned(),
            1,
            EmbedKind::Query,
            vec!["hello".into()],
        );
        assert_eq!(
            emb.embed(&right_spec, Instant::now() + Duration::from_secs(5)),
            Err(HttpEmbedError::ApiKeyMissing)
        );

        assert!(
            listener.accept().is_err(),
            "server must receive zero TCP connections"
        );
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn http_embedder_maps_redirect_errors_retry_after_oversized_and_never_leaks_body() {
        let tmp = tempfile::tempdir().unwrap();
        let secrets_dir = tmp.path().join("secrets");

        // 1. Redirect -> http_redirect
        {
            let resp = b"HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:9/evil\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
            let srv = spawn_one_shot_server(resp.to_vec(), Duration::ZERO);
            let emb =
                HttpEmbedder::new(make_config(&srv.base_url, false, None), secrets_dir.clone());
            let err = emb
                .embed_static_samples(
                    EmbedKind::Query,
                    &["hello"],
                    Instant::now() + Duration::from_secs(5),
                )
                .unwrap_err();
            srv.handle.join().unwrap();
            assert_eq!(err.code(), "http_redirect");
        }

        // 2. 429 with Retry-After clamped to 1 hour
        {
            let resp = b"HTTP/1.1 429 Too Many Requests\r\nRetry-After: 99999\r\nContent-Length: 14\r\nConnection: close\r\n\r\nSECRET_ECHO_42";
            let srv = spawn_one_shot_server(resp.to_vec(), Duration::ZERO);
            let emb =
                HttpEmbedder::new(make_config(&srv.base_url, false, None), secrets_dir.clone());
            let err = emb
                .embed_static_samples(
                    EmbedKind::Query,
                    &["hello"],
                    Instant::now() + Duration::from_secs(5),
                )
                .unwrap_err();
            srv.handle.join().unwrap();
            assert_eq!(err.code(), "http_rate_limited");
            assert_eq!(err.retry_after(), Some(Duration::from_hours(1)));
            assert!(!err.to_string().contains("SECRET_ECHO_42"));
        }

        // 3. 400 echoing secret plaintext must never leak in error Display/Debug
        {
            let echoed = "PLAINTEXT_NEVER_LEAK_XYZ";
            let resp = format!(
                "HTTP/1.1 400 Bad Request\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{echoed}",
                echoed.len()
            );
            let srv = spawn_one_shot_server(resp.into_bytes(), Duration::ZERO);
            let emb =
                HttpEmbedder::new(make_config(&srv.base_url, false, None), secrets_dir.clone());
            let err = emb
                .embed_static_samples(
                    EmbedKind::Query,
                    &["hello"],
                    Instant::now() + Duration::from_secs(5),
                )
                .unwrap_err();
            srv.handle.join().unwrap();
            assert_eq!(err.code(), "http_rejected");
            assert!(!err.to_string().contains(echoed));
            assert!(!format!("{err:?}").contains(echoed));
        }

        // 4. Oversized response -> bad_response
        {
            let huge_len = max_response_bytes(1, 3) + 1024;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {huge_len}\r\nConnection: close\r\n\r\n"
            );
            let srv = spawn_one_shot_server(resp.into_bytes(), Duration::ZERO);
            let emb =
                HttpEmbedder::new(make_config(&srv.base_url, false, None), secrets_dir.clone());
            let err = emb
                .embed_static_samples(
                    EmbedKind::Query,
                    &["hello"],
                    Instant::now() + Duration::from_secs(5),
                )
                .unwrap_err();
            srv.handle.join().unwrap();
            assert_eq!(err.code(), "bad_response");
        }

        // 5. Duplicate/missing index, wrong dimension, zero vector, non-finite -> bad_response
        for bad_body in [
            r#"{"data":[{"index":0,"embedding":[1.0,0.0,0.0]},{"index":0,"embedding":[1.0,0.0,0.0]}]}"#,
            r#"{"data":[{"index":2,"embedding":[1.0,0.0,0.0]}]}"#,
            r#"{"data":[{"index":0,"embedding":[1.0,0.0]}]}"#,
            r#"{"data":[{"index":0,"embedding":[0.0,0.0,0.0]}]}"#,
            r#"{"data":[{"index":0,"embedding":[1e40,0.0,0.0]}]}"#,
            r#"{"data":[{"index":0,"embedding":[NaN,0.0,0.0]}]}"#,
        ] {
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{bad_body}",
                bad_body.len()
            );
            let srv = spawn_one_shot_server(resp.into_bytes(), Duration::ZERO);
            let emb =
                HttpEmbedder::new(make_config(&srv.base_url, false, None), secrets_dir.clone());
            let err = emb
                .embed_static_samples(
                    EmbedKind::Query,
                    &["hello"],
                    Instant::now() + Duration::from_secs(5),
                )
                .unwrap_err();
            srv.handle.join().unwrap();
            assert_eq!(err.code(), "bad_response");
        }

        // 6. Timeout -> timeout
        {
            let resp = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}";
            let srv = spawn_one_shot_server(resp.to_vec(), Duration::from_millis(500));
            let emb = HttpEmbedder::new(make_config(&srv.base_url, false, None), secrets_dir);
            let err = emb
                .embed_static_samples(
                    EmbedKind::Query,
                    &["hello"],
                    Instant::now() + Duration::from_millis(80),
                )
                .unwrap_err();
            srv.handle.join().unwrap();
            assert_eq!(err.code(), "timeout");
        }
    }

    #[test]
    fn embed_static_samples_omits_configured_prefixes_while_embed_includes_them() {
        let tmp = tempfile::tempdir().unwrap();
        let ok_body = r#"{"data":[{"index":0,"embedding":[1.0,0.0,0.0]}]}"#;
        let ok_resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{ok_body}",
            ok_body.len()
        );

        let make_prefixed = |base_url: &str| {
            let toml = format!(
                "version = 1\n[retrieval]\nembedding = \"r\"\n[embedding.r]\nkind = \"openai-compatible\"\nbase_url = \"{base_url}\"\nmodel = \"demo-model\"\ndimensions = 3\nmin_similarity = 0.5\nmax_tokens = 128\nquery_prefix = \"QPREFIX_MARKER: \"\ndocument_prefix = \"DPREFIX_MARKER: \"\n"
            );
            match config::parse(&toml) {
                EmbeddingChoice::OpenAiCompatible(c) => c,
                other => panic!("unexpected parse result: {other:?}"),
            }
        };

        // 1. `embed_static_samples` (Query) must NOT include `query_prefix`.
        let srv1 = spawn_one_shot_server(ok_resp.as_bytes().to_vec(), Duration::ZERO);
        let emb1 = HttpEmbedder::new(make_prefixed(&srv1.base_url), tmp.path().to_path_buf());
        emb1.embed_static_samples(
            EmbedKind::Query,
            &["static probe query"],
            Instant::now() + Duration::from_secs(5),
        )
        .unwrap();
        srv1.handle.join().unwrap();
        let req1 = &srv1.captured.lock().unwrap()[0].raw;
        assert!(req1.contains("static probe query"));
        assert!(!req1.contains("QPREFIX_MARKER"));

        // 2. `embed_static_samples` (Document) must NOT include `document_prefix`.
        let srv2 = spawn_one_shot_server(ok_resp.as_bytes().to_vec(), Duration::ZERO);
        let emb2 = HttpEmbedder::new(make_prefixed(&srv2.base_url), tmp.path().to_path_buf());
        emb2.embed_static_samples(
            EmbedKind::Document,
            &["static probe doc"],
            Instant::now() + Duration::from_secs(5),
        )
        .unwrap();
        srv2.handle.join().unwrap();
        let req2 = &srv2.captured.lock().unwrap()[0].raw;
        assert!(req2.contains("static probe doc"));
        assert!(!req2.contains("DPREFIX_MARKER"));

        // 3. Real `embed` DOES include configured prefix.
        let srv3 = spawn_one_shot_server(ok_resp.into_bytes(), Duration::ZERO);
        let emb3 = HttpEmbedder::new(make_prefixed(&srv3.base_url), tmp.path().to_path_buf());
        let verified = VerifiedEgressTexts::from_store_egress_check(
            emb3.spec_id().to_owned(),
            1,
            EmbedKind::Query,
            vec!["real query".into()],
        );
        emb3.embed(&verified, Instant::now() + Duration::from_secs(5))
            .unwrap();
        srv3.handle.join().unwrap();
        let req3 = &srv3.captured.lock().unwrap()[0].raw;
        assert!(req3.contains("QPREFIX_MARKER: real query"));
    }

    #[test]
    fn embed_with_meter_counts_only_dispatched_requests_regardless_of_outcome() {
        let tmp = tempfile::tempdir().unwrap();
        let secrets_dir = tmp.path().join("secrets");

        // Pre-network rejections must NOT invoke `on_send`:
        let cfg_with_key = make_config("http://127.0.0.1:1/v1", false, Some("missing"));
        let emb_key = HttpEmbedder::new(cfg_with_key, secrets_dir.clone());
        let count = AtomicUsize::new(0);

        // 1. Spec mismatch
        let bad_spec = VerifiedEgressTexts::from_store_egress_check(
            "0".repeat(64),
            1,
            EmbedKind::Query,
            vec!["hi".into()],
        );
        assert_eq!(
            emb_key.embed_with_meter(&bad_spec, Instant::now() + Duration::from_secs(5), || {
                count.fetch_add(1, Ordering::SeqCst);
            }),
            Err(HttpEmbedError::ConsentSpecMismatch)
        );
        // 2. InputTooLong
        let too_long = VerifiedEgressTexts::from_store_egress_check(
            emb_key.spec_id().to_owned(),
            1,
            EmbedKind::Document,
            vec!["x".repeat(200)],
        );
        assert_eq!(
            emb_key.embed_with_meter(&too_long, Instant::now() + Duration::from_secs(5), || {
                count.fetch_add(1, Ordering::SeqCst);
            }),
            Err(HttpEmbedError::InputTooLong)
        );
        // 3. Missing API key
        let ok_verified_for_key = VerifiedEgressTexts::from_store_egress_check(
            emb_key.spec_id().to_owned(),
            1,
            EmbedKind::Query,
            vec!["hi".into()],
        );
        assert_eq!(
            emb_key.embed_with_meter(
                &ok_verified_for_key,
                Instant::now() + Duration::from_secs(5),
                || {
                    count.fetch_add(1, Ordering::SeqCst);
                }
            ),
            Err(HttpEmbedError::ApiKeyMissing)
        );
        assert_eq!(
            count.load(Ordering::SeqCst),
            0,
            "pre-network errors must not increment sent counter"
        );

        // Dispatched HTTP 400 / 500 / 200 MUST all invoke `on_send`:
        for (resp, expect_ok) in [
            (
                b"HTTP/1.1 400 Bad Request\r\nContent-Length: 3\r\nConnection: close\r\n\r\nbad"
                    .to_vec(),
                false,
            ),
            (
                b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 3\r\nConnection: close\r\n\r\nerr"
                    .to_vec(),
                false,
            ),
            (
                b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 48\r\nConnection: close\r\n\r\n{\"data\":[{\"index\":0,\"embedding\":[1.0,0.0,0.0]}]}"
                    .to_vec(),
                true,
            ),
        ] {
            let srv = spawn_one_shot_server(resp, Duration::ZERO);
            let emb = HttpEmbedder::new(make_config(&srv.base_url, false, None), secrets_dir.clone());
            let verified = VerifiedEgressTexts::from_store_egress_check(
                emb.spec_id().to_owned(),
                1,
                EmbedKind::Query,
                vec!["hi".into()],
            );
            let before = count.load(Ordering::SeqCst);
            let res = emb.embed_with_meter(&verified, Instant::now() + Duration::from_secs(5), || {
                count.fetch_add(1, Ordering::SeqCst);
            });
            srv.handle.join().unwrap();
            assert_eq!(res.is_ok(), expect_ok);
            assert_eq!(count.load(Ordering::SeqCst), before + 1);
        }
    }

    #[test]
    fn post_json_cancellable_checks_before_connect_and_before_write() {
        let tmp = tempfile::tempdir().unwrap();

        // 1. Cancel flips right before connect -> zero TCP connections accepted.
        {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            listener.set_nonblocking(true).unwrap();

            let url = format!("http://{addr}/v1/chat/completions");
            let endpoint = HttpJsonEndpoint {
                url: &url,
                is_loopback_http: true,
                api_key_name: None,
                secrets_dir: tmp.path(),
            };
            let cancel = Arc::new(AtomicBool::new(false));
            let cancel_c = Arc::clone(&cancel);
            let err = post_json_cancellable(
                &endpoint,
                b"{\"secret\":\"must_not_send\"}",
                1024,
                Instant::now() + Duration::from_secs(5),
                cancel,
                move || {
                    cancel_c.store(true, Ordering::SeqCst);
                },
            )
            .unwrap_err();
            assert_eq!(err, HttpClientError::Cancelled);
            assert!(
                listener.accept().is_err(),
                "must NOT connect after cancel flips before connect"
            );
        }

        // 2. Cancel flips AFTER TCP connect and BEFORE writing HTTP bytes -> zero bytes sent!
        {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let received = Arc::new(Mutex::new(Vec::<u8>::new()));
            let recv_c = Arc::clone(&received);
            let srv = thread::spawn(move || {
                if let Ok((mut stream, _)) = listener.accept() {
                    let _ = stream.set_nonblocking(false);
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
                    let mut buf = Vec::new();
                    let _ = stream.read_to_end(&mut buf);
                    recv_c.lock().unwrap().extend_from_slice(&buf);
                }
            });

            let url = format!("http://{addr}/v1/chat/completions");
            let endpoint = HttpJsonEndpoint {
                url: &url,
                is_loopback_http: true,
                api_key_name: None,
                secrets_dir: tmp.path(),
            };
            let cancel = Arc::new(AtomicBool::new(false));
            let cancel_hook = Arc::clone(&cancel);
            let mut connector =
                CancellableTcpConnector::new(cancel, true, Instant::now() + Duration::from_secs(5));
            connector.after_connect_hook = Some(Arc::new(move || {
                cancel_hook.store(true, Ordering::SeqCst);
            }));
            let err = post_json_with_connector(
                &endpoint,
                b"{\"secret\":\"must_not_write\"}",
                1024,
                Instant::now() + Duration::from_secs(5),
                connector,
                || {},
            )
            .unwrap_err();
            srv.join().unwrap();
            assert_eq!(err, HttpClientError::Cancelled);
            assert!(
                received.lock().unwrap().is_empty(),
                "must NOT write any request bytes after cancel flips before write"
            );
        }
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn post_json_cancellable_aborts_hung_response_within_1s_and_preserves_slow_success_and_timeout()
    {
        let tmp = tempfile::tempdir().unwrap();

        // 1. Hung response: flipping `cancel` terminates `post_json_cancellable` and closes the
        //    TCP socket within 1 second even while the server keeps its socket open!
        {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let url = format!("http://{addr}/v1/chat/completions");
            let cancel = Arc::new(AtomicBool::new(false));
            let cancel_c = Arc::clone(&cancel);
            let tmp_root = tmp.path().to_path_buf();
            let client = thread::spawn(move || {
                let endpoint = HttpJsonEndpoint {
                    url: &url,
                    is_loopback_http: true,
                    api_key_name: None,
                    secrets_dir: &tmp_root,
                };
                post_json_cancellable(
                    &endpoint,
                    b"{}",
                    1024,
                    Instant::now() + Duration::from_secs(10),
                    cancel_c,
                    || {},
                )
            });

            let (mut srv_stream, _) = listener.accept().unwrap();
            srv_stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let mut req_buf = [0u8; 4096];
            assert!(srv_stream.read(&mut req_buf).unwrap() > 0);

            let t0 = Instant::now();
            cancel.store(true, Ordering::SeqCst);
            let err = client.join().unwrap().unwrap_err();
            let elapsed = t0.elapsed();
            assert_eq!(err, HttpClientError::Cancelled);
            assert!(
                elapsed < Duration::from_secs(1),
                "cancelled HTTP read must return within 1s, took {elapsed:?}"
            );
            // Peer socket must observe EOF (client closed connection) promptly once any remaining
            // buffered request body bytes are drained.
            let mut tail = Vec::new();
            srv_stream
                .read_to_end(&mut tail)
                .expect("client socket must close promptly after cancel");
        }

        // 2. Slow response spanning multiple read slices (~300ms) still succeeds under 5s deadline.
        {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let srv = thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf);
                thread::sleep(Duration::from_millis(320));
                let body = b"{\"ok\":true}";
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.write_all(body);
            });
            let url = format!("http://{addr}/v1/chat/completions");
            let endpoint = HttpJsonEndpoint {
                url: &url,
                is_loopback_http: true,
                api_key_name: None,
                secrets_dir: tmp.path(),
            };
            let bytes = post_json_cancellable(
                &endpoint,
                b"{}",
                1024,
                Instant::now() + Duration::from_secs(5),
                Arc::new(AtomicBool::new(false)),
                || {},
            )
            .unwrap();
            srv.join().unwrap();
            assert_eq!(bytes, b"{\"ok\":true}");
        }

        // 3. Overall deadline (~300ms) is still enforced accurately as Timeout when not cancelled.
        {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let url = format!("http://{addr}/v1/chat/completions");
            let tmp_root = tmp.path().to_path_buf();
            let t0 = Instant::now();
            let client = thread::spawn(move || {
                let endpoint = HttpJsonEndpoint {
                    url: &url,
                    is_loopback_http: true,
                    api_key_name: None,
                    secrets_dir: &tmp_root,
                };
                post_json_cancellable(
                    &endpoint,
                    b"{}",
                    1024,
                    Instant::now() + Duration::from_millis(300),
                    Arc::new(AtomicBool::new(false)),
                    || {},
                )
            });
            let (mut srv_stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 4096];
            let _ = srv_stream.read(&mut buf);
            let err = client.join().unwrap().unwrap_err();
            let elapsed = t0.elapsed();
            assert_eq!(err, HttpClientError::Timeout);
            assert!(
                elapsed >= Duration::from_millis(220) && elapsed < Duration::from_secs(2),
                "expected ~300ms overall timeout, got {elapsed:?}"
            );
            drop(srv_stream);
        }
    }

    fn run_cancel_mid_flight_case(mode: &str) {
        let tmp = tempfile::tempdir().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let tls = mode == "tls";
        let flag = Arc::new(AtomicBool::new(false));
        let c = Arc::clone(&flag);
        let secrets_dir = tmp.path().to_path_buf();
        let handle = thread::spawn(move || {
            let url = format!("{}://{addr}/v1", if tls { "https" } else { "http" });
            let ep = HttpJsonEndpoint {
                url: &url,
                is_loopback_http: !tls,
                api_key_name: None,
                secrets_dir: &secrets_dir,
            };
            post_json_cancellable(
                &ep,
                b"{}",
                1024,
                Instant::now() + Duration::from_secs(5),
                c,
                || {},
            )
        });

        let (mut socket, _) = listener.accept().unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut buf = [0u8; 4096];
        assert!(socket.read(&mut buf).unwrap() > 0);
        if !tls {
            if mode == "length" {
                socket
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{")
                    .unwrap();
            } else {
                socket
                    .write_all(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n1\r\n{\r\n")
                    .unwrap();
            }
        }
        thread::sleep(Duration::from_millis(250));
        if mode == "success" {
            socket.write_all(b"1\r\n}\r\n0\r\n\r\n").unwrap();
            assert_eq!(handle.join().unwrap().unwrap(), b"{}");
            return;
        }

        let t0 = Instant::now();
        flag.store(true, Ordering::SeqCst);
        while !handle.is_finished() && t0.elapsed() < Duration::from_secs(1) {
            thread::sleep(Duration::from_millis(10));
        }
        let finished_within_1s = handle.is_finished();
        let elapsed = t0.elapsed();
        drop(socket);
        assert!(
            finished_within_1s,
            "mode={mode}: worker still active after {elapsed:?} (must exit within 1s on cancel)"
        );
        assert_eq!(handle.join().unwrap(), Err(HttpClientError::Cancelled));
        assert_eq!(
            Arc::strong_count(&flag),
            1,
            "mode={mode}: cancel Arc must have no lingering background owners"
        );
    }

    #[test]
    fn post_json_cancellable_aborts_fixed_length_body_within_1s() {
        run_cancel_mid_flight_case("length");
    }

    #[test]
    fn post_json_cancellable_aborts_chunked_body_within_1s() {
        run_cancel_mid_flight_case("chunked");
    }

    #[test]
    fn post_json_cancellable_aborts_stalled_tls_handshake_within_1s() {
        run_cancel_mid_flight_case("tls");
    }

    #[test]
    fn post_json_cancellable_slow_chunked_response_succeeds() {
        run_cancel_mid_flight_case("success");
    }

    #[test]
    fn post_json_cancellable_stalled_tls_handshake_times_out_as_timeout() {
        let tmp = tempfile::tempdir().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let secrets_dir = tmp.path().to_path_buf();
        let t0 = Instant::now();
        let handle = thread::spawn(move || {
            let url = format!("https://{addr}/v1");
            let ep = HttpJsonEndpoint {
                url: &url,
                is_loopback_http: false,
                api_key_name: None,
                secrets_dir: &secrets_dir,
            };
            post_json_cancellable(
                &ep,
                b"{}",
                1024,
                Instant::now() + Duration::from_millis(300),
                Arc::new(AtomicBool::new(false)),
                || {},
            )
        });
        let (mut socket, _) = listener.accept().unwrap();
        let mut buf = [0u8; 4096];
        assert!(socket.read(&mut buf).unwrap() > 0);
        let err = handle.join().unwrap().unwrap_err();
        let elapsed = t0.elapsed();
        drop(socket);
        assert_eq!(err, HttpClientError::Timeout);
        assert!(
            elapsed >= Duration::from_millis(220) && elapsed < Duration::from_secs(2),
            "expected ~300ms TLS handshake timeout, got {elapsed:?}"
        );
    }
}
