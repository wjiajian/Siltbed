//! Pure-text parsing and comment-preserving editing for `[retrieval]` and `[embedding.*]` in
//! `config.toml` (`docs/MODULES_AND_ACCESS.md` §4.5, §4.7, §5).

use thiserror::Error;
use toml_edit::{DocumentMut, Item, Table, TableLike, value};

use crate::catalog::{self, BuiltinModel};
use crate::secrets::validate_secret_name;
use siltbed_core::embedding::{EmbedSpec, Pooling};

const SUPPORTED_CONFIG_VERSION: i64 = 1;
const DEFAULT_BUILTIN_PROFILE: &str = "local";
const DEFAULT_REMOTE_MAX_TOKENS: usize = 8_192;
const MIN_REMOTE_MAX_TOKENS: usize = 64;
const MIN_REMOTE_DIMENSIONS: usize = 1;
const MAX_REMOTE_DIMENSIONS: usize = 4_096;
/// Reserve at least one 4-byte UTF-8 scalar after any prefix so `split` always makes progress.
const MIN_CONTENT_BYTES_AFTER_PREFIX: usize = 4;

/// Validated `kind = "openai-compatible"` embedding profile from `config.toml` (§4.7).
#[derive(Debug, Clone)]
pub struct OpenAiCompatibleConfig {
    pub profile_name: String,
    pub base_url: String,
    pub host: String,
    pub is_loopback_http: bool,
    pub model: String,
    pub dimensions: usize,
    pub min_similarity: f64,
    pub max_tokens: usize,
    pub query_prefix: String,
    pub document_prefix: String,
    pub send_dimensions: bool,
    pub api_key_name: Option<String>,
}

impl PartialEq for OpenAiCompatibleConfig {
    fn eq(&self, other: &Self) -> bool {
        self.profile_name == other.profile_name
            && self.base_url == other.base_url
            && self.host == other.host
            && self.is_loopback_http == other.is_loopback_http
            && self.model == other.model
            && self.dimensions == other.dimensions
            && self.min_similarity.to_bits() == other.min_similarity.to_bits()
            && self.max_tokens == other.max_tokens
            && self.query_prefix == other.query_prefix
            && self.document_prefix == other.document_prefix
            && self.send_dimensions == other.send_dimensions
            && self.api_key_name == other.api_key_name
    }
}

impl Eq for OpenAiCompatibleConfig {}

impl OpenAiCompatibleConfig {
    /// Comparability specification for vectors produced by this remote endpoint (§4.7).
    ///
    /// Threshold (`min_similarity`), `send_dimensions`, and `api_key` intentionally stay out of
    /// the spec so changing them does not create a separate vector database.
    pub fn spec(&self) -> EmbedSpec {
        EmbedSpec {
            provider: format!("openai-compatible:{}", self.base_url),
            model: self.model.clone(),
            revision: String::new(),
            dimensions: self.dimensions,
            max_tokens: self.max_tokens,
            query_prefix: self.query_prefix.clone(),
            document_prefix: self.document_prefix.clone(),
            pooling: Pooling::Provider,
        }
    }
}

/// Effective embedding selection decoded from `config.toml`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EmbeddingChoice {
    Off,
    Builtin(&'static BuiltinModel),
    OpenAiCompatible(OpenAiCompatibleConfig),
    Invalid { reason: &'static str },
}

/// One `[embedding.<name>]` entry listed from `config.toml`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfiguredProfile {
    Builtin {
        name: String,
        model: &'static BuiltinModel,
    },
    OpenAiCompatible(OpenAiCompatibleConfig),
    Invalid {
        name: String,
        reason: &'static str,
    },
}

impl ConfiguredProfile {
    pub fn name(&self) -> &str {
        match self {
            Self::Builtin { name, .. } | Self::Invalid { name, .. } => name,
            Self::OpenAiCompatible(cfg) => &cfg.profile_name,
        }
    }
}

/// Failure when editing or inspecting `config.toml` text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum ConfigError {
    #[error("config.toml is not valid TOML")]
    InvalidToml,
    #[error("config.toml has unsupported structure: {reason}")]
    InvalidStructure { reason: &'static str },
}

impl ConfigError {
    /// Stable machine-readable error code.
    pub const fn code(&self) -> &'static str {
        match self {
            Self::InvalidToml => "invalid_toml",
            Self::InvalidStructure { reason } => reason,
        }
    }
}

/// Parse `config.toml` content into the active embedding choice.
///
/// Missing or disabled configuration yields [`EmbeddingChoice::Off`]; malformed or unsupported
/// sections yield [`EmbeddingChoice::Invalid`] so callers can degrade to keyword-only search
/// without blocking daemon startup.
pub fn parse(text: &str) -> EmbeddingChoice {
    if text.trim().is_empty() {
        return EmbeddingChoice::Off;
    }

    let Ok(doc) = text.parse::<DocumentMut>() else {
        return EmbeddingChoice::Invalid {
            reason: "invalid_toml",
        };
    };

    if let Some(version_item) = doc.get("version")
        && version_item.as_integer() != Some(SUPPORTED_CONFIG_VERSION)
    {
        return EmbeddingChoice::Invalid {
            reason: "unsupported_version",
        };
    }

    let Some(retrieval_item) = doc.get("retrieval") else {
        return EmbeddingChoice::Off;
    };
    let Some(retrieval) = retrieval_item.as_table_like() else {
        return EmbeddingChoice::Invalid {
            reason: "invalid_retrieval_section",
        };
    };

    let Some(embedding_name_item) = retrieval.get("embedding") else {
        return EmbeddingChoice::Off;
    };
    let Some(profile_name) = embedding_name_item.as_str().filter(|s| !s.is_empty()) else {
        return EmbeddingChoice::Invalid {
            reason: "invalid_embedding_name",
        };
    };

    let Some(embeddings_table) = doc.get("embedding").and_then(Item::as_table_like) else {
        return EmbeddingChoice::Invalid {
            reason: "missing_embedding_profile",
        };
    };
    let Some(profile) = embeddings_table
        .get(profile_name)
        .and_then(Item::as_table_like)
    else {
        return EmbeddingChoice::Invalid {
            reason: "missing_embedding_profile",
        };
    };

    match parse_profile_table(profile_name, profile) {
        ConfiguredProfile::Builtin { model, .. } => EmbeddingChoice::Builtin(model),
        ConfiguredProfile::OpenAiCompatible(cfg) => EmbeddingChoice::OpenAiCompatible(cfg),
        ConfiguredProfile::Invalid { reason, .. } => EmbeddingChoice::Invalid { reason },
    }
}

/// Return the currently selected `[retrieval] embedding` profile name, if set and valid UTF-8 string.
pub fn active_profile_name(text: &str) -> Option<String> {
    if text.trim().is_empty() {
        return None;
    }
    let doc = text.parse::<DocumentMut>().ok()?;
    if let Some(version_item) = doc.get("version")
        && version_item.as_integer() != Some(SUPPORTED_CONFIG_VERSION)
    {
        return None;
    }
    doc.get("retrieval")?
        .as_table_like()?
        .get("embedding")?
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

/// Parse all `[embedding.<name>]` profiles defined in `config.toml`.
pub fn list_profiles(text: &str) -> Result<Vec<ConfiguredProfile>, ConfigError> {
    if text.trim().is_empty() {
        return Ok(Vec::new());
    }
    let doc = text
        .parse::<DocumentMut>()
        .map_err(|_| ConfigError::InvalidToml)?;
    if let Some(version_item) = doc.get("version")
        && version_item.as_integer() != Some(SUPPORTED_CONFIG_VERSION)
    {
        return Err(ConfigError::InvalidStructure {
            reason: "unsupported_version",
        });
    }
    let Some(item) = doc.get("embedding") else {
        return Ok(Vec::new());
    };
    let Some(embeddings) = item.as_table_like() else {
        return Err(ConfigError::InvalidStructure {
            reason: "invalid_embedding_section",
        });
    };

    let mut out = Vec::new();
    for (name, val) in embeddings.iter() {
        let Some(table) = val.as_table_like() else {
            out.push(ConfiguredProfile::Invalid {
                name: name.to_owned(),
                reason: "invalid_embedding_profile",
            });
            continue;
        };
        out.push(parse_profile_table(name, table));
    }
    Ok(out)
}

/// Parse one named `[embedding.<profile_name>]` profile from `config.toml`.
pub fn parse_profile(
    text: &str,
    profile_name: &str,
) -> Result<Option<ConfiguredProfile>, ConfigError> {
    if text.trim().is_empty() || profile_name.is_empty() {
        return Ok(None);
    }
    let doc = text
        .parse::<DocumentMut>()
        .map_err(|_| ConfigError::InvalidToml)?;
    if let Some(version_item) = doc.get("version")
        && version_item.as_integer() != Some(SUPPORTED_CONFIG_VERSION)
    {
        return Err(ConfigError::InvalidStructure {
            reason: "unsupported_version",
        });
    }
    let Some(item) = doc.get("embedding") else {
        return Ok(None);
    };
    let Some(embeddings) = item.as_table_like() else {
        return Err(ConfigError::InvalidStructure {
            reason: "invalid_embedding_section",
        });
    };
    let Some(val) = embeddings.get(profile_name) else {
        return Ok(None);
    };
    let Some(table) = val.as_table_like() else {
        return Ok(Some(ConfiguredProfile::Invalid {
            name: profile_name.to_owned(),
            reason: "invalid_embedding_profile",
        }));
    };
    Ok(Some(parse_profile_table(profile_name, table)))
}

/// Update `config.toml` text to enable an existing `[embedding.<profile_name>]` profile while
/// preserving comments and unrelated keys.
pub fn with_profile(text: &str, profile_name: &str) -> Result<String, ConfigError> {
    if profile_name.is_empty() {
        return Err(ConfigError::InvalidStructure {
            reason: "invalid_embedding_name",
        });
    }
    let mut doc = text
        .parse::<DocumentMut>()
        .map_err(|_| ConfigError::InvalidToml)?;

    validate_or_insert_version(&mut doc)?;

    if let Some(item) = doc.get("retrieval") {
        let retrieval = item.as_table_like().ok_or(ConfigError::InvalidStructure {
            reason: "invalid_retrieval_section",
        })?;
        validate_retrieval_embedding_if_present(retrieval)?;
    }

    let embeddings = doc.get("embedding").and_then(Item::as_table_like).ok_or(
        ConfigError::InvalidStructure {
            reason: "missing_embedding_profile",
        },
    )?;
    let profile_table = embeddings
        .get(profile_name)
        .and_then(Item::as_table_like)
        .ok_or(ConfigError::InvalidStructure {
            reason: "missing_embedding_profile",
        })?;
    if let ConfiguredProfile::Invalid { reason, .. } =
        parse_profile_table(profile_name, profile_table)
    {
        return Err(ConfigError::InvalidStructure { reason });
    }

    if !doc.contains_key("retrieval") {
        doc.insert("retrieval", Item::Table(Table::new()));
    }
    let retrieval = doc
        .get_mut("retrieval")
        .and_then(Item::as_table_like_mut)
        .ok_or(ConfigError::InvalidStructure {
            reason: "invalid_retrieval_section",
        })?;
    retrieval.insert("embedding", value(profile_name));

    Ok(doc.to_string())
}

/// Update `config.toml` text to enable a built-in embedding model while preserving unrelated keys
/// and comments.
pub fn with_builtin(text: &str, model: &BuiltinModel) -> Result<String, ConfigError> {
    let mut doc = text
        .parse::<DocumentMut>()
        .map_err(|_| ConfigError::InvalidToml)?;

    validate_or_insert_version(&mut doc)?;

    if let Some(item) = doc.get("retrieval") {
        let retrieval = item.as_table_like().ok_or(ConfigError::InvalidStructure {
            reason: "invalid_retrieval_section",
        })?;
        validate_retrieval_embedding_if_present(retrieval)?;
    }
    if let Some(item) = doc.get("embedding")
        && !item.is_table_like()
    {
        return Err(ConfigError::InvalidStructure {
            reason: "invalid_embedding_section",
        });
    }

    let profile_name = choose_builtin_profile_name(&doc)?;

    if !doc.contains_key("retrieval") {
        doc.insert("retrieval", Item::Table(Table::new()));
    }
    let retrieval = doc
        .get_mut("retrieval")
        .and_then(Item::as_table_like_mut)
        .ok_or(ConfigError::InvalidStructure {
            reason: "invalid_retrieval_section",
        })?;
    retrieval.insert("embedding", value(profile_name.as_str()));

    if !doc.contains_key("embedding") {
        // Keep `[embedding]` implicit so formatting emits `[embedding.local]` without a bare header.
        let mut table = Table::new();
        table.set_implicit(true);
        doc.insert("embedding", Item::Table(table));
    }
    let embeddings = doc
        .get_mut("embedding")
        .and_then(Item::as_table_like_mut)
        .ok_or(ConfigError::InvalidStructure {
            reason: "invalid_embedding_section",
        })?;
    if !embeddings.contains_key(&profile_name) {
        embeddings.insert(&profile_name, Item::Table(Table::new()));
    }
    let profile = embeddings
        .get_mut(&profile_name)
        .and_then(Item::as_table_like_mut)
        .ok_or(ConfigError::InvalidStructure {
            reason: "invalid_embedding_profile",
        })?;
    profile.insert("kind", value("builtin"));
    profile.insert("model", value(model.name));

    Ok(doc.to_string())
}

/// Update `config.toml` text to disable embeddings while preserving profiles, other keys, and
/// comments.
pub fn with_off(text: &str) -> Result<String, ConfigError> {
    if text.trim().is_empty() {
        return Ok(text.to_owned());
    }

    let mut doc = text
        .parse::<DocumentMut>()
        .map_err(|_| ConfigError::InvalidToml)?;

    if let Some(version_item) = doc.get("version")
        && version_item.as_integer() != Some(SUPPORTED_CONFIG_VERSION)
    {
        return Err(ConfigError::InvalidStructure {
            reason: "unsupported_version",
        });
    }

    if let Some(item) = doc.get_mut("retrieval") {
        let retrieval = item
            .as_table_like_mut()
            .ok_or(ConfigError::InvalidStructure {
                reason: "invalid_retrieval_section",
            })?;
        validate_retrieval_embedding_if_present(retrieval)?;
        retrieval.remove("embedding");
    }

    Ok(doc.to_string())
}

fn parse_profile_table(profile_name: &str, profile: &dyn TableLike) -> ConfiguredProfile {
    let Some(kind) = profile.get("kind").and_then(Item::as_str) else {
        return ConfiguredProfile::Invalid {
            name: profile_name.to_owned(),
            reason: "missing_kind",
        };
    };
    match kind {
        "builtin" => {
            let Some(model_name) = profile.get("model").and_then(Item::as_str) else {
                return ConfiguredProfile::Invalid {
                    name: profile_name.to_owned(),
                    reason: "missing_model",
                };
            };
            match catalog::find(model_name) {
                Some(model) => ConfiguredProfile::Builtin {
                    name: profile_name.to_owned(),
                    model,
                },
                None => ConfiguredProfile::Invalid {
                    name: profile_name.to_owned(),
                    reason: "unknown_model",
                },
            }
        }
        "openai-compatible" => match parse_openai_compatible(profile_name, profile) {
            Ok(cfg) => ConfiguredProfile::OpenAiCompatible(cfg),
            Err(reason) => ConfiguredProfile::Invalid {
                name: profile_name.to_owned(),
                reason,
            },
        },
        _ => ConfiguredProfile::Invalid {
            name: profile_name.to_owned(),
            reason: "unsupported_kind",
        },
    }
}

fn parse_openai_compatible(
    profile_name: &str,
    profile: &dyn TableLike,
) -> Result<OpenAiCompatibleConfig, &'static str> {
    let raw_url = profile
        .get("base_url")
        .and_then(Item::as_str)
        .ok_or("missing_base_url")?;
    let normalized = normalize_base_url(raw_url)?;

    let model = profile
        .get("model")
        .and_then(Item::as_str)
        .ok_or("missing_model")?;
    if model.trim().is_empty() || model.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err("invalid_model");
    }

    let raw_dims = profile
        .get("dimensions")
        .and_then(Item::as_integer)
        .ok_or("missing_dimensions")?;
    let dimensions = usize::try_from(raw_dims).map_err(|_| "invalid_dimensions")?;
    if !(MIN_REMOTE_DIMENSIONS..=MAX_REMOTE_DIMENSIONS).contains(&dimensions) {
        return Err("invalid_dimensions");
    }

    let min_similarity = match profile.get("min_similarity") {
        None => return Err("missing_min_similarity"),
        Some(item) => item.as_float().ok_or("invalid_min_similarity")?,
    };
    if !min_similarity.is_finite() || min_similarity <= 0.0 || min_similarity >= 1.0 {
        return Err("invalid_min_similarity");
    }

    let max_tokens = match profile.get("max_tokens") {
        None => DEFAULT_REMOTE_MAX_TOKENS,
        Some(item) => {
            let raw = item.as_integer().ok_or("invalid_max_tokens")?;
            let val = usize::try_from(raw).map_err(|_| "invalid_max_tokens")?;
            if val < MIN_REMOTE_MAX_TOKENS {
                return Err("invalid_max_tokens");
            }
            val
        }
    };

    let query_prefix = match profile.get("query_prefix") {
        None => String::new(),
        Some(item) => item.as_str().ok_or("invalid_query_prefix")?.to_owned(),
    };
    let document_prefix = match profile.get("document_prefix") {
        None => String::new(),
        Some(item) => item.as_str().ok_or("invalid_document_prefix")?.to_owned(),
    };
    if (!query_prefix.is_empty()
        && !matches!(
            siltbed_core::redact::redact(&query_prefix),
            Ok(res) if res.redaction_count() == 0
        ))
        || (!document_prefix.is_empty()
            && !matches!(
                siltbed_core::redact::redact(&document_prefix),
                Ok(res) if res.redaction_count() == 0
            ))
    {
        return Err("secret_in_prefix");
    }
    if query_prefix
        .len()
        .saturating_add(MIN_CONTENT_BYTES_AFTER_PREFIX)
        > max_tokens
        || document_prefix
            .len()
            .saturating_add(MIN_CONTENT_BYTES_AFTER_PREFIX)
            > max_tokens
    {
        return Err("invalid_prefix_length");
    }

    let send_dimensions = match profile.get("send_dimensions") {
        None => false,
        Some(item) => item.as_bool().ok_or("invalid_send_dimensions")?,
    };

    let api_key_name = match profile.get("api_key") {
        None => None,
        Some(item) => {
            let raw = item.as_str().ok_or("invalid_api_key")?;
            let name = raw.strip_prefix("file:").ok_or("invalid_api_key")?;
            if !validate_secret_name(name) {
                return Err("invalid_api_key");
            }
            Some(name.to_owned())
        }
    };

    Ok(OpenAiCompatibleConfig {
        profile_name: profile_name.to_owned(),
        base_url: normalized.base_url,
        host: normalized.host,
        is_loopback_http: normalized.is_loopback_http,
        model: model.to_owned(),
        dimensions,
        min_similarity,
        max_tokens,
        query_prefix,
        document_prefix,
        send_dimensions,
        api_key_name,
    })
}

struct NormalizedBaseUrl {
    base_url: String,
    host: String,
    is_loopback_http: bool,
}

/// Validate and normalize `base_url` (§4.7):
/// - Allows `https://`, or `http://` strictly to `127.0.0.1`, `[::1]`, or `localhost`.
/// - Rejects userinfo (`@`), query (`?`), fragment (`#`), whitespace, and control chars.
/// - Lowercases scheme and host, trims trailing `/`.
fn normalize_base_url(raw: &str) -> Result<NormalizedBaseUrl, &'static str> {
    if raw.is_empty()
        || raw
            .bytes()
            .any(|b| b <= 0x20 || b == 0x7f || b == b'?' || b == b'#' || b == b'\\')
    {
        return Err("invalid_base_url");
    }

    let Some((scheme_raw, rest)) = raw.split_once("://") else {
        return Err("invalid_base_url");
    };
    let (scheme, is_http) = if scheme_raw.eq_ignore_ascii_case("https") {
        ("https", false)
    } else if scheme_raw.eq_ignore_ascii_case("http") {
        ("http", true)
    } else {
        return Err("invalid_base_url");
    };

    let (authority, path_raw) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, ""),
    };
    if authority.is_empty() || authority.contains('@') {
        return Err("invalid_base_url");
    }

    let (host_lower, port_part) = parse_authority(authority)?;
    if is_http && !is_loopback_host(&host_lower) {
        return Err("insecure_base_url");
    }

    let trimmed_path = path_raw.trim_end_matches('/');
    let base_url = format!("{scheme}://{host_lower}{port_part}{trimmed_path}");

    Ok(NormalizedBaseUrl {
        base_url,
        host: host_lower,
        is_loopback_http: is_http,
    })
}

fn parse_authority(authority: &str) -> Result<(String, String), &'static str> {
    if let Some(after_open) = authority.strip_prefix('[') {
        let Some((ipv6_inner, tail)) = after_open.split_once(']') else {
            return Err("invalid_base_url");
        };
        if ipv6_inner.is_empty()
            || !ipv6_inner
                .bytes()
                .all(|b| b.is_ascii_hexdigit() || b == b':' || b == b'.')
        {
            return Err("invalid_base_url");
        }
        let port_part = parse_optional_port(tail)?;
        return Ok((format!("[{}]", ipv6_inner.to_ascii_lowercase()), port_part));
    }

    let (host_raw, port_tail) = match authority.split_once(':') {
        Some((h, p)) => (h, Some(p)),
        None => (authority, None),
    };
    if host_raw.is_empty()
        || host_raw.starts_with('.')
        || host_raw.ends_with('.')
        || host_raw.contains("..")
        || !host_raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')
    {
        return Err("invalid_base_url");
    }
    let port_part = match port_tail {
        None => String::new(),
        Some(p) => parse_optional_port(&format!(":{p}"))?,
    };
    Ok((host_raw.to_ascii_lowercase(), port_part))
}

fn parse_optional_port(tail: &str) -> Result<String, &'static str> {
    if tail.is_empty() {
        return Ok(String::new());
    }
    let Some(port_str) = tail.strip_prefix(':') else {
        return Err("invalid_base_url");
    };
    if port_str.is_empty() || !port_str.bytes().all(|b| b.is_ascii_digit()) {
        return Err("invalid_base_url");
    }
    let port: u16 = port_str.parse().map_err(|_| "invalid_base_url")?;
    if port == 0 {
        return Err("invalid_base_url");
    }
    Ok(format!(":{port}"))
}

fn is_loopback_host(host_lower: &str) -> bool {
    matches!(host_lower, "127.0.0.1" | "[::1]" | "localhost")
}

fn validate_retrieval_embedding_if_present(retrieval: &dyn TableLike) -> Result<(), ConfigError> {
    if let Some(item) = retrieval.get("embedding")
        && !item.is_str()
    {
        return Err(ConfigError::InvalidStructure {
            reason: "invalid_embedding_name",
        });
    }
    Ok(())
}

fn validate_or_insert_version(doc: &mut DocumentMut) -> Result<(), ConfigError> {
    if let Some(version_item) = doc.get("version") {
        if version_item.as_integer() != Some(SUPPORTED_CONFIG_VERSION) {
            return Err(ConfigError::InvalidStructure {
                reason: "unsupported_version",
            });
        }
    } else {
        doc.insert("version", value(SUPPORTED_CONFIG_VERSION));
    }
    Ok(())
}

fn is_reusable_builtin_profile(embeddings: &dyn TableLike, name: &str) -> bool {
    let Some(item) = embeddings.get(name) else {
        return false;
    };
    let Some(table) = item.as_table_like() else {
        return false;
    };
    table.get("kind").and_then(Item::as_str) == Some("builtin")
}

fn is_available_for_builtin(embeddings: &dyn TableLike, name: &str) -> bool {
    match embeddings.get(name) {
        None => true,
        Some(item) => item.as_table_like().is_some_and(|table| {
            matches!(
                table.get("kind").and_then(Item::as_str),
                None | Some("builtin")
            )
        }),
    }
}

fn choose_builtin_profile_name(doc: &DocumentMut) -> Result<String, ConfigError> {
    let embeddings = doc.get("embedding").and_then(Item::as_table_like);

    if let Some(current) = doc
        .get("retrieval")
        .and_then(Item::as_table_like)
        .and_then(|t| t.get("embedding"))
        .and_then(Item::as_str)
        .filter(|s| !s.is_empty())
        && embeddings.is_some_and(|e| is_reusable_builtin_profile(e, current))
    {
        return Ok(current.to_owned());
    }

    let Some(embeddings) = embeddings else {
        return Ok(DEFAULT_BUILTIN_PROFILE.to_owned());
    };

    if is_available_for_builtin(embeddings, DEFAULT_BUILTIN_PROFILE) {
        return Ok(DEFAULT_BUILTIN_PROFILE.to_owned());
    }
    if is_available_for_builtin(embeddings, "builtin") {
        return Ok("builtin".to_owned());
    }

    for idx in 2..1000u32 {
        let candidate = format!("builtin-{idx}");
        if is_available_for_builtin(embeddings, &candidate) {
            return Ok(candidate);
        }
    }

    Err(ConfigError::InvalidStructure {
        reason: "no_available_profile_name",
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_handles_off_and_valid_builtins() {
        assert_eq!(parse(""), EmbeddingChoice::Off);
        assert_eq!(parse("   # comment only\n"), EmbeddingChoice::Off);
        assert_eq!(parse("version = 1\n[other]\nx = 1\n"), EmbeddingChoice::Off);
        assert_eq!(
            parse("version = 1\n[retrieval]\n# disabled\n"),
            EmbeddingChoice::Off
        );

        for model in catalog::all() {
            let text = format!(
                "version = 1\n[retrieval]\nembedding = \"local\"\n[embedding.local]\nkind = \"builtin\"\nmodel = \"{}\"\n",
                model.name
            );
            assert_eq!(parse(&text), EmbeddingChoice::Builtin(model));
        }
    }

    #[test]
    fn parse_valid_openai_compatible_and_spec_fields() {
        let text = "\
version = 1
[retrieval]
embedding = \"my-api\"
[embedding.my-api]
kind = \"openai-compatible\"
base_url = \"HTTPS://API.Example.COM/v1///\"
model = \"text-embed-v1\"
dimensions = 1024
min_similarity = 0.5
api_key = \"file:my-api_key\"
";
        let EmbeddingChoice::OpenAiCompatible(cfg) = parse(text) else {
            panic!("expected valid openai-compatible config");
        };
        assert_eq!(cfg.profile_name, "my-api");
        assert_eq!(cfg.base_url, "https://api.example.com/v1");
        assert_eq!(cfg.host, "api.example.com");
        assert!(!cfg.is_loopback_http);
        assert_eq!(cfg.model, "text-embed-v1");
        assert_eq!(cfg.dimensions, 1024);
        assert!((cfg.min_similarity - 0.5).abs() < f64::EPSILON);
        assert_eq!(cfg.max_tokens, 8192);
        assert_eq!(cfg.query_prefix, "");
        assert_eq!(cfg.document_prefix, "");
        assert!(!cfg.send_dimensions);
        assert_eq!(cfg.api_key_name.as_deref(), Some("my-api_key"));

        let spec = cfg.spec();
        assert_eq!(
            spec.provider,
            "openai-compatible:https://api.example.com/v1"
        );
        assert_eq!(spec.model, "text-embed-v1");
        assert_eq!(spec.pooling, Pooling::Provider);

        // Changing threshold or api_key must NOT change spec id (§4.7).
        let mut alt = cfg.clone();
        alt.min_similarity = 0.7;
        alt.api_key_name = None;
        alt.send_dimensions = true;
        assert_eq!(alt.spec().id(), spec.id());

        // Loopback HTTP is allowed for 127.0.0.1, [::1], localhost.
        for url in [
            "http://127.0.0.1:8080/v1/",
            "http://[::1]:11434/v1",
            "http://localhost:8000",
        ] {
            let t = format!(
                "version = 1\n[retrieval]\nembedding = \"r\"\n[embedding.r]\nkind = \"openai-compatible\"\nbase_url = \"{url}\"\nmodel = \"m\"\ndimensions = 4\nmin_similarity = 0.5\n"
            );
            assert!(
                matches!(parse(&t), EmbeddingChoice::OpenAiCompatible(c) if c.is_loopback_http),
                "expected loopback http accepted for {url}"
            );
        }
    }

    #[test]
    fn parse_rejects_invalid_openai_compatible_configs() {
        let inline_secret = ["sk-", "demo-key-", "inline1234567890abcdef"].concat();
        let cases = [
            (
                "version = 1\n[retrieval]\nembedding = \"r\"\n[embedding.r]\nkind = \"openai-compatible\"\nmodel = \"m\"\ndimensions = 4\nmin_similarity = 0.5\n",
                "missing_base_url",
            ),
            (
                "version = 1\n[retrieval]\nembedding = \"r\"\n[embedding.r]\nkind = \"openai-compatible\"\nbase_url = \"http://api.example.com/v1\"\nmodel = \"m\"\ndimensions = 4\nmin_similarity = 0.5\n",
                "insecure_base_url",
            ),
            (
                "version = 1\n[retrieval]\nembedding = \"r\"\n[embedding.r]\nkind = \"openai-compatible\"\nbase_url = \"http://localhost.evil.com/v1\"\nmodel = \"m\"\ndimensions = 4\nmin_similarity = 0.5\n",
                "insecure_base_url",
            ),
            (
                "version = 1\n[retrieval]\nembedding = \"r\"\n[embedding.r]\nkind = \"openai-compatible\"\nbase_url = \"https://user:pass@api.example.com/v1\"\nmodel = \"m\"\ndimensions = 4\nmin_similarity = 0.5\n",
                "invalid_base_url",
            ),
            (
                "version = 1\n[retrieval]\nembedding = \"r\"\n[embedding.r]\nkind = \"openai-compatible\"\nbase_url = \"https://api.example.com/v1?x=1\"\nmodel = \"m\"\ndimensions = 4\nmin_similarity = 0.5\n",
                "invalid_base_url",
            ),
            (
                "version = 1\n[retrieval]\nembedding = \"r\"\n[embedding.r]\nkind = \"openai-compatible\"\nbase_url = \"https://api.example.com/v1#frag\"\nmodel = \"m\"\ndimensions = 4\nmin_similarity = 0.5\n",
                "invalid_base_url",
            ),
            (
                "version = 1\n[retrieval]\nembedding = \"r\"\n[embedding.r]\nkind = \"openai-compatible\"\nbase_url = \"https://api.example.com/v1\"\nmodel = \"m\"\ndimensions = 0\nmin_similarity = 0.5\n",
                "invalid_dimensions",
            ),
            (
                "version = 1\n[retrieval]\nembedding = \"r\"\n[embedding.r]\nkind = \"openai-compatible\"\nbase_url = \"https://api.example.com/v1\"\nmodel = \"m\"\ndimensions = 4097\nmin_similarity = 0.5\n",
                "invalid_dimensions",
            ),
            (
                "version = 1\n[retrieval]\nembedding = \"r\"\n[embedding.r]\nkind = \"openai-compatible\"\nbase_url = \"https://api.example.com/v1\"\nmodel = \"m\"\ndimensions = 4\n",
                "missing_min_similarity",
            ),
            (
                "version = 1\n[retrieval]\nembedding = \"r\"\n[embedding.r]\nkind = \"openai-compatible\"\nbase_url = \"https://api.example.com/v1\"\nmodel = \"m\"\ndimensions = 4\nmin_similarity = 0.0\n",
                "invalid_min_similarity",
            ),
            (
                "version = 1\n[retrieval]\nembedding = \"r\"\n[embedding.r]\nkind = \"openai-compatible\"\nbase_url = \"https://api.example.com/v1\"\nmodel = \"m\"\ndimensions = 4\nmin_similarity = 1.0\n",
                "invalid_min_similarity",
            ),
            (
                "version = 1\n[retrieval]\nembedding = \"r\"\n[embedding.r]\nkind = \"openai-compatible\"\nbase_url = \"https://api.example.com/v1\"\nmodel = \"m\"\ndimensions = 4\nmin_similarity = 0.5\nmax_tokens = 32\n",
                "invalid_max_tokens",
            ),
            (
                "version = 1\n[retrieval]\nembedding = \"r\"\n[embedding.r]\nkind = \"openai-compatible\"\nbase_url = \"https://api.example.com/v1\"\nmodel = \"m\"\ndimensions = 4\nmin_similarity = 0.5\napi_key = \"file:../bad\"\n",
                "invalid_api_key",
            ),
        ];

        for (text, expected_reason) in cases {
            assert_eq!(
                parse(text),
                EmbeddingChoice::Invalid {
                    reason: expected_reason
                },
                "unexpected result for:\n{text}"
            );
        }

        // Inline literal API key must be rejected.
        let inline_cfg = format!(
            "version = 1\n[retrieval]\nembedding = \"r\"\n[embedding.r]\nkind = \"openai-compatible\"\nbase_url = \"https://api.example.com/v1\"\nmodel = \"m\"\ndimensions = 4\nmin_similarity = 0.5\napi_key = \"{inline_secret}\"\n"
        );
        assert_eq!(
            parse(&inline_cfg),
            EmbeddingChoice::Invalid {
                reason: "invalid_api_key"
            }
        );
    }

    #[test]
    fn parse_reports_all_invalid_shapes() {
        let cases = [
            ("not = [valid toml", "invalid_toml"),
            ("version = 2\n", "unsupported_version"),
            ("version = \"1\"\n", "unsupported_version"),
            (
                "version = 1\nretrieval = \"bad\"\n",
                "invalid_retrieval_section",
            ),
            (
                "version = 1\n[retrieval]\nembedding = 42\n",
                "invalid_embedding_name",
            ),
            (
                "version = 1\n[retrieval]\nembedding = \"\"\n",
                "invalid_embedding_name",
            ),
            (
                "version = 1\n[retrieval]\nembedding = \"local\"\n",
                "missing_embedding_profile",
            ),
            (
                "version = 1\n[retrieval]\nembedding = \"local\"\n[embedding.other]\nkind = \"builtin\"\n",
                "missing_embedding_profile",
            ),
            (
                "version = 1\n[retrieval]\nembedding = \"local\"\n[embedding.local]\nmodel = \"multilingual-e5-small\"\n",
                "missing_kind",
            ),
            (
                "version = 1\n[retrieval]\nembedding = \"local\"\n[embedding.local]\nkind = \"custom-provider\"\nmodel = \"x\"\n",
                "unsupported_kind",
            ),
            (
                "version = 1\n[retrieval]\nembedding = \"local\"\n[embedding.local]\nkind = \"builtin\"\n",
                "missing_model",
            ),
            (
                "version = 1\n[retrieval]\nembedding = \"local\"\n[embedding.local]\nkind = \"builtin\"\nmodel = \"unknown-model\"\n",
                "unknown_model",
            ),
        ];

        for (text, expected_reason) in cases {
            assert_eq!(
                parse(text),
                EmbeddingChoice::Invalid {
                    reason: expected_reason
                },
                "unexpected parse result for:\n{text}"
            );
        }
    }

    #[test]
    fn with_builtin_with_profile_and_with_off_preserve_comments_and_unrelated_keys() {
        let e5 = catalog::find("multilingual-e5-small").unwrap();
        let qwen = catalog::find("qwen3-embedding-0.6b").unwrap();

        let initial = "\
# user header comment
version = 1

[custom]
flag = true # keep inline comment

[retrieval]
# retrieval note
top_k = 20

[embedding.my-api]
kind = \"openai-compatible\"
base_url = \"https://api.example.com/v1\"
model = \"remote-embed\"
dimensions = 512
min_similarity = 0.5
";

        let enabled = with_builtin(initial, e5).unwrap();
        assert_eq!(parse(&enabled), EmbeddingChoice::Builtin(e5));
        assert!(enabled.contains("# user header comment"));
        assert!(enabled.contains("# keep inline comment"));
        assert!(enabled.contains("# retrieval note"));
        assert!(enabled.contains("top_k = 20"));
        assert!(enabled.contains("[embedding.my-api]"));
        assert!(enabled.contains("base_url = \"https://api.example.com/v1\""));

        let switched_remote = with_profile(&enabled, "my-api").unwrap();
        assert!(matches!(
            parse(&switched_remote),
            EmbeddingChoice::OpenAiCompatible(c) if c.model == "remote-embed"
        ));
        assert!(switched_remote.contains("# user header comment"));
        assert_eq!(
            active_profile_name(&switched_remote).as_deref(),
            Some("my-api")
        );

        let switched = with_builtin(&switched_remote, qwen).unwrap();
        assert_eq!(parse(&switched), EmbeddingChoice::Builtin(qwen));
        assert!(switched.contains("# user header comment"));
        assert!(switched.contains("[embedding.my-api]"));

        let disabled = with_off(&switched).unwrap();
        assert_eq!(parse(&disabled), EmbeddingChoice::Off);
        assert!(disabled.contains("# user header comment"));
        assert!(disabled.contains("top_k = 20"));
        assert!(disabled.contains("[embedding.local]"));
        assert!(disabled.contains("[embedding.my-api]"));
    }

    #[test]
    fn with_builtin_from_empty_and_non_builtin_local_collision() {
        let e5 = catalog::find("multilingual-e5-small").unwrap();

        let fresh = with_builtin("", e5).unwrap();
        assert_eq!(parse(&fresh), EmbeddingChoice::Builtin(e5));
        assert!(fresh.contains("version = 1"));
        assert!(fresh.contains("[embedding.local]"));

        let collision = "\
version = 1
[embedding.local]
kind = \"openai-compatible\"
base_url = \"https://api.example.com/v1\"
";
        let updated = with_builtin(collision, e5).unwrap();
        assert_eq!(parse(&updated), EmbeddingChoice::Builtin(e5));
        assert!(updated.contains("base_url = \"https://api.example.com/v1\""));
        assert!(updated.contains("[embedding.builtin]"));

        assert_eq!(
            with_builtin("not = [toml", e5),
            Err(ConfigError::InvalidToml)
        );
        assert_eq!(
            with_builtin("version = 2\n", e5),
            Err(ConfigError::InvalidStructure {
                reason: "unsupported_version"
            })
        );
        assert_eq!(with_off("not = [toml"), Err(ConfigError::InvalidToml));
        assert_eq!(
            with_off("version = 2\n"),
            Err(ConfigError::InvalidStructure {
                reason: "unsupported_version"
            })
        );
    }

    #[test]
    fn with_builtin_and_with_off_reject_non_string_retrieval_embedding_table() {
        let e5 = catalog::find("multilingual-e5-small").unwrap();
        let subtable = "\
version = 1

[retrieval.embedding]
custom_flag = true
timeout_ms = 5000
";
        assert_eq!(
            with_builtin(subtable, e5),
            Err(ConfigError::InvalidStructure {
                reason: "invalid_embedding_name"
            })
        );
        assert_eq!(
            with_off(subtable),
            Err(ConfigError::InvalidStructure {
                reason: "invalid_embedding_name"
            })
        );
    }

    #[test]
    fn parse_rejects_secret_in_query_or_document_prefix() {
        let fabricated = ["sk-", "demo-key-", "Z9x8C7v6B5n4M3q2W1e0R9t8Y7u6"].concat();
        let bad_q = format!(
            "version = 1\n[retrieval]\nembedding = \"r\"\n[embedding.r]\nkind = \"openai-compatible\"\nbase_url = \"https://api.example.com/v1\"\nmodel = \"m\"\ndimensions = 8\nmin_similarity = 0.5\nquery_prefix = \"prefix {fabricated} \"\n"
        );
        assert_eq!(
            parse(&bad_q),
            EmbeddingChoice::Invalid {
                reason: "secret_in_prefix"
            }
        );

        let bad_d = format!(
            "version = 1\n[retrieval]\nembedding = \"r\"\n[embedding.r]\nkind = \"openai-compatible\"\nbase_url = \"https://api.example.com/v1\"\nmodel = \"m\"\ndimensions = 8\nmin_similarity = 0.5\ndocument_prefix = \"doc {fabricated} \"\n"
        );
        assert_eq!(
            parse(&bad_d),
            EmbeddingChoice::Invalid {
                reason: "secret_in_prefix"
            }
        );

        let ok = "version = 1\n[retrieval]\nembedding = \"r\"\n[embedding.r]\nkind = \"openai-compatible\"\nbase_url = \"https://api.example.com/v1\"\nmodel = \"m\"\ndimensions = 8\nmin_similarity = 0.5\nquery_prefix = \"query: \"\ndocument_prefix = \"passage: \"\n";
        assert!(matches!(parse(ok), EmbeddingChoice::OpenAiCompatible(_)));
    }
}
