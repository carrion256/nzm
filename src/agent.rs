//! Agent type definitions and registry.
//!
//! Defines the supported agent types that NZM can orchestrate within
//! Zellij sessions, plus the [`Agent`] record type and [`AgentStatus`].

use chrono::{DateTime, Utc};
use derive_more::Display;
use derive_new::new;
use serde::{Deserialize, Serialize};
use strum::{EnumIter, EnumString};
use uuid::Uuid;

/// The kind of coding agent or tool running in a pane.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Display, EnumString, EnumIter,
)]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum AgentType {
    /// Anthropic Claude Code CLI.
    #[display("claude-code")]
    #[strum(
        serialize = "claude-code",
        serialize = "claude_code",
        serialize = "ClaudeCode"
    )]
    ClaudeCode,
    /// OpenAI Codex CLI.
    #[display("codex")]
    Codex,
    /// Google Gemini CLI.
    #[display("gemini")]
    Gemini,
    /// Plain shell (zsh/bash).
    #[display("shell")]
    Shell,
}

impl AgentType {
    /// Returns the startup command string for this agent type.
    pub fn startup_command(&self) -> &'static str {
        match self {
            AgentType::ClaudeCode => "claude --dangerously-skip-permissions",
            AgentType::Codex => "codex",
            AgentType::Gemini => "gemini",
            AgentType::Shell => "zsh",
        }
    }

    /// Returns the short key used in CLI flags and labels.
    pub fn short_key(&self) -> &'static str {
        match self {
            AgentType::ClaudeCode => "cc",
            AgentType::Codex => "cod",
            AgentType::Gemini => "gmi",
            AgentType::Shell => "sh",
        }
    }
}

// ---------------------------------------------------------------------------
// AgentStatus
// ---------------------------------------------------------------------------

/// Runtime status of a single agent pane.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Display)]
#[serde(rename_all = "PascalCase")]
pub enum AgentStatus {
    Idle,
    Busy,
    Waiting,
    Error,
    Unknown,
    /// The agent's pane is gone (closed, or the session died outside NZM).
    Stopped,
}

// ---------------------------------------------------------------------------
// Agent
// ---------------------------------------------------------------------------

/// A single agent pane tracked within a session.
///
/// Agents are persisted in the SQLite registry and linked to a parent session
/// via `session_name`.
#[derive(Debug, Clone, Serialize, Deserialize, new)]
pub struct Agent {
    /// Unique identifier (UUID v4).
    pub id: Uuid,
    /// What kind of agent is running.
    pub agent_type: AgentType,
    /// Human-readable label (e.g. "backend", "cc_1").
    pub label: String,
    /// Opaque zellij pane ID, assigned after session creation.
    pub zellij_pane_id: Option<u64>,
    /// Name of the parent session.
    pub session_name: String,
    /// Current runtime status.
    pub status: AgentStatus,
    /// When this agent record was created.
    pub created_at: DateTime<Utc>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn startup_commands_match_spec() {
        assert_eq!(
            AgentType::ClaudeCode.startup_command(),
            "claude --dangerously-skip-permissions"
        );
        assert_eq!(AgentType::Codex.startup_command(), "codex");
        assert_eq!(AgentType::Gemini.startup_command(), "gemini");
        assert_eq!(AgentType::Shell.startup_command(), "zsh");
    }

    #[test]
    fn short_keys() {
        assert_eq!(AgentType::ClaudeCode.short_key(), "cc");
        assert_eq!(AgentType::Codex.short_key(), "cod");
        assert_eq!(AgentType::Gemini.short_key(), "gmi");
        assert_eq!(AgentType::Shell.short_key(), "sh");
    }
}
