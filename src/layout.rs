//! KDL layout generation for Zellij sessions.
//!
//! This module generates Zellij KDL layout files from agent configurations.
//! Each agent gets its own pane with the appropriate startup command. The
//! generated KDL is valid Zellij layout format that can be loaded with
//! `zellij --layout-file <path>`.

use std::path::{Path, PathBuf};

use crate::agent::AgentType;
use thiserror::Error;

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

/// Errors that can occur during layout generation or serialization.
#[derive(Debug, Error)]
pub enum LayoutError {
    /// The layout configuration contains no agents.
    #[error("layout config must contain at least one agent")]
    EmptyAgents,

    /// An I/O error occurred while writing the layout file.
    #[error("failed to write layout file: {0}")]
    Io(#[from] std::io::Error),

    /// The session name is empty or invalid.
    #[error("session name must not be empty")]
    EmptySessionName,
}

/// Convenience alias.
pub type Result<T> = std::result::Result<T, LayoutError>;

// ---------------------------------------------------------------------------
// Data structures
// ---------------------------------------------------------------------------

/// Describes a single agent pane within a layout.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentSlot {
    /// The agent type (determines the startup command).
    pub agent_type: AgentType,
    /// A human-readable label for the pane (e.g. "claude_1", "codex_2").
    pub label: String,
    /// The command to run in the pane.
    pub command: String,
}

impl AgentSlot {
    /// Create a new agent slot from an agent type and an index.
    ///
    /// The label is generated as `"{short_key}_{index}"` and the command
    /// comes from [`AgentType::startup_command`].
    pub fn new(agent_type: AgentType, index: usize) -> Self {
        let label = format!("{}_{}", agent_type.short_key(), index);
        let command = agent_type.startup_command().to_owned();
        Self {
            agent_type,
            label,
            command,
        }
    }

    /// Create an agent slot with a fully custom label and command.
    pub fn with_overrides(agent_type: AgentType, label: String, command: String) -> Self {
        Self {
            agent_type,
            label,
            command,
        }
    }
}

/// The full layout configuration for a Zellij session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LayoutConfig {
    /// Name of the Zellij session.
    pub session_name: String,
    /// Ordered list of agent panes to include in the layout.
    pub agents: Vec<AgentSlot>,
    /// Optional working directory for all panes.
    pub cwd: Option<PathBuf>,
}

// ---------------------------------------------------------------------------
// Layout generator
// ---------------------------------------------------------------------------

/// Generates Zellij KDL layout strings from [`LayoutConfig`].
pub struct LayoutGenerator;

impl LayoutGenerator {
    /// Generate a KDL layout string from the given configuration.
    ///
    /// The output is a valid Zellij layout with a single tab containing
    /// one pane per agent in the order they appear in `config.agents`.
    /// A `focus=true` attribute is set on the first pane.
    pub fn generate(config: &LayoutConfig) -> Result<String> {
        if config.session_name.is_empty() {
            return Err(LayoutError::EmptySessionName);
        }
        if config.agents.is_empty() {
            return Err(LayoutError::EmptyAgents);
        }

        let mut kdl = String::new();

        // Header comments
        if let Some(ref cwd) = config.cwd {
            kdl.push_str(&format!("// NZM session: {}\n", config.session_name));
            kdl.push_str(&format!("// cwd: {}\n\n", cwd.display()));
        } else {
            kdl.push_str(&format!("// NZM session: {}\n\n", config.session_name));
        }

        kdl.push_str("layout {\n");
        kdl.push_str("    tab {\n");

        for (i, agent) in config.agents.iter().enumerate() {
            let focus = if i == 0 { " focus=true" } else { "" };
            let pane_name = &agent.label;
            let (cmd, args_str) = Self::split_command(&agent.command);

            if args_str.is_empty() {
                kdl.push_str(&format!(
                    "        pane name=\"{}\"{focus} {{\n            command \"{cmd}\"\n        }}\n",
                    escape_kdl_string(pane_name),
                ));
            } else {
                kdl.push_str(&format!(
                    "        pane name=\"{}\"{focus} {{\n            command \"{cmd}\" {{\n                args \"{}\"\n            }}\n        }}\n",
                    escape_kdl_string(pane_name),
                    escape_kdl_string(&args_str),
                ));
            }
        }

        kdl.push_str("    }\n");
        kdl.push_str("}\n");

        Ok(kdl)
    }

    /// Split a command string into (binary, args).
    ///
    /// Simple whitespace split — sufficient for the known startup commands.
    fn split_command(cmd: &str) -> (String, String) {
        let mut parts = cmd.splitn(2, ' ');
        let binary = parts.next().unwrap_or("").to_owned();
        let args = parts.next().unwrap_or("").to_owned();
        (binary, args)
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Escape a string for safe inclusion in a KDL quoted value.
fn escape_kdl_string(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

/// Build a default [`LayoutConfig`] with the specified number of each agent type,
/// plus a trailing shell pane for the operator.
///
/// # Arguments
/// * `session_name` — Zellij session name.
/// * `claude_count` — Number of Claude Code panes.
/// * `codex_count` — Number of Codex panes.
/// * `gemini_count` — Number of Gemini panes.
pub fn default_layout(
    session_name: impl Into<String>,
    claude_count: usize,
    codex_count: usize,
    gemini_count: usize,
) -> LayoutConfig {
    let mut agents = Vec::new();

    for i in 1..=claude_count {
        agents.push(AgentSlot::new(AgentType::ClaudeCode, i));
    }
    for i in 1..=codex_count {
        agents.push(AgentSlot::new(AgentType::Codex, i));
    }
    for i in 1..=gemini_count {
        agents.push(AgentSlot::new(AgentType::Gemini, i));
    }

    // Always add an operator shell pane.
    agents.push(AgentSlot::new(AgentType::Shell, 0));

    LayoutConfig {
        session_name: session_name.into(),
        agents,
        cwd: None,
    }
}

/// Write a generated layout to the filesystem.
///
/// Generates the KDL from `config` and writes it to `path`, creating
/// parent directories as needed.
pub fn save_layout(config: &LayoutConfig, path: &Path) -> Result<()> {
    let kdl = LayoutGenerator::generate(config)?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, kdl)?;
    Ok(())
}

/// Generate a KDL layout file for a session and return the path to the file.
///
/// This is the integration point called from the CLI dispatch layer. It builds
/// a [`LayoutConfig`] from the agent counts, generates the KDL, and writes it
/// to `<layout_dir>/<session_name>.kdl`.
pub fn generate_kdl(
    session_name: &str,
    cc: u8,
    cod: u8,
    gmi: u8,
    layout_dir: &Path,
) -> Result<PathBuf> {
    let config = default_layout(session_name, cc as usize, cod as usize, gmi as usize);
    let path = layout_dir.join(format!("{session_name}.kdl"));
    save_layout(&config, &path)?;
    Ok(path)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use rstest::rstest;

    // -- LayoutGenerator core tests -----------------------------------------

    #[rstest]
    #[case::single_shell(
        AgentType::Shell,
        "test-session",
        vec![AgentSlot::new(AgentType::Shell, 0)],
        &["sh_0", "zsh"],
    )]
    #[case::single_claude(
        AgentType::ClaudeCode,
        "my-project",
        vec![AgentSlot::new(AgentType::ClaudeCode, 1)],
        &["cc_1", "claude", "--dangerously-skip-permissions"],
    )]
    fn generate_produces_valid_kdl_with_expected_content(
        #[case] _agent_type: AgentType,
        #[case] session_name: &str,
        #[case] agents: Vec<AgentSlot>,
        #[case] expected: &[&str],
    ) {
        let config = LayoutConfig {
            session_name: session_name.to_owned(),
            agents,
            cwd: None,
        };
        let kdl = LayoutGenerator::generate(&config).unwrap();

        // Must be parseable — check structural markers.
        assert!(kdl.contains("layout {"), "missing layout block");
        assert!(kdl.contains("tab {"), "missing tab block");
        assert!(kdl.contains("}"), "missing closing braces");

        // Must contain expected strings.
        for needle in expected {
            assert!(
                kdl.contains(needle),
                "generated KDL missing expected content: {needle}\n---\n{kdl}\n---"
            );
        }
    }

    #[rstest]
    fn generate_multi_agent_layout_contains_all_panes() {
        let config = LayoutConfig {
            session_name: "multi".into(),
            agents: vec![
                AgentSlot::new(AgentType::ClaudeCode, 1),
                AgentSlot::new(AgentType::Codex, 1),
                AgentSlot::new(AgentType::Gemini, 1),
                AgentSlot::new(AgentType::Shell, 0),
            ],
            cwd: None,
        };
        let kdl = LayoutGenerator::generate(&config).unwrap();

        // Session name in comment
        assert!(kdl.contains("multi"));

        // Each agent label
        assert!(kdl.contains("cc_1"));
        assert!(kdl.contains("cod_1"));
        assert!(kdl.contains("gmi_1"));
        assert!(kdl.contains("sh_0"));

        // Each command
        assert!(kdl.contains("claude"));
        assert!(kdl.contains("codex"));
        assert!(kdl.contains("gemini"));
        assert!(kdl.contains("zsh"));

        // Only first pane gets focus
        assert_eq!(
            kdl.matches("focus=true").count(),
            1,
            "exactly one pane should have focus=true"
        );

        // Count panes
        assert_eq!(
            kdl.matches("pane name=").count(),
            4,
            "should have exactly 4 panes"
        );
    }

    #[rstest]
    fn generate_with_cwd_includes_comment() {
        let config = LayoutConfig {
            session_name: "with-cwd".into(),
            agents: vec![AgentSlot::new(AgentType::Shell, 0)],
            cwd: Some(PathBuf::from("/home/user/project")),
        };
        let kdl = LayoutGenerator::generate(&config).unwrap();
        assert!(kdl.contains("// cwd: /home/user/project"));
    }

    // -- Error cases -------------------------------------------------------

    #[rstest]
    fn reject_empty_session_name() {
        let config = LayoutConfig {
            session_name: String::new(),
            agents: vec![AgentSlot::new(AgentType::Shell, 0)],
            cwd: None,
        };
        let err = LayoutGenerator::generate(&config).unwrap_err();
        assert!(
            matches!(err, LayoutError::EmptySessionName),
            "expected EmptySessionName, got {err:?}"
        );
    }

    #[rstest]
    fn reject_empty_agents() {
        let config = LayoutConfig {
            session_name: "empty".into(),
            agents: vec![],
            cwd: None,
        };
        let err = LayoutGenerator::generate(&config).unwrap_err();
        assert!(
            matches!(err, LayoutError::EmptyAgents),
            "expected EmptyAgents, got {err:?}"
        );
    }

    // -- default_layout helper tests ----------------------------------------

    #[rstest]
    fn default_layout_counts_match() {
        let config = default_layout("test", 2, 1, 1);
        assert_eq!(config.session_name, "test");

        let claude_count = config
            .agents
            .iter()
            .filter(|a| a.agent_type == AgentType::ClaudeCode)
            .count();
        let codex_count = config
            .agents
            .iter()
            .filter(|a| a.agent_type == AgentType::Codex)
            .count();
        let gemini_count = config
            .agents
            .iter()
            .filter(|a| a.agent_type == AgentType::Gemini)
            .count();
        let shell_count = config
            .agents
            .iter()
            .filter(|a| a.agent_type == AgentType::Shell)
            .count();

        assert_eq!(claude_count, 2);
        assert_eq!(codex_count, 1);
        assert_eq!(gemini_count, 1);
        assert_eq!(shell_count, 1, "should always include operator shell");
        assert_eq!(config.agents.len(), 5);
    }

    #[rstest]
    fn default_layout_no_agents_produces_only_shell() {
        let config = default_layout("minimal", 0, 0, 0);
        assert_eq!(config.agents.len(), 1);
        assert_eq!(config.agents[0].agent_type, AgentType::Shell);
        assert_eq!(config.agents[0].label, "sh_0");
    }

    #[rstest]
    fn default_layout_generates_valid_kdl() {
        let config = default_layout("full", 3, 2, 1);
        let kdl = LayoutGenerator::generate(&config).unwrap();
        assert!(kdl.contains("layout {"));
        assert!(kdl.contains("tab {"));
        // 3 claude + 2 codex + 1 gemini + 1 shell = 7 panes
        assert_eq!(kdl.matches("pane name=").count(), 7);
    }

    // -- save_layout tests --------------------------------------------------

    #[rstest]
    fn save_layout_writes_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test-layout.kdl");
        let config = default_layout("save-test", 1, 0, 0);

        save_layout(&config, &path).unwrap();

        let contents = std::fs::read_to_string(&path).unwrap();
        assert!(contents.contains("layout {"));
        assert!(contents.contains("cc_1"));
    }

    #[rstest]
    fn save_layout_creates_parent_dirs() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested/deep/test.kdl");
        let config = default_layout("nested", 0, 1, 0);

        save_layout(&config, &path).unwrap();

        assert!(path.exists());
        let contents = std::fs::read_to_string(&path).unwrap();
        assert!(contents.contains("cod_1"));
    }

    // -- generate_kdl integration test --------------------------------------

    #[rstest]
    fn generate_kdl_writes_to_layout_dir() {
        let dir = tempfile::tempdir().unwrap();
        let path = generate_kdl("integration-test", 2, 1, 0, dir.path()).unwrap();

        assert_eq!(path, dir.path().join("integration-test.kdl"));
        let contents = std::fs::read_to_string(&path).unwrap();
        assert!(contents.contains("layout {"));
        assert!(contents.contains("cc_1"));
        assert!(contents.contains("cc_2"));
        assert!(contents.contains("cod_1"));
        assert!(contents.contains("sh_0"));
    }

    // -- AgentSlot tests ----------------------------------------------------

    #[rstest]
    fn agent_slot_new_label_format() {
        let slot = AgentSlot::new(AgentType::ClaudeCode, 3);
        assert_eq!(slot.label, "cc_3");
        assert_eq!(slot.command, "claude --dangerously-skip-permissions");
    }

    #[rstest]
    fn agent_slot_with_overrides() {
        let slot = AgentSlot::with_overrides(
            AgentType::Shell,
            "operator".into(),
            "bash --norc".into(),
        );
        assert_eq!(slot.label, "operator");
        assert_eq!(slot.command, "bash --norc");
    }

    // -- KDL structural validity -------------------------------------------

    /// Verify that generated KDL has balanced braces.
    #[rstest]
    #[case::single_agent(1, 0, 0)]
    #[case::mixed(2, 2, 1)]
    #[case::only_shell(0, 0, 0)]
    fn generated_kdl_has_balanced_braces(
        #[case] cc: usize,
        #[case] cod: usize,
        #[case] gmi: usize,
    ) {
        let config = default_layout("balance-test", cc, cod, gmi);
        let kdl = LayoutGenerator::generate(&config).unwrap();

        let open = kdl.matches('{').count();
        let close = kdl.matches('}').count();
        assert_eq!(open, close, "unbalanced braces: {open} open vs {close} close");
    }

    /// Verify that Claude panes include the --dangerously-skip-permissions arg.
    #[rstest]
    fn claude_pane_includes_danger_flag() {
        let config = default_layout("flag-test", 1, 0, 0);
        let kdl = LayoutGenerator::generate(&config).unwrap();
        assert!(kdl.contains("--dangerously-skip-permissions"));
    }
}
