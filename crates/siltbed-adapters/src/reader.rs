//! Incremental reading of JSON Lines transcripts, shared by all vendors.
//!
//! A vendor implements [`LineParser`]; everything about resuming lives here. The rule behind it:
//! what a file yields depends only on its content, never on where earlier reads stopped.

use std::collections::{HashSet, VecDeque};
use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};

use serde_json::{Map, Value, json};
use siltbed_core::hash::sha256_hex;
use siltbed_core::ingest::{
    IngestIssue, MAX_EVENT_KEY_LEN, NormalizedEvent, SourceCursor, ToolAction, is_valid_event_key,
    is_valid_issue_line_type, truncate_chars,
};
use siltbed_core::model::{AuthorKind, OriginKind, QuotedSpan, TranscriptRole};

use crate::text::{
    MAX_ACTION_TARGET_CHARS, MAX_EVENT_TEXT_BYTES, shape_of, strip_memory_blocks, truncate_bytes,
};
use crate::{
    AdapterError, DiscoveredSource, ParseBatch, ParseLimits, SessionMeta, SourceState,
    TranscriptReader,
};

/// Longest line parsed; longer ones are skipped without being held in memory.
pub(crate) const MAX_LINE_BYTES: usize = 16 * 1024 * 1024;
/// Decompressed bytes read from one compressed transcript before giving up on the rest.
const MAX_DECOMPRESSED_BYTES: u64 = 2 * 1024 * 1024 * 1024;
/// An action group is closed early at either bound, or before a line that is too long, so the
/// cursor never waits far behind.
const MAX_GROUP_ACTIONS: usize = 100;
const MAX_GROUP_SPAN_BYTES: u64 = 8 * 1024 * 1024;
const MAX_ISSUES_PER_BATCH: usize = 200;
const BUFFER_BYTES: usize = 64 * 1024;
/// Lines shown to [`LineParser::begin`], and the bytes after which no further one is.
const MAX_HEAD_LINES: usize = 100;
const MAX_HEAD_BYTES: u64 = 1024 * 1024;
const MAX_TOOL_NAME_CHARS: usize = 128;
/// Appended to the key of the first action when a group becomes an event of its own: the same line
/// may also carry text, which uses the plain key.
const GROUP_KEY_SUFFIX: &str = ":actions";

/// One complete line without its terminator.
pub(crate) struct Line<'a> {
    pub bytes: &'a [u8],
    pub offset: u64,
}

/// Why nothing can be taken from a line; the reason of the issue recorded for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct BadLine(pub &'static str);

impl BadLine {
    /// The line is not what its type promises.
    pub const UNEXPECTED_SHAPE: Self = Self("unexpected_shape");
}

/// Turns the lines of one vendor's transcript into items.
pub(crate) trait LineParser: Send {
    /// Called on every open with the first lines of the file, one at a time, until it returns
    /// `false` or [`MAX_HEAD_LINES`] were shown. The session's own details come from here, so that
    /// they do not depend on where reading resumes.
    fn begin(&mut self, line: &[u8]) -> bool;

    /// The vendor may still rewrite this line, so it is left alone while it is the last one.
    fn is_provisional(&self, _line: &Line<'_>) -> bool {
        false
    }

    /// Emit the items of one line. What is emitted may depend only on this line and on the first
    /// line of the file. A bad line should be recognised before anything of it is emitted.
    fn line(&self, line: &Line<'_>, sink: &mut Sink) -> Result<(), BadLine>;

    /// What `begin` found out about the session. `native_session_id`, `started_at` and
    /// `last_event_at` are filled in by the reader.
    fn session(&self) -> SessionMeta;
}

/// Who is behind an event, as far as the transcript alone can tell.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Author {
    pub kind: AuthorKind,
    pub origin: OriginKind,
    pub basis: &'static str,
}

impl Author {
    pub const fn new(kind: AuthorKind, origin: OriginKind, basis: &'static str) -> Self {
        Self {
            kind,
            origin,
            basis,
        }
    }
}

/// Identity and position of one item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ItemRef {
    /// Vendor-stable key, identical in every copy of the item (forks, archives).
    pub key: String,
    pub native_event_id: Option<String>,
    pub ordinal: i64,
    pub occurred_at: Option<i64>,
}

/// A piece of conversation text.
pub(crate) struct TextItem {
    pub at: ItemRef,
    pub role: TranscriptRole,
    pub author: Author,
    pub text: String,
    /// Computes the parts that are not the author's own words, on the text as it will be stored.
    pub quoted: fn(&str) -> Vec<QuotedSpan>,
    pub vendor_meta: Map<String, Value>,
}

/// Where to continue: the first `item` items of the line at `offset` are done.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Position {
    offset: u64,
    item: u64,
}

impl From<&SourceCursor> for Position {
    fn from(cursor: &SourceCursor) -> Self {
        Self {
            offset: cursor.byte_offset,
            item: cursor.item,
        }
    }
}

impl From<Position> for SourceCursor {
    fn from(at: Position) -> Self {
        Self {
            byte_offset: at.offset,
            item: at.item,
        }
    }
}

struct ActionGroup {
    start: Position,
    first: ItemRef,
    author: Author,
    /// Vendor call IDs, to match results that arrive on later lines.
    call_ids: Vec<Option<String>>,
    actions: Vec<ToolAction>,
}

/// Collects the items of a transcript and assembles events from them.
pub(crate) struct Sink {
    provider: &'static str,
    session_id: String,
    parser_version: i64,
    author_rule_version: i64,
    /// Next item of the current line.
    here: Position,
    line_len: usize,
    /// Items of the current line below this number were emitted by an earlier read.
    skip_items: u64,
    group: Option<ActionGroup>,
    /// Finished events, each with the position that follows it.
    ready: VecDeque<(NormalizedEvent, Position)>,
    issues: Vec<IngestIssue>,
    reported_types: HashSet<String>,
    earliest: Option<i64>,
    latest: Option<i64>,
}

impl Sink {
    /// Emit text. Assistant text takes along the actions that led up to it.
    pub fn text(&mut self, item: TextItem) {
        self.saw_time(item.at.occurred_at);
        if !self.take_item(&item.at) {
            return;
        }
        if item.role != TranscriptRole::Assistant {
            let before = Position {
                item: self.here.item - 1,
                ..self.here
            };
            self.close_group(before);
        }
        let mut text = strip_memory_blocks(&item.text);
        if text.trim().is_empty() {
            return;
        }
        let mut vendor_meta = item.vendor_meta;
        if truncate_bytes(&mut text, MAX_EVENT_TEXT_BYTES) {
            vendor_meta.insert("text_truncated".into(), true.into());
        }
        let actions = self.group.take().map_or_else(Vec::new, |g| g.actions);
        let event = NormalizedEvent {
            quoted_spans: (item.quoted)(&text),
            text,
            role: item.role,
            actions,
            vendor_meta: Value::Object(vendor_meta),
            ..self.event_shell(item.at, item.author)
        };
        self.ready.push_back((event, self.here));
    }

    /// Emit a tool call. `call_id` lets [`Sink::action_result`] find it again.
    pub fn action(
        &mut self,
        at: ItemRef,
        author: Author,
        call_id: Option<String>,
        action: ToolAction,
    ) {
        self.saw_time(at.occurred_at);
        if !self.take_item(&at) {
            return;
        }
        let start = Position {
            item: self.here.item - 1,
            ..self.here
        };
        if self
            .group
            .as_ref()
            .is_some_and(|g| g.actions.len() >= MAX_GROUP_ACTIONS)
        {
            self.close_group(start);
        }
        let action = ToolAction {
            tool: truncate_chars(&action.tool, MAX_TOOL_NAME_CHARS),
            target: truncate_chars(
                &strip_memory_blocks(&action.target),
                MAX_ACTION_TARGET_CHARS,
            ),
            ..action
        };
        let group = self.group.get_or_insert_with(|| ActionGroup {
            start,
            first: at,
            author,
            call_ids: Vec::new(),
            actions: Vec::new(),
        });
        group.call_ids.push(call_id);
        group.actions.push(action);
    }

    /// Record the outcome of a call that is still waiting for its text; later ones are ignored.
    pub fn action_result(&mut self, call_id: &str, ok: bool) {
        if let Some(group) = &mut self.group {
            for (id, action) in group.call_ids.iter().zip(&mut group.actions) {
                if id.as_deref() == Some(call_id) {
                    action.ok = Some(ok);
                }
            }
        }
    }

    /// Record the outcome of the most recent call, for vendors that do not number them.
    pub fn last_action_result(&mut self, ok: bool) {
        if let Some(action) = self.group.as_mut().and_then(|g| g.actions.last_mut()) {
            action.ok = Some(ok);
        }
    }

    /// The agent stopped: actions still waiting for text become an event of their own.
    pub fn end_turn(&mut self) {
        self.close_group(self.here);
    }

    /// Report a record type the parser does not know, once per type. Pass only the value of the
    /// field that names the type.
    pub fn unknown_type(&mut self, line_type: &str, line: &Line<'_>) {
        if !is_valid_issue_line_type(line_type) {
            self.unreadable(line.offset, "invalid_line_type", line.bytes.len());
            return;
        }
        if !self.reported_types.insert(line_type.to_string()) {
            return;
        }
        let shape = serde_json::from_slice::<Value>(line.bytes)
            .ok()
            .map(|v| shape_of(&v));
        self.issue(
            format!("type:{line_type}"),
            "unknown_line_type",
            Some(line_type.to_string()),
            shape,
            line.bytes.len(),
        );
    }

    fn unreadable(&mut self, offset: u64, reason: &'static str, byte_len: usize) {
        self.issue(format!("offset:{offset}"), reason, None, None, byte_len);
    }

    fn issue(
        &mut self,
        position: String,
        reason: &'static str,
        line_type: Option<String>,
        shape: Option<String>,
        byte_len: usize,
    ) {
        self.issues.push(IngestIssue {
            native_session_id: self.session_id.clone(),
            position,
            reason: reason.into(),
            line_type,
            shape,
            byte_len,
        });
    }

    fn event_shell(&self, at: ItemRef, author: Author) -> NormalizedEvent {
        NormalizedEvent {
            provider: self.provider.into(),
            native_session_id: self.session_id.clone(),
            dedupe_key: at.key,
            native_event_id: at.native_event_id,
            ordinal: at.ordinal,
            inherited: false,
            role: TranscriptRole::Assistant,
            author_kind: author.kind,
            author_basis: author.basis.into(),
            author_rule_version: self.author_rule_version,
            origin_kind: author.origin,
            text: String::new(),
            quoted_spans: Vec::new(),
            actions: Vec::new(),
            vendor_meta: json!({}),
            parser_version: self.parser_version,
            occurred_at: at.occurred_at,
        }
    }

    fn close_group(&mut self, next: Position) {
        let Some(group) = self.group.take() else {
            return;
        };
        let mut at = group.first;
        at.key.push_str(GROUP_KEY_SUFFIX);
        let event = NormalizedEvent {
            actions: group.actions,
            ..self.event_shell(at, group.author)
        };
        self.ready.push_back((event, next));
    }

    /// Count one item; `false` if an earlier read already emitted it or its key cannot be stored.
    fn take_item(&mut self, at: &ItemRef) -> bool {
        self.here.item += 1;
        if self.here.item <= self.skip_items {
            return false;
        }
        let usable = is_valid_event_key(&at.key)
            && at.key.len() + GROUP_KEY_SUFFIX.len() <= MAX_EVENT_KEY_LEN;
        if !usable {
            self.unreadable(self.here.offset, "invalid_key", self.line_len);
        }
        usable
    }

    fn saw_time(&mut self, at: Option<i64>) {
        if let Some(at) = at {
            self.earliest = Some(self.earliest.map_or(at, |e| e.min(at)));
            self.latest = Some(self.latest.map_or(at, |l| l.max(at)));
        }
    }

    fn start_line(&mut self, offset: u64, len: usize, too_long: bool) {
        if self.here.offset != offset {
            self.skip_items = 0;
        }
        self.here = Position { offset, item: 0 };
        self.line_len = len;
        if self
            .group
            .as_ref()
            .is_some_and(|g| too_long || offset - g.start.offset > MAX_GROUP_SPAN_BYTES)
        {
            self.close_group(self.here);
        }
    }

    /// Everything before this position has been emitted.
    fn done_up_to(&self, read_to: u64) -> Position {
        self.group.as_ref().map_or(
            Position {
                offset: read_to,
                item: 0,
            },
            |g| g.start,
        )
    }
}

enum LineRead {
    Complete,
    TooLong {
        len: u64,
    },
    /// No further complete line, and why if the rest of the file cannot be read at all.
    End {
        problem: Option<&'static str>,
    },
}

struct LineSource {
    input: BufReader<Box<dyn Read + Send>>,
    compressed: bool,
    offset: u64,
}

impl LineSource {
    /// Read `file` from its beginning.
    fn new(mut file: File, compressed: bool) -> Result<Self, AdapterError> {
        file.rewind()?;
        let input: Box<dyn Read + Send> = if compressed {
            Box::new(zstd::stream::read::Decoder::new(file)?.take(MAX_DECOMPRESSED_BYTES))
        } else {
            Box::new(file)
        };
        Ok(Self {
            input: BufReader::with_capacity(BUFFER_BYTES, input),
            compressed,
            offset: 0,
        })
    }

    /// Read `file` from `offset`, or return `None` if no line starts there.
    fn new_at(file: File, compressed: bool, offset: u64) -> Result<Option<Self>, AdapterError> {
        let Some(before) = offset.checked_sub(1) else {
            return Self::new(file, compressed).map(Some);
        };
        let mut source = if compressed {
            let mut source = Self::new(file, compressed)?;
            let skipped = io::copy(&mut (&mut source.input).take(before), &mut io::sink());
            if skipped.unwrap_or(0) != before {
                return Ok(None);
            }
            source
        } else {
            let mut file = file;
            file.seek(SeekFrom::Start(before))?;
            Self {
                input: BufReader::with_capacity(BUFFER_BYTES, Box::new(file)),
                compressed,
                offset,
            }
        };
        let mut last = [0u8];
        if source.input.read_exact(&mut last).is_err() || last != *b"\n" {
            return Ok(None);
        }
        source.offset = offset;
        Ok(Some(source))
    }

    /// Read the next line into `buf`, without its terminator.
    fn next_line(&mut self, buf: &mut Vec<u8>) -> Result<LineRead, AdapterError> {
        buf.clear();
        let limit = MAX_LINE_BYTES as u64 + 1;
        let read = (&mut self.input).take(limit).read_until(b'\n', buf);
        let len = match read {
            Ok(len) => len as u64,
            Err(err) => return self.broken(err),
        };
        if buf.last() == Some(&b'\n') {
            buf.pop();
            self.offset += len;
            return Ok(LineRead::Complete);
        }
        if len < limit {
            let too_large = self.compressed && self.offset + len >= MAX_DECOMPRESSED_BYTES;
            return Ok(LineRead::End {
                problem: too_large.then_some("transcript_too_large"),
            });
        }
        buf.truncate(MAX_LINE_BYTES);
        let mut total = len;
        loop {
            let chunk = match self.input.fill_buf() {
                Ok(chunk) => chunk,
                Err(err) => return self.broken(err),
            };
            if chunk.is_empty() {
                return Ok(LineRead::End { problem: None });
            }
            let newline = chunk.iter().position(|&b| b == b'\n');
            let used = newline.map_or(chunk.len(), |at| at + 1);
            self.input.consume(used);
            total += used as u64;
            if newline.is_some() {
                self.offset += total;
                return Ok(LineRead::TooLong { len: total - 1 });
            }
        }
    }

    /// A compressed file that is still being written ends in a decoding error.
    fn broken(&self, err: io::Error) -> Result<LineRead, AdapterError> {
        if self.compressed {
            Ok(LineRead::End {
                problem: Some("zstd_truncated"),
            })
        } else {
            Err(err.into())
        }
    }
}

/// Versions stored with every event of a parser.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Versions {
    pub parser: i64,
    pub author_rules: i64,
}

/// A transcript opened for incremental reading.
pub(crate) struct JsonlReader<P> {
    parser: P,
    /// Absent once the end was reached. What was read past the last complete line is lost, so
    /// the file has to be opened again to continue.
    source: Option<LineSource>,
    /// The file has at least one complete line.
    has_lines: bool,
    sink: Sink,
    state: SourceState,
    restarted: bool,
    /// Lines read ahead of time, with their offsets.
    ahead: VecDeque<(u64, LineRead, Vec<u8>)>,
    /// Offset of the first line not handed to the parser yet.
    read_to: u64,
}

impl<P: LineParser> JsonlReader<P> {
    pub fn open(
        source: &DiscoveredSource,
        session_id: String,
        versions: Versions,
        parser: P,
        state: &SourceState,
    ) -> Result<Self, AdapterError> {
        let compressed = source.path.extension().is_some_and(|ext| ext == "zst");
        if !std::fs::symlink_metadata(&source.path)?.is_file() {
            return Err(AdapterError::NotAFile);
        }
        // One handle for all passes, so a file replaced meanwhile cannot mix with this one.
        let file = File::open(&source.path)?;
        let mut first = Vec::new();
        let mut head = LineSource::new(file.try_clone()?, compressed)?;
        let first_read = head.next_line(&mut first)?;
        let mut reader = Self {
            sink: Sink {
                provider: source.provider,
                session_id,
                parser_version: versions.parser,
                author_rule_version: versions.author_rules,
                here: Position { offset: 0, item: 0 },
                line_len: 0,
                skip_items: 0,
                group: None,
                ready: VecDeque::new(),
                issues: Vec::new(),
                reported_types: HashSet::new(),
                earliest: None,
                latest: None,
            },
            source: None,
            has_lines: true,
            state: state.clone(),
            restarted: false,
            ahead: VecDeque::new(),
            read_to: 0,
            parser,
        };
        if let LineRead::End { problem } = first_read {
            reader.has_lines = false;
            if let Some(reason) = problem {
                reader.sink.unreadable(0, reason, first.len());
            }
            return Ok(reader);
        }

        let fingerprint = sha256_hex(&first);
        let mut line = first;
        for _ in 0..MAX_HEAD_LINES {
            if !reader.parser.begin(&line)
                || head.offset > MAX_HEAD_BYTES
                || !matches!(head.next_line(&mut line)?, LineRead::Complete)
            {
                break;
            }
        }

        let at = Position::from(&state.cursor);
        if at.offset > 0 || at.item > 0 {
            if state.fingerprint.as_deref() == Some(&fingerprint) {
                reader.source = LineSource::new_at(file.try_clone()?, compressed, at.offset)?;
            }
            reader.restarted = reader.source.is_none();
        }
        if reader.source.is_some() {
            reader.sink.here.offset = at.offset;
            reader.sink.skip_items = at.item;
            reader.read_to = at.offset;
        } else {
            reader.source = Some(LineSource::new(file, compressed)?);
        }
        reader.state.fingerprint = Some(fingerprint);
        Ok(reader)
    }
}

impl<P: LineParser> JsonlReader<P> {
    fn fetch(&mut self) -> Result<(u64, LineRead, Vec<u8>), AdapterError> {
        if let Some(line) = self.ahead.pop_front() {
            return Ok(line);
        }
        let Some(source) = &mut self.source else {
            return Ok((self.read_to, LineRead::End { problem: None }, Vec::new()));
        };
        let mut buf = Vec::new();
        let offset = source.offset;
        let read = source.next_line(&mut buf)?;
        if matches!(read, LineRead::End { .. }) {
            self.source = None;
        }
        Ok((offset, read, buf))
    }

    /// Process one line and return its length, or `None` if there is none to process now.
    fn step(&mut self) -> Result<Option<u64>, AdapterError> {
        let (offset, read, buf) = self.fetch()?;
        let len = match read {
            LineRead::End { problem } => {
                if let Some(reason) = problem {
                    self.sink.unreadable(offset, reason, buf.len());
                }
                return Ok(None);
            }
            LineRead::TooLong { len } => {
                let byte_len = usize::try_from(len).unwrap_or(usize::MAX);
                self.sink.start_line(offset, byte_len, true);
                self.sink.unreadable(offset, "line_too_long", byte_len);
                len
            }
            LineRead::Complete => {
                let line = Line {
                    bytes: &buf,
                    offset,
                };
                if self.parser.is_provisional(&line) {
                    let following = self.fetch()?;
                    let is_last = matches!(following.1, LineRead::End { .. });
                    if is_last {
                        self.ahead.push_front((offset, LineRead::Complete, buf));
                        return Ok(None);
                    }
                    self.ahead.push_front(following);
                }
                self.sink.start_line(offset, buf.len(), false);
                if !buf.trim_ascii().is_empty()
                    && let Err(BadLine(reason)) = self.parser.line(&line, &mut self.sink)
                {
                    self.sink.unreadable(offset, reason, buf.len());
                }
                buf.len() as u64
            }
        };
        self.read_to = offset + len + 1;
        Ok(Some(len + 1))
    }
}

impl<P: LineParser> TranscriptReader for JsonlReader<P> {
    fn next_batch(&mut self, limits: &ParseLimits) -> Result<ParseBatch, AdapterError> {
        let max_events = limits.max_events.max(1);
        let mut read = 0;
        let mut at_end = false;
        while !at_end
            && self.sink.ready.len() < max_events
            && self.sink.issues.len() < MAX_ISSUES_PER_BATCH
            && read < limits.max_bytes.max(1)
        {
            match self.step()? {
                Some(len) => read += len,
                None => at_end = true,
            }
        }

        let mut events = Vec::with_capacity(self.sink.ready.len().min(max_events));
        let mut next = None;
        while events.len() < max_events
            && let Some((event, after)) = self.sink.ready.pop_front()
        {
            events.push(event);
            next = Some(after);
        }
        let next = match next {
            Some(after) if !self.sink.ready.is_empty() => after,
            _ => self.sink.done_up_to(self.read_to),
        };
        if self.has_lines {
            self.state.cursor = next.into();
        }

        let issues = std::mem::take(&mut self.sink.issues);
        let has_content = read > 0 || !events.is_empty() || !issues.is_empty();
        Ok(ParseBatch {
            session: has_content.then(|| SessionMeta {
                native_session_id: self.sink.session_id.clone(),
                started_at: self.sink.earliest,
                last_event_at: self.sink.latest,
                ..self.parser.session()
            }),
            events,
            issues,
            parser_version: self.sink.parser_version,
            next: self.state.clone(),
            restarted: self.restarted,
            at_end,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::fmt::Write as _;
    use std::io::Write as _;
    use std::path::Path;

    use super::*;
    use crate::testkit::{assert_interruptions_change_nothing, read_all, read_from, source_at};
    use crate::{Discovery, TranscriptAdapter, VendorHomes};

    /// A made-up format: one key per line says what the line is.
    struct Toy {
        cwd: Option<String>,
    }

    impl LineParser for Toy {
        fn begin(&mut self, line: &[u8]) -> bool {
            let line: Value = serde_json::from_slice(line).unwrap_or_default();
            self.cwd = line["cwd"].as_str().map(str::to_owned);
            self.cwd.is_none()
        }

        fn is_provisional(&self, line: &Line<'_>) -> bool {
            line.bytes.starts_with(br#"{"running""#)
        }

        fn line(&self, line: &Line<'_>, sink: &mut Sink) -> Result<(), BadLine> {
            let Ok(Value::Object(fields)) = serde_json::from_slice(line.bytes) else {
                return Err(BadLine("invalid_json"));
            };
            let ordinal = i64::try_from(line.offset).unwrap();
            let at = |n: usize| ItemRef {
                key: format!("L{}.{n}", line.offset),
                native_event_id: None,
                ordinal,
                occurred_at: Some(ordinal),
            };
            let agent = Author::new(AuthorKind::Agent, OriginKind::Direct, "role_assistant");
            for (n, (kind, value)) in fields.iter().enumerate() {
                let role = match kind.as_str() {
                    "user" => TranscriptRole::User,
                    "agent" | "running" => TranscriptRole::Assistant,
                    "calls" => {
                        for (m, id) in value.as_array().unwrap().iter().enumerate() {
                            let id = id.as_str().unwrap();
                            let action = ToolAction {
                                kind: "tool".into(),
                                tool: "toy".into(),
                                target: format!("target of {id}"),
                                ok: None,
                            };
                            sink.action(at(100 * n + m), agent, Some(id.into()), action);
                        }
                        continue;
                    }
                    "ok" => {
                        sink.action_result(value.as_str().unwrap(), true);
                        continue;
                    }
                    "failed" => {
                        sink.last_action_result(false);
                        continue;
                    }
                    "end" => {
                        sink.end_turn();
                        continue;
                    }
                    "cwd" => continue,
                    other => {
                        sink.unknown_type(other, line);
                        continue;
                    }
                };
                sink.text(TextItem {
                    at: at(n),
                    role,
                    author: agent,
                    text: value.as_str().unwrap().into(),
                    quoted: |_| Vec::new(),
                    vendor_meta: Map::new(),
                });
            }
            Ok(())
        }

        fn session(&self) -> SessionMeta {
            SessionMeta {
                cwd: self.cwd.clone(),
                ..SessionMeta::default()
            }
        }
    }

    struct ToyAdapter;

    impl TranscriptAdapter for ToyAdapter {
        fn provider_id(&self) -> &'static str {
            "toy"
        }

        fn discover(&self, _homes: &VendorHomes) -> Discovery {
            Discovery::default()
        }

        fn open(
            &self,
            source: &DiscoveredSource,
            state: &SourceState,
        ) -> Result<Box<dyn TranscriptReader>, AdapterError> {
            let versions = Versions {
                parser: 1,
                author_rules: 1,
            };
            let toy = Toy { cwd: None };
            Ok(Box::new(JsonlReader::open(
                source,
                "s1".into(),
                versions,
                toy,
                state,
            )?))
        }
    }

    fn read_str(content: &str) -> crate::testkit::Transcript {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.jsonl");
        std::fs::write(&path, content).unwrap();
        read_all(&ToyAdapter, &source_at("toy", &path))
    }

    /// `key[target+outcome,…] text` per event.
    fn outline(events: &[NormalizedEvent]) -> Vec<String> {
        let action = |a: &ToolAction| {
            let id = a.target.rsplit(' ').next().unwrap();
            let ok = a.ok.map_or("?", |ok| if ok { "+" } else { "-" });
            format!("{id}{ok}")
        };
        events
            .iter()
            .map(|e| {
                let actions: Vec<String> = e.actions.iter().map(action).collect();
                format!("{}[{}] {}", e.dedupe_key, actions.join(","), e.text)
            })
            .collect()
    }

    const MIXED: &str = concat!(
        "{\"cwd\":\"/w\",\"user\":\"héllo 你好\"}\n",
        "{\"calls\":[\"a\",\"b\"]}\n",
        "{\"ok\":\"b\"}\n",
        "\n",
        "{\"calls\":[\"c\"]}\n",
        "{\"failed\":1}\n",
        "{\"agent\":\"done\",\"calls\":[\"d\"]}\n",
        "not json\n",
        "{\"mystery\":{\"k\":1}}\n",
        "{\"mystery\":{\"k\":2}}\n",
        "{\"ok\":\"a\"}\n",
        "{\"user\":\"next\"}\n",
        "{\"calls\":[\"e\"]}\n",
        "{\"end\":1}\n",
        "{\"agent\":\"<siltbed_memory>x</siltbed_memory>\"}\n",
        "{\"agent\":\"first\",\"user\":\"second\",\"calls\":[\"f\",\"g\"]}\n",
        "{\"running\":\"settled\"}\n",
        "{\"calls\":[\"h\"]}\n",
    );

    #[test]
    fn actions_join_the_text_that_follows_them() {
        let read = read_str(MIXED);
        assert_eq!(
            outline(&read.events),
            [
                "L0.1[] héllo 你好",
                "L97.0[a?,b+,c-] done",
                "L97.100:actions[d?] ",
                "L188.0[] next",
                "L204.0:actions[e?] ",
                "L277.0[] first",
                "L277.100:actions[f?,g?] ",
                "L277.2[] second",
                "L329.0[] settled",
            ]
            .map(str::to_owned)
        );
        let positions: Vec<&str> = read.issues.iter().map(|i| i.position.as_str()).collect();
        assert_eq!(positions, ["offset:128", "type:mystery"]);
        assert_eq!(read.issues[1].shape.as_deref(), Some("{mystery:{k:num}}"));
        // The last call still waits for its text.
        assert_eq!(read.state.cursor.byte_offset, 351);
    }

    #[test]
    fn interruptions_change_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let source = source_at("toy", &dir.path().join("t.jsonl"));
        assert_interruptions_change_nothing(&ToyAdapter, &source, MIXED.as_bytes());
    }

    #[test]
    fn a_running_last_line_is_left_until_another_line_follows() {
        let head = "{\"user\":\"q\"}\n{\"calls\":[\"a\"]}\n";
        let running = format!("{head}{{\"running\":\"half\"}}\n");
        let read = read_str(&running);
        assert_eq!(outline(&read.events), ["L0.0[] q"]);
        assert_eq!(read.state.cursor.byte_offset, 13);

        let read = read_str(&format!("{running}{{\"us"));
        assert_eq!(outline(&read.events), ["L0.0[] q"]);

        let read = read_str(&format!("{running}{{\"end\":1}}\n"));
        assert_eq!(outline(&read.events), ["L0.0[] q", "L29.0[a?] half"]);

        let read = read_str(&format!("{running}{{\"user\":\"more\"}}\n"));
        assert_eq!(read.events.len(), 3);
    }

    #[test]
    fn a_reader_that_reached_the_end_stays_there() {
        let dir = tempfile::tempdir().unwrap();
        let source = source_at("toy", &dir.path().join("t.jsonl"));
        std::fs::write(&source.path, "{\"user\":\"one\"}\n{\"user\":").unwrap();
        let limits = ParseLimits::default();
        let mut reader = ToyAdapter.open(&source, &SourceState::default()).unwrap();
        let first = reader.next_batch(&limits).unwrap();
        assert_eq!((first.events.len(), first.at_end), (1, true));

        std::fs::write(&source.path, "{\"user\":\"one\"}\n{\"user\":\"two\"}\n").unwrap();
        let second = reader.next_batch(&limits).unwrap();
        assert_eq!((second.session, second.at_end), (None, true));
        assert_eq!(second.next, first.next);
        let rest = read_from(&ToyAdapter, &source, &first.next, &limits, false);
        assert_eq!(rest.events[0].text, "two");
    }

    #[test]
    fn a_rewritten_or_shortened_file_is_read_from_the_start() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.jsonl");
        let source = source_at("toy", &path);
        std::fs::write(&path, "{\"user\":\"one\"}\n{\"user\":\"two\"}\n").unwrap();
        let state = read_all(&ToyAdapter, &source).state;
        assert_eq!(state.cursor.byte_offset, 30);

        for (content, restarted) in [
            ("{\"user\":\"one\"}\n{\"user\":\"two\"}\n", false),
            (
                "{\"user\":\"one\"}\n{\"user\":\"two\"}\n{\"user\":\"3\"}\n",
                false,
            ),
            ("{\"user\":\"ONE\"}\n{\"user\":\"two\"}\n", true),
            ("{\"user\":\"one\"}\n", true),
            (
                "{\"user\":\"one\"}\n{\"user\":\"longer than before\"}\n",
                true,
            ),
        ] {
            std::fs::write(&path, content).unwrap();
            let mut reader = ToyAdapter.open(&source, &state).unwrap();
            let batch = reader.next_batch(&ParseLimits::default()).unwrap();
            assert_eq!(batch.restarted, restarted, "{content}");
            let lines = content.lines().count();
            assert_eq!(
                batch.events.len(),
                if restarted { lines } else { lines - 2 }
            );
            assert_eq!(batch.next.cursor.byte_offset, content.len() as u64);
        }
    }

    #[test]
    fn nothing_is_reported_before_the_first_line_is_complete() {
        for content in ["", "{\"user\":\"one\"}"] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("t.jsonl");
            std::fs::write(&path, content).unwrap();
            let source = source_at("toy", &path);
            // The file may have been longer before.
            let earlier = SourceState {
                cursor: SourceCursor {
                    byte_offset: 30,
                    item: 0,
                },
                fingerprint: Some("0".repeat(64)),
            };
            for state in [SourceState::default(), earlier] {
                let mut reader = ToyAdapter.open(&source, &state).unwrap();
                let batch = reader.next_batch(&ParseLimits::default()).unwrap();
                assert!(batch.at_end);
                assert_eq!((batch.session, batch.next), (None, state));
            }
        }
    }

    #[test]
    fn a_line_that_is_too_long_is_skipped_and_ends_the_group() {
        let long = format!("{{\"user\":\"{}\"}}\n", "x".repeat(MAX_LINE_BYTES));
        let content = format!("{{\"calls\":[\"a\"]}}\n{long}{{\"agent\":\"after\"}}\n");
        let read = read_str(&content);
        assert_eq!(read.events.len(), 2);
        assert_eq!(read.events[0].dedupe_key, "L0.0:actions");
        assert_eq!(read.events[1].actions, []);
        assert_eq!(read.issues.len(), 1);
        assert_eq!(read.issues[0].reason, "line_too_long");
        assert_eq!(read.issues[0].byte_len, long.len() - 1);
        assert_eq!(read.state.cursor.byte_offset, content.len() as u64);

        let fits = "x".repeat(MAX_LINE_BYTES - "{\"user\":\"\"}".len());
        assert_eq!(read_str(&format!("{{\"user\":\"{fits}\"}}\n")).issues, []);
        assert_eq!(
            read_str(&format!("{{\"user\":\"{fits}x\"}}\n"))
                .issues
                .len(),
            1
        );
    }

    #[test]
    fn a_group_is_closed_at_its_limits_and_every_batch_makes_progress() {
        let calls = |n: usize| {
            let ids: Vec<String> = (0..n).map(|i| format!("\"c{i}\"")).collect();
            format!("{{\"calls\":[{}]}}\n", ids.join(","))
        };
        let read = read_str(&format!("{}{{\"agent\":\"end\"}}\n", calls(250)));
        let sizes: Vec<usize> = read.events.iter().map(|e| e.actions.len()).collect();
        assert_eq!(sizes, [100, 100, 50]);

        // Many megabytes without any text: no batch may end where it began.
        let filler = |mib: usize| format!("{{\"other\":\"{}\"}}\n", "x".repeat(mib * 1024 * 1024));
        let content = format!(
            "{}{}{}{}{{\"agent\":\"end\"}}\n",
            calls(1),
            filler(3).repeat(12),
            calls(1),
            filler(26),
        );
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.jsonl");
        std::fs::write(&path, content).unwrap();
        let source = source_at("toy", &path);
        let limits = ParseLimits {
            max_bytes: 25 * 1024 * 1024,
            ..ParseLimits::default()
        };
        let read = read_from(&ToyAdapter, &source, &SourceState::default(), &limits, true);
        let sizes: Vec<usize> = read.events.iter().map(|e| e.actions.len()).collect();
        assert_eq!(sizes, [1, 1, 0]);
    }

    #[test]
    fn a_line_with_more_items_than_a_batch_holds_is_split() {
        let line = "{\"user\":\"u\",\"agent\":\"a\",\"running\":\"r\",\"calls\":[\"x\"]}\n";
        let dir = tempfile::tempdir().unwrap();
        let source = source_at("toy", &dir.path().join("t.jsonl"));
        let content = format!("{line}{line}");
        assert_interruptions_change_nothing(&ToyAdapter, &source, content.as_bytes());
        assert_eq!(read_all(&ToyAdapter, &source).events.len(), 6);
    }

    fn compress(path: &Path, content: &[u8]) -> Vec<u8> {
        let mut encoder = zstd::Encoder::new(Vec::new(), 3).unwrap();
        encoder.write_all(content).unwrap();
        let bytes = encoder.finish().unwrap();
        std::fs::write(path, &bytes).unwrap();
        bytes
    }

    #[test]
    fn a_compressed_file_continues_where_the_plain_one_stopped() {
        let dir = tempfile::tempdir().unwrap();
        let plain = source_at("toy", &dir.path().join("t.jsonl"));
        let packed = source_at("toy", &dir.path().join("t.jsonl.zst"));
        compress(&packed.path, MIXED.as_bytes());
        std::fs::write(&plain.path, MIXED).unwrap();
        let whole = read_all(&ToyAdapter, &plain);
        assert_eq!(read_all(&ToyAdapter, &packed), whole);

        std::fs::write(&plain.path, &MIXED[..MIXED.find("not json").unwrap()]).unwrap();
        let start = read_all(&ToyAdapter, &plain);
        let limits = ParseLimits::default();
        let rest = read_from(&ToyAdapter, &packed, &start.state, &limits, false);
        assert_eq!(rest.state, whole.state);
        let events: Vec<_> = start.events.into_iter().chain(rest.events).collect();
        assert_eq!(events, whole.events);
    }

    #[test]
    fn an_incomplete_compressed_file_yields_its_complete_lines() {
        let dir = tempfile::tempdir().unwrap();
        let packed = source_at("toy", &dir.path().join("t.jsonl.zst"));
        let mut content = String::new();
        for n in 0..40_000 {
            writeln!(content, "{{\"user\":\"message {n} {}\"}}", n * 7919 % 1000).unwrap();
        }
        let bytes = compress(&packed.path, content.as_bytes());
        let whole = read_all(&ToyAdapter, &packed);

        std::fs::write(&packed.path, &bytes[..bytes.len() / 2]).unwrap();
        let half = read_all(&ToyAdapter, &packed);
        assert!(!half.events.is_empty() && half.events.len() < whole.events.len());
        assert_eq!(half.issues.len(), 1);
        assert_eq!(half.issues[0].reason, "zstd_truncated");

        std::fs::write(&packed.path, &bytes).unwrap();
        let limits = ParseLimits::default();
        let rest = read_from(&ToyAdapter, &packed, &half.state, &limits, false);
        let events: Vec<_> = half.events.into_iter().chain(rest.events).collect();
        assert_eq!(events, whole.events);

        std::fs::write(&packed.path, &bytes[..5]).unwrap();
        let broken = read_all(&ToyAdapter, &packed);
        assert_eq!(broken.issues[0].reason, "zstd_truncated");
        assert_eq!(broken.state, SourceState::default());
    }

    #[test]
    fn only_regular_files_are_opened() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("t.jsonl");
        let link = dir.path().join("link.jsonl");
        std::fs::write(&file, "{\"user\":\"one\"}\n").unwrap();
        std::os::unix::fs::symlink(&file, &link).unwrap();
        for path in [link.as_path(), dir.path()] {
            let opened = ToyAdapter.open(&source_at("toy", path), &SourceState::default());
            assert!(matches!(opened, Err(AdapterError::NotAFile)));
        }
    }

    #[test]
    fn session_details_come_from_the_head_of_the_file_even_when_resuming() {
        let dir = tempfile::tempdir().unwrap();
        let source = source_at("toy", &dir.path().join("t.jsonl"));
        let session_after = |content: &str, state: &SourceState| {
            std::fs::write(&source.path, content).unwrap();
            let mut reader = ToyAdapter.open(&source, state).unwrap();
            let batch = reader.next_batch(&ParseLimits::default()).unwrap();
            (batch.session.unwrap(), batch.next)
        };
        let start = "{\"user\":\"one\"}\n";
        let (session, state) = session_after(start, &SourceState::default());
        assert_eq!(session.native_session_id, "s1");
        assert_eq!((session.cwd, session.started_at), (None, Some(0)));

        // The details only appeared after the first read, and are not on a line read again.
        let middle = format!("{start}{{\"cwd\":\"/w\",\"user\":\"two\"}}\n");
        let (session, state) = session_after(&middle, &state);
        assert_eq!(session.cwd.as_deref(), Some("/w"));
        let more = format!("{middle}{{\"cwd\":\"/elsewhere\",\"user\":\"three\"}}\n");
        let (session, _) = session_after(&more, &state);
        assert_eq!(session.cwd.as_deref(), Some("/w"));
        assert_eq!(session.started_at, i64::try_from(middle.len()).ok());

        let late = format!("{}{middle}", start.repeat(MAX_HEAD_LINES));
        let (session, _) = session_after(&late, &SourceState::default());
        assert_eq!(session.cwd, None);
    }
}
