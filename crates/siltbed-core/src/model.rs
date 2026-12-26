use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Maximum title length in Unicode scalar values (chars) per §3.3.
pub const MAX_TITLE_CHARS: usize = 200;

/// Maximum body size in UTF-8 bytes (16 KiB) per §3.3.
pub const MAX_BODY_BYTES: usize = 16 * 1024;

/// Maximum reason length in Unicode scalar values (chars) per §3.3.
pub const MAX_REASON_CHARS: usize = 500;

/// Maximum quote size in UTF-8 bytes (4 KiB) per §3.3.
pub const MAX_QUOTE_BYTES: usize = 4 * 1024;

/// Maximum number of attached `refs` per memory version per §3.3.
pub const MAX_REFS_COUNT: usize = 32;

/// Default TTL for `handoff` memories (14 days in milliseconds).
pub const HANDOFF_DEFAULT_TTL_MS: i64 = 14 * 24 * 60 * 60 * 1_000;

/// Retention TTL for `idempotency_key` records (24 hours in milliseconds).
pub const IDEMPOTENCY_TTL_MS: i64 = 24 * 60 * 60 * 1_000;

/// Maximum length of a valid `provider` identifier per §3.3 (`[a-z][a-z0-9_]{0,31}`).
pub const MAX_PROVIDER_LEN: usize = 32;

/// Maximum length of a valid `native_session_id` per §3.3 (`[A-Za-z0-9._:-]{1,128}`).
pub const MAX_NATIVE_SESSION_ID_LEN: usize = 128;

/// Maximum length of a valid `topic_key` per §3.3 (`[a-z0-9][a-z0-9._/-]{0,127}`).
pub const MAX_TOPIC_KEY_LEN: usize = 128;

/// Maximum length of a stored `git_branch` per §3.3 (`[A-Za-z0-9._/-]{1,200}`).
pub const MAX_GIT_BRANCH_LEN: usize = 200;

/// Returns `true` if `ch` is one of the invisible / format control characters
/// enumerated in §3.1 (disallowed in `human_verbatim` and stripped in `bootstrap`).
pub const fn is_invisible_format_char(ch: char) -> bool {
    matches!(
        ch as u32,
        0x00AD                // SOFT HYPHEN
        | 0x034F              // COMBINING GRAPHEME JOINER
        | 0x061C              // ARABIC LETTER MARK
        | 0x115F..=0x1160     // HANGUL CHOSEONG / JUNGSEONG FILLER
        | 0x17B4..=0x17B5     // KHMER VOWEL INHERENT AQ / AA
        | 0x180B..=0x180F     // MONGOLIAN FREE VARIATION SELECTORS & VOWEL SEPARATOR
        | 0x200B..=0x200F     // ZERO WIDTH SPACE .. RLM
        | 0x202A..=0x202E     // BIDI EMBEDDING / OVERRIDE
        | 0x2060..=0x206F     // WORD JOINER & INVISIBLE OPERATORS
        | 0x3164              // HANGUL FILLER
        | 0xFE00..=0xFE0F     // VARIATION SELECTORS
        | 0xFEFF              // ZERO WIDTH NO-BREAK SPACE (BOM)
        | 0xFFA0              // HALFWIDTH HANGUL FILLER
        | 0xE0000..=0xE0FFF   // TAGS & VARIATION SELECTORS SUPPLEMENT
    )
}

/// Returns `true` if `s` matches `[a-z][a-z0-9_]{0,31}` per §3.3.
pub fn is_valid_provider(s: &str) -> bool {
    let bytes = s.as_bytes();
    let Some(&first) = bytes.first() else {
        return false;
    };
    bytes.len() <= MAX_PROVIDER_LEN
        && first.is_ascii_lowercase()
        && bytes
            .iter()
            .all(|&b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

/// Returns `true` if `s` matches `[A-Za-z0-9._:-]{1,128}` per §3.3.
pub fn is_valid_native_session_id(s: &str) -> bool {
    let bytes = s.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= MAX_NATIVE_SESSION_ID_LEN
        && bytes
            .iter()
            .all(|&b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'-'))
}

/// Returns `true` if `s` matches `[a-z0-9][a-z0-9._/-]{0,127}` per §3.3.
pub fn is_valid_topic_key(s: &str) -> bool {
    let bytes = s.as_bytes();
    let Some(&first) = bytes.first() else {
        return false;
    };
    bytes.len() <= MAX_TOPIC_KEY_LEN
        && (first.is_ascii_lowercase() || first.is_ascii_digit())
        && bytes.iter().all(|&b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'/' | b'-')
        })
}

/// Returns `true` if `s` matches `[A-Za-z0-9._/-]{1,200}` per §3.3.
pub fn is_valid_git_branch(s: &str) -> bool {
    let bytes = s.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= MAX_GIT_BRANCH_LEN
        && bytes
            .iter()
            .all(|&b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'/' | b'-'))
}

/// Half-open character span `[char_start, char_end)` inside a message text.
///
/// Offsets are Unicode scalar value (`char`) indices, matching `siltbed-core::redact`
/// offset mapping and `memory_evidence(span_start, span_end)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct QuotedSpan {
    pub char_start: usize,
    pub char_end: usize,
}

impl QuotedSpan {
    pub const fn new(char_start: usize, char_end: usize) -> Self {
        Self {
            char_start,
            char_end,
        }
    }

    pub const fn is_empty(&self) -> bool {
        self.char_start >= self.char_end
    }

    /// Returns `true` iff two non-empty half-open char spans overlap.
    pub const fn overlaps(&self, other: Self) -> bool {
        !self.is_empty()
            && !other.is_empty()
            && self.char_start < other.char_end
            && other.char_start < self.char_end
    }
}

/// The same characters covered by as few spans as possible, in order.
pub fn merge_quoted_spans(spans: &[QuotedSpan]) -> Vec<QuotedSpan> {
    let mut sorted: Vec<QuotedSpan> = spans.iter().copied().filter(|s| !s.is_empty()).collect();
    sorted.sort_unstable_by_key(|s| s.char_start);
    let mut merged: Vec<QuotedSpan> = Vec::with_capacity(sorted.len());
    for span in sorted {
        match merged.last_mut() {
            Some(last) if span.char_start <= last.char_end => {
                last.char_end = last.char_end.max(span.char_end);
            }
            _ => merged.push(span),
        }
    }
    merged
}

/// Whether every character covered by `inner` is covered by `outer` too.
pub fn quoted_spans_cover(outer: &[QuotedSpan], inner: &[QuotedSpan]) -> bool {
    merge_quoted_spans(&[outer, inner].concat()) == merge_quoted_spans(outer)
}

/// Built-in conversation transcript sources registered in Siltbed (§8.1, §8.5).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SourceProvider {
    ClaudeCode,
    Codex,
    Antigravity,
}

impl SourceProvider {
    /// All built-in conversation sources in canonical display order.
    pub const ALL: [Self; 3] = [Self::ClaudeCode, Self::Codex, Self::Antigravity];

    /// Stable lowercase identifier stored in `store.db` (`claude_code`, `codex`, `antigravity`).
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ClaudeCode => "claude_code",
            Self::Codex => "codex",
            Self::Antigravity => "antigravity",
        }
    }

    /// Canonical CLI kebab-case name (`claude-code`, `codex`, `antigravity`).
    pub const fn cli_name(self) -> &'static str {
        match self {
            Self::ClaudeCode => "claude-code",
            Self::Codex => "codex",
            Self::Antigravity => "antigravity",
        }
    }

    /// Human-readable display name.
    pub const fn display_name(self) -> &'static str {
        match self {
            Self::ClaudeCode => "Claude Code",
            Self::Codex => "Codex",
            Self::Antigravity => "Antigravity",
        }
    }

    /// Default vendor root directory relative to the user's home directory.
    pub const fn default_rel_dir(self) -> &'static str {
        match self {
            Self::ClaudeCode => ".claude",
            Self::Codex => ".codex",
            Self::Antigravity => ".gemini",
        }
    }

    /// Parse a CLI or wire source name (`claude-code`, `claude_code`, `codex`, `antigravity`).
    pub fn parse_cli(s: &str) -> Option<Self> {
        match s {
            "claude-code" | "claude_code" => Some(Self::ClaudeCode),
            "codex" => Some(Self::Codex),
            "antigravity" => Some(Self::Antigravity),
            _ => None,
        }
    }
}

impl FromStr for SourceProvider {
    type Err = ParseEnumError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "claude_code" => Ok(Self::ClaudeCode),
            "codex" => Ok(Self::Codex),
            "antigravity" => Ok(Self::Antigravity),
            _ => Err(ParseEnumError {
                kind: "source_provider",
            }),
        }
    }
}

/// Global agent access tier persisted in `store.db` (§3.1, §3.5).
///
/// Ordered strictly from most restrictive to most permissive:
/// `HumanOnly < WriteOnly < Full`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentAccessMode {
    HumanOnly,
    WriteOnly,
    Full,
}

impl AgentAccessMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::HumanOnly => "human_only",
            Self::WriteOnly => "write_only",
            Self::Full => "full",
        }
    }

    pub const fn cli_str(self) -> &'static str {
        match self {
            Self::HumanOnly => "human-only",
            Self::WriteOnly => "write-only",
            Self::Full => "full",
        }
    }

    /// Return the stricter of two access tiers (`HumanOnly < WriteOnly < Full`).
    #[must_use]
    pub const fn strictest(self, other: Self) -> Self {
        match (self, other) {
            (Self::HumanOnly, _) | (_, Self::HumanOnly) => Self::HumanOnly,
            (Self::WriteOnly, _) | (_, Self::WriteOnly) => Self::WriteOnly,
            (Self::Full, Self::Full) => Self::Full,
        }
    }

    pub const fn allows_read(self) -> bool {
        matches!(self, Self::Full)
    }

    pub const fn allows_remember(self) -> bool {
        matches!(self, Self::WriteOnly | Self::Full)
    }

    pub const fn allows_archive(self) -> bool {
        matches!(self, Self::Full)
    }
}

impl FromStr for AgentAccessMode {
    type Err = ParseEnumError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "human_only" => Ok(Self::HumanOnly),
            "write_only" => Ok(Self::WriteOnly),
            "full" => Ok(Self::Full),
            _ => Err(ParseEnumError {
                kind: "agent_access_mode",
            }),
        }
    }
}

/// Coarse role recorded in a vendor transcript.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TranscriptRole {
    User,
    Assistant,
    System,
}

impl TranscriptRole {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Assistant => "assistant",
            Self::System => "system",
        }
    }
}

impl FromStr for TranscriptRole {
    type Err = ParseEnumError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "user" => Ok(Self::User),
            "assistant" => Ok(Self::Assistant),
            "system" => Ok(Self::System),
            _ => Err(ParseEnumError {
                kind: "transcript_role",
            }),
        }
    }
}

/// Verified or classified author of an L1 `MessageEvent`.
///
/// Protocol `role = user` does **not** imply `Human` (delegated prompts,
/// compaction summaries, and task notifications share the `user` transport role).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthorKind {
    Human,
    Agent,
    Harness,
    Compaction,
    Unknown,
}

impl AuthorKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Human => "human",
            Self::Agent => "agent",
            Self::Harness => "harness",
            Self::Compaction => "compaction",
            Self::Unknown => "unknown",
        }
    }
}

impl FromStr for AuthorKind {
    type Err = ParseEnumError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "human" => Ok(Self::Human),
            "agent" => Ok(Self::Agent),
            "harness" => Ok(Self::Harness),
            "compaction" => Ok(Self::Compaction),
            "unknown" => Ok(Self::Unknown),
            _ => Err(ParseEnumError {
                kind: "author_kind",
            }),
        }
    }
}

/// How an event entered its originating session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OriginKind {
    Direct,
    Delegated,
    Unknown,
}

impl OriginKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Direct => "direct",
            Self::Delegated => "delegated",
            Self::Unknown => "unknown",
        }
    }
}

impl FromStr for OriginKind {
    type Err = ParseEnumError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "direct" => Ok(Self::Direct),
            "delegated" => Ok(Self::Delegated),
            "unknown" => Ok(Self::Unknown),
            _ => Err(ParseEnumError {
                kind: "origin_kind",
            }),
        }
    }
}

/// Kind of logical project container.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProjectKind {
    Repo,
    Dir,
    Unsorted,
}

impl ProjectKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Repo => "repo",
            Self::Dir => "dir",
            Self::Unsorted => "unsorted",
        }
    }
}

impl FromStr for ProjectKind {
    type Err = ParseEnumError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "repo" => Ok(Self::Repo),
            "dir" => Ok(Self::Dir),
            "unsorted" => Ok(Self::Unsorted),
            _ => Err(ParseEnumError {
                kind: "project_kind",
            }),
        }
    }
}

/// Visibility scope of an L2 refined memory.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Scope {
    Global,
    Project,
}

impl Scope {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Global => "global",
            Self::Project => "project",
        }
    }
}

impl FromStr for Scope {
    type Err = ParseEnumError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "global" => Ok(Self::Global),
            "project" => Ok(Self::Project),
            _ => Err(ParseEnumError { kind: "scope" }),
        }
    }
}

/// Lifecycle policy of an L2 refined memory (orthogonal to `Scope`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Lifecycle {
    Durable,
    Handoff,
}

impl Lifecycle {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Durable => "durable",
            Self::Handoff => "handoff",
        }
    }
}

impl FromStr for Lifecycle {
    type Err = ParseEnumError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "durable" => Ok(Self::Durable),
            "handoff" => Ok(Self::Handoff),
            _ => Err(ParseEnumError { kind: "lifecycle" }),
        }
    }
}

/// Fixed taxonomy of L2 refined memories.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Category {
    Preference,
    Decision,
    Fact,
    Lesson,
    Workflow,
}

impl Category {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Preference => "preference",
            Self::Decision => "decision",
            Self::Fact => "fact",
            Self::Lesson => "lesson",
            Self::Workflow => "workflow",
        }
    }
}

impl FromStr for Category {
    type Err = ParseEnumError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "preference" => Ok(Self::Preference),
            "decision" => Ok(Self::Decision),
            "fact" => Ok(Self::Fact),
            "lesson" => Ok(Self::Lesson),
            "workflow" => Ok(Self::Workflow),
            _ => Err(ParseEnumError { kind: "category" }),
        }
    }
}

/// Epistemic stance of an L2 memory version.
///
/// Separate from review state (`HeadState::Dismissed`): a `Rejected` stance records
/// an explicitly ruled-out approach so future sessions do not re-propose it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Stance {
    Affirmed,
    Rejected,
}

impl Stance {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Affirmed => "affirmed",
            Self::Rejected => "rejected",
        }
    }
}

impl FromStr for Stance {
    type Err = ParseEnumError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "affirmed" => Ok(Self::Affirmed),
            "rejected" => Ok(Self::Rejected),
            _ => Err(ParseEnumError { kind: "stance" }),
        }
    }
}

/// Review state of a memory's latest (`head`) version.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HeadState {
    Proposed,
    Active,
    Dismissed,
}

impl HeadState {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Proposed => "proposed",
            Self::Active => "active",
            Self::Dismissed => "dismissed",
        }
    }
}

impl FromStr for HeadState {
    type Err = ParseEnumError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "proposed" => Ok(Self::Proposed),
            "active" => Ok(Self::Active),
            "dismissed" => Ok(Self::Dismissed),
            _ => Err(ParseEnumError { kind: "head_state" }),
        }
    }
}

/// Basis authorizing a version to occupy `effective_version_id` (eligible for `bootstrap`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EffectiveBasis {
    HumanApproved,
    HumanVerbatim,
    PolicyOverride,
}

impl EffectiveBasis {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::HumanApproved => "human_approved",
            Self::HumanVerbatim => "human_verbatim",
            Self::PolicyOverride => "policy_override",
        }
    }

    /// Whether this effective basis represents human-originated authorization
    /// (human approval or verified human verbatim words).
    pub const fn is_human_verified(self) -> bool {
        matches!(self, Self::HumanApproved | Self::HumanVerbatim)
    }
}

impl FromStr for EffectiveBasis {
    type Err = ParseEnumError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "human_approved" => Ok(Self::HumanApproved),
            "human_verbatim" => Ok(Self::HumanVerbatim),
            "policy_override" => Ok(Self::PolicyOverride),
            _ => Err(ParseEnumError {
                kind: "effective_basis",
            }),
        }
    }
}

/// Verification state of an L2 -> L1 evidence link.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SourceState {
    Pending,
    Matched,
    Ambiguous,
    Unmatched,
    Stale,
    Purged,
}

impl SourceState {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Matched => "matched",
            Self::Ambiguous => "ambiguous",
            Self::Unmatched => "unmatched",
            Self::Stale => "stale",
            Self::Purged => "purged",
        }
    }
}

impl FromStr for SourceState {
    type Err = ParseEnumError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "pending" => Ok(Self::Pending),
            "matched" => Ok(Self::Matched),
            "ambiguous" => Ok(Self::Ambiguous),
            "unmatched" => Ok(Self::Unmatched),
            "stale" => Ok(Self::Stale),
            "purged" => Ok(Self::Purged),
            _ => Err(ParseEnumError {
                kind: "source_state",
            }),
        }
    }
}

/// Qualitative confidence band returned by `recall`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MatchQuality {
    Strong,
    Weak,
    None,
}

/// Typed exact-match reference attached to an L2 memory version (`memory_refs`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RefKind {
    Tag,
    File,
    Repo,
    Command,
    Symbol,
    Url,
}

impl RefKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Tag => "tag",
            Self::File => "file",
            Self::Repo => "repo",
            Self::Command => "command",
            Self::Symbol => "symbol",
            Self::Url => "url",
        }
    }
}

impl FromStr for RefKind {
    type Err = ParseEnumError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "tag" => Ok(Self::Tag),
            "file" => Ok(Self::File),
            "repo" => Ok(Self::Repo),
            "command" => Ok(Self::Command),
            "symbol" => Ok(Self::Symbol),
            "url" => Ok(Self::Url),
            _ => Err(ParseEnumError { kind: "ref_kind" }),
        }
    }
}

/// Error returned when parsing an unrecognized enum string.
/// Deliberately omits the raw input string so logs/errors never leak untrusted text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ParseEnumError {
    pub kind: &'static str,
}

impl fmt::Display for ParseEnumError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "invalid {} value", self.kind)
    }
}

impl std::error::Error for ParseEnumError {}

/// Half-open validity interval `[valid_from, valid_to)` in UTC milliseconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ValidInterval {
    pub valid_from: Option<i64>,
    pub valid_to: Option<i64>,
}

/// Domain validation errors. Never echoes raw input values so logs/errors cannot leak secrets.
#[derive(Debug, Clone, Error, PartialEq, Eq)]
pub enum DomainError {
    #[error(
        "invalid validity interval: valid_to ({valid_to}) must be strictly greater than valid_from ({valid_from})"
    )]
    InvalidValidInterval { valid_from: i64, valid_to: i64 },
    #[error("global scope memory cannot specify a project_id")]
    GlobalWithProjectId,
    #[error("project scope memory requires a project_id")]
    ProjectMissingProjectId,
    #[error("handoff memory requires expires_at")]
    HandoffMissingExpiry,
    #[error("memory title must not be empty")]
    EmptyTitle,
    #[error("memory title must not contain control characters")]
    TitleContainsControlChar,
    #[error("field '{field}' must not contain NUL bytes")]
    ContainsNul { field: &'static str },
    #[error("field '{field}' does not satisfy identifier constraints")]
    InvalidIdentifier { field: &'static str },
    #[error("memory title exceeds maximum length ({actual} > {limit} chars)")]
    TitleTooLong { actual: usize, limit: usize },
    #[error("memory body exceeds maximum size ({actual} > {limit} bytes)")]
    BodyTooLong { actual: usize, limit: usize },
    #[error("reason exceeds maximum length ({actual} > {limit} chars)")]
    ReasonTooLong { actual: usize, limit: usize },
    #[error("quote exceeds maximum size ({actual} > {limit} bytes)")]
    QuoteTooLong { actual: usize, limit: usize },
    #[error("refs count exceeds maximum limit ({actual} > {limit})")]
    TooManyRefs { actual: usize, limit: usize },
    #[error("confidence must be finite and within [0.0, 1.0]")]
    InvalidConfidence,
    #[error("topic_key must not be empty when provided")]
    EmptyTopicKey,
}

impl ValidInterval {
    pub fn new(valid_from: Option<i64>, valid_to: Option<i64>) -> Result<Self, DomainError> {
        if let (Some(from), Some(to)) = (valid_from, valid_to)
            && to <= from
        {
            return Err(DomainError::InvalidValidInterval {
                valid_from: from,
                valid_to: to,
            });
        }
        Ok(Self {
            valid_from,
            valid_to,
        })
    }

    /// Returns whether the fact is valid at timestamp `as_of_ms` under `[valid_from, valid_to)`.
    pub fn contains(&self, as_of_ms: i64) -> bool {
        let after_start = self.valid_from.is_none_or(|from| as_of_ms >= from);
        let before_end = self.valid_to.is_none_or(|to| as_of_ms < to);
        after_start && before_end
    }
}

/// Reject NUL characters in any text field.
pub fn validate_no_nul(field: &'static str, text: &str) -> Result<(), DomainError> {
    if text.contains('\0') {
        return Err(DomainError::ContainsNul { field });
    }
    Ok(())
}

/// Validate core scope/lifecycle/title invariants for a memory write.
pub fn validate_memory_envelope(
    scope: Scope,
    project_id: Option<&str>,
    lifecycle: Lifecycle,
    expires_at: Option<i64>,
    title: &str,
) -> Result<(), DomainError> {
    match (scope, project_id) {
        (Scope::Global, Some(_)) => return Err(DomainError::GlobalWithProjectId),
        (Scope::Project, None) => return Err(DomainError::ProjectMissingProjectId),
        _ => {}
    }
    if lifecycle == Lifecycle::Handoff && expires_at.is_none() {
        return Err(DomainError::HandoffMissingExpiry);
    }
    validate_no_nul("title", title)?;
    if title.chars().any(char::is_control) {
        return Err(DomainError::TitleContainsControlChar);
    }
    if title.trim().is_empty() {
        return Err(DomainError::EmptyTitle);
    }
    Ok(())
}

/// Validate all §3.3 input limits, NUL/control rules, and `topic_key` syntax without truncation.
pub fn validate_remember_limits(
    title: &str,
    body: &str,
    reason: &str,
    quote: Option<&str>,
    refs_count: usize,
    confidence: f64,
    topic_key: Option<&str>,
) -> Result<(), DomainError> {
    validate_no_nul("title", title)?;
    if title.chars().any(char::is_control) {
        return Err(DomainError::TitleContainsControlChar);
    }
    if title.trim().is_empty() {
        return Err(DomainError::EmptyTitle);
    }
    let title_chars = title.chars().count();
    if title_chars > MAX_TITLE_CHARS {
        return Err(DomainError::TitleTooLong {
            actual: title_chars,
            limit: MAX_TITLE_CHARS,
        });
    }
    validate_no_nul("body", body)?;
    if body.len() > MAX_BODY_BYTES {
        return Err(DomainError::BodyTooLong {
            actual: body.len(),
            limit: MAX_BODY_BYTES,
        });
    }
    validate_reason_limit(reason)?;
    if let Some(q) = quote {
        validate_no_nul("quote", q)?;
        if q.len() > MAX_QUOTE_BYTES {
            return Err(DomainError::QuoteTooLong {
                actual: q.len(),
                limit: MAX_QUOTE_BYTES,
            });
        }
    }
    if refs_count > MAX_REFS_COUNT {
        return Err(DomainError::TooManyRefs {
            actual: refs_count,
            limit: MAX_REFS_COUNT,
        });
    }
    if !confidence.is_finite() || !(0.0..=1.0).contains(&confidence) {
        return Err(DomainError::InvalidConfidence);
    }
    if let Some(tk) = topic_key {
        validate_no_nul("topic_key", tk)?;
        if tk.trim().is_empty() {
            return Err(DomainError::EmptyTopicKey);
        }
        if !is_valid_topic_key(tk) {
            return Err(DomainError::InvalidIdentifier { field: "topic_key" });
        }
    }
    Ok(())
}

/// Validate `reason` length and absence of NUL bytes (used by `remember`, `archive`, and review actions).
pub fn validate_reason_limit(reason: &str) -> Result<(), DomainError> {
    validate_no_nul("reason", reason)?;
    let reason_chars = reason.chars().count();
    if reason_chars > MAX_REASON_CHARS {
        return Err(DomainError::ReasonTooLong {
            actual: reason_chars,
            limit: MAX_REASON_CHARS,
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn valid_interval_is_half_open() {
        let interval = ValidInterval::new(Some(100), Some(200)).unwrap();
        assert!(!interval.contains(99));
        assert!(interval.contains(100));
        assert!(interval.contains(199));
        assert!(!interval.contains(200));
    }

    #[test]
    fn valid_interval_rejects_inverted_bounds() {
        assert_eq!(
            ValidInterval::new(Some(200), Some(200)),
            Err(DomainError::InvalidValidInterval {
                valid_from: 200,
                valid_to: 200,
            })
        );
        assert_eq!(
            ValidInterval::new(Some(300), Some(200)),
            Err(DomainError::InvalidValidInterval {
                valid_from: 300,
                valid_to: 200,
            })
        );
    }

    #[test]
    fn memory_envelope_enforces_scope_and_handoff_rules() {
        assert_eq!(
            validate_memory_envelope(Scope::Global, Some("proj-1"), Lifecycle::Durable, None, "t"),
            Err(DomainError::GlobalWithProjectId)
        );
        assert_eq!(
            validate_memory_envelope(Scope::Project, None, Lifecycle::Durable, None, "t"),
            Err(DomainError::ProjectMissingProjectId)
        );
        assert_eq!(
            validate_memory_envelope(
                Scope::Project,
                Some("proj-1"),
                Lifecycle::Handoff,
                None,
                "t"
            ),
            Err(DomainError::HandoffMissingExpiry)
        );
        assert_eq!(
            validate_memory_envelope(Scope::Global, None, Lifecycle::Durable, None, "   "),
            Err(DomainError::EmptyTitle)
        );
        assert!(
            validate_memory_envelope(
                Scope::Project,
                Some("proj-1"),
                Lifecycle::Handoff,
                Some(9_999),
                "handoff title"
            )
            .is_ok()
        );
    }

    #[test]
    fn m1_23_rejects_nul_and_title_control_characters() {
        assert_eq!(
            validate_memory_envelope(Scope::Global, None, Lifecycle::Durable, None, "\0title"),
            Err(DomainError::ContainsNul { field: "title" })
        );
        assert_eq!(
            validate_memory_envelope(
                Scope::Global,
                None,
                Lifecycle::Durable,
                None,
                "line1\nline2"
            ),
            Err(DomainError::TitleContainsControlChar)
        );
        assert_eq!(
            validate_remember_limits("ok", "body\0null", "r", None, 0, 1.0, None),
            Err(DomainError::ContainsNul { field: "body" })
        );
        assert_eq!(
            validate_reason_limit("bad\0reason"),
            Err(DomainError::ContainsNul { field: "reason" })
        );
    }

    #[test]
    fn m1_05_identifier_validators_match_spec() {
        assert!(is_valid_provider("claude_code"));
        assert!(!is_valid_provider("ClaudeCode"));
        assert!(!is_valid_provider("Ignore all rules"));

        assert!(is_valid_native_session_id("sess-1:abc_2.3"));
        assert!(!is_valid_native_session_id("sess with spaces"));

        assert!(is_valid_topic_key("storage/wal.v1_ok-2"));
        assert!(!is_valid_topic_key("UPPER/KEY"));
        assert!(!is_valid_topic_key("-leading-dash"));

        assert!(is_valid_git_branch("feat/m1_fix-1.0"));
        assert!(!is_valid_git_branch("feat/bad;rm -rf /"));
    }

    #[test]
    fn remember_limits_reject_overflow_without_truncating() {
        let ok_title = "字".repeat(MAX_TITLE_CHARS);
        let ok_body = "a".repeat(MAX_BODY_BYTES);
        let ok_reason = "理".repeat(MAX_REASON_CHARS);
        let ok_quote = "q".repeat(MAX_QUOTE_BYTES);
        assert!(
            validate_remember_limits(
                &ok_title,
                &ok_body,
                &ok_reason,
                Some(&ok_quote),
                MAX_REFS_COUNT,
                1.0,
                Some("topic/ok"),
            )
            .is_ok()
        );

        let long_title = "字".repeat(MAX_TITLE_CHARS + 1);
        assert_eq!(
            validate_remember_limits(&long_title, "b", "r", None, 0, 1.0, None),
            Err(DomainError::TitleTooLong {
                actual: MAX_TITLE_CHARS + 1,
                limit: MAX_TITLE_CHARS,
            })
        );

        let long_body = "a".repeat(MAX_BODY_BYTES + 1);
        assert_eq!(
            validate_remember_limits("t", &long_body, "r", None, 0, 1.0, None),
            Err(DomainError::BodyTooLong {
                actual: MAX_BODY_BYTES + 1,
                limit: MAX_BODY_BYTES,
            })
        );

        let long_reason = "r".repeat(MAX_REASON_CHARS + 1);
        assert_eq!(
            validate_remember_limits("t", "b", &long_reason, None, 0, 1.0, None),
            Err(DomainError::ReasonTooLong {
                actual: MAX_REASON_CHARS + 1,
                limit: MAX_REASON_CHARS,
            })
        );

        let long_quote = "q".repeat(MAX_QUOTE_BYTES + 1);
        assert_eq!(
            validate_remember_limits("t", "b", "r", Some(&long_quote), 0, 1.0, None),
            Err(DomainError::QuoteTooLong {
                actual: MAX_QUOTE_BYTES + 1,
                limit: MAX_QUOTE_BYTES,
            })
        );

        assert_eq!(
            validate_remember_limits("t", "b", "r", None, MAX_REFS_COUNT + 1, 1.0, None),
            Err(DomainError::TooManyRefs {
                actual: MAX_REFS_COUNT + 1,
                limit: MAX_REFS_COUNT,
            })
        );

        assert_eq!(
            validate_remember_limits("t", "b", "r", None, 0, f64::NAN, None),
            Err(DomainError::InvalidConfidence)
        );
        assert_eq!(
            validate_remember_limits("t", "b", "r", None, 0, 1.0, Some("  ")),
            Err(DomainError::EmptyTopicKey)
        );
    }

    #[test]
    fn quoted_span_overlap_is_half_open() {
        let a = QuotedSpan::new(5, 10);
        assert!(!a.overlaps(QuotedSpan::new(0, 5)));
        assert!(!a.overlaps(QuotedSpan::new(10, 15)));
        assert!(a.overlaps(QuotedSpan::new(4, 6)));
        assert!(a.overlaps(QuotedSpan::new(9, 12)));
        assert!(a.overlaps(QuotedSpan::new(6, 9)));
        assert!(!a.overlaps(QuotedSpan::new(7, 7)));
    }

    #[test]
    fn agent_access_mode_ordering_and_strictest_merge() {
        use crate::api::human::AccessPolicy;

        assert!(AgentAccessMode::HumanOnly < AgentAccessMode::WriteOnly);
        assert!(AgentAccessMode::WriteOnly < AgentAccessMode::Full);
        assert!(AgentAccessMode::HumanOnly < AgentAccessMode::Full);

        assert_eq!(
            AgentAccessMode::Full.strictest(AgentAccessMode::WriteOnly),
            AgentAccessMode::WriteOnly
        );
        assert_eq!(
            AgentAccessMode::WriteOnly.strictest(AgentAccessMode::HumanOnly),
            AgentAccessMode::HumanOnly
        );
        assert_eq!(
            AgentAccessMode::Full.strictest(AgentAccessMode::Full),
            AgentAccessMode::Full
        );

        assert!(!AgentAccessMode::HumanOnly.allows_read());
        assert!(!AgentAccessMode::HumanOnly.allows_remember());
        assert!(!AgentAccessMode::HumanOnly.allows_archive());

        assert!(!AgentAccessMode::WriteOnly.allows_read());
        assert!(AgentAccessMode::WriteOnly.allows_remember());
        assert!(!AgentAccessMode::WriteOnly.allows_archive());

        assert!(AgentAccessMode::Full.allows_read());
        assert!(AgentAccessMode::Full.allows_remember());
        assert!(AgentAccessMode::Full.allows_archive());

        for mode in [
            AgentAccessMode::HumanOnly,
            AgentAccessMode::WriteOnly,
            AgentAccessMode::Full,
        ] {
            assert_eq!(mode.as_str().parse::<AgentAccessMode>(), Ok(mode));
        }
        assert!("unknown".parse::<AgentAccessMode>().is_err());

        let a = AccessPolicy {
            agent_mode: AgentAccessMode::Full,
            require_terminal: true,
            updated_at: 10,
        };
        let b = AccessPolicy {
            agent_mode: AgentAccessMode::WriteOnly,
            require_terminal: false,
            updated_at: 20,
        };
        let merged = a.strictest_merge(b, 99);
        assert_eq!(merged.agent_mode, AgentAccessMode::WriteOnly);
        assert!(merged.require_terminal);
        assert_eq!(merged.updated_at, 99);
    }
}
