#![cfg(unix)]
#![allow(clippy::too_many_lines)]

//! End-to-end CLI tests for `silt reflect … --json` (`docs/REFLECT_PLAN.md` §11.1).
//!
//! Uses isolated short `/tmp` directories, fake local agent scripts, and loopback HTTP servers
//! that read full `Content-Length` bodies. Never runs real `claude` or `codex` binaries and
//! never touches `~/.siltbed`, `~/.claude`, `~/.codex`, `~/.gemini`, or `~/.t3`.

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use serde_json::Value;
use siltbed_core::paths::{SILTBED_HOME_ENV, SiltbedPaths};

fn silt_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_silt"))
}

struct CliEnv {
    _tmp: tempfile::TempDir,
    home: PathBuf,
    bin_dir: PathBuf,
    paths: SiltbedPaths,
}

impl CliEnv {
    fn new(prefix: &str) -> Self {
        let tmp = tempfile::Builder::new()
            .prefix(prefix)
            .tempdir_in("/tmp")
            .expect("create short /tmp dir");
        let home = tmp.path().join("u");
        let bin_dir = tmp.path().join("b");
        let root = tmp.path().join("s");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&bin_dir).unwrap();
        Self {
            _tmp: tmp,
            home,
            bin_dir,
            paths: SiltbedPaths::from_root(root),
        }
    }

    fn run_with_stdin(&self, args: &[&str], stdin_bytes: Option<&[u8]>) -> Output {
        let mut cmd = Command::new(silt_bin());
        cmd.args(args)
            .env_clear()
            .env("HOME", &self.home)
            .env("PATH", format!("{}:/usr/bin:/bin", self.bin_dir.display()))
            .env(SILTBED_HOME_ENV, self.paths.root())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if stdin_bytes.is_some() {
            cmd.stdin(Stdio::piped());
        } else {
            cmd.stdin(Stdio::null());
        }
        let mut child = cmd.spawn().expect("spawn silt");
        if let Some(bytes) = stdin_bytes {
            let mut stdin = child.stdin.take().unwrap();
            stdin.write_all(bytes).unwrap();
            drop(stdin);
        }
        child.wait_with_output().expect("wait silt")
    }

    fn run(&self, args: &[&str]) -> Output {
        self.run_with_stdin(args, None)
    }

    fn write_fake_agent(&self, name: &str, script: &str) -> PathBuf {
        let path = self.bin_dir.join(name);
        fs::write(&path, script).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        path
    }
}

fn parse_single_json_stdout(out: &Output) -> Value {
    assert!(
        out.stderr.is_empty(),
        "stderr must be completely empty in --json mode, got: {:?}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8(out.stdout.clone()).expect("stdout utf-8");
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(
        lines.len(),
        1,
        "expected exactly one JSON line on stdout, got: {stdout:?}"
    );
    serde_json::from_str(lines[0]).expect("valid JSON line")
}

/// Loopback HTTP server that reads full requests by `Content-Length`, records request headers
/// and bodies, and replies with a fixed JSON payload.
struct MockChatServer {
    addr: String,
    hits: Arc<AtomicUsize>,
    recorded: Arc<Mutex<Vec<(String, String)>>>,
    stop: Arc<std::sync::atomic::AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl MockChatServer {
    fn start(status_line: &'static str, response_body: String) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = format!("http://{}/v1", listener.local_addr().unwrap());
        let hits = Arc::new(AtomicUsize::new(0));
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));

        let hits_c = Arc::clone(&hits);
        let rec_c = Arc::clone(&recorded);
        let stop_c = Arc::clone(&stop);

        let handle = thread::spawn(move || {
            while !stop_c.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                        let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
                        let mut reader = BufReader::new(stream.try_clone().unwrap());
                        let mut headers = String::new();
                        let mut content_length = 0usize;
                        loop {
                            let mut line = String::new();
                            if reader.read_line(&mut line).unwrap_or(0) == 0 {
                                break;
                            }
                            if line == "\r\n" || line == "\n" {
                                break;
                            }
                            if let Some((k, v)) = line.split_once(':')
                                && k.trim().eq_ignore_ascii_case("content-length")
                            {
                                content_length = v.trim().parse().unwrap_or(0);
                            }
                            headers.push_str(&line);
                        }
                        let mut body = vec![0u8; content_length];
                        if content_length > 0 {
                            let _ = reader.read_exact(&mut body);
                        }
                        hits_c.fetch_add(1, Ordering::SeqCst);
                        rec_c
                            .lock()
                            .unwrap()
                            .push((headers, String::from_utf8_lossy(&body).into_owned()));

                        let mut writer = stream;
                        let resp = format!(
                            "HTTP/1.1 {status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response_body}",
                            response_body.len()
                        );
                        let _ = writer.write_all(resp.as_bytes());
                        let _ = writer.flush();
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });

        Self {
            addr,
            hits,
            recorded,
            stop,
            handle: Some(handle),
        }
    }

    fn hits(&self) -> usize {
        self.hits.load(Ordering::SeqCst)
    }

    fn recorded(&self) -> Vec<(String, String)> {
        self.recorded.lock().unwrap().clone()
    }
}

impl Drop for MockChatServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

#[test]
fn reflect_json_engines_set_agent_add_api_assign_and_invalid_arguments() {
    let env = CliEnv::new("sbrj1");
    let sentinel = env.home.join("SHOULD_NOT_RUN");
    let fake_claude = env.write_fake_agent(
        "claude",
        &format!("#!/bin/sh\ntouch {}\nexit 0\n", sentinel.display()),
    );

    // 1. `engines --json` on absent config detects fake claude in PATH without running it.
    let out = env.run(&["reflect", "engines", "--json"]);
    assert!(out.status.success());
    let j = parse_single_json_stdout(&out);
    assert_eq!(j["type"], "result");
    assert_eq!(j["ok"], true);
    assert_eq!(j["config"]["state"], "absent");
    assert_eq!(
        j["agents"][0]["detected"],
        fake_claude.to_string_lossy().as_ref()
    );
    assert!(j["agents"][0]["configured"].is_null());
    assert!(
        !sentinel.exists(),
        "engines --json must never execute binaries"
    );

    // 2. Seed unrelated comments & `[embedding.*]` to confirm preservation.
    fs::create_dir_all(env.paths.root()).unwrap();
    fs::write(
        env.paths.config_file(),
        "\
# user top comment
version = 1

[embedding.online]
kind = \"openai-compatible\"
base_url = \"https://embed.example.com/v1\"
model = \"embed-1\"
dimensions = 512
min_similarity = 0.5
api_key = \"file:embed-only-key\"
",
    )
    .unwrap();

    // 3. `set-agent claude-code --model sonnet --json` writes config without executing claude.
    let set_out = env.run(&[
        "reflect",
        "set-agent",
        "claude-code",
        "--model",
        "sonnet",
        "--json",
    ]);
    assert!(set_out.status.success());
    let set_j = parse_single_json_stdout(&set_out);
    assert_eq!(set_j["ok"], true);
    assert_eq!(set_j["agent"]["name"], "claude-code");
    assert_eq!(set_j["agent"]["model"], "sonnet");
    assert_eq!(set_j["agent"]["executable"], true);
    assert_eq!(set_j["daemon"], "not_running");
    let claude_eid = set_j["agent"]["engine_id"].as_str().unwrap().to_owned();
    assert!(!sentinel.exists(), "set-agent must never execute binaries");

    // Updating without --model clears explicit model (uses default) while keeping program.
    let clear_model = env.run(&["reflect", "set-agent", "claude-code", "--json"]);
    assert!(clear_model.status.success());
    let clear_j = parse_single_json_stdout(&clear_model);
    assert!(clear_j["agent"]["model"].is_null());
    assert_eq!(
        clear_j["agent"]["program"],
        fake_claude.to_string_lossy().as_ref()
    );
    let claude_default_eid = clear_j["agent"]["engine_id"].as_str().unwrap().to_owned();
    assert_ne!(claude_eid, claude_default_eid);

    // 4. `add-api` with mock server makes ZERO HTTP connections, stores secret in 0600 file,
    //    never prints secret to stdout/stderr, and enforces `key_in_use`, `engine_exists`,
    //    `key_required`, and `engine_not_api`.
    let server = MockChatServer::start("200 OK", "{}".to_owned());
    let secret_val = "sk-reflect-never-leak-987654321";

    // Adding a NEW engine whose name matches `[embedding.online]`'s secret allocates a fresh
    // secret file (`embed-only-key-2`) without touching `embed-only-key` (§11.2).
    let fresh_new = env.run_with_stdin(
        &[
            "reflect",
            "add-api",
            "embed-only-key",
            "--base-url",
            &server.addr,
            "--model",
            "gpt-test",
            "--key-stdin",
            "--json",
        ],
        Some(format!("{secret_val}\n").as_bytes()),
    );
    assert!(fresh_new.status.success());
    assert_eq!(parse_single_json_stdout(&fresh_new)["ok"], true);
    assert!(
        env.paths.secrets_dir().join("embed-only-key-2").exists(),
        "new engine must write to fresh secret filename without touching embed-only-key"
    );
    assert!(
        !env.paths.secrets_dir().join("embed-only-key").exists(),
        "original referenced secret name must not be created or overwritten"
    );

    // Add `api` cleanly.
    let add_out = env.run_with_stdin(
        &[
            "reflect",
            "add-api",
            "api",
            "--base-url",
            &server.addr,
            "--model",
            "gpt-test",
            "--json-schema",
            "--key-stdin",
            "--json",
        ],
        Some(format!("{secret_val}\n").as_bytes()),
    );
    assert!(add_out.status.success());
    assert!(
        !String::from_utf8_lossy(&add_out.stdout).contains(secret_val),
        "secret must never appear in stdout"
    );
    let add_j = parse_single_json_stdout(&add_out);
    assert_eq!(add_j["ok"], true);
    assert_eq!(add_j["api"]["name"], "api");
    assert_eq!(add_j["api"]["loopback"], true);
    assert_eq!(add_j["api"]["json_schema"], true);
    assert_eq!(add_j["api"]["key"], "ready");
    assert_eq!(add_j["daemon"], "not_running");
    assert_eq!(server.hits(), 0, "add-api must make zero HTTP connections");
    let api_eid = add_j["api"]["engine_id"].as_str().unwrap().to_owned();

    // Duplicate without `--replace` -> `engine_exists`.
    let dup = env.run(&[
        "reflect",
        "add-api",
        "api",
        "--base-url",
        &server.addr,
        "--model",
        "gpt-test",
        "--json",
    ]);
    assert!(!dup.status.success());
    assert_eq!(parse_single_json_stdout(&dup)["code"], "engine_exists");

    // Replacing a local agent with `add-api --replace` -> `engine_not_api`.
    let not_api = env.run(&[
        "reflect",
        "add-api",
        "claude-code",
        "--base-url",
        &server.addr,
        "--model",
        "gpt-test",
        "--replace",
        "--json",
    ]);
    assert!(!not_api.status.success());
    assert_eq!(parse_single_json_stdout(&not_api)["code"], "engine_not_api");

    // Replacing `api` with a different host without `--key-stdin` -> `key_required`.
    let host_change = env.run(&[
        "reflect",
        "add-api",
        "api",
        "--base-url",
        "https://other.example.com/v1",
        "--model",
        "gpt-test",
        "--replace",
        "--json",
    ]);
    assert!(!host_change.status.success());
    assert_eq!(
        parse_single_json_stdout(&host_change)["code"],
        "key_required"
    );

    // 5. `assign` with wrong `--expect-engine-id` -> `config_changed`, zero config change.
    let bad_assign = env.run(&[
        "reflect",
        "assign",
        "antigravity",
        "api",
        "--expect-engine-id",
        &claude_default_eid,
        "--json",
    ]);
    assert!(!bad_assign.status.success());
    assert_eq!(
        parse_single_json_stdout(&bad_assign)["code"],
        "config_changed"
    );

    // `assign` with matching `--expect-engine-id` succeeds and updates `engines --json`.
    let ok_assign = env.run(&[
        "reflect",
        "assign",
        "antigravity",
        "api",
        "--expect-engine-id",
        &api_eid,
        "--json",
    ]);
    assert!(ok_assign.status.success());
    let ok_assign_j = parse_single_json_stdout(&ok_assign);
    assert_eq!(ok_assign_j["source"], "antigravity");
    assert_eq!(ok_assign_j["engine"], "api");
    assert_eq!(ok_assign_j["engine_id"], api_eid);

    let after_engines = env.run(&["reflect", "engines", "--json"]);
    assert!(after_engines.status.success());
    let after_j = parse_single_json_stdout(&after_engines);
    assert_eq!(after_j["config"]["state"], "enabled");
    assert_eq!(after_j["config"]["sources"]["antigravity"], "api");
    assert!(after_j["config"]["sources"]["claude_code"].is_null());

    // `assign antigravity none --json` clears assignment.
    let unassign = env.run(&["reflect", "assign", "antigravity", "none", "--json"]);
    assert!(unassign.status.success());
    assert!(parse_single_json_stdout(&unassign)["engine"].is_null());

    // Comments and embedding section survived untouched.
    let cfg_text = fs::read_to_string(env.paths.config_file()).unwrap();
    assert!(cfg_text.contains("# user top comment"));
    assert!(cfg_text.contains("api_key = \"file:embed-only-key\""));

    // 6. Invalid CLI arguments with `--json` emit `invalid_arguments` with empty stderr.
    let bad_args = env.run(&["reflect", "add-api", "--json"]);
    assert!(!bad_args.status.success());
    assert_eq!(
        parse_single_json_stdout(&bad_args)["code"],
        "invalid_arguments"
    );

    let bad_source = env.run(&["reflect", "assign", "unknown-src", "api", "--json"]);
    assert!(!bad_source.status.success());
    assert_eq!(
        parse_single_json_stdout(&bad_source)["code"],
        "invalid_arguments"
    );
    assert_eq!(server.hits(), 0);
}

#[test]
fn reflect_test_json_runs_sample_only_for_fake_agent_and_http_and_checks_engine_id() {
    let env = CliEnv::new("sbrj2");

    let sample_quote =
        "以后在这个仓库里，每次提交前都先跑 cargo fmt 和 cargo test，回复统一用简短中文。";
    let proposal_json = serde_json::json!({
        "items": [{
            "action": "new",
            "category": "workflow",
            "title": "提交前格式化和测试",
            "body": "每次提交前运行 cargo fmt 和 cargo test，并用简短中文回复。",
            "reason": "用户明确提出的工作流偏好",
            "from": "U1",
            "quote": sample_quote
        }]
    });

    // 1. Local fake claude script that records stdin and emits valid JSON envelope.
    let captured_stdin = env.home.join("captured_stdin.txt");
    let claude_envelope = serde_json::json!({
        "type": "result",
        "subtype": "success",
        "is_error": false,
        "structured_output": proposal_json
    });
    let fake_claude = env.write_fake_agent(
        "claude",
        &format!(
            "#!/bin/sh\ncat > '{}'\ncat <<'EOF'\n{}\nEOF\n",
            captured_stdin.display(),
            claude_envelope
        ),
    );

    let set_out = env.run(&[
        "reflect",
        "set-agent",
        "claude-code",
        "--program",
        fake_claude.to_str().unwrap(),
        "--json",
    ]);
    assert!(set_out.status.success());
    let claude_eid = parse_single_json_stdout(&set_out)["agent"]["engine_id"]
        .as_str()
        .unwrap()
        .to_owned();

    // Mismatched `--expect-engine-id` MUST NOT execute the script.
    let mismatch = env.run(&[
        "reflect",
        "test",
        "claude-code",
        "--expect-engine-id",
        &"f".repeat(64),
        "--json",
    ]);
    assert!(!mismatch.status.success());
    assert_eq!(
        parse_single_json_stdout(&mismatch)["code"],
        "config_changed"
    );
    assert!(
        !Path::new(&captured_stdin).exists(),
        "test --json must not spawn program when engine_id mismatches"
    );

    // Matching `--expect-engine-id` runs sample test and returns proposals + elapsed_ms.
    let ok_agent = env.run(&[
        "reflect",
        "test",
        "claude-code",
        "--expect-engine-id",
        &claude_eid,
        "--json",
    ]);
    assert!(ok_agent.status.success());
    let ok_agent_j = parse_single_json_stdout(&ok_agent);
    assert_eq!(ok_agent_j["ok"], true);
    assert_eq!(ok_agent_j["engine"], "claude-code");
    assert_eq!(ok_agent_j["engine_id"], claude_eid);
    assert_eq!(ok_agent_j["proposals"], 1);
    assert_eq!(ok_agent_j["dropped"], 0);
    assert!(ok_agent_j["elapsed_ms"].is_u64());
    let sent_prompt = fs::read_to_string(&captured_stdin).unwrap();
    assert!(sent_prompt.contains(sample_quote));

    // 2. HTTP OpenAI-compatible mock server.
    let chat_resp = serde_json::json!({
        "choices": [{
            "message": {
                "role": "assistant",
                "content": proposal_json.to_string()
            }
        }]
    });
    let server = MockChatServer::start("200 OK", chat_resp.to_string());
    let secret_val = "sk-test-reflect-http-secret-555";
    let add_out = env.run_with_stdin(
        &[
            "reflect",
            "add-api",
            "api",
            "--base-url",
            &server.addr,
            "--model",
            "local-model",
            "--json-schema",
            "--key-stdin",
            "--json",
        ],
        Some(format!("{secret_val}\n").as_bytes()),
    );
    assert!(add_out.status.success());
    let api_eid = parse_single_json_stdout(&add_out)["api"]["engine_id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(server.hits(), 0);

    // Mismatched engine_id -> zero HTTP hits.
    let bad_http = env.run(&[
        "reflect",
        "test",
        "api",
        "--expect-engine-id",
        &"a".repeat(64),
        "--json",
    ]);
    assert!(!bad_http.status.success());
    assert_eq!(
        parse_single_json_stdout(&bad_http)["code"],
        "config_changed"
    );
    assert_eq!(server.hits(), 0);

    // Matching engine_id -> hits server once with hardcoded sample & auth header, never leaks key.
    let ok_http = env.run(&[
        "reflect",
        "test",
        "api",
        "--expect-engine-id",
        &api_eid,
        "--json",
    ]);
    assert!(ok_http.status.success());
    assert!(!String::from_utf8_lossy(&ok_http.stdout).contains(secret_val));
    let ok_http_j = parse_single_json_stdout(&ok_http);
    assert_eq!(ok_http_j["ok"], true);
    assert_eq!(ok_http_j["proposals"], 1);
    assert_eq!(server.hits(), 1);
    let recorded = server.recorded();
    assert!(recorded[0].0.contains(&format!("Bearer {secret_val}")));
    assert!(recorded[0].1.contains(sample_quote));
}

#[test]
fn embedding_add_rejects_reflect_secret_and_set_agent_repairs_moved_program() {
    let env = CliEnv::new("sbrj3");

    // 1. Add reflect API engine with secret `shared-key`.
    let add_reflect = env.run_with_stdin(
        &[
            "reflect",
            "add-api",
            "shared-key",
            "--base-url",
            "http://127.0.0.1:1/v1",
            "--model",
            "gpt-5",
            "--key-stdin",
            "--json",
        ],
        Some(b"sk-reflect-original-secret\n"),
    );
    assert!(add_reflect.status.success());

    // `silt embedding add` with the same name allocates a fresh secret file (`shared-key-2`)
    // and leaves the reflect secret (`shared-key`) untouched (§11.2)!
    let fresh_embed = env.run_with_stdin(
        &[
            "embedding",
            "add",
            "shared-key",
            "--base-url",
            "http://127.0.0.1:1/v1",
            "--model",
            "embed-v1",
            "--dimensions",
            "4",
            "--min-similarity",
            "0.5",
            "--key-stdin",
            "--json",
        ],
        Some(b"sk-embedding-separate-secret\n"),
    );
    assert!(fresh_embed.status.success());
    assert_eq!(parse_single_json_stdout(&fresh_embed)["ok"], true);
    let stored = fs::read_to_string(env.paths.secrets_dir().join("shared-key")).unwrap();
    assert_eq!(stored.trim(), "sk-reflect-original-secret");
    let embed_stored = fs::read_to_string(env.paths.secrets_dir().join("shared-key-2")).unwrap();
    assert_eq!(embed_stored.trim(), "sk-embedding-separate-secret");

    // 2. Program moved: configured `claude` at old_path, new `claude` in PATH.
    let old_dir = env.home.join("old-bin");
    fs::create_dir_all(&old_dir).unwrap();
    let old_claude = old_dir.join("claude");
    fs::write(&old_claude, "#!/bin/sh\nexit 0\n").unwrap();
    fs::set_permissions(&old_claude, fs::Permissions::from_mode(0o700)).unwrap();
    let new_claude = env.write_fake_agent("claude", "#!/bin/sh\nexit 0\n");

    let init_set = env.run(&[
        "reflect",
        "set-agent",
        "claude-code",
        "--program",
        old_claude.to_str().unwrap(),
        "--model",
        "sonnet",
        "--json",
    ]);
    assert!(init_set.status.success());

    // While old_claude is still executable, `set-agent` without `--program` keeps old_claude.
    let kept = env.run(&[
        "reflect",
        "set-agent",
        "claude-code",
        "--model",
        "opus",
        "--json",
    ]);
    assert!(kept.status.success());
    assert_eq!(
        parse_single_json_stdout(&kept)["agent"]["program"],
        old_claude.to_str().unwrap()
    );

    // Delete old_claude -> `set-agent` without `--program` switches to detected new_claude.
    fs::remove_file(&old_claude).unwrap();
    let repaired = env.run(&[
        "reflect",
        "set-agent",
        "claude-code",
        "--model",
        "opus",
        "--json",
    ]);
    assert!(repaired.status.success());
    let repaired_j = parse_single_json_stdout(&repaired);
    assert_eq!(repaired_j["agent"]["program"], new_claude.to_str().unwrap());
    assert_eq!(repaired_j["agent"]["executable"], true);
}

struct MockReloadUds {
    stop: Arc<std::sync::atomic::AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
    observed_during_reload: Arc<Mutex<Vec<String>>>,
}

impl MockReloadUds {
    fn start(
        socket_path: &Path,
        secrets_dir: PathBuf,
        old_key_name: String,
        reload_status: &'static str,
        reload_body: String,
    ) -> Self {
        use std::os::unix::net::UnixListener;

        if let Some(parent) = socket_path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        let _ = fs::remove_file(socket_path);
        let listener = UnixListener::bind(socket_path).unwrap();
        listener.set_nonblocking(true).unwrap();

        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let observed = Arc::new(Mutex::new(Vec::new()));
        let observed_bg = Arc::clone(&observed);

        let handle = thread::spawn(move || {
            let hello_body = serde_json::to_string(&siltbed_core::api::rpc::HelloResponse {
                service: "memoryd".to_owned(),
                rpc_version: if reload_status == "legacy" {
                    0
                } else {
                    siltbed_core::api::rpc::RPC_VERSION
                },
                version: "test".to_owned(),
                store_schema_version: 6,
                sqlite_version: "3.51.3".to_owned(),
                pid: 1,
            })
            .unwrap();
            while !stop_bg.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                        let mut reader = BufReader::new(stream.try_clone().unwrap());
                        let mut first_line = String::new();
                        if reader.read_line(&mut first_line).is_err() || first_line.is_empty() {
                            continue;
                        }
                        let mut content_len = 0usize;
                        loop {
                            let mut line = String::new();
                            if reader.read_line(&mut line).is_err()
                                || line.is_empty()
                                || line == "\r\n"
                                || line == "\n"
                            {
                                break;
                            }
                            if let Some((k, v)) = line.split_once(':')
                                && k.trim().eq_ignore_ascii_case("content-length")
                            {
                                content_len = v.trim().parse::<usize>().unwrap_or(0);
                            }
                        }
                        if content_len > 0 {
                            let mut body = vec![0u8; content_len];
                            let _ = reader.read_exact(&mut body);
                        }
                        let (status, body) = if first_line.contains("/v1/hello") {
                            ("200 OK", hello_body.as_str())
                        } else {
                            // Moment 2: config.toml has been written on disk, daemon has NOT
                            // reloaded yet. Reading via the old engine's secret name must still
                            // yield the old secret, never the new secret!
                            let old_val =
                                siltbed_embed::secrets::read_secret(&secrets_dir, &old_key_name)
                                    .map_or_else(
                                        |e| format!("ERR:{}", e.code()),
                                        |s| s.as_str().to_owned(),
                                    );
                            observed_bg.lock().unwrap().push(old_val);
                            (reload_status, reload_body.as_str())
                        };
                        let resp = format!(
                            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        if matches!(old_key_name.as_str(), "r4-old" | "r4-embed-old")
                            && !first_line.contains("/v1/hello")
                        {
                            // A second writer obtains `config.lock` during unlocked reload and
                            // replaces `old_key_name` (same operations as `silt embedding key set`)
                            // while post-reload cleanup waits for `config.lock`.
                            let lock = fs::OpenOptions::new()
                                .read(true)
                                .write(true)
                                .open(secrets_dir.parent().unwrap().join("config.lock"))
                                .unwrap();
                            lock.try_lock().unwrap();
                            stream.write_all(resp.as_bytes()).unwrap();
                            stream.flush().unwrap();
                            std::thread::sleep(Duration::from_millis(200));
                            siltbed_embed::secrets::write_secret(
                                &secrets_dir,
                                &old_key_name,
                                "fixture-new-independent",
                            )
                            .unwrap();
                            drop(lock);
                            continue;
                        }
                        let _ = stream.write_all(resp.as_bytes());
                        let _ = stream.flush();
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        Self {
            stop,
            handle: Some(handle),
            observed_during_reload: observed,
        }
    }

    fn observed(&self) -> Vec<String> {
        self.observed_during_reload.lock().unwrap().clone()
    }
}

impl Drop for MockReloadUds {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

#[test]
fn origin_change_rotates_secret_across_before_write_before_reload_and_failed_reload_for_reflect_and_embedding()
 {
    let env = CliEnv::new("sbrj4");
    let secrets_dir = env.paths.secrets_dir();

    // =========================================================================
    // Part A: `silt reflect add-api --replace`
    // =========================================================================
    let old_reflect_secret = "sk-reflect-old-origin-111";
    let new_reflect_secret = "sk-reflect-new-origin-222";
    let init_reflect = env.run_with_stdin(
        &[
            "reflect",
            "add-api",
            "api",
            "--base-url",
            "https://old.example/v1",
            "--model",
            "chat-v1",
            "--key-stdin",
            "--json",
        ],
        Some(format!("{old_reflect_secret}\n").as_bytes()),
    );
    assert!(init_reflect.status.success());

    // Capture the old engine's parsed secret name BEFORE write.
    let old_cfg_text = fs::read_to_string(env.paths.config_file()).unwrap();
    let old_reflect_key_name = match siltbed_reflect::config::parse_engine(&old_cfg_text, "api")
        .unwrap()
        .unwrap()
    {
        siltbed_reflect::config::ConfiguredEngine::Valid(
            siltbed_reflect::config::ReflectEngineConfig::OpenAiCompatible(cfg),
        ) => cfg.api_key_name.unwrap(),
        other => panic!("unexpected reflect engine: {other:?}"),
    };
    assert_eq!(old_reflect_key_name, "api");
    // Moment 1 (before write): old config reads old secret.
    assert_eq!(
        siltbed_embed::secrets::read_secret(&secrets_dir, &old_reflect_key_name)
            .unwrap()
            .as_str(),
        old_reflect_secret
    );

    // Start a mock UDS daemon whose `/v1/human/reflect_reload` fails (HTTP 500) AFTER capturing
    // what the old engine reads at Moment 2 (after write, before reload).
    let failed_uds = MockReloadUds::start(
        &env.paths.daemon_socket(),
        secrets_dir.clone(),
        old_reflect_key_name.clone(),
        "500 Internal Server Error",
        r#"{"error":{"code":"internal","message":"reload failed"}}"#.to_owned(),
    );
    let replace_failed_reload = env.run_with_stdin(
        &[
            "reflect",
            "add-api",
            "api",
            "--base-url",
            "https://new.example/v1",
            "--model",
            "chat-v2",
            "--key-stdin",
            "--replace",
            "--json",
        ],
        Some(format!("{new_reflect_secret}\n").as_bytes()),
    );
    assert!(replace_failed_reload.status.success());
    let fail_json = parse_single_json_stdout(&replace_failed_reload);
    assert_eq!(fail_json["ok"], true);
    assert_eq!(fail_json["daemon"], "failed");
    assert_eq!(fail_json["old_key_retained"], true);

    // Moment 2 (after write, before reload): old engine STILL read old secret, never new secret!
    assert_eq!(failed_uds.observed(), vec![old_reflect_secret.to_owned()]);
    drop(failed_uds);

    // Moment 3 (after failed reload): old file STILL exists with old secret, never new secret!
    assert_eq!(
        siltbed_embed::secrets::read_secret(&secrets_dir, &old_reflect_key_name)
            .unwrap()
            .as_str(),
        old_reflect_secret
    );
    let mid_cfg_text = fs::read_to_string(env.paths.config_file()).unwrap();
    let mid_reflect_key_name = match siltbed_reflect::config::parse_engine(&mid_cfg_text, "api")
        .unwrap()
        .unwrap()
    {
        siltbed_reflect::config::ConfiguredEngine::Valid(
            siltbed_reflect::config::ReflectEngineConfig::OpenAiCompatible(cfg),
        ) => cfg.api_key_name.unwrap(),
        other => panic!("unexpected reflect engine: {other:?}"),
    };
    assert_ne!(mid_reflect_key_name, old_reflect_key_name);
    assert_eq!(
        siltbed_embed::secrets::read_secret(&secrets_dir, &mid_reflect_key_name)
            .unwrap()
            .as_str(),
        new_reflect_secret
    );

    // Now simulate a SUCCESSFUL reload on a subsequent origin change -> old (`api-2`) is deleted
    // and `old_key_retained` is `false`!
    let mut ok_status = siltbed_core::api::human::ReflectStatus::off(0);
    ok_status.reload_applied = Some(true);
    let ok_reflect_body = serde_json::to_string(&ok_status).unwrap();
    let ok_uds = MockReloadUds::start(
        &env.paths.daemon_socket(),
        secrets_dir.clone(),
        mid_reflect_key_name.clone(),
        "200 OK",
        ok_reflect_body,
    );
    let third_reflect_secret = "sk-reflect-third-origin-333";
    let replace_ok_reload = env.run_with_stdin(
        &[
            "reflect",
            "add-api",
            "api",
            "--base-url",
            "https://third.example/v1",
            "--model",
            "chat-v3",
            "--key-stdin",
            "--replace",
            "--json",
        ],
        Some(format!("{third_reflect_secret}\n").as_bytes()),
    );
    assert!(replace_ok_reload.status.success());
    let ok_json = parse_single_json_stdout(&replace_ok_reload);
    assert_eq!(ok_json["ok"], true);
    assert_eq!(ok_json["daemon"], "reloaded");
    assert_eq!(ok_json["old_key_retained"], false);
    assert_eq!(ok_uds.observed(), vec![new_reflect_secret.to_owned()]);
    drop(ok_uds);
    assert!(
        !secrets_dir.join(&mid_reflect_key_name).exists(),
        "previous reflect secret must be deleted after confirmed reload"
    );

    // =========================================================================
    // Part B: `silt embedding add --replace` (shared rotation + cleanup logic)
    // =========================================================================
    let _ = fs::remove_file(env.paths.daemon_socket());
    let old_embed_secret = "sk-embed-old-origin-aaa";
    let new_embed_secret = "sk-embed-new-origin-bbb";
    let init_embed = env.run_with_stdin(
        &[
            "embedding",
            "add",
            "online",
            "--base-url",
            "https://embed-old.example/v1",
            "--model",
            "embed-v1",
            "--dimensions",
            "256",
            "--min-similarity",
            "0.5",
            "--key-stdin",
            "--json",
        ],
        Some(format!("{old_embed_secret}\n").as_bytes()),
    );
    assert!(init_embed.status.success());

    let old_embed_cfg_text = fs::read_to_string(env.paths.config_file()).unwrap();
    let old_embed_key_name =
        match siltbed_embed::config::parse_profile(&old_embed_cfg_text, "online")
            .unwrap()
            .unwrap()
        {
            siltbed_embed::config::ConfiguredProfile::OpenAiCompatible(cfg) => {
                cfg.api_key_name.unwrap()
            }
            other => panic!("unexpected embedding profile: {other:?}"),
        };
    assert_eq!(old_embed_key_name, "online");
    // Moment 1 (before write).
    assert_eq!(
        siltbed_embed::secrets::read_secret(&secrets_dir, &old_embed_key_name)
            .unwrap()
            .as_str(),
        old_embed_secret
    );

    // Failed reload on origin change -> Moment 2 (before reload) & Moment 3 (after failed reload)
    // both read old secret, `old_key_retained: true`.
    let embed_fail_uds = MockReloadUds::start(
        &env.paths.daemon_socket(),
        secrets_dir.clone(),
        old_embed_key_name.clone(),
        "500 Internal Server Error",
        r#"{"error":{"code":"internal","message":"reload failed"}}"#.to_owned(),
    );
    let embed_replace_fail = env.run_with_stdin(
        &[
            "embedding",
            "add",
            "online",
            "--base-url",
            "https://embed-new.example/v1",
            "--model",
            "embed-v2",
            "--dimensions",
            "256",
            "--min-similarity",
            "0.5",
            "--key-stdin",
            "--replace",
            "--json",
        ],
        Some(format!("{new_embed_secret}\n").as_bytes()),
    );
    assert!(embed_replace_fail.status.success());
    let embed_fail_json = parse_single_json_stdout(&embed_replace_fail);
    assert_eq!(embed_fail_json["ok"], true);
    assert_eq!(embed_fail_json["old_key_retained"], true);
    assert_eq!(embed_fail_uds.observed(), vec![old_embed_secret.to_owned()]);
    drop(embed_fail_uds);
    assert_eq!(
        siltbed_embed::secrets::read_secret(&secrets_dir, &old_embed_key_name)
            .unwrap()
            .as_str(),
        old_embed_secret
    );

    // Daemon not running on subsequent origin change -> previous secret (`online-2`) deleted and
    // `old_key_retained: false`.
    let _ = fs::remove_file(env.paths.daemon_socket());
    let mid_embed_cfg_text = fs::read_to_string(env.paths.config_file()).unwrap();
    let mid_embed_key_name =
        match siltbed_embed::config::parse_profile(&mid_embed_cfg_text, "online")
            .unwrap()
            .unwrap()
        {
            siltbed_embed::config::ConfiguredProfile::OpenAiCompatible(cfg) => {
                cfg.api_key_name.unwrap()
            }
            other => panic!("unexpected embedding profile: {other:?}"),
        };
    assert_ne!(mid_embed_key_name, old_embed_key_name);
    let embed_replace_offline = env.run_with_stdin(
        &[
            "embedding",
            "add",
            "online",
            "--base-url",
            "https://embed-third.example/v1",
            "--model",
            "embed-v3",
            "--dimensions",
            "256",
            "--min-similarity",
            "0.5",
            "--key-stdin",
            "--replace",
            "--json",
        ],
        Some(b"sk-embed-third-origin-ccc\n"),
    );
    assert!(embed_replace_offline.status.success());
    let embed_ok_json = parse_single_json_stdout(&embed_replace_offline);
    assert_eq!(embed_ok_json["ok"], true);
    assert_eq!(embed_ok_json["old_key_retained"], false);
    assert!(
        !secrets_dir.join(&mid_embed_key_name).exists(),
        "previous embedding secret must be deleted when daemon is not running"
    );
}

fn recheck_add(
    env: &CliEnv,
    embedding: bool,
    name: &str,
    url: &str,
    replace: bool,
    key: &[u8],
) -> Value {
    let mut args = if embedding {
        vec![
            "embedding",
            "add",
            name,
            "--dimensions",
            "256",
            "--min-similarity",
            "0.5",
        ]
    } else {
        vec!["reflect", "add-api", name]
    };
    args.extend([
        "--base-url",
        url,
        "--model",
        "chat",
        "--key-stdin",
        "--json",
    ]);
    if replace {
        args.push("--replace");
    }
    let out = env.run_with_stdin(&args, Some(key));
    parse_single_json_stdout(&out)
}

#[test]
fn recheck_next_auto_name_and_retained_file_for_reflect_and_embedding() {
    // 1. Adding a second interface whose name matches a rotated secret file (`api-2` / `online-2`)
    //    must allocate a fresh secret filename and succeed without touching the first interface's key.
    for (embedding, name) in [(false, "api"), (true, "online")] {
        let env = CliEnv::new("rrn");
        let dir = env.paths.secrets_dir();
        assert_eq!(
            recheck_add(
                &env,
                embedding,
                name,
                "https://a.example/v1",
                false,
                b"fixture-a\n"
            )["ok"],
            true
        );
        assert_eq!(
            recheck_add(
                &env,
                embedding,
                name,
                "https://b.example/v1",
                true,
                b"fixture-b\n"
            )["ok"],
            true
        );
        let next = format!("{name}-2");
        assert!(dir.join(&next).exists());
        let result = recheck_add(
            &env,
            embedding,
            &next,
            "https://d.example/v1",
            false,
            b"fixture-d\n",
        );
        assert_eq!(result["ok"], true, "failed for {next}: {result:?}");
        assert_eq!(
            siltbed_embed::secrets::read_secret(&dir, &next)
                .unwrap()
                .as_str(),
            "fixture-b",
            "first interface secret {next} must stay untouched"
        );
    }

    // 2. Adding a new interface whose name matches a RETAINED unreferenced secret file on disk
    //    must NEVER overwrite the retained file (both reflect and embedding).
    for (embedding, name) in [(false, "api"), (true, "online")] {
        let env = CliEnv::new("rrk");
        let dir = env.paths.secrets_dir();
        let rotated = format!("{name}-2");
        assert_eq!(
            recheck_add(
                &env,
                embedding,
                name,
                "https://a.example/v1",
                false,
                b"fixture-a\n"
            )["ok"],
            true
        );
        assert_eq!(
            recheck_add(
                &env,
                embedding,
                name,
                "https://b.example/v1",
                true,
                b"fixture-b\n"
            )["ok"],
            true
        );
        let uds = MockReloadUds::start(
            &env.paths.daemon_socket(),
            dir.clone(),
            rotated.clone(),
            "500 Internal Server Error",
            r#"{"error":{"code":"internal","message":"reload failed"}}"#.into(),
        );
        let r = recheck_add(
            &env,
            embedding,
            name,
            "https://c.example/v1",
            true,
            b"fixture-c\n",
        );
        assert_eq!(r["old_key_retained"], true);
        assert_eq!(uds.observed(), vec!["fixture-b".to_owned()]);
        drop(uds);

        // Now add a brand new interface named `api-2` / `online-2`: retained file must NOT be
        // overwritten!
        let result = recheck_add(
            &env,
            embedding,
            &rotated,
            "https://d.example/v1",
            false,
            b"fixture-d\n",
        );
        assert_eq!(
            result["ok"], true,
            "failed for retained {rotated}: {result:?}"
        );
        assert_eq!(
            siltbed_embed::secrets::read_secret(&dir, &rotated)
                .unwrap()
                .as_str(),
            "fixture-b",
            "retained secret {rotated} on disk must NOT be overwritten by new interface"
        );
    }

    // 3. Same-origin key replacement still overwrites the existing secret file in place.
    for (embedding, name) in [(false, "api"), (true, "online")] {
        let env = CliEnv::new("rrs");
        let dir = env.paths.secrets_dir();
        assert_eq!(
            recheck_add(
                &env,
                embedding,
                name,
                "https://same.example/v1",
                false,
                b"key-v1\n"
            )["ok"],
            true
        );
        assert_eq!(
            recheck_add(
                &env,
                embedding,
                name,
                "https://same.example/v2",
                true,
                b"key-v2\n"
            )["ok"],
            true
        );
        assert_eq!(
            siltbed_embed::secrets::read_secret(&dir, name)
                .unwrap()
                .as_str(),
            "key-v2"
        );
        assert!(
            !dir.join(format!("{name}-2")).exists(),
            "same-origin replace must overwrite in place, not create {name}-2"
        );
    }

    // 4. Two commands adding concurrently never overwrite each other's secret file.
    let env = CliEnv::new("rrc");
    let dir = env.paths.secrets_dir();
    let root = env.paths.root().to_path_buf();
    let home = env.home.clone();
    let bin_dir = env.bin_dir.clone();
    let barrier = Arc::new(std::sync::Barrier::new(2));

    let spawn_one = |embedding: bool, key: &'static str| {
        let root = root.clone();
        let home = home.clone();
        let bin_dir = bin_dir.clone();
        let barrier = Arc::clone(&barrier);
        thread::spawn(move || {
            let mut cmd = Command::new(silt_bin());
            cmd.env_clear()
                .env("HOME", &home)
                .env("PATH", format!("{}:/usr/bin:/bin", bin_dir.display()))
                .env(SILTBED_HOME_ENV, &root)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            if embedding {
                cmd.args([
                    "embedding",
                    "add",
                    "shared",
                    "--base-url",
                    "https://embed.example/v1",
                    "--model",
                    "m",
                    "--dimensions",
                    "256",
                    "--min-similarity",
                    "0.5",
                    "--key-stdin",
                    "--json",
                ]);
            } else {
                cmd.args([
                    "reflect",
                    "add-api",
                    "shared",
                    "--base-url",
                    "https://reflect.example/v1",
                    "--model",
                    "m",
                    "--key-stdin",
                    "--json",
                ]);
            }
            barrier.wait();
            let mut child = cmd.spawn().unwrap();
            child
                .stdin
                .as_mut()
                .unwrap()
                .write_all(format!("{key}\n").as_bytes())
                .unwrap();
            child.wait_with_output().unwrap()
        })
    };
    let t1 = spawn_one(false, "sk-concurrent-reflect-111");
    let t2 = spawn_one(true, "sk-concurrent-embed-222");
    let o1 = t1.join().unwrap();
    let o2 = t2.join().unwrap();
    assert!(o1.status.success(), "reflect failed: {o1:?}");
    assert!(o2.status.success(), "embed failed: {o2:?}");
    let entries = siltbed_embed::secrets::list_secret_entry_names(&dir).unwrap();
    let mut values: Vec<String> = entries
        .iter()
        .map(|n| {
            siltbed_embed::secrets::read_secret(&dir, n)
                .unwrap()
                .as_str()
                .to_owned()
        })
        .collect();
    values.sort();
    assert_eq!(
        values,
        vec![
            "sk-concurrent-embed-222".to_owned(),
            "sk-concurrent-reflect-111".to_owned()
        ],
        "concurrent adds must produce two distinct secret files without overwriting each other"
    );
}

#[test]
fn recheck_running_legacy_daemon_retains_old_secret_and_reports_outdated() {
    for (embedding, name) in [(false, "api"), (true, "online")] {
        // 1. Non-`--json` mode against legacy protocol (`rpc_version = 0`): must retain old key,
        //    never report "未运行", and report outdated daemon on stderr.
        let env = CliEnv::new("rrl");
        let mut args = if embedding {
            vec![
                "embedding",
                "add",
                name,
                "--dimensions",
                "256",
                "--min-similarity",
                "0.5",
            ]
        } else {
            vec!["reflect", "add-api", name]
        };
        args.extend([
            "--model",
            "chat",
            "--key-stdin",
            "--base-url",
            "https://a.example/v1",
        ]);
        assert!(
            env.run_with_stdin(&args, Some(b"fixture-a\n"))
                .status
                .success()
        );
        let dir = env.paths.secrets_dir();
        assert!(dir.join(name).exists());

        let uds = MockReloadUds::start(
            &env.paths.daemon_socket(),
            dir.clone(),
            name.to_owned(),
            "legacy",
            String::new(),
        );
        args.pop();
        args.extend(["https://b.example/v1", "--replace"]);
        let out = env.run_with_stdin(&args, Some(b"fixture-b\n"));
        assert!(out.status.success(), "{out:?}");
        assert_eq!(uds.observed(), Vec::<String>::new());
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            dir.join(name).exists(),
            "legacy daemon must NOT delete old secret for {name}; stdout={stdout:?} stderr={stderr:?}"
        );
        assert!(
            !stdout.contains("未运行") && !stderr.contains("未运行"),
            "legacy daemon must not be reported as not running for {name}; stdout={stdout:?} stderr={stderr:?}"
        );
        assert!(
            stderr.contains("旧版"),
            "legacy daemon must report outdated version on stderr for {name}; stderr={stderr:?}"
        );
        drop(uds);

        // 2. `--json` mode against legacy protocol (`rpc_version = 0`): must retain old key,
        //    set `old_key_retained: true`, and report `daemon: "outdated"` for reflect.
        let env_j = CliEnv::new("rrlj");
        let mut args_j = if embedding {
            vec![
                "embedding",
                "add",
                name,
                "--dimensions",
                "256",
                "--min-similarity",
                "0.5",
            ]
        } else {
            vec!["reflect", "add-api", name]
        };
        args_j.extend([
            "--model",
            "chat",
            "--key-stdin",
            "--json",
            "--base-url",
            "https://a.example/v1",
        ]);
        assert!(
            env_j
                .run_with_stdin(&args_j, Some(b"fixture-a\n"))
                .status
                .success()
        );
        let dir_j = env_j.paths.secrets_dir();
        let uds_j = MockReloadUds::start(
            &env_j.paths.daemon_socket(),
            dir_j.clone(),
            name.to_owned(),
            "legacy",
            String::new(),
        );
        args_j.pop();
        args_j.extend(["https://b.example/v1", "--replace"]);
        let out_j = env_j.run_with_stdin(&args_j, Some(b"fixture-b\n"));
        assert!(out_j.status.success(), "{out_j:?}");
        let parsed = parse_single_json_stdout(&out_j);
        assert_eq!(parsed["ok"], true);
        assert_eq!(parsed["old_key_retained"], true);
        if !embedding {
            assert_eq!(parsed["daemon"], "outdated");
        }
        assert_eq!(uds_j.observed(), Vec::<String>::new());
        assert!(dir_j.join(name).exists());
    }
}

#[test]
fn recheck_stale_timeout_absent_and_applied_reload_for_reflect_and_embedding() {
    // 1. Stale reload reply (HTTP 200 without `reload_applied` field) -> treated as outdated,
    //    old secret retained, `daemon: "outdated"` for reflect.
    for (embedding, name) in [(false, "api"), (true, "online")] {
        let env = CliEnv::new("rrs");
        let mut init_args = if embedding {
            vec![
                "embedding",
                "add",
                name,
                "--dimensions",
                "256",
                "--min-similarity",
                "0.5",
            ]
        } else {
            vec!["reflect", "add-api", name]
        };
        init_args.extend([
            "--model",
            "chat",
            "--key-stdin",
            "--json",
            "--base-url",
            "https://a.example/v1",
        ]);
        let old = parse_single_json_stdout(&env.run_with_stdin(&init_args, Some(b"fixture-a\n")));
        assert_eq!(old["ok"], true);

        let stale_body = if embedding {
            serde_json::to_string(&siltbed_core::api::human::EmbeddingStatus::off()).unwrap()
        } else {
            let assign = env.run(&["reflect", "assign", "claude-code", name, "--json"]);
            assert!(assign.status.success(), "{assign:?}");
            let mut status =
                serde_json::to_value(siltbed_core::api::human::ReflectStatus::off(0)).unwrap();
            status["state"] = serde_json::json!({"state": "awaiting_consent"});
            status["sources"] = serde_json::json!([{
                "provider": "claude_code",
                "engine_name": name,
                "engine_id": old["api"]["engine_id"],
                "engine_kind": "openai-compatible",
                "destination": "https://a.example/v1",
                "model": "chat",
                "additional_party": true,
                "consented": false,
                "consent_mismatch": false,
                "pause_reason": null,
                "retry_at_ms": null
            }]);
            status.to_string()
        };
        assert!(
            !stale_body.contains("reload_applied"),
            "stale mock reply must omit reload_applied"
        );

        let dir = env.paths.secrets_dir();
        let uds = MockReloadUds::start(
            &env.paths.daemon_socket(),
            dir.clone(),
            name.to_owned(),
            "200 OK",
            stale_body,
        );
        init_args.pop();
        init_args.extend(["https://b.example/v1", "--replace"]);
        let r = parse_single_json_stdout(&env.run_with_stdin(&init_args, Some(b"fixture-b\n")));
        assert_eq!(r["ok"], true);
        assert_eq!(r["old_key_retained"], true, "{r:?}");
        assert_eq!(uds.observed(), vec!["fixture-a".to_owned()]);
        if embedding {
            let off_r = parse_single_json_stdout(&env.run(&["embedding", "off", "--json"]));
            assert_eq!(off_r["daemon"], "outdated", "{off_r:?}");
        } else {
            assert_eq!(r["daemon"], "outdated", "{r:?}");
        }
        assert!(
            dir.join(name).exists(),
            "stale reply without reload_applied must retain old secret for {name}: {r:?}"
        );
    }

    // 2. Timeout reply (`reload_applied: false`) -> treated as failed, old secret retained,
    //    `daemon: "failed"` for reflect; non-json prints failure/timeout notice to stderr.
    for (embedding, name) in [(false, "api"), (true, "online")] {
        let env = CliEnv::new("rrt");
        let mut init_args = if embedding {
            vec![
                "embedding",
                "add",
                name,
                "--dimensions",
                "256",
                "--min-similarity",
                "0.5",
            ]
        } else {
            vec!["reflect", "add-api", name]
        };
        init_args.extend([
            "--model",
            "chat",
            "--key-stdin",
            "--json",
            "--base-url",
            "https://a.example/v1",
        ]);
        assert!(
            env.run_with_stdin(&init_args, Some(b"fixture-a\n"))
                .status
                .success()
        );
        let mut val = if embedding {
            serde_json::to_value(siltbed_core::api::human::EmbeddingStatus::off()).unwrap()
        } else {
            serde_json::to_value(siltbed_core::api::human::ReflectStatus::off(0)).unwrap()
        };
        val["reload_applied"] = serde_json::json!(false);

        let dir = env.paths.secrets_dir();
        let uds = MockReloadUds::start(
            &env.paths.daemon_socket(),
            dir.clone(),
            name.to_owned(),
            "200 OK",
            val.to_string(),
        );
        init_args.pop();
        init_args.extend(["https://b.example/v1", "--replace"]);
        let r = parse_single_json_stdout(&env.run_with_stdin(&init_args, Some(b"fixture-b\n")));
        assert_eq!(r["ok"], true);
        assert_eq!(r["old_key_retained"], true, "{r:?}");
        assert_eq!(uds.observed(), vec!["fixture-a".to_owned()]);
        if embedding {
            let off_r = parse_single_json_stdout(&env.run(&["embedding", "off", "--json"]));
            assert_eq!(off_r["daemon"], "failed", "{off_r:?}");
        } else {
            assert_eq!(r["daemon"], "failed", "{r:?}");
        }
        assert!(
            dir.join(name).exists(),
            "timed-out reload (reload_applied: false) must retain old secret for {name}: {r:?}"
        );
        drop(uds);

        // Non-`--json` timeout must also report to stderr and retain old secret.
        let env_txt = CliEnv::new("rrtt");
        let mut txt_args = if embedding {
            vec![
                "embedding",
                "add",
                name,
                "--dimensions",
                "256",
                "--min-similarity",
                "0.5",
            ]
        } else {
            vec!["reflect", "add-api", name]
        };
        txt_args.extend([
            "--model",
            "chat",
            "--key-stdin",
            "--base-url",
            "https://a.example/v1",
        ]);
        assert!(
            env_txt
                .run_with_stdin(&txt_args, Some(b"fixture-a\n"))
                .status
                .success()
        );
        let dir_txt = env_txt.paths.secrets_dir();
        let uds_txt = MockReloadUds::start(
            &env_txt.paths.daemon_socket(),
            dir_txt.clone(),
            name.to_owned(),
            "200 OK",
            val.to_string(),
        );
        txt_args.pop();
        txt_args.extend(["https://b.example/v1", "--replace"]);
        let out_txt = env_txt.run_with_stdin(&txt_args, Some(b"fixture-b\n"));
        assert!(out_txt.status.success(), "{out_txt:?}");
        let stderr_txt = String::from_utf8_lossy(&out_txt.stderr);
        assert!(
            stderr_txt.contains("未能确认") || stderr_txt.contains("超时"),
            "non-json timeout must report unconfirmed/timeout reload on stderr: {stderr_txt:?}"
        );
        assert_eq!(uds_txt.observed(), vec!["fixture-a".to_owned()]);
        assert!(dir_txt.join(name).exists());
    }

    // 3. Daemon genuinely absent (both missing socket AND stale unlistening socket ->
    //    ConnectionRefused) -> `daemon: "not_running"`, `old_key_retained: false`, old key deleted.
    for (embedding, name) in [(false, "api"), (true, "online")] {
        for stale_sock in [false, true] {
            let env = CliEnv::new("rra");
            let mut args = if embedding {
                vec![
                    "embedding",
                    "add",
                    name,
                    "--dimensions",
                    "256",
                    "--min-similarity",
                    "0.5",
                ]
            } else {
                vec!["reflect", "add-api", name]
            };
            args.extend([
                "--model",
                "chat",
                "--key-stdin",
                "--json",
                "--base-url",
                "https://a.example/v1",
            ]);
            assert!(
                env.run_with_stdin(&args, Some(b"fixture-a\n"))
                    .status
                    .success()
            );
            if stale_sock {
                let sock = env.paths.daemon_socket();
                fs::create_dir_all(sock.parent().unwrap()).unwrap();
                let listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();
                drop(listener);
                assert!(sock.exists());
            }
            args.pop();
            args.extend(["https://b.example/v1", "--replace"]);
            let r = parse_single_json_stdout(&env.run_with_stdin(&args, Some(b"fixture-b\n")));
            assert_eq!(r["ok"], true);
            assert_eq!(
                r["old_key_retained"], false,
                "stale_sock={stale_sock} {r:?}"
            );
            if embedding {
                let off_r = parse_single_json_stdout(&env.run(&["embedding", "off", "--json"]));
                assert_eq!(
                    off_r["daemon"], "not_running",
                    "stale_sock={stale_sock} {off_r:?}"
                );
            } else {
                assert_eq!(r["daemon"], "not_running", "stale_sock={stale_sock} {r:?}");
            }
            assert!(
                !env.paths.secrets_dir().join(name).exists(),
                "absent daemon (stale_sock={stale_sock}) must delete old secret for {name}"
            );
        }
    }

    // 4. Confirmed applied reload (`reload_applied: true`) -> `daemon: "reloaded"`,
    //    `old_key_retained: false`, old key deleted.
    for (embedding, name) in [(false, "api"), (true, "online")] {
        let env = CliEnv::new("rrok");
        let mut args = if embedding {
            vec![
                "embedding",
                "add",
                name,
                "--dimensions",
                "256",
                "--min-similarity",
                "0.5",
            ]
        } else {
            vec!["reflect", "add-api", name]
        };
        args.extend([
            "--model",
            "chat",
            "--key-stdin",
            "--json",
            "--base-url",
            "https://a.example/v1",
        ]);
        assert!(
            env.run_with_stdin(&args, Some(b"fixture-a\n"))
                .status
                .success()
        );
        let mut val = if embedding {
            serde_json::to_value(siltbed_core::api::human::EmbeddingStatus::off()).unwrap()
        } else {
            serde_json::to_value(siltbed_core::api::human::ReflectStatus::off(0)).unwrap()
        };
        val["reload_applied"] = serde_json::json!(true);

        let dir = env.paths.secrets_dir();
        let uds = MockReloadUds::start(
            &env.paths.daemon_socket(),
            dir.clone(),
            name.to_owned(),
            "200 OK",
            val.to_string(),
        );
        args.pop();
        args.extend(["https://b.example/v1", "--replace"]);
        let r = parse_single_json_stdout(&env.run_with_stdin(&args, Some(b"fixture-b\n")));
        assert_eq!(r["ok"], true);
        assert_eq!(r["old_key_retained"], false, "{r:?}");
        assert_eq!(uds.observed(), vec!["fixture-a".to_owned()]);
        if embedding {
            let off_r = parse_single_json_stdout(&env.run(&["embedding", "off", "--json"]));
            assert_eq!(off_r["daemon"], "reloaded", "{off_r:?}");
        } else {
            assert_eq!(r["daemon"], "reloaded", "{r:?}");
        }
        assert!(
            !dir.join(name).exists(),
            "confirmed reload (reload_applied: true) must delete old secret for {name}"
        );
    }
}

#[test]
fn review_simultaneous_add_keeps_both_entries() {
    // 1. Concurrent reflect + embedding adds (8 rounds) must keep BOTH config entries and BOTH
    //    secret files with each entry pointing to its exact secret.
    for run in 1..=8 {
        let env = CliEnv::new("rrc");
        let dir = env.paths.secrets_dir();
        let root = env.paths.root().to_path_buf();
        let home = env.home.clone();
        let bin_dir = env.bin_dir.clone();
        let barrier = Arc::new(std::sync::Barrier::new(2));

        let spawn_one = |embedding: bool, key: &'static str| {
            let root = root.clone();
            let home = home.clone();
            let bin_dir = bin_dir.clone();
            let barrier = Arc::clone(&barrier);
            thread::spawn(move || {
                let mut cmd = Command::new(silt_bin());
                cmd.env_clear()
                    .env("HOME", &home)
                    .env("PATH", format!("{}:/usr/bin:/bin", bin_dir.display()))
                    .env(SILTBED_HOME_ENV, &root)
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped());
                if embedding {
                    cmd.args([
                        "embedding",
                        "add",
                        "shared",
                        "--base-url",
                        "https://embed.example/v1",
                        "--model",
                        "m",
                        "--dimensions",
                        "256",
                        "--min-similarity",
                        "0.5",
                        "--key-stdin",
                        "--json",
                    ]);
                } else {
                    cmd.args([
                        "reflect",
                        "add-api",
                        "shared",
                        "--base-url",
                        "https://reflect.example/v1",
                        "--model",
                        "m",
                        "--key-stdin",
                        "--json",
                    ]);
                }
                barrier.wait();
                let mut child = cmd.spawn().unwrap();
                child
                    .stdin
                    .as_mut()
                    .unwrap()
                    .write_all(format!("{key}\n").as_bytes())
                    .unwrap();
                child.wait_with_output().unwrap()
            })
        };
        let t1 = spawn_one(false, "sk-concurrent-reflect-111");
        let t2 = spawn_one(true, "sk-concurrent-embed-222");
        let o1 = t1.join().unwrap();
        let o2 = t2.join().unwrap();
        assert!(o1.status.success(), "run {run} reflect failed: {o1:?}");
        assert!(o2.status.success(), "run {run} embed failed: {o2:?}");
        let text = fs::read_to_string(env.paths.config_file()).unwrap();
        assert!(
            text.contains("https://reflect.example/v1")
                && text.contains("https://embed.example/v1"),
            "run {run}: both commands returned success but config lost an entry:\n{text}"
        );
        let reflect_key = match siltbed_reflect::config::parse_engine(&text, "shared")
            .unwrap()
            .unwrap()
        {
            siltbed_reflect::config::ConfiguredEngine::Valid(
                siltbed_reflect::config::ReflectEngineConfig::OpenAiCompatible(c),
            ) => c.api_key_name.unwrap(),
            other => panic!("unexpected reflect engine: {other:?}"),
        };
        let embed_key = match siltbed_embed::config::parse_profile(&text, "shared")
            .unwrap()
            .unwrap()
        {
            siltbed_embed::config::ConfiguredProfile::OpenAiCompatible(c) => {
                c.api_key_name.unwrap()
            }
            other => panic!("unexpected embed profile: {other:?}"),
        };
        assert_ne!(reflect_key, embed_key);
        assert_eq!(
            siltbed_embed::secrets::read_secret(&dir, &reflect_key)
                .unwrap()
                .as_str(),
            "sk-concurrent-reflect-111"
        );
        assert_eq!(
            siltbed_embed::secrets::read_secret(&dir, &embed_key)
                .unwrap()
                .as_str(),
            "sk-concurrent-embed-222"
        );
    }

    // 2. Concurrent reflect + reflect adds (two distinct engine names) must keep BOTH entries and
    //    their matching secrets.
    for run in 1..=6 {
        let env = CliEnv::new("rrcr");
        let dir = env.paths.secrets_dir();
        let root = env.paths.root().to_path_buf();
        let home = env.home.clone();
        let bin_dir = env.bin_dir.clone();
        let barrier = Arc::new(std::sync::Barrier::new(2));

        let spawn_reflect = |name: &'static str, url: &'static str, key: &'static str| {
            let root = root.clone();
            let home = home.clone();
            let bin_dir = bin_dir.clone();
            let barrier = Arc::clone(&barrier);
            thread::spawn(move || {
                let mut cmd = Command::new(silt_bin());
                cmd.env_clear()
                    .env("HOME", &home)
                    .env("PATH", format!("{}:/usr/bin:/bin", bin_dir.display()))
                    .env(SILTBED_HOME_ENV, &root)
                    .args([
                        "reflect",
                        "add-api",
                        name,
                        "--base-url",
                        url,
                        "--model",
                        "m",
                        "--key-stdin",
                        "--json",
                    ])
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped());
                barrier.wait();
                let mut child = cmd.spawn().unwrap();
                child
                    .stdin
                    .as_mut()
                    .unwrap()
                    .write_all(format!("{key}\n").as_bytes())
                    .unwrap();
                child.wait_with_output().unwrap()
            })
        };
        let t1 = spawn_reflect("api-a", "https://a.example/v1", "sk-reflect-a-111");
        let t2 = spawn_reflect("api-b", "https://b.example/v1", "sk-reflect-b-222");
        let o1 = t1.join().unwrap();
        let o2 = t2.join().unwrap();
        assert!(o1.status.success(), "run {run} api-a failed: {o1:?}");
        assert!(o2.status.success(), "run {run} api-b failed: {o2:?}");
        let text = fs::read_to_string(env.paths.config_file()).unwrap();
        assert!(
            text.contains("https://a.example/v1") && text.contains("https://b.example/v1"),
            "run {run}: concurrent reflect+reflect adds lost an entry:\n{text}"
        );
        let key_a = match siltbed_reflect::config::parse_engine(&text, "api-a")
            .unwrap()
            .unwrap()
        {
            siltbed_reflect::config::ConfiguredEngine::Valid(
                siltbed_reflect::config::ReflectEngineConfig::OpenAiCompatible(c),
            ) => c.api_key_name.unwrap(),
            other => panic!("unexpected api-a: {other:?}"),
        };
        let key_b = match siltbed_reflect::config::parse_engine(&text, "api-b")
            .unwrap()
            .unwrap()
        {
            siltbed_reflect::config::ConfiguredEngine::Valid(
                siltbed_reflect::config::ReflectEngineConfig::OpenAiCompatible(c),
            ) => c.api_key_name.unwrap(),
            other => panic!("unexpected api-b: {other:?}"),
        };
        assert_eq!(
            siltbed_embed::secrets::read_secret(&dir, &key_a)
                .unwrap()
                .as_str(),
            "sk-reflect-a-111"
        );
        assert_eq!(
            siltbed_embed::secrets::read_secret(&dir, &key_b)
                .unwrap()
                .as_str(),
            "sk-reflect-b-222"
        );
    }

    // 3. Read-only commands must NEVER create `config.lock` or the data directory.
    let env_ro = CliEnv::new("rro");
    assert!(!env_ro.paths.root().exists());
    assert!(
        env_ro
            .run(&["embedding", "list", "--json"])
            .status
            .success()
    );
    assert!(
        env_ro
            .run(&["reflect", "engines", "--json"])
            .status
            .success()
    );
    assert!(
        !env_ro.paths.root().exists(),
        "read-only list/engines must not create data dir or lock file"
    );
}

#[test]
fn review_no_immediate_off_claim_when_reload_unconfirmed() {
    let env = CliEnv::new("rr3msg");
    assert_eq!(
        recheck_add(
            &env,
            true,
            "online",
            "https://a.example/v1",
            false,
            b"fixture-a\n"
        )["ok"],
        true
    );
    let text = fs::read_to_string(env.paths.config_file()).unwrap();
    fs::write(
        env.paths.config_file(),
        format!("{text}\n[retrieval]\nembedding = \"online\"\n"),
    )
    .unwrap();
    let mut st = siltbed_core::api::human::EmbeddingStatus::off();
    st.state = siltbed_core::api::human::EmbeddingState::Idle;
    st.reload_applied = Some(false);
    let mock = MockReloadUds::start(
        &env.paths.daemon_socket(),
        env.paths.secrets_dir(),
        "online".to_owned(),
        "200 OK",
        serde_json::to_string(&st).unwrap(),
    );
    let out = env.run(&["embedding", "off"]);
    assert!(out.status.success(), "{out:?}");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("超时"), "{stderr:?}");
    assert!(
        stdout.contains("已保存关闭配置") && !stdout.contains("已关闭向量补算"),
        "stdout={stdout}, stderr={stderr}"
    );
    drop(mock);

    // Reflect assign when reload is unconfirmed (timeout) must also say saved-config, not applied.
    assert_eq!(
        recheck_add(
            &env,
            false,
            "api",
            "https://a.example/v1",
            false,
            b"fixture-a\n"
        )["ok"],
        true
    );
    let mut rst = siltbed_core::api::human::ReflectStatus::off(0);
    rst.reload_applied = Some(false);
    let _rmock = MockReloadUds::start(
        &env.paths.daemon_socket(),
        env.paths.secrets_dir(),
        "api".to_owned(),
        "200 OK",
        serde_json::to_string(&rst).unwrap(),
    );
    let assign_out = env.run(&["reflect", "assign", "claude-code", "api"]);
    assert!(assign_out.status.success(), "{assign_out:?}");
    let assign_stdout = String::from_utf8_lossy(&assign_out.stdout);
    let assign_stderr = String::from_utf8_lossy(&assign_out.stderr);
    assert!(assign_stderr.contains("超时"), "{assign_stderr:?}");
    assert!(
        assign_stdout.contains("已保存")
            && !assign_stdout.contains("已将 claude-code 的后台整理分配给"),
        "stdout={assign_stdout}, stderr={assign_stderr}"
    );
}

#[test]
fn review_socket_metadata_error_is_not_a_timeout() {
    for args in [
        vec!["embedding", "off"],
        vec!["reflect", "assign", "claude-code", "none"],
    ] {
        let env = CliEnv::new("rr3md");
        fs::create_dir_all(env.paths.root()).unwrap();
        // Place a regular file at `<root>/run` so `symlink_metadata(<root>/run/memoryd.sock)`
        // fails with ENOTDIR before any RPC happens.
        fs::write(env.paths.run_dir(), "fixture").unwrap();
        let out = env.run(&args);
        assert!(out.status.success(), "{args:?} -> {out:?}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            !stderr.contains("超时") && stderr.contains("无法确认后台状态"),
            "metadata failed before RPC for {args:?}, stderr={stderr:?}"
        );
    }
}

#[test]
fn r4_cleanup_does_not_remove_a_later_key_set_for_reflect_and_embedding() {
    // 1. Reflect host change: concurrent key set to the old secret name during reload must survive
    //    cleanup and report `old_key_retained: true`.
    {
        let env = CliEnv::new("rr4cr");
        let dir = env.paths.secrets_dir();
        let first = recheck_add(
            &env,
            false,
            "r4-old",
            "https://a.example/v1",
            false,
            b"fixture-old\n",
        );
        assert_eq!(first["ok"], true);
        let mut st = siltbed_core::api::human::ReflectStatus::off(0);
        st.reload_applied = Some(true);
        let mock = MockReloadUds::start(
            &env.paths.daemon_socket(),
            dir.clone(),
            "r4-old".to_owned(),
            "200 OK",
            serde_json::to_string(&st).unwrap(),
        );
        let result = recheck_add(
            &env,
            false,
            "r4-old",
            "https://b.example/v1",
            true,
            b"fixture-b\n",
        );
        assert_eq!(mock.observed(), vec!["fixture-old".to_owned()]);
        drop(mock);
        assert_eq!(result["daemon"], "reloaded");
        assert_eq!(result["old_key_retained"], true, "{result}");
        assert_eq!(
            fs::read_to_string(dir.join("r4-old")).ok().as_deref(),
            Some("fixture-new-independent"),
            "reflect cleanup after waiting removed another writer's file: {result}"
        );
    }

    // 2. Embedding host change: same protection must hold for `silt embedding add --replace`.
    {
        let env = CliEnv::new("rr4ce");
        let dir = env.paths.secrets_dir();
        let first = recheck_add(
            &env,
            true,
            "r4-embed-old",
            "https://a.example/v1",
            false,
            b"fixture-old\n",
        );
        assert_eq!(first["ok"], true);
        let mut st = siltbed_core::api::human::EmbeddingStatus::off();
        st.reload_applied = Some(true);
        let mock = MockReloadUds::start(
            &env.paths.daemon_socket(),
            dir.clone(),
            "r4-embed-old".to_owned(),
            "200 OK",
            serde_json::to_string(&st).unwrap(),
        );
        let result = recheck_add(
            &env,
            true,
            "r4-embed-old",
            "https://b.example/v1",
            true,
            b"fixture-b\n",
        );
        assert_eq!(mock.observed(), vec!["fixture-old".to_owned()]);
        drop(mock);
        assert_eq!(result["old_key_retained"], true, "{result}");
        assert_eq!(
            fs::read_to_string(dir.join("r4-embed-old")).ok().as_deref(),
            Some("fixture-new-independent"),
            "embedding cleanup after waiting removed another writer's file: {result}"
        );
    }

    // 3. Normal host change (old file untouched) must STILL delete the old secret and report
    //    `old_key_retained: false` for both reflect and embedding.
    for is_embedding in [false, true] {
        let env = CliEnv::new(if is_embedding { "rr4ne" } else { "rr4nr" });
        let dir = env.paths.secrets_dir();
        assert_eq!(
            recheck_add(
                &env,
                is_embedding,
                "normal-old",
                "https://a.example/v1",
                false,
                b"fixture-normal-old\n",
            )["ok"],
            true
        );
        let body = if is_embedding {
            let mut st = siltbed_core::api::human::EmbeddingStatus::off();
            st.reload_applied = Some(true);
            serde_json::to_string(&st).unwrap()
        } else {
            let mut st = siltbed_core::api::human::ReflectStatus::off(0);
            st.reload_applied = Some(true);
            serde_json::to_string(&st).unwrap()
        };
        let mock = MockReloadUds::start(
            &env.paths.daemon_socket(),
            dir.clone(),
            "normal-old".to_owned(),
            "200 OK",
            body,
        );
        let result = recheck_add(
            &env,
            is_embedding,
            "normal-old",
            "https://b.example/v1",
            true,
            b"fixture-normal-b\n",
        );
        assert_eq!(mock.observed(), vec!["fixture-normal-old".to_owned()]);
        drop(mock);
        assert_eq!(result["old_key_retained"], false, "{result}");
        assert!(
            !dir.join("normal-old").exists(),
            "normal host change must still delete untouched old secret file"
        );
    }
}

#[test]
fn r4_writes_reject_symlinked_root() {
    let env = CliEnv::new("rr4sym");
    let real = env.home.join("real");
    fs::create_dir_all(&real).unwrap();
    std::os::unix::fs::symlink(&real, env.paths.root()).unwrap();
    let out = env.run(&["embedding", "off", "--json"]);
    assert!(!out.status.success(), "{out:?}");
    assert_eq!(parse_single_json_stdout(&out)["code"], "unsafe_config_path");
    assert_eq!(fs::read_dir(&real).unwrap().count(), 0);
}
