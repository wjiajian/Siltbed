-- Siltbed store.db initial schema (v1).
-- Connection PRAGMAs enforced by siltbed-store before migration:
--   PRAGMA foreign_keys = ON;
--   PRAGMA secure_delete = ON;
--   PRAGMA journal_mode = WAL;
--   PRAGMA synchronous = FULL;
-- All timestamps are UTC milliseconds.

CREATE TABLE meta (
    key TEXT PRIMARY KEY,
    value ANY NOT NULL
) STRICT, WITHOUT ROWID;

CREATE TABLE projects (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    kind TEXT NOT NULL CHECK (kind IN ('repo', 'dir', 'unsorted')),
    no_egress INTEGER NOT NULL DEFAULT 0 CHECK (no_egress IN (0, 1)),
    allow_l1_sync INTEGER NOT NULL DEFAULT 0 CHECK (allow_l1_sync IN (0, 1)),
    merged_into TEXT REFERENCES projects(id),
    created_at INTEGER NOT NULL,
    CHECK (NOT (kind = 'unsorted' AND no_egress = 0)),
    CHECK (NOT (no_egress = 1 AND allow_l1_sync = 1))
) STRICT;

CREATE INDEX ix_projects_merged_into
ON projects(merged_into)
WHERE merged_into IS NOT NULL;

CREATE TABLE project_aliases (
    kind TEXT NOT NULL CHECK (kind IN ('git_remote', 'git_common_dir', 'cwd', 't3_workspace')),
    value TEXT NOT NULL,
    project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
    PRIMARY KEY (kind, value)
) STRICT, WITHOUT ROWID;

CREATE INDEX ix_project_aliases_project ON project_aliases(project_id);

CREATE TABLE sources (
    id INTEGER PRIMARY KEY,
    provider TEXT NOT NULL,
    locator TEXT NOT NULL,
    fingerprint TEXT,
    cursor TEXT NOT NULL DEFAULT '{}' CHECK (json_valid(cursor)),
    parser_version INTEGER NOT NULL,
    author_rule_version INTEGER NOT NULL,
    file_len INTEGER CHECK (file_len IS NULL OR file_len >= 0),
    file_mtime_ns INTEGER,
    last_ok_at INTEGER,
    last_error TEXT CHECK (
        last_error IS NULL
        OR (length(last_error) BETWEEN 1 AND 64 AND last_error NOT GLOB '*[^a-z0-9_]*')
    ),
    CHECK ((file_len IS NULL) = (file_mtime_ns IS NULL)),
    UNIQUE (provider, locator)
) STRICT;

CREATE TABLE sessions (
    id TEXT PRIMARY KEY,
    provider TEXT NOT NULL,
    native_session_id TEXT NOT NULL,
    project_id TEXT REFERENCES projects(id),
    parent_session_id TEXT REFERENCES sessions(id) ON DELETE SET NULL,
    parent_from_t3 INTEGER NOT NULL DEFAULT 0 CHECK (parent_from_t3 IN (0, 1)),
    title TEXT,
    cwd TEXT,
    vendor_meta TEXT NOT NULL DEFAULT '{}' CHECK (json_valid(vendor_meta)),
    started_at INTEGER,
    last_event_at INTEGER,
    text_purged_at INTEGER,
    attribution_due INTEGER NOT NULL DEFAULT 0 CHECK (attribution_due IN (0, 1)),
    attribution_stamp BLOB CHECK (attribution_stamp IS NULL OR length(attribution_stamp) = 32),
    UNIQUE (provider, native_session_id)
) STRICT;

CREATE INDEX ix_sessions_project ON sessions(project_id, last_event_at DESC);
CREATE INDEX ix_sessions_unassigned_cwd
ON sessions(cwd)
WHERE project_id IS NULL AND cwd IS NOT NULL;
CREATE INDEX ix_sessions_parent
ON sessions(parent_session_id)
WHERE parent_session_id IS NOT NULL;
CREATE INDEX ix_sessions_attribution_due
ON sessions(provider, native_session_id)
WHERE attribution_due = 1;
CREATE INDEX ix_sessions_attribution_stamp
ON sessions(provider, native_session_id)
WHERE attribution_stamp IS NOT NULL;

-- What a transcript says about a message. A row never changes: `id` is derived from all of it, and a
-- session that comes to read the message differently is linked to another row (§3.8).
CREATE TABLE events (
    seq INTEGER PRIMARY KEY AUTOINCREMENT,
    id TEXT NOT NULL UNIQUE,
    provider TEXT NOT NULL,
    dedupe_key TEXT NOT NULL,
    native_event_id TEXT,
    role TEXT NOT NULL CHECK (role IN ('user', 'assistant', 'system')),
    author_kind TEXT NOT NULL CHECK (author_kind IN ('human', 'agent', 'harness', 'compaction', 'unknown')),
    author_basis TEXT NOT NULL,
    origin_kind TEXT NOT NULL CHECK (origin_kind IN ('direct', 'delegated', 'unknown')),
    text TEXT NOT NULL,
    quoted_spans TEXT NOT NULL DEFAULT '[]' CHECK (json_valid(quoted_spans)),
    t3_quoted_spans TEXT NOT NULL DEFAULT '[]' CHECK (json_valid(t3_quoted_spans)),
    actions TEXT NOT NULL DEFAULT '[]' CHECK (json_valid(actions)),
    vendor_meta TEXT NOT NULL CHECK (json_valid(vendor_meta)),
    content_hash BLOB NOT NULL,
    occurred_at INTEGER,
    recorded_at INTEGER NOT NULL
) STRICT;

CREATE INDEX ix_events_key
ON events(provider, dedupe_key, COALESCE(occurred_at, recorded_at) DESC);
CREATE INDEX ix_events_key_id
ON events(provider, dedupe_key, id);
CREATE INDEX ix_events_time ON events(COALESCE(occurred_at, recorded_at) DESC, id);
CREATE INDEX ix_events_verify_candidates
ON events(provider, occurred_at, id)
WHERE role = 'user' AND author_kind = 'human' AND occurred_at IS NOT NULL;

-- At most one event of each `(provider, dedupe_key)` per session: the way the session reads it now,
-- and which versions read it that way.
CREATE TABLE session_events (
    session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    event_id TEXT NOT NULL REFERENCES events(id) ON DELETE CASCADE,
    ordinal INTEGER NOT NULL,
    inherited INTEGER NOT NULL DEFAULT 0 CHECK (inherited IN (0, 1)),
    source_id INTEGER REFERENCES sources(id) ON DELETE SET NULL,
    parser_version INTEGER NOT NULL,
    author_rule_version INTEGER NOT NULL,
    redactor_version INTEGER NOT NULL,
    PRIMARY KEY (session_id, event_id)
) STRICT, WITHOUT ROWID;

CREATE INDEX ix_se_order ON session_events(session_id, ordinal);
CREATE INDEX ix_se_event ON session_events(event_id);

CREATE TABLE tombstones (
    target TEXT NOT NULL CHECK (target IN ('session', 'event', 'memory')),
    provider TEXT NOT NULL DEFAULT '',
    key_hmac BLOB NOT NULL,
    key_kind TEXT NOT NULL CHECK (key_kind IN ('native', 'composite')),
    created_at INTEGER NOT NULL,
    PRIMARY KEY (target, provider, key_hmac)
) STRICT, WITHOUT ROWID;

CREATE TABLE memories (
    id TEXT PRIMARY KEY,
    scope TEXT NOT NULL CHECK (scope IN ('global', 'project')),
    project_id TEXT REFERENCES projects(id),
    lifecycle TEXT NOT NULL CHECK (lifecycle IN ('durable', 'handoff')),
    topic_key TEXT,
    head_version_id TEXT NOT NULL,
    head_state TEXT NOT NULL CHECK (head_state IN ('proposed', 'active', 'dismissed')),
    effective_version_id TEXT,
    effective_basis TEXT CHECK (effective_basis IN ('human_approved', 'human_verbatim', 'policy_override')),
    -- Default NO ACTION / RESTRICT: prevents silently reviving superseded rows on purge (M1-20, §3.10).
    superseded_by TEXT REFERENCES memories(id),
    pinned_at INTEGER,
    archived_at INTEGER,
    created_at INTEGER NOT NULL,
    CHECK ((scope = 'global') = (project_id IS NULL)),
    CHECK ((effective_version_id IS NULL) = (effective_basis IS NULL)),
    CHECK (NOT (scope = 'global' AND effective_basis IS 'human_verbatim')),
    CHECK ((head_state = 'active') = (effective_version_id IS head_version_id)),
    CHECK (pinned_at IS NULL OR effective_version_id IS NOT NULL),
    FOREIGN KEY (id, head_version_id) REFERENCES memory_versions(memory_id, id) DEFERRABLE INITIALLY DEFERRED,
    FOREIGN KEY (id, effective_version_id) REFERENCES memory_versions(memory_id, id) DEFERRABLE INITIALLY DEFERRED
) STRICT;

-- Avoid SQLite NULL distinctness trap so global and project topic keys are both unique.
CREATE UNIQUE INDEX uq_memories_topic
ON memories(scope, ifnull(project_id, ''), topic_key)
WHERE topic_key IS NOT NULL AND archived_at IS NULL AND superseded_by IS NULL;

-- Partial index aligned directly with bootstrap candidate queries (M1-24).
CREATE INDEX ix_memories_boot
ON memories(scope, ifnull(project_id, ''))
WHERE (effective_version_id IS NOT NULL OR (lifecycle = 'handoff' AND head_state = 'proposed'))
  AND archived_at IS NULL
  AND superseded_by IS NULL;

-- Partial index for reverse supersede lookup (M1-24).
CREATE INDEX ix_memories_superseded_by
ON memories(superseded_by)
WHERE superseded_by IS NOT NULL;

-- Partial index for pending review queue proposed heads.
CREATE INDEX ix_memories_proposed
ON memories(id)
WHERE head_state = 'proposed' AND archived_at IS NULL AND superseded_by IS NULL;

-- Partial index for active (effective, non-archived, non-superseded) memory count.
CREATE INDEX ix_memories_active
ON memories(id)
WHERE effective_version_id IS NOT NULL AND archived_at IS NULL AND superseded_by IS NULL;

-- Partial index for project-scoped memory lookup (e.g. project purge).
CREATE INDEX ix_memories_project
ON memories(project_id)
WHERE project_id IS NOT NULL;

CREATE TABLE memory_versions (
    id TEXT PRIMARY KEY,
    memory_id TEXT NOT NULL REFERENCES memories(id) ON DELETE CASCADE DEFERRABLE INITIALLY DEFERRED,
    base_version_id TEXT,
    supersedes_memory_id TEXT,
    origin_project_id TEXT REFERENCES projects(id),
    category TEXT NOT NULL CHECK (category IN ('preference', 'decision', 'fact', 'lesson', 'workflow')),
    stance TEXT NOT NULL DEFAULT 'affirmed' CHECK (stance IN ('affirmed', 'rejected')),
    title TEXT NOT NULL CHECK (length(trim(title)) > 0),
    body TEXT NOT NULL,
    reason TEXT NOT NULL,
    author_kind TEXT NOT NULL CHECK (author_kind IN ('human', 'agent')),
    provider TEXT,
    native_session_id TEXT,
    git_branch TEXT,
    device_id TEXT NOT NULL,
    confidence REAL NOT NULL DEFAULT 1.0 CHECK (confidence >= 0.0 AND confidence <= 1.0),
    valid_from INTEGER,
    valid_to INTEGER,
    expires_at INTEGER,
    recorded_at INTEGER NOT NULL,
    redactor_version INTEGER NOT NULL,
    content_hash BLOB NOT NULL,
    -- Non-unique per §3.3 / §3.4 so archived memories may be recreated with identical content (M1-12).
    dedupe_hash BLOB NOT NULL,
    UNIQUE (memory_id, id),
    CHECK (valid_from IS NULL OR valid_to IS NULL OR valid_to > valid_from)
) STRICT;

CREATE INDEX ix_mv_session ON memory_versions(provider, native_session_id);
CREATE INDEX ix_mv_memory_time ON memory_versions(memory_id, recorded_at);
CREATE INDEX ix_mv_dedupe_hash ON memory_versions(dedupe_hash);
CREATE INDEX ix_mv_supersedes
ON memory_versions(supersedes_memory_id, memory_id)
WHERE supersedes_memory_id IS NOT NULL;
CREATE INDEX ix_mv_origin_project
ON memory_versions(origin_project_id, memory_id)
WHERE origin_project_id IS NOT NULL;
CREATE INDEX ix_mv_provider_recorded
ON memory_versions(provider, recorded_at)
WHERE provider IS NOT NULL;

CREATE TRIGGER memory_versions_handoff_expiry
BEFORE INSERT ON memory_versions
WHEN NEW.expires_at IS NULL
  AND (SELECT lifecycle FROM memories WHERE id = NEW.memory_id) = 'handoff'
BEGIN
    SELECT RAISE(ABORT, 'handoff memory version requires expires_at');
END;

CREATE TRIGGER memories_handoff_expiry
BEFORE INSERT ON memories
WHEN NEW.lifecycle = 'handoff'
  AND EXISTS (
      SELECT 1 FROM memory_versions
      WHERE memory_id = NEW.id AND expires_at IS NULL
  )
BEGIN
    SELECT RAISE(ABORT, 'handoff memory requires expires_at on all versions');
END;

CREATE TRIGGER memories_handoff_expiry_update
BEFORE UPDATE OF lifecycle ON memories
WHEN NEW.lifecycle = 'handoff'
  AND EXISTS (
      SELECT 1 FROM memory_versions
      WHERE memory_id = NEW.id AND expires_at IS NULL
  )
BEGIN
    SELECT RAISE(ABORT, 'handoff memory requires expires_at on all versions');
END;

CREATE TRIGGER memory_versions_immutable
BEFORE UPDATE ON memory_versions
BEGIN
    SELECT RAISE(ABORT, 'memory_versions is immutable');
END;

CREATE TABLE memory_reviews (
    seq INTEGER PRIMARY KEY AUTOINCREMENT,
    id TEXT NOT NULL UNIQUE,
    memory_id TEXT NOT NULL REFERENCES memories(id) ON DELETE CASCADE,
    version_id TEXT NOT NULL,
    action TEXT NOT NULL CHECK (action IN (
        'approve', 'dismiss', 'auto_verify', 'revoke',
        'pin', 'unpin', 'archive', 'propose_archive', 'dismiss_archive',
        'apply_supersede', 'decline_supersede', 'restore'
    )),
    actor TEXT NOT NULL CHECK (actor IN ('human', 'agent', 'daemon')),
    content_hash BLOB NOT NULL,
    reason TEXT,
    recorded_at INTEGER NOT NULL,
    FOREIGN KEY (memory_id, version_id) REFERENCES memory_versions(memory_id, id) ON DELETE CASCADE,
    CHECK (action NOT IN ('approve', 'dismiss', 'pin', 'unpin', 'restore', 'dismiss_archive', 'decline_supersede') OR actor = 'human'),
    CHECK (action <> 'auto_verify' OR actor = 'daemon'),
    CHECK (action <> 'revoke' OR actor IN ('human', 'daemon')),
    CHECK (action <> 'propose_archive' OR actor = 'agent'),
    CHECK (action <> 'apply_supersede' OR actor IN ('human', 'agent'))
) STRICT;

CREATE INDEX ix_reviews_memory ON memory_reviews(memory_id, seq DESC);
CREATE INDEX ix_reviews_propose_archive
ON memory_reviews(memory_id)
WHERE action = 'propose_archive';
CREATE INDEX ix_reviews_version_action
ON memory_reviews(memory_id, version_id, action, actor);

CREATE TABLE memory_evidence (
    version_id TEXT NOT NULL REFERENCES memory_versions(id) ON DELETE CASCADE,
    ord INTEGER NOT NULL,
    quote TEXT,
    event_id TEXT REFERENCES events(id) ON DELETE SET NULL,
    source_state TEXT NOT NULL CHECK (source_state IN (
        'pending', 'matched', 'ambiguous', 'unmatched', 'stale', 'purged'
    )),
    evidence_stamp BLOB,
    span_start INTEGER,
    span_end INTEGER,
    denial_reasons TEXT CHECK (
        denial_reasons IS NULL
        OR (json_valid(denial_reasons) AND json_type(denial_reasons) = 'array')
    ),
    gate_version INTEGER,
    stale_reviewed_at INTEGER,
    checked_at INTEGER,
    PRIMARY KEY (version_id, ord),
    CHECK (source_state <> 'matched' OR (event_id IS NOT NULL AND evidence_stamp IS NOT NULL AND span_start IS NOT NULL AND span_end IS NOT NULL)),
    CHECK ((span_start IS NULL) = (span_end IS NULL)),
    CHECK (span_start IS NULL OR (span_start >= 0 AND span_end > span_start)),
    CHECK (source_state <> 'purged' OR (
        event_id IS NULL
        AND quote IS NULL
        AND evidence_stamp IS NULL
        AND span_start IS NULL
        AND span_end IS NULL
        AND denial_reasons IS NULL
        AND gate_version IS NULL
        AND stale_reviewed_at IS NULL
    ))
) STRICT, WITHOUT ROWID;

CREATE INDEX ix_evidence_event ON memory_evidence(event_id);
CREATE INDEX ix_evidence_stale
ON memory_evidence(version_id)
WHERE source_state IN ('stale', 'ambiguous', 'unmatched') AND stale_reviewed_at IS NULL;
CREATE INDEX ix_evidence_pending
ON memory_evidence(version_id)
WHERE source_state = 'pending';

CREATE TRIGGER memory_evidence_purged_terminal
BEFORE UPDATE ON memory_evidence
WHEN OLD.source_state = 'purged'
BEGIN
    SELECT RAISE(ABORT, 'purged memory_evidence is terminal');
END;

CREATE TRIGGER events_purge_evidence
BEFORE DELETE ON events
BEGIN
    UPDATE memory_evidence
    SET quote = NULL,
        evidence_stamp = NULL,
        span_start = NULL,
        span_end = NULL,
        denial_reasons = NULL,
        gate_version = NULL,
        stale_reviewed_at = NULL,
        source_state = 'purged',
        event_id = NULL
    WHERE event_id = OLD.id
      AND source_state <> 'purged';
END;

CREATE TABLE memory_refs (
    version_id TEXT NOT NULL REFERENCES memory_versions(id) ON DELETE CASCADE,
    kind TEXT NOT NULL CHECK (kind IN ('tag', 'file', 'repo', 'command', 'symbol', 'url')),
    value TEXT NOT NULL,
    PRIMARY KEY (version_id, kind, value)
) STRICT, WITHOUT ROWID;

CREATE INDEX ix_refs_lookup ON memory_refs(kind, value);

CREATE TABLE idempotency_keys (
    provider TEXT NOT NULL,
    native_session_id TEXT NOT NULL,
    project_id TEXT NOT NULL,
    key_hash BLOB NOT NULL,
    request_hash BLOB NOT NULL,
    memory_id TEXT NOT NULL REFERENCES memories(id) ON DELETE CASCADE,
    version_id TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    PRIMARY KEY (provider, native_session_id, project_id, key_hash),
    FOREIGN KEY (memory_id, version_id) REFERENCES memory_versions(memory_id, id) ON DELETE CASCADE
) STRICT, WITHOUT ROWID;

CREATE INDEX ix_idempotency_created ON idempotency_keys(created_at);
CREATE INDEX ix_idempotency_version ON idempotency_keys(memory_id, version_id);

CREATE TABLE ingest_issues (
    id INTEGER PRIMARY KEY,
    source_id INTEGER NOT NULL REFERENCES sources(id) ON DELETE CASCADE,
    native_session_id TEXT,
    position TEXT NOT NULL,
    reason TEXT NOT NULL,
    line_type TEXT,
    shape TEXT,
    byte_len INTEGER NOT NULL,
    parser_version INTEGER NOT NULL,
    created_at INTEGER NOT NULL,
    expires_at INTEGER NOT NULL,
    UNIQUE (source_id, position, reason)
) STRICT;

CREATE INDEX ix_ingest_issues_expires ON ingest_issues(expires_at);
CREATE INDEX ix_ingest_issues_reason ON ingest_issues(reason);
CREATE INDEX ix_ingest_issues_session
ON ingest_issues(native_session_id)
WHERE native_session_id IS NOT NULL;

CREATE TABLE change_log (
    seq INTEGER PRIMARY KEY AUTOINCREMENT,
    entity TEXT NOT NULL CHECK (entity IN ('event', 'memory')),
    entity_id TEXT NOT NULL,
    op TEXT NOT NULL CHECK (op IN ('upsert', 'delete')),
    nonce BLOB NOT NULL DEFAULT (randomblob(16)) CHECK (length(nonce) = 16)
) STRICT;

CREATE INDEX ix_change_log_event_upserts
ON change_log(seq)
WHERE entity = 'event' AND op = 'upsert';
