//! End-to-end T3 attribution + `TruthStore::ingest_batch` tests covering verdict revocation
//! across parser versions and moved T3 threads (§3.8, §3.9, §3.12).

mod common;

use siltbed_adapters::TranscriptAdapter;
use siltbed_adapters::t3::attribute;
use siltbed_core::ingest::NormalizedEvent;
use siltbed_core::model::{AuthorKind, EffectiveBasis, OriginKind, QuotedSpan};
use siltbed_core::t3::T3Message;
use tempfile::TempDir;

use common::{
    EventSnapshotRow, PHRASE, StoreEnv, cursor, expected_event_id, expected_row, make_codex_prompt,
    parse_claude_transcript, t3_msg,
};

fn run_case_a_one_shot(
    k1_v1: &NormalizedEvent,
    k1_v2: &NormalizedEvent,
    k2_v2: &NormalizedEvent,
    h: &T3Message,
    base_ts: i64,
    later_ts: i64,
) -> Vec<EventSnapshotRow> {
    let mut one_shot = StoreEnv::new("codex", "sess-case-a", base_ts);
    one_shot.ingest(
        "/src-v1",
        None,
        cursor(10),
        vec![k1_v1.clone()],
        base_ts + 1_000,
    );
    one_shot.ingest(
        "/src-v2",
        None,
        cursor(20),
        vec![k1_v2.clone(), k2_v2.clone()],
        later_ts + 1_000,
    );
    let mut all = vec![k1_v1.clone(), k1_v2.clone(), k2_v2.clone()];
    attribute(&mut all, std::slice::from_ref(h));
    one_shot.ingest(
        "/src-v2",
        Some(cursor(20)),
        cursor(20),
        all[1..].to_vec(),
        later_ts + 2_000,
    );
    one_shot.remember_phrase(base_ts + 10_000);
    assert_eq!(one_shot.verify(later_ts + 3_000), (0, 0));
    assert_eq!(
        one_shot.bootstrap_bases(later_ts + 4_000),
        Vec::<EffectiveBasis>::new()
    );
    one_shot.transcript_snapshot(later_ts + 5_000)
}

fn assert_case_a_repromotes(
    gradual: &mut StoreEnv,
    raw_all: &[NormalizedEvent],
    records: &[T3Message],
    later_ts: i64,
) {
    let mut step3 = raw_all.to_vec();
    attribute(&mut step3, records);
    assert_eq!(step3[1].author_basis, "t3_user_web");
    assert_eq!(step3[2].author_basis, "t3_user_web");
    gradual.ingest(
        "/src-v2",
        Some(cursor(20)),
        cursor(20),
        step3[1..].to_vec(),
        later_ts + 6_000,
    );
    assert_eq!(gradual.verify(later_ts + 7_000), (1, 0));
    assert_eq!(
        gradual.bootstrap_bases(later_ts + 8_000),
        vec![EffectiveBasis::HumanVerbatim]
    );
    let final_events = gradual.transcript_snapshot(later_ts + 9_000);
    assert_eq!(
        final_events[0].0,
        expected_event_id(
            &raw_all[1],
            AuthorKind::Human,
            OriginKind::Direct,
            "t3_user_web",
            &[]
        )
    );
    assert_eq!(final_events[0].1, AuthorKind::Human);
    assert_eq!(final_events[1].1, AuthorKind::Human);
}

/// Case A: parser v1 matches `k1` via `client_id`, then parser v2 drops `client_id` while `k2`
/// appears at the record's timestamp. Re-attribution must revoke `k1` to `t3_unmatched` (so only
/// `k2` stays `human`), revoke the `human_verbatim` memory backed by `k1`, match the one-shot
/// store exactly, and allow re-promotion once a record for `k1` arrives.
#[test]
fn parser_upgrade_dropping_client_id_revokes_prior_human_verdict_and_memory() {
    let base_ts = 1_797_987_600_000_i64;
    let later_ts = base_ts + 180_000;

    let k1_v1 = make_codex_prompt("k1", 1, 1, base_ts, Some("h"));
    let k1_v2 = make_codex_prompt("k1", 1, 2, base_ts, None);
    let k2_v2 = make_codex_prompt("k2", 2, 2, later_ts, None);
    let h = t3_msg("h", "user", "web", PHRASE, later_ts);
    let h_for_k1 = t3_msg("h-k1", "user", "web", PHRASE, base_ts);

    let mut gradual = StoreEnv::new("codex", "sess-case-a", base_ts);
    gradual.ingest(
        "/src-v1",
        None,
        cursor(10),
        vec![k1_v1.clone()],
        base_ts + 1_000,
    );
    let mut step1_ev = vec![k1_v1.clone()];
    attribute(&mut step1_ev, std::slice::from_ref(&h));
    assert_eq!(step1_ev[0].author_basis, "t3_user_web");
    gradual.ingest(
        "/src-v1",
        Some(cursor(10)),
        cursor(10),
        step1_ev,
        base_ts + 2_000,
    );

    // Memory recorded 10s after `k1`: window `[base_ts + 10s - 24h, base_ts + 130s]` includes `k1`
    // and excludes `k2` (`base_ts + 180s`).
    gradual.remember_phrase(base_ts + 10_000);
    assert_eq!(gradual.verify(base_ts + 11_000), (1, 0));
    assert_eq!(
        gradual.bootstrap_bases(base_ts + 12_000),
        vec![EffectiveBasis::HumanVerbatim]
    );

    gradual.ingest(
        "/src-v2",
        None,
        cursor(20),
        vec![k1_v2.clone(), k2_v2.clone()],
        later_ts + 1_000,
    );
    let raw_all = [k1_v1.clone(), k1_v2.clone(), k2_v2.clone()];
    let mut step2 = raw_all.to_vec();
    attribute(&mut step2, std::slice::from_ref(&h));
    assert_eq!(step2[0], k1_v1);
    assert_eq!(step2[1].author_basis, "t3_unmatched");
    assert_eq!(step2[2].author_basis, "t3_user_web");

    gradual.ingest(
        "/src-v2",
        Some(cursor(20)),
        cursor(20),
        step2[1..].to_vec(),
        later_ts + 2_000,
    );
    assert_eq!(gradual.verify(later_ts + 3_000), (0, 1));
    assert_eq!(
        gradual.bootstrap_bases(later_ts + 4_000),
        Vec::<EffectiveBasis>::new()
    );

    let gradual_events = gradual.transcript_snapshot(later_ts + 5_000);
    let one_shot_events = run_case_a_one_shot(&k1_v1, &k1_v2, &k2_v2, &h, base_ts, later_ts);
    assert_eq!(gradual_events, one_shot_events);
    assert_eq!(
        gradual_events,
        vec![
            expected_row(
                &k1_v2,
                AuthorKind::Unknown,
                OriginKind::Unknown,
                "t3_unmatched",
                &[],
            ),
            expected_row(
                &k2_v2,
                AuthorKind::Human,
                OriginKind::Direct,
                "t3_user_web",
                &[],
            ),
        ]
    );

    assert_case_a_repromotes(&mut gradual, &raw_all, &[h, h_for_k1], later_ts);
}

fn run_case_b_one_shot(
    session_uuid: &str,
    locator: &str,
    raw_events: &[NormalizedEvent],
    remaining_after_move: &[T3Message],
    base_ts: i64,
) -> Vec<EventSnapshotRow> {
    let mut one_shot = StoreEnv::new("claude_code", session_uuid, base_ts);
    one_shot.ingest(
        locator,
        None,
        cursor(100),
        raw_events.to_vec(),
        base_ts + 1_000,
    );
    let mut attributed = raw_events.to_vec();
    attribute(&mut attributed, remaining_after_move);
    one_shot.ingest(
        locator,
        Some(cursor(100)),
        cursor(100),
        attributed,
        base_ts + 10_000,
    );
    one_shot.remember_phrase(base_ts + 5_000);
    assert_eq!(one_shot.verify(base_ts + 11_000), (0, 0));
    assert_eq!(
        one_shot.bootstrap_bases(base_ts + 12_000),
        Vec::<EffectiveBasis>::new()
    );
    one_shot.transcript_snapshot(base_ts + 13_000)
}

fn assert_case_b_restores(
    gradual: &mut StoreEnv,
    locator: &str,
    raw_events: &[NormalizedEvent],
    initial_msgs: &[T3Message],
    expected_t3_spans: &[QuotedSpan],
    base_ts: i64,
) {
    let mut step3 = raw_events.to_vec();
    attribute(&mut step3, initial_msgs);
    assert_eq!(step3[0].author_basis, "t3_user_web");
    assert_eq!(step3[0].t3_quoted_spans, expected_t3_spans);
    gradual.ingest(
        locator,
        Some(cursor(100)),
        cursor(100),
        step3,
        base_ts + 20_000,
    );
    assert_eq!(gradual.verify(base_ts + 21_000), (1, 0));
    assert_eq!(
        gradual.bootstrap_bases(base_ts + 22_000),
        vec![EffectiveBasis::HumanVerbatim]
    );
    // Under §16.2, queryless `recall` starts the snippet at the first kept segment outside
    // `t3_quoted_spans`, so restoring `expected_t3_spans` (`"Wrapper note.\n\n"`) yields `PHRASE`.
    assert_eq!(
        gradual.transcript_snapshot(base_ts + 23_000),
        vec![(
            expected_event_id(
                &raw_events[0],
                AuthorKind::Human,
                OriginKind::Direct,
                "t3_user_web",
                expected_t3_spans,
            ),
            AuthorKind::Human,
            Some(base_ts),
            PHRASE.to_string(),
        )]
    );
}

fn run_moved_thread_scenario(
    prompt_text: &str,
    expected_initial_t3_spans: &[QuotedSpan],
    remaining_after_move: &[T3Message],
) {
    let session_uuid = "00000000-0000-4000-8000-000000000042";
    let base_ts = 1_797_987_600_000_i64; // 2026-12-23T01:00:00.000Z

    let log_dir = TempDir::new().unwrap();
    let (locator, raw_events) = parse_claude_transcript(log_dir.path(), session_uuid, prompt_text);

    let mut initial_msgs = vec![t3_msg("m-human", "user", "web", PHRASE, base_ts)];
    initial_msgs.extend(remaining_after_move.iter().cloned());

    let mut gradual = StoreEnv::new("claude_code", session_uuid, base_ts);
    gradual.ingest(
        &locator,
        None,
        cursor(100),
        raw_events.clone(),
        base_ts + 1_000,
    );
    let mut step1 = raw_events.clone();
    attribute(&mut step1, &initial_msgs);
    assert_eq!(step1[0].author_basis, "t3_user_web");
    assert_eq!(step1[0].t3_quoted_spans, expected_initial_t3_spans);
    gradual.ingest(
        &locator,
        Some(cursor(100)),
        cursor(100),
        step1,
        base_ts + 2_000,
    );

    gradual.remember_phrase(base_ts + 5_000);
    assert_eq!(gradual.verify(base_ts + 6_000), (1, 0));
    assert_eq!(
        gradual.bootstrap_bases(base_ts + 7_000),
        vec![EffectiveBasis::HumanVerbatim]
    );

    let mut step2 = raw_events.clone();
    attribute(&mut step2, remaining_after_move);
    assert_eq!(step2[0].author_kind, AuthorKind::Unknown);
    assert_eq!(step2[0].author_basis, "t3_unmatched");
    assert_eq!(step2[0].t3_quoted_spans, Vec::<QuotedSpan>::new());
    gradual.ingest(
        &locator,
        Some(cursor(100)),
        cursor(100),
        step2,
        base_ts + 10_000,
    );
    assert_eq!(gradual.verify(base_ts + 11_000), (0, 1));
    assert_eq!(
        gradual.bootstrap_bases(base_ts + 12_000),
        Vec::<EffectiveBasis>::new()
    );

    let gradual_events = gradual.transcript_snapshot(base_ts + 13_000);
    let one_shot_events = run_case_b_one_shot(
        session_uuid,
        &locator,
        &raw_events,
        remaining_after_move,
        base_ts,
    );
    assert_eq!(gradual_events, one_shot_events);
    assert_eq!(
        gradual_events,
        vec![(
            expected_event_id(
                &raw_events[0],
                AuthorKind::Unknown,
                OriginKind::Unknown,
                "t3_unmatched",
                &[],
            ),
            AuthorKind::Unknown,
            Some(base_ts),
            prompt_text.to_string(),
        )]
    );

    assert_case_b_restores(
        &mut gradual,
        &locator,
        &raw_events,
        &initial_msgs,
        expected_initial_t3_spans,
        base_ts,
    );
}

/// Case B: Claude transcript initially attributed via thread `t1` (human) alongside unrelated
/// thread `t2` (agent). Moving `t1` away leaves only `t2`'s agent record; re-attribution must
/// revoke to `t3_unmatched` (clearing any `t3_quoted_spans`) and stop injecting the memory, then
/// restore both once `t1` returns.
#[test]
fn moving_thread_away_with_unrelated_agent_thread_revokes_and_restores() {
    let base_ts = 1_797_987_600_000_i64;
    let unrelated_agent = t3_msg(
        "m-agent-t2",
        "agent",
        "server",
        "Unrelated delegated task from another thread.",
        base_ts,
    );
    run_moved_thread_scenario(PHRASE, &[], std::slice::from_ref(&unrelated_agent));
    let wrapped = format!("Wrapper note.\n\n{PHRASE}");
    run_moved_thread_scenario(&wrapped, &[QuotedSpan::new(0, 15)], &[unrelated_agent]);
}

/// Case B variant: moving the only mapped thread away leaves zero T3 records (`&[]`).
#[test]
fn moving_only_thread_away_leaving_zero_t3_records_revokes_and_restores() {
    run_moved_thread_scenario(PHRASE, &[], &[]);
}

fn parse_claude_direct_human(
    dir: &std::path::Path,
    session_uuid: &str,
    text: &str,
) -> NormalizedEvent {
    let claude_home = dir.join("claude_direct_home");
    let proj_dir = claude_home.join("projects").join("work-siltbed-test");
    std::fs::create_dir_all(&proj_dir).unwrap();
    let path = proj_dir.join(format!("{session_uuid}.jsonl"));
    let line = serde_json::json!({
        "type": "user",
        "uuid": "u-claude-1",
        "sessionId": session_uuid,
        "timestamp": "2026-12-23T01:00:00.000Z",
        "cwd": "/work/siltbed-test",
        "origin": { "kind": "human" },
        "message": { "role": "user", "content": text }
    });
    std::fs::write(&path, format!("{line}\n")).unwrap();
    let src = siltbed_adapters::ClaudeAdapter
        .discover(&claude_home)
        .sources
        .remove(0);
    let ev = siltbed_adapters::ClaudeAdapter
        .open(&src, &siltbed_adapters::SourceState::default())
        .unwrap()
        .next_batch(&siltbed_adapters::ParseLimits::default())
        .unwrap()
        .events
        .remove(0);
    assert_eq!(ev.author_kind, AuthorKind::Human);
    assert_eq!(ev.author_basis, "origin_human");
    ev
}

/// Same `uuid` ingested from one `promptSource=sdk` source and one `origin.kind=human` source:
/// when the pending source later disappears, both a gradual store (attributed in between) and a
/// one-shot store (attributed only at the end) must settle to `t3_unmatched`, never promote, and
/// never inject into bootstrap (§3.8).
#[test]
fn only_pending_disappearing_keeps_both_stores_at_t3_unmatched() {
    use std::collections::HashSet;

    let sid = "11111111-1111-4111-8111-111111111111";
    let dir = TempDir::new().unwrap();
    let (_, pending) = parse_claude_transcript(dir.path(), sid, PHRASE);
    let human = parse_claude_direct_human(dir.path(), sid, PHRASE);
    let ts = human.occurred_at.unwrap();
    let record = t3_msg("id", "agent", "server", PHRASE, ts);

    let mut snapshots = Vec::new();
    for gradual in [true, false] {
        let mut env = StoreEnv::new("claude_code", sid, ts);
        env.ingest("/a", None, cursor(10), pending.clone(), ts + 1);
        env.ingest("/b", None, cursor(10), vec![human.clone()], ts + 2);
        if gradual {
            let mut es = vec![pending[0].clone(), human.clone()];
            attribute(&mut es, std::slice::from_ref(&record));
            let rep = env.ingest(
                "/a",
                Some(cursor(10)),
                cursor(10),
                vec![es[0].clone()],
                ts + 3,
            );
            let judged: HashSet<String> = rep.judged_keys.into_iter().collect();
            env.finish_all_attribution(&judged, ts + 4);
        }
        // Only source `/b` remains live now.
        let mut last = vec![human.clone()];
        attribute(&mut last, std::slice::from_ref(&record));
        let rep = env.ingest("/b", Some(cursor(10)), cursor(10), last, ts + 5);
        let judged: HashSet<String> = rep.judged_keys.into_iter().collect();
        env.finish_all_attribution(&judged, ts + 6);

        env.remember_phrase(ts + 7);
        assert_eq!(env.verify(ts + 8), (0, 0), "gradual={gradual}");
        assert_eq!(
            env.bootstrap_bases(ts + 9),
            Vec::<EffectiveBasis>::new(),
            "gradual={gradual}"
        );
        assert!(
            env.bootstrap_rendered(ts + 9).is_empty(),
            "gradual={gradual}"
        );

        let snap = env.transcript_snapshot(ts + 10);
        assert_eq!(
            snap,
            vec![expected_row(
                &pending[0],
                AuthorKind::Unknown,
                OriginKind::Unknown,
                "t3_unmatched",
                &[],
            )],
            "gradual={gradual}"
        );
        snapshots.push(snap);
    }
    assert_eq!(snapshots[0], snapshots[1]);
}

/// Claude same `uuid` arriving from an `origin.kind=human` source and a `promptSource=sdk` source
/// stays pending regardless of ingest order, and is corroborated once a matching T3 `user/web`
/// record exists and only the pending source remains (§3.8).
#[test]
fn claude_same_uuid_human_and_sdk_stays_pending_until_t3_corroborates() {
    use std::collections::HashSet;

    let sid = "22222222-2222-4222-8222-222222222222";
    let dir = TempDir::new().unwrap();
    let (_, pending) = parse_claude_transcript(dir.path(), sid, PHRASE);
    let human = parse_claude_direct_human(dir.path(), sid, PHRASE);
    let ts = human.occurred_at.unwrap();
    let user_record = t3_msg("m-user-web", "user", "web", PHRASE, ts);

    for human_first in [true, false] {
        let mut env = StoreEnv::new("claude_code", sid, ts);
        let first_ev = if human_first {
            env.ingest("/human", None, cursor(10), vec![human.clone()], ts + 1);
            env.ingest("/sdk", None, cursor(10), pending.clone(), ts + 2);
            &human
        } else {
            env.ingest("/sdk", None, cursor(10), pending.clone(), ts + 1);
            env.ingest("/human", None, cursor(10), vec![human.clone()], ts + 2);
            &pending[0]
        };

        // Before T3 corroboration: stored author is pending (`sdk_unattributed`), cannot promote.
        env.remember_phrase(ts + 3);
        assert_eq!(env.verify(ts + 4), (0, 0), "human_first={human_first}");
        assert_eq!(
            env.bootstrap_bases(ts + 5),
            Vec::<EffectiveBasis>::new(),
            "human_first={human_first}"
        );
        assert_eq!(
            env.transcript_snapshot(ts + 6),
            vec![expected_row(
                first_ev,
                AuthorKind::Unknown,
                OriginKind::Unknown,
                "sdk_unattributed",
                &[],
            )],
            "human_first={human_first}"
        );

        // Once only the pending source remains and T3 has a `user/web` record, it corroborates.
        let mut attributed = pending.clone();
        attribute(&mut attributed, std::slice::from_ref(&user_record));
        assert_eq!(attributed[0].author_kind, AuthorKind::Human);
        assert_eq!(attributed[0].author_basis, "t3_user_web");
        let rep = env.ingest("/sdk", Some(cursor(10)), cursor(10), attributed, ts + 7);
        assert_eq!(rep.judged_keys, vec!["u-claude-1"]);
        let judged: HashSet<String> = rep.judged_keys.into_iter().collect();
        assert_eq!(env.finish_all_attribution(&judged, ts + 8).0, 0);

        assert_eq!(env.verify(ts + 9), (1, 0), "human_first={human_first}");
        assert_eq!(
            env.bootstrap_bases(ts + 10),
            vec![EffectiveBasis::HumanVerbatim],
            "human_first={human_first}"
        );
        assert!(
            env.bootstrap_rendered(ts + 10).contains(PHRASE),
            "human_first={human_first}"
        );
        assert_eq!(
            env.transcript_snapshot(ts + 11),
            vec![expected_row(
                first_ev,
                AuthorKind::Human,
                OriginKind::Direct,
                "t3_user_web",
                &[],
            )],
            "human_first={human_first}"
        );
    }
}
