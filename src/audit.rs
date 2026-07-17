//! Audit trail module for NZM.
//!
//! Records significant lifecycle and coordination events (session spawns,
//! agent starts, checkpoints, etc.) into a durable SQLite-backed log.

use chrono::{DateTime, Utc};
use rusqlite::params;
use serde::{Deserialize, Serialize};
use strum::{AsRefStr, Display, EnumString};
use thiserror::Error;

use crate::registry::Registry;

// ---------------------------------------------------------------------------
// Event type enum
// ---------------------------------------------------------------------------

/// Variants of auditable events in the NZM lifecycle.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Display, EnumString, AsRefStr)]
#[strum(serialize_all = "snake_case")]
#[serde(rename_all = "snake_case")]
pub enum EventType {
    SessionSpawned,
    SessionKilled,
    AgentStarted,
    AgentStopped,
    MessageSent,
    CheckpointSaved,
    CheckpointRestored,
}

// ---------------------------------------------------------------------------
// Audit event
// ---------------------------------------------------------------------------

/// A single auditable event record.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuditEvent {
    /// RFC 3339 timestamp of when the event occurred.
    pub timestamp: DateTime<Utc>,
    /// The kind of event.
    pub event_type: EventType,
    /// The session this event relates to, if any.
    pub session_name: Option<String>,
    /// Arbitrary JSON-serialised event-specific data.
    pub payload: Option<String>,
    /// Who or what triggered the event.
    pub actor: String,
}

impl AuditEvent {
    /// Create a new audit event with sensible defaults.
    ///
    /// Only the event type is required. Timestamp defaults to now,
    /// session_name and payload default to None, and actor defaults to
    /// `"user"`.
    pub fn new(event_type: EventType) -> Self {
        Self {
            timestamp: Utc::now(),
            event_type,
            session_name: None,
            payload: None,
            actor: "user".to_string(),
        }
    }
}

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

/// Errors produced by the audit module.
#[derive(Debug, Error)]
pub enum AuditError {
    /// A rusqlite / SQLite error.
    #[error("database error: {0}")]
    Database(#[from] rusqlite::Error),

    /// Failed to deserialise a payload or event type from a stored row.
    #[error("deserialisation error: {0}")]
    Deserialisation(String),
}

/// Convenience alias for audit results.
pub type Result<T> = std::result::Result<T, AuditError>;

// ---------------------------------------------------------------------------
// Audit log
// ---------------------------------------------------------------------------

/// Facade for reading and writing audit events against a [`Registry`]'s
/// SQLite connection.
pub struct AuditLog<'a> {
    conn: &'a rusqlite::Connection,
}

impl<'a> AuditLog<'a> {
    /// Create an `AuditLog` backed by the given [`Registry`]'s connection.
    pub fn new(registry: &'a Registry) -> Self {
        Self {
            conn: registry.connection(),
        }
    }

    /// Append an audit event to the `audit_log` table.
    pub fn append(&self, event: &AuditEvent) -> Result<()> {
        self.conn.execute(
            "INSERT INTO audit_log (timestamp, event_type, session_name, payload, actor)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                event.timestamp.to_rfc3339(),
                event.event_type.as_ref(),
                event.session_name,
                event.payload,
                event.actor,
            ],
        )?;
        Ok(())
    }

    /// Query recent audit events, optionally filtered by session name.
    ///
    /// Returns up to `limit` events ordered by descending timestamp (most
    /// recent first).
    pub fn query(&self, session_name: Option<&str>, limit: usize) -> Result<Vec<AuditEvent>> {
        let rows: Vec<AuditEvent> = match session_name {
            Some(name) => {
                let mut stmt = self.conn.prepare(
                    "SELECT timestamp, event_type, session_name, payload, actor
                     FROM audit_log
                     WHERE session_name = ?1
                     ORDER BY timestamp DESC
                     LIMIT ?2",
                )?;
                stmt.query_map(params![name, limit as i64], |row| row_to_audit_event(row))?
                    .collect::<std::result::Result<Vec<_>, _>>()?
            }
            None => {
                let mut stmt = self.conn.prepare(
                    "SELECT timestamp, event_type, session_name, payload, actor
                     FROM audit_log
                     ORDER BY timestamp DESC
                     LIMIT ?1",
                )?;
                stmt.query_map(params![limit as i64], |row| row_to_audit_event(row))?
                    .collect::<std::result::Result<Vec<_>, _>>()?
            }
        };

        Ok(rows)
    }

    /// Query recent audit events filtered by event type.
    ///
    /// Returns up to `limit` events ordered by descending timestamp.
    pub fn query_by_type(&self, event_type: &EventType, limit: usize) -> Result<Vec<AuditEvent>> {
        let mut stmt = self.conn.prepare(
            "SELECT timestamp, event_type, session_name, payload, actor
             FROM audit_log
             WHERE event_type = ?1
             ORDER BY timestamp DESC
             LIMIT ?2",
        )?;

        let rows: Vec<AuditEvent> = stmt
            .query_map(params![event_type.as_ref(), limit as i64], |row| {
                row_to_audit_event(row)
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;

        Ok(rows)
    }
}

// ---------------------------------------------------------------------------
// Row-mapping helper
// ---------------------------------------------------------------------------

fn row_to_audit_event(row: &rusqlite::Row<'_>) -> rusqlite::Result<AuditEvent> {
    let timestamp_str: String = row.get(0)?;
    let event_type_str: String = row.get(1)?;
    let session_name: Option<String> = row.get(2)?;
    let payload: Option<String> = row.get(3)?;
    let actor: String = row.get(4)?;

    let timestamp = DateTime::parse_from_rfc3339(&timestamp_str)
        .map(|dt| dt.to_utc())
        .map_err(|e| {
            rusqlite::Error::FromSqlConversionFailure(
                timestamp_str.len(),
                rusqlite::types::Type::Text,
                Box::new(e),
            )
        })?;

    let event_type = event_type_str.parse::<EventType>().map_err(|_| {
        rusqlite::Error::FromSqlConversionFailure(
            event_type_str.len(),
            rusqlite::types::Type::Text,
            Box::new(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("unknown event type: {event_type_str}"),
            )),
        )
    })?;

    Ok(AuditEvent {
        timestamp,
        event_type,
        session_name,
        payload,
        actor,
    })
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::registry::Registry;
    use chrono::Utc;
    use std::thread;
    use std::time::Duration;

    fn fresh_registry() -> Registry {
        Registry::open_in_memory().expect("in-memory registry should open")
    }

    #[test]
    fn append_and_query_all() {
        let reg = fresh_registry();
        let audit = AuditLog::new(&reg);

        let ev = AuditEvent {
            event_type: EventType::SessionSpawned,
            session_name: Some("alpha".into()),
            ..AuditEvent::new(EventType::SessionSpawned)
        };
        audit.append(&ev).unwrap();

        let events = audit.query(None, 10).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event_type, EventType::SessionSpawned);
        assert_eq!(events[0].session_name.as_deref(), Some("alpha"));
        assert_eq!(events[0].actor, "user");
    }

    #[test]
    fn append_and_query_by_session() {
        let reg = fresh_registry();
        let audit = AuditLog::new(&reg);

        audit
            .append(&AuditEvent {
                event_type: EventType::SessionSpawned,
                session_name: Some("alpha".into()),
                ..AuditEvent::new(EventType::SessionSpawned)
            })
            .unwrap();

        audit
            .append(&AuditEvent {
                event_type: EventType::SessionSpawned,
                session_name: Some("beta".into()),
                ..AuditEvent::new(EventType::SessionSpawned)
            })
            .unwrap();

        let alpha = audit.query(Some("alpha"), 10).unwrap();
        assert_eq!(alpha.len(), 1);
        assert_eq!(alpha[0].session_name.as_deref(), Some("alpha"));

        let beta = audit.query(Some("beta"), 10).unwrap();
        assert_eq!(beta.len(), 1);
        assert_eq!(beta[0].session_name.as_deref(), Some("beta"));

        let none = audit.query(Some("ghost"), 10).unwrap();
        assert!(none.is_empty());
    }

    #[test]
    fn query_by_type() {
        let reg = fresh_registry();
        let audit = AuditLog::new(&reg);

        audit
            .append(&AuditEvent {
                event_type: EventType::AgentStarted,
                actor: "system".into(),
                ..AuditEvent::new(EventType::AgentStarted)
            })
            .unwrap();

        audit
            .append(&AuditEvent::new(EventType::AgentStopped))
            .unwrap();

        audit
            .append(&AuditEvent {
                event_type: EventType::AgentStarted,
                actor: "system".into(),
                ..AuditEvent::new(EventType::AgentStarted)
            })
            .unwrap();

        let started = audit.query_by_type(&EventType::AgentStarted, 10).unwrap();
        assert_eq!(started.len(), 2);
        assert!(
            started
                .iter()
                .all(|e| e.event_type == EventType::AgentStarted)
        );

        let stopped = audit.query_by_type(&EventType::AgentStopped, 10).unwrap();
        assert_eq!(stopped.len(), 1);
    }

    #[test]
    fn query_respects_limit() {
        let reg = fresh_registry();
        let audit = AuditLog::new(&reg);

        for _ in 0..5 {
            audit
                .append(&AuditEvent::new(EventType::MessageSent))
                .unwrap();
        }

        let limited = audit.query(None, 3).unwrap();
        assert_eq!(limited.len(), 3);
    }

    #[test]
    fn ordering_is_most_recent_first() {
        let reg = fresh_registry();
        let audit = AuditLog::new(&reg);

        let t1 = Utc::now();
        audit
            .append(&AuditEvent {
                timestamp: t1,
                event_type: EventType::CheckpointSaved,
                ..AuditEvent::new(EventType::CheckpointSaved)
            })
            .unwrap();

        // Small sleep to ensure different timestamp
        thread::sleep(Duration::from_millis(10));

        let t2 = Utc::now();
        audit
            .append(&AuditEvent {
                timestamp: t2,
                event_type: EventType::CheckpointRestored,
                ..AuditEvent::new(EventType::CheckpointRestored)
            })
            .unwrap();

        let events = audit.query(None, 10).unwrap();
        assert_eq!(events.len(), 2);
        // Most recent first.
        assert_eq!(events[0].event_type, EventType::CheckpointRestored);
        assert_eq!(events[1].event_type, EventType::CheckpointSaved);
    }

    #[test]
    fn payload_round_trips() {
        let reg = fresh_registry();
        let audit = AuditLog::new(&reg);

        let payload = serde_json::json!({"reason": "timeout", "exit_code": 137}).to_string();

        audit
            .append(&AuditEvent {
                event_type: EventType::SessionKilled,
                session_name: Some("doomed".into()),
                payload: Some(payload.clone()),
                actor: "automation".into(),
                ..AuditEvent::new(EventType::SessionKilled)
            })
            .unwrap();

        let events = audit.query(None, 10).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].payload.as_deref(), Some(payload.as_str()));
        assert_eq!(events[0].actor, "automation");

        // Verify the payload parses back as valid JSON.
        let parsed: serde_json::Value =
            serde_json::from_str(events[0].payload.as_deref().unwrap()).unwrap();
        assert_eq!(parsed["reason"], "timeout");
        assert_eq!(parsed["exit_code"], 137);
    }

    #[test]
    fn nullable_fields() {
        let reg = fresh_registry();
        let audit = AuditLog::new(&reg);

        // Event with no session and no payload — both NULL-able.
        audit
            .append(&AuditEvent::new(EventType::MessageSent))
            .unwrap();

        let events = audit.query(None, 10).unwrap();
        assert_eq!(events.len(), 1);
        assert!(events[0].session_name.is_none());
        assert!(events[0].payload.is_none());
    }

    #[test]
    fn default_actor_is_user() {
        let ev = AuditEvent::new(EventType::SessionSpawned);
        assert_eq!(ev.actor, "user");
    }

    #[test]
    fn all_event_types_round_trip() {
        let reg = fresh_registry();
        let audit = AuditLog::new(&reg);

        let all_types = vec![
            EventType::SessionSpawned,
            EventType::SessionKilled,
            EventType::AgentStarted,
            EventType::AgentStopped,
            EventType::MessageSent,
            EventType::CheckpointSaved,
            EventType::CheckpointRestored,
        ];

        for et in &all_types {
            audit.append(&AuditEvent::new(et.clone())).unwrap();
        }

        for et in &all_types {
            let found = audit.query_by_type(et, 1).unwrap();
            assert_eq!(found.len(), 1, "expected one event for {:?}", et);
            assert_eq!(&found[0].event_type, et);
        }
    }
}
