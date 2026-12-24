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
use serde::de::{DeserializeOwned, IgnoredAny, MapAccess, Visitor};
use serde::{Deserialize, Deserializer};
use serde_json::json;
use siltbed_core::t3::{T3Message, T3Session};
use siltbed_core::time::{format_utc_ms, parse_rfc3339_ms};
use thiserror::Error;

use crate::assert_sqlite_version;

const BUSY_TIMEOUT_MS: i64 = 50;
/// How much of the prompts of one session is held in memory.
pub(crate) const MAX_SESSION_BYTES: usize = 64 << 20;

const THREADS_SQL: &str = "
SELECT t.thread_id, t.title, p.workspace_root, t.created_at, t.active_provider_thread_id,
       t.payload_json
FROM orchestration_v2_projection_threads t
LEFT JOIN projection_projects p ON p.project_id = t.project_id
";

const PROVIDER_THREADS_SQL: &str = "
SELECT provider_thread_id, thread_id, driver, payload_json
FROM orchestration_v2_projection_provider_threads
WHERE thread_id IS NOT NULL
";

/// `?1` holds the thread IDs as a JSON array. Every user row of those threads is returned once
/// without SQL time filtering; timestamps are validated strictly in Rust.
pub(crate) const MESSAGES_SQL: &str = "
SELECT message_id, thread_id, created_at, payload_json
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

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct NativeThreadRef {
    #[serde(default)]
    driver: Option<String>,
    #[serde(default)]
    native_id: Option<String>,
    #[serde(default)]
    strength: Option<String>,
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

    /// All sessions of supported agents that T3 Code runs, sorted by provider and ID.
    pub fn sessions(&self) -> Result<Vec<T3Session>, T3Unavailable> {
        let (raw_threads, raw_runs) = {
            let snapshot = self.conn.unchecked_transaction()?;
            let raw_threads = read_raw_threads(&snapshot)?;
            let raw_runs = read_raw_runs(&snapshot)?;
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

        let sessions = by_session.into_iter().map(|((provider, id), thread_ids)| {
            let mut own: Vec<&Thread> = thread_ids
                .iter()
                .filter_map(|thread_id| threads.get(*thread_id))
                .collect();
            own.sort_by(|a, b| (&b.created_at, &b.id).cmp(&(&a.created_at, &a.id)));
            let newest = own.first();
            let parent = own
                .iter()
                .filter_map(|thread| threads.get(thread.parent_id.as_deref()?))
                .filter_map(|parent| {
                    session_of(parent, by_thread.get(&(provider, parent.id.as_str()))?)
                })
                .find(|parent| *parent != id);
            T3Session {
                provider: provider.to_string(),
                native_session_id: id.to_string(),
                title: newest.and_then(|thread| thread.title.clone()),
                workspace_root: newest.and_then(|thread| thread.workspace_root.clone()),
                parent_native_session_id: parent.map(str::to_string),
                unplaced_thread_ids: unplaced
                    .iter()
                    .filter(|thread_id| !thread_ids.contains(thread_id.as_str()))
                    .cloned()
                    .collect(),
                thread_ids: thread_ids.into_iter().map(str::to_string).collect(),
            }
        });
        Ok(sessions.collect())
    }

    /// All user prompts recorded for `session`, sorted by time.
    ///
    /// Every row is returned once, also if its ID is not the only one of its kind. What cannot be
    /// read of a row is left out, but not the row: one that is missing would make another one look
    /// like the only match. The prompts of a thread that is not known to belong to the session
    /// have nothing but an ID and a time, and if there is more than [`MAX_SESSION_BYTES`] to read,
    /// a single one without either stands for them all.
    pub fn messages(&self, session: &T3Session) -> Result<Vec<T3Message>, T3Unavailable> {
        let unplaced: HashSet<&str> = session
            .unplaced_thread_ids
            .iter()
            .map(String::as_str)
            .collect();
        let raw_rows = {
            let mut statement = self.conn.prepare_cached(MESSAGES_SQL)?;
            let mut rows = statement.query(params![thread_list(session)])?;
            let mut out = Vec::new();
            let mut budget = MAX_SESSION_BYTES;
            while let Some(row) = rows.next()? {
                let is_unplaced = row
                    .get_ref(1)?
                    .as_str()
                    .is_ok_and(|thread_id| unplaced.contains(thread_id));
                let payload = if is_unplaced { None } else { text(row, 3)? };
                let size = payload.as_ref().map_or(0, String::len);
                let Some(rest) = budget.checked_sub(size) else {
                    return Ok(vec![T3Message::unreadable(String::new(), None)]);
                };
                budget = rest;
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

    /// How many user prompts are recorded for `session`.
    pub fn message_count(&self, session: &T3Session) -> Result<u64, T3Unavailable> {
        let mut statement = self.conn.prepare_cached(MESSAGE_COUNT_SQL)?;
        let count: i64 = statement.query_row(params![thread_list(session)], |row| row.get(0))?;
        u64::try_from(count).map_err(|_| T3Unavailable::SchemaMismatch)
    }

    #[cfg(test)]
    pub(crate) fn connection(&self) -> &Connection {
        &self.conn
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

/// The threads whose prompts matter to `session`, as a JSON array.
fn thread_list(session: &T3Session) -> String {
    let ids: Vec<&String> = session
        .thread_ids
        .iter()
        .chain(&session.unplaced_thread_ids)
        .collect();
    json!(ids).to_string()
}

fn read_raw_threads(conn: &Connection) -> Result<Vec<RawThread>, T3Unavailable> {
    let mut statement = conn.prepare_cached(THREADS_SQL)?;
    let mut rows = statement.query([])?;
    let mut out = Vec::new();
    while let Some(row) = rows.next()? {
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

fn read_raw_runs(conn: &Connection) -> Result<Vec<RawRun>, T3Unavailable> {
    let mut statement = conn.prepare_cached(PROVIDER_THREADS_SQL)?;
    let mut rows = statement.query([])?;
    let mut out = Vec::new();
    while let Some(row) = rows.next()? {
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

/// Every use of a session of a supported agent, and the threads that may have used one, too: what
/// T3 Code notes about them cannot be read, or it contradicts itself.
fn parse_runs(raw: Vec<RawRun>) -> (Vec<Run>, BTreeSet<String>) {
    let mut runs = Vec::new();
    let mut unplaced = BTreeSet::new();
    for row in raw {
        let provider = match row.driver.as_deref() {
            Some("claudeAgent") => Some("claude_code"),
            Some("codex") => Some("codex"),
            Some("antigravity") => Some("antigravity"),
            Some(_) => continue,
            None => None,
        };
        let payload = parse_object::<ProviderThreadPayload>(row.payload_json.as_deref());
        let native_ref = match payload.map(|payload| payload.native_thread_ref) {
            Some(Some(JsonObject(native_ref))) => native_ref,
            // It has not used any session.
            Some(None) => continue,
            None => {
                unplaced.insert(row.thread_id);
                continue;
            }
        };
        // Another strength means that the ID is a guess of T3 Code.
        if native_ref.strength.as_ref().is_some_and(|s| s != "strong") {
            continue;
        }
        let native_id = native_ref.native_id.filter(|id| !id.is_empty());
        match (provider, native_id) {
            (Some(provider), Some(native_session_id))
                if native_ref.strength.is_some() && native_ref.driver == row.driver =>
            {
                runs.push(Run {
                    id: row.id,
                    thread_id: row.thread_id,
                    provider,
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
