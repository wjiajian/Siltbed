//! Read commands for searching (`silt recall`) and inspecting (`silt open`) stored data (§3.15).

use std::process::ExitCode;

use clap::{Args, Subcommand, ValueEnum};
use siltbed_api::scene;
use siltbed_core::api::agent::CallerIdentity;
use siltbed_core::api::human::{HumanOpenRequest, HumanRecallRequest};
use siltbed_core::api::limits::DEFAULT_RECALL_LIMIT;
use siltbed_core::api::read::{EventWindow, MemoryDetail, OpenEventsOutcome};
use siltbed_core::api::rpc::{OpenOutcome, OpenTarget};
use siltbed_core::api::search::{
    EventHit, MemoryHit, RecallHit, RecallHitItem, RecallOutcome, RecallRequest,
};
use siltbed_core::ids::{EventId, MemoryId, ProjectId, SessionId, VersionId};
use siltbed_core::model::MatchQuality;
use siltbed_core::paths::SiltbedPaths;
use siltbed_core::recall::{
    RecallInvalidReason, RecallLayer, RecallProjectFilter, RecallTrustTier,
};

use crate::cli::format::{
    enforce_read_terminal_policy, format_opt_ts, format_ts, human_client, parse_time_arg,
    print_evidence_briefs, report_api_error,
};
use crate::cli::terminal;

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum LayerArg {
    All,
    Refined,
    Transcripts,
}

impl From<LayerArg> for RecallLayer {
    fn from(value: LayerArg) -> Self {
        match value {
            LayerArg::All => Self::All,
            LayerArg::Refined => Self::Refined,
            LayerArg::Transcripts => Self::Transcripts,
        }
    }
}

#[derive(Debug, Args)]
pub struct RecallArgs {
    /// Zero to eight search queries (omit to list recent entries chronologically).
    pub queries: Vec<String>,

    /// Layer to search: `all`, `refined`, or `transcripts`.
    #[arg(long, value_enum, default_value_t = LayerArg::All)]
    pub layer: LayerArg,

    /// Project scope: `all`, `global`, or an explicit project ID.
    #[arg(long, default_value = "all")]
    pub project: String,

    /// Include entries at or after this timestamp (RFC 3339, YYYY-MM-DD, or epoch ms).
    #[arg(long)]
    pub after: Option<String>,

    /// Include entries strictly before this timestamp (RFC 3339, YYYY-MM-DD, or epoch ms).
    #[arg(long)]
    pub before: Option<String>,

    /// Point-in-time validity filter (RFC 3339, YYYY-MM-DD, or epoch ms).
    #[arg(long)]
    pub as_of: Option<String>,

    /// Maximum hits to return (1..=50).
    #[arg(long, default_value_t = DEFAULT_RECALL_LIMIT)]
    pub limit: usize,

    /// Opaque pagination cursor from a previous `silt recall` call.
    #[arg(long)]
    pub cursor: Option<String>,

    /// Include archived and dismissed memories (requires an interactive terminal).
    #[arg(long)]
    pub all: bool,
}

#[derive(Debug, Args)]
pub struct OpenArgs {
    #[command(subcommand)]
    pub target: OpenTargetCmd,
}

#[derive(Debug, Subcommand)]
pub enum OpenTargetCmd {
    /// Open an L2 refined memory by ID.
    Memory {
        /// Full memory ID.
        memory_id: String,
        /// Optional specific version ID (defaults to effective, or head if none).
        #[arg(long)]
        version: Option<String>,
        /// Allow opening archived or dismissed memories (requires an interactive terminal).
        #[arg(long)]
        all: bool,
    },
    /// Open an L1 transcript event and its surrounding session messages.
    Event {
        /// Full event ID.
        event_id: String,
        /// Optional session ID when an event appears in multiple sessions.
        #[arg(long)]
        session: Option<String>,
        /// Number of preceding events to include (max 20).
        #[arg(long, default_value_t = 0)]
        before: usize,
        /// Number of following events to include (max 20).
        #[arg(long, default_value_t = 0)]
        after: usize,
        /// Character offset into the opened event's text (for continuing truncated output).
        #[arg(long = "from", default_value_t = 0)]
        text_from: usize,
        /// Allow human-only state visibility (requires an interactive terminal).
        #[arg(long)]
        all: bool,
    },
}

pub async fn run_recall(paths: &SiltbedPaths, args: RecallArgs) -> ExitCode {
    if args.all && terminal::require_interactive().is_err() {
        return ExitCode::FAILURE;
    }

    let after = match args
        .after
        .as_deref()
        .map(|s| parse_time_arg(s, "--after"))
        .transpose()
    {
        Ok(v) => v,
        Err(msg) => {
            terminal::eprintln(&format!("error: {msg}"));
            return ExitCode::FAILURE;
        }
    };
    let before = match args
        .before
        .as_deref()
        .map(|s| parse_time_arg(s, "--before"))
        .transpose()
    {
        Ok(v) => v,
        Err(msg) => {
            terminal::eprintln(&format!("error: {msg}"));
            return ExitCode::FAILURE;
        }
    };
    let as_of = match args
        .as_of
        .as_deref()
        .map(|s| parse_time_arg(s, "--as-of"))
        .transpose()
    {
        Ok(v) => v,
        Err(msg) => {
            terminal::eprintln(&format!("error: {msg}"));
            return ExitCode::FAILURE;
        }
    };

    let projects = match args.project.as_str() {
        "all" => RecallProjectFilter::All,
        "global" => RecallProjectFilter::GlobalOnly,
        pid => RecallProjectFilter::Only(ProjectId::from_raw(pid)),
    };

    let cwd = std::env::current_dir().ok();
    let ctx = scene::collect(cwd.as_deref(), "silt", &|_| None);
    let caller = CallerIdentity {
        cwd: ctx.cwd,
        git_remote: ctx.git_remote,
        git_common_dir: ctx.git_common_dir,
    };

    let req = HumanRecallRequest::from_recall(
        RecallRequest {
            queries: args.queries,
            layer: args.layer.into(),
            projects,
            after,
            before,
            as_of,
            include_human_only_states: args.all,
            exclude_session: None,
            limit: args.limit,
            cursor: args.cursor,
        },
        Some(caller),
    );

    let client = human_client(paths);
    if enforce_read_terminal_policy(&client).await.is_err() {
        return ExitCode::FAILURE;
    }
    let outcome = match client.recall_with_caller(&req).await {
        Ok(o) => o,
        Err(err) => return report_api_error(&err),
    };

    print_recall_outcome(outcome)
}

fn print_recall_outcome(outcome: RecallOutcome) -> ExitCode {
    match outcome {
        RecallOutcome::InvalidRequest(reason) => {
            let msg = match reason {
                RecallInvalidReason::TooManyQueries => "too many queries (maximum is 8)",
                RecallInvalidReason::QueryTooLong => "query exceeds 512 characters",
                RecallInvalidReason::InvalidLimit => "limit must be between 1 and 50",
                RecallInvalidReason::InvalidCursor => "cursor is malformed",
                RecallInvalidReason::CursorQueryMismatch => {
                    "cursor does not match the current query parameters"
                }
            };
            terminal::eprintln(&format!("error: invalid_request: {msg}"));
            ExitCode::FAILURE
        }
        RecallOutcome::Ok(result) => {
            if result.semantic == Some(false) {
                terminal::eprintln(
                    "提示：本次查询仅使用了关键词检索（向量检索暂不可用，可运行 `silt embedding status` 查看原因）。",
                );
            }
            let quality = result.match_quality.map_or("", |q| match q {
                MatchQuality::Strong => " match_quality=strong",
                MatchQuality::Weak => " match_quality=weak",
                MatchQuality::None => " match_quality=none",
            });
            let lag = if result.index_lag > 0 {
                format!(" index_lag={}", result.index_lag)
            } else {
                String::new()
            };
            terminal::println(&format!("Hits: {}{quality}{lag}", result.hits.len()));

            for (idx, hit) in result.hits.iter().enumerate() {
                terminal::blank_line();
                print_recall_hit(idx + 1, hit);
            }

            if let Some(cursor) = result.next_cursor.as_deref() {
                terminal::blank_line();
                terminal::println(&format!("next_cursor: {cursor}"));
            }

            ExitCode::SUCCESS
        }
    }
}

fn print_recall_hit(index: usize, hit: &RecallHit) {
    match &hit.item {
        RecallHitItem::Memory(mem) => print_memory_hit(index, mem, hit.score, hit.coverage),
        RecallHitItem::Event(ev) => print_event_hit(index, ev, hit.score, hit.coverage),
    }
}

fn print_memory_hit(index: usize, mem: &MemoryHit, score: f64, coverage: f64) {
    let mut flags = vec![
        trust_tier_str(mem.trust_tier),
        mem.category.as_str(),
        mem.stance.as_str(),
        mem.lifecycle.as_str(),
        mem.head_state.as_str(),
    ];
    if mem.pinned {
        flags.push("pinned");
    }
    if mem.archived {
        flags.push("archived");
    }
    if mem.superseded_by.is_some() {
        flags.push("superseded");
    }

    let scope_label = match mem.project_id.as_ref() {
        Some(pid) => format!("project:{pid}"),
        None => "global".to_string(),
    };

    terminal::println(&format!(
        "[{index}] memory {} (ver {}) [{}] scope={scope_label} recorded={}",
        mem.memory_id,
        mem.version_id,
        flags.join(", "),
        format_ts(mem.recorded_at)
    ));
    if score > 0.0 || coverage > 0.0 {
        terminal::println(&format!("    score={score:.3} coverage={coverage:.3}"));
    }
    if let Some(sup) = mem.superseded_by.as_ref() {
        terminal::println(&format!("    superseded_by: {sup}"));
    }
    if let Some(sup) = mem.supersedes_memory_id.as_ref() {
        terminal::println(&format!("    supersedes: {sup}"));
    }
    terminal::println(&format!(
        "    title: {}",
        terminal::sanitize_inline(&mem.title)
    ));
    if !mem.snippet.text.is_empty() {
        terminal::println(&format!(
            "    snippet: {}",
            terminal::sanitize_inline(&mem.snippet.text)
        ));
    }
}

fn print_event_hit(index: usize, ev: &EventHit, score: f64, coverage: f64) {
    let ts = ev.occurred_at.unwrap_or(ev.recorded_at);
    terminal::println(&format!(
        "[{index}] event {} role={} author={} at={}",
        ev.event_id,
        ev.role.as_str(),
        ev.author_kind.as_str(),
        format_ts(ts)
    ));
    if score > 0.0 || coverage > 0.0 {
        terminal::println(&format!("    score={score:.3} coverage={coverage:.3}"));
    }
    for sess in &ev.sessions {
        let proj = sess
            .project_id
            .as_ref()
            .map_or_else(|| "unsorted".to_string(), ToString::to_string);
        terminal::println(&format!(
            "    session {} ({}:{}, ord={}, project={proj})",
            sess.session_id, sess.provider, sess.native_session_id, sess.ordinal
        ));
    }
    if !ev.snippet.text.is_empty() {
        terminal::println(&format!(
            "    snippet: {}",
            terminal::sanitize_inline(&ev.snippet.text)
        ));
    }
}

const fn trust_tier_str(tier: RecallTrustTier) -> &'static str {
    match tier {
        RecallTrustTier::HumanApproved => "human_approved",
        RecallTrustTier::HumanVerbatim => "human_verbatim",
        RecallTrustTier::PolicyOverride => "policy_override",
        RecallTrustTier::Proposed => "proposed",
        RecallTrustTier::Dismissed => "dismissed",
        RecallTrustTier::HumanTranscript => "human_transcript",
        RecallTrustTier::OtherTranscript => "other_transcript",
    }
}

pub async fn run_open(paths: &SiltbedPaths, args: OpenArgs) -> ExitCode {
    let (include_all, target) = match args.target {
        OpenTargetCmd::Memory {
            memory_id,
            version,
            all,
        } => (
            all,
            OpenTarget::Memory {
                memory_id: MemoryId::from_raw(memory_id),
                version_id: version.map(VersionId::from_raw),
            },
        ),
        OpenTargetCmd::Event {
            event_id,
            session,
            before,
            after,
            text_from,
            all,
        } => (
            all,
            OpenTarget::Events {
                event_id: EventId::from_raw(event_id),
                session_id: session.map(SessionId::from_raw),
                before,
                after,
                text_from,
            },
        ),
    };

    if include_all && terminal::require_interactive().is_err() {
        return ExitCode::FAILURE;
    }

    let client = human_client(paths);
    if enforce_read_terminal_policy(&client).await.is_err() {
        return ExitCode::FAILURE;
    }
    let outcome = match client
        .open(&HumanOpenRequest {
            target,
            include_human_only_states: include_all,
        })
        .await
    {
        Ok(o) => o,
        Err(err) => return report_api_error(&err),
    };

    match outcome {
        OpenOutcome::Memory(detail) => {
            print_memory_detail(&detail);
            ExitCode::SUCCESS
        }
        OpenOutcome::Events(OpenEventsOutcome::Found(window)) => {
            print_event_window(&window);
            ExitCode::SUCCESS
        }
        OpenOutcome::Events(OpenEventsOutcome::EventNotFound) => {
            terminal::eprintln("error: not_found: event not found");
            ExitCode::FAILURE
        }
        OpenOutcome::Events(OpenEventsOutcome::NotInSession) => {
            terminal::eprintln(
                "error: not_in_session: event does not belong to the requested session",
            );
            ExitCode::FAILURE
        }
        OpenOutcome::MemoryNotFound => {
            terminal::eprintln("error: not_found: memory not found");
            ExitCode::FAILURE
        }
        OpenOutcome::VersionNotFound => {
            terminal::eprintln("error: not_found: requested memory version not found");
            ExitCode::FAILURE
        }
        OpenOutcome::VersionDismissed => {
            terminal::eprintln(
                "error: version_dismissed: memory version was dismissed (pass --all in an interactive terminal to view)",
            );
            ExitCode::FAILURE
        }
    }
}

fn print_memory_detail(detail: &MemoryDetail) {
    terminal::println(&format!("Memory ID:   {}", detail.memory_id));
    terminal::println(&format!("Version ID:  {}", detail.version.meta.version_id));
    terminal::println(&format!(
        "Head:        {} ({})",
        detail.head_version_id,
        detail.head_state.as_str()
    ));
    let eff = detail
        .effective_version_id
        .as_ref()
        .map_or_else(|| "none".to_string(), ToString::to_string);
    let basis = detail
        .effective_basis
        .map_or("none", siltbed_core::model::EffectiveBasis::as_str);
    terminal::println(&format!("Effective:   {eff} ({basis})"));

    let scope = match detail.project_id.as_ref() {
        Some(pid) => format!("{} (project {pid})", detail.scope.as_str()),
        None => detail.scope.as_str().to_string(),
    };
    terminal::println(&format!(
        "Meta:        scope={scope} lifecycle={} category={} stance={} author={}",
        detail.lifecycle.as_str(),
        detail.version.meta.category.as_str(),
        detail.version.meta.stance.as_str(),
        detail.version.meta.author_kind.as_str()
    ));
    if let Some(tk) = detail.topic_key.as_deref() {
        terminal::println(&format!("Topic key:   {tk}"));
    }
    if let Some(at) = detail.pinned_at {
        terminal::println(&format!("Pinned at:   {}", format_ts(at)));
    }
    if let Some(at) = detail.archived_at {
        terminal::println(&format!("Archived at: {}", format_ts(at)));
    }
    if let Some(sup) = detail.superseded_by.as_ref() {
        terminal::println(&format!("Superseded:  by {sup}"));
    }
    if detail.unverified {
        terminal::println("Warning:     unverified (not confirmed as active user truth)");
    }
    terminal::println(&format!(
        "Recorded:    {}",
        format_ts(detail.version.meta.recorded_at)
    ));
    terminal::println(&format!(
        "Valid from:  {}",
        format_opt_ts(detail.version.meta.valid_from)
    ));
    terminal::println(&format!(
        "Valid to:    {}",
        format_opt_ts(detail.version.meta.valid_to)
    ));
    terminal::println(&format!(
        "Expires at:  {}",
        format_opt_ts(detail.version.meta.expires_at)
    ));
    terminal::println(&format!(
        "Title:       {}",
        terminal::sanitize_inline(&detail.version.title)
    ));
    terminal::println("Body:");
    terminal::print_block(&detail.version.body);
    terminal::println(&format!(
        "Reason:      {}",
        terminal::sanitize_inline(&detail.version.reason)
    ));

    if !detail.version.refs.is_empty() {
        terminal::println("Refs:");
        for r in &detail.version.refs {
            terminal::println(&format!(
                "  {}: {}",
                r.kind.as_str(),
                terminal::sanitize_inline(&r.value)
            ));
        }
    }

    print_evidence_briefs(&detail.version.evidence);

    if !detail.other_versions.is_empty() {
        terminal::println(&format!(
            "Other versions ({} of {}):",
            detail.other_versions.len(),
            detail.other_versions_total
        ));
        for ver in &detail.other_versions {
            terminal::println(&format!(
                "  {} category={} stance={} author={} recorded={} valid_from={} valid_to={} expires_at={}",
                ver.version_id,
                ver.category.as_str(),
                ver.stance.as_str(),
                ver.author_kind.as_str(),
                format_ts(ver.recorded_at),
                format_opt_ts(ver.valid_from),
                format_opt_ts(ver.valid_to),
                format_opt_ts(ver.expires_at),
            ));
        }
    }
}

fn print_event_window(win: &EventWindow) {
    let proj = win
        .project_id
        .as_ref()
        .map_or_else(|| "unsorted".to_string(), ToString::to_string);
    terminal::println(&format!(
        "Session: {} ({}:{}, project={proj})",
        win.session_id, win.provider, win.native_session_id
    ));

    for ev in &win.before {
        terminal::blank_line();
        print_window_entry(ev, false);
    }
    terminal::blank_line();
    print_window_entry(&win.event, true);
    for ev in &win.after {
        terminal::blank_line();
        print_window_entry(ev, false);
    }
}

fn print_window_entry(ev: &siltbed_core::api::read::EventText, is_target: bool) {
    let marker = if is_target { ">>> " } else { "    " };
    let ts = ev
        .occurred_at
        .map_or_else(|| "unknown".to_string(), format_ts);
    let shown_chars = ev.text.chars().count();
    let end_char = ev.text_from.saturating_add(shown_chars);
    terminal::println(&format!(
        "{marker}[ord {}] {} role={} author={} at={} chars={}..{}/{}",
        ev.ordinal,
        ev.event_id,
        ev.role.as_str(),
        ev.author_kind.as_str(),
        ts,
        ev.text_from,
        end_char,
        ev.total_chars
    ));
    terminal::print_block(&ev.text);
    if is_target && end_char < ev.total_chars {
        terminal::println(&format!(
            "(truncated; continue with `silt open event {} --from {end_char}`)",
            ev.event_id
        ));
    }
}
