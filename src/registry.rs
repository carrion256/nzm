//! SQLite-backed session and agent registry.
//!
//! Provides durable storage for sessions and agents via a local SQLite
//! database. Schema is managed through forward-only migrations using
//! `rusqlite_migration`.

use chrono::{DateTime, Utc};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use rusqlite_migration::{M, Migrations};
use std::path::{Path, PathBuf};
use thiserror::Error;
use uuid::Uuid;

use crate::agent::{Agent, AgentStatus, AgentType};
use crate::session::{Session, SessionStatus};

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

/// Errors produced by the registry layer.
#[derive(Debug, Error)]
pub enum RegistryError {
    /// A rusqlite / SQLite error.
    #[error("database error: {0}")]
    Database(#[from] rusqlite::Error),

    /// A schema migration failure.
    #[error("migration error: {0}")]
    Migration(#[from] rusqlite_migration::Error),

    /// A requested session was not found.
    #[error("session not found: {0}")]
    SessionNotFound(String),

    /// The registry changed after a reconciliation plan was computed; the
    /// plan is stale and must be recomputed before applying.
    #[error("registry changed concurrently; reconciliation plan is stale")]
    ConcurrentModification,

    /// An internal invariant violation while applying a reconciliation diff.
    #[error("internal error: {0}")]
    Internal(String),
}

/// Convenience alias used throughout the crate.
pub type Result<T> = std::result::Result<T, RegistryError>;

// ---------------------------------------------------------------------------
// Migrations
// ---------------------------------------------------------------------------

fn migrations() -> Migrations<'static> {
    Migrations::new(vec![
        M::up(include_str!("../migrations/001_initial.sql")),
        M::up(include_str!("../migrations/002_audit_log.sql")),
    ])
}

// ---------------------------------------------------------------------------
// Registry
// ---------------------------------------------------------------------------

/// Persistent, SQLite-backed store for sessions and agents.
///
/// Open a registry with [`Registry::open`], then use the accessor methods to
/// persist and retrieve domain objects. The database schema is created
/// automatically on first open via forward-only migrations.
pub struct Registry {
    conn: Connection,
}

impl Registry {
    // -----------------------------------------------------------------------
    // Opening
    // -----------------------------------------------------------------------

    /// Open (or create) the registry database at `path` and run any pending
    /// migrations.
    pub fn open(path: &Path) -> Result<Self> {
        let mut conn = Connection::open(path)?;
        conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA foreign_keys=ON;")?;
        migrations().to_latest(&mut conn)?;
        Ok(Self { conn })
    }

    /// Open an in-memory registry (useful for tests).
    pub fn open_in_memory() -> Result<Self> {
        let mut conn = Connection::open_in_memory()?;
        conn.execute_batch("PRAGMA foreign_keys=ON;")?;
        migrations().to_latest(&mut conn)?;
        Ok(Self { conn })
    }

    // -----------------------------------------------------------------------
    // Session CRUD
    // -----------------------------------------------------------------------

    /// Insert a session record, or update its mutable fields if it exists.
    ///
    /// This persists the session metadata **without** its in-memory `agents`
    /// list.  Use [`Registry::save_agent`] to persist individual agents.
    ///
    /// `INSERT OR REPLACE` would delete the row and cascade-wipe existing
    /// agents, so this upserts instead.
    pub fn save_session(&self, session: &Session) -> Result<()> {
        save_session_on(&self.conn, session)
    }

    /// Load a single session by name, including its agents.
    ///
    /// Returns `Ok(None)` when no session with the given name exists.
    pub fn load_session(&self, name: &str) -> Result<Option<Session>> {
        let session: Option<Session> = self
            .conn
            .query_row(
                "SELECT name, layout_path, status, created_at FROM sessions WHERE name = ?1",
                params![name],
                |row| {
                    let s: Session = row_to_session(row)?;
                    Ok(s)
                },
            )
            .optional()?;

        match session {
            Some(mut s) => {
                s.agents = self.load_agents(name)?;
                Ok(Some(s))
            }
            None => Ok(None),
        }
    }

    /// List all sessions, each populated with its agents.
    ///
    /// Agent loading is strict: a failure to read any session's agents
    /// propagates as an error instead of being masked as an agentless list.
    pub fn list_sessions(&self) -> Result<Vec<Session>> {
        list_sessions_on(&self.conn)
    }

    /// Delete a session and (via `ON DELETE CASCADE`) all of its agents.
    pub fn delete_session(&self, name: &str) -> Result<()> {
        let rows = self
            .conn
            .execute("DELETE FROM sessions WHERE name = ?1", params![name])?;
        if rows == 0 {
            return Err(RegistryError::SessionNotFound(name.to_string()));
        }
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Agent CRUD
    // -----------------------------------------------------------------------

    /// Insert or replace a single agent record.
    pub fn save_agent(&self, agent: &Agent) -> Result<()> {
        save_agent_on(&self.conn, agent)
    }

    /// Load all agents belonging to the given session.
    pub fn load_agents(&self, session_name: &str) -> Result<Vec<Agent>> {
        load_agents_on(&self.conn, session_name)
    }

    // -----------------------------------------------------------------------
    // Reconciliation
    // -----------------------------------------------------------------------

    /// Atomically apply a precomputed reconciliation diff.
    ///
    /// `snapshot` must be the registry state the diff was computed from;
    /// `session_replacements` and `agent_replacements` must be complete rows
    /// (one per changed record) derived from that snapshot, keyed by the
    /// unique session name / agent id — never inferred from non-unique
    /// labels. Inside a single immediate write transaction the complete
    /// normalized snapshot is reloaded and compared; on any difference the
    /// transaction is rolled back with
    /// [`RegistryError::ConcurrentModification`] and nothing is written.
    /// When the snapshot still matches, all replacements are applied and
    /// the transaction commits.
    ///
    /// The transaction performs no Zellij CLI calls; the caller returns its
    /// report only after this method commits.
    pub(crate) fn apply_reconciliation(
        &self,
        snapshot: &[Session],
        session_replacements: &[Session],
        agent_replacements: &[Agent],
    ) -> Result<()> {
        let tx = rusqlite::Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        {
            let current = list_sessions_on(&tx)?;
            if normalized_snapshot(&current) != normalized_snapshot(snapshot) {
                // Dropping the transaction rolls back; nothing is written and
                // the concurrent write is preserved.
                return Err(RegistryError::ConcurrentModification);
            }
            for session in session_replacements {
                if !snapshot.iter().any(|s| s.name == session.name) {
                    return Err(RegistryError::Internal(format!(
                        "replacement for unknown session '{}'",
                        session.name
                    )));
                }
                save_session_on(&tx, session)?;
            }
            for agent in agent_replacements {
                if !snapshot
                    .iter()
                    .any(|s| s.agents.iter().any(|a| a.id == agent.id))
                {
                    return Err(RegistryError::Internal(format!(
                        "replacement for unknown agent '{}'",
                        agent.id
                    )));
                }
                save_agent_on(&tx, agent)?;
            }
        }
        tx.commit()?;
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Row-mapping helpers
// ---------------------------------------------------------------------------

fn row_to_session(row: &rusqlite::Row<'_>) -> rusqlite::Result<Session> {
    let name: String = row.get(0)?;
    let layout_path: Option<String> = row.get(1)?;
    let status_str: String = row.get(2)?;
    let created_at_str: String = row.get(3)?;

    let status = parse_session_status(&status_str);
    let created_at = parse_datetime(&created_at_str)?;

    Ok(Session::new(
        name,
        layout_path.map(PathBuf::from),
        created_at,
        status,
    ))
}

fn row_to_agent(row: &rusqlite::Row<'_>) -> rusqlite::Result<Agent> {
    let id_str: String = row.get(0)?;
    let agent_type_str: String = row.get(1)?;
    let label: String = row.get(2)?;
    let zellij_pane_id: Option<u64> = row.get(3)?;
    let session_name: String = row.get(4)?;
    let status_str: String = row.get(5)?;
    let created_at_str: String = row.get(6)?;

    let id = Uuid::parse_str(&id_str).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(
            id_str.len(),
            rusqlite::types::Type::Text,
            Box::new(e),
        )
    })?;
    let agent_type = parse_agent_type(&agent_type_str);
    let status = parse_agent_status(&status_str);
    let created_at = parse_datetime(&created_at_str)?;

    Ok(Agent::new(
        id,
        agent_type,
        label,
        zellij_pane_id,
        session_name,
        status,
        created_at,
    ))
}

fn parse_datetime(s: &str) -> rusqlite::Result<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(s)
        .map(|dt| dt.to_utc())
        .map_err(|e| {
            rusqlite::Error::FromSqlConversionFailure(
                s.len(),
                rusqlite::types::Type::Text,
                Box::new(e),
            )
        })
}

fn parse_session_status(s: &str) -> SessionStatus {
    match s {
        "Running" => SessionStatus::Running,
        "Stopped" => SessionStatus::Stopped,
        "Detached" => SessionStatus::Detached,
        _ => SessionStatus::Stopped, // safe default
    }
}

fn parse_agent_status(s: &str) -> AgentStatus {
    match s {
        "Idle" => AgentStatus::Idle,
        "Busy" => AgentStatus::Busy,
        "Waiting" => AgentStatus::Waiting,
        "Error" => AgentStatus::Error,
        "Stopped" => AgentStatus::Stopped,
        _ => AgentStatus::Unknown,
    }
}

fn parse_agent_type(s: &str) -> AgentType {
    use std::str::FromStr;
    AgentType::from_str(s).unwrap_or(AgentType::Shell)
}

// ---------------------------------------------------------------------------
// Connection-scoped helpers
// ---------------------------------------------------------------------------
//
// These operate on an arbitrary `&Connection` so the same SQL lives in one
// place for both the public CRUD methods and the reconciliation transaction.

fn save_session_on(conn: &Connection, session: &Session) -> Result<()> {
    conn.execute(
        "INSERT INTO sessions (name, layout_path, status, created_at)
         VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(name) DO UPDATE SET
             layout_path = excluded.layout_path,
             status = excluded.status,
             created_at = excluded.created_at",
        params![
            session.name,
            session
                .layout_path
                .as_ref()
                .map(|p| p.to_string_lossy().into_owned()),
            session.status.to_string(),
            session.created_at.to_rfc3339(),
        ],
    )?;
    Ok(())
}

fn save_agent_on(conn: &Connection, agent: &Agent) -> Result<()> {
    conn.execute(
        "INSERT OR REPLACE INTO agents
         (id, agent_type, label, zellij_pane_id, session_name, status, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            agent.id.to_string(),
            agent.agent_type.to_string(),
            agent.label,
            agent.zellij_pane_id,
            agent.session_name,
            agent.status.to_string(),
            agent.created_at.to_rfc3339(),
        ],
    )?;
    Ok(())
}

fn list_sessions_on(conn: &Connection) -> Result<Vec<Session>> {
    let mut stmt =
        conn.prepare("SELECT name, layout_path, status, created_at FROM sessions ORDER BY name")?;

    let sessions = stmt
        .query_map([], row_to_session)?
        .collect::<std::result::Result<Vec<_>, _>>()?;

    // Attach agents to each session. A failed agent read aborts the whole
    // listing instead of masquerading as an agentless session.
    let mut populated = Vec::with_capacity(sessions.len());
    for mut session in sessions {
        session.agents = load_agents_on(conn, &session.name)?;
        populated.push(session);
    }
    Ok(populated)
}

fn load_agents_on(conn: &Connection, session_name: &str) -> Result<Vec<Agent>> {
    let mut stmt = conn.prepare(
        "SELECT id, agent_type, label, zellij_pane_id, session_name, status, created_at
         FROM agents WHERE session_name = ?1 ORDER BY created_at",
    )?;

    let agents = stmt
        .query_map(params![session_name], row_to_agent)?
        .collect::<std::result::Result<Vec<_>, _>>()?;

    Ok(agents)
}

// ---------------------------------------------------------------------------
// Snapshot comparison helpers
// ---------------------------------------------------------------------------

/// Comparable copy of an agent used for reconciliation snapshot checks.
#[derive(Debug, Clone, PartialEq, Eq)]
struct AgentSnapshot {
    id: Uuid,
    agent_type: AgentType,
    label: String,
    zellij_pane_id: Option<u64>,
    session_name: String,
    status: AgentStatus,
    created_at: DateTime<Utc>,
}

/// Comparable copy of a session (including its agents) for snapshot checks.
#[derive(Debug, Clone, PartialEq, Eq)]
struct SessionSnapshot {
    name: String,
    layout_path: Option<PathBuf>,
    status: SessionStatus,
    created_at: DateTime<Utc>,
    agents: Vec<AgentSnapshot>,
}

/// Deterministic, canonical form of a registry snapshot for equality checks.
///
/// Sessions are ordered by name and agents by id, so the comparison is
/// independent of SQL row ordering.
fn normalized_snapshot(sessions: &[Session]) -> Vec<SessionSnapshot> {
    let mut out: Vec<SessionSnapshot> = sessions
        .iter()
        .map(|s| SessionSnapshot {
            name: s.name.clone(),
            layout_path: s.layout_path.clone(),
            status: s.status,
            created_at: s.created_at,
            agents: s
                .agents
                .iter()
                .map(|a| AgentSnapshot {
                    id: a.id,
                    agent_type: a.agent_type,
                    label: a.label.clone(),
                    zellij_pane_id: a.zellij_pane_id,
                    session_name: a.session_name.clone(),
                    status: a.status,
                    created_at: a.created_at,
                })
                .collect(),
        })
        .collect();
    out.sort_by(|a, b| a.name.cmp(&b.name));
    for session in &mut out {
        session.agents.sort_by_key(|a| a.id);
    }
    out
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::AgentType;
    use crate::session::SessionStatus;
    use chrono::Utc;
    use uuid::Uuid;

    fn fresh_registry() -> Registry {
        Registry::open_in_memory().expect("in-memory registry should open")
    }

    #[test]
    fn save_and_load_session() {
        let db = fresh_registry();
        let now = Utc::now();
        let session = Session::new("test".into(), None, now, SessionStatus::Running);

        db.save_session(&session).unwrap();
        let loaded = db.load_session("test").unwrap().unwrap();
        assert_eq!(loaded.name, "test");
        assert_eq!(loaded.status, SessionStatus::Running);
    }

    #[test]
    fn load_nonexistent_session() {
        let db = fresh_registry();
        assert!(db.load_session("nope").unwrap().is_none());
    }

    #[test]
    fn save_and_load_agents() {
        let db = fresh_registry();
        let now = Utc::now();

        let session = Session::new("proj".into(), None, now, SessionStatus::Running);
        db.save_session(&session).unwrap();

        let agent = Agent::new(
            Uuid::new_v4(),
            AgentType::ClaudeCode,
            "backend".into(),
            Some(42),
            "proj".into(),
            AgentStatus::Idle,
            now,
        );
        db.save_agent(&agent).unwrap();

        let loaded = db.load_session("proj").unwrap().unwrap();
        assert_eq!(loaded.agents.len(), 1);
        assert_eq!(loaded.agents[0].agent_type, AgentType::ClaudeCode);
        assert_eq!(loaded.agents[0].zellij_pane_id, Some(42));
    }

    #[test]
    fn save_session_update_keeps_agents() {
        let db = fresh_registry();
        let now = Utc::now();
        let session = Session::new("proj".into(), None, now, SessionStatus::Running);
        db.save_session(&session).unwrap();
        let agent = Agent::new(
            Uuid::new_v4(),
            AgentType::ClaudeCode,
            "backend".into(),
            Some(42),
            "proj".into(),
            AgentStatus::Idle,
            now,
        );
        db.save_agent(&agent).unwrap();

        // Updating an existing session must not cascade-wipe its agents.
        db.save_session(&Session::new(
            "proj".into(),
            Some("layout.kdl".into()),
            now,
            SessionStatus::Stopped,
        ))
        .unwrap();

        let loaded = db.load_session("proj").unwrap().unwrap();
        assert_eq!(loaded.status, SessionStatus::Stopped);
        assert_eq!(loaded.agents.len(), 1);
        assert_eq!(loaded.agents[0].status, AgentStatus::Idle);
        assert_eq!(loaded.agents[0].zellij_pane_id, Some(42));
    }

    #[test]
    fn list_sessions() {
        let db = fresh_registry();
        let now = Utc::now();

        for name in &["alpha", "beta", "gamma"] {
            db.save_session(&Session::new(
                (*name).into(),
                None,
                now,
                SessionStatus::Running,
            ))
            .unwrap();
        }

        let sessions = db.list_sessions().unwrap();
        assert_eq!(sessions.len(), 3);
        let names: Vec<&str> = sessions.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, &["alpha", "beta", "gamma"]);
    }

    #[test]
    fn delete_session_cascades_agents() {
        let db = fresh_registry();
        let now = Utc::now();

        db.save_session(&Session::new(
            "doomed".into(),
            None,
            now,
            SessionStatus::Running,
        ))
        .unwrap();

        db.save_agent(&Agent::new(
            Uuid::new_v4(),
            AgentType::Shell,
            "shell".into(),
            None,
            "doomed".into(),
            AgentStatus::Idle,
            now,
        ))
        .unwrap();

        db.delete_session("doomed").unwrap();
        assert!(db.load_session("doomed").unwrap().is_none());
        assert!(db.load_agents("doomed").unwrap().is_empty());
    }

    #[test]
    fn delete_nonexistent_session() {
        let db = fresh_registry();
        let err = db.delete_session("ghost").unwrap_err();
        assert!(matches!(err, RegistryError::SessionNotFound(_)));
    }

    #[test]
    fn reconciliation_rolls_back_all_writes_on_apply_failure() {
        let db = fresh_registry();
        let now = Utc::now();
        let session = Session::new("doomed".into(), None, now, SessionStatus::Running);
        db.save_session(&session).unwrap();
        let agent = Agent::new(
            Uuid::new_v4(),
            AgentType::Shell,
            "sh".into(),
            Some(3),
            "doomed".into(),
            AgentStatus::Idle,
            now,
        );
        db.save_agent(&agent).unwrap();

        let snapshot = db.list_sessions().unwrap();
        let session_replacement = Session::new("doomed".into(), None, now, SessionStatus::Stopped);
        let agent_replacement = Agent::new(
            agent.id,
            AgentType::Shell,
            "sh".into(),
            None,
            "doomed".into(),
            AgentStatus::Stopped,
            now,
        );

        // Force every agent write to fail after the session write has already
        // happened inside the same transaction; both must roll back together.
        db.conn
            .execute_batch(
                "CREATE TRIGGER fail_agent_write BEFORE INSERT ON agents
                 BEGIN
                     SELECT RAISE(ABORT, 'forced write failure');
                 END",
            )
            .unwrap();

        let err = db
            .apply_reconciliation(&snapshot, &[session_replacement], &[agent_replacement])
            .unwrap_err();
        assert!(matches!(err, RegistryError::Database(_)));

        let loaded = db.load_session("doomed").unwrap().unwrap();
        assert_eq!(loaded.status, SessionStatus::Running);
        assert_eq!(loaded.agents[0].status, AgentStatus::Idle);
        assert_eq!(loaded.agents[0].zellij_pane_id, Some(3));
    }
}
