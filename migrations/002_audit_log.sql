-- NZM audit trail: records significant lifecycle and coordination events.

CREATE TABLE IF NOT EXISTS audit_log (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    timestamp   TEXT NOT NULL,
    event_type  TEXT NOT NULL,
    session_name TEXT,
    payload     TEXT,
    actor       TEXT NOT NULL DEFAULT 'user'
);
