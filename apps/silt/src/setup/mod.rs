//! `silt setup` command: plan, confirm, back up, and safely wire Siltbed into
//! Claude Code, Codex, and Antigravity client configurations.

pub mod claude_cli;
pub mod codex;
pub mod doctor;
pub mod json_edit;
pub mod ledger;
pub mod plan;
pub mod shell;

use std::collections::HashSet;
use std::fs;
use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{SystemTime, UNIX_EPOCH};

use clap::Args;
use siltbed_core::paths::{SILTBED_HOME_ENV, SiltbedPaths};

pub use doctor::print_doctor_section;

use claude_cli::{find_in_path, probe_claude_mcp, run_claude_mcp_add, run_claude_mcp_remove};
use ledger::{
    ApplyFileOutcome, LedgerAction, apply_file_plan, apply_symlink_plan, read_file_snapshot,
    read_last_install_record, read_symlink_snapshot, record_claude_mcp_ledger, stable_silt_path,
};
use plan::{
    ClaudeMcpAction, ClaudeMcpProbe, ClientTarget, FilePlanAction, FileSnapshot, PlannedFile,
    SetupMode, SetupPlan, format_plan_report, plan_claude_mcp, plan_file_change, plan_symlink,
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
}

/// Entry point for `silt setup`.
pub fn run_setup(args: &SetupArgs, paths: &SiltbedPaths) -> ExitCode {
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

    let targets = selected_targets(&args.clients);
    let claude_bin = find_in_path("claude", std::env::var_os("PATH").as_deref());

    let plan = match build_setup_plan(
        paths,
        &user_home,
        mode,
        &targets,
        &link_path,
        silt_bin_str,
        &current_exe,
        claude_bin.as_deref(),
    ) {
        Ok(plan) => plan,
        Err(msg) => {
            eprintln!("error: {msg}");
            return ExitCode::FAILURE;
        }
    };

    print!("{}", format_plan_report(&plan));

    if args.dry_run {
        println!("dry-run: no changes were written.");
        return if plan.has_problems() {
            ExitCode::FAILURE
        } else {
            ExitCode::SUCCESS
        };
    }

    if !plan.has_writes() {
        if plan.remind_codex_hooks {
            print_codex_hooks_reminder();
        }
        return if plan.has_problems() {
            ExitCode::FAILURE
        } else {
            ExitCode::SUCCESS
        };
    }

    if !args.yes {
        if !(io::stdin().is_terminal() && io::stdout().is_terminal()) {
            eprintln!(
                "error: confirmation required; rerun with --yes or in an interactive terminal"
            );
            return ExitCode::FAILURE;
        }
        match prompt_confirmation() {
            Ok(true) => {}
            Ok(false) => {
                println!("aborted: no changes were written.");
                return ExitCode::FAILURE;
            }
            Err(err) => {
                eprintln!("error: failed to read confirmation: {}", err.kind());
                return ExitCode::FAILURE;
            }
        }
    }

    let now_ms = current_unix_ms();
    let had_runtime_error = execute_setup_plan(paths, &plan, claude_bin.as_deref(), now_ms);

    if plan.remind_codex_hooks && !had_runtime_error {
        print_codex_hooks_reminder();
    }

    if had_runtime_error || plan.has_problems() {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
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

#[allow(clippy::too_many_arguments)]
fn build_setup_plan(
    paths: &SiltbedPaths,
    user_home: &Path,
    mode: SetupMode,
    targets: &[ClientTarget],
    link_path: &Path,
    silt_bin_str: &str,
    current_exe: &Path,
    claude_bin: Option<&Path>,
) -> Result<SetupPlan, String> {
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

    // Only create/update `<root>/bin/silt` if at least one client home exists.
    let symlink = if detected_clients.is_empty() {
        plan::SymlinkAction::NoChange
    } else {
        let sym_snap = read_symlink_snapshot(link_path, current_exe);
        plan_symlink(
            mode,
            link_path.to_path_buf(),
            current_exe.to_path_buf(),
            &sym_snap,
        )
    };

    let mut files = Vec::new();
    let mut claude_mcp = None;
    let mut remind_codex_hooks = false;

    if mode == SetupMode::Install && symlink.is_problem() {
        let skip_reason = format!(
            "stable command path {} has a conflict; resolve it before installing client configs",
            link_path.display()
        );
        for client in detected_clients {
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
        return Ok(SetupPlan {
            mode,
            symlink,
            skipped_clients,
            files,
            claude_mcp,
            remind_codex_hooks,
        });
    }

    for client in detected_clients {
        let logical_path = client.config_path(user_home);
        let snapshot = read_file_snapshot(&logical_path);
        let last_install = if mode == SetupMode::Uninstall {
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
            mode,
            logical_path,
            silt_bin_str,
            &snapshot,
            last_install.as_ref(),
        );

        if client == ClientTarget::Codex
            && mode == SetupMode::Install
            && !planned.action.is_problem()
        {
            remind_codex_hooks = true;
        }
        files.push(planned);

        if client == ClientTarget::ClaudeCode {
            let probe = probe_claude_mcp(claude_bin, silt_bin_str);
            claude_mcp = Some(plan_claude_mcp(mode, silt_bin_str, &probe));
        }
    }

    Ok(SetupPlan {
        mode,
        symlink,
        skipped_clients,
        files,
        claude_mcp,
        remind_codex_hooks,
    })
}

fn execute_setup_plan(
    paths: &SiltbedPaths,
    plan: &SetupPlan,
    claude_bin: Option<&Path>,
    now_ms: i64,
) -> bool {
    let mut had_error = false;

    if plan.mode == SetupMode::Install && plan.symlink.is_problem() {
        eprintln!(
            "error: stable command path {} has a conflict; skipping all client config writes",
            stable_silt_path(paths).display()
        );
        return true;
    }

    if plan.symlink.requires_write() {
        if let Err(err) = apply_symlink_plan(paths, &plan.symlink) {
            eprintln!(
                "error: failed updating stable symlink: {err}; skipping all client config writes"
            );
            return true;
        }
        println!("updated symlink {}", stable_silt_path(paths).display());
    }

    for file in &plan.files {
        if !file.action.requires_write() {
            continue;
        }
        match apply_file_plan(paths, file, now_ms) {
            Ok(ApplyFileOutcome::Applied { backup_file }) => {
                if let Some(bak) = backup_file {
                    println!("updated {} (backup: {bak})", file.logical_path.display());
                } else {
                    println!("updated {}", file.logical_path.display());
                }
            }
            Ok(ApplyFileOutcome::ModifiedExternally {
                preserved_path: Some(saved),
            }) => {
                eprintln!(
                    "error: {} changed on disk before removal and a new file now occupies the path; preserved moved file at {}",
                    file.logical_path.display(),
                    saved.display()
                );
                had_error = true;
            }
            Ok(ApplyFileOutcome::ModifiedExternally {
                preserved_path: None,
            }) => {
                eprintln!(
                    "error: {} changed on disk before write; skipped without modifying",
                    file.logical_path.display()
                );
                had_error = true;
            }
            Err(err) => {
                eprintln!(
                    "error: failed updating {}: {err}",
                    file.logical_path.display()
                );
                had_error = true;
            }
        }
    }

    if let Some(mcp_action) = &plan.claude_mcp
        && execute_claude_mcp_action(paths, mcp_action, claude_bin, now_ms)
    {
        had_error = true;
    }

    had_error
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
