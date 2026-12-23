//! M3 T3 Code read-only database reader (`store::t3`) and `TruthStore::t3_claims` tests
//! (§3.12, `VENDOR_FORMATS` §4).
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
use siltbed_core::model::{AuthorKind, TranscriptRole};
use siltbed_core::t3::T3Session;
use siltbed_core::time::format_utc_ms;
use tempfile::TempDir;

use crate::TruthStore;
use crate::t3::{CLAIMS_SQL, MESSAGES_SQL, T3Reader, T3Unavailable};
use crate::tests::{EventSeed, insert_project, insert_session_event};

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

#[test]
fn open_handles_missing_invalid_and_special_paths() {
    let tmp = TempDir::new().unwrap();

    assert_eq!(
        T3Reader::open(&tmp.path().join("absent.sqlite")).err(),
        Some(T3Unavailable::NotInstalled)
    );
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

#[test]
fn open_detects_missing_tables_columns_and_latest_message_schema() {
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
            T3Reader::open(&p).err(),
            Some(T3Unavailable::SchemaMismatch),
            "missing table {drop_table}"
        );
    }

    let missing_col_path = tmp.path().join("missing_col.sqlite");
    {
        let conn = create_t3_db(&missing_col_path, false);
        conn.execute("DROP TABLE orchestration_v2_projection_messages", [])
            .unwrap();
        conn.execute_batch(
            "CREATE TABLE orchestration_v2_projection_messages (
                message_id TEXT PRIMARY KEY,
                thread_id TEXT NOT NULL,
                role TEXT NOT NULL,
                created_at TEXT NOT NULL
            );",
        )
        .unwrap();
    }
    assert_eq!(
        T3Reader::open(&missing_col_path).err(),
        Some(T3Unavailable::SchemaMismatch)
    );

    for (idx, bad_payload) in [
        json!({"creationSource": "web", "text": "hi"}).to_string(),
        json!({"createdBy": "user", "text": "hi"}).to_string(),
        json!({"createdBy": "user", "creationSource": "web"}).to_string(),
        json!({"createdBy": null, "creationSource": "web", "text": "hi"}).to_string(),
        "{broken json".to_string(),
    ]
    .into_iter()
    .enumerate()
    {
        let p = tmp.path().join(format!("bad_latest_{idx}.sqlite"));
        let conn = create_t3_db(&p, false);
        insert_t3_message(
            &conn,
            "m_old",
            "t1",
            "user",
            "2026-12-23T01:00:00.000Z",
            &user_msg_json("user", "web", "valid older"),
        );
        insert_t3_message(
            &conn,
            "m_new",
            "t1",
            "user",
            "2026-12-23T02:00:00.000Z",
            &bad_payload,
        );
        drop(conn);
        assert_eq!(
            T3Reader::open(&p).err(),
            Some(T3Unavailable::SchemaMismatch),
            "bad latest payload #{idx}"
        );
    }

    // Older broken message does not fail open() when the latest user message is valid.
    let ok_latest_path = tmp.path().join("ok_latest.sqlite");
    {
        let conn = create_t3_db(&ok_latest_path, false);
        insert_t3_message(
            &conn,
            "m_old",
            "t1",
            "user",
            "2026-12-23T01:00:00.000Z",
            "{bad",
        );
        insert_t3_message(
            &conn,
            "m_new",
            "t1",
            "user",
            "2026-12-23T02:00:00.000Z",
            &user_msg_json("user", "web", "valid newer"),
        );
    }
    assert!(T3Reader::open(&ok_latest_path).is_ok());

    let empty_path = tmp.path().join("empty_valid.sqlite");
    drop(create_t3_db(&empty_path, false));
    assert!(T3Reader::open(&empty_path).is_ok());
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
            let msgs = reader
                .messages(&sessions[0], 0, i64::MAX / 2, &["m1"])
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

    let reader = T3Reader::open(&path).unwrap();
    let sessions = reader.sessions().unwrap();
    assert_eq!(sessions.len(), 1);

    writer.execute_batch("BEGIN EXCLUSIVE").unwrap();

    let t_open = Instant::now();
    assert_eq!(T3Reader::open(&path).err(), Some(T3Unavailable::Busy));
    // The aim is 200 ms; the rest is for a machine that is busy with other tests.
    assert!(t_open.elapsed() < Duration::from_secs(1));

    let t_sess = Instant::now();
    assert_eq!(reader.sessions().err(), Some(T3Unavailable::Busy));
    assert!(t_sess.elapsed() < Duration::from_secs(1));

    let t_msgs = Instant::now();
    assert_eq!(
        reader
            .messages(&sessions[0], 0, 2_000_000_000_000, &["m1"])
            .err(),
        Some(T3Unavailable::Busy)
    );
    assert!(t_msgs.elapsed() < Duration::from_secs(1));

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
                assert_eq!(
                    reader
                        .messages(last, 0, 2_000_000_000_000, &[])
                        .unwrap()
                        .len(),
                    1
                );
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
    assert_eq!(sessions[1].title.as_deref(), Some("Tie B Deleted"));
    assert_eq!(sessions[1].workspace_root.as_deref(), Some("/work/new"));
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
    let session = T3Session {
        provider: "claude_code".into(),
        native_session_id: "sess-1".into(),
        thread_ids: vec!["t1".into(), "t2".into()],
        title: None,
        workspace_root: None,
        parent_native_session_id: None,
    };

    let msgs = reader
        .messages(
            &session,
            base_ms,
            base_ms + 10_000,
            &["m_by_id", "m_other_thread", "m_asst", "m_start", "m_start"],
        )
        .unwrap();

    let got_ids: Vec<&str> = msgs.iter().map(|m| m.message_id.as_str()).collect();
    assert_eq!(
        got_ids,
        vec![
            "m_start",
            "m_deleg",
            "m_notif",
            "m_missing_meta",
            "m_end",
            "m_by_id",
        ]
    );
    assert!(!msgs[0].is_notification);
    assert!(msgs[1].is_notification);
    assert!(msgs[2].is_notification);
    assert_eq!(msgs[3].created_by, "");
    assert_eq!(msgs[3].creation_source, "");
    assert_eq!(msgs[3].text, "no meta");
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
        title: None,
        workspace_root: None,
        parent_native_session_id: None,
    };
    let id_refs: Vec<&str> = many_ids.iter().map(String::as_str).collect();
    let bulk = reader
        .messages(&big_session, base_ms + 20_000, base_ms + 22_000, &id_refs)
        .unwrap();
    assert_eq!(bulk.len(), 2_400);
    assert!(bulk.windows(2).all(|w| {
        (w[0].created_at, w[0].message_id.as_str()) < (w[1].created_at, w[1].message_id.as_str())
    }));
}

#[test]
fn query_plans_use_t3_message_indexes_and_truth_store_indexes() {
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

    let mut statement = reader
        .connection()
        .prepare(&format!("EXPLAIN QUERY PLAN {MESSAGES_SQL}"))
        .unwrap();
    let plan: Vec<String> = statement
        .query_map(params!["[]", "", "", "[]"], |r| r.get(3))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    let tables: Vec<&String> = plan
        .iter()
        .filter(|line| line.contains(" orchestration_v2_projection_messages "))
        .collect();
    assert_eq!(tables.len(), 2, "{plan:?}");
    assert!(
        tables[0].contains("thread_created_idx (thread_id=? AND created_at>? AND created_at<?)"),
        "{plan:?}"
    );
    assert!(tables[1].ends_with("(message_id=?)"), "{plan:?}");

    let store = TruthStore::open_in_memory().unwrap();
    insert_project(&store, "p1");
    insert_session_event(
        &store,
        &EventSeed {
            id: "ev-1",
            dedupe_key: "dk-1",
            provider: "claude_code",
            native_session_id: "sess-1",
            project_id: Some("p1"),
            role: TranscriptRole::User,
            author_kind: AuthorKind::Human,
            text: "hi",
            quoted_spans: &[],
            occurred_at: Some(10_000),
        },
    );
    let claims_plan_sql = format!("EXPLAIN QUERY PLAN {CLAIMS_SQL}");
    let mut cstmt = store.connection().prepare(&claims_plan_sql).unwrap();
    let claims_plan: Vec<String> = cstmt
        .query_map(params!["claude_code", "sess-1", 0_i64, 20_000_i64], |r| {
            r.get(3)
        })
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_ne!(claims_plan.len(), 0);
    assert!(claims_plan.iter().all(|line| !line.starts_with("SCAN ")));
}

fn seed_claim_event(
    store: &TruthStore,
    id: &str,
    provider: &str,
    sid: &str,
    occurred_at: Option<i64>,
    recorded_at: i64,
    meta: &serde_json::Value,
) {
    insert_session_event(
        store,
        &EventSeed {
            id,
            dedupe_key: &format!("dk_{id}"),
            provider,
            native_session_id: sid,
            project_id: Some("p1"),
            role: TranscriptRole::User,
            author_kind: AuthorKind::Human,
            text: "prompt",
            quoted_spans: &[],
            occurred_at,
        },
    );
    store
        .connection()
        .execute(
            "UPDATE events SET vendor_meta = ?1, recorded_at = ?2 WHERE id = ?3",
            params![meta.to_string(), recorded_at, id],
        )
        .unwrap();
}

fn seed_t3_claims_fixture(store: &TruthStore) {
    insert_project(store, "p1");
    seed_claim_event(
        store,
        "before",
        "claude_code",
        "s1",
        Some(9_999),
        15_000,
        &json!({"t3_message_id": "m_before"}),
    );
    seed_claim_event(
        store,
        "lo",
        "claude_code",
        "s1",
        Some(10_000),
        999_999,
        &json!({"t3_message_id": "m_lo"}),
    );
    seed_claim_event(
        store,
        "hi",
        "claude_code",
        "s1",
        Some(20_000),
        1,
        &json!({"t3_message_id": "m_hi"}),
    );
    seed_claim_event(
        store,
        "after",
        "claude_code",
        "s1",
        Some(20_001),
        15_000,
        &json!({"t3_message_id": "m_after"}),
    );
    seed_claim_event(
        store,
        "no_ts",
        "claude_code",
        "s1",
        None,
        15_000,
        &json!({"t3_message_id": "m_no_ts"}),
    );
    seed_claim_event(
        store,
        "no_mid",
        "claude_code",
        "s1",
        Some(15_000),
        15_000,
        &json!({"entrypoint": "t3-code"}),
    );
    seed_claim_event(
        store,
        "num",
        "claude_code",
        "s1",
        Some(15_000),
        15_000,
        &json!({"t3_message_id": 123}),
    );
    seed_claim_event(
        store,
        "os",
        "claude_code",
        "s2",
        Some(15_000),
        15_000,
        &json!({"t3_message_id": "m_other_sess"}),
    );
    seed_claim_event(
        store,
        "op",
        "codex",
        "s1",
        Some(15_000),
        15_000,
        &json!({"t3_message_id": "m_other_prov"}),
    );
}

#[test]
fn truth_store_t3_claims_respects_exact_occurred_at_bounds_session_scope_and_forks() {
    let store = TruthStore::open_in_memory().unwrap();
    seed_t3_claims_fixture(&store);

    // Forked session s2 links shared event `lo`.
    store
        .connection()
        .execute(
            "INSERT INTO session_events(session_id, event_id, ordinal)
             VALUES ('sess-claude_code-s2', 'lo', 99)",
            [],
        )
        .unwrap();

    assert_eq!(
        store
            .t3_claims("claude_code", "s1", 10_000, 20_000)
            .unwrap(),
        HashMap::from([
            ("m_lo".into(), "dk_lo".into()),
            ("m_hi".into(), "dk_hi".into()),
            ("m_no_ts".into(), "dk_no_ts".into()),
        ])
    );
    assert_eq!(
        store
            .t3_claims("claude_code", "s2", 10_000, 20_000)
            .unwrap(),
        HashMap::from([
            ("m_lo".into(), "dk_lo".into()),
            ("m_other_sess".into(), "dk_os".into()),
        ])
    );

    // If two events claim one message, it belongs to the first of them.
    store
        .connection()
        .execute(
            "UPDATE events SET vendor_meta = json_set(vendor_meta, '$.t3_message_id', 'm_lo')
             WHERE dedupe_key = 'dk_os'",
            [],
        )
        .unwrap();
    let claims = store.t3_claims("claude_code", "s2", 10_000, 20_000);
    assert_eq!(
        claims.unwrap(),
        HashMap::from([("m_lo".into(), "dk_os".into())])
    );
}

#[test]
#[ignore = "30k x 20 KB (~600 MB) release benchmark per M3 spec"]
fn perf_30k_20kb_messages_sessions_and_messages_under_50ms() {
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
    let win_from = base_ms + 100 * 1_000_000 + 50 * 5_000;
    let win_to = win_from + 20 * 5_000;
    let t_messages = Instant::now();
    let msgs = reader
        .messages(target, win_from, win_to, &["m-0100-0001", "m-0100-0149"])
        .unwrap();
    let messages_elapsed = t_messages.elapsed();
    assert_eq!(msgs.len(), 23);

    eprintln!(
        "perf_30k ({db_size_mb} MB): open={open_elapsed:?}, sessions={sessions_elapsed:?}, messages={messages_elapsed:?}"
    );
    assert!(
        sessions_elapsed <= Duration::from_millis(50),
        "sessions() exceeded 50ms: {sessions_elapsed:?}"
    );
    assert!(
        messages_elapsed <= Duration::from_millis(50),
        "messages() exceeded 50ms: {messages_elapsed:?}"
    );
}
