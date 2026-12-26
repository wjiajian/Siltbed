//! Vendor transcript parsers and author attribution for L1 ingestion.
//!
//! This crate intentionally does **not** depend on `rusqlite` or `siltbed-store`, so adapters can
//! be developed and tested in isolation. Formats are specified in `docs/VENDOR_FORMATS.md`.

mod antigravity;
mod claude;
pub mod claude_memory;
mod codex;
mod json;
mod reader;
mod scan;
pub mod t3;
#[cfg(test)]
mod testkit;
mod text;

use std::path::{Path, PathBuf};

pub use siltbed_core::ingest::{IngestIssue, NormalizedEvent, SourceCursor, ToolAction};
pub use siltbed_core::model::{QuotedSpan, SourceProvider};
use thiserror::Error;

/// Root directories of the installed vendors; `None` skips that vendor.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VendorHomes {
    pub claude: Option<PathBuf>,
    pub codex: Option<PathBuf>,
    pub gemini: Option<PathBuf>,
    pub t3: Option<PathBuf>,
}

impl VendorHomes {
    /// Resolve default vendor roots beneath `home` from the static source registry plus `.t3`.
    pub fn from_home(home: &Path) -> Self {
        let mut homes = Self {
            t3: Some(home.join(".t3")),
            ..Self::default()
        };
        for src in SOURCES {
            let dir = home.join(src.default_rel_dir);
            match src.provider_id {
                "claude_code" => homes.claude = Some(dir),
                "codex" => homes.codex = Some(dir),
                "antigravity" => homes.gemini = Some(dir),
                _ => {}
            }
        }
        homes
    }

    /// Return the default root directory for a registered transcript source provider.
    pub fn root_for(&self, provider_id: &str) -> Option<&Path> {
        match provider_id {
            "claude_code" => self.claude.as_deref(),
            "codex" => self.codex.as_deref(),
            "antigravity" => self.gemini.as_deref(),
            _ => None,
        }
    }
}

/// Static registry entry describing one built-in transcript source (§8.1).
pub struct SourceDescriptor {
    pub provider_id: &'static str,
    pub display_name: &'static str,
    /// Default root directory relative to the user's home directory.
    pub default_rel_dir: &'static str,
    pub adapter: &'static dyn TranscriptAdapter,
}

static CLAUDE_ADAPTER: ClaudeAdapter = ClaudeAdapter;
static CODEX_ADAPTER: CodexAdapter = CodexAdapter;
static ANTIGRAVITY_ADAPTER: AntigravityAdapter = AntigravityAdapter;

/// Static registry of all built-in conversation transcript sources (§8.1).
pub static SOURCES: &[SourceDescriptor] = &[
    SourceDescriptor {
        provider_id: SourceProvider::ClaudeCode.as_str(),
        display_name: SourceProvider::ClaudeCode.display_name(),
        default_rel_dir: SourceProvider::ClaudeCode.default_rel_dir(),
        adapter: &CLAUDE_ADAPTER,
    },
    SourceDescriptor {
        provider_id: SourceProvider::Codex.as_str(),
        display_name: SourceProvider::Codex.display_name(),
        default_rel_dir: SourceProvider::Codex.default_rel_dir(),
        adapter: &CODEX_ADAPTER,
    },
    SourceDescriptor {
        provider_id: SourceProvider::Antigravity.as_str(),
        display_name: SourceProvider::Antigravity.display_name(),
        default_rel_dir: SourceProvider::Antigravity.default_rel_dir(),
        adapter: &ANTIGRAVITY_ADAPTER,
    },
];

/// Look up a registered transcript source by exact `provider_id` (§8.1).
pub fn find_source(provider_id: &str) -> Option<&'static SourceDescriptor> {
    SOURCES.iter().find(|s| s.provider_id == provider_id)
}

/// One transcript file found on disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredSource {
    pub provider: &'static str,
    /// Stable identity stored in `sources.locator`. It is not always the path: a Codex rollout
    /// keeps its locator when it is archived and compressed.
    pub locator: String,
    /// Native session ID derived from the transcript's path or filename, so even an emptied file
    /// with no parsed lines still identifies its session (§3.13).
    pub native_session_id: String,
    /// Vendor root directory that owns `path`. Opening rejects any symbolic link from `root`
    /// down to `path` and any path outside `root`.
    pub root: PathBuf,
    pub path: PathBuf,
    /// The file belongs to an agent hosted by T3 Code, so its prompts may not come from a human.
    pub t3_managed: bool,
}

/// Parser and author-rule versions an adapter currently applies to a source (§3.13).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AdapterVersions {
    pub parser: i64,
    pub author_rule: i64,
}

/// Outcome of scanning the vendor directories.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Discovery {
    /// Sorted by locator, without duplicates.
    pub sources: Vec<DiscoveredSource>,
    /// Directories or files that exist but cannot be read, or whose name is not usable. Symbolic
    /// links are ignored.
    pub skipped: usize,
}

/// What the store remembers about a source from the previous batch.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SourceState {
    pub cursor: SourceCursor,
    pub fingerprint: Option<String>,
}

/// Session fields known from the transcript itself; absent fields never overwrite stored ones.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionMeta {
    pub native_session_id: String,
    pub parent_native_session_id: Option<String>,
    pub title: Option<String>,
    pub cwd: Option<String>,
    pub git_remote: Option<String>,
    /// Single-layer object with allowlisted keys only.
    pub vendor_meta: serde_json::Map<String, serde_json::Value>,
    pub started_at: Option<i64>,
    pub last_event_at: Option<i64>,
}

/// One unit of parsed output, small enough to be ingested in a single store transaction.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ParseBatch {
    /// `None` if there was nothing new to read. `next` may still have to be stored: a file that
    /// lost all of its lines yields nothing, but the state from before must not be used again.
    pub session: Option<SessionMeta>,
    pub events: Vec<NormalizedEvent>,
    pub issues: Vec<IngestIssue>,
    pub parser_version: i64,
    /// State to store with this batch. Reading again from here yields exactly what follows.
    pub next: SourceState,
    /// The file is not the one the previous state described, so it is being read from the start.
    pub restarted: bool,
    /// Nothing more can be read. Open the file again once it has changed.
    pub at_end: bool,
}

/// Hard upper bounds for one [`ParseBatch`] (§3.12). Callers may tighten limits but never
/// exceed these ceilings.
pub const MAX_BATCH_EVENTS: usize = siltbed_core::ingest::MAX_INGEST_BATCH_EVENTS;
pub const MAX_BATCH_BYTES: u64 = 32 * 1024 * 1024;

/// Upper bounds for one [`ParseBatch`]. Values are clamped to `1..=200` events and
/// `1..=32 MiB` raw bytes. When a closing action group carries staged events that must be
/// delivered atomically with it (§2.1), a batch may exceed a small `max_events` to emit that
/// single unit intact while still staying within [`MAX_BATCH_EVENTS`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ParseLimits {
    pub max_events: usize,
    /// Raw (decompressed) byte budget per batch. Once a batch has advanced the cursor or produced
    /// an event, reading stops before the next line that would exceed this limit. If stopping
    /// would leave the cursor unchanged with no events to deliver, reading continues until it can
    /// advance, so any `max_bytes >= 1` makes progress even when reopening each batch. Overlong
    /// lines (> 16 MiB) are skipped in a streaming pass and may exceed this limit on their own.
    pub max_bytes: u64,
}

impl Default for ParseLimits {
    fn default() -> Self {
        Self {
            max_events: MAX_BATCH_EVENTS,
            max_bytes: MAX_BATCH_BYTES,
        }
    }
}

#[derive(Debug, Error)]
pub enum AdapterError {
    #[error("adapter I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("transcript path is not a regular file")]
    NotAFile,
}

/// A transcript being read. Dropping it at any point loses nothing: every batch carries the state
/// to resume from.
pub trait TranscriptReader: Send {
    fn next_batch(&mut self, limits: &ParseLimits) -> Result<ParseBatch, AdapterError>;
}

/// Implemented once per vendor.
pub trait TranscriptAdapter: Send + Sync {
    /// Stable lowercase identifier, e.g. `"claude_code"`, `"codex"`, `"antigravity"`.
    fn provider_id(&self) -> &'static str;

    fn discover(&self, root: &Path) -> Discovery;

    /// Discover transcripts hosted inside T3 Code's root directory (used only when this source is
    /// enabled with its default directory, §8.4). Defaults to empty for providers whose
    /// transcripts always live under their own vendor root.
    fn discover_t3_hosted(&self, _t3_root: &Path) -> Discovery {
        Discovery::default()
    }

    /// Current parser and author-rule versions for `source` (§3.13).
    fn versions(&self, source: &DiscoveredSource) -> AdapterVersions;

    fn open(
        &self,
        source: &DiscoveredSource,
        state: &SourceState,
    ) -> Result<Box<dyn TranscriptReader>, AdapterError>;
}

pub use antigravity::AntigravityAdapter;
pub use claude::ClaudeAdapter;
pub use codex::CodexAdapter;
