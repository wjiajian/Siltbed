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
