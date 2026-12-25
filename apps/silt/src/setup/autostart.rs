//! macOS `launchd` `LaunchAgent` autostart planning, plist generation, safe file
//! updates/removal, and guarded `launchctl` invocation (Phase 1B §2.6).
//!
//! Compiles cleanly on non-macOS platforms where autostart reports unsupported.

use std::ffi::OsStr;
use std::fs::{self, OpenOptions};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::time::Duration;

use clap::ValueEnum;
use siltbed_core::hash::sha256_hex;
use siltbed_core::paths::SiltbedPaths;

use super::claude_cli::{find_in_path, is_executable_file, run_command_with_timeout};
use super::ledger::{
    LedgerAction, LedgerEntry, allocate_temp_path, append_ledger_entry, file_mode, fsync_dir,
    read_last_install_record, stable_silt_path, write_backup_file, write_sibling_temp_file,
};
use super::plan::{FileSnapshot, LastInstallRecord, SetupMode};
use super::program::{DAEMON_RESTART_TIMEOUT, shutdown_running_daemon};

/// macOS `LaunchAgent` job label.
pub const LAUNCHD_LABEL: &str = "io.github.wjiajian.siltbed.memoryd";
/// macOS `LaunchAgent` plist filename.
pub const LAUNCHD_PLIST_FILENAME: &str = "io.github.wjiajian.siltbed.memoryd.plist";
/// Default system `launchctl` binary path on macOS.
pub const SYSTEM_LAUNCHCTL_PATH: &str = "/bin/launchctl";
/// Hard wall-clock limit for each `launchctl` subprocess call.
pub const LAUNCHCTL_TIMEOUT: Duration = Duration::from_secs(15);

const PLIST_FILE_MODE: u32 = 0o644;
const LEDGER_CLIENT_NAME: &str = "launchd";

/// CLI value for `silt setup --autostart on|off`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum AutostartArg {
    #[value(name = "on")]
    On,
    #[value(name = "off")]
    Off,
}

/// Error returned when resolving `launchctl` safely.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LaunchctlResolveError {
    /// Refused to invoke system `/bin/launchctl` because `HOME` does not match
    /// the OS-registered user home directory (`getpwuid`).
    RefusedSystemLaunchctl,
    /// Resolved `launchctl` path does not exist or is not executable.
    NotFound,
}

impl LaunchctlResolveError {
    pub fn message(&self) -> String {
        match self {
            Self::RefusedSystemLaunchctl => String::from(
                "refusing to run system /bin/launchctl while HOME does not match the registered user home directory",
            ),
            Self::NotFound => String::from("`launchctl` executable was not found"),
        }
    }
}

/// Read-only status of the `LaunchAgent` service in `launchd`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LaunchdLoadState {
    Loaded,
    NotLoaded,
    SkippedIsolatedHome,
    Error(String),
}

/// Planned action for macOS `launchd` autostart.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AutostartAction {
    NoChange {
        reason: &'static str,
    },
    Enable {
        plist_path: PathBuf,
        new_bytes: Vec<u8>,
        after_sha256: String,
        currently_loaded: bool,
    },
    Update {
        plist_path: PathBuf,
        before_sha256: String,
        before_mode: Option<u32>,
        new_bytes: Vec<u8>,
        after_sha256: String,
        currently_loaded: bool,
    },
    LoadOnly {
        plist_path: PathBuf,
    },
    Disable {
        plist_path: PathBuf,
        before_sha256: String,
        before_mode: Option<u32>,
        currently_loaded: bool,
    },
    DisableUnloadOnly {
        plist_path: PathBuf,
    },
    DisableKeepModified {
        plist_path: PathBuf,
        currently_loaded: bool,
        reason: String,
    },
    Conflict {
        plist_path: PathBuf,
        reason: String,
    },
    Skipped {
        reason: String,
    },
    Unsupported {
        reason: String,
    },
    Error {
        detail: String,
    },
}

impl AutostartAction {
    pub const fn requires_write(&self) -> bool {
        matches!(
            self,
            Self::Enable { .. }
                | Self::Update { .. }
                | Self::LoadOnly { .. }
                | Self::Disable { .. }
                | Self::DisableUnloadOnly { .. }
                | Self::DisableKeepModified {
                    currently_loaded: true,
                    ..
                }
        )
    }

    pub const fn is_problem(&self) -> bool {
        matches!(
            self,
            Self::DisableKeepModified { .. }
                | Self::Conflict { .. }
                | Self::Unsupported { .. }
                | Self::Error { .. }
        )
    }
}

/// Read-only diagnostics snapshot for `silt doctor`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutostartDoctorStatus {
    pub supported: bool,
    pub plist_status: String,
    pub load_state: LaunchdLoadState,
    pub has_error: bool,
}

/// Path to the user's Siltbed `LaunchAgent` plist under `user_home`.
pub fn plist_path(user_home: &Path) -> PathBuf {
    user_home
        .join("Library")
        .join("LaunchAgents")
        .join(LAUNCHD_PLIST_FILENAME)
}

/// Render the deterministic macOS `LaunchAgent` plist XML for `<root>/bin/silt daemon --detached`.
///
/// Sets `RunAtLoad`, `WorkingDirectory`, and `ProcessType = Interactive`, and intentionally
/// omits `KeepAlive` (Phase 1B §2.6). XML special characters in paths are escaped.
pub fn render_launchd_plist(silt_bin: &str, working_dir: &str) -> String {
    let escaped_bin = xml_escape(silt_bin);
    let escaped_dir = xml_escape(working_dir);
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
         <plist version=\"1.0\">\n\
         <dict>\n\
         \t<key>Label</key>\n\
         \t<string>{LAUNCHD_LABEL}</string>\n\
         \t<key>ProgramArguments</key>\n\
         \t<array>\n\
         \t\t<string>{escaped_bin}</string>\n\
         \t\t<string>daemon</string>\n\
         \t\t<string>--detached</string>\n\
         \t</array>\n\
         \t<key>RunAtLoad</key>\n\
         \t<true/>\n\
         \t<key>WorkingDirectory</key>\n\
         \t<string>{escaped_dir}</string>\n\
         \t<key>ProcessType</key>\n\
         \t<string>Interactive</string>\n\
         </dict>\n\
         </plist>\n"
    )
}

fn xml_escape(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            other => out.push(other),
        }
    }
    out
}

/// Resolve `launchctl` from `PATH` (falling back to `/bin/launchctl`), refusing to return
/// the system `/bin/launchctl` whenever `user_home` does not match the OS-registered home
/// directory from `getpwuid` (active in all builds, debug and release).
pub fn resolve_launchctl(
    user_home: &Path,
    path_var: Option<&OsStr>,
) -> Result<PathBuf, LaunchctlResolveError> {
    resolve_launchctl_against(
        user_home,
        crate::real_home_dir().as_deref(),
        path_var,
        Path::new(SYSTEM_LAUNCHCTL_PATH),
    )
}

fn resolve_launchctl_against(
    user_home: &Path,
    real_home: Option<&Path>,
    path_var: Option<&OsStr>,
    system_launchctl: &Path,
) -> Result<PathBuf, LaunchctlResolveError> {
    let candidate =
        find_in_path("launchctl", path_var).unwrap_or_else(|| system_launchctl.to_path_buf());
    let is_system = crate::same_path_identity(&candidate, system_launchctl);
    let home_matches_real = real_home.is_some_and(|rh| crate::same_path_identity(user_home, rh));
    if is_system && !home_matches_real {
        return Err(LaunchctlResolveError::RefusedSystemLaunchctl);
    }
    if !is_executable_file(&candidate) {
        return Err(LaunchctlResolveError::NotFound);
    }
    Ok(candidate)
}

fn current_uid() -> u32 {
    #[cfg(unix)]
    {
        // SAFETY: `getuid` takes no pointers and always succeeds.
        #[allow(unsafe_code)]
        unsafe {
            libc::getuid()
        }
    }
    #[cfg(not(unix))]
    {
        0
    }
}

fn gui_domain(uid: u32) -> String {
    format!("gui/{uid}")
}

fn service_target(uid: u32) -> String {
    format!("gui/{uid}/{LAUNCHD_LABEL}")
}

/// Read-only check of whether the Siltbed `LaunchAgent` is loaded in `launchd`.
///
/// Only runs `launchctl print`; never mutates state and never runs system `/bin/launchctl`
/// when `user_home` is isolated from the OS-registered home directory.
pub fn probe_launchd_loaded(user_home: &Path, path_var: Option<&OsStr>) -> LaunchdLoadState {
    if !cfg!(target_os = "macos") {
        return LaunchdLoadState::NotLoaded;
    }
    match resolve_launchctl(user_home, path_var) {
        Ok(bin) => probe_launchd_loaded_with_bin(&bin),
        Err(LaunchctlResolveError::RefusedSystemLaunchctl) => LaunchdLoadState::SkippedIsolatedHome,
        Err(err) => LaunchdLoadState::Error(err.message()),
    }
}

fn probe_launchd_loaded_with_bin(launchctl: &Path) -> LaunchdLoadState {
    let target = service_target(current_uid());
    let res = match run_command_with_timeout(
        launchctl,
        &["print", &target],
        LAUNCHCTL_TIMEOUT,
        "`launchctl`",
    ) {
        Ok(r) => r,
        Err(msg) => return LaunchdLoadState::Error(msg),
    };
    if res.timed_out {
        return LaunchdLoadState::Error(format!(
            "`launchctl print` timed out after {}s",
            LAUNCHCTL_TIMEOUT.as_secs()
        ));
    }
    match res.exit_code {
        Some(0) => LaunchdLoadState::Loaded,
        Some(_) => LaunchdLoadState::NotLoaded,
        None => LaunchdLoadState::Error(String::from("`launchctl print` terminated by signal")),
    }
}

enum PlistEntry {
    Absent,
    Regular {
        bytes: Vec<u8>,
        sha256: String,
        mode: Option<u32>,
    },
    Conflict(String),
    Unreadable(String),
}

/// Inspect `plist_path` without following symlinks; reject symlinks and any non-regular file.
fn inspect_plist_entry(plist_path: &Path) -> PlistEntry {
    let lmeta = match fs::symlink_metadata(plist_path) {
        Ok(m) => m,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return PlistEntry::Absent,
        Err(err) => return PlistEntry::Unreadable(format!("cannot stat file: {}", err.kind())),
    };
    if lmeta.file_type().is_symlink() {
        return PlistEntry::Conflict(String::from(
            "plist path is a symlink; refusing to follow or modify it",
        ));
    }
    if !lmeta.file_type().is_file() {
        return PlistEntry::Conflict(String::from("plist path is not a regular file"));
    }

    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW);
    }
    let mut file = match opts.open(plist_path) {
        Ok(f) => f,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return PlistEntry::Absent,
        #[cfg(unix)]
        Err(err) if err.raw_os_error() == Some(libc::ELOOP) => {
            return PlistEntry::Conflict(String::from(
                "plist path is a symlink; refusing to follow or modify it",
            ));
        }
        Err(err) => return PlistEntry::Unreadable(format!("cannot open file: {}", err.kind())),
    };
    let meta = match file.metadata() {
        Ok(m) => m,
        Err(err) => return PlistEntry::Unreadable(format!("cannot inspect file: {}", err.kind())),
    };
    if !meta.file_type().is_file() {
        return PlistEntry::Conflict(String::from("plist path is not a regular file"));
    }
    let mut bytes = Vec::new();
    if let Err(err) = file.read_to_end(&mut bytes) {
        return PlistEntry::Unreadable(format!("cannot read file: {}", err.kind()));
    }
    let sha256 = sha256_hex(&bytes);
    let mode = file_mode(&meta);
    PlistEntry::Regular {
        bytes,
        sha256,
        mode,
    }
}

fn verify_plist_absent(plist_path: &Path) -> Result<(), String> {
    match inspect_plist_entry(plist_path) {
        PlistEntry::Absent => Ok(()),
        PlistEntry::Conflict(reason) => Err(format!(
            "{} conflict before write: {reason}",
            plist_path.display()
        )),
        PlistEntry::Regular { .. } => Err(format!(
            "{} appeared on disk before write; skipped without overwriting",
            plist_path.display()
        )),
        PlistEntry::Unreadable(reason) => Err(format!(
            "cannot inspect {} before write: {reason}",
            plist_path.display()
        )),
    }
}

fn verify_plist_regular_unchanged(
    plist_path: &Path,
    expected_sha256: &str,
    expected_mode: Option<u32>,
) -> Result<Vec<u8>, String> {
    match inspect_plist_entry(plist_path) {
        PlistEntry::Regular {
            bytes,
            sha256,
            mode,
        } if sha256 == expected_sha256 && mode == expected_mode => Ok(bytes),
        PlistEntry::Conflict(reason) => Err(format!(
            "{} conflict before write: {reason}",
            plist_path.display()
        )),
        PlistEntry::Absent => Err(format!(
            "{} disappeared on disk before write; leaving untouched",
            plist_path.display()
        )),
        PlistEntry::Regular { .. } => Err(format!(
            "{} changed on disk before write; leaving untouched",
            plist_path.display()
        )),
        PlistEntry::Unreadable(reason) => Err(format!(
            "cannot inspect {} before write: {reason}",
            plist_path.display()
        )),
    }
}

fn verify_plist_is_regular_file(plist_path: &Path) -> Result<(), String> {
    match inspect_plist_entry(plist_path) {
        PlistEntry::Regular { .. } => Ok(()),
        PlistEntry::Conflict(reason) => Err(format!(
            "{} conflict before load: {reason}",
            plist_path.display()
        )),
        PlistEntry::Absent => Err(format!("{} disappeared before load", plist_path.display())),
        PlistEntry::Unreadable(reason) => Err(format!(
            "cannot inspect {} before load: {reason}",
            plist_path.display()
        )),
    }
}

/// Inspect on-disk plist and (only when needed) read-only `launchd` state to plan autostart.
pub fn build_autostart_plan(
    paths: &SiltbedPaths,
    user_home: &Path,
    mode: SetupMode,
    requested: Option<AutostartArg>,
    silt_bin: &str,
    path_var: Option<&OsStr>,
) -> Result<AutostartAction, String> {
    if !cfg!(target_os = "macos") {
        return Ok(if requested.is_some() {
            AutostartAction::Unsupported {
                reason: String::from("launchd autostart is only supported on macOS"),
            }
        } else {
            AutostartAction::NoChange {
                reason: "unsupported on this platform",
            }
        });
    }

    let Some(root_str) = paths.root().to_str() else {
        return Err(String::from("Siltbed home path must be valid UTF-8"));
    };

    let plist = plist_path(user_home);
    let expected_bytes = render_launchd_plist(silt_bin, root_str).into_bytes();
    let snapshot = match inspect_plist_entry(&plist) {
        PlistEntry::Absent => FileSnapshot::Absent,
        PlistEntry::Regular {
            bytes,
            sha256,
            mode: file_mode,
        } => FileSnapshot::Present {
            bytes,
            sha256,
            mode: file_mode,
            effective_path: plist.clone(),
            is_symlink: false,
        },
        PlistEntry::Conflict(reason) => {
            return Ok(AutostartAction::Conflict {
                plist_path: plist,
                reason,
            });
        }
        PlistEntry::Unreadable(reason) => FileSnapshot::Unreadable(reason),
    };

    let last_install = match &snapshot {
        FileSnapshot::Present { .. } => read_last_install_record(paths, &plist, &plist)
            .map_err(|err| format!("failed reading setup ledger: {err}"))?,
        _ => None,
    };

    let needs_launchctl = match (mode, requested, &snapshot) {
        (_, _, FileSnapshot::Unreadable(_))
        | (SetupMode::Install, None, FileSnapshot::Absent)
        | (SetupMode::Uninstall, _, FileSnapshot::Absent) => false,
        (SetupMode::Install, None, FileSnapshot::Present { bytes, .. })
            if *bytes == expected_bytes =>
        {
            false
        }
        _ => true,
    };

    let currently_loaded = if needs_launchctl {
        let launchctl = match resolve_launchctl(user_home, path_var) {
            Ok(bin) => bin,
            Err(err) => {
                return Ok(AutostartAction::Error {
                    detail: err.message(),
                });
            }
        };
        match probe_launchd_loaded_with_bin(&launchctl) {
            LaunchdLoadState::Loaded => true,
            LaunchdLoadState::NotLoaded => false,
            LaunchdLoadState::SkippedIsolatedHome => {
                return Ok(AutostartAction::Error {
                    detail: LaunchctlResolveError::RefusedSystemLaunchctl.message(),
                });
            }
            LaunchdLoadState::Error(detail) => {
                return Ok(AutostartAction::Error { detail });
            }
        }
    } else {
        false
    };

    Ok(plan_autostart_from_snapshot(
        mode,
        requested,
        plist,
        expected_bytes,
        &snapshot,
        last_install.as_ref(),
        currently_loaded,
    ))
}

/// Pure planning function for macOS `launchd` autostart given a file snapshot and loaded state.
pub fn plan_autostart_from_snapshot(
    mode: SetupMode,
    requested: Option<AutostartArg>,
    plist_path: PathBuf,
    expected_bytes: Vec<u8>,
    snapshot: &FileSnapshot,
    last_install: Option<&LastInstallRecord>,
    currently_loaded: bool,
) -> AutostartAction {
    let after_sha256 = sha256_hex(&expected_bytes);

    if let FileSnapshot::Unreadable(reason) = snapshot {
        return AutostartAction::Error {
            detail: format!("cannot inspect {}: {reason}", plist_path.display()),
        };
    }
    if matches!(
        snapshot,
        FileSnapshot::Present {
            is_symlink: true,
            ..
        }
    ) {
        return AutostartAction::Conflict {
            plist_path,
            reason: String::from("plist path is a symlink; refusing to follow or modify it"),
        };
    }

    let disable_mode = mode == SetupMode::Uninstall || requested == Some(AutostartArg::Off);
    if disable_mode {
        return plan_autostart_disable(
            plist_path,
            &expected_bytes,
            snapshot,
            last_install,
            currently_loaded,
        );
    }

    // Install mode with `--autostart on` or omitted (`None`).
    match (requested, snapshot) {
        (None, FileSnapshot::Absent) => AutostartAction::NoChange { reason: "disabled" },
        (None, FileSnapshot::Present { bytes, .. }) if *bytes == expected_bytes => {
            AutostartAction::NoChange {
                reason: "already up to date",
            }
        }
        (Some(AutostartArg::On), FileSnapshot::Absent) => AutostartAction::Enable {
            plist_path,
            new_bytes: expected_bytes,
            after_sha256,
            currently_loaded,
        },
        (Some(AutostartArg::On), FileSnapshot::Present { bytes, .. })
            if *bytes == expected_bytes =>
        {
            if currently_loaded {
                AutostartAction::NoChange {
                    reason: "already enabled and loaded",
                }
            } else {
                AutostartAction::LoadOnly { plist_path }
            }
        }
        (
            None | Some(AutostartArg::On),
            FileSnapshot::Present {
                sha256,
                mode: file_mode,
                ..
            },
        ) => AutostartAction::Update {
            plist_path,
            before_sha256: sha256.clone(),
            before_mode: *file_mode,
            new_bytes: expected_bytes,
            after_sha256,
            currently_loaded,
        },
        (Some(AutostartArg::Off), _) | (_, FileSnapshot::Unreadable(_)) => {
            unreachable!("handled above")
        }
    }
}

fn plan_autostart_disable(
    plist_path: PathBuf,
    expected_bytes: &[u8],
    snapshot: &FileSnapshot,
    last_install: Option<&LastInstallRecord>,
    currently_loaded: bool,
) -> AutostartAction {
    match snapshot {
        FileSnapshot::Absent => {
            if currently_loaded {
                AutostartAction::DisableUnloadOnly { plist_path }
            } else {
                AutostartAction::NoChange {
                    reason: "already disabled",
                }
            }
        }
        FileSnapshot::Present {
            bytes,
            sha256,
            mode: file_mode,
            ..
        } => {
            let matches_ours = bytes.as_slice() == expected_bytes
                || last_install.is_some_and(|rec| rec.after_sha256 == *sha256);
            if matches_ours {
                AutostartAction::Disable {
                    plist_path,
                    before_sha256: sha256.clone(),
                    before_mode: *file_mode,
                    currently_loaded,
                }
            } else {
                AutostartAction::DisableKeepModified {
                    plist_path,
                    currently_loaded,
                    reason: String::from(
                        "plist content differs from what Siltbed wrote; leaving file untouched",
                    ),
                }
            }
        }
        FileSnapshot::Unreadable(_) => unreachable!("handled by caller"),
    }
}

/// Outcome of executing a planned `AutostartAction`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutostartApplyReport {
    pub summary: Option<String>,
    pub backup_file: Option<String>,
}

/// Execute a planned `AutostartAction`.
///
/// Order on enable/update: write plist -> `launchctl bootout` if loaded -> shut down running
/// daemon -> `launchctl bootstrap gui/<uid>`.
/// Order on disable: `launchctl bootout` if loaded -> verify & safely remove plist if unmodified.
pub async fn apply_autostart_plan(
    paths: &SiltbedPaths,
    user_home: &Path,
    path_var: Option<&OsStr>,
    action: &AutostartAction,
    now_ms: i64,
) -> Result<AutostartApplyReport, String> {
    if !action.requires_write() {
        return Ok(AutostartApplyReport {
            summary: None,
            backup_file: None,
        });
    }

    let launchctl = resolve_launchctl(user_home, path_var).map_err(|err| err.message())?;
    let uid = current_uid();

    match action {
        AutostartAction::Enable {
            plist_path,
            new_bytes,
            after_sha256,
            currently_loaded,
        } => {
            write_new_plist(paths, plist_path, new_bytes, after_sha256, now_ms)?;
            reload_launchd_service(paths, &launchctl, uid, plist_path, *currently_loaded).await?;
            Ok(AutostartApplyReport {
                summary: Some(format!(
                    "enabled launchd autostart ({})",
                    plist_path.display()
                )),
                backup_file: None,
            })
        }
        AutostartAction::Update {
            plist_path,
            before_sha256,
            before_mode,
            new_bytes,
            after_sha256,
            currently_loaded,
        } => {
            let backup_file = update_existing_plist(
                paths,
                plist_path,
                before_sha256,
                *before_mode,
                new_bytes,
                after_sha256,
                now_ms,
            )?;
            reload_launchd_service(paths, &launchctl, uid, plist_path, *currently_loaded).await?;
            Ok(AutostartApplyReport {
                summary: Some(format!(
                    "updated launchd autostart ({})",
                    plist_path.display()
                )),
                backup_file: Some(backup_file),
            })
        }
        AutostartAction::LoadOnly { plist_path } => {
            verify_plist_is_regular_file(plist_path)?;
            reload_launchd_service(paths, &launchctl, uid, plist_path, false).await?;
            Ok(AutostartApplyReport {
                summary: Some(format!(
                    "loaded launchd autostart ({})",
                    plist_path.display()
                )),
                backup_file: None,
            })
        }
        AutostartAction::Disable { .. }
        | AutostartAction::DisableUnloadOnly { .. }
        | AutostartAction::DisableKeepModified { .. } => {
            apply_autostart_disable(paths, &launchctl, uid, action, now_ms)
        }
        _ => Ok(AutostartApplyReport {
            summary: None,
            backup_file: None,
        }),
    }
}

fn apply_autostart_disable(
    paths: &SiltbedPaths,
    launchctl: &Path,
    uid: u32,
    action: &AutostartAction,
    now_ms: i64,
) -> Result<AutostartApplyReport, String> {
    match action {
        AutostartAction::Disable {
            plist_path,
            before_sha256,
            before_mode,
            currently_loaded,
        } => {
            // Re-verify regular-file status and content before touching launchd or the file.
            verify_plist_regular_unchanged(plist_path, before_sha256, *before_mode)?;
            if *currently_loaded {
                run_launchctl_bootout(launchctl, uid)?;
            }
            remove_owned_plist(paths, plist_path, before_sha256, *before_mode, now_ms)?;
            Ok(AutostartApplyReport {
                summary: Some(format!(
                    "disabled launchd autostart and removed {}",
                    plist_path.display()
                )),
                backup_file: None,
            })
        }
        AutostartAction::DisableUnloadOnly { .. } => {
            run_launchctl_bootout(launchctl, uid)?;
            Ok(AutostartApplyReport {
                summary: Some(String::from("unloaded launchd autostart service")),
                backup_file: None,
            })
        }
        AutostartAction::DisableKeepModified {
            plist_path,
            currently_loaded,
            reason,
        } => {
            if *currently_loaded {
                run_launchctl_bootout(launchctl, uid)?;
            }
            Err(format!("{} ({reason})", plist_path.display()))
        }
        _ => Ok(AutostartApplyReport {
            summary: None,
            backup_file: None,
        }),
    }
}

async fn reload_launchd_service(
    paths: &SiltbedPaths,
    launchctl: &Path,
    uid: u32,
    plist_path: &Path,
    currently_loaded: bool,
) -> Result<(), String> {
    if currently_loaded {
        run_launchctl_bootout(launchctl, uid)?;
    }
    let _ = shutdown_running_daemon(paths, DAEMON_RESTART_TIMEOUT).await?;
    run_launchctl_bootstrap(launchctl, uid, plist_path)
}

/// Read-only diagnostics for `silt doctor`.
pub fn inspect_autostart_doctor(
    paths: &SiltbedPaths,
    user_home: &Path,
    path_var: Option<&OsStr>,
) -> AutostartDoctorStatus {
    if !cfg!(target_os = "macos") {
        return AutostartDoctorStatus {
            supported: false,
            plist_status: String::from("unsupported (macOS only)"),
            load_state: LaunchdLoadState::NotLoaded,
            has_error: false,
        };
    }

    let plist = plist_path(user_home);
    let expected_bytes = stable_silt_path(paths)
        .to_str()
        .zip(paths.root().to_str())
        .map(|(bin, root)| render_launchd_plist(bin, root).into_bytes());

    let mut has_error = false;
    let plist_status = match inspect_plist_entry(&plist) {
        PlistEntry::Absent => String::from("disabled (plist absent)"),
        PlistEntry::Conflict(reason) => {
            has_error = true;
            format!("CONFLICT ({reason})")
        }
        PlistEntry::Unreadable(reason) => {
            has_error = true;
            format!("ERROR ({reason})")
        }
        PlistEntry::Regular { bytes, sha256, .. } => {
            if expected_bytes.as_deref() == Some(bytes.as_slice()) {
                String::from("enabled")
            } else {
                let matches_ledger = read_last_install_record(paths, &plist, &plist)
                    .ok()
                    .flatten()
                    .is_some_and(|rec| rec.after_sha256 == sha256);
                if matches_ledger {
                    String::from("enabled (outdated plist)")
                } else {
                    String::from("enabled (modified plist)")
                }
            }
        }
    };

    let load_state = probe_launchd_loaded(user_home, path_var);
    AutostartDoctorStatus {
        supported: true,
        plist_status,
        load_state,
        has_error,
    }
}

fn run_launchctl_bootout(launchctl: &Path, uid: u32) -> Result<(), String> {
    let target = service_target(uid);
    let res = run_command_with_timeout(
        launchctl,
        &["bootout", &target],
        LAUNCHCTL_TIMEOUT,
        "`launchctl`",
    )?;
    if res.timed_out {
        return Err(format!(
            "`launchctl bootout` timed out after {}s",
            LAUNCHCTL_TIMEOUT.as_secs()
        ));
    }
    match res.exit_code {
        Some(0) => Ok(()),
        Some(code) => Err(format!("`launchctl bootout` exited with status {code}")),
        None => Err(String::from("`launchctl bootout` terminated by signal")),
    }
}

fn run_launchctl_bootstrap(launchctl: &Path, uid: u32, plist_path: &Path) -> Result<(), String> {
    let domain = gui_domain(uid);
    let Some(plist_str) = plist_path.to_str() else {
        return Err(String::from("LaunchAgent plist path must be valid UTF-8"));
    };
    let res = run_command_with_timeout(
        launchctl,
        &["bootstrap", &domain, plist_str],
        LAUNCHCTL_TIMEOUT,
        "`launchctl`",
    )?;
    if res.timed_out {
        return Err(format!(
            "`launchctl bootstrap` timed out after {}s",
            LAUNCHCTL_TIMEOUT.as_secs()
        ));
    }
    match res.exit_code {
        Some(0) => Ok(()),
        Some(code) => Err(format!("`launchctl bootstrap` exited with status {code}")),
        None => Err(String::from("`launchctl bootstrap` terminated by signal")),
    }
}

fn write_new_plist(
    paths: &SiltbedPaths,
    plist_path: &Path,
    new_bytes: &[u8],
    after_sha256: &str,
    now_ms: i64,
) -> Result<(), String> {
    verify_plist_absent(plist_path)?;
    let parent = plist_path.parent().ok_or_else(|| {
        format!(
            "plist path has no parent directory: {}",
            plist_path.display()
        )
    })?;
    fs::create_dir_all(parent)
        .map_err(|err| format!("failed creating LaunchAgents directory: {}", err.kind()))?;

    let tmp_path = write_sibling_temp_file(parent, new_bytes, PLIST_FILE_MODE)
        .map_err(|err| format!("failed writing temporary plist: {err}"))?;

    if let Err(err) = verify_plist_absent(plist_path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }
    if let Err(err) = fs::rename(&tmp_path, plist_path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!("failed installing plist: {}", err.kind()));
    }
    fsync_dir(parent).map_err(|err| format!("failed syncing LaunchAgents directory: {err}"))?;

    append_ledger_entry(
        paths,
        &LedgerEntry {
            timestamp_ms: now_ms,
            action: LedgerAction::Install,
            client: String::from(LEDGER_CLIENT_NAME),
            logical_path: plist_path.display().to_string(),
            effective_path: plist_path.display().to_string(),
            before_existed: false,
            before_sha256: None,
            after_sha256: Some(after_sha256.to_string()),
            backup_file: None,
        },
    )
    .map_err(|err| format!("failed recording plist ledger entry: {err}"))?;
    Ok(())
}

fn update_existing_plist(
    paths: &SiltbedPaths,
    plist_path: &Path,
    before_sha256: &str,
    before_mode: Option<u32>,
    new_bytes: &[u8],
    after_sha256: &str,
    now_ms: i64,
) -> Result<String, String> {
    let current_bytes = verify_plist_regular_unchanged(plist_path, before_sha256, before_mode)?;

    let backup_name = write_backup_file(
        paths,
        LEDGER_CLIENT_NAME,
        plist_path,
        &current_bytes,
        now_ms,
    )
    .map_err(|err| format!("failed backing up existing plist: {err}"))?;

    let parent = plist_path.parent().ok_or_else(|| {
        format!(
            "plist path has no parent directory: {}",
            plist_path.display()
        )
    })?;
    let tmp_path = write_sibling_temp_file(parent, new_bytes, PLIST_FILE_MODE)
        .map_err(|err| format!("failed writing temporary plist: {err}"))?;

    if let Err(err) = verify_plist_regular_unchanged(plist_path, before_sha256, before_mode) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }

    if let Err(err) = fs::rename(&tmp_path, plist_path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!("failed updating plist: {}", err.kind()));
    }
    fsync_dir(parent).map_err(|err| format!("failed syncing LaunchAgents directory: {err}"))?;

    append_ledger_entry(
        paths,
        &LedgerEntry {
            timestamp_ms: now_ms,
            action: LedgerAction::Install,
            client: String::from(LEDGER_CLIENT_NAME),
            logical_path: plist_path.display().to_string(),
            effective_path: plist_path.display().to_string(),
            before_existed: true,
            before_sha256: Some(before_sha256.to_string()),
            after_sha256: Some(after_sha256.to_string()),
            backup_file: Some(backup_name.clone()),
        },
    )
    .map_err(|err| format!("failed recording plist ledger entry: {err}"))?;
    Ok(backup_name)
}

fn remove_owned_plist(
    paths: &SiltbedPaths,
    plist_path: &Path,
    before_sha256: &str,
    before_mode: Option<u32>,
    now_ms: i64,
) -> Result<(), String> {
    let _ = verify_plist_regular_unchanged(plist_path, before_sha256, before_mode)?;

    let parent = plist_path.parent().ok_or_else(|| {
        format!(
            "plist path has no parent directory: {}",
            plist_path.display()
        )
    })?;
    // Move to a sibling staging path first so we verify and unlink the exact same inode.
    let staged_path = allocate_temp_path(parent, ".siltbed.plist.remove.tmp")
        .map_err(|err| format!("failed staging plist removal: {err}"))?;
    if let Err(err) = fs::rename(plist_path, &staged_path) {
        if err.kind() == io::ErrorKind::NotFound {
            return Err(format!(
                "{} disappeared before removal",
                plist_path.display()
            ));
        }
        return Err(format!("failed staging plist removal: {}", err.kind()));
    }

    let (staged_is_regular, staged_matches) = match fs::symlink_metadata(&staged_path) {
        Ok(meta) if meta.file_type().is_file() => {
            let matches = file_mode(&meta) == before_mode
                && fs::read(&staged_path).is_ok_and(|bytes| sha256_hex(&bytes) == before_sha256);
            (true, matches)
        }
        _ => (false, false),
    };

    if !staged_matches {
        if staged_is_regular && fs::hard_link(&staged_path, plist_path).is_ok() {
            let _ = fs::remove_file(&staged_path);
            let _ = fsync_dir(parent);
            return Err(format!(
                "{} changed on disk before removal; restored untouched",
                plist_path.display()
            ));
        }
        let _ = fsync_dir(parent);
        return Err(format!(
            "{} changed on disk before removal; preserved moved file at {}",
            plist_path.display(),
            staged_path.display()
        ));
    }

    fs::remove_file(&staged_path)
        .map_err(|err| format!("failed removing plist: {}", err.kind()))?;
    fsync_dir(parent).map_err(|err| format!("failed syncing LaunchAgents directory: {err}"))?;

    append_ledger_entry(
        paths,
        &LedgerEntry {
            timestamp_ms: now_ms,
            action: LedgerAction::UninstallRemove,
            client: String::from(LEDGER_CLIENT_NAME),
            logical_path: plist_path.display().to_string(),
            effective_path: plist_path.display().to_string(),
            before_existed: true,
            before_sha256: Some(before_sha256.to_string()),
            after_sha256: None,
            backup_file: None,
        },
    )
    .map_err(|err| format!("failed recording plist removal in ledger: {err}"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_plist_with_escaped_paths_and_no_keep_alive() {
        let xml = render_launchd_plist(
            "/Users/a&b/<c>\"'/.siltbed/bin/silt",
            "/Users/a&b/<c>\"'/.siltbed",
        );
        assert!(xml.contains("<string>io.github.wjiajian.siltbed.memoryd</string>"));
        assert!(
            xml.contains("<string>/Users/a&amp;b/&lt;c&gt;&quot;&apos;/.siltbed/bin/silt</string>")
        );
        assert!(xml.contains("<string>daemon</string>"));
        assert!(xml.contains("<string>--detached</string>"));
        assert!(xml.contains("<key>RunAtLoad</key>\n\t<true/>"));
        assert!(xml.contains("<key>WorkingDirectory</key>\n\t<string>/Users/a&amp;b/&lt;c&gt;&quot;&apos;/.siltbed</string>"));
        assert!(xml.contains("<key>ProcessType</key>\n\t<string>Interactive</string>"));
        assert!(!xml.contains("KeepAlive"));
    }

    #[cfg(unix)]
    #[test]
    fn refuses_system_launchctl_when_home_differs_from_real_home() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let tmp = tempfile::tempdir().unwrap();
        let real_home = tmp.path().join("real-home");
        let temp_home = tmp.path().join("temp-home");
        let sys_dir = tmp.path().join("sys-bin");
        let fake_dir = tmp.path().join("fake-bin");
        let alias_dir = tmp.path().join("alias-bin");
        for d in [&real_home, &temp_home, &sys_dir, &fake_dir, &alias_dir] {
            fs::create_dir_all(d).unwrap();
        }

        let sys_launchctl = sys_dir.join("launchctl");
        fs::write(&sys_launchctl, "#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(&sys_launchctl, fs::Permissions::from_mode(0o755)).unwrap();

        let fake_launchctl = fake_dir.join("launchctl");
        fs::write(&fake_launchctl, "#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(&fake_launchctl, fs::Permissions::from_mode(0o755)).unwrap();

        // Symlink pointing to the system launchctl must also be detected and refused.
        let alias_launchctl = alias_dir.join("launchctl");
        symlink(&sys_launchctl, &alias_launchctl).unwrap();

        // Isolated HOME + empty PATH (falls back to system launchctl) -> Refused.
        assert_eq!(
            resolve_launchctl_against(&temp_home, Some(&real_home), None, &sys_launchctl),
            Err(LaunchctlResolveError::RefusedSystemLaunchctl)
        );
        // Isolated HOME + PATH containing system launchctl -> Refused.
        assert_eq!(
            resolve_launchctl_against(
                &temp_home,
                Some(&real_home),
                Some(sys_dir.as_os_str()),
                &sys_launchctl
            ),
            Err(LaunchctlResolveError::RefusedSystemLaunchctl)
        );
        // Isolated HOME + PATH containing symlink to system launchctl -> Refused.
        assert_eq!(
            resolve_launchctl_against(
                &temp_home,
                Some(&real_home),
                Some(alias_dir.as_os_str()),
                &sys_launchctl
            ),
            Err(LaunchctlResolveError::RefusedSystemLaunchctl)
        );
        // Unknown real_home (None) + system launchctl -> fail closed -> Refused.
        assert_eq!(
            resolve_launchctl_against(&real_home, None, None, &sys_launchctl),
            Err(LaunchctlResolveError::RefusedSystemLaunchctl)
        );
        // Isolated HOME + fake launchctl on PATH -> Allowed.
        assert_eq!(
            resolve_launchctl_against(
                &temp_home,
                Some(&real_home),
                Some(fake_dir.as_os_str()),
                &sys_launchctl
            ),
            Ok(fake_launchctl)
        );
        // Real HOME + system launchctl -> Allowed.
        assert_eq!(
            resolve_launchctl_against(&real_home, Some(&real_home), None, &sys_launchctl),
            Ok(sys_launchctl)
        );
    }

    #[test]
    fn pure_autostart_planning_handles_install_and_update() {
        let plist =
            PathBuf::from("/tmp/u/Library/LaunchAgents/io.github.wjiajian.siltbed.memoryd.plist");
        let expected =
            render_launchd_plist("/tmp/u/.siltbed/bin/silt", "/tmp/u/.siltbed").into_bytes();

        // Omitted + absent -> NoChange.
        assert!(matches!(
            plan_autostart_from_snapshot(
                SetupMode::Install,
                None,
                plist.clone(),
                expected.clone(),
                &FileSnapshot::Absent,
                None,
                false,
            ),
            AutostartAction::NoChange { .. }
        ));

        // --autostart on + absent -> Enable.
        assert!(matches!(
            plan_autostart_from_snapshot(
                SetupMode::Install,
                Some(AutostartArg::On),
                plist.clone(),
                expected.clone(),
                &FileSnapshot::Absent,
                None,
                false,
            ),
            AutostartAction::Enable { .. }
        ));

        // Omitted + outdated plist -> Update.
        let old_bytes = b"<plist>old</plist>".to_vec();
        let old_snap = FileSnapshot::Present {
            sha256: sha256_hex(&old_bytes),
            bytes: old_bytes,
            mode: Some(0o644),
            effective_path: plist.clone(),
            is_symlink: false,
        };
        assert!(matches!(
            plan_autostart_from_snapshot(
                SetupMode::Install,
                None,
                plist,
                expected,
                &old_snap,
                None,
                true,
            ),
            AutostartAction::Update {
                currently_loaded: true,
                ..
            }
        ));
    }

    #[test]
    fn pure_autostart_planning_handles_off_modified_and_uninstall() {
        let plist =
            PathBuf::from("/tmp/u/Library/LaunchAgents/io.github.wjiajian.siltbed.memoryd.plist");
        let expected =
            render_launchd_plist("/tmp/u/.siltbed/bin/silt", "/tmp/u/.siltbed").into_bytes();
        let expected_sha = sha256_hex(&expected);
        let old_bytes = b"<plist>old</plist>".to_vec();
        let old_sha = sha256_hex(&old_bytes);
        let old_snap = FileSnapshot::Present {
            bytes: old_bytes,
            sha256: old_sha.clone(),
            mode: Some(0o644),
            effective_path: plist.clone(),
            is_symlink: false,
        };

        // --autostart off + exact match -> Disable.
        let exact_snap = FileSnapshot::Present {
            bytes: expected.clone(),
            sha256: expected_sha,
            mode: Some(0o644),
            effective_path: plist.clone(),
            is_symlink: false,
        };
        assert!(matches!(
            plan_autostart_from_snapshot(
                SetupMode::Install,
                Some(AutostartArg::Off),
                plist.clone(),
                expected.clone(),
                &exact_snap,
                None,
                true,
            ),
            AutostartAction::Disable {
                currently_loaded: true,
                ..
            }
        ));

        // --autostart off + modified by user (no matching ledger) -> DisableKeepModified.
        assert!(matches!(
            plan_autostart_from_snapshot(
                SetupMode::Install,
                Some(AutostartArg::Off),
                plist.clone(),
                expected.clone(),
                &old_snap,
                None,
                true,
            ),
            AutostartAction::DisableKeepModified {
                currently_loaded: true,
                ..
            }
        ));

        // --uninstall + older version recorded in ledger -> Disable (still recognized as ours).
        let ledger_rec = LastInstallRecord {
            before_existed: false,
            before_sha256: None,
            after_sha256: old_sha,
            backup_bytes: None,
        };
        assert!(matches!(
            plan_autostart_from_snapshot(
                SetupMode::Uninstall,
                None,
                plist,
                expected,
                &old_snap,
                Some(&ledger_rec),
                false,
            ),
            AutostartAction::Disable {
                currently_loaded: false,
                ..
            }
        ));
    }

    #[cfg(unix)]
    #[test]
    fn symlink_and_non_regular_plist_always_conflict_and_never_write() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("u");
        let paths = SiltbedPaths::from_root(home.join(".siltbed"));
        let plist = plist_path(&home);
        fs::create_dir_all(plist.parent().unwrap()).unwrap();

        let target = tmp.path().join("user-secret.txt");
        fs::write(&target, b"keep-me-0600").unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o600)).unwrap();
        symlink(&target, &plist).unwrap();

        let silt_bin = stable_silt_path(&paths).to_string_lossy().to_string();
        for (mode, req) in [
            (SetupMode::Install, None),
            (SetupMode::Install, Some(AutostartArg::On)),
            (SetupMode::Install, Some(AutostartArg::Off)),
            (SetupMode::Uninstall, None),
        ] {
            let action = build_autostart_plan(&paths, &home, mode, req, &silt_bin, None).unwrap();
            assert!(
                matches!(action, AutostartAction::Conflict { .. }),
                "expected Conflict for ({mode:?}, {req:?}), got {action:?}"
            );
            assert!(action.is_problem());
            assert!(!action.requires_write());
        }

        // Pre-write re-check refuses to follow a symlink swapped in after planning.
        let expected = render_launchd_plist(&silt_bin, paths.root().to_str().unwrap()).into_bytes();
        let err = update_existing_plist(
            &paths,
            &plist,
            &sha256_hex(b"keep-me-0600"),
            Some(0o600),
            &expected,
            &sha256_hex(&expected),
            1_000,
        )
        .unwrap_err();
        assert!(err.contains("symlink"), "{err}");
        assert_eq!(fs::read(&target).unwrap(), b"keep-me-0600");
        assert_eq!(
            fs::metadata(&target).unwrap().permissions().mode() & 0o777,
            0o600
        );

        // Directory at plist path is also rejected as Conflict.
        fs::remove_file(&plist).unwrap();
        fs::create_dir(&plist).unwrap();
        let dir_action =
            build_autostart_plan(&paths, &home, SetupMode::Install, None, &silt_bin, None).unwrap();
        assert!(matches!(dir_action, AutostartAction::Conflict { .. }));
        assert!(plist.is_dir());
    }
}
