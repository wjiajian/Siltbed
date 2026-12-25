//! Evaluation report serialization, baseline comparison, terminal tables, and atomic 0600 output (§3.16).
//!
//! By design, no field in [`EvalReport`] carries query strings, titles, snippets, or paths from
//! case inputs, making every JSON report and rendered table safe to share.

use std::fmt::Write as _;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};
use siltbed_core::model::MatchQuality;
use thiserror::Error;

use crate::eval::cases::{EvalCategory, EvalSplit, EvalSplitFilter};
use crate::eval::metrics::{BaselineDiff, EvalMetricsReport, MetricDelta, MetricSummary};

/// Schema version embedded in serialized evaluation reports.
pub const EVAL_REPORT_VERSION: u32 = 1;

/// Maximum byte size accepted when reading a `--baseline` JSON report (16 MiB).
pub const MAX_BASELINE_FILE_BYTES: usize = 16 * 1024 * 1024;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(1);

/// Metadata recorded in every evaluation report (§3.16).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvalReportMeta {
    pub report_version: u32,
    pub cases_sha256: String,
    pub split: EvalSplitFilter,
    pub total_cases_in_file: usize,
    pub selected_cases: usize,
    pub skipped_cases: usize,
    pub evaluated_cases: usize,
    pub error_cases: usize,
    pub silt_version: String,
    pub daemon_version: String,
    pub tokenizer_version: u32,
    pub index_render_version: u32,
    pub store_schema_version: u32,
    pub sqlite_version: String,
    pub event_count: Option<usize>,
    pub active_memory_count: Option<usize>,
    pub pending_review_count: Option<usize>,
    #[serde(default)]
    pub corpus_changed_during_eval: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub corpus_latest_seq_before: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub corpus_latest_seq_after: Option<i64>,
    pub warmup_runs: usize,
    pub measured_runs: usize,
    pub top_k: usize,
    /// Enabled embedding model name during the run, if any (§4.6).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub embedding_model: Option<String>,
    /// Number of cases whose measured runs all used semantic merge (`semantic = true`, §4.6).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub semantic_cases: Option<usize>,
}

/// Content-free per-case result included in the report (§3.16).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CaseReportEntry {
    pub id: String,
    pub split: EvalSplit,
    pub category: EvalCategory,
    pub hit_count: usize,
    pub first_expected_rank: Option<usize>,
    pub match_quality: Option<MatchQuality>,
    pub expected_hits_top5: usize,
    pub related_hits_top5: usize,
    pub noise_hits_top5: usize,
    pub wrong_project_hits: usize,
    pub p95_latency_ms: Option<f64>,
}

/// Content-free record of a case that failed during evaluation (e.g. unresolved `Current` project).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CaseErrorEntry {
    pub id: String,
    pub split: EvalSplit,
    pub category: EvalCategory,
    pub error_code: String,
}

/// Complete JSON-serializable evaluation report (§3.16).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EvalReport {
    pub meta: EvalReportMeta,
    pub metrics: EvalMetricsReport,
    pub cases: Vec<CaseReportEntry>,
    pub errors: Vec<CaseErrorEntry>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub baseline_diff: Option<BaselineDiff>,
}

/// Errors raised while reading a baseline report or writing an output report.
#[derive(Debug, Error)]
pub enum ReportIoError {
    #[error("output file already exists (refusing to overwrite): {0}")]
    OutputAlreadyExists(PathBuf),
    #[error("baseline report is not a regular file")]
    BaselineNotRegularFile,
    #[error("baseline report exceeds maximum size of {MAX_BASELINE_FILE_BYTES} bytes")]
    BaselineTooLarge,
    #[error("baseline report is not valid JSON")]
    BaselineInvalidJson,
    #[error("unsupported baseline report version {found} (expected {EVAL_REPORT_VERSION})")]
    UnsupportedReportVersion { found: u32 },
    #[error("failed to serialize report JSON")]
    SerializeFailed,
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),
}

/// Fail early if `--out` already exists (including symlinks or directories).
pub fn check_output_path_available(path: &Path) -> Result<(), ReportIoError> {
    match fs::symlink_metadata(path) {
        Ok(_) => Err(ReportIoError::OutputAlreadyExists(path.to_path_buf())),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(ReportIoError::Io(err)),
    }
}

/// Read and parse a previously generated JSON report for `--baseline` comparison.
pub fn read_baseline_report(path: &Path) -> Result<EvalReport, ReportIoError> {
    let meta = fs::metadata(path)?;
    if !meta.file_type().is_file() {
        return Err(ReportIoError::BaselineNotRegularFile);
    }
    if meta.len() > MAX_BASELINE_FILE_BYTES as u64 {
        return Err(ReportIoError::BaselineTooLarge);
    }

    let file = File::open(path)?;
    let mut bytes = Vec::new();
    file.take((MAX_BASELINE_FILE_BYTES + 1) as u64)
        .read_to_end(&mut bytes)?;
    if bytes.len() > MAX_BASELINE_FILE_BYTES {
        return Err(ReportIoError::BaselineTooLarge);
    }

    let report: EvalReport =
        serde_json::from_slice(&bytes).map_err(|_| ReportIoError::BaselineInvalidJson)?;
    if report.meta.report_version != EVAL_REPORT_VERSION {
        return Err(ReportIoError::UnsupportedReportVersion {
            found: report.meta.report_version,
        });
    }
    Ok(report)
}

struct TempFileGuard(Option<PathBuf>);

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            let _ = fs::remove_file(path);
        }
    }
}

/// Atomically write `report` as pretty JSON with mode `0600` via a same-directory temporary file,
/// refusing to overwrite if `path` already exists.
pub fn write_report_atomic_exclusive(
    path: &Path,
    report: &EvalReport,
) -> Result<(), ReportIoError> {
    check_output_path_available(path)?;

    let mut json = serde_json::to_vec_pretty(report).map_err(|_| ReportIoError::SerializeFailed)?;
    json.push(b'\n');

    let parent = match path.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir,
        _ => Path::new("."),
    };
    let pid = std::process::id();

    let (mut tmp_file, tmp_path) = loop {
        let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let candidate = parent.join(format!(".silt-eval-report.{pid}.{seq}.tmp"));
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        match opts.open(&candidate) {
            Ok(file) => break (file, candidate),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
            Err(err) => return Err(ReportIoError::Io(err)),
        }
    };

    let mut guard = TempFileGuard(Some(tmp_path.clone()));

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&tmp_path, fs::Permissions::from_mode(0o600))?;
    }

    tmp_file.write_all(&json)?;
    tmp_file.sync_all()?;
    drop(tmp_file);

    // `hard_link` atomically fails with `AlreadyExists` if another process created `path`,
    // giving non-clobbering atomic placement; unlink the temp name immediately after.
    match fs::hard_link(&tmp_path, path) {
        Ok(()) => {
            let _ = fs::remove_file(&tmp_path);
            guard.0 = None;
            Ok(())
        }
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
            Err(ReportIoError::OutputAlreadyExists(path.to_path_buf()))
        }
        Err(err) if err.kind() == io::ErrorKind::Unsupported => {
            check_output_path_available(path)?;
            fs::rename(&tmp_path, path)?;
            guard.0 = None;
            Ok(())
        }
        Err(err) => Err(ReportIoError::Io(err)),
    }
}

/// Render the human-readable evaluation summary table (no query text, titles, or snippets).
pub fn render_summary_table(report: &EvalReport) -> String {
    let mut out = String::new();
    let m = &report.meta;
    let _ = writeln!(
        out,
        "silt eval summary (split={}, cases_sha256={})",
        m.split.as_str(),
        m.cases_sha256
    );
    let _ = writeln!(
        out,
        "  versions:  silt={} daemon={} tokenizer={} index_render={} schema={} sqlite={}",
        m.silt_version,
        m.daemon_version,
        m.tokenizer_version,
        m.index_render_version,
        m.store_schema_version,
        m.sqlite_version
    );
    let _ = writeln!(
        out,
        "  corpus:    events={} active_memories={} pending_reviews={}",
        fmt_opt_usize(m.event_count),
        fmt_opt_usize(m.active_memory_count),
        fmt_opt_usize(m.pending_review_count)
    );
    if m.corpus_changed_during_eval {
        let _ = writeln!(
            out,
            "  notice:    corpus changed during evaluation (latest_seq {} -> {})",
            fmt_opt_i64(m.corpus_latest_seq_before),
            fmt_opt_i64(m.corpus_latest_seq_after)
        );
    }
    let _ = writeln!(
        out,
        "  counts:    total={} selected={} skipped={} evaluated={} errors={}",
        m.total_cases_in_file, m.selected_cases, m.skipped_cases, m.evaluated_cases, m.error_cases
    );
    if let Some(model) = m.embedding_model.as_deref() {
        let merged = m.semantic_cases.unwrap_or(0);
        let _ = writeln!(
            out,
            "  embedding: model={model} semantic_merged={merged}/{}",
            m.selected_cases
        );
        if merged != m.selected_cases {
            let _ = writeln!(
                out,
                "  WARNING:   only {merged}/{} case(s) merged semantic vectors; remaining case(s) used keyword-only or failed!",
                m.selected_cases
            );
        }
    }
    out.push('\n');

    write_table_header(&mut out);
    write_summary_row(&mut out, "overall", &report.metrics.overall);

    if !report.metrics.by_split.is_empty() {
        out.push_str(&"-".repeat(106));
        out.push('\n');
        for (split, summary) in &report.metrics.by_split {
            write_summary_row(&mut out, &format!("split:{}", split.as_str()), summary);
        }
    }

    if !report.metrics.by_category.is_empty() {
        out.push_str(&"-".repeat(106));
        out.push('\n');
        for (cat, summary) in &report.metrics.by_category {
            write_summary_row(&mut out, &format!("cat:{}", cat.as_str()), summary);
        }
    }

    if !report.errors.is_empty() {
        out.push('\n');
        let _ = writeln!(out, "Case errors ({}):", report.errors.len());
        for err in &report.errors {
            let _ = writeln!(
                out,
                "  {} [{} / {}]: {}",
                err.id,
                err.split.as_str(),
                err.category.as_str(),
                err.error_code
            );
        }
    }

    if let Some(diff) = report.baseline_diff.as_ref() {
        out.push('\n');
        out.push_str(&render_baseline_diff_table(diff));
    }

    out
}

/// Format a warning when `--baseline` compares different sets of successfully scored cases.
pub fn format_scored_case_mismatch_warning(diff: &BaselineDiff) -> Option<String> {
    if diff.scored_only_in_current.is_empty() && diff.scored_only_in_baseline.is_empty() {
        return None;
    }
    let mut parts = Vec::new();
    if !diff.scored_only_in_current.is_empty() {
        parts.push(format!(
            "only in current: {}",
            diff.scored_only_in_current.join(", ")
        ));
    }
    if !diff.scored_only_in_baseline.is_empty() {
        parts.push(format!(
            "only in baseline: {}",
            diff.scored_only_in_baseline.join(", ")
        ));
    }
    Some(format!(
        "warning: baseline comparison uses different scored cases ({})",
        parts.join("; ")
    ))
}

/// Render a signed difference table comparing current metrics against a baseline report.
pub fn render_baseline_diff_table(diff: &BaselineDiff) -> String {
    let mut out = String::new();
    out.push_str("Baseline diff (current - baseline):\n");
    if let Some(warning) = format_scored_case_mismatch_warning(diff) {
        let _ = writeln!(out, "{warning}");
    }
    let _ = writeln!(
        out,
        "{:<22} {:>8} {:>8} {:>8} {:>8} {:>10} {:>10} {:>10} {:>10}",
        "group", "R@5", "MRR", "Focus", "Noise", "Abstain", "FalseAbst", "WrongProj", "P95(ms)"
    );
    out.push_str(&"-".repeat(102));
    out.push('\n');

    write_delta_row(&mut out, "overall", &diff.overall);
    for (split, delta) in &diff.by_split {
        write_delta_row(&mut out, &format!("split:{}", split.as_str()), delta);
    }
    for (cat, delta) in &diff.by_category {
        write_delta_row(&mut out, &format!("cat:{}", cat.as_str()), delta);
    }
    out
}

fn write_table_header(out: &mut String) {
    let _ = writeln!(
        out,
        "{:<22} {:>4} {:>8} {:>8} {:>8} {:>8} {:>10} {:>10} {:>10} {:>10}",
        "group",
        "n",
        "R@5",
        "MRR",
        "Focus",
        "Noise",
        "Abstain",
        "FalseAbst",
        "WrongProj",
        "P95(ms)"
    );
    out.push_str(&"-".repeat(106));
    out.push('\n');
}

fn write_summary_row(out: &mut String, label: &str, s: &MetricSummary) {
    let _ = writeln!(
        out,
        "{:<22} {:>4} {:>8} {:>8} {:>8} {:>8} {:>10} {:>10} {:>10} {:>10}",
        label,
        s.evaluated_cases,
        fmt_ratio(s.recall_at_5),
        fmt_ratio(s.mrr),
        fmt_ratio(s.focus),
        fmt_ratio(s.noise),
        fmt_ratio(s.abstention),
        fmt_ratio(s.false_abstention),
        fmt_ratio(s.wrong_project),
        fmt_ms(s.p95_latency_ms),
    );
}

fn write_delta_row(out: &mut String, label: &str, d: &MetricDelta) {
    let _ = writeln!(
        out,
        "{:<22} {:>8} {:>8} {:>8} {:>8} {:>10} {:>10} {:>10} {:>10}",
        label,
        fmt_signed_ratio(d.recall_at_5),
        fmt_signed_ratio(d.mrr),
        fmt_signed_ratio(d.focus),
        fmt_signed_ratio(d.noise),
        fmt_signed_ratio(d.abstention),
        fmt_signed_ratio(d.false_abstention),
        fmt_signed_ratio(d.wrong_project),
        fmt_signed_ms(d.p95_latency_ms),
    );
}

fn fmt_opt_usize(v: Option<usize>) -> String {
    v.map_or_else(|| "无".to_string(), |n| n.to_string())
}

fn fmt_opt_i64(v: Option<i64>) -> String {
    v.map_or_else(|| "无".to_string(), |n| n.to_string())
}

fn fmt_ratio(v: Option<f64>) -> String {
    v.map_or_else(|| "无".to_string(), |x| format!("{x:.4}"))
}

fn fmt_ms(v: Option<f64>) -> String {
    v.map_or_else(|| "无".to_string(), |x| format!("{x:.2}"))
}

fn fmt_signed_ratio(v: Option<f64>) -> String {
    v.map_or_else(|| "无".to_string(), |x| format!("{x:+.4}"))
}

fn fmt_signed_ms(v: Option<f64>) -> String {
    v.map_or_else(|| "无".to_string(), |x| format!("{x:+.2}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::eval::metrics::summarize_metrics;
    use std::collections::BTreeMap;

    fn sample_report(sha: &str) -> EvalReport {
        EvalReport {
            meta: EvalReportMeta {
                report_version: EVAL_REPORT_VERSION,
                cases_sha256: sha.to_string(),
                split: EvalSplitFilter::Tune,
                total_cases_in_file: 1,
                selected_cases: 1,
                skipped_cases: 0,
                evaluated_cases: 0,
                error_cases: 0,
                silt_version: "0.1.0".to_string(),
                daemon_version: "0.1.0".to_string(),
                tokenizer_version: 7,
                index_render_version: 1,
                store_schema_version: 1,
                sqlite_version: "3.51.3".to_string(),
                event_count: Some(10),
                active_memory_count: Some(5),
                pending_review_count: Some(0),
                corpus_changed_during_eval: false,
                corpus_latest_seq_before: Some(15),
                corpus_latest_seq_after: Some(15),
                warmup_runs: 1,
                measured_runs: 5,
                top_k: 10,
                embedding_model: None,
                semantic_cases: None,
            },
            metrics: EvalMetricsReport {
                overall: summarize_metrics(&[]),
                by_split: BTreeMap::new(),
                by_category: BTreeMap::new(),
            },
            cases: Vec::new(),
            errors: Vec::new(),
            baseline_diff: None,
        }
    }

    #[test]
    fn writes_0600_report_and_refuses_to_overwrite_existing_file() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("eval-report.json");
        let report = sample_report("abcd");

        write_report_atomic_exclusive(&out, &report).expect("initial write");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&out).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        let loaded = read_baseline_report(&out).expect("round-trip read");
        assert_eq!(loaded, report);

        let err = write_report_atomic_exclusive(&out, &report).expect_err("must not overwrite");
        assert!(matches!(err, ReportIoError::OutputAlreadyExists(_)));
    }

    #[test]
    fn table_renders_chinese_none_marker_when_denominators_are_zero() {
        let report = sample_report("1234");
        let table = render_summary_table(&report);
        assert!(table.contains("无"));
        assert!(table.contains("overall"));
    }

    #[test]
    fn table_renders_corpus_changed_notice_and_baseline_mismatch_warning() {
        let mut report = sample_report("5678");
        report.meta.corpus_changed_during_eval = true;
        report.meta.corpus_latest_seq_before = Some(15);
        report.meta.corpus_latest_seq_after = Some(19);
        report.baseline_diff = Some(BaselineDiff {
            overall: MetricDelta {
                recall_at_5: Some(0.1),
                mrr: None,
                focus: None,
                noise: None,
                abstention: None,
                false_abstention: None,
                wrong_project: None,
                p95_latency_ms: None,
            },
            by_split: BTreeMap::new(),
            by_category: BTreeMap::new(),
            scored_only_in_current: vec!["case-new".to_string()],
            scored_only_in_baseline: vec!["case-old".to_string()],
        });

        let table = render_summary_table(&report);
        assert!(table.contains("corpus changed during evaluation (latest_seq 15 -> 19)"));
        assert!(table.contains("warning: baseline comparison uses different scored cases"));
        assert!(table.contains("only in current: case-new"));
        assert!(table.contains("only in baseline: case-old"));
        assert!(table.contains("+0.1000"));
    }

    #[test]
    fn table_renders_embedding_model_and_warns_when_semantic_cases_differ_from_selected() {
        let mut report = sample_report("9999");
        report.meta.selected_cases = 5;
        report.meta.evaluated_cases = 5;
        report.meta.embedding_model = Some("multilingual-e5-small".to_string());
        report.meta.semantic_cases = Some(5);

        let all_ok = render_summary_table(&report);
        assert!(all_ok.contains("embedding: model=multilingual-e5-small semantic_merged=5/5"));
        assert!(!all_ok.contains("WARNING:"));

        report.meta.semantic_cases = Some(3);
        let partial = render_summary_table(&report);
        assert!(partial.contains("embedding: model=multilingual-e5-small semantic_merged=3/5"));
        assert!(partial.contains("WARNING:"));
    }
}
