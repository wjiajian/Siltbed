//! Local read-only dry-run transcript counter (`silt ingest --dry-run`, §3.15, §8.1).

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::Args;
use siltbed_adapters::{ParseLimits, SOURCES, SourceDescriptor, SourceState};
use siltbed_core::paths::SiltbedPaths;
use siltbed_store::probe_source_settings;

use crate::cli::terminal;

#[derive(Debug, Clone, Copy, Args)]
pub struct IngestArgs {
    /// Parse vendor transcripts locally without contacting memoryd or writing any files.
    #[arg(long)]
    pub dry_run: bool,
}

#[derive(Debug, Default)]
struct ProviderCounts {
    sources: usize,
    skipped: usize,
    sessions: usize,
    events: usize,
    issues: usize,
    read_errors: usize,
}

pub fn run_ingest(paths: &SiltbedPaths, args: IngestArgs) -> ExitCode {
    if !args.dry_run {
        terminal::eprintln(
            "error: ingestion runs automatically in memoryd; use `silt scan` to trigger an immediate scan, or `silt ingest --dry-run` to inspect local transcripts without writing",
        );
        return ExitCode::FAILURE;
    }

    let settings = match probe_source_settings(paths) {
        Ok(settings) => settings,
        Err(err) => {
            terminal::eprintln(&format!(
                "error: failed to read source settings from store.db: {err}"
            ));
            return ExitCode::FAILURE;
        }
    };

    let home = std::env::var_os("HOME").map(PathBuf::from);
    let mut total = ProviderCounts::default();

    for desc in SOURCES {
        let setting = settings
            .as_deref()
            .and_then(|list| list.iter().find(|s| s.provider == desc.provider_id));
        if setting.is_some_and(|s| !s.enabled) {
            terminal::println(&format!("{}: disabled", desc.provider_id));
            continue;
        }

        let custom_root = setting.and_then(|s| s.root_dir.as_deref()).map(Path::new);
        let counts = count_provider(desc, home.as_deref(), custom_root);
        terminal::println(&format!(
            "{}: sources={} sessions={} events={} issues={} skipped={} read_errors={}",
            desc.provider_id,
            counts.sources,
            counts.sessions,
            counts.events,
            counts.issues,
            counts.skipped,
            counts.read_errors
        ));
        total.sources += counts.sources;
        total.skipped += counts.skipped;
        total.sessions += counts.sessions;
        total.events += counts.events;
        total.issues += counts.issues;
        total.read_errors += counts.read_errors;
    }

    terminal::println(&format!(
        "total: sources={} sessions={} events={} issues={} skipped={} read_errors={}",
        total.sources, total.sessions, total.events, total.issues, total.skipped, total.read_errors
    ));

    ExitCode::SUCCESS
}

fn count_provider(
    desc: &SourceDescriptor,
    home: Option<&Path>,
    custom_root: Option<&Path>,
) -> ProviderCounts {
    let mut discoveries = Vec::new();
    if let Some(custom) = custom_root {
        let dir = resolve_dir(custom);
        discoveries.push(desc.adapter.discover(&dir));
    } else {
        let Some(home) = home else {
            return ProviderCounts::default();
        };
        let default_root = resolve_dir(&home.join(desc.default_rel_dir));
        discoveries.push(desc.adapter.discover(&default_root));
        let t3_root = resolve_dir(&home.join(".t3"));
        discoveries.push(desc.adapter.discover_t3_hosted(&t3_root));
    }

    let mut discovered = Vec::new();
    let mut seen_locators = HashSet::new();
    let mut skipped = 0usize;
    for discovery in discoveries {
        skipped += discovery.skipped;
        for source in discovery.sources {
            if seen_locators.insert(source.locator.clone()) {
                discovered.push(source);
            }
        }
    }

    let mut counts = ProviderCounts {
        sources: discovered.len(),
        skipped,
        ..ProviderCounts::default()
    };
    let mut sessions: HashSet<String> = HashSet::new();
    let limits = ParseLimits::default();

    for source in &discovered {
        let Ok(mut reader) = desc.adapter.open(source, &SourceState::default()) else {
            counts.read_errors += 1;
            continue;
        };

        let mut saw_session = false;
        loop {
            let Ok(batch) = reader.next_batch(&limits) else {
                counts.read_errors += 1;
                break;
            };
            if let Some(meta) = batch.session
                && !meta.native_session_id.is_empty()
            {
                sessions.insert(meta.native_session_id);
                saw_session = true;
            }
            for ev in &batch.events {
                if !ev.native_session_id.is_empty() {
                    sessions.insert(ev.native_session_id.clone());
                    saw_session = true;
                }
            }
            counts.events += batch.events.len();
            counts.issues += batch.issues.len();
            if batch.at_end {
                break;
            }
        }
        if !saw_session && !source.native_session_id.is_empty() {
            sessions.insert(source.native_session_id.clone());
        }
    }

    counts.sessions = sessions.len();
    counts
}

fn resolve_dir(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}
