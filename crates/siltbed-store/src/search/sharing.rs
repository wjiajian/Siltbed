//! How many other messages repeat what is about to be deleted (§3.10).

use std::collections::{BTreeSet, HashSet};

use aho_corasick::AhoCorasick;
use rusqlite::{Connection, params};
use serde_json::json;
use siltbed_core::quote::normalize_quote;
use siltbed_core::recall::{
    MAX_SHARING_TARGET_EVENTS, event_shares_deleted_text, is_deleted_text_eligible_for_sharing,
};

use super::project_group;
use crate::StoreError;
use crate::purge::{PurgeTarget, with_other_readings};
use crate::truth::{ReadSnapshotGuard, TruthStore};

/// Every event is searched for the start of each deleted text, and compared with the whole of it
/// only if it contains that.
const SEARCHED_CHARS: usize = 64;

/// Count the messages that would remain and contain the text of an event that `target` deletes.
/// A message that sessions read differently counts once.
///
/// `None` means that it was not counted, because there is too much to delete. This reads every
/// event: the index knows words, but not where in a longer word or chunk a text may start.
pub fn count_events_sharing_text(
    truth: &TruthStore,
    target: &PurgeTarget,
) -> Result<Option<usize>, StoreError> {
    let truth = truth.connection();
    let _snapshot = ReadSnapshotGuard::begin(truth)?;

    let deleted = deleted_events(truth, target)?;
    if deleted.len() > MAX_SHARING_TARGET_EVENTS {
        return Ok(None);
    }
    let texts = texts_of(truth, &deleted)?;
    if texts.is_empty() {
        return Ok(Some(0));
    }
    let starts = texts.iter().map(|text| start_of(text));
    let starts = AhoCorasick::new(starts).map_err(|_| StoreError::CorruptData {
        context: "sharing.starts",
    })?;

    let mut statement = truth.prepare("SELECT id, text, provider, dedupe_key FROM events")?;
    let mut rows = statement.query([])?;
    let mut sharing: HashSet<(String, String)> = HashSet::new();
    while let Some(row) = rows.next()? {
        if deleted.contains(&row.get::<_, String>(0)?) {
            continue;
        }
        let event = normalize_quote(&row.get::<_, String>(1)?);
        let mut compared = HashSet::new();
        let shares = starts.find_overlapping_iter(&event).any(|start| {
            let number = start.pattern().as_usize();
            compared.insert(number)
                && texts
                    .get(number)
                    .is_some_and(|text| event_shares_deleted_text(text, &event))
        });
        if shares {
            sharing.insert((row.get(2)?, row.get(3)?));
        }
    }
    Ok(Some(sharing.len()))
}

/// The distinct texts of `events` that are long enough to be looked for.
fn texts_of(truth: &Connection, events: &BTreeSet<String>) -> Result<Vec<String>, StoreError> {
    let mut statement = truth.prepare_cached("SELECT text FROM events WHERE id = ?1")?;
    let mut texts = BTreeSet::new();
    for id in events {
        let text: String = statement.query_row([id], |row| row.get(0))?;
        let text = normalize_quote(&text);
        if is_deleted_text_eligible_for_sharing(&text) {
            texts.insert(text);
        }
    }
    Ok(texts.into_iter().collect())
}

fn start_of(text: &str) -> &str {
    let end = text.char_indices().nth(SEARCHED_CHARS);
    end.map_or(text, |(end, _)| &text[..end])
}

/// The events that `target` deletes. Reading stops when there are too many.
fn deleted_events(
    truth: &Connection,
    target: &PurgeTarget,
) -> Result<BTreeSet<String>, StoreError> {
    let (sql, id) = match target {
        PurgeTarget::Memory(_) => return Ok(BTreeSet::new()),
        PurgeTarget::Event(id) => (
            "SELECT id FROM events WHERE id = ?1 LIMIT ?2",
            id.to_string(),
        ),
        PurgeTarget::Session(id) => (
            "SELECT event_id FROM session_events WHERE session_id = ?1 LIMIT ?2",
            id.to_string(),
        ),
        PurgeTarget::Project(id) => (
            "SELECT DISTINCT event_id FROM session_events
             WHERE session_id IN (
                 SELECT id FROM sessions
                 WHERE project_id IN (SELECT value FROM json_each(?1)))
             LIMIT ?2",
            json!(project_group(truth, id)?).to_string(),
        ),
    };
    let mut statement = truth.prepare_cached(sql)?;
    let ids = statement.query_map(params![id, MAX_SHARING_TARGET_EVENTS + 1], |row| row.get(0))?;
    let ids: BTreeSet<String> = ids.collect::<Result<_, _>>()?;
    with_other_readings(truth, &ids, MAX_SHARING_TARGET_EVENTS)
}
