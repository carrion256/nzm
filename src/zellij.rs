//! Zellij transport layer.
//!
//! Thin wrapper around the `zellij` CLI for session and pane management.
//! Phase 1 uses polling via the action API commands.

use std::path::Path;

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

/// Errors produced by the zellij transport.
#[derive(Debug, thiserror::Error)]
pub enum ZellijError {
    /// A zellij CLI invocation returned a non-zero exit code.
    #[error("zellij command failed: {0}")]
    CommandFailed(String),

    /// The requested session does not exist.
    #[error("session not found: {0}")]
    SessionNotFound(String),

    /// An I/O error communicating with the zellij binary.
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
}

/// Convenience alias for transport results.
pub type Result<T> = std::result::Result<T, ZellijError>;

// ---------------------------------------------------------------------------
// ZellijClient
// ---------------------------------------------------------------------------

/// Client for interacting with a local `zellij` binary.
///
/// In Phase 1 every method shells out to the `zellij` CLI.  Phase 4 will
/// replace the polling loop with a WASM plugin event bus.
pub struct ZellijClient {
    _private: (),
}

impl ZellijClient {
    /// Create a new client.
    pub fn new() -> Self {
        Self { _private: () }
    }

    /// Start a new zellij session, optionally using the given KDL layout.
    ///
    /// Translates to `zellij --session <name> [--layout <path>]`.
    pub fn create_session(
        &self,
        _name: &str,
        _layout_path: Option<&Path>,
    ) -> Result<()> {
        // TODO: Phase 1 — shell out to `zellij --session <name>`
        Ok(())
    }

    /// Kill a session by name.
    ///
    /// Translates to `zellij kill-session <name>`.
    pub fn kill_session(&self, _name: &str) -> Result<()> {
        // TODO: Phase 1 — shell out to `zellij kill-session <name>`
        Ok(())
    }

    /// Return the names of all active zellij sessions.
    ///
    /// Translates to `zellij list-sessions`.
    pub fn list_sessions(&self) -> Result<Vec<String>> {
        // TODO: Phase 1 — parse `zellij list-sessions` output
        Ok(Vec::new())
    }

    /// Check whether a session with the given name currently exists.
    pub fn session_exists(&self, name: &str) -> Result<bool> {
        let sessions = self.list_sessions()?;
        Ok(sessions.iter().any(|s| s == name))
    }
}

impl Default for ZellijClient {
    fn default() -> Self {
        Self::new()
    }
}
