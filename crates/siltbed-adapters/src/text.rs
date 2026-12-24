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
    let kept = kept_ranges_after_strip(text);
    slice_ranges(text, &kept)
}

/// Strip `<siltbed_memory>…</siltbed_memory>` blocks across all text blocks of a single log line
/// by concatenating them, computing the retained ranges on the joined text, and projecting the
/// result back onto each block (§3.12).
pub(crate) fn strip_memory_blocks_across(blocks: &[&str]) -> Vec<String> {
    if blocks.iter().all(|b| !b.contains('<')) {
        return blocks.iter().map(|b| (*b).to_owned()).collect();
    }
    let total: usize = blocks.iter().map(|b| b.len()).sum();
    let mut whole = String::with_capacity(total);
    let mut spans = Vec::with_capacity(blocks.len());
    for block in blocks {
        let start = whole.len();
        whole.push_str(block);
        spans.push(start..whole.len());
    }
    let kept = kept_ranges_after_strip(&whole);
    let mut out = Vec::with_capacity(blocks.len());
    let mut ki = 0usize;
    for span in spans {
        let mut piece = String::new();
        while ki < kept.len() && kept[ki].end <= span.start {
            ki += 1;
        }
        let mut j = ki;
        while j < kept.len() && kept[j].start < span.end {
            let lo = kept[j].start.max(span.start);
            let hi = kept[j].end.min(span.end);
            if lo < hi {
                piece.push_str(&whole[lo..hi]);
            }
            if kept[j].end <= span.end {
                j += 1;
            } else {
                break;
            }
        }
        ki = j;
        out.push(piece);
    }
    out
}

/// Join the text blocks of one message, each on a line of its own, for [`strip_memory_blocks`] to
/// strip afterwards. A newline inside a memory block or one of the `tags` is left out: it could
/// split a tag that continues in the next block, which would then no longer be recognized.
pub(crate) fn join_blocks(blocks: &[String], tags: &[&str]) -> String {
    let whole = blocks.concat();
    let kept = kept_ranges_after_strip(&whole);
    let kept_text = slice_ranges(&whole, &kept);
    let tags = find_tags(&kept_text, tags);

    let mut out = String::with_capacity(whole.len() + blocks.len());
    let mut at = 0;
    // The first range that does not end before `at`, and how much text is kept before it.
    let (mut range, mut kept_before) = (0, 0);
    for (i, block) in blocks.iter().enumerate() {
        while kept.get(range).is_some_and(|range| range.end < at) {
            kept_before += kept[range].len();
            range += 1;
        }
        let is_in_tag = |at: usize| {
            let tag = tags.get(tags.partition_point(|tag| tag.range.end <= at));
            tag.is_some_and(|tag| tag.range.start < at)
        };
        if i > 0
            && let Some(range) = kept.get(range).filter(|range| range.start <= at)
            && !is_in_tag(kept_before + at - range.start)
            // A longer tag name must not be cut down to that of a memory block.
            && !out.ends_with(MEMORY_OPEN)
        {
            out.push('\n');
        }
        out.push_str(block);
        at += block.len();
    }
    out
}

/// The parts of `text` outside memory blocks, in order. An empty one marks where two blocks meet.
fn kept_ranges_after_strip(text: &str) -> Vec<Range<usize>> {
    let mut kept = strip_once_kept(text);
    let kept_len: usize = kept.iter().map(Range::len).sum();
    if kept_len == text.len() || kept_len == 0 {
        return kept;
    }
    let mut current = slice_ranges(text, &kept);
    // Cutting a block out can join its surroundings into a new tag at depth 0.
    for _ in 0..MAX_STRIP_ROUNDS {
        let next_kept = strip_once_kept(&current);
        let next_len: usize = next_kept.iter().map(Range::len).sum();
        if next_len == current.len() {
            return kept;
        }
        kept = project_ranges(&kept, &next_kept);
        if next_len == 0 {
            return kept;
        }
        current = slice_ranges(&current, &next_kept);
    }
    // Only adversarial input outlasts the rounds; truncate before the next tag.
    let cut = [current.find(MEMORY_OPEN), current.find(MEMORY_CLOSE)]
        .into_iter()
        .flatten()
        .min();
    if let Some(at) = cut {
        kept = project_ranges(&kept, std::slice::from_ref(&(0..at)));
    }
    kept
}

fn slice_ranges(text: &str, ranges: &[Range<usize>]) -> String {
    let total: usize = ranges.iter().map(Range::len).sum();
    let mut out = String::with_capacity(total);
    for range in ranges {
        out.push_str(&text[range.clone()]);
    }
    out
}

fn project_ranges(prev: &[Range<usize>], sub: &[Range<usize>]) -> Vec<Range<usize>> {
    let mut out = Vec::with_capacity(sub.len());
    let mut pi = 0usize;
    let mut p_off = 0usize;
    for s in sub {
        if s.is_empty() {
            continue;
        }
        while pi < prev.len() && p_off + prev[pi].len() <= s.start {
            p_off += prev[pi].len();
            pi += 1;
        }
        let mut cur_pi = pi;
        let mut cur_off = p_off;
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

fn strip_once_kept(text: &str) -> Vec<Range<usize>> {
    let mut kept = Vec::new();
    let mut depth = 0usize;
    // Where the text being kept starts, while outside every block.
    let mut seg_start = Some(0usize);
    let mut pos = 0usize;
    while let Some(found) = text[pos..].find('<') {
        let at = pos + found;
        let rest = &text[at..];
        if let Some(after_open) = rest.strip_prefix(MEMORY_OPEN) {
            if after_open.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_' || c == '-') {
                // Another tag whose name merely starts the same way.
            } else {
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

/// The parts of `text` inside the given tags, each from its opening tag to the matching closing
/// tag. A block that is never closed runs to the end of the text.
pub(crate) fn tag_blocks(text: &str, names: &[&str]) -> Vec<QuotedSpan> {
    // How deeply each tag is nested in itself, and where its outermost block starts.
    let mut open = vec![(0_usize, 0_usize); names.len()];
    let mut blocks = Vec::new();
    for Tag { name, kind, range } in find_tags(text, names) {
        let (depth, block_start) = &mut open[name];
        match kind {
            TagKind::Open => {
                if *depth == 0 {
                    *block_start = range.start;
                }
                *depth += 1;
            }
            TagKind::Empty => blocks.push(range),
            TagKind::Close if *depth == 0 => {}
            TagKind::Close => {
                *depth -= 1;
                if *depth == 0 {
                    blocks.push(*block_start..range.end);
                }
            }
        }
    }
    let unclosed = open.into_iter().filter(|(depth, _)| *depth > 0);
    blocks.extend(unclosed.map(|(_, start)| start..text.len()));
    char_spans(text, blocks)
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

/// All tags in `text` with one of the `names`, in order.
fn find_tags(text: &str, names: &[&str]) -> Vec<Tag> {
    let mut tags = Vec::new();
    let mut at = 0;
    while let Some(found) = text[at..].find('<') {
        let start = at + found;
        at = start + 1;
        if let Some((name, kind, end)) = tag_at(text, start, names) {
            at = end;
            tags.push(Tag {
                name,
                kind,
                range: start..end,
            });
        }
    }
    tags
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

/// Merge byte ranges that overlap or touch, and count them in characters.
fn char_spans(text: &str, mut ranges: Vec<Range<usize>>) -> Vec<QuotedSpan> {
    ranges.sort_unstable_by_key(|range| range.start);
    let mut spans: Vec<QuotedSpan> = Vec::new();
    let (mut bytes, mut chars) = (0, 0);
    for range in ranges {
        let is_apart = range.start > bytes || spans.is_empty();
        let from = range.start.max(bytes);
        let to = range.end.max(from);
        let char_start = chars + text[bytes..from].chars().count();
        bytes = to;
        chars = char_start + text[from..to].chars().count();
        match spans.last_mut() {
            Some(last) if !is_apart => last.char_end = chars,
            _ => spans.push(QuotedSpan::new(char_start, chars)),
        }
    }
    spans
}

/// Cut `text` to at most `max_bytes` without splitting a character.
pub(crate) fn truncate_bytes(text: &mut String, max_bytes: usize) -> bool {
    if text.len() <= max_bytes {
        return false;
    }
    let mut end = max_bytes;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text.truncate(end);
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
            let blocks: Vec<String> = blocks.iter().map(|&block| block.to_owned()).collect();
            assert_eq!(
                strip_memory_blocks(&join_blocks(&blocks, &[])),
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
                    let joined = join_blocks(&blocks.map(str::to_owned), TAGS);
                    let stripped = strip_memory_blocks(&joined);
                    assert_eq!(quoted(&stripped), want, "{blocks:?} {stripped:?}");
                }
            }
        }
        // A tag that is one only if there is something between the blocks counts as well.
        for blocks in [["<note", "x>a</note>"], ["<notes>a<note", "s>b"]] {
            let joined = join_blocks(&blocks.map(str::to_owned), TAGS);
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
                    let joined = strip_memory_blocks(&join_blocks(&blocks, &[]));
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
}
