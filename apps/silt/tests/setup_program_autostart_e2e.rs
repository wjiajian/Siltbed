#![cfg(unix)]
#![allow(clippy::too_many_lines)]

use std::ffi::OsStr;
use std::fs;
#[cfg(not(target_os = "macos"))]
use std::fs::OpenOptions;
#[cfg(not(target_os = "macos"))]
use std::io::Write;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use siltbed_core::hash::sha256_hex;
use siltbed_core::paths::SiltbedPaths;
use siltbed_human_api::HumanClient;

const LAUNCHD_LABEL: &str = "io.github.wjiajian.siltbed.memoryd";
const LAUNCHD_PLIST: &str = "io.github.wjiajian.siltbed.memoryd.plist";

fn silt_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_silt"))
}

fn mode_bits(path: &Path) -> u32 {
    fs::metadata(path).unwrap().permissions().mode() & 0o777
}

fn write_executable(path: &Path, content: &str) {
    fs::write(path, content).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

/// Create a distinct runnable copy of the `silt` binary.
///
/// On macOS, appending bytes after Mach-O `__LINKEDIT` breaks `codesign`; instead, re-signing
/// with a distinct ad-hoc identifier (`-i`) produces a valid Mach-O binary with a unique SHA-256.
fn make_distinct_silt_copy(dest: &Path, tag: &str) {
    fs::copy(silt_bin(), dest).expect("copy silt binary");
    fs::set_permissions(dest, fs::Permissions::from_mode(0o755)).unwrap();

    #[cfg(target_os = "macos")]
    {
        let status = Command::new("/usr/bin/codesign")
            .args(["-s", "-", "-f", "-i", tag])
            .arg(dest)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .output()
            .expect("invoke codesign");
        assert!(
            status.status.success(),
            "codesign failed for {}: {}",
            dest.display(),
            String::from_utf8_lossy(&status.stderr)
        );
    }

    #[cfg(not(target_os = "macos"))]
    {
        let mut f = OpenOptions::new().append(true).open(dest).unwrap();
        f.write_all(tag.as_bytes()).unwrap();
        f.sync_all().unwrap();
    }
}

struct PidCleanupGuard {
    pids: Vec<u32>,
}

impl PidCleanupGuard {
    fn new() -> Self {
        Self { pids: Vec::new() }
    }

    fn track(&mut self, pid: u32) {
        if !self.pids.contains(&pid) {
            self.pids.push(pid);
        }
    }
}

impl Drop for PidCleanupGuard {
    fn drop(&mut self) {
        for &pid in &self.pids {
            terminate_pid(pid);
        }
    }
}

#[allow(unsafe_code)]
fn is_pid_alive(pid: u32) -> bool {
    let Ok(raw) = i32::try_from(pid) else {
        return false;
    };
    let mut status: libc::c_int = 0;
    let _ = unsafe { libc::waitpid(raw, &raw mut status, libc::WNOHANG) };
    let rc = unsafe { libc::kill(raw, 0) };
    if rc == 0 {
        return true;
    }
    std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

#[allow(unsafe_code)]
fn terminate_pid(pid: u32) {
    let Ok(raw) = i32::try_from(pid) else {
        return;
    };
    let _ = unsafe { libc::kill(raw, libc::SIGTERM) };
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        if !is_pid_alive(pid) {
            return;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    let _ = unsafe { libc::kill(raw, libc::SIGKILL) };
}

#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
fn process_executable_path(pid: u32) -> PathBuf {
    unsafe extern "C" {
        fn proc_pidpath(
            pid: libc::c_int,
            buffer: *mut libc::c_void,
            buffersize: u32,
        ) -> libc::c_int;
    }
    let mut buf = vec![0u8; 4096];
    let len = unsafe {
        proc_pidpath(
            i32::try_from(pid).expect("pid fits i32"),
            buf.as_mut_ptr().cast::<libc::c_void>(),
            u32::try_from(buf.len()).unwrap(),
        )
    };
    assert!(len > 0, "proc_pidpath failed for pid {pid}");
    let slice = &buf[..usize::try_from(len).unwrap()];
    PathBuf::from(String::from_utf8(slice.to_vec()).expect("utf8 proc path"))
}

#[cfg(target_os = "linux")]
fn process_executable_path(pid: u32) -> PathBuf {
    fs::read_link(format!("/proc/{pid}/exe")).expect("read /proc/<pid>/exe")
}

struct IsolatedEnv {
    tmp: tempfile::TempDir,
    home: PathBuf,
    fake_bin: PathBuf,
    launchctl_log: PathBuf,
}

impl IsolatedEnv {
    fn new(prefix: &str) -> Self {
        let tmp = tempfile::Builder::new()
            .prefix(prefix)
            .tempdir_in("/tmp")
            .expect("create short /tmp dir");
        let home = tmp.path().join("u");
        let fake_bin = tmp.path().join("bin");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&fake_bin).unwrap();
        let launchctl_log = tmp.path().join("launchctl_calls.log");
        Self {
            tmp,
            home,
            fake_bin,
            launchctl_log,
        }
    }

    fn paths(&self) -> SiltbedPaths {
        SiltbedPaths::from_root(self.home.join(".siltbed"))
    }

    fn stable_silt(&self) -> PathBuf {
        self.home.join(".siltbed").join("bin").join("silt")
    }

    fn programs_dir(&self) -> PathBuf {
        self.home.join(".siltbed").join("programs")
    }

    fn plist_path(&self) -> PathBuf {
        self.home
            .join("Library")
            .join("LaunchAgents")
            .join(LAUNCHD_PLIST)
    }

    fn run_bin(&self, exe: &Path, args: &[&str], path_env: Option<&OsStr>) -> Output {
        let mut cmd = Command::new(exe);
        cmd.args(args)
            .env_clear()
            .env("HOME", &self.home)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(p) = path_env {
            cmd.env("PATH", p);
        }
        cmd.output().expect("run binary")
    }

    fn install_fake_launchctl(&self, fail_bootstrap: bool) {
        let fail_flag = if fail_bootstrap { "1" } else { "0" };
        // Use absolute system utility paths so tests can set PATH strictly to `fake_bin`.
        let script = format!(
            r#"#!/bin/sh
set -eu
LOG="{log}"
STATE="$HOME/.fake_launchd_loaded"
printf '%s\n' "$*" >> "$LOG"

CMD="${{1:-}}"
case "$CMD" in
  print)
    if [ -f "$STATE" ]; then
      printf 'service = {label}\n'
      exit 0
    fi
    exit 113
    ;;
  bootstrap)
    if [ "{fail_flag}" = "1" ]; then
      printf 'bootstrap failed\n' >&2
      exit 5
    fi
    printf 'loaded\n' > "$STATE"
    exit 0
    ;;
  bootout)
    if [ -f "$STATE" ]; then
      /bin/rm -f "$STATE"
      exit 0
    fi
    exit 3
    ;;
  *)
    printf 'unexpected launchctl args: %s\n' "$*" >&2
    exit 2
    ;;
esac
"#,
            log = self.launchctl_log.display(),
            label = LAUNCHD_LABEL,
            fail_flag = fail_flag
        );
        write_executable(&self.fake_bin.join("launchctl"), &script);
    }

    fn read_launchctl_calls(&self) -> Vec<String> {
        match fs::read_to_string(&self.launchctl_log) {
            Ok(s) => s.lines().map(ToString::to_string).collect(),
            Err(_) => Vec::new(),
        }
    }
}

#[test]
fn program_install_migration_noop_update_cleanup_and_path_hint() {
    let env = IsolatedEnv::new("sbb1p");

    let copies_dir = env.tmp.path().join("builds");
    fs::create_dir_all(&copies_dir).unwrap();
    let v1 = copies_dir.join("silt-v1");
    let v2 = copies_dir.join("silt-v2");
    let v3 = copies_dir.join("silt-v3");
    make_distinct_silt_copy(&v1, "silt.test.v1");
    make_distinct_silt_copy(&v2, "silt.test.v2");
    make_distinct_silt_copy(&v3, "silt.test.v3");

    let h1 = &sha256_hex(&fs::read(&v1).unwrap())[..16];
    let h2 = &sha256_hex(&fs::read(&v2).unwrap())[..16];
    let h3 = &sha256_hex(&fs::read(&v3).unwrap())[..16];
    assert_ne!(h1, h2);
    assert_ne!(h2, h3);

    // Simulate an existing user with `~/.cargo/bin/silt` on PATH and `<root>/bin/silt` pointing there.
    let cargo_bin = env.tmp.path().join("cargo-bin");
    fs::create_dir_all(&cargo_bin).unwrap();
    let legacy_silt = cargo_bin.join("silt");
    make_distinct_silt_copy(&legacy_silt, "silt.test.legacy");
    fs::create_dir_all(env.home.join(".siltbed").join("bin")).unwrap();
    symlink(&legacy_silt, env.stable_silt()).unwrap();

    // Dry-run shows debug warning, symlink migration, and PATH hint without modifying anything.
    let dry = env.run_bin(&v1, &["setup", "--dry-run"], Some(cargo_bin.as_os_str()));
    let dry_out = String::from_utf8_lossy(&dry.stdout);
    assert!(dry.status.success(), "{dry_out}");
    assert!(
        dry_out.contains("WARNING: installing from a debug build"),
        "{dry_out}"
    );
    assert!(dry_out.contains("ln -sf"), "{dry_out}");
    assert!(!env.programs_dir().exists());
    assert_eq!(fs::read_link(env.stable_silt()).unwrap(), legacy_silt);

    // Real install migrates `<root>/bin/silt` to `<root>/programs/silt-<h1 >` (0700).
    let out1 = env.run_bin(&v1, &["setup", "--yes"], Some(cargo_bin.as_os_str()));
    let out1_str = String::from_utf8_lossy(&out1.stdout);
    assert!(
        out1.status.success(),
        "v1 install failed:\n{out1_str}\n{}",
        String::from_utf8_lossy(&out1.stderr)
    );
    let p1 = env.programs_dir().join(format!("silt-{h1}"));
    assert!(p1.is_file());
    assert_eq!(mode_bits(&p1), 0o700);
    assert_eq!(
        fs::canonicalize(env.stable_silt()).unwrap(),
        fs::canonicalize(&p1).unwrap()
    );
    // PATH's `silt` was NOT modified by setup.
    assert!(
        !fs::symlink_metadata(&legacy_silt)
            .unwrap()
            .file_type()
            .is_symlink()
    );

    // Running from the installed binary itself is a strict no-op.
    let meta_before = fs::metadata(&p1).unwrap();
    let noop = env.run_bin(&env.stable_silt(), &["setup", "--yes"], None);
    let noop_out = String::from_utf8_lossy(&noop.stdout);
    assert!(noop.status.success(), "{noop_out}");
    assert!(
        noop_out.contains("running from installed program"),
        "{noop_out}"
    );
    assert!(!noop_out.contains("installed program /"), "{noop_out}");
    assert!(!noop_out.contains("updated symlink"), "{noop_out}");
    assert_eq!(
        fs::metadata(&p1).unwrap().modified().unwrap(),
        meta_before.modified().unwrap()
    );

    // Doctor reports program version/path and whether PATH `silt` matches installed.
    let doc_diff = env.run_bin(&env.stable_silt(), &["doctor"], Some(cargo_bin.as_os_str()));
    let doc_diff_out = String::from_utf8_lossy(&doc_diff.stdout);
    assert!(doc_diff.status.success(), "{doc_diff_out}");
    assert!(
        doc_diff_out.contains("program:") && doc_diff_out.contains(&format!("silt-{h1}")),
        "{doc_diff_out}"
    );
    assert!(
        doc_diff_out.contains("path_silt:") && doc_diff_out.contains("differs from"),
        "{doc_diff_out}"
    );

    let installed_bin_dir = env.home.join(".siltbed").join("bin");
    let doc_match = env.run_bin(
        &env.stable_silt(),
        &["doctor"],
        Some(installed_bin_dir.as_os_str()),
    );
    let doc_match_out = String::from_utf8_lossy(&doc_match.stdout);
    assert!(doc_match.status.success(), "{doc_match_out}");
    assert!(
        doc_match_out.contains("(matches installed)"),
        "{doc_match_out}"
    );

    // Update to v2: keeps both v2 (current) and v1 (previous).
    let out2 = env.run_bin(&v2, &["setup", "--yes"], None);
    assert!(out2.status.success());
    let p2 = env.programs_dir().join(format!("silt-{h2}"));
    assert!(p1.is_file());
    assert!(p2.is_file());
    assert_eq!(
        fs::canonicalize(env.stable_silt()).unwrap(),
        fs::canonicalize(&p2).unwrap()
    );

    // Place a non-managed file and a managed-looking symlink in `programs/`; cleanup must not delete them.
    let decoy_file = env.programs_dir().join("keep-notes.txt");
    fs::write(&decoy_file, b"keep").unwrap();
    let decoy_link = env.programs_dir().join("silt-aaaaaaaaaaaaaaaa");
    symlink(&decoy_file, &decoy_link).unwrap();

    // Update to v3: keeps v3 and v2, deletes v1, preserves decoy file & symlink.
    let out3 = env.run_bin(&v3, &["setup", "--yes"], None);
    assert!(out3.status.success());
    let p3 = env.programs_dir().join(format!("silt-{h3}"));
    assert!(!p1.exists(), "oldest version v1 should be cleaned up");
    assert!(p2.is_file(), "previous version v2 must be kept");
    assert!(p3.is_file(), "current version v3 must be kept");
    assert!(decoy_file.is_file(), "non-managed file must not be deleted");
    assert!(
        fs::symlink_metadata(&decoy_link)
            .unwrap()
            .file_type()
            .is_symlink(),
        "symlink in programs/ must not be deleted"
    );

    // Uninstall preserves `<root>/bin/silt` and installed binaries.
    let un = env.run_bin(&env.stable_silt(), &["setup", "--uninstall", "--yes"], None);
    assert!(un.status.success());
    assert!(env.stable_silt().exists());
    assert!(p3.is_file());
}

#[tokio::test]
async fn program_update_restarts_running_daemon_with_new_executable_and_skips_when_stopped() {
    let env = IsolatedEnv::new("sbb1d");
    let mut guard = PidCleanupGuard::new();

    let copies_dir = env.tmp.path().join("builds");
    fs::create_dir_all(&copies_dir).unwrap();
    let v1 = copies_dir.join("silt-v1");
    let v2 = copies_dir.join("silt-v2");
    make_distinct_silt_copy(&v1, "silt.test.daemon.v1");
    make_distinct_silt_copy(&v2, "silt.test.daemon.v2");

    let h1 = &sha256_hex(&fs::read(&v1).unwrap())[..16];
    let h2 = &sha256_hex(&fs::read(&v2).unwrap())[..16];

    // Install v1 while daemon is NOT running -> must NOT start daemon.
    assert!(env.run_bin(&v1, &["setup", "--yes"], None).status.success());
    assert!(!env.paths().daemon_socket().exists());

    // Start v1 daemon explicitly with isolated HOME.
    let mut v1_child = Command::new(env.stable_silt())
        .args(["daemon", "--detached"])
        .env_clear()
        .env("HOME", &env.home)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn v1 daemon");
    guard.track(v1_child.id());

    // Wait for v1 daemon to accept /v1/hello.
    let client = HumanClient::new(env.paths());
    let deadline = Instant::now() + Duration::from_secs(5);
    let old_hello = loop {
        if let Ok(h) = client.hello().await {
            break h;
        }
        assert!(Instant::now() < deadline, "v1 daemon failed to start");
        tokio::time::sleep(Duration::from_millis(25)).await;
    };
    guard.track(old_hello.pid);

    let p1_canon = fs::canonicalize(env.programs_dir().join(format!("silt-{h1}"))).unwrap();
    assert_eq!(
        fs::canonicalize(process_executable_path(old_hello.pid)).unwrap(),
        p1_canon
    );

    // Update to v2: setup shuts down v1 daemon and starts v2 daemon via `<root>/bin/silt`.
    let up = env.run_bin(&v2, &["setup", "--yes"], None);
    let _ = v1_child.wait();
    let up_stdout = String::from_utf8_lossy(&up.stdout);
    let up_stderr = String::from_utf8_lossy(&up.stderr);
    assert!(
        up.status.success(),
        "v2 update failed:\nstdout:\n{up_stdout}\nstderr:\n{up_stderr}"
    );
    assert!(up_stdout.contains("restarted memoryd"), "{up_stdout}");

    let new_hello = client.hello().await.expect("v2 daemon reachable");
    guard.track(new_hello.pid);
    assert_ne!(
        new_hello.pid, old_hello.pid,
        "daemon PID must change on update"
    );

    let p2_canon = fs::canonicalize(env.programs_dir().join(format!("silt-{h2}"))).unwrap();
    assert_eq!(
        fs::canonicalize(process_executable_path(new_hello.pid)).unwrap(),
        p2_canon,
        "running daemon executable must be the new installed program"
    );

    // Re-running v2 setup (no program change) must NOT restart the daemon.
    let repeat = env.run_bin(&v2, &["setup", "--yes"], None);
    assert!(repeat.status.success());
    let after_repeat = client.hello().await.expect("daemon still running");
    assert_eq!(after_repeat.pid, new_hello.pid);

    // Stop daemon and verify updating back to v1 does NOT start it when it was stopped.
    let _ = client.shutdown().await;
    let stop_deadline = Instant::now() + Duration::from_secs(5);
    while env.paths().daemon_socket().exists() && Instant::now() < stop_deadline {
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(!env.paths().daemon_socket().exists());

    assert!(env.run_bin(&v1, &["setup", "--yes"], None).status.success());
    assert!(
        !env.paths().daemon_socket().exists(),
        "setup must not start a daemon that was not running"
    );
}

#[test]
fn program_conflict_does_not_switch_symlink_or_write_client_configs() {
    let env = IsolatedEnv::new("sbb1c");
    fs::create_dir_all(env.home.join(".codex")).unwrap();

    // Pre-create `<root>/bin/silt` pointing to an existing target, and block `<root>/programs` with a file.
    let old_target = env.tmp.path().join("old-silt");
    fs::write(&old_target, b"old").unwrap();
    fs::create_dir_all(env.home.join(".siltbed").join("bin")).unwrap();
    symlink(&old_target, env.stable_silt()).unwrap();
    fs::write(env.programs_dir(), b"not-a-dir").unwrap();

    let out = env.run_bin(&silt_bin(), &["setup", "--yes"], None);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(!out.status.success(), "{stdout}");
    assert!(stdout.contains("[program] CONFLICT"), "{stdout}");
    assert_eq!(fs::read_link(env.stable_silt()).unwrap(), old_target);
    assert!(!env.home.join(".codex").join("config.toml").exists());
}

#[cfg(target_os = "macos")]
#[test]
fn autostart_refuses_system_launchctl_in_isolated_home_without_fake() {
    let env = IsolatedEnv::new("sbb1g");

    // 1. Empty PATH (fallback to /bin/launchctl) -> refused without running system launchctl.
    let out_empty = env.run_bin(
        &silt_bin(),
        &["setup", "--autostart", "on", "--yes"],
        Some(OsStr::new("/nonexistent-empty-path")),
    );
    let out_empty_stdout = String::from_utf8_lossy(&out_empty.stdout);
    assert!(
        !out_empty.status.success(),
        "must fail when refusing system launchctl:\n{out_empty_stdout}"
    );
    assert!(
        out_empty_stdout.contains("refusing to run system /bin/launchctl"),
        "{out_empty_stdout}"
    );
    assert!(!env.plist_path().exists());

    // 2. PATH containing real `/bin` -> still detects `/bin/launchctl` and refuses!
    let out_sys = env.run_bin(
        &silt_bin(),
        &["setup", "--autostart", "on", "--yes"],
        Some(OsStr::new("/bin:/usr/bin")),
    );
    let out_sys_stdout = String::from_utf8_lossy(&out_sys.stdout);
    assert!(!out_sys.status.success(), "{out_sys_stdout}");
    assert!(
        out_sys_stdout.contains("refusing to run system /bin/launchctl"),
        "{out_sys_stdout}"
    );
    assert!(!env.plist_path().exists());

    // 3. `--autostart off` also refuses system launchctl in isolated HOME.
    let out_off = env.run_bin(
        &silt_bin(),
        &["setup", "--autostart", "off", "--yes"],
        Some(OsStr::new("/bin")),
    );
    assert!(!out_off.status.success());
    assert!(
        String::from_utf8_lossy(&out_off.stdout).contains("refusing to run system /bin/launchctl")
    );
}

#[cfg(target_os = "macos")]
#[test]
fn autostart_enable_dry_run_outdated_modified_disable_uninstall_and_doctor() {
    let env = IsolatedEnv::new("sbb1a");
    env.install_fake_launchctl(false);
    // PATH contains ONLY the fake launchctl directory.
    let fake_path = Some(env.fake_bin.as_os_str());

    // Contradictory flags `--uninstall --autostart on` are rejected.
    let bad_flags = env.run_bin(
        &silt_bin(),
        &["setup", "--uninstall", "--autostart", "on", "--yes"],
        fake_path,
    );
    assert!(!bad_flags.status.success());

    // 1. `--autostart on --dry-run` writes nothing and runs NO mutating launchctl subcommands.
    let dry = env.run_bin(
        &silt_bin(),
        &["setup", "--autostart", "on", "--dry-run"],
        fake_path,
    );
    let dry_out = String::from_utf8_lossy(&dry.stdout);
    assert!(dry.status.success(), "{dry_out}");
    assert!(dry_out.contains("[autostart] enable"), "{dry_out}");
    assert!(!env.plist_path().exists());
    assert!(
        env.read_launchctl_calls()
            .iter()
            .all(|c| c.starts_with("print ")),
        "dry-run must not run mutating launchctl subcommands: {:?}",
        env.read_launchctl_calls()
    );

    // 2. `--autostart on --yes` creates 0644 plist, records ledger, calls `bootstrap`.
    let on = env.run_bin(
        &silt_bin(),
        &["setup", "--autostart", "on", "--yes"],
        fake_path,
    );
    let on_out = String::from_utf8_lossy(&on.stdout);
    assert!(
        on.status.success(),
        "autostart on failed:\n{on_out}\n{}",
        String::from_utf8_lossy(&on.stderr)
    );
    assert!(env.plist_path().is_file());
    assert_eq!(mode_bits(&env.plist_path()), 0o644);

    let plist_xml = fs::read_to_string(env.plist_path()).unwrap();
    assert!(plist_xml.contains(&format!("<string>{LAUNCHD_LABEL}</string>")));
    assert!(plist_xml.contains(&format!("<string>{}</string>", env.stable_silt().display())));
    assert!(plist_xml.contains("<string>daemon</string>"));
    assert!(plist_xml.contains("<string>--detached</string>"));
    assert!(plist_xml.contains("<key>RunAtLoad</key>\n\t<true/>"));
    assert!(plist_xml.contains(&format!(
        "<key>WorkingDirectory</key>\n\t<string>{}</string>",
        env.paths().root().display()
    )));
    assert!(plist_xml.contains("<key>ProcessType</key>\n\t<string>Interactive</string>"));
    assert!(!plist_xml.contains("KeepAlive"));

    let calls_after_on = env.read_launchctl_calls();
    assert!(
        calls_after_on
            .iter()
            .any(|c| c.starts_with("bootstrap gui/")
                && c.ends_with(&env.plist_path().to_string_lossy().to_string())),
        "expected bootstrap call, got: {calls_after_on:?}"
    );

    // Doctor reports enabled & loaded (read-only).
    let doc_on = env.run_bin(&env.stable_silt(), &["doctor"], fake_path);
    let doc_on_out = String::from_utf8_lossy(&doc_on.stdout);
    assert!(doc_on.status.success(), "{doc_on_out}");
    assert!(
        doc_on_out.contains("autostart:    enabled; launchd: loaded"),
        "{doc_on_out}"
    );

    // 3. Repeat `--autostart on --yes` is a no-op (no bootstrap/bootout).
    let calls_before_repeat = env.read_launchctl_calls().len();
    let rep = env.run_bin(
        &env.stable_silt(),
        &["setup", "--autostart", "on", "--yes"],
        fake_path,
    );
    assert!(rep.status.success());
    assert!(
        env.read_launchctl_calls()[calls_before_repeat..]
            .iter()
            .all(|c| c.starts_with("print ")),
        "repeat enable should not mutate launchd: {:?}",
        &env.read_launchctl_calls()[calls_before_repeat..]
    );

    // 4. Outdated plist is backed up and refreshed even when `--autostart` is omitted.
    let outdated = "<plist><dict><key>Label</key><string>old</string></dict></plist>\n";
    fs::write(env.plist_path(), outdated).unwrap();
    let calls_before_refresh = env.read_launchctl_calls().len();
    let refresh = env.run_bin(&env.stable_silt(), &["setup", "--yes"], fake_path);
    let refresh_out = String::from_utf8_lossy(&refresh.stdout);
    assert!(refresh.status.success(), "{refresh_out}");
    assert!(refresh_out.contains("backup:"), "{refresh_out}");
    assert_eq!(fs::read_to_string(env.plist_path()).unwrap(), plist_xml);

    // Verify backup of the outdated plist exists in `file_safety/` with mode 0600.
    let safety_dir = env.paths().backups_dir().join("file_safety");
    let bak_files: Vec<PathBuf> = fs::read_dir(&safety_dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| {
            p.file_name().and_then(|n| n.to_str()).is_some_and(|n| {
                n.contains("launchd")
                    && Path::new(n)
                        .extension()
                        .is_some_and(|ext| ext.eq_ignore_ascii_case("bak"))
            })
        })
        .collect();
    assert_eq!(bak_files.len(), 1);
    assert_eq!(mode_bits(&bak_files[0]), 0o600);
    assert_eq!(fs::read_to_string(&bak_files[0]).unwrap(), outdated);

    let refresh_calls = &env.read_launchctl_calls()[calls_before_refresh..];
    let bootout_idx = refresh_calls
        .iter()
        .position(|c| c.starts_with("bootout gui/") && c.ends_with(LAUNCHD_LABEL))
        .expect("expected bootout before bootstrap");
    let bootstrap_idx = refresh_calls
        .iter()
        .position(|c| c.starts_with("bootstrap gui/"))
        .expect("expected bootstrap after bootout");
    assert!(bootout_idx < bootstrap_idx);

    // 5. User-modified plist: `--autostart off` boots out, leaves modified file untouched, fails.
    let user_modified = format!("{plist_xml}<!-- user custom edit -->\n");
    fs::write(env.plist_path(), &user_modified).unwrap();

    let doc_mod = env.run_bin(&env.stable_silt(), &["doctor"], fake_path);
    let doc_mod_out = String::from_utf8_lossy(&doc_mod.stdout);
    assert!(
        doc_mod_out.contains("enabled (modified plist); launchd: loaded"),
        "{doc_mod_out}"
    );

    let calls_before_mod_off = env.read_launchctl_calls().len();
    let mod_off = env.run_bin(
        &env.stable_silt(),
        &["setup", "--autostart", "off", "--yes"],
        fake_path,
    );
    assert!(!mod_off.status.success());
    assert_eq!(
        fs::read_to_string(env.plist_path()).unwrap(),
        user_modified,
        "modified plist must NOT be deleted"
    );
    assert!(
        env.read_launchctl_calls()[calls_before_mod_off..]
            .iter()
            .any(|c| c.starts_with("bootout gui/")),
        "bootout should still unload the service"
    );

    // 6. Restore exact plist via `--autostart on`, then `--autostart off` cleanly removes it.
    assert!(
        env.run_bin(
            &env.stable_silt(),
            &["setup", "--autostart", "on", "--yes"],
            fake_path,
        )
        .status
        .success()
    );
    let off = env.run_bin(
        &env.stable_silt(),
        &["setup", "--autostart", "off", "--yes"],
        fake_path,
    );
    assert!(
        off.status.success(),
        "autostart off failed:\n{}\n{}",
        String::from_utf8_lossy(&off.stdout),
        String::from_utf8_lossy(&off.stderr)
    );
    assert!(
        !env.plist_path().exists(),
        "unmodified plist must be removed"
    );

    let doc_off = env.run_bin(&env.stable_silt(), &["doctor"], fake_path);
    let doc_off_out = String::from_utf8_lossy(&doc_off.stdout);
    assert!(doc_off.status.success(), "{doc_off_out}");
    assert!(
        doc_off_out.contains("autostart:    disabled (plist absent); launchd: not loaded"),
        "{doc_off_out}"
    );

    // 7. Re-enable and verify `--uninstall` removes autostart plist and boots out.
    assert!(
        env.run_bin(
            &env.stable_silt(),
            &["setup", "--autostart", "on", "--yes"],
            fake_path,
        )
        .status
        .success()
    );
    assert!(env.plist_path().is_file());
    let calls_before_un = env.read_launchctl_calls().len();
    let un = env.run_bin(
        &env.stable_silt(),
        &["setup", "--uninstall", "--yes"],
        fake_path,
    );
    assert!(un.status.success());
    assert!(!env.plist_path().exists());
    assert!(
        env.read_launchctl_calls()[calls_before_un..]
            .iter()
            .any(|c| c.starts_with("bootout gui/"))
    );
}

#[cfg(target_os = "macos")]
#[test]
fn autostart_launchctl_failure_does_not_prevent_client_config_setup() {
    let env = IsolatedEnv::new("sbb1f");
    fs::create_dir_all(env.home.join(".codex")).unwrap();
    env.install_fake_launchctl(true);

    let out = env.run_bin(
        &silt_bin(),
        &["setup", "--client", "codex", "--autostart", "on", "--yes"],
        Some(env.fake_bin.as_os_str()),
    );
    assert!(
        !out.status.success(),
        "setup should report error when launchctl bootstrap fails"
    );
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("launchctl bootstrap"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    // Client config must still have been written cleanly.
    let codex_cfg = env.home.join(".codex").join("config.toml");
    assert!(codex_cfg.is_file());
    assert!(
        fs::read_to_string(&codex_cfg)
            .unwrap()
            .contains("[mcp_servers.siltbed]")
    );
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn autostart_enable_stops_running_daemon_and_escapes_xml_in_plist() {
    let base = tempfile::Builder::new()
        .prefix("sbb1x")
        .tempdir_in("/tmp")
        .unwrap();
    let weird_home = base.path().join("a&b'c");
    let fake_bin = base.path().join("bin");
    fs::create_dir_all(&weird_home).unwrap();
    fs::create_dir_all(&fake_bin).unwrap();
    let paths = SiltbedPaths::from_root(weird_home.join(".siltbed"));
    let stable = weird_home.join(".siltbed").join("bin").join("silt");
    let sock_at_bootstrap = base.path().join("sock_exists_at_bootstrap.txt");

    // Fake launchctl records whether the daemon socket still existed at bootstrap time.
    let script = format!(
        r#"#!/bin/sh
set -eu
CMD="${{1:-}}"
case "$CMD" in
  print)
    exit 113
    ;;
  bootstrap)
    if [ -e "{sock}" ]; then
      printf 'still-running\n' > "{marker}"
    else
      printf 'stopped\n' > "{marker}"
    fi
    exit 0
    ;;
  *)
    exit 0
    ;;
esac
"#,
        sock = paths.daemon_socket().display(),
        marker = sock_at_bootstrap.display()
    );
    write_executable(&fake_bin.join("launchctl"), &script);

    // First install program, then start daemon.
    let install = Command::new(silt_bin())
        .args(["setup", "--yes"])
        .env_clear()
        .env("HOME", &weird_home)
        .env("PATH", &fake_bin)
        .output()
        .unwrap();
    assert!(install.status.success());

    let mut guard = PidCleanupGuard::new();
    let mut child = Command::new(&stable)
        .args(["daemon", "--detached"])
        .env_clear()
        .env("HOME", &weird_home)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    guard.track(child.id());

    let client = HumanClient::new(paths.clone());
    let deadline = Instant::now() + Duration::from_secs(5);
    let hello = loop {
        if let Ok(h) = client.hello().await {
            break h;
        }
        assert!(Instant::now() < deadline, "daemon did not start");
        tokio::time::sleep(Duration::from_millis(25)).await;
    };
    guard.track(hello.pid);

    // Enable autostart: must shut down running daemon before calling `launchctl bootstrap`.
    let enable = Command::new(&stable)
        .args(["setup", "--autostart", "on", "--yes"])
        .env_clear()
        .env("HOME", &weird_home)
        .env("PATH", &fake_bin)
        .output()
        .unwrap();
    let _ = child.wait();
    assert!(
        enable.status.success(),
        "enable failed:\n{}\n{}",
        String::from_utf8_lossy(&enable.stdout),
        String::from_utf8_lossy(&enable.stderr)
    );
    assert_eq!(fs::read_to_string(&sock_at_bootstrap).unwrap(), "stopped\n");

    let plist = weird_home
        .join("Library")
        .join("LaunchAgents")
        .join(LAUNCHD_PLIST);
    let xml = fs::read_to_string(&plist).unwrap();
    assert!(xml.contains("a&amp;b&apos;c/.siltbed/bin/silt"), "{xml}");
    assert!(xml.contains("a&amp;b&apos;c/.siltbed</string>"), "{xml}");

    // Validate generated plist syntax using macOS read-only `plutil -lint`.
    let lint = Command::new("/usr/bin/plutil")
        .args(["-lint"])
        .arg(&plist)
        .output()
        .unwrap();
    assert!(
        lint.status.success(),
        "plutil -lint failed:\n{}\n{}",
        String::from_utf8_lossy(&lint.stdout),
        String::from_utf8_lossy(&lint.stderr)
    );
}

#[cfg(target_os = "macos")]
#[test]
fn autostart_symlink_plist_conflicts_across_all_modes_without_touching_target_or_blocking_clients()
{
    let env = IsolatedEnv::new("sbb1s");
    env.install_fake_launchctl(false);
    let fake_path = Some(env.fake_bin.as_os_str());
    fs::create_dir_all(env.home.join(".codex")).unwrap();

    // Create a private 0600 file and point the LaunchAgent plist path at it via symlink.
    let target = env.tmp.path().join("private-0600-target.txt");
    let original_content = b"sensitive-user-file-must-not-change\n";
    fs::write(&target, original_content).unwrap();
    fs::set_permissions(&target, fs::Permissions::from_mode(0o600)).unwrap();

    let plist = env.plist_path();
    fs::create_dir_all(plist.parent().unwrap()).unwrap();
    symlink(&target, &plist).unwrap();

    let assert_symlink_and_target_intact = |label: &str| {
        let lmeta = fs::symlink_metadata(&plist).expect("plist symlink must still exist");
        assert!(
            lmeta.file_type().is_symlink(),
            "{label}: plist must remain a symlink"
        );
        assert_eq!(
            fs::read_link(&plist).unwrap(),
            target,
            "{label}: symlink target must not change"
        );
        assert_eq!(
            fs::read(&target).unwrap(),
            original_content,
            "{label}: target file content must not change"
        );
        assert_eq!(
            mode_bits(&target),
            0o600,
            "{label}: target file permissions must remain 0600"
        );
    };

    // 1. Plain `silt setup --yes` (no --autostart): reports conflict, exits non-zero,
    //    does NOT touch symlink/target, and STILL installs program & Codex client config.
    let plain = env.run_bin(&silt_bin(), &["setup", "--yes"], fake_path);
    let plain_out = String::from_utf8_lossy(&plain.stdout);
    assert!(!plain.status.success(), "{plain_out}");
    assert!(plain_out.contains("[autostart] CONFLICT"), "{plain_out}");
    assert_symlink_and_target_intact("plain");
    let codex_cfg = env.home.join(".codex").join("config.toml");
    assert!(
        codex_cfg.is_file()
            && fs::read_to_string(&codex_cfg)
                .unwrap()
                .contains("[mcp_servers.siltbed]"),
        "autostart conflict must not block client config writes"
    );

    // 2. `--autostart on`
    let on = env.run_bin(
        &env.stable_silt(),
        &["setup", "--autostart", "on", "--yes"],
        fake_path,
    );
    let on_out = String::from_utf8_lossy(&on.stdout);
    assert!(!on.status.success(), "{on_out}");
    assert!(on_out.contains("[autostart] CONFLICT"), "{on_out}");
    assert_symlink_and_target_intact("on");

    // 3. `--autostart off`
    let off = env.run_bin(
        &env.stable_silt(),
        &["setup", "--autostart", "off", "--yes"],
        fake_path,
    );
    let off_out = String::from_utf8_lossy(&off.stdout);
    assert!(!off.status.success(), "{off_out}");
    assert!(off_out.contains("[autostart] CONFLICT"), "{off_out}");
    assert_symlink_and_target_intact("off");

    // 4. `--uninstall`
    let uninstall = env.run_bin(
        &env.stable_silt(),
        &["setup", "--uninstall", "--yes"],
        fake_path,
    );
    let uninstall_out = String::from_utf8_lossy(&uninstall.stdout);
    assert!(!uninstall.status.success(), "{uninstall_out}");
    assert!(
        uninstall_out.contains("[autostart] CONFLICT"),
        "{uninstall_out}"
    );
    assert_symlink_and_target_intact("uninstall");

    // No mutating launchctl calls should have been made across all four modes.
    assert!(
        env.read_launchctl_calls().is_empty(),
        "expected zero launchctl calls for symlink plist, got: {:?}",
        env.read_launchctl_calls()
    );

    // Doctor also reports the symlink conflict as an error.
    let doc = env.run_bin(&env.stable_silt(), &["doctor"], fake_path);
    let doc_out = String::from_utf8_lossy(&doc.stdout);
    assert!(!doc.status.success(), "{doc_out}");
    assert!(doc_out.contains("CONFLICT"), "{doc_out}");
    assert_symlink_and_target_intact("doctor");

    // Non-regular file (directory) at plist path also conflicts and is never removed.
    fs::remove_file(&plist).unwrap();
    fs::create_dir(&plist).unwrap();
    let dir_out = env.run_bin(
        &env.stable_silt(),
        &["setup", "--autostart", "on", "--yes"],
        fake_path,
    );
    assert!(!dir_out.status.success());
    assert!(
        String::from_utf8_lossy(&dir_out.stdout).contains("[autostart] CONFLICT"),
        "{}",
        String::from_utf8_lossy(&dir_out.stdout)
    );
    assert!(plist.is_dir());
}

#[tokio::test]
async fn setup_lock_prevents_concurrent_writes_detects_plan_drift_and_is_not_inherited_by_daemon() {
    use std::fs::OpenOptions;
    use std::io::{Read, Write};
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::sync::{Arc, Mutex};

    let env = IsolatedEnv::new("sbb1l");
    let mut guard = PidCleanupGuard::new();
    fs::create_dir_all(env.home.join(".codex")).unwrap();

    // 1. `--dry-run` and no-op runs do not acquire lock or create `<root>` / `run/setup.lock`.
    let dry = env.run_bin(&silt_bin(), &["setup", "--dry-run"], None);
    assert!(dry.status.success());
    assert!(
        !env.paths().root().exists(),
        "dry-run must not create data root or lock directory"
    );
    let noop_uninstall = env.run_bin(&silt_bin(), &["setup", "--uninstall", "--yes"], None);
    assert!(noop_uninstall.status.success());
    assert!(
        !env.paths().root().exists(),
        "no-op setup must not create data root or lock directory"
    );

    // 2. When `<root>/run/setup.lock` is held, mutating setup fails with zero writes,
    //    while `--dry-run` still succeeds.
    fs::create_dir_all(env.paths().run_dir()).unwrap();
    fs::set_permissions(env.paths().root(), fs::Permissions::from_mode(0o700)).unwrap();
    fs::set_permissions(env.paths().run_dir(), fs::Permissions::from_mode(0o700)).unwrap();
    let lock_path = env.paths().setup_lock();
    let held_lock = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&lock_path)
        .unwrap();
    held_lock.try_lock().expect("acquire test setup lock");

    let blocked = env.run_bin(&silt_bin(), &["setup", "--yes"], None);
    let blocked_stderr = String::from_utf8_lossy(&blocked.stderr);
    assert!(
        !blocked.status.success(),
        "setup must fail while lock is held"
    );
    assert!(
        blocked_stderr.contains("another `silt setup` is already running"),
        "{blocked_stderr}"
    );
    assert!(!env.programs_dir().exists(), "zero writes while locked");
    assert!(!env.stable_silt().exists(), "zero writes while locked");
    assert!(
        !env.home.join(".codex").join("config.toml").exists(),
        "zero writes while locked"
    );

    let dry_while_locked = env.run_bin(&silt_bin(), &["setup", "--dry-run"], None);
    assert!(
        dry_while_locked.status.success(),
        "dry-run must not contend on setup.lock"
    );
    drop(held_lock);

    // 3. Plan drift between confirmation prompt and lock acquisition aborts with zero writes.
    let mut master_raw: libc::c_int = -1;
    let mut slave_raw: libc::c_int = -1;
    #[allow(unsafe_code)]
    let rc = unsafe {
        libc::openpty(
            &raw mut master_raw,
            &raw mut slave_raw,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    assert_eq!(rc, 0, "openpty failed");
    #[allow(unsafe_code)]
    let master = unsafe { OwnedFd::from_raw_fd(master_raw) };
    #[allow(unsafe_code)]
    let slave = unsafe { OwnedFd::from_raw_fd(slave_raw) };
    #[allow(unsafe_code)]
    unsafe {
        let mut tio: libc::termios = std::mem::zeroed();
        if libc::tcgetattr(slave.as_raw_fd(), &raw mut tio) == 0 {
            tio.c_lflag &= !libc::ECHO;
            tio.c_oflag &= !libc::OPOST;
            let _ = libc::tcsetattr(slave.as_raw_fd(), libc::TCSANOW, &raw const tio);
        }
    }
    let slave_in = slave.try_clone().unwrap();
    let pty_child = Command::new(silt_bin())
        .args(["setup"])
        .env_clear()
        .env("HOME", &env.home)
        .stdin(Stdio::from(slave_in))
        .stdout(Stdio::from(slave))
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn interactive setup in pty");
    let reader_fd = master.try_clone().unwrap();
    let mut reader_file = fs::File::from(reader_fd);
    let mut master_writer = fs::File::from(master);
    let out_buf = Arc::new(Mutex::new(Vec::new()));
    let out_buf_clone = Arc::clone(&out_buf);
    let reader_thread = std::thread::spawn(move || {
        let mut chunk = [0u8; 4096];
        loop {
            match reader_file.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => out_buf_clone.lock().unwrap().extend_from_slice(&chunk[..n]),
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
                Err(_) => break,
            }
        }
    });

    let mode_deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let text = String::from_utf8_lossy(&out_buf.lock().unwrap()).into_owned();
        if text.contains("Select mode [1/2/3]") {
            break;
        }
        assert!(
            Instant::now() < mode_deadline,
            "timed out waiting for first-install access mode prompt; got:\n{text}"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    master_writer.write_all(b"1\n").unwrap();
    master_writer.flush().unwrap();

    let wait_deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let text = String::from_utf8_lossy(&out_buf.lock().unwrap()).into_owned();
        if text.contains("Apply these changes? [y/N]") {
            break;
        }
        assert!(
            Instant::now() < wait_deadline,
            "timed out waiting for setup confirmation prompt; got:\n{text}"
        );
        std::thread::sleep(Duration::from_millis(20));
    }

    // Mutate client config after setup planned but before user confirms.
    let codex_cfg = env.home.join(".codex").join("config.toml");
    let concurrent_cfg = "model = \"o3\"\n";
    fs::write(&codex_cfg, concurrent_cfg).unwrap();

    master_writer.write_all(b"y\n").unwrap();
    master_writer.flush().unwrap();

    let pty_out = pty_child.wait_with_output().unwrap();
    drop(master_writer);
    let _ = reader_thread.join();
    let pty_stderr = String::from_utf8_lossy(&pty_out.stderr);
    assert!(
        !pty_out.status.success(),
        "setup must fail when plan changed after confirmation"
    );
    assert!(
        pty_stderr.contains("setup plan changed after confirmation"),
        "{pty_stderr}"
    );
    assert!(!env.programs_dir().exists(), "zero writes on plan drift");
    assert!(!env.stable_silt().exists(), "zero writes on plan drift");
    assert_eq!(
        fs::read_to_string(&codex_cfg).unwrap(),
        concurrent_cfg,
        "concurrent config edit must be untouched"
    );

    // 4. Normal install + daemon-restarting update releases setup.lock cleanly and the
    //    restarted daemon does NOT inherit setup.lock, so another setup succeeds while daemon runs.
    let copies_dir = env.tmp.path().join("builds");
    fs::create_dir_all(&copies_dir).unwrap();
    let v1 = copies_dir.join("silt-v1");
    let v2 = copies_dir.join("silt-v2");
    let v3 = copies_dir.join("silt-v3");
    make_distinct_silt_copy(&v1, "silt.lock.v1");
    make_distinct_silt_copy(&v2, "silt.lock.v2");
    make_distinct_silt_copy(&v3, "silt.lock.v3");

    let out1 = env.run_bin(&v1, &["setup", "--yes"], None);
    assert!(
        out1.status.success(),
        "v1 install failed:\n{}\n{}",
        String::from_utf8_lossy(&out1.stdout),
        String::from_utf8_lossy(&out1.stderr)
    );
    assert!(
        lock_path.is_file(),
        "setup.lock must not be deleted after setup"
    );
    assert_eq!(mode_bits(&lock_path), 0o600);
    // Lock must be released once setup finishes.
    {
        let probe = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&lock_path)
            .unwrap();
        probe
            .try_lock()
            .expect("setup.lock must be released after v1 setup");
    }

    // Start daemon via v1 and update to v2 (which restarts memoryd while holding setup.lock).
    let mut v1_child = Command::new(env.stable_silt())
        .args(["daemon", "--detached"])
        .env_clear()
        .env("HOME", &env.home)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    guard.track(v1_child.id());

    let client = HumanClient::new(env.paths());
    let start_deadline = Instant::now() + Duration::from_secs(5);
    let h1 = loop {
        if let Ok(h) = client.hello().await {
            break h;
        }
        assert!(Instant::now() < start_deadline, "v1 daemon failed to start");
        tokio::time::sleep(Duration::from_millis(25)).await;
    };
    guard.track(h1.pid);

    let out2 = env.run_bin(&v2, &["setup", "--yes"], None);
    let _ = v1_child.wait();
    assert!(
        out2.status.success(),
        "v2 update failed:\n{}\n{}",
        String::from_utf8_lossy(&out2.stdout),
        String::from_utf8_lossy(&out2.stderr)
    );
    let h2 = client.hello().await.expect("v2 daemon reachable");
    guard.track(h2.pid);
    assert_ne!(h2.pid, h1.pid);

    // While v2 daemon is still alive, setup.lock must be free (not inherited by memoryd),
    // and running another update (v3) must succeed cleanly!
    {
        let probe = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&lock_path)
            .unwrap();
        probe
            .try_lock()
            .expect("restarted daemon must not inherit setup.lock");
    }
    let out3 = env.run_bin(&v3, &["setup", "--yes"], None);
    assert!(
        out3.status.success(),
        "v3 update while daemon running failed:\n{}\n{}",
        String::from_utf8_lossy(&out3.stdout),
        String::from_utf8_lossy(&out3.stderr)
    );
    let h3 = client.hello().await.expect("v3 daemon reachable");
    guard.track(h3.pid);
    assert_ne!(h3.pid, h2.pid);

    let _ = client.shutdown().await;
}
