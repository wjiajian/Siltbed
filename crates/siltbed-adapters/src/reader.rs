//! Incremental reading of JSON Lines transcripts, shared by all vendors.
//!
//! A vendor implements [`LineParser`]; everything about resuming lives here. The rule behind it:
//! what a file yields depends only on its content, never on where earlier reads stopped.

use std::collections::{HashSet, VecDeque};
use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};

use serde_json::{Map, Value};
use siltbed_core::hash::Sha256Stream;
use siltbed_core::ingest::{
    IngestIssue, MAX_EVENT_KEY_LEN, NormalizedEvent, SourceCursor, ToolAction, is_valid_event_key,
    is_valid_issue_line_type, truncate_chars,
};
use siltbed_core::model::{AuthorKind, OriginKind, QuotedSpan, TranscriptRole};

use crate::text::{
    MAX_ACTION_TARGET_CHARS, MAX_EVENT_TEXT_BYTES, clamp_spans, shape_of_json, strip_memory_blocks,
    strip_memory_blocks_across, strip_memory_blocks_in_place, truncate_bytes,
};
use crate::{
    AdapterError, DiscoveredSource, MAX_BATCH_BYTES, MAX_BATCH_EVENTS, ParseBatch, ParseLimits,
    SessionMeta, SourceState, TranscriptReader,
};

/// Longest line parsed; longer ones are skipped without being held in memory.
pub(crate) const MAX_LINE_BYTES: usize = 16 * 1024 * 1024;
/// Decompressed bytes read from one compressed transcript before giving up on the rest.
const MAX_DECOMPRESSED_BYTES: u64 = 2 * 1024 * 1024 * 1024;
/// An action group is closed early at any of these bounds, so the cursor never waits far behind.
const MAX_GROUP_ACTIONS: usize = 100;
const MAX_GROUP_SPAN_BYTES: u64 = 8 * 1024 * 1024;
const MAX_GROUP_PROBLEM_LINES: usize = 100;
pub(crate) const MAX_ISSUES_PER_BATCH: usize = 200;
const BUFFER_BYTES: usize = 64 * 1024;
/// Lines shown to [`LineParser::begin`], and the bytes of complete lines after which no further
/// line is shown.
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
    /// The item's key violates length, character, or derived-suffix rules.
    pub const INVALID_KEY: Self = Self("invalid_key");
}

/// Turns the lines of one vendor's transcript into items.
pub(crate) trait LineParser: Send {
    /// Called on every open with the first complete lines of the file, one at a time, until it
    /// returns `false` or the head scan limits are reached. Overlong lines are skipped rather than
    /// passed truncated. The session's own details come from here, so that they do not depend on
    /// where reading resumes.
    fn begin(&mut self, line: &Line<'_>) -> bool;

    /// The vendor may still rewrite this line, so it is left alone while it is the last one.
    fn is_provisional(&self, _line: &Line<'_>) -> bool {
        false
    }

    /// Emit the items of one line. What is emitted may depend only on this line and on the first
    /// lines of the file. A bad line should be recognised before anything of it is emitted.
    fn line(&self, line: &Line<'_>, sink: &mut Sink) -> Result<(), BadLine>;

    /// What `begin` found out about the session. `native_session_id`, `started_at` and
    /// `last_event_at` are filled in by the reader.
    fn session(&self) -> SessionMeta;

    /// Source-wide metadata attached to every emitted event, including standalone action groups
    /// (for example Antigravity's `truncated = true`).
    fn source_meta(&self) -> Map<String, Value> {
        Map::new()
    }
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

/// Identity and position of one item. Constructed only via [`ItemRef::new`] and [`ItemRef::derived`]
/// so native keys are validated before expanding arrays or cloning identifiers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ItemRef {
    /// Vendor-stable key, identical in every copy of the item (forks, archives).
    key: String,
    native_event_id: Option<String>,
    ordinal: i64,
    occurred_at: Option<i64>,
}

impl ItemRef {
    /// Validate `native_id` (and optional `prefix`) before allocating or cloning.
    ///
    /// Rejects keys that fail `is_valid_event_key`, leave no room for `:actions`, or have a native
    /// identifier ending in a reserved derived suffix (`:actions` or `:<digits>`).
    pub fn new(
        prefix: Option<&str>,
        native_id: &str,
        keep_native_id: bool,
        ordinal: i64,
        occurred_at: Option<i64>,
    ) -> Result<Self, BadLine> {
        if !is_valid_event_key(native_id) || has_derived_suffix(native_id) {
            return Err(BadLine::INVALID_KEY);
        }
        let total_len = match prefix {
            Some(p) => {
                if !is_valid_event_key(p) {
                    return Err(BadLine::INVALID_KEY);
                }
                p.len().saturating_add(1).saturating_add(native_id.len())
            }
            None => native_id.len(),
        };
        if total_len.saturating_add(GROUP_KEY_SUFFIX.len()) > MAX_EVENT_KEY_LEN {
            return Err(BadLine::INVALID_KEY);
        }
        let key = match prefix {
            Some(p) => format!("{p}:{native_id}"),
            None => native_id.to_owned(),
        };
        Ok(Self {
            key,
            native_event_id: keep_native_id.then(|| native_id.to_owned()),
            ordinal,
            occurred_at,
        })
    }

    /// Derive a sub-item key `<key>:<n>`, verifying room for `:actions`.
    pub fn derived(&self, n: usize) -> Result<Self, BadLine> {
        let suffix_len = 1 + decimal_digits(n);
        if self
            .key
            .len()
            .saturating_add(suffix_len)
            .saturating_add(GROUP_KEY_SUFFIX.len())
            > MAX_EVENT_KEY_LEN
        {
            return Err(BadLine::INVALID_KEY);
        }
        Ok(Self {
            key: format!("{}:{n}", self.key),
            native_event_id: self.native_event_id.clone(),
            ordinal: self.ordinal,
            occurred_at: self.occurred_at,
        })
    }
}

fn has_derived_suffix(id: &str) -> bool {
    let Some((_, tail)) = id.rsplit_once(':') else {
        return false;
    };
    tail == "actions" || (!tail.is_empty() && tail.bytes().all(|b| b.is_ascii_digit()))
}

const fn decimal_digits(mut n: usize) -> usize {
    let mut digits = 1;
    while n >= 10 {
        n /= 10;
        digits += 1;
    }
    digits
}

/// A piece of conversation text.
pub(crate) struct TextItem {
    pub at: ItemRef,
    pub role: TranscriptRole,
    pub author: Author,
    pub text: String,
    /// Computes the parts that are not the author's own words, on the full text after memory
    /// blocks are stripped and before length truncation.
    pub quoted: fn(&str) -> Vec<QuotedSpan>,
    pub vendor_meta: Map<String, Value>,
}

/// What tells a line from others: how long it is, with its terminator, and its hash.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
struct LineMark {
    len: u64,
    hash: [u8; 32],
}

/// Where to continue: the first `item` items of the line at `offset` are done.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
struct Position {
    offset: u64,
    item: u64,
    /// The last line of which something is done: the one at `offset`, or the one before it if
    /// `item` is zero.
    last: LineMark,
}

impl Position {
    /// What has to be the same in a file to continue there. The length is not hashed because it
    /// is needed to find the line.
    fn fingerprint(&self, first: &LineMark) -> String {
        let mut lines = Sha256Stream::default();
        lines.update(&first.hash);
        lines.update(&self.last.hash);
        format!("{:016x}{}", self.last.len, lines.finish_hex())
    }
}

struct ActionGroup {
    start: Position,
    first: ItemRef,
    author: Author,
    /// Vendor call IDs, to match results that arrive on later lines.
    call_ids: Vec<Option<String>>,
    actions: Vec<ToolAction>,
    /// Text items that must not split this group (e.g. messages v1 rejected as bad lines);
    /// delivered atomically with the closing group event (§2.1).
    deferred: Vec<NormalizedEvent>,
    /// Problem lines encountered since this group opened; reaching [`MAX_GROUP_PROBLEM_LINES`]
    /// closes the group deterministically so bad lines cannot stall a reader.
    problem_lines: usize,
}

/// One or more events that must be delivered in the same batch because they share a single
/// resumable cursor boundary (`after`).
struct ReadyUnit {
    events: Vec<NormalizedEvent>,
    after: Position,
}

enum LineOp {
    Text {
        item: TextItem,
        closes_group: bool,
    },
    Action {
        at: ItemRef,
        author: Author,
        call_id: Option<String>,
        action: ToolAction,
    },
    ActionResult {
        call_id: String,
        ok: bool,
    },
    LastActionResult(bool),
    EndTurn,
    CountGroupProblem,
    UnknownType(String),
}

/// Collects the items of a transcript and assembles events from them.
pub(crate) struct Sink {
    provider: &'static str,
    session_id: String,
    parser_version: i64,
    author_rule_version: i64,
    source_meta: Map<String, Value>,
    /// Next item of the current line.
    here: Position,
    line_start: Position,
    line: LineMark,
    /// Buffered operations for the current line, committed only when parsing succeeds so
    /// cross-block memory stripping can inspect all text blocks together and bad lines emit
    /// nothing.
    line_ops: Vec<LineOp>,
    /// Whether the current line already emitted an issue (at most one per line).
    line_has_issue: bool,
    /// Whether the current line was a problem line (bad, unknown type, invalid key, or
    /// silently counted to preserve v1 group boundaries).
    line_had_problem: bool,
    /// Items of the current line below this number were emitted by an earlier read.
    skip_items: u64,
    group: Option<ActionGroup>,
    /// Finished atomic event units, each with the position that follows it.
    ready: VecDeque<ReadyUnit>,
    /// Total events currently queued in `ready`.
    ready_event_count: usize,
    issues: Vec<IngestIssue>,
    reported_types: HashSet<String>,
    earliest: Option<i64>,
    latest: Option<i64>,
}

impl Sink {
    /// Emit text. Assistant text takes along the actions that led up to it.
    pub fn text(&mut self, item: TextItem) {
        self.line_ops.push(LineOp::Text {
            item,
            closes_group: true,
        });
    }

    /// Emit text without closing an open action group: if a group is open, the event is staged
    /// inside it and delivered atomically when the group closes; otherwise it is delivered
    /// immediately (§2.1).
    pub fn text_keeping_group(&mut self, item: TextItem) {
        self.line_ops.push(LineOp::Text {
            item,
            closes_group: false,
        });
    }

    /// Count this line toward [`MAX_GROUP_PROBLEM_LINES`] without recording an issue, preserving
    /// v1 action-group boundaries for lines v1 rejected or flagged as unknown (§2.1).
    pub fn count_group_problem_line(&mut self) {
        self.line_ops.push(LineOp::CountGroupProblem);
    }

    /// Emit a tool call. `call_id` lets [`Sink::action_result`] find it again.
    pub fn action(
        &mut self,
        at: ItemRef,
        author: Author,
        call_id: Option<String>,
        action: ToolAction,
    ) {
        self.line_ops.push(LineOp::Action {
            at,
            author,
            call_id,
            action,
        });
    }

    /// Record the outcome of a call that is still waiting for its text; later ones are ignored.
    pub fn action_result(&mut self, call_id: &str, ok: bool) {
        self.line_ops.push(LineOp::ActionResult {
            call_id: call_id.to_owned(),
            ok,
        });
    }

    /// Record the outcome of the most recent call, for vendors that do not number them.
    pub fn last_action_result(&mut self, ok: bool) {
        self.line_ops.push(LineOp::LastActionResult(ok));
    }

    /// The agent stopped: actions still waiting for text become an event of their own.
    pub fn end_turn(&mut self) {
        self.line_ops.push(LineOp::EndTurn);
    }

    /// Report a record type the parser does not know, once per type per batch. Pass only the
    /// value of the field that names the type.
    pub fn unknown_type(&mut self, line_type: &str) {
        self.line_ops
            .push(LineOp::UnknownType(line_type.to_owned()));
    }

    /// Report an unknown content block inside a known message line as `<line_type>/<block_type>`.
    pub fn unknown_block(&mut self, line_type: &str, block_type: &str) {
        if line_type.is_empty() || block_type.is_empty() {
            self.line_ops.push(LineOp::UnknownType(String::new()));
        } else {
            self.line_ops
                .push(LineOp::UnknownType(format!("{line_type}/{block_type}")));
        }
    }

    fn push_ready(&mut self, events: Vec<NormalizedEvent>, after: Position) {
        if events.is_empty() {
            return;
        }
        self.ready_event_count = self.ready_event_count.saturating_add(events.len());
        self.ready.push_back(ReadyUnit { events, after });
    }

    fn pop_ready(&mut self) -> Option<ReadyUnit> {
        let unit = self.ready.pop_front()?;
        self.ready_event_count = self.ready_event_count.saturating_sub(unit.events.len());
        Some(unit)
    }

    fn apply_text(&mut self, mut item: TextItem, closes_group: bool) {
        self.saw_time(item.at.occurred_at);
        if !self.take_item(&item.at) {
            return;
        }
        if closes_group && item.role != TranscriptRole::Assistant {
            self.close_group(self.before_last_item());
        }
        if item.text.trim().is_empty() {
            return;
        }
        // Compute quoted spans on the full post-strip text before truncation so trailing wrapper
        // ambiguity is never hidden by the 1 MiB cut.
        let mut quoted_spans = (item.quoted)(&item.text);
        let mut vendor_meta = self.source_meta.clone();
        vendor_meta.extend(item.vendor_meta);
        if truncate_bytes(&mut item.text, MAX_EVENT_TEXT_BYTES) {
            vendor_meta.insert("text_truncated".into(), true.into());
            quoted_spans = clamp_spans(quoted_spans, item.text.chars().count());
        }
        if !closes_group {
            let event = NormalizedEvent {
                quoted_spans,
                text: item.text,
                role: item.role,
                actions: Vec::new(),
                vendor_meta: Value::Object(vendor_meta),
                ..self.event_shell(item.at, item.author)
            };
            if let Some(group) = &mut self.group {
                group.deferred.push(event);
                // Keep every atomic unit within MAX_BATCH_EVENTS even if one line emits many items.
                if group.deferred.len() >= MAX_BATCH_EVENTS - 1 {
                    self.close_group(self.here);
                }
            } else {
                self.push_ready(vec![event], self.here);
            }
            return;
        }
        let (actions, deferred) = self
            .group
            .take()
            .map_or_else(|| (Vec::new(), Vec::new()), |g| (g.actions, g.deferred));
        let event = NormalizedEvent {
            quoted_spans,
            text: item.text,
            role: item.role,
            actions,
            vendor_meta: Value::Object(vendor_meta),
            ..self.event_shell(item.at, item.author)
        };
        let mut events = Vec::with_capacity(deferred.len() + 1);
        events.extend(deferred);
        events.push(event);
        self.push_ready(events, self.here);
    }

    fn apply_action(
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
        let start = self.before_last_item();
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
            deferred: Vec::new(),
            problem_lines: 0,
        });
        group.call_ids.push(call_id);
        group.actions.push(action);
        if group.actions.len() >= MAX_GROUP_ACTIONS {
            self.close_group(self.here);
        }
    }

    fn apply_action_result(&mut self, call_id: &str, ok: bool) {
        if let Some(group) = &mut self.group {
            for (id, action) in group.call_ids.iter().zip(&mut group.actions) {
                if id.as_deref() == Some(call_id) {
                    action.ok = Some(ok);
                }
            }
        }
    }

    fn apply_last_action_result(&mut self, ok: bool) {
        if let Some(action) = self.group.as_mut().and_then(|g| g.actions.last_mut()) {
            action.ok = Some(ok);
        }
    }

    fn apply_unknown_type(&mut self, line_type: &str, line: &Line<'_>) {
        // Count toward the group's problem-line cap even when deduplicated.
        self.line_had_problem = true;
        if self.skip_items > 0 {
            return;
        }
        if !is_valid_issue_line_type(line_type) {
            self.unreadable(line.offset, "invalid_line_type", line.bytes.len());
            return;
        }
        if self.line_has_issue || !self.reported_types.insert(line_type.to_string()) {
            return;
        }
        let shape = shape_of_json(line.bytes);
        self.line_issue(
            format!("type:{line_type}"),
            "unknown_line_type",
            Some(line_type.to_string()),
            shape,
            line.bytes.len(),
        );
    }

    fn unreadable(&mut self, offset: u64, reason: &'static str, byte_len: usize) {
        self.line_had_problem = true;
        self.line_issue(format!("offset:{offset}"), reason, None, None, byte_len);
    }

    fn eof_problem(&mut self, offset: u64, reason: &'static str, byte_len: usize) {
        self.issues.push(IngestIssue {
            native_session_id: self.session_id.clone(),
            position: format!("offset:{offset}"),
            reason: reason.into(),
            line_type: None,
            shape: None,
            byte_len,
        });
    }

    fn line_issue(
        &mut self,
        position: String,
        reason: &'static str,
        line_type: Option<String>,
        shape: Option<String>,
        byte_len: usize,
    ) {
        if self.line_has_issue {
            return;
        }
        self.line_has_issue = true;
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
            role: TranscriptRole::Assistant,
            author_kind: author.kind,
            author_basis: author.basis.into(),
            author_rule_version: self.author_rule_version,
            origin_kind: author.origin,
            text: String::new(),
            quoted_spans: Vec::new(),
            t3_quoted_spans: Vec::new(),
            actions: Vec::new(),
            vendor_meta: Value::Object(self.source_meta.clone()),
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
        let mut events = Vec::with_capacity(1 + group.deferred.len());
        events.push(event);
        events.extend(group.deferred);
        self.push_ready(events, next);
    }

    /// Count one item; `false` if an earlier read already emitted it.
    fn take_item(&mut self, at: &ItemRef) -> bool {
        debug_assert!(
            is_valid_event_key(&at.key)
                && at.key.len() + GROUP_KEY_SUFFIX.len() <= MAX_EVENT_KEY_LEN
        );
        self.here.item += 1;
        self.here.last = self.line;
        self.here.item > self.skip_items
    }

    /// The position of the item that was counted last.
    fn before_last_item(&self) -> Position {
        if self.here.item > 1 {
            Position {
                item: self.here.item - 1,
                ..self.here
            }
        } else {
            self.line_start
        }
    }

    fn saw_time(&mut self, at: Option<i64>) {
        if let Some(at) = at {
            self.earliest = Some(self.earliest.map_or(at, |e| e.min(at)));
            self.latest = Some(self.latest.map_or(at, |l| l.max(at)));
        }
    }

    /// Close an open action group before a line that would push its span over
    /// [`MAX_GROUP_SPAN_BYTES`], as every overlong line does.
    fn close_group_before_line(&mut self, start: Position, raw_len: u64) {
        let end = start.offset.saturating_add(raw_len);
        if self
            .group
            .as_ref()
            .is_some_and(|g| end.saturating_sub(g.start.offset) > MAX_GROUP_SPAN_BYTES)
        {
            self.close_group(start);
        }
    }

    fn start_line(&mut self, start: Position, line: LineMark) {
        if self.here.offset != start.offset {
            self.skip_items = 0;
        }
        self.here = start;
        self.line_start = start;
        self.line = line;
        self.line_ops.clear();
        self.line_has_issue = false;
        self.line_had_problem = false;
    }

    fn has_unknown_type(&self) -> bool {
        self.line_ops
            .iter()
            .any(|op| matches!(op, LineOp::UnknownType(_)))
    }

    fn finish_line(&mut self, line: Option<&Line<'_>>, next: Position) {
        let mut ops = std::mem::take(&mut self.line_ops);
        let text_count = ops
            .iter()
            .filter(|op| matches!(op, LineOp::Text { .. }))
            .count();
        if text_count == 1 {
            for op in &mut ops {
                if let LineOp::Text { item, .. } = op {
                    strip_memory_blocks_in_place(&mut item.text);
                }
            }
        } else if text_count > 1 {
            let blocks: Vec<&str> = ops
                .iter()
                .filter_map(|op| match op {
                    LineOp::Text { item, .. } => Some(item.text.as_str()),
                    _ => None,
                })
                .collect();
            let mut stripped = strip_memory_blocks_across(&blocks).into_iter();
            for op in &mut ops {
                if let LineOp::Text { item, .. } = op
                    && let Some(text) = stripped.next()
                {
                    item.text = text;
                }
            }
        }

        for op in ops {
            match op {
                LineOp::Text { item, closes_group } => self.apply_text(item, closes_group),
                LineOp::Action {
                    at,
                    author,
                    call_id,
                    action,
                } => self.apply_action(at, author, call_id, action),
                LineOp::ActionResult { call_id, ok } => self.apply_action_result(&call_id, ok),
                LineOp::LastActionResult(ok) => self.apply_last_action_result(ok),
                LineOp::EndTurn => self.close_group(self.here),
                LineOp::CountGroupProblem => self.line_had_problem = true,
                LineOp::UnknownType(kind) => {
                    if let Some(line) = line {
                        self.apply_unknown_type(&kind, line);
                    }
                }
            }
        }

        if self.line_had_problem
            && let Some(group) = &mut self.group
        {
            group.problem_lines += 1;
            if group.problem_lines >= MAX_GROUP_PROBLEM_LINES {
                self.close_group(next);
            }
        }
    }

    /// Everything before this position has been emitted.
    fn done_up_to(&self, read_to: Position) -> Position {
        self.group.as_ref().map_or(read_to, |group| group.start)
    }
}

enum LineRead {
    Complete(LineMark),
    TooLong(LineMark),
    /// No further complete line, and why if the rest of the file cannot be read at all.
    End {
        problem: Option<&'static str>,
    },
}

/// What was read at `offset`. There are no `bytes` if the line is too long.
struct Fetched {
    offset: u64,
    read: LineRead,
    bytes: Vec<u8>,
}

/// Configurable byte-size stream bounds so tests can exercise multi-GiB limits cheaply.
#[derive(Debug, Clone, Copy)]
pub(crate) struct StreamBounds {
    pub line: usize,
    pub decompressed: u64,
    pub head: u64,
}

impl StreamBounds {
    pub const DEFAULT: Self = Self {
        line: MAX_LINE_BYTES,
        decompressed: MAX_DECOMPRESSED_BYTES,
        head: MAX_HEAD_BYTES,
    };
}

struct LineSource {
    input: BufReader<Box<dyn Read + Send>>,
    compressed: bool,
    offset: u64,
    bounds: StreamBounds,
}

impl LineSource {
    /// Read `file` from its beginning.
    fn new(mut file: File, compressed: bool, bounds: StreamBounds) -> Result<Self, AdapterError> {
        file.rewind()?;
        let input: Box<dyn Read + Send> = if compressed {
            // Read one byte past the cap so an exact-limit stream ends cleanly while any stream
            // exceeding the cap is reliably flagged as `transcript_too_large`.
            let cap = bounds.decompressed.saturating_add(1);
            Box::new(zstd::stream::read::Decoder::new(file)?.take(cap))
        } else {
            Box::new(file)
        };
        Ok(Self {
            input: BufReader::with_capacity(BUFFER_BYTES, input),
            compressed,
            offset: 0,
            bounds,
        })
    }

    /// Read `file` from `offset`, or return `None` if no line starts there.
    fn new_at(
        file: File,
        compressed: bool,
        offset: u64,
        bounds: StreamBounds,
    ) -> Result<Option<Self>, AdapterError> {
        let Some(before) = offset.checked_sub(1) else {
            return Self::new(file, compressed, bounds).map(Some);
        };
        let mut source = if compressed {
            let mut source = Self::new(file, compressed, bounds)?;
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
                bounds,
            }
        };
        let mut last = [0u8];
        if source.input.read_exact(&mut last).is_err() || last != *b"\n" {
            return Ok(None);
        }
        source.offset = offset;
        Ok(Some(source))
    }

    /// Unified EOF / cap classification for both normal lines and overlong-line skipping.
    fn end_read(&self, pending_bytes: u64) -> LineRead {
        let too_large =
            self.compressed && self.offset.saturating_add(pending_bytes) > self.bounds.decompressed;
        LineRead::End {
            problem: too_large.then_some("transcript_too_large"),
        }
    }

    /// Continue in `file`, whose first line is `first`, where `state` was left. `None` if it does
    /// not have the last line that was read there: files are appended to, but they may also be
    /// replaced or cut off.
    fn resume(
        file: File,
        compressed: bool,
        bounds: StreamBounds,
        state: &SourceState,
        first: &LineMark,
    ) -> Result<Option<(Self, Position, Option<Fetched>)>, AdapterError> {
        let SourceCursor { byte_offset, item } = state.cursor;
        let fingerprint = state.fingerprint.as_deref().unwrap_or("");
        let len = fingerprint.get(..16);
        let len = len.and_then(|hex| u64::from_str_radix(hex, 16).ok());
        let within = if item > 0 { Some(0) } else { len };
        let Some(start) = within.and_then(|len| byte_offset.checked_sub(len)) else {
            return Ok(None);
        };
        let Some(mut source) = Self::new_at(file, compressed, start, bounds)? else {
            return Ok(None);
        };
        let mut at = Position {
            offset: byte_offset,
            item,
            last: LineMark::default(),
        };
        let mut unfinished = None;
        if byte_offset > 0 || item > 0 {
            let line = source.fetch()?;
            let (LineRead::Complete(mark) | LineRead::TooLong(mark)) = line.read else {
                return Ok(None);
            };
            at.last = mark;
            unfinished = (item > 0).then_some(line);
        }
        let is_same = at.fingerprint(first) == fingerprint;
        Ok(is_same.then_some((source, at, unfinished)))
    }

    fn fetch(&mut self) -> Result<Fetched, AdapterError> {
        self.fetch_into(Vec::new())
    }

    fn fetch_into(&mut self, mut bytes: Vec<u8>) -> Result<Fetched, AdapterError> {
        let offset = self.offset;
        let read = self.next_line(&mut bytes)?;
        Ok(Fetched {
            offset,
            read,
            bytes,
        })
    }

    /// Read the next line into `buf`, without its terminator, unless it is too long.
    fn next_line(&mut self, buf: &mut Vec<u8>) -> Result<LineRead, AdapterError> {
        let mut hasher = Sha256Stream::default();
        buf.clear();
        let limit = self.bounds.line.saturating_add(1);
        let mut len = 0usize;
        while len < limit {
            let chunk = match self.input.fill_buf() {
                Ok(chunk) => chunk,
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) => return self.broken(err),
            };
            if chunk.is_empty() {
                break;
            }
            let max_take = (limit - len).min(chunk.len());
            let slice = &chunk[..max_take];
            let newline = slice.iter().position(|&b| b == b'\n');
            let take = newline.map_or(max_take, |at| at + 1);
            let needed = buf.len() + take;
            if needed > buf.capacity() {
                let target = needed.next_power_of_two().min(limit);
                buf.reserve_exact(target - buf.len());
            }
            buf.extend_from_slice(&slice[..take]);
            self.input.consume(take);
            len += take;
            if newline.is_some() {
                break;
            }
        }
        let len = len as u64;
        let limit = limit as u64;
        if self.compressed && self.offset.saturating_add(len) > self.bounds.decompressed {
            return Ok(self.end_read(len));
        }
        if buf.last() == Some(&b'\n') {
            buf.pop();
            hasher.update(buf);
            self.offset += len;
            let hash = hasher.finish();
            return Ok(LineRead::Complete(LineMark { len, hash }));
        }
        if len < limit {
            return Ok(self.end_read(len));
        }
        hasher.update(buf);
        buf.clear();
        let mut total = len;
        loop {
            let chunk = match self.input.fill_buf() {
                Ok(chunk) => chunk,
                Err(err) => return self.broken(err),
            };
            if chunk.is_empty() {
                return Ok(self.end_read(total));
            }
            let newline = chunk.iter().position(|&b| b == b'\n');
            let used = newline.map_or(chunk.len(), |at| at + 1);
            let next_total = total.saturating_add(used as u64);
            if self.compressed && self.offset.saturating_add(next_total) > self.bounds.decompressed
            {
                return Ok(self.end_read(next_total));
            }
            hasher.update(&chunk[..newline.unwrap_or(chunk.len())]);
            self.input.consume(used);
            total = next_total;
            if newline.is_some() {
                self.offset += total;
                let hash = hasher.finish();
                return Ok(LineRead::TooLong(LineMark { len: total, hash }));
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

enum Step {
    Consumed(u64),
    BudgetStop,
    End,
}

/// A transcript opened for incremental reading.
pub(crate) struct JsonlReader<P> {
    parser: P,
    /// Absent once the end was reached. What was read past the last complete line is lost, so
    /// the file has to be opened again to continue.
    source: Option<LineSource>,
    /// Absent if the file has no complete line.
    first: Option<LineMark>,
    sink: Sink,
    /// Everything before it was returned.
    at: Position,
    restarted: bool,
    /// Lines read ahead of time.
    ahead: VecDeque<Fetched>,
    /// Reusable line buffer to avoid repeated multi-MiB realloc churn across lines.
    spare_buf: Vec<u8>,
    /// The first line not handed to the parser yet.
    read_to: Position,
}

impl<P: LineParser> JsonlReader<P> {
    /// Open a reader over an already-verified file handle so all passes share one inode.
    pub fn open(
        file: File,
        source: &DiscoveredSource,
        session_id: String,
        versions: Versions,
        parser: P,
        state: &SourceState,
    ) -> Result<Self, AdapterError> {
        Self::open_with_bounds(
            file,
            source,
            session_id,
            versions,
            parser,
            state,
            StreamBounds::DEFAULT,
        )
    }

    pub(crate) fn open_with_bounds(
        file: File,
        source: &DiscoveredSource,
        session_id: String,
        versions: Versions,
        parser: P,
        state: &SourceState,
        bounds: StreamBounds,
    ) -> Result<Self, AdapterError> {
        let compressed = source.path.extension().is_some_and(|ext| ext == "zst");
        let mut first = Vec::new();
        let mut head = LineSource::new(file.try_clone()?, compressed, bounds)?;
        let first_read = head.next_line(&mut first)?;
        let source_meta = parser.source_meta();
        let mut reader = Self {
            sink: Sink {
                provider: source.provider,
                session_id,
                parser_version: versions.parser,
                author_rule_version: versions.author_rules,
                source_meta,
                here: Position::default(),
                line_start: Position::default(),
                line: LineMark::default(),
                line_ops: Vec::new(),
                line_has_issue: false,
                line_had_problem: false,
                skip_items: 0,
                group: None,
                ready: VecDeque::new(),
                ready_event_count: 0,
                issues: Vec::new(),
                reported_types: HashSet::new(),
                earliest: None,
                latest: None,
            },
            source: None,
            first: None,
            at: Position::default(),
            restarted: false,
            ahead: VecDeque::new(),
            spare_buf: Vec::new(),
            read_to: Position::default(),
            parser,
        };
        let first_mark = match first_read {
            LineRead::Complete(mark) | LineRead::TooLong(mark) => mark,
            LineRead::End { problem } => {
                // What was read before is gone. If the state were kept, it would hide what is
                // written there next.
                reader.restarted = *state != SourceState::default();
                if let Some(reason) = problem {
                    reader.sink.eof_problem(0, reason, first.len());
                }
                return Ok(reader);
            }
        };
        reader.first = Some(first_mark);
        let mut read = first_read;
        let mut offset = 0u64;
        let mut line = first;
        for seen in 0..MAX_HEAD_LINES {
            if offset >= bounds.head {
                break;
            }
            match read {
                LineRead::Complete(_) => {
                    if !reader.parser.begin(&Line {
                        bytes: &line,
                        offset,
                    }) {
                        break;
                    }
                }
                LineRead::TooLong(_) => {}
                LineRead::End { .. } => break,
            }
            if seen + 1 == MAX_HEAD_LINES || head.offset >= bounds.head {
                break;
            }
            offset = head.offset;
            read = head.next_line(&mut line)?;
        }
        line.clear();
        reader.spare_buf = line;

        let resumed =
            LineSource::resume(file.try_clone()?, compressed, bounds, state, &first_mark)?;
        if let Some((source, at, unfinished)) = resumed {
            reader.source = Some(source);
            reader.sink.here.offset = at.offset;
            reader.sink.skip_items = at.item;
            reader.read_to = Position { item: 0, ..at };
            reader.at = at;
            reader.ahead.extend(unfinished);
        } else {
            reader.source = Some(LineSource::new(file, compressed, bounds)?);
            reader.restarted = *state != SourceState::default();
        }
        Ok(reader)
    }
}

impl<P: LineParser> JsonlReader<P> {
    fn recycle_buf(&mut self, mut bytes: Vec<u8>) {
        bytes.clear();
        if bytes.capacity() > self.spare_buf.capacity() {
            self.spare_buf = bytes;
        }
    }

    fn fetch(&mut self) -> Result<Fetched, AdapterError> {
        if let Some(line) = self.ahead.pop_front() {
            return Ok(line);
        }
        let Some(source) = &mut self.source else {
            return Ok(Fetched {
                offset: self.read_to.offset,
                read: LineRead::End { problem: None },
                bytes: Vec::new(),
            });
        };
        let buf = std::mem::take(&mut self.spare_buf);
        let line = source.fetch_into(buf)?;
        if matches!(line.read, LineRead::End { .. }) {
            self.source = None;
        }
        Ok(line)
    }

    /// Where the next batch starts, for a reader that is opened then.
    fn state(&self) -> SourceState {
        let Some(first) = &self.first else {
            return SourceState::default();
        };
        SourceState {
            cursor: SourceCursor {
                byte_offset: self.at.offset,
                item: self.at.item,
            },
            fingerprint: Some(self.at.fingerprint(first)),
        }
    }

    fn would_advance(&self, batch_start: Position) -> bool {
        !self.sink.ready.is_empty() || self.sink.done_up_to(self.read_to) > batch_start
    }

    fn should_stop_for_budget(
        &self,
        batch_start: Position,
        read_bytes: u64,
        raw_len: u64,
        max_bytes: u64,
        max_events: usize,
    ) -> bool {
        let over_budget = read_bytes.saturating_add(raw_len) > max_bytes
            || self.sink.issues.len() >= MAX_ISSUES_PER_BATCH
            || self.sink.ready_event_count >= max_events;
        over_budget && self.would_advance(batch_start)
    }

    /// Unified EOF handling for normal EOF and EOF discovered while peeking past a provisional
    /// line. Returns `None` when the issue budget forces deferring `problem` to the next batch.
    fn finish_eof(
        &mut self,
        offset: u64,
        problem: Option<&'static str>,
        byte_len: usize,
        batch_start: Position,
    ) -> Option<Step> {
        if problem.is_some()
            && self.sink.issues.len() >= MAX_ISSUES_PER_BATCH
            && self.would_advance(batch_start)
        {
            return None;
        }
        if let Some(reason) = problem {
            self.sink.eof_problem(offset, reason, byte_len);
        }
        Some(Step::End)
    }

    /// Process at most one line, respecting batch budgets whenever stopping makes forward progress.
    fn step(
        &mut self,
        batch_start: Position,
        read_bytes: u64,
        max_bytes: u64,
        max_events: usize,
    ) -> Result<Step, AdapterError> {
        let line = self.fetch()?;
        let (mark, is_complete) = match line.read {
            LineRead::Complete(mark) => (mark, true),
            LineRead::TooLong(mark) => (mark, false),
            LineRead::End { problem } => {
                let step = self.finish_eof(line.offset, problem, line.bytes.len(), batch_start);
                if step.is_none() {
                    self.ahead.push_front(line);
                } else {
                    self.recycle_buf(line.bytes);
                }
                return Ok(step.unwrap_or(Step::BudgetStop));
            }
        };

        let complete = is_complete.then_some(Line {
            bytes: &line.bytes,
            offset: line.offset,
        });
        if complete
            .as_ref()
            .is_some_and(|line| self.parser.is_provisional(line))
        {
            let following = self.fetch()?;
            if let LineRead::End { problem } = following.read {
                let byte_len = following.bytes.len();
                let step = self.finish_eof(following.offset, problem, byte_len, batch_start);
                if step.is_none() {
                    self.ahead.push_front(following);
                }
                self.ahead.push_front(line);
                return Ok(step.unwrap_or(Step::BudgetStop));
            }
            self.ahead.push_front(following);
        }

        let start = self.read_to;
        self.sink.close_group_before_line(start, mark.len);
        if self.should_stop_for_budget(batch_start, read_bytes, mark.len, max_bytes, max_events) {
            self.ahead.push_front(line);
            return Ok(Step::BudgetStop);
        }

        self.sink.start_line(start, mark);
        let next = Position {
            offset: start.offset.saturating_add(mark.len),
            item: 0,
            last: mark,
        };
        let outcome = match &complete {
            None => Err(BadLine("line_too_long")),
            Some(line) if line.bytes.trim_ascii().is_empty() => Ok(false),
            Some(line) => self
                .parser
                .line(line, &mut self.sink)
                .map(|()| self.sink.has_unknown_type()),
        };
        match outcome {
            Ok(true) => {
                self.sink.finish_line(complete.as_ref(), next);
                self.recycle_buf(line.bytes);
            }
            Ok(false) => {
                self.recycle_buf(line.bytes);
                self.sink.finish_line(None, next);
            }
            Err(BadLine(reason)) => {
                self.recycle_buf(line.bytes);
                self.sink.line_ops.clear();
                let byte_len = usize::try_from(mark.len - 1).unwrap_or(usize::MAX);
                self.sink.unreadable(start.offset, reason, byte_len);
                self.sink.finish_line(None, next);
            }
        }
        self.read_to = next;
        Ok(Step::Consumed(mark.len))
    }
}

impl<P: LineParser> TranscriptReader for JsonlReader<P> {
    fn next_batch(&mut self, limits: &ParseLimits) -> Result<ParseBatch, AdapterError> {
        let max_events = limits.max_events.clamp(1, MAX_BATCH_EVENTS);
        let max_bytes = limits.max_bytes.clamp(1, MAX_BATCH_BYTES);
        let batch_start = self.at;
        let mut read = 0u64;
        let mut at_end = false;
        while !at_end && self.sink.ready_event_count < max_events {
            match self.step(batch_start, read, max_bytes, max_events)? {
                Step::Consumed(len) => read = read.saturating_add(len),
                Step::BudgetStop => break,
                Step::End => at_end = true,
            }
        }

        let mut events = Vec::with_capacity(self.sink.ready_event_count.min(MAX_BATCH_EVENTS));
        let mut next = None;
        while let Some(front) = self.sink.ready.front() {
            if !events.is_empty() && events.len() + front.events.len() > max_events {
                break;
            }
            if let Some(unit) = self.sink.pop_ready() {
                events.extend(unit.events);
                next = Some(unit.after);
            }
        }
        self.at = match next {
            Some(after) if !self.sink.ready.is_empty() => after,
            _ => self.sink.done_up_to(self.read_to).max(batch_start),
        };

        let issues = std::mem::take(&mut self.sink.issues);
        // Deduplicate unknown types within each batch only so memory stays bounded regardless of
        // how many distinct unknown types appear in a large file (§3.12).
        self.sink.reported_types.clear();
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
            next: self.state(),
            restarted: self.restarted,
            at_end: at_end && self.sink.ready.is_empty(),
        })
    }
}

#[cfg(test)]
mod tests {
    use std::fmt::Write as _;
    use std::io::Write as _;
    use std::path::Path;

    use super::*;
    use crate::scan::open_regular_file;
    use crate::testkit::{assert_interruptions_change_nothing, read_all, read_from, source_at};
    use crate::{Discovery, TranscriptAdapter, VendorHomes};

    /// A made-up format: one key per line says what the line is.
    struct Toy {
        cwd: Option<String>,
    }

    impl LineParser for Toy {
        fn begin(&mut self, line: &Line<'_>) -> bool {
            let line: Value = serde_json::from_slice(line.bytes).unwrap_or_default();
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
            let at = |n: usize| -> Result<ItemRef, BadLine> {
                ItemRef::new(
                    None,
                    &format!("L{}.{n}", line.offset),
                    false,
                    ordinal,
                    Some(ordinal),
                )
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
                            sink.action(at(100 * n + m)?, agent, Some(id.into()), action);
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
                    "side" => {
                        sink.count_group_problem_line();
                        sink.text_keeping_group(TextItem {
                            at: at(n)?,
                            role: TranscriptRole::User,
                            author: agent,
                            text: value.as_str().unwrap().into(),
                            quoted: |_| Vec::new(),
                            vendor_meta: Map::new(),
                        });
                        continue;
                    }
                    "silent_problem" => {
                        sink.count_group_problem_line();
                        continue;
                    }
                    "cwd" => continue,
                    "broken" => return Err(BadLine::UNEXPECTED_SHAPE),
                    other => {
                        sink.unknown_type(other);
                        continue;
                    }
                };
                sink.text(TextItem {
                    at: at(n)?,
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

        fn versions(&self, _source: &DiscoveredSource) -> crate::AdapterVersions {
            crate::AdapterVersions {
                parser: 1,
                author_rule: 1,
            }
        }

        fn open(
            &self,
            source: &DiscoveredSource,
            state: &SourceState,
        ) -> Result<Box<dyn TranscriptReader>, AdapterError> {
            let file = open_regular_file(&source.root, &source.path)?;
            let versions = Versions {
                parser: 1,
                author_rules: 1,
            };
            let toy = Toy { cwd: None };
            Ok(Box::new(JsonlReader::open(
                file,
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

            // Fresh file with an incomplete first line is normal append, not shortening.
            let mut fresh = ToyAdapter.open(&source, &SourceState::default()).unwrap();
            let fresh_batch = fresh.next_batch(&ParseLimits::default()).unwrap();
            assert!(fresh_batch.at_end);
            assert!(!fresh_batch.restarted);
            assert_eq!(
                (fresh_batch.session, fresh_batch.next),
                (None, SourceState::default())
            );

            // Previously read file shortened before a complete first line immediately invalidates
            // the old cursor and fingerprint and signals `restarted`.
            for earlier in [
                SourceState {
                    cursor: SourceCursor {
                        byte_offset: 30,
                        item: 0,
                    },
                    fingerprint: Some("0".repeat(64)),
                },
                SourceState {
                    cursor: SourceCursor::default(),
                    fingerprint: Some("0".repeat(64)),
                },
            ] {
                let mut reader = ToyAdapter.open(&source, &earlier).unwrap();
                let batch = reader.next_batch(&ParseLimits::default()).unwrap();
                assert!(batch.at_end);
                assert!(batch.restarted, "content={content:?}");
                assert_eq!((batch.session, batch.next), (None, SourceState::default()));
            }
        }
    }

    #[test]
    fn a_changed_first_line_is_reported_even_if_nothing_was_read_past_it() {
        let dir = tempfile::tempdir().unwrap();
        let source = source_at("toy", &dir.path().join("t.jsonl"));
        std::fs::write(&source.path, "{\"calls\":[\"a\"]}\n").unwrap();
        // The group is still open, so the cursor stays on the first line.
        let read = |state: &SourceState| {
            let mut reader = ToyAdapter.open(&source, state).unwrap();
            reader.next_batch(&ParseLimits::default()).unwrap()
        };
        let first = read(&SourceState::default());
        assert_eq!(first.next.cursor, SourceCursor::default());
        assert!(first.next.fingerprint.is_some());
        assert!(!read(&first.next).restarted);

        std::fs::write(&source.path, "{\"calls\":[\"b\"]}\n").unwrap();
        assert!(read(&first.next).restarted);
    }

    #[test]
    fn a_bad_line_emits_nothing_of_what_was_read_before_the_fault() {
        let dir = tempfile::tempdir().unwrap();
        let source = source_at("toy", &dir.path().join("t.jsonl"));
        let content = concat!(
            "{\"calls\":[\"a\"]}\n",
            "{\"agent\":\"half\",\"broken\":1}\n",
            "{\"agent\":\"whole\"}\n",
        );
        std::fs::write(&source.path, content).unwrap();
        let read = read_all(&ToyAdapter, &source);
        assert_eq!(read.events.len(), 1);
        assert_eq!(read.events[0].text, "whole");
        assert_eq!(read.events[0].actions.len(), 1);
        let reasons: Vec<&str> = read.issues.iter().map(|i| i.reason.as_str()).collect();
        assert_eq!(reasons, ["unexpected_shape"]);
    }

    #[test]
    fn shortened_plain_and_compressed_files_read_equal_length_rewrites() {
        let line1 = "{\"cwd\":\"/w\"}\n";
        let initial = format!("{line1}{{\"user\":\"one\"}}\n");
        let rewritten = format!("{line1}{{\"user\":\"two\"}}\n");
        assert_eq!(initial.len(), rewritten.len());

        let half_first = &line1[..line1.len() / 2];
        let after_first = line1;

        for compressed in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let name = if compressed { "t.jsonl.zst" } else { "t.jsonl" };
            let path = dir.path().join(name);
            let source = source_at("toy", &path);
            let write_data = |raw: &[u8]| {
                if compressed {
                    compress(&path, raw);
                } else {
                    std::fs::write(&path, raw).unwrap();
                }
            };

            for (label, shortened) in [
                ("emptied", b"".as_slice()),
                ("partial_first_line", half_first.as_bytes()),
                ("after_first_line", after_first.as_bytes()),
            ] {
                write_data(initial.as_bytes());
                let first = read_all(&ToyAdapter, &source);
                assert_eq!(first.events.len(), 1);
                assert_eq!(first.events[0].text, "one");

                // Shorten the file, read with the saved state, and persist the returned state.
                write_data(shortened);
                let mut short_reader = ToyAdapter.open(&source, &first.state).unwrap();
                let short_batch = short_reader.next_batch(&ParseLimits::default()).unwrap();
                assert!(
                    short_batch.restarted,
                    "compressed={compressed} case={label}"
                );
                assert!(short_batch.at_end);
                if label == "after_first_line" {
                    assert_eq!(short_batch.next.cursor.byte_offset, line1.len() as u64);
                } else {
                    assert_eq!(
                        short_batch.next,
                        SourceState::default(),
                        "compressed={compressed} case={label}"
                    );
                }

                // Rewrite the same first line plus equal-length new content and resume.
                write_data(rewritten.as_bytes());
                let resumed = read_from(
                    &ToyAdapter,
                    &source,
                    &short_batch.next,
                    &ParseLimits::default(),
                    false,
                );
                assert_eq!(
                    resumed.events.len(),
                    1,
                    "compressed={compressed} case={label}"
                );
                assert_eq!(
                    resumed.events[0].text, "two",
                    "compressed={compressed} case={label}"
                );
            }

            // Normal append: incomplete second line on an existing file does not set `restarted`.
            write_data(initial.as_bytes());
            let first = read_all(&ToyAdapter, &source);
            let appended_partial = format!("{initial}{{\"user\":");
            write_data(appended_partial.as_bytes());
            let mut reader = ToyAdapter.open(&source, &first.state).unwrap();
            let batch = reader.next_batch(&ParseLimits::default()).unwrap();
            assert!(!batch.restarted, "compressed={compressed}");
            assert_eq!(batch.next, first.state);
        }

        // Also test a truncated zstd stream cut mid-header after a complete prior read.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("trunc.jsonl.zst");
        let source = source_at("toy", &path);
        let bytes = compress(&path, initial.as_bytes());
        let first = read_all(&ToyAdapter, &source);
        std::fs::write(&path, &bytes[..5]).unwrap();
        let mut reader = ToyAdapter.open(&source, &first.state).unwrap();
        let batch = reader.next_batch(&ParseLimits::default()).unwrap();
        assert!(batch.restarted);
        assert_eq!(batch.next, SourceState::default());
        assert_eq!(batch.issues.len(), 1);
        assert_eq!(batch.issues[0].reason, "zstd_truncated");
    }

    /// Neither the length of a file nor its first line tells whether what was read is still there.
    #[test]
    fn a_file_without_the_last_line_that_was_read_is_read_from_the_start() {
        let head = "{\"cwd\":\"/w\"}\n";
        let two = format!("{head}{{\"agent\":\"one\",\"running\":\"two\"}}\n");
        let more = format!("{two}{{\"user\":\"more\"}}\n");
        let dir = tempfile::tempdir().unwrap();
        for (name, is_compressed) in [("t.jsonl", false), ("t.jsonl.zst", true)] {
            let source = source_at("toy", &dir.path().join(name));
            let write = |content: &str| {
                if is_compressed {
                    compress(&source.path, content.as_bytes());
                } else {
                    std::fs::write(&source.path, content).unwrap();
                }
            };
            let one_by_one = ParseLimits {
                max_events: 1,
                ..ParseLimits::default()
            };
            let next = |state: &SourceState| {
                let mut reader = ToyAdapter.open(&source, state).unwrap();
                let batch = reader.next_batch(&one_by_one).unwrap();
                let texts: Vec<String> = batch.events.into_iter().map(|e| e.text).collect();
                (batch.restarted, texts, batch.next)
            };
            write(&two);
            let (_, texts, within) = next(&SourceState::default());
            assert_eq!(texts, ["one"], "{name}");
            let at = |byte_offset: usize, item| SourceCursor {
                byte_offset: byte_offset as u64,
                item,
            };
            assert_eq!(within.cursor, at(head.len(), 1));
            let (restarted, texts, after) = next(&within);
            assert_eq!((restarted, texts), (false, vec!["two".to_string()]));
            assert_eq!(after.cursor, at(two.len(), 0));

            // The end of the line that the state is about is gone, or all of it.
            for shorter in [head.len(), head.len() + 1, two.len() - 1] {
                write(&two[..shorter]);
                for state in [&within, &after] {
                    let (restarted, texts, rest) = next(state);
                    assert_eq!((restarted, texts.len()), (true, 0), "{name} {shorter}");
                    assert_eq!(rest.cursor, at(head.len(), 0), "{name} {shorter}");
                    write(&two.replace("one", "new"));
                    assert_eq!(next(&rest).1, ["new"], "{name} {shorter}");
                    write(&two[..shorter]);
                }
            }

            // Another line of the same length is in its place.
            write(&more.replace("two", "TWO"));
            for state in [&within, &after] {
                let (restarted, texts, _) = next(state);
                assert_eq!(
                    (restarted, texts),
                    (true, vec!["one".to_string()]),
                    "{name}"
                );
            }

            write(&more);
            assert_eq!(next(&within).1, ["two"], "{name}");
            let (restarted, texts, _) = next(&after);
            assert_eq!(
                (restarted, texts),
                (false, vec!["more".to_string()]),
                "{name}"
            );

            // The last line has become the end of a longer one.
            let (_, _, done) = next(&after);
            write(&more.replace("}\n{\"user\"", "} {\"user\""));
            assert!(next(&done).0, "{name}");
        }
    }

    #[test]
    fn unknown_types_are_deduplicated_per_batch_and_cleared_between_batches() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("unknowns.jsonl");
        let source = source_at("toy", &path);
        // Batch 1 (max_events=1): two lines of `mystery` + one user event -> 1 `type:mystery`.
        // Batch 2 (max_events=1): another `mystery` + one user event -> reported again because
        // `reported_types` clears between batches.
        let content = concat!(
            "{\"mystery\":1}\n",
            "{\"mystery\":2}\n",
            "{\"user\":\"u1\"}\n",
            "{\"mystery\":3}\n",
            "{\"mystery\":4}\n",
            "{\"user\":\"u2\"}\n",
        );
        std::fs::write(&path, content).unwrap();
        let mut reader = ToyAdapter.open(&source, &SourceState::default()).unwrap();
        let limits = ParseLimits {
            max_events: 1,
            ..ParseLimits::default()
        };
        let b1 = reader.next_batch(&limits).unwrap();
        assert_eq!(b1.events.len(), 1);
        assert_eq!(b1.issues.len(), 1);
        assert_eq!(b1.issues[0].position, "type:mystery");

        let b2 = reader.next_batch(&limits).unwrap();
        assert_eq!(b2.events.len(), 1);
        assert_eq!(b2.issues.len(), 1);
        assert_eq!(b2.issues[0].position, "type:mystery");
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
        for max_bytes in [1, 2, 25 * 1024 * 1024] {
            let limits = ParseLimits {
                max_bytes,
                ..ParseLimits::default()
            };
            let read = read_from(&ToyAdapter, &source, &SourceState::default(), &limits, true);
            let sizes: Vec<usize> = read.events.iter().map(|e| e.actions.len()).collect();
            assert_eq!(sizes, [1, 1, 0], "max_bytes={max_bytes}");
        }
    }

    #[test]
    fn a_group_never_spans_more_than_its_limit() {
        let calls = "{\"calls\":[\"a\"]}\n";
        let end = "{\"agent\":\"end\"}\n";
        let limit = usize::try_from(MAX_GROUP_SPAN_BYTES).unwrap();
        for (over, sizes) in [(0, vec![1]), (1, vec![1, 0])] {
            // The filler starts well within the limit; where it ends is what counts.
            let filler_len = limit - calls.len() - end.len() + over;
            let filler = format!("{{\"other\":\"{}\"}}\n", "x".repeat(filler_len - 13));
            assert_eq!(filler.len(), filler_len);
            let read = read_str(&format!("{calls}{filler}{end}"));
            let actions: Vec<usize> = read.events.iter().map(|e| e.actions.len()).collect();
            assert_eq!(actions, sizes, "over={over}");
        }
    }

    #[test]
    fn action_group_closes_at_exact_100_actions_for_eof_text_and_late_results() {
        let calls = |n: usize| {
            let ids: Vec<String> = (0..n).map(|i| format!("\"c{i}\"")).collect();
            format!("{{\"calls\":[{}]}}\n", ids.join(","))
        };

        // 99 actions + EOF -> stays unclosed.
        let r99_eof = read_str(&calls(99));
        assert_eq!(r99_eof.events, []);
        assert_eq!(r99_eof.state.cursor.byte_offset, 0);

        // 99 actions + result + text -> merged into the text event with result recorded.
        let r99_txt = read_str(&format!(
            "{}{{\"ok\":\"c0\"}}\n{{\"agent\":\"hi\"}}\n",
            calls(99)
        ));
        assert_eq!(r99_txt.events.len(), 1);
        assert_eq!(r99_txt.events[0].text, "hi");
        assert_eq!(r99_txt.events[0].actions.len(), 99);
        assert_eq!(r99_txt.events[0].actions[0].ok, Some(true));

        // 100 actions + EOF -> closes immediately as standalone action event, cursor at EOF.
        let line100 = calls(100);
        let r100_eof = read_str(&line100);
        assert_eq!(r100_eof.events.len(), 1);
        assert_eq!(r100_eof.events[0].dedupe_key, "L0.0:actions");
        assert_eq!(r100_eof.events[0].text, "");
        assert_eq!(r100_eof.events[0].actions.len(), 100);
        assert_eq!(r100_eof.state.cursor.byte_offset, line100.len() as u64);

        // 100 actions + late result + assistant text -> text is standalone, late result ignored.
        let r100_txt = read_str(&format!(
            "{line100}{{\"ok\":\"c0\"}}\n{{\"agent\":\"separate\"}}\n"
        ));
        assert_eq!(r100_txt.events.len(), 2);
        assert_eq!(r100_txt.events[0].actions.len(), 100);
        assert_eq!(r100_txt.events[0].actions[0].ok, None);
        assert_eq!(r100_txt.events[1].text, "separate");
        assert_eq!(r100_txt.events[1].actions, []);

        // 101 actions + EOF -> first 100 emitted, 101st waits at item 100.
        let r101_eof = read_str(&calls(101));
        assert_eq!(r101_eof.events.len(), 1);
        assert_eq!(r101_eof.events[0].actions.len(), 100);
        assert_eq!(r101_eof.state.cursor.byte_offset, 0);
        assert_eq!(r101_eof.state.cursor.item, 100);

        // 101 actions + late result for c0 (ignored) + result for c100 (kept) + text.
        let r101_txt = read_str(&format!(
            "{}{{\"ok\":\"c0\"}}\n{{\"ok\":\"c100\"}}\n{{\"agent\":\"tail\"}}\n",
            calls(101)
        ));
        assert_eq!(r101_txt.events.len(), 2);
        assert_eq!(r101_txt.events[0].actions.len(), 100);
        assert_eq!(r101_txt.events[0].actions[0].ok, None);
        assert_eq!(r101_txt.events[1].text, "tail");
        assert_eq!(r101_txt.events[1].actions.len(), 1);
        assert_eq!(r101_txt.events[1].actions[0].ok, Some(true));
    }

    #[test]
    fn action_group_closes_after_100_problem_lines_and_never_stalls_on_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bad.jsonl");
        let source = source_at("toy", &path);

        for bad_count in [200usize, 1_000] {
            let mut content = String::from("{\"calls\":[\"a\"]}\n");
            for _ in 0..bad_count {
                content.push_str("not json\n");
            }
            content.push_str("{\"agent\":\"recovered\"}\n");
            std::fs::write(&path, &content).unwrap();

            let whole = read_from(
                &ToyAdapter,
                &source,
                &SourceState::default(),
                &ParseLimits::default(),
                false,
            );
            let reopened = read_from(
                &ToyAdapter,
                &source,
                &SourceState::default(),
                &ParseLimits::default(),
                true,
            );
            assert_eq!(reopened.events, whole.events, "bad_count={bad_count}");
            assert_eq!(reopened.state, whole.state, "bad_count={bad_count}");
            assert_eq!(whole.events.len(), 2, "bad_count={bad_count}");
            assert_eq!(whole.events[0].dedupe_key, "L0.0:actions");
            assert_eq!(whole.events[0].actions.len(), 1);
            assert_eq!(whole.events[1].text, "recovered");
            assert_eq!(whole.events[1].actions, []);
            assert_eq!(whole.issues.len(), bad_count);
        }

        // 300 lines of the same unknown type: only 1 issue emitted, yet still closes at 100 lines.
        let mut unk = String::from("{\"calls\":[\"a\"]}\n");
        for _ in 0..300 {
            unk.push_str("{\"mystery\":1}\n");
        }
        unk.push_str("{\"agent\":\"after_unknown\"}\n");
        std::fs::write(&path, &unk).unwrap();
        let whole = read_from(
            &ToyAdapter,
            &source,
            &SourceState::default(),
            &ParseLimits::default(),
            false,
        );
        let reopened = read_from(
            &ToyAdapter,
            &source,
            &SourceState::default(),
            &ParseLimits::default(),
            true,
        );
        assert_eq!(reopened.events, whole.events);
        assert_eq!(reopened.state, whole.state);
        assert_eq!(whole.events.len(), 2);
        assert_eq!(whole.events[0].dedupe_key, "L0.0:actions");
        assert_eq!(whole.events[1].text, "after_unknown");
        assert_eq!(whole.events[1].actions, []);
    }

    #[test]
    fn batch_raw_bytes_stay_within_32_mib_budget_for_large_sidecar_lines() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sidecars.jsonl");
        let source = source_at("toy", &path);

        let line = format!("{{\"cwd\":\"{}\"}}\n", "x".repeat(11 * 1024 * 1024));
        let content = line.repeat(3);
        std::fs::write(&path, &content).unwrap();

        let limits = ParseLimits::default();
        let mut reader = ToyAdapter.open(&source, &SourceState::default()).unwrap();
        let mut prev_offset = 0u64;
        let mut batches = 0usize;
        loop {
            let batch = reader.next_batch(&limits).unwrap();
            let consumed = batch.next.cursor.byte_offset - prev_offset;
            assert!(
                consumed <= limits.max_bytes,
                "batch {batches} consumed {consumed} bytes (> {})",
                limits.max_bytes
            );
            prev_offset = batch.next.cursor.byte_offset;
            batches += 1;
            if batch.at_end {
                break;
            }
        }
        assert_eq!(prev_offset, content.len() as u64);
        assert!(batches >= 2);
    }

    #[test]
    fn item_ref_rejects_invalid_and_derived_suffix_keys() {
        for bad in [
            "",
            "a:actions",
            ":actions",
            "a:0",
            "a:123",
            ":1",
            "a:1:actions",
            "has space",
            "非ASCII",
        ] {
            assert_eq!(
                ItemRef::new(None, bad, true, 0, None),
                Err(BadLine::INVALID_KEY),
                "{bad:?}"
            );
            assert_eq!(
                ItemRef::new(
                    Some("019488a0-0001-7000-8000-000000000001"),
                    bad,
                    true,
                    0,
                    None
                ),
                Err(BadLine::INVALID_KEY),
                "prefixed {bad:?}"
            );
        }
        // Prefix + pure-digit native ID (Antigravity `<brain>:<step>`) is valid.
        let agy = ItemRef::new(Some("brain-1"), "42", false, 42, None).unwrap();
        assert_eq!(agy.key, "brain-1:42");
        assert_eq!(agy.derived(0).unwrap().key, "brain-1:42:0");
        // Plain key with non-reserved colon segment is valid and can derive `:n`.
        let ok = ItemRef::new(None, "ns:item", true, 1, None).unwrap();
        assert_eq!(ok.derived(2).unwrap().key, "ns:item:2");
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

        // Overlong first line (> 16 MiB) is skipped for head scanning, and line 2 starts past
        // the 1 MiB head boundary so it is not consulted either.
        let huge = format!(
            "{{\"cwd\":\"/ignored\",\"pad\":\"{}\"}}\n",
            "x".repeat(MAX_LINE_BYTES)
        );
        let after_huge = format!("{huge}{{\"cwd\":\"/past_1mib\",\"user\":\"hi\"}}\n");
        let (session, _) = session_after(&after_huge, &SourceState::default());
        assert_eq!(session.cwd, None);

        // When an overlong line is followed by another line whose start is still within
        // `max_head_bytes`, the overlong line is skipped and the following line is still read.
        let bounds = StreamBounds {
            line: 64,
            decompressed: MAX_DECOMPRESSED_BYTES,
            head: 1024,
        };
        let overlong_small = format!("{{\"cwd\":\"/ignored\",\"p\":\"{}\"}}\n", "x".repeat(80));
        let content =
            format!("{overlong_small}{{\"cwd\":\"/after_small_long\",\"user\":\"ok\"}}\n");
        std::fs::write(&source.path, &content).unwrap();
        let file = open_regular_file(&source.root, &source.path).unwrap();
        let mut reader = JsonlReader::open_with_bounds(
            file,
            &source,
            "s1".into(),
            Versions {
                parser: 1,
                author_rules: 1,
            },
            Toy { cwd: None },
            &SourceState::default(),
            bounds,
        )
        .unwrap();
        let batch = reader.next_batch(&ParseLimits::default()).unwrap();
        assert_eq!(
            batch.session.unwrap().cwd.as_deref(),
            Some("/after_small_long")
        );
    }

    #[test]
    fn head_scan_stops_at_exact_1mib_line_start_boundary() {
        let dir = tempfile::tempdir().unwrap();
        let source = source_at("toy", &dir.path().join("head_1mib.jsonl"));
        let read_cwd = |content: &str| {
            std::fs::write(&source.path, content).unwrap();
            let mut reader = ToyAdapter.open(&source, &SourceState::default()).unwrap();
            let batch = reader.next_batch(&ParseLimits::default()).unwrap();
            batch.session.unwrap().cwd
        };

        let make_pad_line = |total_len: usize| {
            let prefix = "{\"user\":\"";
            let suffix = "\"}\n";
            let pad_len = total_len - prefix.len() - suffix.len();
            let line = format!("{prefix}{}{suffix}", "a".repeat(pad_len));
            assert_eq!(line.len(), total_len);
            line
        };

        let target_len = usize::try_from(MAX_HEAD_BYTES).unwrap();
        // Line 2 starts at offset `1 MiB - 1` -> inside the 1 MiB limit, MUST be scanned.
        let before_limit = format!(
            "{}{{\"cwd\":\"/at_minus_1\",\"user\":\"u\"}}\n",
            make_pad_line(target_len - 1)
        );
        assert_eq!(read_cwd(&before_limit).as_deref(), Some("/at_minus_1"));

        // Line 2 starts at offset `1 MiB` -> at the 1 MiB limit, MUST NOT be scanned.
        let at_limit = format!(
            "{}{{\"cwd\":\"/at_exact_1mib\",\"user\":\"u\"}}\n",
            make_pad_line(target_len)
        );
        assert_eq!(read_cwd(&at_limit), None);

        // Line 1 itself starts at offset 0 and exceeds 1 MiB -> still scanned (e.g. Codex
        // session_meta carrying a >1 MiB `base_instructions`).
        let big_first = format!(
            "{{\"pad\":\"{}\",\"cwd\":\"/first_over_1mib\",\"user\":\"u\"}}\n",
            "b".repeat(target_len + 1024)
        );
        assert_eq!(read_cwd(&big_first).as_deref(), Some("/first_over_1mib"));
    }

    #[test]
    fn batch_limits_clamp_above_hard_ceilings_and_zero() {
        let dir = tempfile::tempdir().unwrap();

        // 201 events with max_events = 201 and usize::MAX -> clamped to 200.
        let ev_path = dir.path().join("many_events.jsonl");
        let mut ev_content = String::new();
        for i in 0..201 {
            let _ = writeln!(ev_content, "{{\"user\":\"u{i}\"}}");
        }
        std::fs::write(&ev_path, &ev_content).unwrap();
        let ev_source = source_at("toy", &ev_path);
        for req_max in [201, usize::MAX] {
            let limits = ParseLimits {
                max_events: req_max,
                max_bytes: u64::MAX,
            };
            let mut reader = ToyAdapter
                .open(&ev_source, &SourceState::default())
                .unwrap();
            let b1 = reader.next_batch(&limits).unwrap();
            assert_eq!(b1.events.len(), MAX_BATCH_EVENTS);
            assert!(!b1.at_end);
            let b2 = reader.next_batch(&limits).unwrap();
            assert_eq!(b2.events.len(), 1);
            assert!(b2.at_end);
        }

        // 3 x 11 MiB sidecar lines with max_bytes = 64 MiB -> clamped to 32 MiB.
        let bytes_path = dir.path().join("big_sidecars.jsonl");
        let line = format!("{{\"cwd\":\"{}\"}}\n", "x".repeat(11 * 1024 * 1024));
        std::fs::write(&bytes_path, line.repeat(3)).unwrap();
        let bytes_source = source_at("toy", &bytes_path);
        let mut reader = ToyAdapter
            .open(&bytes_source, &SourceState::default())
            .unwrap();
        let limits = ParseLimits {
            max_events: 200,
            max_bytes: 64 * 1024 * 1024,
        };
        let b1 = reader.next_batch(&limits).unwrap();
        assert!(b1.next.cursor.byte_offset <= MAX_BATCH_BYTES);
        assert!(!b1.at_end);
        let b2 = reader.next_batch(&limits).unwrap();
        assert!(b2.at_end);

        // Zero limits clamp to 1 and still make forward progress.
        let zero = ParseLimits {
            max_events: 0,
            max_bytes: 0,
        };
        let mut reader = ToyAdapter
            .open(&ev_source, &SourceState::default())
            .unwrap();
        let b = reader.next_batch(&zero).unwrap();
        assert_eq!(b.events.len(), 1);
    }

    #[test]
    fn the_fingerprint_covers_all_of_an_overlong_first_line() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("overlong_fp.jsonl");
        let source = source_at("toy", &path);
        // Test differences both right at `MAX_LINE_BYTES` (first byte past cap) and well inside
        // the streaming skip loop (`MAX_LINE_BYTES + 4096`).
        for pad_len in [MAX_LINE_BYTES, MAX_LINE_BYTES + 4096] {
            let write_variant = |tail: &str| {
                let mut f = File::create(&path).unwrap();
                f.write_all(&vec![b' '; pad_len]).unwrap();
                writeln!(f, "{tail}").unwrap();
                writeln!(f, "{{\"user\":\"one\"}}").unwrap();
            };

            write_variant("A");
            let first = read_all(&ToyAdapter, &source);
            assert_eq!(first.events.len(), 1);
            assert_eq!(first.events[0].text, "one");

            // Equal-length replacement that differs only past 16 MiB must change the fingerprint
            // and restart reading from the beginning.
            write_variant("B");
            let mut reader = ToyAdapter.open(&source, &first.state).unwrap();
            let resumed = reader.next_batch(&ParseLimits::default()).unwrap();
            assert_ne!(
                resumed.next.fingerprint, first.state.fingerprint,
                "pad_len={pad_len}"
            );
            assert!(resumed.restarted, "pad_len={pad_len}");
            assert_eq!(resumed.events.len(), 1, "pad_len={pad_len}");
            assert_eq!(resumed.events[0].text, "one", "pad_len={pad_len}");
        }
    }

    #[test]
    fn decompressed_cap_reports_transcript_too_large_for_normal_and_overlong_lines() {
        let dir = tempfile::tempdir().unwrap();
        let bounds = StreamBounds {
            line: 64,
            decompressed: 256,
            head: MAX_HEAD_BYTES,
        };
        let run_zst = |name: &str, raw: &[u8]| {
            let path = dir.path().join(name);
            compress(&path, raw);
            let source = source_at("toy", &path);
            let file = open_regular_file(&source.root, &source.path).unwrap();
            let mut reader = JsonlReader::open_with_bounds(
                file,
                &source,
                "s1".into(),
                Versions {
                    parser: 1,
                    author_rules: 1,
                },
                Toy { cwd: None },
                &SourceState::default(),
                bounds,
            )
            .unwrap();
            let mut events = Vec::new();
            let mut issues = Vec::new();
            loop {
                let batch = reader.next_batch(&ParseLimits::default()).unwrap();
                events.extend(batch.events);
                issues.extend(batch.issues);
                if batch.at_end {
                    return (events, issues);
                }
            }
        };

        // 1. Exactly 256 decompressed bytes ending in `\n` -> succeeds with no error.
        let exact_line = "{\"user\":\"123456\"}\n"; // 18 bytes
        let mut exact = exact_line.repeat(14); // 252 bytes
        exact.push_str("{}\n\n"); // +4 = 256 bytes
        assert_eq!(exact.len(), 256);
        let (ev_ok, iss_ok) = run_zst("exact.jsonl.zst", exact.as_bytes());
        assert_eq!(ev_ok.len(), 14);
        assert_eq!(iss_ok, []);

        // 2. 257 bytes on a normal line -> reports `transcript_too_large`.
        let mut over_normal = exact.clone();
        over_normal.push('\n');
        let (_, iss_normal) = run_zst("over_normal.jsonl.zst", over_normal.as_bytes());
        assert!(
            iss_normal
                .iter()
                .any(|i| i.reason == "transcript_too_large")
        );

        // 3. Reaches cap INSIDE an overlong line being skipped -> reports `transcript_too_large`.
        let inside_overlong = format!("{{\"user\":\"ok\"}}\n{}\n", "x".repeat(300));
        let (ev_in, iss_in) = run_zst("over_inside_long.jsonl.zst", inside_overlong.as_bytes());
        assert_eq!(ev_in.len(), 1);
        assert!(
            iss_in.iter().any(|i| i.reason == "transcript_too_large"),
            "{iss_in:?}"
        );

        // 4. Skipped bytes from an earlier overlong line count toward the total cap.
        let skipped_counts = format!(
            "{{\"user\":\"ok\"}}\n{}\n{}\n",
            "x".repeat(120),
            "{\"user\":\"1234567890\"}\n".repeat(10)
        );
        let (_, iss_skip) = run_zst("over_after_long.jsonl.zst", skipped_counts.as_bytes());
        assert!(
            iss_skip.iter().any(|i| i.reason == "transcript_too_large"),
            "{iss_skip:?}"
        );
    }

    #[test]
    fn memory_blocks_split_across_sibling_text_items_strip_even_when_reopening_mid_line() {
        let dir = tempfile::tempdir().unwrap();
        let source = source_at("toy", &dir.path().join("split_mem.jsonl"));
        // Keys iterate alphabetically in serde_json::Map: `agent` -> `calls` -> `running` -> `user`.
        let line1 = concat!(
            r#"{"agent":"A<siltbed_","calls":["c1"],"running":"memory>still hidden","user":"tail</siltbed_memory>B"}"#,
            "\n",
        );
        let content = format!("{line1}{{\"agent\":\"next line stays visible\"}}\n");
        std::fs::write(&source.path, &content).unwrap();

        let whole = read_all(&ToyAdapter, &source);
        assert_eq!(
            outline(&whole.events),
            vec![
                "L0.0[] A".to_owned(),
                "L0.100:actions[c1?] ".to_owned(),
                "L0.3[] B".to_owned(),
                format!("L{}.0[] next line stays visible", line1.len()),
            ]
        );
        // Reopening with max_events=1 forces mid-line resume past the opening tag in `agent`.
        assert_interruptions_change_nothing(&ToyAdapter, &source, content.as_bytes());
    }

    #[test]
    fn text_keeping_group_preserves_group_boundaries_and_delivers_atomically() {
        let dir = tempfile::tempdir().unwrap();
        let source = source_at("toy", &dir.path().join("side.jsonl"));

        // 1. Standalone side text (no open group) delivers immediately; inside an open group it
        //    stages until the group closes via end_turn, assistant text, or a normal user message.
        let content = concat!(
            "{\"side\":\"before\"}\n",
            "{\"calls\":[\"a\"]}\n",
            "{\"side\":\"mid_end\"}\n",
            "{\"calls\":[\"b\"]}\n",
            "{\"end\":1}\n",
            "{\"calls\":[\"c\"]}\n",
            "{\"side\":\"mid_agent\"}\n",
            "{\"calls\":[\"d\"]}\n",
            "{\"agent\":\"merged\"}\n",
            "{\"calls\":[\"e\"]}\n",
            "{\"side\":\"mid_user\"}\n",
            "{\"user\":\"normal\"}\n",
        );
        std::fs::write(&source.path, content).unwrap();
        let whole = read_all(&ToyAdapter, &source);
        assert_eq!(whole.issues, []);
        let lines: Vec<&str> = content.split_inclusive('\n').collect();
        let mut off = Vec::with_capacity(lines.len());
        let mut cur = 0usize;
        for l in &lines {
            off.push(cur);
            cur += l.len();
        }
        assert_eq!(
            outline(&whole.events),
            vec![
                format!("L{}.0[] before", off[0]),
                format!("L{}.0:actions[a?,b?] ", off[1]),
                format!("L{}.0[] mid_end", off[2]),
                format!("L{}.0[] mid_agent", off[6]),
                format!("L{}.0[c?,d?] merged", off[8]),
                format!("L{}.0:actions[e?] ", off[9]),
                format!("L{}.0[] mid_user", off[10]),
                format!("L{}.0[] normal", off[11]),
            ]
        );
        // Covers max_events=1..=4 (reopen=true/false), small max_bytes, and every byte cut.
        assert_interruptions_change_nothing(&ToyAdapter, &source, content.as_bytes());

        // 2. Open group at EOF keeps cursor at group start while still tracking timestamps.
        let open_eof = "{\"calls\":[\"a\"]}\n{\"side\":\"staged\"}\n";
        std::fs::write(&source.path, open_eof).unwrap();
        let mut reader = ToyAdapter.open(&source, &SourceState::default()).unwrap();
        let b = reader.next_batch(&ParseLimits::default()).unwrap();
        assert_eq!(b.events, []);
        assert_eq!(b.next.cursor.byte_offset, 0);
        let session = b.session.expect("session metadata should be reported");
        assert_eq!(session.started_at, Some(0));
        assert_eq!(
            session.last_event_at,
            i64::try_from("{\"calls\":[\"a\"]}\n".len()).ok()
        );

        // 3. 100 mixed `side` and `silent_problem` lines hit MAX_GROUP_PROBLEM_LINES, closing the
        //    group with zero issues and staying well under MAX_BATCH_EVENTS (200).
        let mut cap_content = String::from("{\"calls\":[\"a\"]}\n");
        for i in 0..MAX_GROUP_PROBLEM_LINES {
            if i % 2 == 0 {
                let _ = writeln!(cap_content, "{{\"side\":\"s{i}\"}}");
            } else {
                cap_content.push_str("{\"silent_problem\":1}\n");
            }
        }
        cap_content.push_str("{\"agent\":\"after_cap\"}\n");
        std::fs::write(&source.path, &cap_content).unwrap();
        let limits_one = ParseLimits {
            max_events: 1,
            ..ParseLimits::default()
        };
        let whole_cap = read_all(&ToyAdapter, &source);
        let one_by_one = read_from(
            &ToyAdapter,
            &source,
            &SourceState::default(),
            &limits_one,
            true,
        );
        assert_eq!(one_by_one.events, whole_cap.events);
        assert_eq!(one_by_one.state, whole_cap.state);
        assert_eq!(whole_cap.issues, []);
        // 1 closed action group + 50 staged side messages + 1 standalone assistant event.
        assert_eq!(whole_cap.events.len(), 52);
        assert_eq!(whole_cap.events[0].dedupe_key, "L0.0:actions");
        assert_eq!(whole_cap.events[0].actions.len(), 1);
        assert_eq!(whole_cap.events[51].text, "after_cap");
        assert_eq!(whole_cap.events[51].actions, []);
    }
}
