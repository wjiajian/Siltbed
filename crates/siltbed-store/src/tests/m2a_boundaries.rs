//! Boundary tests from the author's own check of M2a: what a hard deletion must NOT take along,
//! what it must still find when many events are deleted at once, and session updates that arrive
//! after a deletion.

use std::collections::BTreeSet;

use rusqlite::params;
use serde_json::json;
use siltbed_core::ids::{EventId, MemoryId, ProjectId, SessionId, VersionId};
use siltbed_core::ingest::{IngestIssue, derive_event_id, derive_session_id};
use siltbed_core::model::{AuthorKind, QuotedSpan, Scope};
use siltbed_core::trust::WriteActor;

use super::m2a_ingest::{
    full_snapshot, make_cursor, make_event, make_session, scan_dir_for_needle,
};
use super::{base_project_req, insert_project, total_changes, unwrap_written};
use crate::{
    ArchiveOutcome, ArchiveRequest, IngestBatch, IngestOutcome, IngestReport, InvalidBatchReason,
    PurgeOutcome, PurgePlan, PurgePlanOutcome, PurgeTarget, RememberOutcome, RetainedMemoryReason,
    SUPERSEDER_PURGED_REASON, TruthStore, VerifyBatchReport, VerifyScope,
};

const PHRASE: &str = "Always keep the orange blossom marker in every report";

fn store_with_projects(ids: &[&str]) -> TruthStore {
    let store = TruthStore::open_in_memory().unwrap();
    for id in ids {
        insert_project(&store, id);
    }
    store
}

fn ingest(store: &mut TruthStore, batch: &IngestBatch, now_ms: i64) -> IngestReport {
    match store.ingest_batch(batch, now_ms).unwrap() {
        IngestOutcome::Applied(report) => report,
        other => panic!("expected Applied, got {other:?}"),
    }
}

/// One new source holding one session with the given `(dedupe_key, text)` events.
fn batch(locator: &str, session: &str, project: &str, events: &[(&str, &str)]) -> IngestBatch {
    let mut declared = make_session(session);
    declared.project_id = Some(ProjectId::from_raw(project));
    IngestBatch {
        provider: "claude_code".into(),
        locator: locator.into(),
        expected_cursor: None,
        next_cursor: make_cursor(10),
        fingerprint: None,
        parser_version: 1,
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

fn session_id(session: &str) -> SessionId {
    derive_session_id("claude_code", session)
}

fn event_id(key: &str) -> EventId {
    derive_event_id("claude_code", key)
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

    let plan = plan(&store, &PurgeTarget::Event(event_id("k1")));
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

    let plan = plan(&store, &PurgeTarget::Event(event_id("k1")));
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
        store
            .verify_evidence(&VerifyScope::Version(version), None, 2_010, 10)
            .unwrap();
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

    let plan = plan(&store, &PurgeTarget::Event(event_id("k1")));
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

    let plan = plan(&store, &PurgeTarget::Event(event_id("k1")));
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
    let mut store = store_with_projects(&["p1"]);
    let first = ingest(
        &mut store,
        &batch("/a", "s1", "p1", &[("k1", PHRASE), ("k2", "another line")]),
        1_900,
    );
    store
        .purge(&PurgeTarget::Event(event_id("k1")), 2_000)
        .unwrap();

    // The next batch no longer carries the deleted event, only the session's title.
    let mut later = batch("/a", "s1", "p1", &[("k3", "a new line")]);
    later.expected_cursor = Some(first.cursor);
    later.next_cursor = make_cursor(20);
    later.sessions[0].title = Some(PHRASE.into());
    later.sessions[0].vendor_meta = Some(json!({"summary": PHRASE}));
    ingest(&mut store, &later, 2_100);
    assert_eq!(session_text(&store, "s1"), (None, "{}".into(), Some(2_000)));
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
    store
        .purge(&PurgeTarget::Event(event_id("k1")), 2_000)
        .unwrap();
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
    assert_eq!(affected, BTreeSet::from([event_id("k1"), event_id("k2")]));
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

fn scalar(store: &TruthStore, sql: &str) -> String {
    store
        .connection()
        .query_row(sql, [], |r| r.get::<_, Option<String>>(0))
        .unwrap()
        .unwrap_or_default()
}

fn count(store: &TruthStore, sql: &str) -> i64 {
    store.connection().query_row(sql, [], |r| r.get(0)).unwrap()
}

/// Repeat a batch at the cursor it left behind; nothing at all may be written.
fn assert_replay_changes_nothing(store: &mut TruthStore, applied: &IngestBatch, now_ms: i64) {
    let mut replay = applied.clone();
    replay.expected_cursor = Some(applied.next_cursor.clone());
    let before = (full_snapshot(store), total_changes(store));
    ingest(store, &replay, now_ms);
    assert_eq!((full_snapshot(store), total_changes(store)), before);
}

fn verified(store: &mut TruthStore, version: &VersionId, now_ms: i64) -> VerifyBatchReport {
    store
        .verify_evidence(&VerifyScope::Version(version.clone()), None, now_ms, 10)
        .unwrap()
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

    let PurgeOutcome::Purged(report) = store
        .purge(&PurgeTarget::Event(event_id("k3")), 2_007)
        .unwrap()
    else {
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
fn an_older_parser_cannot_claim_an_event_for_a_session_that_never_had_it() {
    let mut store = store_with_projects(&["p1", "p2"]);
    let mut newer = batch("/a", "s1", "p1", &[("k1", PHRASE)]);
    newer.parser_version = 2;
    newer.events[0].parser_version = 2;
    ingest(&mut store, &newer, 1_900);

    let claim = batch("/b", "s2", "p2", &[("k1", "something else entirely")]);
    let report = ingest(&mut store, &claim, 1_901);
    assert_eq!((report.links_upserted, report.issues_recorded), (0, 1));
    assert_replay_changes_nothing(&mut store, &claim, 1_902);

    let mut request = base_project_req("p2", "note", PHRASE);
    request.native_session_id = Some("s2".into());
    request.quote = Some(PHRASE.into());
    let (_, version, _) = unwrap_written(store.remember(&request, 2_000).unwrap());
    assert_eq!(verified(&mut store, &version, 2_001).promoted, 0);
    store
        .purge(&PurgeTarget::Session(session_id("s2")), 2_002)
        .unwrap();
    assert_eq!(scalar(&store, "SELECT text FROM events"), PHRASE);

    // The same session read by an older parser is ordinary, and a fork with the same text is too.
    let mut older = batch("/c", "s1", "p1", &[("k1", "read differently before")]);
    older.events[0].ordinal = 7;
    let report = ingest(&mut store, &older, 2_003);
    assert_eq!((report.links_upserted, report.issues_recorded), (0, 0));
    let report = ingest(
        &mut store,
        &batch("/d", "fork", "p1", &[("k1", PHRASE)]),
        2_004,
    );
    assert_eq!((report.links_upserted, report.issues_recorded), (1, 0));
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
    store
        .purge(&PurgeTarget::Event(event_id("k1")), 2_000)
        .unwrap();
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
    let plan = plan(&store, &PurgeTarget::Event(event_id("k1")));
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
    assert_eq!(scalar(&store, "SELECT author_kind FROM events"), "human");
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
fn parents_declared_together_are_judged_together() {
    let pairs = |list: &[(&str, &str)]| -> Vec<(String, String)> {
        list.iter()
            .map(|(c, p)| ((*c).to_string(), (*p).to_string()))
            .collect()
    };
    let declare = |locator: &str, list: &[(&str, &str)]| {
        let mut batch = batch(locator, "unused", "p1", &[]);
        batch.sessions = list
            .iter()
            .map(|(child, parent)| {
                let mut session = make_session(child);
                session.parent_native_session_id = Some((*parent).into());
                session
            })
            .collect();
        batch
    };
    // (stored before, declared together, expected)
    let cases: [(&[_], &[_], &[_]); 5] = [
        // Turning a link around while moving its old child away.
        (
            &[("p", "c")],
            &[("c", "p"), ("p", "root")],
            &[("c", "p"), ("p", "root")],
        ),
        // A real loop: the first declaration wins, and the other session keeps no parent.
        (&[], &[("a", "b"), ("b", "a")], &[("a", "b")]),
        // The loser keeps its earlier parent if that is still possible.
        (
            &[("b", "z")],
            &[("a", "b"), ("b", "a")],
            &[("a", "b"), ("b", "z")],
        ),
        // Its earlier parent would close a loop now.
        (
            &[("b", "a")],
            &[("a", "x"), ("x", "b"), ("b", "a")],
            &[("a", "x"), ("x", "b")],
        ),
        // Against a session outside the batch.
        (&[("p", "c")], &[("c", "p")], &[("p", "c")]),
    ];
    for (stored, declared, expected) in cases {
        let mut store = store_with_projects(&["p1"]);
        ingest(&mut store, &declare("/a", stored), 1_900);
        let batch = declare("/b", declared);
        ingest(&mut store, &batch, 1_901);
        assert_eq!(parents(&store), pairs(expected), "{stored:?} {declared:?}");
        assert_replay_changes_nothing(&mut store, &batch, 1_902);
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
fn a_deleted_session_cannot_fail_the_batch_it_appears_in() {
    let mut store = store_with_projects(&["p1"]);
    ingest(
        &mut store,
        &batch("/a", "gone", "p1", &[("k1", "x")]),
        1_900,
    );
    store
        .purge(&PurgeTarget::Session(session_id("gone")), 2_000)
        .unwrap();
    let mut mixed = batch("/b", "ok", "p1", &[("k2", "normal")]);
    for name in ["gone", "not/valid"] {
        let mut skipped = make_session(name);
        skipped.project_id = Some(ProjectId::from_raw("missing"));
        mixed.sessions.push(skipped);
    }
    assert_eq!(ingest(&mut store, &mixed, 2_001).events_inserted, 1);

    mixed.locator = "/c".into();
    mixed.sessions[0].project_id = Some(ProjectId::from_raw("missing"));
    assert_eq!(
        store.ingest_batch(&mixed, 2_002).unwrap(),
        IngestOutcome::InvalidBatch(InvalidBatchReason::ProjectNotFound)
    );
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
fn a_known_author_survives_a_reparse_that_could_not_tell() {
    let author =
        "SELECT json_array(author_kind, author_basis, parser_version, vendor_meta) FROM events";
    let mut store = store_with_projects(&["p1"]);
    let mut source = batch("/a", "s1", "p1", &[("k1", PHRASE)]);
    let mut unknown = source.clone();
    unknown.events[0].author_kind = AuthorKind::Unknown;
    unknown.events[0].author_basis = "t3_unattributed".into();
    ingest(&mut store, &unknown, 1_900);

    source.expected_cursor = Some(source.next_cursor.clone());
    source.events[0].author_basis = "t3_user_web".into();
    source.events[0].vendor_meta = json!({"t3_message_id": "m1"});
    ingest(&mut store, &source, 1_901);
    let known = scalar(&store, author);
    assert!(
        known.contains("t3_user_web") && known.contains("m1"),
        "{known}"
    );

    unknown.expected_cursor = Some(unknown.next_cursor.clone());
    unknown.parser_version = 2;
    unknown.events[0].parser_version = 2;
    ingest(&mut store, &unknown, 1_902);
    assert_eq!(scalar(&store, author), known.replace(",1,", ",2,"));

    // Different text, quoted parts or rules need a new answer.
    let changes: [fn(&mut IngestBatch); 3] = [
        |batch| batch.events[0].text = "read differently now".into(),
        |batch| batch.events[0].quoted_spans = vec![QuotedSpan::new(0, 4)],
        |batch| batch.events[0].author_rule_version = 2,
    ];
    for (step, change) in changes.into_iter().enumerate() {
        let version = 3 + 2 * i64::try_from(step).unwrap();
        let mut known = source.clone();
        known.expected_cursor = Some(known.next_cursor.clone());
        known.events[0].parser_version = version;
        known.events[0].author_rule_version = 1;
        ingest(&mut store, &known, 1_903);
        assert!(scalar(&store, author).starts_with("[\"human\""), "{step}");
        let mut unsure = unknown.clone();
        unsure.events[0].parser_version = version + 1;
        change(&mut unsure);
        ingest(&mut store, &unsure, 1_904);
        assert!(scalar(&store, author).starts_with("[\"unknown\""), "{step}");
    }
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

    let plan = plan(&store, &PurgeTarget::Event(event_id("k1")));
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

    let plan = plan(&store, &PurgeTarget::Event(event_id("k1")));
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

    let outcome = store
        .purge(&PurgeTarget::Event(event_id("k2")), 2_003)
        .unwrap();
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
