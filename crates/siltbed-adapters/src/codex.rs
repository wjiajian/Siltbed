//! Codex transcripts (`docs/VENDOR_FORMATS.md` §2).

#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::ops::RangeInclusive;
use std::path::PathBuf;

use serde::Deserialize;
use serde::de::{IgnoredAny, MapAccess};
use serde_json::{Map, Value};
use siltbed_core::ingest::ToolAction;
use siltbed_core::model::{AuthorKind, OriginKind, TranscriptRole};
use siltbed_core::time::parse_rfc3339_ms;

use crate::json::{Field, FromJson, Record, TextOrList, parse};
use crate::reader::{
    Author, BadLine, ItemRef, JsonlReader, Line, LineParser, Sink, TextItem, Versions,
};
use crate::scan::{Entry, entries, subdir};
use crate::{
    AdapterError, DiscoveredSource, Discovery, SessionMeta, SourceState, TranscriptAdapter,
    TranscriptReader, VendorHomes,
};

const PROVIDER_ID: &str = "codex";
const PARSER_VERSION: i64 = 1;
const AUTHOR_RULE_VERSION: i64 = 1;
const LOCATOR_PREFIX: &str = "rollout:";
const UUID_LEN: usize = 36;
/// Directories below `archived_sessions/` that are looked into.
const MAX_ARCHIVED_DEPTH: usize = 6;
const AGENT: Author = Author::new(AuthorKind::Agent, OriginKind::Direct, "role_assistant");

/// Reads the transcripts of Codex.
#[derive(Debug, Clone, Copy, Default)]
pub struct CodexAdapter;

impl TranscriptAdapter for CodexAdapter {
    fn provider_id(&self) -> &'static str {
        PROVIDER_ID
    }

    fn discover(&self, homes: &VendorHomes) -> Discovery {
        let mut found = Rollouts::default();
        let mut skipped = 0;
        if let Some(home) = &homes.codex {
            if let Some(dir) = subdir(home, &["sessions"], &mut skipped) {
                let files = files_by_day(dir, &mut skipped);
                found.add(files, false, &mut skipped);
            }
            if let Some(dir) = subdir(home, &["archived_sessions"], &mut skipped) {
                let files = files_below(dir, &mut skipped);
                found.add(files, true, &mut skipped);
            }
        }
        let sources = found.0.into_iter().map(|(uuid, (_, _, path))| {
            let locator = format!("{LOCATOR_PREFIX}{uuid}");
            DiscoveredSource {
                provider: PROVIDER_ID,
                locator,
                path,
                t3_managed: false,
            }
        });
        Discovery {
            sources: sources.collect(),
            skipped,
        }
    }

    fn open(
        &self,
        source: &DiscoveredSource,
        state: &SourceState,
    ) -> Result<Box<dyn TranscriptReader>, AdapterError> {
        let session_id = source
            .locator
            .strip_prefix(LOCATOR_PREFIX)
            .filter(|id| is_uuid(id))
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "not a rollout locator"))?;
        let versions = Versions {
            parser: PARSER_VERSION,
            author_rules: AUTHOR_RULE_VERSION,
        };
        let parser = CodexParser {
            session_id: session_id.to_owned(),
            head: SessionHead::default(),
        };
        Ok(Box::new(JsonlReader::open(
            source,
            session_id.to_owned(),
            versions,
            parser,
            state,
        )?))
    }
}

/// The files in `<dir>/YYYY/MM/DD/`.
fn files_by_day(dir: PathBuf, skipped: &mut usize) -> Vec<Entry> {
    let mut dirs = vec![dir];
    for (digits, range) in [(4, 0..=9999), (2, 1..=12), (2, 1..=31)] {
        dirs = all_entries(&dirs, skipped)
            .into_iter()
            .filter(|entry| entry.is_dir && is_number(&entry.name, digits, &range))
            .map(|entry| entry.path)
            .collect();
    }
    let mut files = all_entries(&dirs, skipped);
    files.retain(|entry| !entry.is_dir);
    files
}

fn files_below(dir: PathBuf, skipped: &mut usize) -> Vec<Entry> {
    let mut files = Vec::new();
    let mut dirs = vec![dir];
    for _ in 0..=MAX_ARCHIVED_DEPTH {
        let (inner, found): (Vec<_>, Vec<_>) = all_entries(&dirs, skipped)
            .into_iter()
            .partition(|entry| entry.is_dir);
        files.extend(found);
        dirs = inner.into_iter().map(|entry| entry.path).collect();
    }
    files
}

fn all_entries(dirs: &[PathBuf], skipped: &mut usize) -> Vec<Entry> {
    dirs.iter().flat_map(|dir| entries(dir, skipped)).collect()
}

fn is_number(name: &str, digits: usize, range: &RangeInclusive<u16>) -> bool {
    name.len() == digits
        && name.bytes().all(|b| b.is_ascii_digit())
        && name.parse().is_ok_and(|number| range.contains(&number))
}

/// The best file of every session, by UUID, with what makes one better: a session is moved to the
/// archive and then compressed, and may be found in several places meanwhile.
#[derive(Default)]
struct Rollouts(BTreeMap<String, (bool, bool, PathBuf)>);

impl Rollouts {
    fn add(&mut self, files: Vec<Entry>, archived: bool, skipped: &mut usize) {
        for file in files {
            let Some((stem, compressed)) = rollout_stem(&file.name) else {
                continue;
            };
            let Some(uuid) = rollout_uuid(stem) else {
                *skipped += 1;
                continue;
            };
            let candidate = (archived, compressed, file.path);
            match self.0.get_mut(uuid) {
                Some(best) if *best <= candidate => {}
                Some(best) => *best = candidate,
                None => {
                    self.0.insert(uuid.to_owned(), candidate);
                }
            }
        }
    }
}

/// `<time>-<uuid>` of a rollout, and whether the file is compressed.
fn rollout_stem(file_name: &str) -> Option<(&str, bool)> {
    let name = file_name.strip_prefix("rollout-")?;
    match name.strip_suffix(".jsonl.zst") {
        Some(stem) => Some((stem, true)),
        None => Some((name.strip_suffix(".jsonl")?, false)),
    }
}

fn rollout_uuid(stem: &str) -> Option<&str> {
    let (time, uuid) = stem.split_at_checked(stem.len().checked_sub(UUID_LEN)?)?;
    (time.len() > 1 && time.ends_with('-') && is_uuid(uuid)).then_some(uuid)
}

fn is_uuid(text: &str) -> bool {
    text.len() == UUID_LEN
        && text.bytes().enumerate().all(|(at, b)| match at {
            8 | 13 | 18 | 23 => b == b'-',
            _ => b.is_ascii_hexdigit(),
        })
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Envelope {
    #[serde(rename = "type")]
    kind: Field<String>,
    ordinal: Field<i64>,
    timestamp: Field<String>,
    payload: Field<Payload>,
    metadata: Field<Metadata>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Metadata {
    client_id: Field<String>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Payload {
    #[serde(rename = "type")]
    kind: Field<String>,
    item: Field<Item>,
    client_id: Field<String>,
}

/// The fields of all kinds of items.
#[derive(Default, Deserialize)]
#[serde(default)]
struct Item {
    #[serde(rename = "type")]
    kind: Field<String>,
    id: Field<String>,
    client_id: Field<String>,
    content: Field<Vec<Block>>,
    phase: Field<String>,
    command: Field<TextOrList<String>>,
    exit_code: Field<i64>,
    changes: Field<Paths>,
    status: Field<String>,
    server: Field<String>,
    tool: Field<String>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Block {
    #[serde(rename = "type")]
    kind: Field<String>,
    text: Field<String>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct HeadLine {
    #[serde(rename = "type")]
    kind: Field<String>,
    payload: Field<SessionHead>,
}

/// What the first line says about the session.
#[derive(Default, Deserialize)]
#[serde(default)]
struct SessionHead {
    cwd: Field<String>,
    originator: Field<String>,
    thread_source: Field<String>,
    cli_version: Field<String>,
    git: Field<Git>,
    parent_thread_id: Field<String>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Git {
    repository_url: Field<String>,
}

impl Record for Envelope {}
impl Record for Metadata {}
impl Record for Payload {}
impl Record for Item {}
impl Record for Block {}
impl Record for HeadLine {}
impl Record for SessionHead {}
impl Record for Git {}

/// The keys of an object that maps changed files to their diffs.
struct Paths(BTreeSet<String>);

impl FromJson for Paths {
    fn from_map<'de, A: MapAccess<'de>>(mut map: A) -> Result<Option<Self>, A::Error> {
        let mut paths = BTreeSet::new();
        while let Some((path, IgnoredAny)) = map.next_entry()? {
            paths.insert(path);
        }
        Ok(Some(Self(paths)))
    }
}

struct CodexParser {
    session_id: String,
    head: SessionHead,
}

impl LineParser for CodexParser {
    fn begin(&mut self, line: &[u8]) -> bool {
        // Only the first line counts: a copied transcript may contain further ones.
        if let Ok(line) = parse::<HeadLine>(line)
            && line.kind.as_str() == Some("session_meta")
        {
            self.head = line.payload.valid().unwrap_or_default();
        }
        false
    }

    fn line(&self, line: &Line<'_>, sink: &mut Sink) -> Result<(), BadLine> {
        let envelope: Envelope = parse(line.bytes)?;
        match envelope.kind.required_text()?.as_str() {
            "event_msg" => {}
            "session_meta" | "response_item" | "token_usage_record" | "world_state"
            | "turn_context" | "compacted" => return Ok(()),
            other => {
                sink.unknown_type(other, line);
                return Ok(());
            }
        }
        let payload = envelope.payload.required()?;
        match payload.kind.required_text()?.as_str() {
            "item_completed" => {}
            "token_count" | "thread_settings_applied" | "task_started" => return Ok(()),
            "task_complete" | "turn_aborted" => {
                sink.end_turn();
                return Ok(());
            }
            other => {
                sink.unknown_type(&format!("event_msg/{other}"), line);
                return Ok(());
            }
        }

        let item = payload.item.required()?;
        let kind = item.kind.clone().required_text()?;
        match kind.as_str() {
            "UserMessage" | "AgentMessage" | "CommandExecution" | "FileChange" | "McpToolCall" => {}
            "Reasoning" | "ImageView" | "Extension" => return Ok(()),
            other => {
                sink.unknown_type(&format!("item_completed/{other}"), line);
                return Ok(());
            }
        }
        let native_id = item.id.clone().required_text()?;
        let at = ItemRef {
            key: format!("{}:{native_id}", self.session_id),
            native_event_id: Some(native_id),
            ordinal: envelope.ordinal.required()?,
            occurred_at: envelope.timestamp.as_str().and_then(parse_rfc3339_ms),
        };
        if kind == "UserMessage" {
            let metadata = envelope.metadata.valid().unwrap_or_default();
            self.user_message(at, item, [payload.client_id, metadata.client_id], sink)
        } else {
            agent_item(&kind, at, item, sink)
        }
    }

    fn session(&self) -> SessionMeta {
        let head = &self.head;
        let git = head.git.as_ref().valid();
        SessionMeta {
            parent_native_session_id: non_empty(&head.parent_thread_id),
            cwd: non_empty(&head.cwd),
            git_remote: git.and_then(|git| non_empty(&git.repository_url)),
            vendor_meta: known([
                ("originator", head.originator()),
                ("thread_source", head.thread_source()),
                ("cli_version", head.cli_version.as_str()),
            ]),
            ..SessionMeta::default()
        }
    }
}

impl CodexParser {
    fn user_message(
        &self,
        at: ItemRef,
        item: Item,
        other_client_ids: [Field<String>; 2],
        sink: &mut Sink,
    ) -> Result<(), BadLine> {
        // Where it is depends on the version of Codex.
        let mut client_id = item.client_id.optional()?;
        for other in other_client_ids {
            let other = other.optional()?;
            client_id = client_id.filter(|id| !id.is_empty()).or(other);
        }
        sink.text(TextItem {
            at,
            role: TranscriptRole::User,
            author: self.user_author(),
            text: join_text(item.content, "text")?,
            quoted: |_| Vec::new(),
            vendor_meta: known([
                ("originator", self.head.originator()),
                ("thread_source", self.head.thread_source()),
                ("client_id", client_id.as_deref()),
            ]),
        });
        Ok(())
    }

    fn user_author(&self) -> Author {
        let unknown = |basis| Author::new(AuthorKind::Unknown, OriginKind::Unknown, basis);
        if self.head.originator == Field::WrongType {
            return unknown("unattributed");
        }
        match (self.head.thread_source(), self.head.originator()) {
            (Some("subagent"), _) => Author::new(
                AuthorKind::Agent,
                OriginKind::Delegated,
                "thread_source_subagent",
            ),
            (Some("user"), Some("T3 Code")) => unknown("t3_unattributed"),
            (Some("user"), Some("Codex Desktop" | "codex-tui")) => {
                Author::new(AuthorKind::Human, OriginKind::Direct, "codex_interactive")
            }
            (Some("user") | None, _) => unknown("unattributed"),
            (Some(_), _) => Author::new(
                AuthorKind::Harness,
                OriginKind::Unknown,
                "thread_source_internal",
            ),
        }
    }
}

fn agent_item(kind: &str, at: ItemRef, item: Item, sink: &mut Sink) -> Result<(), BadLine> {
    let action = match kind {
        "AgentMessage" => {
            let phase = item.phase.optional()?;
            sink.text(TextItem {
                at,
                role: TranscriptRole::Assistant,
                author: AGENT,
                text: join_text(item.content, "Text")?,
                quoted: |_| Vec::new(),
                vendor_meta: known([("phase", phase.as_deref())]),
            });
            return Ok(());
        }
        "FileChange" => {
            let ok = item.status.optional()?.map(|status| status == "completed");
            let Paths(paths) = item.changes.required()?;
            for (n, path) in paths.into_iter().enumerate() {
                let mut at = at.clone();
                if n > 0 {
                    at.key = format!("{}:{n}", at.key);
                }
                let action = ToolAction {
                    kind: "file_change".into(),
                    tool: String::new(),
                    target: path,
                    ok,
                };
                sink.action(at, AGENT, None, action);
            }
            return Ok(());
        }
        "CommandExecution" => ToolAction {
            kind: "command".into(),
            tool: "shell".into(),
            target: match item.command.required()? {
                TextOrList::Text(command) => command,
                TextOrList::List(words) => words.join(" "),
            },
            ok: item.exit_code.optional()?.map(|code| code == 0),
        },
        // `McpToolCall`
        _ => ToolAction {
            kind: "mcp".into(),
            tool: format!(
                "{}.{}",
                item.server.required_text()?,
                item.tool.required_text()?
            ),
            target: String::new(),
            ok: None,
        },
    };
    sink.action(at, AGENT, None, action);
    Ok(())
}

impl SessionHead {
    fn originator(&self) -> Option<&str> {
        self.originator.as_str().filter(|s| !s.trim().is_empty())
    }

    fn thread_source(&self) -> Option<&str> {
        self.thread_source.as_str().filter(|s| !s.trim().is_empty())
    }
}

/// The text of all blocks of the given kind, which must have some.
fn join_text(content: Field<Vec<Block>>, kind: &str) -> Result<String, BadLine> {
    let mut texts = Vec::new();
    for block in content.required()? {
        if block.kind.required_text()? == kind {
            texts.push(block.text.required()?);
        }
    }
    Ok(texts.join("\n"))
}

fn non_empty(field: &Field<String>) -> Option<String> {
    field.as_str().filter(|s| !s.is_empty()).map(str::to_owned)
}

fn known<const N: usize>(fields: [(&str, Option<&str>); N]) -> Map<String, Value> {
    fields
        .into_iter()
        .filter_map(|(key, value)| Some((key.to_owned(), value.filter(|v| !v.is_empty())?.into())))
        .collect()
}
