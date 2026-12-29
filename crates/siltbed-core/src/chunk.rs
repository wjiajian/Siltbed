//! Deterministic text chunking and entity text rendering for `index.db` and `recall` (§3.6).

use std::borrow::Cow;
use std::ops::Range;

use crate::ingest::ToolAction;
use crate::lexical::{record_scan_steps, start_of_split_token};
use crate::quote::is_sentence_boundary_at;

/// Target chunk size in Unicode scalar values (chars) for L1 event texts (§3.6).
pub const DEFAULT_CHUNK_CHARS: usize = 1200;

/// Overlap in Unicode scalar values between adjacent chunks of an L1 event (§3.6).
pub const DEFAULT_CHUNK_OVERLAP: usize = 120;

/// One deterministic slice of a source text with half-open Unicode scalar offsets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextChunk {
    pub chunk_no: usize,
    pub char_start: usize,
    pub char_end: usize,
    pub bytes: Range<usize>,
}

/// Split `text` into overlapping chunks of at most [`DEFAULT_CHUNK_CHARS`], preferring newline or
/// sentence-boundary breaks. Every token of `text` is within one of them: if a break splits some,
/// the next chunk starts early enough to have them whole.
pub fn chunk_text(text: &str) -> Vec<TextChunk> {
    let (mut offsets, chars): (Vec<usize>, Vec<char>) = text.char_indices().unzip();
    record_scan_steps(chars.len());
    offsets.push(text.len());
    let offset_of = |at: usize| offsets.get(at).copied().unwrap_or(text.len());

    let total = chars.len();
    let mut chunks = Vec::new();
    let mut start: usize = 0;
    while start < total {
        let ideal_end = start.saturating_add(DEFAULT_CHUNK_CHARS).min(total);
        let end = if ideal_end == total {
            total
        } else {
            choose_break_point(&chars, start, ideal_end)
        };
        chunks.push(TextChunk {
            chunk_no: chunks.len(),
            char_start: start,
            char_end: end,
            bytes: offset_of(start)..offset_of(end),
        });
        if end >= total {
            break;
        }
        let split_token = start_of_split_token(text, offset_of(end));
        let split_token = offsets.partition_point(|offset| *offset < split_token);
        start = end
            .saturating_sub(DEFAULT_CHUNK_OVERLAP)
            .min(split_token)
            .max(start.saturating_add(1));
    }
    chunks
}

/// Split `text` into overlapping chunks after excluding `removed` Unicode scalar ranges (§16.2).
///
/// Runs [`chunk_text`] independently on each remaining non-whitespace segment so chunks never cross
/// removed intervals, preserving original `char_start`, `char_end`, and `bytes` offsets and
/// numbering `chunk_no` contiguously from 0. Returns the exact result of [`chunk_text`] when
/// `removed` is empty.
pub fn chunk_text_without(text: &str, removed: &[Range<usize>]) -> Vec<TextChunk> {
    if removed.is_empty() {
        return chunk_text(text);
    }
    if text.is_empty() {
        return Vec::new();
    }

    let mut offsets: Vec<usize> = text.char_indices().map(|(b, _)| b).collect();
    let total_chars = offsets.len();
    offsets.push(text.len());
    record_scan_steps(total_chars.saturating_add(removed.len()));

    let mut diff = vec![0_isize; total_chars + 1];
    for range in removed {
        let start = range.start.min(total_chars);
        let end = range.end.min(total_chars);
        if start < end {
            diff[start] += 1;
            diff[end] -= 1;
        }
    }

    let mut chunks = Vec::new();
    let mut depth: isize = 0;
    let mut seg_start: Option<usize> = None;

    let mut push_segment = |start: usize, end: usize| {
        let byte_start = offsets[start];
        let byte_end = offsets[end];
        let slice = &text[byte_start..byte_end];
        if slice.trim().is_empty() {
            return;
        }
        for mut chunk in chunk_text(slice) {
            chunk.chunk_no = chunks.len();
            chunk.char_start += start;
            chunk.char_end += start;
            chunk.bytes = (chunk.bytes.start + byte_start)..(chunk.bytes.end + byte_start);
            chunks.push(chunk);
        }
    };

    for (i, &delta) in diff.iter().take(total_chars).enumerate() {
        depth += delta;
        let kept = depth == 0;
        match (seg_start, kept) {
            (None, true) => seg_start = Some(i),
            (Some(start), false) => {
                push_segment(start, i);
                seg_start = None;
            }
            _ => {}
        }
    }
    if let Some(start) = seg_start {
        push_segment(start, total_chars);
    }

    chunks
}

/// Given sorted, merged, non-overlapping `removed` char ranges for a text of `total_chars` chars,
/// return the maximal kept segment `[seg_start..seg_end)` that contains `range`, or `None` if
/// `range` overlaps a removed range or lies outside `0..=total_chars` (§16.2).
pub fn kept_segment_for(
    removed: &[Range<usize>],
    total_chars: usize,
    range: &Range<usize>,
) -> Option<Range<usize>> {
    if range.start > range.end || range.end > total_chars {
        return None;
    }
    if removed.is_empty() {
        return Some(0..total_chars);
    }
    let idx = removed.partition_point(|r| r.end <= range.start);
    let seg_start = if idx > 0 { removed[idx - 1].end } else { 0 };
    let seg_end = removed
        .get(idx)
        .map_or(total_chars, |r| r.start.min(total_chars));
    (seg_start <= range.start && range.end <= seg_end).then_some(seg_start..seg_end)
}

fn choose_break_point(chars: &[char], start: usize, ideal_end: usize) -> usize {
    let (target, overlap) = (DEFAULT_CHUNK_CHARS, DEFAULT_CHUNK_OVERLAP);
    // Keep enough forward progress past the overlap window while searching the final quarter
    // of the chunk for a clean newline, sentence boundary, or whitespace break.
    let min_progress = start.saturating_add(overlap.saturating_add(1));
    let min_preferred = start
        .saturating_add(target.saturating_mul(3) / 4)
        .max(min_progress)
        .min(ideal_end);

    for idx in (min_preferred..ideal_end).rev() {
        record_scan_steps(1);
        if chars.get(idx) == Some(&'\n') {
            return idx + 1;
        }
    }

    for idx in (min_preferred..ideal_end).rev() {
        record_scan_steps(1);
        if is_sentence_boundary_at(chars, idx) {
            return idx + 1;
        }
    }

    let min_ws = ideal_end
        .saturating_sub(overlap.max(target / 10))
        .max(min_progress);
    for idx in (min_ws..ideal_end).rev() {
        record_scan_steps(1);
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
        assert_eq!(chunks[0].bytes, 0..short.len());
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
        assert_eq!(chunks[1].char_start, 1050 - DEFAULT_CHUNK_OVERLAP);
        assert_eq!(chunks[1].char_end, 1550);

        // Without newlines, prefer a Chinese sentence boundary near the end of the chunk.
        let mut zh = "甲".repeat(1020);
        zh.push('。');
        zh.push_str(&"乙".repeat(500));
        let zh_chunks = chunk_text(&zh);
        assert_eq!(zh_chunks.len(), 2);
        assert_eq!(zh_chunks[0].char_end, 1021);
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
            assert_eq!(c.bytes, c.char_start * 3..c.char_end * 3);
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

    #[test]
    fn chunk_text_without_empty_removed_matches_chunk_text_field_for_field() {
        let long_cjk = format!("{}。{}", "甲".repeat(1_050), "乙".repeat(600));
        let samples = ["", "   \n\t ", "短文本 hello 🚀", long_cjk.as_str()];
        for sample in samples {
            assert_eq!(
                chunk_text_without(sample, &[]),
                chunk_text(sample),
                "empty removed must match chunk_text for {sample:?}"
            );
        }
    }

    #[test]
    fn chunk_text_without_skips_blank_segments_never_crosses_removed_and_numbers_contiguously() {
        // Entire text removed (or only whitespace left) -> 0 chunks.
        let all_removed = "  <t3>only</t3>  ";
        assert_eq!(
            chunk_text_without(all_removed, std::slice::from_ref(&(2..15))),
            Vec::new()
        );

        // Multi-segment with a long kept segment (> DEFAULT_CHUNK_CHARS) in the middle.
        let seg1 = "前段🚀";
        let rem1 = "<t3_mid_1>";
        let blank_gap = "  \n\t ";
        let rem2 = "<t3_mid_2>";
        let seg2 = format!("{}\n{}", "a".repeat(1_050), "b".repeat(500));
        let rem3 = "<t3_tail>";
        let seg3 = "尾段内容";
        let raw = format!("{seg1}{rem1}{blank_gap}{rem2}{seg2}{rem3}{seg3}");

        let c_seg1 = seg1.chars().count();
        let c_rem1 = rem1.chars().count();
        let c_blank = blank_gap.chars().count();
        let c_rem2 = rem2.chars().count();
        let c_seg2 = seg2.chars().count();
        let c_rem3 = rem3.chars().count();

        let r1 = c_seg1..(c_seg1 + c_rem1);
        let r2_start = r1.end + c_blank;
        let r2 = r2_start..(r2_start + c_rem2);
        let r3_start = r2.end + c_seg2;
        let r3 = r3_start..(r3_start + c_rem3);

        let chunks = chunk_text_without(&raw, &[r1.clone(), r2.clone(), r3.clone()]);
        // seg1 -> 1 chunk, blank_gap -> skipped, seg2 -> 2 chunks, seg3 -> 1 chunk => 4 chunks.
        assert_eq!(chunks.len(), 4);
        let raw_chars: Vec<char> = raw.chars().collect();
        for (idx, chunk) in chunks.iter().enumerate() {
            assert_eq!(chunk.chunk_no, idx);
            let expected_slice: String =
                raw_chars[chunk.char_start..chunk.char_end].iter().collect();
            assert_eq!(&raw[chunk.bytes.clone()], expected_slice);
            for rem in [&r1, &r2, &r3] {
                assert!(
                    chunk.char_end <= rem.start || chunk.char_start >= rem.end,
                    "chunk {chunk:?} must not cross removed {rem:?}"
                );
            }
        }
        assert_eq!(&raw[chunks[0].bytes.clone()], seg1);
        assert_eq!(chunks[1].char_start, r2.end);
        assert_eq!(chunks[2].char_end, r3.start);
        assert_eq!(&raw[chunks[3].bytes.clone()], seg3);

        // kept_segment_for maps each chunk back to its containing kept segment.
        assert_eq!(
            kept_segment_for(
                &[r1.clone(), r2.clone(), r3.clone()],
                raw_chars.len(),
                &(chunks[0].char_start..chunks[0].char_end)
            ),
            Some(0..r1.start)
        );
        assert_eq!(
            kept_segment_for(
                &[r1.clone(), r2.clone(), r3.clone()],
                raw_chars.len(),
                &(chunks[1].char_start..chunks[1].char_end)
            ),
            Some(r2.end..r3.start)
        );
        assert_eq!(
            kept_segment_for(
                &[r1, r2, r3],
                raw_chars.len(),
                &(chunks[3].char_start..chunks[3].char_end)
            ),
            Some(r3_start + c_rem3..raw_chars.len())
        );
    }

    #[test]
    fn chunk_text_without_randomized_2500_cases_cover_kept_non_ws_without_touching_removed() {
        let mut seed: u64 = 0x517B_ED16_0000_0001;
        let mut next_usize = |bound: usize| -> usize {
            seed = seed
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            let m = u64::try_from(bound.max(1)).expect("bound fits u64");
            usize::try_from(seed % m).expect("rem fits usize")
        };

        let units = [
            "你好世界",
            "hello",
            "foo_bar",
            "3.51.3",
            "🚀",
            " ",
            "   \n\t ",
            "。",
            "\n",
            "x",
        ];

        let mut multi_chunk_cases = 0usize;
        for case in 0..2_500 {
            let mut text = String::new();
            let piece_count = next_usize(18);
            for _ in 0..piece_count {
                if next_usize(20) == 0 {
                    // Occasionally inject a long segment (> DEFAULT_CHUNK_CHARS) to exercise multi-chunking.
                    text.push_str(&"甲".repeat(DEFAULT_CHUNK_CHARS + next_usize(400)));
                } else {
                    text.push_str(units[next_usize(units.len())]);
                }
            }
            let raw_chars: Vec<char> = text.chars().collect();
            let total = raw_chars.len();

            // Randomly include empty removed (verifies exact parity with `chunk_text`) as well as
            // unsorted, overlapping, reversed, and out-of-bounds intervals.
            let num_removed = if case % 10 == 0 { 0 } else { 1 + next_usize(6) };
            let mut removed = Vec::with_capacity(num_removed);
            for _ in 0..num_removed {
                removed.push(next_usize(total + 8)..next_usize(total + 8));
            }

            let chunks = chunk_text_without(&text, &removed);
            if removed.is_empty() {
                assert_eq!(chunks, chunk_text(&text), "case {case}: empty removed");
                continue;
            }
            if chunks.len() > 2 {
                multi_chunk_cases += 1;
            }

            let mut is_removed = vec![false; total];
            for r in &removed {
                let s = r.start.min(total);
                let e = r.end.min(total);
                for slot in is_removed.iter_mut().take(e).skip(s) {
                    *slot = true;
                }
            }

            let mut covered = vec![false; total];
            for (idx, chunk) in chunks.iter().enumerate() {
                assert_eq!(chunk.chunk_no, idx, "case {case}: contiguous chunk_no");
                assert!(
                    chunk.char_start < chunk.char_end && chunk.char_end <= total,
                    "case {case}: invalid char range {chunk:?}"
                );
                let expected: String = raw_chars[chunk.char_start..chunk.char_end].iter().collect();
                assert_eq!(
                    text.get(chunk.bytes.clone()),
                    Some(expected.as_str()),
                    "case {case}: bytes mismatch"
                );
                for pos in chunk.char_start..chunk.char_end {
                    assert!(
                        !is_removed[pos],
                        "case {case}: chunk {chunk:?} touched removed char {pos}"
                    );
                    covered[pos] = true;
                }
            }

            for pos in 0..total {
                if !is_removed[pos] && !raw_chars[pos].is_whitespace() {
                    assert!(
                        covered[pos],
                        "case {case}: kept non-whitespace char {pos} ({:?}) was missed",
                        raw_chars[pos]
                    );
                }
            }
        }
        assert!(
            multi_chunk_cases >= 50,
            "expected multi-chunk random coverage, got {multi_chunk_cases}"
        );
    }
}
