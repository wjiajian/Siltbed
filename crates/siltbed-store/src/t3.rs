//! Reads the prompts that T3 Code recorded from its database (§3.12, `VENDOR_FORMATS` §4).
//!
//! The database belongs to T3 Code, which may be writing to it. It is opened read-only, and no
//! read outlives the call that started it, so that T3 Code can always truncate its log.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;

use rusqlite::{Connection, ErrorCode, OpenFlags, OptionalExtension, ffi, params};
use serde_json::{Value, json};
use siltbed_core::t3::{T3Message, T3Session};
use siltbed_core::time::{format_utc_ms, parse_rfc3339_ms};
use thiserror::Error;

use crate::truth::TruthStore;
use crate::{StoreError, assert_sqlite_version};

const BUSY_TIMEOUT_MS: i64 = 50;

const THREADS_SQL: &str = "
SELECT t.thread_id, t.title, p.workspace_root, t.created_at, t.active_provider_thread_id,
       t.payload_json
FROM orchestration_v2_projection_threads t
LEFT JOIN projection_projects p ON p.project_id = t.project_id
";

const PROVIDER_THREADS_SQL: &str = "
SELECT provider_thread_id, thread_id, driver, payload_json
FROM orchestration_v2_projection_provider_threads
WHERE thread_id IS NOT NULL AND driver IS NOT NULL
";

/// `?1` holds the threads and `?4` further message IDs, each as a JSON array. Times are text in
/// one fixed format, so they compare like the times themselves.
pub(crate) const MESSAGES_SQL: &str = "
SELECT message_id, created_at, payload_json
FROM orchestration_v2_projection_messages
WHERE role = 'user'
  AND thread_id IN (SELECT value FROM json_each(?1))
  AND created_at BETWEEN ?2 AND ?3
UNION ALL
SELECT message_id, created_at, payload_json
FROM orchestration_v2_projection_messages
WHERE role = 'user'
  AND message_id IN (SELECT value FROM json_each(?4))
  AND +thread_id IN (SELECT value FROM json_each(?1))
";

/// Finds the message first, because sorting whole messages would read all of them.
const LATEST_MESSAGE_SQL: &str = "
SELECT message_id, created_at, payload_json
FROM orchestration_v2_projection_messages
WHERE message_id = (
    SELECT message_id FROM orchestration_v2_projection_messages
    WHERE role = 'user' ORDER BY created_at DESC LIMIT 1
)
";

pub(crate) const CLAIMS_SQL: &str = "
SELECT json_extract(e.vendor_meta, '$.t3_message_id'), e.dedupe_key
FROM sessions s
JOIN session_events se ON se.session_id = s.id
JOIN events e ON e.id = se.event_id
WHERE s.provider = ?1
  AND s.native_session_id = ?2
  AND (e.occurred_at IS NULL OR e.occurred_at BETWEEN ?3 AND ?4)
  AND json_type(e.vendor_meta, '$.t3_message_id') = 'text'
ORDER BY se.ordinal DESC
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
        for sql in [THREADS_SQL, PROVIDER_THREADS_SQL, MESSAGES_SQL] {
            conn.prepare_cached(sql)?;
        }
        let latest: Option<String> = conn
            .query_row(LATEST_MESSAGE_SQL, [], |row| row.get("payload_json"))
            .optional()?;
        if let Some(payload) = latest.map(|payload| parse_payload(&payload))
            && !["createdBy", "creationSource", "text"]
                .iter()
                .all(|field| payload[field].is_string())
        {
            return Err(T3Unavailable::SchemaMismatch);
        }
        Ok(Self { conn })
    }

    /// All sessions of supported agents that T3 Code runs, sorted by provider and ID.
    pub fn sessions(&self) -> Result<Vec<T3Session>, T3Unavailable> {
        let snapshot = self.conn.unchecked_transaction()?;
        let threads = read_threads(&snapshot)?;
        let runs = read_runs(&snapshot)?;
        drop(snapshot);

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
                thread_ids: thread_ids.into_iter().map(str::to_string).collect(),
            }
        });
        Ok(sessions.collect())
    }

    /// The prompts sent to `session` between two times, and those with the given IDs, by time.
    pub fn messages(
        &self,
        session: &T3Session,
        from_ms: i64,
        to_ms: i64,
        ids: &[&str],
    ) -> Result<Vec<T3Message>, T3Unavailable> {
        let mut statement = self.conn.prepare_cached(MESSAGES_SQL)?;
        let mut rows = statement.query(params![
            json!(session.thread_ids).to_string(),
            format_utc_ms(from_ms),
            format_utc_ms(to_ms),
            json!(ids).to_string(),
        ])?;
        let mut messages = BTreeMap::new();
        while let Some(row) = rows.next()? {
            let id: String = row.get(0)?;
            let created_at: String = row.get(1)?;
            let payload: String = row.get(2)?;
            if let Some(created_at) = parse_rfc3339_ms(&created_at)
                && let Some(message) = message(&id, created_at, &parse_payload(&payload))
            {
                messages.insert((created_at, id), message);
            }
        }
        Ok(messages.into_values().collect())
    }

    #[cfg(test)]
    pub(crate) fn connection(&self) -> &Connection {
        &self.conn
    }
}

impl TruthStore {
    /// Which event of a session, by its `dedupe_key`, each T3 message belongs to. Covers events
    /// between two times, and those without a time.
    pub fn t3_claims(
        &self,
        provider: &str,
        native_session_id: &str,
        from_ms: i64,
        to_ms: i64,
    ) -> Result<HashMap<String, String>, StoreError> {
        let mut statement = self.connection().prepare_cached(CLAIMS_SQL)?;
        let claims = statement
            .query_map(
                params![provider, native_session_id, from_ms, to_ms],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?
            .collect::<Result<_, _>>()?;
        Ok(claims)
    }
}

/// A thread of T3 Code.
struct Thread {
    id: String,
    title: Option<String>,
    workspace_root: Option<String>,
    created_at: String,
    active_run_id: Option<String>,
    /// The thread that started this one as its subagent.
    parent_id: Option<String>,
}

/// The use of an agent's session by a thread. A thread may move on to another session.
struct Run {
    id: String,
    thread_id: String,
    provider: &'static str,
    native_session_id: String,
}

fn read_threads(conn: &Connection) -> Result<HashMap<String, Thread>, T3Unavailable> {
    let not_blank = |text: &String| !text.trim().is_empty();
    let mut statement = conn.prepare_cached(THREADS_SQL)?;
    let threads = statement.query_map([], |row| {
        let lineage = parse_payload(&row.get::<_, String>(5)?)["lineage"].take();
        let is_subagent = lineage["relationshipToParent"] == "subagent";
        Ok(Thread {
            id: row.get(0)?,
            title: row.get::<_, Option<String>>(1)?.filter(not_blank),
            workspace_root: row.get::<_, Option<String>>(2)?.filter(not_blank),
            created_at: row.get(3)?,
            active_run_id: row.get(4)?,
            parent_id: lineage["parentThreadId"]
                .as_str()
                .filter(|_| is_subagent)
                .map(str::to_string),
        })
    })?;
    threads
        .map(|thread| thread.map(|thread| (thread.id.clone(), thread)))
        .collect::<Result<_, _>>()
        .map_err(Into::into)
}

/// Every use of a session whose ID is certain and whose agent is supported.
fn read_runs(conn: &Connection) -> Result<Vec<Run>, T3Unavailable> {
    let mut statement = conn.prepare_cached(PROVIDER_THREADS_SQL)?;
    let mut rows = statement.query([])?;
    let mut runs = Vec::new();
    while let Some(row) = rows.next()? {
        let driver: String = row.get(2)?;
        let provider = match driver.as_str() {
            "claudeAgent" => "claude_code",
            "codex" => "codex",
            "antigravity" => "antigravity",
            _ => continue,
        };
        let session = parse_payload(&row.get::<_, String>(3)?)["nativeThreadRef"].take();
        if session["strength"] == "strong"
            && session["driver"] == driver.as_str()
            && let Some(native_session_id) = session["nativeId"].as_str()
        {
            runs.push(Run {
                id: row.get(0)?,
                thread_id: row.get(1)?,
                provider,
                native_session_id: native_session_id.to_string(),
            });
        }
    }
    Ok(runs)
}

/// The session that `thread` uses, or the current one if it has used several.
fn session_of<'a>(thread: &Thread, runs: &[&'a Run]) -> Option<&'a str> {
    let first = runs.first()?;
    let is_same = |run: &&Run| run.native_session_id == first.native_session_id;
    let run = if runs.iter().all(is_same) {
        Some(first)
    } else {
        runs.iter()
            .find(|run| Some(&run.id) == thread.active_run_id.as_ref())
    };
    run.map(|run| run.native_session_id.as_str())
}

/// Broken JSON counts as a payload without any fields.
fn parse_payload(payload: &str) -> Value {
    serde_json::from_str(payload).unwrap_or_default()
}

fn message(id: &str, created_at: i64, payload: &Value) -> Option<T3Message> {
    let text_of = |field: &str| payload[field].as_str().map(str::to_string);
    Some(T3Message {
        message_id: id.to_string(),
        created_by: text_of("createdBy").unwrap_or_default(),
        creation_source: text_of("creationSource").unwrap_or_default(),
        is_notification: !payload["notification"].is_null()
            || !payload["delegatedCompletion"].is_null(),
        text: text_of("text")?,
        created_at,
    })
}
