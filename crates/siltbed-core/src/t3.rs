//! Plain records read from the T3 Code database (§3.12). Matching them to transcripts is the
//! adapters' job; reading them is the store's.

/// A native session hosted by T3 Code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct T3Session {
    /// Siltbed's provider identifier, not T3's driver name.
    pub provider: String,
    pub native_session_id: String,
    /// Every T3 thread that ran in this session, sorted.
    pub thread_ids: Vec<String>,
    pub title: Option<String>,
    pub workspace_root: Option<String>,
    /// Set if the session's thread is a subagent of a thread with the same provider.
    pub parent_native_session_id: Option<String>,
}

/// A prompt recorded by T3 Code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct T3Message {
    pub message_id: String,
    pub created_by: String,
    pub creation_source: String,
    /// The message reports a finished task or another notification.
    pub is_notification: bool,
    pub text: String,
    pub created_at: i64,
}
