//! Local read-only dry-run transcript counter (`silt ingest --dry-run`, §3.15).

use std::collections::HashSet;
use std::fs;
use std::path::PathBuf;
use std::process::ExitCode;

use clap::Args;
use siltbed_adapters::{
    AntigravityAdapter, ClaudeAdapter, CodexAdapter, ParseLimits, SourceState, TranscriptAdapter,
    VendorHomes,
};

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

pub fn run_ingest(args: IngestArgs) -> ExitCode {
    if !args.dry_run {
        terminal::eprintln(
            "error: ingestion runs automatically in memoryd; use `silt scan` to trigger an immediate scan, or `silt ingest --dry-run` to inspect local transcripts without writing",
        );
        return ExitCode::FAILURE;
    }

    let homes = resolve_vendor_homes_from_env();
    let adapters: [&dyn TranscriptAdapter; 3] =
        [&ClaudeAdapter, &CodexAdapter, &AntigravityAdapter];

    let mut total = ProviderCounts::default();

    for adapter in adapters {
        let counts = count_provider(adapter, &homes);
        terminal::println(&format!(
            "{}: sources={} sessions={} events={} issues={} skipped={} read_errors={}",
            adapter.provider_id(),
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

fn count_provider(adapter: &dyn TranscriptAdapter, homes: &VendorHomes) -> ProviderCounts {
    let discovery = adapter.discover(homes);
    let mut counts = ProviderCounts {
        sources: discovery.sources.len(),
        skipped: discovery.skipped,
        ..ProviderCounts::default()
    };
    let mut sessions: HashSet<String> = HashSet::new();
    let limits = ParseLimits::default();

    for source in &discovery.sources {
        let Ok(mut reader) = adapter.open(source, &SourceState::default()) else {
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

fn resolve_vendor_homes_from_env() -> VendorHomes {
    let Some(home) = std::env::var_os("HOME").map(PathBuf::from) else {
        return VendorHomes::default();
    };
    let resolve = |name: &str| -> Option<PathBuf> {
        let path = home.join(name);
        Some(fs::canonicalize(&path).unwrap_or(path))
    };
    VendorHomes {
        claude: resolve(".claude"),
        codex: resolve(".codex"),
        gemini: resolve(".gemini"),
        t3: resolve(".t3"),
    }
}
