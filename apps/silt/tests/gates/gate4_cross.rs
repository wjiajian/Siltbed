//! Gate 4: Cross-agent interoperability and fail-open `SessionStart` Hook resilience (§3.16).

use std::fs;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use siltbed_core::api::human::{HumanApproveRequest, HumanReviewRequest};
use siltbed_core::api::memory::ApproveOutcome;
use siltbed_core::ids::MemoryId;
use siltbed_human_api::HumanClient;

use crate::common::{
    PidCleanupGuard, TestEnv, extract_field, init_fake_git_repo, wait_daemon_ready,
    wait_index_ready,
};

#[tokio::test]
async fn gate4_cross_agent_sharing_across_all_three_vendors() {
    let env = TestEnv::new("sbg4a");
    let repo = env.dir_path().join("repo-cross");
    init_fake_git_repo(&repo, "https://github.com/example/cross-agent.git", "main");

    let mut daemon = env.spawn_daemon(false, None);
    let human = env.human();
    wait_daemon_ready(&human).await;
    wait_index_ready(&human).await;

    let vendors = ["claude_code", "codex", "antigravity"];

    for (idx, writer) in vendors.iter().enumerate() {
        let token = format!("CROSSAGENT_TOKEN_{idx}_{}", writer.to_uppercase());
        let title = format!("Shared rule from {writer} ({token})");
        let body = format!("Every agent must follow {token} on this repository.");
        let topic = format!("cross/{writer}");

        // 1. Writer submits memory via its real `silt mcp --client <writer>` process.
        let mut mcp_writer = env.spawn_mcp(&repo, Some(writer), &[]);
        mcp_writer.initialize(writer);
        let (is_err, rem_text) = mcp_writer.call_tool(
            "remember",
            &json!({
                "title": title,
                "body": body,
                "scope": "project",
                "category": "decision",
                "reason": format!("written by {writer}"),
                "topic_key": topic
            }),
        );
        assert!(!is_err, "{writer} remember failed: {rem_text}");
        let memory_id = extract_field(&rem_text, "memory_id=");
        drop(mcp_writer);

        // 2. Start and initialize the OTHER two agents' MCP processes BEFORE approving, so their
        // first `recall` fires immediately after `approve` returns (no process startup delay and
        // no `wait_index_caught_up` masking missed index synchronization).
        let mut readers: Vec<(&str, crate::common::McpClient)> = vendors
            .iter()
            .filter(|r| **r != *writer)
            .map(|reader| {
                let mut mcp_reader = env.spawn_mcp(
                    &repo,
                    Some(reader),
                    &[(
                        "CLAUDE_CODE_SESSION_ID",
                        &format!("fresh-sess-{idx}-{reader}"),
                    )],
                );
                mcp_reader.initialize(reader);
                (*reader, mcp_reader)
            })
            .collect();

        // 3. Human approves it via HumanClient.
        let rev = human
            .review(&HumanReviewRequest {
                memory_id: Some(MemoryId::from_raw(memory_id.clone())),
                ..HumanReviewRequest::default()
            })
            .await
            .unwrap();
        assert_eq!(rev.items.len(), 1);
        let item = &rev.items[0];
        let approved = human
            .approve(&HumanApproveRequest {
                memory_id: item.memory_id.clone(),
                version_id: item.head_version_id.clone(),
                content_hash: item.head_content_hash,
                supersede_decision: None,
                reason: Some("cross-agent gate approval".to_string()),
                expected_state: None,
            })
            .await
            .unwrap();
        assert!(matches!(approved, ApproveOutcome::Approved { .. }));

        // 4. Immediately run each reader's FIRST `recall` with no retry and no wait helper.
        for (reader, mcp_reader) in &mut readers {
            let (rec_err, recall_text) = mcp_reader.call_tool(
                "recall",
                &json!({
                    "queries": [token],
                    "layer": "refined",
                    "project": "current"
                }),
            );
            assert!(!rec_err, "{reader} recall failed: {recall_text}");
            assert!(
                recall_text.contains(&memory_id) && recall_text.contains(&token),
                "{reader} immediate first recall did not find {writer}'s memory:\n{recall_text}"
            );
        }

        // 5. Verify `open`, `bootstrap`, and fresh `SessionStart` hook for both readers.
        for (reader, mut mcp_reader) in readers {
            let (open_err, open_text) =
                mcp_reader.call_tool("open", &json!({ "memory_id": memory_id }));
            assert!(!open_err, "{reader} open failed: {open_text}");
            assert!(
                open_text.contains(&title) && open_text.contains(&body),
                "{reader} open missing content from {writer}:\n{open_text}"
            );

            let (boot_err, boot_text) = mcp_reader.call_tool("bootstrap", &json!({}));
            assert!(!boot_err, "{reader} bootstrap failed: {boot_text}");
            assert!(
                boot_text.contains(&title) && boot_text.contains(&body),
                "{reader} bootstrap missing {writer}'s approved memory:\n{boot_text}"
            );
            drop(mcp_reader);

            // For hook-capable clients, also verify fresh SessionStart hook emits it.
            if matches!(reader, "claude_code" | "codex") {
                let stdin_json = serde_json::to_vec(&json!({
                    "session_id": format!("hook-fresh-{idx}-{reader}"),
                    "cwd": repo.to_str().unwrap(),
                    "source": "startup",
                    "hook_event_name": "SessionStart"
                }))
                .unwrap();
                let (out, dur) = env.run_hook(&repo, reader, &stdin_json);
                assert!(out.status.success());
                assert_eq!(out.stderr, Vec::<u8>::new());
                assert!(dur < Duration::from_secs(2), "hook took {dur:?}");
                let parsed: Value =
                    serde_json::from_slice(&out.stdout).expect("valid hook JSON output");
                let ctx = parsed["hookSpecificOutput"]["additionalContext"]
                    .as_str()
                    .expect("additionalContext string");
                assert!(
                    ctx.contains(&title) && ctx.contains(&body),
                    "{reader} SessionStart hook missing {writer}'s memory:\n{ctx}"
                );
            }
        }
    }

    daemon.stop();
}

#[tokio::test]
async fn gate4_hook_exits_zero_silently_on_absent_frozen_and_corrupt_daemon() {
    // Scenario A: Daemon is absent (cold start, empty store).
    {
        let env = TestEnv::new("sbg4b1");
        let repo = env.dir_path().join("repo-absent");
        init_fake_git_repo(&repo, "https://github.com/example/absent.git", "main");
        let mut guard = PidCleanupGuard::new(env.paths.clone());

        let stdin_json = serde_json::to_vec(&json!({
            "session_id": "sess-absent",
            "cwd": repo.to_str().unwrap(),
            "source": "startup",
            "hook_event_name": "SessionStart"
        }))
        .unwrap();

        let (out, dur) = env.run_hook(&repo, "claude_code", &stdin_json);
        assert!(out.status.success(), "absent daemon hook must exit 0");
        assert!(
            out.stdout.is_empty(),
            "absent daemon hook must emit no stdout"
        );
        assert!(
            out.stderr.is_empty(),
            "absent daemon hook must emit no stderr"
        );
        assert!(
            dur < Duration::from_millis(2_500),
            "absent daemon hook exceeded budget: {dur:?}"
        );

        // Clean up any daemon that the hook spawned in the background.
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            guard.track_running().await;
            if env.paths.daemon_socket().exists()
                && HumanClient::new(env.paths.clone()).hello().await.is_ok()
            {
                guard.track_running().await;
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        guard.stop_now();
    }

    // Scenario B: Daemon is running, then frozen with SIGSTOP.
    {
        let env = TestEnv::new("sbg4b2");
        let repo = env.dir_path().join("repo-frozen");
        init_fake_git_repo(&repo, "https://github.com/example/frozen.git", "main");

        let mut daemon = env.spawn_daemon(false, None);
        wait_daemon_ready(&env.human()).await;

        daemon.send_signal(libc::SIGSTOP);

        let stdin_json = serde_json::to_vec(&json!({
            "session_id": "sess-frozen",
            "cwd": repo.to_str().unwrap(),
            "source": "startup",
            "hook_event_name": "SessionStart"
        }))
        .unwrap();

        let (out, dur) = env.run_hook(&repo, "codex", &stdin_json);
        // Resume and stop the frozen daemon cleanly before asserting.
        daemon.send_signal(libc::SIGCONT);
        daemon.stop();

        assert!(out.status.success(), "frozen daemon hook must exit 0");
        assert!(
            out.stdout.is_empty(),
            "frozen daemon hook must emit no stdout"
        );
        assert!(
            out.stderr.is_empty(),
            "frozen daemon hook must emit no stderr"
        );
        assert!(
            dur >= Duration::from_millis(1_200) && dur <= Duration::from_millis(2_500),
            "frozen daemon hook should time out around 1.5s, took {dur:?}"
        );
    }

    // Scenario C: Corrupt `store.db` on disk (daemon fails to open and must not overwrite it).
    {
        let env = TestEnv::new("sbg4b3");
        let repo = env.dir_path().join("repo-corrupt");
        init_fake_git_repo(&repo, "https://github.com/example/corrupt.git", "main");

        fs::create_dir_all(env.paths.root()).unwrap();
        let corrupt_payload = b"CORRUPTED_SILTBED_STORE_HEADER_NOT_SQLITE_BYTES";
        fs::write(env.paths.store_db(), corrupt_payload).unwrap();

        let stdin_json = serde_json::to_vec(&json!({
            "session_id": "sess-corrupt",
            "cwd": repo.to_str().unwrap(),
            "source": "startup",
            "hook_event_name": "SessionStart"
        }))
        .unwrap();

        let (out, dur) = env.run_hook(&repo, "claude_code", &stdin_json);
        assert!(out.status.success(), "corrupt store hook must exit 0");
        assert!(
            out.stdout.is_empty(),
            "corrupt store hook must emit no stdout"
        );
        assert!(
            out.stderr.is_empty(),
            "corrupt store hook must emit no stderr"
        );
        assert!(
            dur < Duration::from_millis(2_500),
            "corrupt store hook exceeded budget: {dur:?}"
        );
        // Corrupt store.db must remain untouched (no silent fresh empty DB created).
        assert_eq!(fs::read(env.paths.store_db()).unwrap(), corrupt_payload);
    }
}
