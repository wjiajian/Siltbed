//! Single-writer `memoryd` daemon for Siltbed.
//!
//! Enforces:
//! - `0700` directory and `0600` socket/lock/database permissions with owner UID check.
//! - OS-level `flock` single-instance lock prior to unlinking stale sockets or opening DBs.
//! - `peer_cred` UID verification on every accepted Unix Domain Socket connection.
//! - Rejection of browser `Origin` headers.
//! - Exclusive `/v1/*` RPC surface (MCP terminates in `siltbed-mcp`, not here).

use std::fs::{self, File, OpenOptions};
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use siltbed_api::{HelloResponse, RPC_VERSION};
use siltbed_core::paths::{PathError, SiltbedPaths};
use siltbed_store::{
    IndexStore, STORE_SCHEMA_VERSION, StoreError, TruthStore, assert_sqlite_version,
};
use thiserror::Error;
use tracing::{info, warn};

#[derive(Debug, Error)]
pub enum DaemonError {
    #[error(transparent)]
    Path(#[from] PathError),
    #[error(transparent)]
    Store(#[from] StoreError),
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

#[derive(Clone)]
struct AppState {
    sqlite_version: Arc<String>,
    store_schema_version: u32,
    pid: u32,
}

/// Guard holding the OS exclusive lock and cleaning up the socket file on drop.
pub struct DaemonGuard {
    _lock_file: File,
    socket_path: PathBuf,
}

impl Drop for DaemonGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.socket_path);
    }
}

/// Prepare directories, acquire single-instance `flock`, open `store.db` + `index.db`,
/// and bind the UDS listener ready to serve `/v1/*`.
#[cfg(unix)]
pub struct BoundDaemon {
    listener: PeerCredUnixListener,
    router: Router,
    guard: DaemonGuard,
}

#[cfg(unix)]
impl BoundDaemon {
    pub fn bind(paths: &SiltbedPaths) -> Result<Self, DaemonError> {
        use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};

        let socket_path = paths.validated_daemon_socket()?;
        let sqlite_version = assert_sqlite_version()?;

        ensure_private_dir(paths.root())?;
        ensure_private_dir(&paths.run_dir())?;

        // Acquire exclusive OS lock BEFORE touching any stale socket or SQLite file.
        let lock_path = paths.daemon_lock();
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

        // Only the lock holder may remove a stale socket and open/migrate SQLite.
        if socket_path.exists() {
            fs::remove_file(&socket_path)?;
        }

        let store = TruthStore::open(&paths.store_db())?;
        let store_id = store.store_id()?;
        let store_epoch = store.store_epoch()?;
        let store_schema_version = store.schema_version()?;
        let (_index, _index_outcome) = IndexStore::open(&paths.index_db(), &store_id, store_epoch)?;

        set_file_mode_0600_if_exists(&paths.store_db())?;
        set_file_mode_0600_if_exists(&paths.index_db())?;

        let raw_listener = tokio::net::UnixListener::bind(&socket_path)?;
        fs::set_permissions(&socket_path, fs::Permissions::from_mode(0o600))?;

        let expected_uid = fs::metadata(&lock_path)?.uid();
        let listener = PeerCredUnixListener {
            inner: raw_listener,
            expected_uid,
        };

        let state = AppState {
            sqlite_version: Arc::new(sqlite_version),
            store_schema_version,
            pid: std::process::id(),
        };

        let router = Router::new()
            .route("/v1/hello", get(handle_hello))
            .layer(middleware::from_fn(reject_browser_origin))
            .with_state(state);

        let guard = DaemonGuard {
            _lock_file: lock_file,
            socket_path,
        };

        Ok(Self {
            listener,
            router,
            guard,
        })
    }

    pub fn socket_path(&self) -> &Path {
        &self.guard.socket_path
    }

    pub async fn serve_until<F>(self, shutdown: F) -> Result<(), DaemonError>
    where
        F: Future<Output = ()> + Send + 'static,
    {
        info!(socket = %self.guard.socket_path.display(), "memoryd listening on UDS");
        let _guard = self.guard;
        axum::serve(self.listener, self.router)
            .with_graceful_shutdown(shutdown)
            .await?;
        info!("memoryd stopped cleanly");
        Ok(())
    }
}

#[cfg(not(unix))]
pub struct BoundDaemon;

#[cfg(not(unix))]
impl BoundDaemon {
    pub fn bind(_paths: &SiltbedPaths) -> Result<Self, DaemonError> {
        Err(DaemonError::UnsupportedPlatform)
    }

    pub async fn serve_until<F>(self, _shutdown: F) -> Result<(), DaemonError>
    where
        F: Future<Output = ()> + Send + 'static,
    {
        Err(DaemonError::UnsupportedPlatform)
    }
}

/// Convenience entry point for `silt daemon` running until `SIGINT` or `SIGTERM`.
pub async fn run_until_signal(paths: &SiltbedPaths) -> Result<(), DaemonError> {
    let daemon = BoundDaemon::bind(paths)?;
    daemon.serve_until(shutdown_signal()).await
}

async fn handle_hello(State(state): State<AppState>) -> Json<HelloResponse> {
    Json(HelloResponse {
        service: "siltbed-memoryd".to_string(),
        version: env!("CARGO_PKG_VERSION").to_string(),
        rpc_version: RPC_VERSION,
        store_schema_version: state.store_schema_version.max(STORE_SCHEMA_VERSION),
        sqlite_version: (*state.sqlite_version).clone(),
        pid: state.pid,
    })
}

async fn reject_browser_origin(
    headers: HeaderMap,
    req: axum::extract::Request,
    next: Next,
) -> Response {
    if headers.contains_key(http::header::ORIGIN) {
        return (
            StatusCode::FORBIDDEN,
            "browser Origin header is forbidden on local UDS API",
        )
            .into_response();
    }
    next.run(req).await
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
            match self.inner.accept().await {
                Ok((stream, addr)) => match stream.peer_cred() {
                    Ok(cred) if cred.uid() == self.expected_uid => return (stream, addr),
                    Ok(cred) => {
                        warn!(
                            peer_uid = cred.uid(),
                            expected_uid = self.expected_uid,
                            "rejected UDS peer with mismatched UID"
                        );
                    }
                    Err(err) => {
                        warn!(error = %err, "failed to read UDS peer credentials; dropping connection");
                    }
                },
                Err(err) => {
                    warn!(error = %err, "UDS accept error");
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                }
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
}
