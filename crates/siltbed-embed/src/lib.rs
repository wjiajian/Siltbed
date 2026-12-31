//! Optional local and HTTP embedding models, verified model file downloads, private secrets,
//! and config helpers for Siltbed.

pub mod catalog;
pub mod config;
pub mod files;
pub mod http;
mod local;
pub mod secrets;

use std::time::Instant;

pub use http::{
    HttpClientError, HttpEmbedError, HttpEmbedder, HttpJsonEndpoint, post_json,
    post_json_cancellable,
};
pub use local::LocalEmbedder;
pub use siltbed_core::embedding::{EmbedKind, EmbedSpec, Pooling, VerifiedEgressTexts};
use thiserror::Error;

/// Embedding provider interface implemented by local runtimes (and future HTTP providers).
pub trait Embedder: Send + Sync {
    /// Comparability specification for vectors produced by this embedder.
    fn spec(&self) -> &EmbedSpec;

    /// Split `text` into contiguous slices that each fit within the model's token limit without
    /// losing characters. Whitespace-only input returns an empty vector.
    fn split<'a>(&self, text: &'a str) -> Result<Vec<&'a str>, EmbedError>;

    /// Compute unit-normalized embedding vectors for `texts`, stopping early if `deadline` is
    /// reached between micro-batches.
    fn embed(
        &self,
        kind: EmbedKind,
        texts: &[&str],
        deadline: Instant,
    ) -> Result<Vec<Vec<f32>>, EmbedError>;

    /// Release loaded model weights and device buffers; subsequent calls reload lazily.
    fn unload(&self) {}
}

/// Errors returned by [`Embedder`] implementations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum EmbedError {
    #[error("embedding model files are missing")]
    ModelMissing,
    #[error("embedding model is invalid: {reason}")]
    ModelInvalid { reason: &'static str },
    #[error("embedding deadline exceeded")]
    DeadlineExceeded,
    #[error("embedding input exceeds model token limit")]
    InputTooLong,
    #[error("embedding runtime error: {reason}")]
    Runtime { reason: &'static str },
}

impl EmbedError {
    /// Stable machine-readable error code.
    pub const fn code(&self) -> &'static str {
        match self {
            Self::ModelMissing => "model_missing",
            Self::ModelInvalid { .. } => "model_invalid",
            Self::DeadlineExceeded => "deadline_exceeded",
            Self::InputTooLong => "input_too_long",
            Self::Runtime { .. } => "runtime_error",
        }
    }
}
