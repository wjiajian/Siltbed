//! Hardened subprocess runner for `claude-code` and `codex` local reflection engines
//! (`docs/REFLECT_PLAN.md` §2.1, §10.4).

use std::ffi::OsString;
use std::fmt::Write as _;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
#[cfg(unix)]
use std::os::unix::process::CommandExt;

use siltbed_core::reflect::ReflectEngineKind;

use crate::config::LocalAgentConfig;
use crate::engine::ReflectCallControl;
use crate::error::ReflectError;
use crate::probe::{
    LeftoverCheckOutcome, ProgramFingerprint, check_leftover_session_files_cancellable,
    fingerprint_program,
};

/// Hard upper bound on a single reflection invocation (§10.4).
pub const MAX_RUN_DURATION: Duration = Duration::from_secs(180);

/// Hard upper bound on captured output bytes (1 MiB, §10.4).
pub const MAX_OUTPUT_BYTES: usize = 1024 * 1024;

const MINIMAL_PATH: &str = "/usr/bin:/bin:/opt/homebrew/bin:/usr/local/bin";
const POLL_INTERVAL: Duration = Duration::from_millis(5);
const READ_CHUNK_BYTES: usize = 8 * 1024;
const STDIN_CHUNK_BYTES: usize = 8 * 1024;
const STDIN_JOIN_CAP: Duration = Duration::from_millis(500);
#[cfg(unix)]
const PIPE_POLL_MS: libc::c_int = 10;

/// Maximum grace window to wait for stdout/stderr EOF after the direct child has exited and its
/// process group has been signalled. Bounds waiting when a descendant detached via `setsid()`
/// still holds a pipe descriptor open.
const PIPE_DRAIN_GRACE: Duration = Duration::from_secs(2);

/// Codex built-in tools and features disabled during background reflection (§2.1).
///
/// Historical conversations are untrusted input and may contain prompt injection; keeping any
/// shell, web, app/plugin connector, browser/computer control, hook, image, subagent, memory,
/// or automation feature enabled would let injected instructions act outside the sandbox.
/// All flags are hardcoded and never stripped on retry.
const CODEX_DISABLED_FEATURES: &[&str] = &[
    "shell_tool",
    "apps",
    "plugins",
    "remote_plugin",
    "browser_use",
    "browser_use_external",
    "computer_use",
    "hooks",
    "image_generation",
    "multi_agent",
    "view_image",
    "goals",
    "sleep_tool",
    "unified_exec",
    "tool_suggest",
    "code_mode_host",
];

/// Return `true` iff `name` matches the exact `WorkDirGuard` directory name `r-<16 lowercase hex>`.
pub fn is_reflect_run_dir_name(name: &str) -> bool {
    let Some(hex) = name.strip_prefix("r-") else {
        return false;
    };
    hex.len() == 16 && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Remove stale `r-<16hex>` work directories left behind inside `run_reflect_dir` after a crash.
///
/// Only removes regular (non-symlink) directories directly inside `run_reflect_dir` whose name
/// matches [`is_reflect_run_dir_name`]. Returns `(removed_count, failed_count)` without exposing
/// paths or contents; callers may log counts only.
pub fn cleanup_stale_run_dirs(run_reflect_dir: &Path) -> (usize, usize) {
    let Ok(meta) = fs::symlink_metadata(run_reflect_dir) else {
        return (0, 0);
    };
    if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
        return (0, 0);
    }
    let Ok(entries) = fs::read_dir(run_reflect_dir) else {
        return (0, 1);
    };
    let mut removed = 0usize;
    let mut failed = 0usize;
    for entry in entries {
        let Ok(entry) = entry else {
            failed += 1;
            continue;
        };
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !is_reflect_run_dir_name(name_str) {
            continue;
        }
        let Ok(ft) = entry.file_type() else {
            failed += 1;
            continue;
        };
        if ft.is_symlink() || !ft.is_dir() {
            continue;
        }
        match fs::remove_dir_all(entry.path()) {
            Ok(()) => removed += 1,
            Err(_) => failed += 1,
        }
    }
    (removed, failed)
}

/// Verify that `program` is an absolute path to an existing executable regular file.
pub fn check_program_executable(program: &Path) -> Result<(), ReflectError> {
    if !program.is_absolute() {
        return Err(ReflectError::ProgramMissing);
    }
    let meta = fs::metadata(program).map_err(|_| ReflectError::ProgramMissing)?;
    if !meta.is_file() {
        return Err(ReflectError::ProgramMissing);
    }
    #[cfg(unix)]
    if (meta.permissions().mode() & 0o111) == 0 {
        return Err(ReflectError::ProgramMissing);
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn run_claude_code(
    cfg: &LocalAgentConfig,
    run_reflect_dir: &Path,
    vendor_home: Option<&Path>,
    prompt: &str,
    schema: &serde_json::Value,
    deadline: Instant,
    control: &ReflectCallControl,
) -> Result<String, ReflectError> {
    let mut stop_guard = control.stopped_sending_guard();
    let cancel = control.cancel.as_ref();
    let leftover_cancel = control.leftover_cancel.as_deref();
    preflight(Path::new(&cfg.program), deadline, cancel)?;
    let schema_json = serde_json::to_string(schema).map_err(|_| ReflectError::BadOutput)?;

    let mut args: Vec<OsString> = vec![OsString::from("-p")];
    if let Some(model) = cfg.model.as_deref() {
        args.push(OsString::from("--model"));
        args.push(OsString::from(model));
    }
    args.extend([
        OsString::from("--tools"),
        OsString::from(""),
        OsString::from("--strict-mcp-config"),
        OsString::from("--setting-sources"),
        OsString::from(""),
        OsString::from("--no-session-persistence"),
        OsString::from("--output-format"),
        OsString::from("json"),
        OsString::from("--json-schema"),
        OsString::from(schema_json),
    ]);

    let started_at = SystemTime::now();
    let work = WorkDirGuard::create(run_reflect_dir)?;
    let target_run_dir = work.root.clone();

    let run_result = run_isolated_process(
        Path::new(&cfg.program),
        &args,
        &work,
        prompt,
        deadline,
        &control.cancel,
        control.expected_program,
    );
    drop(work);
    // Process group has exited or been killed and reaped: signal stopped sending BEFORE the
    // bounded leftover session scan so callers waiting on cancel never block behind it (§10.8).
    stop_guard.mark_stopped();

    if let Some(home) = vendor_home {
        let never_cancel = AtomicBool::new(false);
        let scan_cancel = leftover_cancel.unwrap_or(&never_cancel);
        match check_leftover_session_files_cancellable(
            ReflectEngineKind::ClaudeCode,
            home,
            &target_run_dir,
            started_at,
            scan_cancel,
        ) {
            LeftoverCheckOutcome::Clean => {}
            LeftoverCheckOutcome::Found => return Err(ReflectError::SessionLeftBehind),
            LeftoverCheckOutcome::Incomplete => {
                if scan_cancel.load(Ordering::SeqCst) {
                    return Err(ReflectError::Cancelled);
                }
                return Err(ReflectError::SessionCheckIncomplete);
            }
        }
    }

    let output = run_result?;
    if !output.status.success() {
        return Err(classify_failure(&output.stdout, &output.stderr));
    }

    extract_claude_structured_output(&output.stdout, &output.stderr)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn run_codex(
    cfg: &LocalAgentConfig,
    run_reflect_dir: &Path,
    vendor_home: Option<&Path>,
    prompt: &str,
    schema: &serde_json::Value,
    deadline: Instant,
    control: &ReflectCallControl,
) -> Result<String, ReflectError> {
    let mut stop_guard = control.stopped_sending_guard();
    let cancel = control.cancel.as_ref();
    let leftover_cancel = control.leftover_cancel.as_deref();
    preflight(Path::new(&cfg.program), deadline, cancel)?;
    let schema_bytes = serde_json::to_vec(schema).map_err(|_| ReflectError::BadOutput)?;

    let started_at = SystemTime::now();
    let work = WorkDirGuard::create(run_reflect_dir)?;
    let target_run_dir = work.root.clone();
    let schema_path = work.root.join("schema.json");
    let output_path = work.root.join("output.json");
    write_private_file(&schema_path, &schema_bytes)?;

    let mut args: Vec<OsString> = vec![
        OsString::from("exec"),
        OsString::from("--ephemeral"),
        OsString::from("--ignore-user-config"),
        OsString::from("--ignore-rules"),
        OsString::from("--skip-git-repo-check"),
        OsString::from("-s"),
        OsString::from("read-only"),
        OsString::from("--web-search"),
        OsString::from("disabled"),
        OsString::from("--no-subagents"),
        OsString::from("--no-read-memories"),
    ];
    for feature in CODEX_DISABLED_FEATURES {
        args.push(OsString::from("--disable"));
        args.push(OsString::from(*feature));
    }
    if let Some(model) = cfg.model.as_deref() {
        args.push(OsString::from("--model"));
        args.push(OsString::from(model));
    }
    args.extend([
        OsString::from("--output-schema"),
        schema_path.as_os_str().to_os_string(),
        OsString::from("-o"),
        output_path.as_os_str().to_os_string(),
        OsString::from("-"),
    ]);

    let run_result = run_isolated_process(
        Path::new(&cfg.program),
        &args,
        &work,
        prompt,
        deadline,
        &control.cancel,
        control.expected_program,
    );
    let parsed_output = match run_result {
        Ok(output) if output.status.success() => read_bounded_regular_json_file(&output_path),
        Ok(output) => Err(classify_failure(&output.stdout, &output.stderr)),
        Err(err) => Err(err),
    };
    drop(work);
    // Process group has exited or been killed and reaped: signal stopped sending BEFORE the
    // bounded leftover session scan so callers waiting on cancel never block behind it (§10.8).
    stop_guard.mark_stopped();

    if let Some(home) = vendor_home {
        let never_cancel = AtomicBool::new(false);
        let scan_cancel = leftover_cancel.unwrap_or(&never_cancel);
        match check_leftover_session_files_cancellable(
            ReflectEngineKind::Codex,
            home,
            &target_run_dir,
            started_at,
            scan_cancel,
        ) {
            LeftoverCheckOutcome::Clean => {}
            LeftoverCheckOutcome::Found => return Err(ReflectError::SessionLeftBehind),
            LeftoverCheckOutcome::Incomplete => {
                if scan_cancel.load(Ordering::SeqCst) {
                    return Err(ReflectError::Cancelled);
                }
                return Err(ReflectError::SessionCheckIncomplete);
            }
        }
    }

    parsed_output
}

fn preflight(program: &Path, deadline: Instant, cancel: &AtomicBool) -> Result<(), ReflectError> {
    if cancel.load(Ordering::SeqCst) {
        return Err(ReflectError::Cancelled);
    }
    if Instant::now() >= deadline {
        return Err(ReflectError::Timeout);
    }
    check_program_executable(program)
}

struct WorkDirGuard {
    root: PathBuf,
    cwd: PathBuf,
    tmp: PathBuf,
}

impl WorkDirGuard {
    fn create(parent: &Path) -> Result<Self, ReflectError> {
        ensure_private_parent(parent)?;
        for _ in 0..16 {
            let suffix = random_hex_16()?;
            let root = parent.join(format!("r-{suffix}"));
            let mut builder = fs::DirBuilder::new();
            #[cfg(unix)]
            builder.mode(0o700);
            match builder.create(&root) {
                Ok(()) => {
                    #[cfg(unix)]
                    let _ = fs::set_permissions(&root, fs::Permissions::from_mode(0o700));
                    let cwd = root.join("cwd");
                    let tmp = root.join("tmp");
                    let guard = Self { root, cwd, tmp };
                    create_private_subdir(&guard.cwd)?;
                    create_private_subdir(&guard.tmp)?;
                    return Ok(guard);
                }
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
                Err(_) => return Err(ReflectError::ExitFailed),
            }
        }
        Err(ReflectError::ExitFailed)
    }
}

impl Drop for WorkDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn ensure_private_parent(dir: &Path) -> Result<(), ReflectError> {
    match fs::symlink_metadata(dir) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            let mut builder = fs::DirBuilder::new();
            builder.recursive(true);
            #[cfg(unix)]
            builder.mode(0o700);
            builder.create(dir).map_err(|_| ReflectError::ExitFailed)?;
            #[cfg(unix)]
            fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
                .map_err(|_| ReflectError::ExitFailed)?;
            Ok(())
        }
        Err(_) => Err(ReflectError::ExitFailed),
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                return Err(ReflectError::ExitFailed);
            }
            #[cfg(unix)]
            {
                let mode = meta.permissions().mode() & 0o777;
                if (mode & 0o077) != 0 {
                    fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
                        .map_err(|_| ReflectError::ExitFailed)?;
                }
            }
            Ok(())
        }
    }
}

fn create_private_subdir(dir: &Path) -> Result<(), ReflectError> {
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    builder.mode(0o700);
    builder.create(dir).map_err(|_| ReflectError::ExitFailed)?;
    #[cfg(unix)]
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
        .map_err(|_| ReflectError::ExitFailed)?;
    Ok(())
}

fn write_private_file(path: &Path, bytes: &[u8]) -> Result<(), ReflectError> {
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    opts.mode(0o600);
    let mut file = opts.open(path).map_err(|_| ReflectError::ExitFailed)?;
    file.write_all(bytes)
        .map_err(|_| ReflectError::ExitFailed)?;
    Ok(())
}

fn read_bounded_regular_json_file(path: &Path) -> Result<String, ReflectError> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    opts.custom_flags(libc::O_NOFOLLOW);
    let file = opts.open(path).map_err(|_| ReflectError::BadOutput)?;
    let meta = file.metadata().map_err(|_| ReflectError::BadOutput)?;
    if !meta.file_type().is_file() || meta.len() > MAX_OUTPUT_BYTES as u64 {
        return Err(ReflectError::BadOutput);
    }
    let mut buf = Vec::new();
    file.take((MAX_OUTPUT_BYTES as u64).saturating_add(1))
        .read_to_end(&mut buf)
        .map_err(|_| ReflectError::BadOutput)?;
    if buf.len() > MAX_OUTPUT_BYTES {
        return Err(ReflectError::BadOutput);
    }
    let text = String::from_utf8(buf).map_err(|_| ReflectError::BadOutput)?;
    serde_json::from_str::<serde_json::Value>(&text).map_err(|_| ReflectError::BadOutput)?;
    Ok(text)
}

fn random_hex_16() -> Result<String, ReflectError> {
    let mut bytes = [0u8; 8];
    getrandom::fill(&mut bytes).map_err(|_| ReflectError::ExitFailed)?;
    let mut out = String::with_capacity(16);
    for b in bytes {
        let _ = write!(&mut out, "{b:02x}");
    }
    Ok(out)
}

struct ProcessOutput {
    status: ExitStatus,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

#[cfg(test)]
static TEST_KILLPG_AFTER_REAP: AtomicUsize = AtomicUsize::new(0);
#[cfg(test)]
static TEST_KILLPG_BEFORE_REAP: AtomicUsize = AtomicUsize::new(0);

#[cfg(all(unix, target_os = "linux"))]
#[allow(unsafe_code)]
fn siginfo_pid(info: &libc::siginfo_t) -> libc::pid_t {
    // SAFETY: `info` was populated by `waitid` (zero-initialized prior to call).
    unsafe { info.si_pid() }
}

#[cfg(all(unix, not(target_os = "linux")))]
fn siginfo_pid(info: &libc::siginfo_t) -> libc::pid_t {
    info.si_pid
}

struct ChildProcessGroup {
    child: Child,
    #[cfg(unix)]
    pgid: libc::pid_t,
    group_killed: bool,
    reaped: bool,
    #[cfg(test)]
    kill_calls: usize,
}

impl ChildProcessGroup {
    fn new(child: Child) -> Self {
        #[cfg(unix)]
        let pgid = i32::try_from(child.id()).unwrap_or(0);
        Self {
            child,
            #[cfg(unix)]
            pgid,
            group_killed: false,
            reaped: false,
            #[cfg(test)]
            kill_calls: 0,
        }
    }

    /// Check whether the direct child has exited WITHOUT reaping it so its PID/PGID stay pinned
    /// by the kernel until [`Self::finish_exited`] kills the process group once and reaps it.
    #[cfg(unix)]
    fn peek_exited(&self) -> io::Result<bool> {
        if self.reaped {
            return Ok(true);
        }
        #[allow(unsafe_code)]
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        #[allow(unsafe_code)]
        let rc = unsafe {
            // SAFETY: `info` is a valid zero-initialized `siginfo_t`. `WEXITED | WNOWAIT | WNOHANG`
            // observes child exit without reaping it so the PGID cannot be recycled before we
            // signal the process group.
            libc::waitid(
                libc::P_PID,
                self.child.id() as libc::id_t,
                &raw mut info,
                libc::WEXITED | libc::WNOWAIT | libc::WNOHANG,
            )
        };
        if rc == -1 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                return Ok(false);
            }
            return Err(err);
        }
        Ok(siginfo_pid(&info) != 0)
    }

    /// Signal the dedicated process group at most once, strictly before reaping the child.
    fn kill_group_once(&mut self) {
        if self.reaped || self.group_killed {
            return;
        }
        self.group_killed = true;
        #[cfg(test)]
        {
            self.kill_calls += 1;
            if self.reaped {
                TEST_KILLPG_AFTER_REAP.fetch_add(1, Ordering::SeqCst);
            } else {
                TEST_KILLPG_BEFORE_REAP.fetch_add(1, Ordering::SeqCst);
            }
        }
        #[cfg(unix)]
        if self.pgid > 0 {
            #[allow(unsafe_code)]
            unsafe {
                // SAFETY: `!self.reaped` guarantees the direct child is still un-reaped (either
                // running or zombie), so POSIX pins its PID and PGID against recycling.
                let _ = libc::killpg(self.pgid, libc::SIGKILL);
            }
        }
        #[cfg(not(unix))]
        let _ = &self.child;
    }

    /// Clean up any lingering descendants in the process group while the PGID is still pinned,
    /// then reap the exited direct child.
    fn finish_exited(&mut self) -> io::Result<ExitStatus> {
        self.kill_group_once();
        let status = self.child.wait()?;
        self.reaped = true;
        Ok(status)
    }

    /// Terminate a running process group (if not already reaped) and reap the direct child.
    fn terminate_and_wait(&mut self) {
        if self.reaped {
            return;
        }
        self.kill_group_once();
        let _ = self.child.kill();
        let _ = self.child.wait();
        self.reaped = true;
    }
}

impl Drop for ChildProcessGroup {
    fn drop(&mut self) {
        self.terminate_and_wait();
    }
}

#[cfg(test)]
type BeforeSpawnHook = Box<dyn FnOnce(&Path)>;

#[cfg(test)]
thread_local! {
    static TEST_BEFORE_SPAWN_HOOK: std::cell::RefCell<Option<BeforeSpawnHook>> =
        std::cell::RefCell::new(None);
    static TEST_AFTER_SPAWN_HOOK: std::cell::RefCell<Option<BeforeSpawnHook>> =
        std::cell::RefCell::new(None);
    static TEST_SPAWN_COUNT: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
fn run_test_before_spawn_hook(program: &Path) {
    let hook = TEST_BEFORE_SPAWN_HOOK.with(|cell| cell.borrow_mut().take());
    if let Some(hook) = hook {
        hook(program);
    }
}

#[cfg(test)]
fn run_test_after_spawn_hook(program: &Path) {
    let hook = TEST_AFTER_SPAWN_HOOK.with(|cell| cell.borrow_mut().take());
    if let Some(hook) = hook {
        hook(program);
    }
}

#[cfg(unix)]
#[must_use]
fn set_fd_nonblocking(fd: std::os::fd::RawFd) -> bool {
    #[allow(unsafe_code)]
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags == -1 {
        return false;
    }
    #[allow(unsafe_code)]
    let rc = unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) };
    rc != -1
}

struct StdinWriterGuard {
    stop: Arc<AtomicBool>,
    done_rx: mpsc::Receiver<()>,
    handle: Option<thread::JoinHandle<()>>,
}

impl StdinWriterGuard {
    fn stop_and_wait(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let Some(handle) = self.handle.take() else {
            return;
        };
        if matches!(
            self.done_rx.recv_timeout(STDIN_JOIN_CAP),
            Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected)
        ) {
            let _ = handle.join();
        }
    }
}

impl Drop for StdinWriterGuard {
    fn drop(&mut self) {
        self.stop_and_wait();
    }
}

struct ReaderStopGuard {
    stop: Arc<AtomicBool>,
}

impl Drop for ReaderStopGuard {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

fn spawn_cancellable_stdin_writer(
    pipe: Option<std::process::ChildStdin>,
    prompt_bytes: Vec<u8>,
    cancel: Arc<AtomicBool>,
    deadline: Instant,
) -> StdinWriterGuard {
    let stop = Arc::new(AtomicBool::new(false));
    let (done_tx, done_rx) = mpsc::sync_channel(1);
    let Some(mut pipe) = pipe else {
        let _ = done_tx.send(());
        return StdinWriterGuard {
            stop,
            done_rx,
            handle: None,
        };
    };
    let stop_bg = Arc::clone(&stop);
    let handle = thread::Builder::new()
        .name("reflect-stdin".into())
        .spawn(move || {
            write_stdin_cancellable(&mut pipe, &prompt_bytes, &cancel, &stop_bg, deadline);
            drop(pipe);
            let _ = done_tx.send(());
        })
        .ok();
    StdinWriterGuard {
        stop,
        done_rx,
        handle,
    }
}

fn write_stdin_cancellable(
    pipe: &mut std::process::ChildStdin,
    prompt_bytes: &[u8],
    cancel: &AtomicBool,
    stop: &AtomicBool,
    deadline: Instant,
) {
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;
        let fd = pipe.as_raw_fd();
        // A blocking write could outlive cancellation: write nothing rather than risk it (§10.8).
        if !set_fd_nonblocking(fd) {
            return;
        }

        let mut offset = 0usize;
        while offset < prompt_bytes.len() {
            if cancel.load(Ordering::SeqCst)
                || stop.load(Ordering::SeqCst)
                || Instant::now() >= deadline
            {
                break;
            }
            let end = (offset + STDIN_CHUNK_BYTES).min(prompt_bytes.len());
            match pipe.write(&prompt_bytes[offset..end]) {
                Ok(0) => break,
                Ok(n) => {
                    offset += n;
                }
                Err(ref err) if err.kind() == io::ErrorKind::Interrupted => {}
                Err(ref err) if err.kind() == io::ErrorKind::WouldBlock => {
                    let mut pfd = libc::pollfd {
                        fd,
                        events: libc::POLLOUT,
                        revents: 0,
                    };
                    #[allow(unsafe_code)]
                    let rc = unsafe { libc::poll(&raw mut pfd, 1, PIPE_POLL_MS) };
                    if rc < 0 {
                        let io_err = io::Error::last_os_error();
                        if io_err.kind() != io::ErrorKind::Interrupted {
                            break;
                        }
                    } else if rc > 0
                        && (pfd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL)) != 0
                    {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
    }
    #[cfg(not(unix))]
    {
        let mut offset = 0usize;
        while offset < prompt_bytes.len() {
            if cancel.load(Ordering::SeqCst)
                || stop.load(Ordering::SeqCst)
                || Instant::now() >= deadline
            {
                break;
            }
            let end = (offset + STDIN_CHUNK_BYTES).min(prompt_bytes.len());
            match pipe.write(&prompt_bytes[offset..end]) {
                Ok(0) | Err(_) => break,
                Ok(n) => offset += n,
            }
        }
    }
}

#[allow(clippy::too_many_lines)]
fn run_isolated_process(
    program: &Path,
    args: &[OsString],
    work: &WorkDirGuard,
    prompt: &str,
    deadline: Instant,
    cancel: &Arc<AtomicBool>,
    expected_program: Option<ProgramFingerprint>,
) -> Result<ProcessOutput, ReflectError> {
    let now = Instant::now();
    let effective_deadline = deadline.min(now + MAX_RUN_DURATION);
    if now >= effective_deadline {
        return Err(ReflectError::Timeout);
    }

    if let Some(expected) = expected_program {
        match fingerprint_program(program) {
            Ok(cur) if cur == expected => {}
            Ok(_) => return Err(ReflectError::ProgramChanged),
            Err(err) => return Err(err),
        }
    }

    #[cfg(test)]
    run_test_before_spawn_hook(program);

    // Final pre-spawn cancellation check immediately before `cmd.spawn()` (§10.8).
    if cancel.load(Ordering::SeqCst) {
        return Err(ReflectError::Cancelled);
    }

    let mut cmd = Command::new(program);
    cmd.args(args)
        .current_dir(&work.cwd)
        .env_clear()
        .env("PATH", MINIMAL_PATH)
        .env("TMPDIR", &work.tmp)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    for key in ["HOME", "USER", "LANG"] {
        if let Some(val) = std::env::var_os(key) {
            cmd.env(key, val);
        }
    }

    #[cfg(unix)]
    #[allow(unsafe_code)]
    unsafe {
        // SAFETY: `libc::setsid()` is POSIX async-signal-safe and creates a new session and
        // process group whose PGID equals the child's PID, detaching from any controlling TTY.
        cmd.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }

    let mut child = cmd.spawn().map_err(|err| match err.kind() {
        io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied => ReflectError::ProgramMissing,
        _ => ReflectError::ExitFailed,
    })?;
    #[cfg(test)]
    TEST_SPAWN_COUNT.with(|c| c.set(c.get() + 1));

    let mut stdin = child.stdin.take();
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let mut group = ChildProcessGroup::new(child);

    #[cfg(test)]
    run_test_after_spawn_hook(program);

    // Re-check cancel right after `spawn()` and before writing a single byte to stdin (§10.8).
    if cancel.load(Ordering::SeqCst) {
        drop(stdin);
        group.terminate_and_wait();
        return Err(ReflectError::Cancelled);
    }

    // Re-check program fingerprint AFTER `spawn()` succeeds and BEFORE writing a single byte of
    // prompt text to stdin (§10.8): if the binary was swapped in the TOCTOU window between the
    // pre-spawn check and `spawn()`, close stdin without writing, kill the process group, and
    // return `ProgramChanged` so the caller re-runs the sample probe before sending any user text.
    if let Some(expected) = expected_program {
        match fingerprint_program(program) {
            Ok(cur) if cur == expected => {}
            Ok(_) => {
                drop(stdin);
                group.terminate_and_wait();
                return Err(ReflectError::ProgramChanged);
            }
            Err(err) => {
                drop(stdin);
                group.terminate_and_wait();
                return Err(err);
            }
        }
    }

    // Final check right before handing prompt bytes to the stdin writer thread (§10.8).
    if cancel.load(Ordering::SeqCst) {
        drop(stdin);
        group.terminate_and_wait();
        return Err(ReflectError::Cancelled);
    }

    // Cancellable non-blocking stdin writer and bounded non-blocking stdout/stderr readers.
    // `stdin_guard` MUST finish before `run_isolated_process` returns so no bytes can ever be
    // written after the caller's "stopped sending" signal fires (§10.8).
    let total_bytes = Arc::new(AtomicUsize::new(0));
    let overflow = Arc::new(AtomicBool::new(false));
    let reader_stop = Arc::new(AtomicBool::new(false));
    let _reader_stop_guard = ReaderStopGuard {
        stop: Arc::clone(&reader_stop),
    };
    let stdout_rx = spawn_bounded_reader(
        stdout,
        Arc::clone(&total_bytes),
        Arc::clone(&overflow),
        Arc::clone(cancel),
        Arc::clone(&reader_stop),
        effective_deadline,
    );
    let stderr_rx = spawn_bounded_reader(
        stderr,
        Arc::clone(&total_bytes),
        Arc::clone(&overflow),
        Arc::clone(cancel),
        Arc::clone(&reader_stop),
        effective_deadline,
    );

    let prompt_bytes = prompt.as_bytes().to_vec();
    let mut stdin_guard = spawn_cancellable_stdin_writer(
        stdin.take(),
        prompt_bytes,
        Arc::clone(cancel),
        effective_deadline,
    );

    let status = loop {
        if cancel.load(Ordering::SeqCst) {
            stdin_guard.stop_and_wait();
            group.terminate_and_wait();
            return Err(ReflectError::Cancelled);
        }
        if Instant::now() >= effective_deadline {
            stdin_guard.stop_and_wait();
            group.terminate_and_wait();
            return Err(ReflectError::Timeout);
        }
        if overflow.load(Ordering::SeqCst) {
            stdin_guard.stop_and_wait();
            group.terminate_and_wait();
            return Err(ReflectError::BadOutput);
        }

        #[cfg(unix)]
        {
            let Ok(exited) = group.peek_exited() else {
                stdin_guard.stop_and_wait();
                group.terminate_and_wait();
                return Err(ReflectError::ExitFailed);
            };
            if exited {
                let Ok(status) = group.finish_exited() else {
                    stdin_guard.stop_and_wait();
                    group.terminate_and_wait();
                    return Err(ReflectError::ExitFailed);
                };
                break status;
            }
        }

        #[cfg(not(unix))]
        match group.child.try_wait() {
            Ok(Some(status)) => {
                group.reaped = true;
                break status;
            }
            Ok(None) => {}
            Err(_) => {
                stdin_guard.stop_and_wait();
                group.terminate_and_wait();
                return Err(ReflectError::ExitFailed);
            }
        }

        thread::sleep(POLL_INTERVAL);
    };

    // Main child has exited and its process group is terminated: stop stdin writer immediately
    // so no detached grandchild holding fd 0 can keep receiving bytes (§10.8).
    stdin_guard.stop_and_wait();

    let drain_deadline = effective_deadline.min(Instant::now() + PIPE_DRAIN_GRACE);
    let (stdout_buf, stderr_buf) =
        drain_pipes_bounded(&stdout_rx, &stderr_rx, drain_deadline, cancel, &overflow)?;

    Ok(ProcessOutput {
        status,
        stdout: stdout_buf,
        stderr: stderr_buf,
    })
}

fn drain_pipes_bounded(
    stdout_rx: &mpsc::Receiver<Vec<u8>>,
    stderr_rx: &mpsc::Receiver<Vec<u8>>,
    drain_deadline: Instant,
    cancel: &AtomicBool,
    overflow: &AtomicBool,
) -> Result<(Vec<u8>, Vec<u8>), ReflectError> {
    let mut stdout_buf: Option<Vec<u8>> = None;
    let mut stderr_buf: Option<Vec<u8>> = None;

    loop {
        if cancel.load(Ordering::SeqCst) {
            return Err(ReflectError::Cancelled);
        }
        if overflow.load(Ordering::SeqCst) {
            return Err(ReflectError::BadOutput);
        }
        if stdout_buf.is_none() {
            match stdout_rx.try_recv() {
                Ok(buf) => stdout_buf = Some(buf),
                Err(mpsc::TryRecvError::Disconnected) => stdout_buf = Some(Vec::new()),
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }
        if stderr_buf.is_none() {
            match stderr_rx.try_recv() {
                Ok(buf) => stderr_buf = Some(buf),
                Err(mpsc::TryRecvError::Disconnected) => stderr_buf = Some(Vec::new()),
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }
        if let (Some(out), Some(err)) = (&stdout_buf, &stderr_buf) {
            let _ = (out, err);
            break;
        }
        let Some(remaining) = drain_deadline.checked_duration_since(Instant::now()) else {
            return Err(ReflectError::Timeout);
        };
        if remaining.is_zero() {
            return Err(ReflectError::Timeout);
        }
        thread::sleep(POLL_INTERVAL.min(remaining));
    }

    if overflow.load(Ordering::SeqCst) {
        return Err(ReflectError::BadOutput);
    }

    Ok((
        stdout_buf.unwrap_or_default(),
        stderr_buf.unwrap_or_default(),
    ))
}

#[cfg(unix)]
fn spawn_bounded_reader<R: Read + std::os::fd::AsRawFd + Send + 'static>(
    pipe: Option<R>,
    total_bytes: Arc<AtomicUsize>,
    overflow: Arc<AtomicBool>,
    cancel: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    deadline: Instant,
) -> mpsc::Receiver<Vec<u8>> {
    let (tx, rx) = mpsc::sync_channel(1);
    thread::spawn(move || {
        let Some(mut reader) = pipe else {
            let _ = tx.send(Vec::new());
            return;
        };
        let fd = reader.as_raw_fd();
        if !set_fd_nonblocking(fd) {
            let _ = tx.send(Vec::new());
            return;
        }

        let mut out = Vec::new();
        let mut chunk = [0u8; READ_CHUNK_BYTES];
        loop {
            if stop.load(Ordering::SeqCst)
                || cancel.load(Ordering::SeqCst)
                || Instant::now() >= deadline
            {
                break;
            }
            match reader.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => {
                    let prev = total_bytes.fetch_add(n, Ordering::SeqCst);
                    if prev.saturating_add(n) > MAX_OUTPUT_BYTES {
                        overflow.store(true, Ordering::SeqCst);
                        break;
                    }
                    out.extend_from_slice(&chunk[..n]);
                }
                Err(ref err) if err.kind() == io::ErrorKind::Interrupted => {}
                Err(ref err) if err.kind() == io::ErrorKind::WouldBlock => {
                    let mut pfd = libc::pollfd {
                        fd,
                        events: libc::POLLIN,
                        revents: 0,
                    };
                    #[allow(unsafe_code)]
                    let rc = unsafe { libc::poll(&raw mut pfd, 1, PIPE_POLL_MS) };
                    if rc < 0 {
                        let io_err = io::Error::last_os_error();
                        if io_err.kind() != io::ErrorKind::Interrupted {
                            break;
                        }
                    } else if rc > 0 && (pfd.revents & (libc::POLLERR | libc::POLLNVAL)) != 0 {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
        drop(reader);
        let _ = tx.send(out);
    });
    rx
}

#[cfg(not(unix))]
fn spawn_bounded_reader<R: Read + Send + 'static>(
    pipe: Option<R>,
    total_bytes: Arc<AtomicUsize>,
    overflow: Arc<AtomicBool>,
    cancel: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    deadline: Instant,
) -> mpsc::Receiver<Vec<u8>> {
    let (tx, rx) = mpsc::sync_channel(1);
    thread::spawn(move || {
        let Some(mut reader) = pipe else {
            let _ = tx.send(Vec::new());
            return;
        };
        let mut out = Vec::new();
        let mut chunk = [0u8; READ_CHUNK_BYTES];
        loop {
            if stop.load(Ordering::SeqCst)
                || cancel.load(Ordering::SeqCst)
                || Instant::now() >= deadline
            {
                break;
            }
            match reader.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    let prev = total_bytes.fetch_add(n, Ordering::SeqCst);
                    if prev.saturating_add(n) > MAX_OUTPUT_BYTES {
                        overflow.store(true, Ordering::SeqCst);
                        break;
                    }
                    out.extend_from_slice(&chunk[..n]);
                }
            }
        }
        drop(reader);
        let _ = tx.send(out);
    });
    rx
}

fn extract_claude_structured_output(stdout: &[u8], stderr: &[u8]) -> Result<String, ReflectError> {
    let Ok(val) = serde_json::from_slice::<serde_json::Value>(stdout) else {
        return Err(ReflectError::BadOutput);
    };
    if let Some(structured) = val.get("structured_output")
        && !structured.is_null()
    {
        return serde_json::to_string(structured).map_err(|_| ReflectError::BadOutput);
    }
    if val.get("is_error").and_then(serde_json::Value::as_bool) == Some(true) {
        return Err(classify_failure(stdout, stderr));
    }
    Err(ReflectError::BadOutput)
}

fn is_unsupported_flag_stderr(stderr: &[u8]) -> bool {
    const UNSUPPORTED_FLAG_MARKERS: &[&str] = &[
        "unknown feature flag",
        "unexpected argument",
        "unknown option",
        "unrecognized option",
        "unknown flag",
    ];
    let stderr_lower = String::from_utf8_lossy(stderr).to_ascii_lowercase();
    UNSUPPORTED_FLAG_MARKERS
        .iter()
        .any(|m| stderr_lower.contains(m))
}

fn classify_failure(stdout: &[u8], stderr: &[u8]) -> ReflectError {
    const AUTH_MARKERS: &[&str] = &[
        "not logged in",
        "please log in",
        "please login",
        "login required",
        "authentication required",
        "not authenticated",
        "invalid api key",
        "invalid_api_key",
        "unauthorized",
        "claude login",
        "codex login",
        "expired token",
        "status 401",
        "http 401",
    ];
    const RATE_LIMIT_MARKERS: &[&str] = &[
        "rate limit",
        "rate_limit",
        "too many requests",
        "quota exceeded",
        "usage limit",
        "hit your limit",
        "status 429",
        "http 429",
    ];

    if is_unsupported_flag_stderr(stderr) {
        return ReflectError::ProgramUnsupported;
    }

    let combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(stderr),
        String::from_utf8_lossy(stdout)
    )
    .to_ascii_lowercase();

    if AUTH_MARKERS.iter().any(|m| combined.contains(m)) {
        return ReflectError::NotLoggedIn;
    }

    if RATE_LIMIT_MARKERS.iter().any(|m| combined.contains(m)) {
        return ReflectError::RateLimited;
    }

    ReflectError::ExitFailed
}

#[cfg(all(test, unix))]
mod tests {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::sync::atomic::Ordering;
    use std::thread;

    use super::*;
    use crate::config::ReflectEngineConfig;
    use crate::engine::{ConfiguredReflectEngine, ReflectEngine, ReflectRuntimePaths};
    use crate::prompt::reflect_output_schema;

    fn write_fake_script(dir: &Path, name: &str, body: &str) -> PathBuf {
        let path = dir.join(name);
        fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        path
    }

    fn runtime_in(root: &Path) -> ReflectRuntimePaths {
        ReflectRuntimePaths {
            run_reflect_dir: root.join("run/reflect"),
            secrets_dir: root.join("secrets"),
            vendor_homes: crate::probe::ReflectVendorHomes::default(),
        }
    }

    fn read_nul_args(path: &Path) -> Vec<String> {
        let raw = fs::read(path).unwrap();
        let mut parts: Vec<String> = raw
            .split(|&b| b == 0)
            .map(|chunk| String::from_utf8(chunk.to_vec()).unwrap())
            .collect();
        if parts.last().is_some_and(String::is_empty) {
            parts.pop();
        }
        parts
    }

    #[test]
    fn claude_code_passes_hardcoded_flags_stdin_isolated_env_empty_cwd_and_cleans_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let record_dir = tmp.path().join("rec");
        fs::create_dir_all(&record_dir).unwrap();

        let script = write_fake_script(
            tmp.path(),
            "fake-claude",
            &format!(
                r#"
printf '%s\0' "$@" > "{rec}/args.nul"
cat > "{rec}/stdin.txt"
env > "{rec}/env.txt"
pwd > "{rec}/pwd.txt"
ls -A > "{rec}/ls.txt"
ls -ld . .. > "{rec}/perms.txt"
printf '%s\n' '{{"structured_output":{{"items":[]}}}}'
"#,
                rec = record_dir.display()
            ),
        );

        let engine = ConfiguredReflectEngine::new(
            ReflectEngineConfig::ClaudeCode(LocalAgentConfig {
                engine_name: "claude".into(),
                program: script.to_string_lossy().into_owned(),
                model: Some("sonnet".into()),
            }),
            runtime_in(tmp.path()),
        );

        let prompt = "PROMPT_SECRET_CONTENT_CHECK";
        let schema = reflect_output_schema();
        let expected_schema_json = serde_json::to_string(&schema).unwrap();
        let out = engine
            .complete(prompt, &schema, Instant::now() + Duration::from_secs(10))
            .unwrap();
        assert_eq!(out, r#"{"items":[]}"#);

        let actual_args = read_nul_args(&record_dir.join("args.nul"));
        let expected_args = vec![
            "-p".to_owned(),
            "--model".to_owned(),
            "sonnet".to_owned(),
            "--tools".to_owned(),
            String::new(),
            "--strict-mcp-config".to_owned(),
            "--setting-sources".to_owned(),
            String::new(),
            "--no-session-persistence".to_owned(),
            "--output-format".to_owned(),
            "json".to_owned(),
            "--json-schema".to_owned(),
            expected_schema_json,
        ];
        assert_eq!(actual_args, expected_args);
        assert!(actual_args.iter().all(|a| !a.contains(prompt)));

        assert_eq!(
            fs::read_to_string(record_dir.join("stdin.txt")).unwrap(),
            prompt
        );

        assert_eq!(fs::read_to_string(record_dir.join("ls.txt")).unwrap(), "");
        let pwd = fs::read_to_string(record_dir.join("pwd.txt")).unwrap();
        assert!(pwd.trim().ends_with("/cwd"));
        let perms = fs::read_to_string(record_dir.join("perms.txt")).unwrap();
        for line in perms.lines() {
            assert!(
                line.starts_with("drwx------"),
                "work dir and cwd must be 0700, got: {line}"
            );
        }

        let env_txt = fs::read_to_string(record_dir.join("env.txt")).unwrap();
        assert!(!env_txt.contains(prompt));
        assert!(!env_txt.contains("HTTP_PROXY="));
        assert!(!env_txt.contains("HTTPS_PROXY="));
        assert!(!env_txt.contains("ANTHROPIC_API_KEY="));
        assert!(env_txt.contains("PATH=/usr/bin:/bin:/opt/homebrew/bin:/usr/local/bin"));
        assert!(env_txt.contains("TMPDIR="));

        let leftover: Vec<_> = fs::read_dir(tmp.path().join("run/reflect"))
            .unwrap()
            .collect();
        assert_eq!(leftover.len(), 0);
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn codex_passes_hardcoded_flags_writes_schema_and_reads_output_file_and_cleans_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let record_dir = tmp.path().join("rec");
        fs::create_dir_all(&record_dir).unwrap();

        let script = write_fake_script(
            tmp.path(),
            "fake-codex",
            &format!(
                r#"
printf '%s\0' "$@" > "{rec}/args.nul"
cat > "{rec}/stdin.txt"
ls -A > "{rec}/ls.txt"
OUT=""
SCH=""
while [ $# -gt 0 ]; do
  case "$1" in
    -o) OUT="$2"; shift 2 ;;
    --output-schema) SCH="$2"; shift 2 ;;
    *) shift ;;
  esac
done
printf '%s' "$SCH" > "{rec}/schema_path.txt"
printf '%s' "$OUT" > "{rec}/output_path.txt"
cp "$SCH" "{rec}/schema.json"
printf '%s' '{{"items":[]}}' > "$OUT"
"#,
                rec = record_dir.display()
            ),
        );

        let engine = ConfiguredReflectEngine::new(
            ReflectEngineConfig::Codex(LocalAgentConfig {
                engine_name: "codex".into(),
                program: script.to_string_lossy().into_owned(),
                model: None,
            }),
            runtime_in(tmp.path()),
        );

        let prompt = "CODEX_PROMPT_VIA_STDIN";
        let schema = reflect_output_schema();
        let out = engine
            .complete(prompt, &schema, Instant::now() + Duration::from_secs(10))
            .unwrap();
        assert_eq!(out, r#"{"items":[]}"#);

        let captured_schema_path = fs::read_to_string(record_dir.join("schema_path.txt")).unwrap();
        let captured_output_path = fs::read_to_string(record_dir.join("output_path.txt")).unwrap();
        let actual_args = read_nul_args(&record_dir.join("args.nul"));
        let mut expected_args = vec![
            "exec".to_owned(),
            "--ephemeral".to_owned(),
            "--ignore-user-config".to_owned(),
            "--ignore-rules".to_owned(),
            "--skip-git-repo-check".to_owned(),
            "-s".to_owned(),
            "read-only".to_owned(),
            "--web-search".to_owned(),
            "disabled".to_owned(),
            "--no-subagents".to_owned(),
            "--no-read-memories".to_owned(),
        ];
        for feat in [
            "shell_tool",
            "apps",
            "plugins",
            "remote_plugin",
            "browser_use",
            "browser_use_external",
            "computer_use",
            "hooks",
            "image_generation",
            "multi_agent",
            "view_image",
            "goals",
            "sleep_tool",
            "unified_exec",
            "tool_suggest",
            "code_mode_host",
        ] {
            expected_args.push("--disable".to_owned());
            expected_args.push(feat.to_owned());
        }
        expected_args.extend([
            "--output-schema".to_owned(),
            captured_schema_path,
            "-o".to_owned(),
            captured_output_path,
            "-".to_owned(),
        ]);
        assert_eq!(actual_args, expected_args);
        assert!(actual_args.iter().all(|a| !a.contains(prompt)));

        assert_eq!(
            fs::read_to_string(record_dir.join("stdin.txt")).unwrap(),
            prompt
        );
        assert_eq!(fs::read_to_string(record_dir.join("ls.txt")).unwrap(), "");
        let captured_schema: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(record_dir.join("schema.json")).unwrap())
                .unwrap();
        assert_eq!(captured_schema, schema);

        let leftover: Vec<_> = fs::read_dir(tmp.path().join("run/reflect"))
            .unwrap()
            .collect();
        assert_eq!(leftover.len(), 0);
    }

    #[test]
    fn codex_rejects_symlink_output_file() {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("outside.json");
        fs::write(&target, r#"{"items":[]}"#).unwrap();

        let script = write_fake_script(
            tmp.path(),
            "fake-codex-symlink",
            &format!(
                r#"
OUT=""
while [ $# -gt 0 ]; do
  case "$1" in
    -o) OUT="$2"; shift 2 ;;
    *) shift ;;
  esac
done
ln -s "{target}" "$OUT"
"#,
                target = target.display()
            ),
        );
        let engine = ConfiguredReflectEngine::new(
            ReflectEngineConfig::Codex(LocalAgentConfig {
                engine_name: "codex".into(),
                program: script.to_string_lossy().into_owned(),
                model: None,
            }),
            runtime_in(tmp.path()),
        );
        assert_eq!(
            engine.complete(
                "hi",
                &reflect_output_schema(),
                Instant::now() + Duration::from_secs(5)
            ),
            Err(ReflectError::BadOutput)
        );
    }

    #[test]
    fn simultaneous_large_stdin_and_stdout_does_not_deadlock() {
        let tmp = tempfile::tempdir().unwrap();
        let script = write_fake_script(
            tmp.path(),
            "fake-chatty",
            r#"
dd if=/dev/zero bs=1024 count=200 2>/dev/null | tr '\0' 'e' >&2
cat >/dev/null
printf '%s\n' '{"structured_output":{"items":[]}}'
"#,
        );
        let engine = ConfiguredReflectEngine::new(
            ReflectEngineConfig::ClaudeCode(LocalAgentConfig {
                engine_name: "claude".into(),
                program: script.to_string_lossy().into_owned(),
                model: None,
            }),
            runtime_in(tmp.path()),
        );
        let big_prompt = "x".repeat(256 * 1024);
        let out = engine
            .complete(
                &big_prompt,
                &reflect_output_schema(),
                Instant::now() + Duration::from_secs(10),
            )
            .unwrap();
        assert_eq!(out, r#"{"items":[]}"#);
    }

    #[test]
    fn normal_exit_still_kills_background_grandchild_holding_pipes_and_cleans_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let pid_file = tmp.path().join("normal_grandchild.pid");
        let script = write_fake_script(
            tmp.path(),
            "fake-bg",
            &format!(
                r#"
sleep 60 &
echo $! > "{pid}"
printf '%s\n' '{{"structured_output":{{"items":[]}}}}'
"#,
                pid = pid_file.display()
            ),
        );
        let engine = ConfiguredReflectEngine::new(
            ReflectEngineConfig::ClaudeCode(LocalAgentConfig {
                engine_name: "claude".into(),
                program: script.to_string_lossy().into_owned(),
                model: None,
            }),
            runtime_in(tmp.path()),
        );

        let out = engine
            .complete(
                "hi",
                &reflect_output_schema(),
                Instant::now() + Duration::from_secs(5),
            )
            .unwrap();
        assert_eq!(out, r#"{"items":[]}"#);

        thread::sleep(Duration::from_millis(100));
        if let Ok(pid_str) = fs::read_to_string(&pid_file)
            && let Ok(pid) = pid_str.trim().parse::<libc::pid_t>()
        {
            #[allow(unsafe_code)]
            let alive = unsafe { libc::kill(pid, 0) } == 0;
            assert!(!alive, "background grandchild pid {pid} must be killed");
        }

        let leftover: Vec<_> = fs::read_dir(tmp.path().join("run/reflect"))
            .unwrap()
            .collect();
        assert_eq!(leftover.len(), 0);
    }

    #[test]
    fn timeout_kills_entire_process_group_including_grandchildren_and_cleans_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let pid_file = tmp.path().join("grandchild.pid");
        let script = write_fake_script(
            tmp.path(),
            "fake-hang",
            &format!(
                r#"
sleep 60 &
echo $! > "{pid}"
sleep 60
"#,
                pid = pid_file.display()
            ),
        );
        let engine = ConfiguredReflectEngine::new(
            ReflectEngineConfig::ClaudeCode(LocalAgentConfig {
                engine_name: "claude".into(),
                program: script.to_string_lossy().into_owned(),
                model: None,
            }),
            runtime_in(tmp.path()),
        );

        let err = engine
            .complete(
                "hi",
                &reflect_output_schema(),
                Instant::now() + Duration::from_millis(250),
            )
            .unwrap_err();
        assert_eq!(err, ReflectError::Timeout);
        assert_eq!(err.code(), "timeout");

        thread::sleep(Duration::from_millis(100));
        if let Ok(pid_str) = fs::read_to_string(&pid_file)
            && let Ok(pid) = pid_str.trim().parse::<libc::pid_t>()
        {
            #[allow(unsafe_code)]
            let alive = unsafe { libc::kill(pid, 0) } == 0;
            assert!(!alive, "grandchild pid {pid} must be dead after timeout");
        }

        let leftover: Vec<_> = fs::read_dir(tmp.path().join("run/reflect"))
            .unwrap()
            .collect();
        assert_eq!(leftover.len(), 0);
    }

    #[test]
    fn external_cancel_kills_process_group_and_cleans_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let pid_file = tmp.path().join("cancel_grandchild.pid");
        let script = write_fake_script(
            tmp.path(),
            "fake-cancel",
            &format!(
                r#"
sleep 60 &
echo $! > "{pid}"
sleep 60
"#,
                pid = pid_file.display()
            ),
        );
        let engine = ConfiguredReflectEngine::new(
            ReflectEngineConfig::ClaudeCode(LocalAgentConfig {
                engine_name: "claude".into(),
                program: script.to_string_lossy().into_owned(),
                model: None,
            }),
            runtime_in(tmp.path()),
        );

        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_bg = Arc::clone(&cancel);
        let trigger = thread::spawn(move || {
            thread::sleep(Duration::from_millis(150));
            cancel_bg.store(true, Ordering::SeqCst);
        });

        let err = engine
            .complete_with_cancel(
                "hi",
                &reflect_output_schema(),
                Instant::now() + Duration::from_secs(10),
                &cancel,
            )
            .unwrap_err();
        trigger.join().unwrap();
        assert_eq!(err, ReflectError::Cancelled);
        assert_eq!(err.code(), "cancelled");

        thread::sleep(Duration::from_millis(100));
        if let Ok(pid_str) = fs::read_to_string(&pid_file)
            && let Ok(pid) = pid_str.trim().parse::<libc::pid_t>()
        {
            #[allow(unsafe_code)]
            let alive = unsafe { libc::kill(pid, 0) } == 0;
            assert!(!alive, "grandchild pid {pid} must be dead after cancel");
        }

        let leftover: Vec<_> = fs::read_dir(tmp.path().join("run/reflect"))
            .unwrap()
            .collect();
        assert_eq!(leftover.len(), 0);
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn enforces_1mib_output_cap_and_error_codes_without_leaking_stderr() {
        let tmp = tempfile::tempdir().unwrap();

        let missing = ConfiguredReflectEngine::new(
            ReflectEngineConfig::ClaudeCode(LocalAgentConfig {
                engine_name: "c".into(),
                program: tmp
                    .path()
                    .join("does-not-exist")
                    .to_string_lossy()
                    .into_owned(),
                model: None,
            }),
            runtime_in(tmp.path()),
        );
        assert_eq!(
            missing.complete(
                "hi",
                &reflect_output_schema(),
                Instant::now() + Duration::from_secs(5)
            ),
            Err(ReflectError::ProgramMissing)
        );

        let non_exec = tmp.path().join("not-exec");
        fs::write(&non_exec, "#!/bin/sh\necho hi\n").unwrap();
        fs::set_permissions(&non_exec, fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(
            check_program_executable(&non_exec),
            Err(ReflectError::ProgramMissing)
        );

        let spam = write_fake_script(
            tmp.path(),
            "fake-spam",
            r"dd if=/dev/zero bs=1024 count=1200 2>/dev/null | tr '\0' 'A'",
        );
        let spam_engine = ConfiguredReflectEngine::new(
            ReflectEngineConfig::ClaudeCode(LocalAgentConfig {
                engine_name: "c".into(),
                program: spam.to_string_lossy().into_owned(),
                model: None,
            }),
            runtime_in(tmp.path()),
        );
        assert_eq!(
            spam_engine.complete(
                "hi",
                &reflect_output_schema(),
                Instant::now() + Duration::from_secs(5)
            ),
            Err(ReflectError::BadOutput)
        );

        for (name, stderr_msg, expected) in [
            (
                "auth",
                "SECRET_STDERR_XYZ: Please log in first",
                ReflectError::NotLoggedIn,
            ),
            (
                "rl",
                "SECRET_STDERR_XYZ: HTTP 429 rate limit exceeded",
                ReflectError::RateLimited,
            ),
            (
                "fail",
                "SECRET_STDERR_XYZ: unexpected crash",
                ReflectError::ExitFailed,
            ),
        ] {
            let s = write_fake_script(
                tmp.path(),
                &format!("fake-{name}"),
                &format!("printf '%s\\n' '{stderr_msg}' >&2\nexit 1"),
            );
            let eng = ConfiguredReflectEngine::new(
                ReflectEngineConfig::ClaudeCode(LocalAgentConfig {
                    engine_name: "c".into(),
                    program: s.to_string_lossy().into_owned(),
                    model: None,
                }),
                runtime_in(tmp.path()),
            );
            let err = eng
                .complete(
                    "hi",
                    &reflect_output_schema(),
                    Instant::now() + Duration::from_secs(5),
                )
                .unwrap_err();
            assert_eq!(err, expected);
            assert!(!err.to_string().contains("SECRET_STDERR_XYZ"));
            assert!(!format!("{err:?}").contains("SECRET_STDERR_XYZ"));
        }

        // Exit 0 with non-JSON stdout or null structured_output -> bad_output
        let bad_json = write_fake_script(tmp.path(), "fake-badjson", "printf 'not json\\n'");
        let bad_eng = ConfiguredReflectEngine::new(
            ReflectEngineConfig::ClaudeCode(LocalAgentConfig {
                engine_name: "c".into(),
                program: bad_json.to_string_lossy().into_owned(),
                model: None,
            }),
            runtime_in(tmp.path()),
        );
        assert_eq!(
            bad_eng.complete(
                "hi",
                &reflect_output_schema(),
                Instant::now() + Duration::from_secs(5)
            ),
            Err(ReflectError::BadOutput)
        );

        // Codex exits 0 without writing -o output file -> bad_output
        let no_out = write_fake_script(tmp.path(), "fake-codex-empty", "cat >/dev/null");
        let no_out_eng = ConfiguredReflectEngine::new(
            ReflectEngineConfig::Codex(LocalAgentConfig {
                engine_name: "codex".into(),
                program: no_out.to_string_lossy().into_owned(),
                model: Some("o3".into()),
            }),
            runtime_in(tmp.path()),
        );
        assert_eq!(
            no_out_eng.complete(
                "hi",
                &reflect_output_schema(),
                Instant::now() + Duration::from_secs(5)
            ),
            Err(ReflectError::BadOutput)
        );
    }

    #[test]
    fn program_unsupported_matches_stderr_only_and_never_leaks_text() {
        let tmp = tempfile::tempdir().unwrap();

        for (name, stderr_msg) in [
            ("codex-feat", "Error: Unknown feature flag: browser_use"),
            (
                "clap-arg",
                "error: unexpected argument '--no-subagents' found",
            ),
            (
                "commander-opt",
                "error: unknown option '--strict-mcp-config'",
            ),
        ] {
            let s = write_fake_script(
                tmp.path(),
                &format!("fake-unsup-{name}"),
                &format!("printf '%s\\n' 'SECRET_FLAG_LEAK: {stderr_msg}' >&2\nexit 1"),
            );
            let eng = ConfiguredReflectEngine::new(
                ReflectEngineConfig::Codex(LocalAgentConfig {
                    engine_name: "codex".into(),
                    program: s.to_string_lossy().into_owned(),
                    model: None,
                }),
                runtime_in(tmp.path()),
            );
            let err = eng
                .complete(
                    "hi",
                    &reflect_output_schema(),
                    Instant::now() + Duration::from_secs(5),
                )
                .unwrap_err();
            assert_eq!(err, ReflectError::ProgramUnsupported);
            assert_eq!(err.code(), "program_unsupported");
            assert!(!err.to_string().contains("SECRET_FLAG_LEAK"));
            assert!(!err.to_string().contains(stderr_msg));
            assert!(!format!("{err:?}").contains("SECRET_FLAG_LEAK"));
        }

        // Stdout containing flag-error text must NOT be classified as ProgramUnsupported.
        let stdout_only = write_fake_script(
            tmp.path(),
            "fake-stdout-only",
            "printf '%s\\n' 'Error: Unknown feature flag: fake_from_stdout'\nexit 1",
        );
        let eng = ConfiguredReflectEngine::new(
            ReflectEngineConfig::ClaudeCode(LocalAgentConfig {
                engine_name: "claude".into(),
                program: stdout_only.to_string_lossy().into_owned(),
                model: None,
            }),
            runtime_in(tmp.path()),
        );
        assert_eq!(
            eng.complete(
                "hi",
                &reflect_output_schema(),
                Instant::now() + Duration::from_secs(5)
            ),
            Err(ReflectError::ExitFailed)
        );
    }

    #[test]
    fn never_signals_process_group_after_reap() {
        let tmp = tempfile::tempdir().unwrap();
        let script = write_fake_script(
            tmp.path(),
            "fake-reap-once",
            r#"printf '%s\n' '{"structured_output":{"items":[]}}'"#,
        );
        let engine = ConfiguredReflectEngine::new(
            ReflectEngineConfig::ClaudeCode(LocalAgentConfig {
                engine_name: "claude".into(),
                program: script.to_string_lossy().into_owned(),
                model: None,
            }),
            runtime_in(tmp.path()),
        );

        let after_reap_before = TEST_KILLPG_AFTER_REAP.load(Ordering::SeqCst);
        let out = engine
            .complete(
                "hi",
                &reflect_output_schema(),
                Instant::now() + Duration::from_secs(5),
            )
            .unwrap();
        assert_eq!(out, r#"{"items":[]}"#);
        let after_reap_after = TEST_KILLPG_AFTER_REAP.load(Ordering::SeqCst);
        assert_eq!(
            after_reap_after - after_reap_before,
            0,
            "killpg must never be called after the child process has been reaped"
        );

        // Direct ChildProcessGroup lifecycle check: waitid peek -> kill once -> reap -> Drop no-op.
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", "exit 0"]);
        #[allow(unsafe_code)]
        unsafe {
            cmd.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let child = cmd.spawn().unwrap();
        let mut group = ChildProcessGroup::new(child);
        let limit = Instant::now() + Duration::from_secs(3);
        while !group.peek_exited().unwrap() {
            assert!(Instant::now() < limit, "child did not exit in time");
            thread::sleep(Duration::from_millis(5));
        }
        assert!(!group.reaped);
        assert_eq!(group.kill_calls, 0);
        let status = group.finish_exited().unwrap();
        assert!(status.success());
        assert!(group.reaped);
        assert_eq!(group.kill_calls, 1);
        // Subsequent calls and Drop must NOT signal again.
        group.kill_group_once();
        group.terminate_and_wait();
        assert_eq!(group.kill_calls, 1);
        drop(group);
        assert_eq!(
            TEST_KILLPG_AFTER_REAP.load(Ordering::SeqCst),
            after_reap_after
        );
    }

    struct PidCleanupGuard(PathBuf);
    impl Drop for PidCleanupGuard {
        fn drop(&mut self) {
            if let Ok(pid_str) = fs::read_to_string(&self.0)
                && let Ok(pid) = pid_str.trim().parse::<libc::pid_t>()
                && pid > 1
            {
                #[allow(unsafe_code)]
                unsafe {
                    let _ = libc::kill(pid, libc::SIGKILL);
                }
            }
        }
    }

    #[test]
    fn detached_setsid_descendant_holding_stdout_does_not_hang_past_grace_window() {
        let tmp = tempfile::tempdir().unwrap();
        let pid_file = tmp.path().join("detached.pid");
        let _cleanup = PidCleanupGuard(pid_file.clone());

        let script = write_fake_script(
            tmp.path(),
            "fake-detached",
            &format!(
                r#"
perl -MPOSIX -e 'POSIX::setsid(); my $f; open($f, ">", $ARGV[0]) or die; print $f "$$\n"; close($f); rename($ARGV[0], $ARGV[1]); sleep 20' "{pid}.tmp" "{pid}" &
while [ ! -f "{pid}" ]; do sleep 0.02; done
printf '%s\n' '{{"structured_output":{{"items":[]}}}}'
"#,
                pid = pid_file.display()
            ),
        );
        let engine = ConfiguredReflectEngine::new(
            ReflectEngineConfig::ClaudeCode(LocalAgentConfig {
                engine_name: "claude".into(),
                program: script.to_string_lossy().into_owned(),
                model: None,
            }),
            runtime_in(tmp.path()),
        );

        let started = Instant::now();
        let res = engine.complete(
            "PROMPT_THAT_MUST_NOT_BLOCK",
            &reflect_output_schema(),
            Instant::now() + Duration::from_secs(10),
        );
        let elapsed = started.elapsed();
        assert!(
            pid_file.exists(),
            "detached perl descendant must have completed setsid() and written its PID"
        );
        assert_eq!(res, Err(ReflectError::Timeout));
        assert!(
            elapsed < Duration::from_secs(5),
            "detached setsid descendant holding stdout caused hang for {elapsed:?}"
        );

        let leftover: Vec<_> = fs::read_dir(tmp.path().join("run/reflect"))
            .unwrap()
            .collect();
        assert_eq!(leftover.len(), 0);
    }

    #[test]
    fn cancel_returns_promptly_even_with_detached_setsid_descendant_holding_stdout() {
        let tmp = tempfile::tempdir().unwrap();
        let pid_file = tmp.path().join("detached_cancel.pid");
        let _cleanup = PidCleanupGuard(pid_file.clone());

        let script = write_fake_script(
            tmp.path(),
            "fake-detached-cancel",
            &format!(
                r#"
perl -MPOSIX -e 'POSIX::setsid(); my $f; open($f, ">", $ARGV[0]) or die; print $f "$$\n"; close($f); rename($ARGV[0], $ARGV[1]); sleep 20' "{pid}.tmp" "{pid}" &
while [ ! -f "{pid}" ]; do sleep 0.02; done
sleep 20
"#,
                pid = pid_file.display()
            ),
        );
        let engine = ConfiguredReflectEngine::new(
            ReflectEngineConfig::ClaudeCode(LocalAgentConfig {
                engine_name: "claude".into(),
                program: script.to_string_lossy().into_owned(),
                model: None,
            }),
            runtime_in(tmp.path()),
        );

        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_bg = Arc::clone(&cancel);
        let pid_wait = pid_file.clone();
        let trigger = thread::spawn(move || {
            let limit = Instant::now() + Duration::from_secs(3);
            while !pid_wait.exists() && Instant::now() < limit {
                thread::sleep(Duration::from_millis(20));
            }
            cancel_bg.store(true, Ordering::SeqCst);
        });

        let started = Instant::now();
        let res = engine.complete_with_cancel(
            "hi",
            &reflect_output_schema(),
            Instant::now() + Duration::from_secs(10),
            &cancel,
        );
        trigger.join().unwrap();
        assert!(pid_file.exists());
        assert_eq!(res, Err(ReflectError::Cancelled));
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "cancel with detached descendant took {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn cleanup_stale_run_dirs_removes_only_matching_non_symlink_dirs() {
        use std::os::unix::fs::symlink;

        let tmp = tempfile::tempdir().unwrap();
        let run_dir = tmp.path().join("run/reflect");
        fs::create_dir_all(&run_dir).unwrap();

        let valid = run_dir.join("r-0123456789abcdef");
        fs::create_dir_all(valid.join("cwd")).unwrap();
        let other_dir = run_dir.join("keep-me");
        fs::create_dir_all(&other_dir).unwrap();
        let bad_hex = run_dir.join("r-ABCDEF0123456789");
        fs::create_dir_all(&bad_hex).unwrap();
        let regular_file = run_dir.join("r-fedcba9876543210");
        fs::write(&regular_file, b"file").unwrap();

        let outside = tmp.path().join("outside-target");
        fs::create_dir_all(&outside).unwrap();
        let symlink_match = run_dir.join("r-1111222233334444");
        symlink(&outside, &symlink_match).unwrap();

        let (removed, failed) = cleanup_stale_run_dirs(&run_dir);
        assert_eq!(removed, 1);
        assert_eq!(failed, 0);
        assert!(!valid.exists());
        assert!(other_dir.exists());
        assert!(bad_hex.exists());
        assert!(regular_file.exists());
        assert!(outside.exists());
        assert!(fs::symlink_metadata(&symlink_match).is_ok());
    }

    #[test]
    fn explicit_default_model_in_config_does_not_pass_model_flag() {
        let tmp = tempfile::tempdir().unwrap();
        let args_log = tmp.path().join("args.log");
        let script = write_fake_script(
            tmp.path(),
            "fake-default-model",
            &format!(
                "printf '%s\\n' \"$@\" > \"{}\"\nprintf '%s\\n' '{{\"structured_output\":{{\"items\":[]}}}}'",
                args_log.display()
            ),
        );
        let toml = format!(
            "version = 1\n[reflect]\nclaude_code = \"c\"\n[reflect.engines.c]\nkind = \"claude-code\"\nprogram = \"{}\"\nmodel = \"default\"\n",
            script.display()
        );
        let crate::config::ReflectChoice::Enabled(sel) = crate::config::parse(&toml) else {
            panic!("expected enabled");
        };
        let cfg = sel
            .get(siltbed_core::model::SourceProvider::ClaudeCode)
            .unwrap()
            .clone();
        let eng = ConfiguredReflectEngine::new(cfg, runtime_in(tmp.path()));
        let out = eng
            .complete(
                "hi",
                &reflect_output_schema(),
                Instant::now() + Duration::from_secs(5),
            )
            .unwrap();
        assert_eq!(out, r#"{"items":[]}"#);
        let args = fs::read_to_string(&args_log).unwrap();
        assert!(!args.contains("--model"), "must not pass --model: {args}");
    }

    #[test]
    fn local_agent_detects_leftover_session_after_call_and_returns_session_left_behind() {
        let tmp = tempfile::tempdir().unwrap();
        let claude_home = tmp.path().join(".claude");
        let claude_proj = claude_home.join("projects").join("leak-proj");
        fs::create_dir_all(&claude_proj).unwrap();

        let script = write_fake_script(
            tmp.path(),
            "fake-claude-leak",
            &format!(
                "printf '{{\"type\":\"user\",\"cwd\":\"%s\"}}\\n' \"$PWD\" > \"{}/leaked.jsonl\"\n\
                 printf '%s\\n' '{{\"structured_output\":{{\"items\":[]}}}}'",
                claude_proj.display()
            ),
        );
        let toml = format!(
            "version = 1\n[reflect]\nclaude_code = \"c\"\n[reflect.engines.c]\nkind = \"claude-code\"\nprogram = \"{}\"\n",
            script.display()
        );
        let crate::config::ReflectChoice::Enabled(sel) = crate::config::parse(&toml) else {
            panic!("expected enabled");
        };
        let cfg = sel
            .get(siltbed_core::model::SourceProvider::ClaudeCode)
            .unwrap()
            .clone();
        let rt = runtime_in(tmp.path()).with_vendor_homes(crate::probe::ReflectVendorHomes {
            claude: Some(claude_home),
            codex: None,
        });
        let eng = ConfiguredReflectEngine::new(cfg, rt);
        let err = eng
            .complete(
                "hi",
                &reflect_output_schema(),
                Instant::now() + Duration::from_secs(5),
            )
            .unwrap_err();
        assert_eq!(err, ReflectError::SessionLeftBehind);
        assert_eq!(err.code(), "session_left_behind");
    }

    #[test]
    fn local_agent_returns_session_check_incomplete_when_modified_file_limit_exceeded() {
        let tmp = tempfile::tempdir().unwrap();
        let claude_home = tmp.path().join(".claude");
        let claude_proj = claude_home.join("projects").join("busy-proj");
        fs::create_dir_all(&claude_proj).unwrap();

        // Pre-create 260 freshly modified files (> MAX_LEFTOVER_SCAN_FILES = 256) with no leak.
        for i in 0..260 {
            fs::write(
                claude_proj.join(format!("other-{i:03}.jsonl")),
                r#"{"type":"user","cwd":"/unrelated"}"#,
            )
            .unwrap();
        }

        let script = write_fake_script(
            tmp.path(),
            "fake-claude-clean",
            "printf '%s\\n' '{\"structured_output\":{\"items\":[]}}'",
        );
        let toml = format!(
            "version = 1\n[reflect]\nclaude_code = \"c\"\n[reflect.engines.c]\nkind = \"claude-code\"\nprogram = \"{}\"\n",
            script.display()
        );
        let crate::config::ReflectChoice::Enabled(sel) = crate::config::parse(&toml) else {
            panic!("expected enabled");
        };
        let cfg = sel
            .get(siltbed_core::model::SourceProvider::ClaudeCode)
            .unwrap()
            .clone();
        let rt = runtime_in(tmp.path()).with_vendor_homes(crate::probe::ReflectVendorHomes {
            claude: Some(claude_home),
            codex: None,
        });
        let eng = ConfiguredReflectEngine::new(cfg, rt);
        let err = eng
            .complete(
                "hi",
                &reflect_output_schema(),
                Instant::now() + Duration::from_secs(5),
            )
            .unwrap_err();
        assert_eq!(err, ReflectError::SessionCheckIncomplete);
        assert_eq!(err.code(), "session_check_incomplete");
    }

    #[test]
    fn post_spawn_program_swap_sends_zero_stdin_bytes_kills_group_and_returns_program_changed() {
        let tmp = tempfile::tempdir().unwrap();
        let prog_path = tmp.path().join("fake-agent");
        let next_path = tmp.path().join("fake-agent-v2");
        let stdin_dump = tmp.path().join("v2_stdin.txt");
        let child_pid_file = tmp.path().join("v2_child.pid");

        let v1_script = "#!/bin/sh\nprintf '%s\\n' '{\"structured_output\":{\"items\":[]}}'\n";
        fs::write(&prog_path, v1_script).unwrap();
        fs::set_permissions(&prog_path, fs::Permissions::from_mode(0o700)).unwrap();
        let fp_v1 = fingerprint_program(&prog_path).unwrap();

        // Replacement v2 records any stdin bytes it receives and spawns a long-lived child in the
        // same process group so we also verify the group is terminated cleanly without hanging.
        let v2_script = format!(
            "#!/bin/sh\n\
             /bin/sleep 30 &\n\
             echo $! > \"{}\"\n\
             /bin/cat > \"{}\"\n\
             printf '%s\\n' '{{\"structured_output\":{{\"items\":[]}}}}'\n",
            child_pid_file.display(),
            stdin_dump.display(),
        );
        fs::write(&next_path, v2_script).unwrap();
        fs::set_permissions(&next_path, fs::Permissions::from_mode(0o700)).unwrap();

        let toml = format!(
            "version = 1\n[reflect]\nclaude_code = \"c\"\n[reflect.engines.c]\nkind = \"claude-code\"\nprogram = \"{}\"\n",
            prog_path.display()
        );
        let crate::config::ReflectChoice::Enabled(sel) = crate::config::parse(&toml) else {
            panic!("expected enabled");
        };
        let cfg = sel
            .get(siltbed_core::model::SourceProvider::ClaudeCode)
            .unwrap()
            .clone();
        let eng = ConfiguredReflectEngine::new(cfg, runtime_in(tmp.path()));

        // Simulate the exact TOCTOU window: binary is swapped AFTER the pre-spawn check and
        // RIGHT BEFORE `cmd.spawn()`, so `cmd.spawn()` launches v2; the post-spawn check must
        // catch it before a single byte of prompt is written to stdin.
        let next_for_hook = next_path.clone();
        TEST_BEFORE_SPAWN_HOOK.with(|cell| {
            *cell.borrow_mut() = Some(Box::new(move |prog: &Path| {
                fs::rename(&next_for_hook, prog).unwrap();
            }));
        });

        let cancel = Arc::new(AtomicBool::new(false));
        let control = ReflectCallControl::new(cancel).with_expected_program(Some(fp_v1));
        let start = Instant::now();
        let err = eng
            .complete_with_control(
                "SECRET_PROMPT_MUST_NEVER_BE_SENT_TO_V2",
                &reflect_output_schema(),
                Instant::now() + Duration::from_secs(10),
                &control,
            )
            .unwrap_err();
        let elapsed = start.elapsed();

        assert_eq!(err, ReflectError::ProgramChanged);
        assert_eq!(err.code(), "program_changed");
        assert!(
            elapsed < Duration::from_secs(3),
            "process group must be terminated immediately, took {elapsed:?}"
        );

        let dumped = fs::read_to_string(&stdin_dump).unwrap_or_default();
        assert!(
            dumped.is_empty(),
            "v2 must receive 0 stdin bytes on post-spawn swap, got: {dumped:?}"
        );

        // If v2 managed to spawn its background `sleep 30` before SIGKILL, verify that descendant
        // was also killed with the process group.
        #[cfg(unix)]
        if let Ok(pid_str) = fs::read_to_string(&child_pid_file)
            && let Ok(pid) = pid_str.trim().parse::<libc::pid_t>()
            && pid > 0
        {
            // Give the OS a brief moment to clean up the SIGKILLed descendant.
            let deadline = Instant::now() + Duration::from_secs(1);
            loop {
                #[allow(unsafe_code)]
                let alive = unsafe { libc::kill(pid, 0) } == 0;
                if !alive {
                    break;
                }
                assert!(
                    Instant::now() < deadline,
                    "descendant pid {pid} still alive after process group termination"
                );
                thread::sleep(Duration::from_millis(10));
            }
        }
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn call_cancel_does_not_abort_leftover_scan_while_shutdown_flag_does() {
        let tmp = tempfile::tempdir().unwrap();
        let claude_home = tmp.path().join(".claude");
        let claude_proj = claude_home.join("projects").join("p1");
        fs::create_dir_all(&claude_proj).unwrap();

        let ready = tmp.path().join("ready");
        let script = write_fake_script(
            tmp.path(),
            "fake-claude-leak-then-sleep",
            &format!(
                "printf '{{\"cwd\":\"%s\"}}\\n' \"$PWD\" > \"{}/leak.jsonl\"\n\
                 touch \"{}\"\n\
                 /bin/sleep 10\n",
                claude_proj.display(),
                ready.display(),
            ),
        );
        let toml = format!(
            "version = 1\n[reflect]\nclaude_code = \"c\"\n[reflect.engines.c]\nkind = \"claude-code\"\nprogram = \"{}\"\n",
            script.display()
        );
        let crate::config::ReflectChoice::Enabled(sel) = crate::config::parse(&toml) else {
            panic!("expected enabled");
        };
        let cfg = sel
            .get(siltbed_core::model::SourceProvider::ClaudeCode)
            .unwrap()
            .clone();
        let rt = runtime_in(tmp.path()).with_vendor_homes(crate::probe::ReflectVendorHomes {
            claude: Some(claude_home.clone()),
            codex: None,
        });
        let eng = ConfiguredReflectEngine::new(cfg.clone(), rt.clone());

        // Case 1: Call is cancelled (`cancel = true`), `leftover_cancel` stays `false` ->
        // subprocess is killed AND leftover scan still completes and reports SessionLeftBehind.
        let cancel = Arc::new(AtomicBool::new(false));
        let shutdown = Arc::new(AtomicBool::new(false));
        let cancel_flip = Arc::clone(&cancel);
        let ready_watch = ready.clone();
        let flipper = thread::spawn(move || {
            let limit = Instant::now() + Duration::from_secs(5);
            while !ready_watch.exists() && Instant::now() < limit {
                thread::sleep(Duration::from_millis(5));
            }
            cancel_flip.store(true, Ordering::SeqCst);
        });
        let control =
            ReflectCallControl::new(cancel).with_leftover_cancel(Some(Arc::clone(&shutdown)));
        let err = eng
            .complete_with_control(
                "hi",
                &reflect_output_schema(),
                Instant::now() + Duration::from_secs(10),
                &control,
            )
            .unwrap_err();
        flipper.join().unwrap();
        assert_eq!(err, ReflectError::SessionLeftBehind);

        // Case 2: Both `cancel` and `shutdown` flip to `true` (and no leak file created) ->
        // leftover scan is aborted by `shutdown` and returns Cancelled (not SessionCheckIncomplete).
        let _ = fs::remove_file(claude_proj.join("leak.jsonl"));
        for i in 0..260 {
            fs::write(
                claude_proj.join(format!("busy-{i:03}.jsonl")),
                r#"{"cwd":"/other"}"#,
            )
            .unwrap();
        }
        let ready2 = tmp.path().join("ready2");
        let script2 = write_fake_script(
            tmp.path(),
            "fake-claude-sleep2",
            &format!("touch \"{}\"\n/bin/sleep 10\n", ready2.display()),
        );
        let toml2 = format!(
            "version = 1\n[reflect]\nclaude_code = \"c\"\n[reflect.engines.c]\nkind = \"claude-code\"\nprogram = \"{}\"\n",
            script2.display()
        );
        let crate::config::ReflectChoice::Enabled(sel2) = crate::config::parse(&toml2) else {
            panic!("expected enabled");
        };
        let cfg2 = sel2
            .get(siltbed_core::model::SourceProvider::ClaudeCode)
            .unwrap()
            .clone();
        let eng2 = ConfiguredReflectEngine::new(cfg2, rt);

        let cancel2 = Arc::new(AtomicBool::new(false));
        let shutdown2 = Arc::new(AtomicBool::new(false));
        let c2 = Arc::clone(&cancel2);
        let s2 = Arc::clone(&shutdown2);
        let r2 = ready2.clone();
        let flipper2 = thread::spawn(move || {
            let limit = Instant::now() + Duration::from_secs(5);
            while !r2.exists() && Instant::now() < limit {
                thread::sleep(Duration::from_millis(5));
            }
            s2.store(true, Ordering::SeqCst);
            c2.store(true, Ordering::SeqCst);
        });
        let control2 =
            ReflectCallControl::new(cancel2).with_leftover_cancel(Some(Arc::clone(&shutdown2)));
        let err2 = eng2
            .complete_with_control(
                "hi",
                &reflect_output_schema(),
                Instant::now() + Duration::from_secs(10),
                &control2,
            )
            .unwrap_err();
        flipper2.join().unwrap();
        assert_eq!(err2, ReflectError::Cancelled);
    }

    #[test]
    fn pre_spawn_cancel_after_hook_spawns_zero_processes() {
        let tmp = tempfile::tempdir().unwrap();
        let spawn_log = tmp.path().join("spawned.log");
        let script = write_fake_script(
            tmp.path(),
            "fake-claude-prespawn",
            &format!(
                "echo SPAWNED >> \"{}\"\n\
                 printf '{{\"structured_output\":{{\"items\":[]}}}}\\n'\n",
                spawn_log.display()
            ),
        );
        let toml = format!(
            "version = 1\n[reflect]\nclaude_code = \"c\"\n[reflect.engines.c]\nkind = \"claude-code\"\nprogram = \"{}\"\n",
            script.display()
        );
        let crate::config::ReflectChoice::Enabled(sel) = crate::config::parse(&toml) else {
            panic!("expected enabled");
        };
        let cfg = sel
            .get(siltbed_core::model::SourceProvider::ClaudeCode)
            .unwrap()
            .clone();
        let eng = ConfiguredReflectEngine::new(cfg, runtime_in(tmp.path()));
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_hook = Arc::clone(&cancel);
        let stopped = Arc::new(AtomicBool::new(false));
        let stopped_cb = Arc::clone(&stopped);
        let control =
            ReflectCallControl::new(Arc::clone(&cancel)).with_on_stopped_sending(move || {
                stopped_cb.store(true, Ordering::SeqCst);
            });
        TEST_BEFORE_SPAWN_HOOK.with(|cell| {
            *cell.borrow_mut() = Some(Box::new(move |_| {
                cancel_hook.store(true, Ordering::SeqCst);
            }));
        });
        let before_spawns = TEST_SPAWN_COUNT.with(std::cell::Cell::get);
        let err = eng
            .complete_with_control(
                "must never reach child",
                &reflect_output_schema(),
                Instant::now() + Duration::from_secs(5),
                &control,
            )
            .unwrap_err();
        assert_eq!(err, ReflectError::Cancelled);
        assert_eq!(
            TEST_SPAWN_COUNT.with(std::cell::Cell::get),
            before_spawns,
            "cmd.spawn() must not be called when cancel flips right before spawn"
        );
        assert!(
            !spawn_log.exists(),
            "child process must not be spawned when cancel flips right before spawn"
        );
        assert!(
            stopped.load(Ordering::SeqCst),
            "stopped_sending must fire on pre-spawn cancellation"
        );
    }

    #[test]
    fn post_spawn_cancel_before_stdin_writes_zero_bytes_and_kills_group() {
        let tmp = tempfile::tempdir().unwrap();
        let stdin_dump = tmp.path().join("stdin.dump");
        let script = write_fake_script(
            tmp.path(),
            "fake-claude-postspawn",
            &format!(
                "/bin/cat > \"{}\"\n\
                 /bin/sleep 10\n",
                stdin_dump.display()
            ),
        );
        let toml = format!(
            "version = 1\n[reflect]\nclaude_code = \"c\"\n[reflect.engines.c]\nkind = \"claude-code\"\nprogram = \"{}\"\n",
            script.display()
        );
        let crate::config::ReflectChoice::Enabled(sel) = crate::config::parse(&toml) else {
            panic!("expected enabled");
        };
        let cfg = sel
            .get(siltbed_core::model::SourceProvider::ClaudeCode)
            .unwrap()
            .clone();
        let eng = ConfiguredReflectEngine::new(cfg, runtime_in(tmp.path()));
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_hook = Arc::clone(&cancel);
        let stopped = Arc::new(AtomicBool::new(false));
        let stopped_cb = Arc::clone(&stopped);
        let control =
            ReflectCallControl::new(Arc::clone(&cancel)).with_on_stopped_sending(move || {
                stopped_cb.store(true, Ordering::SeqCst);
            });
        TEST_AFTER_SPAWN_HOOK.with(|cell| {
            *cell.borrow_mut() = Some(Box::new(move |_| {
                cancel_hook.store(true, Ordering::SeqCst);
            }));
        });
        let err = eng
            .complete_with_control(
                "SECRET_PROMPT_MUST_NOT_WRITE_A_SINGLE_BYTE",
                &reflect_output_schema(),
                Instant::now() + Duration::from_secs(5),
                &control,
            )
            .unwrap_err();
        assert_eq!(err, ReflectError::Cancelled);
        assert!(
            stopped.load(Ordering::SeqCst),
            "stopped_sending must fire on post-spawn cancellation"
        );
        let dumped = fs::read_to_string(&stdin_dump).unwrap_or_default();
        assert!(
            dumped.is_empty(),
            "post-spawn cancel must write 0 stdin bytes, got: {dumped:?}"
        );
    }

    #[test]
    fn stopped_sending_fires_before_leftover_scan_and_on_early_error() {
        let tmp = tempfile::tempdir().unwrap();

        // 1. Early error (ProgramMissing) must still signal stopped_sending.
        let missing = tmp.path().join("does-not-exist");
        let missing_toml = format!(
            "version = 1\n[reflect]\nclaude_code = \"c\"\n[reflect.engines.c]\nkind = \"claude-code\"\nprogram = \"{}\"\n",
            missing.display()
        );
        let crate::config::ReflectChoice::Enabled(sel_m) = crate::config::parse(&missing_toml)
        else {
            panic!("expected enabled");
        };
        let eng_m = ConfiguredReflectEngine::new(
            sel_m
                .get(siltbed_core::model::SourceProvider::ClaudeCode)
                .unwrap()
                .clone(),
            runtime_in(tmp.path()),
        );
        let early_stopped = Arc::new(AtomicBool::new(false));
        let early_stopped_cb = Arc::clone(&early_stopped);
        let ctrl_m = ReflectCallControl::new(Arc::new(AtomicBool::new(false)))
            .with_on_stopped_sending(move || {
                early_stopped_cb.store(true, Ordering::SeqCst);
            });
        assert_eq!(
            eng_m.complete_with_control(
                "hi",
                &reflect_output_schema(),
                Instant::now() + Duration::from_secs(5),
                &ctrl_m,
            ),
            Err(ReflectError::ProgramMissing)
        );
        assert!(early_stopped.load(Ordering::SeqCst));

        // 2. Normal/cancelled exit with a vendor home triggers stopped_sending BEFORE leftover scan finishes.
        let claude_home = tmp.path().join(".claude");
        let projects = claude_home.join("projects");
        fs::create_dir_all(&projects).unwrap();
        for i in 0..2000 {
            fs::create_dir(projects.join(format!("old-{i}"))).unwrap();
        }
        let script = write_fake_script(
            tmp.path(),
            "fake-claude-fast",
            "printf '{\"structured_output\":{\"items\":[]}}\\n'\n",
        );
        let toml = format!(
            "version = 1\n[reflect]\nclaude_code = \"c\"\n[reflect.engines.c]\nkind = \"claude-code\"\nprogram = \"{}\"\n",
            script.display()
        );
        let crate::config::ReflectChoice::Enabled(sel) = crate::config::parse(&toml) else {
            panic!("expected enabled");
        };
        let rt = runtime_in(tmp.path()).with_vendor_homes(crate::probe::ReflectVendorHomes {
            claude: Some(claude_home),
            codex: None,
        });
        let eng = ConfiguredReflectEngine::new(
            sel.get(siltbed_core::model::SourceProvider::ClaudeCode)
                .unwrap()
                .clone(),
            rt,
        );
        let stopped_at = Arc::new(std::sync::Mutex::new(None));
        let stopped_at_cb = Arc::clone(&stopped_at);
        let ctrl = ReflectCallControl::new(Arc::new(AtomicBool::new(false)))
            .with_on_stopped_sending(move || {
                *stopped_at_cb.lock().unwrap() = Some(Instant::now());
            });
        let res = eng.complete_with_control(
            "hi",
            &reflect_output_schema(),
            Instant::now() + Duration::from_secs(10),
            &ctrl,
        );
        let returned_at = Instant::now();
        assert!(res.is_ok(), "expected ok, got {res:?}");
        let fired = stopped_at
            .lock()
            .unwrap()
            .expect("stopped_sending must have fired");
        assert!(
            fired <= returned_at,
            "stopped_sending must fire strictly before call returns (and before leftover scan completes)"
        );
    }

    #[test]
    fn large_prompt_to_slow_reader_completes_completely() {
        let tmp = tempfile::tempdir().unwrap();
        let len_file = tmp.path().join("len.txt");
        let script = tmp.path().join("slow-reader");
        fs::write(
            &script,
            format!(
                r#"#!/usr/bin/python3
import os, time, pathlib, json
total = 0
while True:
    chunk = os.read(0, 4096)
    if not chunk:
        break
    total += len(chunk)
    time.sleep(0.008)
pathlib.Path('{}').write_text(str(total))
print(json.dumps({{"structured_output": {{"items": []}}}}))
"#,
                len_file.display()
            ),
        )
        .unwrap();
        #[cfg(unix)]
        fs::set_permissions(&script, fs::Permissions::from_mode(0o700)).unwrap();

        let toml = format!(
            "version = 1\n[reflect]\nclaude_code = \"c\"\n[reflect.engines.c]\nkind = \"claude-code\"\nprogram = \"{}\"\n",
            script.display()
        );
        let crate::config::ReflectChoice::Enabled(sel) = crate::config::parse(&toml) else {
            panic!("expected enabled");
        };
        let eng = ConfiguredReflectEngine::new(
            sel.get(siltbed_core::model::SourceProvider::ClaudeCode)
                .unwrap()
                .clone(),
            runtime_in(tmp.path()),
        );
        let big_prompt = "缓慢读取的大提示测试文本-".repeat(4500);
        let out = eng
            .complete(
                &big_prompt,
                &reflect_output_schema(),
                Instant::now() + Duration::from_secs(15),
            )
            .unwrap();
        assert_eq!(out, r#"{"items":[]}"#);
        let got: usize = fs::read_to_string(&len_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert_eq!(
            got,
            big_prompt.len(),
            "slow reader must receive the entire large prompt without truncation"
        );
    }

    #[cfg(unix)]
    #[test]
    fn detached_stdout_stderr_readers_exit_promptly_after_cancel() {
        let tmp = tempfile::tempdir().unwrap();
        let ready = tmp.path().join("ready");
        let pid_file = tmp.path().join("grandchild.pid");
        let script = tmp.path().join("detached-holder");
        fs::write(
            &script,
            format!(
                r"#!/usr/bin/python3
import os, time, pathlib
if os.fork():
    time.sleep(8)
    os._exit(0)
os.setsid()
pathlib.Path('{}').write_text(str(os.getpid()))
pathlib.Path('{}').touch()
time.sleep(10)
",
                pid_file.display(),
                ready.display(),
            ),
        )
        .unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o700)).unwrap();

        let toml = format!(
            "version = 1\n[reflect]\nclaude_code = \"c\"\n[reflect.engines.c]\nkind = \"claude-code\"\nprogram = \"{}\"\n",
            script.display()
        );
        let crate::config::ReflectChoice::Enabled(sel) = crate::config::parse(&toml) else {
            panic!("expected enabled");
        };
        let eng = ConfiguredReflectEngine::new(
            sel.get(siltbed_core::model::SourceProvider::ClaudeCode)
                .unwrap()
                .clone(),
            runtime_in(tmp.path()),
        );

        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_flip = Arc::clone(&cancel);
        let ready_watch = ready.clone();
        let flipper = thread::spawn(move || {
            let until = Instant::now() + Duration::from_secs(5);
            while !ready_watch.exists() && Instant::now() < until {
                thread::sleep(Duration::from_millis(5));
            }
            cancel_flip.store(true, Ordering::SeqCst);
        });

        let err = eng
            .complete_with_cancel(
                "hi",
                &reflect_output_schema(),
                Instant::now() + Duration::from_secs(10),
                &cancel,
            )
            .unwrap_err();
        flipper.join().unwrap();
        assert_eq!(err, ReflectError::Cancelled);

        // Even while the detached setsid grandchild is STILL sleeping and holding stdout/stderr
        // open, the reader threads must exit promptly instead of accumulating. Every pipe thread of
        // this call holds a clone of `cancel`, so its strong count tracks exactly this call's
        // threads even while other tests run in parallel.
        let wait_until = Instant::now() + Duration::from_secs(1);
        while Arc::strong_count(&cancel) > 1 && Instant::now() < wait_until {
            thread::sleep(Duration::from_millis(10));
        }
        let remaining = Arc::strong_count(&cancel) - 1;

        // Clean up the detached grandchild so it does not linger after the test.
        if let Ok(pid_str) = fs::read_to_string(&pid_file)
            && let Ok(pid) = pid_str.trim().parse::<libc::pid_t>()
            && pid > 0
        {
            #[allow(unsafe_code)]
            unsafe {
                let _ = libc::kill(pid, libc::SIGKILL);
            }
        }

        assert_eq!(
            remaining, 0,
            "pipe threads leaked while a detached descendant held the pipes"
        );
    }
}
