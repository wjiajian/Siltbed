//! `silt setup` command: plan, confirm, back up, and safely wire Siltbed into
//! Claude Code, Codex, and Antigravity client configurations.

pub mod autostart;
pub mod claude_cli;
pub mod codex;
pub mod doctor;
pub mod json_edit;
pub mod ledger;
pub mod plan;
pub mod program;
pub mod shell;

use std::collections::HashSet;
use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{SystemTime, UNIX_EPOCH};

use clap::Args;
use siltbed_core::api::human::HumanAccessSetRequest;
use siltbed_core::model::AgentAccessMode;
use siltbed_core::paths::{SILTBED_HOME_ENV, SiltbedPaths};
use siltbed_human_api::HumanClient;
use siltbed_store::{TruthStore, probe_access_policy};

use crate::cli::access::AgentAccessArg;
pub use doctor::print_doctor_section;

use autostart::{AutostartAction, AutostartArg, apply_autostart_plan, build_autostart_plan};
use claude_cli::{find_in_path, probe_claude_mcp, run_claude_mcp_add, run_claude_mcp_remove};
use ledger::{
    ApplyFileOutcome, LedgerAction, apply_file_plan, apply_symlink_plan, ensure_private_dir,
    read_file_snapshot, read_last_install_record, read_symlink_snapshot, record_claude_mcp_ledger,
    set_file_mode, stable_silt_path,
};
use plan::{
    AccessPolicyPlanAction, ClaudeMcpAction, ClaudeMcpProbe, ClientTarget, FilePlanAction,
    FileSnapshot, PlannedFile, SetupMode, SetupPlan, SymlinkAction, format_plan_report,
    plan_claude_mcp, plan_file_change, plan_symlink,
};
use program::{
    DAEMON_RESTART_TIMEOUT, apply_program_install, cleanup_old_programs, inspect_path_silt,
    plan_program, probe_running_daemon, read_program_snapshot, restart_daemon_after_update,
    verify_program_executable,
};
use shell::format_manual_claude_mcp_remove;

/// CLI arguments for `silt setup`.
#[derive(Debug, Args)]
pub struct SetupArgs {
    /// Limit setup to one or more specific clients (defaults to all detected clients).
    #[arg(long = "client", value_enum)]
    pub clients: Vec<ClientTarget>,
    /// Show the planned changes without modifying any files or running external commands.
    #[arg(long)]
    pub dry_run: bool,
    /// Apply changes without prompting for interactive confirmation.
    #[arg(long)]
    pub yes: bool,
    /// Undo previous Siltbed client setup (restoring backups when unchanged, else removing Siltbed entries).
    #[arg(long)]
    pub uninstall: bool,
    /// Configure macOS launchd autostart (`on` or `off`; omit to keep current state and refresh outdated plist).
    #[arg(long, value_enum)]
    pub autostart: Option<AutostartArg>,
    /// Set global agent access tier (`full`, `write-only`, or `human-only`).
    #[arg(long = "agent-access", value_enum)]
    pub agent_access: Option<AgentAccessArg>,
}

/// Entry point for `silt setup`.
pub async fn run_setup(args: &SetupArgs, paths: &SiltbedPaths) -> ExitCode {
    if args.uninstall && args.autostart.is_some() {
        eprintln!("error: --uninstall cannot be combined with --autostart");
        return ExitCode::FAILURE;
    }
    if args.uninstall && args.agent_access.is_some() {
        eprintln!("error: --uninstall cannot be combined with --agent-access");
        return ExitCode::FAILURE;
    }

    let custom_env = std::env::var(SILTBED_HOME_ENV).ok();
    let user_home = std::env::var_os("HOME").map(PathBuf::from);
    let user_home = match validate_default_siltbed_home(custom_env.as_deref(), user_home.as_deref())
    {
        Ok(home) => home,
        Err(msg) => {
            eprintln!("error: {msg}");
            return ExitCode::FAILURE;
        }
    };

    let mode = if args.uninstall {
        SetupMode::Uninstall
    } else {
        SetupMode::Install
    };

    let current_exe = match resolve_current_exe() {
        Ok(exe) => exe,
        Err(msg) => {
            eprintln!("error: {msg}");
            return ExitCode::FAILURE;
        }
    };

    let link_path = stable_silt_path(paths);
    let Some(silt_bin_str) = link_path.to_str() else {
        eprintln!("error: Siltbed home path must be valid UTF-8");
        return ExitCode::FAILURE;
    };

    let requested_agent_access = match resolve_initial_agent_access(args, paths, mode) {
        Ok(mode_opt) => mode_opt,
        Err(msg) => {
            if !msg.is_empty() {
                eprintln!("error: {msg}");
            }
            return ExitCode::FAILURE;
        }
    };

    let targets = selected_targets(&args.clients);
    let path_var = std::env::var_os("PATH");
    let claude_bin = find_in_path("claude", path_var.as_deref());
    let ctx = SetupPlanCtx {
        paths,
        user_home: &user_home,
        mode,
        autostart_arg: args.autostart,
        requested_agent_access,
        allow_relax: !args.yes,
        targets: &targets,
        link_path: &link_path,
        silt_bin_str,
        current_exe: &current_exe,
        claude_bin: claude_bin.as_deref(),
        path_var: path_var.as_deref(),
    };

    let plan = match ctx.build_plan() {
        Ok(plan) => plan,
        Err(msg) => {
            eprintln!("error: {msg}");
            return ExitCode::FAILURE;
        }
    };

    print!("{}", format_plan_report(&plan));

    if args.dry_run {
        println!("dry-run: no changes were written.");
        return exit_for_plan(&plan);
    }

    if !plan.has_writes() {
        if plan.remind_codex_hooks {
            print_codex_hooks_reminder();
        }
        return exit_for_plan(&plan);
    }

    if !args.yes && !confirm_apply() {
        return ExitCode::FAILURE;
    }

    apply_confirmed_setup(&ctx, &plan).await
}

fn exit_for_plan(plan: &SetupPlan) -> ExitCode {
    if plan.has_problems() {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

struct SetupPlanCtx<'a> {
    paths: &'a SiltbedPaths,
    user_home: &'a Path,
    mode: SetupMode,
    autostart_arg: Option<AutostartArg>,
    requested_agent_access: Option<AgentAccessMode>,
    allow_relax: bool,
    targets: &'a [ClientTarget],
    link_path: &'a Path,
    silt_bin_str: &'a str,
    current_exe: &'a Path,
    claude_bin: Option<&'a Path>,
    path_var: Option<&'a OsStr>,
}

impl SetupPlanCtx<'_> {
    fn build_plan(&self) -> Result<SetupPlan, String> {
        build_setup_plan(
            self.paths,
            self.user_home,
            self.mode,
            self.autostart_arg,
            self.requested_agent_access,
            self.allow_relax,
            self.targets,
            self.link_path,
            self.silt_bin_str,
            self.current_exe,
            self.claude_bin,
            self.path_var,
        )
    }
}

async fn apply_confirmed_setup(ctx: &SetupPlanCtx<'_>, confirmed_plan: &SetupPlan) -> ExitCode {
    // Serialize all mutating setup runs on this data root so concurrent updates cannot
    // interleave program installs, symlink flips, old-version cleanup, or daemon restarts.
    let setup_lock = match acquire_setup_lock(ctx.paths) {
        Ok(guard) => guard,
        Err(msg) => {
            eprintln!("error: {msg}");
            return ExitCode::FAILURE;
        }
    };

    // Recompute the plan under the exclusive lock and abort with zero writes if anything drifted.
    let refreshed_plan = match ctx.build_plan() {
        Ok(p) => p,
        Err(msg) => {
            eprintln!("error: {msg}");
            return ExitCode::FAILURE;
        }
    };
    if refreshed_plan != *confirmed_plan {
        eprintln!(
            "error: setup plan changed after confirmation; no changes were written — please rerun `silt setup`"
        );
        return ExitCode::FAILURE;
    }

    let now_ms = current_unix_ms();
    let had_runtime_error = execute_setup_plan(
        ctx.paths,
        ctx.user_home,
        ctx.path_var,
        &refreshed_plan,
        ctx.claude_bin,
        now_ms,
    )
    .await;

    drop(setup_lock);

    if refreshed_plan.remind_codex_hooks && !had_runtime_error {
        print_codex_hooks_reminder();
    }

    if had_runtime_error || refreshed_plan.has_problems() {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

/// Exclusive advisory file lock guard on `<root>/run/setup.lock`.
///
/// The lock file is never deleted on drop so concurrent waiters never lock distinct inodes.
struct SetupLockGuard {
    _lock_file: File,
}

fn acquire_setup_lock(paths: &SiltbedPaths) -> Result<SetupLockGuard, String> {
    ensure_private_dir(paths.root())
        .map_err(|err| format!("failed preparing Siltbed root: {err}"))?;
    let run_dir = paths.run_dir();
    ensure_private_dir(&run_dir)
        .map_err(|err| format!("failed preparing Siltbed run directory: {err}"))?;

    let lock_path = paths.setup_lock();
    match fs::symlink_metadata(&lock_path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.file_type().is_file() {
                return Err(format!(
                    "setup lock path {} must be a regular file",
                    lock_path.display()
                ));
            }
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => {
            return Err(format!(
                "failed inspecting setup lock {}: {}",
                lock_path.display(),
                err.kind()
            ));
        }
    }

    let mut opts = OpenOptions::new();
    opts.create(true).read(true).write(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // `O_CLOEXEC` guarantees spawned children (including restarted `memoryd`) never inherit
        // the lock descriptor; `O_NOFOLLOW` prevents opening a symlink placed concurrently.
        opts.mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
    }
    let lock_file = opts.open(&lock_path).map_err(|err| {
        format!(
            "failed opening setup lock {}: {}",
            lock_path.display(),
            err.kind()
        )
    })?;

    match lock_file.try_lock() {
        Ok(()) => {}
        Err(fs::TryLockError::WouldBlock) => {
            return Err(format!(
                "another `silt setup` is already running (lock held: {})",
                lock_path.display()
            ));
        }
        Err(fs::TryLockError::Error(err)) => {
            return Err(format!(
                "failed acquiring setup lock {}: {}",
                lock_path.display(),
                err.kind()
            ));
        }
    }

    set_file_mode(&lock_path, 0o600)
        .map_err(|err| format!("failed setting setup lock permissions: {err}"))?;

    Ok(SetupLockGuard {
        _lock_file: lock_file,
    })
}

fn confirm_apply() -> bool {
    if !(io::stdin().is_terminal() && io::stdout().is_terminal()) {
        eprintln!("error: confirmation required; rerun with --yes or in an interactive terminal");
        return false;
    }
    match prompt_confirmation() {
        Ok(true) => true,
        Ok(false) => {
            println!("aborted: no changes were written.");
            false
        }
        Err(err) => {
            eprintln!("error: failed to read confirmation: {}", err.kind());
            false
        }
    }
}

/// Reject `silt setup` when `SILTBED_HOME` points outside the default `$HOME/.siltbed`.
///
/// Client configs invoke `<root>/bin/silt` without custom environment variables, so
/// pointing `SILTBED_HOME` elsewhere would cause hooked/MCP invocations to read a
/// different store (§3.15).
pub fn validate_default_siltbed_home(
    custom_siltbed_home: Option<&str>,
    user_home: Option<&Path>,
) -> Result<PathBuf, String> {
    let Some(home) = user_home.filter(|p| !p.as_os_str().is_empty()) else {
        return Err(String::from("HOME environment variable is not set"));
    };
    let default_root = home.join(".siltbed");
    if let Some(custom) = custom_siltbed_home
        && !custom.trim().is_empty()
        && !same_directory_target(Path::new(custom), &default_root)
    {
        return Err(format!(
            "{SILTBED_HOME_ENV} points outside default {} (custom data roots are not yet supported by `silt setup`)",
            default_root.display()
        ));
    }
    Ok(home.to_path_buf())
}

fn same_directory_target(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    if let (Ok(ca), Ok(cb)) = (fs::canonicalize(a), fs::canonicalize(b)) {
        return ca == cb;
    }
    // Compare canonicalized parent + final component when `.siltbed` does not exist yet
    // (handles `/tmp` vs `/private/tmp` symlinks on macOS).
    if let (Some(pa), Some(na), Some(pb), Some(nb)) =
        (a.parent(), a.file_name(), b.parent(), b.file_name())
        && na == nb
        && let (Ok(cpa), Ok(cpb)) = (fs::canonicalize(pa), fs::canonicalize(pb))
    {
        return cpa == cpb;
    }
    false
}

fn resolve_current_exe() -> Result<PathBuf, String> {
    let exe = std::env::current_exe()
        .map_err(|err| format!("failed to locate current `silt` binary: {}", err.kind()))?;
    fs::canonicalize(&exe).map_err(|err| {
        format!(
            "failed to resolve current `silt` binary path: {}",
            err.kind()
        )
    })
}

fn selected_targets(requested: &[ClientTarget]) -> Vec<ClientTarget> {
    if requested.is_empty() {
        return ClientTarget::all().to_vec();
    }
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for &client in requested {
        if seen.insert(client) {
            out.push(client);
        }
    }
    out
}

fn inspect_existing_access_mode(paths: &SiltbedPaths) -> Result<Option<AgentAccessMode>, String> {
    match probe_access_policy(paths) {
        Ok(Some(policy)) => Ok(Some(policy.agent_mode)),
        Ok(None) => Ok(None),
        Err(err) => Err(format!(
            "cannot read existing access policy from {}: {err}; run `silt doctor` before rerunning `silt setup`",
            paths.store_db().display()
        )),
    }
}

/// Resolve the requested `AgentAccessMode` before building and displaying the setup plan (§3.5).
///
/// Interactive first-time installations (when `store.db` does not exist yet and neither
/// `--agent-access`, `--yes`, nor `--dry-run` is passed) prompt the user up front. Existing
/// stores are never prompted and never modified unless `--agent-access` is explicitly given.
/// Unreadable existing stores abort immediately without generating a removal plan.
fn resolve_initial_agent_access(
    args: &SetupArgs,
    paths: &SiltbedPaths,
    mode: SetupMode,
) -> Result<Option<AgentAccessMode>, String> {
    if mode != SetupMode::Install {
        return Ok(None);
    }
    let existing = inspect_existing_access_mode(paths)?;
    if let Some(explicit) = args.agent_access {
        return Ok(Some(explicit.into()));
    }
    if existing.is_none()
        && !args.yes
        && !args.dry_run
        && io::stdin().is_terminal()
        && io::stdout().is_terminal()
    {
        return prompt_first_install_access_mode().map(Some);
    }
    Ok(None)
}

fn prompt_first_install_access_mode() -> Result<AgentAccessMode, String> {
    println!("Choose agent access mode for Siltbed:");
    println!(
        "  [1] full       - agents can read active memories, search transcripts, receive session-start injections, and remember (default)"
    );
    println!(
        "  [2] write-only - agents can only submit memory proposals for human review; no reads or injections"
    );
    println!("  [3] human-only - agents have no access; only CLI and autostart are configured");
    loop {
        print!("Select mode [1/2/3] (default 1): ");
        io::stdout()
            .flush()
            .map_err(|err| format!("failed flushing prompt: {}", err.kind()))?;
        let mut input = String::new();
        let read = io::stdin()
            .read_line(&mut input)
            .map_err(|err| format!("failed reading access mode selection: {}", err.kind()))?;
        if read == 0 {
            println!("aborted: no changes were written.");
            return Err(String::new());
        }
        match input.trim().to_ascii_lowercase().as_str() {
            "" | "1" | "full" => return Ok(AgentAccessMode::Full),
            "2" | "write-only" | "write_only" => return Ok(AgentAccessMode::WriteOnly),
            "3" | "human-only" | "human_only" => return Ok(AgentAccessMode::HumanOnly),
            _ => println!("Please enter 1 (full), 2 (write-only), or 3 (human-only)."),
        }
    }
}

fn plan_access_policy(
    paths: &SiltbedPaths,
    mode: SetupMode,
    requested: Option<AgentAccessMode>,
    allow_relax: bool,
) -> Result<AccessPolicyPlanAction, String> {
    if mode != SetupMode::Install {
        return Ok(AccessPolicyPlanAction::NoChange {
            current: AgentAccessMode::Full,
        });
    }
    let existing = inspect_existing_access_mode(paths)?;
    let (from, baseline) = match existing {
        None => (None, AgentAccessMode::Full),
        Some(m) => (Some(m), m),
    };

    let Some(target) = requested else {
        return Ok(AccessPolicyPlanAction::NoChange { current: baseline });
    };

    let is_relaxing = target > baseline;
    if is_relaxing && !allow_relax {
        return Err(format!(
            "--yes cannot relax agent_mode from {} to {} (rerun interactively without --yes)",
            baseline.cli_str(),
            target.cli_str()
        ));
    }

    if existing.is_none() && target == AgentAccessMode::Full {
        return Ok(AccessPolicyPlanAction::NoChange {
            current: AgentAccessMode::Full,
        });
    }
    if existing == Some(target) {
        return Ok(AccessPolicyPlanAction::NoChange { current: target });
    }

    Ok(AccessPolicyPlanAction::Set {
        from,
        to: target,
        is_relaxing,
    })
}

#[allow(clippy::too_many_arguments)]
fn build_setup_plan(
    paths: &SiltbedPaths,
    user_home: &Path,
    mode: SetupMode,
    autostart_arg: Option<AutostartArg>,
    requested_agent_access: Option<AgentAccessMode>,
    allow_relax: bool,
    targets: &[ClientTarget],
    link_path: &Path,
    silt_bin_str: &str,
    current_exe: &Path,
    claude_bin: Option<&Path>,
    path_var: Option<&OsStr>,
) -> Result<SetupPlan, String> {
    let access_policy = plan_access_policy(paths, mode, requested_agent_access, allow_relax)?;
    let client_mode = if mode == SetupMode::Install
        && access_policy.effective_mode() == AgentAccessMode::HumanOnly
    {
        SetupMode::Uninstall
    } else {
        mode
    };

    let mut skipped_clients = Vec::new();
    let mut detected_clients = Vec::new();
    for &client in targets {
        let client_home = client.home_dir(user_home);
        if client_home.is_dir() {
            detected_clients.push(client);
        } else {
            skipped_clients.push((client, client_home));
        }
    }

    let prog_snap = read_program_snapshot(paths, current_exe)?;
    let debug_build_warning = prog_snap.is_debug_build;
    let program = plan_program(mode, &prog_snap);
    let sym_snap = read_symlink_snapshot(link_path, &prog_snap.target_path);
    let symlink = plan_symlink(
        mode,
        link_path.to_path_buf(),
        prog_snap.target_path.clone(),
        &sym_snap,
    );
    let path_silt = inspect_path_silt(paths, path_var, Some(&prog_snap.target_path));

    if mode == SetupMode::Install && (program.is_problem() || symlink.is_problem()) {
        return Ok(build_blocked_setup_plan(
            mode,
            access_policy,
            program,
            debug_build_warning,
            symlink,
            path_silt,
            skipped_clients,
            &detected_clients,
            user_home,
            link_path,
        ));
    }

    let mut files = Vec::new();
    let mut claude_mcp = None;
    let mut remind_codex_hooks = false;

    for client in detected_clients {
        let logical_path = client.config_path(user_home);
        let snapshot = read_file_snapshot(&logical_path);
        let last_install = if client_mode == SetupMode::Uninstall {
            let effective = match &snapshot {
                FileSnapshot::Present { effective_path, .. } => effective_path.as_path(),
                _ => logical_path.as_path(),
            };
            read_last_install_record(paths, &logical_path, effective)
                .map_err(|err| format!("failed reading setup ledger: {err}"))?
        } else {
            None
        };

        let planned = plan_file_change(
            client,
            client_mode,
            logical_path,
            silt_bin_str,
            &snapshot,
            last_install.as_ref(),
        );

        if client == ClientTarget::Codex
            && client_mode == SetupMode::Install
            && !planned.action.is_problem()
        {
            remind_codex_hooks = true;
        }
        files.push(planned);

        if client == ClientTarget::ClaudeCode {
            let probe = probe_claude_mcp(claude_bin, silt_bin_str);
            claude_mcp = Some(plan_claude_mcp(client_mode, silt_bin_str, &probe));
        }
    }

    let autostart = build_autostart_plan(
        paths,
        user_home,
        mode,
        autostart_arg,
        silt_bin_str,
        path_var,
    )?;

    Ok(SetupPlan {
        mode,
        access_policy,
        program,
        debug_build_warning,
        symlink,
        path_silt,
        skipped_clients,
        files,
        claude_mcp,
        autostart,
        remind_codex_hooks,
    })
}

#[allow(clippy::too_many_arguments)]
fn build_blocked_setup_plan(
    mode: SetupMode,
    access_policy: AccessPolicyPlanAction,
    program: program::ProgramAction,
    debug_build_warning: bool,
    symlink: SymlinkAction,
    path_silt: program::PathSiltStatus,
    skipped_clients: Vec<(ClientTarget, PathBuf)>,
    detected_clients: &[ClientTarget],
    user_home: &Path,
    link_path: &Path,
) -> SetupPlan {
    let skip_reason = format!(
        "stable command path {} has a conflict; resolve it before installing client configs",
        link_path.display()
    );
    let mut files = Vec::new();
    let mut claude_mcp = None;
    for &client in detected_clients {
        let logical_path = client.config_path(user_home);
        files.push(PlannedFile {
            client,
            effective_path: logical_path.clone(),
            logical_path,
            is_symlink: false,
            action: FilePlanAction::Skipped {
                reason: skip_reason.clone(),
            },
        });
        if client == ClientTarget::ClaudeCode {
            claude_mcp = Some(ClaudeMcpAction::Skipped {
                reason: skip_reason.clone(),
            });
        }
    }
    SetupPlan {
        mode,
        access_policy,
        program,
        debug_build_warning,
        symlink,
        path_silt,
        skipped_clients,
        files,
        claude_mcp,
        autostart: AutostartAction::Skipped {
            reason: skip_reason,
        },
        remind_codex_hooks: false,
    }
}

async fn execute_setup_plan(
    paths: &SiltbedPaths,
    user_home: &Path,
    path_var: Option<&OsStr>,
    plan: &SetupPlan,
    claude_bin: Option<&Path>,
    now_ms: i64,
) -> bool {
    let mut had_error = false;

    if plan.mode == SetupMode::Install && (plan.program.is_problem() || plan.symlink.is_problem()) {
        eprintln!(
            "error: stable command path {} has a conflict; skipping all client config writes",
            stable_silt_path(paths).display()
        );
        return true;
    }

    match execute_program_and_symlink(paths, plan).await {
        ProgramStepOutcome::Ok => {}
        ProgramStepOutcome::NonFatalError => had_error = true,
        ProgramStepOutcome::AbortAll => return true,
    }

    // Apply the requested access tier BEFORE modifying any client configuration so a failed
    // tightening never leaves client configs wired up under a more permissive mode (§3.5).
    if let AccessPolicyPlanAction::Set { to, .. } = plan.access_policy {
        match apply_access_policy_change(paths, to, now_ms).await {
            Ok(()) => println!("set agent_mode to {}", to.cli_str()),
            Err(err) => {
                eprintln!(
                    "error: failed setting agent_mode to {}: {err}; stopping before modifying client configs",
                    to.cli_str()
                );
                return true;
            }
        }
    }

    for file in &plan.files {
        if execute_planned_file(paths, file, now_ms) {
            had_error = true;
        }
    }

    if let Some(mcp_action) = &plan.claude_mcp
        && execute_claude_mcp_action(paths, mcp_action, claude_bin, now_ms)
    {
        had_error = true;
    }

    if plan.autostart.requires_write() {
        match apply_autostart_plan(paths, user_home, path_var, &plan.autostart, now_ms).await {
            Ok(report) => {
                if let Some(summary) = report.summary {
                    if let Some(bak) = report.backup_file {
                        println!("{summary} (backup: {bak})");
                    } else {
                        println!("{summary}");
                    }
                }
            }
            Err(err) => {
                eprintln!("error: autostart: {err}");
                had_error = true;
            }
        }
    }

    had_error
}

/// Persist `target` into `access_policy` via the running daemon when available, or directly into
/// `store.db` under `daemon.lock` when no daemon is running (§3.5).
async fn apply_access_policy_change(
    paths: &SiltbedPaths,
    target: AgentAccessMode,
    now_ms: i64,
) -> Result<(), String> {
    if probe_running_daemon(paths).await.is_some() {
        let client = HumanClient::new(paths.clone());
        client
            .access_set(&HumanAccessSetRequest {
                agent_mode: Some(target),
                require_terminal: None,
            })
            .await
            .map_err(|err| {
                if crate::cli::format::is_route_not_found(&err) {
                    crate::cli::format::OUTDATED_DAEMON_MESSAGE.to_string()
                } else {
                    err.to_string()
                }
            })?;
        return Ok(());
    }

    ensure_private_dir(paths.root())
        .map_err(|err| format!("failed preparing Siltbed root: {err}"))?;
    let run_dir = paths.run_dir();
    ensure_private_dir(&run_dir)
        .map_err(|err| format!("failed preparing Siltbed run directory: {err}"))?;

    let lock_path = paths.daemon_lock();
    let mut opts = OpenOptions::new();
    opts.create(true).read(true).write(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
    }
    let lock_file = opts
        .open(&lock_path)
        .map_err(|err| format!("failed opening daemon lock: {}", err.kind()))?;
    set_file_mode(&lock_path, 0o600)
        .map_err(|err| format!("failed setting daemon lock permissions: {err}"))?;

    match lock_file.try_lock() {
        Ok(()) => {}
        Err(fs::TryLockError::WouldBlock) => {
            return Err(String::from(
                "memoryd holds daemon.lock but did not respond to /v1/hello",
            ));
        }
        Err(fs::TryLockError::Error(err)) => {
            return Err(format!("failed locking daemon.lock: {}", err.kind()));
        }
    }

    let mut truth =
        TruthStore::open_or_init_at(paths, now_ms).map_err(|err| format!("store error: {err}"))?;
    truth
        .set_access_policy(Some(target), None, now_ms)
        .map_err(|err| format!("failed writing access_policy: {err}"))?;
    drop(truth);
    if paths.store_db().exists() {
        set_file_mode(&paths.store_db(), 0o600)
            .map_err(|err| format!("failed setting store.db permissions: {err}"))?;
    }
    drop(lock_file);
    Ok(())
}

enum ProgramStepOutcome {
    Ok,
    NonFatalError,
    AbortAll,
}

async fn execute_program_and_symlink(paths: &SiltbedPaths, plan: &SetupPlan) -> ProgramStepOutcome {
    let program_changed = plan.program.requires_write() || plan.symlink.requires_write();
    let daemon_was_running = if program_changed {
        probe_running_daemon(paths).await.is_some()
    } else {
        false
    };

    if plan.program.requires_write() {
        match apply_program_install(paths, &plan.program) {
            Ok(Some(ver)) => {
                if let Some(target) = plan.program.target_path() {
                    println!("installed program {} ({ver})", target.display());
                }
            }
            Ok(None) => {}
            Err(err) => {
                eprintln!(
                    "error: failed installing program: {err}; skipping symlink and all client config writes"
                );
                return ProgramStepOutcome::AbortAll;
            }
        }
    }

    if plan.symlink.requires_write() {
        // When pointing to an already-existing installed binary, verify it runs before switching.
        if !plan.program.requires_write()
            && let Some(target) = plan.program.target_path()
            && let Err(err) = verify_program_executable(target)
        {
            eprintln!(
                "error: installed program self-check failed ({err}); skipping symlink and all client config writes"
            );
            return ProgramStepOutcome::AbortAll;
        }
        if let Err(err) = apply_symlink_plan(paths, &plan.symlink) {
            eprintln!(
                "error: failed updating stable symlink: {err}; skipping all client config writes"
            );
            return ProgramStepOutcome::AbortAll;
        }
        println!("updated symlink {}", stable_silt_path(paths).display());
    }

    if program_changed {
        if let Some(current_target) = plan.program.target_path() {
            let previous_target = match &plan.symlink {
                SymlinkAction::Update { old_target, .. } => Some(old_target.as_path()),
                _ => None,
            };
            if let Err(err) = cleanup_old_programs(paths, current_target, previous_target) {
                eprintln!("warning: failed cleaning old program versions: {err}");
            }
        }
        if daemon_was_running {
            match restart_daemon_after_update(
                paths,
                &stable_silt_path(paths),
                DAEMON_RESTART_TIMEOUT,
            )
            .await
            {
                Ok(hello) => {
                    println!("restarted memoryd with updated program (pid {})", hello.pid);
                }
                Err(err) => {
                    eprintln!("error: {err}");
                    return ProgramStepOutcome::NonFatalError;
                }
            }
        }
    }

    ProgramStepOutcome::Ok
}

fn execute_planned_file(paths: &SiltbedPaths, file: &PlannedFile, now_ms: i64) -> bool {
    if !file.action.requires_write() {
        return false;
    }
    match apply_file_plan(paths, file, now_ms) {
        Ok(ApplyFileOutcome::Applied { backup_file }) => {
            if let Some(bak) = backup_file {
                println!("updated {} (backup: {bak})", file.logical_path.display());
            } else {
                println!("updated {}", file.logical_path.display());
            }
            false
        }
        Ok(ApplyFileOutcome::ModifiedExternally {
            preserved_path: Some(saved),
        }) => {
            eprintln!(
                "error: {} changed on disk before removal and a new file now occupies the path; preserved moved file at {}",
                file.logical_path.display(),
                saved.display()
            );
            true
        }
        Ok(ApplyFileOutcome::ModifiedExternally {
            preserved_path: None,
        }) => {
            eprintln!(
                "error: {} changed on disk before write; skipped without modifying",
                file.logical_path.display()
            );
            true
        }
        Err(err) => {
            eprintln!(
                "error: failed updating {}: {err}",
                file.logical_path.display()
            );
            true
        }
    }
}

fn execute_claude_mcp_action(
    paths: &SiltbedPaths,
    mcp_action: &ClaudeMcpAction,
    claude_bin: Option<&Path>,
    now_ms: i64,
) -> bool {
    let mut had_error = false;
    match mcp_action {
        ClaudeMcpAction::Add { silt_bin } => {
            if let Some(cli) = claude_bin {
                if let Err(msg) = run_claude_mcp_add(cli, silt_bin) {
                    eprintln!("error: {msg}");
                    had_error = true;
                } else {
                    println!("registered Claude Code MCP server `siltbed`");
                    if let Err(err) =
                        record_claude_mcp_ledger(paths, LedgerAction::ClaudeMcpAdd, now_ms)
                    {
                        eprintln!("error: failed recording ledger entry: {err}");
                        had_error = true;
                    }
                }
            }
        }
        ClaudeMcpAction::Remove { silt_bin } => {
            if let Some(cli) = claude_bin {
                // Re-verify immediately before removing so user edits made after planning are not lost.
                match probe_claude_mcp(Some(cli), silt_bin) {
                    ClaudeMcpProbe::MatchesExact => {
                        if let Err(msg) = run_claude_mcp_remove(cli) {
                            eprintln!("error: {msg}");
                            had_error = true;
                        } else {
                            println!("removed Claude Code MCP server `siltbed`");
                            if let Err(err) = record_claude_mcp_ledger(
                                paths,
                                LedgerAction::ClaudeMcpRemove,
                                now_ms,
                            ) {
                                eprintln!("error: failed recording ledger entry: {err}");
                                had_error = true;
                            }
                        }
                    }
                    ClaudeMcpProbe::Absent => {
                        println!("Claude Code MCP server `siltbed` is already absent");
                    }
                    ClaudeMcpProbe::ModifiedSameCommand { detail }
                    | ClaudeMcpProbe::Conflict { detail } => {
                        eprintln!(
                            "error: {detail} (remove manually if desired: {})",
                            format_manual_claude_mcp_remove()
                        );
                        had_error = true;
                    }
                    ClaudeMcpProbe::Error { detail } => {
                        eprintln!("error: {detail}");
                        had_error = true;
                    }
                    ClaudeMcpProbe::CliNotFound => {
                        eprintln!(
                            "error: `claude` CLI is not available; remove manually: {}",
                            format_manual_claude_mcp_remove()
                        );
                        had_error = true;
                    }
                }
            }
        }
        _ => {}
    }
    had_error
}

fn prompt_confirmation() -> io::Result<bool> {
    print!("Apply these changes? [y/N] ");
    io::stdout().flush()?;
    let mut input = String::new();
    io::stdin().read_line(&mut input)?;
    let answer = input.trim().to_ascii_lowercase();
    Ok(matches!(answer.as_str(), "y" | "yes"))
}

fn print_codex_hooks_reminder() {
    println!(
        "note: Codex hooks require trust approval; run `/hooks` inside Codex to trust the Siltbed SessionStart hook."
    );
}

fn current_unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_millis()).ok())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_custom_siltbed_home_outside_default() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("user");
        fs::create_dir_all(&home).unwrap();
        let default_root = home.join(".siltbed");
        let other = tmp.path().join("other-siltbed");

        assert!(validate_default_siltbed_home(None, Some(&home)).is_ok());
        assert!(
            validate_default_siltbed_home(Some(default_root.to_str().unwrap()), Some(&home))
                .is_ok()
        );
        assert!(validate_default_siltbed_home(Some(other.to_str().unwrap()), Some(&home)).is_err());
    }
}
