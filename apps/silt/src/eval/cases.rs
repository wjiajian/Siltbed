//! Evaluation case schema, bounded JSONL loading, and content-free validation (§3.16).

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use clap::ValueEnum;
use serde::{Deserialize, Serialize};
use siltbed_core::api::limits::{
    MAX_CONTEXT_FIELD_BYTES, MAX_RECALL_QUERIES, MAX_RECALL_QUERY_CHARS,
};
use siltbed_core::hash::sha256_hex;
use siltbed_core::recall::RecallLayer;
use thiserror::Error;

/// Maximum byte size of a cases JSONL file (16 MiB).
pub const MAX_CASES_FILE_BYTES: usize = 16 * 1024 * 1024;

/// Maximum byte length of a single line in a cases JSONL file (64 KiB).
pub const MAX_CASE_LINE_BYTES: usize = 64 * 1024;

const MAX_CASE_ID_CHARS: usize = 128;
const MAX_TARGET_ID_CHARS: usize = 256;
const MAX_CONTAINS_BYTES: usize = 4 * 1024;

/// Dataset split of a single evaluation case (§3.16).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EvalSplit {
    Tune,
    Holdout,
}

impl EvalSplit {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Tune => "tune",
            Self::Holdout => "holdout",
        }
    }
}

/// CLI `--split` selector controlling which splits are evaluated (§3.16).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, ValueEnum, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EvalSplitFilter {
    #[default]
    Tune,
    Holdout,
    All,
}

impl EvalSplitFilter {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Tune => "tune",
            Self::Holdout => "holdout",
            Self::All => "all",
        }
    }

    pub const fn matches(self, split: EvalSplit) -> bool {
        match self {
            Self::Tune => matches!(split, EvalSplit::Tune),
            Self::Holdout => matches!(split, EvalSplit::Holdout),
            Self::All => true,
        }
    }
}

/// Six required evaluation scenario categories (§3.16).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EvalCategory {
    ZhToEn,
    Exact,
    Decision,
    Handoff,
    NoAnswer,
    CrossProject,
}

impl EvalCategory {
    pub const ALL: [Self; 6] = [
        Self::ZhToEn,
        Self::Exact,
        Self::Decision,
        Self::Handoff,
        Self::NoAnswer,
        Self::CrossProject,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ZhToEn => "zh_to_en",
            Self::Exact => "exact",
            Self::Decision => "decision",
            Self::Handoff => "handoff",
            Self::NoAnswer => "no_answer",
            Self::CrossProject => "cross_project",
        }
    }

    /// Returns `true` for negative categories where no answer should be returned (§3.16).
    pub const fn is_negative(self) -> bool {
        matches!(self, Self::NoAnswer | Self::CrossProject)
    }
}

/// Target specification in `expect` or `related` (§3.16).
///
/// Externally tagged enum matches `{"memory": ID}`, `{"event": ID}`, or `{"contains": text}`
/// while rejecting unknown keys and multi-key objects automatically.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExpectedTarget {
    Memory(String),
    Event(String),
    Contains(String),
}

const fn default_eval_layer() -> RecallLayer {
    RecallLayer::All
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawEvalCase {
    id: String,
    split: EvalSplit,
    category: EvalCategory,
    queries: Vec<String>,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default = "default_eval_layer")]
    layer: RecallLayer,
    #[serde(default)]
    expect: Option<Vec<ExpectedTarget>>,
    #[serde(default)]
    related: Option<Vec<ExpectedTarget>>,
}

/// Validated evaluation case ready for execution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EvalCase {
    pub line: usize,
    pub id: String,
    pub split: EvalSplit,
    pub category: EvalCategory,
    pub queries: Vec<String>,
    pub cwd: Option<String>,
    pub layer: RecallLayer,
    pub expect: Vec<ExpectedTarget>,
    pub related: Vec<ExpectedTarget>,
}

/// Validated cases dataset together with its canonical content hash.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadedCases {
    pub cases: Vec<EvalCase>,
    pub sha256: String,
}

/// Content-free validation error pinpointing a single line in a cases file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaseValidationError {
    pub line: usize,
    pub code: &'static str,
    pub message: String,
}

impl std::fmt::Display for CaseValidationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.line == 0 {
            write!(f, "{}: {}", self.code, self.message)
        } else {
            write!(f, "line {}: {}: {}", self.line, self.code, self.message)
        }
    }
}

/// Error returned when reading or validating a cases JSONL file.
#[derive(Debug, Error)]
pub enum LoadCasesError {
    #[error("failed to read cases file: {0}")]
    Io(#[from] io::Error),
    #[error("cases file is not a regular file")]
    NotRegularFile,
    #[error("cases file exceeds maximum size of {MAX_CASES_FILE_BYTES} bytes")]
    FileTooLarge,
    #[error("cases file contains {} validation error(s)", .0.len())]
    Validation(Vec<CaseValidationError>),
}

/// Load and validate a JSONL evaluation cases file within size and line bounds.
pub fn load_cases(path: &Path) -> Result<LoadedCases, LoadCasesError> {
    let meta = fs::metadata(path)?;
    if !meta.file_type().is_file() {
        return Err(LoadCasesError::NotRegularFile);
    }
    if meta.len() > MAX_CASES_FILE_BYTES as u64 {
        return Err(LoadCasesError::FileTooLarge);
    }

    let file = File::open(path)?;
    let mut bytes = Vec::new();
    file.take((MAX_CASES_FILE_BYTES + 1) as u64)
        .read_to_end(&mut bytes)?;
    if bytes.len() > MAX_CASES_FILE_BYTES {
        return Err(LoadCasesError::FileTooLarge);
    }

    parse_cases_bytes(&bytes).map_err(LoadCasesError::Validation)
}

/// Parse and validate raw JSONL bytes without performing any filesystem I/O.
///
/// Error messages never echo case queries, titles, expectations, or working directories.
pub fn parse_cases_bytes(bytes: &[u8]) -> Result<LoadedCases, Vec<CaseValidationError>> {
    let mut cases = Vec::new();
    let mut errors = Vec::new();
    let mut seen_ids: HashMap<String, usize> = HashMap::new();

    for (idx, raw_line) in bytes.split(|&b| b == b'\n').enumerate() {
        let line_no = idx + 1;
        let line_bytes = raw_line.strip_suffix(b"\r").unwrap_or(raw_line);
        if line_bytes.len() > MAX_CASE_LINE_BYTES {
            errors.push(CaseValidationError {
                line: line_no,
                code: "line_too_long",
                message: format!("line exceeds maximum length of {MAX_CASE_LINE_BYTES} bytes"),
            });
            continue;
        }
        let Ok(line_str) = std::str::from_utf8(line_bytes) else {
            errors.push(CaseValidationError {
                line: line_no,
                code: "invalid_utf8",
                message: "line is not valid UTF-8".to_string(),
            });
            continue;
        };
        if line_str.trim().is_empty() {
            continue;
        }

        let raw: RawEvalCase = match serde_json::from_str(line_str) {
            Ok(parsed) => parsed,
            Err(err) => {
                errors.push(classify_json_error(line_no, &err));
                continue;
            }
        };

        let before_errs = errors.len();
        validate_case(line_no, &raw, &mut seen_ids, &mut errors);
        if errors.len() == before_errs {
            cases.push(EvalCase {
                line: line_no,
                id: raw.id,
                split: raw.split,
                category: raw.category,
                queries: raw.queries,
                cwd: raw.cwd,
                layer: raw.layer,
                expect: raw.expect.unwrap_or_default(),
                related: raw.related.unwrap_or_default(),
            });
        }
    }

    if cases.is_empty() && errors.is_empty() {
        errors.push(CaseValidationError {
            line: 0,
            code: "empty_cases",
            message: "cases file contains no evaluation cases".to_string(),
        });
    }

    if !errors.is_empty() {
        return Err(errors);
    }

    Ok(LoadedCases {
        cases,
        sha256: sha256_hex(bytes),
    })
}

/// Returns `true` when `path` sits inside a Git repository and is not the repository's
/// public example file `evals/example.jsonl` (§3.16).
pub fn is_in_git_repo_outside_public_example(path: &Path) -> bool {
    let abs = resolve_abs_path(path);
    let Some(start_dir) = abs.parent() else {
        return false;
    };
    for ancestor in start_dir.ancestors() {
        if fs::symlink_metadata(ancestor.join(".git")).is_ok() {
            return abs != ancestor.join("evals").join("example.jsonl");
        }
    }
    false
}

fn resolve_abs_path(path: &Path) -> PathBuf {
    if let Ok(canon) = fs::canonicalize(path) {
        return canon;
    }
    if path.is_absolute() {
        path.to_path_buf()
    } else if let Ok(cwd) = std::env::current_dir() {
        cwd.join(path)
    } else {
        path.to_path_buf()
    }
}

fn classify_json_error(line: usize, err: &serde_json::Error) -> CaseValidationError {
    if err.is_eof() {
        return CaseValidationError {
            line,
            code: "invalid_json",
            message: "unexpected end of JSON input".to_string(),
        };
    }
    if err.is_syntax() {
        return CaseValidationError {
            line,
            code: "invalid_json",
            message: format!("invalid JSON syntax at column {}", err.column()),
        };
    }

    // Inspect serde_json's error kind without echoing any field names or user values.
    let raw_msg = err.to_string();
    if raw_msg.starts_with("unknown field ") {
        CaseValidationError {
            line,
            code: "unknown_field",
            message: "case object contains an unknown field".to_string(),
        }
    } else if raw_msg.starts_with("unknown variant ") {
        CaseValidationError {
            line,
            code: "invalid_enum",
            message: format!("invalid enum value at column {}", err.column()),
        }
    } else if raw_msg.starts_with("missing field ") {
        CaseValidationError {
            line,
            code: "missing_field",
            message: "case object is missing a required field".to_string(),
        }
    } else if raw_msg.starts_with("duplicate field ") {
        CaseValidationError {
            line,
            code: "duplicate_field",
            message: "case object contains a duplicate field".to_string(),
        }
    } else {
        CaseValidationError {
            line,
            code: "invalid_schema",
            message: format!("invalid case schema at column {}", err.column()),
        }
    }
}

fn validate_case(
    line: usize,
    raw: &RawEvalCase,
    seen_ids: &mut HashMap<String, usize>,
    errors: &mut Vec<CaseValidationError>,
) {
    if !is_valid_case_id(&raw.id) {
        errors.push(CaseValidationError {
            line,
            code: "invalid_id",
            message: format!(
                "case id must be 1..={MAX_CASE_ID_CHARS} ASCII characters matching [A-Za-z0-9._:-]"
            ),
        });
    } else if let Some(&first_line) = seen_ids.get(&raw.id) {
        errors.push(CaseValidationError {
            line,
            code: "duplicate_id",
            message: format!("duplicate case id (first defined at line {first_line})"),
        });
    } else {
        seen_ids.insert(raw.id.clone(), line);
    }

    validate_queries(line, &raw.queries, errors);

    if let Some(cwd) = raw.cwd.as_deref()
        && (cwd.trim().is_empty() || cwd.contains('\0') || cwd.len() > MAX_CONTEXT_FIELD_BYTES)
    {
        errors.push(CaseValidationError {
            line,
            code: "invalid_cwd",
            message: "cwd must be a non-empty string without NUL bytes".to_string(),
        });
    }

    if raw.category.is_negative() {
        if raw.expect.is_some() {
            errors.push(CaseValidationError {
                line,
                code: "unexpected_expect",
                message: "negative categories (no_answer, cross_project) must not define expect"
                    .to_string(),
            });
        }
    } else {
        match raw.expect.as_deref() {
            None | Some([]) => {
                errors.push(CaseValidationError {
                    line,
                    code: "missing_expect",
                    message: "positive categories must define at least one expect target"
                        .to_string(),
                });
            }
            Some(targets) => validate_targets(line, "expect", targets, errors),
        }
    }

    if let Some(related) = raw.related.as_deref() {
        validate_targets(line, "related", related, errors);
    }
}

fn validate_queries(line: usize, queries: &[String], errors: &mut Vec<CaseValidationError>) {
    if queries.is_empty() {
        errors.push(CaseValidationError {
            line,
            code: "empty_queries",
            message: "queries must contain at least one query".to_string(),
        });
        return;
    }
    if queries.len() > MAX_RECALL_QUERIES {
        errors.push(CaseValidationError {
            line,
            code: "too_many_queries",
            message: format!("queries exceeds maximum of {MAX_RECALL_QUERIES} items"),
        });
    }
    for (idx, query) in queries.iter().enumerate() {
        let pos = idx + 1;
        if query.trim().is_empty() {
            errors.push(CaseValidationError {
                line,
                code: "empty_query",
                message: format!("query #{pos} must not be empty or whitespace"),
            });
        } else if query.contains('\0') {
            errors.push(CaseValidationError {
                line,
                code: "invalid_query",
                message: format!("query #{pos} contains a NUL byte"),
            });
        } else if query.chars().count() > MAX_RECALL_QUERY_CHARS {
            errors.push(CaseValidationError {
                line,
                code: "query_too_long",
                message: format!(
                    "query #{pos} exceeds maximum length of {MAX_RECALL_QUERY_CHARS} characters"
                ),
            });
        }
    }
}

fn validate_targets(
    line: usize,
    field: &'static str,
    targets: &[ExpectedTarget],
    errors: &mut Vec<CaseValidationError>,
) {
    for (idx, target) in targets.iter().enumerate() {
        let pos = idx + 1;
        match target {
            ExpectedTarget::Memory(id) | ExpectedTarget::Event(id) => {
                if id.is_empty()
                    || id.len() > MAX_TARGET_ID_CHARS
                    || id.chars().any(|c| c.is_whitespace() || c.is_control())
                {
                    errors.push(CaseValidationError {
                        line,
                        code: "invalid_target",
                        message: format!(
                            "{field}[{pos}] target id must be non-empty without whitespace or control characters"
                        ),
                    });
                }
            }
            ExpectedTarget::Contains(text) => {
                if text.trim().is_empty() || text.contains('\0') || text.len() > MAX_CONTAINS_BYTES
                {
                    errors.push(CaseValidationError {
                        line,
                        code: "invalid_target",
                        message: format!(
                            "{field}[{pos}] contains target must be non-empty without NUL bytes and <= {MAX_CONTAINS_BYTES} bytes"
                        ),
                    });
                }
            }
        }
    }
}

fn is_valid_case_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= MAX_CASE_ID_CHARS
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'-'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_valid_cases_across_all_categories_and_target_forms() {
        let input = "\
{\"id\":\"c1\",\"split\":\"tune\",\"category\":\"zh_to_en\",\"queries\":[\"中文查询\",\"en_term\"],\"cwd\":\"/tmp/a\",\"layer\":\"all\",\"expect\":[{\"contains\":\"wal mode\"}],\"related\":[{\"memory\":\"mem_1\"}]}\n\
{\"id\":\"c2\",\"split\":\"holdout\",\"category\":\"exact\",\"queries\":[\"E_TIMEOUT\"],\"layer\":\"transcripts\",\"expect\":[{\"event\":\"evt_1\"}]}\n\
{\"id\":\"c3\",\"split\":\"tune\",\"category\":\"no_answer\",\"queries\":[\"missing topic\"],\"cwd\":\"/tmp/a\"}\n\
{\"id\":\"c4\",\"split\":\"holdout\",\"category\":\"cross_project\",\"queries\":[\"other project\"],\"cwd\":\"/tmp/a\",\"related\":[{\"contains\":\"hint\"}]}\n";

        let loaded = parse_cases_bytes(input.as_bytes()).expect("valid cases");
        assert_eq!(loaded.cases.len(), 4);
        assert_eq!(loaded.cases[0].line, 1);
        assert_eq!(loaded.cases[0].layer, RecallLayer::All);
        assert_eq!(loaded.cases[1].layer, RecallLayer::Transcripts);
        assert_eq!(loaded.cases[2].expect, Vec::new());
        assert_eq!(loaded.cases[3].related.len(), 1);
        assert_eq!(loaded.sha256.len(), 64);
    }

    #[test]
    fn rejects_unknown_fields_with_line_number_and_no_content_echo() {
        let secret = "SUPER_PRIVATE_FIELD_VALUE_999";
        let input = format!(
            "{{\"id\":\"c1\",\"split\":\"tune\",\"category\":\"exact\",\"queries\":[\"q1\"],\"expect\":[{{\"contains\":\"a\"}}]}}\n\
             {{\"id\":\"c2\",\"split\":\"tune\",\"category\":\"exact\",\"queries\":[\"{secret}\"],\"expect\":[{{\"contains\":\"a\"}}],\"extra_{secret}\":true}}\n"
        );

        let errs = parse_cases_bytes(input.as_bytes()).expect_err("must reject unknown field");
        assert_eq!(errs.len(), 1);
        assert_eq!(errs[0].line, 2);
        assert_eq!(errs[0].code, "unknown_field");
        assert!(!errs[0].to_string().contains(secret));
    }

    #[test]
    fn rejects_duplicate_id_with_line_number_and_no_content_echo() {
        let secret = "PRIVATE_QUERY_TEXT_ABC";
        let input = format!(
            "{{\"id\":\"dup-case\",\"split\":\"tune\",\"category\":\"exact\",\"queries\":[\"{secret}\"],\"expect\":[{{\"contains\":\"x\"}}]}}\n\
             \n\
             {{\"id\":\"dup-case\",\"split\":\"holdout\",\"category\":\"decision\",\"queries\":[\"{secret}\"],\"expect\":[{{\"contains\":\"y\"}}]}}\n"
        );

        let errs = parse_cases_bytes(input.as_bytes()).expect_err("must reject duplicate id");
        assert_eq!(errs.len(), 1);
        assert_eq!(errs[0].line, 3);
        assert_eq!(errs[0].code, "duplicate_id");
        assert!(errs[0].message.contains("line 1"));
        assert!(!errs[0].to_string().contains(secret));
    }

    #[test]
    fn rejects_expect_on_negative_and_missing_expect_on_positive() {
        let secret = "SECRET_EXPECTED_PHRASE";
        let input = format!(
            "{{\"id\":\"neg1\",\"split\":\"tune\",\"category\":\"no_answer\",\"queries\":[\"q\"],\"expect\":[{{\"contains\":\"{secret}\"}}]}}\n\
             {{\"id\":\"neg2\",\"split\":\"tune\",\"category\":\"cross_project\",\"queries\":[\"q\"],\"expect\":[]}}\n\
             {{\"id\":\"pos1\",\"split\":\"tune\",\"category\":\"decision\",\"queries\":[\"{secret}\"]}}\n\
             {{\"id\":\"pos2\",\"split\":\"holdout\",\"category\":\"handoff\",\"queries\":[\"{secret}\"],\"expect\":[]}}\n"
        );

        let errs = parse_cases_bytes(input.as_bytes()).expect_err("must reject expect violations");
        assert_eq!(errs.len(), 4);
        assert_eq!((errs[0].line, errs[0].code), (1, "unexpected_expect"));
        assert_eq!((errs[1].line, errs[1].code), (2, "unexpected_expect"));
        assert_eq!((errs[2].line, errs[2].code), (3, "missing_expect"));
        assert_eq!((errs[3].line, errs[3].code), (4, "missing_expect"));
        for err in &errs {
            assert!(!err.to_string().contains(secret));
        }
    }

    #[test]
    fn rejects_empty_queries_whitespace_query_and_exceeding_max_recall_queries() {
        let too_many = (0..=MAX_RECALL_QUERIES)
            .map(|i| format!("\"secret_query_{i}\""))
            .collect::<Vec<_>>()
            .join(",");
        let input = format!(
            "{{\"id\":\"q_empty_arr\",\"split\":\"tune\",\"category\":\"no_answer\",\"queries\":[]}}\n\
             {{\"id\":\"q_blank\",\"split\":\"tune\",\"category\":\"no_answer\",\"queries\":[\"   \"]}}\n\
             {{\"id\":\"q_too_many\",\"split\":\"tune\",\"category\":\"no_answer\",\"queries\":[{too_many}]}}\n"
        );

        let errs = parse_cases_bytes(input.as_bytes()).expect_err("must reject query violations");
        assert_eq!(errs.len(), 3);
        assert_eq!((errs[0].line, errs[0].code), (1, "empty_queries"));
        assert_eq!((errs[1].line, errs[1].code), (2, "empty_query"));
        assert_eq!((errs[2].line, errs[2].code), (3, "too_many_queries"));
        for err in &errs {
            assert!(!err.to_string().contains("secret_query_"));
        }
    }

    #[test]
    fn rejects_line_exceeding_64kib_without_echoing_content() {
        let huge = "a".repeat(MAX_CASE_LINE_BYTES + 16);
        let input = format!(
            "{{\"id\":\"big\",\"split\":\"tune\",\"category\":\"no_answer\",\"queries\":[\"{huge}\"]}}\n"
        );
        let errs = parse_cases_bytes(input.as_bytes()).expect_err("must reject oversized line");
        assert_eq!(errs.len(), 1);
        assert_eq!((errs[0].line, errs[0].code), (1, "line_too_long"));
        assert!(!errs[0].to_string().contains("aaaa"));
    }

    #[test]
    fn git_repo_warning_only_exempts_top_level_example_jsonl() {
        let tmp = tempfile::tempdir().expect("create temp dir");
        let repo = tmp.path().join("repo");
        fs::create_dir_all(repo.join(".git")).unwrap();
        fs::create_dir_all(repo.join("evals/nested")).unwrap();
        fs::create_dir_all(repo.join("notes")).unwrap();

        let example = repo.join("evals/example.jsonl");
        let other_in_evals = repo.join("evals/private.jsonl");
        let nested_example = repo.join("evals/nested/example.jsonl");
        let notes_file = repo.join("notes/private.jsonl");
        let outside_file = tmp.path().join("outside.jsonl");

        for p in [
            &example,
            &other_in_evals,
            &nested_example,
            &notes_file,
            &outside_file,
        ] {
            fs::write(p, "").unwrap();
        }

        assert!(!is_in_git_repo_outside_public_example(&example));
        assert!(is_in_git_repo_outside_public_example(&other_in_evals));
        assert!(is_in_git_repo_outside_public_example(&nested_example));
        assert!(is_in_git_repo_outside_public_example(&notes_file));
        assert!(!is_in_git_repo_outside_public_example(&outside_file));
    }
}
