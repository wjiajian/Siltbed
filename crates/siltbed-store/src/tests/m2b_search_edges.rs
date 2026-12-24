//! Limits of `recall`, and what a hit says about a memory with two versions.

use siltbed_core::ids::{EventId, ProjectId, VersionId};
use siltbed_core::model::{AuthorKind, EffectiveBasis, MatchQuality};
use siltbed_core::recall::{
    MAX_RECALL_LIMIT, MAX_RECALL_QUERIES, MAX_RECALL_QUERY_CHARS, MAX_SNIPPET_CHARS,
    RecallInvalidReason, RecallLayer, RecallProjectFilter,
};

use super::m2a_ingest::{make_cursor, make_event, make_session};
use super::m2b_search_followup::{create_proj, ingest_one, unwrap_ok};
use super::{approve_head, base_project_req, dump_rows, event_id, unwrap_written};
use crate::{
    ExcludeSession, IndexMismatchReason, IndexStore, IngestBatch, IngestOutcome, MemoryHit,
    PurgeTarget, RecallHitItem, RecallOutcome, RecallRequest, RecallResult, StoreError, TruthStore,
    count_events_sharing_text, recall,
};

const NOW: i64 = 9_000;
const NUMBERS: &str = "one two three four five six seven eight nine ten eleven twelve";

fn index_of(truth: &TruthStore) -> IndexStore {
    let mut index = IndexStore::open_in_memory(&truth.identity().unwrap()).unwrap();
    index.rebuild(truth).unwrap();
    index
}

fn request(queries: &[&str]) -> RecallRequest {
    RecallRequest {
        queries: queries.iter().map(ToString::to_string).collect(),
        ..RecallRequest::default()
    }
}

fn found(truth: &TruthStore, index: &IndexStore, req: &RecallRequest) -> RecallResult {
    unwrap_ok(recall(truth, index, req, NOW).unwrap())
}

fn only_memory(result: &RecallResult) -> &MemoryHit {
    match result.hits.as_slice() {
        [hit] => match &hit.item {
            RecallHitItem::Memory(memory) => memory,
            RecallHitItem::Event(_) => panic!("expected a memory"),
        },
        hits => panic!("expected one hit, got {}", hits.len()),
    }
}

/// Store what the user said in a session of its own.
fn say(truth: &mut TruthStore, project: &ProjectId, session: &str, text: &str) -> EventId {
    ingest_one(
        truth,
        &format!("/logs/{session}.jsonl"),
        session,
        Some(project),
        &format!("{session}-1"),
        text,
        AuthorKind::Human,
        Some(2_000),
        2_000,
    )
}

#[test]
fn m2b_search_accepts_requests_up_to_the_limits() {
    let truth = TruthStore::open_in_memory().unwrap();
    let index = index_of(&truth);
    let outcome = |queries: Vec<String>, limit| {
        let req = RecallRequest {
            queries,
            limit,
            ..RecallRequest::default()
        };
        match recall(&truth, &index, &req, NOW).unwrap() {
            RecallOutcome::Ok(_) => None,
            RecallOutcome::InvalidRequest(reason) => Some(reason),
        }
    };
    // Characters count, not bytes.
    let long = |chars| vec!["\u{8bb0}".repeat(chars)];
    let many = |queries| vec!["word".to_string(); queries];

    assert_eq!(outcome(many(MAX_RECALL_QUERIES), MAX_RECALL_LIMIT), None);
    assert_eq!(outcome(long(MAX_RECALL_QUERY_CHARS), 1), None);
    assert_eq!(
        outcome(many(MAX_RECALL_QUERIES + 1), 1),
        Some(RecallInvalidReason::TooManyQueries)
    );
    assert_eq!(
        outcome(long(MAX_RECALL_QUERY_CHARS + 1), 1),
        Some(RecallInvalidReason::QueryTooLong)
    );
    for limit in [0, MAX_RECALL_LIMIT + 1] {
        assert_eq!(
            outcome(Vec::new(), limit),
            Some(RecallInvalidReason::InvalidLimit)
        );
    }
}

#[test]
fn m2b_search_refuses_the_index_of_another_store() {
    let truth = TruthStore::open_in_memory().unwrap();
    let refused = |index: &IndexStore| match recall(&truth, index, &request(&[]), NOW) {
        Err(StoreError::IndexMismatch { reason }) => reason,
        other => panic!("expected a mismatch, got {other:?}"),
    };
    let other_store = index_of(&TruthStore::open_in_memory().unwrap());
    assert_eq!(refused(&other_store), IndexMismatchReason::StoreIdMismatch);

    let mut identity = truth.identity().unwrap();
    identity.store_epoch += 1;
    let before_restore = IndexStore::open_in_memory(&identity).unwrap();
    assert_eq!(
        refused(&before_restore),
        IndexMismatchReason::StoreEpochMismatch
    );
}

#[test]
fn m2b_search_goes_by_when_something_was_said_not_by_when_it_was_read() {
    let mut truth = TruthStore::open_in_memory().unwrap();
    let project = create_proj(&mut truth, "/repo/times", 1_000);
    ingest_one(
        &mut truth,
        "/logs/old.jsonl",
        "old",
        Some(&project),
        "old-1",
        "said long ago",
        AuthorKind::Human,
        Some(2_000),
        8_000,
    );
    let index = index_of(&truth);
    for (after, before, hits) in [(None, Some(2_001), 1), (Some(2_001), None, 0)] {
        let req = RecallRequest {
            after,
            before,
            ..request(&["long ago"])
        };
        assert_eq!(found(&truth, &index, &req).hits.len(), hits);
    }
}

#[test]
fn m2b_search_last_page_has_no_cursor() {
    let mut truth = TruthStore::open_in_memory().unwrap();
    let project = create_proj(&mut truth, "/repo/pages", 1_000);
    for n in 0..3 {
        let req = base_project_req(project.as_str(), "Page", &format!("pagetoken number {n}"));
        truth.remember(&req, 2_000 + n).unwrap();
    }
    let index = index_of(&truth);
    for queries in [&[][..], &["pagetoken"][..]] {
        for (limit, has_next) in [(2, true), (3, false), (4, false)] {
            let req = RecallRequest {
                limit,
                ..request(queries)
            };
            let page = found(&truth, &index, &req);
            assert_eq!(page.hits.len(), limit.min(3), "{queries:?} {limit}");
            assert_eq!(page.next_cursor.is_some(), has_next, "{queries:?} {limit}");
        }
    }
}

/// A memory with an approved and a proposed version that differ in their last word.
fn two_versions(truth: &mut TruthStore, project: &ProjectId) -> (VersionId, VersionId) {
    let first = base_project_req(project.as_str(), "Numbers", &format!("{NUMBERS} oldword"));
    let (memory, approved, _) = unwrap_written(truth.remember(&first, 2_000).unwrap());
    approve_head(truth, &memory, &approved, 2_010);
    let mut second = base_project_req(project.as_str(), "Numbers", &format!("{NUMBERS} newword"));
    second.memory_id = Some(memory);
    second.expected_version = Some(approved.clone());
    let (_, proposed, _) = unwrap_written(truth.remember(&second, 2_020).unwrap());
    (approved, proposed)
}

#[test]
fn m2b_search_two_versions_make_one_hit() {
    let mut truth = TruthStore::open_in_memory().unwrap();
    let project = create_proj(&mut truth, "/repo/versions", 1_000);
    let (approved, proposed) = two_versions(&mut truth, &project);
    let mut index = index_of(&truth);

    // Only the approved version is approved.
    let result = found(&truth, &index, &request(&["oldword"]));
    let hit = only_memory(&result);
    assert_eq!(hit.version_id, approved);
    assert_eq!(hit.effective_basis, Some(EffectiveBasis::HumanApproved));
    let result = found(&truth, &index, &request(&["newword"]));
    let hit = only_memory(&result);
    assert_eq!(hit.version_id, proposed);
    assert_eq!(hit.effective_basis, None);

    // Being approved outweighs that the word stands out more in the shorter proposal.
    let mut longer = base_project_req(project.as_str(), "Long", "");
    longer.body = format!("keyword {}", "other words ".repeat(20));
    let (memory, long, _) = unwrap_written(truth.remember(&longer, 2_030).unwrap());
    approve_head(&mut truth, &memory, &long, 2_040);
    let mut shorter = base_project_req(project.as_str(), "Short", "keyword");
    shorter.memory_id = Some(memory);
    shorter.expected_version = Some(long.clone());
    truth.remember(&shorter, 2_050).unwrap();
    index.catch_up(&truth).unwrap();
    let result = found(&truth, &index, &request(&["keyword"]));
    assert_eq!(only_memory(&result).version_id, long);
}

#[test]
fn m2b_search_two_versions_count_as_the_better_match() {
    let mut truth = TruthStore::open_in_memory().unwrap();
    let project = create_proj(&mut truth, "/repo/versions", 1_000);
    let (approved, _) = two_versions(&mut truth, &project);
    let index = index_of(&truth);

    // The approved version ranks higher though the other one has every word. That there is a
    // complete match still counts.
    let result = found(&truth, &index, &request(&[&format!("{NUMBERS} newword")]));
    assert_eq!(only_memory(&result).version_id, approved);
    assert!((result.hits[0].coverage - 1.0).abs() < 1e-9);
    assert_eq!(result.match_quality, Some(MatchQuality::Strong));
}

#[test]
fn m2b_search_for_people_leaves_out_memories_without_any_of_the_words() {
    let mut truth = TruthStore::open_in_memory().unwrap();
    let project = create_proj(&mut truth, "/repo/people", 1_000);
    for body in ["wantedword is here", "nothing of interest"] {
        let req = base_project_req(project.as_str(), "Note", body);
        truth.remember(&req, 2_000).unwrap();
    }
    let index = index_of(&truth);
    let req = RecallRequest {
        include_human_only_states: true,
        ..request(&["wantedword"])
    };
    let result = found(&truth, &index, &req);
    assert_eq!(
        only_memory(&result).snippet.text,
        "Note\nwantedword is here"
    );
}

#[test]
fn m2b_search_compares_word_scores_across_layers() {
    let mut truth = TruthStore::open_in_memory().unwrap();
    let project = create_proj(&mut truth, "/repo/layers", 1_000);
    let text = format!("sharedword {}", "padding ".repeat(200));
    say(&mut truth, &project, "layers", &text);
    let req = base_project_req(project.as_str(), "sharedword", "sharedword");
    truth.remember(&req, 2_010).unwrap();
    let index = index_of(&truth);
    let event_score = |layer| {
        let req = RecallRequest {
            layer,
            ..request(&["sharedword"])
        };
        let hits = found(&truth, &index, &req).hits;
        let event = |hit: &&crate::RecallHit| matches!(hit.item, RecallHitItem::Event(_));
        hits.iter().find(event).unwrap().score
    };
    // The memory says little else, so the word counts for more in it than in the long event.
    assert!(event_score(RecallLayer::All) < event_score(RecallLayer::Transcripts) - 0.01);
}

#[test]
fn m2b_search_snippet_shows_the_rarest_word_of_a_long_text() {
    let mut truth = TruthStore::open_in_memory().unwrap();
    let project = create_proj(&mut truth, "/repo/snippets", 1_000);
    for n in 0..5 {
        let session = format!("short-{n}");
        say(&mut truth, &project, &session, "commonword only");
    }
    // One part of the index holds about 1200 characters, a snippet 400.
    let padding = "padding ".repeat(100);
    let one_part = format!("commonword {padding} rareword");
    say(&mut truth, &project, "one-part", &one_part);
    let two_parts = format!("{padding}{padding}lastword");
    say(&mut truth, &project, "two-parts", &two_parts);
    let index = index_of(&truth);

    for (query, word, text) in [
        ("commonword rareword", "rareword", &one_part),
        ("lastword", "lastword", &two_parts),
    ] {
        let hits = found(&truth, &index, &request(&[query])).hits;
        let RecallHitItem::Event(event) = &hits[0].item else {
            panic!("expected an event");
        };
        assert!(event.snippet.text.contains(word), "{:?}", event.snippet);
        assert!(event.snippet.text.len() < text.len());
    }
}

#[test]
fn m2b_search_counts_copies_outside_of_all_merged_projects() {
    let mut truth = TruthStore::open_in_memory().unwrap();
    let target = create_proj(&mut truth, "/repo/target", 1_000);
    let merged = create_proj(&mut truth, "/repo/merged", 1_001);
    let other = create_proj(&mut truth, "/repo/other", 1_002);
    let set_merged = "UPDATE projects SET merged_into = ?1 WHERE id = ?2";
    truth
        .connection()
        .execute(set_merged, [target.as_str(), merged.as_str()])
        .unwrap();
    let text = "this sentence is said in two projects";
    say(&mut truth, &merged, "in-merged", text);
    say(&mut truth, &other, "in-other", text);
    for (project, copies) in [(&target, 1), (&merged, 1), (&other, 1)] {
        let target = PurgeTarget::Project(project.clone());
        let counted = count_events_sharing_text(&truth, &target).unwrap();
        assert_eq!(counted, Some(copies), "{project}");
    }
}

#[test]
fn m2b_search_counts_a_message_once_however_many_ways_it_was_read() {
    let mut truth = TruthStore::open_in_memory().unwrap();
    let project = create_proj(&mut truth, "/repo", 1_000);
    let deleted = say(&mut truth, &project, "s1", "this sentence is said twice");
    for (session, text) in [
        ("s2", "they said: this sentence is said twice"),
        ("s3", "they said: this sentence is said twice, I think"),
    ] {
        let mut declared = make_session(session);
        declared.project_id = Some(project.clone());
        let batch = IngestBatch {
            provider: "claude_code".into(),
            locator: format!("/logs/{session}"),
            expected_cursor: None,
            next_cursor: make_cursor(10),
            fingerprint: None,
            parser_version: 1,
            author_rule_version: 1,
            file: None,
            reread: false,
            sessions: vec![declared],
            events: vec![make_event("claude_code", session, "copied", 0, text)],
            issues: Vec::new(),
        };
        let outcome = truth.ingest_batch(&batch, 2_000).unwrap();
        assert!(matches!(outcome, IngestOutcome::Applied(_)));
    }
    let events = "SELECT id FROM events WHERE dedupe_key = 'copied'";
    assert_eq!(dump_rows(truth.connection(), events).len(), 2);
    let counted = count_events_sharing_text(&truth, &PurgeTarget::Event(deleted)).unwrap();
    assert_eq!(counted, Some(1));
}

#[test]
fn m2b_search_does_not_find_a_message_by_words_it_no_longer_has() {
    let mut truth = TruthStore::open_in_memory().unwrap();
    let project = create_proj(&mut truth, "/repo", 1_000);
    let old = say(&mut truth, &project, "s1", "please feed the cat");
    let mut index = index_of(&truth);
    let hits = |truth: &TruthStore, index: &IndexStore, word: &str| -> Vec<EventId> {
        let result = found(truth, index, &request(&[word]));
        let events = result.hits.into_iter().map(|hit| match hit.item {
            RecallHitItem::Event(event) => event.event_id,
            RecallHitItem::Memory(_) => panic!("expected an event"),
        });
        events.collect()
    };
    assert_eq!(hits(&truth, &index, "cat"), std::slice::from_ref(&old));

    // A newer parser reads other words. The index has not caught up.
    let mut declared = make_session("s1");
    declared.project_id = Some(project);
    let mut event = make_event("claude_code", "s1", "s1-1", 0, "please feed the catalog");
    event.parser_version = 2;
    let batch = IngestBatch {
        provider: "claude_code".into(),
        locator: "/logs/s1.jsonl".into(),
        expected_cursor: Some(make_cursor(10)),
        next_cursor: make_cursor(20),
        fingerprint: None,
        parser_version: 2,
        author_rule_version: 1,
        file: None,
        reread: false,
        sessions: vec![declared],
        events: vec![event],
        issues: Vec::new(),
    };
    let outcome = truth.ingest_batch(&batch, 3_000).unwrap();
    assert!(matches!(outcome, IngestOutcome::Applied(_)));
    let new = event_id(&truth, "s1-1");
    assert_ne!(new, old);

    assert_eq!(hits(&truth, &index, "cat"), []);
    index.catch_up(&truth).unwrap();
    assert_eq!(hits(&truth, &index, "cat"), []);
    assert_eq!(hits(&truth, &index, "catalog"), [new]);
}

/// Store how one session has the message that several sessions contain.
fn say_copied(truth: &mut TruthStore, project: &ProjectId, session: &str, text: &str, at: i64) {
    let mut declared = make_session(session);
    declared.project_id = Some(project.clone());
    let mut event = make_event("claude_code", session, "copied", 0, text);
    event.occurred_at = Some(at);
    let batch = IngestBatch {
        provider: "claude_code".into(),
        locator: format!("/logs/{session}"),
        expected_cursor: None,
        next_cursor: make_cursor(10),
        fingerprint: None,
        parser_version: 1,
        author_rule_version: 1,
        file: None,
        reread: false,
        sessions: vec![declared],
        events: vec![event],
        issues: Vec::new(),
    };
    let outcome = truth.ingest_batch(&batch, 5_000).unwrap();
    assert!(matches!(outcome, IngestOutcome::Applied(_)));
}

/// The beginning of every hit, asking for one hit at a time.
fn shown(truth: &TruthStore, index: &IndexStore, req: &RecallRequest) -> Vec<String> {
    let mut req = RecallRequest {
        limit: 1,
        ..req.clone()
    };
    let mut shown = Vec::new();
    loop {
        let result = found(truth, index, &req);
        shown.extend(result.hits.into_iter().map(|hit| match hit.item {
            RecallHitItem::Event(event) => event.snippet.text,
            RecallHitItem::Memory(_) => panic!("expected an event"),
        }));
        if result.next_cursor.is_none() {
            return shown;
        }
        req.cursor = result.next_cursor;
    }
}

#[test]
fn m2b_search_shows_a_message_once_however_many_ways_it_was_read() {
    let mut truth = TruthStore::open_in_memory().unwrap();
    let ours = create_proj(&mut truth, "/repo/ours", 1_000);
    let theirs = create_proj(&mut truth, "/repo/theirs", 1_000);
    say_copied(&mut truth, &ours, "s1", "shared words, first way", 1_000);
    say_copied(&mut truth, &ours, "s2", "shared words, second way", 3_000);
    say_copied(&mut truth, &theirs, "s3", "shared words, third way", 4_000);
    // These were said at 2_000, between the first two ways.
    say(&mut truth, &ours, "s4", "shared words of something else");
    say(&mut truth, &ours, "s5", "shared words of something else");
    let index = index_of(&truth);

    let all = RecallRequest::default();
    let in_ours = RecallRequest {
        projects: RecallProjectFilter::Only(ours),
        ..RecallRequest::default()
    };
    let early = RecallRequest {
        before: Some(3_000),
        ..RecallRequest::default()
    };
    let leaving_out = |session: &str| RecallRequest {
        exclude_session: Some(ExcludeSession {
            provider: "claude_code".into(),
            native_session_id: session.into(),
        }),
        ..RecallRequest::default()
    };
    let other = "shared words of something else";
    for (req, copied) in [
        (&all, Some("shared words, third way")),
        (&in_ours, Some("shared words, second way")),
        (&early, Some("shared words, first way")),
        // Whoever asks from within a session knows its messages, however others read them.
        (&leaving_out("s1"), None),
        (&leaving_out("s3"), None),
    ] {
        let mut expected: Vec<&str> = copied.into_iter().chain([other, other]).collect();
        if copied == Some("shared words, first way") {
            expected.reverse();
        }
        assert_eq!(shown(&truth, &index, req), expected, "{req:?}");

        let searched = RecallRequest {
            queries: vec!["shared words".into()],
            ..req.clone()
        };
        let mut shown = shown(&truth, &index, &searched);
        shown.sort_unstable();
        expected.sort_unstable();
        assert_eq!(shown, expected, "{searched:?}");
    }

    // Every way that the request may see can be searched for.
    for (req, way, expected) in [
        (&all, "first", Some("shared words, first way")),
        (&all, "third", Some("shared words, third way")),
        (&in_ours, "third", None),
        (&leaving_out("s1"), "third", None),
    ] {
        let searched = RecallRequest {
            queries: vec![way.into()],
            ..req.clone()
        };
        let expected: Vec<&str> = expected.into_iter().collect();
        assert_eq!(shown(&truth, &index, &searched), expected, "{searched:?}");
    }
}

#[test]
fn m2b_search_shows_a_part_far_inside_of_a_text() {
    let mut truth = TruthStore::open_in_memory().unwrap();
    let project = create_proj(&mut truth, "/repo", 1_000);
    // Characters of one to four bytes.
    let text = format!(
        "{}{} 死锁检测 🎯 {}",
        "ä测😀 ".repeat(700),
        "b字🙂 ".repeat(700),
        "the end ".repeat(300)
    );
    let event = say(&mut truth, &project, "s1", &text);
    let result = found(&truth, &index_of(&truth), &request(&["死锁检测"]));
    let [hit] = result.hits.as_slice() else {
        panic!("expected one hit: {result:?}");
    };
    let RecallHitItem::Event(hit) = &hit.item else {
        panic!("expected an event");
    };
    assert_eq!(hit.event_id, event);
    assert!(hit.snippet.text.contains("死锁检测 🎯"), "{hit:?}");
    let shown = text.chars().skip(hit.snippet.char_start);
    let shown = shown.take(hit.snippet.char_end - hit.snippet.char_start);
    assert_eq!(hit.snippet.text, shown.collect::<String>());
}

#[test]
fn m2b_search_list_shows_the_beginning_without_half_a_word() {
    let mut truth = TruthStore::open_in_memory().unwrap();
    let project = create_proj(&mut truth, "/repo", 1_000);
    let beginning = format!("{}and ", "测".repeat(MAX_SNIPPET_CHARS - 7));
    say(&mut truth, &project, "s1", &format!("{beginning}password"));
    assert_eq!(
        shown(&truth, &index_of(&truth), &request(&[])),
        [beginning.trim_end()]
    );
}

#[test]
fn m2b_search_goes_on_until_there_are_enough_messages_not_ways_to_read_them() {
    let mut truth = TruthStore::open_in_memory().unwrap();
    let project = create_proj(&mut truth, "/repo", 1_000);
    for (session, way) in [("s1", "one"), ("s2", "two")] {
        let mut declared = make_session(session);
        declared.project_id = Some(project.clone());
        let event = |number: i64| {
            let key = format!("message-{number}");
            let text = format!("shared words, way {way}");
            make_event("claude_code", session, &key, number, &text)
        };
        let batch = IngestBatch {
            provider: "claude_code".into(),
            locator: format!("/logs/{session}"),
            expected_cursor: None,
            next_cursor: make_cursor(10),
            fingerprint: None,
            parser_version: 1,
            author_rule_version: 1,
            file: None,
            reread: false,
            sessions: vec![declared],
            events: (0..150).map(event).collect(),
            issues: Vec::new(),
        };
        let outcome = truth.ingest_batch(&batch, 2_000).unwrap();
        assert!(matches!(outcome, IngestOutcome::Applied(_)));
    }
    // The first 200 documents of the index stand for fewer messages than there are.
    let index = index_of(&truth);
    assert_eq!(shown(&truth, &index, &request(&["shared"])).len(), 150);
}

#[test]
fn m2b_search_snippet_shows_what_was_found_by_the_first_of_the_best_queries() {
    let filler = "word ".repeat(200);
    for (text, queries, shown) in [
        // "cat" is rarer, but nobody said it. "truncate" is what a word was made of.
        (
            format!("scattered {filler} checkpointTruncate"),
            &["cat checkpoint truncate"][..],
            "Truncate",
        ),
        (
            format!("alpha {filler} omega"),
            &["alpha", "omega"],
            "alpha",
        ),
        (
            format!("alpha {filler} omega"),
            &["omega", "alpha"],
            "omega",
        ),
    ] {
        let mut truth = TruthStore::open_in_memory().unwrap();
        let project = create_proj(&mut truth, "/repo", 1_000);
        for text in [&text, "one", "two", "three"] {
            let written = base_project_req(project.as_str(), "Notes", text);
            unwrap_written(truth.remember(&written, 2_000).unwrap());
        }
        let index = index_of(&truth);
        for include_human_only_states in [false, true] {
            let req = RecallRequest {
                include_human_only_states,
                ..request(queries)
            };
            let result = found(&truth, &index, &req);
            let snippet = &only_memory(&result).snippet.text;
            assert!(snippet.contains(shown), "{queries:?}: {snippet}");
        }
    }
}
