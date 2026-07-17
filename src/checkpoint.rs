//! Checkpoint save/restore for session state.
//!
//! Provides [`CheckpointManager`] for serializing a [`Session`] (including its
//! agents) to a JSON checkpoint file and restoring it back into a [`Registry`].

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use thiserror::Error;

use crate::registry::Registry;
use crate::session::Session;

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

/// Errors produced by the checkpoint layer.
#[derive(Debug, Error)]
pub enum CheckpointError {
    /// An I/O error reading or writing a checkpoint file.
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    /// A serialization or deserialization failure.
    #[error("serialization error: {0}")]
    Serde(#[from] serde_json::Error),

    /// A registry error during restore.
    #[error("registry error: {0}")]
    Registry(#[from] crate::registry::RegistryError),
}

/// Convenience alias used throughout this module.
pub type Result<T> = std::result::Result<T, CheckpointError>;

// ---------------------------------------------------------------------------
// Checkpoint
// ---------------------------------------------------------------------------

/// A serialized snapshot of a session and its agents.
///
/// The `serialized_state` field contains the full JSON representation of a
/// [`Session`] (which includes its `agents` vector).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Checkpoint {
    /// Name of the session this checkpoint captures.
    pub session_name: String,
    /// JSON-encoded session state (including agents).
    pub serialized_state: String,
    /// When this checkpoint was created.
    pub created_at: DateTime<Utc>,
    /// Optional human-readable label for the checkpoint.
    pub label: Option<String>,
}

// ---------------------------------------------------------------------------
// CheckpointMeta
// ---------------------------------------------------------------------------

/// Lightweight metadata about a checkpoint file, without loading the full
/// serialized state.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CheckpointMeta {
    /// Name of the session this checkpoint captures.
    pub session_name: String,
    /// Optional human-readable label.
    pub label: Option<String>,
    /// When this checkpoint was created.
    pub created_at: DateTime<Utc>,
    /// Path to the checkpoint file on disk.
    pub path: PathBuf,
}

// ---------------------------------------------------------------------------
// CheckpointManager
// ---------------------------------------------------------------------------

/// Manages saving, loading, listing, and restoring session checkpoints.
///
/// Checkpoints are stored as JSON files in a configurable directory with the
/// naming convention `<session_name>-<timestamp>.checkpoint.json`.
pub struct CheckpointManager;

impl CheckpointManager {
    /// Save a session (including its agents) as a checkpoint file.
    ///
    /// The session is serialized to JSON and written to
    /// `dir/<session_name>-<timestamp>.checkpoint.json`. Returns the path to
    /// the newly created file.
    pub fn save(session: &Session, label: Option<&str>, dir: &Path) -> Result<PathBuf> {
        fs::create_dir_all(dir)?;

        let serialized_state = serde_json::to_string(session)?;
        let created_at = Utc::now();

        let checkpoint = Checkpoint {
            session_name: session.name.clone(),
            serialized_state,
            created_at,
            label: label.map(|s| s.to_string()),
        };

        let filename = format!(
            "{}-{}.checkpoint.json",
            session.name,
            created_at.format("%Y%m%dT%H%M%SZ"),
        );
        let path = dir.join(&filename);
        let json = serde_json::to_string_pretty(&checkpoint)?;
        fs::write(&path, json)?;

        Ok(path)
    }

    /// Load a checkpoint from a file on disk.
    pub fn load(path: &Path) -> Result<Checkpoint> {
        let data = fs::read_to_string(path)?;
        let checkpoint: Checkpoint = serde_json::from_str(&data)?;
        Ok(checkpoint)
    }

    /// Restore a checkpoint back into a registry.
    ///
    /// Deserializes the session (and its agents) from the checkpoint and
    /// persists them via the registry's `save_session` and `save_agent`
    /// methods.
    pub fn restore_into_registry(
        checkpoint: &Checkpoint,
        registry: &Registry,
    ) -> Result<()> {
        let session: Session = serde_json::from_str(&checkpoint.serialized_state)?;

        registry.save_session(&session)?;
        for agent in &session.agents {
            registry.save_agent(agent)?;
        }

        Ok(())
    }

    /// List all checkpoint files in a directory, returning lightweight metadata.
    ///
    /// Only files matching the `*.checkpoint.json` pattern are considered.
    /// The returned list is sorted by creation timestamp (oldest first).
    pub fn list(dir: &Path) -> Result<Vec<CheckpointMeta>> {
        if !dir.exists() {
            return Ok(Vec::new());
        }

        let mut metas: Vec<CheckpointMeta> = Vec::new();

        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let path = entry.path();

            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }

            let filename = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("");
            if !filename.ends_with(".checkpoint.json") {
                continue;
            }

            // Attempt to load the full checkpoint to extract metadata.
            // Skip files that cannot be parsed.
            if let Ok(checkpoint) = Self::load(&path) {
                metas.push(CheckpointMeta {
                    session_name: checkpoint.session_name,
                    label: checkpoint.label,
                    created_at: checkpoint.created_at,
                    path,
                });
            }
        }

        metas.sort_by_key(|m| m.created_at);
        Ok(metas)
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::{Agent, AgentStatus, AgentType};
    use crate::session::SessionStatus;
    use chrono::Utc;
    use tempfile::TempDir;
    use uuid::Uuid;

    /// Helper: create a sample session with one agent.
    fn sample_session(name: &str) -> Session {
        let now = Utc::now();
        let agent = Agent::new(
            Uuid::new_v4(),
            AgentType::ClaudeCode,
            "backend".into(),
            Some(42),
            name.into(),
            AgentStatus::Idle,
            now,
        );
        Session::new(
            name.into(),
            None,
            now,
            SessionStatus::Running,
        )
        .clone_with_agents(vec![agent])
    }

    /// Helper: create a sample session without agents.
    fn bare_session(name: &str) -> Session {
        Session::new(
            name.into(),
            None,
            Utc::now(),
            SessionStatus::Stopped,
        )
    }

    // Small helper because Session::new from derive-new doesn't let us pass agents directly
    // (agents defaults to Vec::new()).
    trait SessionExt {
        fn clone_with_agents(&self, agents: Vec<Agent>) -> Session;
    }

    impl SessionExt for Session {
        fn clone_with_agents(&self, agents: Vec<Agent>) -> Session {
            Session {
                name: self.name.clone(),
                agents,
                layout_path: self.layout_path.clone(),
                created_at: self.created_at,
                status: self.status,
            }
        }
    }

    #[test]
    fn save_creates_file_with_correct_name() {
        let dir = TempDir::new().unwrap();
        let session = bare_session("test-save");
        let path = CheckpointManager::save(&session, None, dir.path()).unwrap();

        let filename = path.file_name().unwrap().to_str().unwrap();
        assert!(filename.starts_with("test-save-"));
        assert!(filename.ends_with(".checkpoint.json"));
    }

    #[test]
    fn save_creates_directory_if_missing() {
        let dir = TempDir::new().unwrap();
        let subdir = dir.path().join("nested").join("deep");
        let session = bare_session("nested-test");
        let path = CheckpointManager::save(&session, None, &subdir).unwrap();

        assert!(path.exists());
    }

    #[test]
    fn save_and_load_roundtrip_without_label() {
        let dir = TempDir::new().unwrap();
        let session = bare_session("roundtrip");
        let path = CheckpointManager::save(&session, None, dir.path()).unwrap();

        let checkpoint = CheckpointManager::load(&path).unwrap();
        assert_eq!(checkpoint.session_name, "roundtrip");
        assert!(checkpoint.label.is_none());
    }

    #[test]
    fn save_and_load_roundtrip_with_label() {
        let dir = TempDir::new().unwrap();
        let session = bare_session("labeled");
        let path = CheckpointManager::save(&session, Some("pre-deploy"), dir.path()).unwrap();

        let checkpoint = CheckpointManager::load(&path).unwrap();
        assert_eq!(checkpoint.session_name, "labeled");
        assert_eq!(checkpoint.label.as_deref(), Some("pre-deploy"));
    }

    #[test]
    fn load_deserializes_session_with_agents() {
        let dir = TempDir::new().unwrap();
        let session = sample_session("with-agents");
        let path = CheckpointManager::save(&session, None, dir.path()).unwrap();

        let checkpoint = CheckpointManager::load(&path).unwrap();
        let restored: Session =
            serde_json::from_str(&checkpoint.serialized_state).unwrap();

        assert_eq!(restored.name, "with-agents");
        assert_eq!(restored.agents.len(), 1);
        assert_eq!(restored.agents[0].agent_type, AgentType::ClaudeCode);
        assert_eq!(restored.agents[0].label, "backend");
    }

    #[test]
    fn restore_into_registry_persists_session_and_agents() {
        let dir = TempDir::new().unwrap();
        let registry = Registry::open_in_memory().unwrap();
        let session = sample_session("restore-test");
        let path = CheckpointManager::save(&session, Some("v1"), dir.path()).unwrap();

        let checkpoint = CheckpointManager::load(&path).unwrap();
        CheckpointManager::restore_into_registry(&checkpoint, &registry).unwrap();

        let loaded = registry.load_session("restore-test").unwrap().unwrap();
        assert_eq!(loaded.name, "restore-test");
        assert_eq!(loaded.agents.len(), 1);
        assert_eq!(loaded.agents[0].agent_type, AgentType::ClaudeCode);
        assert_eq!(loaded.agents[0].zellij_pane_id, Some(42));
    }

    #[test]
    fn restore_overwrites_existing_session() {
        let dir = TempDir::new().unwrap();
        let registry = Registry::open_in_memory().unwrap();

        // Save initial session with one agent.
        let session = sample_session("overwrite");
        let path = CheckpointManager::save(&session, None, dir.path()).unwrap();

        // Modify the registry directly to have different data.
        registry.save_session(&session).unwrap();

        // Restore from checkpoint — should succeed without error.
        let checkpoint = CheckpointManager::load(&path).unwrap();
        CheckpointManager::restore_into_registry(&checkpoint, &registry).unwrap();

        let loaded = registry.load_session("overwrite").unwrap().unwrap();
        assert_eq!(loaded.agents.len(), 1);
    }

    #[test]
    fn list_returns_checkpoints_sorted_by_time() {
        let dir = TempDir::new().unwrap();

        // Save two checkpoints with different labels.
        let s1 = bare_session("alpha");
        let s2 = bare_session("beta");
        CheckpointManager::save(&s1, Some("first"), dir.path()).unwrap();
        CheckpointManager::save(&s2, Some("second"), dir.path()).unwrap();

        let metas = CheckpointManager::list(dir.path()).unwrap();
        assert_eq!(metas.len(), 2);
        // Sorted by creation time, oldest first.
        assert!(metas[0].created_at <= metas[1].created_at);
    }

    #[test]
    fn list_returns_empty_for_nonexistent_directory() {
        let metas = CheckpointManager::list(Path::new("/tmp/nzm_nonexistent_12345")).unwrap();
        assert!(metas.is_empty());
    }

    #[test]
    fn list_ignores_non_checkpoint_files() {
        let dir = TempDir::new().unwrap();

        // Write a random non-checkpoint JSON file.
        let junk_path = dir.path().join("random.json");
        fs::write(&junk_path, "{\"not\": \"a checkpoint\"}").unwrap();

        // Save a real checkpoint.
        let session = bare_session("real");
        CheckpointManager::save(&session, None, dir.path()).unwrap();

        let metas = CheckpointManager::list(dir.path()).unwrap();
        assert_eq!(metas.len(), 1);
        assert_eq!(metas[0].session_name, "real");
    }

    #[test]
    fn load_nonexistent_file_returns_error() {
        let result = CheckpointManager::load(Path::new("/tmp/nzm_no_such_file.json"));
        assert!(result.is_err());
    }
}
