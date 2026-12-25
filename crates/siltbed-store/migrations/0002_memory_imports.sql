CREATE TABLE memory_imports (
    source TEXT NOT NULL CHECK (length(source) BETWEEN 1 AND 32 AND source NOT GLOB '*[^a-z0-9_]*'),
    locator_hmac BLOB NOT NULL CHECK (length(locator_hmac) = 32),
    content_hmac BLOB NOT NULL CHECK (length(content_hmac) = 32),
    -- NULL: that memory was hard-deleted, or must not come in. The file is never imported again.
    memory_id TEXT REFERENCES memories(id) ON DELETE SET NULL,
    updated_at INTEGER NOT NULL,
    PRIMARY KEY (source, locator_hmac)
) STRICT, WITHOUT ROWID;
CREATE INDEX ix_memory_imports_memory ON memory_imports(memory_id) WHERE memory_id IS NOT NULL;
