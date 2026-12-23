use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::Path;
use std::process::Command;
use std::time::Instant;

use serde_json::{Map, Value, json};
use siltbed_core::ingest::{
    IngestIssue, MAX_EVENT_KEY_LEN, NormalizedEvent, ToolAction, is_valid_event_key,
    is_valid_issue_line_type, is_valid_issue_shape, is_valid_snake_code,
};
use siltbed_core::model::{AuthorKind, OriginKind, TranscriptRole};

use super::*;
use crate::reader::MAX_LINE_BYTES;
use crate::testkit::{
    Transcript, assert_interruptions_change_nothing, read_all, read_from, source_at,
};
use crate::{ParseBatch, ParseLimits};

const UUID_1: &str = "019488a0-0001-7000-8000-000000000001";
const UUID_2: &str = "019488a0-0002-7000-8000-000000000002";
const UUID_3: &str = "019488a0-0003-7000-8000-000000000003";
const UUID_4: &str = "019488a0-0004-7000-8000-000000000004";

const FIXTURE_DESKTOP: &str = include_str!(
    "../../../../fixtures/codex/rollout-2026-12-22T09-00-00-019488a0-0001-7000-8000-000000000001.jsonl"
);
const FIXTURE_SUBAGENT: &str = include_str!(
    "../../../../fixtures/codex/rollout-2026-12-22T10-00-00-019488a0-0002-7000-8000-000000000002.jsonl"
);
const FIXTURE_T3: &str = include_str!(
    "../../../../fixtures/codex/rollout-2026-12-22T11-00-00-019488a0-0003-7000-8000-000000000003.jsonl"
);
const FIXTURE_TUI: &str = include_str!(
    "../../../../fixtures/codex/rollout-2026-12-22T12-00-00-019488a0-0004-7000-8000-000000000004.jsonl"
);

fn codex_source(uuid: &str, path: &Path) -> DiscoveredSource {
    DiscoveredSource {
        provider: PROVIDER_ID,
        locator: format!("rollout:{uuid}"),
        path: path.to_path_buf(),
        t3_managed: false,
    }
}

fn read_bytes_with_session(uuid: &str, content: &[u8]) -> (Option<SessionMeta>, Transcript) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir
        .path()
        .join(format!("rollout-2026-12-22T00-00-00-{uuid}.jsonl"));
    fs::write(&path, content).unwrap();
    let source = codex_source(uuid, &path);
    let mut reader = CodexAdapter.open(&source, &SourceState::default()).unwrap();
    let batch = reader.next_batch(&ParseLimits::default()).unwrap();
    assert!(
        batch.at_end,
        "single-batch fixture should finish in one read"
    );
    let transcript = Transcript {
        events: batch.events,
        issues: batch.issues,
        state: batch.next,
    };
    (batch.session, transcript)
}

fn read_str_with_session(uuid: &str, content: &str) -> (Option<SessionMeta>, Transcript) {
    read_bytes_with_session(uuid, content.as_bytes())
}

fn compress_zst(path: &Path, content: &[u8]) -> Vec<u8> {
    let mut encoder = zstd::Encoder::new(Vec::new(), 3).unwrap();
    encoder.write_all(content).unwrap();
    let bytes = encoder.finish().unwrap();
    fs::write(path, &bytes).unwrap();
    bytes
}

fn ts(raw: &str) -> Option<i64> {
    parse_rfc3339_ms(raw)
}

fn line_offset(content: &str, needle: &str) -> u64 {
    u64::try_from(content.find(needle).unwrap()).unwrap()
}

struct EventSpec<'a> {
    session_id: &'a str,
    dedupe_key: String,
    native_event_id: &'a str,
    ordinal: i64,
    role: TranscriptRole,
    author: Author,
    text: &'a str,
    actions: Vec<ToolAction>,
    vendor_meta: Value,
    occurred_at: Option<i64>,
}

fn make_event(spec: EventSpec<'_>) -> NormalizedEvent {
    NormalizedEvent {
        provider: PROVIDER_ID.into(),
        native_session_id: spec.session_id.into(),
        dedupe_key: spec.dedupe_key,
        native_event_id: Some(spec.native_event_id.into()),
        ordinal: spec.ordinal,
        inherited: false,
        role: spec.role,
        author_kind: spec.author.kind,
        author_basis: spec.author.basis.into(),
        author_rule_version: AUTHOR_RULE_VERSION,
        origin_kind: spec.author.origin,
        text: spec.text.into(),
        quoted_spans: Vec::new(),
        actions: spec.actions,
        vendor_meta: spec.vendor_meta,
        parser_version: PARSER_VERSION,
        occurred_at: spec.occurred_at,
    }
}

fn assert_all_invariants(events: &[NormalizedEvent], issues: &[IngestIssue]) {
    let user_allowed: BTreeSet<&str> =
        ["originator", "thread_source", "client_id", "text_truncated"]
            .into_iter()
            .collect();
    let assistant_allowed: BTreeSet<&str> = ["phase", "text_truncated"].into_iter().collect();

    for ev in events {
        assert_eq!(ev.provider, PROVIDER_ID);
        assert_eq!(ev.parser_version, PARSER_VERSION);
        assert_eq!(ev.author_rule_version, AUTHOR_RULE_VERSION);
        assert!(!ev.inherited);
        assert!(
            is_valid_event_key(&ev.dedupe_key),
            "invalid dedupe_key: {:?}",
            ev.dedupe_key
        );
        if let Some(ref native_id) = ev.native_event_id {
            assert!(
                is_valid_event_key(native_id),
                "invalid native_event_id: {native_id:?}"
            );
        }
        assert!(
            is_valid_snake_code(&ev.author_basis),
            "invalid author_basis: {:?}",
            ev.author_basis
        );
        let obj = ev
            .vendor_meta
            .as_object()
            .expect("vendor_meta must be an object");
        let allowed = match ev.role {
            TranscriptRole::User => &user_allowed,
            TranscriptRole::Assistant | TranscriptRole::System => &assistant_allowed,
        };
        for (k, v) in obj {
            assert!(
                allowed.contains(k.as_str()),
                "unexpected vendor_meta key {k}"
            );
            assert!(
                v.is_string() || v.is_boolean(),
                "vendor_meta value must be flat scalar: {k}={v:?}"
            );
        }
    }

    for issue in issues {
        assert!(
            is_valid_event_key(&issue.position),
            "invalid issue position: {:?}",
            issue.position
        );
        assert!(
            is_valid_snake_code(&issue.reason),
            "invalid issue reason: {:?}",
            issue.reason
        );
        if let Some(ref lt) = issue.line_type {
            assert!(
                is_valid_issue_line_type(lt),
                "invalid issue line_type: {lt:?}"
            );
        }
        if let Some(ref shape) = issue.shape {
            assert!(
                is_valid_issue_shape(shape),
                "invalid issue shape: {shape:?}"
            );
        }
    }
}

// ---------------------------------------------------------------------------
// 1. Provider identity & full field-by-field assertions on all 4 fixtures
// ---------------------------------------------------------------------------

#[test]
fn provider_id_and_versions() {
    assert_eq!(CodexAdapter.provider_id(), "codex");
    assert_eq!(PARSER_VERSION, 1);
    assert_eq!(AUTHOR_RULE_VERSION, 1);
}

fn expected_desktop_first_turn_events(
    human: Author,
    agent: Author,
    user_meta: &Value,
) -> Vec<NormalizedEvent> {
    vec![
        make_event(EventSpec {
            session_id: UUID_1,
            dedupe_key: format!("{UUID_1}:usr-0001"),
            native_event_id: "usr-0001",
            ordinal: 3,
            role: TranscriptRole::User,
            author: human,
            text: "Please inspect the build.\nFocus on crate layout.",
            actions: Vec::new(),
            vendor_meta: user_meta.clone(),
            occurred_at: ts("2026-12-22T09:00:02.000Z"),
        }),
        make_event(EventSpec {
            session_id: UUID_1,
            dedupe_key: format!("{UUID_1}:msg_0001"),
            native_event_id: "msg_0001",
            ordinal: 12,
            role: TranscriptRole::Assistant,
            author: agent,
            text: "Checked build and patched files.",
            actions: vec![
                ToolAction {
                    kind: "command".into(),
                    tool: "shell".into(),
                    target: "cargo check --quiet".into(),
                    ok: Some(true),
                },
                ToolAction {
                    kind: "file_change".into(),
                    tool: String::new(),
                    target: "src/a.rs".into(),
                    ok: Some(true),
                },
                ToolAction {
                    kind: "file_change".into(),
                    tool: String::new(),
                    target: "src/m.rs".into(),
                    ok: Some(true),
                },
                ToolAction {
                    kind: "file_change".into(),
                    tool: String::new(),
                    target: "src/z.rs".into(),
                    ok: Some(true),
                },
                ToolAction {
                    kind: "mcp".into(),
                    tool: "docs.search".into(),
                    target: String::new(),
                    ok: None,
                },
            ],
            vendor_meta: json!({ "phase": "commentary" }),
            occurred_at: ts("2026-12-22T09:00:06.000Z"),
        }),
    ]
}

fn expected_desktop_events() -> Vec<NormalizedEvent> {
    let user_meta = json!({
        "originator": "Codex Desktop",
        "thread_source": "user",
    });
    let human = Author::new(AuthorKind::Human, OriginKind::Direct, "codex_interactive");
    let agent = Author::new(AuthorKind::Agent, OriginKind::Direct, "role_assistant");

    let mut events = expected_desktop_first_turn_events(human, agent, &user_meta);
    events.extend([
        make_event(EventSpec {
            session_id: UUID_1,
            dedupe_key: format!("{UUID_1}:cmd-2:actions"),
            native_event_id: "cmd-2",
            ordinal: 18,
            role: TranscriptRole::Assistant,
            author: agent,
            text: "",
            actions: vec![ToolAction {
                kind: "command".into(),
                tool: "shell".into(),
                target: "git status -s".into(),
                ok: Some(false),
            }],
            vendor_meta: json!({}),
            occurred_at: ts("2026-12-22T09:00:07.000Z"),
        }),
        make_event(EventSpec {
            session_id: UUID_1,
            dedupe_key: format!("{UUID_1}:cmd-3:actions"),
            native_event_id: "cmd-3",
            ordinal: 20,
            role: TranscriptRole::Assistant,
            author: agent,
            text: "",
            actions: vec![
                ToolAction {
                    kind: "command".into(),
                    tool: "shell".into(),
                    target: "echo pending".into(),
                    ok: None,
                },
                ToolAction {
                    kind: "file_change".into(),
                    tool: String::new(),
                    target: "README.md".into(),
                    ok: Some(false),
                },
            ],
            vendor_meta: json!({}),
            occurred_at: ts("2026-12-22T09:00:08.000Z"),
        }),
        make_event(EventSpec {
            session_id: UUID_1,
            dedupe_key: format!("{UUID_1}:fc-3:actions"),
            native_event_id: "fc-3",
            ordinal: 23,
            role: TranscriptRole::Assistant,
            author: agent,
            text: "",
            actions: vec![ToolAction {
                kind: "file_change".into(),
                tool: String::new(),
                target: "notes.txt".into(),
                ok: None,
            }],
            vendor_meta: json!({}),
            occurred_at: ts("2026-12-22T09:00:09.500Z"),
        }),
        make_event(EventSpec {
            session_id: UUID_1,
            dedupe_key: format!("{UUID_1}:usr-0002"),
            native_event_id: "usr-0002",
            ordinal: 24,
            role: TranscriptRole::User,
            author: human,
            text: "Wrap up with a short summary.",
            actions: Vec::new(),
            vendor_meta: user_meta,
            occurred_at: ts("2026-12-22T09:00:10.000Z"),
        }),
        make_event(EventSpec {
            session_id: UUID_1,
            dedupe_key: format!("{UUID_1}:msg_0002"),
            native_event_id: "msg_0002",
            ordinal: 25,
            role: TranscriptRole::Assistant,
            author: agent,
            text: "All checks ran.\nReady for review.",
            actions: Vec::new(),
            vendor_meta: json!({ "phase": "final_answer" }),
            occurred_at: ts("2026-12-22T09:00:11.000Z"),
        }),
    ]);
    events
}

fn expected_desktop_issues() -> Vec<IngestIssue> {
    let future_env_line = r#"{"timestamp":"2026-12-22T09:00:12.000Z","type":"future_envelope","ordinal":26,"payload":{"flag":true}}"#;
    let future_evt_line = r#"{"timestamp":"2026-12-22T09:00:12.200Z","type":"event_msg","ordinal":28,"payload":{"type":"future_event","count":1}}"#;
    let future_item_line = r#"{"timestamp":"2026-12-22T09:00:12.300Z","type":"event_msg","ordinal":29,"payload":{"type":"item_completed","item":{"type":"FutureItem","id":"fut-1"}}}"#;
    let missing_ord_line = r#"{"timestamp":"2026-12-22T09:00:12.400Z","type":"event_msg","payload":{"type":"item_completed","item":{"type":"UserMessage","id":"usr-no-ord","content":[{"type":"text","text":"Missing ordinal must be rejected."}]}}}"#;
    let bad_json_line = "{not valid json";

    vec![
        IngestIssue {
            native_session_id: UUID_1.into(),
            position: "type:future_envelope".into(),
            reason: "unknown_line_type".into(),
            line_type: Some("future_envelope".into()),
            shape: Some("{ordinal:num,payload:{flag:bool},timestamp:str,type:str}".into()),
            byte_len: future_env_line.len(),
        },
        IngestIssue {
            native_session_id: UUID_1.into(),
            position: "type:event_msg/future_event".into(),
            reason: "unknown_line_type".into(),
            line_type: Some("event_msg/future_event".into()),
            shape: Some("{ordinal:num,payload:{count:num,type:str},timestamp:str,type:str}".into()),
            byte_len: future_evt_line.len(),
        },
        IngestIssue {
            native_session_id: UUID_1.into(),
            position: "type:item_completed/FutureItem".into(),
            reason: "unknown_line_type".into(),
            line_type: Some("item_completed/FutureItem".into()),
            shape: Some("{ordinal:num,payload:{item:{..},type:str},timestamp:str,type:str}".into()),
            byte_len: future_item_line.len(),
        },
        IngestIssue {
            native_session_id: UUID_1.into(),
            position: format!("offset:{}", line_offset(FIXTURE_DESKTOP, missing_ord_line)),
            reason: "unexpected_shape".into(),
            line_type: None,
            shape: None,
            byte_len: missing_ord_line.len(),
        },
        IngestIssue {
            native_session_id: UUID_1.into(),
            position: format!("offset:{}", line_offset(FIXTURE_DESKTOP, bad_json_line)),
            reason: "invalid_json".into(),
            line_type: None,
            shape: None,
            byte_len: bad_json_line.len(),
        },
    ]
}

#[test]
fn fixture_desktop_full_field_assertion() {
    let (session, transcript) = read_str_with_session(UUID_1, FIXTURE_DESKTOP);
    let session = session.expect("session metadata should be present");

    let mut expected_session_meta = Map::new();
    expected_session_meta.insert("originator".into(), json!("Codex Desktop"));
    expected_session_meta.insert("thread_source".into(), json!("user"));
    expected_session_meta.insert("cli_version".into(), json!("0.175.0"));
    assert_eq!(
        session,
        SessionMeta {
            native_session_id: UUID_1.into(),
            parent_native_session_id: None,
            title: None,
            cwd: Some("/work/demo/alpha".into()),
            git_remote: Some("https://demo-user:demo-token@example.invalid/demo/alpha.git".into()),
            vendor_meta: expected_session_meta,
            started_at: ts("2026-12-22T09:00:02.000Z"),
            last_event_at: ts("2026-12-22T09:00:11.000Z"),
        }
    );

    assert_eq!(transcript.events, expected_desktop_events());
    assert_eq!(transcript.issues, expected_desktop_issues());
    assert_all_invariants(&transcript.events, &transcript.issues);

    // Ensure skipped payloads never leak into serialized output.
    let serialized = serde_json::to_string(&transcript.events).unwrap();
    for forbidden in [
        "SYNTHETIC_BASE_INSTRUCTIONS_DO_NOT_EMIT",
        "SYNTHETIC_IMAGE_DATA_SKIP",
        "SYNTHETIC_RAW_TOOL_OUTPUT_SKIP",
        "SYNTHETIC_ENCRYPTED_REASONING_SKIP",
        "SYNTHETIC_REASONING_SKIP",
        "SYNTHETIC_CMD_OUT_SKIP_1",
        "SYNTHETIC_CMD_OUT_SKIP_2",
        "SYNTHETIC_DIFF_A",
        "SYNTHETIC_DIFF_M",
        "SYNTHETIC_DIFF_Z",
        "SYNTHETIC_MCP_ARG_SKIP",
        "SYNTHETIC_MCP_RES_SKIP",
        "SYNTHETIC_COMPACT_SKIP",
        "SYNTHETIC_README_SKIP",
        "SYNTHETIC_NOTES_SKIP",
        "echo_guard",
        "lowercase_must_be_ignored",
    ] {
        assert!(!serialized.contains(forbidden), "leaked {forbidden}");
    }
}

#[test]
fn fixture_subagent_full_field_assertion() {
    let (session, transcript) = read_str_with_session(UUID_2, FIXTURE_SUBAGENT);
    let session = session.expect("session metadata should be present");

    let mut expected_session_meta = Map::new();
    expected_session_meta.insert("originator".into(), json!("Codex Desktop"));
    expected_session_meta.insert("thread_source".into(), json!("subagent"));
    expected_session_meta.insert("cli_version".into(), json!("0.175.0"));
    assert_eq!(
        session,
        SessionMeta {
            native_session_id: UUID_2.into(),
            parent_native_session_id: Some(UUID_1.into()),
            title: None,
            cwd: Some("/work/demo/alpha".into()),
            git_remote: None,
            vendor_meta: expected_session_meta,
            started_at: ts("2026-12-22T10:00:01.000Z"),
            last_event_at: ts("2026-12-22T10:00:03.000Z"),
        }
    );

    let expected_events = vec![
        make_event(EventSpec {
            session_id: UUID_2,
            dedupe_key: format!("{UUID_2}:sub-u1"),
            native_event_id: "sub-u1",
            ordinal: 1,
            role: TranscriptRole::User,
            author: Author::new(
                AuthorKind::Agent,
                OriginKind::Delegated,
                "thread_source_subagent",
            ),
            text: "Scan module boundaries in /work/demo/alpha.",
            actions: Vec::new(),
            vendor_meta: json!({
                "originator": "Codex Desktop",
                "thread_source": "subagent",
            }),
            occurred_at: ts("2026-12-22T10:00:01.000Z"),
        }),
        make_event(EventSpec {
            session_id: UUID_2,
            dedupe_key: format!("{UUID_2}:msg_sub_1"),
            native_event_id: "msg_sub_1",
            ordinal: 3,
            role: TranscriptRole::Assistant,
            author: Author::new(AuthorKind::Agent, OriginKind::Direct, "role_assistant"),
            text: "Boundaries look clean.",
            actions: vec![ToolAction {
                kind: "command".into(),
                tool: "shell".into(),
                target: "rg demo /work/demo/alpha".into(),
                ok: Some(true),
            }],
            vendor_meta: json!({}),
            occurred_at: ts("2026-12-22T10:00:03.000Z"),
        }),
    ];

    assert_eq!(transcript.events, expected_events);
    assert_eq!(transcript.issues, []);
    assert_all_invariants(&transcript.events, &transcript.issues);
}

#[test]
fn fixture_t3_full_field_assertion() {
    let (session, transcript) = read_str_with_session(UUID_3, FIXTURE_T3);
    let session = session.expect("session metadata should be present");

    let mut expected_session_meta = Map::new();
    expected_session_meta.insert("originator".into(), json!("T3 Code"));
    expected_session_meta.insert("thread_source".into(), json!("user"));
    expected_session_meta.insert("cli_version".into(), json!("0.179.0"));
    assert_eq!(
        session,
        SessionMeta {
            native_session_id: UUID_3.into(),
            parent_native_session_id: None,
            title: None,
            cwd: Some("/work/demo/beta".into()),
            git_remote: None,
            vendor_meta: expected_session_meta,
            started_at: ts("2026-12-22T11:00:01.000Z"),
            last_event_at: ts("2026-12-22T11:00:03.000Z"),
        }
    );

    let t3_unknown = Author::new(AuthorKind::Unknown, OriginKind::Unknown, "t3_unattributed");
    let expected_events = vec![
        make_event(EventSpec {
            session_id: UUID_3,
            dedupe_key: format!("{UUID_3}:t3-u1"),
            native_event_id: "t3-u1",
            ordinal: 1,
            role: TranscriptRole::User,
            author: t3_unknown,
            text: "Explain the migration plan.",
            actions: Vec::new(),
            vendor_meta: json!({
                "originator": "T3 Code",
                "thread_source": "user",
                "client_id": "t3-msg-001",
            }),
            occurred_at: ts("2026-12-22T11:00:01.000Z"),
        }),
        make_event(EventSpec {
            session_id: UUID_3,
            dedupe_key: format!("{UUID_3}:msg_t3_1"),
            native_event_id: "msg_t3_1",
            ordinal: 2,
            role: TranscriptRole::Assistant,
            author: Author::new(AuthorKind::Agent, OriginKind::Direct, "role_assistant"),
            text: "Migration adds one versioned step.",
            actions: Vec::new(),
            vendor_meta: json!({ "phase": "final_answer" }),
            occurred_at: ts("2026-12-22T11:00:02.000Z"),
        }),
        make_event(EventSpec {
            session_id: UUID_3,
            dedupe_key: format!("{UUID_3}:t3-u2"),
            native_event_id: "t3-u2",
            ordinal: 3,
            role: TranscriptRole::User,
            author: t3_unknown,
            text: "Confirm rollback safety.",
            actions: Vec::new(),
            vendor_meta: json!({
                "originator": "T3 Code",
                "thread_source": "user",
                "client_id": "t3-msg-002",
            }),
            occurred_at: ts("2026-12-22T11:00:03.000Z"),
        }),
    ];

    assert_eq!(transcript.events, expected_events);
    assert_eq!(transcript.issues, []);
    assert_all_invariants(&transcript.events, &transcript.issues);
}

fn expected_tui_events() -> Vec<NormalizedEvent> {
    let user_meta = json!({
        "originator": "codex-tui",
        "thread_source": "user",
    });
    let human = Author::new(AuthorKind::Human, OriginKind::Direct, "codex_interactive");
    let agent = Author::new(AuthorKind::Agent, OriginKind::Direct, "role_assistant");

    vec![
        make_event(EventSpec {
            session_id: UUID_4,
            dedupe_key: format!("{UUID_4}:tui-u1"),
            native_event_id: "tui-u1",
            ordinal: 1,
            role: TranscriptRole::User,
            author: human,
            text: "Run the benchmark suite.",
            actions: Vec::new(),
            vendor_meta: user_meta.clone(),
            occurred_at: ts("2026-12-22T12:00:01.000Z"),
        }),
        make_event(EventSpec {
            session_id: UUID_4,
            dedupe_key: format!("{UUID_4}:msg_tui_1"),
            native_event_id: "msg_tui_1",
            ordinal: 4,
            role: TranscriptRole::Assistant,
            author: agent,
            text: "Benchmarks finished.",
            actions: vec![
                ToolAction {
                    kind: "command".into(),
                    tool: "shell".into(),
                    target: "cargo bench".into(),
                    ok: Some(true),
                },
                ToolAction {
                    kind: "file_change".into(),
                    tool: String::new(),
                    target: "a.txt".into(),
                    ok: Some(true),
                },
                ToolAction {
                    kind: "file_change".into(),
                    tool: String::new(),
                    target: "b.txt".into(),
                    ok: Some(true),
                },
            ],
            vendor_meta: json!({ "phase": "final_answer" }),
            occurred_at: ts("2026-12-22T12:00:04.000Z"),
        }),
        make_event(EventSpec {
            session_id: UUID_4,
            dedupe_key: format!("{UUID_4}:tui-u2"),
            native_event_id: "tui-u2",
            ordinal: 5,
            role: TranscriptRole::User,
            author: human,
            text: "Archive the report.",
            actions: Vec::new(),
            vendor_meta: user_meta,
            occurred_at: ts("2026-12-22T12:00:05.000Z"),
        }),
        make_event(EventSpec {
            session_id: UUID_4,
            dedupe_key: format!("{UUID_4}:msg_tui_2"),
            native_event_id: "msg_tui_2",
            ordinal: 6,
            role: TranscriptRole::Assistant,
            author: agent,
            text: "Report archived.",
            actions: Vec::new(),
            vendor_meta: json!({ "phase": "final_answer" }),
            occurred_at: ts("2026-12-22T12:00:06.000Z"),
        }),
    ]
}

#[test]
fn fixture_tui_reordered_keys_full_field_assertion() {
    let (session, transcript) = read_str_with_session(UUID_4, FIXTURE_TUI);
    let session = session.expect("session metadata should be present");

    let mut expected_session_meta = Map::new();
    expected_session_meta.insert("originator".into(), json!("codex-tui"));
    expected_session_meta.insert("thread_source".into(), json!("user"));
    expected_session_meta.insert("cli_version".into(), json!("0.178.0"));
    assert_eq!(
        session,
        SessionMeta {
            native_session_id: UUID_4.into(),
            parent_native_session_id: None,
            title: None,
            cwd: Some("/work/demo/gamma".into()),
            git_remote: None,
            vendor_meta: expected_session_meta,
            started_at: ts("2026-12-22T12:00:01.000Z"),
            last_event_at: ts("2026-12-22T12:00:06.000Z"),
        }
    );

    assert_eq!(transcript.events, expected_tui_events());
    assert_eq!(transcript.issues, []);
    assert_all_invariants(&transcript.events, &transcript.issues);
}

#[test]
fn interruptions_change_nothing_for_all_fixtures() {
    for (uuid, fixture) in [
        (UUID_1, FIXTURE_DESKTOP),
        (UUID_2, FIXTURE_SUBAGENT),
        (UUID_3, FIXTURE_T3),
        (UUID_4, FIXTURE_TUI),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir
            .path()
            .join(format!("rollout-2026-12-22T00-00-00-{uuid}.jsonl"));
        let source = codex_source(uuid, &path);
        assert_interruptions_change_nothing(&CodexAdapter, &source, fixture.as_bytes());
    }
}

// ---------------------------------------------------------------------------
// 2. Author attribution matrix (every row + malformed / unknown / spoofed)
// ---------------------------------------------------------------------------

fn user_event_author_for(first_line: &str) -> (AuthorKind, OriginKind, String, Value) {
    let user_line = r#"{"timestamp":"2026-12-22T12:00:01.000Z","type":"event_msg","ordinal":1,"payload":{"type":"item_completed","item":{"type":"UserMessage","id":"u1","content":[{"type":"text","text":"hello"}]}}}"#;
    let content = format!("{first_line}\n{user_line}\n");
    let (_, transcript) = read_str_with_session(UUID_1, &content);
    assert_eq!(transcript.events.len(), 1, "first_line={first_line}");
    let ev = &transcript.events[0];
    (
        ev.author_kind,
        ev.origin_kind,
        ev.author_basis.clone(),
        ev.vendor_meta.clone(),
    )
}

#[test]
fn author_matrix_covers_every_rule_and_fail_safe_fallbacks() {
    // 1. AgentMessage -> agent / direct / role_assistant
    let agent_only = concat!(
        r#"{"timestamp":"2026-12-22T12:00:00.000Z","type":"event_msg","ordinal":1,"payload":{"type":"item_completed","item":{"type":"AgentMessage","id":"msg_1","content":[{"type":"Text","text":"reply"}]}}}"#,
        "\n"
    );
    let (_, tr) = read_str_with_session(UUID_1, agent_only);
    assert_eq!(tr.events.len(), 1);
    assert_eq!(tr.events[0].author_kind, AuthorKind::Agent);
    assert_eq!(tr.events[0].origin_kind, OriginKind::Direct);
    assert_eq!(tr.events[0].author_basis, "role_assistant");

    // 2. thread_source=subagent (with and without originator)
    for first in [
        r#"{"type":"session_meta","ordinal":0,"payload":{"originator":"Codex Desktop","thread_source":"subagent"}}"#,
        r#"{"type":"session_meta","ordinal":0,"payload":{"thread_source":"subagent"}}"#,
        r#"{"type":"session_meta","ordinal":0,"payload":{"originator":"T3 Code","thread_source":"subagent"}}"#,
    ] {
        let (kind, origin, basis, _) = user_event_author_for(first);
        assert_eq!(
            (kind, origin, basis.as_str()),
            (
                AuthorKind::Agent,
                OriginKind::Delegated,
                "thread_source_subagent"
            ),
            "{first}"
        );
    }

    // 3. thread_source other non-user values (e.g. guardian_review)
    for first in [
        r#"{"type":"session_meta","ordinal":0,"payload":{"originator":"Codex Desktop","thread_source":"guardian_review"}}"#,
        r#"{"type":"session_meta","ordinal":0,"payload":{"thread_source":"background_cron"}}"#,
    ] {
        let (kind, origin, basis, _) = user_event_author_for(first);
        assert_eq!(
            (kind, origin, basis.as_str()),
            (
                AuthorKind::Harness,
                OriginKind::Unknown,
                "thread_source_internal"
            ),
            "{first}"
        );
    }

    // 4. originator="T3 Code" && thread_source="user"
    let (kind, origin, basis, meta) = user_event_author_for(
        r#"{"type":"session_meta","ordinal":0,"payload":{"originator":"T3 Code","thread_source":"user"}}"#,
    );
    assert_eq!(
        (kind, origin, basis.as_str()),
        (AuthorKind::Unknown, OriginKind::Unknown, "t3_unattributed")
    );
    assert_eq!(
        meta,
        json!({"originator": "T3 Code", "thread_source": "user"})
    );

    // 5. originator in {"Codex Desktop", "codex-tui"} && thread_source="user"
    for originator in ["Codex Desktop", "codex-tui"] {
        let first = format!(
            r#"{{"type":"session_meta","ordinal":0,"payload":{{"originator":"{originator}","thread_source":"user"}}}}"#
        );
        let (kind, origin, basis, _) = user_event_author_for(&first);
        assert_eq!(
            (kind, origin, basis.as_str()),
            (AuthorKind::Human, OriginKind::Direct, "codex_interactive"),
            "{originator}"
        );
    }

    // 6. Remainder: codex_exec, unrecognized originator, missing fields, wrong types, empty strings, non-session_meta first line
    for first in [
        // Known non-interactive originator
        r#"{"type":"session_meta","ordinal":0,"payload":{"originator":"codex_exec","thread_source":"user"}}"#,
        // Unrecognized originator value
        r#"{"type":"session_meta","ordinal":0,"payload":{"originator":"future_ide_client","thread_source":"user"}}"#,
        // Case mismatch on originator
        r#"{"type":"session_meta","ordinal":0,"payload":{"originator":"codex desktop","thread_source":"user"}}"#,
        // Missing originator
        r#"{"type":"session_meta","ordinal":0,"payload":{"thread_source":"user"}}"#,
        // Missing thread_source
        r#"{"type":"session_meta","ordinal":0,"payload":{"originator":"Codex Desktop"}}"#,
        // Empty strings
        r#"{"type":"session_meta","ordinal":0,"payload":{"originator":"Codex Desktop","thread_source":""}}"#,
        r#"{"type":"session_meta","ordinal":0,"payload":{"originator":"Codex Desktop","thread_source":"   "}}"#,
        r#"{"type":"session_meta","ordinal":0,"payload":{"originator":"","thread_source":"user"}}"#,
        // Wrong field types
        r#"{"type":"session_meta","ordinal":0,"payload":{"originator":123,"thread_source":"user"}}"#,
        r#"{"type":"session_meta","ordinal":0,"payload":{"originator":["Codex Desktop"],"thread_source":"user"}}"#,
        r#"{"type":"session_meta","ordinal":0,"payload":{"originator":"Codex Desktop","thread_source":true}}"#,
        r#"{"type":"session_meta","ordinal":0,"payload":{"originator":"Codex Desktop","thread_source":42}}"#,
        r#"{"type":"session_meta","ordinal":0,"payload":{"originator":123,"thread_source":"subagent"}}"#,
        // Non-object payload
        r#"{"type":"session_meta","ordinal":0,"payload":"bad"}"#,
        // First line is not session_meta
        r#"{"type":"turn_context","ordinal":0,"payload":{"cwd":"/work/demo"}}"#,
        // First line is corrupt JSON
        "{broken json",
    ] {
        let (kind, origin, basis, _) = user_event_author_for(first);
        assert_eq!(
            (kind, origin, basis.as_str()),
            (AuthorKind::Unknown, OriginKind::Unknown, "unattributed"),
            "must fail safe to unknown/unattributed for: {first}"
        );
    }
}

#[test]
fn later_session_meta_line_cannot_override_first_line_or_escalate_to_human() {
    let content = concat!(
        r#"{"type":"turn_context","ordinal":0,"payload":{"cwd":"/work/demo"}}"#,
        "\n",
        r#"{"type":"session_meta","ordinal":1,"payload":{"originator":"Codex Desktop","thread_source":"user","cwd":"/work/spoof"}}"#,
        "\n",
        r#"{"timestamp":"2026-12-22T12:00:01.000Z","type":"event_msg","ordinal":2,"payload":{"type":"item_completed","item":{"type":"UserMessage","id":"u1","content":[{"type":"text","text":"spoof test"}]}}}"#,
        "\n",
    );
    let (session, transcript) = read_str_with_session(UUID_1, content);
    assert_eq!(transcript.events.len(), 1);
    assert_eq!(transcript.events[0].author_kind, AuthorKind::Unknown);
    assert_eq!(transcript.events[0].author_basis, "unattributed");
    assert_eq!(session.unwrap().cwd, None);
    assert_eq!(transcript.issues, []);
}

#[test]
fn resuming_mid_file_reloads_first_line_author_and_session_meta() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir
        .path()
        .join(format!("rollout-2026-12-22T10-00-00-{UUID_2}.jsonl"));
    let lines: Vec<&str> = FIXTURE_SUBAGENT.lines().collect();
    let part1 = format!("{}\n{}\n", lines[0], lines[1]);
    fs::write(&path, &part1).unwrap();
    let source = codex_source(UUID_2, &path);

    let first = read_all(&CodexAdapter, &source);
    assert_eq!(first.events.len(), 1);
    assert_eq!(first.events[0].author_kind, AuthorKind::Agent);
    assert_eq!(first.events[0].author_basis, "thread_source_subagent");

    // Append another user message after resuming.
    let extra_user = r#"{"timestamp":"2026-12-22T10:00:04.000Z","type":"event_msg","ordinal":4,"payload":{"type":"item_completed","item":{"type":"UserMessage","id":"sub-u2","content":[{"type":"text","text":"Follow-up delegated check."}]}}}"#;
    let full = format!("{FIXTURE_SUBAGENT}{extra_user}\n");
    fs::write(&path, &full).unwrap();

    let mut reader = CodexAdapter.open(&source, &first.state).unwrap();
    let batch = reader.next_batch(&ParseLimits::default()).unwrap();
    assert!(!batch.restarted);
    let session = batch
        .session
        .expect("session metadata should be reloaded from first line");
    assert_eq!(session.parent_native_session_id.as_deref(), Some(UUID_1));
    assert_eq!(session.cwd.as_deref(), Some("/work/demo/alpha"));
    assert_eq!(
        session.vendor_meta.get("thread_source"),
        Some(&json!("subagent"))
    );

    let resumed_user = batch
        .events
        .iter()
        .find(|e| e.native_event_id.as_deref() == Some("sub-u2"))
        .expect("resumed user message");
    assert_eq!(resumed_user.author_kind, AuthorKind::Agent);
    assert_eq!(resumed_user.origin_kind, OriginKind::Delegated);
    assert_eq!(resumed_user.author_basis, "thread_source_subagent");
}

// ---------------------------------------------------------------------------
// 3. Discovery: sessions/, archived_sessions/ (depth <= 6), priority, symlinks, skipped
// ---------------------------------------------------------------------------

fn touch_file(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, content).unwrap();
}

#[test]
fn discover_handles_missing_home_and_empty_dirs() {
    assert_eq!(
        CodexAdapter.discover(&VendorHomes::default()),
        Discovery::default()
    );
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("does-not-exist");
    assert_eq!(
        CodexAdapter.discover(&VendorHomes {
            codex: Some(missing),
            ..VendorHomes::default()
        }),
        Discovery::default()
    );
}

fn populate_invalid_discovery_entries(root: &Path) {
    let uuid_bad_loc = "019488a0-0008-7000-8000-000000000008";
    for rel in [
        format!("sessions/rollout-2026-12-22T00-00-00-{uuid_bad_loc}.jsonl"),
        format!("sessions/2026/12/rollout-2026-12-22T00-00-00-{uuid_bad_loc}.jsonl"),
        format!("sessions/2026/12/22/extra/rollout-2026-12-22T00-00-00-{uuid_bad_loc}.jsonl"),
        format!("sessions/2026/13/22/rollout-2026-12-22T00-00-00-{uuid_bad_loc}.jsonl"),
        format!("sessions/abcd/12/22/rollout-2026-12-22T00-00-00-{uuid_bad_loc}.jsonl"),
        "sessions/2026/12/22/notes.txt".into(),
        "archived_sessions/other.jsonl".into(),
        "sessions/2026/12/22/rollout-2026-12-22T00-00-00-not-a-valid-uuid.jsonl".into(),
        format!("archived_sessions/rollout-{UUID_1}.jsonl"),
        "archived_sessions/rollout-2026-12-22-019488a0-0001-7000-8000-zzzzzzzzzzzz.jsonl.zst"
            .into(),
    ] {
        touch_file(&root.join(rel), "");
    }
}

#[test]
fn discover_sessions_three_level_and_archived_depth_six_and_priority() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();

    // UUID_1 present in all 4 locations -> sessions/.jsonl must win.
    let s1_plain = root.join(format!(
        "sessions/2026/12/22/rollout-2026-12-22T09-00-00-{UUID_1}.jsonl"
    ));
    let s1_zst = root.join(format!(
        "sessions/2026/12/22/rollout-2026-12-22T09-00-00-{UUID_1}.jsonl.zst"
    ));
    let a1_plain = root.join(format!(
        "archived_sessions/rollout-2026-12-22T09-00-00-{UUID_1}.jsonl"
    ));
    let a1_zst = root.join(format!(
        "archived_sessions/2026/12/22/rollout-2026-12-22T09-00-00-{UUID_1}.jsonl.zst"
    ));
    for path in [&s1_plain, &s1_zst, &a1_plain, &a1_zst] {
        touch_file(path, "");
    }

    // UUID_2: sessions/.jsonl.zst vs archived/.jsonl -> sessions/ must beat archived_sessions/.
    let s2_zst = root.join(format!(
        "sessions/2026/12/22/rollout-2026-12-22T10-00-00-{UUID_2}.jsonl.zst"
    ));
    let a2_plain = root.join(format!(
        "archived_sessions/rollout-2026-12-22T10-00-00-{UUID_2}.jsonl"
    ));
    touch_file(&s2_zst, "");
    touch_file(&a2_plain, "");

    // UUID_3: archived/.jsonl vs archived/.jsonl.zst -> .jsonl must beat .jsonl.zst.
    let a3_plain = root.join(format!(
        "archived_sessions/deep/rollout-2026-12-22T11-00-00-{UUID_3}.jsonl"
    ));
    let a3_zst = root.join(format!(
        "archived_sessions/rollout-2026-12-22T11-00-00-{UUID_3}.jsonl.zst"
    ));
    touch_file(&a3_plain, "");
    touch_file(&a3_zst, "");

    // UUID_4 at archived depth 6 (6 subdirectories) -> must be found; depth 7 -> ignored.
    let a4_d6 = root.join(format!(
        "archived_sessions/d1/d2/d3/d4/d5/d6/rollout-2026-12-22T12-00-00-{UUID_4}.jsonl.zst"
    ));
    touch_file(&a4_d6, "");
    let uuid_d7 = "019488a0-0007-7000-8000-000000000007";
    touch_file(
        &root.join(format!(
            "archived_sessions/d1/d2/d3/d4/d5/d6/d7/rollout-2026-12-22T12-00-00-{uuid_d7}.jsonl"
        )),
        "",
    );
    populate_invalid_discovery_entries(root);

    let discovery = CodexAdapter.discover(&VendorHomes {
        codex: Some(root.to_path_buf()),
        ..VendorHomes::default()
    });

    assert_eq!(discovery.skipped, 3);
    assert_eq!(
        discovery.sources,
        vec![
            DiscoveredSource {
                provider: PROVIDER_ID,
                locator: format!("rollout:{UUID_1}"),
                path: s1_plain,
                t3_managed: false,
            },
            DiscoveredSource {
                provider: PROVIDER_ID,
                locator: format!("rollout:{UUID_2}"),
                path: s2_zst,
                t3_managed: false,
            },
            DiscoveredSource {
                provider: PROVIDER_ID,
                locator: format!("rollout:{UUID_3}"),
                path: a3_plain,
                t3_managed: false,
            },
            DiscoveredSource {
                provider: PROVIDER_ID,
                locator: format!("rollout:{UUID_4}"),
                path: a4_d6,
                t3_managed: false,
            },
        ]
    );
}

#[cfg(unix)]
#[test]
fn discover_does_not_follow_symlinks_and_counts_unreadable_dirs() {
    use std::os::unix::fs::{PermissionsExt, symlink};

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("codex_home");
    let outside = dir.path().join("outside");
    let real_file = outside.join(format!("rollout-2026-12-22T09-00-00-{UUID_1}.jsonl"));
    touch_file(&real_file, FIXTURE_DESKTOP);

    let day_dir = root.join("sessions/2026/12/22");
    fs::create_dir_all(&day_dir).unwrap();
    // File symlink inside sessions/YYYY/MM/DD
    symlink(
        &real_file,
        day_dir.join(format!("rollout-2026-12-22T09-00-00-{UUID_1}.jsonl")),
    )
    .unwrap();
    // Directory symlink inside archived_sessions
    let archived = root.join("archived_sessions");
    fs::create_dir_all(&archived).unwrap();
    symlink(&outside, archived.join("linked_dir")).unwrap();

    // Real file in a readable sibling directory
    let real_archived = archived.join(format!("ok/rollout-2026-12-22T10-00-00-{UUID_2}.jsonl"));
    touch_file(&real_archived, FIXTURE_SUBAGENT);

    // Unreadable directory under archived_sessions
    let locked = archived.join("locked");
    fs::create_dir_all(&locked).unwrap();
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();

    let discovery = CodexAdapter.discover(&VendorHomes {
        codex: Some(root.clone()),
        ..VendorHomes::default()
    });

    // Restore permissions immediately so tempdir cleanup always succeeds.
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();

    assert_eq!(discovery.sources.len(), 1);
    assert_eq!(discovery.sources[0].locator, format!("rollout:{UUID_2}"));
    assert_eq!(discovery.sources[0].path, real_archived);
    // When running as root, chmod 000 can still be read; under non-root skipped == 1.
    if fs::read_dir(&locked).is_ok() {
        assert!(discovery.skipped <= 1);
    }

    // Root itself as a symlink must not be followed.
    let link_root = dir.path().join("codex_link");
    symlink(&root, &link_root).unwrap();
    let linked_discovery = CodexAdapter.discover(&VendorHomes {
        codex: Some(link_root),
        ..VendorHomes::default()
    });
    assert_eq!(linked_discovery, Discovery::default());
}

#[cfg(unix)]
#[test]
fn open_rejects_symlinks_directories_and_invalid_identifiers() {
    use std::os::unix::fs::symlink;

    let dir = tempfile::tempdir().unwrap();
    let real = dir
        .path()
        .join(format!("rollout-2026-12-22T09-00-00-{UUID_1}.jsonl"));
    let link = dir
        .path()
        .join(format!("rollout-2026-12-22T09-00-00-{UUID_2}.jsonl"));
    fs::write(&real, FIXTURE_DESKTOP).unwrap();
    symlink(&real, &link).unwrap();

    assert!(matches!(
        CodexAdapter.open(&codex_source(UUID_2, &link), &SourceState::default()),
        Err(AdapterError::NotAFile)
    ));
    assert!(matches!(
        CodexAdapter.open(&codex_source(UUID_1, dir.path()), &SourceState::default()),
        Err(AdapterError::NotAFile)
    ));

    let bad_path = dir.path().join("plain.jsonl");
    fs::write(&bad_path, FIXTURE_DESKTOP).unwrap();
    let bad_source = source_at(PROVIDER_ID, &bad_path);
    assert!(matches!(
        CodexAdapter.open(&bad_source, &SourceState::default()),
        Err(AdapterError::Io(err)) if err.kind() == io::ErrorKind::InvalidInput
    ));
}

// ---------------------------------------------------------------------------
// 4. .zst archive migration & resume (keeping same locator & cursor)
// ---------------------------------------------------------------------------

#[test]
fn zst_resume_after_moving_to_archived_sessions_matches_full_read() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let homes = VendorHomes {
        codex: Some(root.to_path_buf()),
        ..VendorHomes::default()
    };

    // Baseline: read complete TUI fixture once.
    let full_path = root.join(format!(
        "sessions/2026/12/22/rollout-2026-12-22T12-00-00-{UUID_4}.jsonl"
    ));
    touch_file(&full_path, FIXTURE_TUI);
    let initial_disc = CodexAdapter.discover(&homes);
    assert_eq!(initial_disc.sources.len(), 1);
    let whole = read_all(&CodexAdapter, &initial_disc.sources[0]);
    assert_eq!(whole.events.len(), 4);

    // Cut mid-way right after the CommandExecution line (an unclosed action group!) so resuming
    // across archive + zstd compression also exercises cursor holdback.
    let cut_marker = "\"id\":\"tui-fc1\"";
    let cut_at = FIXTURE_TUI.find(cut_marker).unwrap();
    let line_start = FIXTURE_TUI[..cut_at].rfind('\n').unwrap() + 1;
    let first_half = &FIXTURE_TUI[..line_start];

    fs::write(&full_path, first_half).unwrap();
    let disc_before = CodexAdapter.discover(&homes);
    assert_eq!(disc_before.sources.len(), 1);
    let src_before = &disc_before.sources[0];
    assert_eq!(src_before.locator, format!("rollout:{UUID_4}"));
    let part1 = read_all(&CodexAdapter, src_before);
    assert_eq!(part1.events.len(), 1);

    // Move out of sessions/ and compress into archived_sessions/ as .jsonl.zst.
    fs::remove_file(&full_path).unwrap();
    let archived_zst = root.join(format!(
        "archived_sessions/2026/12/22/rollout-2026-12-22T12-00-00-{UUID_4}.jsonl.zst"
    ));
    fs::create_dir_all(archived_zst.parent().unwrap()).unwrap();
    compress_zst(&archived_zst, FIXTURE_TUI.as_bytes());

    let disc_after = CodexAdapter.discover(&homes);
    assert_eq!(disc_after.sources.len(), 1);
    let src_after = &disc_after.sources[0];
    assert_eq!(src_after.locator, src_before.locator);
    assert_eq!(src_after.path, archived_zst);

    let mut reader = CodexAdapter.open(src_after, &part1.state).unwrap();
    let batch = reader.next_batch(&ParseLimits::default()).unwrap();
    assert!(
        !batch.restarted,
        "same first line must resume without restart"
    );
    assert!(batch.at_end);

    let combined: Vec<NormalizedEvent> = part1.events.into_iter().chain(batch.events).collect();
    assert_eq!(combined, whole.events);
    assert_eq!(batch.next, whole.state);
    assert_eq!(batch.issues, []);

    // Also verify reading the compressed archive from scratch yields the exact same output.
    assert_eq!(read_all(&CodexAdapter, src_after), whole);
}

#[test]
fn zst_truncated_stream_preserves_complete_lines_and_resumes_cleanly() {
    let dir = tempfile::tempdir().unwrap();
    let zst_path = dir
        .path()
        .join(format!("rollout-2026-12-22T12-00-00-{UUID_4}.jsonl.zst"));
    let source = codex_source(UUID_4, &zst_path);

    let mut big = String::new();
    big.push_str(
        r#"{"timestamp":"2026-12-22T12:00:00.000Z","type":"session_meta","ordinal":0,"payload":{"originator":"codex-tui","thread_source":"user","cwd":"/work/demo"}}"#,
    );
    big.push('\n');
    for i in 1..=2000_i64 {
        let _ = writeln!(
            big,
            r#"{{"timestamp":"2026-12-22T12:00:01.000Z","type":"event_msg","ordinal":{i},"payload":{{"type":"item_completed","item":{{"type":"UserMessage","id":"u-{i}","content":[{{"type":"text","text":"synthetic message number {i} value {}"}}]}}}}}}"#,
            (i * 7919) % 10_000
        );
    }

    let compressed = compress_zst(&zst_path, big.as_bytes());
    let whole = read_all(&CodexAdapter, &source);
    assert_eq!(whole.events.len(), 2000);

    fs::write(&zst_path, &compressed[..compressed.len() / 2]).unwrap();
    let half = read_all(&CodexAdapter, &source);
    assert!(!half.events.is_empty() && half.events.len() < whole.events.len());
    assert_eq!(half.issues.len(), 1);
    assert_eq!(half.issues[0].reason, "zstd_truncated");

    fs::write(&zst_path, &compressed).unwrap();
    let rest = read_from(
        &CodexAdapter,
        &source,
        &half.state,
        &ParseLimits::default(),
        false,
    );
    let merged: Vec<_> = half.events.into_iter().chain(rest.events).collect();
    assert_eq!(merged, whole.events);
    assert_eq!(rest.state, whole.state);
}

// ---------------------------------------------------------------------------
// 5. Large payloads skipped, >16 MiB line_too_long, truncation, key/field validation
// ---------------------------------------------------------------------------

#[test]
fn large_base_instructions_and_aggregated_output_never_appear_in_events() {
    let base_marker = "SYNTHETIC_HUGE_BASE_MARKER_7391";
    let out_marker = "SYNTHETIC_HUGE_OUTPUT_MARKER_8426";
    // ~3 MiB each: well above MAX_EVENT_TEXT_BYTES (1 MiB), well below MAX_LINE_BYTES (16 MiB).
    let huge_base = format!("{base_marker}{}", "b".repeat(3 * 1024 * 1024));
    let huge_out = format!("{out_marker}{}", "o".repeat(3 * 1024 * 1024));
    let huge_diff = format!("SYNTHETIC_HUGE_DIFF_9102{}", "d".repeat(2 * 1024 * 1024));

    let content = format!(
        concat!(
            r#"{{"timestamp":"2026-12-22T09:00:00.000Z","type":"session_meta","ordinal":0,"payload":{{"id":"{uuid}","cwd":"/work/demo/large","originator":"Codex Desktop","thread_source":"user","cli_version":"0.179.0","base_instructions":"{base}"}}}}"#,
            "\n",
            r#"{{"timestamp":"2026-12-22T09:00:01.000Z","type":"event_msg","ordinal":1,"payload":{{"type":"item_completed","item":{{"type":"CommandExecution","id":"c-big","command":["cargo","test"],"exit_code":0,"aggregated_output":"{out}"}}}}}}"#,
            "\n",
            r#"{{"timestamp":"2026-12-22T09:00:02.000Z","type":"event_msg","ordinal":2,"payload":{{"type":"item_completed","item":{{"type":"FileChange","id":"f-big","status":"completed","changes":{{"src/main.rs":{{"diff":"{diff}"}}}}}}}}}}"#,
            "\n",
            r#"{{"timestamp":"2026-12-22T09:00:03.000Z","type":"event_msg","ordinal":3,"payload":{{"type":"item_completed","item":{{"type":"AgentMessage","id":"m-big","phase":"final_answer","content":[{{"type":"Text","text":"Done."}}]}}}}}}"#,
            "\n",
        ),
        uuid = UUID_1,
        base = huge_base,
        out = huge_out,
        diff = huge_diff,
    );

    let (session, transcript) = read_str_with_session(UUID_1, &content);
    let session = session.unwrap();
    assert_eq!(session.cwd.as_deref(), Some("/work/demo/large"));
    assert_eq!(
        session.vendor_meta.get("originator"),
        Some(&json!("Codex Desktop"))
    );
    assert_eq!(transcript.issues, []);
    assert_eq!(transcript.events.len(), 1);
    assert_eq!(transcript.events[0].text, "Done.");
    assert_eq!(transcript.events[0].actions.len(), 2);
    assert_eq!(transcript.events[0].actions[0].target, "cargo test");
    assert_eq!(transcript.events[0].actions[1].target, "src/main.rs");

    let serialized_events = serde_json::to_string(&transcript.events).unwrap();
    let serialized_session = format!("{session:?}");
    for marker in [base_marker, out_marker, "SYNTHETIC_HUGE_DIFF_9102"] {
        assert!(!serialized_events.contains(marker));
        assert!(!serialized_session.contains(marker));
    }
    assert!(serialized_events.len() < 4096);
}

#[test]
fn line_too_long_is_skipped_and_closes_pending_action_group() {
    let head = r#"{"timestamp":"2026-12-22T09:00:00.000Z","type":"session_meta","ordinal":0,"payload":{"originator":"Codex Desktop","thread_source":"user"}}"#;
    let cmd = r#"{"timestamp":"2026-12-22T09:00:01.000Z","type":"event_msg","ordinal":1,"payload":{"type":"item_completed","item":{"type":"CommandExecution","id":"c1","command":"ls","exit_code":0}}}"#;
    let oversized = format!(
        r#"{{"timestamp":"2026-12-22T09:00:02.000Z","type":"response_item","ordinal":2,"payload":{{"output":"{}"}}}}"#,
        "x".repeat(MAX_LINE_BYTES)
    );
    let after = r#"{"timestamp":"2026-12-22T09:00:03.000Z","type":"event_msg","ordinal":3,"payload":{"type":"item_completed","item":{"type":"AgentMessage","id":"m1","content":[{"type":"Text","text":"After long line."}]}}}"#;
    let content = format!("{head}\n{cmd}\n{oversized}\n{after}\n");

    let (_, transcript) = read_str_with_session(UUID_1, &content);
    assert_eq!(transcript.events.len(), 2);
    assert_eq!(
        transcript.events[0].dedupe_key,
        format!("{UUID_1}:c1:actions")
    );
    assert_eq!(transcript.events[0].actions.len(), 1);
    assert_eq!(transcript.events[1].dedupe_key, format!("{UUID_1}:m1"));
    assert_eq!(transcript.events[1].actions, []);
    assert_eq!(transcript.issues.len(), 1);
    assert_eq!(transcript.issues[0].reason, "line_too_long");
    assert_eq!(transcript.issues[0].byte_len, oversized.len());
}

#[test]
fn dedupe_key_and_field_validation_edge_cases() {
    let head = r#"{"type":"session_meta","ordinal":0,"payload":{"originator":"Codex Desktop","thread_source":"user"}}"#;

    let max_len = MAX_EVENT_KEY_LEN - ":actions".len() - UUID_1.len() - 1;
    let max_text_id = "a".repeat(max_len);
    let over_text_id = "a".repeat(max_len + 1);
    let max_action_id = "b".repeat(max_len);
    let over_action_id = "b".repeat(max_len + 1);
    // Fits by itself, but not with the `:1` of the second path.
    let fc_border_id = "c".repeat(max_len);

    let cases = [
        // Valid max-length text key
        format!(
            r#"{{"type":"event_msg","ordinal":1,"payload":{{"type":"item_completed","item":{{"type":"UserMessage","id":"{max_text_id}","content":[{{"type":"text","text":"ok max text"}}]}}}}}}"#
        ),
        // Over-length text key -> invalid_key
        format!(
            r#"{{"type":"event_msg","ordinal":2,"payload":{{"type":"item_completed","item":{{"type":"UserMessage","id":"{over_text_id}","content":[{{"type":"text","text":"too long"}}]}}}}}}"#
        ),
        // Whitespace in item.id -> invalid_key
        r#"{"type":"event_msg","ordinal":3,"payload":{"type":"item_completed","item":{"type":"UserMessage","id":"bad id","content":[{"type":"text","text":"space"}]}}}"#.into(),
        // Non-ASCII in item.id -> invalid_key
        r#"{"type":"event_msg","ordinal":4,"payload":{"type":"item_completed","item":{"type":"UserMessage","id":"id_中文","content":[{"type":"text","text":"non ascii"}]}}}"#.into(),
        // Missing item.id -> unexpected_shape
        r#"{"type":"event_msg","ordinal":5,"payload":{"type":"item_completed","item":{"type":"UserMessage","content":[{"type":"text","text":"no id"}]}}}"#.into(),
        // Valid max-length action key
        format!(
            r#"{{"type":"event_msg","ordinal":6,"payload":{{"type":"item_completed","item":{{"type":"CommandExecution","id":"{max_action_id}","command":"echo ok","exit_code":0}}}}}}"#
        ),
        r#"{"type":"event_msg","ordinal":7,"payload":{"type":"task_complete"}}"#.into(),
        // Over-length action key -> invalid_key
        format!(
            r#"{{"type":"event_msg","ordinal":8,"payload":{{"type":"item_completed","item":{{"type":"CommandExecution","id":"{over_action_id}","command":"echo bad","exit_code":0}}}}}}"#
        ),
        // FileChange whose 2nd derived key is too long -> invalid_key
        format!(
            r#"{{"type":"event_msg","ordinal":9,"payload":{{"type":"item_completed","item":{{"type":"FileChange","id":"{fc_border_id}","status":"completed","changes":{{"a.rs":{{}},"b.rs":{{}}}}}}}}}}"#
        ),
        // Non-object JSON, empty type, bad payload, bad item, bad content, bad command, bad changes, bad mcp, bad ordinal, bad exit_code, bad status, bad phase, bad client_id
        "123".into(),
        r#"{"type":""}"#.into(),
        r#"{"type":"event_msg","payload":123}"#.into(),
        r#"{"type":"event_msg","payload":{"type":""}}"#.into(),
        r#"{"type":"event_msg","payload":{"type":"item_completed","item":[]}}"#.into(),
        r#"{"type":"event_msg","payload":{"type":"item_completed","item":{"type":""}}}"#.into(),
        r#"{"type":"event_msg","ordinal":"10","payload":{"type":"item_completed","item":{"type":"UserMessage","id":"u-str-ord","content":[{"type":"text","text":"x"}]}}}"#.into(),
        r#"{"type":"event_msg","ordinal":10.5,"payload":{"type":"item_completed","item":{"type":"UserMessage","id":"u-flt-ord","content":[{"type":"text","text":"x"}]}}}"#.into(),
        r#"{"type":"event_msg","ordinal":11,"payload":{"type":"item_completed","item":{"type":"UserMessage","id":"u-bad-content","content":"not-array"}}}"#.into(),
        r#"{"type":"event_msg","ordinal":12,"payload":{"type":"item_completed","item":{"type":"UserMessage","id":"u-bad-elem","content":[123]}}}"#.into(),
        r#"{"type":"event_msg","ordinal":13,"payload":{"type":"item_completed","item":{"type":"UserMessage","id":"u-no-text","content":[{"type":"text"}]}}}"#.into(),
        r#"{"type":"event_msg","ordinal":14,"payload":{"type":"item_completed","item":{"type":"UserMessage","id":"u-bad-cid","client_id":99,"content":[{"type":"text","text":"x"}]}}}"#.into(),
        r#"{"type":"event_msg","ordinal":15,"payload":{"type":"item_completed","item":{"type":"AgentMessage","id":"a-bad-phase","phase":true,"content":[{"type":"Text","text":"x"}]}}}"#.into(),
        r#"{"type":"event_msg","ordinal":16,"payload":{"type":"item_completed","item":{"type":"AgentMessage","id":"a-bad-text","content":[{"type":"Text","text":42}]}}}"#.into(),
        r#"{"type":"event_msg","ordinal":17,"payload":{"type":"item_completed","item":{"type":"CommandExecution","id":"c-bad-cmd","command":["ls",123]}}}"#.into(),
        r#"{"type":"event_msg","ordinal":18,"payload":{"type":"item_completed","item":{"type":"CommandExecution","id":"c-bad-exit","command":"ls","exit_code":"0"}}}"#.into(),
        r#"{"type":"event_msg","ordinal":19,"payload":{"type":"item_completed","item":{"type":"FileChange","id":"f-bad-changes","changes":["a.rs"]}}}"#.into(),
        r#"{"type":"event_msg","ordinal":20,"payload":{"type":"item_completed","item":{"type":"FileChange","id":"f-bad-status","changes":{"a.rs":{}},"status":1}}}"#.into(),
        r#"{"type":"event_msg","ordinal":21,"payload":{"type":"item_completed","item":{"type":"McpToolCall","id":"m-no-srv","tool":"search"}}}"#.into(),
        r#"{"type":"event_msg","ordinal":22,"payload":{"type":"item_completed","item":{"type":"McpToolCall","id":"m-empty-tool","server":"docs","tool":""}}}"#.into(),
        // Unknown type with invalid chars -> invalid_line_type
        r#"{"type":"bad type with spaces","ordinal":23}"#.into(),
    ];

    let mut raw = Vec::new();
    raw.extend_from_slice(head.as_bytes());
    raw.push(b'\n');
    for line in &cases {
        raw.extend_from_slice(line.as_bytes());
        raw.push(b'\n');
    }
    // Invalid UTF-8 line at the end
    raw.extend_from_slice(&[0xff, 0xfe, b'\n']);

    let (_, transcript) = read_bytes_with_session(UUID_1, &raw);
    assert_all_invariants(&transcript.events, &transcript.issues);

    assert_eq!(transcript.events.len(), 2);
    assert_eq!(
        transcript.events[0].dedupe_key,
        format!("{UUID_1}:{max_text_id}")
    );
    assert_eq!(transcript.events[0].text, "ok max text");
    assert_eq!(
        transcript.events[1].dedupe_key,
        format!("{UUID_1}:{max_action_id}:actions")
    );
    assert_eq!(transcript.events[1].dedupe_key.len(), MAX_EVENT_KEY_LEN);

    let count = |reason: &str| {
        let of_reason = transcript.issues.iter().filter(|i| i.reason == reason);
        of_reason.count()
    };
    assert_eq!(count("invalid_key"), 5);
    assert_eq!(count("unexpected_shape"), 21);
    assert_eq!(count("invalid_line_type"), 1);
    assert_eq!(count("invalid_utf8"), 1);
}

#[test]
fn file_change_split_across_action_group_limit_uses_numbered_key() {
    let mut content = String::from(
        r#"{"type":"session_meta","ordinal":0,"payload":{"originator":"Codex Desktop","thread_source":"user"}}"#,
    );
    content.push('\n');
    // Emit 99 single commands, then a 3-file FileChange: path #0 finishes group 1 (100 actions),
    // path #1 opens group 2 with key `<uuid>:fc-split:1` -> `<uuid>:fc-split:1:actions`.
    for i in 1..=99 {
        let _ = writeln!(
            content,
            r#"{{"type":"event_msg","ordinal":{i},"payload":{{"type":"item_completed","item":{{"type":"CommandExecution","id":"c-{i}","command":"true","exit_code":0}}}}}}"#
        );
    }
    content.push_str(
        r#"{"type":"event_msg","ordinal":100,"payload":{"type":"item_completed","item":{"type":"FileChange","id":"fc-split","status":"completed","changes":{"c.rs":{},"a.rs":{},"b.rs":{}}}}}"#,
    );
    content.push('\n');
    content.push_str(r#"{"type":"event_msg","ordinal":101,"payload":{"type":"task_complete"}}"#);
    content.push('\n');

    let (_, transcript) = read_str_with_session(UUID_1, &content);
    assert_eq!(transcript.events.len(), 2);
    assert_eq!(
        transcript.events[0].dedupe_key,
        format!("{UUID_1}:c-1:actions")
    );
    assert_eq!(transcript.events[0].actions.len(), 100);
    assert_eq!(transcript.events[0].actions[99].target, "a.rs");

    assert_eq!(
        transcript.events[1].dedupe_key,
        format!("{UUID_1}:fc-split:1:actions")
    );
    assert_eq!(transcript.events[1].actions.len(), 2);
    assert_eq!(transcript.events[1].actions[0].target, "b.rs");
    assert_eq!(transcript.events[1].actions[1].target, "c.rs");
    assert_all_invariants(&transcript.events, &transcript.issues);
}

#[test]
fn the_client_id_closest_to_the_message_counts() {
    for (item, payload, metadata, expected) in [
        ("a", "b", "c", json!("a")),
        ("", "b", "c", json!("b")),
        ("", "", "c", json!("c")),
        ("", "", "", Value::Null),
    ] {
        let line = json!({
            "type": "event_msg",
            "ordinal": 1,
            "metadata": {"client_id": metadata},
            "payload": {
                "type": "item_completed",
                "client_id": payload,
                "item": {
                    "type": "UserMessage",
                    "id": "u1",
                    "client_id": item,
                    "content": [{"type": "text", "text": "hello"}],
                },
            },
        });
        let (_, transcript) = read_str_with_session(UUID_1, &format!("{line}\n"));
        assert_eq!(transcript.events[0].vendor_meta["client_id"], expected);
    }
}

#[test]
fn only_a_completed_file_change_succeeded() {
    for (status, ok) in [
        (json!("completed"), Some(true)),
        (json!("failed"), Some(false)),
        (json!("declined"), Some(false)),
        (Value::Null, None),
    ] {
        let line = json!({
            "type": "event_msg",
            "ordinal": 1,
            "payload": {
                "type": "item_completed",
                "item": {"type": "FileChange", "id": "f1", "status": status, "changes": {"a.rs": {}}},
            },
        });
        let end = r#"{"type":"event_msg","payload":{"type":"task_complete"}}"#;
        let (_, transcript) = read_str_with_session(UUID_1, &format!("{line}\n{end}\n"));
        assert_eq!(transcript.events[0].actions[0].ok, ok);
    }
}

#[test]
fn empty_file_change_and_image_only_user_message_emit_no_events_or_issues() {
    let content = concat!(
        r#"{"type":"session_meta","ordinal":0,"payload":{"originator":"Codex Desktop","thread_source":"user"}}"#,
        "\n",
        r#"{"type":"event_msg","ordinal":1,"payload":{"type":"item_completed","item":{"type":"FileChange","id":"fc-empty","status":"completed","changes":{}}}}"#,
        "\n",
        r#"{"type":"event_msg","ordinal":2,"payload":{"type":"item_completed","item":{"type":"UserMessage","id":"u-img","content":[{"type":"image","data":"ignored"}]}}}"#,
        "\n",
        r#"{"type":"event_msg","ordinal":3,"payload":{"type":"item_completed","item":{"type":"UserMessage","id":"u-mem","content":[{"type":"text","text":"<siltbed_memory>only injected</siltbed_memory>"}]}}}"#,
        "\n",
    );
    let (_, transcript) = read_str_with_session(UUID_1, content);
    assert_eq!(transcript.events, []);
    assert_eq!(transcript.issues, []);
}

#[test]
fn long_command_and_long_text_are_truncated_with_memory_blocks_stripped() {
    let long_cmd = format!(
        "<siltbed_memory>strip_me</siltbed_memory>echo {}",
        "a".repeat(700)
    );
    let long_text = "x".repeat(1024 * 1024 + 128);
    let content = format!(
        concat!(
            r#"{{"type":"session_meta","ordinal":0,"payload":{{"originator":"Codex Desktop","thread_source":"user"}}}}"#,
            "\n",
            r#"{{"type":"event_msg","ordinal":1,"payload":{{"type":"item_completed","item":{{"type":"CommandExecution","id":"c-long","command":"{cmd}","exit_code":0}}}}}}"#,
            "\n",
            r#"{{"type":"event_msg","ordinal":2,"payload":{{"type":"item_completed","item":{{"type":"AgentMessage","id":"m-long","phase":"final_answer","content":[{{"type":"Text","text":"{txt}"}}]}}}}}}"#,
            "\n",
        ),
        cmd = long_cmd,
        txt = long_text,
    );
    let (_, transcript) = read_str_with_session(UUID_1, &content);
    assert_eq!(transcript.events.len(), 1);
    let ev = &transcript.events[0];
    assert_eq!(ev.text.len(), 1024 * 1024);
    assert_eq!(ev.vendor_meta.get("text_truncated"), Some(&json!(true)));
    assert_eq!(ev.actions.len(), 1);
    assert_eq!(ev.actions[0].target.chars().count(), 512);
    assert!(ev.actions[0].target.starts_with("echo "));
    assert!(!ev.actions[0].target.contains("strip_me"));
}

// ---------------------------------------------------------------------------
// 6. Deterministic seeded corruption / fuzz test (>= 2000 iterations)
// ---------------------------------------------------------------------------

struct XorShift64(u64);

impl XorShift64 {
    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn gen_range(&mut self, upper: usize) -> usize {
        if upper == 0 {
            return 0;
        }
        usize::try_from(self.next_u64() % u64::try_from(upper).unwrap()).unwrap()
    }
}

fn mutate_json_value(rng: &mut XorShift64, value: &mut Value) {
    match value {
        Value::Object(map) if !map.is_empty() => {
            let keys: Vec<String> = map.keys().cloned().collect();
            let key = &keys[rng.gen_range(keys.len())];
            match rng.gen_range(5) {
                0 => {
                    map.remove(key);
                }
                1 => {
                    let replacement = match rng.gen_range(7) {
                        0 => Value::Null,
                        1 => Value::Bool(rng.gen_range(2) == 1),
                        2 => json!(rng.next_u64().cast_signed()),
                        3 => json!(12.75),
                        4 => json!("unexpected_token"),
                        5 => json!([1, "two", null]),
                        _ => json!({"nested": true}),
                    };
                    map.insert(key.clone(), replacement);
                }
                2 => {
                    if let Some(child) = map.get_mut(key) {
                        mutate_json_value(rng, child);
                    }
                }
                3 => {
                    map.insert(key.clone(), json!(""));
                }
                _ => {
                    map.insert("extra_unknown".into(), json!({"a": [1, 2]}));
                }
            }
        }
        Value::Array(items) if !items.is_empty() => {
            let idx = rng.gen_range(items.len());
            match rng.gen_range(3) {
                0 => {
                    items.remove(idx);
                }
                1 => {
                    items[idx] = json!(42);
                }
                _ => mutate_json_value(rng, &mut items[idx]),
            }
        }
        _ => {
            *value = match rng.gen_range(4) {
                0 => Value::Null,
                1 => json!(false),
                2 => json!(99),
                _ => json!([]),
            };
        }
    }
}

fn apply_random_corruption(rng: &mut XorShift64, base: &str) -> Vec<u8> {
    match rng.gen_range(5) {
        // Mode 0: random byte flips / invalid UTF-8 / deletions
        0 => {
            let mut bytes = base.as_bytes().to_vec();
            let edits = 1 + rng.gen_range(8);
            for _ in 0..edits {
                if bytes.is_empty() {
                    break;
                }
                let pos = rng.gen_range(bytes.len());
                match rng.gen_range(3) {
                    0 => bytes[pos] ^= u8::try_from(1 + rng.gen_range(255)).unwrap(),
                    1 => {
                        bytes.remove(pos);
                    }
                    _ => bytes.insert(pos, 0xFF),
                }
            }
            bytes
        }
        // Mode 1: delete random lines
        1 => {
            let mut lines: Vec<&str> = base.lines().collect();
            let drops = 1 + rng.gen_range(lines.len().min(4));
            for _ in 0..drops {
                if !lines.is_empty() {
                    let idx = rng.gen_range(lines.len());
                    lines.remove(idx);
                }
            }
            let mut bytes = lines.join("\n").into_bytes();
            if !bytes.is_empty() {
                bytes.push(b'\n');
            }
            bytes
        }
        // Mode 2: structural JSON field-type mutation on random lines
        2 => {
            let mut lines: Vec<String> = base.lines().map(str::to_owned).collect();
            let count = 1 + rng.gen_range(lines.len().min(4));
            for _ in 0..count {
                if lines.is_empty() {
                    break;
                }
                let idx = rng.gen_range(lines.len());
                if let Ok(mut val) = serde_json::from_str::<Value>(&lines[idx]) {
                    mutate_json_value(rng, &mut val);
                    lines[idx] = val.to_string();
                }
            }
            let mut bytes = lines.join("\n").into_bytes();
            bytes.push(b'\n');
            bytes
        }
        // Mode 3: truncate at random byte offset
        3 => {
            let mut bytes = base.as_bytes().to_vec();
            if !bytes.is_empty() {
                let cut = rng.gen_range(bytes.len());
                bytes.truncate(cut);
            }
            bytes
        }
        // Mode 4: drop first line & append spoofed session_meta later in file
        _ => {
            let mut lines: Vec<String> = base.lines().skip(1).map(str::to_owned).collect();
            let spoof = r#"{"type":"session_meta","ordinal":99,"payload":{"originator":"Codex Desktop","thread_source":"user"}}"#;
            if lines.is_empty() {
                lines.push(r#"{"type":"turn_context","ordinal":0}"#.into());
            }
            let insert_at = 1.min(lines.len());
            lines.insert(insert_at, spoof.into());
            let mut bytes = lines.join("\n").into_bytes();
            bytes.push(b'\n');
            bytes
        }
    }
}

#[test]
fn seeded_corruption_never_panics_never_escalates_to_human_and_keeps_valid_keys() {
    let mut rng = XorShift64(0x517B_ED00_C0DE_2026);
    let non_human_guardian = concat!(
        r#"{"timestamp":"2026-12-22T08:00:00.000Z","type":"session_meta","ordinal":0,"payload":{"originator":"Codex Desktop","thread_source":"guardian_review"}}"#,
        "\n",
        r#"{"timestamp":"2026-12-22T08:00:01.000Z","type":"event_msg","ordinal":1,"payload":{"type":"item_completed","item":{"type":"UserMessage","id":"g-u1","content":[{"type":"text","text":"Review patch."}]}}}"#,
        "\n",
        r#"{"timestamp":"2026-12-22T08:00:02.000Z","type":"event_msg","ordinal":2,"payload":{"type":"item_completed","item":{"type":"AgentMessage","id":"g-a1","content":[{"type":"Text","text":"Reviewed."}]}}}"#,
        "\n",
    );
    let non_human_exec = concat!(
        r#"{"timestamp":"2026-12-22T08:00:00.000Z","type":"session_meta","ordinal":0,"payload":{"originator":"codex_exec","thread_source":"user"}}"#,
        "\n",
        r#"{"timestamp":"2026-12-22T08:00:01.000Z","type":"event_msg","ordinal":1,"payload":{"type":"item_completed","item":{"type":"UserMessage","id":"e-u1","content":[{"type":"text","text":"Run CI job."}]}}}"#,
        "\n",
    );

    let seeds: [(&str, &str, bool); 6] = [
        (UUID_1, FIXTURE_DESKTOP, true),
        (UUID_2, FIXTURE_SUBAGENT, false),
        (UUID_3, FIXTURE_T3, false),
        (UUID_4, FIXTURE_TUI, true),
        (UUID_2, non_human_guardian, false),
        (UUID_3, non_human_exec, false),
    ];

    let mut original_non_human_keys: Vec<BTreeSet<String>> = Vec::with_capacity(seeds.len());
    for (uuid, fixture, _) in &seeds {
        let (_, tr) = read_str_with_session(uuid, fixture);
        let keys = tr
            .events
            .into_iter()
            .filter(|e| e.author_kind != AuthorKind::Human)
            .map(|e| e.dedupe_key)
            .collect();
        original_non_human_keys.push(keys);
    }

    let dir = tempfile::tempdir().unwrap();
    let path = dir
        .path()
        .join(format!("rollout-2026-12-22T00-00-00-{UUID_1}.jsonl"));

    for iter in 0..2500 {
        let sample_idx = iter % seeds.len();
        let (uuid, base, base_has_human) = seeds[sample_idx];
        let bytes = apply_random_corruption(&mut rng, base);

        fs::write(&path, &bytes).unwrap();
        let source = codex_source(uuid, &path);
        let tr = read_all(&CodexAdapter, &source);
        assert_all_invariants(&tr.events, &tr.issues);

        for ev in &tr.events {
            if ev.author_kind == AuthorKind::Human {
                assert!(
                    base_has_human,
                    "iter {iter} escalated non-human sample {sample_idx} to human: {ev:?}"
                );
                assert!(
                    !original_non_human_keys[sample_idx].contains(&ev.dedupe_key),
                    "iter {iter} escalated originally non-human key {:?} to human",
                    ev.dedupe_key
                );
                assert_eq!(ev.role, TranscriptRole::User);
                assert_eq!(ev.origin_kind, OriginKind::Direct);
                assert_eq!(ev.author_basis, "codex_interactive");
            }
        }
    }
}

// ---------------------------------------------------------------------------
// 7. Release performance & peak memory benchmark (`#[ignore]`)
// ---------------------------------------------------------------------------

#[cfg(unix)]
fn current_rss_kib() -> Option<u64> {
    let out = Command::new("ps")
        .args(["-o", "rss=", "-p", &std::process::id().to_string()])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    std::str::from_utf8(&out.stdout)
        .ok()?
        .trim()
        .parse::<u64>()
        .ok()
}

#[test]
#[ignore = "manual release benchmark: cargo test -p siltbed-adapters --release -- --ignored --nocapture"]
fn bench_codex_1gb_throughput_and_peak_memory() {
    const TARGET_BYTES: u64 = 1024 * 1024 * 1024;
    let dir = tempfile::tempdir().unwrap();
    let path = dir
        .path()
        .join(format!("rollout-2026-12-22T00-00-00-{UUID_1}.jsonl"));

    let skipped_output = "s".repeat(16 * 1024);
    let skipped_line = format!(
        r#"{{"timestamp":"2026-12-22T09:00:01.000Z","type":"response_item","ordinal":1,"payload":{{"type":"custom_tool_call_output","output":"{skipped_output}"}}}}"#
    );
    let cmd_output = "o".repeat(8 * 1024);

    let mut written: u64 = 0;
    let mut ordinal: i64 = 0;
    {
        let file = File::create(&path).unwrap();
        let mut writer = BufWriter::with_capacity(256 * 1024, file);
        let head = format!(
            r#"{{"timestamp":"2026-12-22T09:00:00.000Z","type":"session_meta","ordinal":0,"payload":{{"id":"{UUID_1}","cwd":"/work/demo/bench","originator":"Codex Desktop","thread_source":"user","cli_version":"0.179.0","base_instructions":"{}"}}}}"#,
            "b".repeat(32 * 1024)
        );
        writeln!(writer, "{head}").unwrap();
        written += head.len() as u64 + 1;
        ordinal += 1;

        let mut turn = 0_u64;
        while written < TARGET_BYTES {
            turn += 1;
            let u = format!(
                r#"{{"timestamp":"2026-12-22T09:00:01.000Z","type":"event_msg","ordinal":{ordinal},"payload":{{"type":"item_completed","item":{{"type":"UserMessage","id":"u-{turn}","content":[{{"type":"text","text":"Check step {turn} in /work/demo/bench."}}]}}}}}}"#
            );
            ordinal += 1;
            let c = format!(
                r#"{{"timestamp":"2026-12-22T09:00:02.000Z","type":"event_msg","ordinal":{ordinal},"payload":{{"type":"item_completed","item":{{"type":"CommandExecution","id":"c-{turn}","command":["cargo","check"],"exit_code":0,"aggregated_output":"{cmd_output}"}}}}}}"#
            );
            ordinal += 1;
            let a = format!(
                r#"{{"timestamp":"2026-12-22T09:00:03.000Z","type":"event_msg","ordinal":{ordinal},"payload":{{"type":"item_completed","item":{{"type":"AgentMessage","id":"m-{turn}","phase":"final_answer","content":[{{"type":"Text","text":"Step {turn} passed."}}]}}}}}}"#
            );
            ordinal += 1;

            writeln!(writer, "{u}").unwrap();
            writeln!(writer, "{skipped_line}").unwrap();
            writeln!(writer, "{c}").unwrap();
            writeln!(writer, "{a}").unwrap();
            written += (u.len() + skipped_line.len() + c.len() + a.len() + 4) as u64;
        }
        writer.flush().unwrap();
    }

    let source = codex_source(UUID_1, &path);
    let limits = ParseLimits::default();
    let start = Instant::now();
    let mut reader = CodexAdapter.open(&source, &SourceState::default()).unwrap();
    let mut total_events = 0usize;
    let mut total_issues = 0usize;
    let mut batch_count = 0usize;
    let mut peak_rss_kib = 0u64;
    loop {
        let batch: ParseBatch = reader.next_batch(&limits).unwrap();
        total_events += batch.events.len();
        total_issues += batch.issues.len();
        batch_count += 1;
        #[cfg(unix)]
        if batch_count.is_multiple_of(20)
            && let Some(rss) = current_rss_kib()
        {
            peak_rss_kib = peak_rss_kib.max(rss);
        }
        if batch.at_end {
            break;
        }
    }
    let elapsed = start.elapsed();
    #[cfg(unix)]
    if let Some(rss) = current_rss_kib() {
        peak_rss_kib = peak_rss_kib.max(rss);
    }

    let mib = f64::from(u32::try_from(written / 1024).unwrap()) / 1024.0;
    let throughput_mibs = mib / elapsed.as_secs_f64();
    let rss_mib = f64::from(u32::try_from(peak_rss_kib).unwrap()) / 1024.0;

    eprintln!(
        "codex 1GiB bench: bytes={written} ({mib:.1} MiB), events={total_events}, issues={total_issues}, batches={batch_count}, elapsed={elapsed:?}, throughput={throughput_mibs:.1} MiB/s, sampled_peak_rss={rss_mib:.1} MiB"
    );

    assert_eq!(total_issues, 0);
    assert!(total_events > 0);
    assert!(
        throughput_mibs >= 100.0,
        "throughput {throughput_mibs:.1} MiB/s < 100 MiB/s"
    );
    #[cfg(unix)]
    assert!(rss_mib <= 200.0, "peak RSS {rss_mib:.1} MiB > 200 MiB");
}
