//! Content-addressed program installation (`<root>/programs/silt-<16-hex>`),
//! `--version` self-check, old-version cleanup, `PATH` inspection, and daemon
//! restart after updates (Phase 1B §2.5).

use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use siltbed_api::{ApiError, HelloResponse};
use siltbed_core::hash::Sha256Stream;
use siltbed_core::paths::SiltbedPaths;
use siltbed_human_api::HumanClient;

use super::claude_cli::{find_in_path, is_executable_file, run_command_with_timeout};
use super::ledger::{
    LedgerError, allocate_temp_path, ensure_private_dir, fsync_dir, set_file_mode, stable_silt_path,
};
use super::plan::SetupMode;

/// Wall-clock limit for the `silt --version` self-check on a newly installed program.
pub const VERSION_CHECK_TIMEOUT: Duration = Duration::from_secs(5);
/// Wall-clock limit for shutting down and relaunching `memoryd` after an update.
pub const DAEMON_RESTART_TIMEOUT: Duration = Duration::from_secs(10);

const PROGRAM_FILE_MODE: u32 = 0o700;
const PROGRAM_PREFIX: &str = "silt-";
const PROGRAM_HASH_PREFIX_LEN: usize = 16;
const COPY_BUF_BYTES: usize = 64 * 1024;

/// State of `<root>/programs/silt-<16>` observed during read-only planning.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProgramTargetState {
    Absent,
    /// The running binary is already this exact installed file.
    SameFile,
    /// A regular file already exists at the target path with the exact full SHA-256.
    MatchingRegularFile {
        executable: bool,
    },
    /// A regular file exists at the target path, but its full SHA-256 differs.
    MismatchedRegularFile,
    /// A symlink, directory, or special file occupies the target path.
    NonRegularFile,
    Unreadable(String),
}

/// Read-only snapshot used to plan program installation without touching disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProgramSnapshot {
    pub current_exe: PathBuf,
    pub current_sha256: String,
    pub programs_dir: PathBuf,
    pub target_path: PathBuf,
    pub programs_dir_conflict: Option<String>,
    pub target_state: ProgramTargetState,
    pub is_debug_build: bool,
}

/// Planned action for installing the `silt` binary into `<root>/programs/`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProgramAction {
    NoChange {
        target_path: PathBuf,
        reason: &'static str,
    },
    Install {
        source_exe: PathBuf,
        target_path: PathBuf,
        sha256: String,
    },
    Conflict {
        path: PathBuf,
        reason: String,
    },
}

impl ProgramAction {
    pub const fn requires_write(&self) -> bool {
        matches!(self, Self::Install { .. })
    }

    pub const fn is_problem(&self) -> bool {
        matches!(self, Self::Conflict { .. })
    }

    pub fn target_path(&self) -> Option<&Path> {
        match self {
            Self::NoChange { target_path, .. } | Self::Install { target_path, .. } => {
                Some(target_path.as_path())
            }
            Self::Conflict { .. } => None,
        }
    }
}

/// Whether the `silt` binary resolved from `PATH` matches `<root>/bin/silt`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PathSiltStatus {
    NotOnPath,
    MatchesInstalled { path: PathBuf },
    Differs { found: PathBuf, installed: PathBuf },
}

/// Directory storing content-addressed installed binaries: `<root>/programs`.
pub fn programs_dir(paths: &SiltbedPaths) -> PathBuf {
    paths.root().join("programs")
}

/// Build the managed binary filename `silt-<16 lowercase hex chars>` from a SHA-256 hex digest.
pub fn program_filename(sha256_hex: &str) -> Option<String> {
    let prefix = sha256_hex.get(..PROGRAM_HASH_PREFIX_LEN)?;
    if !prefix
        .bytes()
        .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    {
        return None;
    }
    Some(format!("{PROGRAM_PREFIX}{prefix}"))
}

/// Return `true` iff `name` matches `silt-<16 lowercase hex chars>`.
pub fn is_managed_program_filename(name: &str) -> bool {
    let Some(suffix) = name.strip_prefix(PROGRAM_PREFIX) else {
        return false;
    };
    suffix.len() == PROGRAM_HASH_PREFIX_LEN
        && suffix
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Compute the lowercase hex SHA-256 digest of a file by streaming chunks.
pub fn hash_file_sha256(path: &Path) -> Result<String, io::Error> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256Stream::default();
    let mut buf = vec![0u8; COPY_BUF_BYTES];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        if let Some(slice) = buf.get(..n) {
            hasher.update(slice);
        }
    }
    Ok(hasher.finish_hex())
}

/// Capture a read-only snapshot of the running binary and its `<root>/programs/` destination.
pub fn read_program_snapshot(
    paths: &SiltbedPaths,
    current_exe: &Path,
) -> Result<ProgramSnapshot, String> {
    let current_sha256 = hash_file_sha256(current_exe).map_err(|err| {
        format!(
            "failed to hash current `silt` binary ({}): {}",
            current_exe.display(),
            err.kind()
        )
    })?;
    let filename = program_filename(&current_sha256)
        .ok_or_else(|| String::from("internal error: invalid SHA-256 digest for current binary"))?;

    let dir = programs_dir(paths);
    let target_path = dir.join(filename);

    let (programs_dir_conflict, target_state) = match fs::symlink_metadata(&dir) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => (None, ProgramTargetState::Absent),
        Err(err) => (
            Some(format!("cannot inspect programs directory: {}", err.kind())),
            ProgramTargetState::Absent,
        ),
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                (
                    Some(String::from(
                        "programs path exists and is not a real directory",
                    )),
                    ProgramTargetState::Absent,
                )
            } else {
                (
                    None,
                    inspect_target_file(current_exe, &current_sha256, &target_path),
                )
            }
        }
    };

    Ok(ProgramSnapshot {
        current_exe: current_exe.to_path_buf(),
        current_sha256,
        programs_dir: dir,
        target_path,
        programs_dir_conflict,
        target_state,
        is_debug_build: cfg!(debug_assertions),
    })
}

fn inspect_target_file(
    current_exe: &Path,
    current_sha256: &str,
    target_path: &Path,
) -> ProgramTargetState {
    let meta = match fs::symlink_metadata(target_path) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => return ProgramTargetState::Absent,
        Err(err) => {
            return ProgramTargetState::Unreadable(format!(
                "cannot stat program file: {}",
                err.kind()
            ));
        }
        Ok(m) => m,
    };
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return ProgramTargetState::NonRegularFile;
    }
    if crate::same_path_identity(current_exe, target_path) {
        return ProgramTargetState::SameFile;
    }
    match hash_file_sha256(target_path) {
        Ok(existing_sha) if existing_sha == current_sha256 => {
            ProgramTargetState::MatchingRegularFile {
                executable: is_executable_file(target_path),
            }
        }
        Ok(_) => ProgramTargetState::MismatchedRegularFile,
        Err(err) => {
            ProgramTargetState::Unreadable(format!("cannot read program file: {}", err.kind()))
        }
    }
}

/// Purely plan program installation from a read-only snapshot.
pub fn plan_program(mode: SetupMode, snapshot: &ProgramSnapshot) -> ProgramAction {
    if mode == SetupMode::Uninstall {
        return ProgramAction::NoChange {
            target_path: snapshot.target_path.clone(),
            reason: "preserved on uninstall",
        };
    }
    if let Some(reason) = &snapshot.programs_dir_conflict {
        return ProgramAction::Conflict {
            path: snapshot.programs_dir.clone(),
            reason: reason.clone(),
        };
    }
    match &snapshot.target_state {
        ProgramTargetState::Absent => ProgramAction::Install {
            source_exe: snapshot.current_exe.clone(),
            target_path: snapshot.target_path.clone(),
            sha256: snapshot.current_sha256.clone(),
        },
        ProgramTargetState::SameFile => ProgramAction::NoChange {
            target_path: snapshot.target_path.clone(),
            reason: "running from installed program",
        },
        ProgramTargetState::MatchingRegularFile { executable: true } => ProgramAction::NoChange {
            target_path: snapshot.target_path.clone(),
            reason: "already installed",
        },
        ProgramTargetState::MatchingRegularFile { executable: false } => ProgramAction::Conflict {
            path: snapshot.target_path.clone(),
            reason: String::from("existing installed program is not executable"),
        },
        ProgramTargetState::MismatchedRegularFile => ProgramAction::Conflict {
            path: snapshot.target_path.clone(),
            reason: String::from("existing file at target path has unexpected content"),
        },
        ProgramTargetState::NonRegularFile => ProgramAction::Conflict {
            path: snapshot.target_path.clone(),
            reason: String::from("existing path is not a regular file"),
        },
        ProgramTargetState::Unreadable(reason) => ProgramAction::Conflict {
            path: snapshot.target_path.clone(),
            reason: reason.clone(),
        },
    }
}

/// Check whether `silt` on `PATH` resolves to `<root>/bin/silt` (or `planned_target` during setup).
pub fn inspect_path_silt(
    paths: &SiltbedPaths,
    path_var: Option<&OsStr>,
    planned_target: Option<&Path>,
) -> PathSiltStatus {
    let installed = stable_silt_path(paths);
    let Some(found) = find_in_path("silt", path_var) else {
        return PathSiltStatus::NotOnPath;
    };
    if points_to_stable_link(&found, &installed) {
        return PathSiltStatus::MatchesInstalled { path: found };
    }
    let matches_target = match planned_target {
        Some(target) => crate::same_path_identity(&found, target),
        None => crate::same_path_identity(&found, &installed),
    };
    if matches_target {
        PathSiltStatus::MatchesInstalled { path: found }
    } else {
        PathSiltStatus::Differs { found, installed }
    }
}

fn points_to_stable_link(found: &Path, stable: &Path) -> bool {
    if same_dir_entry_path(found, stable) {
        return true;
    }
    if fs::symlink_metadata(found).is_ok_and(|m| m.file_type().is_symlink())
        && let Ok(link_target) = fs::read_link(found)
    {
        let resolved = if link_target.is_absolute() {
            link_target
        } else if let Some(parent) = found.parent() {
            parent.join(link_target)
        } else {
            link_target
        };
        if same_dir_entry_path(&resolved, stable) {
            return true;
        }
    }
    false
}

fn same_dir_entry_path(a: &Path, b: &Path) -> bool {
    let (Some(pa), Some(na), Some(pb), Some(nb)) =
        (a.parent(), a.file_name(), b.parent(), b.file_name())
    else {
        return a == b;
    };
    na == nb && crate::same_path_identity(pa, pb)
}

/// Verify an executable responds cleanly to `--version` within [`VERSION_CHECK_TIMEOUT`].
pub fn verify_program_executable(program_path: &Path) -> Result<String, String> {
    verify_program_executable_with_timeout(program_path, VERSION_CHECK_TIMEOUT)
}

fn verify_program_executable_with_timeout(
    program_path: &Path,
    timeout: Duration,
) -> Result<String, String> {
    let res = run_command_with_timeout(program_path, &["--version"], timeout, "installed `silt`")?;
    if res.timed_out {
        return Err(format!(
            "`silt --version` timed out after {}s",
            timeout.as_secs()
        ));
    }
    match res.exit_code {
        Some(0) => {
            let line = res
                .stdout
                .lines()
                .map(str::trim)
                .find(|l| !l.is_empty())
                .unwrap_or("");
            if line.starts_with("silt") {
                Ok(line.to_string())
            } else {
                Err(String::from("`silt --version` produced unexpected output"))
            }
        }
        Some(code) => Err(format!("`silt --version` exited with status {code}")),
        None => Err(String::from("`silt --version` terminated by signal")),
    }
}

/// Execute a planned program install: atomic temp-file copy (0700) + fsync + rename + `--version` self-check.
///
/// If copying or `--version` fails, the newly copied file is removed before returning `Err`.
pub fn apply_program_install(
    paths: &SiltbedPaths,
    action: &ProgramAction,
) -> Result<Option<String>, String> {
    apply_program_install_with_timeout(paths, action, VERSION_CHECK_TIMEOUT)
}

fn apply_program_install_with_timeout(
    paths: &SiltbedPaths,
    action: &ProgramAction,
    timeout: Duration,
) -> Result<Option<String>, String> {
    let (source_exe, target_path, expected_sha256) = match action {
        ProgramAction::Install {
            source_exe,
            target_path,
            sha256,
        } => (source_exe, target_path, sha256),
        ProgramAction::NoChange { .. } => return Ok(None),
        ProgramAction::Conflict { reason, .. } => return Err(reason.clone()),
    };

    ensure_private_dir(paths.root())
        .map_err(|err| format!("failed preparing Siltbed root: {err}"))?;
    let dir = programs_dir(paths);
    ensure_private_dir(&dir)
        .map_err(|err| format!("failed preparing programs directory: {err}"))?;

    // Guard against concurrent creation of a non-regular or mismatched target.
    match fs::symlink_metadata(target_path) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Ok(_) => {
            return Err(format!(
                "program destination {} already exists; aborting without overwriting",
                target_path.display()
            ));
        }
        Err(err) => {
            return Err(format!(
                "failed inspecting program destination {}: {}",
                target_path.display(),
                err.kind()
            ));
        }
    }

    let tmp_path = copy_to_sibling_temp(&dir, source_exe, expected_sha256)?;
    if let Err(err) = fs::rename(&tmp_path, target_path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!(
            "failed moving installed program into place: {}",
            err.kind()
        ));
    }
    if let Err(err) = fsync_dir(&dir) {
        let _ = fs::remove_file(target_path);
        return Err(format!("failed syncing programs directory: {err}"));
    }

    match verify_program_executable_with_timeout(target_path, timeout) {
        Ok(version_line) => Ok(Some(version_line)),
        Err(err) => {
            let _ = fs::remove_file(target_path);
            let _ = fsync_dir(&dir);
            Err(format!("installed program self-check failed: {err}"))
        }
    }
}

fn copy_to_sibling_temp(
    dir: &Path,
    source_exe: &Path,
    expected_sha256: &str,
) -> Result<PathBuf, String> {
    let mut src = File::open(source_exe)
        .map_err(|err| format!("failed opening current binary for copy: {}", err.kind()))?;
    let tmp_path = allocate_temp_path(dir, ".silt.tmp")
        .map_err(|err| format!("failed allocating temporary program file: {err}"))?;

    let mut opts = OpenOptions::new();
    opts.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(PROGRAM_FILE_MODE);
    }
    let mut dst = opts
        .open(&tmp_path)
        .map_err(|err| format!("failed creating temporary program file: {}", err.kind()))?;

    let copy_result = (|| -> Result<String, String> {
        let mut hasher = Sha256Stream::default();
        let mut buf = vec![0u8; COPY_BUF_BYTES];
        loop {
            let n = src
                .read(&mut buf)
                .map_err(|err| format!("failed reading current binary: {}", err.kind()))?;
            if n == 0 {
                break;
            }
            if let Some(slice) = buf.get(..n) {
                hasher.update(slice);
                dst.write_all(slice)
                    .map_err(|err| format!("failed writing installed program: {}", err.kind()))?;
            }
        }
        set_file_mode(&tmp_path, PROGRAM_FILE_MODE)
            .map_err(|err| format!("failed setting program permissions: {err}"))?;
        dst.sync_all()
            .map_err(|err| format!("failed syncing installed program: {}", err.kind()))?;
        Ok(hasher.finish_hex())
    })();

    // Ensure the writable handle is closed before the file is renamed or executed.
    drop(dst);

    match copy_result {
        Ok(actual_sha256) if actual_sha256 == expected_sha256 => Ok(tmp_path),
        Ok(_) => {
            let _ = fs::remove_file(&tmp_path);
            Err(String::from(
                "current binary changed while copying; aborting installation",
            ))
        }
        Err(err) => {
            let _ = fs::remove_file(&tmp_path);
            Err(err)
        }
    }
}

/// Remove older managed binaries in `<root>/programs/`, keeping `current_target`
/// and `previous_target` (if any). Only regular files matching `silt-<16-hex>` are deleted.
pub fn cleanup_old_programs(
    paths: &SiltbedPaths,
    current_target: &Path,
    previous_target: Option<&Path>,
) -> Result<Vec<PathBuf>, LedgerError> {
    let dir = programs_dir(paths);
    let entries = match fs::read_dir(&dir) {
        Ok(iter) => iter,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(source) => {
            return Err(LedgerError::Io {
                context: "read_programs_dir",
                source,
            });
        }
    };

    let bin_dir = paths.root().join("bin");
    let resolved_prev = previous_target.map(|p| {
        if p.is_absolute() {
            p.to_path_buf()
        } else {
            bin_dir.join(p)
        }
    });

    let mut removed = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|source| LedgerError::Io {
            context: "read_programs_entry",
            source,
        })?;
        let file_name = entry.file_name();
        let Some(name_str) = file_name.to_str() else {
            continue;
        };
        if !is_managed_program_filename(name_str) {
            continue;
        }
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.file_type().is_file() {
            continue;
        }
        if is_kept_program(&path, current_target) {
            continue;
        }
        if resolved_prev
            .as_deref()
            .is_some_and(|prev| is_kept_program(&path, prev))
        {
            continue;
        }
        if fs::remove_file(&path).is_ok() {
            removed.push(path);
        }
    }

    if !removed.is_empty() {
        fsync_dir(&dir)?;
    }
    Ok(removed)
}

fn is_kept_program(candidate: &Path, kept: &Path) -> bool {
    candidate == kept || crate::same_path_identity(candidate, kept)
}

/// Probe whether `memoryd` is currently running without spawning one.
pub async fn probe_running_daemon(paths: &SiltbedPaths) -> Option<HelloResponse> {
    if !paths.daemon_socket().exists() {
        return None;
    }
    let client = HumanClient::new(paths.clone());
    client.hello().await.ok()
}

/// Gracefully shut down a running `memoryd` via `HumanClient` and wait until its socket
/// and lock file are released. Never spawns a daemon.
///
/// Returns `Ok(true)` if a running daemon was stopped, `Ok(false)` if none was running.
pub async fn shutdown_running_daemon(
    paths: &SiltbedPaths,
    timeout: Duration,
) -> Result<bool, String> {
    if !paths.daemon_socket().exists() {
        return Ok(false);
    }
    let client = HumanClient::new(paths.clone());
    match client.shutdown().await {
        Ok(resp) if resp.accepted => {}
        Ok(_) => {
            return Err(String::from(
                "memoryd declined shutdown request; stop it manually with `silt stop`",
            ));
        }
        Err(ApiError::DaemonUnavailable { .. }) => return Ok(false),
        Err(err) => {
            return Err(format!(
                "failed to shut down running memoryd ({err}); stop it manually with `silt stop`"
            ));
        }
    }
    wait_daemon_stopped(paths, timeout).await?;
    Ok(true)
}

async fn wait_daemon_stopped(paths: &SiltbedPaths, timeout: Duration) -> Result<(), String> {
    let sock = paths.daemon_socket();
    let lock_path = paths.daemon_lock();
    let deadline = Instant::now() + timeout;
    let poll = Duration::from_millis(25);

    while Instant::now() < deadline {
        if !sock.exists() && is_daemon_lock_free(&lock_path) {
            return Ok(());
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        tokio::time::sleep(remaining.min(poll)).await;
    }

    if !sock.exists() && is_daemon_lock_free(&lock_path) {
        return Ok(());
    }
    Err(String::from(
        "timed out waiting for running memoryd to stop; stop it manually with `silt stop`",
    ))
}

fn is_daemon_lock_free(lock_path: &Path) -> bool {
    let file = match OpenOptions::new().read(true).write(true).open(lock_path) {
        Ok(f) => f,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return true,
        Err(_) => return false,
    };
    matches!(file.try_lock(), Ok(()))
}

/// Shut down an already-running daemon and start a fresh one using `stable_silt`.
pub async fn restart_daemon_after_update(
    paths: &SiltbedPaths,
    stable_silt: &Path,
    timeout: Duration,
) -> Result<HelloResponse, String> {
    let _ = shutdown_running_daemon(paths, timeout).await?;
    let client = HumanClient::new(paths.clone())
        .with_daemon_executable(stable_silt.to_path_buf())
        .with_spawn_timeout(timeout);
    client.hello().await.map_err(|err| {
        format!(
            "failed to start updated memoryd via {} ({err}); check logs or run `silt stop`",
            stable_silt.display()
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn managed_program_filename_validation() {
        assert!(is_managed_program_filename("silt-0123456789abcdef"));
        assert!(!is_managed_program_filename("silt-0123456789ABCDEF"));
        assert!(!is_managed_program_filename("silt-0123456789abcde"));
        assert!(!is_managed_program_filename("silt-0123456789abcdef0"));
        assert!(!is_managed_program_filename("silt-0123456789abcdeg"));
        assert!(!is_managed_program_filename(".silt.tmp.123.1"));
        assert!(!is_managed_program_filename("silt"));
        assert!(!is_managed_program_filename("other-0123456789abcdef"));
    }

    #[cfg(unix)]
    #[test]
    fn self_check_failure_and_timeout_remove_copied_file() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().unwrap();
        let paths = SiltbedPaths::from_root(tmp.path().join(".siltbed"));

        // Case 1: binary exits non-zero on `--version`.
        let bad_exe = tmp.path().join("bad-silt");
        fs::write(&bad_exe, "#!/bin/sh\nexit 1\n").unwrap();
        fs::set_permissions(&bad_exe, fs::Permissions::from_mode(0o755)).unwrap();

        let snap = read_program_snapshot(&paths, &bad_exe).unwrap();
        let action = plan_program(SetupMode::Install, &snap);
        assert!(matches!(action, ProgramAction::Install { .. }));
        let err = apply_program_install_with_timeout(&paths, &action, Duration::from_secs(2))
            .unwrap_err();
        assert!(err.contains("exited with status 1"), "{err}");
        assert!(
            !snap.target_path.exists(),
            "failed copy must be deleted after self-check failure"
        );

        // Case 2: binary hangs on `--version` -> times out and deletes copied file.
        let slow_exe = tmp.path().join("slow-silt");
        fs::write(&slow_exe, "#!/bin/sh\nsleep 5\n").unwrap();
        fs::set_permissions(&slow_exe, fs::Permissions::from_mode(0o755)).unwrap();

        let slow_snap = read_program_snapshot(&paths, &slow_exe).unwrap();
        let slow_action = plan_program(SetupMode::Install, &slow_snap);
        let err =
            apply_program_install_with_timeout(&paths, &slow_action, Duration::from_millis(150))
                .unwrap_err();
        assert!(err.contains("timed out"), "{err}");
        assert!(
            !slow_snap.target_path.exists(),
            "timed-out copy must be deleted"
        );
    }

    #[cfg(unix)]
    #[test]
    fn cleanup_deletes_only_old_managed_regular_files() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let tmp = tempfile::tempdir().unwrap();
        let paths = SiltbedPaths::from_root(tmp.path().join(".siltbed"));
        let dir = programs_dir(&paths);
        fs::create_dir_all(&dir).unwrap();

        let current = dir.join("silt-1111111111111111");
        let previous = dir.join("silt-2222222222222222");
        let older_a = dir.join("silt-3333333333333333");
        let older_b = dir.join("silt-4444444444444444");
        let custom_file = dir.join("notes.txt");
        let symlink_managed = dir.join("silt-5555555555555555");
        let subdir_managed = dir.join("silt-6666666666666666");

        for p in [&current, &previous, &older_a, &older_b, &custom_file] {
            fs::write(p, b"bin").unwrap();
            fs::set_permissions(p, fs::Permissions::from_mode(0o700)).unwrap();
        }
        symlink(&custom_file, &symlink_managed).unwrap();
        fs::create_dir_all(&subdir_managed).unwrap();

        let removed = cleanup_old_programs(&paths, &current, Some(&previous)).unwrap();
        assert_eq!(removed.len(), 2);
        assert!(current.exists());
        assert!(previous.exists());
        assert!(!older_a.exists());
        assert!(!older_b.exists());
        assert!(custom_file.exists());
        assert!(fs::symlink_metadata(&symlink_managed).is_ok());
        assert!(subdir_managed.is_dir());
    }
}
