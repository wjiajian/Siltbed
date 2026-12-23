//! Small text helpers shared by all vendor parsers.

use std::ops::Range;

use serde_json::Value;
use siltbed_core::model::QuotedSpan;

const MEMORY_OPEN: &str = "<siltbed_memory";
const MEMORY_CLOSE: &str = "</siltbed_memory>";

/// Longest event text kept; anything beyond is cut.
pub(crate) const MAX_EVENT_TEXT_BYTES: usize = 1024 * 1024;
/// Longest `ToolAction.target` kept.
pub(crate) const MAX_ACTION_TARGET_CHARS: usize = 512;
const MAX_SHAPE_CHARS: usize = 200;
const MAX_STRIP_ROUNDS: usize = 8;

/// Remove `<siltbed_memory>…</siltbed_memory>` blocks so injected memories are never ingested
/// again as conversation. An unclosed block runs to the end of the text.
pub(crate) fn strip_memory_blocks(text: &str) -> String {
    let mut current = strip_once(text);
    // Cutting a block out can join its surroundings into a new tag.
    for _ in 0..MAX_STRIP_ROUNDS {
        let next = strip_once(&current);
        if next.len() == current.len() {
            return current;
        }
        current = next;
    }
    // Only a text made to outlast the rounds gets here. Keep what comes before the next tag.
    let next_tag = [MEMORY_OPEN, MEMORY_CLOSE]
        .iter()
        .filter_map(|tag| current.find(tag))
        .min();
    current.truncate(next_tag.unwrap_or(current.len()));
    current
}

fn strip_once(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find(MEMORY_OPEN) {
        let (before, tagged) = rest.split_at(at);
        out.push_str(before);
        let after_name = tagged.get(MEMORY_OPEN.len()..).unwrap_or("");
        if after_name.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_' || c == '-') {
            // Another tag whose name merely starts the same way.
            out.push_str(MEMORY_OPEN);
            rest = after_name;
        } else {
            rest = tagged
                .split_once(MEMORY_CLOSE)
                .map_or("", |(_, after)| after);
        }
    }
    out.push_str(rest);
    out.replace(MEMORY_CLOSE, "")
}

/// The parts of `text` inside the given tags, each from its opening tag to the matching closing
/// tag. A block that is never closed runs to the end of the text.
pub(crate) fn tag_blocks(text: &str, names: &[&str]) -> Vec<QuotedSpan> {
    // How deeply each tag is nested in itself, and where its outermost block starts.
    let mut open = vec![(0_usize, 0_usize); names.len()];
    let mut blocks = Vec::new();
    let mut at = 0;
    while let Some(found) = text[at..].find('<') {
        let start = at + found;
        at = start + 1;
        let Some((name, kind, end)) = tag_at(text, start, names) else {
            continue;
        };
        at = end;
        let (depth, block_start) = &mut open[name];
        match kind {
            TagKind::Open => {
                if *depth == 0 {
                    *block_start = start;
                }
                *depth += 1;
            }
            TagKind::Empty => blocks.push(start..end),
            TagKind::Close if *depth == 0 => {}
            TagKind::Close => {
                *depth -= 1;
                if *depth == 0 {
                    blocks.push(*block_start..end);
                }
            }
        }
    }
    let unclosed = open.into_iter().filter(|(depth, _)| *depth > 0);
    blocks.extend(unclosed.map(|(_, start)| start..text.len()));
    char_spans(text, blocks)
}

#[derive(Clone, Copy)]
enum TagKind {
    Open,
    Empty,
    Close,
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

/// Describe the structure of an unknown record: key names and value types, never values.
pub(crate) fn shape_of(value: &Value) -> String {
    let mut out = String::new();
    write_shape(value, 2, &mut out);
    if out.len() > MAX_SHAPE_CHARS {
        out.truncate(MAX_SHAPE_CHARS);
    }
    out
}

fn write_shape(value: &Value, depth: usize, out: &mut String) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(_) => out.push_str("bool"),
        Value::Number(_) => out.push_str("num"),
        Value::String(_) => out.push_str("str"),
        Value::Array(items) => {
            out.push('[');
            if let Some(first) = items.first() {
                write_shape(first, depth, out);
            }
            out.push(']');
        }
        Value::Object(map) if depth == 0 => {
            out.push_str(if map.is_empty() { "{}" } else { "{..}" });
        }
        Value::Object(map) => {
            out.push('{');
            for (i, (key, item)) in map.iter().enumerate() {
                if out.len() > MAX_SHAPE_CHARS {
                    break;
                }
                if i > 0 {
                    out.push(',');
                }
                // A key that is not a plain field name may be data, e.g. a path used as a map key.
                if key.len() <= 40 && key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
                    out.push_str(key);
                } else {
                    out.push('?');
                }
                out.push(':');
                write_shape(item, depth - 1, out);
            }
            out.push('}');
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;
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
    fn memory_blocks_are_removed_wherever_they_appear() {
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
        ] {
            assert_eq!(strip_memory_blocks(raw), want, "{raw}");
        }
    }

    #[test]
    fn removing_blocks_never_assembles_a_new_one() {
        for inner in ["<siltbed_memory>x</siltbed_memory>", MEMORY_CLOSE] {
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
    fn shapes_name_fields_and_types_but_no_values() {
        // Longer than any name of a field, so it may be data.
        const LONG: &str = "abcdefghijklmnopqrstuvwxyz0123456789_abcd";
        let value = json!({
            "type": "mystery", "n": 1, "ok": true, "none": null,
            "items": [{"path": "/secret"}], "/Users/me/file": "x", LONG: "x", "deep": {"a": {"b": {"c": 1}}},
        });
        let shape = shape_of(&value);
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
        assert!(is_valid_issue_shape(&shape_of(&Value::Object(wide))));
    }

    #[test]
    fn truncation_keeps_whole_characters() {
        let mut text = "密码".repeat(3);
        assert!(truncate_bytes(&mut text, 7));
        assert_eq!(text, "密码");
        assert!(!truncate_bytes(&mut text, 6));
    }
}
