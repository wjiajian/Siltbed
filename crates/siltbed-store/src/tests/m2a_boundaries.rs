//! Boundary tests from the author's own check of M2a: what a hard deletion must NOT take along,
//! what it must still find when many events are deleted at once, and session updates that arrive
//! after a deletion.

use std::collections::BTreeSet;

use rusqlite::params;
use serde_json::json;
use siltbed_core::ids::{EventId, MemoryId, ProjectId, SessionId, VersionId};
use siltbed_core::ingest::{IngestIssue, derive_session_id};
use siltbed_core::model::{AuthorKind, Scope};
use siltbed_core::trust::WriteActor;

use super::m2a_ingest::{
    full_snapshot, make_cursor, make_event, make_session, scan_dir_for_needle,
};
use super::{base_project_req, event_id, insert_project, total_changes, unwrap_written};
use crate::{
    ArchiveOutcome, ArchiveRequest, IngestBatch, IngestOutcome, IngestReport, InvalidBatchReason,
    PurgeOutcome, PurgePlan, PurgePlanOutcome, PurgeTarget, RememberOutcome, RetainedMemoryReason,
    SUPERSEDER_PURGED_REASON, TruthStore, VerifyBatchReport,
};

pub(super) const PHRASE: &str = "Always keep the orange blossom marker in every report";

pub(super) fn store_with_projects(ids: &[&str]) -> TruthStore {
    let store = TruthStore::open_in_memory().unwrap();
    for id in ids {
        insert_project(&store, id);
    }
    store
}

pub(super) fn ingest(store: &mut TruthStore, batch: &IngestBatch, now_ms: i64) -> IngestReport {
    match store.ingest_batch(batch, now_ms).unwrap() {
        IngestOutcome::Applied(report) => report,
        other => panic!("expected Applied, got {other:?}"),
    }
}

/// One new source holding one session with the given `(dedupe_key, text)` events.
pub(super) fn batch(
    locator: &str,
    session: &str,
    project: &str,
    events: &[(&str, &str)],
) -> IngestBatch {
    let mut declared = make_session(session);
    declared.project_id = Some(ProjectId::from_raw(project));
    IngestBatch {
        provider: "claude_code".into(),
        locator: locator.into(),
        expected_cursor: None,
        next_cursor: make_cursor(10),
        fingerprint: None,
        parser_version: 1,
        author_rule_version: 1,
        file: None,
        reread: false,
        sessions: vec![declared],
        events: events
            .iter()
            .zip(0..)
            .map(|((key, text), ordinal)| {
                let mut event = make_event("claude_code", session, key, ordinal, text);
                event.occurred_at = Some(1_800);
                event
            })
            .collect(),
        issues: Vec::new(),
    }
}

pub(super) fn session_id(session: &str) -> SessionId {
    derive_session_id("claude_code", session)
}

fn plan(store: &TruthStore, target: &PurgeTarget) -> PurgePlan {
    match store.plan_purge(target).unwrap() {
        PurgePlanOutcome::Planned(plan) => plan,
        PurgePlanOutcome::NotFound => panic!("expected a plan"),
    }
}

fn deleted_ids(plan: &PurgePlan) -> BTreeSet<MemoryId> {
    plan.deleted_memories
        .iter()
        .map(|notice| notice.memory_id.clone())
        .collect()
}

#[test]
fn identical_text_in_an_unrelated_project_and_session_is_left_alone() {
    let mut store = store_with_projects(&["p1", "p2"]);
    ingest(
        &mut store,
        &batch("/a", "s1", "p1", &[("k1", PHRASE)]),
        1_900,
    );

    let mut same_project = base_project_req("p1", "same project", PHRASE);
    same_project.native_session_id = Some("elsewhere".into());
    let mut other_project = base_project_req("p2", "other project", PHRASE);
    other_project.native_session_id = Some("elsewhere".into());
    let (same, _, _) = unwrap_written(store.remember(&same_project, 2_000).unwrap());
    unwrap_written(store.remember(&other_project, 2_001).unwrap());

    let plan = plan(&store, &PurgeTarget::Event(event_id(&store, "k1")));
    assert_eq!(deleted_ids(&plan), BTreeSet::from([same]));
    assert_eq!(plan.retained_memories, []);
}

#[test]
fn copies_are_found_for_every_event_when_hundreds_are_deleted_at_once() {
    let mut store = store_with_projects(&["p1"]);
    let texts: Vec<(String, String)> = (0..600)
        .map(|i| {
            (
                format!("k{i}"),
                format!("Remember rule number {i:04} please"),
            )
        })
        .collect();
    let mut cursor = None;
    for (n, chunk) in texts.chunks(200).enumerate() {
        let events: Vec<(&str, &str)> = chunk
            .iter()
            .map(|(key, text)| (key.as_str(), text.as_str()))
            .collect();
        let mut part = batch("/many", "s1", "p1", &events);
        part.expected_cursor = cursor.take();
        part.next_cursor = make_cursor(u64::try_from(n).unwrap() + 1);
        cursor = Some(ingest(&mut store, &part, 1_900).cursor);
    }
    let copies: BTreeSet<MemoryId> = (0..600)
        .step_by(7)
        .map(|i| {
            let body = format!("The user wrote: Remember rule number {i:04} please, twice.");
            let mut req = base_project_req("p1", &format!("copy {i}"), &body);
            req.native_session_id = Some("elsewhere".into());
            unwrap_written(store.remember(&req, 2_000 + i).unwrap()).0
        })
        .collect();
    unwrap_written(
        store
            .remember(
                &base_project_req("p1", "unrelated", "Remember rule number 9999 please"),
                3_000,
            )
            .unwrap(),
    );

    let plan = plan(&store, &PurgeTarget::Session(session_id("s1")));
    assert_eq!(plan.events_to_delete, 600);
    assert_eq!(deleted_ids(&plan), copies);
}

#[test]
fn equal_texts_from_different_origins_are_each_checked_against_their_own_origin() {
    // Both events say the same thing, but only one of them was also seen in project p2.
    for shared in ["k1", "k2"] {
        let mut store = store_with_projects(&["p1", "p2"]);
        let events = [("k1", PHRASE), ("k2", PHRASE)];
        ingest(&mut store, &batch("/a", "s1", "p1", &events), 1_900);
        ingest(
            &mut store,
            &batch("/b", "fork", "p2", &[(shared, PHRASE)]),
            1_901,
        );
        let body = format!("The user wrote: {PHRASE}, twice.");
        let mut req = base_project_req("p2", "copy", &body);
        req.native_session_id = Some("elsewhere".into());
        let (copy, _, _) = unwrap_written(store.remember(&req, 2_000).unwrap());

        let plan = plan(&store, &PurgeTarget::Session(session_id("s1")));
        assert_eq!(deleted_ids(&plan), BTreeSet::from([copy]), "{shared}");
    }
}

#[test]
fn a_project_reached_through_one_event_is_not_searched_for_the_others() {
    let mut store = store_with_projects(&["p1", "p2"]);
    let events = [
        ("k1", PHRASE),
        ("k2", "another line that both sessions share"),
    ];
    ingest(&mut store, &batch("/a", "s1", "p1", &events), 1_900);
    ingest(&mut store, &batch("/b", "fork", "p2", &events[1..]), 1_901);
    let mut req = base_project_req("p2", "own note", PHRASE);
    req.native_session_id = Some("elsewhere".into());
    unwrap_written(store.remember(&req, 2_000).unwrap());

    let plan = plan(&store, &PurgeTarget::Session(session_id("s1")));
    assert_eq!(plan.events_to_delete, 2);
    assert_eq!(plan.deleted_memories, []);
}

#[test]
fn system_written_audit_reasons_are_not_copies_of_an_event_that_mentions_them() {
    let mut store = store_with_projects(&["p1"]);
    let text = format!("why does the audit log say {SUPERSEDER_PURGED_REASON} here?");
    ingest(
        &mut store,
        &batch("/a", "s1", "p1", &[("k1", &text)]),
        1_900,
    );

    let (old, _, _) = unwrap_written(
        store
            .remember(&base_project_req("p1", "old", "first note"), 2_000)
            .unwrap(),
    );
    let mut newer = base_project_req("p1", "newer", "second note");
    newer.supersedes_memory_id = Some(old.clone());
    let (newer, _, _) = unwrap_written(store.remember(&newer, 2_001).unwrap());
    let PurgeOutcome::Purged(report) = store.purge(&PurgeTarget::Memory(newer), 2_100).unwrap()
    else {
        panic!("expected purged");
    };
    assert_eq!(report.superseded_archived, [old]);

    let plan = plan(&store, &PurgeTarget::Event(event_id(&store, "k1")));
    assert_eq!(plan.deleted_memories, []);
}

#[test]
fn a_binding_to_a_deleted_event_outweighs_a_valid_binding_elsewhere() {
    let mut store = store_with_projects(&["p1"]);
    let other = "Prefer the silver fern template for weekly summaries";
    let events = [("k1", PHRASE), ("k2", other)];
    ingest(&mut store, &batch("/a", "s1", "p1", &events), 1_900);

    let mut first = base_project_req("p1", "note", "Independent wording one");
    first.native_session_id = Some("s1".into());
    first.quote = Some(PHRASE.into());
    let (memory, v1, _) = unwrap_written(store.remember(&first, 2_000).unwrap());
    let mut second = base_project_req("p1", "note", "Independent wording two");
    second.native_session_id = Some("s1".into());
    second.quote = Some(other.into());
    second.memory_id = Some(memory.clone());
    second.expected_version = Some(v1.clone());
    let (_, v2, _) = unwrap_written(store.remember(&second, 2_001).unwrap());
    for version in [v1, v2] {
        verified(&mut store, &version, 2_010);
    }
    let bound: i64 = store
        .connection()
        .query_row(
            "SELECT count(*) FROM memory_evidence WHERE source_state = 'matched'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        bound, 2,
        "both versions must be bound for this test to mean anything"
    );

    let plan = plan(&store, &PurgeTarget::Event(event_id(&store, "k1")));
    assert_eq!(deleted_ids(&plan), BTreeSet::from([memory]));
}

#[test]
fn a_memory_written_by_the_human_is_kept_and_listed() {
    let mut store = store_with_projects(&["p1"]);
    ingest(
        &mut store,
        &batch("/a", "s1", "p1", &[("k1", PHRASE)]),
        1_900,
    );
    let mut req = base_project_req("p1", "mine", PHRASE);
    req.actor = WriteActor::Human;
    req.provider = None;
    req.native_session_id = None;
    let (memory, _, _) = unwrap_written(store.remember(&req, 2_000).unwrap());
    // Direct human writes are approved on the spot; drop that review so only authorship is left.
    store
        .connection()
        .execute("DELETE FROM memory_reviews", [])
        .unwrap();

    let plan = plan(&store, &PurgeTarget::Event(event_id(&store, "k1")));
    assert_eq!(plan.deleted_memories, []);
    let kept: Vec<_> = plan
        .retained_memories
        .iter()
        .map(|notice| (notice.memory_id.clone(), notice.reason))
        .collect();
    assert_eq!(kept, [(memory, RetainedMemoryReason::HumanConfirmedCopy)]);
}

#[test]
fn deleting_a_session_keeps_issues_of_the_same_session_id_at_another_provider() {
    let mut store = store_with_projects(&["p1"]);
    for provider in ["claude_code", "codex"] {
        let mut input = batch(&format!("/{provider}"), "same-id", "p1", &[]);
        input.provider = provider.into();
        input.issues = vec![IngestIssue {
            native_session_id: "same-id".into(),
            position: "line:1".into(),
            reason: "unknown_line".into(),
            line_type: None,
            shape: None,
            byte_len: 1,
        }];
        ingest(&mut store, &input, 1_900);
    }
    let PurgeOutcome::Purged(report) = store
        .purge(&PurgeTarget::Session(session_id("same-id")), 2_000)
        .unwrap()
    else {
        panic!("expected purged");
    };
    assert_eq!(report.issues_deleted, 1);
    let left: String = store
        .connection()
        .query_row(
            "SELECT group_concat(s.provider) FROM ingest_issues i JOIN sources s ON s.id = i.source_id",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(left, "codex");
}

fn session_text(store: &TruthStore, session: &str) -> (Option<String>, String, Option<i64>) {
    store
        .connection()
        .query_row(
            "SELECT title, vendor_meta, text_purged_at FROM sessions WHERE native_session_id = ?1",
            params![session],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap()
}

#[test]
fn a_session_that_lost_an_event_never_takes_a_title_again() {
    let issue = IngestIssue {
        native_session_id: "s1".into(),
        position: "line:1".into(),
        reason: "unknown_line".into(),
        line_type: None,
        shape: None,
        byte_len: 1,
    };
    for (title, meta, issues, has_text) in [
        (Some("a title"), None, vec![], 1),
        (None, Some(json!({"model": "m"})), vec![], 1),
        (None, None, vec![issue], 1),
        // There may be nothing to delete yet, but what comes later still counts.
        (None, None, vec![], 0),
    ] {
        let mut store = store_with_projects(&["p1"]);
        let mut first = batch("/a", "s1", "p1", &[("k1", PHRASE), ("k2", "another line")]);
        first.sessions[0].title = title.map(Into::into);
        first.sessions[0].vendor_meta = meta;
        first.issues = issues;
        let first = ingest(&mut store, &first, 1_900);
        let target = PurgeTarget::Event(event_id(&store, "k1"));
        let PurgePlanOutcome::Planned(plan) = store.plan_purge(&target).unwrap() else {
            panic!("expected a plan");
        };
        assert_eq!(plan.sessions_to_scrub_text, has_text);
        store.purge(&target, 2_000).unwrap();

        // The next batch no longer carries the deleted event, only the session's title.
        let mut later = batch("/a", "s1", "p1", &[("k3", "a new line")]);
        later.expected_cursor = Some(first.cursor);
        later.next_cursor = make_cursor(20);
        later.sessions[0].title = Some(PHRASE.into());
        later.sessions[0].vendor_meta = Some(json!({"summary": PHRASE}));
        ingest(&mut store, &later, 2_100);
        assert_eq!(session_text(&store, "s1"), (None, "{}".into(), Some(2_000)));
    }
}

#[test]
fn an_existing_session_loses_its_title_when_a_deleted_event_shows_up_in_it() {
    let mut store = store_with_projects(&["p1"]);
    ingest(
        &mut store,
        &batch("/a", "s1", "p1", &[("k1", PHRASE)]),
        1_900,
    );
    let mut fork = batch("/b", "fork", "p1", &[("k2", "another line")]);
    fork.sessions[0].title = Some(PHRASE.into());
    let fork_report = ingest(&mut store, &fork, 1_901);
    let target = PurgeTarget::Event(event_id(&store, "k1"));
    store.purge(&target, 2_000).unwrap();
    // Not linked to the deleted event yet, so nothing says this title belongs to it.
    assert_eq!(session_text(&store, "fork").0.as_deref(), Some(PHRASE));

    let mut rescan = batch("/b", "fork", "p1", &[("k1", PHRASE)]);
    rescan.expected_cursor = Some(fork_report.cursor);
    rescan.next_cursor = make_cursor(20);
    let report = ingest(&mut store, &rescan, 2_100);
    assert_eq!(report.skipped_tombstoned_events, 1);
    assert_eq!(
        session_text(&store, "fork"),
        (None, "{}".into(), Some(2_100))
    );
}

#[test]
fn moving_a_session_to_another_project_reports_all_of_its_events() {
    let mut store = store_with_projects(&["p1", "p2"]);
    let events = [("k1", PHRASE), ("k2", "another line")];
    let first = ingest(&mut store, &batch("/a", "s1", "p1", &events), 1_900);

    let mut moved = batch("/a", "s1", "p2", &[]);
    moved.expected_cursor = Some(first.cursor);
    moved.next_cursor = make_cursor(20);
    let report = ingest(&mut store, &moved, 2_000);
    let affected: BTreeSet<EventId> = report.affected_event_ids.into_iter().collect();
    assert_eq!(
        affected,
        BTreeSet::from([event_id(&store, "k1"), event_id(&store, "k2")])
    );
    let logged: i64 = store
        .connection()
        .query_row(
            "SELECT count(*) FROM change_log WHERE entity = 'event' AND seq > ?1",
            params![first.commit_seq],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(logged, 2);
}

pub(super) fn scalar(store: &TruthStore, sql: &str) -> String {
    store
        .connection()
        .query_row(sql, [], |r| r.get::<_, Option<String>>(0))
        .unwrap()
        .unwrap_or_default()
}

pub(super) fn count(store: &TruthStore, sql: &str) -> i64 {
    store.connection().query_row(sql, [], |r| r.get(0)).unwrap()
}

/// Repeat a batch at the cursor it left behind; nothing at all may be written.
pub(super) fn assert_replay_changes_nothing(
    store: &mut TruthStore,
    applied: &IngestBatch,
    now_ms: i64,
) {
    let mut replay = applied.clone();
    replay.expected_cursor = Some(applied.next_cursor.clone());
    let before = (full_snapshot(store), total_changes(store));
    ingest(store, &replay, now_ms);
    assert_eq!((full_snapshot(store), total_changes(store)), before);
}

/// Drain `verify_changed_events` until `more == false`, summing counters across pages.
pub(super) fn drain_verify(store: &mut TruthStore, now_ms: i64) -> VerifyBatchReport {
    let mut total = VerifyBatchReport::default();
    let mut pages = 0usize;
    loop {
        pages += 1;
        assert!(pages <= 500, "verify_changed_events did not converge");
        let progress = store.verify_changed_events(now_ms).unwrap();
        total.processed += progress.report.processed;
        total.promoted += progress.report.promoted;
        total.matched_not_promoted += progress.report.matched_not_promoted;
        total.refreshed += progress.report.refreshed;
        total.still_valid += progress.report.still_valid;
        total.pending += progress.report.pending;
        total.ambiguous += progress.report.ambiguous;
        total.unmatched += progress.report.unmatched;
        total.stale += progress.report.stale;
        total.revoked += progress.report.revoked;
        total.unchanged += progress.report.unchanged;
        if !progress.more {
            break;
        }
    }
    total
}

/// Complete the initial verification pass after opening a fresh store so subsequent
/// `verify_written_version` / `sweep_evidence` calls run between rounds (§3.9).
pub(super) fn finish_initial_round(store: &mut TruthStore, now_ms: i64) {
    let report = drain_verify(store, now_ms);
    assert_eq!(report.processed, 0, "expected idle initial round");
}

pub(super) fn verified(
    store: &mut TruthStore,
    version: &VersionId,
    now_ms: i64,
) -> VerifyBatchReport {
    if let Some(report) = store.verify_written_version(version, now_ms).unwrap() {
        return report;
    }
    drain_verify(store, now_ms)
}

#[test]
fn a_kept_memory_does_not_stay_active_on_words_that_were_deleted() {
    let old_words = "Always use the unique sentinel yellow flowers.";
    let mut store = store_with_projects(&["p1"]);
    ingest(
        &mut store,
        &batch("/a", "s1", "p1", &[("k1", old_words)]),
        1_900,
    );
    let second = batch("/b", "s1", "p1", &[("k2", PHRASE)]);
    ingest(&mut store, &second, 1_900);

    let mut request = base_project_req("p1", "note", old_words);
    request.native_session_id = Some("s1".into());
    request.quote = Some(old_words.into());
    let (memory, v1, _) = unwrap_written(store.remember(&request, 2_000).unwrap());
    assert_eq!(verified(&mut store, &v1, 2_001).promoted, 1);
    request.memory_id = Some(memory.clone());
    request.expected_version = Some(v1);
    request.body = PHRASE.into();
    request.quote = Some(PHRASE.into());
    let (_, v2, _) = unwrap_written(store.remember(&request, 2_002).unwrap());
    assert_eq!(verified(&mut store, &v2, 2_003).promoted, 1);
    store.pin(&memory, None, 2_004).unwrap();

    // The bound event no longer has the words; another event, not checked against yet, does.
    let mut rewritten = second;
    rewritten.expected_cursor = Some(rewritten.next_cursor.clone());
    rewritten.parser_version = 2;
    rewritten.events[0].parser_version = 2;
    rewritten.events[0].text = "gone".into();
    ingest(&mut store, &rewritten, 2_005);
    ingest(
        &mut store,
        &batch("/c", "s1", "p1", &[("k3", PHRASE)]),
        2_006,
    );

    let target = PurgeTarget::Event(event_id(&store, "k3"));
    let PurgeOutcome::Purged(report) = store.purge(&target, 2_007).unwrap() else {
        panic!("expected purged");
    };
    assert_eq!(
        report.retained_memories[0].reason,
        RetainedMemoryReason::EvidenceBoundElsewhere
    );
    assert_eq!(
        (
            report.evidence_rows_purged,
            report.verbatim_memories_revoked
        ),
        (1, 1)
    );
    assert_eq!(
        scalar(
            &store,
            "SELECT json_array(head_state, effective_version_id, pinned_at) FROM memories"
        ),
        "[\"proposed\",null,null]"
    );
    assert_eq!(
        scalar(
            &store,
            "SELECT action FROM memory_reviews ORDER BY seq DESC"
        ),
        "revoke"
    );
}

#[test]
fn an_older_parser_speaks_for_sessions_that_no_newer_one_has_read() {
    let mut store = store_with_projects(&["p1"]);
    let mut newer = batch("/a", "s1", "p1", &[("k1", PHRASE)]);
    newer.parser_version = 2;
    newer.events[0].parser_version = 2;
    ingest(&mut store, &newer, 1_900);

    let mut older = batch("/c", "s1", "p1", &[("k1", "read differently before")]);
    older.events[0].ordinal = 7;
    let report = ingest(&mut store, &older, 2_003);
    assert_eq!((report.links_upserted, report.issues_recorded), (0, 0));
    older.locator = "/d".into();
    older.sessions = vec![make_session("fork")];
    older.events[0].native_session_id = "fork".into();
    let report = ingest(&mut store, &older, 2_004);
    assert_eq!((report.links_upserted, report.issues_recorded), (1, 0));
    assert_eq!(
        scalar(
            &store,
            "SELECT group_concat(text, '; ') FROM (SELECT text FROM events ORDER BY text)"
        ),
        format!("{PHRASE}; read differently before")
    );
}

#[test]
fn a_deleted_word_does_not_survive_in_issues_or_come_back_with_them() {
    let word = "OnlyThisTextWasRemoved";
    let dir = tempfile::tempdir().unwrap();
    let mut store = TruthStore::open(&dir.path().join("store.db")).unwrap();
    insert_project(&store, "p1");
    let mut first = batch("/a", "s1", "p1", &[("k1", word)]);
    first.issues = vec![IngestIssue {
        native_session_id: "s1".into(),
        position: format!("type:{word}"),
        reason: "unknown_line_type".into(),
        line_type: Some(word.into()),
        shape: Some(format!("{{{word}:str}}")),
        byte_len: 10,
    }];
    ingest(&mut store, &first, 1_900);
    let target = PurgeTarget::Event(event_id(&store, "k1"));
    store.purge(&target, 2_000).unwrap();
    assert_eq!(count(&store, "SELECT count(*) FROM ingest_issues"), 0);

    let mut rescan = first.clone();
    rescan.locator = "/b".into();
    assert_eq!(
        ingest(&mut store, &rescan, 2_001).skipped_tombstoned_issues,
        1
    );
    // Also when the session is only mentioned, or the deleted event arrives malformed in a fork.
    rescan.locator = "/c".into();
    rescan.sessions = vec![make_session("s2")];
    rescan.events.clear();
    assert_eq!(
        ingest(&mut store, &rescan, 2_002).skipped_tombstoned_issues,
        1
    );
    let mut fork = batch("/d", "fork", "p1", &[("k1", word)]);
    fork.sessions[0].title = Some(word.into());
    fork.sessions[0].vendor_meta = Some(json!({ "topic": word }));
    fork.events[0].author_basis = "not a code".into();
    fork.issues.clone_from(&first.issues);
    fork.issues[0].native_session_id = "fork".into();
    let report = ingest(&mut store, &fork, 2_003);
    assert_eq!(
        (
            report.skipped_tombstoned_events,
            report.skipped_invalid_events,
            report.skipped_tombstoned_issues
        ),
        (1, 0, 1)
    );
    assert_eq!(session_text(&store, "fork").0, None);

    // An issue that names no session could not be found again on deletion.
    let mut nameless = batch("/e", "s3", "p1", &[]);
    nameless.issues = first.issues;
    nameless.issues[0].native_session_id = "not/valid".into();
    ingest(&mut store, &nameless, 2_004);
    assert_eq!(
        scalar(
            &store,
            "SELECT json_array(position, reason, line_type, shape) FROM ingest_issues"
        ),
        "[\"invalid\",\"invalid_identity\",null,null]"
    );
    assert_eq!(
        scan_dir_for_needle(dir.path(), word.as_bytes()),
        Vec::<String>::new()
    );
}

#[test]
fn metadata_that_is_a_secret_only_in_quotes_is_dropped() {
    let mut store = store_with_projects(&["p1"]);
    let mut spaced = batch("/a", "s1", "p1", &[("k1", "hello")]);
    // Read without quotes, the password would be just "a", too short to be one.
    spaced.events[0].vendor_meta = json!({"password": "a long pass phrase", "tool": "a b"});
    ingest(&mut store, &spaced, 1_900);
    assert_eq!(
        scalar(&store, "SELECT vendor_meta FROM events"),
        "{\"tool\":\"a b\"}"
    );
}

#[test]
fn numeric_metadata_is_checked_like_text() {
    let mut store = store_with_projects(&["p1"]);
    let mut secret = batch("/a", "s1", "p1", &[("k1", "hello")]);
    let meta = json!({"password": 1_234_567_890_123_456_u64, "count": 12, "ok": true});
    secret.events[0].vendor_meta = meta.clone();
    secret.sessions[0].vendor_meta = Some(meta);
    ingest(&mut store, &secret, 1_900);
    let kept = "{\"count\":12,\"ok\":true}";
    assert_eq!(scalar(&store, "SELECT vendor_meta FROM events"), kept);
    assert_eq!(scalar(&store, "SELECT vendor_meta FROM sessions"), kept);
}

#[test]
fn a_reason_typed_by_a_person_is_a_copy_even_if_it_reads_like_a_system_one() {
    let mut store = store_with_projects(&["p1"]);
    let events = [("k1", SUPERSEDER_PURGED_REASON)];
    ingest(&mut store, &batch("/a", "s1", "p1", &events), 1_900);
    let (memory, version, _) = unwrap_written(
        store
            .remember(&base_project_req("p1", "note", "unrelated text"), 2_000)
            .unwrap(),
    );
    store
        .dismiss(&memory, &version, Some(SUPERSEDER_PURGED_REASON), 2_001)
        .unwrap();
    let plan = plan(&store, &PurgeTarget::Event(event_id(&store, "k1")));
    assert_eq!(plan.deleted_memories.len(), 1);
}

#[test]
fn replaying_a_batch_that_contradicts_itself_changes_nothing() {
    let mut store = store_with_projects(&["p1"]);
    let mut twice = batch("/a", "s1", "p1", &[("k1", PHRASE), ("k1", PHRASE)]);
    twice.events[1].ordinal = 0;
    twice.events[0].author_kind = AuthorKind::Unknown;
    twice.events[0].author_basis = "t3_unattributed".into();
    ingest(&mut store, &twice, 1_900);
    assert_eq!(scalar(&store, "SELECT author_kind FROM events"), "unknown");
    assert_replay_changes_nothing(&mut store, &twice, 1_901);
    twice.events.reverse();
    twice.expected_cursor = Some(twice.next_cursor.clone());
    ingest(&mut store, &twice, 1_902);
    assert_eq!(count(&store, "SELECT count(*) FROM ingest_issues"), 0);
}

/// `(child, parent)` pairs by native ID.
fn parents(store: &TruthStore) -> Vec<(String, String)> {
    let sql = "SELECT c.native_session_id, p.native_session_id
               FROM sessions c JOIN sessions p ON p.id = c.parent_session_id
               ORDER BY 1";
    let mut stmt = store.connection().prepare(sql).unwrap();
    stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

#[test]
fn a_session_never_becomes_its_own_ancestor() {
    // (declared one after another, the parents that remain)
    let cases: [(&[_], &[_]); 5] = [
        (&[("a", "a")], &[]),
        (&[("a", "b"), ("b", "a")], &[("a", "b")]),
        (
            &[("a", "b"), ("b", "c"), ("c", "d"), ("d", "a")],
            &[("a", "b"), ("b", "c"), ("c", "d")],
        ),
        // The refused one keeps its earlier parent.
        (
            &[("b", "z"), ("a", "b"), ("b", "a")],
            &[("a", "b"), ("b", "z")],
        ),
        // Turning a link around once the old child was moved away.
        (
            &[("p", "c"), ("p", "root"), ("c", "p")],
            &[("c", "p"), ("p", "root")],
        ),
    ];
    for (declared, expected) in cases {
        let mut store = store_with_projects(&["p1"]);
        for (n, (child, parent)) in declared.iter().enumerate() {
            let mut batch = batch(&format!("/{n}"), child, "p1", &[]);
            batch.sessions[0].parent_native_session_id = Some((*parent).into());
            ingest(&mut store, &batch, 1_900);
            assert_replay_changes_nothing(&mut store, &batch, 1_901);
        }
        let expected: Vec<(String, String)> = expected
            .iter()
            .map(|(child, parent)| ((*child).into(), (*parent).into()))
            .collect();
        assert_eq!(parents(&store), expected, "{declared:?}");
    }
}

#[test]
fn updating_another_memory_to_deleted_wording_is_a_new_decision() {
    let mut store = store_with_projects(&["p1"]);
    let mut wording = base_project_req("p1", "note", "previous text");
    let (gone, _, _) = unwrap_written(store.remember(&wording, 2_000).unwrap());
    let (other, version, _) = unwrap_written(
        store
            .remember(&base_project_req("p1", "note", "independent text"), 2_001)
            .unwrap(),
    );
    store
        .purge(&PurgeTarget::Memory(gone.clone()), 2_002)
        .unwrap();
    assert_eq!(
        store.remember(&wording, 2_003).unwrap(),
        RememberOutcome::RejectedPurged
    );
    wording.memory_id = Some(gone);
    wording.expected_version = Some(version.clone());
    assert_eq!(
        store.remember(&wording, 2_004).unwrap(),
        RememberOutcome::RejectedPurged
    );
    wording.memory_id = Some(other.clone());
    let (updated, _, _) = unwrap_written(store.remember(&wording, 2_005).unwrap());
    assert_eq!(updated, other);
}

#[test]
fn a_locator_that_looks_like_a_digest_is_its_own_source() {
    let mut store = store_with_projects(&["p1"]);
    let secret = "https://alice:RawSecret1234@localhost/test";
    ingest(
        &mut store,
        &batch(secret, "s1", "p1", &[("k1", "one")]),
        1_900,
    );
    let digest = scalar(&store, "SELECT locator FROM sources");
    assert!(digest.starts_with("sha256:"));
    let again = batch(&digest, "s2", "p1", &[("k2", "two")]);
    ingest(&mut store, &again, 1_901);
    assert_eq!(count(&store, "SELECT count(*) FROM sources"), 2);
    assert_replay_changes_nothing(&mut store, &again, 1_902);
}

#[test]
fn only_a_session_that_is_read_needs_its_project() {
    let mut store = store_with_projects(&["p1"]);
    ingest(
        &mut store,
        &batch("/a", "gone", "p1", &[("k1", "x")]),
        1_900,
    );
    store
        .purge(&PurgeTarget::Session(session_id("gone")), 2_000)
        .unwrap();
    for (session, is_skipped) in [("gone", true), ("not/valid", true), ("ok", false)] {
        let batch = batch("/b", session, "missing", &[("k2", "normal")]);
        match store.ingest_batch(&batch, 2_001).unwrap() {
            IngestOutcome::Applied(report) => {
                assert!(is_skipped);
                assert_eq!(report.events_inserted, 0);
                let source = "UPDATE sources SET locator = 'read ' || id";
                store.connection().execute(source, []).unwrap();
            }
            IngestOutcome::InvalidBatch(InvalidBatchReason::ProjectNotFound) => {
                assert!(!is_skipped);
            }
            other => panic!("{session}: {other:?}"),
        }
    }
}

/// Many events and many memories sharing one text must not be compared pair by pair.
#[test]
fn deleting_a_word_repeated_everywhere_stays_fast() {
    let n = 4_000;
    let mut store = store_with_projects(&["p1"]);
    let keys: Vec<String> = (0..n).map(|i| format!("k{i}")).collect();
    for (part, chunk) in keys.chunks(200).enumerate() {
        let events: Vec<(&str, &str)> = chunk.iter().map(|k| (k.as_str(), "continue")).collect();
        ingest(
            &mut store,
            &batch(&format!("/{part}"), "s1", "p1", &events),
            1_900,
        );
    }
    for i in 0..n {
        let request = base_project_req("p1", "continue", &format!("note number {i}"));
        unwrap_written(store.remember(&request, 2_000).unwrap());
    }
    let started = std::time::Instant::now();
    let plan = plan(&store, &PurgeTarget::Session(session_id("s1")));
    let elapsed = started.elapsed();
    assert_eq!(plan.memories_to_delete, usize::try_from(n).unwrap());
    assert!(elapsed.as_secs_f64() < 3.0, "planning took {elapsed:?}");
}

#[test]
fn a_reparsed_event_that_still_has_the_quote_refreshes_the_binding() {
    let mut store = store_with_projects(&["p1"]);
    let mut source = batch("/a", "s1", "p1", &[("k1", PHRASE)]);
    ingest(&mut store, &source, 1_900);
    let mut request = base_project_req("p1", "note", PHRASE);
    request.native_session_id = Some("s1".into());
    request.quote = Some(PHRASE.into());
    let (memory, version, _) = unwrap_written(store.remember(&request, 2_000).unwrap());
    assert_eq!(verified(&mut store, &version, 2_001).promoted, 1);
    store.pin(&memory, None, 2_002).unwrap();

    source.expected_cursor = Some(source.next_cursor.clone());
    source.parser_version = 2;
    source.events[0].parser_version = 2;
    source.events[0].text = format!("Good. {PHRASE}. Extra note.");
    ingest(&mut store, &source, 2_003);
    let report = verified(&mut store, &version, 2_004);
    assert_eq!((report.refreshed, report.still_valid), (1, 0));
    assert_eq!(
        scalar(
            &store,
            "SELECT json_array(span_start, source_state, effective_basis, pinned_at)
             FROM memories JOIN memory_evidence ON version_id = effective_version_id"
        ),
        "[6,\"matched\",\"human_verbatim\",2002]"
    );
    let report = verified(&mut store, &version, 2_005);
    assert_eq!((report.refreshed, report.still_valid), (0, 1));
}

#[test]
fn an_unapproved_global_copy_goes_with_the_project_its_words_came_from() {
    let mut store = store_with_projects(&["p1"]);
    ingest(
        &mut store,
        &batch("/a", "s1", "p1", &[("k1", PHRASE)]),
        1_900,
    );
    let mut request = base_project_req("p1", "copy", PHRASE);
    request.scope = Scope::Global;
    request.project_id = None;
    request.origin_project_id = Some(ProjectId::from_raw("p1"));
    let (copy, _, _) = unwrap_written(store.remember(&request, 2_000).unwrap());
    request.title = "own words".into();
    request.body = "A rule nobody said in that project".into();
    let (own, _, _) = unwrap_written(store.remember(&request, 2_001).unwrap());

    let plan = plan(&store, &PurgeTarget::Project(ProjectId::from_raw("p1")));
    assert_eq!(plan.deleted_memories.len(), 1);
    assert_eq!(plan.deleted_memories[0].memory_id, copy);
    assert_eq!(plan.retained_memories.len(), 1);
    assert_eq!(plan.retained_memories[0].memory_id, own);
}

#[test]
fn a_session_without_a_project_still_identifies_its_copies() {
    let mut store = store_with_projects(&["p1"]);
    let mut source = batch("/a", "s1", "p1", &[("k1", PHRASE)]);
    source.sessions[0].project_id = None;
    ingest(&mut store, &source, 1_900);
    let mut request = base_project_req("p1", "same session", PHRASE);
    request.native_session_id = Some("s1".into());
    let (copy, _, _) = unwrap_written(store.remember(&request, 2_000).unwrap());
    request.body = format!("The user wrote: {PHRASE}, twice.");
    let (longer, _, _) = unwrap_written(store.remember(&request, 2_001).unwrap());
    let elsewhere = base_project_req("p1", "another session", PHRASE);
    unwrap_written(store.remember(&elsewhere, 2_002).unwrap());

    let plan = plan(&store, &PurgeTarget::Event(event_id(&store, "k1")));
    assert_eq!(deleted_ids(&plan), BTreeSet::from([copy, longer]));
}

#[test]
fn a_reason_given_by_an_agent_is_a_copy_like_any_other_text() {
    let mut store = store_with_projects(&["p1"]);
    ingest(
        &mut store,
        &batch("/a", "s1", "p1", &[("k1", PHRASE)]),
        1_900,
    );
    let request = base_project_req("p1", "note", "independent wording");
    let (memory, version, _) = unwrap_written(store.remember(&request, 2_000).unwrap());
    let archived = store
        .archive(
            &ArchiveRequest {
                memory_id: memory.clone(),
                actor: WriteActor::Agent,
                expected_version: Some(version),
                reason: format!("The user said: {PHRASE}"),
            },
            2_001,
        )
        .unwrap();
    assert!(matches!(archived, ArchiveOutcome::Archived { .. }));

    let plan = plan(&store, &PurgeTarget::Event(event_id(&store, "k1")));
    assert_eq!(deleted_ids(&plan), BTreeSet::from([memory]));
}

#[test]
fn a_version_keeps_its_standing_when_only_another_version_loses_its_quote() {
    let old_words = "Always use the unique sentinel yellow flowers.";
    let mut store = store_with_projects(&["p1"]);
    let events = [("k1", old_words), ("k2", PHRASE)];
    ingest(&mut store, &batch("/a", "s1", "p1", &events), 1_900);
    let mut request = base_project_req("p1", "note", old_words);
    request.native_session_id = Some("s1".into());
    request.quote = Some(old_words.into());
    let (memory, v1, _) = unwrap_written(store.remember(&request, 2_000).unwrap());
    assert_eq!(verified(&mut store, &v1, 2_001).promoted, 1);
    // A newer version quotes the other event and has not been checked yet.
    request.memory_id = Some(memory.clone());
    request.expected_version = Some(v1.clone());
    request.body = "something else".into();
    request.quote = Some(PHRASE.into());
    unwrap_written(store.remember(&request, 2_002).unwrap());

    let target = PurgeTarget::Event(event_id(&store, "k2"));
    let outcome = store.purge(&target, 2_003).unwrap();
    let PurgeOutcome::Purged(report) = outcome else {
        panic!("expected purged");
    };
    assert_eq!(report.retained_memories.len(), 1);
    assert_eq!(
        (
            report.evidence_rows_purged,
            report.verbatim_memories_revoked
        ),
        (1, 0)
    );
    assert_eq!(
        scalar(&store, "SELECT effective_version_id FROM memories"),
        v1.as_str()
    );
}

#[test]
fn issues_recorded_before_a_deleted_event_turned_up_are_deleted_with_it() {
    let text = "OnlyThisTextWasRemoved";
    let dir = tempfile::tempdir().unwrap();
    let mut store = TruthStore::open(&dir.path().join("store.db")).unwrap();
    insert_project(&store, "p1");
    ingest(&mut store, &batch("/a", "a", "p1", &[("k", text)]), 100);
    let target = PurgeTarget::Event(event_id(&store, "k"));
    store.purge(&target, 200).unwrap();
    store
        .connection()
        .execute("DELETE FROM meta WHERE key = 'purge_cleanup_pending'", [])
        .unwrap();

    // A fork is read in several batches, and from a copy of its file as well.
    let issue = |session: &str| IngestIssue {
        native_session_id: session.into(),
        position: "offset:1".into(),
        reason: "unknown_line_type".into(),
        line_type: None,
        shape: Some(text.into()),
        byte_len: 22,
    };
    let mut first = batch("/b", "b", "p1", &[]);
    first.issues = vec![issue("b")];
    let mut copy = batch("/copy-of-b", "b", "p1", &[]);
    copy.issues = vec![issue("b")];
    let mut unrelated = batch("/c", "c", "p1", &[]);
    unrelated.issues = vec![issue("c")];
    for source in [&first, &copy, &unrelated] {
        assert!(!ingest(&mut store, source, 300).cleanup_needed);
    }
    assert_eq!(store.purge_cleanup_pending().unwrap(), None);

    let mut rest = batch("/b", "b", "p1", &[("k", text)]);
    rest.expected_cursor = Some(first.next_cursor.clone());
    rest.next_cursor = make_cursor(20);
    let report = ingest(&mut store, &rest, 400);
    assert_eq!(report.skipped_tombstoned_events, 1);
    assert!(report.cleanup_needed);
    assert_eq!(store.purge_cleanup_pending().unwrap(), Some(400));
    let sessions = "SELECT group_concat(native_session_id) FROM ingest_issues";
    assert_eq!(scalar(&store, sessions), "c");
    assert_replay_changes_nothing(&mut store, &rest, 500);

    store
        .connection()
        .execute("DELETE FROM ingest_issues", [])
        .unwrap();
    assert!(store.checkpoint_wal_truncate().unwrap());
    assert_eq!(
        scan_dir_for_needle(dir.path(), text.as_bytes()),
        Vec::<String>::new()
    );
}

#[test]
fn new_words_for_a_topic_are_not_mistaken_for_a_deleted_memory() {
    let mut store = store_with_projects(&["p1"]);
    let mut old = base_project_req("p1", "Old", PHRASE);
    old.topic_key = Some("topic".into());
    let (deleted, _, _) = unwrap_written(store.remember(&old, 100).unwrap());
    store.purge(&PurgeTarget::Memory(deleted), 200).unwrap();

    let mut new = old.clone();
    new.body = "Replacement".into();
    let (kept, version, _) = unwrap_written(store.remember(&new, 300).unwrap());
    // Without naming the version it changes, the request is for a new memory.
    old.actor = WriteActor::Human;
    assert!(matches!(
        store.remember(&old, 400).unwrap(),
        RememberOutcome::RejectedPurged
    ));
    old.expected_version = Some(version);
    let (updated, _, _) = unwrap_written(store.remember(&old, 400).unwrap());
    assert_eq!(updated, kept);
}

#[test]
fn a_session_already_cleared_is_not_announced_again() {
    let mut store = store_with_projects(&["p1"]);
    ingest(
        &mut store,
        &batch("/a", "s1", "p1", &[("k1", "yes"), ("k2", "ok")]),
        100,
    );
    for (key, cleared) in [("k1", 1), ("k2", 0)] {
        let target = PurgeTarget::Event(event_id(&store, key));
        let preview = plan(&store, &target);
        let PurgeOutcome::Purged(report) = store.purge(&target, 200).unwrap() else {
            panic!("expected a purge");
        };
        assert_eq!(preview.sessions_to_scrub_text, cleared, "{key}");
        assert_eq!(report.sessions_text_purged, cleared, "{key}");
    }
}

#[test]
fn a_sentence_said_everywhere_is_deleted_only_where_it_was_said() {
    const SESSIONS: usize = 150;
    let names: Vec<String> = (0..SESSIONS).map(|i| format!("s{i}")).collect();
    let mut store = store_with_projects(&["p1", "p2"]);
    let mut expected = BTreeSet::new();
    for (i, name) in names.iter().enumerate() {
        let mut source = batch(&format!("/{name}"), name, "p1", &[(name, PHRASE)]);
        source.sessions[0].project_id = None;
        ingest(&mut store, &source, 1_900);
        // Its own text around the same sentence, remembered in that session or in no known one.
        for (session, is_related) in [(name.clone(), true), (format!("other-{i}"), false)] {
            let body = format!("Note {i} of {session}: {PHRASE}.");
            let mut request = base_project_req("p2", &format!("note {i}"), &body);
            request.native_session_id = Some(session);
            let (memory, _, _) = unwrap_written(store.remember(&request, 2_000).unwrap());
            if is_related {
                expected.insert(memory);
            }
        }
    }
    store
        .connection()
        .execute("UPDATE sessions SET project_id = 'p1'", [])
        .unwrap();
    let plan = plan(&store, &PurgeTarget::Project(ProjectId::from_raw("p1")));
    assert_eq!(plan.events_to_delete, SESSIONS);
    assert_eq!(deleted_ids(&plan), expected);
}
