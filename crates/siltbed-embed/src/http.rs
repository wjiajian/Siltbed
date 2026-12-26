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
use std::path::PathBuf;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use siltbed_core::embedding::{EmbedKind, EmbedSpec, VerifiedEgressTexts, check_and_normalize};
use thiserror::Error;

use crate::EmbedError;
use crate::config::OpenAiCompatibleConfig;
use crate::secrets;

const HTTP_USER_AGENT: &str = "siltbed";
const MAX_RETRY_AFTER: Duration = Duration::from_hours(1);
const BASE_RESPONSE_OVERHEAD_BYTES: usize = 64 * 1024;
const PER_ITEM_OVERHEAD_BYTES: usize = 256;
const BYTES_PER_FLOAT_BOUND: usize = 32;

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

        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            return Err(HttpEmbedError::Timeout);
        };
        if remaining.is_zero() {
            return Err(HttpEmbedError::Timeout);
        }

        // Load API key lazily right before the request; reject before opening any socket.
        let secret = match self.config.api_key_name.as_deref() {
            Some(name) => Some(
                secrets::read_secret(&self.secrets_dir, name)
                    .map_err(|_| HttpEmbedError::ApiKeyMissing)?,
            ),
            None => None,
        };

        let agent: ureq::Agent = ureq::Agent::config_builder()
            .proxy(None)
            .max_redirects(0)
            .http_status_as_error(false)
            .user_agent(HTTP_USER_AGENT)
            .https_only(!self.config.is_loopback_http)
            .timeout_global(Some(remaining))
            .no_delay(true)
            .build()
            .into();

        let endpoint = format!("{}/embeddings", self.config.base_url);
        let payload = EmbeddingsRequestBody {
            model: &self.config.model,
            input: &inputs,
            encoding_format: "float",
            dimensions: self.config.send_dimensions.then_some(self.spec.dimensions),
        };
        let body_bytes = serde_json::to_vec(&payload).map_err(|_| HttpEmbedError::BadResponse)?;

        let mut req = agent
            .post(&endpoint)
            .header("Content-Type", "application/json");
        if let Some(ref key) = secret {
            req = req.header("Authorization", &format!("Bearer {}", key.as_str()));
        }

        on_send();

        let response = req
            .send(body_bytes.as_slice())
            .map_err(|err| classify_ureq_error(&err))?;

        let status = response.status().as_u16();
        match status {
            200 => {}
            300..=399 => return Err(HttpEmbedError::Redirect),
            401 | 403 => return Err(HttpEmbedError::Unauthorized),
            429 => {
                let retry_after = parse_retry_after(
                    response
                        .headers()
                        .get("retry-after")
                        .and_then(|v| v.to_str().ok()),
                );
                return Err(HttpEmbedError::RateLimited { retry_after });
            }
            400..=499 => return Err(HttpEmbedError::Rejected),
            500..=599 => return Err(HttpEmbedError::ServerError),
            _ => return Err(HttpEmbedError::BadResponse),
        }

        let max_bytes = max_response_bytes(texts.len(), self.spec.dimensions);
        if let Some(cl) = response
            .headers()
            .get("content-length")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.trim().parse::<u64>().ok())
            && cl > max_bytes as u64
        {
            return Err(HttpEmbedError::BadResponse);
        }

        let mut body_buf = Vec::new();
        let mut reader = response
            .into_body()
            .into_reader()
            .take((max_bytes as u64).saturating_add(1));
        reader.read_to_end(&mut body_buf).map_err(|err| {
            if err.kind() == std::io::ErrorKind::TimedOut || Instant::now() >= deadline {
                HttpEmbedError::Timeout
            } else {
                HttpEmbedError::BadResponse
            }
        })?;
        if body_buf.len() > max_bytes {
            return Err(HttpEmbedError::BadResponse);
        }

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

fn classify_ureq_error(err: &ureq::Error) -> HttpEmbedError {
    match err {
        ureq::Error::Timeout(_) | ureq::Error::BodyStalled => HttpEmbedError::Timeout,
        ureq::Error::TooManyRedirects | ureq::Error::RedirectFailed => HttpEmbedError::Redirect,
        ureq::Error::Tls(_)
        | ureq::Error::Rustls(_)
        | ureq::Error::Pem(_)
        | ureq::Error::TlsRequired => HttpEmbedError::TlsError,
        ureq::Error::ConnectionFailed | ureq::Error::HostNotFound => {
            HttpEmbedError::ConnectionFailed
        }
        ureq::Error::Io(io_err) if io_err.kind() == std::io::ErrorKind::TimedOut => {
            HttpEmbedError::Timeout
        }
        ureq::Error::Io(_) => HttpEmbedError::ConnectionFailed,
        _ => HttpEmbedError::BadResponse,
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
                let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                let mut req_buf = Vec::new();
                let mut tmp = [0u8; 4096];
                let mut content_len = None;
                let mut header_end = None;
                loop {
                    match stream.read(&mut tmp) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            req_buf.extend_from_slice(&tmp[..n]);
                            if header_end.is_none()
                                && let Some(pos) = req_buf.windows(4).position(|w| w == b"\r\n\r\n")
                            {
                                header_end = Some(pos + 4);
                                let hdr_text = String::from_utf8_lossy(&req_buf[..pos]);
                                for line in hdr_text.lines() {
                                    if let Some((k, v)) = line.split_once(':')
                                        && k.eq_ignore_ascii_case("content-length")
                                    {
                                        content_len = v.trim().parse::<usize>().ok();
                                    }
                                }
                            }
                            if let Some(hend) = header_end {
                                let cl = content_len.unwrap_or(0);
                                if req_buf.len() >= hend + cl {
                                    break;
                                }
                            }
                        }
                    }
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
}
