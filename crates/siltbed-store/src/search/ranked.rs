//! Search by words (§3.6).
//!
//! All results and their order depend only on the request and the two databases, never on the page
//! asked for. Otherwise pages could repeat some results and leave out others.

use std::collections::btree_map::{BTreeMap, Entry};
use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::rc::Rc;

use rusqlite::{Connection, OptionalExtension, Row, named_params, params};
use siltbed_core::lexical::{FtsQuery, QueryTerm, build_fts_query, match_any, tokenize};
use siltbed_core::model::MatchQuality;
use siltbed_core::recall::{
    DocTokenSets, FTS_MAX_ROWS, FTS_MIN_RESULTS, RARE_TERMS_MIN_RESULTS, RecallCursorPosition,
    canonical_score, classify_match_quality, common_term_df_threshold, compare_search_key,
    compute_coverage, compute_hybrid_score, compute_idf, normalize_bm25,
};

use super::{Found, Page, RecallHit, Search};
use crate::StoreError;

macro_rules! by_word_sql {
    ($layer:literal) => {
        concat!(
            "SELECT docs_fts.rowid, docs_fts.rank, d.entity_id, d.version_id, d.char_start,
                    d.char_end
             FROM docs_fts
             JOIN docs d ON d.docid = docs_fts.rowid
             WHERE docs_fts MATCH :expression AND ",
            $layer,
            // What the index does not know for certain passes, and the truth store decides.
            " AND (:projects IS NULL OR d.project_id IS NULL
                   OR d.project_id IN (SELECT value FROM json_each(:projects)))
              AND d.occurred_at BETWEEN :from AND :to
             ORDER BY docs_fts.rank, docs_fts.rowid
             LIMIT :limit"
        )
    };
}

// The sign of a row ID tells the layers apart, so each search reads only its own.
pub(crate) const MEMORIES_BY_WORD_SQL: &str = by_word_sql!("docs_fts.rowid < 0");
pub(crate) const EVENTS_BY_WORD_SQL: &str = by_word_sql!("docs_fts.rowid > 0");

pub(super) fn create_vocabulary_table(index: &Connection) -> Result<(), StoreError> {
    index.execute_batch(
        "CREATE VIRTUAL TABLE IF NOT EXISTS temp.vocabulary USING fts5vocab(main, docs_fts, col);",
    )?;
    Ok(())
}

/// How many documents there are, and how many of them contain a term.
pub(super) struct Frequencies {
    docs: u64,
    by_term: HashMap<QueryTerm, u64>,
}

impl Frequencies {
    pub(super) fn read<'t>(
        index: &Connection,
        terms: impl IntoIterator<Item = &'t QueryTerm>,
    ) -> Result<Self, StoreError> {
        let docs = index.query_row("SELECT COUNT(*) FROM docs", [], |row| row.get(0))?;
        let mut statement =
            index.prepare_cached("SELECT doc FROM temp.vocabulary WHERE term = ?1 AND col = ?2")?;
        let mut by_term = HashMap::new();
        for term in terms {
            if !by_term.contains_key(term) {
                let count: Option<u64> = statement
                    .query_row(params![term.term, term.column.as_str()], |row| row.get(0))
                    .optional()?;
                by_term.insert(term.clone(), count.unwrap_or(0));
            }
        }
        Ok(Self { docs, by_term })
    }

    fn of(&self, term: &QueryTerm) -> u64 {
        self.by_term.get(term).copied().unwrap_or(0)
    }

    /// The rarer a term, the more it says about a document.
    pub(super) fn weight(&self, term: &QueryTerm) -> f64 {
        compute_idf(self.docs, self.of(term))
    }

    fn is_common(&self, term: &QueryTerm) -> bool {
        self.of(term) >= common_term_df_threshold(self.docs)
    }

    /// All terms of `queries`, starting with those of the greatest weight.
    fn by_weight(&self, queries: &[FtsQuery]) -> Vec<QueryTerm> {
        let mut terms: Vec<QueryTerm> = queries.iter().flat_map(|q| q.terms.clone()).collect();
        // Of two terms equally rare, the longer one is the better place to show.
        terms.sort_by(|a, b| {
            (self.of(a), b.term.len(), &a.term, a.column.as_str()).cmp(&(
                self.of(b),
                a.term.len(),
                &b.term,
                b.column.as_str(),
            ))
        });
        terms.dedup();
        terms
    }
}

/// A memory or an event together with the part of it that matches best.
struct Match {
    found: Rc<Found>,
    focus: Range<usize>,
    score: f64,
    coverage: f64,
}

impl Match {
    fn key(&self) -> (f64, i64, &str, bool) {
        let item = &self.found.item;
        (self.score, item.time(), item.id(), item.is_memory())
    }
}

pub(super) fn best_matches(
    search: &Search,
    cursor: Option<&RecallCursorPosition>,
) -> Result<(Page, MatchQuality), StoreError> {
    let (matches, quality, terms) = all_matches(search)?;
    let start = match cursor {
        Some(RecallCursorPosition::Search {
            score_bits,
            time,
            id,
            is_memory,
        }) => {
            let last = (f64::from_bits(*score_bits), *time, id.as_str(), *is_memory);
            matches.partition_point(|m| compare_search_key(m.key(), last).is_le())
        }
        _ => 0,
    };
    let end = matches.len().min(start + search.req.limit);
    let page = &matches[start..end];
    let next = page.last().filter(|_| end < matches.len()).map(|last| {
        let (score, time, id, is_memory) = last.key();
        RecallCursorPosition::Search {
            score_bits: canonical_score(score).to_bits(),
            time,
            id: id.to_string(),
            is_memory,
        }
    });
    let hits = page.iter().map(|m| RecallHit {
        item: m.found.to_hit(m.focus.clone(), &terms),
        score: m.score,
        coverage: m.coverage,
    });
    let hits = hits.collect();
    Ok((Page { hits, next }, quality))
}

/// Everything that matches, best first, how good the best of it is, and the terms looked for, by
/// weight. Poor matches count as none.
fn all_matches(search: &Search) -> Result<(Vec<Match>, MatchQuality, Vec<QueryTerm>), StoreError> {
    let queries: Vec<FtsQuery> = search
        .req
        .queries
        .iter()
        .filter_map(|query| build_fts_query(query))
        .collect();
    let frequencies = Frequencies::read(search.index, queries.iter().flat_map(|q| &q.terms))?;
    let terms = frequencies.by_weight(&queries);
    let mut matches = Matcher::new(search, &queries, frequencies).matches()?;
    let quality = classify_match_quality(matches.iter().map(|m| m.coverage).fold(0.0, f64::max));
    if quality == MatchQuality::None {
        matches.clear();
    }
    Ok((matches, quality, terms))
}

/// All results at once: the kind and ID of each, and the bits of its score and coverage.
#[cfg(test)]
pub(crate) fn whole_ranking(
    truth: &Connection,
    index: &Connection,
    req: &super::RecallRequest,
    now_ms: i64,
) -> (MatchQuality, Vec<(String, u64, u64)>) {
    create_vocabulary_table(index).unwrap();
    let search = Search::new(truth, index, req, now_ms).unwrap();
    let (matches, quality, _) = all_matches(&search).unwrap();
    let rows = matches.iter().map(|m| {
        let (score, _, id, is_memory) = m.key();
        let kind = if is_memory { "m" } else { "e" };
        (
            format!("{kind}:{id}"),
            canonical_score(score).to_bits(),
            canonical_score(m.coverage).to_bits(),
        )
    });
    (quality, rows.collect())
}

#[derive(Clone, Copy)]
enum Layer {
    Memories,
    Events,
}

/// What a row of the index stands for: a version of a memory, or a part of an event.
struct Doc {
    found: Rc<Found>,
    focus: Range<usize>,
    /// How much of each query the text contains.
    coverage: Vec<f64>,
}

struct Candidate {
    doc: Rc<Doc>,
    bm25: f64,
}

struct Matcher<'s> {
    search: &'s Search<'s>,
    queries: &'s [FtsQuery],
    frequencies: Frequencies,
    /// Documents by row ID, and events by ID. `None` if the request does not ask for them.
    docs: HashMap<i64, Option<Rc<Doc>>>,
    events: HashMap<String, Option<Rc<Found>>>,
    /// By ID and whether it is a memory.
    best: BTreeMap<(String, bool), Match>,
}

impl<'s> Matcher<'s> {
    fn new(search: &'s Search<'s>, queries: &'s [FtsQuery], frequencies: Frequencies) -> Self {
        Self {
            search,
            queries,
            frequencies,
            docs: HashMap::new(),
            events: HashMap::new(),
            best: BTreeMap::new(),
        }
    }

    fn matches(mut self) -> Result<Vec<Match>, StoreError> {
        let mut layers = Vec::new();
        if self.search.wants_events() {
            layers.push(Layer::Events);
        }
        if self.search.wants_memories() {
            if self.search.req.include_human_only_states {
                self.scan_memories()?;
            } else {
                layers.push(Layer::Memories);
            }
        }
        for number in 0..self.queries.len() {
            let mut candidates = Vec::new();
            for layer in &layers {
                candidates.extend(self.candidates(number, *layer)?);
            }
            let highest = candidates.iter().map(|c| c.bm25).fold(0.0, f64::max);
            for Candidate { doc, bm25 } in candidates {
                let bm25 = normalize_bm25(bm25, highest);
                self.add(&doc, doc.coverage[number], bm25);
            }
        }
        let mut matches: Vec<Match> = self.best.into_values().collect();
        matches.sort_by(|a, b| compare_search_key(a.key(), b.key()));
        Ok(matches)
    }

    /// Look at every memory, because the index leaves out those that only people get to see.
    /// Without the index there is no BM25, and the coverage takes its place.
    fn scan_memories(&mut self) -> Result<(), StoreError> {
        for memory in self.search.memories(None)? {
            let chars = memory.chars();
            let doc = self.doc(Rc::new(memory), chars);
            let coverage = doc.coverage.iter().copied().fold(0.0, f64::max);
            if coverage > 0.0 {
                self.add(&doc, coverage, coverage);
            }
        }
        Ok(())
    }

    fn add(&mut self, doc: &Doc, coverage: f64, bm25: f64) {
        let item = &doc.found.item;
        let score = compute_hybrid_score(coverage, bm25, item.trust_tier());
        let new = Match {
            found: Rc::clone(&doc.found),
            focus: doc.focus.clone(),
            score,
            coverage,
        };
        match self.best.entry((item.id().to_string(), item.is_memory())) {
            Entry::Vacant(entry) => {
                entry.insert(new);
            }
            Entry::Occupied(mut entry) => {
                let coverage = coverage.max(entry.get().coverage);
                if score > entry.get().score {
                    entry.insert(new);
                }
                entry.get_mut().coverage = coverage;
            }
        }
    }

    /// The documents of one layer that match a query.
    fn candidates(&mut self, number: usize, layer: Layer) -> Result<Vec<Candidate>, StoreError> {
        let query = &self.queries[number];
        // Looking up a word that is everywhere takes long and tells little.
        let rare: Vec<&QueryTerm> = query
            .terms
            .iter()
            .filter(|term| !self.frequencies.is_common(term))
            .collect();
        if !rare.is_empty() && rare.len() < query.terms.len() {
            let (candidates, results) = self.look_up(number, &match_any(rare), layer)?;
            if results >= RARE_TERMS_MIN_RESULTS {
                return Ok(candidates);
            }
        }
        let (candidates, _) = self.look_up(number, &query.expression, layer)?;
        Ok(candidates)
    }

    /// Read the index until there are enough results. Several documents may belong to one result.
    fn look_up(
        &mut self,
        number: usize,
        expression: &str,
        layer: Layer,
    ) -> Result<(Vec<Candidate>, usize), StoreError> {
        let search = self.search;
        let (from, to) = search.time_range();
        let mut statement = search.index.prepare_cached(match layer {
            Layer::Memories => MEMORIES_BY_WORD_SQL,
            Layer::Events => EVENTS_BY_WORD_SQL,
        })?;
        let mut rows = statement.query(named_params! {
            ":expression": expression,
            ":projects": search.projects,
            ":from": from,
            ":to": to,
            ":limit": FTS_MAX_ROWS,
        })?;
        let mut candidates = Vec::new();
        let mut results = HashSet::new();
        while results.len() < FTS_MIN_RESULTS
            && let Some(row) = rows.next()?
        {
            if let Some(doc) = self.load(row, layer)?
                && doc.coverage[number] > 0.0
            {
                results.insert(doc.found.item.id().to_string());
                // SQLite ranks from the most negative number up.
                let bm25 = -row.get::<_, f64>("rank")?;
                candidates.push(Candidate { doc, bm25 });
            }
        }
        Ok((candidates, results.len()))
    }

    /// Read from the truth store what a row of the index stands for.
    fn load(&mut self, row: &Row, layer: Layer) -> Result<Option<Rc<Doc>>, StoreError> {
        let row_id: i64 = row.get("rowid")?;
        if let Some(doc) = self.docs.get(&row_id) {
            return Ok(doc.clone());
        }
        let loaded = match layer {
            Layer::Memories => {
                let version_id: String = row.get("version_id")?;
                let memory = self.search.memories(Some(&version_id))?.pop();
                memory.map(|memory| {
                    let chars = memory.chars();
                    (Rc::new(memory), chars)
                })
            }
            Layer::Events => {
                let start: usize = row.get("char_start")?;
                let end: usize = row.get("char_end")?;
                self.event(row.get("entity_id")?)?
                    .map(|event| (event, start..end))
            }
        };
        let doc = loaded.map(|(found, focus)| Rc::new(self.doc(found, focus)));
        self.docs.insert(row_id, doc.clone());
        Ok(doc)
    }

    fn event(&mut self, id: String) -> Result<Option<Rc<Found>>, StoreError> {
        if let Some(event) = self.events.get(&id) {
            return Ok(event.clone());
        }
        let found = self
            .search
            .events(i64::MAX, "AND e.id = :id", named_params! {":id": id})?;
        let event = found.into_iter().next().map(Rc::new);
        self.events.insert(id, event.clone());
        Ok(event)
    }

    fn doc(&self, found: Rc<Found>, focus: Range<usize>) -> Doc {
        // The text may have changed since the index was written, and be shorter now.
        let part: String = found
            .text
            .chars()
            .skip(focus.start)
            .take(focus.len())
            .collect();
        let tokens = tokenize(&part);
        let words = DocTokenSets::from_tokenized(&tokens);
        let coverage = self
            .queries
            .iter()
            .map(|query| {
                compute_coverage(&query.terms, &words, &|term| self.frequencies.weight(term))
            })
            .collect();
        Doc {
            found,
            focus,
            coverage,
        }
    }
}
