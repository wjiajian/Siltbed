#![cfg(unix)]
#![allow(clippy::too_many_lines)]

//! End-to-end CLI tests for `silt reflect`, `silt status`, and `silt doctor` (§10.6–§10.7).
//!
//! Uses isolated short `/tmp` directories with cleared environments, fake local scripts,
//! and loopback HTTP servers. Never invokes real `claude` / `codex` binaries or external hosts.

use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::json;
use siltbed_core::api::human::{AccessPolicy, DaemonStatus, MemoryImportSummary};
use siltbed_core::api::read::StoreStatus;
use siltbed_core::api::rpc::{ErrorBody, ErrorEnvelope, HelloResponse, RPC_VERSION};
use siltbed_core::paths::{SILTBED_HOME_ENV, SiltbedPaths};
use siltbed_human_api::HumanClient;
use tokio::sync::oneshot;

fn silt_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_silt"))
}

struct CliEnv {
    _tmp: tempfile::TempDir,
    home: PathBuf,
    paths: SiltbedPaths,
}

impl CliEnv {
    fn new(prefix: &str) -> Self {
        let tmp = tempfile::Builder::new()
            .prefix(prefix)
            .tempdir_in("/tmp")
            .expect("create short /tmp dir");
        let home = tmp.path().join("u");
        let root = tmp.path().join("s");
        fs::create_dir_all(&home).unwrap();
        Self {
            _tmp: tmp,
            home,
            paths: SiltbedPaths::from_root(root),
        }
    }

    fn run(&self, args: &[&str]) -> Output {
        Command::new(silt_bin())
            .args(args)
            .env_clear()
            .env("HOME", &self.home)
            .env(SILTBED_HOME_ENV, self.paths.root())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .expect("run silt")
    }

    fn run_with_stdin(&self, args: &[&str], stdin_data: &str) -> Output {
        let mut child = Command::new(silt_bin())
            .args(args)
            .env_clear()
            .env("HOME", &self.home)
            .env(SILTBED_HOME_ENV, self.paths.root())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn silt");
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(stdin_data.as_bytes());
        }
        child.wait_with_output().expect("wait silt")
    }
}

fn write_fake_script(dir: &Path, name: &str, body: &str) -> PathBuf {
    let path = dir.join(name);
    fs::write(&path, format!("#!/bin/sh\nset -eu\n{body}\n")).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
    path
}

fn write_config(paths: &SiltbedPaths, toml: &str) {
    fs::create_dir_all(paths.root()).unwrap();
    fs::write(paths.config_file(), toml).unwrap();
}

fn is_pid_alive(pid: u32) -> bool {
    Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

fn read_full_http_request(stream: &mut TcpStream) -> (String, Option<usize>, usize) {
    stream.set_nonblocking(false).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut req_buf = Vec::new();
    let mut tmp = [0u8; 4096];
    let mut content_len = None;
    let mut chunked = false;
    let mut header_end = None;
    loop {
        match stream.read(&mut tmp) {
            Ok(0) => break,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => panic!("fake HTTP server read failed: {e}"),
            Ok(n) => {
                req_buf.extend_from_slice(&tmp[..n]);
                if header_end.is_none()
                    && let Some(pos) = req_buf.windows(4).position(|w| w == b"\r\n\r\n")
                {
                    header_end = Some(pos + 4);
                    let hdr = String::from_utf8_lossy(&req_buf[..pos]);
                    for line in hdr.lines() {
                        if let Some((k, v)) = line.split_once(':') {
                            if k.eq_ignore_ascii_case("content-length") {
                                content_len = v.trim().parse::<usize>().ok();
                            } else if k.eq_ignore_ascii_case("transfer-encoding")
                                && v.to_ascii_lowercase().contains("chunked")
                            {
                                chunked = true;
                            }
                        }
                    }
                }
                if let Some(hend) = header_end {
                    if let Some(clen) = content_len {
                        if req_buf.len() >= hend + clen {
                            break;
                        }
                    } else if chunked {
                        if req_buf[hend..].windows(5).any(|w| w == b"0\r\n\r\n") {
                            break;
                        }
                    } else {
                        break;
                    }
                }
            }
        }
    }
    let hend = header_end.expect("fake HTTP server did not receive full headers");
    let body_len = req_buf.len().saturating_sub(hend);
    if let Some(clen) = content_len {
        assert_eq!(body_len, clen, "fake HTTP server read truncated body");
    }
    (
        String::from_utf8_lossy(&req_buf).into_owned(),
        content_len,
        body_len,
    )
}

/// RAII guard for a spawned `silt daemon` child so it is ALWAYS terminated and reaped on both
/// normal completion and test panic (declare AFTER `CliEnv` so daemon stops before temp dir drops).
struct DaemonGuard {
    child: Child,
    pid: u32,
}

impl DaemonGuard {
    fn spawn(env: &CliEnv) -> Self {
        let child = Command::new(silt_bin())
            .arg("daemon")
            .env_clear()
            .env("HOME", &env.home)
            .env(SILTBED_HOME_ENV, env.paths.root())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn daemon");
        let pid = child.id();
        Self { child, pid }
    }

    fn pid(&self) -> u32 {
        self.pid
    }

    async fn stop_and_assert_exited(mut self, client: &HumanClient) {
        let _ = client.shutdown().await;
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if let Ok(Some(_)) = self.child.try_wait() {
                assert!(
                    !is_pid_alive(self.pid),
                    "daemon pid {} still alive after exit",
                    self.pid
                );
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        self.terminate_now();
        assert!(
            !is_pid_alive(self.pid),
            "daemon pid {} still alive after forced termination",
            self.pid
        );
    }

    fn terminate_now(&mut self) {
        if matches!(self.child.try_wait(), Ok(Some(_))) {
            return;
        }
        let _ = Command::new("kill")
            .args(["-TERM", &self.pid.to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            if matches!(self.child.try_wait(), Ok(Some(_))) {
                return;
            }
            thread::sleep(Duration::from_millis(20));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for DaemonGuard {
    fn drop(&mut self) {
        self.terminate_now();
    }
}

#[test]
fn reflect_engines_checks_executable_without_running_program_and_sanitizes_output() {
    let env = CliEnv::new("sbrcli1");
    let sentinel = env.home.join("must_not_run.sentinel");
    let good_script = write_fake_script(
        &env.home,
        "fake-claude-no-exec",
        &format!("touch \"{}\"", sentinel.display()),
    );
    let non_exec = env.home.join("non-exec-codex");
    fs::write(&non_exec, "#!/bin/sh\nexit 0\n").unwrap();
    fs::set_permissions(&non_exec, fs::Permissions::from_mode(0o600)).unwrap();

    // Secret file for valid OpenAI-compatible engine (`0600` in `<root>/secrets/my-key`).
    fs::create_dir_all(env.paths.secrets_dir()).unwrap();
    fs::set_permissions(env.paths.secrets_dir(), fs::Permissions::from_mode(0o700)).unwrap();
    let secret_path = env.paths.secrets_dir().join("my-key");
    fs::write(&secret_path, "dummy-test-token\n").unwrap();
    fs::set_permissions(&secret_path, fs::Permissions::from_mode(0o600)).unwrap();

    // Include an ANSI escape sequence inside an engine's model to verify terminal sanitization.
    write_config(
        &env.paths,
        &format!(
            r#"version = 1

[reflect]
claude_code = "claude"
codex = "codex"

[reflect.engines.claude]
kind = "claude-code"
program = "{}"

[reflect.engines.codex]
kind = "codex"
program = "{}"

[reflect.engines.ok-api]
kind = "openai-compatible"
base_url = "https://api.example.com/v1"
model = "gpt-5-mini"
api_key = "file:my-key"

[reflect.engines.missing-key-api]
kind = "openai-compatible"
base_url = "https://api.example.com/v1"
model = "gpt-5-mini"
api_key = "file:no-such-key"

[reflect.engines.bad-ansi]
kind = "openai-compatible"
base_url = "http://remote.example.com/v1"
model = "evil\u001b[31mmodel"
"#,
            good_script.display(),
            non_exec.display()
        ),
    );

    let out = env.run(&["reflect", "engines"]);
    assert!(out.status.success(), "reflect engines failed: {out:?}");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        !sentinel.exists(),
        "`silt reflect engines` MUST NOT execute local programs!"
    );
    assert!(
        !stdout.contains('\x1b'),
        "ANSI escape sequences must be stripped from CLI output: {stdout:?}"
    );
    assert!(stdout.contains("claude") && stdout.contains("可用"));
    assert!(stdout.contains("codex") && stdout.contains("缺失或不可执行"));
    assert!(stdout.contains("ok-api") && stdout.contains("密钥(my-key)可用"));
    assert!(stdout.contains("missing-key-api") && stdout.contains("密钥(no-such-key)缺失或无效"));
    assert!(stdout.contains("bad-ansi") && stdout.contains("insecure_base_url"));
}

#[test]
fn reflect_test_runs_without_daemon_or_db_requires_confirm_and_maps_program_unsupported() {
    let env = CliEnv::new("sbrcli2");
    let sentinel = env.home.join("test_ran.sentinel");

    // 1. Fake `claude-code` script that echoes one valid proposal grounded in the hardcoded sample.
    let ok_script = write_fake_script(
        &env.home,
        "fake-claude-ok",
        &format!(
            r#"
/usr/bin/touch "{sentinel}"
/bin/cat > /dev/null
printf '%s\n' '{{"structured_output":{{"items":[{{"action":"new","category":"workflow","title":"提交前先检查","body":"每次提交前先跑 cargo fmt 和 cargo test。","reason":"仓库约定","from":"U1","quote":"每次提交前都先跑 cargo fmt 和 cargo test"}}]}}}}'
"#,
            sentinel = sentinel.display()
        ),
    );

    // 2. Fake `claude-code` script returning unknown-flag error (`program_unsupported`).
    let unsupported_script = write_fake_script(
        &env.home,
        "fake-claude-old",
        r#"
echo "error: unknown option '--no-session-persistence'" >&2
exit 1
"#,
    );

    // 2b. Fake `claude-code` script that returns valid JSON but leaves a session file referencing $PWD.
    let leak_proj = env.home.join(".claude").join("projects").join("leak-cli");
    fs::create_dir_all(&leak_proj).unwrap();
    let leaking_script = write_fake_script(
        &env.home,
        "fake-claude-leak",
        &format!(
            r#"
/bin/cat > /dev/null
printf '{{"type":"user","cwd":"%s"}}\n' "$PWD" > "{}/leaked.jsonl"
printf '%s\n' '{{"structured_output":{{"items":[]}}}}'
"#,
            leak_proj.display()
        ),
    );

    // 3. Loopback OpenAI-compatible HTTP server.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let stop_http = Arc::new(AtomicBool::new(false));
    let stop_http_bg = Arc::clone(&stop_http);
    listener.set_nonblocking(true).unwrap();
    let http_thread = thread::spawn(move || {
        let content_json = json!({
            "items": [{
                "action": "new",
                "category": "preference",
                "title": "使用简短中文回复",
                "body": "回复统一用简短中文。",
                "reason": "回复习惯",
                "from": "U1",
                "quote": "回复统一用简短中文"
            }]
        })
        .to_string();
        let body = json!({
            "choices": [{ "message": { "content": content_json } }]
        })
        .to_string();
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let limit = Instant::now() + Duration::from_secs(15);
        while !stop_http_bg.load(Ordering::SeqCst) && Instant::now() < limit {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let (_raw, clen, body_len) = read_full_http_request(&mut stream);
                    if let Some(expected) = clen {
                        assert_eq!(body_len, expected);
                    }
                    let _ = stream.write_all(resp.as_bytes());
                    let _ = stream.flush();
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }
    });

    write_config(
        &env.paths,
        &format!(
            r#"version = 1

[reflect.engines.claude-ok]
kind = "claude-code"
program = "{}"

[reflect.engines.claude-old]
kind = "claude-code"
program = "{}"

[reflect.engines.claude-leak]
kind = "claude-code"
program = "{}"

[reflect.engines.local-http]
kind = "openai-compatible"
base_url = "http://{addr}/v1"
model = "demo-model"
"#,
            ok_script.display(),
            unsupported_script.display(),
            leaking_script.display(),
        ),
    );

    // Confirm neither daemon socket nor store.db exists.
    assert!(!env.paths.daemon_socket().exists());
    assert!(!env.paths.store_db().exists());

    // Piping "no\n" aborts without running the program.
    let aborted = env.run_with_stdin(&["reflect", "test", "claude-ok"], "no\n");
    assert!(!aborted.status.success());
    assert!(!sentinel.exists(), "aborted test must not run script");
    assert!(String::from_utf8_lossy(&aborted.stdout).contains("已取消"));

    // Piping "yes\n" succeeds against fake script with NO daemon and NO store.db!
    let ok_out = env.run_with_stdin(&["reflect", "test", "claude-ok"], "yes\n");
    assert!(ok_out.status.success(), "reflect test failed: {ok_out:?}");
    let ok_stdout = String::from_utf8_lossy(&ok_out.stdout);
    assert!(ok_stdout.contains("测试通过"));
    assert!(ok_stdout.contains("1 条有效提议"));
    assert!(sentinel.exists());
    assert!(
        !env.paths.store_db().exists(),
        "`silt reflect test` must NOT open or create store.db"
    );

    // Piping "yes\n" against loopback HTTP engine succeeds.
    let http_out = env.run_with_stdin(&["reflect", "test", "local-http"], "yes\n");
    assert!(
        http_out.status.success(),
        "reflect test local-http failed: {http_out:?}"
    );
    assert!(String::from_utf8_lossy(&http_out.stdout).contains("测试通过"));

    // `program_unsupported` maps to exact Chinese guidance required by §10.4 / §10.6.
    let unsup_out = env.run_with_stdin(&["reflect", "test", "claude-old"], "yes\n");
    assert!(!unsup_out.status.success());
    let unsup_err = String::from_utf8_lossy(&unsup_out.stderr);
    assert!(
        unsup_err.contains("这个版本的程序不支持所需的参数，请更新"),
        "expected program_unsupported Chinese message, got: {unsup_err}"
    );

    // Shared leftover-session check: leaking script fails `silt reflect test` with `session_left_behind` (§10.8).
    let leak_out = env.run_with_stdin(&["reflect", "test", "claude-leak"], "yes\n");
    assert!(!leak_out.status.success());
    let leak_err = String::from_utf8_lossy(&leak_out.stderr);
    assert!(
        leak_err.contains("session_left_behind"),
        "expected session_left_behind error from shared leftover check, got: {leak_err}"
    );

    stop_http.store(true, Ordering::SeqCst);
    let _ = http_thread.join();
}

#[test]
fn reflect_allow_requires_interactive_tty_and_has_no_yes_or_force_flag() {
    let env = CliEnv::new("sbrcli3");

    // Non-interactive stdin/stdout MUST fail immediately.
    let non_tty = env.run(&["reflect", "allow"]);
    assert!(!non_tty.status.success());
    let err = String::from_utf8_lossy(&non_tty.stderr);
    assert!(
        err.contains("interactive") || err.contains("终端"),
        "expected interactive terminal error, got: {err}"
    );

    // `--yes` and `--force` flags MUST NOT exist!
    let with_yes = env.run(&["reflect", "allow", "--yes"]);
    assert!(!with_yes.status.success());
    assert!(
        String::from_utf8_lossy(&with_yes.stderr).contains("--yes"),
        "expected clap unknown-argument rejection for --yes"
    );

    let with_force = env.run(&["reflect", "allow", "--force"]);
    assert!(!with_force.status.success());
    assert!(
        String::from_utf8_lossy(&with_force.stderr).contains("--force"),
        "expected clap unknown-argument rejection for --force"
    );
}

#[tokio::test]
async fn reflect_status_revoke_run_and_status_doctor_against_real_daemon() {
    let env = CliEnv::new("sbrcli4");

    // Without daemon: `silt doctor` exits 0 and shows `reflect: off`.
    let doc_off = env.run(&["doctor"]);
    assert!(doc_off.status.success(), "doctor off failed: {doc_off:?}");
    let doc_off_out = String::from_utf8_lossy(&doc_off.stdout);
    assert!(
        doc_off_out.contains("reflect:") && doc_off_out.contains("off"),
        "expected reflect line in doctor output: {doc_off_out}"
    );

    // Start real daemon with RAII guard so it is ALWAYS stopped/reaped even on test panic.
    let daemon = DaemonGuard::spawn(&env);
    let daemon_pid = daemon.pid();

    let client = HumanClient::new(env.paths.clone());
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if client.hello().await.is_ok() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // `silt status` includes `reflect:  off`.
    let status = env.run(&["status"]);
    assert!(status.status.success(), "status failed: {status:?}");
    let status_out = String::from_utf8_lossy(&status.stdout);
    assert!(
        status_out.contains("reflect:") && status_out.contains("off"),
        "expected reflect line in status output: {status_out}"
    );

    // `silt reflect status`, `silt reflect revoke`, `silt reflect run` all work cleanly.
    let r_status = env.run(&["reflect", "status"]);
    assert!(r_status.status.success());
    assert!(String::from_utf8_lossy(&r_status.stdout).contains("未开启"));

    let r_revoke = env.run(&["reflect", "revoke"]);
    assert!(r_revoke.status.success());
    assert!(String::from_utf8_lossy(&r_revoke.stdout).contains("已撤销"));

    let r_run = env.run(&["reflect", "run"]);
    assert!(r_run.status.success());
    assert!(String::from_utf8_lossy(&r_run.stdout).contains("未启动整理"));

    // Configure an invalid `[reflect]` block -> `silt doctor` reports configuration error cleanly.
    write_config(
        &env.paths,
        "version = 1\n[reflect]\nclaude_code = \"missing\"\n",
    );
    let doc_bad = env.run(&["doctor"]);
    assert!(!doc_bad.status.success());
    let doc_bad_out = String::from_utf8_lossy(&doc_bad.stdout);
    assert!(
        doc_bad_out.contains("reflect:") && doc_bad_out.contains("missing_reflect_engine"),
        "expected invalid reflect diagnostics in doctor output: {doc_bad_out}"
    );

    daemon.stop_and_assert_exited(&client).await;
    assert!(
        !is_pid_alive(daemon_pid),
        "daemon pid {daemon_pid} must not linger after test ends"
    );
}

#[tokio::test]
async fn daemon_guard_stops_and_reaps_spawned_daemon_on_early_drop() {
    let env = CliEnv::new("sbrcli6");
    let pid = {
        let daemon = DaemonGuard::spawn(&env);
        let pid = daemon.pid();
        let client = HumanClient::new(env.paths.clone());
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if client.hello().await.is_ok() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(is_pid_alive(pid), "daemon must be running before drop");
        pid
        // `daemon` drops here WITHOUT calling `shutdown` (simulating a failing test panic).
    };
    assert!(
        !is_pid_alive(pid),
        "DaemonGuard Drop must stop and reap daemon pid {pid}"
    );
}

#[tokio::test]
async fn status_doctor_and_reflect_commands_handle_outdated_daemon_404_gracefully() {
    let env = CliEnv::new("sbrcli5");
    fs::create_dir_all(env.paths.run_dir()).unwrap();

    // Mock an older daemon that implements `/v1/hello` and `/v1/human/status`,
    // but returns 404 (`not_found`) for `/v1/human/reflect*`.
    let sock = env.paths.validated_daemon_socket().unwrap();
    let listener = tokio::net::UnixListener::bind(&sock).unwrap();
    let app = Router::new()
        .route(
            "/v1/hello",
            get(|| async {
                Json(HelloResponse {
                    service: "siltbed-memoryd".into(),
                    version: "0.0.1-old".into(),
                    rpc_version: RPC_VERSION,
                    store_schema_version: 5,
                    sqlite_version: "3.51.3".into(),
                    pid: std::process::id(),
                })
            }),
        )
        .route(
            "/v1/human/status",
            post(|| async {
                Json(DaemonStatus {
                    version: "0.0.1-old".into(),
                    rpc_version: RPC_VERSION,
                    pid: std::process::id(),
                    index_ready: true,
                    index_applied_seq: Some(0),
                    index_lag: Some(0),
                    writes_halted_reason: None,
                    access_policy: Some(AccessPolicy::default_full()),
                    store: StoreStatus {
                        sources: 0,
                        sessions: 0,
                        events: 0,
                        active_memories: 0,
                        pending_reviews: 0,
                        latest_seq: 0,
                        verified_seq: 0,
                        purge_cleanup_pending: false,
                        issues: vec![],
                    },
                    memory_imports: MemoryImportSummary::default(),
                    projects: vec![],
                    source_errors: vec![],
                    embedding: None,
                })
            }),
        )
        .fallback(post(|| async {
            (
                StatusCode::NOT_FOUND,
                Json(ErrorEnvelope {
                    error: ErrorBody {
                        code: "not_found".into(),
                        message: "route not found".into(),
                    },
                }),
            )
                .into_response()
        }));

    let (tx, rx) = oneshot::channel::<()>();
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app)
            .with_graceful_shutdown(async move {
                let _ = rx.await;
            })
            .await;
    });

    // 1. `silt status` MUST succeed (exit 0) and report older daemon without reflect support.
    let home = env.home.clone();
    let root = env.paths.root().to_path_buf();
    let st_out = tokio::task::spawn_blocking(move || {
        Command::new(silt_bin())
            .args(["status"])
            .env_clear()
            .env("HOME", &home)
            .env(SILTBED_HOME_ENV, &root)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .expect("run silt status")
    })
    .await
    .unwrap();
    assert!(st_out.status.success(), "silt status failed: {st_out:?}");
    let st_stdout = String::from_utf8_lossy(&st_out.stdout);
    assert!(
        st_stdout.contains("reflect:") && st_stdout.contains("older version"),
        "expected older-daemon reflect line in `silt status`, got: {st_stdout}"
    );

    // 2. `silt doctor` MUST succeed (exit 0) and note that the running daemon is older.
    let home = env.home.clone();
    let root = env.paths.root().to_path_buf();
    let doc_out = tokio::task::spawn_blocking(move || {
        Command::new(silt_bin())
            .args(["doctor"])
            .env_clear()
            .env("HOME", &home)
            .env(SILTBED_HOME_ENV, &root)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .expect("run silt doctor")
    })
    .await
    .unwrap();
    assert!(doc_out.status.success(), "silt doctor failed: {doc_out:?}");
    let doc_stdout = String::from_utf8_lossy(&doc_out.stdout);
    assert!(
        doc_stdout.contains("reflect_live:") && doc_stdout.contains("older version"),
        "expected older-daemon note in `silt doctor`, got: {doc_stdout}"
    );

    // 3. `silt reflect status|revoke|run` fail clearly with restart/update guidance.
    for sub in ["status", "revoke", "run"] {
        let home = env.home.clone();
        let root = env.paths.root().to_path_buf();
        let out = tokio::task::spawn_blocking(move || {
            Command::new(silt_bin())
                .args(["reflect", sub])
                .env_clear()
                .env("HOME", &home)
                .env(SILTBED_HOME_ENV, &root)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .output()
                .expect("run silt reflect")
        })
        .await
        .unwrap();
        assert!(
            !out.status.success(),
            "`silt reflect {sub}` must fail on old daemon"
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("重启") || stderr.contains("更新"),
            "expected restart/update guidance for `silt reflect {sub}`, got: {stderr}"
        );
    }

    let _ = tx.send(());
    let _ = server.await;
}
