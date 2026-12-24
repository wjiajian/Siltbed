//! Reads the prompts that T3 Code recorded from its database (§3.12, `VENDOR_FORMATS` §4).
//!
//! The database belongs to T3 Code, which may be writing to it. It is opened read-only, and every
//! query reads raw columns into memory and ends its statement/transaction before JSON parsing so
//! that T3 Code can always truncate its WAL.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt;
use std::marker::PhantomData;
use std::path::Path;

use rusqlite::{Connection, ErrorCode, OpenFlags, Row, ffi, params};
use serde::de::value::MapAccessDeserializer;
use serde::de::{DeserializeOwned, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer};
use serde_json::json;
use siltbed_core::model::is_valid_native_session_id;
use siltbed_core::t3::{T3Message, T3Session, T3Sessions};
use siltbed_core::time::{format_utc_ms, parse_rfc3339_ms};
use thiserror::Error;

use crate::assert_sqlite_version;

const BUSY_TIMEOUT_MS: i64 = 50;
/// How much of the prompts of one session (or of all sessions) is held in memory.
pub(crate) const MAX_SESSION_BYTES: usize = 64 << 20;
/// Fixed per-row overhead charged against [`MAX_SESSION_BYTES`] so millions of tiny rows hit the
/// budget even when their columns are empty.
const ROW_OVERHEAD_BYTES: usize = 64;

const THREADS_SQL: &str = "
SELECT
    CASE WHEN octet_length(t.thread_id) <= ?1 THEN t.thread_id END,
    CASE WHEN octet_length(t.title) <= ?1 THEN t.title END,
    CASE WHEN octet_length(p.workspace_root) <= ?1 THEN p.workspace_root END,
    CASE WHEN octet_length(t.created_at) <= ?1 THEN t.created_at END,
    CASE WHEN octet_length(t.active_provider_thread_id) <= ?1 THEN t.active_provider_thread_id END,
    CASE WHEN octet_length(t.payload_json) <= ?1 THEN t.payload_json END,
    COALESCE(octet_length(t.thread_id), 0)
        + COALESCE(octet_length(t.title), 0)
        + COALESCE(octet_length(p.workspace_root), 0)
        + COALESCE(octet_length(t.created_at), 0)
        + COALESCE(octet_length(t.active_provider_thread_id), 0)
        + COALESCE(octet_length(t.payload_json), 0)
FROM orchestration_v2_projection_threads t
LEFT JOIN projection_projects p ON p.project_id = t.project_id
";

const PROVIDER_THREADS_SQL: &str = "
SELECT
    CASE WHEN octet_length(provider_thread_id) <= ?1 THEN provider_thread_id END,
    CASE WHEN octet_length(thread_id) <= ?1 THEN thread_id END,
    CASE WHEN octet_length(driver) <= ?1 THEN driver END,
    CASE WHEN octet_length(payload_json) <= ?1 THEN payload_json END,
    COALESCE(octet_length(provider_thread_id), 0)
        + COALESCE(octet_length(thread_id), 0)
        + COALESCE(octet_length(driver), 0)
        + COALESCE(octet_length(payload_json), 0)
FROM orchestration_v2_projection_provider_threads
WHERE thread_id IS NOT NULL
";

/// `?1` holds the thread IDs as a JSON array; `?2` caps any single materialized column in bytes so
/// oversized fields are never loaded into memory. Every user row of those threads is returned once
/// without SQL time filtering; timestamps are validated strictly in Rust.
pub(crate) const MESSAGES_SQL: &str = "
SELECT
    CASE WHEN octet_length(message_id) <= ?2 THEN message_id END,
    CASE WHEN octet_length(thread_id) <= ?2 THEN thread_id END,
    CASE WHEN octet_length(created_at) <= ?2 THEN created_at END,
    CASE WHEN octet_length(payload_json) <= ?2 THEN payload_json END,
    COALESCE(octet_length(message_id), 0)
        + COALESCE(octet_length(thread_id), 0)
        + COALESCE(octet_length(created_at), 0),
    COALESCE(octet_length(payload_json), 0)
FROM orchestration_v2_projection_messages
WHERE role = 'user'
  AND thread_id IN (SELECT value FROM json_each(?1))
";

/// Counts user messages in the session's threads (`?1` is a JSON array of thread IDs).
pub(crate) const MESSAGE_COUNT_SQL: &str = "
SELECT COUNT(*)
FROM orchestration_v2_projection_messages
WHERE role = 'user'
  AND thread_id IN (SELECT value FROM json_each(?1))
";

/// Why T3 Code's records are out of reach. Everything else works without them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum T3Unavailable {
    #[error("T3 Code is not installed")]
    NotInstalled,
    #[error("this version of T3 Code stores its data in an unknown way")]
    SchemaMismatch,
    #[error("the T3 Code database is busy")]
    Busy,
    #[error("the T3 Code database cannot be read")]
    Failed,
}

impl From<rusqlite::Error> for T3Unavailable {
    fn from(error: rusqlite::Error) -> Self {
        let (rusqlite::Error::SqliteFailure(error, _)
        | rusqlite::Error::SqlInputError { error, .. }) = error
        else {
            // A column holds a value of another type.
            return Self::SchemaMismatch;
        };
        match error.code {
            ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked => Self::Busy,
            // A table or a column does not exist.
            _ if error.extended_code.get() == ffi::SQLITE_ERROR => Self::SchemaMismatch,
            _ => Self::Failed,
        }
    }
}

/// Deserialization wrapper that only accepts JSON objects, preventing Serde from filling
/// structs from positional JSON arrays at top level or in nested fields.
struct JsonObject<T>(T);

impl<'de, T: Deserialize<'de>> Deserialize<'de> for JsonObject<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct ObjectVisitor<T>(PhantomData<T>);

        impl<'de, T: Deserialize<'de>> Visitor<'de> for ObjectVisitor<T> {
            type Value = JsonObject<T>;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a JSON object")
            }

            fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
                T::deserialize(MapAccessDeserializer::new(map)).map(JsonObject)
            }
        }

        deserializer.deserialize_map(ObjectVisitor(PhantomData))
    }
}

#[derive(Deserialize)]
struct ThreadPayload {
    #[serde(default)]
    lineage: Option<JsonObject<ThreadLineage>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ThreadLineage {
    #[serde(default)]
    parent_thread_id: Option<String>,
    #[serde(default)]
    relationship_to_parent: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ProviderThreadPayload {
    #[serde(default)]
    native_thread_ref: Option<JsonObject<NativeThreadRef>>,
}

/// A JSON field that distinguishes absent, non-string, and string values without failing the
/// enclosing object, so non-string fields on another agent's row can still be classified.
#[derive(Default)]
enum JsonText {
    #[default]
    Missing,
    NonText,
    Text(String),
}

impl JsonText {
    fn as_str(&self) -> Option<&str> {
        match self {
            Self::Text(s) => Some(s.as_str()),
            Self::Missing | Self::NonText => None,
        }
    }

    fn into_text(self) -> Option<String> {
        match self {
            Self::Text(s) => Some(s),
            Self::Missing | Self::NonText => None,
        }
    }
}

impl<'de> Deserialize<'de> for JsonText {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct TextVisitor;

        impl<'de> Visitor<'de> for TextVisitor {
            type Value = JsonText;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("any JSON value")
            }

            fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<Self::Value, E> {
                Ok(JsonText::Text(value.to_owned()))
            }

            fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
                Ok(JsonText::NonText)
            }

            fn visit_bool<E: serde::de::Error>(self, _: bool) -> Result<Self::Value, E> {
                Ok(JsonText::NonText)
            }

            fn visit_i64<E: serde::de::Error>(self, _: i64) -> Result<Self::Value, E> {
                Ok(JsonText::NonText)
            }

            fn visit_u64<E: serde::de::Error>(self, _: u64) -> Result<Self::Value, E> {
                Ok(JsonText::NonText)
            }

            fn visit_f64<E: serde::de::Error>(self, _: f64) -> Result<Self::Value, E> {
                Ok(JsonText::NonText)
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(JsonText::NonText)
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(JsonText::NonText)
            }
        }

        deserializer.deserialize_any(TextVisitor)
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct NativeThreadRef {
    #[serde(default)]
    driver: JsonText,
    #[serde(default)]
    native_id: JsonText,
    #[serde(default)]
    strength: JsonText,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct MessagePayload {
    created_by: String,
    creation_source: String,
    text: String,
    #[serde(default)]
    notification: Option<IgnoredAny>,
    #[serde(default)]
    delegated_completion: Option<IgnoredAny>,
}

/// An open T3 Code database (`statev2.sqlite`).
pub struct T3Reader {
    conn: Connection,
}

impl T3Reader {
    /// Open the database and check that it has the expected layout.
    pub fn open(path: &Path) -> Result<Self, T3Unavailable> {
        assert_sqlite_version().map_err(|_| T3Unavailable::Failed)?;
        if matches!(path.try_exists(), Ok(false)) {
            return Err(T3Unavailable::NotInstalled);
        }
        // Without `SQLITE_OPEN_URI`, so that no character in the path has a special meaning.
        let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let conn = Connection::open_with_flags(path, flags)?;
        conn.pragma_update(None, "query_only", "ON")?;
        conn.pragma_update(None, "busy_timeout", BUSY_TIMEOUT_MS)?;

        // SQLite looks up every table and column that a statement names when preparing it.
        for sql in [
            THREADS_SQL,
            PROVIDER_THREADS_SQL,
            MESSAGES_SQL,
            MESSAGE_COUNT_SQL,
        ] {
            conn.prepare_cached(sql)?;
        }
        Ok(Self { conn })
    }

    /// All sessions of supported agents that T3 Code runs, sorted by provider and ID, together
    /// with the shared list of threads whose session could not be determined.
    pub fn sessions(&self) -> Result<T3Sessions, T3Unavailable> {
        self.sessions_with_limit(MAX_SESSION_BYTES)
    }

    pub(crate) fn sessions_with_limit(&self, limit: usize) -> Result<T3Sessions, T3Unavailable> {
        let (raw_threads, raw_runs) = {
            let mut budget = ByteBudget::new(limit);
            let snapshot = self.conn.unchecked_transaction()?;
            let raw_threads = read_raw_threads(&snapshot, &mut budget)?;
            let raw_runs = read_raw_runs(&snapshot, &mut budget)?;
            (raw_threads, raw_runs)
        };
        let threads = parse_threads(raw_threads);
        let (runs, unplaced) = parse_runs(raw_runs);

        let mut by_session: BTreeMap<(&str, &str), BTreeSet<&str>> = BTreeMap::new();
        let mut by_thread: HashMap<(&str, &str), Vec<&Run>> = HashMap::new();
        for run in &runs {
            by_session
                .entry((run.provider, &run.native_session_id))
                .or_default()
                .insert(&run.thread_id);
            by_thread
                .entry((run.provider, &run.thread_id))
                .or_default()
                .push(run);
        }

        // Precompute each thread's resolved session once so many subagent sessions pointing to a
        // parent thread with many runs never re-scan that parent's runs.
        let session_by_thread: HashMap<(&str, &str), &str> = by_thread
            .into_iter()
            .filter_map(|((provider, thread_id), thread_runs)| {
                let thread = threads.get(thread_id)?;
                let session_id = session_of(thread, &thread_runs)?;
                Some(((provider, thread_id), session_id))
            })
            .collect();

        let sessions = by_session
            .into_iter()
            .map(|((provider, id), thread_ids)| {
                let mut own: Vec<&Thread> = thread_ids
                    .iter()
                    .filter_map(|thread_id| threads.get(*thread_id))
                    .collect();
                own.sort_by(|a, b| (&b.created_at, &b.id).cmp(&(&a.created_at, &a.id)));
                let newest = own.first();
                let parent = own
                    .iter()
                    .filter_map(|thread| {
                        session_by_thread
                            .get(&(provider, thread.parent_id.as_deref()?))
                            .copied()
                    })
                    .find(|parent| *parent != id);
                T3Session {
                    provider: provider.to_string(),
                    native_session_id: id.to_string(),
                    title: newest.and_then(|thread| thread.title.clone()),
                    workspace_root: newest.and_then(|thread| thread.workspace_root.clone()),
                    parent_native_session_id: parent.map(str::to_string),
                    thread_ids: thread_ids.into_iter().map(str::to_string).collect(),
                }
            })
            .collect();
        Ok(T3Sessions {
            sessions,
            unplaced_thread_ids: unplaced.into_iter().collect(),
        })
    }

    /// All user prompts recorded for the `own` sessions (e.g. a session and its fork ancestors),
    /// plus any unplaced threads from `sessions`, sorted by time.
    ///
    /// Every row is returned once, also if its ID is not the only one of its kind or if a thread
    /// appears in multiple sessions or both `own` and `unplaced_thread_ids`. What cannot be read
    /// of a row is left out, but not the row: one that is missing would make another one look like
    /// the only match. Prompts that belong only to an unplaced thread have nothing but an ID and a
    /// time (a thread in both `own` and unplaced counts as `own`), and if there is more than
    /// [`MAX_SESSION_BYTES`] to read, a single one without either stands for them all.
    pub fn messages(
        &self,
        sessions: &T3Sessions,
        own: &[&T3Session],
    ) -> Result<Vec<T3Message>, T3Unavailable> {
        self.messages_with_limit(sessions, own, MAX_SESSION_BYTES)
    }

    pub(crate) fn messages_with_limit(
        &self,
        sessions: &T3Sessions,
        own: &[&T3Session],
        limit: usize,
    ) -> Result<Vec<T3Message>, T3Unavailable> {
        let own_threads: HashSet<&str> = own
            .iter()
            .flat_map(|session| session.thread_ids.iter().map(String::as_str))
            .collect();
        let all_threads = thread_list(&own_threads, &sessions.unplaced_thread_ids);
        let raw_rows = {
            let mut budget = ByteBudget::new(limit);
            let mut statement = self.conn.prepare_cached(MESSAGES_SQL)?;
            let mut rows = statement.query(params![all_threads, budget.max_field_bytes()])?;
            let mut out = Vec::new();
            while let Some(row) = rows.next()? {
                let is_own = row
                    .get_ref(1)?
                    .as_str()
                    .is_ok_and(|thread_id| own_threads.contains(thread_id));
                let meta_bytes = column_bytes(row, 4)?;
                let row_bytes = if is_own {
                    meta_bytes.saturating_add(column_bytes(row, 5)?)
                } else {
                    meta_bytes
                };
                if !budget.charge_row(row_bytes) {
                    return Ok(vec![T3Message::unreadable(String::new(), None)]);
                }
                let payload = if is_own { text(row, 3)? } else { None };
                out.push((text(row, 0)?, text(row, 2)?, payload));
            }
            out
        };

        let mut messages: Vec<T3Message> = raw_rows
            .into_iter()
            .map(|(id, created_at, payload)| {
                let created_at = created_at.as_deref().and_then(parse_strict_utc_ms);
                parse_message(id.unwrap_or_default(), created_at, payload.as_deref())
            })
            .collect();
        messages.sort_by(|a, b| {
            let key = |m: &T3Message| (m.created_at, m.is_notification);
            key(a)
                .cmp(&key(b))
                .then_with(|| a.message_id.cmp(&b.message_id))
                .then_with(|| a.created_by.cmp(&b.created_by))
                .then_with(|| a.creation_source.cmp(&b.creation_source))
                .then_with(|| a.text.cmp(&b.text))
        });
        Ok(messages)
    }

    /// How many user prompts are recorded for `own` sessions plus unplaced threads.
    pub fn message_count(
        &self,
        sessions: &T3Sessions,
        own: &[&T3Session],
    ) -> Result<u64, T3Unavailable> {
        let own_threads: HashSet<&str> = own
            .iter()
            .flat_map(|session| session.thread_ids.iter().map(String::as_str))
            .collect();
        let all_threads = thread_list(&own_threads, &sessions.unplaced_thread_ids);
        let mut statement = self.conn.prepare_cached(MESSAGE_COUNT_SQL)?;
        let count: i64 = statement.query_row(params![all_threads], |row| row.get(0))?;
        u64::try_from(count).map_err(|_| T3Unavailable::SchemaMismatch)
    }

    #[cfg(test)]
    pub(crate) fn connection(&self) -> &Connection {
        &self.conn
    }
}

/// Tracks the byte budget of one `sessions()` or `messages()` read (§3.12).
struct ByteBudget {
    remaining: usize,
}

impl ByteBudget {
    const fn new(limit: usize) -> Self {
        Self { remaining: limit }
    }

    /// Maximum raw byte length a single column could have and still fit in the remaining budget
    /// after charging [`ROW_OVERHEAD_BYTES`].
    fn max_field_bytes(&self) -> i64 {
        i64::try_from(self.remaining.saturating_sub(ROW_OVERHEAD_BYTES)).unwrap_or(i64::MAX)
    }

    /// Charge one row's raw column bytes plus [`ROW_OVERHEAD_BYTES`]. Returns `false` if over
    /// budget.
    fn charge_row(&mut self, column_bytes: usize) -> bool {
        let Some(cost) = column_bytes.checked_add(ROW_OVERHEAD_BYTES) else {
            return false;
        };
        let Some(rest) = self.remaining.checked_sub(cost) else {
            return false;
        };
        self.remaining = rest;
        true
    }
}

struct RawThread {
    id: String,
    title: Option<String>,
    workspace_root: Option<String>,
    created_at: Option<String>,
    active_run_id: Option<String>,
    payload_json: Option<String>,
}

struct RawRun {
    id: Option<String>,
    thread_id: String,
    driver: Option<String>,
    payload_json: Option<String>,
}

/// A thread of T3 Code.
struct Thread {
    id: String,
    title: Option<String>,
    workspace_root: Option<String>,
    created_at: Option<String>,
    active_run_id: Option<String>,
    /// The thread that started this one as its subagent.
    parent_id: Option<String>,
}

/// The use of an agent's session by a thread. A thread may move on to another session.
struct Run {
    id: Option<String>,
    thread_id: String,
    provider: &'static str,
    native_session_id: String,
}

/// The text in a column, unless it holds something else.
fn text(row: &Row<'_>, column: usize) -> rusqlite::Result<Option<String>> {
    Ok(row.get_ref(column)?.as_str().ok().map(str::to_string))
}

/// Raw byte length computed by SQLite `octet_length()`; any negative or out-of-range value fails
/// closed by returning `usize::MAX`.
fn column_bytes(row: &Row<'_>, column: usize) -> rusqlite::Result<usize> {
    let raw: i64 = row.get(column)?;
    Ok(usize::try_from(raw).unwrap_or(usize::MAX))
}

/// The unique threads whose prompts matter to `own_threads` plus `unplaced`, as a JSON array.
fn thread_list(own_threads: &HashSet<&str>, unplaced: &[String]) -> String {
    let mut seen: HashSet<&str> = HashSet::with_capacity(own_threads.len() + unplaced.len());
    let mut ids: Vec<&str> = Vec::with_capacity(own_threads.len() + unplaced.len());
    for &id in own_threads {
        if seen.insert(id) {
            ids.push(id);
        }
    }
    for id in unplaced {
        if seen.insert(id.as_str()) {
            ids.push(id.as_str());
        }
    }
    json!(ids).to_string()
}

fn read_raw_threads(
    conn: &Connection,
    budget: &mut ByteBudget,
) -> Result<Vec<RawThread>, T3Unavailable> {
    let mut statement = conn.prepare_cached(THREADS_SQL)?;
    let mut rows = statement.query(params![budget.max_field_bytes()])?;
    let mut out = Vec::new();
    while let Some(row) = rows.next()? {
        if !budget.charge_row(column_bytes(row, 6)?) {
            return Err(T3Unavailable::Failed);
        }
        out.push(RawThread {
            id: row.get(0)?,
            title: text(row, 1)?,
            workspace_root: text(row, 2)?,
            created_at: text(row, 3)?,
            active_run_id: text(row, 4)?,
            payload_json: text(row, 5)?,
        });
    }
    Ok(out)
}

fn read_raw_runs(conn: &Connection, budget: &mut ByteBudget) -> Result<Vec<RawRun>, T3Unavailable> {
    let mut statement = conn.prepare_cached(PROVIDER_THREADS_SQL)?;
    let mut rows = statement.query(params![budget.max_field_bytes()])?;
    let mut out = Vec::new();
    while let Some(row) = rows.next()? {
        if !budget.charge_row(column_bytes(row, 4)?) {
            return Err(T3Unavailable::Failed);
        }
        out.push(RawRun {
            id: text(row, 0)?,
            thread_id: row.get(1)?,
            driver: text(row, 2)?,
            payload_json: text(row, 3)?,
        });
    }
    Ok(out)
}

fn parse_threads(raw: Vec<RawThread>) -> HashMap<String, Thread> {
    let not_blank = |text: &String| !text.trim().is_empty();
    let mut out = HashMap::with_capacity(raw.len());
    for row in raw {
        let Some(payload) = parse_object::<ThreadPayload>(row.payload_json.as_deref()) else {
            continue;
        };
        let parent_id = payload.lineage.and_then(|JsonObject(lineage)| {
            (lineage.relationship_to_parent.as_deref() == Some("subagent"))
                .then_some(lineage.parent_thread_id)
                .flatten()
                .filter(not_blank)
        });
        let id = row.id;
        out.insert(
            id.clone(),
            Thread {
                id,
                title: row.title.filter(not_blank),
                workspace_root: row.workspace_root.filter(not_blank),
                created_at: row.created_at,
                active_run_id: row.active_run_id,
                parent_id,
            },
        );
    }
    out
}

fn is_readable_token(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Driver {
    Supported(&'static str),
    Other,
    Unreadable,
}

fn classify_driver(raw: Option<&str>) -> Driver {
    let Some(raw) = raw.filter(|s| is_readable_token(s)) else {
        return Driver::Unreadable;
    };
    match raw {
        "claudeAgent" => Driver::Supported("claude_code"),
        "codex" => Driver::Supported("codex"),
        "antigravity" => Driver::Supported("antigravity"),
        _ if raw.eq_ignore_ascii_case("claudeAgent")
            || raw.eq_ignore_ascii_case("codex")
            || raw.eq_ignore_ascii_case("antigravity") =>
        {
            Driver::Unreadable
        }
        _ => Driver::Other,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Strength {
    Strong,
    Other,
    Unreadable,
}

fn classify_strength(raw: Option<&str>) -> Strength {
    let Some(raw) = raw.filter(|s| is_readable_token(s)) else {
        return Strength::Unreadable;
    };
    if raw == "strong" {
        Strength::Strong
    } else if raw.eq_ignore_ascii_case("strong") {
        Strength::Unreadable
    } else {
        Strength::Other
    }
}

/// Every use of a session of a supported agent, and the threads that may have used one, too: what
/// T3 Code notes about them cannot be read, or it contradicts itself.
fn parse_runs(raw: Vec<RawRun>) -> (Vec<Run>, BTreeSet<String>) {
    let mut runs = Vec::new();
    let mut unplaced = BTreeSet::new();
    for row in raw {
        let col_driver = classify_driver(row.driver.as_deref());
        let payload = parse_object::<ProviderThreadPayload>(row.payload_json.as_deref());
        let native_ref = match payload.map(|payload| payload.native_thread_ref) {
            Some(Some(JsonObject(native_ref))) => native_ref,
            // It has not used any session.
            Some(None) => continue,
            None => {
                if col_driver != Driver::Other {
                    unplaced.insert(row.thread_id);
                }
                continue;
            }
        };
        let ref_driver = classify_driver(native_ref.driver.as_str());
        if col_driver == Driver::Other && ref_driver == Driver::Other {
            continue;
        }
        let strength = classify_strength(native_ref.strength.as_str());
        // Another readable strength means that the ID is a guess of T3 Code.
        if strength == Strength::Other {
            continue;
        }
        let native_id = native_ref
            .native_id
            .into_text()
            .filter(|id| is_valid_native_session_id(id));
        match (col_driver, ref_driver, strength, native_id) {
            (
                Driver::Supported(col_provider),
                Driver::Supported(ref_provider),
                Strength::Strong,
                Some(native_session_id),
            ) if col_provider == ref_provider => {
                runs.push(Run {
                    id: row.id,
                    thread_id: row.thread_id,
                    provider: col_provider,
                    native_session_id,
                });
            }
            _ => {
                unplaced.insert(row.thread_id);
            }
        }
    }
    (runs, unplaced)
}

/// The session that `thread` uses, or the current one if it has used several.
fn session_of<'a>(thread: &Thread, runs: &[&'a Run]) -> Option<&'a str> {
    let first = runs.first()?;
    let is_same = |run: &&Run| run.native_session_id == first.native_session_id;
    let run = if runs.iter().all(is_same) {
        Some(first)
    } else {
        runs.iter()
            .find(|run| run.id.is_some() && run.id == thread.active_run_id)
    };
    run.map(|run| run.native_session_id.as_str())
}

/// Read a JSON object whose known fields each occur once and have the expected type.
fn parse_object<T: DeserializeOwned>(json: Option<&str>) -> Option<T> {
    serde_json::from_str::<JsonObject<T>>(json?)
        .ok()
        .map(|JsonObject(value)| value)
}

fn parse_strict_utc_ms(raw: &str) -> Option<i64> {
    let ms = parse_rfc3339_ms(raw)?;
    (format_utc_ms(ms) == raw).then_some(ms)
}

fn parse_message(id: String, created_at: Option<i64>, payload_json: Option<&str>) -> T3Message {
    let Some(payload) = parse_object::<MessagePayload>(payload_json) else {
        return T3Message::unreadable(id, created_at);
    };
    T3Message {
        message_id: id,
        created_by: payload.created_by,
        creation_source: payload.creation_source,
        is_notification: payload.notification.is_some() || payload.delegated_completion.is_some(),
        text: Some(payload.text),
        created_at,
    }
}
