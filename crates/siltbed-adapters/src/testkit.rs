//! Checks every vendor parser must pass, whatever its format.

use std::collections::BTreeMap;
use std::path::Path;

use crate::{
    DiscoveredSource, IngestIssue, NormalizedEvent, ParseLimits, SourceState, TranscriptAdapter,
};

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
    let mut reader = adapter.open(source, state).unwrap();
    for _ in 0..100_000 {
        let batch = reader.next_batch(limits).unwrap();
        assert!(batch.events.len() <= limits.max_events);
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

/// Assert that `content` yields the same events however reading is interrupted: with batches of
/// every small size, and wherever the file could have ended before the rest was written.
///
/// An unfinished line counts for nothing, whatever is there of it, so a few places in each line
/// stand for all.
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
    let expected = by_key(&whole.events);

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
                "batches of {max_events}, {reopen}"
            );
            assert_eq!(
                pieces.state, whole.state,
                "batches of {max_events}, {reopen}"
            );
        }
    }

    let mut start = 0;
    let mut cuts = Vec::new();
    for line in content.split_inclusive(|byte| *byte == b'\n') {
        cuts.extend([0, 1, line.len() / 2, line.len() - 1].map(|at| start + at));
        start += line.len();
    }
    for cut in cuts {
        write(&content[..cut]);
        let mut events = read_all(adapter, source);
        write(content);
        let rest = read_from(
            adapter,
            source,
            &events.state,
            &ParseLimits::default(),
            false,
        );
        events.events.extend(rest.events);
        assert_eq!(
            by_key(&events.events),
            expected,
            "file first ended at byte {cut}"
        );
        assert_eq!(rest.state, whole.state, "file first ended at byte {cut}");
    }
}

/// Index events by identity; the same event read twice must be the same in every field.
fn by_key(events: &[NormalizedEvent]) -> BTreeMap<String, NormalizedEvent> {
    let mut out: BTreeMap<String, NormalizedEvent> = BTreeMap::new();
    for event in events {
        if let Some(earlier) = out.insert(event.dedupe_key.clone(), event.clone()) {
            assert_eq!(&earlier, event, "one key, two different events");
        }
    }
    out
}

pub(crate) fn source_at(provider: &'static str, path: &Path) -> DiscoveredSource {
    DiscoveredSource {
        provider,
        locator: path.display().to_string(),
        path: path.to_path_buf(),
        t3_managed: false,
    }
}
