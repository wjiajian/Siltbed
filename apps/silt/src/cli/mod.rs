//! Human CLI subcommand definitions and dispatch (`apps/silt/src/cli`, §3.15).

pub mod access;
pub mod approval;
pub mod config_store;
pub mod embedding;
pub mod embedding_json;
pub mod format;
pub mod ingest;
pub mod page;
pub mod preview;
pub mod purge;
pub mod read;
pub mod reflect;
pub mod reflect_json;
pub mod review;
pub mod source;
pub mod status;
pub mod terminal;
pub mod undo;

use std::process::ExitCode;

use clap::Subcommand;
use siltbed_core::paths::SiltbedPaths;

use self::access::AccessArgs;
use self::approval::{ApproveArgs, ArchiveArgs, DismissArgs, MemoryActionArgs};
use self::embedding::EmbeddingArgs;
use self::ingest::IngestArgs;
use self::page::PageArgs;
use self::preview::PreviewArgs;
use self::purge::PurgeArgs;
use self::read::{OpenArgs, RecallArgs};
use self::reflect::ReflectArgs;
use self::review::ReviewArgs;
use self::source::SourceArgs;
use self::status::BackupArgs;
use self::undo::UndoSessionArgs;

/// Human-facing subcommands flattened into the top-level `silt` CLI.
#[derive(Debug, Subcommand)]
pub enum HumanCommand {
    /// Show or update the global agent access policy (`full`, `write-only`, `human-only`).
    Access(AccessArgs),
    /// Manage conversation transcript sources (enable/disable and directory overrides).
    Source(SourceArgs),
    /// Manage optional local embedding models and background vector computation.
    Embedding(EmbeddingArgs),
    /// Manage background reflection engines, consent, status, and manual runs.
    Reflect(ReflectArgs),
    /// Show memoryd, index, truth store, and project status.
    Status,
    /// List pending memory reviews, or process them interactively (`--interactive`).
    Review(ReviewArgs),
    /// Search refined memories and conversation transcripts.
    Recall(RecallArgs),
    /// Inspect a full memory or conversation event window.
    Open(OpenArgs),
    /// Render a topic-grouped Markdown overview page of active memories for a project.
    Page(PageArgs),
    /// Print the exact `<siltbed_memory>` block injected for a client at session start.
    Preview(PreviewArgs),
    /// Trigger an immediate transcript collection and verification round.
    Scan,
    /// Create a verified SQLite backup (with optional rotation).
    Backup(BackupArgs),
    /// Request graceful shutdown of the running memoryd daemon.
    Stop,
    /// Interactively approve a memory version (requires an interactive terminal).
    Approve(ApproveArgs),
    /// Interactively dismiss a proposed memory version or session (requires an interactive terminal).
    Dismiss(DismissArgs),
    /// Interactively undo agent-written memories from a session (requires an interactive terminal).
    #[command(name = "undo-session")]
    UndoSession(UndoSessionArgs),
    /// Interactively revoke a memory's effective version (requires an interactive terminal).
    Revoke(MemoryActionArgs),
    /// Interactively archive a memory (requires an interactive terminal).
    Archive(ArchiveArgs),
    /// Interactively restore an archived or superseded memory (requires an interactive terminal).
    Restore(MemoryActionArgs),
    /// Interactively pin a memory's effective version (requires an interactive terminal).
    Pin(MemoryActionArgs),
    /// Interactively unpin a pinned memory (requires an interactive terminal).
    Unpin(MemoryActionArgs),
    /// Interactively dismiss an open archive proposal (requires an interactive terminal).
    #[command(name = "dismiss-archive")]
    DismissArchive(MemoryActionArgs),
    /// Interactively hard-delete a memory, event, session, or project (requires an interactive terminal).
    Purge(PurgeArgs),
    /// Count local vendor transcripts without writing (`--dry-run` required).
    Ingest(IngestArgs),
}

/// Dispatch a human CLI subcommand.
pub async fn run(command: HumanCommand, paths: SiltbedPaths) -> ExitCode {
    match command {
        HumanCommand::Access(args) => access::run_access(&paths, args).await,
        HumanCommand::Source(args) => source::run_source(&paths, args).await,
        HumanCommand::Embedding(args) => embedding::run_embedding(&paths, args).await,
        HumanCommand::Reflect(args) => reflect::run_reflect(&paths, args).await,
        HumanCommand::Status => status::run_status(&paths).await,
        HumanCommand::Review(args) => review::run_review(&paths, args).await,
        HumanCommand::Recall(args) => read::run_recall(&paths, args).await,
        HumanCommand::Open(args) => read::run_open(&paths, args).await,
        HumanCommand::Page(args) => page::run_page(&paths, args).await,
        HumanCommand::Preview(args) => preview::run_preview(&paths, args).await,
        HumanCommand::Scan => status::run_scan(&paths).await,
        HumanCommand::Backup(args) => status::run_backup(&paths, args).await,
        HumanCommand::Stop => status::run_stop(&paths).await,
        HumanCommand::Approve(args) => approval::run_approve(&paths, args).await,
        HumanCommand::Dismiss(args) => approval::run_dismiss(&paths, args).await,
        HumanCommand::UndoSession(args) => undo::run_undo_session(&paths, args).await,
        HumanCommand::Revoke(args) => approval::run_revoke(&paths, args).await,
        HumanCommand::Archive(args) => approval::run_archive(&paths, args).await,
        HumanCommand::Restore(args) => approval::run_restore(&paths, args).await,
        HumanCommand::Pin(args) => approval::run_pin(&paths, args).await,
        HumanCommand::Unpin(args) => approval::run_unpin(&paths, args).await,
        HumanCommand::DismissArchive(args) => approval::run_dismiss_archive(&paths, args).await,
        HumanCommand::Purge(args) => purge::run_purge(&paths, args).await,
        HumanCommand::Ingest(args) => ingest::run_ingest(&paths, args),
    }
}
