//! Shared request and response size/count limits enforced by both daemon and clients (§3.14).

pub use crate::api::read::{
    MAX_NEIGHBOR_CHARS, MAX_NEIGHBOR_EVENTS, MAX_OPEN_EVENT_CHARS, MAX_OTHER_VERSIONS,
};
pub use crate::model::{
    MAX_BODY_BYTES, MAX_GIT_BRANCH_LEN, MAX_NATIVE_SESSION_ID_LEN, MAX_PROVIDER_LEN,
    MAX_QUOTE_BYTES, MAX_REASON_CHARS, MAX_REFS_COUNT, MAX_TITLE_CHARS, MAX_TOPIC_KEY_LEN,
};
pub use crate::recall::{
    MAX_RECALL_LIMIT, MAX_RECALL_QUERIES, MAX_RECALL_QUERY_CHARS, MAX_SNIPPET_CHARS,
};

/// Maximum JSON request body accepted by `memoryd` (512 KiB, §3.14).
pub const MAX_REQUEST_BODY_BYTES: usize = 512 * 1024;

/// Maximum HTTP response body read by RPC clients (8 MiB, §3.14).
pub const MAX_RESPONSE_BODY_BYTES: usize = 8 * 1024 * 1024;

/// Default per-request RPC timeout in milliseconds (10 s, §3.14).
pub const DEFAULT_REQUEST_TIMEOUT_MS: u64 = 10_000;

/// Default deadline for on-demand daemon startup in milliseconds (5 s, §3.14).
pub const DEFAULT_SPAWN_TIMEOUT_MS: u64 = 5_000;

/// Retry interval when polling for a newly spawned daemon socket (25 ms, §3.14).
pub const SPAWN_POLL_INTERVAL_MS: u64 = 25;

/// Delay before attempting a second spawn if the first child exited early (200 ms, §3.14).
pub const SPAWN_RESPAWN_DELAY_MS: u64 = 200;

/// Truncation threshold for `<root>/run/memoryd.log` on open (5 MiB, §3.13).
pub const MAX_DAEMON_LOG_BYTES: u64 = 5 * 1024 * 1024;

/// Default page size for `recall`.
pub const DEFAULT_RECALL_LIMIT: usize = 20;

/// Default token budget for `bootstrap` rendering.
pub const DEFAULT_BOOTSTRAP_TOKEN_BUDGET: usize = 800;

/// Upper bound on `bootstrap` token budget accepted over RPC.
pub const MAX_BOOTSTRAP_TOKEN_BUDGET: usize = 32_000;

/// Default token budget for Agent `page` rendering (§9.2).
pub const DEFAULT_PAGE_TOKEN_BUDGET: usize = 4_000;

/// Upper bound on Agent `page` token budget accepted over RPC (§9.2).
pub const MAX_PAGE_TOKEN_BUDGET: usize = 12_000;

/// Upper bound on items returned by `/v1/human/review` in one response.
pub const MAX_PENDING_REVIEWS_LIMIT: usize = 500;

/// Size at which a page of `/v1/human/review` ends, well below [`MAX_RESPONSE_BODY_BYTES`].
pub const REVIEW_PAGE_BYTES: usize = 4 * 1024 * 1024;

/// Default page size for `/v1/human/memories` (§11.1).
pub const DEFAULT_MEMORIES_LIMIT: usize = 100;

/// Upper bound on items returned by `/v1/human/memories` in one response (§11.1).
pub const MAX_MEMORIES_LIMIT: usize = 500;

/// Soft JSON response size limit (1 MiB) for one page of `/v1/human/memories` (§5, §11.1).
pub const MEMORIES_PAGE_BYTES: usize = 1024 * 1024;

/// Maximum Unicode scalar count for `body_excerpt` in `/v1/human/memories` (§11.1).
pub const MAX_MEMORY_EXCERPT_CHARS: usize = 200;

/// Maximum versions returned by `/v1/human/memory_history` (§11.1).
pub const MAX_MEMORY_HISTORY_VERSIONS: usize = 50;

/// Maximum review actions returned by `/v1/human/memory_history` (§11.1).
pub const MAX_MEMORY_HISTORY_ACTIONS: usize = 100;

/// Default page size for `/v1/human/sessions` (§13.2).
pub const DEFAULT_SESSIONS_LIMIT: usize = 100;

/// Upper bound on items returned by `/v1/human/sessions` in one response (§13.2).
pub const MAX_SESSIONS_LIMIT: usize = 200;

/// Maximum number of IDs accepted by `/v1/human/sessions` in `session_ids` mode (§13.2).
pub const MAX_SESSION_IDS_LOOKUP: usize = 100;

/// Soft JSON response size limit (1 MiB) for one page of `/v1/human/sessions` (§5, §13.2).
pub const SESSIONS_PAGE_BYTES: usize = 1024 * 1024;

/// Maximum Unicode scalar count for fallback session titles derived from the first human message (§13.2).
pub const MAX_SESSION_TITLE_FALLBACK_CHARS: usize = 80;

/// Default page size for `/v1/human/session_events` (§13.2).
pub const DEFAULT_SESSION_EVENTS_LIMIT: usize = 50;

/// Upper bound on items returned by `/v1/human/session_events` in one response (§13.2).
pub const MAX_SESSION_EVENTS_LIMIT: usize = 100;

/// Maximum Unicode scalar count per message text returned by `/v1/human/session_events` (§13.2).
pub const MAX_SESSION_EVENT_CHARS: usize = 4_000;

/// Soft JSON response size limit (1 MiB) for one page of `/v1/human/session_events` (§5, §13.2).
pub const SESSION_EVENTS_PAGE_BYTES: usize = 1024 * 1024;

/// Default page size for `/v1/human/session_memories` (§13.2).
pub const DEFAULT_SESSION_MEMORIES_LIMIT: usize = 100;

/// Upper bound on items returned by `/v1/human/session_memories` in one response (§13.2).
pub const MAX_SESSION_MEMORIES_LIMIT: usize = 200;

/// Soft JSON response size limit (1 MiB) for one page of `/v1/human/session_memories` (§5, §13.2).
pub const SESSION_MEMORIES_PAGE_BYTES: usize = 1024 * 1024;

/// Upper bound on a single context metadata string (`cwd`, `git_remote`, `git_common_dir`, etc.).
pub const MAX_CONTEXT_FIELD_BYTES: usize = 4 * 1024;
