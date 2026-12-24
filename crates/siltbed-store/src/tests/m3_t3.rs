//! M3 T3 Code read-only database reader (`store::t3`) tests (§3.12, `VENDOR_FORMATS` §4).
//!
//! All databases are synthetic and built under `tempfile::TempDir`; `~/.t3` is never touched.

use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use rusqlite::{Connection, params};
use serde_json::json;
use siltbed_core::t3::{T3Message, T3Session};
use siltbed_core::time::format_utc_ms;
use tempfile::TempDir;

use crate::t3::{MAX_SESSION_BYTES, MESSAGE_COUNT_SQL, MESSAGES_SQL, T3Reader, T3Unavailable};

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

/// Every call has to be fast, the first one as well.
fn assert_quick(label: &str, mut call: impl FnMut()) {
    for attempt in 1..=3 {
        let start = Instant::now();
        call();
        let elapsed = start.elapsed();
        assert!(
            elapsed < Duration::from_millis(200),
            "{label}: call {attempt} took {elapsed:?}"
        );
    }
}

fn session_with(thread_ids: &[&str], unplaced_thread_ids: &[&str]) -> T3Session {
    let owned = |ids: &[&str]| ids.iter().map(|id| (*id).to_string()).collect();
    T3Session {
        provider: "codex".into(),
        native_session_id: "sess-1".into(),
        thread_ids: owned(thread_ids),
        unplaced_thread_ids: owned(unplaced_thread_ids),
        title: None,
        workspace_root: None,
        parent_native_session_id: None,
    }
}

#[test]
fn open_handles_missing_invalid_and_special_paths() {
    let tmp = TempDir::new().unwrap();

    let absent = tmp.path().join("absent.sqlite");
    assert_quick("missing db", || {
        assert_eq!(
            T3Reader::open(&absent).err(),
            Some(T3Unavailable::NotInstalled)
        );
    });
    assert_eq!(
        T3Reader::open(&tmp.path().join("no_such_dir/statev2.sqlite")).err(),
        Some(T3Unavailable::NotInstalled)
    );
    assert_eq!(
        T3Reader::open(tmp.path()).err(),
        Some(T3Unavailable::Failed)
    );

    let junk = tmp.path().join("junk.sqlite");
    fs::write(&junk, b"definitely not a sqlite database").unwrap();
    assert_eq!(T3Reader::open(&junk).err(), Some(T3Unavailable::Failed));

    let tricky_dir = tmp.path().join("dir with spaces ? # %20");
    fs::create_dir_all(&tricky_dir).unwrap();
    let tricky_db = tricky_dir.join("state ? # %25 v2.sqlite");
    drop(seed_single_session_db(&tricky_db, false, "codex", "sess-1"));

    let reader = T3Reader::open(&tricky_db).unwrap();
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

    assert_eq!(reader.sessions().unwrap().len(), 1);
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
        assert_quick(drop_table, || {
            assert_eq!(
                T3Reader::open(&p).err(),
                Some(T3Unavailable::SchemaMismatch),
                "missing table {drop_table}"
            );
        });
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
            assert_quick(omitted, || {
                assert_eq!(
                    T3Reader::open(&p).err(),
                    Some(T3Unavailable::SchemaMismatch),
                    "missing {}.{omitted}",
                    spec.table
                );
            });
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
        let before = T3Reader::open(&path).unwrap();
        conn.execute(
            &format!(
                "INSERT INTO orchestration_v2_projection_messages
                     (message_id, thread_id, role, created_at, updated_at, payload_json)
                 VALUES ('m2', 't1', 'user', '2026-12-23T01:02:03.457Z', '', {value})"
            ),
            [payload],
        )
        .unwrap();
        let after = T3Reader::open(&path).unwrap();
        for reader in [before, after] {
            let session = &reader.sessions().unwrap()[0];
            assert_quick(value, || {
                let messages = reader.messages(session).unwrap();
                assert_eq!(messages.len(), 2, "{value} {payload}");
                assert_eq!(messages[0].text.as_deref(), Some("hello"));
                assert_eq!(
                    messages[1],
                    T3Message::unreadable("m2".into(), Some(1_797_987_723_457)),
                    "{value} {payload}"
                );
            });
        }
    }
}

#[test]
fn an_empty_database_has_no_sessions() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("empty_valid.sqlite");
    drop(create_t3_db(&path, false));
    assert_eq!(T3Reader::open(&path).unwrap().sessions(), Ok(Vec::new()));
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
            let reader = T3Reader::open(&path).unwrap();
            let sessions = reader.sessions().unwrap();
            assert_eq!(sessions.len(), 1);
            let msgs = reader.messages(&sessions[0]).unwrap();
            assert_eq!(msgs.len(), 1);
            assert_eq!(reader.message_count(&sessions[0]).unwrap(), 1);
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

    let reader = T3Reader::open(&path).unwrap();
    let sessions = reader.sessions().unwrap();
    assert_eq!(sessions.len(), 1);

    writer.execute_batch("BEGIN EXCLUSIVE").unwrap();

    assert_quick("open under exclusive lock", || {
        assert_eq!(T3Reader::open(&path).err(), Some(T3Unavailable::Busy));
    });

    assert_quick("sessions under exclusive lock", || {
        assert_eq!(reader.sessions().err(), Some(T3Unavailable::Busy));
    });

    assert_quick("messages under exclusive lock", || {
        assert_eq!(
            reader.messages(&sessions[0]).err(),
            Some(T3Unavailable::Busy)
        );
    });

    assert_quick("message_count under exclusive lock", || {
        assert_eq!(
            reader.message_count(&sessions[0]).err(),
            Some(T3Unavailable::Busy)
        );
    });

    writer.execute_batch("ROLLBACK").unwrap();
    assert_eq!(reader.sessions().unwrap().len(), 1);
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
            assert_ne!(sessions.len(), 0);
            for s in &sessions {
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
            if let Some(last) = sessions.last() {
                assert_eq!(reader.messages(last).unwrap().len(), 1);
                assert_eq!(reader.message_count(last).unwrap(), 1);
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
    assert!(reader.sessions().unwrap().len() >= 30);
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

    let reader = T3Reader::open(&path).unwrap();
    let sessions = reader.sessions().unwrap();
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
    // The agent that ran in it is unknown, or its notes cannot be read or contradict themselves.
    assert_eq!(sessions[0].unplaced_thread_ids, vec!["t_early"]);
    assert_eq!(sessions[1].unplaced_thread_ids, Vec::<String>::new());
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
        let conn = seed_single_session_db(&path, false, "codex", "sess-1");
        insert_t3_provider_thread(&conn, "pt0", Some("t0"), Some("antigravity"), "{}");
        insert_t3_provider_thread(&conn, "pt2", Some("t2"), driver, &payload);
        insert_t3_provider_thread(
            &conn,
            "pt3",
            Some("t3"),
            Some("claudeAgent"),
            &strong_ref_json("claudeAgent", "sess-2"),
        );
        insert_t3_message(
            &conn,
            "m2",
            "t2",
            "user",
            "2026-12-23T01:02:03.456Z",
            &user_msg_json("agent", "server", "hello"),
        );
        drop(conn);

        let reader = T3Reader::open(&path).unwrap();
        let sessions = reader.sessions().unwrap();
        assert_eq!(sessions.len(), 2, "{label}");
        for session in &sessions {
            let unplaced: &[&str] = if is_unplaced { &["t2"] } else { &[] };
            assert_eq!(session.unplaced_thread_ids, unplaced, "{label}");
        }
        let messages = reader.messages(&sessions[1]).unwrap();
        assert_eq!(messages[0].text.as_deref(), Some("hello"), "{label}");
        let rest: Vec<T3Message> = is_unplaced
            .then(|| T3Message::unreadable("m2".into(), Some(1_797_987_723_456)))
            .into_iter()
            .collect();
        assert_eq!(messages[1..], rest, "{label}");
        let count = reader.message_count(&sessions[1]).unwrap();
        assert_eq!(count, messages.len() as u64, "{label}");
        fs::remove_file(&path).unwrap();
    }
}

#[test]
fn a_session_that_does_not_fit_in_memory_is_not_read_in_part() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("large.sqlite");
    let conn = seed_single_session_db(&path, false, "codex", "sess-1");
    let first = user_msg_json("user", "web", "hello").len();
    let fill = |len: usize| {
        conn.execute(
            "INSERT OR REPLACE INTO orchestration_v2_projection_messages
                 (message_id, thread_id, role, created_at, updated_at, payload_json)
             VALUES ('m2', 't1', 'user', '2026-12-23T01:02:03.456Z', '', ?1)",
            ["x".repeat(len)],
        )
        .unwrap();
    };
    let session = session_with(&["t1"], &[]);
    fill(MAX_SESSION_BYTES - first);
    let reader = T3Reader::open(&path).unwrap();
    assert_eq!(reader.messages(&session).unwrap().len(), 2);

    fill(MAX_SESSION_BYTES - first + 1);
    assert_eq!(
        reader.messages(&session).unwrap(),
        [T3Message::unreadable(String::new(), None)]
    );
    assert_eq!(reader.message_count(&session).unwrap(), 2);

    // It is not read at all if it is not known to belong to the session.
    conn.execute(
        "UPDATE orchestration_v2_projection_messages SET thread_id = 't2' WHERE message_id = 'm2'",
        [],
    )
    .unwrap();
    let session = session_with(&["t1"], &["t2"]);
    assert_eq!(reader.messages(&session).unwrap().len(), 2);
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

    let reader = T3Reader::open(&path).unwrap();
    let by_key: HashMap<(String, String), T3Session> = reader
        .sessions()
        .unwrap()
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

    let reader = T3Reader::open(&path).unwrap();
    let session = session_with(&["t1", "t2"], &[]);

    let msgs = reader.messages(&session).unwrap();
    assert_eq!(reader.message_count(&session).unwrap(), 10);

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

    let reader = T3Reader::open(&path).unwrap();
    let sessions = reader.sessions().unwrap();
    assert!(sessions.iter().all(|s| s.native_session_id != "sess-spoof"));
    let clean = sessions
        .iter()
        .find(|s| s.native_session_id == "sess-clean")
        .unwrap();
    assert_eq!(clean.title.as_deref(), Some("Clean Thread"));
    let dup_thread_sess = sessions
        .iter()
        .find(|s| s.native_session_id == "sess-dup-thread")
        .unwrap();
    assert_eq!(dup_thread_sess.title, None);
    assert_eq!(dup_thread_sess.parent_native_session_id, None);

    let msgs = reader.messages(clean).unwrap();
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

    let reader = T3Reader::open(&path).unwrap();
    let sessions = reader.sessions().unwrap();
    let msgs = reader.messages(&sessions[0]).unwrap();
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
    let session = session_with(&["t1"], &[]);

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

        let reader = T3Reader::open(&path).unwrap();
        let messages = reader.messages(&session).unwrap();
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
    let messages = T3Reader::open(&int_path)
        .unwrap()
        .messages(&session)
        .unwrap();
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
    let session = session_with(&["t1"], &[]);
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
    let reader = T3Reader::open(&benign_path).unwrap();
    let got = reader.messages(&session).unwrap();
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

        let reader = T3Reader::open(&path).unwrap();
        let session = &reader.sessions().unwrap()[0];
        let msgs = reader.messages(session).unwrap();
        assert_eq!(msgs.len(), 2, "reverse={reverse}");
        assert_eq!(reader.message_count(session).unwrap(), 2);
        assert!(msgs.iter().all(|m| m.message_id == "dup"));
        assert!(msgs.iter().any(|m| m.created_by == "agent"));
        assert!(msgs.iter().any(|m| m.created_by == "user"));
        results.push(msgs);
    }
    assert_eq!(results[0], results[1]);

    // Duplicate thread IDs inside `T3Session.thread_ids` still return each row once.
    let single = tmp.path().join("dup_tid.sqlite");
    drop(seed_single_session_db(&single, true, "codex", "sess-1"));
    let reader = T3Reader::open(&single).unwrap();
    let mut session = reader.sessions().unwrap().pop().unwrap();
    session.thread_ids.push("t1".into());
    assert_eq!(reader.messages(&session).unwrap().len(), 1);
    assert_eq!(reader.message_count(&session).unwrap(), 1);
}

#[test]
fn corrupted_missing_wrong_type_and_oversized_payloads_return_within_200ms() {
    let tmp = TempDir::new().unwrap();
    let oversized_valid = format!(
        r#"{{"createdBy":"user","creationSource":"web","text":"big","blob":"{}"}}"#,
        "x".repeat(4 * 1024 * 1024)
    );
    let oversized_broken = format!(
        r#"{{"createdBy":"user","blob":"{}"#,
        "y".repeat(4 * 1024 * 1024)
    );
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

        let reader = T3Reader::open(&path).unwrap();
        let session = session_with(&["t1"], &[]);
        assert_quick(label, || {
            let msgs = reader.messages(&session).unwrap();
            assert_eq!(msgs.len(), 1, "{label}");
            assert_eq!(msgs[0].message_id, "m_target", "{label}");
            if expect_unreadable {
                assert_eq!(msgs[0].text, None, "{label}");
            } else {
                assert_eq!(msgs[0].text.as_deref(), Some("big"), "{label}");
            }
        });
    }
}

#[test]
fn message_count_counts_only_user_rows_in_session_threads() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("counts.sqlite");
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

    let reader = T3Reader::open(&path).unwrap();
    let make = |thread_ids| session_with(thread_ids, &[]);
    assert_eq!(reader.message_count(&make(&[])).unwrap(), 0);
    assert_eq!(reader.message_count(&make(&["t1"])).unwrap(), 1);
    assert_eq!(reader.message_count(&make(&["t1", "t2"])).unwrap(), 2);
    assert_eq!(reader.message_count(&make(&["t_missing"])).unwrap(), 0);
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

    let reader = T3Reader::open(&path).unwrap();
    let by_id: HashMap<String, T3Session> = reader
        .sessions()
        .unwrap()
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

    let reader = T3Reader::open(&path).unwrap();
    let big_session = T3Session {
        provider: "codex".into(),
        native_session_id: "sess-bulk".into(),
        thread_ids: many_threads,
        unplaced_thread_ids: Vec::new(),
        title: None,
        workspace_root: None,
        parent_native_session_id: None,
    };
    let bulk = reader.messages(&big_session).unwrap();
    assert_eq!(bulk.len(), 2_400);
    assert_eq!(reader.message_count(&big_session).unwrap(), 2_400);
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

    for (label, sql) in [("messages", MESSAGES_SQL), ("count", MESSAGE_COUNT_SQL)] {
        assert!(
            !sql.to_ascii_uppercase().contains("UNION"),
            "{label} must not use UNION"
        );
        let mut statement = reader
            .connection()
            .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
            .unwrap();
        let plan: Vec<String> = statement
            .query_map(params!["[]"], |r| r.get(3))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        let tables: Vec<&String> = plan
            .iter()
            .filter(|line| line.contains(" orchestration_v2_projection_messages "))
            .collect();
        assert_eq!(tables.len(), 1, "{label}: {plan:?}");
        assert!(
            tables[0].contains("thread_created_idx (thread_id=?)"),
            "{label}: {plan:?}"
        );
    }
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
    let t_open = Instant::now();
    let reader = T3Reader::open(&path).unwrap();
    let open_elapsed = t_open.elapsed();

    let t_sessions = Instant::now();
    let sessions = reader.sessions().unwrap();
    let sessions_elapsed = t_sessions.elapsed();
    assert_eq!(sessions.len(), 200);

    let target = sessions
        .iter()
        .find(|s| s.native_session_id == "sess-0100")
        .unwrap();
    let t_messages = Instant::now();
    let msgs = reader.messages(target).unwrap();
    let messages_elapsed = t_messages.elapsed();
    assert_eq!(msgs.len(), 150);

    let t_count = Instant::now();
    let count = reader.message_count(target).unwrap();
    let count_elapsed = t_count.elapsed();
    assert_eq!(count, 150);

    eprintln!(
        "perf_30k ({db_size_mb} MB): open={open_elapsed:?}, sessions={sessions_elapsed:?}, messages={messages_elapsed:?}, message_count={count_elapsed:?}"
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
    let reader = T3Reader::open(&path).unwrap();
    let sessions = reader.sessions().unwrap();
    let target = &sessions[0];

    let t_count = Instant::now();
    let count = reader.message_count(target).unwrap();
    let count_elapsed = t_count.elapsed();
    assert_eq!(count, 10_000);

    let t_msgs = Instant::now();
    let msgs = reader.messages(target).unwrap();
    let msgs_elapsed = t_msgs.elapsed();
    assert_eq!(msgs.len(), 10_000);

    eprintln!(
        "perf_10k_thread ({db_size_mb} MB, 10k x 6KB user msgs in 1 thread): message_count={count_elapsed:?}, messages={msgs_elapsed:?}"
    );
}
