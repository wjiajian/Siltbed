//! Pure, I/O-free collector logic: source ordering, backoff, change/version planning,
//! attribution scheduling, stamp hashing, and auto-round deadlines (§3.13).

use std::cmp::Ordering;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use siltbed_adapters::{AdapterVersions, ParseBatch, SessionMeta};
use siltbed_core::hash::CanonicalHasher;
use siltbed_core::ingest::SourceCursor;
use siltbed_core::t3::{T3Message, T3Session};
use siltbed_store::{ProjectIdentity, SourceFile, SourceState as StoredSourceState};

use crate::cwd::project_cwd;

const DOMAIN_ATTRIBUTION_STAMP: &str = "siltbed:attribution_stamp:v1";

pub(crate) const MINUTE_MS: i64 = 60_000;
pub(crate) const HOUR_MS: i64 = 60 * MINUTE_MS;
pub(crate) const DAY_MS: i64 = 24 * HOUR_MS;
pub(crate) const MAX_BACKOFF_MS: i64 = HOUR_MS;

pub(crate) const DEBOUNCE_DELAY: Duration = Duration::from_millis(500);
pub(crate) const MAX_DEBOUNCE_WAIT: Duration = Duration::from_secs(2);
pub(crate) const MIN_ROUND_GAP: Duration = Duration::from_secs(2);
pub(crate) const RECONCILE_INTERVAL: Duration = Duration::from_secs(60);

/// One discovered source paired with the file metadata sampled before opening it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SourceOrderKey<'a> {
    pub provider: &'a str,
    pub locator: &'a str,
    pub mtime_ns: Option<i64>,
}

/// Compare two sources so newer files (larger `mtime_ns`) come first, with `None` last and
/// `(provider, locator)` ascending as a deterministic tie-breaker (§3.13).
pub(crate) fn compare_source_order(a: &SourceOrderKey<'_>, b: &SourceOrderKey<'_>) -> Ordering {
    match (a.mtime_ns, b.mtime_ns) {
        (Some(ma), Some(mb)) => mb.cmp(&ma),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => Ordering::Equal,
    }
    .then_with(|| a.provider.cmp(b.provider))
    .then_with(|| a.locator.cmp(b.locator))
}

/// Sort `items` in place from newest file to oldest, using `(provider, locator)` to break ties.
pub(crate) fn sort_sources_by_mtime_desc<T>(
    items: &mut [T],
    mut key: impl FnMut(&T) -> SourceOrderKey<'_>,
) {
    items.sort_by(|a, b| compare_source_order(&key(a), &key(b)));
}

/// Exponential per-source retry backoff: 1, 2, 4, 8, 16, 32, 60 minutes (§3.13).
pub(crate) fn backoff_duration_ms(failures: u32) -> i64 {
    let shift = failures.saturating_sub(1).min(6);
    let minutes = 1_i64 << shift;
    minutes.saturating_mul(MINUTE_MS).min(MAX_BACKOFF_MS)
}

/// How to read a discovered source during a collection round (§3.13 steps 2–3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReadPlan {
    /// File length and mtime match what is stored, and no runnable version upgrade is needed.
    Skip,
    /// Open from the stored cursor and fingerprint.
    Incremental,
    /// Open from byte 0 due to a version upgrade, keeping the stored cursor as `expected_cursor`.
    RereadFromStart,
}

/// Decide whether a source should be skipped, read incrementally, or reread from the start.
pub(crate) fn plan_source_read(
    stored: Option<&StoredSourceState>,
    file_before: SourceFile,
    current_versions: AdapterVersions,
    is_t3_hosted: bool,
    t3_available: bool,
) -> ReadPlan {
    let Some(stored) = stored else {
        return ReadPlan::Incremental;
    };
    let parser_behind = stored.parser_version < current_versions.parser;
    let author_rule_behind = stored.author_rule_version < current_versions.author_rule;

    if author_rule_behind {
        // Defer author-rule upgrades for T3-hosted sessions while T3 is unreadable; otherwise
        // upgrading `author_rule_version` would replace known T3 verdicts with `unknown` (§3.13).
        if is_t3_hosted && !t3_available {
            return ReadPlan::Skip;
        }
        return ReadPlan::RereadFromStart;
    }
    if parser_behind {
        // Parser-only upgrades keep existing T3 verdicts via `core::claims`, so never defer them.
        return ReadPlan::RereadFromStart;
    }
    if stored.file == Some(file_before) {
        return ReadPlan::Skip;
    }
    ReadPlan::Incremental
}

/// Decide whether a parsed batch needs to be submitted to `ingest_batch` (§3.13 step 2).
///
/// Even an empty batch must be saved when `next` or `session` changed, when restarting (e.g. an
/// emptied file), or when EOF file length/mtime differs from the stored values.
#[allow(clippy::too_many_arguments)]
pub(crate) fn should_submit_batch(
    batch: &ParseBatch,
    stored: Option<&StoredSourceState>,
    expected_cursor: Option<&SourceCursor>,
    file_before: SourceFile,
    current_versions: AdapterVersions,
    is_first_batch: bool,
    batch_reread: bool,
) -> bool {
    if !batch.events.is_empty()
        || !batch.issues.is_empty()
        || batch.session.is_some()
        || batch_reread
    {
        return true;
    }
    let Some(stored) = stored else {
        return true;
    };
    if expected_cursor != Some(&batch.next.cursor) {
        return true;
    }
    if is_first_batch
        && (stored.fingerprint != batch.next.fingerprint
            || stored.parser_version != batch.parser_version
            || stored.author_rule_version != current_versions.author_rule)
    {
        return true;
    }
    batch.at_end && stored.file != Some(file_before)
}

/// File metadata signature of a single file on disk (used for `statev2.sqlite` and `-wal`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FileSig {
    pub len: u64,
    pub mtime_ns: i64,
    #[cfg(unix)]
    pub dev: u64,
    #[cfg(unix)]
    pub ino: u64,
}

/// Combined signature of T3's SQLite database and its `-wal` sidecar (§3.13).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct T3FileSig {
    pub main: Option<FileSig>,
    pub wal: Option<FileSig>,
}

/// Snapshot of what was last compared when deciding whether to re-check a session's T3 stamp.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AttributionCheckState {
    pub locators: Vec<String>,
    pub own_thread_ids: Vec<String>,
    pub unplaced_thread_ids: Arc<[String]>,
    pub t3_sig: T3FileSig,
    pub checked_at_ms: i64,
}

/// Inputs to [`should_check_attribution`].
pub(crate) struct AttributionCheckInput<'a> {
    pub due: bool,
    pub has_stored_stamp: bool,
    pub last_check: Option<&'a AttributionCheckState>,
    pub current_locators: &'a [String],
    pub current_own_thread_ids: &'a [String],
    pub current_unplaced_thread_ids: &'a [String],
    pub current_t3_sig: T3FileSig,
    pub last_event_at: Option<i64>,
    pub now_ms: i64,
}

/// Whether the collector should read T3 messages and compare `attribution_stamp` for a T3-managed
/// session during this round (§3.13).
pub(crate) fn should_check_attribution(input: &AttributionCheckInput<'_>) -> bool {
    if input.due || !input.has_stored_stamp {
        return true;
    }
    let Some(last) = input.last_check else {
        // First check after daemon startup covers older sessions too (§3.13).
        return true;
    };
    if last.locators.as_slice() != input.current_locators
        || last.own_thread_ids.as_slice() != input.current_own_thread_ids
        || last.unplaced_thread_ids.as_ref() != input.current_unplaced_thread_ids
    {
        return true;
    }
    if last.t3_sig == input.current_t3_sig {
        return false;
    }
    let is_recent = input
        .last_event_at
        .is_some_and(|ts| input.now_ms.saturating_sub(ts) <= DAY_MS);
    if is_recent {
        return true;
    }
    input.now_ms.saturating_sub(last.checked_at_ms) >= HOUR_MS
}

/// Compute the 32-byte `sessions.attribution_stamp` digest over the exact evidence actually used
/// for attribution: sorted readable source locators, sorted own+ancestor thread IDs, sorted
/// unplaced thread IDs, and every field of every returned `T3Message` (§3.13).
pub(crate) fn compute_attribution_stamp(
    readable_locators: &[String],
    own_thread_ids: &[String],
    unplaced_thread_ids: &[String],
    messages: &[T3Message],
) -> [u8; 32] {
    let mut h = CanonicalHasher::new(DOMAIN_ATTRIBUTION_STAMP);
    h.update_list_len(readable_locators.len());
    for locator in readable_locators {
        h.update_str(locator);
    }
    h.update_list_len(own_thread_ids.len());
    for thread_id in own_thread_ids {
        h.update_str(thread_id);
    }
    h.update_list_len(unplaced_thread_ids.len());
    for thread_id in unplaced_thread_ids {
        h.update_str(thread_id);
    }
    h.update_list_len(messages.len());
    for msg in messages {
        h.update_str(&msg.message_id);
        h.update_str(&msg.created_by);
        h.update_str(&msg.creation_source);
        h.update_bool(msg.is_notification);
        h.update_opt_str(msg.text.as_deref());
        h.update_opt_i64(msg.created_at);
    }
    h.finalize()
}

/// Build a [`ProjectIdentity`] from session metadata and optional T3 workspace, filtering out `/`
/// and the user's home directory via [`project_cwd`] (§3.13).
pub(crate) fn project_identity_from_meta(
    meta: Option<&SessionMeta>,
    t3_session: Option<&T3Session>,
    home: Option<&Path>,
) -> Option<ProjectIdentity> {
    let git_remote = meta.and_then(|m| m.git_remote.clone());
    let cwd = project_cwd(meta.and_then(|m| m.cwd.as_deref()), home).map(str::to_owned);
    let t3_workspace =
        project_cwd(t3_session.and_then(|s| s.workspace_root.as_deref()), home).map(str::to_owned);
    if git_remote.is_none() && cwd.is_none() && t3_workspace.is_none() {
        return None;
    }
    Some(ProjectIdentity {
        name: None,
        git_remote,
        git_common_dir: None,
        t3_workspace,
        cwd,
    })
}

/// Compute when the next automatic collection round should run given:
/// - `last_round_end`: when the last round ended (`None` means the startup round is due now)
/// - `first_dirty` / `last_dirty`: timestamps of pending filesystem watcher notifications
///
/// Enforces 500 ms trailing debounce (capped at 2 s from `first_dirty`), at least 2 s gap after
/// the previous round, and a 60 s fallback reconciliation interval (§3.13).
pub(crate) fn next_auto_round_deadline(
    last_round_end: Option<Instant>,
    first_dirty: Option<Instant>,
    last_dirty: Option<Instant>,
) -> Option<Instant> {
    let last_end = last_round_end?;
    let reconcile_at = last_end + RECONCILE_INTERVAL;
    let Some(first) = first_dirty else {
        return Some(reconcile_at);
    };
    let last = last_dirty.unwrap_or(first);
    let debounced = (last + DEBOUNCE_DELAY).min(first + MAX_DEBOUNCE_WAIT);
    let min_gap_at = last_end + MIN_ROUND_GAP;
    Some(debounced.max(min_gap_at).min(reconcile_at))
}
