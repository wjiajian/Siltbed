//! M4 block 1 tests: source state, store-side `inherited` tracking, updated project rules
//! (`repo`-only prefix, `dir` -> `repo` upgrade, implicit root `cwd`, read-only `find_project`),
//! attribution due/candidates/finish/skip, `open.rs` read APIs, and `EXPLAIN QUERY PLAN`.

use std::collections::HashSet;

use rusqlite::types::Value;
use siltbed_core::api::read::{
    IssueCount, MAX_NEIGHBOR_CHARS, MAX_NEIGHBOR_EVENTS, MAX_OPEN_EVENT_CHARS, MAX_OTHER_VERSIONS,
    OpenEventsOutcome, OpenEventsRequest, ProjectPathAlias,
};
use siltbed_core::ids::{EventId, ProjectId, SessionId};
use siltbed_core::ingest::{ProjectAliasKind, derive_session_id};
use siltbed_core::model::{
    AuthorKind, EffectiveBasis, Lifecycle, OriginKind, ProjectKind, RefKind, Scope,
    SourceState as EvidenceSourceState, TranscriptRole,
};

use super::m2a_boundaries::{batch, drain_verify, ingest, store_with_projects};
use super::m2a_ingest::{full_snapshot, make_cursor, make_event, make_session, unwrap_resolved};
use super::{
    approve_head, base_project_req, event_id, insert_event, insert_project, total_changes,
    unwrap_written,
};
use crate::ingest::{
    ATTRIBUTION_CANDIDATES_SQL, PROPAGATE_INHERITED_TO_CHILDREN_SQL, SESSION_HAS_MESSAGE_SQL,
    SOURCE_STATE_SQL,
};
use crate::open::{
    COUNT_ACTIVE_MEMORIES_SQL, COUNT_EVENTS_SQL, COUNT_ISSUES_BY_REASON_SQL, COUNT_SESSIONS_SQL,
    COUNT_SOURCES_SQL, LATEST_CHANGE_SEQ_SQL, OPEN_EVENT_BY_ID_SQL, OPEN_EVENT_DEFAULT_SESSION_SQL,
    OPEN_EVENT_EXPLICIT_SESSION_SQL, OPEN_EVENTS_AFTER_SQL, OPEN_EVENTS_BEFORE_SQL,
    OPEN_MEMORY_DISMISSED_VERSIONS_SQL, OPEN_MEMORY_EVIDENCE_SQL, OPEN_MEMORY_OTHER_VERSIONS_SQL,
    OPEN_MEMORY_REFS_SQL, OPEN_MEMORY_SQL, OPEN_MEMORY_VERSION_SQL,
};
use crate::{
    AttributionCandidate, EnsureProjectOutcome, IngestBatch, IngestOutcome, InvalidBatchReason,
    MemoryRefInput, PendingReviewFilter, ProjectIdentity, PurgeOutcome, PurgeTarget, SourceFile,
    SourceState, TruthStore,
};

fn explain_plan(store: &TruthStore, sql: &str, bind_values: &[Value]) -> Vec<String> {
    let plan_sql = format!("EXPLAIN QUERY PLAN {sql}");
    let mut stmt = store.connection().prepare(&plan_sql).unwrap();
    let refs: Vec<&dyn rusqlite::ToSql> = bind_values
        .iter()
        .map(|v| v as &dyn rusqlite::ToSql)
        .collect();
    stmt.query_map(refs.as_slice(), |r| r.get::<_, String>(3))
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

fn assert_inherited_invariant(store: &TruthStore) {
    let violations: i64 = store
        .connection()
        .query_row(
            "SELECT COUNT(*)
             FROM session_events se
             JOIN events e ON e.id = se.event_id
             JOIN sessions s ON s.id = se.session_id
             WHERE se.inherited <> (
                 CASE WHEN s.parent_session_id IS NOT NULL AND EXISTS (
                     SELECT 1
                     FROM session_events pse
                     JOIN events pe ON pe.id = pse.event_id
                     WHERE pse.session_id = s.parent_session_id
                       AND pe.provider = e.provider
                       AND pe.dedupe_key = e.dedupe_key
                 ) THEN 1 ELSE 0 END
             )",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(violations, 0, "session_events.inherited invariant violated");
}

#[test]
#[allow(clippy::too_many_lines)]
fn m4_source_state_file_metadata_empty_batch_and_mixed_author_versions() {
    let mut store = TruthStore::open_in_memory().unwrap();
    let secret_locator = ["/logs/ghp_", "1234567890abcdefghijklmnopqrstuvwxyz.jsonl"].concat();
    let secret_locator = secret_locator.as_str();
    let digest_locator = "sha256:abcdef0123456789";

    assert_eq!(
        store.source_state("claude_code", secret_locator).unwrap(),
        None
    );

    // 1. Mid-file batch (`file: None`) persists NULL file columns and matches via same locator rule.
    let mid_batch = IngestBatch {
        provider: "claude_code".into(),
        locator: secret_locator.into(),
        expected_cursor: None,
        next_cursor: make_cursor(100),
        fingerprint: Some("0123456789abcdef".into()),
        parser_version: 2,
        author_rule_version: 3,
        file: None,
        reread: false,
        sessions: vec![make_session("s1")],
        events: vec![{
            let mut ev = make_event("claude_code", "s1", "dk-1", 0, "hello");
            ev.parser_version = 2;
            ev.author_rule_version = 3;
            ev
        }],
        issues: Vec::new(),
    };
    let IngestOutcome::Applied(r1) = store.ingest_batch(&mid_batch, 1_000).unwrap() else {
        panic!("expected Applied");
    };
    let st1 = store
        .source_state("claude_code", secret_locator)
        .unwrap()
        .expect("source_state must find redacted locator");
    assert_eq!(
        st1,
        SourceState {
            source_id: r1.source_id,
            cursor: make_cursor(100),
            fingerprint: Some("0123456789abcdef".into()),
            parser_version: 2,
            author_rule_version: 3,
            file: None,
        }
    );

    // 2. Empty EOF batch updates `file` and `author_rule_version` with no events or issues.
    let eof_file = SourceFile {
        len: 4096,
        mtime_ns: 1_700_000_000_123_456_789,
    };
    let empty_eof = IngestBatch {
        provider: "claude_code".into(),
        locator: secret_locator.into(),
        expected_cursor: Some(make_cursor(100)),
        next_cursor: make_cursor(100),
        fingerprint: Some("0123456789abcdef".into()),
        parser_version: 2,
        author_rule_version: 4,
        file: Some(eof_file),
        reread: false,
        sessions: Vec::new(),
        events: Vec::new(),
        issues: Vec::new(),
    };
    assert!(matches!(
        store.ingest_batch(&empty_eof, 2_000).unwrap(),
        IngestOutcome::Applied(_)
    ));
    let st2 = store
        .source_state("claude_code", secret_locator)
        .unwrap()
        .unwrap();
    assert_eq!(st2.author_rule_version, 4);
    assert_eq!(st2.file, Some(eof_file));

    // 3. Replaying the exact same empty EOF batch performs strictly zero writes.
    let before_replay = (full_snapshot(&store), total_changes(&store));
    assert!(matches!(
        store.ingest_batch(&empty_eof, 3_000).unwrap(),
        IngestOutcome::Applied(_)
    ));
    assert_eq!(
        (full_snapshot(&store), total_changes(&store)),
        before_replay
    );

    // 4. `sha256:`-prefixed locator is also hashed consistently between ingest and `source_state`.
    let digest_batch = IngestBatch {
        provider: "codex".into(),
        locator: digest_locator.into(),
        expected_cursor: None,
        next_cursor: make_cursor(10),
        fingerprint: None,
        parser_version: 1,
        author_rule_version: 1,
        file: Some(SourceFile {
            len: 512,
            mtime_ns: 42,
        }),
        reread: false,
        sessions: Vec::new(),
        events: Vec::new(),
        issues: Vec::new(),
    };
    assert!(matches!(
        store.ingest_batch(&digest_batch, 4_000).unwrap(),
        IngestOutcome::Applied(_)
    ));
    let st_digest = store
        .source_state("codex", digest_locator)
        .unwrap()
        .expect("sha256: locator must match");
    assert_eq!(
        st_digest.file,
        Some(SourceFile {
            len: 512,
            mtime_ns: 42
        })
    );

    // 5. Event `author_rule_version` mismatching batch `author_rule_version` -> `MixedVersions`, zero writes.
    let before_mixed = (full_snapshot(&store), total_changes(&store));
    let mixed_batch = IngestBatch {
        provider: "claude_code".into(),
        locator: "/logs/mixed.jsonl".into(),
        expected_cursor: None,
        next_cursor: make_cursor(10),
        fingerprint: None,
        parser_version: 1,
        author_rule_version: 2,
        file: None,
        reread: false,
        sessions: vec![make_session("s-mixed")],
        events: vec![{
            let mut ev = make_event("claude_code", "s-mixed", "dk-m", 0, "mismatch");
            ev.author_rule_version = 1;
            ev
        }],
        issues: Vec::new(),
    };
    assert_eq!(
        store.ingest_batch(&mixed_batch, 5_000).unwrap(),
        IngestOutcome::InvalidBatch(InvalidBatchReason::MixedVersions)
    );
    assert_eq!((full_snapshot(&store), total_changes(&store)), before_mixed);
}

#[test]
#[allow(clippy::too_many_lines)]
fn m4_inherited_three_orders_different_readings_change_log_and_parent_purge() {
    // Parent and child hold DIFFERENT event rows for the same `(provider, dedupe_key)` (`dk-shared`),
    // plus child-only (`dk-child-only`) and parent-only (`dk-parent-only`).
    let run_order = |order: usize| -> (TruthStore, Vec<(String, String, i64)>) {
        let mut store = store_with_projects(&["p1"]);

        let mut parent_batch = batch(
            "/logs/parent",
            "parent",
            "p1",
            &[
                ("dk-shared", "Parent version of shared text."),
                ("dk-parent-only", "Only in parent."),
            ],
        );
        parent_batch.events[0].vendor_meta = serde_json::json!({"side": "parent"});

        let mut child_no_parent = batch(
            "/logs/child",
            "child",
            "p1",
            &[
                ("dk-shared", "Child version of shared text."),
                ("dk-child-only", "Only in child."),
            ],
        );
        child_no_parent.events[0].vendor_meta = serde_json::json!({"side": "child"});

        let mut child_with_parent = child_no_parent.clone();
        child_with_parent.sessions[0].parent_native_session_id = Some("parent".into());

        match order {
            // Order 0: parent arrives first, then child (with parent link).
            0 => {
                ingest(&mut store, &parent_batch, 1_000);
                ingest(&mut store, &child_with_parent, 1_100);
            }
            // Order 1: child arrives first (with parent link -> creates stub parent), then parent arrives.
            1 => {
                ingest(&mut store, &child_with_parent, 1_000);
                assert_inherited_invariant(&store);
                let rep = ingest(&mut store, &parent_batch, 1_100);
                // Updating child's `inherited` to 1 must log `change_log` for child's event row!
                let child_shared_eid: String = store
                    .connection()
                    .query_row(
                        "SELECT se.event_id
                         FROM session_events se
                         JOIN events e ON e.id = se.event_id
                         WHERE se.session_id = ?1 AND e.dedupe_key = 'dk-shared'",
                        [derive_session_id("claude_code", "child").as_str()],
                        |r| r.get(0),
                    )
                    .unwrap();
                assert!(
                    rep.affected_event_ids
                        .iter()
                        .any(|id| id.as_str() == child_shared_eid),
                    "late parent must emit change_log for child's inherited link"
                );
            }
            // Order 2: both parent and child arrive independently, then parent link arrives later.
            2 => {
                ingest(&mut store, &parent_batch, 1_000);
                ingest(&mut store, &child_no_parent, 1_100);
                assert_inherited_invariant(&store);
                let mut link_only = child_with_parent.clone();
                link_only.expected_cursor = Some(child_no_parent.next_cursor.clone());
                link_only.next_cursor = make_cursor(20);
                link_only.events.clear();
                let rep = ingest(&mut store, &link_only, 1_200);
                assert_eq!(rep.affected_event_ids.len(), 1);
                assert!(rep.commit_seq.is_some());
            }
            _ => unreachable!(),
        }

        assert_inherited_invariant(&store);

        // Replay of parent batch is zero-write.
        let mut parent_replay = parent_batch.clone();
        parent_replay.expected_cursor = Some(parent_batch.next_cursor.clone());
        let before_replay = (full_snapshot(&store), total_changes(&store));
        let rep = ingest(&mut store, &parent_replay, 1_500);
        assert_eq!(rep.links_upserted, 0);
        assert_eq!(
            (full_snapshot(&store), total_changes(&store)),
            before_replay
        );

        let links: Vec<(String, String, i64)> = {
            let mut stmt = store
                .connection()
                .prepare(
                    "SELECT s.native_session_id, e.dedupe_key, se.inherited
                     FROM session_events se
                     JOIN sessions s ON s.id = se.session_id
                     JOIN events e ON e.id = se.event_id
                     ORDER BY s.native_session_id, e.dedupe_key",
                )
                .unwrap();
            stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                .unwrap()
                .map(Result::unwrap)
                .collect()
        };
        (store, links)
    };

    let (mut store0, links0) = run_order(0);
    let (_, links1) = run_order(1);
    let (_, links2) = run_order(2);

    assert_eq!(
        links0,
        vec![
            ("child".into(), "dk-child-only".into(), 0),
            ("child".into(), "dk-shared".into(), 1),
            ("parent".into(), "dk-parent-only".into(), 0),
            ("parent".into(), "dk-shared".into(), 0),
        ]
    );
    assert_eq!(links0, links1);
    assert_eq!(links0, links2);

    // Purging parent session preserves invariant (shared message removed, parent link cleared).
    let parent_sid = derive_session_id("claude_code", "parent");
    assert!(matches!(
        store0
            .purge(&PurgeTarget::Session(parent_sid), 2_000)
            .unwrap(),
        PurgeOutcome::Purged(_)
    ));
    assert_inherited_invariant(&store0);
}

#[test]
#[allow(clippy::too_many_lines)]
fn m4_projects_repo_prefix_dir_exact_upgrade_worktree_and_find_project() {
    let mut store = TruthStore::open_in_memory().unwrap();

    // 1. `/` alone is discarded as invalid identity.
    assert_eq!(
        store
            .ensure_project(
                &ProjectIdentity {
                    cwd: Some("/".into()),
                    ..ProjectIdentity::default()
                },
                1_000,
            )
            .unwrap(),
        EnsureProjectOutcome::InvalidIdentity
    );
    assert_eq!(
        store
            .find_project(&ProjectIdentity {
                cwd: Some("/".into()),
                ..ProjectIdentity::default()
            })
            .unwrap(),
        None
    );

    // 2. `dir` project (`~/Desktop`-like) matches exact path ONLY, never swallows subdirs.
    let mut s_exact = make_session("s-exact");
    s_exact.cwd = Some("/Users/alice/Desktop".into());
    let mut s_sub = make_session("s-sub");
    s_sub.cwd = Some("/Users/alice/Desktop/my-app".into());
    for (loc, sess, dk) in [
        ("/l/exact", s_exact, "dk-exact"),
        ("/l/sub", s_sub, "dk-sub"),
    ] {
        let nsid = sess.native_session_id.clone();
        let b = IngestBatch {
            provider: "claude_code".into(),
            locator: loc.into(),
            expected_cursor: None,
            next_cursor: make_cursor(1),
            fingerprint: None,
            parser_version: 1,
            author_rule_version: 1,
            file: None,
            reread: false,
            sessions: vec![sess],
            events: vec![make_event("claude_code", &nsid, dk, 0, "hello")],
            issues: Vec::new(),
        };
        ingest(&mut store, &b, 1_100);
    }

    let desktop = unwrap_resolved(
        store
            .ensure_project(
                &ProjectIdentity {
                    cwd: Some("/Users/alice/Desktop".into()),
                    ..ProjectIdentity::default()
                },
                1_200,
            )
            .unwrap(),
    );
    assert_eq!(desktop.kind, ProjectKind::Dir);
    assert_eq!(desktop.backfilled_sessions, 1);
    assert_eq!(
        store
            .resolve_project_by_path("/Users/alice/Desktop")
            .unwrap(),
        Some(desktop.project_id.clone())
    );
    assert_eq!(
        store
            .resolve_project_by_path("/Users/alice/Desktop/my-app")
            .unwrap(),
        None
    );

    // 3. Git info hitting existing `dir` upgrades it to `repo` and backfills subdirs + change_log!
    let mut s_under_dir = make_session("s-under-dir");
    s_under_dir.cwd = Some("/work/app/crates/core".into());
    ingest(
        &mut store,
        &IngestBatch {
            provider: "claude_code".into(),
            locator: "/l/under-dir".into(),
            expected_cursor: None,
            next_cursor: make_cursor(1),
            fingerprint: None,
            parser_version: 1,
            author_rule_version: 1,
            file: None,
            reread: false,
            sessions: vec![s_under_dir],
            events: vec![make_event(
                "claude_code",
                "s-under-dir",
                "dk-under-dir",
                0,
                "inside repo subdir",
            )],
            issues: Vec::new(),
        },
        1_250,
    );

    let app_dir = unwrap_resolved(
        store
            .ensure_project(
                &ProjectIdentity {
                    cwd: Some("/work/app".into()),
                    ..ProjectIdentity::default()
                },
                1_300,
            )
            .unwrap(),
    );
    assert_eq!(app_dir.kind, ProjectKind::Dir);
    assert_eq!(app_dir.backfilled_sessions, 0);

    // Now a worktree of `/work/app` arrives with `git_common_dir = "/work/app/.git"` and `cwd = "/work/app-wt"`.
    // Implicit `cwd = "/work/app"` matches `app_dir`, upgrades it to `repo`, adds worktree aliases,
    // and backfills `s-under-dir` with `change_log`.
    let upgraded = unwrap_resolved(
        store
            .ensure_project(
                &ProjectIdentity {
                    git_common_dir: Some("/work/app/.git".into()),
                    cwd: Some("/work/app-wt".into()),
                    ..ProjectIdentity::default()
                },
                1_400,
            )
            .unwrap(),
    );
    assert_eq!(upgraded.project_id, app_dir.project_id);
    assert_eq!(upgraded.kind, ProjectKind::Repo);
    assert!(!upgraded.created);
    assert_eq!(upgraded.backfilled_sessions, 1);
    assert_eq!(
        upgraded.backfilled_event_ids,
        vec![event_id(&store, "dk-under-dir")]
    );
    assert!(upgraded.commit_seq.is_some());

    // 4. Non-Git identity in a subdir of `repo` matches `repo` by prefix WITHOUT adding subdir alias (zero writes).
    let before_sub = (full_snapshot(&store), total_changes(&store));
    let sub_id = ProjectIdentity {
        cwd: Some("/work/app/packages/web".into()),
        ..ProjectIdentity::default()
    };
    let sub_res = unwrap_resolved(store.ensure_project(&sub_id, 1_500).unwrap());
    assert_eq!(sub_res.project_id, app_dir.project_id);
    assert_eq!(sub_res.kind, ProjectKind::Repo);
    assert!(!sub_res.created);
    assert_eq!(sub_res.added_aliases, Vec::new());
    assert_eq!((full_snapshot(&store), total_changes(&store)), before_sub);

    // 5. `find_project` is strictly read-only and matches worktree, main checkout, and subdirs.
    let before_find = (full_snapshot(&store), total_changes(&store));
    assert_eq!(
        store.find_project(&sub_id).unwrap(),
        Some(app_dir.project_id.clone())
    );
    assert_eq!(
        store
            .find_project(&ProjectIdentity {
                cwd: Some("/work/app-wt/sub".into()),
                ..ProjectIdentity::default()
            })
            .unwrap(),
        Some(app_dir.project_id)
    );
    assert_eq!(
        store
            .find_project(&ProjectIdentity {
                cwd: Some("/unknown/new-dir".into()),
                ..ProjectIdentity::default()
            })
            .unwrap(),
        None
    );
    assert_eq!((full_snapshot(&store), total_changes(&store)), before_find);
}

#[test]
fn m4_projects_randomized_ensure_then_find_always_agrees() {
    let mut store = TruthStore::open_in_memory().unwrap();
    let mut state: u64 = 0x517B_ED04_0001_u64;
    let mut next_u64 = || {
        state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    };

    let remotes = [
        None,
        Some("https://github.com/acme/alpha.git"),
        Some("git@github.com:acme/beta.git"),
        Some("https://github.com/acme/gamma"),
    ];
    let common_dirs = [
        None,
        Some("/repos/alpha/.git"),
        Some("/repos/beta/.git"),
        Some("/bare/gamma"),
    ];
    let workspaces = [
        None,
        Some("/repos/alpha"),
        Some("/repos/alpha/sub"),
        Some("/dirs/plain"),
        Some("/dirs/plain/nested"),
    ];
    let cwds = [
        None,
        Some("/"),
        Some("/repos/alpha"),
        Some("/repos/alpha/crates/a"),
        Some("/repos/alpha-wt"),
        Some("/repos/beta/sub"),
        Some("/dirs/plain"),
        Some("/dirs/plain/child"),
        Some("/other/dir1"),
        Some("/other/dir2"),
    ];

    for step in 0..300 {
        let pick = |arr: &[Option<&str>], v: u64| -> Option<String> {
            arr[usize::try_from(v % u64::try_from(arr.len()).unwrap()).unwrap()].map(str::to_string)
        };
        let identity = ProjectIdentity {
            name: None,
            git_remote: pick(&remotes, next_u64()),
            git_common_dir: pick(&common_dirs, next_u64()),
            t3_workspace: pick(&workspaces, next_u64()),
            cwd: pick(&cwds, next_u64()),
        };

        let ensured = store
            .ensure_project(&identity, 1_000 + i64::from(step))
            .unwrap();
        let before_find = (full_snapshot(&store), total_changes(&store));
        let found = store.find_project(&identity).unwrap();
        assert_eq!((full_snapshot(&store), total_changes(&store)), before_find);

        match ensured {
            EnsureProjectOutcome::InvalidIdentity => {
                assert_eq!(found, None, "step={step} identity={identity:?}");
            }
            EnsureProjectOutcome::Resolved(report) => {
                assert_eq!(
                    found,
                    Some(report.project_id),
                    "step={step} identity={identity:?}"
                );
            }
        }
    }
}

#[test]
#[allow(clippy::too_many_lines)]
fn m4_attribution_due_triggers_candidates_finish_and_skip() {
    let mut store = store_with_projects(&["p1"]);

    // 1. Assistant-only event does NOT set `attribution_due = 1`.
    let mut asst_batch = batch("/logs/asst", "s-asst", "p1", &[("dk-a", "assistant reply")]);
    asst_batch.events[0].role = TranscriptRole::Assistant;
    asst_batch.events[0].author_kind = AuthorKind::Agent;
    asst_batch.events[0].author_basis = "role_assistant".into();
    ingest(&mut store, &asst_batch, 1_000);
    assert_eq!(store.attribution_candidates().unwrap(), Vec::new());

    // 2. New user message sets `attribution_due = 1`.
    let mut user_batch = batch("/logs/u1", "s-u1", "p1", &[("dk-u1", "user prompt")]);
    user_batch.events[0].author_kind = AuthorKind::Unknown;
    user_batch.events[0].origin_kind = OriginKind::Unknown;
    user_batch.events[0].author_basis = "t3_unattributed".into();
    ingest(&mut store, &user_batch, 1_100);
    assert_eq!(
        store.attribution_candidates().unwrap(),
        vec![AttributionCandidate {
            provider: "claude_code".into(),
            native_session_id: "s-u1".into(),
            due: true,
            stamp: None,
            last_event_at: Some(2_000),
        }]
    );

    // 3. `finish_attribution` clears `due` and writes `stamp` atomically on the final page.
    let stamp1 = [0xABu8; 32];
    let fin = store
        .finish_attribution("claude_code", "s-u1", &HashSet::new(), &stamp1, None, 1_200)
        .unwrap();
    assert_eq!(fin.events_updated, 1);
    assert_eq!(fin.next, None);
    assert_eq!(
        store.attribution_candidates().unwrap(),
        vec![AttributionCandidate {
            provider: "claude_code".into(),
            native_session_id: "s-u1".into(),
            due: false,
            stamp: Some(stamp1),
            last_event_at: Some(2_000),
        }]
    );

    // Repeating `finish_attribution` with same stamp is strictly zero-write.
    let before_fin_repeat = (full_snapshot(&store), total_changes(&store));
    let fin_rep = store
        .finish_attribution("claude_code", "s-u1", &HashSet::new(), &stamp1, None, 1_210)
        .unwrap();
    assert_eq!(fin_rep.events_updated, 0);
    assert_eq!(fin_rep.commit_seq, None);
    assert_eq!(
        (full_snapshot(&store), total_changes(&store)),
        before_fin_repeat
    );

    // 4. Replaying the exact same batch is zero-write and does NOT re-set `attribution_due = 1`.
    let mut replay_u1 = user_batch.clone();
    replay_u1.expected_cursor = Some(user_batch.next_cursor.clone());
    // Wait: user_batch had `t3_unattributed`, and finish_attribution revoked to `t3_unmatched`
    // (heavier), so replaying `user_batch` produces zero link change and zero writes!
    let before_replay = (full_snapshot(&store), total_changes(&store));
    ingest(&mut store, &replay_u1, 1_250);
    assert_eq!(
        (full_snapshot(&store), total_changes(&store)),
        before_replay
    );
    assert!(!store.attribution_candidates().unwrap()[0].due);

    // 5. Same cursor, zero events, different fingerprint:
    //    `reread = false` keeps `attribution_due = 0`; `reread = true` sets `attribution_due = 1`.
    let fp_only_no_reread = IngestBatch {
        expected_cursor: Some(make_cursor(10)),
        next_cursor: make_cursor(10),
        fingerprint: Some("1111111111111111".into()),
        reread: false,
        events: Vec::new(),
        ..user_batch.clone()
    };
    ingest(&mut store, &fp_only_no_reread, 1_280);
    assert_eq!(
        store.attribution_candidates().unwrap(),
        vec![AttributionCandidate {
            provider: "claude_code".into(),
            native_session_id: "s-u1".into(),
            due: false,
            stamp: Some(stamp1),
            last_event_at: Some(2_000),
        }]
    );

    let fp_only_reread = IngestBatch {
        expected_cursor: Some(make_cursor(10)),
        next_cursor: make_cursor(10),
        fingerprint: Some("2222222222222222".into()),
        reread: true,
        events: Vec::new(),
        ..user_batch.clone()
    };
    ingest(&mut store, &fp_only_reread, 1_300);
    assert_eq!(
        store.attribution_candidates().unwrap(),
        vec![AttributionCandidate {
            provider: "claude_code".into(),
            native_session_id: "s-u1".into(),
            due: true,
            stamp: Some(stamp1),
            last_event_at: Some(2_000),
        }]
    );

    // Repeating `reread = true` when `attribution_due` is already 1 and nothing else changed is zero-write.
    let before_due_repeat = (full_snapshot(&store), total_changes(&store));
    ingest(&mut store, &fp_only_reread, 1_310);
    assert_eq!(
        (full_snapshot(&store), total_changes(&store)),
        before_due_repeat
    );

    // 6. Changing an existing user message's link (e.g. parser upgrade) sets `attribution_due = 1`.
    let stamp2 = [0xCDu8; 32];
    store
        .finish_attribution("claude_code", "s-u1", &HashSet::new(), &stamp2, None, 1_350)
        .unwrap();
    assert!(!store.attribution_candidates().unwrap()[0].due);
    let mut upgraded = user_batch.clone();
    upgraded.expected_cursor = Some(make_cursor(10));
    upgraded.next_cursor = make_cursor(20);
    upgraded.fingerprint = Some("2222222222222222".into());
    upgraded.parser_version = 2;
    upgraded.events[0].parser_version = 2;
    upgraded.events[0].ordinal = 9;
    ingest(&mut store, &upgraded, 1_400);
    assert!(store.attribution_candidates().unwrap()[0].due);

    // 7. `skip_attribution` clears `due` for non-T3 session without touching author or writing stamp.
    let non_t3 = batch(
        "/logs/non-t3",
        "s-plain",
        "p1",
        &[("dk-plain", "plain human")],
    );
    ingest(&mut store, &non_t3, 1_500);
    assert!(
        store
            .attribution_candidates()
            .unwrap()
            .iter()
            .any(|c| c.native_session_id == "s-plain" && c.due && c.stamp.is_none())
    );
    assert!(store.skip_attribution("claude_code", "s-plain").unwrap());
    assert!(
        !store
            .attribution_candidates()
            .unwrap()
            .iter()
            .any(|c| c.native_session_id == "s-plain")
    );
    // Author stays `human` and repeating `skip_attribution` is zero-write.
    let before_skip_repeat = (full_snapshot(&store), total_changes(&store));
    assert!(!store.skip_attribution("claude_code", "s-plain").unwrap());
    assert_eq!(
        (full_snapshot(&store), total_changes(&store)),
        before_skip_repeat
    );
    let ak: String = store
        .connection()
        .query_row(
            "SELECT author_kind FROM events WHERE dedupe_key = 'dk-plain'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(ak, "human");
}

#[test]
#[allow(clippy::too_many_lines)]
fn m4_open_memory_visibility_other_versions_and_live_verbatim_unverified() {
    let mut store = store_with_projects(&["p1"]);
    let quote = "Always run cargo test before opening a pull request.";

    let src = batch("/logs/om", "s-om", "p1", &[("dk-om", quote)]);
    ingest(&mut store, &src, 1_800);
    let _ = drain_verify(&mut store, 1_850);

    // 1. Verbatim-promoted durable memory: verified while event stands, unverified if event changes.
    let mut req = base_project_req("p1", "Test policy", quote);
    req.native_session_id = Some("s-om".into());
    req.quote = Some(quote.into());
    req.refs = vec![MemoryRefInput {
        kind: RefKind::Command,
        value: "cargo test".into(),
    }];
    let (mid, vid, _) = unwrap_written(store.remember(&req, 1_900).unwrap());
    assert_eq!(drain_verify(&mut store, 1_950).promoted, 1);

    let detail = store
        .open_memory(&mid, None, false, 2_000)
        .unwrap()
        .expect("must find memory");
    assert_eq!(detail.memory_id, mid);
    assert_eq!(detail.scope, Scope::Project);
    assert_eq!(detail.effective_version_id, Some(vid.clone()));
    assert_eq!(detail.effective_basis, Some(EffectiveBasis::HumanVerbatim));
    assert!(!detail.unverified);
    assert_eq!(detail.version.meta.version_id, vid);
    assert_eq!(detail.version.refs.len(), 1);
    assert_eq!(detail.version.evidence.len(), 1);
    assert_eq!(
        detail.version.evidence[0].source_state,
        EvidenceSourceState::Matched
    );

    // Mutate live event's author mid-round (without running verify yet) -> `open_memory` live-checks
    // via `load_reverified_verbatim_excerpt` and marks `unverified = true`.
    let mut mutated = src.clone();
    mutated.expected_cursor = Some(src.next_cursor.clone());
    mutated.next_cursor = make_cursor(20);
    mutated.parser_version = 2;
    mutated.events[0].parser_version = 2;
    mutated.events[0].author_kind = AuthorKind::Agent;
    mutated.events[0].author_basis = "is_sidechain".into();
    ingest(&mut store, &mutated, 2_050);
    let detail_stale = store
        .open_memory(&mid, None, false, 2_100)
        .unwrap()
        .unwrap();
    assert!(detail_stale.unverified);

    // 2. Dismissed version hidden when `include_human_only = false`, visible when `true`;
    //    archived memory still returned when `include_human_only = false` (and `unverified = true`).
    let mut r2 = base_project_req("p1", "Decision", "Body v1");
    let (m2, v1, _) = unwrap_written(store.remember(&r2, 3_000).unwrap());
    approve_head(&mut store, &m2, &v1, 3_010);

    r2.memory_id = Some(m2.clone());
    r2.expected_version = Some(v1.clone());
    r2.body = "Body v2 dismissed".into();
    let (_, v2_dismissed, _) = unwrap_written(store.remember(&r2, 3_020).unwrap());
    store
        .dismiss(&m2, &v2_dismissed, Some("nope"), 3_030)
        .unwrap();

    // Opening default (effective = v1) with `include_human_only = false`: v2 excluded from other_versions.
    let d_agent = store.open_memory(&m2, None, false, 3_040).unwrap().unwrap();
    assert!(!d_agent.unverified);
    assert_eq!(d_agent.version.meta.version_id, v1);
    assert_eq!(d_agent.other_versions, Vec::new());
    assert_eq!(d_agent.other_versions_total, 0);

    // Explicitly opening dismissed v2: None for agent (`VersionDismissed` via outcome), Some + unverified for human.
    assert_eq!(
        store
            .open_memory(&m2, Some(&v2_dismissed), false, 3_040)
            .unwrap(),
        None
    );
    assert_eq!(
        store
            .open_memory_outcome(&m2, Some(&v2_dismissed), false, 3_040)
            .unwrap(),
        siltbed_core::api::rpc::OpenOutcome::VersionDismissed
    );
    assert_eq!(
        store
            .open_memory_outcome(
                &m2,
                Some(&siltbed_core::ids::VersionId::from_raw("nonexistent-ver")),
                false,
                3_040
            )
            .unwrap(),
        siltbed_core::api::rpc::OpenOutcome::VersionNotFound
    );
    assert_eq!(
        store
            .open_memory_outcome(
                &siltbed_core::ids::MemoryId::from_raw("nonexistent-mem"),
                None,
                false,
                3_040
            )
            .unwrap(),
        siltbed_core::api::rpc::OpenOutcome::MemoryNotFound
    );
    let d_human = store
        .open_memory(&m2, Some(&v2_dismissed), true, 3_040)
        .unwrap()
        .unwrap();
    assert!(d_human.unverified);
    assert_eq!(d_human.version.meta.version_id, v2_dismissed);
    assert_eq!(d_human.other_versions.len(), 1);
    assert_eq!(d_human.other_versions_total, 1);

    // Archiving m2: still returned for agent, with `archived_at = Some(...)` and `unverified = true`.
    store
        .archive(
            &crate::ArchiveRequest {
                memory_id: m2.clone(),
                expected_version: Some(v2_dismissed),
                actor: siltbed_core::trust::WriteActor::Human,
                reason: "old".into(),
            },
            3_050,
        )
        .unwrap();
    let d_archived = store.open_memory(&m2, None, false, 3_060).unwrap().unwrap();
    assert_eq!(d_archived.archived_at, Some(3_050));
    assert!(d_archived.unverified);

    // 3. Handoff is always `unverified = true`, and >50 versions caps `other_versions` at 50.
    let mut h_req = base_project_req("p1", "Handoff", "Step 0");
    h_req.lifecycle = Lifecycle::Handoff;
    h_req.expires_at = Some(100_000);
    let (mh, mut prev_v, _) = unwrap_written(store.remember(&h_req, 4_000).unwrap());
    approve_head(&mut store, &mh, &prev_v, 4_001);
    for i in 1..=55 {
        h_req.memory_id = Some(mh.clone());
        h_req.expected_version = Some(prev_v.clone());
        h_req.body = format!("Step {i}");
        let (_, nv, _) = unwrap_written(store.remember(&h_req, 4_000 + i * 10).unwrap());
        prev_v = nv;
    }
    let dh = store.open_memory(&mh, None, true, 5_000).unwrap().unwrap();
    assert!(dh.unverified);
    assert_eq!(dh.other_versions.len(), MAX_OTHER_VERSIONS);
    assert_eq!(dh.other_versions_total, 55);
    // Newest first.
    assert!(dh.other_versions[0].recorded_at >= dh.other_versions[1].recorded_at);
}

#[test]
#[allow(clippy::too_many_lines)]
fn m4_open_events_window_caps_utf8_slicing_and_inherited_preference() {
    let mut store = store_with_projects(&["p1"]);

    // Parent session has 55 messages (ordinals 0..55); middle message (ordinal 25) is long UTF-8.
    let long_target = "甲乙丙丁".repeat(6_000); // 24,000 chars (> MAX_OPEN_EVENT_CHARS = 20,000)
    let long_neighbor = "邻".repeat(2_500); // 2,500 chars (> MAX_NEIGHBOR_CHARS = 2,000)
    let mut events = Vec::new();
    for i in 0..55i64 {
        let text = if i == 25 {
            long_target.clone()
        } else if i == 24 || i == 26 {
            long_neighbor.clone()
        } else {
            format!("msg-{i}")
        };
        events.push(make_event(
            "claude_code",
            "s-parent",
            &format!("dk-{i:02}"),
            i,
            &text,
        ));
    }
    let mut sess_parent = make_session("s-parent");
    sess_parent.project_id = Some(ProjectId::from_raw("p1"));
    ingest(
        &mut store,
        &IngestBatch {
            provider: "claude_code".into(),
            locator: "/logs/oe-parent".into(),
            expected_cursor: None,
            next_cursor: make_cursor(100),
            fingerprint: None,
            parser_version: 1,
            author_rule_version: 1,
            file: None,
            reread: false,
            sessions: vec![sess_parent],
            events,
            issues: Vec::new(),
        },
        1_000,
    );

    // Child session inherits `dk-25` (same event row, `inherited = 1`).
    // Give child a lexicographically smaller session_id check isn't needed because `inherited ASC` wins.
    let mut sess_child = make_session("a-child");
    sess_child.project_id = Some(ProjectId::from_raw("p1"));
    sess_child.parent_native_session_id = Some("s-parent".into());
    ingest(
        &mut store,
        &IngestBatch {
            provider: "claude_code".into(),
            locator: "/logs/oe-child".into(),
            expected_cursor: None,
            next_cursor: make_cursor(10),
            fingerprint: None,
            parser_version: 1,
            author_rule_version: 1,
            file: None,
            reread: false,
            sessions: vec![sess_child],
            events: vec![make_event(
                "claude_code",
                "a-child",
                "dk-25",
                0,
                &long_target,
            )],
            issues: Vec::new(),
        },
        1_100,
    );

    let target_eid = event_id(&store, "dk-25");

    // 1. Default session prefers uninherited `s-parent`; caps neighbors at 20 each, chars at 2,000 / 20,000.
    let OpenEventsOutcome::Found(win) = store
        .open_events(&OpenEventsRequest {
            event_id: target_eid.clone(),
            session_id: None,
            before: 99,
            after: 99,
            text_from: 10,
        })
        .unwrap()
    else {
        panic!("expected Found");
    };
    assert_eq!(win.native_session_id, "s-parent");
    assert_eq!(win.before.len(), MAX_NEIGHBOR_EVENTS);
    assert_eq!(win.after.len(), MAX_NEIGHBOR_EVENTS);
    // Conversation order: ordinals 5..=24 before, 26..=45 after.
    assert_eq!(win.before.first().unwrap().ordinal, 5);
    assert_eq!(win.before.last().unwrap().ordinal, 24);
    assert_eq!(win.after.first().unwrap().ordinal, 26);
    assert_eq!(win.after.last().unwrap().ordinal, 45);
    // Neighbor text truncated to 2,000 chars with full `total_chars`.
    assert_eq!(
        win.before.last().unwrap().text.chars().count(),
        MAX_NEIGHBOR_CHARS
    );
    assert_eq!(win.before.last().unwrap().total_chars, 2_500);
    assert_eq!(
        win.after.first().unwrap().text.chars().count(),
        MAX_NEIGHBOR_CHARS
    );
    assert_eq!(win.after.first().unwrap().total_chars, 2_500);
    // Target text sliced from char 10 for 20,000 chars.
    assert_eq!(win.event.text_from, 10);
    assert_eq!(win.event.total_chars, 24_000);
    assert_eq!(win.event.text.chars().count(), MAX_OPEN_EVENT_CHARS);

    // 2. Explicit `session_id` on child works; wrong session returns `NotInSession`; unknown event returns `EventNotFound`.
    let child_sid = derive_session_id("claude_code", "a-child");
    let OpenEventsOutcome::Found(child_win) = store
        .open_events(&OpenEventsRequest {
            event_id: target_eid.clone(),
            session_id: Some(child_sid),
            before: 5,
            after: 5,
            text_from: 23_995,
        })
        .unwrap()
    else {
        panic!("expected Found in child");
    };
    assert_eq!(child_win.native_session_id, "a-child");
    assert_eq!(child_win.before, Vec::new());
    assert_eq!(child_win.after, Vec::new());
    assert_eq!(child_win.event.text.chars().count(), 5);

    assert_eq!(
        store
            .open_events(&OpenEventsRequest {
                event_id: target_eid,
                session_id: Some(SessionId::from_raw("nonexistent-session")),
                before: 1,
                after: 1,
                text_from: 0,
            })
            .unwrap(),
        OpenEventsOutcome::NotInSession
    );
    assert_eq!(
        store
            .open_events(&OpenEventsRequest {
                event_id: EventId::from_raw("nonexistent-event"),
                session_id: None,
                before: 1,
                after: 1,
                text_from: 0,
            })
            .unwrap(),
        OpenEventsOutcome::EventNotFound
    );
}

#[test]
#[allow(clippy::too_many_lines)]
fn m4_store_status_and_list_projects() {
    let mut store = TruthStore::open_in_memory().unwrap();
    let p_repo = unwrap_resolved(
        store
            .ensure_project(
                &ProjectIdentity {
                    name: Some("Alpha".into()),
                    git_remote: Some("https://github.com/acme/alpha.git".into()),
                    git_common_dir: Some("/work/alpha/.git".into()),
                    cwd: Some("/work/alpha-wt".into()),
                    ..ProjectIdentity::default()
                },
                1_000,
            )
            .unwrap(),
    );
    let p_dir = unwrap_resolved(
        store
            .ensure_project(
                &ProjectIdentity {
                    name: Some("Beta".into()),
                    cwd: Some("/work/beta".into()),
                    ..ProjectIdentity::default()
                },
                1_010,
            )
            .unwrap(),
    );

    // Ingest a source with 2 events and 1 issue.
    let mut b = batch(
        "/logs/stat",
        "s-stat",
        p_repo.project_id.as_str(),
        &[("dk-1", "one"), ("dk-2", "two")],
    );
    b.issues.push(siltbed_core::ingest::IngestIssue {
        native_session_id: "s-stat".into(),
        position: "line:99".into(),
        reason: "unknown_line".into(),
        line_type: None,
        shape: None,
        byte_len: 12,
    });
    ingest(&mut store, &b, 1_100);
    let _ = drain_verify(&mut store, 1_150);

    // 1 active memory, 1 pending review memory.
    let (m_act, v_act, _) = unwrap_written(
        store
            .remember(
                &base_project_req(p_repo.project_id.as_str(), "Active", "Body active"),
                1_200,
            )
            .unwrap(),
    );
    approve_head(&mut store, &m_act, &v_act, 1_210);
    let _ = unwrap_written(
        store
            .remember(
                &base_project_req(p_repo.project_id.as_str(), "Pending", "Body pending"),
                1_220,
            )
            .unwrap(),
    );

    let status = store.store_status().unwrap();
    assert_eq!(status.sources, 1);
    assert_eq!(status.sessions, 1);
    assert_eq!(status.events, 2);
    assert_eq!(status.active_memories, 1);
    assert_eq!(
        status.pending_reviews,
        store
            .list_pending_reviews(&PendingReviewFilter::default())
            .unwrap()
            .len()
    );
    assert_eq!(status.pending_reviews, 1);
    assert_eq!(
        status.issues,
        vec![IssueCount {
            code: "unknown_line".into(),
            count: 1,
        }]
    );
    assert_eq!(status.latest_seq, store.max_change_seq().unwrap());
    assert!(status.verified_seq > 0);
    assert!(!status.purge_cleanup_pending);

    let projects = store.list_projects().unwrap();
    assert_eq!(projects.len(), 2);
    assert_eq!(projects[0].project_id, p_repo.project_id);
    assert_eq!(projects[0].name, "Alpha");
    assert_eq!(projects[0].kind, ProjectKind::Repo);
    assert_eq!(
        projects[0].path_aliases,
        vec![
            ProjectPathAlias {
                kind: ProjectAliasKind::GitRemote,
                path: "github.com/acme/alpha".into(),
            },
            ProjectPathAlias {
                kind: ProjectAliasKind::GitCommonDir,
                path: "/work/alpha/.git".into(),
            },
            ProjectPathAlias {
                kind: ProjectAliasKind::Cwd,
                path: "/work/alpha".into(),
            },
            ProjectPathAlias {
                kind: ProjectAliasKind::Cwd,
                path: "/work/alpha-wt".into(),
            },
        ]
    );
    assert_eq!(projects[1].project_id, p_dir.project_id);
    assert_eq!(projects[1].name, "Beta");
    assert_eq!(projects[1].kind, ProjectKind::Dir);
    assert_eq!(
        projects[1].path_aliases,
        vec![ProjectPathAlias {
            kind: ProjectAliasKind::Cwd,
            path: "/work/beta".into(),
        }]
    );
}

#[test]
#[allow(clippy::too_many_lines)]
fn m4_explain_query_plan_all_new_queries() {
    let mut store = TruthStore::open_in_memory().unwrap();
    insert_project(&store, "p1");
    insert_event(
        &store,
        "ev-1",
        "dk-1",
        AuthorKind::Human,
        "Always check query plans.",
        &[],
    );
    let (mid, vid, _) = unwrap_written(
        store
            .remember(
                &base_project_req("p1", "Plan", "Always check query plans."),
                2_000,
            )
            .unwrap(),
    );

    let indexed_search_queries: [(&str, &str, Vec<Value>, bool); 14] = [
        (
            "source_state",
            SOURCE_STATE_SQL,
            vec![Value::Text("claude_code".into()), Value::Text("/a".into())],
            false,
        ),
        (
            "session_has_message",
            SESSION_HAS_MESSAGE_SQL,
            vec![
                Value::Text("s1".into()),
                Value::Text("claude_code".into()),
                Value::Text("dk-1".into()),
            ],
            false,
        ),
        (
            "propagate_inherited_to_children",
            PROPAGATE_INHERITED_TO_CHILDREN_SQL,
            vec![
                Value::Text("parent".into()),
                Value::Text("claude_code".into()),
                Value::Text("dk-1".into()),
            ],
            false,
        ),
        (
            "open_memory",
            OPEN_MEMORY_SQL,
            vec![Value::Text(mid.as_str().into())],
            false,
        ),
        (
            "open_memory_dismissed",
            OPEN_MEMORY_DISMISSED_VERSIONS_SQL,
            vec![Value::Text(mid.as_str().into())],
            false,
        ),
        (
            "open_memory_version",
            OPEN_MEMORY_VERSION_SQL,
            vec![
                Value::Text(mid.as_str().into()),
                Value::Text(vid.as_str().into()),
            ],
            false,
        ),
        (
            "open_memory_refs",
            OPEN_MEMORY_REFS_SQL,
            vec![Value::Text(vid.as_str().into())],
            true,
        ),
        (
            "open_memory_evidence",
            OPEN_MEMORY_EVIDENCE_SQL,
            vec![Value::Text(vid.as_str().into())],
            true,
        ),
        (
            "open_memory_other_versions",
            OPEN_MEMORY_OTHER_VERSIONS_SQL,
            vec![Value::Text(mid.as_str().into())],
            false,
        ),
        (
            "open_event_by_id",
            OPEN_EVENT_BY_ID_SQL,
            vec![Value::Text("ev-1".into())],
            false,
        ),
        (
            "open_event_explicit_session",
            OPEN_EVENT_EXPLICIT_SESSION_SQL,
            vec![Value::Text("s1".into()), Value::Text("ev-1".into())],
            false,
        ),
        (
            "open_event_default_session",
            OPEN_EVENT_DEFAULT_SESSION_SQL,
            vec![Value::Text("ev-1".into())],
            false,
        ),
        (
            "open_events_before",
            OPEN_EVENTS_BEFORE_SQL,
            vec![
                Value::Text("s1".into()),
                Value::Integer(10),
                Value::Text("ev-1".into()),
                Value::Integer(20),
            ],
            true,
        ),
        (
            "open_events_after",
            OPEN_EVENTS_AFTER_SQL,
            vec![
                Value::Text("s1".into()),
                Value::Integer(10),
                Value::Text("ev-1".into()),
                Value::Integer(20),
            ],
            true,
        ),
    ];

    for (name, sql, binds, forbid_temp_btree) in indexed_search_queries {
        let plan = explain_plan(&store, sql, &binds);
        assert!(!plan.is_empty(), "{name}: empty plan");
        for line in &plan {
            assert!(
                !line.starts_with("SCAN ") || line == "SCAN CONSTANT ROW",
                "{name}: expected indexed SEARCH, got {plan:?}"
            );
            if forbid_temp_btree {
                assert!(
                    !line.contains("TEMP B-TREE"),
                    "{name}: unexpected TEMP B-TREE in {plan:?}"
                );
            }
        }
    }

    // `attribution_candidates` scans ONLY the two partial indexes (never full `sessions` table).
    let attr_plan = explain_plan(&store, ATTRIBUTION_CANDIDATES_SQL, &[]);
    assert!(
        attr_plan.iter().all(|line| {
            !line.starts_with("SCAN ")
                || line.contains("ix_sessions_attribution_due")
                || line.contains("ix_sessions_attribution_stamp")
        }),
        "attribution_candidates must only scan partial indexes: {attr_plan:?}"
    );

    // `store_status` `COUNT(*)` / `GROUP BY` queries must use covering indexes (never bare table scans).
    for (name, sql) in [
        ("count_sources", COUNT_SOURCES_SQL),
        ("count_sessions", COUNT_SESSIONS_SQL),
        ("count_events", COUNT_EVENTS_SQL),
        ("count_active_memories", COUNT_ACTIVE_MEMORIES_SQL),
        ("count_issues_by_reason", COUNT_ISSUES_BY_REASON_SQL),
        ("latest_change_seq", LATEST_CHANGE_SEQ_SQL),
    ] {
        let plan = explain_plan(&store, sql, &[]);
        for line in &plan {
            let bare_scan = line.starts_with("SCAN ")
                && !line.contains("USING INDEX")
                && !line.contains("USING COVERING INDEX");
            assert!(!bare_scan, "{name}: bare table scan in {plan:?}");
        }
    }
    // `count_issues_by_reason` must also avoid TEMP B-TREE via `ix_ingest_issues_reason`.
    let issues_plan = explain_plan(&store, COUNT_ISSUES_BY_REASON_SQL, &[]);
    assert!(
        issues_plan.iter().all(|l| !l.contains("TEMP B-TREE")),
        "count_issues_by_reason must avoid TEMP B-TREE: {issues_plan:?}"
    );
}

#[test]
#[allow(clippy::too_many_lines)]
fn m4_sync_t3_parent_session_inherited_cycles_tombstones_and_zero_writes() {
    use siltbed_core::model::{Category, Stance};
    use siltbed_core::trust::WriteActor;

    use crate::{RememberOutcome, RememberRequest};

    let mut store = TruthStore::open_in_memory().unwrap();

    // Ingest P1 (ev-1), P2 (ev-2), and child C (ev-1, ev-2) with no transcript parent.
    for (sid, loc, keys) in [
        ("p1", "/l/p1.jsonl", vec!["k1"]),
        ("p2", "/l/p2.jsonl", vec!["k2"]),
        ("c", "/l/c.jsonl", vec!["k1", "k2"]),
    ] {
        let events: Vec<_> = keys
            .iter()
            .enumerate()
            .map(|(i, k)| {
                make_event(
                    "claude_code",
                    sid,
                    k,
                    i64::try_from(i).unwrap(),
                    &format!("msg {k}"),
                )
            })
            .collect();
        let batch = IngestBatch {
            provider: "claude_code".into(),
            locator: loc.into(),
            expected_cursor: None,
            next_cursor: make_cursor(10),
            fingerprint: None,
            parser_version: 1,
            author_rule_version: 1,
            file: None,
            reread: false,
            sessions: vec![make_session(sid)],
            events,
            issues: Vec::new(),
        };
        ingest(&mut store, &batch, 1_000);
    }

    let inherited_of_c = |store: &TruthStore| -> Vec<(String, i64)> {
        let cid = derive_session_id("claude_code", "c");
        let mut stmt = store
            .connection()
            .prepare(
                "SELECT e.dedupe_key, se.inherited
                 FROM session_events se JOIN events e ON e.id = se.event_id
                 WHERE se.session_id = ?1 ORDER BY e.dedupe_key",
            )
            .unwrap();
        stmt.query_map([cid.as_str()], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    };

    // 1. Set T3 parent C -> P1: k1 becomes inherited=1, k2=0; `session_ancestor_native_ids` stays empty.
    assert!(
        store
            .sync_t3_parent_session("claude_code", "c", Some("p1"))
            .unwrap()
    );
    assert_eq!(
        inherited_of_c(&store),
        vec![("k1".into(), 1), ("k2".into(), 0)]
    );
    assert_eq!(
        store
            .session_ancestor_native_ids("claude_code", "c")
            .unwrap(),
        Vec::<String>::new()
    );

    // Repeating same mapping is zero writes.
    let snap = (full_snapshot(&store), total_changes(&store));
    assert!(
        !store
            .sync_t3_parent_session("claude_code", "c", Some("p1"))
            .unwrap()
    );
    assert_eq!((full_snapshot(&store), total_changes(&store)), snap);

    // 2. Replace T3 parent C -> P2: k1 flips back to 0, k2 flips to 1.
    assert!(
        store
            .sync_t3_parent_session("claude_code", "c", Some("p2"))
            .unwrap()
    );
    assert_eq!(
        inherited_of_c(&store),
        vec![("k1".into(), 0), ("k2".into(), 1)]
    );

    // 3. Cycle rejection: P2 -> C must be ignored with zero writes.
    let snap_cycle = (full_snapshot(&store), total_changes(&store));
    assert!(
        !store
            .sync_t3_parent_session("claude_code", "p2", Some("c"))
            .unwrap()
    );
    assert_eq!((full_snapshot(&store), total_changes(&store)), snap_cycle);

    // 4. Revoke T3 parent C -> None: all inherited flags return to 0; repeating is zero writes.
    assert!(
        store
            .sync_t3_parent_session("claude_code", "c", None)
            .unwrap()
    );
    assert_eq!(
        inherited_of_c(&store),
        vec![("k1".into(), 0), ("k2".into(), 0)]
    );
    let snap_none = (full_snapshot(&store), total_changes(&store));
    assert!(
        !store
            .sync_t3_parent_session("claude_code", "c", None)
            .unwrap()
    );
    assert_eq!((full_snapshot(&store), total_changes(&store)), snap_none);

    // 5. Tombstoned parent ignored with zero writes; tombstoned session check works for Agent vs Human.
    let p1_sid = derive_session_id("claude_code", "p1");
    assert!(!store.is_session_tombstoned("claude_code", "p1").unwrap());
    assert!(matches!(
        store.purge(&PurgeTarget::Session(p1_sid), 2_000).unwrap(),
        PurgeOutcome::Purged(_)
    ));
    assert!(store.is_session_tombstoned("claude_code", "p1").unwrap());

    let snap_tomb = (full_snapshot(&store), total_changes(&store));
    assert!(
        !store
            .sync_t3_parent_session("claude_code", "c", Some("p1"))
            .unwrap()
    );
    assert_eq!((full_snapshot(&store), total_changes(&store)), snap_tomb);

    // Agent remember from tombstoned session returns RejectedPurged with zero writes; Human succeeds.
    let mut agent_req = RememberRequest {
        actor: WriteActor::Agent,
        scope: Scope::Global,
        project_id: None,
        origin_project_id: None,
        lifecycle: Lifecycle::Durable,
        topic_key: None,
        memory_id: None,
        expected_version: None,
        supersedes_memory_id: None,
        supersede_decision: None,
        category: Category::Fact,
        stance: Stance::Affirmed,
        title: "From purged session".into(),
        body: "Should be rejected for Agent".into(),
        reason: "test".into(),
        quote: None,
        unverified_quote: None,
        refs: Vec::new(),
        provider: Some("claude_code".into()),
        native_session_id: Some("p1".into()),
        git_branch: None,
        confidence: 1.0,
        valid_from: None,
        valid_to: None,
        expires_at: None,
        idempotency_key: None,
        allow_global_policy_override: false,
    };
    let snap_rem = (full_snapshot(&store), total_changes(&store));
    assert_eq!(
        store.remember(&agent_req, 2_100).unwrap(),
        RememberOutcome::RejectedPurged
    );
    assert_eq!((full_snapshot(&store), total_changes(&store)), snap_rem);

    agent_req.actor = WriteActor::Human;
    assert!(matches!(
        store.remember(&agent_req, 2_200).unwrap(),
        RememberOutcome::Written { .. }
    ));
}
