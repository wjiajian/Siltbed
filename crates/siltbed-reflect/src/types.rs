//! Storage-independent output types for background reflection.
//!
//! Input material, proposal, engine kind, and limit types live in `siltbed_core::reflect`
//! (single source of truth).

pub use siltbed_core::reflect::{
    REFLECT_ASSISTANT_PREVIEW_CHARS, REFLECT_DAILY_SESSION_LIMIT, REFLECT_DEFAULT_MODEL,
    REFLECT_EXISTING_MEMORY_BODY_CHARS, REFLECT_MAX_EXISTING_MEMORIES,
    REFLECT_MAX_PROPOSALS_PER_SESSION, REFLECT_MAX_REQUEST_CHARS, REFLECT_MAX_SESSION_FAILURES,
    REFLECT_PENDING_PROPOSAL_LIMIT, REFLECT_QUIET_MS, REFLECT_USER_TURN_MAX_CHARS,
    ReflectEngineKind, ReflectExistingMemory, ReflectProposalInput, ReflectTurn,
};

/// Per-reason counts of candidate items discarded during parsing and verification.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DropCounts {
    pub over_limit: usize,
    pub invalid_format: usize,
    pub invalid_category: usize,
    pub unknown_turn: usize,
    pub implicit_fact_or_lesson: usize,
    pub invalid_action: usize,
    pub invalid_fields: usize,
    pub quote_mismatch: usize,
}

impl DropCounts {
    pub const fn total(&self) -> usize {
        self.over_limit
            + self.invalid_format
            + self.invalid_category
            + self.unknown_turn
            + self.implicit_fact_or_lesson
            + self.invalid_action
            + self.invalid_fields
            + self.quote_mismatch
    }
}

/// Verified proposals and per-reason drop counts from one model response.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReflectParseOutcome {
    pub proposals: Vec<ReflectProposalInput>,
    pub dropped: DropCounts,
}
