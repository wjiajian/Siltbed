//! Gate 2: Hard delete completeness across all 4 targets with SIGKILL before commit and during
//! cleanup (§3.16).

use std::fs;
use std::os::unix::io::AsRawFd;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use siltbed_core::api::human::{
    HumanApproveRequest, HumanBackupRequest, HumanBootstrapRequest, HumanOpenRequest,
    HumanPurgePlanRequest, HumanPurgeRequest, HumanReviewRequest,
};
use siltbed_core::api::memory::{ApproveOutcome, RememberOutcome};
use siltbed_core::api::purge::{PurgeOutcome, PurgePlan, PurgePlanOutcome, PurgeTarget};
use siltbed_core::api::read::OpenEventsOutcome;
use siltbed_core::api::rpc::{BootstrapProjectSelector, OpenOutcome, OpenTarget};
use siltbed_core::api::search::{RecallHitItem, RecallOutcome, RecallRequest};
use siltbed_core::ids::{EventId, MemoryId, SessionId};
use siltbed_core::recall::{RecallLayer, RecallProjectFilter};
use siltbed_human_api::HumanClient;

use crate::common::{
    DEFAULT_WAIT_TIMEOUT, DaemonProcess, TestEnv, agy_log_path, agy_user_line, append_lines,
    assert_bytes_present_under, assert_no_bytes_under, claude_session_path, claude_user_line_at,
    codex_archived_zst_path, codex_session_meta_line, codex_session_path, codex_user_line,
    init_fake_git_repo, json_escaped_variants, offset_utc_rfc3339, sample_remember_req,
    wait_daemon_ready, wait_index_caught_up, wait_index_ready, wait_settled, write_zst_file,
};

const CLAUDE_SESS: &str = "33333333-3333-4333-8333-333333333333";
const CLAUDE_PROJ_SESS: &str = "44444444-4444-4444-8444-444444444444";
const CODEX_SESS_PURGE: &str = "019488a0-2001-7000-8000-000000000001";
const CODEX_EXTRA_SESS_1: &str = "019488a0-2002-7000-8000-000000000002";
const CODEX_EXTRA_SESS_2: &str = "019488a0-2003-7000-8000-000000000003";
const CODEX_EXTRA_SESS_3: &str = "019488a0-2004-7000-8000-000000000004";
const AGY_PROJ_CONV: &str = "agy-gate2-proj";

// SQLite WAL write lock byte offset inside `store.db-shm` (`WAL_WRITE_LOCK`).
const SQLITE_WAL_WRITE_LOCK_OFFSET: libc::off_t = 120;
const MIN_PHASE_KILLS: usize = 2;
const MAX_INTERRUPT_ATTEMPTS: usize = 16;

// Each canary uses a single unsplit ASCII identifier (so tokenization never overlaps filler words),
// plus Chinese (for UTF-8 + bigram + \uXXXX checks) and quotes/slashes (for forward & escaped JSON).
const CANARY_MEM_ASCII: &str = "PURGEMEMCANARY8801";
const CANARY_MEM_RAW: &str = "PURGEMEMCANARY8801 \"绝密记忆\\甲/项\"";
const CANARY_EV_ASCII: &str = "PURGEEVTCANARY8802";
const CANARY_EV_RAW: &str = "Always enforce PURGEEVTCANARY8802 \"绝密事件\\乙/项\" rule.";
const CANARY_SESS_ASCII: &str = "PURGESESCANARY8803";
const CANARY_SESS_RAW: &str = "PURGESESCANARY8803 \"绝密会话\\丙/项\"";
const CANARY_PROJ_ASCII: &str = "PURGEPRJCANARY8804";
const CANARY_PROJ_RAW: &str = "PURGEPRJCANARY8804 \"绝密项目\\丁/项\"";

const CANARY_EX1_ASCII: &str = "PURGEEX1CANARY8811";
const CANARY_EX1_RAW: &str = "PURGEEX1CANARY8811 \"绝密备甲\\戊/项\"";
const CANARY_EX2_ASCII: &str = "PURGEEX2CANARY8812";
const CANARY_EX2_RAW: &str = "PURGEEX2CANARY8812 \"绝密备乙\\己/项\"";
const CANARY_EX3_ASCII: &str = "PURGEEX3CANARY8813";
const CANARY_EX3_RAW: &str = "PURGEEX3CANARY8813 \"绝密备丙\\庚/项\"";

const CANARY_KEPT: &str = "SURVIVINGKEEPCANARY9999";

#[derive(Clone)]
struct TargetCanarySpec {
    label: &'static str,
    target: PurgeTarget,
    ascii: &'static str,
    needles: Vec<String>,
    /// Optional memory ID to verify intact via `open` after a pre-commit interrupt.
    check_memory_id: Option<MemoryId>,
    /// Whether this target carries enough rows for reliable WAL write-lock interception.
    large_tx: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum InterruptMode {
    PreCommit,
    Cleanup,
}

#[derive(Default)]
struct KillCounters {
    pre_commit: usize,
    cleanup: usize,
    attempts: usize,
}

impl KillCounters {
    const fn satisfied(&self) -> bool {
        self.pre_commit >= MIN_PHASE_KILLS && self.cleanup >= MIN_PHASE_KILLS
    }
}

fn build_needles(raw: &str, ascii: &str, zh_full: &str, zh_bigram: &str) -> Vec<String> {
    let mut needles = Vec::new();
    for item in [raw, ascii, zh_full, zh_bigram] {
        needles.extend(json_escaped_variants(item));
    }
    needles.sort();
    needles.dedup();
    needles
}

/// Probe SQLite's WAL write lock (byte 120 of `store.db-shm`) without taking any lock or opening
/// the database. Returns the PID holding the write lock, if any.
#[allow(unsafe_code)]
fn wal_write_lock_holder(shm_fd: std::os::unix::io::RawFd) -> Option<u32> {
    let mut fl: libc::flock = unsafe { std::mem::zeroed() };
    fl.l_type = libc::F_WRLCK as _;
    fl.l_whence = libc::SEEK_SET.try_into().expect("SEEK_SET fits l_whence");
    fl.l_start = SQLITE_WAL_WRITE_LOCK_OFFSET;
    fl.l_len = 1;
    // SAFETY: `shm_fd` is an open file descriptor and `fl` is a valid stack `libc::flock`.
    let rc = unsafe { libc::fcntl(shm_fd, libc::F_GETLK, &raw mut fl) };
    if rc != 0 || i32::from(fl.l_type) == i32::from(libc::F_UNLCK) {
        return None;
    }
    u32::try_from(fl.l_pid).ok()
}

async fn recall_event_by_query(human: &HumanClient, query: &str) -> Vec<(EventId, SessionId)> {
    let RecallOutcome::Ok(res) = human
        .recall(&RecallRequest {
            queries: vec![query.to_string()],
            layer: RecallLayer::Transcripts,
            projects: RecallProjectFilter::All,
            include_human_only_states: true,
            ..RecallRequest::default()
        })
        .await
        .expect("recall event")
    else {
        panic!("expected RecallOutcome::Ok");
    };
    res.hits
        .into_iter()
        .filter_map(|h| match h.item {
            RecallHitItem::Event(ev) => Some((ev.event_id, ev.sessions[0].session_id.clone())),
            RecallHitItem::Memory(_) => None,
        })
        .collect()
}

fn is_target_still_present(target: &PurgeTarget, outcome: &PurgePlanOutcome) -> bool {
    match outcome {
        PurgePlanOutcome::NotFound => false,
        PurgePlanOutcome::Planned(plan) => match target {
            // A purged project retains a scrubbed shell row (0 sessions/events/memories, empty name).
            PurgeTarget::Project(_) => {
                plan.sessions_to_delete > 0
                    || plan.events_to_delete > 0
                    || plan.memories_to_delete > 0
            }
            PurgeTarget::Memory(_) | PurgeTarget::Event(_) | PurgeTarget::Session(_) => true,
        },
    }
}

fn verify_target_intact_plan(
    spec: &TargetCanarySpec,
    plan_before: &PurgePlan,
    plan_after: &PurgePlan,
) {
    assert_eq!(
        plan_after.plan_token, plan_before.plan_token,
        "pre-commit kill must leave {} purge plan unchanged",
        spec.label
    );
    assert_eq!(
        plan_after.sessions_to_delete, plan_before.sessions_to_delete,
        "pre-commit kill altered session count on {}",
        spec.label
    );
    assert_eq!(
        plan_after.events_to_delete, plan_before.events_to_delete,
        "pre-commit kill altered event count on {}",
        spec.label
    );
    assert_eq!(
        plan_after.memories_to_delete, plan_before.memories_to_delete,
        "pre-commit kill altered memory count on {}",
        spec.label
    );
}

async fn verify_target_intact(
    human: &HumanClient,
    spec: &TargetCanarySpec,
    plan_before: &PurgePlan,
    plan_after: &PurgePlan,
) {
    verify_target_intact_plan(spec, plan_before, plan_after);

    if let Some(mid) = &spec.check_memory_id {
        let OpenOutcome::Memory(detail) = human
            .open(&HumanOpenRequest {
                target: OpenTarget::Memory {
                    memory_id: mid.clone(),
                    version_id: None,
                },
                include_human_only_states: true,
            })
            .await
            .expect("open memory after pre-commit kill")
        else {
            panic!(
                "expected memory {} to remain intact after pre-commit kill on {}",
                mid, spec.label
            );
        };
        assert!(
            detail.version.title.contains(spec.ascii) || detail.version.body.contains(spec.ascii),
            "memory content damaged after pre-commit kill on {}",
            spec.label
        );
    }

    match &spec.target {
        PurgeTarget::Memory(_) => {}
        PurgeTarget::Event(eid) => {
            let OpenOutcome::Events(OpenEventsOutcome::Found(window)) = human
                .open(&HumanOpenRequest {
                    target: OpenTarget::Events {
                        event_id: eid.clone(),
                        session_id: None,
                        before: 0,
                        after: 0,
                        text_from: 0,
                    },
                    include_human_only_states: true,
                })
                .await
                .expect("open event after pre-commit kill")
            else {
                panic!("event {eid} missing after pre-commit kill");
            };
            assert!(
                window.event.text.contains(spec.ascii),
                "event text damaged after pre-commit kill"
            );
        }
        PurgeTarget::Session(_) | PurgeTarget::Project(_) => {
            let hits = recall_event_by_query(human, spec.ascii).await;
            assert_eq!(
                hits.len(),
                1,
                "canary event for {} must remain searchable after pre-commit kill",
                spec.label
            );
        }
    }
}

async fn assert_all_canaries_absent_via_api(human: &HumanClient, queries: &[&str]) {
    let RecallOutcome::Ok(res) = human
        .recall(&RecallRequest {
            queries: queries.iter().map(|q| (*q).to_string()).collect(),
            layer: RecallLayer::All,
            projects: RecallProjectFilter::All,
            include_human_only_states: true,
            ..RecallRequest::default()
        })
        .await
        .expect("recall after purge")
    else {
        panic!("expected RecallOutcome::Ok");
    };
    assert_eq!(
        res.hits,
        Vec::new(),
        "purged canaries must not appear in recall"
    );

    let review = human
        .review(&HumanReviewRequest::default())
        .await
        .expect("review after purge");
    for item in &review.items {
        for q in queries {
            assert!(!item.head_title.contains(q));
            assert!(!item.head_body.contains(q));
        }
    }

    let status = human.status().await.expect("status");
    for proj in &status.projects {
        let boot = human
            .bootstrap(&HumanBootstrapRequest {
                project_id: Some(proj.project_id.clone()),
                token_budget: None,
            })
            .await
            .expect("bootstrap");
        for q in queries {
            assert!(
                !boot.text.contains(q),
                "purged canary {q} appeared in bootstrap for project {}",
                proj.project_id
            );
        }
    }
}

fn list_backup_names(backups_dir: &Path) -> Vec<String> {
    let Ok(entries) = fs::read_dir(backups_dir) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .collect();
    names.sort();
    names
}

fn assert_deleted_needles_absent(root: &Path, deleted_needles: &[String]) {
    let refs: Vec<&str> = deleted_needles.iter().map(String::as_str).collect();
    assert_no_bytes_under(root, &refs);
}

fn delete_index_files(root: &Path) {
    for name in ["index.db", "index.db-wal", "index.db-shm"] {
        let p = root.join(name);
        if p.exists() {
            fs::remove_file(p).unwrap();
        }
    }
}

/// Attempt one SIGKILL interruption on `spec` in the requested phase (`PreCommit` via `F_GETLK`
/// on `store.db-shm` byte 120, or `Cleanup` via `purge_cleanup_pending`), restart the daemon,
/// verify the actual landing point with `purge_plan`, and update `counters`.
///
/// Returns `true` if `spec` is now completely purged (`NotFound` + settled), or `false` if it is
/// still present (`Planned`) and intact.
#[allow(unsafe_code)]
async fn attempt_interrupt_once(
    env: &TestEnv,
    daemon: &mut DaemonProcess,
    spec: &TargetCanarySpec,
    mode: InterruptMode,
    counters: &mut KillCounters,
) -> bool {
    let human = env.human();

    // Ensure cleanup, ingestion, and indexing are completely idle before sending `purge` so
    // `F_GETLK` observes only the purge write transaction (not background writes).
    let _ = wait_settled(&human).await;

    if mode == InterruptMode::Cleanup && list_backup_names(&env.paths.backups_dir()).is_empty() {
        let bk = human.backup(&HumanBackupRequest::default()).await.unwrap();
        assert!(matches!(
            bk.outcome,
            siltbed_core::api::backup::BackupOutcome::Created(_)
        ));
        let _ = wait_settled(&human).await;
    }

    let plan_resp = human
        .purge_plan(&HumanPurgePlanRequest {
            target: spec.target.clone(),
        })
        .await
        .expect("purge_plan before interrupt");
    if !is_target_still_present(&spec.target, &plan_resp.outcome) {
        let _ = wait_settled(&human).await;
        return true;
    }
    let PurgePlanOutcome::Planned(plan_before) = plan_resp.outcome else {
        unreachable!("is_target_still_present returned true only for Planned");
    };

    counters.attempts += 1;
    let backups_before = list_backup_names(&env.paths.backups_dir());

    let req = HumanPurgeRequest {
        target: spec.target.clone(),
        plan_token: plan_before.plan_token.clone(),
    };

    let (rpc_failed, saw_cleanup_running) = match mode {
        InterruptMode::PreCommit => {
            let shm_path = env.paths.store_db().with_file_name("store.db-shm");
            let shm_file = fs::File::open(&shm_path).expect("open store.db-shm read-only");
            let daemon_pid = daemon.pid();

            // Wait briefly if any transient write lock is currently held before we issue `purge`.
            let idle_deadline = Instant::now() + Duration::from_secs(2);
            while wal_write_lock_holder(shm_file.as_raw_fd()) == Some(daemon_pid) {
                assert!(
                    Instant::now() < idle_deadline,
                    "store.db-shm write lock never became idle before purge"
                );
                tokio::time::sleep(Duration::from_millis(1)).await;
            }

            let ready = Arc::new(AtomicBool::new(false));
            let stop = Arc::new(AtomicBool::new(false));
            let killed = Arc::new(AtomicBool::new(false));
            let ready_bg = Arc::clone(&ready);
            let stop_bg = Arc::clone(&stop);
            let killed_bg = Arc::clone(&killed);
            let poller = std::thread::spawn(move || {
                let fd = shm_file.as_raw_fd();
                let raw_pid = i32::try_from(daemon_pid).expect("pid fits i32");
                ready_bg.store(true, Ordering::Release);
                while !stop_bg.load(Ordering::Acquire) {
                    if wal_write_lock_holder(fd) == Some(daemon_pid) {
                        // SAFETY: sending SIGKILL to the test-owned daemon child PID.
                        let _ = unsafe { libc::kill(raw_pid, libc::SIGKILL) };
                        killed_bg.store(true, Ordering::Release);
                        break;
                    }
                    std::hint::spin_loop();
                }
            });
            while !ready.load(Ordering::Acquire) {
                std::hint::spin_loop();
            }

            let purge_res = human.purge(&req).await;
            stop.store(true, Ordering::Release);
            poller.join().expect("WAL lock poller thread");

            if killed.load(Ordering::Acquire) {
                let _ = daemon.wait_exit(Duration::from_secs(5));
            } else {
                // Transaction finished before the poller observed the write lock; kill anyway to
                // keep restart flow uniform, then classify strictly by `purge_plan` after restart.
                daemon.send_signal(libc::SIGKILL);
                let _ = daemon.wait_exit(Duration::from_secs(5));
            }

            match purge_res {
                Err(_) => (true, false),
                Ok(resp) => {
                    assert!(matches!(resp.outcome, PurgeOutcome::Purged(_)));
                    (false, false)
                }
            }
        }
        InterruptMode::Cleanup => {
            let purge_client = env.human();
            let purge_task = tokio::spawn(async move { purge_client.purge(&req).await });

            let mut cleanup_running = false;
            let deadline = Instant::now() + DEFAULT_WAIT_TIMEOUT;
            while !purge_task.is_finished() && !cleanup_running {
                assert!(Instant::now() < deadline, "the purge neither ran nor ended");
                cleanup_running = human
                    .status()
                    .await
                    .is_ok_and(|status| status.store.purge_cleanup_pending);
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            daemon.send_signal(libc::SIGKILL);
            let _ = daemon.wait_exit(Duration::from_secs(5));

            match purge_task.await.unwrap() {
                Err(_) => (true, cleanup_running),
                Ok(resp) => {
                    assert!(matches!(resp.outcome, PurgeOutcome::Purged(_)));
                    (false, false)
                }
            }
        }
    };

    let backups_right_after_kill = list_backup_names(&env.paths.backups_dir());
    let old_backups_still_present = !backups_before.is_empty()
        && backups_before
            .iter()
            .any(|b| backups_right_after_kill.contains(b));

    *daemon = env.spawn_daemon(true, Some("info"));
    wait_daemon_ready(&human).await;
    let restart_cleanup_pending = human
        .status()
        .await
        .is_ok_and(|st| st.store.purge_cleanup_pending);

    let after_plan = human
        .purge_plan(&HumanPurgePlanRequest {
            target: spec.target.clone(),
        })
        .await
        .expect("purge_plan after restart");

    if is_target_still_present(&spec.target, &after_plan.outcome) {
        let PurgePlanOutcome::Planned(plan_after) = after_plan.outcome else {
            unreachable!("is_target_still_present returned true only for Planned");
        };
        // Target still exists -> pre-commit interrupt. Wait for index before reading via API,
        // then verify nothing was half-deleted.
        wait_index_ready(&human).await;
        let _ = wait_settled(&human).await;
        verify_target_intact(&human, spec, &plan_before, &plan_after).await;
        if rpc_failed {
            counters.pre_commit += 1;
        }
        false
    } else {
        if saw_cleanup_running || restart_cleanup_pending || old_backups_still_present {
            counters.cleanup += 1;
        }
        wait_index_ready(&human).await;
        let _ = wait_settled(&human).await;
        true
    }
}

/// Drive a single target to complete deletion while gathering needed pre-commit and cleanup kills
/// within `MAX_INTERRUPT_ATTEMPTS`, then immediately byte-scan `<root>` while the daemon is still
/// running.
async fn purge_target_and_scan_live(
    env: &TestEnv,
    daemon: &mut DaemonProcess,
    spec: &TargetCanarySpec,
    counters: &mut KillCounters,
    deleted_needles: &mut Vec<String>,
    remaining_ascii: &[&str],
) {
    let human = env.human();

    // First try to capture pre-commit kills on large targets (a successful pre-commit kill leaves
    // the target intact so we can then capture a cleanup kill on the same target).
    let mut gone = false;
    while !gone
        && spec.large_tx
        && counters.pre_commit < MIN_PHASE_KILLS
        && counters.attempts < MAX_INTERRUPT_ATTEMPTS
    {
        let prev = counters.pre_commit;
        gone = attempt_interrupt_once(env, daemon, spec, InterruptMode::PreCommit, counters).await;
        if counters.pre_commit > prev {
            // One pre-commit kill on this target is enough; move on so we also test cleanup.
            break;
        }
    }

    // Next try to capture a cleanup kill if we still need more.
    if !gone && counters.cleanup < MIN_PHASE_KILLS && counters.attempts < MAX_INTERRUPT_ATTEMPTS {
        gone = attempt_interrupt_once(env, daemon, spec, InterruptMode::Cleanup, counters).await;
    }

    // If still present, complete the purge cleanly.
    if !gone {
        let plan_resp = human
            .purge_plan(&HumanPurgePlanRequest {
                target: spec.target.clone(),
            })
            .await
            .expect("final purge_plan");
        if is_target_still_present(&spec.target, &plan_resp.outcome)
            && let PurgePlanOutcome::Planned(plan) = plan_resp.outcome
        {
            let resp = human
                .purge(&HumanPurgeRequest {
                    target: spec.target.clone(),
                    plan_token: plan.plan_token,
                })
                .await
                .expect("final purge");
            assert!(matches!(resp.outcome, PurgeOutcome::Purged(_)));
            assert!(resp.cleanup.as_ref().is_some_and(|c| c.complete));
        }
        let _ = wait_settled(&human).await;
    }

    // Immediately byte-scan `<root>` while the daemon is STILL RUNNING (before any restart,
    // index deletion, or shutdown that could mask stale index.db or WAL residue).
    deleted_needles.extend(spec.needles.iter().cloned());
    deleted_needles.sort();
    deleted_needles.dedup();
    assert_deleted_needles_absent(env.paths.root(), deleted_needles);

    if !remaining_ascii.is_empty() {
        assert_bytes_present_under(env.paths.root(), remaining_ascii);
    }
}

fn write_filler_codex_session(
    home: &Path,
    ts_slug: &str,
    uuid: &str,
    cwd: &str,
    canary_raw: &str,
    filler_pad: &str,
    events: i64,
) -> std::path::PathBuf {
    let path = codex_session_path(home, "2026/12/24", ts_slug, uuid);
    let mut buf = codex_session_meta_line(
        uuid,
        cwd,
        "Codex Desktop",
        "user",
        &offset_utc_rfc3339(-600),
    );
    buf.push_str(&codex_user_line(
        1,
        &format!("cx-{uuid}-1"),
        &offset_utc_rfc3339(-590),
        canary_raw,
    ));
    for i in 2..=events {
        buf.push_str(&codex_user_line(
            i,
            &format!("cx-{uuid}-{i:04}"),
            &offset_utc_rfc3339(-590 + i),
            &format!("Codex session filler #{i:04}: {filler_pad}"),
        ));
    }
    append_lines(&path, &buf);
    path
}

#[tokio::test]
async fn gate2_hard_delete_all_targets_with_sigkill_leaves_zero_residue() {
    let env = TestEnv::new("sbg2");

    let repo_keep = env.dir_path().join("repo-keep");
    let repo_purge = env.dir_path().join("repo-purge-proj");
    init_fake_git_repo(&repo_keep, "https://github.com/example/keep.git", "main");
    init_fake_git_repo(&repo_purge, "https://github.com/example/purge.git", "main");
    let keep_cwd = repo_keep.to_str().unwrap().to_string();
    let purge_proj_cwd = repo_purge.to_str().unwrap().to_string();

    // 1. Write vendor logs with enough filler events so purge transactions and VACUUM INTO
    // backups take real time.
    let claude_path = claude_session_path(&env.home, "-repo-keep", CLAUDE_SESS);
    let mut claude_buf = claude_user_line_at(
        &keep_cwd,
        CLAUDE_SESS,
        "ev-keep-1",
        &offset_utc_rfc3339(-500),
        true,
        &format!("Keep this surviving prompt {CANARY_KEPT} intact."),
    );
    claude_buf.push_str(&claude_user_line_at(
        &keep_cwd,
        CLAUDE_SESS,
        "ev-purge-1",
        &offset_utc_rfc3339(-120),
        true,
        CANARY_EV_RAW,
    ));
    let filler_pad = "gate2_filler_padding_text_for_realistic_db_size_".repeat(16);
    for i in 0..160 {
        claude_buf.push_str(&claude_user_line_at(
            &keep_cwd,
            CLAUDE_SESS,
            &format!("ev-fill-{i:04}"),
            &offset_utc_rfc3339(-490 + i),
            true,
            &format!("Filler turn #{i:04}: {filler_pad}"),
        ));
    }
    append_lines(&claude_path, &claude_buf);

    // Primary Codex session target + 3 pre-built extra session targets in case extra attempts
    // are needed to hit both phase minimums.
    let codex_sess_path = write_filler_codex_session(
        &env.home,
        "2026-12-24T09-10-00",
        CODEX_SESS_PURGE,
        &keep_cwd,
        CANARY_SESS_RAW,
        &filler_pad,
        240,
    );
    let _ = write_filler_codex_session(
        &env.home,
        "2026-12-24T09-11-00",
        CODEX_EXTRA_SESS_1,
        &keep_cwd,
        CANARY_EX1_RAW,
        &filler_pad,
        240,
    );
    let _ = write_filler_codex_session(
        &env.home,
        "2026-12-24T09-12-00",
        CODEX_EXTRA_SESS_2,
        &keep_cwd,
        CANARY_EX2_RAW,
        &filler_pad,
        240,
    );
    let _ = write_filler_codex_session(
        &env.home,
        "2026-12-24T09-13-00",
        CODEX_EXTRA_SESS_3,
        &keep_cwd,
        CANARY_EX3_RAW,
        &filler_pad,
        240,
    );

    // Project to be purged as a whole project (Claude session + Antigravity log + project memory).
    let claude_proj_path = claude_session_path(&env.home, "-repo-purge-proj", CLAUDE_PROJ_SESS);
    let mut proj_buf = claude_user_line_at(
        &purge_proj_cwd,
        CLAUDE_PROJ_SESS,
        "prj-ev-1",
        &offset_utc_rfc3339(-400),
        true,
        CANARY_PROJ_RAW,
    );
    for i in 0..240 {
        proj_buf.push_str(&claude_user_line_at(
            &purge_proj_cwd,
            CLAUDE_PROJ_SESS,
            &format!("prj-fill-{i:04}"),
            &offset_utc_rfc3339(-390 + i),
            true,
            &format!("Purge project filler #{i:04}: {filler_pad}"),
        ));
    }
    append_lines(&claude_proj_path, &proj_buf);

    let agy_proj_path = agy_log_path(&env.home, AGY_PROJ_CONV);
    append_lines(
        &agy_proj_path,
        &agy_user_line(1, &offset_utc_rfc3339(-350), true, "Project helper log."),
    );

    // Start detached daemon with info logging so `<root>/run/memoryd.log` is also populated & scanned.
    let mut daemon = env.spawn_daemon(true, Some("info"));
    let agent = env.agent();
    let human = env.human();
    wait_daemon_ready(&human).await;
    wait_index_ready(&human).await;
    let scan = human.scan().await.unwrap();
    assert_eq!(scan.source_errors, Vec::new());

    // 2. Create target memories:
    // (a) Direct-target memory (approved so it also enters bootstrap & backups).
    let RememberOutcome::Written {
        state: mem_target, ..
    } = agent
        .remember(&sample_remember_req(
            &keep_cwd,
            CANARY_MEM_RAW,
            &format!("Detailed body containing {CANARY_MEM_RAW}"),
            Some("gate2/direct-mem"),
        ))
        .await
        .unwrap()
    else {
        panic!("expected Written for mem_target");
    };
    let rev = human
        .review(&HumanReviewRequest {
            memory_id: Some(mem_target.memory_id.clone()),
            ..HumanReviewRequest::default()
        })
        .await
        .unwrap();
    assert!(matches!(
        human
            .approve(&HumanApproveRequest {
                memory_id: mem_target.memory_id.clone(),
                version_id: mem_target.version_id.clone(),
                content_hash: rev.items[0].head_content_hash,
                supersede_decision: None,
                reason: Some("approve before purge".to_string()),
                expected_state: None,
            })
            .await
            .unwrap(),
        ApproveOutcome::Approved { .. }
    ));

    // (b) Verbatim memory quoting the event canary (must be deleted along with the event).
    let mut ev_mem_req = sample_remember_req(
        &keep_cwd,
        "Verbatim rule tied to event",
        CANARY_EV_RAW,
        Some("gate2/ev-quoted"),
    );
    ev_mem_req.context.native_session_id = Some(CLAUDE_SESS.to_string());
    ev_mem_req.quote = Some(CANARY_EV_RAW.to_string());
    let RememberOutcome::Written {
        state: ev_quoted_mem,
        ..
    } = agent.remember(&ev_mem_req).await.unwrap()
    else {
        panic!("expected Written for ev_quoted_mem");
    };

    // (c) Project-scoped memory inside the project to be purged.
    let RememberOutcome::Written {
        state: proj_mem, ..
    } = agent
        .remember(&sample_remember_req(
            &purge_proj_cwd,
            CANARY_PROJ_RAW,
            &format!("Project body {CANARY_PROJ_RAW}"),
            Some("gate2/proj-mem"),
        ))
        .await
        .unwrap()
    else {
        panic!("expected Written for proj_mem");
    };

    // (d) Create a pre-purge backup so old backups on disk definitely hold all canaries.
    let _ = wait_settled(&human).await;
    let bk = human.backup(&HumanBackupRequest::default()).await.unwrap();
    assert!(matches!(
        bk.outcome,
        siltbed_core::api::backup::BackupOutcome::Created(_)
    ));

    // Verify every canary actually exists on disk under `<root>` BEFORE purging (prevent empty test).
    assert_bytes_present_under(
        env.paths.root(),
        &[
            CANARY_MEM_ASCII,
            CANARY_EV_ASCII,
            CANARY_SESS_ASCII,
            CANARY_PROJ_ASCII,
            CANARY_EX1_ASCII,
            CANARY_EX2_ASCII,
            CANARY_EX3_ASCII,
            "绝密记忆",
            "绝密事件",
            "绝密会话",
            "绝密项目",
        ],
    );

    // Resolve target IDs via public APIs.
    let ev_hits = recall_event_by_query(&human, CANARY_EV_ASCII).await;
    assert_eq!(ev_hits.len(), 1);
    let event_to_purge = ev_hits[0].0.clone();

    let sess_hits = recall_event_by_query(&human, CANARY_SESS_ASCII).await;
    assert_eq!(sess_hits.len(), 1);
    let session_to_purge = sess_hits[0].1.clone();

    let ex1_sess = recall_event_by_query(&human, CANARY_EX1_ASCII).await[0]
        .1
        .clone();
    let ex2_sess = recall_event_by_query(&human, CANARY_EX2_ASCII).await[0]
        .1
        .clone();
    let ex3_sess = recall_event_by_query(&human, CANARY_EX3_ASCII).await[0]
        .1
        .clone();

    let proj_boot = agent
        .bootstrap(&siltbed_core::api::agent::AgentBootstrapRequest {
            context: crate::common::sample_context(&purge_proj_cwd),
            project: BootstrapProjectSelector::Current,
            token_budget: None,
        })
        .await
        .unwrap();
    let project_to_purge = proj_boot.project_id.expect("project_to_purge resolved");

    let primary_specs = [
        TargetCanarySpec {
            label: "session",
            target: PurgeTarget::Session(session_to_purge),
            ascii: CANARY_SESS_ASCII,
            needles: build_needles(CANARY_SESS_RAW, CANARY_SESS_ASCII, "绝密会话", "密会"),
            check_memory_id: None,
            large_tx: true,
        },
        TargetCanarySpec {
            label: "project",
            target: PurgeTarget::Project(project_to_purge),
            ascii: CANARY_PROJ_ASCII,
            needles: build_needles(CANARY_PROJ_RAW, CANARY_PROJ_ASCII, "绝密项目", "密项"),
            check_memory_id: Some(proj_mem.memory_id.clone()),
            large_tx: true,
        },
        TargetCanarySpec {
            label: "memory",
            target: PurgeTarget::Memory(mem_target.memory_id.clone()),
            ascii: CANARY_MEM_ASCII,
            needles: build_needles(CANARY_MEM_RAW, CANARY_MEM_ASCII, "绝密记忆", "密记"),
            check_memory_id: Some(mem_target.memory_id.clone()),
            large_tx: false,
        },
        TargetCanarySpec {
            label: "event",
            target: PurgeTarget::Event(event_to_purge),
            ascii: CANARY_EV_ASCII,
            needles: build_needles(CANARY_EV_RAW, CANARY_EV_ASCII, "绝密事件", "密事"),
            check_memory_id: Some(ev_quoted_mem.memory_id.clone()),
            large_tx: false,
        },
    ];

    let extra_specs = [
        TargetCanarySpec {
            label: "extra-session-1",
            target: PurgeTarget::Session(ex1_sess),
            ascii: CANARY_EX1_ASCII,
            needles: build_needles(CANARY_EX1_RAW, CANARY_EX1_ASCII, "绝密备甲", "备甲"),
            check_memory_id: None,
            large_tx: true,
        },
        TargetCanarySpec {
            label: "extra-session-2",
            target: PurgeTarget::Session(ex2_sess),
            ascii: CANARY_EX2_ASCII,
            needles: build_needles(CANARY_EX2_RAW, CANARY_EX2_ASCII, "绝密备乙", "备乙"),
            check_memory_id: None,
            large_tx: true,
        },
        TargetCanarySpec {
            label: "extra-session-3",
            target: PurgeTarget::Session(ex3_sess),
            ascii: CANARY_EX3_ASCII,
            needles: build_needles(CANARY_EX3_RAW, CANARY_EX3_ASCII, "绝密备丙", "备丙"),
            check_memory_id: None,
            large_tx: true,
        },
    ];

    // 3. Purge all 4 primary targets, scanning `<root>` live right after each target finishes.
    let mut counters = KillCounters::default();
    let mut deleted_needles = Vec::new();
    let mut deleted_ascii: Vec<&str> = Vec::new();

    for (idx, spec) in primary_specs.iter().enumerate() {
        let remaining_ascii: Vec<&str> = primary_specs[idx + 1..].iter().map(|s| s.ascii).collect();
        purge_target_and_scan_live(
            &env,
            &mut daemon,
            spec,
            &mut counters,
            &mut deleted_needles,
            &remaining_ascii,
        )
        .await;
        deleted_ascii.push(spec.ascii);
    }

    // If either phase fell short because a target committed before we landed both kinds of kills,
    // use pre-built extra session targets within the total attempt cap.
    for spec in &extra_specs {
        if counters.satisfied() || counters.attempts >= MAX_INTERRUPT_ATTEMPTS {
            break;
        }
        purge_target_and_scan_live(
            &env,
            &mut daemon,
            spec,
            &mut counters,
            &mut deleted_needles,
            &[],
        )
        .await;
        deleted_ascii.push(spec.ascii);
    }

    assert!(
        counters.pre_commit >= MIN_PHASE_KILLS && counters.cleanup >= MIN_PHASE_KILLS,
        "expected >= {MIN_PHASE_KILLS} pre-commit kills AND >= {MIN_PHASE_KILLS} cleanup kills \
         within {MAX_INTERRUPT_ATTEMPTS} attempts (pre_commit={}, cleanup={}, attempts={})",
        counters.pre_commit,
        counters.cleanup,
        counters.attempts
    );

    // 4a. Immediately unreachable via recall, open, bootstrap, review.
    assert_all_canaries_absent_via_api(&human, &deleted_ascii).await;
    for mid in [
        &mem_target.memory_id,
        &ev_quoted_mem.memory_id,
        &proj_mem.memory_id,
    ] {
        assert_eq!(
            human
                .open(&HumanOpenRequest {
                    target: OpenTarget::Memory {
                        memory_id: mid.clone(),
                        version_id: None,
                    },
                    include_human_only_states: true,
                })
                .await
                .unwrap(),
            OpenOutcome::MemoryNotFound
        );
    }
    // Surviving event in the kept session must still be readable.
    assert_eq!(recall_event_by_query(&human, CANARY_KEPT).await.len(), 1);

    // 4b. Restart daemon -> still gone (API + live byte scan).
    let _ = human.shutdown().await.unwrap();
    assert!(daemon.wait_exit(Duration::from_secs(10)).success());
    daemon = env.spawn_daemon(true, Some("info"));
    wait_daemon_ready(&human).await;
    let _ = wait_index_caught_up(&human).await;
    assert_all_canaries_absent_via_api(&human, &deleted_ascii).await;
    assert_deleted_needles_absent(env.paths.root(), &deleted_needles);

    // 4c. Delete index.db and rebuild from scratch -> still gone (API + live byte scan).
    let _ = human.shutdown().await.unwrap();
    assert!(daemon.wait_exit(Duration::from_secs(10)).success());
    delete_index_files(env.paths.root());
    daemon = env.spawn_daemon(true, Some("info"));
    wait_daemon_ready(&human).await;
    let _ = wait_index_caught_up(&human).await;
    assert_all_canaries_absent_via_api(&human, &deleted_ascii).await;
    assert_deleted_needles_absent(env.paths.root(), &deleted_needles);

    // 4d. Rewrite vendor logs (prepend a line to force full re-parse from offset 0) and scan.
    let new_canary = "GATE2_RESCAN_FRESH_7777";
    let old_claude = fs::read_to_string(&claude_path).unwrap();
    let prepended = claude_user_line_at(
        &keep_cwd,
        CLAUDE_SESS,
        "ev-fresh-0",
        &offset_utc_rfc3339(-10),
        true,
        &format!("Fresh line {new_canary} triggers full rescan."),
    );
    fs::write(&claude_path, format!("{prepended}{old_claude}")).unwrap();

    let old_proj = fs::read_to_string(&claude_proj_path).unwrap();
    fs::write(
        &claude_proj_path,
        format!(
            "{}{old_proj}",
            claude_user_line_at(
                &purge_proj_cwd,
                CLAUDE_PROJ_SESS,
                "prj-ev-0",
                &offset_utc_rfc3339(-10),
                true,
                "Re-scan probe in purged session must stay tombstoned."
            )
        ),
    )
    .unwrap();

    let scan_after_rewrite = human.scan().await.unwrap();
    assert_eq!(scan_after_rewrite.source_errors, Vec::new());
    let _ = wait_settled(&human).await;

    // Confirm the rescan actually ingested the new line while tombstones blocked all purged data.
    let deadline = Instant::now() + DEFAULT_WAIT_TIMEOUT;
    while recall_event_by_query(&human, new_canary).await.is_empty() {
        assert!(
            Instant::now() < deadline,
            "fresh rescan line did not appear"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_all_canaries_absent_via_api(&human, &deleted_ascii).await;
    assert_deleted_needles_absent(env.paths.root(), &deleted_needles);

    // 4e. Compress the purged Codex log into archived_sessions/*.jsonl.zst and rescan -> still gone.
    let raw_codex = fs::read(&codex_sess_path).unwrap();
    let codex_zst = codex_archived_zst_path(&env.home, "2026-12-24T09-10-00", CODEX_SESS_PURGE);
    write_zst_file(&codex_zst, &raw_codex);
    fs::remove_file(&codex_sess_path).unwrap();

    let scan_after_zst = human.scan().await.unwrap();
    assert_eq!(scan_after_zst.source_errors, Vec::new());
    let _ = wait_settled(&human).await;
    assert_all_canaries_absent_via_api(&human, &deleted_ascii).await;
    assert_deleted_needles_absent(env.paths.root(), &deleted_needles);

    // 5. Stop daemon cleanly and do a final byte-scan across EVERY file under `<root>`.
    let _ = human.shutdown().await.unwrap();
    assert!(daemon.wait_exit(Duration::from_secs(10)).success());
    assert_deleted_needles_absent(env.paths.root(), &deleted_needles);
}
