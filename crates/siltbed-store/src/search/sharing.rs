//! How many other events repeat what is about to be deleted (§3.10).

use std::collections::{BTreeSet, HashSet};

use rusqlite::{Connection, OptionalExtension, params};
use serde_json::json;
use siltbed_core::lexical::{QueryTerm, build_fts_query, match_all};
use siltbed_core::quote::normalize_quote;
use siltbed_core::recall::{
    MAX_SHARING_TARGET_EVENTS, event_shares_deleted_text, extract_required_sharing_terms,
    is_deleted_text_eligible_for_sharing,
};

use super::project_group;
use super::ranked::{Frequencies, create_vocabulary_table};
use crate::StoreError;
use crate::index::{IndexStore, read_truth_max_change_seq};
use crate::purge::PurgeTarget;
use crate::truth::{ReadSnapshotGuard, TruthStore};

/// Only the start of a text is looked up. It is shorter than the overlap of two chunks, so one
/// chunk of every event that repeats the text contains all of it.
const LOOKED_UP_CHARS: usize = 100;
const MAX_LOOKED_UP_TERMS: usize = 8;

/// Count the events that would remain and contain the text of an event that `target` deletes.
///
/// `None` means that it was not counted: there is too much to delete, or the index is behind.
pub fn count_events_sharing_text(
    truth: &TruthStore,
    index: &IndexStore,
    target: &PurgeTarget,
) -> Result<Option<usize>, StoreError> {
    create_vocabulary_table(index.connection())?;
    let _truth_snapshot = ReadSnapshotGuard::begin(truth.connection())?;
    index.verify_matches_truth_identity(truth)?;
    let _index_snapshot = ReadSnapshotGuard::begin(index.connection())?;

    if index.applied_seq()? != read_truth_max_change_seq(truth.connection())? {
        return Ok(None);
    }
    let deleted = deleted_events(truth.connection(), target)?;
    if deleted.len() > MAX_SHARING_TARGET_EVENTS {
        return Ok(None);
    }

    let mut candidates = index.connection().prepare_cached(
        "SELECT DISTINCT d.entity_id
         FROM docs_fts
         JOIN docs d ON d.docid = docs_fts.rowid
         WHERE docs_fts MATCH ?1 AND docs_fts.rowid > 0",
    )?;
    let mut sharing = HashSet::new();
    for id in &deleted {
        let Some(text) = event_text(truth.connection(), id)? else {
            continue;
        };
        if !is_deleted_text_eligible_for_sharing(&text) {
            continue;
        }
        let Some(expression) = expression_for(index.connection(), &text)? else {
            continue;
        };
        let mut rows = candidates.query(params![expression])?;
        while let Some(row) = rows.next()? {
            let other: String = row.get(0)?;
            if !deleted.contains(&other)
                && !sharing.contains(&other)
                && event_text(truth.connection(), &other)?
                    .is_some_and(|other| event_shares_deleted_text(&text, &other))
            {
                sharing.insert(other);
            }
        }
    }
    Ok(Some(sharing.len()))
}

/// Finds every event that contains `text`, and few others.
fn expression_for(index: &Connection, text: &str) -> Result<Option<String>, StoreError> {
    let end = text.char_indices().nth(LOOKED_UP_CHARS);
    let start = end.map_or(text, |(end, _)| &text[..end]);
    let mut terms: Vec<QueryTerm> = extract_required_sharing_terms(start);
    if terms.is_empty() {
        return Ok(build_fts_query(start).map(|query| query.expression));
    }
    let frequencies = Frequencies::read(index, &terms)?;
    terms.sort_by(|a, b| frequencies.weight(b).total_cmp(&frequencies.weight(a)));
    terms.truncate(MAX_LOOKED_UP_TERMS);
    Ok(Some(match_all(&terms)))
}

fn event_text(truth: &Connection, id: &str) -> Result<Option<String>, StoreError> {
    let mut statement = truth.prepare_cached("SELECT text FROM events WHERE id = ?1")?;
    let text: Option<String> = statement.query_row([id], |row| row.get(0)).optional()?;
    Ok(text.map(|text| normalize_quote(&text)))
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
    Ok(ids.collect::<Result<_, _>>()?)
}
