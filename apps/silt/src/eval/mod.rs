//! Retrieval evaluation runner (`silt eval check` and `silt eval run`, §3.16).

pub mod cases;
pub mod metrics;
pub mod report;

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant};

use clap::{Args, Subcommand};
use siltbed_api::ApiError;
use siltbed_api::scene;
use siltbed_core::api::agent::{AgentRecallRequest, CallerIdentity};
use siltbed_core::api::human::{EmbeddingQueryState, EmbeddingState};
use siltbed_core::api::rpc::ReadProjectSelector;
use siltbed_core::api::search::{RecallOutcome, RecallResult};
use siltbed_core::ids::ProjectId;
use siltbed_core::lexical::INDEX_TOKENIZER_VERSION;
use siltbed_core::paths::SiltbedPaths;
use siltbed_human_api::HumanClient;
use siltbed_store::{INDEX_RENDER_VERSION, TruthStore};

use crate::cli::format::{is_route_not_found, report_api_error, report_new_route_api_error};
use crate::eval::cases::{
    EvalCase, EvalCategory, EvalSplit, EvalSplitFilter, LoadCasesError, LoadedCases,
    is_in_git_repo_outside_public_example, load_cases,
};
use crate::eval::metrics::{
    CaseProjectScope, EVAL_MEASURED_RUNS, EVAL_TOP_K, EVAL_WARMUP_RUNS, EvaluatedCaseInput,
    aggregate_report_metrics, compute_baseline_diff, evaluate_case, percentile_p95,
};
use crate::eval::report::{
    CaseErrorEntry, CaseReportEntry, EVAL_REPORT_VERSION, EvalReport, EvalReportMeta,
    check_output_path_available, format_scored_case_mismatch_warning, read_baseline_report,
    render_summary_table, write_report_atomic_exclusive,
};

const EVAL_PROVIDER_NAME: &str = "silt_eval";
const EVAL_SEMANTIC_WARMUP_TIMEOUT: Duration = Duration::from_secs(60);
const EVAL_SEMANTIC_WARMUP_POLL: Duration = Duration::from_millis(200);

/// Top-level arguments for `silt eval`.
#[derive(Debug, Args)]
pub struct EvalArgs {
    #[command(subcommand)]
    pub command: EvalSubcommand,
}

/// Subcommands under `silt eval`.
#[derive(Debug, Subcommand)]
pub enum EvalSubcommand {
    /// Validate an evaluation cases JSONL file without connecting to memoryd.
    Check(EvalCheckArgs),
    /// Run retrieval evaluation through `/v1/human/agent_recall` (read-only, zero writes).
    Run(EvalRunArgs),
}

/// Arguments for `silt eval check`.
#[derive(Debug, Args)]
pub struct EvalCheckArgs {
    /// Path to the JSONL evaluation cases file (max 16 MiB, 64 KiB/line).
    #[arg(long)]
    pub cases: PathBuf,
}

/// Arguments for `silt eval run`.
#[derive(Debug, Args)]
pub struct EvalRunArgs {
    /// Path to the JSONL evaluation cases file (max 16 MiB, 64 KiB/line).
    #[arg(long)]
    pub cases: PathBuf,

    /// Dataset split to run (`tune` by default; `holdout` only runs when explicitly requested).
    #[arg(long, value_enum, default_value_t = EvalSplitFilter::Tune)]
    pub split: EvalSplitFilter,

    /// Optional path to write the JSON report (mode 0600, refuses to overwrite existing files).
    #[arg(long)]
    pub out: Option<PathBuf>,

    /// Optional baseline JSON report path for metric diff comparison (same cases hash required).
    #[arg(long)]
    pub baseline: Option<PathBuf>,
}

/// Entry point dispatched from `apps/silt/src/main.rs`.
pub async fn run(args: EvalArgs, paths: SiltbedPaths) -> ExitCode {
    match args.command {
        EvalSubcommand::Check(check_args) => run_check(&check_args),
        EvalSubcommand::Run(run_args) => run_eval(&run_args, &paths).await,
    }
}

fn run_check(args: &EvalCheckArgs) -> ExitCode {
    warn_if_cases_in_repo(&args.cases);
    let loaded = match load_cases(&args.cases) {
        Ok(loaded) => loaded,
        Err(err) => return report_load_error(&err),
    };

    let mut split_counts: BTreeMap<EvalSplit, usize> = BTreeMap::new();
    let mut cat_counts: BTreeMap<EvalCategory, usize> = BTreeMap::new();
    for case in &loaded.cases {
        *split_counts.entry(case.split).or_insert(0) += 1;
        *cat_counts.entry(case.category).or_insert(0) += 1;
    }

    println!(
        "ok: {} cases valid (sha256={})",
        loaded.cases.len(),
        loaded.sha256
    );
    println!(
        "  splits:     tune={} holdout={}",
        split_counts.get(&EvalSplit::Tune).copied().unwrap_or(0),
        split_counts.get(&EvalSplit::Holdout).copied().unwrap_or(0)
    );
    let mut cat_parts = Vec::with_capacity(EvalCategory::ALL.len());
    for cat in EvalCategory::ALL {
        let n = cat_counts.get(&cat).copied().unwrap_or(0);
        cat_parts.push(format!("{}={n}", cat.as_str()));
    }
    println!("  categories: {}", cat_parts.join(" "));
    ExitCode::SUCCESS
}

#[allow(clippy::too_many_lines)]
async fn run_eval(args: &EvalRunArgs, paths: &SiltbedPaths) -> ExitCode {
    warn_if_cases_in_repo(&args.cases);

    let loaded = match load_cases(&args.cases) {
        Ok(loaded) => loaded,
        Err(err) => return report_load_error(&err),
    };

    if let Some(out_path) = args.out.as_deref()
        && let Err(err) = check_output_path_available(out_path)
    {
        eprintln!("error: {err}");
        return ExitCode::FAILURE;
    }

    let baseline = match args.baseline.as_deref() {
        Some(base_path) => match load_and_verify_baseline(base_path, &loaded, args.split) {
            Ok(report) => Some(report),
            Err(msg) => {
                eprintln!("error: {msg}");
                return ExitCode::FAILURE;
            }
        },
        None => None,
    };

    let (selected, skipped_tune, skipped_holdout) = filter_cases(&loaded.cases, args.split);
    if skipped_holdout > 0 {
        eprintln!(
            "note: skipped {skipped_holdout} holdout case(s) (pass --split holdout or --split all to include)"
        );
    }
    if skipped_tune > 0 {
        eprintln!(
            "note: skipped {skipped_tune} tune case(s) (pass --split tune or --split all to include)"
        );
    }

    // Use `HumanClient` without a daemon executable so evaluation uses `/v1/human/agent_recall`
    // (works under all agent access modes) while never starting or restarting memoryd (§3.5, §3.16).
    let client = HumanClient::new(paths.clone());
    let hello = match client.hello().await {
        Ok(h) => h,
        Err(ApiError::DaemonUnavailable { log }) => {
            eprintln!(
                "error: daemon_unavailable: memoryd is not running, or is older than this program. An evaluation never starts it, because it would begin to collect transcripts. Run `silt status` first, which does (log: {})",
                log.display()
            );
            return ExitCode::FAILURE;
        }
        Err(err) => return report_api_error(&err),
    };

    let process_cwd = std::env::current_dir().ok();

    // Detect whether an embedding model is enabled and wait up to 60 s for semantic search to warm
    // up before timing cases (§4.6).
    let embedding_model =
        detect_and_warmup_embedding(&client, !selected.is_empty(), process_cwd.as_deref()).await;

    // Open `store.db` read-only solely to inspect project merge groups and corpus counts
    // (not exposed on `AgentClient`). Zero writes occur.
    let readonly_snapshot = match ReadOnlyStoreSnapshot::open(paths) {
        Ok(snap) => snap,
        Err(msg) => {
            eprintln!("error: {msg}");
            return ExitCode::FAILURE;
        }
    };

    let mut scored_cases = Vec::with_capacity(selected.len());
    let mut case_reports = Vec::with_capacity(selected.len());
    let mut errors = Vec::new();
    let mut semantic_merged_cases = 0usize;

    for case in &selected {
        match run_single_case(&client, &readonly_snapshot, case, process_cwd.as_deref()).await {
            Ok((input, semantic_merged)) => {
                if semantic_merged {
                    semantic_merged_cases += 1;
                }
                let metrics = evaluate_case(&input);
                case_reports.push(CaseReportEntry {
                    id: metrics.id.clone(),
                    split: metrics.split,
                    category: metrics.category,
                    hit_count: metrics.hit_count_top10,
                    first_expected_rank: metrics.first_expected_rank,
                    match_quality: metrics.match_quality,
                    expected_hits_top5: metrics.expected_hits_top5,
                    related_hits_top5: metrics.related_hits_top5,
                    noise_hits_top5: metrics.noise_hits_top5,
                    wrong_project_hits: metrics.wrong_project_hits_top10,
                    p95_latency_ms: percentile_p95(&metrics.latencies_ms),
                });
                scored_cases.push(metrics);
            }
            Err(EvalCaseError::OutdatedDaemon(err)) => {
                return report_new_route_api_error(&err);
            }
            Err(EvalCaseError::Case(error_code)) => {
                errors.push(CaseErrorEntry {
                    id: case.id.clone(),
                    split: case.split,
                    category: case.category,
                    error_code: error_code.to_string(),
                });
            }
        }
    }

    let after_latest_seq = match ReadOnlyStoreSnapshot::read_latest_seq(paths) {
        Ok(seq) => seq,
        Err(msg) => {
            eprintln!("error: {msg}");
            return ExitCode::FAILURE;
        }
    };
    let corpus_changed_during_eval = readonly_snapshot.latest_seq != after_latest_seq;

    let metrics_report = aggregate_report_metrics(&scored_cases);
    let current_scored_ids: BTreeSet<String> = case_reports.iter().map(|c| c.id.clone()).collect();
    let baseline_diff = baseline.as_ref().map(|base| {
        let baseline_scored_ids: BTreeSet<String> =
            base.cases.iter().map(|c| c.id.clone()).collect();
        compute_baseline_diff(
            &metrics_report,
            &current_scored_ids,
            &base.metrics,
            &baseline_scored_ids,
        )
    });
    if let Some(warning) = baseline_diff
        .as_ref()
        .and_then(format_scored_case_mismatch_warning)
    {
        eprintln!("{warning}");
    }

    let report = EvalReport {
        meta: EvalReportMeta {
            report_version: EVAL_REPORT_VERSION,
            cases_sha256: loaded.sha256,
            split: args.split,
            total_cases_in_file: loaded.cases.len(),
            selected_cases: selected.len(),
            skipped_cases: skipped_tune + skipped_holdout,
            evaluated_cases: scored_cases.len(),
            error_cases: errors.len(),
            silt_version: env!("CARGO_PKG_VERSION").to_string(),
            daemon_version: hello.version,
            tokenizer_version: INDEX_TOKENIZER_VERSION,
            index_render_version: INDEX_RENDER_VERSION,
            store_schema_version: hello.store_schema_version,
            sqlite_version: hello.sqlite_version,
            event_count: readonly_snapshot.event_count,
            active_memory_count: readonly_snapshot.active_memory_count,
            pending_review_count: readonly_snapshot.pending_review_count,
            corpus_changed_during_eval,
            corpus_latest_seq_before: readonly_snapshot.latest_seq,
            corpus_latest_seq_after: after_latest_seq,
            warmup_runs: EVAL_WARMUP_RUNS,
            measured_runs: EVAL_MEASURED_RUNS,
            top_k: EVAL_TOP_K,
            semantic_cases: embedding_model.as_ref().map(|_| semantic_merged_cases),
            embedding_model,
        },
        metrics: metrics_report,
        cases: case_reports,
        errors,
        baseline_diff,
    };

    if let (Some(model), Some(sem)) = (
        report.meta.embedding_model.as_deref(),
        report.meta.semantic_cases,
    ) && sem != report.meta.selected_cases
    {
        eprintln!(
            "WARNING: embedding model `{model}` only merged {sem}/{} case(s); remaining case(s) fell back to keyword-only or failed!",
            report.meta.selected_cases
        );
    }

    print!("{}", render_summary_table(&report));

    if let Some(out_path) = args.out.as_deref()
        && let Err(err) = write_report_atomic_exclusive(out_path, &report)
    {
        eprintln!("error: {err}");
        return ExitCode::FAILURE;
    }

    if report.meta.error_cases > 0 {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

struct ReadOnlyStoreSnapshot {
    merge_groups: HashMap<ProjectId, BTreeSet<ProjectId>>,
    event_count: Option<usize>,
    active_memory_count: Option<usize>,
    pending_review_count: Option<usize>,
    latest_seq: Option<i64>,
}

impl ReadOnlyStoreSnapshot {
    fn open(paths: &SiltbedPaths) -> Result<Self, String> {
        let store_path = paths.store_db();
        if !store_path.exists() {
            return Ok(Self {
                merge_groups: HashMap::new(),
                event_count: None,
                active_memory_count: None,
                pending_review_count: None,
                latest_seq: None,
            });
        }
        let truth = TruthStore::open_read_only(&store_path)
            .map_err(|err| format!("failed to open truth store read-only: {err}"))?;
        let status = truth
            .store_status()
            .map_err(|err| format!("failed to read store status: {err}"))?;
        let projects = truth
            .list_projects()
            .map_err(|err| format!("failed to read project list: {err}"))?;
        let merge_groups = build_project_merge_groups(&projects);

        Ok(Self {
            merge_groups,
            event_count: Some(status.events),
            active_memory_count: Some(status.active_memories),
            pending_review_count: Some(status.pending_reviews),
            latest_seq: Some(status.latest_seq),
        })
    }

    fn read_latest_seq(paths: &SiltbedPaths) -> Result<Option<i64>, String> {
        let store_path = paths.store_db();
        if !store_path.exists() {
            return Ok(None);
        }
        let truth = TruthStore::open_read_only(&store_path)
            .map_err(|err| format!("failed to open truth store read-only: {err}"))?;
        let status = truth
            .store_status()
            .map_err(|err| format!("failed to read store status: {err}"))?;
        Ok(Some(status.latest_seq))
    }

    fn project_group(&self, project_id: &ProjectId) -> BTreeSet<ProjectId> {
        self.merge_groups
            .get(project_id)
            .cloned()
            .unwrap_or_else(|| BTreeSet::from([project_id.clone()]))
    }
}

fn build_project_merge_groups(
    projects: &[siltbed_core::api::read::ProjectSummary],
) -> HashMap<ProjectId, BTreeSet<ProjectId>> {
    let mut parent: HashMap<ProjectId, Option<ProjectId>> = HashMap::with_capacity(projects.len());
    for proj in projects {
        parent.insert(proj.project_id.clone(), proj.merged_into.clone());
    }

    let mut groups_by_root: HashMap<ProjectId, BTreeSet<ProjectId>> = HashMap::new();
    let mut root_of: HashMap<ProjectId, ProjectId> = HashMap::with_capacity(projects.len());
    for proj in projects {
        let mut current = proj.project_id.clone();
        for _ in 0..siltbed_store::MAX_MERGE_CHAIN_DEPTH {
            let Some(Some(next)) = parent.get(&current) else {
                break;
            };
            if next == &current {
                break;
            }
            current = next.clone();
        }
        groups_by_root
            .entry(current.clone())
            .or_default()
            .insert(proj.project_id.clone());
        root_of.insert(proj.project_id.clone(), current);
    }

    let mut by_member = HashMap::with_capacity(projects.len());
    for (member, root) in root_of {
        if let Some(group) = groups_by_root.get(&root) {
            by_member.insert(member, group.clone());
        }
    }
    by_member
}

enum EvalCaseError {
    Case(&'static str),
    OutdatedDaemon(ApiError),
}

fn now_unix_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_millis()).ok())
        .unwrap_or(0)
}

fn pause_retry_wait_within(retry_at_ms: Option<i64>, remaining: Duration) -> Option<Duration> {
    let retry_at_ms = retry_at_ms?;
    let wait_ms = retry_at_ms.saturating_sub(now_unix_ms()).max(0);
    let wait_dur = Duration::from_millis(u64::try_from(wait_ms).unwrap_or(u64::MAX));
    (wait_dur < remaining).then_some(wait_dur)
}

enum WarmupOutcome {
    Ready,
    Skipped,
    TimedOut,
}

async fn detect_and_warmup_embedding(
    client: &HumanClient,
    has_cases: bool,
    process_cwd: Option<&Path>,
) -> Option<String> {
    detect_and_warmup_embedding_with(
        client,
        has_cases,
        EVAL_SEMANTIC_WARMUP_TIMEOUT,
        EVAL_SEMANTIC_WARMUP_POLL,
        process_cwd,
    )
    .await
}

async fn detect_and_warmup_embedding_with(
    client: &HumanClient,
    has_cases: bool,
    timeout: Duration,
    poll_interval: Duration,
    process_cwd: Option<&Path>,
) -> Option<String> {
    let deadline = tokio::time::Instant::now() + timeout;
    let Ok(Ok(status)) = tokio::time::timeout_at(deadline, client.embedding()).await else {
        return None;
    };
    if matches!(
        status.state,
        EmbeddingState::Off | EmbeddingState::ConfigInvalid { .. }
    ) {
        return None;
    }
    let model = status.model?;
    if !has_cases {
        return Some(model);
    }

    let outcome = tokio::time::timeout_at(
        deadline,
        warmup_until_semantic_ready(
            client,
            &model,
            status.query_state,
            deadline,
            poll_interval,
            process_cwd,
        ),
    )
    .await;
    match outcome {
        Ok(WarmupOutcome::Ready | WarmupOutcome::Skipped) => {}
        Ok(WarmupOutcome::TimedOut) | Err(_) => {
            eprintln!(
                "warning: embedding model `{model}` did not report semantic=true within {}s; proceeding with evaluation",
                timeout.as_secs()
            );
        }
    }
    Some(model)
}

async fn warmup_until_semantic_ready(
    client: &HumanClient,
    model: &str,
    mut query_state: Option<EmbeddingQueryState>,
    deadline: tokio::time::Instant,
    poll_interval: Duration,
    process_cwd: Option<&Path>,
) -> WarmupOutcome {
    // Repeatedly issue a read-only global probe query until `semantic == Some(true)` or the
    // overall warmup deadline elapses so cold model loading never skews measured runs (§4.6).
    let caller_ctx = scene::collect(process_cwd, EVAL_PROVIDER_NAME, &|_| None);
    let probe_req = AgentRecallRequest {
        context: scene::collect(None, EVAL_PROVIDER_NAME, &|_| None),
        queries: vec!["siltbed warmup".to_string()],
        layer: siltbed_core::recall::RecallLayer::Refined,
        project: ReadProjectSelector::Global,
        after: None,
        before: None,
        as_of: None,
        include_current_session: false,
        limit: 1,
        cursor: None,
        caller: Some(CallerIdentity {
            cwd: caller_ctx.cwd,
            git_remote: caller_ctx.git_remote,
            git_common_dir: caller_ctx.git_common_dir,
        }),
    };

    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return WarmupOutcome::TimedOut;
        }

        match query_state {
            Some(EmbeddingQueryState::Uncalibrated) => {
                eprintln!(
                    "warning: embedding model `{model}` is uncalibrated and does not participate in semantic search"
                );
                return WarmupOutcome::Skipped;
            }
            Some(EmbeddingQueryState::Paused {
                ref reason,
                retry_at_ms,
            }) => {
                let Some(wait_dur) = pause_retry_wait_within(retry_at_ms, remaining) else {
                    eprintln!(
                        "warning: embedding query search for `{model}` is currently paused ({reason})"
                    );
                    return WarmupOutcome::Skipped;
                };
                if !wait_dur.is_zero() {
                    tokio::time::sleep(wait_dur.min(poll_interval)).await;
                    if let Ok(latest) = client.embedding().await {
                        if matches!(
                            latest.state,
                            EmbeddingState::Off | EmbeddingState::ConfigInvalid { .. }
                        ) {
                            return WarmupOutcome::Skipped;
                        }
                        query_state = latest.query_state;
                    }
                    continue;
                }
            }
            Some(EmbeddingQueryState::Ready) | None => {}
        }

        if let Ok(RecallOutcome::Ok(res)) = client.agent_recall(&probe_req).await
            && res.semantic == Some(true)
        {
            return WarmupOutcome::Ready;
        }

        if let Ok(latest) = client.embedding().await {
            if matches!(
                latest.state,
                EmbeddingState::Off | EmbeddingState::ConfigInvalid { .. }
            ) {
                return WarmupOutcome::Skipped;
            }
            query_state = latest.query_state;
            if matches!(
                query_state,
                Some(EmbeddingQueryState::Uncalibrated | EmbeddingQueryState::Paused { .. })
            ) {
                let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
                if let Some(EmbeddingQueryState::Paused { retry_at_ms, .. }) = query_state
                    && pause_retry_wait_within(retry_at_ms, rem) == Some(Duration::ZERO)
                {
                    if rem.is_zero() {
                        return WarmupOutcome::TimedOut;
                    }
                    tokio::time::sleep(rem.min(poll_interval)).await;
                }
                continue;
            }
        }

        let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
        if rem.is_zero() {
            return WarmupOutcome::TimedOut;
        }
        tokio::time::sleep(rem.min(poll_interval)).await;
    }
}

async fn run_single_case(
    client: &HumanClient,
    snapshot: &ReadOnlyStoreSnapshot,
    case: &EvalCase,
    process_cwd: Option<&Path>,
) -> Result<(EvaluatedCaseInput, bool), EvalCaseError> {
    let resolved_cwd = case.cwd.as_deref().map(|raw| {
        let p = Path::new(raw);
        if p.is_absolute() {
            p.to_path_buf()
        } else if let Some(base) = process_cwd {
            base.join(p)
        } else {
            p.to_path_buf()
        }
    });

    // Empty env closure keeps session IDs unset so `include_current_session` is never affected.
    let context = scene::collect(resolved_cwd.as_deref(), EVAL_PROVIDER_NAME, &|_| None);
    let caller_ctx = scene::collect(process_cwd, EVAL_PROVIDER_NAME, &|_| None);

    let project_selector = if case.cwd.is_some() {
        ReadProjectSelector::Current
    } else {
        ReadProjectSelector::Global
    };

    let req = AgentRecallRequest {
        context,
        queries: case.queries.clone(),
        layer: case.layer,
        project: project_selector,
        after: None,
        before: None,
        as_of: None,
        include_current_session: false,
        limit: EVAL_TOP_K,
        cursor: None,
        caller: Some(CallerIdentity {
            cwd: caller_ctx.cwd,
            git_remote: caller_ctx.git_remote,
            git_common_dir: caller_ctx.git_common_dir,
        }),
    };

    // 1 warmup run (unmeasured) followed by 5 timed runs (§3.16).
    for _ in 0..EVAL_WARMUP_RUNS {
        let warmup = execute_recall(client, &req).await?;
        if case.cwd.is_some() && warmup.project_id.is_none() {
            return Err(EvalCaseError::Case("project_not_found"));
        }
    }

    let mut latencies_ms = Vec::with_capacity(EVAL_MEASURED_RUNS);
    let mut last_result: Option<RecallResult> = None;
    let mut all_measured_semantic = true;
    for _ in 0..EVAL_MEASURED_RUNS {
        let started = Instant::now();
        let res = execute_recall(client, &req).await?;
        latencies_ms.push(started.elapsed().as_secs_f64() * 1000.0);
        if res.semantic != Some(true) {
            all_measured_semantic = false;
        }
        last_result = Some(res);
    }

    let result = last_result.ok_or(EvalCaseError::Case("no_measured_runs"))?;
    let project_scope = if case.cwd.is_some() {
        let Some(pid) = result.project_id.as_ref() else {
            return Err(EvalCaseError::Case("project_not_found"));
        };
        CaseProjectScope::ProjectGroup(snapshot.project_group(pid))
    } else {
        CaseProjectScope::Global
    };

    Ok((
        EvaluatedCaseInput {
            id: case.id.clone(),
            split: case.split,
            category: case.category,
            project_scope,
            expect: case.expect.clone(),
            related: case.related.clone(),
            hits: result.hits,
            match_quality: result.match_quality,
            latencies_ms,
        },
        all_measured_semantic,
    ))
}

async fn execute_recall(
    client: &HumanClient,
    req: &AgentRecallRequest,
) -> Result<RecallResult, EvalCaseError> {
    match client.agent_recall(req).await {
        Ok(RecallOutcome::Ok(result)) => Ok(result),
        Ok(RecallOutcome::InvalidRequest(_)) => Err(EvalCaseError::Case("invalid_request")),
        Err(err) if is_route_not_found(&err) => Err(EvalCaseError::OutdatedDaemon(err)),
        Err(err) => Err(EvalCaseError::Case(classify_api_error(&err))),
    }
}

fn classify_api_error(err: &ApiError) -> &'static str {
    match err {
        ApiError::SandboxBlocked { .. } => "sandbox_blocked",
        ApiError::DaemonUnavailable { .. } => "daemon_unavailable",
        ApiError::ClientOutdated { .. } => "client_outdated",
        ApiError::Timeout { .. } => "timeout",
        ApiError::Remote { code, .. } => match code.as_str() {
            "index_not_ready" => "index_not_ready",
            "store_corrupt" => "store_corrupt",
            "shutting_down" => "shutting_down",
            "bad_request" => "bad_request",
            _ => "remote_error",
        },
        _ => "rpc_error",
    }
}

fn filter_cases(cases: &[EvalCase], filter: EvalSplitFilter) -> (Vec<&EvalCase>, usize, usize) {
    let mut selected = Vec::new();
    let mut skipped_tune = 0usize;
    let mut skipped_holdout = 0usize;

    for case in cases {
        if filter.matches(case.split) {
            selected.push(case);
        } else {
            match case.split {
                EvalSplit::Tune => skipped_tune += 1,
                EvalSplit::Holdout => skipped_holdout += 1,
            }
        }
    }

    (selected, skipped_tune, skipped_holdout)
}

fn load_and_verify_baseline(
    path: &Path,
    loaded: &LoadedCases,
    split: EvalSplitFilter,
) -> Result<EvalReport, String> {
    let baseline = read_baseline_report(path).map_err(|err| err.to_string())?;
    if baseline.meta.cases_sha256 != loaded.sha256 {
        return Err(
            "baseline cases_sha256 does not match current cases file (refusing to compare different datasets)"
                .to_string(),
        );
    }
    if baseline.meta.split != split {
        return Err(format!(
            "baseline split ({}) does not match current split ({})",
            baseline.meta.split.as_str(),
            split.as_str()
        ));
    }
    Ok(baseline)
}

fn warn_if_cases_in_repo(path: &Path) {
    if is_in_git_repo_outside_public_example(path) {
        eprintln!(
            "warning: cases file is inside a git repository (only evals/example.jsonl is exempt); keep real user eval sets under ~/.siltbed/evals/"
        );
    }
}

fn report_load_error(err: &LoadCasesError) -> ExitCode {
    match err {
        LoadCasesError::Validation(list) => {
            for item in list {
                eprintln!("error: {item}");
            }
        }
        other => eprintln!("error: {other}"),
    }
    ExitCode::FAILURE
}

#[cfg(test)]
mod tests {
    use siltbed_core::api::memory::{RememberOutcome, RememberRequest};
    use siltbed_core::model::{Category, Lifecycle, Scope, Stance};
    use siltbed_core::trust::WriteActor;

    use super::*;

    #[test]
    fn readonly_snapshot_detects_latest_seq_change() {
        let tmp = tempfile::tempdir().expect("create temp dir");
        let paths = SiltbedPaths::from_root(tmp.path().join("s"));
        let mut truth = TruthStore::init_new(&paths).expect("init store");

        let before = ReadOnlyStoreSnapshot::open(&paths).expect("snapshot before");
        assert!(before.latest_seq.is_some());

        let req = RememberRequest {
            actor: WriteActor::Human,
            scope: Scope::Global,
            project_id: None,
            origin_project_id: None,
            lifecycle: Lifecycle::Durable,
            topic_key: Some("eval/seq-check".to_string()),
            memory_id: None,
            expected_version: None,
            supersedes_memory_id: None,
            supersede_decision: None,
            category: Category::Fact,
            stance: Stance::Affirmed,
            title: "Seq change check".to_string(),
            body: "Synthetic memory advancing latest_seq.".to_string(),
            reason: "unit test".to_string(),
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
        assert!(matches!(
            truth.remember(&req, 1_000).unwrap(),
            RememberOutcome::Written { .. }
        ));

        let after_seq = ReadOnlyStoreSnapshot::read_latest_seq(&paths).expect("seq after");
        assert_ne!(before.latest_seq, after_seq);
    }

    #[cfg(unix)]
    fn unix_now_ms() -> i64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .ok()
            .and_then(|d| i64::try_from(d.as_millis()).ok())
            .unwrap_or(0)
    }

    #[cfg(unix)]
    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn eval_warmup_caps_total_time_when_probe_blocks() {
        use std::sync::Arc;
        use std::sync::Mutex;

        use axum::routing::{get, post};
        use axum::{Json, Router};
        use siltbed_core::api::human::EmbeddingStatus;
        use siltbed_core::api::rpc::{HelloResponse, RPC_VERSION};
        use siltbed_core::model::MatchQuality;
        use tokio::sync::oneshot;

        let dir = tempfile::Builder::new()
            .prefix("sbe5a")
            .tempdir_in("/tmp")
            .unwrap();
        let paths = SiltbedPaths::from_root(dir.path().join("s"));
        std::fs::create_dir_all(paths.run_dir()).unwrap();

        let (entered_tx, entered_rx) = oneshot::channel::<()>();
        let (release_tx, release_rx) = oneshot::channel::<()>();
        let entered_slot = Arc::new(Mutex::new(Some(entered_tx)));
        let release_slot = Arc::new(Mutex::new(Some(release_rx)));

        let sock = paths.validated_daemon_socket().unwrap();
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
                "/v1/human/embedding",
                post(|| async {
                    Json(EmbeddingStatus {
                        state: EmbeddingState::Idle,
                        model: Some("multilingual-e5-small".into()),
                        dimensions: Some(384),
                        vectors_stored: 1,
                        entities_stored: 1,
                        pending_memories: 0,
                        pending_events: 0,
                        skipped_entities: 0,
                        file_bytes: 4096,
                        query_state: Some(EmbeddingQueryState::Ready),
                        remote: None,
                        reload_applied: None,
                    })
                }),
            )
            .route(
                "/v1/human/agent_recall",
                post(move || {
                    let entered = Arc::clone(&entered_slot);
                    let release = Arc::clone(&release_slot);
                    async move {
                        let tx = entered.lock().unwrap().take();
                        if let Some(tx) = tx {
                            let _ = tx.send(());
                        }
                        let rx = release.lock().unwrap().take();
                        if let Some(rx) = rx {
                            let _ = tokio::time::timeout(Duration::from_secs(5), rx).await;
                        }
                        Json(RecallOutcome::Ok(RecallResult {
                            hits: vec![],
                            match_quality: Some(MatchQuality::None),
                            next_cursor: None,
                            index_lag: 0,
                            project_id: None,
                            semantic: Some(false),
                        }))
                    }
                }),
            );

        let (stop_tx, stop_rx) = oneshot::channel::<()>();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app)
                .with_graceful_shutdown(async move {
                    let _ = stop_rx.await;
                })
                .await;
        });

        let client = HumanClient::new(paths);
        let started = Instant::now();
        let model = tokio::time::timeout(
            Duration::from_secs(2),
            detect_and_warmup_embedding_with(
                &client,
                true,
                Duration::from_millis(180),
                Duration::from_millis(30),
                None,
            ),
        )
        .await
        .expect("warmup must respect total timeout even when probe blocks");
        let elapsed = started.elapsed();

        assert_eq!(model.as_deref(), Some("multilingual-e5-small"));
        assert!(
            entered_rx.await.is_ok(),
            "probe must have reached the handler"
        );
        assert!(
            elapsed < Duration::from_secs(1),
            "warmup exceeded total timeout cap: {elapsed:?}"
        );

        let _ = release_tx.send(());
        let _ = stop_tx.send(());
        server.await.unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn eval_warmup_waits_for_recoverable_pause_and_skips_uncalibrated_or_long_pause() {
        use std::sync::Arc;
        use std::sync::Mutex;
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        use axum::routing::{get, post};
        use axum::{Json, Router};
        use siltbed_core::api::human::EmbeddingStatus;
        use siltbed_core::api::rpc::{HelloResponse, RPC_VERSION};
        use siltbed_core::model::MatchQuality;
        use tokio::sync::oneshot;

        let dir = tempfile::Builder::new()
            .prefix("sbe5b")
            .tempdir_in("/tmp")
            .unwrap();
        let paths = SiltbedPaths::from_root(dir.path().join("s"));
        std::fs::create_dir_all(paths.run_dir()).unwrap();

        let retry_at = unix_now_ms() + 140;
        let query_state = Arc::new(Mutex::new(Some(EmbeddingQueryState::Paused {
            reason: "runtime_error".into(),
            retry_at_ms: Some(retry_at),
        })));
        let semantic_ready = Arc::new(AtomicBool::new(false));
        let probe_calls = Arc::new(AtomicUsize::new(0));
        let saw_semantic_true = Arc::new(AtomicBool::new(false));

        let qs_emb = Arc::clone(&query_state);
        let ready_emb = Arc::clone(&semantic_ready);
        let probes_rec = Arc::clone(&probe_calls);
        let ready_rec = Arc::clone(&semantic_ready);
        let saw_rec = Arc::clone(&saw_semantic_true);

        let sock = paths.validated_daemon_socket().unwrap();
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
                "/v1/human/embedding",
                post(move || {
                    let qs_lock = Arc::clone(&qs_emb);
                    let ready_flag = Arc::clone(&ready_emb);
                    async move {
                        let mut guard = qs_lock.lock().unwrap();
                        if let Some(EmbeddingQueryState::Paused {
                            retry_at_ms: Some(ts),
                            ..
                        }) = *guard
                            && unix_now_ms() >= ts
                        {
                            *guard = Some(EmbeddingQueryState::Ready);
                            ready_flag.store(true, Ordering::SeqCst);
                        }
                        let qs = guard.clone();
                        Json(EmbeddingStatus {
                            state: EmbeddingState::Idle,
                            model: Some("multilingual-e5-small".into()),
                            dimensions: Some(384),
                            vectors_stored: 1,
                            entities_stored: 1,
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
                "/v1/human/agent_recall",
                post(move || {
                    let probes = Arc::clone(&probes_rec);
                    let ready = Arc::clone(&ready_rec);
                    let saw = Arc::clone(&saw_rec);
                    async move {
                        probes.fetch_add(1, Ordering::SeqCst);
                        let is_ready = ready.load(Ordering::SeqCst);
                        if is_ready {
                            saw.store(true, Ordering::SeqCst);
                        }
                        Json(RecallOutcome::Ok(RecallResult {
                            hits: vec![],
                            match_quality: Some(MatchQuality::None),
                            next_cursor: None,
                            index_lag: 0,
                            project_id: None,
                            semantic: Some(is_ready),
                        }))
                    }
                }),
            );

        let (stop_tx, stop_rx) = oneshot::channel::<()>();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app)
                .with_graceful_shutdown(async move {
                    let _ = stop_rx.await;
                })
                .await;
        });

        let client = HumanClient::new(paths);

        // 1. Paused with retry inside budget (140 ms < 2 s): must keep waiting and reach semantic=true.
        let m1 = detect_and_warmup_embedding_with(
            &client,
            true,
            Duration::from_secs(2),
            Duration::from_millis(25),
            None,
        )
        .await;
        assert_eq!(m1.as_deref(), Some("multilingual-e5-small"));
        assert!(
            saw_semantic_true.load(Ordering::SeqCst),
            "warmup must wait through a pause whose retry_at_ms falls within the budget"
        );
        assert!(probe_calls.load(Ordering::SeqCst) >= 1);

        // 2. Paused with retry BEYOND budget (60 s > 500 ms): skip promptly without probing.
        let calls_before_long = probe_calls.load(Ordering::SeqCst);
        *query_state.lock().unwrap() = Some(EmbeddingQueryState::Paused {
            reason: "runtime_error".into(),
            retry_at_ms: Some(unix_now_ms() + 60_000),
        });
        let started_long = Instant::now();
        let m2 = detect_and_warmup_embedding_with(
            &client,
            true,
            Duration::from_millis(500),
            Duration::from_millis(25),
            None,
        )
        .await;
        assert_eq!(m2.as_deref(), Some("multilingual-e5-small"));
        assert!(started_long.elapsed() < Duration::from_millis(300));
        assert_eq!(probe_calls.load(Ordering::SeqCst), calls_before_long);

        // 3. Uncalibrated model: skip immediately without probing.
        *query_state.lock().unwrap() = Some(EmbeddingQueryState::Uncalibrated);
        let started_uncal = Instant::now();
        let m3 = detect_and_warmup_embedding_with(
            &client,
            true,
            Duration::from_secs(2),
            Duration::from_millis(25),
            None,
        )
        .await;
        assert_eq!(m3.as_deref(), Some("multilingual-e5-small"));
        assert!(started_uncal.elapsed() < Duration::from_millis(300));
        assert_eq!(probe_calls.load(Ordering::SeqCst), calls_before_long);

        let _ = stop_tx.send(());
        server.await.unwrap();
    }
}
