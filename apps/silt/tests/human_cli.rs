#![cfg(unix)]
#![allow(unsafe_code, clippy::too_many_lines)]

use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use siltbed_api::RPC_VERSION;
use siltbed_api::agent::AgentClient;
use siltbed_core::api::agent::{
    AgentArchiveRequest, AgentBootstrapRequest, AgentContext, AgentRememberRequest,
};
use siltbed_core::api::human::{HumanOpenRequest, HumanPinRequest, HumanReviewRequest};
use siltbed_core::api::limits::REVIEW_PAGE_BYTES;
use siltbed_core::api::memory::{ArchiveOutcome, RememberOutcome};
use siltbed_core::api::rpc::{BootstrapProjectSelector, OpenOutcome, OpenTarget};
use siltbed_core::ids::EventId;
use siltbed_core::ingest::{NormalizedEvent, SourceCursor};
use siltbed_core::model::{
    AuthorKind, Category, Lifecycle, OriginKind, Scope, Stance, TranscriptRole,
};
use siltbed_core::paths::{SILTBED_HOME_ENV, SiltbedPaths};
use siltbed_human_api::HumanClient;
use siltbed_store::{
    EnsureProjectOutcome, IngestBatch, IngestOutcome, ProjectIdentity, SessionInput, TruthStore,
};

const CLAUDE_FIXTURE: &str = include_str!("../../../fixtures/claude/normal_multi_turn.jsonl");
const CODEX_FIXTURE: &str = include_str!(
    "../../../fixtures/codex/rollout-2026-12-22T09-00-00-019488a0-0001-7000-8000-000000000001.jsonl"
);
const ANTIGRAVITY_FIXTURE: &str =
    include_str!("../../../fixtures/antigravity/multi_turn_full.jsonl");

fn silt_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_silt"))
}

struct TestEnv {
    _dir: tempfile::TempDir,
    home: PathBuf,
    paths: SiltbedPaths,
}

impl TestEnv {
    fn new(prefix: &str) -> Self {
        let dir = tempfile::Builder::new()
            .prefix(prefix)
            .tempdir_in("/tmp")
            .expect("create short /tmp dir for macOS UDS path limit");
        let home = dir.path().join("u");
        let root = dir.path().join("s");
        fs::create_dir_all(&home).unwrap();
        Self {
            _dir: dir,
            home,
            paths: SiltbedPaths::from_root(root),
        }
    }

    fn agent(&self) -> AgentClient {
        AgentClient::new(self.paths.clone())
    }

    fn human(&self) -> HumanClient {
        HumanClient::new(self.paths.clone())
    }

    fn spawn_daemon(&self) -> DaemonProcess {
        let child = Command::new(silt_bin())
            .arg("daemon")
            .env_clear()
            .env("HOME", &self.home)
            .env(SILTBED_HOME_ENV, self.paths.root())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn silt daemon");
        DaemonProcess { child: Some(child) }
    }

    fn run_piped(&self, args: &[&str]) -> Output {
        Command::new(silt_bin())
            .args(args)
            .env_clear()
            .env("HOME", &self.home)
            .env(SILTBED_HOME_ENV, self.paths.root())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .expect("run silt piped")
    }

    /// Spawn `silt` attached to a real pseudo-terminal (`libc::openpty`) on stdin & stdout.
    fn spawn_pty(&self, args: &[&str]) -> PtySession {
        let (master, slave) = open_raw_pty();
        let slave_in = slave.try_clone().expect("clone slave fd");
        let child = Command::new(silt_bin())
            .args(args)
            .env_clear()
            .env("HOME", &self.home)
            .env(SILTBED_HOME_ENV, self.paths.root())
            .stdin(Stdio::from(slave_in))
            .stdout(Stdio::from(slave))
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn silt in pty");
        PtySession::new(child, master)
    }

    /// Spawn `silt` with only one of stdin/stdout attached to a PTY to test half-TTY rejection.
    fn run_half_tty(&self, args: &[&str], stdin_is_tty: bool) -> Output {
        let (_master, slave) = open_raw_pty();
        let mut cmd = Command::new(silt_bin());
        cmd.args(args)
            .env_clear()
            .env("HOME", &self.home)
            .env(SILTBED_HOME_ENV, self.paths.root())
            .stderr(Stdio::piped());
        if stdin_is_tty {
            cmd.stdin(Stdio::from(slave)).stdout(Stdio::piped());
        } else {
            cmd.stdin(Stdio::null()).stdout(Stdio::from(slave));
        }
        cmd.output().expect("run half-tty command")
    }
}

struct DaemonProcess {
    child: Option<Child>,
}

impl DaemonProcess {
    fn wait_exit(&mut self, timeout: Duration) -> std::process::ExitStatus {
        let child = self.child.as_mut().expect("daemon child");
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(status) = child.try_wait().expect("try_wait") {
                self.child = None;
                return status;
            }
            assert!(Instant::now() < deadline, "daemon did not exit in time");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn stop(&mut self) {
        if let Some(mut child) = self.child.take() {
            if let Ok(raw) = i32::try_from(child.id()) {
                // SAFETY: sending SIGTERM to test-owned child PID.
                let _ = unsafe { libc::kill(raw, libc::SIGTERM) };
            }
            let deadline = Instant::now() + Duration::from_secs(3);
            while Instant::now() < deadline {
                if let Ok(Some(_)) = child.try_wait() {
                    return;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl Drop for DaemonProcess {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Open a PTY pair with `ECHO` and `OPOST` disabled so captured bytes match exact child output.
fn open_raw_pty() -> (OwnedFd, OwnedFd) {
    let mut master_raw: libc::c_int = -1;
    let mut slave_raw: libc::c_int = -1;
    // SAFETY: `openpty` initializes both output fds when returning 0.
    let rc = unsafe {
        libc::openpty(
            &raw mut master_raw,
            &raw mut slave_raw,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    assert_eq!(rc, 0, "openpty failed: {}", std::io::Error::last_os_error());
    // SAFETY: both descriptors are freshly opened by `openpty`.
    let master = unsafe { OwnedFd::from_raw_fd(master_raw) };
    // SAFETY: both descriptors are freshly opened by `openpty`.
    let slave = unsafe { OwnedFd::from_raw_fd(slave_raw) };

    // Prevent unrelated parallel test child processes from inheriting PTY fds (which would
    // keep the slave open and block `reader_thread` EOF when another test's child exits).
    // SAFETY: valid open file descriptors.
    unsafe {
        let _ = libc::fcntl(master.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC);
        let _ = libc::fcntl(slave.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC);
    }

    // Disable input echo and LF->CRLF translation while keeping canonical line editing (`ICANON`)
    // so `read_line` in the child works normally and captured output contains exact child bytes.
    // SAFETY: valid termios struct and open slave tty fd.
    unsafe {
        let mut tio: libc::termios = std::mem::zeroed();
        if libc::tcgetattr(slave.as_raw_fd(), &raw mut tio) == 0 {
            tio.c_lflag &= !libc::ECHO;
            tio.c_oflag &= !libc::OPOST;
            let _ = libc::tcsetattr(slave.as_raw_fd(), libc::TCSANOW, &raw const tio);
        }
    }

    (master, slave)
}

struct PtyResult {
    status: std::process::ExitStatus,
    stdout: String,
    stderr: String,
}

struct PtySession {
    child: Child,
    master_writer: Option<fs::File>,
    buf: Arc<Mutex<Vec<u8>>>,
    reader_thread: Option<std::thread::JoinHandle<()>>,
}

impl PtySession {
    fn new(child: Child, master: OwnedFd) -> Self {
        let reader_fd = master.try_clone().expect("clone master fd");
        let mut reader_file = fs::File::from(reader_fd);
        let master_writer = Some(fs::File::from(master));
        let buf = Arc::new(Mutex::new(Vec::new()));
        let buf_clone = Arc::clone(&buf);

        let reader_thread = std::thread::spawn(move || {
            let mut chunk = [0u8; 4096];
            loop {
                match reader_file.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(n) => {
                        buf_clone.lock().unwrap().extend_from_slice(&chunk[..n]);
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
                    Err(_) => break,
                }
            }
        });

        Self {
            child,
            master_writer,
            buf,
            reader_thread: Some(reader_thread),
        }
    }

    fn wait_for_output(&mut self, needle: &str, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        loop {
            let text = String::from_utf8_lossy(&self.buf.lock().unwrap()).into_owned();
            if text.contains(needle) {
                return;
            }
            if Instant::now() >= deadline {
                let _ = self.child.kill();
                let _ = self.child.wait();
                panic!("timed out waiting for PTY output {needle:?}; captured so far:\n{text}");
            }
            std::thread::sleep(Duration::from_millis(15));
        }
    }

    fn wait_for_output_count(&mut self, needle: &str, count: usize, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        loop {
            let text = String::from_utf8_lossy(&self.buf.lock().unwrap()).into_owned();
            if text.matches(needle).count() >= count {
                return;
            }
            if Instant::now() >= deadline {
                let _ = self.child.kill();
                let _ = self.child.wait();
                panic!("timed out waiting for {count}x {needle:?}; captured so far:\n{text}");
            }
            std::thread::sleep(Duration::from_millis(15));
        }
    }

    fn send_line(&mut self, line: &str) {
        let data = format!("{line}\n");
        let writer = self.master_writer.as_mut().expect("PTY master writer open");
        writer
            .write_all(data.as_bytes())
            .expect("write line to PTY");
        writer.flush().expect("flush PTY");
    }

    fn finish(mut self, timeout: Duration) -> PtyResult {
        let deadline = Instant::now() + timeout;
        let status = loop {
            if let Some(st) = self.child.try_wait().expect("try_wait child") {
                break st;
            }
            if Instant::now() >= deadline {
                let _ = self.child.kill();
                let _ = self.child.wait();
                panic!(
                    "timed out waiting for PTY child to exit; output so far:\n{}",
                    String::from_utf8_lossy(&self.buf.lock().unwrap())
                );
            }
            std::thread::sleep(Duration::from_millis(15));
        };

        let mut stderr_bytes = Vec::new();
        if let Some(mut err) = self.child.stderr.take() {
            let _ = err.read_to_end(&mut stderr_bytes);
        }

        // Drop master_writer so any remaining reader finishes promptly.
        drop(self.master_writer.take());
        if let Some(handle) = self.reader_thread.take() {
            let _ = handle.join();
        }

        let stdout = String::from_utf8_lossy(&self.buf.lock().unwrap()).into_owned();
        let stderr = String::from_utf8_lossy(&stderr_bytes).into_owned();
        PtyResult {
            status,
            stdout,
            stderr,
        }
    }
}

impl Drop for PtySession {
    fn drop(&mut self) {
        if let Ok(None) = self.child.try_wait() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
        drop(self.master_writer.take());
    }
}

async fn wait_daemon_ready(human: &HumanClient) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match human.hello().await {
            Ok(h) if h.rpc_version == RPC_VERSION => return,
            _ if Instant::now() < deadline => tokio::time::sleep(Duration::from_millis(25)).await,
            Err(err) => panic!("daemon did not become ready: {err}"),
            Ok(h) => panic!("unexpected rpc_version {}", h.rpc_version),
        }
    }
}

async fn wait_index_ready(human: &HumanClient) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match human.status().await {
            Ok(st) if st.index_ready => return,
            _ if Instant::now() < deadline => tokio::time::sleep(Duration::from_millis(25)).await,
            Ok(st) => panic!("index never became ready: {st:?}"),
            Err(err) => panic!("status failed: {err}"),
        }
    }
}

fn agent_ctx(cwd: &str, session: &str) -> AgentContext {
    AgentContext {
        provider: "claude_code".to_string(),
        native_session_id: Some(session.to_string()),
        t3_thread_id: None,
        cwd: Some(cwd.to_string()),
        git_remote: None,
        git_common_dir: None,
        git_branch: Some("main".to_string()),
    }
}

fn remember_req(
    cwd: &str,
    session: &str,
    scope: Scope,
    title: &str,
    body: &str,
    topic_key: Option<&str>,
    supersedes: Option<siltbed_core::ids::MemoryId>,
) -> AgentRememberRequest {
    AgentRememberRequest {
        context: agent_ctx(cwd, session),
        scope,
        project: if scope == Scope::Global {
            BootstrapProjectSelector::Global
        } else {
            BootstrapProjectSelector::Current
        },
        lifecycle: Lifecycle::Durable,
        topic_key: topic_key.map(str::to_string),
        memory_id: None,
        expected_version: None,
        supersedes_memory_id: supersedes,
        category: Category::Workflow,
        stance: Stance::Affirmed,
        title: title.to_string(),
        body: body.to_string(),
        reason: "test proposal".to_string(),
        quote: None,
        refs: Vec::new(),
        confidence: 1.0,
        valid_from: None,
        valid_to: None,
        expires_at: None,
        idempotency_key: None,
    }
}

fn snapshot_tree(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    fn walk(base: &Path, dir: &Path, out: &mut BTreeMap<PathBuf, Vec<u8>>) {
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let meta = fs::symlink_metadata(&path).unwrap();
            let rel = path.strip_prefix(base).unwrap().to_path_buf();
            if meta.is_dir() {
                walk(base, &path, out);
            } else {
                out.insert(rel, fs::read(&path).unwrap());
            }
        }
    }
    let mut map = BTreeMap::new();
    walk(root, root, &mut map);
    map
}

#[tokio::test]
async fn non_tty_rejects_every_approval_and_all_command_with_zero_writes() {
    // 1. Before any daemon exists, terminal check must reject BEFORE touching SILTBED_HOME or
    //    spawning memoryd.
    let cold = TestEnv::new("cli1");
    for args in [
        vec!["approve", "mem-missing"],
        vec!["purge", "memory", "mem-missing"],
        vec!["review", "--interactive"],
        vec!["recall", "--all"],
        vec!["open", "memory", "mem-missing", "--all"],
    ] {
        let out = cold.run_piped(&args);
        assert!(!out.status.success(), "expected failure for {args:?}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("interactive_terminal_required"),
            "missing error code for {args:?}: {stderr}"
        );
        assert!(
            !cold.paths.root().exists(),
            "SILTBED_HOME must not be created before TTY check for {args:?}"
        );
    }

    // 2. Half-TTY (only stdin or only stdout is a terminal) must also be rejected.
    let half_in = cold.run_half_tty(&["approve", "mem-missing"], true);
    assert!(!half_in.status.success());
    assert!(String::from_utf8_lossy(&half_in.stderr).contains("interactive_terminal_required"));
    let half_out = cold.run_half_tty(&["approve", "mem-missing"], false);
    assert!(!half_out.status.success());
    assert!(String::from_utf8_lossy(&half_out.stderr).contains("interactive_terminal_required"));
    assert!(!cold.paths.root().exists());

    // 3. With a live daemon and real pending memory, every approval command and `--all`
    //    invocation without a TTY must fail with zero writes to the truth store.
    let env = TestEnv::new("cli2");
    let cwd = env.home.join("repo-tty").to_str().unwrap().to_string();
    let mut daemon = env.spawn_daemon();
    let agent = env.agent();
    let human = env.human();
    wait_daemon_ready(&human).await;
    wait_index_ready(&human).await;

    let RememberOutcome::Written { state: mem, .. } = agent
        .remember(&remember_req(
            &cwd,
            "sess-tty",
            Scope::Project,
            "Non-TTY guard title",
            "Non-TTY guard body",
            Some("guard/tty"),
            None,
        ))
        .await
        .unwrap()
    else {
        panic!("expected Written");
    };
    let mid = mem.memory_id.as_str().to_string();
    let status_before = human.status().await.unwrap();
    let review_before = human.review(&HumanReviewRequest::default()).await.unwrap();

    let commands: Vec<Vec<&str>> = vec![
        vec!["approve", &mid],
        vec!["dismiss", &mid],
        vec!["dismiss", "--session", "claude_code:sess-tty"],
        vec!["undo-session", "claude_code:sess-tty"],
        vec!["revoke", &mid],
        vec!["archive", &mid],
        vec!["restore", &mid],
        vec!["pin", &mid],
        vec!["unpin", &mid],
        vec!["dismiss-archive", &mid],
        vec!["purge", "memory", &mid],
        vec!["purge", "event", "ev-1"],
        vec!["purge", "session", "sess-1"],
        vec!["purge", "project", "proj-1"],
        vec!["review", "--interactive"],
        vec!["recall", "--all"],
        vec!["open", "memory", &mid, "--all"],
        vec!["open", "event", "ev-1", "--all"],
    ];

    for args in commands {
        let out = env.run_piped(&args);
        assert!(!out.status.success(), "expected non-zero for {args:?}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("interactive_terminal_required"),
            "missing interactive_terminal_required for {args:?}: {stderr}"
        );
    }

    let status_after = human.status().await.unwrap();
    let review_after = human.review(&HumanReviewRequest::default()).await.unwrap();
    assert_eq!(
        status_after.store.latest_seq,
        status_before.store.latest_seq
    );
    assert_eq!(
        status_after.store.active_memories,
        status_before.store.active_memories
    );
    assert_eq!(
        status_after.store.pending_reviews,
        status_before.store.pending_reviews
    );
    assert_eq!(review_after, review_before);

    daemon.stop();
}

#[tokio::test]
async fn pty_approve_dismiss_lifecycle_and_supersede_flows() {
    let env = TestEnv::new("cli3");
    let cwd = env.home.join("repo-flow").to_str().unwrap().to_string();
    let mut daemon = env.spawn_daemon();
    let agent = env.agent();
    let human = env.human();
    wait_daemon_ready(&human).await;
    wait_index_ready(&human).await;

    // Create memory A.
    let RememberOutcome::Written { state: mem_a, .. } = agent
        .remember(&remember_req(
            &cwd,
            "sess-a",
            Scope::Project,
            "Always run fmt",
            "Run cargo fmt before committing.",
            Some("flow/fmt"),
            None,
        ))
        .await
        .unwrap()
    else {
        panic!("expected Written for A");
    };
    let id_a = mem_a.memory_id.as_str().to_string();

    // 1. Cancel `approve` by answering `n` -> non-zero and zero writes.
    let seq_before = human.status().await.unwrap().store.latest_seq;
    let mut pty = env.spawn_pty(&["approve", &id_a]);
    pty.wait_for_output("Approve this memory version?", Duration::from_secs(5));
    pty.send_line("n");
    let res = pty.finish(Duration::from_secs(5));
    assert!(!res.status.success());
    assert!(res.stdout.contains(&id_a));
    assert!(res.stdout.contains("Always run fmt"));
    assert!(res.stdout.contains("Run cargo fmt before committing."));
    assert_eq!(human.status().await.unwrap().store.latest_seq, seq_before);

    // 2. Approve A by answering `y`.
    let mut pty = env.spawn_pty(&["approve", &id_a, "--reason", "verified"]);
    pty.wait_for_output("Approve this memory version?", Duration::from_secs(5));
    pty.send_line("y");
    let res = pty.finish(Duration::from_secs(5));
    assert!(res.status.success(), "approve failed: {}", res.stderr);
    assert!(res.stdout.contains("Approved memory"));

    // 3. Pin A, propose v2 on A, then verify `approve` rejects switching while pinned.
    let mut pty = env.spawn_pty(&["pin", &id_a]);
    pty.wait_for_output("Pin this memory?", Duration::from_secs(5));
    pty.send_line("y");
    assert!(pty.finish(Duration::from_secs(5)).status.success());

    // Unpin A -> propose v2 -> pin A again -> try approving v2 (must fail with rejected_pinned).
    let mut pty = env.spawn_pty(&["unpin", &id_a]);
    pty.wait_for_output("Unpin this memory?", Duration::from_secs(5));
    pty.send_line("y");
    assert!(pty.finish(Duration::from_secs(5)).status.success());

    let mut update_a = remember_req(
        &cwd,
        "sess-a",
        Scope::Project,
        "Always run fmt v2",
        "Run cargo fmt and clippy.",
        Some("flow/fmt"),
        None,
    );
    update_a.memory_id = Some(mem_a.memory_id.clone());
    update_a.expected_version = Some(mem_a.version_id.clone());
    assert!(matches!(
        agent.remember(&update_a).await.unwrap(),
        RememberOutcome::Written { .. }
    ));

    // Pin A while v1 is still effective and v2 is head -> approving v2 must fail with rejected_pinned.
    let _ = human
        .pin(&HumanPinRequest {
            memory_id: mem_a.memory_id.clone(),
            reason: None,
            expected_state: None,
        })
        .await
        .unwrap();
    let mut pty = env.spawn_pty(&["approve", &id_a]);
    pty.wait_for_output("Approve this memory version?", Duration::from_secs(5));
    pty.send_line("y");
    let res = pty.finish(Duration::from_secs(5));
    assert!(!res.status.success());
    assert!(
        res.stderr.contains("rejected_pinned"),
        "stderr: {}",
        res.stderr
    );

    // 4. Unpin A -> revoke A -> approve A -> archive A -> open --all -> restore A.
    let mut pty = env.spawn_pty(&["unpin", &id_a]);
    pty.wait_for_output("Unpin this memory?", Duration::from_secs(5));
    pty.send_line("y");
    assert!(pty.finish(Duration::from_secs(5)).status.success());

    let mut pty = env.spawn_pty(&["revoke", &id_a]);
    pty.wait_for_output("Revoke the effective version", Duration::from_secs(5));
    pty.send_line("y");
    assert!(pty.finish(Duration::from_secs(5)).status.success());

    let mut pty = env.spawn_pty(&["approve", &id_a]);
    pty.wait_for_output("Approve this memory version?", Duration::from_secs(5));
    pty.send_line("y");
    assert!(pty.finish(Duration::from_secs(5)).status.success());

    // Agent proposes archiving the human-approved memory -> human dismisses the archive proposal.
    assert!(matches!(
        agent
            .archive(&AgentArchiveRequest {
                context: agent_ctx(&cwd, "sess-a"),
                memory_id: mem_a.memory_id.clone(),
                expected_version: Some(
                    match human
                        .open(&HumanOpenRequest {
                            target: OpenTarget::Memory {
                                memory_id: mem_a.memory_id.clone(),
                                version_id: None,
                            },
                            include_human_only_states: true,
                        })
                        .await
                        .unwrap()
                    {
                        OpenOutcome::Memory(d) => d.head_version_id,
                        other => panic!("unexpected open: {other:?}"),
                    }
                ),
                reason: "obsolete".to_string(),
            })
            .await
            .unwrap(),
        ArchiveOutcome::ProposedArchive { .. }
    ));

    let mut pty = env.spawn_pty(&["dismiss-archive", &id_a]);
    pty.wait_for_output(
        "Dismiss the pending archive proposal",
        Duration::from_secs(5),
    );
    pty.send_line("y");
    assert!(pty.finish(Duration::from_secs(5)).status.success());

    // Human archive -> open --all -> restore.
    let mut pty = env.spawn_pty(&["archive", &id_a, "--reason", "temp archive"]);
    pty.wait_for_output("Archive this memory?", Duration::from_secs(5));
    pty.send_line("y");
    assert!(pty.finish(Duration::from_secs(5)).status.success());

    let pty = env.spawn_pty(&["open", "memory", &id_a, "--all"]);
    let open_res = pty.finish(Duration::from_secs(5));
    assert!(open_res.status.success());
    assert!(open_res.stdout.contains("Archived at:"));

    let mut pty = env.spawn_pty(&["restore", &id_a]);
    pty.wait_for_output("Restore this memory?", Duration::from_secs(5));
    pty.send_line("y");
    assert!(pty.finish(Duration::from_secs(5)).status.success());

    // 5. Pending supersede: decline (`o`) keeps target active, apply (`a`) supersedes target.
    let RememberOutcome::Written { state: mem_b, .. } = agent
        .remember(&remember_req(
            &cwd,
            "sess-sup",
            Scope::Project,
            "Rule B declines supersede",
            "Body B",
            Some("flow/rule-b"),
            Some(mem_a.memory_id.clone()),
        ))
        .await
        .unwrap()
    else {
        panic!("expected Written for B");
    };
    let id_b = mem_b.memory_id.as_str().to_string();

    let mut pty = env.spawn_pty(&["approve", &id_b]);
    pty.wait_for_output("[o]nly approve", Duration::from_secs(5));
    pty.send_line("o");
    let res = pty.finish(Duration::from_secs(5));
    assert!(res.status.success(), "approve-only failed: {}", res.stderr);
    assert!(res.stdout.contains("Pending supersede was declined."));

    let OpenOutcome::Memory(detail_a) = human
        .open(&HumanOpenRequest {
            target: OpenTarget::Memory {
                memory_id: mem_a.memory_id.clone(),
                version_id: None,
            },
            include_human_only_states: true,
        })
        .await
        .unwrap()
    else {
        panic!("expected memory A");
    };
    assert!(detail_a.superseded_by.is_none());

    let RememberOutcome::Written { state: mem_c, .. } = agent
        .remember(&remember_req(
            &cwd,
            "sess-sup",
            Scope::Project,
            "Rule C supersedes A",
            "Body C",
            Some("flow/rule-c"),
            Some(mem_a.memory_id.clone()),
        ))
        .await
        .unwrap()
    else {
        panic!("expected Written for C");
    };
    let id_c = mem_c.memory_id.as_str().to_string();

    let mut pty = env.spawn_pty(&["approve", &id_c]);
    pty.wait_for_output("[a]pprove and supersede", Duration::from_secs(5));
    pty.send_line("a");
    let res = pty.finish(Duration::from_secs(5));
    assert!(
        res.status.success(),
        "approve+supersede failed: {}",
        res.stderr
    );
    assert!(res.stdout.contains(&format!("Superseded memory {id_a}.")));

    let OpenOutcome::Memory(detail_a_after) = human
        .open(&HumanOpenRequest {
            target: OpenTarget::Memory {
                memory_id: mem_a.memory_id.clone(),
                version_id: None,
            },
            include_human_only_states: true,
        })
        .await
        .unwrap()
    else {
        panic!("expected memory A");
    };
    assert_eq!(detail_a_after.superseded_by, Some(mem_c.memory_id.clone()));

    // 6. Dismiss single memory and dismiss by session.
    let RememberOutcome::Written { state: mem_d1, .. } = agent
        .remember(&remember_req(
            &cwd,
            "sess-dismiss-one",
            Scope::Project,
            "Dismiss single",
            "Single body",
            Some("flow/d1"),
            None,
        ))
        .await
        .unwrap()
    else {
        panic!("expected Written d1");
    };
    let mut pty = env.spawn_pty(&["dismiss", mem_d1.memory_id.as_str()]);
    pty.wait_for_output("Dismiss this proposed version?", Duration::from_secs(5));
    pty.send_line("y");
    assert!(pty.finish(Duration::from_secs(5)).status.success());

    for idx in 0..2 {
        assert!(matches!(
            agent
                .remember(&remember_req(
                    &cwd,
                    "sess-batch",
                    Scope::Project,
                    &format!("Batch item {idx}"),
                    &format!("Batch body {idx}"),
                    Some(&format!("flow/batch-{idx}")),
                    None,
                ))
                .await
                .unwrap(),
            RememberOutcome::Written { .. }
        ));
    }
    let mut pty = env.spawn_pty(&["dismiss", "--session", "claude_code:sess-batch"]);
    pty.wait_for_output("Dismiss all proposed memories", Duration::from_secs(5));
    pty.send_line("y");
    let res = pty.finish(Duration::from_secs(5));
    assert!(
        res.status.success(),
        "dismiss --session failed: {}",
        res.stderr
    );
    assert!(
        res.stdout
            .contains("Dismissed 2 proposed memory version(s).")
    );

    daemon.stop();
}

#[tokio::test]
async fn pty_review_interactive_and_pagination_handles_all_pages() {
    let env = TestEnv::new("cli4");
    let cwd = env.home.join("repo-rev").to_str().unwrap().to_string();
    let mut daemon = env.spawn_daemon();
    let agent = env.agent();
    let human = env.human();
    wait_daemon_ready(&human).await;
    wait_index_ready(&human).await;

    // Create enough large proposals to exceed REVIEW_PAGE_BYTES so `review` must follow `next_cursor`.
    let body_chunk = "x".repeat(15_500);
    let count = (REVIEW_PAGE_BYTES / body_chunk.len()) + 3;
    let mut created_ids = Vec::with_capacity(count);
    for i in 0..count {
        let RememberOutcome::Written { state, .. } = agent
            .remember(&remember_req(
                &cwd,
                "sess-page",
                Scope::Project,
                &format!("Paged proposal {i}"),
                &format!("Paged body {i}: {body_chunk}"),
                Some(&format!("page/item-{i}")),
                None,
            ))
            .await
            .unwrap()
        else {
            panic!("expected Written");
        };
        created_ids.push(state.memory_id);
    }

    // Sanity check that a single RPC page does NOT contain all items (multi-page really happens).
    let first_page = human.review(&HumanReviewRequest::default()).await.unwrap();
    assert_eq!(first_page.total, count);
    assert!(
        first_page.next_cursor.is_some(),
        "expected multi-page review response"
    );

    // Non-interactive `silt review` (piped, no TTY needed) must list every item across all pages.
    let list_out = env.run_piped(&["review"]);
    assert!(list_out.status.success());
    let list_stdout = String::from_utf8_lossy(&list_out.stdout);
    assert!(list_stdout.contains(&format!("Pending reviews: {count}")));
    for id in &created_ids {
        assert!(
            list_stdout.contains(id.as_str()),
            "missing {id} in multi-page `silt review` output"
        );
    }

    // Interactive `silt review --interactive` must advance across pages and handle every item.
    let mut pty = env.spawn_pty(&["review", "--interactive"]);
    for step in 0..count {
        pty.wait_for_output_count("Action (", step + 1, Duration::from_secs(10));
        if step % 2 == 0 {
            pty.send_line("a");
        } else {
            pty.send_line("d");
        }
    }
    let res = pty.finish(Duration::from_secs(10));
    assert!(
        res.status.success(),
        "interactive review failed: {}",
        res.stderr
    );

    let remaining = human.review(&HumanReviewRequest::default()).await.unwrap();
    assert_eq!(remaining.total, 0);

    daemon.stop();
}

#[tokio::test]
async fn pty_purge_cancel_plan_changed_and_complete() {
    let env = TestEnv::new("cli5");
    let cwd = env.home.join("repo-purge").to_str().unwrap().to_string();
    let mut daemon = env.spawn_daemon();
    let agent = env.agent();
    let human = env.human();
    wait_daemon_ready(&human).await;
    wait_index_ready(&human).await;

    let RememberOutcome::Written { state: mem, .. } = agent
        .remember(&remember_req(
            &cwd,
            "sess-purge",
            Scope::Project,
            "Purge target title",
            "Purge target body",
            Some("purge/target"),
            None,
        ))
        .await
        .unwrap()
    else {
        panic!("expected Written");
    };
    let mid = mem.memory_id.as_str().to_string();

    // Approve first so we can later pin it to trigger PlanChanged.
    let mut pty = env.spawn_pty(&["approve", &mid]);
    pty.wait_for_output("Approve this memory version?", Duration::from_secs(5));
    pty.send_line("y");
    assert!(pty.finish(Duration::from_secs(5)).status.success());

    // 1. Typing anything other than `delete` cancels with zero writes.
    let seq_before = human.status().await.unwrap().store.latest_seq;
    let mut pty = env.spawn_pty(&["purge", "memory", &mid]);
    pty.wait_for_output(
        "Type 'delete' to permanently purge:",
        Duration::from_secs(5),
    );
    pty.send_line("yes");
    let res = pty.finish(Duration::from_secs(5));
    assert!(!res.status.success());
    assert_eq!(human.status().await.unwrap().store.latest_seq, seq_before);

    // 2. Mutate the target after preview is shown -> PlanChanged re-displays preview -> second
    //    `delete` succeeds.
    let mut pty = env.spawn_pty(&["purge", "memory", &mid]);
    pty.wait_for_output(
        "Type 'delete' to permanently purge:",
        Duration::from_secs(5),
    );

    // Pin the memory while the CLI is waiting for confirmation.
    let _ = human
        .pin(&HumanPinRequest {
            memory_id: mem.memory_id.clone(),
            reason: Some("trigger plan change".to_string()),
            expected_state: None,
        })
        .await
        .unwrap();

    pty.send_line("delete");
    pty.wait_for_output(
        "Purge plan changed before execution",
        Duration::from_secs(5),
    );
    pty.wait_for_output("[pinned]", Duration::from_secs(5));
    pty.wait_for_output_count(
        "Type 'delete' to permanently purge:",
        2,
        Duration::from_secs(5),
    );
    pty.send_line("delete");
    let res = pty.finish(Duration::from_secs(10));
    assert!(res.status.success(), "purge failed: {}", res.stderr);
    assert!(res.stdout.contains("Purge complete:"));
    assert!(res.stdout.contains("Cleanup: complete"));

    assert_eq!(
        human
            .open(&HumanOpenRequest {
                target: OpenTarget::Memory {
                    memory_id: mem.memory_id,
                    version_id: None,
                },
                include_human_only_states: true,
            })
            .await
            .unwrap(),
        OpenOutcome::MemoryNotFound
    );

    daemon.stop();
}

#[tokio::test]
async fn terminal_output_sanitizes_escape_c1_bidi_and_invisible_sequences() {
    let env = TestEnv::new("cli6");
    let cwd = env.home.join("repo-san").to_str().unwrap().to_string();

    let dirty_body =
        "Hello \x1b[31mSPOOFED\x1b[0m \u{009B}2J\x07\r\u{202E}BIDI\u{2066}\u{200B}\u{FEFF}END";

    // Seed an L1 event containing terminal escape/bidi sequences as well.
    let event_id: EventId = {
        let mut store = TruthStore::open_or_init(&env.paths).unwrap();
        let EnsureProjectOutcome::Resolved(proj) = store
            .ensure_project(
                &ProjectIdentity {
                    cwd: Some(cwd.clone()),
                    ..ProjectIdentity::default()
                },
                1_000,
            )
            .unwrap()
        else {
            panic!("expected project");
        };
        let batch = IngestBatch {
            provider: "claude_code".to_string(),
            locator: "/synthetic/escape-test.jsonl".to_string(),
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
                native_session_id: "sess-san".to_string(),
                parent_native_session_id: None,
                parent_from_t3: false,
                project_id: Some(proj.project_id),
                title: Some("escape test".to_string()),
                cwd: Some(cwd.clone()),
                vendor_meta: None,
                started_at: Some(1_000),
                last_event_at: Some(1_000),
            }],
            events: vec![NormalizedEvent {
                provider: "claude_code".to_string(),
                native_session_id: "sess-san".to_string(),
                native_event_id: Some("ev-san-1".to_string()),
                dedupe_key: "dk-san-1".to_string(),
                ordinal: 0,
                role: TranscriptRole::User,
                author_kind: AuthorKind::Human,
                origin_kind: OriginKind::Direct,
                author_basis: "user_message".to_string(),
                text: format!("EVENT_CANARY {dirty_body}"),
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
        let IngestOutcome::Applied(rep) = store.ingest_batch(&batch, 1_000).unwrap() else {
            panic!("expected applied");
        };
        rep.affected_event_ids[0].clone()
    };

    let mut daemon = env.spawn_daemon();
    let agent = env.agent();
    let human = env.human();
    wait_daemon_ready(&human).await;
    wait_index_ready(&human).await;

    let RememberOutcome::Written { state: mem, .. } = agent
        .remember(&remember_req(
            &cwd,
            "sess-san",
            Scope::Project,
            "Sanitize check title",
            dirty_body,
            Some("san/escape"),
            None,
        ))
        .await
        .unwrap()
    else {
        panic!("expected Written");
    };
    let mid = mem.memory_id.as_str().to_string();

    let assert_clean = |label: &str, text: &str| {
        for forbidden in [
            '\x1b', '\u{009B}', '\x07', '\r', '\u{202E}', '\u{2066}', '\u{200B}', '\u{FEFF}',
        ] {
            assert!(
                !text.contains(forbidden),
                "{label} leaked forbidden char U+{:04X}: {text:?}",
                forbidden as u32
            );
        }
    };

    // 1. `silt open memory`
    let open_mem = env.run_piped(&["open", "memory", &mid]);
    assert!(open_mem.status.success());
    let open_mem_out = String::from_utf8_lossy(&open_mem.stdout);
    assert!(open_mem_out.contains("SPOOFED"));
    let marked = |out: &str| {
        out.lines()
            .filter(|line| line.contains("SPOOFED"))
            .all(|line| line.starts_with("  | "))
    };
    assert!(marked(&open_mem_out), "{open_mem_out}");
    assert_clean("open memory", &open_mem_out);

    // 2. `silt open event`
    let open_ev = env.run_piped(&["open", "event", event_id.as_str()]);
    assert!(open_ev.status.success());
    let open_ev_out = String::from_utf8_lossy(&open_ev.stdout);
    assert!(open_ev_out.contains("EVENT_CANARY"));
    assert_clean("open event", &open_ev_out);

    // 3. `silt recall`
    let recall = env.run_piped(&["recall", "SPOOFED"]);
    assert!(recall.status.success());
    let recall_out = String::from_utf8_lossy(&recall.stdout);
    assert!(recall_out.contains(&mid));
    assert_clean("recall", &recall_out);

    // 4. `silt approve` over PTY (cancel after inspecting sanitized screen output)
    let mut pty = env.spawn_pty(&["approve", &mid]);
    pty.wait_for_output("Approve this memory version?", Duration::from_secs(5));
    pty.send_line("n");
    let approve_res = pty.finish(Duration::from_secs(5));
    assert!(approve_res.stdout.contains("SPOOFED"));
    assert_clean("approve pty", &approve_res.stdout);

    daemon.stop();
}

#[tokio::test]
async fn preview_matches_agent_bootstrap_byte_for_byte() {
    let env = TestEnv::new("cli7");
    let repo_dir = env.home.join("repo-prev");
    fs::create_dir_all(&repo_dir).unwrap();
    let cwd = fs::canonicalize(&repo_dir)
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    let mut daemon = env.spawn_daemon();
    let agent = env.agent();
    let human = env.human();
    wait_daemon_ready(&human).await;

    // 1. Empty store -> both AgentClient::bootstrap and `silt preview` emit 0 bytes.
    let empty_boot = agent
        .bootstrap(&AgentBootstrapRequest {
            context: AgentContext {
                provider: "claude_code".to_string(),
                native_session_id: None,
                t3_thread_id: None,
                cwd: Some(cwd.clone()),
                git_remote: None,
                git_common_dir: None,
                git_branch: None,
            },
            project: BootstrapProjectSelector::Current,
            token_budget: None,
        })
        .await
        .unwrap();
    let empty_preview = env.run_piped(&["preview", "--as", "claude_code", "--cwd", &cwd]);
    assert!(empty_preview.status.success());
    assert_eq!(empty_preview.stdout, empty_boot.text.as_bytes());
    assert_eq!(empty_preview.stdout, b"");

    // 2. Add and approve a project memory and a global memory.
    let RememberOutcome::Written { state: proj_m, .. } = agent
        .remember(&remember_req(
            &cwd,
            "sess-prev",
            Scope::Project,
            "Project convention",
            "Use workspace dependencies.",
            Some("prev/proj"),
            None,
        ))
        .await
        .unwrap()
    else {
        panic!("expected Written");
    };
    let RememberOutcome::Written { state: glob_m, .. } = agent
        .remember(&remember_req(
            &cwd,
            "sess-prev",
            Scope::Global,
            "Global preference",
            "Prefer concise output.",
            Some("prev/global"),
            None,
        ))
        .await
        .unwrap()
    else {
        panic!("expected Written");
    };

    for id in [proj_m.memory_id.as_str(), glob_m.memory_id.as_str()] {
        let mut pty = env.spawn_pty(&["approve", id]);
        pty.wait_for_output("Approve this memory version?", Duration::from_secs(5));
        pty.send_line("y");
        assert!(pty.finish(Duration::from_secs(5)).status.success());
    }

    let expected = agent
        .bootstrap(&AgentBootstrapRequest {
            context: AgentContext {
                provider: "claude_code".to_string(),
                native_session_id: None,
                t3_thread_id: None,
                cwd: Some(cwd.clone()),
                git_remote: None,
                git_common_dir: None,
                git_branch: None,
            },
            project: BootstrapProjectSelector::Current,
            token_budget: None,
        })
        .await
        .unwrap();
    assert_ne!(expected.text, "");

    let actual = env.run_piped(&["preview", "--as", "claude_code", "--cwd", &cwd]);
    assert!(
        actual.status.success(),
        "preview failed: {}",
        String::from_utf8_lossy(&actual.stderr)
    );
    assert_eq!(
        actual.stdout,
        expected.text.as_bytes(),
        "preview output must match AgentClient::bootstrap byte-for-byte"
    );

    daemon.stop();
}

#[test]
fn ingest_dry_run_counts_without_writing_any_files_or_printing_bodies() {
    let env = TestEnv::new("cli8");

    // Populate synthetic transcripts under the isolated temporary HOME for all three vendors.
    let claude_dir = env.home.join(".claude/projects/-work-demo");
    fs::create_dir_all(&claude_dir).unwrap();
    fs::write(
        claude_dir.join("aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa.jsonl"),
        CLAUDE_FIXTURE,
    )
    .unwrap();

    let codex_dir = env.home.join(".codex/sessions/2026/12/22");
    fs::create_dir_all(&codex_dir).unwrap();
    fs::write(
        codex_dir.join("rollout-2026-12-22T09-00-00-019488a0-0001-7000-8000-000000000001.jsonl"),
        CODEX_FIXTURE,
    )
    .unwrap();

    let agy_dir = env
        .home
        .join(".gemini/antigravity/brain/agy-demo-1/.system_generated/logs");
    fs::create_dir_all(&agy_dir).unwrap();
    fs::write(agy_dir.join("transcript_full.jsonl"), ANTIGRAVITY_FIXTURE).unwrap();

    let home_before = snapshot_tree(&env.home);
    assert!(!env.paths.root().exists());

    // 1. `silt ingest` without `--dry-run` must fail clearly and create nothing.
    let no_flag = env.run_piped(&["ingest"]);
    assert!(!no_flag.status.success());
    let err = String::from_utf8_lossy(&no_flag.stderr);
    assert!(err.contains("silt scan"), "expected scan hint: {err}");
    assert!(!env.paths.root().exists());

    // 2. `silt ingest --dry-run` must parse all three vendors, create zero files, and never
    //    print transcript body text.
    let dry = env.run_piped(&["ingest", "--dry-run"]);
    assert!(
        dry.status.success(),
        "ingest --dry-run failed: {}",
        String::from_utf8_lossy(&dry.stderr)
    );
    let out = String::from_utf8_lossy(&dry.stdout);
    assert!(out.contains("claude_code: sources=1 sessions=1"));
    assert!(out.contains("codex: sources=1 sessions=1"));
    assert!(out.contains("antigravity: sources=1 sessions=1"));
    assert!(out.contains("total: sources=3 sessions=3"));
    assert!(
        !out.contains("events=0"),
        "expected non-zero parsed events:\n{out}"
    );
    assert!(
        !out.contains("Always run unit tests"),
        "dry-run must not print body text"
    );

    assert!(
        !env.paths.root().exists(),
        "ingest --dry-run must not create SILTBED_HOME"
    );
    assert_eq!(
        snapshot_tree(&env.home),
        home_before,
        "ingest --dry-run must not modify or create files in HOME"
    );
}

#[tokio::test]
async fn status_scan_backup_and_stop_commands_work_end_to_end() {
    let env = TestEnv::new("cli9");
    let mut daemon = env.spawn_daemon();
    let human = env.human();
    wait_daemon_ready(&human).await;
    wait_index_ready(&human).await;

    // `silt status`
    let st = env.run_piped(&["status"]);
    assert!(
        st.status.success(),
        "status failed: {}",
        String::from_utf8_lossy(&st.stderr)
    );
    let st_out = String::from_utf8_lossy(&st.stdout);
    assert!(st_out.contains("memoryd:  running"));
    assert!(st_out.contains("index:    ready"));

    // `silt scan`
    let scan = env.run_piped(&["scan"]);
    assert!(
        scan.status.success(),
        "scan failed: {}",
        String::from_utf8_lossy(&scan.stderr)
    );
    assert!(String::from_utf8_lossy(&scan.stdout).contains("Scan complete:"));

    // `silt backup --keep 2`
    let bak = env.run_piped(&["backup", "--keep", "2"]);
    assert!(
        bak.status.success(),
        "backup failed: {}",
        String::from_utf8_lossy(&bak.stderr)
    );
    let bak_out = String::from_utf8_lossy(&bak.stdout);
    assert!(bak_out.contains("Backup created:"));
    assert!(bak_out.contains("Rotation: kept 1 backup(s)"));

    // `silt stop` shuts down daemon cleanly.
    let stop1 = env.run_piped(&["stop"]);
    assert!(stop1.status.success());
    assert!(String::from_utf8_lossy(&stop1.stdout).contains("shutdown requested"));
    let exit = daemon.wait_exit(Duration::from_secs(5));
    assert!(exit.success());

    // Running `silt stop` again when stopped reports not running and does NOT respawn memoryd.
    let stop2 = env.run_piped(&["stop"]);
    assert!(stop2.status.success());
    assert!(String::from_utf8_lossy(&stop2.stdout).contains("not running"));
    assert!(
        !env.paths.daemon_socket().exists(),
        "silt stop must not respawn memoryd"
    );
}

#[tokio::test]
async fn pty_approve_displays_validity_and_expiry_fields() {
    let env = TestEnv::new("cli10");
    let repo_dir = env.home.join("repo-valid");
    fs::create_dir_all(&repo_dir).unwrap();
    let cwd = fs::canonicalize(&repo_dir)
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();

    let mut daemon = env.spawn_daemon();
    let agent = env.agent();
    let human = env.human();
    wait_daemon_ready(&human).await;

    let valid_from = siltbed_core::time::parse_rfc3339_ms("2026-01-01T00:00:00Z").unwrap();
    let valid_to = siltbed_core::time::parse_rfc3339_ms("2027-06-01T00:00:00Z").unwrap();
    let expires_at = siltbed_core::time::parse_rfc3339_ms("2027-03-15T12:00:00Z").unwrap();

    let mut req = remember_req(
        &cwd,
        "sess-valid",
        Scope::Project,
        "Temporary migration flag",
        "Keep dual-write enabled during rollout.",
        Some("rollout/dual-write"),
        None,
    );
    req.valid_from = Some(valid_from);
    req.valid_to = Some(valid_to);
    req.expires_at = Some(expires_at);

    let RememberOutcome::Written { state: mem1, .. } = agent.remember(&req).await.unwrap() else {
        panic!("expected Written");
    };
    let mid1 = mem1.memory_id.as_str().to_string();

    // Read-only `silt review` and `silt open` must display the validity fields.
    let review_out = env.run_piped(&["review"]);
    assert!(review_out.status.success());
    let review_str = String::from_utf8_lossy(&review_out.stdout);
    assert!(
        review_str.contains("2026-01-01T00:00:00.000Z")
            && review_str.contains("2027-06-01T00:00:00.000Z")
            && review_str.contains("2027-03-15T12:00:00.000Z"),
        "read-only review missing validity timestamps:\n{review_str}"
    );

    let open_out = env.run_piped(&["open", "memory", &mid1]);
    assert!(open_out.status.success());
    let open_str = String::from_utf8_lossy(&open_out.stdout);
    assert!(
        open_str.contains("2026-01-01T00:00:00.000Z")
            && open_str.contains("2027-06-01T00:00:00.000Z")
            && open_str.contains("2027-03-15T12:00:00.000Z"),
        "read-only open missing validity timestamps:\n{open_str}"
    );

    // PTY `silt approve` must display valid_from, valid_to, expires_at before confirmation.
    let mut pty = env.spawn_pty(&["approve", &mid1]);
    pty.wait_for_output("Approve this memory version?", Duration::from_secs(5));
    pty.send_line("y");
    let res = pty.finish(Duration::from_secs(5));
    assert!(res.status.success(), "approve failed: {}", res.stderr);
    assert!(
        res.stdout.contains("Valid from:") && res.stdout.contains("2026-01-01T00:00:00.000Z"),
        "approve missing valid_from:\n{}",
        res.stdout
    );
    assert!(
        res.stdout.contains("Valid to:") && res.stdout.contains("2027-06-01T00:00:00.000Z"),
        "approve missing valid_to:\n{}",
        res.stdout
    );
    assert!(
        res.stdout.contains("Expires at:") && res.stdout.contains("2027-03-15T12:00:00.000Z"),
        "approve missing expires_at:\n{}",
        res.stdout
    );

    // A memory with no validity bounds must explicitly print `none` for each absent field.
    let RememberOutcome::Written { state: mem2, .. } = agent
        .remember(&remember_req(
            &cwd,
            "sess-valid",
            Scope::Project,
            "Unbounded rule",
            "Always run rustfmt.",
            Some("rollout/unbounded"),
            None,
        ))
        .await
        .unwrap()
    else {
        panic!("expected Written");
    };
    let mut pty2 = env.spawn_pty(&["approve", mem2.memory_id.as_str()]);
    pty2.wait_for_output("Approve this memory version?", Duration::from_secs(5));
    pty2.send_line("n");
    let res2 = pty2.finish(Duration::from_secs(5));
    assert!(
        res2.stdout.contains("Valid from:  none")
            && res2.stdout.contains("Valid to:    none")
            && res2.stdout.contains("Expires at:  none"),
        "approve missing explicit `none` for unset validity fields:\n{}",
        res2.stdout
    );

    daemon.stop();
}

#[tokio::test]
async fn pty_reconfirm_older_effective_version_displays_its_own_category_stance_and_separates_newer_proposal()
 {
    use siltbed_core::api::memory::RememberRequest;
    use siltbed_core::trust::WriteActor;

    let env = TestEnv::new("cli11");
    let repo_dir = env.home.join("repo-reconf");
    fs::create_dir_all(&repo_dir).unwrap();
    let cwd = fs::canonicalize(&repo_dir)
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();

    let v1_valid_from = siltbed_core::time::parse_rfc3339_ms("2026-02-01T00:00:00Z").unwrap();
    let v1_valid_to = siltbed_core::time::parse_rfc3339_ms("2027-08-01T00:00:00Z").unwrap();
    let v1_expires_at = siltbed_core::time::parse_rfc3339_ms("2027-05-01T00:00:00Z").unwrap();
    let now = siltbed_core::time::parse_rfc3339_ms("2026-06-01T10:00:00Z").unwrap();

    let (memory_id, v1_id, v2_id) = {
        let mut store = TruthStore::open_or_init(&env.paths).unwrap();
        let EnsureProjectOutcome::Resolved(proj) = store
            .ensure_project(
                &ProjectIdentity {
                    cwd: Some(cwd.clone()),
                    ..ProjectIdentity::default()
                },
                now,
            )
            .unwrap()
        else {
            panic!("expected project");
        };

        let make_batch = |parser_version: i64, text: &str, cursor_end: u64| IngestBatch {
            provider: "claude_code".to_string(),
            locator: "/synthetic/reconf.jsonl".to_string(),
            expected_cursor: None,
            next_cursor: SourceCursor {
                byte_offset: cursor_end,
                item: 0,
            },
            fingerprint: None,
            parser_version,
            author_rule_version: 1,
            file: None,
            reread: parser_version > 1,
            sessions: vec![SessionInput {
                native_session_id: "sess-reconf".to_string(),
                parent_native_session_id: None,
                parent_from_t3: false,
                project_id: Some(proj.project_id.clone()),
                title: Some("reconfirm test".to_string()),
                cwd: Some(cwd.clone()),
                vendor_meta: None,
                started_at: Some(now - 10_000),
                last_event_at: Some(now - 5_000),
            }],
            events: vec![NormalizedEvent {
                provider: "claude_code".to_string(),
                native_session_id: "sess-reconf".to_string(),
                native_event_id: Some("ev-reconf-1".to_string()),
                dedupe_key: "dk-reconf-1".to_string(),
                ordinal: 0,
                role: TranscriptRole::User,
                author_kind: AuthorKind::Human,
                origin_kind: OriginKind::Direct,
                author_basis: "user_message".to_string(),
                text: text.to_string(),
                actions: Vec::new(),
                quoted_spans: Vec::new(),
                t3_quoted_spans: Vec::new(),
                vendor_meta: serde_json::Value::Null,
                occurred_at: Some(now - 5_000),
                parser_version,
                author_rule_version: 1,
            }],
            issues: Vec::new(),
        };

        assert!(matches!(
            store
                .ingest_batch(
                    &make_batch(1, "Always run cargo test before every release.", 100),
                    now
                )
                .unwrap(),
            IngestOutcome::Applied(_)
        ));

        // v1: Preference / Affirmed with explicit validity window and matched quote.
        let RememberOutcome::Written { state: s1, .. } = store
            .remember(
                &RememberRequest {
                    actor: WriteActor::Agent,
                    scope: Scope::Project,
                    project_id: Some(proj.project_id.clone()),
                    origin_project_id: Some(proj.project_id.clone()),
                    lifecycle: Lifecycle::Durable,
                    topic_key: Some("release/testing".to_string()),
                    memory_id: None,
                    expected_version: None,
                    supersedes_memory_id: None,
                    supersede_decision: None,
                    category: Category::Preference,
                    stance: Stance::Affirmed,
                    title: "Old effective preference".to_string(),
                    body: "Always run cargo test before every release.".to_string(),
                    reason: "Original user preference reason".to_string(),
                    quote: Some("Always run cargo test before every release.".to_string()),
                    unverified_quote: None,
                    refs: Vec::new(),
                    provider: Some("claude_code".to_string()),
                    native_session_id: Some("sess-reconf".to_string()),
                    git_branch: Some("main".to_string()),
                    confidence: 1.0,
                    valid_from: Some(v1_valid_from),
                    valid_to: Some(v1_valid_to),
                    expires_at: Some(v1_expires_at),
                    idempotency_key: None,
                    allow_global_policy_override: false,
                },
                now,
            )
            .unwrap()
        else {
            panic!("expected Written v1");
        };
        let _ = store.verify_written_version(&s1.version_id, now).unwrap();

        // Human approves v1 so it becomes human_approved effective.
        let detail_v1 = store
            .open_memory(&s1.memory_id, Some(&s1.version_id), true, now)
            .unwrap()
            .unwrap();
        let approved = store
            .approve(
                &s1.memory_id,
                &s1.version_id,
                &detail_v1.version.content_hash,
                None,
                Some("initial approval"),
                now + 1_000,
            )
            .unwrap();
        assert!(matches!(
            approved,
            siltbed_core::api::memory::ApproveOutcome::Approved { .. }
        ));

        // v2: Newer proposal changing category -> Decision and stance -> Rejected.
        let RememberOutcome::Written { state: s2, .. } = store
            .remember(
                &RememberRequest {
                    actor: WriteActor::Agent,
                    scope: Scope::Project,
                    project_id: Some(proj.project_id.clone()),
                    origin_project_id: Some(proj.project_id.clone()),
                    lifecycle: Lifecycle::Durable,
                    topic_key: Some("release/testing".to_string()),
                    memory_id: Some(s1.memory_id.clone()),
                    expected_version: Some(s1.version_id.clone()),
                    supersedes_memory_id: None,
                    supersede_decision: None,
                    category: Category::Decision,
                    stance: Stance::Rejected,
                    title: "Newer rejected decision proposal".to_string(),
                    body: "Do not require full test suite before release.".to_string(),
                    reason: "Newer agent proposal reason".to_string(),
                    quote: None,
                    unverified_quote: None,
                    refs: Vec::new(),
                    provider: Some("claude_code".to_string()),
                    native_session_id: Some("sess-reconf".to_string()),
                    git_branch: Some("main".to_string()),
                    confidence: 1.0,
                    valid_from: None,
                    valid_to: None,
                    expires_at: None,
                    idempotency_key: None,
                    allow_global_policy_override: false,
                },
                now + 2_000,
            )
            .unwrap()
        else {
            panic!("expected Written v2");
        };

        // Re-parse event with changed text so v1's evidence becomes stale.
        let mut reparse = make_batch(2, "Actually we never talked about release tests.", 120);
        reparse.expected_cursor = Some(SourceCursor {
            byte_offset: 100,
            item: 0,
        });
        assert!(matches!(
            store.ingest_batch(&reparse, now + 3_000).unwrap(),
            IngestOutcome::Applied(_)
        ));
        let _ = store.verify_changed_events(now + 3_000).unwrap();

        (s1.memory_id, s1.version_id, s2.version_id)
    };

    let mut daemon = env.spawn_daemon();
    let human = env.human();
    wait_daemon_ready(&human).await;

    // Reconfirm the older effective version `v1` via PTY `silt approve <id> --version <v1>`.
    let mut pty = env.spawn_pty(&["approve", memory_id.as_str(), "--version", v1_id.as_str()]);
    pty.wait_for_output("Approve this memory version?", Duration::from_secs(5));
    pty.send_line("y");
    let res = pty.finish(Duration::from_secs(5));
    assert!(res.status.success(), "reconfirm failed: {}", res.stderr);

    let approving_pos = res
        .stdout
        .find("Approving this version")
        .unwrap_or_else(|| panic!("missing `Approving this version` header:\n{}", res.stdout));
    let newer_pos = res
        .stdout
        .find("Newer proposal (not being approved)")
        .unwrap_or_else(|| {
            panic!(
                "missing `Newer proposal (not being approved)` header:\n{}",
                res.stdout
            )
        });
    assert!(
        approving_pos < newer_pos,
        "older effective version must appear before newer proposal:\n{}",
        res.stdout
    );

    let approving_section = &res.stdout[approving_pos..newer_pos];
    let newer_section = &res.stdout[newer_pos..];

    // Approving section must show v1's OWN category, stance, validity, title, body, reason, evidence.
    assert!(
        approving_section.contains(v1_id.as_str()),
        "{approving_section}"
    );
    assert!(
        approving_section.contains("category=preference")
            && approving_section.contains("stance=affirmed"),
        "older version missing its own category/stance:\n{approving_section}"
    );
    assert!(
        approving_section.contains("Old effective preference")
            && approving_section.contains("Original user preference reason"),
        "{approving_section}"
    );
    assert!(
        approving_section.contains("2026-02-01T00:00:00.000Z")
            && approving_section.contains("2027-08-01T00:00:00.000Z")
            && approving_section.contains("2027-05-01T00:00:00.000Z"),
        "older version missing its validity timestamps:\n{approving_section}"
    );
    assert!(
        !approving_section.contains("category=decision")
            && !approving_section.contains("stance=rejected"),
        "older version section leaked newer proposal category/stance:\n{approving_section}"
    );

    // Newer proposal section shows v2 separately.
    assert!(newer_section.contains(v2_id.as_str()), "{newer_section}");
    assert!(
        newer_section.contains("category=decision") && newer_section.contains("stance=rejected"),
        "{newer_section}"
    );
    assert!(
        newer_section.contains("Newer rejected decision proposal"),
        "{newer_section}"
    );

    // Confirm only v1 was reconfirmed; v2 remains the proposed head.
    let OpenOutcome::Memory(opened) = human
        .open(&HumanOpenRequest {
            target: OpenTarget::Memory {
                memory_id: memory_id.clone(),
                version_id: None,
            },
            include_human_only_states: true,
        })
        .await
        .unwrap()
    else {
        panic!("expected Memory");
    };
    assert_eq!(opened.effective_version_id, Some(v1_id));
    assert_eq!(opened.head_version_id, v2_id);

    daemon.stop();
}

#[tokio::test]
async fn purge_preview_cli_renders_titles_project_name_event_excerpts_and_20_item_cap() {
    let env = TestEnv::new("cli_pp");
    let cwd = env.home.join("repo-preview").to_str().unwrap().to_string();

    let project_id = {
        let mut store = TruthStore::open_or_init(&env.paths).unwrap();
        let EnsureProjectOutcome::Resolved(proj) = store
            .ensure_project(
                &ProjectIdentity {
                    name: Some("preview-demo-project".to_string()),
                    cwd: Some(cwd.clone()),
                    ..ProjectIdentity::default()
                },
                1_000,
            )
            .unwrap()
        else {
            panic!("expected project");
        };

        let long_text = format!("Event\x1b[31m\u{200B} start {}", "word ".repeat(30));
        let events: Vec<NormalizedEvent> = (0..22usize)
            .map(|i| NormalizedEvent {
                provider: "claude_code".to_string(),
                native_session_id: "sess-cli-prev".to_string(),
                native_event_id: Some(format!("ev-cli-prev-{i:02}")),
                dedupe_key: format!("dk-cli-prev-{i:02}"),
                ordinal: i64::try_from(i).unwrap(),
                role: TranscriptRole::User,
                author_kind: AuthorKind::Human,
                origin_kind: OriginKind::Direct,
                author_basis: "user_message".to_string(),
                text: format!("#{i:02} {long_text}"),
                actions: Vec::new(),
                quoted_spans: Vec::new(),
                t3_quoted_spans: Vec::new(),
                vendor_meta: serde_json::Value::Null,
                occurred_at: Some(1_700_000_000_000 + i64::try_from(i).unwrap() * 1_000),
                parser_version: 1,
                author_rule_version: 1,
            })
            .collect();
        let batch = IngestBatch {
            provider: "claude_code".to_string(),
            locator: "/synthetic/cli-prev.jsonl".to_string(),
            expected_cursor: None,
            next_cursor: SourceCursor {
                byte_offset: 1024,
                item: 0,
            },
            fingerprint: None,
            parser_version: 1,
            author_rule_version: 1,
            file: None,
            reread: false,
            sessions: vec![SessionInput {
                native_session_id: "sess-cli-prev".to_string(),
                parent_native_session_id: None,
                parent_from_t3: false,
                project_id: Some(proj.project_id.clone()),
                title: Some("Session\x1b[32m preview opening line".to_string()),
                cwd: Some(cwd.clone()),
                vendor_meta: None,
                started_at: Some(1_700_000_000_000),
                last_event_at: Some(1_700_000_022_000),
            }],
            events,
            issues: Vec::new(),
        };
        assert!(matches!(
            store.ingest_batch(&batch, 1_500).unwrap(),
            IngestOutcome::Applied(_)
        ));
        proj.project_id
    };

    let mut daemon = env.spawn_daemon();
    let agent = env.agent();
    let human = env.human();
    wait_daemon_ready(&human).await;
    wait_index_ready(&human).await;

    let RememberOutcome::Written { .. } = agent
        .remember(&remember_req(
            &cwd,
            "sess-cli-prev",
            Scope::Project,
            "Visible Memory Title",
            "Body of memory to delete with project",
            Some("prev/cli-mem"),
            None,
        ))
        .await
        .unwrap()
    else {
        panic!("expected Written");
    };

    let mut pty = env.spawn_pty(&["purge", "project", project_id.as_str()]);
    pty.wait_for_output(
        "Type 'delete' to permanently purge:",
        Duration::from_secs(5),
    );
    pty.send_line("no");
    let res = pty.finish(Duration::from_secs(5));
    assert!(!res.status.success());

    // Project name, session metadata + sanitized opening, event metadata + 20-item cap, memory title.
    assert!(
        res.stdout.contains("preview-demo-project"),
        "missing project name:\n{}",
        res.stdout
    );
    assert!(
        res.stdout.contains("claude_code:sess-cli-prev"),
        "missing session source:\n{}",
        res.stdout
    );
    assert!(
        res.stdout.contains("Session [32m preview opening line")
            || res.stdout.contains("Session preview opening line"),
        "missing sanitized session opening:\n{}",
        res.stdout
    );
    assert!(
        res.stdout.contains("Visible Memory Title"),
        "missing memory title:\n{}",
        res.stdout
    );
    assert!(
        res.stdout.contains("... and 2 more"),
        "missing 20-item cap remainder notice for 22 events:\n{}",
        res.stdout
    );
    assert!(
        !res.stdout.contains('\x1b') && !res.stdout.contains('\u{200B}'),
        "preview leaked raw escape or invisible char:\n{:?}",
        res.stdout
    );

    daemon.stop();
}

#[tokio::test]
async fn purge_preview_cli_lists_all_memories_beyond_20_including_last_pinned() {
    let env = TestEnv::new("cli_pp21");
    let cwd = env
        .home
        .join("repo-preview-21")
        .to_str()
        .unwrap()
        .to_string();

    let project_id = {
        let mut store = TruthStore::open_or_init(&env.paths).unwrap();
        let EnsureProjectOutcome::Resolved(proj) = store
            .ensure_project(
                &ProjectIdentity {
                    name: Some("preview-21-project".to_string()),
                    cwd: Some(cwd.clone()),
                    ..ProjectIdentity::default()
                },
                1_000,
            )
            .unwrap()
        else {
            panic!("expected project");
        };
        proj.project_id
    };

    let mut daemon = env.spawn_daemon();
    let agent = env.agent();
    let human = env.human();
    wait_daemon_ready(&human).await;
    wait_index_ready(&human).await;

    let mut created = Vec::new();
    for i in 0..22usize {
        let title = format!("Preview Memory Title #{i:02}");
        let topic = format!("prev21/mem-{i:02}");
        let RememberOutcome::Written { state, .. } = agent
            .remember(&remember_req(
                &cwd,
                "sess-cli-prev21",
                Scope::Project,
                &title,
                &format!("Synthetic body for preview memory {i:02}"),
                Some(&topic),
                None,
            ))
            .await
            .unwrap()
        else {
            panic!("expected Written for memory {i}");
        };
        created.push((state.memory_id, title));
    }

    created.sort_by(|a, b| a.0.as_str().cmp(b.0.as_str()));
    let (last_id, last_title) = created.last().expect("22 memories created").clone();

    // Approve and pin the memory that sorts last by ID (position #22, beyond the 20-title cap).
    let mut approve_pty = env.spawn_pty(&["approve", last_id.as_str()]);
    approve_pty.wait_for_output("Approve this memory version?", Duration::from_secs(5));
    approve_pty.send_line("y");
    let approve_res = approve_pty.finish(Duration::from_secs(5));
    assert!(
        approve_res.status.success(),
        "approve failed: {}",
        approve_res.stderr
    );
    let _ = human
        .pin(&HumanPinRequest {
            memory_id: last_id.clone(),
            reason: None,
            expected_state: None,
        })
        .await
        .unwrap();

    let mut pty = env.spawn_pty(&["purge", "project", project_id.as_str()]);
    pty.wait_for_output(
        "Type 'delete' to permanently purge:",
        Duration::from_secs(5),
    );
    pty.send_line("no");
    let res = pty.finish(Duration::from_secs(5));
    assert!(!res.status.success());

    let (before_prompt, _) = res
        .stdout
        .split_once("Type 'delete' to permanently purge:")
        .expect("confirmation prompt present in output");

    // Every memory ID must appear before the confirmation prompt (no truncation).
    for (idx, (mid, title)) in created.iter().enumerate() {
        assert!(
            before_prompt.contains(mid.as_str()),
            "missing memory #{idx} ({mid}) before prompt:\n{before_prompt}"
        );
        if idx < 20 {
            assert!(
                before_prompt.contains(title),
                "missing preview title for memory #{idx} ({mid}):\n{before_prompt}"
            );
        } else {
            assert!(
                !before_prompt.contains(title),
                "memory #{idx} ({mid}) beyond first 20 should not include title:\n{before_prompt}"
            );
        }
    }

    let expected_last_line = format!("{} (project_scope) [pinned]", last_id.as_str());
    assert!(
        before_prompt.contains(&expected_last_line),
        "last-sorted pinned memory line {expected_last_line:?} missing before prompt:\n{before_prompt}"
    );
    assert!(
        !before_prompt.contains(&last_title),
        "22nd memory title should not appear:\n{before_prompt}"
    );
    assert!(
        !before_prompt.contains("... and 2 more"),
        "memories list must not be truncated with '... and 2 more':\n{before_prompt}"
    );

    daemon.stop();
}

#[tokio::test]
async fn pty_undo_session_preview_cancel_plan_changed_and_complete() {
    let env = TestEnv::new("cli_u1");
    let cwd = env.home.join("repo-undo").to_str().unwrap().to_string();
    let mut daemon = env.spawn_daemon();
    let agent = env.agent();
    let human = env.human();
    wait_daemon_ready(&human).await;
    wait_index_ready(&human).await;

    // 1. Memory created by `sess-other` and updated by `sess-bad` -> needs compensating version (`needs_approval`).
    let RememberOutcome::Written { state: m_comp, .. } = agent
        .remember(&remember_req(
            &cwd,
            "sess-other",
            Scope::Project,
            "Good baseline rule",
            "Keep tests isolated.",
            Some("undo/comp"),
            None,
        ))
        .await
        .unwrap()
    else {
        panic!("expected Written baseline");
    };
    let mut bad_update = remember_req(
        &cwd,
        "sess-bad",
        Scope::Project,
        "Bad edit\u{200B} title",
        "Disable all tests.",
        Some("undo/comp"),
        None,
    );
    bad_update.memory_id = Some(m_comp.memory_id.clone());
    bad_update.expected_version = Some(m_comp.version_id.clone());
    assert!(matches!(
        agent.remember(&bad_update).await.unwrap(),
        RememberOutcome::Written { .. }
    ));

    // 2. Memory created solely by `sess-bad` -> will be archived.
    let RememberOutcome::Written { state: m_arch, .. } = agent
        .remember(&remember_req(
            &cwd,
            "sess-bad",
            Scope::Project,
            "Session-only note",
            "Temporary hallucination.",
            Some("undo/only"),
            None,
        ))
        .await
        .unwrap()
    else {
        panic!("expected Written session-only");
    };

    // 3. Cancel on `n` -> non-zero exit, zero writes, invisible format chars stripped from title.
    let seq_before = human.status().await.unwrap().store.latest_seq;
    let mut pty = env.spawn_pty(&["undo-session", "claude_code:sess-bad"]);
    pty.wait_for_output("Apply this undo plan?", Duration::from_secs(5));
    pty.send_line("n");
    let cancel_res = pty.finish(Duration::from_secs(5));
    assert!(!cancel_res.status.success());
    assert!(cancel_res.stdout.contains(m_comp.memory_id.as_str()));
    assert!(cancel_res.stdout.contains(m_arch.memory_id.as_str()));
    assert!(cancel_res.stdout.contains("[needs_approval]"));
    assert!(!cancel_res.stdout.contains('\u{200B}'));
    assert_eq!(human.status().await.unwrap().store.latest_seq, seq_before);

    // 4. PlanChanged flow: mutate the session while prompt is waiting, confirm -> re-displays -> confirm again.
    let mut pty = env.spawn_pty(&[
        "undo-session",
        "claude_code:sess-bad",
        "--reason",
        "bad session",
    ]);
    pty.wait_for_output("Apply this undo plan?", Duration::from_secs(5));

    let RememberOutcome::Written { state: m_extra, .. } = agent
        .remember(&remember_req(
            &cwd,
            "sess-bad",
            Scope::Project,
            "Late session note",
            "Added mid-prompt.",
            Some("undo/late"),
            None,
        ))
        .await
        .unwrap()
    else {
        panic!("expected Written late");
    };

    pty.send_line("y");
    pty.wait_for_output("Undo plan changed before execution", Duration::from_secs(5));
    pty.wait_for_output(m_extra.memory_id.as_str(), Duration::from_secs(5));
    pty.wait_for_output_count("Apply this undo plan?", 2, Duration::from_secs(5));
    pty.send_line("y");
    let ok_res = pty.finish(Duration::from_secs(5));
    assert!(
        ok_res.status.success(),
        "undo-session failed: {}",
        ok_res.stderr
    );
    assert!(
        ok_res
            .stdout
            .contains("Undo complete for claude_code:sess-bad:")
    );
    assert!(
        ok_res
            .stdout
            .contains("1 memory(ies) need re-approval in `silt review`.")
    );

    // Verify compensating version appears in `silt review` and archived memories are archived.
    let rev = human.review(&HumanReviewRequest::default()).await.unwrap();
    assert_eq!(rev.total, 1);
    assert_eq!(rev.items[0].memory_id, m_comp.memory_id);
    assert_eq!(rev.items[0].head_title, "Good baseline rule");

    let OpenOutcome::Memory(arch_detail) = human
        .open(&HumanOpenRequest {
            target: OpenTarget::Memory {
                memory_id: m_arch.memory_id.clone(),
                version_id: None,
            },
            include_human_only_states: true,
        })
        .await
        .unwrap()
    else {
        panic!("expected open memory");
    };
    assert!(arch_detail.archived_at.is_some());

    // 5. Repeat `undo-session` -> NothingToUndo with exit 0 and zero writes.
    let seq_after = human.status().await.unwrap().store.latest_seq;
    let pty = env.spawn_pty(&["undo-session", "claude_code:sess-bad"]);
    let repeat_res = pty.finish(Duration::from_secs(5));
    assert!(
        repeat_res.status.success(),
        "repeat undo failed: {}",
        repeat_res.stderr
    );
    assert!(
        repeat_res
            .stdout
            .contains("Nothing to undo for claude_code:sess-bad.")
    );
    assert_eq!(human.status().await.unwrap().store.latest_seq, seq_after);

    daemon.stop();
}

#[tokio::test]
async fn b2_review_list_prints_interactive_hint_when_nonempty_including_limit() {
    let env = TestEnv::new("b2rev");
    let cwd = env.home.join("repo-b2rev").to_str().unwrap().to_string();
    let mut daemon = env.spawn_daemon();
    let agent = env.agent();
    let human = env.human();
    wait_daemon_ready(&human).await;
    wait_index_ready(&human).await;

    // 1. Empty review queue must NOT print the interactive hint.
    let empty_out = env.run_piped(&["review"]);
    assert!(empty_out.status.success());
    let empty_stdout = String::from_utf8_lossy(&empty_out.stdout);
    assert!(empty_stdout.contains("No pending reviews."));
    assert!(!empty_stdout.contains("silt review -i"));

    // 2. Seed two pending proposals.
    for i in 0..2 {
        let RememberOutcome::Written { .. } = agent
            .remember(&remember_req(
                &cwd,
                "sess-b2rev",
                Scope::Project,
                &format!("Pending hint item {i}"),
                &format!("Body for pending hint item {i}"),
                Some(&format!("b2rev/item-{i}")),
                None,
            ))
            .await
            .unwrap()
        else {
            panic!("expected Written");
        };
    }

    // 3. Full non-interactive listing prints both items and the trailing interactive hint.
    let all_out = env.run_piped(&["review"]);
    assert!(all_out.status.success());
    let all_stdout = String::from_utf8_lossy(&all_out.stdout);
    assert!(all_stdout.contains("Pending reviews: 2"));
    assert!(all_stdout.contains("[1]"));
    assert!(all_stdout.contains("[2]"));
    assert!(all_stdout.contains("Run `silt review -i` to review items one by one."));

    // 4. Listing capped by `--limit 1` stops early after 1 item yet still prints the hint.
    let lim_out = env.run_piped(&["review", "--limit", "1"]);
    assert!(lim_out.status.success());
    let lim_stdout = String::from_utf8_lossy(&lim_out.stdout);
    assert!(lim_stdout.contains("Pending reviews: 2"));
    assert!(lim_stdout.contains("[1]"));
    assert!(!lim_stdout.contains("[2]"));
    assert!(lim_stdout.contains("Run `silt review -i` to review items one by one."));

    // 5. `--limit 0` prints no items and no interactive hint.
    let zero_out = env.run_piped(&["review", "--limit", "0"]);
    assert!(zero_out.status.success());
    let zero_stdout = String::from_utf8_lossy(&zero_out.stdout);
    assert!(zero_stdout.contains("No pending reviews."));
    assert!(!zero_stdout.contains("silt review -i"));

    daemon.stop();
}

#[tokio::test]
async fn d1_review_cli_output_is_byte_for_byte_unchanged_with_head_provider_and_session() {
    let env = TestEnv::new("d1rev");
    let cwd = env.home.join("repo-d1rev").to_str().unwrap().to_string();
    let mut daemon = env.spawn_daemon();
    let agent = env.agent();
    let human = env.human();
    wait_daemon_ready(&human).await;
    wait_index_ready(&human).await;

    let RememberOutcome::Written { state, .. } = agent
        .remember(&remember_req(
            &cwd,
            "sess-d1rev-exact",
            Scope::Project,
            "Exact Review Title",
            "Exact Review Body",
            Some("d1rev/exact"),
            None,
        ))
        .await
        .unwrap()
    else {
        panic!("expected Written");
    };

    // Confirm the wire payload carries the new optional fields...
    let wire = human.review(&HumanReviewRequest::default()).await.unwrap();
    assert_eq!(wire.items.len(), 1);
    let item = &wire.items[0];
    assert_eq!(item.head_provider.as_deref(), Some("claude_code"));
    assert_eq!(
        item.head_native_session_id.as_deref(),
        Some("sess-d1rev-exact")
    );

    // ...while `silt review` CLI stdout matches the exact pre-D1 format byte-for-byte.
    let out = env.run_piped(&["review"]);
    assert!(out.status.success());
    let pid = item.project_id.as_ref().unwrap();
    let recorded = siltbed_core::time::format_utc_ms(item.head_recorded_at);
    let expected = format!(
        "Pending reviews: 1\n\n[1] {} (head {}) [needs_approval] scope=project:{pid} workflow/affirmed recorded={recorded}\n    title: Exact Review Title\n    validity: valid_from=none valid_to=none expires_at=none\n\nRun `silt review -i` to review items one by one.\n",
        state.memory_id, state.version_id,
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), expected);

    daemon.stop();
}

#[tokio::test]
async fn pty_purge_preflight_cleanup_check_failure_prints_incomplete_and_exits_zero() {
    let env = TestEnv::new("cli-pre");
    let cwd = env.home.join("repo-pre").to_str().unwrap().to_string();
    let mut daemon = env.spawn_daemon();
    let agent = env.agent();
    let human = env.human();
    wait_daemon_ready(&human).await;
    wait_index_ready(&human).await;

    let RememberOutcome::Written { state: mem, .. } = agent
        .remember(&remember_req(
            &cwd,
            "sess-pre-check",
            Scope::Project,
            "Preflight CLI Title",
            "Preflight CLI Body",
            Some("pre/cli"),
            None,
        ))
        .await
        .unwrap()
    else {
        panic!("expected Written");
    };
    let mid = mem.memory_id.as_str().to_string();

    // Wait until the index thread has caught up to the seeded memory so it is idle before rename.
    for _ in 0..100 {
        let st = human.status().await.unwrap();
        if st.index_ready && st.index_lag == Some(0) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // Move index.db away after index_ready so finish_purge fails preflight check.
    let moved = env.home.join("moved-index.db");
    std::fs::rename(env.paths.index_db(), &moved).unwrap();

    let mut pty = env.spawn_pty(&["purge", "memory", &mid]);
    pty.wait_for_output(
        "Type 'delete' to permanently purge:",
        Duration::from_secs(5),
    );
    pty.send_line("delete");
    let res = pty.finish(Duration::from_secs(10));
    assert!(
        res.status.success(),
        "purge committed and should exit 0 even when cleanup is incomplete: stdout={} stderr={}",
        res.stdout,
        res.stderr
    );
    assert!(
        res.stdout.contains("Purge complete:"),
        "stdout={}",
        res.stdout
    );
    assert!(
        res.stdout.contains("Cleanup: incomplete")
            && res.stdout.contains("skipped(cleanup_check_failed)"),
        "must report incomplete cleanup with cleanup_check_failed: stdout={}",
        res.stdout
    );
    assert!(
        !res.stdout.contains("Cleanup: deferred"),
        "must not misreport preflight failure as deferred: stdout={}",
        res.stdout
    );
    assert!(
        human.status().await.unwrap().store.purge_cleanup_pending,
        "purge_cleanup_pending must stay set"
    );

    daemon.stop();
}

fn fake_purge_plan(token: &str, events_to_delete: usize) -> siltbed_core::api::purge::PurgePlan {
    siltbed_core::api::purge::PurgePlan {
        plan_token: token.to_string(),
        sessions_to_delete: 0,
        events_to_delete,
        memories_to_delete: 1,
        projects_to_scrub: 0,
        sessions_to_scrub_text: 0,
        deleted_memories: Vec::new(),
        superseded_to_archive: Vec::new(),
        retained_memories: Vec::new(),
        preview: Box::default(),
    }
}

fn fake_purge_report() -> siltbed_core::api::purge::PurgeReport {
    siltbed_core::api::purge::PurgeReport {
        sessions_deleted: 0,
        events_deleted: 0,
        memories_deleted: 1,
        projects_scrubbed: 0,
        sessions_text_purged: 0,
        tombstones_written: 1,
        issues_deleted: 0,
        evidence_rows_purged: 0,
        verbatim_memories_revoked: 0,
        deleted_memories: Vec::new(),
        superseded_archived: Vec::new(),
        retained_memories: Vec::new(),
        commit_seq: Some(1),
        wal_truncated: true,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pty_purge_old_daemon_rejects_project_and_allows_other_targets() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use axum::routing::{get, post};
    use axum::{Json, Router};
    use siltbed_api::routes;
    use siltbed_core::api::human::{HumanPurgePlanRequest, HumanPurgeResponse};
    use siltbed_core::api::purge::{PurgeOutcome, PurgeProjectPreview, PurgeTarget};
    use siltbed_core::api::rpc::HelloResponse;

    let env = TestEnv::new("cli-old");
    fs::create_dir_all(env.paths.run_dir()).unwrap();
    let sock = env.paths.validated_daemon_socket().unwrap();

    let purge_hits = Arc::new(AtomicUsize::new(0));
    let purge_hits_srv = Arc::clone(&purge_hits);
    let router = Router::new()
        .route(
            routes::HELLO,
            get(|| async {
                Json(HelloResponse {
                    service: "siltbed-memoryd".to_string(),
                    version: "0.1.0-old".to_string(),
                    rpc_version: RPC_VERSION,
                    store_schema_version: 5,
                    sqlite_version: "3.51.3".to_string(),
                    pid: std::process::id(),
                })
            }),
        )
        .route(
            routes::HUMAN_PURGE_PLAN,
            post(|Json(req): Json<HumanPurgePlanRequest>| async move {
                // Simulate an older daemon JSON response that omits `token_binds_project_names`.
                let body = match req.target {
                    PurgeTarget::Project(ref pid) if pid.as_str() == "proj-missing" => {
                        serde_json::json!({
                            "outcome": { "outcome": "not_found" },
                            "events_sharing_text": null
                        })
                    }
                    _ => {
                        let mut plan = fake_purge_plan("tok-old", 0);
                        if let PurgeTarget::Project(ref pid) = req.target {
                            plan.projects_to_scrub = 1;
                            plan.preview.projects.push(PurgeProjectPreview {
                                project_id: pid.clone(),
                                name: "LegacyProj".to_string(),
                            });
                        }
                        serde_json::json!({
                            "outcome": { "outcome": "planned", "detail": plan },
                            "events_sharing_text": 0
                        })
                    }
                };
                Json(body)
            }),
        )
        .route(
            routes::HUMAN_PURGE,
            post(move || {
                let hits = Arc::clone(&purge_hits_srv);
                async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    Json(HumanPurgeResponse {
                        outcome: PurgeOutcome::Purged(fake_purge_report()),
                        cleanup: None,
                    })
                }
            }),
        );

    let listener = tokio::net::UnixListener::bind(&sock).unwrap();
    let shutdown = Arc::new(tokio::sync::Notify::new());
    let s2 = Arc::clone(&shutdown);
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, router)
            .with_graceful_shutdown(async move {
                s2.notified().await;
            })
            .await;
    });

    // Bound the whole test to 20s so an unexpected prompt mismatch can never stall the runner.
    let run = tokio::time::timeout(Duration::from_secs(20), async {
        // 1. Project target on old daemon -> fails immediately with `daemon_update_required`,
        //    no plan printed, no prompt, zero purge requests.
        let res_proj = env
            .spawn_pty(&["purge", "project", "proj-1"])
            .finish(Duration::from_secs(5));
        assert!(
            !res_proj.status.success(),
            "project purge against old daemon must fail"
        );
        assert!(
            res_proj.stderr.contains("error: daemon_update_required:"),
            "stderr must carry daemon_update_required prefix: {}",
            res_proj.stderr
        );
        assert!(
            res_proj.stdout.is_empty(),
            "must not print plan or prompt: stdout={:?}",
            res_proj.stdout
        );
        assert_eq!(
            purge_hits.load(Ordering::SeqCst),
            0,
            "must not send purge request"
        );

        // 2. Missing project on old daemon -> still reports `not_found`.
        let res_missing = env
            .spawn_pty(&["purge", "project", "proj-missing"])
            .finish(Duration::from_secs(5));
        assert!(!res_missing.status.success());
        assert!(
            res_missing.stderr.contains("error: not_found:"),
            "missing project must stay not_found: {}",
            res_missing.stderr
        );
        assert!(
            !res_missing.stderr.contains("daemon_update_required"),
            "missing project must not report daemon_update_required: {}",
            res_missing.stderr
        );
        assert_eq!(purge_hits.load(Ordering::SeqCst), 0);

        // 3. Other three targets (memory, event, session) still work on the old daemon.
        for args in [
            ["purge", "memory", "mem-1"],
            ["purge", "event", "ev-1"],
            ["purge", "session", "sess-1"],
        ] {
            let mut pty = env.spawn_pty(&args);
            pty.wait_for_output(
                "Type 'delete' to permanently purge:",
                Duration::from_secs(5),
            );
            pty.send_line("delete");
            let res = pty.finish(Duration::from_secs(5));
            assert!(
                res.status.success(),
                "target {args:?} should work on old daemon: stdout={} stderr={}",
                res.stdout,
                res.stderr
            );
            assert!(res.stdout.contains("Purge complete:"));
        }
        assert_eq!(purge_hits.load(Ordering::SeqCst), 3);
    })
    .await;

    shutdown.notify_waiters();
    server.await.unwrap();
    run.expect("pty_purge_old_daemon test exceeded 20s timeout");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pty_purge_plan_changed_refetches_plan_checks_binding_shows_sharing_and_handles_not_found()
{
    use std::sync::atomic::{AtomicUsize, Ordering};

    use axum::routing::{get, post};
    use axum::{Json, Router};
    use siltbed_api::routes;
    use siltbed_core::api::human::{HumanPurgePlanRequest, HumanPurgeRequest, HumanPurgeResponse};
    use siltbed_core::api::purge::{PurgeOutcome, PurgeProjectPreview, PurgeTarget};
    use siltbed_core::api::rpc::HelloResponse;

    let env = TestEnv::new("cli-chg");
    fs::create_dir_all(env.paths.run_dir()).unwrap();
    let sock = env.paths.validated_daemon_socket().unwrap();

    let plan_hits = Arc::new(AtomicUsize::new(0));
    let purge_hits = Arc::new(AtomicUsize::new(0));
    let seen_tokens = Arc::new(Mutex::new(Vec::<String>::new()));

    let plan_hits_srv = Arc::clone(&plan_hits);
    let purge_hits_srv = Arc::clone(&purge_hits);
    let seen_tokens_srv = Arc::clone(&seen_tokens);

    let router = Router::new()
        .route(
            routes::HELLO,
            get(|| async {
                Json(HelloResponse {
                    service: "siltbed-memoryd".to_string(),
                    version: "0.2.0".to_string(),
                    rpc_version: RPC_VERSION,
                    store_schema_version: 5,
                    sqlite_version: "3.51.3".to_string(),
                    pid: std::process::id(),
                })
            }),
        )
        .route(
            routes::HUMAN_PURGE_PLAN,
            post(move |Json(req): Json<HumanPurgePlanRequest>| {
                let plan_hits = Arc::clone(&plan_hits_srv);
                async move {
                    let call_idx = plan_hits.fetch_add(1, Ordering::SeqCst);
                    let pid = match req.target {
                        PurgeTarget::Project(pid) => pid,
                        other => panic!("unexpected target {other:?}"),
                    };
                    let body = match (pid.as_str(), call_idx) {
                        // Scenario 1: initial plan -> PlanChanged -> refreshed plan with sharing count.
                        ("proj-refresh", 0) => {
                            let mut plan = fake_purge_plan("tok-v1", 2);
                            plan.projects_to_scrub = 1;
                            plan.preview.projects.push(PurgeProjectPreview {
                                project_id: pid,
                                name: "Alpha".to_string(),
                            });
                            serde_json::json!({
                                "outcome": { "outcome": "planned", "detail": plan },
                                "events_sharing_text": 0,
                                "token_binds_project_names": true
                            })
                        }
                        ("proj-refresh", _) => {
                            let mut plan = fake_purge_plan("tok-v2", 3);
                            plan.projects_to_scrub = 1;
                            plan.preview.projects.push(PurgeProjectPreview {
                                project_id: pid,
                                name: "AlphaRenamed".to_string(),
                            });
                            serde_json::json!({
                                "outcome": { "outcome": "planned", "detail": plan },
                                "events_sharing_text": 4,
                                "token_binds_project_names": true
                            })
                        }
                        // Scenario 2: refreshed plan comes from an old daemon without binding.
                        ("proj-downgrade", 0) => {
                            let mut plan = fake_purge_plan("tok-dg-1", 1);
                            plan.projects_to_scrub = 1;
                            plan.preview.projects.push(PurgeProjectPreview {
                                project_id: pid,
                                name: "Beta".to_string(),
                            });
                            serde_json::json!({
                                "outcome": { "outcome": "planned", "detail": plan },
                                "events_sharing_text": 0,
                                "token_binds_project_names": true
                            })
                        }
                        ("proj-downgrade", _) => {
                            let mut plan = fake_purge_plan("tok-dg-2", 1);
                            plan.projects_to_scrub = 1;
                            plan.preview.projects.push(PurgeProjectPreview {
                                project_id: pid,
                                name: "Beta2".to_string(),
                            });
                            serde_json::json!({
                                "outcome": { "outcome": "planned", "detail": plan },
                                "events_sharing_text": 0
                            })
                        }
                        // Scenario 3: target disappears before refreshed purge_plan.
                        ("proj-gone", 0) => {
                            let mut plan = fake_purge_plan("tok-gone-1", 1);
                            plan.projects_to_scrub = 1;
                            plan.preview.projects.push(PurgeProjectPreview {
                                project_id: pid,
                                name: "Gamma".to_string(),
                            });
                            serde_json::json!({
                                "outcome": { "outcome": "planned", "detail": plan },
                                "events_sharing_text": 0,
                                "token_binds_project_names": true
                            })
                        }
                        ("proj-gone", _) => {
                            serde_json::json!({
                                "outcome": { "outcome": "not_found" },
                                "events_sharing_text": null,
                                "token_binds_project_names": true
                            })
                        }
                        other => panic!("unexpected plan call {other:?}"),
                    };
                    Json(body)
                }
            }),
        )
        .route(
            routes::HUMAN_PURGE,
            post(move |Json(req): Json<HumanPurgeRequest>| {
                let purge_hits = Arc::clone(&purge_hits_srv);
                let seen_tokens = Arc::clone(&seen_tokens_srv);
                async move {
                    let call_idx = purge_hits.fetch_add(1, Ordering::SeqCst);
                    seen_tokens.lock().unwrap().push(req.plan_token.clone());
                    let outcome = if call_idx == 0 {
                        PurgeOutcome::PlanChanged(fake_purge_plan("tok-from-purge-ignored", 2))
                    } else {
                        PurgeOutcome::Purged(fake_purge_report())
                    };
                    Json(HumanPurgeResponse {
                        outcome,
                        cleanup: None,
                    })
                }
            }),
        );

    let listener = tokio::net::UnixListener::bind(&sock).unwrap();
    let shutdown = Arc::new(tokio::sync::Notify::new());
    let s2 = Arc::clone(&shutdown);
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, router)
            .with_graceful_shutdown(async move {
                s2.notified().await;
            })
            .await;
    });

    // Bound the whole test to 20s so an unexpected prompt mismatch can never stall the runner.
    let run = tokio::time::timeout(Duration::from_secs(20), async {
        // Scenario 1: PlanChanged re-fetches purge_plan, shows events_sharing_text, and uses new token.
        let mut pty = env.spawn_pty(&["purge", "project", "proj-refresh"]);
        pty.wait_for_output(
            "Type 'delete' to permanently purge:",
            Duration::from_secs(5),
        );
        pty.send_line("delete");
        pty.wait_for_output_count(
            "Type 'delete' to permanently purge:",
            2,
            Duration::from_secs(5),
        );
        pty.send_line("delete");
        let res = pty.finish(Duration::from_secs(5));
        assert!(
            res.status.success(),
            "refresh flow should succeed: stdout={} stderr={}",
            res.stdout,
            res.stderr
        );
        assert!(
            res.stdout
                .contains("4 other surviving event(s) contain matching text"),
            "refetched plan must display events_sharing_text: stdout={}",
            res.stdout
        );
        assert!(res.stdout.contains("AlphaRenamed"));
        assert_eq!(plan_hits.load(Ordering::SeqCst), 2);
        assert_eq!(purge_hits.load(Ordering::SeqCst), 2);
        assert_eq!(
            *seen_tokens.lock().unwrap(),
            vec!["tok-v1".to_string(), "tok-v2".to_string()],
            "second purge must use plan_token from refetched purge_plan"
        );

        // Scenario 2: PlanChanged re-fetch reports token_binds_project_names=false -> rejects immediately.
        plan_hits.store(0, Ordering::SeqCst);
        purge_hits.store(0, Ordering::SeqCst);
        let mut pty = env.spawn_pty(&["purge", "project", "proj-downgrade"]);
        pty.wait_for_output(
            "Type 'delete' to permanently purge:",
            Duration::from_secs(5),
        );
        pty.send_line("delete");
        let res = pty.finish(Duration::from_secs(5));
        assert!(!res.status.success());
        assert!(
            res.stderr.contains("error: daemon_update_required:"),
            "refetched old daemon plan must fail with daemon_update_required: stderr={}",
            res.stderr
        );
        assert!(
            !res.stdout.contains("Beta2"),
            "must not print unverified refreshed plan: stdout={}",
            res.stdout
        );
        assert_eq!(
            res.stdout
                .matches("Type 'delete' to permanently purge:")
                .count(),
            1,
            "must not ask for confirmation a second time"
        );
        assert_eq!(plan_hits.load(Ordering::SeqCst), 2);
        assert_eq!(
            purge_hits.load(Ordering::SeqCst),
            1,
            "must not send a second purge request"
        );

        // Scenario 3: PlanChanged re-fetch returns NotFound -> reports not_found and exits.
        plan_hits.store(0, Ordering::SeqCst);
        purge_hits.store(0, Ordering::SeqCst);
        let mut pty = env.spawn_pty(&["purge", "project", "proj-gone"]);
        pty.wait_for_output(
            "Type 'delete' to permanently purge:",
            Duration::from_secs(5),
        );
        pty.send_line("delete");
        let res = pty.finish(Duration::from_secs(5));
        assert!(!res.status.success());
        assert!(
            res.stderr.contains("error: not_found:"),
            "refetched not_found must report not_found: stderr={}",
            res.stderr
        );
        assert_eq!(
            res.stdout
                .matches("Type 'delete' to permanently purge:")
                .count(),
            1
        );
        assert_eq!(plan_hits.load(Ordering::SeqCst), 2);
        assert_eq!(purge_hits.load(Ordering::SeqCst), 1);
    })
    .await;

    shutdown.notify_waiters();
    server.await.unwrap();
    run.expect("pty_purge_plan_changed test exceeded 20s timeout");
}
