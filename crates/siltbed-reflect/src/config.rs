//! Pure-text parsing and comment-preserving editing for `[reflect]` and `[reflect.engines.*]`
//! in `config.toml` (`docs/REFLECT_PLAN.md` §2, §10.1, §10.4).

use std::collections::BTreeMap;
use std::path::Path;

use siltbed_core::model::SourceProvider;
pub use siltbed_core::reflect::{
    REFLECT_DEFAULT_MODEL, ReflectEngineKind, compute_reflect_engine_id,
};
pub use siltbed_embed::config::ConfigError;
use siltbed_embed::config::{
    normalize_base_url, render_doc_preserving_line_endings, resolve_upsert_secret_with_rotation,
    upsert_bool_preserving_decor, upsert_str_preserving_decor,
};
use siltbed_embed::secrets::validate_secret_name;
use toml_edit::{DocumentMut, Item, Table, TableLike, value};

const SUPPORTED_CONFIG_VERSION: i64 = 1;

/// Validated local CLI agent engine config (`claude-code` or `codex`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalAgentConfig {
    pub engine_name: String,
    pub program: String,
    pub model: Option<String>,
}

/// Validated OpenAI-compatible chat completions engine config (§2.2, §10.4).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenAiCompatibleReflectConfig {
    pub engine_name: String,
    pub base_url: String,
    pub host: String,
    pub is_loopback_http: bool,
    pub model: String,
    pub api_key_name: Option<String>,
    pub json_schema: bool,
}

/// One validated `[reflect.engines.<name>]` definition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReflectEngineConfig {
    ClaudeCode(LocalAgentConfig),
    Codex(LocalAgentConfig),
    OpenAiCompatible(OpenAiCompatibleReflectConfig),
}

impl ReflectEngineConfig {
    pub fn name(&self) -> &str {
        match self {
            Self::ClaudeCode(c) | Self::Codex(c) => &c.engine_name,
            Self::OpenAiCompatible(c) => &c.engine_name,
        }
    }

    pub const fn kind(&self) -> ReflectEngineKind {
        match self {
            Self::ClaudeCode(_) => ReflectEngineKind::ClaudeCode,
            Self::Codex(_) => ReflectEngineKind::Codex,
            Self::OpenAiCompatible(_) => ReflectEngineKind::OpenAiCompatible,
        }
    }

    pub fn model(&self) -> Option<&str> {
        match self {
            Self::ClaudeCode(c) | Self::Codex(c) => c.model.as_deref(),
            Self::OpenAiCompatible(c) => Some(c.model.as_str()),
        }
    }

    /// Model name used for `engine_id`, consent persistence, and display (§10.1, §10.4):
    /// local agents without an explicit model use the fixed placeholder [`REFLECT_DEFAULT_MODEL`].
    pub fn effective_model(&self) -> &str {
        match self {
            Self::ClaudeCode(c) | Self::Codex(c) => {
                c.model.as_deref().unwrap_or(REFLECT_DEFAULT_MODEL)
            }
            Self::OpenAiCompatible(c) => c.model.as_str(),
        }
    }

    /// Whether this engine targets a local loopback `http://` OpenAI-compatible server.
    pub const fn is_loopback_http(&self) -> bool {
        matches!(self, Self::OpenAiCompatible(c) if c.is_loopback_http)
    }

    /// Whether routing `provider` through this engine exposes conversations to an additional party
    /// beyond the original provider (local loopback services do not egress off-machine, §2).
    pub const fn is_additional_party_for(&self, provider: SourceProvider) -> bool {
        match (provider, self) {
            (SourceProvider::ClaudeCode, Self::ClaudeCode(_))
            | (SourceProvider::Codex, Self::Codex(_)) => false,
            (_, Self::OpenAiCompatible(c)) if c.is_loopback_http => false,
            _ => true,
        }
    }

    /// Human-readable destination: executable basename or normalized host (§10.1).
    pub fn destination(&self) -> String {
        match self {
            Self::ClaudeCode(c) | Self::Codex(c) => Path::new(&c.program)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or(&c.program)
                .to_owned(),
            Self::OpenAiCompatible(c) => c.host.clone(),
        }
    }

    /// Stable 64-hex SHA-256 hash of `(kind, program_or_normalized_base_url, effective_model)`
    /// computed via [`compute_reflect_engine_id`] (§10.1).
    pub fn engine_id(&self) -> String {
        let target = match self {
            Self::ClaudeCode(c) | Self::Codex(c) => c.program.as_str(),
            Self::OpenAiCompatible(c) => c.base_url.as_str(),
        };
        compute_reflect_engine_id(self.kind(), target, self.effective_model())
    }
}

/// Active per-source engine selections decoded from `[reflect]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReflectSelection {
    sources: BTreeMap<SourceProvider, ReflectEngineConfig>,
}

impl ReflectSelection {
    pub fn get(&self, source: SourceProvider) -> Option<&ReflectEngineConfig> {
        self.sources.get(&source)
    }

    pub fn sources(&self) -> &BTreeMap<SourceProvider, ReflectEngineConfig> {
        &self.sources
    }

    pub fn is_empty(&self) -> bool {
        self.sources.is_empty()
    }
}

/// Effective reflection selection decoded from `config.toml`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReflectChoice {
    Off,
    Enabled(ReflectSelection),
    Invalid { reason: &'static str },
}

/// One `[reflect.engines.<name>]` entry listed from `config.toml`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfiguredEngine {
    Valid(ReflectEngineConfig),
    Invalid { name: String, reason: &'static str },
}

impl ConfiguredEngine {
    pub fn name(&self) -> &str {
        match self {
            Self::Valid(cfg) => cfg.name(),
            Self::Invalid { name, .. } => name,
        }
    }
}

/// Engine-specific fields for [`upsert_engine`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpsertEngineKind<'a> {
    ClaudeCode {
        program: &'a str,
        model: Option<&'a str>,
    },
    Codex {
        program: &'a str,
        model: Option<&'a str>,
    },
    OpenAiCompatible {
        base_url: &'a str,
        model: &'a str,
        api_key_name: Option<&'a str>,
        json_schema: bool,
    },
}

/// Parameters for adding or updating `[reflect.engines.<name>]` in `config.toml`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpsertReflectEngineInput<'a> {
    pub name: &'a str,
    pub kind: UpsertEngineKind<'a>,
}

/// Validated in-memory result returned by [`upsert_engine`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpsertReflectEngineResult {
    pub config_text: String,
    pub engine: ReflectEngineConfig,
}

/// Validate a reflection engine name against `[A-Za-z0-9_-]{1,64}`.
pub fn validate_engine_name(name: &str) -> bool {
    validate_secret_name(name)
}

/// Parse `config.toml` content into the active reflection selection.
///
/// Missing or unassigned `[reflect]` yields [`ReflectChoice::Off`]; malformed, unrecognized, or
/// dangling references fail closed as [`ReflectChoice::Invalid`] with a stable reason code.
pub fn parse(text: &str) -> ReflectChoice {
    if text.trim().is_empty() {
        return ReflectChoice::Off;
    }

    let Ok(doc) = text.parse::<DocumentMut>() else {
        return ReflectChoice::Invalid {
            reason: "invalid_toml",
        };
    };

    if let Some(version_item) = doc.get("version")
        && version_item.as_integer() != Some(SUPPORTED_CONFIG_VERSION)
    {
        return ReflectChoice::Invalid {
            reason: "unsupported_version",
        };
    }

    let Some(reflect_item) = doc.get("reflect") else {
        return ReflectChoice::Off;
    };
    let Some(reflect) = reflect_item.as_table_like() else {
        return ReflectChoice::Invalid {
            reason: "invalid_reflect_section",
        };
    };

    let mut assigned: BTreeMap<SourceProvider, String> = BTreeMap::new();
    for (key, val) in reflect.iter() {
        if key == "engines" {
            if !val.is_table_like() {
                return ReflectChoice::Invalid {
                    reason: "invalid_reflect_engines_section",
                };
            }
            continue;
        }
        let Ok(source) = key.parse::<SourceProvider>() else {
            return ReflectChoice::Invalid {
                reason: "unknown_reflect_key",
            };
        };
        let Some(engine_name) = val.as_str().filter(|s| validate_engine_name(s)) else {
            return ReflectChoice::Invalid {
                reason: "invalid_engine_name",
            };
        };
        assigned.insert(source, engine_name.to_owned());
    }

    if assigned.is_empty() {
        return ReflectChoice::Off;
    }

    let Some(engines_table) = reflect.get("engines").and_then(Item::as_table_like) else {
        return ReflectChoice::Invalid {
            reason: "missing_reflect_engine",
        };
    };

    let mut sources = BTreeMap::new();
    for (source, engine_name) in assigned {
        let Some(item) = engines_table.get(&engine_name) else {
            return ReflectChoice::Invalid {
                reason: "missing_reflect_engine",
            };
        };
        let Some(table) = item.as_table_like() else {
            return ReflectChoice::Invalid {
                reason: "invalid_reflect_engine",
            };
        };
        match parse_engine_table(&engine_name, table) {
            ConfiguredEngine::Valid(cfg) => {
                sources.insert(source, cfg);
            }
            ConfiguredEngine::Invalid { reason, .. } => {
                return ReflectChoice::Invalid { reason };
            }
        }
    }

    ReflectChoice::Enabled(ReflectSelection { sources })
}

/// Parse all `[reflect.engines.<name>]` definitions in `config.toml`.
pub fn list_engines(text: &str) -> Result<Vec<ConfiguredEngine>, ConfigError> {
    if text.trim().is_empty() {
        return Ok(Vec::new());
    }
    let doc = text
        .parse::<DocumentMut>()
        .map_err(|_| ConfigError::InvalidToml)?;
    check_version(&doc)?;
    let Some(reflect_item) = doc.get("reflect") else {
        return Ok(Vec::new());
    };
    let reflect = reflect_item
        .as_table_like()
        .ok_or(ConfigError::InvalidStructure {
            reason: "invalid_reflect_section",
        })?;
    let Some(engines_item) = reflect.get("engines") else {
        return Ok(Vec::new());
    };
    let engines = engines_item
        .as_table_like()
        .ok_or(ConfigError::InvalidStructure {
            reason: "invalid_reflect_engines_section",
        })?;

    let mut out = Vec::new();
    for (name, val) in engines.iter() {
        let Some(table) = val.as_table_like() else {
            out.push(ConfiguredEngine::Invalid {
                name: name.to_owned(),
                reason: "invalid_reflect_engine",
            });
            continue;
        };
        out.push(parse_engine_table(name, table));
    }
    Ok(out)
}

/// Parse one named `[reflect.engines.<name>]` definition from `config.toml`.
pub fn parse_engine(text: &str, name: &str) -> Result<Option<ConfiguredEngine>, ConfigError> {
    if text.trim().is_empty() || name.is_empty() {
        return Ok(None);
    }
    let doc = text
        .parse::<DocumentMut>()
        .map_err(|_| ConfigError::InvalidToml)?;
    check_version(&doc)?;
    let Some(reflect_item) = doc.get("reflect") else {
        return Ok(None);
    };
    let reflect = reflect_item
        .as_table_like()
        .ok_or(ConfigError::InvalidStructure {
            reason: "invalid_reflect_section",
        })?;
    let Some(engines_item) = reflect.get("engines") else {
        return Ok(None);
    };
    let engines = engines_item
        .as_table_like()
        .ok_or(ConfigError::InvalidStructure {
            reason: "invalid_reflect_engines_section",
        })?;
    let Some(val) = engines.get(name) else {
        return Ok(None);
    };
    let Some(table) = val.as_table_like() else {
        return Ok(Some(ConfiguredEngine::Invalid {
            name: name.to_owned(),
            reason: "invalid_reflect_engine",
        }));
    };
    Ok(Some(parse_engine_table(name, table)))
}

/// Return currently assigned `[reflect]` source-to-engine names, if `config.toml` is well-formed.
pub fn source_engine_names(text: &str) -> Option<BTreeMap<SourceProvider, String>> {
    if text.trim().is_empty() {
        return Some(BTreeMap::new());
    }
    let doc = text.parse::<DocumentMut>().ok()?;
    if check_version(&doc).is_err() {
        return None;
    }
    let Some(reflect_item) = doc.get("reflect") else {
        return Some(BTreeMap::new());
    };
    let reflect = reflect_item.as_table_like()?;
    let mut out = BTreeMap::new();
    for (key, val) in reflect.iter() {
        if key == "engines" {
            continue;
        }
        let source = key.parse::<SourceProvider>().ok()?;
        let engine_name = val.as_str().filter(|s| validate_engine_name(s))?;
        out.insert(source, engine_name.to_owned());
    }
    Some(out)
}

/// Assign `[reflect] <source> = "<engine_name>"` while preserving comments, `[retrieval]`, and
/// `[embedding.*]`.
pub fn set_source_engine(
    text: &str,
    source: SourceProvider,
    engine_name: &str,
) -> Result<String, ConfigError> {
    if !validate_engine_name(engine_name) {
        return Err(ConfigError::InvalidStructure {
            reason: "invalid_engine_name",
        });
    }
    let mut doc = if text.trim().is_empty() {
        DocumentMut::new()
    } else {
        text.parse::<DocumentMut>()
            .map_err(|_| ConfigError::InvalidToml)?
    };
    validate_or_insert_version(&mut doc)?;

    let reflect_ro =
        doc.get("reflect")
            .and_then(Item::as_table_like)
            .ok_or(ConfigError::InvalidStructure {
                reason: "missing_reflect_engine",
            })?;
    let engines = reflect_ro
        .get("engines")
        .and_then(Item::as_table_like)
        .ok_or(ConfigError::InvalidStructure {
            reason: "missing_reflect_engine",
        })?;
    let engine_table = engines
        .get(engine_name)
        .and_then(Item::as_table_like)
        .ok_or(ConfigError::InvalidStructure {
            reason: "missing_reflect_engine",
        })?;
    if let ConfiguredEngine::Invalid { reason, .. } = parse_engine_table(engine_name, engine_table)
    {
        return Err(ConfigError::InvalidStructure { reason });
    }

    if let Some(tbl) = doc.get_mut("reflect").and_then(Item::as_table_mut) {
        tbl.set_implicit(false);
    }
    let reflect = doc
        .get_mut("reflect")
        .and_then(Item::as_table_like_mut)
        .ok_or(ConfigError::InvalidStructure {
            reason: "invalid_reflect_section",
        })?;
    upsert_str_preserving_decor(reflect, source.as_str(), engine_name);

    Ok(render_doc_preserving_line_endings(text, &doc))
}

/// Remove a single source assignment from `[reflect]`, preserving engines, comments, and unrelated
/// sections.
pub fn clear_source_engine(text: &str, source: SourceProvider) -> Result<String, ConfigError> {
    if text.trim().is_empty() {
        return Ok(text.to_owned());
    }
    let mut doc = text
        .parse::<DocumentMut>()
        .map_err(|_| ConfigError::InvalidToml)?;
    check_version(&doc)?;
    if let Some(item) = doc.get_mut("reflect") {
        let reflect = item
            .as_table_like_mut()
            .ok_or(ConfigError::InvalidStructure {
                reason: "invalid_reflect_section",
            })?;
        reflect.remove(source.as_str());
    }
    Ok(render_doc_preserving_line_endings(text, &doc))
}

/// Add or update `[reflect.engines.<name>]` while preserving comments, `[retrieval]`,
/// `[embedding.*]`, and existing source assignments.
pub fn upsert_engine(
    text: &str,
    input: &UpsertReflectEngineInput<'_>,
) -> Result<UpsertReflectEngineResult, ConfigError> {
    if !validate_engine_name(input.name) {
        return Err(ConfigError::InvalidStructure {
            reason: "invalid_engine_name",
        });
    }

    let mut doc = if text.trim().is_empty() {
        DocumentMut::new()
    } else {
        text.parse::<DocumentMut>()
            .map_err(|_| ConfigError::InvalidToml)?
    };
    validate_or_insert_version(&mut doc)?;

    if let Some(item) = doc.get("reflect") {
        let reflect = item.as_table_like().ok_or(ConfigError::InvalidStructure {
            reason: "invalid_reflect_section",
        })?;
        if let Some(engines_item) = reflect.get("engines")
            && !engines_item.is_table_like()
        {
            return Err(ConfigError::InvalidStructure {
                reason: "invalid_reflect_engines_section",
            });
        }
    }

    if !doc.contains_key("reflect") {
        let mut table = Table::new();
        table.set_implicit(true);
        doc.insert("reflect", Item::Table(table));
    }
    let reflect = doc
        .get_mut("reflect")
        .and_then(Item::as_table_like_mut)
        .ok_or(ConfigError::InvalidStructure {
            reason: "invalid_reflect_section",
        })?;
    if !reflect.contains_key("engines") {
        let mut table = Table::new();
        table.set_implicit(true);
        reflect.insert("engines", Item::Table(table));
    }
    let engines = reflect
        .get_mut("engines")
        .and_then(Item::as_table_like_mut)
        .ok_or(ConfigError::InvalidStructure {
            reason: "invalid_reflect_engines_section",
        })?;
    if !engines.contains_key(input.name) {
        engines.insert(input.name, Item::Table(Table::new()));
    }
    let engine_table = engines
        .get_mut(input.name)
        .and_then(Item::as_table_like_mut)
        .ok_or(ConfigError::InvalidStructure {
            reason: "invalid_reflect_engine",
        })?;

    apply_upsert_engine_kind(engine_table, &input.kind)?;

    let config_text = render_doc_preserving_line_endings(text, &doc);
    match parse_engine(&config_text, input.name)? {
        Some(ConfiguredEngine::Valid(engine)) => Ok(UpsertReflectEngineResult {
            config_text,
            engine,
        }),
        Some(ConfiguredEngine::Invalid { reason, .. }) => {
            Err(ConfigError::InvalidStructure { reason })
        }
        None => Err(ConfigError::InvalidStructure {
            reason: "invalid_reflect_engine",
        }),
    }
}

fn apply_upsert_engine_kind(
    engine_table: &mut dyn TableLike,
    kind: &UpsertEngineKind<'_>,
) -> Result<(), ConfigError> {
    match kind {
        UpsertEngineKind::ClaudeCode { program, model }
        | UpsertEngineKind::Codex { program, model } => {
            let kind_str = match kind {
                UpsertEngineKind::ClaudeCode { .. } => "claude-code",
                UpsertEngineKind::Codex { .. } => "codex",
                UpsertEngineKind::OpenAiCompatible { .. } => unreachable!(),
            };
            validate_program_str(program)
                .map_err(|reason| ConfigError::InvalidStructure { reason })?;
            let normalized_model = match model {
                None => None,
                Some(m) => normalize_cli_model(m)
                    .map_err(|reason| ConfigError::InvalidStructure { reason })?,
            };
            for stale in ["base_url", "api_key", "json_schema"] {
                engine_table.remove(stale);
            }
            upsert_str_preserving_decor(engine_table, "kind", kind_str);
            upsert_str_preserving_decor(engine_table, "program", program);
            if let Some(m) = normalized_model {
                upsert_str_preserving_decor(engine_table, "model", m);
            } else {
                engine_table.remove("model");
            }
        }
        UpsertEngineKind::OpenAiCompatible {
            base_url,
            model,
            api_key_name,
            json_schema,
        } => {
            let _ = normalize_base_url(base_url)
                .map_err(|reason| ConfigError::InvalidStructure { reason })?;
            validate_http_model(model)
                .map_err(|reason| ConfigError::InvalidStructure { reason })?;
            if let Some(secret) = api_key_name
                && !validate_secret_name(secret)
            {
                return Err(ConfigError::InvalidStructure {
                    reason: "invalid_api_key",
                });
            }
            engine_table.remove("program");
            upsert_str_preserving_decor(engine_table, "kind", "openai-compatible");
            upsert_str_preserving_decor(engine_table, "base_url", base_url);
            upsert_str_preserving_decor(engine_table, "model", model);
            if let Some(secret) = api_key_name {
                let key_ref = format!("file:{secret}");
                upsert_str_preserving_decor(engine_table, "api_key", &key_ref);
            } else {
                engine_table.remove("api_key");
            }
            if *json_schema {
                upsert_bool_preserving_decor(engine_table, "json_schema", true);
            } else {
                engine_table.remove("json_schema");
            }
        }
    }
    Ok(())
}

/// Parameters for adding or updating an `openai-compatible` reflect engine via `silt reflect add-api`
/// (`docs/REFLECT_PLAN.md` §11.1, `docs/PHASE_3_PLAN.md` §17.2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpsertReflectApiInput<'a> {
    pub name: &'a str,
    pub base_url: &'a str,
    pub model: &'a str,
    pub json_schema: bool,
    pub replace: bool,
    pub set_api_key: bool,
}

/// Validated in-memory result returned by [`upsert_api_engine`] before touching disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpsertReflectApiResult {
    pub config_text: String,
    pub engine: OpenAiCompatibleReflectConfig,
    /// Secret name under `<root>/secrets/` to write when `set_api_key` was requested.
    pub secret_name: Option<String>,
    /// `true` when the secret file must be created exclusively (`O_CREAT | O_EXCL`, never
    /// overwriting an existing file); `false` only for same-engine same-origin in-place updates.
    pub secret_create_new: bool,
    /// Previous secret name rotated away when replacing an API engine on a new origin (§11.2).
    pub replaced_secret_name: Option<String>,
}

/// Select the primary configured local agent entry for `kind` (`claude-code` or `codex`):
/// prefers an engine currently assigned to a source, then the default name (`claude-code`/`claude`
/// or `codex`), then the first valid entry of that kind.
pub fn select_local_agent_engine<'a>(
    engines: &'a [ConfiguredEngine],
    assignments: &BTreeMap<SourceProvider, String>,
    kind: ReflectEngineKind,
) -> Option<&'a LocalAgentConfig> {
    let matches_kind = |entry: &'a ConfiguredEngine| -> Option<&'a LocalAgentConfig> {
        match (kind, entry) {
            (
                ReflectEngineKind::ClaudeCode,
                ConfiguredEngine::Valid(ReflectEngineConfig::ClaudeCode(cfg)),
            )
            | (
                ReflectEngineKind::Codex,
                ConfiguredEngine::Valid(ReflectEngineConfig::Codex(cfg)),
            ) => Some(cfg),
            _ => None,
        }
    };

    for source in SourceProvider::ALL {
        if let Some(assigned_name) = assignments.get(&source)
            && let Some(cfg) = engines
                .iter()
                .filter_map(matches_kind)
                .find(|c| c.engine_name == *assigned_name)
        {
            return Some(cfg);
        }
    }

    let preferred_names: &[&str] = match kind {
        ReflectEngineKind::ClaudeCode => &["claude-code", "claude"],
        ReflectEngineKind::Codex => &["codex"],
        ReflectEngineKind::OpenAiCompatible => return None,
    };
    for pref in preferred_names {
        if let Some(cfg) = engines
            .iter()
            .filter_map(matches_kind)
            .find(|c| c.engine_name == *pref)
        {
            return Some(cfg);
        }
    }

    engines.iter().find_map(matches_kind)
}

/// Create or update the local CLI agent engine entry (`claude-code` or `codex`) in `config.toml`
/// (`docs/REFLECT_PLAN.md` §11.1).
///
/// - Reuses the existing entry of the same kind when present; otherwise picks `claude-code` or
///   `codex` (appending `-2`, `-3`, … if the base name is already taken).
/// - When `program` is `None`, keeps the existing entry's program, falling back to
///   `detected_program`; returns `program_missing` if neither is available.
/// - When `model` is `None`, removes `model` so the agent uses its own default model.
pub fn upsert_local_agent(
    text: &str,
    kind: ReflectEngineKind,
    program: Option<&str>,
    model: Option<&str>,
    detected_program: Option<&str>,
) -> Result<UpsertReflectEngineResult, ConfigError> {
    let base_name = match kind {
        ReflectEngineKind::ClaudeCode => "claude-code",
        ReflectEngineKind::Codex => "codex",
        ReflectEngineKind::OpenAiCompatible => {
            return Err(ConfigError::InvalidStructure {
                reason: "unsupported_kind",
            });
        }
    };

    let existing_engines = list_engines(text)?;
    let assignments = source_engine_names(text).unwrap_or_default();
    let existing = select_local_agent_engine(&existing_engines, &assignments, kind);

    let resolved_program = if let Some(explicit) = program {
        validate_program_str(explicit)
            .map_err(|reason| ConfigError::InvalidStructure { reason })?;
        explicit.to_owned()
    } else if let Some(prev) = existing {
        if crate::process::check_program_executable(std::path::Path::new(&prev.program)).is_ok() {
            prev.program.clone()
        } else if let Some(det) = detected_program {
            validate_program_str(det).map_err(|reason| ConfigError::InvalidStructure { reason })?;
            det.to_owned()
        } else {
            prev.program.clone()
        }
    } else if let Some(det) = detected_program {
        validate_program_str(det).map_err(|reason| ConfigError::InvalidStructure { reason })?;
        det.to_owned()
    } else {
        return Err(ConfigError::InvalidStructure {
            reason: "program_missing",
        });
    };

    let engine_name = if let Some(prev) = existing {
        prev.engine_name.clone()
    } else {
        choose_available_engine_name(&existing_engines, base_name)?
    };

    let upsert_kind = match kind {
        ReflectEngineKind::ClaudeCode => UpsertEngineKind::ClaudeCode {
            program: &resolved_program,
            model,
        },
        ReflectEngineKind::Codex => UpsertEngineKind::Codex {
            program: &resolved_program,
            model,
        },
        ReflectEngineKind::OpenAiCompatible => unreachable!(),
    };

    upsert_engine(
        text,
        &UpsertReflectEngineInput {
            name: &engine_name,
            kind: upsert_kind,
        },
    )
}

fn choose_available_engine_name(
    existing_engines: &[ConfiguredEngine],
    base: &str,
) -> Result<String, ConfigError> {
    let is_taken = |candidate: &str| {
        existing_engines
            .iter()
            .any(|e| e.name().eq_ignore_ascii_case(candidate))
    };
    if !is_taken(base) {
        return Ok(base.to_owned());
    }
    for n in 2..=999usize {
        let candidate = format!("{base}-{n}");
        if !is_taken(&candidate) {
            return Ok(candidate);
        }
    }
    Err(ConfigError::InvalidStructure {
        reason: "no_available_engine_name",
    })
}

/// Add or update `[reflect.engines.<name>]` (`kind = "openai-compatible"`) following the same
/// safety rules as `silt embedding add` (§11.1, §17.2):
/// - Rejects reserved name `"none"`, duplicate names without `replace`, and non-API targets on
///   `replace`.
/// - Preserves comments, `[retrieval]`, `[embedding.*]`, and `[reflect]` source assignments.
/// - On `replace` without `set_api_key`, preserves the existing `api_key` reference unless the
///   origin `(scheme, host, port)` changed (`key_required`).
/// - On `set_api_key`, reuses an existing valid secret name on `replace` or uses `name`, and
///   rejects names already referenced by any other `[reflect.engines.*]` or `[embedding.*]` entry
///   (`key_in_use`).
#[allow(clippy::too_many_lines)]
pub fn upsert_api_engine(
    text: &str,
    input: &UpsertReflectApiInput<'_>,
) -> Result<UpsertReflectApiResult, ConfigError> {
    upsert_api_engine_with_secrets_dir(text, input, None)
}

/// Like [`upsert_api_engine`], additionally checking `secrets_dir` on disk when allocating a
/// fresh secret filename after an origin change (§11.2).
#[allow(clippy::too_many_lines)]
pub fn upsert_api_engine_with_secrets_dir(
    text: &str,
    input: &UpsertReflectApiInput<'_>,
    secrets_dir: Option<&Path>,
) -> Result<UpsertReflectApiResult, ConfigError> {
    if !validate_engine_name(input.name) {
        return Err(ConfigError::InvalidStructure {
            reason: "invalid_engine_name",
        });
    }
    if input.name.eq_ignore_ascii_case("none") {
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

    if let Some(item) = doc.get("reflect") {
        let reflect = item.as_table_like().ok_or(ConfigError::InvalidStructure {
            reason: "invalid_reflect_section",
        })?;
        if let Some(engines_item) = reflect.get("engines")
            && !engines_item.is_table_like()
        {
            return Err(ConfigError::InvalidStructure {
                reason: "invalid_reflect_engines_section",
            });
        }
    }

    let existing = check_existing_api_engine(&doc, input.name, input.replace)?;

    // Validate new base_url and model before checking origin/key rules.
    let new_url = normalize_base_url(input.base_url)
        .map_err(|reason| ConfigError::InvalidStructure { reason })?;
    validate_http_model(input.model).map_err(|reason| ConfigError::InvalidStructure { reason })?;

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
            None,
            Some(input.name),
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

    if !doc.contains_key("reflect") {
        let mut table = Table::new();
        table.set_implicit(true);
        doc.insert("reflect", Item::Table(table));
    }
    let reflect = doc
        .get_mut("reflect")
        .and_then(Item::as_table_like_mut)
        .ok_or(ConfigError::InvalidStructure {
            reason: "invalid_reflect_section",
        })?;
    if !reflect.contains_key("engines") {
        let mut table = Table::new();
        table.set_implicit(true);
        reflect.insert("engines", Item::Table(table));
    }
    let engines = reflect
        .get_mut("engines")
        .and_then(Item::as_table_like_mut)
        .ok_or(ConfigError::InvalidStructure {
            reason: "invalid_reflect_engines_section",
        })?;
    if !engines.contains_key(input.name) {
        engines.insert(input.name, Item::Table(Table::new()));
    }
    let engine_table = engines
        .get_mut(input.name)
        .and_then(Item::as_table_like_mut)
        .ok_or(ConfigError::InvalidStructure {
            reason: "invalid_reflect_engine",
        })?;

    engine_table.remove("program");
    upsert_str_preserving_decor(engine_table, "kind", "openai-compatible");
    upsert_str_preserving_decor(engine_table, "base_url", input.base_url);
    upsert_str_preserving_decor(engine_table, "model", input.model);
    if let Some(ref secret_name) = target_secret_name {
        let key_ref = format!("file:{secret_name}");
        upsert_str_preserving_decor(engine_table, "api_key", &key_ref);
    }
    if input.json_schema {
        upsert_bool_preserving_decor(engine_table, "json_schema", true);
    } else {
        engine_table.remove("json_schema");
    }

    let config_text = render_doc_preserving_line_endings(text, &doc);
    match parse_engine(&config_text, input.name)? {
        Some(ConfiguredEngine::Valid(ReflectEngineConfig::OpenAiCompatible(engine))) => {
            Ok(UpsertReflectApiResult {
                config_text,
                engine,
                secret_name: target_secret_name,
                secret_create_new,
                replaced_secret_name,
            })
        }
        Some(ConfiguredEngine::Invalid { reason, .. }) => {
            Err(ConfigError::InvalidStructure { reason })
        }
        _ => Err(ConfigError::InvalidStructure {
            reason: "invalid_reflect_engine",
        }),
    }
}

struct ExistingApiEngine {
    api_key_name: Option<String>,
    has_api_key: bool,
    base_url: Option<String>,
}

fn check_existing_api_engine(
    doc: &DocumentMut,
    name: &str,
    replace: bool,
) -> Result<ExistingApiEngine, ConfigError> {
    if let Some(engines) = doc
        .get("reflect")
        .and_then(Item::as_table_like)
        .and_then(|r| r.get("engines"))
        .and_then(Item::as_table_like)
        && let Some(existing_item) = engines.get(name)
    {
        if !replace {
            return Err(ConfigError::InvalidStructure {
                reason: "engine_exists",
            });
        }
        let existing_table =
            existing_item
                .as_table_like()
                .ok_or(ConfigError::InvalidStructure {
                    reason: "engine_not_api",
                })?;
        if existing_table.get("kind").and_then(Item::as_str) != Some("openai-compatible") {
            return Err(ConfigError::InvalidStructure {
                reason: "engine_not_api",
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
        return Ok(ExistingApiEngine {
            api_key_name,
            has_api_key,
            base_url,
        });
    }
    Ok(ExistingApiEngine {
        api_key_name: None,
        has_api_key: false,
        base_url: None,
    })
}

/// Disable reflection by removing all source assignments from `[reflect]`, preserving defined
/// engines, `[retrieval]`, `[embedding.*]`, and comments.
pub fn with_off(text: &str) -> Result<String, ConfigError> {
    if text.trim().is_empty() {
        return Ok(text.to_owned());
    }
    let mut doc = text
        .parse::<DocumentMut>()
        .map_err(|_| ConfigError::InvalidToml)?;
    check_version(&doc)?;
    if let Some(item) = doc.get_mut("reflect") {
        let reflect = item
            .as_table_like_mut()
            .ok_or(ConfigError::InvalidStructure {
                reason: "invalid_reflect_section",
            })?;
        for source in SourceProvider::ALL {
            reflect.remove(source.as_str());
        }
    }
    Ok(render_doc_preserving_line_endings(text, &doc))
}

fn parse_engine_table(name: &str, table: &dyn TableLike) -> ConfiguredEngine {
    if !validate_engine_name(name) {
        return ConfiguredEngine::Invalid {
            name: name.to_owned(),
            reason: "invalid_engine_name",
        };
    }
    let Some(kind_item) = table.get("kind") else {
        return ConfiguredEngine::Invalid {
            name: name.to_owned(),
            reason: "missing_kind",
        };
    };
    let Some(kind) = kind_item.as_str() else {
        return ConfiguredEngine::Invalid {
            name: name.to_owned(),
            reason: "unsupported_kind",
        };
    };

    match kind {
        "claude-code" => match parse_local_agent(name, table) {
            Ok(cfg) => ConfiguredEngine::Valid(ReflectEngineConfig::ClaudeCode(cfg)),
            Err(reason) => ConfiguredEngine::Invalid {
                name: name.to_owned(),
                reason,
            },
        },
        "codex" => match parse_local_agent(name, table) {
            Ok(cfg) => ConfiguredEngine::Valid(ReflectEngineConfig::Codex(cfg)),
            Err(reason) => ConfiguredEngine::Invalid {
                name: name.to_owned(),
                reason,
            },
        },
        "openai-compatible" => match parse_openai_compatible(name, table) {
            Ok(cfg) => ConfiguredEngine::Valid(ReflectEngineConfig::OpenAiCompatible(cfg)),
            Err(reason) => ConfiguredEngine::Invalid {
                name: name.to_owned(),
                reason,
            },
        },
        _ => ConfiguredEngine::Invalid {
            name: name.to_owned(),
            reason: "unsupported_kind",
        },
    }
}

fn parse_local_agent(
    engine_name: &str,
    table: &dyn TableLike,
) -> Result<LocalAgentConfig, &'static str> {
    for (key, _) in table.iter() {
        if !matches!(key, "kind" | "program" | "model") {
            return Err("unknown_engine_key");
        }
    }

    let Some(program_item) = table.get("program") else {
        return Err("missing_program");
    };
    let program = program_item.as_str().ok_or("invalid_program")?;
    validate_program_str(program)?;

    let model = match table.get("model") {
        None => None,
        Some(item) => {
            let m = item.as_str().ok_or("invalid_model")?;
            normalize_cli_model(m)?.map(str::to_owned)
        }
    };

    Ok(LocalAgentConfig {
        engine_name: engine_name.to_owned(),
        program: program.to_owned(),
        model,
    })
}

fn parse_openai_compatible(
    engine_name: &str,
    table: &dyn TableLike,
) -> Result<OpenAiCompatibleReflectConfig, &'static str> {
    for (key, _) in table.iter() {
        if !matches!(
            key,
            "kind" | "base_url" | "model" | "api_key" | "json_schema"
        ) {
            return Err("unknown_engine_key");
        }
    }

    let raw_url = table
        .get("base_url")
        .and_then(Item::as_str)
        .ok_or("missing_base_url")?;
    let normalized = normalize_base_url(raw_url)?;

    let Some(model_item) = table.get("model") else {
        return Err("missing_model");
    };
    let model = model_item.as_str().ok_or("invalid_model")?;
    validate_http_model(model)?;

    let api_key_name = match table.get("api_key") {
        None => None,
        Some(item) => {
            let raw = item.as_str().ok_or("invalid_api_key")?;
            let secret = raw.strip_prefix("file:").ok_or("invalid_api_key")?;
            if !validate_secret_name(secret) {
                return Err("invalid_api_key");
            }
            Some(secret.to_owned())
        }
    };

    let json_schema = match table.get("json_schema") {
        None => false,
        Some(item) => item.as_bool().ok_or("invalid_json_schema")?,
    };

    Ok(OpenAiCompatibleReflectConfig {
        engine_name: engine_name.to_owned(),
        base_url: normalized.base_url,
        host: normalized.host,
        is_loopback_http: normalized.is_loopback_http,
        model: model.to_owned(),
        api_key_name,
        json_schema,
    })
}

pub fn validate_program_str(program: &str) -> Result<(), &'static str> {
    if program.trim().is_empty() || program.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err("invalid_program");
    }
    if program.ends_with('/') || program.ends_with('\\') {
        return Err("invalid_program");
    }
    let path = Path::new(program);
    if !path.is_absolute() {
        return Err("invalid_program");
    }
    let Some(file_name) = path.file_name().and_then(|s| s.to_str()) else {
        return Err("invalid_program");
    };
    if file_name.is_empty() || file_name == "." || file_name == ".." {
        return Err("invalid_program");
    }
    Ok(())
}

pub fn normalize_cli_model(model: &str) -> Result<Option<&str>, &'static str> {
    if model.is_empty() || model.starts_with('-') || model.bytes().any(|b| b <= 0x20 || b == 0x7f) {
        return Err("invalid_model");
    }
    if model == REFLECT_DEFAULT_MODEL {
        return Ok(None);
    }
    if model.eq_ignore_ascii_case(REFLECT_DEFAULT_MODEL) {
        return Err("invalid_model");
    }
    Ok(Some(model))
}

fn validate_http_model(model: &str) -> Result<(), &'static str> {
    if model.trim().is_empty() || model.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err("invalid_model");
    }
    Ok(())
}

fn check_version(doc: &DocumentMut) -> Result<(), ConfigError> {
    if let Some(version_item) = doc.get("version")
        && version_item.as_integer() != Some(SUPPORTED_CONFIG_VERSION)
    {
        return Err(ConfigError::InvalidStructure {
            reason: "unsupported_version",
        });
    }
    Ok(())
}

fn validate_or_insert_version(doc: &mut DocumentMut) -> Result<(), ConfigError> {
    check_version(doc)?;
    if !doc.contains_key("version") {
        doc.insert("version", value(SUPPORTED_CONFIG_VERSION));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_handles_off_and_valid_engines() {
        assert_eq!(parse(""), ReflectChoice::Off);
        assert_eq!(parse("  # comment only\n"), ReflectChoice::Off);
        assert_eq!(
            parse("version = 1\n[retrieval]\nembedding = \"local\"\n"),
            ReflectChoice::Off
        );
        assert_eq!(
            parse("version = 1\n[reflect]\n# no sources assigned\n"),
            ReflectChoice::Off
        );
        assert_eq!(
            parse(
                "version = 1\n[reflect.engines.claude]\nkind = \"claude-code\"\nprogram = \"/opt/homebrew/bin/claude\"\n"
            ),
            ReflectChoice::Off
        );

        let full = "\
version = 1
[reflect]
claude_code = \"claude\"
codex = \"codex\"
antigravity = \"my-api\"

[reflect.engines.claude]
kind = \"claude-code\"
program = \"/opt/homebrew/bin/claude\"
model = \"sonnet\"

[reflect.engines.codex]
kind = \"codex\"
program = \"/usr/local/bin/codex\"

[reflect.engines.my-api]
kind = \"openai-compatible\"
base_url = \"HTTPS://API.Example.COM/v1///\"
model = \"gpt-5\"
api_key = \"file:my-api\"
json_schema = true
";
        let ReflectChoice::Enabled(sel) = parse(full) else {
            panic!("expected enabled reflect selection");
        };
        let claude = sel.get(SourceProvider::ClaudeCode).unwrap();
        assert_eq!(claude.kind(), ReflectEngineKind::ClaudeCode);
        assert_eq!(claude.model(), Some("sonnet"));
        assert_eq!(claude.destination(), "claude");
        assert_eq!(claude.engine_id().len(), 64);

        let codex = sel.get(SourceProvider::Codex).unwrap();
        assert_eq!(codex.kind(), ReflectEngineKind::Codex);
        assert_eq!(codex.model(), None);
        assert_eq!(codex.destination(), "codex");

        let api = sel.get(SourceProvider::Antigravity).unwrap();
        assert_eq!(api.kind(), ReflectEngineKind::OpenAiCompatible);
        assert_eq!(api.model(), Some("gpt-5"));
        assert_eq!(api.destination(), "api.example.com");
        match api {
            ReflectEngineConfig::OpenAiCompatible(c) => {
                assert_eq!(c.base_url, "https://api.example.com/v1");
                assert!(!c.is_loopback_http);
                assert_eq!(c.api_key_name.as_deref(), Some("my-api"));
                assert!(c.json_schema);
            }
            other => panic!("unexpected variant: {other:?}"),
        }
    }

    #[test]
    fn engine_id_hashes_kind_endpoint_or_program_and_model_only() {
        let a = "\
version = 1
[reflect]
claude_code = \"e1\"
[reflect.engines.e1]
kind = \"openai-compatible\"
base_url = \"HTTPS://API.Example.COM/v1///\"
model = \"m1\"
api_key = \"file:k1\"
json_schema = true
";
        let b = "\
version = 1
[reflect]
codex = \"renamed\"
[reflect.engines.renamed]
kind = \"openai-compatible\"
base_url = \"https://api.example.com/v1\"
model = \"m1\"
api_key = \"file:k2\"
json_schema = false
";
        let c_diff_model = "\
version = 1
[reflect]
claude_code = \"e1\"
[reflect.engines.e1]
kind = \"openai-compatible\"
base_url = \"https://api.example.com/v1\"
model = \"m2\"
";
        let c_diff_url = "\
version = 1
[reflect]
claude_code = \"e1\"
[reflect.engines.e1]
kind = \"openai-compatible\"
base_url = \"https://other.example.com/v1\"
model = \"m1\"
";
        let ReflectChoice::Enabled(sa) = parse(a) else {
            panic!()
        };
        let ReflectChoice::Enabled(sb) = parse(b) else {
            panic!()
        };
        let ReflectChoice::Enabled(sm) = parse(c_diff_model) else {
            panic!()
        };
        let ReflectChoice::Enabled(su) = parse(c_diff_url) else {
            panic!()
        };

        let id_a = sa.get(SourceProvider::ClaudeCode).unwrap().engine_id();
        let id_b = sb.get(SourceProvider::Codex).unwrap().engine_id();
        let id_m = sm.get(SourceProvider::ClaudeCode).unwrap().engine_id();
        let id_u = su.get(SourceProvider::ClaudeCode).unwrap().engine_id();

        assert_eq!(id_a, id_b);
        assert_ne!(id_a, id_m);
        assert_ne!(id_a, id_u);

        let local_claude = ReflectEngineConfig::ClaudeCode(LocalAgentConfig {
            engine_name: "a".into(),
            program: "/usr/local/bin/tool".into(),
            model: None,
        });
        let local_codex = ReflectEngineConfig::Codex(LocalAgentConfig {
            engine_name: "a".into(),
            program: "/usr/local/bin/tool".into(),
            model: None,
        });
        let local_claude_sonnet = ReflectEngineConfig::ClaudeCode(LocalAgentConfig {
            engine_name: "b".into(),
            program: "/usr/local/bin/tool".into(),
            model: Some("sonnet".into()),
        });
        let local_claude_other_path = ReflectEngineConfig::ClaudeCode(LocalAgentConfig {
            engine_name: "a".into(),
            program: "/opt/homebrew/bin/tool".into(),
            model: None,
        });
        assert_ne!(local_claude.engine_id(), local_codex.engine_id());
        assert_ne!(local_claude.engine_id(), local_claude_sonnet.engine_id());
        assert_ne!(
            local_claude.engine_id(),
            local_claude_other_path.engine_id()
        );
        assert_eq!(
            local_claude.engine_id(),
            compute_reflect_engine_id(
                ReflectEngineKind::ClaudeCode,
                "/usr/local/bin/tool",
                REFLECT_DEFAULT_MODEL,
            )
        );
        assert_eq!(local_claude.effective_model(), REFLECT_DEFAULT_MODEL);
    }

    #[test]
    fn explicit_default_model_matches_omitted_and_rejects_disguises() {
        let local_claude = ReflectEngineConfig::ClaudeCode(LocalAgentConfig {
            engine_name: "a".into(),
            program: "/usr/local/bin/tool".into(),
            model: None,
        });
        // `model = "default"` is equivalent to omitting `model` (same `engine_id`, `model() == None`),
        // and case-variant disguises like `"Default"` / `"DEFAULT"` are rejected.
        let explicit_default = "\
version = 1
[reflect]
claude_code = \"c\"
[reflect.engines.c]
kind = \"claude-code\"
program = \"/usr/local/bin/tool\"
model = \"default\"
";
        let ReflectChoice::Enabled(sd) = parse(explicit_default) else {
            panic!("expected enabled for explicit default");
        };
        let cfg_default = sd.get(SourceProvider::ClaudeCode).unwrap();
        assert_eq!(cfg_default.model(), None);
        assert_eq!(cfg_default.effective_model(), REFLECT_DEFAULT_MODEL);
        assert_eq!(cfg_default.engine_id(), local_claude.engine_id());

        for disguised in ["Default", "DEFAULT", " default", "default "] {
            let toml = format!(
                "version = 1\n[reflect]\nclaude_code = \"c\"\n[reflect.engines.c]\nkind = \"claude-code\"\nprogram = \"/usr/local/bin/tool\"\nmodel = \"{disguised}\"\n"
            );
            assert_eq!(
                parse(&toml),
                ReflectChoice::Invalid {
                    reason: "invalid_model"
                },
                "disguised default `{disguised}` must be rejected"
            );
        }
    }

    #[test]
    fn parse_fails_closed_with_fixed_reasons_on_invalid_or_unknown_inputs() {
        let cases = [
            ("not = [valid toml", "invalid_toml"),
            ("version = 2\n[reflect]\n", "unsupported_version"),
            (
                "version = 1\nreflect = \"bad\"\n",
                "invalid_reflect_section",
            ),
            (
                "version = 1\n[reflect]\nunknown_source = \"claude\"\n",
                "unknown_reflect_key",
            ),
            (
                "version = 1\n[reflect]\nclaude_code = 42\n",
                "invalid_engine_name",
            ),
            (
                "version = 1\n[reflect]\nclaude_code = \"\"\n",
                "invalid_engine_name",
            ),
            (
                "version = 1\n[reflect]\nclaude_code = \"missing\"\n",
                "missing_reflect_engine",
            ),
            (
                "version = 1\n[reflect]\nclaude_code = \"x\"\nengines = \"bad\"\n",
                "invalid_reflect_engines_section",
            ),
            (
                "version = 1\n[reflect]\nclaude_code = \"x\"\n[reflect.engines]\nx = \"not-a-table\"\n",
                "invalid_reflect_engine",
            ),
            (
                "version = 1\n[reflect]\nclaude_code = \"x\"\n[reflect.engines.x]\nprogram = \"/bin/claude\"\n",
                "missing_kind",
            ),
            (
                "version = 1\n[reflect]\nclaude_code = \"x\"\n[reflect.engines.x]\nkind = \"shell\"\nprogram = \"/bin/sh\"\n",
                "unsupported_kind",
            ),
            (
                "version = 1\n[reflect]\nclaude_code = \"x\"\n[reflect.engines.x]\nkind = \"claude-code\"\n",
                "missing_program",
            ),
            (
                "version = 1\n[reflect]\nclaude_code = \"x\"\n[reflect.engines.x]\nkind = \"claude-code\"\nprogram = \"relative/claude\"\n",
                "invalid_program",
            ),
            (
                "version = 1\n[reflect]\nclaude_code = \"x\"\n[reflect.engines.x]\nkind = \"claude-code\"\nprogram = \"/\"\n",
                "invalid_program",
            ),
            (
                "version = 1\n[reflect]\nclaude_code = \"x\"\n[reflect.engines.x]\nkind = \"claude-code\"\nprogram = \"/usr/bin/claude\"\nmodel = \"--dangerously-skip-permissions\"\n",
                "invalid_model",
            ),
            (
                "version = 1\n[reflect]\nclaude_code = \"x\"\n[reflect.engines.x]\nkind = \"claude-code\"\nprogram = \"/usr/bin/claude\"\nextra_args = \"--foo\"\n",
                "unknown_engine_key",
            ),
            (
                "version = 1\n[reflect]\ncodex = \"x\"\n[reflect.engines.x]\nkind = \"codex\"\nprogram = \"/usr/bin/codex\"\nbase_url = \"https://example.com\"\n",
                "unknown_engine_key",
            ),
            (
                "version = 1\n[reflect]\ncodex = \"x\"\n[reflect.engines.x]\nkind = \"openai-compatible\"\nbase_url = \"http://api.example.com/v1\"\nmodel = \"m\"\n",
                "insecure_base_url",
            ),
            (
                "version = 1\n[reflect]\ncodex = \"x\"\n[reflect.engines.x]\nkind = \"openai-compatible\"\nbase_url = \"https://api.example.com/v1\"\n",
                "missing_model",
            ),
            (
                "version = 1\n[reflect]\ncodex = \"x\"\n[reflect.engines.x]\nkind = \"openai-compatible\"\nbase_url = \"https://api.example.com/v1\"\nmodel = \"m\"\napi_key = \"sk-literal-not-allowed\"\n",
                "invalid_api_key",
            ),
            (
                "version = 1\n[reflect]\ncodex = \"x\"\n[reflect.engines.x]\nkind = \"openai-compatible\"\nbase_url = \"https://api.example.com/v1\"\nmodel = \"m\"\njson_schema = \"true\"\n",
                "invalid_json_schema",
            ),
            (
                "version = 1\n[reflect]\ncodex = \"x\"\n[reflect.engines.x]\nkind = \"openai-compatible\"\nbase_url = \"https://api.example.com/v1\"\nmodel = \"m\"\nunknown = 1\n",
                "unknown_engine_key",
            ),
        ];

        for (toml, expected) in cases {
            assert_eq!(
                parse(toml),
                ReflectChoice::Invalid { reason: expected },
                "unexpected result for:\n{toml}"
            );
        }
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn editing_preserves_comments_retrieval_and_embedding_sections() {
        let initial = "\
# top comment
version = 1

# retrieval comment
[retrieval]
embedding = \"online\" # keep inline comment

[embedding.online]
kind = \"openai-compatible\"
base_url = \"https://embed.example.com/v1\"
model = \"embed-v1\"
dimensions = 512
min_similarity = 0.5
api_key = \"file:embed-key\"
";
        let embed_before = siltbed_embed::config::parse(initial);

        let added = upsert_engine(
            initial,
            &UpsertReflectEngineInput {
                name: "claude",
                kind: UpsertEngineKind::ClaudeCode {
                    program: "/opt/homebrew/bin/claude",
                    model: Some("sonnet"),
                },
            },
        )
        .unwrap();
        assert_eq!(added.engine.destination(), "claude");
        assert!(added.config_text.contains("# top comment"));
        assert!(added.config_text.contains("# retrieval comment"));
        assert!(
            added
                .config_text
                .contains("embedding = \"online\" # keep inline comment")
        );
        assert_eq!(
            siltbed_embed::config::parse(&added.config_text),
            embed_before
        );
        assert_eq!(parse(&added.config_text), ReflectChoice::Off);

        let assigned =
            set_source_engine(&added.config_text, SourceProvider::ClaudeCode, "claude").unwrap();
        assert_eq!(siltbed_embed::config::parse(&assigned), embed_before);
        let ReflectChoice::Enabled(sel) = parse(&assigned) else {
            panic!("expected enabled after set_source_engine");
        };
        assert_eq!(
            sel.get(SourceProvider::ClaudeCode).unwrap().name(),
            "claude"
        );
        assert_eq!(
            source_engine_names(&assigned),
            Some(BTreeMap::from([(
                SourceProvider::ClaudeCode,
                "claude".to_owned()
            )]))
        );

        let with_api = upsert_engine(
            &assigned,
            &UpsertReflectEngineInput {
                name: "local-ollama",
                kind: UpsertEngineKind::OpenAiCompatible {
                    base_url: "http://127.0.0.1:11434/v1",
                    model: "qwen3",
                    api_key_name: None,
                    json_schema: true,
                },
            },
        )
        .unwrap()
        .config_text;
        let assigned2 =
            set_source_engine(&with_api, SourceProvider::Antigravity, "local-ollama").unwrap();
        assert!(matches!(parse(&assigned2), ReflectChoice::Enabled(s) if s.sources().len() == 2));

        let cleared_one = clear_source_engine(&assigned2, SourceProvider::ClaudeCode).unwrap();
        assert!(matches!(
            parse(&cleared_one),
            ReflectChoice::Enabled(s) if s.sources().len() == 1 && s.get(SourceProvider::Antigravity).is_some()
        ));

        let switched_kind = upsert_engine(
            &assigned2,
            &UpsertReflectEngineInput {
                name: "local-ollama",
                kind: UpsertEngineKind::Codex {
                    program: "/usr/local/bin/codex",
                    model: None,
                },
            },
        )
        .unwrap();
        assert_eq!(switched_kind.engine.kind(), ReflectEngineKind::Codex);
        assert!(matches!(
            parse(&switched_kind.config_text),
            ReflectChoice::Enabled(s)
                if s.get(SourceProvider::Antigravity).unwrap().kind() == ReflectEngineKind::Codex
        ));

        let off = with_off(&switched_kind.config_text).unwrap();
        assert_eq!(parse(&off), ReflectChoice::Off);
        assert_eq!(siltbed_embed::config::parse(&off), embed_before);
        assert!(off.contains("# top comment"));
        assert!(off.contains("# retrieval comment"));
        assert!(off.contains("embedding = \"online\" # keep inline comment"));
        assert_eq!(list_engines(&off).unwrap().len(), 2);

        assert_eq!(
            set_source_engine(&off, SourceProvider::Codex, "does-not-exist"),
            Err(ConfigError::InvalidStructure {
                reason: "missing_reflect_engine"
            })
        );
    }

    #[test]
    fn editing_preserves_crlf_and_trailing_newline_style() {
        let crlf_no_nl = "version = 1\r\n\r\n[reflect]\r\nclaude_code = \"c\" # inline\r\n\r\n[reflect.engines.c]\r\nkind = \"claude-code\"\r\nprogram = \"/usr/bin/claude\"\r\nmodel = \"sonnet\"";
        let updated = upsert_engine(
            crlf_no_nl,
            &UpsertReflectEngineInput {
                name: "c",
                kind: UpsertEngineKind::ClaudeCode {
                    program: "/usr/bin/claude",
                    model: Some("opus"),
                },
            },
        )
        .unwrap()
        .config_text;
        assert!(!updated.ends_with('\n'));
        assert!(!updated.replace("\r\n", "").contains('\n'));
        assert!(updated.contains("claude_code = \"c\" # inline"));
        assert!(updated.contains("model = \"opus\""));

        let off = with_off(&updated).unwrap();
        assert!(!off.ends_with('\n'));
        assert!(!off.replace("\r\n", "").contains('\n'));
        assert_eq!(parse(&off), ReflectChoice::Off);
    }

    #[test]
    fn upsert_local_agent_creates_reuses_and_avoids_name_collisions() {
        // Missing both explicit and detected program -> program_missing.
        assert_eq!(
            upsert_local_agent("", ReflectEngineKind::ClaudeCode, None, None, None),
            Err(ConfigError::InvalidStructure {
                reason: "program_missing"
            })
        );

        // Creates `claude-code` using detected program and default model.
        let created = upsert_local_agent(
            "",
            ReflectEngineKind::ClaudeCode,
            None,
            None,
            Some("/opt/homebrew/bin/claude"),
        )
        .unwrap();
        assert_eq!(created.engine.name(), "claude-code");
        assert_eq!(created.engine.model(), None);

        // Updating without `--program` keeps existing program and updates model.
        let updated = upsert_local_agent(
            &created.config_text,
            ReflectEngineKind::ClaudeCode,
            None,
            Some("sonnet"),
            None,
        )
        .unwrap();
        assert_eq!(updated.engine.name(), "claude-code");
        assert_eq!(updated.engine.model(), Some("sonnet"));

        // If `codex` name is already taken by an API engine, picks `codex-2`.
        let occupied = "\
version = 1
[reflect.engines.codex]
kind = \"openai-compatible\"
base_url = \"https://api.example.com/v1\"
model = \"m1\"
";
        let numbered = upsert_local_agent(
            occupied,
            ReflectEngineKind::Codex,
            Some("/usr/local/bin/codex"),
            None,
            None,
        )
        .unwrap();
        assert_eq!(numbered.engine.name(), "codex-2");
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn upsert_api_engine_enforces_origin_key_and_key_in_use_rules() {
        let initial = "\
# keep comment
version = 1

[embedding.online]
kind = \"openai-compatible\"
base_url = \"https://embed.example.com/v1\"
model = \"e1\"
dimensions = 512
min_similarity = 0.5
api_key = \"file:shared-secret\"
";
        // Reserved name `none` rejected.
        assert_eq!(
            upsert_api_engine(
                initial,
                &UpsertReflectApiInput {
                    name: "none",
                    base_url: "https://api.example.com/v1",
                    model: "m1",
                    json_schema: false,
                    replace: false,
                    set_api_key: false,
                }
            ),
            Err(ConfigError::InvalidStructure {
                reason: "name_reserved"
            })
        );

        // Adding a new engine whose name collides with `[embedding.online]`'s secret allocates a
        // fresh secret filename (`shared-secret-2`) instead of overwriting `shared-secret` (§11.2).
        let fresh_shared = upsert_api_engine(
            initial,
            &UpsertReflectApiInput {
                name: "shared-secret",
                base_url: "https://api.example.com/v1",
                model: "m1",
                json_schema: false,
                replace: false,
                set_api_key: true,
            },
        )
        .unwrap();
        assert_eq!(fresh_shared.secret_name.as_deref(), Some("shared-secret-2"));
        assert!(fresh_shared.secret_create_new);

        // Replacing an existing engine on the SAME origin whose secret is shared by
        // `[embedding.online]` (even with different ASCII case) STILL rejects with `key_in_use`.
        let shared_same_origin = format!(
            "{initial}\n[reflect.engines.shared_reflect]\nkind = \"openai-compatible\"\nbase_url = \"https://api.example.com/v1\"\nmodel = \"m1\"\napi_key = \"file:SHARED-SECRET\"\n"
        );
        assert_eq!(
            upsert_api_engine(
                &shared_same_origin,
                &UpsertReflectApiInput {
                    name: "shared_reflect",
                    base_url: "https://api.example.com/v2",
                    model: "m2",
                    json_schema: false,
                    replace: true,
                    set_api_key: true,
                }
            ),
            Err(ConfigError::InvalidStructure {
                reason: "key_in_use"
            })
        );

        // Create `api` with key.
        let added = upsert_api_engine(
            initial,
            &UpsertReflectApiInput {
                name: "api",
                base_url: "https://api.example.com/v1",
                model: "gpt-5",
                json_schema: true,
                replace: false,
                set_api_key: true,
            },
        )
        .unwrap();
        assert_eq!(added.secret_name.as_deref(), Some("api"));
        assert_eq!(added.engine.api_key_name.as_deref(), Some("api"));
        assert!(added.engine.json_schema);
        assert!(added.config_text.contains("# keep comment"));

        // Duplicate without `--replace` -> `engine_exists`.
        assert_eq!(
            upsert_api_engine(
                &added.config_text,
                &UpsertReflectApiInput {
                    name: "api",
                    base_url: "https://api.example.com/v1",
                    model: "gpt-5",
                    json_schema: false,
                    replace: false,
                    set_api_key: false,
                }
            ),
            Err(ConfigError::InvalidStructure {
                reason: "engine_exists"
            })
        );

        // Replace same origin without `--key-stdin` keeps existing `api_key` ref.
        let same_origin = upsert_api_engine(
            &added.config_text,
            &UpsertReflectApiInput {
                name: "api",
                base_url: "https://api.example.com/v2",
                model: "gpt-5-mini",
                json_schema: false,
                replace: true,
                set_api_key: false,
            },
        )
        .unwrap();
        assert_eq!(same_origin.secret_name, None);
        assert_eq!(same_origin.engine.api_key_name.as_deref(), Some("api"));
        assert!(!same_origin.engine.json_schema);

        // Replace different host without `--key-stdin` -> `key_required`.
        assert_eq!(
            upsert_api_engine(
                &same_origin.config_text,
                &UpsertReflectApiInput {
                    name: "api",
                    base_url: "https://other.example.com/v1",
                    model: "gpt-5-mini",
                    json_schema: false,
                    replace: true,
                    set_api_key: false,
                }
            ),
            Err(ConfigError::InvalidStructure {
                reason: "key_required"
            })
        );
    }

    #[cfg(unix)]
    #[test]
    fn upsert_local_agent_repairs_missing_program_with_detected_and_keeps_executable_program() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::Builder::new()
            .prefix("sbrfix2")
            .tempdir_in("/tmp")
            .unwrap();
        let old_prog = tmp.path().join("old-claude");
        let new_prog = tmp.path().join("new-claude");
        std::fs::write(&old_prog, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::write(&new_prog, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&old_prog, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::set_permissions(&new_prog, std::fs::Permissions::from_mode(0o700)).unwrap();

        let initial = format!(
            "version = 1\n\n[reflect.engines.claude-code]\nkind = \"claude-code\"\nprogram = \"{}\"\nmodel = \"sonnet\"\n",
            old_prog.display()
        );

        // When configured program is still executable, keep it even if another binary is detected.
        let kept = upsert_local_agent(
            &initial,
            ReflectEngineKind::ClaudeCode,
            None,
            Some("opus"),
            Some(new_prog.to_str().unwrap()),
        )
        .unwrap();
        match kept.engine {
            ReflectEngineConfig::ClaudeCode(cfg) => {
                assert_eq!(cfg.program, old_prog.to_str().unwrap());
                assert_eq!(cfg.model.as_deref(), Some("opus"));
            }
            other => panic!("unexpected engine: {other:?}"),
        }

        // Remove executable bit on old_prog -> now non-executable; switches to detected new_prog.
        std::fs::set_permissions(&old_prog, std::fs::Permissions::from_mode(0o600)).unwrap();
        let repaired_nonexec = upsert_local_agent(
            &initial,
            ReflectEngineKind::ClaudeCode,
            None,
            Some("sonnet"),
            Some(new_prog.to_str().unwrap()),
        )
        .unwrap();
        match repaired_nonexec.engine {
            ReflectEngineConfig::ClaudeCode(cfg) => {
                assert_eq!(cfg.program, new_prog.to_str().unwrap());
                assert_eq!(cfg.model.as_deref(), Some("sonnet"));
            }
            other => panic!("unexpected engine: {other:?}"),
        }

        // Delete old_prog completely -> switches to detected new_prog.
        std::fs::remove_file(&old_prog).unwrap();
        let repaired_missing = upsert_local_agent(
            &initial,
            ReflectEngineKind::ClaudeCode,
            None,
            Some("sonnet"),
            Some(new_prog.to_str().unwrap()),
        )
        .unwrap();
        match repaired_missing.engine {
            ReflectEngineConfig::ClaudeCode(cfg) => {
                assert_eq!(cfg.program, new_prog.to_str().unwrap());
            }
            other => panic!("unexpected engine: {other:?}"),
        }
    }

    #[test]
    fn avoid_colliding_file_names_ascii_case_insensitive() {
        let text = "version=1\n[embedding.online]\nkind='openai-compatible'\nbase_url='https://embedding.example/v1'\nmodel='m'\ndimensions=256\napi_key='file:API'\n";
        let result = upsert_api_engine(
            text,
            &UpsertReflectApiInput {
                name: "api",
                base_url: "https://chat.example/v1",
                model: "chat",
                json_schema: false,
                replace: false,
                set_api_key: true,
            },
        )
        .unwrap();
        assert_ne!(
            result.secret_name.as_deref(),
            Some("api"),
            "new engine must not collide case-insensitively with file:API"
        );
        assert_eq!(result.secret_name.as_deref(), Some("api-2"));
        assert!(result.secret_create_new);

        // Same-origin replace on an engine that shares `file:api` with `[embedding.online]`'s
        // `file:API` must still reject with `key_in_use`.
        let shared = format!(
            "{text}\n[reflect.engines.api]\nkind='openai-compatible'\nbase_url='https://chat.example/v1'\nmodel='chat'\napi_key='file:api'\n"
        );
        let err = upsert_api_engine(
            &shared,
            &UpsertReflectApiInput {
                name: "api",
                base_url: "https://chat.example/v2",
                model: "chat",
                json_schema: false,
                replace: true,
                set_api_key: true,
            },
        );
        assert!(matches!(
            err,
            Err(ConfigError::InvalidStructure {
                reason: "key_in_use"
            })
        ));
    }

    #[test]
    fn changed_origin_does_not_reuse_live_file() {
        let text = "version=1\n[reflect]\ncodex='api'\n[reflect.engines.api]\nkind='openai-compatible'\nbase_url='https://old.example/v1'\nmodel='chat'\napi_key='file:api'\n";
        let result = upsert_api_engine(
            text,
            &UpsertReflectApiInput {
                name: "api",
                base_url: "https://new.example/v1",
                model: "chat",
                json_schema: false,
                replace: true,
                set_api_key: true,
            },
        )
        .unwrap();
        assert_ne!(
            result.secret_name.as_deref(),
            Some("api"),
            "same file name for old and new origins"
        );
        assert_eq!(result.secret_name.as_deref(), Some("api-2"));
        assert_eq!(result.replaced_secret_name.as_deref(), Some("api"));
    }

    #[test]
    fn self_case_change_disk_collision_and_auto_engine_naming_are_ascii_ci() {
        // 1. Engine `api` referencing `file:API` can re-save its own key on the SAME origin.
        let own_upper = "version = 1\n[reflect]\ncodex = \"api\"\n[reflect.engines.api]\nkind = \"openai-compatible\"\nbase_url = \"https://old.example/v1\"\nmodel = \"chat\"\napi_key = \"file:API\"\n";
        let same_origin = upsert_api_engine(
            own_upper,
            &UpsertReflectApiInput {
                name: "api",
                base_url: "https://old.example/v2",
                model: "chat-2",
                json_schema: false,
                replace: true,
                set_api_key: true,
            },
        )
        .unwrap();
        assert_eq!(same_origin.secret_name.as_deref(), Some("API"));
        assert_eq!(same_origin.replaced_secret_name, None);

        // 2. Origin change skips `api` (CI match against `API`), `api-2` (CI match against disk
        //    file `API-2`), and picks `api-3`.
        let tmp = tempfile::Builder::new()
            .prefix("sbrcfg")
            .tempdir_in("/tmp")
            .unwrap();
        let secrets_dir = tmp.path().join("secrets");
        std::fs::create_dir_all(&secrets_dir).unwrap();
        std::fs::write(secrets_dir.join("API"), b"old-key").unwrap();
        std::fs::write(secrets_dir.join("API-2"), b"existing-file").unwrap();

        let rotated = upsert_api_engine_with_secrets_dir(
            own_upper,
            &UpsertReflectApiInput {
                name: "api",
                base_url: "https://new.example/v1",
                model: "chat-2",
                json_schema: false,
                replace: true,
                set_api_key: true,
            },
            Some(&secrets_dir),
        )
        .unwrap();
        assert_eq!(rotated.secret_name.as_deref(), Some("api-3"));
        assert_eq!(rotated.replaced_secret_name.as_deref(), Some("API"));

        // 3. Auto engine naming for local agent skips uppercase `CLAUDE-CODE`.
        let upper_existing = "version = 1\n[reflect.engines.CLAUDE-CODE]\nkind = \"openai-compatible\"\nbase_url = \"https://chat.example/v1\"\nmodel = \"m\"\n";
        let local = upsert_local_agent(
            upper_existing,
            ReflectEngineKind::ClaudeCode,
            Some("/usr/local/bin/claude"),
            None,
            None,
        )
        .unwrap();
        assert_eq!(local.engine.name(), "claude-code-2");
    }
}
