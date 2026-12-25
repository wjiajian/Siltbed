#![cfg(unix)]
#![allow(clippy::too_many_lines)]

mod common;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::Value;
use siltbed_core::api::limits::MAX_RECALL_QUERIES;
use siltbed_core::api::memory::{RememberOutcome, RememberRequest};
use siltbed_core::ids::ProjectId;
use siltbed_core::ingest::{NormalizedEvent, SourceCursor};
use siltbed_core::model::{
    AuthorKind, Category, Lifecycle, OriginKind, Scope, Stance, TranscriptRole,
};
use siltbed_core::paths::{SILTBED_HOME_ENV, SiltbedPaths};
use siltbed_core::trust::WriteActor;
use siltbed_store::{
    EnsureProjectOutcome, IndexStore, IngestBatch, IngestOutcome, ProjectIdentity, SessionInput,
    TruthStore,
};

fn repo_example_cases_path() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../evals/example.jsonl")
        .canonicalize()
        .expect("evals/example.jsonl must exist")
}

struct IsolatedEvalEnv {
    env: common::TestEnv,
    workspace: PathBuf,
    alpha_dir: PathBuf,
    beta_dir: PathBuf,
    sensitive_strings: Vec<String>,
}

impl IsolatedEvalEnv {
    fn new(prefix: &str) -> Self {
        let env = common::TestEnv::new(prefix);
        let workspace = env.dir_path().join("w");
        let alpha_dir = workspace.join("proj-alpha");
        let beta_dir = workspace.join("proj-beta");
        fs::create_dir_all(&alpha_dir).unwrap();
        fs::create_dir_all(&beta_dir).unwrap();
        // Canonicalize workspace paths so macOS `/tmp` -> `/private/tmp` matches child `current_dir()`.
        let workspace = fs::canonicalize(&workspace).unwrap();
        let alpha_dir = fs::canonicalize(&alpha_dir).unwrap();
        let beta_dir = fs::canonicalize(&beta_dir).unwrap();
        Self {
            env,
            workspace,
            alpha_dir,
            beta_dir,
            sensitive_strings: Vec::new(),
        }
    }

    fn seed_example_corpus(&mut self) {
        let now_ms = common::now_ms();
        let mut truth = TruthStore::init_new(&self.env.paths).expect("init truth store");

        let alpha_cwd = self.alpha_dir.to_str().unwrap().to_string();
        let beta_cwd = self.beta_dir.to_str().unwrap().to_string();

        let alpha_id = ensure_dir_project(&mut truth, "proj-alpha", &alpha_cwd, now_ms);
        let beta_id = ensure_dir_project(&mut truth, "proj-beta", &beta_cwd, now_ms);

        // Synthetic memories for proj-alpha covering zh_to_en, exact, decision, handoff, and related.
        let alpha_memories = vec![
            (
                Category::Fact,
                Stance::Affirmed,
                Lifecycle::Durable,
                "pool_acquire_timeout_ms 连接池超时配置",
                "Set pool_acquire_timeout_ms to 4500ms so worker leases fail fast under saturation.",
                Some("alpha/pool-timeout"),
            ),
            (
                Category::Fact,
                Stance::Affirmed,
                Lifecycle::Durable,
                "Connection retry backoff policy",
                "Exponential retry backoff starts at 150ms when pool_acquire_timeout_ms triggers.",
                Some("alpha/retry-backoff"),
            ),
            (
                Category::Decision,
                Stance::Affirmed,
                Lifecycle::Durable,
                "wal_checkpoint_interval 磁盘写入检查点",
                "Keep wal_checkpoint_interval at 1000 pages to bound WAL growth on write bursts.",
                Some("alpha/wal-checkpoint"),
            ),
            (
                Category::Fact,
                Stance::Affirmed,
                Lifecycle::Durable,
                "max_inflight_jobs 异步任务队列上限",
                "Cap max_inflight_jobs at 64 workers to prevent memory pressure spikes.",
                Some("alpha/inflight-jobs"),
            ),
            (
                Category::Lesson,
                Stance::Affirmed,
                Lifecycle::Durable,
                "LedgerCompactor::compact_segment lock order",
                "LedgerCompactor::compact_segment must acquire segment latch before manifest mutex.",
                Some("alpha/compactor-lock"),
            ),
            (
                Category::Decision,
                Stance::Rejected,
                Lifecycle::Durable,
                "Rejected msgpack wire encoding",
                "We rejected msgpack wire encoding because debugging opaque binary frames slowed incident triage.",
                Some("alpha/reject-msgpack"),
            ),
            (
                Category::Decision,
                Stance::Affirmed,
                Lifecycle::Durable,
                "Canonical JSON framing over UDS",
                "Selected canonical json framing over local Unix sockets instead of binary codecs.",
                Some("alpha/canonical-json"),
            ),
            (
                Category::Decision,
                Stance::Affirmed,
                Lifecycle::Durable,
                "Single writer thread architecture",
                "Adopted a dedicated single writer thread architecture so SQLite transactions never contend.",
                Some("alpha/single-writer"),
            ),
            (
                Category::Decision,
                Stance::Rejected,
                Lifecycle::Durable,
                "Rejected mmap shared index",
                "We rejected mmap shared index access due to SIGBUS hazards on truncated files.",
                Some("alpha/reject-mmap"),
            ),
            (
                Category::Workflow,
                Stance::Affirmed,
                Lifecycle::Handoff,
                "Handoff shard rebalance cursor",
                "Next agent: resume shard rebalance cursor verification after epoch 14 checkpoint.",
                Some("alpha/handoff-rebalance"),
            ),
            (
                Category::Workflow,
                Stance::Affirmed,
                Lifecycle::Handoff,
                "Handoff flaky drain test",
                "Next agent: stabilize flaky drain test by awaiting shutdown ack before closing socket.",
                Some("alpha/handoff-drain"),
            ),
            (
                Category::Workflow,
                Stance::Affirmed,
                Lifecycle::Handoff,
                "Handoff telemetry histogram export",
                "Next agent: finish telemetry histogram export buckets for p95 latency reporting.",
                Some("alpha/handoff-histogram"),
            ),
        ];

        for (i, (category, stance, lifecycle, title, body, topic)) in
            alpha_memories.into_iter().enumerate()
        {
            self.sensitive_strings.push(title.to_string());
            self.sensitive_strings.push(body.to_string());
            write_human_memory(
                &mut truth,
                &alpha_id,
                category,
                stance,
                lifecycle,
                title,
                body,
                topic,
                now_ms + i64::try_from(i).unwrap(),
            );
        }

        // Synthetic memories for proj-beta (must NEVER be recalled from proj-alpha).
        let beta_memories = vec![
            (
                "CanvasGridLayout::render_axis_ticks",
                "CanvasGridLayout::render_axis_ticks aligns logarithmic ticks to device pixels.",
                Some("beta/axis-ticks"),
            ),
            (
                "SVG palette contrast calibration",
                "Maintain svg palette contrast calibration at 4.5:1 across dark and light paper themes.",
                Some("beta/palette-contrast"),
            ),
            (
                "Beta chart bezier spline tension",
                "Keep beta chart bezier spline tension at 0.35 to prevent overshoot on sparse series.",
                Some("beta/spline-tension"),
            ),
        ];
        for (i, (title, body, topic)) in beta_memories.into_iter().enumerate() {
            self.sensitive_strings.push(title.to_string());
            self.sensitive_strings.push(body.to_string());
            write_human_memory(
                &mut truth,
                &beta_id,
                Category::Decision,
                Stance::Affirmed,
                Lifecycle::Durable,
                title,
                body,
                topic,
                now_ms + 100 + i64::try_from(i).unwrap(),
            );
        }

        // Synthetic L1 transcript events for proj-alpha exact error codes.
        let ev1 = "Observed ERR_RINGBUF_OVERFLOW_409 when producer outran flush loop.";
        let ev2 = "Hit SQLITE_BUSY_SNAPSHOT_771 during read-to-write transaction upgrade.";
        self.sensitive_strings.push(ev1.to_string());
        self.sensitive_strings.push(ev2.to_string());

        let batch = IngestBatch {
            provider: "claude_code".to_string(),
            locator: "/synthetic/alpha-session.jsonl".to_string(),
            expected_cursor: None,
            next_cursor: SourceCursor {
                byte_offset: 512,
                item: 0,
            },
            fingerprint: None,
            parser_version: 1,
            author_rule_version: 1,
            file: None,
            reread: false,
            sessions: vec![SessionInput {
                native_session_id: "sess-alpha-eval-1".to_string(),
                parent_native_session_id: None,
                parent_from_t3: false,
                project_id: Some(alpha_id),
                title: Some("Alpha synthetic debugging session".to_string()),
                cwd: Some(alpha_cwd),
                vendor_meta: None,
                started_at: Some(now_ms),
                last_event_at: Some(now_ms + 10),
            }],
            events: vec![
                NormalizedEvent {
                    provider: "claude_code".to_string(),
                    native_session_id: "sess-alpha-eval-1".to_string(),
                    native_event_id: Some("ev-alpha-1".to_string()),
                    dedupe_key: "dk-alpha-1".to_string(),
                    ordinal: 0,
                    role: TranscriptRole::User,
                    author_kind: AuthorKind::Human,
                    origin_kind: OriginKind::Direct,
                    author_basis: "user_message".to_string(),
                    text: ev1.to_string(),
                    actions: Vec::new(),
                    quoted_spans: Vec::new(),
                    t3_quoted_spans: Vec::new(),
                    vendor_meta: Value::Null,
                    occurred_at: Some(now_ms),
                    parser_version: 1,
                    author_rule_version: 1,
                },
                NormalizedEvent {
                    provider: "claude_code".to_string(),
                    native_session_id: "sess-alpha-eval-1".to_string(),
                    native_event_id: Some("ev-alpha-2".to_string()),
                    dedupe_key: "dk-alpha-2".to_string(),
                    ordinal: 1,
                    role: TranscriptRole::User,
                    author_kind: AuthorKind::Human,
                    origin_kind: OriginKind::Direct,
                    author_basis: "user_message".to_string(),
                    text: ev2.to_string(),
                    actions: Vec::new(),
                    quoted_spans: Vec::new(),
                    t3_quoted_spans: Vec::new(),
                    vendor_meta: Value::Null,
                    occurred_at: Some(now_ms + 5),
                    parser_version: 1,
                    author_rule_version: 1,
                },
            ],
            issues: Vec::new(),
        };
        let IngestOutcome::Applied(_) = truth.ingest_batch(&batch, now_ms + 20).unwrap() else {
            panic!("expected applied ingest batch");
        };

        // Finish verification and build index so the store is completely settled before evaluation.
        loop {
            let progress = truth.verify_changed_events(now_ms + 30).unwrap();
            if !progress.more {
                break;
            }
        }
        let identity = truth.identity().unwrap();
        let (mut index, _) = IndexStore::open(&self.env.paths, &identity).unwrap();
        index.rebuild(&truth).unwrap();
        let _ = index.checkpoint_truncate();
        let _ = truth.startup_maintenance(&self.env.paths, now_ms + 40);
    }

    fn run_silt(&self, args: &[&str]) -> std::process::Output {
        Command::new(common::silt_bin())
            .args(args)
            .current_dir(&self.workspace)
            .env_clear()
            .env("HOME", &self.env.home)
            .env(SILTBED_HOME_ENV, self.env.paths.root())
            .output()
            .expect("execute silt CLI")
    }
}

fn ensure_dir_project(truth: &mut TruthStore, name: &str, cwd: &str, now_ms: i64) -> ProjectId {
    let identity = ProjectIdentity {
        name: Some(name.to_string()),
        git_remote: None,
        git_common_dir: None,
        t3_workspace: None,
        cwd: Some(cwd.to_string()),
    };
    let EnsureProjectOutcome::Resolved(report) = truth.ensure_project(&identity, now_ms).unwrap()
    else {
        panic!("expected valid project identity");
    };
    report.project_id
}

#[allow(clippy::too_many_arguments)]
fn write_human_memory(
    truth: &mut TruthStore,
    project_id: &ProjectId,
    category: Category,
    stance: Stance,
    lifecycle: Lifecycle,
    title: &str,
    body: &str,
    topic_key: Option<&str>,
    now_ms: i64,
) {
    let req = RememberRequest {
        actor: WriteActor::Human,
        scope: Scope::Project,
        project_id: Some(project_id.clone()),
        origin_project_id: Some(project_id.clone()),
        lifecycle,
        topic_key: topic_key.map(str::to_string),
        memory_id: None,
        expected_version: None,
        supersedes_memory_id: None,
        supersede_decision: None,
        category,
        stance,
        title: title.to_string(),
        body: body.to_string(),
        reason: "synthetic eval seed".to_string(),
        quote: None,
        unverified_quote: None,
        refs: Vec::new(),
        provider: None,
        native_session_id: None,
        git_branch: None,
        confidence: 1.0,
        valid_from: None,
        valid_to: None,
        expires_at: None,
        idempotency_key: None,
        allow_global_policy_override: false,
    };
    let outcome = truth.remember(&req, now_ms).unwrap();
    assert!(
        matches!(outcome, RememberOutcome::Written { .. }),
        "expected Written, got {outcome:?}"
    );
}

#[derive(Debug, PartialEq, Eq)]
struct StoreFileSnapshot {
    db_bytes: Vec<u8>,
    wal_bytes: Option<Vec<u8>>,
    latest_seq: i64,
    verified_seq: i64,
    events: usize,
    active_memories: usize,
    pending_reviews: usize,
    sessions: usize,
    sources: usize,
    project_count: usize,
}

fn snapshot_store(paths: &SiltbedPaths) -> StoreFileSnapshot {
    let truth = TruthStore::open_read_only(&paths.store_db()).expect("open read-only snapshot");
    let status = truth.store_status().expect("read store status");
    let projects = truth.list_projects().expect("read project list");
    drop(truth);

    let db_bytes = fs::read(paths.store_db()).expect("read store.db bytes");
    let wal_bytes = fs::read(paths.store_db_wal()).ok();
    StoreFileSnapshot {
        db_bytes,
        wal_bytes,
        latest_seq: status.latest_seq,
        verified_seq: status.verified_seq,
        events: status.events,
        active_memories: status.active_memories,
        pending_reviews: status.pending_reviews,
        sessions: status.sessions,
        sources: status.sources,
        project_count: projects.len(),
    }
}

fn collect_example_queries(example_path: &Path) -> Vec<String> {
    let raw = fs::read_to_string(example_path).unwrap();
    let mut queries = Vec::new();
    for line in raw.lines().filter(|l| !l.trim().is_empty()) {
        let v: Value = serde_json::from_str(line).unwrap();
        if let Some(arr) = v.get("queries").and_then(Value::as_array) {
            for q in arr.iter().filter_map(Value::as_str) {
                queries.push(q.to_string());
            }
        }
    }
    queries
}

fn assert_none_found(haystack: &str, needles: &[String], context: &str) {
    for needle in needles {
        assert!(
            !haystack.contains(needle),
            "sensitive text leaked into {context} (length={})",
            needle.len()
        );
    }
}

fn assert_f64_near(val: Option<f64>, expected: f64, label: &str) {
    let actual = val.unwrap_or_else(|| panic!("expected Some({expected}) for {label}, got None"));
    assert!(
        (actual - expected).abs() < 1e-9,
        "{label}: expected {expected}, got {actual}"
    );
}

#[test]
fn eval_check_validates_example_warns_outside_evals_and_never_echoes_bad_content() {
    let env = IsolatedEvalEnv::new("sbevc");
    let example = repo_example_cases_path();
    let example_str = example.to_str().unwrap();

    // 1. Public example in repo `evals/` validates cleanly with no git warning.
    let ok = env.run_silt(&["eval", "check", "--cases", example_str]);
    let stdout = String::from_utf8_lossy(&ok.stdout);
    let stderr = String::from_utf8_lossy(&ok.stderr);
    assert!(ok.status.success(), "check failed: {stderr}");
    assert!(stdout.contains("18 cases valid"), "stdout={stdout}");
    assert!(stdout.contains("tune=12 holdout=6"), "stdout={stdout}");
    assert!(!stderr.contains("warning:"), "unexpected warning: {stderr}");

    // 2. Inside a git repo, only `evals/example.jsonl` is exempt; other files under `evals/`
    //    or elsewhere trigger the privacy warning.
    let fake_repo = env.workspace.join("private-repo");
    fs::create_dir_all(fake_repo.join(".git")).unwrap();
    fs::create_dir_all(fake_repo.join("notes")).unwrap();
    fs::create_dir_all(fake_repo.join("evals/nested")).unwrap();
    let sample_case =
        "{\"id\":\"p1\",\"split\":\"tune\",\"category\":\"no_answer\",\"queries\":[\"q\"]}\n";
    let private_cases = fake_repo.join("notes/private.jsonl");
    let extra_in_evals = fake_repo.join("evals/custom.jsonl");
    let nested_example = fake_repo.join("evals/nested/example.jsonl");
    let repo_example = fake_repo.join("evals/example.jsonl");
    for path in [
        &private_cases,
        &extra_in_evals,
        &nested_example,
        &repo_example,
    ] {
        fs::write(path, sample_case).unwrap();
    }

    for should_warn in [&private_cases, &extra_in_evals, &nested_example] {
        let warned = env.run_silt(&["eval", "check", "--cases", should_warn.to_str().unwrap()]);
        assert!(warned.status.success());
        let warn_err = String::from_utf8_lossy(&warned.stderr);
        assert!(
            warn_err.contains("warning:"),
            "expected git repo privacy warning for {}, got: {warn_err}",
            should_warn.display()
        );
    }
    let exempt = env.run_silt(&["eval", "check", "--cases", repo_example.to_str().unwrap()]);
    assert!(exempt.status.success());
    assert!(
        !String::from_utf8_lossy(&exempt.stderr).contains("warning:"),
        "evals/example.jsonl must not warn"
    );

    // 3. Invalid cases file reports every line number and never echoes private query content.
    let canary = "CANARY_SECRET_PHRASE_DO_NOT_ECHO_8842";
    let too_many_queries = (0..=MAX_RECALL_QUERIES)
        .map(|i| format!("\"{canary}_{i}\""))
        .collect::<Vec<_>>()
        .join(",");
    let bad_path = env.workspace.join("bad.jsonl");
    let bad_content = format!(
        "{{\"id\":\"ok1\",\"split\":\"tune\",\"category\":\"exact\",\"queries\":[\"{canary}\"],\"expect\":[{{\"contains\":\"a\"}}]}}\n\
         {{\"id\":\"unk\",\"split\":\"tune\",\"category\":\"exact\",\"queries\":[\"{canary}\"],\"expect\":[{{\"contains\":\"a\"}}],\"bogus\":1}}\n\
         {{\"id\":\"ok1\",\"split\":\"tune\",\"category\":\"exact\",\"queries\":[\"{canary}\"],\"expect\":[{{\"contains\":\"a\"}}]}}\n\
         {{\"id\":\"neg_exp\",\"split\":\"tune\",\"category\":\"no_answer\",\"queries\":[\"{canary}\"],\"expect\":[{{\"contains\":\"{canary}\"}}]}}\n\
         {{\"id\":\"pos_no_exp\",\"split\":\"tune\",\"category\":\"decision\",\"queries\":[\"{canary}\"]}}\n\
         {{\"id\":\"empty_q\",\"split\":\"tune\",\"category\":\"no_answer\",\"queries\":[]}}\n\
         {{\"id\":\"many_q\",\"split\":\"tune\",\"category\":\"no_answer\",\"queries\":[{too_many_queries}]}}\n"
    );
    fs::write(&bad_path, bad_content).unwrap();

    let bad = env.run_silt(&["eval", "check", "--cases", bad_path.to_str().unwrap()]);
    assert!(!bad.status.success(), "bad cases file must fail check");
    let bad_out = String::from_utf8_lossy(&bad.stdout);
    let bad_err = String::from_utf8_lossy(&bad.stderr);
    for line in 2..=7 {
        assert!(
            bad_err.contains(&format!("line {line}:")),
            "missing line {line} in stderr:\n{bad_err}"
        );
    }
    assert!(!bad_out.contains(canary), "canary leaked to stdout");
    assert!(!bad_err.contains(canary), "canary leaked to stderr");
}

#[tokio::test]
async fn eval_run_cold_start_with_synthetic_log_fails_without_spawning_or_creating_root() {
    let env = IsolatedEvalEnv::new("sbevn");
    let example = repo_example_cases_path();

    // Place a synthetic Claude transcript in isolated HOME while no daemon or data dir exists.
    let log_path = common::claude_session_path(&env.env.home, "proj-alpha", "cold-session-1");
    let line = common::claude_user_line(
        env.alpha_dir.to_str().unwrap(),
        "cold-session-1",
        "ev-cold-1",
        "Synthetic transcript that must not be ingested by silt eval run.",
    );
    common::append_lines(&log_path, &line);

    let out_path = env.workspace.join("cold-report.json");
    assert!(!env.env.paths.root().exists());

    let output = env.run_silt(&[
        "eval",
        "run",
        "--cases",
        example.to_str().unwrap(),
        "--out",
        out_path.to_str().unwrap(),
    ]);
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert!(
        !output.status.success(),
        "eval run must exit non-zero when memoryd is not running"
    );
    assert!(
        stderr.contains("silt status"),
        "error output should tell the user how to start memoryd, got:\n{stderr}"
    );
    assert!(
        !env.env.paths.root().exists(),
        "eval run must not create <root> when memoryd is not running"
    );
    assert!(
        !out_path.exists(),
        "failed eval run must not create --out file"
    );
    assert!(
        env.env.agent().hello().await.is_err(),
        "eval run must not start memoryd"
    );
}

#[tokio::test]
async fn eval_run_example_end_to_end_zero_writes_no_leak_baseline_and_holdout_skip() {
    let mut env = IsolatedEvalEnv::new("sbevr");
    env.seed_example_corpus();

    let mut daemon = env.env.spawn_daemon(false, None);
    let daemon_pid = daemon.pid();
    let human = env.env.human();
    common::wait_daemon_ready(&human).await;
    common::wait_index_caught_up(&human).await;

    let example = repo_example_cases_path();
    let example_str = example.to_str().unwrap();
    let example_queries = collect_example_queries(&example);

    let mut sensitive = env.sensitive_strings.clone();
    sensitive.extend(example_queries);

    let before_first = snapshot_store(&env.env.paths);
    let report_tune_path = env.workspace.join("report-tune.json");

    // 1. Run default `--split` (omitted -> `tune`) against the running daemon.
    let run1 = env.run_silt(&[
        "eval",
        "run",
        "--cases",
        example_str,
        "--out",
        report_tune_path.to_str().unwrap(),
    ]);
    let stdout1 = String::from_utf8_lossy(&run1.stdout);
    let stderr1 = String::from_utf8_lossy(&run1.stderr);

    assert!(
        run1.status.success(),
        "silt eval run failed:\nstdout:\n{stdout1}\nstderr:\n{stderr1}"
    );
    assert!(
        stderr1.contains("skipped 6 holdout"),
        "expected holdout skip note in stderr, got:\n{stderr1}"
    );

    // Verify 0600 permissions on output report.
    let mode = fs::metadata(&report_tune_path)
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode, 0o600, "report file must have mode 0600");

    // Verify zero leaks across stdout, stderr, and JSON report.
    let report_tune_raw = fs::read_to_string(&report_tune_path).unwrap();
    assert_none_found(&stdout1, &sensitive, "stdout");
    assert_none_found(&stderr1, &sensitive, "stderr");
    assert_none_found(&report_tune_raw, &sensitive, "report JSON");

    // Verify report contents in detail.
    let report1: Value = serde_json::from_str(&report_tune_raw).unwrap();
    assert_eq!(report1["meta"]["split"], "tune");
    assert_eq!(report1["meta"]["total_cases_in_file"], 18);
    assert_eq!(report1["meta"]["selected_cases"], 12);
    assert_eq!(report1["meta"]["skipped_cases"], 6);
    assert_eq!(report1["meta"]["evaluated_cases"], 12);
    assert_eq!(report1["meta"]["error_cases"], 0);
    assert_eq!(report1["meta"]["event_count"], 2);
    assert_eq!(report1["meta"]["active_memory_count"], 15);
    assert_eq!(report1["meta"]["corpus_changed_during_eval"], false);
    assert_eq!(
        report1["meta"]["corpus_latest_seq_before"],
        before_first.latest_seq
    );
    assert_eq!(
        report1["meta"]["corpus_latest_seq_after"],
        before_first.latest_seq
    );
    assert_eq!(report1["errors"].as_array().unwrap().len(), 0);
    assert_eq!(report1["cases"].as_array().unwrap().len(), 12);
    assert!(report1["metrics"]["by_split"].get("tune").is_some());
    assert!(report1["metrics"]["by_split"].get("holdout").is_none());

    let overall1 = &report1["metrics"]["overall"];
    assert_f64_near(overall1["recall_at_5"].as_f64(), 1.0, "tune recall_at_5");
    assert_f64_near(overall1["mrr"].as_f64(), 1.0, "tune mrr");
    assert_f64_near(overall1["abstention"].as_f64(), 1.0, "tune abstention");
    assert_f64_near(
        overall1["false_abstention"].as_f64(),
        0.0,
        "tune false_abstention",
    );
    assert_f64_near(
        overall1["wrong_project"].as_f64(),
        0.0,
        "tune wrong_project",
    );
    assert!(overall1["p95_latency_ms"].as_f64().is_some());

    // Store logical counts and bytes did not move after evaluation.
    let after_first = snapshot_store(&env.env.paths);
    assert_eq!(after_first, before_first);

    // 2. Existing `--out` file must never be overwritten.
    let overwrite_attempt = env.run_silt(&[
        "eval",
        "run",
        "--cases",
        example_str,
        "--out",
        report_tune_path.to_str().unwrap(),
    ]);
    assert!(!overwrite_attempt.status.success());
    assert_eq!(
        fs::read_to_string(&report_tune_path).unwrap(),
        report_tune_raw
    );

    // 3. `--baseline` with the same cases file produces diffs, and store bytes are 100% unchanged.
    let steady_before = snapshot_store(&env.env.paths);
    let report_diff_path = env.workspace.join("report-diff.json");
    let run_baseline = env.run_silt(&[
        "eval",
        "run",
        "--cases",
        example_str,
        "--baseline",
        report_tune_path.to_str().unwrap(),
        "--out",
        report_diff_path.to_str().unwrap(),
    ]);
    let stdout_base = String::from_utf8_lossy(&run_baseline.stdout);
    let stderr_base = String::from_utf8_lossy(&run_baseline.stderr);
    assert!(
        run_baseline.status.success(),
        "baseline run failed:\n{stderr_base}"
    );
    assert!(
        stdout_base.contains("Baseline diff"),
        "missing diff table in stdout:\n{stdout_base}"
    );
    assert!(
        !stdout_base.contains("different scored cases")
            && !stderr_base.contains("different scored cases"),
        "identical scored case sets must not warn"
    );
    let report_diff: Value =
        serde_json::from_str(&fs::read_to_string(&report_diff_path).unwrap()).unwrap();
    assert_f64_near(
        report_diff["baseline_diff"]["overall"]["recall_at_5"].as_f64(),
        0.0,
        "baseline diff recall_at_5",
    );
    assert_f64_near(
        report_diff["baseline_diff"]["overall"]["wrong_project"].as_f64(),
        0.0,
        "baseline diff wrong_project",
    );

    // 4. `--baseline` with a different cases dataset must be rejected without writing `--out`.
    let alt_cases = env.workspace.join("alt-cases.jsonl");
    fs::write(
        &alt_cases,
        "{\"id\":\"alt-1\",\"split\":\"tune\",\"category\":\"no_answer\",\"queries\":[\"nonexistent term\"],\"cwd\":\"proj-alpha\"}\n",
    )
    .unwrap();
    let rejected_out = env.workspace.join("should-not-exist.json");
    let bad_baseline = env.run_silt(&[
        "eval",
        "run",
        "--cases",
        alt_cases.to_str().unwrap(),
        "--baseline",
        report_tune_path.to_str().unwrap(),
        "--out",
        rejected_out.to_str().unwrap(),
    ]);
    assert!(
        !bad_baseline.status.success(),
        "mismatched baseline dataset must be rejected"
    );
    assert!(
        !rejected_out.exists(),
        "rejected baseline run must not create --out file"
    );

    // 5. `--split all` evaluates both tune (12) and holdout (6).
    let report_all_path = env.workspace.join("report-all.json");
    let run_all = env.run_silt(&[
        "eval",
        "run",
        "--cases",
        example_str,
        "--split",
        "all",
        "--out",
        report_all_path.to_str().unwrap(),
    ]);
    assert!(
        run_all.status.success(),
        "split=all failed:\n{}",
        String::from_utf8_lossy(&run_all.stderr)
    );
    let report_all: Value =
        serde_json::from_str(&fs::read_to_string(&report_all_path).unwrap()).unwrap();
    assert_eq!(report_all["meta"]["selected_cases"], 18);
    assert_eq!(report_all["meta"]["skipped_cases"], 0);
    assert_eq!(report_all["meta"]["evaluated_cases"], 18);
    assert!(report_all["metrics"]["by_split"].get("tune").is_some());
    assert!(report_all["metrics"]["by_split"].get("holdout").is_some());
    assert_f64_near(
        report_all["metrics"]["overall"]["recall_at_5"].as_f64(),
        1.0,
        "all recall_at_5",
    );
    assert_f64_near(
        report_all["metrics"]["overall"]["abstention"].as_f64(),
        1.0,
        "all abstention",
    );

    // Byte-for-byte zero-write check across store.db and store.db-wal!
    let steady_after = snapshot_store(&env.env.paths);
    assert_eq!(
        steady_after, steady_before,
        "silt eval run must perform zero writes to store.db"
    );

    daemon.stop();
    assert!(!common::is_pid_alive(daemon_pid));
}

#[tokio::test]
async fn eval_run_reports_unresolved_current_project_as_case_error_not_abstention() {
    let mut env = IsolatedEvalEnv::new("sbeve");
    env.seed_example_corpus();

    let mut daemon = env.env.spawn_daemon(false, None);
    let human = env.env.human();
    common::wait_daemon_ready(&human).await;
    common::wait_index_caught_up(&human).await;

    let unknown_dir = env.workspace.join("never-registered-dir");
    fs::create_dir_all(&unknown_dir).unwrap();

    let secret_query = "PRIVATE_UNRESOLVED_QUERY_7741";
    let cases_path = env.workspace.join("unresolved.jsonl");
    let cases_content = format!(
        "{{\"id\":\"ok-case\",\"split\":\"tune\",\"category\":\"exact\",\"queries\":[\"ERR_RINGBUF_OVERFLOW_409\"],\"cwd\":\"proj-alpha\",\"layer\":\"transcripts\",\"expect\":[{{\"contains\":\"ERR_RINGBUF_OVERFLOW_409\"}}]}}\n\
         {{\"id\":\"missing-proj-case\",\"split\":\"tune\",\"category\":\"no_answer\",\"queries\":[\"{secret_query}\"],\"cwd\":\"never-registered-dir\",\"layer\":\"all\"}}\n"
    );
    fs::write(&cases_path, cases_content).unwrap();

    let out_path = env.workspace.join("err-report.json");

    let output = env.run_silt(&[
        "eval",
        "run",
        "--cases",
        cases_path.to_str().unwrap(),
        "--out",
        out_path.to_str().unwrap(),
    ]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert!(
        !output.status.success(),
        "eval run must exit non-zero when any case errors; stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(!stdout.contains(secret_query));
    assert!(!stderr.contains(secret_query));
    assert!(!stdout.contains("never-registered-dir"));

    let raw = fs::read_to_string(&out_path).unwrap();
    assert!(!raw.contains(secret_query));
    assert!(!raw.contains("never-registered-dir"));

    let report: Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(report["meta"]["evaluated_cases"], 1);
    assert_eq!(report["meta"]["error_cases"], 1);
    // Unresolved Current project must NOT be silently counted as a clean abstention!
    assert!(report["metrics"]["overall"]["abstention"].is_null());
    assert_f64_near(
        report["metrics"]["overall"]["recall_at_5"].as_f64(),
        1.0,
        "surviving positive case recall@5",
    );

    let errors = report["errors"].as_array().unwrap();
    assert_eq!(errors.len(), 1);
    assert_eq!(errors[0]["id"], "missing-proj-case");
    assert_eq!(errors[0]["error_code"], "project_not_found");

    daemon.stop();
}

#[tokio::test]
async fn eval_run_baseline_warns_when_scored_case_sets_differ() {
    let mut env = IsolatedEvalEnv::new("sbevb");
    env.seed_example_corpus();

    let gamma_dir = env.workspace.join("proj-gamma");
    fs::create_dir_all(&gamma_dir).unwrap();
    let gamma_dir = fs::canonicalize(&gamma_dir).unwrap();

    let cases_path = env.workspace.join("diff-scored.jsonl");
    fs::write(
        &cases_path,
        "{\"id\":\"case-alpha\",\"split\":\"tune\",\"category\":\"exact\",\"queries\":[\"ERR_RINGBUF_OVERFLOW_409\"],\"cwd\":\"proj-alpha\",\"layer\":\"transcripts\",\"expect\":[{\"contains\":\"ERR_RINGBUF_OVERFLOW_409\"}]}\n\
         {\"id\":\"case-gamma\",\"split\":\"tune\",\"category\":\"no_answer\",\"queries\":[\"nonexistent gamma topic\"],\"cwd\":\"proj-gamma\",\"layer\":\"all\"}\n",
    )
    .unwrap();

    let mut daemon = env.env.spawn_daemon(false, None);
    let human = env.env.human();
    common::wait_daemon_ready(&human).await;
    common::wait_index_caught_up(&human).await;

    // First run: proj-gamma is not registered yet -> case-gamma errors, only case-alpha is scored.
    let base_out = env.workspace.join("base-partial.json");
    let run_base = env.run_silt(&[
        "eval",
        "run",
        "--cases",
        cases_path.to_str().unwrap(),
        "--out",
        base_out.to_str().unwrap(),
    ]);
    assert!(
        !run_base.status.success(),
        "baseline run should fail due to unresolved proj-gamma"
    );
    assert!(base_out.exists(), "baseline report must still be written");

    // Register proj-gamma so the second run scores both cases.
    let RememberOutcome::Written { .. } = env
        .env
        .agent()
        .remember(&common::sample_remember_req(
            gamma_dir.to_str().unwrap(),
            "Gamma bootstrap note",
            "Synthetic memory to register proj-gamma.",
            Some("gamma/init"),
        ))
        .await
        .unwrap()
    else {
        panic!("expected Written for proj-gamma");
    };
    common::wait_index_caught_up(&human).await;

    let cur_out = env.workspace.join("cur-full.json");
    let run_cur = env.run_silt(&[
        "eval",
        "run",
        "--cases",
        cases_path.to_str().unwrap(),
        "--baseline",
        base_out.to_str().unwrap(),
        "--out",
        cur_out.to_str().unwrap(),
    ]);
    let stdout = String::from_utf8_lossy(&run_cur.stdout);
    let stderr = String::from_utf8_lossy(&run_cur.stderr);
    assert!(
        run_cur.status.success(),
        "second run must succeed; stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        stdout.contains("Baseline diff"),
        "diff table must still be shown:\n{stdout}"
    );
    assert!(
        stdout.contains("warning: baseline comparison uses different scored cases")
            && stdout.contains("case-gamma"),
        "stdout must warn and list differing case ID:\n{stdout}"
    );
    assert!(
        stderr.contains("warning: baseline comparison uses different scored cases")
            && stderr.contains("case-gamma"),
        "stderr must warn and list differing case ID:\n{stderr}"
    );

    let report: Value = serde_json::from_str(&fs::read_to_string(&cur_out).unwrap()).unwrap();
    assert_eq!(
        report["baseline_diff"]["scored_only_in_current"],
        serde_json::json!(["case-gamma"])
    );
    assert!(report["baseline_diff"]["scored_only_in_baseline"].is_null());
    assert_f64_near(
        report["baseline_diff"]["overall"]["recall_at_5"].as_f64(),
        0.0,
        "recall_at_5 delta",
    );

    daemon.stop();
}
