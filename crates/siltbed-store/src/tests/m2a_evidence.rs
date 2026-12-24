//! Which messages prove what a memory quotes when sessions read one message differently, or when it
//! is not known in which session the words were said (§3.9).

use serde_json::json;
use siltbed_core::ids::{EventId, MemoryId, ProjectId, VersionId};
use siltbed_core::ingest::derive_session_id;
use siltbed_core::model::{QuotedSpan, Scope};

use super::m2a_boundaries::{PHRASE, batch, count, ingest, scalar, store_with_projects, verified};
use super::m2a_claims::{
    Change, as_harness, as_pasted, as_unknown, remember_quote, reread, set_versions,
};
use super::m2a_ingest::unwrap_resolved;
use super::{base_project_req, event_id, unwrap_written};
use crate::{
    ApplyEvidenceVerificationRequest, BootstrapQuery, EvidenceMatchInput, IngestBatch,
    ProjectIdentity, PurgeOutcome, PurgeTarget, SourceMismatchReason, TruthStore,
    VerifyBatchReport, VerifyEvidenceOutcome, VerifyScope,
};

fn ingest_and_verify(
    store: &mut TruthStore,
    batch: &IngestBatch,
    now_ms: i64,
) -> VerifyBatchReport {
    let changed = ingest(store, batch, now_ms).affected_event_ids;
    let scope = VerifyScope::Events(changed);
    store.verify_evidence(&scope, None, now_ms, 10).unwrap()
}

fn is_rendered(store: &TruthStore, project: &str) -> bool {
    let query = BootstrapQuery {
        project_id: Some(ProjectId::from_raw(project)),
    };
    let rendered = store.query_bootstrap_candidates(&query, 3_000).unwrap();
    let is_active = "SELECT count(*) FROM memories WHERE effective_basis = 'human_verbatim'";
    assert_eq!(rendered.len(), usize::from(count(store, is_active) == 1));
    !rendered.is_empty()
}

fn bound_to(store: &TruthStore, version: &VersionId) -> String {
    let id = version.as_str();
    scalar(
        store,
        &format!("SELECT event_id FROM memory_evidence WHERE version_id = '{id}'"),
    )
}

fn read_by(store: &TruthStore, session: &str) -> String {
    let id = derive_session_id("claude_code", session);
    scalar(
        store,
        &format!(
            "SELECT e.id FROM events e JOIN session_events se ON se.event_id = e.id
             WHERE se.session_id = '{}' AND e.dedupe_key = 'k'",
            id.as_str()
        ),
    )
}

#[test]
fn evidence_follows_its_own_session_away_from_a_shared_reading() {
    for is_shared in [false, true] {
        let mut store = store_with_projects(&["p1", "p2"]);
        let source = batch("/a", "s1", "p1", &[("k", PHRASE)]);
        ingest(&mut store, &source, 1_900);
        let mut versions = vec![remember_quote(&mut store, "p1", Some("s1"))];
        if is_shared {
            ingest(
                &mut store,
                &batch("/b", "s2", "p2", &[("k", PHRASE)]),
                1_900,
            );
            versions.push(remember_quote(&mut store, "p2", Some("s2")));
        }
        for version in &versions {
            assert_eq!(verified(&mut store, version, 2_100).promoted, 1);
        }
        let memory = scalar(&store, "SELECT id FROM memories WHERE project_id = 'p1'");
        store.pin(&MemoryId::from_raw(memory), None, 2_101).unwrap();
        // The user says the same once more: it is no longer the only message with the quote.
        let repeated = batch("/again", "s1", "p1", &[("k2", PHRASE)]);
        ingest_and_verify(&mut store, &repeated, 2_200);

        let again = reread(&source, |batch| {
            set_versions(batch, 2, 1);
            batch.events[0].vendor_meta = json!({"model": "newer"});
        });
        let report = ingest_and_verify(&mut store, &again, 2_300);
        assert_eq!(report.still_valid, versions.len());
        assert_eq!(report.revoked + report.ambiguous, 0);
        for (version, session) in versions.iter().zip(["s1", "s2"]) {
            assert_eq!(bound_to(&store, version), read_by(&store, session));
        }
        let kept = "SELECT count(*) FROM memories
                    WHERE project_id = 'p1' AND pinned_at IS NOT NULL
                      AND effective_basis = 'human_verbatim'";
        assert_eq!(count(&store, kept), 1);

        // Deleting the repetition leaves the memory with its own evidence.
        let target = PurgeTarget::Event(event_id(&store, "k2"));
        let PurgeOutcome::Purged(report) = store.purge(&target, 2_400).unwrap() else {
            panic!("expected a purge");
        };
        assert_eq!((report.events_deleted, report.memories_deleted), (1, 0));
        assert_eq!(count(&store, kept), 1);
    }
}

#[test]
fn evidence_moves_to_a_reading_that_its_project_still_has() {
    let mut store = store_with_projects(&["p1", "p2"]);
    let source = batch("/a", "s1", "p1", &[("k", PHRASE)]);
    ingest(&mut store, &source, 1_900);
    ingest(
        &mut store,
        &batch("/b", "s2", "p2", &[("k", PHRASE)]),
        1_900,
    );
    let version = remember_quote(&mut store, "p1", None);
    assert_eq!(verified(&mut store, &version, 2_100).promoted, 1);

    // Only the session of the other project is left with the event that the evidence is bound to.
    let again = reread(&source, |batch| {
        set_versions(batch, 2, 1);
        batch.events[0].vendor_meta = json!({"model": "newer"});
    });
    let report = ingest_and_verify(&mut store, &again, 2_200);
    assert_eq!((report.refreshed, report.revoked), (1, 0));
    assert_eq!(bound_to(&store, &version), read_by(&store, "s1"));
    assert!(is_rendered(&store, "p1"));
    assert_eq!(verified(&mut store, &version, 2_300).still_valid, 1);
}

#[test]
fn a_reading_of_another_session_is_refused_even_if_its_own_would_do() {
    for (session, reason) in [
        (Some("s1"), SourceMismatchReason::SessionMismatch),
        (None, SourceMismatchReason::ProjectMismatch),
    ] {
        let mut store = store_with_projects(&["p1", "p2"]);
        ingest(
            &mut store,
            &batch("/a", "s1", "p1", &[("k", PHRASE)]),
            1_900,
        );
        let mut other = batch("/b", "s2", "p2", &[("k", PHRASE)]);
        other.events[0].vendor_meta = json!({"model": "other"});
        ingest(&mut store, &other, 1_900);
        let version = remember_quote(&mut store, "p1", session);
        let candidate = ApplyEvidenceVerificationRequest {
            version_id: version,
            ord: 0,
            outcome: EvidenceMatchInput::Matched {
                event_id: EventId::from_raw(read_by(&store, "s2")),
            },
        };
        assert_eq!(
            store
                .apply_evidence_verification(&candidate, 2_100)
                .unwrap(),
            VerifyEvidenceOutcome::SourceMismatch(reason)
        );
        let state = "SELECT source_state FROM memory_evidence";
        assert_eq!(scalar(&store, state), "pending");
    }
}

#[test]
fn a_message_said_in_two_ways_proves_nothing() {
    let changes: [Change; 3] = [
        |batch| {
            as_harness(batch);
            batch.events[0].occurred_at = Some(1_801);
        },
        |batch| batch.events[0].occurred_at = None,
        |batch| batch.events[0].text = format!("{PHRASE} and more"),
    ];
    for (case, change) in changes.into_iter().enumerate() {
        for is_promoted_first in [true, false] {
            let mut store = store_with_projects(&["p1"]);
            let source = batch("/a", "s1", "p1", &[("k", PHRASE)]);
            ingest(&mut store, &source, 1_900);
            let version = remember_quote(&mut store, "p1", Some("s1"));
            if is_promoted_first {
                assert_eq!(verified(&mut store, &version, 2_100).promoted, 1);
                assert!(is_rendered(&store, "p1"));
            }
            let report = ingest_and_verify(&mut store, &reread(&source, change), 2_200);
            assert_eq!(report.revoked, usize::from(is_promoted_first), "{case}");
            assert_eq!(verified(&mut store, &version, 2_300).promoted, 0, "{case}");
            assert!(!is_rendered(&store, "p1"));
            let author = "SELECT author_basis FROM events";
            assert_eq!(scalar(&store, author), "content_conflict");

            // A newer parser may find out what it was.
            let newer = reread(&source, |batch| {
                batch.next_cursor.byte_offset += 10;
                batch.expected_cursor = Some(super::m2a_ingest::make_cursor(20));
                set_versions(batch, 2, 1);
            });
            assert_eq!(ingest_and_verify(&mut store, &newer, 2_400).promoted, 1);
            assert!(is_rendered(&store, "p1"));
        }
    }
}

#[test]
fn every_session_the_words_may_come_from_has_to_agree() {
    // (how the other session reads the message, whether the quote is still the user's)
    let readings_of_other: [(Change, bool); 7] = [
        (as_pasted, false),
        (as_harness, false),
        (|batch| batch.events[0].author_basis = "typed".into(), true),
        (|batch| batch.events[0].vendor_meta = json!({}), true),
        (as_unknown, true),
        (|batch| batch.events[0].occurred_at = None, true),
        (
            |batch| batch.events[0].text = "Something else.".into(),
            true,
        ),
    ];
    for (case, (change, is_agreed)) in readings_of_other.into_iter().enumerate() {
        for (other_project, is_heard) in [("p1", true), ("p2", false)] {
            let expected = usize::from(is_agreed || !is_heard);
            let name = format!("{case} {other_project}");
            let first = batch("/a", "s1", "p1", &[("k", PHRASE)]);
            let mut other = batch("/b", "s2", other_project, &[("k", PHRASE)]);
            change(&mut other);

            for sources in [[&first, &other], [&other, &first]] {
                let mut store = store_with_projects(&["p1", "p2"]);
                for source in sources {
                    ingest(&mut store, source, 1_900);
                }
                let version = remember_quote(&mut store, "p1", None);
                let report = verified(&mut store, &version, 2_100);
                assert_eq!(report.promoted, expected, "{name}");
                assert_eq!(report.ambiguous, 0, "{name}");
                assert_eq!(is_rendered(&store, "p1"), expected == 1, "{name}");
            }

            // The other session is only heard of once the memory is active.
            let mut store = store_with_projects(&["p1", "p2"]);
            ingest(&mut store, &first, 1_900);
            let version = remember_quote(&mut store, "p1", None);
            assert_eq!(verified(&mut store, &version, 2_100).promoted, 1);
            ingest(&mut store, &other, 2_200);
            assert_eq!(
                is_rendered_unchecked(&store),
                expected,
                "{name}: before a check"
            );
            let changed = VerifyScope::Events(vec![EventId::from_raw(read_by(&store, "s2"))]);
            let report = store.verify_evidence(&changed, None, 2_201, 10).unwrap();
            assert_eq!(report.revoked, 1 - expected, "{name}");
            assert_eq!(is_rendered(&store, "p1"), expected == 1, "{name}");

            // It takes back what it said.
            let taken_back = reread(&other, |batch| {
                batch.events = batch_like(&first, "s2").events;
                set_versions(batch, 2, 2);
            });
            let report = ingest_and_verify(&mut store, &taken_back, 2_300);
            assert_eq!(report.promoted, 1 - expected, "{name}");
            assert!(is_rendered(&store, "p1"), "{name}");
            // Whoever names the session only depends on that one.
            let version = remember_quote(&mut store, "p1", Some("s1"));
            assert_eq!(verified(&mut store, &version, 2_400).processed, 1);
        }
    }
}

/// Rendering must not rely on a check that has yet to run.
fn is_rendered_unchecked(store: &TruthStore) -> usize {
    let query = BootstrapQuery {
        project_id: Some(ProjectId::from_raw("p1")),
    };
    store
        .query_bootstrap_candidates(&query, 3_000)
        .unwrap()
        .len()
}

fn batch_like(source: &IngestBatch, session: &str) -> IngestBatch {
    let mut copy = source.clone();
    for event in &mut copy.events {
        event.native_session_id = session.into();
    }
    copy
}

#[test]
fn what_was_pasted_is_judged_by_where_the_quote_is() {
    let text = format!("{PHRASE}. Another sentence that is a good deal longer and was pasted too.");
    let (all, quote) = (text.chars().count(), PHRASE.chars().count());
    let mut store = store_with_projects(&["p1"]);
    for (session, pasted) in [("s1", (0, quote)), ("s2", (quote + 2, all))] {
        let mut source = batch(&format!("/{session}"), session, "p1", &[("k", &text)]);
        source.events[0].quoted_spans = vec![QuotedSpan::new(pasted.0, pasted.1)];
        ingest(&mut store, &source, 1_900);
    }
    for (session, promoted) in [(None, 0), (Some("s1"), 0), (Some("s2"), 1)] {
        let version = remember_quote(&mut store, "p1", session);
        let report = verified(&mut store, &version, 2_100);
        assert_eq!(report.promoted, promoted, "{session:?}");
        assert_eq!(report.promoted + report.matched_not_promoted, 1);
    }
}

#[test]
fn words_from_nowhere_are_not_looked_for() {
    for (session, is_found) in [(None, 0), (Some("s1"), 1)] {
        let mut store = store_with_projects(&[]);
        let mut source = batch("/a", "s1", "none", &[("k", "ok")]);
        source.sessions[0].project_id = None;
        let mut request = base_project_req("none", "Release", "Keep a list of release dates.");
        request.scope = Scope::Global;
        request.project_id = None;
        request.native_session_id = session.map(Into::into);
        request.quote = Some("ok".into());
        let (_, version, _) = unwrap_written(store.remember(&request, 2_000).unwrap());

        // Neither the message that arrives nor a check of the memory binds them.
        let report = ingest_and_verify(&mut store, &source, 2_100);
        assert_eq!(report.processed, is_found);
        let state = "SELECT source_state FROM memory_evidence";
        let expected = ["pending", "matched"][is_found];
        assert_eq!(scalar(&store, state), expected);
        verified(&mut store, &version, 2_100);
        assert_eq!(scalar(&store, state), expected);
        let candidate = ApplyEvidenceVerificationRequest {
            version_id: version,
            ord: 0,
            outcome: EvidenceMatchInput::Matched {
                event_id: event_id(&store, "k"),
            },
        };
        store
            .apply_evidence_verification(&candidate, 2_100)
            .unwrap();
        assert_eq!(scalar(&store, state), expected);

        let target = PurgeTarget::Event(event_id(&store, "k"));
        let PurgeOutcome::Purged(report) = store.purge(&target, 2_300).unwrap() else {
            panic!("expected a purge");
        };
        assert_eq!(report.memories_deleted, is_found);
    }
}

#[test]
fn deleting_a_project_leaves_a_repository_with_a_similar_address() {
    let mut store = store_with_projects(&[]);
    let remotes = [
        "git@host:team/app.git",
        "git@host:/team/app.git",
        "git@host:team/app#east.git",
        "git@host:team/app#west.git",
        "git@host:team/app?two.git",
        "alice@host:team/app.git",
    ];
    let mut projects = Vec::new();
    for (session, remote) in ["a", "b", "c", "d", "e", "f"].into_iter().zip(remotes) {
        let identity = ProjectIdentity {
            git_remote: Some(remote.into()),
            cwd: Some(format!("/work/{session}")),
            ..ProjectIdentity::default()
        };
        let found = unwrap_resolved(store.ensure_project(&identity, 1).unwrap());
        let project = found.project_id;
        let source = batch(session, session, project.as_str(), &[(session, "text")]);
        ingest(&mut store, &source, 1_900);
        projects.push(project);
    }
    let PurgeOutcome::Purged(report) = store
        .purge(&PurgeTarget::Project(projects[0].clone()), 2_300)
        .unwrap()
    else {
        panic!("expected a purge");
    };
    assert_eq!((report.sessions_deleted, report.events_deleted), (1, 1));
    assert_eq!(count(&store, "SELECT count(*) FROM sessions"), 5);
}
