#![cfg(unix)]
#![allow(clippy::too_many_lines)]

//! End-to-end CLI tests for `silt embedding … --json` and `silt embedding add`
//! (`docs/PHASE_3_PLAN.md` §17.1, §17.2, §17.6).
//!
//! Uses isolated short `/tmp` directories with cleared environments, never downloads real model
//! weights, and asserts empty stderr on every `--json` invocation.

use std::fs::{self, File};
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::Value;
use siltbed_core::api::human::{
    EgressScopeStats, EmbeddingConsent, EmbeddingStatus, HumanEmbeddingConsentResponse,
};
use siltbed_core::api::rpc::{ErrorBody, ErrorEnvelope, HelloResponse, RPC_VERSION};
use siltbed_core::ids::ProjectId;
use siltbed_core::paths::{SILTBED_HOME_ENV, SiltbedPaths};
use siltbed_embed::catalog;
use siltbed_embed::config;
use tokio::sync::oneshot;

const MODEL_E5: &str = "multilingual-e5-small";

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

    fn run_with_stdin(&self, args: &[&str], stdin_bytes: &[u8]) -> Output {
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
            let _ = stdin.write_all(stdin_bytes);
        }
        child.wait_with_output().expect("wait silt")
    }
}

fn parse_json_lines(out: &Output) -> Vec<Value> {
    assert!(
        out.stderr.is_empty(),
        "expected empty stderr for --json, got: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8(out.stdout.clone()).expect("utf8 stdout");
    let lines: Vec<Value> = stdout
        .lines()
        .map(|l| serde_json::from_str(l).unwrap_or_else(|e| panic!("bad JSON `{l}`: {e}")))
        .collect();
    assert!(!lines.is_empty(), "expected at least one JSON line");
    lines
}

fn create_sized_placeholder_model(models_dir: &Path, model_name: &str) {
    let model = catalog::find(model_name).expect("known builtin model");
    let dir = models_dir.join(model.name);
    fs::create_dir_all(&dir).unwrap();
    fs::set_permissions(models_dir, fs::Permissions::from_mode(0o700)).unwrap();
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
    for file in model.files {
        let path = dir.join(file.name);
        let f = File::create(&path).unwrap();
        f.set_len(file.size).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    }
}

#[test]
fn list_json_covers_all_config_states_downloaded_bytes_key_states_and_invalid_profiles() {
    let env = CliEnv::new("sbj1");

    // 1. Absent config.toml.
    let out = env.run(&["embedding", "list", "--json"]);
    assert!(out.status.success());
    let lines = parse_json_lines(&out);
    assert_eq!(lines.len(), 1);
    let r = &lines[0];
    assert_eq!(r["type"], "result");
    assert_eq!(r["ok"], true);
    assert_eq!(r["config"]["state"], "absent");
    assert!(r["config"]["reason"].is_null());
    assert_eq!(r["models"].as_array().unwrap().len(), catalog::all().len());
    assert_eq!(r["models"][0]["state"], "missing");
    assert_eq!(r["models"][0]["downloaded_bytes"], 0);
    assert_eq!(r["remotes"].as_array().unwrap().len(), 0);
    assert_eq!(r["invalid_profiles"].as_array().unwrap().len(), 0);

    // 2. Partial download (`.part` file) + ready model + multiple remotes with each key state + invalid profile.
    fs::create_dir_all(env.paths.root()).unwrap();
    let e5 = catalog::find(MODEL_E5).unwrap();
    let e5_dir = env.paths.models_dir().join(e5.name);
    fs::create_dir_all(&e5_dir).unwrap();
    fs::write(e5_dir.join("config.json.part"), vec![0u8; 123]).unwrap();

    create_sized_placeholder_model(&env.paths.models_dir(), "qwen3-embedding-0.6b");

    let secrets_dir = env.paths.secrets_dir();
    fs::create_dir_all(&secrets_dir).unwrap();
    fs::set_permissions(&secrets_dir, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(secrets_dir.join("good_key"), "synthetic-ready-token").unwrap();
    fs::set_permissions(
        secrets_dir.join("good_key"),
        fs::Permissions::from_mode(0o600),
    )
    .unwrap();
    fs::write(secrets_dir.join("bad_perm"), "synthetic-unsafe-token").unwrap();
    fs::set_permissions(
        secrets_dir.join("bad_perm"),
        fs::Permissions::from_mode(0o644),
    )
    .unwrap();

    let cfg_text = "\
version = 1

[retrieval]
embedding = \"remote_ok\"

[embedding.remote_ok]
kind = \"openai-compatible\"
base_url = \"https://api.example.com/v1\"
model = \"embed-v1\"
dimensions = 512
min_similarity = 0.5
api_key = \"file:good_key\"

[embedding.remote_none]
kind = \"openai-compatible\"
base_url = \"https://none.example.com/v1\"
model = \"embed-v2\"
dimensions = 256
min_similarity = 0.5

[embedding.remote_missing]
kind = \"openai-compatible\"
base_url = \"https://missing.example.com/v1\"
model = \"embed-v3\"
dimensions = 256
min_similarity = 0.5
api_key = \"file:absent_key\"

[embedding.remote_unsafe]
kind = \"openai-compatible\"
base_url = \"https://unsafe.example.com/v1\"
model = \"embed-v4\"
dimensions = 256
min_similarity = 0.5
api_key = \"file:bad_perm\"

[embedding.idle_online]
kind = \"builtin\"
model = \"multilingual-e5-small\"

[embedding.broken_profile]
kind = \"openai-compatible\"
base_url = \"http://insecure.example.com/v1\"
model = \"bad\"
dimensions = 256
min_similarity = 0.5
";
    fs::write(env.paths.config_file(), cfg_text).unwrap();

    let out = env.run(&["embedding", "list", "--json"]);
    assert!(out.status.success());
    let r = &parse_json_lines(&out)[0];
    assert_eq!(r["config"]["state"], "remote");
    assert_eq!(r["config"]["active_profile"], "remote_ok");
    assert_eq!(r["config"]["active_model"], "embed-v1");

    let builtin_profiles = r["builtin_profiles"].as_array().unwrap();
    assert!(
        builtin_profiles
            .iter()
            .any(|v| v.as_str() == Some("idle_online")),
        "inactive builtin profile must appear in builtin_profiles: {builtin_profiles:?}"
    );

    let models = r["models"].as_array().unwrap();
    let e5_row = models.iter().find(|m| m["name"] == MODEL_E5).unwrap();
    assert_eq!(e5_row["state"], "incomplete");
    assert_eq!(e5_row["downloaded_bytes"], 123);
    assert_eq!(e5_row["in_use"], false);
    let qwen_row = models
        .iter()
        .find(|m| m["name"] == "qwen3-embedding-0.6b")
        .unwrap();
    assert_eq!(qwen_row["state"], "ready");
    assert_eq!(
        qwen_row["downloaded_bytes"],
        catalog::find("qwen3-embedding-0.6b").unwrap().total_bytes()
    );

    let remotes = r["remotes"].as_array().unwrap();
    assert_eq!(remotes.len(), 4);
    let find_remote = |name: &str| remotes.iter().find(|x| x["profile"] == name).unwrap();
    assert_eq!(find_remote("remote_ok")["key"], "ready");
    assert_eq!(find_remote("remote_ok")["in_use"], true);
    assert_eq!(find_remote("remote_none")["key"], "none");
    assert_eq!(find_remote("remote_none")["in_use"], false);
    assert_eq!(find_remote("remote_missing")["key"], "missing");
    assert_eq!(find_remote("remote_unsafe")["key"], "unsafe");

    let invalids = r["invalid_profiles"].as_array().unwrap();
    assert_eq!(invalids.len(), 1);
    assert_eq!(invalids[0]["name"], "broken_profile");
    assert_eq!(invalids[0]["reason"], "insecure_base_url");

    // 3. Invalid config.toml -> state = "invalid".
    fs::write(env.paths.config_file(), "not = [toml\n").unwrap();
    let out = env.run(&["embedding", "list", "--json"]);
    assert!(out.status.success());
    let r = &parse_json_lines(&out)[0];
    assert_eq!(r["config"]["state"], "invalid");
    assert_eq!(r["config"]["reason"], "invalid_toml");

    // 4. Symlink config.toml -> state = "unreadable", reason = "unsafe_config_path".
    fs::remove_file(env.paths.config_file()).unwrap();
    let outside = env.home.join("out.toml");
    fs::write(&outside, "version = 1\n").unwrap();
    symlink(&outside, env.paths.config_file()).unwrap();
    let out = env.run(&["embedding", "list", "--json"]);
    assert!(out.status.success());
    let r = &parse_json_lines(&out)[0];
    assert_eq!(r["config"]["state"], "unreadable");
    assert_eq!(r["config"]["reason"], "unsafe_config_path");
}

#[tokio::test]
async fn use_and_off_json_cover_expect_spec_consent_and_daemon_states_without_replacing_daemon() {
    let env = CliEnv::new("sbj2");
    fs::create_dir_all(env.paths.run_dir()).unwrap();

    // Missing builtin model -> model_missing.
    let out = env.run(&["embedding", "use", MODEL_E5, "--json"]);
    assert!(!out.status.success());
    let err = &parse_json_lines(&out)[0];
    assert_eq!(err["type"], "error");
    assert_eq!(err["code"], "model_missing");

    // Ready builtin model, daemon not running -> daemon = "not_running".
    create_sized_placeholder_model(&env.paths.models_dir(), MODEL_E5);
    let out = env.run(&["embedding", "use", MODEL_E5, "--json"]);
    assert!(out.status.success());
    let ok = &parse_json_lines(&out)[0];
    assert_eq!(ok["type"], "result");
    assert_eq!(ok["ok"], true);
    assert_eq!(ok["model"], MODEL_E5);
    assert_eq!(ok["daemon"], "not_running");

    // Add a remote profile.
    let add_out = env.run(&[
        "embedding",
        "add",
        "online",
        "--base-url=https://api.example.com/v1",
        "--model=embed-1",
        "--dimensions=512",
        "--min-similarity=0.5",
        "--json",
    ]);
    assert!(add_out.status.success());
    let added = &parse_json_lines(&add_out)[0];
    let spec_id = added["remote"]["spec_id"].as_str().unwrap().to_owned();

    // `--expect-spec` mismatch -> config_changed without contacting daemon or modifying config.
    let mismatch = env.run(&[
        "embedding",
        "use",
        "online",
        "--expect-spec=0000000000000000000000000000000000000000000000000000000000000000",
        "--json",
    ]);
    assert!(!mismatch.status.success());
    let err = &parse_json_lines(&mismatch)[0];
    assert_eq!(err["code"], "config_changed");

    // Mock daemon with OLDER rpc_version (0) to prove `--json` NEVER sends `/v1/shutdown`.
    let shutdown_calls = Arc::new(AtomicUsize::new(0));
    let sock = env.paths.validated_daemon_socket().unwrap();
    let listener = tokio::net::UnixListener::bind(&sock).unwrap();
    let sc = Arc::clone(&shutdown_calls);
    let old_app = Router::new()
        .route(
            "/v1/hello",
            get(|| async {
                Json(HelloResponse {
                    service: "siltbed-memoryd".into(),
                    version: "0.0.1".into(),
                    rpc_version: 0,
                    store_schema_version: 1,
                    sqlite_version: "3.51.3".into(),
                    pid: std::process::id(),
                })
            }),
        )
        .route(
            "/v1/shutdown",
            post(move || {
                let sc = Arc::clone(&sc);
                async move {
                    sc.fetch_add(1, Ordering::SeqCst);
                    StatusCode::OK
                }
            }),
        );
    let (stop_tx, stop_rx) = oneshot::channel::<()>();
    let srv = tokio::spawn(async move {
        let _ = axum::serve(listener, old_app)
            .with_graceful_shutdown(async {
                let _ = stop_rx.await;
            })
            .await;
    });

    // `off --json` against outdated daemon -> daemon = "outdated", zero shutdown calls.
    let paths_root = env.paths.root().to_path_buf();
    let home = env.home.clone();
    let off_old = tokio::task::spawn_blocking(move || {
        Command::new(silt_bin())
            .args(["embedding", "off", "--json"])
            .env_clear()
            .env("HOME", &home)
            .env(SILTBED_HOME_ENV, &paths_root)
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    assert!(off_old.status.success());
    assert_eq!(parse_json_lines(&off_old)[0]["daemon"], "outdated");
    assert_eq!(shutdown_calls.load(Ordering::SeqCst), 0);

    // `use online --json` against outdated daemon -> error `daemon_outdated`, zero shutdown calls.
    let paths_root = env.paths.root().to_path_buf();
    let home = env.home.clone();
    let spec_clone = spec_id.clone();
    let use_old = tokio::task::spawn_blocking(move || {
        Command::new(silt_bin())
            .args([
                "embedding",
                "use",
                "online",
                &format!("--expect-spec={spec_clone}"),
                "--json",
            ])
            .env_clear()
            .env("HOME", &home)
            .env(SILTBED_HOME_ENV, &paths_root)
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    assert!(!use_old.status.success());
    assert_eq!(parse_json_lines(&use_old)[0]["code"], "daemon_outdated");
    assert_eq!(shutdown_calls.load(Ordering::SeqCst), 0);

    let _ = stop_tx.send(());
    let _ = srv.await;
    let _ = fs::remove_file(&sock);

    // Mock current daemon with matching consent & reload support.
    let consent_enabled = Arc::new(AtomicBool::new(false));
    let reload_fail = Arc::new(AtomicBool::new(false));
    let ce = Arc::clone(&consent_enabled);
    let rf = Arc::clone(&reload_fail);
    let spec_for_srv = spec_id.clone();
    let listener2 = tokio::net::UnixListener::bind(&sock).unwrap();
    let ok_app = Router::new()
        .route(
            "/v1/hello",
            get(|| async {
                Json(HelloResponse {
                    service: "siltbed-memoryd".into(),
                    version: env!("CARGO_PKG_VERSION").into(),
                    rpc_version: RPC_VERSION,
                    store_schema_version: 5,
                    sqlite_version: "3.51.3".into(),
                    pid: std::process::id(),
                })
            }),
        )
        .route(
            "/v1/human/embedding_consent",
            post(move || {
                let ce = Arc::clone(&ce);
                let sid = spec_for_srv.clone();
                async move {
                    let consent = if ce.load(Ordering::SeqCst) {
                        Some(EmbeddingConsent {
                            spec_id: sid,
                            endpoint: "https://api.example.com/v1".into(),
                            model: "embed-1".into(),
                            include_events: false,
                            revision: 1,
                            granted_at: 1_700_000_000_000,
                            allowed_projects: vec![ProjectId::from_raw("p1")],
                        })
                    } else {
                        None
                    };
                    Json(HumanEmbeddingConsentResponse {
                        consent,
                        revision: 1,
                        resolved_projects: Vec::new(),
                        stats: EgressScopeStats::default(),
                    })
                }
            }),
        )
        .route(
            "/v1/human/embedding_reload",
            post(move || {
                let rf = Arc::clone(&rf);
                async move {
                    if rf.load(Ordering::SeqCst) {
                        (
                            StatusCode::INTERNAL_SERVER_ERROR,
                            Json(ErrorEnvelope {
                                error: ErrorBody {
                                    code: "internal".into(),
                                    message: "boom".into(),
                                },
                            }),
                        )
                            .into_response()
                    } else {
                        let mut st = EmbeddingStatus::off();
                        st.reload_applied = Some(true);
                        Json(st).into_response()
                    }
                }
            }),
        );
    let (stop2_tx, stop2_rx) = oneshot::channel::<()>();
    let srv2 = tokio::spawn(async move {
        let _ = axum::serve(listener2, ok_app)
            .with_graceful_shutdown(async {
                let _ = stop2_rx.await;
            })
            .await;
    });

    // Without consent -> consent_required.
    let paths_root = env.paths.root().to_path_buf();
    let home = env.home.clone();
    let spec_c = spec_id.clone();
    let no_consent = tokio::task::spawn_blocking(move || {
        Command::new(silt_bin())
            .args([
                "embedding",
                "use",
                "online",
                &format!("--expect-spec={spec_c}"),
                "--json",
            ])
            .env_clear()
            .env("HOME", &home)
            .env(SILTBED_HOME_ENV, &paths_root)
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    assert!(!no_consent.status.success());
    assert_eq!(parse_json_lines(&no_consent)[0]["code"], "consent_required");

    // With consent -> ok, daemon = "reloaded".
    consent_enabled.store(true, Ordering::SeqCst);
    let paths_root = env.paths.root().to_path_buf();
    let home = env.home.clone();
    let spec_c = spec_id.clone();
    let with_consent = tokio::task::spawn_blocking(move || {
        Command::new(silt_bin())
            .args([
                "embedding",
                "use",
                "online",
                &format!("--expect-spec={spec_c}"),
                "--json",
            ])
            .env_clear()
            .env("HOME", &home)
            .env(SILTBED_HOME_ENV, &paths_root)
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    assert!(with_consent.status.success());
    let ok = &parse_json_lines(&with_consent)[0];
    assert_eq!(ok["ok"], true);
    assert_eq!(ok["profile"], "online");
    assert_eq!(ok["daemon"], "reloaded");

    // Reload error -> `off --json` still succeeds with daemon = "failed".
    reload_fail.store(true, Ordering::SeqCst);
    let paths_root = env.paths.root().to_path_buf();
    let home = env.home.clone();
    let off_fail = tokio::task::spawn_blocking(move || {
        Command::new(silt_bin())
            .args(["embedding", "off", "--json"])
            .env_clear()
            .env("HOME", &home)
            .env(SILTBED_HOME_ENV, &paths_root)
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    assert!(off_fail.status.success());
    assert_eq!(parse_json_lines(&off_fail)[0]["daemon"], "failed");

    let _ = stop2_tx.send(());
    let _ = srv2.await;
}

#[test]
fn add_command_preserves_comments_rejects_errors_rolls_back_secret_and_never_connects() {
    let env = CliEnv::new("sbj3");
    fs::create_dir_all(env.paths.root()).unwrap();

    // Start a local TCP listener to prove `add` makes ZERO network connections.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    listener.set_nonblocking(true).unwrap();
    let conns = Arc::new(AtomicUsize::new(0));
    let stop = Arc::new(AtomicBool::new(false));
    let c_clone = Arc::clone(&conns);
    let s_clone = Arc::clone(&stop);
    let accept_thread = std::thread::spawn(move || {
        while !s_clone.load(Ordering::Acquire) {
            if listener.accept().is_ok() {
                c_clone.fetch_add(1, Ordering::SeqCst);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    });

    let initial = "\
# keep top comment
version = 1

[custom]
hello = \"world\"

[retrieval]
# keep retrieval untouched
embedding = \"local\"

[embedding.local]
kind = \"builtin\"
model = \"multilingual-e5-small\"
";
    fs::write(env.paths.config_file(), initial).unwrap();

    // 1. Add remote profile with `--key-stdin` and leading-hyphen model value (`--model=-dash`).
    let secret_val = ["sk-", "demo-key-", "secret9876543210abcdef"].concat();
    let base_url_arg = format!("--base-url=http://127.0.0.1:{}/v1", addr.port());
    let add_ok = env.run_with_stdin(
        &[
            "embedding",
            "add",
            "online",
            &base_url_arg,
            "--model=-dash-model",
            "--dimensions=512",
            "--min-similarity=0.55",
            "--key-stdin",
            "--json",
        ],
        format!("{secret_val}\n").as_bytes(),
    );
    assert!(add_ok.status.success(), "{add_ok:?}");
    let stdout_str = String::from_utf8_lossy(&add_ok.stdout);
    assert!(!stdout_str.contains(&secret_val), "key leaked to stdout");
    let lines = parse_json_lines(&add_ok);
    assert_eq!(lines[0]["ok"], true);
    assert_eq!(lines[0]["remote"]["profile"], "online");
    assert_eq!(lines[0]["remote"]["model"], "-dash-model");
    assert_eq!(lines[0]["remote"]["key"], "ready");
    assert_eq!(lines[0]["remote"]["in_use"], false);
    assert_eq!(conns.load(Ordering::SeqCst), 0, "add must never connect");

    let cfg_after = fs::read_to_string(env.paths.config_file()).unwrap();
    assert!(cfg_after.contains("# keep top comment"));
    assert!(cfg_after.contains("hello = \"world\""));
    assert!(cfg_after.contains("# keep retrieval untouched"));
    assert_eq!(
        config::active_profile_name(&cfg_after).as_deref(),
        Some("local")
    );
    assert_eq!(
        fs::read_to_string(env.paths.secrets_dir().join("online")).unwrap(),
        secret_val
    );
    assert_eq!(
        fs::symlink_metadata(env.paths.secrets_dir().join("online"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );

    // 2. Rejections leave config and secrets untouched.
    let rejection_cases: &[(&[&str], &[u8], &str)] = &[
        (
            &[
                "embedding",
                "add",
                MODEL_E5,
                "--base-url=https://api.example.com/v1",
                "--model=m",
                "--dimensions=512",
                "--min-similarity=0.5",
                "--json",
            ],
            b"",
            "name_reserved",
        ),
        (
            &[
                "embedding",
                "add",
                "online",
                "--base-url=https://api.example.com/v1",
                "--model=m",
                "--dimensions=512",
                "--min-similarity=0.5",
                "--json",
            ],
            b"",
            "profile_exists",
        ),
        (
            &[
                "embedding",
                "add",
                "local",
                "--base-url=https://api.example.com/v1",
                "--model=m",
                "--dimensions=512",
                "--min-similarity=0.5",
                "--replace",
                "--json",
            ],
            b"",
            "profile_in_use",
        ),
        (
            &[
                "embedding",
                "add",
                "online-empty-key",
                "--base-url=https://api.example.com/v1",
                "--model=m",
                "--dimensions=512",
                "--min-similarity=0.5",
                "--key-stdin",
                "--json",
            ],
            b"\n",
            "key_empty",
        ),
        (
            &[
                "embedding",
                "add",
                "online-bad-url",
                "--base-url=http://remote.example.com/v1",
                "--model=m",
                "--dimensions=512",
                "--min-similarity=0.5",
                "--key-stdin",
                "--json",
            ],
            b"should-not-be-written\n",
            "insecure_base_url",
        ),
        (
            &[
                "embedding",
                "add",
                "online-neg-dim",
                "--base-url=https://api.example.com/v1",
                "--model=m",
                "--dimensions=-10",
                "--min-similarity=0.5",
                "--json",
            ],
            b"",
            "invalid_dimensions",
        ),
    ];
    for (args, stdin_data, expected_code) in rejection_cases {
        let out = env.run_with_stdin(args, stdin_data);
        assert!(
            !out.status.success(),
            "expected failure for {expected_code}"
        );
        let lines = parse_json_lines(&out);
        assert_eq!(lines[0]["type"], "error");
        assert_eq!(lines[0]["code"], *expected_code);
    }
    assert_eq!(
        fs::read_to_string(env.paths.config_file()).unwrap(),
        cfg_after
    );
    assert!(!env.paths.secrets_dir().join("online-bad-url").exists());

    // 3. `--replace` preserves custom extra keys & comments and rejects `profile_not_remote` / `key_in_use`.
    let with_extras = format!(
        "{cfg_after}# keep extra note\nmax_tokens = 2048\nquery_prefix = \"q: \"\n\n[embedding.other_sharing]\nkind = \"openai-compatible\"\nbase_url = \"https://other.example.com/v1\"\nmodel = \"m\"\ndimensions = 512\nmin_similarity = 0.5\napi_key = \"file:online\"\n\n[embedding.idle_builtin]\nkind = \"builtin\"\nmodel = \"multilingual-e5-small\"\n"
    );
    fs::write(env.paths.config_file(), &with_extras).unwrap();

    // `profile_not_remote` on non-active builtin profile.
    let not_remote = env.run(&[
        "embedding",
        "add",
        "idle_builtin",
        "--base-url=https://api.example.com/v1",
        "--model=m",
        "--dimensions=512",
        "--min-similarity=0.5",
        "--replace",
        "--json",
    ]);
    assert!(!not_remote.status.success());
    assert_eq!(
        parse_json_lines(&not_remote)[0]["code"],
        "profile_not_remote"
    );

    // `key_in_use` when another profile references `file:online` and `--key-stdin` is passed
    // on the SAME origin (in-place overwrite is refused, §11.2, §17.2).
    let same_origin_v2 = format!("http://127.0.0.1:{}/v2", addr.port());
    let key_in_use = env.run_with_stdin(
        &[
            "embedding",
            "add",
            "online",
            &format!("--base-url={same_origin_v2}"),
            "--model=m2",
            "--dimensions=1024",
            "--min-similarity=0.6",
            "--replace",
            "--key-stdin",
            "--json",
        ],
        b"must-not-overwrite-shared\n",
    );
    assert!(!key_in_use.status.success());
    assert_eq!(parse_json_lines(&key_in_use)[0]["code"], "key_in_use");
    assert_eq!(
        fs::read_to_string(env.paths.secrets_dir().join("online")).unwrap(),
        secret_val
    );

    // Replacing WITHOUT `--key-stdin` while changing origin (scheme/host/port) MUST be rejected
    // with `key_required` so the old secret is never silently sent to a new host (§17.2).
    let cfg_before_origin = fs::read_to_string(env.paths.config_file()).unwrap();
    let origin_changed = env.run(&[
        "embedding",
        "add",
        "online",
        "--base-url=https://api2.example.com/v1",
        "--model=m2",
        "--dimensions=1024",
        "--min-similarity=0.6",
        "--replace",
        "--json",
    ]);
    assert!(!origin_changed.status.success());
    assert_eq!(parse_json_lines(&origin_changed)[0]["code"], "key_required");
    assert_eq!(
        fs::read_to_string(env.paths.config_file()).unwrap(),
        cfg_before_origin
    );
    assert_eq!(
        fs::read_to_string(env.paths.secrets_dir().join("online")).unwrap(),
        secret_val
    );

    // Replacing WITHOUT `--key-stdin` on the SAME origin (only changing path, model, dimensions,
    // min_similarity) keeps `api_key = "file:online"`, `max_tokens`, `query_prefix`, and comments.
    let replaced_ok = env.run(&[
        "embedding",
        "add",
        "online",
        &format!("--base-url={same_origin_v2}"),
        "--model=m2",
        "--dimensions=1024",
        "--min-similarity=0.6",
        "--replace",
        "--json",
    ]);
    assert!(replaced_ok.status.success());
    let rep_json = &parse_json_lines(&replaced_ok)[0];
    assert_eq!(rep_json["ok"], true);
    assert_eq!(rep_json["remote"]["model"], "m2");
    assert_eq!(rep_json["remote"]["dimensions"], 1024);
    assert_eq!(rep_json["remote"]["key"], "ready");
    let cfg_replaced = fs::read_to_string(env.paths.config_file()).unwrap();
    assert!(cfg_replaced.contains("# keep extra note"));
    assert!(cfg_replaced.contains("max_tokens = 2048"));
    assert!(cfg_replaced.contains("query_prefix = \"q: \""));
    assert_eq!(
        config::active_profile_name(&cfg_replaced).as_deref(),
        Some("local")
    );

    // Replacing WITH `--key-stdin` on a CHANGED origin rotates to a fresh secret file (`online-2`),
    // keeping `file:online` untouched for `other_sharing` and surfacing `old_key_retained: true`.
    let rotated = env.run_with_stdin(
        &[
            "embedding",
            "add",
            "online",
            "--base-url=https://api2.example.com/v1",
            "--model=m3",
            "--dimensions=1024",
            "--min-similarity=0.6",
            "--replace",
            "--key-stdin",
            "--json",
        ],
        b"rotated-origin-secret\n",
    );
    assert!(rotated.status.success());
    let rot_json = &parse_json_lines(&rotated)[0];
    assert_eq!(rot_json["ok"], true);
    assert_eq!(rot_json["old_key_retained"], true);
    assert_eq!(
        fs::read_to_string(env.paths.secrets_dir().join("online")).unwrap(),
        secret_val
    );
    assert_eq!(
        fs::read_to_string(env.paths.secrets_dir().join("online-2")).unwrap(),
        "rotated-origin-secret"
    );

    stop.store(true, Ordering::Release);
    accept_thread.join().unwrap();
    assert_eq!(conns.load(Ordering::SeqCst), 0);
}

#[test]
fn download_json_reports_errors_and_exits_when_stdout_closes() {
    let env = CliEnv::new("sbj4");

    // Unknown model -> JSON error, empty stderr.
    let unknown = env.run(&["embedding", "download", "no-such-model", "--json"]);
    assert!(!unknown.status.success());
    assert_eq!(parse_json_lines(&unknown)[0]["code"], "unknown_model");

    // Busy lock -> initial progress line + error line, empty stderr.
    let model_dir = env.paths.models_dir().join(MODEL_E5);
    let src_dir = env.home.join("src");
    fs::create_dir_all(&model_dir).unwrap();
    fs::create_dir_all(&src_dir).unwrap();
    fs::set_permissions(env.paths.models_dir(), fs::Permissions::from_mode(0o700)).unwrap();
    fs::set_permissions(&model_dir, fs::Permissions::from_mode(0o700)).unwrap();
    let lock = fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(model_dir.join(".lock"))
        .unwrap();
    lock.try_lock().unwrap();

    let busy = env.run(&[
        "embedding",
        "download",
        MODEL_E5,
        "--from",
        src_dir.to_str().unwrap(),
        "--json",
    ]);
    assert!(!busy.status.success());
    let lines = parse_json_lines(&busy);
    assert_eq!(lines.len(), 2);
    assert_eq!(lines[0]["type"], "progress");
    assert_eq!(lines[1]["type"], "error");
    assert_eq!(lines[1]["code"], "model_busy");
    drop(lock);

    // Closing stdout after reading the initial progress line causes `silt` to exit promptly.
    // Populate `src_dir` with exact-size sparse files (0 disk blocks on APFS) so import streams
    // progress and stops on BrokenPipe without any network access.
    let e5 = catalog::find(MODEL_E5).unwrap();
    for file in e5.files {
        let f = File::create(src_dir.join(file.name)).unwrap();
        f.set_len(file.size).unwrap();
    }
    let mut child = Command::new(silt_bin())
        .args([
            "embedding",
            "download",
            MODEL_E5,
            "--from",
            src_dir.to_str().unwrap(),
            "--json",
        ])
        .env_clear()
        .env("HOME", &env.home)
        .env(SILTBED_HOME_ENV, env.paths.root())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let stdout = child.stdout.take().unwrap();
    let mut reader = BufReader::new(stdout);
    let mut first_line = String::new();
    reader.read_line(&mut first_line).unwrap();
    let parsed: Value = serde_json::from_str(first_line.trim()).unwrap();
    assert_eq!(parsed["type"], "progress");
    // Drop stdout reader to close the pipe!
    drop(reader);

    let deadline = Instant::now() + Duration::from_secs(5);
    let status = loop {
        if let Some(st) = child.try_wait().unwrap() {
            break st;
        }
        assert!(
            Instant::now() < deadline,
            "silt embedding download --json did not exit after stdout closed"
        );
        std::thread::sleep(Duration::from_millis(20));
    };
    assert!(!status.success());
    let mut stderr_buf = Vec::new();
    if let Some(mut se) = child.stderr.take() {
        let _ = std::io::Read::read_to_end(&mut se, &mut stderr_buf);
    }
    assert!(
        stderr_buf.is_empty(),
        "stderr must stay empty: {}",
        String::from_utf8_lossy(&stderr_buf)
    );

    // Killing `silt embedding download --json` mid-transfer releases `.lock` with the process
    // so a subsequent download/resume invocation is NOT blocked with `model_busy`.
    let mut killed = Command::new(silt_bin())
        .args([
            "embedding",
            "download",
            MODEL_E5,
            "--from",
            src_dir.to_str().unwrap(),
            "--json",
        ])
        .env_clear()
        .env("HOME", &env.home)
        .env(SILTBED_HOME_ENV, env.paths.root())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut k_reader = BufReader::new(killed.stdout.take().unwrap());
    let mut k_first = String::new();
    k_reader.read_line(&mut k_first).unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(k_first.trim()).unwrap()["type"],
        "progress"
    );
    killed.kill().unwrap();
    let _ = killed.wait().unwrap();
    drop(k_reader);

    // Immediately verify `.lock` is free and a resumed run proceeds past locking (no `model_busy`).
    let resumed = env.run(&[
        "embedding",
        "download",
        MODEL_E5,
        "--from",
        src_dir.to_str().unwrap(),
        "--json",
    ]);
    let resumed_lines = parse_json_lines(&resumed);
    assert!(
        resumed_lines.iter().any(|v| v["type"] == "progress"),
        "resumed download must emit progress: {resumed_lines:?}"
    );
    assert_ne!(
        resumed_lines.last().unwrap()["code"],
        "model_busy",
        "lock must have been released when killed process exited"
    );
}

#[test]
fn json_invalid_arguments_returns_json_error_without_stderr_and_respects_help_and_double_dash() {
    let env = CliEnv::new("sbj5");

    // Bad numeric value with `--json` -> exit 1, empty stderr, JSON `invalid_arguments`.
    let bad_num = env.run(&[
        "embedding",
        "add",
        "online",
        "--base-url=https://api.example.com/v1",
        "--model=m1",
        "--dimensions=not-a-number",
        "--min-similarity=0.5",
        "--json",
    ]);
    assert_eq!(bad_num.status.code(), Some(1));
    assert!(
        bad_num.stderr.is_empty(),
        "stderr must be empty on --json bad args, got: {}",
        String::from_utf8_lossy(&bad_num.stderr)
    );
    assert_eq!(parse_json_lines(&bad_num)[0]["code"], "invalid_arguments");

    // Missing required option with `--json` -> exit 1, empty stderr, JSON `invalid_arguments`.
    let missing_arg = env.run(&["embedding", "add", "online", "--json"]);
    assert_eq!(missing_arg.status.code(), Some(1));
    assert_eq!(missing_arg.stderr, b"");
    assert_eq!(
        parse_json_lines(&missing_arg)[0]["code"],
        "invalid_arguments"
    );

    // Unknown option with `--json` -> exit 1, empty stderr, JSON `invalid_arguments`.
    let unknown_flag = env.run(&["embedding", "list", "--json", "--unknown-flag"]);
    assert_eq!(unknown_flag.status.code(), Some(1));
    assert_eq!(unknown_flag.stderr, b"");
    assert_eq!(
        parse_json_lines(&unknown_flag)[0]["code"],
        "invalid_arguments"
    );

    // `--help` and `--version` still work normally (exit 0, not JSON error).
    let help = env.run(&["embedding", "list", "--json", "--help"]);
    assert!(help.status.success());
    let help_stdout = String::from_utf8_lossy(&help.stdout);
    assert!(
        help_stdout.contains("--json"),
        "expected clap help output: {help_stdout}"
    );
    let version = env.run(&["--version"]);
    assert!(version.status.success());

    // `--json` placed AFTER `--` is a positional value, NOT the `--json` option -> normal clap exit 2!
    let after_dd = env.run(&["embedding", "list", "--bogus", "--", "--json"]);
    assert_eq!(after_dd.status.code(), Some(2));
    assert_eq!(after_dd.stdout, b"");
    assert_ne!(after_dd.stderr, b"");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn non_json_use_and_off_against_older_protocol_daemon_report_outdated() {
    let env = CliEnv::new("sbj6");
    fs::create_dir_all(env.paths.run_dir()).unwrap();
    let sock = env.paths.validated_daemon_socket().unwrap();
    let listener = tokio::net::UnixListener::bind(&sock).unwrap();

    // Fake older-protocol daemon (`rpc_version = 0`).
    let router = Router::new().route(
        "/v1/hello",
        get(|| async {
            Json(HelloResponse {
                service: "siltbed-memoryd".into(),
                version: "0.0.1-old".into(),
                rpc_version: 0,
                store_schema_version: 1,
                sqlite_version: "3.51.3".into(),
                pid: std::process::id(),
            })
        }),
    );
    let (stop_tx, stop_rx) = oneshot::channel::<()>();
    let srv = tokio::spawn(async move {
        let _ = axum::serve(listener, router)
            .with_graceful_shutdown(async {
                let _ = stop_rx.await;
            })
            .await;
    });

    // Seed ready built-in model so `silt embedding use` can succeed.
    create_sized_placeholder_model(&env.paths.models_dir(), MODEL_E5);

    // 1. Non-`--json` `silt embedding off` against older-protocol daemon reports outdated on stderr
    //    and MUST NOT claim the daemon is not running (§11.2).
    let off_out = env.run(&["embedding", "off"]);
    assert!(off_out.status.success());
    let off_stdout = String::from_utf8_lossy(&off_out.stdout);
    let off_stderr = String::from_utf8_lossy(&off_out.stderr);
    assert_eq!(off_stdout, "已保存关闭配置（配置文件中未开启向量补算）。\n");
    assert!(
        !off_stdout.contains("未运行") && !off_stderr.contains("未运行"),
        "old-protocol daemon must not be reported as not running: stdout={off_stdout:?} stderr={off_stderr:?}"
    );
    assert!(
        off_stderr.contains("旧版"),
        "non-json off against old-protocol daemon must report outdated version on stderr, got: {off_stderr:?}"
    );

    // 2. Non-`--json` `silt embedding use` against older-protocol daemon reports outdated on stderr
    //    and MUST NOT claim the daemon is not running (§11.2).
    let use_out = env.run(&["embedding", "use", MODEL_E5]);
    assert!(use_out.status.success());
    let use_stdout = String::from_utf8_lossy(&use_out.stdout);
    let use_stderr = String::from_utf8_lossy(&use_out.stderr);
    assert_eq!(use_stdout, format!("已保存向量模型配置 {MODEL_E5}。\n"));
    assert!(
        !use_stdout.contains("未运行") && !use_stderr.contains("未运行"),
        "old-protocol daemon must not be reported as not running: stdout={use_stdout:?} stderr={use_stderr:?}"
    );
    assert!(
        use_stderr.contains("旧版"),
        "non-json use against old-protocol daemon must report outdated version on stderr, got: {use_stderr:?}"
    );

    // 3. Meanwhile `--json` `silt embedding off --json` STILL reports `daemon: "outdated"` without replacing!
    let off_json = env.run(&["embedding", "off", "--json"]);
    assert!(off_json.status.success());
    let parsed = parse_json_lines(&off_json);
    assert_eq!(parsed[0]["daemon"], "outdated");

    let _ = stop_tx.send(());
    let _ = srv.await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn use_json_verifies_expect_consent_revision_and_rechecks_config_before_write() {
    let env = CliEnv::new("sbj7");
    fs::create_dir_all(env.paths.run_dir()).unwrap();

    let cfg_v1 = "\
version = 1

[embedding.online]
kind = \"openai-compatible\"
base_url = \"https://api.example.com/v1\"
model = \"embed-v1\"
dimensions = 1536
min_similarity = 0.55
";
    fs::write(env.paths.config_file(), cfg_v1).unwrap();
    let list_out = env.run(&["embedding", "list", "--json"]);
    let spec_v1 = parse_json_lines(&list_out)[0]["remotes"][0]["spec_id"]
        .as_str()
        .unwrap()
        .to_string();

    // Mock daemon with consent revision = 7, plus an optional toggle that mutates `config.toml`
    // while `/v1/human/embedding_consent` is executing to test final-text re-verification (§17.1).
    let sock = env.paths.validated_daemon_socket().unwrap();
    let listener = tokio::net::UnixListener::bind(&sock).unwrap();
    let mutate_on_consent = Arc::new(AtomicBool::new(false));
    let m_flag = Arc::clone(&mutate_on_consent);
    let cfg_path = env.paths.config_file();
    let spec_for_srv = spec_v1.clone();

    let router = Router::new()
        .route(
            "/v1/hello",
            get(|| async {
                Json(HelloResponse {
                    service: "siltbed-memoryd".into(),
                    version: env!("CARGO_PKG_VERSION").into(),
                    rpc_version: RPC_VERSION,
                    store_schema_version: 5,
                    sqlite_version: "3.51.3".into(),
                    pid: std::process::id(),
                })
            }),
        )
        .route(
            "/v1/human/embedding_consent",
            post(move || {
                let mf = Arc::clone(&m_flag);
                let cp = cfg_path.clone();
                let sp = spec_for_srv.clone();
                async move {
                    if mf.load(Ordering::Acquire) {
                        let mutated = "\
version = 1

[embedding.online]
kind = \"openai-compatible\"
base_url = \"https://changed-mid-flight.example.com/v1\"
model = \"embed-v2\"
dimensions = 1536
min_similarity = 0.55
";
                        fs::write(&cp, mutated).unwrap();
                    }
                    Json(siltbed_core::api::human::HumanEmbeddingConsentResponse {
                        consent: Some(siltbed_core::api::human::EmbeddingConsent {
                            spec_id: sp,
                            endpoint: "https://api.example.com/v1".into(),
                            model: "embed-v1".into(),
                            allowed_projects: vec![siltbed_core::ids::ProjectId::from_raw("p1")],
                            include_events: false,
                            granted_at: 100,
                            revision: 7,
                        }),
                        revision: 7,
                        resolved_projects: Vec::new(),
                        stats: siltbed_core::api::human::EgressScopeStats::default(),
                    })
                }
            }),
        )
        .route(
            "/v1/human/embedding_reload",
            post(|| async {
                let mut st = siltbed_core::api::human::EmbeddingStatus::off();
                st.reload_applied = Some(true);
                Json(st)
            }),
        );
    let (stop_tx, stop_rx) = oneshot::channel::<()>();
    let srv = tokio::spawn(async move {
        let _ = axum::serve(listener, router)
            .with_graceful_shutdown(async {
                let _ = stop_rx.await;
            })
            .await;
    });

    // 1. Mismatched `--expect-consent-revision` -> `config_changed`, config untouched!
    let wrong_rev = env.run(&[
        "embedding",
        "use",
        "online",
        &format!("--expect-spec={spec_v1}"),
        "--expect-consent-revision=6",
        "--json",
    ]);
    assert!(!wrong_rev.status.success());
    assert_eq!(parse_json_lines(&wrong_rev)[0]["code"], "config_changed");
    assert_eq!(fs::read_to_string(env.paths.config_file()).unwrap(), cfg_v1);

    // 2. Config mutated DURING consent RPC before final write -> final-text re-check catches it
    //    and returns `config_changed` without writing `[retrieval] embedding = "online"`!
    mutate_on_consent.store(true, Ordering::Release);
    let mid_change = env.run(&[
        "embedding",
        "use",
        "online",
        &format!("--expect-spec={spec_v1}"),
        "--expect-consent-revision=7",
        "--json",
    ]);
    assert!(!mid_change.status.success());
    assert_eq!(parse_json_lines(&mid_change)[0]["code"], "config_changed");
    let cfg_after_mid = fs::read_to_string(env.paths.config_file()).unwrap();
    assert!(
        !cfg_after_mid.contains("[retrieval]"),
        "config must not be enabled when profile changed before write: {cfg_after_mid}"
    );

    // 3. Matching `--expect-spec` AND `--expect-consent-revision` with stable config succeeds!
    mutate_on_consent.store(false, Ordering::Release);
    fs::write(env.paths.config_file(), cfg_v1).unwrap();
    let ok_use = env.run(&[
        "embedding",
        "use",
        "online",
        &format!("--expect-spec={spec_v1}"),
        "--expect-consent-revision=7",
        "--json",
    ]);
    assert!(ok_use.status.success());
    assert_eq!(parse_json_lines(&ok_use)[0]["ok"], true);
    assert_eq!(parse_json_lines(&ok_use)[0]["daemon"], "reloaded");

    let _ = stop_tx.send(());
    let _ = srv.await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn r4_queued_use_respects_revocation_scope_change_and_timeout() {
    use std::sync::atomic::AtomicU8;

    let env = CliEnv::new("sbj8");
    fs::create_dir_all(env.paths.run_dir()).unwrap();

    let cfg_v1 = "\
version = 1

[embedding.online]
kind = \"openai-compatible\"
base_url = \"https://api.example.com/v1\"
model = \"embed-v1\"
dimensions = 1536
min_similarity = 0.55
";
    fs::write(env.paths.config_file(), cfg_v1).unwrap();
    let list_out = env.run(&["embedding", "list", "--json"]);
    let spec_v1 = parse_json_lines(&list_out)[0]["remotes"][0]["spec_id"]
        .as_str()
        .unwrap()
        .to_string();

    // Consent mode served by mock daemon:
    // 0 = active (rev 7, [p1])
    // 1 = revoked (rev 8, None)
    // 2 = scope changed (rev 8, [p1, p2], same spec_id)
    // 3 = stall past locked 2s recheck cap
    let sock = env.paths.validated_daemon_socket().unwrap();
    let listener = tokio::net::UnixListener::bind(&sock).unwrap();
    let mode = Arc::new(AtomicU8::new(0));
    let requested = Arc::new(AtomicBool::new(false));
    let call_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let mode_srv = Arc::clone(&mode);
    let req_srv = Arc::clone(&requested);
    let count_srv = Arc::clone(&call_count);
    let spec_srv = spec_v1.clone();

    let router = Router::new()
        .route(
            "/v1/hello",
            get(|| async {
                Json(HelloResponse {
                    service: "siltbed-memoryd".into(),
                    version: env!("CARGO_PKG_VERSION").into(),
                    rpc_version: RPC_VERSION,
                    store_schema_version: 5,
                    sqlite_version: "3.51.3".into(),
                    pid: std::process::id(),
                })
            }),
        )
        .route(
            "/v1/human/embedding_consent",
            post(move || {
                let m = Arc::clone(&mode_srv);
                let r = Arc::clone(&req_srv);
                let c = Arc::clone(&count_srv);
                let sp = spec_srv.clone();
                async move {
                    let n = c.fetch_add(1, Ordering::SeqCst);
                    r.store(true, Ordering::SeqCst);
                    let cur = m.load(Ordering::SeqCst);
                    if cur == 3 && n >= 1 {
                        tokio::time::sleep(Duration::from_secs(4)).await;
                    }
                    let (consent, revision) = match cur {
                        1 => (None, 8),
                        2 => (
                            Some(siltbed_core::api::human::EmbeddingConsent {
                                spec_id: sp,
                                endpoint: "https://api.example.com/v1".into(),
                                model: "embed-v1".into(),
                                allowed_projects: vec![
                                    siltbed_core::ids::ProjectId::from_raw("p1"),
                                    siltbed_core::ids::ProjectId::from_raw("p2"),
                                ],
                                include_events: false,
                                granted_at: 100,
                                revision: 8,
                            }),
                            8,
                        ),
                        _ => (
                            Some(siltbed_core::api::human::EmbeddingConsent {
                                spec_id: sp,
                                endpoint: "https://api.example.com/v1".into(),
                                model: "embed-v1".into(),
                                allowed_projects: vec![siltbed_core::ids::ProjectId::from_raw(
                                    "p1",
                                )],
                                include_events: false,
                                granted_at: 100,
                                revision: 7,
                            }),
                            7,
                        ),
                    };
                    Json(siltbed_core::api::human::HumanEmbeddingConsentResponse {
                        consent,
                        revision,
                        resolved_projects: Vec::new(),
                        stats: siltbed_core::api::human::EgressScopeStats::default(),
                    })
                }
            }),
        )
        .route(
            "/v1/human/embedding_reload",
            post(|| async {
                let mut st = siltbed_core::api::human::EmbeddingStatus::off();
                st.reload_applied = Some(true);
                Json(st)
            }),
        );
    let (stop_tx, stop_rx) = oneshot::channel::<()>();
    let srv = tokio::spawn(async move {
        let _ = axum::serve(listener, router)
            .with_graceful_shutdown(async {
                let _ = stop_rx.await;
            })
            .await;
    });

    // Helper: hold `config.lock` until the unlocked consent RPC arrives, switch mode, then release.
    let run_queued = |new_mode: u8, args: &[&str]| {
        mode.store(0, Ordering::SeqCst);
        requested.store(false, Ordering::SeqCst);
        call_count.store(0, Ordering::SeqCst);
        let held = fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(env.paths.root().join("config.lock"))
            .unwrap();
        held.try_lock().unwrap();
        let before = env.paths.config_file();
        let req_flag = Arc::clone(&requested);
        let mode_flag = Arc::clone(&mode);
        let transition = std::thread::spawn(move || {
            let start = std::time::Instant::now();
            while !req_flag.load(Ordering::SeqCst) {
                assert!(start.elapsed() < Duration::from_secs(4));
                std::thread::sleep(Duration::from_millis(5));
            }
            std::thread::sleep(Duration::from_millis(120));
            assert_eq!(fs::read_to_string(&before).unwrap(), cfg_v1);
            mode_flag.store(new_mode, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(30));
            drop(held);
        });
        let out = env.run(args);
        transition.join().unwrap();
        out
    };

    // 1. With `--expect-consent-revision=7`, revocation during lock wait -> `config_changed`.
    let spec_arg = format!("--expect-spec={spec_v1}");
    let out_rev = run_queued(
        1,
        &[
            "embedding",
            "use",
            "online",
            &spec_arg,
            "--expect-consent-revision=7",
            "--json",
        ],
    );
    assert!(!out_rev.status.success());
    let parsed_rev = parse_json_lines(&out_rev);
    assert_eq!(parsed_rev[0]["code"], "config_changed");
    assert_eq!(fs::read_to_string(env.paths.config_file()).unwrap(), cfg_v1);

    // 2. Without `--expect-consent-revision`, revocation during lock wait -> `consent_required`.
    let out_no_rev = run_queued(1, &["embedding", "use", "online", "--json"]);
    assert!(!out_no_rev.status.success());
    let parsed_no_rev = parse_json_lines(&out_no_rev);
    assert_eq!(parsed_no_rev[0]["code"], "consent_required");
    assert_eq!(fs::read_to_string(env.paths.config_file()).unwrap(), cfg_v1);

    // 3. Without `--expect-consent-revision`, consent content changed during lock wait -> `config_changed`.
    let out_scope = run_queued(2, &["embedding", "use", "online", "--json"]);
    assert!(!out_scope.status.success());
    let parsed_scope = parse_json_lines(&out_scope);
    assert_eq!(parsed_scope[0]["code"], "config_changed");
    assert_eq!(fs::read_to_string(env.paths.config_file()).unwrap(), cfg_v1);

    // 4. Locked consent recheck stalls past the 2-second cap -> fails promptly, config untouched.
    mode.store(3, Ordering::SeqCst);
    requested.store(false, Ordering::SeqCst);
    call_count.store(0, Ordering::SeqCst);
    let started = std::time::Instant::now();
    let out_timeout = env.run(&["embedding", "use", "online", "--json"]);
    let elapsed = started.elapsed();
    assert!(!out_timeout.status.success(), "{out_timeout:?}");
    let parsed_timeout = parse_json_lines(&out_timeout);
    assert_eq!(parsed_timeout[0]["code"], "daemon_error");
    assert!(
        elapsed < Duration::from_secs(4),
        "locked consent recheck should time out within ~2s, took {elapsed:?}"
    );
    assert_eq!(fs::read_to_string(env.paths.config_file()).unwrap(), cfg_v1);

    let _ = stop_tx.send(());
    let _ = srv.await;
}
