//! Serde implementations for domain types defined elsewhere in `siltbed-core` and 32-byte hex hashes.

use std::fmt::Write as _;

use serde::{Deserialize, Deserializer, Serialize, Serializer, de};

use crate::model::DomainError;
use crate::recall::{RecallInvalidReason, Snippet};
use crate::trust::WriteActor;

/// Serialize `[u8; 32]` as a 64-character lowercase hex string.
pub fn encode_hex32(bytes: &[u8; 32]) -> String {
    let mut out = String::with_capacity(64);
    for b in bytes {
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

/// Decode a 64-character hex string into `[u8; 32]`.
pub fn decode_hex32(s: &str) -> Result<[u8; 32], &'static str> {
    let raw = s.as_bytes();
    if raw.len() != 64 {
        return Err("expected 64-character hex string");
    }
    let mut out = [0u8; 32];
    for (i, slot) in out.iter_mut().enumerate() {
        let hi = hex_nibble(*raw.get(i * 2).ok_or("invalid hex length")?)
            .ok_or("invalid hex character")?;
        let lo = hex_nibble(*raw.get(i * 2 + 1).ok_or("invalid hex length")?)
            .ok_or("invalid hex character")?;
        *slot = (hi << 4) | lo;
    }
    Ok(out)
}

const fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

pub mod hex32 {
    use super::{Deserialize, Deserializer, Serializer, de, decode_hex32, encode_hex32};

    pub fn serialize<S: Serializer>(bytes: &[u8; 32], serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&encode_hex32(bytes))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<[u8; 32], D::Error> {
        let s = String::deserialize(deserializer)?;
        decode_hex32(&s).map_err(de::Error::custom)
    }
}

impl Serialize for WriteActor {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for WriteActor {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        match s.as_str() {
            "human" => Ok(Self::Human),
            "agent" => Ok(Self::Agent),
            _ => Err(de::Error::custom("invalid write actor")),
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum RecallInvalidReasonWire {
    TooManyQueries,
    QueryTooLong,
    InvalidLimit,
    InvalidCursor,
    CursorQueryMismatch,
}

impl Serialize for RecallInvalidReason {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let wire = match self {
            Self::TooManyQueries => RecallInvalidReasonWire::TooManyQueries,
            Self::QueryTooLong => RecallInvalidReasonWire::QueryTooLong,
            Self::InvalidLimit => RecallInvalidReasonWire::InvalidLimit,
            Self::InvalidCursor => RecallInvalidReasonWire::InvalidCursor,
            Self::CursorQueryMismatch => RecallInvalidReasonWire::CursorQueryMismatch,
        };
        wire.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for RecallInvalidReason {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Ok(match RecallInvalidReasonWire::deserialize(deserializer)? {
            RecallInvalidReasonWire::TooManyQueries => Self::TooManyQueries,
            RecallInvalidReasonWire::QueryTooLong => Self::QueryTooLong,
            RecallInvalidReasonWire::InvalidLimit => Self::InvalidLimit,
            RecallInvalidReasonWire::InvalidCursor => Self::InvalidCursor,
            RecallInvalidReasonWire::CursorQueryMismatch => Self::CursorQueryMismatch,
        })
    }
}

#[derive(Serialize, Deserialize)]
struct SnippetWire {
    text: String,
    char_start: usize,
    char_end: usize,
}

impl Serialize for Snippet {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        SnippetWire {
            text: self.text.clone(),
            char_start: self.char_start,
            char_end: self.char_end,
        }
        .serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for Snippet {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let wire = SnippetWire::deserialize(deserializer)?;
        Ok(Self {
            text: wire.text,
            char_start: wire.char_start,
            char_end: wire.char_end,
        })
    }
}

const KNOWN_DOMAIN_ERROR_FIELDS: &[&str] = &[
    "title",
    "body",
    "quote",
    "topic_key",
    "reason",
    "provider",
    "native_session_id",
    "git_branch",
    "refs",
    "idempotency_key",
    "memory_id",
    "version_id",
    "project_id",
    "locator",
];

/// A name missing from its list must not make the client drop the whole response, which may report
/// a deletion that did happen.
fn intern(name: &str, known: &[&'static str]) -> &'static str {
    known
        .iter()
        .copied()
        .find(|&known| known == name)
        .unwrap_or("unknown")
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "outcome", content = "detail", rename_all = "snake_case")]
enum DomainErrorWire {
    InvalidValidInterval { valid_from: i64, valid_to: i64 },
    GlobalWithProjectId,
    ProjectMissingProjectId,
    HandoffMissingExpiry,
    EmptyTitle,
    TitleContainsControlChar,
    ContainsNul { field: String },
    InvalidIdentifier { field: String },
    TitleTooLong { actual: usize, limit: usize },
    BodyTooLong { actual: usize, limit: usize },
    ReasonTooLong { actual: usize, limit: usize },
    QuoteTooLong { actual: usize, limit: usize },
    TooManyRefs { actual: usize, limit: usize },
    InvalidConfidence,
    EmptyTopicKey,
}

impl Serialize for DomainError {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let wire = match *self {
            Self::InvalidValidInterval {
                valid_from,
                valid_to,
            } => DomainErrorWire::InvalidValidInterval {
                valid_from,
                valid_to,
            },
            Self::GlobalWithProjectId => DomainErrorWire::GlobalWithProjectId,
            Self::ProjectMissingProjectId => DomainErrorWire::ProjectMissingProjectId,
            Self::HandoffMissingExpiry => DomainErrorWire::HandoffMissingExpiry,
            Self::EmptyTitle => DomainErrorWire::EmptyTitle,
            Self::TitleContainsControlChar => DomainErrorWire::TitleContainsControlChar,
            Self::ContainsNul { field } => DomainErrorWire::ContainsNul {
                field: field.to_string(),
            },
            Self::InvalidIdentifier { field } => DomainErrorWire::InvalidIdentifier {
                field: field.to_string(),
            },
            Self::TitleTooLong { actual, limit } => DomainErrorWire::TitleTooLong { actual, limit },
            Self::BodyTooLong { actual, limit } => DomainErrorWire::BodyTooLong { actual, limit },
            Self::ReasonTooLong { actual, limit } => {
                DomainErrorWire::ReasonTooLong { actual, limit }
            }
            Self::QuoteTooLong { actual, limit } => DomainErrorWire::QuoteTooLong { actual, limit },
            Self::TooManyRefs { actual, limit } => DomainErrorWire::TooManyRefs { actual, limit },
            Self::InvalidConfidence => DomainErrorWire::InvalidConfidence,
            Self::EmptyTopicKey => DomainErrorWire::EmptyTopicKey,
        };
        wire.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for DomainError {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Ok(match DomainErrorWire::deserialize(deserializer)? {
            DomainErrorWire::InvalidValidInterval {
                valid_from,
                valid_to,
            } => Self::InvalidValidInterval {
                valid_from,
                valid_to,
            },
            DomainErrorWire::GlobalWithProjectId => Self::GlobalWithProjectId,
            DomainErrorWire::ProjectMissingProjectId => Self::ProjectMissingProjectId,
            DomainErrorWire::HandoffMissingExpiry => Self::HandoffMissingExpiry,
            DomainErrorWire::EmptyTitle => Self::EmptyTitle,
            DomainErrorWire::TitleContainsControlChar => Self::TitleContainsControlChar,
            DomainErrorWire::ContainsNul { field } => Self::ContainsNul {
                field: intern(&field, KNOWN_DOMAIN_ERROR_FIELDS),
            },
            DomainErrorWire::InvalidIdentifier { field } => Self::InvalidIdentifier {
                field: intern(&field, KNOWN_DOMAIN_ERROR_FIELDS),
            },
            DomainErrorWire::TitleTooLong { actual, limit } => Self::TitleTooLong { actual, limit },
            DomainErrorWire::BodyTooLong { actual, limit } => Self::BodyTooLong { actual, limit },
            DomainErrorWire::ReasonTooLong { actual, limit } => {
                Self::ReasonTooLong { actual, limit }
            }
            DomainErrorWire::QuoteTooLong { actual, limit } => Self::QuoteTooLong { actual, limit },
            DomainErrorWire::TooManyRefs { actual, limit } => Self::TooManyRefs { actual, limit },
            DomainErrorWire::InvalidConfidence => Self::InvalidConfidence,
            DomainErrorWire::EmptyTopicKey => Self::EmptyTopicKey,
        })
    }
}

pub(crate) fn intern_cleanup_reason(reason: &str) -> &'static str {
    const KNOWN_REASONS: &[&str] = &[
        "nothing_pending",
        "not_reported",
        "cleanup_check_failed",
        "new_backup_not_created",
        "previous_steps_incomplete",
        "backup_delete_failed",
        "injected_failure",
        "wal_checkpoint_busy",
        "source_corrupt",
        "sqlite_too_old",
        "unsupported_schema_version",
        "random_failed",
        "redaction_failed",
        "corrupt_data",
        "wal_mode_failed",
        "index_mismatch",
        "invalid_index_path",
        "index_read_only",
        "vector_store_error",
        "store_corrupt",
        "store_missing",
        "store_already_exists",
        "unsafe_path",
        "invalid_timestamp",
        "io_error",
        "sqlite_busy",
        "sqlite_error",
    ];
    intern(reason, KNOWN_REASONS)
}
