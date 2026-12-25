//! Pure L1 ingestion domain types, deterministic `UUIDv8` derivation, event content hashing,
//! strict field validators, and project alias normalization / segment-aware prefix matching (§3.8).

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::hash::CanonicalHasher;
use crate::ids::{EventId, SessionId};
use crate::model::{AuthorKind, OriginKind, ParseEnumError, QuotedSpan, TranscriptRole};

const DOMAIN_SESSION_ID: &str = "siltbed:session_id:v1";
const DOMAIN_EVENT_ID: &str = "siltbed:event_id:v1";
const DOMAIN_EVENT_CONTENT_HASH: &str = "siltbed:event_content_hash:v1";

/// Maximum length in bytes of a valid `dedupe_key`, `native_event_id`, or `position` (§3.8).
pub const MAX_EVENT_KEY_LEN: usize = 256;

/// Maximum number of events accepted in a single `ingest_batch` call (§3.8).
pub const MAX_INGEST_BATCH_EVENTS: usize = 200;

/// Maximum length in chars of persisted `shape` field on `ingest_issues` (§3.8).
pub const MAX_ISSUE_SHAPE_CHARS: usize = 200;

/// Retention TTL for `ingest_issues` rows (30 days in milliseconds, §3.8).
pub const INGEST_ISSUE_TTL_MS: i64 = 30 * 24 * 60 * 60 * 1_000;

/// Maximum byte length of a normalized filesystem path or Git remote alias (§3.8).
pub const MAX_ALIAS_PATH_BYTES: usize = 4096;

/// Maximum character length of a string value inside single-layer `vendor_meta` (§3.8).
pub const MAX_VENDOR_META_STR_CHARS: usize = 200;

/// Maximum character length of Codex `client_id` (§2.1, `VENDOR_FORMATS.md` §2).
pub const MAX_CLIENT_ID_CHARS: usize = 512;

/// Lightweight summary of a tool call without storing full tool outputs or raw reasoning.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolAction {
    pub kind: String,
    pub tool: String,
    pub target: String,
    pub ok: Option<bool>,
}

/// Normalized L1 intermediate event emitted by a `TranscriptAdapter`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NormalizedEvent {
    pub provider: String,
    pub native_session_id: String,
    pub dedupe_key: String,
    pub native_event_id: Option<String>,
    pub ordinal: i64,
    pub role: TranscriptRole,
    pub author_kind: AuthorKind,
    pub author_basis: String,
    pub author_rule_version: i64,
    pub origin_kind: OriginKind,
    pub text: String,
    pub quoted_spans: Vec<QuotedSpan>,
    #[serde(default)]
    pub t3_quoted_spans: Vec<QuotedSpan>,
    pub actions: Vec<ToolAction>,
    /// Allowlisted single-layer vendor metadata required to recompute `author_kind` when rules evolve.
    pub vendor_meta: serde_json::Value,
    pub parser_version: i64,
    pub occurred_at: Option<i64>,
}

/// Structural coverage/anomaly report emitted when a parser encounters unknown line shapes or errors.
///
/// Intentionally stores NO raw or redacted transcript text (§3.8).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IngestIssue {
    pub native_session_id: String,
    pub position: String,
    pub reason: String,
    pub line_type: Option<String>,
    pub shape: Option<String>,
    pub byte_len: usize,
}

/// Where to continue reading a source. Plain numbers only, so it can never carry log content (§3.8).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SourceCursor {
    /// Start of a line, counted in decompressed bytes.
    pub byte_offset: u64,
    /// How many items of that line were already ingested.
    pub item: u64,
}

/// Kind of project identity alias stored in `project_aliases`, ordered by matching priority (§3.8).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProjectAliasKind {
    GitRemote,
    GitCommonDir,
    T3Workspace,
    Cwd,
}

impl ProjectAliasKind {
    /// Priority order enforced by `ensure_project` (§3.8).
    pub const ALL_BY_PRIORITY: [Self; 4] = [
        Self::GitRemote,
        Self::GitCommonDir,
        Self::T3Workspace,
        Self::Cwd,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::GitRemote => "git_remote",
            Self::GitCommonDir => "git_common_dir",
            Self::T3Workspace => "t3_workspace",
            Self::Cwd => "cwd",
        }
    }
}

impl fmt::Display for ProjectAliasKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ProjectAliasKind {
    type Err = ParseEnumError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "git_remote" => Ok(Self::GitRemote),
            "git_common_dir" => Ok(Self::GitCommonDir),
            "t3_workspace" => Ok(Self::T3Workspace),
            "cwd" => Ok(Self::Cwd),
            _ => Err(ParseEnumError {
                kind: "project_alias_kind",
            }),
        }
    }
}

/// Structured result of parsing and normalizing a Git remote URL or SCP-like locator (§3.8).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedGitRemote {
    /// Original structure with `userinfo@` removed, before `.git`/slash/case normalization.
    pub without_userinfo: String,
    /// Canonical normalized alias value stored in `project_aliases`.
    pub normalized: String,
}

/// Returns `true` if `s` is 1..=256 visible ASCII characters (`0x21..=0x7E`) per §3.8.
pub fn is_valid_event_key(s: &str) -> bool {
    let bytes = s.as_bytes();
    !bytes.is_empty() && bytes.len() <= MAX_EVENT_KEY_LEN && bytes.iter().all(u8::is_ascii_graphic)
}

/// Returns `true` if `s` is 16..=128 lowercase hex characters (`[0-9a-f]{16,128}`) per §3.8.
pub fn is_valid_fingerprint(s: &str) -> bool {
    let bytes = s.as_bytes();
    (16..=128).contains(&bytes.len())
        && bytes
            .iter()
            .all(|&b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Returns `true` if `s` matches `[a-z0-9_]{1,64}` (`sources.last_error`, `author_basis`, `issue.reason`).
pub fn is_valid_snake_code(s: &str) -> bool {
    let bytes = s.as_bytes();
    (1..=64).contains(&bytes.len())
        && bytes
            .iter()
            .all(|&b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

/// Returns `true` if `s` matches `[A-Za-z0-9_.]{1,64}` (`vendor_meta` keys, §3.8).
pub fn is_valid_vendor_meta_key(s: &str) -> bool {
    let bytes = s.as_bytes();
    (1..=64).contains(&bytes.len())
        && bytes
            .iter()
            .all(|&b| b.is_ascii_alphanumeric() || b == b'_' || b == b'.')
}

/// Returns `true` if `s` matches `[A-Za-z0-9_.:/-]{1,64}` (`ingest_issues.line_type`, §3.8).
pub fn is_valid_issue_line_type(s: &str) -> bool {
    let bytes = s.as_bytes();
    (1..=64).contains(&bytes.len())
        && bytes
            .iter()
            .all(|&b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b':' | b'/' | b'-'))
}

/// Returns `true` if `s` is 1..=200 chars in `[A-Za-z0-9_.:,{}\[\]|?-]` (`ingest_issues.shape`, §3.8).
pub fn is_valid_issue_shape(s: &str) -> bool {
    let bytes = s.as_bytes();
    (1..=MAX_ISSUE_SHAPE_CHARS).contains(&bytes.len())
        && bytes.iter().all(|&b| {
            b.is_ascii_alphanumeric()
                || matches!(
                    b,
                    b'_' | b'.' | b':' | b',' | b'{' | b'}' | b'[' | b']' | b'|' | b'?' | b'-'
                )
        })
}

/// Deterministically derive a stable RFC 9562 `UUIDv8` `SessionId` from `(provider, native_session_id)` (§3.8).
pub fn derive_session_id(provider: &str, native_session_id: &str) -> SessionId {
    let mut h = CanonicalHasher::new(DOMAIN_SESSION_ID);
    h.update_str(provider);
    h.update_str(native_session_id);
    SessionId::from_raw(digest_to_uuid_v8(&h.finalize()).to_string())
}

/// Everything a transcript says about one message, as stored: texts are redacted, and lists are
/// JSON.
#[derive(Debug, Clone, Copy)]
pub struct EventReading<'a> {
    pub provider: &'a str,
    pub dedupe_key: &'a str,
    pub native_event_id: Option<&'a str>,
    /// See [`event_content_hash`].
    pub content_hash: &'a [u8; 32],
    pub author_kind: AuthorKind,
    pub origin_kind: OriginKind,
    pub author_basis: &'a str,
    pub quoted_spans: &'a str,
    pub t3_quoted_spans: &'a str,
    pub vendor_meta: &'a str,
    pub occurred_at: Option<i64>,
}

/// Derive the ID of an event from all it says, so that transcripts share an event exactly if they
/// say the same, and an event never changes (§3.8).
pub fn derive_event_id(reading: &EventReading<'_>) -> EventId {
    let mut h = CanonicalHasher::new(DOMAIN_EVENT_ID);
    h.update_str(reading.provider);
    h.update_str(reading.dedupe_key);
    h.update_opt_str(reading.native_event_id);
    h.update_bytes(reading.content_hash);
    h.update_str(reading.author_kind.as_str());
    h.update_str(reading.origin_kind.as_str());
    h.update_str(reading.author_basis);
    h.update_str(reading.quoted_spans);
    h.update_str(reading.t3_quoted_spans);
    h.update_str(reading.vendor_meta);
    h.update_opt_i64(reading.occurred_at);
    EventId::from_raw(digest_to_uuid_v8(&h.finalize()).to_string())
}

/// Whether T3 Code may still tell who wrote a message, because its transcript does not (§3.12).
pub fn is_author_pending(author_basis: &str) -> bool {
    matches!(author_basis, "sdk_unattributed" | "t3_unattributed")
}

/// Whether the author of a message is known, or known to be in doubt, from T3 Code.
pub fn is_t3_verdict(author_basis: &str) -> bool {
    author_basis.starts_with("t3_") && !is_author_pending(author_basis)
}

fn digest_to_uuid_v8(digest: &[u8; 32]) -> Uuid {
    let [
        b0,
        b1,
        b2,
        b3,
        b4,
        b5,
        b6,
        b7,
        b8,
        b9,
        b10,
        b11,
        b12,
        b13,
        b14,
        b15,
        ..,
    ] = *digest;
    let bytes = [
        b0,
        b1,
        b2,
        b3,
        b4,
        b5,
        (b6 & 0x0F) | 0x80,
        b7,
        (b8 & 0x3F) | 0x80,
        b9,
        b10,
        b11,
        b12,
        b13,
        b14,
        b15,
    ];
    Uuid::from_bytes(bytes)
}

/// Compute canonical event `content_hash` over `(role, redacted_text, redacted_actions)` (§3.8).
///
/// Callers MUST run secret redaction on `text` and `actions` before hashing.
pub fn event_content_hash(
    role: TranscriptRole,
    redacted_text: &str,
    redacted_actions: &[ToolAction],
) -> [u8; 32] {
    let mut h = CanonicalHasher::new(DOMAIN_EVENT_CONTENT_HASH);
    h.update_str(role.as_str());
    h.update_str(redacted_text);
    h.update_list_len(redacted_actions.len());
    for action in redacted_actions {
        h.update_str(&action.kind);
        h.update_str(&action.tool);
        h.update_str(&action.target);
        match action.ok {
            None => h.update_bytes(&[0u8]),
            Some(false) => h.update_bytes(&[1u8, 0u8]),
            Some(true) => h.update_bytes(&[1u8, 1u8]),
        }
    }
    h.finalize()
}

/// Strictly parse and normalize a Git remote URL or SCP-like locator per §3.8:
/// - Strips URL/SCP `userinfo@` via structural parsing (rejects ambiguous `@` or `://` in path)
/// - Validates hostname / IPv6 and port (`1..=65535`)
/// - Collapses protocol differences (`git@host:a/b.git`, `https://host/a/b`, `ssh://git@host:22/a/b.git`)
/// - Strips `file://` authority userinfo (`file://alice@localhost/Repo.git` -> `file:///Repo.git`)
/// - Lowercases the hostname (retains non-default port)
/// - Strips trailing `/`; strips trailing `.git` only for hosting-service URL conventions
///   (`file://` and absolute SSH paths keep `.git` because `garden` and `garden.git` are distinct
///   directories on disk)
/// - Rejects `?` and `#`: Git takes them for a part of the path, so without them two repositories
///   could look like one
/// - Tells apart what only a hosting service makes the same. For the user `git`, the path is the one
///   that the service shows on the web. For any other user, SSH means a path on the server: an
///   absolute one keeps its leading `/`, and one relative to the home directory is rejected, since
///   whose home it is depends on the user.
///
/// Returns both the userinfo-stripped pre-normalization string and the canonical alias so callers
/// can check secret redaction on both forms (§3.8).
pub fn parse_git_remote(raw: &str) -> Option<ParsedGitRemote> {
    // Reject any leading/trailing/internal whitespace or control chars without trimming,
    // because filesystem directory names may end in spaces and trimming would merge repos (§3.8).
    if raw.is_empty()
        || raw.len() > MAX_ALIAS_PATH_BYTES
        || raw
            .chars()
            .any(|c| c.is_control() || c.is_whitespace() || matches!(c, '?' | '#'))
    {
        return None;
    }

    if let Some((scheme_raw, rest)) = raw.split_once("://") {
        let scheme = scheme_raw.to_ascii_lowercase();
        if rest.contains("://") {
            return None;
        }
        if scheme == "file" {
            return parse_file_git_remote(rest);
        }
        if !is_supported_network_scheme(&scheme) {
            return None;
        }
        let (authority, path_part) = rest.split_once('/')?;
        if path_part.contains('@') || path_part.contains("://") {
            return None;
        }
        let (raw_host_port, canonical_host_port) =
            parse_and_normalize_authority(authority, default_port_for_scheme(&scheme))?;
        let is_ssh = matches!(scheme.as_str(), "ssh" | "git+ssh" | "ssh+git");
        let norm_path = if is_ssh && !is_hosting_service_user(authority) {
            if path_part.starts_with('~') {
                return None;
            }
            format!("/{}", normalize_remote_repo_path(path_part, false)?)
        } else {
            normalize_remote_repo_path(path_part, true)?
        };
        return Some(ParsedGitRemote {
            without_userinfo: format!("{scheme}://{raw_host_port}/{path_part}"),
            normalized: format!("{canonical_host_port}/{norm_path}"),
        });
    }

    // SCP-like syntax: `[user@]host:path` (only when `:` precedes any `/`).
    if let Some((left, path_part)) = split_scp_locator(raw)
        && !left.contains('/')
        && !is_windows_drive_prefix(left)
    {
        if path_part.contains('@') || path_part.contains("://") {
            return None;
        }
        let (raw_host, host_lower) = parse_scp_host(left)?;
        let norm_path = if path_part.starts_with('/') {
            format!("/{}", normalize_remote_repo_path(path_part, false)?)
        } else if is_hosting_service_user(left) {
            normalize_remote_repo_path(path_part, true)?
        } else {
            return None;
        };
        return Some(ParsedGitRemote {
            without_userinfo: format!("{raw_host}:{path_part}"),
            normalized: format!("{host_lower}/{norm_path}"),
        });
    }

    None
}

/// Normalize a Git remote URL or SCP-like locator per §3.8.
pub fn normalize_git_remote(raw: &str) -> Option<String> {
    parse_git_remote(raw).map(|p| p.normalized)
}

fn parse_file_git_remote(rest: &str) -> Option<ParsedGitRemote> {
    if rest.starts_with('/') {
        if rest.contains('@') {
            return None;
        }
        let norm = normalize_file_remote_path(rest)?;
        return Some(ParsedGitRemote {
            without_userinfo: format!("file://{rest}"),
            normalized: format!("file://{norm}"),
        });
    }

    // `file://[userinfo@]host/abs/path`
    let (authority, path_after_slash) = rest.split_once('/')?;
    if path_after_slash.contains('@') || path_after_slash.contains("://") {
        return None;
    }
    let host = match authority.rsplit_once('@') {
        Some((_, after)) => after,
        None => authority,
    };
    let canonical_host = normalize_remote_host(host)?;
    let abs_raw = format!("/{path_after_slash}");
    let norm = normalize_file_remote_path(&abs_raw)?;
    if canonical_host == "localhost" {
        Some(ParsedGitRemote {
            without_userinfo: format!("file://{abs_raw}"),
            normalized: format!("file://{norm}"),
        })
    } else {
        Some(ParsedGitRemote {
            without_userinfo: format!("file://{host}{abs_raw}"),
            normalized: format!("file://{canonical_host}{norm}"),
        })
    }
}

fn is_supported_network_scheme(scheme: &str) -> bool {
    matches!(
        scheme,
        "http" | "https" | "ssh" | "git" | "git+ssh" | "ssh+git" | "git+https" | "git+http"
    )
}

fn is_windows_drive_prefix(left: &str) -> bool {
    let bytes = left.as_bytes();
    bytes.len() == 1 && bytes.first().is_some_and(u8::is_ascii_alphabetic)
}

/// Whether `[user[:password]@]host` logs in as `git`, like at every service that hosts repositories.
fn is_hosting_service_user(authority: &str) -> bool {
    let user = authority.rsplit_once('@').map(|(user, _)| user);
    user.is_some_and(|user| user == "git" || user.starts_with("git:"))
}

fn default_port_for_scheme(scheme: &str) -> Option<u16> {
    match scheme {
        "http" | "git+http" => Some(80),
        "https" | "git+https" => Some(443),
        "ssh" | "git+ssh" | "ssh+git" => Some(22),
        "git" => Some(9418),
        _ => None,
    }
}

fn parse_and_normalize_authority(
    authority: &str,
    default_port: Option<u16>,
) -> Option<(String, String)> {
    // Strip userinfo up to the LAST `@` so passwords containing `@` are fully removed.
    let host_and_port = match authority.rsplit_once('@') {
        Some((_, after)) => after,
        None => authority,
    };
    if host_and_port.is_empty() {
        return None;
    }

    if let Some(bracket_rest) = host_and_port.strip_prefix('[') {
        let (ipv6_host, after_bracket) = bracket_rest.split_once(']')?;
        let host_lower = normalize_ipv6_host(ipv6_host)?;
        if after_bracket.is_empty() {
            return Some((host_and_port.to_string(), host_lower));
        }
        let port_str = after_bracket.strip_prefix(':')?;
        let canonical = format_host_port(&host_lower, port_str, default_port)?;
        return Some((host_and_port.to_string(), canonical));
    }

    if let Some((host, port_str)) = host_and_port.split_once(':') {
        if port_str.contains(':') || !is_valid_remote_hostname(host) {
            return None;
        }
        let host_lower = host.to_ascii_lowercase();
        let canonical = format_host_port(&host_lower, port_str, default_port)?;
        return Some((host_and_port.to_string(), canonical));
    }

    if !is_valid_remote_hostname(host_and_port) {
        return None;
    }
    Some((
        host_and_port.to_string(),
        host_and_port.to_ascii_lowercase(),
    ))
}

fn format_host_port(host: &str, port: &str, default_port: Option<u16>) -> Option<String> {
    if port.is_empty() || !port.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let port_num: u16 = port.parse().ok()?;
    if port_num == 0 {
        return None;
    }
    if default_port == Some(port_num) {
        Some(host.to_string())
    } else {
        Some(format!("{host}:{port_num}"))
    }
}

/// Split `[user@]host:path`. The colons of an IPv6 address are inside its brackets.
fn split_scp_locator(locator: &str) -> Option<(&str, &str)> {
    let (left, path) = locator.split_once(':')?;
    if !left.contains('[') {
        return Some((left, path));
    }
    let (host, path) = locator.split_once("]:")?;
    Some((locator.get(..=host.len())?, path))
}

fn parse_scp_host(left: &str) -> Option<(&str, String)> {
    let host = match left.rsplit_once('@') {
        Some((_, after)) => after,
        None => left,
    };
    Some((host, normalize_remote_host(host)?))
}

fn normalize_remote_host(host: &str) -> Option<String> {
    if let Some(inner) = host.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
        return normalize_ipv6_host(inner);
    }
    is_valid_remote_hostname(host).then(|| host.to_ascii_lowercase())
}

fn is_valid_remote_hostname(host: &str) -> bool {
    if host.is_empty() || host.len() > 253 {
        return false;
    }
    for label in host.split('.') {
        let bytes = label.as_bytes();
        if bytes.is_empty() || bytes.len() > 63 {
            return false;
        }
        if bytes.first() == Some(&b'-') || bytes.last() == Some(&b'-') {
            return false;
        }
        if !bytes
            .iter()
            .all(|&b| b.is_ascii_alphanumeric() || b == b'-')
        {
            return false;
        }
    }
    true
}

/// Canonical bracketed form of an IPv6 literal.
fn normalize_ipv6_host(inner: &str) -> Option<String> {
    inner
        .parse::<std::net::Ipv6Addr>()
        .ok()
        .map(|addr| format!("[{addr}]"))
}

fn normalize_remote_repo_path(path: &str, strip_git_suffix: bool) -> Option<String> {
    let mut segments: Vec<&str> = path.split('/').filter(|seg| !seg.is_empty()).collect();
    if strip_git_suffix
        && let Some(last) = segments.last_mut()
        && let Some(stem) = last.strip_suffix(".git")
    {
        *last = stem;
        if stem.is_empty() {
            segments.pop();
        }
    }
    if segments.is_empty() {
        return None;
    }
    Some(segments.join("/"))
}

fn normalize_file_remote_path(path: &str) -> Option<String> {
    // Local filesystem paths preserve trailing `.git` because `repo` and `repo.git` can be
    // distinct repositories on disk (§3.8).
    normalize_alias_path(path)
}

/// Normalize an absolute filesystem path alias (`git_common_dir`, `t3_workspace`, `cwd`) per §3.8:
/// requires a leading `/`, length <= 4096 bytes, no control chars and no `.` or `..` segments
/// (`/a/../b` would otherwise match the project at `/a`); collapses repeated `/` and strips
/// trailing `/` (preserving `"/"`) without resolving symlinks.
pub fn normalize_alias_path(raw: &str) -> Option<String> {
    if raw.is_empty()
        || raw.len() > MAX_ALIAS_PATH_BYTES
        || !raw.starts_with('/')
        || raw.chars().any(char::is_control)
        || raw.split('/').any(|seg| matches!(seg, "." | ".."))
    {
        return None;
    }
    let mut out = String::with_capacity(raw.len());
    let mut prev_slash = false;
    for ch in raw.chars() {
        if ch == '/' {
            if !prev_slash {
                out.push('/');
                prev_slash = true;
            }
        } else {
            out.push(ch);
            prev_slash = false;
        }
    }
    while out.len() > 1 && out.ends_with('/') {
        out.pop();
    }
    if out.is_empty() { None } else { Some(out) }
}

/// Resolve `git_common_dir` per §3.8:
/// - `.` and `..` are resolved lexically, without touching the filesystem.
/// - Relative paths are joined onto `normalized_abs_cwd`; ignored (`None`) when no absolute
///   `cwd` is available.
pub fn resolve_git_common_dir(raw: &str, normalized_abs_cwd: Option<&str>) -> Option<String> {
    if raw.is_empty() || raw.len() > MAX_ALIAS_PATH_BYTES || raw.chars().any(char::is_control) {
        return None;
    }
    let base = if raw.starts_with('/') {
        "/".to_string()
    } else {
        normalized_abs_cwd.and_then(normalize_alias_path)?
    };
    let mut parts: Vec<&str> = base.split('/').filter(|seg| !seg.is_empty()).collect();
    for seg in raw.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            other => parts.push(other),
        }
    }
    let joined = if parts.is_empty() {
        "/".to_string()
    } else {
        format!("/{}", parts.join("/"))
    };
    if joined.len() > MAX_ALIAS_PATH_BYTES {
        None
    } else {
        Some(joined)
    }
}

/// Returns `true` iff `path` is equal to `prefix` or nested beneath `prefix` along path
/// segment boundaries (`"/a/bc"` does NOT match `"/a/b"`, §3.8 / §4 M2a).
pub fn path_matches_prefix(path: &str, prefix: &str) -> bool {
    let Some(norm_path) = normalize_alias_path(path) else {
        return false;
    };
    let Some(norm_prefix) = normalize_alias_path(prefix) else {
        return false;
    };
    if norm_prefix == "/" {
        return norm_path.starts_with('/');
    }
    if norm_path == norm_prefix {
        return true;
    }
    norm_path.starts_with(&norm_prefix)
        && norm_path.as_bytes().get(norm_prefix.len()) == Some(&b'/')
}

/// Zero-allocation iterator yielding segment-aligned ancestor prefixes of a normalized
/// absolute path from longest (the path itself) to shortest (`"/"`), per §3.8 / M2A-11.
#[derive(Debug, Clone)]
pub struct PathAncestorPrefixes<'a> {
    current: Option<&'a str>,
}

impl<'a> Iterator for PathAncestorPrefixes<'a> {
    type Item = &'a str;

    fn next(&mut self) -> Option<Self::Item> {
        let cur = self.current?;
        if cur == "/" {
            self.current = None;
        } else {
            self.current = match cur.rfind('/') {
                Some(0) => cur.get(..1),
                Some(idx) => cur.get(..idx),
                None => None,
            };
        }
        Some(cur)
    }
}

/// Iterate segment-aligned ancestor prefixes of an already-normalized absolute path
/// without allocating intermediate strings (§3.8, M2A-11).
pub fn iter_path_ancestor_prefixes(normalized_path: &str) -> PathAncestorPrefixes<'_> {
    let valid = !normalized_path.is_empty()
        && normalized_path.len() <= MAX_ALIAS_PATH_BYTES
        && normalized_path.starts_with('/')
        && !normalized_path.contains("//")
        && !(normalized_path.len() > 1 && normalized_path.ends_with('/'));
    PathAncestorPrefixes {
        current: valid.then_some(normalized_path),
    }
}

/// Encode a filesystem project path using Claude Code's project-directory rule: every character
/// outside `[A-Za-z0-9]` becomes `'-'` (`VENDOR_FORMATS.md` §1.1, §2.3).
pub fn encode_claude_project_path(path: &str) -> String {
    path.chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect()
}

/// Safely truncate `text` to at most `max_chars` Unicode scalar values without splitting UTF-8.
pub fn truncate_chars(text: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    match text.char_indices().nth(max_chars) {
        Some((byte_idx, _)) => text.get(..byte_idx).unwrap_or(text).to_string(),
        None => text.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deterministic_ids_are_valid_uuid_v8_and_domain_separated() {
        let s1 = derive_session_id("claude_code", "sess-1");
        let s2 = derive_session_id("claude_code", "sess-1");
        let content_hash = [7; 32];
        let reading = EventReading {
            provider: "ab",
            dedupe_key: "c",
            native_event_id: None,
            content_hash: &content_hash,
            author_kind: AuthorKind::Human,
            origin_kind: OriginKind::Direct,
            author_basis: "typed",
            quoted_spans: "[]",
            t3_quoted_spans: "[]",
            vendor_meta: "{}",
            occurred_at: None,
        };
        let e1 = derive_event_id(&reading);
        assert_eq!(e1, derive_event_id(&reading));
        assert_eq!(s1, s2);
        assert_ne!(s1.as_str(), e1.as_str());

        let parsed_s = Uuid::parse_str(s1.as_str()).unwrap();
        let parsed_e = Uuid::parse_str(e1.as_str()).unwrap();
        assert_eq!(parsed_s.get_version_num(), 8);
        assert_eq!(parsed_e.get_version_num(), 8);
        assert_eq!(parsed_s.get_variant(), uuid::Variant::RFC4122);
        assert_eq!(parsed_e.get_variant(), uuid::Variant::RFC4122);

        // Whatever differs makes another event, and no text can move from one field to the next.
        let changes: [fn(&mut EventReading<'_>); 12] = [
            |r| r.provider = "x",
            |r| (r.provider, r.dedupe_key) = ("a", "bc"),
            |r| r.native_event_id = Some(""),
            |r| r.content_hash = &[8; 32],
            |r| r.author_kind = AuthorKind::Unknown,
            |r| r.origin_kind = OriginKind::Unknown,
            |r| r.author_basis = "typed_twice",
            |r| r.quoted_spans = "[1]",
            |r| r.t3_quoted_spans = "[1]",
            |r| r.vendor_meta = "[]",
            |r| r.occurred_at = Some(0),
            |r| r.dedupe_key = "d",
        ];
        let mut ids = std::collections::HashSet::from([e1]);
        for change in changes {
            let mut other = reading;
            change(&mut other);
            assert!(ids.insert(derive_event_id(&other)), "{other:?}");
        }
    }

    #[test]
    fn event_content_hash_covers_role_text_and_actions_without_boundary_collision() {
        let a1 = vec![ToolAction {
            kind: "command".into(),
            tool: "shell".into(),
            target: "cargo test".into(),
            ok: Some(true),
        }];
        let a2 = vec![ToolAction {
            kind: "command".into(),
            tool: "shell".into(),
            target: "cargo test".into(),
            ok: Some(false),
        }];
        let a3 = vec![ToolAction {
            kind: "command".into(),
            tool: "shell".into(),
            target: "cargo test".into(),
            ok: None,
        }];

        let h_user = event_content_hash(TranscriptRole::User, "hello", &a1);
        let h_asst = event_content_hash(TranscriptRole::Assistant, "hello", &a1);
        let h_diff_text = event_content_hash(TranscriptRole::User, "hello!", &a1);
        let h_fail = event_content_hash(TranscriptRole::User, "hello", &a2);
        let h_none = event_content_hash(TranscriptRole::User, "hello", &a3);

        assert_ne!(h_user, h_asst);
        assert_ne!(h_user, h_diff_text);
        assert_ne!(h_user, h_fail);
        assert_ne!(h_fail, h_none);
        assert_ne!(h_user, h_none);
    }

    #[test]
    fn git_remote_normalization_handles_protocols_credentials_ports_and_suffixes() {
        let expected = Some("github.com/Acme/Siltbed".to_string());
        for raw in [
            "git@github.com:Acme/Siltbed.git",
            "git@GITHUB.COM:Acme/Siltbed.git/",
            "https://github.com/Acme/Siltbed",
            "https://github.com/Acme/Siltbed/",
            "https://github.com/Acme/Siltbed.git",
            "https://alice:s3cr@t@GitHub.com/Acme/Siltbed.git/",
            "https://token@github.com:443/Acme/Siltbed.git",
            "ssh://git@github.com/Acme/Siltbed.git",
            "ssh://git@github.com:22/Acme/Siltbed/",
            "git://github.com/Acme/Siltbed.git",
            "git+ssh://git@github.com:22/Acme/Siltbed.git",
            "http://github.com:80/Acme/Siltbed.git",
        ] {
            assert_eq!(
                normalize_git_remote(raw),
                expected,
                "failed to normalize {raw:?}"
            );
        }

        // Non-default port is preserved.
        assert_eq!(
            normalize_git_remote("ssh://git@GitLab.Internal:2222/team/repo.git"),
            Some("gitlab.internal:2222/team/repo".to_string())
        );

        // `file://` strips userinfo, normalizes localhost, and keeps trailing `.git`.
        assert_eq!(
            normalize_git_remote("file://alice@localhost/Repo.git"),
            Some("file:///Repo.git".to_string())
        );
        assert_eq!(
            normalize_git_remote("file:///tmp/my-repo.git"),
            Some("file:///tmp/my-repo.git".to_string())
        );

        // The raw form keeps the host name as written, for the redaction check on it.
        let file = parse_git_remote("file://alice@Build.Example/Repo.git").unwrap();
        assert_eq!(file.without_userinfo, "file://Build.Example/Repo.git");
        assert_eq!(file.normalized, "file://build.example/Repo.git");

        // IPv6 literals have one spelling.
        for raw in [
            "https://[2001:DB8::1]/r",
            "ssh://git@[2001:db8:0:0::1]:22/r",
            "git@[2001:db8::1]:r.git",
            "git@[2001:db8::1]:r",
        ] {
            assert_eq!(normalize_git_remote(raw), Some("[2001:db8::1]/r".into()));
        }
        let file = parse_git_remote("file://me@[2001:DB8::1]/srv/r.git").unwrap();
        assert_eq!(file.without_userinfo, "file://[2001:DB8::1]/srv/r.git");
        assert_eq!(file.normalized, "file://[2001:db8::1]/srv/r.git");
        for raw in [
            "git@[2001:db8::1]r",
            "git@[2001:db8::1:r",
            "git@x[2001:db8::1]:r",
            "file://[2001:db8::1/r",
            "file://[nothing]/r",
        ] {
            assert_eq!(normalize_git_remote(raw), None, "{raw}");
        }
        assert_eq!(normalize_git_remote("https://[:::]/r"), None);
        assert_eq!(normalize_git_remote("https://[1:2]/r"), None);

        // Malformed / ambiguous / credential-in-path remotes are rejected (M2A-07).
        assert_eq!(normalize_git_remote(""), None);
        assert_eq!(normalize_git_remote("https://github.com/.git"), None);
        assert_eq!(normalize_git_remote("C:/local/repo"), None);
        assert_eq!(normalize_git_remote("https://host/a\nb"), None);
        assert_eq!(
            normalize_git_remote("https://user:1234/PassWORD567@host/repo.git"),
            None
        );
        assert_eq!(
            normalize_git_remote("https://ghp_AbCdEfGhIjKlMnOpQrStUvWxYz0123456789/repo.git"),
            None
        );
        assert_eq!(
            normalize_git_remote("file:///tmp/https://alice:RawSecret1234@localhost/repo.git"),
            None
        );
    }

    #[test]
    fn different_repositories_never_get_the_same_alias() {
        // An SSH path that is not the one of a hosting service is one on the server.
        for (raw, normalized) in [
            ("git@host:/team/app.git", "host//team/app.git"),
            ("alice@host:/team/app", "host//team/app"),
            ("host:/team/app/.git", "host//team/app/.git"),
            ("ssh://alice@host/team/app.git/", "host//team/app.git"),
            ("ssh://host:2222//team/app", "host:2222//team/app"),
            ("git+ssh://alice@host:22/team/app", "host//team/app"),
            ("git@host:~alice/app", "host/~alice/app"),
            ("https://host/~alice/app", "host/~alice/app"),
            ("https://alice@host/team/app", "host/team/app"),
            ("https://host/team/App.GIT", "host/team/App.GIT"),
            ("file:///team/app.GIT", "file:///team/app.GIT"),
        ] {
            assert_eq!(normalize_git_remote(raw), Some(normalized.into()), "{raw}");
        }
        // Whose home, or which repository, is not known.
        for raw in [
            "alice@host:team/app",
            "host:team/app.git",
            "alice@host:~/app",
            "ssh://alice@host/~/app",
            "ssh://host/~bob/app",
            "git@host:team/app#east.git",
            "git@host:team/app?two.git",
            "https://host/team/app?two",
            "ssh://git@host/team/app#east.git",
            "file:///team/app#east.git",
        ] {
            assert_eq!(normalize_git_remote(raw), None, "{raw}");
        }
    }

    #[test]
    fn path_normalization_relative_git_dir_and_borrowed_prefix_iteration() {
        assert_eq!(normalize_alias_path("/a//b///c/"), Some("/a/b/c".into()));
        assert_eq!(normalize_alias_path("///"), Some("/".into()));
        assert_eq!(normalize_alias_path(""), None);
        assert_eq!(normalize_alias_path("relative/path"), None);
        assert_eq!(normalize_alias_path("/a/\0b"), None);
        assert_eq!(normalize_alias_path(&"/x".repeat(2049)), None);

        assert_eq!(
            resolve_git_common_dir(".git", Some("/a")),
            Some("/a/.git".into())
        );
        assert_eq!(
            resolve_git_common_dir(".git", Some("/b")),
            Some("/b/.git".into())
        );
        assert_eq!(
            resolve_git_common_dir("../shared/.git", Some("/a/wt")),
            Some("/a/shared/.git".into())
        );
        assert_eq!(resolve_git_common_dir(".git", None), None);
        assert_eq!(resolve_git_common_dir(".git", Some("rel/cwd")), None);

        assert!(path_matches_prefix("/a/b", "/a/b"));
        assert!(path_matches_prefix("/a/b/c", "/a/b"));
        assert!(!path_matches_prefix("/a/bc", "/a/b"));
        assert!(!path_matches_prefix("/a", "/a/b"));
        assert!(path_matches_prefix("/anything", "/"));

        let prefixes: Vec<&str> = iter_path_ancestor_prefixes("/a/b/c").collect();
        assert_eq!(prefixes, vec!["/a/b/c", "/a/b", "/a", "/"]);
        assert_eq!(
            iter_path_ancestor_prefixes("/").collect::<Vec<_>>(),
            vec!["/"]
        );
        assert!(iter_path_ancestor_prefixes("rel/path").next().is_none());
    }

    #[test]
    fn strict_validators_match_spec() {
        assert!(is_valid_event_key("msg-123:abc_456"));
        assert!(!is_valid_event_key(""));
        assert!(!is_valid_event_key("has space"));
        assert!(!is_valid_event_key(&"a".repeat(MAX_EVENT_KEY_LEN + 1)));

        assert!(is_valid_fingerprint("0123456789abcdef"));
        assert!(!is_valid_fingerprint("0123456789abcde")); // 15 chars
        assert!(!is_valid_fingerprint("0123456789ABCDEF")); // uppercase
        assert!(!is_valid_fingerprint(
            "ghp_AbCdEfGhIjKlMnOpQrStUvWxYz0123456789"
        ));

        assert!(is_valid_snake_code("t3_author_v1"));
        assert!(!is_valid_snake_code("UpperCase"));
        assert!(!is_valid_snake_code("has-dash"));

        assert!(is_valid_vendor_meta_key("model.name_v2"));
        assert!(!is_valid_vendor_meta_key("bad key"));

        assert!(is_valid_issue_line_type("tool_use/v1:beta-2"));
        assert!(!is_valid_issue_line_type("line with space"));

        assert!(is_valid_issue_shape("{type:str,items:[int|?]}"));
        assert!(!is_valid_issue_shape("raw user sentence with spaces"));
    }

    #[test]
    fn truncate_chars_handles_multibyte_boundaries() {
        assert_eq!(truncate_chars("你好世界abcdef", 3), "你好世");
        assert_eq!(truncate_chars("abc", 10), "abc");
        assert_eq!(truncate_chars("abc", 0), "");
    }

    #[test]
    fn dot_segments_never_match_a_project_they_leave() {
        for raw in ["/work/a/../b", "/work/./a", "/work/a/..", "/.."] {
            assert_eq!(normalize_alias_path(raw), None, "{raw}");
        }
        assert_eq!(
            normalize_alias_path("/work/..a/.git").as_deref(),
            Some("/work/..a/.git")
        );
        assert!(!path_matches_prefix("/work/a/../b", "/work/a"));
        assert_eq!(
            resolve_git_common_dir("/work/a/sub/../.git", None).as_deref(),
            Some("/work/a/.git")
        );
    }

    #[test]
    fn local_and_absolute_ssh_remotes_preserve_dot_git_suffix() {
        for (raw, expected) in [
            ("file:///tmp/garden", "file:///tmp/garden"),
            ("file:///tmp/garden.git", "file:///tmp/garden.git"),
            ("file:///tmp/garden.git/", "file:///tmp/garden.git"),
            ("file:///tmp/garden/.git", "file:///tmp/garden/.git"),
            ("file://alice@localhost/garden.git", "file:///garden.git"),
            (
                "file://alice@Build.Example/srv/garden.git",
                "file://build.example/srv/garden.git",
            ),
            ("host:/srv/garden", "host//srv/garden"),
            ("host:/srv/garden.git", "host//srv/garden.git"),
            ("host:/srv/garden.git/", "host//srv/garden.git"),
            ("host:/srv/garden/.git", "host//srv/garden/.git"),
            ("git@host:/srv/garden.git", "host//srv/garden.git"),
            ("alice@host:/srv/garden.git", "host//srv/garden.git"),
            ("ssh://alice@host/srv/garden.git", "host//srv/garden.git"),
            ("ssh://alice@host/srv/garden.git/", "host//srv/garden.git"),
            (
                "ssh://host:2222/srv/garden.git",
                "host:2222//srv/garden.git",
            ),
            (
                "git+ssh://alice@host:22/srv/garden.git",
                "host//srv/garden.git",
            ),
            // Hosting-service conventions still strip trailing `.git`.
            ("https://github.com/org/garden.git", "github.com/org/garden"),
            ("git@github.com:org/garden.git", "github.com/org/garden"),
            (
                "ssh://git@github.com/org/garden.git",
                "github.com/org/garden",
            ),
            ("git://github.com/org/garden.git", "github.com/org/garden"),
        ] {
            assert_eq!(normalize_git_remote(raw), Some(expected.into()), "{raw}");
        }
        assert_ne!(
            normalize_git_remote("file:///tmp/garden"),
            normalize_git_remote("file:///tmp/garden.git")
        );
        assert_ne!(
            normalize_git_remote("git@host:/srv/garden"),
            normalize_git_remote("git@host:/srv/garden.git")
        );
        assert_ne!(
            normalize_git_remote("ssh://alice@host/srv/garden"),
            normalize_git_remote("ssh://alice@host/srv/garden.git")
        );
    }

    #[test]
    fn git_remote_rejects_leading_trailing_and_unicode_whitespace_while_paths_keep_spaces() {
        for raw in [
            " file:///tmp/garden",
            "file:///tmp/garden ",
            "file:///tmp/garden\t",
            "\tfile:///tmp/garden",
            "file:///tmp/garden\n",
            "\nhttps://github.com/org/garden",
            "https://github.com/org/garden ",
            " git@github.com:org/garden.git",
            "git@github.com:org/garden.git ",
            "file:///tmp/garden\u{3000}",
            "\u{3000}file:///tmp/garden",
            "file:///tmp/garden\u{00A0}",
            "\u{00A0}https://github.com/org/garden",
            "file:///tmp/garden\r",
        ] {
            assert_eq!(normalize_git_remote(raw), None, "must reject {raw:?}");
        }

        // Filesystem path aliases preserve spaces verbatim and never collapse distinct dirs.
        assert_eq!(
            normalize_alias_path("/tmp/garden "),
            Some("/tmp/garden ".into())
        );
        assert_eq!(
            normalize_alias_path("/tmp/garden /"),
            Some("/tmp/garden ".into())
        );
        assert_ne!(
            normalize_alias_path("/tmp/garden"),
            normalize_alias_path("/tmp/garden ")
        );
        assert_eq!(
            resolve_git_common_dir("/tmp/garden /.git", None),
            Some("/tmp/garden /.git".into())
        );
        assert_eq!(
            resolve_git_common_dir(".git", Some("/tmp/garden ")),
            Some("/tmp/garden /.git".into())
        );
        assert!(!path_matches_prefix("/tmp/garden ", "/tmp/garden"));
        assert!(!path_matches_prefix("/tmp/garden", "/tmp/garden "));
        assert!(path_matches_prefix("/tmp/garden /sub", "/tmp/garden "));
    }
}
