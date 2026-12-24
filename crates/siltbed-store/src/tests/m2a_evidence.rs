//! Which messages prove what a memory quotes when sessions read one message differently, or when it
//! is not known in which session the words were said (§3.9).

use serde_json::json;
use siltbed_core::ids::{EventId, MemoryId, ProjectId, VersionId};
use siltbed_core::ingest::derive_session_id;
use siltbed_core::model::{AuthorKind, QuotedSpan, Scope};

use super::m2a_boundaries::{
    PHRASE, assert_replay_changes_nothing, batch, count, ingest, scalar, store_with_projects,
    verified,
};
use super::m2a_claims::{
    Change, as_harness, as_pasted, as_unknown, remember_quote, reread, set_versions,
};
use super::m2a_ingest::unwrap_resolved;
use super::{base_project_req, dump_rows, event_id, total_changes, unwrap_written};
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

#[test]
fn t3_verdict_does_not_clear_transcript_pasted_spans() {
    for reverse in [false, true] {
        let mut store = store_with_projects(&["p1"]);
        let mut source = batch("/a", "s1", "p1", &[("k", PHRASE), ("k", PHRASE)]);
        as_pasted(&mut source);
        source.events[1].author_basis = "t3_user_web".into();
        if reverse {
            source.events.reverse();
        }
        ingest(&mut store, &source, 1_900);
        let expected_spans = serde_json::to_string(&[QuotedSpan::new(0, PHRASE.chars().count())])
            .expect("serialize span");
        assert_eq!(
            scalar(&store, "SELECT quoted_spans FROM events"),
            expected_spans,
            "reverse={reverse}"
        );
        let version = remember_quote(&mut store, "p1", Some("s1"));
        let report = verified(&mut store, &version, 2_100);
        assert_eq!(report.promoted, 0, "reverse={reverse}");
        assert!(!is_rendered(&store, "p1"), "reverse={reverse}");
    }
}

#[test]
fn replaying_pasted_t3_and_harness_batch_changes_nothing() {
    let mut store = store_with_projects(&["p1"]);
    let mut source = batch(
        "/a",
        "s1",
        "p1",
        &[("k", PHRASE), ("k", PHRASE), ("k", PHRASE)],
    );
    as_pasted(&mut source);
    source.events[1].author_basis = "t3_user_web".into();
    source.events[2].author_kind = AuthorKind::Harness;
    source.events[2].author_basis = "is_meta".into();
    ingest(&mut store, &source, 1_900);
    let expected_spans = serde_json::to_string(&[QuotedSpan::new(0, PHRASE.chars().count())])
        .expect("serialize span");
    assert_eq!(
        scalar(&store, "SELECT quoted_spans FROM events"),
        expected_spans
    );
    assert_replay_changes_nothing(&mut store, &source, 1_901);

    // Also verify two-source replay: transcript `/log1` marks pasted, T3 `/log2` attributes.
    let mut store2 = store_with_projects(&["p1"]);
    let mut log1 = batch("/log1", "s1", "p1", &[("k", PHRASE)]);
    as_pasted(&mut log1);
    let mut log2 = batch("/log2", "s1", "p1", &[("k", PHRASE)]);
    log2.events[0].author_basis = "t3_user_web".into();
    ingest(&mut store2, &log1, 1_900);
    ingest(&mut store2, &log2, 1_901);
    assert_replay_changes_nothing(&mut store2, &log1, 1_902);
    assert_replay_changes_nothing(&mut store2, &log2, 1_903);
}

#[test]
fn content_conflict_in_another_session_revokes_evidence_regardless_of_order() {
    for reverse in [false, true] {
        let mut store = store_with_projects(&["p1"]);
        let a = batch("/a", "s1", "p1", &[("k", PHRASE)]);
        ingest(&mut store, &a, 1_900);
        let version = remember_quote(&mut store, "p1", None);
        assert_eq!(verified(&mut store, &version, 2_100).promoted, 1);
        assert!(is_rendered(&store, "p1"));

        let mut b = batch("/b", "s2", "p1", &[("k", PHRASE), ("k", "Other text here")]);
        for ev in &mut b.events {
            ev.author_kind = AuthorKind::Harness;
            ev.origin_kind = siltbed_core::model::OriginKind::Unknown;
            ev.author_basis = "is_meta".into();
        }
        if reverse {
            b.events.reverse();
        }
        let changed = ingest(&mut store, &b, 2_200).affected_event_ids;
        // B's settled reading must become `unknown/content_conflict` regardless of order.
        let b_id = read_by(&store, "s2");
        let b_author = scalar(
            &store,
            &format!("SELECT author_kind || '/' || author_basis FROM events WHERE id = '{b_id}'"),
        );
        assert_eq!(b_author, "unknown/content_conflict", "reverse={reverse}");
        // Live bootstrap rendering already hides the memory before verification runs.
        assert_eq!(is_rendered_unchecked(&store), 0, "reverse={reverse}");

        let report = store
            .verify_evidence(&VerifyScope::Events(changed), None, 2_201, 10)
            .unwrap();
        assert_eq!(report.revoked, 1, "reverse={reverse}");
        assert!(!is_rendered(&store, "p1"), "reverse={reverse}");

        // A newer parser reading the consistent human text restores promotion.
        let recovered = reread(&b, |batch| {
            set_versions(batch, 2, 1);
            batch.events = batch_like(&a, "s2").events;
            set_versions(batch, 2, 1);
        });
        let report = ingest_and_verify(&mut store, &recovered, 2_300);
        assert_eq!(report.promoted, 1, "reverse={reverse}");
        assert!(is_rendered(&store, "p1"), "reverse={reverse}");
    }
}

#[test]
fn unknown_session_evidence_relocates_span_when_bound_reading_changes_to_another_existing_text() {
    let mut store = store_with_projects(&["p1"]);
    let a = batch("/a", "s1", "p1", &[("k", PHRASE)]);
    let mut b = batch("/b", "s2", "p1", &[("k", PHRASE)]);
    b.events[0].occurred_at = None;
    let alternate = format!("Intro. {PHRASE}");
    let mut c = batch("/c", "s3", "p1", &[("k", &alternate)]);
    c.events[0].occurred_at = None;
    for source in [&a, &b, &c] {
        ingest(&mut store, source, 1_900);
    }
    let version = remember_quote(&mut store, "p1", None);
    assert_eq!(verified(&mut store, &version, 2_100).promoted, 1);
    let phrase_len = PHRASE.chars().count();
    assert_eq!(
        scalar(
            &store,
            "SELECT json_array(span_start, span_end) FROM memory_evidence"
        ),
        format!("[0,{phrase_len}]")
    );
    assert!(is_rendered(&store, "p1"));

    // Session A now reads the same text as C (`Intro. <PHRASE>`) with a valid timestamp.
    let again = reread(&a, |batch| {
        set_versions(batch, 2, 1);
        batch.events[0].text = alternate;
    });
    let report = ingest_and_verify(&mut store, &again, 2_200);
    assert_eq!((report.refreshed, report.revoked), (1, 0));
    let expected_start = "Intro. ".chars().count();
    let expected_end = expected_start + phrase_len;
    assert_eq!(
        scalar(
            &store,
            "SELECT json_array(span_start, span_end) FROM memory_evidence"
        ),
        format!("[{expected_start},{expected_end}]")
    );
    assert!(is_rendered(&store, "p1"));

    // Re-verifying once more is a zero-write no-op.
    let changes_before = total_changes(&store);
    let reverify = verified(&mut store, &version, 2_300);
    assert_eq!((reverify.still_valid, reverify.refreshed), (1, 0));
    assert_eq!(total_changes(&store), changes_before);

    // Changing only vendor metadata on one of multiple readings keeps the same stamp and is a no-op.
    let meta_only = reread(&again, |batch| {
        set_versions(batch, 3, 1);
        batch.events[0].vendor_meta = json!({"model": "v3"});
    });
    let changed = ingest(&mut store, &meta_only, 2_400).affected_event_ids;
    let changes_before_meta = total_changes(&store);
    let meta_report = store
        .verify_evidence(&VerifyScope::Events(changed), None, 2_401, 10)
        .unwrap();
    assert_eq!((meta_report.still_valid, meta_report.refreshed), (1, 0));
    assert_eq!(total_changes(&store), changes_before_meta);
    assert!(is_rendered(&store, "p1"));
}

#[test]
fn unknown_session_evidence_checks_bound_reading_stamp_even_when_first_reading_unchanged() {
    let mut probe = store_with_projects(&["p1"]);
    let mut a = batch("/a2", "s1", "p1", &[("k", PHRASE)]);
    a.events[0].vendor_meta = json!({"tag": "a"});
    let mut b = batch("/b2", "s2", "p1", &[("k", PHRASE)]);
    b.events[0].vendor_meta = json!({"tag": "b"});
    let alt = format!("Intro. {PHRASE}");
    let mut c = batch("/c2", "s3", "p1", &[("k", &alt)]);
    c.events[0].occurred_at = None;
    for source in [&a, &b, &c] {
        ingest(&mut probe, source, 1_900);
    }
    let v_probe = remember_quote(&mut probe, "p1", None);
    assert_eq!(verified(&mut probe, &v_probe, 2_100).promoted, 1);
    let (owner_batch, other_id) = if bound_to(&probe, &v_probe) == read_by(&probe, "s1") {
        (&a, read_by(&probe, "s2"))
    } else {
        (&b, read_by(&probe, "s1"))
    };

    // Find a replacement event for the bound session whose ID sorts after the surviving `X` row,
    // so `X` remains `readings[0]` while the bound event itself moves to `Intro. X` (`readings[1]`).
    let mut verified_case = false;
    for attempt in 0..32 {
        let mut store = store_with_projects(&["p1"]);
        for source in [&a, &b, &c] {
            ingest(&mut store, source, 1_900);
        }
        let version = remember_quote(&mut store, "p1", None);
        assert_eq!(verified(&mut store, &version, 2_100).promoted, 1);
        let again = reread(owner_batch, |batch| {
            set_versions(batch, 2, 1);
            batch.events[0].text = alt.clone();
            batch.events[0].vendor_meta = json!({"attempt": attempt});
        });
        let changed = ingest(&mut store, &again, 2_200).affected_event_ids;
        let new_bound = bound_to(&store, &version);
        if other_id < new_bound {
            assert_eq!(is_rendered_unchecked(&store), 0);
            let report = store
                .verify_evidence(&VerifyScope::Events(changed), None, 2_201, 10)
                .unwrap();
            assert_eq!((report.refreshed, report.revoked), (1, 0));
            assert!(is_rendered(&store, "p1"));
            verified_case = true;
            break;
        }
    }
    assert!(
        verified_case,
        "expected an attempt with surviving X sorting before Intro. X"
    );
}

#[test]
fn t3_quoted_spans_block_promotion_and_rendering_just_like_transcript_spans() {
    let mut store = store_with_projects(&["p1"]);
    let mut source = batch("/a", "s1", "p1", &[("k", PHRASE)]);
    source.events[0].author_basis = "t3_user_web".into();
    source.events[0].t3_quoted_spans = vec![QuotedSpan::new(0, PHRASE.chars().count())];
    ingest(&mut store, &source, 1_900);

    let version = remember_quote(&mut store, "p1", Some("s1"));
    let report = verified(&mut store, &version, 2_100);
    assert_eq!((report.promoted, report.matched_not_promoted), (0, 1));
    assert!(!is_rendered(&store, "p1"));

    // Clearing T3 wrapper spans on a fresh T3 verdict allows promotion and rendering.
    let cleared = reread(&source, |batch| {
        batch.events[0].t3_quoted_spans.clear();
    });
    let report = ingest_and_verify(&mut store, &cleared, 2_200);
    assert_eq!(report.promoted, 1);
    assert!(is_rendered(&store, "p1"));

    // Adding T3 wrapper spans back hides it in bootstrap immediately and revokes on verify.
    let wrapped_again = reread(&cleared, |batch| {
        batch.events[0].t3_quoted_spans = vec![QuotedSpan::new(0, 6)];
    });
    let changed = ingest(&mut store, &wrapped_again, 2_300).affected_event_ids;
    assert_eq!(is_rendered_unchecked(&store), 0);
    let report = store
        .verify_evidence(&VerifyScope::Events(changed), None, 2_301, 10)
        .unwrap();
    assert_eq!(report.revoked, 1);
    assert!(!is_rendered(&store, "p1"));
}

#[test]
fn splitting_a_round_and_verifying_once_at_end_matches_whole_round() {
    for short in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let seed_path = dir.path().join("seed.db");
        let text = if short { "ok" } else { PHRASE };
        {
            let mut seed = TruthStore::open(&seed_path).unwrap();
            super::insert_project(&seed, "p1");
            let body = if short {
                "Publish a yearly report in May."
            } else {
                PHRASE
            };
            let mut request = base_project_req("p1", "Plan", body);
            request.native_session_id = Some("s1".into());
            request.quote = Some(text.into());
            let (_, version, _) = unwrap_written(seed.remember(&request, 2_000).unwrap());
            assert_eq!(verified(&mut seed, &version, 2_001).pending, 1);
            seed.checkpoint_wal_truncate().unwrap();
        }

        let whole_path = dir.path().join("whole.db");
        let split_path = dir.path().join("split.db");
        std::fs::copy(&seed_path, &whole_path).unwrap();
        std::fs::copy(&seed_path, &split_path).unwrap();

        let mut whole_store = TruthStore::open(&whole_path).unwrap();
        let mut split_store = TruthStore::open(&split_path).unwrap();

        let mut round = batch("/a", "s1", "p1", &[("k", text)]);
        if !short {
            round
                .events
                .push(batch("/a", "s1", "p1", &[("k2", text)]).events.remove(0));
        }
        let mut harness = round.clone();
        as_harness(&mut harness);
        round.events.push(harness.events.remove(0));
        for (i, ev) in round.events.iter_mut().enumerate() {
            ev.ordinal = i64::try_from(i).unwrap();
        }

        // Whole-round ingest, then one end-of-round verify.
        let whole_changed = ingest(&mut whole_store, &round, 2_100).affected_event_ids;
        whole_store
            .verify_evidence(&VerifyScope::Events(whole_changed), None, 2_200, 100)
            .unwrap();

        // Split-round ingest (after the second-to-last event), then one end-of-round verify.
        let mut first = round.clone();
        let last_event = first.events.pop().unwrap();
        first.next_cursor.byte_offset = 5;
        let mut split_changed = ingest(&mut split_store, &first, 2_100).affected_event_ids;
        let mut second = round.clone();
        second.expected_cursor = Some(first.next_cursor);
        second.events = vec![last_event];
        split_changed.extend(ingest(&mut split_store, &second, 2_101).affected_event_ids);
        split_store
            .verify_evidence(&VerifyScope::Events(split_changed), None, 2_200, 100)
            .unwrap();

        let memories_sql = "SELECT id, scope, project_id, lifecycle, topic_key, head_version_id,
                                   head_state, effective_version_id, effective_basis,
                                   superseded_by, pinned_at, archived_at
                            FROM memories ORDER BY id";
        let evidence_sql = "SELECT version_id, ord, quote, event_id, source_state,
                                   hex(evidence_stamp), span_start, span_end,
                                   denial_reasons, gate_version
                            FROM memory_evidence ORDER BY version_id, ord";
        assert_eq!(
            dump_rows(whole_store.connection(), memories_sql),
            dump_rows(split_store.connection(), memories_sql),
            "short={short}"
        );
        assert_eq!(
            dump_rows(whole_store.connection(), evidence_sql),
            dump_rows(split_store.connection(), evidence_sql),
            "short={short}"
        );

        let target = PurgeTarget::Event(event_id(&whole_store, "k"));
        assert_eq!(
            whole_store.plan_purge(&target).unwrap(),
            split_store.plan_purge(&target).unwrap(),
            "short={short}"
        );
        let session_target = PurgeTarget::Session(derive_session_id("claude_code", "s1"));
        assert_eq!(
            whole_store.plan_purge(&session_target).unwrap(),
            split_store.plan_purge(&session_target).unwrap(),
            "short={short}"
        );
    }
}

#[test]
fn deleting_local_repo_leaves_sibling_dot_git_repo_intact() {
    let mut store = store_with_projects(&[]);
    let mut projects = Vec::new();
    for (n, repo) in ["garden", "garden.git"].into_iter().enumerate() {
        let remote = format!("file:///repos/{repo}");
        let identity = ProjectIdentity {
            git_remote: Some(remote),
            cwd: Some(format!("/work/{n}")),
            ..ProjectIdentity::default()
        };
        let resolved = unwrap_resolved(store.ensure_project(&identity, 1_000).unwrap());
        let project = resolved.project_id;
        let session = format!("s{n}");
        let text = format!("Always keep notes for {repo} separate.");
        let source = batch(
            &format!("/log/{n}"),
            &session,
            project.as_str(),
            &[(repo, &text)],
        );
        ingest(&mut store, &source, 1_900);
        let mut req = base_project_req(project.as_str(), repo, &text);
        req.native_session_id = Some(session);
        req.quote = Some(text);
        let (_, version, _) = unwrap_written(store.remember(&req, 2_000).unwrap());
        assert_eq!(verified(&mut store, &version, 2_100).promoted, 1);
        projects.push(project);
    }
    assert_ne!(projects[0], projects[1]);

    let PurgeOutcome::Purged(report) = store
        .purge(&PurgeTarget::Project(projects[0].clone()), 3_000)
        .unwrap()
    else {
        panic!("expected a purge");
    };
    assert_eq!(
        (
            report.sessions_deleted,
            report.events_deleted,
            report.memories_deleted
        ),
        (1, 1, 1)
    );
    assert_eq!(count(&store, "SELECT count(*) FROM sessions"), 1);
    assert_eq!(count(&store, "SELECT count(*) FROM events"), 1);
    assert_eq!(count(&store, "SELECT count(*) FROM memories"), 1);
    let kept_project = projects[1].as_str();
    assert_eq!(
        scalar(&store, "SELECT project_id FROM sessions"),
        kept_project
    );
    assert_eq!(
        scalar(&store, "SELECT project_id FROM memories"),
        kept_project
    );
}

#[test]
fn examine_message_deduplicates_identical_stamps_and_drops_irrelevant_readings() {
    use crate::evidence::{QuoteOrigin, examine_message};
    use siltbed_core::model::{AuthorKind, OriginKind};

    let mut store = store_with_projects(&["p1"]);
    for i in 0..20 {
        let session = format!("s{i}");
        let mut source = batch(&format!("/log/{i}"), &session, "p1", &[("k", PHRASE)]);
        source.events[0].vendor_meta = json!({"n": i});
        ingest(&mut store, &source, 1_900);
    }
    let mut pending = batch("/log/pending", "sp", "p1", &[("k", PHRASE)]);
    pending.events[0].author_kind = AuthorKind::Unknown;
    pending.events[0].origin_kind = OriginKind::Unknown;
    pending.events[0].author_basis = "sdk_unattributed".into();
    ingest(&mut store, &pending, 1_900);

    let unrelated = batch(
        "/log/other",
        "so",
        "p1",
        &[("k", "Completely different text.")],
    );
    ingest(&mut store, &unrelated, 1_900);

    let origin = QuoteOrigin {
        scope: Scope::Project,
        project_id: Some("p1"),
        origin_project_id: None,
        provider: Some("claude_code"),
        native_session_id: None,
        recorded_at: 2_000,
    };
    let testimony = examine_message(
        store.connection(),
        &origin,
        ("claude_code", "k"),
        Some(PHRASE),
    )
    .unwrap()
    .unwrap();
    assert_eq!(testimony.readings.len(), 1);
    assert_eq!(testimony.readings[0].events.len(), 20);
    assert!(testimony.readings[0].any_in_time);
}
