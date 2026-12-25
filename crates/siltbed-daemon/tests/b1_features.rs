//! B1 daemon collector integration tests:
//! - Codex v1 -> v2 upgrade reread recovers missed messages and clears v1 issues (§2.1).
//! - Claude memory import: project matching (`cwd`, `t3_workspace`, `git_common_dir`, ambiguous),
//!   5-minute settle window, `(len, mtime_ns)` cache, deleted-file retention, and status counts (§2.3).

#![allow(clippy::too_many_lines)]

use std::fs::{self, OpenOptions};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::json;
use siltbed_adapters::VendorHomes;
use siltbed_adapters::claude_memory::{MAX_MEMORY_FILE_BYTES, encode_project_path};
use siltbed_core::ingest::{IngestIssue, NormalizedEvent, SourceCursor, ToolAction};
use siltbed_core::model::{AuthorKind, Category, MAX_BODY_BYTES, OriginKind, TranscriptRole};
use siltbed_core::paths::SiltbedPaths;
use siltbed_daemon::clock::Clock;
use siltbed_daemon::collect::{self, CollectorConfig};
use siltbed_daemon::writer;
use siltbed_store::{
    EnsureProjectOutcome, IndexStore, IngestBatch, IngestOutcome, PendingReviewFilter,
    ProjectIdentity, PurgeOutcome, PurgeTarget, RecallHitItem, RecallLayer, RecallOutcome,
    RecallProjectFilter, RecallRequest, SessionInput, SourceFile, TruthStore, recall,
};

fn short_temp_dir(prefix: &str) -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix(prefix)
        .tempdir_in("/tmp")
        .unwrap()
}

fn set_mtime(path: &Path, unix_ms: i64) {
    let time = UNIX_EPOCH + Duration::from_millis(u64::try_from(unix_ms).unwrap());
    OpenOptions::new()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(time)
        .unwrap();
}

#[tokio::test]
async fn b1_codex_upgrade_reread_recovers_missed_message_and_clears_v1_issues() {
    let tmp = short_temp_dir("sbb1c");
    let paths = SiltbedPaths::from_root(tmp.path().join("s"));
    let codex_home = tmp.path().join("codex");
    let day_dir = codex_home.join("sessions/2026/12/25");
    fs::create_dir_all(&day_dir).unwrap();

    let uuid = "019488a0-0001-7000-8000-000000000011";
    let rollout_path = day_dir.join(format!("rollout-2026-12-25T09-00-00-{uuid}.jsonl"));
    let cid_241 = "q".repeat(241);
    let content = [
        json!({
            "type": "session_meta",
            "ordinal": 0,
            "payload": {
                "id": uuid,
                "cwd": "/work/codex-upgrade",
                "originator": "Codex Desktop",
                "thread_source": "user"
            }
        })
        .to_string(),
        json!({
            "type": "event_msg",
            "ordinal": 1,
            "payload": {
                "type": "item_completed",
                "item": {
                    "type": "UserMessage",
                    "id": "u-recovered",
                    "client_id": cid_241,
                    "content": [
                        {"type": "local_image", "path": "/private/shot.png"},
                        {"type": "text", "text": "Recovered user message with screenshot."}
                    ]
                }
            }
        })
        .to_string(),
        json!({
            "type": "event_msg",
            "ordinal": 2,
            "payload": {
                "type": "item_completed",
                "item": {
                    "type": "CommandExecution",
                    "id": "cmd-a",
                    "command": ["cargo", "check"],
                    "exit_code": 0
                }
            }
        })
        .to_string(),
        json!({
            "type": "event_msg",
            "ordinal": 3,
            "payload": {
                "type": "item_completed",
                "item": {"type": "ContextCompaction", "id": "cc-1"}
            }
        })
        .to_string(),
        json!({
            "type": "event_msg",
            "ordinal": 4,
            "payload": {
                "type": "item_completed",
                "item": {
                    "type": "AgentMessage",
                    "id": "msg-a",
                    "phase": "final_answer",
                    "content": [{"type": "Text", "text": "All clear."}]
                }
            }
        })
        .to_string(),
    ]
    .join("\n")
        + "\n";
    fs::write(&rollout_path, &content).unwrap();
    let meta = fs::metadata(&rollout_path).unwrap();
    let file_len = meta.len();

    // Seed the source at parser_version = 1 with old v1 issues and EOF cursor.
    let mut truth = TruthStore::open_or_init(&paths).unwrap();
    let EnsureProjectOutcome::Resolved(proj) = truth
        .ensure_project(
            &ProjectIdentity {
                cwd: Some("/work/codex-upgrade".into()),
                ..ProjectIdentity::default()
            },
            1_000,
        )
        .unwrap()
    else {
        panic!("expected project");
    };
    let seed = IngestBatch {
        provider: "codex".into(),
        locator: format!("rollout:{uuid}"),
        expected_cursor: None,
        next_cursor: SourceCursor {
            byte_offset: file_len,
            item: 0,
        },
        fingerprint: None,
        parser_version: 1,
        author_rule_version: 1,
        file: Some(SourceFile {
            len: file_len,
            mtime_ns: 1_000,
        }),
        reread: false,
        sessions: vec![SessionInput {
            native_session_id: uuid.into(),
            project_id: Some(proj.project_id),
            parent_native_session_id: None,
            parent_from_t3: false,
            title: None,
            cwd: Some("/work/codex-upgrade".into()),
            vendor_meta: None,
            started_at: Some(1_000),
            last_event_at: Some(1_000),
        }],
        events: Vec::new(),
        issues: vec![
            IngestIssue {
                native_session_id: uuid.into(),
                position: "offset:120".into(),
                reason: "unexpected_shape".into(),
                line_type: Some("item_completed".into()),
                shape: None,
                byte_len: 200,
            },
            IngestIssue {
                native_session_id: uuid.into(),
                position: "type:item_completed/ContextCompaction".into(),
                reason: "unknown_type".into(),
                line_type: Some("item_completed/ContextCompaction".into()),
                shape: None,
                byte_len: 80,
            },
        ],
    };
    assert!(matches!(
        truth.ingest_batch(&seed, 1_000).unwrap(),
        IngestOutcome::Applied(_)
    ));
    assert_eq!(truth.store_status().unwrap().issues.len(), 2);

    let (writer, writer_thread) = writer::spawn(truth).unwrap();
    let clock: Clock = Arc::new(|| 1_700_000_000_000);
    let (collector, collector_thread) = collect::spawn(
        CollectorConfig {
            paths: paths.clone(),
            home: Some(tmp.path().to_path_buf()),
            homes: VendorHomes {
                codex: Some(codex_home),
                ..VendorHomes::default()
            },
            clock,
        },
        writer.clone(),
    )
    .unwrap();

    let scan = collector.scan().await.unwrap();
    assert_eq!(scan.sources_scanned, 1);

    // Whether the startup round or the explicit `scan()` performed the v1 -> v2 reread, the
    // store must now have cleared old v1 issues, recovered the missed UserMessage, and advanced
    // `parser_version` to 2.
    let ro = TruthStore::open_read_only(&paths.store_db()).unwrap();
    let st = ro.store_status().unwrap();
    assert_eq!(st.issues, vec![], "old v1 issues must be cleared on reread");
    assert_eq!(st.events, 2, "recovered UserMessage + AgentMessage");

    let src = ro
        .source_state("codex", &format!("rollout:{uuid}"))
        .unwrap()
        .unwrap();
    assert_eq!(src.parser_version, 2);

    collector_thread.shut_down();
    writer_thread.shut_down();
}

#[tokio::test]
async fn b1_claude_memory_collector_project_matching_settle_cache_and_skips() {
    let tmp = short_temp_dir("sbb1m");
    let paths = SiltbedPaths::from_root(tmp.path().join("s"));
    let claude_home = tmp.path().join("claude");

    // Register projects:
    // - p_repo matched via git_common_dir (`/.git` stripped)
    // - p_ambig_1 & p_ambig_2 both encode to `-work-a-b` (`/work/a_b` and `/work/a-b`)
    let mut truth = TruthStore::open_or_init(&paths).unwrap();
    let EnsureProjectOutcome::Resolved(p_repo) = truth
        .ensure_project(
            &ProjectIdentity {
                git_common_dir: Some("/work/my_repo/.git".into()),
                ..ProjectIdentity::default()
            },
            1_000,
        )
        .unwrap()
    else {
        panic!("expected repo project");
    };
    let _ = truth
        .ensure_project(
            &ProjectIdentity {
                cwd: Some("/work/a_b".into()),
                ..ProjectIdentity::default()
            },
            1_000,
        )
        .unwrap();
    let _ = truth
        .ensure_project(
            &ProjectIdentity {
                cwd: Some("/work/a-b".into()),
                ..ProjectIdentity::default()
            },
            1_000,
        )
        .unwrap();

    let projects_before = truth.list_projects().unwrap().len();

    let repo_mem_dir = claude_home
        .join("projects")
        .join(encode_project_path("/work/my_repo"))
        .join("memory");
    let ambig_mem_dir = claude_home
        .join("projects")
        .join(encode_project_path("/work/a_b"))
        .join("memory");
    let unknown_mem_dir = claude_home
        .join("projects")
        .join(encode_project_path("/work/unregistered"))
        .join("memory");
    fs::create_dir_all(&repo_mem_dir).unwrap();
    fs::create_dir_all(&ambig_mem_dir).unwrap();
    fs::create_dir_all(&unknown_mem_dir).unwrap();

    let base_ms: i64 = 1_700_000_000_000;
    let settled_mtime_ms = base_ms - 600_000; // 10 min before base_ms
    let fresh_mtime_ms = base_ms - 60_000; // 1 min before base_ms (< 5 min settle)

    // 1. Settled valid feedback memory in p_repo.
    let good_file = repo_mem_dir.join("pref_fmt.md");
    fs::write(
        &good_file,
        "---\nname: pref-fmt\ndescription: Run rustfmt before push\nmetadata:\n  type: feedback\n---\n\nAlways run cargo fmt.\n",
    )
    .unwrap();
    set_mtime(&good_file, settled_mtime_ms);

    // 2. Freshly modified memory (only 1 min old -> must wait for 5 min settle window).
    let settling_file = repo_mem_dir.join("settling.md");
    fs::write(
        &settling_file,
        "---\nname: settling\ndescription: Settling memory\nmetadata:\n  type: project\n---\n\nWait five minutes.\n",
    )
    .unwrap();
    set_mtime(&settling_file, fresh_mtime_ms);

    // 3. Too large (> 64 KiB).
    let large_file = repo_mem_dir.join("too_large.md");
    fs::write(
        &large_file,
        vec![b'a'; usize::try_from(MAX_MEMORY_FILE_BYTES + 10).unwrap()],
    )
    .unwrap();
    set_mtime(&large_file, settled_mtime_ms);

    // 4. Invalid format (missing closing ---).
    let bad_fmt = repo_mem_dir.join("bad_fmt.md");
    fs::write(&bad_fmt, "---\nname: broken\ndescription: oops\n").unwrap();
    set_mtime(&bad_fmt, settled_mtime_ms);

    // 5. Rejected by remember validation (body > 16 KiB, file still <= 64 KiB).
    let rejected_file = repo_mem_dir.join("huge_body.md");
    let huge_body = "b".repeat(MAX_BODY_BYTES + 100);
    fs::write(
        &rejected_file,
        format!("---\nname: big\ndescription: Big body\n---\n\n{huge_body}\n"),
    )
    .unwrap();
    set_mtime(&rejected_file, settled_mtime_ms);

    // 6. Ambiguous project dir (matches 2 projects) & unknown project dir (matches 0).
    let ambig_file = ambig_mem_dir.join("ambig.md");
    fs::write(&ambig_file, "---\nname: a\ndescription: Ambig\n---\nBody\n").unwrap();
    set_mtime(&ambig_file, settled_mtime_ms);

    let unknown_file = unknown_mem_dir.join("unknown.md");
    fs::write(
        &unknown_file,
        "---\nname: u\ndescription: Unknown\n---\nBody\n",
    )
    .unwrap();
    set_mtime(&unknown_file, settled_mtime_ms);

    // 7. MEMORY.md index must be ignored completely (not even counted in `files`).
    fs::write(repo_mem_dir.join("MEMORY.md"), "# Index\n").unwrap();

    let now = Arc::new(AtomicI64::new(base_ms));
    let clock_ref = Arc::clone(&now);
    let clock: Clock = Arc::new(move || clock_ref.load(Ordering::SeqCst));

    let (writer, writer_thread) = writer::spawn(truth).unwrap();
    let (collector, collector_thread) = collect::spawn(
        CollectorConfig {
            paths: paths.clone(),
            home: Some(tmp.path().to_path_buf()),
            homes: VendorHomes {
                claude: Some(claude_home),
                ..VendorHomes::default()
            },
            clock,
        },
        writer.clone(),
    )
    .unwrap();

    // Round 1 at base_ms: `good_file` imported (either in the immediate startup round or this
    // explicit scan), `settling_file` waits, all skips counted.
    let rep1 = collector.scan().await.unwrap();
    assert_eq!(rep1.memory_imports.files, 7);
    assert_eq!(rep1.memory_imports.updated, 0);
    assert_eq!(rep1.memory_imports.project_unknown, 2);
    assert_eq!(rep1.memory_imports.too_large, 1);
    assert_eq!(rep1.memory_imports.invalid_format, 1);
    assert_eq!(rep1.memory_imports.rejected, 1);
    assert_eq!(rep1.memory_imports.blocked, 0);
    assert_eq!(rep1.memory_imports.unreadable, 0);
    assert_eq!(collector.memory_imports(), rep1.memory_imports);

    // Must NOT register any new project for unknown project dir.
    let ro = TruthStore::open_read_only(&paths.store_db()).unwrap();
    assert_eq!(ro.list_projects().unwrap().len(), projects_before);
    let pending = ro
        .list_pending_reviews(&PendingReviewFilter::default())
        .unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].project_id, Some(p_repo.project_id.clone()));
    assert_eq!(pending[0].head_category, Category::Preference);
    assert_eq!(pending[0].head_title, "Run rustfmt before push");

    // Round 2 at base_ms + 5 min: `settling_file` is now >= 5 min old and imports; cached
    // unchanged files are skipped without re-reading while preserving skip counts.
    now.store(base_ms + 300_000, Ordering::SeqCst);
    let rep2 = collector.scan().await.unwrap();
    assert_eq!(rep2.memory_imports.files, 7);
    assert_eq!(rep2.memory_imports.imported, 1);
    assert_eq!(rep2.memory_imports.project_unknown, 2);
    assert_eq!(rep2.memory_imports.too_large, 1);
    assert_eq!(rep2.memory_imports.invalid_format, 1);
    assert_eq!(rep2.memory_imports.rejected, 1);

    let pending2 = ro
        .list_pending_reviews(&PendingReviewFilter::default())
        .unwrap();
    assert_eq!(pending2.len(), 2);

    // Deleting a memory file in Claude's dir leaves the already-imported memory untouched.
    fs::remove_file(&good_file).unwrap();
    let rep3 = collector.scan().await.unwrap();
    assert_eq!(rep3.memory_imports.files, 6);
    assert_eq!(
        ro.list_pending_reviews(&PendingReviewFilter::default())
            .unwrap()
            .len(),
        2
    );

    collector_thread.shut_down();
    writer_thread.shut_down();
    let _ = SystemTime::now();
}

#[tokio::test]
async fn b1_codex_upgrade_reread_preserves_deleted_action_group_tombstones() {
    // Verify both cases (§2.1):
    // 1. Standalone action group (`cmd-a:actions` holding [A, B]) followed by `task_complete`.
    // 2. Action group merged into Assistant message `msg-m` (holding [A, B]).
    // For each case:
    // - (a) Seed v1 result -> hard-delete the group event -> v2 reread -> neither A nor B
    //       resurrects, while the recovered 241-char client_id user message IS ingested.
    // - (b) Seed v1 result without deleting -> v2 reread -> the existing group event's key, ID,
    //       and actions stay completely unchanged, and only the user message is added.
    for merge_into_assistant in [false, true] {
        for purge_before_reread in [true, false] {
            let tmp = short_temp_dir("sbb1g");
            let paths = SiltbedPaths::from_root(tmp.path().join("s"));
            let codex_home = tmp.path().join("codex");
            let day_dir = codex_home.join("sessions/2026/12/25");
            fs::create_dir_all(&day_dir).unwrap();

            let uuid = "019488a0-0001-7000-8000-000000000022";
            let rollout_path = day_dir.join(format!("rollout-2026-12-25T10-00-00-{uuid}.jsonl"));
            let cid_241 = "q".repeat(241);
            let closing_line = if merge_into_assistant {
                json!({
                    "timestamp": "2026-12-25T10:00:04.000Z",
                    "type": "event_msg",
                    "ordinal": 4,
                    "payload": {
                        "type": "item_completed",
                        "item": {
                            "type": "AgentMessage",
                            "id": "msg-m",
                            "phase": "final_answer",
                            "content": [{"type": "Text", "text": "Assistant M."}]
                        }
                    }
                })
            } else {
                json!({
                    "timestamp": "2026-12-25T10:00:04.000Z",
                    "type": "event_msg",
                    "ordinal": 4,
                    "payload": {"type": "task_complete"}
                })
            };

            let content = [
                json!({
                    "timestamp": "2026-12-25T10:00:00.000Z",
                    "type": "session_meta",
                    "ordinal": 0,
                    "payload": {
                        "id": uuid,
                        "cwd": "/work/codex-tombstone",
                        "originator": "Codex Desktop",
                        "thread_source": "user"
                    }
                })
                .to_string(),
                json!({
                    "timestamp": "2026-12-25T10:00:01.000Z",
                    "type": "event_msg",
                    "ordinal": 1,
                    "payload": {
                        "type": "item_completed",
                        "item": {
                            "type": "CommandExecution",
                            "id": "cmd-a",
                            "command": "echo A",
                            "exit_code": 0
                        }
                    }
                })
                .to_string(),
                json!({
                    "timestamp": "2026-12-25T10:00:02.000Z",
                    "type": "event_msg",
                    "ordinal": 2,
                    "payload": {
                        "type": "item_completed",
                        "item": {
                            "type": "UserMessage",
                            "id": "u-241",
                            "client_id": cid_241,
                            "content": [{"type": "text", "text": "Recovered user message."}]
                        }
                    }
                })
                .to_string(),
                json!({
                    "timestamp": "2026-12-25T10:00:03.000Z",
                    "type": "event_msg",
                    "ordinal": 3,
                    "payload": {
                        "type": "item_completed",
                        "item": {
                            "type": "CommandExecution",
                            "id": "cmd-b",
                            "command": "echo B",
                            "exit_code": 0
                        }
                    }
                })
                .to_string(),
                closing_line.to_string(),
            ]
            .join("\n")
                + "\n";
            fs::write(&rollout_path, &content).unwrap();
            let file_len = fs::metadata(&rollout_path).unwrap().len();

            // Hand-construct the exact v1 event that parser v1 produced (it rejected `u-241` as
            // `unexpected_shape`, keeping cmd-a and cmd-b in one group).
            let mut truth = TruthStore::open_or_init(&paths).unwrap();
            let EnsureProjectOutcome::Resolved(proj) = truth
                .ensure_project(
                    &ProjectIdentity {
                        cwd: Some("/work/codex-tombstone".into()),
                        ..ProjectIdentity::default()
                    },
                    1_000,
                )
                .unwrap()
            else {
                panic!("expected project");
            };
            let v1_actions = vec![
                ToolAction {
                    kind: "command".into(),
                    tool: "shell".into(),
                    target: "echo A".into(),
                    ok: Some(true),
                },
                ToolAction {
                    kind: "command".into(),
                    tool: "shell".into(),
                    target: "echo B".into(),
                    ok: Some(true),
                },
            ];
            let v1_group_key = if merge_into_assistant {
                format!("{uuid}:msg-m")
            } else {
                format!("{uuid}:cmd-a:actions")
            };
            let v1_event = NormalizedEvent {
                provider: "codex".into(),
                native_session_id: uuid.into(),
                dedupe_key: v1_group_key.clone(),
                native_event_id: Some(
                    if merge_into_assistant {
                        "msg-m"
                    } else {
                        "cmd-a"
                    }
                    .into(),
                ),
                ordinal: if merge_into_assistant { 4 } else { 1 },
                role: TranscriptRole::Assistant,
                author_kind: AuthorKind::Agent,
                author_basis: "role_assistant".into(),
                author_rule_version: 1,
                origin_kind: OriginKind::Direct,
                text: if merge_into_assistant {
                    "Assistant M.".into()
                } else {
                    String::new()
                },
                quoted_spans: Vec::new(),
                t3_quoted_spans: Vec::new(),
                actions: v1_actions.clone(),
                vendor_meta: if merge_into_assistant {
                    json!({"phase": "final_answer"})
                } else {
                    json!({})
                },
                parser_version: 1,
                occurred_at: siltbed_core::time::parse_rfc3339_ms(if merge_into_assistant {
                    "2026-12-25T10:00:04.000Z"
                } else {
                    "2026-12-25T10:00:01.000Z"
                }),
            };

            let seed = IngestBatch {
                provider: "codex".into(),
                locator: format!("rollout:{uuid}"),
                expected_cursor: None,
                next_cursor: SourceCursor {
                    byte_offset: file_len,
                    item: 0,
                },
                fingerprint: None,
                parser_version: 1,
                author_rule_version: 1,
                file: Some(SourceFile {
                    len: file_len,
                    mtime_ns: 1_000,
                }),
                reread: false,
                sessions: vec![SessionInput {
                    native_session_id: uuid.into(),
                    project_id: Some(proj.project_id),
                    parent_native_session_id: None,
                    parent_from_t3: false,
                    title: None,
                    cwd: Some("/work/codex-tombstone".into()),
                    vendor_meta: None,
                    started_at: Some(1_000),
                    last_event_at: Some(1_000),
                }],
                events: vec![v1_event],
                issues: vec![IngestIssue {
                    native_session_id: uuid.into(),
                    position: "offset:200".into(),
                    reason: "unexpected_shape".into(),
                    line_type: None,
                    shape: None,
                    byte_len: 350,
                }],
            };
            let IngestOutcome::Applied(seed_rep) = truth.ingest_batch(&seed, 1_000).unwrap() else {
                panic!("expected Applied");
            };
            assert_eq!(seed_rep.events_inserted, 1);

            let identity = truth.identity().unwrap();
            let (mut index, _) = IndexStore::open(&paths, &identity).unwrap();
            index.catch_up(&truth).unwrap();
            let RecallOutcome::Ok(seeded_events) = recall(
                &truth,
                &index,
                &RecallRequest {
                    layer: RecallLayer::Transcripts,
                    projects: RecallProjectFilter::All,
                    limit: 50,
                    ..RecallRequest::default()
                },
                1_000,
            )
            .unwrap() else {
                panic!("expected ok recall");
            };
            assert_eq!(seeded_events.hits.len(), 1);
            let RecallHitItem::Event(seeded_ev) = &seeded_events.hits[0].item else {
                panic!("expected event hit");
            };
            let group_event_id = seeded_ev.event_id.clone();
            drop(index);

            if purge_before_reread {
                assert!(matches!(
                    truth
                        .purge(&PurgeTarget::Event(group_event_id.clone()), 1_500)
                        .unwrap(),
                    PurgeOutcome::Purged(_)
                ));
            }

            // Run v2 collector reread against the same file.
            let (writer, writer_thread) = writer::spawn(truth).unwrap();
            let clock: Clock = Arc::new(|| 1_700_000_000_000);
            let (collector, collector_thread) = collect::spawn(
                CollectorConfig {
                    paths: paths.clone(),
                    home: Some(tmp.path().to_path_buf()),
                    homes: VendorHomes {
                        codex: Some(codex_home),
                        ..VendorHomes::default()
                    },
                    clock,
                },
                writer.clone(),
            )
            .unwrap();
            let _ = collector.scan().await.unwrap();

            let ro = TruthStore::open_read_only(&paths.store_db()).unwrap();
            let st = ro.store_status().unwrap();
            assert_eq!(st.issues, vec![]);

            let identity = ro.identity().unwrap();
            let (mut index, _) = IndexStore::open(&paths, &identity).unwrap();
            index.catch_up(&ro).unwrap();
            let RecallOutcome::Ok(after_events) = recall(
                &ro,
                &index,
                &RecallRequest {
                    layer: RecallLayer::Transcripts,
                    projects: RecallProjectFilter::All,
                    limit: 50,
                    ..RecallRequest::default()
                },
                1_700_000_000_000,
            )
            .unwrap() else {
                panic!("expected ok recall");
            };

            if purge_before_reread {
                // Only the recovered user message exists; neither echo A nor echo B resurrected.
                assert_eq!(st.events, 1, "merge={merge_into_assistant}");
                assert_eq!(after_events.hits.len(), 1);
                let RecallHitItem::Event(ev) = &after_events.hits[0].item else {
                    panic!("expected event hit");
                };
                assert_eq!(ev.role, TranscriptRole::User);
                assert_eq!(ev.snippet.text, "Recovered user message.");
                for action_query in ["echo A", "echo B"] {
                    let RecallOutcome::Ok(search) = recall(
                        &ro,
                        &index,
                        &RecallRequest {
                            queries: vec![action_query.into()],
                            layer: RecallLayer::Transcripts,
                            projects: RecallProjectFilter::All,
                            limit: 50,
                            ..RecallRequest::default()
                        },
                        1_700_000_000_000,
                    )
                    .unwrap() else {
                        panic!("expected ok recall");
                    };
                    assert_eq!(
                        search.hits,
                        vec![],
                        "deleted action {action_query:?} must not resurrect"
                    );
                }
            } else {
                // EventId hashes (dedupe_key, role, text, actions, ...); keeping the exact same
                // EventId proves the group key and actions [A, B] stayed completely unchanged.
                assert_eq!(st.events, 2, "merge={merge_into_assistant}");
                assert_eq!(after_events.hits.len(), 2);
                assert!(
                    after_events.hits.iter().any(|h| matches!(
                        &h.item,
                        RecallHitItem::Event(ev) if ev.event_id == group_event_id
                    )),
                    "original v1 group event must stay untouched (merge={merge_into_assistant})"
                );
                assert!(after_events.hits.iter().any(|h| matches!(
                    &h.item,
                    RecallHitItem::Event(ev)
                        if ev.role == TranscriptRole::User
                            && ev.snippet.text == "Recovered user message."
                )));
            }

            collector_thread.shut_down();
            writer_thread.shut_down();
        }
    }
}

#[tokio::test]
async fn b1_claude_memory_purged_project_never_repopulates_and_unknown_is_not_cached() {
    let tmp = short_temp_dir("sbb1p");
    let paths = SiltbedPaths::from_root(tmp.path().join("s"));
    let claude_home = tmp.path().join("claude");

    let proj_path = "/work/ephemeral-proj";
    let mem_dir = claude_home
        .join("projects")
        .join(encode_project_path(proj_path))
        .join("memory");
    fs::create_dir_all(&mem_dir).unwrap();

    let base_ms: i64 = 1_700_000_000_000;
    let note = mem_dir.join("note.md");
    fs::write(
        &note,
        "---\nname: n\ndescription: Ephemeral project note\nmetadata:\n  type: fact\n---\n\nBody.\n",
    )
    .unwrap();
    set_mtime(&note, base_ms - 600_000);

    // Seed and purge the project before running the collector: shell row exists, aliases cleared.
    let mut truth = TruthStore::open_or_init(&paths).unwrap();
    let EnsureProjectOutcome::Resolved(proj) = truth
        .ensure_project(
            &ProjectIdentity {
                cwd: Some(proj_path.into()),
                ..ProjectIdentity::default()
            },
            1_000,
        )
        .unwrap()
    else {
        panic!("expected project");
    };
    assert!(matches!(
        truth
            .purge(&PurgeTarget::Project(proj.project_id), 1_500)
            .unwrap(),
        PurgeOutcome::Purged(_)
    ));

    let clock: Clock = Arc::new(move || base_ms);
    let (writer, writer_thread) = writer::spawn(truth).unwrap();
    let (collector, collector_thread) = collect::spawn(
        CollectorConfig {
            paths: paths.clone(),
            home: Some(tmp.path().to_path_buf()),
            homes: VendorHomes {
                claude: Some(claude_home),
                ..VendorHomes::default()
            },
            clock,
        },
        writer.clone(),
    )
    .unwrap();

    // Round 1: purged project shell must be treated as unknown and never imported into.
    let rep1 = collector.scan().await.unwrap();
    assert_eq!(rep1.memory_imports.files, 1);
    assert_eq!(rep1.memory_imports.imported, 0);
    assert_eq!(rep1.memory_imports.project_unknown, 1);

    let ro = TruthStore::open_read_only(&paths.store_db()).unwrap();
    assert_eq!(
        ro.list_pending_reviews(&PendingReviewFilter::default())
            .unwrap(),
        vec![]
    );

    // Register a fresh project at the same path; because `ProjectUnknown` was not cached, the
    // next scan imports the unchanged file immediately.
    let new_pid = writer
        .run(siltbed_daemon::writer::Priority::High, move |t| {
            let EnsureProjectOutcome::Resolved(p) = t.ensure_project(
                &ProjectIdentity {
                    cwd: Some(proj_path.into()),
                    ..ProjectIdentity::default()
                },
                2_000,
            )?
            else {
                panic!("expected new project");
            };
            Ok(p.project_id)
        })
        .await
        .unwrap();

    let rep2 = collector.scan().await.unwrap();
    assert_eq!(rep2.memory_imports.files, 1);
    assert_eq!(rep2.memory_imports.imported, 1);
    assert_eq!(rep2.memory_imports.project_unknown, 0);

    let pending = ro
        .list_pending_reviews(&PendingReviewFilter::default())
        .unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].project_id, Some(new_pid));

    collector_thread.shut_down();
    writer_thread.shut_down();
}
