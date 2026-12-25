//! Single authoritative entity -> derived index document / chunk text renderer (§3.6, §3.7).
//!
//! Both `index.db` (`IndexStore::catch_up`, `IndexStore::rebuild`) and vector stores
//! (`VectorStore::pending_texts`, `VectorStore::commit`) share the same entity -> chunked text
//! pipeline so both stores see identical entity texts without running FTS tokenization for vectors.

use rusqlite::{Connection, OptionalExtension, params};
use siltbed_core::chunk::{TextChunk, chunk_text, effective_event_text, format_memory_index_text};
use siltbed_core::ingest::ToolAction;
use siltbed_core::lexical::{FtsColumn, Token, column_text, tokenize, tokenize_part};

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

struct EventSource {
    provider: String,
    author_kind: String,
    effective_time: i64,
    effective: String,
    chunks: Vec<TextChunk>,
}

fn load_event_source(
    truth_conn: &Connection,
    event_id: &str,
) -> Result<Option<EventSource>, StoreError> {
    let mut stmt = truth_conn
        .prepare_cached(
            "SELECT provider, author_kind, text, actions, occurred_at, recorded_at
             FROM events
             WHERE id = ?1",
        )
        .map_err(map_sqlite_err)?;
    let row: Option<(String, String, String, String, Option<i64>, i64)> = stmt
        .query_row(params![event_id], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
            ))
        })
        .optional()
        .map_err(map_sqlite_err)?;

    let Some((provider, author_kind, text, actions_json, occurred_at, recorded_at)) = row else {
        return Ok(None);
    };

    let actions: Vec<ToolAction> = parse_json(&actions_json, "events.actions")?;
    let effective = effective_event_text(&text, &actions);
    if effective.is_empty() {
        return Ok(None);
    }

    let effective = effective.into_owned();
    let chunks = chunk_text(&effective);
    Ok(Some(EventSource {
        provider,
        author_kind,
        effective_time: occurred_at.unwrap_or(recorded_at),
        effective,
        chunks,
    }))
}

fn render_event(truth_conn: &Connection, event_id: &str) -> Result<Vec<RenderedDoc>, StoreError> {
    let Some(src) = load_event_source(truth_conn, event_id)? else {
        return Ok(Vec::new());
    };

    let project_id = load_event_coarse_project_id(truth_conn, event_id)?;
    let mut out = Vec::with_capacity(src.chunks.len());

    for chunk in src.chunks {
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
            words: Words::new(&tokenize_part(&src.effective, chunk.bytes)),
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
