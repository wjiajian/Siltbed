//! Comprehensive §3.8 & §4 M2a project resolution, alias priority/conflict/normalization,
//! segment-aware longest-prefix matching, session backfilling, and merge-chain tests.

use rusqlite::params;
use siltbed_core::ingest::{ProjectAliasKind, derive_session_id};
use siltbed_core::model::ProjectKind;

use super::m2a_ingest::{
    full_snapshot, ingest_by_session, make_cursor, make_event, make_session, unwrap_resolved,
};
use super::total_changes;
use crate::{
    EnsureProjectOutcome, IngestBatch, MAX_MERGE_CHAIN_DEPTH, ProjectIdentity, StoreError,
    TruthStore,
};

#[test]
#[allow(clippy::too_many_lines)]
fn m2a_projects_alias_priority_conflicts_never_auto_merge_and_idempotency() {
    let mut store = TruthStore::open_in_memory().unwrap();

    let a = unwrap_resolved(
        store
            .ensure_project(
                &ProjectIdentity {
                    name: Some("Repo A".into()),
                    git_remote: Some("git@GitHub.com:Acme/Alpha.git".into()),
                    ..ProjectIdentity::default()
                },
                1_000,
            )
            .unwrap(),
    );
    assert!(a.created);
    assert_eq!(a.kind, ProjectKind::Repo);

    let b = unwrap_resolved(
        store
            .ensure_project(
                &ProjectIdentity {
                    name: Some("Dir B".into()),
                    cwd: Some("/work/shared/".into()),
                    ..ProjectIdentity::default()
                },
                1_100,
            )
            .unwrap(),
    );
    assert!(b.created);
    assert_eq!(b.kind, ProjectKind::Dir);
    assert_ne!(a.project_id, b.project_id);

    let res = unwrap_resolved(
        store
            .ensure_project(
                &ProjectIdentity {
                    name: None,
                    git_remote: Some("https://alice:secret@github.com/Acme/Alpha/".into()),
                    git_common_dir: Some("/work/alpha/.git/".into()),
                    t3_workspace: None,
                    cwd: Some("/work/shared".into()),
                },
                1_200,
            )
            .unwrap(),
    );
    assert!(!res.created);
    assert_eq!(res.project_id, a.project_id);
    assert_eq!(
        res.added_aliases,
        vec![
            (ProjectAliasKind::GitCommonDir, "/work/alpha/.git".into()),
            (ProjectAliasKind::Cwd, "/work/alpha".into()),
        ]
    );
    assert_eq!(res.conflicting_aliases.len(), 1);
    assert_eq!(res.conflicting_aliases[0].kind, ProjectAliasKind::Cwd);
    assert_eq!(res.conflicting_aliases[0].existing_project_id, b.project_id);

    let cwd_owner: String = store
        .connection()
        .query_row(
            "SELECT project_id FROM project_aliases WHERE kind = 'cwd' AND value = '/work/shared'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(cwd_owner, b.project_id.as_str());
    let b_merged: Option<String> = store
        .connection()
        .query_row(
            "SELECT merged_into FROM projects WHERE id = ?1",
            [b.project_id.as_str()],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(b_merged, None);

    let before = (full_snapshot(&store), total_changes(&store));
    let idemp = unwrap_resolved(
        store
            .ensure_project(
                &ProjectIdentity {
                    git_remote: Some("ssh://git@github.com:22/Acme/Alpha.git".into()),
                    git_common_dir: Some("/work/alpha/.git".into()),
                    ..ProjectIdentity::default()
                },
                1_300,
            )
            .unwrap(),
    );
    assert_eq!(idemp.project_id, a.project_id);
    assert_eq!(idemp.added_aliases, Vec::new());
    assert_eq!((full_snapshot(&store), total_changes(&store)), before);

    let before_bad = (full_snapshot(&store), total_changes(&store));
    let bad = store
        .ensure_project(
            &ProjectIdentity {
                cwd: Some("/tmp/ghp_1234567890abcdefghijklmnopqrstuvwxyz".into()),
                ..ProjectIdentity::default()
            },
            1_400,
        )
        .unwrap();
    assert_eq!(bad, EnsureProjectOutcome::InvalidIdentity);
    assert_eq!((full_snapshot(&store), total_changes(&store)), before_bad);
}

fn session_project(store: &TruthStore, nsid: &str) -> Option<String> {
    store
        .connection()
        .query_row(
            "SELECT project_id FROM sessions WHERE id = ?1",
            [derive_session_id("claude_code", nsid).as_str()],
            |r| r.get(0),
        )
        .unwrap()
}

#[test]
fn m2a_projects_longest_segment_prefix_matching_and_backfill_only_unassigned_sessions() {
    let mut store = TruthStore::open_in_memory().unwrap();
    let p_other = unwrap_resolved(
        store
            .ensure_project(
                &ProjectIdentity {
                    name: Some("Other".into()),
                    cwd: Some("/other".into()),
                    ..ProjectIdentity::default()
                },
                1_000,
            )
            .unwrap(),
    )
    .project_id;

    let mut s_match = make_session("s-match");
    s_match.cwd = Some("/a/b/sub/".into());
    let mut s_nonmatch = make_session("s-nonmatch");
    s_nonmatch.cwd = Some("/a/bc".into());
    let mut s_already = make_session("s-already");
    s_already.cwd = Some("/a/b/pinned".into());
    s_already.project_id = Some(p_other.clone());

    let batch = IngestBatch {
        provider: "claude_code".into(),
        locator: "/logs/bf.jsonl".into(),
        expected_cursor: None,
        next_cursor: make_cursor(1),
        fingerprint: None,
        parser_version: 1,
        author_rule_version: 1,
        file: None,
        reread: false,
        sessions: vec![s_match, s_nonmatch, s_already],
        events: vec![
            make_event("claude_code", "s-match", "dk-m1", 0, "event 1"),
            make_event("claude_code", "s-match", "dk-m2", 1, "event 2"),
            make_event("claude_code", "s-nonmatch", "dk-nm", 0, "event nm"),
            make_event("claude_code", "s-already", "dk-al", 0, "event al"),
        ],
        issues: Vec::new(),
    };
    ingest_by_session(&mut store, &batch, 2_000);

    let cl_before: i64 = store
        .connection()
        .query_row("SELECT COALESCE(MAX(seq), 0) FROM change_log", [], |r| {
            r.get(0)
        })
        .unwrap();
    let p_ab = unwrap_resolved(
        store
            .ensure_project(
                &ProjectIdentity {
                    git_remote: Some("https://github.com/acme/ab".into()),
                    cwd: Some("/a/b/".into()),
                    ..ProjectIdentity::default()
                },
                3_000,
            )
            .unwrap(),
    );
    assert_eq!(p_ab.backfilled_sessions, 1);
    let mut expected_eids = vec![
        super::event_id(&store, "dk-m1"),
        super::event_id(&store, "dk-m2"),
    ];
    expected_eids.sort();
    assert_eq!(p_ab.backfilled_event_ids, expected_eids);
    assert!(p_ab.commit_seq.unwrap() > cl_before);

    assert_eq!(
        session_project(&store, "s-match").as_deref(),
        Some(p_ab.project_id.as_str())
    );
    assert_eq!(session_project(&store, "s-nonmatch"), None);
    assert_eq!(
        session_project(&store, "s-already").as_deref(),
        Some(p_other.as_str())
    );

    let p_abc = unwrap_resolved(
        store
            .ensure_project(
                &ProjectIdentity {
                    git_remote: Some("https://github.com/acme/abc".into()),
                    t3_workspace: Some("/a/b/c".into()),
                    ..ProjectIdentity::default()
                },
                4_000,
            )
            .unwrap(),
    )
    .project_id;
    assert_eq!(
        store.resolve_project_by_path("/a/b/c/d").unwrap(),
        Some(p_abc)
    );
    assert_eq!(
        store.resolve_project_by_path("/a/b/other").unwrap(),
        Some(p_ab.project_id)
    );
    assert_eq!(store.resolve_project_by_path("/a/bc").unwrap(), None);
}

#[test]
fn m2a_projects_merge_chain_depth_limit_and_cycle_detection() {
    let mut store = TruthStore::open_in_memory().unwrap();

    // Build a legal chain of exactly MAX_MERGE_CHAIN_DEPTH (16) hops: p0 -> p1 -> ... -> p16.
    for i in (0..=MAX_MERGE_CHAIN_DEPTH).rev() {
        let id = format!("p-{i}");
        let merged_into = if i < MAX_MERGE_CHAIN_DEPTH {
            Some(format!("p-{}", i + 1))
        } else {
            None
        };
        store
            .connection()
            .execute(
                "INSERT INTO projects(id, name, kind, no_egress, allow_l1_sync, merged_into, created_at)
                 VALUES (?1, ?1, 'dir', 0, 0, ?2, 1000)",
                params![id, merged_into],
            )
            .unwrap();
    }
    store
        .connection()
        .execute(
            "INSERT INTO project_aliases(kind, value, project_id) VALUES ('cwd', '/chain/start', 'p-0')",
            [],
        )
        .unwrap();

    // Depth 16 resolves to p-16.
    let resolved = unwrap_resolved(
        store
            .ensure_project(
                &ProjectIdentity {
                    cwd: Some("/chain/start".into()),
                    ..ProjectIdentity::default()
                },
                2_000,
            )
            .unwrap(),
    );
    assert_eq!(
        resolved.project_id.as_str(),
        format!("p-{MAX_MERGE_CHAIN_DEPTH}")
    );

    // Extending chain to 17 hops exceeds MAX_MERGE_CHAIN_DEPTH -> CorruptData.
    store
        .connection()
        .execute(
            "INSERT INTO projects(id, name, kind, no_egress, allow_l1_sync, merged_into, created_at)
             VALUES ('p-tail', 'p-tail', 'dir', 0, 0, NULL, 1000)",
            [],
        )
        .unwrap();
    store
        .connection()
        .execute(
            "UPDATE projects SET merged_into = 'p-tail' WHERE id = ?1",
            [format!("p-{MAX_MERGE_CHAIN_DEPTH}")],
        )
        .unwrap();
    assert!(matches!(
        store.ensure_project(
            &ProjectIdentity {
                cwd: Some("/chain/start".into()),
                ..ProjectIdentity::default()
            },
            2_100,
        ),
        Err(StoreError::CorruptData {
            context: "projects.merged_into_depth"
        })
    ));

    // Explicit 2-node cycle -> CorruptData.
    store
        .connection()
        .execute_batch(
            "INSERT INTO projects(id, name, kind, no_egress, allow_l1_sync, merged_into, created_at)
             VALUES ('cyc-a', 'a', 'repo', 0, 0, NULL, 1000),
                    ('cyc-b', 'b', 'repo', 0, 0, 'cyc-a', 1000);
             UPDATE projects SET merged_into = 'cyc-b' WHERE id = 'cyc-a';
             INSERT INTO project_aliases(kind, value, project_id) VALUES ('cwd', '/cycle', 'cyc-a');",
        )
        .unwrap();
    assert!(matches!(
        store.resolve_project_by_path("/cycle/sub"),
        Err(StoreError::CorruptData {
            context: "projects.merged_into_cycle"
        })
    ));
}

#[test]
#[allow(clippy::too_many_lines)]
fn m2a_projects_trailing_space_remote_and_path_aliases_stay_isolated() {
    use crate::{PurgeOutcome, PurgeTarget};

    let mut store = TruthStore::open_in_memory().unwrap();

    // 1. Whitespace-padded remotes alone are rejected with zero writes.
    let before = (full_snapshot(&store), total_changes(&store));
    for bad_remote in [
        "file:///repos/garden ",
        " file:///repos/garden",
        "file:///repos/garden\t",
        "file:///repos/garden\n",
        "file:///repos/garden\u{3000}",
        "file:///repos/garden\u{00A0}",
        "https://github.com/acme/garden ",
    ] {
        assert_eq!(
            store
                .ensure_project(
                    &ProjectIdentity {
                        git_remote: Some(bad_remote.into()),
                        ..ProjectIdentity::default()
                    },
                    1_000,
                )
                .unwrap(),
            EnsureProjectOutcome::InvalidIdentity,
            "remote={bad_remote:?}"
        );
    }
    assert_eq!((full_snapshot(&store), total_changes(&store)), before);

    // 2. `garden` vs `garden ` with separate cwds become independent projects; purging one
    //    never deletes sessions or events of the other.
    let mut project_ids = Vec::new();
    for (i, repo) in ["garden", "garden "].into_iter().enumerate() {
        let resolved = unwrap_resolved(
            store
                .ensure_project(
                    &ProjectIdentity {
                        git_remote: Some(format!("file:///repos/{repo}")),
                        cwd: Some(format!("/work/{i}")),
                        ..ProjectIdentity::default()
                    },
                    1_100 + i64::try_from(i).unwrap(),
                )
                .unwrap(),
        );
        let sid = format!("s-remote-{i}");
        let mut sess = make_session(&sid);
        sess.project_id = Some(resolved.project_id.clone());
        let batch = IngestBatch {
            provider: "claude_code".into(),
            locator: format!("/logs/remote-{i}.jsonl"),
            expected_cursor: None,
            next_cursor: make_cursor(1),
            fingerprint: None,
            parser_version: 1,
            author_rule_version: 1,
            file: None,
            reread: false,
            sessions: vec![sess],
            events: vec![make_event(
                "claude_code",
                &sid,
                &format!("dk-remote-{i}"),
                0,
                &format!("history {i}"),
            )],
            issues: Vec::new(),
        };
        ingest_by_session(&mut store, &batch, 1_900);
        project_ids.push(resolved.project_id);
    }
    assert_ne!(project_ids[0], project_ids[1]);
    let PurgeOutcome::Purged(report) = store
        .purge(&PurgeTarget::Project(project_ids[0].clone()), 2_000)
        .unwrap()
    else {
        panic!("expected purge");
    };
    assert_eq!((report.sessions_deleted, report.events_deleted), (1, 1));
    assert_eq!(
        session_project(&store, "s-remote-1").as_deref(),
        Some(project_ids[1].as_str())
    );

    // 3. Path aliases (`cwd`, `t3_workspace`, `git_common_dir`) differing only by a trailing
    //    space stay separate projects and never merge.
    for (label, id_a, id_b) in [
        (
            "cwd",
            ProjectIdentity {
                cwd: Some("/paths/garden".into()),
                ..ProjectIdentity::default()
            },
            ProjectIdentity {
                cwd: Some("/paths/garden ".into()),
                ..ProjectIdentity::default()
            },
        ),
        (
            "t3_workspace",
            ProjectIdentity {
                t3_workspace: Some("/ws/garden".into()),
                ..ProjectIdentity::default()
            },
            ProjectIdentity {
                t3_workspace: Some("/ws/garden ".into()),
                ..ProjectIdentity::default()
            },
        ),
        (
            "git_common_dir",
            ProjectIdentity {
                git_common_dir: Some("/bare/garden".into()),
                ..ProjectIdentity::default()
            },
            ProjectIdentity {
                git_common_dir: Some("/bare/garden ".into()),
                ..ProjectIdentity::default()
            },
        ),
    ] {
        let pa = unwrap_resolved(store.ensure_project(&id_a, 3_000).unwrap()).project_id;
        let pb = unwrap_resolved(store.ensure_project(&id_b, 3_001).unwrap()).project_id;
        assert_ne!(pa, pb, "{label} trailing space merged distinct paths");
    }
    assert_ne!(
        store.resolve_project_by_path("/paths/garden").unwrap(),
        store.resolve_project_by_path("/paths/garden ").unwrap()
    );
}
