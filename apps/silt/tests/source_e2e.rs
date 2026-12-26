#![cfg(unix)]
#![allow(unsafe_code, clippy::too_many_lines)]

//! End-to-end CLI & MCP acceptance tests for B3 step 5 conversation sources (§8.5, §8.6):
//! - Default `silt status` has no extra `sources:` line; disabling or overriding a dir adds one
//!   summary line; restoring defaults removes it again.
//! - `silt source list` displays status, directory, default/custom, exists/missing, sessions,
//!   events, `last_ok`, errors.
//! - `silt source disable` works non-interactively (accepting both `claude-code` and `claude_code`).
//! - `silt source enable`, `set-dir`, and `reset-dir` refuse to run in non-interactive
//!   environments (`interactive_terminal_required`), and succeed with confirmation in a PTY
//!   (`enable` warns about backfill before confirming).
//! - `silt ingest --dry-run` reads all three sources via the static registry.
//! - MCP `tools/list` and tool interface remain completely unchanged.

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Output, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use siltbed_core::paths::{SILTBED_HOME_ENV, SiltbedPaths};
use siltbed_human_api::HumanClient;

fn silt_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_silt"))
}

struct Env {
    tmp: tempfile::TempDir,
    home: PathBuf,
    paths: SiltbedPaths,
    work_dir: PathBuf,
}

impl Env {
    fn new(prefix: &str) -> Self {
        let tmp = tempfile::Builder::new()
            .prefix(prefix)
            .tempdir_in("/tmp")
            .expect("create short /tmp dir");
        let home = tmp.path().join("u");
        let root = home.join(".siltbed");
        let work_dir = tmp.path().join("w");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&work_dir).unwrap();
        Self {
            tmp,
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

    fn run_piped(&self, args: &[&str]) -> Output {
        Command::new(silt_bin())
            .args(args)
            .current_dir(&self.work_dir)
            .env_clear()
            .env("HOME", &self.home)
            .env(SILTBED_HOME_ENV, self.paths.root())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .expect("run silt piped")
    }

    fn spawn_pty(&self, args: &[&str]) -> PtySession {
        let (master, slave) = open_raw_pty();
        let slave_in = slave.try_clone().expect("clone slave");
        let child = Command::new(silt_bin())
            .args(args)
            .current_dir(&self.work_dir)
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
    fn spawn(env: &Env) -> Self {
        let mut child = Command::new(silt_bin())
            .args(["mcp", "--client", "claude_code"])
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

    fn list_tools(&mut self) -> Vec<String> {
        let _ = self.request(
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

    fn finish(mut self, timeout: Duration) -> PtyResult {
        let deadline = Instant::now() + timeout;
        let status = loop {
            if let Some(st) = self.child.try_wait().expect("try_wait") {
                break st;
            }
            assert!(Instant::now() < deadline, "PTY child did not exit in time");
            std::thread::sleep(Duration::from_millis(15));
        };
        let mut stderr = String::new();
        if let Some(mut err_pipe) = self.child.stderr.take() {
            let _ = err_pipe.read_to_string(&mut stderr);
        }
        drop(self.master_writer);
        if let Some(handle) = self.reader_thread.take() {
            let _ = handle.join();
        }
        let stdout = String::from_utf8_lossy(&self.buf.lock().unwrap()).into_owned();
        PtyResult {
            status,
            stdout,
            stderr,
        }
    }
}

fn seed_claude_transcript(claude_dir: &Path, uuid: &str, text: &str) {
    let dir = claude_dir.join("projects/-work-cli");
    fs::create_dir_all(&dir).unwrap();
    let line = json!({
        "type": "user",
        "uuid": format!("u-{uuid}"),
        "timestamp": "2026-12-22T09:00:00.000Z",
        "cwd": "/work/cli",
        "origin": { "kind": "human" },
        "message": { "role": "user", "content": text }
    });
    fs::write(dir.join(format!("{uuid}.jsonl")), format!("{line}\n")).unwrap();
}

#[tokio::test]
async fn cli_source_commands_status_line_tty_gates_dry_run_and_mcp_unchanged() {
    let env = Env::new("sbsrc");
    let claude_default = env.home.join(".claude");
    fs::create_dir_all(&claude_default).unwrap();
    seed_claude_transcript(
        &claude_default,
        "019488a0-0400-7000-8000-000000000001",
        "Initial CLI test message.",
    );

    // 1. `silt ingest --dry-run` works via the static registry without contacting memoryd.
    let dry = env.run_piped(&["ingest", "--dry-run"]);
    assert!(dry.status.success());
    let dry_out = String::from_utf8_lossy(&dry.stdout);
    assert!(dry_out.contains("claude_code: sources=1 sessions=1 events=1"));
    assert!(dry_out.contains("codex: sources=0"));
    assert!(dry_out.contains("antigravity: sources=0"));

    let _daemon = env.spawn_daemon();
    env.wait_daemon_ready().await;

    let scan = env.run_piped(&["scan"]);
    assert!(scan.status.success());

    // 2. Default `silt status` has NO extra `sources:` line.
    let st_default = env.run_piped(&["status"]);
    assert!(st_default.status.success());
    let st_default_out = String::from_utf8_lossy(&st_default.stdout);
    assert!(
        !st_default_out.contains("sources:"),
        "default status must not print sources line:\n{st_default_out}"
    );

    // 3. `silt source list` displays all three sources and fields.
    let list = env.run_piped(&["source", "list"]);
    assert!(list.status.success());
    let list_out = String::from_utf8_lossy(&list.stdout);
    assert!(list_out.contains("claude-code (Claude Code) [enabled]"));
    assert!(list_out.contains("codex (Codex) [enabled]"));
    assert!(list_out.contains("antigravity (Antigravity) [enabled]"));
    assert!(list_out.contains("(default, exists)"));
    assert!(list_out.contains("sessions=1 events=1 errors=0"));
    assert!(list_out.contains("last_ok:"));

    // 4. Non-interactive `disable` works with both `claude-code` and `claude_code`.
    let dis1 = env.run_piped(&["source", "disable", "claude-code"]);
    assert!(dis1.status.success());
    let dis2 = env.run_piped(&["source", "disable", "claude_code"]);
    assert!(dis2.status.success());

    // `silt status` now prints ONE extra `sources:` line mentioning `claude-code=disabled`.
    let st_disabled = env.run_piped(&["status"]);
    assert!(st_disabled.status.success());
    let st_disabled_out = String::from_utf8_lossy(&st_disabled.stdout);
    assert_eq!(
        st_disabled_out
            .lines()
            .filter(|l| l.starts_with("sources:"))
            .count(),
        1,
        "expected exactly one sources summary line:\n{st_disabled_out}"
    );
    assert!(st_disabled_out.contains("claude-code=disabled"));

    // 5. MCP tools/list is unchanged (exact 5 tools, no source management tools).
    let mut mcp = McpChild::spawn(&env);
    let tools = mcp.list_tools();
    assert_eq!(
        tools,
        vec!["archive", "bootstrap", "open", "page", "recall", "remember"]
    );
    drop(mcp);

    // 6. Non-interactive `enable`, `set-dir`, and `reset-dir` are refused with
    //    `interactive_terminal_required` without changing state.
    let custom_dir = env.tmp.path().join("custom_claude");
    fs::create_dir_all(&custom_dir).unwrap();
    for args in [
        vec!["source", "enable", "claude-code"],
        vec![
            "source",
            "set-dir",
            "claude-code",
            custom_dir.to_str().unwrap(),
        ],
        vec!["source", "reset-dir", "claude-code"],
    ] {
        let out = env.run_piped(&args);
        assert!(
            !out.status.success(),
            "expected non-interactive refusal for {args:?}"
        );
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            err.contains("interactive_terminal_required"),
            "expected interactive_terminal_required for {args:?}, got: {err}"
        );
    }

    // 7. Interactive PTY `enable`: warns about backfill, cancelling keeps it disabled, confirming enables.
    let mut cancel_pty = env.spawn_pty(&["source", "enable", "claude-code"]);
    cancel_pty.wait_for("backfill", Duration::from_secs(5));
    cancel_pty.wait_for("[y/N]:", Duration::from_secs(5));
    cancel_pty.send_line("n");
    let cancel_res = cancel_pty.finish(Duration::from_secs(5));
    assert!(!cancel_res.status.success());
    assert!(cancel_res.stdout.contains("Cancelled."));

    let mut enable_pty = env.spawn_pty(&["source", "enable", "claude-code"]);
    enable_pty.wait_for("backfill", Duration::from_secs(5));
    enable_pty.wait_for("[y/N]:", Duration::from_secs(5));
    enable_pty.send_line("y");
    let enable_res = enable_pty.finish(Duration::from_secs(5));
    assert!(enable_res.status.success(), "stderr={}", enable_res.stderr);

    // 8. Interactive PTY `set-dir` and `reset-dir`, plus `silt status` showing custom-dir and returning to baseline.
    let mut set_dir_pty = env.spawn_pty(&[
        "source",
        "set-dir",
        "claude-code",
        custom_dir.to_str().unwrap(),
    ]);
    set_dir_pty.wait_for("[y/N]:", Duration::from_secs(5));
    set_dir_pty.send_line("y");
    let set_dir_res = set_dir_pty.finish(Duration::from_secs(5));
    assert!(
        set_dir_res.status.success(),
        "stderr={}",
        set_dir_res.stderr
    );

    let st_custom = env.run_piped(&["status"]);
    assert!(st_custom.status.success());
    let st_custom_out = String::from_utf8_lossy(&st_custom.stdout);
    assert!(st_custom_out.contains("sources:"));
    assert!(st_custom_out.contains("claude-code=custom-dir("));

    let mut reset_pty = env.spawn_pty(&["source", "reset-dir", "claude-code"]);
    reset_pty.wait_for("[y/N]:", Duration::from_secs(5));
    reset_pty.send_line("y");
    let reset_res = reset_pty.finish(Duration::from_secs(5));
    assert!(reset_res.status.success(), "stderr={}", reset_res.stderr);

    // Back to all defaults -> `silt status` once again omits `sources:`.
    let st_back = env.run_piped(&["status"]);
    assert!(st_back.status.success());
    let st_back_out = String::from_utf8_lossy(&st_back.stdout);
    assert!(
        !st_back_out.contains("sources:"),
        "status after reset-dir should omit sources line:\n{st_back_out}"
    );
}

#[test]
#[allow(clippy::too_many_lines)]
fn ingest_dry_run_respects_source_settings_custom_dir_pre_v5_and_corrupt_store() {
    use std::os::unix::fs::PermissionsExt;

    let env = Env::new("sbdry");

    // Seed default transcripts across all 3 providers + T3-hosted Antigravity + misplaced layouts.
    let claude_default = env.home.join(".claude");
    seed_claude_transcript(
        &claude_default,
        "019488a0-0600-7000-8000-000000000001",
        "Claude default message.",
    );

    let codex_dir = env.home.join(".codex/sessions/2026/12/22");
    fs::create_dir_all(&codex_dir).unwrap();
    let codex_uuid = "019488a0-0600-7000-8000-000000000002";
    let codex_head = json!({
        "type": "session_meta",
        "timestamp": "2026-12-22T09:00:00.000Z",
        "payload": {
            "id": codex_uuid,
            "cwd": "/work/codex",
            "originator": "Codex Desktop",
            "thread_source": "user"
        }
    });
    let codex_msg = json!({
        "type": "event_msg",
        "ordinal": 1,
        "timestamp": "2026-12-22T09:00:01.000Z",
        "payload": {
            "type": "item_completed",
            "item": {
                "type": "UserMessage",
                "id": "um-1",
                "content": [{ "type": "text", "text": "Codex default message." }]
            }
        }
    });
    fs::write(
        codex_dir.join(format!("rollout-2026-12-22T09-00-00-{codex_uuid}.jsonl")),
        format!("{codex_head}\n{codex_msg}\n"),
    )
    .unwrap();

    let write_agy = |logs_dir: PathBuf, text: &str| {
        fs::create_dir_all(&logs_dir).unwrap();
        let line = json!({
            "step_index": 0,
            "source": "USER_EXPLICIT",
            "type": "USER_INPUT",
            "status": "DONE",
            "created_at": "2026-12-22T09:00:00.000Z",
            "content": format!("<USER_REQUEST>{text}</USER_REQUEST>")
        });
        fs::write(logs_dir.join("transcript_full.jsonl"), format!("{line}\n")).unwrap();
    };
    write_agy(
        env.home
            .join(".gemini/antigravity/brain/agy-g1/.system_generated/logs"),
        "Agy gemini default",
    );
    write_agy(
        env.home.join(
            ".t3/userdata/providers/antigravity/inst1/antigravity-acp/brain/agy-t3/.system_generated/logs",
        ),
        "Agy t3 hosted default",
    );
    // Misplaced cross-layouts must NOT be counted by `silt ingest --dry-run`.
    write_agy(
        env.home.join(
            ".gemini/userdata/providers/antigravity/inst1/antigravity-acp/brain/agy-wrong-g/.system_generated/logs",
        ),
        "Misplaced in gemini",
    );
    write_agy(
        env.home
            .join(".t3/antigravity/brain/agy-wrong-t3/.system_generated/logs"),
        "Misplaced in t3",
    );

    // 1. No store.db yet: default behavior, zero files created under SILTBED_HOME.
    let baseline = env.run_piped(&["ingest", "--dry-run"]);
    assert!(baseline.status.success());
    let baseline_out = String::from_utf8_lossy(&baseline.stdout).into_owned();
    assert_eq!(
        baseline_out,
        "claude_code: sources=1 sessions=1 events=1 issues=0 skipped=0 read_errors=0\n\
         codex: sources=1 sessions=1 events=1 issues=0 skipped=0 read_errors=0\n\
         antigravity: sources=2 sessions=2 events=2 issues=0 skipped=0 read_errors=0\n\
         total: sources=4 sessions=4 events=4 issues=0 skipped=0 read_errors=0\n"
    );
    assert!(!env.paths.root().exists());

    // 2. Pre-v5 store (user_version = 4): defaults apply, output byte-identical, no migration.
    fs::create_dir_all(env.paths.root()).unwrap();
    let v4_sql = "
        CREATE TABLE meta (key TEXT PRIMARY KEY, value NOT NULL);
        INSERT INTO meta(key, value) VALUES
            ('store_id', 'st-v4'),
            ('store_epoch', 1),
            ('device_id', 'dev-v4'),
            ('tombstone_hmac_key', zeroblob(32)),
            ('tombstone_count', 0);
        PRAGMA user_version = 4;
    ";
    let st = Command::new("sqlite3")
        .arg(env.paths.store_db())
        .arg(v4_sql)
        .status()
        .expect("create v4 db");
    assert!(st.success());
    let v4_run = env.run_piped(&["ingest", "--dry-run"]);
    assert!(v4_run.status.success());
    assert_eq!(String::from_utf8_lossy(&v4_run.stdout), baseline_out);
    // Confirm schema version stayed 4 and no sidecars were created.
    let ver_out = Command::new("sqlite3")
        .arg("-readonly")
        .arg(env.paths.store_db())
        .arg("PRAGMA user_version;")
        .output()
        .expect("check user_version");
    assert_eq!(String::from_utf8_lossy(&ver_out.stdout).trim(), "4");
    assert!(!env.paths.store_db_wal().exists());
    assert!(!env.paths.root().join("store.db-shm").exists());
    fs::remove_file(env.paths.store_db()).unwrap();

    // 3. v5 store with claude_code disabled and antigravity pointed at a custom directory.
    let custom_agy = env.tmp.path().join("custom_agy");
    write_agy(
        custom_agy.join("antigravity/brain/agy-custom/.system_generated/logs"),
        "Custom agy transcript",
    );
    // Also place an unreadable transcript in default `.claude` so opening it would fail/count.
    let unreadable_claude = env
        .home
        .join(".claude/projects/-work-cli/019488a0-0600-7000-8000-000000000099.jsonl");
    fs::write(&unreadable_claude, "{}\n").unwrap();
    fs::set_permissions(&unreadable_claude, fs::Permissions::from_mode(0o000)).unwrap();

    {
        let mut store = siltbed_store::TruthStore::open_or_init_at(&env.paths, 1_000).unwrap();
        store
            .set_source_setting(
                siltbed_core::model::SourceProvider::ClaudeCode,
                Some(false),
                None,
                1_010,
            )
            .unwrap();
        let custom_canon = fs::canonicalize(&custom_agy).unwrap();
        store
            .set_source_setting(
                siltbed_core::model::SourceProvider::Antigravity,
                Some(true),
                Some(Some(custom_canon.to_str().unwrap())),
                1_020,
            )
            .unwrap();
    }
    let st_ckpt = Command::new("sqlite3")
        .arg(env.paths.store_db())
        .arg("PRAGMA wal_checkpoint(TRUNCATE);")
        .status()
        .expect("checkpoint store.db");
    assert!(st_ckpt.success());
    let _ = fs::remove_file(env.paths.store_db_wal());
    let _ = fs::remove_file(env.paths.root().join("store.db-shm"));

    let configured = env.run_piped(&["ingest", "--dry-run"]);
    fs::set_permissions(&unreadable_claude, fs::Permissions::from_mode(0o644)).unwrap();
    assert!(
        configured.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&configured.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&configured.stdout),
        "claude_code: disabled\n\
         codex: sources=1 sessions=1 events=1 issues=0 skipped=0 read_errors=0\n\
         antigravity: sources=1 sessions=1 events=1 issues=0 skipped=0 read_errors=0\n\
         total: sources=2 sessions=2 events=2 issues=0 skipped=0 read_errors=0\n"
    );
    // Must not create -wal/-shm sidecars.
    assert!(!env.paths.store_db_wal().exists());
    assert!(!env.paths.root().join("store.db-shm").exists());

    // 4. Corrupt source_settings (relative root_dir, and dropped table): must fail closed
    //    with non-zero exit and zero stdout (no source scanned).
    let st_rel = Command::new("sqlite3")
        .arg(env.paths.store_db())
        .arg("UPDATE source_settings SET root_dir = 'relative/bad' WHERE provider = 'antigravity';")
        .status()
        .expect("inject relative root_dir");
    assert!(st_rel.success());
    let rel_run = env.run_piped(&["ingest", "--dry-run"]);
    assert!(!rel_run.status.success());
    assert!(
        String::from_utf8_lossy(&rel_run.stdout).is_empty(),
        "must not scan any source when settings are corrupt: {}",
        String::from_utf8_lossy(&rel_run.stdout)
    );
    assert!(
        !String::from_utf8_lossy(&rel_run.stderr).is_empty(),
        "must report error on stderr"
    );

    let st_drop = Command::new("sqlite3")
        .arg(env.paths.store_db())
        .arg("DROP TABLE source_settings;")
        .status()
        .expect("drop source_settings");
    assert!(st_drop.success());
    let drop_run = env.run_piped(&["ingest", "--dry-run"]);
    assert!(!drop_run.status.success());
    assert!(String::from_utf8_lossy(&drop_run.stdout).is_empty());
    assert!(!String::from_utf8_lossy(&drop_run.stderr).is_empty());
}
