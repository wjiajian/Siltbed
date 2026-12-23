//! Deterministic text chunking and entity text rendering for `index.db` and `recall` (§3.6).

use std::borrow::Cow;

use crate::ingest::ToolAction;
use crate::quote::is_sentence_boundary_at;

/// Target chunk size in Unicode scalar values (chars) for L1 event texts (§3.6).
pub const DEFAULT_CHUNK_CHARS: usize = 1200;

/// Overlap in Unicode scalar values between adjacent chunks of an L1 event (§3.6).
pub const DEFAULT_CHUNK_OVERLAP: usize = 120;

/// One deterministic slice of a source text with half-open Unicode scalar offsets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TextChunk<'a> {
    pub chunk_no: usize,
    pub char_start: usize,
    pub char_end: usize,
    pub text: &'a str,
}

/// Split `text` into overlapping chunks using the default §3.6 parameters (~1200 chars, 120 overlap).
pub fn chunk_text(text: &str) -> Vec<TextChunk<'_>> {
    chunk_text_with(text, DEFAULT_CHUNK_CHARS, DEFAULT_CHUNK_OVERLAP)
}

/// Split `text` into overlapping chunks of at most `target_chars` Unicode scalar values with
/// `overlap_chars` overlap, preferring newline or sentence-boundary breaks.
pub fn chunk_text_with(
    text: &str,
    target_chars: usize,
    overlap_chars: usize,
) -> Vec<TextChunk<'_>> {
    if text.is_empty() {
        return Vec::new();
    }
    let target = target_chars.max(1);
    let overlap = overlap_chars.min(target.saturating_sub(1));

    let mut chars: Vec<char> = Vec::new();
    let mut byte_offsets: Vec<usize> = Vec::new();
    for (byte_idx, ch) in text.char_indices() {
        chars.push(ch);
        byte_offsets.push(byte_idx);
    }
    byte_offsets.push(text.len());

    let total = chars.len();
    if total <= target {
        return vec![TextChunk {
            chunk_no: 0,
            char_start: 0,
            char_end: total,
            text,
        }];
    }

    let mut chunks = Vec::new();
    let mut start: usize = 0;

    while start < total {
        let ideal_end = start.saturating_add(target).min(total);
        let end = if ideal_end == total {
            total
        } else {
            choose_break_point(&chars, start, ideal_end, target, overlap)
        };

        let byte_start = byte_offsets.get(start).copied().unwrap_or(text.len());
        let byte_end = byte_offsets.get(end).copied().unwrap_or(text.len());
        let slice = text.get(byte_start..byte_end).unwrap_or("");
        chunks.push(TextChunk {
            chunk_no: chunks.len(),
            char_start: start,
            char_end: end,
            text: slice,
        });

        if end >= total {
            break;
        }
        let next_start = end.saturating_sub(overlap).max(start.saturating_add(1));
        start = next_start;
    }

    chunks
}

fn choose_break_point(
    chars: &[char],
    start: usize,
    ideal_end: usize,
    target: usize,
    overlap: usize,
) -> usize {
    // Keep enough forward progress past the overlap window while searching the final quarter
    // of the chunk for a clean newline, sentence boundary, or whitespace break.
    let min_progress = start.saturating_add(overlap.saturating_add(1));
    let min_preferred = start
        .saturating_add(target.saturating_mul(3) / 4)
        .max(min_progress)
        .min(ideal_end);

    for idx in (min_preferred..ideal_end).rev() {
        if chars.get(idx) == Some(&'\n') {
            return idx + 1;
        }
    }

    for idx in (min_preferred..ideal_end).rev() {
        if is_sentence_boundary_at(chars, idx) {
            return idx + 1;
        }
    }

    let min_ws = ideal_end
        .saturating_sub(overlap.max(target / 10))
        .max(min_progress);
    for idx in (min_ws..ideal_end).rev() {
        if chars.get(idx).is_some_and(|c| c.is_whitespace()) {
            return idx + 1;
        }
    }

    ideal_end
}

/// Deterministically render tool actions into searchable plain text when an L1 event has an empty body (§3.6).
pub fn render_event_actions_summary(actions: &[ToolAction]) -> String {
    let mut lines = Vec::new();
    for action in actions {
        let mut parts = Vec::with_capacity(3);
        let kind = action.kind.trim();
        let tool = action.tool.trim();
        let target = action.target.trim();
        if !kind.is_empty() {
            parts.push(kind);
        }
        if !tool.is_empty() {
            parts.push(tool);
        }
        if !target.is_empty() {
            parts.push(target);
        }
        if !parts.is_empty() {
            lines.push(parts.join(" "));
        }
    }
    lines.join("\n")
}

/// Return the canonical searchable text for an L1 event: its body when non-blank, otherwise
/// the deterministic tool-action summary (§3.6). Shared by indexing and `recall` re-hydration.
pub fn effective_event_text<'a>(text: &'a str, actions: &[ToolAction]) -> Cow<'a, str> {
    if !text.trim().is_empty() {
        Cow::Borrowed(text)
    } else if !actions.is_empty() {
        Cow::Owned(render_event_actions_summary(actions))
    } else {
        Cow::Borrowed("")
    }
}

/// Return the canonical combined text for an L2 memory version (title and body in one document, §3.6).
/// Shared by indexing and `recall` coverage/snippet calculation.
pub fn format_memory_index_text(title: &str, body: &str) -> String {
    if body.is_empty() {
        title.to_string()
    } else {
        let mut out = String::with_capacity(title.len() + 1 + body.len());
        out.push_str(title);
        out.push('\n');
        out.push_str(body);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_and_short_texts_produce_zero_or_one_chunk() {
        assert_eq!(chunk_text(""), Vec::new());

        let short = "你好，世界！hello world.";
        let chunks = chunk_text(short);
        assert_eq!(chunks.len(), 1);
        assert_eq!(chunks[0].chunk_no, 0);
        assert_eq!(chunks[0].char_start, 0);
        assert_eq!(chunks[0].char_end, short.chars().count());
        assert_eq!(chunks[0].text, short);
    }

    #[test]
    fn prefers_newline_and_sentence_boundaries_with_exact_overlap() {
        // Place a newline at char 1050 so chunk 0 breaks cleanly right after '\n'.
        let mut text = "a".repeat(1049);
        text.push('\n');
        text.push_str(&"b".repeat(500));

        let chunks = chunk_text(&text);
        assert_eq!(chunks.len(), 2);
        assert_eq!(chunks[0].char_start, 0);
        assert_eq!(chunks[0].char_end, 1050);
        assert!(chunks[0].text.ends_with('\n'));
        assert_eq!(chunks[1].char_start, 1050 - DEFAULT_CHUNK_OVERLAP);
        assert_eq!(chunks[1].char_end, 1550);

        // Without newlines, prefer a Chinese sentence boundary near the end of the chunk.
        let mut zh = "甲".repeat(1020);
        zh.push('。');
        zh.push_str(&"乙".repeat(500));
        let zh_chunks = chunk_text(&zh);
        assert_eq!(zh_chunks.len(), 2);
        assert_eq!(zh_chunks[0].char_end, 1021);
        assert!(zh_chunks[0].text.ends_with('。'));
        assert_eq!(zh_chunks[1].char_start, 1021 - DEFAULT_CHUNK_OVERLAP);
        assert_eq!(zh_chunks[1].char_end, zh.chars().count());
    }

    #[test]
    fn long_unbroken_multibyte_text_advances_strictly_and_covers_all_chars() {
        let text = "测".repeat(3_500);
        let chunks = chunk_text(&text);
        assert!(chunks.len() >= 3);
        assert_eq!(chunks.first().unwrap().char_start, 0);
        assert_eq!(chunks.last().unwrap().char_end, 3_500);
        for pair in chunks.windows(2) {
            assert!(pair[1].char_start > pair[0].char_start);
            assert_eq!(pair[0].char_end - pair[1].char_start, DEFAULT_CHUNK_OVERLAP);
        }
        for (i, c) in chunks.iter().enumerate() {
            assert_eq!(c.chunk_no, i);
            assert_eq!(c.text.chars().count(), c.char_end - c.char_start);
        }
    }

    #[test]
    fn effective_event_text_falls_back_to_actions_only_when_body_is_blank() {
        let actions = vec![
            ToolAction {
                kind: "command".into(),
                tool: "shell".into(),
                target: "cargo test".into(),
                ok: Some(true),
            },
            ToolAction {
                kind: "edit".into(),
                tool: "apply_patch".into(),
                target: "src/lib.rs".into(),
                ok: None,
            },
        ];

        assert_eq!(
            effective_event_text("actual body", &actions),
            Cow::Borrowed("actual body")
        );
        assert_eq!(
            effective_event_text("   \n\t ", &actions),
            Cow::<str>::Owned("command shell cargo test\nedit apply_patch src/lib.rs".to_string())
        );
        assert_eq!(effective_event_text("", &[]), Cow::Borrowed(""));
    }

    #[test]
    fn format_memory_index_text_handles_empty_and_non_empty_body() {
        assert_eq!(format_memory_index_text("Title", ""), "Title");
        assert_eq!(format_memory_index_text("Title", "Body"), "Title\nBody");
    }
}
