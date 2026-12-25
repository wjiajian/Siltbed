//! End-to-end tests for attribution finalization (`IngestReport.judged_keys` and
//! `TruthStore::finish_attribution`, §3.8, §3.13).

mod common;

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

use serde_json::{Value, json};
use siltbed_adapters::t3::attribute;
use siltbed_adapters::{
    AntigravityAdapter, ClaudeAdapter, ParseLimits, SourceState, TranscriptAdapter, VendorHomes,
};
use siltbed_core::claims::T3_UNMATCHED_BASIS;
use siltbed_core::ids::{EventId, ProjectId, VersionId};
use siltbed_core::ingest::{NormalizedEvent, SourceCursor};
use siltbed_core::model::{AuthorKind, EffectiveBasis, OriginKind, QuotedSpan, TranscriptRole};
use siltbed_core::paths::SiltbedPaths;
use siltbed_core::recall::{RecallLayer, RecallProjectFilter};
use siltbed_core::t3::T3Message;
use siltbed_store::{
    BootstrapQuery, EnsureProjectOutcome, IndexStore, IngestBatch, IngestOutcome, ProjectIdentity,
    RecallHitItem, RecallOutcome, RecallRequest, SessionInput, TruthStore, recall,
};
use tempfile::TempDir;

use common::{
    EventSnapshotRow, PHRASE, StoreEnv, cursor, expected_row, make_codex_prompt,
    parse_claude_transcript, t3_msg, verify_all_changes,
};

/// A higher-version reading containing NUL fails redaction, so its revocation verdict is skipped
/// during `ingest_batch`. `judged_keys` omits `k1` and `finish_attribution` revokes `k1` to
/// `t3_unmatched`, matching one-shot and revoking the memory.
#[test]
#[allow(clippy::too_many_lines)]
fn failed_upgrade_with_nul_revokes_old_human_and_matches_one_shot() {
    let base_ts = 1_797_987_600_000_i64;
    let later_ts = base_ts + 180_000;
    let k1_v1 = make_codex_prompt("k1", 1, 1, base_ts, Some("h"));
    let mut k1_v2 = make_codex_prompt("k1", 1, 2, base_ts, None);
    k1_v2.text.push('\0');
    let k2_v2 = make_codex_prompt("k2", 2, 2, later_ts, None);
    let record = t3_msg("h", "user", "web", PHRASE, later_ts);

    let mut gradual = StoreEnv::new("codex", "sess-case-a", base_ts);
    gradual.ingest("/v1", None, cursor(10), vec![k1_v1.clone()], base_ts + 1);
    let mut step1 = vec![k1_v1.clone()];
    attribute(&mut step1, std::slice::from_ref(&record));
    let r1 = gradual.ingest("/v1", Some(cursor(10)), cursor(10), step1, base_ts + 2);
    assert_eq!(r1.judged_keys, vec!["k1"]);
    let judged1: HashSet<String> = r1.judged_keys.into_iter().collect();
    assert_eq!(gradual.finish_all_attribution(&judged1, base_ts + 3).0, 0);

    gradual.remember_phrase(base_ts + 10_000);
    assert_eq!(gradual.verify(base_ts + 11_000), (1, 0));
    assert_eq!(
        gradual.bootstrap_bases(base_ts + 12_000),
        vec![EffectiveBasis::HumanVerbatim]
    );

    let rep = gradual.ingest(
        "/v2",
        None,
        cursor(20),
        vec![k1_v2.clone(), k2_v2.clone()],
        later_ts + 1,
    );
    assert_eq!(rep.skipped_redaction_failed_events, 1);
    let mut step2 = vec![k1_v1.clone(), k1_v2.clone(), k2_v2.clone()];
    attribute(&mut step2, std::slice::from_ref(&record));
    let r2_v1 = gradual.ingest(
        "/v1",
        Some(cursor(10)),
        cursor(10),
        vec![step2[0].clone()],
        later_ts + 2,
    );
    let r2_v2 = gradual.ingest(
        "/v2",
        Some(cursor(20)),
        cursor(20),
        step2[1..].to_vec(),
        later_ts + 3,
    );
    assert_eq!(r2_v1.judged_keys, Vec::<String>::new());
    assert_eq!(r2_v2.judged_keys, vec!["k2"]);

    let judged2: HashSet<String> = r2_v2.judged_keys.into_iter().collect();
    let (revoked_events, _, _) = gradual.finish_all_attribution(&judged2, later_ts + 4);
    assert_eq!(revoked_events, 1);

    assert_eq!(gradual.verify(later_ts + 5), (0, 1));
    assert_eq!(
        gradual.bootstrap_bases(later_ts + 6),
        Vec::<EffectiveBasis>::new()
    );

    // One-shot: ingest raw readings in the same order, attribute + finish once at the end.
    let mut one_shot = StoreEnv::new("codex", "sess-case-a", base_ts);
    one_shot.ingest("/v1", None, cursor(10), vec![k1_v1.clone()], base_ts + 1);
    one_shot.ingest(
        "/v2",
        None,
        cursor(20),
        vec![k1_v2.clone(), k2_v2.clone()],
        later_ts + 1,
    );
    let o_v1 = one_shot.ingest(
        "/v1",
        Some(cursor(10)),
        cursor(10),
        vec![step2[0].clone()],
        later_ts + 2,
    );
    let o_v2 = one_shot.ingest(
        "/v2",
        Some(cursor(20)),
        cursor(20),
        step2[1..].to_vec(),
        later_ts + 3,
    );
    let o_judged: HashSet<String> = o_v1
        .judged_keys
        .into_iter()
        .chain(o_v2.judged_keys)
        .collect();
    let (o_fin, _, _) = one_shot.finish_all_attribution(&o_judged, later_ts + 4);
    assert_eq!(o_fin, 1);

    let gradual_rows = gradual.transcript_snapshot(later_ts + 7);
    let one_shot_rows = one_shot.transcript_snapshot(later_ts + 7);
    assert_eq!(gradual_rows, one_shot_rows);
    assert_eq!(
        gradual_rows,
        vec![
            expected_row(
                &k1_v1,
                AuthorKind::Unknown,
                OriginKind::Unknown,
                T3_UNMATCHED_BASIS,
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
    assert_eq!(
        gradual_rows
            .iter()
            .filter(|r| r.1 == AuthorKind::Human)
            .count(),
        1
    );
}

/// Antigravity full log (parser v2) disappears and discovery falls back to the truncated log
/// (parser v1). The lower-version reading is ignored by `ingest_batch` (`judged_keys` empty), and
/// `finish_attribution` revokes the stored v2 event to `t3_unmatched`.
#[test]
#[allow(clippy::too_many_lines)]
fn antigravity_fallback_to_truncated_log_revokes_old_human_and_matches_one_shot() {
    let temp = TempDir::new().unwrap();
    let dir = temp.path().join(
        "userdata/providers/antigravity/i/antigravity-acp/brain/session-a/.system_generated/logs",
    );
    fs::create_dir_all(&dir).unwrap();
    let line = format!(
        "{}\n",
        json!({
            "source": "USER_EXPLICIT",
            "type": "USER_INPUT",
            "status": "DONE",
            "created_at": "2026-12-23T01:00:00.000Z",
            "step_index": 1,
            "content": PHRASE
        })
    );
    for name in ["transcript_full.jsonl", "transcript.jsonl"] {
        fs::write(dir.join(name), &line).unwrap();
    }
    let read = || {
        let disc = AntigravityAdapter.discover(&VendorHomes {
            t3: Some(temp.path().into()),
            ..VendorHomes::default()
        });
        let src = &disc.sources[0];
        let batch = AntigravityAdapter
            .open(src, &SourceState::default())
            .unwrap()
            .next_batch(&ParseLimits::default())
            .unwrap();
        (src.locator.clone(), batch.events, batch.next.cursor)
    };

    let (full_loc, raw_full, full_cur) = read();
    let ts = raw_full[0].occurred_at.unwrap();
    let record = t3_msg("h", "user", "web", PHRASE, ts);

    let mut gradual = StoreEnv::new("antigravity", "session-a", ts);
    gradual.ingest(&full_loc, None, full_cur.clone(), raw_full.clone(), ts + 1);
    let mut attr1 = raw_full.clone();
    attribute(&mut attr1, &[record]);
    let r1 = gradual.ingest(
        &full_loc,
        Some(full_cur.clone()),
        full_cur.clone(),
        attr1,
        ts + 2,
    );
    assert_eq!(r1.judged_keys, vec!["session-a:1"]);
    let judged1: HashSet<String> = r1.judged_keys.into_iter().collect();
    assert_eq!(gradual.finish_all_attribution(&judged1, ts + 3).0, 0);

    gradual.remember_phrase(ts + 4);
    assert_eq!(gradual.verify(ts + 5), (1, 0));

    // Full log vanishes; discovery falls back to `transcript.jsonl` (v1) and T3 thread moved away.
    fs::rename(dir.join("transcript_full.jsonl"), dir.join("full.old")).unwrap();
    let (short_loc, raw_short, short_cur) = read();
    assert_eq!(raw_short[0].parser_version, 1);
    gradual.ingest(
        &short_loc,
        None,
        short_cur.clone(),
        raw_short.clone(),
        ts + 6,
    );
    let mut attr2 = raw_short.clone();
    attribute(&mut attr2, &[]);
    let r2 = gradual.ingest(
        &short_loc,
        Some(short_cur.clone()),
        short_cur.clone(),
        attr2.clone(),
        ts + 7,
    );
    // Outdated v1 reading must not enter `judged_keys`.
    assert_eq!(r2.judged_keys, Vec::<String>::new());
    let judged2: HashSet<String> = r2.judged_keys.into_iter().collect();
    let (updated, _, _) = gradual.finish_all_attribution(&judged2, ts + 8);
    assert_eq!(updated, 1);
    assert_eq!(gradual.verify(ts + 9), (0, 1));
    assert_eq!(
        gradual.bootstrap_bases(ts + 10),
        Vec::<EffectiveBasis>::new()
    );

    // One-shot: raw full, then raw short, then attribute + finish once at the end.
    let mut one_shot = StoreEnv::new("antigravity", "session-a", ts);
    one_shot.ingest(&full_loc, None, full_cur, raw_full.clone(), ts + 1);
    one_shot.ingest(&short_loc, None, short_cur.clone(), raw_short, ts + 6);
    let o_rep = one_shot.ingest(
        &short_loc,
        Some(short_cur.clone()),
        short_cur,
        attr2,
        ts + 7,
    );
    assert_eq!(o_rep.judged_keys, Vec::<String>::new());
    let (o_updated, _, _) = one_shot.finish_all_attribution(&HashSet::new(), ts + 8);
    assert_eq!(o_updated, 1);

    let gradual_rows = gradual.transcript_snapshot(ts + 11);
    let one_shot_rows = one_shot.transcript_snapshot(ts + 11);
    assert_eq!(gradual_rows, one_shot_rows);
    assert_eq!(
        gradual_rows,
        vec![expected_row(
            &raw_full[0],
            AuthorKind::Unknown,
            OriginKind::Unknown,
            T3_UNMATCHED_BASIS,
            &[],
        )]
    );
    assert_eq!(
        gradual_rows
            .iter()
            .filter(|r| r.1 == AuthorKind::Human)
            .count(),
        0
    );
}

/// Equal-length UUID replacement in a Claude transcript triggers a restart and produces
/// `u-claude-2`. `judged_keys` only contains `u-claude-2`, so `finish_attribution` revokes
/// `u-claude-1` to `t3_unmatched` and one T3 record proves at most one message. Also verifies
/// memory revocation when the replacement message has different text.
#[test]
#[allow(clippy::too_many_lines)]
fn claude_equal_length_uuid_replacement_revokes_old_human_and_matches_one_shot() {
    for replace_text in [false, true] {
        let temp = TempDir::new().unwrap();
        let sid = "11111111-1111-4111-8111-111111111111";
        let (file, raw1) = parse_claude_transcript(temp.path(), sid, PHRASE);
        let ts = raw1[0].occurred_at.unwrap();
        let record = t3_msg("h", "user", "web", PHRASE, ts);
        let src = ClaudeAdapter
            .discover(&VendorHomes {
                claude: Some(temp.path().join("claude_home")),
                ..VendorHomes::default()
            })
            .sources
            .remove(0);

        let mut gradual = StoreEnv::new("claude_code", sid, ts);
        let b1 = ClaudeAdapter
            .open(&src, &SourceState::default())
            .unwrap()
            .next_batch(&ParseLimits::default())
            .unwrap();
        gradual.ingest(
            &file,
            None,
            b1.next.cursor.clone(),
            b1.events.clone(),
            ts + 1,
        );
        let mut a1 = b1.events.clone();
        attribute(&mut a1, std::slice::from_ref(&record));
        let r1 = gradual.ingest(
            &file,
            Some(b1.next.cursor.clone()),
            b1.next.cursor.clone(),
            a1,
            ts + 2,
        );
        assert_eq!(r1.judged_keys, vec!["u-claude-1"]);
        let judged1: HashSet<String> = r1.judged_keys.into_iter().collect();
        assert_eq!(gradual.finish_all_attribution(&judged1, ts + 3).0, 0);

        gradual.remember_phrase(ts + 4);
        assert_eq!(gradual.verify(ts + 5), (1, 0));

        // Replace `u-claude-1` with equal-length `u-claude-2`.
        let mut text = fs::read_to_string(&file)
            .unwrap()
            .replace("u-claude-1", "u-claude-2");
        if replace_text {
            text = text.replace(PHRASE, "Something completely unrelated to rules.");
        }
        fs::write(&file, text).unwrap();
        let b2 = ClaudeAdapter
            .open(&src, &b1.next)
            .unwrap()
            .next_batch(&ParseLimits::default())
            .unwrap();
        assert!(b2.restarted);
        gradual.ingest(
            &file,
            Some(b1.next.cursor.clone()),
            b2.next.cursor.clone(),
            b2.events.clone(),
            ts + 10,
        );
        let mut a2 = b2.events.clone();
        attribute(&mut a2, std::slice::from_ref(&record));
        let r2 = gradual.ingest(
            &file,
            Some(b2.next.cursor.clone()),
            b2.next.cursor.clone(),
            a2.clone(),
            ts + 11,
        );
        assert_eq!(r2.judged_keys, vec!["u-claude-2"]);
        let judged2: HashSet<String> = r2.judged_keys.into_iter().collect();
        let (updated, _, _) = gradual.finish_all_attribution(&judged2, ts + 12);
        assert_eq!(updated, 1);

        let (_, revoked) = gradual.verify(ts + 13);

        // One-shot: raw b1, raw b2, attribute + finish once at the end.
        let mut one_shot = StoreEnv::new("claude_code", sid, ts);
        one_shot.ingest(
            &file,
            None,
            b1.next.cursor.clone(),
            b1.events.clone(),
            ts + 1,
        );
        one_shot.ingest(
            &file,
            Some(b1.next.cursor.clone()),
            b2.next.cursor.clone(),
            b2.events.clone(),
            ts + 10,
        );
        let o2 = one_shot.ingest(
            &file,
            Some(b2.next.cursor.clone()),
            b2.next.cursor.clone(),
            a2,
            ts + 11,
        );
        let o_judged: HashSet<String> = o2.judged_keys.into_iter().collect();
        let (o_updated, _, _) = one_shot.finish_all_attribution(&o_judged, ts + 12);
        assert_eq!(o_updated, 1);

        let gradual_rows = gradual.transcript_snapshot(ts + 14);
        let one_shot_rows = one_shot.transcript_snapshot(ts + 14);
        assert_eq!(gradual_rows, one_shot_rows, "replace_text={replace_text}");
        assert_eq!(gradual_rows.len(), 2);

        let human_count = gradual_rows
            .iter()
            .filter(|r| r.1 == AuthorKind::Human)
            .count();
        if replace_text {
            assert_eq!(human_count, 0);
            assert_eq!(revoked, 1);
            assert_eq!(
                gradual.bootstrap_bases(ts + 15),
                Vec::<EffectiveBasis>::new()
            );
        } else {
            assert_eq!(human_count, 1);
        }
    }
}

/// When a session exceeds the attribution text cap and finishes with an empty `judged` set, every
/// pending and T3-attributed user message becomes `t3_unmatched` (clearing `t3_quoted_spans` and
/// preserving transcript `quoted_spans`), while transcript-claimed `origin_human`, settled
/// non-human, and assistant messages remain untouched.
#[test]
#[allow(clippy::too_many_lines)]
fn oversized_session_finishes_with_empty_judged_and_revokes_all_t3_verdicts() {
    let ts = 1_797_987_600_000_i64;
    let mut env = StoreEnv::new("claude_code", "sess-oversized", ts);

    let mut t3_human = make_codex_prompt("k-t3-human", 1, 1, ts, None);
    t3_human.provider = "claude_code".into();
    t3_human.native_session_id = "sess-oversized".into();
    let pasted = "<pasted_content>x</pasted_content>";
    let prefix = format!("{pasted} Wrapper note. ");
    t3_human.text = format!("{prefix}{PHRASE}");
    t3_human.quoted_spans = vec![QuotedSpan::new(0, pasted.chars().count())];
    t3_human.t3_quoted_spans = vec![QuotedSpan::new(0, prefix.chars().count())];
    t3_human.author_kind = AuthorKind::Human;
    t3_human.origin_kind = OriginKind::Direct;
    t3_human.author_basis = "t3_user_web".into();

    let mut t3_agent = t3_human.clone();
    t3_agent.dedupe_key = "k-t3-agent".into();
    t3_agent.ordinal = 2;
    t3_agent.text = "Delegated agent prompt.".into();
    t3_agent.quoted_spans.clear();
    t3_agent.t3_quoted_spans.clear();
    t3_agent.author_kind = AuthorKind::Agent;
    t3_agent.origin_kind = OriginKind::Delegated;
    t3_agent.author_basis = "t3_agent".into();

    let mut pending = t3_agent.clone();
    pending.dedupe_key = "k-pending".into();
    pending.ordinal = 3;
    pending.text = "Still pending prompt.".into();
    pending.author_kind = AuthorKind::Unknown;
    pending.origin_kind = OriginKind::Unknown;
    pending.author_basis = "sdk_unattributed".into();

    let mut direct_human = t3_agent.clone();
    direct_human.dedupe_key = "k-origin-human".into();
    direct_human.ordinal = 4;
    direct_human.text = "Never force push shared release branches.".into();
    direct_human.author_kind = AuthorKind::Human;
    direct_human.origin_kind = OriginKind::Direct;
    direct_human.author_basis = "origin_human".into();

    let mut harness = t3_agent.clone();
    harness.dedupe_key = "k-harness".into();
    harness.ordinal = 5;
    harness.text = "System meta note.".into();
    harness.author_kind = AuthorKind::Harness;
    harness.origin_kind = OriginKind::Unknown;
    harness.author_basis = "is_meta".into();

    let mut assistant = t3_agent.clone();
    assistant.dedupe_key = "k-asst".into();
    assistant.ordinal = 6;
    assistant.role = TranscriptRole::Assistant;
    assistant.text = "Assistant response.".into();
    assistant.author_kind = AuthorKind::Agent;
    assistant.origin_kind = OriginKind::Direct;
    assistant.author_basis = "role_assistant".into();

    env.ingest(
        "/src",
        None,
        cursor(100),
        vec![
            t3_human.clone(),
            t3_agent.clone(),
            pending.clone(),
            direct_human.clone(),
            harness.clone(),
            assistant.clone(),
        ],
        ts + 1,
    );

    env.remember_quote("t3-rule", PHRASE, ts + 2);
    env.remember_quote(
        "direct-rule",
        "Never force push shared release branches.",
        ts + 3,
    );
    assert_eq!(env.verify(ts + 4), (2, 0));
    assert_eq!(env.bootstrap_bases(ts + 6).len(), 2);

    // Finish with an empty `judged` set (as when session user text exceeds 64 MiB).
    let (updated, _, pages) = env.finish_all_attribution(&HashSet::new(), ts + 10);
    assert_eq!(pages, 1);
    assert_eq!(updated, 3);
    assert_eq!(env.verify(ts + 11), (0, 1));
    // Only the `origin_human`-backed memory remains injected.
    assert_eq!(
        env.bootstrap_bases(ts + 12),
        vec![EffectiveBasis::HumanVerbatim]
    );

    let rows = env.transcript_snapshot(ts + 13);
    let mut want = vec![
        expected_row(
            &t3_human,
            AuthorKind::Unknown,
            OriginKind::Unknown,
            T3_UNMATCHED_BASIS,
            &[],
        ),
        expected_row(
            &t3_agent,
            AuthorKind::Unknown,
            OriginKind::Unknown,
            T3_UNMATCHED_BASIS,
            &[],
        ),
        expected_row(
            &pending,
            AuthorKind::Unknown,
            OriginKind::Unknown,
            T3_UNMATCHED_BASIS,
            &[],
        ),
        expected_row(
            &direct_human,
            AuthorKind::Human,
            OriginKind::Direct,
            "origin_human",
            &[],
        ),
        expected_row(
            &harness,
            AuthorKind::Harness,
            OriginKind::Unknown,
            "is_meta",
            &[],
        ),
        expected_row(
            &assistant,
            AuthorKind::Agent,
            OriginKind::Direct,
            "role_assistant",
            &[],
        ),
    ];
    want.sort_by(|a, b| a.2.cmp(&b.2).then_with(|| a.0.cmp(&b.0)));
    assert_eq!(rows, want);

    // Repeating with empty `judged` and same stamp is zero-write.
    let repeat = env
        .truth
        .finish_attribution(
            "claude_code",
            "sess-oversized",
            &HashSet::new(),
            &[0u8; 32],
            None,
            ts + 20,
        )
        .unwrap();
    assert_eq!(repeat.events_updated, 0);
    assert_eq!(repeat.next, None);
    assert_eq!(repeat.commit_seq, None);
    assert_eq!(repeat.affected_event_ids, Vec::new());
}

/// When all sources remain and nothing changed, re-running `attribute`, `ingest_batch`, and
/// `finish_attribution` produces zero writes.
#[test]
fn unchanged_sources_reattribute_and_finish_is_zero_write() {
    let ts = 1_797_987_600_000_i64;
    let mut env = StoreEnv::new("codex", "sess-idempotent", ts);
    let mut e1 = make_codex_prompt("k1", 1, 1, ts, Some("m1"));
    e1.native_session_id = "sess-idempotent".into();
    let mut e2 = make_codex_prompt("k2", 2, 1, ts + 5_000, None);
    e2.native_session_id = "sess-idempotent".into();
    e2.text = "No T3 match for this prompt.".into();
    let records = [t3_msg("m1", "user", "web", PHRASE, ts)];

    env.ingest(
        "/s1",
        None,
        cursor(50),
        vec![e1.clone(), e2.clone()],
        ts + 1,
    );
    let mut first = vec![e1.clone(), e2.clone()];
    attribute(&mut first, &records);
    let r1 = env.ingest("/s1", Some(cursor(50)), cursor(50), first, ts + 2);
    assert_eq!(r1.judged_keys, vec!["k1", "k2"]);
    let stamp = [0x44u8; 32];
    let j1: HashSet<String> = r1.judged_keys.into_iter().collect();
    let f1 = env
        .truth
        .finish_attribution("codex", "sess-idempotent", &j1, &stamp, None, ts + 3)
        .unwrap();
    assert_eq!(f1.events_updated, 0);
    assert_eq!(f1.commit_seq, None);

    env.index.catch_up(&env.truth).unwrap();

    // Second pass with identical sources & records: strictly zero writes everywhere.
    let mut second = vec![e1, e2];
    attribute(&mut second, &records);
    let r2 = env.ingest("/s1", Some(cursor(50)), cursor(50), second, ts + 10);
    assert_eq!(r2.events_inserted, 0);
    assert_eq!(r2.events_updated, 0);
    assert_eq!(r2.links_upserted, 0);
    assert_eq!(r2.commit_seq, None);
    assert_eq!(r2.affected_event_ids, Vec::new());
    assert_eq!(r2.judged_keys, vec!["k1", "k2"]);

    let j2: HashSet<String> = r2.judged_keys.into_iter().collect();
    let f2 = env
        .truth
        .finish_attribution("codex", "sess-idempotent", &j2, &stamp, None, ts + 11)
        .unwrap();
    assert_eq!(f2.events_updated, 0);
    assert_eq!(f2.next, None);
    assert_eq!(f2.commit_seq, None);
    assert_eq!(f2.affected_event_ids, Vec::new());

    let catch_up = env.index.catch_up(&env.truth).unwrap();
    assert_eq!(catch_up.entities_processed, 0);
    assert_eq!(catch_up.initial_seq, catch_up.final_seq);
}

/// Paginating > 200 updates in `finish_attribution` caps each transaction at 200 updates,
/// preserves judged and non-T3 rows, and yields the exact same database when stopped halfway and
/// restarted from the beginning (`after = None`).
#[test]
#[allow(clippy::too_many_lines)]
fn finish_attribution_paginates_over_200_and_resumes_from_start_identically() {
    let ts = 1_797_987_600_000_i64;
    let seed_large_session = |env: &mut StoreEnv| -> HashSet<String> {
        let mut events = Vec::new();
        let mut judged = HashSet::new();
        let mut ord = 1_i64;

        // 450 unjudged T3 human events -> must be revoked across at least 3 pages (<= 200/page).
        for i in 0..450 {
            let mut ev = make_codex_prompt(&format!("rev-{i:04}"), ord, 1, ts + ord, None);
            ev.native_session_id = "sess-big".into();
            ev.text = format!("Revoke message {i}");
            ev.author_kind = AuthorKind::Human;
            ev.origin_kind = OriginKind::Direct;
            ev.author_basis = "t3_user_web".into();
            ev.t3_quoted_spans = vec![QuotedSpan::new(0, 6)];
            events.push(ev);
            ord += 1;
        }
        // 50 judged T3 human events -> must stay Human.
        for i in 0..50 {
            let key = format!("keep-{i:04}");
            let mut ev = make_codex_prompt(&key, ord, 1, ts + ord, None);
            ev.native_session_id = "sess-big".into();
            ev.text = format!("Keep judged message {i}");
            ev.author_kind = AuthorKind::Human;
            ev.origin_kind = OriginKind::Direct;
            ev.author_basis = "t3_user_web".into();
            judged.insert(key);
            events.push(ev);
            ord += 1;
        }
        // 150 direct human + 100 assistant events -> must stay untouched.
        for i in 0..150 {
            let mut ev = make_codex_prompt(&format!("direct-{i:04}"), ord, 1, ts + ord, None);
            ev.native_session_id = "sess-big".into();
            ev.text = format!("Direct human message {i}");
            ev.author_kind = AuthorKind::Human;
            ev.origin_kind = OriginKind::Direct;
            ev.author_basis = "origin_human".into();
            events.push(ev);
            ord += 1;
        }
        for i in 0..100 {
            let mut ev = make_codex_prompt(&format!("asst-{i:04}"), ord, 1, ts + ord, None);
            ev.native_session_id = "sess-big".into();
            ev.role = TranscriptRole::Assistant;
            ev.text = format!("Assistant message {i}");
            ev.author_kind = AuthorKind::Agent;
            ev.origin_kind = OriginKind::Direct;
            ev.author_basis = "role_assistant".into();
            events.push(ev);
            ord += 1;
        }

        // Ingest in batches of 200.
        let mut prev: Option<SourceCursor> = None;
        for (bi, chunk) in events.chunks(200).enumerate() {
            let next = cursor(u64::try_from((bi + 1) * 1_000).unwrap());
            env.ingest(
                "/big",
                prev.clone(),
                next.clone(),
                chunk.to_vec(),
                ts + 10_000,
            );
            prev = Some(next);
        }
        judged
    };

    let mut straight = StoreEnv::new("codex", "sess-big", ts);
    let judged = seed_large_session(&mut straight);

    let (total_updated, _, pages) = straight.finish_all_attribution(&judged, ts + 20_000);
    assert_eq!(total_updated, 450);
    assert!(pages >= 3, "expected at least 3 pages, got {pages}");

    // Re-running after completion must do zero writes.
    let done = straight
        .truth
        .finish_attribution("codex", "sess-big", &judged, &[0u8; 32], None, ts + 20_001)
        .unwrap();
    assert_eq!(done.events_updated, 0);
    assert_eq!(done.next, None);
    assert_eq!(done.commit_seq, None);
    assert_eq!(done.affected_event_ids, Vec::new());

    // Interrupted run: commit page 1, stop, then restart from `after = None` to completion.
    let mut interrupted = StoreEnv::new("codex", "sess-big", ts);
    let judged_b = seed_large_session(&mut interrupted);
    assert_eq!(judged, judged_b);
    let first_page = interrupted
        .truth
        .finish_attribution("codex", "sess-big", &judged, &[0u8; 32], None, ts + 20_000)
        .unwrap();
    assert!(first_page.events_updated > 0 && first_page.events_updated <= 200);
    assert!(first_page.next.is_some());
    assert!(first_page.commit_seq.is_some());

    let (rest_updated, _, _) = interrupted.finish_all_attribution(&judged, ts + 20_001);
    assert_eq!(first_page.events_updated + rest_updated, 450);

    let rows_a = straight.transcript_snapshot(ts + 30_000);
    let rows_b = interrupted.transcript_snapshot(ts + 30_000);
    assert_eq!(rows_a.len(), 750);
    assert_eq!(rows_a, rows_b);
    // 50 judged T3 human + 150 origin_human = 200 Human; 450 revoked = Unknown; 100 assistant = Agent.
    assert_eq!(
        rows_a.iter().filter(|r| r.1 == AuthorKind::Human).count(),
        200
    );
    assert_eq!(
        rows_a.iter().filter(|r| r.1 == AuthorKind::Unknown).count(),
        450
    );
    assert_eq!(
        rows_a.iter().filter(|r| r.1 == AuthorKind::Agent).count(),
        100
    );
}

// ---------------------------------------------------------------------------
// Randomized real-attribute + real-TruthStore test (§4 M3)
// ---------------------------------------------------------------------------

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn range(&mut self, upper: usize) -> usize {
        if upper == 0 {
            return 0;
        }
        usize::try_from(self.next() % u64::try_from(upper).unwrap()).unwrap()
    }
}

/// Persistent read-only `sqlite3` CLI inspector for verifying truth-store columns
/// (`author_basis`, both quoted-span columns, link versions, and bound evidence `event_id`s)
/// without adding a `rusqlite` dependency to `siltbed-daemon` or test-only APIs to `siltbed-store`.
struct SqliteInspector {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

impl SqliteInspector {
    fn open(db_path: &Path) -> Self {
        let mut child = Command::new("sqlite3")
            .arg("-readonly")
            .arg(db_path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("spawn sqlite3 -readonly");
        let mut stdin = child.stdin.take().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        writeln!(stdin, ".timeout 1000\n.mode json").unwrap();
        stdin.flush().unwrap();
        Self {
            child,
            stdin,
            stdout,
        }
    }

    fn query_json(&mut self, sql: &str) -> Vec<Value> {
        const SENTINEL: &str = "__SILTBED_SQL_END__";
        writeln!(self.stdin, "{sql};\n.print {SENTINEL}").unwrap();
        self.stdin.flush().unwrap();
        let mut raw = String::new();
        let mut line = String::new();
        loop {
            line.clear();
            let n = self.stdout.read_line(&mut line).unwrap();
            assert!(n > 0, "sqlite3 exited unexpectedly while reading query");
            if line.trim_end_matches(['\r', '\n']) == SENTINEL {
                break;
            }
            raw.push_str(&line);
        }
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            Vec::new()
        } else {
            serde_json::from_str(trimmed).unwrap_or_else(|e| {
                panic!("failed to parse sqlite3 JSON ({e}): {trimmed:?}");
            })
        }
    }
}

impl Drop for SqliteInspector {
    fn drop(&mut self) {
        let _ = writeln!(self.stdin, ".quit");
        let _ = self.stdin.flush();
        let _ = self.child.wait();
    }
}

/// Complete per-message truth-store snapshot for a session, including `author_basis`, both
/// `quoted_spans` and `t3_quoted_spans`, and the link versions.
#[derive(Debug, Clone, PartialEq, Eq)]
struct FullEventRow {
    event_id: String,
    dedupe_key: String,
    text: String,
    author_kind: String,
    origin_kind: String,
    author_basis: String,
    quoted_spans: String,
    t3_quoted_spans: String,
    vendor_meta: String,
    occurred_at: Option<i64>,
    ordinal: i64,
    parser_version: i64,
    author_rule_version: i64,
    redactor_version: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct BoundMemoryRow {
    memory_id: String,
    event_id: Option<String>,
    source_state: String,
    author_kind: Option<String>,
    role: Option<String>,
    linked_in_session: bool,
}

fn sql_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

struct MultiSessionEnv {
    _dir: TempDir,
    truth: TruthStore,
    index: IndexStore,
    inspector: SqliteInspector,
}

impl MultiSessionEnv {
    fn new() -> Self {
        let dir = TempDir::new().unwrap();
        let paths = SiltbedPaths::from_root(dir.path());
        let truth = TruthStore::open_or_init(&paths).unwrap();
        let identity = truth.identity().unwrap();
        let (index, _) = IndexStore::open(&paths, &identity).unwrap();
        let inspector = SqliteInspector::open(&paths.store_db());
        Self {
            _dir: dir,
            truth,
            index,
            inspector,
        }
    }

    fn create_project(&mut self, name: &str, now_ms: i64) -> ProjectId {
        let EnsureProjectOutcome::Resolved(rep) = self
            .truth
            .ensure_project(
                &ProjectIdentity {
                    cwd: Some(format!("/work/rand-{name}")),
                    ..ProjectIdentity::default()
                },
                now_ms,
            )
            .unwrap()
        else {
            panic!("project resolution failed");
        };
        rep.project_id
    }

    #[allow(clippy::too_many_arguments)]
    fn ingest(
        &mut self,
        provider: &str,
        session_id: &str,
        project_id: &ProjectId,
        locator: &str,
        expected_cursor: Option<SourceCursor>,
        next_cursor: SourceCursor,
        parser_version: i64,
        events: Vec<NormalizedEvent>,
        now_ms: i64,
    ) -> siltbed_store::IngestReport {
        let author_rule_version = events.first().map_or(1, |ev| ev.author_rule_version);
        let batch = IngestBatch {
            provider: provider.into(),
            locator: locator.into(),
            expected_cursor,
            next_cursor,
            fingerprint: None,
            parser_version,
            author_rule_version,
            file: None,
            reread: false,
            sessions: vec![SessionInput {
                native_session_id: session_id.into(),
                project_id: Some(project_id.clone()),
                parent_native_session_id: None,
                parent_from_t3: false,
                title: None,
                cwd: Some(format!("/work/rand-{session_id}")),
                vendor_meta: None,
                started_at: None,
                last_event_at: None,
            }],
            events,
            issues: Vec::new(),
        };
        match self.truth.ingest_batch(&batch, now_ms).unwrap() {
            IngestOutcome::Applied(report) => report,
            other => panic!("unexpected ingest outcome: {other:?}"),
        }
    }

    fn finish_all(
        &mut self,
        provider: &str,
        session_id: &str,
        judged: &HashSet<String>,
        now_ms: i64,
    ) -> Vec<EventId> {
        let mut after: Option<String> = None;
        let mut affected = Vec::new();
        loop {
            let rep = self
                .truth
                .finish_attribution(
                    provider,
                    session_id,
                    judged,
                    &[0u8; 32],
                    after.as_deref(),
                    now_ms,
                )
                .unwrap();
            assert!(rep.events_updated <= 200);
            affected.extend(rep.affected_event_ids);
            if rep.next.is_none() {
                break;
            }
            after = rep.next;
        }
        affected
    }

    fn remember_rule(
        &mut self,
        provider: &str,
        session_id: &str,
        project_id: &ProjectId,
        topic_key: &str,
        quote: &str,
        recorded_at: i64,
    ) -> VersionId {
        use siltbed_core::model::{Category, Lifecycle, Scope, Stance};
        use siltbed_core::trust::WriteActor;
        use siltbed_store::{RememberOutcome, RememberRequest};

        let req = RememberRequest {
            actor: WriteActor::Agent,
            scope: Scope::Project,
            project_id: Some(project_id.clone()),
            origin_project_id: Some(project_id.clone()),
            lifecycle: Lifecycle::Durable,
            topic_key: Some(topic_key.into()),
            memory_id: None,
            expected_version: None,
            supersedes_memory_id: None,
            supersede_decision: None,
            category: Category::Workflow,
            stance: Stance::Affirmed,
            title: format!("Rule {topic_key}"),
            body: quote.into(),
            reason: "User rule".into(),
            quote: Some(quote.into()),
            unverified_quote: None,
            refs: Vec::new(),
            provider: Some(provider.into()),
            native_session_id: Some(session_id.into()),
            git_branch: None,
            confidence: 0.9,
            valid_from: None,
            valid_to: None,
            expires_at: None,
            idempotency_key: None,
            allow_global_policy_override: false,
        };
        match self.truth.remember(&req, recorded_at).unwrap() {
            RememberOutcome::Written { state, .. } => state.version_id,
            other => panic!("unexpected remember outcome: {other:?}"),
        }
    }

    fn snapshot(&mut self, project_id: &ProjectId, now_ms: i64) -> Vec<EventSnapshotRow> {
        self.index.catch_up(&self.truth).unwrap();
        let mut out = Vec::new();
        let mut cursor = None;
        loop {
            let req = RecallRequest {
                queries: Vec::new(),
                layer: RecallLayer::Transcripts,
                projects: RecallProjectFilter::Only(project_id.clone()),
                limit: 50,
                cursor,
                ..RecallRequest::default()
            };
            let RecallOutcome::Ok(res) = recall(&self.truth, &self.index, &req, now_ms).unwrap()
            else {
                panic!("expected valid recall");
            };
            for hit in res.hits {
                if let RecallHitItem::Event(ev) = hit.item {
                    out.push((
                        ev.event_id.as_str().to_string(),
                        ev.author_kind,
                        ev.occurred_at,
                        ev.snippet.text,
                    ));
                }
            }
            if res.next_cursor.is_none() {
                break;
            }
            cursor = res.next_cursor;
        }
        out.sort_by(|a, b| a.2.cmp(&b.2).then_with(|| a.0.cmp(&b.0)));
        out
    }

    fn full_event_snapshot(&mut self, provider: &str, session_id: &str) -> Vec<FullEventRow> {
        let sql = format!(
            "SELECT e.id, e.dedupe_key, e.text, e.author_kind, e.origin_kind, e.author_basis, \
                    e.quoted_spans, e.t3_quoted_spans, e.vendor_meta, e.occurred_at, \
                    se.ordinal, se.parser_version, se.author_rule_version, se.redactor_version \
             FROM session_events se \
             JOIN sessions s ON s.id = se.session_id \
             JOIN events e ON e.id = se.event_id \
             WHERE s.provider = {} AND s.native_session_id = {} \
             ORDER BY e.dedupe_key ASC, e.id ASC",
            sql_quote(provider),
            sql_quote(session_id),
        );
        self.inspector
            .query_json(&sql)
            .into_iter()
            .map(|row| FullEventRow {
                event_id: row["id"].as_str().unwrap().to_string(),
                dedupe_key: row["dedupe_key"].as_str().unwrap().to_string(),
                text: row["text"].as_str().unwrap().to_string(),
                author_kind: row["author_kind"].as_str().unwrap().to_string(),
                origin_kind: row["origin_kind"].as_str().unwrap().to_string(),
                author_basis: row["author_basis"].as_str().unwrap().to_string(),
                quoted_spans: row["quoted_spans"].as_str().unwrap().to_string(),
                t3_quoted_spans: row["t3_quoted_spans"].as_str().unwrap().to_string(),
                vendor_meta: row["vendor_meta"].as_str().unwrap().to_string(),
                occurred_at: row["occurred_at"].as_i64(),
                ordinal: row["ordinal"].as_i64().unwrap(),
                parser_version: row["parser_version"].as_i64().unwrap(),
                author_rule_version: row["author_rule_version"].as_i64().unwrap(),
                redactor_version: row["redactor_version"].as_i64().unwrap(),
            })
            .collect()
    }

    fn bound_verbatim_memories(
        &mut self,
        project_id: &ProjectId,
        provider: &str,
        session_id: &str,
    ) -> HashMap<String, Vec<BoundMemoryRow>> {
        let sql = format!(
            "SELECT m.id AS memory_id, me.event_id AS event_id, me.source_state AS source_state, \
                    e.author_kind AS author_kind, e.role AS role, \
                    EXISTS( \
                        SELECT 1 FROM session_events se \
                        JOIN sessions s ON s.id = se.session_id \
                        WHERE se.event_id = me.event_id \
                          AND s.provider = {} AND s.native_session_id = {} \
                    ) AS linked_in_session \
             FROM memories m \
             JOIN memory_evidence me ON me.version_id = m.effective_version_id \
             LEFT JOIN events e ON e.id = me.event_id \
             WHERE m.project_id = {} AND m.effective_basis = 'human_verbatim'",
            sql_quote(provider),
            sql_quote(session_id),
            sql_quote(project_id.as_str()),
        );
        let mut by_mem: HashMap<String, Vec<BoundMemoryRow>> = HashMap::new();
        for row in self.inspector.query_json(&sql) {
            let mem_id = row["memory_id"].as_str().unwrap().to_string();
            by_mem
                .entry(mem_id.clone())
                .or_default()
                .push(BoundMemoryRow {
                    memory_id: mem_id,
                    event_id: row["event_id"].as_str().map(str::to_string),
                    source_state: row["source_state"].as_str().unwrap().to_string(),
                    author_kind: row["author_kind"].as_str().map(str::to_string),
                    role: row["role"].as_str().map(str::to_string),
                    linked_in_session: row["linked_in_session"].as_i64().unwrap_or(0) != 0,
                });
        }
        by_mem
    }

    fn bootstrap_verbatim_memory_ids(
        &self,
        project_id: &ProjectId,
        now_ms: i64,
    ) -> HashSet<String> {
        let query = BootstrapQuery {
            project_id: Some(project_id.clone()),
        };
        self.truth
            .query_bootstrap_candidates(&query, now_ms)
            .unwrap()
            .into_iter()
            .filter(|entry| entry.effective_basis == Some(EffectiveBasis::HumanVerbatim))
            .map(|entry| entry.id)
            .collect()
    }
}

#[derive(Clone)]
struct LiveSource {
    locator: String,
    cursor: SourceCursor,
    parser_version: i64,
    events: Vec<NormalizedEvent>,
}

#[derive(Clone)]
struct RawIngestStep {
    locator: String,
    expected_cursor: Option<SourceCursor>,
    next_cursor: SourceCursor,
    parser_version: i64,
    events: Vec<NormalizedEvent>,
    now_ms: i64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum OpKind {
    AddSource,
    RemoveSource,
    FallbackLowerVersion,
    FailedUpgrade,
    RekeySource,
    DetachThread,
    ReattachThread,
    AddT3Record,
}

#[derive(Default)]
struct RandCoverage {
    seeds: usize,
    revoked_by_add_source: usize,
    revoked_by_remove_source: usize,
    revoked_by_fallback_lower: usize,
    revoked_by_failed_upgrade: usize,
    revoked_by_rekey: usize,
    revoked_by_detach: usize,
    restored_by_reattach: usize,
    memory_revocations: usize,
    bipartite_matches_checked: usize,
    bound_injections_checked: usize,
}

impl RandCoverage {
    fn add(&mut self, other: &Self) {
        self.seeds += other.seeds;
        self.revoked_by_add_source += other.revoked_by_add_source;
        self.revoked_by_remove_source += other.revoked_by_remove_source;
        self.revoked_by_fallback_lower += other.revoked_by_fallback_lower;
        self.revoked_by_failed_upgrade += other.revoked_by_failed_upgrade;
        self.revoked_by_rekey += other.revoked_by_rekey;
        self.revoked_by_detach += other.revoked_by_detach;
        self.restored_by_reattach += other.restored_by_reattach;
        self.memory_revocations += other.memory_revocations;
        self.bipartite_matches_checked += other.bipartite_matches_checked;
        self.bound_injections_checked += other.bound_injections_checked;
    }
}

fn solid(text: &str) -> String {
    text.chars().filter(|c| !c.is_whitespace()).collect()
}

fn bipartite_dfs(
    u: usize,
    adj: &[Vec<usize>],
    visited: &mut [bool],
    matched_rec: &mut [Option<usize>],
) -> bool {
    for &v in &adj[u] {
        if visited[v] {
            continue;
        }
        visited[v] = true;
        if matched_rec[v].is_none()
            || bipartite_dfs(matched_rec[v].unwrap(), adj, visited, matched_rec)
        {
            matched_rec[v] = Some(u);
            return true;
        }
    }
    false
}

/// Pairwise bipartite matching check: every stored event whose `author_basis` is `t3_user_web`
/// must match a distinct active `user/(web|mobile)` T3 record under the §3.12 matching rules
/// (matching `client_id` with equal/contained text, or equal/contained text within 120 s).
fn assert_t3_user_web_bipartite_matching(
    seed: usize,
    rows: &[FullEventRow],
    active_records: &[T3Message],
) -> usize {
    const MAX_TIME_DIFF_MS: u64 = 120_000;

    let t3_human: Vec<&FullEventRow> = rows
        .iter()
        .filter(|r| r.author_basis == "t3_user_web")
        .collect();
    if t3_human.is_empty() {
        return 0;
    }
    let rec_human: Vec<(&T3Message, String)> = active_records
        .iter()
        .filter_map(|m| {
            if m.created_by == "user" && matches!(m.creation_source.as_str(), "web" | "mobile") {
                let text = solid(m.text.as_deref()?);
                (!text.is_empty()).then_some((m, text))
            } else {
                None
            }
        })
        .collect();

    let mut adj: Vec<Vec<usize>> = Vec::with_capacity(t3_human.len());
    for row in &t3_human {
        assert_eq!(
            row.author_kind, "human",
            "seed {seed}: t3_user_web row {} is not human",
            row.dedupe_key
        );
        let u_text = solid(&row.text);
        let meta: Value = serde_json::from_str(&row.vendor_meta).unwrap_or(Value::Null);
        let cid = meta["client_id"].as_str().filter(|s| !s.is_empty());

        let mut edges = Vec::new();
        for (vi, (rec, r_text)) in rec_human.iter().enumerate() {
            let direct = cid == Some(rec.message_id.as_str())
                && !u_text.is_empty()
                && (u_text == *r_text || u_text.contains(r_text) || r_text.contains(&u_text));
            let by_text = row
                .occurred_at
                .zip(rec.created_at)
                .is_some_and(|(et, rt)| et.abs_diff(rt) <= MAX_TIME_DIFF_MS)
                && !u_text.is_empty()
                && (u_text == *r_text || u_text.contains(r_text));
            if direct || by_text {
                edges.push(vi);
            }
        }
        assert!(
            !edges.is_empty(),
            "seed {seed}: stored t3_user_web key {} has no matching active user/web T3 record",
            row.dedupe_key
        );
        adj.push(edges);
    }

    let mut matched_rec = vec![None; rec_human.len()];
    for (u, row) in t3_human.iter().enumerate() {
        let mut visited = vec![false; rec_human.len()];
        assert!(
            bipartite_dfs(u, &adj, &mut visited, &mut matched_rec),
            "seed {seed}: no 1-to-1 matching from t3_user_web rows to active user/web records (failed at {})",
            row.dedupe_key
        );
    }
    t3_human.len()
}

#[allow(clippy::too_many_arguments)]
fn make_rand_event(
    rng: &mut Rng,
    session_id: &str,
    dedupe_key: String,
    ordinal: i64,
    parser_version: i64,
    phrase: &str,
    occurred_at: Option<i64>,
    client_id: Option<&str>,
    author_mode: usize,
    truncated: bool,
) -> NormalizedEvent {
    let (author_kind, origin_kind, author_basis) = match author_mode {
        0..=5 => (
            AuthorKind::Unknown,
            OriginKind::Unknown,
            if rng.range(2) == 0 {
                "sdk_unattributed"
            } else {
                "t3_unattributed"
            },
        ),
        6 => (AuthorKind::Human, OriginKind::Direct, "origin_human"),
        _ => (AuthorKind::Harness, OriginKind::Unknown, "is_meta"),
    };
    let mut meta = serde_json::Map::new();
    if let Some(cid) = client_id {
        meta.insert("client_id".into(), cid.into());
    }
    if truncated {
        meta.insert("truncated".into(), true.into());
    }
    let text = if rng.range(4) == 0 {
        format!("Wrapper note. {phrase}")
    } else {
        phrase.to_string()
    };
    NormalizedEvent {
        provider: "codex".into(),
        native_session_id: session_id.into(),
        dedupe_key,
        native_event_id: None,
        ordinal,
        role: TranscriptRole::User,
        author_kind,
        author_basis: author_basis.into(),
        author_rule_version: 1,
        origin_kind,
        text,
        quoted_spans: Vec::new(),
        t3_quoted_spans: Vec::new(),
        actions: Vec::new(),
        vendor_meta: serde_json::Value::Object(meta),
        parser_version,
        occurred_at,
    }
}

fn run_attribution_pass(
    env: &mut MultiSessionEnv,
    provider: &str,
    session_id: &str,
    project_id: &ProjectId,
    sources: &BTreeMap<String, LiveSource>,
    active_records: &[T3Message],
    now_ms: i64,
) -> Vec<EventId> {
    // Concatenate all live sources' raw user events in locator order (BTreeMap guarantees order).
    let mut flat = Vec::new();
    let mut slices: Vec<(String, usize, usize)> = Vec::with_capacity(sources.len());
    for (loc, src) in sources {
        let start = flat.len();
        flat.extend(src.events.iter().cloned());
        slices.push((loc.clone(), start, flat.len()));
    }
    attribute(&mut flat, active_records);

    let mut judged: HashSet<String> = HashSet::new();
    let mut affected: Vec<EventId> = Vec::new();
    for (loc, start, end) in slices {
        let src = &sources[&loc];
        let rep = env.ingest(
            provider,
            session_id,
            project_id,
            &loc,
            Some(src.cursor.clone()),
            src.cursor.clone(),
            src.parser_version,
            flat[start..end].to_vec(),
            now_ms,
        );
        judged.extend(rep.judged_keys);
        affected.extend(rep.affected_event_ids);
    }
    let fin_affected = env.finish_all(provider, session_id, &judged, now_ms + 1);
    affected.extend(fin_affected);
    affected
}

#[allow(clippy::too_many_lines)]
fn run_random_real_store_seed(
    rng: &mut Rng,
    seed: usize,
    gradual: &mut MultiSessionEnv,
    one_shot: &mut MultiSessionEnv,
    cov: &mut RandCoverage,
) {
    let provider = "codex";
    let session_id = format!("rs-{seed}");
    let base_ts = 1_797_987_600_000_i64 + i64::try_from(seed).unwrap() * 10_000_000;
    let g_proj = gradual.create_project(&session_id, base_ts);
    let o_proj = one_shot.create_project(&session_id, base_ts);

    let phrases: [String; 3] = [
        format!("Always enforce rule alpha for seed {seed}."),
        format!("Always enforce rule beta for seed {seed}."),
        format!("Always enforce rule gamma for seed {seed}."),
    ];

    // 2 T3 threads that can independently detach and reattach.
    let mut threads: Vec<(bool, Vec<T3Message>)> = vec![
        (
            true,
            vec![
                t3_msg(&format!("m-{seed}-0"), "user", "web", &phrases[0], base_ts),
                t3_msg(
                    &format!("m-{seed}-1"),
                    "user",
                    "web",
                    &phrases[1],
                    base_ts + 10_000,
                ),
            ],
        ),
        (
            true,
            vec![t3_msg(
                &format!("m-{seed}-2"),
                "agent",
                "server",
                &phrases[2],
                base_ts + 20_000,
            )],
        ),
    ];

    let mut sources: BTreeMap<String, LiveSource> = BTreeMap::new();
    let mut raw_log: Vec<RawIngestStep> = Vec::new();
    let mut seen_keys: BTreeSet<String> = BTreeSet::new();
    let mut remembered: HashMap<String, VersionId> = HashMap::new();
    let mut next_src_id = 0usize;
    let mut next_key_id = 0usize;
    let mut next_ord = 1_i64;
    let mut now_ms = base_ts + 1_000;

    // Seed an initial v2 source with 2 pending events that match thread 0 so revocations are rich.
    let init_loc = format!("/s-{seed}-{next_src_id}");
    next_src_id += 1;
    let init_events = vec![
        make_rand_event(
            rng,
            &session_id,
            format!("k-{seed}-{next_key_id}"),
            next_ord,
            2,
            &phrases[0],
            Some(base_ts),
            Some(&format!("m-{seed}-0")),
            0,
            false,
        ),
        make_rand_event(
            rng,
            &session_id,
            format!("k-{seed}-{}", next_key_id + 1),
            next_ord + 1,
            2,
            &phrases[1],
            Some(base_ts + 10_000),
            None,
            0,
            false,
        ),
    ];
    next_key_id += 2;
    next_ord += 2;
    let init_cur = cursor(10);
    gradual.ingest(
        provider,
        &session_id,
        &g_proj,
        &init_loc,
        None,
        init_cur.clone(),
        2,
        init_events.clone(),
        now_ms,
    );
    for ev in &init_events {
        seen_keys.insert(ev.dedupe_key.clone());
    }
    raw_log.push(RawIngestStep {
        locator: init_loc.clone(),
        expected_cursor: None,
        next_cursor: init_cur.clone(),
        parser_version: 2,
        events: init_events.clone(),
        now_ms,
    });
    sources.insert(
        init_loc.clone(),
        LiveSource {
            locator: init_loc,
            cursor: init_cur,
            parser_version: 2,
            events: init_events,
        },
    );

    let active_records = |threads: &[(bool, Vec<T3Message>)]| -> Vec<T3Message> {
        threads
            .iter()
            .filter(|(attached, _)| *attached)
            .flat_map(|(_, msgs)| msgs.iter().cloned())
            .collect()
    };

    // Initial attribution pass and memory creation.
    let active0 = active_records(&threads);
    let _ = run_attribution_pass(
        gradual,
        provider,
        &session_id,
        &g_proj,
        &sources,
        &active0,
        now_ms + 5,
    );
    for (pi, phrase) in phrases[..2].iter().enumerate() {
        let vid = gradual.remember_rule(
            provider,
            &session_id,
            &g_proj,
            &format!("t-{seed}-{pi}"),
            phrase,
            now_ms + 10 + i64::try_from(pi).unwrap(),
        );
        let _ = verify_all_changes(&mut gradual.truth, now_ms + 20);
        remembered.insert(phrase.clone(), vid);
    }

    let mut prev_human_count = gradual
        .full_event_snapshot(provider, &session_id)
        .iter()
        .filter(|r| r.author_kind == "human")
        .count();
    let mut prev_boot = gradual.bootstrap_verbatim_memory_ids(&g_proj, now_ms + 26);

    let steps = 6 + rng.range(5);
    for _ in 0..steps {
        now_ms += 100;
        let op = match rng.range(10) {
            0 | 1 => OpKind::AddSource,
            2 => OpKind::RemoveSource,
            3 => OpKind::FallbackLowerVersion,
            4 => OpKind::FailedUpgrade,
            5 => OpKind::RekeySource,
            6 | 7 => OpKind::DetachThread,
            8 => OpKind::ReattachThread,
            _ => OpKind::AddT3Record,
        };

        let mut new_raw: Option<RawIngestStep> = None;
        let mut effective_op = op;

        match op {
            OpKind::AddSource => {
                let loc = format!("/s-{seed}-{next_src_id}");
                next_src_id += 1;
                let pv = if rng.range(2) == 0 { 1 } else { 2 };
                let existing_keys: Vec<String> = seen_keys.iter().cloned().collect();
                let count = 1 + rng.range(2);
                let mut evs = Vec::with_capacity(count);
                for _ in 0..count {
                    let key = if !existing_keys.is_empty() && rng.range(2) == 0 {
                        existing_keys[rng.range(existing_keys.len())].clone()
                    } else {
                        let k = format!("k-{seed}-{next_key_id}");
                        next_key_id += 1;
                        k
                    };
                    let pi = rng.range(phrases.len());
                    let ts_opt = (rng.range(8) != 0)
                        .then(|| base_ts + i64::try_from(rng.range(3) * 10_000).unwrap());
                    let cid_str = format!("m-{seed}-{}", rng.range(3));
                    let cid = (rng.range(3) == 0).then_some(cid_str.as_str());
                    let author_mode = rng.range(8);
                    let trunc = rng.range(5) == 0;
                    evs.push(make_rand_event(
                        rng,
                        &session_id,
                        key,
                        next_ord,
                        pv,
                        &phrases[pi],
                        ts_opt,
                        cid,
                        author_mode,
                        trunc,
                    ));
                    next_ord += 1;
                }
                let cur = cursor(10);
                sources.insert(
                    loc.clone(),
                    LiveSource {
                        locator: loc.clone(),
                        cursor: cur.clone(),
                        parser_version: pv,
                        events: evs.clone(),
                    },
                );
                new_raw = Some(RawIngestStep {
                    locator: loc,
                    expected_cursor: None,
                    next_cursor: cur,
                    parser_version: pv,
                    events: evs,
                    now_ms,
                });
            }
            OpKind::RemoveSource => {
                let keys: Vec<String> = sources.keys().cloned().collect();
                if !keys.is_empty() {
                    let pick = &keys[rng.range(keys.len())];
                    sources.remove(pick);
                }
            }
            OpKind::FallbackLowerVersion => {
                // Remove a v2 source and add a v1 truncated source for its keys.
                let v2_locs: Vec<String> = sources
                    .values()
                    .filter(|s| s.parser_version >= 2)
                    .map(|s| s.locator.clone())
                    .collect();
                if let Some(old_loc) = v2_locs.get(rng.range(v2_locs.len())) {
                    let old = sources.remove(old_loc).unwrap();
                    let loc = format!("/s-{seed}-{next_src_id}");
                    next_src_id += 1;
                    let mut evs = old.events;
                    for ev in &mut evs {
                        ev.parser_version = 1;
                        if let Some(obj) = ev.vendor_meta.as_object_mut() {
                            obj.insert("truncated".into(), true.into());
                            obj.remove("client_id");
                        }
                    }
                    let cur = cursor(10);
                    sources.insert(
                        loc.clone(),
                        LiveSource {
                            locator: loc.clone(),
                            cursor: cur.clone(),
                            parser_version: 1,
                            events: evs.clone(),
                        },
                    );
                    new_raw = Some(RawIngestStep {
                        locator: loc,
                        expected_cursor: None,
                        next_cursor: cur,
                        parser_version: 1,
                        events: evs,
                        now_ms,
                    });
                } else {
                    effective_op = OpKind::RemoveSource;
                }
            }
            OpKind::FailedUpgrade => {
                // Add a higher-version reading (pv + 1) of an existing key that fails ingest
                // (either NUL byte -> redaction_failed or out-of-bounds span -> invalid_span).
                let all_live_events: Vec<NormalizedEvent> = sources
                    .values()
                    .flat_map(|s| s.events.iter().cloned())
                    .collect();
                if !all_live_events.is_empty() {
                    let mut bad = all_live_events[rng.range(all_live_events.len())].clone();
                    let next_pv = bad.parser_version + 1;
                    bad.parser_version = next_pv;
                    bad.ordinal = next_ord;
                    next_ord += 1;
                    bad.author_kind = AuthorKind::Unknown;
                    bad.origin_kind = OriginKind::Unknown;
                    bad.author_basis = "t3_unattributed".into();
                    if let Some(obj) = bad.vendor_meta.as_object_mut() {
                        obj.remove("client_id");
                    }
                    if rng.range(2) == 0 {
                        bad.text.push('\0');
                    } else {
                        bad.quoted_spans = vec![QuotedSpan::new(0, bad.text.chars().count() + 10)];
                    }
                    let loc = format!("/s-{seed}-{next_src_id}");
                    next_src_id += 1;
                    let cur = cursor(10);
                    let evs = vec![bad];
                    sources.insert(
                        loc.clone(),
                        LiveSource {
                            locator: loc.clone(),
                            cursor: cur.clone(),
                            parser_version: next_pv,
                            events: evs.clone(),
                        },
                    );
                    new_raw = Some(RawIngestStep {
                        locator: loc,
                        expected_cursor: None,
                        next_cursor: cur,
                        parser_version: next_pv,
                        events: evs,
                        now_ms,
                    });
                }
            }
            OpKind::RekeySource => {
                let locs: Vec<String> = sources.keys().cloned().collect();
                if !locs.is_empty() {
                    let loc = locs[rng.range(locs.len())].clone();
                    let src = sources.get_mut(&loc).unwrap();
                    let old_cur = src.cursor.clone();
                    let new_cur = cursor(old_cur.byte_offset + 10);
                    let mut new_evs = src.events.clone();
                    for ev in &mut new_evs {
                        ev.dedupe_key = format!("k-{seed}-{next_key_id}");
                        next_key_id += 1;
                        if rng.range(3) == 0 {
                            ev.text = format!("Unrelated text {next_key_id}");
                        }
                    }
                    src.cursor = new_cur.clone();
                    src.events.clone_from(&new_evs);
                    let pv = src.parser_version;
                    new_raw = Some(RawIngestStep {
                        locator: loc,
                        expected_cursor: Some(old_cur),
                        next_cursor: new_cur,
                        parser_version: pv,
                        events: new_evs,
                        now_ms,
                    });
                }
            }
            OpKind::DetachThread => {
                let t = rng.range(threads.len());
                threads[t].0 = false;
            }
            OpKind::ReattachThread => {
                let t = rng.range(threads.len());
                threads[t].0 = true;
            }
            OpKind::AddT3Record => {
                let t = rng.range(threads.len());
                let pi = rng.range(phrases.len());
                let (by, src) = if rng.range(2) == 0 {
                    ("user", "web")
                } else {
                    ("agent", "server")
                };
                let id = format!("m-{seed}-extra-{}", threads[t].1.len());
                threads[t].1.push(t3_msg(
                    &id,
                    by,
                    src,
                    &phrases[pi],
                    base_ts + i64::try_from(rng.range(3) * 10_000).unwrap(),
                ));
            }
        }

        if let Some(step) = new_raw {
            gradual.ingest(
                provider,
                &session_id,
                &g_proj,
                &step.locator,
                step.expected_cursor.clone(),
                step.next_cursor.clone(),
                step.parser_version,
                step.events.clone(),
                step.now_ms,
            );
            for ev in &step.events {
                seen_keys.insert(ev.dedupe_key.clone());
            }
            raw_log.push(step);
        }

        let active = active_records(&threads);
        let _ = run_attribution_pass(
            gradual,
            provider,
            &session_id,
            &g_proj,
            &sources,
            &active,
            now_ms + 5,
        );
        let _ = verify_all_changes(&mut gradual.truth, now_ms + 10);

        let full_rows = gradual.full_event_snapshot(provider, &session_id);
        let human_count = full_rows
            .iter()
            .filter(|r| r.author_kind == "human")
            .count();
        let boot = gradual.bootstrap_verbatim_memory_ids(&g_proj, now_ms + 16);

        // Safety invariant 1: every stored `t3_user_web` message pairs 1-to-1 with a distinct
        // active `user/(web|mobile)` T3 record.
        cov.bipartite_matches_checked +=
            assert_t3_user_web_bipartite_matching(seed, &full_rows, &active);

        // Safety invariant 2: every injected `human_verbatim` memory is backed by its specifically
        // bound evidence event, which is still linked to this session and authored by a human.
        if !boot.is_empty() {
            let bound = gradual.bound_verbatim_memories(&g_proj, provider, &session_id);
            let live_human_ids: HashSet<&str> = full_rows
                .iter()
                .filter(|r| r.author_kind == "human")
                .map(|r| r.event_id.as_str())
                .collect();
            for mem_id in &boot {
                let ev_rows = bound.get(mem_id).unwrap_or_else(|| {
                    panic!("seed {seed}: injected memory {mem_id} has no evidence row")
                });
                assert!(
                    !ev_rows.is_empty()
                        && ev_rows.iter().all(|b| {
                            b.source_state == "matched"
                                && b.linked_in_session
                                && b.role.as_deref() == Some("user")
                                && b.author_kind.as_deref() == Some("human")
                                && b.event_id
                                    .as_deref()
                                    .is_some_and(|id| live_human_ids.contains(id))
                        }),
                    "seed {seed}: injected memory {mem_id} bound event is not a live human message: {ev_rows:?}"
                );
                cov.bound_injections_checked += 1;
            }
        }

        if boot.len() < prev_boot.len() {
            cov.memory_revocations += prev_boot.len() - boot.len();
        }
        if human_count < prev_human_count {
            match effective_op {
                OpKind::AddSource => cov.revoked_by_add_source += 1,
                OpKind::RemoveSource => cov.revoked_by_remove_source += 1,
                OpKind::FallbackLowerVersion => cov.revoked_by_fallback_lower += 1,
                OpKind::FailedUpgrade => cov.revoked_by_failed_upgrade += 1,
                OpKind::RekeySource => cov.revoked_by_rekey += 1,
                OpKind::DetachThread => cov.revoked_by_detach += 1,
                OpKind::ReattachThread | OpKind::AddT3Record => {}
            }
        } else if human_count > prev_human_count && effective_op == OpKind::ReattachThread {
            cov.restored_by_reattach += 1;
        }
        prev_human_count = human_count;
        prev_boot = boot;
    }

    // One-shot: replay exact same raw ingests, then attribute + finish once at the very end.
    for step in &raw_log {
        one_shot.ingest(
            provider,
            &session_id,
            &o_proj,
            &step.locator,
            step.expected_cursor.clone(),
            step.next_cursor.clone(),
            step.parser_version,
            step.events.clone(),
            step.now_ms,
        );
    }
    let final_active = active_records(&threads);
    let _ = run_attribution_pass(
        one_shot,
        provider,
        &session_id,
        &o_proj,
        &sources,
        &final_active,
        now_ms + 50,
    );

    let gradual_full = gradual.full_event_snapshot(provider, &session_id);
    let one_shot_full = one_shot.full_event_snapshot(provider, &session_id);
    assert_eq!(
        gradual_full, one_shot_full,
        "seed {seed}: full stored event snapshot diverged between gradual and one-shot"
    );
    let gradual_rows = gradual.snapshot(&g_proj, now_ms + 60);
    let one_shot_rows = one_shot.snapshot(&o_proj, now_ms + 60);
    assert_eq!(
        gradual_rows, one_shot_rows,
        "seed {seed}: recall snapshot diverged between gradual and one-shot"
    );

    // Repeating attribution + finish when nothing changed must be zero-write.
    let repeat_affected = run_attribution_pass(
        gradual,
        provider,
        &session_id,
        &g_proj,
        &sources,
        &final_active,
        now_ms + 70,
    );
    assert!(
        repeat_affected.is_empty(),
        "seed {seed}: repeat pass wrote unexpected events: {repeat_affected:?}"
    );
    cov.seeds += 1;
}

#[test]
fn randomized_real_store_attribution_and_finish_matches_one_shot() {
    // Share each SQLite store across 16 distinct projects/sessions so we also exercise
    // multi-session isolation while running 320 full seeds quickly. The groups are independent
    // and spend their time waiting for commits to reach the disk, so they run side by side.
    let group_coverage: Vec<RandCoverage> = std::thread::scope(|scope| {
        let workers: Vec<_> = (0..20usize)
            .map(|group| {
                scope.spawn(move || {
                    let mut rng =
                        Rng(0x5117_BED0_F1A7_2026 ^ (group as u64).wrapping_mul(0x1_0001));
                    let mut cov = RandCoverage::default();
                    let mut gradual = MultiSessionEnv::new();
                    let mut one_shot = MultiSessionEnv::new();
                    for offset in 0..16 {
                        let seed = group * 16 + offset;
                        run_random_real_store_seed(
                            &mut rng,
                            seed,
                            &mut gradual,
                            &mut one_shot,
                            &mut cov,
                        );
                    }
                    cov
                })
            })
            .collect();
        workers
            .into_iter()
            .map(|worker| match worker.join() {
                Ok(cov) => cov,
                Err(panic) => std::panic::resume_unwind(panic),
            })
            .collect()
    });
    let mut cov = RandCoverage::default();
    for group in &group_coverage {
        cov.add(group);
    }

    assert_eq!(cov.seeds, 320);
    assert!(
        cov.revoked_by_add_source >= 5
            && cov.revoked_by_remove_source >= 10
            && cov.revoked_by_fallback_lower >= 10
            && cov.revoked_by_failed_upgrade >= 10
            && cov.revoked_by_rekey >= 10
            && cov.revoked_by_detach >= 10
            && cov.restored_by_reattach >= 5
            && cov.memory_revocations >= 20
            && cov.bipartite_matches_checked >= 500
            && cov.bound_injections_checked >= 500,
        "insufficient revocation coverage: add={} remove={} fallback={} failed_upgrade={} rekey={} detach={} reattach={} mem_revoked={} bipartite={} bound_inj={}",
        cov.revoked_by_add_source,
        cov.revoked_by_remove_source,
        cov.revoked_by_fallback_lower,
        cov.revoked_by_failed_upgrade,
        cov.revoked_by_rekey,
        cov.revoked_by_detach,
        cov.restored_by_reattach,
        cov.memory_revocations,
        cov.bipartite_matches_checked,
        cov.bound_injections_checked,
    );
}
