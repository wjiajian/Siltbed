//! Conversation transcript source management CLI (`silt source`, §8.5).

use std::process::ExitCode;

use clap::{Args, Subcommand, ValueEnum};
use siltbed_api::ApiError;
use siltbed_core::api::human::{HumanSourceSetRequest, SourceSetAction, SourceStatusItem};
use siltbed_core::model::SourceProvider;
use siltbed_core::paths::SiltbedPaths;

use crate::cli::format::{format_opt_ts, human_client, is_route_not_found, report_api_error};
use crate::cli::terminal;

/// CLI representation of a registered conversation source (§8.5).
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum SourceProviderArg {
    #[value(name = "claude-code", alias = "claude_code")]
    ClaudeCode,
    #[value(name = "codex")]
    Codex,
    #[value(name = "antigravity")]
    Antigravity,
}

impl From<SourceProviderArg> for SourceProvider {
    fn from(value: SourceProviderArg) -> Self {
        match value {
            SourceProviderArg::ClaudeCode => Self::ClaudeCode,
            SourceProviderArg::Codex => Self::Codex,
            SourceProviderArg::Antigravity => Self::Antigravity,
        }
    }
}

#[derive(Debug, Args)]
pub struct SourceArgs {
    #[command(subcommand)]
    pub command: SourceSubcommand,
}

#[derive(Debug, Subcommand)]
pub enum SourceSubcommand {
    /// List registered conversation sources, their directories, status, and counts.
    List,
    /// Disable collection for one conversation source (no confirmation; script-friendly).
    Disable {
        /// Source name (`claude-code`, `claude_code`, `codex`, or `antigravity`).
        #[arg(value_enum)]
        source: SourceProviderArg,
    },
    /// Enable collection for one conversation source (requires an interactive terminal).
    Enable {
        /// Source name (`claude-code`, `claude_code`, `codex`, or `antigravity`).
        #[arg(value_enum)]
        source: SourceProviderArg,
    },
    /// Override the root directory scanned for one source (requires an interactive terminal).
    #[command(name = "set-dir")]
    SetDir {
        /// Source name (`claude-code`, `claude_code`, `codex`, or `antigravity`).
        #[arg(value_enum)]
        source: SourceProviderArg,
        /// Absolute path to an existing, readable directory.
        dir: String,
    },
    /// Reset a source back to its default directory (requires an interactive terminal).
    #[command(name = "reset-dir")]
    ResetDir {
        /// Source name (`claude-code`, `claude_code`, `codex`, or `antigravity`).
        #[arg(value_enum)]
        source: SourceProviderArg,
    },
}

pub async fn run_source(paths: &SiltbedPaths, args: SourceArgs) -> ExitCode {
    match args.command {
        SourceSubcommand::List => run_list(paths).await,
        SourceSubcommand::Disable { source } => run_disable(paths, source.into()).await,
        SourceSubcommand::Enable { source } => run_enable(paths, source.into()).await,
        SourceSubcommand::SetDir { source, dir } => run_set_dir(paths, source.into(), dir).await,
        SourceSubcommand::ResetDir { source } => run_reset_dir(paths, source.into()).await,
    }
}

fn report_source_route_error(err: &ApiError) -> ExitCode {
    if is_route_not_found(err) {
        terminal::eprintln(
            "error: daemon_outdated: running memoryd is older than this `silt` binary and does not support source-management routes; restart it (`silt stop`) or update it via `silt setup`",
        );
        return ExitCode::FAILURE;
    }
    report_api_error(err)
}

async fn run_list(paths: &SiltbedPaths) -> ExitCode {
    let client = human_client(paths);
    let resp = match client.sources().await {
        Ok(r) => r,
        Err(err) => return report_source_route_error(&err),
    };

    for item in &resp.sources {
        let cli_name = SourceProvider::parse_cli(&item.provider)
            .map_or(item.provider.as_str(), |p| p.cli_name());
        let state = if item.enabled { "enabled" } else { "disabled" };
        let dir = item.root_dir.as_deref().unwrap_or("none");
        let dir_kind = if item.is_default_dir {
            "default"
        } else {
            "custom"
        };
        let dir_state = if item.dir_exists { "exists" } else { "missing" };
        terminal::println(&format!(
            "{cli_name} ({}) [{state}]",
            terminal::sanitize_inline(&item.display_name)
        ));
        terminal::println(&format!(
            "  dir:      {} ({dir_kind}, {dir_state})",
            terminal::sanitize_inline(dir)
        ));
        terminal::println(&format!(
            "  counts:   sessions={} events={} errors={}",
            item.sessions, item.events, item.error_count
        ));
        terminal::println(&format!("  last_ok:  {}", format_opt_ts(item.last_ok_at)));
    }

    ExitCode::SUCCESS
}

async fn run_disable(paths: &SiltbedPaths, provider: SourceProvider) -> ExitCode {
    let client = human_client(paths);
    match client
        .source_set(&HumanSourceSetRequest {
            provider: provider.as_str().to_owned(),
            action: SourceSetAction::Disable,
            root_dir: None,
        })
        .await
    {
        Ok(updated) => {
            terminal::println(&format!(
                "Disabled source {} ({}). Existing data remains searchable.",
                provider.cli_name(),
                terminal::sanitize_inline(&updated.display_name)
            ));
            ExitCode::SUCCESS
        }
        Err(err) => report_source_route_error(&err),
    }
}

async fn run_enable(paths: &SiltbedPaths, provider: SourceProvider) -> ExitCode {
    if terminal::require_interactive().is_err() {
        return ExitCode::FAILURE;
    }

    let client = human_client(paths);
    let current = match fetch_source_item(&client, provider).await {
        Ok(item) => item,
        Err(code) => return code,
    };

    if current.enabled {
        terminal::println(&format!(
            "Source {} is already enabled.",
            provider.cli_name()
        ));
        return ExitCode::SUCCESS;
    }

    let dir = current.root_dir.as_deref().unwrap_or("none");
    terminal::println(&format!(
        "Enable source: {} ({})",
        provider.cli_name(),
        terminal::sanitize_inline(&current.display_name)
    ));
    terminal::println(&format!(
        "Directory:     {}",
        terminal::sanitize_inline(dir)
    ));
    terminal::println(
        "Note: re-enabling resumes from the previous cursor and will backfill conversations recorded while disabled because those transcript files are still on disk.",
    );

    match terminal::confirm_yes("Enable this conversation source?") {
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
        .source_set(&HumanSourceSetRequest {
            provider: provider.as_str().to_owned(),
            action: SourceSetAction::Enable,
            root_dir: None,
        })
        .await
    {
        Ok(_) => {
            terminal::println(&format!("Enabled source {}.", provider.cli_name()));
            ExitCode::SUCCESS
        }
        Err(err) => report_source_route_error(&err),
    }
}

async fn run_set_dir(paths: &SiltbedPaths, provider: SourceProvider, dir: String) -> ExitCode {
    if terminal::require_interactive().is_err() {
        return ExitCode::FAILURE;
    }

    let client = human_client(paths);
    let current = match fetch_source_item(&client, provider).await {
        Ok(item) => item,
        Err(code) => return code,
    };

    let old_dir = current.root_dir.as_deref().unwrap_or("none");
    terminal::println(&format!(
        "Change directory for {} ({}):",
        provider.cli_name(),
        terminal::sanitize_inline(&current.display_name)
    ));
    terminal::println(&format!("  from: {}", terminal::sanitize_inline(old_dir)));
    terminal::println(&format!("  to:   {}", terminal::sanitize_inline(&dir)));
    terminal::println(
        "Note: existing stored data is kept; if enabled, the new directory will be watched and scanned immediately.",
    );

    match terminal::confirm_yes("Apply this directory change?") {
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
        .source_set(&HumanSourceSetRequest {
            provider: provider.as_str().to_owned(),
            action: SourceSetAction::SetDir,
            root_dir: Some(dir),
        })
        .await
    {
        Ok(updated) => {
            let new_dir = updated.root_dir.as_deref().unwrap_or("none");
            terminal::println(&format!(
                "Updated directory for {} to {}.",
                provider.cli_name(),
                terminal::sanitize_inline(new_dir)
            ));
            ExitCode::SUCCESS
        }
        Err(err) => report_source_route_error(&err),
    }
}

async fn run_reset_dir(paths: &SiltbedPaths, provider: SourceProvider) -> ExitCode {
    if terminal::require_interactive().is_err() {
        return ExitCode::FAILURE;
    }

    let client = human_client(paths);
    let current = match fetch_source_item(&client, provider).await {
        Ok(item) => item,
        Err(code) => return code,
    };

    if current.is_default_dir {
        terminal::println(&format!(
            "Source {} is already using its default directory.",
            provider.cli_name()
        ));
        return ExitCode::SUCCESS;
    }

    let old_dir = current.root_dir.as_deref().unwrap_or("none");
    terminal::println(&format!(
        "Reset directory for {} ({}) from {} back to default ({}).",
        provider.cli_name(),
        terminal::sanitize_inline(&current.display_name),
        terminal::sanitize_inline(old_dir),
        provider.default_rel_dir()
    ));

    match terminal::confirm_yes("Reset this source to its default directory?") {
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
        .source_set(&HumanSourceSetRequest {
            provider: provider.as_str().to_owned(),
            action: SourceSetAction::ResetDir,
            root_dir: None,
        })
        .await
    {
        Ok(updated) => {
            let new_dir = updated.root_dir.as_deref().unwrap_or("none");
            terminal::println(&format!(
                "Reset directory for {} to default ({}).",
                provider.cli_name(),
                terminal::sanitize_inline(new_dir)
            ));
            ExitCode::SUCCESS
        }
        Err(err) => report_source_route_error(&err),
    }
}

async fn fetch_source_item(
    client: &siltbed_human_api::HumanClient,
    provider: SourceProvider,
) -> Result<SourceStatusItem, ExitCode> {
    let resp = client
        .sources()
        .await
        .map_err(|err| report_source_route_error(&err))?;
    resp.sources
        .into_iter()
        .find(|s| s.provider == provider.as_str())
        .ok_or_else(|| {
            terminal::eprintln("error: unknown conversation source provider");
            ExitCode::FAILURE
        })
}

/// Format the optional single summary line appended to `silt status` ONLY when at least one
/// source is disabled or has a custom directory (§8.5). Returns `None` when all sources are at
/// their defaults so `silt status` output stays byte-for-byte identical.
pub fn format_status_summary_line(sources: &[SourceStatusItem]) -> Option<String> {
    let mut parts = Vec::new();
    for item in sources {
        if item.enabled && item.is_default_dir {
            continue;
        }
        let name = SourceProvider::parse_cli(&item.provider)
            .map_or(item.provider.as_str(), |p| p.cli_name());
        let desc = match (item.enabled, item.is_default_dir) {
            (false, true) => format!("{name}=disabled"),
            (false, false) => format!("{name}=disabled(custom-dir)"),
            (true, false) => {
                let dir = item.root_dir.as_deref().unwrap_or("custom");
                format!("{name}=custom-dir({})", terminal::sanitize_inline(dir))
            }
            (true, true) => continue,
        };
        parts.push(desc);
    }
    if parts.is_empty() {
        None
    } else {
        Some(format!("sources:  {}", parts.join(", ")))
    }
}
