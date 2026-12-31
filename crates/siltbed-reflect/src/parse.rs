//! Strict JSON parsing and pre-storage verification of reflection proposals.

use std::collections::HashMap;

use serde_json::Value;
use siltbed_core::model::{Category, Stance, is_invisible_format_char, validate_remember_limits};
use siltbed_core::reflect::{
    REFLECT_MAX_PROPOSALS_PER_SESSION, ReflectExistingMemory, ReflectProposalInput, ReflectTurn,
};

use crate::error::ReflectError;
use crate::types::{DropCounts, ReflectParseOutcome};

/// Chinese phrases that explicitly ask to remember a fact or lesson (§3).
pub const EXPLICIT_REMEMBER_ZH: &[&str] = &["记住", "记一下", "记下来", "别忘"];

/// English phrases that explicitly ask to remember a fact or lesson (matched case-insensitively
/// on ASCII word boundaries, whitespace-collapsed).
pub const EXPLICIT_REMEMBER_EN: &[&str] = &["remember", "note that"];

/// Return `true` iff `user_text` explicitly asks to remember something (required for `fact` and
/// `lesson` proposals per `docs/REFLECT_PLAN.md` §3).
pub fn has_explicit_remember_request(user_text: &str) -> bool {
    let cleaned: String = user_text
        .chars()
        .filter(|&c| !is_invisible_format_char(c))
        .collect();
    if EXPLICIT_REMEMBER_ZH.iter().any(|&kw| cleaned.contains(kw)) {
        return true;
    }
    let lowered = collapse_whitespace(&cleaned).to_ascii_lowercase();
    EXPLICIT_REMEMBER_EN
        .iter()
        .any(|&kw| contains_ascii_word_phrase(&lowered, kw))
}

/// Strictly parse model JSON output and verify every item against `turns`, `existing_memories`,
/// and `siltbed-core` limits. Invalid items are discarded and counted by reason in
/// [`ReflectParseOutcome::dropped`].
pub fn parse_and_verify(
    raw_json: &str,
    turns: &[ReflectTurn],
    existing_memories: &[ReflectExistingMemory],
) -> Result<ReflectParseOutcome, ReflectError> {
    let parsed: Value = serde_json::from_str(raw_json).map_err(|_| ReflectError::BadOutput)?;
    let Some(items) = parsed
        .as_object()
        .and_then(|obj| obj.get("items"))
        .and_then(Value::as_array)
    else {
        return Err(ReflectError::BadOutput);
    };

    let turns_by_id: HashMap<&str, (&ReflectTurn, String)> = turns
        .iter()
        .filter(|t| t.is_new)
        .map(|t| (t.short_id.as_str(), (t, collapse_whitespace(&t.user_text))))
        .collect();
    let memories_by_id: HashMap<&str, &ReflectExistingMemory> = existing_memories
        .iter()
        .map(|m| (m.short_id.as_str(), m))
        .collect();

    let mut proposals = Vec::new();
    let mut dropped = DropCounts::default();

    if items.len() > REFLECT_MAX_PROPOSALS_PER_SESSION {
        dropped.over_limit = items.len() - REFLECT_MAX_PROPOSALS_PER_SESSION;
    }

    for item in items.iter().take(REFLECT_MAX_PROPOSALS_PER_SESSION) {
        let Some(raw) = extract_raw_item(item) else {
            dropped.invalid_format += 1;
            continue;
        };

        let Ok(category) = raw.category.parse::<Category>() else {
            dropped.invalid_category += 1;
            continue;
        };

        let Some(&(turn, ref norm_user_text)) = turns_by_id.get(raw.from) else {
            dropped.unknown_turn += 1;
            continue;
        };

        if matches!(category, Category::Fact | Category::Lesson)
            && !has_explicit_remember_request(&turn.user_text)
        {
            dropped.implicit_fact_or_lesson += 1;
            continue;
        }

        let (supersedes_memory_id, expected_target_effective_version) = if raw.action == "new" {
            (None, None)
        } else if let Some(mem) = memories_by_id.get(raw.action)
            && mem.can_supersede
        {
            (
                Some(mem.memory_id.clone()),
                Some(mem.effective_version_id.clone()),
            )
        } else {
            dropped.invalid_action += 1;
            continue;
        };

        if raw.body.trim().is_empty()
            || raw.reason.trim().is_empty()
            || raw.quote.trim().is_empty()
            || validate_remember_limits(
                raw.title,
                raw.body,
                raw.reason,
                Some(raw.quote),
                0,
                1.0,
                None,
            )
            .is_err()
        {
            dropped.invalid_fields += 1;
            continue;
        }

        let norm_quote = collapse_whitespace(raw.quote);
        if norm_quote.is_empty() || !norm_user_text.contains(&norm_quote) {
            dropped.quote_mismatch += 1;
            continue;
        }

        proposals.push(ReflectProposalInput {
            event_id: turn.event_id.clone(),
            category,
            stance: Stance::Affirmed,
            title: raw.title.trim().to_owned(),
            body: raw.body.trim().to_owned(),
            reason: raw.reason.trim().to_owned(),
            quote: raw.quote.trim().to_owned(),
            supersedes_memory_id,
            expected_target_effective_version,
        });
    }

    Ok(ReflectParseOutcome { proposals, dropped })
}

struct RawItem<'a> {
    action: &'a str,
    category: &'a str,
    title: &'a str,
    body: &'a str,
    reason: &'a str,
    from: &'a str,
    quote: &'a str,
}

fn extract_raw_item(value: &Value) -> Option<RawItem<'_>> {
    let obj = value.as_object()?;
    Some(RawItem {
        action: obj.get("action")?.as_str()?,
        category: obj.get("category")?.as_str()?,
        title: obj.get("title")?.as_str()?,
        body: obj.get("body")?.as_str()?,
        reason: obj.get("reason")?.as_str()?,
        from: obj.get("from")?.as_str()?,
        quote: obj.get("quote")?.as_str()?,
    })
}

fn collapse_whitespace(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut pending_space = false;
    for ch in text.chars() {
        if ch.is_whitespace() {
            if !out.is_empty() {
                pending_space = true;
            }
        } else {
            if pending_space {
                out.push(' ');
                pending_space = false;
            }
            out.push(ch);
        }
    }
    out
}

fn contains_ascii_word_phrase(haystack: &str, phrase: &str) -> bool {
    let is_word = |c: char| c.is_ascii_alphanumeric() || c == '_';
    let mut from: usize = 0;
    while let Some(tail) = haystack.get(from..) {
        let Some(rel) = tail.find(phrase) else {
            return false;
        };
        let (start, end) = (from + rel, from + rel + phrase.len());
        let left_ok = haystack
            .get(..start)
            .and_then(|s| s.chars().next_back())
            .is_none_or(|c| !is_word(c));
        let right_ok = haystack
            .get(end..)
            .and_then(|s| s.chars().next())
            .is_none_or(|c| !is_word(c));
        if left_ok && right_ok {
            return true;
        }
        let step = tail
            .get(rel..)
            .and_then(|s| s.chars().next())
            .map_or(1, char::len_utf8);
        from = start + step;
    }
    false
}

#[cfg(test)]
mod tests {
    use siltbed_core::ids::{EventId, MemoryId, VersionId};
    use siltbed_core::model::{
        Category, MAX_BODY_BYTES, MAX_QUOTE_BYTES, MAX_REASON_CHARS, MAX_TITLE_CHARS,
    };

    use super::*;

    fn mk_turn(short_id: &str, user_text: &str, is_new: bool) -> ReflectTurn {
        ReflectTurn {
            short_id: short_id.into(),
            event_id: EventId::from_raw(format!("ev-{short_id}")),
            occurred_at: 10_000,
            is_new,
            user_text: user_text.into(),
            assistant_preview: None,
        }
    }

    fn sample_turns_and_mems() -> (Vec<ReflectTurn>, Vec<ReflectExistingMemory>) {
        let turns = vec![
            mk_turn("U0", "以后一律用英文回复（旧背景）。", false),
            mk_turn(
                "U1",
                "以后一律用中文回复，提交前必须跑   cargo test。",
                true,
            ),
            mk_turn("U2", "顺便一提，生产环境端口是 8443。", true),
            mk_turn("U3", "记住，生产环境端口是 8443，别弄错了。", true),
            mk_turn(
                "U4",
                "Please note   that SQLite must be >= 3.51.3 here.",
                true,
            ),
        ];
        let mems = vec![
            ReflectExistingMemory {
                short_id: "M1".into(),
                memory_id: MemoryId::from_raw("mem-1"),
                effective_version_id: VersionId::from_raw("ver-1"),
                can_supersede: true,
                category: Category::Preference,
                title: "旧回复语言".into(),
                body_preview: "用英文回复".into(),
            },
            ReflectExistingMemory {
                short_id: "M2".into(),
                memory_id: MemoryId::from_raw("mem-2"),
                effective_version_id: VersionId::from_raw("ver-2"),
                can_supersede: false,
                category: Category::Preference,
                title: "不可取代".into(),
                body_preview: "未经人确认".into(),
            },
        ];
        (turns, mems)
    }

    #[test]
    fn explicit_remember_request_matches_zh_and_word_bounded_en_phrases() {
        for ok in [
            "请记住这个端口",
            "帮我记一下这个流程",
            "把这个记下来",
            "别忘了先备份",
            "Please REMEMBER this setting.",
            "Note   that\nwe use SQLite 3.51.3.",
            "记\u{200B}住这个坑",
        ] {
            assert!(
                has_explicit_remember_request(ok),
                "expected match for: {ok:?}"
            );
        }

        for no in [
            "生产环境端口是 8443",
            "I dismember the module",
            "See the footnote that explains it",
            "Do not denote that as fixed",
            "We unremembered nothing",
        ] {
            assert!(
                !has_explicit_remember_request(no),
                "expected NO match for: {no:?}"
            );
        }
    }

    #[test]
    fn parses_valid_new_and_supersede_proposals_with_whitespace_tolerant_quotes() {
        let (turns, mems) = sample_turns_and_mems();
        let raw = r#"{
            "items": [
                {
                    "action": "M1",
                    "category": "preference",
                    "title": "使用中文回复",
                    "body": "用户要求后续一律使用中文回复。",
                    "reason": "每次对话回复语言偏好。",
                    "from": "U1",
                    "quote": "以后一律用中文回复"
                },
                {
                    "action": "new",
                    "category": "workflow",
                    "title": "提交前跑测试",
                    "body": "提交前必须运行 cargo test。",
                    "reason": "提交代码时遵循。",
                    "from": "U1",
                    "quote": "提交前必须跑\ncargo   test"
                },
                {
                    "action": "new",
                    "category": "fact",
                    "title": "生产端口 8443",
                    "body": "生产环境端口固定为 8443。",
                    "reason": "排查部署时用。",
                    "from": "U3",
                    "quote": "生产环境端口是 8443"
                },
                {
                    "action": "new",
                    "category": "lesson",
                    "title": "SQLite 版本下限",
                    "body": "必须使用 SQLite >= 3.51.3。",
                    "reason": "升级或排障时参考。",
                    "from": "U4",
                    "quote": "SQLite must be >= 3.51.3"
                }
            ]
        }"#;

        let out = parse_and_verify(raw, &turns, &mems).unwrap();
        assert_eq!(out.dropped.total(), 0);
        assert_eq!(out.proposals.len(), 4);
        assert_eq!(
            out.proposals[0].supersedes_memory_id,
            Some(MemoryId::from_raw("mem-1"))
        );
        assert_eq!(
            out.proposals[0].expected_target_effective_version,
            Some(VersionId::from_raw("ver-1"))
        );
        assert_eq!(out.proposals[0].event_id, EventId::from_raw("ev-U1"));
        assert_eq!(out.proposals[0].category, Category::Preference);
        assert_eq!(out.proposals[1].supersedes_memory_id, None);
        assert_eq!(out.proposals[1].category, Category::Workflow);
        assert_eq!(out.proposals[2].category, Category::Fact);
        assert_eq!(out.proposals[3].category, Category::Lesson);
    }

    #[test]
    fn drops_and_counts_every_invalid_reason_accurately() {
        let (turns, mems) = sample_turns_and_mems();

        let raw_implicit = r#"{
            "items": [
                {"action":"new","category":"fact","title":"端口","body":"8443","reason":"r","from":"U2","quote":"生产环境端口是 8443"},
                {"action":"new","category":"lesson","title":"坑","body":"8443","reason":"r","from":"U2","quote":"生产环境端口是 8443"}
            ]
        }"#;
        let out = parse_and_verify(raw_implicit, &turns, &mems).unwrap();
        assert_eq!(out.proposals, Vec::new());
        assert_eq!(out.dropped.implicit_fact_or_lesson, 2);

        // Referencing a background (`is_new == false`) turn or non-supersedeable memory is dropped.
        let raw_bg_and_nosup = r#"{
            "items": [
                {"action":"new","category":"preference","title":"t","body":"b","reason":"r","from":"U0","quote":"以后一律用英文回复"},
                {"action":"M2","category":"preference","title":"t","body":"b","reason":"r","from":"U1","quote":"中文"}
            ]
        }"#;
        let out = parse_and_verify(raw_bg_and_nosup, &turns, &mems).unwrap();
        assert_eq!(out.proposals, Vec::new());
        assert_eq!(out.dropped.unknown_turn, 1);
        assert_eq!(out.dropped.invalid_action, 1);

        let raw_mixed = r#"{
            "items": [
                {"action":"new","category":"rumor","title":"t","body":"b","reason":"r","from":"U1","quote":"中文"},
                {"action":"new","category":"decision","title":"t","body":"b","reason":"r","from":"U99","quote":"中文"},
                {"action":"M99","category":"decision","title":"t","body":"b","reason":"r","from":"U1","quote":"中文"},
                {"action":"new","category":"decision","title":"t","body":"b","reason":"r","from":"U1","quote":"用户没说过的话"},
                {"action":"new","category":"decision","title":123,"body":"b","reason":"r","from":"U1","quote":"中文"}
            ]
        }"#;
        let out = parse_and_verify(raw_mixed, &turns, &mems).unwrap();
        assert_eq!(out.proposals, Vec::new());
        assert_eq!(out.dropped.invalid_category, 1);
        assert_eq!(out.dropped.unknown_turn, 1);
        assert_eq!(out.dropped.invalid_action, 1);
        assert_eq!(out.dropped.quote_mismatch, 1);
        assert_eq!(out.dropped.invalid_format, 1);

        let item = r#"{"action":"new","category":"preference","title":"t","body":"b","reason":"r","from":"U1","quote":"中文"}"#;
        let seven = format!(r#"{{"items":[{item},{item},{item},{item},{item},{item},{item}]}}"#);
        let out = parse_and_verify(&seven, &turns, &mems).unwrap();
        assert_eq!(out.proposals.len(), 5);
        assert_eq!(out.dropped.over_limit, 2);
    }

    #[test]
    fn enforces_siltbed_core_field_length_and_control_char_limits() {
        let long_quote = "a".repeat(MAX_QUOTE_BYTES + 1);
        let turns = vec![mk_turn("U1", &format!("ok quote {long_quote}"), true)];

        let cases = [
            serde_json::json!({"items":[{"action":"new","category":"decision","title":"x".repeat(MAX_TITLE_CHARS + 1),"body":"b","reason":"r","from":"U1","quote":"ok quote"}]}),
            serde_json::json!({"items":[{"action":"new","category":"decision","title":"bad\ntitle","body":"b","reason":"r","from":"U1","quote":"ok quote"}]}),
            serde_json::json!({"items":[{"action":"new","category":"decision","title":"t","body":"x".repeat(MAX_BODY_BYTES + 1),"reason":"r","from":"U1","quote":"ok quote"}]}),
            serde_json::json!({"items":[{"action":"new","category":"decision","title":"t","body":"b","reason":"x".repeat(MAX_REASON_CHARS + 1),"from":"U1","quote":"ok quote"}]}),
            serde_json::json!({"items":[{"action":"new","category":"decision","title":"t","body":"b","reason":"r","from":"U1","quote":long_quote}]}),
        ];

        for case in cases {
            let out = parse_and_verify(&case.to_string(), &turns, &[]).unwrap();
            assert_eq!(out.proposals, Vec::new());
            assert_eq!(out.dropped.invalid_fields, 1);
        }
    }

    #[test]
    fn rejects_non_json_or_missing_items_without_repairing() {
        let (turns, mems) = sample_turns_and_mems();
        for bad in [
            "```json\n{\"items\":[]}\n```",
            "not json at all",
            "{}",
            "{\"items\": \"nope\"}",
            "[]",
        ] {
            assert_eq!(
                parse_and_verify(bad, &turns, &mems),
                Err(ReflectError::BadOutput)
            );
        }
    }
}
