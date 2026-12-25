//! Global agent access tier & terminal-gating CLI (`silt access`, §3.5).

use std::process::ExitCode;

use clap::{Args, Subcommand, ValueEnum};
use siltbed_core::api::human::HumanAccessSetRequest;
use siltbed_core::model::AgentAccessMode;
use siltbed_core::paths::SiltbedPaths;

use crate::cli::format::{format_ts, human_client, report_new_route_api_error};
use crate::cli::terminal;

/// CLI representation of [`AgentAccessMode`] accepting kebab-case and `snake_case` forms.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum AgentAccessArg {
    #[value(name = "full")]
    Full,
    #[value(name = "write-only", alias = "write_only")]
    WriteOnly,
    #[value(name = "human-only", alias = "human_only")]
    HumanOnly,
}

impl From<AgentAccessArg> for AgentAccessMode {
    fn from(value: AgentAccessArg) -> Self {
        match value {
            AgentAccessArg::Full => Self::Full,
            AgentAccessArg::WriteOnly => Self::WriteOnly,
            AgentAccessArg::HumanOnly => Self::HumanOnly,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum ToggleArg {
    On,
    Off,
}

impl ToggleArg {
    pub const fn as_bool(self) -> bool {
        matches!(self, Self::On)
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::On => "on",
            Self::Off => "off",
        }
    }
}

#[derive(Debug, Args)]
pub struct AccessArgs {
    #[command(subcommand)]
    pub command: Option<AccessSubcommand>,
}

#[derive(Debug, Subcommand)]
pub enum AccessSubcommand {
    /// Change the global agent access mode (requires an interactive terminal and confirmation).
    Set {
        /// Target agent access mode (`full`, `write-only`, or `human-only`).
        #[arg(value_enum)]
        mode: AgentAccessArg,
    },
    /// Require an interactive terminal for human read commands (`recall`, `open`, `review`, `preview`).
    #[command(name = "require-terminal")]
    RequireTerminal {
        /// Enable (`on`) or disable (`off`) the interactive terminal requirement.
        #[arg(value_enum)]
        state: ToggleArg,
    },
}

pub async fn run_access(paths: &SiltbedPaths, args: AccessArgs) -> ExitCode {
    match args.command {
        None => run_access_show(paths).await,
        Some(AccessSubcommand::Set { mode }) => run_access_set(paths, mode.into()).await,
        Some(AccessSubcommand::RequireTerminal { state }) => {
            run_access_require_terminal(paths, state).await
        }
    }
}

async fn run_access_show(paths: &SiltbedPaths) -> ExitCode {
    let client = human_client(paths);
    let policy = match client.access().await {
        Ok(p) => p,
        Err(err) => return report_new_route_api_error(&err),
    };
    terminal::println(&format!(
        "agent_mode:       {}",
        policy.agent_mode.cli_str()
    ));
    terminal::println(&format!(
        "require_terminal: {}",
        if policy.require_terminal { "on" } else { "off" }
    ));
    if policy.updated_at > 0 {
        terminal::println(&format!(
            "updated_at:       {}",
            format_ts(policy.updated_at)
        ));
    }
    ExitCode::SUCCESS
}

async fn run_access_set(paths: &SiltbedPaths, target: AgentAccessMode) -> ExitCode {
    if terminal::require_interactive().is_err() {
        return ExitCode::FAILURE;
    }

    let client = human_client(paths);
    let current = match client.access().await {
        Ok(p) => p,
        Err(err) => return report_new_route_api_error(&err),
    };

    if current.agent_mode == target {
        terminal::println(&format!(
            "Agent access mode is already {}.",
            target.cli_str()
        ));
        return ExitCode::SUCCESS;
    }

    terminal::println(&format!(
        "Change agent_mode: {} -> {}",
        current.agent_mode.cli_str(),
        target.cli_str()
    ));
    if target > current.agent_mode {
        print_relax_consequence(target);
    }

    match terminal::confirm_yes("Apply this access mode change?") {
        Ok(true) => {}
        Ok(false) => {
            terminal::println("Cancelled.");
            return ExitCode::FAILURE;
        }
        Err(err) => {
            terminal::eprintln(&format!("error: failed to read input: {err}"));
            return ExitCode::FAILURE;
        }
    }

    match client
        .access_set(&HumanAccessSetRequest {
            agent_mode: Some(target),
            require_terminal: None,
        })
        .await
    {
        Ok(updated) => {
            terminal::println(&format!(
                "Updated agent_mode to {}.",
                updated.agent_mode.cli_str()
            ));
            ExitCode::SUCCESS
        }
        Err(err) => report_new_route_api_error(&err),
    }
}

async fn run_access_require_terminal(paths: &SiltbedPaths, target: ToggleArg) -> ExitCode {
    if terminal::require_interactive().is_err() {
        return ExitCode::FAILURE;
    }

    let client = human_client(paths);
    let current = match client.access().await {
        Ok(p) => p,
        Err(err) => return report_new_route_api_error(&err),
    };

    let target_bool = target.as_bool();
    if current.require_terminal == target_bool {
        terminal::println(&format!("require_terminal is already {}.", target.as_str()));
        return ExitCode::SUCCESS;
    }

    let cur_str = if current.require_terminal {
        "on"
    } else {
        "off"
    };
    terminal::println(&format!(
        "Change require_terminal: {cur_str} -> {}",
        target.as_str()
    ));
    if !target_bool {
        terminal::println(
            "Warning: turning require_terminal off allows non-interactive shells, pipes, and agent shell commands to run `silt recall`, `silt open`, `silt review`, and `silt preview`.",
        );
    }

    match terminal::confirm_yes("Apply this require_terminal change?") {
        Ok(true) => {}
        Ok(false) => {
            terminal::println("Cancelled.");
            return ExitCode::FAILURE;
        }
        Err(err) => {
            terminal::eprintln(&format!("error: failed to read input: {err}"));
            return ExitCode::FAILURE;
        }
    }

    match client
        .access_set(&HumanAccessSetRequest {
            agent_mode: None,
            require_terminal: Some(target_bool),
        })
        .await
    {
        Ok(updated) => {
            terminal::println(&format!(
                "Updated require_terminal to {}.",
                if updated.require_terminal {
                    "on"
                } else {
                    "off"
                }
            ));
            ExitCode::SUCCESS
        }
        Err(err) => report_new_route_api_error(&err),
    }
}

pub(crate) fn print_relax_consequence(target: AgentAccessMode) {
    match target {
        AgentAccessMode::WriteOnly => {
            terminal::println(
                "Warning: relaxing to write-only allows agents to submit new memory proposals for human review via `remember` (reads and session-start injections remain disabled).",
            );
        }
        AgentAccessMode::Full => {
            terminal::println(
                "Warning: relaxing to full allows agents to read active memories, search conversation transcripts, receive session-start `<siltbed_memory>` injections, and propose or archive memories.",
            );
        }
        AgentAccessMode::HumanOnly => {}
    }
}
