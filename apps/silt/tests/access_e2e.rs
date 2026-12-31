#![cfg(unix)]
#![allow(unsafe_code, clippy::too_many_lines)]

//! End-to-end acceptance tests for B3 step 1 access tiers (§3.5):
//! - MCP: daemon absent, daemon hung (300ms probe cap), and all 3 access modes (tool lists,
//!   instructions, and disabled-access guidance)
//! - Hook: silent exit 0 under `write_only` and `human_only`, active injection under `full`
//! - CLI: `silt access`, `silt access set`, `silt access require-terminal`, `require_terminal`
//!   enforcement on `recall`/`open`/`review`/`preview`, `silt preview` non-full stderr notice,
//!   `silt eval run` under `human_only`/`write_only` without spawning daemon, `status` & `doctor`
//! - `silt setup`: interactive first-install prompt before plan, existing store untouched,
//!   `--yes` tightening allowed / relaxing refused, failed tightening stops before client writes,
//!   `human_only` removes only Siltbed client entries while keeping program/symlink

use std::ffi::OsString;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{Value, json};
use siltbed_api::agent::AgentClient;
use siltbed_core::api::agent::{AgentContext, AgentRememberRequest};
use siltbed_core::api::human::{HumanAccessSetRequest, HumanApproveRequest, HumanReviewRequest};
use siltbed_core::api::memory::{ApproveOutcome, RememberOutcome};
use siltbed_core::api::rpc::{
    BootstrapProjectSelector, ErrorBody, ErrorEnvelope, HelloResponse, RPC_VERSION,
    ShutdownResponse,
};
use siltbed_core::model::{AgentAccessMode, Category, Lifecycle, Scope, Stance};
use siltbed_core::paths::{SILTBED_HOME_ENV, SiltbedPaths};
use siltbed_human_api::HumanClient;
use siltbed_store::TruthStore;

fn silt_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_silt"))
}

struct Env {
    _tmp: tempfile::TempDir,
    home: PathBuf,
    paths: SiltbedPaths,
    work_dir: PathBuf,
}

impl Env {
    fn new(prefix: &str) -> Self {
        let tmp = tempfile::Builder::new()
            .prefix(prefix)
            .tempdir_in("/tmp")
            .expect("create short /tmp dir for macOS UDS limit");
        let home = tmp.path().join("u");
        let root = home.join(".siltbed");
        let work_dir = tmp.path().join("w");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&work_dir).unwrap();
        Self {
            _tmp: tmp,
            home,
            paths: SiltbedPaths::from_root(root),
            work_dir,
        }
    }

    fn spawn_daemon(&self) -> DaemonChild {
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
        DaemonChild { child: Some(child) }
    }

    async fn wait_daemon_ready(&self) {
        let client = HumanClient::new(self.paths.clone());
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if client.hello().await.is_ok() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("daemon did not become ready");
    }

    async fn wait_index_ready(&self, min_seq: i64) {
        let client = HumanClient::new(self.paths.clone());
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if let Ok(st) = client.status().await
                && st.index_ready
                && st.index_applied_seq.is_some_and(|s| s >= min_seq)
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("index did not catch up to {min_seq}");
    }

    fn run_piped(&self, args: &[&str], path_override: Option<&OsString>) -> Output {
        let mut cmd = Command::new(silt_bin());
        cmd.args(args)
            .current_dir(&self.work_dir)
            .env_clear()
            .env("HOME", &self.home)
            .env(SILTBED_HOME_ENV, self.paths.root())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(p) = path_override {
            cmd.env("PATH", p);
        }
        cmd.output().expect("run silt piped")
    }

    fn run_setup_piped(&self, args: &[&str], path_override: Option<&OsString>) -> Output {
        let mut cmd = Command::new(silt_bin());
        cmd.args(args)
            .current_dir(&self.work_dir)
            .env_clear()
            .env("HOME", &self.home)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(p) = path_override {
            cmd.env("PATH", p);
        } else {
            cmd.env("PATH", "/nonexistent-empty-path");
        }
        cmd.output().expect("run silt setup piped")
    }

    fn spawn_pty(&self, args: &[&str], path_override: Option<&OsString>) -> PtySession {
        let (master, slave) = open_raw_pty();
        let slave_in = slave.try_clone().expect("clone slave");
        let mut cmd = Command::new(silt_bin());
        cmd.args(args)
            .current_dir(&self.work_dir)
            .env_clear()
            .env("HOME", &self.home)
            .env(SILTBED_HOME_ENV, self.paths.root())
            .stdin(Stdio::from(slave_in))
            .stdout(Stdio::from(slave))
            .stderr(Stdio::piped());
        if let Some(p) = path_override {
            cmd.env("PATH", p);
        } else {
            cmd.env("PATH", "/nonexistent-empty-path");
        }
        let child = cmd.spawn().expect("spawn silt in pty");
        PtySession::new(child, master)
    }

    fn spawn_setup_pty(&self, args: &[&str], path_override: Option<&OsString>) -> PtySession {
        let (master, slave) = open_raw_pty();
        let slave_in = slave.try_clone().expect("clone slave");
        let mut cmd = Command::new(silt_bin());
        cmd.args(args)
            .current_dir(&self.work_dir)
            .env_clear()
            .env("HOME", &self.home)
            .stdin(Stdio::from(slave_in))
            .stdout(Stdio::from(slave))
            .stderr(Stdio::piped());
        if let Some(p) = path_override {
            cmd.env("PATH", p);
        } else {
            cmd.env("PATH", "/nonexistent-empty-path");
        }
        let child = cmd.spawn().expect("spawn silt setup in pty");
        PtySession::new(child, master)
    }
}

struct DaemonChild {
    child: Option<Child>,
}

impl Drop for DaemonChild {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            if let Ok(raw) = i32::try_from(child.id()) {
                // SAFETY: sending SIGTERM to test-owned daemon process.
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

struct McpChild {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next_id: u64,
}

impl McpChild {
    fn spawn(env: &Env, client_arg: &str) -> Self {
        let mut child = Command::new(silt_bin())
            .args(["mcp", "--client", client_arg])
            .current_dir(&env.work_dir)
            .env_clear()
            .env("HOME", &env.home)
            .env(SILTBED_HOME_ENV, env.paths.root())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn silt mcp");
        let stdin = child.stdin.take().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        Self {
            child,
            stdin,
            stdout,
            next_id: 1,
        }
    }

    fn request(&mut self, method: &str, params: &Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        let line = serde_json::to_string(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        }))
        .unwrap();
        writeln!(self.stdin, "{line}").unwrap();
        self.stdin.flush().unwrap();
        loop {
            let mut resp_line = String::new();
            let n = self.stdout.read_line(&mut resp_line).unwrap();
            assert!(n > 0, "silt mcp exited before replying to {method}");
            let msg: Value = serde_json::from_str(&resp_line).expect("valid JSON-RPC");
            if msg.get("id").and_then(Value::as_u64) == Some(id) {
                return msg;
            }
        }
    }

    fn initialize(&mut self) -> Value {
        let resp = self.request(
            "initialize",
            &json!({
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": { "name": "claude-code", "version": "0.1.0" }
            }),
        );
        let notif = serde_json::to_string(&json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized"
        }))
        .unwrap();
        writeln!(self.stdin, "{notif}").unwrap();
        self.stdin.flush().unwrap();
        resp
    }

    fn list_tools(&mut self) -> Vec<String> {
        let resp = self.request("tools/list", &json!({}));
        let mut names: Vec<String> = resp["result"]["tools"]
            .as_array()
            .expect("tools array")
            .iter()
            .map(|t| t["name"].as_str().unwrap().to_string())
            .collect();
        names.sort();
        names
    }

    fn call_tool(&mut self, name: &str, arguments: &Value) -> Value {
        self.request(
            "tools/call",
            &json!({ "name": name, "arguments": arguments }),
        )
    }
}

impl Drop for McpChild {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn open_raw_pty() -> (OwnedFd, OwnedFd) {
    let mut master_raw: libc::c_int = -1;
    let mut slave_raw: libc::c_int = -1;
    // SAFETY: valid out-pointers for `openpty`.
    let rc = unsafe {
        libc::openpty(
            &raw mut master_raw,
            &raw mut slave_raw,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    assert_eq!(rc, 0, "openpty failed");
    // SAFETY: fresh descriptors returned by `openpty`.
    let master = unsafe { OwnedFd::from_raw_fd(master_raw) };
    // SAFETY: fresh descriptors returned by `openpty`.
    let slave = unsafe { OwnedFd::from_raw_fd(slave_raw) };
    // SAFETY: valid termios struct and slave tty fd.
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

/// Generous so that a busy machine does not look like a hang.
const PTY_EXIT_LIMIT: Duration = Duration::from_secs(60);
/// Debug builds copy and hash the whole `silt` binary before some prompts, which takes well over five
/// seconds on a busy machine. The wait returns as soon as the text appears.
const PTY_PROMPT_LIMIT: Duration = Duration::from_secs(60);

struct PtyResult {
    status: std::process::ExitStatus,
    stdout: String,
    stderr: String,
}

struct PtySession {
    child: Child,
    master_writer: fs::File,
    buf: Arc<Mutex<Vec<u8>>>,
    reader_thread: Option<std::thread::JoinHandle<()>>,
}

impl PtySession {
    fn new(child: Child, master: OwnedFd) -> Self {
        let reader_fd = master.try_clone().expect("clone master");
        let mut reader_file = fs::File::from(reader_fd);
        let master_writer = fs::File::from(master);
        let buf = Arc::new(Mutex::new(Vec::new()));
        let buf_clone = Arc::clone(&buf);
        let reader_thread = std::thread::spawn(move || {
            let mut chunk = [0u8; 4096];
            loop {
                match reader_file.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(n) => buf_clone.lock().unwrap().extend_from_slice(&chunk[..n]),
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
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

    fn wait_for(&self, needle: &str, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        loop {
            let text = String::from_utf8_lossy(&self.buf.lock().unwrap()).into_owned();
            if text.contains(needle) {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {needle:?}; captured:\n{text}"
            );
            std::thread::sleep(Duration::from_millis(15));
        }
    }

    fn send_line(&mut self, line: &str) {
        writeln!(self.master_writer, "{line}").expect("write PTY");
        self.master_writer.flush().expect("flush PTY");
    }

    /// `timeout` only catches a child that hangs forever; it is not a speed requirement.
    fn finish(mut self, timeout: Duration) -> PtyResult {
        let deadline = Instant::now() + timeout;
        let status = loop {
            if let Some(st) = self.child.try_wait().expect("try_wait") {
                break st;
            }
            assert!(
                Instant::now() < deadline,
                "PTY child did not exit; output:\n{}",
                String::from_utf8_lossy(&self.buf.lock().unwrap())
            );
            std::thread::sleep(Duration::from_millis(15));
        };
        let mut stderr = Vec::new();
        if let Some(mut err) = self.child.stderr.take() {
            let _ = err.read_to_end(&mut stderr);
        }
        drop(self.master_writer);
        if let Some(handle) = self.reader_thread.take() {
            let _ = handle.join();
        }
        let stdout = String::from_utf8_lossy(&self.buf.lock().unwrap()).into_owned();
        PtyResult {
            status,
            stdout,
            stderr: String::from_utf8_lossy(&stderr).into_owned(),
        }
    }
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

async fn seed_approved_memory(env: &Env, title: &str, body: &str) -> (String, i64) {
    let agent = AgentClient::new(env.paths.clone());
    let human = HumanClient::new(env.paths.clone());
    let RememberOutcome::Written { state: mem, .. } = agent
        .remember(&AgentRememberRequest {
            context: AgentContext {
                provider: "claude_code".into(),
                native_session_id: Some("sess-seed".into()),
                t3_thread_id: None,
                cwd: None,
                git_remote: None,
                git_common_dir: None,
                git_branch: None,
            },
            scope: Scope::Global,
            project: BootstrapProjectSelector::Global,
            lifecycle: Lifecycle::Durable,
            topic_key: None,
            memory_id: None,
            expected_version: None,
            supersedes_memory_id: None,
            category: Category::Preference,
            stance: Stance::Affirmed,
            title: title.into(),
            body: body.into(),
            reason: "e2e seed".into(),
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
    let rev = human
        .review(&HumanReviewRequest {
            memory_id: Some(mem.memory_id.clone()),
            ..HumanReviewRequest::default()
        })
        .await
        .unwrap();
    let ApproveOutcome::Approved { commit_seq, .. } = human
        .approve(&HumanApproveRequest {
            memory_id: mem.memory_id.clone(),
            version_id: mem.version_id.clone(),
            content_hash: rev.items[0].head_content_hash,
            supersede_decision: None,
            reason: None,
            expected_state: None,
        })
        .await
        .unwrap()
    else {
        panic!("expected Approved");
    };
    (mem.memory_id.as_str().to_string(), commit_seq)
}

#[test]
fn mcp_daemon_absent_and_hung_fall_back_within_timeout_without_spawning() {
    // 1. Daemon not running: initialize + tools/list succeed quickly, list all 5 tools, and do
    //    NOT spawn memoryd or create store.db.
    let env_absent = Env::new("sbb3ma");
    let mut mcp = McpChild::spawn(&env_absent, "claude_code");
    let t0 = Instant::now();
    let init = mcp.initialize();
    let tools = mcp.list_tools();
    assert!(
        t0.elapsed() < Duration::from_secs(2),
        "absent daemon probe took too long: {:?}",
        t0.elapsed()
    );
    assert_eq!(
        tools,
        vec!["archive", "bootstrap", "open", "page", "recall", "remember"]
    );
    let instr = init["result"]["instructions"].as_str().unwrap_or("");
    assert!(instr.contains("recall") && instr.contains("remember"));
    assert!(
        !env_absent.paths.daemon_socket().exists(),
        "MCP initialize/tools/list must NOT spawn memoryd"
    );
    assert!(!env_absent.paths.store_db().exists());
    drop(mcp);

    // 2. Hung daemon (accepts connections and never sends any bytes): each probe caps at 300ms
    //    and falls back to all 5 tools with full instructions.
    let env_hung = Env::new("sbb3mh");
    fs::create_dir_all(env_hung.paths.run_dir()).unwrap();
    let sock = env_hung.paths.validated_daemon_socket().unwrap();
    let listener = UnixListener::bind(&sock).unwrap();
    let _holder = std::thread::spawn(move || {
        let mut conns = Vec::new();
        while let Ok((stream, _)) = listener.accept() {
            conns.push(stream);
            if conns.len() >= 4 {
                std::thread::sleep(Duration::from_secs(5));
                break;
            }
        }
    });

    let mut mcp_hung = McpChild::spawn(&env_hung, "claude_code");
    let t1 = Instant::now();
    let init_hung = mcp_hung.initialize();
    let init_elapsed = t1.elapsed();
    let t2 = Instant::now();
    let tools_hung = mcp_hung.list_tools();
    let list_elapsed = t2.elapsed();

    assert!(
        init_elapsed >= Duration::from_millis(250) && init_elapsed < Duration::from_millis(1500),
        "expected ~300ms probe cap on hung initialize, got {init_elapsed:?}"
    );
    assert!(
        list_elapsed >= Duration::from_millis(250) && list_elapsed < Duration::from_millis(1500),
        "expected ~300ms probe cap on hung tools/list, got {list_elapsed:?}"
    );
    assert_eq!(
        tools_hung,
        vec!["archive", "bootstrap", "open", "page", "recall", "remember"]
    );
    assert!(
        init_hung["result"]["instructions"]
            .as_str()
            .unwrap_or("")
            .contains("recall")
    );
}

#[tokio::test]
async fn mcp_and_hook_reflect_all_three_access_modes() {
    let env = Env::new("sbb3m3");
    let _daemon = env.spawn_daemon();
    env.wait_daemon_ready().await;

    let (_mem_id, seq) = seed_approved_memory(
        &env,
        "Global coding style rule",
        "Always keep functions concise and well tested.",
    )
    .await;
    env.wait_index_ready(seq).await;
    let human = HumanClient::new(env.paths.clone());

    let run_hook = || -> Output {
        let mut child = Command::new(silt_bin())
            .args(["hook", "session-start", "--client", "claude_code"])
            .current_dir(&env.work_dir)
            .env_clear()
            .env("HOME", &env.home)
            .env(SILTBED_HOME_ENV, env.paths.root())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(br#"{"session_id":"h-1","cwd":"/tmp","hook_event_name":"SessionStart"}"#)
            .unwrap();
        child.wait_with_output().unwrap()
    };

    // === FULL ===
    {
        let mut mcp = McpChild::spawn(&env, "claude_code");
        let init = mcp.initialize();
        let instr_full = init["result"]["instructions"].as_str().unwrap_or("");
        assert!(instr_full.contains("recall") && instr_full.contains("remember"));
        assert_eq!(
            mcp.list_tools(),
            vec!["archive", "bootstrap", "open", "page", "recall", "remember"]
        );
        let hook_out = run_hook();
        assert!(hook_out.status.success());
        assert_eq!(hook_out.stderr, Vec::<u8>::new());
        let hook_stdout = String::from_utf8_lossy(&hook_out.stdout);
        assert!(hook_stdout.contains("<siltbed_memory>"), "{hook_stdout}");
        assert!(hook_stdout.contains("Global coding style rule"));
    }

    // === WRITE_ONLY ===
    human
        .access_set(&HumanAccessSetRequest {
            agent_mode: Some(AgentAccessMode::WriteOnly),
            require_terminal: None,
        })
        .await
        .unwrap();
    {
        let mut mcp = McpChild::spawn(&env, "claude_code");
        let init = mcp.initialize();
        let instr_wo = init["result"]["instructions"].as_str().unwrap_or("");
        assert!(!instr_wo.contains("Use `recall`"), "{instr_wo}");
        assert!(instr_wo.contains("remember"), "{instr_wo}");
        assert_eq!(mcp.list_tools(), vec!["remember"]);

        // Calling `remember` succeeds without revealing any memory ID.
        let remember_resp = mcp.call_tool(
            "remember",
            &json!({
                "scope": "global",
                "category": "fact",
                "title": "Submitted via MCP",
                "body": "Written in write-only mode",
                "reason": "test"
            }),
        );
        assert_ne!(
            remember_resp["result"]["isError"],
            json!(true),
            "{remember_resp}"
        );
        let rem_text = remember_resp["result"]["content"][0]["text"]
            .as_str()
            .unwrap();
        assert!(rem_text.contains("submitted"), "{rem_text}");
        assert!(!rem_text.contains("memory_id="), "{rem_text}");

        // Calling `recall` directly is rejected with clear do-not-retry / do-not-bypass guidance.
        let recall_resp = mcp.call_tool("recall", &json!({ "queries": ["concise"] }));
        assert_eq!(
            recall_resp["result"]["isError"],
            json!(true),
            "{recall_resp}"
        );
        let err_text = recall_resp["result"]["content"][0]["text"]
            .as_str()
            .unwrap();
        assert!(err_text.contains("agent_access_disabled"), "{err_text}");
        assert!(
            err_text.to_ascii_lowercase().contains("do not retry")
                && err_text.to_ascii_lowercase().contains("other means"),
            "{err_text}"
        );

        // Hook produces empty stdout/stderr and exit 0.
        let hook_out = run_hook();
        assert!(hook_out.status.success());
        assert_eq!(hook_out.stdout, Vec::<u8>::new());
        assert_eq!(hook_out.stderr, Vec::<u8>::new());
    }

    // === HUMAN_ONLY ===
    human
        .access_set(&HumanAccessSetRequest {
            agent_mode: Some(AgentAccessMode::HumanOnly),
            require_terminal: None,
        })
        .await
        .unwrap();
    {
        let mut mcp = McpChild::spawn(&env, "claude_code");
        let init = mcp.initialize();
        let instr_ho = init["result"]["instructions"].as_str().unwrap_or("");
        assert!(!instr_ho.contains("Use `recall`"), "{instr_ho}");
        assert!(!instr_ho.contains("Use `remember`"), "{instr_ho}");
        assert!(
            instr_ho.to_ascii_lowercase().contains("disabled"),
            "{instr_ho}"
        );
        assert_eq!(mcp.list_tools(), Vec::<String>::new());

        // Direct call to `remember` is rejected with `agent_access_disabled`.
        let blocked_resp = mcp.call_tool(
            "remember",
            &json!({
                "scope": "global",
                "category": "fact",
                "title": "Blocked",
                "body": "Blocked body",
                "reason": "test"
            }),
        );
        assert_eq!(
            blocked_resp["result"]["isError"],
            json!(true),
            "{blocked_resp}"
        );
        let err_text = blocked_resp["result"]["content"][0]["text"]
            .as_str()
            .unwrap();
        assert!(err_text.contains("agent_access_disabled"), "{err_text}");
        assert!(
            err_text.to_ascii_lowercase().contains("do not retry")
                && err_text.to_ascii_lowercase().contains("other means"),
            "{err_text}"
        );

        // Hook produces empty stdout/stderr and exit 0.
        let hook_out = run_hook();
        assert!(hook_out.status.success());
        assert_eq!(hook_out.stdout, Vec::<u8>::new());
        assert_eq!(hook_out.stderr, Vec::<u8>::new());
    }
}

#[tokio::test]
async fn cli_access_require_terminal_preview_eval_status_and_doctor() {
    let env = Env::new("sbb3cli");
    let daemon = env.spawn_daemon();
    env.wait_daemon_ready().await;

    let (mem_id, seq) = seed_approved_memory(
        &env,
        "Prefer explicit error handling",
        "Never use unwrap in non-test production code.",
    )
    .await;
    // Also add one pending proposal so `silt review` has content.
    let agent = AgentClient::new(env.paths.clone());
    let _ = agent
        .remember(&AgentRememberRequest {
            context: AgentContext {
                provider: "claude_code".into(),
                native_session_id: Some("sess-pending".into()),
                t3_thread_id: None,
                cwd: None,
                git_remote: None,
                git_common_dir: None,
                git_branch: None,
            },
            scope: Scope::Global,
            project: BootstrapProjectSelector::Global,
            lifecycle: Lifecycle::Durable,
            topic_key: None,
            memory_id: None,
            expected_version: None,
            supersedes_memory_id: None,
            category: Category::Fact,
            stance: Stance::Affirmed,
            title: "Pending review entry".into(),
            body: "Pending body content".into(),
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
    env.wait_index_ready(seq + 1).await;

    // 1. `silt access` works non-interactively; `set` and `require-terminal` reject non-TTY.
    let show = env.run_piped(&["access"], None);
    assert!(show.status.success());
    let show_out = String::from_utf8_lossy(&show.stdout);
    assert!(
        show_out.contains("agent_mode:") && show_out.contains("full"),
        "{show_out}"
    );
    assert!(
        show_out.contains("require_terminal:") && show_out.contains("off"),
        "{show_out}"
    );

    let non_tty_set = env.run_piped(&["access", "set", "human-only"], None);
    assert!(!non_tty_set.status.success());
    assert!(String::from_utf8_lossy(&non_tty_set.stderr).contains("interactive_terminal_required"));
    let non_tty_rt = env.run_piped(&["access", "require-terminal", "on"], None);
    assert!(!non_tty_rt.status.success());
    assert!(String::from_utf8_lossy(&non_tty_rt.stderr).contains("interactive_terminal_required"));

    // 2. Interactive PTY: switch to `human-only`, check `status` & `doctor`.
    let mut pty = env.spawn_pty(&["access", "set", "human-only"], None);
    pty.wait_for("Apply this access mode change?", PTY_PROMPT_LIMIT);
    pty.send_line("y");
    let res = pty.finish(PTY_EXIT_LIMIT);
    assert!(res.status.success(), "{}\n{}", res.stdout, res.stderr);

    let status_out = env.run_piped(&["status"], None);
    assert!(status_out.status.success());
    let st_text = String::from_utf8_lossy(&status_out.stdout);
    assert!(st_text.contains("agent_mode=human-only"), "{st_text}");

    let doctor_out = env.run_piped(&["doctor"], None);
    assert!(doctor_out.status.success());
    let doc_text = String::from_utf8_lossy(&doctor_out.stdout);
    assert!(doc_text.contains("agent_mode=human-only"), "{doc_text}");

    // 3. `silt preview` under `human-only`: warns on stderr, prints block on stdout, and does
    //    NOT register an unknown Git repo.
    let fake_repo = env.work_dir.join("unregistered-repo");
    fs::create_dir_all(&fake_repo).unwrap();
    init_fake_git_repo(
        &fake_repo,
        "https://example.invalid/org/preview-repo.git",
        "main",
    );
    let preview_out = env.run_piped(
        &[
            "preview",
            "--as",
            "claude_code",
            "--cwd",
            fake_repo.to_str().unwrap(),
        ],
        None,
    );
    assert!(
        preview_out.status.success(),
        "{}",
        String::from_utf8_lossy(&preview_out.stderr)
    );
    let preview_err = String::from_utf8_lossy(&preview_out.stderr);
    let preview_stdout = String::from_utf8_lossy(&preview_out.stdout);
    assert!(preview_err.contains("human-only"), "{preview_err}");
    assert!(preview_err.contains("disabled"), "{preview_err}");
    assert!(
        preview_stdout.contains("Prefer explicit error handling"),
        "{preview_stdout}"
    );
    let human = HumanClient::new(env.paths.clone());
    assert!(
        human.status().await.unwrap().projects.is_empty(),
        "silt preview must not register projects"
    );

    // 4. `silt eval run` succeeds under `human-only` via `/v1/human/agent_recall`.
    let cases_path = env.work_dir.join("cases.jsonl");
    fs::write(
        &cases_path,
        format!(
            "{}\n",
            json!({
                "id": "c1",
                "split": "tune",
                "category": "exact",
                "queries": ["unwrap"],
                "cwd": null,
                "layer": "refined",
                "expect": [{ "memory": mem_id }],
                "related": []
            })
        ),
    )
    .unwrap();
    let eval_out = env.run_piped(
        &["eval", "run", "--cases", cases_path.to_str().unwrap()],
        None,
    );
    assert!(
        eval_out.status.success(),
        "eval failed under human-only:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&eval_out.stdout),
        String::from_utf8_lossy(&eval_out.stderr)
    );

    // 5. Enable `require_terminal = on` interactively, verify `recall`/`open`/`review`/`preview`
    //    all fail in piped mode with ZERO content leaked, and succeed in PTY!
    let mut pty_rt = env.spawn_pty(&["access", "require-terminal", "on"], None);
    pty_rt.wait_for("Apply this require_terminal change?", PTY_PROMPT_LIMIT);
    pty_rt.send_line("y");
    assert!(pty_rt.finish(PTY_EXIT_LIMIT).status.success());

    for cmd_args in [
        vec!["recall", "unwrap"],
        vec!["open", "memory", &mem_id],
        vec!["review"],
        vec!["preview", "--as", "claude_code"],
    ] {
        let out = env.run_piped(&cmd_args, None);
        assert!(
            !out.status.success(),
            "expected {cmd_args:?} to fail with require_terminal=on"
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(stderr.contains("interactive_terminal_required"), "{stderr}");
        assert!(
            !stdout.contains("Prefer explicit error handling")
                && !stdout.contains("Pending review entry"),
            "leaked content in stdout for {cmd_args:?}: {stdout}"
        );
    }

    // In a real PTY, `recall` succeeds even with `require_terminal = on`.
    let pty_recall = env
        .spawn_pty(&["recall", "unwrap"], None)
        .finish(PTY_EXIT_LIMIT);
    assert!(
        pty_recall.status.success(),
        "{}\n{}",
        pty_recall.stdout,
        pty_recall.stderr
    );
    assert!(pty_recall.stdout.contains("Prefer explicit error handling"));

    // 6. Relaxing (`human-only -> full`) prints a warning about consequences; cancelling keeps
    //    `human-only`.
    let mut pty_relax = env.spawn_pty(&["access", "set", "full"], None);
    pty_relax.wait_for("Warning:", PTY_PROMPT_LIMIT);
    pty_relax.wait_for("Apply this access mode change?", PTY_PROMPT_LIMIT);
    pty_relax.send_line("n");
    let relax_res = pty_relax.finish(PTY_EXIT_LIMIT);
    assert!(!relax_res.status.success());
    assert_eq!(
        human.access().await.unwrap().agent_mode,
        AgentAccessMode::HumanOnly
    );

    // 7. Stop daemon and verify `silt eval run` still NEVER spawns a daemon!
    drop(daemon);
    let _ = fs::remove_file(env.paths.daemon_socket());
    let eval_stopped = env.run_piped(
        &["eval", "run", "--cases", cases_path.to_str().unwrap()],
        None,
    );
    assert!(!eval_stopped.status.success());
    assert!(
        String::from_utf8_lossy(&eval_stopped.stderr).contains("daemon_unavailable"),
        "{}",
        String::from_utf8_lossy(&eval_stopped.stderr)
    );
    assert!(!env.paths.daemon_socket().exists());
}

#[test]
fn setup_first_install_prompt_yes_rules_failure_stop_and_human_only_client_removal() {
    let env = Env::new("sbb3set");
    fs::create_dir_all(env.home.join(".claude")).unwrap();
    fs::create_dir_all(env.home.join(".codex")).unwrap();
    fs::create_dir_all(env.home.join(".gemini").join("config")).unwrap();

    // Seed user-owned entries in all three clients to verify `human_only` never touches them.
    fs::write(
        env.home.join(".claude").join("settings.json"),
        "{\n  \"userSetting\": true\n}\n",
    )
    .unwrap();
    fs::write(
        env.home.join(".codex").join("config.toml"),
        "model = \"o3\"\n",
    )
    .unwrap();
    fs::write(
        env.home
            .join(".gemini")
            .join("config")
            .join("mcp_config.json"),
        "{\n  \"mcpServers\": {\n    \"other\": { \"command\": \"echo\" }\n  }\n}\n",
    )
    .unwrap();

    // 1. Interactive first install (no `store.db`): prompts for mode BEFORE showing setup plan!
    //    Choose `3` (human-only) -> plan shows setting `human-only`, installs program + symlink,
    //    and leaves all three client configs completely untouched!
    let mut pty1 = env.spawn_setup_pty(&["setup"], None);
    pty1.wait_for("Select mode [1/2/3]", PTY_PROMPT_LIMIT);
    // Verify the setup plan has NOT been printed yet before the prompt!
    {
        let so_far = String::from_utf8_lossy(&pty1.buf.lock().unwrap()).into_owned();
        assert!(
            !so_far.contains("silt setup plan"),
            "first-install prompt must appear BEFORE displaying setup plan:\n{so_far}"
        );
    }
    pty1.send_line("3");
    pty1.wait_for("silt setup plan (install):", Duration::from_secs(5));
    pty1.wait_for("Apply these changes?", PTY_PROMPT_LIMIT);
    pty1.send_line("y");
    let res1 = pty1.finish(PTY_EXIT_LIMIT);
    assert!(res1.status.success(), "{}\n{}", res1.stdout, res1.stderr);
    assert!(
        res1.stdout.contains("set agent_mode:") && res1.stdout.contains("human-only"),
        "{}",
        res1.stdout
    );

    // Store is now v3 in `human_only`, program + symlink installed, all 3 client configs untouched!
    let ro = TruthStore::open_read_only(&env.paths.store_db()).unwrap();
    assert_eq!(
        ro.access_policy().unwrap().agent_mode,
        AgentAccessMode::HumanOnly
    );
    drop(ro);
    assert!(env.home.join(".siltbed").join("bin").join("silt").exists());
    assert!(
        !fs::read_to_string(env.home.join(".codex").join("config.toml"))
            .unwrap()
            .contains("siltbed")
    );
    assert!(
        !fs::read_to_string(env.home.join(".claude").join("settings.json"))
            .unwrap()
            .contains("siltbed")
    );
    assert!(
        !fs::read_to_string(
            env.home
                .join(".gemini")
                .join("config")
                .join("mcp_config.json")
        )
        .unwrap()
        .contains("siltbed")
    );

    // 2. Existing `store.db` in interactive PTY without `--agent-access`: does NOT prompt for
    //    access mode and does NOT change `human_only`!
    let res_existing = env.spawn_setup_pty(&["setup"], None).finish(PTY_EXIT_LIMIT);
    assert!(
        res_existing.status.success(),
        "{}\n{}",
        res_existing.stdout,
        res_existing.stderr
    );
    assert!(
        !res_existing.stdout.contains("Select mode [1/2/3]"),
        "must not prompt on existing store:\n{}",
        res_existing.stdout
    );
    assert!(
        res_existing
            .stdout
            .contains("agent_mode=human-only (unchanged)")
    );

    // 3. `--yes` MUST NOT relax (`human-only -> write-only` or `human-only -> full`).
    for target in ["write-only", "full"] {
        let out = env.run_setup_piped(&["setup", "--agent-access", target, "--yes"], None);
        assert!(
            !out.status.success(),
            "--yes must refuse relaxing human-only -> {target}"
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("cannot relax"), "{stderr}");
        let ro = TruthStore::open_read_only(&env.paths.store_db()).unwrap();
        assert_eq!(
            ro.access_policy().unwrap().agent_mode,
            AgentAccessMode::HumanOnly
        );
    }

    // 4. Interactively relax `human-only -> full` to wire up all three clients, then tighten back
    //    to `human-only` with `--yes` and confirm ONLY Siltbed entries are removed while user
    //    entries stay intact!
    let mut pty_full = env.spawn_setup_pty(&["setup", "--agent-access", "full"], None);
    pty_full.wait_for("WARNING (relaxing):", Duration::from_secs(5));
    pty_full.wait_for("Apply these changes?", PTY_PROMPT_LIMIT);
    pty_full.send_line("y");
    let res_full = pty_full.finish(PTY_EXIT_LIMIT);
    assert!(
        res_full.status.success(),
        "{}\n{}",
        res_full.stdout,
        res_full.stderr
    );
    assert!(
        fs::read_to_string(env.home.join(".codex").join("config.toml"))
            .unwrap()
            .contains("siltbed")
    );
    assert!(
        fs::read_to_string(env.home.join(".claude").join("settings.json"))
            .unwrap()
            .contains("silt")
    );
    assert!(
        fs::read_to_string(
            env.home
                .join(".gemini")
                .join("config")
                .join("mcp_config.json")
        )
        .unwrap()
        .contains("siltbed")
    );

    // Edit codex config at the root table (before any [table] header) as the user so human_only
    // removal must edit in place rather than restoring the pre-install backup, preserving user edits.
    let codex_path = env.home.join(".codex").join("config.toml");
    let codex_text = fs::read_to_string(&codex_path).unwrap();
    fs::write(
        &codex_path,
        format!("# user custom comment\nuser_flag = true\n{codex_text}"),
    )
    .unwrap();

    // Tighten `full -> write-only` with `--yes` succeeds.
    let out_write_only =
        env.run_setup_piped(&["setup", "--agent-access", "write-only", "--yes"], None);
    assert!(
        out_write_only.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&out_write_only.stdout),
        String::from_utf8_lossy(&out_write_only.stderr)
    );
    assert_eq!(
        TruthStore::open_read_only(&env.paths.store_db())
            .unwrap()
            .access_policy()
            .unwrap()
            .agent_mode,
        AgentAccessMode::WriteOnly
    );

    // Tighten `write-only -> human-only` with `--yes` removes Siltbed entries from all 3 clients
    // while keeping user entries and `<root>/bin/silt`!
    let out_human_only =
        env.run_setup_piped(&["setup", "--agent-access", "human-only", "--yes"], None);
    assert!(
        out_human_only.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&out_human_only.stdout),
        String::from_utf8_lossy(&out_human_only.stderr)
    );
    let codex_after = fs::read_to_string(&codex_path).unwrap();
    assert!(!codex_after.contains("siltbed"), "{codex_after}");
    assert!(codex_after.contains("model = \"o3\""), "{codex_after}");
    assert!(codex_after.contains("user_flag = true"), "{codex_after}");
    let claude_after = fs::read_to_string(env.home.join(".claude").join("settings.json")).unwrap();
    assert!(!claude_after.contains("silt"), "{claude_after}");
    assert!(
        claude_after.contains("\"userSetting\": true"),
        "{claude_after}"
    );
    let ag_after = fs::read_to_string(
        env.home
            .join(".gemini")
            .join("config")
            .join("mcp_config.json"),
    )
    .unwrap();
    assert!(!ag_after.contains("siltbed"), "{ag_after}");
    assert!(ag_after.contains("\"other\""), "{ag_after}");
    assert!(env.home.join(".siltbed").join("bin").join("silt").exists());
}

#[test]
fn setup_tightening_failure_stops_before_writing_client_configs() {
    let env = Env::new("sbb3fail");
    fs::create_dir_all(env.home.join(".codex")).unwrap();
    fs::create_dir_all(env.paths.run_dir()).unwrap();
    fs::set_permissions(env.paths.root(), fs::Permissions::from_mode(0o700)).unwrap();
    fs::set_permissions(env.paths.run_dir(), fs::Permissions::from_mode(0o700)).unwrap();

    // Hold `daemon.lock` exclusively without any daemon listening on the socket so
    // `apply_access_policy_change` fails cleanly.
    let lock_file = fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(env.paths.daemon_lock())
        .unwrap();
    lock_file.try_lock().unwrap();

    let out = env.run_setup_piped(&["setup", "--agent-access", "write-only", "--yes"], None);
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("stopping before modifying client configs"),
        "{stderr}"
    );
    // Client config must NOT have been created because policy tightening failed!
    assert!(
        !env.home.join(".codex").join("config.toml").exists(),
        "client config must not be written when setting stricter access_policy fails"
    );
    drop(lock_file);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cli_commands_and_status_handle_older_daemon_without_access_routes() {
    let env = Env::new("sbb3old");
    fs::create_dir_all(env.home.join(".codex")).unwrap();

    // First install the current binary cleanly while no daemon is running so a later
    // `silt setup --agent-access write-only --yes` keeps the installed program unchanged and
    // hits the running fake older daemon's `/v1/human/access_set`.
    let install_out = env.run_setup_piped(&["setup", "--yes"], None);
    assert!(
        install_out.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&install_out.stdout),
        String::from_utf8_lossy(&install_out.stderr)
    );
    let codex_before = fs::read_to_string(env.home.join(".codex").join("config.toml")).unwrap();

    fs::create_dir_all(env.paths.run_dir()).unwrap();
    let sock = env.paths.validated_daemon_socket().unwrap();
    let listener = tokio::net::UnixListener::bind(&sock).unwrap();
    let shutdown_hits = Arc::new(AtomicUsize::new(0));
    let shutdown_hits_srv = Arc::clone(&shutdown_hits);

    let app = Router::new()
        .route(
            "/v1/hello",
            get(|| async {
                Json(HelloResponse {
                    service: "siltbed-memoryd".to_string(),
                    version: "0.1.0-old".to_string(),
                    rpc_version: RPC_VERSION,
                    store_schema_version: 2,
                    sqlite_version: "3.51.3".to_string(),
                    pid: std::process::id(),
                })
            }),
        )
        .route(
            "/v1/human/status",
            post(|| async {
                // Intentionally omit `access_policy` just like an older memoryd.
                Json(json!({
                    "version": "0.1.0-old",
                    "rpc_version": RPC_VERSION,
                    "pid": std::process::id(),
                    "store": {
                        "sources": 0,
                        "sessions": 0,
                        "events": 0,
                        "active_memories": 0,
                        "pending_reviews": 0,
                        "issues": [],
                        "latest_seq": 0,
                        "verified_seq": 0,
                        "purge_cleanup_pending": false
                    },
                    "index_ready": true,
                    "index_applied_seq": 0,
                    "index_lag": 0,
                    "writes_halted_reason": null,
                    "source_errors": [],
                    "projects": []
                }))
            }),
        )
        .route(
            "/v1/shutdown",
            post({
                let hits = Arc::clone(&shutdown_hits_srv);
                move || async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    Json(ShutdownResponse { accepted: true })
                }
            }),
        )
        .route(
            "/v1/human/shutdown",
            post({
                let hits = Arc::clone(&shutdown_hits_srv);
                move || async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    Json(ShutdownResponse { accepted: true })
                }
            }),
        )
        .fallback(|| async {
            (
                StatusCode::NOT_FOUND,
                Json(ErrorEnvelope {
                    error: ErrorBody {
                        code: "not_found".to_string(),
                        message: "route not found".to_string(),
                    },
                }),
            )
                .into_response()
        });

    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app)
            .with_graceful_shutdown(async move {
                let _ = stop_rx.await;
            })
            .await;
    });

    // 1. `silt status` succeeds and reports that the running daemon is older / lacks access modes,
    //    NOT `human-only`.
    let status_out = env.run_piped(&["status"], None);
    assert!(
        status_out.status.success(),
        "{}",
        String::from_utf8_lossy(&status_out.stderr)
    );
    let status_stdout = String::from_utf8_lossy(&status_out.stdout);
    assert!(
        status_stdout.to_ascii_lowercase().contains("older")
            && status_stdout.to_ascii_lowercase().contains("unsupported"),
        "{status_stdout}"
    );
    assert!(!status_stdout.contains("human-only"), "{status_stdout}");

    // 2. Commands hitting the four new human routes (`access`, `access_set`, `agent_bootstrap`,
    //    `agent_recall`) fail with a clear outdated-memoryd message mentioning `silt setup`.
    let cases_path = env.work_dir.join("old_eval.jsonl");
    fs::write(
        &cases_path,
        format!(
            "{}\n",
            json!({
                "id": "c1",
                "split": "tune",
                "category": "exact",
                "queries": ["anything"],
                "cwd": null,
                "layer": "refined",
                "expect": [{ "memory": "m-1" }],
                "related": []
            })
        ),
    )
    .unwrap();

    for cmd_args in [
        vec!["access"],
        vec!["recall", "anything"],
        vec!["open", "memory", "m-1"],
        vec!["review"],
        vec!["preview", "--as", "claude_code"],
        vec!["eval", "run", "--cases", cases_path.to_str().unwrap()],
    ] {
        let out = env.run_piped(&cmd_args, None);
        assert!(
            !out.status.success(),
            "expected {cmd_args:?} to fail against older memoryd"
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("memoryd") && stderr.contains("older") && stderr.contains("silt setup"),
            "unexpected stderr for {cmd_args:?}: {stderr}"
        );
    }

    // 3. `silt setup --agent-access write-only --yes` against the older daemon fails with the
    //    same outdated-memoryd guidance and leaves client configs untouched.
    let setup_out = env.run_setup_piped(&["setup", "--agent-access", "write-only", "--yes"], None);
    assert!(!setup_out.status.success());
    let setup_err = String::from_utf8_lossy(&setup_out.stderr);
    assert!(
        setup_err.contains("memoryd")
            && setup_err.contains("older")
            && setup_err.contains("silt setup"),
        "{setup_err}"
    );
    assert_eq!(
        fs::read_to_string(env.home.join(".codex").join("config.toml")).unwrap(),
        codex_before
    );

    // 4. None of the commands auto-shut down the running older daemon.
    assert_eq!(shutdown_hits.load(Ordering::SeqCst), 0);

    let _ = stop_tx.send(());
    server.await.unwrap();
}

#[test]
fn setup_dry_run_creates_no_sidecar_files_next_to_store_db() {
    let env = Env::new("sbb3dry");
    fs::create_dir_all(env.home.join(".codex")).unwrap();

    // Initialize a clean v3 store and close it so no WAL/SHM sidecar exists.
    {
        let mut truth = TruthStore::open_or_init_at(&env.paths, 1_000).unwrap();
        truth
            .set_access_policy(Some(AgentAccessMode::WriteOnly), Some(false), 1_100)
            .unwrap();
    }

    let before = sorted_tree_entries(env.paths.root());
    assert!(
        !before
            .iter()
            .any(|p| p.ends_with("-wal") || p.ends_with("-shm")),
        "unexpected sidecar before dry-run: {before:?}"
    );

    let out = env.run_setup_piped(&["setup", "--dry-run"], None);
    assert!(
        out.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("agent_mode=write-only"));

    let after = sorted_tree_entries(env.paths.root());
    assert_eq!(
        before, after,
        "setup --dry-run must leave data directory entries untouched"
    );
}

#[test]
fn setup_aborts_with_zero_changes_when_store_is_corrupt() {
    let env = Env::new("sbb3bad");
    fs::create_dir_all(env.home.join(".claude")).unwrap();
    fs::create_dir_all(env.home.join(".codex")).unwrap();
    fs::create_dir_all(env.home.join(".gemini").join("config")).unwrap();

    // Wire up all three clients and install the program cleanly first.
    let init_out = env.run_setup_piped(&["setup", "--yes"], None);
    assert!(
        init_out.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&init_out.stdout),
        String::from_utf8_lossy(&init_out.stderr)
    );

    let claude_path = env.home.join(".claude").join("settings.json");
    let codex_path = env.home.join(".codex").join("config.toml");
    let ag_path = env
        .home
        .join(".gemini")
        .join("config")
        .join("mcp_config.json");
    let claude_before = fs::read(&claude_path).unwrap();
    let codex_before = fs::read(&codex_path).unwrap();
    let ag_before = fs::read(&ag_path).unwrap();
    let bin_before = sorted_tree_entries(&env.paths.root().join("bin"));
    let programs_before = sorted_tree_entries(&env.paths.root().join("programs"));

    // Corrupt `store.db` with non-SQLite garbage.
    fs::write(env.paths.store_db(), b"corrupt non-sqlite store bytes").unwrap();

    for setup_args in [
        vec!["setup", "--yes"],
        vec!["setup", "--dry-run"],
        vec!["setup", "--agent-access", "write-only", "--yes"],
    ] {
        let out = env.run_setup_piped(&setup_args, None);
        assert!(
            !out.status.success(),
            "expected {setup_args:?} to fail on corrupt store.db"
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(stderr.contains("silt doctor"), "{setup_args:?}: {stderr}");
        assert!(
            !stdout.contains("silt setup plan"),
            "{setup_args:?} must not emit a removal plan: {stdout}"
        );
    }

    // All three client configs and program/bin directories must remain byte-for-byte untouched.
    assert_eq!(fs::read(&claude_path).unwrap(), claude_before);
    assert_eq!(fs::read(&codex_path).unwrap(), codex_before);
    assert_eq!(fs::read(&ag_path).unwrap(), ag_before);
    assert_eq!(
        sorted_tree_entries(&env.paths.root().join("bin")),
        bin_before
    );
    assert_eq!(
        sorted_tree_entries(&env.paths.root().join("programs")),
        programs_before
    );

    // `--uninstall` must remain unaffected by a corrupt store.
    let uninstall_dry = env.run_setup_piped(&["setup", "--uninstall", "--dry-run"], None);
    assert!(
        uninstall_dry.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&uninstall_dry.stdout),
        String::from_utf8_lossy(&uninstall_dry.stderr)
    );
}

fn sorted_tree_entries(root: &Path) -> Vec<String> {
    fn walk(base: &Path, dir: &Path, out: &mut Vec<String>) {
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries {
            let entry = entry.unwrap();
            let path = entry.path();
            let rel = path
                .strip_prefix(base)
                .unwrap()
                .to_string_lossy()
                .into_owned();
            out.push(rel);
            let meta = fs::symlink_metadata(&path).unwrap();
            if meta.file_type().is_dir() {
                walk(base, &path, out);
            }
        }
    }
    let mut out = Vec::new();
    walk(root, root, &mut out);
    out.sort();
    out
}
