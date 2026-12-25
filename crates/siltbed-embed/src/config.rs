//! Pure-text parsing and comment-preserving editing for `[retrieval]` and `[embedding.*]` in
//! `config.toml`.

use thiserror::Error;
use toml_edit::{DocumentMut, Item, Table, TableLike, value};

use crate::catalog::{self, BuiltinModel};

const SUPPORTED_CONFIG_VERSION: i64 = 1;
const DEFAULT_BUILTIN_PROFILE: &str = "local";

/// Effective embedding selection decoded from `config.toml`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EmbeddingChoice {
    Off,
    Builtin(&'static BuiltinModel),
    Invalid { reason: &'static str },
}

/// Failure when editing `config.toml` text.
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

    let Some(kind) = profile.get("kind").and_then(Item::as_str) else {
        return EmbeddingChoice::Invalid {
            reason: "missing_kind",
        };
    };
    if kind != "builtin" {
        return EmbeddingChoice::Invalid {
            reason: "unsupported_kind",
        };
    }

    let Some(model_name) = profile.get("model").and_then(Item::as_str) else {
        return EmbeddingChoice::Invalid {
            reason: "missing_model",
        };
    };
    match catalog::find(model_name) {
        Some(model) => EmbeddingChoice::Builtin(model),
        None => EmbeddingChoice::Invalid {
            reason: "unknown_model",
        },
    }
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
                "version = 1\n[retrieval]\nembedding = \"local\"\n[embedding.local]\nkind = \"openai-compatible\"\nmodel = \"x\"\n",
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
    fn with_builtin_and_with_off_preserve_comments_and_unrelated_keys() {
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
";

        let enabled = with_builtin(initial, e5).unwrap();
        assert_eq!(parse(&enabled), EmbeddingChoice::Builtin(e5));
        assert!(enabled.contains("# user header comment"));
        assert!(enabled.contains("# keep inline comment"));
        assert!(enabled.contains("# retrieval note"));
        assert!(enabled.contains("top_k = 20"));
        assert!(enabled.contains("[embedding.my-api]"));
        assert!(enabled.contains("base_url = \"https://api.example.com/v1\""));

        let switched = with_builtin(&enabled, qwen).unwrap();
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
}
