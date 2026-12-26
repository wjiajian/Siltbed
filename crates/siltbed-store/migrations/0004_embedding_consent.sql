CREATE TABLE embedding_consent (
    singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
    spec_id TEXT,
    endpoint TEXT,
    model TEXT,
    include_events INTEGER NOT NULL DEFAULT 0 CHECK (include_events IN (0, 1)),
    revision INTEGER NOT NULL DEFAULT 0 CHECK (revision >= 0),
    granted_at INTEGER,
    CHECK (
        (spec_id IS NULL AND endpoint IS NULL AND model IS NULL AND include_events = 0 AND granted_at IS NULL)
        OR (
            spec_id IS NOT NULL AND length(spec_id) = 64
            AND endpoint IS NOT NULL AND length(endpoint) > 0
            AND model IS NOT NULL AND length(model) > 0
            AND granted_at IS NOT NULL
        )
    )
) STRICT, WITHOUT ROWID;

INSERT INTO embedding_consent(singleton, spec_id, endpoint, model, include_events, revision, granted_at)
VALUES (1, NULL, NULL, NULL, 0, 0, NULL);

CREATE TABLE embedding_consent_projects (
    project_id TEXT PRIMARY KEY REFERENCES projects(id) ON DELETE CASCADE
) STRICT, WITHOUT ROWID;
