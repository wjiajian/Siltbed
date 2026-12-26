//! Pure secret redaction with character-offset mapping and fixed-point idempotency (§3.5).
//!
//! Architecture:
//! - Layer 1 exact scanners (`pem`, `tokens`, `url`, `auth`, `curl`, `generic`) sharing a
//!   single set of forward-progress-guaranteed scanning primitives (`primitives`).
//! - Layer 2 proximity fallback (`proximity`) catching random-looking secret tokens near
//!   secret keywords regardless of surrounding syntax combinations.
//! - Single-pass overlap merging (outermost span wins `kind`) and fixed-point convergence
//!   (up to `MAX_FIXED_POINT_ROUNDS = 8`) with composed `OffsetMap` (`spans`).

mod auth;
mod curl;
mod generic;
mod pem;
mod primitives;
mod proximity;
mod spans;
mod tokens;
mod url;

#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_b3s4;
#[cfg(test)]
mod tests_l1_matrix;
#[cfg(test)]
mod tests_l2_ref;
#[cfg(test)]
mod tests_r10;
#[cfg(test)]
mod tests_r7;

use std::fmt;
use std::sync::OnceLock;

use crate::redact::auth::CompiledAuthScanners;
use crate::redact::curl::CompiledCurlScanner;
use crate::redact::generic::CompiledGenericScanner;
use crate::redact::pem::scan_pem_private_keys;
use crate::redact::primitives::ByteMatch;
use crate::redact::proximity::CompiledProximityScanner;
use crate::redact::spans::{apply_byte_matches, map_byte_matches, merge_byte_matches};
use crate::redact::tokens::{
    CompiledVendorRule, compile_vendor_rules, scan_jwts, scan_named_key_tokens,
    scan_sk_segmented_tokens, scan_vendor_tokens,
};
use crate::redact::url::scan_url_credentials;

pub use crate::redact::primitives::is_exact_known_placeholder;
pub use crate::redact::spans::{OffsetMap, RedactionResult, RedactionSpan};

/// Bumped whenever redaction patterns or semantics change.
pub const REDACTOR_VERSION: u32 = 12;

/// Default maximum input size accepted by [`redact`] (16 MiB, §3.5).
pub const DEFAULT_MAX_INPUT_BYTES: usize = 16 * 1024 * 1024;

/// Default compiled regex size limit (bytes).
pub const DEFAULT_REGEX_SIZE_LIMIT: usize = 4 * 1024 * 1024;

/// Default regex DFA cache size limit (bytes).
pub const DEFAULT_REGEX_DFA_SIZE_LIMIT: usize = 4 * 1024 * 1024;

/// Maximum fixed-point redaction rounds before failing closed (§3.5, M1-88).
pub const MAX_FIXED_POINT_ROUNDS: usize = 8;

/// Categories of redacted secrets, ordered by specificity for tie-breaking equal spans.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum RedactKind {
    PemPrivateKey,
    AnthropicKey,
    OpenAiKey,
    AwsAccessKey,
    GitHubToken,
    GitLabToken,
    GoogleApiKey,
    SlackToken,
    StripeKey,
    NpmToken,
    Jwt,
    AuthHeader,
    UrlCredentials,
    GenericSecret,
}

impl RedactKind {
    pub const ALL: [Self; 14] = [
        Self::PemPrivateKey,
        Self::AnthropicKey,
        Self::OpenAiKey,
        Self::AwsAccessKey,
        Self::GitHubToken,
        Self::GitLabToken,
        Self::GoogleApiKey,
        Self::SlackToken,
        Self::StripeKey,
        Self::NpmToken,
        Self::Jwt,
        Self::AuthHeader,
        Self::UrlCredentials,
        Self::GenericSecret,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::PemPrivateKey => "pem_private_key",
            Self::AnthropicKey => "anthropic_key",
            Self::OpenAiKey => "openai_key",
            Self::AwsAccessKey => "aws_access_key",
            Self::GitHubToken => "github_token",
            Self::GitLabToken => "gitlab_token",
            Self::GoogleApiKey => "google_api_key",
            Self::SlackToken => "slack_token",
            Self::StripeKey => "stripe_key",
            Self::NpmToken => "npm_token",
            Self::Jwt => "jwt",
            Self::AuthHeader => "auth_header",
            Self::UrlCredentials => "url_credentials",
            Self::GenericSecret => "generic_secret",
        }
    }

    pub fn placeholder(self) -> String {
        format!("[REDACTED:{}]", self.as_str())
    }
}

/// Configuration limits for redaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RedactorConfig {
    pub max_input_bytes: usize,
    pub regex_size_limit: usize,
    pub regex_dfa_size_limit: usize,
}

impl Default for RedactorConfig {
    fn default() -> Self {
        Self {
            max_input_bytes: DEFAULT_MAX_INPUT_BYTES,
            regex_size_limit: DEFAULT_REGEX_SIZE_LIMIT,
            regex_dfa_size_limit: DEFAULT_REGEX_DFA_SIZE_LIMIT,
        }
    }
}

/// Redaction failure (never carries raw secret or input text).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RedactError {
    InputTooLarge { actual: usize, max: usize },
    OutputTooLarge { actual: usize, max: usize },
    RuleCompileFailed { rule: &'static str },
    NonConvergentRedaction { rounds: usize },
}

impl fmt::Display for RedactError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InputTooLarge { actual, max } => {
                write!(f, "redaction input too large: {actual} bytes (max {max})")
            }
            Self::OutputTooLarge { actual, max } => {
                write!(f, "redaction output too large: {actual} bytes (max {max})")
            }
            Self::RuleCompileFailed { rule } => {
                write!(f, "redaction rule failed to compile within budget: {rule}")
            }
            Self::NonConvergentRedaction { rounds } => {
                write!(f, "redaction failed to converge within {rounds} rounds")
            }
        }
    }
}

impl std::error::Error for RedactError {}

struct CompiledRedactor {
    vendor_rules: Vec<CompiledVendorRule>,
    auth_scanners: CompiledAuthScanners,
    curl_scanner: CompiledCurlScanner,
    generic_scanner: CompiledGenericScanner,
    proximity_scanner: CompiledProximityScanner,
}

impl CompiledRedactor {
    fn compile(cfg: RedactorConfig) -> Result<Self, RedactError> {
        Ok(Self {
            vendor_rules: compile_vendor_rules(cfg.regex_size_limit, cfg.regex_dfa_size_limit)?,
            auth_scanners: CompiledAuthScanners::compile(
                cfg.regex_size_limit,
                cfg.regex_dfa_size_limit,
            )?,
            curl_scanner: CompiledCurlScanner::compile(
                cfg.regex_size_limit,
                cfg.regex_dfa_size_limit,
            )?,
            generic_scanner: CompiledGenericScanner::compile(
                cfg.regex_size_limit,
                cfg.regex_dfa_size_limit,
            )?,
            proximity_scanner: CompiledProximityScanner::compile(
                cfg.regex_size_limit,
                cfg.regex_dfa_size_limit,
            )?,
        })
    }

    fn scan_single_round(&self, text: &str) -> Vec<ByteMatch> {
        // Layer 1: precise syntax-aware rules take priority until converged so composite
        // Layer 1 values (`Cookie: sid=<ghp>.<sec>`) merge under their Layer 1 kind.
        let mut l1_raw = Vec::new();
        scan_pem_private_keys(text, &mut l1_raw);
        scan_vendor_tokens(&self.vendor_rules, text, &mut l1_raw);
        scan_sk_segmented_tokens(text, &mut l1_raw);
        scan_named_key_tokens(text, &mut l1_raw);
        scan_jwts(text, &mut l1_raw);
        scan_url_credentials(text, &mut l1_raw);
        self.auth_scanners.scan_all(text, &mut l1_raw);
        self.curl_scanner.scan(text, &mut l1_raw);
        self.generic_scanner.scan(text, &mut l1_raw);
        if !l1_raw.is_empty() {
            return merge_byte_matches(l1_raw);
        }

        // Layer 2: syntax-agnostic proximity fallback once Layer 1 has no remaining matches.
        let mut l2_raw = Vec::new();
        self.proximity_scanner.scan(text, &mut l2_raw);
        merge_byte_matches(l2_raw)
    }

    fn redact(&self, text: &str, max_input_bytes: usize) -> Result<RedactionResult, RedactError> {
        if text.len() > max_input_bytes {
            return Err(RedactError::InputTooLarge {
                actual: text.len(),
                max: max_input_bytes,
            });
        }
        if text.is_empty() {
            return Ok(RedactionResult {
                text: String::new(),
                offset_map: OffsetMap::identity(0),
                redactor_version: REDACTOR_VERSION,
            });
        }

        // Fixed-point convergence loop (§3.5, M1-88, M1-143): iterate until a pass finds zero
        // new matches, failing closed on OutputTooLarge on the first round if placeholders expand
        // past `max_input_bytes`.
        let mut current = text.to_string();
        let mut composed_map = OffsetMap::identity(text.chars().count());
        let mut rounds = 0;
        let mut original_scanned = false;

        loop {
            let mut matches = self.scan_single_round(&current);
            if !matches.is_empty() {
                rounds += 1;
            } else if !original_scanned {
                original_scanned = true;
                matches = self.scan_original(text, &current, &composed_map);
            }
            if matches.is_empty() {
                return Ok(RedactionResult {
                    text: current,
                    offset_map: composed_map,
                    redactor_version: REDACTOR_VERSION,
                });
            }
            if rounds > MAX_FIXED_POINT_ROUNDS {
                return Err(RedactError::NonConvergentRedaction {
                    rounds: MAX_FIXED_POINT_ROUNDS,
                });
            }
            let step = apply_byte_matches(&current, &matches);
            if step.text.len() > max_input_bytes {
                return Err(RedactError::OutputTooLarge {
                    actual: step.text.len(),
                    max: max_input_bytes,
                });
            }
            composed_map = composed_map.compose(&step.offset_map);
            current = step.text;
        }
    }

    /// Layer 2 matches of the original text that `current` still shows. Layer 1 may have redacted
    /// the keyword that gives them away together with an earlier value (M1-252).
    fn scan_original(&self, text: &str, current: &str, map: &OffsetMap) -> Vec<ByteMatch> {
        if map.replacements().is_empty() {
            return Vec::new();
        }
        let mut matches = Vec::new();
        self.proximity_scanner.scan(text, &mut matches);
        let matches = merge_byte_matches(matches);
        map_byte_matches(text, current, map, &matches)
            .into_iter()
            .filter(|m| {
                current
                    .get(m.start..m.end)
                    .is_some_and(|val| !is_exact_known_placeholder(val))
            })
            .collect()
    }
}

fn default_compiled_redactor() -> Result<&'static CompiledRedactor, RedactError> {
    static DEFAULT_REDACTOR: OnceLock<Result<CompiledRedactor, RedactError>> = OnceLock::new();
    match DEFAULT_REDACTOR.get_or_init(|| CompiledRedactor::compile(RedactorConfig::default())) {
        Ok(compiled) => Ok(compiled),
        Err(e) => Err(e.clone()),
    }
}

/// Redact secrets using the default configuration (`DEFAULT_MAX_INPUT_BYTES` = 16 MiB).
pub fn redact(text: &str) -> Result<RedactionResult, RedactError> {
    let compiled = default_compiled_redactor()?;
    compiled.redact(text, DEFAULT_MAX_INPUT_BYTES)
}

/// Redact secrets with explicit resource and size limits.
pub fn redact_with_config(
    text: &str,
    config: RedactorConfig,
) -> Result<RedactionResult, RedactError> {
    let compiled = CompiledRedactor::compile(config)?;
    compiled.redact(text, config.max_input_bytes)
}
