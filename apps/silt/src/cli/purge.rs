//! Interactive hard-delete command (`silt purge memory|event|session|project <id>`, §3.10, §3.15).

use std::collections::HashMap;
use std::fs;
use std::io;
use std::process::ExitCode;

use clap::{Args, ValueEnum};
use siltbed_core::api::human::{HumanPurgePlanRequest, HumanPurgeRequest};
use siltbed_core::api::maintenance::{CleanupStepStatus, PurgeCleanupReport};
use siltbed_core::api::purge::{
    MAX_PURGE_PREVIEW_EXCERPT_CHARS, MAX_PURGE_PREVIEW_ITEMS, PurgeMemoryPreview, PurgeOutcome,
    PurgePlan, PurgePlanOutcome, PurgeReport, PurgeTarget,
};
use siltbed_core::ids::{EventId, MemoryId, ProjectId, SessionId};
use siltbed_core::paths::SiltbedPaths;

use crate::cli::format::{format_opt_ts, format_ts, human_client, report_api_error};
use crate::cli::terminal;

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum PurgeKind {
    Memory,
    Event,
    Session,
    Project,
}

#[derive(Debug, Args)]
pub struct PurgeArgs {
    /// Entity kind to permanently purge.
    #[arg(value_enum)]
    pub kind: PurgeKind,

    /// Full ID of the memory, event, session, or project to purge.
    pub id: String,
}

const DAEMON_UPDATE_REQUIRED_ERROR: &str = "error: daemon_update_required: running memoryd is too old to safely purge an entire project; please update and restart memoryd";

pub async fn run_purge(paths: &SiltbedPaths, args: PurgeArgs) -> ExitCode {
    if terminal::require_interactive().is_err() {
        return ExitCode::FAILURE;
    }

    let target = match args.kind {
        PurgeKind::Memory => PurgeTarget::Memory(MemoryId::from_raw(args.id)),
        PurgeKind::Event => PurgeTarget::Event(EventId::from_raw(args.id)),
        PurgeKind::Session => PurgeTarget::Session(SessionId::from_raw(args.id)),
        PurgeKind::Project => PurgeTarget::Project(ProjectId::from_raw(args.id)),
    };

    let client = human_client(paths);
    let (mut plan, mut events_sharing) = match fetch_checked_purge_plan(
        &client,
        &target,
        "error: not_found: purge target not found",
    )
    .await
    {
        Ok(pair) => pair,
        Err(code) => return code,
    };

    loop {
        print_purge_plan(&target, &plan, events_sharing);

        match terminal::confirm_word("Type 'delete' to permanently purge:", "delete") {
            Ok(true) => {}
            Ok(false) => {
                terminal::println("Cancelled (nothing was deleted).");
                return ExitCode::FAILURE;
            }
            Err(err) => {
                terminal::eprintln(&format!("error: failed to read input: {err}"));
                return ExitCode::FAILURE;
            }
        }

        let exec_resp = match client
            .purge(&HumanPurgeRequest {
                target: target.clone(),
                plan_token: plan.plan_token.clone(),
            })
            .await
        {
            Ok(resp) => resp,
            Err(err) => return report_api_error(&err),
        };

        match exec_resp.outcome {
            PurgeOutcome::Purged(report) => {
                print_purge_report(paths, &report, exec_resp.cleanup.as_ref());
                return ExitCode::SUCCESS;
            }
            PurgeOutcome::PlanChanged(_) => {
                let (next_plan, next_sharing) = match fetch_checked_purge_plan(
                    &client,
                    &target,
                    "error: not_found: purge target no longer exists",
                )
                .await
                {
                    Ok(pair) => pair,
                    Err(code) => return code,
                };
                terminal::blank_line();
                terminal::println(
                    "Purge plan changed before execution; review the updated plan and confirm again:",
                );
                plan = next_plan;
                events_sharing = next_sharing;
            }
            PurgeOutcome::NotFound => {
                terminal::eprintln("error: not_found: purge target no longer exists");
                return ExitCode::FAILURE;
            }
        }
    }
}

async fn fetch_checked_purge_plan(
    client: &siltbed_human_api::HumanClient,
    target: &PurgeTarget,
    not_found_msg: &str,
) -> Result<(PurgePlan, Option<usize>), ExitCode> {
    let plan_resp = match client
        .purge_plan(&HumanPurgePlanRequest {
            target: target.clone(),
        })
        .await
    {
        Ok(resp) => resp,
        Err(err) => return Err(report_api_error(&err)),
    };

    let plan = match plan_resp.outcome {
        PurgePlanOutcome::Planned(p) => p,
        PurgePlanOutcome::NotFound => {
            terminal::eprintln(not_found_msg);
            return Err(ExitCode::FAILURE);
        }
    };

    if matches!(target, PurgeTarget::Project(_)) && !plan_resp.token_binds_project_names {
        terminal::eprintln(DAEMON_UPDATE_REQUIRED_ERROR);
        return Err(ExitCode::FAILURE);
    }

    Ok((plan, plan_resp.events_sharing_text))
}

fn target_label(target: &PurgeTarget) -> (&'static str, &str) {
    match target {
        PurgeTarget::Memory(id) => ("memory", id.as_str()),
        PurgeTarget::Event(id) => ("event", id.as_str()),
        PurgeTarget::Session(id) => ("session", id.as_str()),
        PurgeTarget::Project(id) => ("project", id.as_str()),
    }
}

fn print_purge_plan(target: &PurgeTarget, plan: &PurgePlan, events_sharing: Option<usize>) {
    let (kind, id) = target_label(target);
    terminal::println(&format!("Purge preview for {kind} {id}:"));
    terminal::println(&format!(
        "  sessions_to_delete={} events_to_delete={} memories_to_delete={}",
        plan.sessions_to_delete, plan.events_to_delete, plan.memories_to_delete
    ));
    if plan.projects_to_scrub > 0 || plan.sessions_to_scrub_text > 0 {
        terminal::println(&format!(
            "  projects_to_scrub={} sessions_to_scrub_text={}",
            plan.projects_to_scrub, plan.sessions_to_scrub_text
        ));
    }

    print_preview_entities(plan);
    print_preview_memories(plan);

    if plan.events_to_delete > 0 {
        match events_sharing {
            Some(0) => {}
            Some(n) => terminal::println(&format!(
                "  note: {n} other surviving event(s) contain matching text and will not be deleted"
            )),
            None => terminal::println(
                "  note: surviving events sharing text were not counted (> 200 events targeted)",
            ),
        }
    }
}

fn print_preview_entities(plan: &PurgePlan) {
    if !plan.preview.projects.is_empty() {
        terminal::println("  projects to scrub:");
        let shown = plan.preview.projects.len().min(MAX_PURGE_PREVIEW_ITEMS);
        for proj in plan.preview.projects.iter().take(shown) {
            let name = terminal::sanitize_inline(&proj.name);
            if name.is_empty() {
                terminal::println(&format!("    {}", proj.project_id));
            } else {
                terminal::println(&format!("    {} ({name})", proj.project_id));
            }
        }
        print_remaining_count(plan.projects_to_scrub, shown);
    }

    if !plan.preview.sessions.is_empty() {
        terminal::println("  sessions to delete:");
        let shown = plan.preview.sessions.len().min(MAX_PURGE_PREVIEW_ITEMS);
        for sess in plan.preview.sessions.iter().take(shown) {
            let source = format!(
                "{}:{}",
                terminal::sanitize_inline(&sess.provider),
                terminal::sanitize_inline(&sess.native_session_id)
            );
            let time = format_opt_ts(sess.time_ms);
            let excerpt = clean_excerpt(&sess.excerpt);
            if excerpt.is_empty() {
                terminal::println(&format!("    {} ({source}, {time})", sess.session_id));
            } else {
                terminal::println(&format!(
                    "    {} ({source}, {time}) \"{excerpt}\"",
                    sess.session_id
                ));
            }
        }
        print_remaining_count(plan.sessions_to_delete, shown);
    }

    if !plan.preview.events.is_empty() {
        terminal::println("  events to delete:");
        let shown = plan.preview.events.len().min(MAX_PURGE_PREVIEW_ITEMS);
        for ev in plan.preview.events.iter().take(shown) {
            let source = match ev.native_session_id.as_deref() {
                Some(ns) => format!(
                    "{}:{}",
                    terminal::sanitize_inline(&ev.provider),
                    terminal::sanitize_inline(ns)
                ),
                None => terminal::sanitize_inline(&ev.provider),
            };
            let time = format_ts(ev.time_ms);
            let excerpt = clean_excerpt(&ev.excerpt);
            if excerpt.is_empty() {
                terminal::println(&format!("    {} ({source}, {time})", ev.event_id));
            } else {
                terminal::println(&format!(
                    "    {} ({source}, {time}) \"{excerpt}\"",
                    ev.event_id
                ));
            }
        }
        print_remaining_count(plan.events_to_delete, shown);
    }
}

fn print_preview_memories(plan: &PurgePlan) {
    if !plan.deleted_memories.is_empty() {
        let titles = title_map(&plan.preview.deleted_memories);
        terminal::println("  memories to delete:");
        for (idx, notice) in plan.deleted_memories.iter().enumerate() {
            let pin_tag = if notice.pinned { " [pinned]" } else { "" };
            let title_suffix = if idx < MAX_PURGE_PREVIEW_ITEMS {
                titles
                    .get(notice.memory_id.as_str())
                    .map(|t| format!(": {}", terminal::sanitize_inline(t)))
                    .unwrap_or_default()
            } else {
                String::new()
            };
            terminal::println(&format!(
                "    {} ({}){pin_tag}{title_suffix}",
                notice.memory_id,
                notice.reason.as_str()
            ));
        }
    }

    if !plan.superseded_to_archive.is_empty() {
        let titles = title_map(&plan.preview.superseded_memories);
        terminal::println("  superseded memories to archive:");
        for (idx, mid) in plan.superseded_to_archive.iter().enumerate() {
            let title_suffix = if idx < MAX_PURGE_PREVIEW_ITEMS {
                titles
                    .get(mid.as_str())
                    .map(|t| format!(": {}", terminal::sanitize_inline(t)))
                    .unwrap_or_default()
            } else {
                String::new()
            };
            terminal::println(&format!("    {mid}{title_suffix}"));
        }
    }

    if !plan.retained_memories.is_empty() {
        let titles = title_map(&plan.preview.retained_memories);
        terminal::println("  retained memories requiring attention:");
        for (idx, notice) in plan.retained_memories.iter().enumerate() {
            let title_suffix = if idx < MAX_PURGE_PREVIEW_ITEMS {
                titles
                    .get(notice.memory_id.as_str())
                    .map(|t| format!(": {}", terminal::sanitize_inline(t)))
                    .unwrap_or_default()
            } else {
                String::new()
            };
            terminal::println(&format!(
                "    {} ({}){title_suffix}",
                notice.memory_id,
                notice.reason.as_str()
            ));
        }
    }
}

fn print_purge_report(
    paths: &SiltbedPaths,
    report: &PurgeReport,
    cleanup: Option<&PurgeCleanupReport>,
) {
    for line in format_purge_report_lines(paths, report, cleanup) {
        terminal::println(&line);
    }
}

fn format_purge_report_lines(
    paths: &SiltbedPaths,
    report: &PurgeReport,
    cleanup: Option<&PurgeCleanupReport>,
) -> Vec<String> {
    let mut lines = Vec::new();
    lines.push(format!(
        "Purge complete: sessions_deleted={} events_deleted={} memories_deleted={} tombstones_written={}",
        report.sessions_deleted,
        report.events_deleted,
        report.memories_deleted,
        report.tombstones_written
    ));
    if report.evidence_rows_purged > 0 || report.verbatim_memories_revoked > 0 {
        lines.push(format!(
            "  evidence_rows_purged={} verbatim_memories_revoked={}",
            report.evidence_rows_purged, report.verbatim_memories_revoked
        ));
    }
    if !report.wal_truncated {
        lines.push(
            "Warning: WAL was not truncated immediately (another reader may be active); memoryd will retry cleanup."
                .to_string(),
        );
    }
    if !report.retained_memories.is_empty() {
        lines.push("Retained memories requiring manual review:".to_string());
        for notice in &report.retained_memories {
            lines.push(format!(
                "  {} ({})",
                notice.memory_id,
                notice.reason.as_str()
            ));
        }
    }

    push_cleanup_report_lines(paths, cleanup, &mut lines);
    lines
}

fn push_cleanup_report_lines(
    paths: &SiltbedPaths,
    cleanup: Option<&PurgeCleanupReport>,
    lines: &mut Vec<String>,
) {
    match cleanup {
        Some(c) if c.complete => {
            let vectors_not_reported = is_vectors_not_reported(&c.vectors_cleaned);
            if vectors_not_reported {
                lines.push(
                    "Cleanup: complete (index caught up, WAL truncated, vectors not reported, backups rotated)."
                        .to_string(),
                );
                if vectors_dir_has_entries(paths) {
                    lines.push(
                        "Notice: vector files are present in vectors/, and the running memoryd did not report vector cleanup; update or restart memoryd to clean them."
                            .to_string(),
                    );
                }
            } else {
                lines.push(
                    "Cleanup: complete (index caught up, WAL truncated, vectors cleaned, backups rotated)."
                        .to_string(),
                );
            }
            if !c.quarantine_entries.is_empty() {
                lines.push(
                    "Notice: quarantined directories are never auto-deleted and may still contain old bytes:"
                        .to_string(),
                );
                for entry in &c.quarantine_entries {
                    lines.push(format!("  {}", entry.display()));
                }
            }
        }
        Some(c) => {
            lines.push(format!(
                "Cleanup: incomplete (index={} truth_wal={} index_wal={} vectors={} backup={} old_backups={} pending_cleared={}); memoryd will retry.",
                step_label(&c.index_caught_up),
                step_label(&c.truth_wal_truncated),
                step_label(&c.index_wal_truncated),
                step_label(&c.vectors_cleaned),
                step_label(&c.new_backup),
                step_label(&c.old_backups_removed),
                step_label(&c.pending_flag_cleared),
            ));
            if is_vectors_not_reported(&c.vectors_cleaned) && vectors_dir_has_entries(paths) {
                lines.push(
                    "Notice: vector files are present in vectors/, and the running memoryd did not report vector cleanup; update or restart memoryd to clean them."
                        .to_string(),
                );
            }
            let (undeleted_files, unverified_dirs) = c.partition_undeleted_backups();
            if !undeleted_files.is_empty() {
                lines.push(format!(
                    "  undeleted backups: {}",
                    undeleted_files.join(", ")
                ));
            }
            for dir in unverified_dirs {
                lines.push(format!(
                    "  unverified backup directory (could not confirm whether all old backups were removed): {}",
                    terminal::sanitize_inline(dir)
                ));
            }
            if !c.quarantine_entries.is_empty() {
                lines.push("  quarantined directories (manual removal if desired):".to_string());
                for entry in &c.quarantine_entries {
                    lines.push(format!("    {}", entry.display()));
                }
            }
        }
        None => {
            lines.push(
                "Cleanup: deferred (index was not open yet; memoryd will finish cleanup automatically)."
                    .to_string(),
            );
        }
    }
}

fn is_vectors_not_reported(status: &CleanupStepStatus) -> bool {
    matches!(
        status,
        CleanupStepStatus::Skipped {
            reason: "not_reported"
        }
    )
}

fn vectors_dir_has_entries(paths: &SiltbedPaths) -> bool {
    let dir = paths.vectors_dir();
    match fs::symlink_metadata(&dir) {
        Ok(meta) if meta.file_type().is_dir() && !meta.file_type().is_symlink() => {
            fs::read_dir(&dir).map_or(true, |mut rd| rd.next().is_some())
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => false,
        Ok(_) | Err(_) => true,
    }
}

fn step_label(status: &CleanupStepStatus) -> String {
    match status {
        CleanupStepStatus::Done => "done".to_string(),
        CleanupStepStatus::Skipped { reason } => format!("skipped({reason})"),
        CleanupStepStatus::Failed { reason } => format!("failed({reason})"),
    }
}

fn title_map(previews: &[PurgeMemoryPreview]) -> HashMap<&str, &str> {
    previews
        .iter()
        .take(MAX_PURGE_PREVIEW_ITEMS)
        .map(|p| (p.memory_id.as_str(), p.title.as_str()))
        .collect()
}

fn clean_excerpt(raw: &str) -> String {
    let clean = terminal::sanitize_inline(raw);
    let trimmed = clean.trim();
    let mut chars = trimmed.chars();
    let mut out = String::new();
    for _ in 0..MAX_PURGE_PREVIEW_EXCERPT_CHARS {
        let Some(ch) = chars.next() else {
            return out;
        };
        out.push(ch);
    }
    if chars.next().is_some() {
        out.pop();
        out.push('…');
    }
    out
}

fn print_remaining_count(total: usize, shown: usize) {
    let remaining = total.saturating_sub(shown);
    if remaining > 0 {
        terminal::println(&format!("    ... and {remaining} more"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_report() -> PurgeReport {
        PurgeReport {
            sessions_deleted: 0,
            events_deleted: 0,
            memories_deleted: 1,
            projects_scrubbed: 0,
            sessions_text_purged: 0,
            tombstones_written: 1,
            issues_deleted: 0,
            evidence_rows_purged: 0,
            verbatim_memories_revoked: 0,
            deleted_memories: Vec::new(),
            superseded_archived: Vec::new(),
            retained_memories: Vec::new(),
            commit_seq: Some(5),
            wal_truncated: true,
        }
    }

    fn old_daemon_cleanup() -> PurgeCleanupReport {
        // Simulates deserializing a response from an older daemon without `vectors_cleaned`.
        serde_json::from_str(
            r#"{
                "complete": true,
                "index_caught_up": {"outcome": "done"},
                "index_applied_seq": 5,
                "truth_wal_truncated": {"outcome": "done"},
                "index_wal_truncated": {"outcome": "done"},
                "new_backup": {"outcome": "done"},
                "new_backup_path": null,
                "old_backups_removed": {"outcome": "done"},
                "deleted_backups": [],
                "undeleted_backups": [],
                "pending_flag_cleared": {"outcome": "done"},
                "quarantine_listed": {"outcome": "done"},
                "quarantine_entries": []
            }"#,
        )
        .unwrap()
    }

    #[test]
    fn old_daemon_unreported_vectors_never_says_vectors_cleaned_and_warns_when_files_exist() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = SiltbedPaths::from_root(tmp.path().join("sb"));
        let report = sample_report();
        let cleanup = old_daemon_cleanup();

        // Without vectors/ files: never claims "vectors cleaned", notes vectors not reported,
        // and does not emit the update/restart warning.
        let out_empty = format_purge_report_lines(&paths, &report, Some(&cleanup)).join("\n");
        assert!(
            !out_empty.contains("vectors cleaned"),
            "must not claim vectors cleaned: {out_empty}"
        );
        assert!(
            out_empty.contains("vectors not reported"),
            "must say vectors were not reported: {out_empty}"
        );
        assert!(
            !out_empty.contains("restart") && !out_empty.contains("update"),
            "should not warn when vectors/ has no files: {out_empty}"
        );

        // With a file inside vectors/: prompts to update or restart memoryd.
        std::fs::create_dir_all(paths.vectors_dir()).unwrap();
        std::fs::write(paths.vectors_dir().join("old.db"), b"vec").unwrap();
        let out_with_files = format_purge_report_lines(&paths, &report, Some(&cleanup)).join("\n");
        assert!(!out_with_files.contains("vectors cleaned"));
        assert!(out_with_files.contains("vectors not reported"));
        assert!(
            out_with_files.contains("update or restart"),
            "must prompt to update or restart memoryd when vectors/ has files: {out_with_files}"
        );
    }

    #[test]
    fn preflight_check_failed_report_prints_incomplete_not_deferred() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = SiltbedPaths::from_root(tmp.path().join("sb"));
        let report = sample_report();
        let cleanup = PurgeCleanupReport::preflight_check_failed();

        let out = format_purge_report_lines(&paths, &report, Some(&cleanup)).join("\n");
        assert!(
            out.contains("Cleanup: incomplete"),
            "must print incomplete cleanup: {out}"
        );
        assert!(
            out.contains("index=skipped(cleanup_check_failed)")
                && out.contains("truth_wal=skipped(cleanup_check_failed)")
                && out.contains("pending_cleared=skipped(cleanup_check_failed)"),
            "must print skipped(cleanup_check_failed) for steps: {out}"
        );
        assert!(
            !out.contains("Cleanup: deferred") && !out.contains("Cleanup: complete"),
            "must not print deferred or complete: {out}"
        );
    }

    #[test]
    fn incomplete_cleanup_separates_undeleted_backup_files_and_unverified_dirs() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = SiltbedPaths::from_root(tmp.path().join("sb"));
        let report = sample_report();

        let make_cleanup = |entries: Vec<String>| PurgeCleanupReport {
            index_caught_up: CleanupStepStatus::Done,
            index_applied_seq: Some(5),
            truth_wal_truncated: CleanupStepStatus::Done,
            index_wal_truncated: CleanupStepStatus::Done,
            vectors_cleaned: CleanupStepStatus::Done,
            new_backup: CleanupStepStatus::Done,
            new_backup_path: None,
            old_backups_removed: CleanupStepStatus::Failed {
                reason: "backup_delete_failed",
            },
            deleted_backups: Vec::new(),
            undeleted_backups: entries,
            pending_flag_cleared: CleanupStepStatus::Skipped {
                reason: "previous_steps_incomplete",
            },
            quarantine_listed: CleanupStepStatus::Done,
            quarantine_entries: Vec::new(),
            complete: false,
        };

        // 1. Directory only: must NOT print `undeleted backups:`, must print a separate line
        //    explaining that old backups in the directory could not be verified.
        let dir_only = make_cleanup(vec!["/tmp/sb/backups".to_string()]);
        let dir_lines = format_purge_report_lines(&paths, &report, Some(&dir_only));
        let dir_out = dir_lines.join("\n");
        assert!(
            !dir_out.contains("undeleted backups:"),
            "directory-only entry must not emit `undeleted backups:`: {dir_out}"
        );
        assert!(
            dir_lines.iter().any(|l| {
                l.contains("/tmp/sb/backups")
                    && l.contains("could not confirm")
                    && l.contains("old backups")
            }),
            "must emit a dedicated unverified-directory line: {dir_out}"
        );

        // 2. Mix of backup filenames and directory path: files on `undeleted backups:`,
        //    directory on its own line.
        let mixed = make_cleanup(vec![
            "store-1700000000001.db".to_string(),
            "/tmp/sb/backups".to_string(),
            "store-1700000000002.db".to_string(),
        ]);
        let mixed_lines = format_purge_report_lines(&paths, &report, Some(&mixed));
        let mixed_out = mixed_lines.join("\n");
        assert!(
            mixed_lines
                .iter()
                .any(|l| l == "  undeleted backups: store-1700000000001.db, store-1700000000002.db"),
            "filenames must remain in `undeleted backups:` without dir path: {mixed_out}"
        );
        assert!(
            mixed_lines.iter().any(|l| {
                !l.contains("undeleted backups:")
                    && l.contains("/tmp/sb/backups")
                    && l.contains("could not confirm")
            }),
            "directory must be reported on its own line: {mixed_out}"
        );

        // 3. Filenames only: `undeleted backups:` only, no unverified-directory line.
        let files_only = make_cleanup(vec!["store-1700000000003.db".to_string()]);
        let files_lines = format_purge_report_lines(&paths, &report, Some(&files_only));
        let files_out = files_lines.join("\n");
        assert!(
            files_lines
                .iter()
                .any(|l| l == "  undeleted backups: store-1700000000003.db"),
            "filenames-only must print `undeleted backups:`: {files_out}"
        );
        assert!(
            !files_out.contains("could not confirm"),
            "filenames-only must not print unverified-directory line: {files_out}"
        );
    }
}
