//! Claude Code transcripts (`docs/VENDOR_FORMATS.md` §1).

#[cfg(test)]
mod tests;

use std::io;
use std::path::Path;

use serde::Deserialize;
use serde_json::{Map, Value};
use siltbed_core::model::{AuthorKind, OriginKind, TranscriptRole, is_valid_native_session_id};
use siltbed_core::time::parse_rfc3339_ms;

use crate::json::{Field, Record, TextOrList, parse};
use crate::reader::{
    Author, BadLine, ItemRef, JsonlReader, Line, LineParser, Sink, TextItem, Versions,
};
use crate::scan::{entries, is_regular_file, subdir};
use crate::text::tag_blocks;
use crate::{
    AdapterError, DiscoveredSource, Discovery, SessionMeta, SourceState, ToolAction,
    TranscriptAdapter, TranscriptReader, VendorHomes,
};

const PROVIDER_ID: &str = "claude_code";
const PARSER_VERSION: i64 = 1;
const AUTHOR_RULE_VERSION: i64 = 1;
const AGENT: Author = Author::new(AuthorKind::Agent, OriginKind::Direct, "role_assistant");

/// Lines that carry nothing of the conversation.
const IGNORED_TYPES: &[&str] = &[
    "attachment",
    "api-request",
    "api-request-blob",
    "api-request-route",
    "api-request-shape",
    "last-prompt",
    "custom-title",
    "ai-title",
    "agent-name",
    "atis-latch",
    "data-flow-records",
    "data-flow-incomplete",
    "session-owner",
    "queue-operation",
    "mode",
    "permission-mode",
    "relocated",
    "tools-used",
    "pr-link",
    "cost-state",
    "call-started",
    "file-history-snapshot",
    "file-history-delta",
    "frame-link",
    "artifact-comment-monitor",
    "artifact-autoreact-ledger",
];

/// Parts of a user message that the user did not type.
const QUOTED_TAGS: &[&str] = &[
    "pasted_content",
    "system-reminder",
    "artifact-view-context",
    "artifact-content-authored-by-others",
    "ci-monitor-event",
    "command-message",
    "command-name",
    "command-args",
    "create-pr-command",
    "local-command-stdout",
    "local-command-caveat",
    "task-notification",
];

/// Reads the transcripts of Claude Code.
#[derive(Debug, Clone, Copy, Default)]
pub struct ClaudeAdapter;

impl TranscriptAdapter for ClaudeAdapter {
    fn provider_id(&self) -> &'static str {
        PROVIDER_ID
    }

    fn discover(&self, homes: &VendorHomes) -> Discovery {
        let mut found = Discovery::default();
        let projects = homes
            .claude
            .as_deref()
            .and_then(|home| subdir(home, &["projects"], &mut found.skipped))
            .map_or_else(Vec::new, |dir| entries(&dir, &mut found.skipped));
        for project in projects.iter().filter(|project| project.is_dir) {
            for entry in entries(&project.path, &mut found.skipped) {
                if !entry.is_dir {
                    add_transcript(&mut found, &entry.path);
                } else if let Some(dir) = subdir(&entry.path, &["subagents"], &mut found.skipped) {
                    for agent in entries(&dir, &mut found.skipped) {
                        if !agent.is_dir && agent.name.starts_with("agent-") {
                            add_transcript(&mut found, &agent.path);
                        }
                    }
                }
            }
        }
        found.sources.sort_by(|a, b| a.locator.cmp(&b.locator));
        found
    }

    fn open(
        &self,
        source: &DiscoveredSource,
        state: &SourceState,
    ) -> Result<Box<dyn TranscriptReader>, AdapterError> {
        if !is_regular_file(&source.path) {
            return Err(AdapterError::NotAFile);
        }
        let identity = Identity::of(&source.path).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "not a Claude Code transcript")
        })?;
        let versions = Versions {
            parser: PARSER_VERSION,
            author_rules: AUTHOR_RULE_VERSION,
        };
        let parser = ClaudeParser {
            session_id: identity.session_id.clone(),
            is_subagent: identity.parent.is_some(),
            parent: identity.parent,
            cwd: None,
            entrypoint: None,
            version: None,
        };
        Ok(Box::new(JsonlReader::open(
            source,
            identity.session_id,
            versions,
            parser,
            state,
        )?))
    }
}

fn add_transcript(found: &mut Discovery, path: &Path) {
    if path.extension().is_none_or(|ext| ext != "jsonl") {
        return;
    }
    if Identity::of(path).is_some() {
        found.add_file(PROVIDER_ID, path.to_path_buf(), false);
    } else {
        found.skipped += 1;
    }
}

/// Which session a transcript belongs to. Its path decides: the lines of a fork may still carry
/// the ID of the session they were copied from.
struct Identity {
    session_id: String,
    /// Set for the transcript of a subagent.
    parent: Option<String>,
}

impl Identity {
    /// From `<session>.jsonl` or `<session>/subagents/agent-<id>.jsonl`.
    fn of(path: &Path) -> Option<Self> {
        let stem = path.file_name()?.to_str()?.strip_suffix(".jsonl")?;
        let dir = path.parent()?;
        let mut parent = None;
        let mut session_id = stem.to_owned();
        if dir.file_name().is_some_and(|name| name == "subagents") {
            let session = dir.parent()?.file_name()?.to_str()?;
            stem.strip_prefix("agent-").filter(|id| !id.is_empty())?;
            parent = Some(session.to_owned());
            session_id = format!("{session}:{stem}");
        }
        let parent_is_valid = parent.as_deref().is_none_or(is_valid_native_session_id);
        (parent_is_valid && is_valid_native_session_id(&session_id))
            .then_some(Self { session_id, parent })
    }
}

/// The first lines, as far as they tell about the session.
#[derive(Default, Deserialize)]
#[serde(default)]
struct HeadLine {
    #[serde(rename = "type")]
    kind: Field<String>,
    cwd: Field<String>,
    entrypoint: Field<String>,
    version: Field<String>,
    sessions: Field<Vec<Ancestor>>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Ancestor {
    id: Field<String>,
    via: Field<String>,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct Entry {
    #[serde(rename = "type")]
    kind: Field<String>,
    subtype: Field<String>,
    uuid: Field<String>,
    timestamp: Field<String>,
    message: Field<Message>,
    sessions: Field<Vec<Ancestor>>,
    // What says who wrote it.
    is_compact_summary: Field<bool>,
    is_sidechain: Field<bool>,
    is_meta: Field<bool>,
    origin: Field<Origin>,
    prompt_source: Field<String>,
    turn_origin: Field<String>,
    entrypoint: Field<String>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Origin {
    kind: Field<String>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Message {
    content: Field<TextOrList<Block>>,
}

/// The fields of all kinds of blocks.
#[derive(Default, Deserialize)]
#[serde(default)]
struct Block {
    #[serde(rename = "type")]
    kind: Field<String>,
    text: Field<String>,
    id: Field<String>,
    name: Field<String>,
    input: Field<ToolInput>,
    tool_use_id: Field<String>,
    is_error: Field<bool>,
}

/// The arguments that say what a tool was used on.
#[derive(Default, Deserialize)]
#[serde(default)]
struct ToolInput {
    command: Field<String>,
    file_path: Field<String>,
    notebook_path: Field<String>,
    pattern: Field<String>,
    url: Field<String>,
    query: Field<String>,
    description: Field<String>,
}

impl Record for HeadLine {}
impl Record for Ancestor {}
impl Record for Entry {}
impl Record for Origin {}
impl Record for Message {}
impl Record for Block {}
impl Record for ToolInput {}

struct ClaudeParser {
    session_id: String,
    is_subagent: bool,
    parent: Option<String>,
    cwd: Option<String>,
    entrypoint: Option<String>,
    version: Option<String>,
}

impl LineParser for ClaudeParser {
    fn begin(&mut self, line: &[u8]) -> bool {
        if let Ok(line) = parse::<HeadLine>(line) {
            if self.parent.is_none() && line.kind.as_str() == Some("derived-from") {
                self.parent = line
                    .sessions
                    .valid()
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|ancestor| ancestor.via.as_str() == Some("fork"))
                    .filter_map(|ancestor| ancestor.id.text())
                    .find(|id| *id != self.session_id && is_valid_native_session_id(id));
            }
            for (known, found) in [
                (&mut self.cwd, line.cwd),
                (&mut self.entrypoint, line.entrypoint),
                (&mut self.version, line.version),
            ] {
                if known.is_none() {
                    *known = found.text();
                }
            }
        }
        [&self.parent, &self.cwd, &self.entrypoint, &self.version]
            .iter()
            .any(|field| field.is_none())
    }

    fn line(&self, line: &Line<'_>, sink: &mut Sink) -> Result<(), BadLine> {
        let mut entry: Entry = parse(line.bytes)?;
        match std::mem::take(&mut entry.kind).required_text()?.as_str() {
            "user" => self.user(entry, line, sink),
            "assistant" => assistant(entry, line, sink),
            "system" => {
                // The summary that follows is not what the last actions led up to.
                if entry.subtype.as_str() == Some("compact_boundary") {
                    sink.end_turn();
                }
                Ok(())
            }
            // `begin` has read it.
            "derived-from" => entry.sessions.required().map(drop),
            other => {
                if !IGNORED_TYPES.contains(&other) {
                    sink.unknown_type(other, line);
                }
                Ok(())
            }
        }
    }

    fn session(&self) -> SessionMeta {
        let fields = [
            ("entrypoint", self.entrypoint.as_deref()),
            ("version", self.version.as_deref()),
        ];
        SessionMeta {
            parent_native_session_id: self.parent.clone(),
            cwd: self.cwd.clone(),
            vendor_meta: known(fields).collect(),
            ..SessionMeta::default()
        }
    }
}

impl ClaudeParser {
    fn user(&self, entry: Entry, line: &Line<'_>, sink: &mut Sink) -> Result<(), BadLine> {
        let author = self.user_author(&entry);
        let vendor_meta = author_signs(&entry);
        let at = position(entry.uuid, &entry.timestamp, line);
        let text = match entry.message.required()?.content.required()? {
            TextOrList::Text(text) => text,
            TextOrList::List(blocks) => {
                let mut texts = Vec::new();
                let mut results = Vec::new();
                for block in blocks {
                    match block.kind.required_text()?.as_str() {
                        "text" => texts.push(block.text.required()?),
                        "tool_result" => {
                            let failed = block.is_error.optional()?.unwrap_or(false);
                            results.push((block.tool_use_id.required_text()?, !failed));
                        }
                        _ => {}
                    }
                }
                for (call_id, ok) in &results {
                    sink.action_result(call_id, *ok);
                }
                if !results.is_empty() {
                    return Ok(());
                }
                texts.join("\n")
            }
        };
        sink.text(TextItem {
            at: at?,
            role: TranscriptRole::User,
            author,
            text,
            quoted: |text| tag_blocks(text, QUOTED_TAGS),
            vendor_meta,
        });
        Ok(())
    }

    /// The first row of the table that applies.
    fn user_author(&self, entry: &Entry) -> Author {
        let unknown = |basis| Author::new(AuthorKind::Unknown, OriginKind::Unknown, basis);
        let harness = |basis| Author::new(AuthorKind::Harness, OriginKind::Unknown, basis);
        let origin = match &entry.origin {
            Field::Valid(origin) => origin.kind.as_ref(),
            Field::WrongType => Field::WrongType,
            Field::Missing | Field::Null => Field::Missing,
        };
        let flags = [entry.is_compact_summary, entry.is_sidechain, entry.is_meta];
        let texts = [
            origin,
            entry.prompt_source.as_ref(),
            entry.turn_origin.as_ref(),
            entry.entrypoint.as_ref(),
        ];
        // It may have been meant to say that this is not a human.
        if flags.contains(&Field::WrongType) || texts.contains(&Field::WrongType) {
            return unknown("unattributed");
        }
        let [is_compact_summary, is_sidechain, is_meta] =
            flags.map(|flag| flag == Field::Valid(true));
        let [origin, prompt_source, turn_origin, entrypoint] =
            texts.map(|text| text.valid().map(String::as_str));

        if is_compact_summary {
            Author::new(
                AuthorKind::Compaction,
                OriginKind::Unknown,
                "compact_summary",
            )
        } else if is_sidechain || self.is_subagent {
            Author::new(AuthorKind::Agent, OriginKind::Delegated, "sidechain")
        } else if is_meta {
            harness("is_meta")
        } else if origin == Some("task-notification") || prompt_source == Some("system") {
            harness("task_notification")
        } else if matches!(turn_origin, Some("auto_continuation" | "task_notification")) {
            harness("turn_origin")
        } else if origin == Some("human") {
            Author::new(AuthorKind::Human, OriginKind::Direct, "origin_human")
        } else if (entrypoint == Some("t3-code") || prompt_source == Some("sdk"))
            && matches!(entry.origin, Field::Missing | Field::Null)
        {
            unknown("sdk_unattributed")
        } else {
            unknown("unattributed")
        }
    }
}

/// The fields the author was judged by.
fn author_signs(entry: &Entry) -> Map<String, Value> {
    let origin = entry.origin.as_ref().valid();
    let texts = [
        ("entrypoint", entry.entrypoint.as_str()),
        ("promptSource", entry.prompt_source.as_str()),
        (
            "origin.kind",
            origin.and_then(|origin| origin.kind.as_str()),
        ),
        ("turnOrigin", entry.turn_origin.as_str()),
    ];
    let flags = [
        ("isMeta", entry.is_meta),
        ("isSidechain", entry.is_sidechain),
        ("isCompactSummary", entry.is_compact_summary),
    ];
    let flags = flags
        .into_iter()
        .filter_map(|(key, flag)| Some((key.to_owned(), flag.valid()?.into())));
    known(texts).chain(flags).collect()
}

fn known<const N: usize>(
    fields: [(&str, Option<&str>); N],
) -> impl Iterator<Item = (String, Value)> {
    fields
        .into_iter()
        .filter_map(|(key, value)| Some((key.to_owned(), value?.into())))
}

fn position(
    uuid: Field<String>,
    timestamp: &Field<String>,
    line: &Line<'_>,
) -> Result<ItemRef, BadLine> {
    let uuid = uuid.required_text()?;
    Ok(ItemRef {
        key: uuid.clone(),
        native_event_id: Some(uuid),
        ordinal: i64::try_from(line.offset).map_err(|_| BadLine::UNEXPECTED_SHAPE)?,
        occurred_at: timestamp.as_str().and_then(parse_rfc3339_ms),
    })
}

enum Said {
    Text(String),
    Action(Option<String>, ToolAction),
}

fn assistant(entry: Entry, line: &Line<'_>, sink: &mut Sink) -> Result<(), BadLine> {
    let TextOrList::List(blocks) = entry.message.required()?.content.required()? else {
        return Err(BadLine::UNEXPECTED_SHAPE);
    };
    let first = position(entry.uuid, &entry.timestamp, line)?;
    let mut said = Vec::new();
    for (n, block) in blocks.into_iter().enumerate() {
        let what = match block.kind.required_text()?.as_str() {
            "text" => Said::Text(block.text.required()?),
            "tool_use" => {
                let name = block.name.required_text()?;
                let input = block.input.optional()?.unwrap_or_default();
                Said::Action(block.id.optional()?, tool_action(name, input))
            }
            _ => continue,
        };
        let mut at = first.clone();
        if n > 0 {
            at.key = format!("{}:{n}", first.key);
        }
        said.push((at, what));
    }
    for (at, what) in said {
        match what {
            Said::Text(text) => sink.text(TextItem {
                at,
                role: TranscriptRole::Assistant,
                author: AGENT,
                text,
                quoted: |_| Vec::new(),
                vendor_meta: Map::new(),
            }),
            Said::Action(call_id, action) => sink.action(at, AGENT, call_id, action),
        }
    }
    Ok(())
}

fn tool_action(name: String, input: ToolInput) -> ToolAction {
    let (kind, target) = match name.as_str() {
        "Bash" => ("command", input.command.text()),
        "Edit" | "Write" | "MultiEdit" | "NotebookEdit" => {
            let target = input.file_path.text().or(input.notebook_path.text());
            ("file_change", target)
        }
        "Read" => ("file_read", input.file_path.text()),
        "Grep" | "Glob" => ("search", input.pattern.text()),
        "WebFetch" | "WebSearch" => ("web", input.url.text().or(input.query.text())),
        "Task" | "Agent" => ("delegate", input.description.text()),
        _ => {
            let mcp = name
                .strip_prefix("mcp__")
                .and_then(|name| name.split_once("__"));
            if let Some((server, tool)) = mcp
                && !server.is_empty()
                && !tool.is_empty()
            {
                return ToolAction {
                    kind: "mcp".into(),
                    tool: format!("{server}.{tool}"),
                    target: String::new(),
                    ok: None,
                };
            }
            ("tool", None)
        }
    };
    ToolAction {
        kind: kind.into(),
        tool: name,
        target: target.unwrap_or_default(),
        ok: None,
    }
}
