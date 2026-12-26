CREATE TABLE source_settings (
    provider TEXT PRIMARY KEY CHECK (length(provider) > 0),
    enabled INTEGER NOT NULL DEFAULT 1 CHECK (enabled IN (0, 1)),
    root_dir TEXT CHECK (root_dir IS NULL OR length(root_dir) > 0),
    updated_at INTEGER NOT NULL DEFAULT 0
) STRICT, WITHOUT ROWID;
