use std::collections::HashSet;
use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::{BufWriter, Write as _};
use std::path::Path;
use std::time::{Duration, Instant};

use serde_json::{Map, Value, json};
use siltbed_core::ingest::{
    MAX_VENDOR_META_STR_CHARS, is_valid_event_key, is_valid_issue_line_type, is_valid_issue_shape,
    is_valid_snake_code, is_valid_vendor_meta_key,
};
use siltbed_core::model::{AuthorKind, OriginKind, QuotedSpan, TranscriptRole};

use super::*;
use crate::json::{MAX_COLLECTION_ELEMENTS, MAX_SHORT_FIELD_CHARS};
use crate::reader::MAX_LINE_BYTES;
use crate::testkit::{
    Transcript, assert_interruptions_change_nothing, assert_tags_hide_text_however_split,
    passes_for_words_of_the_user, read_all, read_from, source_in,
};
use crate::{
    IngestIssue, NormalizedEvent, ParseLimits, SourceState, TranscriptAdapter, VendorHomes,
};

const UUID_NORMAL: &str = "019488b0-0001-7000-8000-000000000001";
const UUID_FORK_PARENT: &str = "019488b0-0002-7000-8000-000000000002";
const UUID_FORK_CHILD: &str = "019488b0-0003-7000-8000-000000000003";
const UUID_COMPACTION: &str = "019488b0-0004-7000-8000-000000000004";
const UUID_SUBAGENT_PARENT: &str = "019488b0-0005-7000-8000-000000000005";
const UUID_TRUNCATED: &str = "019488b0-0006-7000-8000-000000000006";
const UUID_TEST: &str = "019488b0-0099-7000-8000-000000000099";

const FIXTURE_NORMAL: &str = include_str!("../../../../fixtures/claude/normal_multi_turn.jsonl");
const FIXTURE_FORK_PARENT: &str = include_str!("../../../../fixtures/claude/fork_parent.jsonl");
const FIXTURE_FORK_CHILD: &str = include_str!("../../../../fixtures/claude/fork_child.jsonl");
const FIXTURE_COMPACTION: &str =
    include_str!("../../../../fixtures/claude/compaction_and_notifications.jsonl");
const FIXTURE_SUBAGENT: &str = include_str!("../../../../fixtures/claude/subagent_session.jsonl");
const FIXTURE_TRUNCATED: &str = include_str!("../../../../fixtures/claude/truncated_tail.jsonl");

fn read_fixture_at(rel_path: &str, content: &[u8]) -> (SessionMeta, Transcript) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(rel_path);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(&path, content).unwrap();
    let source = source_in(PROVIDER_ID, dir.path(), &path);
    let mut reader = ClaudeAdapter
        .open(&source, &SourceState::default())
        .unwrap();
    let batch = reader.next_batch(&ParseLimits::default()).unwrap();
    assert!(batch.at_end);
    let session = batch.session.expect("expected session metadata");
    let transcript = Transcript {
        events: batch.events,
        issues: batch.issues,
        state: batch.next,
    };
    (session, transcript)
}

fn read_lines(session_uuid: &str, content: &str) -> (Option<SessionMeta>, Transcript) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(format!("{session_uuid}.jsonl"));
    fs::write(&path, content).unwrap();
    let source = source_in(PROVIDER_ID, dir.path(), &path);
    let mut reader = ClaudeAdapter
        .open(&source, &SourceState::default())
        .unwrap();
    let batch = reader.next_batch(&ParseLimits::default()).unwrap();
    assert!(batch.at_end);
    (
        batch.session,
        Transcript {
            events: batch.events,
            issues: batch.issues,
            state: batch.next,
        },
    )
}

fn line_offset(content: &str, needle: &str) -> i64 {
    let mut offset = 0usize;
    for raw_line in content.split_inclusive('\n') {
        if raw_line.contains(needle) {
            return i64::try_from(offset).unwrap();
        }
        offset += raw_line.len();
    }
    panic!("needle not found: {needle}");
}

fn ts(raw: &str) -> Option<i64> {
    parse_rfc3339_ms(raw)
}

fn slice_chars(text: &str, span: QuotedSpan) -> String {
    text.chars()
        .skip(span.char_start)
        .take(span.char_end - span.char_start)
        .collect()
}

fn assert_spans_valid(text: &str, spans: &[QuotedSpan]) {
    let total_chars = text.chars().count();
    let mut prev_end: Option<usize> = None;
    for &span in spans {
        assert!(
            span.char_start < span.char_end && span.char_end <= total_chars,
            "invalid span {span:?} for char len {total_chars}"
        );
        if let Some(pe) = prev_end {
            assert!(
                span.char_start > pe,
                "spans must be sorted, disjoint, and adjacent-merged: prev_end={pe}, next={span:?}"
            );
        }
        prev_end = Some(span.char_end);
    }
}

fn assert_vendor_meta_valid(meta: &Value) {
    let obj = meta.as_object().expect("vendor_meta must be JSON object");
    for (k, v) in obj {
        assert!(is_valid_vendor_meta_key(k), "bad vendor_meta key: {k}");
        match v {
            Value::Null | Value::Bool(_) | Value::Number(_) => {}
            Value::String(s) => assert!(
                s.chars().count() <= MAX_VENDOR_META_STR_CHARS,
                "vendor_meta string too long for key {k}"
            ),
            other => panic!("nested vendor_meta value for {k}: {other:?}"),
        }
    }
}

struct EventSpec<'a> {
    session: &'a str,
    key: &'a str,
    native_id: &'a str,
    ordinal: i64,
    role: TranscriptRole,
    author: (AuthorKind, OriginKind, &'a str),
    text: &'a str,
    vendor_meta: Value,
    occurred_at: Option<i64>,
}

fn make_event(spec: EventSpec<'_>) -> NormalizedEvent {
    NormalizedEvent {
        provider: "claude_code".into(),
        native_session_id: spec.session.into(),
        dedupe_key: spec.key.into(),
        native_event_id: Some(spec.native_id.into()),
        ordinal: spec.ordinal,
        role: spec.role,
        author_kind: spec.author.0,
        author_basis: spec.author.2.into(),
        author_rule_version: 1,
        origin_kind: spec.author.1,
        text: spec.text.into(),
        quoted_spans: vec![],
        t3_quoted_spans: vec![],
        actions: vec![],
        vendor_meta: spec.vendor_meta,
        parser_version: 1,
        occurred_at: spec.occurred_at,
    }
}

fn action(kind: &str, tool: &str, target: &str, ok: Option<bool>) -> ToolAction {
    ToolAction {
        kind: kind.into(),
        tool: tool.into(),
        target: target.into(),
        ok,
    }
}

#[test]
fn provider_id_is_claude_code() {
    assert_eq!(ClaudeAdapter.provider_id(), "claude_code");
}

#[test]
fn fixture_normal_multi_turn_exact() {
    let (session, transcript) =
        read_fixture_at(&format!("{UUID_NORMAL}.jsonl"), FIXTURE_NORMAL.as_bytes());

    let mut expected_session_meta = Map::new();
    expected_session_meta.insert("entrypoint".into(), json!("cli"));
    expected_session_meta.insert("version".into(), json!("2.1.352"));
    assert_eq!(
        session,
        SessionMeta {
            native_session_id: UUID_NORMAL.into(),
            parent_native_session_id: None,
            title: None,
            cwd: Some("/work/demo".into()),
            git_remote: None,
            vendor_meta: expected_session_meta,
            started_at: ts("2026-12-23T09:00:00.000Z"),
            last_event_at: ts("2026-12-23T09:00:12.000Z"),
        }
    );

    assert_eq!(transcript.events, expected_normal_multi_turn_events());

    let unknown_line = "{\"type\":\"future-experimental-event\",\"foo\":\"bar\",\"count\":3}";
    assert_eq!(
        transcript.issues,
        vec![IngestIssue {
            native_session_id: UUID_NORMAL.into(),
            position: "type:future-experimental-event".into(),
            reason: "unknown_line_type".into(),
            line_type: Some("future-experimental-event".into()),
            shape: Some("{count:num,foo:str,type:str}".into()),
            byte_len: unknown_line.len(),
        }]
    );
}

fn expected_normal_multi_turn_events() -> Vec<NormalizedEvent> {
    let human = (AuthorKind::Human, OriginKind::Direct, "origin_human");
    let asst = (AuthorKind::Agent, OriginKind::Direct, "role_assistant");
    let cli_human_meta = json!({
        "entrypoint": "cli",
        "isSidechain": false,
        "origin.kind": "human"
    });

    let u1_text = "请检查构建脚本 <pasted_content id=\"1\">echo \"hello > world\"</pasted_content> 并运行测试<system-reminder>Internal note</system-reminder>";
    let p_start = "请检查构建脚本 ".chars().count();
    let r_end = u1_text.chars().count();

    let mut e1 = make_event(EventSpec {
        session: UUID_NORMAL,
        key: "u-001",
        native_id: "u-001",
        ordinal: line_offset(FIXTURE_NORMAL, "\"uuid\":\"u-001\""),
        role: TranscriptRole::User,
        author: human,
        text: u1_text,
        vendor_meta: cli_human_meta.clone(),
        occurred_at: ts("2026-12-23T09:00:00.000Z"),
    });
    // `<pasted_content id="1">` is not closed by `</pasted_content>` without `id="1"`, so the
    // unclosed block extends to the end of the text (`VENDOR_FORMATS.md` §0).
    e1.quoted_spans = vec![QuotedSpan::new(p_start, r_end)];

    let mut e2 = make_event(EventSpec {
        session: UUID_NORMAL,
        key: "a-001-text",
        native_id: "a-001-text",
        ordinal: line_offset(FIXTURE_NORMAL, "\"uuid\":\"a-001-text\""),
        role: TranscriptRole::Assistant,
        author: asst,
        text: "I checked /work/demo/build.sh and ran the tests.",
        vendor_meta: json!({}),
        occurred_at: ts("2026-12-23T09:00:06.000Z"),
    });
    e2.actions = vec![
        action("file_read", "Read", "/work/demo/build.sh", Some(true)),
        action("command", "Bash", "cargo test --lib", Some(false)),
        action("file_change", "Edit", "/work/demo/src/lib.rs", Some(true)),
        action("mcp", "siltbed.memory_recall", "", Some(true)),
    ];

    let e3 = make_event(EventSpec {
        session: UUID_NORMAL,
        key: "u-002",
        native_id: "u-002",
        ordinal: line_offset(FIXTURE_NORMAL, "\"uuid\":\"u-002\""),
        role: TranscriptRole::User,
        author: human,
        text: "First line of prompt\nSecond line of prompt",
        vendor_meta: cli_human_meta.clone(),
        occurred_at: ts("2026-12-23T09:00:10.000Z"),
    });

    let e4 = make_event(EventSpec {
        session: UUID_NORMAL,
        key: "a-002-multi",
        native_id: "a-002-multi",
        ordinal: line_offset(FIXTURE_NORMAL, "\"uuid\":\"a-002-multi\""),
        role: TranscriptRole::Assistant,
        author: asst,
        text: "Searching repository next.",
        vendor_meta: json!({}),
        occurred_at: ts("2026-12-23T09:00:11.000Z"),
    });

    let mut e5 = make_event(EventSpec {
        session: UUID_NORMAL,
        key: "a-002-multi:1:actions",
        native_id: "a-002-multi",
        ordinal: line_offset(FIXTURE_NORMAL, "\"uuid\":\"a-002-multi\""),
        role: TranscriptRole::Assistant,
        author: asst,
        text: "",
        vendor_meta: json!({}),
        occurred_at: ts("2026-12-23T09:00:11.000Z"),
    });
    e5.actions = vec![action("search", "Grep", "fn main", None)];

    let e6 = make_event(EventSpec {
        session: UUID_NORMAL,
        key: "u-003",
        native_id: "u-003",
        ordinal: line_offset(FIXTURE_NORMAL, "\"uuid\":\"u-003\""),
        role: TranscriptRole::User,
        author: human,
        text: "Thanks, stop here.",
        vendor_meta: cli_human_meta,
        occurred_at: ts("2026-12-23T09:00:12.000Z"),
    });

    vec![e1, e2, e3, e4, e5, e6]
}

fn expected_fork_events(
    session: &str,
    fixture: &str,
    tail_key: &str,
    tail_text: &str,
    tail_ts: &str,
) -> Vec<NormalizedEvent> {
    let human = (AuthorKind::Human, OriginKind::Direct, "origin_human");
    let asst = (AuthorKind::Agent, OriginKind::Direct, "role_assistant");
    let meta = json!({
        "entrypoint": "cli",
        "isSidechain": false,
        "origin.kind": "human"
    });
    let mut e1 = make_event(EventSpec {
        session,
        key: "fork-a-001-text",
        native_id: "fork-a-001-text",
        ordinal: line_offset(fixture, "\"uuid\":\"fork-a-001-text\""),
        role: TranscriptRole::Assistant,
        author: asst,
        text: "Found src/lib.rs; ready to outline the cache.",
        vendor_meta: json!({}),
        occurred_at: ts("2026-12-23T10:00:03.000Z"),
    });
    e1.actions = vec![action("search", "Glob", "src/**/*.rs", Some(true))];

    vec![
        make_event(EventSpec {
            session,
            key: "fork-u-001",
            native_id: "fork-u-001",
            ordinal: line_offset(fixture, "\"uuid\":\"fork-u-001\""),
            role: TranscriptRole::User,
            author: human,
            text: "Start designing the synthetic cache module.",
            vendor_meta: meta.clone(),
            occurred_at: ts("2026-12-23T10:00:00.000Z"),
        }),
        e1,
        make_event(EventSpec {
            session,
            key: tail_key,
            native_id: tail_key,
            ordinal: line_offset(fixture, &format!("\"uuid\":\"{tail_key}\"")),
            role: TranscriptRole::User,
            author: human,
            text: tail_text,
            vendor_meta: meta,
            occurred_at: ts(tail_ts),
        }),
    ]
}

#[test]
fn fixture_fork_parent_and_child_exact_and_shared_events_match() {
    let (parent_session, parent) = read_fixture_at(
        &format!("{UUID_FORK_PARENT}.jsonl"),
        FIXTURE_FORK_PARENT.as_bytes(),
    );
    let (child_session, child) = read_fixture_at(
        &format!("{UUID_FORK_CHILD}.jsonl"),
        FIXTURE_FORK_CHILD.as_bytes(),
    );

    let mut expected_meta = Map::new();
    expected_meta.insert("entrypoint".into(), json!("cli"));
    expected_meta.insert("version".into(), json!("2.1.350"));

    assert_eq!(
        parent_session,
        SessionMeta {
            native_session_id: UUID_FORK_PARENT.into(),
            parent_native_session_id: None,
            title: None,
            cwd: Some("/work/demo/forked".into()),
            git_remote: None,
            vendor_meta: expected_meta.clone(),
            started_at: ts("2026-12-23T10:00:00.000Z"),
            last_event_at: ts("2026-12-23T10:01:00.000Z"),
        }
    );
    assert_eq!(
        child_session,
        SessionMeta {
            native_session_id: UUID_FORK_CHILD.into(),
            parent_native_session_id: Some("fork_parent".into()),
            title: None,
            cwd: Some("/work/demo/forked".into()),
            git_remote: None,
            vendor_meta: expected_meta,
            started_at: ts("2026-12-23T10:00:00.000Z"),
            last_event_at: ts("2026-12-23T10:02:00.000Z"),
        }
    );

    assert_eq!(parent.issues, []);
    assert_eq!(child.issues, []);
    assert_eq!(
        parent.events,
        expected_fork_events(
            UUID_FORK_PARENT,
            FIXTURE_FORK_PARENT,
            "fork-parent-only-u",
            "Parent branch continues with LRU eviction.",
            "2026-12-23T10:01:00.000Z",
        )
    );
    assert_eq!(
        child.events,
        expected_fork_events(
            UUID_FORK_CHILD,
            FIXTURE_FORK_CHILD,
            "fork-child-only-u",
            "Forked branch tries FIFO eviction instead.",
            "2026-12-23T10:02:00.000Z",
        )
    );

    // Every shared event must be identical in every field except native_session_id and ordinal.
    for i in 0..2 {
        let mut p = parent.events[i].clone();
        let mut c = child.events[i].clone();
        assert_eq!(p.native_session_id, UUID_FORK_PARENT);
        assert_eq!(c.native_session_id, UUID_FORK_CHILD);
        assert_ne!(p.ordinal, c.ordinal);
        p.native_session_id.clear();
        c.native_session_id.clear();
        p.ordinal = 0;
        c.ordinal = 0;
        assert_eq!(p, c, "shared event index {i} differed");
    }
}

#[test]
fn fixture_compaction_and_notifications_exact() {
    let (session, transcript) = read_fixture_at(
        &format!("{UUID_COMPACTION}.jsonl"),
        FIXTURE_COMPACTION.as_bytes(),
    );

    let mut expected_meta = Map::new();
    expected_meta.insert("entrypoint".into(), json!("t3-code"));
    expected_meta.insert("version".into(), json!("2.1.352"));
    assert_eq!(
        session,
        SessionMeta {
            native_session_id: UUID_COMPACTION.into(),
            parent_native_session_id: None,
            title: None,
            cwd: Some("/work/demo/compact".into()),
            git_remote: None,
            vendor_meta: expected_meta,
            started_at: ts("2026-12-23T11:00:00.000Z"),
            last_event_at: ts("2026-12-23T11:00:12.000Z"),
        }
    );
    assert_eq!(transcript.issues, []);
    assert_eq!(transcript.events, expected_compaction_events());
}

type CompactionRow = (
    &'static str,
    (AuthorKind, OriginKind, &'static str),
    &'static str,
    Value,
    &'static str,
);

fn expected_compaction_rows(task_text: &'static str) -> [CompactionRow; 11] {
    [
        (
            "cn-compact",
            (
                AuthorKind::Compaction,
                OriginKind::Unknown,
                "compact_summary",
            ),
            "Summary of earlier synthetic work.",
            json!({"entrypoint": "t3-code", "isCompactSummary": true, "origin.kind": "human"}),
            "2026-12-23T11:00:02.000Z",
        ),
        (
            "cn-sidechain",
            (AuthorKind::Agent, OriginKind::Delegated, "sidechain"),
            "Delegated sidechain prompt.",
            json!({"entrypoint": "t3-code", "isSidechain": true, "origin.kind": "human"}),
            "2026-12-23T11:00:03.000Z",
        ),
        (
            "cn-meta",
            (AuthorKind::Harness, OriginKind::Unknown, "is_meta"),
            "Meta command wrapper.",
            json!({"entrypoint": "cli", "isMeta": true, "origin.kind": "human"}),
            "2026-12-23T11:00:04.000Z",
        ),
        (
            "cn-task-origin",
            (
                AuthorKind::Harness,
                OriginKind::Unknown,
                "task_notification",
            ),
            task_text,
            json!({"entrypoint": "cli", "origin.kind": "task-notification"}),
            "2026-12-23T11:00:05.000Z",
        ),
        (
            "cn-prompt-sys",
            (
                AuthorKind::Harness,
                OriginKind::Unknown,
                "task_notification",
            ),
            "System prompt notification.",
            json!({"entrypoint": "cli", "promptSource": "system"}),
            "2026-12-23T11:00:06.000Z",
        ),
        (
            "cn-turn-auto",
            (AuthorKind::Harness, OriginKind::Unknown, "turn_origin"),
            "Continue previous step automatically.",
            json!({"entrypoint": "cli", "turnOrigin": "auto_continuation"}),
            "2026-12-23T11:00:07.000Z",
        ),
        (
            "cn-turn-task",
            (AuthorKind::Harness, OriginKind::Unknown, "turn_origin"),
            "Task notification via turnOrigin.",
            json!({"entrypoint": "cli", "turnOrigin": "task_notification"}),
            "2026-12-23T11:00:08.000Z",
        ),
        (
            "cn-human",
            (AuthorKind::Human, OriginKind::Direct, "origin_human"),
            "Confirmed human request.",
            json!({"entrypoint": "cli", "origin.kind": "human"}),
            "2026-12-23T11:00:09.000Z",
        ),
        (
            "cn-t3-sdk",
            (AuthorKind::Unknown, OriginKind::Unknown, "sdk_unattributed"),
            "Prompt from T3 without origin.",
            json!({"entrypoint": "t3-code"}),
            "2026-12-23T11:00:10.000Z",
        ),
        (
            "cn-prompt-sdk",
            (AuthorKind::Unknown, OriginKind::Unknown, "sdk_unattributed"),
            "Prompt from SDK without origin.",
            json!({"entrypoint": "cli", "promptSource": "sdk"}),
            "2026-12-23T11:00:11.000Z",
        ),
        (
            "cn-cli-plain",
            (AuthorKind::Unknown, OriginKind::Unknown, "unattributed"),
            "Plain CLI prompt without origin.",
            json!({"entrypoint": "cli"}),
            "2026-12-23T11:00:12.000Z",
        ),
    ]
}

fn expected_compaction_events() -> Vec<NormalizedEvent> {
    let s = UUID_COMPACTION;
    let off = |id: &str| line_offset(FIXTURE_COMPACTION, &format!("\"uuid\":\"{id}\""));

    let mut e0 = make_event(EventSpec {
        session: s,
        key: "cn-a-pre:actions",
        native_id: "cn-a-pre",
        ordinal: off("cn-a-pre"),
        role: TranscriptRole::Assistant,
        author: (AuthorKind::Agent, OriginKind::Direct, "role_assistant"),
        text: "",
        vendor_meta: json!({}),
        occurred_at: ts("2026-12-23T11:00:00.000Z"),
    });
    e0.actions = vec![action("command", "Bash", "git status", None)];

    let task_text = "<task-notification>Background job finished</task-notification>";
    let mut out = vec![e0];
    for (id, author, text, vendor_meta, timestamp) in expected_compaction_rows(task_text) {
        let mut ev = make_event(EventSpec {
            session: s,
            key: id,
            native_id: id,
            ordinal: off(id),
            role: TranscriptRole::User,
            author,
            text,
            vendor_meta,
            occurred_at: ts(timestamp),
        });
        if id == "cn-task-origin" {
            ev.quoted_spans = vec![QuotedSpan::new(0, task_text.chars().count())];
        }
        out.push(ev);
    }
    out
}

#[test]
fn fixture_subagent_session_exact() {
    let (session, transcript) = read_fixture_at(
        &format!("{UUID_SUBAGENT_PARENT}/subagents/agent-worker1.jsonl"),
        FIXTURE_SUBAGENT.as_bytes(),
    );

    let sub_id = format!("{UUID_SUBAGENT_PARENT}:agent-worker1");
    let mut expected_meta = Map::new();
    expected_meta.insert("entrypoint".into(), json!("cli"));
    expected_meta.insert("version".into(), json!("2.1.352"));
    assert_eq!(
        session,
        SessionMeta {
            native_session_id: sub_id.clone(),
            parent_native_session_id: Some(UUID_SUBAGENT_PARENT.into()),
            title: None,
            cwd: Some("/work/demo/sub".into()),
            git_remote: None,
            vendor_meta: expected_meta,
            started_at: ts("2026-12-23T12:00:00.000Z"),
            last_event_at: ts("2026-12-23T12:00:03.000Z"),
        }
    );
    assert_eq!(transcript.issues, []);

    let s = sub_id.as_str();
    let sidechain = (AuthorKind::Agent, OriginKind::Delegated, "sidechain");
    let asst = (AuthorKind::Agent, OriginKind::Direct, "role_assistant");

    let mut e1 = make_event(EventSpec {
        session: s,
        key: "sub-a-001:actions",
        native_id: "sub-a-001",
        ordinal: line_offset(FIXTURE_SUBAGENT, "\"uuid\":\"sub-a-001\""),
        role: TranscriptRole::Assistant,
        author: asst,
        text: "",
        vendor_meta: json!({}),
        occurred_at: ts("2026-12-23T12:00:01.000Z"),
    });
    e1.actions = vec![action("delegate", "Task", "Run subcheck", None)];

    let expected_events = vec![
        make_event(EventSpec {
            session: s,
            key: "sub-u-001",
            native_id: "sub-u-001",
            ordinal: line_offset(FIXTURE_SUBAGENT, "\"uuid\":\"sub-u-001\""),
            role: TranscriptRole::User,
            author: sidechain,
            text: "Inspect synthetic module X even though isSidechain is false.",
            vendor_meta: json!({"entrypoint": "cli", "isSidechain": false, "origin.kind": "human"}),
            occurred_at: ts("2026-12-23T12:00:00.000Z"),
        }),
        e1,
        make_event(EventSpec {
            session: s,
            key: "sub-u-002",
            native_id: "sub-u-002",
            ordinal: line_offset(FIXTURE_SUBAGENT, "\"uuid\":\"sub-u-002\""),
            role: TranscriptRole::User,
            author: sidechain,
            text: "Follow up inside subagent without isSidechain field.",
            vendor_meta: json!({"entrypoint": "cli"}),
            occurred_at: ts("2026-12-23T12:00:02.000Z"),
        }),
        make_event(EventSpec {
            session: s,
            key: "sub-a-002",
            native_id: "sub-a-002",
            ordinal: line_offset(FIXTURE_SUBAGENT, "\"uuid\":\"sub-a-002\""),
            role: TranscriptRole::Assistant,
            author: asst,
            text: "Subagent finished cleanly.",
            vendor_meta: json!({}),
            occurred_at: ts("2026-12-23T12:00:03.000Z"),
        }),
    ];

    assert_eq!(transcript.events, expected_events);
}

#[test]
fn fixture_truncated_tail_exact_and_resumes_when_completed() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(format!("{UUID_TRUNCATED}.jsonl"));
    fs::write(&path, FIXTURE_TRUNCATED).unwrap();
    let source = source_in(PROVIDER_ID, dir.path(), &path);

    let mut reader = ClaudeAdapter
        .open(&source, &SourceState::default())
        .unwrap();
    let first_batch = reader.next_batch(&ParseLimits::default()).unwrap();
    assert!(first_batch.at_end);
    let mut expected_meta = Map::new();
    expected_meta.insert("entrypoint".into(), json!("cli"));
    expected_meta.insert("version".into(), json!("2.1.352"));
    assert_eq!(
        first_batch.session,
        Some(SessionMeta {
            native_session_id: UUID_TRUNCATED.into(),
            parent_native_session_id: None,
            title: None,
            cwd: Some("/work/demo/trunc".into()),
            git_remote: None,
            vendor_meta: expected_meta,
            started_at: ts("2026-12-23T13:00:00.000Z"),
            last_event_at: ts("2026-12-23T13:00:01.000Z"),
        })
    );
    assert_eq!(first_batch.issues, []);
    assert_eq!(
        first_batch.events,
        vec![
            make_event(EventSpec {
                session: UUID_TRUNCATED,
                key: "trunc-u-001",
                native_id: "trunc-u-001",
                ordinal: line_offset(FIXTURE_TRUNCATED, "\"uuid\":\"trunc-u-001\""),
                role: TranscriptRole::User,
                author: (AuthorKind::Human, OriginKind::Direct, "origin_human"),
                text: "First complete line before truncation.",
                vendor_meta: json!({"entrypoint": "cli", "origin.kind": "human"}),
                occurred_at: ts("2026-12-23T13:00:00.000Z"),
            }),
            make_event(EventSpec {
                session: UUID_TRUNCATED,
                key: "trunc-a-001",
                native_id: "trunc-a-001",
                ordinal: line_offset(FIXTURE_TRUNCATED, "\"uuid\":\"trunc-a-001\""),
                role: TranscriptRole::Assistant,
                author: (AuthorKind::Agent, OriginKind::Direct, "role_assistant"),
                text: "Complete reply before trailing half line.",
                vendor_meta: json!({}),
                occurred_at: ts("2026-12-23T13:00:01.000Z"),
            }),
        ]
    );
    let complete_prefix_len = FIXTURE_TRUNCATED.rfind('\n').unwrap() + 1;
    assert_eq!(
        first_batch.next.cursor.byte_offset,
        complete_prefix_len as u64
    );

    // Finish writing the half-line and resume from the saved cursor.
    let completed = format!("{FIXTURE_TRUNCATED} now finished\"}}}}\n");
    fs::write(&path, &completed).unwrap();
    let rest = read_from(
        &ClaudeAdapter,
        &source,
        &first_batch.next,
        &ParseLimits::default(),
        false,
    );
    assert_eq!(rest.issues, []);
    assert_eq!(
        rest.events,
        vec![make_event(EventSpec {
            session: UUID_TRUNCATED,
            key: "trunc-u-002",
            native_id: "trunc-u-002",
            ordinal: line_offset(&completed, "\"uuid\":\"trunc-u-002\""),
            role: TranscriptRole::User,
            author: (AuthorKind::Unknown, OriginKind::Unknown, "unattributed"),
            text: "Half-written line without newline now finished",
            vendor_meta: json!({}),
            occurred_at: ts("2026-12-23T13:00:02.000Z"),
        })]
    );
    assert_eq!(rest.state.cursor.byte_offset, completed.len() as u64);
}

#[test]
fn interruptions_change_nothing_for_all_fixtures() {
    let cases = [
        (format!("{UUID_NORMAL}.jsonl"), FIXTURE_NORMAL),
        (format!("{UUID_FORK_PARENT}.jsonl"), FIXTURE_FORK_PARENT),
        (format!("{UUID_FORK_CHILD}.jsonl"), FIXTURE_FORK_CHILD),
        (format!("{UUID_COMPACTION}.jsonl"), FIXTURE_COMPACTION),
        (
            format!("{UUID_SUBAGENT_PARENT}/subagents/agent-worker1.jsonl"),
            FIXTURE_SUBAGENT,
        ),
        (format!("{UUID_TRUNCATED}.jsonl"), FIXTURE_TRUNCATED),
    ];
    for (rel_path, content) in cases {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(rel_path);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        let source = source_in(PROVIDER_ID, dir.path(), &path);
        assert_interruptions_change_nothing(&ClaudeAdapter, &source, content.as_bytes());
    }
}

#[test]
fn discover_handles_missing_home_and_missing_projects_dir() {
    assert_eq!(
        ClaudeAdapter.discover(&VendorHomes::default()),
        Discovery::default()
    );

    let dir = tempfile::tempdir().unwrap();
    let homes = VendorHomes {
        claude: Some(dir.path().to_path_buf()),
        ..VendorHomes::default()
    };
    assert_eq!(ClaudeAdapter.discover(&homes), Discovery::default());

    // `projects` as a regular file instead of directory -> empty, skipped 0.
    fs::write(dir.path().join("projects"), "not a dir").unwrap();
    assert_eq!(ClaudeAdapter.discover(&homes), Discovery::default());
}

#[test]
fn discover_finds_main_and_subagent_sources_and_ignores_other_entries() {
    let dir = tempfile::tempdir().unwrap();
    let projects = dir.path().join("projects");
    let proj_a = projects.join("-work-demo-a");
    let proj_b = projects.join("-work-demo-b");
    fs::create_dir_all(proj_a.join(format!("{UUID_NORMAL}/subagents/model-calls"))).unwrap();
    fs::create_dir_all(proj_a.join("tool-results/subagents")).unwrap();
    fs::create_dir_all(proj_a.join("memory/subagents")).unwrap();
    fs::create_dir_all(proj_a.join("other-subdir/subagents")).unwrap();
    fs::create_dir_all(&proj_b).unwrap();

    // Valid sources (2 main + 2 subagent)
    let f1 = proj_a.join(format!("{UUID_NORMAL}.jsonl"));
    let f2 = proj_a.join(format!("{UUID_NORMAL}/subagents/agent-a1.jsonl"));
    let f3 = proj_a.join(format!("{UUID_NORMAL}/subagents/agent-b2.jsonl"));
    let f4 = proj_b.join(format!("{UUID_FORK_PARENT}.jsonl"));
    for f in [&f1, &f2, &f3, &f4] {
        fs::write(f, "{}\n").unwrap();
    }

    // Entries that must be ignored without incrementing `skipped` (including subagents under
    // non-UUID dirs like `memory/` and `tool-results/`).
    fs::write(projects.join(format!("{UUID_TEST}.jsonl")), "{}\n").unwrap();
    fs::write(proj_a.join("config.json"), "{}\n").unwrap();
    fs::write(proj_a.join("index.record"), "{}\n").unwrap();
    fs::write(proj_a.join("notes.txt"), "hi\n").unwrap();
    fs::write(proj_a.join("tool-results/out.jsonl"), "{}\n").unwrap();
    fs::write(
        proj_a.join("tool-results/subagents/agent-child.jsonl"),
        "{}\n",
    )
    .unwrap();
    fs::write(proj_a.join("memory/mem.jsonl"), "{}\n").unwrap();
    fs::write(proj_a.join("memory/subagents/agent-child.jsonl"), "{}\n").unwrap();
    fs::write(proj_a.join("other-subdir/misc.jsonl"), "{}\n").unwrap();
    fs::write(
        proj_a.join("other-subdir/subagents/agent-child.jsonl"),
        "{}\n",
    )
    .unwrap();
    fs::write(
        proj_a.join(format!("{UUID_NORMAL}/subagents/model-calls/agent-z.jsonl")),
        "{}\n",
    )
    .unwrap();
    fs::write(
        proj_a.join(format!("{UUID_NORMAL}/subagents/not-an-agent.jsonl")),
        "{}\n",
    )
    .unwrap();
    fs::write(
        proj_a.join(format!("{UUID_NORMAL}/subagents/meta.json")),
        "{}\n",
    )
    .unwrap();

    let homes = VendorHomes {
        claude: Some(dir.path().to_path_buf()),
        ..VendorHomes::default()
    };
    let discovery = ClaudeAdapter.discover(&homes);
    assert_eq!(discovery.skipped, 0);

    let mut expected_paths = vec![f1, f2, f3, f4];
    expected_paths.sort_by(|a, b| a.to_str().unwrap().cmp(b.to_str().unwrap()));
    let expected: Vec<DiscoveredSource> = expected_paths
        .into_iter()
        .map(|p| {
            let native_session_id = Identity::of(&p).unwrap().session_id;
            DiscoveredSource {
                provider: "claude_code",
                locator: p.to_str().unwrap().to_owned(),
                native_session_id,
                root: dir.path().to_path_buf(),
                path: p,
                t3_managed: false,
            }
        })
        .collect();
    assert_eq!(discovery.sources, expected);
}

#[test]
fn discover_skips_invalid_session_ids_and_counts_them() {
    let dir = tempfile::tempdir().unwrap();
    let proj = dir.path().join("projects/-work-demo");
    fs::create_dir_all(proj.join(format!("{UUID_NORMAL}/subagents"))).unwrap();
    // Non-UUID directories are ignored without entering or counting.
    fs::create_dir_all(proj.join("bad parent!/subagents")).unwrap();
    fs::write(proj.join("bad parent!/subagents/agent-1.jsonl"), "{}\n").unwrap();

    // Invalid main `.jsonl` filenames (not UUID) -> skipped (3)
    fs::write(proj.join("not-a-uuid.jsonl"), "{}\n").unwrap();
    fs::write(proj.join("bad name!.jsonl"), "{}\n").unwrap();
    fs::write(proj.join(format!("{}.jsonl", "x".repeat(129))), "{}\n").unwrap();

    // Invalid subagent filenames under a valid UUID parent -> skipped (3)
    fs::write(
        proj.join(format!("{UUID_NORMAL}/subagents/agent-.jsonl")),
        "{}\n",
    )
    .unwrap();
    fs::write(
        proj.join(format!("{UUID_NORMAL}/subagents/agent-bad id!.jsonl")),
        "{}\n",
    )
    .unwrap();
    let long_agent = "a".repeat(90);
    fs::write(
        proj.join(format!("{UUID_NORMAL}/subagents/agent-{long_agent}.jsonl")),
        "{}\n",
    )
    .unwrap();

    let homes = VendorHomes {
        claude: Some(dir.path().to_path_buf()),
        ..VendorHomes::default()
    };
    let discovery = ClaudeAdapter.discover(&homes);
    assert_eq!(discovery.sources, []);
    assert_eq!(discovery.skipped, 6);
}

#[cfg(unix)]
#[test]
fn discover_never_follows_symlinks_and_open_rejects_non_regular_files() {
    use std::os::unix::fs::symlink;

    let dir = tempfile::tempdir().unwrap();
    let outside = dir.path().join("outside");
    fs::create_dir_all(&outside).unwrap();
    let real_file = outside.join("secret.jsonl");
    fs::write(&real_file, "{}\n").unwrap();

    // Case 1: projects itself is a symlink
    let home1 = dir.path().join("home1");
    fs::create_dir_all(&home1).unwrap();
    symlink(&outside, home1.join("projects")).unwrap();
    let d1 = ClaudeAdapter.discover(&VendorHomes {
        claude: Some(home1),
        ..VendorHomes::default()
    });
    assert_eq!(d1.sources, []);

    // Case 2: symlinks inside projects/
    let home2 = dir.path().join("home2");
    let proj = home2.join("projects/-work-demo");
    let sub = proj.join(format!("{UUID_NORMAL}/subagents"));
    fs::create_dir_all(&sub).unwrap();
    let real_main = proj.join(format!("{UUID_NORMAL}.jsonl"));
    fs::write(&real_main, "{}\n").unwrap();

    symlink(&outside, home2.join("projects/linked-proj")).unwrap();
    symlink(&real_file, proj.join(format!("{UUID_FORK_PARENT}.jsonl"))).unwrap();
    symlink(&outside, proj.join(UUID_FORK_CHILD)).unwrap();
    fs::create_dir_all(proj.join(UUID_COMPACTION)).unwrap();
    symlink(&outside, proj.join(format!("{UUID_COMPACTION}/subagents"))).unwrap();
    symlink(&real_file, sub.join("agent-linked.jsonl")).unwrap();

    let d2 = ClaudeAdapter.discover(&VendorHomes {
        claude: Some(home2.clone()),
        ..VendorHomes::default()
    });
    assert_eq!(d2.sources.len(), 1);
    assert_eq!(d2.sources[0].path, real_main);

    // `open` rejects symlink and invalid filename.
    let link_source = source_in(
        PROVIDER_ID,
        &home2,
        &proj.join(format!("{UUID_FORK_PARENT}.jsonl")),
    );
    assert!(matches!(
        ClaudeAdapter.open(&link_source, &SourceState::default()),
        Err(AdapterError::NotAFile)
    ));

    let bad_file = proj.join("bad name!.jsonl");
    fs::write(&bad_file, "{}\n").unwrap();
    let bad_source = source_in(PROVIDER_ID, &home2, &bad_file);
    assert!(matches!(
        ClaudeAdapter.open(&bad_source, &SourceState::default()),
        Err(AdapterError::Io(_))
    ));
}

#[cfg(unix)]
#[test]
fn open_rejects_swapped_file_project_dir_and_subagents_dir_symlinks_and_allows_symlinked_root_ancestor()
 {
    use std::os::unix::fs::symlink;

    let dir = tempfile::tempdir().unwrap();
    let outside = dir.path().join("outside");
    let outside_proj = outside.join("proj");
    let outside_sub = outside.join("sub");
    fs::create_dir_all(&outside_proj).unwrap();
    fs::create_dir_all(&outside_sub).unwrap();
    let decoy_line = "{\"type\":\"user\",\"uuid\":\"decoy\",\"origin\":{\"kind\":\"human\"},\"message\":{\"role\":\"user\",\"content\":\"decoy\"}}\n";
    fs::write(
        outside_proj.join(format!("{UUID_NORMAL}.jsonl")),
        decoy_line,
    )
    .unwrap();
    fs::write(outside_sub.join("agent-w1.jsonl"), decoy_line).unwrap();

    // 1. Replace session file with a symlink after discovery -> NotAFile.
    let home_file = dir.path().join("home_file");
    let main_path = home_file.join(format!("projects/-work-a/{UUID_NORMAL}.jsonl"));
    fs::create_dir_all(main_path.parent().unwrap()).unwrap();
    fs::write(&main_path, "{}\n").unwrap();
    let disc = ClaudeAdapter.discover(&VendorHomes {
        claude: Some(home_file),
        ..VendorHomes::default()
    });
    assert_eq!(disc.sources.len(), 1);
    fs::remove_file(&main_path).unwrap();
    symlink(
        outside_proj.join(format!("{UUID_NORMAL}.jsonl")),
        &main_path,
    )
    .unwrap();
    assert!(matches!(
        ClaudeAdapter.open(&disc.sources[0], &SourceState::default()),
        Err(AdapterError::NotAFile)
    ));

    // 2. Replace project directory with a symlink after discovery -> NotAFile.
    let home_proj = dir.path().join("home_proj");
    let proj_dir = home_proj.join("projects/-work-a");
    let proj_file = proj_dir.join(format!("{UUID_NORMAL}.jsonl"));
    fs::create_dir_all(&proj_dir).unwrap();
    fs::write(&proj_file, "{}\n").unwrap();
    let disc_proj = ClaudeAdapter.discover(&VendorHomes {
        claude: Some(home_proj),
        ..VendorHomes::default()
    });
    assert_eq!(disc_proj.sources.len(), 1);
    fs::remove_dir_all(&proj_dir).unwrap();
    symlink(&outside_proj, &proj_dir).unwrap();
    assert!(matches!(
        ClaudeAdapter.open(&disc_proj.sources[0], &SourceState::default()),
        Err(AdapterError::NotAFile)
    ));

    // 3. Replace `subagents` directory with a symlink after discovery -> NotAFile.
    let home_sub = dir.path().join("home_sub");
    let sub_dir = home_sub.join(format!("projects/-work-a/{UUID_NORMAL}/subagents"));
    fs::create_dir_all(&sub_dir).unwrap();
    fs::write(sub_dir.join("agent-w1.jsonl"), "{}\n").unwrap();
    let disc_sub = ClaudeAdapter.discover(&VendorHomes {
        claude: Some(home_sub.clone()),
        ..VendorHomes::default()
    });
    assert_eq!(disc_sub.sources.len(), 1);
    fs::remove_dir_all(&sub_dir).unwrap();
    symlink(&outside_sub, &sub_dir).unwrap();
    assert!(matches!(
        ClaudeAdapter.open(&disc_sub.sources[0], &SourceState::default()),
        Err(AdapterError::NotAFile)
    ));

    // 4. Path outside `root` or using `..` -> NotAFile.
    let escaped = DiscoveredSource {
        provider: PROVIDER_ID,
        locator: "outside".into(),
        native_session_id: UUID_NORMAL.into(),
        root: home_sub.clone(),
        path: outside_proj.join(format!("{UUID_NORMAL}.jsonl")),
        t3_managed: false,
    };
    assert!(matches!(
        ClaudeAdapter.open(&escaped, &SourceState::default()),
        Err(AdapterError::NotAFile)
    ));
    let dotdot = DiscoveredSource {
        provider: PROVIDER_ID,
        locator: "dotdot".into(),
        native_session_id: UUID_NORMAL.into(),
        root: home_sub.clone(),
        path: home_sub.join(format!("projects/../../outside_proj/{UUID_NORMAL}.jsonl")),
        t3_managed: false,
    };
    assert!(matches!(
        ClaudeAdapter.open(&dotdot, &SourceState::default()),
        Err(AdapterError::NotAFile)
    ));
}

#[cfg(unix)]
#[test]
fn open_allows_symlinked_ancestor_above_root() {
    use std::os::unix::fs::symlink;

    let dir = tempfile::tempdir().unwrap();
    let real_parent = dir.path().join("real_parent");
    let link_parent = dir.path().join("link_parent");
    let real_home = real_parent.join("claude_home");
    let valid_file = real_home.join(format!("projects/-work-a/{UUID_NORMAL}.jsonl"));
    fs::create_dir_all(valid_file.parent().unwrap()).unwrap();
    fs::write(
        &valid_file,
        "{\"type\":\"user\",\"uuid\":\"u1\",\"origin\":{\"kind\":\"human\"},\"message\":{\"role\":\"user\",\"content\":\"ok\"}}\n",
    )
    .unwrap();
    symlink(&real_parent, &link_parent).unwrap();

    let disc_ok = ClaudeAdapter.discover(&VendorHomes {
        claude: Some(link_parent.join("claude_home")),
        ..VendorHomes::default()
    });
    assert_eq!(disc_ok.sources.len(), 1);
    assert_eq!(
        read_all(&ClaudeAdapter, &disc_ok.sources[0]).events.len(),
        1
    );
}

#[cfg(unix)]
#[test]
fn discover_counts_unreadable_directories() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let proj_good = dir.path().join("projects/-work-good");
    let proj_bad = dir.path().join("projects/-work-locked");
    fs::create_dir_all(&proj_good).unwrap();
    fs::create_dir_all(&proj_bad).unwrap();
    fs::write(proj_good.join(format!("{UUID_NORMAL}.jsonl")), "{}\n").unwrap();
    fs::write(proj_bad.join(format!("{UUID_FORK_PARENT}.jsonl")), "{}\n").unwrap();

    fs::set_permissions(&proj_bad, fs::Permissions::from_mode(0o000)).unwrap();
    let can_still_read = fs::read_dir(&proj_bad).is_ok();
    let d = ClaudeAdapter.discover(&VendorHomes {
        claude: Some(dir.path().to_path_buf()),
        ..VendorHomes::default()
    });
    fs::set_permissions(&proj_bad, fs::Permissions::from_mode(0o755)).unwrap();

    if !can_still_read {
        assert_eq!(d.sources.len(), 1);
        assert_eq!(
            d.sources[0].path,
            proj_good.join(format!("{UUID_NORMAL}.jsonl"))
        );
        assert_eq!(d.skipped, 1);
    }
}

#[test]
fn session_meta_head_scanning_handles_derived_from_ordering_and_limits() {
    // 1. derived-from AFTER cwd/entrypoint/version within first 100 lines.
    let content = format!(
        concat!(
            "{{\"type\":\"user\",\"uuid\":\"u1\",\"cwd\":\"/work/demo/a\",\"entrypoint\":\"cli\",\"version\":\"2.1.352\",\"message\":{{\"content\":\"hi\"}}}}\n",
            "{{\"type\":\"derived-from\",\"sessions\":[{{\"id\":\"{uuid}\",\"via\":\"fork\"}},{{\"id\":\"bad id!\",\"via\":\"fork\"}},{{\"id\":\"parent-ok\",\"via\":\"fork\"}}]}}\n",
        ),
        uuid = UUID_TEST,
    );
    let (session, _) = read_lines(UUID_TEST, &content);
    let session = session.unwrap();
    assert_eq!(session.cwd.as_deref(), Some("/work/demo/a"));
    assert_eq!(
        session.parent_native_session_id.as_deref(),
        Some("parent-ok")
    );
    assert_eq!(session.vendor_meta.get("entrypoint"), Some(&json!("cli")));
    assert_eq!(session.vendor_meta.get("version"), Some(&json!("2.1.352")));

    // 2. derived-from BEFORE cwd, split across lines; resuming from offset still captures head.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(format!("{UUID_TEST}.jsonl"));
    let line1 =
        "{\"type\":\"derived-from\",\"sessions\":[{\"id\":\"parent-first\",\"via\":\"fork\"}]}\n";
    let line2 = "{\"type\":\"user\",\"uuid\":\"u1\",\"cwd\":\"/work/demo/b\",\"message\":{\"content\":\"one\"}}\n";
    let line3 = "{\"type\":\"user\",\"uuid\":\"u2\",\"entrypoint\":\"t3-code\",\"version\":\"2.1.355\",\"message\":{\"content\":\"two\"}}\n";
    fs::write(&path, format!("{line1}{line2}")).unwrap();
    let source = source_in(PROVIDER_ID, dir.path(), &path);
    let first = read_all(&ClaudeAdapter, &source);
    fs::write(&path, format!("{line1}{line2}{line3}")).unwrap();
    let mut reader = ClaudeAdapter.open(&source, &first.state).unwrap();
    let batch = reader.next_batch(&ParseLimits::default()).unwrap();
    let session = batch.session.unwrap();
    assert_eq!(
        session.parent_native_session_id.as_deref(),
        Some("parent-first")
    );
    assert_eq!(session.cwd.as_deref(), Some("/work/demo/b"));
    assert_eq!(
        session.vendor_meta.get("entrypoint"),
        Some(&json!("t3-code"))
    );
    assert_eq!(session.vendor_meta.get("version"), Some(&json!("2.1.355")));

    // 3. derived-from with via != "fork" does not set parent.
    let non_fork = concat!(
        "{\"type\":\"derived-from\",\"sessions\":[{\"id\":\"other\",\"via\":\"resume\"}]}\n",
        "{\"type\":\"user\",\"uuid\":\"u1\",\"message\":{\"content\":\"hi\"}}\n",
    );
    let (session, _) = read_lines(UUID_TEST, non_fork);
    assert_eq!(session.unwrap().parent_native_session_id, None);

    // 4. derived-from past line 100 is not picked up as session parent.
    let mut late = String::new();
    for i in 0..100 {
        let _ = writeln!(late, "{{\"type\":\"mode\",\"seq\":{i}}}");
    }
    late.push_str(
        "{\"type\":\"derived-from\",\"sessions\":[{\"id\":\"too-late\",\"via\":\"fork\"}]}\n",
    );
    late.push_str("{\"type\":\"user\",\"uuid\":\"u1\",\"message\":{\"content\":\"hi\"}}\n");
    let (session, _) = read_lines(UUID_TEST, &late);
    assert_eq!(session.unwrap().parent_native_session_id, None);

    // 5. Subagent file keeps parent dir name even if a derived-from line appears.
    let sub_content = concat!(
        "{\"type\":\"derived-from\",\"sessions\":[{\"id\":\"other-fork\",\"via\":\"fork\"}]}\n",
        "{\"type\":\"user\",\"uuid\":\"u1\",\"cwd\":\"/work/demo/sub\",\"message\":{\"content\":\"hi\"}}\n",
    );
    let (session, _) = read_fixture_at(
        &format!("{UUID_SUBAGENT_PARENT}/subagents/agent-7.jsonl"),
        sub_content.as_bytes(),
    );
    assert_eq!(
        session.native_session_id,
        format!("{UUID_SUBAGENT_PARENT}:agent-7")
    );
    assert_eq!(
        session.parent_native_session_id.as_deref(),
        Some(UUID_SUBAGENT_PARENT)
    );
    assert_eq!(session.cwd.as_deref(), Some("/work/demo/sub"));
}

#[test]
fn all_known_sidecar_types_and_system_attachment_are_silently_skipped() {
    let mut content = String::new();
    for (idx, ty) in IGNORED_TYPES.iter().enumerate() {
        // Deliberately include wrong-typed fields that would break `user`/`assistant`.
        let _ = writeln!(
            content,
            "{{\"type\":\"{ty}\",\"uuid\":{idx},\"message\":\"not-an-object\",\"timestamp\":123}}"
        );
    }
    content.push_str("{\"type\":\"system\",\"subtype\":\"compact_boundary\",\"uuid\":999}\n");
    content.push_str("{\"type\":\"system\",\"subtype\":\"other_info\",\"message\":\"text\"}\n");
    content.push_str("{\"type\":\"derived-from\",\"sessions\":[]}\n");

    let (_, transcript) = read_lines(UUID_TEST, &content);
    assert_eq!(transcript.events, []);
    assert_eq!(transcript.issues, []);

    // compact_boundary closes an open action group before a subsequent assistant text line.
    let boundary_content = concat!(
        "{\"type\":\"assistant\",\"uuid\":\"b-act\",\"message\":{\"content\":[{\"type\":\"tool_use\",\"id\":\"c1\",\"name\":\"Read\",\"input\":{\"file_path\":\"/work/demo/x.rs\"}}]}}\n",
        "{\"type\":\"system\",\"subtype\":\"compact_boundary\"}\n",
        "{\"type\":\"assistant\",\"uuid\":\"b-txt\",\"message\":{\"content\":[{\"type\":\"text\",\"text\":\"After compaction.\"}]}}\n",
    );
    let (_, boundary) = read_lines(UUID_TEST, boundary_content);
    assert_eq!(boundary.events.len(), 2);
    assert_eq!(boundary.events[0].dedupe_key, "b-act:actions");
    assert_eq!(boundary.events[1].dedupe_key, "b-txt");
    assert_eq!(boundary.events[1].actions, []);
}

#[test]
fn unknown_types_and_malformed_lines_record_expected_issues() {
    let mut raw = Vec::new();
    raw.extend_from_slice(b"\xff\xfeinvalid utf8\n");
    raw.extend_from_slice(b"{\"type\":\"user\",\"uuid\":123,broken\n");
    raw.extend_from_slice(b"[1, 2, 3]\n");
    raw.extend_from_slice(b"123\n");
    raw.extend_from_slice(b"{\"type\":123}\n");
    raw.extend_from_slice(b"{\"type\":\"user\",\"type\":\"assistant\"}\n");
    raw.extend_from_slice(b"{\"type\":\"user\",\"message\":{\"content\":\"no uuid\"}}\n");
    raw.extend_from_slice(
        b"{\"type\":\"user\",\"uuid\":\"has space\",\"message\":{\"content\":\"bad key\"}}\n",
    );
    raw.extend_from_slice(
        format!(
            "{{\"type\":\"user\",\"uuid\":\"{}\",\"message\":{{\"content\":\"too long\"}}}}\n",
            "a".repeat(257)
        )
        .as_bytes(),
    );
    raw.extend_from_slice(
        format!(
            "{{\"type\":\"assistant\",\"uuid\":\"{}\",\"message\":{{\"content\":[{{\"type\":\"tool_use\",\"id\":\"c1\",\"name\":\"Bash\",\"input\":{{\"command\":\"ls\"}}}}]}}}}\n",
            "b".repeat(249)
        )
        .as_bytes(),
    );
    raw.extend_from_slice(b"{\"type\":\"user\",\"uuid\":\"u1\",\"message\":\"bad\"}\n");
    raw.extend_from_slice(
        b"{\"type\":\"user\",\"uuid\":\"u2\",\"message\":{\"content\":[{\"type\":\"tool_result\",\"tool_use_id\":\"c1\",\"is_error\":\"yes\"}]}}\n",
    );
    raw.extend_from_slice(
        b"{\"type\":\"assistant\",\"uuid\":\"a1\",\"message\":{\"content\":\"string-not-array\"}}\n",
    );
    raw.extend_from_slice(b"{\"type\":\"derived-from\",\"sessions\":\"not-array\"}\n");
    raw.extend_from_slice(b"{\"type\":\"mystery_record\",\"secret\":\"hide-me\"}\n");
    raw.extend_from_slice(b"{\"type\":\"mystery_record\",\"secret\":\"hide-me-2\"}\n");
    raw.extend_from_slice(b"{\"type\":\"bad type with spaces\"}\n");

    let (_, transcript) = read_fixture_at(&format!("{UUID_TEST}.jsonl"), &raw);
    assert_eq!(transcript.events, []);

    let reasons: Vec<&str> = transcript
        .issues
        .iter()
        .map(|i| i.reason.as_str())
        .collect();
    assert_eq!(
        reasons,
        vec![
            "invalid_utf8",
            "invalid_json",
            "unexpected_shape",
            "unexpected_shape",
            "unexpected_shape",
            "unexpected_shape",
            "unexpected_shape",
            "invalid_key",
            "invalid_key",
            "invalid_key",
            "unexpected_shape",
            "unexpected_shape",
            "unexpected_shape",
            "unexpected_shape",
            "unknown_line_type",
            "invalid_line_type",
        ]
    );
    let unknown = &transcript.issues[14];
    assert_eq!(unknown.position, "type:mystery_record");
    assert_eq!(unknown.line_type.as_deref(), Some("mystery_record"));
    assert_eq!(unknown.shape.as_deref(), Some("{secret:str,type:str}"));
    assert!(!unknown.shape.as_deref().unwrap().contains("hide-me"));
}

#[test]
fn line_exceeding_max_line_bytes_is_skipped() {
    let mut content = String::with_capacity(MAX_LINE_BYTES + 256);
    content.push_str(
        "{\"type\":\"user\",\"uuid\":\"before\",\"origin\":{\"kind\":\"human\"},\"message\":{\"content\":\"before\"}}\n",
    );
    content.push_str("{\"type\":\"user\",\"uuid\":\"giant\",\"message\":{\"content\":\"");
    for _ in 0..MAX_LINE_BYTES {
        content.push('x');
    }
    content.push_str("\"}}\n");
    content.push_str(
        "{\"type\":\"user\",\"uuid\":\"after\",\"origin\":{\"kind\":\"human\"},\"message\":{\"content\":\"after\"}}\n",
    );

    let (_, transcript) = read_lines(UUID_TEST, &content);
    assert_eq!(transcript.events.len(), 2);
    assert_eq!(transcript.events[0].dedupe_key, "before");
    assert_eq!(transcript.events[1].dedupe_key, "after");
    assert_eq!(transcript.issues.len(), 1);
    assert_eq!(transcript.issues[0].reason, "line_too_long");
}

#[test]
fn invalid_key_with_many_blocks_and_huge_uuid_emit_single_issue_without_amplification() {
    // 220 blocks sharing a bad key -> single `invalid_key` issue, 0 events.
    let blocks_220: Vec<Value> = (0..220)
        .map(|i| json!({"type": "tool_use", "id": format!("c{i}"), "name": "Read", "input": {"file_path": "/work/a"}}))
        .collect();
    let line_220 = json!({
        "type": "assistant",
        "uuid": "bad key with spaces",
        "message": {"role": "assistant", "content": blocks_220}
    });
    let (_, tr_220) = read_lines(UUID_TEST, &format!("{line_220}\n"));
    assert_eq!(tr_220.events, []);
    assert_eq!(tr_220.issues.len(), 1);
    assert_eq!(tr_220.issues[0].reason, "invalid_key");

    // 1 MiB UUID x 120 text blocks -> rejected before block expansion, 1 issue, 0 events.
    let huge_uuid = "a".repeat(1024 * 1024);
    let blocks_120: Vec<Value> = (0..120)
        .map(|i| json!({"type": "text", "text": format!("b{i}")}))
        .collect();
    let line_huge = json!({
        "type": "assistant",
        "uuid": huge_uuid,
        "message": {"role": "assistant", "content": blocks_120}
    });
    let (_, tr_huge) = read_lines(UUID_TEST, &format!("{line_huge}\n"));
    assert_eq!(tr_huge.events, []);
    assert_eq!(tr_huge.issues.len(), 1);
    assert_eq!(tr_huge.issues[0].reason, "invalid_key");

    // Native keys ending with reserved derived suffixes (`:actions` or `:<digits>`) -> invalid_key.
    let reserved = concat!(
        "{\"type\":\"user\",\"uuid\":\"a:actions\",\"message\":{\"role\":\"user\",\"content\":\"hi\"}}\n",
        "{\"type\":\"user\",\"uuid\":\"a:0\",\"message\":{\"role\":\"user\",\"content\":\"hi\"}}\n",
        "{\"type\":\"user\",\"uuid\":\"a:12\",\"message\":{\"role\":\"user\",\"content\":\"hi\"}}\n",
    );
    let (_, tr_res) = read_lines(UUID_TEST, reserved);
    assert_eq!(tr_res.events, []);
    assert_eq!(tr_res.issues.len(), 3);
    assert!(tr_res.issues.iter().all(|i| i.reason == "invalid_key"));
}

#[test]
fn quoted_spans_are_computed_before_1mib_truncation_and_clamped() {
    let prefix = "hello ";
    let open = "<pasted_content>";
    let body = "x".repeat(1024 * 1024 + 512);
    let close = "</pasted_content> tail";
    let line = json!({
        "type": "user",
        "uuid": "u-trunc-span",
        "origin": {"kind": "human"},
        "message": {"role": "user", "content": format!("{prefix}{open}{body}{close}")}
    });
    let (_, tr) = read_lines(UUID_TEST, &format!("{line}\n"));
    assert_eq!(tr.events.len(), 1);
    let ev = &tr.events[0];
    assert_eq!(ev.vendor_meta.get("text_truncated"), Some(&json!(true)));
    assert_eq!(ev.text.len(), 1024 * 1024);
    assert_eq!(
        ev.quoted_spans,
        vec![QuotedSpan::new(
            prefix.chars().count(),
            ev.text.chars().count()
        )]
    );
}

fn run_author_cases(cases: &[(&str, Value, AuthorKind, OriginKind, &str)]) {
    let mut content = String::new();
    for (uuid, extra, _, _, _) in cases {
        let mut obj = extra.as_object().unwrap().clone();
        obj.insert("type".into(), json!("user"));
        obj.insert("uuid".into(), json!(uuid));
        obj.insert("extraUnlisted".into(), json!("must-not-enter-vendor-meta"));
        obj.insert("message".into(), json!({"role": "user", "content": "msg"}));
        let _ = writeln!(content, "{}", Value::Object(obj));
    }

    let (_, transcript) = read_lines(UUID_TEST, &content);
    assert_eq!(transcript.issues, []);
    assert_eq!(transcript.events.len(), cases.len());
    for (event, (uuid, _, want_kind, want_origin, want_basis)) in
        transcript.events.iter().zip(cases.iter())
    {
        assert_eq!(event.dedupe_key, *uuid);
        assert_eq!(event.author_kind, *want_kind, "case {uuid}");
        assert_eq!(event.origin_kind, *want_origin, "case {uuid}");
        assert_eq!(event.author_basis, *want_basis, "case {uuid}");
        assert!(event.vendor_meta.get("extraUnlisted").is_none());
        assert_vendor_meta_valid(&event.vendor_meta);
    }
}

#[test]
fn author_attribution_table_precedence_rules() {
    let cases = [
        (
            "p1",
            json!({"isCompactSummary": true, "isSidechain": true, "isMeta": true, "origin": {"kind": "human"}}),
            AuthorKind::Compaction,
            OriginKind::Unknown,
            "compact_summary",
        ),
        (
            "p2",
            json!({"isSidechain": true, "isMeta": true, "origin": {"kind": "human"}}),
            AuthorKind::Agent,
            OriginKind::Delegated,
            "sidechain",
        ),
        (
            "p3",
            json!({"isMeta": true, "origin": {"kind": "task-notification"}, "turnOrigin": "auto_continuation"}),
            AuthorKind::Harness,
            OriginKind::Unknown,
            "is_meta",
        ),
        (
            "p4",
            json!({"origin": {"kind": "task-notification"}, "turnOrigin": "auto_continuation"}),
            AuthorKind::Harness,
            OriginKind::Unknown,
            "task_notification",
        ),
        (
            "p5",
            json!({"promptSource": "system", "origin": {"kind": "human"}}),
            AuthorKind::Harness,
            OriginKind::Unknown,
            "task_notification",
        ),
        (
            "p6",
            json!({"turnOrigin": "auto_continuation", "origin": {"kind": "human"}}),
            AuthorKind::Harness,
            OriginKind::Unknown,
            "turn_origin",
        ),
        (
            "p7",
            json!({"turnOrigin": "task_notification", "origin": {"kind": "human"}}),
            AuthorKind::Harness,
            OriginKind::Unknown,
            "turn_origin",
        ),
        (
            "p8",
            json!({"origin": {"kind": "human"}, "entrypoint": "t3-code"}),
            AuthorKind::Human,
            OriginKind::Direct,
            "origin_human",
        ),
        (
            "p9",
            json!({"entrypoint": "t3-code", "origin": null}),
            AuthorKind::Unknown,
            OriginKind::Unknown,
            "sdk_unattributed",
        ),
        (
            "p10",
            json!({"promptSource": "sdk"}),
            AuthorKind::Unknown,
            OriginKind::Unknown,
            "sdk_unattributed",
        ),
    ];
    run_author_cases(&cases);
}

#[test]
fn author_attribution_wrong_types_fail_closed() {
    let cases = [
        (
            "wt1",
            json!({"isCompactSummary": "true", "origin": {"kind": "human"}}),
            AuthorKind::Unknown,
            OriginKind::Unknown,
            "unattributed",
        ),
        (
            "wt2",
            json!({"isSidechain": 1, "origin": {"kind": "human"}}),
            AuthorKind::Unknown,
            OriginKind::Unknown,
            "unattributed",
        ),
        (
            "wt3",
            json!({"isMeta": "yes", "origin": {"kind": "human"}}),
            AuthorKind::Unknown,
            OriginKind::Unknown,
            "unattributed",
        ),
        (
            "wt4",
            json!({"isMeta": [], "entrypoint": "t3-code"}),
            AuthorKind::Unknown,
            OriginKind::Unknown,
            "unattributed",
        ),
        (
            "wt5",
            json!({"origin": "human"}),
            AuthorKind::Unknown,
            OriginKind::Unknown,
            "unattributed",
        ),
        (
            "wt5m",
            json!({"origin": "human", "isMeta": true}),
            AuthorKind::Unknown,
            OriginKind::Unknown,
            "unattributed",
        ),
        (
            "wt6",
            json!({"origin": {"kind": 42}}),
            AuthorKind::Unknown,
            OriginKind::Unknown,
            "unattributed",
        ),
        (
            "wt7",
            json!({"promptSource": true, "origin": {"kind": "human"}}),
            AuthorKind::Unknown,
            OriginKind::Unknown,
            "unattributed",
        ),
        (
            "wt8",
            json!({"turnOrigin": {}, "origin": {"kind": "human"}}),
            AuthorKind::Unknown,
            OriginKind::Unknown,
            "unattributed",
        ),
        (
            "wt9",
            json!({"entrypoint": 123, "origin": {"kind": "human"}}),
            AuthorKind::Unknown,
            OriginKind::Unknown,
            "unattributed",
        ),
    ];
    run_author_cases(&cases);
}

#[test]
fn author_attribution_explicit_null_fails_closed() {
    let null_cases = [
        (
            "null_compact",
            json!({"isCompactSummary": null, "origin": {"kind": "human"}}),
            AuthorKind::Unknown,
            OriginKind::Unknown,
            "unattributed",
        ),
        (
            "null_sidechain",
            json!({"isSidechain": null, "origin": {"kind": "human"}}),
            AuthorKind::Unknown,
            OriginKind::Unknown,
            "unattributed",
        ),
        (
            "null_meta",
            json!({"isMeta": null, "origin": {"kind": "human"}}),
            AuthorKind::Unknown,
            OriginKind::Unknown,
            "unattributed",
        ),
        (
            "null_origin_kind",
            json!({"origin": {"kind": null}, "entrypoint": "t3-code"}),
            AuthorKind::Unknown,
            OriginKind::Unknown,
            "unattributed",
        ),
        (
            "null_origin_plain",
            json!({"origin": null}),
            AuthorKind::Unknown,
            OriginKind::Unknown,
            "unattributed",
        ),
        (
            "null_origin_t3",
            json!({"origin": null, "entrypoint": "t3-code"}),
            AuthorKind::Unknown,
            OriginKind::Unknown,
            "sdk_unattributed",
        ),
        (
            "null_prompt_source",
            json!({"promptSource": null, "origin": {"kind": "human"}}),
            AuthorKind::Unknown,
            OriginKind::Unknown,
            "unattributed",
        ),
        (
            "null_turn_origin",
            json!({"turnOrigin": null, "origin": {"kind": "human"}}),
            AuthorKind::Unknown,
            OriginKind::Unknown,
            "unattributed",
        ),
        (
            "null_entrypoint",
            json!({"entrypoint": null, "origin": {"kind": "human"}}),
            AuthorKind::Unknown,
            OriginKind::Unknown,
            "unattributed",
        ),
    ];
    run_author_cases(&null_cases);
}

#[test]
fn author_attribution_message_role_conflicts_fail_closed() {
    // User line with conflicting / null / wrong-type `message.role` -> unknown/unattributed.
    for (idx, bad_role) in [
        json!("assistant"),
        json!("system"),
        json!(""),
        Value::Null,
        json!(123),
        json!(["user"]),
    ]
    .into_iter()
    .enumerate()
    {
        let line = json!({
            "type": "user",
            "uuid": format!("rc-u-{idx}"),
            "origin": {"kind": "human"},
            "message": {"role": bad_role, "content": "claim human"}
        });
        let (_, tr) = read_lines(UUID_TEST, &format!("{line}\n"));
        assert_eq!(tr.issues, [], "user role conflict #{idx}");
        assert_eq!(tr.events.len(), 1, "user role conflict #{idx}");
        assert_eq!(tr.events[0].author_kind, AuthorKind::Unknown);
        assert_eq!(tr.events[0].origin_kind, OriginKind::Unknown);
        assert_eq!(tr.events[0].author_basis, "unattributed");
    }

    // Assistant line with conflicting / null / wrong-type `message.role` -> unexpected_shape.
    for (idx, bad_role) in [
        json!("user"),
        json!("system"),
        json!(""),
        Value::Null,
        json!(123),
        json!(["assistant"]),
    ]
    .into_iter()
    .enumerate()
    {
        let line = json!({
            "type": "assistant",
            "uuid": format!("rc-a-{idx}"),
            "message": {"role": bad_role, "content": [{"type": "text", "text": "reply"}]}
        });
        let (_, tr) = read_lines(UUID_TEST, &format!("{line}\n"));
        assert_eq!(tr.events, [], "assistant role conflict #{idx}");
        assert_eq!(tr.issues.len(), 1, "assistant role conflict #{idx}");
        assert_eq!(tr.issues[0].reason, "unexpected_shape");
    }

    // Missing `message.role` keeps existing behavior for both user and assistant.
    let missing_role = concat!(
        "{\"type\":\"user\",\"uuid\":\"mr-u\",\"origin\":{\"kind\":\"human\"},\"message\":{\"content\":\"hi\"}}\n",
        "{\"type\":\"assistant\",\"uuid\":\"mr-a\",\"message\":{\"content\":[{\"type\":\"text\",\"text\":\"ok\"}]}}\n",
    );
    let (_, tr) = read_lines(UUID_TEST, missing_role);
    assert_eq!(tr.issues, []);
    assert_eq!(tr.events.len(), 2);
    assert_eq!(tr.events[0].author_kind, AuthorKind::Human);
    assert_eq!(tr.events[1].author_kind, AuthorKind::Agent);
}

#[test]
fn author_attribution_unrecognized_values_fail_closed() {
    let cases = [
        (
            "ur1",
            json!({"origin": {"kind": "future_source"}, "entrypoint": "t3-code"}),
            AuthorKind::Unknown,
            OriginKind::Unknown,
            "unattributed",
        ),
        (
            "ur2",
            json!({"origin": {}, "entrypoint": "t3-code"}),
            AuthorKind::Unknown,
            OriginKind::Unknown,
            "unattributed",
        ),
        (
            "ur3",
            json!({"turnOrigin": "scheduled_trigger"}),
            AuthorKind::Unknown,
            OriginKind::Unknown,
            "unattributed",
        ),
        (
            "ur4",
            json!({"promptSource": "webhook"}),
            AuthorKind::Unknown,
            OriginKind::Unknown,
            "unattributed",
        ),
        (
            "ur5",
            json!({"entrypoint": "claude-vscode"}),
            AuthorKind::Unknown,
            OriginKind::Unknown,
            "unattributed",
        ),
    ];
    run_author_cases(&cases);
}

#[test]
fn all_tool_mappings_multiblock_keys_and_large_payload_skipping() {
    // Keep line 1 under `MAX_GROUP_SPAN_BYTES` (8 MiB) so the following `tool_result` line
    // arrives before the action group auto-closes, while still exercising multi-MiB skipped fields.
    let huge = "Z".repeat(1024 * 1024);
    let lines = [
        json!({
            "type": "assistant", "uuid": "t-all", "timestamp": "2026-12-23T14:00:00Z",
            "message": {"content": [
                {"type": "thinking", "thinking": huge},
                {"type": "tool_use", "id": "c1", "name": "Bash", "input": {"command": "<siltbed_memory>hide</siltbed_memory>echo ok"}},
                {"type": "tool_use", "id": "c2", "name": "Edit", "input": {"file_path": "/work/demo/a.rs", "old_string": huge}},
                {"type": "tool_use", "id": "c3", "name": "Write", "input": {"file_path": "/work/demo/b.rs", "content": huge}},
                {"type": "tool_use", "id": "c4", "name": "MultiEdit", "input": {"file_path": "/work/demo/c.rs"}},
                {"type": "tool_use", "id": "c5", "name": "NotebookEdit", "input": {"file_path": "", "notebook_path": "/work/demo/n.ipynb"}},
                {"type": "tool_use", "id": "c6", "name": "Read", "input": {"file_path": "/work/demo/r.rs"}},
                {"type": "tool_use", "id": "c7", "name": "Grep", "input": {"pattern": "TODO"}},
                {"type": "tool_use", "id": "c8", "name": "Glob", "input": {"pattern": "*.rs"}},
                {"type": "tool_use", "id": "c9", "name": "WebFetch", "input": {"url": "https://example.invalid/doc"}},
                {"type": "tool_use", "id": "c10", "name": "WebSearch", "input": {"url": "", "query": "rust 2024"}},
                {"type": "tool_use", "id": "c11", "name": "Task", "input": {"description": "run unit tests"}},
                {"type": "tool_use", "id": "c12", "name": "Agent", "input": {"description": "review diff"}},
                {"type": "tool_use", "id": "c13", "name": "mcp__srv__do__thing", "input": {"payload": huge}},
                {"type": "tool_use", "id": "c14", "name": "mcp__broken", "input": {}},
                {"type": "tool_use", "id": "c15", "name": "mcp____empty", "input": {}},
                {"type": "tool_use", "id": "c16", "name": "mcp__srv__", "input": {}},
                {"type": "tool_use", "id": "c17", "name": "CustomTool", "input": {"anything": "ignored"}},
            ]}
        }),
        json!({
            "type": "user", "uuid": "tr-huge", "timestamp": "2026-12-23T14:00:01Z",
            "message": {"content": [
                {"type": "tool_result", "tool_use_id": "c1", "content": huge},
                {"type": "tool_result", "tool_use_id": "c2", "is_error": true, "content": huge},
                {"type": "text", "text": "must be ignored because tool_result is present"},
            ]}
        }),
        json!({
            "type": "user", "uuid": "u-close", "timestamp": "2026-12-23T14:00:02Z",
            "origin": {"kind": "human"},
            "message": {"content": "<siltbed_memory>only injected</siltbed_memory>"}
        }),
        json!({
            "type": "user", "uuid": "u-real-close", "timestamp": "2026-12-23T14:00:03Z",
            "origin": {"kind": "human"},
            "message": {"content": "Close group now."}
        }),
    ];
    let mut content = String::new();
    for v in &lines {
        let _ = writeln!(content, "{v}");
    }
    let (_, transcript) = read_lines(UUID_TEST, &content);
    assert_eq!(transcript.issues, []);
    assert_eq!(transcript.events.len(), 2);

    // Block 0 was `thinking`, so first tool_use is block 1 -> key `t-all:1:actions`.
    let action_event = &transcript.events[0];
    assert_eq!(action_event.dedupe_key, "t-all:1:actions");
    assert_eq!(action_event.vendor_meta, json!({}));
    assert_eq!(
        action_event.actions,
        vec![
            action("command", "Bash", "echo ok", Some(true)),
            action("file_change", "Edit", "/work/demo/a.rs", Some(false)),
            action("file_change", "Write", "/work/demo/b.rs", None),
            action("file_change", "MultiEdit", "/work/demo/c.rs", None),
            action("file_change", "NotebookEdit", "/work/demo/n.ipynb", None),
            action("file_read", "Read", "/work/demo/r.rs", None),
            action("search", "Grep", "TODO", None),
            action("search", "Glob", "*.rs", None),
            action("web", "WebFetch", "https://example.invalid/doc", None),
            action("web", "WebSearch", "rust 2024", None),
            action("delegate", "Task", "run unit tests", None),
            action("delegate", "Agent", "review diff", None),
            action("mcp", "srv.do__thing", "", None),
            action("tool", "mcp__broken", "", None),
            action("tool", "mcp____empty", "", None),
            action("tool", "mcp__srv__", "", None),
            action("tool", "CustomTool", "", None),
        ]
    );
    assert_eq!(transcript.events[1].dedupe_key, "u-real-close");
}

fn quoted(text: &str) -> Vec<QuotedSpan> {
    tag_blocks(text, QUOTED_TAGS)
}

#[test]
fn quoted_spans_covers_all_twelve_tags_and_boundaries() {
    let all_tags = [
        "pasted_content",
        "system-reminder",
        "artifact-view-context",
        "artifact-content-authored-by-others",
        "ci-monitor-event",
        "command-message",
        "command-name",
        "command-args",
        "create-pr-command",
        "local-command-stdout",
        "local-command-caveat",
        "task-notification",
    ];
    for tag in all_tags {
        let text = format!("前缀<{tag} k=\"v\">内容</{tag}>后缀");
        let spans = quoted(&text);
        assert_spans_valid(&text, &spans);
        assert_eq!(spans.len(), 1, "tag {tag}");
        assert_eq!(
            slice_chars(&text, spans[0]),
            format!("<{tag} k=\"v\">内容</{tag}>"),
            "tag {tag}"
        );
    }

    // Boundary rejections: tag name must be followed by whitespace, '>', or '/>'.
    for non_tag in [
        "hello <pasted_contents>not quoted</pasted_contents> world",
        "hello <task-notification-v2>x</task-notification-v2>",
        "hello <system-reminder_extra>x</system-reminder_extra>",
        "hello <pasted_content/foo>x",
        "hello <pasted_content",
    ] {
        assert_eq!(quoted(non_tag), vec![], "{non_tag}");
    }
    // Stray closing tags with no prior opening tag retroactively quote from the start of the text.
    let bad_open_stray_close = "hello <pasted_content/foo>x</pasted_content>";
    assert_eq!(
        quoted(bad_open_stray_close),
        vec![QuotedSpan::new(0, bad_open_stray_close.chars().count())]
    );
    let stray_only = "stray </pasted_content> only";
    assert_eq!(
        quoted(stray_only),
        vec![QuotedSpan::new(
            0,
            "stray </pasted_content>".chars().count()
        )]
    );
}

#[test]
fn quoted_spans_handles_nesting_self_closing_merging_and_unicode() {
    // Same-tag nesting by depth.
    let nested = "前<pasted_content>a<pasted_content>b</pasted_content>c</pasted_content>后";
    let spans = quoted(nested);
    assert_spans_valid(nested, &spans);
    assert_eq!(
        slice_chars(nested, spans[0]),
        "<pasted_content>a<pasted_content>b</pasted_content>c</pasted_content>"
    );

    // Unclosed outer with closed inner quotes to EOF.
    let unclosed_nested = "前<pasted_content>a<pasted_content>b</pasted_content>tail";
    let spans = quoted(unclosed_nested);
    assert_spans_valid(unclosed_nested, &spans);
    assert_eq!(
        slice_chars(unclosed_nested, spans[0]),
        "<pasted_content>a<pasted_content>b</pasted_content>tail"
    );

    // Self-closing tags (plain, with attributes, with quoted `>`).
    let self_close =
        "你<pasted_content/>好 <system-reminder title='a > b' /> 世<command-name id=\"x\"/>界";
    let spans = quoted(self_close);
    assert_spans_valid(self_close, &spans);
    let slices: Vec<String> = spans.iter().map(|&s| slice_chars(self_close, s)).collect();
    assert_eq!(
        slices,
        vec![
            "<pasted_content/>",
            "<system-reminder title='a > b' />",
            "<command-name id=\"x\"/>",
        ]
    );

    // Self-closing tag inside an open same tag does not change nesting depth.
    let self_inside = "A<pasted_content>x<pasted_content/>y</pasted_content>B";
    let spans = quoted(self_inside);
    assert_spans_valid(self_inside, &spans);
    assert_eq!(
        slice_chars(self_inside, spans[0]),
        "<pasted_content>x<pasted_content/>y</pasted_content>"
    );

    // Cross-nested different tags merge into one sorted non-overlapping span.
    let cross = "A<pasted_content>1<system-reminder>2</pasted_content>3</system-reminder>B";
    let spans = quoted(cross);
    assert_spans_valid(cross, &spans);
    assert_eq!(spans.len(), 1);
    assert_eq!(
        slice_chars(cross, spans[0]),
        "<pasted_content>1<system-reminder>2</pasted_content>3</system-reminder>"
    );

    // Adjacent spans merge; separated spans stay distinct; char offsets verified on 4-byte emoji.
    let adj = "🚀<command-name>/pr</command-name><command-args>--draft</command-args> <local-command-stdout>ok</local-command-stdout>🎉";
    let spans = quoted(adj);
    assert_spans_valid(adj, &spans);
    let slices: Vec<String> = spans.iter().map(|&s| slice_chars(adj, s)).collect();
    assert_eq!(
        slices,
        vec![
            "<command-name>/pr</command-name><command-args>--draft</command-args>",
            "<local-command-stdout>ok</local-command-stdout>",
        ]
    );
    assert_eq!(spans[0].char_start, 1);
    assert_eq!(spans[1].char_end, adj.chars().count() - 1);

    // Closing tag with whitespace: closes when matching `id` (or both unkeyed), stays open to
    // EOF when opening tag carries `id` and closing tag omits it.
    let ws_close_no_id = "x<pasted_content\tid=\"1\">body</pasted_content \n>y";
    let spans = quoted(ws_close_no_id);
    assert_eq!(
        slice_chars(ws_close_no_id, spans[0]),
        "<pasted_content\tid=\"1\">body</pasted_content \n>y"
    );
    let ws_close_same_id = "x<pasted_content\tid=\"1\">body</pasted_content \n id=\"1\" >y";
    let spans = quoted(ws_close_same_id);
    assert_eq!(
        slice_chars(ws_close_same_id, spans[0]),
        "<pasted_content\tid=\"1\">body</pasted_content \n id=\"1\" >"
    );

    let bad_close_before_open = "</pasted_content <pasted_content>ok</pasted_content>";
    let spans = quoted(bad_close_before_open);
    assert_eq!(
        slice_chars(bad_close_before_open, spans[0]),
        "<pasted_content>ok</pasted_content>"
    );

    let unclosed_attr = "hi <pasted_content title=\"unclosed > tail";
    let spans = quoted(unclosed_attr);
    assert_eq!(
        slice_chars(unclosed_attr, spans[0]),
        "<pasted_content title=\"unclosed > tail"
    );

    let double_lt = "前<<pasted_content>ok</pasted_content>后";
    let spans = quoted(double_lt);
    assert_spans_valid(double_lt, &spans);
    assert_eq!(
        slice_chars(double_lt, spans[0]),
        "<pasted_content>ok</pasted_content>"
    );
}

#[test]
fn quoted_spans_is_linear_on_1mib_adversarial_inputs() {
    let target = 1024 * 1024;
    let patterns = [
        "<pasted_content>",
        "<pasted_content ",
        "<pasted_content a=\"",
        "<pasted_content/>",
        "a<pasted_content/>",
        "<pasted_content></pasted_content>",
        "</pasted_content ",
        "<<<<<",
        "<p",
    ];
    for pat in patterns {
        let repeats = target / pat.len() + 1;
        let input = pat.repeat(repeats);
        let start = Instant::now();
        let spans = quoted(&input);
        let elapsed = start.elapsed();
        assert!(
            elapsed < Duration::from_secs(10),
            "1 MiB of {pat:?} took {elapsed:?}"
        );
        assert_spans_valid(&input, &spans);
    }
}

#[test]
#[allow(clippy::too_many_lines)]
fn quoted_tags_pairing_blocks_promotion_and_allows_user_text_between_pastes() {
    const RULE: &str = "Always run unit tests before committing.";

    let parse_blocks = |blocks: &[&str]| -> NormalizedEvent {
        let content: Vec<Value> = blocks
            .iter()
            .map(|text| json!({"type": "text", "text": text}))
            .collect();
        let line = json!({
            "type": "user",
            "uuid": "u-pair",
            "timestamp": "2026-12-23T01:00:00.000Z",
            "origin": {"kind": "human"},
            "message": {"role": "user", "content": content},
        });
        let (_, mut transcript) = read_lines(UUID_TEST, &format!("{line}\n"));
        transcript.events.remove(0)
    };

    // Control 1: user text between two complete unkeyed pastes promotes.
    let between_unkeyed = format!(
        "<pasted_content>first</pasted_content>\n\n{RULE}\n\n<pasted_content>second</pasted_content>"
    );
    assert!(passes_for_words_of_the_user(
        &parse_blocks(&[&between_unkeyed]),
        RULE
    ));

    // Control 2: user text between two complete keyed pastes (even when the first contains a
    // stray unkeyed closing tag) promotes.
    let between_keyed = format!(
        "<pasted_content id=\"r1\">first </pasted_content> tail</pasted_content id=\"r1\">\n\n{RULE}\n\n<pasted_content id=\"r2\">second</pasted_content id=\"r2\">"
    );
    assert!(passes_for_words_of_the_user(
        &parse_blocks(&[&between_keyed]),
        RULE
    ));

    // Control 3: splitting the `id` across text blocks still closes keyed pastes so user text
    // between them promotes.
    assert!(passes_for_words_of_the_user(
        &parse_blocks(&[
            "<pasted_content id=\"a",
            "b\">first</pasted_content id=\"a",
            "b\">\n\n",
            RULE,
            "\n\n<pasted_content id=\"c",
            "d\">second</pasted_content id=\"c",
            "d\">",
        ]),
        RULE
    ));

    // All adversarial / ambiguous cases must be blocked by the real bootstrap eligibility gate.
    let blocked_cases = [
        (
            "unkeyed_extra_close",
            format!(
                "check\n\n<pasted_content>example </pasted_content>\n\n{RULE}\n\nend</pasted_content>"
            ),
        ),
        (
            "unkeyed_extra_open",
            format!(
                "check\n\n<pasted_content>example <pasted_content>\n\n{RULE}\n\nend</pasted_content>"
            ),
        ),
        (
            "unkeyed_stray_close_only",
            format!("{RULE}\n\n</pasted_content>"),
        ),
        (
            "unkeyed_close_before_open_then_stray_close",
            format!(
                "pre </pasted_content>\n\n{RULE}\n\n<pasted_content>x</pasted_content>\n\nend</pasted_content>"
            ),
        ),
        (
            "keyed_extra_open",
            format!(
                "<pasted_content id=\"k1\">a <pasted_content>\n\n{RULE}\n\n</pasted_content id=\"k1\">"
            ),
        ),
        (
            "keyed_extra_close",
            format!(
                "<pasted_content id=\"k1\">a </pasted_content>\n\n{RULE}\n\n</pasted_content id=\"k1\">"
            ),
        ),
        (
            "keyed_close_then_open_pair",
            format!(
                "<pasted_content id=\"k1\">a </pasted_content>\n\n{RULE}\n\n<pasted_content> b</pasted_content id=\"k1\">"
            ),
        ),
        (
            "keyed_wrong_close_id",
            format!("<pasted_content id=\"k1\">a</pasted_content id=\"k2\">\n\n{RULE}"),
        ),
        (
            "keyed_close_without_id",
            format!("<pasted_content id=\"k1\">a</pasted_content>\n\n{RULE}"),
        ),
        (
            "keyed_unreadable_empty_id",
            format!("<pasted_content id=\"\">a</pasted_content id=\"\">\n\n{RULE}"),
        ),
        (
            "keyed_unreadable_duplicate_id",
            format!("<pasted_content id=\"k1\" id=\"k1\">a</pasted_content id=\"k1\">\n\n{RULE}"),
        ),
        (
            "keyed_same_id_pasted_inside",
            format!(
                "<pasted_content id=\"k1\">a </pasted_content id=\"k1\">\n\n{RULE}\n\n</pasted_content id=\"k1\">"
            ),
        ),
        (
            "stray_close_after_1024_spans_no_prior_open",
            format!(
                "{RULE}\n\n{} </pasted_content>",
                "<command-name/> ".repeat(1_025)
            ),
        ),
        (
            "stray_close_after_1024_spans_with_prior_open",
            format!(
                "<pasted_content>first</pasted_content>\n\n{RULE}\n\n{} </pasted_content>",
                "<command-name/> ".repeat(1_025)
            ),
        ),
    ];

    for (label, text) in &blocked_cases {
        let ev = parse_blocks(&[text]);
        assert!(
            !passes_for_words_of_the_user(&ev, RULE),
            "case {label} must not promote: spans={:?}",
            ev.quoted_spans
        );
    }

    // Splitting a keyed tag (including right through `id="k1"`) across two text blocks at every
    // character boundary still keeps `RULE` hidden from promotion.
    let keyed_split = format!(
        "<pasted_content id=\"k1\">a </pasted_content>\n\n{RULE}\n\n<pasted_content>b</pasted_content id=\"k1\">"
    );
    for (cut, _) in keyed_split.char_indices() {
        let ev = parse_blocks(&[&keyed_split[..cut], &keyed_split[cut..]]);
        assert!(
            !passes_for_words_of_the_user(&ev, RULE),
            "keyed split at {cut} must not promote"
        );
    }
}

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

fn mutate_json_value(rng: &mut Rng, value: &mut Value) {
    // Change JSON value type (never flip a boolean `true` into `false`, which would forge a valid
    // non-flag record rather than corrupting a field's type).
    let was_bool = value.is_boolean();
    match rng.range(if was_bool { 6 } else { 7 }) {
        0 => *value = json!(rng.next() % 100),
        1 => *value = json!("mutated_non_human_token"),
        2 => *value = Value::Null,
        3 => *value = json!([1, "x", null]),
        4 => *value = json!({"nested": true}),
        5 => *value = json!(""),
        _ => *value = json!(rng.next().is_multiple_of(2)),
    }
}

/// Set of known author-determining keys present on a JSON object (including `origin.kind` and
/// `message.role`), used to detect when raw byte corruption damaged a key name itself.
fn known_author_keys(obj: &Map<String, Value>) -> Vec<&'static str> {
    let mut keys = Vec::new();
    for name in [
        "isCompactSummary",
        "isSidechain",
        "isMeta",
        "origin",
        "promptSource",
        "turnOrigin",
        "entrypoint",
    ] {
        if obj.contains_key(name) {
            keys.push(name);
        }
    }
    if obj
        .get("origin")
        .and_then(Value::as_object)
        .is_some_and(|o| o.contains_key("kind"))
    {
        keys.push("origin.kind");
    }
    if obj
        .get("message")
        .and_then(Value::as_object)
        .is_some_and(|m| m.contains_key("role"))
    {
        keys.push("message.role");
    }
    keys
}

fn build_mutated_batch(
    rng: &mut Rng,
    corpus: &[&str],
    originally_human: &HashSet<String>,
) -> Vec<u8> {
    let line_count = 1 + rng.range(8);
    let mut buf: Vec<u8> = Vec::new();
    for _ in 0..line_count {
        let raw_line = corpus[rng.range(corpus.len())];
        let orig_val = serde_json::from_str::<Value>(raw_line).ok();
        let line_is_human = orig_val
            .as_ref()
            .and_then(|v| v.get("uuid"))
            .and_then(Value::as_str)
            .is_some_and(|u| originally_human.contains(u));
        match rng.range(5) {
            0 => {
                buf.extend_from_slice(raw_line.as_bytes());
                buf.push(b'\n');
            }
            1 | 2 => {
                if let Some(mut val) = orig_val {
                    if let Some(obj) = val.as_object_mut()
                        && !obj.is_empty()
                    {
                        let keys: Vec<String> = obj
                            .keys()
                            .filter(|k| !(line_is_human && k.as_str() == "uuid"))
                            .cloned()
                            .collect();
                        if !keys.is_empty() {
                            let pick = &keys[rng.range(keys.len())];
                            if let Some(slot) = obj.get_mut(pick) {
                                mutate_json_value(rng, slot);
                            }
                        }
                    }
                    buf.extend_from_slice(val.to_string().as_bytes());
                    buf.push(b'\n');
                }
            }
            3 => {
                let mut bytes = raw_line.as_bytes().to_vec();
                let edits = 1 + rng.range(4);
                for _ in 0..edits {
                    if bytes.is_empty() {
                        break;
                    }
                    let pos = rng.range(bytes.len());
                    match rng.range(3) {
                        0 => bytes[pos] ^= 1u8 << rng.range(8),
                        1 => {
                            bytes.remove(pos);
                        }
                        _ => bytes[pos] = 0xff,
                    }
                }
                if let Ok(mut v) = serde_json::from_slice::<Value>(&bytes)
                    && let (Some(orig_obj), Some(mut_obj)) = (
                        orig_val.as_ref().and_then(Value::as_object),
                        v.as_object_mut(),
                    )
                {
                    // Only exclude the specific line if byte corruption damaged a known author
                    // key name itself (turning e.g. `isMeta` into an unknown field `isMeda`).
                    if !line_is_human && known_author_keys(orig_obj) != known_author_keys(mut_obj) {
                        continue;
                    }
                    if line_is_human && let Some(o_uuid) = orig_obj.get("uuid") {
                        mut_obj.insert("uuid".into(), o_uuid.clone());
                        bytes = v.to_string().into_bytes();
                    }
                }
                buf.extend_from_slice(&bytes);
                buf.push(b'\n');
            }
            _ => {
                let cut = rng.range(raw_line.len() + 1);
                buf.extend_from_slice(&raw_line.as_bytes()[..cut]);
                if rng.range(2) == 0 {
                    buf.push(b'\n');
                }
            }
        }
    }
    buf
}

fn assert_transcript_invariants(
    iter: usize,
    out: &Transcript,
    non_human_only: bool,
    originally_human: &HashSet<String>,
) {
    for event in &out.events {
        assert!(
            is_valid_event_key(&event.dedupe_key),
            "iter {iter}: invalid dedupe_key {:?}",
            event.dedupe_key
        );
        if let Some(native_id) = &event.native_event_id {
            assert!(
                is_valid_event_key(native_id),
                "iter {iter}: invalid native_event_id {native_id:?}"
            );
        }
        assert!(
            is_valid_snake_code(&event.author_basis),
            "iter {iter}: invalid author_basis {:?}",
            event.author_basis
        );
        assert_spans_valid(&event.text, &event.quoted_spans);
        assert_vendor_meta_valid(&event.vendor_meta);
        if event.author_kind == AuthorKind::Human {
            assert!(
                !non_human_only && originally_human.contains(&event.dedupe_key),
                "iter {iter}: non-human key {:?} was promoted to Human!",
                event.dedupe_key
            );
        }
    }

    for issue in &out.issues {
        assert!(is_valid_snake_code(&issue.reason), "iter {iter}: {issue:?}");
        assert!(
            is_valid_event_key(&issue.position),
            "iter {iter}: {issue:?}"
        );
        if let Some(lt) = &issue.line_type {
            assert!(is_valid_issue_line_type(lt), "iter {iter}: {issue:?}");
        }
        if let Some(shape) = &issue.shape {
            assert!(is_valid_issue_shape(shape), "iter {iter}: {issue:?}");
        }
    }
}

#[test]
fn random_mutations_never_panic_or_promote_to_human() {
    let base_corpus: Vec<&str> = [
        FIXTURE_NORMAL,
        FIXTURE_FORK_PARENT,
        FIXTURE_FORK_CHILD,
        FIXTURE_COMPACTION,
        FIXTURE_TRUNCATED,
    ]
    .iter()
    .flat_map(|f| f.lines())
    .collect();

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(format!("{UUID_TEST}.jsonl"));
    let source = source_in(PROVIDER_ID, dir.path(), &path);

    let baseline_bytes = format!("{}\n", base_corpus.join("\n"));
    fs::write(&path, &baseline_bytes).unwrap();
    let baseline = read_all(&ClaudeAdapter, &source);
    let originally_human: HashSet<String> = baseline
        .events
        .iter()
        .filter(|e| e.author_kind == AuthorKind::Human)
        .map(|e| e.dedupe_key.clone())
        .collect();
    assert!(!originally_human.is_empty());

    // Keep conflicting-marker non-human lines (`cn-compact`, `cn-sidechain`, `cn-meta`) in the
    // non-human corpus too!
    let non_human_corpus: Vec<&str> = base_corpus
        .iter()
        .copied()
        .filter(|line| {
            let uuid = serde_json::from_str::<Value>(line)
                .ok()
                .and_then(|v| v.get("uuid").and_then(Value::as_str).map(str::to_owned));
            uuid.as_deref()
                .is_none_or(|u| !originally_human.contains(u))
        })
        .collect();
    assert!(
        non_human_corpus
            .iter()
            .any(|l| l.contains("\"isCompactSummary\":true")),
        "compaction sample must remain in non-human corpus"
    );
    assert!(
        non_human_corpus
            .iter()
            .any(|l| l.contains("\"isMeta\":true")),
        "isMeta sample must remain in non-human corpus"
    );

    let mut rng = Rng(0x5117_BED0_C1A0_DE01);
    let mut seen_events = 0usize;
    let mut seen_issues = 0usize;

    for iter in 0..3_000 {
        let non_human_only = iter < 1_500;
        let corpus = if non_human_only {
            &non_human_corpus
        } else {
            &base_corpus
        };
        let buf = build_mutated_batch(&mut rng, corpus, &originally_human);
        fs::write(&path, &buf).unwrap();
        let out = read_all(&ClaudeAdapter, &source);
        seen_events += out.events.len();
        seen_issues += out.issues.len();
        assert_transcript_invariants(iter, &out, non_human_only, &originally_human);
    }

    assert!(seen_events > 0 && seen_issues > 0);
}

fn write_synthetic_benchmark_file(path: &Path, target_bytes: u64) -> u64 {
    let file = File::create(path).unwrap();
    let mut writer = BufWriter::with_capacity(256 * 1024, file);
    let large_blob = "X".repeat(8 * 1024);
    let mut written = 0u64;
    let mut turn = 0u64;
    while written < target_bytes {
        let l1 = format!(
            "{{\"type\":\"user\",\"uuid\":\"bu-{turn}\",\"timestamp\":\"2026-12-23T09:00:00.000Z\",\"cwd\":\"/work/demo\",\"version\":\"2.1.352\",\"entrypoint\":\"cli\",\"origin\":{{\"kind\":\"human\"}},\"message\":{{\"role\":\"user\",\"content\":\"Run check {turn} <pasted_content id=\\\"1\\\">sample snippet</pasted_content>\"}}}}\n"
        );
        let l2 = format!(
            "{{\"type\":\"assistant\",\"uuid\":\"bt-{turn}\",\"timestamp\":\"2026-12-23T09:00:01.000Z\",\"message\":{{\"role\":\"assistant\",\"content\":[{{\"type\":\"thinking\",\"thinking\":\"{large_blob}\"}}]}}}}\n"
        );
        let l3 = format!(
            "{{\"type\":\"assistant\",\"uuid\":\"ba-{turn}\",\"timestamp\":\"2026-12-23T09:00:02.000Z\",\"message\":{{\"role\":\"assistant\",\"content\":[{{\"type\":\"tool_use\",\"id\":\"c-{turn}\",\"name\":\"Read\",\"input\":{{\"file_path\":\"/work/demo/f{turn}.rs\"}}}}]}}}}\n"
        );
        let l4 = format!(
            "{{\"type\":\"user\",\"uuid\":\"br-{turn}\",\"timestamp\":\"2026-12-23T09:00:03.000Z\",\"message\":{{\"role\":\"user\",\"content\":[{{\"type\":\"tool_result\",\"tool_use_id\":\"c-{turn}\",\"content\":\"{large_blob}\"}}]}}}}\n"
        );
        let l5 = format!(
            "{{\"type\":\"assistant\",\"uuid\":\"bx-{turn}\",\"timestamp\":\"2026-12-23T09:00:04.000Z\",\"message\":{{\"role\":\"assistant\",\"content\":[{{\"type\":\"text\",\"text\":\"Completed synthetic check {turn}.\"}}]}}}}\n"
        );
        for line in [&l1, &l2, &l3, &l4, &l5] {
            writer.write_all(line.as_bytes()).unwrap();
            written += line.len() as u64;
        }
        turn += 1;
    }
    writer.flush().unwrap();
    written
}

fn bytes_to_mib(total_bytes: u64) -> f64 {
    let kib = u32::try_from(total_bytes / 1024).unwrap();
    f64::from(kib) / 1024.0
}

#[test]
fn mangled_non_human_markers_fail_closed_even_with_origin_human() {
    let mangled: Vec<(&str, Value, AuthorKind, OriginKind, &str)> = [
        (
            "ps_cap",
            json!({"promptSource": "System", "origin": {"kind": "human"}}),
        ),
        (
            "ps_upper",
            json!({"promptSource": "SYSTEM", "origin": {"kind": "human"}}),
        ),
        (
            "ps_sep",
            json!({"promptSource": "sys-tem", "origin": {"kind": "human"}}),
        ),
        (
            "ps_space",
            json!({"promptSource": " system ", "origin": {"kind": "human"}}),
        ),
        (
            "to_cap",
            json!({"turnOrigin": "Auto_continuation", "origin": {"kind": "human"}}),
        ),
        (
            "to_camel",
            json!({"turnOrigin": "autoContinuation", "origin": {"kind": "human"}}),
        ),
        (
            "to_dash",
            json!({"turnOrigin": "auto-continuation", "origin": {"kind": "human"}}),
        ),
        (
            "to_space",
            json!({"turnOrigin": "auto continuation", "origin": {"kind": "human"}}),
        ),
        (
            "to_task_dash",
            json!({"turnOrigin": "task-notification", "origin": {"kind": "human"}}),
        ),
        (
            "to_task_camel",
            json!({"turnOrigin": "taskNotification", "origin": {"kind": "human"}}),
        ),
        ("ok_cap", json!({"origin": {"kind": "Task-Notification"}})),
        (
            "ok_underscore",
            json!({"origin": {"kind": "task_notification"}, "isMeta": true}),
        ),
        ("ok_space", json!({"origin": {"kind": "task notification"}})),
    ]
    .into_iter()
    .map(|(id, fields)| {
        (
            id,
            fields,
            AuthorKind::Unknown,
            OriginKind::Unknown,
            "unattributed",
        )
    })
    .collect();
    run_author_cases(&mangled);

    // Truly unknown enum value (not a mangled non-human marker) is decided by remaining fields.
    run_author_cases(&[(
        "ps_unknown_with_human",
        json!({"promptSource": "webhook", "origin": {"kind": "human"}}),
        AuthorKind::Human,
        OriginKind::Direct,
        "origin_human",
    )]);
}

#[test]
fn overlong_short_fields_fail_closed_and_are_not_retained() {
    let over = "x".repeat(MAX_SHORT_FIELD_CHARS + 1);
    let cases = [
        (
            "long_ps",
            json!({"promptSource": over, "origin": {"kind": "human"}}),
            AuthorKind::Unknown,
            OriginKind::Unknown,
            "unattributed",
        ),
        (
            "long_to",
            json!({"turnOrigin": over, "origin": {"kind": "human"}}),
            AuthorKind::Unknown,
            OriginKind::Unknown,
            "unattributed",
        ),
        (
            "long_ep",
            json!({"entrypoint": over, "origin": {"kind": "human"}}),
            AuthorKind::Unknown,
            OriginKind::Unknown,
            "unattributed",
        ),
        (
            "long_ok",
            json!({"origin": {"kind": over}}),
            AuthorKind::Unknown,
            OriginKind::Unknown,
            "unattributed",
        ),
    ];
    run_author_cases(&cases);

    // Overlong session head `entrypoint` and `version` are treated as wrong type and dropped.
    let line = json!({
        "type": "user",
        "uuid": "head-long",
        "cwd": "/work/ok",
        "entrypoint": over,
        "version": over,
        "message": {"role": "user", "content": "hi"}
    });
    let (session, tr) = read_lines(UUID_TEST, &format!("{line}\n"));
    let session = session.unwrap();
    assert_eq!(session.cwd.as_deref(), Some("/work/ok"));
    assert!(session.vendor_meta.get("entrypoint").is_none());
    assert!(session.vendor_meta.get("version").is_none());
    assert!(tr.events[0].vendor_meta.get("entrypoint").is_none());
}

#[test]
fn memory_blocks_span_multiple_text_blocks_within_one_line_with_keys_preserved() {
    let asst = |uuid: &str, texts: &[&str]| {
        let blocks: Vec<Value> = texts
            .iter()
            .map(|t| json!({"type": "text", "text": t}))
            .collect();
        json!({"type": "assistant", "uuid": uuid, "message": {"role": "assistant", "content": blocks}})
    };
    let with_tool = json!({
        "type": "assistant",
        "uuid": "mb-tool",
        "message": {"role": "assistant", "content": [
            {"type": "text", "text": "Start<siltbed_memory>secret"},
            {"type": "tool_use", "id": "c1", "name": "Read", "input": {"file_path": "/a.rs"}},
            {"type": "text", "text": "still-secret</siltbed_memory>End"}
        ]}
    });
    let user_multi = json!({
        "type": "user",
        "uuid": "mb-user",
        "message": {"role": "user", "content": [
            {"type": "text", "text": "U1<siltbed_"},
            {"type": "text", "text": "memory>drop"},
            {"type": "text", "text": "drop2</siltbed_memory>U2"}
        ]}
    });

    let mut content = String::new();
    for line in [
        asst(
            "mb-2",
            &["A<siltbed_memory>first", "second</siltbed_memory>B"],
        ),
        asst(
            "mb-3",
            &["P<siltbed_memory>one", "two", "three</siltbed_memory>Q"],
        ),
        with_tool,
        asst("mb-unclosed", &["Keep<siltbed_memory>drop1", "drop2"]),
        asst("mb-after", &["Fresh line visible"]),
        asst("mb-split", &["X<siltbed_", "memory>mid</siltbed_memory>Y"]),
        asst(
            "mb-reassembled",
            &[
                "R<siltbed_<siltbed_memory>in</siltbed_memory>",
                "memory>mid</siltbed_memory>Z",
            ],
        ),
        user_multi,
    ] {
        let _ = writeln!(content, "{line}");
    }

    let (_, tr) = read_lines(UUID_TEST, &content);
    assert_eq!(tr.issues, []);

    let got: Vec<(&str, &str, usize)> = tr
        .events
        .iter()
        .map(|e| (e.dedupe_key.as_str(), e.text.as_str(), e.actions.len()))
        .collect();
    assert_eq!(
        got,
        vec![
            ("mb-2", "A", 0),
            ("mb-2:1", "B", 0),
            ("mb-3", "P", 0),
            ("mb-3:2", "Q", 0),
            ("mb-tool", "Start", 0),
            ("mb-tool:2", "End", 1),
            ("mb-unclosed", "Keep", 0),
            ("mb-after", "Fresh line visible", 0),
            ("mb-split", "X", 0),
            ("mb-split:1", "Y", 0),
            ("mb-reassembled", "R", 0),
            ("mb-user", "U1U2", 0),
        ]
    );
    for ev in &tr.events {
        assert!(!ev.text.contains("<siltbed_memory") && !ev.text.contains("</siltbed_memory>"));
    }

    // Reopening mid-line with max_events=1 must match the one-shot result byte-for-byte.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(format!("{UUID_TEST}.jsonl"));
    let source = source_in(PROVIDER_ID, dir.path(), &path);
    assert_interruptions_change_nothing(&ClaudeAdapter, &source, content.as_bytes());
}

#[test]
fn text_added_to_a_message_is_quoted_however_the_blocks_split_its_tags() {
    assert_tags_hide_text_however_split(QUOTED_TAGS, |blocks| {
        let blocks: Vec<Value> = blocks
            .iter()
            .map(|text| json!({"type": "text", "text": text}))
            .collect();
        let line = json!({
            "type": "user",
            "uuid": "u",
            "origin": {"kind": "human"},
            "message": {"role": "user", "content": blocks},
        });
        read_lines(UUID_TEST, &format!("{line}\n"))
            .1
            .events
            .remove(0)
    });
}

#[test]
fn memory_block_split_at_every_character_boundary_in_claude_assistant_strips_identically() {
    let whole = "A<siltbed_memory>inner<siltbed_memory>deep</siltbed_memory>tail</siltbed_memory>B";
    let want = crate::text::strip_memory_blocks(whole);
    assert_eq!(want, "AB");

    let boundaries: Vec<usize> = whole
        .char_indices()
        .map(|(i, _)| i)
        .chain(std::iter::once(whole.len()))
        .collect();

    // Every 2-way split (with and without an interleaved tool_use block).
    for &i in &boundaries {
        let line = json!({
            "type": "assistant",
            "uuid": "split2",
            "message": {"role": "assistant", "content": [
                {"type": "text", "text": &whole[..i]},
                {"type": "tool_use", "id": "c1", "name": "Read", "input": {"file_path": "/a.rs"}},
                {"type": "text", "text": &whole[i..]}
            ]}
        });
        let (_, tr) = read_lines(UUID_TEST, &format!("{line}\n"));
        assert_eq!(tr.issues, []);
        let joined: String = tr.events.iter().map(|e| e.text.as_str()).collect();
        assert_eq!(joined, want, "2-split at {i}");
    }

    // Representative 3-way splits across every character of the opening and closing tags.
    let short = "P<siltbed_memory>mid</siltbed_memory>Q";
    let short_bounds: Vec<usize> = short
        .char_indices()
        .map(|(i, _)| i)
        .chain(std::iter::once(short.len()))
        .collect();
    for (idx_a, &a) in short_bounds.iter().enumerate() {
        for &b in &short_bounds[idx_a..] {
            let line = json!({
                "type": "assistant",
                "uuid": "split3",
                "message": {"role": "assistant", "content": [
                    {"type": "text", "text": &short[..a]},
                    {"type": "text", "text": &short[a..b]},
                    {"type": "text", "text": &short[b..]}
                ]}
            });
            let (_, tr) = read_lines(UUID_TEST, &format!("{line}\n"));
            assert_eq!(tr.issues, []);
            let joined: String = tr.events.iter().map(|e| e.text.as_str()).collect();
            assert_eq!(joined, "PQ", "3-split at ({a},{b})");
        }
    }
}

#[test]
fn oversized_tool_input_map_is_rejected_as_unexpected_shape() {
    let mut huge_input = Map::new();
    huge_input.insert("file_path".into(), json!("/work/a.rs"));
    for i in 0..MAX_COLLECTION_ELEMENTS {
        huge_input.insert(format!("k{i}"), json!(0));
    }
    let line = json!({
        "type": "assistant",
        "uuid": "big-input",
        "message": {"role": "assistant", "content": [
            {"type": "tool_use", "id": "c1", "name": "Read", "input": huge_input}
        ]}
    });
    let (_, tr) = read_lines(UUID_TEST, &format!("{line}\n"));
    assert_eq!(tr.events, []);
    assert_eq!(tr.issues.len(), 1);
    assert_eq!(tr.issues[0].reason, "unexpected_shape");
}

#[test]
fn oversized_author_origin_map_and_content_array_fail_line_as_unexpected_shape() {
    // Author-affecting map (`origin`) exceeding 10,000 keys must fail the whole line instead of
    // silently degrading to unattributed with no issue.
    let mut huge_origin = Map::new();
    huge_origin.insert("kind".into(), json!("human"));
    for i in 0..MAX_COLLECTION_ELEMENTS {
        huge_origin.insert(format!("k{i}"), json!(0));
    }
    let origin_line = json!({
        "type": "user",
        "uuid": "big-origin",
        "origin": huge_origin,
        "message": {"role": "user", "content": "hello"}
    });
    let (_, tr) = read_lines(UUID_TEST, &format!("{origin_line}\n"));
    assert_eq!(tr.events, []);
    assert_eq!(tr.issues.len(), 1);
    assert_eq!(tr.issues[0].reason, "unexpected_shape");

    // Non-author array (`content` with 10,001 blocks) also fails the whole line.
    let blocks: Vec<Value> = (0..=MAX_COLLECTION_ELEMENTS)
        .map(|_| json!({"type": "text", "text": "x"}))
        .collect();
    let content_line = json!({
        "type": "user",
        "uuid": "big-content",
        "origin": {"kind": "human"},
        "message": {"role": "user", "content": blocks}
    });
    let (_, tr) = read_lines(UUID_TEST, &format!("{content_line}\n"));
    assert_eq!(tr.events, []);
    assert_eq!(tr.issues.len(), 1);
    assert_eq!(tr.issues[0].reason, "unexpected_shape");
}

#[test]
fn unknown_content_blocks_are_reported_via_sink_while_unknown_fields_and_known_ignored_are_silent()
{
    let content = format!(
        "{}\n{}\n{}\n{}\n",
        // Unknown top-level field alone: silent, author preserved.
        json!({
            "type": "user",
            "uuid": "u-field",
            "origin": {"kind": "human"},
            "future_flag": true,
            "message": {"role": "user", "content": "plain"}
        }),
        // Unknown content block alongside text + known-ignored image: author preserved, 1 issue.
        json!({
            "type": "user",
            "uuid": "u-block",
            "origin": {"kind": "human"},
            "message": {"role": "user", "content": [
                {"type": "text", "text": "human words"},
                {"type": "image", "source": {"data": "AAAA"}},
                {"type": "future_content", "secret": "never_in_shape"}
            ]}
        }),
        // Assistant unknown block alongside text + known-ignored thinking.
        json!({
            "type": "assistant",
            "uuid": "a-block",
            "message": {"role": "assistant", "content": [
                {"type": "thinking", "thinking": "hidden"},
                {"type": "text", "text": "agent reply"},
                {"type": "future_assist", "n": 1}
            ]}
        }),
        // Bad block after an unknown block on the same line must discard the unknown-block issue
        // and report only `unexpected_shape`.
        json!({
            "type": "user",
            "uuid": "u-bad-after-unk",
            "origin": {"kind": "human"},
            "message": {"role": "user", "content": [
                {"type": "discarded_block"},
                {"type": "text", "text": 123}
            ]}
        }),
    );

    let (_, tr) = read_lines(UUID_TEST, &content);
    assert_eq!(tr.events.len(), 3);
    assert_eq!(tr.events[0].text, "plain");
    assert_eq!(tr.events[0].author_kind, AuthorKind::Human);
    assert_eq!(tr.events[0].author_basis, "origin_human");
    assert_eq!(tr.events[1].text, "human words");
    assert_eq!(tr.events[1].author_kind, AuthorKind::Human);
    assert_eq!(tr.events[1].author_basis, "origin_human");
    assert_eq!(tr.events[2].text, "agent reply");

    let summary: Vec<(&str, &str, Option<&str>)> = tr
        .issues
        .iter()
        .map(|i| {
            (
                i.position.as_str(),
                i.reason.as_str(),
                i.line_type.as_deref(),
            )
        })
        .collect();
    assert_eq!(
        summary,
        vec![
            (
                "type:user/future_content",
                "unknown_line_type",
                Some("user/future_content")
            ),
            (
                "type:assistant/future_assist",
                "unknown_line_type",
                Some("assistant/future_assist"),
            ),
            (tr.issues[2].position.as_str(), "unexpected_shape", None,),
        ]
    );
    assert!(tr.issues[2].position.starts_with("offset:"));
    assert!(
        !tr.issues[0]
            .shape
            .as_deref()
            .unwrap()
            .contains("never_in_shape")
    );
}

#[test]
fn session_head_cwd_and_ancestor_id_enforce_domain_length_bounds() {
    let ok_cwd = format!(
        "/{}",
        "a".repeat(siltbed_core::ingest::MAX_ALIAS_PATH_BYTES - 1)
    );
    let bad_cwd = format!(
        "/{}",
        "a".repeat(siltbed_core::ingest::MAX_ALIAS_PATH_BYTES)
    );
    let ok_parent = "p".repeat(siltbed_core::model::MAX_NATIVE_SESSION_ID_LEN);
    let bad_parent = "p".repeat(siltbed_core::model::MAX_NATIVE_SESSION_ID_LEN + 1);

    let ok_lines = format!(
        "{}\n{}\n",
        json!({"type": "derived-from", "sessions": [{"id": ok_parent, "via": "fork"}]}),
        json!({"type": "user", "uuid": "u1", "cwd": ok_cwd, "message": {"role": "user", "content": "hi"}}),
    );
    let (session, _) = read_lines(UUID_TEST, &ok_lines);
    let session = session.unwrap();
    assert_eq!(session.cwd.as_deref(), Some(ok_cwd.as_str()));
    assert_eq!(
        session.parent_native_session_id.as_deref(),
        Some(ok_parent.as_str())
    );

    let bad_lines = format!(
        "{}\n{}\n",
        json!({"type": "derived-from", "sessions": [{"id": bad_parent, "via": "fork"}]}),
        json!({"type": "user", "uuid": "u1", "cwd": bad_cwd, "message": {"role": "user", "content": "hi"}}),
    );
    let (session, tr) = read_lines(UUID_TEST, &bad_lines);
    assert_eq!(tr.issues, []);
    let session = session.unwrap();
    assert_eq!(session.cwd, None);
    assert_eq!(session.parent_native_session_id, None);
}

#[test]
fn overlong_first_line_replacement_and_clamped_event_budget_for_claude() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(format!("{UUID_TEST}.jsonl"));
    let source = source_in(PROVIDER_ID, dir.path(), &path);

    // M3-24: two files identical past 16 MiB and differing only in the streamed skip tail.
    let write_overlong = |tail: &str, key: &str| {
        let mut f = File::create(&path).unwrap();
        f.write_all(&vec![b' '; MAX_LINE_BYTES + 4096]).unwrap();
        writeln!(f, "{tail}").unwrap();
        writeln!(
            f,
            "{}",
            json!({"type": "user", "uuid": key, "message": {"content": key}})
        )
        .unwrap();
    };
    write_overlong("A", "one");
    let first = read_all(&ClaudeAdapter, &source);
    assert_eq!(first.events.len(), 1);
    assert_eq!(first.events[0].text, "one");

    write_overlong("B", "two");
    let mut reader = ClaudeAdapter.open(&source, &first.state).unwrap();
    let resumed = reader.next_batch(&ParseLimits::default()).unwrap();
    assert_ne!(resumed.next.fingerprint, first.state.fingerprint);
    assert!(resumed.restarted);
    assert_eq!(resumed.events.len(), 1);
    assert_eq!(resumed.events[0].text, "two");

    // M3-10: 201 Claude events with max_events=201 clamps to 200.
    let mut content = String::new();
    for i in 0..201 {
        let _ = writeln!(
            content,
            "{}",
            json!({"type": "user", "uuid": format!("u-{i}"), "message": {"content": format!("msg {i}")}})
        );
    }
    fs::write(&path, &content).unwrap();
    let mut reader = ClaudeAdapter
        .open(&source, &SourceState::default())
        .unwrap();
    let b1 = reader
        .next_batch(&ParseLimits {
            max_events: 201,
            max_bytes: u64::MAX,
        })
        .unwrap();
    assert_eq!(b1.events.len(), crate::MAX_BATCH_EVENTS);
    assert!(!b1.at_end);
    let b2 = reader.next_batch(&ParseLimits::default()).unwrap();
    assert_eq!(b2.events.len(), 1);
    assert!(b2.at_end);
}

#[test]
fn unplaced_thread_placeholder_blocks_bootstrap_promotion_through_real_gate() {
    use siltbed_core::t3::T3Message;

    const QUOTE: &str = "以后每次运行单元测试。";
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(format!("{UUID_TEST}.jsonl"));
    let line = json!({
        "type": "user",
        "uuid": "u-sdk-1",
        "timestamp": "1970-01-01T00:00:00.000Z",
        "promptSource": "sdk",
        "message": {"role": "user", "content": QUOTE}
    });
    fs::write(&path, format!("{line}\n")).unwrap();
    let source = source_in(PROVIDER_ID, dir.path(), &path);
    let parsed = read_all(&ClaudeAdapter, &source);
    assert_eq!(parsed.events.len(), 1);
    assert_eq!(parsed.events[0].author_basis, "sdk_unattributed");

    let human_record = T3Message {
        message_id: "m1".into(),
        created_by: "user".into(),
        creation_source: "web".into(),
        is_notification: false,
        text: Some(QUOTE.into()),
        created_at: Some(0),
    };
    let unplaced_record = T3Message::unreadable("m2".into(), Some(0));

    // Control: if the unplaced agent thread were dropped, attribution would promote to human.
    let mut dropped = parsed.events.clone();
    crate::t3::attribute(&mut dropped, std::slice::from_ref(&human_record));
    assert_eq!(dropped[0].author_kind, AuthorKind::Human);
    assert_eq!(dropped[0].author_basis, "t3_user_web");
    assert!(crate::testkit::passes_for_words_of_the_user(
        &dropped[0],
        QUOTE
    ));

    // With the unreadable record produced by `store::t3` for each damaged mapping case,
    // attribution must remain ambiguous and fail the real bootstrap eligibility gate.
    let mut with_unplaced = parsed.events;
    crate::t3::attribute(&mut with_unplaced, &[human_record, unplaced_record]);
    assert_eq!(with_unplaced[0].author_kind, AuthorKind::Unknown);
    assert_eq!(with_unplaced[0].author_basis, "t3_ambiguous");
    assert!(!crate::testkit::passes_for_words_of_the_user(
        &with_unplaced[0],
        QUOTE
    ));
}

#[test]
#[ignore = "release performance benchmark"]
fn bench_claude_throughput_100mb() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(format!("{UUID_TEST}.jsonl"));
    let total_bytes = write_synthetic_benchmark_file(&path, 100 * 1024 * 1024);
    let source = source_in(PROVIDER_ID, dir.path(), &path);

    let start = Instant::now();
    let mut reader = ClaudeAdapter
        .open(&source, &SourceState::default())
        .unwrap();
    let limits = ParseLimits::default();
    let mut event_count = 0usize;
    loop {
        let batch = reader.next_batch(&limits).unwrap();
        event_count += batch.events.len();
        if batch.at_end {
            break;
        }
    }
    let elapsed = start.elapsed();
    let mb = bytes_to_mib(total_bytes);
    let mb_per_sec = mb / elapsed.as_secs_f64();
    println!(
        "claude_throughput_100mb: {mb:.1} MiB, {event_count} events in {:.3}s => {mb_per_sec:.1} MiB/s",
        elapsed.as_secs_f64()
    );
    assert!(
        mb_per_sec >= 100.0,
        "throughput {mb_per_sec:.1} MiB/s is below 100 MiB/s"
    );
}

#[test]
#[ignore = "release 1 GiB streaming memory benchmark"]
fn bench_claude_streaming_1gb() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(format!("{UUID_TEST}.jsonl"));
    let total_bytes = write_synthetic_benchmark_file(&path, 1024 * 1024 * 1024);
    let source = source_in(PROVIDER_ID, dir.path(), &path);

    let start = Instant::now();
    let mut reader = ClaudeAdapter
        .open(&source, &SourceState::default())
        .unwrap();
    let limits = ParseLimits::default();
    let mut event_count = 0usize;
    loop {
        let batch = reader.next_batch(&limits).unwrap();
        event_count += batch.events.len();
        if batch.at_end {
            break;
        }
    }
    let elapsed = start.elapsed();

    // Also parse an adversarial 1 MiB UUID x 120 blocks line in the same process before measuring
    // peak RSS so key-amplification regressions fail the 200 MiB memory bound directly.
    let adv_path = dir.path().join(format!("{UUID_NORMAL}.jsonl"));
    let huge_uuid = "a".repeat(1024 * 1024);
    let blocks_120: Vec<Value> = (0..120)
        .map(|i| json!({"type": "text", "text": format!("b{i}")}))
        .collect();
    let adv_line = json!({
        "type": "assistant",
        "uuid": huge_uuid,
        "message": {"role": "assistant", "content": blocks_120}
    });
    fs::write(&adv_path, format!("{adv_line}\n")).unwrap();
    let adv_tr = read_all(
        &ClaudeAdapter,
        &source_in(PROVIDER_ID, dir.path(), &adv_path),
    );
    assert_eq!(adv_tr.events, []);
    assert_eq!(adv_tr.issues.len(), 1);
    assert_eq!(adv_tr.issues[0].reason, "invalid_key");

    let mb = bytes_to_mib(total_bytes);
    let mb_per_sec = mb / elapsed.as_secs_f64();
    #[cfg(unix)]
    let peak_bytes = crate::testkit::peak_rss_bytes();
    #[cfg(unix)]
    println!(
        "claude_streaming_1gb: {mb:.1} MiB, {event_count} events in {:.3}s => {mb_per_sec:.1} MiB/s, peak_rss={:.1} MiB",
        elapsed.as_secs_f64(),
        bytes_to_mib(peak_bytes)
    );
    assert!(
        mb_per_sec >= 100.0,
        "1 GiB throughput {mb_per_sec:.1} MiB/s is below 100 MiB/s"
    );
    #[cfg(unix)]
    assert!(
        peak_bytes <= crate::testkit::MAX_BENCH_RSS_BYTES,
        "peak RSS {:.1} MiB > 200 MiB",
        bytes_to_mib(peak_bytes)
    );
}

#[test]
#[ignore = "release 1 GiB unique unknown types memory benchmark"]
fn bench_claude_1gb_unique_unknown_types_bounded_rss() {
    use std::io::{BufWriter, Write as _};

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(format!("{UUID_TEST}.jsonl"));
    let source = source_in(PROVIDER_ID, dir.path(), &path);
    let mut file = BufWriter::new(fs::File::create(&path).unwrap());
    // 4,194,304 lines x 256 bytes = 1 GiB, each with a distinct 64-char unknown `type`.
    let padding = "x".repeat(256 - 64 - 12 - 9);
    let lines: u64 = 1 << 22;
    for n in 0..lines {
        writeln!(file, r#"{{"type":"{n:064}","pad":"{padding}"}}"#).unwrap();
    }
    drop(file);

    let start = Instant::now();
    let mut reader = ClaudeAdapter
        .open(&source, &SourceState::default())
        .unwrap();
    let limits = ParseLimits::default();
    let mut issue_count = 0usize;
    loop {
        let batch = reader.next_batch(&limits).unwrap();
        issue_count += batch.issues.len();
        if batch.at_end {
            break;
        }
    }
    let elapsed = start.elapsed();
    assert_eq!(issue_count as u64, lines);

    #[cfg(unix)]
    let peak_bytes = crate::testkit::peak_rss_bytes();
    #[cfg(unix)]
    println!(
        "claude_1gb_unique_unknown_types: {issue_count} issues in {:.3}s, peak_rss={:.1} MiB",
        elapsed.as_secs_f64(),
        bytes_to_mib(peak_bytes)
    );
    #[cfg(unix)]
    assert!(
        peak_bytes <= crate::testkit::MAX_BENCH_RSS_BYTES,
        "peak RSS {:.1} MiB > 200 MiB",
        bytes_to_mib(peak_bytes)
    );
}

fn write_claude_adversarial_1gb_file(path: &Path, target_bytes: u64) -> u64 {
    use std::io::{BufWriter, Write as _};

    use crate::testkit::{pad_file_to_target, write_blocks_line, write_repeated_line};

    let file = fs::File::create(path).unwrap();
    let mut w = BufWriter::with_capacity(256 * 1024, file);
    let mut written: u64 = 0;
    let mut idx: u64 = 0;

    // 1-5. Large single-block adversarial lines (~15.5 MiB each), streamed without large heap buffers.
    for (pattern, reps, copies) in [
        (&b"<pasted_content/>"[..], 930_000, 2usize),
        (&b"<pasted_content>a</pasted_content>"[..], 460_000, 1),
        (&b"<pasted_content>a</pasted_content> "[..], 440_000, 1),
        (&b"<pasted_content"[..], 1_050_000, 1),
        (&b"<"[..], 15_800_000, 1),
        (&b"<siltbed_memory>x</siltbed_memory>"[..], 450_000, 2),
        (&b"</siltbed_memory>"[..], 920_000, 2),
    ] {
        for _ in 0..copies {
            let prefix = format!(
                "{{\"type\":\"user\",\"uuid\":\"u-{idx}\",\"origin\":{{\"kind\":\"human\"}},\"message\":{{\"role\":\"user\",\"content\":[{{\"type\":\"text\",\"text\":\""
            );
            written += write_repeated_line(&mut w, prefix.as_bytes(), pattern, reps, b"\"}]}}\n");
            idx += 1;
        }
    }

    // 6. 300,000 valid text blocks across 30 user lines + 20,000 across 2 assistant lines
    //    + 1 over-cap line (250,000 blocks).
    for _ in 0..30 {
        let prefix = format!(
            "{{\"type\":\"user\",\"uuid\":\"u-{idx}\",\"origin\":{{\"kind\":\"human\"}},\"message\":{{\"role\":\"user\",\"content\":["
        );
        written += write_blocks_line(
            &mut w,
            prefix.as_bytes(),
            br#"{"type":"text","text":"<pasted_content/>"}"#,
            10_000,
            b"]}}\n",
        );
        idx += 1;
    }
    for _ in 0..2 {
        let prefix = format!(
            "{{\"type\":\"assistant\",\"uuid\":\"a-{idx}\",\"message\":{{\"role\":\"assistant\",\"content\":["
        );
        written += write_blocks_line(
            &mut w,
            prefix.as_bytes(),
            br#"{"type":"text","text":"<pasted_content/>"}"#,
            10_000,
            b"]}}\n",
        );
        idx += 1;
    }
    let over_prefix = format!(
        "{{\"type\":\"user\",\"uuid\":\"u-{idx}\",\"message\":{{\"role\":\"user\",\"content\":["
    );
    written += write_blocks_line(
        &mut w,
        over_prefix.as_bytes(),
        br#"{"type":"text","text":"x"}"#,
        250_000,
        b"]}}\n",
    );

    written = pad_file_to_target(
        &mut w,
        written,
        target_bytes,
        br#"{"type":"attachment","blob":""#,
        b"\"}\n",
    );
    w.flush().unwrap();
    written
}

#[test]
#[ignore = "release 1 GiB adversarial tag/block peak memory benchmark"]
fn bench_claude_1gb_adversarial_tags_and_blocks() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(format!("{UUID_TEST}.jsonl"));
    let source = source_in(PROVIDER_ID, dir.path(), &path);
    let written = write_claude_adversarial_1gb_file(&path, 1024 * 1024 * 1024);

    let limits = ParseLimits::default();
    let start = Instant::now();
    let mut reader = ClaudeAdapter
        .open(&source, &SourceState::default())
        .unwrap();
    let mut events = 0usize;
    let mut issues = 0usize;
    let mut max_spans = 0usize;
    loop {
        let batch = reader.next_batch(&limits).unwrap();
        for ev in &batch.events {
            max_spans = max_spans.max(ev.quoted_spans.len());
        }
        events += batch.events.len();
        issues += batch.issues.len();
        if batch.at_end {
            break;
        }
    }
    let elapsed = start.elapsed();

    #[cfg(unix)]
    let peak_bytes = crate::testkit::peak_rss_bytes();
    #[cfg(unix)]
    println!(
        "claude_1gb_adversarial: {:.1} MiB, events={events}, issues={issues}, max_spans={max_spans}, elapsed={elapsed:?}, peak_rss={:.1} MiB",
        bytes_to_mib(written),
        bytes_to_mib(peak_bytes),
    );
    assert_eq!(events, 20_036);
    assert_eq!(issues, 1);
    assert!(max_spans <= 1024);
    #[cfg(unix)]
    assert!(
        peak_bytes <= crate::testkit::MAX_BENCH_RSS_BYTES,
        "peak RSS {:.1} MiB > 200 MiB",
        bytes_to_mib(peak_bytes)
    );
}
