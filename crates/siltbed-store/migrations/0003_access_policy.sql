CREATE TABLE access_policy (
    singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
    agent_mode TEXT NOT NULL DEFAULT 'full' CHECK (agent_mode IN ('full', 'write_only', 'human_only')),
    require_terminal INTEGER NOT NULL DEFAULT 0 CHECK (require_terminal IN (0, 1)),
    updated_at INTEGER NOT NULL DEFAULT 0
) STRICT, WITHOUT ROWID;

INSERT INTO access_policy(singleton, agent_mode, require_terminal, updated_at)
VALUES (1, 'full', 0, 0);
