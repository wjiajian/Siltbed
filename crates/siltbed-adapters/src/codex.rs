//! Codex transcripts (`docs/VENDOR_FORMATS.md` §2).

#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::ops::RangeInclusive;
use std::path::PathBuf;

use serde::Deserialize;
use serde::de::MapAccess;
use serde_json::{Map, Value};
use siltbed_core::ingest::{MAX_CLIENT_ID_CHARS, ToolAction};
use siltbed_core::model::{AuthorKind, OriginKind, TranscriptRole};
use siltbed_core::time::parse_rfc3339_ms;

use crate::json::{
    Field, FromJson, MAX_SHORT_FIELD_CHARS, PathString, Record, SessionIdString, ShortString,
    TextOrList, parse, read_bounded_map,
};
use crate::reader::{
    Author, BadLine, ItemRef, JsonlReader, Line, LineParser, Sink, TextItem, Versions,
};
use crate::scan::{Entry, UUID_LEN, entries, is_uuid, open_regular_file, subdir};
use crate::t3::CLIENT_ID_CONFLICT;
use crate::text::join_blocks;
use crate::{
    AdapterError, AdapterVersions, DiscoveredSource, Discovery, SessionMeta, SourceState,
    TranscriptAdapter, TranscriptReader, VendorHomes,
};

const PROVIDER_ID: &str = "codex";
const PARSER_VERSION: i64 = 2;
const AUTHOR_RULE_VERSION: i64 = 1;
const LOCATOR_PREFIX: &str = "rollout:";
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
        let Some(home) = homes.codex.as_ref() else {
            return Discovery::default();
        };
        if let Some(dir) = subdir(home, &["sessions"], &mut skipped) {
            let files = files_by_day(dir, &mut skipped);
            found.add(files, false, &mut skipped);
        }
        if let Some(dir) = subdir(home, &["archived_sessions"], &mut skipped) {
            let files = files_below(dir, &mut skipped);
            found.add(files, true, &mut skipped);
        }
        let sources = found.0.into_iter().map(|(uuid, (_, _, path))| {
            let locator = format!("{LOCATOR_PREFIX}{uuid}");
            DiscoveredSource {
                provider: PROVIDER_ID,
                locator,
                native_session_id: uuid,
                root: home.clone(),
                path,
                t3_managed: false,
            }
        });
        Discovery {
            sources: sources.collect(),
            skipped,
        }
    }

    fn versions(&self, _source: &DiscoveredSource) -> AdapterVersions {
        AdapterVersions {
            parser: PARSER_VERSION,
            author_rule: AUTHOR_RULE_VERSION,
        }
    }

    fn open(
        &self,
        source: &DiscoveredSource,
        state: &SourceState,
    ) -> Result<Box<dyn TranscriptReader>, AdapterError> {
        let file = open_regular_file(&source.root, &source.path)?;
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
            file,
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

/// Codex `client_id` string capped at [`MAX_CLIENT_ID_CHARS`] (512) characters (§2.1).
/// Overlong or wrong-type values become [`Field::WrongType`] so the message is still ingested
/// without a `client_id` (and marked `client_id_conflict` when T3-hosted).
#[derive(Debug, Clone, PartialEq, Eq)]
struct ClientIdString(String);

impl ClientIdString {
    fn into_inner(self) -> String {
        self.0
    }
}

impl FromJson for ClientIdString {
    fn from_str(value: &str) -> Option<Self> {
        if value.len() <= MAX_CLIENT_ID_CHARS || value.chars().count() <= MAX_CLIENT_ID_CHARS {
            Some(Self(value.to_owned()))
        } else {
            None
        }
    }
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Metadata {
    client_id: Field<ClientIdString>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Payload {
    #[serde(rename = "type")]
    kind: Field<String>,
    item: Field<Item>,
    client_id: Field<ClientIdString>,
}

/// The fields of all kinds of items.
#[derive(Default, Deserialize)]
#[serde(default)]
struct Item {
    #[serde(rename = "type")]
    kind: Field<String>,
    id: Field<String>,
    client_id: Field<ClientIdString>,
    content: Field<Vec<Block>>,
    phase: Field<ShortString>,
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
    id: Field<SessionIdString>,
    cwd: Field<PathString>,
    originator: Field<ShortString>,
    thread_source: Field<ShortString>,
    cli_version: Field<ShortString>,
    git: Field<Git>,
    parent_thread_id: Field<SessionIdString>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Git {
    repository_url: Field<PathString>,
}

impl Record for Envelope {}
impl Record for Metadata {}
impl Record for Payload {}
impl Record for Item {}
impl Record for Block {}
impl Record for HeadLine {}
impl Record for SessionHead {}
impl Record for Git {}

/// The keys of an object that maps changed files to their diffs, capped at
/// [`crate::json::MAX_COLLECTION_ELEMENTS`].
struct Paths(BTreeSet<String>);

impl FromJson for Paths {
    fn from_map<'de, A: MapAccess<'de>>(map: A) -> Result<Option<Self>, A::Error> {
        let mut paths = BTreeSet::new();
        read_bounded_map::<_, serde::de::IgnoredAny, _>(map, |path, _| {
            paths.insert(path);
        })?;
        Ok(Some(Self(paths)))
    }
}

struct CodexParser {
    session_id: String,
    head: SessionHead,
}

impl LineParser for CodexParser {
    fn begin(&mut self, line: &Line<'_>) -> bool {
        // Only the complete first line at offset 0 counts, and its `payload.id` must match the
        // file's UUID (ignoring ASCII case) before trusting originator/thread_source/session info.
        if line.offset == 0
            && let Ok(parsed) = parse::<HeadLine>(line.bytes)
            && parsed.kind.as_str() == Some("session_meta")
            && let Some(head) = parsed.payload.valid()
            && head
                .id
                .as_str()
                .is_some_and(|id| id.eq_ignore_ascii_case(&self.session_id))
        {
            self.head = head;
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
                sink.unknown_type(other);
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
                sink.unknown_type(&format!("event_msg/{other}"));
                return Ok(());
            }
        }

        let item = payload.item.required()?;
        let kind = item.kind.clone().required_text()?;
        match kind.as_str() {
            "UserMessage" | "AgentMessage" | "CommandExecution" | "FileChange" | "McpToolCall" => {}
            "Reasoning" | "ImageView" | "Extension" => return Ok(()),
            "ContextCompaction" => {
                // v1 reported this as unknown_line_type; keep counting it toward the group's
                // problem-line cap so v2 produces identical action-group boundaries (§2.1).
                sink.count_group_problem_line();
                return Ok(());
            }
            other => {
                sink.unknown_type(&format!("item_completed/{other}"));
                return Ok(());
            }
        }
        let native_id = item
            .id
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or(BadLine::UNEXPECTED_SHAPE)?;
        let ordinal = envelope.ordinal.required()?;
        let occurred_at = envelope.timestamp.as_str().and_then(parse_rfc3339_ms);
        let at = ItemRef::new(
            Some(&self.session_id),
            native_id,
            true,
            ordinal,
            occurred_at,
        )?;
        if kind == "UserMessage" {
            let metadata = envelope.metadata.optional()?.unwrap_or_default();
            self.user_message(at, item, [payload.client_id, metadata.client_id], sink)
        } else {
            agent_item(&kind, at, item, sink)
        }
    }

    fn session(&self) -> SessionMeta {
        let head = &self.head;
        let git = head.git.as_ref().valid();
        SessionMeta {
            parent_native_session_id: non_empty(head.parent_thread_id.as_str()),
            cwd: non_empty(head.cwd.as_str()),
            git_remote: git.and_then(|git| non_empty(git.repository_url.as_str())),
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
        other_client_ids: [Field<ClientIdString>; 2],
        sink: &mut Sink,
    ) -> Result<(), BadLine> {
        // `client_id` may appear in up to three locations across Codex versions. If two distinct
        // non-empty values disagree, or any value has the wrong type or exceeds 512 chars, omit
        // `client_id` and mark T3 prompts `client_id_conflict` so they cannot fall back to text
        // matching (§2.1). Any wrong-type or >200-char `client_id` was rejected as a bad line by
        // parser v1, so keep any open action group intact and count this line toward its cap so
        // tombstones from v1 still block deleted action groups on reread.
        let mut client_id: Option<String> = None;
        let mut conflict = false;
        let mut v1_rejected = false;
        let [payload_client_id, metadata_client_id] = other_client_ids;
        for field in [item.client_id, payload_client_id, metadata_client_id] {
            match field {
                Field::Missing | Field::Null => {}
                Field::WrongType => {
                    conflict = true;
                    v1_rejected = true;
                }
                Field::Valid(raw) => {
                    let id = raw.into_inner();
                    if id.len() > MAX_SHORT_FIELD_CHARS
                        && id.chars().count() > MAX_SHORT_FIELD_CHARS
                    {
                        v1_rejected = true;
                    }
                    if !id.is_empty() {
                        match &client_id {
                            None => client_id = Some(id),
                            Some(prev) if *prev == id => {}
                            Some(_) => conflict = true,
                        }
                    }
                }
            }
        }
        let mut author = self.user_author();
        if conflict {
            client_id = None;
            if author.basis == "t3_unattributed" {
                author = CLIENT_ID_CONFLICT;
            }
        }
        let text = join_text(item.content, "UserMessage", "text", &["local_image"], sink)?;
        let item = TextItem {
            at,
            role: TranscriptRole::User,
            author,
            text,
            quoted: |_| Vec::new(),
            vendor_meta: known([
                ("originator", self.head.originator()),
                ("thread_source", self.head.thread_source()),
                ("client_id", client_id.as_deref()),
            ]),
        };
        if v1_rejected {
            sink.count_group_problem_line();
            sink.text_keeping_group(item);
        } else {
            sink.text(item);
        }
        Ok(())
    }

    fn user_author(&self) -> Author {
        let unknown = |basis| Author::new(AuthorKind::Unknown, OriginKind::Unknown, basis);
        if self.head.originator == Field::WrongType || self.head.thread_source == Field::WrongType {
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
            let text = join_text(item.content, "AgentMessage", "Text", &[], sink)?;
            sink.text(TextItem {
                at,
                role: TranscriptRole::Assistant,
                author: AGENT,
                text,
                quoted: |_| Vec::new(),
                vendor_meta: known([("phase", phase.as_ref().map(ShortString::as_str))]),
            });
            return Ok(());
        }
        "FileChange" => {
            let ok = item.status.optional()?.map(|status| status == "completed");
            let Paths(paths) = item.changes.required()?;
            // Validate the widest derived suffix before emitting any action from this line.
            if paths.len() > 1 {
                let _ = at.derived(paths.len() - 1)?;
            }
            for (n, path) in paths.into_iter().enumerate() {
                let derived = if n == 0 { at.clone() } else { at.derived(n)? };
                let action = ToolAction {
                    kind: "file_change".into(),
                    tool: String::new(),
                    target: path,
                    ok,
                };
                sink.action(derived, AGENT, None, action);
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

/// The text of all blocks of the given kind, silently skipping `ignored_kinds` and reporting
/// unknown block types via `sink`.
fn join_text(
    content: Field<Vec<Block>>,
    line_type: &str,
    kind: &str,
    ignored_kinds: &[&str],
    sink: &mut Sink,
) -> Result<String, BadLine> {
    let mut texts = Vec::new();
    for block in content.required()? {
        let block_kind = block.kind.required_text()?;
        if block_kind == kind {
            texts.push(block.text.required()?);
        } else if !ignored_kinds.contains(&block_kind.as_str()) {
            sink.unknown_block(line_type, &block_kind);
        }
    }
    Ok(join_blocks(texts, &[]))
}

fn non_empty(value: Option<&str>) -> Option<String> {
    value.filter(|s| !s.is_empty()).map(str::to_owned)
}

fn known<const N: usize>(fields: [(&str, Option<&str>); N]) -> Map<String, Value> {
    fields
        .into_iter()
        .filter_map(|(key, value)| Some((key.to_owned(), value.filter(|v| !v.is_empty())?.into())))
        .collect()
}
