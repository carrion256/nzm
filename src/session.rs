//! Session lifecycle management.
//!
//! Defines [`Session`], [`SessionStatus`], and [`SessionManager`] for
//! creating, destroying, and inspecting named zellij sessions that host
//! multiple agent panes.

use chrono::{DateTime, Utc};
use derive_more::Display;
use derive_new::new;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

use crate::agent::Agent;
use crate::zellij::{ZellijClient, ZellijError};

// ---------------------------------------------------------------------------
// SessionStatus
// ---------------------------------------------------------------------------

/// Lifecycle status of a managed session.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Display,
)]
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

// ---------------------------------------------------------------------------
// SessionManager
// ---------------------------------------------------------------------------

/// Manages session lifecycle by delegating to a [`ZellijClient`].
///
/// `SessionManager` is the high-level interface for creating, destroying, and
/// listing sessions. It wraps the low-level zellij transport and produces
/// [`Session`] domain objects.
pub struct SessionManager {
    client: ZellijClient,
}

impl SessionManager {
    /// Create a new manager backed by the given zellij client.
    pub fn new(client: ZellijClient) -> Self {
        Self { client }
    }

    /// Spawn a new zellij session and return a [`Session`] record.
    ///
    /// The session is created in [`SessionStatus::Running`]. Agents must be
    /// added separately after creation.
    pub fn create_session(
        &self,
        name: &str,
        layout_path: Option<&std::path::Path>,
    ) -> Result<Session, ZellijError> {
        self.client.create_session(name, layout_path)?;
        Ok(Session::new(
            name.to_string(),
            layout_path.map(|p| p.to_path_buf()),
            Utc::now(),
            SessionStatus::Running,
        ))
    }

    /// Kill a running zellij session by name.
    pub fn destroy_session(&self, name: &str) -> Result<(), ZellijError> {
        self.client.kill_session(name)
    }

    /// List the names of all active zellij sessions.
    pub fn list_sessions(&self) -> Result<Vec<String>, ZellijError> {
        self.client.list_sessions()
    }

    /// Check whether a zellij session with the given name exists.
    pub fn session_exists(&self, name: &str) -> Result<bool, ZellijError> {
        self.client.session_exists(name)
    }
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
        let session = Session::new(
            "test-session".into(),
            None,
            now,
            SessionStatus::Running,
        );
        assert_eq!(session.name, "test-session");
        assert!(session.agents.is_empty());
        assert!(session.layout_path.is_none());
        assert_eq!(session.status, SessionStatus::Running);
    }
}
