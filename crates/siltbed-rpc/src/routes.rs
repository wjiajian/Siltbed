//! Route path constants and fixed wire error codes for the local `/v1/*` RPC API (§3.14).

pub const HELLO: &str = "/v1/hello";
pub const SHUTDOWN: &str = "/v1/shutdown";

// Agent routes (6 orthogonal tools + access policy query)
pub const AGENT_ACCESS: &str = "/v1/agent/access";
pub const AGENT_BOOTSTRAP: &str = "/v1/agent/bootstrap";
pub const AGENT_PAGE: &str = "/v1/agent/page";
pub const AGENT_RECALL: &str = "/v1/agent/recall";
pub const AGENT_OPEN: &str = "/v1/agent/open";
pub const AGENT_REMEMBER: &str = "/v1/agent/remember";
pub const AGENT_ARCHIVE: &str = "/v1/agent/archive";

// Human approval & review routes
pub const HUMAN_REVIEW: &str = "/v1/human/review";
pub const HUMAN_MEMORIES: &str = "/v1/human/memories";
pub const HUMAN_MEMORY_HISTORY: &str = "/v1/human/memory_history";
pub const HUMAN_EDIT: &str = "/v1/human/edit";
pub const HUMAN_SESSIONS: &str = "/v1/human/sessions";
pub const HUMAN_SESSION_EVENTS: &str = "/v1/human/session_events";
pub const HUMAN_SESSION_MEMORIES: &str = "/v1/human/session_memories";
pub const HUMAN_APPROVE: &str = "/v1/human/approve";
pub const HUMAN_DISMISS: &str = "/v1/human/dismiss";
pub const HUMAN_DISMISS_SESSION: &str = "/v1/human/dismiss_session";
pub const HUMAN_UNDO_SESSION_PLAN: &str = "/v1/human/undo_session_plan";
pub const HUMAN_UNDO_SESSION: &str = "/v1/human/undo_session";
pub const HUMAN_REVOKE: &str = "/v1/human/revoke";
pub const HUMAN_ARCHIVE: &str = "/v1/human/archive";
pub const HUMAN_RESTORE: &str = "/v1/human/restore";
pub const HUMAN_PIN: &str = "/v1/human/pin";
pub const HUMAN_UNPIN: &str = "/v1/human/unpin";
pub const HUMAN_DISMISS_ARCHIVE: &str = "/v1/human/dismiss_archive";

// Human read & preview routes
pub const HUMAN_RECALL: &str = "/v1/human/recall";
pub const HUMAN_OPEN: &str = "/v1/human/open";
pub const HUMAN_BOOTSTRAP: &str = "/v1/human/bootstrap";
pub const HUMAN_PAGE: &str = "/v1/human/page";
pub const HUMAN_AGENT_BOOTSTRAP: &str = "/v1/human/agent_bootstrap";
pub const HUMAN_AGENT_RECALL: &str = "/v1/human/agent_recall";

// Human access policy routes
pub const HUMAN_ACCESS: &str = "/v1/human/access";
pub const HUMAN_ACCESS_SET: &str = "/v1/human/access_set";

// Human embedding routes
pub const HUMAN_EMBEDDING: &str = "/v1/human/embedding";
pub const HUMAN_EMBEDDING_RELOAD: &str = "/v1/human/embedding_reload";
pub const HUMAN_EMBEDDING_CONSENT: &str = "/v1/human/embedding_consent";
pub const HUMAN_EMBEDDING_CONSENT_SET: &str = "/v1/human/embedding_consent_set";
pub const HUMAN_EMBEDDING_CONSENT_REVOKE: &str = "/v1/human/embedding_consent_revoke";
pub const HUMAN_EMBEDDING_PROJECTS: &str = "/v1/human/embedding_projects";

// Human background reflection routes (§10.6)
pub const HUMAN_REFLECT: &str = "/v1/human/reflect";
pub const HUMAN_REFLECT_CONSENT_SET: &str = "/v1/human/reflect_consent_set";
pub const HUMAN_REFLECT_CONSENT_REVOKE: &str = "/v1/human/reflect_consent_revoke";
pub const HUMAN_REFLECT_RUN: &str = "/v1/human/reflect_run";
pub const HUMAN_REFLECT_RELOAD: &str = "/v1/human/reflect_reload";

// Human conversation source routes
pub const HUMAN_SOURCES: &str = "/v1/human/sources";
pub const HUMAN_SOURCE_SET: &str = "/v1/human/source_set";

// Human hard-delete routes
pub const HUMAN_PURGE_PLAN: &str = "/v1/human/purge_plan";
pub const HUMAN_PURGE: &str = "/v1/human/purge";

// Human maintenance routes
pub const HUMAN_STATUS: &str = "/v1/human/status";
pub const HUMAN_MAINTENANCE: &str = "/v1/human/maintenance";
pub const HUMAN_BACKUP: &str = "/v1/human/backup";
pub const HUMAN_SCAN: &str = "/v1/human/scan";
pub const HUMAN_SHUTDOWN: &str = "/v1/human/shutdown";

/// Fixed wire error codes returned inside `{ "error": { "code", "message" } }` (§3.14).
pub mod error_codes {
    pub const INVALID_JSON: &str = "invalid_json";
    pub const UNKNOWN_FIELD: &str = "unknown_field";
    pub const BAD_REQUEST: &str = "bad_request";
    pub const FORBIDDEN_ORIGIN: &str = "forbidden_origin";
    pub const INVALID_HOST: &str = "invalid_host";
    pub const NOT_FOUND: &str = "not_found";
    pub const PAYLOAD_TOO_LARGE: &str = "payload_too_large";
    pub const PROJECT_REQUIRED: &str = "project_required";
    pub const AMBIGUOUS_PROJECT: &str = "ambiguous_project";
    pub const AGENT_ACCESS_DISABLED: &str = "agent_access_disabled";
    pub const READ_ACCESS_REQUIRED: &str = "read_access_required";
    pub const UPGRADE_REJECTED: &str = "upgrade_rejected";
    pub const MEMORY_CHANGED: &str = "memory_changed";
    pub const INDEX_NOT_READY: &str = "index_not_ready";
    pub const STORE_CORRUPT: &str = "store_corrupt";
    pub const SHUTTING_DOWN: &str = "shutting_down";
    pub const INTERNAL: &str = "internal";
    pub const SOURCE_DIR_NOT_ABSOLUTE: &str = "source_dir_not_absolute";
    pub const SOURCE_DIR_NOT_FOUND: &str = "source_dir_not_found";
    pub const SOURCE_DIR_UNREADABLE: &str = "source_dir_unreadable";
    pub const SOURCE_DIR_TOO_BROAD: &str = "source_dir_too_broad";
    pub const SOURCE_DIR_OVERLAP: &str = "source_dir_overlap";
    pub const SOURCE_DIR_INVALID: &str = "source_dir_invalid";
    pub const REFLECT_ENGINE_MISMATCH: &str = "reflect_engine_mismatch";
    pub const CONSENT_CHANGED: &str = "consent_changed";
    /// Fallback code synthesized client-side when a non-2xx HTTP body is not a valid `ErrorEnvelope`.
    pub const HTTP_ERROR: &str = "http_error";
}
