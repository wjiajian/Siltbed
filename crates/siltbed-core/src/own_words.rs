//! Separates a user's own words from tool-attached wrappers (`quoted_spans`,
//! `t3_quoted_spans`, and the single recognized fallback `<t3_code_instructions>`
//! wrapper) for desktop conversation display and fallback session titles (§15.1).
//!
//! Pure domain logic: no I/O, linear in input length, indexed by Unicode scalar
//! values (`char`).

use serde::{Deserialize, Serialize};

use crate::api::limits::MAX_SESSION_EVENT_CHARS;
use crate::model::QuotedSpan;

const T3_INSTR_OPEN: &str = "<t3_code_instructions>";
const T3_INSTR_CLOSE: &str = "</t3_code_instructions>";
const USER_REQ_OPEN: &str = "<user_request>";
const USER_REQ_CLOSE: &str = "</user_request>";
const CMD_NAME_OPEN: &str = "<command-name>";
const CMD_NAME_CLOSE: &str = "</command-name>";
const CMD_ARGS_OPEN: &str = "<command-args>";
const CMD_ARGS_CLOSE: &str = "</command-args>";
const PASTED_PREFIX: &str = "<pasted_content";

/// Category of a tool-attached span removed from the default own-words view (§15.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AddedKind {
    T3,
    Pasted,
    Tool,
}

/// One ordered piece of a user message after separating tool-attached content (§15.1, §15.5).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum OwnWordsPart {
    Text {
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        char_start: Option<usize>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        char_end: Option<usize>,
    },
    Added {
        kind: AddedKind,
        chars: usize,
    },
}

/// Separated view of a user message: the user's own words interleaved with summaries
/// of attached tool/pasted/T3 blocks (§15.1).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OwnWords {
    pub parts: Vec<OwnWordsPart>,
    pub truncated: bool,
}

/// How `resolve_session_title` should derive a fallback title from a human message (§15.1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TitleSource {
    /// Message had tool-attached content plus user words (or a slash command); use this text.
    OwnText(String),
    /// Message had no tool-attached content; use its raw text as before.
    Raw,
    /// Message consisted exclusively of tool/pasted/T3 content (not a command); check next human
    /// message before falling back to the first message's raw text.
    OnlyAdded,
}

enum SplitOutcome {
    Split(OwnWords),
    NoAdded,
    AllAdded,
}

fn mark_span(diff: &mut [isize], span: QuotedSpan, total_chars: usize) -> bool {
    let start = span.char_start.min(total_chars);
    let end = span.char_end.min(total_chars);
    if start < end {
        diff[start] += 1;
        diff[end] -= 1;
        true
    } else {
        false
    }
}

fn byte_to_char(char_bytes: &[usize], byte_idx: usize) -> usize {
    char_bytes
        .binary_search(&byte_idx)
        .unwrap_or_else(|idx| idx.min(char_bytes.len().saturating_sub(1)))
}

fn detect_fallback_t3_spans(
    raw: &str,
    char_bytes: &[usize],
    total_chars: usize,
) -> Vec<QuotedSpan> {
    let lead_ws = raw.len() - raw.trim_start().len();
    let Some(after_open) = raw
        .get(lead_ws..)
        .and_then(|s| s.strip_prefix(T3_INSTR_OPEN))
    else {
        return Vec::new();
    };
    let Some(rel_close) = after_open.find(T3_INSTR_CLOSE) else {
        return Vec::new();
    };
    let instr_end_byte = lead_ws + T3_INSTR_OPEN.len() + rel_close + T3_INSTR_CLOSE.len();
    let mut spans = vec![QuotedSpan::new(
        byte_to_char(char_bytes, lead_ws),
        byte_to_char(char_bytes, instr_end_byte),
    )];

    if let Some(rest) = raw.get(instr_end_byte..) {
        let ws_after = rest.len() - rest.trim_start().len();
        let req_start_byte = instr_end_byte + ws_after;
        if let Some(after_req_open) = raw
            .get(req_start_byte..)
            .and_then(|s| s.strip_prefix(USER_REQ_OPEN))
            && let Some(rel_last_close) = after_req_open.rfind(USER_REQ_CLOSE)
        {
            let req_open_end_byte = req_start_byte + USER_REQ_OPEN.len();
            let last_close_byte = req_open_end_byte + rel_last_close;
            spans.push(QuotedSpan::new(
                byte_to_char(char_bytes, req_start_byte),
                byte_to_char(char_bytes, req_open_end_byte),
            ));
            spans.push(QuotedSpan::new(
                byte_to_char(char_bytes, last_close_byte),
                total_chars,
            ));
        }
    }

    spans
}

fn extract_tag_inner<'a>(raw: &'a str, open: &str, close: &str) -> Option<&'a str> {
    let start = raw.find(open)? + open.len();
    let rel_end = raw.get(start..)?.find(close)?;
    raw.get(start..start + rel_end)
}

fn extract_slash_command(raw: &str) -> Option<String> {
    let name = extract_tag_inner(raw, CMD_NAME_OPEN, CMD_NAME_CLOSE)?.trim();
    if name.is_empty() {
        return None;
    }
    let args = extract_tag_inner(raw, CMD_ARGS_OPEN, CMD_ARGS_CLOSE)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    match args {
        Some(a) => Some(format!("{name} {a}")),
        None => Some(name.to_string()),
    }
}

fn push_part(parts: &mut Vec<OwnWordsPart>, part: OwnWordsPart) {
    match part {
        OwnWordsPart::Added { kind, chars } => {
            if chars == 0 {
                return;
            }
            if let Some(OwnWordsPart::Added {
                kind: prev_kind,
                chars: prev_chars,
            }) = parts.last_mut()
                && *prev_kind == kind
            {
                *prev_chars += chars;
                return;
            }
            parts.push(OwnWordsPart::Added { kind, chars });
        }
        OwnWordsPart::Text {
            text,
            char_start,
            char_end,
        } => {
            if !text.is_empty() {
                parts.push(OwnWordsPart::Text {
                    text,
                    char_start,
                    char_end,
                });
            }
        }
    }
}

fn truncate_parts(parts: Vec<OwnWordsPart>, max_text_chars: Option<usize>) -> OwnWords {
    let Some(limit) = max_text_chars else {
        return OwnWords {
            parts,
            truncated: false,
        };
    };

    let mut remaining = limit;
    let mut truncated = false;
    let mut out = Vec::with_capacity(parts.len());

    for part in parts {
        match part {
            OwnWordsPart::Added { kind, chars } => {
                push_part(&mut out, OwnWordsPart::Added { kind, chars });
            }
            OwnWordsPart::Text {
                text,
                char_start,
                char_end,
            } => {
                if remaining == 0 {
                    truncated = true;
                    continue;
                }
                if let Some((cut_byte, _)) = text.char_indices().nth(remaining) {
                    truncated = true;
                    let kept_chars = remaining;
                    remaining = 0;
                    if cut_byte > 0 {
                        push_part(
                            &mut out,
                            OwnWordsPart::Text {
                                text: text[..cut_byte].to_string(),
                                char_start,
                                char_end: char_start.map(|s| s + kept_chars),
                            },
                        );
                    }
                } else {
                    remaining -= text.chars().count();
                    push_part(
                        &mut out,
                        OwnWordsPart::Text {
                            text,
                            char_start,
                            char_end,
                        },
                    );
                }
            }
        }
    }

    OwnWords {
        parts: out,
        truncated,
    }
}

fn flush_text_run(
    raw: &str,
    char_bytes: &[usize],
    run_start: usize,
    run_end: usize,
    parts: &mut Vec<OwnWordsPart>,
    has_text: &mut bool,
) {
    if run_start >= run_end {
        return;
    }
    let gap = &raw[char_bytes[run_start]..char_bytes[run_end]];
    let trimmed_start_str = gap.trim_start();
    if trimmed_start_str.is_empty() {
        return;
    }
    let trimmed = trimmed_start_str.trim_end();
    let lead_bytes = gap.len() - trimmed_start_str.len();
    let lead_chars = gap[..lead_bytes].chars().count();
    let trimmed_chars = trimmed.chars().count();
    let cs = run_start + lead_chars;
    let ce = cs + trimmed_chars;
    *has_text = true;
    push_part(
        parts,
        OwnWordsPart::Text {
            text: trimmed.to_string(),
            char_start: Some(cs),
            char_end: Some(ce),
        },
    );
}

fn flush_added_run(
    raw: &str,
    char_bytes: &[usize],
    run_start: usize,
    run_end: usize,
    run_has_t3: bool,
    parts: &mut Vec<OwnWordsPart>,
) {
    if run_start >= run_end {
        return;
    }
    let added_slice = &raw[char_bytes[run_start]..char_bytes[run_end]];
    let kind = if added_slice.trim_start().starts_with(PASTED_PREFIX) {
        AddedKind::Pasted
    } else if run_has_t3 {
        AddedKind::T3
    } else {
        AddedKind::Tool
    };
    push_part(
        parts,
        OwnWordsPart::Added {
            kind,
            chars: run_end - run_start,
        },
    );
}

fn split_own_words(
    raw: &str,
    quoted_spans: &[QuotedSpan],
    t3_quoted_spans: &[QuotedSpan],
    max_text_chars: Option<usize>,
) -> SplitOutcome {
    if raw.is_empty() {
        return SplitOutcome::NoAdded;
    }

    let mut char_bytes = Vec::with_capacity(raw.len() + 1);
    for (b, _) in raw.char_indices() {
        char_bytes.push(b);
    }
    char_bytes.push(raw.len());
    let total_chars = char_bytes.len() - 1;

    // Linear difference arrays over Unicode char positions: no span sorting (§15.5).
    let mut added_diff = vec![0_isize; total_chars + 1];
    let mut t3_diff = vec![0_isize; total_chars + 1];
    let mut any_added = false;

    if quoted_spans.is_empty() && t3_quoted_spans.is_empty() {
        for span in detect_fallback_t3_spans(raw, &char_bytes, total_chars) {
            if mark_span(&mut added_diff, span, total_chars) {
                mark_span(&mut t3_diff, span, total_chars);
                any_added = true;
            }
        }
    } else {
        for &span in quoted_spans {
            any_added |= mark_span(&mut added_diff, span, total_chars);
        }
        for &span in t3_quoted_spans {
            if mark_span(&mut added_diff, span, total_chars) {
                mark_span(&mut t3_diff, span, total_chars);
                any_added = true;
            }
        }
    }

    if !any_added {
        return SplitOutcome::NoAdded;
    }

    let mut parts: Vec<OwnWordsPart> = Vec::new();
    let mut has_text = false;
    let mut added_depth: isize = 0;
    let mut t3_depth: isize = 0;
    let mut in_added = false;
    let mut run_start = 0usize;
    let mut run_has_t3 = false;

    for i in 0..total_chars {
        added_depth += added_diff[i];
        t3_depth += t3_diff[i];
        let now_added = added_depth > 0;

        if i == 0 {
            in_added = now_added;
            run_start = 0;
            run_has_t3 = now_added && t3_depth > 0;
        } else if now_added != in_added {
            if in_added {
                flush_added_run(raw, &char_bytes, run_start, i, run_has_t3, &mut parts);
            } else {
                flush_text_run(raw, &char_bytes, run_start, i, &mut parts, &mut has_text);
            }
            in_added = now_added;
            run_start = i;
            run_has_t3 = now_added && t3_depth > 0;
        } else if now_added {
            run_has_t3 |= t3_depth > 0;
        }
    }

    if in_added {
        flush_added_run(
            raw,
            &char_bytes,
            run_start,
            total_chars,
            run_has_t3,
            &mut parts,
        );
    } else {
        flush_text_run(
            raw,
            &char_bytes,
            run_start,
            total_chars,
            &mut parts,
            &mut has_text,
        );
    }

    if !has_text {
        let Some(cmd_text) = extract_slash_command(raw) else {
            return SplitOutcome::AllAdded;
        };
        let mut cmd_parts = Vec::with_capacity(parts.len() + 1);
        cmd_parts.push(OwnWordsPart::Text {
            text: cmd_text,
            char_start: None,
            char_end: None,
        });
        cmd_parts.extend(parts);
        return SplitOutcome::Split(truncate_parts(cmd_parts, max_text_chars));
    }

    SplitOutcome::Split(truncate_parts(parts, max_text_chars))
}

/// Separate user words from attached spans, capping total user-word characters at
/// [`MAX_SESSION_EVENT_CHARS`] (§15.1).
pub fn extract_own_words(
    raw: &str,
    quoted_spans: &[QuotedSpan],
    t3_quoted_spans: &[QuotedSpan],
) -> Option<OwnWords> {
    match split_own_words(
        raw,
        quoted_spans,
        t3_quoted_spans,
        Some(MAX_SESSION_EVENT_CHARS),
    ) {
        SplitOutcome::Split(ow) => Some(ow),
        SplitOutcome::NoAdded | SplitOutcome::AllAdded => None,
    }
}

/// Determine the title-source text for a human message without the 4,000-character truncation
/// limit (§15.1).
pub fn extract_title_source(
    raw: &str,
    quoted_spans: &[QuotedSpan],
    t3_quoted_spans: &[QuotedSpan],
) -> TitleSource {
    match split_own_words(raw, quoted_spans, t3_quoted_spans, None) {
        SplitOutcome::Split(ow) => {
            let mut joined = String::new();
            for part in ow.parts {
                if let OwnWordsPart::Text { text, .. } = part {
                    if !joined.is_empty() {
                        joined.push(' ');
                    }
                    joined.push_str(&text);
                }
            }
            TitleSource::OwnText(joined)
        }
        SplitOutcome::NoAdded => TitleSource::Raw,
        SplitOutcome::AllAdded => TitleSource::OnlyAdded,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::merge_quoted_spans;

    fn char_span(raw: &str, sub: &str) -> QuotedSpan {
        let byte_start = raw.find(sub).expect("substring must exist");
        let char_start = raw[..byte_start].chars().count();
        let char_end = char_start + sub.chars().count();
        QuotedSpan::new(char_start, char_end)
    }

    #[test]
    fn returns_none_when_no_added_spans_and_no_t3_wrapper() {
        let raw = "请帮我把导出的报表改成 UTF-8 编码。";
        assert_eq!(extract_own_words(raw, &[], &[]), None);
        assert_eq!(extract_title_source(raw, &[], &[]), TitleSource::Raw);
        assert_eq!(extract_own_words("", &[], &[]), None);
    }

    #[test]
    fn classifies_pasted_t3_and_tool_and_preserves_order() {
        let t3_head = "<t3_code_instructions>系统说明🚀</t3_code_instructions>\n";
        let own_1 = "先看这段日志";
        let pasted = "  <pasted_content id=\"1\">ERROR 500 故障</pasted_content>";
        let own_2 = "然后帮我修好";
        let tool = "<system-reminder>hook note</system-reminder>";
        let raw = format!("{t3_head}{own_1}\n{pasted}\n{own_2}\n{tool}");

        let t3_span = char_span(&raw, t3_head);
        let pasted_span = char_span(&raw, pasted);
        let tool_span = char_span(&raw, tool);

        let own_1_span = char_span(&raw, own_1);
        let own_2_span = char_span(&raw, own_2);
        let res = extract_own_words(&raw, &[pasted_span, tool_span], &[t3_span])
            .expect("should split own words");
        assert!(!res.truncated);
        assert_eq!(
            res.parts,
            vec![
                OwnWordsPart::Added {
                    kind: AddedKind::T3,
                    chars: t3_head.chars().count(),
                },
                OwnWordsPart::Text {
                    text: own_1.to_string(),
                    char_start: Some(own_1_span.char_start),
                    char_end: Some(own_1_span.char_end),
                },
                OwnWordsPart::Added {
                    kind: AddedKind::Pasted,
                    chars: pasted.chars().count(),
                },
                OwnWordsPart::Text {
                    text: own_2.to_string(),
                    char_start: Some(own_2_span.char_start),
                    char_end: Some(own_2_span.char_end),
                },
                OwnWordsPart::Added {
                    kind: AddedKind::Tool,
                    chars: tool.chars().count(),
                },
            ]
        );
    }

    #[test]
    fn pasted_takes_priority_over_t3_overlap() {
        let pasted = " \n<pasted_content>片段内容</pasted_content>";
        let raw = format!("{pasted}\n请检查这里");
        let span = char_span(&raw, pasted);
        // Overlapping both quoted_spans and t3_quoted_spans -> `<pasted_content` wins.
        let own_span = char_span(&raw, "请检查这里");
        let res = extract_own_words(&raw, &[span], &[span]).expect("should split");
        assert_eq!(
            res.parts,
            vec![
                OwnWordsPart::Added {
                    kind: AddedKind::Pasted,
                    chars: pasted.chars().count(),
                },
                OwnWordsPart::Text {
                    text: "请检查这里".to_string(),
                    char_start: Some(own_span.char_start),
                    char_end: Some(own_span.char_end),
                },
            ]
        );
    }

    #[test]
    fn merges_adjacent_same_kind_added_spans_when_gap_is_whitespace_only() {
        let p1 = "<pasted_content id=\"1\">aaa</pasted_content>";
        let p2 = "<pasted_content id=\"2\">bbbb</pasted_content>";
        let tool = "<system-reminder>note</system-reminder>";
        let raw = format!("{p1}   \n\t  {p2}  {tool}\n请对比两段");

        let s1 = char_span(&raw, p1);
        let s2 = char_span(&raw, p2);
        let s3 = char_span(&raw, tool);

        let own_span = char_span(&raw, "请对比两段");
        let res = extract_own_words(&raw, &[s1, s2, s3], &[]).expect("should split");
        assert_eq!(
            res.parts,
            vec![
                OwnWordsPart::Added {
                    kind: AddedKind::Pasted,
                    chars: p1.chars().count() + p2.chars().count(),
                },
                OwnWordsPart::Added {
                    kind: AddedKind::Tool,
                    chars: tool.chars().count(),
                },
                OwnWordsPart::Text {
                    text: "请对比两段".to_string(),
                    char_start: Some(own_span.char_start),
                    char_end: Some(own_span.char_end),
                },
            ]
        );
    }

    #[test]
    fn fallback_t3_instructions_without_user_request_uses_first_close_tag() {
        let block = "<t3_code_instructions>rules</t3_code_instructions>";
        let body = "我的问题里提到了 </t3_code_instructions> 这个标签";
        let raw = format!("  \n{block}\n\n  {body}  ");

        let body_span = char_span(&raw, body);
        let res = extract_own_words(&raw, &[], &[]).expect("fallback should recognize T3 header");
        assert!(!res.truncated);
        assert_eq!(
            res.parts,
            vec![
                OwnWordsPart::Added {
                    kind: AddedKind::T3,
                    chars: block.chars().count(),
                },
                OwnWordsPart::Text {
                    text: body.to_string(),
                    char_start: Some(body_span.char_start),
                    char_end: Some(body_span.char_end),
                },
            ]
        );
    }

    #[test]
    fn fallback_t3_instructions_with_closed_user_request_uses_last_close_tag() {
        let instr = "<t3_code_instructions>tool guide</t3_code_instructions>";
        let open_req = "<user_request>";
        let user_body = "请处理这段包含 </user_request> 的示例";
        let tail = "</user_request><runtime_info>env</runtime_info>";
        let raw = format!("{instr}\n\n{open_req}\n{user_body}\n{tail}");

        let body_span = char_span(&raw, user_body);
        let res = extract_own_words(&raw, &[], &[]).expect("fallback should split wrapper");
        assert!(!res.truncated);
        assert_eq!(
            res.parts,
            vec![
                OwnWordsPart::Added {
                    kind: AddedKind::T3,
                    chars: instr.chars().count() + open_req.chars().count(),
                },
                OwnWordsPart::Text {
                    text: user_body.to_string(),
                    char_start: Some(body_span.char_start),
                    char_end: Some(body_span.char_end),
                },
                OwnWordsPart::Added {
                    kind: AddedKind::T3,
                    chars: tail.chars().count(),
                },
            ]
        );
    }

    #[test]
    fn fallback_t3_instructions_with_unclosed_user_request_only_counts_first_block() {
        let instr = "<t3_code_instructions>tool guide</t3_code_instructions>";
        let rest = "<user_request>\n用户的话没有结束标签";
        let raw = format!("{instr}\n{rest}");

        let rest_span = char_span(&raw, rest);
        let res = extract_own_words(&raw, &[], &[]).expect("should keep first T3 block only");
        assert_eq!(
            res.parts,
            vec![
                OwnWordsPart::Added {
                    kind: AddedKind::T3,
                    chars: instr.chars().count(),
                },
                OwnWordsPart::Text {
                    text: rest.to_string(),
                    char_start: Some(rest_span.char_start),
                    char_end: Some(rest_span.char_end),
                },
            ]
        );
    }

    #[test]
    fn fallback_does_not_guess_other_patterns() {
        assert_eq!(
            extract_own_words("<t3_code_instructions>unclosed", &[], &[]),
            None
        );
        assert_eq!(
            extract_own_words(
                "前缀 <t3_code_instructions>x</t3_code_instructions> 后缀",
                &[],
                &[]
            ),
            None
        );
        assert_eq!(
            extract_own_words("<user_request>只有请求标签</user_request>", &[], &[]),
            None
        );
        assert_eq!(
            extract_own_words("<system-reminder>abc</system-reminder> 你好", &[], &[]),
            None
        );
    }

    #[test]
    fn slash_command_extracted_when_only_added_spans_remain() {
        let raw_with_args =
            "<command-name>/review</command-name><command-args>pr 42</command-args>";
        let full = QuotedSpan::new(0, raw_with_args.chars().count());
        let res = extract_own_words(raw_with_args, &[full], &[]).expect("command with args");
        assert!(!res.truncated);
        assert_eq!(
            res.parts,
            vec![
                OwnWordsPart::Text {
                    text: "/review pr 42".to_string(),
                    char_start: None,
                    char_end: None,
                },
                OwnWordsPart::Added {
                    kind: AddedKind::Tool,
                    chars: raw_with_args.chars().count(),
                },
            ]
        );
        assert_eq!(
            extract_title_source(raw_with_args, &[full], &[]),
            TitleSource::OwnText("/review pr 42".to_string())
        );

        let raw_no_args = "<command-name>/clear</command-name>";
        let full_no_args = QuotedSpan::new(0, raw_no_args.chars().count());
        let res_no_args =
            extract_own_words(raw_no_args, &[full_no_args], &[]).expect("command only");
        assert_eq!(
            res_no_args.parts,
            vec![
                OwnWordsPart::Text {
                    text: "/clear".to_string(),
                    char_start: None,
                    char_end: None,
                },
                OwnWordsPart::Added {
                    kind: AddedKind::Tool,
                    chars: raw_no_args.chars().count(),
                },
            ]
        );

        let raw_empty_args =
            "<command-name>/compact</command-name><command-args>   </command-args>";
        let full_empty = QuotedSpan::new(0, raw_empty_args.chars().count());
        let res_empty = extract_own_words(raw_empty_args, &[full_empty], &[]).expect("empty args");
        assert_eq!(
            res_empty.parts[0],
            OwnWordsPart::Text {
                text: "/compact".to_string(),
                char_start: None,
                char_end: None,
            }
        );
    }

    #[test]
    fn all_added_without_command_returns_none_and_only_added_for_title() {
        let raw = "<pasted_content>一整段纯粘贴的构建日志</pasted_content>";
        let full = QuotedSpan::new(0, raw.chars().count());
        assert_eq!(extract_own_words(raw, &[full], &[]), None);
        assert_eq!(
            extract_title_source(raw, &[full], &[]),
            TitleSource::OnlyAdded
        );

        let empty_t3 =
            "<t3_code_instructions>rules</t3_code_instructions>\n<user_request>   </user_request>";
        assert_eq!(extract_own_words(empty_t3, &[], &[]), None);
        assert_eq!(
            extract_title_source(empty_t3, &[], &[]),
            TitleSource::OnlyAdded
        );
    }

    #[test]
    fn handles_out_of_bounds_reversed_unsorted_and_overlapping_spans() {
        let raw = "前段<pasted_content>贴</pasted_content>中段<tool>工</tool>后段";
        let p = char_span(raw, "<pasted_content>贴</pasted_content>");
        let t = char_span(raw, "<tool>工</tool>");
        // Unsorted, overlapping, reversed, and far out-of-bounds spans must never panic.
        let messy_quoted = [
            QuotedSpan::new(t.char_start, raw.chars().count() + 500),
            QuotedSpan::new(50, 10),
            QuotedSpan::new(10_000, 20_000),
            p,
            QuotedSpan::new(p.char_start + 1, p.char_end),
        ];
        let res = extract_own_words(raw, &messy_quoted, &[QuotedSpan::new(999, 100)])
            .expect("clamped spans should still extract");
        assert!(!res.truncated);
        let mid = char_span(raw, "中段");
        assert_eq!(
            res.parts[0],
            OwnWordsPart::Text {
                text: "前段".to_string(),
                char_start: Some(0),
                char_end: Some(2),
            }
        );
        assert_eq!(
            res.parts[2],
            OwnWordsPart::Text {
                text: "中段".to_string(),
                char_start: Some(mid.char_start),
                char_end: Some(mid.char_end),
            }
        );
    }

    #[test]
    fn truncates_user_words_at_max_session_event_chars_and_title_is_unbounded() {
        let t3_head = "X".repeat(6_000);
        let t3_tail = "Y".repeat(300);
        // Exact 4000 chars -> NOT truncated.
        let exact_body = "甲".repeat(MAX_SESSION_EVENT_CHARS);
        let raw_exact = format!("{t3_head}{exact_body}{t3_tail}");
        let exact_t3 = [
            QuotedSpan::new(0, 6_000),
            QuotedSpan::new(
                6_000 + MAX_SESSION_EVENT_CHARS,
                6_000 + MAX_SESSION_EVENT_CHARS + 300,
            ),
        ];
        let exact = extract_own_words(&raw_exact, &[], &exact_t3).expect("exact 4000");
        assert!(!exact.truncated);
        assert_eq!(
            exact.parts,
            vec![
                OwnWordsPart::Added {
                    kind: AddedKind::T3,
                    chars: 6_000,
                },
                OwnWordsPart::Text {
                    text: exact_body,
                    char_start: Some(6_000),
                    char_end: Some(6_000 + MAX_SESSION_EVENT_CHARS),
                },
                OwnWordsPart::Added {
                    kind: AddedKind::T3,
                    chars: 300,
                },
            ]
        );

        // 4001+ chars across two parts -> capped at 4000 and truncated = true.
        let part1 = "乙".repeat(3_500);
        let pasted = "<pasted_content>贴</pasted_content>";
        let part2 = "丙".repeat(800);
        let raw_long = format!("{t3_head}{part1}{pasted}{part2}{t3_tail}");
        let p1_end = 6_000 + 3_500;
        let pasted_end = p1_end + pasted.chars().count();
        let p2_end = pasted_end + 800;
        let res = extract_own_words(
            &raw_long,
            &[QuotedSpan::new(p1_end, pasted_end)],
            &[
                QuotedSpan::new(0, 6_000),
                QuotedSpan::new(p2_end, p2_end + 300),
            ],
        )
        .expect("truncated long user words");
        assert!(res.truncated);
        let total_text_chars: usize = res
            .parts
            .iter()
            .map(|p| match p {
                OwnWordsPart::Text { text, .. } => text.chars().count(),
                OwnWordsPart::Added { .. } => 0,
            })
            .sum();
        assert_eq!(total_text_chars, MAX_SESSION_EVENT_CHARS);
        // Trailing T3 span is preserved so T3 footer reflects full T3 char count.
        assert_eq!(
            res.parts.last(),
            Some(&OwnWordsPart::Added {
                kind: AddedKind::T3,
                chars: 300,
            })
        );

        // Title source is NOT affected by the 4,000-char cap: spaces past 4,000 still preserve text.
        let title_raw = format!(
            "{t3_head}前缀{}后缀标题",
            " ".repeat(MAX_SESSION_EVENT_CHARS + 50)
        );
        let TitleSource::OwnText(title_text) =
            extract_title_source(&title_raw, &[], &[QuotedSpan::new(0, 6_000)])
        else {
            panic!("expected OwnText");
        };
        assert!(title_text.ends_with("后缀标题"));
    }

    fn assert_text_parts_match_raw(case: usize, raw_chars: &[char], ow: &OwnWords) {
        let total = raw_chars.len();
        for win in ow.parts.windows(2) {
            if let (OwnWordsPart::Added { kind: k1, .. }, OwnWordsPart::Added { kind: k2, .. }) =
                (&win[0], &win[1])
            {
                assert_ne!(k1, k2, "case {case}: adjacent same-kind added not merged");
            }
        }
        for part in &ow.parts {
            if let OwnWordsPart::Text {
                text,
                char_start,
                char_end,
            } = part
            {
                assert!(!text.is_empty(), "case {case}: empty text part");
                assert_eq!(text.trim(), text, "case {case}: untrimmed text part");
                let cs = char_start.expect("case {case}: non-command text must have char_start");
                let ce = char_end.expect("case {case}: non-command text must have char_end");
                assert!(cs < ce && ce <= total, "case {case}: invalid char range");
                let sliced: String = raw_chars[cs..ce].iter().collect();
                assert_eq!(
                    sliced, *text,
                    "case {case}: raw[char_start..char_end] must match text char-for-char"
                );
            }
        }
    }

    fn verify_alignment_to_raw(
        case: usize,
        raw_chars: &[char],
        merged_added: &[QuotedSpan],
        ow: &OwnWords,
    ) {
        let total = raw_chars.len();
        assert_text_parts_match_raw(case, raw_chars, ow);

        let mut cursor = 0usize;
        let mut added_idx = 0usize;

        for part in &ow.parts {
            while cursor < total && raw_chars[cursor].is_whitespace() {
                if added_idx < merged_added.len() && merged_added[added_idx].char_start == cursor {
                    break;
                }
                cursor += 1;
            }
            match part {
                OwnWordsPart::Text {
                    text,
                    char_start,
                    char_end,
                } => {
                    let t_chars: Vec<char> = text.chars().collect();
                    assert!(
                        cursor + t_chars.len() <= total,
                        "case {case}: text overflow"
                    );
                    assert_eq!(
                        *char_start,
                        Some(cursor),
                        "case {case}: char_start mismatch"
                    );
                    assert_eq!(
                        *char_end,
                        Some(cursor + t_chars.len()),
                        "case {case}: char_end mismatch"
                    );
                    assert_eq!(
                        &raw_chars[cursor..cursor + t_chars.len()],
                        t_chars.as_slice(),
                        "case {case}: text mismatch at {cursor}"
                    );
                    cursor += t_chars.len();
                }
                OwnWordsPart::Added { chars, .. } => {
                    let mut accounted = 0usize;
                    while accounted < *chars {
                        while cursor < total
                            && added_idx < merged_added.len()
                            && cursor < merged_added[added_idx].char_start
                        {
                            assert!(
                                raw_chars[cursor].is_whitespace(),
                                "case {case}: non-whitespace dropped at {cursor}"
                            );
                            cursor += 1;
                        }
                        assert!(
                            added_idx < merged_added.len(),
                            "case {case}: added overflow"
                        );
                        let sp = merged_added[added_idx];
                        assert_eq!(cursor, sp.char_start, "case {case}: span misalignment");
                        accounted += sp.char_end - sp.char_start;
                        cursor = sp.char_end;
                        added_idx += 1;
                    }
                    assert_eq!(accounted, *chars, "case {case}: added chars mismatch");
                }
            }
        }

        while cursor < total {
            assert!(
                raw_chars[cursor].is_whitespace(),
                "case {case}: trailing non-whitespace dropped at {cursor}"
            );
            cursor += 1;
        }
        assert_eq!(
            added_idx,
            merged_added.len(),
            "case {case}: unused added spans"
        );
    }

    #[test]
    fn randomized_2500_cases_align_back_to_raw_without_loss_or_duplication() {
        let mut seed: u64 = 0x517B_ED15_0100_0001;
        let mut next_usize = |bound: usize| -> usize {
            seed = seed
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            let m = u64::try_from(bound).expect("bound fits u64");
            usize::try_from(seed % m).expect("remainder fits usize")
        };

        let pieces = [
            "你好世界",
            "导出 UTF-8",
            "🚀✨",
            " ",
            "   ",
            "\n\t ",
            "<pasted_content>贴入内容</pasted_content>",
            "<pasted_content id=\"2\">多行\n日志</pasted_content>",
            "<system-reminder>工具提示</system-reminder>",
            "abc123",
            "标点，。！？",
        ];

        let mut split_count = 0usize;

        for case in 0..2_500 {
            let num_pieces = next_usize(14) + 1;
            let mut raw = String::new();
            for _ in 0..num_pieces {
                raw.push_str(pieces[next_usize(pieces.len())]);
            }
            let raw_chars: Vec<char> = raw.chars().collect();
            let total = raw_chars.len();

            let q_cnt = next_usize(6);
            let t3_cnt = next_usize(4);
            let mut quoted = Vec::with_capacity(q_cnt);
            for _ in 0..q_cnt {
                quoted.push(QuotedSpan::new(
                    next_usize(total + 10),
                    next_usize(total + 10),
                ));
            }
            let mut t3 = Vec::with_capacity(t3_cnt);
            for _ in 0..t3_cnt {
                t3.push(QuotedSpan::new(
                    next_usize(total + 10),
                    next_usize(total + 10),
                ));
            }

            let mut clamped = Vec::new();
            for s in quoted.iter().chain(&t3) {
                let a = s.char_start.min(total);
                let b = s.char_end.min(total);
                if a < b {
                    clamped.push(QuotedSpan::new(a, b));
                }
            }
            let merged_added = merge_quoted_spans(&clamped);

            let Some(ow) = extract_own_words(&raw, &quoted, &t3) else {
                if !merged_added.is_empty() {
                    let mut c = 0usize;
                    for sp in &merged_added {
                        assert!(
                            raw_chars[c..sp.char_start]
                                .iter()
                                .all(|ch| ch.is_whitespace()),
                            "case {case}: returned None despite non-ws gap"
                        );
                        c = sp.char_end;
                    }
                    assert!(
                        raw_chars[c..total].iter().all(|ch| ch.is_whitespace()),
                        "case {case}: returned None despite non-ws tail"
                    );
                }
                continue;
            };
            split_count += 1;
            assert!(!ow.truncated, "case {case}: short random input truncated");
            assert!(
                !merged_added.is_empty(),
                "case {case}: random pool has no t3_code_instructions, so added must be non-empty"
            );
            verify_alignment_to_raw(case, &raw_chars, &merged_added, &ow);
        }
        assert!(
            split_count >= 1_500,
            "expected at least 1,500 split cases, got {split_count}"
        );
    }

    #[test]
    fn text_part_char_ranges_match_raw_including_truncation_and_none_for_slash_command() {
        let raw = "  <t3_code_instructions>前置说明</t3_code_instructions>\n  第一段 🚀 内容  <pasted_content>贴入</pasted_content>\t第二段内容\n";
        let raw_chars: Vec<char> = raw.chars().collect();
        let t3 = char_span(raw, "<t3_code_instructions>前置说明</t3_code_instructions>");
        let pasted = char_span(raw, "<pasted_content>贴入</pasted_content>");
        let ow = extract_own_words(raw, &[pasted], &[t3]).expect("should split");
        for part in &ow.parts {
            if let OwnWordsPart::Text {
                text,
                char_start,
                char_end,
            } = part
            {
                let cs = char_start.expect("normal text part must carry char_start");
                let ce = char_end.expect("normal text part must carry char_end");
                let extracted: String = raw_chars[cs..ce].iter().collect();
                assert_eq!(extracted, *text);
            }
        }

        // Slash command synthesized text part has None for both char_start and char_end (§15.5).
        let cmd_raw = "<command-name>/plan</command-name><command-args>step1</command-args>";
        let cmd_span = QuotedSpan::new(0, cmd_raw.chars().count());
        let cmd_ow = extract_own_words(cmd_raw, &[cmd_span], &[]).expect("slash command");
        assert_eq!(
            cmd_ow.parts[0],
            OwnWordsPart::Text {
                text: "/plan step1".into(),
                char_start: None,
                char_end: None,
            }
        );

        // Truncated text part's char_end reflects the truncated length and matches raw[cs..ce].
        let t3_head = "T".repeat(120);
        let long_user = "甲乙丙丁".repeat(1_100);
        let trunc_raw = format!("{t3_head}  {long_user}");
        let trunc_chars: Vec<char> = trunc_raw.chars().collect();
        let trunc_ow =
            extract_own_words(&trunc_raw, &[], &[QuotedSpan::new(0, 120)]).expect("trunc");
        assert!(trunc_ow.truncated);
        let OwnWordsPart::Text {
            text,
            char_start: Some(cs),
            char_end: Some(ce),
        } = &trunc_ow.parts[1]
        else {
            panic!("expected truncated text part with char range");
        };
        assert_eq!(*cs, 122);
        assert_eq!(*ce, 122 + MAX_SESSION_EVENT_CHARS);
        assert_eq!(trunc_chars[*cs..*ce].iter().collect::<String>(), *text);
    }

    #[test]
    fn difference_array_handles_20000_unsorted_overlapping_spans_linearly() {
        let head = "T".repeat(1_000);
        let user = "请保持线性时间拆分。";
        let tail = "Z".repeat(1_000);
        let raw = format!("{head}{user}{tail}");
        let raw_chars: Vec<char> = raw.chars().collect();
        let user_start = 1_000;
        let user_end = user_start + user.chars().count();

        let mut quoted = Vec::with_capacity(20_000);
        for i in (0..10_000).rev() {
            let off = i % 900;
            quoted.push(QuotedSpan::new(off, off + 100));
            quoted.push(QuotedSpan::new(user_end + off, user_end + off + 100));
        }
        let ow = extract_own_words(&raw, &quoted, &[QuotedSpan::new(0, 1_000)]).expect("split");
        assert_eq!(
            ow.parts,
            vec![
                OwnWordsPart::Added {
                    kind: AddedKind::T3,
                    chars: 1_000,
                },
                OwnWordsPart::Text {
                    text: user.to_string(),
                    char_start: Some(user_start),
                    char_end: Some(user_end),
                },
                OwnWordsPart::Added {
                    kind: AddedKind::Tool,
                    chars: 999,
                },
                OwnWordsPart::Text {
                    text: "Z".to_string(),
                    char_start: Some(raw_chars.len() - 1),
                    char_end: Some(raw_chars.len()),
                },
            ]
        );
    }
}
