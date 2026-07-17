-- NZM initial schema: sessions and agents.

CREATE TABLE IF NOT EXISTS sessions (
    name        TEXT PRIMARY KEY,
    layout_path TEXT,
    status      TEXT NOT NULL,
    created_at  TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS agents (
    id               TEXT PRIMARY KEY,
    agent_type       TEXT NOT NULL,
    label            TEXT NOT NULL,
    zellij_pane_id   INTEGER,
    session_name     TEXT NOT NULL REFERENCES sessions(name) ON DELETE CASCADE,
    status           TEXT NOT NULL,
    created_at       TEXT NOT NULL
);
