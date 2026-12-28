#![cfg(unix)]
#![allow(unsafe_code)]

use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use siltbed_api::agent::AgentClient;
use siltbed_core::api::agent::{AgentContext, AgentRememberRequest};
use siltbed_core::api::human::{HumanApproveRequest, HumanReviewRequest};
use siltbed_core::api::memory::{ApproveOutcome, RememberOutcome};
use siltbed_core::api::rpc::BootstrapProjectSelector;
use siltbed_core::model::{Category, Lifecycle, Scope, Stance};
use siltbed_core::paths::{SILTBED_HOME_ENV, SiltbedPaths};
use siltbed_human_api::HumanClient;

fn silt_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_silt"))
}

/// The real binary, started with a home of its own. A daemon launched on demand inherits `HOME` from
/// this test process and would collect the developer's own transcripts.
fn silt_with_private_home(dir: &Path) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;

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
        .prefix("sbm5h")
        .tempdir_in("/tmp")
        .expect("create short /tmp dir for macOS UDS limit");
    let paths = SiltbedPaths::from_root(dir.path().join("h"));
    (dir, paths)
}

fn init_fake_git_repo(dir: &Path, remote: &str, branch: &str) {
    let git_dir = dir.join(".git");
    fs::create_dir_all(&git_dir).unwrap();
    fs::write(git_dir.join("HEAD"), format!("ref: refs/heads/{branch}\n")).unwrap();
    fs::write(
        git_dir.join("config"),
        format!("[remote \"origin\"]\n\turl = {remote}\n"),
    )
    .unwrap();
}

struct PidGuard(Option<u32>);

impl PidGuard {
    fn new() -> Self {
        Self(None)
    }

    fn track(&mut self, pid: u32) {
        self.0 = Some(pid);
    }

    fn stop_now(&mut self) {
        if let Some(pid) = self.0.take() {
            terminate_pid(pid);
        }
    }
}

impl Drop for PidGuard {
    fn drop(&mut self) {
        self.stop_now();
    }
}

fn is_pid_alive(pid: u32) -> bool {
    let Ok(raw) = i32::try_from(pid) else {
        return false;
    };
    let mut status: libc::c_int = 0;
    // SAFETY: Non-blocking waitpid with valid stack pointer.
    let _ = unsafe { libc::waitpid(raw, &raw mut status, libc::WNOHANG) };
    // SAFETY: kill(pid, 0) only probes process existence.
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

fn run_hook_with_stdin(
    paths: &SiltbedPaths,
    cwd: &Path,
    args: &[&str],
    stdin_payload: &[u8],
) -> (std::process::Output, Duration) {
    let start = Instant::now();
    let mut child = Command::new(silt_bin())
        .args(args)
        .current_dir(cwd)
        .env_clear()
        .env("HOME", paths.root())
        .env(SILTBED_HOME_ENV, paths.root())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn silt hook");

    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(stdin_payload);
    }
    let output = child.wait_with_output().expect("wait silt hook");
    (output, start.elapsed())
}

#[tokio::test]
async fn hook_session_start_outputs_bootstrap_json_and_handles_empty_context() {
    let (tmp, paths) = short_temp_env();
    let repo = tmp.path().join("hook-repo");
    init_fake_git_repo(&repo, "https://github.com/example/hook-repo.git", "main");
    let mut guard = PidGuard::new();

    // Start daemon via AgentClient so we can test both empty and non-empty bootstrap.
    let agent =
        AgentClient::new(paths.clone()).with_daemon_executable(silt_with_private_home(tmp.path()));
    let hello = agent.hello().await.expect("start test daemon");
    guard.track(hello.pid);

    let stdin_json = serde_json::to_vec(&json!({
        "session_id": "sess-hook-1",
        "cwd": repo.to_str().unwrap(),
        "source": "future_unknown_source",
        "transcript_path": null,
        "hook_event_name": "SessionStart",
        "model": "test-model",
        "permission_mode": "default"
    }))
    .unwrap();

    // 1. Empty store -> exit 0, no stdout, no stderr.
    let (empty_out, empty_dur) = run_hook_with_stdin(
        &paths,
        &repo,
        &["hook", "session-start", "--client", "codex"],
        &stdin_json,
    );
    assert!(empty_out.status.success());
    assert!(empty_out.stdout.is_empty(), "expected empty stdout");
    assert!(empty_out.stderr.is_empty(), "expected empty stderr");
    assert!(empty_dur < Duration::from_secs(2), "took {empty_dur:?}");

    // 2. Seed and approve one project memory.
    let remembered = agent
        .remember(&AgentRememberRequest {
            context: AgentContext {
                provider: "codex".to_string(),
                native_session_id: None,
                t3_thread_id: None,
                cwd: Some(repo.to_str().unwrap().to_string()),
                git_remote: Some("https://github.com/example/hook-repo.git".to_string()),
                git_common_dir: Some(repo.join(".git").to_str().unwrap().to_string()),
                git_branch: Some("main".to_string()),
            },
            scope: Scope::Project,
            project: BootstrapProjectSelector::Current,
            lifecycle: Lifecycle::Durable,
            topic_key: None,
            memory_id: None,
            expected_version: None,
            supersedes_memory_id: None,
            category: Category::Preference,
            stance: Stance::Affirmed,
            title: "Run cargo test before commit".to_string(),
            body: "Always verify workspace tests pass before committing.".to_string(),
            reason: "Hook injection test".to_string(),
            quote: None,
            refs: vec![],
            confidence: 1.0,
            valid_from: None,
            valid_to: None,
            expires_at: None,
            idempotency_key: None,
        })
        .await
        .unwrap();
    assert!(matches!(remembered, RememberOutcome::Written { .. }));

    let human = HumanClient::new(paths.clone());
    let pending = human.review(&HumanReviewRequest::default()).await.unwrap();
    assert_eq!(pending.items.len(), 1);
    let approved = human
        .approve(&HumanApproveRequest {
            memory_id: pending.items[0].memory_id.clone(),
            version_id: pending.items[0].head_version_id.clone(),
            content_hash: pending.items[0].head_content_hash,
            reason: None,
            supersede_decision: None,
            expected_state: None,
        })
        .await
        .unwrap();
    assert!(matches!(approved, ApproveOutcome::Approved { .. }));

    // 3. Hook now emits exact hookSpecificOutput JSON with `<siltbed_memory>` block.
    let (out, dur) = run_hook_with_stdin(
        &paths,
        &repo,
        &["hook", "session-start", "--client", "claude_code"],
        &stdin_json,
    );
    assert!(out.status.success());
    assert!(out.stderr.is_empty(), "expected empty stderr");
    assert!(dur < Duration::from_secs(2), "took {dur:?}");
    let parsed: Value = serde_json::from_slice(&out.stdout).expect("valid hook JSON output");
    assert_eq!(
        parsed["hookSpecificOutput"]["hookEventName"],
        json!("SessionStart")
    );
    let ctx = parsed["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .expect("additionalContext string");
    assert!(ctx.starts_with("<siltbed_memory>"));
    assert!(ctx.ends_with("</siltbed_memory>"));
    assert!(ctx.contains("Run cargo test before commit"));

    guard.stop_now();
}

#[tokio::test]
async fn hook_without_daemon_spawns_cleanly_and_exits_zero_silently() {
    let (tmp, paths) = short_temp_env();
    let repo = tmp.path().join("cold-repo");
    init_fake_git_repo(&repo, "https://github.com/example/cold.git", "main");
    let mut guard = PidGuard::new();

    let stdin_json = serde_json::to_vec(&json!({
        "session_id": "sess-cold",
        "cwd": repo.to_str().unwrap(),
        "source": "startup",
        "hook_event_name": "SessionStart"
    }))
    .unwrap();

    let (out, dur) = run_hook_with_stdin(
        &paths,
        &repo,
        &["hook", "session-start", "--client", "claude_code"],
        &stdin_json,
    );
    assert!(out.status.success());
    assert_eq!(out.stdout, Vec::<u8>::new());
    assert_eq!(out.stderr, Vec::<u8>::new());
    assert!(
        dur < Duration::from_millis(2_500),
        "cold hook took too long: {dur:?}"
    );

    // The daemon launched by the hook continues starting independently; wait briefly and clean up.
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        if let Ok(hello) = HumanClient::new(paths.clone()).hello().await {
            guard.track(hello.pid);
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    guard.stop_now();
}

#[tokio::test]
async fn hook_unresponsive_socket_times_out_near_1500ms_and_exits_zero_silently() {
    let (tmp, paths) = short_temp_env();
    let repo = tmp.path().join("hang-repo");
    fs::create_dir_all(&repo).unwrap();
    fs::create_dir_all(paths.run_dir()).unwrap();
    fs::set_permissions(paths.root(), fs::Permissions::from_mode(0o700)).unwrap();
    fs::set_permissions(paths.run_dir(), fs::Permissions::from_mode(0o700)).unwrap();

    // Bind a UDS listener that accepts connections and intentionally never replies.
    let sock = paths.validated_daemon_socket().unwrap();
    let listener = tokio::net::UnixListener::bind(&sock).unwrap();
    let accept_task = tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((stream, _)) = listener.accept().await {
            held.push(stream);
        }
    });

    let stdin_json = serde_json::to_vec(&json!({
        "session_id": "sess-hang",
        "cwd": repo.to_str().unwrap(),
        "source": "startup",
        "hook_event_name": "SessionStart"
    }))
    .unwrap();

    let paths_clone = paths.clone();
    let repo_clone = repo.clone();
    let (out, dur) = tokio::task::spawn_blocking(move || {
        run_hook_with_stdin(
            &paths_clone,
            &repo_clone,
            &["hook", "session-start", "--client", "claude_code"],
            &stdin_json,
        )
    })
    .await
    .unwrap();

    accept_task.abort();
    assert!(out.status.success());
    assert_eq!(out.stdout, Vec::<u8>::new());
    assert_eq!(out.stderr, Vec::<u8>::new());
    assert!(
        dur >= Duration::from_millis(1_300) && dur <= Duration::from_millis(2_500),
        "expected ~1.5s timeout on unresponsive socket, took {dur:?}"
    );
}

#[test]
fn hook_stalled_stdin_times_out_near_1500ms_and_exits_zero_silently() {
    let (tmp, paths) = short_temp_env();
    let repo = tmp.path().join("stall-repo");
    fs::create_dir_all(&repo).unwrap();

    let start = Instant::now();
    let mut child = Command::new(silt_bin())
        .args(["hook", "session-start", "--client", "codex"])
        .current_dir(&repo)
        .env_clear()
        .env("HOME", paths.root())
        .env(SILTBED_HOME_ENV, paths.root())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn silt hook");

    // Deliberately keep stdin open without writing EOF.
    let _open_stdin = child.stdin.take().unwrap();
    let out = child.wait_with_output().expect("wait stalled hook");
    let dur = start.elapsed();

    assert!(out.status.success());
    assert_eq!(out.stdout, Vec::<u8>::new());
    assert_eq!(out.stderr, Vec::<u8>::new());
    assert!(
        dur >= Duration::from_millis(1_300) && dur <= Duration::from_millis(2_500),
        "expected ~1.5s timeout on stalled stdin, took {dur:?}"
    );
}

#[test]
fn hook_invalid_stdin_and_bad_args_exit_zero_silently_without_delay() {
    let (tmp, paths) = short_temp_env();
    let repo = tmp.path().join("bad-repo");
    fs::create_dir_all(&repo).unwrap();

    // Malformed stdin inputs.
    let oversized = vec![b' '; 64 * 1024 + 16];
    for payload in [&b""[..], &b"{not valid json"[..], &oversized[..]] {
        let (out, dur) = run_hook_with_stdin(
            &paths,
            &repo,
            &["hook", "session-start", "--client", "claude_code"],
            payload,
        );
        assert!(out.status.success());
        assert_eq!(out.stdout, Vec::<u8>::new());
        assert_eq!(out.stderr, Vec::<u8>::new());
        assert!(dur < Duration::from_secs(1), "took {dur:?}");
    }

    // Bad CLI arguments after `hook` must still exit 0 silently (never clap's exit code 2).
    let valid_stdin = br#"{"session_id":"s1","cwd":"/tmp","hook_event_name":"SessionStart"}"#;
    for args in [
        &["hook"][..],
        &["hook", "--unknown-flag"][..],
        &["hook", "session-start"][..],
        &["hook", "session-start", "--client", "Invalid Name"][..],
        &["hook", "other-event", "--client", "codex"][..],
    ] {
        let (out, dur) = run_hook_with_stdin(&paths, &repo, args, valid_stdin);
        assert!(
            out.status.success(),
            "args {args:?} exited {:?}",
            out.status
        );
        assert!(out.stdout.is_empty(), "args {args:?} wrote stdout");
        assert!(out.stderr.is_empty(), "args {args:?} wrote stderr");
        assert!(dur < Duration::from_secs(1), "args {args:?} took {dur:?}");
    }
}

/// Create a Unix pipe whose buffer is completely filled so the next blocking `write` stalls.
fn create_full_blocking_pipe() -> (std::os::fd::OwnedFd, std::os::fd::OwnedFd) {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

    let mut fds = [-1 as libc::c_int; 2];
    // SAFETY: `pipe` initializes both fds on returning 0.
    let rc = unsafe { libc::pipe(fds.as_mut_ptr()) };
    assert_eq!(rc, 0, "pipe failed: {}", std::io::Error::last_os_error());
    // SAFETY: fds[0] and fds[1] are newly created file descriptors.
    let read_fd = unsafe { OwnedFd::from_raw_fd(fds[0]) };
    // SAFETY: fds[1] is a newly created file descriptor.
    let write_fd = unsafe { OwnedFd::from_raw_fd(fds[1]) };

    // SAFETY: fcntl on a valid open pipe fd.
    let flags = unsafe { libc::fcntl(write_fd.as_raw_fd(), libc::F_GETFL) };
    assert!(flags >= 0, "F_GETFL failed");
    // SAFETY: enable O_NONBLOCK temporarily to fill the kernel pipe buffer without blocking.
    let rc = unsafe {
        libc::fcntl(
            write_fd.as_raw_fd(),
            libc::F_SETFL,
            flags | libc::O_NONBLOCK,
        )
    };
    assert_eq!(rc, 0, "set O_NONBLOCK failed");

    let chunk = [b'x'; 4096];
    loop {
        // SAFETY: write from valid buffer to valid non-blocking fd.
        let n = unsafe {
            libc::write(
                write_fd.as_raw_fd(),
                chunk.as_ptr().cast::<libc::c_void>(),
                chunk.len(),
            )
        };
        if n > 0 {
            continue;
        }
        let err = std::io::Error::last_os_error();
        if err.kind() == std::io::ErrorKind::WouldBlock {
            break;
        }
        panic!("unexpected write error while filling pipe: {err}");
    }

    // Restore blocking mode so `silt hook`'s stdout write genuinely stalls.
    // SAFETY: restore original flags on valid pipe fd.
    let rc = unsafe { libc::fcntl(write_fd.as_raw_fd(), libc::F_SETFL, flags) };
    assert_eq!(rc, 0, "restore blocking mode failed");

    (read_fd, write_fd)
}

#[allow(clippy::too_many_lines)]
#[tokio::test]
async fn hook_full_stdout_pipe_times_out_near_1500ms_and_exits_zero_silently() {
    use std::io::Read;

    let (tmp, paths) = short_temp_env();
    let repo = tmp.path().join("full-stdout-repo");
    init_fake_git_repo(&repo, "https://github.com/example/full-stdout.git", "main");
    let real_repo = fs::canonicalize(&repo).unwrap();
    let mut guard = PidGuard::new();

    let agent =
        AgentClient::new(paths.clone()).with_daemon_executable(silt_with_private_home(tmp.path()));
    let hello = agent.hello().await.expect("start test daemon");
    guard.track(hello.pid);

    // Seed and approve one memory so the hook produces non-empty output to write to stdout.
    let remembered = agent
        .remember(&AgentRememberRequest {
            context: AgentContext {
                provider: "claude_code".to_string(),
                native_session_id: None,
                t3_thread_id: None,
                cwd: Some(real_repo.to_str().unwrap().to_string()),
                git_remote: Some("https://github.com/example/full-stdout.git".to_string()),
                git_common_dir: Some(real_repo.join(".git").to_str().unwrap().to_string()),
                git_branch: Some("main".to_string()),
            },
            scope: Scope::Project,
            project: BootstrapProjectSelector::Current,
            lifecycle: Lifecycle::Durable,
            topic_key: None,
            memory_id: None,
            expected_version: None,
            supersedes_memory_id: None,
            category: Category::Preference,
            stance: Stance::Affirmed,
            title: "Stdout stall test memory".to_string(),
            body: "Ensure watchdog exits when stdout pipe is full.".to_string(),
            reason: "Test stdout blocking".to_string(),
            quote: None,
            refs: vec![],
            confidence: 1.0,
            valid_from: None,
            valid_to: None,
            expires_at: None,
            idempotency_key: None,
        })
        .await
        .unwrap();
    assert!(matches!(remembered, RememberOutcome::Written { .. }));

    let human = HumanClient::new(paths.clone());
    let pending = human.review(&HumanReviewRequest::default()).await.unwrap();
    let approved = human
        .approve(&HumanApproveRequest {
            memory_id: pending.items[0].memory_id.clone(),
            version_id: pending.items[0].head_version_id.clone(),
            content_hash: pending.items[0].head_content_hash,
            reason: None,
            supersede_decision: None,
            expected_state: None,
        })
        .await
        .unwrap();
    assert!(matches!(approved, ApproveOutcome::Approved { .. }));

    let stdin_json = serde_json::to_vec(&json!({
        "session_id": "sess-stdout-stall",
        "cwd": repo.to_str().unwrap(),
        "source": "startup",
        "hook_event_name": "SessionStart"
    }))
    .unwrap();

    let (_keep_read_open, full_write_end) = create_full_blocking_pipe();
    let start = Instant::now();
    let mut child = Command::new(silt_bin())
        .args(["hook", "session-start", "--client", "claude_code"])
        .current_dir(&repo)
        .env_clear()
        .env("HOME", paths.root())
        .env(SILTBED_HOME_ENV, paths.root())
        .stdin(Stdio::piped())
        .stdout(Stdio::from(full_write_end))
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn silt hook");

    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(&stdin_json);
    }

    let deadline = Instant::now() + Duration::from_millis(2_500);
    let status = loop {
        if let Some(st) = child.try_wait().expect("try_wait hook") {
            break Some(st);
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            break None;
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let dur = start.elapsed();

    let mut stderr = Vec::new();
    if let Some(mut err) = child.stderr.take() {
        let _ = err.read_to_end(&mut stderr);
    }

    guard.stop_now();

    let status = status.expect("hook stalled past 2.5s on full stdout pipe");
    assert!(status.success(), "expected exit 0, got {status:?}");
    assert!(
        stderr.is_empty(),
        "expected empty stderr, got: {}",
        String::from_utf8_lossy(&stderr)
    );
    assert!(
        dur >= Duration::from_millis(1_300) && dur <= Duration::from_millis(2_500),
        "expected ~1.5s watchdog exit on full stdout pipe, took {dur:?}"
    );
}
