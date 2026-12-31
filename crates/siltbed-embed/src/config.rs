//! Pure-text parsing and comment-preserving editing for `[retrieval]` and `[embedding.*]` in
//! `config.toml` (`docs/MODULES_AND_ACCESS.md` §4.5, §4.7, §5).

use std::fs;
use std::io;
use std::path::Path;

use thiserror::Error;
use toml_edit::{DocumentMut, Item, Table, TableLike, value};

use crate::catalog::{self, BuiltinModel};
use crate::secrets::{list_secret_entry_names, validate_secret_name};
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
    upsert_str_preserving_decor(retrieval, "embedding", profile_name);

    Ok(render_doc_preserving_line_endings(text, &doc))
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
    upsert_str_preserving_decor(retrieval, "embedding", profile_name.as_str());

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
    upsert_str_preserving_decor(profile, "kind", "builtin");
    upsert_str_preserving_decor(profile, "model", model.name);

    Ok(render_doc_preserving_line_endings(text, &doc))
}

/// Validate a profile name against `[A-Za-z0-9_-]{1,64}` (§17.2).
pub fn validate_profile_name(name: &str) -> bool {
    validate_secret_name(name)
}

/// Parameters for adding or updating an `openai-compatible` profile in `config.toml` (§17.2).
#[derive(Debug, Clone, PartialEq)]
pub struct UpsertOpenAiCompatibleInput<'a> {
    pub name: &'a str,
    pub base_url: &'a str,
    pub model: &'a str,
    pub dimensions: usize,
    pub min_similarity: f64,
    pub replace: bool,
    pub set_api_key: bool,
}

/// Validated in-memory result produced by [`upsert_openai_compatible`] before touching disk (§17.2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpsertOpenAiCompatibleResult {
    pub config_text: String,
    pub profile: OpenAiCompatibleConfig,
    /// Secret name under `<root>/secrets/` to write when `set_api_key` was requested.
    pub secret_name: Option<String>,
    /// `true` when the secret file must be created exclusively (`O_CREAT | O_EXCL`, never
    /// overwriting an existing file); `false` only for same-profile same-origin in-place updates.
    pub secret_create_new: bool,
    /// Previous secret name rotated away when replacing a profile on a new origin (§11.2).
    pub replaced_secret_name: Option<String>,
}

/// Add or update `[embedding.<name>]` (`kind = "openai-compatible"`) in `config.toml` without
/// modifying `[retrieval]`, comments, or unrelated sections (§17.2).
///
/// The complete updated TOML is produced in memory and validated with [`parse_profile`] before
/// returning. Callers should write any secret file and then atomically replace `config.toml`.
pub fn upsert_openai_compatible(
    text: &str,
    input: &UpsertOpenAiCompatibleInput<'_>,
) -> Result<UpsertOpenAiCompatibleResult, ConfigError> {
    upsert_openai_compatible_with_secrets_dir(text, input, None)
}

/// Like [`upsert_openai_compatible`], additionally checking `secrets_dir` on disk when allocating
/// a fresh secret filename after an origin change (§11.2).
#[allow(clippy::too_many_lines)]
pub fn upsert_openai_compatible_with_secrets_dir(
    text: &str,
    input: &UpsertOpenAiCompatibleInput<'_>,
    secrets_dir: Option<&Path>,
) -> Result<UpsertOpenAiCompatibleResult, ConfigError> {
    if !validate_profile_name(input.name) {
        return Err(ConfigError::InvalidStructure {
            reason: "invalid_profile_name",
        });
    }
    if catalog::find(input.name).is_some() {
        return Err(ConfigError::InvalidStructure {
            reason: "name_reserved",
        });
    }

    let mut doc = if text.trim().is_empty() {
        DocumentMut::new()
    } else {
        text.parse::<DocumentMut>()
            .map_err(|_| ConfigError::InvalidToml)?
    };

    validate_or_insert_version(&mut doc)?;

    if let Some(item) = doc.get("embedding")
        && !item.is_table_like()
    {
        return Err(ConfigError::InvalidStructure {
            reason: "invalid_embedding_section",
        });
    }

    let existing = check_upsert_existing_profile(&doc, input.name, input.replace)?;

    // Validate new base_url first so invalid/insecure URLs report their own errors before
    // checking whether an existing API key would be silently sent to a different origin (§17.2).
    let new_url = normalize_base_url(input.base_url)
        .map_err(|reason| ConfigError::InvalidStructure { reason })?;

    let old_origin = existing
        .base_url
        .as_deref()
        .and_then(|raw| normalize_base_url(raw).ok())
        .map(|n| (n.scheme, n.host, n.port));
    let new_origin = (new_url.scheme, new_url.host, new_url.port);
    let origin_changed = input.replace && old_origin.as_ref() != Some(&new_origin);

    if origin_changed && !input.set_api_key && existing.has_api_key {
        return Err(ConfigError::InvalidStructure {
            reason: "key_required",
        });
    }

    let (target_secret_name, secret_create_new, replaced_secret_name) = if input.set_api_key {
        let reuse_in_place = input.replace && !origin_changed;
        let resolved = resolve_upsert_secret_with_rotation(
            &doc,
            input.name,
            existing.api_key_name,
            reuse_in_place,
            Some(input.name),
            None,
            secrets_dir,
        )?;
        (
            Some(resolved.secret_name),
            resolved.create_new,
            resolved.replaced_secret_name,
        )
    } else {
        (None, false, None)
    };

    let dims_i64 = i64::try_from(input.dimensions).map_err(|_| ConfigError::InvalidStructure {
        reason: "invalid_dimensions",
    })?;
    if !input.min_similarity.is_finite() {
        return Err(ConfigError::InvalidStructure {
            reason: "invalid_min_similarity",
        });
    }

    if !doc.contains_key("embedding") {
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
    if !embeddings.contains_key(input.name) {
        embeddings.insert(input.name, Item::Table(Table::new()));
    }
    let profile = embeddings
        .get_mut(input.name)
        .and_then(Item::as_table_like_mut)
        .ok_or(ConfigError::InvalidStructure {
            reason: "invalid_embedding_profile",
        })?;
    upsert_str_preserving_decor(profile, "kind", "openai-compatible");
    upsert_str_preserving_decor(profile, "base_url", input.base_url);
    upsert_str_preserving_decor(profile, "model", input.model);
    upsert_int_preserving_decor(profile, "dimensions", dims_i64);
    upsert_float_preserving_decor(profile, "min_similarity", input.min_similarity);
    if let Some(ref secret_name) = target_secret_name {
        let key_ref = format!("file:{secret_name}");
        upsert_str_preserving_decor(profile, "api_key", &key_ref);
    }

    let config_text = render_doc_preserving_line_endings(text, &doc);
    match parse_profile(&config_text, input.name)? {
        Some(ConfiguredProfile::OpenAiCompatible(cfg)) => Ok(UpsertOpenAiCompatibleResult {
            config_text,
            profile: cfg,
            secret_name: target_secret_name,
            secret_create_new,
            replaced_secret_name,
        }),
        Some(ConfiguredProfile::Invalid { reason, .. }) => {
            Err(ConfigError::InvalidStructure { reason })
        }
        None | Some(ConfiguredProfile::Builtin { .. }) => Err(ConfigError::InvalidStructure {
            reason: "invalid_embedding_profile",
        }),
    }
}

pub fn upsert_str_preserving_decor(table: &mut dyn TableLike, key: &str, new_str: &str) {
    if let Some(item) = table.get_mut(key) {
        if let Some(existing) = item.as_value_mut() {
            if existing.as_str() == Some(new_str) {
                return;
            }
            let decor = existing.decor().clone();
            let mut updated = toml_edit::Value::from(new_str);
            *updated.decor_mut() = decor;
            *existing = updated;
            return;
        }
        *item = value(new_str);
        return;
    }
    table.insert(key, value(new_str));
}

fn upsert_int_preserving_decor(table: &mut dyn TableLike, key: &str, new_int: i64) {
    if let Some(item) = table.get_mut(key) {
        if let Some(existing) = item.as_value_mut() {
            if existing.as_integer() == Some(new_int) {
                return;
            }
            let decor = existing.decor().clone();
            let mut updated = toml_edit::Value::from(new_int);
            *updated.decor_mut() = decor;
            *existing = updated;
            return;
        }
        *item = value(new_int);
        return;
    }
    table.insert(key, value(new_int));
}

fn upsert_float_preserving_decor(table: &mut dyn TableLike, key: &str, new_float: f64) {
    if let Some(item) = table.get_mut(key) {
        if let Some(existing) = item.as_value_mut() {
            if existing
                .as_float()
                .is_some_and(|v| v.to_bits() == new_float.to_bits())
            {
                return;
            }
            let decor = existing.decor().clone();
            let mut updated = toml_edit::Value::from(new_float);
            *updated.decor_mut() = decor;
            *existing = updated;
            return;
        }
        *item = value(new_float);
        return;
    }
    table.insert(key, value(new_float));
}

pub fn upsert_bool_preserving_decor(table: &mut dyn TableLike, key: &str, new_bool: bool) {
    if let Some(item) = table.get_mut(key) {
        if let Some(existing) = item.as_value_mut() {
            if existing.as_bool() == Some(new_bool) {
                return;
            }
            let decor = existing.decor().clone();
            let mut updated = toml_edit::Value::from(new_bool);
            *updated.decor_mut() = decor;
            *existing = updated;
            return;
        }
        *item = value(new_bool);
        return;
    }
    table.insert(key, value(new_bool));
}

pub fn render_doc_preserving_line_endings(original: &str, doc: &DocumentMut) -> String {
    let mut raw_out = doc.to_string();
    let has_content = !original.trim().is_empty();
    let original_ends_with_newline = original.ends_with('\n');
    let is_crlf = original.contains("\r\n") && !original.replace("\r\n", "").contains('\n');

    if has_content {
        if !original_ends_with_newline {
            if raw_out.ends_with("\r\n") {
                raw_out.truncate(raw_out.len() - 2);
            } else if raw_out.ends_with('\n') {
                raw_out.pop();
            }
        } else if !raw_out.is_empty() && !raw_out.ends_with('\n') {
            raw_out.push('\n');
        }
    }

    if !is_crlf {
        return raw_out;
    }
    let mut out =
        String::with_capacity(raw_out.len() + raw_out.bytes().filter(|&b| b == b'\n').count());
    let mut prev_cr = false;
    for ch in raw_out.chars() {
        if ch == '\n' && !prev_cr {
            out.push('\r');
        }
        out.push(ch);
        prev_cr = ch == '\r';
    }
    out
}

struct ExistingUpsertProfile {
    api_key_name: Option<String>,
    has_api_key: bool,
    base_url: Option<String>,
}

fn check_upsert_existing_profile(
    doc: &DocumentMut,
    name: &str,
    replace: bool,
) -> Result<ExistingUpsertProfile, ConfigError> {
    let is_active = doc
        .get("retrieval")
        .and_then(Item::as_table_like)
        .and_then(|r| r.get("embedding"))
        .and_then(Item::as_str)
        == Some(name);

    if let Some(embeddings) = doc.get("embedding").and_then(Item::as_table_like)
        && let Some(existing_item) = embeddings.get(name)
    {
        if !replace {
            return Err(ConfigError::InvalidStructure {
                reason: "profile_exists",
            });
        }
        if is_active {
            return Err(ConfigError::InvalidStructure {
                reason: "profile_in_use",
            });
        }
        let existing_table =
            existing_item
                .as_table_like()
                .ok_or(ConfigError::InvalidStructure {
                    reason: "profile_not_remote",
                })?;
        if existing_table.get("kind").and_then(Item::as_str) != Some("openai-compatible") {
            return Err(ConfigError::InvalidStructure {
                reason: "profile_not_remote",
            });
        }
        let has_api_key = existing_table.get("api_key").is_some();
        let api_key_name = existing_table
            .get("api_key")
            .and_then(Item::as_str)
            .and_then(|raw| raw.strip_prefix("file:"))
            .filter(|secret| validate_secret_name(secret))
            .map(str::to_owned);
        let base_url = existing_table
            .get("base_url")
            .and_then(Item::as_str)
            .map(str::to_owned);
        return Ok(ExistingUpsertProfile {
            api_key_name,
            has_api_key,
            base_url,
        });
    }

    if is_active {
        return Err(ConfigError::InvalidStructure {
            reason: "profile_in_use",
        });
    }
    Ok(ExistingUpsertProfile {
        api_key_name: None,
        has_api_key: false,
        base_url: None,
    })
}

/// Return `true` if `file:<secret_name>` (ASCII case-insensitive) is referenced by any
/// `[embedding.<other>]` profile (other than `skip_embedding`) or any `[reflect.engines.<other>]`
/// engine (other than `skip_reflect_engine`) (`docs/REFLECT_PLAN.md` §11.2).
pub fn is_secret_referenced_in_doc(
    doc: &DocumentMut,
    secret_name: &str,
    skip_embedding: Option<&str>,
    skip_reflect_engine: Option<&str>,
) -> bool {
    let matches_secret = |table: &dyn TableLike| {
        table
            .get("api_key")
            .and_then(Item::as_str)
            .and_then(|raw| raw.strip_prefix("file:"))
            .is_some_and(|ref_name| ref_name.eq_ignore_ascii_case(secret_name))
    };
    if let Some(embeddings) = doc.get("embedding").and_then(Item::as_table_like) {
        for (other_name, other_val) in embeddings.iter() {
            if skip_embedding == Some(other_name) {
                continue;
            }
            if other_val.as_table_like().is_some_and(matches_secret) {
                return true;
            }
        }
    }
    if let Some(engines) = doc
        .get("reflect")
        .and_then(Item::as_table_like)
        .and_then(|r| r.get("engines"))
        .and_then(Item::as_table_like)
    {
        for (other_name, other_val) in engines.iter() {
            if skip_reflect_engine == Some(other_name) {
                continue;
            }
            if other_val.as_table_like().is_some_and(matches_secret) {
                return true;
            }
        }
    }
    false
}

/// Parse `config.toml` text and return `true` if any `[embedding.*]` or `[reflect.engines.*]`
/// entry references `file:<secret_name>` (ASCII case-insensitive).
pub fn is_secret_referenced_in_text(text: &str, secret_name: &str) -> Result<bool, ConfigError> {
    if text.trim().is_empty() {
        return Ok(false);
    }
    let doc = text
        .parse::<DocumentMut>()
        .map_err(|_| ConfigError::InvalidToml)?;
    Ok(is_secret_referenced_in_doc(&doc, secret_name, None, None))
}

/// Secret filename allocation decision shared by `[embedding.*]` and `[reflect.engines.*]`
/// (`docs/REFLECT_PLAN.md` §11.2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedUpsertSecret {
    pub secret_name: String,
    /// `true` when the secret must be created exclusively (`create_new`), `false` only when
    /// overwriting the same interface's existing key file on the same origin.
    pub create_new: bool,
    pub replaced_secret_name: Option<String>,
}

/// Resolve the target secret filename (and any previous secret filename rotated away) when
/// writing an API key for an `[embedding.*]` or `[reflect.engines.*]` entry (§11.2).
///
/// Unified single rule:
/// - ONLY replacing the same interface on the SAME origin (`reuse_in_place == true`) with an
///   existing valid `api_key` filename overwrites that filename in place (still rejecting with
///   `key_in_use` if any other config entry references it, ASCII case-insensitive).
/// - Creating a new interface, changing origin, or adding a key to a previously keyless interface
///   ALWAYS allocates a brand-new filename via `choose_fresh_secret_name` (unreferenced in `doc`
///   and absent on disk under `secrets_dir`, ASCII case-insensitive; disk check errors fail closed).
pub fn resolve_upsert_secret_with_rotation(
    doc: &DocumentMut,
    name: &str,
    existing_api_key_name: Option<String>,
    reuse_in_place: bool,
    skip_embedding: Option<&str>,
    skip_reflect_engine: Option<&str>,
    secrets_dir: Option<&Path>,
) -> Result<ResolvedUpsertSecret, ConfigError> {
    if reuse_in_place && let Some(existing_name) = existing_api_key_name {
        if is_secret_referenced_in_doc(doc, &existing_name, skip_embedding, skip_reflect_engine) {
            return Err(ConfigError::InvalidStructure {
                reason: "key_in_use",
            });
        }
        return Ok(ResolvedUpsertSecret {
            secret_name: existing_name,
            create_new: false,
            replaced_secret_name: None,
        });
    }

    let fresh = choose_fresh_secret_name(doc, name, existing_api_key_name.as_deref(), secrets_dir)?;
    Ok(ResolvedUpsertSecret {
        secret_name: fresh,
        create_new: true,
        replaced_secret_name: existing_api_key_name,
    })
}

fn choose_fresh_secret_name(
    doc: &DocumentMut,
    base: &str,
    old_secret_name: Option<&str>,
    secrets_dir: Option<&Path>,
) -> Result<String, ConfigError> {
    const MAX_SECRET_NAME_LEN: usize = 64;

    let disk_entries = match secrets_dir {
        Some(dir) => list_secret_entry_names(dir)
            .map_err(|err| ConfigError::InvalidStructure { reason: err.code() })?,
        None => Vec::new(),
    };

    let is_available = |candidate: &str| -> Result<bool, ConfigError> {
        if !validate_secret_name(candidate) {
            return Ok(false);
        }
        if old_secret_name.is_some_and(|old| old.eq_ignore_ascii_case(candidate)) {
            return Ok(false);
        }
        if is_secret_referenced_in_doc(doc, candidate, None, None) {
            return Ok(false);
        }
        if disk_entries
            .iter()
            .any(|entry| entry.eq_ignore_ascii_case(candidate))
        {
            return Ok(false);
        }
        if let Some(dir) = secrets_dir {
            match fs::symlink_metadata(dir.join(candidate)) {
                Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                Ok(_) => return Ok(false),
                Err(_) => {
                    return Err(ConfigError::InvalidStructure {
                        reason: "secret_io_error",
                    });
                }
            }
        }
        Ok(true)
    };

    if is_available(base)? {
        return Ok(base.to_owned());
    }
    for n in 2..=9_999usize {
        let suffix = format!("-{n}");
        let max_prefix = MAX_SECRET_NAME_LEN.saturating_sub(suffix.len());
        let prefix = &base[..base.len().min(max_prefix)];
        let candidate = format!("{prefix}{suffix}");
        if is_available(&candidate)? {
            return Ok(candidate);
        }
    }
    Err(ConfigError::InvalidStructure {
        reason: "key_in_use",
    })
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

    Ok(render_doc_preserving_line_endings(text, &doc))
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

/// Validated, normalized `base_url` shared across OpenAI-compatible HTTP clients.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NormalizedBaseUrl {
    pub base_url: String,
    pub scheme: &'static str,
    pub host: String,
    pub port: u16,
    pub is_loopback_http: bool,
}

/// Validate and normalize `base_url` (§4.7):
/// - Allows `https://`, or `http://` strictly to `127.0.0.1`, `[::1]`, or `localhost`.
/// - Rejects userinfo (`@`), query (`?`), fragment (`#`), whitespace, and control chars.
/// - Lowercases scheme and host, trims trailing `/`.
pub fn normalize_base_url(raw: &str) -> Result<NormalizedBaseUrl, &'static str> {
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
    let (scheme, is_http, default_port) = if scheme_raw.eq_ignore_ascii_case("https") {
        ("https", false, 443u16)
    } else if scheme_raw.eq_ignore_ascii_case("http") {
        ("http", true, 80u16)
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

    let (host_lower, explicit_port) = parse_authority(authority)?;
    if is_http && !is_loopback_host(&host_lower) {
        return Err("insecure_base_url");
    }

    let port_part = explicit_port.map(|p| format!(":{p}")).unwrap_or_default();
    let trimmed_path = path_raw.trim_end_matches('/');
    let base_url = format!("{scheme}://{host_lower}{port_part}{trimmed_path}");

    Ok(NormalizedBaseUrl {
        base_url,
        scheme,
        host: host_lower,
        port: explicit_port.unwrap_or(default_port),
        is_loopback_http: is_http,
    })
}

fn parse_authority(authority: &str) -> Result<(String, Option<u16>), &'static str> {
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
        let port = parse_optional_port(tail)?;
        return Ok((format!("[{}]", ipv6_inner.to_ascii_lowercase()), port));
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
    let port = match port_tail {
        None => None,
        Some(p) => parse_optional_port(&format!(":{p}"))?,
    };
    Ok((host_raw.to_ascii_lowercase(), port))
}

fn parse_optional_port(tail: &str) -> Result<Option<u16>, &'static str> {
    if tail.is_empty() {
        return Ok(None);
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
    Ok(Some(port))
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

    #[test]
    #[allow(clippy::too_many_lines)]
    fn upsert_openai_compatible_creates_replaces_and_preserves_comments_and_keys() {
        let initial = "\
# header comment
version = 1

[custom]
keep = \"yes\"

[retrieval]
# untouched retrieval
embedding = \"local\"

[embedding.local]
kind = \"builtin\"
model = \"multilingual-e5-small\"
";
        let added = upsert_openai_compatible(
            initial,
            &UpsertOpenAiCompatibleInput {
                name: "online",
                base_url: "HTTPS://API.Example.COM/v1/",
                model: "text-embedding-3-small",
                dimensions: 1536,
                min_similarity: 0.55,
                replace: false,
                set_api_key: true,
            },
        )
        .unwrap();

        assert_eq!(added.secret_name.as_deref(), Some("online"));
        assert_eq!(added.profile.base_url, "https://api.example.com/v1");
        assert_eq!(added.profile.host, "api.example.com");
        assert_eq!(added.profile.api_key_name.as_deref(), Some("online"));
        assert!(added.config_text.contains("# header comment"));
        assert!(added.config_text.contains("keep = \"yes\""));
        assert!(added.config_text.contains("# untouched retrieval"));
        assert_eq!(
            active_profile_name(&added.config_text).as_deref(),
            Some("local")
        );

        // Adding custom extra keys and comments inside [embedding.online], then replacing without
        // `--key-stdin` must preserve them and keep the existing api_key reference.
        let with_extras = format!(
            "{}# profile note\nmax_tokens = 4096\nquery_prefix = \"q: \"\ndocument_prefix = \"d: \"\nsend_dimensions = true\n",
            added.config_text
        );
        let replaced = upsert_openai_compatible(
            &with_extras,
            &UpsertOpenAiCompatibleInput {
                name: "online",
                base_url: "https://api.example.com/v2",
                model: "text-embedding-3-large",
                dimensions: 3072,
                min_similarity: 0.6,
                replace: true,
                set_api_key: false,
            },
        )
        .unwrap();

        assert_eq!(replaced.secret_name, None);
        assert_eq!(replaced.profile.base_url, "https://api.example.com/v2");
        assert_eq!(replaced.profile.model, "text-embedding-3-large");
        assert_eq!(replaced.profile.dimensions, 3072);
        assert_eq!(replaced.profile.max_tokens, 4096);
        assert_eq!(replaced.profile.query_prefix, "q: ");
        assert_eq!(replaced.profile.document_prefix, "d: ");
        assert!(replaced.profile.send_dimensions);
        assert_eq!(replaced.profile.api_key_name.as_deref(), Some("online"));
        assert!(replaced.config_text.contains("# profile note"));

        // Replacing on the SAME origin with `--key-stdin` reuses an existing custom secret name
        // in place (`replaced_secret_name == None`, §11.2).
        let custom_key_cfg = replaced.config_text.replace(
            "api_key = \"file:online\"",
            "api_key = \"file:custom_secret\"",
        );
        let replaced_same_origin = upsert_openai_compatible(
            &custom_key_cfg,
            &UpsertOpenAiCompatibleInput {
                name: "online",
                base_url: "https://api.example.com/v3",
                model: "text-embedding-3-large",
                dimensions: 3072,
                min_similarity: 0.6,
                replace: true,
                set_api_key: true,
            },
        )
        .unwrap();
        assert_eq!(
            replaced_same_origin.secret_name.as_deref(),
            Some("custom_secret")
        );
        assert_eq!(replaced_same_origin.replaced_secret_name, None);
        assert_eq!(
            replaced_same_origin.profile.api_key_name.as_deref(),
            Some("custom_secret")
        );

        // Replacing on a DIFFERENT origin with `--key-stdin` allocates a fresh secret filename
        // and reports `replaced_secret_name` so the live file is never overwritten in place (§11.2).
        let replaced_new_origin = upsert_openai_compatible(
            &custom_key_cfg,
            &UpsertOpenAiCompatibleInput {
                name: "online",
                base_url: "https://api2.example.com/v1",
                model: "text-embedding-3-large",
                dimensions: 3072,
                min_similarity: 0.6,
                replace: true,
                set_api_key: true,
            },
        )
        .unwrap();
        assert_ne!(
            replaced_new_origin.secret_name.as_deref(),
            Some("custom_secret")
        );
        assert_eq!(replaced_new_origin.secret_name.as_deref(), Some("online"));
        assert_eq!(
            replaced_new_origin.replaced_secret_name.as_deref(),
            Some("custom_secret")
        );
        assert_eq!(
            replaced_new_origin.profile.api_key_name.as_deref(),
            Some("online")
        );
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn upsert_openai_compatible_rejects_reserved_exists_in_use_not_remote_key_in_use_and_bad_fields()
     {
        let base_input = UpsertOpenAiCompatibleInput {
            name: "online",
            base_url: "https://api.example.com/v1",
            model: "m",
            dimensions: 512,
            min_similarity: 0.5,
            replace: false,
            set_api_key: false,
        };

        // Invalid name / reserved builtin model name.
        assert_eq!(
            upsert_openai_compatible(
                "",
                &UpsertOpenAiCompatibleInput {
                    name: "bad name!",
                    ..base_input
                }
            ),
            Err(ConfigError::InvalidStructure {
                reason: "invalid_profile_name"
            })
        );
        assert_eq!(
            upsert_openai_compatible(
                "",
                &UpsertOpenAiCompatibleInput {
                    name: "multilingual-e5-small",
                    ..base_input
                }
            ),
            Err(ConfigError::InvalidStructure {
                reason: "name_reserved"
            })
        );

        let existing = "\
version = 1

[retrieval]
embedding = \"active_remote\"

[embedding.local]
kind = \"builtin\"
model = \"multilingual-e5-small\"

[embedding.active_remote]
kind = \"openai-compatible\"
base_url = \"https://api.example.com/v1\"
model = \"m1\"
dimensions = 512
min_similarity = 0.5
api_key = \"file:shared_key\"

[embedding.idle_remote]
kind = \"openai-compatible\"
base_url = \"https://api.example.com/v1\"
model = \"m2\"
dimensions = 512
min_similarity = 0.5
api_key = \"file:shared_key\"
";

        // Exists without --replace.
        assert_eq!(
            upsert_openai_compatible(
                existing,
                &UpsertOpenAiCompatibleInput {
                    name: "idle_remote",
                    ..base_input
                }
            ),
            Err(ConfigError::InvalidStructure {
                reason: "profile_exists"
            })
        );
        // Active profile cannot be replaced.
        assert_eq!(
            upsert_openai_compatible(
                existing,
                &UpsertOpenAiCompatibleInput {
                    name: "active_remote",
                    replace: true,
                    ..base_input
                }
            ),
            Err(ConfigError::InvalidStructure {
                reason: "profile_in_use"
            })
        );
        // Builtin profile cannot be replaced.
        assert_eq!(
            upsert_openai_compatible(
                existing,
                &UpsertOpenAiCompatibleInput {
                    name: "local",
                    replace: true,
                    ..base_input
                }
            ),
            Err(ConfigError::InvalidStructure {
                reason: "profile_not_remote"
            })
        );
        // Shared secret referenced by another profile cannot be overwritten.
        assert_eq!(
            upsert_openai_compatible(
                existing,
                &UpsertOpenAiCompatibleInput {
                    name: "idle_remote",
                    replace: true,
                    set_api_key: true,
                    ..base_input
                }
            ),
            Err(ConfigError::InvalidStructure {
                reason: "key_in_use"
            })
        );
        // New profile whose name matches an existing secret allocates a fresh secret filename
        // instead of overwriting the shared secret (§11.2).
        let fresh_for_new = upsert_openai_compatible(
            existing,
            &UpsertOpenAiCompatibleInput {
                name: "shared_key",
                replace: false,
                set_api_key: true,
                ..base_input
            },
        )
        .unwrap();
        assert_eq!(fresh_for_new.secret_name.as_deref(), Some("shared_key-2"));
        assert!(fresh_for_new.secret_create_new);
        // Invalid URL / dimensions / min_similarity validated through parse_profile.
        assert_eq!(
            upsert_openai_compatible(
                "",
                &UpsertOpenAiCompatibleInput {
                    base_url: "http://api.example.com/v1",
                    ..base_input
                }
            ),
            Err(ConfigError::InvalidStructure {
                reason: "insecure_base_url"
            })
        );
        assert_eq!(
            upsert_openai_compatible(
                "",
                &UpsertOpenAiCompatibleInput {
                    dimensions: 0,
                    ..base_input
                }
            ),
            Err(ConfigError::InvalidStructure {
                reason: "invalid_dimensions"
            })
        );
        assert_eq!(
            upsert_openai_compatible(
                "",
                &UpsertOpenAiCompatibleInput {
                    min_similarity: 1.0,
                    ..base_input
                }
            ),
            Err(ConfigError::InvalidStructure {
                reason: "invalid_min_similarity"
            })
        );
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn upsert_replace_without_key_rejects_origin_change_and_allows_path_change() {
        let with_key = r#"version = 1

[embedding.online]
kind = "openai-compatible"
base_url = "https://api.example.com:8443/v1"
model = "embed-v1"
dimensions = 1536
min_similarity = 0.55
api_key = "file:online"
"#;
        let base_replace = UpsertOpenAiCompatibleInput {
            name: "online",
            base_url: "https://api.example.com:8443/v1",
            model: "embed-v1",
            dimensions: 1536,
            min_similarity: 0.55,
            replace: true,
            set_api_key: false,
        };

        // Host change without --key-stdin -> key_required.
        assert_eq!(
            upsert_openai_compatible(
                with_key,
                &UpsertOpenAiCompatibleInput {
                    base_url: "https://evil.example.com:8443/v1",
                    ..base_replace
                }
            ),
            Err(ConfigError::InvalidStructure {
                reason: "key_required"
            })
        );
        // Port change without --key-stdin -> key_required.
        assert_eq!(
            upsert_openai_compatible(
                with_key,
                &UpsertOpenAiCompatibleInput {
                    base_url: "https://api.example.com:9443/v1",
                    ..base_replace
                }
            ),
            Err(ConfigError::InvalidStructure {
                reason: "key_required"
            })
        );
        // Scheme change without --key-stdin -> key_required.
        let loopback_http = with_key.replace(
            "https://api.example.com:8443/v1",
            "http://127.0.0.1:8080/v1",
        );
        assert_eq!(
            upsert_openai_compatible(
                &loopback_http,
                &UpsertOpenAiCompatibleInput {
                    base_url: "https://127.0.0.1:8080/v1",
                    ..base_replace
                }
            ),
            Err(ConfigError::InvalidStructure {
                reason: "key_required"
            })
        );
        // Unparseable prior base_url with api_key -> treated as different -> key_required.
        let broken_url = with_key.replace("https://api.example.com:8443/v1", "not-a-valid-url");
        assert_eq!(
            upsert_openai_compatible(&broken_url, &base_replace),
            Err(ConfigError::InvalidStructure {
                reason: "key_required"
            })
        );

        // Only changing path/model/dimensions/min_similarity preserves key without --key-stdin.
        let same_origin = upsert_openai_compatible(
            with_key,
            &UpsertOpenAiCompatibleInput {
                base_url: "https://API.EXAMPLE.COM:8443/v2/embed",
                model: "embed-v2",
                dimensions: 1024,
                min_similarity: 0.6,
                ..base_replace
            },
        )
        .expect("same origin path/model change must succeed without key");
        assert_eq!(same_origin.profile.api_key_name.as_deref(), Some("online"));

        // Explicit default port (:443 on https) matches omitted port.
        let default_port = with_key.replace(
            "https://api.example.com:8443/v1",
            "https://api.example.com/v1",
        );
        assert!(
            upsert_openai_compatible(
                &default_port,
                &UpsertOpenAiCompatibleInput {
                    base_url: "https://api.example.com:443/v2",
                    ..base_replace
                }
            )
            .is_ok()
        );

        // Changing host WITH set_api_key = true succeeds.
        assert!(
            upsert_openai_compatible(
                with_key,
                &UpsertOpenAiCompatibleInput {
                    base_url: "https://new-host.example.com/v1",
                    set_api_key: true,
                    ..base_replace
                }
            )
            .is_ok()
        );

        // Profile WITHOUT api_key can change host without set_api_key.
        let no_key = with_key.replace("api_key = \"file:online\"\n", "");
        assert!(
            upsert_openai_compatible(
                &no_key,
                &UpsertOpenAiCompatibleInput {
                    base_url: "https://another.example.com/v1",
                    ..base_replace
                }
            )
            .is_ok()
        );
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn upsert_replace_preserves_comments_and_unchanged_lines_across_table_inline_dotted_and_crlf() {
        // 1. Regular table: comments above and at end of changed & unchanged keys, plus exact
        // byte-for-byte preservation of unchanged lines (single quotes, float formatting).
        let regular = "\
version = 1

[embedding.online]
# keep kind note
kind = 'openai-compatible' # inline kind note
# keep url note
base_url = 'https://example.com/v1' # keep url inline
# keep rationale
model = \"old\" # keep model note
# keep dims note
dimensions = 1_536 # dims inline
min_similarity = 0.50 # sim inline
";
        let updated = upsert_openai_compatible(
            regular,
            &UpsertOpenAiCompatibleInput {
                name: "online",
                base_url: "https://example.com/v1",
                model: "new",
                dimensions: 1536,
                min_similarity: 0.5,
                replace: true,
                set_api_key: false,
            },
        )
        .unwrap()
        .config_text;
        assert!(updated.contains("# keep kind note"), "{updated}");
        assert!(
            updated.contains("kind = 'openai-compatible' # inline kind note"),
            "unchanged line must be untouched byte-for-byte:\n{updated}"
        );
        assert!(
            updated.contains("base_url = 'https://example.com/v1' # keep url inline"),
            "unchanged url line must be untouched byte-for-byte:\n{updated}"
        );
        assert!(updated.contains("# keep rationale"), "{updated}");
        assert!(
            updated.contains("model = \"new\" # keep model note"),
            "changed key must preserve surrounding comments:\n{updated}"
        );
        assert!(
            updated.contains("dimensions = 1_536 # dims inline"),
            "unchanged integer line must be untouched byte-for-byte:\n{updated}"
        );
        assert!(
            updated.contains("min_similarity = 0.50 # sim inline"),
            "unchanged float line must be untouched byte-for-byte:\n{updated}"
        );

        // 2. Inline table: preserves surrounding comments & unchanged fields.
        let inline_cfg = "\
version = 1
[embedding]
# inline profile comment
online = { kind = \"openai-compatible\", base_url = \"https://example.com/v1\", model = \"old\", dimensions = 1536, min_similarity = 0.50 } # tail
";
        let updated_inline = upsert_openai_compatible(
            inline_cfg,
            &UpsertOpenAiCompatibleInput {
                name: "online",
                base_url: "https://example.com/v1",
                model: "new",
                dimensions: 1536,
                min_similarity: 0.5,
                replace: true,
                set_api_key: false,
            },
        )
        .unwrap()
        .config_text;
        assert!(
            updated_inline.contains("# inline profile comment"),
            "{updated_inline}"
        );
        assert!(updated_inline.contains("# tail"), "{updated_inline}");
        assert!(
            updated_inline.contains("model = \"new\""),
            "{updated_inline}"
        );
        assert!(
            updated_inline.contains("min_similarity = 0.50"),
            "unchanged float in inline table preserved:\n{updated_inline}"
        );

        // 3. Dotted keys: preserves above & trailing comments and unchanged lines.
        let dotted_cfg = "\
version = 1
embedding.online.kind = \"openai-compatible\" # k
embedding.online.base_url = \"https://example.com/v1\" # u
# dotted model rationale
embedding.online.model = \"old\" # dotted model note
embedding.online.dimensions = 1536 # d
embedding.online.min_similarity = 0.50 # s
";
        let updated_dotted = upsert_openai_compatible(
            dotted_cfg,
            &UpsertOpenAiCompatibleInput {
                name: "online",
                base_url: "https://example.com/v1",
                model: "new",
                dimensions: 1536,
                min_similarity: 0.5,
                replace: true,
                set_api_key: false,
            },
        )
        .unwrap()
        .config_text;
        assert!(
            updated_dotted.contains("# dotted model rationale"),
            "{updated_dotted}"
        );
        assert!(
            updated_dotted.contains("embedding.online.model = \"new\" # dotted model note"),
            "{updated_dotted}"
        );
        assert!(
            updated_dotted.contains("embedding.online.min_similarity = 0.50 # s"),
            "{updated_dotted}"
        );

        // 4. CRLF line endings preserved on both unchanged and changed lines.
        let crlf_cfg = "version = 1\r\n\r\n[embedding.online]\r\nkind = \"openai-compatible\"\r\nbase_url = \"https://example.com/v1\"\r\n# crlf comment\r\nmodel = \"old\" # crlf tail\r\ndimensions = 1536\r\nmin_similarity = 0.50\r\n";
        let updated_crlf = upsert_openai_compatible(
            crlf_cfg,
            &UpsertOpenAiCompatibleInput {
                name: "online",
                base_url: "https://example.com/v1",
                model: "new",
                dimensions: 1536,
                min_similarity: 0.5,
                replace: true,
                set_api_key: false,
            },
        )
        .unwrap()
        .config_text;
        assert!(
            updated_crlf.contains("# crlf comment\r\nmodel = \"new\" # crlf tail\r\n"),
            "CRLF and comments must be preserved:\n{updated_crlf:?}"
        );
        assert!(
            updated_crlf.contains("min_similarity = 0.50\r\n"),
            "CRLF unchanged line must stay untouched:\n{updated_crlf:?}"
        );
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn trailing_newline_presence_and_absence_preserved_for_add_replace_use_and_off_across_lf_and_crlf()
     {
        let e5 = catalog::find("multilingual-e5-small").unwrap();

        // 1. LF without trailing newline: `add --replace` must NOT append a newline.
        let lf_no_nl = "version = 1\n[embedding.online]\nkind = \"openai-compatible\"\nbase_url = \"https://example.com/v1\"\n# keep rationale\nmodel = \"old\" # keep model note\ndimensions = 1536\nmin_similarity = 0.5";
        let lf_replaced = upsert_openai_compatible(
            lf_no_nl,
            &UpsertOpenAiCompatibleInput {
                name: "online",
                base_url: "https://example.com/v1",
                model: "new",
                dimensions: 1536,
                min_similarity: 0.5,
                replace: true,
                set_api_key: false,
            },
        )
        .unwrap()
        .config_text;
        assert_eq!(
            lf_replaced,
            lf_no_nl.replace("\"old\"", "\"new\""),
            "LF without trailing newline must stay byte-for-byte identical except changed value"
        );

        // 2. CRLF without trailing newline: `add --replace` must preserve CRLF AND no trailing newline.
        let crlf_no_nl = lf_no_nl.replace('\n', "\r\n");
        let crlf_replaced = upsert_openai_compatible(
            &crlf_no_nl,
            &UpsertOpenAiCompatibleInput {
                name: "online",
                base_url: "https://example.com/v1",
                model: "new",
                dimensions: 1536,
                min_similarity: 0.5,
                replace: true,
                set_api_key: false,
            },
        )
        .unwrap()
        .config_text;
        assert_eq!(
            crlf_replaced,
            crlf_no_nl.replace("\"old\"", "\"new\""),
            "CRLF without trailing newline must stay byte-for-byte identical except changed value"
        );

        // 3. LF & CRLF WITH trailing newline: `add --replace` keeps trailing newline.
        let lf_with_nl = format!("{lf_no_nl}\n");
        let lf_with_nl_replaced = upsert_openai_compatible(
            &lf_with_nl,
            &UpsertOpenAiCompatibleInput {
                name: "online",
                base_url: "https://example.com/v1",
                model: "new",
                dimensions: 1536,
                min_similarity: 0.5,
                replace: true,
                set_api_key: false,
            },
        )
        .unwrap()
        .config_text;
        assert_eq!(
            lf_with_nl_replaced,
            lf_with_nl.replace("\"old\"", "\"new\"")
        );

        let crlf_with_nl = format!("{crlf_no_nl}\r\n");
        let crlf_with_nl_replaced = upsert_openai_compatible(
            &crlf_with_nl,
            &UpsertOpenAiCompatibleInput {
                name: "online",
                base_url: "https://example.com/v1",
                model: "new",
                dimensions: 1536,
                min_similarity: 0.5,
                replace: true,
                set_api_key: false,
            },
        )
        .unwrap()
        .config_text;
        assert_eq!(
            crlf_with_nl_replaced,
            crlf_with_nl.replace("\"old\"", "\"new\"")
        );

        // 4. `with_profile`, `with_builtin`, `with_off` preserve trailing newline absence & CRLF!
        let use_lf_no_nl = "version = 1\n\n[retrieval]\nembedding = \"online\" # active\n\n[embedding.online]\nkind = \"openai-compatible\"\nbase_url = \"https://example.com/v1\"\nmodel = \"m1\"\ndimensions = 512\nmin_similarity = 0.5\n\n[embedding.other]\nkind = \"openai-compatible\"\nbase_url = \"https://other.example.com/v1\"\nmodel = \"m2\"\ndimensions = 512\nmin_similarity = 0.5";
        let used_lf = with_profile(use_lf_no_nl, "other").unwrap();
        assert!(
            !used_lf.ends_with('\n'),
            "with_profile added trailing LF: {used_lf:?}"
        );
        assert!(
            used_lf.contains("embedding = \"other\" # active"),
            "{used_lf}"
        );

        let off_lf = with_off(&used_lf).unwrap();
        assert!(
            !off_lf.ends_with('\n'),
            "with_off added trailing LF: {off_lf:?}"
        );

        let use_crlf_no_nl = use_lf_no_nl.replace('\n', "\r\n");
        let used_crlf = with_profile(&use_crlf_no_nl, "other").unwrap();
        assert!(
            !used_crlf.ends_with('\n'),
            "with_profile added trailing CRLF: {used_crlf:?}"
        );
        assert!(
            !used_crlf.replace("\r\n", "").contains('\n'),
            "with_profile must preserve CRLF: {used_crlf:?}"
        );

        let off_crlf = with_off(&used_crlf).unwrap();
        assert!(
            !off_crlf.ends_with('\n'),
            "with_off added trailing CRLF: {off_crlf:?}"
        );
        assert!(
            !off_crlf.replace("\r\n", "").contains('\n'),
            "with_off must preserve CRLF: {off_crlf:?}"
        );

        let builtin_crlf_no_nl = "version = 1\r\n\r\n[retrieval]\r\n\r\n[embedding.local]\r\nkind = \"builtin\"\r\nmodel = \"qwen3-embedding-0.6b\"";
        let builtin_updated = with_builtin(builtin_crlf_no_nl, e5).unwrap();
        assert!(
            !builtin_updated.ends_with('\n'),
            "with_builtin added trailing newline: {builtin_updated:?}"
        );
        assert!(
            !builtin_updated.replace("\r\n", "").contains('\n'),
            "with_builtin must preserve CRLF: {builtin_updated:?}"
        );

        let builtin_crlf_with_nl = format!("{builtin_crlf_no_nl}\r\n");
        let builtin_updated_nl = with_builtin(&builtin_crlf_with_nl, e5).unwrap();
        assert!(
            builtin_updated_nl.ends_with("\r\n"),
            "with_builtin must preserve trailing CRLF: {builtin_updated_nl:?}"
        );
    }

    #[test]
    fn embed_config_edits_do_not_disturb_reflect_sections_or_comments() {
        let initial = "\
# global comment
version = 1

[retrieval]
embedding = \"online\" # active embed

[embedding.online]
kind = \"openai-compatible\"
base_url = \"https://embed.example.com/v1\"
model = \"embed-v1\"
dimensions = 512
min_similarity = 0.5

# reflect section must stay untouched
[reflect]
claude_code = \"claude\" # keep source comment
codex = \"my-api\"

[reflect.engines.claude]
kind = \"claude-code\"
program = \"/opt/homebrew/bin/claude\"
model = \"sonnet\" # keep model comment

[reflect.engines.my-api]
kind = \"openai-compatible\"
base_url = \"https://api.example.com/v1\"
model = \"gpt-5\"
api_key = \"file:my-api\"
json_schema = true
";

        let reflect_block = "\
# reflect section must stay untouched
[reflect]
claude_code = \"claude\" # keep source comment
codex = \"my-api\"

[reflect.engines.claude]
kind = \"claude-code\"
program = \"/opt/homebrew/bin/claude\"
model = \"sonnet\" # keep model comment

[reflect.engines.my-api]
kind = \"openai-compatible\"
base_url = \"https://api.example.com/v1\"
model = \"gpt-5\"
api_key = \"file:my-api\"
json_schema = true";

        // 1. parse() ignores [reflect]
        assert!(matches!(
            parse(initial),
            EmbeddingChoice::OpenAiCompatible(c) if c.profile_name == "online"
        ));

        // 2. with_off preserves [reflect] verbatim
        let off = with_off(initial).unwrap();
        assert!(
            off.contains(reflect_block),
            "with_off broke [reflect]:\n{off}"
        );

        // 3. with_builtin preserves [reflect] verbatim
        let e5 = catalog::find("multilingual-e5-small").unwrap();
        let builtin = with_builtin(&off, e5).unwrap();
        assert!(
            builtin.contains(reflect_block),
            "with_builtin broke [reflect]:\n{builtin}"
        );

        // 4. upsert_openai_compatible preserves [reflect] verbatim
        let upserted = upsert_openai_compatible(
            &builtin,
            &UpsertOpenAiCompatibleInput {
                name: "online2",
                base_url: "https://embed2.example.com/v1",
                model: "embed-v2",
                dimensions: 1024,
                min_similarity: 0.6,
                replace: false,
                set_api_key: false,
            },
        )
        .unwrap()
        .config_text;
        assert!(
            upserted.contains(reflect_block),
            "upsert_openai_compatible broke [reflect]:\n{upserted}"
        );

        // 5. with_profile preserves [reflect] verbatim
        let switched = with_profile(&upserted, "online2").unwrap();
        assert!(
            switched.contains(reflect_block),
            "with_profile broke [reflect]:\n{switched}"
        );
    }

    #[test]
    fn upsert_openai_compatible_rejects_secret_referenced_by_reflect_engine() {
        // 1. Adding a NEW embedding profile with the same name as a reflect secret allocates a
        //    fresh secret filename instead of overwriting the reflect secret (§11.2).
        let initial = "\
version = 1

[reflect.engines.shared]
kind = \"openai-compatible\"
base_url = \"https://reflect.example.com/v1\"
model = \"gpt-5\"
api_key = \"file:shared-secret\"
";
        let added = upsert_openai_compatible(
            initial,
            &UpsertOpenAiCompatibleInput {
                name: "shared-secret",
                base_url: "https://embed.example.com/v1",
                model: "embed-v1",
                dimensions: 512,
                min_similarity: 0.5,
                replace: false,
                set_api_key: true,
            },
        )
        .unwrap();
        assert_eq!(added.secret_name.as_deref(), Some("shared-secret-2"));
        assert!(added.secret_create_new);

        // 2. Replacing an existing embedding profile on the SAME origin whose secret is also
        //    referenced by `[reflect.engines.*]` MUST still fail with `key_in_use`.
        let shared_same_origin = format!(
            "{initial}\n[embedding.shared_embed]\nkind = \"openai-compatible\"\nbase_url = \"https://embed.example.com/v1\"\nmodel = \"embed-v1\"\ndimensions = 512\nmin_similarity = 0.5\napi_key = \"file:SHARED-SECRET\"\n"
        );
        let err = upsert_openai_compatible(
            &shared_same_origin,
            &UpsertOpenAiCompatibleInput {
                name: "shared_embed",
                base_url: "https://embed.example.com/v2",
                model: "embed-v2",
                dimensions: 512,
                min_similarity: 0.5,
                replace: true,
                set_api_key: true,
            },
        )
        .unwrap_err();
        assert_eq!(
            err,
            ConfigError::InvalidStructure {
                reason: "key_in_use"
            }
        );
    }

    #[test]
    fn upsert_openai_compatible_origin_rotation_and_ascii_case_insensitive_checks() {
        // 1. Adding a new profile when `[reflect.engines.*]` uses `file:ONLINE` skips `online`
        //    (ASCII case-insensitive) and allocates a fresh filename `online-2` (§11.2).
        let with_reflect_upper = r#"version = 1
[reflect.engines.api]
kind = "openai-compatible"
base_url = "https://chat.example/v1"
model = "gpt-5"
api_key = "file:ONLINE"
"#;
        let fresh_new = upsert_openai_compatible(
            with_reflect_upper,
            &UpsertOpenAiCompatibleInput {
                name: "online",
                base_url: "https://embed.example/v1",
                model: "embed-v1",
                dimensions: 256,
                min_similarity: 0.5,
                replace: false,
                set_api_key: true,
            },
        )
        .unwrap();
        assert_eq!(fresh_new.secret_name.as_deref(), Some("online-2"));
        assert!(fresh_new.secret_create_new);

        // 2. Profile re-saving its own uppercase key on the SAME origin still overwrites in place.
        let own_upper = r#"version = 1
[embedding.online]
kind = "openai-compatible"
base_url = "https://old.example/v1"
model = "embed-v1"
dimensions = 256
min_similarity = 0.5
api_key = "file:ONLINE"
"#;
        let same_origin = upsert_openai_compatible(
            own_upper,
            &UpsertOpenAiCompatibleInput {
                name: "online",
                base_url: "https://old.example/v2",
                model: "embed-v2",
                dimensions: 256,
                min_similarity: 0.5,
                replace: true,
                set_api_key: true,
            },
        )
        .unwrap();
        assert_eq!(same_origin.secret_name.as_deref(), Some("ONLINE"));
        assert!(!same_origin.secret_create_new);
        assert_eq!(same_origin.replaced_secret_name, None);

        // 3. Changing origin allocates a fresh name skipping old (CI), config refs (CI), and disk
        //    entries (CI), and fails closed if `secrets_dir` cannot be inspected.
        let tmp = tempfile::Builder::new()
            .prefix("sbecfg")
            .tempdir_in("/tmp")
            .unwrap();
        let secrets_dir = tmp.path().join("secrets");
        std::fs::create_dir_all(&secrets_dir).unwrap();
        std::fs::write(secrets_dir.join("ONLINE"), b"old-secret").unwrap();
        std::fs::write(secrets_dir.join("ONLINE-2"), b"stale-disk-file").unwrap();

        let with_other_ref = format!(
            "{own_upper}\n[reflect.engines.other]\nkind = \"openai-compatible\"\nbase_url = \"https://other.example/v1\"\nmodel = \"m\"\napi_key = \"file:Online-3\"\n"
        );
        let rotated = upsert_openai_compatible_with_secrets_dir(
            &with_other_ref,
            &UpsertOpenAiCompatibleInput {
                name: "online",
                base_url: "https://new.example/v1",
                model: "embed-v2",
                dimensions: 256,
                min_similarity: 0.5,
                replace: true,
                set_api_key: true,
            },
            Some(&secrets_dir),
        )
        .unwrap();
        assert_eq!(rotated.secret_name.as_deref(), Some("online-4"));
        assert!(rotated.secret_create_new);
        assert_eq!(rotated.replaced_secret_name.as_deref(), Some("ONLINE"));
        assert_eq!(rotated.profile.api_key_name.as_deref(), Some("online-4"));

        // Uninspectable secrets_dir (file instead of dir) must fail closed, never guess.
        let not_a_dir = tmp.path().join("not-a-dir");
        std::fs::write(&not_a_dir, b"x").unwrap();
        let disk_err = upsert_openai_compatible_with_secrets_dir(
            own_upper,
            &UpsertOpenAiCompatibleInput {
                name: "online",
                base_url: "https://new.example/v1",
                model: "embed-v2",
                dimensions: 256,
                min_similarity: 0.5,
                replace: true,
                set_api_key: true,
            },
            Some(&not_a_dir),
        )
        .unwrap_err();
        assert_eq!(
            disk_err,
            ConfigError::InvalidStructure {
                reason: "secret_symlink"
            }
        );
    }
}
