#![cfg(unix)]
#![allow(clippy::too_many_lines)]

//! Daemon integration tests for B3 step 5 conversation sources (`docs/MODULES_AND_ACCESS.md` §8):
//! - Disabling one source blocks new files & appended lines to existing files (after proving both
//!   ingest when enabled), while the other two sources keep collecting normally.
//! - Existing data from a disabled source remains searchable (`recall`), inspectable (`open`),
//!   and hard-deletable (`purge`); disabled client can still `recall` and `remember` (un-ingested
//!   quote stays proposed, not auto-promoted).
//! - Claude memory files are NOT imported while Claude Code is disabled (after proving import works
//!   when enabled), and are imported once re-enabled.
//! - Errors for a disabled source disappear immediately from `source_errors` and `sources`.
//! - Every directory validation rejection rule in §8.4.
//! - Same session appearing in old & new directories creates zero duplicate sessions/events.
//! - Custom directory disappearing reports an error and never falls back to default.
//! - `DaemonStatus` JSON fields remain unchanged.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use siltbed_adapters::VendorHomes;
use siltbed_api::agent::AgentClient;
use siltbed_core::api::agent::{AgentContext, AgentRememberRequest};
use siltbed_core::api::human::{
    HumanOpenRequest, HumanPurgePlanRequest, HumanPurgeRequest, HumanReviewRequest,
    HumanSourceSetRequest, SourceSetAction,
};
use siltbed_core::api::memory::RememberOutcome;
use siltbed_core::api::purge::{PurgeOutcome, PurgePlanOutcome, PurgeTarget};
use siltbed_core::api::read::OpenEventsOutcome;
use siltbed_core::api::rpc::{BootstrapProjectSelector, OpenOutcome, OpenTarget};
use siltbed_core::api::search::{RecallHitItem, RecallOutcome, RecallRequest};
use siltbed_core::ingest::encode_claude_project_path;
use siltbed_core::model::{Category, HeadState, Lifecycle, Scope, Stance};
use siltbed_core::paths::SiltbedPaths;
use siltbed_core::recall::{RecallLayer, RecallProjectFilter};
use siltbed_daemon::{BoundDaemon, DaemonConfig};
use siltbed_human_api::HumanClient;
use siltbed_store::TruthStore;
use tokio::sync::oneshot;

struct TestDaemon {
    tmp: tempfile::TempDir,
    home: PathBuf,
    paths: SiltbedPaths,
    claude_dir: PathBuf,
    codex_dir: PathBuf,
    gemini_dir: PathBuf,
    clock_ms: Arc<AtomicI64>,
    shutdown: Option<oneshot::Sender<()>>,
    server: Option<tokio::task::JoinHandle<()>>,
}

impl TestDaemon {
    async fn start(prefix: &str) -> Self {
        let tmp = tempfile::Builder::new()
            .prefix(prefix)
            .tempdir_in("/tmp")
            .expect("create short /tmp dir");
        let home = tmp.path().join("u");
        let root = tmp.path().join("s");
        let claude_dir = home.join(".claude");
        let codex_dir = home.join(".codex");
        let gemini_dir = home.join(".gemini");
        fs::create_dir_all(&claude_dir).unwrap();
        fs::create_dir_all(&codex_dir).unwrap();
        fs::create_dir_all(&gemini_dir).unwrap();

        let paths = SiltbedPaths::from_root(root);
        let clock_ms = Arc::new(AtomicI64::new(1_700_000_000_000));
        let clock_ref = Arc::clone(&clock_ms);
        let config = DaemonConfig::new(paths.clone())
            .with_home(Some(home.clone()))
            .with_homes(VendorHomes {
                claude: Some(claude_dir.clone()),
                codex: Some(codex_dir.clone()),
                gemini: Some(gemini_dir.clone()),
                t3: None,
            })
            .with_clock(Arc::new(move || clock_ref.load(Ordering::SeqCst)));

        let bound = BoundDaemon::bind_with_config(config).unwrap();
        let (tx, rx) = oneshot::channel::<()>();
        let server = tokio::spawn(async move {
            bound
                .serve_until(async move {
                    let _ = rx.await;
                })
                .await
                .unwrap();
        });

        let me = Self {
            tmp,
            home,
            paths,
            claude_dir,
            codex_dir,
            gemini_dir,
            clock_ms,
            shutdown: Some(tx),
            server: Some(server),
        };
        me.wait_ready().await;
        me
    }

    fn human(&self) -> HumanClient {
        HumanClient::new(self.paths.clone())
    }

    fn agent(&self) -> AgentClient {
        AgentClient::new(self.paths.clone())
    }

    fn advance_ms(&self, delta: i64) {
        self.clock_ms.fetch_add(delta, Ordering::SeqCst);
    }

    async fn wait_ready(&self) {
        let client = self.human();
        let deadline = Instant::now() + Duration::from_secs(15);
        while Instant::now() < deadline {
            if client.hello().await.is_ok() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("daemon did not become ready");
    }

    async fn wait_index(&self) {
        let client = self.human();
        let deadline = Instant::now() + Duration::from_secs(15);
        while Instant::now() < deadline {
            if let Ok(st) = client.status().await
                && st.index_ready
                && st.index_lag == Some(0)
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("index did not catch up");
    }

    async fn stop(mut self) {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
        if let Some(srv) = self.server.take() {
            srv.await.unwrap();
        }
    }
}

impl Drop for TestDaemon {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
        if let Some(srv) = self.server.take() {
            srv.abort();
        }
    }
}

fn claude_line(uuid: &str, cwd: &str, text: &str) -> String {
    json!({
        "type": "user",
        "uuid": uuid,
        "timestamp": "2026-12-22T09:00:00.000Z",
        "cwd": cwd,
        "origin": { "kind": "human" },
        "message": { "role": "user", "content": text }
    })
    .to_string()
}

fn write_claude_file(root: &Path, project_dir: &str, sess_uuid: &str, lines: &[String]) -> PathBuf {
    let dir = root.join("projects").join(project_dir);
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join(format!("{sess_uuid}.jsonl"));
    let mut body = lines.join("\n");
    body.push('\n');
    fs::write(&path, body).unwrap();
    path
}

fn append_line(path: &Path, line: &str) {
    let mut f = OpenOptions::new().append(true).open(path).unwrap();
    writeln!(f, "{line}").unwrap();
}

fn write_codex_file(root: &Path, uuid: &str, text: &str) -> PathBuf {
    let dir = root.join("sessions/2026/12/22");
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join(format!("rollout-2026-12-22T09-00-00-{uuid}.jsonl"));
    let head = json!({
        "type": "session_meta",
        "timestamp": "2026-12-22T09:00:00.000Z",
        "payload": {
            "id": uuid,
            "cwd": "/work/codex-proj",
            "originator": "Codex Desktop",
            "thread_source": "user"
        }
    });
    let msg = json!({
        "type": "event_msg",
        "ordinal": 1,
        "timestamp": "2026-12-22T09:00:01.000Z",
        "payload": {
            "type": "item_completed",
            "item": {
                "type": "UserMessage",
                "id": format!("um-{uuid}"),
                "content": [{ "type": "text", "text": text }]
            }
        }
    });
    fs::write(&path, format!("{head}\n{msg}\n")).unwrap();
    path
}

fn write_agy_file(root: &Path, sid: &str, text: &str) -> PathBuf {
    let dir = root
        .join("antigravity/brain")
        .join(sid)
        .join(".system_generated/logs");
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join("transcript_full.jsonl");
    let line = json!({
        "step_index": 0,
        "source": "USER_EXPLICIT",
        "type": "USER_INPUT",
        "status": "DONE",
        "created_at": "2026-12-22T09:00:00.000Z",
        "content": format!("<USER_REQUEST>{text}</USER_REQUEST>")
    });
    fs::write(&path, format!("{line}\n")).unwrap();
    path
}

fn write_claude_memory_file(
    claude_root: &Path,
    proj_dir: &str,
    name: &str,
    title: &str,
    body: &str,
) {
    let dir = claude_root.join("projects").join(proj_dir).join("memory");
    fs::create_dir_all(&dir).unwrap();
    let content = format!(
        "---\nname: {name}\ndescription: {title}\nmetadata:\n  type: feedback\n---\n{body}\n"
    );
    fs::write(dir.join(format!("{name}.md")), content).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn disable_blocks_new_and_appended_content_keeps_others_and_old_data_and_skips_claude_memory()
{
    let d = TestDaemon::start("sbsda").await;
    let human = d.human();
    let agent = d.agent();

    let cwd = "/work/demo-alpha";
    let enc_proj = encode_claude_project_path(cwd);
    let claude_s1 = "019488a0-0100-7000-8000-000000000001";
    let claude_file1 = write_claude_file(
        &d.claude_dir,
        &enc_proj,
        claude_s1,
        &[claude_line(
            "u-1",
            cwd,
            "AlphaBaselineToken stays searchable.",
        )],
    );
    write_codex_file(
        &d.codex_dir,
        "019488a0-0100-7000-8000-000000000002",
        "CodexInitialToken works.",
    );
    write_agy_file(&d.gemini_dir, "agy-s1", "AgyInitialToken works.");

    // Control check: all 3 sources ingest when enabled.
    human.scan().await.unwrap();
    d.wait_index().await;

    // Control check for Claude memory import when enabled: settle past 5-minute window and scan.
    write_claude_memory_file(
        &d.claude_dir,
        &enc_proj,
        "mem_enabled",
        "Enabled memory rule",
        "Imported while Claude Code is enabled.",
    );
    // Advance clock well past the file's real mtime (system time + 10 min) so settle check passes.
    let future_ms = i64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis(),
    )
    .unwrap()
        + 10 * 60 * 1_000;
    d.clock_ms.store(future_ms, Ordering::SeqCst);
    let mem_rep = human.scan().await.unwrap();
    assert_eq!(mem_rep.memory_imports.imported, 1);

    // Check DaemonStatus JSON does NOT contain any new source fields.
    let status_val: Value = serde_json::to_value(human.status().await.unwrap()).unwrap();
    assert!(status_val.get("sources").is_none());
    assert!(status_val.get("source_settings").is_none());

    // Record Claude's cursor before disabling.
    let ro = TruthStore::open_read_only(&d.paths.store_db()).unwrap();
    let claude_file1_canon = fs::canonicalize(&claude_file1).unwrap();
    let cursor_before = ro
        .source_state("claude_code", claude_file1_canon.to_str().unwrap())
        .unwrap()
        .unwrap()
        .cursor;

    // Disable `claude_code`.
    let disabled_item = human
        .source_set(&HumanSourceSetRequest {
            provider: "claude-code".into(),
            action: SourceSetAction::Disable,
            root_dir: None,
        })
        .await
        .unwrap();
    assert!(!disabled_item.enabled);

    // 1. Append to existing Claude file + create a brand new Claude file + create a new Claude memory file.
    append_line(
        &claude_file1,
        &claude_line("u-2", cwd, "DisabledAppendedToken must not ingest."),
    );
    let claude_s2 = "019488a0-0100-7000-8000-000000000003";
    write_claude_file(
        &d.claude_dir,
        &enc_proj,
        claude_s2,
        &[claude_line(
            "u-3",
            cwd,
            "DisabledNewFileToken must not ingest.",
        )],
    );
    write_claude_memory_file(
        &d.claude_dir,
        &enc_proj,
        "mem_disabled",
        "Disabled memory rule",
        "Must NOT be imported while Claude Code is disabled.",
    );

    // 2. Add new files to Codex & Antigravity while Claude is disabled.
    write_codex_file(
        &d.codex_dir,
        "019488a0-0100-7000-8000-000000000004",
        "CodexSecondToken ingests normally.",
    );
    write_agy_file(&d.gemini_dir, "agy-s2", "AgySecondToken ingests normally.");

    d.advance_ms(10 * 60 * 1_000);
    let rep = human.scan().await.unwrap();
    assert_eq!(rep.memory_imports.files, 0);
    assert_eq!(rep.memory_imports.imported, 0);
    d.wait_index().await;
    let reviews_while_disabled = human.review(&HumanReviewRequest::default()).await.unwrap();
    assert!(
        reviews_while_disabled
            .items
            .iter()
            .any(|i| i.head_title == "Enabled memory rule"),
        "control enabled memory should be present"
    );
    assert!(
        reviews_while_disabled
            .items
            .iter()
            .all(|i| i.head_title != "Disabled memory rule"),
        "memory created while disabled must NOT be imported"
    );

    // Verify Claude got ZERO new events and cursor stayed unchanged, while Codex & Antigravity grew!
    let sources_resp = human.sources().await.unwrap();
    let by_provider = |p: &str| {
        sources_resp
            .sources
            .iter()
            .find(|s| s.provider == p)
            .unwrap()
            .clone()
    };
    assert_eq!(by_provider("claude_code").events, 1);
    assert_eq!(by_provider("claude_code").sessions, 1);
    assert_eq!(by_provider("codex").events, 2);
    assert_eq!(by_provider("antigravity").events, 2);
    let cursor_after = ro
        .source_state("claude_code", claude_file1_canon.to_str().unwrap())
        .unwrap()
        .unwrap()
        .cursor;
    assert_eq!(cursor_after, cursor_before);

    // 3. Old Claude data is still searchable (`recall`), inspectable (`open`), and hard-deletable (`purge`).
    let RecallOutcome::Ok(found) = human
        .recall(&RecallRequest {
            queries: vec!["AlphaBaselineToken".into()],
            layer: RecallLayer::All,
            projects: RecallProjectFilter::All,
            ..RecallRequest::default()
        })
        .await
        .unwrap()
    else {
        panic!("expected recall ok");
    };
    assert_eq!(found.hits.len(), 1);
    let RecallHitItem::Event(ev_hit) = &found.hits[0].item else {
        panic!("expected event hit");
    };
    let OpenOutcome::Events(OpenEventsOutcome::Found(win)) = human
        .open(&HumanOpenRequest {
            target: OpenTarget::Events {
                event_id: ev_hit.event_id.clone(),
                session_id: None,
                before: 0,
                after: 0,
                text_from: 0,
            },
            include_human_only_states: true,
        })
        .await
        .unwrap()
    else {
        panic!("expected open event");
    };
    assert!(win.event.text.contains("AlphaBaselineToken"));

    // 4. Disabled source's client can still `remember`, but quoting un-ingested words stays `proposed`.
    let rem = agent
        .remember(&AgentRememberRequest {
            context: AgentContext {
                provider: "claude_code".into(),
                native_session_id: Some(claude_s2.into()),
                t3_thread_id: None,
                cwd: Some(cwd.into()),
                git_remote: None,
                git_common_dir: None,
                git_branch: None,
            },
            scope: Scope::Project,
            project: BootstrapProjectSelector::Current,
            lifecycle: Lifecycle::Durable,
            topic_key: None,
            memory_id: None,
            expected_version: None,
            supersedes_memory_id: None,
            category: Category::Fact,
            stance: Stance::Affirmed,
            title: "Quote from disabled period".into(),
            body: "DisabledNewFileToken must not ingest.".into(),
            reason: "agent proposal".into(),
            quote: Some("DisabledNewFileToken must not ingest.".into()),
            refs: Vec::new(),
            confidence: 1.0,
            valid_from: None,
            valid_to: None,
            expires_at: None,
            idempotency_key: None,
        })
        .await
        .unwrap();
    let RememberOutcome::Written { state, .. } = rem else {
        panic!("expected written remember outcome");
    };
    assert_eq!(state.head_state, HeadState::Proposed);
    assert!(state.effective_version_id.is_none());

    // Hard-delete the old Claude event while Claude is disabled.
    let plan_resp = human
        .purge_plan(&HumanPurgePlanRequest {
            target: PurgeTarget::Event(ev_hit.event_id.clone()),
        })
        .await
        .unwrap();
    let PurgePlanOutcome::Planned(plan) = plan_resp.outcome else {
        panic!("expected purge plan");
    };
    let purge_resp = human
        .purge(&HumanPurgeRequest {
            target: PurgeTarget::Event(ev_hit.event_id.clone()),
            plan_token: plan.plan_token,
        })
        .await
        .unwrap();
    assert!(matches!(purge_resp.outcome, PurgeOutcome::Purged(_)));

    // 5. Re-enable Claude Code: backfills appended line, new file, AND settled Claude memory file!
    human
        .source_set(&HumanSourceSetRequest {
            provider: "claude_code".into(),
            action: SourceSetAction::Enable,
            root_dir: None,
        })
        .await
        .unwrap();
    d.advance_ms(10 * 60 * 1_000);
    let _ = human.scan().await.unwrap();
    let reviews_after_enable = human.review(&HumanReviewRequest::default()).await.unwrap();
    assert!(
        reviews_after_enable
            .items
            .iter()
            .any(|i| i.head_title == "Disabled memory rule"),
        "memory created while disabled must be backfilled after re-enabling"
    );
    let after_re_enable = human.sources().await.unwrap();
    let claude_after = after_re_enable
        .sources
        .iter()
        .find(|s| s.provider == "claude_code")
        .unwrap();
    // 1 appended event on s1 + 1 new event on s2 (original event was purged).
    assert_eq!(claude_after.events, 2);

    d.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn disabled_source_errors_are_cleared_immediately() {
    let d = TestDaemon::start("sbsde").await;
    let human = d.human();

    // Create a failing Claude transcript file (chmod 000 -> permission_denied).
    let bad_uuid = "019488a0-0200-7000-8000-000000000001";
    let bad_file = write_claude_file(
        &d.claude_dir,
        "-work-err",
        bad_uuid,
        &[claude_line("u-err", "/work/err", "Unreadable file")],
    );
    fs::set_permissions(&bad_file, fs::Permissions::from_mode(0o000)).unwrap();
    let still_readable = fs::File::open(&bad_file).is_ok();
    if still_readable {
        // Running as root bypasses chmod 000.
        fs::set_permissions(&bad_file, fs::Permissions::from_mode(0o644)).unwrap();
        d.stop().await;
        return;
    }

    let rep = human.scan().await.unwrap();
    assert!(
        rep.source_errors
            .iter()
            .any(|e| e.provider == "claude_code"),
        "expected claude_code error before disable: {:?}",
        rep.source_errors
    );
    let before = human.sources().await.unwrap();
    assert_eq!(
        before
            .sources
            .iter()
            .find(|s| s.provider == "claude_code")
            .unwrap()
            .error_count,
        1
    );

    // Disable `claude_code`: error disappears immediately from status/sources and stays gone on scan.
    let disabled = human
        .source_set(&HumanSourceSetRequest {
            provider: "claude_code".into(),
            action: SourceSetAction::Disable,
            root_dir: None,
        })
        .await
        .unwrap();
    assert_eq!(disabled.error_count, 0);
    assert!(
        human
            .status()
            .await
            .unwrap()
            .source_errors
            .iter()
            .all(|e| e.provider != "claude_code")
    );
    let after_scan = human.scan().await.unwrap();
    assert!(
        after_scan
            .source_errors
            .iter()
            .all(|e| e.provider != "claude_code")
    );

    fs::set_permissions(&bad_file, fs::Permissions::from_mode(0o644)).unwrap();
    d.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn set_dir_enforces_every_rejection_rule_handles_same_session_dedupe_and_missing_custom_dir()
{
    let d = TestDaemon::start("sbsdr").await;
    let human = d.human();

    let set_dir = |provider: &str, dir: &str| {
        let human = human.clone();
        let req = HumanSourceSetRequest {
            provider: provider.to_owned(),
            action: SourceSetAction::SetDir,
            root_dir: Some(dir.to_owned()),
        };
        async move { human.source_set(&req).await }
    };

    // Prepare helper paths inside our short /tmp sandbox.
    let regular_file = d.tmp.path().join("not_a_dir");
    fs::write(&regular_file, "x").unwrap();
    let siltbed_child = d.paths.root().join("sub_inside_siltbed");
    fs::create_dir_all(&siltbed_child).unwrap();
    let siltbed_parent = d.paths.root().parent().unwrap().to_path_buf();
    let codex_child = d.codex_dir.join("nested_child");
    fs::create_dir_all(&codex_child).unwrap();
    let parent_of_codex = d.home.clone(); // also user's home!
    let custom_codex_parent = d.tmp.path().join("custom_parent");
    let custom_codex_child = custom_codex_parent.join("codex_sub");
    fs::create_dir_all(&custom_codex_child).unwrap();

    // 1. Unknown provider rejected (never treated as Antigravity).
    assert!(
        set_dir("nonexistent_vendor", custom_codex_child.to_str().unwrap())
            .await
            .is_err()
    );

    // 2. Empty & NUL byte rejected.
    assert!(set_dir("claude_code", "").await.is_err());
    assert!(set_dir("claude_code", "/tmp/bad\0path").await.is_err());

    // 3. Relative paths rejected.
    assert!(set_dir("claude_code", "relative/dir").await.is_err());
    assert!(set_dir("claude_code", "./relative").await.is_err());

    // 4. Non-existent directory rejected.
    assert!(
        set_dir(
            "claude_code",
            d.tmp.path().join("does_not_exist").to_str().unwrap()
        )
        .await
        .is_err()
    );

    // 5. Regular file rejected.
    assert!(
        set_dir("claude_code", regular_file.to_str().unwrap())
            .await
            .is_err()
    );

    // 6. Unreadable directory rejected (when not running as root).
    let unreadable = d.tmp.path().join("no_read");
    fs::create_dir_all(&unreadable).unwrap();
    fs::set_permissions(&unreadable, fs::Permissions::from_mode(0o000)).unwrap();
    if fs::read_dir(&unreadable).is_err() {
        assert!(
            set_dir("claude_code", unreadable.to_str().unwrap())
                .await
                .is_err()
        );
    }
    fs::set_permissions(&unreadable, fs::Permissions::from_mode(0o755)).unwrap();

    // 7. Filesystem root `/` rejected.
    assert!(set_dir("claude_code", "/").await.is_err());

    // 8. User home directory itself rejected.
    assert!(
        set_dir("claude_code", parent_of_codex.to_str().unwrap())
            .await
            .is_err()
    );

    // 9. SILTBED_HOME itself, its ancestor, and its descendant all rejected.
    assert!(
        set_dir("claude_code", d.paths.root().to_str().unwrap())
            .await
            .is_err()
    );
    assert!(
        set_dir("claude_code", siltbed_parent.to_str().unwrap())
            .await
            .is_err()
    );
    assert!(
        set_dir("claude_code", siltbed_child.to_str().unwrap())
            .await
            .is_err()
    );

    // 10. Overlap with another source's directory: equal, child, parent all rejected.
    assert!(
        set_dir("claude_code", d.codex_dir.to_str().unwrap())
            .await
            .is_err()
    );
    assert!(
        set_dir("claude_code", codex_child.to_str().unwrap())
            .await
            .is_err()
    );

    // Move codex to `custom_parent/codex_sub` first, then verify claude cannot take `custom_parent`
    // (parent containing codex) or `custom_parent/codex_sub` (equal) or a child beneath it.
    human
        .source_set(&HumanSourceSetRequest {
            provider: "codex".into(),
            action: SourceSetAction::SetDir,
            root_dir: Some(custom_codex_child.to_str().unwrap().into()),
        })
        .await
        .unwrap();
    assert!(
        set_dir("claude_code", custom_codex_parent.to_str().unwrap())
            .await
            .is_err()
    );
    assert!(
        set_dir("claude_code", custom_codex_child.to_str().unwrap())
            .await
            .is_err()
    );
    let grandchild = custom_codex_child.join("deep");
    fs::create_dir_all(&grandchild).unwrap();
    assert!(
        set_dir("claude_code", grandchild.to_str().unwrap())
            .await
            .is_err()
    );

    // Also test reset-dir overlap rejection: if claude moves into codex's old default dir,
    // codex's reset-dir MUST be rejected!
    human
        .source_set(&HumanSourceSetRequest {
            provider: "claude_code".into(),
            action: SourceSetAction::SetDir,
            root_dir: Some(d.codex_dir.to_str().unwrap().into()),
        })
        .await
        .unwrap();
    assert!(
        human
            .source_set(&HumanSourceSetRequest {
                provider: "codex".into(),
                action: SourceSetAction::ResetDir,
                root_dir: None,
            })
            .await
            .is_err()
    );
    // Reset claude back to default so codex can reset too.
    human
        .source_set(&HumanSourceSetRequest {
            provider: "claude_code".into(),
            action: SourceSetAction::ResetDir,
            root_dir: None,
        })
        .await
        .unwrap();
    human
        .source_set(&HumanSourceSetRequest {
            provider: "codex".into(),
            action: SourceSetAction::ResetDir,
            root_dir: None,
        })
        .await
        .unwrap();

    // 11. Same session in old default dir and new custom dir produces ZERO duplicate sessions/events.
    let shared_uuid = "019488a0-0300-7000-8000-000000000001";
    let line1 = claude_line("u-dup-1", "/work/dup", "Original turn one.");
    let line2 = claude_line("u-dup-2", "/work/dup", "Additional turn two in new dir.");
    write_claude_file(
        &d.claude_dir,
        "-work-dup",
        shared_uuid,
        std::slice::from_ref(&line1),
    );
    human.scan().await.unwrap();
    let before = human.sources().await.unwrap();
    let claude_before = before
        .sources
        .iter()
        .find(|s| s.provider == "claude_code")
        .unwrap();
    assert_eq!(claude_before.sessions, 1);
    assert_eq!(claude_before.events, 1);

    let new_claude = d.tmp.path().join("new_claude");
    write_claude_file(&new_claude, "-work-dup", shared_uuid, &[line1, line2]);

    // Changing directory immediately triggers a scan of the new directory without needing `scan`.
    let updated = human
        .source_set(&HumanSourceSetRequest {
            provider: "claude_code".into(),
            action: SourceSetAction::SetDir,
            root_dir: Some(new_claude.to_str().unwrap().into()),
        })
        .await
        .unwrap();
    assert!(!updated.is_default_dir);

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let resp = human.sources().await.unwrap();
        let c = resp
            .sources
            .iter()
            .find(|s| s.provider == "claude_code")
            .unwrap();
        if c.events == 2 {
            assert_eq!(
                c.sessions, 1,
                "same session must not be duplicated across directories"
            );
            break;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for immediate scan after set-dir; got sessions={} events={}",
            c.sessions,
            c.events
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    // 12. Custom directory disappears later -> error reported, NEVER falls back to default dir.
    fs::remove_dir_all(&new_claude).unwrap();
    let fallback_uuid = "019488a0-0300-7000-8000-000000000099";
    write_claude_file(
        &d.claude_dir,
        "-work-dup",
        fallback_uuid,
        &[claude_line(
            "u-fb",
            "/work/dup",
            "DefaultDirFallbackMustNotRun",
        )],
    );

    let missing_rep = human.scan().await.unwrap();
    assert!(
        missing_rep
            .source_errors
            .iter()
            .any(|e| e.provider == "claude_code" && e.error_code == "root_dir_missing"),
        "expected root_dir_missing error, got {:?}",
        missing_rep.source_errors
    );
    let after_missing = human.sources().await.unwrap();
    let claude_missing = after_missing
        .sources
        .iter()
        .find(|s| s.provider == "claude_code")
        .unwrap();
    assert!(!claude_missing.dir_exists);
    assert_eq!(claude_missing.error_count, 1);
    assert_eq!(
        claude_missing.events, 2,
        "must not fall back to default directory when custom dir disappears"
    );

    d.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn disabled_source_preserves_attribution_verdicts_parent_links_and_cursors() {
    let tmp = tempfile::Builder::new()
        .prefix("sbsdt3")
        .tempdir_in("/tmp")
        .unwrap();
    let home = tmp.path().join("u");
    let root = tmp.path().join("s");
    let claude_dir = home.join(".claude");
    let t3_dir = home.join(".t3");
    fs::create_dir_all(&claude_dir).unwrap();
    fs::create_dir_all(t3_dir.join("userdata")).unwrap();

    let parent_uuid = "019488a0-0500-7000-8000-000000000001";
    let child_uuid = "019488a0-0500-7000-8000-000000000002";
    let child_text = "T3 human attributed prompt that must stay preserved.";
    let child_line = json!({
        "type": "user",
        "uuid": "u-child-1",
        "timestamp": "2026-12-22T09:00:05.000Z",
        "cwd": "/work/t3-preserve",
        "entrypoint": "t3-code",
        "message": { "role": "user", "content": child_text }
    })
    .to_string();
    write_claude_file(
        &claude_dir,
        "-work-t3-preserve",
        parent_uuid,
        &[claude_line(
            "u-par-1",
            "/work/t3-preserve",
            "Parent prompt.",
        )],
    );
    let child_file = write_claude_file(&claude_dir, "-work-t3-preserve", child_uuid, &[child_line]);

    // Create T3 statev2.sqlite linking child -> parent and attributing child prompt to human.
    let t3_db = t3_dir.join("userdata/statev2.sqlite");
    let init_sql = format!(
        "PRAGMA journal_mode = WAL;
        CREATE TABLE projection_projects (
            project_id TEXT PRIMARY KEY, title TEXT NOT NULL, workspace_root TEXT NOT NULL,
            created_at TEXT NOT NULL, updated_at TEXT NOT NULL, deleted_at TEXT
        );
        CREATE TABLE orchestration_v2_projection_threads (
            thread_id TEXT PRIMARY KEY, project_id TEXT NOT NULL, title TEXT NOT NULL,
            active_provider_thread_id TEXT, created_at TEXT NOT NULL, updated_at TEXT NOT NULL,
            archived_at TEXT, deleted_at TEXT, payload_json TEXT NOT NULL
        );
        CREATE TABLE orchestration_v2_projection_provider_threads (
            provider_thread_id TEXT PRIMARY KEY, thread_id TEXT, driver TEXT,
            status TEXT NOT NULL, updated_at TEXT NOT NULL, payload_json TEXT NOT NULL
        );
        CREATE TABLE orchestration_v2_projection_messages (
            message_id TEXT PRIMARY KEY, thread_id TEXT NOT NULL, role TEXT NOT NULL,
            created_at TEXT NOT NULL, updated_at TEXT NOT NULL, payload_json TEXT NOT NULL
        );
        INSERT INTO projection_projects VALUES ('tp1', 't3p', '/work/t3-preserve', '2026-12-22T00:00:00Z', '2026-12-22T00:00:00Z', NULL);
        INSERT INTO orchestration_v2_projection_threads VALUES ('th-par', 'tp1', 'Parent', 'pt-par', '2026-12-22T09:00:00Z', '2026-12-22T09:00:00Z', NULL, NULL, '{{}}');
        INSERT INTO orchestration_v2_projection_threads VALUES ('th-ch', 'tp1', 'Child', 'pt-ch', '2026-12-22T09:00:01Z', '2026-12-22T09:00:01Z', NULL, NULL, '{{\"lineage\":{{\"parentThreadId\":\"th-par\",\"relationshipToParent\":\"subagent\"}}}}');
        INSERT INTO orchestration_v2_projection_provider_threads VALUES ('pt-par', 'th-par', 'claudeAgent', 'active', '2026-12-22T09:00:00Z', '{{\"nativeThreadRef\":{{\"driver\":\"claudeAgent\",\"nativeId\":\"{parent_uuid}\",\"strength\":\"strong\"}}}}');
        INSERT INTO orchestration_v2_projection_provider_threads VALUES ('pt-ch', 'th-ch', 'claudeAgent', 'active', '2026-12-22T09:00:01Z', '{{\"nativeThreadRef\":{{\"driver\":\"claudeAgent\",\"nativeId\":\"{child_uuid}\",\"strength\":\"strong\"}}}}');
        INSERT INTO orchestration_v2_projection_messages VALUES ('m-ch-1', 'th-ch', 'user', '2026-12-22T09:00:05.000Z', '2026-12-22T09:00:05.000Z', '{{\"createdBy\":\"user\",\"creationSource\":\"web\",\"text\":\"{child_text}\"}}');"
    );
    let st = std::process::Command::new("sqlite3")
        .arg(&t3_db)
        .arg(&init_sql)
        .status()
        .expect("run sqlite3");
    assert!(st.success());

    let paths = SiltbedPaths::from_root(root);
    let config = DaemonConfig::new(paths.clone())
        .with_home(Some(home.clone()))
        .with_homes(VendorHomes {
            claude: Some(claude_dir.clone()),
            codex: Some(home.join(".codex")),
            gemini: Some(home.join(".gemini")),
            t3: Some(t3_dir.clone()),
        })
        .with_clock(Arc::new(|| 1_700_000_000_000));
    let bound = BoundDaemon::bind_with_config(config).unwrap();
    let (tx, rx) = oneshot::channel::<()>();
    let server = tokio::spawn(async move {
        bound
            .serve_until(async move {
                let _ = rx.await;
            })
            .await
            .unwrap();
    });

    let human = HumanClient::new(paths.clone());
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline && human.hello().await.is_err() {
        tokio::time::sleep(Duration::from_millis(15)).await;
    }

    human.scan().await.unwrap();

    let query_snapshot = || -> String {
        let out = std::process::Command::new("sqlite3")
            .arg("-readonly")
            .arg(paths.store_db())
            .arg(
                "SELECT s.native_session_id, s.parent_session_id IS NOT NULL, s.parent_from_t3,
                        s.attribution_due, hex(s.attribution_stamp), e.author_kind, e.author_basis
                 FROM sessions s
                 JOIN session_events se ON se.session_id = s.id
                 JOIN events e ON e.id = se.event_id
                 WHERE s.provider = 'claude_code'
                 ORDER BY s.native_session_id, e.id;",
            )
            .output()
            .expect("sqlite3 snapshot");
        assert!(out.status.success());
        String::from_utf8(out.stdout).unwrap()
    };

    let before_snap = query_snapshot();
    assert!(
        before_snap.contains("|1|1|0|") && before_snap.contains("|human|t3_"),
        "expected T3 parent link and human attribution before disable, got:\n{before_snap}"
    );
    let ro = TruthStore::open_read_only(&paths.store_db()).unwrap();
    let child_canon = fs::canonicalize(&child_file).unwrap();
    let cursor_before = ro
        .source_state("claude_code", child_canon.to_str().unwrap())
        .unwrap()
        .unwrap()
        .cursor;

    // Disable Claude Code, then mutate T3 DB (delete the human message and remove lineage) and run scan.
    human
        .source_set(&HumanSourceSetRequest {
            provider: "claude_code".into(),
            action: SourceSetAction::Disable,
            root_dir: None,
        })
        .await
        .unwrap();
    let mutate_st = std::process::Command::new("sqlite3")
        .arg(&t3_db)
        .arg(
            "DELETE FROM orchestration_v2_projection_messages;
             UPDATE orchestration_v2_projection_threads SET payload_json = '{}' WHERE thread_id = 'th-ch';",
        )
        .status()
        .expect("mutate t3 db");
    assert!(mutate_st.success());

    human.scan().await.unwrap();

    // Old attribution verdicts, parent-child links, and cursors MUST be preserved verbatim.
    assert_eq!(query_snapshot(), before_snap);
    let cursor_after = ro
        .source_state("claude_code", child_canon.to_str().unwrap())
        .unwrap()
        .unwrap()
        .cursor;
    assert_eq!(cursor_after, cursor_before);

    let _ = tx.send(());
    server.await.unwrap();
}
