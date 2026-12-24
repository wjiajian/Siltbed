//! What each session says about a message when several transcripts hold the same vendor key but do
//! not agree about it (§3.8). Only its own reading may serve as its evidence.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::json;
use siltbed_core::claims::is_content_conflict;
use siltbed_core::ids::{EventId, MemoryId, ProjectId, VersionId};
use siltbed_core::ingest::{NormalizedEvent, derive_session_id};
use siltbed_core::model::{AuthorKind, OriginKind, QuotedSpan, merge_quoted_spans};
use siltbed_core::trust::WriteActor;

use super::m2a_boundaries::{
    PHRASE, assert_replay_changes_nothing, batch, count, drain_verify, ingest, scalar,
    store_with_projects, verified,
};
use super::m2a_ingest::{full_snapshot, make_cursor, make_session, scan_dir_for_needle};
use super::randomized::XorShift64;
use super::{base_project_req, dump_rows, event_id, insert_project, total_changes, unwrap_written};
use crate::{
    ApproveOutcome, ArchiveOutcome, ArchiveRequest, IngestBatch, IngestOutcome, InvalidBatchReason,
    PurgeOutcome, PurgePlan, PurgePlanOutcome, PurgeTarget, RestoreOutcome, RevokeOutcome,
    TruthStore, count_events_sharing_text,
};

pub(super) type Change = fn(&mut IngestBatch);

pub(super) fn remember_quote(
    store: &mut TruthStore,
    project: &str,
    session: Option<&str>,
) -> VersionId {
    let mut request = base_project_req(project, "Policy", PHRASE);
    request.native_session_id = session.map(Into::into);
    request.quote = Some(PHRASE.into());
    unwrap_written(store.remember(&request, 2_000).unwrap()).1
}

/// How each session reads the message `k`, by the name of the session.
fn readings(store: &TruthStore) -> Vec<String> {
    dump_rows(
        store.connection(),
        "SELECT s.native_session_id, e.text, e.author_kind, e.origin_kind, e.author_basis,
                e.quoted_spans, e.t3_quoted_spans, e.occurred_at, e.vendor_meta, se.ordinal,
                se.parser_version, se.author_rule_version
         FROM session_events se
         JOIN sessions s ON s.id = se.session_id
         JOIN events e ON e.id = se.event_id
         WHERE e.dedupe_key = 'k'
         ORDER BY s.native_session_id",
    )
}

pub(super) fn as_harness(batch: &mut IngestBatch) {
    batch.events[0].author_kind = AuthorKind::Harness;
    batch.events[0].origin_kind = OriginKind::Unknown;
    batch.events[0].author_basis = "is_meta".into();
}

pub(super) fn as_unknown(batch: &mut IngestBatch) {
    batch.events[0].author_kind = AuthorKind::Unknown;
    batch.events[0].origin_kind = OriginKind::Unknown;
    batch.events[0].author_basis = "sdk_unattributed".into();
}

pub(super) fn as_pasted(batch: &mut IngestBatch) {
    batch.events[0].quoted_spans = vec![QuotedSpan::new(0, PHRASE.chars().count())];
}

pub(super) fn set_versions(batch: &mut IngestBatch, parser: i64, author_rules: i64) {
    batch.parser_version = parser;
    batch.author_rule_version = author_rules;
    for event in &mut batch.events {
        event.parser_version = parser;
        event.author_rule_version = author_rules;
    }
}

/// The same transcript read again, from where the last batch ended.
pub(super) fn reread(source: &IngestBatch, change: impl FnOnce(&mut IngestBatch)) -> IngestBatch {
    let mut again = source.clone();
    again.expected_cursor = Some(source.next_cursor.clone());
    again.next_cursor = make_cursor(source.next_cursor.byte_offset + 10);
    change(&mut again);
    again
}

#[test]
fn every_session_keeps_its_own_reading() {
    let readings_of_other: [Change; 6] = [
        as_harness,
        as_pasted,
        |batch| {
            as_unknown(batch);
            as_pasted(batch);
        },
        |batch| batch.events[0].text = "Something else was said here.".into(),
        |batch| batch.events[0].occurred_at = None,
        |batch| batch.events[0].occurred_at = Some(-100_000_000),
    ];
    for (case, change) in readings_of_other.into_iter().enumerate() {
        for versions in [(1, 1), (2, 1), (1, 2), (2, 2), (0, 1), (2, 0)] {
            for other_project in ["p1", "p2"] {
                for is_other_first in [false, true] {
                    let name = format!("{case} {versions:?} {other_project} {is_other_first}");
                    let mut other = batch("/b", "s2", other_project, &[("k", PHRASE)]);
                    set_versions(&mut other, versions.0, versions.1);
                    change(&mut other);
                    let sources = [batch("/a", "s1", "p1", &[("k", PHRASE)]), other];

                    let alone = sources.each_ref().map(|source| {
                        let mut store = store_with_projects(&["p1", "p2"]);
                        ingest(&mut store, source, 1_900);
                        readings(&store)
                    });
                    let mut store = store_with_projects(&["p1", "p2"]);
                    let mut order = sources.each_ref();
                    if is_other_first {
                        order.reverse();
                    }
                    for source in order {
                        let report = ingest(&mut store, source, 1_900);
                        assert_eq!((report.events_inserted, report.links_upserted), (1, 1));
                    }
                    assert_eq!(readings(&store), alone.concat(), "{name}");
                    assert_eq!(count(&store, "SELECT count(*) FROM ingest_issues"), 0);
                    for source in order {
                        assert_replay_changes_nothing(&mut store, source, 1_950);
                    }

                    for (project, session, promoted) in [("p1", "s1", 1), (other_project, "s2", 0)]
                    {
                        let version = remember_quote(&mut store, project, Some(session));
                        let report = verified(&mut store, &version, 2_100);
                        assert_eq!(report.promoted, promoted, "{name} {session}");
                    }
                }
            }
        }
    }
}

#[test]
fn sessions_that_agree_share_one_event() {
    let mut store = store_with_projects(&["p1", "p2"]);
    let first = batch("/a", "s1", "p1", &[("k", PHRASE)]);
    ingest(&mut store, &first, 1_900);
    let mut second = batch("/b", "s2", "p2", &[("k", PHRASE)]);
    second.events[0].ordinal = 7;
    set_versions(&mut second, 3, 4);
    let report = ingest(&mut store, &second, 1_901);
    assert_eq!((report.events_inserted, report.events_unchanged), (0, 1));
    assert_eq!(report.affected_event_ids, [event_id(&store, "k")]);

    // The other session comes to read it differently, and then the same again.
    let harness = reread(&second, |batch| {
        set_versions(batch, 3, 5);
        as_harness(batch);
    });
    let report = ingest(&mut store, &harness, 1_902);
    assert_eq!((report.events_updated, report.links_upserted), (1, 1));
    assert_eq!(report.affected_event_ids.len(), 2, "the event it left too");
    let back = reread(&harness, |batch| {
        set_versions(batch, 3, 6);
        batch.events[0] = NormalizedEvent {
            parser_version: 3,
            author_rule_version: 6,
            ..second.events[0].clone()
        };
    });
    let report = ingest(&mut store, &back, 1_903);
    assert_eq!((report.events_updated, report.events_inserted), (1, 0));
    assert_eq!(report.affected_event_ids, [event_id(&store, "k")]);
    assert_eq!(
        scalar(
            &store,
            "SELECT group_concat(op, ' ') FROM (SELECT op FROM change_log ORDER BY seq)"
        ),
        "upsert upsert upsert upsert delete upsert"
    );
}

#[test]
fn a_session_that_takes_the_author_back_loses_its_evidence() {
    let mut store = store_with_projects(&["p1", "p2"]);
    let sources = [("s1", "p1"), ("s2", "p2")].map(|(session, project)| {
        batch(&format!("/{session}"), session, project, &[("k", PHRASE)])
    });
    let _versions = sources.each_ref().map(|source| {
        ingest(&mut store, source, 1_900);
        let session = &source.sessions[0];
        let project = session.project_id.as_ref().unwrap();
        remember_quote(
            &mut store,
            project.as_str(),
            Some(&session.native_session_id),
        )
    });
    assert_eq!(drain_verify(&mut store, 2_100).promoted, 2);

    ingest(&mut store, &reread(&sources[1], as_harness), 2_200);
    let report = drain_verify(&mut store, 2_201);
    assert_eq!(
        (report.still_valid, report.revoked, report.stale),
        (1, 1, 1)
    );
    let effective = "SELECT group_concat(project_id) FROM memories
                     WHERE effective_basis = 'human_verbatim'";
    assert_eq!(scalar(&store, effective), "p1");
}

#[test]
fn evidence_stays_valid_while_a_message_is_read_anew() {
    let mut store = store_with_projects(&["p1"]);
    let source = batch("/a", "s1", "p1", &[("k", PHRASE)]);
    ingest(&mut store, &source, 1_900);
    let version = remember_quote(&mut store, "p1", Some("s1"));
    assert_eq!(verified(&mut store, &version, 2_100).promoted, 1);
    let old = event_id(&store, "k");

    let again = reread(&source, |batch| {
        set_versions(batch, 2, 1);
        batch.events[0].vendor_meta = json!({"model": "newer"});
    });
    let report = ingest(&mut store, &again, 2_200);
    let new = event_id(&store, "k");
    assert_ne!(old, new);
    assert_eq!(report.affected_event_ids, std::slice::from_ref(&new));
    assert_eq!(verified(&mut store, &version, 2_201).still_valid, 1);
    assert_eq!(
        scalar(&store, "SELECT event_id FROM memory_evidence"),
        new.as_str()
    );
}

/// What a session makes of a message it knows, for both readings under the versions given as
/// `(parser, author rules)`.
// (author, transcript quoted chars, T3 quoted chars)
type ClaimSide = (&'static str, usize, usize);
type ClaimCase = (ClaimSide, ClaimSide, (i64, i64), ClaimSide);

const CLAIM_TRANSITION_CASES: [ClaimCase; 45] = [
    // T3 Code is heard of late: transcript spans union, T3 spans come from the T3 verdict.
    (("pending", 2, 0), ("t3", 0, 5), (1, 1), ("t3", 2, 5)),
    (("pending", 2, 0), ("t3", 3, 4), (1, 1), ("t3", 3, 4)),
    // Pending outweighs transcript-claimed human so an uncorroborated copy cannot pass as human.
    (
        ("pending", 0, 0),
        ("human", 0, 0),
        (1, 1),
        ("pending", 0, 0),
    ),
    (
        ("pending", 0, 0),
        ("harness", 0, 0),
        (1, 1),
        ("harness", 0, 0),
    ),
    // Subsequent T3 verdicts replace T3 spans while unioning transcript spans.
    (("t3", 2, 5), ("t3", 1, 2), (1, 1), ("t3", 2, 2)),
    (("t3", 2, 5), ("t3 agent", 4, 0), (1, 1), ("t3 agent", 4, 0)),
    (("t3 agent", 1, 5), ("t3", 3, 2), (1, 1), ("t3", 3, 2)),
    // `t3_unmatched` is a T3 verdict: it revokes prior T3 human + T3 spans (same or newer parser),
    // is replaced by a later T3 human verdict, and is preserved when a later pass stays pending.
    (
        ("t3", 2, 5),
        ("t3 unmatched", 1, 0),
        (1, 1),
        ("t3 unmatched", 2, 0),
    ),
    (
        ("t3", 3, 4),
        ("t3 unmatched", 1, 0),
        (2, 1),
        ("t3 unmatched", 1, 0),
    ),
    (("t3 unmatched", 2, 0), ("t3", 1, 4), (1, 1), ("t3", 2, 4)),
    (
        ("t3 unmatched", 2, 0),
        ("pending", 4, 0),
        (1, 1),
        ("t3 unmatched", 4, 0),
    ),
    (
        ("t3 unmatched", 3, 0),
        ("pending", 1, 0),
        (2, 1),
        ("t3 unmatched", 1, 0),
    ),
    // T3 unavailable on a later pass: same versions keep T3 author + T3 spans and union
    // transcript spans; newer parser (same author rules) compares prior T3 against new author
    // via the normal weight rules while taking the newer parser's transcript spans; newer
    // author rules replace everything.
    (("t3", 0, 4), ("pending", 0, 0), (1, 1), ("t3", 0, 4)),
    (("t3", 0, 4), ("pending", 5, 0), (1, 1), ("t3", 5, 4)),
    (("t3", 3, 4), ("pending", 1, 0), (2, 1), ("t3", 1, 4)),
    (
        ("t3 agent", 3, 4),
        ("human", 1, 0),
        (2, 1),
        ("t3 agent", 1, 4),
    ),
    (("t3", 3, 4), ("human", 1, 0), (2, 1), ("t3", 1, 4)),
    (
        ("t3 agent", 3, 4),
        ("harness", 1, 0),
        (2, 1),
        ("harness", 1, 0),
    ),
    (("t3 agent", 3, 4), ("t3", 1, 2), (2, 1), ("t3", 1, 2)),
    (("t3", 3, 4), ("pending", 0, 0), (1, 2), ("pending", 0, 0)),
    (
        ("human", 3, 0),
        ("pending", 0, 0),
        (1, 1),
        ("pending", 3, 0),
    ),
    (
        ("human", 3, 0),
        ("pending", 0, 0),
        (2, 1),
        ("pending", 0, 0),
    ),
    // Parser upgrade with unchanged author rules also keeps prior pending in play against human;
    // bumping author_rule replaces it.
    (
        ("pending", 3, 0),
        ("human", 1, 0),
        (2, 1),
        ("pending", 1, 0),
    ),
    (("pending", 3, 0), ("human", 1, 0), (1, 2), ("human", 1, 0)),
    // Under the same rules, a T3 verdict outweighs plain human without erasing pasted spans.
    (("human", 5, 0), ("t3", 0, 0), (1, 1), ("t3", 5, 0)),
    (("t3", 0, 0), ("human", 5, 0), (1, 1), ("t3", 5, 0)),
    (
        ("human", 2, 0),
        ("t3 agent", 0, 3),
        (1, 1),
        ("t3 agent", 2, 3),
    ),
    (
        ("t3 agent", 2, 4),
        ("human", 3, 0),
        (1, 1),
        ("t3 agent", 3, 4),
    ),
    (("human", 0, 0), ("human", 5, 0), (1, 1), ("human", 5, 0)),
    (("human", 5, 0), ("human", 0, 0), (1, 1), ("human", 5, 0)),
    // Settled non-human overrides author and clears T3 spans, while transcript spans always union.
    (
        ("pending", 3, 0),
        ("harness", 0, 0),
        (1, 1),
        ("harness", 3, 0),
    ),
    (
        ("human", 3, 0),
        ("harness", 0, 0),
        (1, 1),
        ("harness", 3, 0),
    ),
    (
        ("t3 agent", 3, 5),
        ("harness", 1, 0),
        (1, 1),
        ("harness", 3, 0),
    ),
    (
        ("harness", 0, 0),
        ("pending", 3, 0),
        (1, 1),
        ("harness", 3, 0),
    ),
    (
        ("harness", 0, 0),
        ("human", 3, 0),
        (1, 1),
        ("harness", 3, 0),
    ),
    (
        ("harness", 1, 0),
        ("t3 agent", 3, 5),
        (1, 1),
        ("harness", 3, 0),
    ),
    (
        ("harness", 1, 0),
        ("harness", 3, 0),
        (1, 1),
        ("harness", 3, 0),
    ),
    // Same-version content conflict always sets `unknown/content_conflict`, preserves
    // transcript spans, and clears T3 spans regardless of previous author.
    (
        ("human", 3, 0),
        ("other", 0, 0),
        (1, 1),
        ("in conflict", 3, 0),
    ),
    (
        ("pending", 3, 0),
        ("other", 0, 0),
        (1, 1),
        ("in conflict", 3, 0),
    ),
    (
        ("t3 agent", 3, 5),
        ("other", 0, 0),
        (1, 1),
        ("in conflict", 3, 0),
    ),
    (
        ("harness", 3, 0),
        ("other", 0, 0),
        (1, 1),
        ("in conflict", 3, 0),
    ),
    (
        ("in conflict", 2, 0),
        ("t3", 4, 5),
        (1, 1),
        ("in conflict", 4, 0),
    ),
    // A newer reading replaces an older one, and never the other way round.
    (("harness", 5, 0), ("human", 0, 0), (2, 1), ("human", 0, 0)),
    (
        ("in conflict", 5, 0),
        ("human", 0, 0),
        (1, 2),
        ("human", 0, 0),
    ),
    (("human", 0, 0), ("harness", 5, 0), (2, 0), ("human", 0, 0)),
];

#[test]
fn a_session_changes_its_mind_only_for_a_reason() {
    let read = |(author, quoted, t3_quoted): ClaimSide| {
        let mut source = batch("/a", "s1", "p1", &[("k", PHRASE)]);
        let event = &mut source.events[0];
        (event.author_kind, event.origin_kind, event.author_basis) = match author {
            "pending" => (
                AuthorKind::Unknown,
                OriginKind::Unknown,
                "t3_unattributed".into(),
            ),
            "t3" => (AuthorKind::Human, OriginKind::Direct, "t3_user_web".into()),
            "t3 agent" => (AuthorKind::Agent, OriginKind::Delegated, "t3_agent".into()),
            "t3 unmatched" => (
                AuthorKind::Unknown,
                OriginKind::Unknown,
                "t3_unmatched".into(),
            ),
            "in conflict" => (
                AuthorKind::Unknown,
                OriginKind::Unknown,
                "content_conflict".into(),
            ),
            "human" | "other" => (AuthorKind::Human, OriginKind::Direct, "typed".into()),
            _ => (AuthorKind::Harness, OriginKind::Unknown, "is_meta".into()),
        };
        if author == "other" {
            event.text = "Something else was said here.".into();
        }
        if quoted > 0 {
            event.quoted_spans = vec![QuotedSpan::new(0, quoted)];
        }
        if t3_quoted > 0 {
            event.t3_quoted_spans = vec![QuotedSpan::new(10, 10 + t3_quoted)];
        }
        source
    };
    for (old, new, versions, expected) in CLAIM_TRANSITION_CASES {
        let name = format!("{old:?} {new:?} {versions:?}");
        let mut store = store_with_projects(&["p1"]);
        let first = read(old);
        ingest(&mut store, &first, 1_900);
        let second = reread(&first, |batch| {
            batch.events = read(new).events;
            set_versions(batch, versions.0, versions.1);
        });
        ingest(&mut store, &second, 1_901);
        let settled = scalar(
            &store,
            "SELECT json_array(text, author_kind, origin_kind, author_basis, quoted_spans, t3_quoted_spans) FROM events",
        );
        let issues = "SELECT COALESCE(group_concat(reason), '') FROM ingest_issues";
        let is_contradicted = new.0 == "other";
        let issue = ["", "dedupe_content_conflict"][usize::from(is_contradicted)];
        assert_eq!(scalar(&store, issues), issue, "{name}");
        assert_replay_changes_nothing(&mut store, &second, 1_902);

        let mut expect = store_with_projects(&["p1"]);
        ingest(&mut expect, &read(expected), 1_900);
        let expected = scalar(
            &expect,
            "SELECT json_array(text, author_kind, origin_kind, author_basis, quoted_spans, t3_quoted_spans) FROM events",
        );
        assert_eq!(settled, expected, "{name}");
    }
}

#[test]
fn a_message_stays_with_the_source_it_was_first_read_from() {
    let mut store = store_with_projects(&["p1"]);
    let copies = ["/a", "/b"].map(|locator| batch(locator, "s1", "p1", &[("k", PHRASE)]));
    let source = "SELECT COALESCE((SELECT locator FROM sources WHERE id = source_id), 'none')
                  FROM session_events";
    ingest(&mut store, &copies[0], 1_900);
    ingest(&mut store, &copies[1], 1_900);
    assert_eq!(scalar(&store, source), "/a");
    assert_replay_changes_nothing(&mut store, &copies[0], 1_950);
    assert_replay_changes_nothing(&mut store, &copies[1], 1_950);

    let delete = "DELETE FROM sources WHERE locator = '/a'";
    store.connection().execute(delete, []).unwrap();
    assert_eq!(scalar(&store, source), "none");
    let again = reread(&copies[1], |_| {});
    assert_eq!(ingest(&mut store, &again, 2_000).links_upserted, 1);
    assert_eq!(scalar(&store, source), "/b");
}

#[test]
fn quoting_the_same_characters_in_pieces_is_no_other_reading() {
    let mut store = store_with_projects(&["p1"]);
    let spans = [
        vec![(0, 9)],
        vec![(4, 9), (0, 4)],
        vec![(0, 6), (2, 9), (5, 5)],
    ];
    for (session, spans) in ["s1", "s2", "s3"].into_iter().zip(spans) {
        let mut source = batch(&format!("/{session}"), session, "p1", &[("k", PHRASE)]);
        let spans = spans
            .into_iter()
            .map(|(start, end)| QuotedSpan::new(start, end));
        source.events[0].quoted_spans = spans.collect();
        ingest(&mut store, &source, 1_900);
    }
    assert_eq!(count(&store, "SELECT count(*) FROM events"), 1);
}

#[test]
fn an_event_is_not_tried_as_evidence_for_another_session() {
    let mut store = store_with_projects(&["p1"]);
    remember_quote(&mut store, "p1", Some("s1"));
    let _ = drain_verify(&mut store, 2_001);
    for (session, processed) in [("s2", 0), ("s1", 1)] {
        let source = batch(&format!("/{session}"), session, "p1", &[(session, PHRASE)]);
        ingest(&mut store, &source, 2_100);
        let report = drain_verify(&mut store, 2_200);
        assert_eq!((report.processed, report.promoted), (processed, processed));
    }
}

#[test]
fn a_message_read_differently_by_two_sessions_is_one_candidate() {
    for (is_other_pasted, promoted) in [(false, 1), (true, 0)] {
        for names in [["s1", "s2"], ["s2", "s1"]] {
            let mut store = store_with_projects(&["p1"]);
            let [plain, other] =
                names.map(|name| batch(&format!("/{name}"), name, "p1", &[("k", PHRASE)]));
            let other = reread(&other, |batch| {
                batch.expected_cursor = None;
                batch.events[0].vendor_meta = json!({"model": "other"});
                if is_other_pasted {
                    as_pasted(batch);
                }
            });
            ingest(&mut store, &plain, 1_900);
            ingest(&mut store, &other, 1_900);
            assert_eq!(count(&store, "SELECT count(*) FROM events"), 2);
            // Whoever wrote the memory did not say in which session.
            let version = remember_quote(&mut store, "p1", None);
            let report = verified(&mut store, &version, 2_100);
            assert_eq!((report.ambiguous, report.promoted), (0, promoted));
            assert_eq!(report.promoted + report.matched_not_promoted, 1);
        }
    }
}

#[test]
fn deleting_a_message_deletes_it_as_every_session_has_it() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("store.db");
    let mut store = TruthStore::open(&path).unwrap();
    insert_project(&store, "p1");
    insert_project(&store, "p2");
    let sources = [("s1", "p1"), ("s2", "p2")].map(|(session, project)| {
        let mut source = batch(&format!("/{session}"), session, project, &[("k", PHRASE)]);
        source.sessions[0].title = Some(PHRASE.into());
        source.sessions[0].vendor_meta = Some(json!({"summary": PHRASE}));
        source
    });
    for source in &sources {
        ingest(&mut store, source, 1_900);
    }
    let bound = remember_quote(&mut store, "p2", Some("s2"));
    assert_eq!(verified(&mut store, &bound, 2_100).promoted, 1);
    let mut copy = base_project_req("p2", "Copy", PHRASE);
    copy.native_session_id = Some("elsewhere".into());
    unwrap_written(store.remember(&copy, 2_000).unwrap());

    // The first session no longer says what the second one still does.
    let reread = reread(&sources[0], |batch| {
        set_versions(batch, 1, 2);
        as_harness(batch);
    });
    let report = ingest(&mut store, &reread, 2_200);
    assert_eq!(report.affected_event_ids.len(), 2);
    let of_first = scalar(
        &store,
        "SELECT id FROM events WHERE author_kind = 'harness'",
    );
    let target = PurgeTarget::Event(siltbed_core::ids::EventId::from_raw(of_first));
    assert_eq!(count_events_sharing_text(&store, &target).unwrap(), Some(0));
    let PurgeOutcome::Purged(report) = store.purge(&target, 2_300).unwrap() else {
        panic!("expected a purge");
    };
    assert_eq!((report.events_deleted, report.memories_deleted), (2, 2));
    assert_eq!(report.sessions_text_purged, 2);
    assert_eq!(report.tombstones_written - 1, 2 * report.memories_deleted);
    assert!(report.wal_truncated);
    for source in &sources {
        let mut again = source.clone();
        again.locator = format!("{}-again", source.locator);
        assert_eq!(
            ingest(&mut store, &again, 2_400).skipped_tombstoned_events,
            1
        );
    }
    drop(store);
    assert_eq!(
        scan_dir_for_needle(dir.path(), PHRASE.as_bytes()),
        Vec::<String>::new()
    );
}

#[test]
fn a_batch_must_come_from_one_parser_and_one_transcript() {
    let mixes: [(Change, InvalidBatchReason); 5] = [
        (
            |batch| batch.events[1].parser_version = 2,
            InvalidBatchReason::MixedVersions,
        ),
        (
            |batch| batch.events[1].author_rule_version = 2,
            InvalidBatchReason::MixedVersions,
        ),
        (
            |batch| batch.parser_version = 2,
            InvalidBatchReason::MixedVersions,
        ),
        (
            |batch| batch.sessions.push(make_session("c")),
            InvalidBatchReason::SeveralSessions,
        ),
        (
            |batch| batch.events[1].native_session_id = "c".into(),
            InvalidBatchReason::UndeclaredSession,
        ),
    ];
    let mut store = store_with_projects(&["p"]);
    for (mix, reason) in mixes {
        let mut invalid = batch("/b", "b", "p", &[("k", "old"), ("k", "new")]);
        mix(&mut invalid);
        let before = (full_snapshot(&store), total_changes(&store));
        assert_eq!(
            store.ingest_batch(&invalid, 100).unwrap(),
            IngestOutcome::InvalidBatch(reason)
        );
        assert_eq!((full_snapshot(&store), total_changes(&store)), before);
    }
}

#[test]
fn several_readings_in_one_batch_are_merged_one_by_one() {
    let mut store = store_with_projects(&["p"]);
    let events = [
        ("k", "old"),
        ("j", "same"),
        ("k", "new"),
        ("j", "same"),
        ("k", "old"),
    ];
    let mut source = batch("/b", "b", "p", &events);
    source.events[1].quoted_spans = vec![QuotedSpan::new(0, 1)];
    source.events[3].quoted_spans = vec![QuotedSpan::new(1, 2)];
    source.events[4].occurred_at = None;
    let report = ingest(&mut store, &source, 100);
    assert_eq!((report.events_inserted, report.events_unchanged), (2, 3));
    assert_eq!(
        scalar(
            &store,
            "SELECT group_concat(text || author_basis || quoted_spans || ordinal, ' ')
             FROM (SELECT * FROM events e JOIN session_events se ON se.event_id = e.id
                   ORDER BY ordinal)"
        ),
        r#"oldcontent_conflict[]0 sameorigin_human[{"char_start":0,"char_end":2}]1"#
    );
    let issues = "SELECT group_concat(position || reason) FROM ingest_issues";
    assert_eq!(scalar(&store, issues), "event:b#0dedupe_content_conflict");
    assert_replay_changes_nothing(&mut store, &source, 200);
}

#[test]
fn a_reading_that_cannot_be_used_changes_nothing() {
    for position in [0, 2] {
        let mut store = store_with_projects(&["p1"]);
        let mut events = vec![("k", PHRASE), ("other", "kept")];
        events.insert(position, ("k", "broken"));
        let mut source = batch("/a", "s1", "p1", &events);
        source.events[position].quoted_spans = vec![QuotedSpan::new(0, 99)];
        let report = ingest(&mut store, &source, 1_900);
        assert_eq!(
            (report.events_inserted, report.skipped_invalid_events),
            (2, 1)
        );
        let reasons = "SELECT group_concat(reason) FROM ingest_issues";
        assert_eq!(scalar(&store, reasons), "invalid_span");
        let version = remember_quote(&mut store, "p1", Some("s1"));
        assert_eq!(verified(&mut store, &version, 2_100).promoted, 1);
        assert_replay_changes_nothing(&mut store, &source, 2_200);
    }
}

/// What a session was last heard to say about a message.
#[derive(Clone, Debug, PartialEq)]
struct Claim {
    text: String,
    author: (AuthorKind, OriginKind, String),
    quoted: Vec<QuotedSpan>,
    t3_quoted: Vec<QuotedSpan>,
    occurred_at: Option<i64>,
    note: i64,
    ordinal: i64,
    parser: i64,
    author_rules: i64,
}

impl Claim {
    fn is_pending(&self) -> bool {
        matches!(
            self.author.2.as_str(),
            "sdk_unattributed" | "t3_unattributed"
        )
    }

    fn is_from_t3(&self) -> bool {
        self.author.2.starts_with("t3_") && !self.is_pending()
    }

    fn is_transcript_human(&self) -> bool {
        self.author.0 == AuthorKind::Human && !self.is_pending() && !self.is_from_t3()
    }

    fn is_settled(&self) -> bool {
        !self.is_pending() && !self.is_from_t3() && !self.is_transcript_human()
    }

    fn prefer_new_author(&self, new: &Self) -> bool {
        if self.is_settled() {
            false
        } else if new.is_settled() || new.is_from_t3() {
            true
        } else if self.is_from_t3() || self.is_pending() {
            false
        } else {
            new.is_pending()
        }
    }

    /// The rules of §3.8, written down independently from the specification text. Returns whether
    /// the claims contradict.
    fn revise(&mut self, new: &Self) -> bool {
        let is_older = new.parser < self.parser || new.author_rules < self.author_rules;
        let is_newer = new.parser > self.parser || new.author_rules > self.author_rules;
        let says_the_same = self.text == new.text && self.occurred_at == new.occurred_at;
        let quoted_by_both =
            merge_quoted_spans(&[self.quoted.clone(), new.quoted.clone()].concat());
        if is_older {
            return false;
        }
        if is_newer {
            let keep_prior_author = says_the_same
                && self.author_rules == new.author_rules
                && (self.is_pending() || self.is_from_t3());
            let old = std::mem::replace(self, new.clone());
            if keep_prior_author && !old.prefer_new_author(new) {
                self.author = old.author;
                self.t3_quoted = old.t3_quoted;
            }
            if !self.is_from_t3() {
                self.t3_quoted.clear();
            }
            return false;
        }
        if !says_the_same {
            let basis = "content_conflict".to_string();
            self.author = (AuthorKind::Unknown, OriginKind::Unknown, basis);
            self.t3_quoted.clear();
            return true;
        }
        self.quoted = quoted_by_both;
        if self.prefer_new_author(new) {
            self.author = new.author.clone();
            self.t3_quoted = if new.is_from_t3() {
                new.t3_quoted.clone()
            } else {
                Vec::new()
            };
        }
        false
    }
}

fn stored_claims(store: &TruthStore) -> BTreeMap<(String, String), Claim> {
    let conn = store.connection();
    let mut statement = conn
        .prepare(
            "SELECT s.native_session_id, e.dedupe_key, e.text, e.author_kind, e.origin_kind,
                    e.author_basis, e.quoted_spans, e.t3_quoted_spans, e.occurred_at,
                    json_extract(e.vendor_meta, '$.note'), se.ordinal,
                    se.parser_version, se.author_rule_version
             FROM session_events se
             JOIN sessions s ON s.id = se.session_id
             JOIN events e ON e.id = se.event_id",
        )
        .unwrap();
    let rows: Vec<_> = statement
        .query_map([], |row| {
            let kinds: [String; 2] = [row.get(3)?, row.get(4)?];
            let quoted: String = row.get(6)?;
            let t3_quoted: String = row.get(7)?;
            Ok((
                (row.get(0)?, row.get(1)?),
                Claim {
                    text: row.get(2)?,
                    author: (
                        kinds[0].parse().unwrap(),
                        kinds[1].parse().unwrap(),
                        row.get(5)?,
                    ),
                    quoted: serde_json::from_str(&quoted).unwrap(),
                    t3_quoted: serde_json::from_str(&t3_quoted).unwrap(),
                    occurred_at: row.get(8)?,
                    note: row.get(9)?,
                    ordinal: row.get(10)?,
                    parser: row.get(11)?,
                    author_rules: row.get(12)?,
                },
            ))
        })
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    let claims: BTreeMap<_, _> = rows.iter().cloned().collect();
    assert_eq!(claims.len(), rows.len(), "one reading per session");
    claims
}

/// Generate random claims whose transcript `quoted_spans` and `t3_quoted_spans` are drawn
/// independently and need not contain one another (§3.8).
fn random_claims(rng: &mut XorShift64, versions: (i64, i64)) -> Vec<(&'static str, Claim)> {
    let verdicts = [(); 2].map(|()| {
        let kind = rng.next_usize(4);
        let t3_span = (kind != 3 && rng.next_usize(4) == 0).then(|| {
            let start = rng.next_usize(10);
            let len = 1 + rng.next_usize(8);
            QuotedSpan::new(start, start + len)
        });
        (kind, t3_span)
    });
    let mut claims: Vec<(&'static str, Claim)> = (0..=rng.next_usize(3))
        .zip(0..)
        .map(|(_, ordinal)| {
            let key = ["k0", "k1"][rng.next_usize(2)];
            let start = ["Always", "Always", "Sometimes"][rng.next_usize(3)];
            let (kind, origin, basis) = [
                (AuthorKind::Human, OriginKind::Direct, "typed"),
                (AuthorKind::Human, OriginKind::Direct, "t3_user_web"),
                (AuthorKind::Unknown, OriginKind::Unknown, "sdk_unattributed"),
                (AuthorKind::Harness, OriginKind::Unknown, "is_meta"),
                (AuthorKind::Agent, OriginKind::Delegated, "t3_agent"),
                (AuthorKind::Unknown, OriginKind::Unknown, "t3_unmatched"),
            ][rng.next_usize(6)];
            let quoted = if rng.next_usize(4) == 0 {
                let start_at = rng.next_usize(10);
                let len = 1 + rng.next_usize(8);
                vec![QuotedSpan::new(start_at, start_at + len)]
            } else {
                Vec::new()
            };
            let claim = Claim {
                text: format!("{start} keep the {key} marker in every report"),
                author: (kind, origin, basis.into()),
                quoted,
                t3_quoted: Vec::new(),
                occurred_at: [Some(1_800), Some(1_800), None][rng.next_usize(3)],
                note: i64::try_from(rng.next_usize(2)).unwrap(),
                ordinal,
                parser: versions.0,
                author_rules: versions.1,
            };
            (key, claim)
        })
        .collect();
    for (key, claim) in claims.iter_mut().filter(|(_, claim)| claim.is_from_t3()) {
        let (verdict_kind, t3_span) = verdicts[usize::from(*key == "k1")];
        claim.author = match verdict_kind {
            0 | 1 => (AuthorKind::Human, OriginKind::Direct, "t3_user_web".into()),
            2 => (AuthorKind::Agent, OriginKind::Delegated, "t3_agent".into()),
            _ => (
                AuthorKind::Unknown,
                OriginKind::Unknown,
                "t3_unmatched".into(),
            ),
        };
        claim.t3_quoted = t3_span.into_iter().collect();
    }
    claims
}

fn batch_of_claims(
    locator: &str,
    session: &str,
    project: &str,
    claims: &[(&str, Claim)],
) -> IngestBatch {
    let texts: Vec<(&str, &str)> = claims
        .iter()
        .map(|(key, claim)| (*key, claim.text.as_str()))
        .collect();
    let mut source = batch(locator, session, project, &texts);
    for (event, (_, claim)) in source.events.iter_mut().zip(claims) {
        (event.author_kind, event.origin_kind, event.author_basis) = claim.author.clone();
        event.quoted_spans.clone_from(&claim.quoted);
        event.t3_quoted_spans.clone_from(&claim.t3_quoted);
        event.occurred_at = claim.occurred_at;
        event.vendor_meta = json!({"note": claim.note});
    }
    source
}

/// What the store holds of each session apart from the times it was told, and the issues.
fn held(store: &TruthStore) -> (BTreeMap<(String, String), Claim>, Vec<String>) {
    let issues = "SELECT s.locator, i.position, i.reason, i.byte_len
                  FROM ingest_issues i JOIN sources s ON s.id = i.source_id
                  ORDER BY s.locator, i.position, i.reason";
    (stored_claims(store), dump_rows(store.connection(), issues))
}

/// Split a batch into pieces of random sizes (`1..=2` events per piece) with chained cursors.
fn split_into_pieces(whole: &IngestBatch, rng: &mut XorShift64) -> Vec<IngestBatch> {
    let mut left = whole.events.clone();
    let mut cursor = None;
    let mut pieces = Vec::new();
    for at in 1.. {
        let rest = left.split_off((1 + rng.next_usize(2)).min(left.len()));
        let mut piece = whole.clone();
        piece.events = std::mem::replace(&mut left, rest);
        piece.expected_cursor = cursor;
        piece.next_cursor = make_cursor(at);
        cursor = Some(piece.next_cursor.clone());
        pieces.push(piece);
        if left.is_empty() {
            return pieces;
        }
    }
    unreachable!()
}

/// Bidirectional logical-ID mapping so dynamically created memories/versions (which receive
/// distinct `UUIDv7` values in `whole` and `split`) can be compared strictly without dropping unknown IDs.
#[derive(Clone, Default)]
struct LogicalIdMap {
    mem_to_logical: BTreeMap<String, String>,
    logical_to_mem: BTreeMap<String, String>,
    ver_to_logical: BTreeMap<String, String>,
}

impl LogicalIdMap {
    fn register_memory(&mut self, logical: &str, mem_id: &str) {
        self.mem_to_logical
            .insert(mem_id.to_string(), logical.to_string());
        self.logical_to_mem
            .insert(logical.to_string(), mem_id.to_string());
    }

    fn register_version(&mut self, logical: &str, ver_id: &str) {
        self.ver_to_logical
            .insert(ver_id.to_string(), logical.to_string());
    }

    fn mem_logical(&self, mem_id: &str) -> String {
        self.mem_to_logical
            .get(mem_id)
            .unwrap_or_else(|| panic!("unmapped memory id {mem_id}"))
            .clone()
    }

    fn opt_mem_logical(&self, mem_id: Option<&str>) -> Option<String> {
        mem_id.map(|id| self.mem_logical(id))
    }

    fn ver_logical(&self, ver_id: &str) -> String {
        self.ver_to_logical
            .get(ver_id)
            .unwrap_or_else(|| panic!("unmapped version id {ver_id}"))
            .clone()
    }

    fn opt_ver_logical(&self, ver_id: Option<&str>) -> Option<String> {
        ver_id.map(|id| self.ver_logical(id))
    }

    fn mem_id(&self, logical: &str) -> MemoryId {
        MemoryId::from_raw(
            self.logical_to_mem
                .get(logical)
                .unwrap_or_else(|| panic!("unknown logical memory {logical}"))
                .clone(),
        )
    }
}

#[derive(Debug, PartialEq, Eq)]
struct NormalizedPurgePlan {
    sessions_to_delete: usize,
    events_to_delete: usize,
    memories_to_delete: usize,
    projects_to_scrub: usize,
    sessions_to_scrub_text: usize,
    deleted_memories: Vec<(String, String, bool)>,
    superseded_to_archive: Vec<String>,
    retained_memories: Vec<(String, String)>,
}

fn normalize_purge_plan(plan: PurgePlan, ids: &LogicalIdMap) -> NormalizedPurgePlan {
    let mut deleted_memories: Vec<(String, String, bool)> = plan
        .deleted_memories
        .into_iter()
        .map(|n| {
            (
                ids.mem_logical(n.memory_id.as_str()),
                format!("{:?}", n.reason),
                n.pinned,
            )
        })
        .collect();
    deleted_memories.sort();
    let mut superseded_to_archive: Vec<String> = plan
        .superseded_to_archive
        .into_iter()
        .map(|id| ids.mem_logical(id.as_str()))
        .collect();
    superseded_to_archive.sort();
    let mut retained_memories: Vec<(String, String)> = plan
        .retained_memories
        .into_iter()
        .map(|n| {
            (
                ids.mem_logical(n.memory_id.as_str()),
                format!("{:?}", n.reason),
            )
        })
        .collect();
    retained_memories.sort();
    NormalizedPurgePlan {
        sessions_to_delete: plan.sessions_to_delete,
        events_to_delete: plan.events_to_delete,
        memories_to_delete: plan.memories_to_delete,
        projects_to_scrub: plan.projects_to_scrub,
        sessions_to_scrub_text: plan.sessions_to_scrub_text,
        deleted_memories,
        superseded_to_archive,
        retained_memories,
    }
}

fn normalize_purge_outcome(
    outcome: PurgePlanOutcome,
    ids: &LogicalIdMap,
) -> Option<NormalizedPurgePlan> {
    match outcome {
        PurgePlanOutcome::Planned(plan) => Some(normalize_purge_plan(plan, ids)),
        PurgePlanOutcome::NotFound => None,
    }
}

/// Snapshot of `memories` and `memory_evidence` normalized by logical IDs for comparing
/// whole-round vs split-round verification:
/// - `matched` evidence compares every column verbatim (including `event_id`);
/// - non-`matched` evidence compares the message `(provider, dedupe_key)` of `event_id` rather than
///   raw `event_id`, since invalidated bindings may retain different readings of the same message.
#[derive(Debug, PartialEq, Eq)]
struct NormalizedStoreMemoryState {
    memories: Vec<String>,
    evidence: Vec<String>,
}

fn normalized_memory_and_evidence_state(
    store: &TruthStore,
    ids: &LogicalIdMap,
) -> NormalizedStoreMemoryState {
    let conn = store.connection();
    let mut mem_stmt = conn
        .prepare(
            "SELECT id, scope, project_id, lifecycle, topic_key, head_version_id, head_state,
                    effective_version_id, effective_basis, superseded_by,
                    pinned_at IS NOT NULL, archived_at IS NOT NULL
             FROM memories",
        )
        .unwrap();
    let mut memories: Vec<String> = mem_stmt
        .query_map([], |r| {
            let id: String = r.get(0)?;
            let scope: String = r.get(1)?;
            let project_id: Option<String> = r.get(2)?;
            let lifecycle: String = r.get(3)?;
            let topic_key: Option<String> = r.get(4)?;
            let head_vid: String = r.get(5)?;
            let head_state: String = r.get(6)?;
            let eff_vid: Option<String> = r.get(7)?;
            let eff_basis: Option<String> = r.get(8)?;
            let sup_by: Option<String> = r.get(9)?;
            let pinned: i64 = r.get(10)?;
            let archived: i64 = r.get(11)?;
            Ok(format!(
                "{}|{}|{:?}|{}|{:?}|{}|{}|{:?}|{:?}|{:?}|{}|{}",
                ids.mem_logical(&id),
                scope,
                project_id,
                lifecycle,
                topic_key,
                ids.ver_logical(&head_vid),
                head_state,
                ids.opt_ver_logical(eff_vid.as_deref()),
                eff_basis,
                ids.opt_mem_logical(sup_by.as_deref()),
                pinned,
                archived
            ))
        })
        .unwrap()
        .map(Result::unwrap)
        .collect();
    memories.sort();

    let mut ev_stmt = conn
        .prepare(
            "SELECT e.version_id, e.ord, e.quote, e.event_id, ev.provider, ev.dedupe_key,
                    e.source_state, hex(e.evidence_stamp), e.span_start, e.span_end,
                    e.denial_reasons, e.gate_version, e.stale_reviewed_at IS NOT NULL
             FROM memory_evidence e
             LEFT JOIN events ev ON ev.id = e.event_id",
        )
        .unwrap();
    let mut evidence: Vec<String> = ev_stmt
        .query_map([], |r| {
            let vid: String = r.get(0)?;
            let ord: i64 = r.get(1)?;
            let quote: Option<String> = r.get(2)?;
            let event_id: Option<String> = r.get(3)?;
            let ev_provider: Option<String> = r.get(4)?;
            let ev_key: Option<String> = r.get(5)?;
            let state: String = r.get(6)?;
            let stamp: Option<String> = r.get(7)?;
            let span_start: Option<i64> = r.get(8)?;
            let span_end: Option<i64> = r.get(9)?;
            let denials: Option<String> = r.get(10)?;
            let gate_ver: Option<i64> = r.get(11)?;
            let stale_rev: i64 = r.get(12)?;
            let bound_ref = if state == "matched" {
                format!("eid:{event_id:?}")
            } else {
                format!("msg:{ev_provider:?}/{ev_key:?}")
            };
            Ok(format!(
                "{}|{ord}|{quote:?}|{bound_ref}|{state}|{stamp:?}|{span_start:?}|{span_end:?}|{denials:?}|{gate_ver:?}|{stale_rev}",
                ids.ver_logical(&vid)
            ))
        })
        .unwrap()
        .map(Result::unwrap)
        .collect();
    evidence.sort();

    NormalizedStoreMemoryState { memories, evidence }
}

fn query_ids(store: &TruthStore, sql: &str) -> Vec<String> {
    let mut stmt = store.connection().prepare(sql).unwrap();
    stmt.query_map([], |r| r.get::<_, String>(0))
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

fn assert_purge_plans_match(
    whole: &TruthStore,
    whole_ids: &LogicalIdMap,
    split: &TruthStore,
    split_ids: &LogicalIdMap,
    sessions: &[(&str, &str)],
    context: &str,
) {
    // 1. All events (every existing event must be Planned).
    let ev_ids = query_ids(whole, "SELECT id FROM events ORDER BY id");
    assert_eq!(
        ev_ids,
        query_ids(split, "SELECT id FROM events ORDER BY id"),
        "{context}: events differ"
    );
    for id in ev_ids {
        let target = PurgeTarget::Event(EventId::from_raw(id.clone()));
        let whole_plan = normalize_purge_outcome(whole.plan_purge(&target).unwrap(), whole_ids);
        let split_plan = normalize_purge_outcome(split.plan_purge(&target).unwrap(), split_ids);
        assert!(
            whole_plan.is_some(),
            "{context}: expected Planned for event {id}"
        );
        assert_eq!(
            whole_plan, split_plan,
            "{context}: plan_purge(Event({id})) differs"
        );
    }

    // 2. All existing sessions (must be Planned) plus fixed session set.
    let existing_sessions: BTreeSet<String> =
        query_ids(whole, "SELECT id FROM sessions ORDER BY id")
            .into_iter()
            .collect();
    let split_sessions: BTreeSet<String> = query_ids(split, "SELECT id FROM sessions ORDER BY id")
        .into_iter()
        .collect();
    assert_eq!(
        existing_sessions, split_sessions,
        "{context}: sessions differ"
    );
    for (session, _) in sessions {
        let sid = derive_session_id("claude_code", session);
        let target = PurgeTarget::Session(sid.clone());
        let whole_plan = normalize_purge_outcome(whole.plan_purge(&target).unwrap(), whole_ids);
        let split_plan = normalize_purge_outcome(split.plan_purge(&target).unwrap(), split_ids);
        if existing_sessions.contains(sid.as_str()) {
            assert!(
                whole_plan.is_some(),
                "{context}: expected Planned for existing session {session}"
            );
        }
        assert_eq!(
            whole_plan, split_plan,
            "{context}: plan_purge(Session({session})) differs"
        );
    }

    // 3. Both projects (both exist and must be Planned).
    for project in ["p0", "p1"] {
        let target = PurgeTarget::Project(ProjectId::from_raw(project));
        let whole_plan = normalize_purge_outcome(whole.plan_purge(&target).unwrap(), whole_ids);
        let split_plan = normalize_purge_outcome(split.plan_purge(&target).unwrap(), split_ids);
        assert!(
            whole_plan.is_some(),
            "{context}: expected Planned for project {project}"
        );
        assert_eq!(
            whole_plan, split_plan,
            "{context}: plan_purge(Project({project})) differs"
        );
    }

    // 4. Every memory in the store (every existing memory must be Planned).
    let whole_mems: BTreeSet<String> = query_ids(whole, "SELECT id FROM memories")
        .into_iter()
        .map(|id| whole_ids.mem_logical(&id))
        .collect();
    let split_mems: BTreeSet<String> = query_ids(split, "SELECT id FROM memories")
        .into_iter()
        .map(|id| split_ids.mem_logical(&id))
        .collect();
    assert_eq!(whole_mems, split_mems, "{context}: memory sets differ");
    for logical in whole_mems {
        let whole_plan = normalize_purge_outcome(
            whole
                .plan_purge(&PurgeTarget::Memory(whole_ids.mem_id(&logical)))
                .unwrap(),
            whole_ids,
        );
        let split_plan = normalize_purge_outcome(
            split
                .plan_purge(&PurgeTarget::Memory(split_ids.mem_id(&logical)))
                .unwrap(),
            split_ids,
        );
        assert!(
            whole_plan.is_some(),
            "{context}: expected Planned for memory {logical}"
        );
        assert_eq!(
            whole_plan, split_plan,
            "{context}: plan_purge(Memory({logical})) differs"
        );
    }
}

/// Independent signature of one qualifying reading for stamp-based validity (§3.9):
/// `(key, text, author_kind_str, all_quoted_spans)`.
type ModelReadingSig = (&'static str, String, &'static str, Vec<(usize, usize)>);

#[derive(Clone, Debug, PartialEq, Eq)]
enum ModelBasis {
    None,
    HumanVerbatim,
    HumanApproved,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum ModelEvState {
    NoQuote,
    Pending,
    Matched {
        key: &'static str,
        readings: BTreeSet<ModelReadingSig>,
    },
    Stale,
    Ambiguous,
}

/// Independent reference model of a single memory (never calls store or gate code).
#[derive(Clone, Debug)]
#[allow(clippy::struct_excessive_bools)]
struct ModelMemory {
    project: &'static str,
    session: Option<&'static str>,
    body: String,
    quote: Option<String>,
    basis: ModelBasis,
    head_is_effective: bool,
    human_revoked_head: bool,
    archived: bool,
    superseded: bool,
    ev_state: ModelEvState,
}

impl ModelMemory {
    fn is_active(&self) -> bool {
        !self.archived && !self.superseded
    }

    /// Independent §3.1 text gate check for this test's ASCII domain.
    fn passes_text_gate(&self, readings: &BTreeSet<ModelReadingSig>) -> bool {
        let Some(quote) = self.quote.as_deref() else {
            return false;
        };
        let alnum_chars = quote.chars().filter(|c| c.is_alphanumeric()).count();
        if alnum_chars < 8 || self.body != quote {
            return false;
        }
        !readings.is_empty()
            && readings.iter().all(|(_, text, author, quoted)| {
                *author == AuthorKind::Human.as_str()
                    && quoted.is_empty()
                    && text.starts_with("Always")
                    && text == quote
            })
    }

    fn can_promote(&self, readings: &BTreeSet<ModelReadingSig>) -> bool {
        self.is_active()
            && !self.head_is_effective
            && self.basis == ModelBasis::None
            && !self.human_revoked_head
            && self.passes_text_gate(readings)
    }
}

/// Independent message examination matching §3.9: returns the qualifying reading signatures
/// of `key` for `(session, project, quote)`, or `None` if disqualified.
fn model_examine_message(
    sessions: &[(&'static str, &'static str)],
    said: &BTreeMap<(String, String), Claim>,
    session: Option<&'static str>,
    project: &'static str,
    key: &'static str,
    quote: &str,
) -> Option<BTreeSet<ModelReadingSig>> {
    let claims: Vec<&Claim> = sessions
        .iter()
        .filter(|(name, of)| *of == project && session.is_none_or(|own| own == *name))
        .filter_map(|(name, _)| said.get(&(name.to_string(), key.to_string())))
        .collect();
    if claims.is_empty() || claims.iter().any(|c| is_content_conflict(&c.author.2)) {
        return None;
    }
    if session.is_some() {
        let claim = claims[0];
        if claim.author.0 != AuthorKind::Human
            || claim.occurred_at != Some(1_800)
            || !claim.text.contains(quote)
        {
            return None;
        }
        let all_quoted: Vec<(usize, usize)> =
            merge_quoted_spans(&[claim.quoted.clone(), claim.t3_quoted.clone()].concat())
                .into_iter()
                .map(|s| (s.char_start, s.char_end))
                .collect();
        let mut set = BTreeSet::new();
        set.insert((key, claim.text.clone(), claim.author.0.as_str(), all_quoted));
        return Some(set);
    }

    // Unknown session: every non-pending reading containing `quote` must be `human`, and at least
    // one must lie in the `[recorded_at - 24h, +2min]` time window (`occurred_at == Some(1_800)`).
    let relevant: Vec<&Claim> = claims
        .into_iter()
        .filter(|c| !c.is_pending() && c.text.contains(quote))
        .collect();
    if relevant.is_empty()
        || relevant.iter().any(|c| c.author.0 != AuthorKind::Human)
        || !relevant.iter().any(|c| c.occurred_at == Some(1_800))
    {
        return None;
    }
    let set: BTreeSet<ModelReadingSig> = relevant
        .into_iter()
        .map(|c| {
            let all_quoted: Vec<(usize, usize)> =
                merge_quoted_spans(&[c.quoted.clone(), c.t3_quoted.clone()].concat())
                    .into_iter()
                    .map(|s| (s.char_start, s.char_end))
                    .collect();
            (key, c.text.clone(), c.author.0.as_str(), all_quoted)
        })
        .collect();
    Some(set)
}

fn model_find_candidates(
    sessions: &[(&'static str, &'static str)],
    said: &BTreeMap<(String, String), Claim>,
    mem: &ModelMemory,
) -> Vec<(&'static str, BTreeSet<ModelReadingSig>)> {
    let Some(quote) = mem.quote.as_deref() else {
        return Vec::new();
    };
    ["k0", "k1"]
        .into_iter()
        .filter_map(|key| {
            model_examine_message(sessions, said, mem.session, mem.project, key, quote)
                .map(|readings| (key, readings))
        })
        .collect()
}

fn model_verify_memory(
    sessions: &[(&'static str, &'static str)],
    said: &BTreeMap<(String, String), Claim>,
    mem: &mut ModelMemory,
) {
    match mem.ev_state.clone() {
        ModelEvState::NoQuote | ModelEvState::Ambiguous => {}
        ModelEvState::Pending | ModelEvState::Stale => {
            if !mem.is_active() {
                return;
            }
            let candidates = model_find_candidates(sessions, said, mem);
            match candidates.len() {
                0 => {}
                1 => {
                    let (key, readings) = candidates.into_iter().next().unwrap();
                    if mem.can_promote(&readings) {
                        mem.basis = ModelBasis::HumanVerbatim;
                        mem.head_is_effective = true;
                    }
                    mem.ev_state = ModelEvState::Matched { key, readings };
                }
                _ => {
                    mem.ev_state = ModelEvState::Ambiguous;
                }
            }
        }
        ModelEvState::Matched {
            key,
            readings: old_readings,
        } => {
            let Some(quote) = mem.quote.as_deref() else {
                return;
            };
            let current =
                model_examine_message(sessions, said, mem.session, mem.project, key, quote);
            if let Some(new_readings) = current {
                if new_readings == old_readings {
                    // StillValid (stamp matches): never re-runs the promotion gate.
                    return;
                }
                let active_verbatim =
                    mem.head_is_effective && mem.basis == ModelBasis::HumanVerbatim;
                if active_verbatim && !mem.passes_text_gate(&new_readings) {
                    // Stamp changed and active verbatim fails §3.1 text gate -> invalidated.
                    model_handle_invalidation(sessions, said, mem);
                } else {
                    if mem.can_promote(&new_readings) {
                        mem.basis = ModelBasis::HumanVerbatim;
                        mem.head_is_effective = true;
                    }
                    mem.ev_state = ModelEvState::Matched {
                        key,
                        readings: new_readings,
                    };
                }
            } else {
                model_handle_invalidation(sessions, said, mem);
            }
        }
    }
}

fn model_handle_invalidation(
    sessions: &[(&'static str, &'static str)],
    said: &BTreeMap<(String, String), Claim>,
    mem: &mut ModelMemory,
) {
    let active_verbatim = mem.head_is_effective && mem.basis == ModelBasis::HumanVerbatim;
    if mem.is_active() {
        let candidates = model_find_candidates(sessions, said, mem);
        match candidates.len() {
            1 => {
                let (key, readings) = candidates.into_iter().next().unwrap();
                if active_verbatim {
                    if !mem.passes_text_gate(&readings) {
                        mem.basis = ModelBasis::None;
                        mem.head_is_effective = false;
                    }
                } else if mem.can_promote(&readings) {
                    mem.basis = ModelBasis::HumanVerbatim;
                    mem.head_is_effective = true;
                }
                mem.ev_state = ModelEvState::Matched { key, readings };
                return;
            }
            n if n >= 2 => {
                if active_verbatim {
                    mem.basis = ModelBasis::None;
                    mem.head_is_effective = false;
                }
                mem.ev_state = ModelEvState::Ambiguous;
                return;
            }
            _ => {}
        }
    }
    if active_verbatim {
        mem.basis = ModelBasis::None;
        mem.head_is_effective = false;
    }
    mem.ev_state = ModelEvState::Stale;
}

struct SeedState {
    ids: LogicalIdMap,
    model: BTreeMap<String, ModelMemory>,
    initial_said: BTreeMap<(String, String), Claim>,
}

#[allow(clippy::too_many_lines)]
fn seed_claims_db(
    seed_path: &std::path::Path,
    sessions: &[(&'static str, &'static str)],
) -> SeedState {
    let mut ids = LogicalIdMap::default();
    let mut model = BTreeMap::new();
    let mut seed_store = TruthStore::open(seed_path).unwrap();
    seed_store
        .connection()
        .pragma_update(None, "synchronous", "OFF")
        .unwrap();
    insert_project(&seed_store, "p0");
    insert_project(&seed_store, "p1");

    // 3c (created first so only `init:stale` binds to `k_seed` before it is cleared):
    // `stale` memory retaining an old `event_id` binding to a cleared seed event.
    {
        let words = "Always keep the k0 marker in every report".to_string();
        let mut seed_ev = batch("/seed", "s1", "p0", &[("k_seed", &words)]);
        seed_ev.events[0].vendor_meta = json!({"note": 0});
        ingest(&mut seed_store, &seed_ev, 1_900);
        let mut req = base_project_req("p0", "Stale with old binding", &words);
        req.native_session_id = Some("s1".into());
        req.quote = Some(words.clone());
        let (mid, v1, _) = unwrap_written(seed_store.remember(&req, 2_016).unwrap());
        assert_eq!(drain_verify(&mut seed_store, 2_017).promoted, 1);

        let cleared = reread(&seed_ev, |b| {
            set_versions(b, 2, 1);
            // Contains none of `"k0"`, `"k1"`, or `"in"`.
            b.events[0].text = "Placeholder removed.".into();
        });
        ingest(&mut seed_store, &cleared, 2_018);
        assert_eq!(drain_verify(&mut seed_store, 2_019).stale, 1);
        assert_eq!(
            scalar(
                &seed_store,
                &format!(
                    "SELECT source_state || ':' || (event_id IS NOT NULL)
                     FROM memory_evidence WHERE version_id = '{}'",
                    v1.as_str()
                )
            ),
            "stale:1"
        );
        let logical = "init:stale";
        ids.register_memory(logical, mid.as_str());
        ids.register_version("init:stale:v1", v1.as_str());
        model.insert(
            logical.into(),
            ModelMemory {
                project: "p0",
                session: Some("s1"),
                body: words.clone(),
                quote: Some(words),
                basis: ModelBasis::None,
                head_is_effective: false,
                human_revoked_head: false,
                archived: false,
                superseded: false,
                ev_state: ModelEvState::Stale,
            },
        );
    }

    // 1. Original 12 memories across known/unknown sessions and both keys.
    let named = sessions
        .iter()
        .map(|&(session, project)| (Some(session), project));
    for (idx, (session, project)) in named.chain([(None, "p0"), (None, "p1")]).enumerate() {
        for key in ["k0", "k1"] {
            let words = format!("Always keep the {key} marker in every report");
            let mut request = base_project_req(project, "Policy", &words);
            request.native_session_id = session.map(Into::into);
            request.quote = Some(words.clone());
            let (memory, ver, _) = unwrap_written(seed_store.remember(&request, 2_000).unwrap());
            let logical = format!("base:{idx}:{key}");
            ids.register_memory(&logical, memory.as_str());
            ids.register_version(&format!("{logical}:v1"), ver.as_str());
            model.insert(
                logical,
                ModelMemory {
                    project,
                    session,
                    body: words.clone(),
                    quote: Some(words),
                    basis: ModelBasis::None,
                    head_is_effective: false,
                    human_revoked_head: false,
                    archived: false,
                    superseded: false,
                    ev_state: ModelEvState::Pending,
                },
            );
        }
    }

    // 2. Additional 6 memories spanning short quotes and bodies/titles differing from transcript,
    // ALL tracked inside the independent reference model.
    for (idx, (session, project, title, body, quote)) in [
        (
            Some("s0"),
            "p0",
            "Short note",
            "Publish a yearly summary independent of transcript.",
            "k0",
        ),
        (
            None,
            "p0",
            "Short unknown",
            "Independent release schedule for project zero.",
            "k0",
        ),
        (
            Some("s1"),
            "p0",
            "Shared short",
            "Always keep the k1 marker in every report",
            "in",
        ),
        (
            None,
            "p1",
            "Always keep the k0 marker in every report",
            "Independent explanation of the marker rule.",
            "in",
        ),
        (
            Some("s2"),
            "p1",
            "Always keep the k0 marker in every report",
            "Independent summary distinct from event wording.",
            "Always keep the k0 marker in every report",
        ),
        (
            None,
            "p0",
            "Independent title",
            "Independent body distinct from transcript.",
            "Always keep the k1 marker in every report",
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let mut request = base_project_req(project, title, body);
        request.native_session_id = session.map(Into::into);
        request.quote = Some(quote.into());
        let (memory, ver, _) = unwrap_written(
            seed_store
                .remember(&request, 2_001 + i64::try_from(idx).unwrap())
                .unwrap(),
        );
        let logical = format!("extra:{idx}");
        ids.register_memory(&logical, memory.as_str());
        ids.register_version(&format!("{logical}:v1"), ver.as_str());
        model.insert(
            logical,
            ModelMemory {
                project,
                session,
                body: body.into(),
                quote: Some(quote.into()),
                basis: ModelBasis::None,
                head_is_effective: false,
                human_revoked_head: false,
                archived: false,
                superseded: false,
                ev_state: ModelEvState::Pending,
            },
        );
    }

    // 3a. Initial state: protected `human_approved` v1 with a new `proposed` v2 quoting `k0`.
    {
        let v1_req = base_project_req("p0", "Protected baseline", "Baseline policy for p0.");
        let (mid, v1, _) = unwrap_written(seed_store.remember(&v1_req, 2_010).unwrap());
        let v1_hash = version_content_hash(&seed_store, &v1);
        assert!(matches!(
            seed_store
                .approve(&mid, &v1, &v1_hash, None, Some("baseline approved"), 2_011)
                .unwrap(),
            ApproveOutcome::Approved { .. }
        ));
        let words = "Always keep the k0 marker in every report".to_string();
        let mut v2_req = base_project_req("p0", "Protected proposed head", &words);
        v2_req.memory_id = Some(mid.clone());
        v2_req.expected_version = Some(v1.clone());
        v2_req.native_session_id = None;
        v2_req.quote = Some(words.clone());
        let (_, v2, _) = unwrap_written(seed_store.remember(&v2_req, 2_012).unwrap());
        let logical = "init:protected";
        ids.register_memory(logical, mid.as_str());
        ids.register_version("init:protected:v1", v1.as_str());
        ids.register_version("init:protected:v2", v2.as_str());
        model.insert(
            logical.into(),
            ModelMemory {
                project: "p0",
                session: None,
                body: words.clone(),
                quote: Some(words),
                basis: ModelBasis::HumanApproved,
                head_is_effective: false,
                human_revoked_head: false,
                archived: false,
                superseded: false,
                ev_state: ModelEvState::Pending,
            },
        );
    }

    // 3b. Initial state: version previously revoked by a human (permanently barred from auto-promotion).
    {
        let words = "Always keep the k1 marker in every report".to_string();
        let mut req = base_project_req("p0", "Human revoked policy", &words);
        req.native_session_id = Some("s0".into());
        req.quote = Some(words.clone());
        let (mid, v1, _) = unwrap_written(seed_store.remember(&req, 2_013).unwrap());
        let v1_hash = version_content_hash(&seed_store, &v1);
        assert!(matches!(
            seed_store
                .approve(
                    &mid,
                    &v1,
                    &v1_hash,
                    None,
                    Some("approve before revoke"),
                    2_014
                )
                .unwrap(),
            ApproveOutcome::Approved { .. }
        ));
        assert!(matches!(
            seed_store
                .revoke(&mid, Some("human revoked"), 2_015)
                .unwrap(),
            RevokeOutcome::Revoked { .. }
        ));
        let logical = "init:revoked";
        ids.register_memory(logical, mid.as_str());
        ids.register_version("init:revoked:v1", v1.as_str());
        model.insert(
            logical.into(),
            ModelMemory {
                project: "p0",
                session: Some("s0"),
                body: words.clone(),
                quote: Some(words),
                basis: ModelBasis::None,
                head_is_effective: false,
                human_revoked_head: true,
                archived: false,
                superseded: false,
                ev_state: ModelEvState::Pending,
            },
        );
    }

    // 3d. Initial state: superseded memory (cannot promote while superseded; recovers if restored).
    {
        let words = "Always keep the k1 marker in every report".to_string();
        let mut req = base_project_req("p1", "Superseded target", &words);
        req.native_session_id = Some("s2".into());
        req.quote = Some(words.clone());
        let (sup_mid, sup_v1, _) = unwrap_written(seed_store.remember(&req, 2_020).unwrap());

        let mut rep_req = base_project_req("p1", "Superseder", "Replacement policy for p1.");
        rep_req.supersedes_memory_id = Some(sup_mid.clone());
        let (rep_mid, rep_v1, _) = unwrap_written(seed_store.remember(&rep_req, 2_021).unwrap());

        ids.register_memory("init:superseded", sup_mid.as_str());
        ids.register_version("init:superseded:v1", sup_v1.as_str());
        model.insert(
            "init:superseded".into(),
            ModelMemory {
                project: "p1",
                session: Some("s2"),
                body: words.clone(),
                quote: Some(words),
                basis: ModelBasis::None,
                head_is_effective: false,
                human_revoked_head: false,
                archived: false,
                superseded: true,
                ev_state: ModelEvState::Pending,
            },
        );
        ids.register_memory("init:superseder", rep_mid.as_str());
        ids.register_version("init:superseder:v1", rep_v1.as_str());
        model.insert(
            "init:superseder".into(),
            ModelMemory {
                project: "p1",
                session: None,
                body: "Replacement policy for p1.".into(),
                quote: None,
                basis: ModelBasis::None,
                head_is_effective: false,
                human_revoked_head: false,
                archived: false,
                superseded: false,
                ev_state: ModelEvState::NoQuote,
            },
        );
    }

    // Catch up `verified_seq` past all seed writes so step 0 starts cleanly between rounds.
    let _ = drain_verify(&mut seed_store, 2_030);
    let initial_said = stored_claims(&seed_store);
    seed_store.checkpoint_wal_truncate().unwrap();
    SeedState {
        ids,
        model,
        initial_said,
    }
}

fn version_content_hash(store: &TruthStore, vid: &VersionId) -> [u8; 32] {
    let bytes: Vec<u8> = store
        .connection()
        .query_row(
            "SELECT content_hash FROM memory_versions WHERE id = ?1",
            [vid.as_str()],
            |r| r.get(0),
        )
        .unwrap();
    bytes.try_into().unwrap()
}

fn head_version_and_hash(store: &TruthStore, mid: &MemoryId) -> (VersionId, [u8; 32]) {
    let (vid, bytes): (String, Vec<u8>) = store
        .connection()
        .query_row(
            "SELECT m.head_version_id, mv.content_hash
             FROM memories m
             JOIN memory_versions mv ON mv.id = m.head_version_id
             WHERE m.id = ?1",
            [mid.as_str()],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    (VersionId::from_raw(vid), bytes.try_into().unwrap())
}

#[derive(Clone, Debug)]
enum RandomOp {
    Remember {
        logical: String,
        project: &'static str,
        session: Option<&'static str>,
        title: String,
        body: String,
        quote: String,
    },
    Approve(String),
    Revoke(String),
    Archive(String),
    Restore(String),
}

#[derive(Default)]
struct OpCounts {
    remembers: usize,
    approves: usize,
    revokes: usize,
    archives: usize,
    restores: usize,
}

fn pick_random_op(
    rng: &mut XorShift64,
    step: usize,
    sessions: &[(&'static str, &'static str)],
    model: &BTreeMap<String, ModelMemory>,
) -> Option<RandomOp> {
    match rng.next_usize(10) {
        0 | 1 => {
            let owners: [(Option<&'static str>, &'static str); 6] = [
                (Some(sessions[0].0), sessions[0].1),
                (Some(sessions[1].0), sessions[1].1),
                (Some(sessions[2].0), sessions[2].1),
                (Some(sessions[3].0), sessions[3].1),
                (None, "p0"),
                (None, "p1"),
            ];
            let (session, project) = owners[rng.next_usize(owners.len())];
            let key = ["k0", "k1"][rng.next_usize(2)];
            let full = format!("Always keep the {key} marker in every report");
            let (body, quote) = match rng.next_usize(4) {
                0 => ("Independent dynamic body.".to_string(), full),
                1 => (full, "in".to_string()),
                _ => (full.clone(), full),
            };
            Some(RandomOp::Remember {
                logical: format!("dyn:{step}"),
                project,
                session,
                title: format!("Dynamic policy {step}"),
                body,
                quote,
            })
        }
        2 => {
            let eligible: Vec<&String> = model
                .iter()
                .filter(|(_, m)| {
                    m.is_active() && !(m.head_is_effective && m.basis == ModelBasis::HumanApproved)
                })
                .map(|(id, _)| id)
                .collect();
            eligible
                .get(rng.next_usize(eligible.len().max(1)))
                .map(|id| RandomOp::Approve((*id).clone()))
        }
        3 => {
            let eligible: Vec<&String> = model
                .iter()
                .filter(|(_, m)| m.basis != ModelBasis::None)
                .map(|(id, _)| id)
                .collect();
            eligible
                .get(rng.next_usize(eligible.len().max(1)))
                .map(|id| RandomOp::Revoke((*id).clone()))
        }
        4 => {
            let eligible: Vec<&String> = model
                .iter()
                .filter(|(_, m)| !m.archived)
                .map(|(id, _)| id)
                .collect();
            eligible
                .get(rng.next_usize(eligible.len().max(1)))
                .map(|id| RandomOp::Archive((*id).clone()))
        }
        5 => {
            let eligible: Vec<&String> = model
                .iter()
                .filter(|(_, m)| m.archived || m.superseded)
                .map(|(id, _)| id)
                .collect();
            eligible
                .get(rng.next_usize(eligible.len().max(1)))
                .map(|id| RandomOp::Restore((*id).clone()))
        }
        _ => None,
    }
}

fn apply_op_to_store(store: &mut TruthStore, ids: &mut LogicalIdMap, op: &RandomOp, now_ms: i64) {
    match op {
        RandomOp::Remember {
            logical,
            project,
            session,
            title,
            body,
            quote,
        } => {
            let mut req = base_project_req(project, title, body);
            req.native_session_id = session.map(Into::into);
            req.quote = Some(quote.clone());
            let (mid, vid, _) = unwrap_written(store.remember(&req, now_ms).unwrap());
            ids.register_memory(logical, mid.as_str());
            ids.register_version(&format!("{logical}:v1"), vid.as_str());
            let verify_out = store.verify_written_version(&vid, now_ms).unwrap();
            assert_eq!(
                verify_out, None,
                "mid-round verify_written_version must always defer for {logical}"
            );
        }
        RandomOp::Approve(logical) => {
            let mid = ids.mem_id(logical);
            let (head_vid, hash) = head_version_and_hash(store, &mid);
            assert!(
                matches!(
                    store
                        .approve(&mid, &head_vid, &hash, None, Some("random approve"), now_ms)
                        .unwrap(),
                    ApproveOutcome::Approved { .. }
                ),
                "approve failed on {logical}"
            );
        }
        RandomOp::Revoke(logical) => {
            let mid = ids.mem_id(logical);
            assert!(
                matches!(
                    store.revoke(&mid, Some("random revoke"), now_ms).unwrap(),
                    RevokeOutcome::Revoked { .. }
                ),
                "revoke failed on {logical}"
            );
        }
        RandomOp::Archive(logical) => {
            let mid = ids.mem_id(logical);
            assert!(
                matches!(
                    store
                        .archive(
                            &ArchiveRequest {
                                memory_id: mid,
                                expected_version: None,
                                actor: WriteActor::Human,
                                reason: "random archive".into(),
                            },
                            now_ms,
                        )
                        .unwrap(),
                    ArchiveOutcome::Archived { .. }
                ),
                "archive failed on {logical}"
            );
        }
        RandomOp::Restore(logical) => {
            let mid = ids.mem_id(logical);
            assert!(
                matches!(
                    store.restore(&mid, Some("random restore"), now_ms).unwrap(),
                    RestoreOutcome::Restored { .. }
                ),
                "restore failed on {logical}"
            );
        }
    }
}

fn apply_op_to_model(
    model: &mut BTreeMap<String, ModelMemory>,
    op: &RandomOp,
    counts: &mut OpCounts,
) {
    match op {
        RandomOp::Remember {
            logical,
            project,
            session,
            body,
            quote,
            ..
        } => {
            counts.remembers += 1;
            let mem = ModelMemory {
                project,
                session: *session,
                body: body.clone(),
                quote: Some(quote.clone()),
                basis: ModelBasis::None,
                head_is_effective: false,
                human_revoked_head: false,
                archived: false,
                superseded: false,
                ev_state: ModelEvState::Pending,
            };
            model.insert(logical.clone(), mem);
        }
        RandomOp::Approve(logical) => {
            counts.approves += 1;
            let mem = model.get_mut(logical).unwrap();
            mem.basis = ModelBasis::HumanApproved;
            mem.head_is_effective = true;
        }
        RandomOp::Revoke(logical) => {
            counts.revokes += 1;
            let mem = model.get_mut(logical).unwrap();
            if mem.head_is_effective {
                mem.human_revoked_head = true;
            }
            mem.basis = ModelBasis::None;
            mem.head_is_effective = false;
        }
        RandomOp::Archive(logical) => {
            counts.archives += 1;
            model.get_mut(logical).unwrap().archived = true;
        }
        RandomOp::Restore(logical) => {
            counts.restores += 1;
            let mem = model.get_mut(logical).unwrap();
            mem.archived = false;
            mem.superseded = false;
        }
    }
}

/// Any sequence of sessions contradicting each other and themselves in every way: each session must
/// be left with what it said itself, however its transcript was split; repeating a batch must
/// change nothing; every existing target's purge plan matches between whole and split; and the
/// complete active `human_verbatim` set matches an independent reference model covering every
/// memory (including short quotes, independent bodies, protected/revoked/stale/superseded initial
/// states, and mid-round memory operations).
#[test]
#[allow(clippy::too_many_lines)]
fn contradicting_claims_settle_at_once() {
    let sessions = [("s0", "p0"), ("s1", "p0"), ("s2", "p1"), ("s3", "p1")];
    let (mut conflicts, mut promotions, mut revocations) = (0, 0, 0);
    let mut op_counts = OpCounts::default();
    let dir = tempfile::tempdir().unwrap();
    let seed_path = dir.path().join("seed.db");
    let seed_state = seed_claims_db(&seed_path, &sessions);
    for seed in 1..=30_u64 {
        let mut rng = XorShift64(seed * 0x9E37_79B9);
        let whole_path = dir.path().join(format!("whole-{seed}.db"));
        let split_path = dir.path().join(format!("split-{seed}.db"));
        std::fs::copy(&seed_path, &whole_path).unwrap();
        std::fs::copy(&seed_path, &split_path).unwrap();

        let mut store = TruthStore::open(&whole_path).unwrap();
        let mut split_store = TruthStore::open(&split_path).unwrap();
        // Keep test copies fast without changing SQL semantics.
        for conn in [store.connection(), split_store.connection()] {
            conn.pragma_update(None, "synchronous", "OFF").unwrap();
            conn.pragma_update(None, "journal_mode", "MEMORY").unwrap();
        }
        let mut whole_ids = seed_state.ids.clone();
        let mut split_ids = seed_state.ids.clone();
        let mut model = seed_state.model.clone();
        let mut said = seed_state.initial_said.clone();

        for step in 0..40 {
            let name = format!("seed {seed} step {step}");
            let (session, project) = sessions[rng.next_usize(4)];
            let versions =
                [(); 2].map(|()| 1 + i64::try_from(rng.next_usize(1 + step / 10)).unwrap());
            let claims = random_claims(&mut rng, (versions[0], versions[1]));
            let mut source = batch_of_claims(&format!("/{step}"), session, project, &claims);
            set_versions(&mut source, versions[0], versions[1]);

            let pieces = split_into_pieces(&source, &mut rng);
            let op = pick_random_op(&mut rng, step, &sessions, &model);
            let op_now = 2_120 + i64::try_from(step).unwrap();

            // Split store runs piece 1, then optional op between pieces, then remaining pieces.
            let _ = ingest(&mut split_store, &pieces[0], 2_100);
            if let Some(op) = op.as_ref() {
                apply_op_to_store(&mut split_store, &mut split_ids, op, op_now);
            }
            for piece in &pieces[1..] {
                let _ = ingest(&mut split_store, piece, 2_100);
            }

            // Whole store always runs the optional op AFTER the whole batch (before end-of-round verify).
            let _report = ingest(&mut store, &source, 2_100);
            for (key, claim) in claims {
                let owner = (session.to_string(), key.to_string());
                let Some(known) = said.get_mut(&owner) else {
                    said.insert(owner, claim);
                    continue;
                };
                if known.revise(&claim) {
                    conflicts += 1;
                    let is_recorded = format!(
                        "SELECT count(*) FROM ingest_issues i JOIN sources s ON s.id = i.source_id
                         WHERE s.locator = '/{step}' AND i.reason = 'dedupe_content_conflict'
                           AND i.position = 'event:{session}#{}' AND i.byte_len > 0",
                        known.ordinal
                    );
                    assert_eq!(count(&store, &is_recorded), 1, "{name}");
                }
            }
            if let Some(op) = op.as_ref() {
                apply_op_to_store(&mut store, &mut whole_ids, op, op_now);
                apply_op_to_model(&mut model, op, &mut op_counts);
            }

            assert_eq!(stored_claims(&store), said, "{name}");
            assert_eq!(held(&split_store), held(&store), "{name}");
            let orphans = "SELECT count(*) FROM events
                           WHERE id NOT IN (SELECT event_id FROM session_events)";
            assert_eq!(count(&store, orphans), 0, "{name}");
            assert_replay_changes_nothing(&mut store, &source, 2_101);

            let report = drain_verify(&mut store, 2_200);
            promotions += report.promoted;
            revocations += report.revoked;

            let _split_report = drain_verify(&mut split_store, 2_200);

            // Fixed-point invariant: re-verifying all events and memories must be strictly zero writes.
            for (label, s) in [("whole", &mut store), ("split", &mut split_store)] {
                let before = total_changes(s);
                let idle = s.verify_changed_events(2_200).unwrap();
                assert!(
                    !idle.more,
                    "{name} ({label}): verify_changed_events not idle"
                );
                assert_eq!(total_changes(s), before, "{name} ({label}): idle wrote");
                let _ = s.verify_all_events_and_memories(2_200).unwrap();
                assert_eq!(
                    total_changes(s),
                    before,
                    "{name} ({label}): verify_all_events_and_memories wrote"
                );
            }

            assert_eq!(
                normalized_memory_and_evidence_state(&split_store, &split_ids),
                normalized_memory_and_evidence_state(&store, &whole_ids),
                "{name}: memories or memory_evidence diverged between whole and split"
            );
            assert_purge_plans_match(
                &store,
                &whole_ids,
                &split_store,
                &split_ids,
                &sessions,
                &name,
            );

            for mem in model.values_mut() {
                model_verify_memory(&sessions, &said, mem);
            }

            // Compare the COMPLETE active `human_verbatim` ID set (never filter_map/drop unknown IDs).
            let active_raw: Vec<String> = serde_json::from_str(&scalar(
                &store,
                "SELECT json_group_array(id) FROM memories
                 WHERE effective_basis = 'human_verbatim'",
            ))
            .unwrap();
            let active: BTreeSet<String> = active_raw
                .iter()
                .map(|id| whole_ids.mem_logical(id))
                .collect();
            let expected: BTreeSet<String> = model
                .iter()
                .filter(|(_, m)| m.basis == ModelBasis::HumanVerbatim)
                .map(|(logical, _)| logical.clone())
                .collect();
            assert_eq!(active, expected, "{name}: human_verbatim set mismatch");

            // Also verify the complete `human_approved` set matches the independent model.
            let approved_raw: Vec<String> = serde_json::from_str(&scalar(
                &store,
                "SELECT json_group_array(id) FROM memories
                 WHERE effective_basis = 'human_approved'",
            ))
            .unwrap();
            let approved: BTreeSet<String> = approved_raw
                .iter()
                .map(|id| whole_ids.mem_logical(id))
                .collect();
            let expected_approved: BTreeSet<String> = model
                .iter()
                .filter(|(_, m)| m.basis == ModelBasis::HumanApproved)
                .map(|(logical, _)| logical.clone())
                .collect();
            assert_eq!(
                approved, expected_approved,
                "{name}: human_approved set mismatch"
            );
        }
    }
    assert!(conflicts > 80, "too few conflicts: {conflicts}");
    assert!(
        promotions > 100 && revocations > 50,
        "too few promotions/revocations: {promotions} {revocations}"
    );
    assert!(
        op_counts.remembers > 20
            && op_counts.approves > 20
            && op_counts.revokes > 20
            && op_counts.archives > 20
            && op_counts.restores > 20,
        "under-exercised random ops: remembers={}, approves={}, revokes={}, archives={}, restores={}",
        op_counts.remembers,
        op_counts.approves,
        op_counts.revokes,
        op_counts.archives,
        op_counts.restores
    );
}

#[test]
fn parser_upgrade_preserves_t3_verdict_regardless_of_claim_order_and_batching() {
    for (old_kind, old_origin, old_basis) in [
        (AuthorKind::Agent, OriginKind::Delegated, "t3_agent"),
        (AuthorKind::Unknown, OriginKind::Unknown, "t3_unmatched"),
    ] {
        for split in [false, true] {
            for human_first in [false, true] {
                let name = format!("{old_basis} split={split} human_first={human_first}");
                let mut store = store_with_projects(&["p1"]);
                let mut old = batch("/a", "s1", "p1", &[("k", PHRASE)]);
                old.events[0].author_kind = old_kind;
                old.events[0].origin_kind = old_origin;
                old.events[0].author_basis = old_basis.into();
                old.events[0].t3_quoted_spans = vec![QuotedSpan::new(0, 6)];
                ingest(&mut store, &old, 1_900);
                let v = remember_quote(&mut store, "p1", Some("s1"));
                assert_eq!(verified(&mut store, &v, 2_000).promoted, 0, "{name}");

                let mut new = batch("/a", "s1", "p1", &[("k", PHRASE), ("k", PHRASE)]);
                as_unknown(&mut new);
                new.events[0].vendor_meta = json!({"promptSource": "sdk"});
                new.events[1].vendor_meta = json!({"origin": "human"});
                set_versions(&mut new, 2, 1);
                if human_first {
                    new.events.reverse();
                }
                new.expected_cursor = Some(old.next_cursor.clone());
                new.next_cursor.byte_offset = 20;

                if split {
                    let mut p1 = new.clone();
                    let second_ev = p1.events.pop().unwrap();
                    p1.next_cursor.byte_offset = 15;
                    ingest(&mut store, &p1, 2_100);
                    let mut p2 = new.clone();
                    p2.expected_cursor = Some(p1.next_cursor);
                    p2.events = vec![second_ev];
                    ingest(&mut store, &p2, 2_101);
                } else {
                    ingest(&mut store, &new, 2_100);
                }
                let report = drain_verify(&mut store, 2_200);
                assert_eq!(report.promoted, 0, "{name}");
                assert_eq!(
                    scalar(
                        &store,
                        "SELECT author_kind || '/' || author_basis || '/' || t3_quoted_spans FROM events"
                    ),
                    format!(
                        "{}/{}/[{{\"char_start\":0,\"char_end\":6}}]",
                        old_kind.as_str(),
                        old_basis
                    ),
                    "{name}"
                );
                if !split {
                    assert_replay_changes_nothing(&mut store, &new, 2_250);
                }
            }
        }
    }
}

#[test]
#[allow(clippy::too_many_lines)]
fn ingest_report_judged_keys_reflects_adopted_t3_verdicts_only() {
    let mut store = store_with_projects(&["p1"]);
    let mut initial = batch(
        "/a",
        "s1",
        "p1",
        &[
            ("k-outdated", PHRASE),
            ("k-conflict", PHRASE),
            ("k-settled", PHRASE),
            ("k-keep", PHRASE),
            ("k-pending", PHRASE),
        ],
    );
    set_versions(&mut initial, 2, 1);
    for ev in &mut initial.events {
        ev.author_kind = AuthorKind::Unknown;
        ev.origin_kind = OriginKind::Unknown;
        ev.author_basis = "t3_unattributed".into();
    }
    initial.events[0].author_kind = AuthorKind::Human;
    initial.events[0].origin_kind = OriginKind::Direct;
    initial.events[0].author_basis = "t3_user_web".into();
    initial.events[2].author_kind = AuthorKind::Harness;
    initial.events[2].origin_kind = OriginKind::Unknown;
    initial.events[2].author_basis = "is_meta".into();

    let r0 = ingest(&mut store, &initial, 1_900);
    assert_eq!(r0.judged_keys, vec!["k-outdated"]);

    // Lower-version batch carrying the same T3 verdict (`k-outdated`) is outdated -> excluded.
    let mut outdated = batch("/old", "s1", "p1", &[("k-outdated", PHRASE)]);
    set_versions(&mut outdated, 1, 1);
    outdated.events[0].author_kind = AuthorKind::Human;
    outdated.events[0].origin_kind = OriginKind::Direct;
    outdated.events[0].author_basis = "t3_user_web".into();
    let r_old = ingest(&mut store, &outdated, 1_910);
    assert_eq!(r_old.judged_keys, Vec::<String>::new());

    // Mixed batch at v2:
    // - `k-keep` twice (deduped & sorted) -> included
    // - `k-alpha` (new T3 verdict) -> included, sorted before `k-keep`
    // - `k-conflict` (contradicting text) -> excluded
    // - `k-settled` (existing `is_meta` beats T3) -> excluded
    // - `k-pending` (pending basis, not a T3 verdict) -> excluded
    // - `k-nul` (fails redaction -> skipped) -> excluded
    let mut mixed = reread(&initial, |b| {
        let mk = |key: &str, ord: i64, text: &str, kind, origin, basis: &str| {
            let mut ev = initial.events[3].clone();
            ev.dedupe_key = key.into();
            ev.ordinal = ord;
            ev.text = text.into();
            ev.author_kind = kind;
            ev.origin_kind = origin;
            ev.author_basis = basis.into();
            ev
        };
        b.events = vec![
            mk(
                "k-keep",
                4,
                PHRASE,
                AuthorKind::Human,
                OriginKind::Direct,
                "t3_user_web",
            ),
            mk(
                "k-keep",
                4,
                PHRASE,
                AuthorKind::Human,
                OriginKind::Direct,
                "t3_user_web",
            ),
            mk(
                "k-alpha",
                10,
                PHRASE,
                AuthorKind::Agent,
                OriginKind::Delegated,
                "t3_agent",
            ),
            mk(
                "k-conflict",
                2,
                "Different wording causes content conflict.",
                AuthorKind::Human,
                OriginKind::Direct,
                "t3_user_web",
            ),
            mk(
                "k-settled",
                3,
                PHRASE,
                AuthorKind::Human,
                OriginKind::Direct,
                "t3_user_web",
            ),
            mk(
                "k-pending",
                5,
                PHRASE,
                AuthorKind::Unknown,
                OriginKind::Unknown,
                "sdk_unattributed",
            ),
            mk(
                "k-nul",
                11,
                "contains\0nul",
                AuthorKind::Human,
                OriginKind::Direct,
                "t3_user_web",
            ),
        ];
    });
    set_versions(&mut mixed, 2, 1);
    let r_mixed = ingest(&mut store, &mixed, 1_920);
    assert_eq!(r_mixed.judged_keys, vec!["k-alpha", "k-keep"]);

    // Replay still reports the adopted T3 keys while doing zero writes.
    let before_changes = total_changes(&store);
    let before_snap = full_snapshot(&store);
    let replay = IngestBatch {
        expected_cursor: Some(mixed.next_cursor.clone()),
        ..mixed
    };
    let r_replay = ingest(&mut store, &replay, 1_930);
    assert_eq!(r_replay.judged_keys, vec!["k-alpha", "k-keep"]);
    assert_eq!(total_changes(&store), before_changes);
    assert_eq!(full_snapshot(&store), before_snap);
}

#[test]
fn finish_attribution_handles_missing_tombstoned_shared_and_uses_primary_key_plan() {
    use std::collections::HashSet;

    let mut store = store_with_projects(&["p1", "p2"]);

    // Missing or invalid sessions are zero-write no-ops.
    for (prov, sess) in [
        ("claude_code", "does-not-exist"),
        ("bad provider!", "s1"),
        ("claude_code", "bad session id"),
    ] {
        let before = (total_changes(&store), full_snapshot(&store));
        let rep = store
            .finish_attribution(prov, sess, &HashSet::new(), &[0u8; 32], None, 2_000)
            .unwrap();
        assert_eq!(rep.events_updated, 0);
        assert_eq!(rep.next, None);
        assert_eq!(rep.commit_seq, None);
        assert_eq!(rep.affected_event_ids, Vec::new());
        assert_eq!((total_changes(&store), full_snapshot(&store)), before);
    }

    // Two sessions share the exact same T3-attributed event row; revoking `s1` leaves `s2` and
    // `s2`'s evidence completely intact while revoking `s1`'s memory.
    let mut s1_src = batch("/s1", "s1", "p1", &[("shared-k", PHRASE)]);
    s1_src.events[0].author_kind = AuthorKind::Human;
    s1_src.events[0].origin_kind = OriginKind::Direct;
    s1_src.events[0].author_basis = "t3_user_web".into();
    let mut s2_src = batch("/s2", "s2", "p2", &[("shared-k", PHRASE)]);
    s2_src.events[0].author_kind = AuthorKind::Human;
    s2_src.events[0].origin_kind = OriginKind::Direct;
    s2_src.events[0].author_basis = "t3_user_web".into();

    ingest(&mut store, &s1_src, 1_900);
    ingest(&mut store, &s2_src, 1_901);
    assert_eq!(count(&store, "SELECT count(*) FROM events"), 1);

    remember_quote(&mut store, "p1", Some("s1"));
    remember_quote(&mut store, "p2", Some("s2"));
    assert_eq!(drain_verify(&mut store, 2_100).promoted, 2);

    // Query plan of `FINISH_ATTRIBUTION_SCAN_SQL` must seek `session_events` primary key with
    // zero full-table scans and zero temp B-tree sorts.
    let plan: Vec<String> = store
        .connection()
        .prepare(&format!(
            "EXPLAIN QUERY PLAN {}",
            crate::ingest::FINISH_ATTRIBUTION_SCAN_SQL
        ))
        .unwrap()
        .query_map(rusqlite::params!["s1", "", 1000_i64], |r| r.get(3))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert!(
        plan.iter()
            .all(|line| !line.starts_with("SCAN ") && !line.contains("TEMP B-TREE")),
        "unexpected plan: {plan:?}"
    );

    let stamp = [0x11u8; 32];
    let fin = store
        .finish_attribution("claude_code", "s1", &HashSet::new(), &stamp, None, 2_200)
        .unwrap();
    assert_eq!(fin.events_updated, 1);
    assert_eq!(fin.next, None);
    assert!(fin.commit_seq.is_some());
    assert_eq!(count(&store, "SELECT count(*) FROM events"), 2);

    assert_eq!(drain_verify(&mut store, 2_201).revoked, 1);
    assert_eq!(
        scalar(
            &store,
            "SELECT group_concat(project_id) FROM memories WHERE effective_basis = 'human_verbatim'"
        ),
        "p2"
    );

    // Second call on `s1` with identical stamp is strictly zero-write.
    let before = (total_changes(&store), full_snapshot(&store));
    let fin2 = store
        .finish_attribution("claude_code", "s1", &HashSet::new(), &stamp, None, 2_205)
        .unwrap();
    assert_eq!(fin2.events_updated, 0);
    assert_eq!(fin2.commit_seq, None);
    assert_eq!((total_changes(&store), full_snapshot(&store)), before);

    // Tombstoned session (`s2` purged) is a zero-write no-op.
    assert!(matches!(
        store
            .purge(
                &PurgeTarget::Session(derive_session_id("claude_code", "s2")),
                2_300,
            )
            .unwrap(),
        PurgeOutcome::Purged(_)
    ));
    let before_tomb = (total_changes(&store), full_snapshot(&store));
    let fin_tomb = store
        .finish_attribution("claude_code", "s2", &HashSet::new(), &stamp, None, 2_301)
        .unwrap();
    assert_eq!(fin_tomb.events_updated, 0);
    assert_eq!(fin_tomb.commit_seq, None);
    assert_eq!((total_changes(&store), full_snapshot(&store)), before_tomb);
}

#[test]
#[allow(clippy::too_many_lines)]
fn finish_attribution_exact_update_and_scan_limits_never_read_extra_row() {
    use std::collections::HashSet;

    // 1. Exactly 200 revocable rows: page 1 hits the 200-update cap and returns a continuation
    //    cursor without reading row 201; page 2 is a zero-write empty page with `next = None`.
    {
        let mut store = store_with_projects(&["p1"]);
        let pairs: Vec<(String, String)> = (0..200)
            .map(|i| (format!("rev-{i:04}"), format!("Revocable text {i}")))
            .collect();
        let refs: Vec<(&str, &str)> = pairs
            .iter()
            .map(|(k, t)| (k.as_str(), t.as_str()))
            .collect();
        let mut src = batch("/rev200", "s-200", "p1", &refs);
        for ev in &mut src.events {
            ev.author_kind = AuthorKind::Human;
            ev.origin_kind = OriginKind::Direct;
            ev.author_basis = "t3_user_web".into();
            ev.t3_quoted_spans = vec![QuotedSpan::new(0, 4)];
        }
        ingest(&mut store, &src, 1_900);

        let stamp = [0x22u8; 32];
        let page1 = store
            .finish_attribution("claude_code", "s-200", &HashSet::new(), &stamp, None, 2_000)
            .unwrap();
        assert_eq!(page1.events_updated, 200);
        assert!(page1.commit_seq.is_some());
        let cursor1 = page1
            .next
            .expect("hitting exact 200-update cap must return continuation cursor");

        // Final page clears `attribution_due` and writes `stamp`; repeating after is zero-write.
        let page2 = store
            .finish_attribution(
                "claude_code",
                "s-200",
                &HashSet::new(),
                &stamp,
                Some(&cursor1),
                2_001,
            )
            .unwrap();
        assert_eq!(page2.events_updated, 0);
        assert_eq!(page2.next, None);
        assert_eq!(page2.commit_seq, None);

        let before_repeat = (total_changes(&store), full_snapshot(&store));
        let page2_repeat = store
            .finish_attribution(
                "claude_code",
                "s-200",
                &HashSet::new(),
                &stamp,
                Some(&cursor1),
                2_002,
            )
            .unwrap();
        assert_eq!(page2_repeat.events_updated, 0);
        assert_eq!(page2_repeat.next, None);
        assert_eq!(page2_repeat.commit_seq, None);
        assert_eq!(
            (total_changes(&store), full_snapshot(&store)),
            before_repeat
        );
    }

    // 2. Exactly 1,000 non-revocable rows: page 1 hits the 1,000-row scan cap and returns a
    //    continuation cursor with zero writes; page 2 clears `attribution_due` + writes `stamp`,
    //    and repeating is strictly zero-write.
    {
        let mut store = store_with_projects(&["p1"]);
        let mut prev = None;
        for chunk_idx in 0..5usize {
            let pairs: Vec<(String, String)> = (0..200)
                .map(|j| {
                    let i = chunk_idx * 200 + j;
                    (format!("hum-{i:04}"), format!("Direct human text {i}"))
                })
                .collect();
            let refs: Vec<(&str, &str)> = pairs
                .iter()
                .map(|(k, t)| (k.as_str(), t.as_str()))
                .collect();
            let mut src = batch("/hum1000", "s-1000", "p1", &refs);
            src.expected_cursor = prev.clone();
            src.next_cursor = make_cursor(u64::try_from((chunk_idx + 1) * 100).unwrap());
            for (j, ev) in src.events.iter_mut().enumerate() {
                ev.ordinal = i64::try_from(chunk_idx * 200 + j).unwrap();
            }
            ingest(&mut store, &src, 1_900 + i64::try_from(chunk_idx).unwrap());
            prev = Some(src.next_cursor);
        }

        let stamp = [0x33u8; 32];
        let before = (total_changes(&store), full_snapshot(&store));
        let page1 = store
            .finish_attribution(
                "claude_code",
                "s-1000",
                &HashSet::new(),
                &stamp,
                None,
                2_000,
            )
            .unwrap();
        assert_eq!(page1.events_updated, 0);
        assert_eq!(page1.commit_seq, None);
        let cursor1 = page1
            .next
            .expect("hitting exact 1,000-row scan cap must return continuation cursor");
        assert_eq!((total_changes(&store), full_snapshot(&store)), before);

        let page2 = store
            .finish_attribution(
                "claude_code",
                "s-1000",
                &HashSet::new(),
                &stamp,
                Some(&cursor1),
                2_001,
            )
            .unwrap();
        assert_eq!(page2.events_updated, 0);
        assert_eq!(page2.next, None);
        assert_eq!(page2.commit_seq, None);

        let before_repeat = (total_changes(&store), full_snapshot(&store));
        let page2_repeat = store
            .finish_attribution(
                "claude_code",
                "s-1000",
                &HashSet::new(),
                &stamp,
                Some(&cursor1),
                2_002,
            )
            .unwrap();
        assert_eq!(page2_repeat.events_updated, 0);
        assert_eq!(page2_repeat.next, None);
        assert_eq!(page2_repeat.commit_seq, None);
        assert_eq!(
            (total_changes(&store), full_snapshot(&store)),
            before_repeat
        );
    }
}
