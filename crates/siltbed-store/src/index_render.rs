//! Single authoritative entity -> derived index document / chunk text renderer (§3.6, §3.7).
//!
//! Both `index.db` (`IndexStore::catch_up`, `IndexStore::rebuild`) and vector stores
//! (`VectorStore::pending_texts`, `VectorStore::commit`) share the same entity -> chunked text
//! pipeline so both stores see identical entity texts without running FTS tokenization for vectors.

use std::ops::Range;

use rusqlite::{Connection, OptionalExtension, params};
use siltbed_core::chunk::{
    TextChunk, chunk_text, chunk_text_without, effective_event_text, format_memory_index_text,
    kept_segment_for,
};
use siltbed_core::ingest::ToolAction;
use siltbed_core::lexical::{
    FtsColumn, Token, column_text, tokenize, tokenize_part, tokenize_part_in_bounds,
};
use siltbed_core::model::QuotedSpan;
use siltbed_core::own_words::t3_added_ranges;

use crate::truth::map_sqlite_err;
use crate::{StoreError, parse_json};

/// Entity discriminator stored in `change_log.entity`, `docs.entity`, and vector tables.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum IndexEntity {
    Event,
    Memory,
}

impl IndexEntity {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Event => "event",
            Self::Memory => "memory",
        }
    }

    pub(crate) fn from_db(raw: &str) -> Result<Self, StoreError> {
        match raw {
            "event" => Ok(Self::Event),
            "memory" => Ok(Self::Memory),
            _ => Err(StoreError::CorruptData {
                context: "change_log.entity",
            }),
        }
    }
}

/// One deterministic rendered text chunk for a memory version or transcript event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChunkText {
    /// Memory version ID (`""` for events).
    pub version_id: String,
    /// Chunk ordinal within the entity/version (`0` for memories).
    pub chunk_no: usize,
    pub text: String,
}

/// One deterministic row pair for `docs` and `docs_fts`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RenderedDoc {
    pub entity: IndexEntity,
    pub entity_id: String,
    pub version_id: String,
    pub chunk_no: usize,
    pub char_start: usize,
    pub char_end: usize,
    pub scope: Option<String>,
    pub project_id: Option<String>,
    pub provider: Option<String>,
    pub author_kind: Option<String>,
    pub occurred_at: Option<i64>,
    pub words: Words,
}

impl RenderedDoc {
    pub(crate) fn text_bytes(&self) -> usize {
        let Words { bi, uni, ident } = &self.words;
        bi.len() + uni.len() + ident.len()
    }
}

/// The columns of `docs_fts`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Words {
    pub bi: String,
    pub uni: String,
    pub ident: String,
}

impl Words {
    fn new(tokens: &[Token]) -> Self {
        Self {
            bi: column_text(tokens, FtsColumn::Bi),
            uni: column_text(tokens, FtsColumn::Uni),
            ident: column_text(tokens, FtsColumn::Ident),
        }
    }
}

/// Whether `entity` / `id` still exists in `truth` (regardless of archive/supersede state).
pub(crate) fn entity_exists(
    truth_conn: &Connection,
    entity: IndexEntity,
    id: &str,
) -> Result<bool, StoreError> {
    let sql = match entity {
        IndexEntity::Event => "SELECT EXISTS (SELECT 1 FROM events WHERE id = ?1)",
        IndexEntity::Memory => "SELECT EXISTS (SELECT 1 FROM memories WHERE id = ?1)",
    };
    truth_conn
        .prepare_cached(sql)
        .map_err(map_sqlite_err)?
        .query_row([id], |row| row.get(0))
        .map_err(map_sqlite_err)
}

/// Render one truth-store entity into plain chunk texts (no FTS tokenization).
///
/// Missing, archived, or superseded entities, and events with no text/actions, yield an empty `Vec`.
pub(crate) fn render_entity_texts(
    truth_conn: &Connection,
    entity: IndexEntity,
    entity_id: &str,
) -> Result<Vec<ChunkText>, StoreError> {
    match entity {
        IndexEntity::Event => {
            let Some(src) = load_event_source(truth_conn, entity_id)? else {
                return Ok(Vec::new());
            };
            let mut out = Vec::with_capacity(src.chunks.len());
            for chunk in src.chunks {
                let slice = src.effective.get(chunk.bytes).unwrap_or("");
                out.push(ChunkText {
                    version_id: String::new(),
                    chunk_no: chunk.chunk_no,
                    text: slice.to_string(),
                });
            }
            Ok(out)
        }
        IndexEntity::Memory => {
            let Some(src) = load_memory_source(truth_conn, entity_id)? else {
                return Ok(Vec::new());
            };
            Ok(src
                .versions
                .into_iter()
                .map(|ver| ChunkText {
                    version_id: ver.version_id,
                    chunk_no: 0,
                    text: ver.combined,
                })
                .collect())
        }
    }
}

/// Render one truth-store entity into all derived `docs` + `docs_fts` rows.
///
/// Missing, archived, or superseded entities yield an empty `Vec`, which causes the
/// caller to remove any stale documents for `(entity, entity_id)`.
pub(crate) fn render_entity(
    truth_conn: &Connection,
    entity: IndexEntity,
    entity_id: &str,
) -> Result<Vec<RenderedDoc>, StoreError> {
    match entity {
        IndexEntity::Event => render_event(truth_conn, entity_id),
        IndexEntity::Memory => render_memory(truth_conn, entity_id),
    }
}

pub(crate) struct EventSource {
    pub(crate) provider: String,
    pub(crate) author_kind: String,
    pub(crate) effective_time: i64,
    /// Preserves raw `events.text` only when `effective` fell back to tool-actions summary so
    /// normal events avoid cloning large bodies while egress still redacts both (§4.7, §16.2).
    raw_text_if_actions: Option<String>,
    pub(crate) effective: String,
    pub(crate) removed: Vec<Range<usize>>,
    pub(crate) chunks: Vec<TextChunk>,
}

impl EventSource {
    pub(crate) fn raw_text(&self) -> &str {
        self.raw_text_if_actions
            .as_deref()
            .unwrap_or(&self.effective)
    }
}

pub(crate) fn load_event_source(
    truth_conn: &Connection,
    event_id: &str,
) -> Result<Option<EventSource>, StoreError> {
    struct EventRow {
        provider: String,
        author_kind: String,
        text: String,
        quoted_spans_json: String,
        t3_quoted_spans_json: String,
        actions_json: String,
        occurred_at: Option<i64>,
        recorded_at: i64,
    }

    let mut stmt = truth_conn
        .prepare_cached(
            "SELECT provider, author_kind, text, quoted_spans, t3_quoted_spans, actions,
                    occurred_at, recorded_at
             FROM events
             WHERE id = ?1",
        )
        .map_err(map_sqlite_err)?;
    let row: Option<EventRow> = stmt
        .query_row(params![event_id], |r| {
            Ok(EventRow {
                provider: r.get(0)?,
                author_kind: r.get(1)?,
                text: r.get(2)?,
                quoted_spans_json: r.get(3)?,
                t3_quoted_spans_json: r.get(4)?,
                actions_json: r.get(5)?,
                occurred_at: r.get(6)?,
                recorded_at: r.get(7)?,
            })
        })
        .optional()
        .map_err(map_sqlite_err)?;

    let Some(row) = row else {
        return Ok(None);
    };

    let actions: Vec<ToolAction> = parse_json(&row.actions_json, "events.actions")?;
    let used_body = !row.text.trim().is_empty();
    let effective = effective_event_text(&row.text, &actions);
    if effective.is_empty() {
        return Ok(None);
    }

    let (raw_text_if_actions, effective, removed, chunks) = if used_body {
        let quoted_spans: Vec<QuotedSpan> =
            parse_json(&row.quoted_spans_json, "events.quoted_spans")?;
        let t3_quoted_spans: Vec<QuotedSpan> =
            parse_json(&row.t3_quoted_spans_json, "events.t3_quoted_spans")?;
        let removed = t3_added_ranges(&row.text, &quoted_spans, &t3_quoted_spans);
        let chunks = chunk_text_without(&row.text, &removed);
        (None, row.text, removed, chunks)
    } else {
        let summary = effective.into_owned();
        let chunks = chunk_text(&summary);
        (Some(row.text), summary, Vec::new(), chunks)
    };

    if chunks.is_empty() {
        return Ok(None);
    }

    Ok(Some(EventSource {
        provider: row.provider,
        author_kind: row.author_kind,
        effective_time: row.occurred_at.unwrap_or(row.recorded_at),
        raw_text_if_actions,
        effective,
        removed,
        chunks,
    }))
}

fn render_event(truth_conn: &Connection, event_id: &str) -> Result<Vec<RenderedDoc>, StoreError> {
    let Some(src) = load_event_source(truth_conn, event_id)? else {
        return Ok(Vec::new());
    };

    let project_id = load_event_coarse_project_id(truth_conn, event_id)?;
    let char_bytes: Option<Vec<usize>> = (!src.removed.is_empty()).then(|| {
        let mut offsets: Vec<usize> = src.effective.char_indices().map(|(b, _)| b).collect();
        offsets.push(src.effective.len());
        offsets
    });
    let mut out = Vec::with_capacity(src.chunks.len());

    for chunk in src.chunks {
        let tokens = if let Some(ref offsets) = char_bytes {
            let total_chars = offsets.len() - 1;
            let seg = kept_segment_for(
                &src.removed,
                total_chars,
                &(chunk.char_start..chunk.char_end),
            )
            .unwrap_or(chunk.char_start..chunk.char_end);
            let bounds = offsets[seg.start]..offsets[seg.end];
            tokenize_part_in_bounds(&src.effective, bounds, chunk.bytes)
        } else {
            tokenize_part(&src.effective, chunk.bytes)
        };
        out.push(RenderedDoc {
            entity: IndexEntity::Event,
            entity_id: event_id.to_string(),
            version_id: String::new(),
            chunk_no: chunk.chunk_no,
            char_start: chunk.char_start,
            char_end: chunk.char_end,
            scope: None,
            project_id: project_id.clone(),
            provider: Some(src.provider.clone()),
            author_kind: Some(src.author_kind.clone()),
            occurred_at: Some(src.effective_time),
            words: Words::new(&tokens),
        });
    }

    Ok(out)
}

/// Coarse project filter value for `docs.project_id` (§3.6):
/// store the raw `sessions.project_id` only when every linked session shares that single
/// non-null project; otherwise store `NULL` so coarse FTS filtering never drops multi-project
/// or unassigned events before truth-store re-hydration.
fn load_event_coarse_project_id(
    truth_conn: &Connection,
    event_id: &str,
) -> Result<Option<String>, StoreError> {
    let mut stmt = truth_conn.prepare_cached(
        "SELECT s.project_id
         FROM session_events se
         JOIN sessions s ON s.id = se.session_id
         WHERE se.event_id = ?1",
    )?;
    let mut rows = stmt.query(params![event_id])?;
    let mut sole_project: Option<String> = None;

    while let Some(row) = rows.next()? {
        let pid: Option<String> = row.get(0)?;
        match (pid, &sole_project) {
            (None, _) => return Ok(None),
            (Some(p), None) => sole_project = Some(p),
            (Some(p), Some(existing)) if p != *existing => return Ok(None),
            (Some(_), Some(_)) => {}
        }
    }

    Ok(sole_project)
}

struct RawMemoryRow {
    scope: String,
    project_id: Option<String>,
    head_version_id: String,
    head_state: String,
    effective_version_id: Option<String>,
    archived_at: Option<i64>,
    superseded_by: Option<String>,
}

struct MemoryVersionSource {
    version_id: String,
    combined: String,
    author_kind: String,
    provider: Option<String>,
    recorded_at: i64,
}

struct MemorySource {
    scope: String,
    project_id: Option<String>,
    versions: Vec<MemoryVersionSource>,
}

/// Return the sorted version IDs that should be indexed for an active (non-archived,
/// non-superseded) memory row.
pub(crate) fn active_memory_version_ids(
    effective_version_id: Option<&str>,
    head_version_id: &str,
    head_state: &str,
) -> Vec<String> {
    let mut version_ids: Vec<String> = Vec::with_capacity(2);
    if let Some(eff_vid) = effective_version_id {
        version_ids.push(eff_vid.to_string());
    }
    if head_state != "dismissed" && !version_ids.iter().any(|v| v == head_version_id) {
        version_ids.push(head_version_id.to_string());
    }
    version_ids.sort();
    version_ids
}

fn load_memory_source(
    truth_conn: &Connection,
    memory_id: &str,
) -> Result<Option<MemorySource>, StoreError> {
    let mut mem_stmt = truth_conn
        .prepare_cached(
            "SELECT scope, project_id, head_version_id, head_state,
                    effective_version_id, archived_at, superseded_by
             FROM memories
             WHERE id = ?1",
        )
        .map_err(map_sqlite_err)?;
    let mem_row: Option<RawMemoryRow> = mem_stmt
        .query_row(params![memory_id], |r| {
            Ok(RawMemoryRow {
                scope: r.get(0)?,
                project_id: r.get(1)?,
                head_version_id: r.get(2)?,
                head_state: r.get(3)?,
                effective_version_id: r.get(4)?,
                archived_at: r.get(5)?,
                superseded_by: r.get(6)?,
            })
        })
        .optional()
        .map_err(map_sqlite_err)?;

    let Some(mem) = mem_row else {
        return Ok(None);
    };

    if mem.archived_at.is_some() || mem.superseded_by.is_some() {
        return Ok(None);
    }

    let version_ids = active_memory_version_ids(
        mem.effective_version_id.as_deref(),
        &mem.head_version_id,
        &mem.head_state,
    );

    let mut ver_stmt = truth_conn
        .prepare_cached(
            "SELECT title, body, author_kind, provider, recorded_at
             FROM memory_versions
             WHERE id = ?1 AND memory_id = ?2",
        )
        .map_err(map_sqlite_err)?;
    let mut versions = Vec::with_capacity(version_ids.len());

    for vid in version_ids {
        let ver_row: Option<(String, String, String, Option<String>, i64)> = ver_stmt
            .query_row(params![vid, memory_id], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
            })
            .optional()
            .map_err(map_sqlite_err)?;

        let Some((title, body, author_kind, provider, recorded_at)) = ver_row else {
            return Err(StoreError::CorruptData {
                context: "memories.version_fk_missing",
            });
        };

        versions.push(MemoryVersionSource {
            version_id: vid,
            combined: format_memory_index_text(&title, &body),
            author_kind,
            provider,
            recorded_at,
        });
    }

    Ok(Some(MemorySource {
        scope: mem.scope,
        project_id: mem.project_id,
        versions,
    }))
}

fn render_memory(truth_conn: &Connection, memory_id: &str) -> Result<Vec<RenderedDoc>, StoreError> {
    let Some(src) = load_memory_source(truth_conn, memory_id)? else {
        return Ok(Vec::new());
    };

    let mut out = Vec::with_capacity(src.versions.len());
    for ver in src.versions {
        out.push(RenderedDoc {
            entity: IndexEntity::Memory,
            entity_id: memory_id.to_string(),
            version_id: ver.version_id,
            chunk_no: 0,
            char_start: 0,
            char_end: ver.combined.chars().count(),
            scope: Some(src.scope.clone()),
            project_id: src.project_id.clone(),
            provider: ver.provider,
            author_kind: Some(ver.author_kind),
            occurred_at: Some(ver.recorded_at),
            words: Words::new(&tokenize(&ver.combined)),
        });
    }

    Ok(out)
}
