//! Pure retrieval scoring, IDF-weighted coverage, `match_quality` classification,
//! snippet extraction, opaque cursor codec, and sharing-text matching per §3.6 & §3.10.

use std::cmp::Ordering;
use std::collections::HashSet;
use std::ops::Range;

use serde::{Deserialize, Serialize};

use crate::hash::CanonicalHasher;
use crate::ids::ProjectId;
use crate::lexical::{FtsColumn, QueryTerm, Token};
use crate::model::{AuthorKind, EffectiveBasis, HeadState, MatchQuality};

/// Maximum number of queries accepted in one `recall` request (§3.6).
pub const MAX_RECALL_QUERIES: usize = 8;

/// Maximum Unicode scalar count per query string in `recall` (§3.6).
pub const MAX_RECALL_QUERY_CHARS: usize = 512;

/// Maximum page size (`limit`) for `recall` (§3.6).
pub const MAX_RECALL_LIMIT: usize = 50;

/// Maximum Unicode scalar count for returned truth-store snippets (§3.6).
pub const MAX_SNIPPET_CHARS: usize = 400;

/// How many results a query looks for in each layer.
pub const FTS_MIN_RESULTS: usize = 200;

/// The most rows of the index that it reads for them.
pub const FTS_MAX_ROWS: usize = 1_000;

/// Minimum document frequency at or above which a term is treated as common (§3.6).
pub const COMMON_TERM_MIN_DOCS: u64 = 2_000;

/// Corpus percentage (20%) at or above which a term is treated as common (§3.6).
pub const COMMON_TERM_FRACTION_PERCENT: u64 = 20;

/// With fewer results than this from the rare terms alone, all terms are looked up.
pub const RARE_TERMS_MIN_RESULTS: usize = 50;

/// Hybrid score weight for IDF-weighted query coverage (§3.6).
pub const COVERAGE_WEIGHT: f64 = 0.6;

/// Hybrid score weight for normalized BM25 rank (§3.6).
pub const BM25_WEIGHT: f64 = 0.4;

/// Named threshold for `MatchQuality::Strong` (§3.6, calibrated in M6).
pub const MATCH_QUALITY_STRONG_THRESHOLD: f64 = 0.6;

/// Named threshold for `MatchQuality::Weak` (§3.6, calibrated in M6).
pub const MATCH_QUALITY_WEAK_THRESHOLD: f64 = 0.3;

/// A result that covers less than this of every query is left out, however good the best one is.
/// Lower than the threshold for `Weak`: right answers often score just below it.
pub const MIN_HIT_COVERAGE: f64 = 0.25;

/// Reciprocal Rank Fusion denominator constant `k` (`1 / (60 + rank)`, §4.6).
pub const RRF_K: f64 = 60.0;

/// Version of the keyword + semantic merge formula bound into semantic cursors (§4.6).
pub const SEMANTIC_MERGE_VERSION: u32 = 1;

/// How far down each list the merge looks, and so the most distinct surviving semantic candidates
/// to collect (§4.6).
pub const SEMANTIC_MAX_CANDIDATES: usize = 50;

/// Trust-tier score multipliers (§3.6).
pub const TRUST_WEIGHT_HUMAN_APPROVED: f64 = 1.0;
pub const TRUST_WEIGHT_HUMAN_VERBATIM: f64 = 0.95;
pub const TRUST_WEIGHT_POLICY_OVERRIDE: f64 = 0.85;
pub const TRUST_WEIGHT_PROPOSED: f64 = 0.7;
pub const TRUST_WEIGHT_DISMISSED: f64 = 0.5;
pub const TRUST_WEIGHT_L1_HUMAN: f64 = 0.8;
pub const TRUST_WEIGHT_L1_OTHER: f64 = 0.65;

/// §3.10 sharing thresholds reused by `count_events_sharing_text` (§3.6).
pub const MIN_SHARING_TEXT_MATCH_CHARS: usize = 8;
pub const MIN_SHARING_PARTIAL_WEIGHT: usize = 16;
pub const MAX_SHARING_TARGET_EVENTS: usize = 200;

const DOMAIN_RECALL_QUERY_HASH: &str = "siltbed:recall_cursor:v1";
const CURSOR_PREFIX: &str = "rc1.";
const MAX_CURSOR_BYTES: usize = 4_096;

/// Layer selector for `recall` (§3.6).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecallLayer {
    Refined,
    Transcripts,
    All,
}

impl RecallLayer {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Refined => "refined",
            Self::Transcripts => "transcripts",
            Self::All => "all",
        }
    }
}

/// Project visibility filter for `recall` (§3.6).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecallProjectFilter {
    GlobalOnly,
    Only(ProjectId),
    All,
}

/// Session excluded from L1 transcript recall hits (§3.6).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ExcludeSession {
    pub provider: String,
    pub native_session_id: String,
}

/// Trust tier assigned to a `recall` hit for scoring and presentation (§3.6).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecallTrustTier {
    HumanApproved,
    HumanVerbatim,
    PolicyOverride,
    Proposed,
    Dismissed,
    HumanTranscript,
    OtherTranscript,
}

impl RecallTrustTier {
    /// Score multiplier per §3.6.
    pub const fn weight(self) -> f64 {
        match self {
            Self::HumanApproved => TRUST_WEIGHT_HUMAN_APPROVED,
            Self::HumanVerbatim => TRUST_WEIGHT_HUMAN_VERBATIM,
            Self::PolicyOverride => TRUST_WEIGHT_POLICY_OVERRIDE,
            Self::Proposed => TRUST_WEIGHT_PROPOSED,
            Self::Dismissed => TRUST_WEIGHT_DISMISSED,
            Self::HumanTranscript => TRUST_WEIGHT_L1_HUMAN,
            Self::OtherTranscript => TRUST_WEIGHT_L1_OTHER,
        }
    }

    /// Derive the trust tier of a specific L2 memory version from its own status (§3.6).
    pub const fn for_memory_version(
        is_effective: bool,
        effective_basis: Option<EffectiveBasis>,
        head_state: HeadState,
    ) -> Self {
        if is_effective {
            match effective_basis {
                Some(EffectiveBasis::HumanApproved) => Self::HumanApproved,
                Some(EffectiveBasis::HumanVerbatim) => Self::HumanVerbatim,
                Some(EffectiveBasis::PolicyOverride) => Self::PolicyOverride,
                None => Self::Proposed,
            }
        } else {
            match head_state {
                HeadState::Dismissed => Self::Dismissed,
                HeadState::Proposed | HeadState::Active => Self::Proposed,
            }
        }
    }

    /// Derive the trust tier of an L1 event from its author kind (§3.6).
    pub const fn for_event_author(author_kind: AuthorKind) -> Self {
        match author_kind {
            AuthorKind::Human => Self::HumanTranscript,
            AuthorKind::Agent
            | AuthorKind::Harness
            | AuthorKind::Compaction
            | AuthorKind::Unknown => Self::OtherTranscript,
        }
    }
}

/// Business validation failures for `recall` requests (§3.6).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecallInvalidReason {
    TooManyQueries,
    QueryTooLong,
    InvalidLimit,
    InvalidCursor,
    CursorQueryMismatch,
}

/// Truth-store excerpt with exact Unicode scalar offsets into the source text (§3.6).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Snippet {
    pub text: String,
    pub char_start: usize,
    pub char_end: usize,
}

/// Compute BM25-style smooth IDF: `ln(1 + (N - df + 0.5) / (df + 0.5))` (§3.6).
#[allow(clippy::cast_precision_loss)]
pub fn compute_idf(total_docs: u64, doc_freq: u64) -> f64 {
    if total_docs == 0 {
        return 1.0;
    }
    let n = total_docs as f64;
    let df = doc_freq.min(total_docs) as f64;
    (1.0 + (n - df + 0.5) / (df + 0.5)).ln()
}

/// Minimum document frequency (`max(2000, ceil(total_docs * 20%))`) for a term to be
/// treated as common during FTS candidate fetching (§3.6).
pub fn common_term_df_threshold(total_docs: u64) -> u64 {
    let pct_ceil = total_docs
        .saturating_mul(COMMON_TERM_FRACTION_PERCENT)
        .div_ceil(100);
    pct_ceil.max(COMMON_TERM_MIN_DOCS)
}

/// Pre-indexed token sets for fast multi-query coverage calculation over one document.
#[derive(Debug)]
pub struct DocTokenSet<'t>(HashSet<(FtsColumn, &'t str)>);

impl<'t> DocTokenSet<'t> {
    pub fn new(tokens: &'t [Token]) -> Self {
        let terms = tokens.iter().map(|t| (t.column, t.term.as_str()));
        Self(terms.collect())
    }

    pub fn contains(&self, term: &QueryTerm) -> bool {
        self.0.contains(&(term.column, term.term.as_str()))
    }
}

/// Compute IDF-weighted coverage of `query_terms` in `doc_tokens` in `[0.0, 1.0]` (§3.6).
pub fn compute_coverage(
    query_terms: &[QueryTerm],
    doc_tokens: &DocTokenSet<'_>,
    idf_lookup: &impl Fn(&QueryTerm) -> f64,
) -> f64 {
    if query_terms.is_empty() {
        return 0.0;
    }
    let mut total_weight = 0.0_f64;
    let mut matched_weight = 0.0_f64;
    for term in query_terms {
        let raw_w = idf_lookup(term);
        let w = if raw_w.is_finite() && raw_w > 0.0 {
            raw_w
        } else {
            0.0
        };
        total_weight += w;
        if doc_tokens.contains(term) {
            matched_weight += w;
        }
    }
    if total_weight <= 0.0 {
        0.0
    } else {
        (matched_weight / total_weight).clamp(0.0, 1.0)
    }
}

/// Normalize a positive BM25 magnitude by the maximum positive BM25 in the candidate set (§3.6).
pub fn normalize_bm25(raw_positive_bm25: f64, max_positive_bm25: f64) -> f64 {
    if !raw_positive_bm25.is_finite()
        || !max_positive_bm25.is_finite()
        || raw_positive_bm25 <= 0.0
        || max_positive_bm25 <= 0.0
    {
        return 0.0;
    }
    (raw_positive_bm25 / max_positive_bm25).clamp(0.0, 1.0)
}

/// Combine coverage (0.6) and normalized BM25 (0.4), scaled by trust tier (§3.6).
pub fn compute_hybrid_score(
    coverage: f64,
    normalized_bm25: f64,
    trust_tier: RecallTrustTier,
) -> f64 {
    let cov = if coverage.is_finite() {
        coverage.clamp(0.0, 1.0)
    } else {
        0.0
    };
    let bm = if normalized_bm25.is_finite() {
        normalized_bm25.clamp(0.0, 1.0)
    } else {
        0.0
    };
    let raw = (COVERAGE_WEIGHT * cov + BM25_WEIGHT * bm) * trust_tier.weight();
    canonical_score(raw)
}

/// Reciprocal Rank Fusion score combining optional 1-based keyword and semantic ranks (§4.6).
///
/// Each list counts only down to [`SEMANTIC_MAX_CANDIDATES`]: a weaker keyword match adds nothing to
/// a semantic one. Keyword-only results further down keep their order after all of those.
///
/// Trust weight is not applied here: keyword ranks already come from the trust-weighted keyword
/// ordering, and weighting the semantic side as well pushed relevant conversations down when
/// calibrated on real questions.
#[allow(clippy::cast_precision_loss)]
pub fn compute_rrf_score(keyword_rank: Option<usize>, semantic_rank: Option<usize>) -> f64 {
    let term = |rank: Option<usize>| {
        rank.filter(|&rank| rank > 0)
            .map_or(0.0, |rank| 1.0 / (RRF_K + rank as f64))
    };
    let keyword_rank =
        keyword_rank.filter(|&rank| semantic_rank.is_none() || rank <= SEMANTIC_MAX_CANDIDATES);
    canonical_score(term(keyword_rank) + term(semantic_rank))
}

/// Classify qualitative match confidence from the highest surviving candidate coverage (§3.6).
pub fn classify_match_quality(max_coverage: f64) -> MatchQuality {
    if !max_coverage.is_finite() {
        return MatchQuality::None;
    }
    if max_coverage >= MATCH_QUALITY_STRONG_THRESHOLD {
        MatchQuality::Strong
    } else if max_coverage >= MATCH_QUALITY_WEAK_THRESHOLD {
        MatchQuality::Weak
    } else {
        MatchQuality::None
    }
}

/// Normalize `-0.0` / non-finite floats so total ordering and cursor bits are strictly canonical.
pub fn canonical_score(score: f64) -> f64 {
    if !score.is_finite() || score == 0.0 {
        0.0
    } else {
        score
    }
}

/// Strict total ordering for search hits: score DESC, effective time DESC, ID ASC, entity kind ASC.
pub fn compare_search_key(a: (f64, i64, &str, bool), b: (f64, i64, &str, bool)) -> Ordering {
    canonical_score(b.0)
        .total_cmp(&canonical_score(a.0))
        .then_with(|| b.1.cmp(&a.1))
        .then_with(|| a.2.cmp(b.2))
        .then_with(|| a.3.cmp(&b.3))
}

/// Strict total ordering for queryless enumeration: effective time DESC, ID ASC, entity kind ASC.
pub fn compare_enum_key(a: (i64, &str, bool), b: (i64, &str, bool)) -> Ordering {
    b.0.cmp(&a.0)
        .then_with(|| a.1.cmp(b.1))
        .then_with(|| a.2.cmp(&b.2))
}

/// Semantic model, threshold, and merge version mixed into merged recall cursor hashes (§4.6).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SemanticMergeKey<'a> {
    pub spec_id: &'a str,
    pub threshold: f64,
    pub merge_version: u32,
}

/// Inputs bound into the opaque recall cursor hash so changing any filter/query rejects reuse (§3.6).
#[derive(Debug, Clone, Copy)]
pub struct RecallQueryHashInput<'a> {
    pub queries: &'a [String],
    pub layer: RecallLayer,
    pub projects: &'a RecallProjectFilter,
    pub after: Option<i64>,
    pub before: Option<i64>,
    pub as_of: Option<i64>,
    pub include_human_only_states: bool,
    pub exclude_session: Option<&'a ExcludeSession>,
    /// `None` for keyword-only search (writes zero additional bytes to keep baseline hashes identical).
    pub semantic: Option<SemanticMergeKey<'a>>,
}

/// Compute a canonical 32-byte hash over all semantic recall request parameters.
pub fn recall_query_hash(input: &RecallQueryHashInput<'_>) -> [u8; 32] {
    let mut h = CanonicalHasher::new(DOMAIN_RECALL_QUERY_HASH);
    h.update_list_len(input.queries.len());
    for q in input.queries {
        h.update_str(q);
    }
    h.update_str(input.layer.as_str());
    match input.projects {
        RecallProjectFilter::GlobalOnly => h.update_str("global_only"),
        RecallProjectFilter::All => h.update_str("all"),
        RecallProjectFilter::Only(pid) => {
            h.update_str("only");
            h.update_str(pid.as_str());
        }
    }
    h.update_opt_i64(input.after);
    h.update_opt_i64(input.before);
    h.update_opt_i64(input.as_of);
    h.update_bool(input.include_human_only_states);
    match input.exclude_session {
        None => h.update_bool(false),
        Some(ex) => {
            h.update_bool(true);
            h.update_str(&ex.provider);
            h.update_str(&ex.native_session_id);
        }
    }
    // Never write a single byte when `semantic` is `None` so keyword-only cursor hashes stay
    // byte-for-byte identical to the pre-semantic baseline (§4.6).
    if let Some(sem) = input.semantic {
        h.update_str(sem.spec_id);
        h.update_u64(canonical_score(sem.threshold).to_bits());
        h.update_u64(u64::from(sem.merge_version));
    }
    h.finalize()
}

/// Coarse classification of an opaque cursor before full query-hash validation (§4.6).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecallCursorKind {
    KeywordOnly,
    Semantic,
    Invalid,
}

/// Decoded pagination position inside an opaque `recall` cursor (§3.6).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "m", rename_all = "snake_case")]
pub enum RecallCursorPosition {
    Search {
        score_bits: u64,
        time: i64,
        id: String,
        is_memory: bool,
    },
    Enum {
        time: i64,
        id: String,
        is_memory: bool,
    },
}

#[derive(Debug, Serialize, Deserialize)]
struct CursorPayload {
    v: u8,
    qh: String,
    pos: RecallCursorPosition,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    sem: Option<bool>,
}

fn encode_cursor_payload(
    query_hash: &[u8; 32],
    position: &RecallCursorPosition,
    sem: Option<bool>,
) -> String {
    let payload = CursorPayload {
        v: 1,
        qh: base64url_encode(query_hash),
        pos: position.clone(),
        sem,
    };
    let json_bytes = serde_json::to_vec(&payload).unwrap_or_default();
    let mut out = String::with_capacity(CURSOR_PREFIX.len() + (json_bytes.len() * 4).div_ceil(3));
    out.push_str(CURSOR_PREFIX);
    out.push_str(&base64url_encode(&json_bytes));
    out
}

/// Encode an opaque recall cursor binding `query_hash` and `position` (§3.6).
pub fn encode_recall_cursor(query_hash: &[u8; 32], position: &RecallCursorPosition) -> String {
    encode_cursor_payload(query_hash, position, None)
}

/// Encode an opaque recall cursor for a semantic-merged search page (§4.6).
pub fn encode_semantic_recall_cursor(
    query_hash: &[u8; 32],
    position: &RecallCursorPosition,
) -> String {
    encode_cursor_payload(query_hash, position, Some(true))
}

fn parse_cursor_payload(cursor: &str) -> Result<(CursorPayload, Vec<u8>), RecallInvalidReason> {
    if cursor.len() > MAX_CURSOR_BYTES {
        return Err(RecallInvalidReason::InvalidCursor);
    }
    let Some(encoded) = cursor.strip_prefix(CURSOR_PREFIX) else {
        return Err(RecallInvalidReason::InvalidCursor);
    };
    let bytes = base64url_decode(encoded).ok_or(RecallInvalidReason::InvalidCursor)?;
    let payload: CursorPayload =
        serde_json::from_slice(&bytes).map_err(|_| RecallInvalidReason::InvalidCursor)?;
    if payload.v != 1 {
        return Err(RecallInvalidReason::InvalidCursor);
    }
    let hash_bytes = base64url_decode(&payload.qh).ok_or(RecallInvalidReason::InvalidCursor)?;
    if let RecallCursorPosition::Search { score_bits, .. } = &payload.pos
        && !f64::from_bits(*score_bits).is_finite()
    {
        return Err(RecallInvalidReason::InvalidCursor);
    }
    Ok((payload, hash_bytes))
}

/// Inspect whether `cursor` is a syntactically valid keyword-only cursor, semantic cursor, or invalid.
pub fn inspect_recall_cursor(cursor: &str) -> RecallCursorKind {
    match parse_cursor_payload(cursor) {
        Ok((payload, _)) => {
            if payload.sem == Some(true) {
                RecallCursorKind::Semantic
            } else {
                RecallCursorKind::KeywordOnly
            }
        }
        Err(_) => RecallCursorKind::Invalid,
    }
}

/// Decode and validate an opaque recall cursor against `expected_query_hash` and query mode (§3.6).
pub fn decode_recall_cursor(
    cursor: &str,
    expected_query_hash: &[u8; 32],
    expect_search: bool,
) -> Result<RecallCursorPosition, RecallInvalidReason> {
    let (payload, hash_bytes) = parse_cursor_payload(cursor)?;
    if hash_bytes.as_slice() != expected_query_hash {
        return Err(RecallInvalidReason::CursorQueryMismatch);
    }
    let mode_matches = match &payload.pos {
        RecallCursorPosition::Search { .. } => expect_search,
        RecallCursorPosition::Enum { .. } => !expect_search,
    };
    if !mode_matches {
        return Err(RecallInvalidReason::CursorQueryMismatch);
    }
    Ok(payload.pos)
}

/// Extract a deterministic snippet of at most `max_chars` Unicode scalar values from `text`, around
/// the bytes `shown` of it, or from its beginning (§3.6).
///
/// Returned `char_start..char_end` are exact Unicode scalar offsets into `text` such that slicing
/// `text` by those char offsets equals `snippet.text`.
pub fn extract_snippet(text: &str, shown: Option<Range<usize>>, max_chars: usize) -> Snippet {
    let (mut offsets, chars): (Vec<usize>, Vec<char>) = text.char_indices().unzip();
    offsets.push(text.len());
    let limit = max_chars.max(1);

    let (char_start, char_end) = if chars.len() <= limit {
        (0, chars.len())
    } else if let Some(shown) = shown {
        let char_at = |byte| offsets.partition_point(|offset| *offset < byte);
        compute_snippet_window(&chars, &(char_at(shown.start)..char_at(shown.end)), limit)
    } else {
        (0, trim_end_to_boundary(&chars, 0, limit, 0))
    };

    let offset_of = |at: usize| offsets.get(at).copied().unwrap_or(text.len());
    let bytes = offset_of(char_start)..offset_of(char_end);
    Snippet {
        text: text.get(bytes).unwrap_or("").to_string(),
        char_start,
        char_end,
    }
}

/// Up to a third of the window goes to what is in front of `shown`, unless `shown` needs the room.
fn compute_snippet_window(chars: &[char], shown: &Range<usize>, limit: usize) -> (usize, usize) {
    let lead = (limit / 3).min(limit.saturating_sub(shown.len()));
    let start = shown.start.saturating_sub(lead);
    let end = start.saturating_add(limit).min(chars.len());
    let start = if end == chars.len() {
        end.saturating_sub(limit)
    } else {
        start
    };
    let start = trim_start_to_boundary(chars, start, shown.start);
    (start, trim_end_to_boundary(chars, start, end, shown.end))
}

fn trim_start_to_boundary(chars: &[char], start: usize, hit_start: usize) -> usize {
    if start == 0 {
        return 0;
    }
    // Only adjust if cutting through the middle of an ASCII alphanumeric word.
    let prev_word = chars
        .get(start - 1)
        .is_some_and(char::is_ascii_alphanumeric);
    let curr_word = chars.get(start).is_some_and(char::is_ascii_alphanumeric);
    if !prev_word || !curr_word {
        return start;
    }
    let max_shift = start.saturating_add(16).min(hit_start);
    for idx in start..max_shift {
        if chars.get(idx).is_some_and(|c| !c.is_ascii_alphanumeric()) {
            let next = idx + 1;
            if next <= hit_start {
                return next;
            }
            break;
        }
    }
    start
}

fn trim_end_to_boundary(chars: &[char], start: usize, end: usize, required_end: usize) -> usize {
    if end >= chars.len() {
        return chars.len();
    }
    let prev_word = end > start && chars.get(end - 1).is_some_and(char::is_ascii_alphanumeric);
    let next_word = chars.get(end).is_some_and(char::is_ascii_alphanumeric);
    if !prev_word || !next_word {
        return end;
    }
    let floor = end.saturating_sub(16).max(required_end).max(start + 1);
    for idx in (floor..end).rev() {
        if chars.get(idx).is_some_and(|c| !c.is_ascii_alphanumeric()) {
            return idx;
        }
    }
    end
}

/// Returns whether a normalized deleted-event text reaches the minimum §3.10 character threshold
/// to ever match another event (exact match requires >= 8 chars; proper containment requires weight >= 16).
pub fn is_deleted_text_eligible_for_sharing(deleted_norm: &str) -> bool {
    deleted_norm.chars().count() >= MIN_SHARING_TEXT_MATCH_CHARS
}

/// Compute the §3.10 partial-containment weight: ASCII char = 1, any other char = 2.
pub fn sharing_text_weight(norm_text: &str) -> usize {
    norm_text
        .chars()
        .map(|ch| 2 - usize::from(ch.is_ascii()))
        .sum()
}

/// Returns `true` iff `other_norm` contains `deleted_norm` and meets §3.10's copy threshold (§3.6).
pub fn event_shares_deleted_text(deleted_norm: &str, other_norm: &str) -> bool {
    if !is_deleted_text_eligible_for_sharing(deleted_norm) {
        return false;
    }
    if other_norm == deleted_norm {
        return true;
    }
    sharing_text_weight(deleted_norm) >= MIN_SHARING_PARTIAL_WEIGHT
        && other_norm.contains(deleted_norm)
}

const B64URL_ALPHABET: &[u8; 64] =
    b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

fn base64url_encode(input: &[u8]) -> String {
    let mut out = String::with_capacity((input.len() * 4).div_ceil(3));
    for chunk in input.chunks(3) {
        let b0 = u32::from(chunk.first().copied().unwrap_or(0));
        let b1 = u32::from(chunk.get(1).copied().unwrap_or(0));
        let b2 = u32::from(chunk.get(2).copied().unwrap_or(0));
        let triple = (b0 << 16) | (b1 << 8) | b2;

        push_b64_char(&mut out, (triple >> 18) & 0x3F);
        push_b64_char(&mut out, (triple >> 12) & 0x3F);
        if chunk.len() >= 2 {
            push_b64_char(&mut out, (triple >> 6) & 0x3F);
        }
        if chunk.len() == 3 {
            push_b64_char(&mut out, triple & 0x3F);
        }
    }
    out
}

fn push_b64_char(out: &mut String, idx: u32) {
    if let Ok(i) = usize::try_from(idx)
        && let Some(&byte) = B64URL_ALPHABET.get(i)
    {
        out.push(char::from(byte));
    }
}

fn base64url_val(byte: u8) -> Option<u32> {
    match byte {
        b'A'..=b'Z' => Some(u32::from(byte - b'A')),
        b'a'..=b'z' => Some(u32::from(byte - b'a') + 26),
        b'0'..=b'9' => Some(u32::from(byte - b'0') + 52),
        b'-' => Some(62),
        b'_' => Some(63),
        _ => None,
    }
}

fn base64url_decode(input: &str) -> Option<Vec<u8>> {
    let bytes = input.as_bytes();
    if bytes.len() % 4 == 1 {
        return None;
    }
    let mut out = Vec::with_capacity((bytes.len() * 3) / 4);
    for chunk in bytes.chunks(4) {
        match chunk {
            [c0, c1, c2, c3] => {
                let v = (base64url_val(*c0)? << 18)
                    | (base64url_val(*c1)? << 12)
                    | (base64url_val(*c2)? << 6)
                    | base64url_val(*c3)?;
                out.push(((v >> 16) & 0xFF) as u8);
                out.push(((v >> 8) & 0xFF) as u8);
                out.push((v & 0xFF) as u8);
            }
            [c0, c1, c2] => {
                let v2 = base64url_val(*c2)?;
                if (v2 & 0x03) != 0 {
                    return None;
                }
                let v = (base64url_val(*c0)? << 18) | (base64url_val(*c1)? << 12) | (v2 << 6);
                out.push(((v >> 16) & 0xFF) as u8);
                out.push(((v >> 8) & 0xFF) as u8);
            }
            [c0, c1] => {
                let v1 = base64url_val(*c1)?;
                if (v1 & 0x0F) != 0 {
                    return None;
                }
                let v = (base64url_val(*c0)? << 18) | (v1 << 12);
                out.push(((v >> 16) & 0xFF) as u8);
            }
            _ => return None,
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lexical::{build_fts_query, tokenize};
    use crate::model::QuotedSpan;
    use crate::quote::slice_by_char_span;

    #[test]
    fn idf_and_coverage_weight_rare_terms_higher() {
        let idf_rare = compute_idf(100, 1);
        let idf_common = compute_idf(100, 80);
        assert!(idf_rare > idf_common);
        assert!(idf_common > 0.0);
        assert_eq!(compute_idf(0, 0), 1.0);

        let q = build_fts_query("rareword commonword").unwrap();
        let tok_rare_only = tokenize("contains rareword only");
        let tok_common_only = tokenize("contains commonword only");
        let lookup = |qt: &QueryTerm| {
            if qt.term == "rareword" {
                idf_rare
            } else {
                idf_common
            }
        };

        let cov_rare = compute_coverage(&q.terms, &DocTokenSet::new(&tok_rare_only), &lookup);
        let cov_common = compute_coverage(&q.terms, &DocTokenSet::new(&tok_common_only), &lookup);
        assert!(cov_rare > cov_common);
        assert!(cov_rare > 0.6);
        assert!(cov_common < 0.4);
    }

    #[test]
    fn hybrid_score_and_match_quality_follow_spec_thresholds() {
        assert_eq!(classify_match_quality(0.6), MatchQuality::Strong);
        assert_eq!(classify_match_quality(0.599_999), MatchQuality::Weak);
        assert_eq!(classify_match_quality(0.3), MatchQuality::Weak);
        assert_eq!(classify_match_quality(0.299_999), MatchQuality::None);
        assert_eq!(classify_match_quality(f64::NAN), MatchQuality::None);

        let approved = compute_hybrid_score(1.0, 1.0, RecallTrustTier::HumanApproved);
        let verbatim = compute_hybrid_score(1.0, 1.0, RecallTrustTier::HumanVerbatim);
        let policy = compute_hybrid_score(1.0, 1.0, RecallTrustTier::PolicyOverride);
        let l1_human = compute_hybrid_score(1.0, 1.0, RecallTrustTier::HumanTranscript);
        let proposed = compute_hybrid_score(1.0, 1.0, RecallTrustTier::Proposed);
        let l1_other = compute_hybrid_score(1.0, 1.0, RecallTrustTier::OtherTranscript);

        assert!((approved - 1.0).abs() < 1e-12);
        assert!((verbatim - 0.95).abs() < 1e-12);
        assert!((policy - 0.85).abs() < 1e-12);
        assert!((l1_human - 0.80).abs() < 1e-12);
        assert!((proposed - 0.70).abs() < 1e-12);
        assert!((l1_other - 0.65).abs() < 1e-12);

        // Verify 0.6 / 0.4 blend explicitly.
        let blend = compute_hybrid_score(0.5, 1.0, RecallTrustTier::HumanApproved);
        assert!((blend - 0.7).abs() < 1e-12);
    }

    #[test]
    fn cursor_round_trips_and_rejects_tampering_or_query_change() {
        let queries = vec!["wal".to_string()];
        let filter = RecallProjectFilter::Only(ProjectId::from_raw("p1"));
        let h1 = recall_query_hash(&RecallQueryHashInput {
            queries: &queries,
            layer: RecallLayer::All,
            projects: &filter,
            after: Some(100),
            before: Some(200),
            as_of: None,
            include_human_only_states: false,
            exclude_session: None,
            semantic: None,
        });
        let h2 = recall_query_hash(&RecallQueryHashInput {
            queries: &["wal2".to_string()],
            layer: RecallLayer::All,
            projects: &filter,
            after: Some(100),
            before: Some(200),
            as_of: None,
            include_human_only_states: false,
            exclude_session: None,
            semantic: None,
        });
        assert_ne!(h1, h2);

        let pos = RecallCursorPosition::Search {
            score_bits: 0.85_f64.to_bits(),
            time: 12345,
            id: "m1".into(),
            is_memory: true,
        };
        let encoded = encode_recall_cursor(&h1, &pos);
        assert_eq!(decode_recall_cursor(&encoded, &h1, true), Ok(pos));
        assert_eq!(
            decode_recall_cursor(&encoded, &h2, true),
            Err(RecallInvalidReason::CursorQueryMismatch)
        );
        assert_eq!(
            decode_recall_cursor(&encoded, &h1, false),
            Err(RecallInvalidReason::CursorQueryMismatch)
        );
        assert_eq!(
            decode_recall_cursor("not-a-cursor", &h1, true),
            Err(RecallInvalidReason::InvalidCursor)
        );
        assert_eq!(
            decode_recall_cursor("rc1.!!!invalid!!!", &h1, true),
            Err(RecallInvalidReason::InvalidCursor)
        );
    }

    #[test]
    fn snippet_centers_around_match_within_400_chars_with_exact_char_offsets() {
        let mut full = "前缀说明文字 ".repeat(80); // ~560 chars
        full.push_str("这里讨论了 SQLite 3.51.3 死锁检测方案");
        full.push_str(&" 后缀说明文字".repeat(80));

        let version = full.find("3.51.3").unwrap();
        let snip = extract_snippet(&full, Some(version..version + 6), MAX_SNIPPET_CHARS);

        assert!(snip.text.chars().count() <= MAX_SNIPPET_CHARS);
        assert!(snip.text.contains("SQLite 3.51.3 死锁检测"));
        assert_eq!(
            slice_by_char_span(&full, QuotedSpan::new(snip.char_start, snip.char_end)),
            Some(snip.text.as_str())
        );
        assert_eq!(snip.char_end - snip.char_start, snip.text.chars().count());
    }

    #[test]
    fn sharing_thresholds_respect_spec() {
        // Exact match requires >= 8 chars.
        assert!(!event_shares_deleted_text("1234567", "1234567"));
        assert!(event_shares_deleted_text("12345678", "12345678"));
        // Partial match requires ASCII=1 / non-ASCII=2 weight >= 16.
        assert!(!event_shares_deleted_text(
            "continue",
            "please continue now"
        ));
        assert!(event_shares_deleted_text(
            "sixteen_char_str",
            "prefix sixteen_char_str suffix"
        ));
        assert!(event_shares_deleted_text(
            "八个中文字符恰好",
            "前面八个中文字符恰好后面"
        ));
        assert!(!event_shares_deleted_text(
            "七个中文字啊吧",
            "前面七个中文字啊吧后面"
        ));
    }

    #[test]
    fn common_term_threshold_uses_max_of_2000_and_20_percent() {
        assert_eq!(common_term_df_threshold(0), 2_000);
        assert_eq!(common_term_df_threshold(5_000), 2_000);
        assert_eq!(common_term_df_threshold(10_000), 2_000);
        assert_eq!(common_term_df_threshold(10_001), 2_001);
        assert_eq!(common_term_df_threshold(100_000), 20_000);
    }

    #[test]
    fn a_snippet_has_the_whole_word_if_that_fits() {
        for (before, word) in [(0, 390), (50, 390), (1_000, 400), (133, 267), (134, 268)] {
            for after in [0, 7, 1_000] {
                let text = format!(
                    "{}{} {}",
                    "ab ".repeat(before / 3 + 1),
                    "w".repeat(word),
                    "cd ".repeat(after)
                );
                let start = text.find('w').unwrap();
                let shown = extract_snippet(&text, Some(start..start + word), MAX_SNIPPET_CHARS);
                assert!(shown.text.contains(&"w".repeat(word)), "{shown:?}");
                assert!(shown.text.len() <= MAX_SNIPPET_CHARS);
                assert_eq!(text[shown.char_start..shown.char_end], shown.text);
            }
        }
        // Of a longer one, the beginning is shown.
        let text = format!("some words {}", "w".repeat(500));
        let shown = extract_snippet(&text, Some(11..511), MAX_SNIPPET_CHARS);
        assert_eq!(shown.text, "w".repeat(MAX_SNIPPET_CHARS));
        assert_eq!(shown.char_start, 11);
    }

    #[test]
    fn rrf_score_adds_one_reciprocal_rank_per_list() {
        assert!((compute_rrf_score(Some(1), None) - 1.0 / 61.0).abs() < 1e-12);
        assert!((compute_rrf_score(None, Some(1)) - 1.0 / 61.0).abs() < 1e-12);
        let both = compute_rrf_score(Some(2), Some(3));
        assert!((both - (1.0 / 62.0 + 1.0 / 63.0)).abs() < 1e-12);
        assert_eq!(compute_rrf_score(None, None), 0.0);
        assert_eq!(compute_rrf_score(Some(0), Some(0)), 0.0);

        // Past the list depth, a keyword rank no longer lifts a semantic match, and keyword-only
        // results come after every semantic one, still in order.
        assert!(compute_rrf_score(Some(50), Some(3)) > compute_rrf_score(None, Some(3)));
        assert_eq!(
            compute_rrf_score(Some(51), Some(3)).to_bits(),
            compute_rrf_score(None, Some(3)).to_bits()
        );
        assert!(compute_rrf_score(Some(51), None) < compute_rrf_score(None, Some(50)));
        assert!(compute_rrf_score(Some(52), None) < compute_rrf_score(Some(51), None));
    }

    #[test]
    fn recall_query_hash_matches_hardcoded_baseline_when_semantic_is_none() {
        use crate::hash::sha256_hex;

        let queries = vec!["wal".to_string()];
        let filter = RecallProjectFilter::Only(ProjectId::from_raw("p1"));
        let base_input = RecallQueryHashInput {
            queries: &queries,
            layer: RecallLayer::All,
            projects: &filter,
            after: Some(100),
            before: Some(200),
            as_of: None,
            include_human_only_states: false,
            exclude_session: None,
            semantic: None,
        };
        let baseline = recall_query_hash(&base_input);
        // Pre-semantic baseline digest computed directly from the original field layout:
        // confirms zero extra bytes are fed into the hasher when `semantic` is `None`.
        let hex = baseline.iter().fold(String::with_capacity(64), |mut s, b| {
            use std::fmt::Write as _;
            let _ = write!(s, "{b:02x}");
            s
        });
        assert_eq!(
            hex,
            "19ea1b71baec1af52586bf1a0f43ef041a2c1817978f4111b62215aeb12f410c"
        );

        let spec_a = sha256_hex(b"spec-a");
        let spec_b = sha256_hex(b"spec-b");
        let h_sem = recall_query_hash(&RecallQueryHashInput {
            semantic: Some(SemanticMergeKey {
                spec_id: &spec_a,
                threshold: 0.75,
                merge_version: SEMANTIC_MERGE_VERSION,
            }),
            ..base_input
        });
        let h_diff_spec = recall_query_hash(&RecallQueryHashInput {
            semantic: Some(SemanticMergeKey {
                spec_id: &spec_b,
                threshold: 0.75,
                merge_version: SEMANTIC_MERGE_VERSION,
            }),
            ..base_input
        });
        let h_diff_thresh = recall_query_hash(&RecallQueryHashInput {
            semantic: Some(SemanticMergeKey {
                spec_id: &spec_a,
                threshold: 0.80,
                merge_version: SEMANTIC_MERGE_VERSION,
            }),
            ..base_input
        });
        let h_diff_ver = recall_query_hash(&RecallQueryHashInput {
            semantic: Some(SemanticMergeKey {
                spec_id: &spec_a,
                threshold: 0.75,
                merge_version: SEMANTIC_MERGE_VERSION + 1,
            }),
            ..base_input
        });

        let unique = std::collections::BTreeSet::from([
            baseline,
            h_sem,
            h_diff_spec,
            h_diff_thresh,
            h_diff_ver,
        ]);
        assert_eq!(unique.len(), 5);

        let pos = RecallCursorPosition::Search {
            score_bits: 0.5_f64.to_bits(),
            time: 1000,
            id: "m1".into(),
            is_memory: true,
        };
        let kw_cursor = encode_recall_cursor(&baseline, &pos);
        let sem_cursor = encode_semantic_recall_cursor(&h_sem, &pos);
        assert_eq!(
            inspect_recall_cursor(&kw_cursor),
            RecallCursorKind::KeywordOnly
        );
        assert_eq!(
            inspect_recall_cursor(&sem_cursor),
            RecallCursorKind::Semantic
        );
        assert_eq!(inspect_recall_cursor("bad"), RecallCursorKind::Invalid);
        // Keyword cursor JSON must omit `sem` completely so it stays byte-for-byte identical.
        let decoded_kw = base64url_decode(kw_cursor.strip_prefix(CURSOR_PREFIX).unwrap()).unwrap();
        let kw_json: serde_json::Value = serde_json::from_slice(&decoded_kw).unwrap();
        assert!(kw_json.get("sem").is_none());
    }
}
