//! Comprehensive §3.8 & §4 M2a L1 ingestion tests:
//! cursor conflicts, invalid batches, exact replay idempotency, fork sharing,
//! version upgrades/downgrades, late author updates, per-record fault isolation,
//! secret-free storage byte scan, and mid-transaction crash-injection recovery.

use std::fs;
use std::path::Path;

use rusqlite::params;
use serde_json::json;
use siltbed_core::ids::ProjectId;
use siltbed_core::ingest::{
    INGEST_ISSUE_TTL_MS, IngestIssue, MAX_INGEST_BATCH_EVENTS, NormalizedEvent, SourceCursor,
    ToolAction, derive_session_id,
};
use siltbed_core::model::{AuthorKind, OriginKind, QuotedSpan, TranscriptRole};
use siltbed_core::redact::{REDACTOR_VERSION, RedactorConfig};

use super::{dump_rows, insert_project, total_changes};
use crate::ingest::CrashAfterStep;
use crate::{
    IngestBatch, IngestOutcome, InvalidBatchReason, PurgeOutcome, PurgeTarget, SessionInput,
    TruthStore,
};

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct FullStoreSnapshot {
    pub sources: Vec<String>,
    pub sessions: Vec<String>,
    pub events: Vec<String>,
    pub session_events: Vec<String>,
    pub tombstones: Vec<String>,
    pub ingest_issues: Vec<String>,
    pub projects: Vec<String>,
    pub project_aliases: Vec<String>,
    pub memories: Vec<String>,
    pub memory_versions: Vec<String>,
    pub memory_reviews: Vec<String>,
    pub memory_evidence: Vec<String>,
    pub change_log: Vec<String>,
    pub meta: Vec<String>,
}

pub(crate) fn full_snapshot(store: &TruthStore) -> FullStoreSnapshot {
    let c = store.connection();
    FullStoreSnapshot {
        sources: dump_rows(
            c,
            "SELECT id, provider, locator, fingerprint, cursor, parser_version, author_rule_version,
                    file_len, file_mtime_ns, last_ok_at, last_error
             FROM sources ORDER BY id",
        ),
        sessions: dump_rows(
            c,
            "SELECT id, provider, native_session_id, project_id, parent_session_id,
                    title, cwd, vendor_meta, started_at, last_event_at, text_purged_at,
                    attribution_due, hex(attribution_stamp)
             FROM sessions ORDER BY id",
        ),
        events: dump_rows(
            c,
            "SELECT id, provider, dedupe_key, native_event_id, role, author_kind,
                    author_basis, origin_kind, text, quoted_spans, t3_quoted_spans,
                    actions, vendor_meta, hex(content_hash), occurred_at, recorded_at
             FROM events ORDER BY id",
        ),
        session_events: dump_rows(
            c,
            "SELECT session_id, event_id, ordinal, inherited, source_id,
                    parser_version, author_rule_version, redactor_version
             FROM session_events ORDER BY session_id, event_id",
        ),
        tombstones: dump_rows(
            c,
            "SELECT target, provider, hex(key_hmac), key_kind, created_at
             FROM tombstones ORDER BY target, provider, hex(key_hmac)",
        ),
        ingest_issues: dump_rows(
            c,
            "SELECT source_id, native_session_id, position, reason, line_type, shape,
                    byte_len, parser_version, created_at, expires_at
             FROM ingest_issues ORDER BY source_id, position, reason",
        ),
        projects: dump_rows(
            c,
            "SELECT id, name, kind, no_egress, allow_l1_sync, merged_into, created_at
             FROM projects ORDER BY id",
        ),
        project_aliases: dump_rows(
            c,
            "SELECT kind, value, project_id FROM project_aliases ORDER BY kind, value",
        ),
        memories: dump_rows(
            c,
            "SELECT id, scope, project_id, lifecycle, topic_key, head_version_id, head_state,
                    effective_version_id, effective_basis, superseded_by, pinned_at, archived_at, created_at
             FROM memories ORDER BY id",
        ),
        memory_versions: dump_rows(
            c,
            "SELECT id, memory_id, title, body, expires_at, recorded_at, hex(content_hash), hex(dedupe_hash)
             FROM memory_versions ORDER BY id",
        ),
        memory_reviews: dump_rows(
            c,
            "SELECT seq, memory_id, version_id, action, actor, reason, recorded_at
             FROM memory_reviews ORDER BY seq",
        ),
        memory_evidence: dump_rows(
            c,
            "SELECT version_id, ord, quote, event_id, source_state, hex(evidence_stamp),
                    span_start, span_end, denial_reasons, gate_version, stale_reviewed_at, checked_at
             FROM memory_evidence ORDER BY version_id, ord",
        ),
        change_log: dump_rows(
            c,
            "SELECT seq, entity, entity_id, op FROM change_log ORDER BY seq",
        ),
        meta: dump_rows(c, "SELECT key, hex(value) FROM meta ORDER BY key"),
    }
}

pub(crate) fn make_session(nsid: &str) -> SessionInput {
    SessionInput {
        native_session_id: nsid.to_string(),
        project_id: None,
        parent_native_session_id: None,
        parent_from_t3: false,
        title: Some(format!("Session {nsid}")),
        cwd: None,
        vendor_meta: Some(json!({"entrypoint": "cli"})),
        started_at: Some(1_000),
        last_event_at: Some(2_000),
    }
}

pub(crate) fn make_event(
    provider: &str,
    nsid: &str,
    dedupe_key: &str,
    ordinal: i64,
    text: &str,
) -> NormalizedEvent {
    NormalizedEvent {
        provider: provider.to_string(),
        native_session_id: nsid.to_string(),
        dedupe_key: dedupe_key.to_string(),
        native_event_id: Some(dedupe_key.to_string()),
        ordinal,
        role: TranscriptRole::User,
        author_kind: AuthorKind::Human,
        author_basis: "origin_human".to_string(),
        author_rule_version: 1,
        origin_kind: OriginKind::Direct,
        text: text.to_string(),
        quoted_spans: Vec::new(),
        t3_quoted_spans: Vec::new(),
        actions: Vec::new(),
        vendor_meta: json!({"origin": "human"}),
        parser_version: 1,
        occurred_at: Some(1_500),
    }
}

/// Ingest each session of `batch` from a source of its own, as transcripts are.
pub(crate) fn ingest_by_session(store: &mut TruthStore, batch: &IngestBatch, now_ms: i64) {
    for session in &batch.sessions {
        let id = &session.native_session_id;
        let part = IngestBatch {
            locator: format!("{}#{id}", batch.locator),
            sessions: vec![session.clone()],
            events: batch
                .events
                .iter()
                .filter(|event| event.native_session_id == *id)
                .cloned()
                .collect(),
            issues: batch
                .issues
                .iter()
                .filter(|issue| issue.native_session_id == *id)
                .cloned()
                .collect(),
            ..batch.clone()
        };
        let outcome = store.ingest_batch(&part, now_ms).unwrap();
        assert!(matches!(outcome, IngestOutcome::Applied(_)), "{outcome:?}");
    }
}

pub(crate) fn make_cursor(offset: u64) -> SourceCursor {
    SourceCursor {
        byte_offset: offset,
        item: offset % 7,
    }
}

pub(crate) fn scan_dir_for_needle(dir: &Path, needle: &[u8]) -> Vec<String> {
    let mut hits = Vec::new();
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_file() {
            let bytes = fs::read(&path).unwrap();
            if bytes.windows(needle.len()).any(|w| w == needle) {
                hits.push(path.file_name().unwrap().to_string_lossy().into_owned());
            }
        }
    }
    hits
}

pub(crate) fn unwrap_resolved(outcome: crate::EnsureProjectOutcome) -> crate::EnsureProjectReport {
    match outcome {
        crate::EnsureProjectOutcome::Resolved(r) => r,
        crate::EnsureProjectOutcome::InvalidIdentity => panic!("expected Resolved project"),
    }
}

#[test]
fn m2a_ingest_cursor_conflict_is_zero_writes() {
    let mut store = TruthStore::open_in_memory().unwrap();
    insert_project(&store, "p1");

    let before0 = (full_snapshot(&store), total_changes(&store));
    let mut batch = IngestBatch {
        provider: "claude_code".into(),
        locator: "/logs/s1.jsonl".into(),
        expected_cursor: Some(make_cursor(10)),
        next_cursor: make_cursor(20),
        fingerprint: Some("0123456789abcdef".into()),
        parser_version: 1,
        author_rule_version: 1,
        file: None,
        reread: false,
        sessions: vec![make_session("s1")],
        events: vec![make_event("claude_code", "s1", "ev-1", 0, "hello")],
        issues: Vec::new(),
    };
    assert_eq!(
        store.ingest_batch(&batch, 5_000).unwrap(),
        IngestOutcome::CursorConflict {
            current_cursor: None
        }
    );
    assert_eq!((full_snapshot(&store), total_changes(&store)), before0);

    batch.expected_cursor = None;
    let first = store.ingest_batch(&batch, 5_000).unwrap();
    assert!(matches!(first, IngestOutcome::Applied(r) if r.events_inserted == 1));

    let before1 = (full_snapshot(&store), total_changes(&store));
    assert_eq!(
        store.ingest_batch(&batch, 5_100).unwrap(),
        IngestOutcome::CursorConflict {
            current_cursor: Some(make_cursor(20))
        }
    );
    assert_eq!((full_snapshot(&store), total_changes(&store)), before1);

    batch.expected_cursor = Some(make_cursor(999));
    batch.next_cursor = make_cursor(1_000);
    assert_eq!(
        store.ingest_batch(&batch, 5_200).unwrap(),
        IngestOutcome::CursorConflict {
            current_cursor: Some(make_cursor(20))
        }
    );
    assert_eq!((full_snapshot(&store), total_changes(&store)), before1);
}

#[test]
fn m2a_ingest_invalid_batch_is_zero_writes() {
    let mut store = TruthStore::open_in_memory().unwrap();
    insert_project(&store, "p1");

    let batch = IngestBatch {
        provider: "claude_code".into(),
        locator: "/logs/s1.jsonl".into(),
        expected_cursor: None,
        next_cursor: make_cursor(20),
        fingerprint: Some("0123456789abcdef".into()),
        parser_version: 1,
        author_rule_version: 1,
        file: None,
        reread: false,
        sessions: vec![make_session("s1")],
        events: vec![make_event("claude_code", "s1", "ev-1", 0, "hello")],
        issues: Vec::new(),
    };
    assert!(matches!(
        store.ingest_batch(&batch, 5_000).unwrap(),
        IngestOutcome::Applied(_)
    ));

    let before1 = (full_snapshot(&store), total_changes(&store));
    let too_many_events: Vec<NormalizedEvent> = (0..=MAX_INGEST_BATCH_EVENTS)
        .map(|i| {
            make_event(
                "claude_code",
                "s1",
                &format!("k-{i}"),
                i64::try_from(i).unwrap(),
                "x",
            )
        })
        .collect();
    let invalid_cases = vec![
        (
            IngestBatch {
                expected_cursor: Some(make_cursor(20)),
                events: too_many_events,
                ..batch.clone()
            },
            InvalidBatchReason::TooManyEvents {
                actual: MAX_INGEST_BATCH_EVENTS + 1,
                limit: MAX_INGEST_BATCH_EVENTS,
            },
        ),
        (
            IngestBatch {
                provider: "Bad-Provider".into(),
                expected_cursor: Some(make_cursor(20)),
                events: Vec::new(),
                ..batch.clone()
            },
            InvalidBatchReason::InvalidProvider,
        ),
        (
            IngestBatch {
                expected_cursor: Some(make_cursor(20)),
                events: vec![make_event("codex", "s1", "ev-x", 0, "wrong provider")],
                ..batch.clone()
            },
            InvalidBatchReason::ProviderMismatch,
        ),
        (
            IngestBatch {
                expected_cursor: Some(make_cursor(20)),
                events: vec![make_event("claude_code", "undeclared", "ev-u", 0, "hi")],
                ..batch.clone()
            },
            InvalidBatchReason::UndeclaredSession,
        ),
        (
            IngestBatch {
                expected_cursor: Some(make_cursor(20)),
                sessions: vec![make_session("s1"), make_session("s2")],
                events: Vec::new(),
                ..batch.clone()
            },
            InvalidBatchReason::SeveralSessions,
        ),
        (
            IngestBatch {
                expected_cursor: Some(make_cursor(20)),
                sessions: vec![SessionInput {
                    project_id: Some(ProjectId::from_raw("nonexistent-proj")),
                    ..make_session("s1")
                }],
                events: Vec::new(),
                ..batch
            },
            InvalidBatchReason::ProjectNotFound,
        ),
    ];

    for (bad_batch, expected_reason) in invalid_cases {
        assert_eq!(
            store.ingest_batch(&bad_batch, 5_300).unwrap(),
            IngestOutcome::InvalidBatch(expected_reason)
        );
        assert_eq!((full_snapshot(&store), total_changes(&store)), before1);
    }
}

#[test]
fn m2a_ingest_exact_replay_is_zero_writes_and_cursor_advance_replay_emits_no_change_log() {
    let mut store = TruthStore::open_in_memory().unwrap();
    let batch1 = IngestBatch {
        provider: "claude_code".into(),
        locator: "/logs/replay.jsonl".into(),
        expected_cursor: None,
        next_cursor: make_cursor(100),
        fingerprint: Some("0123456789abcdef".into()),
        parser_version: 1,
        author_rule_version: 1,
        file: None,
        reread: false,
        sessions: vec![make_session("s1")],
        events: vec![make_event(
            "claude_code",
            "s1",
            "dk-1",
            0,
            "Remember always run tests.",
        )],
        issues: vec![IngestIssue {
            native_session_id: "s1".into(),
            position: "line:12".into(),
            reason: "unknown_type".into(),
            line_type: Some("mystery".into()),
            shape: Some("{}".into()),
            byte_len: 12,
        }],
    };
    let r1 = match store.ingest_batch(&batch1, 10_000).unwrap() {
        IngestOutcome::Applied(r) => r,
        other => panic!("unexpected {other:?}"),
    };
    assert_eq!(r1.events_inserted, 1);
    assert_eq!(r1.issues_recorded, 1);
    assert!(r1.commit_seq.is_some());

    // 1. In-place replay (same cursor): strictly zero SQLite writes across ALL tables!
    let snap_after_1 = full_snapshot(&store);
    let changes_after_1 = total_changes(&store);
    let replay_same_cursor = IngestBatch {
        expected_cursor: Some(make_cursor(100)),
        ..batch1.clone()
    };
    let r2 = match store.ingest_batch(&replay_same_cursor, 10_500).unwrap() {
        IngestOutcome::Applied(r) => r,
        other => panic!("unexpected {other:?}"),
    };
    assert_eq!(r2.events_inserted, 0);
    assert_eq!(r2.events_updated, 0);
    assert_eq!(r2.events_unchanged, 1);
    assert_eq!(r2.links_upserted, 0);
    assert_eq!(r2.issues_recorded, 0);
    assert_eq!(r2.commit_seq, None);
    assert_eq!(r2.affected_event_ids, Vec::new());
    assert_eq!(full_snapshot(&store), snap_after_1);
    assert_eq!(total_changes(&store), changes_after_1);

    // 2. Replay with advanced cursor: ONLY `sources` updates; every other table & change_log unchanged!
    let replay_adv_cursor = IngestBatch {
        expected_cursor: Some(make_cursor(100)),
        next_cursor: make_cursor(120),
        ..batch1
    };
    let r3 = match store.ingest_batch(&replay_adv_cursor, 11_000).unwrap() {
        IngestOutcome::Applied(r) => r,
        other => panic!("unexpected {other:?}"),
    };
    assert_eq!(r3.commit_seq, None);
    assert_eq!(r3.affected_event_ids, Vec::new());
    let snap_after_3 = full_snapshot(&store);
    assert_eq!(snap_after_3.sessions, snap_after_1.sessions);
    assert_eq!(snap_after_3.events, snap_after_1.events);
    assert_eq!(snap_after_3.session_events, snap_after_1.session_events);
    assert_eq!(snap_after_3.ingest_issues, snap_after_1.ingest_issues);
    assert_eq!(snap_after_3.change_log, snap_after_1.change_log);
    assert_eq!(total_changes(&store), changes_after_1 + 1);
}

#[test]
#[allow(clippy::too_many_lines)]
fn m2a_ingest_fork_shares_single_event_row_with_multiple_session_links() {
    let mut store = TruthStore::open_in_memory().unwrap();
    let shared_dk = "shared-uuid-1";
    let b1 = IngestBatch {
        provider: "claude_code".into(),
        locator: "/logs/parent.jsonl".into(),
        expected_cursor: None,
        next_cursor: make_cursor(10),
        fingerprint: None,
        parser_version: 1,
        author_rule_version: 1,
        file: None,
        reread: false,
        sessions: vec![make_session("parent-sess")],
        events: vec![make_event(
            "claude_code",
            "parent-sess",
            shared_dk,
            0,
            "shared prompt",
        )],
        issues: Vec::new(),
    };
    let r1 = match store.ingest_batch(&b1, 1_000).unwrap() {
        IngestOutcome::Applied(r) => r,
        other => panic!("{other:?}"),
    };
    let expected_eid = super::event_id(&store, shared_dk);
    assert_eq!(r1.affected_event_ids, vec![expected_eid.clone()]);

    // Forked session references the same event; store automatically marks `inherited = 1`
    // because the parent session already links to the same `(provider, dedupe_key)`.
    let mut forked_sess = make_session("fork-sess");
    forked_sess.parent_native_session_id = Some("parent-sess".into());
    let forked_ev = make_event("claude_code", "fork-sess", shared_dk, 5, "shared prompt");

    let b2 = IngestBatch {
        provider: "claude_code".into(),
        locator: "/logs/fork.jsonl".into(),
        expected_cursor: None,
        next_cursor: make_cursor(10),
        fingerprint: None,
        parser_version: 1,
        author_rule_version: 1,
        file: None,
        reread: false,
        sessions: vec![forked_sess],
        events: vec![forked_ev],
        issues: Vec::new(),
    };
    let r2 = match store.ingest_batch(&b2, 2_000).unwrap() {
        IngestOutcome::Applied(r) => r,
        other => panic!("{other:?}"),
    };
    assert_eq!(r2.events_inserted, 0);
    assert_eq!(r2.events_unchanged, 1);
    assert_eq!(r2.links_upserted, 1);
    // New link changes event's project/session visibility -> must log change_log!
    assert_eq!(r2.affected_event_ids, vec![expected_eid.clone()]);
    assert!(r2.commit_seq.is_some());

    let ev_count: i64 = store
        .connection()
        .query_row("SELECT count(*) FROM events", [], |r| r.get(0))
        .unwrap();
    let link_count: i64 = store
        .connection()
        .query_row(
            "SELECT count(*) FROM session_events WHERE event_id = ?1",
            [expected_eid.as_str()],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(ev_count, 1);
    assert_eq!(link_count, 2);

    // Where the message is only changes with the parser, so that repeating a batch changes nothing.
    let mut upd_ev = make_event("claude_code", "fork-sess", shared_dk, 7, "shared prompt");
    let same_parser = IngestBatch {
        expected_cursor: Some(make_cursor(10)),
        next_cursor: make_cursor(10),
        events: vec![upd_ev.clone()],
        ..b2.clone()
    };
    assert!(matches!(
        store.ingest_batch(&same_parser, 2_500).unwrap(),
        IngestOutcome::Applied(r) if r.links_upserted == 0 && r.commit_seq.is_none()
    ));
    upd_ev.parser_version = 2;
    let b3 = IngestBatch {
        parser_version: 2,
        expected_cursor: Some(make_cursor(10)),
        next_cursor: make_cursor(20),
        events: vec![upd_ev],
        ..b2
    };
    let r3 = match store.ingest_batch(&b3, 3_000).unwrap() {
        IngestOutcome::Applied(r) => r,
        other => panic!("{other:?}"),
    };
    assert_eq!(r3.links_upserted, 1);
    assert!(r3.commit_seq.is_some());
    let (ord, inh): (i64, i64) = store
        .connection()
        .query_row(
            "SELECT ordinal, inherited FROM session_events WHERE session_id = ?1 AND event_id = ?2",
            params![
                derive_session_id("claude_code", "fork-sess").as_str(),
                expected_eid.as_str()
            ],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    // Parent session still links `shared_dk`, so store preserves `inherited = 1`.
    assert_eq!((ord, inh), (7, 1));
}

#[test]
#[allow(clippy::too_many_lines)]
fn m2a_ingest_late_author_and_same_version_conflicts() {
    let mut store = TruthStore::open_in_memory().unwrap();
    let mut ev = make_event(
        "claude_code",
        "s1",
        "dk-v",
        0,
        "Always run tests before push.",
    );
    ev.author_kind = AuthorKind::Unknown;
    ev.author_basis = "t3_unattributed".into();
    ev.origin_kind = OriginKind::Unknown;
    ev.parser_version = 2;
    ev.author_rule_version = 2;

    let mut batch = IngestBatch {
        provider: "claude_code".into(),
        locator: "/logs/v.jsonl".into(),
        expected_cursor: None,
        next_cursor: make_cursor(1),
        fingerprint: None,
        parser_version: 2,
        author_rule_version: 2,
        file: None,
        reread: false,
        sessions: vec![make_session("s1")],
        events: vec![ev.clone()],
        issues: Vec::new(),
    };
    assert!(matches!(
        store.ingest_batch(&batch, 1_000).unwrap(),
        IngestOutcome::Applied(r) if r.events_inserted == 1
    ));

    // 1. Late author arrival (unknown -> human, same versions & content_hash) updates author + spans.
    let mut ev_late = ev;
    ev_late.author_kind = AuthorKind::Human;
    ev_late.author_basis = "t3_user_web".into();
    ev_late.origin_kind = OriginKind::Direct;
    ev_late.quoted_spans = vec![QuotedSpan::new(0, 6)];
    batch.expected_cursor = Some(make_cursor(1));
    batch.next_cursor = make_cursor(2);
    batch.events = vec![ev_late.clone()];
    let late_rep = match store.ingest_batch(&batch, 2_000).unwrap() {
        IngestOutcome::Applied(r) => r,
        other => panic!("{other:?}"),
    };
    assert_eq!(late_rep.events_updated, 1);
    assert_eq!(late_rep.affected_event_ids.len(), 1);
    let (ak, ab, ok, spans): (String, String, String, String) = store
        .connection()
        .query_row(
            "SELECT author_kind, author_basis, origin_kind, quoted_spans FROM events WHERE dedupe_key = 'dk-v'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .unwrap();
    assert_eq!(
        (ak.as_str(), ab.as_str(), ok.as_str()),
        ("human", "t3_user_web", "direct")
    );
    assert!(spans.contains("char_start"));

    // 2. Same versions + same content: the user may turn out not to be the author, but does not
    // become it again.
    let mut ev_agent = ev_late.clone();
    ev_agent.author_kind = AuthorKind::Agent;
    ev_agent.author_basis = "is_sidechain".into();
    batch.expected_cursor = Some(make_cursor(2));
    batch.next_cursor = make_cursor(3);
    for (events, updated) in [(vec![ev_agent], 1), (vec![ev_late.clone()], 0)] {
        batch.events = events;
        let IngestOutcome::Applied(report) = store.ingest_batch(&batch, 3_000).unwrap() else {
            panic!("expected Applied");
        };
        assert_eq!(
            (report.events_updated, report.issues_recorded),
            (updated, 0)
        );
        batch.expected_cursor = Some(make_cursor(3));
    }
    let author: String = store
        .connection()
        .query_row(
            "SELECT author_kind FROM events WHERE dedupe_key = 'dk-v'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(author, "agent");

    // 3. Same versions + different content_hash -> kept text preserved, author becomes
    //    `unknown/content_conflict` even after settled non-human, + dedupe_content_conflict issue.
    let mut ev_content_conflict = ev_late;
    ev_content_conflict.text = "Completely altered text".into();
    ev_content_conflict.quoted_spans = Vec::new();
    batch.expected_cursor = Some(make_cursor(3));
    batch.next_cursor = make_cursor(4);
    batch.events = vec![ev_content_conflict];
    assert!(matches!(
        store.ingest_batch(&batch, 4_000).unwrap(),
        IngestOutcome::Applied(r) if r.events_updated == 1 && r.issues_recorded == 1
    ));
    let (stored_text, conflict_kind, conflict_basis): (String, String, String) = store
        .connection()
        .query_row(
            "SELECT text, author_kind, author_basis FROM events WHERE dedupe_key = 'dk-v'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(stored_text, "Always run tests before push.");
    assert_eq!(
        (conflict_kind.as_str(), conflict_basis.as_str()),
        ("unknown", "content_conflict")
    );
}

#[test]
fn m2a_ingest_version_upgrades_and_downgrades() {
    let mut store = TruthStore::open_in_memory().unwrap();
    let mut ev = make_event("claude_code", "s1", "dk-ver", 0, "Initial text.");
    ev.parser_version = 2;
    ev.author_rule_version = 2;

    let mut batch = IngestBatch {
        provider: "claude_code".into(),
        locator: "/logs/ver.jsonl".into(),
        expected_cursor: None,
        next_cursor: make_cursor(1),
        fingerprint: None,
        parser_version: 2,
        author_rule_version: 2,
        file: None,
        reread: false,
        sessions: vec![make_session("s1")],
        events: vec![ev.clone()],
        issues: Vec::new(),
    };
    assert!(matches!(
        store.ingest_batch(&batch, 1_000).unwrap(),
        IngestOutcome::Applied(r) if r.events_inserted == 1
    ));

    // 1. Lower parser_version (even with higher author_rule_version) -> preserved!
    let mut ev_mixed_lower = ev.clone();
    ev_mixed_lower.parser_version = 1;
    ev_mixed_lower.author_rule_version = 5;
    ev_mixed_lower.text = "Should NOT overwrite".into();
    batch.expected_cursor = Some(make_cursor(1));
    batch.next_cursor = make_cursor(2);
    batch.parser_version = 1;
    batch.author_rule_version = 5;
    batch.events = vec![ev_mixed_lower];
    assert!(matches!(
        store.ingest_batch(&batch, 2_000).unwrap(),
        IngestOutcome::Applied(r) if r.events_updated == 0
    ));
    let text_after_low: String = store
        .connection()
        .query_row(
            "SELECT text FROM events WHERE dedupe_key = 'dk-ver'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(text_after_low, "Initial text.");

    // 2. Higher parser_version (with no lower version) -> replaces entire row!
    let mut ev_up = ev.clone();
    ev_up.parser_version = 3;
    ev_up.text = "Upgraded parser output".into();
    batch.expected_cursor = Some(make_cursor(2));
    batch.next_cursor = make_cursor(3);
    batch.parser_version = 3;
    batch.author_rule_version = 2;
    batch.events = vec![ev_up];
    assert!(matches!(
        store.ingest_batch(&batch, 3_000).unwrap(),
        IngestOutcome::Applied(r) if r.events_updated == 1
    ));
    let text_after_up: String = store
        .connection()
        .query_row(
            "SELECT text FROM events WHERE dedupe_key = 'dk-ver'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(text_after_up, "Upgraded parser output");

    // 3. Higher redactor_version (existing row had older redactor_version) -> replaces entire row!
    store
        .connection()
        .execute(
            "UPDATE session_events SET redactor_version = ?1",
            params![i64::from(REDACTOR_VERSION) - 1],
        )
        .unwrap();
    let mut ev_rv = ev;
    ev_rv.parser_version = 3;
    ev_rv.text = "Redactor upgraded output".into();
    batch.expected_cursor = Some(make_cursor(3));
    batch.next_cursor = make_cursor(4);
    batch.parser_version = 3;
    batch.events = vec![ev_rv];
    assert!(matches!(
        store.ingest_batch(&batch, 4_000).unwrap(),
        IngestOutcome::Applied(r) if r.events_updated == 1
    ));
    let text_after_rv: String = store
        .connection()
        .query_row(
            "SELECT text FROM events WHERE dedupe_key = 'dk-ver'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(text_after_rv, "Redactor upgraded output");
}

#[test]
fn m2a_ingest_single_record_failures_do_not_abort_batch() {
    let mut store = TruthStore::open_in_memory().unwrap();
    store.set_redactor_override(Some(RedactorConfig {
        max_input_bytes: 1_200,
        ..RedactorConfig::default()
    }));

    let secret_in_id = "ghp_1234567890abcdefghijklmnopqrstuvwxyz";
    let ev_good = make_event("claude_code", "s-ok", "dk-good", 0, "normal event");
    let ev_bad_id = make_event(
        "claude_code",
        "s-ok",
        "bad key with space",
        1,
        "raw secret text A",
    );
    let ev_secret_id = make_event("claude_code", "s-ok", secret_in_id, 2, "raw secret text B");
    let mut ev_bad_span = make_event("claude_code", "s-ok", "dk-span", 3, "short");
    ev_bad_span.quoted_spans = vec![QuotedSpan::new(0, 999)];
    let ev_redact_fail = make_event(
        "claude_code",
        "s-ok",
        "dk-big",
        4,
        &format!("SUPER_RAW_SECRET_{}", "z".repeat(1_500)),
    );
    let ev_bad_sess = make_event(
        "claude_code",
        "bad session id!",
        "dk-badsess",
        5,
        "raw secret text C",
    );

    let batch = IngestBatch {
        provider: "claude_code".into(),
        locator: "/logs/mixed.jsonl".into(),
        expected_cursor: None,
        next_cursor: make_cursor(50),
        fingerprint: None,
        parser_version: 1,
        author_rule_version: 1,
        file: None,
        reread: false,
        sessions: vec![make_session("s-ok")],
        events: vec![
            ev_good,
            ev_bad_id,
            ev_secret_id,
            ev_bad_span,
            ev_redact_fail,
        ],
        issues: Vec::new(),
    };

    let rep = match store.ingest_batch(&batch, 10_000).unwrap() {
        IngestOutcome::Applied(r) => r,
        other => panic!("{other:?}"),
    };
    assert_eq!(rep.events_inserted, 1);
    assert_eq!(rep.skipped_invalid_events, 3);
    assert_eq!(rep.skipped_redaction_failed_events, 1);
    assert_eq!(rep.issues_recorded, 4);

    let batch = IngestBatch {
        locator: "/logs/bad-session.jsonl".into(),
        sessions: vec![make_session("bad session id!")],
        events: vec![ev_bad_sess],
        ..batch
    };
    let rep = match store.ingest_batch(&batch, 10_000).unwrap() {
        IngestOutcome::Applied(r) => r,
        other => panic!("{other:?}"),
    };
    assert_eq!((rep.events_inserted, rep.skipped_invalid_events), (0, 1));
    assert_eq!(rep.issues_recorded, 1);

    let joined = dump_rows(
        store.connection(),
        "SELECT position, reason, line_type, shape, native_session_id
         FROM ingest_issues ORDER BY position",
    )
    .join("\n");
    assert!(!joined.contains("SUPER_RAW_SECRET_"));
    assert!(!joined.contains("raw secret text"));
    assert!(!joined.contains(secret_in_id));
    assert!(!joined.contains("bad session id!"));
}

#[test]
fn m2a_ingest_issues_validate_overwrite_and_prune_after_ttl() {
    let mut store = TruthStore::open_in_memory().unwrap();
    let batch = IngestBatch {
        provider: "claude_code".into(),
        locator: "/logs/issues.jsonl".into(),
        expected_cursor: None,
        next_cursor: make_cursor(50),
        fingerprint: None,
        parser_version: 1,
        author_rule_version: 1,
        file: None,
        reread: false,
        sessions: vec![make_session("s-ok")],
        events: Vec::new(),
        issues: vec![IngestIssue {
            native_session_id: "s-ok".into(),
            position: "line:99".into(),
            reason: "unknown_line".into(),
            line_type: Some("x".repeat(65)), // exceeds 64 chars -> stored NULL
            shape: Some("s".repeat(201)),    // exceeds 200 chars -> stored NULL
            byte_len: 500,
        }],
    };
    assert!(matches!(
        store.ingest_batch(&batch, 10_000).unwrap(),
        IngestOutcome::Applied(r) if r.issues_recorded == 1
    ));

    let (lt, sh): (Option<String>, Option<String>) = store
        .connection()
        .query_row(
            "SELECT line_type, shape FROM ingest_issues WHERE position = 'line:99'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!((lt, sh), (None, None));

    let b_overwrite = IngestBatch {
        expected_cursor: Some(make_cursor(50)),
        next_cursor: make_cursor(60),
        issues: vec![IngestIssue {
            native_session_id: "s-ok".into(),
            position: "line:99".into(),
            reason: "unknown_line".into(),
            line_type: Some("tool_use/v1".into()),
            shape: Some("{type:str,ok:bool}".into()),
            byte_len: 10,
        }],
        ..batch.clone()
    };
    assert!(matches!(
        store.ingest_batch(&b_overwrite, 20_000).unwrap(),
        IngestOutcome::Applied(r) if r.issues_recorded == 1
    ));
    let (lt2, sh2): (Option<String>, Option<String>) = store
        .connection()
        .query_row(
            "SELECT line_type, shape FROM ingest_issues WHERE position = 'line:99' AND reason = 'unknown_line'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(lt2.as_deref(), Some("tool_use/v1"));
    assert_eq!(sh2.as_deref(), Some("{type:str,ok:bool}"));

    let b_prune = IngestBatch {
        expected_cursor: Some(make_cursor(60)),
        next_cursor: make_cursor(70),
        sessions: Vec::new(),
        issues: Vec::new(),
        ..batch
    };
    assert!(matches!(
        store
            .ingest_batch(&b_prune, 20_000 + INGEST_ISSUE_TTL_MS)
            .unwrap(),
        IngestOutcome::Applied(_)
    ));
    let remaining_issues: i64 = store
        .connection()
        .query_row("SELECT count(*) FROM ingest_issues", [], |r| r.get(0))
        .unwrap();
    assert_eq!(remaining_issues, 0);
}

#[test]
fn m2a_ingest_sessions_merge_parents_tombstones_and_cycle_guard() {
    let mut store = TruthStore::open_in_memory().unwrap();

    // Create child referencing not-yet-existing parent -> creates empty parent row.
    let mut child = make_session("child-s");
    child.parent_native_session_id = Some("ghost-parent".into());
    child.started_at = Some(5_000);
    child.last_event_at = Some(6_000);

    let b1 = IngestBatch {
        provider: "claude_code".into(),
        locator: "/logs/p.jsonl".into(),
        expected_cursor: None,
        next_cursor: make_cursor(1),
        fingerprint: None,
        parser_version: 1,
        author_rule_version: 1,
        file: None,
        reread: false,
        sessions: vec![child],
        events: Vec::new(),
        issues: Vec::new(),
    };
    assert!(matches!(
        store.ingest_batch(&b1, 1_000).unwrap(),
        IngestOutcome::Applied(r) if r.sessions_inserted == 2
    ));

    let ghost_id = derive_session_id("claude_code", "ghost-parent");
    let child_id = derive_session_id("claude_code", "child-s");

    // Attempt cycle (ghost-parent -> child-s) + self-ref + min/max timestamp merge + empty title no-overwrite.
    let mut ghost = make_session("ghost-parent");
    ghost.parent_native_session_id = Some("child-s".into());
    ghost.started_at = Some(4_000);
    ghost.last_event_at = Some(7_000);

    let child_upd = SessionInput {
        native_session_id: "child-s".into(),
        project_id: None,
        parent_native_session_id: Some("child-s".into()), // self-ref ignored
        parent_from_t3: false,
        title: None, // empty must not overwrite
        cwd: None,
        vendor_meta: None,
        started_at: Some(3_000),    // min -> 3000
        last_event_at: Some(4_000), // max -> keeps 6000
    };
    let b2 = IngestBatch {
        locator: "/logs/p2.jsonl".into(),
        sessions: vec![ghost, child_upd],
        ..b1.clone()
    };
    ingest_by_session(&mut store, &b2, 2_000);

    let ghost_parent: Option<String> = store
        .connection()
        .query_row(
            "SELECT parent_session_id FROM sessions WHERE id = ?1",
            [ghost_id.as_str()],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(ghost_parent, None, "cycle must be ignored");

    let (title, started, last_ev, c_parent): (Option<String>, Option<i64>, Option<i64>, Option<String>) = store
        .connection()
        .query_row(
            "SELECT title, started_at, last_event_at, parent_session_id FROM sessions WHERE id = ?1",
            [child_id.as_str()],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .unwrap();
    assert_eq!(title.as_deref(), Some("Session child-s"));
    assert_eq!(started, Some(3_000));
    assert_eq!(last_ev, Some(6_000));
    assert_eq!(c_parent.as_deref(), Some(ghost_id.as_str()));

    // Purge ghost-parent -> writes session tombstone -> future child citing it must NOT recreate it.
    assert!(matches!(
        store
            .purge(&PurgeTarget::Session(ghost_id.clone()), 3_000)
            .unwrap(),
        PurgeOutcome::Purged(_)
    ));
    let mut new_child = make_session("child-2");
    new_child.parent_native_session_id = Some("ghost-parent".into());
    let b3 = IngestBatch {
        expected_cursor: Some(make_cursor(1)),
        next_cursor: make_cursor(3),
        sessions: vec![new_child],
        ..b1
    };
    assert!(matches!(
        store.ingest_batch(&b3, 4_000).unwrap(),
        IngestOutcome::Applied(_)
    ));
    let recreated: i64 = store
        .connection()
        .query_row(
            "SELECT count(*) FROM sessions WHERE id = ?1",
            [ghost_id.as_str()],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(recreated, 0);
}

#[test]
fn m2a_ingest_redacts_all_credentials_with_zero_bytes_in_db_and_maps_quoted_spans() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("store.db");
    let mut store = TruthStore::open(&db_path).unwrap();

    let tok_text = "ghp_AbCdEfGhIjKlMnOpQrStUvWxYz0123456789";
    let tok_action = "sk-ant-api03-ZxYwVuTsRqPoNmLkJiHgFeDcBa9876543210abcdef";
    let tok_title = "glpat-SecretTokenValue1234567890abcd";
    let tok_cwd = "ghp_CwdSecretTokenValue9876543210abcdef1";
    let tok_meta = "npm_MetaSecretValue0123456789abcdefghijk";
    let tok_issue = concat!("xoxb-", "123456789012-123456789012-SecretSlackTok99999999");

    let raw_text = format!("prefix {tok_text} pasted_tail");
    let pasted_start = "prefix ".chars().count();
    let pasted_end = raw_text.chars().count();

    let mut sess = make_session("sec-s");
    sess.title = Some(format!("Debug {tok_title}"));
    sess.cwd = Some(format!("/work/{tok_cwd}"));
    sess.vendor_meta = Some(json!({"note": tok_meta}));

    let mut ev = make_event("claude_code", "sec-s", "dk-sec", 0, &raw_text);
    ev.quoted_spans = vec![QuotedSpan::new(pasted_start, pasted_end)];
    ev.actions = vec![ToolAction {
        kind: "command".into(),
        tool: "shell".into(),
        target: format!("curl -H 'Authorization: Bearer {tok_action}' https://api.example.com"),
        ok: Some(true),
    }];
    ev.vendor_meta = json!({"nested": {"k": tok_meta}});

    let batch = IngestBatch {
        provider: "claude_code".into(),
        locator: "/logs/sec.jsonl".into(),
        expected_cursor: None,
        next_cursor: make_cursor(10),
        fingerprint: None,
        parser_version: 1,
        author_rule_version: 1,
        file: None,
        reread: false,
        sessions: vec![sess],
        events: vec![ev],
        issues: vec![IngestIssue {
            native_session_id: "sec-s".into(),
            position: "line:1".into(),
            reason: "bad".into(),
            line_type: Some(tok_issue.into()),
            shape: None,
            byte_len: 40,
        }],
    };
    assert!(matches!(
        store.ingest_batch(&batch, 1_000).unwrap(),
        IngestOutcome::Applied(r) if r.events_inserted == 1
    ));

    // Verify `cwd` matched by redactor was stored as NULL (§3.8).
    let stored_cwd: Option<String> = store
        .connection()
        .query_row(
            "SELECT cwd FROM sessions WHERE native_session_id = 'sec-s'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(stored_cwd, None);

    // Verify `quoted_spans` was remapped to cover the redacted placeholder accurately.
    let (stored_text, spans_json, t3_spans_json): (String, String, String) = store
        .connection()
        .query_row(
            "SELECT text, quoted_spans, t3_quoted_spans FROM events WHERE dedupe_key = 'dk-sec'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert!(stored_text.contains("[REDACTED:github_token]"));
    let mapped: Vec<QuotedSpan> = serde_json::from_str(&spans_json).unwrap();
    assert_eq!(mapped.len(), 1);
    assert_eq!(mapped[0].char_start, pasted_start);
    assert_eq!(mapped[0].char_end, stored_text.chars().count());
    assert_eq!(t3_spans_json, "[]");

    store.checkpoint_wal_truncate().unwrap();
    drop(store);

    for secret in [
        tok_text, tok_action, tok_title, tok_cwd, tok_meta, tok_issue,
    ] {
        let hits = scan_dir_for_needle(dir.path(), secret.as_bytes());
        assert!(
            hits.is_empty(),
            "raw credential {secret} leaked in files: {hits:?}"
        );
    }
}

#[test]
fn m2a_ingest_t3_quoted_spans_map_clear_and_validate() {
    let mut store = TruthStore::open_in_memory().unwrap();
    let tok_text = "ghp_AbCdEfGhIjKlMnOpQrStUvWxYz0123456789";
    let raw_text = format!("prefix {tok_text} pasted_tail");
    let pasted_start = "prefix ".chars().count();
    let pasted_end = raw_text.chars().count();

    let mut ev_t3 = make_event("claude_code", "sec-s", "dk-t3-map", 0, &raw_text);
    ev_t3.author_basis = "t3_user_web".into();
    ev_t3.t3_quoted_spans = vec![QuotedSpan::new(pasted_start, pasted_end)];

    let mut ev_non_t3 = make_event("claude_code", "sec-s", "dk-non-t3", 1, "plain text");
    ev_non_t3.author_basis = "origin_human".into();
    ev_non_t3.t3_quoted_spans = vec![QuotedSpan::new(0, 5)];

    let mut ev_bad_t3 = make_event("claude_code", "sec-s", "dk-bad-t3", 2, "short");
    ev_bad_t3.author_basis = "t3_user_web".into();
    ev_bad_t3.t3_quoted_spans = vec![QuotedSpan::new(0, 99)];

    let batch = IngestBatch {
        provider: "claude_code".into(),
        locator: "/logs/t3-spans.jsonl".into(),
        expected_cursor: None,
        next_cursor: make_cursor(10),
        fingerprint: None,
        parser_version: 1,
        author_rule_version: 1,
        file: None,
        reread: false,
        sessions: vec![make_session("sec-s")],
        events: vec![ev_t3, ev_non_t3, ev_bad_t3],
        issues: Vec::new(),
    };
    let IngestOutcome::Applied(report) = store.ingest_batch(&batch, 1_000).unwrap() else {
        panic!("expected Applied");
    };
    assert_eq!(
        (report.events_inserted, report.skipped_invalid_events),
        (2, 1)
    );
    let (t3_text, t3_mapped_json): (String, String) = store
        .connection()
        .query_row(
            "SELECT text, t3_quoted_spans FROM events WHERE dedupe_key = 'dk-t3-map'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    let t3_mapped: Vec<QuotedSpan> = serde_json::from_str(&t3_mapped_json).unwrap();
    assert_eq!(
        t3_mapped,
        vec![QuotedSpan::new(pasted_start, t3_text.chars().count())]
    );
    let non_t3_spans: String = store
        .connection()
        .query_row(
            "SELECT t3_quoted_spans FROM events WHERE dedupe_key = 'dk-non-t3'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(non_t3_spans, "[]");
    let bad_reason: String = store
        .connection()
        .query_row(
            "SELECT reason FROM ingest_issues WHERE position = 'event:sec-s#2'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(bad_reason, "invalid_span");
}

#[test]
#[allow(clippy::too_many_lines)]
fn m2a_ingest_crash_injection_after_every_write_step_rolls_back_atomically() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("crash.db");

    let source = |locator: &str, session: &str, events: &[(&str, &str)]| {
        let mut declared = make_session(session);
        declared.title = Some("a title".into());
        IngestBatch {
            provider: "claude_code".into(),
            locator: locator.into(),
            expected_cursor: None,
            next_cursor: make_cursor(10),
            fingerprint: Some("1111111111111111".into()),
            parser_version: 1,
            author_rule_version: 1,
            file: None,
            reread: false,
            sessions: vec![declared],
            events: (0..)
                .zip(events)
                .map(|(n, (key, text))| make_event("claude_code", session, key, n, text))
                .collect(),
            issues: vec![IngestIssue {
                native_session_id: session.into(),
                position: format!("line:{}", events.len()),
                reason: "warn".into(),
                line_type: None,
                shape: None,
                byte_len: 5,
            }],
        }
    };

    // Batch 1 committed cleanly, and an event of another session deleted.
    let snap_after_batch1 = {
        let mut store = TruthStore::open(&db_path).unwrap();
        for batch in [
            source("/logs/other.jsonl", "s0", &[("dk-gone", "deleted")]),
            source("/logs/crash.jsonl", "s1", &[("dk-1", "batch one")]),
        ] {
            let outcome = store.ingest_batch(&batch, 1_000).unwrap();
            assert!(matches!(outcome, IngestOutcome::Applied(_)));
        }
        let gone = super::event_id(&store, "dk-gone");
        store.purge(&PurgeTarget::Event(gone), 1_100).unwrap();
        store
            .connection()
            .execute("DELETE FROM meta WHERE key = 'purge_cleanup_pending'", [])
            .unwrap();
        full_snapshot(&store)
    };

    // Batch 2 reads the first event differently, adds one, has one that cannot be used, and comes
    // to the deleted one.
    let mut b2 = source(
        "/logs/crash.jsonl",
        "s1",
        &[
            ("dk-1", "batch one, read anew"),
            ("dk-2", "batch two"),
            ("dk-3", "broken"),
            ("dk-gone", "deleted"),
        ],
    );
    b2.expected_cursor = Some(make_cursor(10));
    b2.next_cursor = make_cursor(20);
    b2.parser_version = 2;
    for event in &mut b2.events {
        event.parser_version = 2;
    }
    b2.events[2].quoted_spans = vec![QuotedSpan::new(0, 99)];

    // Also test InsertSource crash on a fresh second source.
    let b_new_src = IngestBatch {
        locator: "/logs/crash-new.jsonl".into(),
        expected_cursor: None,
        next_cursor: make_cursor(5),
        ..b2.clone()
    };
    {
        let mut store = TruthStore::open(&db_path).unwrap();
        assert!(
            store
                .ingest_batch_crash_after(&b_new_src, 2_000, CrashAfterStep::InsertSource)
                .is_err()
        );
        // Drop store abruptly without commit!
    }
    {
        let reopened = TruthStore::open(&db_path).unwrap();
        assert_eq!(
            full_snapshot(&reopened),
            snap_after_batch1,
            "crash after InsertSource must roll back completely"
        );
    }

    let steps = [
        CrashAfterStep::UpsertSessions,
        CrashAfterStep::InsertEvents,
        CrashAfterStep::UpsertLinks,
        CrashAfterStep::DropEvents,
        CrashAfterStep::UpsertIssues,
        CrashAfterStep::AdvanceCursor,
        CrashAfterStep::AppendChangeLog,
        CrashAfterStep::MarkCleanup,
    ];
    for step in steps {
        {
            let mut store = TruthStore::open(&db_path).unwrap();
            assert!(store.ingest_batch_crash_after(&b2, 2_000, step).is_err());
        }
        let reopened = TruthStore::open(&db_path).unwrap();
        assert_eq!(
            full_snapshot(&reopened),
            snap_after_batch1,
            "crash after {step:?} must leave DB identical to batch 1"
        );
    }

    // Now commit batch 2 cleanly and verify reopened DB equals post-batch-2 snapshot.
    let snap_after_batch2 = {
        let mut store = TruthStore::open(&db_path).unwrap();
        let IngestOutcome::Applied(report) = store.ingest_batch(&b2, 2_000).unwrap() else {
            panic!("expected Applied");
        };
        assert_eq!((report.events_inserted, report.events_updated), (1, 1));
        assert_eq!(report.issues_recorded, 1);
        assert!(report.cleanup_needed);
        full_snapshot(&store)
    };
    assert_ne!(snap_after_batch2, snap_after_batch1);
    let reopened_final = TruthStore::open(&db_path).unwrap();
    assert_eq!(full_snapshot(&reopened_final), snap_after_batch2);
}

fn build_2kb_event_text(batch_idx: usize, ev_idx: usize) -> String {
    let mut s = format!(
        "Batch {batch_idx} event {ev_idx}: 以后构建前必须先运行 cargo fmt 与 cargo clippy 检查。 Always keep store.db transactions atomic and index-backed. "
    );
    let pad = "fn check_invariant(seq: u64, state: &str) -> bool { seq > 0 && !state.is_empty() } // 规范注释与日志上下文 ";
    while s.len() < 2048 {
        s.push_str(pad);
    }
    let mut cut = 2048.min(s.len());
    while !s.is_char_boundary(cut) {
        cut -= 1;
    }
    s.truncate(cut);
    while s.len() < 2048 {
        s.push(' ');
    }
    assert_eq!(s.len(), 2048);
    s
}

#[test]
#[ignore = "manual release benchmark"]
fn m2a_ingest_perf_200_events_2kb_each() {
    use std::time::Instant;

    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("store.db");
    let mut store = TruthStore::open(&db_path).unwrap();

    let crate::EnsureProjectOutcome::Resolved(proj) = store
        .ensure_project(
            &crate::ProjectIdentity {
                cwd: Some("/workspace/perf-bench".into()),
                ..crate::ProjectIdentity::default()
            },
            1_000,
        )
        .unwrap()
    else {
        panic!("expected project ready");
    };

    let make_perf_batch = |batch_idx: usize, expected_offset: Option<u64>| -> IngestBatch {
        let next_offset = expected_offset.map_or(200, |v| v + 200);
        let nsid = format!("perf-session-{batch_idx}");
        let mut sess = make_session(&nsid);
        sess.project_id = Some(proj.project_id.clone());
        let events = (0..200)
            .map(|i| {
                let mut ev = make_event(
                    "claude_code",
                    &nsid,
                    &format!("perf-dk-{batch_idx}-{i}"),
                    i64::try_from(i).unwrap(),
                    &build_2kb_event_text(batch_idx, i),
                );
                ev.occurred_at = Some(10_000 + i64::try_from(batch_idx * 200 + i).unwrap());
                ev
            })
            .collect();
        IngestBatch {
            provider: "claude_code".into(),
            locator: "/logs/perf.jsonl".into(),
            expected_cursor: expected_offset.map(make_cursor),
            next_cursor: make_cursor(next_offset),
            fingerprint: Some("abcdef0123456789".into()),
            parser_version: 1,
            author_rule_version: 1,
            file: None,
            reread: false,
            sessions: vec![sess],
            events,
            issues: Vec::new(),
        }
    };

    let mut durations_ms = Vec::new();
    let mut cursor: Option<u64> = None;
    for b_idx in 0..7 {
        let batch = make_perf_batch(b_idx, cursor);
        let t0 = Instant::now();
        let outcome = store
            .ingest_batch(&batch, 20_000 + i64::try_from(b_idx).unwrap())
            .unwrap();
        let dt = t0.elapsed();
        assert!(matches!(outcome, IngestOutcome::Applied(r) if r.events_inserted == 200));
        let ms = dt.as_secs_f64() * 1000.0;
        durations_ms.push(ms);
        eprintln!("[perf] batch {b_idx} (200 x 2KB): {ms:.2} ms");
        cursor = Some(cursor.map_or(200, |v| v + 200));
    }

    let mut replay_batch = make_perf_batch(6, cursor);
    replay_batch.next_cursor = make_cursor(cursor.unwrap() + 1);
    let t_rep = Instant::now();
    let rep_out = store.ingest_batch(&replay_batch, 30_000).unwrap();
    let rep_ms = t_rep.elapsed().as_secs_f64() * 1000.0;
    assert!(
        matches!(rep_out, IngestOutcome::Applied(r) if r.events_inserted == 0 && r.events_unchanged == 200)
    );

    let cold_ms = durations_ms[0];
    let mut warm: Vec<f64> = durations_ms[1..].to_vec();
    warm.sort_by(f64::total_cmp);
    let median_ms = warm[warm.len() / 2];
    let avg_ms = warm.iter().sum::<f64>() / 6.0;
    eprintln!(
        "[perf-summary] cold={cold_ms:.2} ms | warm_median={median_ms:.2} ms | warm_avg={avg_ms:.2} ms | replay={rep_ms:.2} ms"
    );
}

fn one_event_batch(locator: &str, nsid: &str, ordinal: i64) -> IngestBatch {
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
        sessions: vec![make_session(nsid)],
        events: vec![make_event(
            "claude_code",
            nsid,
            &format!("{nsid}-{ordinal}"),
            ordinal,
            "hello",
        )],
        issues: Vec::new(),
    }
}

fn unwrap_applied(outcome: IngestOutcome) -> crate::IngestReport {
    match outcome {
        IngestOutcome::Applied(r) => r,
        other => panic!("expected Applied, got {other:?}"),
    }
}

/// Problems of different events must not overwrite each other because they sit at the same place
/// in their batches, and re-reading the source must not multiply them or depend on batch cursor.
#[test]
fn m2a_ingest_issue_positions_are_stable_across_batches() {
    let positions = |store: &TruthStore| {
        let mut stmt = store
            .connection()
            .prepare("SELECT position FROM ingest_issues ORDER BY position")
            .unwrap();
        stmt.query_map([], |r| r.get::<_, String>(0))
            .unwrap()
            .map(Result::unwrap)
            .collect::<Vec<_>>()
    };
    let broken = |ordinal: i64| {
        let mut ev = one_event_batch("/logs/iss.jsonl", "s1", ordinal)
            .events
            .remove(0);
        ev.quoted_spans = vec![QuotedSpan::new(0, 999)];
        ev
    };
    let mut store = TruthStore::open_in_memory().unwrap();
    let mut cursor = None;
    for ordinal in 0..3 {
        let mut batch = one_event_batch("/logs/iss.jsonl", "s1", ordinal);
        batch.events = vec![broken(ordinal)];
        batch.expected_cursor = cursor;
        batch.next_cursor = make_cursor(10 * (u64::try_from(ordinal).unwrap() + 1));
        cursor = Some(unwrap_applied(store.ingest_batch(&batch, 1_000).unwrap()).cursor);
    }
    let split = positions(&store);
    assert_eq!(split.len(), 3);

    let mut whole = one_event_batch("/logs/iss.jsonl", "s1", 0);
    whole.events = (0..3).map(broken).collect();
    whole.expected_cursor = cursor;
    let mut cursor = unwrap_applied(store.ingest_batch(&whole, 1_100).unwrap()).cursor;
    assert_eq!(positions(&store), split);

    // Invalid caller position maps stably to `"invalid"` (independent of cursor offset) so replay is idempotent.
    for offset in [40, 50] {
        let mut batch = one_event_batch("/logs/iss.jsonl", "s1", 0);
        batch.events.clear();
        batch.issues = vec![IngestIssue {
            native_session_id: "s1".into(),
            position: "\0".into(),
            reason: "warn".into(),
            line_type: None,
            shape: None,
            byte_len: 1,
        }];
        batch.expected_cursor = Some(cursor);
        batch.next_cursor = make_cursor(offset);
        cursor = unwrap_applied(store.ingest_batch(&batch, 1_200).unwrap()).cursor;
    }
    assert_eq!(positions(&store).len(), split.len() + 1);
    assert!(positions(&store).iter().any(|p| p == "invalid"));
}
