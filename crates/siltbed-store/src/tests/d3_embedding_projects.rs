//! Store tests for `list_embedding_projects` (`docs/PHASE_3_PLAN.md` §17.3, §17.6).

use std::time::{Duration, Instant};

use rusqlite::{Connection, params};
use siltbed_core::api::human::{EmbeddingProjectBlockReason, HumanEmbeddingConsentSetRequest};
use siltbed_core::ids::ProjectId;

use crate::{TruthStore, list_embedding_projects, validate_consent_projects};

fn insert_project(
    conn: &Connection,
    id: &str,
    name: &str,
    kind: &str,
    no_egress: i64,
    merged_into: Option<&str>,
) {
    conn.execute(
        "INSERT INTO projects(id, name, kind, no_egress, allow_l1_sync, merged_into, created_at)
         VALUES (?1, ?2, ?3, ?4, 0, ?5, 1700000000000)",
        params![id, name, kind, no_egress, merged_into],
    )
    .unwrap();
}

fn insert_memory(
    conn: &Connection,
    id: &str,
    project_id: &str,
    archived_at: Option<i64>,
    superseded_by: Option<&str>,
) {
    let vid = format!("v_{id}");
    let hash = [0u8; 32];
    conn.execute_batch("BEGIN IMMEDIATE;").unwrap();
    conn.execute(
        "INSERT INTO memories(id, scope, project_id, lifecycle, head_version_id, head_state,
                              effective_version_id, effective_basis, superseded_by, archived_at,
                              created_at)
         VALUES (?1, 'project', ?2, 'durable', ?3, 'active', ?3, 'human_approved', ?4, ?5,
                 1700000000000)",
        params![id, project_id, vid, superseded_by, archived_at],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO memory_versions(id, memory_id, category, stance, title, body, reason,
                                     content_hash, dedupe_hash, origin_project_id, author_kind,
                                     device_id, confidence, redactor_version, recorded_at)
         VALUES (?1, ?2, 'fact', 'affirmed', 'title', 'body', 'reason', ?3, ?3, ?4, 'human',
                 'dev1', 1.0, 1, 1700000000000)",
        params![vid, id, hash.as_slice(), project_id],
    )
    .unwrap();
    conn.execute_batch("COMMIT;").unwrap();
}

fn insert_session(conn: &Connection, id: &str, native_id: &str, project_id: &str) {
    conn.execute(
        "INSERT INTO sessions(id, provider, native_session_id, project_id, started_at, last_event_at)
         VALUES (?1, 'claude_code', ?2, ?3, 1700000000000, 1700000000000)",
        params![id, native_id, project_id],
    )
    .unwrap();
}

fn insert_event(conn: &Connection, id: &str) {
    let hash = [0u8; 32];
    conn.execute(
        "INSERT INTO events(id, provider, dedupe_key, role, author_kind, author_basis, origin_kind,
                            text, vendor_meta, content_hash, occurred_at, recorded_at)
         VALUES (?1, 'claude_code', ?1, 'user', 'human', 'direct', 'direct',
                 'synthetic message text', '{}', ?2, 1700000000000, 1700000000000)",
        params![id, hash.as_slice()],
    )
    .unwrap();
}

fn link_session_event(conn: &Connection, session_id: &str, event_id: &str, ordinal: i64) {
    conn.execute(
        "INSERT INTO session_events(session_id, event_id, ordinal, inherited, parser_version,
                                    author_rule_version, redactor_version)
         VALUES (?1, ?2, ?3, 0, 1, 1, 1)",
        params![session_id, event_id, ordinal],
    )
    .unwrap();
}

#[test]
#[allow(clippy::too_many_lines)]
fn embedding_projects_merges_dedupes_excludes_blocked_and_matches_consent_validation() {
    let tmp = tempfile::Builder::new()
        .prefix("sbd3ep")
        .tempdir_in("/tmp")
        .unwrap();
    let mut store = TruthStore::open(&tmp.path().join("store.db")).unwrap();

    {
        let conn = store.connection();
        insert_project(conn, "p_alpha", "Alpha", "repo", 0, None);
        insert_project(
            conn,
            "p_alpha_ok",
            "Alpha Legacy",
            "dir",
            0,
            Some("p_alpha"),
        );
        insert_project(
            conn,
            "p_alpha_blocked",
            "Alpha Secret",
            "repo",
            1,
            Some("p_alpha"),
        );
        insert_project(conn, "p_private", "Beta Private", "repo", 1, None);
        insert_project(conn, "p_unsorted", "Unsorted", "unsorted", 1, None);

        // Active vs archived/superseded/blocked memories.
        insert_memory(conn, "m1", "p_alpha", None, None);
        insert_memory(conn, "m2", "p_alpha", Some(1_700_000_000_001), None);
        insert_memory(conn, "m3", "p_alpha", None, Some("m1"));
        insert_memory(conn, "m4", "p_alpha_ok", None, None);
        insert_memory(conn, "m5", "p_alpha_blocked", None, None);
        insert_memory(conn, "m6", "p_private", None, None);

        // Events across duplicate sessions and merged projects.
        insert_session(conn, "s_a1", "nat_a1", "p_alpha");
        insert_session(conn, "s_a2", "nat_a2", "p_alpha");
        insert_session(conn, "s_ok", "nat_ok", "p_alpha_ok");
        insert_session(conn, "s_blk", "nat_blk", "p_alpha_blocked");
        insert_session(conn, "s_priv", "nat_priv", "p_private");

        for eid in [
            "e_shared_same",
            "e_shared_merged",
            "e_merged_only",
            "e_blocked_merged",
            "e_private",
        ] {
            insert_event(conn, eid);
        }
        link_session_event(conn, "s_a1", "e_shared_same", 1);
        link_session_event(conn, "s_a2", "e_shared_same", 1);
        link_session_event(conn, "s_a1", "e_shared_merged", 2);
        link_session_event(conn, "s_ok", "e_shared_merged", 1);
        link_session_event(conn, "s_ok", "e_merged_only", 2);
        link_session_event(conn, "s_blk", "e_blocked_merged", 1);
        link_session_event(conn, "s_priv", "e_private", 1);
    }

    let resp = list_embedding_projects(&store).unwrap();
    assert_eq!(resp.projects.len(), 3);

    let alpha = &resp.projects[0];
    assert_eq!(alpha.project_id.as_str(), "p_alpha");
    assert_eq!(alpha.name, "Alpha");
    assert_eq!(alpha.blocked, None);
    assert_eq!(alpha.merged.len(), 1);
    assert_eq!(alpha.merged[0].project_id.as_str(), "p_alpha_ok");
    assert_eq!(alpha.memories, 2);
    assert_eq!(alpha.events, 3);

    let private = &resp.projects[1];
    assert_eq!(private.project_id.as_str(), "p_private");
    assert_eq!(private.blocked, Some(EmbeddingProjectBlockReason::NoEgress));
    assert_eq!(private.memories, 1);
    assert_eq!(private.events, 1);

    let unsorted = &resp.projects[2];
    assert_eq!(unsorted.project_id.as_str(), "p_unsorted");
    assert_eq!(
        unsorted.blocked,
        Some(EmbeddingProjectBlockReason::Unsorted)
    );
    assert_eq!(unsorted.memories, 0);
    assert_eq!(unsorted.events, 0);

    // `alpha.project_id` + `alpha.merged` MUST pass `validate_consent_projects` & `set_embedding_consent`.
    let mut ids = vec![alpha.project_id.clone()];
    ids.extend(alpha.merged.iter().map(|m| m.project_id.clone()));
    assert_eq!(validate_consent_projects(&store, &ids).unwrap().len(), 2);

    let consent = store
        .set_embedding_consent(
            &HumanEmbeddingConsentSetRequest {
                spec_id: "b".repeat(64),
                endpoint: "https://api.example.com/v1".into(),
                model: "embed-1".into(),
                project_ids: ids,
                include_events: true,
                expected_revision: None,
            },
            1_700_000_000_100,
        )
        .unwrap();
    assert_eq!(consent.allowed_projects.len(), 2);

    // Blocked projects MUST be rejected by `validate_consent_projects`.
    assert!(validate_consent_projects(&store, &[ProjectId::from_raw("p_private")]).is_err());
    assert!(validate_consent_projects(&store, &[ProjectId::from_raw("p_unsorted")]).is_err());
    assert!(
        validate_consent_projects(
            &store,
            &[
                ProjectId::from_raw("p_alpha"),
                ProjectId::from_raw("p_alpha_blocked"),
            ],
        )
        .is_err()
    );
}

#[test]
fn embedding_projects_excludes_merged_children_of_blocked_canonical_target() {
    let tmp = tempfile::Builder::new()
        .prefix("sbd3blk")
        .tempdir_in("/tmp")
        .unwrap();
    let store = TruthStore::open(&tmp.path().join("store.db")).unwrap();

    {
        let conn = store.connection();
        // Blocked canonical target (`no_egress = 1`) + eligible child merged into it.
        insert_project(conn, "p_blk", "Blocked Target", "repo", 1, None);
        insert_project(conn, "p_child", "Normal Child", "dir", 0, Some("p_blk"));
        // Also an `unsorted` canonical target + eligible child merged into it.
        insert_project(conn, "p_uns", "Unsorted Target", "unsorted", 1, None);
        insert_project(
            conn,
            "p_uns_child",
            "Unsorted Child",
            "dir",
            0,
            Some("p_uns"),
        );

        insert_memory(conn, "m_blk", "p_blk", None, None);
        insert_memory(conn, "m_child", "p_child", None, None);
        insert_memory(conn, "m_uns_child", "p_uns_child", None, None);

        insert_session(conn, "s_blk", "n_blk", "p_blk");
        insert_session(conn, "s_child", "n_child", "p_child");
        insert_session(conn, "s_uns_child", "n_uns_child", "p_uns_child");
        insert_event(conn, "e_blk");
        insert_event(conn, "e_child");
        insert_event(conn, "e_uns_child");
        link_session_event(conn, "s_blk", "e_blk", 1);
        link_session_event(conn, "s_child", "e_child", 1);
        link_session_event(conn, "s_uns_child", "e_uns_child", 1);
    }

    let resp = list_embedding_projects(&store).unwrap();
    let blk = resp
        .projects
        .iter()
        .find(|p| p.project_id.as_str() == "p_blk")
        .unwrap();
    assert_eq!(blk.blocked, Some(EmbeddingProjectBlockReason::NoEgress));
    assert!(
        blk.merged.is_empty(),
        "blocked canonical project must not list merged children: {:?}",
        blk.merged
    );
    assert_eq!(blk.memories, 1, "only canonical target's own memory counts");
    assert_eq!(blk.events, 1, "only canonical target's own event counts");

    let uns = resp
        .projects
        .iter()
        .find(|p| p.project_id.as_str() == "p_uns")
        .unwrap();
    assert_eq!(uns.blocked, Some(EmbeddingProjectBlockReason::Unsorted));
    assert!(
        uns.merged.is_empty(),
        "unsorted canonical project must not list merged children: {:?}",
        uns.merged
    );
    assert_eq!(uns.memories, 0);
    assert_eq!(uns.events, 0);
}

#[test]
fn embedding_projects_runs_within_200ms_on_7000_events() {
    let tmp = tempfile::Builder::new()
        .prefix("sbd3perf")
        .tempdir_in("/tmp")
        .unwrap();
    let store = TruthStore::open(&tmp.path().join("store.db")).unwrap();

    {
        let conn = store.connection();
        conn.execute_batch("BEGIN IMMEDIATE;").unwrap();
        for i in 0..15 {
            insert_project(
                conn,
                &format!("p_{i:02}"),
                &format!("Project {i:02}"),
                "repo",
                0,
                None,
            );
        }
        for i in 0..5 {
            insert_project(
                conn,
                &format!("pm_{i:02}"),
                &format!("Merged {i:02}"),
                "dir",
                0,
                Some(&format!("p_{i:02}")),
            );
        }
        for s in 0..70 {
            let pid = if s < 50 {
                format!("p_{:02}", s % 15)
            } else {
                format!("pm_{:02}", s % 5)
            };
            insert_session(conn, &format!("s_{s:03}"), &format!("n_{s:03}"), &pid);
        }
        for e in 0..7_000 {
            let eid = format!("e_{e:05}");
            insert_event(conn, &eid);
            let sid = format!("s_{:03}", e % 70);
            link_session_event(conn, &sid, &eid, i64::from(e));
        }
        conn.execute_batch("COMMIT;").unwrap();
    }

    // Best of five: a single sample also measures whatever else the machine is running.
    let mut elapsed = Duration::MAX;
    let mut resp = list_embedding_projects(&store).unwrap();
    for _ in 0..5 {
        let started = Instant::now();
        resp = list_embedding_projects(&store).unwrap();
        elapsed = elapsed.min(started.elapsed());
    }
    eprintln!("embedding_projects on 7,000 events: {elapsed:?}");

    assert_eq!(resp.projects.len(), 15);
    let total_events: usize = resp.projects.iter().map(|p| p.events).sum();
    assert_eq!(total_events, 7_000);
    assert!(
        elapsed < Duration::from_millis(200),
        "embedding_projects on 7,000 events took {elapsed:?} (limit 200 ms)"
    );
}
