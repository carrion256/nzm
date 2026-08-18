//! Persisted session domain types.

use chrono::{DateTime, Utc};
use derive_more::Display;
use derive_new::new;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

use crate::agent::Agent;

// ---------------------------------------------------------------------------
// SessionStatus
// ---------------------------------------------------------------------------

/// Lifecycle status of a managed session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Display)]
#[serde(rename_all = "PascalCase")]
pub enum SessionStatus {
    Running,
    Stopped,
    Detached,
}

// ---------------------------------------------------------------------------
// Session
// ---------------------------------------------------------------------------

/// A named zellij session containing zero or more agent panes.
///
/// Sessions are the top-level grouping unit in NZM. Each session owns a set
/// of [`Agent`] records, has an optional KDL layout path, and tracks its own
/// lifecycle status.
#[derive(Debug, Clone, Serialize, Deserialize, new)]
pub struct Session {
    /// Unique session name (also the zellij session name).
    pub name: String,
    /// Agents currently belonging to this session.
    #[new(default)]
    pub agents: Vec<Agent>,
    /// Path to the KDL layout file used to create this session, if any.
    pub layout_path: Option<PathBuf>,
    /// When this session was created.
    pub created_at: DateTime<Utc>,
    /// Current lifecycle status.
    pub status: SessionStatus,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_status_display() {
        assert_eq!(SessionStatus::Running.to_string(), "Running");
        assert_eq!(SessionStatus::Stopped.to_string(), "Stopped");
        assert_eq!(SessionStatus::Detached.to_string(), "Detached");
    }

    #[test]
    fn session_new() {
        let now = Utc::now();
        let session = Session::new("test-session".into(), None, now, SessionStatus::Running);
        assert_eq!(session.name, "test-session");
        assert!(session.agents.is_empty());
        assert!(session.layout_path.is_none());
        assert_eq!(session.status, SessionStatus::Running);
    }
}
