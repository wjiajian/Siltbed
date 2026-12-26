use std::collections::BTreeSet;
use std::fs;
use std::io::{BufWriter, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::Path;
use std::time::Instant;

use serde_json::{Map, Value, json};
use siltbed_core::ingest::{
    IngestIssue, NormalizedEvent, ToolAction, is_valid_event_key, is_valid_issue_line_type,
    is_valid_issue_shape, is_valid_snake_code,
};
use siltbed_core::model::{AuthorKind, OriginKind, QuotedSpan, TranscriptRole};

use super::*;
use crate::json::{MAX_COLLECTION_ELEMENTS, MAX_SHORT_FIELD_CHARS};
use crate::reader::MAX_LINE_BYTES;
use crate::testkit::{
    assert_interruptions_change_nothing, assert_tags_hide_text_however_split,
    passes_for_words_of_the_user, read_all, read_from,
};
use crate::{DiscoveredSource, ParseLimits, SourceState, TranscriptAdapter};

const FIXTURE_MULTI_TURN: &str =
    include_str!("../../../../fixtures/antigravity/multi_turn_full.jsonl");
const FIXTURE_SHELL_EDGES: &str =
    include_str!("../../../../fixtures/antigravity/shell_edges.jsonl");
const FIXTURE_TRUNCATED: &str = include_str!("../../../../fixtures/antigravity/truncated.jsonl");
const FIXTURE_MALFORMED: &str =
    include_str!("../../../../fixtures/antigravity/malformed_and_unknown.jsonl");

fn make_source(root: &Path, brain_id: &str, file_name: &str, t3_managed: bool) -> DiscoveredSource {
    let logs_dir = root
        .join("antigravity")
        .join("brain")
        .join(brain_id)
        .join(".system_generated")
        .join("logs");
    fs::create_dir_all(&logs_dir).unwrap();
    let path = logs_dir.join(file_name);
    DiscoveredSource {
        provider: "antigravity",
        locator: path.to_str().unwrap().to_owned(),
        native_session_id: brain_id.to_owned(),
        root: root.to_path_buf(),
        path,
        t3_managed,
    }
}

fn write_and_read(
    brain_id: &str,
    file_name: &str,
    t3_managed: bool,
    bytes: &[u8],
) -> (Option<SessionMeta>, crate::testkit::Transcript, i64) {
    let dir = tempfile::tempdir().unwrap();
    let source = make_source(dir.path(), brain_id, file_name, t3_managed);
    fs::write(&source.path, bytes).unwrap();
    let mut reader = AntigravityAdapter
        .open(&source, &SourceState::default())
        .unwrap();
    let batch = reader.next_batch(&ParseLimits::default()).unwrap();
    assert!(batch.at_end);
    let session = batch.session;
    let parser_version = batch.parser_version;
    let transcript = read_all(&AntigravityAdapter, &source);
    assert_eq!(transcript.events, batch.events);
    assert_eq!(transcript.issues, batch.issues);
    (session, transcript, parser_version)
}

fn ts(rfc3339: &str) -> Option<i64> {
    parse_rfc3339_ms(rfc3339)
}

fn expected_event(
    session_id: &str,
    dedupe_key: &str,
    ordinal: i64,
    role: TranscriptRole,
    author: (AuthorKind, OriginKind, &str),
    text: &str,
    occurred_at: &str,
) -> NormalizedEvent {
    NormalizedEvent {
        provider: "antigravity".into(),
        native_session_id: session_id.into(),
        dedupe_key: dedupe_key.into(),
        native_event_id: None,
        ordinal,
        role,
        author_kind: author.0,
        author_basis: author.2.into(),
        author_rule_version: 1,
        origin_kind: author.1,
        text: text.into(),
        quoted_spans: vec![],
        t3_quoted_spans: vec![],
        actions: vec![],
        vendor_meta: json!({}),
        parser_version: 2,
        occurred_at: ts(occurred_at),
    }
}

fn tool_action(tool: &str, target: &str, ok: Option<bool>) -> ToolAction {
    ToolAction {
        kind: "tool".into(),
        tool: tool.into(),
        target: target.into(),
        ok,
    }
}

#[test]
fn provider_id_is_antigravity() {
    assert_eq!(AntigravityAdapter.provider_id(), "antigravity");
}

fn expected_multi_turn_events() -> Vec<NormalizedEvent> {
    let human = (AuthorKind::Human, OriginKind::Direct, "agy_user_explicit");
    let agent = (AuthorKind::Agent, OriginKind::Direct, "role_assistant");

    let mut ev7 = expected_event(
        "brain-demo-01",
        "brain-demo-01:7",
        7,
        TranscriptRole::Assistant,
        agent,
        "Updated /work/demo/app.rs.\nOne tool returned an error.",
        "2026-12-23T01:00:06.000Z",
    );
    ev7.actions = vec![
        tool_action("read_file", "/work/demo/app.rs", None),
        tool_action("run_command", "cargo test --package demo", None),
        tool_action("write_file", "/work/demo/app.rs", None),
        tool_action("grep_search", "/work/demo/src", None),
        tool_action("fetch_doc", "https://example.invalid/spec", None),
        tool_action("list_tasks", "", Some(false)),
    ];

    let mut ev9 = expected_event(
        "brain-demo-01",
        "brain-demo-01:9:0:actions",
        9,
        TranscriptRole::Assistant,
        agent,
        "",
        "2026-12-23T01:00:07.000Z",
    );
    ev9.actions = vec![tool_action("search_web", "rust edition 2024", None)];

    vec![
        expected_event(
            "brain-demo-01",
            "brain-demo-01:1",
            1,
            TranscriptRole::User,
            human,
            "Please inspect /work/demo/app.rs and run tests.",
            "2026-12-23T01:00:01.000Z",
        ),
        expected_event(
            "brain-demo-01",
            "brain-demo-01:2",
            2,
            TranscriptRole::Assistant,
            agent,
            "Checking the file and running the test suite.",
            "2026-12-23T01:00:02.500Z",
        ),
        ev7,
        ev9,
        expected_event(
            "brain-demo-01",
            "brain-demo-01:10",
            10,
            TranscriptRole::User,
            human,
            "Plain message without any wrapper tags.",
            "2026-12-23T01:00:08.000Z",
        ),
        expected_event(
            "brain-demo-01",
            "brain-demo-01:11",
            11,
            TranscriptRole::Assistant,
            agent,
            "Settled running reply because a later line exists.",
            "2026-12-23T01:00:09.000Z",
        ),
        expected_event(
            "brain-demo-01",
            "brain-demo-01:12",
            12,
            TranscriptRole::Assistant,
            agent,
            "All done.",
            "2026-12-23T01:00:10.000Z",
        ),
    ]
}

#[test]
fn multi_turn_full_fixture_matches_every_field() {
    let (session, transcript, parser_version) = write_and_read(
        "brain-demo-01",
        FULL_TRANSCRIPT,
        false,
        FIXTURE_MULTI_TURN.as_bytes(),
    );

    assert_eq!(parser_version, 2);
    assert_eq!(transcript.issues.len(), 1);
    assert_eq!(transcript.issues[0].position, "type:PLANNER_RESPONSE/image");
    assert_eq!(transcript.issues[0].reason, "unknown_line_type");
    assert_eq!(
        transcript.issues[0].line_type.as_deref(),
        Some("PLANNER_RESPONSE/image")
    );
    assert_eq!(
        session,
        Some(SessionMeta {
            native_session_id: "brain-demo-01".into(),
            parent_native_session_id: None,
            title: None,
            cwd: None,
            git_remote: None,
            vendor_meta: Map::new(),
            started_at: ts("2026-12-23T01:00:01.000Z"),
            last_event_at: ts("2026-12-23T01:00:10.000Z"),
        })
    );
    assert_eq!(transcript.events, expected_multi_turn_events());
    assert_eq!(
        transcript.state.cursor.byte_offset,
        FIXTURE_MULTI_TURN.len() as u64
    );
}

#[test]
fn shell_edges_fixture_matches_every_field() {
    let (session, transcript, parser_version) = write_and_read(
        "brain-shell-02",
        FULL_TRANSCRIPT,
        false,
        FIXTURE_SHELL_EDGES.as_bytes(),
    );

    assert_eq!(parser_version, 2);
    assert_eq!(transcript.issues.len(), 1);
    assert_eq!(transcript.issues[0].position, "type:USER_INPUT/image");
    assert_eq!(transcript.issues[0].reason, "unknown_line_type");
    assert_eq!(
        transcript.issues[0].line_type.as_deref(),
        Some("USER_INPUT/image")
    );
    assert_eq!(
        session,
        Some(SessionMeta {
            native_session_id: "brain-shell-02".into(),
            parent_native_session_id: None,
            title: None,
            cwd: None,
            git_remote: None,
            vendor_meta: Map::new(),
            started_at: ts("2026-12-23T02:00:00.000Z"),
            last_event_at: ts("2026-12-23T02:00:05.000Z"),
        })
    );

    let long_chinese = "Unclosed request with Chinese \u{4f60}\u{597d}.\n";
    let context = "<ADDITIONAL_METADATA>Time: 02:00</ADDITIONAL_METADATA>";
    let unclosed = format!("{long_chinese}{context}");
    // Which part is quoted; everything if a tag of the wrapper is left.
    let rows: [(&str, Option<usize>); 6] = [
        (
            "Keep literal </USER_REQUEST> inside the user request.",
            Some(0),
        ),
        (
            "Metadata below mentions a closing tag.\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\nClipboard had ",
            Some(0),
        ),
        (
            "First block.\n</USER_REQUEST>\n<service name=\"ctx\">ignored</service>\n<USER_REQUEST>\nSecond block.",
            Some(0),
        ),
        (&unclosed, Some(long_chinese.chars().count())),
        (
            "Block array text with \"status\":\"RUNNING\" literal.",
            None,
        ),
        ("Content key appeared before type key.", None),
    ];
    let expected: Vec<_> = (0..)
        .zip(rows)
        .map(|(ordinal, (text, quoted_from))| {
            let mut event = expected_event(
                "brain-shell-02",
                &format!("brain-shell-02:{ordinal}"),
                ordinal,
                TranscriptRole::User,
                (AuthorKind::Human, OriginKind::Direct, "agy_user_explicit"),
                text,
                &format!("2026-12-23T02:00:0{ordinal}.000Z"),
            );
            let quoted = quoted_from.map(|from| QuotedSpan::new(from, text.chars().count()));
            event.quoted_spans = quoted.into_iter().collect();
            event
        })
        .collect();
    assert_eq!(transcript.events, expected);
    // Trailing RUNNING line stays unread, so cursor stops right before it.
    let last_line_start = FIXTURE_SHELL_EDGES.find("{\"step_index\":6").unwrap() as u64;
    assert_eq!(transcript.state.cursor.byte_offset, last_line_start);
}

#[test]
fn truncated_fixture_sets_version_1_and_truncated_meta() {
    let (session, transcript, parser_version) = write_and_read(
        "brain-trunc-03",
        SHORT_TRANSCRIPT,
        true,
        FIXTURE_TRUNCATED.as_bytes(),
    );

    assert_eq!(parser_version, 1);
    assert_eq!(transcript.issues, vec![]);

    let mut expected_session_meta = Map::new();
    expected_session_meta.insert("truncated".into(), Value::Bool(true));
    assert_eq!(
        session,
        Some(SessionMeta {
            native_session_id: "brain-trunc-03".into(),
            parent_native_session_id: None,
            title: None,
            cwd: None,
            git_remote: None,
            vendor_meta: expected_session_meta,
            started_at: ts("2026-12-23T03:00:00.000Z"),
            last_event_at: ts("2026-12-23T03:00:02.000Z"),
        })
    );

    let expected = vec![
        NormalizedEvent {
            provider: "antigravity".into(),
            native_session_id: "brain-trunc-03".into(),
            dedupe_key: "brain-trunc-03:0".into(),
            native_event_id: None,
            ordinal: 0,
            role: TranscriptRole::User,
            author_kind: AuthorKind::Unknown,
            author_basis: "t3_unattributed".into(),
            author_rule_version: 1,
            origin_kind: OriginKind::Unknown,
            text: "Long synthetic prompt cut off before closing".into(),
            quoted_spans: vec![],
            t3_quoted_spans: vec![],
            actions: vec![],
            vendor_meta: json!({"truncated": true}),
            parser_version: 1,
            occurred_at: ts("2026-12-23T03:00:00.000Z"),
        },
        NormalizedEvent {
            provider: "antigravity".into(),
            native_session_id: "brain-trunc-03".into(),
            dedupe_key: "brain-trunc-03:2".into(),
            native_event_id: None,
            ordinal: 2,
            role: TranscriptRole::Assistant,
            author_kind: AuthorKind::Agent,
            author_basis: "role_assistant".into(),
            author_rule_version: 1,
            origin_kind: OriginKind::Direct,
            text: "Finished truncated reply.".into(),
            quoted_spans: vec![],
            t3_quoted_spans: vec![],
            actions: vec![ToolAction {
                kind: "tool".into(),
                tool: "edit_file".into(),
                target: String::new(),
                ok: None,
            }],
            vendor_meta: json!({"truncated": true}),
            parser_version: 1,
            occurred_at: ts("2026-12-23T03:00:02.000Z"),
        },
    ];
    assert_eq!(transcript.events, expected);
}

fn expected_malformed_events() -> Vec<NormalizedEvent> {
    vec![
        expected_event(
            "brain-messy-04",
            "brain-messy-04:0",
            0,
            TranscriptRole::User,
            (AuthorKind::Human, OriginKind::Direct, "agy_user_explicit"),
            "Start of messy log.",
            "2026-12-23T04:00:00.000Z",
        ),
        expected_event(
            "brain-messy-04",
            "brain-messy-04:4",
            4,
            TranscriptRole::Assistant,
            (AuthorKind::Agent, OriginKind::Direct, "role_assistant"),
            "Recovered after malformed lines.",
            "2026-12-23T04:00:04.000Z",
        ),
    ]
}

#[test]
fn malformed_and_unknown_fixture_matches_every_field() {
    let (session, transcript, parser_version) = write_and_read(
        "brain-messy-04",
        FULL_TRANSCRIPT,
        false,
        FIXTURE_MALFORMED.as_bytes(),
    );

    assert_eq!(parser_version, 2);
    assert_eq!(
        session,
        Some(SessionMeta {
            native_session_id: "brain-messy-04".into(),
            parent_native_session_id: None,
            title: None,
            cwd: None,
            git_remote: None,
            vendor_meta: Map::new(),
            started_at: ts("2026-12-23T04:00:00.000Z"),
            last_event_at: ts("2026-12-23T04:00:04.000Z"),
        })
    );
    assert_eq!(transcript.events, expected_malformed_events());

    let lines: Vec<&str> = FIXTURE_MALFORMED.lines().collect();
    let offset_of = |idx: usize| -> usize { lines[..idx].iter().map(|l| l.len() + 1).sum() };

    assert_eq!(
        transcript.issues,
        vec![
            IngestIssue {
                native_session_id: "brain-messy-04".into(),
                position: "type:FUTURE_EVENT".into(),
                reason: "unknown_line_type".into(),
                line_type: Some("FUTURE_EVENT".into()),
                shape: Some(
                    "{payload:{count:num,secret_value:str},source:str,status:str,step_index:num,type:str}"
                        .into()
                ),
                byte_len: lines[1].len(),
            },
            IngestIssue {
                native_session_id: "brain-messy-04".into(),
                position: format!("offset:{}", offset_of(3)),
                reason: "invalid_json".into(),
                line_type: None,
                shape: None,
                byte_len: lines[3].len(),
            },
            IngestIssue {
                native_session_id: "brain-messy-04".into(),
                position: format!("offset:{}", offset_of(4)),
                reason: "unexpected_shape".into(),
                line_type: None,
                shape: None,
                byte_len: lines[4].len(),
            },
            IngestIssue {
                native_session_id: "brain-messy-04".into(),
                position: format!("offset:{}", offset_of(5)),
                reason: "unexpected_shape".into(),
                line_type: None,
                shape: None,
                byte_len: lines[5].len(),
            },
        ]
    );
    assert!(
        !transcript.issues[0]
            .shape
            .as_deref()
            .unwrap()
            .contains("must_not_appear_in_shape")
    );
}

#[test]
fn interruptions_change_nothing_across_all_fixtures() {
    for (name, file_name, t3_managed, content) in [
        (
            "multi_turn_full",
            FULL_TRANSCRIPT,
            false,
            FIXTURE_MULTI_TURN,
        ),
        ("shell_edges", FULL_TRANSCRIPT, false, FIXTURE_SHELL_EDGES),
        ("truncated", SHORT_TRANSCRIPT, true, FIXTURE_TRUNCATED),
        (
            "malformed_and_unknown",
            FULL_TRANSCRIPT,
            false,
            FIXTURE_MALFORMED,
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let source = make_source(dir.path(), &format!("brain-{name}"), file_name, t3_managed);
        assert_interruptions_change_nothing(&AntigravityAdapter, &source, content.as_bytes());
    }
}

#[test]
fn discover_covers_all_three_roots_preference_and_same_brain_id() {
    let tmp = tempfile::tempdir().unwrap();
    let gemini = tmp.path().join("gemini_home");
    let t3 = tmp.path().join("t3_home");

    let create_file = |path: &Path| {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, "\n").unwrap();
    };

    // Root 1: has both full and truncated -> must pick only full.
    let r1_full =
        gemini.join("antigravity/brain/shared-id/.system_generated/logs/transcript_full.jsonl");
    let r1_trunc =
        gemini.join("antigravity/brain/shared-id/.system_generated/logs/transcript.jsonl");
    create_file(&r1_full);
    create_file(&r1_trunc);

    // Root 1: only truncated -> must pick truncated.
    let r1_only_trunc =
        gemini.join("antigravity/brain/trunc-only/.system_generated/logs/transcript.jsonl");
    create_file(&r1_only_trunc);

    // Root 2: same brain id as Root 1 -> must ALSO be listed.
    let r2_full =
        gemini.join("antigravity-cli/brain/shared-id/.system_generated/logs/transcript_full.jsonl");
    create_file(&r2_full);

    // Root 3: two provider instance subdirs under T3, one with same shared-id.
    let r3_a = t3.join(
        "userdata/providers/antigravity/hash_a/antigravity-acp/brain/shared-id/.system_generated/logs/transcript_full.jsonl",
    );
    let r3_b = t3.join(
        "userdata/providers/antigravity/hash_b/antigravity-acp/brain/t3-only/.system_generated/logs/transcript.jsonl",
    );
    create_file(&r3_a);
    create_file(&r3_b);

    // Unrelated files in brain/ and logs/ must be ignored silently.
    create_file(&gemini.join("antigravity/brain/loose-file.txt"));
    create_file(&gemini.join("antigravity/brain/empty-brain/.system_generated/logs/other.jsonl"));
    create_file(&t3.join("userdata/providers/antigravity/loose.txt"));

    let found_gemini = AntigravityAdapter.discover(&gemini);
    let found_t3 = AntigravityAdapter.discover_t3_hosted(&t3);
    let mut found_sources = found_gemini.sources;
    found_sources.extend(found_t3.sources);
    found_sources.sort_by(|a, b| a.locator.cmp(&b.locator));
    let found = Discovery {
        sources: found_sources,
        skipped: found_gemini.skipped + found_t3.skipped,
    };

    let mut expected = vec![
        DiscoveredSource {
            provider: "antigravity",
            locator: r1_full.to_str().unwrap().into(),
            native_session_id: "shared-id".into(),
            root: gemini.clone(),
            path: r1_full,
            t3_managed: false,
        },
        DiscoveredSource {
            provider: "antigravity",
            locator: r1_only_trunc.to_str().unwrap().into(),
            native_session_id: "trunc-only".into(),
            root: gemini.clone(),
            path: r1_only_trunc,
            t3_managed: false,
        },
        DiscoveredSource {
            provider: "antigravity",
            locator: r2_full.to_str().unwrap().into(),
            native_session_id: "shared-id".into(),
            root: gemini.clone(),
            path: r2_full,
            t3_managed: false,
        },
        DiscoveredSource {
            provider: "antigravity",
            locator: r3_a.to_str().unwrap().into(),
            native_session_id: "shared-id".into(),
            root: t3.clone(),
            path: r3_a,
            t3_managed: true,
        },
        DiscoveredSource {
            provider: "antigravity",
            locator: r3_b.to_str().unwrap().into(),
            native_session_id: "t3-only".into(),
            root: t3.clone(),
            path: r3_b,
            t3_managed: true,
        },
    ];
    expected.sort_by(|a, b| a.locator.cmp(&b.locator));

    assert_eq!(found.sources, expected);
    assert_eq!(found.skipped, 0);
}

#[test]
fn discover_handles_missing_roots_symlinks_invalid_ids_non_utf8_and_permissions() {
    // Missing roots -> empty, skipped == 0.
    let missing_dir = tempfile::tempdir().unwrap();
    assert_eq!(
        AntigravityAdapter.discover(&missing_dir.path().join("nope-gemini")),
        Discovery::default()
    );
    assert_eq!(
        AntigravityAdapter.discover_t3_hosted(&missing_dir.path().join("nope-t3")),
        Discovery::default()
    );

    // Now construct a tree with every rejection case alongside one valid file.
    let tmp = tempfile::tempdir().unwrap();
    let gemini = tmp.path().join("gemini");
    let t3 = tmp.path().join("t3");
    let target_file = tmp.path().join("outside.jsonl");
    fs::write(&target_file, "{}\n").unwrap();
    let target_dir = tmp.path().join("outside_dir");
    fs::create_dir_all(&target_dir).unwrap();

    // 1. Valid source
    let valid_path =
        gemini.join("antigravity/brain/valid-id/.system_generated/logs/transcript_full.jsonl");
    fs::create_dir_all(valid_path.parent().unwrap()).unwrap();
    fs::write(&valid_path, "{}\n").unwrap();

    // 2. Invalid native_session_id (contains space) -> skipped
    let bad_id =
        gemini.join("antigravity/brain/bad id/.system_generated/logs/transcript_full.jsonl");
    fs::create_dir_all(bad_id.parent().unwrap()).unwrap();
    fs::write(&bad_id, "{}\n").unwrap();

    // 3. Invalid native_session_id (>128 chars) -> skipped
    let too_long_id = "a".repeat(129);
    let long_path = gemini
        .join("antigravity/brain")
        .join(&too_long_id)
        .join(".system_generated/logs/transcript.jsonl");
    fs::create_dir_all(long_path.parent().unwrap()).unwrap();
    fs::write(&long_path, "{}\n").unwrap();

    // 4. Symlinked brain dir -> ignored
    symlink(&target_dir, gemini.join("antigravity/brain/symlink-brain")).unwrap();

    // 5. Symlinked logs dir -> ignored
    let sym_logs_parent = gemini.join("antigravity/brain/sym-logs/.system_generated");
    fs::create_dir_all(&sym_logs_parent).unwrap();
    symlink(&target_dir, sym_logs_parent.join("logs")).unwrap();

    // 6. Symlinked transcript_full.jsonl -> ignored
    let sym_file_logs = gemini.join("antigravity/brain/sym-file/.system_generated/logs");
    fs::create_dir_all(&sym_file_logs).unwrap();
    symlink(&target_file, sym_file_logs.join("transcript_full.jsonl")).unwrap();

    // 7. Symlinked T3 provider dir -> ignored
    let t3_providers = t3.join("userdata/providers/antigravity");
    fs::create_dir_all(&t3_providers).unwrap();
    symlink(&target_dir, t3_providers.join("sym-provider")).unwrap();

    // 8. Non-UTF-8 brain directory name (if filesystem allows it; macOS APFS rejects non-UTF-8 names).
    let non_utf8_name = std::ffi::OsStr::from_bytes(b"brain-\xff-bad");
    let non_utf8_created =
        fs::create_dir(gemini.join("antigravity/brain").join(non_utf8_name)).is_ok();

    let found_gemini = AntigravityAdapter.discover(&gemini);
    let found_t3 = AntigravityAdapter.discover_t3_hosted(&t3);
    let mut found_sources = found_gemini.sources;
    found_sources.extend(found_t3.sources);
    found_sources.sort_by(|a, b| a.locator.cmp(&b.locator));
    let found = Discovery {
        sources: found_sources,
        skipped: found_gemini.skipped + found_t3.skipped,
    };

    assert_eq!(found.sources.len(), 1);
    assert_eq!(found.sources[0].path, valid_path);
    let expected_skipped = 2 + usize::from(non_utf8_created);
    assert_eq!(found.skipped, expected_skipped);

    // Unreadable directory test (skip assertion if running as root where chmod 000 is bypassed).
    let perm_dir = tempfile::tempdir().unwrap();
    let unreadable_brain = perm_dir.path().join("antigravity/brain");
    fs::create_dir_all(&unreadable_brain).unwrap();
    fs::set_permissions(&unreadable_brain, fs::Permissions::from_mode(0o000)).unwrap();
    let can_still_read = fs::read_dir(&unreadable_brain).is_ok();
    let perm_found = AntigravityAdapter.discover(perm_dir.path());
    fs::set_permissions(&unreadable_brain, fs::Permissions::from_mode(0o755)).unwrap();
    if !can_still_read {
        assert_eq!(perm_found.sources, vec![]);
        assert_eq!(perm_found.skipped, 1);
    }
}

#[test]
fn discover_and_discover_t3_hosted_do_not_cross_scan_each_others_layouts() {
    let tmp = tempfile::tempdir().unwrap();
    let gemini = tmp.path().join("gemini");
    let t3 = tmp.path().join("t3");

    let create_file = |path: &Path| {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, "\n").unwrap();
    };

    // Valid layouts in their proper homes (positive controls).
    let gemini_direct =
        gemini.join("antigravity/brain/direct-ok/.system_generated/logs/transcript_full.jsonl");
    let gemini_cli =
        gemini.join("antigravity-cli/brain/cli-ok/.system_generated/logs/transcript_full.jsonl");
    let t3_acp = t3.join(
        "userdata/providers/antigravity/inst1/antigravity-acp/brain/t3-ok/.system_generated/logs/transcript_full.jsonl",
    );
    create_file(&gemini_direct);
    create_file(&gemini_cli);
    create_file(&t3_acp);

    // Cross-placed layouts that must NOT be discovered in the wrong home.
    let wrong_t3_in_gemini = gemini.join(
        "userdata/providers/antigravity/inst1/antigravity-acp/brain/wrong-in-gemini/.system_generated/logs/transcript_full.jsonl",
    );
    let wrong_direct_in_t3 = t3
        .join("antigravity/brain/wrong-direct-in-t3/.system_generated/logs/transcript_full.jsonl");
    let wrong_cli_in_t3 = t3
        .join("antigravity-cli/brain/wrong-cli-in-t3/.system_generated/logs/transcript_full.jsonl");
    create_file(&wrong_t3_in_gemini);
    create_file(&wrong_direct_in_t3);
    create_file(&wrong_cli_in_t3);

    let from_gemini = AntigravityAdapter.discover(&gemini);
    let gemini_ids: Vec<&str> = from_gemini
        .sources
        .iter()
        .map(|s| s.native_session_id.as_str())
        .collect();
    assert!(gemini_ids.contains(&"direct-ok"));
    assert!(gemini_ids.contains(&"cli-ok"));
    assert!(
        !gemini_ids.contains(&"wrong-in-gemini"),
        "discover() must not scan T3 ACP paths inside gemini root: {gemini_ids:?}"
    );
    assert_eq!(from_gemini.sources.len(), 2);

    let from_t3 = AntigravityAdapter.discover_t3_hosted(&t3);
    let t3_ids: Vec<&str> = from_t3
        .sources
        .iter()
        .map(|s| s.native_session_id.as_str())
        .collect();
    assert_eq!(t3_ids, vec!["t3-ok"]);
    assert!(from_t3.sources[0].t3_managed);

    // Non-Antigravity adapters default to empty for discover_t3_hosted.
    assert_eq!(
        crate::ClaudeAdapter.discover_t3_hosted(&t3),
        Discovery::default()
    );
    assert_eq!(
        crate::CodexAdapter.discover_t3_hosted(&t3),
        Discovery::default()
    );
}

fn assert_author_cases(cases: &[(&str, bool, &str, AuthorKind, OriginKind, &str)]) {
    for &(name, t3_managed, line, want_kind, want_origin, want_basis) in cases {
        let input = format!("{line}\n");
        let (_, transcript, _) =
            write_and_read("brain-auth", FULL_TRANSCRIPT, t3_managed, input.as_bytes());
        assert_eq!(transcript.issues, vec![], "case {name}");
        assert_eq!(transcript.events.len(), 1, "case {name}");
        let ev = &transcript.events[0];
        assert_eq!(ev.author_kind, want_kind, "case {name}");
        assert_eq!(ev.origin_kind, want_origin, "case {name}");
        assert_eq!(ev.author_basis, want_basis, "case {name}");
    }
}

#[test]
fn author_attribution_table_rows() {
    assert_author_cases(&[
        (
            "planner_response_gemini",
            false,
            r#"{"step_index":0,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","content":"hi"}"#,
            AuthorKind::Agent,
            OriginKind::Direct,
            "role_assistant",
        ),
        (
            "planner_response_t3",
            true,
            r#"{"step_index":0,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","content":"hi"}"#,
            AuthorKind::Agent,
            OriginKind::Direct,
            "role_assistant",
        ),
        (
            "user_explicit_gemini_root",
            false,
            r#"{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","content":"hello"}"#,
            AuthorKind::Human,
            OriginKind::Direct,
            "agy_user_explicit",
        ),
        (
            "user_explicit_t3_root",
            true,
            r#"{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","content":"hello"}"#,
            AuthorKind::Unknown,
            OriginKind::Unknown,
            "t3_unattributed",
        ),
    ]);
}

#[test]
fn author_attribution_fail_safe_on_missing_wrong_type_and_unknown_source() {
    assert_author_cases(&[
        (
            "user_missing_source_gemini",
            false,
            r#"{"step_index":0,"type":"USER_INPUT","status":"DONE","content":"hello"}"#,
            AuthorKind::Unknown,
            OriginKind::Unknown,
            "unattributed",
        ),
        (
            "user_null_source_gemini",
            false,
            r#"{"step_index":0,"source":null,"type":"USER_INPUT","status":"DONE","content":"hello"}"#,
            AuthorKind::Unknown,
            OriginKind::Unknown,
            "unattributed",
        ),
        (
            "user_wrong_type_number_source",
            false,
            r#"{"step_index":0,"source":123,"type":"USER_INPUT","status":"DONE","content":"hello"}"#,
            AuthorKind::Unknown,
            OriginKind::Unknown,
            "unattributed",
        ),
        (
            "user_wrong_type_array_source",
            false,
            r#"{"step_index":0,"source":["USER_EXPLICIT"],"type":"USER_INPUT","status":"DONE","content":"hello"}"#,
            AuthorKind::Unknown,
            OriginKind::Unknown,
            "unattributed",
        ),
        (
            "user_wrong_type_object_source",
            false,
            r#"{"step_index":0,"source":{"kind":"USER_EXPLICIT"},"type":"USER_INPUT","status":"DONE","content":"hello"}"#,
            AuthorKind::Unknown,
            OriginKind::Unknown,
            "unattributed",
        ),
        (
            "user_unrecognized_source_value",
            false,
            r#"{"step_index":0,"source":"AUTO_CONTINUATION","type":"USER_INPUT","status":"DONE","content":"hello"}"#,
            AuthorKind::Unknown,
            OriginKind::Unknown,
            "unattributed",
        ),
        (
            "user_lowercase_source_not_accepted",
            false,
            r#"{"step_index":0,"source":"user_explicit","type":"USER_INPUT","status":"DONE","content":"hello"}"#,
            AuthorKind::Unknown,
            OriginKind::Unknown,
            "unattributed",
        ),
        (
            "user_unrecognized_source_t3",
            true,
            r#"{"step_index":0,"source":"INTERNAL","type":"USER_INPUT","status":"DONE","content":"hello"}"#,
            AuthorKind::Unknown,
            OriginKind::Unknown,
            "unattributed",
        ),
    ]);
}

#[test]
fn author_attribution_fail_safe_on_t3_root_variants_and_overlong_source() {
    assert_author_cases(&[
        (
            "user_bool_source_gemini",
            false,
            r#"{"step_index":0,"source":true,"type":"USER_INPUT","status":"DONE","content":"hello"}"#,
            AuthorKind::Unknown,
            OriginKind::Unknown,
            "unattributed",
        ),
        (
            "user_padded_source_gemini",
            false,
            r#"{"step_index":0,"source":" USER_EXPLICIT ","type":"USER_INPUT","status":"DONE","content":"hello"}"#,
            AuthorKind::Unknown,
            OriginKind::Unknown,
            "unattributed",
        ),
        (
            "user_dash_source_gemini",
            false,
            r#"{"step_index":0,"source":"USER-EXPLICIT","type":"USER_INPUT","status":"DONE","content":"hello"}"#,
            AuthorKind::Unknown,
            OriginKind::Unknown,
            "unattributed",
        ),
        (
            "user_missing_source_t3",
            true,
            r#"{"step_index":0,"type":"USER_INPUT","status":"DONE","content":"hello"}"#,
            AuthorKind::Unknown,
            OriginKind::Unknown,
            "unattributed",
        ),
        (
            "user_null_source_t3",
            true,
            r#"{"step_index":0,"source":null,"type":"USER_INPUT","status":"DONE","content":"hello"}"#,
            AuthorKind::Unknown,
            OriginKind::Unknown,
            "unattributed",
        ),
        (
            "user_wrong_type_source_t3",
            true,
            r#"{"step_index":0,"source":123,"type":"USER_INPUT","status":"DONE","content":"hello"}"#,
            AuthorKind::Unknown,
            OriginKind::Unknown,
            "unattributed",
        ),
    ]);

    // Overlong `source` (> 200 chars) also fails closed to unknown/unattributed on both roots.
    let over_source = "U".repeat(MAX_SHORT_FIELD_CHARS + 1);
    let over_line = json!({
        "step_index": 0,
        "source": over_source,
        "type": "USER_INPUT",
        "status": "DONE",
        "content": "hello",
    })
    .to_string();
    assert_author_cases(&[
        (
            "user_overlong_source_gemini",
            false,
            &over_line,
            AuthorKind::Unknown,
            OriginKind::Unknown,
            "unattributed",
        ),
        (
            "user_overlong_source_t3",
            true,
            &over_line,
            AuthorKind::Unknown,
            OriginKind::Unknown,
            "unattributed",
        ),
    ]);
}

#[test]
fn oversized_tool_args_map_and_string_rejected_as_unexpected_shape() {
    let make_args = |extra_keys: usize| -> Value {
        let mut map = Map::with_capacity(extra_keys + 1);
        map.insert("path".into(), json!("one"));
        for i in 0..extra_keys {
            map.insert(format!("k{i}"), json!(0));
        }
        Value::Object(map)
    };

    // Exactly 10,000 entries -> accepted.
    let exact_line = json!({
        "step_index": 0,
        "source": "MODEL",
        "type": "PLANNER_RESPONSE",
        "status": "DONE",
        "tool_calls": [{"name": "read", "args": make_args(MAX_COLLECTION_ELEMENTS - 1)}]
    });
    let reply = r#"{"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","content":"ok"}"#;
    let (_, tr_ok, _) = write_and_read(
        "brain-args-ok",
        FULL_TRANSCRIPT,
        false,
        format!("{exact_line}\n{reply}\n").as_bytes(),
    );
    assert_eq!(tr_ok.issues, []);
    assert_eq!(tr_ok.events.len(), 1);
    assert_eq!(tr_ok.events[0].actions.len(), 1);
    assert_eq!(tr_ok.events[0].actions[0].target, "one");

    // 10,001 entries (path + 10,000 keys) -> rejected with `unexpected_shape`, no action kept.
    let over_map = make_args(MAX_COLLECTION_ELEMENTS);
    let over_line = json!({
        "step_index": 0,
        "source": "MODEL",
        "type": "PLANNER_RESPONSE",
        "status": "DONE",
        "tool_calls": [{"name": "read", "args": over_map}]
    });
    let (_, tr_over, _) = write_and_read(
        "brain-args-over",
        FULL_TRANSCRIPT,
        false,
        format!("{over_line}\n{reply}\n").as_bytes(),
    );
    assert_eq!(tr_over.issues.len(), 1);
    assert_eq!(tr_over.issues[0].reason, "unexpected_shape");
    assert_eq!(tr_over.events.len(), 1);
    assert_eq!(tr_over.events[0].actions, []);

    // Stringified JSON object with 10,001 entries -> rejected with `unexpected_shape`.
    let over_str_line = json!({
        "step_index": 0,
        "source": "MODEL",
        "type": "PLANNER_RESPONSE",
        "status": "DONE",
        "tool_calls": [{"name": "read", "args": over_map.to_string()}]
    });
    let (_, tr_over_str, _) = write_and_read(
        "brain-args-over-str",
        FULL_TRANSCRIPT,
        false,
        format!("{over_str_line}\n{reply}\n").as_bytes(),
    );
    assert_eq!(tr_over_str.issues.len(), 1);
    assert_eq!(tr_over_str.issues[0].reason, "unexpected_shape");
    assert_eq!(tr_over_str.events[0].actions, []);
}

#[test]
fn truncated_source_marks_standalone_action_groups_for_every_close_reason_and_t3_integration() {
    let tool_only = |step: usize, count: usize| -> String {
        let calls: Vec<Value> = (0..count)
            .map(|i| json!({"name": "read", "args": {"path": format!("/f{i}")}}))
            .collect();
        json!({
            "step_index": step,
            "source": "MODEL",
            "type": "PLANNER_RESPONSE",
            "status": "DONE",
            "tool_calls": calls
        })
        .to_string()
    };
    let user_line = |step: usize| -> String {
        json!({
            "step_index": step,
            "source": "USER_EXPLICIT",
            "type": "USER_INPUT",
            "status": "DONE",
            "created_at": "1970-01-01T00:00:01.000Z",
            "content": "<USER_REQUEST>hello",
            "truncated_fields": ["content"]
        })
        .to_string()
    };

    // 1. Standalone action group closed by a user message carries `truncated=true`.
    let by_user = format!("{}\n{}\n", tool_only(1, 1), user_line(2));
    let (_, tr_user, _) = write_and_read("b-user", SHORT_TRANSCRIPT, true, by_user.as_bytes());
    assert_eq!(tr_user.events.len(), 2);
    assert_eq!(tr_user.events[0].dedupe_key, "b-user:1:0:actions");
    assert_eq!(tr_user.events[0].vendor_meta, json!({"truncated": true}));
    assert_eq!(tr_user.events[1].vendor_meta, json!({"truncated": true}));

    // End-to-end M3-19 check: truncated user event stays unknown under T3 attribution even when
    // a human T3 record equals the truncated prefix.
    let mut t3_events = tr_user.events.clone();
    let msgs = [
        siltbed_core::t3::T3Message {
            message_id: "h".into(),
            created_by: "user".into(),
            creation_source: "web".into(),
            is_notification: false,
            text: Some("hello".into()),
            created_at: Some(1_000),
        },
        siltbed_core::t3::T3Message {
            message_id: "a".into(),
            created_by: "agent".into(),
            creation_source: "server".into(),
            is_notification: false,
            text: Some("hello, agent job".into()),
            created_at: Some(1_000),
        },
    ];
    crate::t3::attribute(&mut t3_events, &msgs);
    assert_eq!(t3_events[1].author_kind, AuthorKind::Unknown);
    assert_eq!(t3_events[1].author_basis, "t3_unmatched");

    // 2. Standalone action group closed immediately at the 100th action carries `truncated=true`.
    let by_100 = format!("{}\n", tool_only(1, 100));
    let (_, tr_100, _) = write_and_read("b-100", SHORT_TRANSCRIPT, false, by_100.as_bytes());
    assert_eq!(tr_100.events.len(), 1);
    assert_eq!(tr_100.events[0].actions.len(), 100);
    assert_eq!(tr_100.events[0].vendor_meta, json!({"truncated": true}));

    // 3. Standalone action group closed by the 8 MiB span limit carries `truncated=true`.
    let big_generic = format!(
        "{{\"step_index\":2,\"source\":\"TOOL\",\"type\":\"GENERIC\",\"status\":\"DONE\",\"content\":\"{}\"}}",
        "x".repeat(8 * 1024 * 1024)
    );
    let reply = r#"{"step_index":3,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","content":"after"}"#;
    let by_span = format!("{}\n{big_generic}\n{reply}\n", tool_only(1, 1));
    let (_, tr_span, _) = write_and_read("b-span", SHORT_TRANSCRIPT, false, by_span.as_bytes());
    assert_eq!(tr_span.events.len(), 2);
    assert_eq!(tr_span.events[0].dedupe_key, "b-span:1:0:actions");
    assert_eq!(tr_span.events[0].vendor_meta, json!({"truncated": true}));
    assert_eq!(tr_span.events[1].vendor_meta, json!({"truncated": true}));

    // 4. Action group left open at EOF and closed on a subsequent resumed read carries `truncated=true`.
    let dir = tempfile::tempdir().unwrap();
    let source = make_source(dir.path(), "b-resume", SHORT_TRANSCRIPT, false);
    let part1 = format!("{}\n", tool_only(1, 1));
    fs::write(&source.path, &part1).unwrap();
    let r1 = read_all(&AntigravityAdapter, &source);
    assert_eq!(r1.events, []);

    let full = format!("{part1}{}\n", user_line(2));
    fs::write(&source.path, &full).unwrap();
    let r2 = read_from(
        &AntigravityAdapter,
        &source,
        &r1.state,
        &ParseLimits::default(),
        false,
    );
    assert_eq!(r2.events.len(), 2);
    assert_eq!(r2.events[0].dedupe_key, "b-resume:1:0:actions");
    assert_eq!(r2.events[0].vendor_meta, json!({"truncated": true}));
    assert_eq!(r2.events[1].vendor_meta, json!({"truncated": true}));
}

#[test]
fn memory_blocks_spanning_content_blocks_are_stripped() {
    let user = json!({
        "step_index": 0,
        "source": "USER_EXPLICIT",
        "type": "USER_INPUT",
        "status": "DONE",
        "content": [
            {"type": "text", "text": "<USER_REQUEST>A<siltbed_memory>secret"},
            {"type": "text", "text": "middle"},
            {"type": "text", "text": "end</siltbed_memory>B</USER_REQUEST>"}
        ]
    });
    let assistant = json!({
        "step_index": 1,
        "source": "MODEL",
        "type": "PLANNER_RESPONSE",
        "status": "DONE",
        "content": [
            {"type": "text", "text": "P<siltbed_"},
            {"type": "text", "text": "memory>hide</siltbed_memory>Q"}
        ]
    });
    let unclosed = json!({
        "step_index": 2,
        "source": "MODEL",
        "type": "PLANNER_RESPONSE",
        "status": "DONE",
        "content": [
            {"type": "text", "text": "Keep<siltbed_memory>drop1"},
            {"type": "text", "text": "drop2"}
        ]
    });

    let content = format!("{user}\n{assistant}\n{unclosed}\n");
    let (_, tr, _) = write_and_read("brain-mem", FULL_TRANSCRIPT, false, content.as_bytes());
    assert_eq!(tr.issues, []);
    let texts: Vec<&str> = tr.events.iter().map(|e| e.text.as_str()).collect();
    assert_eq!(texts, vec!["AB", "PQ", "Keep"]);
}

#[test]
fn tags_are_found_however_the_blocks_split_them() {
    let read = |blocks: &[&str]| {
        let blocks: Vec<Value> = blocks
            .iter()
            .map(|text| json!({"type": "text", "text": text}))
            .collect();
        let line = json!({
            "step_index": 0,
            "source": "USER_EXPLICIT",
            "type": "USER_INPUT",
            "status": "DONE",
            "content": blocks,
        });
        let bytes = format!("{line}\n");
        let (_, mut read, _) = write_and_read("b", FULL_TRANSCRIPT, false, bytes.as_bytes());
        read.events.remove(0)
    };
    assert_tags_hide_text_however_split(&ADDED_TAGS[1..], |blocks| {
        let around = [&["<USER_REQUEST>"], blocks, &["</USER_REQUEST>"]];
        read(&around.concat())
    });
    let wrapped = "<USER_REQUEST>x</USER_REQUEST><SKILL>y</SKILL>";
    for cut in 0..wrapped.len() {
        let event = read(&[&wrapped[..cut], &wrapped[cut..]]);
        assert_eq!((event.text.trim(), event.quoted_spans), ("x", vec![]));
    }

    // Antigravity shares `tag_blocks` pairing rules (keyed `id`, stray close, split `id`).
    let rule = "Always run unit tests before committing.";
    let read_req = |blocks: &[&str]| {
        let around = [&["<USER_REQUEST>"], blocks, &["</USER_REQUEST>"]];
        read(&around.concat())
    };
    assert!(passes_for_words_of_the_user(
        &read_req(&[&format!(
            "<SKILL id=\"s1\">a</SKILL id=\"s1\">\n\n{rule}\n\n<SKILL id=\"s2\">b</SKILL id=\"s2\">"
        )]),
        rule
    ));
    for (label, body) in [
        (
            "stray_close",
            format!("<SKILL>a </SKILL>\n\n{rule}\n\nend</SKILL>"),
        ),
        (
            "keyed_close_then_open",
            format!("<SKILL id=\"s1\">a </SKILL>\n\n{rule}\n\n<SKILL> b</SKILL id=\"s1\">"),
        ),
        (
            "keyed_mismatched_id",
            format!("<service id=\"s1\">a</service id=\"s2\">\n\n{rule}"),
        ),
    ] {
        let ev = read_req(&[&body]);
        assert!(
            !passes_for_words_of_the_user(&ev, rule),
            "antigravity {label} must not promote"
        );
    }
}

#[test]
fn oversized_content_and_tool_calls_arrays_fail_line_as_unexpected_shape() {
    let huge_blocks: Vec<Value> = (0..=crate::json::MAX_COLLECTION_ELEMENTS)
        .map(|_| json!({"type": "text", "text": "x"}))
        .collect();
    let user_line = json!({
        "step_index": 0,
        "source": "USER_EXPLICIT",
        "type": "USER_INPUT",
        "status": "DONE",
        "content": huge_blocks
    });
    let (_, tr, _) = write_and_read(
        "brain-cap-u",
        FULL_TRANSCRIPT,
        false,
        format!("{user_line}\n").as_bytes(),
    );
    assert_eq!(tr.events, []);
    assert_eq!(tr.issues.len(), 1);
    assert_eq!(tr.issues[0].reason, "unexpected_shape");

    let huge_calls: Vec<Value> = (0..=crate::json::MAX_COLLECTION_ELEMENTS)
        .map(|i| json!({"name": format!("t{i}")}))
        .collect();
    let plan_line = json!({
        "step_index": 1,
        "source": "MODEL",
        "type": "PLANNER_RESPONSE",
        "status": "DONE",
        "tool_calls": huge_calls
    });
    let (_, tr, _) = write_and_read(
        "brain-cap-p",
        FULL_TRANSCRIPT,
        false,
        format!("{plan_line}\n").as_bytes(),
    );
    assert_eq!(tr.events, []);
    assert_eq!(tr.issues.len(), 1);
    assert_eq!(tr.issues[0].reason, "unexpected_shape");
}

#[test]
fn unknown_content_blocks_are_reported_while_thinking_and_unknown_fields_are_silent() {
    let content = format!(
        "{}\n{}\n{}\n{}\n",
        // Unknown top-level field alone: silent, author preserved.
        json!({
            "step_index": 0,
            "source": "USER_EXPLICIT",
            "type": "USER_INPUT",
            "status": "DONE",
            "future_field": true,
            "content": "<USER_REQUEST>plain</USER_REQUEST>"
        }),
        // User unknown content block: author preserved, `type:USER_INPUT/future_block` emitted.
        json!({
            "step_index": 1,
            "source": "USER_EXPLICIT",
            "type": "USER_INPUT",
            "status": "DONE",
            "content": [
                {"type": "text", "text": "<USER_REQUEST>hello</USER_REQUEST>"},
                {"type": "future_block", "data": "secret_data"}
            ]
        }),
        // Planner response: `thinking` and `thought: true` silent, `future_plan` reported.
        json!({
            "step_index": 2,
            "source": "MODEL",
            "type": "PLANNER_RESPONSE",
            "status": "DONE",
            "content": [
                {"type": "thinking", "text": "internal"},
                {"thought": true, "text": "internal2"},
                {"type": "text", "text": "reply"},
                {"type": "future_plan"}
            ]
        }),
        // Empty block type is unexpected_shape.
        json!({
            "step_index": 3,
            "source": "MODEL",
            "type": "PLANNER_RESPONSE",
            "status": "DONE",
            "content": [{"type": "", "text": "bad"}]
        }),
    );

    let (_, tr, _) = write_and_read("brain-unk", FULL_TRANSCRIPT, false, content.as_bytes());
    assert_eq!(tr.events.len(), 3);
    assert_eq!(tr.events[0].text, "plain");
    assert_eq!(tr.events[0].author_kind, AuthorKind::Human);
    assert_eq!(tr.events[0].author_basis, "agy_user_explicit");
    assert_eq!(tr.events[1].text, "hello");
    assert_eq!(tr.events[1].author_kind, AuthorKind::Human);
    assert_eq!(tr.events[1].author_basis, "agy_user_explicit");
    assert_eq!(tr.events[2].text, "reply");

    let summary: Vec<(&str, &str)> = tr
        .issues
        .iter()
        .map(|i| (i.position.as_str(), i.reason.as_str()))
        .collect();
    assert_eq!(
        summary,
        vec![
            ("type:USER_INPUT/future_block", "unknown_line_type"),
            ("type:PLANNER_RESPONSE/future_plan", "unknown_line_type"),
            (tr.issues[2].position.as_str(), "unexpected_shape"),
        ]
    );
    assert!(tr.issues[2].position.starts_with("offset:"));
    assert!(
        !tr.issues[0]
            .shape
            .as_deref()
            .unwrap()
            .contains("secret_data")
    );
}

#[test]
fn is_provisional_is_exact_and_ignores_body_or_nested_running() {
    let parser = AntigravityParser {
        session_id: "s".into(),
        t3_managed: false,
        is_short: false,
    };
    let check = |raw: &str| {
        parser.is_provisional(&Line {
            bytes: raw.as_bytes(),
            offset: 0,
        })
    };

    assert!(check(
        r#"{"type":"PLANNER_RESPONSE","status":"RUNNING","step_index":0}"#
    ));
    assert!(check(
        r#"{"type":"GENERIC","status":"RUNNING","step_index":0}"#
    ));
    assert!(check(
        r#"{"type":"PLANNER_RESPONSE","\u0073tatus":"\u0052UNNING","step_index":0}"#
    ));
    assert!(check(
        r#"{"type":"PLANNER_RESPONSE","status":"RU\u004eNING","step_index":0}"#
    ));

    assert!(!check(
        r#"{"type":"PLANNER_RESPONSE","status":"DONE","step_index":0}"#
    ));
    assert!(!check(
        r#"{"type":"USER_INPUT","status":"DONE","content":"literal \"status\":\"RUNNING\" in body"}"#
    ));
    assert!(!check(
        r#"{"type":"PLANNER_RESPONSE","status":"DONE","tool_calls":[{"name":"t","args":{"status":"RUNNING"}}]}"#
    ));
    assert!(!check(r#"{"type":"PLANNER_RESPONSE","status":123}"#));
    assert!(!check(
        r#"{"type":"PLANNER_RESPONSE","status":"RUNNING", broken"#
    ));
    assert!(!check(r#"{"status":"RUNNING","status":"RUNNING"}"#));
    assert!(!parser.is_provisional(&Line {
        bytes: b"\xff{\"status\":\"RUNNING\"}",
        offset: 0,
    }));

    // End-to-end check: trailing RUNNING is held back, then emitted once a line follows.
    let dir = tempfile::tempdir().unwrap();
    let source = make_source(dir.path(), "brain-prov", FULL_TRANSCRIPT, false);
    let line0 = "{\"step_index\":0,\"source\":\"USER_EXPLICIT\",\"type\":\"USER_INPUT\",\"status\":\"DONE\",\"content\":\"q\"}\n";
    let line1 = "{\"step_index\":1,\"source\":\"MODEL\",\"type\":\"PLANNER_RESPONSE\",\"status\":\"RUNNING\",\"content\":\"partial\"}\n";
    let line2 = "{\"step_index\":2,\"source\":\"MODEL\",\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\",\"content\":\"done\"}\n";

    fs::write(&source.path, format!("{line0}{line1}")).unwrap();
    let first = read_all(&AntigravityAdapter, &source);
    assert_eq!(first.events.len(), 1);
    assert_eq!(first.state.cursor.byte_offset, line0.len() as u64);

    // Still held back if line2 is incomplete (missing newline).
    fs::write(&source.path, format!("{line0}{line1}{{\"step_index\":2")).unwrap();
    let still = read_from(
        &AntigravityAdapter,
        &source,
        &first.state,
        &ParseLimits::default(),
        false,
    );
    assert_eq!(still.events, vec![]);
    assert_eq!(still.state.cursor.byte_offset, line0.len() as u64);

    // Once line2 completes, both line1 and line2 emit.
    fs::write(&source.path, format!("{line0}{line1}{line2}")).unwrap();
    let rest = read_from(
        &AntigravityAdapter,
        &source,
        &first.state,
        &ParseLimits::default(),
        false,
    );
    assert_eq!(rest.events.len(), 2);
    assert_eq!(rest.events[0].text, "partial");
    assert_eq!(rest.events[1].text, "done");
}

#[test]
fn action_target_respects_all_13_keys_in_priority_order() {
    // Verify each consecutive pair in TARGET_KEYS prefers the higher-priority key even when it
    // appears later in the JSON object, and falls through when empty/whitespace/non-string.
    for i in 0..TARGET_KEYS.len() {
        let hi = TARGET_KEYS[i];
        let lo = if i + 1 < TARGET_KEYS.len() {
            Some(TARGET_KEYS[i + 1])
        } else {
            None
        };

        // 1. Object args: lower-priority key appears first, higher-priority appears second.
        let mut obj = Map::new();
        if let Some(lo_key) = lo {
            obj.insert(lo_key.into(), json!("lower_val"));
        }
        obj.insert(hi.into(), json!(format!("val_{hi}")));
        let line = json!({
            "step_index": 0,
            "type": "PLANNER_RESPONSE",
            "status": "DONE",
            "tool_calls": [{"name": "demo_tool", "args": obj}],
        });
        let tail = json!({
            "step_index": 1,
            "type": "PLANNER_RESPONSE",
            "status": "DONE",
            "content": "ok",
        });
        let input = format!("{line}\n{tail}\n");
        let (_, tr, _) = write_and_read("brain-prio", FULL_TRANSCRIPT, false, input.as_bytes());
        assert_eq!(
            tr.events[0].actions[0].target,
            format!("val_{hi}"),
            "key {hi}"
        );

        // 2. JSON-string args with same priority.
        let mut obj2 = Map::new();
        if let Some(lo_key) = lo {
            obj2.insert(lo_key.into(), json!("lower_val"));
        }
        obj2.insert(hi.into(), json!(format!("str_{hi}")));
        let line_str = json!({
            "step_index": 0,
            "type": "PLANNER_RESPONSE",
            "status": "DONE",
            "tool_calls": [{"name": "demo_tool", "args": Value::Object(obj2).to_string()}],
        });
        let input2 = format!("{line_str}\n{tail}\n");
        let (_, tr2, _) = write_and_read("brain-prio", FULL_TRANSCRIPT, false, input2.as_bytes());
        assert_eq!(
            tr2.events[0].actions[0].target,
            format!("str_{hi}"),
            "str key {hi}"
        );

        // 3. Higher-priority key empty / whitespace / non-string falls through to lower-priority key.
        if let Some(lo_key) = lo {
            for bad in [
                json!(""),
                json!("   "),
                json!(null),
                json!(42),
                json!({"k": "v"}),
            ] {
                let mut obj3 = Map::new();
                obj3.insert(hi.into(), bad);
                obj3.insert(lo_key.into(), json!(format!("fallback_{lo_key}")));
                let line_fb = json!({
                    "step_index": 0,
                    "type": "PLANNER_RESPONSE",
                    "status": "DONE",
                    "tool_calls": [{"name": "demo_tool", "args": obj3}],
                });
                let input3 = format!("{line_fb}\n{tail}\n");
                let (_, tr3, _) =
                    write_and_read("brain-prio", FULL_TRANSCRIPT, false, input3.as_bytes());
                assert_eq!(
                    tr3.events[0].actions[0].target,
                    format!("fallback_{lo_key}"),
                    "fallback {hi} -> {lo_key}"
                );
            }
        }
    }

    // No recognized keys -> empty target.
    let input = concat!(
        "{\"step_index\":0,\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\",\"tool_calls\":[{\"name\":\"noop\",\"args\":{\"other\":\"ignored\"}}]}\n",
        "{\"step_index\":1,\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\",\"content\":\"end\"}\n",
    );
    let (_, tr, _) = write_and_read("brain-prio", FULL_TRANSCRIPT, false, input.as_bytes());
    assert_eq!(tr.events[0].actions[0].target, "");
}

#[test]
fn generic_error_marks_only_last_action_false_and_non_error_leaves_none() {
    let input = concat!(
        "{\"step_index\":0,\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\",\"tool_calls\":[{\"name\":\"a\",\"args\":{\"path\":\"/work/a\"}},{\"name\":\"b\",\"args\":{\"path\":\"/work/b\"}}]}\n",
        "{\"step_index\":1,\"type\":\"GENERIC\",\"status\":\"DONE\"}\n",
        "{\"step_index\":2,\"type\":\"GENERIC\",\"status\":\"SUCCESS\"}\n",
        "{\"step_index\":3,\"type\":\"GENERIC\",\"status\":\"ERROR\"}\n",
        "{\"step_index\":4,\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\",\"tool_calls\":[{\"name\":\"c\",\"args\":{\"path\":\"/work/c\"}}]}\n",
        "{\"step_index\":5,\"type\":\"GENERIC\",\"status\":\"DONE\"}\n",
        "{\"step_index\":6,\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\",\"content\":\"summary\"}\n",
    );
    let (_, tr, _) = write_and_read("brain-gen", FULL_TRANSCRIPT, false, input.as_bytes());
    assert_eq!(tr.issues, vec![]);
    assert_eq!(tr.events.len(), 1);
    let oks: Vec<Option<bool>> = tr.events[0].actions.iter().map(|a| a.ok).collect();
    assert_eq!(oks, vec![None, Some(false), None]);
}

#[test]
fn only_the_request_is_kept_and_context_is_not_the_users_word() {
    let context = "\n<ADDITIONAL_METADATA>\ntime\n</ADDITIONAL_METADATA>";
    for (content, kept) in [
        (
            format!("<USER_REQUEST>\nDo it.\n</USER_REQUEST>{context}"),
            "Do it.",
        ),
        (
            format!(" \n<USER_REQUEST>  Do it.</USER_REQUEST>{context}"),
            "  Do it.",
        ),
        ("<USER_REQUEST>\nCut off".into(), "Cut off"),
        ("No wrapper.".into(), "No wrapper."),
        (format!("<USER_REQUEST>\n\n</USER_REQUEST>{context}"), ""),
    ] {
        let extracted = take_user_request(content.clone());
        assert_eq!(extracted, kept, "{content}");
        assert_eq!(not_typed(&extracted), [], "{content}");
    }

    // A tag that is left over could be the user's or the wrapper's.
    for content in [
        format!("<USER_REQUEST>See </USER_REQUEST> here.</USER_REQUEST>{context}"),
        "<USER_REQUEST>Do it.</USER_REQUEST><SKILL>see </USER_REQUEST></SKILL>".into(),
        "<USER_REQUEST>One.</USER_REQUEST><service>x</service><USER_REQUEST>Two.</USER_REQUEST>"
            .into(),
        "<SKILL>write <USER_REQUEST> first</SKILL><USER_REQUEST>Do it.</USER_REQUEST>".into(),
        "<USER_REQUEST>Do it.<service>x</service><USER_REQUEST>Cut".into(),
    ] {
        let text = take_user_request(content);
        assert!(text.contains("USER_REQUEST>"), "{text}");
        assert_eq!(not_typed(&text), [QuotedSpan::new(0, text.chars().count())]);
    }

    // Context that was not taken off, because the request around it was cut or is missing.
    for (text, start, end) in [
        ("\u{4f60} <SKILL>x</SKILL> end", 2, 18),
        ("Cut <ADDITIONAL_METADATA>time", 4, 29),
        ("<service name=\"a>b\">x</service>!", 0, 31),
        ("a<USER_SETTINGS_CHANGE/>b", 1, 24),
    ] {
        assert_eq!(not_typed(text), [QuotedSpan::new(start, end)], "{text}");
    }
}

#[test]
fn ambiguous_user_request_wrapper_after_1mib_still_quotes_entire_truncated_text() {
    let first_body = "A".repeat(1024 * 1024);
    let content = format!(
        "<USER_REQUEST>{first_body}</USER_REQUEST><USER_REQUEST>second request</USER_REQUEST>"
    );
    let line = json!({
        "step_index": 0,
        "source": "USER_EXPLICIT",
        "type": "USER_INPUT",
        "status": "DONE",
        "created_at": "2026-12-23T06:00:00Z",
        "content": content,
    });
    let (_, tr, _) = write_and_read(
        "brain-trunc-ambig",
        FULL_TRANSCRIPT,
        false,
        format!("{line}\n").as_bytes(),
    );
    assert_eq!(tr.issues, []);
    assert_eq!(tr.events.len(), 1);
    let ev = &tr.events[0];
    assert_eq!(ev.author_kind, AuthorKind::Human);
    assert_eq!(ev.vendor_meta.get("text_truncated"), Some(&json!(true)));
    assert_eq!(ev.text.len(), 1024 * 1024);
    assert_eq!(
        ev.quoted_spans,
        vec![QuotedSpan::new(0, ev.text.chars().count())]
    );

    // A 1025th quoted tag occurring past the 1 MiB cut still caps the 1024th span through the
    // end of the truncated text (pre-truncation full-text semantics).
    let mut prefix = String::new();
    for i in 0..1024 {
        if i > 0 {
            prefix.push(' ');
        }
        prefix.push_str("<SKILL/>");
    }
    let span_1024_start = 1023 * 9;
    let pad_len = (1024 * 1024) - prefix.len() + 64;
    let over_1mib = format!("{prefix}{} <SKILL/>", "z".repeat(pad_len));
    let line = json!({
        "step_index": 0,
        "source": "USER_EXPLICIT",
        "type": "USER_INPUT",
        "status": "DONE",
        "created_at": "2026-12-23T06:00:00Z",
        "content": over_1mib,
    });
    let (_, tr, _) = write_and_read(
        "brain-trunc-1024",
        FULL_TRANSCRIPT,
        false,
        format!("{line}\n").as_bytes(),
    );
    assert_eq!(tr.issues, []);
    assert_eq!(tr.events.len(), 1);
    let ev = &tr.events[0];
    assert_eq!(ev.vendor_meta.get("text_truncated"), Some(&json!(true)));
    assert_eq!(ev.quoted_spans.len(), 1024);
    assert_eq!(
        ev.quoted_spans[1023],
        QuotedSpan::new(span_1024_start, ev.text.chars().count())
    );
}

#[test]
fn malformed_utf8_and_unexpected_shapes_are_reported() {
    let mut raw = Vec::new();
    raw.extend_from_slice(b"\xff\xfe{\"type\":\"USER_INPUT\"}\n");
    raw.extend_from_slice(
        b"{\"step_index\":1,\"source\":\"USER_EXPLICIT\",\"type\":\"USER_INPUT\",\"status\":\"DONE\",\"content\":\"ok\"}\n",
    );
    let (_, tr, _) = write_and_read("brain-utf8", FULL_TRANSCRIPT, false, &raw);
    assert_eq!(tr.events.len(), 1);
    assert_eq!(tr.events[0].text, "ok");
    assert_eq!(tr.issues.len(), 1);
    assert_eq!(tr.issues[0].reason, "invalid_utf8");
    assert_eq!(tr.issues[0].position, "offset:0");

    let bad_lines = [
        ("non_object_array", "[1,2,3]", "unexpected_shape"),
        ("non_object_num", "42", "unexpected_shape"),
        ("missing_type", r#"{"step_index":0}"#, "unexpected_shape"),
        ("non_str_type", r#"{"type":123}"#, "unexpected_shape"),
        (
            "invalid_line_type",
            r#"{"type":"bad type with spaces"}"#,
            "invalid_line_type",
        ),
        (
            "generic_bad_status",
            r#"{"type":"GENERIC","status":123}"#,
            "unexpected_shape",
        ),
        (
            "neg_step_index",
            r#"{"type":"USER_INPUT","step_index":-1,"content":"a"}"#,
            "unexpected_shape",
        ),
        (
            "float_step_index",
            r#"{"type":"USER_INPUT","step_index":1.5,"content":"a"}"#,
            "unexpected_shape",
        ),
        (
            "content_object",
            r#"{"type":"USER_INPUT","step_index":0,"content":{"text":"a"}}"#,
            "unexpected_shape",
        ),
        (
            "content_arr_non_obj",
            r#"{"type":"USER_INPUT","step_index":0,"content":[123]}"#,
            "unexpected_shape",
        ),
        (
            "content_arr_bad_text",
            r#"{"type":"USER_INPUT","step_index":0,"content":[{"type":"text","text":9}]}"#,
            "unexpected_shape",
        ),
        (
            "content_arr_bad_thought",
            r#"{"type":"PLANNER_RESPONSE","step_index":0,"content":[{"thought":"yes","text":"x"}]}"#,
            "unexpected_shape",
        ),
        (
            "tool_calls_not_arr",
            r#"{"type":"PLANNER_RESPONSE","step_index":0,"tool_calls":"bad"}"#,
            "unexpected_shape",
        ),
        (
            "tool_call_missing_name",
            r#"{"type":"PLANNER_RESPONSE","step_index":0,"tool_calls":[{"args":{}}]}"#,
            "unexpected_shape",
        ),
        (
            "tool_call_bad_args",
            r#"{"type":"PLANNER_RESPONSE","step_index":0,"tool_calls":[{"name":"t","args":123}]}"#,
            "unexpected_shape",
        ),
        (
            "dup_type",
            r#"{"type":"USER_INPUT","type":"USER_INPUT","step_index":0,"content":"a"}"#,
            "unexpected_shape",
        ),
        (
            "syntax_after_bad_field",
            r#"{"type":123, broken"#,
            "invalid_json",
        ),
    ];
    for (label, line, want_reason) in bad_lines {
        let input = format!("{line}\n");
        let (_, tr, _) = write_and_read("brain-bad", FULL_TRANSCRIPT, false, input.as_bytes());
        assert_eq!(tr.events, vec![], "{label}");
        assert_eq!(tr.issues.len(), 1, "{label}");
        assert_eq!(tr.issues[0].reason, want_reason, "{label}");
    }
}

#[test]
fn large_lines_unused_payloads_and_open_errors_are_handled() {
    let big_line = format!(
        "{{\"step_index\":1,\"type\":\"GENERIC\",\"status\":\"DONE\",\"content\":\"{}\"}}\n",
        "x".repeat(MAX_LINE_BYTES)
    );
    let overlong_input = format!(
        "{{\"step_index\":0,\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\",\"tool_calls\":[{{\"name\":\"run\",\"args\":{{\"command\":\"echo hi\"}}}}]}}\n{big_line}{{\"step_index\":2,\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\",\"content\":\"after\"}}\n"
    );
    let (_, tr_big, _) = write_and_read(
        "brain-overlong",
        FULL_TRANSCRIPT,
        false,
        overlong_input.as_bytes(),
    );
    assert_eq!(tr_big.events.len(), 2);
    assert_eq!(tr_big.events[0].dedupe_key, "brain-overlong:0:0:actions");
    assert_eq!(tr_big.events[1].text, "after");
    assert_eq!(tr_big.events[1].actions, vec![]);
    assert_eq!(tr_big.issues.len(), 1);
    assert_eq!(tr_big.issues[0].reason, "line_too_long");

    let marker = "SENTINEL_SECRET_BLOB_".repeat(50_000);
    let huge_unused = format!(
        "{{\"step_index\":0,\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\",\"thinking\":\"{marker}\",\"content\":\"clean\",\"tool_calls\":[{{\"name\":\"write_file\",\"args\":{{\"TargetFile\":\"/work/demo/f.rs\",\"Content\":\"{marker}\"}}}}]}}\n{{\"step_index\":1,\"type\":\"GENERIC\",\"status\":\"DONE\",\"content\":\"{marker}\"}}\n{{\"step_index\":2,\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\",\"content\":\"done\"}}\n"
    );
    let (_, tr_huge, _) =
        write_and_read("brain-huge", FULL_TRANSCRIPT, false, huge_unused.as_bytes());
    assert_eq!(tr_huge.events.len(), 2);
    for ev in &tr_huge.events {
        assert!(!ev.text.contains("SENTINEL_SECRET_BLOB_"));
        for a in &ev.actions {
            assert!(!a.target.contains("SENTINEL_SECRET_BLOB_"));
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let real = make_source(dir.path(), "brain-ok", FULL_TRANSCRIPT, false);
    fs::write(&real.path, "\n").unwrap();
    let link_path = real.path.parent().unwrap().join(SHORT_TRANSCRIPT);
    symlink(&real.path, &link_path).unwrap();
    let link_source = DiscoveredSource {
        provider: "antigravity",
        locator: link_path.to_str().unwrap().into(),
        native_session_id: "brain-ok".into(),
        root: dir.path().to_path_buf(),
        path: link_path,
        t3_managed: false,
    };
    assert!(matches!(
        AntigravityAdapter.open(&link_source, &SourceState::default()),
        Err(AdapterError::NotAFile)
    ));
    let dir_source = DiscoveredSource {
        provider: "antigravity",
        locator: dir.path().to_str().unwrap().into(),
        native_session_id: "dir".into(),
        root: dir.path().parent().unwrap().to_path_buf(),
        path: dir.path().to_path_buf(),
        t3_managed: false,
    };
    assert!(matches!(
        AntigravityAdapter.open(&dir_source, &SourceState::default()),
        Err(AdapterError::NotAFile)
    ));
    let bad_path = dir.path().join("random.jsonl");
    fs::write(&bad_path, "\n").unwrap();
    let bad_source = DiscoveredSource {
        provider: "antigravity",
        locator: bad_path.to_str().unwrap().into(),
        native_session_id: "bad".into(),
        root: dir.path().to_path_buf(),
        path: bad_path,
        t3_managed: false,
    };
    assert!(matches!(
        AntigravityAdapter.open(&bad_source, &SourceState::default()),
        Err(AdapterError::Io(e)) if e.kind() == io::ErrorKind::InvalidInput
    ));

    // Replacing a parent directory with a symlink after discovery must fail on open.
    let swap_gemini = dir.path().join("swap_gemini");
    let logs_dir = swap_gemini.join("antigravity/brain/b1/.system_generated/logs");
    fs::create_dir_all(&logs_dir).unwrap();
    fs::write(logs_dir.join(FULL_TRANSCRIPT), "\n").unwrap();
    let outside_logs = dir.path().join("outside_logs");
    fs::create_dir_all(&outside_logs).unwrap();
    fs::write(outside_logs.join(FULL_TRANSCRIPT), "\n").unwrap();
    let disc = AntigravityAdapter.discover(&swap_gemini);
    assert_eq!(disc.sources.len(), 1);
    fs::remove_dir_all(&logs_dir).unwrap();
    symlink(&outside_logs, &logs_dir).unwrap();
    assert!(matches!(
        AntigravityAdapter.open(&disc.sources[0], &SourceState::default()),
        Err(AdapterError::NotAFile)
    ));
}

#[test]
fn truncated_and_full_share_identical_dedupe_keys_with_ordered_versions() {
    let sample = concat!(
        "{\"step_index\":0,\"source\":\"USER_EXPLICIT\",\"type\":\"USER_INPUT\",\"status\":\"DONE\",\"created_at\":\"2026-12-23T05:00:00Z\",\"content\":\"<USER_REQUEST>Hello</USER_REQUEST>\"}\n",
        "{\"step_index\":1,\"source\":\"MODEL\",\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\",\"created_at\":\"2026-12-23T05:00:01Z\",\"content\":\"World\"}\n",
    );
    let (_, trunc, trunc_ver) =
        write_and_read("same-brain", SHORT_TRANSCRIPT, false, sample.as_bytes());
    let (_, full, full_ver) =
        write_and_read("same-brain", FULL_TRANSCRIPT, false, sample.as_bytes());
    assert_eq!(trunc_ver, 1);
    assert_eq!(full_ver, 2);
    assert!(full_ver > trunc_ver);
    let trunc_keys: Vec<&str> = trunc.events.iter().map(|e| e.dedupe_key.as_str()).collect();
    let full_keys: Vec<&str> = full.events.iter().map(|e| e.dedupe_key.as_str()).collect();
    assert_eq!(trunc_keys, full_keys);
}

struct XorShift64(u64);

impl XorShift64 {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn range(&mut self, upper: usize) -> usize {
        if upper == 0 {
            return 0;
        }
        usize::try_from(self.next() % (upper as u64)).unwrap()
    }
}

fn mutate_json_value(rng: &mut XorShift64, val: &mut Value, is_original_human: bool) {
    let Some(obj) = val.as_object_mut() else {
        return;
    };
    let keys = [
        "type",
        "source",
        "status",
        "step_index",
        "created_at",
        "content",
        "tool_calls",
    ];
    let key = keys[rng.range(keys.len())];
    let replacement = match rng.range(9) {
        0 => Value::Null,
        1 => json!(true),
        2 => json!(-7),
        3 => {
            if key == "step_index" && is_original_human {
                json!("not_a_number")
            } else {
                json!(42)
            }
        }
        4 => json!(1.25),
        5 => json!("UNRECOGNIZED_ENUM_VALUE"),
        6 => json!(["a", 1, {"type": 9, "text": true}]),
        7 => json!({"nested": "status", "status": "RUNNING"}),
        _ => {
            obj.remove(key);
            return;
        }
    };
    obj.insert(key.to_owned(), replacement);
}

#[test]
fn action_group_closes_at_100_action_limit() {
    let calls: Vec<Value> = (0..105)
        .map(|i| json!({"name": "read_file", "args": {"path": format!("/work/demo/f{i}.rs")}}))
        .collect();
    let line0 = json!({
        "step_index": 0,
        "source": "MODEL",
        "type": "PLANNER_RESPONSE",
        "status": "DONE",
        "created_at": "2026-12-23T07:00:00Z",
        "tool_calls": calls,
    });
    let line1 = json!({
        "step_index": 1,
        "source": "MODEL",
        "type": "PLANNER_RESPONSE",
        "status": "DONE",
        "created_at": "2026-12-23T07:00:01Z",
        "content": "finished",
    });
    let input = format!("{line0}\n{line1}\n");
    let (_, tr, _) = write_and_read("brain-limit", FULL_TRANSCRIPT, false, input.as_bytes());
    assert_eq!(tr.events.len(), 2);
    assert_eq!(tr.events[0].dedupe_key, "brain-limit:0:0:actions");
    assert_eq!(tr.events[0].actions.len(), 100);
    assert_eq!(tr.events[1].dedupe_key, "brain-limit:1");
    assert_eq!(tr.events[1].actions.len(), 5);
    assert_eq!(tr.events[1].text, "finished");
}

fn build_tag_chaos_line(rng: &mut XorShift64) -> Vec<u8> {
    let fragments = [
        "<USER_REQUEST>",
        "</USER_REQUEST>",
        "<ADDITIONAL_METADATA>",
        "</ADDITIONAL_METADATA>",
        "<USER_SETTINGS_CHANGE>",
        "</USER_SETTINGS_CHANGE>",
        "<SKILL>",
        "</SKILL>",
        "<service>",
        "</service>",
        "<siltbed_memory>",
        "</siltbed_memory>",
        "你好",
        "plain text ",
    ];
    let mut text = String::new();
    for _ in 0..=rng.range(16) {
        text.push_str(fragments[rng.range(fragments.len())]);
    }
    let src_val = if rng.range(2) == 0 {
        json!("AUTO")
    } else {
        json!(123)
    };
    let line = json!({
        "step_index": 2,
        "source": src_val,
        "type": "USER_INPUT",
        "status": "DONE",
        "content": text,
    });
    let mut out = line.to_string().into_bytes();
    out.push(b'\n');
    out
}

fn build_corrupted_sample(
    rng: &mut XorShift64,
    mode: usize,
    t3_managed: bool,
    mixed_base: &str,
    non_human_base: &str,
    mixed_lines: &[&str],
    non_human_lines: &[&str],
) -> (Vec<u8>, bool) {
    let mut buf: Vec<u8> = Vec::new();
    let mut allow_original_human = false;
    match mode {
        0 => {
            allow_original_human = !t3_managed;
            for (line_idx, &line) in mixed_lines.iter().enumerate() {
                if rng.range(5) == 0 {
                    continue;
                }
                let mut val: Value = serde_json::from_str(line).unwrap();
                for _ in 0..=rng.range(3) {
                    mutate_json_value(rng, &mut val, line_idx == 1);
                }
                buf.extend_from_slice(val.to_string().as_bytes());
                buf.push(b'\n');
            }
        }
        1 => {
            let seed = if t3_managed {
                mixed_base
            } else {
                non_human_base
            };
            buf.extend_from_slice(seed.as_bytes());
            for _ in 0..=rng.range(12) {
                if buf.is_empty() {
                    break;
                }
                match rng.range(3) {
                    0 => {
                        let idx = rng.range(buf.len());
                        buf[idx] ^= u8::try_from(1 + rng.range(255)).unwrap();
                    }
                    1 => {
                        let idx = rng.range(buf.len());
                        buf.remove(idx);
                    }
                    _ => {
                        let idx = rng.range(buf.len());
                        let byte = if rng.range(3) == 0 {
                            0xFF
                        } else {
                            u8::try_from(rng.range(128)).unwrap()
                        };
                        buf.insert(idx, byte);
                    }
                }
            }
        }
        2 => {
            let pool = if t3_managed {
                mixed_lines
            } else {
                non_human_lines
            };
            for _ in 0..=rng.range(10) {
                let line = pool[rng.range(pool.len())];
                let mut bytes = line.as_bytes().to_vec();
                if rng.range(2) == 0 && bytes.len() > 2 {
                    let cut = rng.range(bytes.len());
                    bytes.truncate(cut);
                }
                buf.extend_from_slice(&bytes);
                if rng.range(4) != 0 {
                    buf.push(b'\n');
                }
            }
        }
        _ => buf = build_tag_chaos_line(rng),
    }
    (buf, allow_original_human)
}

fn assert_corrupted_transcript_invariants(
    iter: usize,
    t3_managed: bool,
    allow_original_human: bool,
    original_human_keys: &BTreeSet<String>,
    transcript: &crate::testkit::Transcript,
) {
    for ev in &transcript.events {
        assert!(
            is_valid_event_key(&ev.dedupe_key),
            "iter {iter}: invalid dedupe_key {:?}",
            ev.dedupe_key
        );
        assert!(
            is_valid_snake_code(&ev.author_basis),
            "iter {iter}: invalid author_basis {:?}",
            ev.author_basis
        );
        if ev.author_kind == AuthorKind::Human {
            assert!(
                allow_original_human && original_human_keys.contains(&ev.dedupe_key),
                "iter {iter} (t3={t3_managed}): non-human key escalated to Human: {:?}",
                ev.dedupe_key
            );
        }

        let char_len = ev.text.chars().count();
        assert!(
            !ev.text.contains("<siltbed_memory") && !ev.text.contains("</siltbed_memory>"),
            "iter {iter}: memory tag leaked"
        );
        let mut prev_end = 0usize;
        for span in &ev.quoted_spans {
            assert!(!span.is_empty(), "iter {iter}: empty quoted span");
            assert!(
                span.char_start >= prev_end && span.char_end <= char_len,
                "iter {iter}: invalid quoted span {span:?} for char_len {char_len}"
            );
            prev_end = span.char_end;
        }
    }

    for issue in &transcript.issues {
        assert!(
            is_valid_event_key(&issue.position),
            "iter {iter}: invalid issue position {:?}",
            issue.position
        );
        assert!(
            is_valid_snake_code(&issue.reason),
            "iter {iter}: invalid issue reason {:?}",
            issue.reason
        );
        if let Some(lt) = &issue.line_type {
            assert!(is_valid_issue_line_type(lt), "iter {iter}: bad line_type");
        }
        if let Some(sh) = &issue.shape {
            assert!(is_valid_issue_shape(sh), "iter {iter}: bad shape");
        }
    }
}

#[test]
fn randomized_corruption_never_panics_or_escalates_to_human() {
    let mixed_base = concat!(
        "{\"step_index\":0,\"source\":\"SYSTEM\",\"type\":\"SYSTEM_MESSAGE\",\"status\":\"DONE\",\"content\":\"sys\"}\n",
        "{\"step_index\":1,\"source\":\"USER_EXPLICIT\",\"type\":\"USER_INPUT\",\"status\":\"DONE\",\"created_at\":\"2026-12-23T06:00:00Z\",\"content\":\"<USER_REQUEST>Human prompt</USER_REQUEST>\"}\n",
        "{\"step_index\":2,\"source\":\"AUTO\",\"type\":\"USER_INPUT\",\"status\":\"DONE\",\"created_at\":\"2026-12-23T06:00:01Z\",\"content\":\"<USER_REQUEST>Automated prompt</USER_REQUEST>\"}\n",
        "{\"step_index\":3,\"type\":\"USER_INPUT\",\"status\":\"DONE\",\"created_at\":\"2026-12-23T06:00:02Z\",\"content\":\"No source prompt\"}\n",
        "{\"step_index\":4,\"source\":\"MODEL\",\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\",\"created_at\":\"2026-12-23T06:00:03Z\",\"content\":\"Agent reply\",\"tool_calls\":[{\"name\":\"read\",\"args\":{\"path\":\"/work/a\"}}]}\n",
        "{\"step_index\":5,\"source\":\"TOOL\",\"type\":\"GENERIC\",\"status\":\"ERROR\"}\n",
        "{\"step_index\":6,\"source\":\"MODEL\",\"type\":\"PLANNER_RESPONSE\",\"status\":\"RUNNING\",\"content\":\"Running reply\"}\n",
        "{\"step_index\":7,\"source\":\"MODEL\",\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\",\"content\":[{\"type\":\"text\",\"text\":\"Final\"}]}\n",
    );
    let non_human_base = concat!(
        "{\"step_index\":0,\"source\":\"SYSTEM\",\"type\":\"SYSTEM_MESSAGE\",\"status\":\"DONE\",\"content\":\"sys\"}\n",
        "{\"step_index\":2,\"source\":\"AUTO\",\"type\":\"USER_INPUT\",\"status\":\"DONE\",\"created_at\":\"2026-12-23T06:00:01Z\",\"content\":\"<USER_REQUEST>Automated prompt</USER_REQUEST>\"}\n",
        "{\"step_index\":3,\"type\":\"USER_INPUT\",\"status\":\"DONE\",\"created_at\":\"2026-12-23T06:00:02Z\",\"content\":\"No source prompt\"}\n",
        "{\"step_index\":4,\"source\":\"MODEL\",\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\",\"created_at\":\"2026-12-23T06:00:03Z\",\"content\":\"Agent reply\",\"tool_calls\":[{\"name\":\"read\",\"args\":{\"path\":\"/work/a\"}}]}\n",
        "{\"step_index\":5,\"source\":\"TOOL\",\"type\":\"GENERIC\",\"status\":\"ERROR\"}\n",
        "{\"step_index\":6,\"source\":\"MODEL\",\"type\":\"PLANNER_RESPONSE\",\"status\":\"RUNNING\",\"content\":\"Running reply\"}\n",
        "{\"step_index\":7,\"source\":\"MODEL\",\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\",\"content\":[{\"type\":\"text\",\"text\":\"Final\"}]}\n",
    );

    let dir = tempfile::tempdir().unwrap();
    let gemini_src = make_source(dir.path(), "brain-fuzz", FULL_TRANSCRIPT, false);
    let t3_src = make_source(dir.path(), "brain-fuzz-t3", FULL_TRANSCRIPT, true);

    fs::write(&gemini_src.path, mixed_base).unwrap();
    let baseline = read_all(&AntigravityAdapter, &gemini_src);
    let original_human_keys: BTreeSet<String> = baseline
        .events
        .iter()
        .filter(|e| e.author_kind == AuthorKind::Human)
        .map(|e| e.dedupe_key.clone())
        .collect();
    assert_eq!(
        original_human_keys,
        BTreeSet::from(["brain-fuzz:1".to_owned()])
    );

    let mixed_lines: Vec<&str> = mixed_base.lines().collect();
    let non_human_lines: Vec<&str> = non_human_base.lines().collect();
    let mut rng = XorShift64(0x5117_BED0_A671_2026);
    let mut total_events = 0usize;
    let mut total_issues = 0usize;

    for iter in 0..3_000 {
        let t3_managed = iter % 3 == 0;
        let source = if t3_managed { &t3_src } else { &gemini_src };
        let (buf, allow_original_human) = build_corrupted_sample(
            &mut rng,
            iter % 4,
            t3_managed,
            mixed_base,
            non_human_base,
            &mixed_lines,
            &non_human_lines,
        );
        fs::write(&source.path, &buf).unwrap();
        let transcript = read_all(&AntigravityAdapter, source);
        total_events += transcript.events.len();
        total_issues += transcript.issues.len();
        assert_corrupted_transcript_invariants(
            iter,
            t3_managed,
            allow_original_human,
            &original_human_keys,
            &transcript,
        );
    }

    assert!(total_events > 0);
    assert!(total_issues > 0);
}

/// Write a synthetic Antigravity JSONL transcript of at least `target_bytes` bytes.
fn write_synthetic_benchmark_file(path: &Path, target_bytes: u64) -> u64 {
    let file = fs::File::create(path).unwrap();
    let mut w = BufWriter::with_capacity(256 * 1024, file);
    let mut written: u64 = 0;
    let mut step: u64 = 0;

    let thinking_pad = "reasoning token sequence ".repeat(80);
    let tool_output_pad = "stdout log line from synthetic test runner\n".repeat(120);
    let file_body_pad = "fn synthetic_item() -> usize { 42 }\n".repeat(60);

    let turn_lines = |base_step: u64| -> Vec<String> {
        vec![
            format!(
                "{{\"step_index\":{},\"source\":\"USER_EXPLICIT\",\"type\":\"USER_INPUT\",\"status\":\"DONE\",\"created_at\":\"2026-12-23T08:00:00.000Z\",\"content\":\"<USER_REQUEST>\\nInspect module {} and verify benchmarks.\\n</USER_REQUEST>\\n<ADDITIONAL_METADATA>\\nLocal time: 2026-12-23\\n</ADDITIONAL_METADATA>\"}}\n",
                base_step, base_step
            ),
            format!(
                "{{\"step_index\":{},\"source\":\"MODEL\",\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\",\"created_at\":\"2026-12-23T08:00:01.000Z\",\"thinking\":\"{}\",\"content\":\"Running cargo test for module {}.\",\"tool_calls\":[{{\"name\":\"write_file\",\"args\":{{\"TargetFile\":\"/work/demo/mod_{}.rs\",\"Content\":\"{}\"}}}},{{\"name\":\"run_command\",\"args\":{{\"CommandLine\":\"cargo test mod_{}\"}}}}]}}\n",
                base_step + 1,
                thinking_pad,
                base_step,
                base_step,
                file_body_pad.replace('\n', "\\n"),
                base_step
            ),
            format!(
                "{{\"step_index\":{},\"source\":\"TOOL\",\"type\":\"GENERIC\",\"status\":\"DONE\",\"created_at\":\"2026-12-23T08:00:02.000Z\",\"content\":\"{}\"}}\n",
                base_step + 2,
                tool_output_pad.replace('\n', "\\n")
            ),
            format!(
                "{{\"step_index\":{},\"source\":\"MODEL\",\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\",\"created_at\":\"2026-12-23T08:00:03.000Z\",\"thinking\":\"{}\",\"content\":\"All checks passed for module {}.\"}}\n",
                base_step + 3,
                thinking_pad,
                base_step
            ),
        ]
    };

    while written < target_bytes {
        for line in turn_lines(step) {
            w.write_all(line.as_bytes()).unwrap();
            written += line.len() as u64;
        }
        step += 4;
    }
    w.flush().unwrap();
    written
}

#[test]
#[ignore = "release performance benchmark: run with cargo test --release -- --ignored --nocapture"]
fn bench_throughput_and_1gb_peak_memory() {
    let dir = tempfile::tempdir().unwrap();
    let source = make_source(dir.path(), "brain-bench-1gb", FULL_TRANSCRIPT, false);
    let target_bytes: u64 = 1024 * 1024 * 1024;
    let file_bytes = write_synthetic_benchmark_file(&source.path, target_bytes);

    let limits = ParseLimits::default();
    let start = Instant::now();
    let mut reader = AntigravityAdapter
        .open(&source, &SourceState::default())
        .unwrap();
    let mut total_events = 0usize;
    let mut total_batches = 0usize;

    loop {
        let batch = reader.next_batch(&limits).unwrap();
        total_events += batch.events.len();
        total_batches += 1;
        if batch.at_end {
            break;
        }
    }

    let elapsed = start.elapsed();
    let mb = f64::from(u32::try_from(file_bytes / 1024).unwrap()) / 1024.0;
    let throughput_mb_s = mb / elapsed.as_secs_f64();
    #[cfg(unix)]
    let peak_bytes = crate::testkit::peak_rss_bytes();
    #[cfg(unix)]
    let peak_rss_mb = f64::from(u32::try_from(peak_bytes / 1024).unwrap()) / 1024.0;

    #[cfg(unix)]
    println!(
        "antigravity bench: {:.1} MiB in {:.2}s => {:.1} MiB/s ({} events, {} batches), peak RSS {:.1} MiB",
        mb,
        elapsed.as_secs_f64(),
        throughput_mb_s,
        total_events,
        total_batches,
        peak_rss_mb,
    );

    assert!(total_events > 0);
    assert!(
        throughput_mb_s >= 100.0,
        "throughput {throughput_mb_s:.1} MiB/s < 100 MiB/s"
    );
    #[cfg(unix)]
    assert!(
        peak_bytes <= crate::testkit::MAX_BENCH_RSS_BYTES,
        "peak RSS {peak_rss_mb:.1} MiB > 200 MiB"
    );
}

fn write_antigravity_adversarial_1gb_file(path: &Path, target_bytes: u64) -> u64 {
    use crate::testkit::{pad_file_to_target, write_blocks_line, write_repeated_line};

    let file = fs::File::create(path).unwrap();
    let mut w = BufWriter::with_capacity(256 * 1024, file);
    let mut written: u64 = 0;
    let mut step: u64 = 0;

    // 1-5. Large single-block adversarial lines (~15.5-16 MiB each), streamed without large heap buffers.
    for (pattern, reps, copies) in [
        (&b"<SKILL/>"[..], (1 << 21) - 64, 2usize),
        (&b"<SKILL>a</SKILL>"[..], 950_000, 1),
        (&b"<SKILL>a</SKILL> "[..], 900_000, 1),
        (&b"<SKILL"[..], 2_600_000, 1),
        (&b"<"[..], 15_800_000, 1),
        (&b"<siltbed_memory>x</siltbed_memory>"[..], 450_000, 2),
        (&b"</siltbed_memory>"[..], 920_000, 2),
    ] {
        for _ in 0..copies {
            let prefix = format!(
                "{{\"step_index\":{step},\"type\":\"USER_INPUT\",\"source\":\"USER_EXPLICIT\",\"content\":[{{\"text\":\""
            );
            written += write_repeated_line(&mut w, prefix.as_bytes(), pattern, reps, b"\"}]}\n");
            step += 1;
        }
    }

    // 6. 300,000 valid text blocks across 30 lines (10,000/line) + 1 over-cap line (250,000).
    for _ in 0..30 {
        let prefix = format!(
            "{{\"step_index\":{step},\"type\":\"USER_INPUT\",\"source\":\"USER_EXPLICIT\",\"content\":["
        );
        written += write_blocks_line(
            &mut w,
            prefix.as_bytes(),
            br#"{"text":"<SKILL/>"}"#,
            10_000,
            b"]}\n",
        );
        step += 1;
    }
    let over_prefix = format!(
        "{{\"step_index\":{step},\"type\":\"USER_INPUT\",\"source\":\"USER_EXPLICIT\",\"content\":["
    );
    written += write_blocks_line(
        &mut w,
        over_prefix.as_bytes(),
        br#"{"text":"x"}"#,
        250_000,
        b"]}\n",
    );

    written = pad_file_to_target(
        &mut w,
        written,
        target_bytes,
        br#"{"type":"GENERIC","output":""#,
        b"\"}\n",
    );
    w.flush().unwrap();
    written
}

#[test]
#[ignore = "release 1 GiB adversarial tag/block peak memory benchmark"]
fn bench_antigravity_1gb_adversarial_tags_and_blocks() {
    let dir = tempfile::tempdir().unwrap();
    let source = make_source(dir.path(), "brain-bench-adv", FULL_TRANSCRIPT, false);
    let written = write_antigravity_adversarial_1gb_file(&source.path, 1024 * 1024 * 1024);

    let limits = ParseLimits::default();
    let start = Instant::now();
    let mut reader = AntigravityAdapter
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
        "antigravity_1gb_adversarial: {:.1} MiB, events={events}, issues={issues}, max_spans={max_spans}, elapsed={elapsed:?}, peak_rss={:.1} MiB",
        crate::testkit::bytes_to_mib(written),
        crate::testkit::bytes_to_mib(peak_bytes),
    );
    assert_eq!(events, 36);
    assert_eq!(issues, 1);
    assert!(max_spans <= 1024);
    #[cfg(unix)]
    assert!(
        peak_bytes <= crate::testkit::MAX_BENCH_RSS_BYTES,
        "peak RSS {:.1} MiB > 200 MiB",
        crate::testkit::bytes_to_mib(peak_bytes)
    );
}
