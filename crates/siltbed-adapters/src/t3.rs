//! Tells who wrote a prompt that reached an agent through T3 Code (§3.12, `VENDOR_FORMATS` §4).
//!
//! Attribution is a pure function of all user events of a native session (across its sources in
//! `locator` order) and all T3 records of the session and its fork ancestors.

use std::collections::HashMap;

use siltbed_core::claims;
use siltbed_core::ingest::{NormalizedEvent, is_author_pending};
use siltbed_core::model::{AuthorKind, OriginKind, QuotedSpan, TranscriptRole, merge_quoted_spans};
use siltbed_core::t3::{T3Message, T3Session};

use crate::SessionMeta;
use crate::reader::Author;
use crate::text::strip_memory_blocks;

const MAX_TIME_DIFF_MS: i64 = 120_000;
const MAX_WINDOW: usize = 200;
const AMBIGUOUS: Author = Author::new(AuthorKind::Unknown, OriginKind::Unknown, "t3_ambiguous");
/// The transcript names two T3 records for one message. No later look at T3 Code settles that.
pub(crate) const CLIENT_ID_CONFLICT: Author = Author::new(
    AuthorKind::Unknown,
    OriginKind::Unknown,
    "client_id_conflict",
);

/// Fill in the title and the parent session if the transcript named none.
pub fn enrich(meta: &mut SessionMeta, session: &T3Session) {
    let missing = |v: Option<&str>| v.is_none_or(|s| s.trim().is_empty());
    if missing(meta.title.as_deref())
        && let Some(title) = session.title.as_deref().filter(|s| !s.trim().is_empty())
    {
        meta.title = Some(title.to_owned());
    }
    if missing(meta.parent_native_session_id.as_deref())
        && !missing(session.parent_native_session_id.as_deref())
        && session.parent_native_session_id.as_ref() != Some(&meta.native_session_id)
    {
        meta.parent_native_session_id
            .clone_from(&session.parent_native_session_id);
    }
}

/// Attribute all eligible T3-managed user prompts in `events` from scratch (§3.12).
pub fn attribute(events: &mut [NormalizedEvent], messages: &[T3Message]) {
    let mut prompts = collect_prompts(events);
    if prompts.is_empty() {
        return;
    }
    let mut records: Vec<Record<'_>> = messages.iter().map(Record::new).collect();
    records.sort_by_key(|record| (record.message.created_at, &record.message.message_id));

    // Stage 1: direct `client_id` attribution, in `events` order, ignoring timestamps.
    // Duplicate IDs mark all matching records once on first mention so repeated mentions stay O(1).
    let mut by_id: HashMap<&str, IdSlot> = HashMap::with_capacity(records.len());
    for (ri, record) in records.iter().enumerate() {
        let id = record.message.message_id.as_str();
        if id.is_empty() {
            continue;
        }
        by_id
            .entry(id)
            .and_modify(|slot| match slot {
                IdSlot::Unique(first) => *slot = IdSlot::Duplicate(vec![*first, ri]),
                IdSlot::Duplicate(hits) => hits.push(ri),
                IdSlot::DuplicateMarked => {}
            })
            .or_insert(IdSlot::Unique(ri));
    }
    for p in &mut prompts {
        let cid = cid(&events[p.indices[0]]);
        let Some(slot) = (!cid.is_empty()).then(|| by_id.get_mut(cid)).flatten() else {
            continue;
        };
        match slot {
            IdSlot::Unique(ri) => {
                let ri = *ri;
                p.verdict = Some(if !records[ri].is_named && p.verdict.is_none() {
                    match_named(&p.text, &records[ri], ri)
                } else {
                    Verdict::Ambiguous
                });
                records[ri].is_named = true;
            }
            IdSlot::Duplicate(hits) => {
                p.verdict = Some(Verdict::Ambiguous);
                for ri in hits.drain(..) {
                    records[ri].is_named = true;
                }
                *slot = IdSlot::DuplicateMarked;
            }
            IdSlot::DuplicateMarked => {
                p.verdict = Some(Verdict::Ambiguous);
            }
        }
    }

    // Stage 2: text-based attribution. Prompts already matched by direct `client_id` own their
    // record, so they neither compete nor count toward the 200-prompt window cap (§3.12).
    let (mut timed, mut timeless) = (Vec::new(), Vec::new());
    for (i, p) in prompts.iter().enumerate() {
        if !matches!(p.verdict, Some(Verdict::Exact(_) | Verdict::Contained(..))) {
            if p.at.is_some() {
                timed.push(i);
            } else {
                timeless.push(i);
            }
        }
    }
    timed.sort_unstable_by_key(|&i| (prompts[i].at, prompts[i].indices[0]));

    let matcher = Matcher {
        prompts: &prompts,
        records: &records,
        timed: &timed,
        timeless: &timeless,
    };
    for (pi, p) in prompts.iter().enumerate() {
        let v = p.verdict.unwrap_or_else(|| matcher.decide(pi));
        apply_verdict(events, p, &records, v);
    }
}

enum IdSlot {
    Unique(usize),
    Duplicate(Vec<usize>),
    /// All duplicate records for this ID have already been marked `is_named = true`.
    DuplicateMarked,
}

/// One message of the transcript, in all the copies that say the same.
struct Prompt {
    indices: Vec<usize>,
    /// Without whitespace.
    text: String,
    at: Option<i64>,
    incomplete: bool,
    verdict: Option<Verdict>,
}

struct Record<'m> {
    message: &'m T3Message,
    /// Without whitespace. `None` if the record cannot be read.
    text: Option<String>,
    /// A prompt names it by its `client_id`.
    is_named: bool,
}

impl<'m> Record<'m> {
    fn new(message: &'m T3Message) -> Self {
        let text = message.text.as_deref();
        Self {
            message,
            text: text.map(|text| solid(&strip_memory_blocks(text))),
            is_named: false,
        }
    }

    /// Only for records in a time window; those without a time are in none.
    fn at(&self) -> i64 {
        self.message.created_at.unwrap_or(i64::MIN)
    }
}

#[derive(Clone, Copy)]
enum Verdict {
    Unmatched,
    Ambiguous,
    Exact(Author),
    Contained(Author, usize),
}

struct Matcher<'a, 'm> {
    prompts: &'a [Prompt],
    /// Sorted by time, those without one first.
    records: &'a [Record<'m>],
    /// Prompts not matched by direct `client_id`, sorted by time.
    timed: &'a [usize],
    /// Timeless prompts not matched by direct `client_id`.
    timeless: &'a [usize],
}

fn match_named(pt: &str, record: &Record<'_>, ri: usize) -> Verdict {
    let rt = record.text.as_deref().unwrap_or("");
    let a = author_of(record.message);
    if !rt.is_empty() && !pt.is_empty() && (pt == rt || rt.contains(pt)) {
        Verdict::Exact(a)
    } else if !rt.is_empty() && pt.contains(rt) && appears_once(pt, rt) {
        Verdict::Contained(a, ri)
    } else {
        Verdict::Ambiguous
    }
}

fn win_slice<T>(items: &[T], at: i64, ts: impl Fn(&T) -> i64) -> (usize, &[T]) {
    let lo = items.partition_point(|x| ts(x) < at.saturating_sub(MAX_TIME_DIFF_MS));
    let hi = items.partition_point(|x| ts(x) <= at.saturating_add(MAX_TIME_DIFF_MS));
    (lo, &items[lo..hi])
}

impl Matcher<'_, '_> {
    fn decide(&self, pi: usize) -> Verdict {
        let has_undated = self
            .records
            .first()
            .is_some_and(|record| record.message.created_at.is_none());
        if has_undated {
            return Verdict::Ambiguous;
        }
        let p = &self.prompts[pi];
        let Some(at) = p.at.filter(|_| !p.incomplete && !p.text.is_empty()) else {
            return Verdict::Unmatched;
        };
        let (lo, slice) = win_slice(self.records, at, Record::at);
        if slice.len() > MAX_WINDOW {
            return Verdict::Ambiguous;
        }
        let author = |i: usize| author_of(self.records[i].message);
        let key = |i: usize| {
            let record = &self.records[i];
            (
                at.abs_diff(record.at()),
                record.at(),
                &record.message.message_id,
            )
        };
        let (mut exact, mut hit) = (None, None);
        for (i, record) in (lo..).zip(slice) {
            let Some(rt) = record.text.as_deref() else {
                return Verdict::Ambiguous;
            };
            if rt == p.text {
                if exact.is_some_and(|best| author(best) != author(i)) {
                    return Verdict::Ambiguous;
                }
                if exact.is_none_or(|best| key(i) < key(best)) {
                    exact = Some(i);
                }
            } else if exact.is_none()
                && !rt.is_empty()
                && rt.len() < p.text.len()
                && p.text.contains(rt)
            {
                hit = Some(hit.is_none().then_some((i, rt)));
            }
        }
        if let Some(ri) = exact {
            let ok = self.recognizes(ri, &p.text, pi, true);
            return if ok {
                Verdict::Exact(author(ri))
            } else {
                Verdict::Ambiguous
            };
        }
        match hit {
            None => Verdict::Unmatched,
            Some(Some((ri, rt)))
                if appears_once(&p.text, rt) && self.recognizes(ri, rt, pi, false) =>
            {
                Verdict::Contained(author(ri), ri)
            }
            Some(_) => Verdict::Ambiguous,
        }
    }

    fn recognizes(&self, ri: usize, rt: &str, pi: usize, exact: bool) -> bool {
        let record = &self.records[ri];
        if record.is_named || self.timeless.len() > MAX_WINDOW {
            return false;
        }
        let prompts = self.prompts;
        let r_at = record.at();
        let (_, win) = win_slice(self.timed, r_at, |&q| prompts[q].at.unwrap_or(r_at));
        if win.len() > MAX_WINDOW + 1 || (win.len() == MAX_WINDOW + 1 && !win.contains(&pi)) {
            return false;
        }
        let p_key = (
            r_at.abs_diff(prompts[pi].at.unwrap_or(r_at)),
            prompts[pi].indices[0],
        );
        !self.timeless.iter().any(|&q| related(&prompts[q].text, rt))
            && !win.iter().any(|&qi| {
                let q = &prompts[qi];
                qi != pi
                    && !q.text.is_empty()
                    && if q.incomplete {
                        related(&q.text, rt)
                    } else if exact {
                        q.text == rt && (r_at.abs_diff(q.at.unwrap_or(r_at)), q.indices[0]) < p_key
                    } else {
                        q.text.len() >= rt.len() && q.text.contains(rt)
                    }
            })
    }
}

fn is_open(event: &NormalizedEvent) -> bool {
    event.author_kind == AuthorKind::Unknown && is_author_pending(&event.author_basis)
}

/// The messages whose author T3 Code may tell. If the copies of one disagree, or if one of them
/// needs no T3 Code to tell its author, there is no telling; but a record may still be theirs.
fn collect_prompts(events: &[NormalizedEvent]) -> Vec<Prompt> {
    let mut by_key: HashMap<&str, Vec<usize>> = HashMap::new();
    for (i, e) in events.iter().enumerate() {
        if e.role == TranscriptRole::User {
            let copies = by_key.entry(&e.dedupe_key).or_default();
            let version = copies.first().map(|&first| events[first].parser_version);
            if version.is_some_and(|version| version < e.parser_version) {
                copies.clear();
            }
            if version.is_none_or(|version| version <= e.parser_version) {
                copies.push(i);
            }
        }
    }
    let mut out = Vec::with_capacity(by_key.len());
    for copies in by_key.into_values() {
        let of_t3 =
            |&i: &usize| is_open(&events[i]) || events[i].author_basis == CLIENT_ID_CONFLICT.basis;
        if !copies.iter().any(of_t3) {
            continue;
        }
        let first = &events[copies[0]];
        let agree = copies.iter().all(|&i| {
            is_open(&events[i])
                && events[i].text == first.text
                && events[i].occurred_at == first.occurred_at
                && cid(&events[i]) == cid(first)
        });
        // Copies that say the same are complete if one of them is.
        let is_cut = copies.iter().all(|&i| {
            let meta = &events[i].vendor_meta;
            meta["truncated"] == true || meta["text_truncated"] == true
        });
        let mut push = |indices: Vec<usize>| {
            let e = &events[indices[0]];
            out.push(Prompt {
                indices,
                text: solid(&strip_memory_blocks(&e.text)),
                at: e.occurred_at,
                incomplete: !agree || is_cut,
                verdict: (!agree).then_some(Verdict::Ambiguous),
            });
        };
        if agree {
            push(copies);
        } else {
            for i in copies {
                push(vec![i]);
            }
        }
    }
    out.sort_unstable_by_key(|p| p.indices[0]);
    out
}

fn apply_verdict(events: &mut [NormalizedEvent], p: &Prompt, records: &[Record<'_>], v: Verdict) {
    if !is_open(&events[p.indices[0]]) {
        return;
    }
    let mut t3_spans = Vec::new();
    let (kind, origin, basis) = match v {
        Verdict::Unmatched => {
            let unmatched = claims::Author::t3_unmatched();
            (unmatched.kind, unmatched.origin, unmatched.basis)
        }
        Verdict::Exact(a) => (a.kind, a.origin, a.basis.into()),
        Verdict::Ambiguous => (AMBIGUOUS.kind, AMBIGUOUS.origin, AMBIGUOUS.basis.into()),
        Verdict::Contained(a, ri) => {
            let text = &events[p.indices[0]].text;
            if let Some(w) = find_solid(text, records[ri].text.as_deref().unwrap_or("")) {
                t3_spans.push(QuotedSpan::new(0, w.char_start));
                t3_spans.push(QuotedSpan::new(w.char_end, text.chars().count()));
                (a.kind, a.origin, a.basis.into())
            } else {
                (AMBIGUOUS.kind, AMBIGUOUS.origin, AMBIGUOUS.basis.into())
            }
        }
    };
    let t3_spans = merge_quoted_spans(&t3_spans);
    for &ei in &p.indices {
        let ev = &mut events[ei];
        (ev.author_kind, ev.origin_kind, ev.author_basis) = (kind, origin, basis.clone());
        ev.t3_quoted_spans.clone_from(&t3_spans);
    }
}

fn cid(e: &NormalizedEvent) -> &str {
    e.vendor_meta["client_id"].as_str().unwrap_or("")
}

fn author_of(m: &T3Message) -> Author {
    let (k, o, b) = match (m.created_by.as_str(), m.creation_source.as_str()) {
        ("user", "web" | "mobile") => (AuthorKind::Human, OriginKind::Direct, "t3_user_web"),
        ("user", "server") => (AuthorKind::Unknown, OriginKind::Unknown, "t3_import"),
        ("agent", _) if m.is_notification => {
            (AuthorKind::Harness, OriginKind::Unknown, "t3_notification")
        }
        ("agent", _) => (AuthorKind::Agent, OriginKind::Delegated, "t3_agent"),
        _ => (AuthorKind::Unknown, OriginKind::Unknown, "t3_unrecognized"),
    };
    Author::new(k, o, b)
}

/// `text` without its whitespace. Where a message is made of several blocks, nothing tells whether
/// there was any between them, so texts that differ in nothing else have to count as the same.
fn solid(text: &str) -> String {
    text.chars().filter(|c| !c.is_whitespace()).collect()
}

fn related(a: &str, b: &str) -> bool {
    !a.is_empty() && !b.is_empty() && (a.contains(b) || b.contains(a))
}

fn appears_once(hay: &str, needle: &str) -> bool {
    let Some(i) = (!needle.is_empty()).then(|| hay.find(needle)).flatten() else {
        return false;
    };
    !hay[i + hay[i..].chars().next().map_or(1, char::len_utf8)..].contains(needle)
}

/// Where `part`, which has no whitespace, first is in `text`, whatever whitespace is in between.
fn find_solid(text: &str, part: &str) -> Option<QuotedSpan> {
    let all = solid(text);
    let before = all[..all.find(part)?].chars().count();
    let mut inside = text
        .chars()
        .enumerate()
        .filter(|(_, c)| !c.is_whitespace())
        .skip(before)
        .take(part.chars().count());
    let first = inside.next()?.0;
    let last = inside.last().map_or(first, |(at, _)| at);
    Some(QuotedSpan::new(first, last + 1))
}

#[cfg(test)]
mod tests {
    use std::collections::btree_map::Entry;
    use std::collections::{BTreeMap, HashSet};
    use std::time::{Duration, Instant};

    use serde_json::{Value, json};
    use siltbed_core::claims::{Claim, Versions};
    use siltbed_core::ingest::{event_content_hash, is_t3_verdict};
    use siltbed_core::quote::slice_by_char_span;

    use super::*;
    use crate::testkit::{read_all, source_at};
    use crate::{AntigravityAdapter, ClaudeAdapter, TranscriptAdapter, VendorHomes};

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
            t3_quoted_spans: Vec::new(),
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
            text: Some(text.into()),
            created_at: Some(created_at),
        }
    }

    /// What the store makes of the messages of one session, by their keys.
    #[derive(Default, Debug, Clone, PartialEq, Eq)]
    struct SimStore(BTreeMap<String, Claim>);

    impl SimStore {
        /// Merge one batch of events into the simulated session store using the exact §3.8 rules
        /// and return `judged_keys` (keys carrying a T3 verdict in this batch that the store now
        /// adopts as its current author).
        fn merge_batch(&mut self, events: &[NormalizedEvent]) -> HashSet<String> {
            let mut incoming_t3: HashMap<String, Vec<claims::Author>> = HashMap::new();
            for ev in events {
                let claim = Claim {
                    content_hash: event_content_hash(ev.role, &ev.text, &ev.actions),
                    occurred_at: ev.occurred_at,
                    author: claims::Author {
                        kind: ev.author_kind,
                        origin: ev.origin_kind,
                        basis: ev.author_basis.clone(),
                    },
                    quoted_spans: merge_quoted_spans(&ev.quoted_spans),
                    t3_quoted_spans: if is_t3_verdict(&ev.author_basis) {
                        merge_quoted_spans(&ev.t3_quoted_spans)
                    } else {
                        Vec::new()
                    },
                    versions: Versions {
                        parser: ev.parser_version,
                        author_rule: ev.author_rule_version,
                        redactor: 1,
                    },
                };
                let incoming_author = is_t3_verdict(&ev.author_basis).then(|| claim.author.clone());
                match self.0.entry(ev.dedupe_key.clone()) {
                    Entry::Vacant(new) => {
                        new.insert(claim);
                        if let Some(author) = incoming_author {
                            incoming_t3
                                .entry(ev.dedupe_key.clone())
                                .or_default()
                                .push(author);
                        }
                    }
                    Entry::Occupied(mut old) => match old.get_mut().merge(claim) {
                        claims::Merged::Replaced | claims::Merged::Agreed => {
                            if let Some(author) = incoming_author {
                                incoming_t3
                                    .entry(ev.dedupe_key.clone())
                                    .or_default()
                                    .push(author);
                            }
                        }
                        claims::Merged::Outdated | claims::Merged::Contradicted => {}
                    },
                }
            }
            let mut judged = HashSet::new();
            for (key, authors) in incoming_t3 {
                if let Some(stored) = self.0.get(&key)
                    && authors.contains(&stored.author)
                {
                    judged.insert(key);
                }
            }
            judged
        }

        fn author(&self, key: &str) -> &claims::Author {
            &self.0[key].author
        }

        fn finish_attribution(&mut self, judged: &HashSet<String>) -> usize {
            let mut updated = 0usize;
            for (key, claim) in &mut self.0 {
                if !judged.contains(key) && claim.revoke_t3_verdict() {
                    updated += 1;
                }
            }
            updated
        }
    }

    fn bare(text: &str) -> String {
        strip_memory_blocks(text).split_whitespace().collect()
    }

    /// Literal translation of §3.12 without indexing or window-pointer optimizations.
    #[allow(clippy::too_many_lines)]
    fn reference_attribute(events: &mut [NormalizedEvent], messages: &[T3Message]) {
        const REF_UNMATCHED: Author =
            Author::new(AuthorKind::Unknown, OriginKind::Unknown, "t3_unmatched");
        #[derive(Clone, Copy)]
        enum RefVerdict {
            Unmatched,
            Ambiguous,
            Exact(Author),
            Contained(Author, usize),
        }
        fn ev_cid(e: &NormalizedEvent) -> Option<&str> {
            let s = cid(e);
            (!s.is_empty()).then_some(s)
        }
        struct RefPrompt {
            indices: Vec<usize>,
            text: String,
            at: Option<i64>,
            cid: Option<String>,
            incomplete: bool,
            conflict: bool,
        }
        let is_user = |e: &NormalizedEvent| e.role == TranscriptRole::User;
        let is_eligible = |e: &NormalizedEvent| {
            is_user(e)
                && e.author_kind == AuthorKind::Unknown
                && matches!(
                    e.author_basis.as_str(),
                    "sdk_unattributed" | "t3_unattributed"
                )
        };
        let ev_inc = |e: &NormalizedEvent| {
            e.vendor_meta.get("truncated") == Some(&Value::Bool(true))
                || e.vendor_meta.get("text_truncated") == Some(&Value::Bool(true))
        };

        // Step 0: group user events by dedupe_key, keeping only max parser_version.
        let mut keys: Vec<String> = Vec::new();
        for ev in events.iter().filter(|e| is_user(e)) {
            if !keys.contains(&ev.dedupe_key) {
                keys.push(ev.dedupe_key.clone());
            }
        }
        let mut prompts: Vec<RefPrompt> = Vec::new();
        for key in &keys {
            let max_v = events
                .iter()
                .filter(|e| is_user(e) && &e.dedupe_key == key)
                .map(|e| e.parser_version)
                .max()
                .unwrap();
            let idxs: Vec<usize> = events
                .iter()
                .enumerate()
                .filter(|(_, e)| is_user(e) && &e.dedupe_key == key && e.parser_version == max_v)
                .map(|(i, _)| i)
                .collect();
            if !idxs
                .iter()
                .any(|&i| is_eligible(&events[i]) || events[i].author_basis == "client_id_conflict")
            {
                continue;
            }
            let f = &events[idxs[0]];
            let same = idxs.iter().all(|&i| {
                is_eligible(&events[i])
                    && events[i].text == f.text
                    && events[i].occurred_at == f.occurred_at
                    && ev_cid(&events[i]) == ev_cid(f)
            });
            if same {
                prompts.push(RefPrompt {
                    incomplete: idxs.iter().all(|&i| ev_inc(&events[i])),
                    indices: idxs,
                    text: bare(&f.text),
                    at: f.occurred_at,
                    cid: ev_cid(f).map(str::to_owned),
                    conflict: false,
                });
            } else {
                for i in idxs {
                    prompts.push(RefPrompt {
                        indices: vec![i],
                        text: bare(&events[i].text),
                        at: events[i].occurred_at,
                        cid: ev_cid(&events[i]).map(str::to_owned),
                        incomplete: true,
                        conflict: true,
                    });
                }
            }
        }
        prompts.sort_by_key(|p| p.indices[0]);

        let mut recs: Vec<&T3Message> = messages.iter().collect();
        recs.sort_by(|a, b| (a.created_at, &a.message_id).cmp(&(b.created_at, &b.message_id)));
        let rec_norm: Vec<Option<String>> =
            recs.iter().map(|m| m.text.as_deref().map(bare)).collect();

        // Stage 1: direct client_id.
        let mut rec_named = vec![false; recs.len()];
        let mut direct_done = vec![false; prompts.len()];
        let mut matched_by_name = vec![false; prompts.len()];
        let mut results: Vec<RefVerdict> = vec![RefVerdict::Unmatched; prompts.len()];
        for (pi, p) in prompts.iter().enumerate() {
            if p.conflict {
                results[pi] = RefVerdict::Ambiguous;
            }
            let Some(cid) = p.cid.as_deref() else {
                continue;
            };
            let hits: Vec<usize> = recs
                .iter()
                .enumerate()
                .filter(|(_, m)| m.message_id == cid)
                .map(|(ri, _)| ri)
                .collect();
            if hits.is_empty() {
                continue;
            }
            direct_done[pi] = true;
            if hits.len() > 1 {
                for ri in hits {
                    rec_named[ri] = true;
                }
                results[pi] = RefVerdict::Ambiguous;
                continue;
            }
            let ri = hits[0];
            if rec_named[ri] {
                results[pi] = RefVerdict::Ambiguous;
                continue;
            }
            rec_named[ri] = true;
            if p.conflict {
                continue;
            }
            let Some(rt) = rec_norm[ri].as_deref().filter(|s| !s.is_empty()) else {
                results[pi] = RefVerdict::Ambiguous;
                continue;
            };
            let pt = p.text.as_str();
            if pt.is_empty() {
                results[pi] = RefVerdict::Ambiguous;
            } else if pt == rt || rt.contains(pt) {
                matched_by_name[pi] = true;
                results[pi] = RefVerdict::Exact(author_of(recs[ri]));
            } else if pt.contains(rt) && appears_once(pt, rt) {
                matched_by_name[pi] = true;
                results[pi] = RefVerdict::Contained(author_of(recs[ri]), ri);
            } else {
                results[pi] = RefVerdict::Ambiguous;
            }
        }

        let in_win = |a: i64, b: i64| a.abs_diff(b) <= MAX_TIME_DIFF_MS as u64;
        let rec_recognizes = |ri: usize, pi: usize, exact: bool| -> bool {
            if rec_named[ri] {
                return false;
            }
            let Some(rt) = rec_norm[ri].as_deref().filter(|s| !s.is_empty()) else {
                return false;
            };
            let timeless_others: Vec<usize> = (0..prompts.len())
                .filter(|&qi| !matched_by_name[qi] && prompts[qi].at.is_none())
                .collect();
            if timeless_others.len() > MAX_WINDOW {
                return false;
            }
            if timeless_others
                .iter()
                .any(|&qi| related(&prompts[qi].text, rt))
            {
                return false;
            }
            let r_at = recs[ri].created_at.unwrap();
            let timed_others: Vec<usize> = (0..prompts.len())
                .filter(|&qi| {
                    qi != pi
                        && !matched_by_name[qi]
                        && prompts[qi].at.is_some_and(|t| in_win(t, r_at))
                })
                .collect();
            if timed_others.len() > MAX_WINDOW {
                return false;
            }
            let p_key = (
                r_at.abs_diff(prompts[pi].at.unwrap()),
                prompts[pi].indices[0],
            );
            for qi in timed_others {
                let q = &prompts[qi];
                if q.text.is_empty() {
                    continue;
                }
                if q.incomplete {
                    if related(&q.text, rt) {
                        return false;
                    }
                } else if exact {
                    if q.text == rt && (r_at.abs_diff(q.at.unwrap()), q.indices[0]) < p_key {
                        return false;
                    }
                } else if q.text.contains(rt) {
                    return false;
                }
            }
            true
        };

        // Stage 2: text-based.
        let has_undated = recs.iter().any(|m| m.created_at.is_none());
        for (pi, p) in prompts.iter().enumerate() {
            if p.conflict || direct_done[pi] {
                continue;
            }
            if has_undated {
                results[pi] = RefVerdict::Ambiguous;
                continue;
            }
            if p.incomplete || p.text.is_empty() {
                results[pi] = RefVerdict::Unmatched;
                continue;
            }
            let Some(at) = p.at else {
                results[pi] = RefVerdict::Unmatched;
                continue;
            };
            let nearby: Vec<usize> = (0..recs.len())
                .filter(|&ri| in_win(recs[ri].created_at.unwrap(), at))
                .collect();
            if nearby.len() > MAX_WINDOW || nearby.iter().any(|&ri| rec_norm[ri].is_none()) {
                results[pi] = RefVerdict::Ambiguous;
                continue;
            }
            let exact: Vec<usize> = nearby
                .iter()
                .copied()
                .filter(|&ri| rec_norm[ri].as_deref() == Some(p.text.as_str()))
                .collect();
            if !exact.is_empty() {
                let first_a = author_of(recs[exact[0]]);
                if !exact.iter().all(|&ri| author_of(recs[ri]) == first_a) {
                    results[pi] = RefVerdict::Ambiguous;
                    continue;
                }
                let best = *exact
                    .iter()
                    .min_by_key(|&&ri| {
                        (
                            at.abs_diff(recs[ri].created_at.unwrap()),
                            recs[ri].created_at,
                            &recs[ri].message_id,
                        )
                    })
                    .unwrap();
                results[pi] = if rec_recognizes(best, pi, true) {
                    RefVerdict::Exact(first_a)
                } else {
                    RefVerdict::Ambiguous
                };
                continue;
            }
            let contained: Vec<usize> = nearby
                .iter()
                .copied()
                .filter(|&ri| {
                    rec_norm[ri]
                        .as_deref()
                        .is_some_and(|rt| !rt.is_empty() && p.text.contains(rt))
                })
                .collect();
            if contained.is_empty() {
                results[pi] = RefVerdict::Unmatched;
                continue;
            }
            if contained.len() > 1 {
                results[pi] = RefVerdict::Ambiguous;
                continue;
            }
            let ri = contained[0];
            let rt = rec_norm[ri].as_deref().unwrap();
            results[pi] = if appears_once(&p.text, rt) && rec_recognizes(ri, pi, false) {
                RefVerdict::Contained(author_of(recs[ri]), ri)
            } else {
                RefVerdict::Ambiguous
            };
        }

        for (p, v) in prompts.iter().zip(results) {
            let mut t3_spans = Vec::new();
            let author = match v {
                RefVerdict::Unmatched => REF_UNMATCHED,
                RefVerdict::Exact(a) => a,
                RefVerdict::Ambiguous => AMBIGUOUS,
                RefVerdict::Contained(a, ri) => {
                    let ev = &events[p.indices[0]];
                    let rt = rec_norm[ri].as_deref().unwrap();
                    if let Some(w) = find_solid(&ev.text, rt) {
                        t3_spans.push(QuotedSpan::new(0, w.char_start));
                        t3_spans.push(QuotedSpan::new(w.char_end, ev.text.chars().count()));
                        a
                    } else {
                        AMBIGUOUS
                    }
                }
            };
            let t3_spans = merge_quoted_spans(&t3_spans);
            for &ei in &p.indices {
                if !is_eligible(&events[ei]) {
                    continue;
                }
                events[ei].author_kind = author.kind;
                events[ei].origin_kind = author.origin;
                events[ei].author_basis = author.basis.into();
                events[ei].t3_quoted_spans.clone_from(&t3_spans);
            }
        }
    }

    fn attribute_and_verify_ref(events: &mut [NormalizedEvent], messages: &[T3Message]) {
        let before = events.to_vec();
        let mut expected = events.to_vec();
        reference_attribute(&mut expected, messages);
        attribute(events, messages);
        assert_eq!(events, expected.as_slice(), "diverged from reference spec");

        let mut max_ver: HashMap<&str, i64> = HashMap::new();
        for ev in events.iter().filter(|e| e.role == TranscriptRole::User) {
            max_ver
                .entry(ev.dedupe_key.as_str())
                .and_modify(|v| *v = (*v).max(ev.parser_version))
                .or_insert(ev.parser_version);
        }
        for (orig, ev) in before.iter().zip(events.iter()) {
            assert!(
                ev.vendor_meta.get("t3_message_id").is_none(),
                "unexpected t3_message_id in vendor_meta for {}",
                ev.dedupe_key
            );
            if ev.role == TranscriptRole::User {
                let top = max_ver[ev.dedupe_key.as_str()];
                if ev.parser_version < top {
                    assert_eq!(
                        ev, orig,
                        "lower parser_version copy must remain untouched for {}",
                        ev.dedupe_key
                    );
                } else {
                    assert!(
                        !is_open(ev),
                        "highest parser_version user event remained pending for {}",
                        ev.dedupe_key
                    );
                }
            }
        }
    }

    fn bipartite_dfs(
        u: usize,
        adj: &[Vec<usize>],
        visited: &mut [bool],
        matched_msg: &mut [Option<usize>],
    ) -> bool {
        for &v in &adj[u] {
            if visited[v] {
                continue;
            }
            visited[v] = true;
            if matched_msg[v].is_none()
                || bipartite_dfs(matched_msg[v].unwrap(), adj, visited, matched_msg)
            {
                matched_msg[v] = Some(u);
                return true;
            }
        }
        false
    }

    /// Independent brute-force check: every `human` key currently in `store` (attributed by T3)
    /// can be matched 1-to-1 to a distinct qualifying human T3 record in `messages`.
    fn assert_store_one_to_one_human(
        store: &SimStore,
        arrived_events: &[NormalizedEvent],
        messages: &[T3Message],
    ) {
        let human_keys: Vec<(&str, &claims::Author)> = store
            .0
            .iter()
            .map(|(k, claim)| (k.as_str(), &claim.author))
            .filter(|(_, st)| st.kind == AuthorKind::Human && is_t3_verdict(&st.basis))
            .collect();
        if human_keys.is_empty() {
            return;
        }
        let mut adj: Vec<Vec<usize>> = Vec::with_capacity(human_keys.len());
        for &(key, st) in &human_keys {
            let max_v = arrived_events
                .iter()
                .filter(|e| e.dedupe_key == key)
                .map(|e| e.parser_version)
                .max()
                .expect("stored key must exist in arrived events");
            let mut cands = Vec::new();
            for ev in arrived_events
                .iter()
                .filter(|e| e.dedupe_key == key && e.parser_version == max_v)
            {
                let p_text = bare(&ev.text);
                let cid = ev.vendor_meta["client_id"]
                    .as_str()
                    .filter(|s| !s.is_empty());
                let incomplete =
                    ev.vendor_meta["truncated"] == true || ev.vendor_meta["text_truncated"] == true;
                for (mi, msg) in messages.iter().enumerate() {
                    let Some(raw) = msg.text.as_deref() else {
                        continue;
                    };
                    let r_text = bare(raw);
                    if r_text.is_empty() {
                        continue;
                    }
                    let author = author_of(msg);
                    if author.kind != AuthorKind::Human
                        || author.origin != st.origin
                        || author.basis != st.basis
                    {
                        continue;
                    }
                    let direct_ok =
                        cid == Some(msg.message_id.as_str()) && related(&p_text, &r_text);
                    let window_ok = !incomplete
                        && ev
                            .occurred_at
                            .zip(msg.created_at)
                            .is_some_and(|(event, record)| {
                                event.abs_diff(record) <= MAX_TIME_DIFF_MS as u64
                            })
                        && (p_text == r_text
                            || (p_text.contains(&r_text) && appears_once(&p_text, &r_text)));
                    if (direct_ok || window_ok) && !cands.contains(&mi) {
                        cands.push(mi);
                    }
                }
            }
            assert!(
                !cands.is_empty(),
                "human key {key} has no qualifying human T3 record"
            );
            adj.push(cands);
        }
        let mut matched_msg = vec![None; messages.len()];
        for (u, &(key, _)) in human_keys.iter().enumerate() {
            let mut visited = vec![false; messages.len()];
            assert!(
                bipartite_dfs(u, &adj, &mut visited, &mut matched_msg),
                "no 1-to-1 matching from stored human keys to T3 records (key={key})"
            );
        }
    }

    #[test]
    fn late_named_record_resolves_gradual_and_one_shot_identically() {
        let k1 = user_event("k1", "hello", Some(0));
        let mut k2 = user_event("k2", "hello", Some(120_000));
        k2.vendor_meta = json!({"client_id": "j"});
        let h = t3_msg("h", "user", "web", false, "hello", 120_000);
        let j = t3_msg("j", "user", "web", false, "hello", 241_000);

        let mut gradual = SimStore::default();
        let mut step1 = vec![k1.clone(), k2.clone()];
        attribute_and_verify_ref(&mut step1, std::slice::from_ref(&h));
        assert_eq!(step1[0].author_basis, "t3_ambiguous");
        assert_eq!(step1[1].author_kind, AuthorKind::Human);
        gradual.merge_batch(&step1);
        assert_store_one_to_one_human(&gradual, &step1, std::slice::from_ref(&h));

        let mut step2 = vec![k1.clone(), k2.clone()];
        attribute_and_verify_ref(&mut step2, &[h.clone(), j.clone()]);
        assert_eq!(step2[0].author_kind, AuthorKind::Human);
        assert_eq!(step2[1].author_kind, AuthorKind::Human);
        gradual.merge_batch(&step2);
        assert_store_one_to_one_human(&gradual, &step2, &[h.clone(), j.clone()]);

        let mut one_shot_ev = vec![k1, k2];
        attribute_and_verify_ref(&mut one_shot_ev, &[h, j]);
        let mut one_shot = SimStore::default();
        one_shot.merge_batch(&one_shot_ev);
        assert_eq!(gradual, one_shot);
        assert_eq!(gradual.author("k1").kind, AuthorKind::Human);
        assert_eq!(gradual.author("k2").kind, AuthorKind::Human);
    }

    #[test]
    fn explicit_client_id_immediately_revokes_prior_human_verdict() {
        let h = t3_msg("h", "user", "web", false, "hello", 1_000);
        let k1 = user_event("k1", "hello", Some(0));
        let mut k2 = user_event("k2", "hello", Some(1_000));
        k2.vendor_meta = json!({"client_id": "h"});

        let mut store = SimStore::default();
        let mut step1 = vec![k1.clone()];
        attribute_and_verify_ref(&mut step1, std::slice::from_ref(&h));
        assert_eq!(step1[0].author_kind, AuthorKind::Human);
        store.merge_batch(&step1);
        assert_store_one_to_one_human(&store, &step1, std::slice::from_ref(&h));

        let mut step2 = vec![k1, k2];
        attribute_and_verify_ref(&mut step2, std::slice::from_ref(&h));
        assert_eq!(step2[0].author_kind, AuthorKind::Unknown);
        assert_eq!(step2[0].author_basis, "t3_ambiguous");
        assert_eq!(step2[1].author_kind, AuthorKind::Human);
        store.merge_batch(&step2);
        assert_store_one_to_one_human(&store, &step2, std::slice::from_ref(&h));
        assert_eq!(store.author("k1").kind, AuthorKind::Unknown);
        assert_eq!(store.author("k1").basis, "t3_ambiguous");
        assert_eq!(store.author("k2").kind, AuthorKind::Human);
    }

    #[test]
    fn memory_blocks_in_t3_records_are_stripped_before_matching() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir
            .path()
            .join("00000000-0000-0000-0000-000000000001.jsonl");
        let body = "hello<siltbed_memory>prior</siltbed_memory>";
        let line = json!({
            "type": "user",
            "uuid": "u1",
            "timestamp": "1970-01-01T00:00:00.000Z",
            "promptSource": "sdk",
            "message": {"role": "user", "content": body}
        });
        std::fs::write(&path, format!("{line}\n")).unwrap();
        let tr = read_all(&ClaudeAdapter, &source_at("claude_code", &path));
        assert_eq!(tr.events.len(), 1);
        assert_eq!(tr.events[0].text, "hello");

        let human = t3_msg("h", "user", "web", false, "hello", 0);
        let agent = t3_msg("a", "agent", "server", false, body, 0);

        // Both records normalize to "hello" with conflicting authors -> ambiguous, never human.
        let mut both = tr.events.clone();
        attribute_and_verify_ref(&mut both, &[human, agent.clone()]);
        assert_eq!(both[0].author_kind, AuthorKind::Unknown);
        assert_eq!(both[0].author_basis, "t3_ambiguous");

        // Agent record alone matches the stripped transcript as agent.
        let mut agent_only = tr.events.clone();
        attribute_and_verify_ref(&mut agent_only, &[agent]);
        assert_eq!(agent_only[0].author_kind, AuthorKind::Agent);
        assert_eq!(agent_only[0].author_basis, "t3_agent");

        // Human record carrying an injected memory block also matches the stripped transcript.
        let human_with_mem = t3_msg("hm", "user", "web", false, body, 0);
        let mut human_only = tr.events;
        attribute_and_verify_ref(&mut human_only, &[human_with_mem]);
        assert_eq!(human_only[0].author_kind, AuthorKind::Human);
        assert_eq!(human_only[0].author_basis, "t3_user_web");
    }

    #[test]
    fn multi_source_same_session_grants_single_record_to_at_most_one_key() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("t3_root");
        for (instance, step) in [("inst-a", 1_i64), ("inst-b", 2_i64)] {
            let logs = root.join(format!(
                "userdata/providers/antigravity/{instance}/antigravity-acp/brain/shared-id/.system_generated/logs"
            ));
            std::fs::create_dir_all(&logs).unwrap();
            let line = json!({
                "step_index": step,
                "source": "USER_EXPLICIT",
                "type": "USER_INPUT",
                "status": "DONE",
                "created_at": "1970-01-01T00:00:00.000Z",
                "content": "hello"
            });
            std::fs::write(logs.join("transcript_full.jsonl"), format!("{line}\n")).unwrap();
        }
        let disc = AntigravityAdapter.discover(&VendorHomes {
            t3: Some(root),
            ..VendorHomes::default()
        });
        assert_eq!(disc.sources.len(), 2);

        let mut all = Vec::new();
        for src in &disc.sources {
            all.extend(read_all(&AntigravityAdapter, src).events);
        }
        assert_eq!(all.len(), 2);
        let msgs = [t3_msg("h", "user", "web", false, "hello", 0)];
        attribute_and_verify_ref(&mut all, &msgs);
        assert_eq!(all[0].dedupe_key, "shared-id:1");
        assert_eq!(all[0].author_kind, AuthorKind::Human);
        assert_eq!(all[1].dedupe_key, "shared-id:2");
        assert_eq!(all[1].author_kind, AuthorKind::Unknown);
        assert_eq!(all[1].author_basis, "t3_ambiguous");
    }

    #[test]
    fn whitespace_between_the_blocks_of_a_message_proves_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir
            .path()
            .join("00000000-0000-0000-0000-000000000001.jsonl");
        let agent = |text| t3_msg("a", "agent", "server", false, text, 0);
        let human = |text| t3_msg("h", "user", "web", false, text, 0);
        for first in ["hello", "hello<siltbed_memory>prior</siltbed_memory>"] {
            let line = json!({
                "type": "user",
                "uuid": "u1",
                "timestamp": "1970-01-01T00:00:00.000Z",
                "promptSource": "sdk",
                "message": {"role": "user", "content": [
                    {"type": "text", "text": first},
                    {"type": "text", "text": "world"},
                ]}
            });
            std::fs::write(&path, format!("{line}\n")).unwrap();
            let events = read_all(&ClaudeAdapter, &source_at("claude_code", &path)).events;
            for (records, basis) in [
                (
                    vec![agent("helloworld"), human("hello world")],
                    "t3_ambiguous",
                ),
                (
                    vec![agent("hello\nworld"), human("helloworld")],
                    "t3_ambiguous",
                ),
                (vec![agent("helloworld")], "t3_agent"),
                (vec![human("hello \u{3000} world")], "t3_user_web"),
            ] {
                let mut events = events.clone();
                attribute_and_verify_ref(&mut events, &records);
                assert_eq!(events[0].author_basis, basis, "{first} {records:?}");
            }
        }
    }

    /// The expected authors and spans are written down here instead of being worked out by code
    /// that has something in common with the code under test.
    #[test]
    fn what_a_record_tells_about_a_prompt() {
        const MEMORY: &str = "<siltbed_memory>keep it</siltbed_memory>";
        let with_memory = format!("run{MEMORY} tests");
        for (prompt, record, basis, quoted) in [
            // The same words, whatever the whitespace.
            ("run tests", "run tests", "t3_user_web", vec![]),
            (" run\n\ttests ", "run tests", "t3_user_web", vec![]),
            ("运行 测试", "运行\u{3000}测试", "t3_user_web", vec![]),
            ("run tests", &with_memory, "t3_user_web", vec![]),
            // The words of the record are within the prompt, and the rest is not of its author.
            ("ab run tests", "run tests", "t3_user_web", vec![(0, 3)]),
            ("run  tests ab", "run tests", "t3_user_web", vec![(10, 13)]),
            (
                "甲 运行 测试 乙",
                "运行测试",
                "t3_user_web",
                vec![(0, 2), (7, 9)],
            ),
            (
                "é🙂 run\ntests\n",
                "runtests",
                "t3_user_web",
                vec![(0, 3), (12, 13)],
            ),
            // Which of the two is of the author?
            ("run tests, run tests", "run tests", "t3_ambiguous", vec![]),
            ("aaa", "aa", "t3_ambiguous", vec![]),
            // Other words.
            ("run tests", "run test s.", "t3_unmatched", vec![]),
            ("run tests", "Run tests", "t3_unmatched", vec![]),
            ("run", "run tests", "t3_unmatched", vec![]),
            ("run tests", MEMORY, "t3_unmatched", vec![]),
            ("run tests", " \n", "t3_unmatched", vec![]),
        ] {
            let mut events = [user_event("k", prompt, Some(1_000))];
            attribute_and_verify_ref(
                &mut events,
                &[t3_msg("m", "user", "web", false, record, 1_000)],
            );
            let spans: Vec<_> = events[0]
                .t3_quoted_spans
                .iter()
                .map(|span| (span.char_start, span.char_end))
                .collect();
            assert_eq!(events[0].quoted_spans, Vec::new(), "{prompt:?} {record:?}");
            assert_eq!(
                (events[0].author_basis.as_str(), spans),
                (basis, quoted),
                "{prompt:?} {record:?}"
            );
        }
    }

    #[test]
    fn a_record_without_a_time_may_belong_to_any_prompt() {
        let human = t3_msg("h", "user", "web", false, "hello", 1_000);
        let mut undated = t3_msg("u", "agent", "server", false, "something else", 0);
        undated.created_at = None;
        for undated in [undated, T3Message::unreadable("u".into(), None)] {
            let records = [human.clone(), undated];
            let mut events = [
                user_event("k1", "hello", Some(1_000)),
                user_event("k2", "no record says so", Some(90_000_000)),
                user_event("k3", "without a time", None),
            ];
            attribute_and_verify_ref(&mut events, &records);
            assert_eq!(events[0].author_basis, "t3_ambiguous");
            assert_eq!(events[1].author_basis, "t3_ambiguous");
            assert_eq!(events[2].author_basis, "t3_ambiguous");

            // The transcript names its record itself.
            events[0] = user_event("k1", "hello", Some(1_000));
            events[0].vendor_meta = json!({"client_id": "h"});
            attribute_and_verify_ref(&mut events, &records);
            assert_eq!(events[0].author_basis, "t3_user_web");
        }
    }

    #[test]
    fn a_copy_that_names_two_records_speaks_against_the_others() {
        let records = [
            t3_msg("h", "user", "web", false, "hello", 1_000),
            t3_msg("a", "agent", "server", false, "hello", 1_000),
        ];
        let mut named = user_event("k", "hello", Some(1_000));
        named.author_basis = "t3_unattributed".into();
        named.vendor_meta = json!({"client_id": "h"});
        let mut conflict = user_event("k", "hello", Some(1_000));
        conflict.author_basis = "client_id_conflict".into();

        for copies in [
            [named.clone(), conflict.clone()],
            [conflict.clone(), named.clone()],
        ] {
            let mut told = copies.clone();
            attribute_and_verify_ref(&mut told, &records);
            for (before, after) in copies.iter().zip(&told) {
                let is_conflict = before.author_basis == "client_id_conflict";
                let basis = if is_conflict {
                    "client_id_conflict"
                } else {
                    "t3_ambiguous"
                };
                assert_eq!(after.author_basis, basis);
            }
            let mut at_once = SimStore::default();
            at_once.merge_batch(&copies);
            at_once.merge_batch(&told);
            let mut one_by_one = SimStore::default();
            for copy in &copies {
                let mut alone = [copy.clone()];
                attribute_and_verify_ref(&mut alone, &records);
                one_by_one.merge_batch(&alone);
            }
            one_by_one.merge_batch(&told);
            assert_eq!(at_once.author("k").basis, "client_id_conflict");
            assert_eq!(at_once, one_by_one);
        }

        // A message with a copy whose author needs no T3 Code to tell is not told by it either.
        let mut meta = user_event("k", "hello", Some(1_000));
        meta.author_kind = AuthorKind::Harness;
        meta.author_basis = "is_meta".into();
        let mut told = [named, meta.clone()];
        attribute_and_verify_ref(&mut told, &records);
        assert_eq!(told[0].author_basis, "t3_ambiguous");
        assert_eq!(told[1], meta);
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
        for (idx, (id, by, src, notif, kind, origin, basis)) in cases.into_iter().enumerate() {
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
            attribute_and_verify_ref(&mut events, &[msg]);
            assert_eq!(
                (
                    events[0].author_kind,
                    events[0].origin_kind,
                    events[0].author_basis.as_str()
                ),
                (kind, origin, basis),
                "{id}"
            );
        }
    }

    #[test]
    fn leaves_ineligible_events_untouched_and_out_of_competition() {
        let mut assistant = user_event("k1", "same text", Some(10_000));
        assistant.role = TranscriptRole::Assistant;
        assistant.author_kind = AuthorKind::Agent;
        assistant.author_basis = "role_assistant".into();

        let mut already_human = user_event("k2", "same text", Some(10_000));
        already_human.author_kind = AuthorKind::Human;
        already_human.origin_kind = OriginKind::Direct;
        already_human.author_basis = "origin_human".into();

        let mut cli = user_event("k3", "same text", Some(10_000));
        cli.author_basis = "unattributed".into();

        let mut prev_ambig = user_event("k4", "same text", Some(10_000));
        prev_ambig.author_basis = "t3_ambiguous".into();

        let mut known = user_event("k5", "same text", Some(10_000));
        known.author_kind = AuthorKind::Harness;

        let eligible = user_event("k_ok", "same text", Some(10_005));
        let before = vec![assistant, already_human, cli, prev_ambig, known, eligible];
        let mut events = before.clone();
        attribute_and_verify_ref(
            &mut events,
            &[t3_msg("m1", "user", "web", false, "same text", 10_000)],
        );
        assert_eq!(events[..5], before[..5]);
        assert_eq!(events[5].author_kind, AuthorKind::Human);
        assert_eq!(events[5].author_basis, "t3_user_web");
    }

    #[test]
    fn window_exact_120s_and_120001ms_boundaries_on_both_sides() {
        let msgs = [
            t3_msg("m_plus_in", "user", "web", false, "plus_in", 320_000),
            t3_msg("m_plus_out", "user", "web", false, "plus_out", 320_001),
            t3_msg("m_minus_in", "user", "web", false, "minus_in", 80_000),
            t3_msg("m_minus_out", "user", "web", false, "minus_out", 79_999),
            t3_msg("m_wrap_in", "user", "web", false, "wrap_in", 320_000),
            t3_msg("m_wrap_out", "user", "web", false, "wrap_out", 320_001),
            t3_msg("m_wrap_m_in", "user", "web", false, "wrap_m_in", 80_000),
            t3_msg("m_wrap_m_out", "user", "web", false, "wrap_m_out", 79_999),
        ];
        let mut events = [
            user_event("k1", "  plus_in  ", Some(200_000)),
            user_event("k2", "plus_out", Some(200_000)),
            user_event("k3", "minus_in", Some(200_000)),
            user_event("k4", "minus_out", Some(200_000)),
            user_event("k5", "[ctx] wrap_in [/ctx]", Some(200_000)),
            user_event("k6", "[ctx] wrap_out [/ctx]", Some(200_000)),
            user_event("k7", "[ctx] wrap_m_in [/ctx]", Some(200_000)),
            user_event("k8", "[ctx] wrap_m_out [/ctx]", Some(200_000)),
        ];
        attribute_and_verify_ref(&mut events, &msgs);
        for (i, want_human) in [true, false, true, false, true, false, true, false]
            .into_iter()
            .enumerate()
        {
            if want_human {
                assert_eq!(events[i].author_kind, AuthorKind::Human, "idx {i}");
            } else {
                assert_eq!(events[i].author_basis, "t3_unmatched", "idx {i}");
            }
        }
    }

    #[test]
    fn window_caps_at_exact_200_and_201_for_records_prompts_and_timeless() {
        // 1. Records in prompt window: 200 ok, 201 ambiguous.
        for (count, want_human) in [(200_usize, true), (201, false)] {
            let mut msgs: Vec<T3Message> = (0..count - 1)
                .map(|i| {
                    t3_msg(
                        &format!("bg-{i}"),
                        "agent",
                        "server",
                        false,
                        &format!("other-{i}"),
                        100_000,
                    )
                })
                .collect();
            msgs.push(t3_msg("target", "user", "web", false, "needle", 100_000));
            let mut ev = [user_event("k", "needle", Some(100_000))];
            attribute_and_verify_ref(&mut ev, &msgs);
            if want_human {
                assert_eq!(ev[0].author_kind, AuthorKind::Human, "records={count}");
            } else {
                assert_eq!(ev[0].author_basis, "t3_ambiguous", "records={count}");
            }
        }

        // 2. Other timed prompts in record window: 200 ok, 201 ambiguous.
        for (others, want_human) in [(200_usize, true), (201, false)] {
            let msgs = [t3_msg("target", "user", "web", false, "needle", 100_000)];
            let mut ev = vec![user_event("k-target", "needle", Some(100_000))];
            for i in 0..others {
                ev.push(user_event(
                    &format!("k-bg-{i}"),
                    &format!("other-{i}"),
                    Some(100_000),
                ));
            }
            attribute_and_verify_ref(&mut ev, &msgs);
            if want_human {
                assert_eq!(ev[0].author_kind, AuthorKind::Human, "others={others}");
            } else {
                assert_eq!(ev[0].author_basis, "t3_ambiguous", "others={others}");
            }
        }

        // 3. Timeless prompts table: 200 ok, 201 ambiguous.
        for (timeless_count, want_human) in [(200_usize, true), (201, false)] {
            let msgs = [t3_msg("target", "user", "web", false, "needle", 100_000)];
            let mut ev = vec![user_event("k-target", "needle", Some(100_000))];
            for i in 0..timeless_count {
                ev.push(user_event(
                    &format!("k-tl-{i}"),
                    &format!("unrelated-{i}"),
                    None,
                ));
            }
            attribute_and_verify_ref(&mut ev, &msgs);
            if want_human {
                assert_eq!(
                    ev[0].author_kind,
                    AuthorKind::Human,
                    "timeless={timeless_count}"
                );
            } else {
                assert_eq!(
                    ev[0].author_basis, "t3_ambiguous",
                    "timeless={timeless_count}"
                );
            }
        }
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn named_matched_prompts_are_excluded_from_200_prompt_cap() {
        let t = 1_797_987_600_000_i64;
        let cases = [
            (
                200_usize,
                false,
                AuthorKind::Human,
                OriginKind::Direct,
                "t3_user_web",
            ),
            (
                200,
                true,
                AuthorKind::Human,
                OriginKind::Direct,
                "t3_user_web",
            ),
            (
                201,
                false,
                AuthorKind::Unknown,
                OriginKind::Unknown,
                "t3_ambiguous",
            ),
            (
                201,
                true,
                AuthorKind::Human,
                OriginKind::Direct,
                "t3_user_web",
            ),
        ];
        for (others, named, want_kind, want_origin, want_basis) in cases {
            let mut events = vec![user_event("target", "target prompt", Some(t))];
            let mut records = vec![t3_msg("h", "user", "web", false, "target prompt", t)];
            for i in 1..=others {
                let key = format!("k{i}");
                let text = format!("task-{i}");
                let mut ev = user_event(&key, &text, Some(t + 119_000));
                if named {
                    ev.vendor_meta = json!({"client_id": key});
                }
                records.push(t3_msg(&key, "agent", "server", false, &text, t + 121_000));
                events.push(ev);
            }
            attribute_and_verify_ref(&mut events, &records);
            assert_eq!(
                (
                    events[0].author_kind,
                    events[0].origin_kind,
                    events[0].author_basis.as_str(),
                ),
                (want_kind, want_origin, want_basis),
                "others={others}, named={named}"
            );
            let agent_hits = events[1..]
                .iter()
                .filter(|e| e.author_kind == AuthorKind::Agent && e.author_basis == "t3_agent")
                .count();
            assert_eq!(
                agent_hits,
                if named { others } else { 0 },
                "others={others}, named={named}"
            );
        }

        // A prompt that names a `client_id` but fails Stage 1 (ambiguous) still counts toward 200.
        let mut events = vec![user_event("target", "target prompt", Some(t))];
        let mut records = vec![t3_msg("h", "user", "web", false, "target prompt", t)];
        for i in 1..=200 {
            events.push(user_event(
                &format!("k{i}"),
                &format!("other-{i}"),
                Some(t + 119_000),
            ));
        }
        let mut failed_named = user_event("k201", "different text", Some(t + 119_000));
        failed_named.vendor_meta = json!({"client_id": "a201"});
        events.push(failed_named);
        records.push(t3_msg(
            "a201",
            "agent",
            "server",
            false,
            "expected text",
            t + 121_000,
        ));
        attribute_and_verify_ref(&mut events, &records);
        assert_eq!(
            (
                events[0].author_kind,
                events[0].origin_kind,
                events[0].author_basis.as_str(),
            ),
            (AuthorKind::Unknown, OriginKind::Unknown, "t3_ambiguous")
        );
        assert_eq!(events[201].author_basis, "t3_ambiguous");

        // Same rule for timeless prompts: 200 unmatched + 1 direct-matched still allows target.
        let mut tl_events = vec![user_event("target", "target prompt", Some(t))];
        let mut tl_records = vec![t3_msg("h", "user", "web", false, "target prompt", t)];
        for i in 1..=200 {
            tl_events.push(user_event(&format!("tl{i}"), &format!("other-{i}"), None));
        }
        let mut tl_named = user_event("tl201", "named timeless", None);
        tl_named.vendor_meta = json!({"client_id": "m_tl"});
        tl_events.push(tl_named);
        tl_records.push(t3_msg(
            "m_tl",
            "agent",
            "server",
            false,
            "named timeless",
            t + 121_000,
        ));
        attribute_and_verify_ref(&mut tl_events, &tl_records);
        assert_eq!(
            (
                tl_events[0].author_kind,
                tl_events[0].origin_kind,
                tl_events[0].author_basis.as_str(),
            ),
            (AuthorKind::Human, OriginKind::Direct, "t3_user_web")
        );
        assert_eq!(tl_events[201].author_basis, "t3_agent");
    }

    #[test]
    fn timeless_and_incomplete_prompts_compete_unless_matched_by_name() {
        let msgs = [t3_msg("m1", "user", "web", false, "hello world", 100_000)];
        for candidate in [
            user_event("k_exact", "hello world", Some(100_000)),
            user_event("k_wrap", "<ctx>hello world</ctx>", Some(100_000)),
        ] {
            let timeless = user_event("k_no_ts", "hello", None);
            let mut events = [candidate, timeless];
            attribute_and_verify_ref(&mut events, &msgs);
            assert_eq!(events[0].author_basis, "t3_ambiguous");
            assert_eq!(events[1].author_basis, "t3_unmatched");
        }

        // Incomplete prompt (both `truncated` and `text_truncated`) blocks inside +/-120 s only.
        for flag in ["truncated", "text_truncated"] {
            for (offset, blocked) in [(120_000_i64, true), (120_001, false)] {
                let mut inc = user_event("k_inc", "hello", Some(100_000 + offset));
                inc.vendor_meta = json!({flag: true});
                let mut events = [user_event("k_exact", "hello world", Some(100_000)), inc];
                attribute_and_verify_ref(&mut events, &msgs);
                if blocked {
                    assert_eq!(events[0].author_basis, "t3_ambiguous", "{flag} {offset}");
                } else {
                    assert_eq!(events[0].author_kind, AuthorKind::Human, "{flag} {offset}");
                }
                assert_eq!(events[1].author_basis, "t3_unmatched", "{flag} {offset}");
            }
        }

        // An incomplete or timeless prompt that already matched another record by `client_id`
        // does not compete.
        let m_other = t3_msg("m_other", "agent", "server", false, "hello", 100_000);
        let mut named_inc = user_event("k_named", "hello", None);
        named_inc.vendor_meta = json!({"client_id": "m_other", "truncated": true});
        let mut events = [
            user_event("k_exact", "hello world", Some(100_000)),
            named_inc,
        ];
        attribute_and_verify_ref(&mut events, &[msgs[0].clone(), m_other]);
        assert_eq!(events[0].author_kind, AuthorKind::Human);
        assert_eq!(events[1].author_kind, AuthorKind::Agent);
    }

    #[test]
    fn named_record_rules_ownership_conflict_duplicate_and_timestamps() {
        // 1. Namer text conflict: namer is ambiguous AND record still belongs to namer.
        let m1 = t3_msg("m1", "user", "web", false, "hello", 10_000);
        let mut namer = user_event("k_namer", "completely different", Some(10_000));
        namer.vendor_meta = json!({"client_id": "m1"});
        let text_match = user_event("k_text", "hello", Some(10_000));
        let wrap_match = user_event("k_wrap", "<ctx>hello</ctx>", Some(10_000));
        let mut events = [namer, text_match, wrap_match];
        attribute_and_verify_ref(&mut events, std::slice::from_ref(&m1));
        assert!(events.iter().all(|e| e.author_basis == "t3_ambiguous"));

        // 2. Duplicate client_id far apart: first wins (ignoring timestamp), second is ambiguous.
        let mut x = user_event("x", "hello", Some(1_000_000));
        x.vendor_meta = json!({"client_id": "m1"});
        let mut y = user_event("y", "hello", Some(10_000));
        y.vendor_meta = json!({"client_id": "m1"});
        let mut dup_namers = [x, y];
        attribute_and_verify_ref(&mut dup_namers, std::slice::from_ref(&m1));
        assert_eq!(dup_namers[0].author_kind, AuthorKind::Human);
        assert_eq!(dup_namers[1].author_basis, "t3_ambiguous");

        // 3. Duplicate record IDs in `messages`: every namer is ambiguous AND every duplicate
        // record is marked named, blocking text matches even when namers have unrelated text/time.
        let dup_a = t3_msg("dup", "user", "web", false, "hello alpha", 10_000);
        let dup_b = t3_msg("dup", "user", "web", false, "hello beta", 10_000);
        let mut n1 = user_event("kn1", "unrelated one", Some(1_000_000));
        n1.vendor_meta = json!({"client_id": "dup"});
        let mut n2 = user_event("kn2", "unrelated two", Some(2_000_000));
        n2.vendor_meta = json!({"client_id": "dup"});
        let other_a = user_event("ko_a", "hello alpha", Some(10_000));
        let other_b = user_event("ko_b", "hello beta", Some(10_000));
        let mut dup_rec = [n1, n2, other_a, other_b];
        attribute_and_verify_ref(&mut dup_rec, &[dup_a, dup_b]);
        assert!(dup_rec.iter().all(|e| e.author_basis == "t3_ambiguous"));

        // 4. Unreadable record named by client_id -> ambiguous.
        let mut bad = user_event("kbad", "hello", Some(10_000));
        bad.vendor_meta = json!({"client_id": "m_bad"});
        let mut ev_bad = [bad];
        attribute_and_verify_ref(
            &mut ev_bad,
            &[T3Message::unreadable("m_bad".into(), Some(10_000))],
        );
        assert_eq!(ev_bad[0].author_basis, "t3_ambiguous");

        // 5. Record contains prompt (e.g. truncated prompt named by client_id) -> exact hit.
        let long_rec = t3_msg("m_long", "user", "web", false, "hello full prompt", 10_000);
        let mut short_p = user_event("k_short", "hello", Some(900_000));
        short_p.vendor_meta = json!({"client_id": "m_long", "truncated": true});
        let mut ev_short = [short_p];
        attribute_and_verify_ref(&mut ev_short, &[long_rec]);
        assert_eq!(ev_short[0].author_kind, AuthorKind::Human);
        assert_eq!(ev_short[0].quoted_spans, Vec::new());
        assert_eq!(ev_short[0].t3_quoted_spans, Vec::new());

        // 6. Absent client_id falls back to text matching.
        let mut absent = user_event("k_abs", "hello", Some(10_000));
        absent.vendor_meta = json!({"client_id": "does-not-exist"});
        let mut ev_abs = [absent];
        attribute_and_verify_ref(&mut ev_abs, &[m1]);
        assert_eq!(ev_abs[0].author_kind, AuthorKind::Human);
    }

    #[test]
    fn record_text_appearing_twice_and_unreadable_in_window() {
        let msgs = [
            t3_msg("m1", "user", "web", false, "run tests", 10_000),
            t3_msg("m_ov", "user", "web", false, "aa", 500_000),
        ];
        // Disjoint double occurrence (containment & direct naming) + overlapping ("aa" in "aaa").
        let mut ev_twice = [user_event(
            "k1",
            "<ctx>run tests</ctx> run tests",
            Some(10_000),
        )];
        attribute_and_verify_ref(&mut ev_twice, &msgs);
        assert_eq!(ev_twice[0].author_basis, "t3_ambiguous");

        let mut ev_named = user_event("k2", "wrap run tests and run tests", Some(10_000));
        ev_named.vendor_meta = json!({"client_id": "m1"});
        let mut ev2 = [ev_named];
        attribute_and_verify_ref(&mut ev2, &msgs);
        assert_eq!(ev2[0].author_basis, "t3_ambiguous");

        let mut ev3 = [user_event("k3", "aaa", Some(500_000))];
        attribute_and_verify_ref(&mut ev3, &msgs);
        assert_eq!(ev3[0].author_basis, "t3_ambiguous");

        // Unreadable in window (+120_000) blocks text match, not outside (+120_001) or client_id.
        let valid = t3_msg("ok", "user", "web", false, "hello", 200_000);
        let bad_in = T3Message::unreadable("bi".into(), Some(320_000));
        let bad_out = T3Message::unreadable("bo".into(), Some(320_001));
        let mut e_in = [user_event("ki", "hello", Some(200_000))];
        attribute_and_verify_ref(&mut e_in, &[valid.clone(), bad_in.clone()]);
        assert_eq!(e_in[0].author_basis, "t3_ambiguous");

        let mut e_out = [user_event("ko", "hello", Some(200_000))];
        attribute_and_verify_ref(&mut e_out, &[valid.clone(), bad_out]);
        assert_eq!(e_out[0].author_kind, AuthorKind::Human);

        let mut e_cid = user_event("kc", "hello", Some(200_000));
        e_cid.vendor_meta = json!({"client_id": "ok"});
        let mut by_cid = [e_cid];
        attribute_and_verify_ref(&mut by_cid, &[valid, bad_in]);
        assert_eq!(by_cid[0].author_kind, AuthorKind::Human);
    }

    #[test]
    fn duplicate_dedupe_key_same_different_and_version_precedence() {
        let m1 = [t3_msg("m1", "user", "web", false, "hello", 10_000)];

        // 1. Same key, same version, identical (text, time, client_id): attribute leaves
        //    transcript `quoted_spans` untouched and writes T3 wrapper spans to `t3_quoted_spans`
        //    (the store unions `quoted_spans` across copies on ingest).
        let mut a = user_event("dup", "<ctx>hello</ctx>", Some(10_000));
        a.quoted_spans = vec![QuotedSpan::new(0, 3)];
        let mut b = user_event("dup", "<ctx>hello</ctx>", Some(10_000));
        b.quoted_spans = vec![QuotedSpan::new(12, 16)];
        let mut same = [a, b];
        attribute_and_verify_ref(&mut same, &m1);
        assert_eq!(same[0].author_kind, AuthorKind::Human);
        assert_eq!(same[1].author_kind, AuthorKind::Human);
        assert_eq!(same[0].quoted_spans, vec![QuotedSpan::new(0, 3)]);
        assert_eq!(same[1].quoted_spans, vec![QuotedSpan::new(12, 16)]);
        assert_eq!(same[0].t3_quoted_spans, same[1].t3_quoted_spans);
        assert_eq!(
            same[0].t3_quoted_spans,
            vec![QuotedSpan::new(0, 5), QuotedSpan::new(10, 16)]
        );
        let mut merged_store = SimStore::default();
        merged_store.merge_batch(&same);
        assert_eq!(
            merged_store.0["dup"].quoted_spans,
            vec![QuotedSpan::new(0, 3), QuotedSpan::new(12, 16)]
        );
        assert_eq!(
            merged_store.0["dup"].t3_quoted_spans,
            vec![QuotedSpan::new(0, 5), QuotedSpan::new(10, 16)]
        );

        // 2. Same key, same version, differing text / time / client_id -> all ambiguous.
        let base = user_event("k", "hello", Some(10_000));
        let diff_text = user_event("k", "other", Some(10_000));
        let diff_time = user_event("k", "hello", Some(10_001));
        let mut diff_cid = user_event("k", "hello", Some(10_000));
        diff_cid.vendor_meta = json!({"client_id": "m1"});
        for variant in [diff_text, diff_time, diff_cid] {
            let mut pair = [base.clone(), variant];
            attribute_and_verify_ref(&mut pair, &m1);
            assert_eq!(pair[0].author_basis, "t3_ambiguous");
            assert_eq!(pair[1].author_basis, "t3_ambiguous");
        }

        // A second copy that may be cut off takes nothing away from one that is complete.
        let whole = user_event("k", "hello", Some(10_000));
        let mut cut = whole.clone();
        cut.vendor_meta = json!({"truncated": true});
        for mut pair in [[whole.clone(), cut.clone()], [cut.clone(), whole]] {
            attribute_and_verify_ref(&mut pair, &m1);
            assert!(pair.iter().all(|e| e.author_basis == "t3_user_web"));
        }
        let mut cut_only = [cut.clone(), cut];
        attribute_and_verify_ref(&mut cut_only, &m1);
        assert!(cut_only.iter().all(|e| e.author_basis == "t3_unmatched"));

        // 3. Different parser_version: only highest version is judged; lower version is untouched
        // even when its text/time/client_id differs or when the highest version is unmatched.
        let mut low = user_event("ver", "stale text", Some(5_000));
        low.parser_version = 1;
        low.vendor_meta = json!({"client_id": "m1"});
        let mut high = user_event("ver", "hello", Some(10_000));
        high.parser_version = 2;
        let low_before = low.clone();
        let mut mixed = [low, high];
        attribute_and_verify_ref(&mut mixed, &m1);
        assert_eq!(mixed[0], low_before);
        assert_eq!(mixed[1].author_kind, AuthorKind::Human);
    }

    #[test]
    fn unmatched_clears_t3_spans_handles_empty_records_and_spares_lower_versions() {
        let mut pending_sdk = user_event("k_sdk", "hello world", Some(10_000));
        pending_sdk.quoted_spans = vec![QuotedSpan::new(0, 2)];
        pending_sdk.t3_quoted_spans = vec![QuotedSpan::new(2, 5)];

        let mut pending_t3 = user_event("k_t3", "another prompt", Some(10_000));
        pending_t3.author_basis = "t3_unattributed".into();
        pending_t3.t3_quoted_spans = vec![QuotedSpan::new(0, 4)];

        let mut low_pending = user_event("k_ver", "hello", Some(10_000));
        low_pending.parser_version = 1;
        let mut high_unmatched = user_event("k_ver", "no match here", Some(10_000));
        high_unmatched.parser_version = 2;
        high_unmatched.t3_quoted_spans = vec![QuotedSpan::new(0, 2)];

        let mut low_under_human = user_event("k_human_ver", "hello", Some(10_000));
        low_under_human.parser_version = 1;
        let mut high_origin_human = user_event("k_human_ver", "hello", Some(10_000));
        high_origin_human.parser_version = 2;
        high_origin_human.author_kind = AuthorKind::Human;
        high_origin_human.origin_kind = OriginKind::Direct;
        high_origin_human.author_basis = "origin_human".into();

        let conflict_a = user_event("k_conflict", "first", Some(10_000));
        let conflict_b = user_event("k_conflict", "second", Some(10_000));

        let template = vec![
            pending_sdk,
            pending_t3,
            low_pending.clone(),
            high_unmatched,
            low_under_human.clone(),
            high_origin_human.clone(),
            conflict_a,
            conflict_b,
        ];
        let unrelated = [t3_msg(
            "m_other",
            "agent",
            "server",
            false,
            "unrelated",
            10_000,
        )];

        for (label, records) in [("empty", &[][..]), ("unrelated", &unrelated[..])] {
            let mut events = template.clone();
            attribute_and_verify_ref(&mut events, records);

            for idx in [0, 1, 3] {
                assert_eq!(
                    (
                        events[idx].author_kind,
                        events[idx].origin_kind,
                        events[idx].author_basis.as_str(),
                    ),
                    (AuthorKind::Unknown, OriginKind::Unknown, "t3_unmatched"),
                    "{label} idx={idx}"
                );
                assert!(
                    events[idx].t3_quoted_spans.is_empty(),
                    "{label} idx={idx} must clear stale t3_quoted_spans"
                );
            }
            assert_eq!(
                events[0].quoted_spans,
                vec![QuotedSpan::new(0, 2)],
                "{label}"
            );
            assert_eq!(events[2], low_pending, "{label}: lower version untouched");
            assert_eq!(
                events[4], low_under_human,
                "{label}: lower under human untouched"
            );
            assert_eq!(
                events[5], high_origin_human,
                "{label}: origin_human untouched"
            );
            assert_eq!(events[6].author_basis, "t3_ambiguous", "{label}");
            assert_eq!(events[7].author_basis, "t3_ambiguous", "{label}");
        }

        // `SimStore::finish_attribution` uses `Claim::revoke_t3_verdict` to revoke unjudged
        // pending/T3 entries while keeping judged entries and transcript-claimed `origin_human`.
        let mut sim = SimStore::default();
        let mut h = user_event("k_hit", "hello world", Some(10_000));
        h.t3_quoted_spans = vec![QuotedSpan::new(0, 5)];
        h.author_kind = AuthorKind::Human;
        h.origin_kind = OriginKind::Direct;
        h.author_basis = "t3_user_web".into();
        let mut direct = user_event("k_direct", "direct rule", Some(10_000));
        direct.author_kind = AuthorKind::Human;
        direct.origin_kind = OriginKind::Direct;
        direct.author_basis = "origin_human".into();
        let pending = user_event("k_pend", "pending", Some(10_000));
        sim.merge_batch(&[h, direct, pending]);
        let judged: HashSet<String> = HashSet::new();
        assert_eq!(sim.finish_attribution(&judged), 2);
        assert_eq!(sim.author("k_hit"), &claims::Author::t3_unmatched());
        assert_eq!(sim.0["k_hit"].t3_quoted_spans, Vec::new());
        assert_eq!(sim.author("k_pend"), &claims::Author::t3_unmatched());
        assert_eq!(sim.author("k_direct").basis, "origin_human");
        assert_eq!(sim.finish_attribution(&judged), 0);
    }

    #[test]
    fn exact_supersedes_containment_tiebreaks_spans_and_enrich() {
        let human = t3_msg("h", "user", "web", false, "hello", 1_000);
        let agent = t3_msg("a", "agent", "server", false, "wrap hello", 1_000);
        let mut ev = [user_event("k1", "wrap hello", Some(1_000))];
        attribute_and_verify_ref(&mut ev, &[human, agent]);
        assert_eq!(ev[0].author_kind, AuthorKind::Agent);
        assert_eq!(ev[0].quoted_spans, Vec::new());
        assert_eq!(ev[0].t3_quoted_spans, Vec::new());

        // Distance tie breaks by earlier position in `events`.
        let m_one = [t3_msg("m1", "user", "web", false, "go", 10_000)];
        let mut tie = [
            user_event("k_first", "go", Some(10_100)),
            user_event("k_second", "go", Some(9_900)),
        ];
        attribute_and_verify_ref(&mut tie, &m_one);
        assert_eq!(tie[0].author_kind, AuthorKind::Human);
        assert_eq!(tie[1].author_basis, "t3_ambiguous");

        // Record distance tie breaks by earlier created_at, then smaller message_id.
        let msgs = [
            t3_msg("m_late", "user", "web", false, "tie", 10_500),
            t3_msg("m_early", "user", "web", false, "tie", 9_500),
        ];
        let mut rec_tie = [
            user_event("k1", "tie", Some(10_000)),
            user_event("k2", "tie", Some(10_500)),
        ];
        attribute_and_verify_ref(&mut rec_tie, &msgs);
        assert_eq!(rec_tie[0].author_kind, AuthorKind::Human);
        assert_eq!(rec_tie[1].author_kind, AuthorKind::Human);

        // Multibyte containment span keeps user text unquoted.
        let raw = "  <ctx>上下文</ctx>\n  记住，  必须\t先跑测试。  [end]";
        let mut mb = user_event("k_mb", raw, Some(50_000));
        mb.quoted_spans = vec![QuotedSpan::new(2, 16)];
        let mut mb_ev = [mb];
        attribute_and_verify_ref(
            &mut mb_ev,
            &[t3_msg(
                "m_mb",
                "user",
                "web",
                false,
                "记住， 必须 先跑测试。",
                50_100,
            )],
        );
        assert_eq!(mb_ev[0].author_kind, AuthorKind::Human);
        assert_eq!(mb_ev[0].quoted_spans, vec![QuotedSpan::new(2, 16)]);
        let combined = merge_quoted_spans(
            &[
                mb_ev[0].quoted_spans.as_slice(),
                mb_ev[0].t3_quoted_spans.as_slice(),
            ]
            .concat(),
        );
        let unquoted = QuotedSpan::new(combined[0].char_end, combined[1].char_start);
        assert_eq!(
            slice_by_char_span(raw, unquoted),
            Some("记住，  必须\t先跑测试。")
        );

        // `enrich` only fills missing title and non-self parent.
        let session = T3Session {
            provider: "claude_code".into(),
            native_session_id: "sess-child".into(),
            thread_ids: vec!["t1".into()],
            title: Some("T3 Title".into()),
            workspace_root: Some("/work/repo".into()),
            parent_native_session_id: Some("sess-parent".into()),
        };
        let mut meta = SessionMeta {
            native_session_id: "sess-child".into(),
            ..SessionMeta::default()
        };
        enrich(&mut meta, &session);
        assert_eq!(meta.title.as_deref(), Some("T3 Title"));
        assert_eq!(
            meta.parent_native_session_id.as_deref(),
            Some("sess-parent")
        );
        assert_eq!(meta.cwd, None);
    }

    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            z ^ (z >> 31)
        }
        fn range(&mut self, upper: usize) -> usize {
            if upper == 0 {
                return 0;
            }
            usize::try_from(self.next() % u64::try_from(upper).unwrap()).unwrap()
        }
        fn shuffle<T>(&mut self, slice: &mut [T]) {
            for i in (1..slice.len()).rev() {
                let j = self.range(i + 1);
                slice.swap(i, j);
            }
        }
    }

    fn gen_random_msgs(
        rng: &mut Rng,
        seed: usize,
        vocab: &[&str],
        base_ts: i64,
        span_ms: usize,
    ) -> Vec<T3Message> {
        let msg_count = 1 + rng.range(7);
        let mut msgs: Vec<T3Message> = Vec::with_capacity(msg_count);
        for m in 0..msg_count {
            let ts = base_ts + i64::try_from(rng.range(span_ms)).unwrap();
            let id = if m > 0 && rng.range(16) == 0 {
                msgs[rng.range(m)].message_id.clone()
            } else {
                format!("m_{seed}_{m}")
            };
            if rng.range(10) == 0 {
                let ts = (rng.range(8) != 0).then_some(ts);
                msgs.push(T3Message::unreadable(id, ts));
                continue;
            }
            if rng.range(20) == 0 {
                msgs.push(t3_msg(&id, "user", "web", false, "   ", ts));
                continue;
            }
            let base = vocab[rng.range(vocab.len())];
            let text = if rng.range(5) == 0 {
                format!("{base}<siltbed_memory>injected</siltbed_memory>")
            } else {
                base.to_string()
            };
            let (by, src, notif) = match rng.range(5) {
                0 | 1 => ("user", "web", false),
                2 => ("agent", "server", false),
                3 => ("agent", "server", true),
                _ => ("user", "server", false),
            };
            msgs.push(t3_msg(&id, by, src, notif, &text, ts));
        }
        msgs
    }

    fn gen_duplicate_event(
        rng: &mut Rng,
        events: &[NormalizedEvent],
        msgs: &[T3Message],
        vocab: &[&str],
        base_ts: i64,
        span_ms: usize,
    ) -> NormalizedEvent {
        let mut dup = events[rng.range(events.len())].clone();

        // Each axis varies independently rather than in mutually exclusive branches.
        match rng.range(5) {
            0 | 1 => dup.parser_version += 1,
            2 if dup.parser_version > 1 => dup.parser_version -= 1,
            _ => {}
        }

        if let Some(meta) = dup.vendor_meta.as_object_mut() {
            match rng.range(5) {
                0 => {
                    meta.remove("client_id");
                }
                1 if !msgs.is_empty() => {
                    let pick = &msgs[rng.range(msgs.len())];
                    meta.insert("client_id".into(), pick.message_id.clone().into());
                }
                2 => {
                    meta.insert("client_id".into(), "alt_cid".into());
                }
                _ => {}
            }
            for flag in ["truncated", "text_truncated"] {
                match rng.range(5) {
                    0 => {
                        meta.insert(flag.into(), true.into());
                    }
                    1 => {
                        meta.remove(flag);
                    }
                    _ => {}
                }
            }
        }

        match rng.range(5) {
            0 => dup.text = format!("{} too", dup.text),
            1 => dup.text = vocab[rng.range(vocab.len())].to_string(),
            _ => {}
        }

        match rng.range(5) {
            0 => dup.occurred_at = dup.occurred_at.map(|at| at + 1),
            1 => dup.occurred_at = None,
            2 => {
                dup.occurred_at = Some(base_ts + i64::try_from(rng.range(span_ms)).unwrap());
            }
            _ => {}
        }

        match rng.range(10) {
            0 => {
                dup.author_kind = AuthorKind::Unknown;
                dup.origin_kind = OriginKind::Unknown;
                dup.author_basis = if rng.range(2) == 0 {
                    "sdk_unattributed".into()
                } else {
                    "t3_unattributed".into()
                };
            }
            1 => {
                dup.author_kind = AuthorKind::Harness;
                dup.origin_kind = OriginKind::Unknown;
                dup.author_basis = "is_meta".into();
            }
            2 => {
                dup.author_kind = AuthorKind::Unknown;
                dup.origin_kind = OriginKind::Unknown;
                dup.author_basis = "client_id_conflict".into();
                if let Some(meta) = dup.vendor_meta.as_object_mut() {
                    meta.remove("client_id");
                }
            }
            3 | 4 => {
                dup.author_kind = AuthorKind::Human;
                dup.origin_kind = OriginKind::Direct;
                dup.author_basis = "origin_human".into();
            }
            _ => {}
        }

        let char_len = dup.text.chars().count();
        dup.quoted_spans.retain(|s| s.char_end <= char_len);
        if char_len >= 2 && rng.range(2) == 0 {
            dup.quoted_spans = vec![QuotedSpan::new(0, 1)];
        }
        dup
    }

    fn gen_random_case(rng: &mut Rng, seed: usize) -> (Vec<T3Message>, Vec<NormalizedEvent>) {
        let vocab: &[&str] = match rng.range(3) {
            0 => &["hi", "hi there"],
            1 => &["go", "go now", "please go now"],
            _ => &["a", "a b", "a b c", "b c"],
        };
        let base_ts = 1_000_000_i64;
        let span_ms = if seed.is_multiple_of(2) {
            160_000
        } else {
            360_000
        };
        let msgs = gen_random_msgs(rng, seed, vocab, base_ts, span_ms);

        // Generate events from 1-2 sources (concatenated in locator order), with occasional
        // duplicate `dedupe_key`s that independently vary versions, `client_id`, truncation,
        // text, time, and author basis.
        let sources = 1 + rng.range(2);
        let mut events: Vec<NormalizedEvent> = Vec::new();
        for s in 0..sources {
            let count = 1 + rng.range(5);
            for e in 0..count {
                if s == 1 && !events.is_empty() && rng.range(3) == 0 {
                    events.push(gen_duplicate_event(
                        rng, &events, &msgs, vocab, base_ts, span_ms,
                    ));
                    continue;
                }
                let text = match rng.range(5) {
                    0 => vocab[rng.range(vocab.len())].to_string(),
                    1 => format!("wrap {} tail", vocab[rng.range(vocab.len())]),
                    2 => format!(
                        "{} {}",
                        vocab[rng.range(vocab.len())],
                        vocab[rng.range(vocab.len())]
                    ),
                    3 => format!("  {}  ", vocab[rng.range(vocab.len())]),
                    _ => "   ".to_string(),
                };
                let ts = (rng.range(12) != 0)
                    .then(|| base_ts + i64::try_from(rng.range(span_ms)).unwrap());
                let mut ev = user_event(&format!("k_{seed}_{s}_{e}"), &text, ts);
                let char_len = ev.text.chars().count();
                if char_len >= 2 && rng.range(4) == 0 {
                    let start = rng.range(char_len - 1);
                    let end = start + 1 + rng.range(char_len - start - 1);
                    ev.quoted_spans = vec![QuotedSpan::new(start, end)];
                }
                ev.author_basis = if rng.range(2) == 0 {
                    "sdk_unattributed".into()
                } else {
                    "t3_unattributed".into()
                };
                let mut meta = serde_json::Map::new();
                match rng.range(5) {
                    0 if !msgs.is_empty() => {
                        let pick = &msgs[rng.range(msgs.len())];
                        meta.insert("client_id".into(), pick.message_id.clone().into());
                    }
                    1 => {
                        meta.insert("client_id".into(), "absent_id".into());
                    }
                    _ => {}
                }
                if rng.range(12) == 0 {
                    let flag = if rng.range(2) == 0 {
                        "truncated"
                    } else {
                        "text_truncated"
                    };
                    meta.insert(flag.into(), true.into());
                }
                ev.vendor_meta = Value::Object(meta);
                events.push(ev);
            }
        }
        if author_rules_follow_parser(seed) {
            for ev in &mut events {
                ev.author_rule_version = ev.parser_version;
            }
        }
        (msgs, events)
    }

    /// Whether a newer parser in this case also has newer author rules. Half the seeds keep
    /// `author_rule_version` unchanged across parser upgrades to exercise §3.8 carryover.
    fn author_rules_follow_parser(seed: usize) -> bool {
        seed % 4 < 2
    }

    fn only<T: Clone>(items: &[T], is_present: &[bool]) -> Vec<T> {
        let present = items.iter().zip(is_present).filter(|(_, is)| **is);
        present.map(|(item, _)| item.clone()).collect()
    }

    #[derive(Clone, Copy)]
    enum ArrivalAction {
        EventArrive(usize),
        EventVanish(usize),
        EventReappear(usize),
        MsgArrive(usize),
        ThreadDetach(usize),
        ThreadReattach(usize),
    }

    fn count_version_and_cid_changes(events: &[NormalizedEvent]) -> usize {
        let mut by_key: HashMap<&str, Vec<(i64, &str)>> = HashMap::new();
        for ev in events {
            by_key
                .entry(ev.dedupe_key.as_str())
                .or_default()
                .push((ev.parser_version, cid(ev)));
        }
        by_key
            .values()
            .filter(|copies| {
                copies.iter().enumerate().any(|(i, &(v1, c1))| {
                    copies[i + 1..].iter().any(|&(v2, c2)| v1 != v2 && c1 != c2)
                })
            })
            .count()
    }

    fn count_parser_upgrade_same_author_rule(events: &[NormalizedEvent]) -> usize {
        let mut by_key: HashMap<&str, Vec<(i64, i64)>> = HashMap::new();
        for ev in events {
            by_key
                .entry(ev.dedupe_key.as_str())
                .or_default()
                .push((ev.parser_version, ev.author_rule_version));
        }
        by_key
            .values()
            .filter(|copies| {
                copies.iter().enumerate().any(|(i, &(p1, a1))| {
                    copies[i + 1..].iter().any(|&(p2, a2)| p1 != p2 && a1 == a2)
                })
            })
            .count()
    }

    fn count_vanished_pair_patterns(
        events: &[NormalizedEvent],
        ever_arrived: &[bool],
        present: &[bool],
    ) -> (usize, usize) {
        let mut by_key: HashMap<&str, Vec<usize>> = HashMap::new();
        for (i, ev) in events.iter().enumerate() {
            if ever_arrived[i] {
                by_key.entry(ev.dedupe_key.as_str()).or_default().push(i);
            }
        }
        let (mut pending_vanished_human_left, mut human_vanished_pending_left) = (0, 0);
        for idxs in by_key.values() {
            let mut has_vanished_pending = false;
            let mut has_live_pending = false;
            let mut has_vanished_human = false;
            let mut has_live_human = false;
            for &i in idxs {
                let ev = &events[i];
                if is_open(ev) {
                    if present[i] {
                        has_live_pending = true;
                    } else {
                        has_vanished_pending = true;
                    }
                } else if ev.author_kind == AuthorKind::Human && !is_t3_verdict(&ev.author_basis) {
                    if present[i] {
                        has_live_human = true;
                    } else {
                        has_vanished_human = true;
                    }
                }
            }
            if has_vanished_pending && !has_live_pending && has_live_human {
                pending_vanished_human_left += 1;
            }
            if has_vanished_human && !has_live_human && has_live_pending {
                human_vanished_pending_left += 1;
            }
        }
        (pending_vanished_human_left, human_vanished_pending_left)
    }

    #[derive(Default)]
    struct RandomStats {
        human: usize,
        ambig: usize,
        down: usize,
        up: usize,
        dup_keys: usize,
        mem_recs: usize,
        in_conflict: usize,
        human_to_unmatched: usize,
        revoked_by_detach: usize,
        version_and_cid_changed: usize,
        pending_vanished_human_left: usize,
        human_vanished_pending_left: usize,
        parser_upgraded_same_author_rule: usize,
        event_reappeared: usize,
    }

    fn build_arrival_actions(
        rng: &mut Rng,
        seed: usize,
        event_count: usize,
        msg_count: usize,
        thread_count: usize,
    ) -> Vec<ArrivalAction> {
        let mut actions: Vec<ArrivalAction> = (0..event_count)
            .map(ArrivalAction::EventArrive)
            .chain((0..msg_count).map(ArrivalAction::MsgArrive))
            .collect();
        rng.shuffle(&mut actions);

        // Schedule readings vanishing from the live transcript (and sometimes reappearing later)
        // strictly after their initial arrival.
        for idx in 0..event_count {
            if rng.range(3) == 0
                && let Some(arrive_pos) = actions
                    .iter()
                    .position(|a| matches!(a, ArrivalAction::EventArrive(i) if *i == idx))
            {
                let span = actions.len().saturating_sub(arrive_pos);
                let vanish_at = arrive_pos + 1 + rng.range(span.max(1));
                let vanish_at = vanish_at.min(actions.len());
                actions.insert(vanish_at, ArrivalAction::EventVanish(idx));
                if rng.range(2) == 0 {
                    let after = actions.len().saturating_sub(vanish_at);
                    let reappear_at = (vanish_at + 1 + rng.range(after.max(1))).min(actions.len());
                    actions.insert(reappear_at, ArrivalAction::EventReappear(idx));
                }
            }
        }

        let detach_all = seed.is_multiple_of(24);
        for t in 0..thread_count {
            if detach_all || rng.range(3) == 0 {
                let detach_at = 1 + rng.range(actions.len());
                actions.insert(detach_at, ArrivalAction::ThreadDetach(t));
                if rng.range(2) == 0 {
                    let reattach_at =
                        detach_at + 1 + rng.range(actions.len().saturating_sub(detach_at));
                    actions.insert(reattach_at, ArrivalAction::ThreadReattach(t));
                }
            }
        }
        actions
    }

    fn assert_raw_merge_preserves_t3_verdict(
        before: Option<&Claim>,
        after: &Claim,
        ev: &NormalizedEvent,
        seed: usize,
    ) {
        assert!(!is_t3_verdict(&ev.author_basis));
        if is_t3_verdict(&after.author.basis) {
            let prev = before.unwrap_or_else(|| {
                panic!(
                    "seed {seed}: raw event {} fabricated T3 verdict {:?}",
                    ev.dedupe_key, after.author
                )
            });
            assert_eq!(
                (&after.author, &after.t3_quoted_spans),
                (&prev.author, &prev.t3_quoted_spans),
                "seed {seed}: raw event {} altered carried-over T3 verdict",
                ev.dedupe_key
            );
        }
    }

    #[allow(clippy::too_many_lines)]
    fn run_random_seed(rng: &mut Rng, seed: usize, stats: &mut RandomStats) {
        let (msgs, base_events) = gen_random_case(rng, seed);
        if msgs.iter().any(|m| {
            m.text
                .as_deref()
                .is_some_and(|t| t.contains("<siltbed_memory>"))
        }) {
            stats.mem_recs += 1;
        }
        let unique_keys: HashSet<&str> =
            base_events.iter().map(|e| e.dedupe_key.as_str()).collect();
        if unique_keys.len() < base_events.len() {
            stats.dup_keys += 1;
        }
        stats.version_and_cid_changed += count_version_and_cid_changes(&base_events);
        stats.parser_upgraded_same_author_rule +=
            count_parser_upgrade_same_author_rule(&base_events);

        // Partition T3 records across 1..=3 logical threads so whole threads can move out
        // of the session (and optionally come back later).
        let thread_count = 1 + rng.range(3);
        let msg_thread: Vec<usize> = (0..msgs.len()).map(|_| rng.range(thread_count)).collect();
        let actions = build_arrival_actions(rng, seed, base_events.len(), msgs.len(), thread_count);

        let mut ev_ever_arrived = vec![false; base_events.len()];
        let mut ev_present = vec![false; base_events.len()];
        let mut msg_arrived = vec![false; msgs.len()];
        let mut thread_attached = vec![true; thread_count];
        let mut prev_active = vec![false; msgs.len()];
        let mut sim_store = SimStore::default();
        let mut step = 0usize;
        while step < actions.len() {
            let take = 1 + rng.range((actions.len() - step).min(3));
            for &action in &actions[step..step + take] {
                match action {
                    ArrivalAction::EventArrive(idx) => {
                        ev_ever_arrived[idx] = true;
                        ev_present[idx] = true;
                        let ev = &base_events[idx];
                        let prev = sim_store.0.get(&ev.dedupe_key).cloned();
                        let _ = sim_store.merge_batch(&base_events[idx..=idx]);
                        assert_raw_merge_preserves_t3_verdict(
                            prev.as_ref(),
                            &sim_store.0[&ev.dedupe_key],
                            ev,
                            seed,
                        );
                    }
                    ArrivalAction::EventVanish(idx) => {
                        ev_present[idx] = false;
                    }
                    ArrivalAction::EventReappear(idx) => {
                        ev_present[idx] = true;
                        let ev = &base_events[idx];
                        let prev = sim_store.0.get(&ev.dedupe_key).cloned();
                        let _ = sim_store.merge_batch(&base_events[idx..=idx]);
                        assert_raw_merge_preserves_t3_verdict(
                            prev.as_ref(),
                            &sim_store.0[&ev.dedupe_key],
                            ev,
                            seed,
                        );
                        stats.event_reappeared += 1;
                    }
                    ArrivalAction::MsgArrive(idx) => msg_arrived[idx] = true,
                    ArrivalAction::ThreadDetach(t) => thread_attached[t] = false,
                    ArrivalAction::ThreadReattach(t) => thread_attached[t] = true,
                }
            }
            step += take;

            let cur_active: Vec<bool> = (0..msgs.len())
                .map(|i| msg_arrived[i] && thread_attached[msg_thread[i]])
                .collect();
            let had_removal = prev_active
                .iter()
                .zip(&cur_active)
                .any(|(&was, &now)| was && !now);

            let (p_gone, h_gone) =
                count_vanished_pair_patterns(&base_events, &ev_ever_arrived, &ev_present);
            stats.pending_vanished_human_left += p_gone;
            stats.human_vanished_pending_left += h_gone;

            let cur_raw = only(&base_events, &ev_present);
            let cur_msgs = only(&msgs, &cur_active);
            let mut cur_ev = cur_raw.clone();
            attribute_and_verify_ref(&mut cur_ev, &cur_msgs);
            let before = sim_store.clone();
            let judged = sim_store.merge_batch(&cur_ev);
            sim_store.finish_attribution(&judged);
            assert_store_one_to_one_human(&sim_store, &cur_raw, &cur_msgs);

            for (key, Claim { author: old, .. }) in &before.0 {
                let new_author = sim_store.author(key);
                let is_human = new_author.kind == AuthorKind::Human;
                if old.kind == AuthorKind::Human && !is_human {
                    stats.down += 1;
                    if is_t3_verdict(&old.basis) && new_author.basis == "t3_unmatched" {
                        stats.human_to_unmatched += 1;
                    }
                    if had_removal && is_t3_verdict(&old.basis) {
                        stats.revoked_by_detach += 1;
                    }
                }
                if old.basis == "t3_ambiguous" && is_human {
                    stats.up += 1;
                }
            }
            prev_active = cur_active;
        }

        // The same raw readings arrive in the same order, and T3 Code is consulted and finalized
        // once at the end with the final live readings and active record set.
        let final_raw = only(&base_events, &ev_present);
        let final_msgs = only(&msgs, &prev_active);
        let mut one_shot_store = SimStore::default();
        for &action in &actions {
            if let ArrivalAction::EventArrive(idx) | ArrivalAction::EventReappear(idx) = action {
                let _ = one_shot_store.merge_batch(&base_events[idx..=idx]);
            }
        }
        let mut one_shot_ev = final_raw.clone();
        attribute_and_verify_ref(&mut one_shot_ev, &final_msgs);
        let one_shot_judged = one_shot_store.merge_batch(&one_shot_ev);
        one_shot_store.finish_attribution(&one_shot_judged);
        assert_store_one_to_one_human(&one_shot_store, &final_raw, &final_msgs);
        assert_eq!(
            sim_store, one_shot_store,
            "seed {seed}: gradual store diverged from one-shot"
        );

        for Claim { author: st, .. } in one_shot_store.0.values() {
            if st.kind == AuthorKind::Human {
                stats.human += 1;
            } else if st.basis == "t3_ambiguous" {
                stats.ambig += 1;
            } else if st.basis == "content_conflict" {
                stats.in_conflict += 1;
            }
        }
    }

    #[test]
    fn randomized_3200_seeds_gradual_sim_store_equals_one_shot_and_one_to_one() {
        let mut rng = Rng(0x5117_BED0_7304_2026);
        let mut s = RandomStats::default();
        for seed in 0..3_200 {
            run_random_seed(&mut rng, seed, &mut s);
        }
        assert!(
            s.human > 500
                && s.ambig > 500
                && s.down > 20
                && s.up > 20
                && s.dup_keys > 200
                && s.mem_recs > 200
                && s.in_conflict > 50
                && s.human_to_unmatched > 50
                && s.revoked_by_detach > 50
                && s.version_and_cid_changed > 200
                && s.pending_vanished_human_left > 50
                && s.human_vanished_pending_left > 50
                && s.parser_upgraded_same_author_rule > 200
                && s.event_reappeared > 500,
            "insufficient coverage: human={} ambig={} down={} up={} dup={} mem={} in_conflict={} human_to_unmatched={} revoked_by_detach={} version_and_cid_changed={} pending_vanished_human_left={} human_vanished_pending_left={} parser_upgraded_same_author_rule={} event_reappeared={}",
            s.human,
            s.ambig,
            s.down,
            s.up,
            s.dup_keys,
            s.mem_recs,
            s.in_conflict,
            s.human_to_unmatched,
            s.revoked_by_detach,
            s.version_and_cid_changed,
            s.pending_vanished_human_left,
            s.human_vanished_pending_left,
            s.parser_upgraded_same_author_rule,
            s.event_reappeared,
        );
    }

    #[test]
    #[ignore = "30k x 30k distinct prompts over 30 days release benchmark"]
    fn bench_30k_distinct_prompts_over_30_days_under_1s() {
        let count = 30_000_i64;
        let span_ms = 30_i64 * 86_400 * 1_000;
        let step = span_ms / count;
        let mut msgs = Vec::with_capacity(usize::try_from(count).unwrap());
        let mut events = Vec::with_capacity(usize::try_from(count).unwrap());
        for i in 0..count {
            let ts = 1_700_000_000_000 + i * step;
            let text = format!("distinct prompt payload number {i}");
            msgs.push(t3_msg(
                &format!("m-{i:05}"),
                "user",
                "web",
                false,
                &text,
                ts,
            ));
            events.push(user_event(&format!("k-{i:05}"), &text, Some(ts + 250)));
        }

        let started = Instant::now();
        attribute(&mut events, &msgs);
        let elapsed = started.elapsed();
        eprintln!("t3 30k x 30k distinct over 30 days: {elapsed:?}");
        assert!(elapsed < Duration::from_secs(1), "took {elapsed:?} (>= 1s)");
        assert!(events.iter().all(|e| e.author_kind == AuthorKind::Human));
    }

    #[test]
    #[ignore = "30k x 30k distinct prompts crammed in 2 minutes release benchmark"]
    fn bench_30k_distinct_prompts_in_two_minutes_under_1s() {
        let count = 30_000_i64;
        let base_ts = 1_700_000_000_000_i64;
        let mut msgs = Vec::with_capacity(usize::try_from(count).unwrap());
        let mut events = Vec::with_capacity(usize::try_from(count).unwrap());
        for i in 0..count {
            let ts = base_ts + i * 4; // 30,000 * 4 ms = 120,000 ms
            let text = format!("distinct crowded prompt payload number {i}");
            msgs.push(t3_msg(
                &format!("m-{i:05}"),
                "user",
                "web",
                false,
                &text,
                ts,
            ));
            events.push(user_event(&format!("k-{i:05}"), &text, Some(ts)));
        }

        let started = Instant::now();
        attribute(&mut events, &msgs);
        let elapsed = started.elapsed();
        eprintln!("t3 30k x 30k distinct in 2 minutes: {elapsed:?}");
        assert!(elapsed < Duration::from_secs(1), "took {elapsed:?} (>= 1s)");
        assert!(events.iter().all(|e| e.author_basis == "t3_ambiguous"));
    }

    #[test]
    #[ignore = "30k x 30k duplicate message_id release benchmark"]
    fn bench_30k_duplicate_message_ids_under_200ms() {
        let count = 30_000_i64;
        let mut msgs = Vec::with_capacity(usize::try_from(count).unwrap());
        let mut events = Vec::with_capacity(usize::try_from(count).unwrap());
        for i in 0..count {
            msgs.push(t3_msg("dup-id", "user", "web", false, "hello", 0));
            let mut ev = user_event(&format!("k-{i:05}"), "hello", Some(i));
            ev.vendor_meta = json!({"client_id": "dup-id"});
            events.push(ev);
        }

        let started = Instant::now();
        attribute(&mut events, &msgs);
        let elapsed = started.elapsed();
        eprintln!("t3 30k x 30k duplicate message_id: {elapsed:?}");
        assert!(
            elapsed < Duration::from_millis(200),
            "took {elapsed:?} (>= 200ms)"
        );
        assert!(events.iter().all(|e| e.author_basis == "t3_ambiguous"));
    }
}
