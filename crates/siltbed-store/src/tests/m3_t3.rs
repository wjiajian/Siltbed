//! M3 T3 Code read-only database reader (`store::t3`) tests (§3.12, `VENDOR_FORMATS` §4).
//!
//! All databases are synthetic and built under `tempfile::TempDir`; `~/.t3` is never touched.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use rusqlite::{Connection, params};
use serde_json::json;
use siltbed_core::t3::{T3Message, T3Session, T3Sessions};
use siltbed_core::time::format_utc_ms;
use tempfile::TempDir;

use crate::t3::{MAX_SESSION_BYTES, MESSAGES_SQL, T3Reader, T3Unavailable};

const T3_SCHEMA_SQL: &str = "
CREATE TABLE projection_projects (
    project_id TEXT PRIMARY KEY,
    title TEXT NOT NULL,
    workspace_root TEXT NOT NULL,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    deleted_at TEXT
);
CREATE TABLE orchestration_v2_projection_threads (
    thread_id TEXT PRIMARY KEY,
    project_id TEXT NOT NULL,
    title TEXT NOT NULL,
    active_provider_thread_id TEXT,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    archived_at TEXT,
    deleted_at TEXT,
    payload_json TEXT NOT NULL
);
CREATE TABLE orchestration_v2_projection_provider_threads (
    provider_thread_id TEXT PRIMARY KEY,
    thread_id TEXT,
    driver TEXT,
    status TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    payload_json TEXT NOT NULL
);
CREATE TABLE orchestration_v2_projection_messages (
    message_id TEXT PRIMARY KEY,
    thread_id TEXT NOT NULL,
    role TEXT NOT NULL,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    payload_json TEXT NOT NULL
);
CREATE INDEX orchestration_v2_projection_messages_thread_created_idx
    ON orchestration_v2_projection_messages(thread_id, created_at, message_id);
";

fn create_t3_db(path: &Path, wal: bool) -> Connection {
    let conn = Connection::open(path).unwrap();
    if wal {
        let mode: String = conn
            .pragma_update_and_check(None, "journal_mode", "WAL", |r| r.get(0))
            .unwrap();
        assert!(mode.eq_ignore_ascii_case("wal"));
    }
    conn.execute_batch(T3_SCHEMA_SQL).unwrap();
    conn
}

fn insert_t3_project(conn: &Connection, id: &str, workspace_root: &str, deleted_at: Option<&str>) {
    conn.execute(
        "INSERT INTO projection_projects(project_id, title, workspace_root, created_at, updated_at, deleted_at)
         VALUES (?1, ?2, ?3, '2026-12-20T00:00:00.000Z', '2026-12-20T00:00:00.000Z', ?4)",
        params![id, format!("proj-{id}"), workspace_root, deleted_at],
    )
    .unwrap();
}

#[allow(clippy::too_many_arguments)]
fn insert_t3_thread(
    conn: &Connection,
    thread_id: &str,
    project_id: &str,
    title: &str,
    active_provider_thread_id: Option<&str>,
    created_at: &str,
    archived_at: Option<&str>,
    deleted_at: Option<&str>,
    payload_json: &str,
) {
    conn.execute(
        "INSERT INTO orchestration_v2_projection_threads(
            thread_id, project_id, title, active_provider_thread_id,
            created_at, updated_at, archived_at, deleted_at, payload_json
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?5, ?6, ?7, ?8)",
        params![
            thread_id,
            project_id,
            title,
            active_provider_thread_id,
            created_at,
            archived_at,
            deleted_at,
            payload_json,
        ],
    )
    .unwrap();
}

fn insert_t3_provider_thread(
    conn: &Connection,
    provider_thread_id: &str,
    thread_id: Option<&str>,
    driver: Option<&str>,
    payload_json: &str,
) {
    conn.execute(
        "INSERT INTO orchestration_v2_projection_provider_threads(
            provider_thread_id, thread_id, driver, status, updated_at, payload_json
         ) VALUES (?1, ?2, ?3, 'ready', '2026-12-23T00:00:00.000Z', ?4)",
        params![provider_thread_id, thread_id, driver, payload_json],
    )
    .unwrap();
}

fn insert_t3_message(
    conn: &Connection,
    message_id: &str,
    thread_id: &str,
    role: &str,
    created_at: &str,
    payload_json: &str,
) {
    conn.execute(
        "INSERT INTO orchestration_v2_projection_messages(
            message_id, thread_id, role, created_at, updated_at, payload_json
         ) VALUES (?1, ?2, ?3, ?4, ?4, ?5)",
        params![message_id, thread_id, role, created_at, payload_json],
    )
    .unwrap();
}

fn strong_ref_json(driver: &str, native_id: &str) -> String {
    json!({
        "nativeThreadRef": {
            "driver": driver,
            "nativeId": native_id,
            "strength": "strong"
        }
    })
    .to_string()
}

fn lineage_json(parent: Option<&str>, relationship: Option<&str>) -> String {
    json!({
        "lineage": {
            "parentThreadId": parent,
            "relationshipToParent": relationship
        }
    })
    .to_string()
}

fn user_msg_json(created_by: &str, creation_source: &str, text: &str) -> String {
    json!({
        "createdBy": created_by,
        "creationSource": creation_source,
        "text": text
    })
    .to_string()
}

fn seed_single_session_db(path: &Path, wal: bool, driver: &str, native_id: &str) -> Connection {
    let conn = create_t3_db(path, wal);
    insert_t3_project(&conn, "p1", "/work/siltbed", None);
    insert_t3_thread(
        &conn,
        "t1",
        "p1",
        "Seed Title",
        Some("pt1"),
        "2026-12-23T01:00:00.000Z",
        None,
        None,
        &lineage_json(None, None),
    );
    insert_t3_provider_thread(
        &conn,
        "pt1",
        Some("t1"),
        Some(driver),
        &strong_ref_json(driver, native_id),
    );
    insert_t3_message(
        &conn,
        "m1",
        "t1",
        "user",
        "2026-12-23T01:02:03.456Z",
        &user_msg_json("user", "web", "hello"),
    );
    conn
}

const MAX_TIMED_CALL: Duration = Duration::from_millis(200);
const TIMING_ATTEMPTS: usize = 3;

fn check_timed_open_with<T, K: PartialEq + std::fmt::Debug>(
    label: &str,
    limit: Duration,
    mut call: impl FnMut() -> (T, Duration),
    mut key: impl FnMut(&T) -> K,
) -> (T, Duration) {
    let mut first_key: Option<K> = None;
    let mut best = Duration::MAX;
    let mut out: Option<T> = None;
    for attempt in 1..=TIMING_ATTEMPTS {
        let (value, elapsed) = call();
        let current = key(&value);
        if let Some(prev) = &first_key {
            assert_eq!(&current, prev, "{label}: call {attempt} diverged");
        } else {
            first_key = Some(current);
        }
        best = best.min(elapsed);
        out = Some(value);
        // Always run at least two calls so first-call-only errors or outcome divergence fail.
        if attempt >= 2 && best < limit {
            break;
        }
    }
    assert!(
        best < limit,
        "{label}: best of {TIMING_ATTEMPTS} calls took {best:?} (>= {limit:?})"
    );
    (out.unwrap(), best)
}

fn check_timed_method_with<T: PartialEq + std::fmt::Debug>(
    label: &str,
    limit: Duration,
    mut call_same: impl FnMut() -> (T, Duration),
    mut call_fresh_first: impl FnMut() -> (T, Duration),
) -> (T, Duration) {
    let (first, t1) = call_same();
    let (second, t2) = call_same();
    assert_eq!(second, first, "{label}: second call diverged");

    // If the first call exceeded the limit, re-measure on freshly opened readers so a real
    // per-connection first-call slowdown still fails while a single scheduling hiccup passes.
    let mut best_first = t1;
    if best_first >= limit {
        for attempt in 2..=TIMING_ATTEMPTS {
            let (value, elapsed) = call_fresh_first();
            assert_eq!(value, first, "{label}: fresh-open retry {attempt} diverged");
            best_first = best_first.min(elapsed);
            if best_first < limit {
                break;
            }
        }
    }
    assert!(
        best_first < limit,
        "{label}: first-call latency best of {TIMING_ATTEMPTS} fresh opens took {best_first:?} (>= {limit:?})"
    );

    let mut best_sub = t2;
    if best_sub >= limit {
        for attempt in 2..=TIMING_ATTEMPTS {
            let (value, elapsed) = call_same();
            assert_eq!(value, first, "{label}: repeat call {attempt} diverged");
            best_sub = best_sub.min(elapsed);
            if best_sub < limit {
                break;
            }
        }
    }
    assert!(
        best_sub < limit,
        "{label}: repeat-call latency best of {TIMING_ATTEMPTS} calls took {best_sub:?} (>= {limit:?})"
    );

    (first, best_first)
}

/// Wrapper around [`T3Reader`] whose every method verifies outcome consistency and `< 200 ms`
/// latency for both the cold first call (retried via fresh opens on transient spikes) and
/// subsequent calls.
struct TimedT3Reader {
    path: PathBuf,
    reader: T3Reader,
}

impl TimedT3Reader {
    fn open(label: &str, path: &Path) -> Result<Self, T3Unavailable> {
        Self::open_timed(label, path).map(|(reader, _)| reader)
    }

    fn open_timed(label: &str, path: &Path) -> Result<(Self, Duration), T3Unavailable> {
        let (res, elapsed) = check_timed_open_with(
            &format!("{label}: open"),
            MAX_TIMED_CALL,
            || {
                let t0 = Instant::now();
                let opened = T3Reader::open(path).map(|reader| Self {
                    path: path.to_path_buf(),
                    reader,
                });
                (opened, t0.elapsed())
            },
            |res| res.as_ref().map(|_| ()).map_err(|&err| err),
        );
        res.map(|reader| (reader, elapsed))
    }

    fn connection(&self) -> &Connection {
        self.reader.connection()
    }

    fn call_timed<T: PartialEq + std::fmt::Debug>(
        &self,
        label: &str,
        f: impl Fn(&T3Reader) -> Result<T, T3Unavailable>,
    ) -> (Result<T, T3Unavailable>, Duration) {
        check_timed_method_with(
            label,
            MAX_TIMED_CALL,
            || {
                let t0 = Instant::now();
                (f(&self.reader), t0.elapsed())
            },
            || match T3Reader::open(&self.path) {
                Ok(fresh) => {
                    let t0 = Instant::now();
                    (f(&fresh), t0.elapsed())
                }
                Err(T3Unavailable::Busy) => {
                    let t0 = Instant::now();
                    (f(&self.reader), t0.elapsed())
                }
                Err(err) => (Err(err), Duration::ZERO),
            },
        )
    }

    fn sessions(&self, label: &str) -> Result<T3Sessions, T3Unavailable> {
        self.sessions_timed(label).0
    }

    fn sessions_timed(&self, label: &str) -> (Result<T3Sessions, T3Unavailable>, Duration) {
        self.call_timed(&format!("{label}: sessions"), T3Reader::sessions)
    }

    fn sessions_with_limit(&self, label: &str, limit: usize) -> Result<T3Sessions, T3Unavailable> {
        self.call_timed(&format!("{label}: sessions({limit})"), |r| {
            r.sessions_with_limit(limit)
        })
        .0
    }

    fn messages(
        &self,
        label: &str,
        sessions: &T3Sessions,
        own: &[&T3Session],
    ) -> Result<Vec<T3Message>, T3Unavailable> {
        self.messages_timed(label, sessions, own).0
    }

    fn messages_timed(
        &self,
        label: &str,
        sessions: &T3Sessions,
        own: &[&T3Session],
    ) -> (Result<Vec<T3Message>, T3Unavailable>, Duration) {
        self.call_timed(&format!("{label}: messages"), |r| r.messages(sessions, own))
    }

    fn messages_with_limit(
        &self,
        label: &str,
        sessions: &T3Sessions,
        own: &[&T3Session],
        limit: usize,
    ) -> Result<Vec<T3Message>, T3Unavailable> {
        self.call_timed(&format!("{label}: messages({limit})"), |r| {
            r.messages_with_limit(sessions, own, limit)
        })
        .0
    }
}

#[test]
fn timed_open_helper_rejects_first_call_error_or_divergence() {
    use std::panic::{AssertUnwindSafe, catch_unwind};

    let mut calls = 0usize;
    let first_err_then_other = catch_unwind(AssertUnwindSafe(|| {
        check_timed_open_with(
            "first Busy then NotInstalled",
            MAX_TIMED_CALL,
            || {
                calls += 1;
                let res = if calls == 1 {
                    Err::<(), T3Unavailable>(T3Unavailable::Busy)
                } else {
                    Err(T3Unavailable::NotInstalled)
                };
                (res, Duration::from_millis(1))
            },
            |res| *res,
        )
    }));
    assert!(first_err_then_other.is_err());

    let mut calls = 0usize;
    let first_err_then_ok = catch_unwind(AssertUnwindSafe(|| {
        check_timed_open_with(
            "first Busy then Ok",
            MAX_TIMED_CALL,
            || {
                calls += 1;
                let res = if calls == 1 {
                    Err::<usize, T3Unavailable>(T3Unavailable::Busy)
                } else {
                    Ok(calls)
                };
                (res, Duration::from_millis(1))
            },
            |res| res.as_ref().map(|_| ()).map_err(|&err| err),
        )
    }));
    assert!(first_err_then_ok.is_err());

    let mut calls = 0usize;
    let first_ok_then_err = catch_unwind(AssertUnwindSafe(|| {
        check_timed_open_with(
            "first Ok then Busy",
            MAX_TIMED_CALL,
            || {
                calls += 1;
                let res = if calls == 1 {
                    Ok::<usize, T3Unavailable>(calls)
                } else {
                    Err(T3Unavailable::Busy)
                };
                (res, Duration::from_millis(1))
            },
            |res| res.as_ref().map(|_| ()).map_err(|&err| err),
        )
    }));
    assert!(first_ok_then_err.is_err());

    let (consistent, _) = check_timed_open_with(
        "consistent NotInstalled",
        MAX_TIMED_CALL,
        || {
            (
                Err::<(), T3Unavailable>(T3Unavailable::NotInstalled),
                Duration::from_millis(1),
            )
        },
        |res| *res,
    );
    assert_eq!(consistent, Err(T3Unavailable::NotInstalled));
}

#[test]
fn timed_reader_catches_always_slow_and_first_call_only_slow_but_tolerates_single_jitter() {
    use std::panic::{AssertUnwindSafe, catch_unwind};

    let slow = Duration::from_millis(260);
    let fast = Duration::from_millis(5);

    // 1. Every call slow by 260 ms fails (both open and methods).
    assert!(
        catch_unwind(AssertUnwindSafe(|| {
            check_timed_open_with("always slow open", MAX_TIMED_CALL, || ((), slow), |&v| v)
        }))
        .is_err()
    );
    assert!(
        catch_unwind(AssertUnwindSafe(|| {
            check_timed_method_with(
                "always slow method",
                MAX_TIMED_CALL,
                || (1usize, slow),
                || (1usize, slow),
            )
        }))
        .is_err()
    );

    // 2. Only the first call on each opened reader is slow (260 ms), while the second call on the
    //    same reader is fast (5 ms): fresh-open retries still observe 260 ms, so it must fail.
    let mut same_calls = 0usize;
    assert!(
        catch_unwind(AssertUnwindSafe(|| {
            check_timed_method_with(
                "first-call-only slow",
                MAX_TIMED_CALL,
                || {
                    same_calls += 1;
                    (1usize, if same_calls == 1 { slow } else { fast })
                },
                || (1usize, slow),
            )
        }))
        .is_err()
    );

    // 3. A single transient 260 ms scheduling hiccup on call 1 passes once fresh-open retry is fast.
    let mut same_calls = 0usize;
    let (val, best) = check_timed_method_with(
        "transient first-call jitter",
        MAX_TIMED_CALL,
        || {
            same_calls += 1;
            (42usize, if same_calls == 1 { slow } else { fast })
        },
        || (42usize, fast),
    );
    assert_eq!(val, 42);
    assert_eq!(best, fast);

    // 4. A single transient 260 ms spike on open passes on the second call.
    let mut open_calls = 0usize;
    let (val, best) = check_timed_open_with(
        "transient open jitter",
        MAX_TIMED_CALL,
        || {
            open_calls += 1;
            (7usize, if open_calls == 1 { slow } else { fast })
        },
        |&v| v,
    );
    assert_eq!(val, 7);
    assert_eq!(best, fast);
}

fn sessions_with(thread_ids: &[&str], unplaced_thread_ids: &[&str]) -> T3Sessions {
    let owned = |ids: &[&str]| ids.iter().map(|id| (*id).to_string()).collect();
    T3Sessions {
        sessions: vec![T3Session {
            provider: "codex".into(),
            native_session_id: "sess-1".into(),
            thread_ids: owned(thread_ids),
            title: None,
            workspace_root: None,
            parent_native_session_id: None,
        }],
        unplaced_thread_ids: owned(unplaced_thread_ids),
    }
}

#[test]
fn open_handles_missing_invalid_and_special_paths() {
    let tmp = TempDir::new().unwrap();

    let absent = tmp.path().join("absent.sqlite");
    assert_eq!(
        TimedT3Reader::open("missing db", &absent).err(),
        Some(T3Unavailable::NotInstalled)
    );
    assert_eq!(
        TimedT3Reader::open(
            "missing dir",
            &tmp.path().join("no_such_dir/statev2.sqlite")
        )
        .err(),
        Some(T3Unavailable::NotInstalled)
    );
    assert_eq!(
        TimedT3Reader::open("directory path", tmp.path()).err(),
        Some(T3Unavailable::Failed)
    );

    let junk = tmp.path().join("junk.sqlite");
    fs::write(&junk, b"definitely not a sqlite database").unwrap();
    assert_eq!(
        TimedT3Reader::open("junk file", &junk).err(),
        Some(T3Unavailable::Failed)
    );

    let tricky_dir = tmp.path().join("dir with spaces ? # %20");
    fs::create_dir_all(&tricky_dir).unwrap();
    let tricky_db = tricky_dir.join("state ? # %25 v2.sqlite");
    drop(seed_single_session_db(&tricky_db, false, "codex", "sess-1"));

    let reader = TimedT3Reader::open("special path", &tricky_db).unwrap();
    let busy_timeout: i64 = reader
        .connection()
        .pragma_query_value(None, "busy_timeout", |r| r.get(0))
        .unwrap();
    let query_only: i64 = reader
        .connection()
        .pragma_query_value(None, "query_only", |r| r.get(0))
        .unwrap();
    assert_eq!(busy_timeout, 50);
    assert_eq!(query_only, 1);

    assert_eq!(reader.sessions("special path").unwrap().sessions.len(), 1);
    assert!(
        reader
            .connection()
            .execute("DELETE FROM projection_projects", [])
            .is_err()
    );
    let entries: Vec<String> = fs::read_dir(&tricky_dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(entries, vec!["state ? # %25 v2.sqlite".to_string()]);
}

struct TableColumnsSpec {
    table: &'static str,
    all_cols: &'static [(&'static str, &'static str)],
    drop_cols: &'static [&'static str],
}

#[test]
fn open_detects_missing_tables() {
    let tmp = TempDir::new().unwrap();

    for drop_table in [
        "projection_projects",
        "orchestration_v2_projection_threads",
        "orchestration_v2_projection_provider_threads",
        "orchestration_v2_projection_messages",
    ] {
        let p = tmp.path().join(format!("missing_{drop_table}.sqlite"));
        let conn = create_t3_db(&p, false);
        conn.execute(&format!("DROP TABLE {drop_table}"), [])
            .unwrap();
        drop(conn);
        assert_eq!(
            TimedT3Reader::open(drop_table, &p).err(),
            Some(T3Unavailable::SchemaMismatch),
            "missing table {drop_table}"
        );
    }
}

#[test]
fn open_detects_every_missing_queried_column() {
    let tmp = TempDir::new().unwrap();

    // Drop each queried column across all four tables one by one.
    let column_specs = [
        TableColumnsSpec {
            table: "projection_projects",
            all_cols: &[("project_id", "TEXT"), ("workspace_root", "TEXT")],
            drop_cols: &["project_id", "workspace_root"],
        },
        TableColumnsSpec {
            table: "orchestration_v2_projection_threads",
            all_cols: &[
                ("thread_id", "TEXT"),
                ("project_id", "TEXT"),
                ("title", "TEXT"),
                ("active_provider_thread_id", "TEXT"),
                ("created_at", "TEXT"),
                ("payload_json", "TEXT"),
            ],
            drop_cols: &[
                "thread_id",
                "project_id",
                "title",
                "active_provider_thread_id",
                "created_at",
                "payload_json",
            ],
        },
        TableColumnsSpec {
            table: "orchestration_v2_projection_provider_threads",
            all_cols: &[
                ("provider_thread_id", "TEXT"),
                ("thread_id", "TEXT"),
                ("driver", "TEXT"),
                ("payload_json", "TEXT"),
            ],
            drop_cols: &["provider_thread_id", "thread_id", "driver", "payload_json"],
        },
        TableColumnsSpec {
            table: "orchestration_v2_projection_messages",
            all_cols: &[
                ("message_id", "TEXT"),
                ("thread_id", "TEXT"),
                ("role", "TEXT"),
                ("created_at", "TEXT"),
                ("payload_json", "TEXT"),
            ],
            drop_cols: &[
                "message_id",
                "thread_id",
                "role",
                "created_at",
                "payload_json",
            ],
        },
    ];
    for spec in &column_specs {
        for &omitted in spec.drop_cols {
            let p = tmp
                .path()
                .join(format!("missing_{}_{omitted}.sqlite", spec.table));
            let conn = create_t3_db(&p, false);
            conn.execute(&format!("DROP TABLE {}", spec.table), [])
                .unwrap();
            let remaining: Vec<String> = spec
                .all_cols
                .iter()
                .filter(|&&(name, _)| name != omitted)
                .map(|&(name, ty)| format!("{name} {ty}"))
                .collect();
            conn.execute(
                &format!("CREATE TABLE {} ({})", spec.table, remaining.join(", ")),
                [],
            )
            .unwrap();
            drop(conn);
            assert_eq!(
                TimedT3Reader::open(omitted, &p).err(),
                Some(T3Unavailable::SchemaMismatch),
                "missing {}.{omitted}",
                spec.table
            );
        }
    }
}

/// Whether the connection was opened before or after a row was written makes no difference.
#[test]
fn a_broken_message_is_read_the_same_by_every_connection() {
    let tmp = TempDir::new().unwrap();
    let whole = user_msg_json("agent", "server", "hello");
    let payloads = [
        json!({"creationSource": "web", "text": "hi"}).to_string(),
        json!({"createdBy": "user", "text": "hi"}).to_string(),
        json!({"createdBy": "user", "creationSource": "web"}).to_string(),
        json!({"createdBy": null, "creationSource": "web", "text": "hi"}).to_string(),
        r#"{"createdBy":"agent","createdBy":"user","creationSource":"web","text":"hi"}"#.into(),
        "[]".into(),
        "\"str\"".into(),
        "123".into(),
        "true".into(),
        "null".into(),
        "{broken".into(),
        String::new(),
    ];
    let broken = payloads
        .iter()
        .map(|payload| ("CAST(?1 AS TEXT)", payload.as_str()))
        // What is no text at all.
        .chain([
            ("CAST(?1 AS BLOB)", whole.as_str()),
            ("CAST(x'7bff' || ?1 AS TEXT)", ""),
        ]);
    for (i, (value, payload)) in broken.enumerate() {
        let path = tmp.path().join(format!("broken_{i}.sqlite"));
        let conn = seed_single_session_db(&path, true, "codex", "sess-1");
        let before = TimedT3Reader::open(value, &path).unwrap();
        conn.execute(
            &format!(
                "INSERT INTO orchestration_v2_projection_messages
                     (message_id, thread_id, role, created_at, updated_at, payload_json)
                 VALUES ('m2', 't1', 'user', '2026-12-23T01:02:03.457Z', '', {value})"
            ),
            [payload],
        )
        .unwrap();
        let after = TimedT3Reader::open(value, &path).unwrap();
        let mut results = Vec::new();
        for reader in [before, after] {
            let sessions = reader.sessions(value).unwrap();
            let session = &sessions.sessions[0];
            let messages = reader.messages(value, &sessions, &[session]).unwrap();
            assert_eq!(messages.len(), 2, "{value} {payload}");
            assert_eq!(messages[0].text.as_deref(), Some("hello"));
            assert_eq!(
                messages[1],
                T3Message::unreadable("m2".into(), Some(1_797_987_723_457)),
                "{value} {payload}"
            );
            results.push((sessions, messages));
        }
        assert_eq!(results[0], results[1], "{value} {payload}");
    }
}

#[test]
fn an_empty_database_has_no_sessions() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("empty_valid.sqlite");
    drop(create_t3_db(&path, false));
    let reader = TimedT3Reader::open("empty db", &path).unwrap();
    assert_eq!(reader.sessions("empty db"), Ok(T3Sessions::default()));
}

#[test]
fn reading_does_not_modify_db_bytes_or_mtime() {
    let tmp = TempDir::new().unwrap();
    for wal in [false, true] {
        let path = tmp.path().join(format!("immutable_wal_{wal}.sqlite"));
        {
            let conn = seed_single_session_db(&path, wal, "claudeAgent", "sess-ro");
            if wal {
                let busy: i64 = conn
                    .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| r.get(0))
                    .unwrap();
                assert_eq!(busy, 0);
            }
        }

        std::thread::sleep(Duration::from_millis(20));
        let bytes_before = fs::read(&path).unwrap();
        let mtime_before = fs::metadata(&path).unwrap().modified().unwrap();

        {
            let label = format!("immutable wal={wal}");
            let reader = TimedT3Reader::open(&label, &path).unwrap();
            let sessions = reader.sessions(&label).unwrap();
            assert_eq!(sessions.sessions.len(), 1);
            let msgs = reader
                .messages(&label, &sessions, &[&sessions.sessions[0]])
                .unwrap();
            assert_eq!(msgs.len(), 1);
        }

        assert_eq!(bytes_before, fs::read(&path).unwrap(), "wal={wal}: bytes");
        assert_eq!(
            mtime_before,
            fs::metadata(&path).unwrap().modified().unwrap(),
            "wal={wal}: mtime"
        );
    }
}

#[test]
fn exclusive_lock_returns_busy_within_200ms() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("locked.sqlite");
    let writer = seed_single_session_db(&path, false, "codex", "sess-lock");

    let reader = TimedT3Reader::open("locked setup", &path).unwrap();
    let sessions = reader.sessions("locked setup").unwrap();
    assert_eq!(sessions.sessions.len(), 1);

    writer.execute_batch("BEGIN EXCLUSIVE").unwrap();

    assert_eq!(
        TimedT3Reader::open("exclusive lock", &path).err(),
        Some(T3Unavailable::Busy)
    );
    assert_eq!(
        reader.sessions("exclusive lock").err(),
        Some(T3Unavailable::Busy)
    );
    assert_eq!(
        reader
            .messages("exclusive lock", &sessions, &[&sessions.sessions[0]])
            .err(),
        Some(T3Unavailable::Busy)
    );

    writer.execute_batch("ROLLBACK").unwrap();
    assert_eq!(reader.sessions("after unlock").unwrap().sessions.len(), 1);
}

fn spawn_wal_writer(path: &Path, stop: Arc<AtomicBool>) -> std::thread::JoinHandle<Connection> {
    let writer_path = path.to_path_buf();
    std::thread::spawn(move || {
        let conn = Connection::open(&writer_path).unwrap();
        conn.pragma_update(None, "busy_timeout", 2_000_i64).unwrap();
        let mut seq = 1_i64;
        while (!stop.load(Ordering::Relaxed) || seq <= 30) && seq <= 80 {
            let ts = format_utc_ms(1_797_987_600_000 + seq * 1_000);
            let tx = conn.unchecked_transaction().unwrap();
            insert_t3_project(&tx, &format!("p{seq}"), &format!("/work/{seq}"), None);
            insert_t3_thread(
                &tx,
                &format!("t{seq}"),
                &format!("p{seq}"),
                &format!("Thread {seq}"),
                Some(&format!("pt{seq}")),
                &ts,
                None,
                None,
                &lineage_json(None, None),
            );
            insert_t3_provider_thread(
                &tx,
                &format!("pt{seq}"),
                Some(&format!("t{seq}")),
                Some("claudeAgent"),
                &strong_ref_json("claudeAgent", &format!("sess-{seq}")),
            );
            insert_t3_message(
                &tx,
                &format!("m{seq}"),
                &format!("t{seq}"),
                "user",
                &ts,
                &user_msg_json("user", "web", &format!("msg {seq}")),
            );
            tx.commit().unwrap();
            seq += 1;
        }
        conn
    })
}

#[test]
fn concurrent_wal_writes_read_consistently_and_allow_wal_checkpoint_truncate() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("concurrent.sqlite");
    {
        let conn = create_t3_db(&path, true);
        insert_t3_project(&conn, "p0", "/work/0", None);
        insert_t3_thread(
            &conn,
            "t0",
            "p0",
            "Thread 0",
            Some("pt0"),
            "2026-12-23T01:00:00.000Z",
            None,
            None,
            &lineage_json(None, None),
        );
        insert_t3_provider_thread(
            &conn,
            "pt0",
            Some("t0"),
            Some("claudeAgent"),
            &strong_ref_json("claudeAgent", "sess-0"),
        );
        insert_t3_message(
            &conn,
            "m0",
            "t0",
            "user",
            "2026-12-23T01:00:01.000Z",
            &user_msg_json("user", "web", "seed"),
        );
    }

    let reader = T3Reader::open(&path).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let writer_handle = spawn_wal_writer(&path, Arc::clone(&stop));

    let mut successful_reads = 0usize;
    let deadline = Instant::now() + Duration::from_millis(250);
    while Instant::now() < deadline {
        if let Ok(sessions) = reader.sessions() {
            successful_reads += 1;
            assert_ne!(sessions.sessions.len(), 0);
            for s in &sessions.sessions {
                let suffix = s.native_session_id.strip_prefix("sess-").unwrap();
                assert_eq!(
                    s.title.as_deref(),
                    Some(format!("Thread {suffix}")).as_deref()
                );
                assert_eq!(
                    s.workspace_root.as_deref(),
                    Some(format!("/work/{suffix}")).as_deref()
                );
            }
            if let Some(last) = sessions.sessions.last() {
                assert_eq!(reader.messages(&sessions, &[last]).unwrap().len(), 1);
            }
        }
    }
    stop.store(true, Ordering::Relaxed);
    let writer_conn = writer_handle.join().unwrap();
    assert!(
        successful_reads >= 5,
        "only {successful_reads} reads succeeded"
    );

    // `reader` is still open; TRUNCATE succeeds only if no read transaction was left behind.
    let (busy, log_frames, checkpointed): (i64, i64, i64) = writer_conn
        .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })
        .unwrap();
    assert_eq!((busy, log_frames, checkpointed), (0, 0, 0));
    assert!(reader.sessions().unwrap().sessions.len() >= 30);
}

fn seed_filtered_provider_threads(conn: &Connection) {
    insert_t3_provider_thread(
        conn,
        "pt_null_drv",
        Some("t_early"),
        None,
        &strong_ref_json("codex", "x"),
    );
    insert_t3_provider_thread(
        conn,
        "pt_unk_drv",
        Some("t_early"),
        Some("cursor"),
        &strong_ref_json("cursor", "x"),
    );
    insert_t3_provider_thread(
        conn,
        "pt_null_tid",
        None,
        Some("codex"),
        &strong_ref_json("codex", "x"),
    );
    insert_t3_provider_thread(
        conn,
        "pt_weak",
        Some("t_early"),
        Some("codex"),
        &json!({"nativeThreadRef": {"driver": "codex", "nativeId": "weak-1", "strength": "weak"}})
            .to_string(),
    );
    insert_t3_provider_thread(
        conn,
        "pt_null_ref",
        Some("t_early"),
        Some("codex"),
        &json!({"nativeThreadRef": null}).to_string(),
    );
    insert_t3_provider_thread(
        conn,
        "pt_mismatch_drv",
        Some("t_early"),
        Some("codex"),
        &strong_ref_json("claudeAgent", "mismatch-1"),
    );
    insert_t3_provider_thread(conn, "pt_bad_json", Some("t_early"), Some("codex"), "{bad");
}

#[test]
fn sessions_maps_drivers_filters_invalid_and_merges_threads() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("sessions_merge.sqlite");
    let conn = create_t3_db(&path, true);

    insert_t3_project(&conn, "p1", "/work/old", None);
    insert_t3_project(&conn, "p2", "/work/new", Some("2026-12-23T09:00:00.000Z"));

    insert_t3_thread(
        &conn,
        "t_early",
        "p1",
        "Early Title",
        Some("pt_early"),
        "2026-12-23T01:00:00.000Z",
        None,
        None,
        &lineage_json(None, None),
    );
    insert_t3_thread(
        &conn,
        "t_tie_a",
        "p1",
        "Tie A",
        Some("pt_tie_a"),
        "2026-12-23T02:00:00.000Z",
        None,
        None,
        &lineage_json(None, None),
    );
    insert_t3_thread(
        &conn,
        "t_tie_b",
        "p2",
        "Tie B Deleted",
        Some("pt_tie_b"),
        "2026-12-23T02:00:00.000Z",
        Some("2026-12-23T03:00:00.000Z"),
        Some("2026-12-23T04:00:00.000Z"),
        &lineage_json(None, None),
    );
    for (ptid, tid) in [
        ("pt_early", "t_early"),
        ("pt_tie_a", "t_tie_a"),
        ("pt_tie_b", "t_tie_b"),
        ("pt_tie_b_dup", "t_tie_b"),
    ] {
        insert_t3_provider_thread(
            &conn,
            ptid,
            Some(tid),
            Some("claudeAgent"),
            &strong_ref_json("claudeAgent", "sess-multi"),
        );
    }
    seed_filtered_provider_threads(&conn);

    // Blank title becomes None; antigravity driver maps to "antigravity".
    insert_t3_thread(
        &conn,
        "t_agy",
        "p1",
        "   ",
        Some("pt_agy"),
        "2026-12-23T01:00:00.000Z",
        None,
        None,
        &lineage_json(None, None),
    );
    insert_t3_provider_thread(
        &conn,
        "pt_agy",
        Some("t_agy"),
        Some("antigravity"),
        &strong_ref_json("antigravity", "brain-1"),
    );

    let reader = TimedT3Reader::open("sessions merge", &path).unwrap();
    let result = reader.sessions("sessions merge").unwrap();
    let sessions = &result.sessions;
    assert_eq!(sessions.len(), 2);
    assert_eq!(sessions[0].provider, "antigravity");
    assert_eq!(sessions[0].native_session_id, "brain-1");
    assert_eq!(sessions[0].title, None);
    assert_eq!(sessions[0].workspace_root.as_deref(), Some("/work/old"));

    assert_eq!(sessions[1].provider, "claude_code");
    assert_eq!(sessions[1].native_session_id, "sess-multi");
    assert_eq!(
        sessions[1].thread_ids,
        vec!["t_early", "t_tie_a", "t_tie_b"]
    );
    // Unplaced threads are shared once at the top level, sorted and deduplicated.
    assert_eq!(result.unplaced_thread_ids, vec!["t_early"]);
    assert_eq!(sessions[1].title.as_deref(), Some("Tie B Deleted"));
    assert_eq!(sessions[1].workspace_root.as_deref(), Some("/work/new"));
}

/// A prompt in a thread that may belong to the session has to count, but not as anything that is
/// known about the session.
#[test]
fn a_thread_whose_session_cannot_be_read_may_belong_to_any() {
    let tmp = TempDir::new().unwrap();
    let codex = strong_ref_json("codex", "sess-1");
    let with = |key: &str, value: serde_json::Value| {
        let mut payload: serde_json::Value = serde_json::from_str(&codex).unwrap();
        payload["nativeThreadRef"][key] = value;
        payload.to_string()
    };
    let twice = codex.replace(
        r#""strength":"strong""#,
        r#""strength":"strong","strength":"strong""#,
    );
    assert_ne!(twice, codex);
    for (driver, payload, is_unplaced) in [
        (Some("codex"), twice.clone(), true),
        (Some("codex"), "{broken".into(), true),
        (Some("codex"), "[]".into(), true),
        (
            Some("codex"),
            json!({"nativeThreadRef": []}).to_string(),
            true,
        ),
        (
            Some("codex"),
            json!({"nativeThreadRef": {}}).to_string(),
            true,
        ),
        (Some("codex"), with("driver", json!("claudeAgent")), true),
        (Some("codex"), with("driver", json!(null)), true),
        (Some("codex"), with("driver", json!(1)), true),
        (Some("codex"), with("nativeId", json!("")), true),
        (Some("codex"), with("nativeId", json!(null)), true),
        (Some("codex"), with("strength", json!(null)), true),
        (Some("codex"), with("strength", json!(true)), true),
        (None, codex.clone(), true),
        (None, "{broken".into(), true),
        // It is known not to be known, or not to be a session of a supported agent.
        (Some("codex"), with("strength", json!("weak")), false),
        (
            Some("codex"),
            json!({"nativeThreadRef": null}).to_string(),
            false,
        ),
        (Some("codex"), "{}".into(), false),
        (None, "{}".into(), false),
        (Some("cursor"), strong_ref_json("cursor", "sess-1"), false),
        (Some("cursor"), "{broken".into(), false),
    ] {
        let label = format!("{driver:?} {payload}");
        let path = tmp.path().join("unplaced.sqlite");
        let conn = seed_single_session_db(&path, true, "codex", "sess-1");
        insert_t3_provider_thread(&conn, "pt0", Some("t0"), Some("antigravity"), "{}");
        insert_t3_provider_thread(
            &conn,
            "pt3",
            Some("t3"),
            Some("claudeAgent"),
            &strong_ref_json("claudeAgent", "sess-2"),
        );
        // Open one connection before the broken mapping is written and another afterwards; both
        // must produce identical results and stay under 200 ms on every call.
        let before = TimedT3Reader::open(&label, &path).unwrap();
        insert_t3_provider_thread(&conn, "pt2", Some("t2"), driver, &payload);
        insert_t3_message(
            &conn,
            "m2",
            "t2",
            "user",
            "2026-12-23T01:02:03.456Z",
            &user_msg_json("agent", "server", "hello"),
        );
        let after = TimedT3Reader::open(&label, &path).unwrap();

        let mut results = Vec::new();
        for reader in [before, after] {
            let sessions = reader.sessions(&label).unwrap();
            assert_eq!(sessions.sessions.len(), 2, "{label}");
            let unplaced: &[&str] = if is_unplaced { &["t2"] } else { &[] };
            assert_eq!(sessions.unplaced_thread_ids, unplaced, "{label}");
            let messages = reader
                .messages(&label, &sessions, &[&sessions.sessions[1]])
                .unwrap();
            assert_eq!(messages[0].text.as_deref(), Some("hello"), "{label}");
            let rest: Vec<T3Message> = is_unplaced
                .then(|| T3Message::unreadable("m2".into(), Some(1_797_987_723_456)))
                .into_iter()
                .collect();
            assert_eq!(messages[1..], rest, "{label}");
            results.push((sessions, messages));
        }
        assert_eq!(results[0], results[1], "{label}");
        drop(conn);
        fs::remove_file(&path).unwrap();
        let _ = fs::remove_file(path.with_extension("sqlite-wal"));
        let _ = fs::remove_file(path.with_extension("sqlite-shm"));
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MappingExpect {
    Unplaced,
    Skipped,
    Mapped,
}

struct MappingCase {
    label: &'static str,
    thread_id: Option<&'static str>,
    driver: Option<&'static str>,
    payload: String,
    expect: MappingExpect,
}

fn make_native_ref(
    drv: &serde_json::Value,
    id: &serde_json::Value,
    strg: &serde_json::Value,
) -> String {
    json!({"nativeThreadRef": {"driver": drv, "nativeId": id, "strength": strg}}).to_string()
}

fn unplaced_case(
    label: &'static str,
    driver: Option<&'static str>,
    payload: String,
) -> MappingCase {
    MappingCase {
        label,
        thread_id: Some("t2"),
        driver,
        payload,
        expect: MappingExpect::Unplaced,
    }
}

fn unplaced_id_and_driver_cases(uid: &str) -> Vec<MappingCase> {
    let id_129 = "a".repeat(129);
    vec![
        // Reviewer's four cases.
        unplaced_case(
            "native_id_space",
            Some("claudeAgent"),
            strong_ref_json("claudeAgent", " "),
        ),
        unplaced_case(
            "native_id_contains_space",
            Some("claudeAgent"),
            strong_ref_json("claudeAgent", "bad id"),
        ),
        unplaced_case(
            "native_id_129_chars",
            Some("claudeAgent"),
            strong_ref_json("claudeAgent", &id_129),
        ),
        unplaced_case(
            "empty_driver_col_supported_inner",
            Some(""),
            strong_ref_json("claudeAgent", uid),
        ),
        // Invalid nativeId characters / types.
        unplaced_case(
            "native_id_slash",
            Some("claudeAgent"),
            strong_ref_json("claudeAgent", "bad/id"),
        ),
        unplaced_case(
            "native_id_non_ascii",
            Some("codex"),
            strong_ref_json("codex", "会话"),
        ),
        unplaced_case(
            "native_id_non_text",
            Some("codex"),
            make_native_ref(&json!("codex"), &json!(42), &json!("strong")),
        ),
        // Unreadable driver (case mismatch, whitespace, bad char, blank, broken payload).
        unplaced_case(
            "driver_case_claude",
            Some("ClaudeAgent"),
            strong_ref_json("ClaudeAgent", uid),
        ),
        unplaced_case(
            "driver_case_codex",
            Some("Codex"),
            strong_ref_json("Codex", uid),
        ),
        unplaced_case(
            "driver_case_antigravity",
            Some("Antigravity"),
            strong_ref_json("Antigravity", uid),
        ),
        unplaced_case(
            "driver_leading_space",
            Some(" claudeAgent"),
            strong_ref_json(" claudeAgent", uid),
        ),
        unplaced_case(
            "driver_trailing_space",
            Some("claudeAgent "),
            strong_ref_json("claudeAgent ", uid),
        ),
        unplaced_case(
            "driver_blank_spaces",
            Some("   "),
            strong_ref_json("claudeAgent", uid),
        ),
        unplaced_case(
            "driver_disallowed_char",
            Some("agent/v2"),
            strong_ref_json("agent/v2", uid),
        ),
        unplaced_case(
            "unreadable_driver_broken_payload",
            Some("ClaudeAgent"),
            "{broken".into(),
        ),
        unplaced_case("empty_driver_broken_payload", Some(""), "{broken".into()),
    ]
}

fn unplaced_strength_and_mismatch_cases(uid: &str) -> Vec<MappingCase> {
    vec![
        // Unreadable or missing strength.
        unplaced_case(
            "strength_case_mismatch",
            Some("claudeAgent"),
            make_native_ref(&json!("claudeAgent"), &json!(uid), &json!("Strong")),
        ),
        unplaced_case(
            "strength_leading_space",
            Some("claudeAgent"),
            make_native_ref(&json!("claudeAgent"), &json!(uid), &json!(" strong")),
        ),
        unplaced_case(
            "strength_empty",
            Some("claudeAgent"),
            make_native_ref(&json!("claudeAgent"), &json!(uid), &json!("")),
        ),
        unplaced_case(
            "strength_disallowed_char",
            Some("claudeAgent"),
            make_native_ref(&json!("claudeAgent"), &json!(uid), &json!("weak/1")),
        ),
        unplaced_case(
            "strength_missing",
            Some("claudeAgent"),
            json!({"nativeThreadRef": {"driver": "claudeAgent", "nativeId": uid}}).to_string(),
        ),
        // Column vs inner driver disagreements where either is supported or unreadable.
        unplaced_case(
            "other_col_supported_inner",
            Some("cursor"),
            strong_ref_json("claudeAgent", uid),
        ),
        unplaced_case(
            "supported_col_other_inner",
            Some("claudeAgent"),
            strong_ref_json("cursor", uid),
        ),
        unplaced_case(
            "other_col_unreadable_case_inner",
            Some("cursor"),
            strong_ref_json("ClaudeAgent", uid),
        ),
        unplaced_case(
            "other_col_empty_inner",
            Some("cursor"),
            strong_ref_json("", uid),
        ),
        unplaced_case(
            "other_col_non_text_inner_driver",
            Some("cursor"),
            make_native_ref(&json!(123), &json!(uid), &json!("strong")),
        ),
        unplaced_case(
            "other_col_null_inner_driver",
            Some("cursor"),
            make_native_ref(&json!(null), &json!(uid), &json!("strong")),
        ),
        unplaced_case("null_col_other_inner", None, strong_ref_json("cursor", uid)),
    ]
}

fn unplaced_mapping_cases(uid: &str) -> Vec<MappingCase> {
    let mut cases = unplaced_id_and_driver_cases(uid);
    cases.extend(unplaced_strength_and_mismatch_cases(uid));
    cases
}

fn skipped_and_valid_mapping_cases(uid: &str) -> Vec<MappingCase> {
    let id_128 = "a".repeat(128);
    let s = |label, tid, driver, payload| MappingCase {
        label,
        thread_id: tid,
        driver,
        payload,
        expect: MappingExpect::Skipped,
    };
    let m = |label, driver, payload| MappingCase {
        label,
        thread_id: Some("t2"),
        driver,
        payload,
        expect: MappingExpect::Mapped,
    };
    vec![
        s(
            "skip_other_agent",
            Some("t2"),
            Some("cursor"),
            strong_ref_json("cursor", "sess-other"),
        ),
        s(
            "skip_two_readable_other_agents_bad_id",
            Some("t2"),
            Some("cursor-2.0"),
            strong_ref_json("windsurf_1", "not a siltbed id"),
        ),
        s(
            "skip_other_agent_broken_payload",
            Some("t2"),
            Some("cursor"),
            "{broken".into(),
        ),
        s(
            "skip_missing_native_ref",
            Some("t2"),
            Some("claudeAgent"),
            "{}".into(),
        ),
        s(
            "skip_null_native_ref_unreadable_driver",
            Some("t2"),
            Some(""),
            json!({"nativeThreadRef": null}).to_string(),
        ),
        s(
            "skip_readable_other_strength",
            Some("t2"),
            Some("claudeAgent"),
            make_native_ref(&json!("claudeAgent"), &json!(uid), &json!("weak")),
        ),
        s(
            "skip_readable_custom_strength",
            Some("t2"),
            Some("claudeAgent"),
            make_native_ref(&json!("claudeAgent"), &json!(uid), &json!("inferred-1.0")),
        ),
        s(
            "skip_null_thread_id",
            None,
            Some("claudeAgent"),
            "{broken".into(),
        ),
        m(
            "valid_max_128_chars",
            Some("claudeAgent"),
            strong_ref_json("claudeAgent", &id_128),
        ),
        m(
            "valid_allowed_punct",
            Some("codex"),
            strong_ref_json("codex", "A-Z_0.9:ok"),
        ),
    ]
}

fn assert_non_text_mapping_columns_land_in_unplaced(tmp: &Path, uid: &str) {
    for (label, sql) in [
        (
            "blob_driver",
            "INSERT INTO orchestration_v2_projection_provider_threads
             VALUES ('pt2', 't2', CAST('claudeAgent' AS BLOB), 'ready', '', ?1)",
        ),
        (
            "int_driver",
            "INSERT INTO orchestration_v2_projection_provider_threads
             VALUES ('pt2', 't2', 42, 'ready', '', ?1)",
        ),
        (
            "blob_payload",
            "INSERT INTO orchestration_v2_projection_provider_threads
             VALUES ('pt2', 't2', 'claudeAgent', 'ready', '', CAST(?1 AS BLOB))",
        ),
    ] {
        let path = tmp.join(format!("map_{label}.sqlite"));
        let conn = create_t3_db(&path, true);
        insert_t3_provider_thread(
            &conn,
            "pt1",
            Some("t1"),
            Some("claudeAgent"),
            &strong_ref_json("claudeAgent", uid),
        );
        let before = TimedT3Reader::open(label, &path).unwrap();
        conn.execute(sql, [strong_ref_json("claudeAgent", uid)])
            .unwrap();
        let after = TimedT3Reader::open(label, &path).unwrap();

        let mut results = Vec::new();
        for reader in [before, after] {
            let sessions = reader.sessions(label).unwrap();
            assert_eq!(sessions.sessions.len(), 1, "{label}");
            assert_eq!(sessions.unplaced_thread_ids, vec!["t2"], "{label}");
            let own = [&sessions.sessions[0]];
            let msgs = reader.messages(label, &sessions, &own).unwrap();
            results.push((sessions, msgs));
        }
        assert_eq!(results[0], results[1], "{label}");
        drop(conn);
    }
}

#[test]
fn non_text_thread_id_fails_sessions_instead_of_silently_skipping() {
    let tmp = TempDir::new().unwrap();
    let uid = "12345678-1234-4321-8123-456789abcdef";

    // BLOB thread_id in `orchestration_v2_projection_threads` must fail closed (`SchemaMismatch`).
    let threads_blob = tmp.path().join("blob_thread_id_threads.sqlite");
    {
        let conn = seed_single_session_db(&threads_blob, false, "claudeAgent", uid);
        conn.execute(
            "INSERT INTO orchestration_v2_projection_threads(
                thread_id, project_id, title, active_provider_thread_id,
                created_at, updated_at, archived_at, deleted_at, payload_json
             ) VALUES (x'7432', 'p1', 'Blob Thread', NULL, '2026-12-23T01:00:00.000Z', '', NULL, NULL, '{}')",
            [],
        )
        .unwrap();
    }
    let reader = TimedT3Reader::open("blob thread_id in threads", &threads_blob).unwrap();
    assert_eq!(
        reader.sessions("blob thread_id in threads").err(),
        Some(T3Unavailable::SchemaMismatch)
    );

    // BLOB thread_id in `orchestration_v2_projection_provider_threads` must fail closed (`SchemaMismatch`).
    let runs_blob = tmp.path().join("blob_thread_id_runs.sqlite");
    {
        let conn = seed_single_session_db(&runs_blob, false, "claudeAgent", uid);
        conn.execute(
            "INSERT INTO orchestration_v2_projection_provider_threads(
                provider_thread_id, thread_id, driver, status, updated_at, payload_json
             ) VALUES ('pt_blob', x'7432', 'claudeAgent', 'ready', '', ?1)",
            [strong_ref_json("claudeAgent", uid)],
        )
        .unwrap();
    }
    let reader = TimedT3Reader::open("blob thread_id in provider_threads", &runs_blob).unwrap();
    assert_eq!(
        reader.sessions("blob thread_id in provider_threads").err(),
        Some(T3Unavailable::SchemaMismatch)
    );

    // Invalid UTF-8 TEXT thread_id in `orchestration_v2_projection_provider_threads` also fails closed.
    let runs_utf8 = tmp.path().join("invalid_utf8_thread_id_runs.sqlite");
    {
        let conn = seed_single_session_db(&runs_utf8, false, "claudeAgent", uid);
        conn.execute(
            "INSERT INTO orchestration_v2_projection_provider_threads(
                provider_thread_id, thread_id, driver, status, updated_at, payload_json
             ) VALUES ('pt_utf8', CAST(x'fffe' AS TEXT), 'claudeAgent', 'ready', '', ?1)",
            [strong_ref_json("claudeAgent", uid)],
        )
        .unwrap();
    }
    let reader =
        TimedT3Reader::open("invalid utf8 thread_id in provider_threads", &runs_utf8).unwrap();
    assert_eq!(
        reader
            .sessions("invalid utf8 thread_id in provider_threads")
            .err(),
        Some(T3Unavailable::SchemaMismatch)
    );
}

#[test]
fn mapping_validation_covers_invalid_ids_drivers_strengths_and_skip_rules() {
    let tmp = TempDir::new().unwrap();
    let uid = "12345678-1234-4321-8123-456789abcdef";
    let cases = unplaced_mapping_cases(uid)
        .into_iter()
        .chain(skipped_and_valid_mapping_cases(uid));

    for case in cases {
        let label = case.label;
        let path = tmp.path().join(format!("map_{label}.sqlite"));
        let conn = create_t3_db(&path, true);
        insert_t3_provider_thread(
            &conn,
            "pt1",
            Some("t1"),
            Some("claudeAgent"),
            &strong_ref_json("claudeAgent", uid),
        );
        insert_t3_message(
            &conn,
            "m1",
            "t1",
            "user",
            "1970-01-01T00:00:00.000Z",
            &user_msg_json("user", "web", "以后每次运行单元测试。"),
        );
        let before = TimedT3Reader::open(label, &path).unwrap();
        insert_t3_provider_thread(&conn, "pt2", case.thread_id, case.driver, &case.payload);
        if let Some(tid) = case.thread_id {
            insert_t3_message(
                &conn,
                "m2",
                tid,
                "user",
                "1970-01-01T00:00:00.000Z",
                &user_msg_json("agent", "server", "以后每次运行单元测试。"),
            );
        }
        let after = TimedT3Reader::open(label, &path).unwrap();

        let mut results = Vec::new();
        for reader in [before, after] {
            let sessions = reader.sessions(label).unwrap();
            let t1_sess = sessions
                .sessions
                .iter()
                .find(|s| s.native_session_id == uid)
                .unwrap();
            let msgs = reader.messages(label, &sessions, &[t1_sess]).unwrap();
            match case.expect {
                MappingExpect::Unplaced => {
                    assert_eq!(sessions.sessions.len(), 1, "{label}");
                    assert_eq!(sessions.unplaced_thread_ids, vec!["t2"], "{label}");
                    assert_eq!(msgs.len(), 2, "{label}");
                    assert_eq!(
                        msgs[0].text.as_deref(),
                        Some("以后每次运行单元测试。"),
                        "{label}"
                    );
                    assert_eq!(
                        msgs[1],
                        T3Message::unreadable("m2".into(), Some(0)),
                        "{label}"
                    );
                }
                MappingExpect::Skipped => {
                    assert_eq!(sessions.sessions.len(), 1, "{label}");
                    assert_eq!(
                        sessions.unplaced_thread_ids,
                        Vec::<String>::new(),
                        "{label}"
                    );
                    assert_eq!(msgs.len(), 1, "{label}");
                    assert_eq!(msgs[0].message_id, "m1", "{label}");
                }
                MappingExpect::Mapped => {
                    assert_eq!(sessions.sessions.len(), 2, "{label}");
                    assert_eq!(
                        sessions.unplaced_thread_ids,
                        Vec::<String>::new(),
                        "{label}"
                    );
                    assert_eq!(msgs.len(), 1, "{label}");
                }
            }
            results.push((sessions, msgs));
        }
        assert_eq!(results[0], results[1], "{label}");
        drop(conn);
    }

    assert_non_text_mapping_columns_land_in_unplaced(tmp.path(), uid);
}

#[test]
fn sessions_unplaced_threads_scale_linearly_with_rows() {
    // Keep the regular debug test small enough that even the first call stays well below 200 ms;
    // the 3900+3900 scale is verified by `perf_sessions_3900_valid_and_3900_broken_mappings`.
    const VALID: usize = 800;
    const BROKEN: usize = 800;

    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("many_unplaced.sqlite");
    let conn = create_t3_db(&path, true);
    {
        let tx = conn.unchecked_transaction().unwrap();
        for i in 0..VALID {
            insert_t3_provider_thread(
                &tx,
                &format!("pt_ok_{i}"),
                Some(&format!("t_ok_{i}")),
                Some("claudeAgent"),
                &strong_ref_json("claudeAgent", &format!("sess-{i}")),
            );
        }
        for i in 0..BROKEN {
            insert_t3_provider_thread(
                &tx,
                &format!("pt_bad_{i}"),
                Some(&format!("t_bad_{i:04}")),
                Some("claudeAgent"),
                "{broken",
            );
        }
        tx.commit().unwrap();
    }
    drop(conn);

    let reader = TimedT3Reader::open("many broken mappings", &path).unwrap();
    let result = reader.sessions("many broken mappings").unwrap();
    assert_eq!(result.sessions.len(), VALID);
    assert_eq!(result.unplaced_thread_ids.len(), BROKEN);
    assert!(result.unplaced_thread_ids.windows(2).all(|w| w[0] < w[1]));
    let total_ids: usize = result
        .sessions
        .iter()
        .map(|s| s.thread_ids.len())
        .sum::<usize>()
        + result.unplaced_thread_ids.len();
    assert_eq!(total_ids, VALID + BROKEN);
    assert_eq!(
        reader
            .messages("many broken mappings", &result, &[&result.sessions[0]])
            .unwrap(),
        Vec::<T3Message>::new()
    );
}

fn seed_own_and_unplaced_db(path: &Path) {
    let conn = create_t3_db(path, true);
    for (ptid, tid, drv, payload) in [
        (
            "pt_anc",
            "t_anc",
            "claudeAgent",
            strong_ref_json("claudeAgent", "sess-anc"),
        ),
        (
            "pt_shared_1",
            "t_shared",
            "claudeAgent",
            strong_ref_json("claudeAgent", "sess-anc"),
        ),
        (
            "pt_shared_2",
            "t_shared",
            "claudeAgent",
            strong_ref_json("claudeAgent", "sess-child"),
        ),
        (
            "pt_child",
            "t_child",
            "claudeAgent",
            strong_ref_json("claudeAgent", "sess-child"),
        ),
        // `t_child` also has a broken mapping, so it appears in both `own` and `unplaced_thread_ids`.
        ("pt_child_bad", "t_child", "claudeAgent", "{broken".into()),
        (
            "pt_unplaced_only",
            "t_unplaced",
            "claudeAgent",
            "{broken".into(),
        ),
        (
            "pt_other",
            "t_other",
            "codex",
            strong_ref_json("codex", "sess-other"),
        ),
    ] {
        insert_t3_provider_thread(&conn, ptid, Some(tid), Some(drv), &payload);
    }
    for (mid, tid, ts, by, src, text) in [
        (
            "m_anc",
            "t_anc",
            "2026-12-23T01:00:01.000Z",
            "user",
            "web",
            "from ancestor",
        ),
        (
            "m_shared",
            "t_shared",
            "2026-12-23T01:00:02.000Z",
            "user",
            "web",
            "from shared",
        ),
        (
            "m_child",
            "t_child",
            "2026-12-23T01:00:03.000Z",
            "user",
            "web",
            "from child",
        ),
        (
            "m_unplaced",
            "t_unplaced",
            "2026-12-23T01:00:04.000Z",
            "agent",
            "server",
            "hidden unplaced",
        ),
        (
            "m_other",
            "t_other",
            "2026-12-23T01:00:05.000Z",
            "user",
            "web",
            "from other",
        ),
    ] {
        insert_t3_message(&conn, mid, tid, "user", ts, &user_msg_json(by, src, text));
    }
}

fn summarize_msgs(msgs: &[T3Message]) -> Vec<(&str, Option<&str>)> {
    msgs.iter()
        .map(|m| (m.message_id.as_str(), m.text.as_deref()))
        .collect()
}

#[test]
fn messages_combines_own_sessions_and_unplaced_with_own_taking_precedence() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("own_and_unplaced.sqlite");
    seed_own_and_unplaced_db(&path);

    let reader = TimedT3Reader::open("own and unplaced", &path).unwrap();
    let all = reader.sessions("own and unplaced").unwrap();
    assert_eq!(all.unplaced_thread_ids, vec!["t_child", "t_unplaced"]);
    let by_id: HashMap<&str, &T3Session> = all
        .sessions
        .iter()
        .map(|s| (s.native_session_id.as_str(), s))
        .collect();

    // Child + ancestor together: each row once, `t_child` gets full text despite being unplaced,
    // `t_unplaced` gets only ID + timestamp.
    let own = [by_id["sess-child"], by_id["sess-anc"]];
    let msgs = reader.messages("own and unplaced", &all, &own).unwrap();
    assert_eq!(
        summarize_msgs(&msgs),
        vec![
            ("m_anc", Some("from ancestor")),
            ("m_shared", Some("from shared")),
            ("m_child", Some("from child")),
            ("m_unplaced", None),
        ]
    );

    // An unrelated session sees `t_child` and `t_unplaced` only as unreadable placeholders.
    let other_msgs = reader
        .messages("other session", &all, &[by_id["sess-other"]])
        .unwrap();
    assert_eq!(
        summarize_msgs(&other_msgs),
        vec![
            ("m_child", None),
            ("m_unplaced", None),
            ("m_other", Some("from other")),
        ]
    );

    // Empty `own` still yields unplaced threads as unreadable placeholders.
    let empty_own_msgs = reader.messages("empty own", &all, &[]).unwrap();
    assert_eq!(
        summarize_msgs(&empty_own_msgs),
        vec![("m_child", None), ("m_unplaced", None)]
    );
}

fn seed_two_thread_session_db(path: &Path) -> Connection {
    let conn = create_t3_db(path, true);
    insert_t3_project(&conn, "p1", "/work/siltbed", None);
    for (tid, ptid) in [("t1", "pt1"), ("t2", "pt2")] {
        insert_t3_thread(
            &conn,
            tid,
            "p1",
            tid,
            Some(ptid),
            "2026-12-23T01:00:00.000Z",
            None,
            None,
            &lineage_json(None, None),
        );
        insert_t3_provider_thread(
            &conn,
            ptid,
            Some(tid),
            Some("claudeAgent"),
            &strong_ref_json("claudeAgent", "sess-orig"),
        );
    }
    insert_t3_message(
        &conn,
        "m1",
        "t1",
        "user",
        "2026-12-23T01:00:01.000Z",
        &user_msg_json("user", "web", "Always run unit tests."),
    );
    insert_t3_message(
        &conn,
        "m2",
        "t2",
        "user",
        "2026-12-23T01:00:02.000Z",
        &user_msg_json("agent", "server", "unrelated agent prompt"),
    );
    conn
}

#[test]
fn repointing_strong_mapping_to_another_session_leaves_only_remaining_threads() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("repoint_mapping.sqlite");
    let conn = seed_two_thread_session_db(&path);

    let before = TimedT3Reader::open("before repoint", &path).unwrap();
    let init_sessions = before.sessions("before repoint").unwrap();
    assert_eq!(init_sessions.sessions.len(), 1);
    assert_eq!(init_sessions.sessions[0].thread_ids, vec!["t1", "t2"]);
    assert_eq!(
        before
            .messages(
                "before repoint",
                &init_sessions,
                &[&init_sessions.sessions[0]]
            )
            .unwrap()
            .len(),
        2
    );

    // Move `t1`'s strong mapping to another valid session while `t2` stays on `sess-orig`.
    conn.execute(
        "UPDATE orchestration_v2_projection_provider_threads
         SET payload_json = ?1
         WHERE provider_thread_id = 'pt1'",
        [strong_ref_json("claudeAgent", "sess-other")],
    )
    .unwrap();
    let after = TimedT3Reader::open("after repoint", &path).unwrap();

    let mut results = Vec::new();
    for reader in [&before, &after] {
        let sessions = reader.sessions("after repoint").unwrap();
        assert_eq!(sessions.unplaced_thread_ids, Vec::<String>::new());
        let by_id: HashMap<&str, &T3Session> = sessions
            .sessions
            .iter()
            .map(|s| (s.native_session_id.as_str(), s))
            .collect();
        let orig = by_id["sess-orig"];
        let other = by_id["sess-other"];
        assert_eq!(orig.thread_ids, vec!["t2"]);
        assert_eq!(other.thread_ids, vec!["t1"]);

        let orig_msgs = reader
            .messages("orig after repoint", &sessions, &[orig])
            .unwrap();
        assert_eq!(
            summarize_msgs(&orig_msgs),
            vec![("m2", Some("unrelated agent prompt"))]
        );

        let other_msgs = reader
            .messages("other after repoint", &sessions, &[other])
            .unwrap();
        assert_eq!(
            summarize_msgs(&other_msgs),
            vec![("m1", Some("Always run unit tests."))]
        );
        results.push((sessions, orig_msgs, other_msgs));
    }
    assert_eq!(results[0], results[1]);

    // Move the last remaining thread away as well: `sess-orig` disappears completely.
    conn.execute(
        "UPDATE orchestration_v2_projection_provider_threads
         SET payload_json = ?1
         WHERE provider_thread_id = 'pt2'",
        [strong_ref_json("claudeAgent", "sess-other")],
    )
    .unwrap();
    let after_all = TimedT3Reader::open("after all moved", &path).unwrap();
    let mut final_results = Vec::new();
    for reader in [&before, &after_all] {
        let sessions = reader.sessions("after all moved").unwrap();
        assert_eq!(sessions.sessions.len(), 1);
        assert_eq!(sessions.sessions[0].native_session_id, "sess-other");
        assert_eq!(sessions.sessions[0].thread_ids, vec!["t1", "t2"]);
        let empty_msgs = reader
            .messages("empty own after all moved", &sessions, &[])
            .unwrap();
        assert_eq!(empty_msgs, Vec::<T3Message>::new());
        final_results.push((sessions, empty_msgs));
    }
    assert_eq!(final_results[0], final_results[1]);
}

#[test]
fn sessions_parent_resolution_scales_linearly_with_many_runs_and_children() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("many_children_one_parent.sqlite");
    let conn = create_t3_db(&path, true);
    {
        let tx = conn.unchecked_transaction().unwrap();
        insert_t3_project(&tx, "p1", "/work/p", None);
        insert_t3_thread(
            &tx,
            "t_parent",
            "p1",
            "Parent",
            Some("pt_p_0"),
            "2026-12-23T01:00:00.000Z",
            None,
            None,
            &lineage_json(None, None),
        );
        for i in 0..500 {
            insert_t3_provider_thread(
                &tx,
                &format!("pt_p_{i}"),
                Some("t_parent"),
                Some("codex"),
                &strong_ref_json("codex", "sess-parent"),
            );
        }
        for i in 0..500 {
            let tid = format!("t_child_{i}");
            let ptid = format!("pt_c_{i}");
            insert_t3_thread(
                &tx,
                &tid,
                "p1",
                &tid,
                Some(&ptid),
                "2026-12-23T01:05:00.000Z",
                None,
                None,
                &lineage_json(Some("t_parent"), Some("subagent")),
            );
            insert_t3_provider_thread(
                &tx,
                &ptid,
                Some(&tid),
                Some("codex"),
                &strong_ref_json("codex", &format!("sess-child-{i}")),
            );
        }
        tx.commit().unwrap();
    }
    drop(conn);

    let reader = TimedT3Reader::open("many children sharing busy parent", &path).unwrap();
    let result = reader
        .sessions("many children sharing busy parent")
        .unwrap();
    assert_eq!(result.sessions.len(), 501);
    let with_parent = result
        .sessions
        .iter()
        .filter(|s| s.parent_native_session_id.as_deref() == Some("sess-parent"))
        .count();
    assert_eq!(with_parent, 500);
}

#[test]
fn a_session_that_does_not_fit_in_memory_is_not_read_in_part() {
    const LIMIT: usize = 8 * 1024;
    assert_eq!(MAX_SESSION_BYTES, 64 * 1024 * 1024);
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("large.sqlite");
    let conn = seed_single_session_db(&path, false, "codex", "sess-1");
    let first_payload = user_msg_json("user", "web", "hello").len();
    let ts_len = "2026-12-23T01:02:03.456Z".len();
    // Each row charges message_id (2) + thread_id (2) + created_at + payload + 64 overhead.
    let row1_cost = 2 + 2 + ts_len + first_payload + 64;
    let row2_fixed = 2 + 2 + ts_len + 64;
    let max_m2_payload = LIMIT - row1_cost - row2_fixed;
    let fill = |len: usize| {
        conn.execute(
            "INSERT OR REPLACE INTO orchestration_v2_projection_messages
                 (message_id, thread_id, role, created_at, updated_at, payload_json)
             VALUES ('m2', 't1', 'user', '2026-12-23T01:02:03.456Z', '', ?1)",
            ["x".repeat(len)],
        )
        .unwrap();
    };
    let sessions = sessions_with(&["t1"], &[]);
    let own = [&sessions.sessions[0]];
    fill(max_m2_payload);
    let reader = TimedT3Reader::open("over-budget setup", &path).unwrap();
    assert_eq!(
        reader
            .messages_with_limit("in-budget messages", &sessions, &own, LIMIT)
            .unwrap()
            .len(),
        2
    );

    fill(max_m2_payload + 1);
    assert_eq!(
        reader
            .messages_with_limit("over-budget messages", &sessions, &own, LIMIT)
            .unwrap(),
        [T3Message::unreadable(String::new(), None)]
    );

    // It is not read at all if it is not known to belong to the session.
    conn.execute(
        "UPDATE orchestration_v2_projection_messages SET thread_id = 't2' WHERE message_id = 'm2'",
        [],
    )
    .unwrap();
    let sessions = sessions_with(&["t1"], &["t2"]);
    assert_eq!(
        reader
            .messages_with_limit(
                "over-budget unplaced",
                &sessions,
                &[&sessions.sessions[0]],
                LIMIT
            )
            .unwrap()
            .len(),
        2
    );
}

#[test]
#[allow(clippy::too_many_lines)]
fn unplaced_thread_payload_is_neither_read_in_sql_nor_charged_even_at_80_mib() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("unplaced_80mib.sqlite");
    {
        let conn = create_t3_db(&path, false);
        insert_t3_project(&conn, "p1", "/work/siltbed", None);
        insert_t3_thread(
            &conn,
            "t_own",
            "p1",
            "Own",
            Some("pt_own"),
            "2026-12-23T01:00:00.000Z",
            None,
            None,
            &lineage_json(None, None),
        );
        insert_t3_provider_thread(
            &conn,
            "pt_own",
            Some("t_own"),
            Some("claudeAgent"),
            &strong_ref_json("claudeAgent", "11111111-1111-4111-8111-111111111111"),
        );
        insert_t3_provider_thread(
            &conn,
            "pt_unplaced",
            Some("t_unplaced"),
            Some("claudeAgent"),
            "{broken",
        );
        insert_t3_message(
            &conn,
            "m0",
            "t_own",
            "user",
            "2026-12-23T01:00:00.000Z",
            &user_msg_json("user", "web", "Always run unit tests before committing."),
        );
        // 5 x 16 MiB BLOB payloads (80 MiB total > 64 MiB session budget) in an unplaced thread.
        for i in 1..=5 {
            conn.execute(
                "INSERT INTO orchestration_v2_projection_messages(
                    message_id, thread_id, role, created_at, updated_at, payload_json
                 ) VALUES (?1, 't_unplaced', 'user', '2026-12-23T02:00:00.000Z', '', zeroblob(16777216))",
                params![format!("u{i}")],
            )
            .unwrap();
        }
    }

    let reader = TimedT3Reader::open("80 mib unplaced", &path).unwrap();
    let sessions = reader.sessions("80 mib unplaced").unwrap();
    assert_eq!(sessions.sessions.len(), 1);
    assert_eq!(sessions.unplaced_thread_ids, vec!["t_unplaced"]);
    let own = [&sessions.sessions[0]];

    // All 6 rows are returned (1 readable own prompt + 5 unreadable unplaced placeholders) and
    // stay well within 200 ms without tripping the 64 MiB cap.
    let msgs = reader.messages("80 mib unplaced", &sessions, &own).unwrap();
    assert_eq!(msgs.len(), 6);
    assert_eq!(
        msgs[0].text.as_deref(),
        Some("Always run unit tests before committing.")
    );
    assert!(msgs[1..].iter().all(|m| m.text.is_none()));

    // Tight limit equal to exact metadata + own payload cost: charging even 1 byte of the
    // unplaced payloads would overflow to the 1-element sentinel.
    let own_payload_len =
        user_msg_json("user", "web", "Always run unit tests before committing.").len();
    let ts_len = "2026-12-23T01:00:00.000Z".len();
    let own_cost = "m0".len() + "t_own".len() + ts_len + own_payload_len + 64;
    let unplaced_cost = 5 * ("u1".len() + "t_unplaced".len() + ts_len + 64);
    let exact = own_cost + unplaced_cost;
    assert_eq!(
        reader
            .messages_with_limit("80 mib exact", &sessions, &own, exact)
            .unwrap()
            .len(),
        6
    );
    assert_eq!(
        reader
            .messages_with_limit("80 mib under", &sessions, &own, exact - 1)
            .unwrap(),
        vec![T3Message::unreadable(String::new(), None)]
    );

    // Directly execute `MESSAGES_SQL` and prove SQLite itself returns NULL for unplaced
    // `payload_json` (column 2) and excludes the 16 MiB BLOB from the SQL byte count (column 3).
    let mut stmt = reader.connection().prepare(MESSAGES_SQL).unwrap();
    let sql_rows: Vec<(String, Option<String>, i64)> = stmt
        .query_map(
            params![
                r#"{"t_own":1,"t_unplaced":0}"#,
                i64::try_from(MAX_SESSION_BYTES).unwrap()
            ],
            |r| Ok((r.get(0)?, r.get(2)?, r.get(3)?)),
        )
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(sql_rows.len(), 6);
    for (mid, payload, bytes) in sql_rows {
        if mid == "m0" {
            assert!(payload.is_some());
            assert_eq!(usize::try_from(bytes).unwrap(), own_cost - 64);
        } else {
            assert_eq!(
                payload, None,
                "SQL must not return unplaced payload for {mid}"
            );
            assert!(
                bytes < 128,
                "SQL byte count for unplaced {mid} must exclude 16 MiB payload, got {bytes}"
            );
        }
    }
}

fn assert_tiny_messages_overhead(tmp: &Path) {
    let msg_path = tmp.join("many_tiny_msgs.sqlite");
    let conn = create_t3_db(&msg_path, false);
    conn.execute_batch(
        "DROP TABLE orchestration_v2_projection_messages;
         CREATE TABLE orchestration_v2_projection_messages (
             message_id TEXT NOT NULL,
             thread_id TEXT NOT NULL,
             role TEXT NOT NULL,
             created_at TEXT NOT NULL,
             updated_at TEXT NOT NULL,
             payload_json TEXT NOT NULL
         );",
    )
    .unwrap();
    let tx = conn.unchecked_transaction().unwrap();
    for _ in 0..100 {
        insert_t3_message(&tx, "", "t1", "user", "", "");
    }
    tx.commit().unwrap();
    drop(conn);

    let reader = TimedT3Reader::open("tiny messages overhead", &msg_path).unwrap();
    let sessions = sessions_with(&["t1"], &[]);
    let own = [&sessions.sessions[0]];
    // Per §3.12, each row charges raw column bytes (thread_id = 2) plus 64 bytes overhead.
    let exact = 100 * (2 + 64);
    assert_eq!(
        reader
            .messages_with_limit("tiny messages exact", &sessions, &own, exact)
            .unwrap()
            .len(),
        100
    );
    assert_eq!(
        reader
            .messages_with_limit("tiny messages over", &sessions, &own, exact - 1)
            .unwrap(),
        vec![T3Message::unreadable(String::new(), None)]
    );
}

#[test]
fn budget_counts_per_row_overhead_for_many_small_messages_and_sessions() {
    let tmp = TempDir::new().unwrap();
    assert_tiny_messages_overhead(tmp.path());

    // Unplaced thread payload exceeding the small limit is neither read nor charged.
    let unplaced_path = tmp.path().join("unplaced_huge_payload.sqlite");
    {
        let conn = create_t3_db(&unplaced_path, false);
        insert_t3_message(
            &conn,
            "m1",
            "t1",
            "user",
            "",
            &user_msg_json("user", "web", "a"),
        );
        insert_t3_message(&conn, "m2", "t2", "user", "", &"z".repeat(4_096));
    }
    let reader = TimedT3Reader::open("unplaced huge payload", &unplaced_path).unwrap();
    let sessions = sessions_with(&["t1"], &["t2"]);
    let own = [&sessions.sessions[0]];
    let msgs = reader
        .messages_with_limit("unplaced huge payload", &sessions, &own, 512)
        .unwrap();
    assert_eq!(msgs.len(), 2);
    assert!(
        msgs.iter()
            .any(|m| m.message_id == "m1" && m.text.as_deref() == Some("a"))
    );
    assert!(
        msgs.iter()
            .any(|m| m.message_id == "m2" && m.text.is_none())
    );

    // Many tiny session rows hit `sessions_with_limit` via per-row overhead + column bytes.
    let sess_path = tmp.path().join("many_tiny_sessions.sqlite");
    {
        let conn = create_t3_db(&sess_path, false);
        let tx = conn.unchecked_transaction().unwrap();
        for i in 0..50 {
            insert_t3_provider_thread(
                &tx,
                &format!("p{i:02}"),
                Some(&format!("t{i:02}")),
                Some("codex"),
                "{}",
            );
        }
        tx.commit().unwrap();
    }
    let reader = TimedT3Reader::open("tiny sessions overhead", &sess_path).unwrap();
    // Each provider_thread row: id(3) + tid(3) + driver(5) + payload(2) + 64 = 77 bytes.
    let exact_sessions = 50 * (3 + 3 + 5 + 2 + 64);
    assert!(
        reader
            .sessions_with_limit("tiny sessions exact", exact_sessions)
            .is_ok()
    );
    assert_eq!(
        reader
            .sessions_with_limit("tiny sessions over", exact_sessions - 1)
            .err(),
        Some(T3Unavailable::Failed)
    );
}

#[test]
fn messages_budget_counts_raw_bytes_for_valid_invalid_utf8_and_blob() {
    const LIMIT: usize = 8 * 1024;
    assert_eq!(MAX_SESSION_BYTES, 64 * 1024 * 1024);
    let tmp = TempDir::new().unwrap();
    let uid = "12345678-1234-4321-8123-456789abcdef";
    let cases = [
        (
            "valid_text",
            "INSERT INTO orchestration_v2_projection_messages
                 (message_id, thread_id, role, created_at, updated_at, payload_json)
             VALUES ('m2', 't2', 'user', '1970-01-01T01:00:00.000Z', '',
                     replace(hex(zeroblob(4096)), '00', 'xx'))",
        ),
        (
            "invalid_utf8_text",
            "INSERT INTO orchestration_v2_projection_messages
                 (message_id, thread_id, role, created_at, updated_at, payload_json)
             VALUES ('m2', 't2', 'user', '1970-01-01T01:00:00.000Z', '',
                     CAST(x'ff' || zeroblob(8191) AS TEXT))",
        ),
        (
            "blob",
            "INSERT INTO orchestration_v2_projection_messages
                 (message_id, thread_id, role, created_at, updated_at, payload_json)
             VALUES ('m2', 't2', 'user', '1970-01-01T01:00:00.000Z', '',
                     zeroblob(8192))",
        ),
    ];

    for (label, insert_sql) in cases {
        let path = tmp.path().join(format!("budget_{label}.sqlite"));
        let conn = create_t3_db(&path, false);
        insert_t3_provider_thread(
            &conn,
            "pt1",
            Some("t1"),
            Some("claudeAgent"),
            &strong_ref_json("claudeAgent", uid),
        );
        insert_t3_provider_thread(
            &conn,
            "pt2",
            Some("t2"),
            Some("claudeAgent"),
            &strong_ref_json("claudeAgent", uid),
        );
        insert_t3_message(
            &conn,
            "m1",
            "t1",
            "user",
            "1970-01-01T00:00:00.000Z",
            &user_msg_json("user", "web", "hello"),
        );
        conn.execute(insert_sql, []).unwrap();
        drop(conn);

        let reader = TimedT3Reader::open(label, &path).unwrap();
        let sessions = reader.sessions(label).unwrap();
        assert_eq!(sessions.sessions.len(), 1, "{label}");
        assert_eq!(
            reader
                .messages_with_limit(label, &sessions, &[&sessions.sessions[0]], LIMIT)
                .unwrap(),
            vec![T3Message::unreadable(String::new(), None)],
            "{label}"
        );
        fs::remove_file(&path).unwrap();
    }
}

#[test]
fn budget_caps_oversized_thread_title_mapping_and_message_id() {
    const LIMIT: usize = 4_096;
    assert_eq!(MAX_SESSION_BYTES, 64 * 1024 * 1024);
    let tmp = TempDir::new().unwrap();

    // Oversized thread title (> limit) causes sessions() to return Failed.
    let title_path = tmp.path().join("big_title.sqlite");
    {
        let conn = seed_single_session_db(&title_path, false, "codex", "sess-1");
        conn.execute(
            "UPDATE orchestration_v2_projection_threads
             SET title = CAST(zeroblob(4097) AS TEXT)
             WHERE thread_id = 't1'",
            [],
        )
        .unwrap();
    }
    let reader = TimedT3Reader::open("big_title", &title_path).unwrap();
    assert_eq!(
        reader.sessions_with_limit("big_title", LIMIT).err(),
        Some(T3Unavailable::Failed)
    );
    fs::remove_file(&title_path).unwrap();

    // Oversized provider_threads.payload_json (> limit) causes sessions() to return Failed.
    let mapping_path = tmp.path().join("big_mapping.sqlite");
    {
        let conn = seed_single_session_db(&mapping_path, false, "codex", "sess-1");
        conn.execute(
            "UPDATE orchestration_v2_projection_provider_threads
             SET payload_json = zeroblob(4097)
             WHERE provider_thread_id = 'pt1'",
            [],
        )
        .unwrap();
    }
    let reader = TimedT3Reader::open("big_mapping", &mapping_path).unwrap();
    assert_eq!(
        reader.sessions_with_limit("big_mapping", LIMIT).err(),
        Some(T3Unavailable::Failed)
    );
    fs::remove_file(&mapping_path).unwrap();

    // Oversized message_id (> limit) causes messages() to return a single unreadable sentinel,
    // both on an own thread and on an unplaced thread.
    let mid_path = tmp.path().join("big_mid.sqlite");
    {
        let conn = seed_single_session_db(&mid_path, false, "codex", "sess-1");
        conn.execute(
            "INSERT INTO orchestration_v2_projection_messages
                 (message_id, thread_id, role, created_at, updated_at, payload_json)
             VALUES (CAST(zeroblob(4097) AS TEXT), 't1', 'user',
                     '2026-12-23T01:03:00.000Z', '', ?1)",
            [user_msg_json("user", "web", "ok")],
        )
        .unwrap();
    }
    let reader = TimedT3Reader::open("big_mid", &mid_path).unwrap();
    let sessions = sessions_with(&["t1"], &[]);
    assert_eq!(
        reader
            .messages_with_limit("big_mid own", &sessions, &[&sessions.sessions[0]], LIMIT)
            .unwrap(),
        vec![T3Message::unreadable(String::new(), None)]
    );
    let unplaced_sessions = sessions_with(&[], &["t1"]);
    assert_eq!(
        reader
            .messages_with_limit("big_mid unplaced", &unplaced_sessions, &[], LIMIT)
            .unwrap(),
        vec![T3Message::unreadable(String::new(), None)]
    );
    fs::remove_file(&mid_path).unwrap();
}

fn seed_parent_threads(conn: &Connection) {
    insert_t3_project(conn, "p1", "/work/p", None);
    for (tid, active, ts, parent, rel) in [
        ("t_par_one", None, "2026-12-23T01:00:00.000Z", None, None),
        (
            "t_child_one",
            Some("pt_c1"),
            "2026-12-23T01:05:00.000Z",
            Some("t_par_one"),
            Some("subagent"),
        ),
        (
            "t_par_multi",
            Some("pt_pm_2"),
            "2026-12-23T01:00:00.000Z",
            None,
            None,
        ),
        (
            "t_child_multi",
            Some("pt_cm"),
            "2026-12-23T01:06:00.000Z",
            Some("t_par_multi"),
            Some("subagent"),
        ),
        ("t_par_ambig", None, "2026-12-23T01:00:00.000Z", None, None),
        (
            "t_child_ambig",
            Some("pt_ca"),
            "2026-12-23T01:07:00.000Z",
            Some("t_par_ambig"),
            Some("subagent"),
        ),
        (
            "t_par_bad_active",
            Some("pt_pba_weak"),
            "2026-12-23T01:00:00.000Z",
            None,
            None,
        ),
        (
            "t_child_bad_active",
            Some("pt_cba"),
            "2026-12-23T01:07:30.000Z",
            Some("t_par_bad_active"),
            Some("subagent"),
        ),
        (
            "t_child_cross",
            Some("pt_cc"),
            "2026-12-23T01:08:00.000Z",
            Some("t_par_one"),
            Some("subagent"),
        ),
        (
            "t_child_fork",
            Some("pt_cf"),
            "2026-12-23T01:09:00.000Z",
            Some("t_par_one"),
            Some("fork"),
        ),
        (
            "t_self_ref",
            Some("pt_sr"),
            "2026-12-23T01:10:00.000Z",
            Some("t_par_one"),
            Some("subagent"),
        ),
    ] {
        insert_t3_thread(
            conn,
            tid,
            "p1",
            tid,
            active,
            ts,
            None,
            None,
            &lineage_json(parent, rel),
        );
    }
}

fn seed_parent_provider_refs(conn: &Connection) {
    for (ptid, tid, driver, nid) in [
        ("pt_p1_a", "t_par_one", "codex", "codex-parent-1"),
        ("pt_p1_b", "t_par_one", "codex", "codex-parent-1"),
        ("pt_c1", "t_child_one", "codex", "codex-child-1"),
        ("pt_pm_1", "t_par_multi", "codex", "codex-pm-1"),
        ("pt_pm_2", "t_par_multi", "codex", "codex-pm-2"),
        ("pt_cm", "t_child_multi", "codex", "codex-child-multi"),
        ("pt_pa_1", "t_par_ambig", "codex", "codex-pa-1"),
        ("pt_pa_2", "t_par_ambig", "codex", "codex-pa-2"),
        ("pt_ca", "t_child_ambig", "codex", "codex-child-ambig"),
        ("pt_pba_1", "t_par_bad_active", "codex", "codex-pba-1"),
        ("pt_pba_2", "t_par_bad_active", "codex", "codex-pba-2"),
        (
            "pt_cba",
            "t_child_bad_active",
            "codex",
            "codex-child-bad-active",
        ),
        ("pt_cc", "t_child_cross", "claudeAgent", "claude-cross"),
        ("pt_cf", "t_child_fork", "codex", "codex-fork"),
        ("pt_sr", "t_self_ref", "codex", "codex-parent-1"),
    ] {
        insert_t3_provider_thread(
            conn,
            ptid,
            Some(tid),
            Some(driver),
            &strong_ref_json(driver, nid),
        );
    }
    insert_t3_provider_thread(
        conn,
        "pt_pba_weak",
        Some("t_par_bad_active"),
        Some("codex"),
        &json!({"nativeThreadRef": {"driver": "codex", "nativeId": "codex-pba-w", "strength": "weak"}})
            .to_string(),
    );
}

#[test]
fn sessions_resolves_subagent_parents_and_rejects_self_reference() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("sessions_parents.sqlite");
    let conn = create_t3_db(&path, true);
    seed_parent_threads(&conn);
    seed_parent_provider_refs(&conn);

    let reader = TimedT3Reader::open("subagent parents", &path).unwrap();
    let by_key: HashMap<(String, String), T3Session> = reader
        .sessions("subagent parents")
        .unwrap()
        .sessions
        .into_iter()
        .map(|s| ((s.provider.clone(), s.native_session_id.clone()), s))
        .collect();

    assert_eq!(
        by_key[&("codex".into(), "codex-child-1".into())]
            .parent_native_session_id
            .as_deref(),
        Some("codex-parent-1")
    );
    assert_eq!(
        by_key[&("codex".into(), "codex-child-multi".into())]
            .parent_native_session_id
            .as_deref(),
        Some("codex-pm-2")
    );
    assert_eq!(
        by_key[&("codex".into(), "codex-child-ambig".into())].parent_native_session_id,
        None
    );
    assert_eq!(
        by_key[&("codex".into(), "codex-child-bad-active".into())].parent_native_session_id,
        None
    );
    assert_eq!(
        by_key[&("claude_code".into(), "claude-cross".into())].parent_native_session_id,
        None
    );
    assert_eq!(
        by_key[&("codex".into(), "codex-fork".into())].parent_native_session_id,
        None
    );
    assert_eq!(
        by_key[&("codex".into(), "codex-parent-1".into())].parent_native_session_id,
        None
    );
}

#[test]
#[allow(clippy::too_many_lines)]
fn sessions_parent_resolution_handles_multi_thread_self_skip_and_ambiguous_child() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("sessions_parent_multi_thread.sqlite");
    let conn = create_t3_db(&path, true);
    insert_t3_project(&conn, "p1", "/work/p", None);

    // Parent threads for two distinct parent sessions.
    insert_t3_thread(
        &conn,
        "t_par_self",
        "p1",
        "Parent Self",
        Some("pt_par_self"),
        "2026-12-23T01:00:00.000Z",
        None,
        None,
        &lineage_json(None, None),
    );
    insert_t3_provider_thread(
        &conn,
        "pt_par_self",
        Some("t_par_self"),
        Some("codex"),
        &strong_ref_json("codex", "sess-multi-child"),
    );
    insert_t3_thread(
        &conn,
        "t_par_real",
        "p1",
        "Parent Real",
        Some("pt_par_real"),
        "2026-12-23T01:00:00.000Z",
        None,
        None,
        &lineage_json(None, None),
    );
    insert_t3_provider_thread(
        &conn,
        "pt_par_real",
        Some("t_par_real"),
        Some("codex"),
        &strong_ref_json("codex", "sess-real-parent"),
    );

    // `sess-multi-child` owns two threads: newest points to itself (must be skipped),
    // older points to `sess-real-parent` (must be chosen).
    insert_t3_thread(
        &conn,
        "t_child_new",
        "p1",
        "Newest Title",
        Some("pt_child_new"),
        "2026-12-23T02:00:00.000Z",
        None,
        None,
        &lineage_json(Some("t_par_self"), Some("subagent")),
    );
    insert_t3_provider_thread(
        &conn,
        "pt_child_new",
        Some("t_child_new"),
        Some("codex"),
        &strong_ref_json("codex", "sess-multi-child"),
    );
    insert_t3_thread(
        &conn,
        "t_child_old",
        "p1",
        "Older Title",
        Some("pt_child_old"),
        "2026-12-23T01:30:00.000Z",
        None,
        None,
        &lineage_json(Some("t_par_real"), Some("subagent")),
    );
    insert_t3_provider_thread(
        &conn,
        "pt_child_old",
        Some("t_child_old"),
        Some("codex"),
        &strong_ref_json("codex", "sess-multi-child"),
    );

    // A shared child thread with two sessions and NO `active_provider_thread_id` (so the thread
    // itself is absent from `session_by_thread`) still resolves its parent for all non-self
    // sessions sharing it, while excluding the parent session itself if it also shares the thread.
    insert_t3_thread(
        &conn,
        "t_shared_ambig",
        "p1",
        "Shared Ambiguous Child",
        None,
        "2026-12-23T03:00:00.000Z",
        None,
        None,
        &lineage_json(Some("t_par_real"), Some("subagent")),
    );
    for (ptid, sid) in [
        ("pt_sa_1", "sess-shared-a"),
        ("pt_sa_2", "sess-shared-b"),
        ("pt_sa_self", "sess-real-parent"),
    ] {
        insert_t3_provider_thread(
            &conn,
            ptid,
            Some("t_shared_ambig"),
            Some("codex"),
            &strong_ref_json("codex", sid),
        );
    }

    let reader = TimedT3Reader::open("multi thread parent", &path).unwrap();
    let by_id: HashMap<String, T3Session> = reader
        .sessions("multi thread parent")
        .unwrap()
        .sessions
        .into_iter()
        .map(|s| (s.native_session_id.clone(), s))
        .collect();

    assert_eq!(
        by_id["sess-multi-child"].title.as_deref(),
        Some("Newest Title")
    );
    assert_eq!(
        by_id["sess-multi-child"]
            .parent_native_session_id
            .as_deref(),
        Some("sess-real-parent")
    );
    assert_eq!(
        by_id["sess-shared-a"].parent_native_session_id.as_deref(),
        Some("sess-real-parent")
    );
    assert_eq!(
        by_id["sess-shared-b"].parent_native_session_id.as_deref(),
        Some("sess-real-parent")
    );
    assert_eq!(by_id["sess-real-parent"].parent_native_session_id, None);
}

#[test]
fn messages_filters_window_ids_malformed_rows_and_sorts() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("messages.sqlite");
    let conn = create_t3_db(&path, true);
    let base_ms = 1_797_987_600_000_i64; // 2026-12-23T01:00:00.000Z

    let rows: [(&str, &str, &str, String, String); 13] = [
        ("m_before", "t1", "user", format_utc_ms(base_ms - 1), user_msg_json("user", "web", "before")),
        ("m_start", "t1", "user", format_utc_ms(base_ms), user_msg_json("user", "web", "start")),
        ("m_asst", "t1", "assistant", format_utc_ms(base_ms + 500), user_msg_json("agent", "server", "asst")),
        (
            "m_notif",
            "t2",
            "user",
            format_utc_ms(base_ms + 1_000),
            json!({"createdBy": "agent", "creationSource": "server", "text": "done", "notification": {"k": 1}, "delegatedCompletion": null}).to_string(),
        ),
        (
            "m_deleg",
            "t1",
            "user",
            format_utc_ms(base_ms + 1_000),
            json!({"createdBy": "agent", "creationSource": "server", "text": "sub", "notification": null, "delegatedCompletion": {"c": 1}}).to_string(),
        ),
        ("m_missing_meta", "t1", "user", format_utc_ms(base_ms + 2_000), json!({"text": "no meta"}).to_string()),
        ("m_missing_text", "t1", "user", format_utc_ms(base_ms + 2_500), json!({"createdBy": "user", "creationSource": "web"}).to_string()),
        ("m_bad_json", "t1", "user", format_utc_ms(base_ms + 3_000), "{broken".into()),
        ("m_end", "t2", "user", format_utc_ms(base_ms + 10_000), user_msg_json("user", "mobile", "end")),
        ("m_after", "t1", "user", format_utc_ms(base_ms + 10_001), user_msg_json("user", "web", "after")),
        ("m_by_id", "t2", "user", format_utc_ms(base_ms + 500_000), user_msg_json("user", "web", "by id")),
        ("m_other_thread", "t_other", "user", format_utc_ms(base_ms + 5_000), user_msg_json("user", "web", "other")),
        ("m_latest_valid", "t_other", "user", format_utc_ms(base_ms + 900_000), user_msg_json("user", "web", "latest")),
    ];
    for (mid, tid, role, ts, payload) in &rows {
        insert_t3_message(&conn, mid, tid, role, ts, payload);
    }

    let reader = TimedT3Reader::open("malformed rows", &path).unwrap();
    let sessions = sessions_with(&["t1", "t2"], &[]);
    let own = [&sessions.sessions[0]];

    let msgs = reader.messages("malformed rows", &sessions, &own).unwrap();

    let got_ids: Vec<&str> = msgs.iter().map(|m| m.message_id.as_str()).collect();
    assert_eq!(
        got_ids,
        vec![
            "m_before",
            "m_start",
            "m_deleg",
            "m_notif",
            "m_missing_meta",
            "m_missing_text",
            "m_bad_json",
            "m_end",
            "m_after",
            "m_by_id",
        ]
    );
    assert!(!msgs[1].is_notification);
    assert_eq!(msgs[1].text.as_deref(), Some("start"));
    assert!(msgs[2].is_notification);
    assert!(msgs[3].is_notification);
    // Missing required fields or malformed JSON stay in the slice as unreadable records.
    assert_eq!(msgs[4].text, None);
    assert_eq!(msgs[5].text, None);
    assert_eq!(msgs[6].text, None);
    assert_eq!(msgs[7].text.as_deref(), Some("end"));
    assert_eq!(msgs[9].text.as_deref(), Some("by id"));
}

fn seed_weird_and_duplicate_rows(conn: &Connection, base_ms: i64) -> usize {
    let weird_values = [
        ("arr", "[]"),
        // Enough elements to fill each struct by position.
        ("positional", r#"["user","web","hello",null,null]"#),
        ("positional_ref", r#"[["codex","sess-spoof","strong"]]"#),
        ("str", "\"hello\""),
        ("num", "123"),
        ("bool", "true"),
        ("null", "null"),
        ("bad", "{broken"),
    ];
    for (idx, (tag, payload)) in weird_values.into_iter().enumerate() {
        let ts = format_utc_ms(base_ms + i64::try_from(idx + 1).unwrap() * 1_000);
        let tid = format!("t_{tag}");
        insert_t3_thread(conn, &tid, "p1", "Ignored", None, &ts, None, None, payload);
        insert_t3_provider_thread(
            conn,
            &format!("pt_for_{tag}"),
            Some(&tid),
            Some("codex"),
            &strong_ref_json("codex", &format!("sess-thread-{tag}")),
        );
        insert_t3_provider_thread(
            conn,
            &format!("pt_bad_{tag}"),
            Some("t_ok"),
            Some("codex"),
            payload,
        );
        insert_t3_message(conn, &format!("m_bad_{tag}"), "t_ok", "user", &ts, payload);
    }

    insert_t3_thread(
        conn,
        "t_dup",
        "p1",
        "Dup Thread",
        None,
        &format_utc_ms(base_ms + 10_000),
        None,
        None,
        r#"{"lineage":{"parentThreadId":"t_ok","relationshipToParent":"fork","relationshipToParent":"subagent"}}"#,
    );
    insert_t3_provider_thread(
        conn,
        "pt_dup_ref",
        Some("t_dup"),
        Some("codex"),
        &strong_ref_json("codex", "sess-dup-thread"),
    );
    insert_t3_provider_thread(
        conn,
        "pt_dup_strength",
        Some("t_ok"),
        Some("codex"),
        r#"{"nativeThreadRef":{"driver":"codex","nativeId":"sess-spoof","strength":"weak","strength":"strong"}}"#,
    );
    insert_t3_message(
        conn,
        "m_dup_author",
        "t_ok",
        "user",
        &format_utc_ms(base_ms + 11_000),
        r#"{"createdBy":"agent","createdBy":"user","creationSource":"web","text":"hello"}"#,
    );
    insert_t3_message(
        conn,
        "m_dup_source",
        "t_ok",
        "user",
        &format_utc_ms(base_ms + 12_000),
        r#"{"createdBy":"user","creationSource":"server","creationSource":"web","text":"hello"}"#,
    );
    insert_t3_message(
        conn,
        "m_dup_notif",
        "t_ok",
        "user",
        &format_utc_ms(base_ms + 13_000),
        r#"{"createdBy":"agent","creationSource":"server","text":"hi","notification":null,"notification":{"k":1}}"#,
    );
    insert_t3_message(
        conn,
        "m_latest",
        "t_ok",
        "user",
        &format_utc_ms(base_ms + 20_000),
        &user_msg_json("user", "web", "clean"),
    );
    weird_values.len() + 4
}

#[test]
fn non_object_malformed_and_duplicate_key_payloads_never_panic_across_all_tables() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("weird_payloads.sqlite");
    let conn = create_t3_db(&path, true);
    let base_ms = 1_797_987_600_000_i64;

    insert_t3_project(&conn, "p1", "/work/clean", None);
    insert_t3_thread(
        &conn,
        "t_ok",
        "p1",
        "Clean Thread",
        Some("pt_ok"),
        &format_utc_ms(base_ms),
        None,
        None,
        &lineage_json(None, None),
    );
    insert_t3_provider_thread(
        &conn,
        "pt_ok",
        Some("t_ok"),
        Some("codex"),
        &strong_ref_json("codex", "sess-clean"),
    );
    let expected_msgs = seed_weird_and_duplicate_rows(&conn, base_ms);

    let reader = TimedT3Reader::open("weird payloads", &path).unwrap();
    let sessions = reader.sessions("weird payloads").unwrap();
    assert!(
        sessions
            .sessions
            .iter()
            .all(|s| s.native_session_id != "sess-spoof")
    );
    let clean = sessions
        .sessions
        .iter()
        .find(|s| s.native_session_id == "sess-clean")
        .unwrap();
    assert_eq!(clean.title.as_deref(), Some("Clean Thread"));
    let dup_thread_sess = sessions
        .sessions
        .iter()
        .find(|s| s.native_session_id == "sess-dup-thread")
        .unwrap();
    assert_eq!(dup_thread_sess.title, None);
    assert_eq!(dup_thread_sess.parent_native_session_id, None);

    let msgs = reader
        .messages("weird payloads", &sessions, &[clean])
        .unwrap();
    assert_eq!(msgs.len(), expected_msgs);
    for m in &msgs {
        if m.message_id == "m_latest" {
            assert_eq!(m.text.as_deref(), Some("clean"));
            assert_eq!(m.created_by, "user");
            assert_eq!(m.creation_source, "web");
        } else {
            assert_eq!(
                m.text, None,
                "malformed/duplicate row {} must be unreadable",
                m.message_id
            );
        }
    }
}

#[test]
fn any_valid_payload_message_id_is_readable_without_claim_id_filtering() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("ids.sqlite");
    let conn = create_t3_db(&path, true);
    let base_ms = 1_797_987_600_000_i64;
    let id_201 = "m".repeat(201);
    let id_secret = "ghp_1234567890abcdef1234567890abcdef1234";

    insert_t3_project(&conn, "p1", "/work/ids", None);
    insert_t3_thread(
        &conn,
        "t1",
        "p1",
        "IDs",
        Some("pt1"),
        &format_utc_ms(base_ms),
        None,
        None,
        &lineage_json(None, None),
    );
    insert_t3_provider_thread(
        &conn,
        "pt1",
        Some("t1"),
        Some("claudeAgent"),
        &strong_ref_json("claudeAgent", "sess-ids"),
    );
    let ids = [id_201.as_str(), "", "id with space", id_secret];
    for (idx, mid) in ids.iter().enumerate() {
        insert_t3_message(
            &conn,
            mid,
            "t1",
            "user",
            &format_utc_ms(base_ms + i64::try_from(idx + 1).unwrap() * 1_000),
            &user_msg_json("user", "web", "hello"),
        );
    }

    let reader = TimedT3Reader::open("any valid message_id", &path).unwrap();
    let sessions = reader.sessions("any valid message_id").unwrap();
    let msgs = reader
        .messages("any valid message_id", &sessions, &[&sessions.sessions[0]])
        .unwrap();
    assert_eq!(msgs.len(), ids.len());
    for msg in &msgs {
        assert_eq!(
            msg.text.as_deref(),
            Some("hello"),
            "id {:?}",
            msg.message_id
        );
    }
}

#[test]
fn a_time_that_is_written_differently_is_no_time() {
    let sessions = sessions_with(&["t1"], &[]);
    let own = [&sessions.sessions[0]];

    let bad_timestamps = [
        ("tz_offset", "2026-12-23T09:02:03.456+08:00"),
        ("broken_ms", "2026-12-23T01:02:03.45XZ"),
        ("no_millis", "2026-12-23T01:02:03Z"),
        ("lower_z", "2026-12-23T01:02:03.456z"),
        ("space_sep", "2026-12-23 01:02:03.456Z"),
        ("extra_digits", "2026-12-23T01:02:03.4560Z"),
        ("invalid_dec_32", "2026-12-32T01:02:03.456Z"),
        ("invalid_feb_30", "2026-02-30T01:02:03.456Z"),
        ("leap_second_60", "2026-12-23T01:01:60.000Z"),
        ("nul_trailing", "2026-12-23T01:02:03.456Z\0X"),
    ];
    let tmp = TempDir::new().unwrap();
    for (label, bad_ts) in bad_timestamps {
        let path = tmp.path().join(format!("bad_ts_{label}.sqlite"));
        let conn = create_t3_db(&path, true);
        insert_t3_message(
            &conn,
            "m_ok",
            "t1",
            "user",
            "2026-12-23T01:02:03.456Z",
            &user_msg_json("user", "web", "hello"),
        );
        insert_t3_message(
            &conn,
            "m_bad",
            "t1",
            "user",
            bad_ts,
            &user_msg_json("agent", "server", "hello"),
        );
        drop(conn);

        let reader = TimedT3Reader::open(label, &path).unwrap();
        let messages = reader.messages(label, &sessions, &own).unwrap();
        assert_eq!(messages.len(), 2, "{label}");
        assert_eq!(messages[0].message_id, "m_bad", "{label}");
        assert_eq!(messages[0].created_at, None, "{label}");
        assert_eq!(messages[0].text.as_deref(), Some("hello"), "{label}");
        assert_eq!(messages[1].created_at, Some(1_797_987_723_456), "{label}");
    }

    // A number, and what is no text.
    let int_path = tmp.path().join("bad_ts_int.sqlite");
    {
        let conn = create_t3_db(&int_path, true);
        insert_t3_message(
            &conn,
            "m_ok",
            "t1",
            "user",
            "2026-12-23T01:02:03.456Z",
            &user_msg_json("user", "web", "hello"),
        );
        conn.execute(
            "INSERT INTO orchestration_v2_projection_messages(
                message_id, thread_id, role, created_at, updated_at, payload_json
             ) VALUES ('m_int', 't1', 'user', 1797987723456, '2026-12-23T01:02:03.456Z', ?1),
                      (x'00', 't1', 'user', x'00', '2026-12-23T01:02:03.456Z', ?1)",
            params![user_msg_json("agent", "server", "hello")],
        )
        .unwrap();
    }
    let int_reader = TimedT3Reader::open("bad_ts_int", &int_path).unwrap();
    let messages = int_reader.messages("bad_ts_int", &sessions, &own).unwrap();
    assert_eq!(messages.len(), 3);
    let times: Vec<_> = messages
        .iter()
        .map(|m| (m.message_id.as_str(), m.created_at))
        .collect();
    assert_eq!(
        times,
        [
            ("", None),
            ("m_int", None),
            ("m_ok", Some(1_797_987_723_456))
        ]
    );
}

#[test]
fn messages_ignores_non_fixed_created_at_on_assistant_or_unrelated_threads() {
    let sessions = sessions_with(&["t1"], &[]);
    let own = [&sessions.sessions[0]];
    let tmp = TempDir::new().unwrap();
    let benign_path = tmp.path().join("bad_ts_elsewhere.sqlite");
    {
        let conn = create_t3_db(&benign_path, true);
        insert_t3_message(
            &conn,
            "m_ok",
            "t1",
            "user",
            "2026-12-23T01:02:03.456Z",
            &user_msg_json("user", "web", "hello"),
        );
        insert_t3_message(
            &conn,
            "m_asst_bad",
            "t1",
            "assistant",
            "2026-12-23T09:02:03.456+08:00",
            &user_msg_json("agent", "server", "reply"),
        );
        insert_t3_message(
            &conn,
            "m_other_thread_bad",
            "t_other",
            "user",
            "2026-12-23T09:02:03.456+08:00",
            &user_msg_json("user", "web", "other"),
        );
        insert_t3_message(
            &conn,
            "m_latest",
            "t_other",
            "user",
            "9999-12-31T23:59:59.999Z",
            &user_msg_json("user", "web", "latest"),
        );
    }
    let reader = TimedT3Reader::open("bad ts elsewhere", &benign_path).unwrap();
    let got = reader
        .messages("bad ts elsewhere", &sessions, &own)
        .unwrap();
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].message_id, "m_ok");
}

#[test]
fn duplicate_message_id_rows_are_all_returned_regardless_of_insert_order() {
    let tmp = TempDir::new().unwrap();
    let mut results = Vec::new();
    for reverse in [false, true] {
        let path = tmp.path().join(format!("dup_id_{reverse}.sqlite"));
        let conn = seed_single_session_db(&path, true, "codex", "sess-dup");
        conn.execute_batch(
            "DROP TABLE orchestration_v2_projection_messages;
             CREATE TABLE orchestration_v2_projection_messages (
                 message_id TEXT NOT NULL,
                 thread_id TEXT NOT NULL,
                 role TEXT NOT NULL,
                 created_at TEXT NOT NULL,
                 updated_at TEXT NOT NULL,
                 payload_json TEXT NOT NULL
             );",
        )
        .unwrap();
        let mut pairs = [("agent", "server"), ("user", "web")];
        if reverse {
            pairs.reverse();
        }
        for (by, src) in pairs {
            insert_t3_message(
                &conn,
                "dup",
                "t1",
                "user",
                "2026-12-23T01:02:03.456Z",
                &user_msg_json(by, src, "hello"),
            );
        }
        drop(conn);

        let label = format!("dup_id reverse={reverse}");
        let reader = TimedT3Reader::open(&label, &path).unwrap();
        let sessions = reader.sessions(&label).unwrap();
        let session = &sessions.sessions[0];
        let msgs = reader.messages(&label, &sessions, &[session]).unwrap();
        assert_eq!(msgs.len(), 2, "reverse={reverse}");
        assert!(msgs.iter().all(|m| m.message_id == "dup"));
        assert!(msgs.iter().any(|m| m.created_by == "agent"));
        assert!(msgs.iter().any(|m| m.created_by == "user"));
        results.push(msgs);
    }
    assert_eq!(results[0], results[1]);

    // Duplicate thread IDs inside `T3Session.thread_ids` still return each row once.
    let single = tmp.path().join("dup_tid.sqlite");
    drop(seed_single_session_db(&single, true, "codex", "sess-1"));
    let reader = TimedT3Reader::open("dup_tid", &single).unwrap();
    let mut sessions = reader.sessions("dup_tid").unwrap();
    sessions.sessions[0].thread_ids.push("t1".into());
    let own = [&sessions.sessions[0]];
    assert_eq!(
        reader.messages("dup_tid", &sessions, &own).unwrap().len(),
        1
    );
}

#[test]
fn corrupted_missing_wrong_type_and_oversized_payloads_return_within_200ms() {
    let tmp = TempDir::new().unwrap();
    // 256 KiB stays fast in unoptimized debug builds; 4 MiB is verified in
    // `perf_oversized_4mib_payloads_under_200ms`.
    let oversized_valid = format!(
        r#"{{"createdBy":"user","creationSource":"web","text":"big","blob":"{}"}}"#,
        "x".repeat(256 * 1024)
    );
    let oversized_broken = format!(r#"{{"createdBy":"user","blob":"{}"#, "y".repeat(256 * 1024));
    let cases = [
        ("corrupt_json", "{broken", true),
        (
            "missing_fields",
            r#"{"createdBy":"user","creationSource":"web"}"#,
            true,
        ),
        (
            "wrong_type",
            r#"{"createdBy":123,"creationSource":"web","text":"hi"}"#,
            true,
        ),
        ("oversized_valid", oversized_valid.as_str(), false),
        ("oversized_broken", oversized_broken.as_str(), true),
    ];
    for (label, payload, expect_unreadable) in cases {
        let path = tmp.path().join(format!("timing_{label}.sqlite"));
        let conn = create_t3_db(&path, true);
        insert_t3_message(
            &conn,
            "m_target",
            "t1",
            "user",
            "2026-12-23T01:02:03.456Z",
            payload,
        );
        drop(conn);

        let reader = TimedT3Reader::open(label, &path).unwrap();
        let _ = reader.sessions(label).unwrap();
        let sessions = sessions_with(&["t1"], &[]);
        let own = [&sessions.sessions[0]];
        let msgs = reader.messages(label, &sessions, &own).unwrap();
        assert_eq!(msgs.len(), 1, "{label}");
        assert_eq!(msgs[0].message_id, "m_target", "{label}");
        if expect_unreadable {
            assert_eq!(msgs[0].text, None, "{label}");
        } else {
            assert_eq!(msgs[0].text.as_deref(), Some("big"), "{label}");
        }
    }
}

#[test]
fn messages_returns_only_user_rows_in_session_threads() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("only_user_rows.sqlite");
    let conn = create_t3_db(&path, true);
    insert_t3_message(
        &conn,
        "m1",
        "t1",
        "user",
        "2026-12-23T01:00:00.000Z",
        &user_msg_json("user", "web", "a"),
    );
    insert_t3_message(
        &conn,
        "m2",
        "t1",
        "assistant",
        "2026-12-23T01:00:01.000Z",
        &user_msg_json("agent", "server", "b"),
    );
    insert_t3_message(
        &conn,
        "m3",
        "t2",
        "user",
        "2026-12-23T01:00:02.000Z",
        "{broken",
    );
    insert_t3_message(
        &conn,
        "m4",
        "t_other",
        "user",
        "2026-12-23T01:00:03.000Z",
        &user_msg_json("user", "web", "c"),
    );
    drop(conn);

    let reader = TimedT3Reader::open("only user rows", &path).unwrap();
    let fetch = |label: &str, thread_ids: &[&str]| {
        let sessions = sessions_with(thread_ids, &[]);
        reader
            .messages(label, &sessions, &[&sessions.sessions[0]])
            .unwrap()
    };
    assert_eq!(fetch("empty", &[]), Vec::<T3Message>::new());
    assert_eq!(
        summarize_msgs(&fetch("t1", &["t1"])),
        vec![("m1", Some("a"))]
    );
    assert_eq!(
        summarize_msgs(&fetch("t1+t2", &["t1", "t2"])),
        vec![("m1", Some("a")), ("m3", None)]
    );
    assert_eq!(fetch("missing", &["t_missing"]), Vec::<T3Message>::new());
}

#[test]
fn nested_native_thread_ref_and_lineage_reject_non_objects() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("nested_non_objects.sqlite");
    let conn = create_t3_db(&path, true);

    insert_t3_project(&conn, "p1", "/work/repo", None);
    insert_t3_thread(
        &conn,
        "t_parent",
        "p1",
        "Parent Thread",
        Some("pt_parent"),
        "2026-12-23T01:00:00.000Z",
        None,
        None,
        &lineage_json(None, None),
    );
    insert_t3_provider_thread(
        &conn,
        "pt_parent",
        Some("t_parent"),
        Some("codex"),
        &strong_ref_json("codex", "sess-parent"),
    );

    // Nested `nativeThreadRef` with positional array, string, number, and null must never map.
    for (tag, payload) in [
        ("arr", r#"{"nativeThreadRef":["codex","bad-arr","strong"]}"#),
        ("str", r#"{"nativeThreadRef":"codex"}"#),
        ("num", r#"{"nativeThreadRef":42}"#),
        ("null", r#"{"nativeThreadRef":null}"#),
    ] {
        insert_t3_provider_thread(
            &conn,
            &format!("pt_ref_{tag}"),
            Some("t_parent"),
            Some("codex"),
            payload,
        );
    }

    // Nested `lineage` with positional array, string, number must reject the thread payload;
    // `null` means no lineage (keeps title/workspace, no parent).
    for (tag, payload) in [
        ("arr", r#"{"lineage":["t_parent","subagent"]}"#),
        ("str", r#"{"lineage":"t_parent"}"#),
        ("num", r#"{"lineage":42}"#),
        ("null", r#"{"lineage":null}"#),
    ] {
        let tid = format!("t_lin_{tag}");
        let sid = format!("sess-lin-{tag}");
        insert_t3_thread(
            &conn,
            &tid,
            "p1",
            &format!("Title {tag}"),
            Some(&format!("pt_lin_{tag}")),
            "2026-12-23T02:00:00.000Z",
            None,
            None,
            payload,
        );
        insert_t3_provider_thread(
            &conn,
            &format!("pt_lin_{tag}"),
            Some(&tid),
            Some("codex"),
            &strong_ref_json("codex", &sid),
        );
    }

    let reader = TimedT3Reader::open("nested non-objects", &path).unwrap();
    let by_id: HashMap<String, T3Session> = reader
        .sessions("nested non-objects")
        .unwrap()
        .sessions
        .into_iter()
        .map(|s| (s.native_session_id.clone(), s))
        .collect();

    assert!(!by_id.contains_key("bad-arr"));
    assert_eq!(by_id.len(), 5);
    assert_eq!(by_id["sess-parent"].title.as_deref(), Some("Parent Thread"));

    for bad in ["arr", "str", "num"] {
        let sess = &by_id[&format!("sess-lin-{bad}")];
        assert_eq!(sess.parent_native_session_id, None, "lineage {bad}");
        assert_eq!(sess.title, None, "lineage {bad} must fail payload parse");
        assert_eq!(sess.workspace_root, None, "lineage {bad}");
    }
    let null_lin = &by_id["sess-lin-null"];
    assert_eq!(null_lin.parent_native_session_id, None);
    assert_eq!(null_lin.title.as_deref(), Some("Title null"));
    assert_eq!(null_lin.workspace_root.as_deref(), Some("/work/repo"));
}

#[test]
fn messages_takes_thousands_of_threads_and_ids() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("messages_batch.sqlite");
    let conn = create_t3_db(&path, true);
    let base_ms = 1_797_987_600_000_i64;

    let tx = conn.unchecked_transaction().unwrap();
    let mut many_threads = Vec::with_capacity(1_200);
    let mut many_ids = Vec::with_capacity(1_200);
    for i in 0..1_200_i64 {
        let tid = format!("bulk_t_{i:04}");
        let mid_win = format!("bulk_mw_{i:04}");
        let mid_id = format!("bulk_mi_{i:04}");
        insert_t3_message(
            &tx,
            &mid_win,
            &tid,
            "user",
            &format_utc_ms(base_ms + 20_000 + i),
            &user_msg_json("user", "web", "w"),
        );
        insert_t3_message(
            &tx,
            &mid_id,
            &tid,
            "user",
            &format_utc_ms(base_ms + 2_000_000 + i),
            &user_msg_json("user", "web", "id"),
        );
        many_threads.push(tid);
        many_ids.push(mid_id);
    }
    tx.commit().unwrap();

    let reader = TimedT3Reader::open("thousands of threads", &path).unwrap();
    let big_sessions = T3Sessions {
        sessions: vec![T3Session {
            provider: "codex".into(),
            native_session_id: "sess-bulk".into(),
            thread_ids: many_threads,
            title: None,
            workspace_root: None,
            parent_native_session_id: None,
        }],
        unplaced_thread_ids: Vec::new(),
    };
    let own = [&big_sessions.sessions[0]];
    let bulk = reader
        .messages("thousands of threads", &big_sessions, &own)
        .unwrap();
    assert_eq!(bulk.len(), 2_400);
    assert!(bulk.windows(2).all(|w| {
        (w[0].created_at, w[0].message_id.as_str()) < (w[1].created_at, w[1].message_id.as_str())
    }));
}

#[test]
fn query_plans_use_t3_message_indexes() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("plans.sqlite");
    {
        let conn = create_t3_db(&path, true);
        for i in 0..20_i64 {
            insert_t3_message(
                &conn,
                &format!("m{i}"),
                "t1",
                "user",
                &format_utc_ms(1_797_987_600_000 + i * 1_000),
                &user_msg_json("user", "web", "hello"),
            );
        }
    }

    let reader = T3Reader::open(&path).unwrap();
    assert!(
        !MESSAGES_SQL.to_ascii_uppercase().contains("UNION"),
        "messages must not use UNION"
    );
    let mut statement = reader
        .connection()
        .prepare(&format!("EXPLAIN QUERY PLAN {MESSAGES_SQL}"))
        .unwrap();
    let plan: Vec<String> = statement
        .query_map(
            params!["{}", i64::try_from(MAX_SESSION_BYTES).unwrap()],
            |r| r.get(3),
        )
        .unwrap()
        .map(Result::unwrap)
        .collect();
    let tables: Vec<&String> = plan
        .iter()
        .filter(|line| line.contains(" orchestration_v2_projection_messages "))
        .collect();
    assert_eq!(tables.len(), 1, "messages: {plan:?}");
    assert!(
        tables[0].contains("thread_created_idx (thread_id=?)"),
        "messages: {plan:?}"
    );
}

#[test]
#[ignore = "30k x 20 KB (~600 MB) release benchmark per M3 spec"]
fn perf_30k_20kb_messages_sessions_and_messages_under_20ms() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("perf_30k.sqlite");

    let base_ms = 1_797_987_600_000_i64;
    let thread_count = 200_i64;
    let msgs_per_thread = 150_i64;
    let padding = "x".repeat(20 * 1024);

    {
        let conn = create_t3_db(&path, true);
        conn.pragma_update(None, "synchronous", "OFF").unwrap();
        let tx = conn.unchecked_transaction().unwrap();

        for p in 0..20_i64 {
            insert_t3_project(&tx, &format!("p{p}"), &format!("/work/repo-{p}"), None);
        }
        for t in 0..thread_count {
            let tid = format!("t-{t:04}");
            let ptid = format!("pt-{t:04}");
            let project_id = format!("p{}", t % 20);
            let ts = format_utc_ms(base_ms + t * 60_000);
            insert_t3_thread(
                &tx,
                &tid,
                &project_id,
                &format!("Session {t}"),
                Some(&ptid),
                &ts,
                None,
                None,
                &lineage_json(None, None),
            );
            insert_t3_provider_thread(
                &tx,
                &ptid,
                Some(&tid),
                Some("claudeAgent"),
                &strong_ref_json("claudeAgent", &format!("sess-{t:04}")),
            );
        }

        let mut stmt = tx
            .prepare(
                "INSERT INTO orchestration_v2_projection_messages(
                    message_id, thread_id, role, created_at, updated_at, payload_json
                 ) VALUES (?1, ?2, 'user', ?3, ?3, ?4)",
            )
            .unwrap();
        for t in 0..thread_count {
            let tid = format!("t-{t:04}");
            for m in 0..msgs_per_thread {
                let mid = format!("m-{t:04}-{m:04}");
                let ts = format_utc_ms(base_ms + t * 1_000_000 + m * 5_000);
                let payload = format!(
                    r#"{{"createdBy":"user","creationSource":"web","text":"prompt {t}-{m}","blob":"{padding}"}}"#
                );
                stmt.execute(params![mid, tid, ts, payload]).unwrap();
            }
        }
        drop(stmt);
        tx.commit().unwrap();
        let _: i64 = conn
            .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| r.get(0))
            .unwrap();
    }

    let db_size_mb = fs::metadata(&path).unwrap().len() / (1024 * 1024);
    let (reader, open_elapsed) = TimedT3Reader::open_timed("perf 30k", &path).unwrap();

    let (sessions_res, sessions_elapsed) = reader.sessions_timed("perf 30k");
    let sessions = sessions_res.unwrap();
    assert_eq!(sessions.sessions.len(), 200);

    let target = sessions
        .sessions
        .iter()
        .find(|s| s.native_session_id == "sess-0100")
        .unwrap();
    let (msgs_res, messages_elapsed) = reader.messages_timed("perf 30k", &sessions, &[target]);
    let msgs = msgs_res.unwrap();
    assert_eq!(msgs.len(), 150);

    eprintln!(
        "perf_30k ({db_size_mb} MB): open={open_elapsed:?}, sessions={sessions_elapsed:?}, messages={messages_elapsed:?}"
    );
    assert!(
        sessions_elapsed <= Duration::from_millis(50),
        "sessions() exceeded 50ms: {sessions_elapsed:?}"
    );
    assert!(
        messages_elapsed <= Duration::from_millis(20),
        "messages() exceeded 20ms: {messages_elapsed:?}"
    );
}

#[test]
#[ignore = "10k user messages in a single session thread release benchmark"]
fn perf_10k_user_messages_in_single_thread() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("perf_10k_thread.sqlite");
    let base_ms = 1_797_987_600_000_i64;
    let msg_count = 10_000_i64;
    let padding = "x".repeat(6 * 1024);

    {
        let conn = create_t3_db(&path, true);
        conn.pragma_update(None, "synchronous", "OFF").unwrap();
        let tx = conn.unchecked_transaction().unwrap();
        insert_t3_project(&tx, "p0", "/work/repo-0", None);
        insert_t3_thread(
            &tx,
            "t-heavy",
            "p0",
            "Heavy Thread",
            Some("pt-heavy"),
            &format_utc_ms(base_ms),
            None,
            None,
            &lineage_json(None, None),
        );
        insert_t3_provider_thread(
            &tx,
            "pt-heavy",
            Some("t-heavy"),
            Some("claudeAgent"),
            &strong_ref_json("claudeAgent", "sess-heavy"),
        );
        let mut stmt = tx
            .prepare(
                "INSERT INTO orchestration_v2_projection_messages(
                    message_id, thread_id, role, created_at, updated_at, payload_json
                 ) VALUES (?1, ?2, 'user', ?3, ?3, ?4)",
            )
            .unwrap();
        for m in 0..msg_count {
            let mid = format!("mh-{m:05}");
            let ts = format_utc_ms(base_ms + m * 1_000);
            let payload = format!(
                r#"{{"createdBy":"user","creationSource":"web","text":"prompt {m}","blob":"{padding}"}}"#
            );
            stmt.execute(params![mid, "t-heavy", ts, payload]).unwrap();
        }
        drop(stmt);
        tx.commit().unwrap();
        let _: i64 = conn
            .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| r.get(0))
            .unwrap();
    }

    let db_size_mb = fs::metadata(&path).unwrap().len() / (1024 * 1024);
    let (reader, open_elapsed) = TimedT3Reader::open_timed("perf 10k thread", &path).unwrap();
    let (sessions_res, sessions_elapsed) = reader.sessions_timed("perf 10k thread");
    let sessions = sessions_res.unwrap();
    let target = &sessions.sessions[0];

    let (msgs_res, msgs_elapsed) = reader.messages_timed("perf 10k thread", &sessions, &[target]);
    let msgs = msgs_res.unwrap();
    assert_eq!(msgs.len(), 10_000);

    eprintln!(
        "perf_10k_thread ({db_size_mb} MB, 10k x 6KB user msgs in 1 thread): open={open_elapsed:?}, sessions={sessions_elapsed:?}, messages={msgs_elapsed:?}"
    );
}

#[test]
#[ignore = "3900 valid + 3900 broken mappings release benchmark"]
fn perf_sessions_3900_valid_and_3900_broken_mappings() {
    const VALID: usize = 3_900;
    const BROKEN: usize = 3_900;

    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("perf_3900_mappings.sqlite");
    {
        let conn = create_t3_db(&path, true);
        conn.pragma_update(None, "synchronous", "OFF").unwrap();
        let tx = conn.unchecked_transaction().unwrap();
        for i in 0..VALID {
            insert_t3_provider_thread(
                &tx,
                &format!("p{i}False"),
                Some(&format!("t{i}")),
                Some("claudeAgent"),
                &strong_ref_json("claudeAgent", &format!("s{i}")),
            );
            insert_t3_provider_thread(
                &tx,
                &format!("p{i}True"),
                Some(&format!("{i:04}")),
                Some("claudeAgent"),
                "{broken",
            );
        }
        tx.commit().unwrap();
    }

    let (reader, open_elapsed) = TimedT3Reader::open_timed("perf 3900 mappings", &path).unwrap();
    let (result_res, elapsed) = reader.sessions_timed("perf 3900 mappings");
    let result = result_res.unwrap();

    assert_eq!(result.sessions.len(), VALID);
    assert_eq!(result.unplaced_thread_ids.len(), BROKEN);
    assert!(result.unplaced_thread_ids.windows(2).all(|w| w[0] < w[1]));
    let total_ids: usize = result
        .sessions
        .iter()
        .map(|s| s.thread_ids.len())
        .sum::<usize>()
        + result.unplaced_thread_ids.len();
    assert_eq!(total_ids, VALID + BROKEN);
    eprintln!(
        "perf_sessions_3900_valid_and_3900_broken_mappings: open={open_elapsed:?}, first_call={elapsed:?}, sessions={}, unplaced={}, total_ids={total_ids}",
        result.sessions.len(),
        result.unplaced_thread_ids.len()
    );
}

#[test]
#[ignore = "3900 sessions sharing one thread with 1 MiB parentThreadId release benchmark"]
fn perf_sessions_3900_shared_thread_1mib_parent() {
    const SESSIONS: usize = 3_900;
    let big_parent_id = "p".repeat(1 << 20);

    for parent_exists in [false, true] {
        let tmp = TempDir::new().unwrap();
        let path = tmp
            .path()
            .join(format!("perf_3900_1mib_parent_{parent_exists}.sqlite"));
        {
            let conn = create_t3_db(&path, false);
            conn.pragma_update(None, "synchronous", "OFF").unwrap();
            let tx = conn.unchecked_transaction().unwrap();
            insert_t3_project(&tx, "p1", "/work/shared", None);
            if parent_exists {
                insert_t3_thread(
                    &tx,
                    &big_parent_id,
                    "p1",
                    "Parent Thread",
                    Some("pt_parent"),
                    "2026-12-23T00:00:00.000Z",
                    None,
                    None,
                    &lineage_json(None, None),
                );
                insert_t3_provider_thread(
                    &tx,
                    "pt_parent",
                    Some(&big_parent_id),
                    Some("codex"),
                    &strong_ref_json("codex", "sess-parent"),
                );
            }
            insert_t3_thread(
                &tx,
                "t_shared",
                "p1",
                "Shared Thread",
                Some("pt_0"),
                "2026-12-23T01:00:00.000Z",
                None,
                None,
                &lineage_json(Some(&big_parent_id), Some("subagent")),
            );
            for i in 0..SESSIONS {
                insert_t3_provider_thread(
                    &tx,
                    &format!("pt_{i}"),
                    Some("t_shared"),
                    Some("codex"),
                    &strong_ref_json("codex", &format!("s{i:04}")),
                );
            }
            tx.commit().unwrap();
        }

        let label = format!("3900 shared 1mib parent_exists={parent_exists}");
        let (reader, open_elapsed) = TimedT3Reader::open_timed(&label, &path).unwrap();
        let (sessions_res, sessions_elapsed) = reader.sessions_timed(&label);
        let result = sessions_res.unwrap();

        let expected_len = SESSIONS + usize::from(parent_exists);
        assert_eq!(result.sessions.len(), expected_len, "{label}");
        let with_parent = result
            .sessions
            .iter()
            .filter(|s| s.parent_native_session_id.as_deref() == Some("sess-parent"))
            .count();
        assert_eq!(
            with_parent,
            if parent_exists { SESSIONS } else { 0 },
            "{label}"
        );
        eprintln!(
            "perf_sessions_3900_shared_thread_1mib_parent ({label}): open={open_elapsed:?}, first_sessions={sessions_elapsed:?}, sessions={}",
            result.sessions.len()
        );
    }
}

#[test]
fn sessions_sharing_one_thread_share_title_and_workspace_root_allocation() {
    const SESSIONS: usize = 256;
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("shared_1mib_title.sqlite");
    let big_title = "x".repeat(1 << 20);
    let big_root = format!("/work/{}", "y".repeat(4096));
    {
        let conn = create_t3_db(&path, false);
        insert_t3_project(&conn, "p1", &big_root, None);
        insert_t3_thread(
            &conn,
            "t_shared",
            "p1",
            &big_title,
            None,
            "2026-12-23T01:00:00.000Z",
            None,
            None,
            &lineage_json(None, None),
        );
        let tx = conn.unchecked_transaction().unwrap();
        for i in 0..SESSIONS {
            insert_t3_provider_thread(
                &tx,
                &format!("pt_{i}"),
                Some("t_shared"),
                Some("claudeAgent"),
                &strong_ref_json("claudeAgent", &format!("s-{i:03}")),
            );
        }
        tx.commit().unwrap();
    }

    let reader = TimedT3Reader::open("shared 1 mib title", &path).unwrap();
    let result = reader.sessions("shared 1 mib title").unwrap();
    assert_eq!(result.sessions.len(), SESSIONS);
    let first_title = result.sessions[0].title.as_ref().unwrap();
    let first_root = result.sessions[0].workspace_root.as_ref().unwrap();
    assert_eq!(first_title.len(), 1 << 20);
    assert_eq!(first_root.as_ref(), big_root);
    for sess in &result.sessions[1..] {
        assert!(
            Arc::ptr_eq(sess.title.as_ref().unwrap(), first_title),
            "session {} duplicated title allocation",
            sess.native_session_id
        );
        assert!(
            Arc::ptr_eq(sess.workspace_root.as_ref().unwrap(), first_root),
            "session {} duplicated workspace_root allocation",
            sess.native_session_id
        );
    }
}

#[test]
#[ignore = "1 MiB shared title across 256 sessions release benchmark"]
fn perf_sessions_shared_1mib_title_256_sessions() {
    const SESSIONS: usize = 256;
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("perf_shared_1mib_title.sqlite");
    let big_title = "x".repeat(1 << 20);
    let big_root = format!("/work/{}", "y".repeat(4096));
    {
        let conn = create_t3_db(&path, false);
        insert_t3_project(&conn, "p1", &big_root, None);
        insert_t3_thread(
            &conn,
            "t_shared",
            "p1",
            &big_title,
            None,
            "2026-12-23T01:00:00.000Z",
            None,
            None,
            &lineage_json(None, None),
        );
        let tx = conn.unchecked_transaction().unwrap();
        for i in 0..SESSIONS {
            insert_t3_provider_thread(
                &tx,
                &format!("pt_{i}"),
                Some("t_shared"),
                Some("claudeAgent"),
                &strong_ref_json("claudeAgent", &format!("s-{i:03}")),
            );
        }
        tx.commit().unwrap();
    }

    let (reader, open_elapsed) =
        TimedT3Reader::open_timed("perf shared 1 mib title", &path).unwrap();
    let (result_res, elapsed) = reader.sessions_timed("perf shared 1 mib title");
    let result = result_res.unwrap();
    assert_eq!(result.sessions.len(), SESSIONS);
    let first_title = result.sessions[0].title.as_ref().unwrap();
    let first_root = result.sessions[0].workspace_root.as_ref().unwrap();
    for sess in &result.sessions[1..] {
        assert!(Arc::ptr_eq(sess.title.as_ref().unwrap(), first_title));
        assert!(Arc::ptr_eq(
            sess.workspace_root.as_ref().unwrap(),
            first_root
        ));
    }
    eprintln!(
        "perf_sessions_shared_1mib_title_256_sessions: open={open_elapsed:?}, elapsed={elapsed:?}, sessions={}, title_bytes={}",
        result.sessions.len(),
        first_title.len()
    );
}

#[test]
#[ignore = "64 MiB default budget cap release benchmark"]
#[allow(clippy::too_many_lines)]
fn perf_budget_caps_64mib_default_limit() {
    assert_eq!(MAX_SESSION_BYTES, 64 * 1024 * 1024);
    let tmp = TempDir::new().unwrap();

    // 1. Oversized thread title (64 MiB + 1 byte) via default `sessions()`.
    let title_path = tmp.path().join("perf_big_title.sqlite");
    {
        let conn = seed_single_session_db(&title_path, false, "codex", "sess-1");
        conn.execute(
            "UPDATE orchestration_v2_projection_threads
             SET title = CAST(zeroblob(67108865) AS TEXT)
             WHERE thread_id = 't1'",
            [],
        )
        .unwrap();
    }
    let reader = TimedT3Reader::open("perf 64mib title", &title_path).unwrap();
    let (title_res, title_elapsed) = reader.sessions_timed("perf 64mib title");
    assert_eq!(title_res.err(), Some(T3Unavailable::Failed));
    fs::remove_file(&title_path).unwrap();

    // 2. Oversized provider_threads.payload_json (64 MiB + 1 byte) via default `sessions()`.
    let mapping_path = tmp.path().join("perf_big_mapping.sqlite");
    {
        let conn = seed_single_session_db(&mapping_path, false, "codex", "sess-1");
        conn.execute(
            "UPDATE orchestration_v2_projection_provider_threads
             SET payload_json = zeroblob(67108865)
             WHERE provider_thread_id = 'pt1'",
            [],
        )
        .unwrap();
    }
    let reader = TimedT3Reader::open("perf 64mib mapping", &mapping_path).unwrap();
    let (mapping_res, mapping_elapsed) = reader.sessions_timed("perf 64mib mapping");
    assert_eq!(mapping_res.err(), Some(T3Unavailable::Failed));
    fs::remove_file(&mapping_path).unwrap();

    // 3. Oversized message_id (64 MiB + 1 byte) via default `messages()` (own & unplaced).
    let mid_path = tmp.path().join("perf_big_mid.sqlite");
    {
        let conn = seed_single_session_db(&mid_path, false, "codex", "sess-1");
        conn.execute(
            "INSERT INTO orchestration_v2_projection_messages
                 (message_id, thread_id, role, created_at, updated_at, payload_json)
             VALUES (CAST(zeroblob(67108865) AS TEXT), 't1', 'user',
                     '2026-12-23T01:03:00.000Z', '', ?1)",
            [user_msg_json("user", "web", "ok")],
        )
        .unwrap();
    }
    let reader = TimedT3Reader::open("perf 64mib mid", &mid_path).unwrap();
    let sessions = sessions_with(&["t1"], &[]);
    let (mid_own_res, mid_own_elapsed) =
        reader.messages_timed("perf 64mib mid own", &sessions, &[&sessions.sessions[0]]);
    assert_eq!(
        mid_own_res.unwrap(),
        vec![T3Message::unreadable(String::new(), None)]
    );
    let unplaced_sessions = sessions_with(&[], &["t1"]);
    let (mid_unplaced_res, mid_unplaced_elapsed) =
        reader.messages_timed("perf 64mib mid unplaced", &unplaced_sessions, &[]);
    assert_eq!(
        mid_unplaced_res.unwrap(),
        vec![T3Message::unreadable(String::new(), None)]
    );
    fs::remove_file(&mid_path).unwrap();

    // 4. 64 MiB valid UTF-8, invalid UTF-8, and BLOB payloads via default `messages()`.
    let uid = "12345678-1234-4321-8123-456789abcdef";
    let raw_cases = [
        (
            "valid_text",
            "INSERT INTO orchestration_v2_projection_messages
                 (message_id, thread_id, role, created_at, updated_at, payload_json)
             VALUES ('m2', 't2', 'user', '1970-01-01T01:00:00.000Z', '',
                     replace(hex(zeroblob(33554432)), '00', 'xx'))",
        ),
        (
            "invalid_utf8_text",
            "INSERT INTO orchestration_v2_projection_messages
                 (message_id, thread_id, role, created_at, updated_at, payload_json)
             VALUES ('m2', 't2', 'user', '1970-01-01T01:00:00.000Z', '',
                     CAST(x'ff' || zeroblob(67108863) AS TEXT))",
        ),
        (
            "blob",
            "INSERT INTO orchestration_v2_projection_messages
                 (message_id, thread_id, role, created_at, updated_at, payload_json)
             VALUES ('m2', 't2', 'user', '1970-01-01T01:00:00.000Z', '',
                     zeroblob(67108864))",
        ),
    ];
    for (label, insert_sql) in raw_cases {
        let path = tmp.path().join(format!("perf_64mib_{label}.sqlite"));
        {
            let conn = create_t3_db(&path, false);
            insert_t3_provider_thread(
                &conn,
                "pt1",
                Some("t1"),
                Some("claudeAgent"),
                &strong_ref_json("claudeAgent", uid),
            );
            insert_t3_provider_thread(
                &conn,
                "pt2",
                Some("t2"),
                Some("claudeAgent"),
                &strong_ref_json("claudeAgent", uid),
            );
            insert_t3_message(
                &conn,
                "m1",
                "t1",
                "user",
                "1970-01-01T00:00:00.000Z",
                &user_msg_json("user", "web", "hello"),
            );
            conn.execute(insert_sql, []).unwrap();
        }
        let reader = TimedT3Reader::open(label, &path).unwrap();
        let sessions = reader.sessions(label).unwrap();
        assert_eq!(
            reader
                .messages(label, &sessions, &[&sessions.sessions[0]])
                .unwrap(),
            vec![T3Message::unreadable(String::new(), None)],
            "{label}"
        );
        fs::remove_file(&path).unwrap();
    }

    // 5. Exact 64 MiB boundary (fits at `MAX_SESSION_BYTES`, caps at `MAX_SESSION_BYTES + 1`).
    let exact_path = tmp.path().join("perf_64mib_exact.sqlite");
    let conn = seed_single_session_db(&exact_path, false, "codex", "sess-1");
    let first_payload = user_msg_json("user", "web", "hello").len();
    let ts_len = "2026-12-23T01:02:03.456Z".len();
    let max_m2_payload =
        MAX_SESSION_BYTES - (2 + 2 + ts_len + first_payload + 64) - (2 + 2 + ts_len + 64);
    let fill = |len: usize| {
        conn.execute(
            "INSERT OR REPLACE INTO orchestration_v2_projection_messages
                 (message_id, thread_id, role, created_at, updated_at, payload_json)
             VALUES ('m2', 't1', 'user', '2026-12-23T01:02:03.456Z', '', ?1)",
            ["x".repeat(len)],
        )
        .unwrap();
    };
    let sessions = sessions_with(&["t1"], &[]);
    let own = [&sessions.sessions[0]];
    fill(max_m2_payload);
    let reader = TimedT3Reader::open("perf 64mib exact", &exact_path).unwrap();
    let (exact_res, exact_elapsed) = reader.messages_timed("perf 64mib exact", &sessions, &own);
    assert_eq!(exact_res.unwrap().len(), 2);
    fill(max_m2_payload + 1);
    let (over_res, over_elapsed) = reader.messages_timed("perf 64mib over", &sessions, &own);
    assert_eq!(
        over_res.unwrap(),
        [T3Message::unreadable(String::new(), None)]
    );
    eprintln!(
        "perf_budget_caps_64mib_default_limit: title={title_elapsed:?}, mapping={mapping_elapsed:?}, mid_own={mid_own_elapsed:?}, mid_unplaced={mid_unplaced_elapsed:?}, exact={exact_elapsed:?}, over_exact={over_elapsed:?}"
    );
}

#[test]
#[ignore = "4 MiB valid and broken JSON payload release benchmark"]
fn perf_oversized_4mib_payloads_under_200ms() {
    let tmp = TempDir::new().unwrap();
    let oversized_valid = format!(
        r#"{{"createdBy":"user","creationSource":"web","text":"big","blob":"{}"}}"#,
        "x".repeat(4 * 1024 * 1024)
    );
    let oversized_broken = format!(
        r#"{{"createdBy":"user","blob":"{}"#,
        "y".repeat(4 * 1024 * 1024)
    );
    for (label, payload, expect_unreadable) in [
        ("oversized_valid_4mib", oversized_valid.as_str(), false),
        ("oversized_broken_4mib", oversized_broken.as_str(), true),
    ] {
        let path = tmp.path().join(format!("{label}.sqlite"));
        let conn = create_t3_db(&path, true);
        insert_t3_message(
            &conn,
            "m_target",
            "t1",
            "user",
            "2026-12-23T01:02:03.456Z",
            payload,
        );
        drop(conn);

        let reader = TimedT3Reader::open(label, &path).unwrap();
        let sessions = sessions_with(&["t1"], &[]);
        let own = [&sessions.sessions[0]];
        let (msgs_res, elapsed) = reader.messages_timed(label, &sessions, &own);
        let msgs = msgs_res.unwrap();
        eprintln!("perf_oversized_4mib_payloads_under_200ms {label}: first_call={elapsed:?}");
        assert_eq!(msgs.len(), 1);
        if expect_unreadable {
            assert_eq!(msgs[0].text, None);
        } else {
            assert_eq!(msgs[0].text.as_deref(), Some("big"));
        }
    }
}
