//! SQLite storage layer for Siltbed (`store.db` truth store + `index.db` rebuildable index).
//!
//! This is the **only** crate in the workspace that depends on `rusqlite`.

use std::path::Path;

use rusqlite::{Connection, OpenFlags};
use thiserror::Error;
use uuid::Uuid;

/// Minimum required SQLite version (3.51.3 fixes a WAL corruption defect in 3.7.0..=3.51.2).
pub const MIN_SQLITE_VERSION_NUMBER: i32 = 3_051_003;
pub const STORE_SCHEMA_VERSION: u32 = 1;
pub const INDEX_TOKENIZER_VERSION: u32 = 1;
pub const INDEX_RENDER_VERSION: u32 = 1;

const MIGRATION_0001: &str = include_str!("../migrations/0001_init.sql");

const INDEX_INIT_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS index_meta (
    key TEXT PRIMARY KEY,
    value ANY NOT NULL
) STRICT, WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS docs (
    docid INTEGER PRIMARY KEY,
    entity TEXT NOT NULL,
    entity_id TEXT NOT NULL,
    version_id TEXT NOT NULL DEFAULT '',
    chunk_no INTEGER NOT NULL,
    char_start INTEGER NOT NULL,
    char_end INTEGER NOT NULL,
    scope TEXT,
    project_id TEXT,
    provider TEXT,
    author_kind TEXT,
    occurred_at INTEGER,
    UNIQUE (entity, entity_id, version_id, chunk_no)
) STRICT;

CREATE VIRTUAL TABLE IF NOT EXISTS docs_fts USING fts5(
    bi,
    uni,
    ident,
    tokenize = "unicode61 remove_diacritics 0 tokenchars '_-./:@#+$'"
);
INSERT INTO docs_fts(docs_fts, rank) VALUES('secure-delete', 1);
"#;

#[derive(Debug, Error)]
pub enum StoreError {
    #[error("SQLite version {found} ({found_num}) is below minimum required 3.51.3")]
    SqliteTooOld { found: String, found_num: i32 },
    #[error("unsupported store schema version {found} (expected <= {STORE_SCHEMA_VERSION})")]
    UnsupportedSchemaVersion { found: u32 },
    #[error("sqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
}

/// Assert that the linked/bundled SQLite runtime satisfies `>= 3.51.3`.
pub fn assert_sqlite_version() -> Result<String, StoreError> {
    let num = rusqlite::version_number();
    let version = rusqlite::version().to_string();
    if num < MIN_SQLITE_VERSION_NUMBER {
        return Err(StoreError::SqliteTooOld {
            found: version,
            found_num: num,
        });
    }
    Ok(version)
}

/// Handle to the canonical truth database (`store.db`).
pub struct TruthStore {
    conn: Connection,
}

impl TruthStore {
    /// Open (and migrate if needed) `store.db` at `path`.
    pub fn open(path: &Path) -> Result<Self, StoreError> {
        assert_sqlite_version()?;
        let conn = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_WRITE
                | OpenFlags::SQLITE_OPEN_CREATE
                | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        Self::configure_and_migrate(conn, true)
    }

    /// Open a read-only connection to an existing `store.db` (e.g., for `silt doctor`).
    pub fn open_read_only(path: &Path) -> Result<Self, StoreError> {
        assert_sqlite_version()?;
        let conn = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        conn.pragma_update(None, "busy_timeout", 5000)?;
        Ok(Self { conn })
    }

    /// Open an isolated in-memory truth store for unit tests.
    pub fn open_in_memory() -> Result<Self, StoreError> {
        assert_sqlite_version()?;
        let conn = Connection::open_in_memory()?;
        Self::configure_and_migrate(conn, false)
    }

    fn configure_and_migrate(mut conn: Connection, enable_wal: bool) -> Result<Self, StoreError> {
        conn.pragma_update(None, "foreign_keys", "ON")?;
        conn.pragma_update(None, "secure_delete", "ON")?;
        conn.pragma_update(None, "busy_timeout", 5000)?;
        if enable_wal {
            let _: String =
                conn.pragma_update_and_check(None, "journal_mode", "WAL", |row| row.get(0))?;
            conn.pragma_update(None, "synchronous", "FULL")?;
        }

        let current_version: u32 =
            conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
        if current_version > STORE_SCHEMA_VERSION {
            return Err(StoreError::UnsupportedSchemaVersion {
                found: current_version,
            });
        }
        if current_version == 0 {
            let tx = conn.transaction()?;
            tx.execute_batch(MIGRATION_0001)?;
            let store_id = Uuid::now_v7().to_string();
            let device_id = Uuid::now_v7().to_string();
            let hmac_key = Uuid::now_v7().as_bytes().to_vec();
            tx.execute(
                "INSERT INTO meta(key, value) VALUES ('store_id', ?1), ('store_epoch', 1), ('device_id', ?2), ('tombstone_hmac_key', ?3)",
                rusqlite::params![store_id, device_id, hmac_key],
            )?;
            tx.pragma_update(None, "user_version", STORE_SCHEMA_VERSION)?;
            tx.commit()?;
        }

        Ok(Self { conn })
    }

    pub fn schema_version(&self) -> Result<u32, StoreError> {
        Ok(self
            .conn
            .pragma_query_value(None, "user_version", |row| row.get(0))?)
    }

    pub fn store_id(&self) -> Result<String, StoreError> {
        Ok(self
            .conn
            .query_row("SELECT value FROM meta WHERE key = 'store_id'", [], |r| {
                r.get(0)
            })?)
    }

    pub fn store_epoch(&self) -> Result<i64, StoreError> {
        Ok(self.conn.query_row(
            "SELECT value FROM meta WHERE key = 'store_epoch'",
            [],
            |r| r.get(0),
        )?)
    }

    /// Run `PRAGMA quick_check(1)` — intended for `silt doctor` and recovery, not hot startup.
    pub fn quick_check(&self) -> Result<bool, StoreError> {
        let status: String = self
            .conn
            .query_row("PRAGMA quick_check(1)", [], |r| r.get(0))?;
        Ok(status.eq_ignore_ascii_case("ok"))
    }

    pub fn connection(&self) -> &Connection {
        &self.conn
    }
}

/// Handle to the rebuildable derived index database (`index.db`).
pub struct IndexStore {
    conn: Connection,
}

impl IndexStore {
    pub fn open(path: &Path, store_id: &str, store_epoch: i64) -> Result<Self, StoreError> {
        assert_sqlite_version()?;
        let conn = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_WRITE
                | OpenFlags::SQLITE_OPEN_CREATE
                | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        Self::init(conn, true, store_id, store_epoch)
    }

    pub fn open_in_memory(store_id: &str, store_epoch: i64) -> Result<Self, StoreError> {
        assert_sqlite_version()?;
        let conn = Connection::open_in_memory()?;
        Self::init(conn, false, store_id, store_epoch)
    }

    fn init(
        mut conn: Connection,
        enable_wal: bool,
        store_id: &str,
        store_epoch: i64,
    ) -> Result<Self, StoreError> {
        conn.pragma_update(None, "secure_delete", "ON")?;
        conn.pragma_update(None, "busy_timeout", 5000)?;
        if enable_wal {
            let _: String =
                conn.pragma_update_and_check(None, "journal_mode", "WAL", |row| row.get(0))?;
            conn.pragma_update(None, "synchronous", "NORMAL")?;
        }

        let tx = conn.transaction()?;
        tx.execute_batch(INDEX_INIT_SQL)?;
        tx.execute(
            "INSERT OR REPLACE INTO index_meta(key, value) VALUES
                ('store_id', ?1),
                ('store_epoch', ?2),
                ('applied_seq', COALESCE((SELECT value FROM index_meta WHERE key = 'applied_seq'), 0)),
                ('tokenizer_version', ?3),
                ('render_version', ?4)",
            rusqlite::params![
                store_id,
                store_epoch,
                i64::from(INDEX_TOKENIZER_VERSION),
                i64::from(INDEX_RENDER_VERSION)
            ],
        )?;
        tx.commit()?;
        Ok(Self { conn })
    }

    pub fn applied_seq(&self) -> Result<i64, StoreError> {
        Ok(self.conn.query_row(
            "SELECT value FROM index_meta WHERE key = 'applied_seq'",
            [],
            |r| r.get(0),
        )?)
    }

    pub fn connection(&self) -> &Connection {
        &self.conn
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn insert_project(conn: &Connection, id: &str) {
        conn.execute(
            "INSERT INTO projects(id, name, kind, no_egress, allow_l1_sync, created_at)
             VALUES (?1, 'demo', 'repo', 0, 0, 1000)",
            [id],
        )
        .unwrap();
    }

    #[test]
    fn sqlite_version_meets_minimum_requirement() {
        let ver = assert_sqlite_version().unwrap();
        assert_ne!(ver, "");
        assert!(rusqlite::version_number() >= MIN_SQLITE_VERSION_NUMBER);
    }

    #[test]
    fn migrations_and_quick_check_succeed() {
        let store = TruthStore::open_in_memory().unwrap();
        assert_eq!(store.schema_version().unwrap(), STORE_SCHEMA_VERSION);
        assert_eq!(store.store_epoch().unwrap(), 1);
        assert!(store.quick_check().unwrap());
    }

    #[test]
    fn topic_key_partial_unique_index_blocks_duplicate_global_and_project_keys() {
        let store = TruthStore::open_in_memory().unwrap();
        let conn = store.connection();
        insert_project(conn, "p1");

        // Insert first global memory with topic_key = 'style/naming'
        conn.execute_batch(
            "BEGIN;
             INSERT INTO memories(id, scope, project_id, lifecycle, topic_key, head_version_id, head_state, created_at)
             VALUES ('m1', 'global', NULL, 'durable', 'style/naming', 'v1', 'proposed', 1000);
             INSERT INTO memory_versions(id, memory_id, category, stance, title, body, author_kind, device_id, recorded_at, content_hash, dedupe_hash)
             VALUES ('v1', 'm1', 'preference', 'affirmed', 'Title 1', 'Body 1', 'agent', 'd1', 1000, X'01', X'01');
             COMMIT;",
        )
        .unwrap();

        // Duplicate active global topic_key must fail (fixes SQLite NULL distinctness trap)
        let dup_global = conn.execute_batch(
            "BEGIN;
             INSERT INTO memories(id, scope, project_id, lifecycle, topic_key, head_version_id, head_state, created_at)
             VALUES ('m2', 'global', NULL, 'durable', 'style/naming', 'v2', 'proposed', 1001);
             INSERT INTO memory_versions(id, memory_id, category, stance, title, body, author_kind, device_id, recorded_at, content_hash, dedupe_hash)
             VALUES ('v2', 'm2', 'preference', 'affirmed', 'Title 2', 'Body 2', 'agent', 'd1', 1001, X'02', X'02');
             COMMIT;",
        );
        assert!(dup_global.is_err());
        let _ = conn.execute_batch("ROLLBACK;");

        // Same topic_key in a project scope is allowed once, duplicate fails
        conn.execute_batch(
            "BEGIN;
             INSERT INTO memories(id, scope, project_id, lifecycle, topic_key, head_version_id, head_state, created_at)
             VALUES ('m3', 'project', 'p1', 'durable', 'style/naming', 'v3', 'proposed', 1002);
             INSERT INTO memory_versions(id, memory_id, category, stance, title, body, author_kind, device_id, recorded_at, content_hash, dedupe_hash)
             VALUES ('v3', 'm3', 'preference', 'affirmed', 'Title 3', 'Body 3', 'agent', 'd1', 1002, X'03', X'03');
             COMMIT;",
        )
        .unwrap();

        let dup_proj = conn.execute_batch(
            "BEGIN;
             INSERT INTO memories(id, scope, project_id, lifecycle, topic_key, head_version_id, head_state, created_at)
             VALUES ('m4', 'project', 'p1', 'durable', 'style/naming', 'v4', 'proposed', 1003);
             INSERT INTO memory_versions(id, memory_id, category, stance, title, body, author_kind, device_id, recorded_at, content_hash, dedupe_hash)
             VALUES ('v4', 'm4', 'preference', 'affirmed', 'Title 4', 'Body 4', 'agent', 'd1', 1003, X'04', X'04');
             COMMIT;",
        );
        assert!(dup_proj.is_err());
        let _ = conn.execute_batch("ROLLBACK;");
    }

    #[test]
    fn memory_versions_are_immutable_and_global_forbids_human_verbatim() {
        let store = TruthStore::open_in_memory().unwrap();
        let conn = store.connection();

        conn.execute_batch(
            "BEGIN;
             INSERT INTO memories(id, scope, project_id, lifecycle, head_version_id, head_state, created_at)
             VALUES ('m1', 'global', NULL, 'durable', 'v1', 'proposed', 1000);
             INSERT INTO memory_versions(id, memory_id, category, stance, title, body, author_kind, device_id, recorded_at, content_hash, dedupe_hash)
             VALUES ('v1', 'm1', 'decision', 'rejected', 'No recursive CTE', 'Keep Phase 1 flat', 'agent', 'd1', 1000, X'11', X'11');
             COMMIT;",
        )
        .unwrap();

        // Immutability trigger blocks UPDATE on memory_versions
        let update_res = conn.execute(
            "UPDATE memory_versions SET body = 'tampered' WHERE id = 'v1'",
            [],
        );
        assert!(update_res.is_err());

        // DB CHECK blocks global + human_verbatim
        let verbatim_global = conn.execute(
            "UPDATE memories SET effective_version_id = 'v1', effective_basis = 'human_verbatim' WHERE id = 'm1'",
            [],
        );
        assert!(verbatim_global.is_err());
    }

    #[test]
    fn deleting_event_purges_linked_evidence_quote() {
        let store = TruthStore::open_in_memory().unwrap();
        let conn = store.connection();

        conn.execute(
            "INSERT INTO events(id, provider, dedupe_key, role, author_kind, author_basis, author_rule_version, origin_kind, text, vendor_meta, content_hash, parser_version, redactor_version, occurred_at, recorded_at)
             VALUES ('e1', 'claude_code', 'k1', 'user', 'human', 'direct', 1, 'direct', 'secret phrase', '{}', X'aa', 1, 1, 1000, 1000)",
            [],
        )
        .unwrap();

        conn.execute_batch(
            "BEGIN;
             INSERT INTO memories(id, scope, project_id, lifecycle, head_version_id, head_state, created_at)
             VALUES ('m1', 'global', NULL, 'durable', 'v1', 'proposed', 1000);
             INSERT INTO memory_versions(id, memory_id, category, stance, title, body, author_kind, device_id, recorded_at, content_hash, dedupe_hash)
             VALUES ('v1', 'm1', 'fact', 'affirmed', 'T', 'B', 'agent', 'd1', 1000, X'22', X'22');
             INSERT INTO memory_evidence(version_id, ord, quote, event_id, source_state, evidence_stamp, checked_at)
             VALUES ('v1', 0, 'secret phrase', 'e1', 'matched', X'cc', 1000);
             COMMIT;",
        )
        .unwrap();

        conn.execute("DELETE FROM events WHERE id = 'e1'", [])
            .unwrap();

        let (quote, state, event_id): (Option<String>, String, Option<String>) = conn
            .query_row(
                "SELECT quote, source_state, event_id FROM memory_evidence WHERE version_id = 'v1' AND ord = 0",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(quote, None);
        assert_eq!(state, "purged");
        assert_eq!(event_id, None);
    }

    #[test]
    fn index_store_initializes_fts5_with_secure_delete() {
        let store = TruthStore::open_in_memory().unwrap();
        let idx =
            IndexStore::open_in_memory(&store.store_id().unwrap(), store.store_epoch().unwrap())
                .unwrap();
        assert_eq!(idx.applied_seq().unwrap(), 0);

        let conn = idx.connection();
        conn.execute(
            "INSERT INTO docs_fts(rowid, bi, uni, ident) VALUES (1, '死锁 锁', '死 锁', 'deadlock')",
            [],
        )
        .unwrap();
        let hits: i64 = conn
            .query_row(
                "SELECT count(*) FROM docs_fts WHERE docs_fts MATCH 'uni:锁'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(hits, 1);

        conn.execute("DELETE FROM docs_fts WHERE rowid = 1", [])
            .unwrap();
        let after: i64 = conn
            .query_row(
                "SELECT count(*) FROM docs_fts WHERE docs_fts MATCH 'uni:锁'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(after, 0);
    }
}
