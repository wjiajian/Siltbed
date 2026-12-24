//! `EXPLAIN QUERY PLAN` assertions verifying zero full-table scans on all
//! critical M1 queries (M1-24, §4 M1).

use rusqlite::params;
use siltbed_core::ids::ProjectId;
use siltbed_core::model::AuthorKind;

use super::{approve_head, base_project_req, insert_event, insert_project, unwrap_written};
use crate::TruthStore;
use crate::queries::BOOTSTRAP_SCOPE_SQL;
use crate::types::{ApplyEvidenceVerificationRequest, EvidenceMatchInput};
use siltbed_core::ids::EventId;

fn explain_plan(store: &TruthStore, sql: &str, bind_count: usize) -> Vec<String> {
    let conn = store.connection();
    let plan_sql = format!("EXPLAIN QUERY PLAN {sql}");
    let mut stmt = conn.prepare(&plan_sql).unwrap();

    let dummy: Vec<rusqlite::types::Value> = (0..bind_count)
        .map(|i| match i {
            0 => rusqlite::types::Value::Text("project".into()),
            1 => rusqlite::types::Value::Text("p1".into()),
            _ => rusqlite::types::Value::Integer(5_000),
        })
        .collect();
    let param_refs: Vec<&dyn rusqlite::ToSql> =
        dummy.iter().map(|v| v as &dyn rusqlite::ToSql).collect();

    stmt.query_map(param_refs.as_slice(), |r| r.get::<_, String>(3))
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

fn assert_no_full_table_scan(name: &str, details: &[String]) {
    assert!(!details.is_empty(), "{name}: empty EXPLAIN QUERY PLAN");
    for line in details {
        let is_bare_scan = line.starts_with("SCAN ")
            && !line.contains("USING INDEX")
            && !line.contains("USING COVERING INDEX");
        assert!(
            !is_bare_scan,
            "{name}: unexpected full-table scan in EXPLAIN QUERY PLAN:\n  {details:?}"
        );
    }
}

fn seed_query_plan_store() -> TruthStore {
    let mut store = TruthStore::open_in_memory().unwrap();
    insert_project(&store, "p1");
    insert_project(&store, "p2");

    for i in 0..25 {
        let mut req = base_project_req("p1", &format!("Title {i}"), &format!("Body {i}"));
        req.topic_key = Some(format!("topic/k{i}"));
        req.idempotency_key = Some(format!("idem-{i}"));
        let (mid, vid, _) = unwrap_written(store.remember(&req, 1_000 + i).unwrap());
        if i % 3 == 0 {
            approve_head(&mut store, &mid, &vid, 2_000 + i);
        }
    }

    let q = "Always inspect SQLite query plans for regressions.";
    insert_event(&store, "ev-qp", "dk-qp", AuthorKind::Human, q, &[]);
    let mut vreq = base_project_req("p1", "QP", q);
    vreq.quote = Some(q.into());
    let (_, vvid, _) = unwrap_written(store.remember(&vreq, 3_000).unwrap());
    let _ = store
        .apply_evidence_verification(
            &ApplyEvidenceVerificationRequest {
                version_id: vvid,
                ord: 0,
                outcome: EvidenceMatchInput::Matched {
                    event_id: EventId::from_raw("ev-qp"),
                },
            },
            3_100,
        )
        .unwrap();
    store
}

const CRITICAL_QUERIES: [(&str, &str, usize); 11] = [
    ("bootstrap_scope_query", BOOTSTRAP_SCOPE_SQL, 3),
    (
        "reverse_supersede_lookup",
        "SELECT id FROM memories WHERE superseded_by = ?1 AND superseded_by IS NOT NULL",
        1,
    ),
    (
        "active_topic_lookup",
        "SELECT id FROM memories
         WHERE scope = ?1 AND ifnull(project_id, '') = ?2
           AND topic_key = ?3 AND topic_key IS NOT NULL
           AND archived_at IS NULL AND superseded_by IS NULL",
        3,
    ),
    (
        "idempotency_expired_prune",
        "SELECT provider, native_session_id, project_id, key_hash
         FROM idempotency_keys
         WHERE created_at <= ?1
         ORDER BY created_at ASC
         LIMIT 100",
        1,
    ),
    (
        "dismiss_by_session",
        "SELECT m.id, m.head_version_id
         FROM memory_versions mv
         JOIN memories m ON m.id = mv.memory_id AND m.head_version_id = mv.id
         WHERE mv.provider = ?1 AND mv.native_session_id = ?2 AND m.head_state = 'proposed'",
        2,
    ),
    (
        "pending_reviews_proposed",
        "SELECT id FROM memories
         WHERE head_state = 'proposed' AND archived_at IS NULL AND superseded_by IS NULL",
        0,
    ),
    (
        "pending_reviews_propose_archive",
        "SELECT DISTINCT memory_id FROM memory_reviews WHERE action = 'propose_archive'",
        0,
    ),
    (
        "pending_reviews_stale_evidence",
        "SELECT mv.memory_id
         FROM memory_evidence e
         JOIN memory_versions mv ON mv.id = e.version_id
         WHERE e.source_state IN ('stale', 'ambiguous', 'unmatched')
           AND e.stale_reviewed_at IS NULL",
        0,
    ),
    (
        "pending_reviews_supersedes",
        "SELECT DISTINCT memory_id FROM memory_versions WHERE supersedes_memory_id IS NOT NULL",
        0,
    ),
    (
        "human_revoke_version_lookup",
        "SELECT 1 FROM memory_reviews
         WHERE memory_id = ?1 AND version_id = ?2
           AND action = 'revoke' AND actor = 'human'
         LIMIT 1",
        2,
    ),
    (
        "open_archive_proposal_latest_seq",
        "SELECT action FROM memory_reviews
         WHERE memory_id = ?1
           AND action IN ('propose_archive', 'dismiss_archive', 'archive', 'restore')
         ORDER BY seq DESC
         LIMIT 1",
        1,
    ),
];

#[test]
fn m1_24_explain_query_plan_has_no_full_table_scans() {
    let store = seed_query_plan_store();

    for (name, sql, bind_count) in CRITICAL_QUERIES {
        assert_no_full_table_scan(name, &explain_plan(&store, sql, bind_count));
    }

    let dedupe_plan: Vec<String> = {
        let mut stmt = store
            .connection()
            .prepare(
                "EXPLAIN QUERY PLAN
                 SELECT m.id, mv.id
                 FROM memory_versions mv
                 JOIN memories m ON m.id = mv.memory_id
                 WHERE mv.dedupe_hash = ?1
                   AND m.archived_at IS NULL
                   AND m.superseded_by IS NULL",
            )
            .unwrap();
        stmt.query_map(params![vec![0u8; 32]], |r| r.get::<_, String>(3))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    };
    assert_no_full_table_scan("dedupe_hash_lookup", &dedupe_plan);

    let cands = store
        .query_bootstrap_candidates(
            &crate::BootstrapQuery {
                project_id: Some(ProjectId::from_raw("p1")),
            },
            4_000,
        )
        .unwrap();
    assert_ne!(cands.len(), 0);
}
