//! Antigravity transcripts (`docs/VENDOR_FORMATS.md` §3).

#[cfg(test)]
mod tests;

use std::io;
use std::ops::Range;
use std::path::Path;

use serde::Deserialize;
use serde::de::MapAccess;
use serde_json::{Map, Value};
use siltbed_core::ingest::ToolAction;
use siltbed_core::model::{
    AuthorKind, OriginKind, QuotedSpan, TranscriptRole, is_valid_native_session_id,
};
use siltbed_core::time::parse_rfc3339_ms;

use crate::json::{Field, FromJson, Record, ShortString, TextOrList, parse, read_bounded_map};
use crate::reader::{
    Author, BadLine, ItemRef, JsonlReader, Line, LineParser, Sink, TextItem, Versions,
};
use crate::scan::{entries, is_regular_file, open_regular_file, subdir};
use crate::text::{join_blocks, tag_blocks};
use crate::{
    AdapterError, AdapterVersions, DiscoveredSource, Discovery, SessionMeta, SourceState,
    TranscriptAdapter, TranscriptReader,
};

const PROVIDER_ID: &str = "antigravity";
/// Doubled in the version of an event, so that one from a shortened transcript counts as older
/// than the same one from a full transcript.
const PARSER_VERSION: i64 = 1;
const AUTHOR_RULE_VERSION: i64 = 1;
const AGENT: Author = Author::new(AuthorKind::Agent, OriginKind::Direct, "role_assistant");

const FULL_TRANSCRIPT: &str = "transcript_full.jsonl";
/// The same lines with long fields cut.
const SHORT_TRANSCRIPT: &str = "transcript.jsonl";

const REQUEST_OPEN: &str = "<USER_REQUEST>";
const REQUEST_CLOSE: &str = "</USER_REQUEST>";
/// What Antigravity adds to what the user typed: a wrapper around it, and context.
const ADDED_TAGS: &[&str] = &[
    "USER_REQUEST",
    "ADDITIONAL_METADATA",
    "USER_SETTINGS_CHANGE",
    "SKILL",
    "service",
];

/// Arguments that say what a tool was used on, the most telling first.
const TARGET_KEYS: &[&str] = &[
    "CommandLine",
    "command",
    "AbsolutePath",
    "TargetFile",
    "FilePath",
    "file_path",
    "path",
    "SearchPath",
    "DirectoryPath",
    "Query",
    "query",
    "Url",
    "url",
];

/// Reads the transcripts of Antigravity.
#[derive(Debug, Clone, Copy, Default)]
pub struct AntigravityAdapter;

impl TranscriptAdapter for AntigravityAdapter {
    fn provider_id(&self) -> &'static str {
        PROVIDER_ID
    }

    fn discover(&self, root: &Path) -> Discovery {
        let mut found = Discovery::default();
        add_sessions(&mut found, root, root, &["antigravity", "brain"], false);
        add_sessions(&mut found, root, root, &["antigravity-cli", "brain"], false);
        found.sources.sort_by(|a, b| a.locator.cmp(&b.locator));
        found
    }

    fn discover_t3_hosted(&self, t3_root: &Path) -> Discovery {
        let mut found = Discovery::default();
        let names = ["userdata", "providers", "antigravity"];
        let instances = subdir(t3_root, &names, &mut found.skipped)
            .map_or_else(Vec::new, |dir| entries(&dir, &mut found.skipped));
        for instance in instances.iter().filter(|instance| instance.is_dir) {
            add_sessions(
                &mut found,
                t3_root,
                &instance.path,
                &["antigravity-acp", "brain"],
                true,
            );
        }
        found.sources.sort_by(|a, b| a.locator.cmp(&b.locator));
        found
    }

    fn versions(&self, source: &DiscoveredSource) -> AdapterVersions {
        let is_short = identify(&source.path).is_some_and(|(_, short)| short);
        AdapterVersions {
            parser: 2 * PARSER_VERSION - i64::from(is_short),
            author_rule: AUTHOR_RULE_VERSION,
        }
    }

    fn open(
        &self,
        source: &DiscoveredSource,
        state: &SourceState,
    ) -> Result<Box<dyn TranscriptReader>, AdapterError> {
        let file = open_regular_file(&source.root, &source.path)?;
        let (session_id, is_short) = identify(&source.path).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "not an Antigravity transcript")
        })?;
        let versions = Versions {
            parser: 2 * PARSER_VERSION - i64::from(is_short),
            author_rules: AUTHOR_RULE_VERSION,
        };
        let parser = AntigravityParser {
            session_id: session_id.to_owned(),
            t3_managed: source.t3_managed,
            is_short,
        };
        Ok(Box::new(JsonlReader::open(
            file,
            source,
            session_id.to_owned(),
            versions,
            parser,
            state,
        )?))
    }
}

/// Add the transcript of every session in the directory that `names` leads to.
fn add_sessions(found: &mut Discovery, root: &Path, base: &Path, names: &[&str], t3_managed: bool) {
    let sessions = subdir(base, names, &mut found.skipped)
        .map_or_else(Vec::new, |dir| entries(&dir, &mut found.skipped));
    for session in sessions.iter().filter(|session| session.is_dir) {
        let names = [".system_generated", "logs"];
        let Some(logs) = subdir(&session.path, &names, &mut found.skipped) else {
            continue;
        };
        let Some(path) = [FULL_TRANSCRIPT, SHORT_TRANSCRIPT]
            .map(|name| logs.join(name))
            .into_iter()
            .find(|path| is_regular_file(path))
        else {
            continue;
        };
        if is_valid_native_session_id(&session.name) {
            found.add_file(PROVIDER_ID, root, path, session.name.clone(), t3_managed);
        } else {
            found.skipped += 1;
        }
    }
}

/// The session ID and whether the transcript is the shortened one, from
/// `<id>/.system_generated/logs/<file>`.
fn identify(path: &Path) -> Option<(&str, bool)> {
    let is_short = match path.file_name()?.to_str()? {
        FULL_TRANSCRIPT => false,
        SHORT_TRANSCRIPT => true,
        _ => return None,
    };
    let session = path.parent()?.parent()?.parent()?;
    let id = session.file_name()?.to_str()?;
    (path.parent()? == session.join(".system_generated/logs") && is_valid_native_session_id(id))
        .then_some((id, is_short))
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Head {
    #[serde(rename = "type")]
    kind: Field<String>,
    status: Field<ShortString>,
}

/// The fields of the lines that events are made from.
#[derive(Default, Deserialize)]
#[serde(default)]
struct Step {
    #[serde(rename = "step_index")]
    index: Field<i64>,
    source: Field<ShortString>,
    created_at: Field<String>,
    content: Field<TextOrList<Block>>,
    tool_calls: Field<Vec<ToolCall>>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Block {
    #[serde(rename = "type")]
    kind: Field<String>,
    text: Field<String>,
    thought: Field<bool>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct ToolCall {
    name: Field<String>,
    args: Field<Target>,
}

impl Record for Head {}
impl Record for Step {}
impl Record for Block {}
impl Record for ToolCall {}

/// What a tool was used on, picked from its arguments.
#[derive(Default)]
struct Target(String);

/// Object-only wrapper used when decoding JSON inside a string so nested strings never recurse.
struct TargetObject(Target);

impl FromJson for TargetObject {
    fn from_map<'de, A: MapAccess<'de>>(args: A) -> Result<Option<Self>, A::Error> {
        Target::from_map(args).map(|target| target.map(Self))
    }
}

impl FromJson for Target {
    /// The arguments may be JSON inside a string, which a shortened transcript may have cut.
    fn from_str(args: &str) -> Option<Self> {
        match serde_json::from_str::<Field<TargetObject>>(args) {
            Ok(Field::Valid(TargetObject(target))) => Some(target),
            // Reject JSON object strings that violate the collection cap or repeat keys.
            Err(err) if err.is_data() => None,
            Ok(_) | Err(_) => Some(Self::default()),
        }
    }

    fn from_map<'de, A: MapAccess<'de>>(args: A) -> Result<Option<Self>, A::Error> {
        let mut best = (TARGET_KEYS.len(), String::new());
        read_bounded_map::<_, Field<String>, _>(args, |key, value| {
            let rank = TARGET_KEYS.iter().position(|known| *known == key);
            if let Some(rank) = rank.filter(|rank| *rank < best.0)
                && let Some(value) = value.valid().filter(|value| !value.trim().is_empty())
            {
                best = (rank, value);
            }
        })?;
        Ok(Some(Self(best.1)))
    }
}

struct AntigravityParser {
    session_id: String,
    t3_managed: bool,
    is_short: bool,
}

impl LineParser for AntigravityParser {
    fn begin(&mut self, _: &Line<'_>) -> bool {
        false
    }

    fn is_provisional(&self, line: &Line<'_>) -> bool {
        parse::<Head>(line.bytes).is_ok_and(|head| head.status.as_str() == Some("RUNNING"))
    }

    fn line(&self, line: &Line<'_>, sink: &mut Sink) -> Result<(), BadLine> {
        // Most lines hold nothing but the output of a tool, which this does not store.
        let head: Head = parse(line.bytes)?;
        match head.kind.required_text()?.as_str() {
            "USER_INPUT" => self.user(parse(line.bytes)?, sink),
            "PLANNER_RESPONSE" => self.assistant(parse(line.bytes)?, sink),
            "GENERIC" => {
                if head.status.optional()?.as_ref().map(ShortString::as_str) == Some("ERROR") {
                    sink.last_action_result(false);
                }
                Ok(())
            }
            "SYSTEM_MESSAGE" | "CHECKPOINT" | "ERROR_MESSAGE" => Ok(()),
            other => {
                sink.unknown_type(other);
                Ok(())
            }
        }
    }

    fn session(&self) -> SessionMeta {
        SessionMeta {
            vendor_meta: self.source_meta(),
            ..SessionMeta::default()
        }
    }

    fn source_meta(&self) -> Map<String, Value> {
        self.is_short
            .then(|| ("truncated".to_owned(), true.into()))
            .into_iter()
            .collect()
    }
}

impl AntigravityParser {
    fn user(&self, step: Step, sink: &mut Sink) -> Result<(), BadLine> {
        let at = self.position(&step)?;
        let author = match (step.source.as_str(), self.t3_managed) {
            // Also said of the prompts of an agent that T3 Code hosts.
            (Some("USER_EXPLICIT"), true) => {
                Author::new(AuthorKind::Unknown, OriginKind::Unknown, "t3_unattributed")
            }
            (Some("USER_EXPLICIT"), false) => {
                Author::new(AuthorKind::Human, OriginKind::Direct, "agy_user_explicit")
            }
            _ => Author::new(AuthorKind::Unknown, OriginKind::Unknown, "unattributed"),
        };
        let joined = join_text(step.content, "USER_INPUT", false, sink)?;
        sink.text(TextItem {
            at,
            role: TranscriptRole::User,
            author,
            text: take_user_request(joined),
            quoted: not_typed,
            vendor_meta: Map::new(),
        });
        Ok(())
    }

    fn assistant(&self, step: Step, sink: &mut Sink) -> Result<(), BadLine> {
        let at = self.position(&step)?;
        let mut actions = Vec::new();
        for (n, call) in step
            .tool_calls
            .optional()?
            .into_iter()
            .flatten()
            .enumerate()
        {
            let call_at = at.derived(n)?;
            let action = ToolAction {
                kind: "tool".into(),
                tool: call.name.required_text()?,
                target: call.args.optional()?.unwrap_or_default().0,
                ok: None,
            };
            actions.push((call_at, action));
        }
        let text = join_text(step.content, "PLANNER_RESPONSE", true, sink)?;
        sink.text(TextItem {
            at,
            role: TranscriptRole::Assistant,
            author: AGENT,
            text,
            quoted: |_| Vec::new(),
            vendor_meta: Map::new(),
        });
        for (at, action) in actions {
            sink.action(at, AGENT, None, action);
        }
        Ok(())
    }

    fn position(&self, step: &Step) -> Result<ItemRef, BadLine> {
        let ordinal = step.index.required()?;
        if ordinal < 0 {
            return Err(BadLine::UNEXPECTED_SHAPE);
        }
        let native_id = ordinal.to_string();
        let occurred_at = step.created_at.as_str().and_then(parse_rfc3339_ms);
        ItemRef::new(
            Some(&self.session_id),
            &native_id,
            false,
            ordinal,
            occurred_at,
        )
    }
}

fn join_text(
    content: Field<TextOrList<Block>>,
    line_type: &str,
    allow_thinking: bool,
    sink: &mut Sink,
) -> Result<String, BadLine> {
    let blocks = match content.optional()? {
        None => return Ok(String::new()),
        Some(TextOrList::Text(text)) => return Ok(text),
        Some(TextOrList::List(blocks)) => blocks,
    };
    let mut texts = Vec::new();
    for block in blocks {
        let thought = block.thought.optional()?.unwrap_or(false);
        match block.kind.optional()?.as_deref() {
            None | Some("text") => {
                if !thought {
                    texts.push(block.text.required()?);
                }
            }
            Some("thinking") if allow_thinking => {}
            Some("") => return Err(BadLine::UNEXPECTED_SHAPE),
            Some(other) => sink.unknown_block(line_type, other),
        }
    }
    Ok(join_blocks(texts, ADDED_TAGS))
}

fn user_request_range(content: &str) -> Range<usize> {
    let trimmed_start = content.len() - content.trim_start().len();
    let Some(after_open) = content[trimmed_start..].strip_prefix(REQUEST_OPEN) else {
        return 0..content.len();
    };
    let open_end = trimmed_start + REQUEST_OPEN.len();
    let body = after_open
        .rsplit_once(REQUEST_CLOSE)
        .map_or(after_open, |(request, _)| request);
    let body_end = open_end + body.len();
    let slice = &content[open_end..body_end];
    let trimmed = slice.trim_matches(['\r', '\n']);
    let lead = slice.len() - slice.trim_start_matches(['\r', '\n']).len();
    let start = open_end + lead;
    start..(start + trimmed.len())
}

/// What the user typed: the content without the wrapper that Antigravity puts around it. The user
/// may have typed the closing tag as well, so the last one counts; see [`not_typed`]. Trims in
/// place to avoid allocating a second copy of multi-MiB content.
fn take_user_request(mut content: String) -> String {
    let range = user_request_range(&content);
    if range.start == 0 && range.end == content.len() {
        return content;
    }
    content.truncate(range.end);
    content.drain(..range.start);
    if content.capacity() > content.len().saturating_mul(2).max(4096) {
        content.shrink_to_fit();
    }
    content
}

/// The parts of a user message that may not be from the user. If a tag of the wrapper is left in
/// it, nothing tells the user's words from what was added to them.
fn not_typed(text: &str) -> Vec<QuotedSpan> {
    if text.contains(REQUEST_OPEN) || text.contains(REQUEST_CLOSE) {
        return vec![QuotedSpan::new(0, text.chars().count())];
    }
    tag_blocks(text, ADDED_TAGS)
}
