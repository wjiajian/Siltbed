//! Print a topic-grouped Markdown Project Page of active memories (`silt page`, §9.3).

use std::process::ExitCode;

use clap::Args;
use siltbed_api::scene;
use siltbed_core::api::human::HumanPageRequest;
use siltbed_core::api::rpc::BootstrapProjectSelector;
use siltbed_core::ids::ProjectId;
use siltbed_core::paths::SiltbedPaths;

use crate::cli::format::{enforce_read_terminal_policy, human_client, report_new_route_api_error};
use crate::cli::terminal;

#[derive(Debug, Args)]
pub struct PageArgs {
    /// Project selector: `current` (default), `global`, or an explicit project ID.
    #[arg(long, default_value = "current")]
    pub project: String,
}

pub async fn run_page(paths: &SiltbedPaths, args: PageArgs) -> ExitCode {
    let project = match args.project.as_str() {
        "current" => BootstrapProjectSelector::Current,
        "global" => BootstrapProjectSelector::Global,
        "" => {
            terminal::eprintln(
                "error: invalid_project: `--project` must be `current`, `global`, or a project ID",
            );
            return ExitCode::FAILURE;
        }
        other => BootstrapProjectSelector::Id(ProjectId::from_raw(other)),
    };

    let cwd = std::env::current_dir().ok();
    let ctx = scene::collect(cwd.as_deref(), "silt", &|_| None);

    let client = human_client(paths);
    if enforce_read_terminal_policy(&client).await.is_err() {
        return ExitCode::FAILURE;
    }

    let req = HumanPageRequest {
        project,
        cwd: ctx.cwd,
        git_remote: ctx.git_remote,
        git_common_dir: ctx.git_common_dir,
    };

    let resp = match client.page(&req).await {
        Ok(r) => r,
        Err(err) => return report_new_route_api_error(&err),
    };

    if !resp.text.is_empty() {
        terminal::println(&resp.text);
    }

    ExitCode::SUCCESS
}
