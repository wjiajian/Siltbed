#![cfg(unix)]
#![allow(clippy::too_many_lines)]

//! Real-`silt` + `setsid`-detached fake agent E2E tests for reflection test cancellation,
//! timeout, exit/abort, parent death, and CLI `SIGINT` (`r2-be-fix1.md` #1).
//!
//! Because `siltbed-reflect` spawns local agents in a new session via `setsid()`, merely sending
//! `SIGKILL` to `silt`'s process group would leave the agent and its child processes running and
//! `<root>/run/reflect/r-*` behind. These tests use the REAL compiled `silt` binary and verify
//! that EVERY termination path leaves ZERO live agent/grandchild processes and ZERO leftover
//! `run/reflect` directories.

use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use siltbed_app::{
    AppConfig, PresenceCheck, PresenceFuture, PresenceOutcome, ReflectTestStatusView, SiltbedApp,
    TestReflectEngineInput, UnavailableDirectoryPicker,
};
use siltbed_core::paths::{SILTBED_HOME_ENV, SiltbedPaths};
use tempfile::TempDir;

struct AlwaysVerifiedPresence;

impl PresenceCheck for AlwaysVerifiedPresence {
    fn verify<'a>(&'a self, _reason: &'a str) -> PresenceFuture<'a> {
        Box::pin(async { PresenceOutcome::Verified })
    }
}

fn short_temp_env(prefix: &str) -> (TempDir, PathBuf, SiltbedPaths) {
    let dir = tempfile::Builder::new()
        .prefix(prefix)
        .tempdir_in("/tmp")
        .expect("create short /tmp dir");
    let home = dir.path().join("u");
    let root = dir.path().join("s");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&root).unwrap();
    fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
    (dir, home, SiltbedPaths::from_root(root))
}

fn install_real_silt_with_isolated_home(paths: &SiltbedPaths, home: &Path) -> PathBuf {
    let bin_dir = paths.root().join("bin");
    fs::create_dir_all(&bin_dir).unwrap();
    let dest = bin_dir.join("silt");
    let src = env!("CARGO_BIN_EXE_silt");
    // `exec` replaces the shell directly with the real `silt` binary (same PID/pgid) while
    // guaranteeing `HOME` stays inside the isolated temp directory (never touching real `~`).
    let wrapper = format!(
        "#!/bin/sh\nHOME='{}' exec '{}' \"$@\"\n",
        home.display(),
        src
    );
    fs::write(&dest, wrapper).expect("write isolated-HOME exec wrapper for real silt");
    fs::set_permissions(&dest, fs::Permissions::from_mode(0o700)).unwrap();
    PathBuf::from(src)
}

fn write_slow_fake_agent(dir: &Path, agent_pid_file: &Path, child_pid_file: &Path) -> PathBuf {
    let script_path = dir.join("fake-claude");
    let script = format!(
        "#!/bin/sh\necho $$ > '{agent_pid}'\n/bin/sleep 30 &\necho $! > '{child_pid}'\nwait\n",
        agent_pid = agent_pid_file.display(),
        child_pid = child_pid_file.display(),
    );
    fs::write(&script_path, script).unwrap();
    fs::set_permissions(&script_path, fs::Permissions::from_mode(0o700)).unwrap();
    script_path
}

fn configure_fake_agent(
    paths: &SiltbedPaths,
    silt_bin: &Path,
    home: &Path,
    agent: &Path,
) -> String {
    let out = Command::new(silt_bin)
        .args([
            "reflect",
            "set-agent",
            "claude-code",
            "--program",
            agent.to_str().unwrap(),
            "--json",
        ])
        .env_clear()
        .env("HOME", home)
        .env("PATH", "/usr/bin:/bin")
        .env(SILTBED_HOME_ENV, paths.root())
        .output()
        .expect("run real silt set-agent");
    assert!(
        out.status.success(),
        "set-agent failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    let json: serde_json::Value =
        serde_json::from_slice(&out.stdout).expect("valid set-agent JSON");
    json["agent"]["engine_id"]
        .as_str()
        .expect("engine_id")
        .to_owned()
}

async fn wait_for_pid_file_async(path: &Path, timeout: Duration) -> u32 {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Ok(text) = fs::read_to_string(path)
            && let Ok(pid) = text.trim().parse::<u32>()
        {
            return pid;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("timed out waiting for pid file {}", path.display());
}

fn wait_for_pid_file(path: &Path, timeout: Duration) -> u32 {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Ok(text) = fs::read_to_string(path)
            && let Ok(pid) = text.trim().parse::<u32>()
        {
            return pid;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    panic!("timed out waiting for pid file {}", path.display());
}

fn pid_alive(pid: u32) -> bool {
    Command::new("/bin/kill")
        .args(["-0", &pid.to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

fn wait_until_dead(pid: u32, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if !pid_alive(pid) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    !pid_alive(pid)
}

fn cleanup_pid_best_effort(pid: u32) {
    let _ = Command::new("/bin/kill")
        .args(["-KILL", &pid.to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

fn remaining_reflect_run_dirs(paths: &SiltbedPaths) -> Vec<String> {
    let dir = paths.run_dir().join("reflect");
    let Ok(entries) = fs::read_dir(&dir) else {
        return Vec::new();
    };
    entries
        .filter_map(Result::ok)
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect()
}

fn assert_cleaned_up(paths: &SiltbedPaths, agent_pid: u32, child_pid: u32, label: &str) {
    let agent_dead = wait_until_dead(agent_pid, Duration::from_secs(5));
    let child_dead = wait_until_dead(child_pid, Duration::from_secs(5));
    if !agent_dead {
        cleanup_pid_best_effort(agent_pid);
    }
    if !child_dead {
        cleanup_pid_best_effort(child_pid);
    }
    assert!(
        agent_dead,
        "[{label}] setsid fake agent PID {agent_pid} survived!"
    );
    assert!(child_dead, "[{label}] grandchild PID {child_pid} survived!");

    let deadline = Instant::now() + Duration::from_secs(3);
    let mut leftover = remaining_reflect_run_dirs(paths);
    while !leftover.is_empty() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(25));
        leftover = remaining_reflect_run_dirs(paths);
    }
    assert_eq!(
        leftover,
        Vec::<String>::new(),
        "[{label}] leftover dirs in run/reflect"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn real_silt_reflect_test_cancel_timeout_exit_abort_leave_zero_processes_or_dirs() {
    let (_tmp, home, paths) = short_temp_env("sbr2fx1a");
    let silt_bin = install_real_silt_with_isolated_home(&paths, &home);
    let agent_pid_file = home.join("agent.pid");
    let child_pid_file = home.join("child.pid");
    let fake_agent = write_slow_fake_agent(&home, &agent_pid_file, &child_pid_file);
    let engine_id = configure_fake_agent(&paths, &silt_bin, &home, &fake_agent);

    // 1. Cancel via `SiltbedApp::cancel_reflect_test`.
    {
        let _ = fs::remove_file(&agent_pid_file);
        let _ = fs::remove_file(&child_pid_file);
        let app = Arc::new(SiltbedApp::new(
            AppConfig::new(paths.clone(), false).with_reflect_test_timeout(Duration::from_secs(15)),
            Arc::new(AlwaysVerifiedPresence),
            Arc::new(UnavailableDirectoryPicker),
        ));
        let app_c = Arc::clone(&app);
        let eid = engine_id.clone();
        let task = tokio::spawn(async move {
            app_c
                .test_reflect_engine(TestReflectEngineInput {
                    engine_name: "claude-code".into(),
                    expected_engine_id: eid,
                })
                .await
        });

        let agent_pid = wait_for_pid_file_async(&agent_pid_file, Duration::from_secs(10)).await;
        let child_pid = wait_for_pid_file_async(&child_pid_file, Duration::from_secs(10)).await;
        assert!(
            !remaining_reflect_run_dirs(&paths).is_empty(),
            "run/reflect work dir should exist while test runs"
        );

        let status = app.cancel_reflect_test().await.unwrap();
        assert_eq!(status, ReflectTestStatusView::Idle);

        let err = tokio::time::timeout(Duration::from_secs(10), task)
            .await
            .expect("cancel task finishes")
            .unwrap()
            .unwrap_err();
        assert_eq!(err.code.as_deref(), Some("reflect_test_cancelled"));
        assert_cleaned_up(&paths, agent_pid, child_pid, "cancel_reflect_test");
    }

    // 2. Timeout via `reflect_test_timeout`.
    {
        let _ = fs::remove_file(&agent_pid_file);
        let _ = fs::remove_file(&child_pid_file);
        let app = Arc::new(SiltbedApp::new(
            AppConfig::new(paths.clone(), false)
                .with_reflect_test_timeout(Duration::from_millis(1200)),
            Arc::new(AlwaysVerifiedPresence),
            Arc::new(UnavailableDirectoryPicker),
        ));
        let app_c = Arc::clone(&app);
        let eid = engine_id.clone();
        let task = tokio::spawn(async move {
            app_c
                .test_reflect_engine(TestReflectEngineInput {
                    engine_name: "claude-code".into(),
                    expected_engine_id: eid,
                })
                .await
        });

        let agent_pid = wait_for_pid_file_async(&agent_pid_file, Duration::from_secs(10)).await;
        let child_pid = wait_for_pid_file_async(&child_pid_file, Duration::from_secs(10)).await;

        let err = tokio::time::timeout(Duration::from_secs(10), task)
            .await
            .expect("timeout task finishes")
            .unwrap()
            .unwrap_err();
        assert_eq!(err.code.as_deref(), Some("timeout"));
        assert_eq!(app.reflect_test_status(), ReflectTestStatusView::Idle);
        assert_cleaned_up(&paths, agent_pid, child_pid, "timeout");
    }

    // 3a. Exit via `shutdown_subprocesses_with_timeout`.
    {
        let _ = fs::remove_file(&agent_pid_file);
        let _ = fs::remove_file(&child_pid_file);
        let app = Arc::new(SiltbedApp::new(
            AppConfig::new(paths.clone(), false).with_reflect_test_timeout(Duration::from_secs(15)),
            Arc::new(AlwaysVerifiedPresence),
            Arc::new(UnavailableDirectoryPicker),
        ));
        let app_c = Arc::clone(&app);
        let eid = engine_id.clone();
        let task = tokio::spawn(async move {
            app_c
                .test_reflect_engine(TestReflectEngineInput {
                    engine_name: "claude-code".into(),
                    expected_engine_id: eid,
                })
                .await
        });

        let agent_pid = wait_for_pid_file_async(&agent_pid_file, Duration::from_secs(10)).await;
        let child_pid = wait_for_pid_file_async(&child_pid_file, Duration::from_secs(10)).await;

        app.shutdown_subprocesses_with_timeout(Duration::from_secs(3))
            .await;
        assert_eq!(app.reflect_test_status(), ReflectTestStatusView::Idle);
        let err = tokio::time::timeout(Duration::from_secs(10), task)
            .await
            .expect("shutdown task finishes")
            .unwrap()
            .unwrap_err();
        assert_eq!(err.code.as_deref(), Some("reflect_test_cancelled"));
        assert_cleaned_up(&paths, agent_pid, child_pid, "shutdown_with_timeout");
    }

    // 3b. Direct `abort_subprocesses_now` (must send SIGTERM first, not only SIGKILL!).
    {
        let _ = fs::remove_file(&agent_pid_file);
        let _ = fs::remove_file(&child_pid_file);
        let app = Arc::new(SiltbedApp::new(
            AppConfig::new(paths.clone(), false).with_reflect_test_timeout(Duration::from_secs(15)),
            Arc::new(AlwaysVerifiedPresence),
            Arc::new(UnavailableDirectoryPicker),
        ));
        let app_c = Arc::clone(&app);
        let eid = engine_id.clone();
        let task = tokio::spawn(async move {
            app_c
                .test_reflect_engine(TestReflectEngineInput {
                    engine_name: "claude-code".into(),
                    expected_engine_id: eid,
                })
                .await
        });

        let agent_pid = wait_for_pid_file_async(&agent_pid_file, Duration::from_secs(10)).await;
        let child_pid = wait_for_pid_file_async(&child_pid_file, Duration::from_secs(10)).await;

        app.abort_subprocesses_now();
        let _ = tokio::time::timeout(Duration::from_secs(10), task).await;
        assert_cleaned_up(&paths, agent_pid, child_pid, "abort_subprocesses_now");
    }
}

#[test]
fn real_silt_reflect_test_cleans_up_on_parent_death_and_cli_sigint() {
    let (_tmp, home, paths) = short_temp_env("sbr2fx1b");
    let silt_bin = install_real_silt_with_isolated_home(&paths, &home);
    let agent_pid_file = home.join("agent.pid");
    let child_pid_file = home.join("child.pid");
    let fake_agent = write_slow_fake_agent(&home, &agent_pid_file, &child_pid_file);
    let _engine_id = configure_fake_agent(&paths, &silt_bin, &home, &fake_agent);

    // 4. Parent process SIGKILLed while `silt reflect test --json` is running -> ppid becomes 1
    //    -> `silt` cancels engine, kills setsid fake agent + grandchild, removes run/reflect dir.
    {
        let _ = fs::remove_file(&agent_pid_file);
        let _ = fs::remove_file(&child_pid_file);
        let silt_pid_file = home.join("silt.pid");
        let mut parent = Command::new("/bin/sh")
            .args([
                "-c",
                "\"$1\" reflect test claude-code --json &\necho $! > \"$2\"\nwait\n",
                "_",
                silt_bin.to_str().unwrap(),
                silt_pid_file.to_str().unwrap(),
            ])
            .env_clear()
            .env("HOME", &home)
            .env("PATH", "/usr/bin:/bin")
            .env(SILTBED_HOME_ENV, paths.root())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn parent shell");

        let silt_pid = wait_for_pid_file(&silt_pid_file, Duration::from_secs(10));
        let agent_pid = wait_for_pid_file(&agent_pid_file, Duration::from_secs(10));
        let child_pid = wait_for_pid_file(&child_pid_file, Duration::from_secs(10));
        assert_ne!(silt_pid, parent.id());

        // SIGKILL the parent shell directly (simulating desktop app crash).
        parent.kill().expect("kill parent");
        let _ = parent.wait();

        let silt_dead = wait_until_dead(silt_pid, Duration::from_secs(5));
        if !silt_dead {
            cleanup_pid_best_effort(silt_pid);
        }
        assert!(
            silt_dead,
            "silt PID {silt_pid} must exit after parent dies (ppid == 1)"
        );
        assert_cleaned_up(&paths, agent_pid, child_pid, "parent_death_json");
    }

    // 5. CLI `silt reflect test claude-code` (non-JSON) receiving SIGINT (Ctrl-C) cancels engine,
    //    kills setsid fake agent + grandchild, removes run/reflect dir, and exits non-zero.
    {
        let _ = fs::remove_file(&agent_pid_file);
        let _ = fs::remove_file(&child_pid_file);
        let mut child = Command::new(&silt_bin)
            .args(["reflect", "test", "claude-code"])
            .env_clear()
            .env("HOME", &home)
            .env("PATH", "/usr/bin:/bin")
            .env(SILTBED_HOME_ENV, paths.root())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn cli silt reflect test");

        {
            let mut stdin = child.stdin.take().unwrap();
            stdin.write_all(b"y\n").unwrap();
            stdin.flush().unwrap();
        }

        let agent_pid = wait_for_pid_file(&agent_pid_file, Duration::from_secs(10));
        let child_pid = wait_for_pid_file(&child_pid_file, Duration::from_secs(10));

        let status = Command::new("/bin/kill")
            .args(["-INT", &child.id().to_string()])
            .status()
            .expect("send SIGINT to silt");
        assert!(status.success());

        let deadline = Instant::now() + Duration::from_secs(5);
        let exit = loop {
            if let Some(st) = child.try_wait().unwrap() {
                break Some(st);
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
            std::thread::sleep(Duration::from_millis(25));
        };
        let exit = exit.expect("silt reflect test must exit promptly after SIGINT");
        assert!(!exit.success());
        assert_cleaned_up(&paths, agent_pid, child_pid, "cli_sigint");
    }
}
