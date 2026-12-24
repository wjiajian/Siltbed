#![cfg(unix)]
#![allow(dead_code, unsafe_code)]

use std::ffi::{CStr, OsStr};
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Output, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};
use siltbed_api::agent::AgentClient;
use siltbed_api::{DAEMON_LOG_FILENAME, RPC_VERSION};
use siltbed_core::api::agent::{AgentContext, AgentRememberRequest};
use siltbed_core::api::human::DaemonStatus;
use siltbed_core::api::rpc::BootstrapProjectSelector;
use siltbed_core::model::{Category, Lifecycle, Scope, Stance};
use siltbed_core::paths::{SILTBED_HOME_ENV, SiltbedPaths};
use siltbed_core::time::format_utc_ms;
use siltbed_human_api::HumanClient;

/// Upper bound for polling daemon readiness, indexing, or cleanup in busy environments.
pub const DEFAULT_WAIT_TIMEOUT: Duration = Duration::from_secs(30);

pub fn silt_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_silt"))
}

pub fn now_ms() -> i64 {
    let dur = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock before unix epoch");
    i64::try_from(dur.as_millis()).expect("unix ms fits i64")
}

pub fn utc_rfc3339(ms: i64) -> String {
    format_utc_ms(ms)
}

pub fn now_utc_rfc3339() -> String {
    utc_rfc3339(now_ms())
}

pub fn offset_utc_rfc3339(delta_secs: i64) -> String {
    utc_rfc3339(now_ms() + delta_secs * 1_000)
}

pub fn init_fake_git_repo(dir: &Path, remote: &str, branch: &str) {
    let git_dir = dir.join(".git");
    fs::create_dir_all(&git_dir).unwrap();
    fs::write(git_dir.join("HEAD"), format!("ref: refs/heads/{branch}\n")).unwrap();
    fs::write(
        git_dir.join("config"),
        format!("[remote \"origin\"]\n\turl = {remote}\n"),
    )
    .unwrap();
}

pub fn copy_dir_recursive(src: &Path, dst: &Path) {
    if !src.exists() {
        return;
    }
    fs::create_dir_all(dst).unwrap();
    for entry in fs::read_dir(src).unwrap() {
        let entry = entry.unwrap();
        let src_path = entry.path();
        let dst_path = dst.join(entry.file_name());
        let meta = fs::symlink_metadata(&src_path).unwrap();
        if meta.file_type().is_dir() {
            copy_dir_recursive(&src_path, &dst_path);
        } else if meta.file_type().is_file() {
            fs::copy(&src_path, &dst_path).unwrap();
        }
    }
}

pub fn mode_bits(path: &Path) -> u32 {
    fs::symlink_metadata(path).unwrap().permissions().mode() & 0o777
}

pub struct TestEnv {
    dir: tempfile::TempDir,
    pub home: PathBuf,
    pub paths: SiltbedPaths,
}

/// Ends every daemon started on demand before the directory is deleted.
///
/// One that is still starting has no socket yet. It would create the deleted directory again and
/// keep running, so it is found by the daemon log it holds open as stderr.
impl Drop for TestEnv {
    fn drop(&mut self) {
        let log = self.paths.run_dir().join(DAEMON_LOG_FILENAME);
        if !log.exists() {
            return;
        }
        let Ok(out) = Command::new("lsof").arg("-t").arg("--").arg(&log).output() else {
            eprintln!("lsof is missing: daemons started on demand may keep running");
            return;
        };
        for pid in String::from_utf8_lossy(&out.stdout).lines() {
            if let Ok(pid) = pid.trim().parse::<u32>()
                && pid != std::process::id()
            {
                terminate_pid(pid);
            }
        }
    }
}

impl TestEnv {
    pub fn new(prefix: &str) -> Self {
        let dir = tempfile::Builder::new()
            .prefix(prefix)
            .tempdir_in("/tmp")
            .expect("create short /tmp dir for macOS UDS path limit");
        let home = dir.path().join("u");
        let root = dir.path().join("s");
        fs::create_dir_all(&home).unwrap();
        Self {
            dir,
            home,
            paths: SiltbedPaths::from_root(root),
        }
    }

    pub fn dir_path(&self) -> &Path {
        self.dir.path()
    }

    pub fn agent(&self) -> AgentClient {
        AgentClient::new(self.paths.clone())
    }

    pub fn human(&self) -> HumanClient {
        HumanClient::new(self.paths.clone())
    }

    /// Wrapper script pinning `HOME` to this test's private home directory for on-demand spawn.
    pub fn silt_with_private_home(&self) -> PathBuf {
        let script = self.dir.path().join("silt-private-home");
        fs::write(
            &script,
            format!(
                "#!/bin/sh\nHOME='{}' exec '{}' \"$@\"\n",
                self.home.display(),
                silt_bin().display()
            ),
        )
        .unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        script
    }

    pub fn spawn_daemon(&self, detached: bool, rust_log: Option<&str>) -> DaemonProcess {
        self.spawn_daemon_inner(detached, rust_log, None)
    }

    pub fn spawn_daemon_with_umask(
        &self,
        detached: bool,
        rust_log: Option<&str>,
        umask: libc::mode_t,
    ) -> DaemonProcess {
        self.spawn_daemon_inner(detached, rust_log, Some(umask))
    }

    fn spawn_daemon_inner(
        &self,
        detached: bool,
        rust_log: Option<&str>,
        umask: Option<libc::mode_t>,
    ) -> DaemonProcess {
        let mut cmd = Command::new(silt_bin());
        cmd.arg("daemon");
        if detached {
            cmd.arg("--detached");
        }
        cmd.env_clear()
            .env("HOME", &self.home)
            .env(SILTBED_HOME_ENV, self.paths.root())
            .stdin(Stdio::null())
            .stdout(Stdio::null());
        if let Some(level) = rust_log {
            cmd.env("RUST_LOG", level);
        }
        if !detached {
            cmd.stderr(Stdio::null());
        }
        if let Some(mask) = umask {
            // SAFETY: `libc::umask` is async-signal-safe and only affects the spawned child.
            unsafe {
                cmd.pre_exec(move || {
                    libc::umask(mask);
                    Ok(())
                });
            }
        }
        let child = cmd.spawn().expect("spawn silt daemon");
        DaemonProcess { child: Some(child) }
    }

    pub fn spawn_mcp(
        &self,
        cwd: &Path,
        client_arg: Option<&str>,
        extra_env: &[(&str, &str)],
    ) -> McpClient {
        McpClient::spawn(&self.home, &self.paths, cwd, client_arg, extra_env)
    }

    pub fn run_hook(&self, cwd: &Path, client: &str, stdin_payload: &[u8]) -> (Output, Duration) {
        let start = Instant::now();
        let mut child = Command::new(silt_bin())
            .args(["hook", "session-start", "--client", client])
            .current_dir(cwd)
            .env_clear()
            .env("HOME", &self.home)
            .env(SILTBED_HOME_ENV, self.paths.root())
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
}

pub struct DaemonProcess {
    child: Option<Child>,
}

impl DaemonProcess {
    pub fn pid(&self) -> u32 {
        self.child.as_ref().expect("daemon process handle").id()
    }

    pub fn send_signal(&self, sig: libc::c_int) {
        let pid = i32::try_from(self.pid()).expect("pid fits i32");
        // SAFETY: sending a signal to the test-owned daemon child PID.
        let rc = unsafe { libc::kill(pid, sig) };
        assert_eq!(rc, 0, "kill({pid}, {sig}) failed");
    }

    pub fn try_send_signal(&self, sig: libc::c_int) -> bool {
        let Some(child) = self.child.as_ref() else {
            return false;
        };
        let Ok(pid) = i32::try_from(child.id()) else {
            return false;
        };
        // SAFETY: sending a signal to the test-owned daemon child PID.
        unsafe { libc::kill(pid, sig) == 0 }
    }

    pub fn wait_exit(&mut self, timeout: Duration) -> std::process::ExitStatus {
        let child = self.child.as_mut().expect("daemon child");
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(status) = child.try_wait().expect("try_wait") {
                self.child = None;
                return status;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for daemon PID {} to exit",
                child.id()
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    pub fn stop(&mut self) {
        if let Some(mut child) = self.child.take() {
            if let Ok(raw) = i32::try_from(child.id()) {
                // Ensure stopped processes can receive SIGTERM.
                // SAFETY: sending SIGCONT / SIGTERM to test-owned child PID.
                unsafe {
                    let _ = libc::kill(raw, libc::SIGCONT);
                    let _ = libc::kill(raw, libc::SIGTERM);
                }
            }
            let deadline = Instant::now() + Duration::from_secs(5);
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

pub fn is_pid_alive(pid: u32) -> bool {
    let Ok(raw) = i32::try_from(pid) else {
        return false;
    };
    let mut status: libc::c_int = 0;
    // SAFETY: non-blocking waitpid with valid stack pointer.
    let _ = unsafe { libc::waitpid(raw, &raw mut status, libc::WNOHANG) };
    // SAFETY: `kill(pid, 0)` only probes process existence.
    let rc = unsafe { libc::kill(raw, 0) };
    if rc == 0 {
        return true;
    }
    std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

pub fn terminate_pid(pid: u32) {
    let Ok(raw) = i32::try_from(pid) else {
        return;
    };
    // SAFETY: sending SIGCONT / SIGTERM to test-owned daemon PID.
    unsafe {
        let _ = libc::kill(raw, libc::SIGCONT);
        let _ = libc::kill(raw, libc::SIGTERM);
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if !is_pid_alive(pid) {
            return;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    // SAFETY: escalate to SIGKILL only if the test daemon did not stop in time.
    let _ = unsafe { libc::kill(raw, libc::SIGKILL) };
}

pub struct PidCleanupGuard {
    paths: SiltbedPaths,
    pid: Option<u32>,
}

impl PidCleanupGuard {
    pub fn new(paths: SiltbedPaths) -> Self {
        Self { paths, pid: None }
    }

    pub fn track(&mut self, pid: u32) {
        self.pid = Some(pid);
    }

    pub async fn track_running(&mut self) {
        if self.pid.is_none()
            && self.paths.daemon_socket().exists()
            && let Ok(hello) = HumanClient::new(self.paths.clone()).hello().await
        {
            self.pid = Some(hello.pid);
        }
    }

    pub fn stop_now(&mut self) {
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

pub async fn wait_daemon_ready(human: &HumanClient) {
    let deadline = Instant::now() + DEFAULT_WAIT_TIMEOUT;
    loop {
        match human.hello().await {
            Ok(h) if h.rpc_version == RPC_VERSION => return,
            _ if Instant::now() < deadline => tokio::time::sleep(Duration::from_millis(25)).await,
            Err(err) => panic!("daemon did not become ready in time: {err}"),
            Ok(h) => panic!("unexpected rpc_version: {}", h.rpc_version),
        }
    }
}

pub async fn wait_index_ready(human: &HumanClient) {
    let deadline = Instant::now() + DEFAULT_WAIT_TIMEOUT;
    loop {
        match human.status().await {
            Ok(st) if st.index_ready => return,
            _ if Instant::now() < deadline => tokio::time::sleep(Duration::from_millis(25)).await,
            Ok(st) => panic!("index never became ready: {st:?}"),
            Err(err) => panic!("status failed while waiting for index: {err}"),
        }
    }
}

pub async fn wait_index_caught_up(human: &HumanClient) -> DaemonStatus {
    let deadline = Instant::now() + DEFAULT_WAIT_TIMEOUT;
    loop {
        match human.status().await {
            Ok(st) if st.index_ready && st.index_lag == Some(0) => return st,
            _ if Instant::now() < deadline => tokio::time::sleep(Duration::from_millis(25)).await,
            Ok(st) => panic!("index did not catch up in time: {st:?}"),
            Err(err) => panic!("status failed while waiting for index catch-up: {err}"),
        }
    }
}

pub async fn wait_settled(human: &HumanClient) -> DaemonStatus {
    let deadline = Instant::now() + DEFAULT_WAIT_TIMEOUT;
    loop {
        match human.status().await {
            Ok(st)
                if st.index_ready && st.index_lag == Some(0) && !st.store.purge_cleanup_pending =>
            {
                return st;
            }
            _ if Instant::now() < deadline => tokio::time::sleep(Duration::from_millis(25)).await,
            Ok(st) => panic!("daemon did not settle in time: {st:?}"),
            Err(err) => panic!("status failed while waiting for settle: {err}"),
        }
    }
}

pub fn sample_context(cwd: &str) -> AgentContext {
    AgentContext {
        provider: "claude_code".to_string(),
        native_session_id: Some("sess-e2e-1".to_string()),
        t3_thread_id: None,
        cwd: Some(cwd.to_string()),
        git_remote: None,
        git_common_dir: None,
        git_branch: Some("main".to_string()),
    }
}

pub fn sample_remember_req(
    cwd: &str,
    title: &str,
    body: &str,
    topic_key: Option<&str>,
) -> AgentRememberRequest {
    AgentRememberRequest {
        context: sample_context(cwd),
        scope: Scope::Project,
        project: BootstrapProjectSelector::Current,
        lifecycle: Lifecycle::Durable,
        topic_key: topic_key.map(str::to_string),
        memory_id: None,
        expected_version: None,
        supersedes_memory_id: None,
        category: Category::Workflow,
        stance: Stance::Affirmed,
        title: title.to_string(),
        body: body.to_string(),
        reason: "captured during e2e test".to_string(),
        quote: None,
        refs: Vec::new(),
        confidence: 1.0,
        valid_from: None,
        valid_to: None,
        expires_at: None,
        idempotency_key: None,
    }
}

fn collect_files_inner(dir: &Path, is_root: bool, out: &mut Vec<PathBuf>) {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) if !is_root && err.kind() == std::io::ErrorKind::NotFound => return,
        Err(err) => panic!("read_dir {} failed: {err}", dir.display()),
    };
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => panic!("read_dir entry under {} failed: {err}", dir.display()),
        };
        let path = entry.path();
        let meta = match fs::symlink_metadata(&path) {
            Ok(meta) => meta,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => panic!("symlink_metadata {} failed: {err}", path.display()),
        };
        if meta.file_type().is_dir() {
            collect_files_inner(&path, false, out);
        } else if meta.file_type().is_file() {
            out.push(path);
        }
    }
}

fn read_file_for_scan(file: &Path) -> Option<Vec<u8>> {
    match fs::read(file) {
        Ok(bytes) => Some(bytes),
        // Skip files deleted concurrently by a running daemon (e.g. rotated WAL, temp backup).
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
        Err(err) => panic!("read file {} for byte scan failed: {err}", file.display()),
    }
}

pub fn collect_files_recursive(dir: &Path, out: &mut Vec<PathBuf>) {
    collect_files_inner(dir, true, out);
}

pub fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && haystack.windows(needle.len()).any(|w| w == needle)
}

pub fn find_bytes_under(root: &Path, needle: &[u8]) -> Vec<PathBuf> {
    let mut files = Vec::new();
    collect_files_recursive(root, &mut files);
    let mut hits = Vec::new();
    for file in files {
        let Some(bytes) = read_file_for_scan(&file) else {
            continue;
        };
        if contains_bytes(&bytes, needle) {
            hits.push(file);
        }
    }
    hits
}

pub fn assert_bytes_present_under(root: &Path, needles: &[&str]) {
    for needle in needles {
        let hits = find_bytes_under(root, needle.as_bytes());
        assert!(
            !hits.is_empty(),
            "expected pre-purge canary bytes {needle:?} under {}",
            root.display()
        );
    }
}

pub fn assert_no_bytes_under(root: &Path, needles: &[&str]) {
    let mut files = Vec::new();
    collect_files_recursive(root, &mut files);
    assert!(!files.is_empty(), "expected files under {}", root.display());
    let mut scanned_files = 0usize;
    for file in files {
        let Some(bytes) = read_file_for_scan(&file) else {
            continue;
        };
        scanned_files += 1;
        for needle in needles {
            assert!(
                !contains_bytes(&bytes, needle.as_bytes()),
                "forbidden bytes {needle:?} still found in {}",
                file.display()
            );
        }
    }
    assert!(
        scanned_files > 0,
        "expected at least one readable file under {}",
        root.display()
    );
}

/// Produce raw UTF-8 and both JSON-escaped representations (standard `serde_json` escaping,
/// `\/` slash-escaped, and `\uXXXX` lower/upper hex for non-ASCII characters).
pub fn json_escaped_variants(raw: &str) -> Vec<String> {
    let mut out = vec![raw.to_string()];

    let std_json = serde_json::to_string(raw).unwrap();
    let inner = std_json
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .unwrap_or(&std_json)
        .to_string();
    if !out.contains(&inner) {
        out.push(inner.clone());
    }

    let slash_escaped = inner.replace('/', "\\/");
    if !out.contains(&slash_escaped) {
        out.push(slash_escaped);
    }

    let mut u_lower = String::new();
    let mut u_upper = String::new();
    for ch in raw.chars() {
        if ch.is_ascii() {
            match ch {
                '"' => {
                    u_lower.push_str("\\\"");
                    u_upper.push_str("\\\"");
                }
                '\\' => {
                    u_lower.push_str("\\\\");
                    u_upper.push_str("\\\\");
                }
                _ => {
                    u_lower.push(ch);
                    u_upper.push(ch);
                }
            }
        } else {
            let mut buf = [0u16; 2];
            for unit in ch.encode_utf16(&mut buf) {
                use std::fmt::Write as _;
                let _ = write!(u_lower, "\\u{unit:04x}");
                let _ = write!(u_upper, "\\u{unit:04X}");
            }
        }
    }
    if !out.contains(&u_lower) {
        out.push(u_lower);
    }
    if !out.contains(&u_upper) {
        out.push(u_upper);
    }
    out
}

pub async fn raw_uds_http(sock: PathBuf, request: String) -> (u16, String) {
    tokio::task::spawn_blocking(move || {
        let mut stream = UnixStream::connect(&sock).expect("connect UDS");
        if let Err(err) = stream.write_all(request.as_bytes())
            && !matches!(
                err.kind(),
                std::io::ErrorKind::BrokenPipe
                    | std::io::ErrorKind::ConnectionReset
                    // macOS says this when the daemon has already refused and closed.
                    | std::io::ErrorKind::NotConnected
            )
        {
            panic!("write request: {err}");
        }
        let _ = stream.flush();
        let mut raw = Vec::new();
        stream.read_to_end(&mut raw).expect("read response");
        let text = String::from_utf8_lossy(&raw).into_owned();
        let (head, body) = text
            .split_once("\r\n\r\n")
            .expect("valid HTTP response framing");
        let status: u16 = head
            .lines()
            .next()
            .expect("status line")
            .split_whitespace()
            .nth(1)
            .expect("status code")
            .parse()
            .expect("numeric status");
        (status, body.to_string())
    })
    .await
    .expect("spawn_blocking raw_uds_http")
}

// ---------------------------------------------------------------------------
// Direct MCP stdio client
// ---------------------------------------------------------------------------

pub struct McpClient {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next_id: u64,
}

impl McpClient {
    pub fn spawn(
        home: &Path,
        paths: &SiltbedPaths,
        cwd: &Path,
        client_arg: Option<&str>,
        extra_env: &[(&str, &str)],
    ) -> Self {
        let mut cmd = Command::new(silt_bin());
        cmd.arg("mcp");
        if let Some(client) = client_arg {
            cmd.args(["--client", client]);
        }
        cmd.current_dir(cwd)
            .env_clear()
            .env("HOME", home)
            .env(SILTBED_HOME_ENV, paths.root())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        for (k, v) in extra_env {
            cmd.env(k, v);
        }

        let mut child = cmd.spawn().expect("spawn silt mcp");
        let stdin = child.stdin.take().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        Self {
            child,
            stdin,
            stdout,
            next_id: 1,
        }
    }

    pub fn send_json(&mut self, msg: &Value) {
        let line = serde_json::to_string(msg).unwrap();
        writeln!(self.stdin, "{line}").unwrap();
        self.stdin.flush().unwrap();
    }

    pub fn recv_response(&mut self, expected_id: u64) -> Value {
        loop {
            let mut line = String::new();
            let n = self.stdout.read_line(&mut line).unwrap();
            assert!(n > 0, "silt mcp exited before replying to id={expected_id}");
            let msg: Value = serde_json::from_str(&line).expect("valid JSON-RPC line");
            if msg.get("id").and_then(Value::as_u64) == Some(expected_id) {
                return msg;
            }
        }
    }

    pub fn request(&mut self, method: &str, params: &Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        self.send_json(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        }));
        self.recv_response(id)
    }

    pub fn notify(&mut self, method: &str) {
        self.send_json(&json!({
            "jsonrpc": "2.0",
            "method": method,
        }));
    }

    pub fn initialize(&mut self, client_name: &str) -> Value {
        let resp = self.request(
            "initialize",
            &json!({
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": { "name": client_name, "version": "0.1.0" }
            }),
        );
        self.notify("notifications/initialized");
        resp
    }

    pub fn call_tool_raw(&mut self, name: &str, arguments: &Value) -> Value {
        self.request(
            "tools/call",
            &json!({
                "name": name,
                "arguments": arguments,
            }),
        )
    }

    pub fn call_tool(&mut self, name: &str, arguments: &Value) -> (bool, String) {
        let resp = self.call_tool_raw(name, arguments);
        assert!(
            resp.get("error").is_none(),
            "unexpected JSON-RPC error calling {name}: {resp}"
        );
        let result = &resp["result"];
        let is_error = result["isError"].as_bool().unwrap_or(false);
        let text = result["content"][0]["text"]
            .as_str()
            .unwrap_or("")
            .to_string();
        (is_error, text)
    }
}

impl Drop for McpClient {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

pub fn extract_field(text: &str, prefix: &str) -> String {
    text.lines()
        .find_map(|line| line.strip_prefix(prefix))
        .unwrap_or_else(|| panic!("missing {prefix} in:\n{text}"))
        .trim()
        .to_string()
}

// ---------------------------------------------------------------------------
// Synthetic vendor transcript generators (Claude, Codex, Antigravity, T3)
// ---------------------------------------------------------------------------

pub fn append_lines(path: &Path, lines: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    let mut f = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .unwrap();
    f.write_all(lines.as_bytes()).unwrap();
    f.flush().unwrap();
}

pub fn write_zst_file(path: &Path, raw: &[u8]) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    let compressed = zstd::bulk::compress(raw, 1).expect("zstd compress");
    fs::write(path, compressed).unwrap();
}

pub fn claude_session_path(home: &Path, project_slug: &str, session_uuid: &str) -> PathBuf {
    home.join(".claude/projects")
        .join(project_slug)
        .join(format!("{session_uuid}.jsonl"))
}

pub fn claude_subagent_path(
    home: &Path,
    project_slug: &str,
    parent_uuid: &str,
    agent_id: &str,
) -> PathBuf {
    home.join(".claude/projects")
        .join(project_slug)
        .join(parent_uuid)
        .join("subagents")
        .join(format!("agent-{agent_id}.jsonl"))
}

pub fn claude_user_line(cwd: &str, session_id: &str, uuid: &str, text: &str) -> String {
    claude_user_line_at(cwd, session_id, uuid, &now_utc_rfc3339(), true, text)
}

pub fn claude_user_line_at(
    cwd: &str,
    session_id: &str,
    uuid: &str,
    timestamp: &str,
    origin_human: bool,
    text: &str,
) -> String {
    let origin = if origin_human {
        json!({"kind": "human"})
    } else {
        json!({"kind": "system"})
    };
    let line = json!({
        "type": "user",
        "uuid": uuid,
        "sessionId": session_id,
        "timestamp": timestamp,
        "cwd": cwd,
        "isSidechain": false,
        "origin": origin,
        "message": {"role": "user", "content": text}
    });
    format!("{line}\n")
}

pub fn claude_assistant_text_line(
    cwd: &str,
    session_id: &str,
    uuid: &str,
    msg_id: &str,
    timestamp: &str,
    text: &str,
) -> String {
    let line = json!({
        "type": "assistant",
        "uuid": uuid,
        "sessionId": session_id,
        "timestamp": timestamp,
        "cwd": cwd,
        "isSidechain": false,
        "message": {
            "id": msg_id,
            "role": "assistant",
            "content": [{"type": "text", "text": text}]
        }
    });
    format!("{line}\n")
}

pub fn claude_tool_use_and_result_lines(
    cwd: &str,
    session_id: &str,
    prefix: &str,
    timestamp: &str,
    tool_name: &str,
    input: &Value,
    tool_output: &str,
) -> String {
    let call_id = format!("call-{prefix}");
    let tu = json!({
        "type": "assistant",
        "uuid": format!("{prefix}-tu"),
        "sessionId": session_id,
        "timestamp": timestamp,
        "cwd": cwd,
        "isSidechain": false,
        "message": {
            "id": format!("msg-{prefix}"),
            "role": "assistant",
            "content": [{
                "type": "tool_use",
                "id": call_id,
                "name": tool_name,
                "input": input
            }]
        }
    });
    let tr = json!({
        "type": "user",
        "uuid": format!("{prefix}-tr"),
        "sessionId": session_id,
        "timestamp": timestamp,
        "cwd": cwd,
        "isSidechain": false,
        "message": {
            "role": "user",
            "content": [{
                "type": "tool_result",
                "tool_use_id": call_id,
                "content": tool_output
            }]
        }
    });
    format!("{tu}\n{tr}\n")
}

pub fn claude_fork_header_line(parent_session_id: &str) -> String {
    let line = json!({
        "type": "derived-from",
        "sessions": [{"id": parent_session_id, "type": "session", "via": "fork"}]
    });
    format!("{line}\n")
}

pub fn codex_session_path(home: &Path, date_subpath: &str, ts_slug: &str, uuid: &str) -> PathBuf {
    home.join(".codex/sessions")
        .join(date_subpath)
        .join(format!("rollout-{ts_slug}-{uuid}.jsonl"))
}

pub fn codex_archived_zst_path(home: &Path, ts_slug: &str, uuid: &str) -> PathBuf {
    home.join(".codex/archived_sessions")
        .join(format!("rollout-{ts_slug}-{uuid}.jsonl.zst"))
}

pub fn codex_session_meta_line(
    uuid: &str,
    cwd: &str,
    originator: &str,
    thread_source: &str,
    timestamp: &str,
) -> String {
    let line = json!({
        "timestamp": timestamp,
        "type": "session_meta",
        "ordinal": 0,
        "payload": {
            "id": uuid,
            "cwd": cwd,
            "originator": originator,
            "thread_source": thread_source,
            "source": "desktop",
            "cli_version": "0.175.0"
        }
    });
    format!("{line}\n")
}

pub fn codex_user_line(ordinal: i64, id: &str, timestamp: &str, text: &str) -> String {
    let line = json!({
        "timestamp": timestamp,
        "type": "event_msg",
        "ordinal": ordinal,
        "payload": {
            "type": "item_completed",
            "item": {
                "type": "UserMessage",
                "id": id,
                "content": [{"type": "text", "text": text}]
            }
        }
    });
    format!("{line}\n")
}

pub fn codex_assistant_line(ordinal: i64, id: &str, timestamp: &str, text: &str) -> String {
    let line = json!({
        "timestamp": timestamp,
        "type": "event_msg",
        "ordinal": ordinal,
        "payload": {
            "type": "item_completed",
            "item": {
                "type": "AgentMessage",
                "id": id,
                "phase": "final_answer",
                "content": [{"type": "Text", "text": text}]
            }
        }
    });
    format!("{line}\n")
}

pub fn codex_command_line(
    ordinal: i64,
    id: &str,
    timestamp: &str,
    command: &str,
    output: &str,
) -> String {
    let line = json!({
        "timestamp": timestamp,
        "type": "event_msg",
        "ordinal": ordinal,
        "payload": {
            "type": "item_completed",
            "item": {
                "type": "CommandExecution",
                "id": id,
                "command": command,
                "exit_code": 0,
                "aggregated_output": output
            }
        }
    });
    format!("{line}\n")
}

pub fn agy_log_path(home: &Path, conv_id: &str) -> PathBuf {
    home.join(".gemini/antigravity/brain")
        .join(conv_id)
        .join(".system_generated/logs/transcript_full.jsonl")
}

pub fn agy_user_line(
    step_index: i64,
    timestamp: &str,
    wrap_user_request: bool,
    text: &str,
) -> String {
    let content = if wrap_user_request {
        format!("<USER_REQUEST>\n{text}\n</USER_REQUEST>")
    } else {
        text.to_string()
    };
    let line = json!({
        "step_index": step_index,
        "source": "USER_EXPLICIT",
        "type": "USER_INPUT",
        "status": "DONE",
        "created_at": timestamp,
        "content": content
    });
    format!("{line}\n")
}

pub fn agy_model_line(
    step_index: i64,
    timestamp: &str,
    status: &str,
    content: &str,
    tool_calls: Option<Value>,
) -> String {
    let mut obj = json!({
        "step_index": step_index,
        "source": "MODEL",
        "type": "PLANNER_RESPONSE",
        "status": status,
        "created_at": timestamp,
        "content": content
    });
    if let Some(tc) = tool_calls {
        obj["tool_calls"] = tc;
    }
    format!("{obj}\n")
}

pub fn agy_tool_line(step_index: i64, timestamp: &str, content: &str) -> String {
    let line = json!({
        "step_index": step_index,
        "source": "TOOL",
        "type": "GENERIC",
        "status": "DONE",
        "created_at": timestamp,
        "content": content
    });
    format!("{line}\n")
}

// ---------------------------------------------------------------------------
// Synthetic T3 SQLite database builder (via system `sqlite3` CLI; no rusqlite)
// ---------------------------------------------------------------------------

const T3_SCHEMA_SQL: &str = "
PRAGMA journal_mode = WAL;
CREATE TABLE projection_projects (
    project_id TEXT PRIMARY KEY,
    title TEXT NOT NULL,
    workspace_root TEXT NOT NULL,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    deleted_at TEXT
);
CREATE TABLE orchestration_v2_projection_threads (
    thread_id TEXT PRIMARY KEY,
    project_id TEXT NOT NULL,
    title TEXT NOT NULL,
    active_provider_thread_id TEXT,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    archived_at TEXT,
    deleted_at TEXT,
    payload_json TEXT NOT NULL
);
CREATE TABLE orchestration_v2_projection_provider_threads (
    provider_thread_id TEXT PRIMARY KEY,
    thread_id TEXT,
    driver TEXT,
    status TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    payload_json TEXT NOT NULL
);
CREATE TABLE orchestration_v2_projection_messages (
    message_id TEXT PRIMARY KEY,
    thread_id TEXT NOT NULL,
    role TEXT NOT NULL,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    payload_json TEXT NOT NULL
);
CREATE INDEX orchestration_v2_projection_messages_thread_created_idx
    ON orchestration_v2_projection_messages(thread_id, created_at, message_id);
";

fn sqlite_exec(db_path: &Path, sql: &str) {
    let output = Command::new("sqlite3")
        .arg(db_path)
        .arg(sql)
        .output()
        .expect("run sqlite3 CLI");
    assert!(
        output.status.success(),
        "sqlite3 failed: stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn sql_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

pub fn init_t3_db(home: &Path) -> PathBuf {
    let db_path = home.join(".t3/userdata/statev2.sqlite");
    fs::create_dir_all(db_path.parent().unwrap()).unwrap();
    sqlite_exec(&db_path, T3_SCHEMA_SQL);
    db_path
}

pub fn insert_t3_project(db: &Path, project_id: &str, workspace_root: &str) {
    let sql = format!(
        "INSERT OR REPLACE INTO projection_projects(project_id, title, workspace_root, created_at, updated_at)
         VALUES ({}, {}, {}, '2026-12-22T00:00:00.000Z', '2026-12-22T00:00:00.000Z');",
        sql_quote(project_id),
        sql_quote(project_id),
        sql_quote(workspace_root),
    );
    sqlite_exec(db, &sql);
}

pub fn insert_t3_thread(
    db: &Path,
    thread_id: &str,
    project_id: &str,
    title: &str,
    active_run: &str,
    lineage_json: &str,
) {
    let sql = format!(
        "INSERT OR REPLACE INTO orchestration_v2_projection_threads(
            thread_id, project_id, title, active_provider_thread_id, created_at, updated_at, payload_json
         ) VALUES ({}, {}, {}, {}, '2026-12-22T09:00:00.000Z', '2026-12-22T09:00:00.000Z', {});",
        sql_quote(thread_id),
        sql_quote(project_id),
        sql_quote(title),
        sql_quote(active_run),
        sql_quote(lineage_json),
    );
    sqlite_exec(db, &sql);
}

pub fn insert_t3_provider_thread(
    db: &Path,
    provider_thread_id: &str,
    thread_id: &str,
    driver: &str,
    native_id: &str,
) {
    let payload = json!({
        "nativeThreadRef": {
            "driver": driver,
            "nativeId": native_id,
            "strength": "strong"
        }
    })
    .to_string();
    let sql = format!(
        "INSERT OR REPLACE INTO orchestration_v2_projection_provider_threads(
            provider_thread_id, thread_id, driver, status, updated_at, payload_json
         ) VALUES ({}, {}, {}, 'active', '2026-12-22T09:00:00.000Z', {});",
        sql_quote(provider_thread_id),
        sql_quote(thread_id),
        sql_quote(driver),
        sql_quote(&payload),
    );
    sqlite_exec(db, &sql);
}

pub fn insert_t3_message(
    db: &Path,
    message_id: &str,
    thread_id: &str,
    created_at: &str,
    created_by: &str,
    creation_source: &str,
    text: &str,
) {
    let payload = json!({
        "createdBy": created_by,
        "creationSource": creation_source,
        "text": text
    })
    .to_string();
    let sql = format!(
        "INSERT OR REPLACE INTO orchestration_v2_projection_messages(
            message_id, thread_id, role, created_at, updated_at, payload_json
         ) VALUES ({}, {}, 'user', {}, {}, {});",
        sql_quote(message_id),
        sql_quote(thread_id),
        sql_quote(created_at),
        sql_quote(created_at),
        sql_quote(&payload),
    );
    sqlite_exec(db, &sql);
}

pub fn insert_t3_delegated_message(
    db: &Path,
    message_id: &str,
    thread_id: &str,
    created_at: &str,
    text: &str,
) {
    let payload = json!({
        "createdBy": "agent",
        "creationSource": "delegated",
        "text": text,
        "delegatedCompletion": {"status": "completed"}
    })
    .to_string();
    let sql = format!(
        "INSERT OR REPLACE INTO orchestration_v2_projection_messages(
            message_id, thread_id, role, created_at, updated_at, payload_json
         ) VALUES ({}, {}, 'user', {}, {}, {});",
        sql_quote(message_id),
        sql_quote(thread_id),
        sql_quote(created_at),
        sql_quote(created_at),
        sql_quote(&payload),
    );
    sqlite_exec(db, &sql);
}

// ---------------------------------------------------------------------------
// Deterministic PRNG (splitmix64) for reproducible randomized tests
// ---------------------------------------------------------------------------

pub struct DeterministicRng {
    state: u64,
}

impl DeterministicRng {
    pub const fn new(seed: u64) -> Self {
        Self { state: seed }
    }

    pub fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    pub fn gen_range_u64(&mut self, lo: u64, hi_exclusive: u64) -> u64 {
        assert!(lo < hi_exclusive);
        lo + (self.next_u64() % (hi_exclusive - lo))
    }

    pub fn gen_usize(&mut self, bound: usize) -> usize {
        assert!(bound > 0);
        usize::try_from(self.next_u64() % u64::try_from(bound).unwrap()).unwrap()
    }
}

/// Query the OS passwd database for the real home directory without touching the filesystem.
pub fn real_home_dir_via_passwd() -> Option<PathBuf> {
    let uid = unsafe { libc::getuid() };
    let mut buf = vec![0u8; 16_384];
    let mut pwd = std::mem::MaybeUninit::<libc::passwd>::zeroed();
    let mut result: *mut libc::passwd = std::ptr::null_mut();
    let rc = unsafe {
        libc::getpwuid_r(
            uid,
            pwd.as_mut_ptr(),
            buf.as_mut_ptr().cast::<libc::c_char>(),
            buf.len(),
            &raw mut result,
        )
    };
    if rc != 0 || result.is_null() {
        return None;
    }
    let pw_dir = unsafe { pwd.assume_init().pw_dir };
    if pw_dir.is_null() {
        return None;
    }
    let bytes = unsafe { CStr::from_ptr(pw_dir) }.to_bytes();
    (!bytes.is_empty()).then(|| PathBuf::from(OsStr::from_bytes(bytes)))
}
