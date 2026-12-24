//! Preview the exact `<siltbed_memory>` bootstrap block injected for a client (`silt preview`, §3.15).

use std::path::PathBuf;
use std::process::ExitCode;

use clap::Args;
use siltbed_api::scene::collect;
use siltbed_core::api::agent::AgentBootstrapRequest;
use siltbed_core::api::rpc::BootstrapProjectSelector;
use siltbed_core::ids::ProjectId;
use siltbed_core::model::is_valid_provider;
use siltbed_core::paths::SiltbedPaths;

use crate::cli::format::{agent_client, report_api_error};
use crate::cli::terminal;

#[derive(Debug, Args)]
pub struct PreviewArgs {
    /// Client provider name (e.g. `claude_code`, `codex`, `antigravity`).
    #[arg(long = "as", value_name = "CLIENT")]
    pub client: String,

    /// Working directory to resolve the current project from (defaults to process cwd).
    #[arg(long)]
    pub cwd: Option<PathBuf>,

    /// Project selector: `current` (default), `global`, or an explicit project ID.
    #[arg(long, default_value = "current")]
    pub project: String,

    /// Optional token budget override.
    #[arg(long)]
    pub budget: Option<usize>,
}

pub async fn run_preview(paths: &SiltbedPaths, args: PreviewArgs) -> ExitCode {
    if !is_valid_provider(&args.client) {
        terminal::eprintln(
            "error: invalid_provider: `--as` must match [a-z][a-z0-9_]{0,31} (e.g. claude_code, codex, antigravity)",
        );
        return ExitCode::FAILURE;
    }

    let cwd = resolve_cwd(args.cwd);
    let project = match args.project.as_str() {
        "current" => BootstrapProjectSelector::Current,
        "global" => BootstrapProjectSelector::Global,
        other => BootstrapProjectSelector::Id(ProjectId::from_raw(other)),
    };

    // Ask as a new session would, even when `silt` itself runs inside one.
    let context = collect(cwd.as_deref(), &args.client, &|_| None);

    let client = agent_client(paths);
    let resp = match client
        .bootstrap(&AgentBootstrapRequest {
            context,
            project,
            token_budget: args.budget,
        })
        .await
    {
        Ok(r) => r,
        Err(err) => return report_api_error(&err),
    };

    // Emit the exact bootstrap bytes without adding extra framing or trailing newlines.
    if !resp.text.is_empty() {
        terminal::print(&resp.text);
    }

    ExitCode::SUCCESS
}

fn resolve_cwd(explicit: Option<PathBuf>) -> Option<PathBuf> {
    match explicit {
        Some(path) if path.is_absolute() => Some(path),
        Some(rel) => Some(std::env::current_dir().map_or(rel.clone(), |cur| cur.join(rel))),
        None => std::env::current_dir().ok(),
    }
}
