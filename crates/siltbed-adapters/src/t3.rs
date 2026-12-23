//! Tells who wrote a prompt that reached an agent through T3 Code (§3.12, `VENDOR_FORMATS` §4).
//!
//! The transcript of such a prompt does not say whether a person typed it, but T3 Code's own
//! record of it does. In doubt a prompt keeps its unknown author: taking the words of an agent for
//! those of the user is the one mistake that must not happen.

use std::collections::HashMap;

use serde_json::{Map, Value};
use siltbed_core::ingest::NormalizedEvent;
use siltbed_core::model::{AuthorKind, OriginKind, QuotedSpan, TranscriptRole, merge_quoted_spans};
use siltbed_core::t3::{T3Message, T3Session};

use crate::SessionMeta;
use crate::reader::Author;

/// The most that the two records of a prompt may differ in time.
const MAX_TIME_DIFF_MS: i64 = 120_000;

/// Fill in the title and the parent session if the transcript named none.
pub fn enrich(meta: &mut SessionMeta, session: &T3Session) {
    let is_missing = |value: &Option<String>| value.as_deref().is_none_or(|v| v.trim().is_empty());
    if is_missing(&meta.title) && !is_missing(&session.title) {
        meta.title.clone_from(&session.title);
    }
    if is_missing(&meta.parent_native_session_id)
        && !is_missing(&session.parent_native_session_id)
        && session.parent_native_session_id.as_ref() != Some(&meta.native_session_id)
    {
        meta.parent_native_session_id
            .clone_from(&session.parent_native_session_id);
    }
}

/// Find the authors of the prompts in `events` that came through T3 Code.
///
/// `messages` are T3 Code's records of the session, each once. `claimed` says which event, by its
/// `dedupe_key`, each message was found to belong to earlier. A message belongs to one event only.
#[allow(clippy::implicit_hasher)]
pub fn attribute(
    events: &mut [NormalizedEvent],
    messages: &[T3Message],
    claimed: &HashMap<String, String>,
) {
    let mut prompts: Vec<Prompt> = events
        .iter_mut()
        .filter(|event| is_unattributed(event))
        .map(|event| Prompt {
            text: collapse_whitespace(&event.text),
            event,
        })
        .filter(|prompt| !prompt.text.is_empty())
        .collect();
    let mut records: Vec<Record> = messages
        .iter()
        .map(|message| Record {
            message,
            text: collapse_whitespace(&message.text),
            author: author_of(message),
        })
        .filter(|record| !record.text.is_empty())
        .collect();
    records.sort_by_key(|record| record.message.created_at);
    let mut claims = Claims {
        owners: claimed
            .iter()
            .map(|(message, event)| (message.as_str(), event.clone()))
            .collect(),
    };

    // The surest matches choose first, so that no weaker one takes a message away from them.
    let by_id: HashMap<&str, &Record> = records
        .iter()
        .map(|record| (record.message.message_id.as_str(), record))
        .collect();
    claims.assign(&mut prompts, |prompt, _| {
        let id = prompt.event.vendor_meta.get("client_id");
        let record = id.and_then(Value::as_str).and_then(|id| by_id.get(id));
        record
            .filter(|r| prompt.text.contains(&r.text) || r.text.contains(&prompt.text))
            .map_or_else(Vec::new, |record| vec![*record])
    });

    prompts.retain_mut(|prompt| {
        let is_ambiguous = has_several_authors(prompt.nearby(&records), &prompt.text);
        if is_ambiguous {
            prompt.event.author_basis = "t3_ambiguous".to_string();
        }
        !is_ambiguous
    });
    claims.assign(&mut prompts, |prompt, _| {
        let nearby = prompt.nearby(&records).iter();
        nearby.filter(|r| r.text == prompt.text).collect()
    });

    // T3 Code or the agent may have put something around the prompt.
    claims.assign(&mut prompts, |prompt, claims| {
        let nearby = prompt.nearby(&records);
        let mut inside = nearby
            .iter()
            .filter(|r| claims.is_open(r, prompt) && prompt.text.contains(&r.text));
        match (inside.next(), inside.next()) {
            (Some(only), None) if !has_several_authors(nearby, &only.text) => vec![only],
            _ => Vec::new(),
        }
    });
}

fn is_unattributed(event: &NormalizedEvent) -> bool {
    event.role == TranscriptRole::User
        && event.author_kind == AuthorKind::Unknown
        && matches!(
            event.author_basis.as_str(),
            "sdk_unattributed" | "t3_unattributed"
        )
}

fn author_of(message: &T3Message) -> Author {
    let (kind, origin, basis) = match (
        message.created_by.as_str(),
        message.creation_source.as_str(),
    ) {
        ("user", "web" | "mobile") => (AuthorKind::Human, OriginKind::Direct, "t3_user_web"),
        // Imported from a transcript, which again does not say who wrote it.
        ("user", "server") => (AuthorKind::Unknown, OriginKind::Unknown, "t3_import"),
        ("agent", _) if message.is_notification => {
            (AuthorKind::Harness, OriginKind::Unknown, "t3_notification")
        }
        ("agent", _) => (AuthorKind::Agent, OriginKind::Delegated, "t3_agent"),
        _ => (AuthorKind::Unknown, OriginKind::Unknown, "t3_unrecognized"),
    };
    Author::new(kind, origin, basis)
}

/// A prompt in the transcript whose author is still to be found.
struct Prompt<'e> {
    event: &'e mut NormalizedEvent,
    text: String,
}

/// T3 Code's record of a prompt.
struct Record<'m> {
    message: &'m T3Message,
    text: String,
    author: Author,
}

impl Prompt<'_> {
    /// The records from around the time of this prompt. `records` are sorted by time.
    fn nearby<'r, 'm>(&self, records: &'r [Record<'m>]) -> &'r [Record<'m>] {
        let Some(at) = self.event.occurred_at else {
            return &[];
        };
        let earliest = at.saturating_sub(MAX_TIME_DIFF_MS);
        let latest = at.saturating_add(MAX_TIME_DIFF_MS);
        let from = records.partition_point(|r| r.message.created_at < earliest);
        let to = records.partition_point(|r| r.message.created_at <= latest);
        &records[from..to]
    }

    fn take_author(&mut self, record: &Record) {
        let event = &mut *self.event;
        event.author_kind = record.author.kind;
        event.origin_kind = record.author.origin;
        event.author_basis = record.author.basis.to_string();
        if !event.vendor_meta.is_object() {
            event.vendor_meta = Value::Object(Map::new());
        }
        event.vendor_meta["t3_message_id"] = record.message.message_id.clone().into();

        // Whatever surrounds the message is not by its author.
        if self.text != record.text
            && let Some(written) = find_collapsed(&event.text, &self.text, &record.text)
        {
            let end = event.text.chars().count();
            event.quoted_spans.extend([
                QuotedSpan::new(0, written.char_start),
                QuotedSpan::new(written.char_end, end),
            ]);
            event.quoted_spans = merge_quoted_spans(&event.quoted_spans);
        }
    }
}

fn has_several_authors(records: &[Record], text: &str) -> bool {
    let mut authors = records
        .iter()
        .filter(|record| record.text == text)
        .map(|record| record.author);
    let first = authors.next();
    authors.any(|author| Some(author) != first)
}

/// Which event each message belongs to.
struct Claims<'m> {
    owners: HashMap<&'m str, String>,
}

impl<'m> Claims<'m> {
    fn is_open(&self, record: &Record, prompt: &Prompt) -> bool {
        self.owners
            .get(record.message.message_id.as_str())
            .is_none_or(|owner| *owner == prompt.event.dedupe_key)
    }

    /// Give each prompt the closest record in time out of those `find` returns for it, and drop
    /// the prompts that got one.
    fn assign<'r>(
        &mut self,
        prompts: &mut Vec<Prompt>,
        find: impl Fn(&Prompt, &Self) -> Vec<&'r Record<'m>>,
    ) where
        'm: 'r,
    {
        let mut pairs = Vec::new();
        for (index, prompt) in prompts.iter().enumerate() {
            for record in find(prompt, self) {
                let distance = prompt
                    .event
                    .occurred_at
                    .map_or(u64::MAX, |at| at.abs_diff(record.message.created_at));
                pairs.push((distance, record, index));
            }
        }
        pairs.sort_by_key(|(distance, record, _)| (*distance, &record.message.message_id));

        let mut is_done = vec![false; prompts.len()];
        for (_, record, index) in pairs {
            let prompt = &mut prompts[index];
            if !is_done[index] && self.is_open(record, prompt) {
                prompt.take_author(record);
                let owner = prompt.event.dedupe_key.clone();
                self.owners.insert(&record.message.message_id, owner);
                is_done[index] = true;
            }
        }
        let mut is_done = is_done.into_iter();
        prompts.retain(|_| !is_done.next().unwrap_or(false));
    }
}

/// `text` with each run of whitespace as one space, and none at either end.
fn collapse_whitespace(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for word in text.split_whitespace() {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(word);
    }
    out
}

/// Where in `text` the first occurrence of `part` is, given `collapsed`, the text without its
/// extra whitespace. `part` has none either.
fn find_collapsed(text: &str, collapsed: &str, part: &str) -> Option<QuotedSpan> {
    // Collapsing leaves the other characters alone, so counting those leads to the same place.
    let count = |text: &str| text.chars().filter(|c| !c.is_whitespace()).count();
    let before = count(&collapsed[..collapsed.find(part)?]);
    let mut inside = text
        .chars()
        .enumerate()
        .filter(|(_, c)| !c.is_whitespace())
        .map(|(at, _)| at)
        .skip(before)
        .take(count(part));
    let first = inside.next()?;
    Some(QuotedSpan::new(first, inside.last().unwrap_or(first) + 1))
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use siltbed_core::quote::slice_by_char_span;

    use super::*;

    fn user_event(dedupe_key: &str, text: &str, occurred_at: Option<i64>) -> NormalizedEvent {
        NormalizedEvent {
            provider: "claude_code".into(),
            native_session_id: "sess-1".into(),
            dedupe_key: dedupe_key.into(),
            native_event_id: None,
            ordinal: 1,
            inherited: false,
            role: TranscriptRole::User,
            author_kind: AuthorKind::Unknown,
            author_basis: "sdk_unattributed".into(),
            author_rule_version: 1,
            origin_kind: OriginKind::Unknown,
            text: text.into(),
            quoted_spans: Vec::new(),
            actions: Vec::new(),
            vendor_meta: json!({}),
            parser_version: 1,
            occurred_at,
        }
    }

    fn t3_msg(
        id: &str,
        created_by: &str,
        creation_source: &str,
        is_notification: bool,
        text: &str,
        created_at: i64,
    ) -> T3Message {
        T3Message {
            message_id: id.into(),
            created_by: created_by.into(),
            creation_source: creation_source.into(),
            is_notification,
            text: text.into(),
            created_at,
        }
    }

    #[test]
    fn classification_table_covers_every_row() {
        let cases = [
            (
                "m1",
                "user",
                "web",
                false,
                AuthorKind::Human,
                OriginKind::Direct,
                "t3_user_web",
            ),
            (
                "m2",
                "user",
                "mobile",
                false,
                AuthorKind::Human,
                OriginKind::Direct,
                "t3_user_web",
            ),
            (
                "m3",
                "user",
                "server",
                false,
                AuthorKind::Unknown,
                OriginKind::Unknown,
                "t3_import",
            ),
            (
                "m4",
                "agent",
                "server",
                true,
                AuthorKind::Harness,
                OriginKind::Unknown,
                "t3_notification",
            ),
            (
                "m5",
                "agent",
                "web",
                false,
                AuthorKind::Agent,
                OriginKind::Delegated,
                "t3_agent",
            ),
            (
                "m6",
                "user",
                "cli",
                false,
                AuthorKind::Unknown,
                OriginKind::Unknown,
                "t3_unrecognized",
            ),
            (
                "m7",
                "",
                "",
                false,
                AuthorKind::Unknown,
                OriginKind::Unknown,
                "t3_unrecognized",
            ),
        ];

        for (idx, (id, by, src, notif, want_kind, want_origin, want_basis)) in
            cases.into_iter().enumerate()
        {
            let ts = 1_000_000 + i64::try_from(idx).unwrap() * 500_000;
            let text = format!("unique prompt {id}");
            let mut ev = user_event(&format!("k-{id}"), &text, Some(ts));
            ev.author_basis = if idx % 2 == 0 {
                "sdk_unattributed".into()
            } else {
                "t3_unattributed".into()
            };
            let msg = t3_msg(id, by, src, notif, &text, ts + 500);
            let mut events = [ev];
            attribute(&mut events, &[msg], &HashMap::new());
            assert_eq!(events[0].author_kind, want_kind, "{id}");
            assert_eq!(events[0].origin_kind, want_origin, "{id}");
            assert_eq!(events[0].author_basis, want_basis, "{id}");
            assert_eq!(events[0].vendor_meta["t3_message_id"], json!(id), "{id}");
        }
    }

    #[test]
    fn leaves_ineligible_events_untouched() {
        let mut assistant = user_event("k1", "same text", Some(10_000));
        assistant.role = TranscriptRole::Assistant;
        assistant.author_kind = AuthorKind::Agent;
        assistant.author_basis = "role_assistant".into();

        let mut already_human = user_event("k2", "same text", Some(10_000));
        already_human.author_kind = AuthorKind::Human;
        already_human.origin_kind = OriginKind::Direct;
        already_human.author_basis = "origin_human".into();

        let mut cli_unattributed = user_event("k3", "same text", Some(10_000));
        cli_unattributed.author_basis = "unattributed".into();

        let mut prev_ambiguous = user_event("k4", "same text", Some(10_000));
        prev_ambiguous.author_basis = "t3_ambiguous".into();

        // What counts is all of role, author and basis.
        let mut other_role = user_event("k5", "same text", Some(10_000));
        other_role.role = TranscriptRole::Assistant;
        let mut known = user_event("k6", "same text", Some(10_000));
        known.author_kind = AuthorKind::Harness;

        let before = vec![
            other_role,
            known,
            assistant.clone(),
            already_human.clone(),
            cli_unattributed.clone(),
            prev_ambiguous.clone(),
        ];
        let mut events = before.clone();
        let msgs = [t3_msg("m1", "user", "web", false, "same text", 10_000)];
        attribute(&mut events, &msgs, &HashMap::new());
        assert_eq!(events, before);
    }

    #[test]
    fn client_id_matches_directly_including_missing_timestamp_and_checks_text_relation() {
        // Missing occurred_at: client_id succeeds, text-only does not.
        let mut by_client = user_event("k1", "wrap:  run   tests  done", None);
        by_client.provider = "codex".into();
        by_client.author_basis = "t3_unattributed".into();
        by_client.vendor_meta = json!({"client_id": "m1"});

        let mut no_ts_no_client = user_event("k2", "run tests", None);
        no_ts_no_client.author_basis = "t3_unattributed".into();

        // Client_id matches a message whose text is shorter or longer (mutual containment).
        let mut truncated_ev = user_event("k3", "short prefix", None);
        truncated_ev.vendor_meta = json!({"client_id": "m2"});

        // Client_id points to unrelated text -> rejected.
        let mut unrelated_ev = user_event("k4", "completely unrelated", Some(10_000));
        unrelated_ev.vendor_meta = json!({"client_id": "m3"});

        let msgs = [
            t3_msg("m1", "user", "web", false, "run tests", 50_000),
            t3_msg(
                "m2",
                "user",
                "web",
                false,
                "short prefix with extra suffix",
                50_000,
            ),
            t3_msg("m3", "user", "web", false, "different body", 10_000),
        ];
        let mut events = [by_client, no_ts_no_client, truncated_ev, unrelated_ev];
        attribute(&mut events, &msgs, &HashMap::new());

        assert_eq!(events[0].author_kind, AuthorKind::Human);
        assert_eq!(events[0].vendor_meta["t3_message_id"], json!("m1"));
        assert_eq!(
            events[0].quoted_spans,
            vec![QuotedSpan::new(0, 7), QuotedSpan::new(18, 24)]
        );
        assert_eq!(
            slice_by_char_span(&events[0].text, QuotedSpan::new(7, 18)),
            Some("run   tests")
        );

        assert_eq!(events[1].author_kind, AuthorKind::Unknown);
        assert_eq!(events[1].author_basis, "t3_unattributed");
        assert!(events[1].vendor_meta.get("t3_message_id").is_none());

        assert_eq!(events[2].author_kind, AuthorKind::Human);
        assert_eq!(events[2].vendor_meta["t3_message_id"], json!("m2"));
        assert_eq!(events[2].quoted_spans, Vec::new());

        assert_eq!(events[3].author_kind, AuthorKind::Unknown);
        assert_eq!(events[3].author_basis, "sdk_unattributed");
        assert!(events[3].vendor_meta.get("t3_message_id").is_none());
    }

    #[test]
    fn exact_match_respects_120s_window_whitespace_normalization_and_nearest_tiebreak() {
        let mut ev_boundary_ok = user_event("k1", "  记住\n\t必须   写测试  ", Some(200_000));
        let mut ev_boundary_out = user_event("k2", "超出时间窗", Some(200_000));
        let mut ev_tie = user_event("k3", "平局测试", Some(500_000));
        ev_boundary_ok.author_basis = "sdk_unattributed".into();
        ev_boundary_out.author_basis = "sdk_unattributed".into();
        ev_tie.author_basis = "sdk_unattributed".into();

        let msgs = [
            t3_msg("m_ok", "user", "web", false, "记住 必须 写测试", 320_000),
            t3_msg("m_out", "user", "web", false, "超出时间窗", 320_001),
            t3_msg("m_early", "user", "web", false, "刚好在窗内", 80_000),
            t3_msg("m_too_early", "user", "web", false, "早了一点", 79_999),
            t3_msg("m_1_far", "user", "web", false, "近的优先", 210_000),
            t3_msg("m_2_near", "user", "web", false, "近的优先", 200_001),
            t3_msg("m_b", "user", "web", false, "平局测试", 505_000),
            t3_msg("m_a", "user", "web", false, "平局测试", 495_000),
        ];

        let mut events = [
            ev_boundary_ok,
            ev_boundary_out,
            ev_tie,
            user_event("k4", "刚好在窗内", Some(200_000)),
            user_event("k5", "早了一点", Some(200_000)),
            user_event("k6", "近的优先", Some(200_000)),
        ];
        attribute(&mut events, &msgs, &HashMap::new());

        assert_eq!(events[0].author_kind, AuthorKind::Human);
        assert_eq!(events[0].vendor_meta["t3_message_id"], json!("m_ok"));
        assert_eq!(events[0].quoted_spans, Vec::new());

        assert_eq!(events[1].author_kind, AuthorKind::Unknown);
        assert!(events[1].vendor_meta.get("t3_message_id").is_none());

        assert_eq!(events[2].author_kind, AuthorKind::Human);
        assert_eq!(events[2].vendor_meta["t3_message_id"], json!("m_a"));

        assert_eq!(events[3].vendor_meta["t3_message_id"], json!("m_early"));
        assert_eq!(events[4].author_kind, AuthorKind::Unknown);
        assert_eq!(events[5].vendor_meta["t3_message_id"], json!("m_2_near"));
    }

    #[test]
    fn exact_match_same_text_different_authors_stays_unknown_ambiguous() {
        // Security case 1: agent prompt has identical text to a human prompt within 120s.
        let mut events = [
            user_event("k1", "跑一下全量测试", Some(100_000)),
            user_event("k2", "跑一下全量测试", Some(105_000)),
        ];
        let msgs = [
            t3_msg("m_human", "user", "web", false, "跑一下全量测试", 100_001),
            t3_msg(
                "m_agent",
                "agent",
                "server",
                false,
                "跑一下全量测试",
                104_999,
            ),
        ];
        attribute(&mut events, &msgs, &HashMap::new());

        for ev in &events {
            assert_eq!(ev.author_kind, AuthorKind::Unknown);
            assert_eq!(ev.origin_kind, OriginKind::Unknown);
            assert_eq!(ev.author_basis, "t3_ambiguous");
            assert!(ev.vendor_meta.get("t3_message_id").is_none());
        }

        // Even if the agent message was already claimed in a prior batch, a new event in the same
        // window still sees both human & agent messages and refuses to become Human.
        let mut claimed = HashMap::new();
        claimed.insert("m_agent".to_string(), "k_prev".to_string());
        let mut second_batch = [user_event("k3", "跑一下全量测试", Some(100_002))];
        attribute(&mut second_batch, &msgs, &claimed);
        assert_eq!(second_batch[0].author_kind, AuthorKind::Unknown);
        assert_eq!(second_batch[0].author_basis, "t3_ambiguous");
    }

    #[test]
    fn human_continue_does_not_leak_into_concurrent_harness_wrapper_containing_continue() {
        // Security case 2: human says "继续" while a concurrent long injected message also
        // contains "继续". Exact match takes the message first so containment sees nothing.
        let mut events = [
            user_event(
                "k_harness",
                "<system>任务中断，请继续完成剩余检查并汇报结果</system>",
                Some(100_000),
            ),
            user_event("k_human", "继续", Some(100_500)),
        ];
        let msgs = [t3_msg("m_cont", "user", "web", false, "继续", 100_400)];
        attribute(&mut events, &msgs, &HashMap::new());

        assert_eq!(events[1].author_kind, AuthorKind::Human);
        assert_eq!(events[1].vendor_meta["t3_message_id"], json!("m_cont"));
        assert_eq!(events[0].author_kind, AuthorKind::Unknown);
        assert_eq!(events[0].author_basis, "sdk_unattributed");
        assert!(events[0].vendor_meta.get("t3_message_id").is_none());

        // Across separate batches: once k_human claimed m_cont, k_harness cannot reuse it.
        let mut claimed = HashMap::new();
        claimed.insert("m_cont".to_string(), "k_human".to_string());
        let mut late_harness = [user_event(
            "k_harness_2",
            "长文提示：请继续完成剩余任务",
            Some(100_450),
        )];
        attribute(&mut late_harness, &msgs, &claimed);
        assert_eq!(late_harness[0].author_kind, AuthorKind::Unknown);
        assert!(late_harness[0].vendor_meta.get("t3_message_id").is_none());
    }

    #[test]
    fn containment_maps_multibyte_offsets_merges_existing_spans_and_picks_first_occurrence() {
        // Existing quoted span overlaps the leading wrapper; T3 text appears twice -> pick first.
        let raw = "  <ctx>上下文</ctx>\n  记住，  必须\t先跑测试。\n重复：记住， 必须 先跑测试。  ";
        let mut ev = user_event("k1", raw, Some(50_000));
        ev.quoted_spans = vec![QuotedSpan::new(2, 16)];
        let msgs = [t3_msg(
            "m1",
            "user",
            "web",
            false,
            "记住， 必须 先跑测试。",
            50_100,
        )];

        let mut events = [ev];
        attribute(&mut events, &msgs, &HashMap::new());

        assert_eq!(events[0].author_kind, AuthorKind::Human);
        assert_eq!(events[0].vendor_meta["t3_message_id"], json!("m1"));

        let total = raw.chars().count();
        assert_eq!(events[0].quoted_spans.len(), 2);
        let first_span = events[0].quoted_spans[0];
        let second_span = events[0].quoted_spans[1];
        assert_eq!(first_span.char_start, 0);
        assert_eq!(second_span.char_end, total);
        let unquoted = QuotedSpan::new(first_span.char_end, second_span.char_start);
        assert_eq!(
            slice_by_char_span(raw, unquoted),
            Some("记住，  必须\t先跑测试。")
        );
        assert!(
            slice_by_char_span(raw, second_span)
                .unwrap()
                .contains("重复：记住， 必须 先跑测试。")
        );
    }

    #[test]
    fn what_the_message_itself_quotes_stays_quoted() {
        let text = "<ctx/>fix this: `rm -rf` please";
        let quoted = QuotedSpan::new(16, 24);
        assert_eq!(slice_by_char_span(text, quoted), Some("`rm -rf`"));
        let mut events = [user_event("k1", text, Some(10_000))];
        events[0].quoted_spans = vec![quoted];
        let written = "fix this: `rm -rf` please";
        let messages = [t3_msg("m1", "user", "web", false, written, 10_000)];
        attribute(&mut events, &messages, &HashMap::new());
        assert_eq!(events[0].author_kind, AuthorKind::Human);
        assert_eq!(events[0].quoted_spans, [QuotedSpan::new(0, 6), quoted]);
    }

    #[test]
    fn containment_requires_unique_candidate_and_ignores_blank_t3_messages() {
        let mut ev = user_event("k1", "prefix alpha and beta suffix", Some(10_000));
        ev.author_basis = "t3_unattributed".into();

        // Two containment candidates -> stays unknown.
        let msgs_ambiguous = [
            t3_msg("m1", "user", "web", false, "alpha", 10_000),
            t3_msg("m2", "user", "web", false, "beta", 10_000),
        ];
        let mut events = [ev.clone()];
        attribute(&mut events, &msgs_ambiguous, &HashMap::new());
        assert_eq!(events[0].author_kind, AuthorKind::Unknown);
        assert!(events[0].vendor_meta.get("t3_message_id").is_none());

        // One that belongs to another event does not count.
        let claimed = HashMap::from([("m1".to_string(), "k_other".to_string())]);
        attribute(&mut events, &msgs_ambiguous, &claimed);
        assert_eq!(events[0].vendor_meta["t3_message_id"], json!("m2"));

        // Whitespace-only T3 messages never participate.
        let msgs_with_blank = [
            t3_msg("m_blank", "user", "web", false, "   \n\t  ", 10_000),
            t3_msg("m1", "user", "web", false, "alpha", 10_000),
        ];
        let mut events2 = [ev];
        attribute(&mut events2, &msgs_with_blank, &HashMap::new());
        assert_eq!(events2[0].author_kind, AuthorKind::Human);
        assert_eq!(events2[0].vendor_meta["t3_message_id"], json!("m1"));
    }

    #[test]
    fn one_to_one_assignment_reparsing_idempotency_and_forked_sessions() {
        // Two identical human messages allocated by smallest |delta_t|.
        let msgs = [
            t3_msg("m1", "user", "web", false, "继续", 100_000),
            t3_msg("m2", "user", "web", false, "继续", 105_000),
        ];
        let mut batch1 = [
            user_event("k_late", "继续", Some(104_900)),
            user_event("k_early", "继续", Some(100_200)),
        ];
        attribute(&mut batch1, &msgs, &HashMap::new());
        assert_eq!(batch1[0].vendor_meta["t3_message_id"], json!("m2"));
        assert_eq!(batch1[1].vendor_meta["t3_message_id"], json!("m1"));

        // Re-parsing the same events with existing claims produces identical attribution.
        let mut claimed = HashMap::new();
        claimed.insert("m1".into(), "k_early".into());
        claimed.insert("m2".into(), "k_late".into());
        let mut reparse = [
            user_event("k_late", "继续", Some(104_900)),
            user_event("k_early", "继续", Some(100_200)),
        ];
        attribute(&mut reparse, &msgs, &claimed);
        assert_eq!(reparse, batch1);

        // A third distinct event in the same session cannot steal either claimed message.
        let mut extra = [user_event("k_third", "继续", Some(100_000))];
        attribute(&mut extra, &msgs, &claimed);
        assert_eq!(extra[0].author_kind, AuthorKind::Unknown);
        assert!(extra[0].vendor_meta.get("t3_message_id").is_none());

        // Forked session sharing the same dedupe_key (Claude fork) still re-matches its own claim.
        let mut fork_shared = [user_event("k_early", "继续", Some(100_200))];
        fork_shared[0].native_session_id = "sess-fork".into();
        attribute(&mut fork_shared, &msgs, &claimed);
        assert_eq!(fork_shared[0].author_kind, AuthorKind::Human);
        assert_eq!(fork_shared[0].vendor_meta["t3_message_id"], json!("m1"));

        // Forked session with its own session claims map (Codex fork with distinct dedupe_key).
        let mut fork_codex = [user_event("sess-fork:item-1", "继续", Some(100_200))];
        fork_codex[0].native_session_id = "sess-fork".into();
        attribute(&mut fork_codex, &msgs, &HashMap::new());
        assert_eq!(fork_codex[0].author_kind, AuthorKind::Human);
        assert_eq!(fork_codex[0].vendor_meta["t3_message_id"], json!("m1"));
    }

    #[test]
    fn containment_rejects_when_same_text_has_conflicting_author_in_window() {
        let msgs = [
            t3_msg("m_human", "user", "web", false, "run all checks", 100_000),
            t3_msg(
                "m_agent",
                "agent",
                "server",
                false,
                "run all checks",
                100_100,
            ),
        ];
        // Even if m_agent was already claimed by another event, containment must not promote a
        // wrapped prompt to Human when a conflicting-author message with the same text is in-window.
        let mut claimed = HashMap::new();
        claimed.insert("m_agent".into(), "k_prev".into());
        let mut events = [user_event(
            "k_wrap",
            "<wrap>run all checks</wrap>",
            Some(100_050),
        )];
        attribute(&mut events, &msgs, &claimed);
        assert_eq!(events[0].author_kind, AuthorKind::Unknown);
        assert!(events[0].vendor_meta.get("t3_message_id").is_none());
    }

    #[test]
    fn client_id_beats_exact_match_handles_blank_t3_and_orders_by_delta_t() {
        let msgs = [
            t3_msg("m1", "user", "web", false, "deploy now", 100_000),
            t3_msg("m_blank", "user", "web", false, " \t\n ", 100_000),
        ];
        // Event 0 has no client_id and is closer in time (delta_t = 0), while Event 1 has
        // client_id = "m1" (delta_t = 50_000): stage 1 (client_id) MUST win over stage 2 (exact).
        let mut exact_ev = user_event("k_exact", "deploy now", Some(100_000));
        let mut cid_ev = user_event("k_cid", "deploy now", Some(150_000));
        cid_ev.vendor_meta = json!({"client_id": "m1"});
        let mut blank_cid = user_event("k_blank", "anything", Some(100_000));
        blank_cid.vendor_meta = json!({"client_id": "m_blank"});

        let mut events = [exact_ev.clone(), cid_ev, blank_cid];
        attribute(&mut events, &msgs, &HashMap::new());
        assert_eq!(events[1].author_kind, AuthorKind::Human);
        assert_eq!(events[1].vendor_meta["t3_message_id"], json!("m1"));
        assert_eq!(events[0].author_kind, AuthorKind::Unknown);
        assert_eq!(events[2].author_kind, AuthorKind::Unknown);

        // Two distinct events carrying the same client_id: timed event beats missing-timestamp one.
        let mut cid_no_ts = user_event("k_cid_none", "deploy now", None);
        cid_no_ts.vendor_meta = json!({"client_id": "m1"});
        exact_ev.vendor_meta = json!({"client_id": "m1"});
        let mut race = [cid_no_ts, exact_ev];
        attribute(&mut race, &msgs, &HashMap::new());
        assert_eq!(race[1].author_kind, AuthorKind::Human);
        assert_eq!(race[1].vendor_meta["t3_message_id"], json!("m1"));
        assert_eq!(race[0].author_kind, AuthorKind::Unknown);
    }

    #[test]
    fn enrich_fills_only_missing_title_and_parent_without_touching_cwd_or_self_ref() {
        let session = T3Session {
            provider: "claude_code".into(),
            native_session_id: "sess-child".into(),
            thread_ids: vec!["t1".into()],
            title: Some("T3 Title".into()),
            workspace_root: Some("/work/repo".into()),
            parent_native_session_id: Some("sess-parent".into()),
        };

        let mut empty = SessionMeta {
            native_session_id: "sess-child".into(),
            ..SessionMeta::default()
        };
        enrich(&mut empty, &session);
        assert_eq!(empty.title.as_deref(), Some("T3 Title"));
        assert_eq!(
            empty.parent_native_session_id.as_deref(),
            Some("sess-parent")
        );
        assert_eq!(empty.cwd, None);

        // Existing values are never overwritten.
        let mut preset = SessionMeta {
            native_session_id: "sess-child".into(),
            title: Some("Keep Title".into()),
            parent_native_session_id: Some("keep-parent".into()),
            ..SessionMeta::default()
        };
        enrich(&mut preset, &session);
        assert_eq!(preset.title.as_deref(), Some("Keep Title"));
        assert_eq!(
            preset.parent_native_session_id.as_deref(),
            Some("keep-parent")
        );

        // Blank title and self-referential parent are ignored.
        let bad_session = T3Session {
            title: Some("   ".into()),
            parent_native_session_id: Some("sess-child".into()),
            ..session
        };
        let mut target = SessionMeta {
            native_session_id: "sess-child".into(),
            ..SessionMeta::default()
        };
        enrich(&mut target, &bad_session);
        assert_eq!(target.title, None);
        assert_eq!(target.parent_native_session_id, None);
    }

    #[test]
    fn large_batch_containment_is_fast_via_time_window_and_length_pruning() {
        let mut msgs = Vec::with_capacity(4_000);
        for i in 0..4_000_i64 {
            msgs.push(t3_msg(
                &format!("m-{i}"),
                "user",
                "web",
                false,
                &format!("message body number {i} with distinct payload"),
                i * 10_000,
            ));
        }
        let mut events = Vec::with_capacity(400);
        for i in 0..400_i64 {
            let idx = i * 10;
            events.push(user_event(
                &format!("k-{i}"),
                &format!("[wrapper] message body number {idx} with distinct payload [/wrapper]"),
                Some(idx * 10_000 + 500),
            ));
        }

        let started = std::time::Instant::now();
        attribute(&mut events, &msgs, &HashMap::new());
        assert!(
            started.elapsed() < std::time::Duration::from_secs(10),
            "containment took {:?}",
            started.elapsed()
        );
        for (i, ev) in events.iter().enumerate() {
            assert_eq!(ev.author_kind, AuthorKind::Human, "event {i}");
            assert_eq!(
                ev.vendor_meta["t3_message_id"],
                json!(format!("m-{}", i * 10))
            );
        }
    }
}
