//! `EXPLAIN QUERY PLAN` assertions for all critical M2a queries (§4 M2a):
//! guarantees zero full-table scans on `events`, `session_events`, and `sessions`
//! (and indexed access on `project_aliases`, `projects`, `memory_versions`, `memory_evidence`, `ingest_issues`).

use rusqlite::params;
use rusqlite::types::Value;
use siltbed_core::model::AuthorKind;

use super::m2a_ingest::unwrap_resolved;
use super::{base_project_req, insert_event, insert_project, unwrap_written};
use crate::projects::UNASSIGNED_SESSIONS_BY_CWD_SQL;
use crate::verify::{
    CANDIDATE_EVENTS_BY_PROJECT_SQL, CANDIDATE_EVENTS_WITH_SESSION_SQL,
    RETRY_EVIDENCE_IN_WINDOW_SQL, SWEEP_PENDING_SQL,
};
use crate::{ProjectIdentity, TruthStore};

fn explain_plan(store: &TruthStore, sql: &str, bind_values: &[Value]) -> Vec<String> {
    let conn = store.connection();
    let plan_sql = format!("EXPLAIN QUERY PLAN {sql}");
    let mut stmt = conn.prepare(&plan_sql).unwrap();
    let refs: Vec<&dyn rusqlite::ToSql> = bind_values
        .iter()
        .map(|v| v as &dyn rusqlite::ToSql)
        .collect();
    stmt.query_map(refs.as_slice(), |r| r.get::<_, String>(3))
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

fn assert_indexed_search_plan(name: &str, details: &[String], allow_index_scan: bool) {
    assert!(!details.is_empty(), "{name}: empty EXPLAIN QUERY PLAN");
    for line in details {
        let is_bare_scan = line.starts_with("SCAN ")
            && !line.contains("USING INDEX")
            && !line.contains("USING COVERING INDEX");
        assert!(
            !is_bare_scan,
            "{name}: unexpected full-table scan in EXPLAIN QUERY PLAN:\n  {details:?}"
        );
        if !allow_index_scan {
            assert!(
                !line.starts_with("SCAN "),
                "{name}: expected indexed SEARCH, got index SCAN in EXPLAIN QUERY PLAN:\n  {details:?}"
            );
        }
    }
}

fn seed_m2a_plan_store() -> TruthStore {
    let mut store = TruthStore::open_in_memory().unwrap();
    insert_project(&store, "p1");
    let _ = unwrap_resolved(
        store
            .ensure_project(
                &ProjectIdentity {
                    git_remote: Some("https://github.com/acme/qp".into()),
                    cwd: Some("/work/qp".into()),
                    ..ProjectIdentity::default()
                },
                1_000,
            )
            .unwrap(),
    );

    for i in 0..20 {
        insert_event(
            &store,
            &format!("ev-{i}"),
            &format!("dk-{i}"),
            AuthorKind::Human,
            "Always verify query plans in tests.",
            &[],
        );
        let mut req = base_project_req(
            "p1",
            &format!("M{i}"),
            "Always verify query plans in tests.",
        );
        req.quote = Some("Always verify query plans in tests.".into());
        let _ = unwrap_written(store.remember(&req, 2_000 + i).unwrap());
    }
    store
}

fn verify_queries() -> Vec<(&'static str, &'static str, Vec<Value>)> {
    vec![
        (
            "verify_candidates_with_session",
            CANDIDATE_EVENTS_WITH_SESSION_SQL,
            vec![
                Value::Text("claude_code".into()),
                Value::Integer(0),
                Value::Integer(10_000),
                Value::Text("sess-1".into()),
                Value::Text("p1".into()),
            ],
        ),
        (
            "verify_candidates_by_project",
            CANDIDATE_EVENTS_BY_PROJECT_SQL,
            vec![
                Value::Text("claude_code".into()),
                Value::Integer(0),
                Value::Integer(10_000),
                Value::Text("p1".into()),
            ],
        ),
        (
            "verify_events_bound_evidence",
            "SELECT version_id, ord FROM memory_evidence WHERE event_id = ?1 AND source_state <> 'purged'",
            vec![Value::Text("ev-0".into())],
        ),
        (
            "verify_events_time_window_retry",
            RETRY_EVIDENCE_IN_WINDOW_SQL,
            vec![
                Value::Text("claude_code".into()),
                Value::Integer(0),
                Value::Integer(10_000),
            ],
        ),
        (
            "verify_sweep_pending",
            SWEEP_PENDING_SQL,
            vec![
                Value::Text(String::new()),
                Value::Integer(0),
                Value::Integer(100),
            ],
        ),
    ]
}

fn ingest_and_purge_queries() -> Vec<(&'static str, &'static str, Vec<Value>)> {
    vec![
        (
            "projects_backfill_unassigned",
            UNASSIGNED_SESSIONS_BY_CWD_SQL,
            vec![
                Value::Text("/work/qp/".into()),
                Value::Text("/work/qp0".into()),
            ],
        ),
        (
            "purge_memory_delete",
            "DELETE FROM memories WHERE id = ?1",
            vec![Value::Text("m1".into())],
        ),
        (
            "projects_merge_children",
            "SELECT id FROM projects WHERE merged_into = ?1 AND merged_into IS NOT NULL",
            vec![Value::Text("p1".into())],
        ),
        (
            "projects_aliases_by_project",
            "DELETE FROM project_aliases WHERE project_id = ?1",
            vec![Value::Text("p1".into())],
        ),
        (
            "ingest_prune_expired_issues",
            "SELECT id FROM ingest_issues WHERE expires_at <= ?1 ORDER BY expires_at ASC LIMIT 100",
            vec![Value::Integer(10_000)],
        ),
        (
            "purge_project_sessions",
            "SELECT id FROM sessions WHERE project_id = ?1",
            vec![Value::Text("p1".into())],
        ),
        (
            "purge_project_memories",
            "SELECT id FROM memories WHERE project_id = ?1 AND scope = 'project'",
            vec![Value::Text("p1".into())],
        ),
        (
            "purge_project_global_origins",
            "SELECT DISTINCT m.id
             FROM memory_versions mv
             JOIN memories m ON m.id = mv.memory_id
             WHERE mv.origin_project_id = ?1 AND m.scope = 'global'",
            vec![Value::Text("p1".into())],
        ),
        (
            "purge_event_origin_sessions",
            "SELECT s.id, s.provider, s.native_session_id, s.project_id
             FROM session_events se
             JOIN sessions s ON s.id = se.session_id
             WHERE se.event_id = ?1",
            vec![Value::Text("ev-0".into())],
        ),
        (
            "purge_session_issues",
            "DELETE FROM ingest_issues
             WHERE native_session_id = ?2
               AND source_id IN (SELECT id FROM sources WHERE provider = ?1)",
            vec![
                Value::Text("claude_code".into()),
                Value::Text("sess-1".into()),
            ],
        ),
        (
            "purge_event_delete",
            "DELETE FROM events WHERE id = ?1",
            vec![Value::Text("ev-0".into())],
        ),
        (
            "purge_session_delete",
            "DELETE FROM sessions WHERE id = ?1",
            vec![Value::Text("sess-claude_code-sess-1".into())],
        ),
        (
            "purge_session_children",
            "SELECT id FROM sessions WHERE parent_session_id = ?1 AND parent_session_id IS NOT NULL",
            vec![Value::Text("sess-1".into())],
        ),
        (
            "ingest_event_tombstone_lookup",
            "SELECT 1 FROM tombstones WHERE target = 'event' AND provider = ?1 AND key_hmac = ?2",
            vec![
                Value::Text("claude_code".into()),
                Value::Blob(vec![0u8; 32]),
            ],
        ),
        (
            "session_events_by_session",
            "SELECT event_id, source_id FROM session_events WHERE session_id = ?1",
            vec![Value::Text("sess-claude_code-sess-1".into())],
        ),
    ]
}

#[test]
fn m2a_explain_query_plan_zero_full_table_scans_on_critical_queries() {
    let store = seed_m2a_plan_store();
    for (name, sql, binds) in verify_queries()
        .into_iter()
        .chain(ingest_and_purge_queries())
    {
        // `verify_sweep_pending` intentionally scans ONLY the small partial index `ix_evidence_pending`.
        // Every other query must use indexed SEARCH (never full index SCAN or full table SCAN).
        let allow_index_scan = name == "verify_sweep_pending";
        assert_indexed_search_plan(name, &explain_plan(&store, sql, &binds), allow_index_scan);
    }

    let backfill = explain_plan(
        &store,
        UNASSIGNED_SESSIONS_BY_CWD_SQL,
        &[Value::Text("/a/".into()), Value::Text("/a0".into())],
    );
    assert_eq!(
        backfill,
        ["SEARCH sessions USING INDEX ix_sessions_unassigned_cwd (cwd>? AND cwd<?)"]
    );

    let cnt: i64 = store
        .connection()
        .query_row(
            "SELECT count(*) FROM events WHERE provider = ?1",
            params!["claude_code"],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(cnt, 20);
}
