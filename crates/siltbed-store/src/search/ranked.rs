//! Search by words (§3.6).
//!
//! All results and their order depend only on the request and the two databases, never on the page
//! asked for. Otherwise pages could repeat some results and leave out others.

use std::cmp::Reverse;
use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::rc::Rc;

use rusqlite::{Connection, OptionalExtension, Row, named_params, params};
use siltbed_core::lexical::{
    FtsColumn, FtsQuery, QueryTerm, Token, build_fts_query, match_any, tokenize,
    tokenize_part_in_bounds,
};
use siltbed_core::model::MatchQuality;
use siltbed_core::recall::{
    DocTokenSet, FTS_MAX_ROWS, FTS_MIN_RESULTS, MIN_HIT_COVERAGE, RARE_TERMS_MIN_RESULTS,
    RecallCursorPosition, SEMANTIC_MAX_CANDIDATES, canonical_score, classify_match_quality,
    common_term_df_threshold, compare_search_key, compute_coverage, compute_hybrid_score,
    compute_idf, compute_rrf_score, normalize_bm25,
};

use super::{
    EventText, Page, RecallHit, ResultKey, Search, Summary, WHOLE_TEXT, memory_hit_summary,
    read_event_text,
};
use crate::StoreError;
use crate::vectors::{VectorEntity, VectorHit};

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

/// Point lookup in `docs` by its unique key with the same coarse project/time filter as FTS (§4.6).
const DOC_BY_KEY_SQL: &str = "
SELECT docid, char_start, char_end
FROM docs
WHERE entity = :entity
  AND entity_id = :entity_id
  AND version_id = :version_id
  AND chunk_no = :chunk_no
  AND (:projects IS NULL OR project_id IS NULL
       OR project_id IN (SELECT value FROM json_each(:projects)))
  AND occurred_at BETWEEN :from AND :to
";

pub(super) fn create_vocabulary_table(index: &Connection) -> Result<(), StoreError> {
    index.execute_batch(
        "CREATE VIRTUAL TABLE IF NOT EXISTS temp.vocabulary USING fts5vocab(main, docs_fts, col);",
    )?;
    Ok(())
}

/// How many documents there are, and how many of them contain a term.
struct Frequencies {
    docs: u64,
    by_term: HashMap<QueryTerm, u64>,
}

impl Frequencies {
    fn read<'t>(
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
    fn weight(&self, term: &QueryTerm) -> f64 {
        compute_idf(self.docs, self.of(term))
    }

    fn is_common(&self, term: &QueryTerm) -> bool {
        self.of(term) >= common_term_df_threshold(self.docs)
    }

    /// Pre-index query term document frequencies for O(1) lookup inside [`best_place`].
    fn query_term_dfs<'q>(&self, query: &'q FtsQuery) -> HashMap<(FtsColumn, &'q str), u64> {
        query
            .terms
            .iter()
            .map(|term| ((term.column, term.term.as_str()), self.of(term)))
            .collect()
    }
}

/// Where a text first has the rarest of the terms that it shares with a query. Of two terms
/// equally rare, the longer one (measured in characters of the matched source span) says more.
fn best_place(
    source: &str,
    tokens: &[Token],
    query_terms: &HashMap<(FtsColumn, &str), u64>,
) -> Option<Range<usize>> {
    tokens
        .iter()
        .filter_map(|token| {
            let df = *query_terms.get(&(token.column, token.term.as_str()))?;
            Some((df, token))
        })
        .min_by_key(|&(df, token)| {
            let char_len = source
                .get(token.bytes.clone())
                .unwrap_or("")
                .chars()
                .count();
            (
                df,
                Reverse(char_len),
                token.term.as_str(),
                token.column.as_str(),
                token.bytes.start,
            )
        })
        .map(|(_, token)| token.bytes.clone())
}

/// A result, and which part of it matches which of the queries best.
struct Match {
    summary: Summary,
    focus: Range<usize>,
    /// Index into `Ranking::queries`, or `None` for a vector-only hit with no matching query terms.
    query: Option<usize>,
    score: f64,
    coverage: f64,
}

impl Match {
    fn key(&self) -> (f64, i64, &str, bool) {
        let Summary { time, id, .. } = &self.summary;
        (self.score, *time, id, self.summary.is_memory())
    }
}

/// Everything that matches, best first, how good the best of it is, and what was looked for.
struct Ranking {
    matches: Vec<Match>,
    quality: MatchQuality,
    queries: Vec<FtsQuery>,
    frequencies: Frequencies,
}

pub(super) fn best_matches(
    search: &Search,
    cursor: Option<&RecallCursorPosition>,
    semantic_hits: Option<&[VectorHit]>,
) -> Result<(Page, MatchQuality), StoreError> {
    let ranking = rank(search, semantic_hits)?;
    let matches = &ranking.matches;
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
    let query_term_maps: Vec<HashMap<(FtsColumn, &str), u64>> = ranking
        .queries
        .iter()
        .map(|query| ranking.frequencies.query_term_dfs(query))
        .collect();
    let hits = page.iter().map(|m| {
        let query_terms = m.query.and_then(|idx| query_term_maps.get(idx));
        let pick = |text: &str, bounds, part| {
            let query_terms = query_terms?;
            let tokens = tokenize_part_in_bounds(text, bounds, part);
            best_place(text, &tokens, query_terms)
        };
        Ok(RecallHit {
            item: search.read_again(&m.summary, &m.focus, &pick)?,
            score: m.score,
            coverage: m.coverage,
        })
    });
    let hits = hits.collect::<Result<_, StoreError>>()?;
    Ok((Page { hits, next }, ranking.quality))
}

/// Poor matches count as none.
fn rank(search: &Search, semantic_hits: Option<&[VectorHit]>) -> Result<Ranking, StoreError> {
    let mut queries = Vec::with_capacity(search.req.queries.len());
    let mut req_to_fts = Vec::with_capacity(search.req.queries.len());
    for raw in &search.req.queries {
        if let Some(q) = build_fts_query(raw) {
            req_to_fts.push(Some(queries.len()));
            queries.push(q);
        } else {
            req_to_fts.push(None);
        }
    }
    let frequencies = Frequencies::read(search.index, queries.iter().flat_map(|q| &q.terms))?;
    let mut matcher = Matcher::new(search, &queries, &frequencies);
    let mut hits = matcher.keyword_matches()?;
    let quality = classify_match_quality(hits.iter().map(|m| m.coverage).fold(0.0, f64::max));
    if quality == MatchQuality::None {
        hits.clear();
    }
    // Of the whole ranking, not of a page, so that pages neither repeat nor skip results.
    hits.retain(|m| m.coverage >= MIN_HIT_COVERAGE);

    if let Some(vec_hits) = semantic_hits
        && !hits.is_empty()
    {
        let semantic_candidates = matcher.semantic_candidates(vec_hits)?;
        merge_semantic_rrf(&mut hits, semantic_candidates, &req_to_fts);
    }

    Ok(Ranking {
        matches: hits,
        quality,
        queries,
        frequencies,
    })
}

/// Merge surviving semantic candidates into the final keyword ranking using RRF (§4.6).
fn merge_semantic_rrf(
    matches: &mut Vec<Match>,
    semantic_candidates: Vec<(Rc<Doc>, usize)>,
    req_to_fts: &[Option<usize>],
) {
    let mut semantic_rank_by_key: HashMap<ResultKey, usize> =
        HashMap::with_capacity(semantic_candidates.len());
    for (idx, (doc, _)) in semantic_candidates.iter().enumerate() {
        semantic_rank_by_key.insert(doc.summary.result.clone(), idx + 1);
    }

    let mut in_keyword: HashSet<ResultKey> = HashSet::with_capacity(matches.len());
    for (idx, m) in matches.iter_mut().enumerate() {
        let kw_rank = idx + 1;
        let sem_rank = semantic_rank_by_key.get(&m.summary.result).copied();
        in_keyword.insert(m.summary.result.clone());
        m.score = compute_rrf_score(Some(kw_rank), sem_rank);
    }

    for (idx, (doc, query_index)) in semantic_candidates.into_iter().enumerate() {
        if in_keyword.contains(&doc.summary.result) {
            continue;
        }
        let sem_rank = idx + 1;
        let coverage = doc.coverage.iter().copied().fold(0.0, f64::max);
        // Prefer the winning semantic query if it shares tokens with this chunk; otherwise use any
        // query that appears in the chunk, or `None` to excerpt from the start of the chunk.
        let preferred_fts = req_to_fts.get(query_index).copied().flatten();
        let query = preferred_fts
            .filter(|&qi| doc.coverage.get(qi).copied().unwrap_or(0.0) > 0.0)
            .or_else(|| {
                doc.coverage
                    .iter()
                    .copied()
                    .enumerate()
                    .rev()
                    .max_by(|(_, a), (_, b)| a.total_cmp(b))
                    .and_then(|(qi, cov)| (cov > 0.0).then_some(qi))
            });
        let score = compute_rrf_score(None, Some(sem_rank));
        matches.push(Match {
            summary: doc.summary.clone(),
            focus: doc.focus.clone(),
            query,
            score,
            coverage,
        });
    }

    matches.sort_by(|a, b| compare_search_key(a.key(), b.key()));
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
    let ranking = rank(&search, None).unwrap();
    let rows = ranking.matches.iter().map(|m| {
        let (score, _, id, is_memory) = m.key();
        let kind = if is_memory { "m" } else { "e" };
        (
            format!("{kind}:{id}"),
            canonical_score(score).to_bits(),
            canonical_score(m.coverage).to_bits(),
        )
    });
    (ranking.quality, rows.collect())
}

#[derive(Clone, Copy)]
enum Layer {
    Memories,
    Events,
}

/// What a row of the index stands for: a version of a memory, or a part of an event.
struct Doc {
    summary: Summary,
    focus: Range<usize>,
    /// How much of each query the text contains.
    coverage: Vec<f64>,
}

struct Candidate {
    doc: Rc<Doc>,
    bm25: f64,
}

/// The events read last, `None` for those that the request does not ask for. Several documents
/// tend to belong to the same event, but the texts of all of them may not fit into memory.
#[derive(Default)]
struct RecentEvents {
    by_id: HashMap<String, Option<Rc<EventText>>>,
    text_bytes: usize,
}

impl RecentEvents {
    const MAX_TEXT_BYTES: usize = 16 * 1024 * 1024;

    fn get_or_read(
        &mut self,
        id: &str,
        read: impl FnOnce() -> Result<Option<EventText>, StoreError>,
    ) -> Result<Option<Rc<EventText>>, StoreError> {
        if let Some(event) = self.by_id.get(id) {
            return Ok(event.clone());
        }
        let event = read()?.map(Rc::new);
        let text_bytes = event.as_ref().map_or(0, |event| event.text.len());
        if self.text_bytes + text_bytes > Self::MAX_TEXT_BYTES {
            *self = Self::default();
        }
        self.text_bytes += text_bytes;
        self.by_id.insert(id.to_string(), event.clone());
        Ok(event)
    }
}

struct Matcher<'s> {
    search: &'s Search<'s>,
    queries: &'s [FtsQuery],
    frequencies: &'s Frequencies,
    /// By row ID. `None` if the request does not ask for it.
    docs: HashMap<i64, Option<Rc<Doc>>>,
    events: RecentEvents,
    best: HashMap<ResultKey, Match>,
}

impl<'s> Matcher<'s> {
    fn new(search: &'s Search<'s>, queries: &'s [FtsQuery], frequencies: &'s Frequencies) -> Self {
        Self {
            search,
            queries,
            frequencies,
            docs: HashMap::new(),
            events: RecentEvents::default(),
            best: HashMap::new(),
        }
    }

    fn keyword_matches(&mut self) -> Result<Vec<Match>, StoreError> {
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
                self.add(&doc, number, bm25);
            }
        }
        let mut matches: Vec<Match> = std::mem::take(&mut self.best).into_values().collect();
        matches.sort_by(|a, b| compare_search_key(a.key(), b.key()));
        Ok(matches)
    }

    /// Re-hydrate up to [`SEMANTIC_MAX_CANDIDATES`] distinct surviving semantic candidates through
    /// `docs` coarse filtering and the exact same truth-store filters used by keyword search (§4.6).
    fn semantic_candidates(
        &mut self,
        hits: &[VectorHit],
    ) -> Result<Vec<(Rc<Doc>, usize)>, StoreError> {
        let (from, to) = self.search.time_range();
        let mut out = Vec::with_capacity(hits.len().min(SEMANTIC_MAX_CANDIDATES));
        let mut seen: HashSet<ResultKey> = HashSet::with_capacity(SEMANTIC_MAX_CANDIDATES);

        for hit in hits {
            if out.len() >= SEMANTIC_MAX_CANDIDATES {
                break;
            }
            let (entity_str, entity_id, layer) = match &hit.entity {
                VectorEntity::Memory(id) => {
                    if !self.search.wants_memories() {
                        continue;
                    }
                    ("memory", id.as_str(), Layer::Memories)
                }
                VectorEntity::Event(id) => {
                    if !self.search.wants_events() {
                        continue;
                    }
                    ("event", id.as_str(), Layer::Events)
                }
            };
            let Ok(chunk_no_i64) = i64::try_from(hit.chunk_no) else {
                continue;
            };
            let doc_row: Option<(i64, usize, usize)> = {
                let mut stmt = self.search.index.prepare_cached(DOC_BY_KEY_SQL)?;
                stmt.query_row(
                    named_params! {
                        ":entity": entity_str,
                        ":entity_id": entity_id,
                        ":version_id": hit.version_id,
                        ":chunk_no": chunk_no_i64,
                        ":projects": self.search.projects,
                        ":from": from,
                        ":to": to,
                    },
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .optional()?
            };
            let Some((row_id, char_start, char_end)) = doc_row else {
                continue;
            };
            let Some(doc) = self.load_by_key(
                row_id,
                layer,
                entity_id,
                &hit.version_id,
                char_start..char_end,
            )?
            else {
                continue;
            };
            if seen.insert(doc.summary.result.clone()) {
                out.push((doc, hit.query_index));
            }
        }
        Ok(out)
    }

    fn load_by_key(
        &mut self,
        row_id: i64,
        layer: Layer,
        entity_id: &str,
        version_id: &str,
        focus: Range<usize>,
    ) -> Result<Option<Rc<Doc>>, StoreError> {
        if let Some(doc) = self.docs.get(&row_id) {
            return Ok(doc.clone());
        }
        let doc = match layer {
            Layer::Memories => {
                let memory = self.search.memory(version_id)?;
                memory.and_then(|(memory, text)| {
                    (memory.memory_id.as_str() == entity_id).then(|| {
                        self.doc(memory_hit_summary(&memory), WHOLE_TEXT, &tokenize(&text))
                    })
                })
            }
            Layer::Events => {
                let event = self
                    .events
                    .get_or_read(entity_id, || self.search.event(entity_id, read_event_text))?;
                event.map(|event| {
                    let EventText { summary, text } = &*event;
                    let tokens = text.tokenize_part(&focus);
                    self.doc(summary.clone(), focus, &tokens)
                })
            }
        };
        let doc = doc.map(Rc::new);
        self.docs.insert(row_id, doc.clone());
        Ok(doc)
    }

    /// Look at every memory, because the index leaves out those that only people get to see.
    /// Without the index there is no BM25, and the coverage takes its place.
    fn scan_memories(&mut self) -> Result<(), StoreError> {
        let search = self.search;
        search.for_each_memory(|memory, text| {
            let doc = self.doc(memory_hit_summary(&memory), WHOLE_TEXT, &tokenize(&text));
            // The first of the queries that it matches best.
            let queries = doc.coverage.iter().copied().enumerate().rev();
            if let Some((query, coverage)) = queries.max_by(|(_, a), (_, b)| a.total_cmp(b))
                && coverage > 0.0
            {
                self.add(&doc, query, coverage);
            }
        })
    }

    /// Count a document that matches a query. A result is shown as the best of its documents.
    fn add(&mut self, doc: &Doc, query: usize, bm25: f64) {
        let query_coverage = doc.coverage.get(query).copied().unwrap_or(0.0);
        // Take the best coverage across all queries even if another query's candidate cap
        // dropped this document, while keeping score and focus tied to the winning query.
        let max_coverage = doc.coverage.iter().copied().fold(query_coverage, f64::max);
        let mut new = Match {
            summary: doc.summary.clone(),
            focus: doc.focus.clone(),
            query: Some(query),
            score: compute_hybrid_score(query_coverage, bm25, doc.summary.trust_tier),
            coverage: max_coverage,
        };
        match self.best.entry(doc.summary.result.clone()) {
            Entry::Vacant(entry) => {
                entry.insert(new);
            }
            Entry::Occupied(mut entry) => {
                let known = entry.get_mut();
                let coverage = max_coverage.max(known.coverage);
                if compare_search_key(new.key(), known.key()).is_lt() {
                    std::mem::swap(known, &mut new);
                }
                known.coverage = coverage;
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
                results.insert(doc.summary.result.clone());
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
        let entity_id: String = row.get("entity_id")?;
        let version_id: String = row.get("version_id")?;
        let focus = row.get("char_start")?..row.get("char_end")?;
        self.load_by_key(row_id, layer, &entity_id, &version_id, focus)
    }

    fn doc(&self, summary: Summary, focus: Range<usize>, tokens: &[Token]) -> Doc {
        let words = DocTokenSet::new(tokens);
        let coverage = self.queries.iter().map(|query| {
            compute_coverage(&query.terms, &words, &|term| self.frequencies.weight(term))
        });
        Doc {
            summary,
            focus,
            coverage: coverage.collect(),
        }
    }
}

#[cfg(test)]
mod tests {
    use siltbed_core::recall::RecallTrustTier;

    use super::super::Text;
    use super::*;

    fn event(id: &str, bytes: usize) -> EventText {
        EventText {
            summary: Summary {
                result: ResultKey::Memory(id.into()),
                id: id.into(),
                version_id: None,
                time: 0,
                trust_tier: RecallTrustTier::Proposed,
            },
            text: Text::new("x".repeat(bytes)),
        }
    }

    #[test]
    fn long_events_do_not_pile_up_in_memory() {
        let mut recent = RecentEvents::default();
        for number in 0..40 {
            let id = number.to_string();
            let read = || Ok(Some(event(&id, 1 << 20)));
            assert!(recent.get_or_read(&id, read).unwrap().is_some());
            let held = recent
                .by_id
                .values()
                .flatten()
                .map(|event| event.text.len());
            assert!(held.sum::<usize>() <= RecentEvents::MAX_TEXT_BYTES);
            // What was read last is still there for its other parts.
            let again = recent.get_or_read(&id, || panic!("read twice")).unwrap();
            assert_eq!(again.unwrap().summary.id, id);
        }
        assert!(recent.get_or_read("gone", || Ok(None)).unwrap().is_none());
        let again = recent.get_or_read("gone", || panic!("read twice"));
        assert!(again.unwrap().is_none());
    }

    #[test]
    fn best_place_map_matches_linear_reference_including_tie_breakers() {
        let linear_ref = |freqs: &Frequencies,
                          source: &str,
                          tokens: &[Token],
                          query: &FtsQuery|
         -> Option<Range<usize>> {
            tokens
                .iter()
                .filter_map(|token| {
                    let term = query
                        .terms
                        .iter()
                        .find(|t| t.column == token.column && t.term == token.term)?;
                    Some((term, token.bytes.clone()))
                })
                .min_by_key(|(term, bytes)| {
                    let char_len = source.get(bytes.clone()).unwrap_or("").chars().count();
                    (
                        freqs.of(term),
                        Reverse(char_len),
                        term.term.as_str(),
                        term.column.as_str(),
                        bytes.start,
                    )
                })
                .map(|(_, bytes)| bytes)
        };

        let samples = [
            ("alpha beta 中文 gamma_delta 3.51.3", "beta 中文 3.51.3"),
            ("aaa zzzzz 中文 abcd", "aaa zzzzz 中文 abcd"),
            ("no matching tokens here", "absent query"),
            ("getCatalogEntry catalog entry", "cat catalog entry"),
        ];
        for (source, raw_query) in samples {
            let query = build_fts_query(raw_query).unwrap();
            let mut by_term = HashMap::new();
            for (idx, term) in query.terms.iter().enumerate() {
                by_term.insert(term.clone(), u64::try_from((idx % 3) + 1).unwrap());
            }
            let freqs = Frequencies { docs: 100, by_term };
            let tokens = tokenize(source);
            let expected = linear_ref(&freqs, source, &tokens, &query);
            let actual = best_place(source, &tokens, &freqs.query_term_dfs(&query));
            assert_eq!(actual, expected, "source={source:?} query={raw_query:?}");
        }
    }
}
