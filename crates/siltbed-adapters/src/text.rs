//! Small text helpers shared by all vendor parsers.

use std::collections::BTreeMap;
use std::fmt;
use std::ops::Range;

use serde::Deserializer;
use serde::de::{self, DeserializeSeed, IgnoredAny, MapAccess, SeqAccess, Visitor};
use siltbed_core::model::QuotedSpan;

const MEMORY_OPEN: &str = "<siltbed_memory";
const MEMORY_CLOSE: &str = "</siltbed_memory>";

/// Longest event text kept; anything beyond is cut.
pub(crate) const MAX_EVENT_TEXT_BYTES: usize = 1024 * 1024;
/// Maximum number of disjoint quoted spans recorded for one message (§3.12).
pub(crate) const MAX_QUOTED_SPANS: usize = 1024;
/// Longest `ToolAction.target` kept.
pub(crate) const MAX_ACTION_TARGET_CHARS: usize = 512;
const MAX_SHAPE_CHARS: usize = 200;
/// More than enough sorted keys to fill [`MAX_SHAPE_CHARS`] (each entry takes at least 5 bytes).
const MAX_SHAPE_KEYS: usize = 64;
const MAX_STRIP_ROUNDS: usize = 8;

/// Remove `<siltbed_memory>…</siltbed_memory>` blocks so injected memories are never ingested
/// again as conversation. Nested blocks are tracked by depth; an unclosed outer block runs to the
/// end of the text.
pub(crate) fn strip_memory_blocks(text: &str) -> String {
    if !text.contains('<') {
        return text.to_owned();
    }
    strip_with_boundaries(text, &mut []).unwrap_or_else(|| text.to_owned())
}

/// Strip `<siltbed_memory>…</siltbed_memory>` blocks in place, avoiding any allocation or copy
/// when `text` contains no memory tags.
pub(crate) fn strip_memory_blocks_in_place(text: &mut String) {
    if !text.contains('<') {
        return;
    }
    if let Some(stripped) = strip_with_boundaries(text, &mut []) {
        *text = stripped;
    }
}

/// Strip `<siltbed_memory>…</siltbed_memory>` blocks across all text blocks of a single log line
/// by concatenating them, stripping on the joined text, and projecting the block boundaries onto
/// the stripped output (§3.12).
pub(crate) fn strip_memory_blocks_across(blocks: &[&str]) -> Vec<String> {
    if blocks.iter().all(|b| !b.contains('<')) {
        return blocks.iter().map(|b| (*b).to_owned()).collect();
    }
    let total: usize = blocks.iter().map(|b| b.len()).sum();
    let mut whole = String::with_capacity(total);
    let mut boundaries = Vec::with_capacity(blocks.len().saturating_sub(1));
    for (i, block) in blocks.iter().enumerate() {
        whole.push_str(block);
        if i + 1 < blocks.len() {
            boundaries.push((whole.len(), true));
        }
    }
    let Some(stripped) = strip_with_boundaries(&whole, &mut boundaries) else {
        return blocks.iter().map(|b| (*b).to_owned()).collect();
    };
    let mut out = Vec::with_capacity(blocks.len());
    let mut prev = 0usize;
    for (end, _) in boundaries {
        out.push(stripped[prev..end].to_owned());
        prev = end;
    }
    if !blocks.is_empty() {
        out.push(stripped[prev..].to_owned());
    }
    out
}

/// Join the text blocks of one message, each on a line of its own, for [`strip_memory_blocks`] to
/// strip afterwards. A newline inside a memory block or one of the `tags` is left out: it could
/// split a tag that continues in the next block, which would then no longer be recognized.
pub(crate) fn join_blocks(blocks: Vec<String>, tags: &[&str]) -> String {
    if blocks.is_empty() {
        return String::new();
    }
    if blocks.len() == 1 {
        return blocks.into_iter().next().unwrap_or_default();
    }
    let total: usize = blocks.iter().map(String::len).sum();
    let mut whole = String::with_capacity(total);
    let mut block_ends = Vec::with_capacity(blocks.len() - 1);
    let mut boundaries = Vec::with_capacity(blocks.len() - 1);
    for (i, block) in blocks.iter().enumerate() {
        whole.push_str(block);
        if i + 1 < blocks.len() {
            block_ends.push(whole.len());
            boundaries.push((whole.len(), true));
        }
    }
    // Free individual block strings before stripping or building the joined output.
    drop(blocks);

    let stripped = if whole.contains('<') {
        strip_with_boundaries(&whole, &mut boundaries)
    } else {
        None
    };

    let mut insert_newline = Vec::with_capacity(boundaries.len());
    if tags.is_empty() || !boundaries.iter().any(|&(_, kept)| kept) {
        insert_newline.extend(boundaries.iter().map(|&(_, kept)| kept));
    } else {
        let kept_text = stripped.as_deref().unwrap_or(&whole);
        let mut tag_iter = find_tags(kept_text, tags);
        let mut current = tag_iter.next();
        for &(pos, kept) in &boundaries {
            if !kept {
                insert_newline.push(false);
                continue;
            }
            while current.as_ref().is_some_and(|tag| tag.range.end <= pos) {
                current = tag_iter.next();
            }
            let in_tag = current.as_ref().is_some_and(|tag| tag.range.start < pos);
            insert_newline.push(!in_tag);
        }
    }
    drop(stripped);

    if !insert_newline.iter().any(|&add| add) {
        return whole;
    }
    let mut out = String::with_capacity(whole.len() + block_ends.len());
    let mut prev = 0usize;
    for (end, add_nl) in block_ends.into_iter().zip(insert_newline) {
        out.push_str(&whole[prev..end]);
        // A longer tag name must not be cut down to that of a memory block.
        if add_nl && !out.ends_with(MEMORY_OPEN) {
            out.push('\n');
        }
        prev = end;
    }
    out.push_str(&whole[prev..]);
    out
}

/// Strip memory blocks across up to [`MAX_STRIP_ROUNDS`] rounds while mapping `boundaries` in
/// lockstep. Returns `None` if `text` has no memory tags at all.
fn strip_with_boundaries(text: &str, boundaries: &mut [(usize, bool)]) -> Option<String> {
    let mut current = strip_once_streaming(text, boundaries)?;
    if current.is_empty() {
        return Some(current);
    }
    // Cutting a block out can join its surroundings into a new tag at depth 0.
    for _ in 0..MAX_STRIP_ROUNDS {
        match strip_once_streaming(&current, boundaries) {
            None => return Some(current),
            Some(next) => {
                current = next;
                if current.is_empty() {
                    return Some(current);
                }
            }
        }
    }
    // Only adversarial input outlasts the rounds; truncate before the next tag.
    let cut = [current.find(MEMORY_OPEN), current.find(MEMORY_CLOSE)]
        .into_iter()
        .flatten()
        .min();
    if let Some(at) = cut {
        current.truncate(at);
        for (pos, kept) in boundaries.iter_mut() {
            if *pos > at || at == 0 {
                *pos = at;
                *kept = false;
            }
        }
    }
    Some(current)
}

/// Single streaming pass that removes `<siltbed_memory>…</siltbed_memory>` blocks without
/// materializing intermediate range vectors. Returns `None` if no memory tag appeared.
fn strip_once_streaming(text: &str, boundaries: &mut [(usize, bool)]) -> Option<String> {
    let mut out: Option<String> = None;
    let mut depth = 0usize;
    // Where the text being kept starts, while outside every block.
    let mut seg_start = Some(0usize);
    let mut pos = 0usize;
    let mut bi = 0usize;

    let mut emit_segment = |out: &mut Option<String>, start: usize, end: usize, bi: &mut usize| {
        let out_start = out.as_ref().map_or(0, String::len);
        while *bi < boundaries.len() && boundaries[*bi].0 < start {
            boundaries[*bi] = (out_start, false);
            *bi += 1;
        }
        while *bi < boundaries.len() && boundaries[*bi].0 <= end {
            boundaries[*bi].0 = out_start + (boundaries[*bi].0 - start);
            *bi += 1;
        }
        if start < end
            && let Some(buf) = out.as_mut()
        {
            buf.push_str(&text[start..end]);
        }
    };

    while let Some(found) = text[pos..].find('<') {
        let at = pos + found;
        let rest = &text[at..];
        if let Some(after_open) = rest.strip_prefix(MEMORY_OPEN) {
            if after_open.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_' || c == '-') {
                // Another tag whose name merely starts the same way.
            } else {
                if out.is_none() {
                    out = Some(String::new());
                }
                if let Some(start) = seg_start.take() {
                    emit_segment(&mut out, start, at, &mut bi);
                }
                depth += 1;
            }
            pos = at + MEMORY_OPEN.len();
        } else if rest.starts_with(MEMORY_CLOSE) {
            if out.is_none() {
                out = Some(String::new());
            }
            if let Some(start) = seg_start.take() {
                emit_segment(&mut out, start, at, &mut bi);
            }
            depth = depth.saturating_sub(1);
            pos = at + MEMORY_CLOSE.len();
            seg_start = (depth == 0).then_some(pos);
        } else {
            pos = at + 1;
        }
    }

    if out.is_some() {
        if let Some(start) = seg_start {
            emit_segment(&mut out, start, text.len(), &mut bi);
        }
        let out_end = out.as_ref().map_or(0, String::len);
        while bi < boundaries.len() {
            boundaries[bi] = (out_end, false);
            bi += 1;
        }
    }
    out
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum IdAttr<'a> {
    None,
    Valid(&'a str),
    Invalid,
}

#[derive(Clone, Copy)]
enum WaitingId<'a> {
    None,
    Valid(&'a str),
    Invalid,
}

#[derive(Clone, Copy)]
struct OpenBlock<'a> {
    start: usize,
    /// Enclosing unkeyed nesting depth (0 when the outermost open tag carried an `id`).
    unkeyed_depth: usize,
    /// Keyed opening tag currently being waited on (all other same-name tags are content until it
    /// closes; `Invalid` never closes).
    waiting: WaitingId<'a>,
}

#[derive(Clone, Copy)]
struct TagState<'a> {
    open: Option<OpenBlock<'a>>,
    /// Byte offset of the first opening tag of this name seen so far.
    first_open: Option<usize>,
    /// Retroactive start offset locked in on the first stray close of this name.
    stray_start: Option<usize>,
}

impl TagState<'_> {
    const fn new() -> Self {
        Self {
            open: None,
            first_open: None,
            stray_start: None,
        }
    }
}

/// Maintains at most [`MAX_QUOTED_SPANS`] sorted, disjoint, non-adjacent byte ranges while
/// scanning tags from left to right.
struct RangeMerger {
    spans: Vec<Range<usize>>,
    /// Set when a range fell strictly past `spans[MAX_QUOTED_SPANS - 1].end` and has not been
    /// absorbed by a later wider range (such as a retroactive stray close or outer tag closing).
    capped: bool,
}

impl RangeMerger {
    const fn new() -> Self {
        Self {
            spans: Vec::new(),
            capped: false,
        }
    }

    /// Merge `range` into `spans`. Callers supply ranges in non-decreasing `range.end` order so
    /// any range overlapping or touching `spans[k]` absorbs `spans[k..]` and any capped tail.
    fn push(&mut self, range: Range<usize>) {
        if range.start >= range.end {
            return;
        }
        let k = self.spans.partition_point(|s| s.end < range.start);
        if let Some(first) = self.spans.get(k) {
            let merged_start = first.start.min(range.start);
            self.spans.truncate(k);
            self.spans.push(merged_start..range.end);
            self.capped = false;
        } else if self.spans.len() < MAX_QUOTED_SPANS {
            self.spans.push(range);
        } else {
            self.capped = true;
        }
    }

    fn finish(mut self, text: &str) -> Vec<QuotedSpan> {
        if self.capped
            && let Some(last) = self.spans.last_mut()
        {
            last.end = text.len();
        }
        let mut out = Vec::with_capacity(self.spans.len());
        let (mut bytes, mut chars) = (0usize, 0usize);
        for range in self.spans {
            chars += text
                .get(bytes..range.start)
                .map_or(0, |s| s.chars().count());
            let char_start = chars;
            chars += text
                .get(range.start..range.end)
                .map_or(0, |s| s.chars().count());
            bytes = range.end;
            out.push(QuotedSpan::new(char_start, chars));
        }
        out
    }
}

/// The parts of `text` inside the given tags, merged on the fly into at most
/// [`MAX_QUOTED_SPANS`] disjoint character spans (`VENDOR_FORMATS.md` §0, §3.12):
/// - An opening tag with a valid `id` is closed only by a same-name closing tag with the exact
///   same `id`; same-name tags in between are content; an unreadable `id` never closes.
/// - An opening tag without `id` uses same-name nesting depth, ignoring keyed/unreadable closes;
///   a nested opening tag with an `id` suspends depth counting until its own closing tag matches
///   (or runs to EOF if its `id` is unreadable).
/// - An unclosed block runs to the end of `text`.
/// - A stray closing tag (no open block of that name) retroactively covers from the first prior
///   opening tag of that name (or byte 0 if none) through the last stray closing tag, even if
///   the 1024-span cap was reached earlier.
pub(crate) fn tag_blocks(text: &str, names: &[&str]) -> Vec<QuotedSpan> {
    if names.is_empty() || !text.contains('<') {
        return Vec::new();
    }
    let mut states = vec![TagState::new(); names.len()];
    let mut merger = RangeMerger::new();

    for Tag { name, kind, range } in find_tags(text, names) {
        let Some(st) = states.get_mut(name) else {
            continue;
        };
        match kind {
            TagKind::Open(id) => match &mut st.open {
                None => {
                    st.first_open.get_or_insert(range.start);
                    st.open = Some(match id {
                        IdAttr::None => OpenBlock {
                            start: range.start,
                            unkeyed_depth: 1,
                            waiting: WaitingId::None,
                        },
                        IdAttr::Valid(val) => OpenBlock {
                            start: range.start,
                            unkeyed_depth: 0,
                            waiting: WaitingId::Valid(val),
                        },
                        IdAttr::Invalid => OpenBlock {
                            start: range.start,
                            unkeyed_depth: 0,
                            waiting: WaitingId::Invalid,
                        },
                    });
                }
                Some(block) => {
                    if matches!(block.waiting, WaitingId::None) {
                        match id {
                            IdAttr::None => block.unkeyed_depth += 1,
                            IdAttr::Valid(val) => block.waiting = WaitingId::Valid(val),
                            IdAttr::Invalid => block.waiting = WaitingId::Invalid,
                        }
                    }
                }
            },
            TagKind::Empty => {
                if st.open.is_none() {
                    merger.push(range);
                }
            }
            TagKind::Close(close_id) => match &mut st.open {
                None => {
                    let start = *st
                        .stray_start
                        .get_or_insert_with(|| st.first_open.unwrap_or(0));
                    merger.push(start..range.end);
                }
                Some(block) => match block.waiting {
                    WaitingId::None => {
                        if close_id == IdAttr::None {
                            block.unkeyed_depth -= 1;
                            if block.unkeyed_depth == 0 {
                                let open_start = block.start;
                                st.open = None;
                                merger.push(open_start..range.end);
                            }
                        }
                    }
                    WaitingId::Valid(id) => {
                        if close_id == IdAttr::Valid(id) {
                            block.waiting = WaitingId::None;
                            if block.unkeyed_depth == 0 {
                                let open_start = block.start;
                                st.open = None;
                                merger.push(open_start..range.end);
                            }
                        }
                    }
                    WaitingId::Invalid => {}
                },
            },
        }
    }
    for st in &states {
        if let Some(block) = st.open {
            merger.push(block.start..text.len());
        }
    }
    merger.finish(text)
}

struct Tag<'a> {
    /// Which of the names it has.
    name: usize,
    kind: TagKind<'a>,
    range: Range<usize>,
}

#[derive(Clone, Copy)]
enum TagKind<'a> {
    Open(IdAttr<'a>),
    Empty,
    Close(IdAttr<'a>),
}

/// Iterator yielding all tags in `text` with one of the `names`, in order, without allocating.
struct TagIter<'a> {
    text: &'a str,
    names: &'a [&'a str],
    at: usize,
}

impl<'a> Iterator for TagIter<'a> {
    type Item = Tag<'a>;

    fn next(&mut self) -> Option<Tag<'a>> {
        if self.names.is_empty() {
            return None;
        }
        while let Some(rest) = self.text.get(self.at..)
            && let Some(found) = rest.find('<')
        {
            let start = self.at + found;
            self.at = start + 1;
            if let Some((name, kind, end)) = tag_at(self.text, start, self.names) {
                self.at = end;
                return Some(Tag {
                    name,
                    kind,
                    range: start..end,
                });
            }
        }
        self.at = self.text.len();
        None
    }
}

/// Stream all tags in `text` with one of the `names`, in order.
fn find_tags<'a>(text: &'a str, names: &'a [&'a str]) -> TagIter<'a> {
    TagIter { text, names, at: 0 }
}

/// Extract the `id` attribute from the attribute slice of an opening or closing tag.
///
/// Empty, duplicate, wrong-case, `<`-containing, or syntactically malformed attributes fail
/// closed as [`IdAttr::Invalid`].
fn parse_id_attr(attrs: &str) -> IdAttr<'_> {
    let bytes = attrs.as_bytes();
    let mut i = 0usize;
    let mut found: Option<&str> = None;
    while i < bytes.len() {
        while let Some(c) = attrs.get(i..).and_then(|s| s.chars().next()) {
            if !c.is_whitespace() {
                break;
            }
            i += c.len_utf8();
        }
        if i >= bytes.len() {
            break;
        }
        let name_start = i;
        while let Some(&b) = bytes.get(i) {
            if !(b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b':' | b'.')) {
                break;
            }
            i += 1;
        }
        if i == name_start {
            return IdAttr::Invalid;
        }
        let Some(attr_name) = attrs.get(name_start..i) else {
            return IdAttr::Invalid;
        };
        while let Some(c) = attrs.get(i..).and_then(|s| s.chars().next()) {
            if !c.is_whitespace() {
                break;
            }
            i += c.len_utf8();
        }
        let value = if bytes.get(i) == Some(&b'=') {
            i += 1;
            while let Some(c) = attrs.get(i..).and_then(|s| s.chars().next()) {
                if !c.is_whitespace() {
                    break;
                }
                i += c.len_utf8();
            }
            let Some(&first_val_byte) = bytes.get(i) else {
                return IdAttr::Invalid;
            };
            if matches!(first_val_byte, b'"' | b'\'') {
                let quote = first_val_byte as char;
                i += 1;
                let val_start = i;
                let Some(rel_end) = attrs.get(i..).and_then(|s| s.find(quote)) else {
                    return IdAttr::Invalid;
                };
                let Some(val) = attrs.get(val_start..i + rel_end) else {
                    return IdAttr::Invalid;
                };
                i += rel_end + 1;
                if let Some(next_ch) = attrs.get(i..).and_then(|s| s.chars().next())
                    && !next_ch.is_whitespace()
                {
                    return IdAttr::Invalid;
                }
                Some(val)
            } else {
                let val_start = i;
                while let Some(c) = attrs.get(i..).and_then(|s| s.chars().next()) {
                    if c.is_whitespace() || matches!(c, '"' | '\'' | '=' | '<' | '>' | '`') {
                        break;
                    }
                    i += c.len_utf8();
                }
                if i == val_start {
                    return IdAttr::Invalid;
                }
                if let Some(next_ch) = attrs.get(i..).and_then(|s| s.chars().next())
                    && !next_ch.is_whitespace()
                {
                    return IdAttr::Invalid;
                }
                attrs.get(val_start..i)
            }
        } else {
            None
        };

        if attr_name == "id" {
            if found.is_some() {
                return IdAttr::Invalid;
            }
            match value {
                Some(v) if !v.is_empty() && !v.contains('<') => found = Some(v),
                _ => return IdAttr::Invalid,
            }
        } else if attr_name.eq_ignore_ascii_case("id") {
            return IdAttr::Invalid;
        }
    }
    match found {
        Some(v) => IdAttr::Valid(v),
        None => IdAttr::None,
    }
}

/// The tag starting with the `<` at `start`: which of `names` it is, and where it ends. An opening
/// tag that breaks off ends with the text. Closing tags may carry attributes (such as `id`), must
/// terminate at `>`, and never cross `<` so scanning stays strictly linear.
fn tag_at<'a>(text: &'a str, start: usize, names: &[&str]) -> Option<(usize, TagKind<'a>, usize)> {
    let inside = text.get(start + 1..)?;
    let (inside, is_closing) = inside
        .strip_prefix('/')
        .map_or((inside, false), |rest| (rest, true));
    let name_len = inside
        .bytes()
        .take_while(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
        .count();
    if name_len == 0 {
        return None;
    }
    let (name, rest) = inside.split_at(name_len);
    let name = names.iter().position(|known| *known == name)?;
    if is_closing {
        if !rest.starts_with(|c: char| c == '>' || c.is_whitespace()) {
            return None;
        }
        let mut quote = None;
        for (at, c) in rest.char_indices() {
            if c == '<' {
                return None;
            }
            if quote.is_some() {
                quote = quote.filter(|q| *q != c);
            } else if matches!(c, '"' | '\'') {
                quote = Some(c);
            } else if c == '>' {
                let id = rest.get(..at).map_or(IdAttr::Invalid, parse_id_attr);
                return Some((name, TagKind::Close(id), text.len() - rest.len() + at + 1));
            }
        }
        return None;
    }
    if !rest.starts_with(|c: char| c == '>' || c.is_whitespace()) && !rest.starts_with("/>") {
        return None;
    }
    let mut quote = None;
    let mut before = ' ';
    for (at, c) in rest.char_indices() {
        if quote.is_some() {
            quote = quote.filter(|q| *q != c);
        } else if matches!(c, '"' | '\'') {
            quote = Some(c);
        } else if c == '>' {
            let end = text.len() - rest.len() + at + 1;
            let kind = if before == '/' {
                TagKind::Empty
            } else {
                let id = rest.get(..at).map_or(IdAttr::Invalid, parse_id_attr);
                TagKind::Open(id)
            };
            return Some((name, kind, end));
        }
        before = c;
    }
    Some((name, TagKind::Open(IdAttr::Invalid), text.len()))
}

/// Cut `text` to at most `max_bytes` without splitting a character, releasing excess capacity so
/// truncated multi-MiB lines do not retain their original allocation in the batch queue.
pub(crate) fn truncate_bytes(text: &mut String, max_bytes: usize) -> bool {
    if text.len() <= max_bytes {
        return false;
    }
    let mut end = max_bytes;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text.truncate(end);
    text.shrink_to_fit();
    true
}

/// Clamp `spans` to `[0, max_chars)` after truncating text, dropping spans that fall past the cut.
pub(crate) fn clamp_spans(spans: Vec<QuotedSpan>, max_chars: usize) -> Vec<QuotedSpan> {
    spans
        .into_iter()
        .filter_map(|span| {
            let start = span.char_start.min(max_chars);
            let end = span.char_end.min(max_chars);
            (start < end).then_some(QuotedSpan::new(start, end))
        })
        .collect()
}

/// Describe the structure of an unknown JSON record without constructing a full `Value`:
/// key names and value types up to two object layers, first element of arrays, capped at 200
/// characters.
pub(crate) fn shape_of_json(bytes: &[u8]) -> Option<String> {
    let mut de = serde_json::Deserializer::from_slice(bytes);
    let shape = ShapeSeed { depth: 2 }.deserialize(&mut de).ok()?;
    de.end().ok()?;
    let mut out = String::new();
    shape.write_to(&mut out);
    if out.len() > MAX_SHAPE_CHARS {
        out.truncate(MAX_SHAPE_CHARS);
    }
    Some(out)
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum ShapeKey {
    Name(String),
    Other(usize),
}

enum Shape {
    Null,
    Bool,
    Num,
    Str,
    Array(Option<Box<Self>>),
    EmptyObject,
    NonEmptyObject,
    Object(BTreeMap<ShapeKey, Self>),
}

impl Shape {
    fn write_to(&self, out: &mut String) {
        match self {
            Self::Null => out.push_str("null"),
            Self::Bool => out.push_str("bool"),
            Self::Num => out.push_str("num"),
            Self::Str => out.push_str("str"),
            Self::Array(first) => {
                out.push('[');
                if let Some(item) = first {
                    item.write_to(out);
                }
                out.push(']');
            }
            Self::EmptyObject => out.push_str("{}"),
            Self::NonEmptyObject => out.push_str("{..}"),
            Self::Object(map) => {
                out.push('{');
                for (i, (key, item)) in map.iter().enumerate() {
                    if out.len() > MAX_SHAPE_CHARS {
                        break;
                    }
                    if i > 0 {
                        out.push(',');
                    }
                    match key {
                        ShapeKey::Name(name) => out.push_str(name),
                        ShapeKey::Other(_) => out.push('?'),
                    }
                    out.push(':');
                    item.write_to(out);
                }
                out.push('}');
            }
        }
    }
}

struct ShapeKeySeed<'a>(&'a mut usize);

impl<'de> DeserializeSeed<'de> for ShapeKeySeed<'_> {
    type Value = ShapeKey;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        deserializer.deserialize_str(self)
    }
}

impl Visitor<'_> for ShapeKeySeed<'_> {
    type Value = ShapeKey;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a JSON object key")
    }

    fn visit_str<E: de::Error>(self, key: &str) -> Result<Self::Value, E> {
        // A key that is not a plain field name may be data, e.g. a path used as a map key.
        if key.len() <= 40 && key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
            Ok(ShapeKey::Name(key.to_owned()))
        } else {
            let seq = *self.0;
            *self.0 += 1;
            Ok(ShapeKey::Other(seq))
        }
    }
}

struct ShapeSeed {
    depth: usize,
}

impl<'de> DeserializeSeed<'de> for ShapeSeed {
    type Value = Shape;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for ShapeSeed {
    type Value = Shape;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("any JSON value")
    }

    fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
        Ok(Shape::Null)
    }

    fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> {
        Ok(Shape::Bool)
    }

    fn visit_i64<E: de::Error>(self, _: i64) -> Result<Self::Value, E> {
        Ok(Shape::Num)
    }

    fn visit_u64<E: de::Error>(self, _: u64) -> Result<Self::Value, E> {
        Ok(Shape::Num)
    }

    fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> {
        Ok(Shape::Num)
    }

    fn visit_str<E: de::Error>(self, _: &str) -> Result<Self::Value, E> {
        Ok(Shape::Str)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        let first = seq
            .next_element_seed(Self { depth: self.depth })?
            .map(Box::new);
        while seq.next_element::<IgnoredAny>()?.is_some() {}
        Ok(Shape::Array(first))
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        if self.depth == 0 {
            let non_empty = map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some();
            while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
            return Ok(if non_empty {
                Shape::NonEmptyObject
            } else {
                Shape::EmptyObject
            });
        }
        let mut entries: BTreeMap<ShapeKey, Shape> = BTreeMap::new();
        let mut other_seq = 0usize;
        while let Some(key) = map.next_key_seed(ShapeKeySeed(&mut other_seq))? {
            if entries.len() >= MAX_SHAPE_KEYS
                && entries
                    .last_key_value()
                    .is_some_and(|(last, _)| &key > last)
            {
                let _ = map.next_value::<IgnoredAny>()?;
                continue;
            }
            let value = map.next_value_seed(Self {
                depth: self.depth - 1,
            })?;
            entries.insert(key, value);
            if entries.len() > MAX_SHAPE_KEYS {
                entries.pop_last();
            }
        }
        Ok(Shape::Object(entries))
    }
}

#[cfg(test)]
mod tests {
    use std::fmt::Write as _;

    use serde_json::{Value, json};
    use siltbed_core::ingest::is_valid_issue_shape;

    use super::*;

    #[test]
    fn tag_blocks_cover_everything_that_may_be_inside_a_tag() {
        let blocks = |text: &str| -> Vec<String> {
            let chars: Vec<char> = text.chars().collect();
            tag_blocks(text, &["note", "side-note"])
                .iter()
                .map(|span| chars[span.char_start..span.char_end].iter().collect())
                .collect()
        };
        for text in [
            "<note>\u{4f60}</note>",
            "<note a='>' b=\"/>\">x</note  >",
            "<note><note>x</note>y</note>",
            "<note \n/>",
            "<note/><side-note>x</side-note>",
            // Whatever is inside either of two that overlap.
            "<note>x<side-note>y</note>z</side-note>",
        ] {
            let around = format!("\u{4f60}<{text} {text}!");
            assert_eq!(blocks(&around), [text, text], "{text}");
        }
        for unclosed in ["<note>x</other>", "<note>", "<note a=\"b>c</note>"] {
            let text = format!("<{unclosed} !");
            assert_eq!(blocks(&text), [&text[1..]], "{unclosed}");
        }
        // Stray `</side-note>` with no prior `<side-note>` pulls the start back to byte 0.
        assert_eq!(
            blocks("<<note>x</other></side-note> !"),
            ["<<note>x</other></side-note> !"]
        );
        for stray in ["</note>", "note>x</note>"] {
            assert_eq!(blocks(stray), [stray], "{stray}");
        }
        for text in [
            "",
            "<",
            "<notes>x</notes>",
            "< note>x",
            "<note",
            "<note.x>",
            "<Note>x",
            "<other note>x",
        ] {
            assert_eq!(blocks(text), [""; 0], "{text}");
        }
    }

    #[test]
    fn memory_blocks_are_removed_wherever_they_appear_including_nested() {
        for (raw, want) in [
            ("a<siltbed_memory>x</siltbed_memory>b", "ab"),
            (
                "a<siltbed_memory v=\"1\">x\n</siltbed_memory>b<siltbed_memory>y</siltbed_memory>",
                "ab",
            ),
            ("a<siltbed_memory>never closed", "a"),
            ("a<siltbed_memory", "a"),
            ("a</siltbed_memory>b", "ab"),
            (
                "<siltbed_memory_x>kept</siltbed_memory_x>",
                "<siltbed_memory_x>kept</siltbed_memory_x>",
            ),
            ("nothing here", "nothing here"),
            // Nested memory blocks must not leave the outer tail behind.
            (
                "A<siltbed_memory>outer<siltbed_memory>inner</siltbed_memory>tail</siltbed_memory>B",
                "AB",
            ),
            (
                "A<siltbed_memory>1<siltbed_memory>2<siltbed_memory>3</siltbed_memory>4</siltbed_memory>5</siltbed_memory>B",
                "AB",
            ),
            // Unclosed outer block strips to the end even when inner blocks close.
            (
                "A<siltbed_memory>outer<siltbed_memory>inner</siltbed_memory>tail",
                "A",
            ),
            // Stray closing tag before a nested block.
            (
                "A</siltbed_memory><siltbed_memory>x<siltbed_memory>y</siltbed_memory>z</siltbed_memory>B",
                "AB",
            ),
            // Similar tag name inside an open block does not alter nesting depth.
            (
                "A<siltbed_memory>x<siltbed_memory_x>y</siltbed_memory>B",
                "AB",
            ),
        ] {
            assert_eq!(strip_memory_blocks(raw), want, "{raw}");
        }
    }

    #[test]
    fn removing_blocks_never_assembles_a_new_one() {
        for inner in [
            "<siltbed_memory>x</siltbed_memory>",
            "<siltbed_memory>a<siltbed_memory>b</siltbed_memory>c</siltbed_memory>",
            MEMORY_CLOSE,
        ] {
            let mut tag = inner.to_string();
            // Every layer takes a round to remove, so the rounds run out on the way.
            for depth in 0..=2 * MAX_STRIP_ROUNDS {
                let out = strip_memory_blocks(&format!("before <siltbed_{tag}memory>secret"));
                assert!(
                    !out.contains(MEMORY_OPEN) && !out.contains(MEMORY_CLOSE),
                    "{depth} {out}"
                );
                assert!(out.starts_with("before "), "{depth} {out}");
                tag = format!("</siltbed_{tag}memory>");
            }
        }
    }

    #[test]
    fn shapes_name_fields_and_types_but_no_values_and_stay_bounded() {
        // Longer than any name of a field, so it may be data.
        const LONG: &str = "abcdefghijklmnopqrstuvwxyz0123456789_abcd";
        let value = json!({
            "type": "mystery", "n": 1, "ok": true, "none": null,
            "items": [{"path": "/secret"}], "/Users/me/file": "x", LONG: "x", "deep": {"a": {"b": {"c": 1}}},
        });
        let shape = shape_of_json(value.to_string().as_bytes()).unwrap();
        assert!(
            ["secret", "Users", "mystery", LONG]
                .iter()
                .all(|value| !shape.contains(value))
        );
        assert!(
            shape.contains("type:str") && shape.contains("items:[{path:str}]"),
            "{shape}"
        );
        assert!(is_valid_issue_shape(&shape), "{shape}");

        let wide: serde_json::Map<String, Value> =
            (0..500).map(|i| (format!("key_{i}"), json!("v"))).collect();
        let wide_shape = shape_of_json(Value::Object(wide).to_string().as_bytes()).unwrap();
        assert!(is_valid_issue_shape(&wide_shape));
        assert_eq!(wide_shape.len(), MAX_SHAPE_CHARS);

        // 16 MiB object of tiny entries streams in bounded memory.
        let mut huge_map = String::with_capacity(16 * 1024 * 1024);
        huge_map.push('{');
        let mut i = 0usize;
        while huge_map.len() < 16 * 1024 * 1024 - 32 {
            if i > 0 {
                huge_map.push(',');
            }
            let _ = write!(huge_map, "\"a{i}\":0");
            i += 1;
        }
        huge_map.push('}');
        let huge_shape = shape_of_json(huge_map.as_bytes()).unwrap();
        assert!(is_valid_issue_shape(&huge_shape));
        assert!(huge_shape.starts_with("{a0:num,"));

        // 16 MiB array of `{}` streams in bounded memory.
        let count = (16 * 1024 * 1024 - 16) / 3;
        let mut huge_arr = String::with_capacity(16 * 1024 * 1024);
        huge_arr.push('[');
        for j in 0..count {
            if j > 0 {
                huge_arr.push(',');
            }
            huge_arr.push_str("{}");
        }
        huge_arr.push(']');
        assert_eq!(shape_of_json(huge_arr.as_bytes()).as_deref(), Some("[{}]"));

        // Invalid JSON returns None.
        assert_eq!(shape_of_json(b"{broken"), None);
    }

    #[test]
    fn blocks_are_joined_by_newlines_except_inside_a_memory_block() {
        for (blocks, want) in [
            (&["a", "b", ""][..], "a\nb\n"),
            (&["", ""], "\n"),
            (&["a", "<siltbed_memory>x</siltbed_memory>", "b"], "a\n\nb"),
            (
                &[
                    "a<siltbed_memory>x</siltbed_memory>",
                    "<siltbed_memory>y</siltbed_memory>b",
                ],
                "a\nb",
            ),
            (
                &["a<siltbed_memory>x</siltbed_memory>", "</siltbed_memory>b"],
                "a\nb",
            ),
            (&["a<siltbed_memory>x", "y", "</siltbed_memory>b"], "ab"),
            (&["a<siltbed_", "memory>x</siltbed_", "memory>b"], "ab"),
            (&["a<siltbed_memory", "s>b"], "a<siltbed_memorys>b"),
        ] {
            let owned: Vec<String> = blocks.iter().map(|&block| block.to_owned()).collect();
            assert_eq!(
                strip_memory_blocks(&join_blocks(owned, &[])),
                want,
                "{blocks:?}"
            );
        }
    }

    #[test]
    fn a_tag_is_found_wherever_the_blocks_of_a_message_split_it() {
        const TAGS: &[&str] = &["note", "side-note"];
        let quoted = |text: &str| -> String {
            let chars: Vec<char> = text.chars().collect();
            let spans = tag_blocks(text, TAGS);
            let quoted = spans
                .iter()
                .flat_map(|span| &chars[span.char_start..span.char_end]);
            quoted.filter(|c| **c != '\n').collect()
        };
        for whole in [
            "你<note>好</note>!",
            "a<side-note b=\"> <note>\" />c<note d>e</note >f",
            "a<note>b<side-note>c</note>d</side-note>e",
            "a<note>b<siltbed_memory>c</siltbed_memory>d</note>e",
            "a<no<siltbed_memory>b</siltbed_memory>te>c</no</siltbed_memory>te>d",
            "a<note b",
        ] {
            let want = quoted(&strip_memory_blocks(whole));
            assert!(!want.is_empty(), "{whole}");
            let mut cuts: Vec<usize> = whole.char_indices().map(|(at, _)| at).collect();
            cuts.push(whole.len());
            for (i, &first) in cuts.iter().enumerate() {
                for &second in &cuts[i..] {
                    let blocks = [&whole[..first], &whole[first..second], &whole[second..]];
                    let joined = join_blocks(blocks.map(str::to_owned).to_vec(), TAGS);
                    let stripped = strip_memory_blocks(&joined);
                    assert_eq!(quoted(&stripped), want, "{blocks:?} {stripped:?}");
                }
            }
        }
        // A tag that is one only if there is something between the blocks counts as well.
        for blocks in [["<note", "x>a</note>"], ["<notes>a<note", "s>b"]] {
            let joined = join_blocks(blocks.map(str::to_owned).to_vec(), TAGS);
            assert!(quoted(&joined).starts_with("<note"), "{joined:?}");
        }
    }

    #[test]
    fn strip_memory_blocks_across_matches_whole_at_every_two_and_three_way_char_split() {
        let samples = [
            "A<siltbed_memory>secret</siltbed_memory>B",
            "你<siltbed_memory>外<siltbed_memory>内</siltbed_memory>尾</siltbed_memory>好",
            "Keep<siltbed_memory>unclosed tail",
            "X<siltbed_<siltbed_memory>in</siltbed_memory>memory>mid</siltbed_memory>Y",
            "A<siltbed_memory_x>ok</siltbed_memory_x><siltbed_memory>drop</siltbed_memory>B",
        ];

        for whole in samples {
            let want = strip_memory_blocks(whole);
            let boundaries: Vec<usize> = whole
                .char_indices()
                .map(|(i, _)| i)
                .chain(std::iter::once(whole.len()))
                .collect();

            // Every 2-way split at every character boundary.
            for &i in &boundaries {
                let parts = strip_memory_blocks_across(&[&whole[..i], &whole[i..]]);
                assert_eq!(parts.len(), 2);
                assert_eq!(parts.concat(), want, "2-split at {i} in {whole:?}");
            }

            // Every 3-way split at every pair of character boundaries.
            for (idx_a, &a) in boundaries.iter().enumerate() {
                for &b in &boundaries[idx_a..] {
                    let parts =
                        strip_memory_blocks_across(&[&whole[..a], &whole[a..b], &whole[b..]]);
                    assert_eq!(parts.len(), 3);
                    assert_eq!(parts.concat(), want, "3-split at ({a},{b}) in {whole:?}");

                    let blocks = [&whole[..a], &whole[a..b], &whole[b..]].map(str::to_owned);
                    let joined = strip_memory_blocks(&join_blocks(blocks.to_vec(), &[]));
                    assert_eq!(joined.replace('\n', ""), want, "({a},{b}) in {whole:?}");
                }
            }
        }

        // Split opening tag name across two blocks strips the whole block cleanly.
        assert_eq!(
            strip_memory_blocks_across(&["A<siltbed_", "memory>prior</siltbed_memory>B"]),
            vec!["A".to_owned(), "B".to_owned()]
        );
        // Reassembled open tag with stray closing tag strips the stray close in round 1, then
        // strips the reassembled unclosed block in round 2 (matching `strip_memory_blocks`).
        assert_eq!(
            strip_memory_blocks_across(&[
                "X<siltbed_<siltbed_memory>in</siltbed_memory>",
                "memory>mid</siltbed_memory>Y",
            ]),
            vec!["X".to_owned(), String::new()]
        );
        // When both open and close tags reassemble across blocks, both outer ends survive.
        assert_eq!(
            strip_memory_blocks_across(&[
                "X<siltbed_<siltbed_memory>in</siltbed_memory>",
                "memory>mid</siltbed_<siltbed_memory>in</siltbed_memory>memory>Y",
            ]),
            vec!["X".to_owned(), "Y".to_owned()]
        );
        // Unclosed across blocks drops trailing blocks completely.
        assert_eq!(
            strip_memory_blocks_across(&["A<siltbed_", "memory>x", "y"]),
            vec!["A".to_owned(), String::new(), String::new()]
        );
    }

    #[test]
    fn truncation_keeps_whole_characters() {
        let mut text = "密码".repeat(3);
        assert!(truncate_bytes(&mut text, 7));
        assert_eq!(text, "密码");
        assert!(!truncate_bytes(&mut text, 6));
    }

    #[test]
    fn tag_blocks_caps_at_1024_spans_covering_tail_from_1024th_start() {
        // 1024 disjoint spans stay exact.
        let mut exact = String::new();
        for i in 0..1024 {
            if i > 0 {
                exact.push(' ');
            }
            exact.push_str("<note/>");
        }
        exact.push_str(" tail");
        let exact_spans = tag_blocks(&exact, &["note"]);
        assert_eq!(exact_spans.len(), 1024);
        assert_eq!(exact_spans[1023], QuotedSpan::new(1023 * 8, 1023 * 8 + 7));

        // Adjacent tags on the 1024th span still merge without exceeding 1024.
        let mut touching = exact.trim_end_matches(" tail").to_owned();
        touching.push_str("<note/> tail");
        let touching_spans = tag_blocks(&touching, &["note"]);
        assert_eq!(touching_spans.len(), 1024);
        assert_eq!(
            touching_spans[1023],
            QuotedSpan::new(1023 * 8, 1023 * 8 + 14)
        );

        // 1025 disjoint spans merge everything from the 1024th span's start to EOF.
        let mut over = String::new();
        for i in 0..1025 {
            if i > 0 {
                over.push('中');
            }
            over.push_str("<note/>");
        }
        over.push_str(" 保留尾巴");
        let over_spans = tag_blocks(&over, &["note"]);
        assert_eq!(over_spans.len(), 1024);
        assert_eq!(over_spans[0], QuotedSpan::new(0, 7));
        assert_eq!(over_spans[1022], QuotedSpan::new(1022 * 8, 1022 * 8 + 7));
        assert_eq!(
            over_spans[1023],
            QuotedSpan::new(1023 * 8, over.chars().count())
        );
    }

    /// Independent reference implementation written directly from `VENDOR_FORMATS.md` §0 and
    /// §3.12 prose: collects all tags up front, walks each tag name's token stream with lookahead
    /// helpers (`consume_keyed` and `consume_unkeyed`), unions all byte ranges (including
    /// retroactive stray-close coverage), and applies the 1024-span cap at the end.
    #[allow(clippy::too_many_lines)]
    fn reference_tag_blocks(text: &str, names: &[&str]) -> Vec<QuotedSpan> {
        fn consume_keyed(tags: &[&Tag<'_>], open_idx: usize, id: IdAttr<'_>) -> Option<usize> {
            let IdAttr::Valid(want) = id else {
                return None;
            };
            for (j, tag) in tags.iter().enumerate().skip(open_idx + 1) {
                if let TagKind::Close(IdAttr::Valid(got)) = tag.kind
                    && got == want
                {
                    return Some(j);
                }
            }
            None
        }

        fn consume_unkeyed(tags: &[&Tag<'_>], open_idx: usize) -> Option<usize> {
            let mut depth = 1usize;
            let mut j = open_idx + 1;
            while j < tags.len() {
                match tags[j].kind {
                    TagKind::Open(IdAttr::None) => {
                        depth += 1;
                        j += 1;
                    }
                    TagKind::Open(id) => {
                        let close_j = consume_keyed(tags, j, id)?;
                        j = close_j + 1;
                    }
                    TagKind::Close(IdAttr::None) => {
                        depth -= 1;
                        if depth == 0 {
                            return Some(j);
                        }
                        j += 1;
                    }
                    TagKind::Close(_) | TagKind::Empty => {
                        j += 1;
                    }
                }
            }
            None
        }

        let all_tags: Vec<Tag<'_>> = find_tags(text, names).collect();
        let mut ranges: Vec<Range<usize>> = Vec::new();

        for target in 0..names.len() {
            let tags: Vec<&Tag<'_>> = all_tags.iter().filter(|t| t.name == target).collect();
            let mut first_open: Option<usize> = None;
            let mut stray_range: Option<Range<usize>> = None;
            let mut idx = 0usize;

            while idx < tags.len() {
                let tag = tags[idx];
                match tag.kind {
                    TagKind::Open(id) => {
                        if first_open.is_none() {
                            first_open = Some(tag.range.start);
                        }
                        let close_idx = match id {
                            IdAttr::None => consume_unkeyed(&tags, idx),
                            IdAttr::Valid(_) | IdAttr::Invalid => consume_keyed(&tags, idx, id),
                        };
                        if let Some(end_idx) = close_idx {
                            ranges.push(tag.range.start..tags[end_idx].range.end);
                            idx = end_idx + 1;
                        } else {
                            ranges.push(tag.range.start..text.len());
                            break;
                        }
                    }
                    TagKind::Empty => {
                        ranges.push(tag.range.clone());
                        idx += 1;
                    }
                    TagKind::Close(_) => {
                        match &mut stray_range {
                            None => {
                                let start = first_open.unwrap_or(0);
                                stray_range = Some(start..tag.range.end);
                            }
                            Some(r) => r.end = tag.range.end,
                        }
                        idx += 1;
                    }
                }
            }
            if let Some(stray) = stray_range {
                ranges.push(stray);
            }
        }

        ranges.sort_unstable_by_key(|r| r.start);
        let mut merged: Vec<Range<usize>> = Vec::new();
        for range in ranges {
            if range.start >= range.end {
                continue;
            }
            if let Some(last) = merged.last_mut()
                && range.start <= last.end
            {
                last.end = last.end.max(range.end);
            } else {
                merged.push(range);
            }
        }
        if merged.len() > MAX_QUOTED_SPANS {
            merged.truncate(MAX_QUOTED_SPANS);
            if let Some(last) = merged.last_mut() {
                last.end = text.len();
            }
        }
        let mut spans = Vec::with_capacity(merged.len());
        let (mut bytes, mut chars) = (0usize, 0usize);
        for range in merged {
            chars += text[bytes..range.start].chars().count();
            let char_start = chars;
            chars += text[range.start..range.end].chars().count();
            bytes = range.end;
            spans.push(QuotedSpan::new(char_start, chars));
        }
        spans
    }

    #[test]
    fn tag_blocks_id_pairing_stray_close_and_cap_retroactive_merge() {
        let blocks = |text: &str, names: &[&str]| -> Vec<String> {
            let chars: Vec<char> = text.chars().collect();
            tag_blocks(text, names)
                .iter()
                .map(|span| chars[span.char_start..span.char_end].iter().collect())
                .collect()
        };

        // Matching keyed open/close leaves surrounding and intermediate user text free.
        assert_eq!(
            blocks(
                "u0 <note id=\"1\">a </note> <note> b</note id=\"1\"> u1 <note id='2'>c</note id='2'> u2",
                &["note"]
            ),
            vec![
                "<note id=\"1\">a </note> <note> b</note id=\"1\">",
                "<note id='2'>c</note id='2'>",
            ]
        );
        // Unquoted `id` values and whitespace around `=` match identically.
        assert_eq!(
            blocks("u0 <note id = abc>x</note id=abc> u1", &["note"]),
            vec!["<note id = abc>x</note id=abc>"]
        );
        // Mismatched or missing close `id`, or unreadable open `id`, runs to EOF.
        for unclosed in [
            "u <note id=\"1\">a</note> tail",
            "u <note id=\"1\">a</note id=\"2\"> tail",
            "u <note id=\"\">a</note id=\"\"> tail",
            "u <note id>a</note id> tail",
            "u <note id=\"1\" id=\"1\">a</note id=\"1\"> tail",
            "u <note ID=\"1\">a</note ID=\"1\"> tail",
            "u <note id=\"1\"x>a</note id=\"1\"> tail",
            "u <note id=\"a<b\">a</note id=\"a<b\"> tail",
        ] {
            assert_eq!(
                blocks(unclosed, &["note"]),
                vec![&unclosed[2..]],
                "{unclosed}"
            );
        }

        // Stray closing tag without prior open covers from start of text; with prior open covers
        // from first open; stray close both before and after open covers from byte 0 to last stray.
        assert_eq!(
            blocks("secret </note> tail", &["note"]),
            vec!["secret </note>"]
        );
        assert_eq!(
            blocks("a </note> b <note>x</note> c", &["note"]),
            vec!["a </note>", "<note>x</note>"]
        );
        assert_eq!(
            blocks("a <note>x</note> mid </note> c", &["note"]),
            vec!["<note>x</note> mid </note>"]
        );
        assert_eq!(
            blocks("a </note> b <note>x</note> c </note> d", &["note"]),
            vec!["a </note> b <note>x</note> c </note>"]
        );
        // Self-closing `<note/>` is not an opening tag, so a later stray close covers from byte 0.
        assert_eq!(
            blocks("prefix <note/> mid </note> tail", &["note"]),
            vec!["prefix <note/> mid </note>"]
        );

        // Stray close after > 1024 disjoint spans still scans to EOF and merges retroactively.
        let many_a = "<a/> ".repeat(1_025);
        let retro_no_open = format!("pre {many_a}</b> tail");
        assert_eq!(
            blocks(&retro_no_open, &["a", "b"]),
            vec![format!("pre {many_a}</b>")]
        );
        assert_eq!(
            tag_blocks(&retro_no_open, &["a", "b"]),
            reference_tag_blocks(&retro_no_open, &["a", "b"])
        );

        let retro_from_mid = format!("{}<b>x</b> {}</b> tail", "<a/> ".repeat(500), many_a);
        let mid_spans = tag_blocks(&retro_from_mid, &["a", "b"]);
        assert_eq!(mid_spans.len(), 501);
        assert_eq!(
            mid_spans,
            reference_tag_blocks(&retro_from_mid, &["a", "b"])
        );

        // Stray close whose `first_open` is past the 1024th span keeps the 1024-span cap to EOF.
        let retro_after_cap = format!("{many_a}<b>x</b> mid </b> tail");
        let after_cap_spans = tag_blocks(&retro_after_cap, &["a", "b"]);
        assert_eq!(after_cap_spans.len(), MAX_QUOTED_SPANS);
        assert_eq!(
            after_cap_spans,
            reference_tag_blocks(&retro_after_cap, &["a", "b"])
        );

        // `join_blocks` splitting an `id` inside open or close tags still pairs them.
        let keyed_whole = "u0 <note id=\"k123\">pasted </note> body</note id=\"k123\"> u1";
        let want = blocks(keyed_whole, &["note"]);
        assert_eq!(
            want,
            vec!["<note id=\"k123\">pasted </note> body</note id=\"k123\">"]
        );
        for (cut, _) in keyed_whole.char_indices() {
            let joined = join_blocks(
                vec![keyed_whole[..cut].to_owned(), keyed_whole[cut..].to_owned()],
                &["note"],
            );
            let got: Vec<String> = blocks(&joined, &["note"])
                .into_iter()
                .map(|s| s.replace('\n', ""))
                .collect();
            assert_eq!(got, want, "cut={cut} joined={joined:?}");
        }
    }

    #[test]
    fn tag_blocks_unkeyed_nesting_with_keyed_inner_blocks_and_closes() {
        let blocks = |text: &str, names: &[&str]| -> Vec<String> {
            let chars: Vec<char> = text.chars().collect();
            tag_blocks(text, names)
                .iter()
                .map(|span| chars[span.char_start..span.char_end].iter().collect())
                .collect()
        };

        // Inner keyed block inside unkeyed outer ignores unkeyed closes until its own id closes,
        // then returns to unkeyed depth counting.
        let nested_ok = "<pasted_content><pasted_content id='a'>x</pasted_content></pasted_content>\n\nBODY\n\n<pasted_content><pasted_content></pasted_content id='a'></pasted_content>";
        assert_eq!(blocks(nested_ok, &["pasted_content"]), vec![nested_ok]);

        // Inner keyed block closed by wrong id never closes -> runs to EOF.
        let nested_mismatch = "<pasted_content><pasted_content id='a'>x</pasted_content id='b'></pasted_content>\n\nBODY";
        assert_eq!(
            blocks(nested_mismatch, &["pasted_content"]),
            vec![nested_mismatch]
        );

        // Inner keyed block with unreadable id never closes -> runs to EOF.
        let nested_malformed =
            "<pasted_content><pasted_content id=''>x</pasted_content></pasted_content>\n\nBODY";
        assert_eq!(
            blocks(nested_malformed, &["pasted_content"]),
            vec![nested_malformed]
        );

        // Closing the inner keyed block must NOT close the outer unkeyed block.
        let outer_still_open =
            "pre <pasted_content><pasted_content id='a'>x</pasted_content id='a'> BODY";
        assert_eq!(
            blocks(outer_still_open, &["pasted_content"]),
            vec![&outer_still_open[4..]]
        );

        // Once the outer unkeyed block also closes, text after it is free.
        let outer_closed_later = "pre <pasted_content><pasted_content id='a'>x</pasted_content id='a'> mid </pasted_content> FREE";
        assert_eq!(
            blocks(outer_closed_later, &["pasted_content"]),
            vec![
                "<pasted_content><pasted_content id='a'>x</pasted_content id='a'> mid </pasted_content>"
            ]
        );

        // Keyed or unreadable closing tags do not decrement unkeyed depth.
        for ignored_close in [
            "pre <pasted_content>x</pasted_content id='a'> BODY",
            "pre <pasted_content>x</pasted_content id=''> BODY",
        ] {
            assert_eq!(
                blocks(ignored_close, &["pasted_content"]),
                vec![&ignored_close[4..]],
                "{ignored_close}"
            );
        }

        // Unkeyed depth 2 with inner keyed block resumes at depth 2 after inner id closes.
        let depth2 =
            "u0 <note><note><note id='a'>x</note></note></note id='a'></note> inside </note> u1";
        assert_eq!(
            blocks(depth2, &["note"]),
            vec!["<note><note><note id='a'>x</note></note></note id='a'></note> inside </note>"]
        );
    }

    #[test]
    fn tag_blocks_exhaustive_up_to_length_6_matches_reference() {
        const ALPHABET: &[&str] = &[
            "<a>",
            "<a id='a'>",
            "<a id='b'>",
            "<a id=''>",
            "</a>",
            "</a id='a'>",
            "</a id='b'>",
            "</a id=''>",
            "<a/>",
        ];
        const BASE: usize = ALPHABET.len();
        const NAMES: &[&str] = &["a"];

        let mut buf = String::with_capacity(96);
        let mut total = 0usize;
        for len in 1..=6usize {
            let count = BASE.pow(u32::try_from(len).unwrap());
            for mut code in 0..count {
                buf.clear();
                buf.push('x');
                for _ in 0..len {
                    buf.push_str(ALPHABET[code % BASE]);
                    buf.push('x');
                    code /= BASE;
                }
                assert_eq!(
                    tag_blocks(&buf, NAMES),
                    reference_tag_blocks(&buf, NAMES),
                    "len={len} text={buf:?}"
                );
                total += 1;
            }
        }
        assert_eq!(total, 9 + 81 + 729 + 6_561 + 59_049 + 531_441);
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn tag_blocks_streaming_matches_reference_per_tag_union_on_random_inputs() {
        const NAMES: &[&str] = &["a", "b-c", "SKILL"];
        const TOKENS: &[&str] = &[
            "<a>",
            "</a>",
            "<a/>",
            "<a x='>'>",
            "<a id=\"1\">",
            "</a id=\"1\">",
            "<a id=\"2\">",
            "</a id=\"2\">",
            "<a id='1'>",
            "</a id=1>",
            "<a id=\"\">",
            "<a id>",
            "<a id=\"1\" id=\"1\">",
            "<a ID=\"1\">",
            "<a id=\"1\"x>",
            "</a id=\"\">",
            "</a id>",
            "</a ID=\"1\">",
            "<b-c>",
            "</b-c  >",
            "<b-c/>",
            "<b-c id=\"k\">",
            "</b-c id=\"k\">",
            "</b-c id=\"m\">",
            "</b-c id=\"\">",
            "<SKILL>",
            "</SKILL>",
            "<SKILL/>",
            "<SKILL id=\"s\">",
            "</SKILL id=\"s\">",
            "</SKILL id=\"t\">",
            "<SKILL",
            "<",
            ">",
            "</a",
            "</a <a/>",
            "<other>",
            " ",
            "x",
            "中",
            "\"<a/>\"",
        ];

        let mut state = 0x5117_BED0_7A65_1234_u64;
        let mut next = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };

        let mut unkeyed_nested_keyed = 0usize;
        let mut same_id_repeated = 0usize;
        let mut id_mismatch = 0usize;
        let mut unreadable_id = 0usize;
        let mut interleaved_names = 0usize;

        for seed in 0..3_000 {
            let len = usize::try_from(next() % 48).unwrap() + 1;
            let mut text = String::new();
            for _ in 0..len {
                let idx = usize::try_from(next() % (TOKENS.len() as u64)).unwrap();
                text.push_str(TOKENS[idx]);
            }

            // Track coverage of the tricky structural interactions generated in `text`.
            let tags: Vec<Tag<'_>> = find_tags(&text, NAMES).collect();
            let mut open_unkeyed = [0usize; 3];
            let mut waiting_valid: [Option<&str>; 3] = [None; 3];
            let mut waiting_invalid = [false; 3];
            for tag in &tags {
                let n = tag.name;
                let another_open = (0..NAMES.len()).any(|other| {
                    other != n
                        && (open_unkeyed[other] > 0
                            || waiting_valid[other].is_some()
                            || waiting_invalid[other])
                });
                if another_open {
                    interleaved_names += 1;
                }
                match tag.kind {
                    TagKind::Open(id) => {
                        if matches!(id, IdAttr::Invalid) {
                            unreadable_id += 1;
                        }
                        if let Some(w) = waiting_valid[n] {
                            if id == IdAttr::Valid(w) {
                                same_id_repeated += 1;
                            }
                        } else if !waiting_invalid[n] {
                            match id {
                                IdAttr::None => open_unkeyed[n] += 1,
                                IdAttr::Valid(v) => {
                                    if open_unkeyed[n] > 0 {
                                        unkeyed_nested_keyed += 1;
                                    }
                                    waiting_valid[n] = Some(v);
                                }
                                IdAttr::Invalid => {
                                    if open_unkeyed[n] > 0 {
                                        unkeyed_nested_keyed += 1;
                                    }
                                    waiting_invalid[n] = true;
                                }
                            }
                        }
                    }
                    TagKind::Close(cid) => {
                        if matches!(cid, IdAttr::Invalid) {
                            unreadable_id += 1;
                        }
                        if let Some(w) = waiting_valid[n] {
                            if cid == IdAttr::Valid(w) {
                                waiting_valid[n] = None;
                            } else if matches!(cid, IdAttr::Valid(_)) {
                                id_mismatch += 1;
                            }
                        } else if !waiting_invalid[n] && open_unkeyed[n] > 0 {
                            match cid {
                                IdAttr::None => open_unkeyed[n] -= 1,
                                IdAttr::Valid(_) | IdAttr::Invalid => id_mismatch += 1,
                            }
                        }
                    }
                    TagKind::Empty => {}
                }
            }

            assert_eq!(
                tag_blocks(&text, NAMES),
                reference_tag_blocks(&text, NAMES),
                "seed={seed} text={text:?}"
            );
        }

        assert!(
            unkeyed_nested_keyed >= 100
                && same_id_repeated >= 100
                && id_mismatch >= 100
                && unreadable_id >= 100
                && interleaved_names >= 500,
            "insufficient random tag coverage: unkeyed_nested_keyed={unkeyed_nested_keyed} same_id_repeated={same_id_repeated} id_mismatch={id_mismatch} unreadable_id={unreadable_id} interleaved_names={interleaved_names}"
        );

        // Also compare above the 1024-span cap with random open/empty/close/id interleaving,
        // including stray closes appearing past the 1024th span.
        let cap_tokens: &[&str] = &[
            "<a/> ",
            "<b-c/> ",
            "<a>x</a> ",
            "<a><a id=\"1\">x</a id=\"1\"></a> ",
            "<b-c id=\"1\">x</b-c id=\"1\"> ",
            "</a> ",
            "</b-c> ",
            "</SKILL> ",
            "<SKILL>x</SKILL> ",
        ];
        for seed in 0..16 {
            let mut text = String::new();
            for _ in 0..2_600 {
                let idx = usize::try_from(next() % (cap_tokens.len() as u64)).unwrap();
                text.push_str(cap_tokens[idx]);
            }
            let got = tag_blocks(&text, NAMES);
            let want = reference_tag_blocks(&text, NAMES);
            assert!(got.len() <= MAX_QUOTED_SPANS, "seed={seed}");
            assert_eq!(got, want, "large seed={seed}");
        }
    }

    #[test]
    fn tag_blocks_strip_and_join_stay_bounded_and_fast_on_pathological_inputs() {
        use std::time::{Duration, Instant};

        let empty_tags = "<note/>".repeat(200_000);
        let t0 = Instant::now();
        let spans = tag_blocks(&empty_tags, &["note"]);
        assert_eq!(spans, vec![QuotedSpan::new(0, empty_tags.len())]);
        assert!(t0.elapsed() < Duration::from_secs(1));

        let disjoint_open_close = "<note>a</note> ".repeat(5_000);
        let t1 = Instant::now();
        let spans = tag_blocks(&disjoint_open_close, &["note"]);
        assert_eq!(spans.len(), MAX_QUOTED_SPANS);
        assert_eq!(
            spans[MAX_QUOTED_SPANS - 1].char_end,
            disjoint_open_close.len()
        );
        assert!(t1.elapsed() < Duration::from_secs(1));

        for frag in [
            "<note".repeat(200_000),
            "<".repeat(500_000),
            format!("</note {}", "a=\"</note b=' \" c=' \" ' ".repeat(50_000)),
        ] {
            let t = Instant::now();
            assert_eq!(tag_blocks(&frag, &["note"]), Vec::<QuotedSpan>::new());
            assert!(t.elapsed() < Duration::from_secs(1));
        }

        for mem in [
            "</siltbed_memory>".repeat(100_000),
            "<siltbed_memory>x</siltbed_memory>".repeat(100_000),
        ] {
            let t = Instant::now();
            assert_eq!(strip_memory_blocks(&mem), "");
            assert!(t.elapsed() < Duration::from_secs(1));
        }

        // Single block returns immediately without scanning tags.
        let t_single = Instant::now();
        let single_out = join_blocks(vec![empty_tags.clone()], &["note"]);
        assert_eq!(single_out.len(), empty_tags.len());
        assert!(t_single.elapsed() < Duration::from_millis(50));

        // 50,000 tiny blocks join quickly without quadratic scanning.
        let many: Vec<String> = (0..50_000)
            .map(|i| {
                if i % 3 == 0 {
                    "</siltbed_memory>".to_owned()
                } else {
                    "x".to_owned()
                }
            })
            .collect();
        let t_many = Instant::now();
        let joined = join_blocks(many, &["note"]);
        assert!(joined.len() > 50_000);
        assert!(t_many.elapsed() < Duration::from_secs(1));
    }

    // Independent range-based reference helpers for `strip_memory_blocks` and `join_blocks`.
    fn ref_strip_once(text: &str) -> Vec<Range<usize>> {
        let mut kept = Vec::new();
        let mut depth = 0usize;
        let mut seg_start = Some(0usize);
        let mut pos = 0usize;
        while let Some(found) = text[pos..].find('<') {
            let at = pos + found;
            let rest = &text[at..];
            if let Some(after) = rest.strip_prefix(MEMORY_OPEN) {
                if !after.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_' || c == '-') {
                    kept.extend(seg_start.take().map(|start| start..at));
                    depth += 1;
                }
                pos = at + MEMORY_OPEN.len();
            } else if rest.starts_with(MEMORY_CLOSE) {
                kept.extend(seg_start.take().map(|start| start..at));
                depth = depth.saturating_sub(1);
                pos = at + MEMORY_CLOSE.len();
                seg_start = (depth == 0).then_some(pos);
            } else {
                pos = at + 1;
            }
        }
        kept.extend(seg_start.map(|start| start..text.len()));
        kept
    }

    fn ref_slice(text: &str, ranges: &[Range<usize>]) -> String {
        ranges.iter().map(|r| &text[r.clone()]).collect()
    }

    fn ref_project(prev: &[Range<usize>], sub: &[Range<usize>]) -> Vec<Range<usize>> {
        let mut out = Vec::new();
        let (mut pi, mut p_off) = (0usize, 0usize);
        for s in sub {
            if s.is_empty() {
                continue;
            }
            while pi < prev.len() && p_off + prev[pi].len() <= s.start {
                p_off += prev[pi].len();
                pi += 1;
            }
            let (mut cur_pi, mut cur_off) = (pi, p_off);
            while cur_pi < prev.len() && cur_off < s.end {
                let p = &prev[cur_pi];
                let lo = s.start.max(cur_off) - cur_off;
                let hi = s.end.min(cur_off + p.len()) - cur_off;
                if lo < hi {
                    out.push((p.start + lo)..(p.start + hi));
                }
                if cur_off + p.len() <= s.end {
                    cur_off += p.len();
                    cur_pi += 1;
                } else {
                    break;
                }
            }
            pi = cur_pi;
            p_off = cur_off;
        }
        out
    }

    fn ref_kept(text: &str) -> Vec<Range<usize>> {
        let mut kept = ref_strip_once(text);
        let len: usize = kept.iter().map(Range::len).sum();
        if len == text.len() || len == 0 {
            return kept;
        }
        let mut cur = ref_slice(text, &kept);
        for _ in 0..MAX_STRIP_ROUNDS {
            let next = ref_strip_once(&cur);
            let next_len: usize = next.iter().map(Range::len).sum();
            if next_len == cur.len() {
                return kept;
            }
            kept = ref_project(&kept, &next);
            if next_len == 0 {
                return kept;
            }
            cur = ref_slice(&cur, &next);
        }
        if let Some(at) = [cur.find(MEMORY_OPEN), cur.find(MEMORY_CLOSE)]
            .into_iter()
            .flatten()
            .min()
        {
            kept = ref_project(&kept, std::slice::from_ref(&(0..at)));
        }
        kept
    }

    fn ref_join(blocks: &[String], tags: &[&str]) -> String {
        let whole = blocks.concat();
        let kept = ref_kept(&whole);
        let kept_text = ref_slice(&whole, &kept);
        let found_tags: Vec<Tag> = find_tags(&kept_text, tags).collect();
        let mut out = String::new();
        let mut at = 0usize;
        let (mut ri, mut kept_before) = (0usize, 0usize);
        for (i, block) in blocks.iter().enumerate() {
            while kept.get(ri).is_some_and(|r| r.end < at) {
                kept_before += kept[ri].len();
                ri += 1;
            }
            let in_tag = |pos: usize| {
                found_tags
                    .get(found_tags.partition_point(|t| t.range.end <= pos))
                    .is_some_and(|t| t.range.start < pos)
            };
            if i > 0
                && let Some(r) = kept.get(ri).filter(|r| r.start <= at)
                && !in_tag(kept_before + at - r.start)
                && !out.ends_with(MEMORY_OPEN)
            {
                out.push('\n');
            }
            out.push_str(block);
            at += block.len();
        }
        out
    }

    #[test]
    fn strip_and_join_streaming_matches_reference_on_random_inputs() {
        const TAGS: &[&str] = &["note", "side-note"];
        const TOKENS: &[&str] = &[
            "<siltbed_memory>",
            "</siltbed_memory>",
            "<siltbed_memory_x>",
            "<siltbed_",
            "memory>",
            "<note>",
            "</note>",
            "<side-note/>",
            "a",
            "中",
            "",
        ];

        let mut state = 0x5117_BED0_5712_9999_u64;
        let mut next = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };

        for seed in 0..1_000 {
            let n_blocks = usize::try_from(next() % 5).unwrap() + 1;
            let mut blocks = Vec::with_capacity(n_blocks);
            for _ in 0..n_blocks {
                let n_toks = usize::try_from(next() % 6).unwrap();
                let mut b = String::new();
                for _ in 0..n_toks {
                    let idx = usize::try_from(next() % (TOKENS.len() as u64)).unwrap();
                    b.push_str(TOKENS[idx]);
                }
                blocks.push(b);
            }
            let whole = blocks.concat();
            let ref_stripped = ref_slice(&whole, &ref_kept(&whole));
            assert_eq!(
                strip_memory_blocks(&whole),
                ref_stripped,
                "strip seed={seed}"
            );

            let mut in_place = whole.clone();
            strip_memory_blocks_in_place(&mut in_place);
            assert_eq!(in_place, ref_stripped, "in_place seed={seed}");

            let slices: Vec<&str> = blocks.iter().map(String::as_str).collect();
            let across = strip_memory_blocks_across(&slices);
            assert_eq!(across.len(), blocks.len(), "across len seed={seed}");
            assert_eq!(across.concat(), ref_stripped, "across concat seed={seed}");

            if blocks.len() > 1 {
                assert_eq!(
                    join_blocks(blocks.clone(), TAGS),
                    ref_join(&blocks, TAGS),
                    "join seed={seed} blocks={blocks:?}"
                );
            }
        }
    }
}
