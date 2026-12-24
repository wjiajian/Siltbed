//! Pure retrieval evaluation metrics and baseline diff calculation (§3.16).
//!
//! Performs zero I/O so every metric rule is deterministic and directly unit-testable.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use siltbed_core::api::search::{RecallHit, RecallHitItem};
use siltbed_core::ids::ProjectId;
use siltbed_core::model::{MatchQuality, Scope};

use crate::eval::cases::{EvalCategory, EvalSplit, ExpectedTarget};

/// Number of top hits requested and inspected for MRR & Wrong-Project (§3.16).
pub const EVAL_TOP_K: usize = 10;

/// Cutoff for Recall@5, Focus, and Noise (§3.16).
pub const EVAL_FOCUS_NOISE_K: usize = 5;

/// Number of unmeasured warmup requests per case (§3.16).
pub const EVAL_WARMUP_RUNS: usize = 1;

/// Number of timed measurement requests per case (§3.16).
pub const EVAL_MEASURED_RUNS: usize = 5;

/// Expected project visibility for one evaluated case.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CaseProjectScope {
    /// Global-only query (`cwd` omitted): only `Scope::Global` memories are in-scope.
    Global,
    /// Project query (`cwd` resolved): global memories plus items belonging to any project ID
    /// in this merge group are in-scope.
    ProjectGroup(BTreeSet<ProjectId>),
}

/// Raw result collected from running one evaluation case, ready for pure scoring.
#[derive(Debug, Clone)]
pub struct EvaluatedCaseInput {
    pub id: String,
    pub split: EvalSplit,
    pub category: EvalCategory,
    pub project_scope: CaseProjectScope,
    pub expect: Vec<ExpectedTarget>,
    pub related: Vec<ExpectedTarget>,
    pub hits: Vec<RecallHit>,
    pub match_quality: Option<MatchQuality>,
    pub latencies_ms: Vec<f64>,
}

/// Per-case sanitized scoring result (never stores queries, titles, or snippets).
#[derive(Debug, Clone, PartialEq)]
pub struct CaseMetrics {
    pub id: String,
    pub split: EvalSplit,
    pub category: EvalCategory,
    pub hit_count_top10: usize,
    pub hit_count_top5: usize,
    pub match_quality: Option<MatchQuality>,
    pub first_expected_rank: Option<usize>,
    pub hit_expected_in_top5: bool,
    pub mrr_contribution: f64,
    pub focus_contribution: f64,
    pub expected_hits_top5: usize,
    pub related_hits_top5: usize,
    pub noise_hits_top5: usize,
    pub wrong_project_hits_top10: usize,
    pub latencies_ms: Vec<f64>,
}

/// Aggregated metrics for one group (overall, one split, or one category).
///
/// Any metric whose denominator is 0 is represented as `None` (rendered as `无`, never 0 or 1).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MetricSummary {
    pub evaluated_cases: usize,
    pub positive_cases: usize,
    pub negative_cases: usize,
    pub top5_hits_total: usize,
    pub top10_hits_total: usize,
    pub latency_sample_count: usize,
    pub recall_at_5: Option<f64>,
    pub mrr: Option<f64>,
    pub focus: Option<f64>,
    pub noise: Option<f64>,
    pub abstention: Option<f64>,
    pub false_abstention: Option<f64>,
    pub wrong_project: Option<f64>,
    pub p95_latency_ms: Option<f64>,
}

/// Complete aggregated metric tables across overall, split, and category breakdowns.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EvalMetricsReport {
    pub overall: MetricSummary,
    pub by_split: BTreeMap<EvalSplit, MetricSummary>,
    pub by_category: BTreeMap<EvalCategory, MetricSummary>,
}

/// Signed per-metric difference (`current - baseline`). `None` if either side has denominator 0.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MetricDelta {
    pub recall_at_5: Option<f64>,
    pub mrr: Option<f64>,
    pub focus: Option<f64>,
    pub noise: Option<f64>,
    pub abstention: Option<f64>,
    pub false_abstention: Option<f64>,
    pub wrong_project: Option<f64>,
    pub p95_latency_ms: Option<f64>,
}

/// Baseline comparison across overall, split, and category slices.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BaselineDiff {
    pub overall: MetricDelta,
    pub by_split: BTreeMap<EvalSplit, MetricDelta>,
    pub by_category: BTreeMap<EvalCategory, MetricDelta>,
    /// Scored case IDs present in the current run but absent from the baseline run.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub scored_only_in_current: Vec<String>,
    /// Scored case IDs present in the baseline run but absent from the current run.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub scored_only_in_baseline: Vec<String>,
}

/// Normalize text for `{"contains": ...}` matching: ignore case and remove all whitespace (§3.16).
pub fn normalize_for_contains(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        if !ch.is_whitespace() {
            for lower in ch.to_lowercase() {
                out.push(lower);
            }
        }
    }
    out
}

/// Returns `true` if `hit` satisfies `target` (§3.16).
pub fn hit_matches_target(hit: &RecallHit, target: &ExpectedTarget) -> bool {
    match target {
        ExpectedTarget::Memory(id) => matches!(
            &hit.item,
            RecallHitItem::Memory(mem) if mem.memory_id.as_str() == id
        ),
        ExpectedTarget::Event(id) => matches!(
            &hit.item,
            RecallHitItem::Event(ev) if ev.event_id.as_str() == id
        ),
        ExpectedTarget::Contains(needle) => {
            let norm_needle = normalize_for_contains(needle);
            if norm_needle.is_empty() {
                return false;
            }
            match &hit.item {
                RecallHitItem::Memory(mem) => {
                    normalize_for_contains(&mem.title).contains(&norm_needle)
                        || normalize_for_contains(&mem.snippet.text).contains(&norm_needle)
                }
                RecallHitItem::Event(ev) => {
                    normalize_for_contains(&ev.snippet.text).contains(&norm_needle)
                }
            }
        }
    }
}

/// Returns `true` if `hit` belongs to a project outside the case's own project and global scope (§3.16).
pub fn is_wrong_project_hit(hit: &RecallHit, scope: &CaseProjectScope) -> bool {
    match &hit.item {
        RecallHitItem::Memory(mem) => {
            if mem.scope == Scope::Global && mem.project_id.is_none() {
                return false;
            }
            match (scope, mem.project_id.as_ref()) {
                (CaseProjectScope::ProjectGroup(allowed), Some(pid)) => !allowed.contains(pid),
                _ => true,
            }
        }
        RecallHitItem::Event(ev) => match scope {
            CaseProjectScope::Global => true,
            CaseProjectScope::ProjectGroup(allowed) => !ev.sessions.iter().any(|sess| {
                sess.project_id
                    .as_ref()
                    .is_some_and(|pid| allowed.contains(pid))
            }),
        },
    }
}

/// Compute the nearest-rank 95th percentile of `samples`, or `None` when no finite samples exist.
pub fn percentile_p95(samples: &[f64]) -> Option<f64> {
    let mut sorted: Vec<f64> = samples.iter().copied().filter(|v| v.is_finite()).collect();
    if sorted.is_empty() {
        return None;
    }
    sorted.sort_by(f64::total_cmp);
    let n = sorted.len();
    let rank_1_based = (n.saturating_mul(95)).div_ceil(100).max(1);
    let idx = rank_1_based.saturating_sub(1).min(n - 1);
    sorted.get(idx).copied()
}

/// Score a single completed case against its `expect`, `related`, and project scope (§3.16).
#[allow(clippy::cast_precision_loss)]
pub fn evaluate_case(input: &EvaluatedCaseInput) -> CaseMetrics {
    let top10 = input
        .hits
        .get(..input.hits.len().min(EVAL_TOP_K))
        .unwrap_or(&[]);
    let top5 = top10
        .get(..top10.len().min(EVAL_FOCUS_NOISE_K))
        .unwrap_or(&[]);

    let mut first_expected_rank = None;
    let mut wrong_project_hits_top10 = 0usize;

    for (idx, hit) in top10.iter().enumerate() {
        let is_expected = matches_any(hit, &input.expect);
        if is_expected && first_expected_rank.is_none() {
            first_expected_rank = Some(idx + 1);
        }
        if is_wrong_project_hit(hit, &input.project_scope) {
            wrong_project_hits_top10 += 1;
        }
    }

    let mut expected_hits_top5 = 0usize;
    let mut related_hits_top5 = 0usize;
    let mut noise_hits_top5 = 0usize;
    let mut expected_chars_top5 = 0usize;
    let mut total_chars_top5 = 0usize;

    for hit in top5 {
        let snippet_chars = hit_snippet_chars(hit);
        total_chars_top5 = total_chars_top5.saturating_add(snippet_chars);

        if matches_any(hit, &input.expect) {
            expected_hits_top5 += 1;
            expected_chars_top5 = expected_chars_top5.saturating_add(snippet_chars);
        } else if matches_any(hit, &input.related) {
            related_hits_top5 += 1;
        } else {
            noise_hits_top5 += 1;
        }
    }

    let hit_expected_in_top5 = first_expected_rank.is_some_and(|r| r <= EVAL_FOCUS_NOISE_K);
    let mrr_contribution = first_expected_rank.map_or(0.0, |r| 1.0 / (r as f64));
    let focus_contribution = if total_chars_top5 == 0 {
        0.0
    } else {
        (expected_chars_top5 as f64) / (total_chars_top5 as f64)
    };

    CaseMetrics {
        id: input.id.clone(),
        split: input.split,
        category: input.category,
        hit_count_top10: top10.len(),
        hit_count_top5: top5.len(),
        match_quality: input.match_quality,
        first_expected_rank,
        hit_expected_in_top5,
        mrr_contribution,
        focus_contribution,
        expected_hits_top5,
        related_hits_top5,
        noise_hits_top5,
        wrong_project_hits_top10,
        latencies_ms: input.latencies_ms.clone(),
    }
}

/// Aggregate all §3.16 metrics over a slice of scored cases.
#[allow(clippy::cast_precision_loss)]
pub fn summarize_metrics(cases: &[CaseMetrics]) -> MetricSummary {
    let mut positive_cases = 0usize;
    let mut negative_cases = 0usize;
    let mut recall5_hits = 0usize;
    let mut mrr_sum = 0.0_f64;
    let mut focus_sum = 0.0_f64;
    let mut noise_hits_total = 0usize;
    let mut top5_hits_total = 0usize;
    let mut abstention_hits = 0usize;
    let mut false_abstention_hits = 0usize;
    let mut wrong_project_total = 0usize;
    let mut top10_hits_total = 0usize;
    let mut all_latencies = Vec::new();

    for case in cases {
        if case.category.is_negative() {
            negative_cases += 1;
            if case.hit_count_top10 == 0 {
                abstention_hits += 1;
            }
        } else {
            positive_cases += 1;
            if case.hit_expected_in_top5 {
                recall5_hits += 1;
            }
            mrr_sum += case.mrr_contribution;
            focus_sum += case.focus_contribution;
            if case.hit_count_top10 == 0 {
                false_abstention_hits += 1;
            }
        }

        top5_hits_total += case.hit_count_top5;
        noise_hits_total += case.noise_hits_top5;
        top10_hits_total += case.hit_count_top10;
        wrong_project_total += case.wrong_project_hits_top10;
        all_latencies.extend(case.latencies_ms.iter().copied());
    }

    let ratio = |num: usize, den: usize| -> Option<f64> {
        if den == 0 {
            None
        } else {
            Some((num as f64) / (den as f64))
        }
    };

    let avg = |sum: f64, den: usize| -> Option<f64> {
        if den == 0 {
            None
        } else {
            Some(sum / (den as f64))
        }
    };

    let p95_latency_ms = percentile_p95(&all_latencies);

    MetricSummary {
        evaluated_cases: cases.len(),
        positive_cases,
        negative_cases,
        top5_hits_total,
        top10_hits_total,
        latency_sample_count: all_latencies.len(),
        recall_at_5: ratio(recall5_hits, positive_cases),
        mrr: avg(mrr_sum, positive_cases),
        focus: avg(focus_sum, positive_cases),
        noise: ratio(noise_hits_total, top5_hits_total),
        abstention: ratio(abstention_hits, negative_cases),
        false_abstention: ratio(false_abstention_hits, positive_cases),
        wrong_project: ratio(wrong_project_total, top10_hits_total),
        p95_latency_ms,
    }
}

/// Produce overall, per-split, and per-category metric tables (§3.16).
pub fn aggregate_report_metrics(cases: &[CaseMetrics]) -> EvalMetricsReport {
    let overall = summarize_metrics(cases);

    let mut by_split_groups: BTreeMap<EvalSplit, Vec<CaseMetrics>> = BTreeMap::new();
    let mut by_cat_groups: BTreeMap<EvalCategory, Vec<CaseMetrics>> = BTreeMap::new();
    for case in cases {
        by_split_groups
            .entry(case.split)
            .or_default()
            .push(case.clone());
        by_cat_groups
            .entry(case.category)
            .or_default()
            .push(case.clone());
    }

    let by_split = by_split_groups
        .into_iter()
        .map(|(split, items)| (split, summarize_metrics(&items)))
        .collect();
    let by_category = by_cat_groups
        .into_iter()
        .map(|(cat, items)| (cat, summarize_metrics(&items)))
        .collect();

    EvalMetricsReport {
        overall,
        by_split,
        by_category,
    }
}

/// Compute signed metric differences (`current - baseline`).
pub fn compute_metric_delta(current: &MetricSummary, baseline: &MetricSummary) -> MetricDelta {
    let sub = |a: Option<f64>, b: Option<f64>| match (a, b) {
        (Some(x), Some(y)) => Some(x - y),
        _ => None,
    };
    MetricDelta {
        recall_at_5: sub(current.recall_at_5, baseline.recall_at_5),
        mrr: sub(current.mrr, baseline.mrr),
        focus: sub(current.focus, baseline.focus),
        noise: sub(current.noise, baseline.noise),
        abstention: sub(current.abstention, baseline.abstention),
        false_abstention: sub(current.false_abstention, baseline.false_abstention),
        wrong_project: sub(current.wrong_project, baseline.wrong_project),
        p95_latency_ms: sub(current.p95_latency_ms, baseline.p95_latency_ms),
    }
}

/// Compute baseline comparison across overall, split, and category breakdowns.
pub fn compute_baseline_diff(
    current: &EvalMetricsReport,
    current_scored_ids: &BTreeSet<String>,
    baseline: &EvalMetricsReport,
    baseline_scored_ids: &BTreeSet<String>,
) -> BaselineDiff {
    let overall = compute_metric_delta(&current.overall, &baseline.overall);

    let empty = summarize_metrics(&[]);
    let mut splits = BTreeSet::new();
    splits.extend(current.by_split.keys().copied());
    splits.extend(baseline.by_split.keys().copied());
    let by_split = splits
        .into_iter()
        .map(|split| {
            let cur = current.by_split.get(&split).unwrap_or(&empty);
            let base = baseline.by_split.get(&split).unwrap_or(&empty);
            (split, compute_metric_delta(cur, base))
        })
        .collect();

    let mut categories = BTreeSet::new();
    categories.extend(current.by_category.keys().copied());
    categories.extend(baseline.by_category.keys().copied());
    let by_category = categories
        .into_iter()
        .map(|cat| {
            let cur = current.by_category.get(&cat).unwrap_or(&empty);
            let base = baseline.by_category.get(&cat).unwrap_or(&empty);
            (cat, compute_metric_delta(cur, base))
        })
        .collect();

    let scored_only_in_current = current_scored_ids
        .difference(baseline_scored_ids)
        .cloned()
        .collect();
    let scored_only_in_baseline = baseline_scored_ids
        .difference(current_scored_ids)
        .cloned()
        .collect();

    BaselineDiff {
        overall,
        by_split,
        by_category,
        scored_only_in_current,
        scored_only_in_baseline,
    }
}

fn matches_any(hit: &RecallHit, targets: &[ExpectedTarget]) -> bool {
    targets.iter().any(|t| hit_matches_target(hit, t))
}

fn hit_snippet_chars(hit: &RecallHit) -> usize {
    match &hit.item {
        RecallHitItem::Memory(m) => m.snippet.text.chars().count(),
        RecallHitItem::Event(e) => e.snippet.text.chars().count(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use siltbed_core::api::search::{EventHit, EventSessionRef, MemoryHit};
    use siltbed_core::ids::{EventId, MemoryId, SessionId, VersionId};
    use siltbed_core::model::{
        AuthorKind, Category, EffectiveBasis, HeadState, Lifecycle, Stance, TranscriptRole,
    };
    use siltbed_core::recall::{RecallTrustTier, Snippet};

    fn mem_hit(id: &str, project_id: Option<&str>, title: &str, snippet: &str) -> RecallHit {
        let scope = if project_id.is_some() {
            Scope::Project
        } else {
            Scope::Global
        };
        RecallHit {
            item: RecallHitItem::Memory(MemoryHit {
                memory_id: MemoryId::from_raw(id),
                version_id: VersionId::from_raw(format!("v_{id}")),
                scope,
                project_id: project_id.map(ProjectId::from_raw),
                title: title.to_string(),
                category: Category::Decision,
                stance: Stance::Affirmed,
                lifecycle: Lifecycle::Durable,
                trust_tier: RecallTrustTier::HumanApproved,
                head_state: HeadState::Active,
                effective_basis: Some(EffectiveBasis::HumanApproved),
                pinned: false,
                archived: false,
                supersedes_memory_id: None,
                superseded_by: None,
                recorded_at: 1_000,
                snippet: Snippet {
                    text: snippet.to_string(),
                    char_start: 0,
                    char_end: snippet.chars().count(),
                },
            }),
            score: 0.9,
            coverage: 0.9,
        }
    }

    fn event_hit(id: &str, project_ids: &[Option<&str>], snippet: &str) -> RecallHit {
        let sessions = project_ids
            .iter()
            .enumerate()
            .map(|(i, pid)| EventSessionRef {
                session_id: SessionId::from_raw(format!("sess_{id}_{i}")),
                provider: "codex".to_string(),
                native_session_id: format!("ns_{id}_{i}"),
                project_id: pid.map(ProjectId::from_raw),
                ordinal: 1,
            })
            .collect();
        RecallHit {
            item: RecallHitItem::Event(EventHit {
                event_id: EventId::from_raw(id),
                sessions,
                role: TranscriptRole::User,
                author_kind: AuthorKind::Human,
                occurred_at: Some(1_000),
                recorded_at: 1_000,
                snippet: Snippet {
                    text: snippet.to_string(),
                    char_start: 0,
                    char_end: snippet.chars().count(),
                },
            }),
            score: 0.8,
            coverage: 0.8,
        }
    }

    fn project_scope(ids: &[&str]) -> CaseProjectScope {
        CaseProjectScope::ProjectGroup(ids.iter().map(|s| ProjectId::from_raw(*s)).collect())
    }

    fn approx_eq(actual: Option<f64>, expected: f64) {
        let val = actual.expect("expected Some metric value");
        assert!(
            (val - expected).abs() < 1e-9,
            "expected {expected}, got {val}"
        );
    }

    #[test]
    fn zero_denominators_produce_none_not_zero_or_one() {
        let empty = summarize_metrics(&[]);
        assert_eq!(empty.recall_at_5, None);
        assert_eq!(empty.mrr, None);
        assert_eq!(empty.focus, None);
        assert_eq!(empty.noise, None);
        assert_eq!(empty.abstention, None);
        assert_eq!(empty.false_abstention, None);
        assert_eq!(empty.wrong_project, None);
        assert_eq!(empty.p95_latency_ms, None);

        // Only one negative case that abstained cleanly: positive metrics, noise, wrong_project
        // all have 0 denominator -> None, while abstention = 1.0 and p95 is Some.
        let neg = evaluate_case(&EvaluatedCaseInput {
            id: "n1".into(),
            split: EvalSplit::Tune,
            category: EvalCategory::NoAnswer,
            project_scope: project_scope(&["p1"]),
            expect: vec![],
            related: vec![],
            hits: vec![],
            match_quality: Some(MatchQuality::None),
            latencies_ms: vec![2.0, 4.0, 6.0, 8.0, 10.0],
        });
        let summary = summarize_metrics(&[neg]);
        assert_eq!(summary.recall_at_5, None);
        assert_eq!(summary.mrr, None);
        assert_eq!(summary.focus, None);
        assert_eq!(summary.noise, None);
        approx_eq(summary.abstention, 1.0);
        assert_eq!(summary.false_abstention, None);
        assert_eq!(summary.wrong_project, None);
        approx_eq(summary.p95_latency_ms, 10.0);
    }

    #[test]
    fn rank_5_counts_for_recall5_and_focus_while_rank_6_only_counts_for_mrr() {
        // Case A: answer at rank 5 (4 noise hits of 10 chars each + 1 answer of 60 chars).
        // Focus = 60 / 100 = 0.6, Recall@5 = 1, MRR = 1/5 = 0.2, Noise in top5 = 4/5.
        let case_rank5 = evaluate_case(&EvaluatedCaseInput {
            id: "r5".into(),
            split: EvalSplit::Tune,
            category: EvalCategory::Exact,
            project_scope: project_scope(&["p1"]),
            expect: vec![ExpectedTarget::Memory("m_ans".into())],
            related: vec![],
            hits: vec![
                mem_hit("n1", Some("p1"), "t", "0123456789"),
                mem_hit("n2", Some("p1"), "t", "0123456789"),
                mem_hit("n3", Some("p1"), "t", "0123456789"),
                mem_hit("n4", Some("p1"), "t", "0123456789"),
                mem_hit("m_ans", Some("p1"), "ans", &"x".repeat(60)),
            ],
            match_quality: Some(MatchQuality::Strong),
            latencies_ms: vec![1.0, 2.0, 3.0, 4.0, 5.0],
        });
        assert_eq!(case_rank5.first_expected_rank, Some(5));
        assert!(case_rank5.hit_expected_in_top5);
        approx_eq(Some(case_rank5.mrr_contribution), 0.2);
        approx_eq(Some(case_rank5.focus_contribution), 0.6);

        // Case B: answer at rank 6 (5 noise hits in top5 + answer at rank 6).
        // Recall@5 = 0, Focus = 0.0, MRR = 1/6, Noise in top5 = 5/5.
        let case_rank6 = evaluate_case(&EvaluatedCaseInput {
            id: "r6".into(),
            split: EvalSplit::Tune,
            category: EvalCategory::Decision,
            project_scope: project_scope(&["p1"]),
            expect: vec![ExpectedTarget::Event("e_ans".into())],
            related: vec![],
            hits: vec![
                mem_hit("b1", Some("p1"), "t", "abcde"),
                mem_hit("b2", Some("p1"), "t", "abcde"),
                mem_hit("b3", Some("p1"), "t", "abcde"),
                mem_hit("b4", Some("p1"), "t", "abcde"),
                mem_hit("b5", Some("p1"), "t", "abcde"),
                event_hit("e_ans", &[Some("p1")], "answer at sixth"),
            ],
            match_quality: Some(MatchQuality::Weak),
            latencies_ms: vec![6.0, 7.0, 8.0, 9.0, 10.0],
        });
        assert_eq!(case_rank6.first_expected_rank, Some(6));
        assert!(!case_rank6.hit_expected_in_top5);
        approx_eq(Some(case_rank6.mrr_contribution), 1.0 / 6.0);
        approx_eq(Some(case_rank6.focus_contribution), 0.0);

        let sum = summarize_metrics(&[case_rank5, case_rank6]);
        approx_eq(sum.recall_at_5, 0.5);
        approx_eq(sum.mrr, f64::midpoint(0.2, 1.0 / 6.0));
        approx_eq(sum.focus, 0.3);
        approx_eq(sum.noise, 9.0 / 10.0);
        assert_eq!(sum.abstention, None);
        approx_eq(sum.false_abstention, 0.0);
        approx_eq(sum.wrong_project, 0.0);
        // 10 samples [1..=10]: ceil(10 * 95 / 100) = 10 -> 10.0
        approx_eq(sum.p95_latency_ms, 10.0);
    }

    #[test]
    fn related_only_hits_prevent_noise_but_do_not_count_as_expected() {
        let case = evaluate_case(&EvaluatedCaseInput {
            id: "rel_only".into(),
            split: EvalSplit::Holdout,
            category: EvalCategory::ZhToEn,
            project_scope: project_scope(&["p1"]),
            expect: vec![ExpectedTarget::Contains("Exact Answer".into())],
            related: vec![ExpectedTarget::Contains("related context".into())],
            hits: vec![
                mem_hit("m1", Some("p1"), "Related   Context", "snippet"),
                mem_hit("m2", None, "Global unrelated", "other"),
            ],
            match_quality: Some(MatchQuality::Weak),
            latencies_ms: vec![3.0, 3.5, 4.0, 4.5, 5.0],
        });
        let sum = summarize_metrics(&[case]);
        approx_eq(sum.recall_at_5, 0.0);
        approx_eq(sum.mrr, 0.0);
        approx_eq(sum.focus, 0.0);
        // 1 related + 1 noise out of 2 hits -> noise = 0.5.
        approx_eq(sum.noise, 0.5);
        approx_eq(sum.false_abstention, 0.0);
        // Global memory (project_id=None) is allowed -> wrong_project = 0.0.
        approx_eq(sum.wrong_project, 0.0);
    }

    #[test]
    fn wrong_project_and_false_abstention_and_abstention_hand_checked() {
        // Case 1 (positive, false abstention -> empty hits): focus = 0, false_abstention = 1.
        let c_empty_pos = evaluate_case(&EvaluatedCaseInput {
            id: "fa".into(),
            split: EvalSplit::Tune,
            category: EvalCategory::Handoff,
            project_scope: project_scope(&["p1"]),
            expect: vec![ExpectedTarget::Contains("handoff token".into())],
            related: vec![],
            hits: vec![],
            match_quality: Some(MatchQuality::None),
            latencies_ms: vec![1.0],
        });

        // Case 2 (negative cross_project, leaked 2 wrong-project hits + 1 global + 1 own-project event).
        // Total top10 = 4, wrong_project = 2 (m_other and e_other), noise = 4/4, abstention = 0.
        let c_leak = evaluate_case(&EvaluatedCaseInput {
            id: "leak".into(),
            split: EvalSplit::Tune,
            category: EvalCategory::CrossProject,
            project_scope: project_scope(&["p1", "p1_merged"]),
            expect: vec![],
            related: vec![],
            hits: vec![
                mem_hit("m_other", Some("p2"), "Other", "leak"),
                event_hit("e_other", &[Some("p2"), None], "other event"),
                mem_hit("m_global", None, "Global", "ok"),
                event_hit("e_merged", &[Some("p1_merged")], "merged ok"),
            ],
            match_quality: Some(MatchQuality::Weak),
            latencies_ms: vec![2.0],
        });

        // Case 3 (negative no_answer, cleanly abstained).
        let c_abstain = evaluate_case(&EvaluatedCaseInput {
            id: "ok_neg".into(),
            split: EvalSplit::Holdout,
            category: EvalCategory::NoAnswer,
            project_scope: project_scope(&["p1"]),
            expect: vec![],
            related: vec![],
            hits: vec![],
            match_quality: Some(MatchQuality::None),
            latencies_ms: vec![3.0],
        });

        let report = aggregate_report_metrics(&[c_empty_pos, c_leak, c_abstain]);
        approx_eq(report.overall.recall_at_5, 0.0);
        approx_eq(report.overall.mrr, 0.0);
        approx_eq(report.overall.focus, 0.0);
        approx_eq(report.overall.noise, 1.0);
        approx_eq(report.overall.abstention, 0.5);
        approx_eq(report.overall.false_abstention, 1.0);
        approx_eq(report.overall.wrong_project, 0.5);

        // Verify per-split and per-category slicing.
        approx_eq(report.by_split[&EvalSplit::Holdout].abstention, 1.0);
        assert_eq!(report.by_split[&EvalSplit::Holdout].recall_at_5, None);
        approx_eq(
            report.by_category[&EvalCategory::CrossProject].wrong_project,
            0.5,
        );
    }

    #[test]
    fn percentile_p95_nearest_rank_matches_exact_index() {
        assert_eq!(percentile_p95(&[]), None);
        approx_eq(percentile_p95(&[42.0]), 42.0);
        let samples: Vec<f64> = (1..=20).map(f64::from).rev().collect();
        // 20 * 95 / 100 = 19 -> 19th smallest = 19.0
        approx_eq(percentile_p95(&samples), 19.0);
    }

    #[test]
    fn contains_matching_ignores_case_and_all_whitespace() {
        let hit = mem_hit("m1", Some("p1"), "SQLite   WAL\nMode", "body");
        assert!(hit_matches_target(
            &hit,
            &ExpectedTarget::Contains("sqlite wal mode".into())
        ));
        assert!(hit_matches_target(
            &hit,
            &ExpectedTarget::Contains("SQLITEWALMODE".into())
        ));
        assert!(!hit_matches_target(
            &hit,
            &ExpectedTarget::Contains("postgres".into())
        ));
    }

    #[test]
    fn baseline_diff_records_differing_scored_case_ids() {
        let empty = aggregate_report_metrics(&[]);
        let cur_ids = BTreeSet::from(["c1".to_string(), "c2".to_string()]);
        let base_ids = BTreeSet::from(["c2".to_string(), "c3".to_string()]);
        let diff = compute_baseline_diff(&empty, &cur_ids, &empty, &base_ids);
        assert_eq!(diff.scored_only_in_current, vec!["c1".to_string()]);
        assert_eq!(diff.scored_only_in_baseline, vec!["c3".to_string()]);

        let same = compute_baseline_diff(&empty, &cur_ids, &empty, &cur_ids);
        assert_eq!(same.scored_only_in_current, Vec::<String>::new());
        assert_eq!(same.scored_only_in_baseline, Vec::<String>::new());
    }
}
