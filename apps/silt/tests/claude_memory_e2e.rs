#![cfg(unix)]
#![allow(clippy::too_many_lines)]

//! End-to-end test for importing Claude Code memory files via the real `silt` daemon process (§2.3, §3).

mod common;

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, SystemTime};

use common::{TestEnv, assert_no_bytes_under, silt_bin, wait_daemon_ready, wait_index_ready};
use siltbed_adapters::claude_memory::encode_project_path;
use siltbed_core::api::human::{
    HumanApproveRequest, HumanBootstrapRequest, HumanPurgePlanRequest, HumanPurgeRequest,
    HumanReviewRequest,
};
use siltbed_core::api::memory::ApproveOutcome;
use siltbed_core::api::purge::{PurgeOutcome, PurgePlanOutcome, PurgeTarget};
use siltbed_core::paths::SILTBED_HOME_ENV;
use siltbed_store::{EnsureProjectOutcome, IndexStore, ProjectIdentity, TruthStore};

fn run_silt(env: &TestEnv, args: &[&str]) -> Output {
    Command::new(silt_bin())
        .args(args)
        .env_clear()
        .env("HOME", &env.home)
        .env(SILTBED_HOME_ENV, env.paths.root())
        .output()
        .expect("run silt cli")
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct FileSnapshot {
    bytes: Vec<u8>,
    mtime: i64,
    mtime_nsec: i64,
}

fn snapshot_tree(root: &Path) -> BTreeMap<PathBuf, FileSnapshot> {
    let mut out = BTreeMap::new();
    collect_tree(root, root, &mut out);
    out
}

fn collect_tree(base: &Path, dir: &Path, out: &mut BTreeMap<PathBuf, FileSnapshot>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries {
        let entry = entry.unwrap();
        let path = entry.path();
        let meta = fs::symlink_metadata(&path).unwrap();
        if meta.is_dir() {
            collect_tree(base, &path, out);
        } else if meta.is_file() {
            let rel = path.strip_prefix(base).unwrap().to_path_buf();
            out.insert(
                rel,
                FileSnapshot {
                    bytes: fs::read(&path).unwrap(),
                    mtime: meta.mtime(),
                    mtime_nsec: meta.mtime_nsec(),
                },
            );
        }
    }
}

fn backdate_mtime(path: &Path, secs_ago: u64) {
    let past = SystemTime::now() - Duration::from_secs(secs_ago);
    OpenOptions::new()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(past)
        .unwrap();
}

#[tokio::test]
async fn claude_memory_e2e_import_approve_purge_restart_and_never_mutate_claude_dir() {
    let env = TestEnv::new("sbcm");
    let project_path = env.home.join("work/siltbed-e2e-proj");
    fs::create_dir_all(&project_path).unwrap();
    let project_cwd = project_path.to_str().unwrap().to_string();

    // Seed the project in store.db so Claude memory import matches it without creating new projects.
    let project_id = {
        let mut store = TruthStore::open_or_init(&env.paths).unwrap();
        let EnsureProjectOutcome::Resolved(proj) = store
            .ensure_project(
                &ProjectIdentity {
                    cwd: Some(project_cwd.clone()),
                    ..ProjectIdentity::default()
                },
                1_000,
            )
            .unwrap()
        else {
            panic!("expected resolved project");
        };
        proj.project_id
    };

    // Hand-craft a Claude memory file under the isolated temp HOME with backdated mtime (> 5 min).
    let claude_dir = env.home.join(".claude");
    let mem_dir = claude_dir
        .join("projects")
        .join(encode_project_path(&project_cwd))
        .join("memory");
    fs::create_dir_all(&mem_dir).unwrap();

    let file_canary = "SILTBED_CLAUDE_MEM_FILE_9182";
    let title_canary = "SILTBED_CLAUDE_MEM_TITLE_3049";
    let body_canary = "SILTBED_CLAUDE_MEM_BODY_6617";

    let mem_file = mem_dir.join(format!("{file_canary}.md"));
    fs::write(
        &mem_file,
        format!(
            "---\nname: {file_canary}\ndescription: {title_canary}\nmetadata:\n  node_type: memory\n  type: feedback\n  modified: 2026-01-02T03:04:05.678Z\n---\n\n{body_canary}\n"
        ),
    )
    .unwrap();
    backdate_mtime(&mem_file, 600);

    // Also place MEMORY.md index which must be ignored and untouched.
    let index_file = mem_dir.join("MEMORY.md");
    fs::write(
        &index_file,
        format!("- [{file_canary}]({file_canary}.md)\n"),
    )
    .unwrap();
    backdate_mtime(&index_file, 600);

    let claude_snap_initial = snapshot_tree(&claude_dir);

    // Start real `silt daemon` process with private HOME and SILTBED_HOME.
    let mut daemon = env.spawn_daemon(false, None);
    let human = env.human();
    wait_daemon_ready(&human).await;
    wait_index_ready(&human).await;

    // 1. Scan & check status via RPC and real CLI commands (`silt scan`, `silt status`).
    // Note: the daemon's automatic initial round may already have imported the file before
    // `human.scan()` runs, so `scan.memory_imports.imported` can be 0 or 1; verify the file was
    // seen with zero skips and appears in pending review below.
    let scan = human.scan().await.unwrap();
    assert_eq!(scan.memory_imports.files, 1);
    assert_eq!(scan.memory_imports.project_unknown, 0);
    assert_eq!(scan.memory_imports.too_large, 0);
    assert_eq!(scan.memory_imports.invalid_format, 0);
    assert_eq!(scan.memory_imports.blocked, 0);
    assert_eq!(scan.memory_imports.unreadable, 0);
    assert_eq!(scan.memory_imports.rejected, 0);

    let status_out = run_silt(&env, &["status"]);
    assert!(status_out.status.success());
    let status_text = String::from_utf8_lossy(&status_out.stdout);
    assert!(status_text.contains("imports:  files=1"));
    assert!(
        !status_text.contains(file_canary),
        "status output must never leak filenames: {status_text}"
    );

    let scan_out = run_silt(&env, &["scan"]);
    assert!(scan_out.status.success());
    let scan_text = String::from_utf8_lossy(&scan_out.stdout);
    assert!(scan_text.contains("Memory imports: files=1"));
    assert!(!scan_text.contains(file_canary));

    // 2. Imported memory is pending review and NOT included in bootstrap yet.
    let review = human.review(&HumanReviewRequest::default()).await.unwrap();
    assert_eq!(review.items.len(), 1);
    let item = &review.items[0];
    assert_eq!(item.head_title, title_canary);
    assert_eq!(item.head_body, body_canary);
    assert_eq!(item.project_id.as_ref(), Some(&project_id));

    let boot_before = human
        .bootstrap(&HumanBootstrapRequest {
            project_id: Some(project_id.clone()),
            token_budget: None,
        })
        .await
        .unwrap();
    assert!(!boot_before.text.contains(title_canary));
    assert!(!boot_before.text.contains(body_canary));

    // 3. Approve -> now present in bootstrap.
    let approved = human
        .approve(&HumanApproveRequest {
            memory_id: item.memory_id.clone(),
            version_id: item.head_version_id.clone(),
            content_hash: item.head_content_hash,
            supersede_decision: None,
            reason: Some("approved in e2e".into()),
            expected_state: None,
        })
        .await
        .unwrap();
    assert!(matches!(approved, ApproveOutcome::Approved { .. }));

    let boot_after = human
        .bootstrap(&HumanBootstrapRequest {
            project_id: Some(project_id.clone()),
            token_budget: None,
        })
        .await
        .unwrap();
    assert!(boot_after.text.contains(title_canary));
    assert!(boot_after.text.contains(body_canary));

    // Confirm `.claude/` files are byte-for-byte and mtime untouched before our test edit.
    assert_eq!(snapshot_tree(&claude_dir), claude_snap_initial);

    // 4. Hard-delete the imported memory (including purge cleanup).
    let plan_resp = human
        .purge_plan(&HumanPurgePlanRequest {
            target: PurgeTarget::Memory(item.memory_id.clone()),
        })
        .await
        .unwrap();
    let PurgePlanOutcome::Planned(plan) = plan_resp.outcome else {
        panic!("expected purge plan");
    };
    let purge_resp = human
        .purge(&HumanPurgeRequest {
            target: PurgeTarget::Memory(item.memory_id.clone()),
            plan_token: plan.plan_token,
        })
        .await
        .unwrap();
    assert!(matches!(purge_resp.outcome, PurgeOutcome::Purged(_)));
    assert!(purge_resp.cleanup.as_ref().is_some_and(|c| c.complete));

    // Stop daemon, edit the Claude memory file with new content (backdated > 5 min), rebuild
    // index offline, and restart a fresh daemon.
    let _ = human.shutdown().await;
    daemon.wait_exit(Duration::from_secs(10));

    let body_v2_canary = "SILTBED_CLAUDE_MEM_V2_REWRITE_5501";
    fs::write(
        &mem_file,
        format!(
            "---\nname: {file_canary}\ndescription: {title_canary}\nmetadata:\n  type: feedback\n---\n\n{body_v2_canary}\n"
        ),
    )
    .unwrap();
    backdate_mtime(&mem_file, 600);
    let claude_snap_after_edit = snapshot_tree(&claude_dir);

    // Rebuild index from truth store to prove index rebuild never resurrects it.
    {
        let truth = TruthStore::open_read_only(&env.paths.store_db()).unwrap();
        let identity = truth.identity().unwrap();
        let (mut idx, _) = IndexStore::open(&env.paths, &identity).unwrap();
        idx.rebuild(&truth).unwrap();
    }

    let mut daemon2 = env.spawn_daemon(false, None);
    wait_daemon_ready(&human).await;
    wait_index_ready(&human).await;

    let scan2 = human.scan().await.unwrap();
    assert_eq!(scan2.memory_imports.files, 1);
    assert_eq!(scan2.memory_imports.imported, 0);
    assert_eq!(scan2.memory_imports.blocked, 1);

    let review2 = human.review(&HumanReviewRequest::default()).await.unwrap();
    assert_eq!(review2.items, Vec::new());
    let boot_purged = human
        .bootstrap(&HumanBootstrapRequest {
            project_id: Some(project_id.clone()),
            token_budget: None,
        })
        .await
        .unwrap();
    assert!(!boot_purged.text.contains(title_canary));
    assert!(!boot_purged.text.contains(body_canary));
    assert!(!boot_purged.text.contains(body_v2_canary));

    let _ = human.shutdown().await;
    daemon2.wait_exit(Duration::from_secs(10));

    // 5. Byte-search every file under `<root>`: neither filename nor title nor body may appear!
    assert_no_bytes_under(
        env.paths.root(),
        &[file_canary, title_canary, body_canary, body_v2_canary],
    );

    // 6. `.claude/` directory remained byte-for-byte and mtime identical throughout daemon2's run.
    assert_eq!(snapshot_tree(&claude_dir), claude_snap_after_edit);
}
