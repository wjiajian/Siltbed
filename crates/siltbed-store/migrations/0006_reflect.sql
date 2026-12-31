CREATE TABLE reflect_consent (
    singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
    revision INTEGER NOT NULL DEFAULT 0 CHECK (revision >= 0),
    granted_at INTEGER,
    include_backlog INTEGER NOT NULL DEFAULT 0 CHECK (include_backlog IN (0, 1)),
    CHECK (granted_at IS NOT NULL OR include_backlog = 0)
) STRICT, WITHOUT ROWID;

INSERT INTO reflect_consent(singleton, revision, granted_at, include_backlog)
VALUES (1, 0, NULL, 0);

CREATE TABLE reflect_consent_sources (
    provider TEXT PRIMARY KEY CHECK (provider IN ('claude_code', 'codex', 'antigravity')),
    engine_id TEXT NOT NULL CHECK (length(engine_id) = 64),
    engine_kind TEXT NOT NULL CHECK (engine_kind IN ('claude-code', 'codex', 'openai-compatible')),
    destination TEXT NOT NULL CHECK (length(trim(destination)) > 0),
    model TEXT NOT NULL CHECK (length(trim(model)) > 0)
) STRICT, WITHOUT ROWID;

CREATE TABLE reflect_consent_projects (
    project_id TEXT PRIMARY KEY REFERENCES projects(id) ON DELETE CASCADE
) STRICT, WITHOUT ROWID;

CREATE TABLE reflect_sessions (
    session_id TEXT PRIMARY KEY REFERENCES sessions(id) ON DELETE CASCADE,
    state TEXT NOT NULL CHECK (state IN ('done', 'failed', 'blocked')),
    consecutive_failures INTEGER NOT NULL DEFAULT 0 CHECK (consecutive_failures >= 0),
    last_error TEXT CHECK (
        last_error IS NULL
        OR (length(last_error) BETWEEN 1 AND 64 AND last_error NOT GLOB '*[^a-z0-9_]*')
    ),
    last_reflected_at INTEGER,
    updated_at INTEGER NOT NULL
) STRICT, WITHOUT ROWID;

CREATE INDEX ix_reflect_sessions_state
ON reflect_sessions(state, updated_at);

CREATE INDEX ix_reflect_sessions_reflected_at
ON reflect_sessions(last_reflected_at)
WHERE last_reflected_at IS NOT NULL;

CREATE TABLE reflect_messages (
    session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    provider TEXT NOT NULL CHECK (provider IN ('claude_code', 'codex', 'antigravity')),
    dedupe_key TEXT NOT NULL CHECK (length(dedupe_key) > 0),
    PRIMARY KEY (session_id, provider, dedupe_key)
) STRICT, WITHOUT ROWID;

CREATE INDEX ix_reflect_messages_provider_key
ON reflect_messages(provider, dedupe_key);

CREATE TABLE reflect_outputs (
    version_id TEXT PRIMARY KEY REFERENCES memory_versions(id) ON DELETE CASCADE,
    anchor_at INTEGER NOT NULL,
    engine_id TEXT NOT NULL CHECK (length(engine_id) = 64),
    created_at INTEGER NOT NULL
) STRICT, WITHOUT ROWID;

CREATE INDEX ix_reflect_outputs_anchor
ON reflect_outputs(anchor_at);
