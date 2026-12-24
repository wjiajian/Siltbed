//! What each session says about a message when several transcripts hold the same vendor key but do
//! not agree about it (§3.8). Only its own reading may serve as its evidence.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::json;
use siltbed_core::claims::is_content_conflict;
use siltbed_core::ids::{EventId, VersionId};
use siltbed_core::ingest::{NormalizedEvent, derive_session_id};
use siltbed_core::model::{AuthorKind, OriginKind, QuotedSpan, merge_quoted_spans};

use super::m2a_boundaries::{
    PHRASE, assert_replay_changes_nothing, batch, count, ingest, scalar, store_with_projects,
    verified,
};
use super::m2a_ingest::{full_snapshot, make_cursor, make_session, scan_dir_for_needle};
use super::randomized::XorShift64;
use super::{base_project_req, dump_rows, event_id, insert_project, total_changes, unwrap_written};
use crate::{
    IngestBatch, IngestOutcome, InvalidBatchReason, PurgeOutcome, PurgeTarget, TruthStore,
    VerifyScope, count_events_sharing_text,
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
    let versions = sources.each_ref().map(|source| {
        ingest(&mut store, source, 1_900);
        let session = &source.sessions[0];
        let project = session.project_id.as_ref().unwrap();
        remember_quote(
            &mut store,
            project.as_str(),
            Some(&session.native_session_id),
        )
    });
    for version in &versions {
        assert_eq!(verified(&mut store, version, 2_100).promoted, 1);
    }

    let report = ingest(&mut store, &reread(&sources[1], as_harness), 2_200);
    let scope = VerifyScope::Events(report.affected_event_ids);
    let report = store.verify_evidence(&scope, None, 2_201, 10).unwrap();
    assert_eq!((report.processed, report.revoked), (2, 1));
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

const CLAIM_TRANSITION_CASES: [ClaimCase; 39] = [
    // T3 Code is heard of late: transcript spans union, T3 spans come from the T3 verdict.
    (("pending", 2, 0), ("t3", 0, 5), (1, 1), ("t3", 2, 5)),
    (("pending", 2, 0), ("t3", 3, 4), (1, 1), ("t3", 3, 4)),
    (("pending", 0, 0), ("human", 0, 0), (1, 1), ("human", 0, 0)),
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
    // transcript spans; newer parser (same author rules) keeps T3 author + T3 spans and takes
    // the newer parser's transcript spans; newer author rules replace everything.
    (("t3", 0, 4), ("pending", 0, 0), (1, 1), ("t3", 0, 4)),
    (("t3", 0, 4), ("pending", 5, 0), (1, 1), ("t3", 5, 4)),
    (("t3", 3, 4), ("pending", 1, 0), (2, 1), ("t3", 1, 4)),
    (("t3", 3, 4), ("pending", 0, 0), (1, 2), ("pending", 0, 0)),
    (("human", 3, 0), ("pending", 0, 0), (1, 1), ("human", 3, 0)),
    (
        ("human", 3, 0),
        ("pending", 0, 0),
        (2, 1),
        ("pending", 0, 0),
    ),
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
    for (session, processed) in [("s2", 0), ("s1", 1)] {
        let source = batch(&format!("/{session}"), session, "p1", &[(session, PHRASE)]);
        let new = ingest(&mut store, &source, 2_100).affected_event_ids;
        let report = store
            .verify_evidence(&VerifyScope::Events(new), None, 2_200, 10)
            .unwrap();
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
        self.author.2 == "sdk_unattributed"
    }

    fn is_human(&self) -> bool {
        self.author.0 == AuthorKind::Human
    }

    fn is_from_t3(&self) -> bool {
        self.author.2.starts_with("t3_")
    }

    /// The rules of §3.8, written down once more. Returns whether the claims contradict.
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
            let is_same_question = says_the_same && self.author_rules == new.author_rules;
            let old = std::mem::replace(self, new.clone());
            if is_same_question && new.is_pending() && old.is_from_t3() {
                self.author = old.author;
                self.t3_quoted = old.t3_quoted;
            } else if !self.is_from_t3() {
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
        let is_denied = !self.is_pending() && !self.is_human() && !self.is_from_t3();
        let is_second_verdict = self.is_from_t3() && new.is_from_t3();
        let takes_new = match () {
            () if is_denied || new.is_pending() => false,
            () if self.is_pending() || is_second_verdict => true,
            () if self.is_from_t3() => !new.is_human(),
            () => new.is_from_t3() || !new.is_human(),
        };
        if takes_new {
            self.author = new.author.clone();
            self.t3_quoted = if new.is_from_t3() {
                new.t3_quoted.clone()
            } else {
                Vec::new()
            };
        }
        false
    }

    fn is_evidence(&self) -> bool {
        self.is_human()
            && self.quoted.is_empty()
            && self.t3_quoted.is_empty()
            && self.occurred_at == Some(1_800)
            && self.text.starts_with("Always")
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

/// Ingest a batch in pieces of random sizes, returning all affected event IDs across pieces.
fn ingest_in_pieces(
    store: &mut TruthStore,
    whole: &IngestBatch,
    rng: &mut XorShift64,
) -> Vec<EventId> {
    let mut piece = whole.clone();
    let mut left = whole.events.clone();
    let mut cursor = None;
    let mut affected = Vec::new();
    for at in 1.. {
        let rest = left.split_off((1 + rng.next_usize(2)).min(left.len()));
        piece.events = std::mem::replace(&mut left, rest);
        piece.expected_cursor = cursor;
        piece.next_cursor = make_cursor(at);
        cursor = Some(piece.next_cursor.clone());
        let report = ingest(store, &piece, 2_100);
        affected.extend(report.affected_event_ids);
        if left.is_empty() {
            return affected;
        }
    }
    unreachable!()
}

/// Snapshot of `memories` and `memory_evidence` (all columns except timestamps) for comparing
/// whole-round vs split-round verification.
fn memory_and_evidence_state(store: &TruthStore) -> (Vec<String>, Vec<String>) {
    let conn = store.connection();
    let memories = dump_rows(
        conn,
        "SELECT id, scope, project_id, lifecycle, topic_key, head_version_id, head_state,
                effective_version_id, effective_basis, superseded_by,
                pinned_at IS NOT NULL, archived_at IS NOT NULL
         FROM memories ORDER BY id",
    );
    let evidence = dump_rows(
        conn,
        "SELECT version_id, ord, quote, event_id, source_state, hex(evidence_stamp),
                span_start, span_end, denial_reasons, gate_version,
                stale_reviewed_at IS NOT NULL
         FROM memory_evidence ORDER BY version_id, ord",
    );
    (memories, evidence)
}

fn event_ids(store: &TruthStore) -> Vec<String> {
    let mut stmt = store
        .connection()
        .prepare("SELECT id FROM events ORDER BY id")
        .unwrap();
    stmt.query_map([], |r| r.get::<_, String>(0))
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

fn assert_purge_plans_match(
    whole: &TruthStore,
    split: &TruthStore,
    sessions: &[(&str, &str)],
    context: &str,
) {
    let ids = event_ids(whole);
    assert_eq!(ids, event_ids(split), "{context}: events differ");
    for id in ids {
        let target = PurgeTarget::Event(EventId::from_raw(id.clone()));
        let whole_plan = whole.plan_purge(&target).unwrap();
        assert!(
            matches!(whole_plan, crate::PurgePlanOutcome::Planned(_)),
            "{context}: expected Planned for event {id}"
        );
        assert_eq!(
            whole_plan,
            split.plan_purge(&target).unwrap(),
            "{context}: plan_purge(Event({id})) differs"
        );
    }
    for (session, _) in sessions {
        let target = PurgeTarget::Session(derive_session_id("claude_code", session));
        assert_eq!(
            whole.plan_purge(&target).unwrap(),
            split.plan_purge(&target).unwrap(),
            "{context}: plan_purge(Session({session})) differs"
        );
    }
}

type MemoryOwner = (Option<&'static str>, &'static str, &'static str);
type TrackedMemories = BTreeMap<String, MemoryOwner>;

fn expected_proven_owners(
    sessions: &[(&'static str, &'static str)],
    said: &BTreeMap<(String, String), Claim>,
    memories: &TrackedMemories,
) -> BTreeSet<MemoryOwner> {
    let is_proven = |(session, project, key): &MemoryOwner| {
        let claims: Vec<&Claim> = sessions
            .iter()
            .filter(|(name, of)| of == project && session.is_none_or(|own| own == *name))
            .filter_map(|(name, _)| said.get(&(name.to_string(), (*key).to_string())))
            .collect();
        if claims
            .iter()
            .any(|claim| is_content_conflict(&claim.author.2))
        {
            return false;
        }
        let relevant: Vec<&Claim> = claims
            .into_iter()
            .filter(|claim| claim.text.starts_with("Always") && !claim.is_pending())
            .collect();
        relevant.iter().any(|claim| claim.is_evidence())
            && relevant.iter().all(|claim| {
                claim.is_human() && claim.quoted.is_empty() && claim.t3_quoted.is_empty()
            })
    };
    memories
        .values()
        .copied()
        .filter(|owner| is_proven(owner))
        .collect()
}

fn seed_claims_db(
    seed_path: &std::path::Path,
    sessions: &[(&'static str, &'static str)],
) -> TrackedMemories {
    let mut memories = BTreeMap::new();
    let mut seed_store = TruthStore::open(seed_path).unwrap();
    seed_store
        .connection()
        .pragma_update(None, "synchronous", "OFF")
        .unwrap();
    insert_project(&seed_store, "p0");
    insert_project(&seed_store, "p1");
    let named = sessions
        .iter()
        .map(|&(session, project)| (Some(session), project));
    for (session, project) in named.chain([(None, "p0"), (None, "p1")]) {
        for key in ["k0", "k1"] {
            let words = format!("Always keep the {key} marker in every report");
            let mut request = base_project_req(project, "Policy", &words);
            request.native_session_id = session.map(Into::into);
            request.quote = Some(words);
            let (memory, _, _) = unwrap_written(seed_store.remember(&request, 2_000).unwrap());
            memories.insert(memory.as_str().to_string(), (session, project, key));
        }
    }
    // Additional memories spanning known/unknown sessions, short 2-3 char quotes,
    // and titles/bodies that match or differ from transcript text.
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
        unwrap_written(
            seed_store
                .remember(&request, 2_001 + i64::try_from(idx).unwrap())
                .unwrap(),
        );
    }
    seed_store.checkpoint_wal_truncate().unwrap();
    memories
}

/// Any sequence of sessions contradicting each other and themselves in every way: each session must
/// be left with what it said itself, however its transcript was split; repeating a batch must
/// change nothing; and a memory is active exactly while the session it names says so, or all that
/// it may come from if it names none.
#[test]
fn contradicting_claims_settle_at_once() {
    let sessions = [("s0", "p0"), ("s1", "p0"), ("s2", "p1"), ("s3", "p1")];
    let (mut conflicts, mut promotions, mut revocations) = (0, 0, 0);
    let dir = tempfile::tempdir().unwrap();
    let seed_path = dir.path().join("seed.db");
    let memories = seed_claims_db(&seed_path, &sessions);
    for seed in 1..=60_u64 {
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
        let mut said: BTreeMap<(String, String), Claim> = BTreeMap::new();
        for step in 0..40 {
            let name = format!("seed {seed} step {step}");
            let (session, project) = sessions[rng.next_usize(4)];
            let versions =
                [(); 2].map(|()| 1 + i64::try_from(rng.next_usize(1 + step / 10)).unwrap());
            let claims = random_claims(&mut rng, (versions[0], versions[1]));
            let mut source = batch_of_claims(&format!("/{step}"), session, project, &claims);
            set_versions(&mut source, versions[0], versions[1]);

            let report = ingest(&mut store, &source, 2_100);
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
            assert_eq!(stored_claims(&store), said, "{name}");
            let split_affected = ingest_in_pieces(&mut split_store, &source, &mut rng);
            assert_eq!(held(&split_store), held(&store), "{name}");
            let orphans = "SELECT count(*) FROM events
                           WHERE id NOT IN (SELECT event_id FROM session_events)";
            assert_eq!(count(&store, orphans), 0, "{name}");
            assert_replay_changes_nothing(&mut store, &source, 2_101);

            let scope = VerifyScope::Events(report.affected_event_ids);
            let report = store.verify_evidence(&scope, None, 2_200, 200).unwrap();
            assert!(report.next.is_none());
            promotions += report.promoted;
            revocations += report.revoked;

            let split_scope = VerifyScope::Events(split_affected);
            let split_report = split_store
                .verify_evidence(&split_scope, None, 2_200, 200)
                .unwrap();
            assert!(split_report.next.is_none());

            assert_eq!(
                memory_and_evidence_state(&split_store),
                memory_and_evidence_state(&store),
                "{name}: memories or memory_evidence diverged between whole and split"
            );
            assert_purge_plans_match(&store, &split_store, &sessions, &name);

            let active = "SELECT json_group_array(id) FROM memories
                          WHERE effective_basis = 'human_verbatim'";
            let active: Vec<String> = serde_json::from_str(&scalar(&store, active)).unwrap();
            let active: BTreeSet<_> = active
                .iter()
                .filter_map(|id| memories.get(id).copied())
                .collect();
            let proven = expected_proven_owners(&sessions, &said, &memories);
            assert_eq!(active, proven, "{name}");
        }
    }
    assert!(conflicts > 200, "{conflicts}");
    assert!(
        promotions > 200 && revocations > 100,
        "{promotions} {revocations}"
    );
}
