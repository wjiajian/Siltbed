//! Single-writer `memoryd` daemon for Siltbed (§3.13, §3.14).
//!
//! Enforces:
//! - `0700` directory and `0600` socket/lock/database permissions with owner UID check.
//! - OS-level `flock` single-instance lock prior to unlinking stale sockets or opening DBs.
//! - `peer_cred` UID verification on every accepted Unix Domain Socket connection.
//! - Strict `Origin`, `Host: localhost`, 512 KiB body cap, and content-free error envelopes.
//! - Dedicated writer, indexer, collector, and bounded read-only pool threads.
//! - Exclusive `/v1/*` RPC surface (MCP terminates in `siltbed-mcp`, not here).

pub mod clock;
pub mod collect;
pub mod config;
pub mod cwd;
mod error;
mod index_thread;
mod maintenance;
mod readers;
pub mod reflect_thread;
mod routes;
mod state;
mod vector_thread;
pub mod writer;

pub use config::{
    DEFAULT_BACKUP_CHECK_INTERVAL, DEFAULT_BACKUP_INITIAL_DELAY, DEFAULT_BACKUP_MIN_AGE_MS,
    DEFAULT_INDEX_RETRY_INITIAL, DEFAULT_INDEX_RETRY_MAX, DEFAULT_REFLECT_CALL_TIMEOUT,
    DEFAULT_REFLECT_RETRY_INITIAL, DEFAULT_REFLECT_RETRY_MAX, DEFAULT_SHUTDOWN_GRACE,
    DEFAULT_SWEEP_INTERVAL, DEFAULT_VECTOR_BATCH_DEADLINE, DEFAULT_VECTOR_BATCH_TOKEN_BUDGET,
    DEFAULT_VECTOR_IDLE_UNLOAD, DEFAULT_VECTOR_MAX_WAIT, DEFAULT_VECTOR_MIN_PENDING,
    DEFAULT_VECTOR_REMOTE_REST, DEFAULT_VECTOR_RETRY_INITIAL, DEFAULT_VECTOR_RETRY_MAX,
    DaemonConfig, EmbedderFactory, ReflectEngineFactory, default_embedder_factory,
    default_reflect_engine_factory, vendor_homes_from_home,
};
pub use error::DaemonError;

use std::fs::{self, File, OpenOptions};
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64};

use siltbed_core::api::human::AccessPolicy;
use siltbed_core::paths::SiltbedPaths;
use siltbed_store::{StoreIdentity, TruthStore, assert_sqlite_version};
use tokio::sync::Notify;
use tracing::{error, info, warn};

use crate::collect::{CollectorConfig, ReflectCollectorHooks};
use crate::error::store_error_code;
use crate::maintenance::Maintenance;
use crate::readers::ReaderPool;
use crate::state::{AccessPolicyCell, AppState};
use crate::writer::Priority;

/// Guard holding the OS exclusive lock and removing the socket file before releasing the lock.
///
/// Rust always runs `Drop::drop` before dropping struct fields, so `socket_path` is guaranteed
/// to be unlinked while `_lock_file` still holds `flock` (§3.13).
pub struct DaemonGuard {
    socket_path: PathBuf,
    _lock_file: File,
}

impl Drop for DaemonGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.socket_path);
    }
}

/// Prepared daemon instance holding `flock`, `TruthStore`, and the bound UDS listener,
/// ready to start background threads and serve `/v1/*`.
#[cfg(unix)]
pub struct BoundDaemon {
    config: DaemonConfig,
    truth: TruthStore,
    identity: StoreIdentity,
    initial_access_policy: AccessPolicy,
    sqlite_version: Arc<String>,
    store_schema_version: u32,
    listener: PeerCredUnixListener,
    guard: DaemonGuard,
}

#[cfg(unix)]
impl BoundDaemon {
    /// Bind with default [`DaemonConfig::new`] (no vendor directory scanning).
    pub fn bind(paths: &SiltbedPaths) -> Result<Self, DaemonError> {
        Self::bind_with_config(DaemonConfig::new(paths.clone()))
    }

    /// Startup sequence (§3.13): validate paths/dirs -> `flock` -> remove stale socket ->
    /// `TruthStore::open_or_init` -> bind UDS socket (without waiting for `index.db`).
    pub fn bind_with_config(config: DaemonConfig) -> Result<Self, DaemonError> {
        use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};

        let socket_path = config.paths.validated_daemon_socket()?;
        let sqlite_version = assert_sqlite_version()?;

        ensure_private_dir(config.paths.root())?;
        ensure_private_dir(&config.paths.run_dir())?;

        // Acquire exclusive OS lock BEFORE touching any stale socket or SQLite file.
        let lock_path = config.paths.daemon_lock();
        let lock_file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .mode(0o600)
            .open(&lock_path)?;
        fs::set_permissions(&lock_path, fs::Permissions::from_mode(0o600))?;

        match lock_file.try_lock() {
            Ok(()) => {}
            Err(fs::TryLockError::WouldBlock) => {
                return Err(DaemonError::AlreadyRunning { lock_path });
            }
            Err(fs::TryLockError::Error(err)) => return Err(DaemonError::Io(err)),
        }

        // Only the lock holder may remove a stale socket and open/initialize SQLite.
        if fs::symlink_metadata(&socket_path).is_ok() {
            fs::remove_file(&socket_path)?;
        }

        let truth = TruthStore::open_or_init_at(&config.paths, config.now_ms())?;
        let store_schema_version = truth.schema_version()?;
        let identity = truth.identity()?;
        // Read access policy before binding the socket; fail closed to `human_only` if unreadable (§3.5).
        let initial_access_policy = match truth.access_policy() {
            Ok(policy) => policy,
            Err(err) => {
                warn!(
                    code = store_error_code(&err),
                    "failed to read access_policy before socket bind; failing closed to human_only"
                );
                AccessPolicy::fail_closed()
            }
        };

        set_file_mode_0600_if_exists(&config.paths.store_db())?;

        let raw_listener = tokio::net::UnixListener::bind(&socket_path)?;
        fs::set_permissions(&socket_path, fs::Permissions::from_mode(0o600))?;

        let expected_uid = fs::metadata(&lock_path)?.uid();
        let listener = PeerCredUnixListener {
            inner: raw_listener,
            expected_uid,
        };

        let guard = DaemonGuard {
            socket_path,
            _lock_file: lock_file,
        };

        Ok(Self {
            config,
            truth,
            identity,
            initial_access_policy,
            sqlite_version: Arc::new(sqlite_version),
            store_schema_version,
            listener,
            guard,
        })
    }

    pub fn socket_path(&self) -> &Path {
        &self.guard.socket_path
    }

    /// Start background threads and serve `/v1/*` until `shutdown` resolves or an RPC shutdown
    /// request arrives, then execute the ordered §3.13 shutdown sequence.
    #[allow(clippy::too_many_lines)]
    pub async fn serve_until<F>(self, shutdown: F) -> Result<(), DaemonError>
    where
        F: Future<Output = ()> + Send + 'static,
    {
        let guard = self.guard;
        let config = self.config;

        // 1. Writer thread + first low-priority task: `startup_maintenance` (§3.13).
        let (writer, writer_thread) = writer::spawn(self.truth)?;
        let startup_rx = {
            let paths = config.paths.clone();
            let now_ms = config.now_ms();
            writer.enqueue(Priority::Low, move |truth| {
                truth.startup_maintenance(&paths, now_ms)
            })
        };

        // 2. Bounded read-only pool + indexer thread (non-blocking open/catch_up).
        let readers = ReaderPool::new(config.paths.clone(), self.identity.clone());
        let (index, index_thread) = match index_thread::spawn(
            config.paths.clone(),
            self.identity.clone(),
            readers.clone(),
            &writer,
            config.index_retry_initial,
            config.index_retry_max,
        ) {
            Ok(pair) => pair,
            Err(err) => {
                let _ = tokio::task::spawn_blocking(move || writer_thread.shut_down()).await;
                drop(guard);
                return Err(DaemonError::Io(err));
            }
        };

        // 2b. Optional background embedding worker (stays dormant when unconfigured).
        let (vectors, vector_thread) = match vector_thread::spawn(&config, self.identity, &writer) {
            Ok(pair) => pair,
            Err(err) => {
                let _ = tokio::task::spawn_blocking(move || {
                    writer_thread.shut_down();
                    index_thread.shut_down();
                })
                .await;
                drop(guard);
                return Err(DaemonError::Io(err));
            }
        };

        // 2c. Optional background reflection worker (stays dormant when unconfigured or unconsented).
        let (reflect, reflect_thread) =
            match reflect_thread::spawn(&config, writer.clone(), Some(readers.clone())) {
                Ok(pair) => pair,
                Err(err) => {
                    let _ = tokio::task::spawn_blocking(move || {
                        writer_thread.shut_down();
                        vector_thread.shut_down();
                        index_thread.shut_down();
                    })
                    .await;
                    drop(guard);
                    return Err(DaemonError::Io(err));
                }
            };

        // 3. Collector thread (seam implemented by M4 block 4).
        let collector_config = CollectorConfig {
            paths: config.paths.clone(),
            home: config.home.clone(),
            homes: config.homes.clone(),
            clock: Arc::clone(&config.clock),
        };
        let reflect_for_round = reflect.clone();
        let reflect_for_leak = reflect.clone();
        let (collector, collector_thread) = match collect::spawn_with_reflect_hooks(
            collector_config,
            writer.clone(),
            ReflectCollectorHooks {
                on_round_end: Some(Arc::new(move || {
                    reflect_for_round.wake();
                })),
                on_session_left_behind: Some(Arc::new(move |kind| {
                    reflect_for_leak.notify_session_left_behind(kind);
                })),
            },
        ) {
            Ok(pair) => pair,
            Err(err) => {
                let _ = tokio::task::spawn_blocking(move || {
                    reflect_thread.shut_down();
                    writer_thread.shut_down();
                    vector_thread.shut_down();
                    index_thread.shut_down();
                })
                .await;
                drop(guard);
                return Err(DaemonError::Collect(err));
            }
        };

        // 4. Maintenance scheduler (startup pending purge retry, hourly sweep, daily backup).
        let maintenance = Maintenance::new(
            &config,
            writer.clone(),
            index.clone(),
            vectors.clone(),
            readers.clone(),
        );
        let maintenance_task = maintenance.clone().spawn(startup_rx);

        let shutdown_notify = Arc::new(Notify::new());
        let shutting_down = Arc::new(AtomicBool::new(false));
        let state = AppState {
            paths: config.paths.clone(),
            home: config.home.clone(),
            homes: config.homes.clone(),
            clock: Arc::clone(&config.clock),
            sqlite_version: self.sqlite_version,
            store_schema_version: self.store_schema_version,
            pid: std::process::id(),
            access_policy: Arc::new(AccessPolicyCell::new(self.initial_access_policy)),
            writer,
            index,
            vectors,
            reflect,
            readers,
            collector,
            maintenance,
            shutdown_notify: Arc::clone(&shutdown_notify),
            shutting_down,
            last_api_write_seq: Arc::new(AtomicI64::new(0)),
            #[cfg(test)]
            test_gate: Arc::new(crate::state::InFlightTestGate::default()),
        };

        let router = routes::build_router(state.clone());
        info!(pid = state.pid, "memoryd listening on UDS");

        let server_notify = Arc::clone(&shutdown_notify);
        let mut server_task = tokio::spawn(async move {
            axum::serve(self.listener, router)
                .with_graceful_shutdown(async move {
                    server_notify.notified().await;
                })
                .await
        });

        let mut serve_result = tokio::select! {
            () = shutdown => {
                state.trigger_shutdown();
                None
            }
            () = shutdown_notify.notified() => {
                state.mark_shutting_down();
                None
            }
            res = &mut server_task => {
                state.mark_shutting_down();
                Some(res)
            }
        };

        // Wait up to `shutdown_grace` (default 5 s) for in-flight requests to finish (§3.13).
        if serve_result.is_none() {
            if let Ok(res) = tokio::time::timeout(config.shutdown_grace, &mut server_task).await {
                serve_result = Some(res);
            } else {
                warn!(
                    code = "shutdown_grace_elapsed",
                    "in-flight requests exceeded shutdown grace period"
                );
                server_task.abort();
                let _ = server_task.await;
            }
        }

        // Ordered teardown (§3.13, §4.5, §10.5): maintenance -> collector -> reflect -> writer
        // (drains High, drops Low) -> vector worker -> indexer -> reader pool -> unlink socket -> flock.
        maintenance_task.shut_down().await;
        let _ = tokio::task::spawn_blocking(move || {
            collector_thread.shut_down();
            reflect_thread.shut_down();
            writer_thread.shut_down();
            vector_thread.shut_down();
            index_thread.shut_down();
        })
        .await;
        drop(state);
        drop(guard);

        info!("memoryd stopped cleanly");

        match serve_result {
            Some(Ok(Ok(()))) | None => Ok(()),
            Some(Ok(Err(io_err))) => Err(DaemonError::Io(io_err)),
            Some(Err(_join_err)) => Ok(()),
        }
    }
}

#[cfg(not(unix))]
pub struct BoundDaemon;

#[cfg(not(unix))]
impl BoundDaemon {
    pub fn bind(_paths: &SiltbedPaths) -> Result<Self, DaemonError> {
        Err(DaemonError::UnsupportedPlatform)
    }

    pub fn bind_with_config(_config: DaemonConfig) -> Result<Self, DaemonError> {
        Err(DaemonError::UnsupportedPlatform)
    }

    pub async fn serve_until<F>(self, _shutdown: F) -> Result<(), DaemonError>
    where
        F: Future<Output = ()> + Send + 'static,
    {
        Err(DaemonError::UnsupportedPlatform)
    }
}

/// Convenience entry point for running `memoryd` with default config until `SIGINT` or `SIGTERM`.
pub async fn run_until_signal(paths: &SiltbedPaths) -> Result<(), DaemonError> {
    run_until_signal_with_config(DaemonConfig::new(paths.clone())).await
}

/// Run `memoryd` with an explicit [`DaemonConfig`] until `SIGINT` or `SIGTERM`.
pub async fn run_until_signal_with_config(config: DaemonConfig) -> Result<(), DaemonError> {
    let daemon = match BoundDaemon::bind_with_config(config) {
        Ok(d) => d,
        Err(err) => {
            if !matches!(err, DaemonError::AlreadyRunning { .. }) {
                error!(code = err.error_code(), "memoryd failed to start");
            }
            return Err(err);
        }
    };
    daemon.serve_until(shutdown_signal()).await
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };

    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut sigterm) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            sigterm.recv().await;
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        () = ctrl_c => {},
        () = terminate => {},
    }
}

#[cfg(unix)]
fn current_euid() -> u32 {
    // SAFETY: `geteuid` is an always-safe POSIX syscall with no pointer arguments.
    #[allow(unsafe_code)]
    unsafe {
        libc::geteuid()
    }
}

#[cfg(unix)]
fn ensure_private_dir(dir: &Path) -> Result<(), DaemonError> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};

    if !dir.exists() {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)?;
    }
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;

    let expected_uid = current_euid();
    let actual_uid = fs::metadata(dir)?.uid();
    if actual_uid != expected_uid {
        return Err(DaemonError::InvalidDirOwner {
            path: dir.to_path_buf(),
            actual_uid,
            expected_uid,
        });
    }
    Ok(())
}

#[cfg(unix)]
fn set_file_mode_0600_if_exists(path: &Path) -> Result<(), DaemonError> {
    use std::os::unix::fs::PermissionsExt;

    if path.exists() {
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

/// Custom Axum `Listener` wrapping `tokio::net::UnixListener` that verifies `peer_cred`
/// UID on every accepted connection before passing the stream to HTTP parsing.
#[cfg(unix)]
struct PeerCredUnixListener {
    inner: tokio::net::UnixListener,
    expected_uid: u32,
}

#[cfg(unix)]
impl axum::serve::Listener for PeerCredUnixListener {
    type Io = tokio::net::UnixStream;
    type Addr = tokio::net::unix::SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        loop {
            if let Ok((stream, addr)) = self.inner.accept().await {
                match stream.peer_cred() {
                    Ok(cred) if cred.uid() == self.expected_uid => return (stream, addr),
                    Ok(cred) => {
                        warn!(
                            code = "peer_uid_mismatch",
                            peer_uid = cred.uid(),
                            expected_uid = self.expected_uid,
                            "rejected UDS peer with mismatched UID"
                        );
                    }
                    Err(_) => {
                        warn!(
                            code = "peer_cred_failed",
                            "failed to read UDS peer credentials; dropping connection"
                        );
                    }
                }
            } else {
                warn!(code = "uds_accept_error", "UDS accept error");
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
        }
    }

    fn local_addr(&self) -> io::Result<Self::Addr> {
        self.inner.local_addr()
    }
}

#[cfg(all(test, unix))]
mod tests {
    use siltbed_api::agent::AgentClient;
    use siltbed_core::api::rpc::{ErrorEnvelope, ShutdownRequest, ShutdownResponse};
    use siltbed_rpc::{RPC_VERSION, routes};
    use siltbed_store::STORE_SCHEMA_VERSION;
    use tokio::sync::oneshot;

    use super::*;

    fn short_temp_paths() -> (tempfile::TempDir, SiltbedPaths) {
        let dir = tempfile::Builder::new()
            .prefix("sb")
            .tempdir_in("/tmp")
            .expect("create short /tmp dir for macOS UDS limit");
        let paths = SiltbedPaths::from_root(dir.path());
        (dir, paths)
    }

    #[tokio::test]
    async fn daemon_serves_v1_hello_and_enforces_single_instance_lock() {
        let (_tmp, paths) = short_temp_paths();
        let bound = BoundDaemon::bind(&paths).unwrap();

        // A second concurrent daemon on the same home MUST fail with AlreadyRunning.
        assert!(matches!(
            BoundDaemon::bind(&paths),
            Err(DaemonError::AlreadyRunning { .. })
        ));

        let (tx, rx) = oneshot::channel::<()>();
        let server = tokio::spawn(async move {
            bound
                .serve_until(async move {
                    let _ = rx.await;
                })
                .await
                .unwrap();
        });

        let client = AgentClient::new(paths.clone());
        let hello = client.hello().await.unwrap();
        assert_eq!(hello.service, "siltbed-memoryd");
        assert_eq!(hello.rpc_version, RPC_VERSION);
        assert_eq!(hello.store_schema_version, STORE_SCHEMA_VERSION);
        assert_eq!(hello.pid, std::process::id());

        let _ = tx.send(());
        server.await.unwrap();
        assert!(!paths.daemon_socket().exists());
    }

    #[tokio::test]
    async fn upgrade_shutdown_only_accepts_newer_client_rpc_version() {
        use std::io::{Read, Write};
        use std::os::unix::net::UnixStream;

        async fn post_shutdown(sock: PathBuf, client_rpc_version: u32) -> (u16, String) {
            tokio::task::spawn_blocking(move || {
                let mut stream = UnixStream::connect(&sock).unwrap();
                let body = serde_json::to_string(&ShutdownRequest { client_rpc_version }).unwrap();
                let req = format!(
                    "POST {} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    routes::SHUTDOWN,
                    body.len(),
                    body
                );
                stream.write_all(req.as_bytes()).unwrap();
                let mut raw = String::new();
                stream.read_to_string(&mut raw).unwrap();
                let (head, resp_body) = raw.split_once("\r\n\r\n").unwrap();
                let code: u16 = head
                    .lines()
                    .next()
                    .unwrap()
                    .split_whitespace()
                    .nth(1)
                    .unwrap()
                    .parse()
                    .unwrap();
                (code, resp_body.to_string())
            })
            .await
            .unwrap()
        }

        let (_tmp, paths) = short_temp_paths();
        let bound = BoundDaemon::bind(&paths).unwrap();
        let sock = bound.socket_path().to_path_buf();
        let server = tokio::spawn(async move {
            bound.serve_until(std::future::pending()).await.unwrap();
        });

        // Same or older version must be rejected with 403 upgrade_rejected, keeping daemon alive.
        let (status, body) = post_shutdown(sock.clone(), RPC_VERSION).await;
        assert_eq!(status, 403);
        let env: ErrorEnvelope = serde_json::from_str(&body).unwrap();
        assert_eq!(env.error.code, routes::error_codes::UPGRADE_REJECTED);

        // Newer version must be accepted and stop the daemon cleanly.
        let (status, body) = post_shutdown(sock, RPC_VERSION + 1).await;
        assert_eq!(status, 200);
        let resp: ShutdownResponse = serde_json::from_str(&body).unwrap();
        assert!(resp.accepted);

        server.await.unwrap();
        assert!(!paths.daemon_socket().exists());
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn remember_runs_immediate_verify_and_returns_post_verification_state() {
        use siltbed_core::api::agent::{AgentContext, AgentRememberRequest};
        use siltbed_core::api::memory::RememberOutcome;
        use siltbed_core::api::rpc::BootstrapProjectSelector;
        use siltbed_core::ingest::{NormalizedEvent, SourceCursor};
        use siltbed_core::model::{
            AuthorKind, Category, EffectiveBasis, HeadState, Lifecycle, OriginKind, Scope,
            SourceState, Stance, TranscriptRole,
        };
        use siltbed_store::{EnsureProjectOutcome, IngestBatch, ProjectIdentity, SessionInput};

        let (_tmp, paths) = short_temp_paths();
        let quote = "Always run cargo test before opening a pull request.";
        let cwd = "/work/verify-immediate";

        let mut truth = TruthStore::open_or_init(&paths).unwrap();
        let EnsureProjectOutcome::Resolved(proj) = truth
            .ensure_project(
                &ProjectIdentity {
                    cwd: Some(cwd.to_string()),
                    ..ProjectIdentity::default()
                },
                1_000,
            )
            .unwrap()
        else {
            panic!("expected resolved project");
        };
        let batch = IngestBatch {
            provider: "claude_code".to_string(),
            locator: "/synthetic/verify-immediate.jsonl".to_string(),
            expected_cursor: None,
            next_cursor: SourceCursor {
                byte_offset: 64,
                item: 0,
            },
            fingerprint: None,
            parser_version: 1,
            author_rule_version: 1,
            file: None,
            reread: false,
            sessions: vec![SessionInput {
                native_session_id: "sess-imm-1".to_string(),
                parent_native_session_id: None,
                parent_from_t3: false,
                project_id: Some(proj.project_id),
                title: None,
                cwd: Some(cwd.to_string()),
                vendor_meta: None,
                started_at: Some(1_000),
                last_event_at: Some(1_000),
            }],
            events: vec![NormalizedEvent {
                provider: "claude_code".to_string(),
                native_session_id: "sess-imm-1".to_string(),
                native_event_id: Some("ev-imm-1".to_string()),
                dedupe_key: "dk-imm-1".to_string(),
                ordinal: 0,
                role: TranscriptRole::User,
                author_kind: AuthorKind::Human,
                origin_kind: OriginKind::Direct,
                author_basis: "user_message".to_string(),
                text: quote.to_string(),
                actions: Vec::new(),
                quoted_spans: Vec::new(),
                t3_quoted_spans: Vec::new(),
                vendor_meta: serde_json::Value::Null,
                occurred_at: Some(1_000),
                parser_version: 1,
                author_rule_version: 1,
            }],
            issues: Vec::new(),
        };
        truth.ingest_batch(&batch, 1_000).unwrap();

        let identity = truth.identity().unwrap();
        let store_schema_version = truth.schema_version().unwrap();
        let sqlite_version = Arc::new(assert_sqlite_version().unwrap());

        fs::create_dir_all(paths.run_dir()).unwrap();
        let sock = paths.validated_daemon_socket().unwrap();
        let raw_listener = tokio::net::UnixListener::bind(&sock).unwrap();

        let config = DaemonConfig::new(paths.clone()).with_clock(Arc::new(|| 2_000));
        let (writer, writer_thread) = writer::spawn(truth).unwrap();
        // Complete an end-of-round verification pass so immediate `verify_written_version` runs.
        loop {
            let progress = writer
                .run(Priority::Low, |t| t.verify_changed_events(1_500))
                .await
                .unwrap();
            if !progress.more {
                break;
            }
        }

        let readers = ReaderPool::new(paths.clone(), identity.clone());
        let (index, index_thread) = index_thread::spawn(
            paths.clone(),
            identity.clone(),
            readers.clone(),
            &writer,
            config.index_retry_initial,
            config.index_retry_max,
        )
        .unwrap();
        let (vectors, vector_thread) = vector_thread::spawn(&config, identity, &writer).unwrap();
        let (reflect, _reflect_thread) =
            reflect_thread::spawn(&config, writer.clone(), Some(readers.clone())).unwrap();
        let (collector, collector_thread) = collect::spawn(
            CollectorConfig {
                paths: paths.clone(),
                home: None,
                homes: siltbed_adapters::VendorHomes::default(),
                clock: Arc::clone(&config.clock),
            },
            writer.clone(),
        )
        .unwrap();
        let maintenance = Maintenance::new(
            &config,
            writer.clone(),
            index.clone(),
            vectors.clone(),
            readers.clone(),
        );
        let shutdown_notify = Arc::new(Notify::new());
        let state = AppState {
            paths: paths.clone(),
            home: None,
            homes: siltbed_adapters::VendorHomes::default(),
            clock: Arc::clone(&config.clock),
            sqlite_version,
            store_schema_version,
            pid: std::process::id(),
            access_policy: Arc::new(AccessPolicyCell::new(AccessPolicy::default_full())),
            writer,
            index,
            vectors,
            reflect,
            readers,
            collector,
            maintenance,
            shutdown_notify: Arc::clone(&shutdown_notify),
            shutting_down: Arc::new(AtomicBool::new(false)),
            last_api_write_seq: Arc::new(AtomicI64::new(0)),
            test_gate: Arc::new(crate::state::InFlightTestGate::default()),
        };

        let router = crate::routes::build_router(state);
        let notify = Arc::clone(&shutdown_notify);
        let server = tokio::spawn(async move {
            let _ = axum::serve(raw_listener, router)
                .with_graceful_shutdown(async move {
                    notify.notified().await;
                })
                .await;
        });

        let client = AgentClient::new(paths.clone());
        let outcome = client
            .remember(&AgentRememberRequest {
                context: AgentContext {
                    provider: "claude_code".to_string(),
                    native_session_id: Some("sess-imm-1".to_string()),
                    t3_thread_id: None,
                    cwd: Some(cwd.to_string()),
                    git_remote: None,
                    git_common_dir: None,
                    git_branch: None,
                },
                scope: Scope::Project,
                project: BootstrapProjectSelector::Current,
                lifecycle: Lifecycle::Durable,
                topic_key: Some("tests/policy".to_string()),
                memory_id: None,
                expected_version: None,
                supersedes_memory_id: None,
                category: Category::Workflow,
                stance: Stance::Affirmed,
                title: "Run tests before PR".to_string(),
                body: quote.to_string(),
                reason: "user instruction".to_string(),
                quote: Some(quote.to_string()),
                refs: Vec::new(),
                confidence: 1.0,
                valid_from: None,
                valid_to: None,
                expires_at: None,
                idempotency_key: None,
            })
            .await
            .unwrap();

        let RememberOutcome::Written {
            state: written,
            source_state,
            ..
        } = outcome
        else {
            panic!("expected Written, got {outcome:?}");
        };
        assert_eq!(written.head_state, HeadState::Active);
        assert!(written.is_effective);
        assert_eq!(written.effective_version_id, Some(written.version_id));
        assert_eq!(written.effective_basis, Some(EffectiveBasis::HumanVerbatim));
        assert_eq!(source_state, Some(SourceState::Matched));

        shutdown_notify.notify_waiters();
        server.await.unwrap();
        tokio::task::spawn_blocking(move || {
            collector_thread.shut_down();
            writer_thread.shut_down();
            vector_thread.shut_down();
            index_thread.shut_down();
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn bootstrap_is_read_only_and_registers_git_project_after_replying_and_human_routes_work()
    {
        use siltbed_core::api::agent::{
            AgentArchiveRequest, AgentBootstrapRequest, AgentContext, AgentRememberRequest,
        };
        use siltbed_core::api::human::{
            HumanApproveRequest, HumanArchiveRequest, HumanDismissArchiveRequest,
            HumanDismissRequest, HumanDismissSessionRequest, HumanPinRequest, HumanRestoreRequest,
            HumanReviewRequest, HumanRevokeRequest, HumanUnpinRequest,
        };
        use siltbed_core::api::memory::{
            ApproveOutcome, ArchiveOutcome, BatchDismissOutcome, DismissArchiveOutcome,
            DismissOutcome, PinOutcome, RememberOutcome, RestoreOutcome, RevokeOutcome,
            UnpinOutcome,
        };
        use siltbed_core::api::rpc::BootstrapProjectSelector;
        use siltbed_core::model::{Category, Lifecycle, Scope, Stance};
        use siltbed_human_api::HumanClient;
        use siltbed_rpc::ApiError;

        let (tmp, paths) = short_temp_paths();
        let fake_home = tmp.path().join("home");
        fs::create_dir_all(&fake_home).unwrap();

        let config = DaemonConfig::new(paths.clone())
            .with_home(Some(fake_home.clone()))
            .with_clock(Arc::new(|| 10_000));
        let bound = BoundDaemon::bind_with_config(config).unwrap();
        let (tx, rx) = oneshot::channel::<()>();
        let server = tokio::spawn(async move {
            bound
                .serve_until(async move {
                    let _ = rx.await;
                })
                .await
                .unwrap();
        });

        let agent = AgentClient::new(paths.clone());
        let human = HumanClient::new(paths.clone());

        // 1. `cwd = home` is filtered out by `project_cwd`; project-scoped remember fails with
        //    `project_required` and zero writes.
        let err = agent
            .remember(&AgentRememberRequest {
                context: AgentContext {
                    provider: "claude_code".to_string(),
                    native_session_id: Some("s1".to_string()),
                    t3_thread_id: None,
                    cwd: Some(fake_home.to_string_lossy().into_owned()),
                    git_remote: None,
                    git_common_dir: None,
                    git_branch: None,
                },
                scope: Scope::Project,
                project: BootstrapProjectSelector::Current,
                lifecycle: Lifecycle::Durable,
                topic_key: None,
                memory_id: None,
                expected_version: None,
                supersedes_memory_id: None,
                category: Category::Fact,
                stance: Stance::Affirmed,
                title: "t".to_string(),
                body: "b".to_string(),
                reason: "r".to_string(),
                quote: None,
                refs: Vec::new(),
                confidence: 1.0,
                valid_from: None,
                valid_to: None,
                expires_at: None,
                idempotency_key: None,
            })
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            ApiError::Remote { status, ref code, .. }
                if status.as_u16() == 400 && code == routes::error_codes::PROJECT_REQUIRED
        ));
        assert_eq!(human.status().await.unwrap().projects, Vec::new());

        // 2. `bootstrap` without Git info performs zero writes.
        let boot_no_git = agent
            .bootstrap(&AgentBootstrapRequest {
                context: AgentContext {
                    provider: "claude_code".to_string(),
                    native_session_id: Some("s1".to_string()),
                    t3_thread_id: None,
                    cwd: Some("/work/no-git-dir".to_string()),
                    git_remote: None,
                    git_common_dir: None,
                    git_branch: None,
                },
                project: BootstrapProjectSelector::Current,
                token_budget: None,
            })
            .await
            .unwrap();
        assert_eq!(boot_no_git.project_id, None);
        assert_eq!(human.status().await.unwrap().projects, Vec::new());

        // 3. `bootstrap` WITH Git info replies immediately with None, then registers project async.
        let boot_git = agent
            .bootstrap(&AgentBootstrapRequest {
                context: AgentContext {
                    provider: "claude_code".to_string(),
                    native_session_id: Some("s1".to_string()),
                    t3_thread_id: None,
                    cwd: Some("/work/git-repo".to_string()),
                    git_remote: Some("https://example.com/org/git-repo.git".to_string()),
                    git_common_dir: Some("/work/git-repo/.git".to_string()),
                    git_branch: Some("main".to_string()),
                },
                project: BootstrapProjectSelector::Current,
                token_budget: None,
            })
            .await
            .unwrap();
        assert_eq!(boot_git.project_id, None);

        // Wait briefly for background `ensure_project` to finish.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        loop {
            if !human.status().await.unwrap().projects.is_empty() {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "git project was not registered in background"
            );
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }

        // 4. Exercise approval & lifecycle routes: approve, pin, unpin, agent propose_archive,
        //    dismiss_archive, revoke, human archive, restore, dismiss, dismiss_session.
        let mk_ctx = |sid: &str| AgentContext {
            provider: "claude_code".to_string(),
            native_session_id: Some(sid.to_string()),
            t3_thread_id: None,
            cwd: Some("/work/git-repo".to_string()),
            git_remote: None,
            git_common_dir: None,
            git_branch: None,
        };
        let RememberOutcome::Written { state: m1, .. } = agent
            .remember(&AgentRememberRequest {
                context: mk_ctx("s-life"),
                scope: Scope::Project,
                project: BootstrapProjectSelector::Current,
                lifecycle: Lifecycle::Durable,
                topic_key: Some("life/m1".to_string()),
                memory_id: None,
                expected_version: None,
                supersedes_memory_id: None,
                category: Category::Decision,
                stance: Stance::Affirmed,
                title: "Lifecycle memory".to_string(),
                body: "Body for lifecycle test".to_string(),
                reason: "test".to_string(),
                quote: None,
                refs: Vec::new(),
                confidence: 1.0,
                valid_from: None,
                valid_to: None,
                expires_at: None,
                idempotency_key: None,
            })
            .await
            .unwrap()
        else {
            panic!("expected Written");
        };

        let rev = human.review(&HumanReviewRequest::default()).await.unwrap();
        assert!(matches!(
            human
                .approve(&HumanApproveRequest {
                    memory_id: m1.memory_id.clone(),
                    version_id: m1.version_id.clone(),
                    content_hash: rev.items[0].head_content_hash,
                    supersede_decision: None,
                    reason: None,
                    expected_state: None,
                })
                .await
                .unwrap(),
            ApproveOutcome::Approved { .. }
        ));
        assert!(matches!(
            human
                .pin(&HumanPinRequest {
                    memory_id: m1.memory_id.clone(),
                    reason: None,
                    expected_state: None,
                })
                .await
                .unwrap(),
            PinOutcome::Pinned { .. }
        ));
        assert!(matches!(
            human
                .unpin(&HumanUnpinRequest {
                    memory_id: m1.memory_id.clone(),
                    reason: None,
                    expected_state: None,
                })
                .await
                .unwrap(),
            UnpinOutcome::Unpinned { .. }
        ));
        assert!(matches!(
            agent
                .archive(&AgentArchiveRequest {
                    context: mk_ctx("s-life"),
                    memory_id: m1.memory_id.clone(),
                    expected_version: Some(m1.version_id.clone()),
                    reason: "propose".to_string(),
                })
                .await
                .unwrap(),
            ArchiveOutcome::ProposedArchive { .. }
        ));
        assert!(matches!(
            human
                .dismiss_archive(&HumanDismissArchiveRequest {
                    memory_id: m1.memory_id.clone(),
                    reason: None,
                    expected_state: None,
                })
                .await
                .unwrap(),
            DismissArchiveOutcome::Dismissed { .. }
        ));
        assert!(matches!(
            human
                .revoke(&HumanRevokeRequest {
                    memory_id: m1.memory_id.clone(),
                    reason: None,
                    expected_state: None,
                })
                .await
                .unwrap(),
            RevokeOutcome::Revoked { .. }
        ));
        assert!(matches!(
            human
                .archive(&HumanArchiveRequest {
                    memory_id: m1.memory_id.clone(),
                    expected_version: None,
                    reason: "human archive".to_string(),
                    expected_state: None,
                })
                .await
                .unwrap(),
            ArchiveOutcome::Archived { .. }
        ));
        assert!(matches!(
            human
                .restore(&HumanRestoreRequest {
                    memory_id: m1.memory_id.clone(),
                    reason: None,
                    expected_state: None,
                })
                .await
                .unwrap(),
            RestoreOutcome::Restored { .. }
        ));
        assert!(matches!(
            human
                .dismiss(&HumanDismissRequest {
                    memory_id: m1.memory_id.clone(),
                    version_id: m1.version_id.clone(),
                    reason: None,
                    expected_state: None,
                })
                .await
                .unwrap(),
            DismissOutcome::Dismissed { .. }
        ));

        let _ = agent
            .remember(&AgentRememberRequest {
                context: mk_ctx("s-batch"),
                scope: Scope::Global,
                project: BootstrapProjectSelector::Global,
                lifecycle: Lifecycle::Durable,
                topic_key: None,
                memory_id: None,
                expected_version: None,
                supersedes_memory_id: None,
                category: Category::Fact,
                stance: Stance::Affirmed,
                title: "Batch dismiss target".to_string(),
                body: "Body".to_string(),
                reason: "r".to_string(),
                quote: None,
                refs: Vec::new(),
                confidence: 1.0,
                valid_from: None,
                valid_to: None,
                expires_at: None,
                idempotency_key: None,
            })
            .await
            .unwrap();
        let batch_out = human
            .dismiss_session(&HumanDismissSessionRequest {
                provider: "claude_code".to_string(),
                native_session_id: "s-batch".to_string(),
                reason: None,
            })
            .await
            .unwrap();
        assert!(matches!(
            batch_out,
            BatchDismissOutcome::Completed {
                dismissed_count: 1,
                ..
            }
        ));

        let _ = tx.send(());
        server.await.unwrap();
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn startup_index_open_failure_retries_and_finishes_pending_purge_without_new_writes() {
        use siltbed_core::model::{Category, Lifecycle, Scope, Stance};
        use siltbed_human_api::HumanClient;
        use siltbed_store::RememberOutcome;

        let (_tmp, paths) = short_temp_paths();

        // 1. Seed a memory, take a formal backup, then commit a purge WITHOUT `finish_purge`.
        let old_backup_name = {
            let mut truth = TruthStore::open_or_init(&paths).unwrap();
            let RememberOutcome::Written { state, .. } = truth
                .remember(
                    &siltbed_store::RememberRequest {
                        actor: siltbed_core::trust::WriteActor::Human,
                        scope: Scope::Global,
                        project_id: None,
                        origin_project_id: None,
                        lifecycle: Lifecycle::Durable,
                        topic_key: None,
                        memory_id: None,
                        expected_version: None,
                        supersedes_memory_id: None,
                        supersede_decision: None,
                        category: Category::Fact,
                        stance: Stance::Affirmed,
                        title: "Secret pending purge".to_string(),
                        body: "Unique B5 purge body marker".to_string(),
                        reason: "seed".to_string(),
                        quote: None,
                        unverified_quote: None,
                        refs: Vec::new(),
                        provider: None,
                        native_session_id: None,
                        git_branch: None,
                        confidence: 1.0,
                        valid_from: None,
                        valid_to: None,
                        expires_at: None,
                        idempotency_key: None,
                        allow_global_policy_override: false,
                    },
                    1_000_000,
                )
                .unwrap()
            else {
                panic!("expected Written");
            };
            let siltbed_store::BackupOutcome::Created(info) =
                siltbed_store::create_backup(&truth, &paths, 1_000_100).unwrap()
            else {
                panic!("expected backup created");
            };
            let outcome = truth
                .purge(
                    &siltbed_core::api::purge::PurgeTarget::Memory(state.memory_id),
                    1_000_200,
                )
                .unwrap();
            assert!(matches!(
                outcome,
                siltbed_core::api::purge::PurgeOutcome::Purged(_)
            ));
            assert!(truth.purge_cleanup_pending().unwrap().is_some());
            info.file_name
        };

        // 2. Make initial `IndexStore::open` fail by placing a directory at `index.db`.
        fs::create_dir_all(paths.index_db()).unwrap();

        let mut cfg = DaemonConfig::new(paths.clone());
        cfg.clock = Arc::new(|| 1_000_500);
        cfg.sweep_interval = std::time::Duration::from_millis(50);
        cfg.backup_initial_delay = std::time::Duration::from_millis(50);
        cfg.backup_check_interval = std::time::Duration::from_millis(50);
        cfg.backup_min_age_ms = 100;
        cfg.index_retry_initial = std::time::Duration::from_millis(25);
        cfg.index_retry_max = std::time::Duration::from_millis(100);

        let daemon = BoundDaemon::bind_with_config(cfg).unwrap();
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let server = tokio::spawn(async move {
            daemon
                .serve_until(async move {
                    let _ = rx.await;
                })
                .await
                .unwrap();
        });

        let human = HumanClient::new(paths.clone());
        let status = human.status().await.unwrap();
        assert!(!status.index_ready, "index must initially fail to open");

        // 2b. Verify maintenance loop runs from startup without waiting for index readiness:
        //     `backup_tick` must create a scheduled backup while `index.db` is still blocked.
        let sched_deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            let backups = siltbed_store::list_backups(&paths).unwrap();
            if backups.len() >= 2 {
                break;
            }
            assert!(
                std::time::Instant::now() < sched_deadline,
                "scheduled backup was blocked while index failed to open"
            );
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        assert!(
            !human.status().await.unwrap().index_ready,
            "index must still be unavailable before removing blocking directory"
        );

        // 3. Remove the blocking directory so `index.db` becomes usable, with NO new writes and
        //    NO explicit reopen/recall call.
        fs::remove_dir(paths.index_db()).unwrap();

        // 4. Within a short timeout, the indexer must retry with backoff, open the index, and
        //    maintenance must finish the pending purge cleanup (replacing all old backups and
        //    clearing `purge_cleanup_pending`).
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        loop {
            let status = human.status().await.unwrap();
            let backups = siltbed_store::list_backups(&paths).unwrap();
            let old_gone = !backups.iter().any(|b| b.file_name == old_backup_name);
            let pending_cleared = TruthStore::open_read_only(&paths.store_db())
                .unwrap()
                .purge_cleanup_pending()
                .unwrap()
                .is_none();
            if status.index_ready && old_gone && backups.len() == 1 && pending_cleared {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "index retry / pending purge cleanup stalled: index_ready={}, old_gone={}, backups={}, pending_cleared={}",
                status.index_ready,
                old_gone,
                backups.len(),
                pending_cleared
            );
            tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        }

        let _ = tx.send(());
        server.await.unwrap();
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn tombstoned_session_agent_bootstrap_and_remember_do_not_recreate_project() {
        use siltbed_core::api::agent::{AgentBootstrapRequest, AgentContext, AgentRememberRequest};
        use siltbed_core::api::rpc::BootstrapProjectSelector;
        use siltbed_core::ingest::derive_session_id;
        use siltbed_core::model::{Category, Lifecycle, Scope, Stance};
        use siltbed_human_api::HumanClient;
        use siltbed_store::{EnsureProjectOutcome, ProjectIdentity, RememberOutcome};

        let (_tmp, paths) = short_temp_paths();
        let sess_id = "sess-purged-http";
        {
            let mut truth = TruthStore::open_or_init(&paths).unwrap();
            let EnsureProjectOutcome::Resolved(p) = truth
                .ensure_project(
                    &ProjectIdentity {
                        cwd: Some("/work/b1-http".into()),
                        git_remote: Some("https://example.invalid/org/b1-http.git".into()),
                        ..ProjectIdentity::default()
                    },
                    1_000,
                )
                .unwrap()
            else {
                panic!("expected project");
            };
            let _ = truth
                .ingest_batch(
                    &siltbed_store::IngestBatch {
                        provider: "claude_code".into(),
                        locator: "/logs/b1.jsonl".into(),
                        expected_cursor: None,
                        next_cursor: siltbed_core::ingest::SourceCursor {
                            byte_offset: 10,
                            item: 0,
                        },
                        fingerprint: None,
                        parser_version: 1,
                        author_rule_version: 1,
                        file: None,
                        reread: false,
                        sessions: vec![siltbed_store::SessionInput {
                            native_session_id: sess_id.into(),
                            project_id: Some(p.project_id.clone()),
                            parent_native_session_id: None,
                            parent_from_t3: false,
                            title: None,
                            cwd: Some("/work/b1-http".into()),
                            vendor_meta: None,
                            started_at: Some(1_000),
                            last_event_at: Some(1_000),
                        }],
                        events: Vec::new(),
                        issues: Vec::new(),
                    },
                    1_000,
                )
                .unwrap();
            let sid = derive_session_id("claude_code", sess_id);
            assert!(matches!(
                truth
                    .purge(
                        &siltbed_core::api::purge::PurgeTarget::Project(p.project_id),
                        2_000
                    )
                    .unwrap(),
                siltbed_core::api::purge::PurgeOutcome::Purged(_)
            ));
            assert!(truth.is_session_tombstoned("claude_code", sess_id).unwrap());
            let _ = sid;
        }

        let daemon = BoundDaemon::bind(&paths).unwrap();
        let (tx, rx) = oneshot::channel::<()>();
        let server = tokio::spawn(async move {
            daemon
                .serve_until(async move {
                    let _ = rx.await;
                })
                .await
                .unwrap();
        });

        let agent = AgentClient::new(paths.clone());
        let human = HumanClient::new(paths.clone());
        let purged_ctx = AgentContext {
            provider: "claude_code".into(),
            native_session_id: Some(sess_id.into()),
            t3_thread_id: None,
            cwd: Some("/work/b1-http".into()),
            git_remote: Some("https://example.invalid/org/b1-http.git".into()),
            git_common_dir: None,
            git_branch: None,
        };

        // `bootstrap` with Git info must NOT register a project in the background.
        let boot = agent
            .bootstrap(&AgentBootstrapRequest {
                context: purged_ctx.clone(),
                project: BootstrapProjectSelector::Current,
                token_budget: None,
            })
            .await
            .unwrap();
        assert_eq!(boot.project_id, None);
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;

        // `remember` from the tombstoned session must return `RejectedPurged` without creating a project.
        let rem = agent
            .remember(&AgentRememberRequest {
                context: purged_ctx,
                scope: Scope::Project,
                project: BootstrapProjectSelector::Current,
                lifecycle: Lifecycle::Durable,
                topic_key: Some("rule/b1".into()),
                memory_id: None,
                expected_version: None,
                supersedes_memory_id: None,
                category: Category::Fact,
                stance: Stance::Affirmed,
                title: "Purged replay".into(),
                body: "Must not recreate project or write memory".into(),
                reason: "test".into(),
                quote: None,
                refs: Vec::new(),
                confidence: 1.0,
                valid_from: None,
                valid_to: None,
                expires_at: None,
                idempotency_key: None,
            })
            .await
            .unwrap();
        assert_eq!(rem, RememberOutcome::RejectedPurged);

        // Verify zero projects named or aliased.
        let status = human.status().await.unwrap();
        assert!(
            status.projects.iter().all(|p| p.name.is_empty()),
            "purged session must not recreate any project: {:?}",
            status.projects
        );

        let _ = tx.send(());
        server.await.unwrap();
    }

    #[test]
    fn cleanup_source_corrupt_halts_writer_immediately() {
        use siltbed_core::api::maintenance::{CleanupStepStatus, PurgeCleanupReport};

        let (_tmp, paths) = short_temp_paths();
        let truth = TruthStore::open_or_init(&paths).unwrap();
        let (writer, writer_thread) = writer::spawn(truth).unwrap();

        let report = PurgeCleanupReport {
            complete: false,
            index_caught_up: CleanupStepStatus::Done,
            index_applied_seq: Some(0),
            truth_wal_truncated: CleanupStepStatus::Done,
            index_wal_truncated: CleanupStepStatus::Done,
            vectors_cleaned: CleanupStepStatus::Done,
            new_backup: CleanupStepStatus::Failed {
                reason: "source_corrupt",
            },
            new_backup_path: None,
            old_backups_removed: CleanupStepStatus::Skipped {
                reason: "new_backup_not_created",
            },
            deleted_backups: Vec::new(),
            undeleted_backups: Vec::new(),
            pending_flag_cleared: CleanupStepStatus::Skipped {
                reason: "previous_steps_incomplete",
            },
            quarantine_listed: CleanupStepStatus::Done,
            quarantine_entries: Vec::new(),
        };

        assert_eq!(writer.halted_reason(), None);
        maintenance::halt_if_cleanup_saw_corruption(&writer, &report);
        assert_eq!(writer.halted_reason(), Some("source_corrupt"));
        assert!(matches!(
            writer.run_blocking(Priority::High, |t| t.max_change_seq()),
            Err(writer::WriterError::Halted)
        ));

        writer_thread.shut_down();
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn mid_flight_policy_switch_blocks_recall_open_remember_and_async_project_reg() {
        use std::sync::mpsc;

        use siltbed_core::api::agent::{
            AgentBootstrapRequest, AgentContext, AgentOpenRequest, AgentRecallRequest,
            AgentRememberRequest,
        };
        use siltbed_core::api::human::HumanAccessSetRequest;
        use siltbed_core::api::memory::RememberOutcome;
        use siltbed_core::api::rpc::{BootstrapProjectSelector, OpenTarget, ReadProjectSelector};
        use siltbed_core::model::{AgentAccessMode, Category, Lifecycle, Scope, Stance};
        use siltbed_core::recall::RecallLayer;
        use siltbed_human_api::HumanClient;
        use siltbed_rpc::ApiError;

        let (_tmp, paths) = short_temp_paths();
        let mut truth = TruthStore::open_or_init(&paths).unwrap();
        let identity = truth.identity().unwrap();
        let store_schema_version = truth.schema_version().unwrap();
        let sqlite_version = Arc::new(assert_sqlite_version().unwrap());

        // Seed one approved global memory so recall/open have real content to return.
        let seeded_id = match truth
            .remember(
                &siltbed_core::api::memory::RememberRequest {
                    actor: siltbed_core::trust::WriteActor::Human,
                    scope: Scope::Global,
                    project_id: None,
                    origin_project_id: None,
                    lifecycle: Lifecycle::Durable,
                    topic_key: Some("concurrency/seed".into()),
                    memory_id: None,
                    expected_version: None,
                    supersedes_memory_id: None,
                    supersede_decision: None,
                    category: Category::Fact,
                    stance: Stance::Affirmed,
                    title: "Seeded secret phrase".into(),
                    body: "UniqueTokenAlpha9988 must not leak after policy tightens.".into(),
                    reason: "seed".into(),
                    quote: None,
                    unverified_quote: None,
                    refs: Vec::new(),
                    provider: None,
                    native_session_id: None,
                    git_branch: None,
                    confidence: 1.0,
                    valid_from: None,
                    valid_to: None,
                    expires_at: None,
                    idempotency_key: None,
                    allow_global_policy_override: false,
                },
                1_000,
            )
            .unwrap()
        {
            RememberOutcome::Written { state, .. } => state.memory_id,
            other => panic!("unexpected seed outcome: {other:?}"),
        };

        fs::create_dir_all(paths.run_dir()).unwrap();
        let sock = paths.validated_daemon_socket().unwrap();
        let raw_listener = tokio::net::UnixListener::bind(&sock).unwrap();

        let config = DaemonConfig::new(paths.clone()).with_clock(Arc::new(|| 5_000));
        let (writer, writer_thread) = writer::spawn(truth).unwrap();
        let readers = ReaderPool::new(paths.clone(), identity.clone());
        let (index, index_thread) = index_thread::spawn(
            paths.clone(),
            identity.clone(),
            readers.clone(),
            &writer,
            config.index_retry_initial,
            config.index_retry_max,
        )
        .unwrap();
        let (vectors, vector_thread) = vector_thread::spawn(&config, identity, &writer).unwrap();
        let (reflect, _reflect_thread) =
            reflect_thread::spawn(&config, writer.clone(), Some(readers.clone())).unwrap();
        let (collector, collector_thread) = collect::spawn(
            CollectorConfig {
                paths: paths.clone(),
                home: None,
                homes: siltbed_adapters::VendorHomes::default(),
                clock: Arc::clone(&config.clock),
            },
            writer.clone(),
        )
        .unwrap();
        let maintenance = Maintenance::new(
            &config,
            writer.clone(),
            index.clone(),
            vectors.clone(),
            readers.clone(),
        );
        let shutdown_notify = Arc::new(Notify::new());
        let test_gate = Arc::new(crate::state::InFlightTestGate::default());
        let state = AppState {
            paths: paths.clone(),
            home: None,
            homes: siltbed_adapters::VendorHomes::default(),
            clock: Arc::clone(&config.clock),
            sqlite_version,
            store_schema_version,
            pid: std::process::id(),
            access_policy: Arc::new(AccessPolicyCell::new(AccessPolicy::default_full())),
            writer: writer.clone(),
            index: index.clone(),
            vectors,
            reflect,
            readers,
            collector,
            maintenance,
            shutdown_notify: Arc::clone(&shutdown_notify),
            shutting_down: Arc::new(AtomicBool::new(false)),
            last_api_write_seq: Arc::new(AtomicI64::new(0)),
            test_gate: Arc::clone(&test_gate),
        };

        let router = crate::routes::build_router(state);
        let notify = Arc::clone(&shutdown_notify);
        let server = tokio::spawn(async move {
            let _ = axum::serve(raw_listener, router)
                .with_graceful_shutdown(async move {
                    notify.notified().await;
                })
                .await;
        });

        // Wait until index thread opens `index.db` and catches up to the seeded memory.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while std::time::Instant::now() < deadline {
            let p = index.progress();
            if p.ready && p.applied_seq.is_some_and(|s| s >= 1) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(15)).await;
        }
        assert!(index.progress().ready);

        let agent = AgentClient::new(paths.clone());
        let human = HumanClient::new(paths.clone());
        let base_ctx = AgentContext {
            provider: "claude_code".into(),
            native_session_id: Some("sess-conc".into()),
            t3_thread_id: None,
            cwd: None,
            git_remote: None,
            git_common_dir: None,
            git_branch: None,
        };

        // 1. In-flight `recall`: enters in `full`, pauses after reading hits, human switches to
        // `human_only`, then `recall` resumes -> middleware replaces body with 403 `agent_access_disabled`.
        let (entered, release) = test_gate.arm("agent_recall");
        let agent_for_recall = agent.clone();
        let ctx_for_recall = base_ctx.clone();
        let recall_task = tokio::spawn(async move {
            agent_for_recall
                .recall(&AgentRecallRequest {
                    context: ctx_for_recall,
                    queries: vec!["UniqueTokenAlpha9988".into()],
                    layer: RecallLayer::Refined,
                    project: ReadProjectSelector::Global,
                    after: None,
                    before: None,
                    as_of: None,
                    include_current_session: false,
                    limit: 10,
                    cursor: None,
                    caller: None,
                })
                .await
        });
        entered.await.unwrap();
        human
            .access_set(&HumanAccessSetRequest {
                agent_mode: Some(AgentAccessMode::HumanOnly),
                require_terminal: None,
            })
            .await
            .unwrap();
        let _ = release.send(());
        let recall_err = recall_task.await.unwrap().unwrap_err();
        assert!(
            matches!(recall_err, ApiError::Remote { ref code, .. } if code == routes::error_codes::AGENT_ACCESS_DISABLED),
            "expected agent_access_disabled for in-flight recall, got {recall_err:?}"
        );

        // Reset to `full` for the next case.
        human
            .access_set(&HumanAccessSetRequest {
                agent_mode: Some(AgentAccessMode::Full),
                require_terminal: None,
            })
            .await
            .unwrap();

        // 2. In-flight `open`: enters in `full`, pauses after reading memory detail, human switches
        // to `write_only`, then `open` resumes -> 403 `agent_access_disabled`.
        let (entered, release) = test_gate.arm("agent_open");
        let agent_for_open = agent.clone();
        let ctx_for_open = base_ctx.clone();
        let mid_for_open = seeded_id.clone();
        let open_task = tokio::spawn(async move {
            agent_for_open
                .open(&AgentOpenRequest {
                    context: ctx_for_open,
                    target: OpenTarget::Memory {
                        memory_id: mid_for_open,
                        version_id: None,
                    },
                })
                .await
        });
        entered.await.unwrap();
        human
            .access_set(&HumanAccessSetRequest {
                agent_mode: Some(AgentAccessMode::WriteOnly),
                require_terminal: None,
            })
            .await
            .unwrap();
        let _ = release.send(());
        let open_err = open_task.await.unwrap().unwrap_err();
        assert!(
            matches!(open_err, ApiError::Remote { ref code, .. } if code == routes::error_codes::AGENT_ACCESS_DISABLED),
            "expected agent_access_disabled for in-flight open, got {open_err:?}"
        );

        // Reset to `full`.
        human
            .access_set(&HumanAccessSetRequest {
                agent_mode: Some(AgentAccessMode::Full),
                require_terminal: None,
            })
            .await
            .unwrap();

        // 2b. In-flight `page`: enters in `full`, pauses after rendering page, human switches to
        // `write_only`, then `page` resumes -> middleware replaces body with 403 `agent_access_disabled`.
        let (entered, release) = test_gate.arm("agent_page");
        let agent_for_page = agent.clone();
        let ctx_for_page = base_ctx.clone();
        let page_task = tokio::spawn(async move {
            agent_for_page
                .page(&siltbed_core::api::agent::AgentPageRequest {
                    context: ctx_for_page,
                    project: BootstrapProjectSelector::Global,
                    token_budget: None,
                })
                .await
        });
        entered.await.unwrap();
        human
            .access_set(&HumanAccessSetRequest {
                agent_mode: Some(AgentAccessMode::WriteOnly),
                require_terminal: None,
            })
            .await
            .unwrap();
        let _ = release.send(());
        let page_err = page_task.await.unwrap().unwrap_err();
        assert!(
            matches!(page_err, ApiError::Remote { ref code, .. } if code == routes::error_codes::AGENT_ACCESS_DISABLED),
            "expected agent_access_disabled for in-flight page, got {page_err:?}"
        );

        // Reset to `full`.
        human
            .access_set(&HumanAccessSetRequest {
                agent_mode: Some(AgentAccessMode::Full),
                require_terminal: None,
            })
            .await
            .unwrap();

        // 3. In-flight `remember` paused after passing entry middleware in `full`, human switches
        // to `human_only`, `remember` enters writer queue -> writer re-check refuses with zero writes.
        let (entered, release) = test_gate.arm("agent_remember_before_enqueue");
        let agent_for_rem = agent.clone();
        let ctx_for_rem = base_ctx.clone();
        let rem_task = tokio::spawn(async move {
            agent_for_rem
                .remember(&AgentRememberRequest {
                    context: ctx_for_rem,
                    scope: Scope::Global,
                    project: BootstrapProjectSelector::Global,
                    lifecycle: Lifecycle::Durable,
                    topic_key: Some("concurrency/blocked".into()),
                    memory_id: None,
                    expected_version: None,
                    supersedes_memory_id: None,
                    category: Category::Fact,
                    stance: Stance::Affirmed,
                    title: "Must not land".into(),
                    body: "Should be dropped by writer re-check".into(),
                    reason: "test".into(),
                    quote: None,
                    refs: Vec::new(),
                    confidence: 1.0,
                    valid_from: None,
                    valid_to: None,
                    expires_at: None,
                    idempotency_key: None,
                })
                .await
        });
        entered.await.unwrap();
        human
            .access_set(&HumanAccessSetRequest {
                agent_mode: Some(AgentAccessMode::HumanOnly),
                require_terminal: None,
            })
            .await
            .unwrap();
        let _ = release.send(());
        let rem_err = rem_task.await.unwrap().unwrap_err();
        assert!(
            matches!(rem_err, ApiError::Remote { ref code, .. } if code == routes::error_codes::AGENT_ACCESS_DISABLED),
            "expected agent_access_disabled for queued remember, got {rem_err:?}"
        );
        let status_after = human.status().await.unwrap();
        assert_eq!(status_after.store.pending_reviews, 0);

        // Reset to `full`.
        human
            .access_set(&HumanAccessSetRequest {
                agent_mode: Some(AgentAccessMode::Full),
                require_terminal: None,
            })
            .await
            .unwrap();

        // 4. Async Git project registration queued by `bootstrap` (`Priority::Low`) while the
        // writer thread is parked, followed by `access_set(HumanOnly)` (`Priority::High`):
        // `access_set` runs before the `Low` job, so the project is NOT registered (§3.5).
        let (park_started_tx, park_started_rx) = mpsc::channel();
        let (park_release_tx, park_release_rx) = mpsc::channel::<()>();
        let _park_rx = writer.enqueue(Priority::High, move |_| {
            let _ = park_started_tx.send(());
            let _ = park_release_rx.recv();
            Ok(())
        });
        tokio::task::spawn_blocking(move || park_started_rx.recv().unwrap())
            .await
            .unwrap();

        let _boot = agent
            .bootstrap(&AgentBootstrapRequest {
                context: AgentContext {
                    provider: "claude_code".into(),
                    native_session_id: Some("sess-boot".into()),
                    t3_thread_id: None,
                    cwd: Some("/work/queued-git-repo".into()),
                    git_remote: Some("https://example.invalid/org/queued-git-repo.git".into()),
                    git_common_dir: Some("/work/queued-git-repo/.git".into()),
                    git_branch: Some("main".into()),
                },
                project: BootstrapProjectSelector::Current,
                token_budget: None,
            })
            .await
            .unwrap();

        // Yield once so the spawned `Low` task has enqueued on `writer`, then enqueue `High`
        // `access_set(HumanOnly)` and unpark the writer thread.
        tokio::task::yield_now().await;
        let human_for_switch = human.clone();
        let switch_task = tokio::spawn(async move {
            human_for_switch
                .access_set(&HumanAccessSetRequest {
                    agent_mode: Some(AgentAccessMode::HumanOnly),
                    require_terminal: None,
                })
                .await
                .unwrap()
        });
        // Give the HTTP handler a moment to reach the writer queue, then release the park job.
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        let _ = park_release_tx.send(());
        switch_task.await.unwrap();

        // Drain the low-priority queue by running one more low-priority no-op job.
        writer.run(Priority::Low, |_| Ok(())).await.unwrap();
        let final_status = human.status().await.unwrap();
        assert!(
            final_status.projects.is_empty(),
            "bootstrap async project registration must be skipped after switching to human_only: {:?}",
            final_status.projects
        );

        shutdown_notify.notify_waiters();
        server.await.unwrap();
        tokio::task::spawn_blocking(move || {
            collector_thread.shut_down();
            writer_thread.shut_down();
            vector_thread.shut_down();
            index_thread.shut_down();
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn maintenance_route_reports_backups_quarantine_errors_and_pending_cleanup() {
        use std::os::unix::fs::PermissionsExt;

        use siltbed_core::api::human::{HumanAccessSetRequest, MAX_MAINTENANCE_BACKUPS};
        use siltbed_core::model::AgentAccessMode;
        use siltbed_human_api::HumanClient;

        let dir = tempfile::Builder::new()
            .prefix("sbmnt-")
            .tempdir_in("/tmp")
            .unwrap();
        let paths = SiltbedPaths::from_root(dir.path().join("r"));
        let empty_home = dir.path().join("empty_home");
        let config =
            DaemonConfig::new(paths.clone()).with_homes(vendor_homes_from_home(Some(&empty_home)));
        let bound = BoundDaemon::bind_with_config(config).unwrap();
        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
        let task = tokio::spawn(async move {
            bound
                .serve_until(async move {
                    let _ = shutdown_rx.await;
                })
                .await
        });

        let human = HumanClient::new(paths.clone());

        // 1. Empty store: zero backups, zero quarantine entries, no pending cleanup.
        let empty = human.maintenance().await.unwrap();
        assert_eq!(empty.backups, Some(Vec::new()));
        assert_eq!(empty.backups_total, Some(0));
        assert_eq!(empty.backups_error, None);
        assert_eq!(empty.quarantine, Some(Vec::new()));
        assert_eq!(empty.quarantine_error, None);
        assert_eq!(empty.cleanup_pending_since, None);

        // 2. More than 50 backups -> newest 50 returned, total = 55; plus quarantine names.
        fs::create_dir_all(paths.backups_dir()).unwrap();
        fs::set_permissions(paths.backups_dir(), fs::Permissions::from_mode(0o700)).unwrap();
        for i in 1..=55i64 {
            let ts = 1_700_000_000_000 + i;
            let name = format!("store-{ts:013}.db");
            let file_path = paths.backups_dir().join(name);
            let payload = vec![b'x'; usize::try_from(i).unwrap()];
            fs::write(&file_path, payload).unwrap();
        }
        fs::create_dir_all(paths.quarantine_dir().join("store-1700000000001")).unwrap();
        fs::create_dir_all(paths.quarantine_dir().join("store-1700000000002")).unwrap();

        let full = human.maintenance().await.unwrap();
        let backups = full.backups.as_ref().expect("backups readable");
        assert_eq!(backups.len(), MAX_MAINTENANCE_BACKUPS);
        assert_eq!(full.backups_total, Some(55));
        assert_eq!(full.backups_error, None);
        assert_eq!(backups[0].file_name, "store-1700000000055.db");
        assert_eq!(backups[0].timestamp_ms, 1_700_000_000_055);
        assert_eq!(backups[0].size_bytes, 55);
        assert_eq!(backups[49].file_name, "store-1700000000006.db");
        assert_eq!(
            full.quarantine.as_deref(),
            Some(
                &[
                    "store-1700000000001".to_string(),
                    "store-1700000000002".to_string(),
                ][..]
            )
        );
        for name in full.quarantine.as_ref().unwrap() {
            assert!(
                !name.contains('/'),
                "quarantine name must not contain path: {name}"
            );
        }

        // 3. Unreadable backups dir: backups + total are None, error set; quarantine unaffected.
        fs::set_permissions(paths.backups_dir(), fs::Permissions::from_mode(0o000)).unwrap();
        let bad_backups = human.maintenance().await.unwrap();
        fs::set_permissions(paths.backups_dir(), fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(bad_backups.backups, None);
        assert_eq!(bad_backups.backups_total, None);
        assert_eq!(
            bad_backups.backups_error.as_deref(),
            Some("permission_denied")
        );
        assert_eq!(
            bad_backups.quarantine.as_deref(),
            Some(
                &[
                    "store-1700000000001".to_string(),
                    "store-1700000000002".to_string(),
                ][..]
            )
        );
        assert_eq!(bad_backups.quarantine_error, None);

        // 4. Unreadable quarantine dir: quarantine is None, error set; backups unaffected.
        fs::set_permissions(paths.quarantine_dir(), fs::Permissions::from_mode(0o000)).unwrap();
        let bad_q = human.maintenance().await.unwrap();
        fs::set_permissions(paths.quarantine_dir(), fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(bad_q.quarantine, None);
        assert_eq!(bad_q.quarantine_error.as_deref(), Some("permission_denied"));
        assert_eq!(bad_q.backups_total, Some(55));
        assert_eq!(bad_q.backups_error, None);

        // 5. Available under all 3 agent access modes.
        for mode in [
            AgentAccessMode::HumanOnly,
            AgentAccessMode::WriteOnly,
            AgentAccessMode::Full,
        ] {
            human
                .access_set(&HumanAccessSetRequest {
                    agent_mode: Some(mode),
                    require_terminal: None,
                })
                .await
                .unwrap();
            let resp = human.maintenance().await.unwrap();
            assert_eq!(resp.backups_total, Some(55));
        }

        let _ = shutdown_tx.send(());
        task.await.unwrap().unwrap();
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn maintenance_route_returns_promptly_during_purge_and_reports_pending_cleanup() {
        use std::sync::mpsc;
        use std::time::{Duration, Instant};

        use siltbed_core::api::human::{HumanPurgePlanRequest, HumanPurgeRequest};
        use siltbed_core::api::memory::RememberOutcome;
        use siltbed_core::api::purge::{PurgeOutcome, PurgePlanOutcome, PurgeTarget};
        use siltbed_core::model::{Category, Lifecycle, Scope, Stance};
        use siltbed_core::trust::WriteActor;
        use siltbed_human_api::HumanClient;
        use siltbed_store::RememberRequest;

        let dir = tempfile::Builder::new()
            .prefix("sbmntb-")
            .tempdir_in("/tmp")
            .unwrap();
        let paths = SiltbedPaths::from_root(dir.path().join("r"));
        let empty_home = dir.path().join("empty_home");
        let config =
            DaemonConfig::new(paths.clone()).with_homes(vendor_homes_from_home(Some(&empty_home)));
        let bound = BoundDaemon::bind_with_config(config).unwrap();

        let (writer, writer_thread) = crate::writer::spawn(bound.truth).unwrap();
        let readers = ReaderPool::new(bound.config.paths.clone(), bound.identity.clone());
        let (index, index_thread) = crate::index_thread::spawn(
            bound.config.paths.clone(),
            bound.identity.clone(),
            readers.clone(),
            &writer,
            bound.config.index_retry_initial,
            bound.config.index_retry_max,
        )
        .unwrap();
        let (vectors, vector_thread) =
            crate::vector_thread::spawn(&bound.config, bound.identity.clone(), &writer).unwrap();
        let maintenance = Maintenance::new(
            &bound.config,
            writer.clone(),
            index.clone(),
            vectors.clone(),
            readers.clone(),
        );
        let (reflect, _reflect_thread) =
            reflect_thread::spawn(&bound.config, writer.clone(), Some(readers.clone())).unwrap();
        let (collector, collector_thread) = crate::collect::spawn(
            CollectorConfig {
                paths: bound.config.paths.clone(),
                home: bound.config.home.clone(),
                homes: bound.config.homes.clone(),
                clock: Arc::clone(&bound.config.clock),
            },
            writer.clone(),
        )
        .unwrap();
        let shutdown_notify = Arc::new(Notify::new());
        let state = AppState {
            paths: bound.config.paths.clone(),
            home: bound.config.home.clone(),
            homes: bound.config.homes.clone(),
            clock: Arc::clone(&bound.config.clock),
            pid: std::process::id(),
            sqlite_version: Arc::clone(&bound.sqlite_version),
            store_schema_version: bound.store_schema_version,
            writer: writer.clone(),
            index: index.clone(),
            vectors: vectors.clone(),
            reflect,
            readers,
            maintenance: maintenance.clone(),
            collector,
            access_policy: Arc::new(AccessPolicyCell::new(bound.initial_access_policy)),
            last_api_write_seq: Arc::new(AtomicI64::new(0)),
            shutting_down: Arc::new(AtomicBool::new(false)),
            shutdown_notify: Arc::clone(&shutdown_notify),
            test_gate: Arc::new(crate::state::InFlightTestGate::default()),
        };
        let handler_state = state.clone();
        let router = crate::routes::build_router(state);
        let listener = bound.listener;
        let _guard = bound.guard;
        let server_shutdown = Arc::clone(&shutdown_notify);
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, router)
                .with_graceful_shutdown(async move {
                    server_shutdown.notified().await;
                })
                .await;
        });

        // Perform a real truth-store purge without `finish_purge` so `purge_cleanup_pending` is set.
        let second_id = writer
            .run(Priority::High, |truth| {
                let seed = RememberRequest {
                    actor: WriteActor::Human,
                    provider: None,
                    native_session_id: None,
                    scope: Scope::Global,
                    project_id: None,
                    origin_project_id: None,
                    lifecycle: Lifecycle::Durable,
                    topic_key: None,
                    memory_id: None,
                    expected_version: None,
                    supersedes_memory_id: None,
                    supersede_decision: None,
                    category: Category::Fact,
                    stance: Stance::Affirmed,
                    title: "Pending cleanup seed".into(),
                    body: "Seed body for pending cleanup test".into(),
                    reason: "test".into(),
                    quote: None,
                    unverified_quote: None,
                    git_branch: None,
                    refs: Vec::new(),
                    confidence: 1.0,
                    valid_from: None,
                    valid_to: None,
                    expires_at: None,
                    idempotency_key: None,
                    allow_global_policy_override: false,
                };
                let RememberOutcome::Written { state, .. } = truth.remember(&seed, 1_000)? else {
                    panic!("expected written memory");
                };
                let PurgeOutcome::Purged(_) =
                    truth.purge(&PurgeTarget::Memory(state.memory_id), 1_700_001_234_567)?
                else {
                    panic!("expected purged outcome");
                };
                let RememberOutcome::Written { state, .. } = truth.remember(
                    &RememberRequest {
                        title: "Deleted after the client disconnects".into(),
                        ..seed
                    },
                    2_000,
                )?
                else {
                    panic!("expected written memory");
                };
                Ok(state.memory_id)
            })
            .await
            .unwrap();

        // Hold both `maintenance.lock()` and a long-running writer job (simulating a 21s purge).
        let maint_guard = maintenance.lock().await;
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let writer_job = writer.enqueue(Priority::High, move |_| {
            let _ = entered_tx.send(());
            let _ = release_rx.recv();
            Ok(())
        });
        tokio::task::spawn_blocking(move || entered_rx.recv().unwrap())
            .await
            .unwrap();

        let human = HumanClient::new(paths.clone());
        let started = Instant::now();
        let resp = tokio::time::timeout(Duration::from_secs(2), human.maintenance())
            .await
            .expect("maintenance must not block on maintenance_lock or writer")
            .unwrap();
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "maintenance took too long: {:?}",
            started.elapsed()
        );
        assert_eq!(resp.cleanup_pending_since, Some(1_700_001_234_567));
        assert_eq!(resp.backups_total, Some(0));

        let _ = release_tx.send(());
        let _ = writer_job.await;

        // A received purge still completes when the client disconnects while the request waits for
        // the maintenance lock: dropping the handler future must not drop the deletion (§19.4).
        let target = PurgeTarget::Memory(second_id);
        let plan_req = HumanPurgePlanRequest {
            target: target.clone(),
        };
        let PurgePlanOutcome::Planned(plan) = human.purge_plan(&plan_req).await.unwrap().outcome
        else {
            panic!("expected purge plan");
        };
        let abandoned = crate::routes::human::handle_purge(
            axum::extract::State(handler_state),
            crate::error::StrictJson(HumanPurgeRequest {
                target,
                plan_token: plan.plan_token,
            }),
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(50), abandoned)
                .await
                .is_err(),
            "the purge must still be waiting for the maintenance lock"
        );
        drop(maint_guard);
        let deadline = Instant::now() + Duration::from_secs(10);
        while !matches!(
            human.purge_plan(&plan_req).await.unwrap().outcome,
            PurgePlanOutcome::NotFound
        ) {
            assert!(Instant::now() < deadline, "abandoned purge never completed");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        shutdown_notify.notify_waiters();
        server.await.unwrap();
        tokio::task::spawn_blocking(move || {
            collector_thread.shut_down();
            writer_thread.shut_down();
            vector_thread.shut_down();
            index_thread.shut_down();
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn reflect_writer_halted_stops_all_further_model_calls() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::time::{Duration, Instant};

        use siltbed_core::ingest::{NormalizedEvent, SourceCursor};
        use siltbed_core::model::{AuthorKind, OriginKind, SourceProvider, TranscriptRole};
        use siltbed_core::reflect::{
            REFLECT_QUIET_MS, ReflectConsentSetRequest, ReflectConsentSource, ReflectEngineKind,
            compute_reflect_engine_id,
        };
        use siltbed_reflect::ReflectEngine;
        use siltbed_reflect::error::ReflectError;
        use siltbed_store::{EnsureProjectOutcome, IngestBatch, ProjectIdentity, SessionInput};

        struct CountingEngine(Arc<AtomicUsize>);
        impl ReflectEngine for CountingEngine {
            fn complete_with_cancel(
                &self,
                _prompt: &str,
                _schema: &serde_json::Value,
                _deadline: Instant,
                _cancel: &Arc<AtomicBool>,
            ) -> Result<String, ReflectError> {
                self.0.fetch_add(1, Ordering::SeqCst);
                Ok(r#"{"items":[]}"#.to_owned())
            }
        }

        let (_tmp, paths) = short_temp_paths();
        let now_ms: i64 = 1_760_000_000_000;
        fs::create_dir_all(paths.root()).unwrap();
        fs::write(
            paths.config_file(),
            "version = 1\n[reflect]\nclaude_code = \"claude\"\n[reflect.engines.claude]\nkind = \"claude-code\"\nprogram = \"/opt/fake/claude\"\n",
        )
        .unwrap();

        {
            let mut truth = TruthStore::open_or_init_at(&paths, now_ms).unwrap();
            let EnsureProjectOutcome::Resolved(proj) = truth
                .ensure_project(
                    &ProjectIdentity {
                        cwd: Some("/work/halt".into()),
                        ..ProjectIdentity::default()
                    },
                    now_ms,
                )
                .unwrap()
            else {
                panic!("expected project");
            };
            truth
                .ingest_batch(
                    &IngestBatch {
                        provider: "claude_code".into(),
                        locator: "/synthetic/halt.jsonl".into(),
                        expected_cursor: None,
                        next_cursor: SourceCursor {
                            byte_offset: 64,
                            item: 0,
                        },
                        fingerprint: None,
                        parser_version: 1,
                        author_rule_version: 1,
                        file: None,
                        reread: false,
                        sessions: vec![SessionInput {
                            native_session_id: "nat-halt-1".into(),
                            parent_native_session_id: None,
                            parent_from_t3: false,
                            project_id: Some(proj.project_id.clone()),
                            title: None,
                            cwd: Some("/work/halt".into()),
                            vendor_meta: None,
                            started_at: Some(now_ms - REFLECT_QUIET_MS - 60_000),
                            last_event_at: Some(now_ms - REFLECT_QUIET_MS - 60_000),
                        }],
                        events: vec![NormalizedEvent {
                            provider: "claude_code".into(),
                            native_session_id: "nat-halt-1".into(),
                            native_event_id: Some("ev-h1".into()),
                            dedupe_key: "dk-h1".into(),
                            ordinal: 0,
                            role: TranscriptRole::User,
                            author_kind: AuthorKind::Human,
                            origin_kind: OriginKind::Direct,
                            author_basis: "user_message".into(),
                            text: "Always prefer safe code.".into(),
                            actions: vec![],
                            quoted_spans: vec![],
                            t3_quoted_spans: vec![],
                            vendor_meta: serde_json::Value::Null,
                            occurred_at: Some(now_ms - REFLECT_QUIET_MS - 60_000),
                            parser_version: 1,
                            author_rule_version: 1,
                        }],
                        issues: vec![],
                    },
                    now_ms,
                )
                .unwrap();
            let eid = compute_reflect_engine_id(
                ReflectEngineKind::ClaudeCode,
                "/opt/fake/claude",
                "default",
            );
            truth
                .set_reflect_consent(
                    &ReflectConsentSetRequest {
                        sources: vec![ReflectConsentSource {
                            provider: SourceProvider::ClaudeCode,
                            engine_id: eid,
                            engine_kind: ReflectEngineKind::ClaudeCode,
                            destination: "claude".into(),
                            model: "default".into(),
                        }],
                        project_ids: vec![proj.project_id],
                        include_backlog: true,
                        expected_revision: None,
                    },
                    now_ms,
                )
                .unwrap();
        }

        let calls = Arc::new(AtomicUsize::new(0));
        let calls_f = Arc::clone(&calls);
        let cfg = DaemonConfig::new(paths.clone())
            .with_clock(Arc::new(move || now_ms))
            .with_reflect_engine_factory(Arc::new(move |_, _| {
                Arc::new(CountingEngine(Arc::clone(&calls_f)))
            }));

        let truth = TruthStore::open_or_init_at(&paths, now_ms).unwrap();
        let (writer, writer_thread) = writer::spawn(truth).unwrap();
        writer.halt("simulated_corrupt");

        let (reflect, reflect_thread) = reflect_thread::spawn(&cfg, writer.clone(), None).unwrap();

        let _ = reflect.reload().await;
        let (accepted, _) = reflect.run_now().await;
        assert!(
            !accepted,
            "reflect_run must not accept when writer is halted"
        );
        reflect.wake();
        tokio::time::sleep(Duration::from_millis(120)).await;
        assert_eq!(
            calls.load(Ordering::SeqCst),
            0,
            "reflect worker must make zero model calls while writer is halted"
        );

        tokio::task::spawn_blocking(move || {
            reflect_thread.shut_down();
            writer_thread.shut_down();
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn reflect_pause_sending_guard_blocks_new_sends_while_writer_blocked_and_never_leaks() {
        use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
        use std::sync::mpsc;
        use std::time::{Duration, Instant};

        use siltbed_core::api::human::{
            HumanAccessSetRequest, HumanArchiveRequest, HumanPurgePlanRequest, HumanPurgeRequest,
        };
        use siltbed_core::api::memory::RememberOutcome;
        use siltbed_core::api::purge::{PurgePlanOutcome, PurgeTarget};
        use siltbed_core::api::rpc::EmptyRequest;
        use siltbed_core::ingest::{NormalizedEvent, SourceCursor};
        use siltbed_core::model::{
            AgentAccessMode, AuthorKind, Category, Lifecycle, OriginKind, Scope, SourceProvider,
            Stance, TranscriptRole,
        };
        use siltbed_core::reflect::{
            REFLECT_QUIET_MS, ReflectConsentSetRequest, ReflectConsentSource, ReflectEngineKind,
            compute_reflect_engine_id,
        };
        use siltbed_core::trust::WriteActor;
        use siltbed_reflect::ReflectEngine;
        use siltbed_reflect::error::ReflectError;
        use siltbed_store::{
            EnsureProjectOutcome, IngestBatch, ProjectIdentity, RememberRequest, SessionInput,
        };

        struct CountingEngine(Arc<AtomicUsize>);
        impl ReflectEngine for CountingEngine {
            fn complete_with_cancel(
                &self,
                _prompt: &str,
                _schema: &serde_json::Value,
                _deadline: Instant,
                _cancel: &Arc<AtomicBool>,
            ) -> Result<String, ReflectError> {
                self.0.fetch_add(1, Ordering::SeqCst);
                Ok(r#"{"items":[]}"#.to_owned())
            }
        }

        let (_tmp, paths) = short_temp_paths();
        let t0: i64 = 1_760_000_000_000;
        let clock = Arc::new(AtomicI64::new(t0));
        let clock_fn: crate::clock::Clock = {
            let c = Arc::clone(&clock);
            Arc::new(move || c.load(Ordering::SeqCst))
        };

        fs::create_dir_all(paths.root()).unwrap();
        fs::write(
            paths.config_file(),
            "version = 1\n[reflect]\nclaude_code = \"claude\"\n[reflect.engines.claude]\nkind = \"claude-code\"\nprogram = \"/opt/fake/claude\"\n",
        )
        .unwrap();

        let (proj_id, mem_a, mem_b) = {
            let mut truth = TruthStore::open_or_init_at(&paths, t0).unwrap();
            let EnsureProjectOutcome::Resolved(proj) = truth
                .ensure_project(
                    &ProjectIdentity {
                        cwd: Some("/work/guard".into()),
                        ..ProjectIdentity::default()
                    },
                    t0,
                )
                .unwrap()
            else {
                panic!("expected project");
            };
            // Seed 3 sessions that become quiet at staggered times:
            // s1 quiet at t0 + 10m; s2 quiet at t0 + 3h; s3 quiet at t0 + 6h; s4 quiet at t0 + 9h.
            for (idx, offset_ms) in [
                (1, -REFLECT_QUIET_MS + 10 * 60_000),
                (2, -REFLECT_QUIET_MS + 3 * 3_600_000),
                (3, -REFLECT_QUIET_MS + 6 * 3_600_000),
                (4, -REFLECT_QUIET_MS + 9 * 3_600_000),
            ] {
                let ts = t0 + offset_ms;
                truth
                    .ingest_batch(
                        &IngestBatch {
                            provider: "claude_code".into(),
                            locator: format!("/synthetic/guard-{idx}.jsonl"),
                            expected_cursor: None,
                            next_cursor: SourceCursor {
                                byte_offset: 64,
                                item: 0,
                            },
                            fingerprint: None,
                            parser_version: 1,
                            author_rule_version: 1,
                            file: None,
                            reread: false,
                            sessions: vec![SessionInput {
                                native_session_id: format!("nat-guard-{idx}"),
                                parent_native_session_id: None,
                                parent_from_t3: false,
                                project_id: Some(proj.project_id.clone()),
                                title: None,
                                cwd: Some("/work/guard".into()),
                                vendor_meta: None,
                                started_at: Some(ts),
                                last_event_at: Some(ts),
                            }],
                            events: vec![NormalizedEvent {
                                provider: "claude_code".into(),
                                native_session_id: format!("nat-guard-{idx}"),
                                native_event_id: Some(format!("ev-g{idx}")),
                                dedupe_key: format!("dk-g{idx}"),
                                ordinal: 0,
                                role: TranscriptRole::User,
                                author_kind: AuthorKind::Human,
                                origin_kind: OriginKind::Direct,
                                author_basis: "user_message".into(),
                                text: format!("Guard test message {idx}."),
                                actions: vec![],
                                quoted_spans: vec![],
                                t3_quoted_spans: vec![],
                                vendor_meta: serde_json::Value::Null,
                                occurred_at: Some(ts),
                                parser_version: 1,
                                author_rule_version: 1,
                            }],
                            issues: vec![],
                        },
                        t0,
                    )
                    .unwrap();
            }
            let make_mem = |truth: &mut TruthStore, title: &str| {
                let RememberOutcome::Written { state, .. } = truth
                    .remember(
                        &RememberRequest {
                            actor: WriteActor::Human,
                            provider: None,
                            native_session_id: None,
                            scope: Scope::Global,
                            project_id: None,
                            origin_project_id: None,
                            lifecycle: Lifecycle::Durable,
                            topic_key: None,
                            memory_id: None,
                            expected_version: None,
                            supersedes_memory_id: None,
                            supersede_decision: None,
                            category: Category::Fact,
                            stance: Stance::Affirmed,
                            title: title.into(),
                            body: "Memory body for guard test.".into(),
                            reason: "test".into(),
                            quote: None,
                            unverified_quote: None,
                            git_branch: None,
                            refs: Vec::new(),
                            confidence: 1.0,
                            valid_from: None,
                            valid_to: None,
                            expires_at: None,
                            idempotency_key: None,
                            allow_global_policy_override: false,
                        },
                        t0,
                    )
                    .unwrap()
                else {
                    panic!("expected written memory");
                };
                state.memory_id
            };
            let m1 = make_mem(&mut truth, "Guard mem 1");
            let m2 = make_mem(&mut truth, "Guard mem 2");
            let eid = compute_reflect_engine_id(
                ReflectEngineKind::ClaudeCode,
                "/opt/fake/claude",
                "default",
            );
            truth
                .set_reflect_consent(
                    &ReflectConsentSetRequest {
                        sources: vec![ReflectConsentSource {
                            provider: SourceProvider::ClaudeCode,
                            engine_id: eid,
                            engine_kind: ReflectEngineKind::ClaudeCode,
                            destination: "claude".into(),
                            model: "default".into(),
                        }],
                        project_ids: vec![proj.project_id.clone()],
                        include_backlog: true,
                        expected_revision: None,
                    },
                    t0,
                )
                .unwrap();
            (proj.project_id, m1, m2)
        };

        let calls = Arc::new(AtomicUsize::new(0));
        let calls_f = Arc::clone(&calls);
        let config = DaemonConfig::new(paths.clone())
            .with_clock(Arc::clone(&clock_fn))
            .with_reflect_engine_factory(Arc::new(move |_, _| {
                Arc::new(CountingEngine(Arc::clone(&calls_f)))
            }));
        let bound = BoundDaemon::bind_with_config(config).unwrap();
        let (writer, writer_thread) = writer::spawn(bound.truth).unwrap();
        let readers = ReaderPool::new(bound.config.paths.clone(), bound.identity.clone());
        let (index, index_thread) = index_thread::spawn(
            bound.config.paths.clone(),
            bound.identity.clone(),
            readers.clone(),
            &writer,
            bound.config.index_retry_initial,
            bound.config.index_retry_max,
        )
        .unwrap();
        let (vectors, vector_thread) =
            vector_thread::spawn(&bound.config, bound.identity.clone(), &writer).unwrap();
        let maintenance = Maintenance::new(
            &bound.config,
            writer.clone(),
            index.clone(),
            vectors.clone(),
            readers.clone(),
        );
        let (reflect, reflect_thread) =
            reflect_thread::spawn(&bound.config, writer.clone(), Some(readers.clone())).unwrap();
        let (collector, collector_thread) = crate::collect::spawn(
            CollectorConfig {
                paths: bound.config.paths.clone(),
                home: bound.config.home.clone(),
                homes: bound.config.homes.clone(),
                clock: Arc::clone(&bound.config.clock),
            },
            writer.clone(),
        )
        .unwrap();
        let shutdown_notify = Arc::new(Notify::new());
        let state = AppState {
            paths: bound.config.paths.clone(),
            home: bound.config.home.clone(),
            homes: bound.config.homes.clone(),
            clock: Arc::clone(&bound.config.clock),
            pid: std::process::id(),
            sqlite_version: Arc::clone(&bound.sqlite_version),
            store_schema_version: bound.store_schema_version,
            writer: writer.clone(),
            index: index.clone(),
            vectors: vectors.clone(),
            reflect: reflect.clone(),
            readers,
            maintenance: maintenance.clone(),
            collector,
            access_policy: Arc::new(AccessPolicyCell::new(bound.initial_access_policy)),
            last_api_write_seq: Arc::new(AtomicI64::new(0)),
            shutting_down: Arc::new(AtomicBool::new(false)),
            shutdown_notify: Arc::clone(&shutdown_notify),
            test_gate: Arc::new(crate::state::InFlightTestGate::default()),
        };

        // --- Part 1: Block writer, start `handle_reflect_consent_revoke`, advance clock so s1 is
        // quiet, wake worker -> 0 calls while blocked AND 0 calls after writer unblocks! ---
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let blocker = writer.enqueue(Priority::High, move |_| {
            let _ = entered_tx.send(());
            let _ = release_rx.recv();
            Ok(())
        });
        tokio::task::spawn_blocking(move || entered_rx.recv().unwrap())
            .await
            .unwrap();

        let revoke_task = tokio::spawn(crate::routes::human::handle_reflect_consent_revoke(
            axum::extract::State(state.clone()),
            crate::error::StrictJson(EmptyRequest {}),
        ));
        tokio::time::sleep(Duration::from_millis(40)).await;

        // Advance clock so s1 is quiet and wake worker while revoke is STILL waiting on writer!
        clock.store(t0 + 20 * 60_000, Ordering::SeqCst);
        reflect.wake();
        tokio::time::sleep(Duration::from_millis(120)).await;
        assert_eq!(
            calls.load(Ordering::SeqCst),
            0,
            "must NOT start any reflect call while revoke is queued on writer"
        );

        let _ = release_tx.send(());
        let _ = blocker.await;
        let _ = revoke_task.await.unwrap().unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(
            calls.load(Ordering::SeqCst),
            0,
            "must still have 0 calls after revoke commits"
        );

        // --- Part 2: Re-grant consent (s1 already quiet -> reflect s1 -> calls == 1), then block
        // writer, invoke `handle_archive(mem_a)` and DROP the handler future (client disconnect!).
        // Advance clock so s2 is quiet: 0 new calls while writer blocked; once writer unblocks,
        // guard drops cleanly (no leak!) and s2 IS reflected (calls == 2)! ---
        let eid =
            compute_reflect_engine_id(ReflectEngineKind::ClaudeCode, "/opt/fake/claude", "default");
        let eid_for_set = eid.clone();
        let pid_for_set = proj_id.clone();
        writer
            .run(Priority::High, move |truth| {
                truth
                    .set_reflect_consent(
                        &ReflectConsentSetRequest {
                            sources: vec![ReflectConsentSource {
                                provider: SourceProvider::ClaudeCode,
                                engine_id: eid_for_set,
                                engine_kind: ReflectEngineKind::ClaudeCode,
                                destination: "claude".into(),
                                model: "default".into(),
                            }],
                            project_ids: vec![pid_for_set],
                            include_backlog: true,
                            expected_revision: None,
                        },
                        t0 + 20 * 60_000,
                    )
                    .unwrap();
                Ok(())
            })
            .await
            .unwrap();
        reflect.notify_consent_updated();
        let deadline = Instant::now() + Duration::from_secs(5);
        while calls.load(Ordering::SeqCst) < 1 {
            assert!(Instant::now() < deadline, "s1 did not reflect");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        let (entered2_tx, entered2_rx) = mpsc::channel();
        let (release2_tx, release2_rx) = mpsc::channel::<()>();
        let blocker2 = writer.enqueue(Priority::High, move |_| {
            let _ = entered2_tx.send(());
            let _ = release2_rx.recv();
            Ok(())
        });
        tokio::task::spawn_blocking(move || entered2_rx.recv().unwrap())
            .await
            .unwrap();

        let disconnected_archive = crate::routes::human::handle_archive(
            axum::extract::State(state.clone()),
            crate::error::StrictJson(HumanArchiveRequest {
                memory_id: mem_a,
                expected_version: None,
                reason: "client disconnects mid-queue".into(),
                expected_state: None,
            }),
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(40), disconnected_archive)
                .await
                .is_err(),
            "archive must block on writer and be dropped on disconnect"
        );

        // Advance clock so s2 becomes quiet while disconnected archive is still queued in writer!
        clock.store(t0 + 4 * 3_600_000, Ordering::SeqCst);
        reflect.wake();
        tokio::time::sleep(Duration::from_millis(120)).await;
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "must NOT start s2 while queued archive holds pause guard"
        );

        // Unblock writer -> archive finishes and releases guard -> s2 MUST proceed (no leak)!
        let _ = release2_tx.send(());
        let _ = blocker2.await;
        let deadline = Instant::now() + Duration::from_secs(5);
        while calls.load(Ordering::SeqCst) < 2 {
            assert!(
                Instant::now() < deadline,
                "pause guard leaked after client disconnect; s2 never reflected"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        // --- Part 3: Purge waiting on `maintenance.lock()` blocks s3, then releases cleanly! ---
        let plan_resp = crate::routes::human::handle_purge_plan(
            axum::extract::State(state.clone()),
            crate::error::StrictJson(HumanPurgePlanRequest {
                target: PurgeTarget::Memory(mem_b.clone()),
            }),
        )
        .await
        .unwrap()
        .0;
        let PurgePlanOutcome::Planned(plan) = plan_resp.outcome else {
            panic!("expected purge plan");
        };
        let maint_guard = maintenance.lock().await;
        let disconnected_purge = crate::routes::human::handle_purge(
            axum::extract::State(state.clone()),
            crate::error::StrictJson(HumanPurgeRequest {
                target: PurgeTarget::Memory(mem_b),
                plan_token: plan.plan_token,
            }),
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(40), disconnected_purge)
                .await
                .is_err(),
            "purge must wait on maintenance lock"
        );
        clock.store(t0 + 7 * 3_600_000, Ordering::SeqCst);
        reflect.wake();
        tokio::time::sleep(Duration::from_millis(120)).await;
        assert_eq!(
            calls.load(Ordering::SeqCst),
            2,
            "must NOT start s3 while purge waits on maintenance lock"
        );
        drop(maint_guard);
        let deadline = Instant::now() + Duration::from_secs(5);
        while calls.load(Ordering::SeqCst) < 3 {
            assert!(
                Instant::now() < deadline,
                "pause guard leaked after purge; s3 never reflected"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        // --- Part 4: `access_set(HumanOnly)` while writer blocked prevents s4 both during & after! ---
        let (entered4_tx, entered4_rx) = mpsc::channel();
        let (release4_tx, release4_rx) = mpsc::channel::<()>();
        let blocker4 = writer.enqueue(Priority::High, move |_| {
            let _ = entered4_tx.send(());
            let _ = release4_rx.recv();
            Ok(())
        });
        tokio::task::spawn_blocking(move || entered4_rx.recv().unwrap())
            .await
            .unwrap();

        let access_task = tokio::spawn(crate::routes::human::handle_access_set(
            axum::extract::State(state.clone()),
            crate::error::StrictJson(HumanAccessSetRequest {
                agent_mode: Some(AgentAccessMode::HumanOnly),
                require_terminal: None,
            }),
        ));
        tokio::time::sleep(Duration::from_millis(40)).await;
        clock.store(t0 + 10 * 3_600_000, Ordering::SeqCst);
        reflect.wake();
        tokio::time::sleep(Duration::from_millis(120)).await;
        assert_eq!(
            calls.load(Ordering::SeqCst),
            3,
            "must NOT start s4 while human_only switch is queued on writer"
        );
        let _ = release4_tx.send(());
        let _ = blocker4.await;
        let _ = access_task.await.unwrap().unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(
            calls.load(Ordering::SeqCst),
            3,
            "must still have 0 new calls after human_only commits"
        );

        drop(bound.guard);
        tokio::task::spawn_blocking(move || {
            collector_thread.shut_down();
            reflect_thread.shut_down();
            writer_thread.shut_down();
            vector_thread.shut_down();
            index_thread.shut_down();
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn reflect_session_left_behind_cancels_in_flight_is_sticky_and_retries_from_sample() {
        use std::os::unix::fs::PermissionsExt;
        use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
        use std::sync::{Mutex, mpsc};
        use std::time::{Duration, Instant};

        use siltbed_core::ingest::{NormalizedEvent, SourceCursor};
        use siltbed_core::model::{AuthorKind, OriginKind, SourceProvider, TranscriptRole};
        use siltbed_core::reflect::{
            REFLECT_QUIET_MS, ReflectConsentSetRequest, ReflectConsentSource, ReflectEngineKind,
            compute_reflect_engine_id,
        };
        use siltbed_reflect::ReflectEngine;
        use siltbed_reflect::error::ReflectError;
        use siltbed_store::{EnsureProjectOutcome, IngestBatch, ProjectIdentity, SessionInput};

        struct StickyEngine {
            call_n: Arc<AtomicUsize>,
            kinds: Arc<Mutex<Vec<&'static str>>>,
            entered: Arc<Mutex<Option<mpsc::Sender<()>>>>,
            release: Arc<Mutex<Option<mpsc::Receiver<()>>>>,
            observed_cancel: Arc<AtomicBool>,
        }
        impl ReflectEngine for StickyEngine {
            fn complete_with_cancel(
                &self,
                prompt: &str,
                _schema: &serde_json::Value,
                _deadline: Instant,
                cancel: &Arc<AtomicBool>,
            ) -> Result<String, ReflectError> {
                let n = self.call_n.fetch_add(1, Ordering::SeqCst);
                let is_sample = prompt.contains("每次提交前都先跑 cargo fmt");
                self.kinds
                    .lock()
                    .unwrap()
                    .push(if is_sample { "SAMPLE" } else { "REAL" });
                if n == 1 {
                    // First real call: block so `notify_session_left_behind` fires mid-flight!
                    if let Some(tx) = self.entered.lock().unwrap().take() {
                        let _ = tx.send(());
                    }
                    if let Some(rx) = self.release.lock().unwrap().take() {
                        let _ = rx.recv_timeout(Duration::from_secs(5));
                    }
                    if cancel.load(Ordering::SeqCst) {
                        self.observed_cancel.store(true, Ordering::SeqCst);
                    }
                    // Even if a stale call returned `Ok`, it MUST NOT clear `session_left_behind`!
                }
                Ok(r#"{"items":[]}"#.to_owned())
            }
        }

        let (tmp, paths) = short_temp_paths();
        let fake_prog = tmp.path().join("fake-claude-sticky");
        fs::write(&fake_prog, "#!/bin/sh\necho ok\n").unwrap();
        fs::set_permissions(&fake_prog, fs::Permissions::from_mode(0o700)).unwrap();

        let t0: i64 = 1_760_000_000_000;
        let clock = Arc::new(AtomicI64::new(t0));
        let clock_fn: crate::clock::Clock = {
            let c = Arc::clone(&clock);
            Arc::new(move || c.load(Ordering::SeqCst))
        };

        fs::create_dir_all(paths.root()).unwrap();
        fs::write(
            paths.config_file(),
            format!(
                "version = 1\n[reflect]\nclaude_code = \"claude\"\n[reflect.engines.claude]\nkind = \"claude-code\"\nprogram = \"{}\"\n",
                fake_prog.display()
            ),
        )
        .unwrap();

        {
            let mut truth = TruthStore::open_or_init_at(&paths, t0).unwrap();
            let EnsureProjectOutcome::Resolved(proj) = truth
                .ensure_project(
                    &ProjectIdentity {
                        cwd: Some("/work/sticky".into()),
                        ..ProjectIdentity::default()
                    },
                    t0,
                )
                .unwrap()
            else {
                panic!("expected project");
            };
            truth
                .ingest_batch(
                    &IngestBatch {
                        provider: "claude_code".into(),
                        locator: "/synthetic/sticky.jsonl".into(),
                        expected_cursor: None,
                        next_cursor: SourceCursor {
                            byte_offset: 64,
                            item: 0,
                        },
                        fingerprint: None,
                        parser_version: 1,
                        author_rule_version: 1,
                        file: None,
                        reread: false,
                        sessions: vec![SessionInput {
                            native_session_id: "nat-sticky".into(),
                            parent_native_session_id: None,
                            parent_from_t3: false,
                            project_id: Some(proj.project_id.clone()),
                            title: None,
                            cwd: Some("/work/sticky".into()),
                            vendor_meta: None,
                            started_at: Some(t0 - REFLECT_QUIET_MS - 60_000),
                            last_event_at: Some(t0 - REFLECT_QUIET_MS - 60_000),
                        }],
                        events: vec![NormalizedEvent {
                            provider: "claude_code".into(),
                            native_session_id: "nat-sticky".into(),
                            native_event_id: Some("ev-st1".into()),
                            dedupe_key: "dk-st1".into(),
                            ordinal: 0,
                            role: TranscriptRole::User,
                            author_kind: AuthorKind::Human,
                            origin_kind: OriginKind::Direct,
                            author_basis: "user_message".into(),
                            text: "STICKY_REAL_MESSAGE always verify.".into(),
                            actions: vec![],
                            quoted_spans: vec![],
                            t3_quoted_spans: vec![],
                            vendor_meta: serde_json::Value::Null,
                            occurred_at: Some(t0 - REFLECT_QUIET_MS - 60_000),
                            parser_version: 1,
                            author_rule_version: 1,
                        }],
                        issues: vec![],
                    },
                    t0,
                )
                .unwrap();
            let eid = compute_reflect_engine_id(
                ReflectEngineKind::ClaudeCode,
                &fake_prog.display().to_string(),
                "default",
            );
            truth
                .set_reflect_consent(
                    &ReflectConsentSetRequest {
                        sources: vec![ReflectConsentSource {
                            provider: SourceProvider::ClaudeCode,
                            engine_id: eid,
                            engine_kind: ReflectEngineKind::ClaudeCode,
                            destination: "claude".into(),
                            model: "default".into(),
                        }],
                        project_ids: vec![proj.project_id],
                        include_backlog: true,
                        expected_revision: None,
                    },
                    t0,
                )
                .unwrap();
        }

        let (real_entered_tx, real_entered_rx) = mpsc::channel::<()>();
        let (real_release_tx, real_release_rx) = mpsc::channel::<()>();
        let observed_cancel = Arc::new(AtomicBool::new(false));
        let kinds = Arc::new(Mutex::new(Vec::<&'static str>::new()));
        let call_n = Arc::new(AtomicUsize::new(0));

        let entered_slot = Arc::new(Mutex::new(Some(real_entered_tx)));
        let release_slot = Arc::new(Mutex::new(Some(real_release_rx)));
        let cfg = DaemonConfig::new(paths.clone())
            .with_clock(Arc::clone(&clock_fn))
            .with_reflect_engine_factory({
                let call_n = Arc::clone(&call_n);
                let kinds = Arc::clone(&kinds);
                let entered = Arc::clone(&entered_slot);
                let release = Arc::clone(&release_slot);
                let observed_cancel = Arc::clone(&observed_cancel);
                Arc::new(move |_, _| {
                    Arc::new(StickyEngine {
                        call_n: Arc::clone(&call_n),
                        kinds: Arc::clone(&kinds),
                        entered: Arc::clone(&entered),
                        release: Arc::clone(&release),
                        observed_cancel: Arc::clone(&observed_cancel),
                    })
                })
            })
            .with_reflect_probe_local_agents(true);

        let truth = TruthStore::open_or_init_at(&paths, t0).unwrap();
        let (writer, writer_thread) = writer::spawn(truth).unwrap();
        let (reflect, reflect_thread) = reflect_thread::spawn(&cfg, writer.clone(), None).unwrap();

        // Wait until sample passed and REAL call #1 is in flight.
        tokio::task::spawn_blocking(move || {
            real_entered_rx
                .recv_timeout(Duration::from_secs(5))
                .unwrap();
        })
        .await
        .unwrap();

        // Fire `notify_session_left_behind` mid-flight -> MUST set cancel flag AND keep pause sticky!
        reflect.notify_session_left_behind(ReflectEngineKind::ClaudeCode);
        let _ = real_release_tx.send(());

        let deadline = Instant::now() + Duration::from_secs(5);
        while !observed_cancel.load(Ordering::SeqCst) {
            assert!(
                Instant::now() < deadline,
                "notify_session_left_behind must cancel in-flight call"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;

        let st = reflect.status();
        assert_eq!(
            st.sources[0].pause_reason.as_deref(),
            Some("session_left_behind"),
            "session_left_behind pause must remain sticky after in-flight call finishes"
        );
        assert_eq!(kinds.lock().unwrap().as_slice(), &["SAMPLE", "REAL"]);

        // Advance clock past backoff expiry (10m) and wake -> retry MUST start from SAMPLE again!
        clock.fetch_add(11 * 60_000, Ordering::SeqCst);
        reflect.wake();
        let deadline = Instant::now() + Duration::from_secs(5);
        while reflect.status().reflected_today < 1 {
            assert!(
                Instant::now() < deadline,
                "expected session to reflect after pause expiry + fresh sample"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(
            kinds.lock().unwrap().as_slice(),
            &["SAMPLE", "REAL", "SAMPLE", "REAL"],
            "retry after session_left_behind expiry must start from sample probe again"
        );

        tokio::task::spawn_blocking(move || {
            reflect_thread.shut_down();
            writer_thread.shut_down();
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn reflect_session_check_incomplete_pauses_ordinarily_without_sticky_reset() {
        use std::os::unix::fs::PermissionsExt;
        use std::sync::Mutex;
        use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};
        use std::time::{Duration, Instant};

        use siltbed_core::ingest::{NormalizedEvent, SourceCursor};
        use siltbed_core::model::{AuthorKind, OriginKind, SourceProvider, TranscriptRole};
        use siltbed_core::reflect::{
            REFLECT_QUIET_MS, ReflectConsentSetRequest, ReflectConsentSource, ReflectEngineKind,
            compute_reflect_engine_id,
        };
        use siltbed_reflect::ReflectEngine;
        use siltbed_reflect::error::ReflectError;
        use siltbed_store::{EnsureProjectOutcome, IngestBatch, ProjectIdentity, SessionInput};

        struct IncompleteOnceEngine {
            call_n: Arc<AtomicUsize>,
            kinds: Arc<Mutex<Vec<&'static str>>>,
        }
        impl ReflectEngine for IncompleteOnceEngine {
            fn complete_with_cancel(
                &self,
                prompt: &str,
                _schema: &serde_json::Value,
                _deadline: Instant,
                _cancel: &Arc<AtomicBool>,
            ) -> Result<String, ReflectError> {
                let is_sample = prompt.contains("每次提交前都先跑 cargo fmt");
                self.kinds
                    .lock()
                    .unwrap()
                    .push(if is_sample { "SAMPLE" } else { "REAL" });
                let n = self.call_n.fetch_add(1, Ordering::SeqCst);
                if !is_sample && n == 1 {
                    return Err(ReflectError::SessionCheckIncomplete);
                }
                Ok(r#"{"items":[]}"#.to_owned())
            }
        }

        let dir = tempfile::Builder::new()
            .prefix("sbr1inc")
            .tempdir_in("/tmp")
            .unwrap();
        let paths = SiltbedPaths::from_root(dir.path().join("s"));
        std::fs::create_dir_all(paths.root()).unwrap();

        let prog = dir.path().join("fake-claude-inc");
        std::fs::write(&prog, "#!/bin/sh\necho ok\n").unwrap();
        std::fs::set_permissions(&prog, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::write(
            paths.config_file(),
            format!(
                "version = 1\n[reflect]\nclaude_code = \"claude\"\n[reflect.engines.claude]\nkind = \"claude-code\"\nprogram = \"{}\"\n",
                prog.display()
            ),
        )
        .unwrap();

        let t0: i64 = 1_760_000_000_000;
        let clock = Arc::new(AtomicI64::new(t0));
        let clock_fn: Arc<dyn Fn() -> i64 + Send + Sync> = {
            let c = Arc::clone(&clock);
            Arc::new(move || c.load(Ordering::SeqCst))
        };

        {
            let mut truth = TruthStore::open_or_init_at(&paths, t0).unwrap();
            let EnsureProjectOutcome::Resolved(resolved) = truth
                .ensure_project(
                    &ProjectIdentity {
                        cwd: Some("/work/inc".into()),
                        ..ProjectIdentity::default()
                    },
                    t0,
                )
                .unwrap()
            else {
                panic!("expected resolved project");
            };
            let batch = IngestBatch {
                provider: "claude_code".into(),
                locator: "/synthetic/inc.jsonl".into(),
                expected_cursor: None,
                next_cursor: SourceCursor {
                    byte_offset: 64,
                    item: 0,
                },
                fingerprint: None,
                parser_version: 1,
                author_rule_version: 1,
                file: None,
                reread: false,
                sessions: vec![SessionInput {
                    native_session_id: "nat-inc".into(),
                    parent_native_session_id: None,
                    parent_from_t3: false,
                    project_id: Some(resolved.project_id.clone()),
                    title: None,
                    cwd: Some("/work/inc".into()),
                    vendor_meta: None,
                    started_at: Some(t0 - REFLECT_QUIET_MS - 60_000),
                    last_event_at: Some(t0 - REFLECT_QUIET_MS - 60_000),
                }],
                events: vec![NormalizedEvent {
                    provider: "claude_code".into(),
                    native_session_id: "nat-inc".into(),
                    native_event_id: Some("e-inc".into()),
                    dedupe_key: "dk-inc".into(),
                    ordinal: 0,
                    role: TranscriptRole::User,
                    author_kind: AuthorKind::Human,
                    origin_kind: OriginKind::Direct,
                    author_basis: "user_message".into(),
                    text: "Check incomplete pause semantics.".into(),
                    actions: vec![],
                    quoted_spans: vec![],
                    t3_quoted_spans: vec![],
                    vendor_meta: serde_json::Value::Null,
                    occurred_at: Some(t0 - REFLECT_QUIET_MS - 60_000),
                    parser_version: 1,
                    author_rule_version: 1,
                }],
                issues: vec![],
            };
            truth.ingest_batch(&batch, t0).unwrap();
            let eid = compute_reflect_engine_id(
                ReflectEngineKind::ClaudeCode,
                &prog.display().to_string(),
                "default",
            );
            truth
                .set_reflect_consent(
                    &ReflectConsentSetRequest {
                        sources: vec![ReflectConsentSource {
                            provider: SourceProvider::ClaudeCode,
                            engine_id: eid,
                            engine_kind: ReflectEngineKind::ClaudeCode,
                            destination: "claude".into(),
                            model: "default".into(),
                        }],
                        project_ids: vec![resolved.project_id],
                        include_backlog: true,
                        expected_revision: None,
                    },
                    t0,
                )
                .unwrap();
        }

        let kinds = Arc::new(Mutex::new(Vec::<&'static str>::new()));
        let call_n = Arc::new(AtomicUsize::new(0));

        let cfg = DaemonConfig::new(paths.clone())
            .with_clock(Arc::clone(&clock_fn))
            .with_reflect_engine_factory({
                let call_n = Arc::clone(&call_n);
                let kinds = Arc::clone(&kinds);
                Arc::new(move |_, _| {
                    Arc::new(IncompleteOnceEngine {
                        call_n: Arc::clone(&call_n),
                        kinds: Arc::clone(&kinds),
                    })
                })
            })
            .with_reflect_probe_local_agents(true);

        let truth = TruthStore::open_or_init_at(&paths, t0).unwrap();
        let (writer, writer_thread) = writer::spawn(truth).unwrap();
        let (reflect, reflect_thread) = reflect_thread::spawn(&cfg, writer.clone(), None).unwrap();

        let deadline = Instant::now() + Duration::from_secs(5);
        while reflect
            .status()
            .sources
            .first()
            .and_then(|s| s.pause_reason.as_deref())
            != Some("session_check_incomplete")
        {
            assert!(
                Instant::now() < deadline,
                "expected ordinary pause with session_check_incomplete, got {:?}",
                reflect.status()
            );
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        assert_eq!(kinds.lock().unwrap().as_slice(), &["SAMPLE", "REAL"]);

        // Advance past ordinary 10m pause expiry -> retries directly WITHOUT forced sample reset!
        clock.fetch_add(11 * 60_000, Ordering::SeqCst);
        reflect.wake();
        let deadline = Instant::now() + Duration::from_secs(5);
        while reflect.status().reflected_today < 1 {
            assert!(
                Instant::now() < deadline,
                "expected retry after pause expiry"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(
            kinds.lock().unwrap().as_slice(),
            &["SAMPLE", "REAL", "REAL"],
            "session_check_incomplete is an ordinary (non-sticky) pause and does not force re-probe"
        );
        assert!(reflect.status().sources[0].pause_reason.is_none());

        tokio::task::spawn_blocking(move || {
            reflect_thread.shut_down();
            writer_thread.shut_down();
        })
        .await
        .unwrap();
    }
}
