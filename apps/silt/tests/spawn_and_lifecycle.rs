#![cfg(unix)]
#![allow(unsafe_code)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use axum::extract::State;
use axum::routing::{get, post};
use axum::{Json, Router};
use siltbed_api::agent::AgentClient;
use siltbed_api::{ApiError, DAEMON_LOG_FILENAME, HelloResponse, RPC_VERSION, routes};
use siltbed_core::api::rpc::{ShutdownRequest, ShutdownResponse};
use siltbed_core::paths::{SILTBED_HOME_ENV, SiltbedPaths};
use siltbed_human_api::HumanClient;
use tokio::sync::Notify;

fn silt_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_silt"))
}

/// The real binary, started with a home of its own. A daemon launched on demand inherits `HOME` from
/// this test process and would collect the developer's own transcripts.
fn silt_with_private_home(dir: &Path) -> PathBuf {
    let home = dir.join("home");
    fs::create_dir_all(&home).unwrap();
    let script = dir.join("silt-with-private-home");
    fs::write(
        &script,
        format!(
            "#!/bin/sh\nHOME='{}' exec '{}' \"$@\"\n",
            home.display(),
            silt_bin().display()
        ),
    )
    .unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    script
}

fn short_temp_env() -> (tempfile::TempDir, SiltbedPaths) {
    let dir = tempfile::Builder::new()
        .prefix("sbm4")
        .tempdir_in("/tmp")
        .expect("create short /tmp dir for macOS UDS limit");
    let paths = SiltbedPaths::from_root(dir.path().join("h"));
    (dir, paths)
}

/// Ensures any daemon process spawned during a test is terminated before the test exits.
struct PidCleanupGuard {
    pid: Option<u32>,
}

impl PidCleanupGuard {
    fn new() -> Self {
        Self { pid: None }
    }

    fn track(&mut self, pid: u32) {
        self.pid = Some(pid);
    }

    fn stop_now(&mut self) {
        if let Some(pid) = self.pid.take() {
            terminate_pid(pid);
        }
    }
}

impl Drop for PidCleanupGuard {
    fn drop(&mut self) {
        self.stop_now();
    }
}

fn is_pid_alive(pid: u32) -> bool {
    let Ok(raw) = i32::try_from(pid) else {
        return false;
    };
    // Reap if this test process is the parent of the daemon child.
    let mut status: libc::c_int = 0;
    // SAFETY: Non-blocking `waitpid` with valid stack pointer.
    let _ = unsafe { libc::waitpid(raw, &raw mut status, libc::WNOHANG) };
    // SAFETY: `kill(pid, 0)` only probes process existence.
    let rc = unsafe { libc::kill(raw, 0) };
    if rc == 0 {
        return true;
    }
    std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

fn terminate_pid(pid: u32) {
    let Ok(raw) = i32::try_from(pid) else {
        return;
    };
    // SAFETY: Sending SIGTERM to the test-owned daemon PID.
    let _ = unsafe { libc::kill(raw, libc::SIGTERM) };
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        if !is_pid_alive(pid) {
            return;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    // SAFETY: Escalate to SIGKILL only if the test daemon did not stop in time.
    let _ = unsafe { libc::kill(raw, libc::SIGKILL) };
}

fn mode_bits(path: &Path) -> u32 {
    fs::metadata(path).unwrap().permissions().mode() & 0o777
}

#[tokio::test]
async fn twenty_concurrent_clients_spawn_a_single_daemon_with_private_permissions() {
    let (tmp, paths) = short_temp_env();
    let exe = silt_with_private_home(tmp.path());
    let mut guard = PidCleanupGuard::new();

    let mut tasks = Vec::new();
    for _ in 0..20 {
        let client = AgentClient::new(paths.clone()).with_daemon_executable(exe.clone());
        tasks.push(tokio::spawn(async move { client.hello().await }));
    }

    let mut pids = Vec::with_capacity(20);
    for task in tasks {
        let hello = task.await.unwrap().expect("concurrent client hello");
        assert_eq!(hello.rpc_version, RPC_VERSION);
        assert_eq!(hello.service, "siltbed-memoryd");
        pids.push(hello.pid);
    }

    let daemon_pid = pids[0];
    guard.track(daemon_pid);
    assert_ne!(daemon_pid, std::process::id());
    assert!(
        pids.iter().all(|&pid| pid == daemon_pid),
        "all 20 clients must reach the single daemon PID, got {pids:?}"
    );

    // Verify private directory, socket, lock, and log permission bits (§3.13, §3.14).
    assert_eq!(mode_bits(paths.root()), 0o700);
    assert_eq!(mode_bits(&paths.run_dir()), 0o700);
    assert_eq!(mode_bits(&paths.daemon_lock()), 0o600);
    assert_eq!(mode_bits(&paths.daemon_socket()), 0o600);
    assert_eq!(mode_bits(&paths.run_dir().join(DAEMON_LOG_FILENAME)), 0o600);

    // A second `silt daemon --detached` must exit quietly with code 0 when lock is held.
    let dup = Command::new(&exe)
        .args(["daemon", "--detached"])
        .env_clear()
        .env("HOME", paths.root())
        .env(SILTBED_HOME_ENV, paths.root())
        .output()
        .unwrap();
    assert!(
        dup.status.success(),
        "second detached daemon must exit 0, got {:?}",
        dup.status
    );
    assert_eq!(dup.stdout, Vec::<u8>::new());

    guard.stop_now();
    assert!(!is_pid_alive(daemon_pid));
}

#[tokio::test]
async fn spawned_child_receives_only_allowlisted_environment_variables() {
    let (tmp, paths) = short_temp_env();
    let dump_file = tmp.path().join("child_env.txt");
    let dump_tmp = tmp.path().join("child_env.tmp");
    let fake_exe = tmp.path().join("fake-silt.sh");

    // Atomic write-then-rename prevents reading a truncated file if the client respawns once.
    let script = format!(
        "#!/bin/sh\nif [ ! -f '{dump}' ]; then\n  /usr/bin/env > '{tmp}' && /bin/mv '{tmp}' '{dump}'\nfi\nexit 1\n",
        dump = dump_file.display(),
        tmp = dump_tmp.display(),
    );
    fs::write(&fake_exe, script).unwrap();
    fs::set_permissions(&fake_exe, fs::Permissions::from_mode(0o700)).unwrap();

    // Inject a synthetic secret variable in the parent process environment (fake test value).
    // SAFETY: Unique test-only env variable name, cleaned up right after the spawn call.
    unsafe {
        std::env::set_var("SILTBED_TEST_FAKE_SECRET_KEY", "fake-secret-do-not-pass");
    }

    let client = AgentClient::new(paths.clone())
        .with_daemon_executable(fake_exe)
        .with_spawn_timeout(Duration::from_millis(800));
    let _ = client.hello().await;

    // SAFETY: Remove the synthetic test variable immediately.
    unsafe {
        std::env::remove_var("SILTBED_TEST_FAKE_SECRET_KEY");
    }

    // Wait briefly in case macOS script startup finishes right after the spawn deadline.
    let wait_deadline = Instant::now() + Duration::from_secs(3);
    let dumped = loop {
        match fs::read_to_string(&dump_file) {
            Ok(content) if !content.is_empty() => break content,
            _ if Instant::now() < wait_deadline => {
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            Err(err) => panic!("fake script should have recorded env: {err}"),
            Ok(_) => panic!("fake script recorded empty env"),
        }
    };
    let mut saw_siltbed_home = false;
    for line in dumped.lines() {
        let Some((key, _value)) = line.split_once('=') else {
            continue;
        };
        assert_ne!(
            key, "SILTBED_TEST_FAKE_SECRET_KEY",
            "secret env var must never leak to spawned daemon"
        );
        if key == SILTBED_HOME_ENV {
            saw_siltbed_home = true;
        }
        // POSIX `/bin/sh` itself may populate PWD / SHLVL / _ even after env_clear.
        let allowed = matches!(
            key,
            "HOME"
                | "USER"
                | "LOGNAME"
                | "TMPDIR"
                | "LANG"
                | "SILTBED_HOME"
                | "RUST_LOG"
                | "PWD"
                | "SHLVL"
                | "_"
        ) || key.starts_with("LC_");
        assert!(
            allowed,
            "unexpected env var leaked into spawned daemon: {key}"
        );
    }
    assert!(saw_siltbed_home, "SILTBED_HOME must be set for child");
}

#[tokio::test]
async fn detached_daemon_survives_parent_process_exit() {
    let (_tmp, paths) = short_temp_env();
    let exe = silt_bin();
    let mut guard = PidCleanupGuard::new();

    // Launch `silt daemon --detached` from a short-lived parent shell that exits immediately.
    let status = Command::new("/bin/sh")
        .arg("-c")
        .arg("\"$1\" daemon --detached &")
        .arg("--")
        .arg(&exe)
        .env_clear()
        .env("HOME", paths.root())
        .env(SILTBED_HOME_ENV, paths.root())
        .status()
        .unwrap();
    assert!(status.success());

    // Wait for the detached daemon to come up after its parent shell has exited.
    let client = HumanClient::new(paths.clone());
    let deadline = Instant::now() + Duration::from_secs(5);
    let hello = loop {
        match client.hello().await {
            Ok(h) => break h,
            Err(_) if Instant::now() < deadline => {
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            Err(err) => panic!("detached daemon did not survive parent exit: {err}"),
        }
    };

    guard.track(hello.pid);
    assert_eq!(hello.rpc_version, RPC_VERSION);
    assert!(is_pid_alive(hello.pid));

    guard.stop_now();
    assert!(!is_pid_alive(hello.pid));
}

#[tokio::test]
async fn restricted_socket_dir_returns_sandbox_blocked_without_spawning() {
    let (tmp, paths) = short_temp_env();
    fs::create_dir_all(paths.run_dir()).unwrap();
    fs::set_permissions(paths.root(), fs::Permissions::from_mode(0o700)).unwrap();

    let marker = tmp.path().join("spawned.marker");
    let fake_exe = tmp.path().join("marker-silt.sh");
    let script = format!("#!/bin/sh\ntouch '{}'\nexit 0\n", marker.display());
    fs::write(&fake_exe, script).unwrap();
    fs::set_permissions(&fake_exe, fs::Permissions::from_mode(0o700)).unwrap();

    // Case 1: 0500 run dir (socket lookup ENOENT, log open EACCES -> SandboxBlocked, no spawn).
    fs::set_permissions(paths.run_dir(), fs::Permissions::from_mode(0o500)).unwrap();
    let client = AgentClient::new(paths.clone())
        .with_daemon_executable(fake_exe.clone())
        .with_spawn_timeout(Duration::from_secs(1));
    let err = client.hello().await.unwrap_err();
    assert!(
        matches!(err, ApiError::SandboxBlocked { .. }),
        "expected SandboxBlocked for 0500 run dir, got {err:?}"
    );
    assert!(
        !marker.exists(),
        "must not spawn any process when run dir lacks write permission"
    );

    // Case 2: 0000 run dir (socket connect EACCES directly -> SandboxBlocked, no spawn).
    fs::set_permissions(paths.run_dir(), fs::Permissions::from_mode(0o000)).unwrap();
    let client2 = AgentClient::new(paths.clone())
        .with_daemon_executable(fake_exe)
        .with_spawn_timeout(Duration::from_secs(1));
    let err2 = client2.hello().await.unwrap_err();
    assert!(
        matches!(err2, ApiError::SandboxBlocked { .. }),
        "expected SandboxBlocked for 0000 run dir, got {err2:?}"
    );
    assert!(
        !marker.exists(),
        "must not spawn any process when run dir returns EACCES"
    );

    // Restore permissions so TempDir cleanup succeeds cleanly.
    fs::set_permissions(paths.run_dir(), fs::Permissions::from_mode(0o700)).unwrap();
}

#[tokio::test]
async fn missing_executable_returns_clear_error_promptly() {
    let (tmp, paths) = short_temp_env();
    let missing = tmp.path().join("does-not-exist-silt");

    let start = Instant::now();
    let client = AgentClient::new(paths)
        .with_daemon_executable(missing.clone())
        .with_spawn_timeout(Duration::from_secs(5));
    let err = client.hello().await.unwrap_err();
    let elapsed = start.elapsed();

    assert!(
        matches!(err, ApiError::SpawnFailed { ref executable, .. } if executable == &missing),
        "expected SpawnFailed for missing executable, got {err:?}"
    );
    assert!(
        elapsed < Duration::from_secs(2),
        "missing executable should fail promptly without waiting out spawn_timeout, took {elapsed:?}"
    );
}

#[tokio::test]
async fn client_replaces_older_rpc_version_daemon_with_real_silt_binary() {
    #[derive(Clone)]
    struct OldState {
        shutdown_notify: Arc<Notify>,
        shutdown_called: Arc<AtomicBool>,
    }

    let (tmp, paths) = short_temp_env();
    fs::create_dir_all(paths.run_dir()).unwrap();
    fs::set_permissions(paths.root(), fs::Permissions::from_mode(0o700)).unwrap();
    fs::set_permissions(paths.run_dir(), fs::Permissions::from_mode(0o700)).unwrap();

    let sock = paths.validated_daemon_socket().unwrap();
    let listener = tokio::net::UnixListener::bind(&sock).unwrap();

    let shutdown_notify = Arc::new(Notify::new());
    let shutdown_called = Arc::new(AtomicBool::new(false));
    let state = OldState {
        shutdown_notify: Arc::clone(&shutdown_notify),
        shutdown_called: Arc::clone(&shutdown_called),
    };

    let app = Router::new()
        .route(
            routes::HELLO,
            get(|| async {
                Json(HelloResponse {
                    service: "old-memoryd".to_string(),
                    version: "0.0.1".to_string(),
                    rpc_version: RPC_VERSION - 1,
                    store_schema_version: 1,
                    sqlite_version: "3.51.3".to_string(),
                    pid: std::process::id(),
                })
            }),
        )
        .route(
            routes::SHUTDOWN,
            post(
                |State(st): State<OldState>, Json(req): Json<ShutdownRequest>| async move {
                    assert_eq!(req.client_rpc_version, RPC_VERSION);
                    st.shutdown_called.store(true, Ordering::SeqCst);
                    st.shutdown_notify.notify_waiters();
                    Json(ShutdownResponse { accepted: true })
                },
            ),
        )
        .with_state(state);

    let sock_for_cleanup = sock.clone();
    let old_server = tokio::spawn(async move {
        let _ = axum::serve(listener, app)
            .with_graceful_shutdown(async move {
                shutdown_notify.notified().await;
            })
            .await;
        let _ = fs::remove_file(&sock_for_cleanup);
    });

    let mut guard = PidCleanupGuard::new();
    let client = HumanClient::new(paths.clone())
        .with_daemon_executable(silt_with_private_home(tmp.path()))
        .with_spawn_timeout(Duration::from_secs(5));

    let hello = client
        .hello()
        .await
        .expect("client must shut down old daemon and launch new one");
    guard.track(hello.pid);

    old_server.await.unwrap();
    assert!(shutdown_called.load(Ordering::SeqCst));
    assert_eq!(hello.service, "siltbed-memoryd");
    assert_eq!(hello.rpc_version, RPC_VERSION);
    assert_ne!(hello.pid, std::process::id());

    guard.stop_now();
    assert!(!is_pid_alive(hello.pid));
}
