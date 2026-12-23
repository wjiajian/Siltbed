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
use crate::reader::MAX_LINE_BYTES;
use crate::testkit::{
    Transcript, assert_interruptions_change_nothing, read_all, read_from, source_at,
};
use crate::{
    IngestIssue, NormalizedEvent, ParseLimits, SourceState, TranscriptAdapter, VendorHomes,
};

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
    let source = source_at(PROVIDER_ID, &path);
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

fn read_lines(session_name: &str, content: &str) -> (Option<SessionMeta>, Transcript) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(format!("{session_name}.jsonl"));
    fs::write(&path, content).unwrap();
    let source = source_at(PROVIDER_ID, &path);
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
        inherited: false,
        role: spec.role,
        author_kind: spec.author.0,
        author_basis: spec.author.2.into(),
        author_rule_version: 1,
        origin_kind: spec.author.1,
        text: spec.text.into(),
        quoted_spans: vec![],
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
        read_fixture_at("normal_multi_turn.jsonl", FIXTURE_NORMAL.as_bytes());

    let mut expected_session_meta = Map::new();
    expected_session_meta.insert("entrypoint".into(), json!("cli"));
    expected_session_meta.insert("version".into(), json!("2.1.352"));
    assert_eq!(
        session,
        SessionMeta {
            native_session_id: "normal_multi_turn".into(),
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
            native_session_id: "normal_multi_turn".into(),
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
    let p_end = p_start
        + "<pasted_content id=\"1\">echo \"hello > world\"</pasted_content>"
            .chars()
            .count();
    let r_start = p_end + " 并运行测试".chars().count();
    let r_end = u1_text.chars().count();

    let mut e1 = make_event(EventSpec {
        session: "normal_multi_turn",
        key: "u-001",
        native_id: "u-001",
        ordinal: line_offset(FIXTURE_NORMAL, "\"uuid\":\"u-001\""),
        role: TranscriptRole::User,
        author: human,
        text: u1_text,
        vendor_meta: cli_human_meta.clone(),
        occurred_at: ts("2026-12-23T09:00:00.000Z"),
    });
    e1.quoted_spans = vec![
        QuotedSpan::new(p_start, p_end),
        QuotedSpan::new(r_start, r_end),
    ];

    let mut e2 = make_event(EventSpec {
        session: "normal_multi_turn",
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
        session: "normal_multi_turn",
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
        session: "normal_multi_turn",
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
        session: "normal_multi_turn",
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
        session: "normal_multi_turn",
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

#[test]
fn fixture_fork_parent_and_child_exact_and_shared_events_match() {
    let (parent_session, parent) =
        read_fixture_at("fork_parent.jsonl", FIXTURE_FORK_PARENT.as_bytes());
    let (child_session, child) = read_fixture_at("fork_child.jsonl", FIXTURE_FORK_CHILD.as_bytes());

    let mut expected_meta = Map::new();
    expected_meta.insert("entrypoint".into(), json!("cli"));
    expected_meta.insert("version".into(), json!("2.1.350"));

    assert_eq!(
        parent_session,
        SessionMeta {
            native_session_id: "fork_parent".into(),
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
            native_session_id: "fork_child".into(),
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
    assert_eq!(parent.events.len(), 3);
    assert_eq!(child.events.len(), 3);

    // Every shared event must be identical in every field except native_session_id and ordinal.
    for i in 0..2 {
        let mut p = parent.events[i].clone();
        let mut c = child.events[i].clone();
        assert_eq!(p.native_session_id, "fork_parent");
        assert_eq!(c.native_session_id, "fork_child");
        assert_ne!(p.ordinal, c.ordinal);
        assert!(!p.inherited && !c.inherited);
        p.native_session_id.clear();
        c.native_session_id.clear();
        p.ordinal = 0;
        c.ordinal = 0;
        assert_eq!(p, c, "shared event index {i} differed");
    }

    assert_eq!(parent.events[0].dedupe_key, "fork-u-001");
    assert_eq!(parent.events[1].dedupe_key, "fork-a-001-text");
    assert_eq!(
        parent.events[1].actions,
        vec![action("search", "Glob", "src/**/*.rs", Some(true))]
    );
    assert_eq!(parent.events[2].dedupe_key, "fork-parent-only-u");
    assert_eq!(
        parent.events[2].text,
        "Parent branch continues with LRU eviction."
    );
    assert_eq!(child.events[2].dedupe_key, "fork-child-only-u");
    assert_eq!(
        child.events[2].text,
        "Forked branch tries FIFO eviction instead."
    );
}

#[test]
fn fixture_compaction_and_notifications_exact() {
    let (session, transcript) = read_fixture_at(
        "compaction_and_notifications.jsonl",
        FIXTURE_COMPACTION.as_bytes(),
    );

    assert_eq!(session.native_session_id, "compaction_and_notifications");
    assert_eq!(session.cwd.as_deref(), Some("/work/demo/compact"));
    assert_eq!(session.parent_native_session_id, None);
    assert_eq!(
        session.vendor_meta.get("entrypoint"),
        Some(&json!("t3-code"))
    );
    assert_eq!(session.vendor_meta.get("version"), Some(&json!("2.1.352")));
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
    let s = "compaction_and_notifications";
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
        "parent-sess/subagents/agent-worker1.jsonl",
        FIXTURE_SUBAGENT.as_bytes(),
    );

    let mut expected_meta = Map::new();
    expected_meta.insert("entrypoint".into(), json!("cli"));
    expected_meta.insert("version".into(), json!("2.1.352"));
    assert_eq!(
        session,
        SessionMeta {
            native_session_id: "parent-sess:agent-worker1".into(),
            parent_native_session_id: Some("parent-sess".into()),
            title: None,
            cwd: Some("/work/demo/sub".into()),
            git_remote: None,
            vendor_meta: expected_meta,
            started_at: ts("2026-12-23T12:00:00.000Z"),
            last_event_at: ts("2026-12-23T12:00:03.000Z"),
        }
    );
    assert_eq!(transcript.issues, []);

    let s = "parent-sess:agent-worker1";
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
    let path = dir.path().join("truncated_tail.jsonl");
    fs::write(&path, FIXTURE_TRUNCATED).unwrap();
    let source = source_at(PROVIDER_ID, &path);

    let first = read_all(&ClaudeAdapter, &source);
    assert_eq!(first.issues, []);
    assert_eq!(first.events.len(), 2);
    assert_eq!(first.events[0].dedupe_key, "trunc-u-001");
    assert_eq!(first.events[1].dedupe_key, "trunc-a-001");
    let complete_prefix_len = FIXTURE_TRUNCATED.rfind('\n').unwrap() + 1;
    assert_eq!(first.state.cursor.byte_offset, complete_prefix_len as u64);

    // Finish writing the half-line and resume from the saved cursor.
    let completed = format!("{FIXTURE_TRUNCATED} now finished\"}}}}\n");
    fs::write(&path, &completed).unwrap();
    let rest = read_from(
        &ClaudeAdapter,
        &source,
        &first.state,
        &ParseLimits::default(),
        false,
    );
    assert_eq!(rest.issues, []);
    assert_eq!(rest.events.len(), 1);
    assert_eq!(rest.events[0].dedupe_key, "trunc-u-002");
    assert_eq!(
        rest.events[0].text,
        "Half-written line without newline now finished"
    );
    assert_eq!(rest.events[0].author_kind, AuthorKind::Unknown);
    assert_eq!(rest.events[0].author_basis, "unattributed");
    assert_eq!(rest.state.cursor.byte_offset, completed.len() as u64);
}

#[test]
fn interruptions_change_nothing_for_all_fixtures() {
    let cases = [
        ("normal_multi_turn.jsonl", FIXTURE_NORMAL),
        ("fork_parent.jsonl", FIXTURE_FORK_PARENT),
        ("fork_child.jsonl", FIXTURE_FORK_CHILD),
        ("compaction_and_notifications.jsonl", FIXTURE_COMPACTION),
        (
            "parent-sess/subagents/agent-worker1.jsonl",
            FIXTURE_SUBAGENT,
        ),
        ("truncated_tail.jsonl", FIXTURE_TRUNCATED),
    ];
    for (rel_path, content) in cases {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(rel_path);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        let source = source_at(PROVIDER_ID, &path);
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
    fs::create_dir_all(proj_a.join("sess-1/subagents/model-calls")).unwrap();
    fs::create_dir_all(proj_a.join("tool-results")).unwrap();
    fs::create_dir_all(proj_a.join("memory")).unwrap();
    fs::create_dir_all(proj_a.join("other-subdir")).unwrap();
    fs::create_dir_all(&proj_b).unwrap();

    // Valid sources (2 main + 2 subagent)
    let f1 = proj_a.join("sess-1.jsonl");
    let f2 = proj_a.join("sess-1/subagents/agent-a1.jsonl");
    let f3 = proj_a.join("sess-1/subagents/agent-b2.jsonl");
    let f4 = proj_b.join("sess-2.jsonl");
    for f in [&f1, &f2, &f3, &f4] {
        fs::write(f, "{}\n").unwrap();
    }

    // Entries that must be ignored without incrementing `skipped`.
    fs::write(projects.join("stray-root.jsonl"), "{}\n").unwrap();
    fs::write(proj_a.join("config.json"), "{}\n").unwrap();
    fs::write(proj_a.join("index.record"), "{}\n").unwrap();
    fs::write(proj_a.join("notes.txt"), "hi\n").unwrap();
    fs::write(proj_a.join("tool-results/out.jsonl"), "{}\n").unwrap();
    fs::write(proj_a.join("memory/mem.jsonl"), "{}\n").unwrap();
    fs::write(proj_a.join("other-subdir/misc.jsonl"), "{}\n").unwrap();
    fs::write(
        proj_a.join("sess-1/subagents/model-calls/agent-z.jsonl"),
        "{}\n",
    )
    .unwrap();
    fs::write(proj_a.join("sess-1/subagents/not-an-agent.jsonl"), "{}\n").unwrap();
    fs::write(proj_a.join("sess-1/subagents/meta.json"), "{}\n").unwrap();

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
        .map(|p| DiscoveredSource {
            provider: "claude_code",
            locator: p.to_str().unwrap().to_owned(),
            path: p,
            t3_managed: false,
        })
        .collect();
    assert_eq!(discovery.sources, expected);
}

#[test]
fn discover_skips_invalid_session_ids_and_counts_them() {
    let dir = tempfile::tempdir().unwrap();
    let proj = dir.path().join("projects/-work-demo");
    fs::create_dir_all(proj.join("valid-parent/subagents")).unwrap();
    fs::create_dir_all(proj.join("bad parent!/subagents")).unwrap();
    let long_parent = "p".repeat(125);
    fs::create_dir_all(proj.join(format!("{long_parent}/subagents"))).unwrap();

    // Invalid main filenames (2)
    fs::write(proj.join("bad name!.jsonl"), "{}\n").unwrap();
    fs::write(proj.join(format!("{}.jsonl", "x".repeat(129))), "{}\n").unwrap();

    // Invalid subagent filenames (3)
    fs::write(proj.join("valid-parent/subagents/agent-.jsonl"), "{}\n").unwrap();
    fs::write(proj.join("bad parent!/subagents/agent-1.jsonl"), "{}\n").unwrap();
    fs::write(
        proj.join(format!("{long_parent}/subagents/agent-1.jsonl")),
        "{}\n",
    )
    .unwrap();

    let homes = VendorHomes {
        claude: Some(dir.path().to_path_buf()),
        ..VendorHomes::default()
    };
    let discovery = ClaudeAdapter.discover(&homes);
    assert_eq!(discovery.sources, []);
    assert_eq!(discovery.skipped, 5);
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
    let sub = proj.join("sess-ok/subagents");
    fs::create_dir_all(&sub).unwrap();
    let real_main = proj.join("sess-ok.jsonl");
    fs::write(&real_main, "{}\n").unwrap();

    symlink(&outside, home2.join("projects/linked-proj")).unwrap();
    symlink(&real_file, proj.join("linked-sess.jsonl")).unwrap();
    symlink(&outside, proj.join("sess-link-sub")).unwrap();
    fs::create_dir_all(proj.join("sess-link-subagents")).unwrap();
    symlink(&outside, proj.join("sess-link-subagents/subagents")).unwrap();
    symlink(&real_file, sub.join("agent-linked.jsonl")).unwrap();

    let d2 = ClaudeAdapter.discover(&VendorHomes {
        claude: Some(home2),
        ..VendorHomes::default()
    });
    assert_eq!(d2.sources.len(), 1);
    assert_eq!(d2.sources[0].path, real_main);

    // `open` rejects symlink and invalid filename.
    let link_source = source_at(PROVIDER_ID, &proj.join("linked-sess.jsonl"));
    assert!(matches!(
        ClaudeAdapter.open(&link_source, &SourceState::default()),
        Err(AdapterError::NotAFile)
    ));

    let bad_file = proj.join("bad name!.jsonl");
    fs::write(&bad_file, "{}\n").unwrap();
    let bad_source = source_at(PROVIDER_ID, &bad_file);
    assert!(matches!(
        ClaudeAdapter.open(&bad_source, &SourceState::default()),
        Err(AdapterError::Io(_))
    ));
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
    fs::write(proj_good.join("sess-good.jsonl"), "{}\n").unwrap();
    fs::write(proj_bad.join("sess-hidden.jsonl"), "{}\n").unwrap();

    fs::set_permissions(&proj_bad, fs::Permissions::from_mode(0o000)).unwrap();
    let can_still_read = fs::read_dir(&proj_bad).is_ok();
    let d = ClaudeAdapter.discover(&VendorHomes {
        claude: Some(dir.path().to_path_buf()),
        ..VendorHomes::default()
    });
    fs::set_permissions(&proj_bad, fs::Permissions::from_mode(0o755)).unwrap();

    if !can_still_read {
        assert_eq!(d.sources.len(), 1);
        assert_eq!(d.sources[0].path, proj_good.join("sess-good.jsonl"));
        assert_eq!(d.skipped, 1);
    }
}

#[test]
fn session_meta_head_scanning_handles_derived_from_ordering_and_limits() {
    // 1. derived-from AFTER cwd/entrypoint/version within first 100 lines.
    let content = concat!(
        "{\"type\":\"user\",\"uuid\":\"u1\",\"cwd\":\"/work/demo/a\",\"entrypoint\":\"cli\",\"version\":\"2.1.352\",\"message\":{\"content\":\"hi\"}}\n",
        "{\"type\":\"derived-from\",\"sessions\":[{\"id\":\"self-sess\",\"via\":\"fork\"},{\"id\":\"bad id!\",\"via\":\"fork\"},{\"id\":\"parent-ok\",\"via\":\"fork\"}]}\n",
    );
    let (session, _) = read_lines("self-sess", content);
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
    let path = dir.path().join("split-head.jsonl");
    let line1 =
        "{\"type\":\"derived-from\",\"sessions\":[{\"id\":\"parent-first\",\"via\":\"fork\"}]}\n";
    let line2 = "{\"type\":\"user\",\"uuid\":\"u1\",\"cwd\":\"/work/demo/b\",\"message\":{\"content\":\"one\"}}\n";
    let line3 = "{\"type\":\"user\",\"uuid\":\"u2\",\"entrypoint\":\"t3-code\",\"version\":\"2.1.355\",\"message\":{\"content\":\"two\"}}\n";
    fs::write(&path, format!("{line1}{line2}")).unwrap();
    let source = source_at(PROVIDER_ID, &path);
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
    let (session, _) = read_lines("non-fork", non_fork);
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
    let (session, _) = read_lines("late-fork", &late);
    assert_eq!(session.unwrap().parent_native_session_id, None);

    // 5. Subagent file keeps parent dir name even if a derived-from line appears.
    let sub_content = concat!(
        "{\"type\":\"derived-from\",\"sessions\":[{\"id\":\"other-fork\",\"via\":\"fork\"}]}\n",
        "{\"type\":\"user\",\"uuid\":\"u1\",\"cwd\":\"/work/demo/sub\",\"message\":{\"content\":\"hi\"}}\n",
    );
    let (session, _) = read_fixture_at(
        "real-parent/subagents/agent-7.jsonl",
        sub_content.as_bytes(),
    );
    assert_eq!(session.native_session_id, "real-parent:agent-7");
    assert_eq!(
        session.parent_native_session_id.as_deref(),
        Some("real-parent")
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

    let (_, transcript) = read_lines("sidecars", &content);
    assert_eq!(transcript.events, []);
    assert_eq!(transcript.issues, []);

    // compact_boundary closes an open action group before a subsequent assistant text line.
    let boundary_content = concat!(
        "{\"type\":\"assistant\",\"uuid\":\"b-act\",\"message\":{\"content\":[{\"type\":\"tool_use\",\"id\":\"c1\",\"name\":\"Read\",\"input\":{\"file_path\":\"/work/demo/x.rs\"}}]}}\n",
        "{\"type\":\"system\",\"subtype\":\"compact_boundary\"}\n",
        "{\"type\":\"assistant\",\"uuid\":\"b-txt\",\"message\":{\"content\":[{\"type\":\"text\",\"text\":\"After compaction.\"}]}}\n",
    );
    let (_, boundary) = read_lines("compact-end-turn", boundary_content);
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

    let (_, transcript) = read_fixture_at("errors.jsonl", &raw);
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

    let (_, transcript) = read_lines("too-long", &content);
    assert_eq!(transcript.events.len(), 2);
    assert_eq!(transcript.events[0].dedupe_key, "before");
    assert_eq!(transcript.events[1].dedupe_key, "after");
    assert_eq!(transcript.issues.len(), 1);
    assert_eq!(transcript.issues[0].reason, "line_too_long");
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

    let (_, transcript) = read_lines("author-matrix", &content);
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
    let (_, transcript) = read_lines("tools-all", &content);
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
        "hello <pasted_content/foo>x</pasted_content>",
        "hello <pasted_content",
        "stray </pasted_content> only",
    ] {
        assert_eq!(quoted(non_tag), vec![], "{non_tag}");
    }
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

    // Closing tag with whitespace, malformed closing tag before valid tag, and unclosed open tag.
    let ws_close = "x<pasted_content\tid=\"1\">body</pasted_content \n>y";
    let spans = quoted(ws_close);
    assert_eq!(
        slice_chars(ws_close, spans[0]),
        "<pasted_content\tid=\"1\">body</pasted_content \n>"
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
    match rng.range(7) {
        0 => *value = json!(rng.next() % 100),
        1 => *value = json!(rng.next().is_multiple_of(2)),
        2 => *value = json!("mutated_non_human_token"),
        3 => *value = Value::Null,
        4 => *value = json!([1, "x", null]),
        5 => *value = json!({"nested": true}),
        _ => *value = json!(""),
    }
}

fn build_mutated_batch(rng: &mut Rng, corpus: &[&str]) -> Vec<u8> {
    let line_count = 1 + rng.range(8);
    let mut buf: Vec<u8> = Vec::new();
    for _ in 0..line_count {
        let raw_line = corpus[rng.range(corpus.len())];
        let line_is_human = raw_line.contains("\"origin\":{\"kind\":\"human\"}");
        match rng.range(5) {
            0 => {
                buf.extend_from_slice(raw_line.as_bytes());
                buf.push(b'\n');
            }
            1 | 2 => {
                if let Ok(mut val) = serde_json::from_str::<Value>(raw_line) {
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
                if line_is_human
                    && let Ok(mut v) = serde_json::from_slice::<Value>(&bytes)
                    && let Ok(orig) = serde_json::from_str::<Value>(raw_line)
                    && let (Some(o_uuid), Some(obj)) = (orig.get("uuid"), v.as_object_mut())
                {
                    obj.insert("uuid".into(), o_uuid.clone());
                    bytes = v.to_string().into_bytes();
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
    .filter(|line| {
        !(line.contains("\"origin\":{\"kind\":\"human\"}")
            && (line.contains("\"isCompactSummary\":true")
                || line.contains("\"isSidechain\":true")
                || line.contains("\"isMeta\":true")))
    })
    .collect();

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("fuzz-sess.jsonl");
    let source = source_at(PROVIDER_ID, &path);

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

    let non_human_corpus: Vec<&str> = base_corpus
        .iter()
        .copied()
        .filter(|line| !line.contains("\"origin\":{\"kind\":\"human\"}"))
        .collect();
    assert_ne!(non_human_corpus, [] as [&str; 0]);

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
        let buf = build_mutated_batch(&mut rng, corpus);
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
#[ignore = "release performance benchmark"]
fn bench_claude_throughput_100mb() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("bench-100mb.jsonl");
    let total_bytes = write_synthetic_benchmark_file(&path, 100 * 1024 * 1024);
    let source = source_at(PROVIDER_ID, &path);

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
    let path = dir.path().join("bench-1gb.jsonl");
    let total_bytes = write_synthetic_benchmark_file(&path, 1024 * 1024 * 1024);
    let source = source_at(PROVIDER_ID, &path);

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
        "claude_streaming_1gb: {mb:.1} MiB, {event_count} events in {:.3}s => {mb_per_sec:.1} MiB/s",
        elapsed.as_secs_f64()
    );
    assert!(
        mb_per_sec >= 100.0,
        "1 GiB throughput {mb_per_sec:.1} MiB/s is below 100 MiB/s"
    );
}
