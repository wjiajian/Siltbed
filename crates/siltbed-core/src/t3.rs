//! Plain records read from the T3 Code database (§3.12). Matching them to transcripts is the
//! adapters' job; reading them is the store's.

use std::sync::Arc;

/// All sessions of supported agents and the threads whose session could not be determined.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct T3Sessions {
    /// Sessions of supported agents, sorted by provider and native session ID.
    pub sessions: Vec<T3Session>,
    /// Threads that may have run in any session because T3 Code's mapping for them cannot be read
    /// or contradicts itself, sorted and deduplicated.
    pub unplaced_thread_ids: Vec<String>,
}

/// A native session hosted by T3 Code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct T3Session {
    /// Siltbed's provider identifier, not T3's driver name.
    pub provider: String,
    pub native_session_id: String,
    /// Every T3 thread that ran in this session, sorted.
    pub thread_ids: Vec<String>,
    pub title: Option<Arc<str>>,
    pub workspace_root: Option<Arc<str>>,
    /// Set if the session's thread is a subagent of a thread with the same provider.
    pub parent_native_session_id: Option<String>,
}

/// A prompt recorded by T3 Code.
///
/// What cannot be read is `None`: any prompt near a record without a text may belong to it, and any
/// prompt at all to one without a time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct T3Message {
    pub message_id: String,
    pub created_by: String,
    pub creation_source: String,
    /// The message reports a finished task or another notification.
    pub is_notification: bool,
    pub text: Option<String>,
    pub created_at: Option<i64>,
}

impl T3Message {
    /// Construct a placeholder for a T3 row whose payload cannot be parsed.
    pub fn unreadable(message_id: String, created_at: Option<i64>) -> Self {
        Self {
            message_id,
            created_by: String::new(),
            creation_source: String::new(),
            is_notification: false,
            text: None,
            created_at,
        }
    }
}
