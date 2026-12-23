//! Overlap merging, single-pass byte-to-char replacement, and multi-round
//! `OffsetMap` composition for fixed-point redaction (§3.5, M1-88).

use crate::model::QuotedSpan;
use crate::redact::primitives::ByteMatch;
use crate::redact::{REDACTOR_VERSION, RedactKind};

/// Single replacement entry in Unicode scalar value (`char`) coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RedactionSpan {
    pub orig_start: usize,
    pub orig_end: usize,
    pub redacted_start: usize,
    pub redacted_end: usize,
    pub kind: RedactKind,
}

/// Character-offset map from original text coordinates to redacted text coordinates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OffsetMap {
    orig_char_len: usize,
    redacted_char_len: usize,
    replacements: Vec<RedactionSpan>,
}

impl OffsetMap {
    pub(crate) const fn identity(char_len: usize) -> Self {
        Self {
            orig_char_len: char_len,
            redacted_char_len: char_len,
            replacements: Vec::new(),
        }
    }

    pub(crate) const fn new(
        orig_char_len: usize,
        redacted_char_len: usize,
        replacements: Vec<RedactionSpan>,
    ) -> Self {
        Self {
            orig_char_len,
            redacted_char_len,
            replacements,
        }
    }

    pub fn replacements(&self) -> &[RedactionSpan] {
        &self.replacements
    }

    pub const fn orig_char_len(&self) -> usize {
        self.orig_char_len
    }

    pub const fn redacted_char_len(&self) -> usize {
        self.redacted_char_len
    }

    /// Map a half-open original char range `[start, end)` to redacted char offsets.
    ///
    /// Any span intersecting a redacted region expands to cover the entire
    /// `[REDACTED:<kind>]` placeholder so `quoted_spans` never lose coverage.
    pub fn map_char_range(&self, start: usize, end: usize) -> (usize, usize) {
        let clamped_start = start.min(self.orig_char_len);
        let clamped_end = end.min(self.orig_char_len);
        if clamped_start >= clamped_end {
            let pt = self.map_point(clamped_start);
            return (pt, pt);
        }
        let mapped_start = self.map_point(clamped_start);
        let mapped_end = self.map_end(clamped_end);
        (mapped_start, mapped_end)
    }

    /// Map a [`QuotedSpan`] from original text char offsets into redacted text char offsets.
    pub fn map_span(&self, span: QuotedSpan) -> QuotedSpan {
        let (char_start, char_end) = self.map_char_range(span.char_start, span.char_end);
        QuotedSpan {
            char_start,
            char_end,
        }
    }

    /// Map a slice of [`QuotedSpan`]s into redacted text char offsets.
    pub fn map_quoted_spans(&self, spans: &[QuotedSpan]) -> Vec<QuotedSpan> {
        spans.iter().map(|&s| self.map_span(s)).collect()
    }

    /// Compose two sequential redaction rounds (`self`: `T0 -> T1`, `next`: `T1 -> T2`)
    /// into a single equivalent `OffsetMap` (`T0 -> T2`) in linear time (M1-88).
    pub(crate) fn compose(&self, next: &Self) -> Self {
        if next.replacements.is_empty() {
            return self.clone();
        }
        if self.replacements.is_empty() {
            return next.clone();
        }

        let mut combined: Vec<RedactionSpan> =
            Vec::with_capacity(self.replacements.len() + next.replacements.len());

        // 1. Project every round-2 span backward into T0 coordinates (expanding to enclose
        //    any round-1 placeholder that it touches).
        for &r2 in &next.replacements {
            let orig_start = self.inv_start(r2.orig_start);
            let orig_end = self.inv_end(r2.orig_end);
            let redacted_start = next.map_point(self.map_point(orig_start));
            let redacted_end = next.map_end(self.map_end(orig_end));
            combined.push(RedactionSpan {
                orig_start,
                orig_end,
                redacted_start,
                redacted_end,
                kind: r2.kind,
            });
        }

        // 2. Retain every round-1 span whose T1 range does NOT intersect any round-2 span,
        //    shifting its T1 coordinates forward into T2.
        for &r1 in &self.replacements {
            if next.intersects_any_orig(r1.redacted_start, r1.redacted_end) {
                continue;
            }
            let (redacted_start, redacted_end) =
                next.map_char_range(r1.redacted_start, r1.redacted_end);
            combined.push(RedactionSpan {
                orig_start: r1.orig_start,
                orig_end: r1.orig_end,
                redacted_start,
                redacted_end,
                kind: r1.kind,
            });
        }

        combined.sort_by(|a, b| {
            a.orig_start
                .cmp(&b.orig_start)
                .then_with(|| a.orig_end.cmp(&b.orig_end))
        });

        let mut merged: Vec<RedactionSpan> = Vec::with_capacity(combined.len());
        for span in combined {
            if let Some(last) = merged.last_mut()
                && (span.orig_start < last.orig_end || span.redacted_start < last.redacted_end)
            {
                last.orig_end = last.orig_end.max(span.orig_end);
                last.redacted_start = last.redacted_start.min(span.redacted_start);
                last.redacted_end = last.redacted_end.max(span.redacted_end);
                last.kind = span.kind;
                continue;
            }
            merged.push(span);
        }

        Self {
            orig_char_len: self.orig_char_len,
            redacted_char_len: next.redacted_char_len,
            replacements: merged,
        }
    }

    fn intersects_any_orig(&self, start: usize, end: usize) -> bool {
        let idx = self.replacements.partition_point(|r| r.orig_end <= start);
        self.replacements
            .get(idx)
            .is_some_and(|r| r.orig_start < end)
    }

    /// Inverse map of a half-open start point `t1_pos` in `T1` back to `T0`.
    fn inv_start(&self, t1_pos: usize) -> usize {
        match self.replacements.binary_search_by(|r| {
            if t1_pos < r.redacted_start {
                std::cmp::Ordering::Greater
            } else if t1_pos >= r.redacted_end {
                std::cmp::Ordering::Less
            } else {
                std::cmp::Ordering::Equal
            }
        }) {
            Ok(idx) => self.replacements.get(idx).map_or(t1_pos, |r| r.orig_start),
            Err(idx) => {
                if idx == 0 {
                    t1_pos
                } else if let Some(prev) = self.replacements.get(idx - 1) {
                    prev.orig_end + (t1_pos - prev.redacted_end)
                } else {
                    t1_pos
                }
            }
        }
    }

    /// Inverse map of a half-open end point `t1_end` in `T1` back to `T0`.
    fn inv_end(&self, t1_end: usize) -> usize {
        match self.replacements.binary_search_by(|r| {
            if t1_end <= r.redacted_start {
                std::cmp::Ordering::Greater
            } else if t1_end > r.redacted_end {
                std::cmp::Ordering::Less
            } else {
                std::cmp::Ordering::Equal
            }
        }) {
            Ok(idx) => self.replacements.get(idx).map_or(t1_end, |r| r.orig_end),
            Err(idx) => {
                if idx == 0 {
                    t1_end
                } else if let Some(prev) = self.replacements.get(idx - 1) {
                    prev.orig_end + (t1_end - prev.redacted_end)
                } else {
                    t1_end
                }
            }
        }
    }

    fn map_point(&self, pos: usize) -> usize {
        match self.replacements.binary_search_by(|r| {
            if pos < r.orig_start {
                std::cmp::Ordering::Greater
            } else if pos >= r.orig_end {
                std::cmp::Ordering::Less
            } else {
                std::cmp::Ordering::Equal
            }
        }) {
            Ok(idx) => self.replacements.get(idx).map_or(pos, |r| r.redacted_start),
            Err(idx) => {
                if idx == 0 {
                    pos
                } else if let Some(prev) = self.replacements.get(idx - 1) {
                    prev.redacted_end + (pos - prev.orig_end)
                } else {
                    pos
                }
            }
        }
    }

    fn map_end(&self, e: usize) -> usize {
        match self.replacements.binary_search_by(|r| {
            if e <= r.orig_start {
                std::cmp::Ordering::Greater
            } else if e > r.orig_end {
                std::cmp::Ordering::Less
            } else {
                std::cmp::Ordering::Equal
            }
        }) {
            Ok(idx) => self.replacements.get(idx).map_or(e, |r| r.redacted_end),
            Err(idx) => {
                if idx == 0 {
                    e
                } else if let Some(prev) = self.replacements.get(idx - 1) {
                    prev.redacted_end + (e - prev.orig_end)
                } else {
                    e
                }
            }
        }
    }
}

/// Output of secret redaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RedactionResult {
    pub text: String,
    pub offset_map: OffsetMap,
    pub redactor_version: u32,
}

impl RedactionResult {
    pub fn redaction_count(&self) -> usize {
        self.offset_map.replacements.len()
    }
}

/// Merge overlapping byte matches into their union; the outermost enclosing rule
/// wins `kind` (breaking ties on equal span by `RedactKind` specificity) per §3.5.
pub(crate) fn merge_byte_matches(mut matches: Vec<ByteMatch>) -> Vec<ByteMatch> {
    if matches.is_empty() {
        return matches;
    }
    matches.sort_by(|a, b| {
        a.start
            .cmp(&b.start)
            .then_with(|| b.end.cmp(&a.end))
            .then_with(|| a.kind.cmp(&b.kind))
    });

    let mut merged: Vec<ByteMatch> = Vec::with_capacity(matches.len());
    for m in matches {
        if m.start >= m.end {
            continue;
        }
        if let Some(last) = merged.last_mut()
            && m.start < last.end
        {
            if m.start == last.start && m.end == last.end {
                if m.kind < last.kind {
                    last.kind = m.kind;
                }
            } else if m.end > last.end {
                let last_len = last.end - last.start;
                let m_len = m.end - m.start;
                if m_len > last_len || (m_len == last_len && m.kind < last.kind) {
                    last.kind = m.kind;
                }
                last.end = m.end;
            }
            continue;
        }
        merged.push(m);
    }
    merged
}

/// Carry merged matches of the original text over to the text `map` leads to.
pub(crate) fn map_byte_matches(
    original: &str,
    mapped: &str,
    map: &OffsetMap,
    matches: &[ByteMatch],
) -> Vec<ByteMatch> {
    let mut original_chars = CharCursor::new(original);
    let ranges: Vec<(usize, usize)> = matches
        .iter()
        .map(|m| {
            let start = original_chars.advance_to_byte(m.start).0;
            map.map_char_range(start, original_chars.advance_to_byte(m.end).0)
        })
        .collect();
    // Matches that touch one placeholder all extend to its bounds, so starts never decrease but
    // may lie before the previous end; ends are therefore read by a cursor of their own.
    let (mut starts, mut ends) = (CharCursor::new(mapped), CharCursor::new(mapped));
    let mapped = matches
        .iter()
        .zip(ranges)
        .map(|(m, (start, end))| ByteMatch {
            start: starts.advance_to_char(start).1,
            end: ends.advance_to_char(end).1,
            kind: m.kind,
        })
        .collect();
    merge_byte_matches(mapped)
}

/// Converts increasing positions between bytes and chars in one pass over the text.
struct CharCursor<'a> {
    rest: std::str::Chars<'a>,
    chars: usize,
    bytes: usize,
}

impl<'a> CharCursor<'a> {
    fn new(text: &'a str) -> Self {
        Self {
            rest: text.chars(),
            chars: 0,
            bytes: 0,
        }
    }

    fn advance_while(&mut self, more: impl Fn(&Self) -> bool) -> (usize, usize) {
        while more(self)
            && let Some(ch) = self.rest.next()
        {
            self.chars += 1;
            self.bytes += ch.len_utf8();
        }
        (self.chars, self.bytes)
    }

    fn advance_to_byte(&mut self, pos: usize) -> (usize, usize) {
        self.advance_while(|cursor| cursor.bytes < pos)
    }

    fn advance_to_char(&mut self, pos: usize) -> (usize, usize) {
        self.advance_while(|cursor| cursor.chars < pos)
    }
}

pub(crate) fn apply_byte_matches(text: &str, matches: &[ByteMatch]) -> RedactionResult {
    if matches.is_empty() {
        let char_len = text.chars().count();
        return RedactionResult {
            text: text.to_string(),
            offset_map: OffsetMap::identity(char_len),
            redactor_version: REDACTOR_VERSION,
        };
    }

    let mut next_match_idx: usize = 0;
    let mut open_starts: Vec<(usize, usize)> = Vec::new();
    let mut char_pos: usize = 0;
    let mut match_char_bounds: Vec<(usize, usize)> = vec![(0, 0); matches.len()];

    for (byte_idx, _) in text.char_indices() {
        while let Some(m) = matches.get(next_match_idx) {
            if m.start == byte_idx {
                open_starts.push((next_match_idx, char_pos));
                next_match_idx += 1;
            } else {
                break;
            }
        }
        let mut remaining = Vec::new();
        for (idx, start_ch) in open_starts.drain(..) {
            if let Some(m) = matches.get(idx) {
                if m.end == byte_idx {
                    if let Some(slot) = match_char_bounds.get_mut(idx) {
                        *slot = (start_ch, char_pos);
                    }
                } else {
                    remaining.push((idx, start_ch));
                }
            }
        }
        open_starts = remaining;
        char_pos += 1;
    }

    let orig_char_len = char_pos;
    for (idx, start_ch) in open_starts {
        if let Some(slot) = match_char_bounds.get_mut(idx) {
            *slot = (start_ch, orig_char_len);
        }
    }

    let mut out = String::with_capacity(text.len());
    let mut replacements = Vec::with_capacity(matches.len());
    let mut prev_byte: usize = 0;
    let mut prev_orig_char: usize = 0;
    let mut redacted_char_cursor: usize = 0;

    for (idx, m) in matches.iter().enumerate() {
        let Some(&(orig_start, orig_end)) = match_char_bounds.get(idx) else {
            continue;
        };
        if let Some(unchanged) = text.get(prev_byte..m.start) {
            out.push_str(unchanged);
        }
        redacted_char_cursor += orig_start.saturating_sub(prev_orig_char);

        let placeholder = m.kind.placeholder();
        let placeholder_chars = placeholder.chars().count();
        let redacted_start = redacted_char_cursor;
        let redacted_end = redacted_start + placeholder_chars;

        out.push_str(&placeholder);
        replacements.push(RedactionSpan {
            orig_start,
            orig_end,
            redacted_start,
            redacted_end,
            kind: m.kind,
        });

        prev_byte = m.end;
        prev_orig_char = orig_end;
        redacted_char_cursor = redacted_end;
    }

    if let Some(tail) = text.get(prev_byte..) {
        out.push_str(tail);
    }
    let redacted_char_len = redacted_char_cursor + orig_char_len.saturating_sub(prev_orig_char);

    RedactionResult {
        text: out,
        offset_map: OffsetMap::new(orig_char_len, redacted_char_len, replacements),
        redactor_version: REDACTOR_VERSION,
    }
}
