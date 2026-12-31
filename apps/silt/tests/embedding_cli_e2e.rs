#![cfg(unix)]
#![allow(clippy::too_many_lines)]

//! End-to-end CLI tests for `silt embedding`, `silt status`, and `silt doctor` (§4.5).
//!
//! Uses isolated short `/tmp` directories with cleared environments and never downloads or loads
//! real model weights.

use std::fs::{self, File};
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
use siltbed_core::api::agent::AgentRecallRequest;
use siltbed_core::api::human::{
    AccessPolicy, DaemonStatus, EmbeddingQueryState, EmbeddingState, EmbeddingStatus,
    MemoryImportSummary,
};
use siltbed_core::api::read::StoreStatus;
use siltbed_core::api::rpc::{ErrorBody, ErrorEnvelope, HelloResponse, RPC_VERSION};
use siltbed_core::api::search::{RecallOutcome, RecallResult};
use siltbed_core::model::MatchQuality;
use siltbed_core::paths::{SILTBED_HOME_ENV, SiltbedPaths};
use siltbed_embed::catalog;
use siltbed_human_api::HumanClient;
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
}

/// Create sparse placeholder files matching exact pinned sizes so `files::state` reports `Ready`
/// without allocating gigabytes of real disk blocks or touching the network.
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

fn mode_bits(path: &Path) -> u32 {
    fs::symlink_metadata(path).unwrap().permissions().mode() & 0o777
}

#[tokio::test]
async fn embedding_list_doctor_and_status_when_off() {
    let env = CliEnv::new("sbe1");

    let list = env.run(&["embedding", "list"]);
    assert!(list.status.success(), "list failed: {list:?}");
    let list_out = String::from_utf8_lossy(&list.stdout);
    assert!(list_out.contains(MODEL_E5));
    assert!(list_out.contains("qwen3-embedding-0.6b"));
    assert!(list_out.contains("未下载"));
    assert!(!env.paths.vectors_dir().exists());
    assert!(!env.paths.models_dir().exists());
    assert!(!env.paths.config_file().exists());

    // `doctor` succeeds when embeddings are unconfigured.
    let doc = env.run(&["doctor"]);
    assert!(doc.status.success(), "doctor failed: {doc:?}");
    let doc_out = String::from_utf8_lossy(&doc.stdout);
    assert!(doc_out.contains("embedding:"));
    assert!(doc_out.contains("未开启"));

    // Start a real daemon and verify `silt status` & `silt embedding status`.
    let mut daemon = Command::new(silt_bin())
        .arg("daemon")
        .env_clear()
        .env("HOME", &env.home)
        .env(SILTBED_HOME_ENV, env.paths.root())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn daemon");

    let client = HumanClient::new(env.paths.clone());
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if client.hello().await.is_ok() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let status = env.run(&["status"]);
    assert!(status.status.success(), "status failed: {status:?}");
    let status_out = String::from_utf8_lossy(&status.stdout);
    assert!(status_out.contains("embedding: 未开启"));

    let emb_status = env.run(&["embedding", "status"]);
    assert!(emb_status.status.success());
    let emb_out = String::from_utf8_lossy(&emb_status.stdout);
    assert!(emb_out.contains("未开启"));

    let _ = client.shutdown().await;
    let _ = daemon.wait();
}

#[test]
fn embedding_use_and_off_preserve_config_check_files_and_set_0600() {
    let env = CliEnv::new("sbe2");
    fs::create_dir_all(env.paths.root()).unwrap();

    let original = "\
# user comment must survive
version = 1

[custom]
answer = 42
";
    fs::write(env.paths.config_file(), original).unwrap();
    fs::set_permissions(env.paths.config_file(), fs::Permissions::from_mode(0o644)).unwrap();

    // Model files missing -> `use` refused, config untouched.
    let missing = env.run(&["embedding", "use", MODEL_E5]);
    assert!(!missing.status.success());
    assert_eq!(
        fs::read_to_string(env.paths.config_file()).unwrap(),
        original
    );

    // Provide full-size placeholder files -> `use` succeeds, preserves comments/keys, sets 0600,
    // and does NOT spawn a daemon.
    create_sized_placeholder_model(&env.paths.models_dir(), MODEL_E5);
    let enabled = env.run(&["embedding", "use", MODEL_E5]);
    assert!(enabled.status.success(), "use failed: {enabled:?}");
    let enabled_out = String::from_utf8_lossy(&enabled.stdout);
    assert!(enabled_out.contains("守护进程当前未运行"));
    assert!(!env.paths.daemon_socket().exists());

    let updated = fs::read_to_string(env.paths.config_file()).unwrap();
    assert!(updated.contains("# user comment must survive"));
    assert!(updated.contains("answer = 42"));
    assert!(updated.contains(MODEL_E5));
    assert_eq!(mode_bits(&env.paths.config_file()), 0o600);

    // `doctor` reports ok when configured model files are complete.
    let doc_ok = env.run(&["doctor"]);
    assert!(doc_ok.status.success(), "doctor failed: {doc_ok:?}");
    assert!(String::from_utf8_lossy(&doc_ok.stdout).contains("模型文件齐全"));

    // Turning off preserves unrelated keys and keeps 0600.
    let disabled = env.run(&["embedding", "off"]);
    assert!(disabled.status.success(), "off failed: {disabled:?}");
    let after_off = fs::read_to_string(env.paths.config_file()).unwrap();
    assert!(after_off.contains("# user comment must survive"));
    assert!(after_off.contains("answer = 42"));
    assert!(!after_off.contains("embedding = \"local\""));
    assert_eq!(mode_bits(&env.paths.config_file()), 0o600);

    // Unparseable config.toml -> rejected without modifying the file, and `doctor` fails.
    let broken = "not = [valid toml\n";
    fs::write(env.paths.config_file(), broken).unwrap();
    let bad_use = env.run(&["embedding", "use", MODEL_E5]);
    assert!(!bad_use.status.success());
    assert_eq!(fs::read_to_string(env.paths.config_file()).unwrap(), broken);
    let bad_off = env.run(&["embedding", "off"]);
    assert!(!bad_off.status.success());
    assert_eq!(fs::read_to_string(env.paths.config_file()).unwrap(), broken);

    let doc_bad = env.run(&["doctor"]);
    assert!(!doc_bad.status.success());
    assert!(String::from_utf8_lossy(&doc_bad.stdout).contains("ERROR"));
}

#[test]
fn embedding_refuses_symlink_config_file() {
    let env = CliEnv::new("sbe3");
    fs::create_dir_all(env.paths.root()).unwrap();
    create_sized_placeholder_model(&env.paths.models_dir(), MODEL_E5);

    let outside = env.home.join("outside.toml");
    let sentinel = "version = 1\n# outside file\n";
    fs::write(&outside, sentinel).unwrap();
    symlink(&outside, env.paths.config_file()).unwrap();

    let res_use = env.run(&["embedding", "use", MODEL_E5]);
    assert!(!res_use.status.success());
    assert_eq!(fs::read_to_string(&outside).unwrap(), sentinel);

    let res_off = env.run(&["embedding", "off"]);
    assert!(!res_off.status.success());
    assert_eq!(fs::read_to_string(&outside).unwrap(), sentinel);
}

#[tokio::test]
async fn embedding_commands_report_outdated_daemon_clearly() {
    let env = CliEnv::new("sbe4");
    fs::create_dir_all(env.paths.run_dir()).unwrap();
    create_sized_placeholder_model(&env.paths.models_dir(), MODEL_E5);

    // Bind a minimal mock old daemon that answers `/v1/hello` but returns 404 for embedding routes.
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
                    store_schema_version: 3,
                    sqlite_version: "3.51.3".into(),
                    pid: std::process::id(),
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

    // `silt embedding status` fails and tells the user to restart or update.
    let home = env.home.clone();
    let root = env.paths.root().to_path_buf();
    let status = tokio::task::spawn_blocking(move || {
        Command::new(silt_bin())
            .args(["embedding", "status"])
            .env_clear()
            .env("HOME", &home)
            .env(SILTBED_HOME_ENV, &root)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .expect("run silt embedding status")
    })
    .await
    .unwrap();
    assert!(!status.status.success());
    let status_err = String::from_utf8_lossy(&status.stderr);
    assert!(
        status_err.contains("重启") || status_err.contains("更新"),
        "expected restart/update guidance in stderr, got: {status_err}"
    );

    // `silt embedding use` writes config and explains that reload failed on the older daemon.
    let home = env.home.clone();
    let root = env.paths.root().to_path_buf();
    let use_out = tokio::task::spawn_blocking(move || {
        Command::new(silt_bin())
            .args(["embedding", "use", MODEL_E5])
            .env_clear()
            .env("HOME", &home)
            .env(SILTBED_HOME_ENV, &root)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .expect("run silt embedding use")
    })
    .await
    .unwrap();
    assert!(use_out.status.success());
    let cfg = fs::read_to_string(env.paths.config_file()).unwrap();
    assert!(cfg.contains(MODEL_E5));
    let use_err = String::from_utf8_lossy(&use_out.stderr);
    assert!(
        use_err.contains("配置已保存") && (use_err.contains("重启") || use_err.contains("更新")),
        "expected clear outdated-daemon reload guidance in stderr, got: {use_err}"
    );

    let _ = tx.send(());
    server.await.unwrap();
}

#[test]
fn embedding_import_reports_chinese_busy_message_when_lock_is_held() {
    let env = CliEnv::new("sbe5");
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

    let src_str = src_dir.to_str().unwrap();
    let res = env.run(&["embedding", "download", MODEL_E5, "--from", src_str]);
    assert!(!res.status.success());
    let stderr = String::from_utf8_lossy(&res.stderr);
    assert!(
        stderr.contains("另一个命令正在下载或导入这个模型"),
        "expected Chinese busy message in stderr, got: {stderr}"
    );
    drop(lock);
}

#[tokio::test]
async fn cli_shows_query_state_recall_fallback_notice_and_eval_semantic_report() {
    let env = CliEnv::new("sbe6");
    fs::create_dir_all(env.paths.run_dir()).unwrap();

    let query_state = Arc::new(std::sync::Mutex::new(Some(EmbeddingQueryState::Ready)));
    let recall_semantic = Arc::new(std::sync::Mutex::new(Some(false)));
    let warmup_calls = Arc::new(AtomicUsize::new(0));
    let fail_second_case = Arc::new(AtomicBool::new(true));

    let qs_emb = Arc::clone(&query_state);
    let qs_status = Arc::clone(&query_state);
    let sem_recall = Arc::clone(&recall_semantic);
    let wu_calls = Arc::clone(&warmup_calls);
    let fail_c2 = Arc::clone(&fail_second_case);

    let sock = env.paths.validated_daemon_socket().unwrap();
    let listener = tokio::net::UnixListener::bind(&sock).unwrap();
    let app = Router::new()
        .route(
            "/v1/hello",
            get(|| async {
                Json(HelloResponse {
                    service: "siltbed-memoryd".into(),
                    version: env!("CARGO_PKG_VERSION").into(),
                    rpc_version: RPC_VERSION,
                    store_schema_version: 3,
                    sqlite_version: "3.51.3".into(),
                    pid: std::process::id(),
                })
            }),
        )
        .route(
            "/v1/human/access",
            post(|| async { Json(AccessPolicy::default_full()) }),
        )
        .route(
            "/v1/human/embedding",
            post(move || {
                let qs = qs_emb.lock().unwrap().clone();
                async move {
                    Json(EmbeddingStatus {
                        state: EmbeddingState::Idle,
                        model: Some(MODEL_E5.into()),
                        dimensions: Some(384),
                        vectors_stored: 10,
                        entities_stored: 5,
                        pending_memories: 0,
                        pending_events: 0,
                        skipped_entities: 0,
                        file_bytes: 4096,
                        query_state: qs,
                        remote: None,
                        reload_applied: None,
                    })
                }
            }),
        )
        .route(
            "/v1/human/status",
            post(move || {
                let qs = qs_status.lock().unwrap().clone();
                async move {
                    Json(DaemonStatus {
                        version: env!("CARGO_PKG_VERSION").into(),
                        rpc_version: RPC_VERSION,
                        pid: std::process::id(),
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
                        index_ready: true,
                        index_applied_seq: Some(0),
                        index_lag: Some(0),
                        writes_halted_reason: None,
                        source_errors: vec![],
                        projects: vec![],
                        memory_imports: MemoryImportSummary::default(),
                        access_policy: Some(AccessPolicy::default_full()),
                        embedding: Some(EmbeddingStatus {
                            state: EmbeddingState::Idle,
                            model: Some(MODEL_E5.into()),
                            dimensions: Some(384),
                            vectors_stored: 10,
                            entities_stored: 5,
                            pending_memories: 0,
                            pending_events: 0,
                            skipped_entities: 0,
                            file_bytes: 4096,
                            query_state: qs,
                            remote: None,
                            reload_applied: None,
                        }),
                    })
                }
            }),
        )
        .route(
            "/v1/human/recall",
            post(move || {
                let sem = *sem_recall.lock().unwrap();
                async move {
                    Json(RecallOutcome::Ok(RecallResult {
                        hits: vec![],
                        match_quality: Some(MatchQuality::None),
                        next_cursor: None,
                        index_lag: 0,
                        project_id: None,
                        semantic: sem,
                    }))
                }
            }),
        )
        .route(
            "/v1/human/agent_recall",
            post(move |Json(req): Json<AgentRecallRequest>| {
                let wu = Arc::clone(&wu_calls);
                let fc2 = Arc::clone(&fail_c2);
                async move {
                    let sem = if req.queries.first().is_some_and(|q| q == "siltbed warmup") {
                        // First probe returns false (cold load), second probe returns true!
                        let n = wu.fetch_add(1, Ordering::SeqCst);
                        Some(n >= 1)
                    } else if fc2.load(Ordering::SeqCst)
                        && req.queries.first().is_some_and(|q| q == "case_two_query")
                    {
                        Some(false)
                    } else {
                        Some(true)
                    };
                    Json(RecallOutcome::Ok(RecallResult {
                        hits: vec![],
                        match_quality: Some(MatchQuality::None),
                        next_cursor: None,
                        index_lag: 0,
                        project_id: None,
                        semantic: sem,
                    }))
                }
            }),
        );

    let (tx, rx) = oneshot::channel::<()>();
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app)
            .with_graceful_shutdown(async move {
                let _ = rx.await;
            })
            .await;
    });

    let run_silt = |args: Vec<String>| {
        let home = env.home.clone();
        let root = env.paths.root().to_path_buf();
        tokio::task::spawn_blocking(move || {
            Command::new(silt_bin())
                .args(&args)
                .env_clear()
                .env("HOME", &home)
                .env(SILTBED_HOME_ENV, &root)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .output()
                .expect("run silt")
        })
    };

    // 1. Ready state: `embedding status` shows 可用; `status` & `doctor` do NOT mention query problem.
    let emb_ready = run_silt(vec!["embedding".into(), "status".into()])
        .await
        .unwrap();
    assert!(emb_ready.status.success());
    let emb_ready_out = String::from_utf8_lossy(&emb_ready.stdout);
    assert!(
        emb_ready_out.contains("查询：") && emb_ready_out.contains("可用"),
        "{emb_ready_out}"
    );

    let st_ready = run_silt(vec!["status".into()]).await.unwrap();
    assert!(st_ready.status.success());
    let st_ready_out = String::from_utf8_lossy(&st_ready.stdout);
    assert!(!st_ready_out.contains("查询已暂停"), "{st_ready_out}");

    let doc_ready = run_silt(vec!["doctor".into()]).await.unwrap();
    assert!(doc_ready.status.success());
    let doc_ready_out = String::from_utf8_lossy(&doc_ready.stdout);
    assert!(!doc_ready_out.contains("WARN"), "{doc_ready_out}");

    // 2. Paused query state: shown in `embedding status`, `status`, and `doctor`.
    *query_state.lock().unwrap() = Some(EmbeddingQueryState::Paused {
        reason: "runtime_error".into(),
        retry_at_ms: Some(1_700_000_000_000),
    });
    let emb_paused = run_silt(vec!["embedding".into(), "status".into()])
        .await
        .unwrap();
    let emb_paused_out = String::from_utf8_lossy(&emb_paused.stdout);
    assert!(
        emb_paused_out.contains("已暂停") && emb_paused_out.contains("runtime_error"),
        "{emb_paused_out}"
    );

    let st_paused = run_silt(vec!["status".into()]).await.unwrap();
    let st_paused_out = String::from_utf8_lossy(&st_paused.stdout);
    assert!(
        st_paused_out.contains("查询已暂停") && st_paused_out.contains("runtime_error"),
        "{st_paused_out}"
    );

    let doc_paused = run_silt(vec!["doctor".into()]).await.unwrap();
    let doc_paused_out = String::from_utf8_lossy(&doc_paused.stdout);
    assert!(
        doc_paused_out.contains("WARN") && doc_paused_out.contains("查询已暂停"),
        "{doc_paused_out}"
    );

    // 3. `silt recall` prints one-line fallback notice on stderr when `semantic = false`, silent when `true`.
    let rec_fb = run_silt(vec!["recall".into(), "wal".into()]).await.unwrap();
    assert!(rec_fb.status.success());
    let rec_fb_err = String::from_utf8_lossy(&rec_fb.stderr);
    assert!(rec_fb_err.contains("仅使用了关键词检索"), "{rec_fb_err}");

    *recall_semantic.lock().unwrap() = Some(true);
    let rec_sem = run_silt(vec!["recall".into(), "wal".into()]).await.unwrap();
    assert!(rec_sem.status.success());
    let rec_sem_err = String::from_utf8_lossy(&rec_sem.stderr);
    assert!(!rec_sem_err.contains("仅使用了关键词检索"), "{rec_sem_err}");

    // 4. `silt eval run`: warms up until `semantic=true`, records model + semantic_cases, warns on mismatch.
    *query_state.lock().unwrap() = Some(EmbeddingQueryState::Ready);
    let cases_path = env.home.join("cases.jsonl");
    let out_path = env.home.join("report.json");
    let cases_jsonl = concat!(
        "{\"id\":\"c1\",\"split\":\"tune\",\"category\":\"no_answer\",\"queries\":[\"case_one_query\"],\"layer\":\"refined\"}\n",
        "{\"id\":\"c2\",\"split\":\"tune\",\"category\":\"no_answer\",\"queries\":[\"case_two_query\"],\"layer\":\"refined\"}\n",
    );
    fs::write(&cases_path, cases_jsonl).unwrap();

    let eval_out = run_silt(vec![
        "eval".into(),
        "run".into(),
        "--cases".into(),
        cases_path.display().to_string(),
        "--out".into(),
        out_path.display().to_string(),
    ])
    .await
    .unwrap();
    assert!(eval_out.status.success(), "eval failed: {eval_out:?}");
    assert!(
        warmup_calls.load(Ordering::SeqCst) >= 2,
        "eval must poll warmup probe until semantic=true"
    );
    let eval_stdout = String::from_utf8_lossy(&eval_out.stdout);
    let eval_stderr = String::from_utf8_lossy(&eval_out.stderr);
    assert!(
        eval_stdout.contains("embedding: model=multilingual-e5-small semantic_merged=1/2"),
        "{eval_stdout}"
    );
    assert!(eval_stdout.contains("WARNING:"), "{eval_stdout}");
    assert!(eval_stderr.contains("WARNING:"), "{eval_stderr}");

    let report_json: serde_json::Value =
        serde_json::from_slice(&fs::read(&out_path).unwrap()).unwrap();
    assert_eq!(report_json["meta"]["embedding_model"], MODEL_E5);
    assert_eq!(report_json["meta"]["semantic_cases"], 1);

    let _ = tx.send(());
    server.await.unwrap();
}

#[tokio::test]
async fn remote_embedding_cli_keys_list_test_use_allow_revoke_status_and_doctor() {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::Mutex;
    use tokio::net::UnixListener;

    let env = CliEnv::new("sbclirem");
    let demo_key = ["sk-", "demo-key-", "clie2etest1234567890"].concat();

    // 1. `silt embedding key set` via piped stdin writes a 0600 file and never echoes the key.
    let mut child = Command::new(silt_bin())
        .args(["embedding", "key", "set", "my-api"])
        .env_clear()
        .env(SILTBED_HOME_ENV, env.paths.root())
        .env("HOME", &env.home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(format!("{demo_key}\n").as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "{out:?}");
    let key_stdout = String::from_utf8_lossy(&out.stdout);
    let key_stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!key_stdout.contains(&demo_key));
    assert!(!key_stderr.contains(&demo_key));

    let key_path = env.paths.secret_file("my-api");
    assert_eq!(mode_bits(&key_path), 0o600);

    // 2. Start a local 127.0.0.1 fake embeddings server for `silt embedding test`.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    listener.set_nonblocking(true).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_c = Arc::clone(&stop);
    let fake_srv = std::thread::spawn(move || {
        while !stop_c.load(Ordering::Acquire) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    if stop_c.load(Ordering::Acquire) {
                        break;
                    }
                    let _ = stream.set_nonblocking(false);
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                    let mut buf = Vec::new();
                    let mut tmp = [0u8; 4096];
                    let mut header_end = None;
                    let mut content_len = None;
                    loop {
                        match stream.read(&mut tmp) {
                            Ok(0) | Err(_) => break,
                            Ok(n) => {
                                buf.extend_from_slice(&tmp[..n]);
                                if header_end.is_none()
                                    && let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n")
                                {
                                    header_end = Some(pos + 4);
                                    for line in String::from_utf8_lossy(&buf[..pos]).lines() {
                                        if let Some((k, v)) = line.split_once(':')
                                            && k.eq_ignore_ascii_case("content-length")
                                        {
                                            content_len = v.trim().parse::<usize>().ok();
                                        }
                                    }
                                }
                                if let Some(h) = header_end
                                    && buf.len() >= h + content_len.unwrap_or(0)
                                {
                                    break;
                                }
                            }
                        }
                    }
                    let body_slice = header_end.map_or(&[][..], |h| &buf[h..]);
                    let inputs: Vec<String> =
                        serde_json::from_slice::<serde_json::Value>(body_slice)
                            .ok()
                            .and_then(|v| v.get("input")?.as_array().cloned())
                            .map(|a| {
                                a.into_iter()
                                    .filter_map(|x| x.as_str().map(str::to_owned))
                                    .collect()
                            })
                            .unwrap_or_default();
                    let data: Vec<serde_json::Value> = inputs
                        .iter()
                        .enumerate()
                        .map(|(i, s)| {
                            let vec = if s.to_ascii_lowercase().contains("wal")
                                || s.to_ascii_lowercase().contains("sqlite")
                            {
                                [1.0, 0.0, 0.0, 0.0]
                            } else {
                                [0.0, 1.0, 0.0, 0.0]
                            };
                            serde_json::json!({ "index": i, "embedding": vec })
                        })
                        .collect();
                    let resp_body = serde_json::json!({ "data": data }).to_string();
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                        resp_body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes());
                }
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    });

    // Write config.toml with an online profile (initially inactive).
    let cfg_text = format!(
        "# preserve comment\nversion = 1\n\n[embedding.my-api]\nkind = \"openai-compatible\"\nbase_url = \"http://{addr}/v1\"\nmodel = \"demo-embed\"\ndimensions = 4\nmin_similarity = 0.5\napi_key = \"file:my-api\"\n"
    );
    fs::write(env.paths.config_file(), &cfg_text).unwrap();

    // 3. `silt embedding list` includes online profile.
    let list_out = env.run(&["embedding", "list"]);
    assert!(list_out.status.success());
    let list_str = String::from_utf8_lossy(&list_out.stdout);
    assert!(
        list_str.contains("my-api") && list_str.contains("127.0.0.1"),
        "{list_str}"
    );

    // 4. `silt embedding test my-api` announces host and succeeds without consent.
    let test_out = env.run(&["embedding", "test", "my-api"]);
    assert!(test_out.status.success(), "{test_out:?}");
    let test_str = String::from_utf8_lossy(&test_out.stdout);
    assert!(
        test_str.contains("127.0.0.1") && test_str.contains("测试通过"),
        "{test_str}"
    );
    assert!(!test_str.contains(&demo_key));

    // 5. `silt embedding allow` refuses without an interactive terminal.
    let allow_out = env.run(&["embedding", "allow", "my-api"]);
    assert!(!allow_out.status.success());
    let allow_err = String::from_utf8_lossy(&allow_out.stderr);
    assert!(
        allow_err.contains("interactive_terminal_required"),
        "{allow_err}"
    );

    // 6. Start a mock daemon to test `use`, `revoke`, `status`, and `doctor`.
    let spec_id = match siltbed_embed::config::parse_profile(&cfg_text, "my-api")
        .unwrap()
        .unwrap()
    {
        siltbed_embed::config::ConfiguredProfile::OpenAiCompatible(c) => c.spec().id(),
        _ => panic!("expected remote profile"),
    };
    let consented = Arc::new(Mutex::new(false));
    let c_get = Arc::clone(&consented);
    let c_rev = Arc::clone(&consented);
    let spec_for_get = spec_id.clone();
    let base_for_get = format!("http://{addr}/v1");

    let run_dir = env.paths.run_dir();
    fs::create_dir_all(&run_dir).unwrap();
    let sock_path = env.paths.daemon_socket();
    let uds_listener = UnixListener::bind(&sock_path).unwrap();
    let app = Router::new()
        .route(
            "/v1/hello",
            get(|| async {
                Json(HelloResponse {
                    service: "siltbed-memoryd".into(),
                    version: env!("CARGO_PKG_VERSION").into(),
                    rpc_version: RPC_VERSION,
                    store_schema_version: 4,
                    sqlite_version: "3.55.0".into(),
                    pid: std::process::id(),
                })
            }),
        )
        .route(
            "/v1/human/embedding_consent",
            post(move || {
                let is_ok = *c_get.lock().unwrap();
                let sp = spec_for_get.clone();
                let ep = base_for_get.clone();
                async move {
                    Json(siltbed_core::api::human::HumanEmbeddingConsentResponse {
                        consent: is_ok.then(|| siltbed_core::api::human::EmbeddingConsent {
                            spec_id: sp,
                            endpoint: ep,
                            model: "demo-embed".into(),
                            include_events: false,
                            revision: 1,
                            granted_at: 1_000,
                            allowed_projects: vec![],
                        }),
                        revision: i64::from(is_ok),
                        resolved_projects: vec![],
                        stats: siltbed_core::api::human::EgressScopeStats::default(),
                    })
                }
            }),
        )
        .route(
            "/v1/human/embedding_consent_revoke",
            post(move || {
                *c_rev.lock().unwrap() = false;
                async move {
                    Json(siltbed_core::api::human::EmbeddingConsentState {
                        active: None,
                        revision: 2,
                    })
                }
            }),
        )
        .route(
            "/v1/human/embedding_reload",
            post(|| async {
                Json(EmbeddingStatus {
                    state: EmbeddingState::Idle,
                    model: Some("demo-embed".into()),
                    dimensions: Some(4),
                    vectors_stored: 0,
                    entities_stored: 0,
                    pending_memories: 0,
                    pending_events: 0,
                    skipped_entities: 0,
                    file_bytes: 0,
                    query_state: Some(EmbeddingQueryState::Ready),
                    remote: Some(siltbed_core::api::human::EmbeddingRemoteStatus {
                        host: "127.0.0.1".into(),
                        spec_id: Some("a".repeat(64)),
                        consented: true,
                        allowed_projects: 1,
                        include_events: false,
                        withheld_unapproved: 0,
                        withheld_secret: 0,
                        requests_sent: 0,
                        chars_sent: 0,
                    }),
                    reload_applied: Some(true),
                })
            }),
        )
        .route(
            "/v1/human/embedding",
            post(|| async {
                Json(EmbeddingStatus {
                    state: EmbeddingState::Idle,
                    model: Some("demo-embed".into()),
                    dimensions: Some(4),
                    vectors_stored: 0,
                    entities_stored: 0,
                    pending_memories: 0,
                    pending_events: 0,
                    skipped_entities: 0,
                    file_bytes: 0,
                    query_state: Some(EmbeddingQueryState::Ready),
                    remote: Some(siltbed_core::api::human::EmbeddingRemoteStatus {
                        host: "127.0.0.1".into(),
                        spec_id: Some("a".repeat(64)),
                        consented: true,
                        allowed_projects: 1,
                        include_events: false,
                        withheld_unapproved: 0,
                        withheld_secret: 0,
                        requests_sent: 0,
                        chars_sent: 0,
                    }),
                    reload_applied: None,
                })
            }),
        )
        .route(
            "/v1/human/status",
            post(|| async {
                Json(DaemonStatus {
                    version: env!("CARGO_PKG_VERSION").into(),
                    rpc_version: RPC_VERSION,
                    pid: std::process::id(),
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
                    index_ready: true,
                    index_applied_seq: Some(0),
                    index_lag: Some(0),
                    writes_halted_reason: None,
                    source_errors: vec![],
                    projects: vec![],
                    memory_imports: MemoryImportSummary::default(),
                    access_policy: Some(AccessPolicy::default_full()),
                    embedding: Some(EmbeddingStatus {
                        state: EmbeddingState::Idle,
                        model: Some("demo-embed".into()),
                        dimensions: Some(4),
                        vectors_stored: 0,
                        entities_stored: 0,
                        pending_memories: 0,
                        pending_events: 0,
                        skipped_entities: 0,
                        file_bytes: 0,
                        query_state: Some(EmbeddingQueryState::Ready),
                        remote: Some(siltbed_core::api::human::EmbeddingRemoteStatus {
                            host: "127.0.0.1".into(),
                            spec_id: Some("a".repeat(64)),
                            consented: true,
                            allowed_projects: 1,
                            include_events: false,
                            withheld_unapproved: 0,
                            withheld_secret: 0,
                            requests_sent: 0,
                            chars_sent: 0,
                        }),
                        reload_applied: None,
                    }),
                })
            }),
        );

    let (tx, rx) = oneshot::channel::<()>();
    let srv_task = tokio::spawn(async move {
        let _ = axum::serve(uds_listener, app)
            .with_graceful_shutdown(async {
                let _ = rx.await;
            })
            .await;
    });

    let sb_root = env.paths.root().to_path_buf();
    let h_dir = env.home.clone();
    let run_silt = move |args: Vec<String>| {
        let sb = sb_root.clone();
        let h = h_dir.clone();
        tokio::task::spawn_blocking(move || {
            Command::new(silt_bin())
                .args(&args)
                .env_clear()
                .env(SILTBED_HOME_ENV, &sb)
                .env("HOME", &h)
                .stdin(Stdio::null())
                .output()
                .expect("run silt")
        })
    };

    // 6a. `silt embedding use my-api` MUST refuse before consent is granted.
    let use_denied = run_silt(vec!["embedding".into(), "use".into(), "my-api".into()])
        .await
        .unwrap();
    assert!(!use_denied.status.success());
    let use_denied_err = String::from_utf8_lossy(&use_denied.stderr);
    assert!(use_denied_err.contains("allow"), "{use_denied_err}");

    // 6b. Grant consent -> `silt embedding use my-api` succeeds and preserves comments!
    *consented.lock().unwrap() = true;
    let use_ok = run_silt(vec!["embedding".into(), "use".into(), "my-api".into()])
        .await
        .unwrap();
    assert!(use_ok.status.success(), "{use_ok:?}");
    let updated_cfg = fs::read_to_string(env.paths.config_file()).unwrap();
    assert!(updated_cfg.contains("# preserve comment"));
    assert!(updated_cfg.contains("embedding = \"my-api\""));

    // 6c. `silt status` and `silt doctor` explicitly mention `"内容会发到 127.0.0.1"` and never leak the key!
    let status_out = run_silt(vec!["status".into()]).await.unwrap();
    assert!(status_out.status.success());
    let status_str = String::from_utf8_lossy(&status_out.stdout);
    assert!(status_str.contains("内容会发到 127.0.0.1"), "{status_str}");
    assert!(!status_str.contains(&demo_key));
    assert!(
        !status_str.contains(&"a".repeat(64)),
        "non-JSON silt status text must not print spec_id: {status_str}"
    );

    let doctor_out = run_silt(vec!["doctor".into()]).await.unwrap();
    let doctor_str = String::from_utf8_lossy(&doctor_out.stdout);
    assert!(doctor_str.contains("内容会发到 127.0.0.1"), "{doctor_str}");
    assert!(!doctor_str.contains(&demo_key));
    assert!(
        !doctor_str.contains(&"a".repeat(64)),
        "non-JSON silt doctor text must not print spec_id: {doctor_str}"
    );

    // 6d. `silt embedding revoke` works without a terminal!
    let rev_out = run_silt(vec!["embedding".into(), "revoke".into()])
        .await
        .unwrap();
    assert!(rev_out.status.success(), "{rev_out:?}");
    assert!(!*consented.lock().unwrap());

    // 7. `silt embedding key rm my-api` deletes the file.
    let rm_out = run_silt(vec![
        "embedding".into(),
        "key".into(),
        "rm".into(),
        "my-api".into(),
    ])
    .await
    .unwrap();
    assert!(rm_out.status.success());
    assert!(!key_path.exists());

    let _ = tx.send(());
    srv_task.await.unwrap();
    stop.store(true, Ordering::Release);
    let _ = std::net::TcpStream::connect(addr);
    fake_srv.join().unwrap();
}

#[test]
fn cli_secret_in_prefix_reports_chinese_message_without_leaking_secret() {
    let env = CliEnv::new("sbe7px");
    fs::create_dir_all(env.paths.root()).unwrap();
    let fabricated = ["sk-", "demo-key-", "Z9x8C7v6B5n4M3q2W1e0R9t8Y7u6"].concat();
    let cfg = format!(
        "version = 1\n[retrieval]\nembedding = \"r\"\n[embedding.r]\nkind = \"openai-compatible\"\nbase_url = \"https://api.example.com/v1\"\nmodel = \"m\"\ndimensions = 8\nmin_similarity = 0.5\nquery_prefix = \"prefix {fabricated} \"\n"
    );
    fs::write(env.paths.config_file(), &cfg).unwrap();

    let list = env.run(&["embedding", "list"]);
    assert!(list.status.success());
    let list_err = String::from_utf8_lossy(&list.stderr);
    assert!(
        list_err.contains("query_prefix 或 document_prefix 包含疑似密钥"),
        "expected Chinese secret_in_prefix message in stderr: {list_err}"
    );
    assert!(!list_err.contains(&fabricated));

    let doc = env.run(&["doctor"]);
    assert!(!doc.status.success());
    let doc_out = String::from_utf8_lossy(&doc.stdout);
    assert!(
        doc_out.contains("query_prefix 或 document_prefix 包含疑似密钥"),
        "expected Chinese secret_in_prefix message in doctor stdout: {doc_out}"
    );
    assert!(!doc_out.contains(&fabricated));
}

#[tokio::test]
async fn cli_silt_recall_and_mcp_recall_enforce_real_caller_cwd_for_remote_egress() {
    use siltbed_core::api::human::HumanEmbeddingConsentSetRequest;
    use siltbed_core::model::{Category, Lifecycle, Scope, Stance};
    use siltbed_core::trust::WriteActor;
    use siltbed_daemon::{BoundDaemon, DaemonConfig};
    use siltbed_embed::config::{self, EmbeddingChoice};
    use siltbed_store::{EnsureProjectOutcome, ProjectIdentity, RememberRequest, TruthStore};
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;

    let env = CliEnv::new("sbe12m");
    let dir_a = env.home.join("proj-a");
    let dir_b = env.home.join("proj-b");
    fs::create_dir_all(&dir_a).unwrap();
    fs::create_dir_all(&dir_b).unwrap();
    let dir_a = fs::canonicalize(&dir_a).unwrap();
    let dir_b = fs::canonicalize(&dir_b).unwrap();

    // Start local 127.0.0.1 fake embeddings server counting every TCP connection.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    listener.set_nonblocking(true).unwrap();
    let conns = Arc::new(AtomicUsize::new(0));
    let stop = Arc::new(AtomicBool::new(false));
    let conns_c = Arc::clone(&conns);
    let stop_c = Arc::clone(&stop);
    let srv_handle = std::thread::spawn(move || {
        while !stop_c.load(Ordering::Acquire) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    if stop_c.load(Ordering::Acquire) {
                        break;
                    }
                    conns_c.fetch_add(1, Ordering::SeqCst);
                    let _ = stream.set_nonblocking(false);
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                    let mut buf = Vec::new();
                    let mut tmp = [0u8; 4096];
                    let mut hend = None;
                    let mut cl = None;
                    loop {
                        match stream.read(&mut tmp) {
                            Ok(0) | Err(_) => break,
                            Ok(n) => {
                                buf.extend_from_slice(&tmp[..n]);
                                if hend.is_none()
                                    && let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n")
                                {
                                    hend = Some(pos + 4);
                                    for line in String::from_utf8_lossy(&buf[..pos]).lines() {
                                        if let Some((k, v)) = line.split_once(':')
                                            && k.eq_ignore_ascii_case("content-length")
                                        {
                                            cl = v.trim().parse::<usize>().ok();
                                        }
                                    }
                                }
                                if let Some(h) = hend
                                    && buf.len() >= h + cl.unwrap_or(0)
                                {
                                    break;
                                }
                            }
                        }
                    }
                    let body = hend.map_or(&[][..], |h| &buf[h..]);
                    let n_inputs = serde_json::from_slice::<serde_json::Value>(body)
                        .ok()
                        .and_then(|v| v.get("input")?.as_array().map(Vec::len))
                        .unwrap_or(1);
                    let data: Vec<serde_json::Value> = (0..n_inputs)
                        .map(|i| serde_json::json!({"index": i, "embedding": [1.0, 0.0, 0.0, 0.0]}))
                        .collect();
                    let resp_body = serde_json::json!({"data": data}).to_string();
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                        resp_body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes());
                }
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    });

    // Seed projects A (allowed) and B (unapproved) + a memory in A.
    let base_url = format!("http://{addr}/v1");
    let cfg_text = format!(
        "version = 1\n[retrieval]\nembedding = \"r\"\n[embedding.r]\nkind = \"openai-compatible\"\nbase_url = \"{base_url}\"\nmodel = \"m-cli\"\ndimensions = 4\nmin_similarity = 0.5\n"
    );
    fs::create_dir_all(env.paths.root()).unwrap();
    fs::write(env.paths.config_file(), &cfg_text).unwrap();
    fs::set_permissions(env.paths.config_file(), fs::Permissions::from_mode(0o600)).unwrap();
    let spec_id = match config::parse(&cfg_text) {
        EmbeddingChoice::OpenAiCompatible(c) => c.spec().id(),
        other => panic!("unexpected: {other:?}"),
    };

    let p_a = {
        let mut truth = TruthStore::open_or_init_at(&env.paths, 1_000).unwrap();
        let EnsureProjectOutcome::Resolved(ra) = truth
            .ensure_project(
                &ProjectIdentity {
                    cwd: Some(dir_a.display().to_string()),
                    ..ProjectIdentity::default()
                },
                1_000,
            )
            .unwrap()
        else {
            panic!("proj a");
        };
        let EnsureProjectOutcome::Resolved(_rb) = truth
            .ensure_project(
                &ProjectIdentity {
                    cwd: Some(dir_b.display().to_string()),
                    ..ProjectIdentity::default()
                },
                1_000,
            )
            .unwrap()
        else {
            panic!("proj b");
        };
        let _ = truth
            .remember(
                &RememberRequest {
                    actor: WriteActor::Human,
                    scope: Scope::Project,
                    project_id: Some(ra.project_id.clone()),
                    origin_project_id: Some(ra.project_id.clone()),
                    lifecycle: Lifecycle::Durable,
                    topic_key: None,
                    memory_id: None,
                    expected_version: None,
                    supersedes_memory_id: None,
                    supersede_decision: None,
                    category: Category::Fact,
                    stance: Stance::Affirmed,
                    title: "Alpha WAL".into(),
                    body: "ALPHA_CLI_MCP_MARKER sqlite wal".into(),
                    reason: "test".into(),
                    quote: None,
                    unverified_quote: None,
                    refs: vec![],
                    provider: Some("cli".into()),
                    native_session_id: None,
                    git_branch: None,
                    confidence: 1.0,
                    valid_from: None,
                    valid_to: None,
                    expires_at: None,
                    idempotency_key: None,
                    allow_global_policy_override: false,
                },
                2_000,
            )
            .unwrap();
        ra.project_id
    };

    // Start real daemon and grant consent for project A.
    let dcfg = DaemonConfig::new(env.paths.clone())
        .with_vector_min_pending(1)
        .with_vector_max_wait(Duration::from_millis(20))
        .with_vector_remote_rest(Duration::from_millis(5));
    let bound = BoundDaemon::bind_with_config(dcfg).unwrap();
    let (stop_d_tx, stop_d_rx) = oneshot::channel();
    let daemon_task = tokio::spawn(async move {
        let _ = bound
            .serve_until(async {
                let _ = stop_d_rx.await;
            })
            .await;
    });
    let human = HumanClient::new(env.paths.clone());
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if let Ok(st) = human.status().await
            && st.index_ready
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    human
        .embedding_consent_set(&HumanEmbeddingConsentSetRequest {
            spec_id,
            endpoint: base_url,
            model: "m-cli".into(),
            project_ids: vec![p_a.clone()],
            include_events: false,
            expected_revision: None,
        })
        .await
        .unwrap();
    let dl2 = Instant::now() + Duration::from_secs(5);
    while Instant::now() < dl2 {
        let st = human.embedding().await.unwrap();
        if st.state == EmbeddingState::Idle && st.entities_stored == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }

    // 1. CLI `silt recall` from allowed `dir_a` -> connects to remote server!
    let before_cli_a = conns.load(Ordering::SeqCst);
    let sb_root = env.paths.root().to_path_buf();
    let home_dir = env.home.clone();
    let allowed_cwd = dir_a.clone();
    let out_a = tokio::task::spawn_blocking(move || {
        Command::new(silt_bin())
            .args(["recall", "sqlite"])
            .current_dir(&allowed_cwd)
            .env_clear()
            .env(SILTBED_HOME_ENV, &sb_root)
            .env("HOME", &home_dir)
            .stdin(Stdio::null())
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    assert!(out_a.status.success(), "{out_a:?}");
    assert_eq!(conns.load(Ordering::SeqCst), before_cli_a + 1);
    assert!(!String::from_utf8_lossy(&out_a.stderr).contains("仅使用了关键词检索"));

    // 2. CLI `silt recall --project <p_a>` from denied `dir_b` -> ZERO new connections!
    let before_cli_b = conns.load(Ordering::SeqCst);
    let sb_root = env.paths.root().to_path_buf();
    let home_dir = env.home.clone();
    let denied_cwd = dir_b.clone();
    let pa_str = p_a.as_str().to_owned();
    let out_b = tokio::task::spawn_blocking(move || {
        Command::new(silt_bin())
            .args(["recall", "--project", &pa_str, "sqlite"])
            .current_dir(&denied_cwd)
            .env_clear()
            .env(SILTBED_HOME_ENV, &sb_root)
            .env("HOME", &home_dir)
            .stdin(Stdio::null())
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    assert!(out_b.status.success(), "{out_b:?}");
    assert_eq!(
        conns.load(Ordering::SeqCst),
        before_cli_b,
        "CLI recall from disallowed dir B with --project A must make zero TCP connections"
    );
    assert!(String::from_utf8_lossy(&out_b.stderr).contains("仅使用了关键词检索"));

    // Helper to invoke `silt mcp` stdio `recall` tool from a given working directory.
    let run_mcp_recall = |cwd: PathBuf, project_arg: Option<String>| {
        let sb_root = env.paths.root().to_path_buf();
        let home_dir = env.home.clone();
        tokio::task::spawn_blocking(move || {
            let mut child = Command::new(silt_bin())
                .arg("mcp")
                .current_dir(&cwd)
                .env_clear()
                .env(SILTBED_HOME_ENV, &sb_root)
                .env("HOME", &home_dir)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .unwrap();
            let mut stdin = child.stdin.take().unwrap();
            let mut reader = BufReader::new(child.stdout.take().unwrap());

            let init = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"test","version":"1.0"}}}"#;
            writeln!(stdin, "{init}").unwrap();
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();

            let initialized = r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#;
            writeln!(stdin, "{initialized}").unwrap();

            let mut args = serde_json::json!({ "queries": ["sqlite"] });
            if let Some(p) = project_arg {
                args["project"] = serde_json::Value::String(p);
            }
            let call = serde_json::json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/call",
                "params": { "name": "recall", "arguments": args }
            });
            writeln!(stdin, "{call}").unwrap();
            stdin.flush().unwrap();

            let mut resp_line = String::new();
            reader.read_line(&mut resp_line).unwrap();
            drop(stdin);
            let _ = child.wait();
            resp_line
        })
    };

    // 3. MCP `recall` from allowed `dir_a` -> connects to remote server!
    let before_mcp_a = conns.load(Ordering::SeqCst);
    let mcp_resp_a = run_mcp_recall(dir_a.clone(), None).await.unwrap();
    assert!(mcp_resp_a.contains("ALPHA_CLI_MCP_MARKER"), "{mcp_resp_a}");
    assert_eq!(conns.load(Ordering::SeqCst), before_mcp_a + 1);

    // 4. MCP `recall(project = "<abs path of dir_a>")` from denied `dir_b` -> ZERO new connections,
    //    while search scope still returns keyword hit from `dir_a`!
    let before_mcp_b = conns.load(Ordering::SeqCst);
    let mcp_resp_b = run_mcp_recall(dir_b, Some(dir_a.display().to_string()))
        .await
        .unwrap();
    assert!(mcp_resp_b.contains("ALPHA_CLI_MCP_MARKER"), "{mcp_resp_b}");
    assert_eq!(
        conns.load(Ordering::SeqCst),
        before_mcp_b,
        "MCP recall from disallowed dir B targeting dir A by absolute path must make zero TCP connections"
    );

    let _ = stop_d_tx.send(());
    let _ = daemon_task.await;
    stop.store(true, Ordering::Release);
    let _ = std::net::TcpStream::connect(addr);
    srv_handle.join().unwrap();
}
