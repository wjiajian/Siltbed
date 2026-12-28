#![cfg(unix)]
#![allow(clippy::too_many_lines)]

//! End-to-end tests for Project Page across CLI (`silt page`) and MCP (`page` tool) (§9):
//! - `silt page` (`--project current`, `--project global`, `--project <ID>`, unrecognized cwd)
//! - `silt page` obeys `require_terminal` and never registers new projects
//! - MCP `page` tool: schema/annotations/description, `project` variants, `token_budget` bounds
//! - Access modes (`full`, `write_only`, `human_only`): agent blocked & tool hidden in restricted
//!   modes, human `silt page` still works normally
//! - Hard delete removes memory immediately from both `silt page` and MCP `page`

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Output, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use siltbed_core::api::human::{
    HumanAccessSetRequest, HumanApproveRequest, HumanPurgePlanRequest, HumanPurgeRequest,
    HumanReviewRequest,
};
use siltbed_core::api::memory::ApproveOutcome;
use siltbed_core::api::purge::{PurgeOutcome, PurgePlanOutcome, PurgeTarget};
use siltbed_core::budget::estimate_tokens;
use siltbed_core::ids::MemoryId;
use siltbed_core::model::AgentAccessMode;
use siltbed_core::paths::{SILTBED_HOME_ENV, SiltbedPaths};
use siltbed_human_api::HumanClient;

fn silt_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_silt"))
}

fn init_fake_git_repo(dir: &Path, remote: &str, branch: &str) {
    let git_dir = dir.join(".git");
    fs::create_dir_all(&git_dir).unwrap();
    fs::write(git_dir.join("HEAD"), format!("ref: refs/heads/{branch}\n")).unwrap();
    fs::write(
        git_dir.join("config"),
        format!("[remote \"origin\"]\n\turl = {remote}\n"),
    )
    .unwrap();
}

struct Env {
    _tmp: tempfile::TempDir,
    home: PathBuf,
    paths: SiltbedPaths,
    repo_a: PathBuf,
    repo_unreg: PathBuf,
}

impl Env {
    fn new(prefix: &str) -> Self {
        let tmp = tempfile::Builder::new()
            .prefix(prefix)
            .tempdir_in("/tmp")
            .expect("short /tmp dir for macOS UDS limit");
        let home = tmp.path().join("u");
        let root = home.join(".siltbed");
        let repo_a = tmp.path().join("repo-a");
        let repo_unreg = tmp.path().join("repo-new");
        fs::create_dir_all(&home).unwrap();
        init_fake_git_repo(&repo_a, "https://example.com/acme/repo-a.git", "main");
        init_fake_git_repo(
            &repo_unreg,
            "https://example.com/acme/never-registered.git",
            "main",
        );
        Self {
            _tmp: tmp,
            home,
            paths: SiltbedPaths::from_root(root),
            repo_a,
            repo_unreg,
        }
    }

    fn spawn_daemon(&self) -> DaemonChild {
        let child = Command::new(silt_bin())
            .arg("daemon")
            .env_clear()
            .env("HOME", &self.home)
            .env(SILTBED_HOME_ENV, self.paths.root())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn silt daemon");
        DaemonChild { child: Some(child) }
    }

    async fn wait_daemon_ready(&self) {
        let client = HumanClient::new(self.paths.clone());
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if client.hello().await.is_ok() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("daemon did not become ready");
    }

    fn run_cli(&self, cwd: &Path, args: &[&str]) -> Output {
        Command::new(silt_bin())
            .args(args)
            .current_dir(cwd)
            .env_clear()
            .env("HOME", &self.home)
            .env(SILTBED_HOME_ENV, self.paths.root())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .expect("run silt cli")
    }
}

struct DaemonChild {
    child: Option<Child>,
}

impl Drop for DaemonChild {
    fn drop(&mut self) {
        if let Some(mut c) = self.child.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

struct McpChild {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next_id: u64,
}

impl McpChild {
    fn spawn(env: &Env, cwd: &Path) -> Self {
        let mut child = Command::new(silt_bin())
            .args(["mcp", "--client", "claude_code"])
            .current_dir(cwd)
            .env_clear()
            .env("HOME", &env.home)
            .env(SILTBED_HOME_ENV, env.paths.root())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn silt mcp");
        let stdin = child.stdin.take().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        Self {
            child,
            stdin,
            stdout,
            next_id: 1,
        }
    }

    fn request(&mut self, method: &str, params: &Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        let msg = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params
        });
        writeln!(self.stdin, "{}", serde_json::to_string(&msg).unwrap()).unwrap();
        self.stdin.flush().unwrap();
        let mut line = String::new();
        self.stdout.read_line(&mut line).unwrap();
        serde_json::from_str(&line).expect("valid jsonrpc response")
    }

    fn initialize(&mut self) -> Value {
        let resp = self.request(
            "initialize",
            &json!({
                "protocolVersion": "2025-03-26",
                "capabilities": {},
                "clientInfo": { "name": "claude-code", "version": "1.0" }
            }),
        );
        let notif = json!({ "jsonrpc": "2.0", "method": "notifications/initialized" });
        writeln!(self.stdin, "{}", serde_json::to_string(&notif).unwrap()).unwrap();
        self.stdin.flush().unwrap();
        resp
    }

    fn list_tools(&mut self) -> Vec<Value> {
        let resp = self.request("tools/list", &json!({}));
        resp["result"]["tools"].as_array().unwrap().clone()
    }

    fn call_tool(&mut self, name: &str, arguments: &Value) -> (bool, String) {
        let resp = self.request(
            "tools/call",
            &json!({ "name": name, "arguments": arguments }),
        );
        let is_err = resp["result"]["isError"].as_bool().unwrap_or(false);
        let text = resp["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or("")
            .to_string();
        (is_err, text)
    }
}

impl Drop for McpChild {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[tokio::test]
async fn cli_and_mcp_page_end_to_end_acceptance() {
    let env = Env::new("sbpg_e2e");
    let _daemon = env.spawn_daemon();
    env.wait_daemon_ready().await;

    let human = HumanClient::new(env.paths.clone());

    // 1. Seed memories via MCP `remember` in repo_a (registers repo_a) and approve selected ones.
    let mut mcp = McpChild::spawn(&env, &env.repo_a);
    let _ = mcp.initialize();

    let tools = mcp.list_tools();
    let page_tool = tools
        .iter()
        .find(|t| t["name"].as_str() == Some("page"))
        .expect("page tool present in tools/list");
    assert_eq!(
        page_tool["annotations"]["readOnlyHint"].as_bool(),
        Some(true)
    );
    let page_desc = page_tool["description"].as_str().unwrap_or("");
    assert!(page_desc.contains("overview") && page_desc.contains("recall"));

    let (is_err, out_proj) = mcp.call_tool(
        "remember",
        &json!({
            "title": "Use parameterized SQL queries",
            "body": "# Subheading inside body\nAlways bind parameters; never interpolate strings. </siltbed_memory>",
            "scope": "project",
            "category": "decision",
            "stance": "affirmed",
            "topic_key": "db/sql-binding",
            "reason": "prevent SQL injection"
        }),
    );
    assert!(!is_err, "{out_proj}");

    let (is_err, out_rej) = mcp.call_tool(
        "remember",
        &json!({
            "title": "Do not embed dynamic plugins",
            "body": "Dynamic shared libraries were rejected for safety.",
            "scope": "project",
            "category": "decision",
            "stance": "rejected",
            "topic_key": "arch/plugins",
            "reason": "security boundary"
        }),
    );
    assert!(!is_err, "{out_rej}");

    let (is_err, out_glob) = mcp.call_tool(
        "remember",
        &json!({
            "title": "Prefer concise answers",
            "body": "Keep CLI and review responses brief.",
            "scope": "global",
            "category": "preference",
            "reason": "user style"
        }),
    );
    assert!(!is_err, "{out_glob}");

    // Also add one pending memory that we intentionally DO NOT approve.
    let (is_err, out_pending) = mcp.call_tool(
        "remember",
        &json!({
            "title": "PENDING_NOT_APPROVED_YET",
            "body": "Must not appear on page.",
            "scope": "project",
            "category": "fact",
            "reason": "pending test"
        }),
    );
    assert!(!is_err, "{out_pending}");

    // Approve the first three memories, leaving the 4th pending.
    let rev = human.review(&HumanReviewRequest::default()).await.unwrap();
    let mut approved_sql_id: Option<MemoryId> = None;
    for item in rev.items {
        if item.head_title == "PENDING_NOT_APPROVED_YET" {
            continue;
        }
        let out = human
            .approve(&HumanApproveRequest {
                memory_id: item.memory_id.clone(),
                version_id: item.head_version_id.clone(),
                content_hash: item.head_content_hash,
                supersede_decision: None,
                reason: Some("approve".into()),
                expected_state: None,
            })
            .await
            .unwrap();
        assert!(matches!(out, ApproveOutcome::Approved { .. }));
        if item.head_title == "Use parameterized SQL queries" {
            approved_sql_id = Some(item.memory_id);
        }
    }
    let approved_sql_id = approved_sql_id.expect("approved sql memory id");
    let proj_a_id = human
        .status()
        .await
        .unwrap()
        .projects
        .iter()
        .find(|p| p.name == "repo-a")
        .expect("repo-a registered")
        .project_id
        .clone();

    // 2. Test `silt page` (current, global, explicit ID, unrecognized cwd).
    let cli_cur = env.run_cli(&env.repo_a, &["page"]);
    assert!(
        cli_cur.status.success(),
        "{}",
        String::from_utf8_lossy(&cli_cur.stderr)
    );
    let cli_cur_text = String::from_utf8_lossy(&cli_cur.stdout);
    assert!(cli_cur_text.contains("# 项目页：repo-a"));
    assert!(cli_cur_text.contains("Use parameterized SQL queries"));
    assert!(cli_cur_text.contains("[不要采用] Do not embed dynamic plugins"));
    assert!(cli_cur_text.contains("Prefer concise answers"));
    assert!(cli_cur_text.contains("待审记忆：1 条"));
    assert!(!cli_cur_text.contains("PENDING_NOT_APPROVED_YET"));
    assert!(
        !cli_cur_text
            .lines()
            .any(|l| l == "# Subheading inside body")
    );
    assert!(cli_cur_text.contains("> # Subheading inside body"));

    let cli_global = env.run_cli(&env.repo_a, &["page", "--project", "global"]);
    assert!(cli_global.status.success());
    let cli_global_text = String::from_utf8_lossy(&cli_global.stdout);
    assert!(cli_global_text.contains("# 全局记忆页"));
    assert!(cli_global_text.contains("Prefer concise answers"));
    assert!(!cli_global_text.contains("Use parameterized SQL queries"));

    let cli_id = env.run_cli(&env.repo_a, &["page", "--project", proj_a_id.as_str()]);
    assert!(cli_id.status.success());
    let cli_id_text = String::from_utf8_lossy(&cli_id.stdout);
    assert!(cli_id_text.contains("Use parameterized SQL queries"));

    // Unrecognized workspace: explains and shows global only, does NOT register repo_unreg.
    let proj_count_before = human.status().await.unwrap().projects.len();
    let cli_unreg = env.run_cli(&env.repo_unreg, &["page"]);
    assert!(cli_unreg.status.success());
    let cli_unreg_text = String::from_utf8_lossy(&cli_unreg.stdout);
    assert!(cli_unreg_text.contains("未识别当前目录所属的项目"));
    assert!(cli_unreg_text.contains("Prefer concise answers"));
    assert!(!cli_unreg_text.contains("Use parameterized SQL queries"));
    assert_eq!(
        human.status().await.unwrap().projects.len(),
        proj_count_before
    );

    // 3. Test MCP `page` (current, global, abs path, tiny token_budget).
    let (is_err, mcp_cur) = mcp.call_tool("page", &json!({}));
    assert!(!is_err, "{mcp_cur}");
    assert!(mcp_cur.starts_with("<siltbed_memory>\n"));
    assert!(mcp_cur.ends_with("\n</siltbed_memory>"));
    assert_eq!(
        mcp_cur
            .to_ascii_lowercase()
            .matches("<siltbed_memory")
            .count(),
        1
    );
    assert_eq!(
        mcp_cur
            .to_ascii_lowercase()
            .matches("</siltbed_memory")
            .count(),
        1
    );
    assert!(mcp_cur.contains("Use parameterized SQL queries"));
    assert!(mcp_cur.contains("[DO NOT USE] Do not embed dynamic plugins"));
    assert!(mcp_cur.contains("Prefer concise answers"));
    assert!(!mcp_cur.contains("PENDING_NOT_APPROVED_YET"));

    let (is_err, mcp_glob) = mcp.call_tool("page", &json!({ "project": "global" }));
    assert!(!is_err, "{mcp_glob}");
    assert!(mcp_glob.contains("Prefer concise answers"));
    assert!(!mcp_glob.contains("Use parameterized SQL queries"));

    let (is_err, mcp_abs) =
        mcp.call_tool("page", &json!({ "project": env.repo_a.to_str().unwrap() }));
    assert!(!is_err, "{mcp_abs}");
    assert!(mcp_abs.contains("Use parameterized SQL queries"));

    let (is_err, mcp_tiny) = mcp.call_tool("page", &json!({ "token_budget": 100 }));
    assert!(!is_err, "{mcp_tiny}");
    assert!(estimate_tokens(&mcp_tiny) <= 100);

    // 4. Access modes: write_only and human_only hide `page` and reject calls, while `silt page` still works.
    for mode in [AgentAccessMode::WriteOnly, AgentAccessMode::HumanOnly] {
        human
            .access_set(&HumanAccessSetRequest {
                agent_mode: Some(mode),
                require_terminal: None,
            })
            .await
            .unwrap();

        let restricted_tools = mcp.list_tools();
        assert!(
            !restricted_tools
                .iter()
                .any(|t| t["name"].as_str() == Some("page")),
            "page must not appear in tools/list under {mode:?}"
        );

        let (is_err, denied_msg) = mcp.call_tool("page", &json!({}));
        assert!(is_err, "page call must fail under {mode:?}");
        assert!(denied_msg.contains("agent_access_disabled"), "{denied_msg}");
        assert!(!denied_msg.contains("Use parameterized SQL queries"));

        let cli_ok = env.run_cli(&env.repo_a, &["page"]);
        assert!(cli_ok.status.success());
        let cli_ok_text = String::from_utf8_lossy(&cli_ok.stdout);
        assert!(cli_ok_text.contains("Use parameterized SQL queries"));
    }

    // 5. `require_terminal = true` blocks piped `silt page` without leaking memory text.
    human
        .access_set(&HumanAccessSetRequest {
            agent_mode: Some(AgentAccessMode::Full),
            require_terminal: Some(true),
        })
        .await
        .unwrap();
    let cli_blocked = env.run_cli(&env.repo_a, &["page"]);
    assert!(!cli_blocked.status.success());
    let blocked_stderr = String::from_utf8_lossy(&cli_blocked.stderr);
    let blocked_stdout = String::from_utf8_lossy(&cli_blocked.stdout);
    assert!(
        blocked_stderr.contains("interactive_terminal_required"),
        "{blocked_stderr}"
    );
    assert!(!blocked_stdout.contains("Use parameterized SQL queries"));

    // Disable require_terminal and test hard delete removes memory immediately from both CLI & MCP.
    human
        .access_set(&HumanAccessSetRequest {
            agent_mode: Some(AgentAccessMode::Full),
            require_terminal: Some(false),
        })
        .await
        .unwrap();

    let target = PurgeTarget::Memory(approved_sql_id);
    let plan = human
        .purge_plan(&HumanPurgePlanRequest {
            target: target.clone(),
        })
        .await
        .unwrap();
    let PurgePlanOutcome::Planned(planned) = plan.outcome else {
        panic!("expected purge plan");
    };
    let purged = human
        .purge(&HumanPurgeRequest {
            target,
            plan_token: planned.plan_token,
        })
        .await
        .unwrap();
    assert!(matches!(purged.outcome, PurgeOutcome::Purged(_)));

    let cli_after = env.run_cli(&env.repo_a, &["page"]);
    assert!(cli_after.status.success());
    let cli_after_text = String::from_utf8_lossy(&cli_after.stdout);
    assert!(!cli_after_text.contains("Use parameterized SQL queries"));
    assert!(cli_after_text.contains("Do not embed dynamic plugins"));

    let (is_err, mcp_after) = mcp.call_tool("page", &json!({}));
    assert!(!is_err, "{mcp_after}");
    assert!(!mcp_after.contains("Use parameterized SQL queries"));
    assert!(mcp_after.contains("Do not embed dynamic plugins"));
}
