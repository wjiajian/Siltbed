//! HTTP/1.1-over-UDS connector shared by `AgentClient` and `HumanClient` (§3.14).
//!
//! Enforces:
//! - Direct Unix Domain Socket transport (no HTTP proxy, no redirect following).
//! - Fixed `Host: localhost` header and no `Origin` header.
//! - Response body cap (`MAX_RESPONSE_BODY_BYTES`, 8 MiB) via streaming `Limited`.
//! - Per-request timeout (default 10 s; unlimited for `purge`, `backup`, `scan`).
//! - One-time `rpc_version` handshake per client instance, replacing older daemons via
//!   `POST /v1/shutdown` and refusing to talk to newer daemons (`ClientOutdated`).
//! - On-demand `silt daemon --detached` spawning with strict environment allowlist and
//!   `EPERM`/`EACCES` sandbox detection without spawning.

use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use http::{Method, Request, StatusCode};
use http_body_util::{BodyExt, Empty, Full, LengthLimitError, Limited};
use hyper::body::Bytes;
use hyper_util::rt::TokioIo;
use serde::Serialize;
use serde::de::DeserializeOwned;
use siltbed_core::api::limits::{
    DEFAULT_REQUEST_TIMEOUT_MS, DEFAULT_SPAWN_TIMEOUT_MS, MAX_DAEMON_LOG_BYTES,
    MAX_REQUEST_BODY_BYTES, MAX_RESPONSE_BODY_BYTES, SPAWN_POLL_INTERVAL_MS,
    SPAWN_RESPAWN_DELAY_MS,
};
use siltbed_core::api::rpc::{
    ErrorEnvelope, HelloResponse, RPC_VERSION, ShutdownRequest, ShutdownResponse,
};
use siltbed_core::paths::{SILTBED_HOME_ENV, SiltbedPaths};
use tokio::sync::Mutex;

use crate::error::ApiError;
use crate::routes::{self, error_codes};

/// Environment variables passed through to on-demand spawned `silt daemon --detached` (§3.14).
const ENV_ALLOWLIST: &[&str] = &[
    "HOME",
    "USER",
    "LOGNAME",
    "TMPDIR",
    "LANG",
    SILTBED_HOME_ENV,
    "RUST_LOG",
];

/// Name of the daemon log file under `<root>/run/`.
pub const DAEMON_LOG_FILENAME: &str = "memoryd.log";

#[derive(Debug, Clone)]
enum SpawnPolicy {
    /// Never spawn a daemon, and never shut down an older running daemon (legacy `Connector::new`
    /// behavior: returns `DaemonUnavailable` if running daemon is older).
    Never,
    /// Spawn the executable when absent, and shut down + replace an older running daemon.
    SpawnOrReplace(PathBuf),
    /// Never shut down an older running daemon (returns [`ApiError::DaemonOutdated`], §4, §11.2).
    /// When `Some(path)`, spawns `path` only if no daemon is running; when `None`, never spawns.
    NoReplace(Option<PathBuf>),
}

impl SpawnPolicy {
    fn executable(&self) -> Option<&Path> {
        match self {
            Self::Never | Self::NoReplace(None) => None,
            Self::SpawnOrReplace(p) | Self::NoReplace(Some(p)) => Some(p.as_path()),
        }
    }

    const fn can_spawn(&self) -> bool {
        matches!(self, Self::SpawnOrReplace(_) | Self::NoReplace(Some(_)))
    }

    /// Whether this connector uses strict desktop (`NoReplace`) semantics instead of legacy CLI/MCP
    /// behavior:
    /// 1. Never auto-resends a `POST` after structured `shutting_down` (desktop mutations must not
    ///    silently replay once transmitted; `GET /v1/hello` still waits/respawns as usual).
    /// 2. Re-verifies `rpc_version` on every subsequent `GET /v1/hello` so a long-lived desktop
    ///    session notices an externally replaced daemon immediately without shutting it down.
    /// 3. Preserves mid-body `hyper::Error` disconnects as `ApiError::Hyper` so `siltbed-app`
    ///    classifies them as `OutcomeUnknown`, while legacy `Never`/`SpawnOrReplace` keep
    ///    `ApiError::DaemonUnavailable` (which `silt stop` and MCP error mapping rely on).
    const fn strict_no_replace_semantics(&self) -> bool {
        matches!(self, Self::NoReplace(_))
    }
}

#[derive(Debug)]
pub struct Connector {
    paths: SiltbedPaths,
    spawn_policy: SpawnPolicy,
    request_timeout: Duration,
    spawn_timeout: Duration,
    handshake: Mutex<bool>,
}

/// Low-level outcome of a single UDS HTTP exchange so connection-refused/ENOENT
/// can be distinguished from transport/protocol failures.
enum RawCallError {
    ConnectUnavailable,
    SandboxBlocked(PathBuf),
    Api(ApiError),
}

impl Connector {
    pub fn new(paths: SiltbedPaths) -> Self {
        Self {
            paths,
            spawn_policy: SpawnPolicy::Never,
            request_timeout: Duration::from_millis(DEFAULT_REQUEST_TIMEOUT_MS),
            spawn_timeout: Duration::from_millis(DEFAULT_SPAWN_TIMEOUT_MS),
            handshake: Mutex::new(false),
        }
    }

    #[must_use]
    pub fn with_daemon_executable(&self, path: PathBuf) -> Self {
        Self {
            paths: self.paths.clone(),
            spawn_policy: SpawnPolicy::SpawnOrReplace(path),
            request_timeout: self.request_timeout,
            spawn_timeout: self.spawn_timeout,
            handshake: Mutex::new(false),
        }
    }

    /// Spawn `path` (`silt daemon --detached`) only when no daemon is running; never send
    /// `/v1/shutdown` to an older running daemon (returns [`ApiError::DaemonOutdated`], §11.2).
    #[must_use]
    pub fn with_daemon_executable_if_absent(&self, path: PathBuf) -> Self {
        Self {
            paths: self.paths.clone(),
            spawn_policy: SpawnPolicy::NoReplace(Some(path)),
            request_timeout: self.request_timeout,
            spawn_timeout: self.spawn_timeout,
            handshake: Mutex::new(false),
        }
    }

    /// Connect to an already-running daemon without spawning and without shutting down an older
    /// daemon (returns [`ApiError::DaemonOutdated`] if the daemon is older, §11.2).
    #[must_use]
    pub fn with_no_replace(&self) -> Self {
        Self {
            paths: self.paths.clone(),
            spawn_policy: SpawnPolicy::NoReplace(None),
            request_timeout: self.request_timeout,
            spawn_timeout: self.spawn_timeout,
            handshake: Mutex::new(false),
        }
    }

    #[must_use]
    pub fn with_request_timeout(&self, timeout: Duration) -> Self {
        Self {
            paths: self.paths.clone(),
            spawn_policy: self.spawn_policy.clone(),
            request_timeout: timeout,
            spawn_timeout: self.spawn_timeout,
            handshake: Mutex::new(false),
        }
    }

    #[must_use]
    pub fn with_spawn_timeout(&self, timeout: Duration) -> Self {
        Self {
            paths: self.paths.clone(),
            spawn_policy: self.spawn_policy.clone(),
            request_timeout: self.request_timeout,
            spawn_timeout: timeout,
            handshake: Mutex::new(false),
        }
    }

    /// Ensure the daemon is reachable and `rpc_version` has been verified on this connector
    /// without issuing a redundant `/v1/hello` if already verified.
    pub async fn ensure_ready(&self) -> Result<(), ApiError> {
        let sock = self.paths.validated_daemon_socket()?;
        let _ = self.ensure_ready_returning_hello(&sock).await?;
        Ok(())
    }

    pub fn paths(&self) -> &SiltbedPaths {
        &self.paths
    }

    pub fn daemon_log_path(&self) -> PathBuf {
        self.paths.run_dir().join(DAEMON_LOG_FILENAME)
    }

    /// Perform `GET /v1/hello` after ensuring daemon readiness and protocol compatibility.
    pub async fn hello(&self) -> Result<HelloResponse, ApiError> {
        let sock = self.paths.validated_daemon_socket()?;
        if let Some(hello) = self.ensure_ready_returning_hello(&sock).await? {
            return Ok(hello);
        }
        // Already verified on an earlier call; execute a fresh GET /v1/hello.
        let timeout = Some(self.request_timeout);
        match self.raw_get_json(&sock, routes::HELLO, timeout).await {
            Ok(resp) => self.validate_subsequent_hello(resp).await,
            Err(RawCallError::ConnectUnavailable) => {
                self.reset_handshake().await;
                if self.spawn_policy.can_spawn() {
                    if let Some(hello) = self.ensure_ready_returning_hello(&sock).await? {
                        return Ok(hello);
                    }
                    match self.raw_get_json(&sock, routes::HELLO, timeout).await {
                        Ok(resp) => return self.validate_subsequent_hello(resp).await,
                        Err(err) => {
                            if should_reset_handshake(&err) {
                                self.reset_handshake().await;
                            }
                            return Err(self.finish_raw_err(err));
                        }
                    }
                }
                Err(self.finish_raw_err(RawCallError::ConnectUnavailable))
            }
            Err(err) => {
                if should_reset_handshake(&err) {
                    self.reset_handshake().await;
                }
                Err(self.finish_raw_err(err))
            }
        }
    }

    async fn validate_subsequent_hello(
        &self,
        resp: HelloResponse,
    ) -> Result<HelloResponse, ApiError> {
        if !self.spawn_policy.strict_no_replace_semantics() || resp.rpc_version == RPC_VERSION {
            return Ok(resp);
        }
        self.reset_handshake().await;
        if resp.rpc_version > RPC_VERSION {
            Err(ApiError::ClientOutdated {
                client: RPC_VERSION,
                daemon: resp.rpc_version,
            })
        } else {
            Err(ApiError::DaemonOutdated {
                client: RPC_VERSION,
                daemon: resp.rpc_version,
            })
        }
    }

    /// Perform `POST <path>` with a JSON body using the default request timeout.
    pub async fn post_json<Req, Resp>(&self, uri_path: &str, body: &Req) -> Result<Resp, ApiError>
    where
        Req: Serialize,
        Resp: DeserializeOwned,
    {
        self.post_json_with_timeout(uri_path, body, Some(self.request_timeout))
            .await
    }

    /// Perform `POST <path>` with no request timeout (for `purge`, `backup`, `scan`, §3.14).
    pub async fn post_json_unlimited<Req, Resp>(
        &self,
        uri_path: &str,
        body: &Req,
    ) -> Result<Resp, ApiError>
    where
        Req: Serialize,
        Resp: DeserializeOwned,
    {
        self.post_json_with_timeout(uri_path, body, None).await
    }

    /// Send a single `POST <uri_path>` directly to an already-running daemon socket without
    /// spawning or performing the `/v1/hello` handshake, bounded strictly by `timeout` (§3.5).
    /// Returns `None` if the daemon is not running, unreachable, hung past `timeout`, or replies
    /// with an error.
    pub async fn probe_running_post_json<Req, Resp>(
        &self,
        uri_path: &str,
        body: &Req,
        timeout: Duration,
    ) -> Option<Resp>
    where
        Req: Serialize,
        Resp: DeserializeOwned,
    {
        let sock = self.paths.validated_daemon_socket().ok()?;
        let payload = serde_json::to_vec(body).ok()?;
        if payload.len() > MAX_REQUEST_BODY_BYTES {
            return None;
        }
        self.raw_post_bytes(&sock, uri_path, Bytes::from(payload), Some(timeout))
            .await
            .ok()
    }

    async fn post_json_with_timeout<Req, Resp>(
        &self,
        uri_path: &str,
        body: &Req,
        timeout: Option<Duration>,
    ) -> Result<Resp, ApiError>
    where
        Req: Serialize,
        Resp: DeserializeOwned,
    {
        let sock = self.paths.validated_daemon_socket()?;
        let payload = serde_json::to_vec(body)?;
        if payload.len() > MAX_REQUEST_BODY_BYTES {
            return Err(ApiError::RequestTooLarge {
                actual: payload.len(),
                limit: MAX_REQUEST_BODY_BYTES,
            });
        }

        let _ = self.ensure_ready_returning_hello(&sock).await?;

        match self
            .raw_post_bytes(&sock, uri_path, Bytes::from(payload.clone()), timeout)
            .await
        {
            Ok(resp) => Ok(resp),
            // If the daemon was shutting down or disappeared before we connected, reset the cached
            // handshake so the next connection re-verifies `rpc_version`; respawn once if configured.
            Err(RawCallError::ConnectUnavailable) => {
                self.reset_handshake().await;
                if self.spawn_policy.can_spawn() {
                    let _ = self.ensure_ready_returning_hello(&sock).await?;
                    return match self
                        .raw_post_bytes(&sock, uri_path, Bytes::from(payload), timeout)
                        .await
                    {
                        Ok(resp) => Ok(resp),
                        Err(err) => {
                            if should_reset_handshake(&err) {
                                self.reset_handshake().await;
                            }
                            Err(self.finish_raw_err(err))
                        }
                    };
                }
                Err(self.finish_raw_err(RawCallError::ConnectUnavailable))
            }
            Err(err) => {
                if should_reset_handshake(&err) {
                    self.reset_handshake().await;
                }
                Err(self.finish_raw_err(err))
            }
        }
    }

    async fn reset_handshake(&self) {
        let mut verified = self.handshake.lock().await;
        *verified = false;
    }

    /// Run the once-per-client-instance readiness & `rpc_version` check.
    /// Returns `Some(HelloResponse)` when a handshake occurred on this call, or `None` if already verified.
    async fn ensure_ready_returning_hello(
        &self,
        sock: &Path,
    ) -> Result<Option<HelloResponse>, ApiError> {
        let mut verified = self.handshake.lock().await;
        if *verified {
            return Ok(None);
        }

        let deadline = Instant::now() + self.spawn_timeout;
        let hello = self.connect_or_spawn_hello(sock, deadline).await?;
        let final_hello = self
            .check_and_reconcile_version(sock, hello, deadline)
            .await?;
        *verified = true;
        Ok(Some(final_hello))
    }

    async fn connect_or_spawn_hello(
        &self,
        sock: &Path,
        deadline: Instant,
    ) -> Result<HelloResponse, ApiError> {
        match self.probe_hello(sock, deadline).await {
            Ok(hello) => Ok(hello),
            Err(RawCallError::SandboxBlocked(path)) => Err(ApiError::SandboxBlocked { path }),
            Err(RawCallError::ConnectUnavailable) => {
                if self.spawn_policy.can_spawn() {
                    self.spawn_and_wait_hello(sock, deadline).await
                } else {
                    Err(ApiError::DaemonUnavailable {
                        log: self.daemon_log_path(),
                    })
                }
            }
            Err(RawCallError::Api(err)) => Err(err),
        }
    }

    async fn check_and_reconcile_version(
        &self,
        sock: &Path,
        hello: HelloResponse,
        deadline: Instant,
    ) -> Result<HelloResponse, ApiError> {
        if hello.rpc_version == RPC_VERSION {
            return Ok(hello);
        }
        if hello.rpc_version > RPC_VERSION {
            return Err(ApiError::ClientOutdated {
                client: RPC_VERSION,
                daemon: hello.rpc_version,
            });
        }

        // Daemon is older than this client:
        // - `Never`: refuse to shut down and preserve existing `DaemonUnavailable` behavior.
        // - `NoReplace`: never shut down; return `DaemonOutdated` (§4, §11.2).
        // - `SpawnOrReplace`: request shutdown, wait for socket disappearance, then respawn (§3.14).
        match &self.spawn_policy {
            SpawnPolicy::Never => {
                return Err(ApiError::DaemonUnavailable {
                    log: self.daemon_log_path(),
                });
            }
            SpawnPolicy::NoReplace(_) => {
                return Err(ApiError::DaemonOutdated {
                    client: RPC_VERSION,
                    daemon: hello.rpc_version,
                });
            }
            SpawnPolicy::SpawnOrReplace(_) => {}
        }

        // Request shutdown, wait for socket disappearance, then spawn a fresh daemon (§3.14).
        let shutdown_req = ShutdownRequest {
            client_rpc_version: RPC_VERSION,
        };
        let payload = serde_json::to_vec(&shutdown_req)?;
        let remaining = deadline.saturating_duration_since(Instant::now());
        let timeout = Some(
            remaining
                .min(self.request_timeout)
                .max(Duration::from_millis(1)),
        );
        match self
            .raw_post_bytes::<ShutdownResponse>(
                sock,
                routes::SHUTDOWN,
                Bytes::from(payload),
                timeout,
            )
            .await
        {
            Ok(_) | Err(RawCallError::ConnectUnavailable) => {}
            Err(err) => return Err(self.finish_raw_err(err)),
        }

        self.wait_socket_gone(sock, deadline).await?;

        let upgraded = self.spawn_and_wait_hello(sock, deadline).await?;
        if upgraded.rpc_version > RPC_VERSION {
            return Err(ApiError::ClientOutdated {
                client: RPC_VERSION,
                daemon: upgraded.rpc_version,
            });
        }
        if upgraded.rpc_version < RPC_VERSION {
            return Err(ApiError::DaemonUnavailable {
                log: self.daemon_log_path(),
            });
        }
        Ok(upgraded)
    }

    async fn wait_socket_gone(&self, sock: &Path, deadline: Instant) -> Result<(), ApiError> {
        let poll = Duration::from_millis(SPAWN_POLL_INTERVAL_MS);
        while Instant::now() < deadline {
            if !sock.exists() {
                return Ok(());
            }
            // Even if the socket entry lingers briefly, probe whether it already refuses connections.
            match self.probe_hello(sock, deadline).await {
                Err(RawCallError::ConnectUnavailable) => return Ok(()),
                Err(RawCallError::SandboxBlocked(path)) => {
                    return Err(ApiError::SandboxBlocked { path });
                }
                Ok(_) | Err(RawCallError::Api(_)) => {
                    tokio::time::sleep(poll).await;
                }
            }
        }
        if sock.exists() {
            Err(ApiError::DaemonUnavailable {
                log: self.daemon_log_path(),
            })
        } else {
            Ok(())
        }
    }

    #[cfg(unix)]
    async fn spawn_and_wait_hello(
        &self,
        sock: &Path,
        deadline: Instant,
    ) -> Result<HelloResponse, ApiError> {
        let Some(exe) = self.spawn_policy.executable() else {
            return Err(ApiError::DaemonUnavailable {
                log: self.daemon_log_path(),
            });
        };

        let mut child = Some(self.spawn_detached_daemon(exe)?);
        let mut next_respawn_at: Option<Instant> = None;
        let poll = Duration::from_millis(SPAWN_POLL_INTERVAL_MS);
        let respawn_delay = Duration::from_millis(SPAWN_RESPAWN_DELAY_MS);

        loop {
            match self.probe_hello(sock, deadline).await {
                Ok(hello) => return Ok(hello),
                Err(RawCallError::SandboxBlocked(path)) => {
                    return Err(ApiError::SandboxBlocked { path });
                }
                Err(RawCallError::ConnectUnavailable) => {}
                Err(RawCallError::Api(err)) => {
                    // During startup a daemon might accept and drop a connection while exiting;
                    // keep retrying if we have not passed the deadline.
                    if Instant::now() >= deadline {
                        return Err(err);
                    }
                }
            }

            let now = Instant::now();
            if now >= deadline {
                return Err(ApiError::DaemonUnavailable {
                    log: self.daemon_log_path(),
                });
            }

            // If the spawned child exited while the socket is still unreachable (e.g. an older
            // daemon is still holding the lock during shutdown), schedule another spawn 200 ms
            // later and keep repeating until the deadline (§3.14).
            if let Some(c) = child.as_mut()
                && matches!(c.try_wait(), Ok(Some(_)))
            {
                child = None;
                next_respawn_at = Some(now + respawn_delay);
            }
            if child.is_none() && next_respawn_at.is_some_and(|at| now >= at) {
                child = Some(self.spawn_detached_daemon(exe)?);
                next_respawn_at = None;
                continue;
            }

            let remaining = deadline.saturating_duration_since(now);
            if remaining.is_zero() {
                return Err(ApiError::DaemonUnavailable {
                    log: self.daemon_log_path(),
                });
            }
            tokio::time::sleep(remaining.min(poll)).await;
        }
    }

    #[cfg(not(unix))]
    async fn spawn_and_wait_hello(
        &self,
        _sock: &Path,
        _deadline: Instant,
    ) -> Result<HelloResponse, ApiError> {
        Err(ApiError::UnsupportedPlatform)
    }

    #[cfg(unix)]
    fn spawn_detached_daemon(&self, executable: &Path) -> Result<tokio::process::Child, ApiError> {
        use std::process::Stdio;

        // Prepare private directories and open `<root>/run/memoryd.log` BEFORE spawning so that
        // a sandbox permission denial (`EPERM`/`EACCES`) aborts cleanly without launching any process.
        ensure_dir_for_spawn(self.paths.root())?;
        let run_dir = self.paths.run_dir();
        ensure_dir_for_spawn(&run_dir)?;
        let log_file = open_daemon_log_file(&self.daemon_log_path())?;

        // Resolve to an absolute path before setting `current_dir` and `SILTBED_HOME`, so a
        // caller that constructed a relative `SiltbedPaths` never causes double resolution.
        let abs_root =
            std::path::absolute(self.paths.root()).map_err(|source| ApiError::SpawnFailed {
                executable: executable.to_path_buf(),
                source,
            })?;

        let mut cmd = tokio::process::Command::new(executable);
        cmd.arg("daemon")
            .arg("--detached")
            .current_dir(&abs_root)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::from(log_file))
            .env_clear();

        for (key, value) in std::env::vars_os() {
            if let Some(name) = key.to_str()
                && is_allowed_env_var(name)
            {
                cmd.env(&key, &value);
            }
        }
        // Always pin SILTBED_HOME to the target paths root so the spawned daemon binds the exact socket.
        cmd.env(SILTBED_HOME_ENV, &abs_root);

        cmd.spawn().map_err(|source| ApiError::SpawnFailed {
            executable: executable.to_path_buf(),
            source,
        })
    }

    async fn probe_hello(
        &self,
        sock: &Path,
        deadline: Instant,
    ) -> Result<HelloResponse, RawCallError> {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(RawCallError::ConnectUnavailable);
        }
        let timeout = Some(remaining.min(self.request_timeout));
        self.raw_get_json(sock, routes::HELLO, timeout).await
    }

    async fn raw_get_json<Resp: DeserializeOwned>(
        &self,
        sock: &Path,
        uri_path: &str,
        timeout: Option<Duration>,
    ) -> Result<Resp, RawCallError> {
        let req = Request::builder()
            .method(Method::GET)
            .uri(uri_path)
            .header(http::header::HOST, "localhost")
            .body(Empty::<Bytes>::new())
            .map_err(|e| RawCallError::Api(ApiError::Http(e)))?;
        self.send_uds(sock, req, timeout).await
    }

    async fn raw_post_bytes<Resp: DeserializeOwned>(
        &self,
        sock: &Path,
        uri_path: &str,
        body: Bytes,
        timeout: Option<Duration>,
    ) -> Result<Resp, RawCallError> {
        let req = Request::builder()
            .method(Method::POST)
            .uri(uri_path)
            .header(http::header::HOST, "localhost")
            .header(http::header::CONTENT_TYPE, "application/json")
            .body(Full::new(body))
            .map_err(|e| RawCallError::Api(ApiError::Http(e)))?;
        self.send_uds(sock, req, timeout).await
    }

    #[cfg(unix)]
    async fn send_uds<B, Resp>(
        &self,
        sock: &Path,
        req: Request<B>,
        timeout: Option<Duration>,
    ) -> Result<Resp, RawCallError>
    where
        B: hyper::body::Body + Send + 'static,
        B::Data: Send,
        B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
        Resp: DeserializeOwned,
    {
        let work = async {
            let stream = match tokio::net::UnixStream::connect(sock).await {
                Ok(s) => s,
                Err(err) if is_permission_denied(&err) => {
                    return Err(RawCallError::SandboxBlocked(sock.to_path_buf()));
                }
                Err(err) if is_daemon_absent(&err) => {
                    return Err(RawCallError::ConnectUnavailable);
                }
                Err(_) => {
                    return Err(RawCallError::Api(ApiError::DaemonUnavailable {
                        log: self.daemon_log_path(),
                    }));
                }
            };

            let io = TokioIo::new(stream);
            let (mut sender, conn) = hyper::client::conn::http1::handshake(io)
                .await
                .map_err(|e| RawCallError::Api(ApiError::Hyper(e)))?;

            tokio::spawn(async move {
                let _ = conn.await;
            });

            let is_post = req.method() == Method::POST;
            let resp = sender
                .send_request(req)
                .await
                .map_err(|e| RawCallError::Api(ApiError::Hyper(e)))?;

            let status = resp.status();
            let limited = Limited::new(resp.into_body(), MAX_RESPONSE_BODY_BYTES);
            let collected = limited.collect().await.map_err(|err| {
                if err.downcast_ref::<LengthLimitError>().is_some() {
                    RawCallError::Api(ApiError::ResponseTooLarge {
                        limit: MAX_RESPONSE_BODY_BYTES,
                    })
                } else if self.spawn_policy.strict_no_replace_semantics()
                    && let Ok(hyper_err) = err.downcast::<hyper::Error>()
                {
                    RawCallError::Api(ApiError::Hyper(*hyper_err))
                } else {
                    RawCallError::Api(ApiError::DaemonUnavailable {
                        log: self.daemon_log_path(),
                    })
                }
            })?;
            let bytes = collected.to_bytes();

            if !status.is_success() {
                let err = parse_remote_error(status, &bytes);
                // Legacy modes treat `shutting_down` as absent so its successor can receive the
                // request; strict `NoReplace` does this only for `GET /v1/hello` and returns the
                // structured error without resending a `POST`.
                if matches!(&err, ApiError::Remote { code, .. } if code == error_codes::SHUTTING_DOWN)
                    && (!is_post || !self.spawn_policy.strict_no_replace_semantics())
                {
                    return Err(RawCallError::ConnectUnavailable);
                }
                return Err(RawCallError::Api(err));
            }

            serde_json::from_slice(&bytes).map_err(|e| RawCallError::Api(ApiError::Json(e)))
        };

        match timeout {
            Some(dur) => match tokio::time::timeout(dur, work).await {
                Ok(res) => res,
                Err(_) => Err(RawCallError::Api(ApiError::Timeout { timeout: dur })),
            },
            None => work.await,
        }
    }

    #[cfg(not(unix))]
    async fn send_uds<B, Resp>(
        &self,
        _sock: &Path,
        _req: Request<B>,
        _timeout: Option<Duration>,
    ) -> Result<Resp, RawCallError>
    where
        B: hyper::body::Body + Send + 'static,
        B::Data: Send,
        B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
        Resp: DeserializeOwned,
    {
        Err(RawCallError::Api(ApiError::UnsupportedPlatform))
    }

    fn finish_raw_err(&self, err: RawCallError) -> ApiError {
        match err {
            RawCallError::ConnectUnavailable => ApiError::DaemonUnavailable {
                log: self.daemon_log_path(),
            },
            RawCallError::SandboxBlocked(path) => ApiError::SandboxBlocked { path },
            RawCallError::Api(api_err) => api_err,
        }
    }
}

fn should_reset_handshake(err: &RawCallError) -> bool {
    matches!(
        err,
        RawCallError::ConnectUnavailable
            | RawCallError::SandboxBlocked(_)
            | RawCallError::Api(
                ApiError::DaemonUnavailable { .. } | ApiError::Hyper(_) | ApiError::Timeout { .. },
            )
    ) || matches!(
        err,
        RawCallError::Api(ApiError::Remote { code, .. }) if code == error_codes::SHUTTING_DOWN
    )
}

fn parse_remote_error(status: StatusCode, body: &[u8]) -> ApiError {
    if let Ok(env) = serde_json::from_slice::<ErrorEnvelope>(body) {
        return ApiError::Remote {
            status,
            code: env.error.code,
            message: env.error.message,
        };
    }
    ApiError::Remote {
        status,
        code: error_codes::HTTP_ERROR.to_string(),
        message: status
            .canonical_reason()
            .unwrap_or("unexpected status")
            .to_string(),
    }
}

fn is_allowed_env_var(name: &str) -> bool {
    ENV_ALLOWLIST.contains(&name) || name.starts_with("LC_")
}

fn is_permission_denied(err: &io::Error) -> bool {
    err.kind() == io::ErrorKind::PermissionDenied
        || matches!(err.raw_os_error(), Some(code) if is_unix_perm_errno(code))
}

#[cfg(unix)]
fn is_unix_perm_errno(code: i32) -> bool {
    code == 1 /* EPERM */ || code == 13 /* EACCES */
}

#[cfg(not(unix))]
fn is_unix_perm_errno(_code: i32) -> bool {
    false
}

fn is_daemon_absent(err: &io::Error) -> bool {
    matches!(
        err.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
    )
}

#[cfg(unix)]
fn ensure_dir_for_spawn(dir: &Path) -> Result<(), ApiError> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};

    match std::fs::symlink_metadata(dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                return Err(ApiError::SandboxBlocked {
                    path: dir.to_path_buf(),
                });
            }
            // Do not chmod an existing directory before checking access: if a sandbox or test
            // restricts the directory (e.g. 0500 or 0000), attempting to open the log file below
            // must fail with EACCES/EPERM -> SandboxBlocked without spawning anything.
            Ok(())
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            let mut builder = std::fs::DirBuilder::new();
            builder.recursive(true).mode(0o700);
            builder.create(dir).map_err(|create_err| {
                if is_permission_denied(&create_err) {
                    ApiError::SandboxBlocked {
                        path: dir.to_path_buf(),
                    }
                } else {
                    ApiError::DaemonUnavailable {
                        log: dir.to_path_buf(),
                    }
                }
            })?;
            let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
            Ok(())
        }
        Err(err) if is_permission_denied(&err) => Err(ApiError::SandboxBlocked {
            path: dir.to_path_buf(),
        }),
        Err(_) => Err(ApiError::DaemonUnavailable {
            log: dir.to_path_buf(),
        }),
    }
}

#[cfg(unix)]
fn open_daemon_log_file(log_path: &Path) -> Result<std::fs::File, ApiError> {
    use std::fs::OpenOptions;
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

    let mut truncate = false;
    match std::fs::symlink_metadata(log_path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.file_type().is_file() {
                return Err(ApiError::SandboxBlocked {
                    path: log_path.to_path_buf(),
                });
            }
            if meta.len() > MAX_DAEMON_LOG_BYTES {
                truncate = true;
            }
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) if is_permission_denied(&err) => {
            return Err(ApiError::SandboxBlocked {
                path: log_path.to_path_buf(),
            });
        }
        Err(_) => {
            return Err(ApiError::DaemonUnavailable {
                log: log_path.to_path_buf(),
            });
        }
    }

    let mut opts = OpenOptions::new();
    opts.create(true).write(true).mode(0o600);
    if truncate {
        opts.truncate(true);
    } else {
        opts.append(true);
    }

    let file = opts.open(log_path).map_err(|err| {
        if is_permission_denied(&err) {
            ApiError::SandboxBlocked {
                path: log_path.to_path_buf(),
            }
        } else {
            ApiError::DaemonUnavailable {
                log: log_path.to_path_buf(),
            }
        }
    })?;
    let _ = std::fs::set_permissions(log_path, std::fs::Permissions::from_mode(0o600));
    Ok(file)
}

#[cfg(all(test, unix))]
mod tests {
    use std::io::{Read, Write};
    use std::os::unix::net::UnixListener;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

    use super::*;

    struct ShortTempDir(PathBuf);

    impl ShortTempDir {
        fn new(tag: &str) -> Self {
            static SEQ: AtomicU64 = AtomicU64::new(1);
            let pid = std::process::id();
            let seq = SEQ.fetch_add(1, Ordering::Relaxed);
            let path = PathBuf::from(format!("/tmp/sbrpc-{tag}-{pid}-{seq}"));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).expect("create short /tmp dir");
            Self(path)
        }
    }

    impl Drop for ShortTempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[tokio::test]
    async fn no_executable_returns_unavailable_without_creating_root() {
        let tmp = ShortTempDir::new("miss");
        let root = tmp.0.join("s");
        let paths = SiltbedPaths::from_root(root.clone());

        let connector = Connector::new(paths).with_spawn_timeout(Duration::from_secs(1));
        let err = connector
            .hello()
            .await
            .expect_err("must fail when daemon is not running");
        assert!(
            matches!(err, ApiError::DaemonUnavailable { .. }),
            "expected DaemonUnavailable, got {err:?}"
        );
        assert!(
            !root.exists(),
            "connector without daemon executable must not create data root"
        );
    }

    #[tokio::test]
    async fn no_executable_does_not_shutdown_older_daemon() {
        let tmp = ShortTempDir::new("old");
        let paths = SiltbedPaths::from_root(tmp.0.join("s"));
        std::fs::create_dir_all(paths.run_dir()).expect("create run dir");
        let sock = paths.validated_daemon_socket().expect("valid UDS path");
        let listener = UnixListener::bind(&sock).expect("bind fake old daemon socket");
        listener
            .set_nonblocking(true)
            .expect("set listener nonblocking");

        let stop = Arc::new(AtomicBool::new(false));
        let shutdown_called = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let shutdown_bg = Arc::clone(&shutdown_called);

        let server = std::thread::spawn(move || {
            let hello_body = serde_json::to_string(&HelloResponse {
                service: "old-memoryd".to_string(),
                version: "0.0.1".to_string(),
                rpc_version: RPC_VERSION - 1,
                store_schema_version: 1,
                sqlite_version: "3.51.3".to_string(),
                pid: std::process::id(),
            })
            .expect("serialize hello");

            while !stop_bg.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(1)));
                        let mut buf = Vec::new();
                        let mut chunk = [0u8; 1024];
                        while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                            match stream.read(&mut chunk) {
                                Ok(0) | Err(_) => break,
                                Ok(n) => buf.extend_from_slice(&chunk[..n]),
                            }
                        }
                        let req = String::from_utf8_lossy(&buf);
                        if req.starts_with("POST /v1/shutdown") {
                            shutdown_bg.store(true, Ordering::SeqCst);
                            let body = r#"{"accepted":true}"#;
                            let resp = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                body.len()
                            );
                            let _ = stream.write_all(resp.as_bytes());
                            let _ = stream.flush();
                        } else {
                            let resp = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{hello_body}",
                                hello_body.len()
                            );
                            let _ = stream.write_all(resp.as_bytes());
                            let _ = stream.flush();
                        }
                    }
                    Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        let connector = Connector::new(paths).with_spawn_timeout(Duration::from_secs(1));
        let err = connector
            .hello()
            .await
            .expect_err("must reject older daemon when no executable is configured");
        stop.store(true, Ordering::SeqCst);
        server.join().expect("join fake old daemon thread");

        assert!(
            matches!(err, ApiError::DaemonUnavailable { .. }),
            "expected DaemonUnavailable, got {err:?}"
        );
        assert!(
            !shutdown_called.load(Ordering::SeqCst),
            "connector without daemon executable must never request shutdown of an older daemon"
        );
    }

    #[tokio::test]
    async fn spawn_if_absent_and_no_replace_return_daemon_outdated_without_shutdown() {
        let tmp = ShortTempDir::new("outdated");
        let paths = SiltbedPaths::from_root(tmp.0.join("s"));
        std::fs::create_dir_all(paths.run_dir()).expect("create run dir");
        let sock = paths.validated_daemon_socket().expect("valid UDS path");
        let listener = UnixListener::bind(&sock).expect("bind fake old daemon socket");
        listener
            .set_nonblocking(true)
            .expect("set listener nonblocking");

        let stop = Arc::new(AtomicBool::new(false));
        let shutdown_called = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let shutdown_bg = Arc::clone(&shutdown_called);

        let server = std::thread::spawn(move || {
            let hello_body = serde_json::to_string(&HelloResponse {
                service: "old-memoryd".to_string(),
                version: "0.0.1".to_string(),
                rpc_version: RPC_VERSION - 1,
                store_schema_version: 1,
                sqlite_version: "3.51.3".to_string(),
                pid: std::process::id(),
            })
            .expect("serialize hello");

            while !stop_bg.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(1)));
                        let mut buf = Vec::new();
                        let mut chunk = [0u8; 1024];
                        while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                            match stream.read(&mut chunk) {
                                Ok(0) | Err(_) => break,
                                Ok(n) => buf.extend_from_slice(&chunk[..n]),
                            }
                        }
                        let req = String::from_utf8_lossy(&buf);
                        if req.starts_with("POST /v1/shutdown") {
                            shutdown_bg.store(true, Ordering::SeqCst);
                            let body = r#"{"accepted":true}"#;
                            let resp = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                body.len()
                            );
                            let _ = stream.write_all(resp.as_bytes());
                            let _ = stream.flush();
                        } else {
                            let resp = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{hello_body}",
                                hello_body.len()
                            );
                            let _ = stream.write_all(resp.as_bytes());
                            let _ = stream.flush();
                        }
                    }
                    Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        let fake_exe = tmp.0.join("fake-silt");
        let conn_spawn_if_absent = Connector::new(paths.clone())
            .with_daemon_executable_if_absent(fake_exe)
            .with_spawn_timeout(Duration::from_secs(1));
        let err1 = conn_spawn_if_absent.hello().await.unwrap_err();
        assert!(
            matches!(
                err1,
                ApiError::DaemonOutdated {
                    client: RPC_VERSION,
                    daemon,
                } if daemon == RPC_VERSION - 1
            ),
            "expected DaemonOutdated, got {err1:?}"
        );

        let conn_no_replace = Connector::new(paths)
            .with_no_replace()
            .with_spawn_timeout(Duration::from_secs(1));
        let err2 = conn_no_replace.hello().await.unwrap_err();
        assert!(
            matches!(
                err2,
                ApiError::DaemonOutdated {
                    client: RPC_VERSION,
                    daemon,
                } if daemon == RPC_VERSION - 1
            ),
            "expected DaemonOutdated for with_no_replace, got {err2:?}"
        );

        stop.store(true, Ordering::SeqCst);
        server.join().expect("join fake old daemon thread");

        assert!(
            !shutdown_called.load(Ordering::SeqCst),
            "spawn-if-absent / no-replace must NEVER send /v1/shutdown to an older daemon"
        );
    }

    #[tokio::test]
    async fn legacy_modes_map_truncated_body_to_daemon_unavailable_while_no_replace_maps_to_hyper()
    {
        let tmp = ShortTempDir::new("trunc");
        let paths = SiltbedPaths::from_root(tmp.0.join("s"));
        std::fs::create_dir_all(paths.run_dir()).expect("create run dir");
        let sock = paths.validated_daemon_socket().expect("valid UDS path");
        let listener = UnixListener::bind(&sock).expect("bind fake truncating server");
        listener
            .set_nonblocking(true)
            .expect("set listener nonblocking");

        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);

        let server = std::thread::spawn(move || {
            let hello_body = serde_json::to_string(&HelloResponse {
                service: "trunc-memoryd".to_string(),
                version: "0.1.0".to_string(),
                rpc_version: RPC_VERSION,
                store_schema_version: 5,
                sqlite_version: "3.51.3".to_string(),
                pid: std::process::id(),
            })
            .expect("serialize hello");

            while !stop_bg.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(1)));
                        let mut buf = Vec::new();
                        let mut chunk = [0u8; 1024];
                        while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                            match stream.read(&mut chunk) {
                                Ok(0) | Err(_) => break,
                                Ok(n) => buf.extend_from_slice(&chunk[..n]),
                            }
                        }
                        let req = String::from_utf8_lossy(&buf);
                        if req.starts_with("GET /v1/hello") {
                            let resp = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{hello_body}",
                                hello_body.len()
                            );
                            let _ = stream.write_all(resp.as_bytes());
                            let _ = stream.flush();
                        } else {
                            let _ = stream.write_all(
                                b"HTTP/1.1 200 OK\r\nContent-Length: 40\r\nConnection: close\r\n\r\n{",
                            );
                            let _ = stream.flush();
                        }
                    }
                    Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        let fake_exe = tmp.0.join("fake-silt");

        // 1. Legacy `Never` -> DaemonUnavailable (`silt stop` & MCP depend on this).
        let err_never: ApiError = Connector::new(paths.clone())
            .post_json::<_, serde_json::Value>(routes::HUMAN_SHUTDOWN, &serde_json::json!({}))
            .await
            .unwrap_err();
        assert!(
            matches!(err_never, ApiError::DaemonUnavailable { .. }),
            "legacy Never must map truncated body to DaemonUnavailable, got {err_never:?}"
        );

        // 2. Legacy `SpawnOrReplace` -> DaemonUnavailable.
        let err_replace: ApiError = Connector::new(paths.clone())
            .with_daemon_executable(fake_exe.clone())
            .post_json::<_, serde_json::Value>(routes::HUMAN_SHUTDOWN, &serde_json::json!({}))
            .await
            .unwrap_err();
        assert!(
            matches!(err_replace, ApiError::DaemonUnavailable { .. }),
            "legacy SpawnOrReplace must map truncated body to DaemonUnavailable, got {err_replace:?}"
        );

        // 3. Desktop `NoReplace` -> Hyper (so `siltbed-app` maps mid-body disconnect to OutcomeUnknown).
        let err_no_replace: ApiError = Connector::new(paths)
            .with_daemon_executable_if_absent(fake_exe)
            .post_json::<_, serde_json::Value>(routes::HUMAN_SHUTDOWN, &serde_json::json!({}))
            .await
            .unwrap_err();
        assert!(
            matches!(err_no_replace, ApiError::Hyper(_)),
            "desktop NoReplace must map truncated body to Hyper, got {err_no_replace:?}"
        );

        stop.store(true, Ordering::SeqCst);
        server.join().expect("join fake truncating server");
    }

    #[tokio::test]
    async fn no_replace_hello_shutting_down_still_recovers_while_post_never_resends() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = ShortTempDir::new("sdrec");
        let paths = SiltbedPaths::from_root(tmp.0.join("s"));
        std::fs::create_dir_all(paths.run_dir()).expect("create run dir");
        let exe = tmp.0.join("noop-silt.sh");
        std::fs::write(&exe, "#!/bin/sh\nexit 0\n").expect("write fake exe");
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755))
            .expect("chmod fake exe");

        let sock = paths.validated_daemon_socket().expect("valid UDS path");
        let listener = UnixListener::bind(&sock).expect("bind fake server");
        listener
            .set_nonblocking(true)
            .expect("set listener nonblocking");

        let stop = Arc::new(AtomicBool::new(false));
        let hello_hits = Arc::new(AtomicUsize::new(0));
        let post_hits = Arc::new(AtomicUsize::new(0));
        let stop_bg = Arc::clone(&stop);
        let h_bg = Arc::clone(&hello_hits);
        let p_bg = Arc::clone(&post_hits);

        let server = std::thread::spawn(move || {
            let hello_body = serde_json::to_string(&HelloResponse {
                service: "sd-memoryd".to_string(),
                version: "0.1.0".to_string(),
                rpc_version: RPC_VERSION,
                store_schema_version: 5,
                sqlite_version: "3.51.3".to_string(),
                pid: std::process::id(),
            })
            .expect("serialize hello");
            let shutting_down_json =
                r#"{"error":{"code":"shutting_down","message":"daemon restarting"}}"#;

            while !stop_bg.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(1)));
                        let mut buf = Vec::new();
                        let mut chunk = [0u8; 1024];
                        while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                            match stream.read(&mut chunk) {
                                Ok(0) | Err(_) => break,
                                Ok(n) => buf.extend_from_slice(&chunk[..n]),
                            }
                        }
                        let req = String::from_utf8_lossy(&buf);
                        if req.starts_with("GET /v1/hello") {
                            let n = h_bg.fetch_add(1, Ordering::SeqCst);
                            // 1st GET /v1/hello returns 503 shutting_down; subsequent return 200 OK.
                            let resp = if n == 0 {
                                format!(
                                    "HTTP/1.1 503 Service Unavailable\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{shutting_down_json}",
                                    shutting_down_json.len()
                                )
                            } else {
                                format!(
                                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{hello_body}",
                                    hello_body.len()
                                )
                            };
                            let _ = stream.write_all(resp.as_bytes());
                            let _ = stream.flush();
                        } else {
                            p_bg.fetch_add(1, Ordering::SeqCst);
                            let resp = format!(
                                "HTTP/1.1 503 Service Unavailable\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{shutting_down_json}",
                                shutting_down_json.len()
                            );
                            let _ = stream.write_all(resp.as_bytes());
                            let _ = stream.flush();
                        }
                    }
                    Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        let conn = Connector::new(paths)
            .with_daemon_executable_if_absent(exe)
            .with_spawn_timeout(Duration::from_secs(2));

        // 1. GET /v1/hello receiving `shutting_down` still treats it as absent and recovers!
        let hello = conn
            .hello()
            .await
            .expect("GET /v1/hello should recover after shutting_down");
        assert_eq!(hello.rpc_version, RPC_VERSION);
        assert!(hello_hits.load(Ordering::SeqCst) >= 2);

        // 2. POST receiving `shutting_down` returns Remote { code: "shutting_down" } with 1 hit!
        let err = conn
            .post_json::<_, serde_json::Value>(routes::HUMAN_PIN, &serde_json::json!({}))
            .await
            .unwrap_err();
        assert!(
            matches!(
                err,
                ApiError::Remote { ref code, .. } if code == error_codes::SHUTTING_DOWN
            ),
            "expected structured shutting_down, got {err:?}"
        );
        assert_eq!(post_hits.load(Ordering::SeqCst), 1);

        stop.store(true, Ordering::SeqCst);
        server.join().expect("join fake server");
    }
}
