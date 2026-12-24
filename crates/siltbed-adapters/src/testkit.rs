//! Checks every vendor parser must pass, whatever its format.

use std::path::Path;

use siltbed_core::model::{
    Lifecycle, Scope, SourceState as EvidenceState, Stance, merge_quoted_spans,
};
use siltbed_core::trust::{
    BootstrapCandidate, BootstrapEligibility, MemoryGuardState, WriteActor,
    evaluate_bootstrap_eligibility,
};

use crate::reader::MAX_ISSUES_PER_BATCH;
use crate::{
    DiscoveredSource, IngestIssue, NormalizedEvent, ParseLimits, SourceState, TranscriptAdapter,
};

/// Upper bound on process peak resident memory for 1 GiB streaming benchmarks (200 MiB).
#[cfg(unix)]
pub(crate) const MAX_BENCH_RSS_BYTES: u64 = 200 * 1024 * 1024;

/// Everything a transcript yields when read to its end.
#[derive(Debug, Default, PartialEq)]
pub(crate) struct Transcript {
    pub events: Vec<NormalizedEvent>,
    pub issues: Vec<IngestIssue>,
    pub state: SourceState,
}

/// Read from `state` to the end, reopening the file for every batch if `reopen` is set.
pub(crate) fn read_from(
    adapter: &dyn TranscriptAdapter,
    source: &DiscoveredSource,
    state: &SourceState,
    limits: &ParseLimits,
    reopen: bool,
) -> Transcript {
    let mut out = Transcript {
        state: state.clone(),
        ..Transcript::default()
    };
    let mut prev_cursor = state.cursor.clone();
    let mut reader = adapter.open(source, state).unwrap();
    for batch_idx in 0..100_000 {
        let batch = reader.next_batch(limits).unwrap();
        assert!(batch.events.len() <= limits.max_events.clamp(1, crate::MAX_BATCH_EVENTS));
        assert!(
            batch.issues.len() <= MAX_ISSUES_PER_BATCH,
            "batch {batch_idx} emitted {} issues (> {MAX_ISSUES_PER_BATCH})",
            batch.issues.len()
        );
        if !batch.at_end {
            assert!(
                (batch_idx == 0 && batch.restarted) || batch.next.cursor != prev_cursor,
                "reader stalled at {:?} without reaching end (batch {batch_idx})",
                batch.next.cursor
            );
        }
        prev_cursor = batch.next.cursor.clone();
        out.events.extend(batch.events);
        out.issues.extend(batch.issues);
        out.state = batch.next;
        if batch.at_end {
            return out;
        }
        if reopen {
            reader = adapter.open(source, &out.state).unwrap();
        }
    }
    panic!("reading never reached the end");
}

pub(crate) fn read_all(adapter: &dyn TranscriptAdapter, source: &DiscoveredSource) -> Transcript {
    read_from(
        adapter,
        source,
        &SourceState::default(),
        &ParseLimits::default(),
        false,
    )
}

/// Assert that `content` yields the exact same event sequence however reading is interrupted:
/// - small `max_events` (1..=4) and small `max_bytes` (1, 2, 17, 257), both reusing one reader and
///   reopening every batch;
/// - truncating at **every** byte offset `0..=content.len()`: every mid-line cut must yield the
///   exact same events, issues, and cursor as cutting at the start of that line, and resuming from
///   every line start must concatenate to the exact event sequence of reading the whole file.
///
/// `source.path` is overwritten; it must not name a compressed file.
pub(crate) fn assert_interruptions_change_nothing(
    adapter: &dyn TranscriptAdapter,
    source: &DiscoveredSource,
    content: &[u8],
) {
    let write = |bytes: &[u8]| std::fs::write(&source.path, bytes).unwrap();
    write(content);
    let whole = read_all(adapter, source);

    for max_events in 1..=4 {
        let limits = ParseLimits {
            max_events,
            ..ParseLimits::default()
        };
        for reopen in [false, true] {
            let start = SourceState::default();
            let pieces = read_from(adapter, source, &start, &limits, reopen);
            assert_eq!(
                pieces.events, whole.events,
                "batches of max_events={max_events}, reopen={reopen}"
            );
            assert_eq!(
                pieces.state, whole.state,
                "batches of max_events={max_events}, reopen={reopen}"
            );
        }
    }

    for max_bytes in [1, 2, 17, 257] {
        let limits = ParseLimits {
            max_bytes,
            ..ParseLimits::default()
        };
        for reopen in [false, true] {
            let start = SourceState::default();
            let pieces = read_from(adapter, source, &start, &limits, reopen);
            assert_eq!(
                pieces.events, whole.events,
                "batches of max_bytes={max_bytes}, reopen={reopen}"
            );
            assert_eq!(
                pieces.state, whole.state,
                "batches of max_bytes={max_bytes}, reopen={reopen}"
            );
        }
    }

    let mut line_start = 0usize;
    for line in content.split_inclusive(|byte| *byte == b'\n') {
        write(&content[..line_start]);
        let prefix = read_all(adapter, source);

        // Resuming from this line boundary must reproduce the exact full event sequence.
        write(content);
        let rest = read_from(
            adapter,
            source,
            &prefix.state,
            &ParseLimits::default(),
            false,
        );
        let mut combined = prefix.events.clone();
        combined.extend(rest.events);
        assert_eq!(
            combined, whole.events,
            "resuming after cut at line start byte {line_start}"
        );
        assert_eq!(
            rest.state, whole.state,
            "final state after cut at line start byte {line_start}"
        );

        // Every incomplete prefix of `line` (before its '\n', or through the end of a trailing
        // half-line) must produce the exact same result as cutting at `line_start`.
        let partial_end = if line.ends_with(b"\n") {
            line_start + line.len() - 1
        } else {
            line_start + line.len()
        };
        for cut in (line_start + 1)..=partial_end {
            write(&content[..cut]);
            let partial = read_all(adapter, source);
            assert_eq!(
                partial, prefix,
                "incomplete line at byte {cut} must match line start {line_start}"
            );
        }
        line_start += line.len();
    }

    // Also verify resuming from the very end when `content` ended with a newline (or was empty).
    if content.is_empty() || content.ends_with(b"\n") {
        write(content);
        let rest = read_from(
            adapter,
            source,
            &whole.state,
            &ParseLimits::default(),
            false,
        );
        assert_eq!(rest.events, []);
        assert_eq!(rest.state, whole.state);
    }
}

/// Whether `quote` can become a memory without the user approving it, as far as `event` decides.
fn passes_for_words_of_the_user(event: &NormalizedEvent, quote: &str) -> bool {
    let quoted_spans = merge_quoted_spans(
        &[
            event.quoted_spans.as_slice(),
            event.t3_quoted_spans.as_slice(),
        ]
        .concat(),
    );
    let decision = evaluate_bootstrap_eligibility(&BootstrapCandidate {
        scope: Scope::Project,
        lifecycle: Lifecycle::Durable,
        stance: Stance::Affirmed,
        actor: WriteActor::Agent,
        current_effective_basis: None,
        guards: MemoryGuardState::default(),
        source_state: EvidenceState::Matched,
        evidence_author: Some(event.author_kind),
        event_text: Some(&event.text),
        event_quoted_spans: &quoted_spans,
        quote: Some(quote),
        body: quote,
        allow_global_policy_override: false,
    });
    matches!(decision.eligibility, BootstrapEligibility::Eligible(_))
}

/// Assert that nothing inside one of the `tags` passes for the words of the user, wherever the text
/// blocks of a message split them. `read` parses a message with the given blocks.
pub(crate) fn assert_tags_hide_text_however_split(
    tags: &[&str],
    read: impl Fn(&[&str]) -> NormalizedEvent,
) {
    const QUOTE: &str = "以后每次运行单元测试。";
    assert!(passes_for_words_of_the_user(&read(&["", QUOTE]), QUOTE));
    for tag in tags {
        let text = format!("ok\n<{tag}>\n\n{QUOTE}\n\n</{tag}>\n");
        for (cut, _) in text.char_indices() {
            let blocks = [&text[..cut], &text[cut..]];
            let event = read(&blocks);
            assert!(
                !passes_for_words_of_the_user(&event, QUOTE),
                "{blocks:?} {event:?}"
            );
        }
    }
}

pub(crate) fn source_in(provider: &'static str, root: &Path, path: &Path) -> DiscoveredSource {
    DiscoveredSource {
        provider,
        locator: path.display().to_string(),
        root: root.to_path_buf(),
        path: path.to_path_buf(),
        t3_managed: false,
    }
}

pub(crate) fn source_at(provider: &'static str, path: &Path) -> DiscoveredSource {
    source_in(provider, path.parent().unwrap_or(path), path)
}

/// Process high-water-mark resident set size in bytes via `getrusage(RUSAGE_SELF)`.
#[cfg(unix)]
#[allow(unsafe_code)]
pub(crate) fn peak_rss_bytes() -> u64 {
    let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::getrusage(libc::RUSAGE_SELF, &raw mut usage) };
    assert_eq!(rc, 0, "getrusage(RUSAGE_SELF) failed");
    let raw = u64::try_from(usage.ru_maxrss).unwrap_or(0);
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    {
        raw
    }
    #[cfg(not(any(target_os = "macos", target_os = "ios")))]
    {
        raw.saturating_mul(1024)
    }
}
