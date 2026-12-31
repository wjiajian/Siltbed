//! Read-only status and daemon maintenance commands: `status`, `scan`, `backup`, `stop` (§3.15).

use std::process::ExitCode;

use clap::Args;
use siltbed_api::ApiError;
use siltbed_core::api::backup::BackupOutcome;
use siltbed_core::api::human::{HumanBackupRequest, HumanReflectRequest};
use siltbed_core::paths::SiltbedPaths;
use siltbed_human_api::HumanClient;

use crate::cli::embedding;
use crate::cli::format::{format_ts, human_client, is_route_not_found, report_api_error};
use crate::cli::reflect;
use crate::cli::source;
use crate::cli::terminal;

#[derive(Debug, Args)]
pub struct BackupArgs {
    /// Keep at most N verified backups and delete older ones.
    #[arg(long)]
    pub keep: Option<usize>,
}

#[allow(clippy::too_many_lines)]
pub async fn run_status(paths: &SiltbedPaths) -> ExitCode {
    let client = human_client(paths);
    let status = match client.status().await {
        Ok(st) => st,
        Err(err) => return report_api_error(&err),
    };

    terminal::println(&format!(
        "memoryd:  running (pid {}, version {}, rpc v{})",
        status.pid, status.version, status.rpc_version
    ));
    match status.access_policy {
        Some(policy) => terminal::println(&format!(
            "access:   agent_mode={} require_terminal={}",
            policy.agent_mode.cli_str(),
            if policy.require_terminal { "on" } else { "off" }
        )),
        None => terminal::println(
            "access:   unsupported (running memoryd is an older version without access modes; restart it with `silt stop` or update via `silt setup`)",
        ),
    }
    if let Some(reason) = status.writes_halted_reason.as_deref() {
        terminal::println(&format!("writes:   HALTED ({reason})"));
    }
    let idx_state = if status.index_ready {
        "ready"
    } else {
        "not ready"
    };
    let applied = status
        .index_applied_seq
        .map_or_else(|| "none".to_string(), |s| s.to_string());
    let lag = status
        .index_lag
        .map_or_else(|| "unknown".to_string(), |l| l.to_string());
    terminal::println(&format!(
        "index:    {idx_state} (applied_seq={applied}, lag={lag})"
    ));
    terminal::println(&format!(
        "embedding: {}",
        embedding::format_status_line(status.embedding.as_ref())
    ));
    match client.reflect(&HumanReflectRequest::default()).await {
        Ok(resp) => terminal::println(&format!(
            "reflect:  {}",
            reflect::format_status_line(&resp.status)
        )),
        Err(err) if is_route_not_found(&err) => terminal::println(
            "reflect:  unsupported (running memoryd is an older version without reflect support)",
        ),
        Err(_) => terminal::println("reflect:  ERROR (failed to read reflect status)"),
    }
    match client.sources().await {
        Ok(resp) => {
            if let Some(line) = source::format_status_summary_line(&resp.sources) {
                terminal::println(&line);
            }
        }
        Err(err) if is_route_not_found(&err) => {}
        Err(_) => {
            terminal::println(
                "sources:  ERROR (failed to read source settings; collection paused)",
            );
        }
    }

    let s = &status.store;
    terminal::println(&format!(
        "store:    sources={} sessions={} events={} active_memories={} pending_reviews={}",
        s.sources, s.sessions, s.events, s.active_memories, s.pending_reviews
    ));
    terminal::println(&format!(
        "progress: latest_seq={} verified_seq={} purge_cleanup_pending={}",
        s.latest_seq,
        s.verified_seq,
        if s.purge_cleanup_pending { "yes" } else { "no" }
    ));

    let mi = &status.memory_imports;
    terminal::println(&format!(
        "imports:  files={} project_unknown={} too_large={} invalid_format={} blocked={} unreadable={} rejected={}",
        mi.files,
        mi.project_unknown,
        mi.too_large,
        mi.invalid_format,
        mi.blocked,
        mi.unreadable,
        mi.rejected
    ));

    if !s.issues.is_empty() {
        terminal::println("issues:");
        for issue in &s.issues {
            terminal::println(&format!("  {}: {}", issue.code, issue.count));
        }
    }

    if !status.source_errors.is_empty() {
        terminal::println("source_errors:");
        for err in &status.source_errors {
            match err.backoff_until_ms {
                Some(until) => terminal::println(&format!(
                    "  {}: {} (backoff until {})",
                    err.provider,
                    err.error_code,
                    format_ts(until)
                )),
                None => terminal::println(&format!("  {}: {}", err.provider, err.error_code)),
            }
        }
    }

    print_status_projects(&status.projects);

    ExitCode::SUCCESS
}

fn print_status_projects(projects: &[siltbed_core::api::read::ProjectSummary]) {
    if projects.is_empty() {
        return;
    }
    terminal::println(&format!("projects ({}):", projects.len()));
    for proj in projects {
        let merged = proj
            .merged_into
            .as_ref()
            .map_or_else(String::new, |m| format!(" merged_into={m}"));
        terminal::println(&format!(
            "  {} [{}] {}{}",
            proj.project_id,
            proj.kind.as_str(),
            terminal::sanitize_inline(&proj.name),
            merged
        ));
        for alias in &proj.path_aliases {
            terminal::println(&format!(
                "    alias ({}): {}",
                alias.kind.as_str(),
                terminal::sanitize_inline(&alias.path)
            ));
        }
    }
}

pub async fn run_scan(paths: &SiltbedPaths) -> ExitCode {
    let client = human_client(paths);
    let report = match client.scan().await {
        Ok(rep) => rep,
        Err(err) => return report_api_error(&err),
    };

    terminal::println(&format!(
        "Scan complete: sources_scanned={} batches_ingested={} attributions_updated={} verifications_run={}",
        report.sources_scanned,
        report.batches_ingested,
        report.attributions_updated,
        report.verifications_run
    ));
    let mi = &report.memory_imports;
    terminal::println(&format!(
        "Memory imports: files={} imported={} updated={} project_unknown={} too_large={} invalid_format={} blocked={} unreadable={} rejected={}",
        mi.files,
        mi.imported,
        mi.updated,
        mi.project_unknown,
        mi.too_large,
        mi.invalid_format,
        mi.blocked,
        mi.unreadable,
        mi.rejected
    ));
    if !report.source_errors.is_empty() {
        terminal::println("Source errors:");
        for err in &report.source_errors {
            terminal::println(&format!("  {}: {}", err.provider, err.error_code));
        }
    }
    ExitCode::SUCCESS
}

pub async fn run_backup(paths: &SiltbedPaths, args: BackupArgs) -> ExitCode {
    let client = human_client(paths);
    let resp = match client
        .backup(&HumanBackupRequest {
            rotate_keep: args.keep,
        })
        .await
    {
        Ok(r) => r,
        Err(err) => return report_api_error(&err),
    };

    match resp.outcome {
        BackupOutcome::Created(info) => {
            terminal::println(&format!(
                "Backup created: {} ({} bytes, at {})",
                info.path.display(),
                info.size_bytes,
                format_ts(info.timestamp_ms)
            ));
            if let Some(rot) = resp.rotated {
                terminal::println(&format!(
                    "Rotation: kept {} backup(s), deleted {} older backup(s).",
                    rot.kept.len(),
                    rot.deleted.len()
                ));
            }
            ExitCode::SUCCESS
        }
        BackupOutcome::SourceCorrupt => {
            terminal::eprintln(
                "error: store_corrupt: truth store is corrupt and cannot be backed up",
            );
            ExitCode::FAILURE
        }
    }
}

pub async fn run_stop(paths: &SiltbedPaths) -> ExitCode {
    if !paths.daemon_socket().exists() {
        terminal::println("memoryd is not running.");
        return ExitCode::SUCCESS;
    }

    // Do not auto-spawn a daemon just to stop it.
    let client = HumanClient::new(paths.clone());
    match client.shutdown().await {
        Ok(resp) if resp.accepted => {
            terminal::println("memoryd shutdown requested.");
            ExitCode::SUCCESS
        }
        Ok(_) => {
            terminal::eprintln("error: shutdown_rejected: memoryd declined shutdown request");
            ExitCode::FAILURE
        }
        Err(ApiError::DaemonUnavailable { .. }) => {
            terminal::println("memoryd is not running.");
            ExitCode::SUCCESS
        }
        Err(err) => report_api_error(&err),
    }
}
