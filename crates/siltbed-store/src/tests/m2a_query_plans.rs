//! No operation on a few rows may read whole tables (§4 M2a). Verification queries are checked by
//! their plans; everything that ingestion, verification, and deletion run is checked by counting
//! the rows that SQLite stepped over in full scans.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use rusqlite::trace::{TraceEvent, TraceEventCodes};
use rusqlite::types::Value;
use rusqlite::{StatementStatus, params};
use siltbed_core::ids::{MemoryId, ProjectId, VersionId};
use siltbed_core::ingest::{IngestIssue, SourceCursor};
use siltbed_core::model::AuthorKind;

use super::m2a_boundaries::{batch, drain_verify, ingest, session_id, store_with_projects};
use super::m2a_ingest::{make_cursor, unwrap_resolved};
use super::{base_project_req, event_id, insert_event, insert_project, unwrap_written};
use crate::evidence::{
    BOUND_EVIDENCE_SQL, CANDIDATE_EVENTS_BY_PROJECT_SQL, CANDIDATE_EVENTS_WITH_SESSION_SQL,
    MESSAGE_HUMAN_TIME_RANGE_SQL, READINGS_BY_PROJECT_SQL, READINGS_WITH_SESSION_SQL,
    RETRY_EVIDENCE_SQL, RETRY_REFLECT_EVIDENCE_SQL,
};
use crate::projects::UNASSIGNED_SESSIONS_BY_CWD_SQL;
use crate::purge::{DELETE_SESSION_ISSUES_SQL, SESSION_HAS_TEXT_SQL};
use crate::verify::{
    HAS_UNVERIFIED_EVENT_CHANGES_SQL, IS_VERSION_EFFECTIVE_SQL, MEMORY_UPSERT_EVIDENCE_SQL,
    SWEEP_PENDING_SQL,
};
use crate::{
    ExcludeSession, IndexStore, IngestBatch, ProjectIdentity, PurgeOutcome, PurgeTarget,
    RecallOutcome, RecallProjectFilter, RecallRequest, TruthStore, count_events_sharing_text,
    recall,
};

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

#[allow(clippy::too_many_lines)]
fn verify_queries() -> Vec<(&'static str, &'static str, Vec<Value>)> {
    vec![
        (
            "verify_candidates_with_session",
            CANDIDATE_EVENTS_WITH_SESSION_SQL,
            vec![
                Value::Text("claude_code".into()),
                Value::Integer(0),
                Value::Integer(10_000),
                Value::Text("p1".into()),
                Value::Text("sess-1".into()),
            ],
        ),
        (
            "verify_readings_with_session",
            READINGS_WITH_SESSION_SQL,
            vec![
                Value::Text("claude_code".into()),
                Value::Text("dk-0".into()),
                Value::Text("sess-1".into()),
                Value::Text("p1".into()),
            ],
        ),
        (
            "verify_readings_by_project",
            READINGS_BY_PROJECT_SQL,
            vec![
                Value::Text("claude_code".into()),
                Value::Text("dk-0".into()),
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
            BOUND_EVIDENCE_SQL,
            vec![
                Value::Text("claude_code".into()),
                Value::Text("dk-0".into()),
            ],
        ),
        (
            "verify_message_human_time_range",
            MESSAGE_HUMAN_TIME_RANGE_SQL,
            vec![
                Value::Text("claude_code".into()),
                Value::Text("dk-0".into()),
            ],
        ),
        (
            "verify_events_time_window_retry",
            RETRY_EVIDENCE_SQL,
            vec![
                Value::Text("claude_code".into()),
                Value::Text("dk-0".into()),
                Value::Integer(0),
                Value::Integer(100_000),
                Value::Integer(10_000),
                Value::Integer(10_000),
            ],
        ),
        (
            "verify_events_time_window_retry_reflect",
            RETRY_REFLECT_EVIDENCE_SQL,
            vec![
                Value::Text("claude_code".into()),
                Value::Text("dk-0".into()),
                Value::Integer(0),
                Value::Integer(100_000),
                Value::Integer(10_000),
                Value::Integer(10_000),
            ],
        ),
        (
            "verify_memory_upsert_evidence",
            MEMORY_UPSERT_EVIDENCE_SQL,
            vec![Value::Text("m-0".into())],
        ),
        (
            "verify_is_version_effective",
            IS_VERSION_EFFECTIVE_SQL,
            vec![Value::Text("v-0".into())],
        ),
        (
            "verify_has_unverified_event_changes",
            HAS_UNVERIFIED_EVENT_CHANGES_SQL,
            vec![Value::Integer(0)],
        ),
        (
            "verify_sweep_pending",
            SWEEP_PENDING_SQL,
            vec![
                Value::Text(String::new()),
                Value::Integer(-1),
                Value::Integer(100),
            ],
        ),
        (
            "purge_delete_session_issues",
            DELETE_SESSION_ISSUES_SQL,
            vec![
                Value::Text("claude_code".into()),
                Value::Text("sess-1".into()),
            ],
        ),
        (
            "purge_session_has_text",
            SESSION_HAS_TEXT_SQL,
            vec![Value::Text("sess-1".into())],
        ),
    ]
}

#[test]
fn m2a_explain_query_plan_zero_full_table_scans_on_critical_queries() {
    let store = seed_m2a_plan_store();
    for (name, sql, binds) in verify_queries() {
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

/// The steps that each run of a statement took, by its SQL.
type Steps = Arc<Mutex<HashMap<String, Vec<i32>>>>;

fn count_steps(store: &mut TruthStore, what: StatementStatus) -> Steps {
    let steps = Steps::default();
    let seen = Arc::clone(&steps);
    let mut totals: HashMap<String, i32> = HashMap::new();
    let on_statement = move |event: TraceEvent<'_>| {
        let TraceEvent::Profile(statement, _) = event else {
            return;
        };
        // The counter of a cached statement keeps growing. A new statement starts from zero.
        let sql = statement.sql().into_owned();
        let total = statement.get_status(what);
        let before = totals.insert(sql.clone(), total).unwrap_or(0);
        let steps = if total < before {
            total
        } else {
            total - before
        };
        seen.lock().unwrap().entry(sql).or_default().push(steps);
    };
    store
        .connection_mut()
        .trace_v2(TraceEventCodes::SQLITE_TRACE_PROFILE, Some(on_statement))
        .unwrap();
    steps
}

fn remember_words(store: &mut TruthStore, project: &str, session: &str, words: &str) -> VersionId {
    let mut request = base_project_req(project, words, words);
    request.native_session_id = Some(session.into());
    request.quote = Some(words.into());
    unwrap_written(store.remember(&request, 2_000).unwrap()).1
}

/// A session of its own source, with two messages, an unreadable line, and a memory of each message.
fn add_session(store: &mut TruthStore, project: &str, session: &str) -> (IngestBatch, VersionId) {
    let keys = [format!("{session}-1"), format!("{session}-2")];
    let texts = keys
        .each_ref()
        .map(|key| format!("Always name {key} here."));
    let mut source = batch(
        &format!("/logs/{session}"),
        session,
        project,
        &[(&keys[0], &texts[0]), (&keys[1], &texts[1])],
    );
    source.issues.push(IngestIssue {
        native_session_id: session.into(),
        position: "5".into(),
        reason: "bad_line".into(),
        line_type: None,
        shape: None,
        byte_len: 3,
    });
    ingest(store, &source, 1_900);
    remember_words(store, project, session, &texts[0]);
    let version = remember_words(store, project, session, &texts[1]);
    (source, version)
}

#[test]
fn work_on_one_session_does_not_read_the_others() {
    const OTHERS: usize = 60;
    let mut store = store_with_projects(&["p1", "p2", "p3"]);
    for number in 0..OTHERS {
        add_session(&mut store, "p2", &format!("other-{number}"));
    }
    let scans = count_steps(&mut store, StatementStatus::FullscanStep);

    let (source, _version) = add_session(&mut store, "p1", "s1");
    let (_, other_version) = add_session(&mut store, "p1", "s2");
    add_session(&mut store, "p3", "s3");
    let report = drain_verify(&mut store, 2_100);
    assert!(report.processed > 0);
    let ver_report = store
        .verify_written_version(&other_version, 2_101)
        .unwrap()
        .expect("no unverified events after drain_verify");
    assert!(ver_report.processed > 0);

    // The session reads a message differently, and then again; another one repeats it.
    let mut cursor: SourceCursor = source.next_cursor.clone();
    for (parser_version, text) in [(2, "Always name s1-1 there."), (3, "Never name it.")] {
        let mut again = source.clone();
        again.parser_version = parser_version;
        for event in &mut again.events {
            event.parser_version = parser_version;
        }
        again.events[0].text = text.into();
        again.expected_cursor = Some(cursor);
        again.next_cursor = make_cursor(10 + u64::try_from(parser_version).unwrap());
        cursor = again.next_cursor.clone();
        assert_eq!(ingest(&mut store, &again, 2_200).events_updated, 1);
    }
    let mut fork = batch("/logs/fork", "fork", "p1", &[("s1-1", "Never name it.")]);
    fork.sessions[0].parent_native_session_id = Some("s1".into());
    ingest(&mut store, &fork, 2_300);

    let memory = store
        .connection()
        .query_row(
            "SELECT memory_id FROM memory_versions WHERE id = ?1",
            [other_version.as_str()],
            |r| r.get::<_, String>(0),
        )
        .unwrap();
    for target in [
        PurgeTarget::Memory(MemoryId::from_raw(memory)),
        PurgeTarget::Event(event_id(&store, "s1-2")),
        PurgeTarget::Session(session_id("s2")),
        PurgeTarget::Project(ProjectId::from_raw("p1")),
    ] {
        store.plan_purge(&target).unwrap();
        let outcome = store.purge(&target, 3_000).unwrap();
        assert!(matches!(outcome, PurgeOutcome::Purged(_)), "{target:?}");
    }

    let scans = scans.lock().unwrap();
    assert!(scans.len() > 60, "only {} statements ran", scans.len());
    let too_many = i32::try_from(OTHERS / 2).unwrap();
    let read_too_much: Vec<_> = scans
        .iter()
        .filter(|(_, runs)| runs.iter().any(|rows| *rows > too_many))
        .collect();
    assert!(read_too_much.is_empty(), "{read_too_much:#?}");
}

/// Requests with and without words, and how many results each has if a message that is read in many
/// ways by sessions of two projects is all there is besides the message `other`.
fn requests_for_a_message_read_in_many_ways() -> Vec<(RecallRequest, usize)> {
    let only_first_project = RecallRequest {
        projects: RecallProjectFilter::Only(ProjectId::from_raw("p1")),
        ..RecallRequest::default()
    };
    let without_session = |session: &str| RecallRequest {
        exclude_session: Some(ExcludeSession {
            provider: "claude_code".into(),
            native_session_id: session.into(),
        }),
        ..RecallRequest::default()
    };
    let requests = [
        (RecallRequest::default(), 2),
        (only_first_project, 2),
        (without_session("s0"), 1),
        (without_session("other"), 1),
    ];
    let with_words = requests.clone().map(|(request, results)| {
        let queries = vec!["read".into()];
        (RecallRequest { queries, ..request }, results)
    });
    requests.into_iter().chain(with_words).collect()
}

/// A message that `ways` sessions of two projects read differently, and all at the same time or
/// one after the other, besides another message.
fn store_with_ways_to_read_a_message(ways: usize, at_once: bool) -> TruthStore {
    let mut store = store_with_projects(&["p1", "p2"]);
    let other = batch("/logs/other", "other", "p1", &[("other", "not read as")]);
    ingest(&mut store, &other, 1_900);
    for number in 0..ways {
        let session = format!("s{number}");
        let text = format!("read as {number}");
        let project = if number < ways / 2 { "p1" } else { "p2" };
        let mut source = batch(
            &format!("/logs/{session}"),
            &session,
            project,
            &[("k", &text)],
        );
        source.events[0].occurred_at = None;
        let later = if at_once { 0 } else { number };
        ingest(&mut store, &source, 2_000 + i64::try_from(later).unwrap());
    }
    store
}

/// All steps since this was last asked.
fn take_total(steps: &Steps) -> i64 {
    let runs = std::mem::take(&mut *steps.lock().unwrap());
    runs.values().flatten().copied().map(i64::from).sum()
}

/// All steps that it takes to find and to delete a message, by the ways to read it.
fn steps_for_ways_to_read_a_message(ways: usize, at_once: bool) -> Vec<i64> {
    let mut store = store_with_ways_to_read_a_message(ways, at_once);
    let mut index = IndexStore::open_in_memory(&store.identity().unwrap()).unwrap();
    index.rebuild(&store).unwrap();
    let steps = count_steps(&mut store, StatementStatus::VmStep);

    let mut taken = Vec::new();
    for (request, results) in requests_for_a_message_read_in_many_ways() {
        let RecallOutcome::Ok(found) = recall(&store, &index, &request, 9_000).unwrap() else {
            panic!("{request:?}");
        };
        assert_eq!(found.hits.len(), results, "{request:?}");
        taken.push(take_total(&steps));
    }
    for (project, deleted) in [("p1", ways + 1), ("p2", 0)] {
        let outcome = store.purge(&PurgeTarget::Project(ProjectId::from_raw(project)), 9_000);
        let Ok(PurgeOutcome::Purged(report)) = outcome else {
            panic!("{outcome:?}");
        };
        assert_eq!(report.events_deleted, deleted);
    }
    taken.push(take_total(&steps));
    taken
}

#[test]
fn work_on_a_message_grows_no_faster_than_the_ways_to_read_it() {
    for at_once in [false, true] {
        let few = steps_for_ways_to_read_a_message(50, at_once);
        let many = steps_for_ways_to_read_a_message(200, at_once);
        let grew_faster = few.iter().zip(&many).any(|(few, many)| *many >= few * 6);
        assert!(!grew_faster, "at once: {at_once}, {few:?} became {many:?}");
    }
}

/// All steps that it takes to find the messages of one session of a project with `sessions` others.
fn steps_among_sessions(sessions: usize) -> [i64; 2] {
    let mut store = store_with_projects(&["p1"]);
    let texts = [0; 40].map(|_| "read this");
    let keys: Vec<String> = (0..texts.len()).map(|n| format!("k{n}")).collect();
    let messages: Vec<(&str, &str)> = keys.iter().map(String::as_str).zip(texts).collect();
    ingest(&mut store, &batch("/logs/s", "s", "p1", &messages), 2_000);
    for number in 0..sessions {
        let session = format!("empty-{number}");
        let source = batch(&format!("/logs/{session}"), &session, "p1", &[]);
        ingest(&mut store, &source, 2_000);
    }
    let mut index = IndexStore::open_in_memory(&store.identity().unwrap()).unwrap();
    index.rebuild(&store).unwrap();
    let steps = count_steps(&mut store, StatementStatus::VmStep);
    [vec![], vec!["read".to_string()]].map(|queries| {
        let request = RecallRequest {
            queries,
            projects: RecallProjectFilter::Only(ProjectId::from_raw("p1")),
            ..RecallRequest::default()
        };
        let found = recall(&store, &index, &request, 9_000).unwrap();
        assert!(matches!(found, RecallOutcome::Ok(found) if found.hits.len() == 20));
        take_total(&steps)
    })
}

#[test]
fn finding_a_message_does_not_read_the_other_sessions_of_its_project() {
    let few = steps_among_sessions(10);
    let many = steps_among_sessions(100);
    assert_eq!(few, many);
}

/// How many statements and steps it takes to list the latest messages, if all but 40 are in one
/// session, which is `hundreds` of messages long and either older or newer than the others.
fn work_to_list(hundreds: usize, is_newer: bool, is_left_out: bool) -> (usize, i64) {
    let mut store = store_with_projects(&["p1"]);
    let short = (0, "short", 40, 1_800);
    let long = (0..hundreds).map(|n| (n, "long", 100, if is_newer { 1_900 } else { 1_700 }));
    for (part, session, messages, occurred_at) in std::iter::once(short).chain(long) {
        let keys: Vec<String> = (0..messages)
            .map(|n| format!("{session}-{part}-{n}"))
            .collect();
        let messages: Vec<(&str, &str)> = keys.iter().map(|key| (key.as_str(), "x")).collect();
        let locator = format!("/logs/{session}-{part}");
        let mut source = batch(&locator, session, "p1", &messages);
        for event in &mut source.events {
            event.occurred_at = Some(occurred_at);
        }
        ingest(&mut store, &source, 2_000);
    }
    let index = IndexStore::open_in_memory(&store.identity().unwrap()).unwrap();
    let steps = count_steps(&mut store, StatementStatus::VmStep);
    let request = RecallRequest {
        exclude_session: is_left_out.then(|| ExcludeSession {
            provider: "claude_code".into(),
            native_session_id: "long".into(),
        }),
        ..RecallRequest::default()
    };
    let found = recall(&store, &index, &request, 9_000).unwrap();
    assert!(matches!(found, RecallOutcome::Ok(found) if found.hits.len() == request.limit));
    let statements = steps.lock().unwrap().values().map(Vec::len).sum();
    (statements, take_total(&steps))
}

#[test]
fn listing_the_latest_messages_does_not_read_what_comes_after_them() {
    for is_left_out in [false, true] {
        let few = work_to_list(1, false, is_left_out);
        let many = work_to_list(4, false, is_left_out);
        assert_eq!(few, many, "left out: {is_left_out}");
    }
}

#[test]
fn a_message_that_is_left_out_is_only_looked_up_in_its_session() {
    let (few, _) = work_to_list(1, true, true);
    let (many, _) = work_to_list(4, true, true);
    assert_eq!(many - few, 300);
}

#[test]
fn a_message_read_in_too_many_ways_is_not_read_to_count_what_repeats_it() {
    let steps = [250, 500].map(|ways| {
        let mut store = store_with_ways_to_read_a_message(ways, true);
        let steps = count_steps(&mut store, StatementStatus::VmStep);
        let target = PurgeTarget::Session(session_id("s0"));
        assert_eq!(count_events_sharing_text(&store, &target).unwrap(), None);
        take_total(&steps)
    });
    assert_eq!(steps[0], steps[1]);
}

#[test]
fn verify_query_plans_never_use_project_sessions_index() {
    let store = seed_m2a_plan_store();
    for (name, sql, binds) in verify_queries() {
        let plan = explain_plan(&store, sql, &binds);
        assert!(
            !plan.iter().any(|line| line.contains("ix_sessions_project")),
            "{name} unexpectedly used ix_sessions_project:\n  {plan:?}"
        );
    }
}

struct VerifyScalingSteps {
    known_single: i64,
    unknown_single: i64,
    first_all: i64,
    repeat_all: i64,
}

fn measure_verify_scaling_steps(n: usize) -> VerifyScalingSteps {
    let words = "Always use the official style guide";

    // 1. Single known-session and unknown-session memory verified against N readings differing
    // only in vendor_meta.
    let (known_single, unknown_single) = {
        let mut store = store_with_projects(&["p1"]);
        for i in 0..n {
            let session = format!("s{i}");
            let mut source = batch(&format!("/log{i}"), &session, "p1", &[("k", words)]);
            source.events[0].vendor_meta = serde_json::json!({"n": i});
            ingest(&mut store, &source, 1_900);
        }
        let known_version = remember_words(&mut store, "p1", "s0", words);
        let mut unknown_req = base_project_req("p1", "Unknown session", words);
        unknown_req.native_session_id = None;
        unknown_req.quote = Some(words.into());
        let unknown_version = unwrap_written(store.remember(&unknown_req, 2_001).unwrap()).1;
        // Advance `verified_seq` past the initial seed events before timing single-version calls.
        let _ = drain_verify(&mut store, 2_050);

        // Remember two fresh versions between rounds to measure single-version verification directly.
        let mut known_req2 = base_project_req("p1", "Known fresh", words);
        known_req2.native_session_id = Some("s0".into());
        known_req2.quote = Some(words.into());
        let known_v2 = unwrap_written(store.remember(&known_req2, 2_060).unwrap()).1;
        let mut unknown_req2 = base_project_req("p1", "Unknown fresh", words);
        unknown_req2.native_session_id = None;
        unknown_req2.quote = Some(words.into());
        let unknown_v2 = unwrap_written(store.remember(&unknown_req2, 2_061).unwrap()).1;
        let _ = (known_version, unknown_version);

        let steps = count_steps(&mut store, StatementStatus::VmStep);
        let report = store
            .verify_written_version(&known_v2, 2_100)
            .unwrap()
            .unwrap();
        assert_eq!(report.promoted, 1);
        let known_steps = take_total(&steps);

        let report = store
            .verify_written_version(&unknown_v2, 2_101)
            .unwrap()
            .unwrap();
        assert_eq!(report.promoted, 1);
        let unknown_steps = take_total(&steps);
        (known_steps, unknown_steps)
    };

    // 2. N memories (one per session), first and repeated verification of all of them.
    let mut store = store_with_projects(&["p1"]);
    let mut first_batch = None;
    for i in 0..n {
        let session = format!("s{i}");
        let mut source = batch(&format!("/log{i}"), &session, "p1", &[("k", words)]);
        source.events[0].vendor_meta = serde_json::json!({"n": i});
        source.sessions[0].title = None;
        source.sessions[0].vendor_meta = None;
        ingest(&mut store, &source, 1_900);
        if first_batch.is_none() {
            first_batch = Some(source);
        }
        remember_words(&mut store, "p1", &session, words);
    }
    let steps = count_steps(&mut store, StatementStatus::VmStep);
    let first = drain_verify(&mut store, 2_100);
    assert_eq!(first.promoted, n);
    let first_all = take_total(&steps);

    // Update only `vendor_meta` on s0 so `verify_changed_events` re-verifies all N matched rows.
    let mut meta_change = first_batch.unwrap();
    meta_change.expected_cursor = Some(meta_change.next_cursor.clone());
    meta_change.next_cursor.byte_offset += 10;
    meta_change.parser_version = 2;
    meta_change.events[0].parser_version = 2;
    meta_change.events[0].vendor_meta = serde_json::json!({"n": 99_999});
    ingest(&mut store, &meta_change, 2_150);
    let _ = take_total(&steps);

    let repeat = drain_verify(&mut store, 2_200);
    assert_eq!(repeat.still_valid, n);
    // Repeat verification of still-valid bindings must skip candidate search entirely (§3.9).
    {
        let ran = steps.lock().unwrap();
        let searched_candidates = ran.keys().any(|sql| {
            let trimmed = sql.trim();
            trimmed == CANDIDATE_EVENTS_WITH_SESSION_SQL.trim()
                || trimmed == CANDIDATE_EVENTS_BY_PROJECT_SQL.trim()
        });
        assert!(
            !searched_candidates,
            "repeat verification unexpectedly searched candidate events"
        );
    }
    let repeat_all = take_total(&steps);

    VerifyScalingSteps {
        known_single,
        unknown_single,
        first_all,
        repeat_all,
    }
}

#[test]
fn verify_steps_scale_with_readings_for_single_and_all_memories() {
    let at_100 = measure_verify_scaling_steps(100);
    let at_200 = measure_verify_scaling_steps(200);
    assert!(
        at_200.known_single * 10 <= at_100.known_single * 25,
        "single known-session VmStep grew more than 2.5x from 100 to 200: {} -> {}",
        at_100.known_single,
        at_200.known_single
    );
    assert!(
        at_200.unknown_single * 10 <= at_100.unknown_single * 25,
        "single unknown-session VmStep grew more than 2.5x from 100 to 200: {} -> {}",
        at_100.unknown_single,
        at_200.unknown_single
    );
    assert!(
        at_200.first_all <= at_100.first_all * 5,
        "first all-memories VmStep grew more than 5x from 100 to 200: {} -> {}",
        at_100.first_all,
        at_200.first_all
    );
    assert!(
        at_200.repeat_all <= at_100.repeat_all * 5,
        "repeat all-memories VmStep grew more than 5x from 100 to 200: {} -> {}",
        at_100.repeat_all,
        at_200.repeat_all
    );
}

#[test]
fn queries_reading_event_text_never_use_temp_btree_sort() {
    let store = seed_m2a_plan_store();
    let search_one_event = crate::search::lookup_sql()[1].clone();
    let text_queries: [(&str, &str, Vec<Value>); 9] = [
        (
            "readings_with_session",
            READINGS_WITH_SESSION_SQL,
            vec![
                Value::Text("claude_code".into()),
                Value::Text("dk-0".into()),
                Value::Text("sess-1".into()),
                Value::Text("p1".into()),
            ],
        ),
        (
            "readings_by_project",
            READINGS_BY_PROJECT_SQL,
            vec![
                Value::Text("claude_code".into()),
                Value::Text("dk-0".into()),
                Value::Text("p1".into()),
            ],
        ),
        (
            "candidates_with_session",
            CANDIDATE_EVENTS_WITH_SESSION_SQL,
            vec![
                Value::Text("claude_code".into()),
                Value::Integer(0),
                Value::Integer(10_000),
                Value::Text("p1".into()),
                Value::Text("sess-1".into()),
            ],
        ),
        (
            "candidates_by_project",
            CANDIDATE_EVENTS_BY_PROJECT_SQL,
            vec![
                Value::Text("claude_code".into()),
                Value::Integer(0),
                Value::Integer(10_000),
                Value::Text("p1".into()),
            ],
        ),
        (
            "purge_event_text_by_id",
            "SELECT text FROM events WHERE id = ?1",
            vec![Value::Text("ev-0".into())],
        ),
        (
            "index_render_event_by_id",
            "SELECT provider, author_kind, text, actions, occurred_at, recorded_at FROM events WHERE id = ?1",
            vec![Value::Text("ev-0".into())],
        ),
        (
            "search_sharing_all_events",
            "SELECT id, text, provider, dedupe_key FROM events",
            vec![],
        ),
        (
            "search_one_event_by_id",
            search_one_event.as_str(),
            vec![
                Value::Null,
                Value::Integer(0),
                Value::Integer(10_000),
                Value::Integer(10_000),
                Value::Null,
                Value::Text("ev-0".into()),
            ],
        ),
        (
            "queries_verbatim_evidence_join",
            "SELECT ev.text FROM memory_evidence e JOIN events ev ON ev.id = e.event_id WHERE e.version_id = ?1 ORDER BY e.ord ASC",
            vec![Value::Text("v-0".into())],
        ),
    ];
    for (name, sql, binds) in text_queries {
        let plan = explain_plan(&store, sql, &binds);
        assert!(
            !plan.iter().any(|line| line.contains("USE TEMP B-TREE")),
            "{name} unexpectedly used temp B-tree sort:\n  {plan:?}"
        );
    }
}

#[test]
#[allow(unsafe_code)]
fn readings_and_candidates_memory_highwater_stays_bounded_with_large_duplicate_text() {
    // SQLite counts the memory of the whole process, so other tests must not run in it.
    const IS_ALONE: &str = "SILTBED_TEST_IS_ALONE";
    if std::env::var_os(IS_ALONE).is_none() {
        let this_test = std::thread::current().name().unwrap().to_string();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([this_test.as_str(), "--exact", "--test-threads=2"])
            .env(IS_ALONE, "1")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success(), "{stdout}");
        assert!(stdout.contains("1 passed"), "{stdout}");
        return;
    }

    let phrase = "Always keep SQLite sorting memory bounded.";
    let body = format!("{}. {phrase}", "a".repeat(128 * 1024));
    let mut peaks_readings = Vec::new();
    let mut peaks_candidates = Vec::new();

    for n in [40usize, 80, 160] {
        let mut store = store_with_projects(&["p1"]);
        for i in 0..n {
            let mut source = batch(&format!("/a{i}"), &format!("s{i}"), "p1", &[("k", &body)]);
            source.events[0].vendor_meta = serde_json::json!({"i": i});
            ingest(&mut store, &source, 1_900);
        }
        for (sql, args, out) in [
            (
                READINGS_BY_PROJECT_SQL,
                params!["claude_code", "k", "p1"],
                &mut peaks_readings,
            ),
            (
                CANDIDATE_EVENTS_BY_PROJECT_SQL,
                params!["claude_code", 0i64, 3_000i64, "p1"],
                &mut peaks_candidates,
            ),
        ] {
            let mut stmt = store.connection().prepare(sql).unwrap();
            let base = unsafe { rusqlite::ffi::sqlite3_memory_used() };
            unsafe { rusqlite::ffi::sqlite3_memory_highwater(1) };
            let mut rows = stmt.query(args).unwrap();
            let mut seen = 0usize;
            while rows.next().unwrap().is_some() {
                seen += 1;
            }
            assert_eq!(seen, n);
            let high = unsafe { rusqlite::ffi::sqlite3_memory_highwater(0) };
            out.push(high - base);
        }
    }

    // Without temp B-tree sorting, peak memory stays ~1-2x single row (~148 KiB) rather than
    // scaling linearly to 24+ MiB at n=160.
    assert!(
        peaks_readings[2] < 1024 * 1024 && peaks_readings[2] <= peaks_readings[0] * 2,
        "READINGS_BY_PROJECT_SQL memory highwater grew with reading count: {peaks_readings:?}"
    );
    assert!(
        peaks_candidates[2] < 1024 * 1024 && peaks_candidates[2] <= peaks_candidates[0] * 2,
        "CANDIDATE_EVENTS_BY_PROJECT_SQL memory highwater grew with reading count: {peaks_candidates:?}"
    );
}

#[test]
#[allow(clippy::too_many_lines)]
fn purge_session_and_project_issues_do_not_enumerate_unrelated_sources() {
    let mut single_issue_steps = Vec::new();
    let mut single_total_steps = Vec::new();
    let mut has_text_steps = Vec::new();
    let mut project_issue_steps = Vec::new();
    let mut project_total_steps = Vec::new();

    for n in [100usize, 200, 400, 800] {
        // 1. Delete one session (and check `SESSION_HAS_TEXT_SQL`) among `n` unrelated sources.
        {
            let mut store = store_with_projects(&["p1"]);
            for i in 0..n {
                let id = format!("s{i}");
                let mut b = if i == 0 {
                    let mut b0 = batch(
                        &format!("/a{i}"),
                        &id,
                        "p1",
                        &[("k0", "Session zero text.")],
                    );
                    b0.sessions[0].title = None;
                    b0.sessions[0].vendor_meta = None;
                    b0
                } else {
                    batch(&format!("/a{i}"), &id, "p1", &[])
                };
                b.issues.push(IngestIssue {
                    native_session_id: id,
                    position: "5".into(),
                    reason: "bad_line".into(),
                    line_type: None,
                    shape: None,
                    byte_len: 3,
                });
                ingest(&mut store, &b, 1_900);
            }
            let steps = count_steps(&mut store, StatementStatus::VmStep);
            let plan = store
                .plan_purge(&PurgeTarget::Event(event_id(&store, "k0")))
                .unwrap();
            assert!(
                matches!(plan, crate::PurgePlanOutcome::Planned(p) if p.sessions_to_scrub_text == 1)
            );
            let text_check: i64 = steps
                .lock()
                .unwrap()
                .iter()
                .filter(|(sql, _)| sql.trim() == SESSION_HAS_TEXT_SQL.trim())
                .flat_map(|(_, runs)| runs.iter().copied().map(i64::from))
                .sum();
            has_text_steps.push(text_check);
            let _ = take_total(&steps);

            let PurgeOutcome::Purged(report) = store
                .purge(&PurgeTarget::Session(session_id("s0")), 3_000)
                .unwrap()
            else {
                panic!("expected purge");
            };
            assert_eq!(report.issues_deleted, 1);
            let issue_steps: i64 = steps
                .lock()
                .unwrap()
                .iter()
                .filter(|(sql, _)| sql.contains("DELETE FROM ingest_issues"))
                .flat_map(|(_, runs)| runs.iter().copied().map(i64::from))
                .sum();
            single_issue_steps.push(issue_steps);
            single_total_steps.push(take_total(&steps));
        }

        // 2. Delete the entire project containing `n` sessions/sources/issues -> linear total steps.
        {
            let mut store = store_with_projects(&["p1"]);
            for i in 0..n {
                let id = format!("s{i}");
                let mut b = batch(&format!("/a{i}"), &id, "p1", &[]);
                b.issues.push(IngestIssue {
                    native_session_id: id,
                    position: "5".into(),
                    reason: "bad_line".into(),
                    line_type: None,
                    shape: None,
                    byte_len: 3,
                });
                ingest(&mut store, &b, 1_900);
            }
            let steps = count_steps(&mut store, StatementStatus::VmStep);
            let PurgeOutcome::Purged(report) = store
                .purge(&PurgeTarget::Project(ProjectId::from_raw("p1")), 3_000)
                .unwrap()
            else {
                panic!("expected purge");
            };
            assert_eq!(report.issues_deleted, n);
            let issue_steps: i64 = steps
                .lock()
                .unwrap()
                .iter()
                .filter(|(sql, _)| sql.contains("DELETE FROM ingest_issues"))
                .flat_map(|(_, runs)| runs.iter().copied().map(i64::from))
                .sum();
            project_issue_steps.push(issue_steps);
            project_total_steps.push(take_total(&steps));
        }
    }

    // Deleting one session and checking `SESSION_HAS_TEXT_SQL` must not grow with unrelated sources.
    assert!(
        has_text_steps[0] > 0,
        "expected SESSION_HAS_TEXT_SQL to run"
    );
    assert_eq!(
        has_text_steps[0], has_text_steps[3],
        "SESSION_HAS_TEXT_SQL steps grew with unrelated sources: {has_text_steps:?}"
    );
    assert_eq!(
        single_issue_steps[0], single_issue_steps[3],
        "single-session issue delete steps grew with unrelated sources: {single_issue_steps:?}"
    );
    assert!(
        single_total_steps[3] * 10 <= single_total_steps[0] * 12,
        "single-session total purge steps grew with unrelated sources: {single_total_steps:?}"
    );

    // Deleting a project with N sessions must scale linearly (800 vs 400 <= 2.3x).
    assert!(
        project_issue_steps[3] * 10 <= project_issue_steps[2] * 23,
        "project issue delete steps grew super-linearly: {project_issue_steps:?}"
    );
    assert!(
        project_total_steps[3] * 10 <= project_total_steps[2] * 23,
        "project total purge steps grew super-linearly: {project_total_steps:?}"
    );
}

#[test]
fn paged_verify_scaling_stays_bounded_by_readings_times_evidence() {
    use std::sync::atomic::{AtomicU64, Ordering};

    let words = "Always use the official style guide";
    let mut ksteps_by_n = Vec::new();
    for n in [100usize, 200, 400, 800] {
        let mut store = store_with_projects(&["p1"]);
        let mut first_batch = None;
        for i in 0..n {
            let id = format!("s{i}");
            let mut b = batch(&format!("/a{i}"), &id, "p1", &[("k", words)]);
            b.events[0].vendor_meta = serde_json::json!({"i": i});
            ingest(&mut store, &b, 1_900);
            if first_batch.is_none() {
                first_batch = Some(b);
            }
            remember_words(&mut store, "p1", &id, words);
        }
        assert_eq!(drain_verify(&mut store, 2_100).promoted, n);

        // Trigger a fresh round of `verify_changed_events` (pages of 100) on all N matched rows.
        let mut touched = first_batch.unwrap();
        touched.expected_cursor = Some(touched.next_cursor.clone());
        touched.next_cursor.byte_offset += 10;
        touched.parser_version = 2;
        touched.events[0].parser_version = 2;
        touched.events[0].vendor_meta = serde_json::json!({"i": 99_999});
        ingest(&mut store, &touched, 2_150);

        let units = Arc::new(AtomicU64::new(0));
        let handle = Arc::clone(&units);
        let _ = store.connection_mut().progress_handler(
            1_000,
            Some(move || {
                handle.fetch_add(1, Ordering::Relaxed);
                false
            }),
        );
        let mut count = 0usize;
        let mut pages = 0usize;
        loop {
            pages += 1;
            let progress = store.verify_changed_events(2_200).unwrap();
            count += progress.report.still_valid;
            if !progress.more {
                break;
            }
        }
        assert_eq!(count, n);
        assert!(
            pages >= n / 100,
            "expected real 100-row paging, got {pages}"
        );
        ksteps_by_n.push(units.load(Ordering::Relaxed));
    }
    // 800 vs 400 has 2x readings * 2x evidence = 4x ideal; allow <= 4.6x.
    assert!(
        ksteps_by_n[3] * 10 <= ksteps_by_n[2] * 46,
        "paged verification ksteps grew faster than 4.6x from 400 to 800: {ksteps_by_n:?}"
    );
}

#[test]
fn distinct_text_readings_stamp_inputs_grow_linearly() {
    let phrase = "Always keep every distinct reading linear.";
    let mut first_bind_stats = Vec::new();
    let mut lookup_stats = Vec::new();
    let mut refresh_stats = Vec::new();

    for n in [100usize, 200, 400, 800, 1_600] {
        let mut store = store_with_projects(&["p1"]);
        for i in 0..n {
            let b = batch(
                &format!("/a{i}"),
                &format!("s{i}"),
                "p1",
                &[("k", &format!("Note {i:04}. {phrase}"))],
            );
            ingest(&mut store, &b, 1_900);
        }
        // Finish the ingestion round first so `verify_written_version` runs immediately.
        let _ = drain_verify(&mut store, 1_950);

        let mut req = base_project_req("p1", "Distinct readings", phrase);
        req.native_session_id = None;
        req.quote = Some(phrase.into());
        let (_, vid, _) = unwrap_written(store.remember(&req, 2_000).unwrap());

        // 1. First binding.
        let _ = crate::evidence::take_stamp_set_call_stats();
        let report = store
            .verify_written_version(&vid, 2_100)
            .unwrap()
            .expect("no unverified events pending");
        assert_eq!(report.promoted, 1);
        let first = crate::evidence::take_stamp_set_call_stats();
        assert_eq!(first.from_stamps_calls, 1, "n={n}: first bind {first:?}");
        assert_eq!(
            first.from_stamps_total_inputs, n,
            "n={n}: first bind {first:?}"
        );
        assert_eq!(first.stamp_for_calls, 1, "n={n}: first bind {first:?}");
        first_bind_stats.push(first);

        // 2. Lookup existing binding (`StillValid`).
        let _ = crate::evidence::take_stamp_set_call_stats();
        let report = store
            .verify_written_version(&vid, 2_101)
            .unwrap()
            .expect("no unverified events pending");
        assert_eq!(report.still_valid, 1);
        let lookup = crate::evidence::take_stamp_set_call_stats();
        assert_eq!(lookup.from_stamps_calls, 1, "n={n}: lookup {lookup:?}");
        assert_eq!(
            lookup.from_stamps_total_inputs, n,
            "n={n}: lookup {lookup:?}"
        );
        assert!(
            lookup.stamp_for_calls >= 1 && lookup.stamp_for_calls <= n,
            "n={n}: lookup {lookup:?}"
        );
        lookup_stats.push(lookup);

        // 3. Refresh after stamp changes (`StampChangedStillValid`):
        // adding one more distinct reading forces `reading_matching_stamp` to scan all N + 1
        // readings before `put_to_gate` computes the new stamp once.
        let extra = batch(
            "/a-extra",
            "s-extra",
            "p1",
            &[("k", &format!("Note extra. {phrase}"))],
        );
        ingest(&mut store, &extra, 2_150);
        let _ = crate::evidence::take_stamp_set_call_stats();
        let refreshed = drain_verify(&mut store, 2_200);
        assert_eq!((refreshed.refreshed, refreshed.revoked), (1, 0));
        let refresh = crate::evidence::take_stamp_set_call_stats();
        assert_eq!(refresh.from_stamps_calls, 1, "n={n}: refresh {refresh:?}");
        assert_eq!(
            refresh.from_stamps_total_inputs,
            n + 1,
            "n={n}: refresh {refresh:?}"
        );
        assert_eq!(refresh.stamp_for_calls, n + 2, "n={n}: refresh {refresh:?}");
        refresh_stats.push(refresh);
    }

    // Linear scaling across 800 -> 1600 (<= 2.3x) for all three scenarios.
    for (label, series) in [
        ("first_bind", &first_bind_stats),
        ("lookup", &lookup_stats),
        ("refresh", &refresh_stats),
    ] {
        assert!(
            series[4].from_stamps_total_inputs * 10 <= series[3].from_stamps_total_inputs * 23,
            "{label}: from_stamps_total_inputs grew super-linearly: {series:?}"
        );
        assert!(
            series[4].stamp_for_calls * 10 <= series[3].stamp_for_calls * 23,
            "{label}: stamp_for_calls grew super-linearly: {series:?}"
        );
    }
}

#[test]
fn has_unverified_event_changes_uses_partial_index_and_stays_constant_on_memory_writes() {
    let mut store = store_with_projects(&["p1"]);
    let _ = drain_verify(&mut store, 1_900);

    let plan = explain_plan(
        &store,
        HAS_UNVERIFIED_EVENT_CHANGES_SQL,
        &[Value::Integer(0)],
    );
    assert!(
        plan.iter()
            .any(|line| line.contains("ix_change_log_event_upserts")),
        "HAS_UNVERIFIED_EVENT_CHANGES_SQL must use ix_change_log_event_upserts, got: {plan:?}"
    );

    let steps = count_steps(&mut store, StatementStatus::VmStep);
    let mut checkpoints = Vec::new();
    for i in 1..=1_600 {
        let req = base_project_req("p1", &format!("Memory {i}"), "Body without event changes.");
        let (_, vid, _) = unwrap_written(store.remember(&req, 2_000 + i).unwrap());
        let report = store
            .verify_written_version(&vid, 2_000 + i)
            .unwrap()
            .expect("round is verified and no event/upsert exists");
        assert_eq!(report.processed, 0);
        if [100, 200, 400, 800, 1_600].contains(&i) {
            let totals = steps.lock().unwrap();
            let runs = totals
                .get(HAS_UNVERIFIED_EVENT_CHANGES_SQL)
                .or_else(|| totals.get(HAS_UNVERIFIED_EVENT_CHANGES_SQL.trim()))
                .expect("HAS_UNVERIFIED_EVENT_CHANGES_SQL must have executed");
            checkpoints.push(*runs.last().unwrap());
        }
    }
    assert_eq!(
        checkpoints[0], checkpoints[4],
        "HAS_UNVERIFIED_EVENT_CHANGES_SQL VM steps grew across 1600 memory writes: {checkpoints:?}"
    );
}

#[test]
fn first_verify_many_readings_across_segments_scales_linearly() {
    let words = "Always use the official style guide";

    for (evidence_count, sizes) in [
        (1usize, &[100usize, 200, 400, 800, 1_600][..]),
        (2usize, &[100usize, 200, 400, 800, 1_600][..]),
        (100usize, &[100usize, 200, 400, 800][..]),
    ] {
        let mut steps_by_n = Vec::new();
        for &n in sizes {
            let mut store = store_with_projects(&["p1"]);
            for i in 0..n {
                let mut b = batch(&format!("/a{i}"), &format!("s{i}"), "p1", &[("k", words)]);
                b.events[0].vendor_meta = serde_json::json!({"i": i});
                ingest(&mut store, &b, 1_900);
            }
            for e in 0..evidence_count {
                let mut req = base_project_req("p1", &format!("Rule {e}"), words);
                req.native_session_id = None;
                req.quote = Some(words.into());
                unwrap_written(
                    store
                        .remember(&req, 2_000 + i64::try_from(e).unwrap())
                        .unwrap(),
                );
            }

            let steps = count_steps(&mut store, StatementStatus::VmStep);
            let report = drain_verify(&mut store, 2_100);
            assert_eq!(
                report.processed, evidence_count,
                "evidence_count={evidence_count} n={n}: each evidence row must be processed once, not once per 200-event segment"
            );
            assert_eq!(
                report.promoted, evidence_count,
                "evidence_count={evidence_count} n={n}"
            );
            steps_by_n.push(take_total(&steps));
        }
        let last = steps_by_n.len() - 1;
        assert!(
            steps_by_n[last] * 10 <= steps_by_n[last - 1] * 23,
            "evidence_count={evidence_count}: first-verify VM steps grew faster than 2.3x on doubling: {steps_by_n:?}"
        );
    }
}
