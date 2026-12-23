//! Listing the latest memories and events without a query (§3.6).

use std::collections::HashSet;

use rusqlite::named_params;
use siltbed_core::recall::{RecallCursorPosition, compare_enum_key};

use super::{Found, Page, RecallHit, RecallHitItem, Search};
use crate::StoreError;

/// Reads along `ix_events_time`, and so stops as soon as there are enough.
const LATEST_FIRST: &str = "
  AND (COALESCE(e.occurred_at, e.recorded_at) < :cursor_time OR e.id > :cursor_id)
ORDER BY COALESCE(e.occurred_at, e.recorded_at) DESC, e.id
LIMIT :limit
";

#[cfg(test)]
pub(crate) fn latest_events_sql() -> String {
    format!("{}{LATEST_FIRST}", super::EVENTS_SQL)
}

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
        found = search.memories(None)?;
        found.sort_by(|a, b| compare_enum_key(key(&a.item), key(&b.item)));
        // The latest version stands for the memory.
        let mut seen = HashSet::new();
        found.retain(|memory| {
            seen.insert(memory.item.id().to_string())
                && cursor.is_none_or(|c| compare_enum_key(key(&memory.item), c).is_gt())
        });
        found.truncate(limit + 1);
    }
    if search.wants_events() {
        let (cursor_time, cursor_id) = cursor.map_or((i64::MAX, ""), |(time, id, _)| (time, id));
        found.extend(search.events(
            cursor_time,
            LATEST_FIRST,
            named_params! {
                ":cursor_time": cursor_time,
                ":cursor_id": cursor_id,
                ":limit": limit + 1,
            },
        )?);
        found.sort_by(|a, b| compare_enum_key(key(&a.item), key(&b.item)));
    }

    let has_more = found.len() > limit;
    found.truncate(limit);
    let next = found.last().filter(|_| has_more).map(|last| {
        let (time, id, is_memory) = key(&last.item);
        RecallCursorPosition::Enum {
            time,
            id: id.to_string(),
            is_memory,
        }
    });
    let hits = found.iter().map(|found: &Found| RecallHit {
        item: found.to_hit(found.chars(), &[]),
        score: 0.0,
        coverage: 0.0,
    });
    Ok(Page {
        hits: hits.collect(),
        next,
    })
}

fn key(item: &RecallHitItem) -> (i64, &str, bool) {
    (item.time(), item.id(), item.is_memory())
}
