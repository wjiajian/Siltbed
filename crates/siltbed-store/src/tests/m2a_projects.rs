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

#[test]
#[allow(clippy::too_many_lines)]
fn b2_projects_cross_path_alias_matching_priority_dir_and_conflicts() {
    let mut store = TruthStore::open_in_memory().unwrap();

    // 1. Existing project with only `t3_workspace` is found by same-path `cwd` + Git info,
    //    reused without creating a new project, upgraded to `repo`, and backfilled with `cwd`.
    let p_t3 = unwrap_resolved(
        store
            .ensure_project(
                &ProjectIdentity {
                    name: Some("Moved A".into()),
                    t3_workspace: Some("/work/moved-a".into()),
                    ..ProjectIdentity::default()
                },
                1_000,
            )
            .unwrap(),
    );
    assert!(p_t3.created);
    assert_eq!(p_t3.kind, ProjectKind::Dir);

    let git_on_moved_a = ProjectIdentity {
        git_remote: Some("https://github.com/acme/moved-a.git".into()),
        git_common_dir: Some("/work/moved-a/.git".into()),
        cwd: Some("/work/moved-a".into()),
        ..ProjectIdentity::default()
    };
    assert_eq!(
        store.find_project(&git_on_moved_a).unwrap(),
        Some(p_t3.project_id.clone())
    );
    let ensured_a = unwrap_resolved(store.ensure_project(&git_on_moved_a, 1_100).unwrap());
    assert!(!ensured_a.created);
    assert_eq!(ensured_a.project_id, p_t3.project_id);
    assert_eq!(ensured_a.kind, ProjectKind::Repo);
    assert_eq!(ensured_a.conflicting_aliases, Vec::new());
    assert!(
        ensured_a
            .added_aliases
            .contains(&(ProjectAliasKind::Cwd, "/work/moved-a".into()))
    );
    let cwd_owner_a: String = store
        .connection()
        .query_row(
            "SELECT project_id FROM project_aliases WHERE kind = 'cwd' AND value = '/work/moved-a'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(cwd_owner_a, p_t3.project_id.as_str());

    // 2. Reverse direction: existing project with only `cwd` is found and reused by same-path
    //    `t3_workspace`, backfilling the `t3_workspace` alias.
    let p_cwd = unwrap_resolved(
        store
            .ensure_project(
                &ProjectIdentity {
                    name: Some("Moved B".into()),
                    cwd: Some("/work/moved-b".into()),
                    ..ProjectIdentity::default()
                },
                1_200,
            )
            .unwrap(),
    );
    let t3_on_moved_b = ProjectIdentity {
        t3_workspace: Some("/work/moved-b".into()),
        ..ProjectIdentity::default()
    };
    assert_eq!(
        store.find_project(&t3_on_moved_b).unwrap(),
        Some(p_cwd.project_id.clone())
    );
    let ensured_b = unwrap_resolved(store.ensure_project(&t3_on_moved_b, 1_300).unwrap());
    assert!(!ensured_b.created);
    assert_eq!(ensured_b.project_id, p_cwd.project_id);
    assert_eq!(
        ensured_b.added_aliases,
        vec![(ProjectAliasKind::T3Workspace, "/work/moved-b".into())]
    );
    assert_eq!(ensured_b.conflicting_aliases, Vec::new());

    // 3. Own-kind exact match always beats borrowed cross-kind match, both on the same path
    //    and across aliases of different priority.
    let p_own_t3 = unwrap_resolved(
        store
            .ensure_project(
                &ProjectIdentity {
                    name: Some("Own T3".into()),
                    t3_workspace: Some("/work/dual".into()),
                    ..ProjectIdentity::default()
                },
                1_400,
            )
            .unwrap(),
    )
    .project_id;
    let p_own_cwd = unwrap_resolved(
        store
            .ensure_project(
                &ProjectIdentity {
                    name: Some("Own Cwd".into()),
                    git_remote: Some("https://github.com/acme/own-cwd".into()),
                    ..ProjectIdentity::default()
                },
                1_401,
            )
            .unwrap(),
    )
    .project_id;
    // Simulate a legacy split where two projects already own different path kinds at `/work/dual`.
    store
        .connection()
        .execute(
            "INSERT INTO project_aliases(kind, value, project_id) VALUES ('cwd', '/work/dual', ?1)",
            [p_own_cwd.as_str()],
        )
        .unwrap();
    assert_eq!(
        store
            .find_project(&ProjectIdentity {
                cwd: Some("/work/dual".into()),
                ..ProjectIdentity::default()
            })
            .unwrap(),
        Some(p_own_cwd.clone())
    );
    assert_eq!(
        store
            .find_project(&ProjectIdentity {
                t3_workspace: Some("/work/dual".into()),
                ..ProjectIdentity::default()
            })
            .unwrap(),
        Some(p_own_t3)
    );

    // Cross-alias priority: higher-priority `t3_workspace` only has a borrowed match (`p_high`),
    // while lower-priority `cwd` has an own-kind exact match (`p_low`). `p_low` must win, and
    // the borrowed mismatch must be reported as a conflict without inserting or merging.
    let p_high = unwrap_resolved(
        store
            .ensure_project(
                &ProjectIdentity {
                    name: Some("High Borrowed".into()),
                    cwd: Some("/work/high-borrowed".into()),
                    ..ProjectIdentity::default()
                },
                1_500,
            )
            .unwrap(),
    )
    .project_id;
    let p_low = unwrap_resolved(
        store
            .ensure_project(
                &ProjectIdentity {
                    name: Some("Low Exact".into()),
                    cwd: Some("/work/low-exact".into()),
                    ..ProjectIdentity::default()
                },
                1_501,
            )
            .unwrap(),
    )
    .project_id;
    let mixed = ProjectIdentity {
        t3_workspace: Some("/work/high-borrowed".into()),
        cwd: Some("/work/low-exact".into()),
        ..ProjectIdentity::default()
    };
    assert_eq!(store.find_project(&mixed).unwrap(), Some(p_low.clone()));
    let mixed_res = unwrap_resolved(store.ensure_project(&mixed, 1_502).unwrap());
    assert!(!mixed_res.created);
    assert_eq!(mixed_res.project_id, p_low);
    assert_eq!(mixed_res.added_aliases, Vec::new());
    assert_eq!(mixed_res.conflicting_aliases.len(), 1);
    assert_eq!(
        mixed_res.conflicting_aliases[0].kind,
        ProjectAliasKind::T3Workspace
    );
    assert_eq!(
        mixed_res.conflicting_aliases[0].value,
        "/work/high-borrowed"
    );
    assert_eq!(mixed_res.conflicting_aliases[0].existing_project_id, p_high);
    let inserted_conflict: i64 = store
        .connection()
        .query_row(
            "SELECT COUNT(*) FROM project_aliases
             WHERE kind = 't3_workspace' AND value = '/work/high-borrowed'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(inserted_conflict, 0);

    // 4. Subdirectories must NOT match a `dir` project via cross-kind path lookup.
    let p_dir = unwrap_resolved(
        store
            .ensure_project(
                &ProjectIdentity {
                    name: Some("Dir Only".into()),
                    t3_workspace: Some("/work/dir-only".into()),
                    ..ProjectIdentity::default()
                },
                1_600,
            )
            .unwrap(),
    )
    .project_id;
    let sub_cwd = ProjectIdentity {
        cwd: Some("/work/dir-only/sub".into()),
        ..ProjectIdentity::default()
    };
    assert_eq!(store.find_project(&sub_cwd).unwrap(), None);
    let sub_created = unwrap_resolved(store.ensure_project(&sub_cwd, 1_601).unwrap());
    assert!(sub_created.created);
    assert_ne!(sub_created.project_id, p_dir);

    // 5. Conflict when chosen project comes from `git_remote` and `cwd` borrows a different
    //    project's `t3_workspace`: list conflict, never insert, never merge.
    let p_git = unwrap_resolved(
        store
            .ensure_project(
                &ProjectIdentity {
                    name: Some("Git Owner".into()),
                    git_remote: Some("https://github.com/acme/conflict-owner".into()),
                    ..ProjectIdentity::default()
                },
                1_700,
            )
            .unwrap(),
    )
    .project_id;
    let p_other_ws = unwrap_resolved(
        store
            .ensure_project(
                &ProjectIdentity {
                    name: Some("Other WS".into()),
                    t3_workspace: Some("/work/conflict-ws".into()),
                    ..ProjectIdentity::default()
                },
                1_701,
            )
            .unwrap(),
    )
    .project_id;
    let conflict_id = ProjectIdentity {
        git_remote: Some("https://github.com/acme/conflict-owner".into()),
        cwd: Some("/work/conflict-ws".into()),
        ..ProjectIdentity::default()
    };
    assert_eq!(
        store.find_project(&conflict_id).unwrap(),
        Some(p_git.clone())
    );
    let conflict_res = unwrap_resolved(store.ensure_project(&conflict_id, 1_702).unwrap());
    assert!(!conflict_res.created);
    assert_eq!(conflict_res.project_id, p_git);
    assert_eq!(conflict_res.added_aliases, Vec::new());
    assert_eq!(conflict_res.conflicting_aliases.len(), 1);
    assert_eq!(
        conflict_res.conflicting_aliases[0].kind,
        ProjectAliasKind::Cwd
    );
    assert_eq!(
        conflict_res.conflicting_aliases[0].value,
        "/work/conflict-ws"
    );
    assert_eq!(
        conflict_res.conflicting_aliases[0].existing_project_id,
        p_other_ws
    );
    let conflict_cwd_rows: i64 = store
        .connection()
        .query_row(
            "SELECT COUNT(*) FROM project_aliases WHERE kind = 'cwd' AND value = '/work/conflict-ws'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(conflict_cwd_rows, 0);
    let merged_count: i64 = store
        .connection()
        .query_row(
            "SELECT COUNT(*) FROM projects WHERE id IN (?1, ?2) AND merged_into IS NOT NULL",
            params![p_git.as_str(), p_other_ws.as_str()],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(merged_count, 0);
}

fn all_project_aliases(store: &TruthStore) -> Vec<(String, String, String)> {
    let mut stmt = store
        .connection()
        .prepare(
            "SELECT project_id, kind, value FROM project_aliases ORDER BY project_id, kind, value",
        )
        .unwrap();
    stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

#[test]
#[allow(clippy::too_many_lines)]
fn b2_projects_different_git_remote_blocks_cross_path_borrow() {
    let mut store = TruthStore::open_in_memory().unwrap();

    // Project A has `alpha.git` and T3 workspace `/work/shared`.
    let a = unwrap_resolved(
        store
            .ensure_project(
                &ProjectIdentity {
                    name: Some("Alpha".into()),
                    git_remote: Some("https://github.com/acme/alpha.git".into()),
                    t3_workspace: Some("/work/shared".into()),
                    ..ProjectIdentity::default()
                },
                1_000,
            )
            .unwrap(),
    );
    assert!(a.created);

    // Identity B has `beta.git` at the same path `/work/shared` via `cwd`.
    // Because A's merge group already owns a different `git_remote`, B must not borrow A.
    let identity_b = ProjectIdentity {
        name: Some("Beta".into()),
        git_remote: Some("https://github.com/acme/beta.git".into()),
        cwd: Some("/work/shared".into()),
        ..ProjectIdentity::default()
    };
    assert_eq!(store.find_project(&identity_b).unwrap(), None);

    let b = unwrap_resolved(store.ensure_project(&identity_b, 1_100).unwrap());
    assert!(b.created);
    assert_ne!(b.project_id, a.project_id);
    assert_eq!(b.kind, ProjectKind::Repo);
    assert_eq!(b.conflicting_aliases, Vec::new());

    // Subsequent lookup and ensure agree on B without mutating aliases.
    assert_eq!(
        store.find_project(&identity_b).unwrap(),
        Some(b.project_id.clone())
    );
    let b_again = unwrap_resolved(store.ensure_project(&identity_b, 1_150).unwrap());
    assert!(!b_again.created);
    assert_eq!(b_again.project_id, b.project_id);
    assert_eq!(b_again.added_aliases, Vec::new());

    let mut expected_aliases = vec![
        (
            a.project_id.as_str().to_string(),
            "git_remote".to_string(),
            "github.com/acme/alpha".to_string(),
        ),
        (
            a.project_id.as_str().to_string(),
            "t3_workspace".to_string(),
            "/work/shared".to_string(),
        ),
        (
            b.project_id.as_str().to_string(),
            "cwd".to_string(),
            "/work/shared".to_string(),
        ),
        (
            b.project_id.as_str().to_string(),
            "git_remote".to_string(),
            "github.com/acme/beta".to_string(),
        ),
    ];
    expected_aliases.sort();
    assert_eq!(all_project_aliases(&store), expected_aliases);

    // Merge group check: `gamma.git` is registered on a child project merged into `merged_target`.
    let merged_child = unwrap_resolved(
        store
            .ensure_project(
                &ProjectIdentity {
                    git_remote: Some("https://github.com/acme/gamma.git".into()),
                    ..ProjectIdentity::default()
                },
                1_200,
            )
            .unwrap(),
    )
    .project_id;
    let merged_target = unwrap_resolved(
        store
            .ensure_project(
                &ProjectIdentity {
                    t3_workspace: Some("/work/merged-shared".into()),
                    ..ProjectIdentity::default()
                },
                1_201,
            )
            .unwrap(),
    )
    .project_id;
    store
        .connection()
        .execute(
            "UPDATE projects SET merged_into = ?1 WHERE id = ?2",
            params![merged_target.as_str(), merged_child.as_str()],
        )
        .unwrap();

    let identity_delta = ProjectIdentity {
        git_remote: Some("https://github.com/acme/delta.git".into()),
        cwd: Some("/work/merged-shared".into()),
        ..ProjectIdentity::default()
    };
    assert_eq!(store.find_project(&identity_delta).unwrap(), None);
    let delta = unwrap_resolved(store.ensure_project(&identity_delta, 1_202).unwrap());
    assert!(delta.created);
    assert_ne!(delta.project_id, merged_target);
    assert_ne!(delta.project_id, merged_child);
    assert_eq!(
        store.find_project(&identity_delta).unwrap(),
        Some(delta.project_id.clone())
    );

    // Target with no `git_remote` (only a different `git_common_dir` from before the folder moved)
    // still allows borrowing when a new remote arrives.
    let moved_local = unwrap_resolved(
        store
            .ensure_project(
                &ProjectIdentity {
                    git_common_dir: Some("/old/location/.git".into()),
                    t3_workspace: Some("/work/moved-local".into()),
                    ..ProjectIdentity::default()
                },
                1_300,
            )
            .unwrap(),
    )
    .project_id;
    let moved_with_remote = ProjectIdentity {
        git_remote: Some("https://github.com/acme/moved-local.git".into()),
        git_common_dir: Some("/work/moved-local/.git".into()),
        cwd: Some("/work/moved-local".into()),
        ..ProjectIdentity::default()
    };
    assert_eq!(
        store.find_project(&moved_with_remote).unwrap(),
        Some(moved_local.clone())
    );
    let moved_ensured = unwrap_resolved(store.ensure_project(&moved_with_remote, 1_301).unwrap());
    assert!(!moved_ensured.created);
    assert_eq!(moved_ensured.project_id, moved_local);
}

#[test]
#[allow(clippy::too_many_lines)]
fn b2_projects_borrowed_match_does_not_register_unmatched_paths_or_backfill() {
    let mut store = TruthStore::open_in_memory().unwrap();

    // Project A owns `cwd = /alpha`; Project B is repo `/beta`.
    let a = unwrap_resolved(
        store
            .ensure_project(
                &ProjectIdentity {
                    name: Some("Alpha".into()),
                    cwd: Some("/alpha".into()),
                    ..ProjectIdentity::default()
                },
                1_000,
            )
            .unwrap(),
    )
    .project_id;
    let b = unwrap_resolved(
        store
            .ensure_project(
                &ProjectIdentity {
                    name: Some("Beta".into()),
                    git_common_dir: Some("/beta/.git".into()),
                    cwd: Some("/beta".into()),
                    ..ProjectIdentity::default()
                },
                1_100,
            )
            .unwrap(),
    )
    .project_id;
    assert_ne!(a, b);

    // Identity borrows A via `t3_workspace = /alpha` while also carrying `cwd = /beta/sub`.
    let mixed = ProjectIdentity {
        t3_workspace: Some("/alpha".into()),
        cwd: Some("/beta/sub".into()),
        ..ProjectIdentity::default()
    };
    assert_eq!(store.find_project(&mixed).unwrap(), Some(a.clone()));
    let ensured = unwrap_resolved(store.ensure_project(&mixed, 1_200).unwrap());
    assert!(!ensured.created);
    assert_eq!(ensured.project_id, a);
    assert_eq!(
        ensured.added_aliases,
        vec![(ProjectAliasKind::T3Workspace, "/alpha".into())]
    );
    assert_eq!(ensured.conflicting_aliases, Vec::new());
    assert_eq!(ensured.backfilled_sessions, 0);

    // `find_project` continues to select A after backfilling `t3_workspace = /alpha`.
    assert_eq!(store.find_project(&mixed).unwrap(), Some(a.clone()));

    // Exact alias table: `/beta/sub` must NOT be registered on A.
    let mut expected_aliases = vec![
        (
            a.as_str().to_string(),
            "cwd".to_string(),
            "/alpha".to_string(),
        ),
        (
            a.as_str().to_string(),
            "t3_workspace".to_string(),
            "/alpha".to_string(),
        ),
        (
            b.as_str().to_string(),
            "cwd".to_string(),
            "/beta".to_string(),
        ),
        (
            b.as_str().to_string(),
            "git_common_dir".to_string(),
            "/beta/.git".to_string(),
        ),
    ];
    expected_aliases.sort();
    assert_eq!(all_project_aliases(&store), expected_aliases);

    // Now `t3_workspace = /alpha` matches under its own kind, and `/beta/sub` still belongs to B.
    let again = unwrap_resolved(store.ensure_project(&mixed, 1_210).unwrap());
    assert_eq!(again.project_id, a);
    assert_eq!(again.added_aliases, Vec::new());
    assert_eq!(
        again.conflicting_aliases,
        vec![crate::AliasConflict {
            kind: ProjectAliasKind::Cwd,
            value: "/beta/sub".into(),
            existing_project_id: b.clone(),
        }]
    );
    assert_eq!(all_project_aliases(&store), expected_aliases);

    // Queries from `/beta/sub` still resolve to repo B, never A.
    let beta_sub_id = ProjectIdentity {
        cwd: Some("/beta/sub".into()),
        ..ProjectIdentity::default()
    };
    assert_eq!(store.find_project(&beta_sub_id).unwrap(), Some(b.clone()));
    let beta_sub_ensured = unwrap_resolved(store.ensure_project(&beta_sub_id, 1_250).unwrap());
    assert!(!beta_sub_ensured.created);
    assert_eq!(beta_sub_ensured.project_id, b);

    // Unassigned sessions under an unmatched path must NOT be backfilled when selecting a project
    // by borrowing another path kind.
    let d = unwrap_resolved(
        store
            .ensure_project(
                &ProjectIdentity {
                    cwd: Some("/delta".into()),
                    ..ProjectIdentity::default()
                },
                1_260,
            )
            .unwrap(),
    )
    .project_id;
    let mut unassigned = make_session("s-untracked-sub");
    unassigned.cwd = Some("/untracked/sub".into());
    unassigned.project_id = None;
    let ev = make_event(
        "claude_code",
        "s-untracked-sub",
        "dk-untracked-sub",
        0,
        "hello untracked",
    );
    store
        .ingest_batch(
            &IngestBatch {
                provider: "claude_code".into(),
                locator: "/l/untracked-sub".into(),
                expected_cursor: None,
                next_cursor: make_cursor(10),
                fingerprint: None,
                parser_version: 1,
                author_rule_version: 1,
                file: None,
                reread: false,
                sessions: vec![unassigned],
                events: vec![ev],
                issues: Vec::new(),
            },
            1_270,
        )
        .unwrap();
    let sid = derive_session_id("claude_code", "s-untracked-sub");
    let before_proj: Option<String> = store
        .connection()
        .query_row(
            "SELECT project_id FROM sessions WHERE id = ?1",
            params![sid.as_str()],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(before_proj, None);

    let borrowed_d = unwrap_resolved(
        store
            .ensure_project(
                &ProjectIdentity {
                    t3_workspace: Some("/delta".into()),
                    cwd: Some("/untracked/sub".into()),
                    ..ProjectIdentity::default()
                },
                1_280,
            )
            .unwrap(),
    );
    assert_eq!(borrowed_d.project_id, d);
    assert_eq!(borrowed_d.backfilled_sessions, 0);
    assert_eq!(
        borrowed_d.added_aliases,
        vec![(ProjectAliasKind::T3Workspace, "/delta".into())]
    );
    let after_proj: Option<String> = store
        .connection()
        .query_row(
            "SELECT project_id FROM sessions WHERE id = ?1",
            params![sid.as_str()],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(after_proj, None);

    // Borrowed match with Git info still registers unmatched Git aliases while skipping
    // unmatched path aliases (such as a subdirectory `cwd`).
    let c = unwrap_resolved(
        store
            .ensure_project(
                &ProjectIdentity {
                    t3_workspace: Some("/gamma".into()),
                    ..ProjectIdentity::default()
                },
                1_300,
            )
            .unwrap(),
    )
    .project_id;
    let gamma_with_sub = ProjectIdentity {
        git_remote: Some("https://github.com/acme/gamma-sub.git".into()),
        git_common_dir: Some("/gamma/.git".into()),
        cwd: Some("/gamma/subdir".into()),
        ..ProjectIdentity::default()
    };
    assert_eq!(
        store.find_project(&gamma_with_sub).unwrap(),
        Some(c.clone())
    );
    let c_ensured = unwrap_resolved(store.ensure_project(&gamma_with_sub, 1_301).unwrap());
    assert!(!c_ensured.created);
    assert_eq!(c_ensured.project_id, c);
    assert_eq!(c_ensured.kind, ProjectKind::Repo);
    assert_eq!(
        c_ensured.added_aliases,
        vec![
            (
                ProjectAliasKind::GitRemote,
                "github.com/acme/gamma-sub".into()
            ),
            (ProjectAliasKind::GitCommonDir, "/gamma/.git".into()),
            (ProjectAliasKind::Cwd, "/gamma".into()),
        ]
    );
}
