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

struct SpanBuilder<'a> {
    text: &'a str,
    spans: Vec<QuotedSpan>,
    bytes: usize,
    chars: usize,
}

impl<'a> SpanBuilder<'a> {
    const fn new(text: &'a str) -> Self {
        Self {
            text,
            spans: Vec::new(),
            bytes: 0,
            chars: 0,
        }
    }

    fn cap_to_end(&mut self) {
        self.chars += self.text[self.bytes..].chars().count();
        self.bytes = self.text.len();
        if let Some(last) = self.spans.last_mut() {
            last.char_end = self.chars;
        }
    }

    fn would_exceed_cap(&self, start: usize) -> bool {
        self.spans.len() == MAX_QUOTED_SPANS && start > self.bytes
    }

    /// Merge `range` into `spans`. Returns `true` when the [`MAX_QUOTED_SPANS`] cap is exceeded
    /// and the rest of `text` has been folded into the 1024th span.
    fn push(&mut self, range: Range<usize>) -> bool {
        if range.start >= range.end {
            return false;
        }
        if !self.spans.is_empty() && range.start <= self.bytes {
            let to = range.end.max(self.bytes);
            self.chars += self.text[self.bytes..to].chars().count();
            self.bytes = to;
            if let Some(last) = self.spans.last_mut() {
                last.char_end = self.chars;
            }
            return false;
        }
        if self.spans.len() == MAX_QUOTED_SPANS {
            self.cap_to_end();
            return true;
        }
        let char_start = self.chars + self.text[self.bytes..range.start].chars().count();
        self.chars = char_start + self.text[range.start..range.end].chars().count();
        self.bytes = range.end;
        self.spans.push(QuotedSpan::new(char_start, self.chars));
        false
    }
}

/// The parts of `text` inside the given tags, each from its opening tag to the matching closing
/// tag, merged on the fly into disjoint character spans. A block that is never closed runs to the
/// end of the text, and once more than [`MAX_QUOTED_SPANS`] disjoint spans occur, everything from
/// the start of the 1024th span to the end of `text` is folded into it (§3.12).
pub(crate) fn tag_blocks(text: &str, names: &[&str]) -> Vec<QuotedSpan> {
    if names.is_empty() || !text.contains('<') {
        return Vec::new();
    }
    // How deeply each tag is nested in itself; a merged block stays open while any depth is > 0.
    let mut depths = vec![0usize; names.len()];
    let mut total_depth = 0usize;
    let mut open_start: Option<usize> = None;
    let mut builder = SpanBuilder::new(text);

    for Tag { name, kind, range } in find_tags(text, names) {
        match kind {
            TagKind::Open => {
                if total_depth == 0 {
                    if builder.would_exceed_cap(range.start) {
                        builder.cap_to_end();
                        return builder.spans;
                    }
                    open_start = Some(range.start);
                }
                depths[name] += 1;
                total_depth += 1;
            }
            TagKind::Empty => {
                if total_depth == 0 && builder.push(range) {
                    return builder.spans;
                }
            }
            TagKind::Close if depths[name] == 0 => {}
            TagKind::Close => {
                depths[name] -= 1;
                total_depth -= 1;
                if total_depth == 0
                    && let Some(start) = open_start.take()
                    && builder.push(start..range.end)
                {
                    return builder.spans;
                }
            }
        }
    }
    if let Some(start) = open_start.take() {
        let _ = builder.push(start..text.len());
    }
    builder.spans
}

struct Tag {
    /// Which of the names it has.
    name: usize,
    kind: TagKind,
    range: Range<usize>,
}

#[derive(Clone, Copy)]
enum TagKind {
    Open,
    Empty,
    Close,
}

/// Iterator yielding all tags in `text` with one of the `names`, in order, without allocating.
struct TagIter<'a> {
    text: &'a str,
    names: &'a [&'a str],
    at: usize,
}

impl Iterator for TagIter<'_> {
    type Item = Tag;

    fn next(&mut self) -> Option<Tag> {
        if self.names.is_empty() {
            return None;
        }
        while let Some(found) = self.text[self.at..].find('<') {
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

/// The tag starting with the `<` at `start`: which of `names` it is, and where it ends. An opening
/// tag that breaks off ends with the text.
fn tag_at(text: &str, start: usize, names: &[&str]) -> Option<(usize, TagKind, usize)> {
    let inside = &text[start + 1..];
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
        let after = rest.trim_start().strip_prefix('>')?;
        return Some((name, TagKind::Close, text.len() - after.len()));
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
            let kind = if before == '/' {
                TagKind::Empty
            } else {
                TagKind::Open
            };
            return Some((name, kind, text.len() - rest.len() + at + 1));
        }
        before = c;
    }
    Some((name, TagKind::Open, text.len()))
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
        for unclosed in [
            "<note>x</other></side-note>",
            "<note>",
            "<note a=\"b>c</note>",
        ] {
            let text = format!("<{unclosed} !");
            assert_eq!(blocks(&text), [&text[1..]], "{unclosed}");
        }
        for text in [
            "",
            "<",
            "</note>",
            "<notes>x</notes>",
            "< note>x",
            "<note",
            "<note.x>",
            "<Note>x",
            "note>x</note>",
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

    /// Independent reference implementation of the per-tag outermost-interval union algorithm,
    /// followed by the 1024-span cap, for differential testing against streaming [`tag_blocks`].
    fn reference_tag_blocks(text: &str, names: &[&str]) -> Vec<QuotedSpan> {
        let mut open = vec![(0usize, 0usize); names.len()];
        let mut ranges = Vec::new();
        for Tag { name, kind, range } in find_tags(text, names) {
            let (depth, start) = &mut open[name];
            match kind {
                TagKind::Open => {
                    if *depth == 0 {
                        *start = range.start;
                    }
                    *depth += 1;
                }
                TagKind::Empty => ranges.push(range),
                TagKind::Close if *depth == 0 => {}
                TagKind::Close => {
                    *depth -= 1;
                    if *depth == 0 {
                        ranges.push(*start..range.end);
                    }
                }
            }
        }
        for (depth, start) in open {
            if depth > 0 {
                ranges.push(start..text.len());
            }
        }
        ranges.sort_unstable_by_key(|r| r.start);
        let mut spans: Vec<QuotedSpan> = Vec::new();
        let (mut bytes, mut chars) = (0usize, 0usize);
        for range in ranges {
            let apart = range.start > bytes || spans.is_empty();
            let from = range.start.max(bytes);
            let to = range.end.max(from);
            let char_start = chars + text[bytes..from].chars().count();
            bytes = to;
            chars = char_start + text[from..to].chars().count();
            match spans.last_mut() {
                Some(last) if !apart => last.char_end = chars,
                _ => spans.push(QuotedSpan::new(char_start, chars)),
            }
        }
        if spans.len() > MAX_QUOTED_SPANS {
            let total_chars = text.chars().count();
            spans.truncate(MAX_QUOTED_SPANS);
            if let Some(last) = spans.last_mut() {
                last.char_end = total_chars;
            }
        }
        spans
    }

    #[test]
    fn tag_blocks_streaming_matches_reference_per_tag_union_on_random_inputs() {
        const NAMES: &[&str] = &["a", "b-c", "SKILL"];
        const TOKENS: &[&str] = &[
            "<a>",
            "</a>",
            "<a/>",
            "<a x='>'>",
            "<b-c>",
            "</b-c  >",
            "<b-c/>",
            "<SKILL>",
            "</SKILL>",
            "<SKILL/>",
            "<SKILL",
            "<",
            ">",
            "</a",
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

        for seed in 0..2_000 {
            let len = usize::try_from(next() % 48).unwrap() + 1;
            let mut text = String::new();
            for _ in 0..len {
                let idx = usize::try_from(next() % (TOKENS.len() as u64)).unwrap();
                text.push_str(TOKENS[idx]);
            }
            assert_eq!(
                tag_blocks(&text, NAMES),
                reference_tag_blocks(&text, NAMES),
                "seed={seed} text={text:?}"
            );
        }

        // Also compare above the 1024-span cap with random open/empty/close interleaving.
        for seed in 0..8 {
            let mut text = String::new();
            for _ in 0..2_600 {
                let idx = usize::try_from(next() % (TOKENS.len() as u64)).unwrap();
                text.push_str(TOKENS[idx]);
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

        for frag in ["<note".repeat(200_000), "<".repeat(500_000)] {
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
