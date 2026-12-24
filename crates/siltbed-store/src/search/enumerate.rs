//! Listing the latest memories and events without a query (§3.6).

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::ops::ControlFlow;

use rusqlite::named_params;
use siltbed_core::recall::{MAX_SNIPPET_CHARS, RecallCursorPosition, compare_enum_key};

use super::{
    EventsQuery, MessageKey, Page, RecallHit, RecallHitItem, Search, Summary, WHOLE_TEXT,
    hit_item_id, hit_item_is_memory, hit_item_time, memory_hit_summary, message_of,
};
use crate::StoreError;

/// Reads along `ix_events_time`, and so can stop as soon as there are enough.
pub(super) const LATEST_FIRST: EventsQuery = EventsQuery {
    columns: "e.id, e.provider, e.dedupe_key",
    condition: "
        AND (COALESCE(e.occurred_at, e.recorded_at) < :cursor_time OR e.id > :cursor_id)
        ORDER BY COALESCE(e.occurred_at, e.recorded_at) DESC, e.id",
};

/// The reading of a message that comes first in the same order.
pub(super) const FIRST_READING: EventsQuery = EventsQuery {
    columns: "e.id",
    condition: "
        AND e.provider = :provider AND e.dedupe_key = :dedupe_key
        ORDER BY COALESCE(e.occurred_at, e.recorded_at) DESC, e.id
        LIMIT 1",
};

pub(super) fn latest(
    search: &Search,
    cursor: Option<&RecallCursorPosition>,
) -> Result<Page, StoreError> {
    let cursor = match cursor {
        Some(RecallCursorPosition::Enum {
            time,
            id,
            is_memory,
        }) => Some((*time, id.as_str(), *is_memory)),
        _ => None,
    };
    let limit = search.req.limit;

    let mut found = Vec::new();
    if search.wants_memories() {
        found = latest_memories(search, cursor, limit + 1)?;
    }
    if search.wants_events() {
        found.extend(latest_events(search, cursor, limit + 1)?);
        found.sort_by(|a, b| compare_enum_key(item_key(a), item_key(b)));
    }

    let has_more = found.len() > limit;
    found.truncate(limit);
    let next = found.last().filter(|_| has_more).map(|last| {
        let (time, id, is_memory) = item_key(last);
        RecallCursorPosition::Enum {
            time,
            id: id.to_string(),
            is_memory,
        }
    });
    let hits = found.into_iter().map(|item| RecallHit {
        item,
        score: 0.0,
        coverage: 0.0,
    });
    Ok(Page {
        hits: hits.collect(),
        next,
    })
}

/// Up to `limit` memories after `cursor`, whose latest version stands for each.
fn latest_memories(
    search: &Search,
    cursor: Option<(i64, &str, bool)>,
    limit: usize,
) -> Result<Vec<RecallHitItem>, StoreError> {
    // Only the page is kept in memory, not every memory there is.
    let mut latest: HashMap<String, Summary> = HashMap::new();
    search.for_each_memory(|memory, _| {
        let id = memory.memory_id.as_str();
        if latest
            .get(id)
            .is_none_or(|known| known.time < memory.recorded_at)
        {
            latest.insert(id.to_string(), memory_hit_summary(&memory));
        }
    })?;
    let mut latest: Vec<Summary> = latest
        .into_values()
        .filter(|memory| cursor.is_none_or(|cursor| compare_enum_key(key(memory), cursor).is_gt()))
        .collect();
    latest.sort_by(|a, b| compare_enum_key(key(a), key(b)));
    latest.truncate(limit);
    let page = latest
        .iter()
        .map(|memory| search.read_again(memory, &WHOLE_TEXT, &|_, _| None));
    page.collect()
}

/// Up to `limit` events after `cursor`. A message that was read in several ways is listed once, as
/// whichever of them comes first, even if that was on an earlier page.
fn latest_events(
    search: &Search,
    cursor: Option<(i64, &str, bool)>,
    limit: usize,
) -> Result<Vec<RecallHitItem>, StoreError> {
    // One character more than fits tells whether the last word is complete.
    let beginning = 0..MAX_SNIPPET_CHARS + 1;
    let (cursor_time, cursor_id) = cursor.map_or((i64::MAX, ""), |(time, id, _)| (time, id));
    let after_cursor = named_params! { ":cursor_time": cursor_time, ":cursor_id": cursor_id };

    let mut first_readings = HashMap::new();
    let mut page = Vec::new();
    search.for_each_event(&LATEST_FIRST, cursor_time, after_cursor, |row| {
        let first = match first_readings.entry(message_of(row)?) {
            Entry::Occupied(known) => known.into_mut(),
            Entry::Vacant(new) => {
                let first = first_reading(search, new.key())?;
                new.insert(first)
            }
        };
        let id: String = row.get("id")?;
        if first.as_ref() == Some(&id) {
            page.extend(search.event(&id, |row| search.read_event(row, &beginning, &|_, _| None))?);
        }
        Ok(if page.len() < limit {
            ControlFlow::Continue(())
        } else {
            ControlFlow::Break(())
        })
    })?;
    Ok(page)
}

/// The event that a message is listed as, unless it is left out.
fn first_reading(search: &Search, message: &MessageKey) -> Result<Option<String>, StoreError> {
    if search.is_excluded(message)? {
        return Ok(None);
    }
    let mut first = None;
    let message = named_params! {
        ":provider": message.provider,
        ":dedupe_key": message.dedupe_key,
    };
    search.for_each_event(&FIRST_READING, i64::MAX, message, |row| {
        first = Some(row.get("id")?);
        Ok(ControlFlow::Break(()))
    })?;
    Ok(first)
}

fn key(memory: &Summary) -> (i64, &str, bool) {
    (memory.time, &memory.id, memory.is_memory())
}

fn item_key(item: &RecallHitItem) -> (i64, &str, bool) {
    (
        hit_item_time(item),
        hit_item_id(item),
        hit_item_is_memory(item),
    )
}
