//! CLI configuration, command definitions, and dispatch.
//!
//! This module defines:
//! - The top-level [`Cli`] struct parsed via `clap` derive.
//! - The [`Commands`] enum covering all Phase 1 subcommands.
//! - The [`LayoutCommands`] and [`RobotCommands`] sub-enum types.
//! - The [`Config`] struct loaded from `~/.config/nzm/config.toml`.
//! - The [`dispatch`] function that routes each command to its implementation.

use std::path::{Path, PathBuf};

use clap::{Parser, Subcommand};
use color_eyre::eyre::{self, Context, bail};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tracing::info;

use crate::agent::{Agent, AgentStatus, AgentType};
use crate::layout;
use crate::registry::Registry;
use crate::session::{Session, SessionStatus};
use crate::zellij::ZellijClient;

// ---------------------------------------------------------------------------
// CLI types
// ---------------------------------------------------------------------------

/// NZM — Named Zellij Manager.
#[derive(Debug, Parser)]
#[command(
    name = "nzm",
    version,
    about = "Named Zellij Manager — multi-agent orchestration via zellij",
    propagate_version = true
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Option<Commands>,

    /// Shortcut: print machine-readable session status as JSON (same as `robot status`).
    #[arg(long = "robot-status", conflicts_with = "command")]
    pub robot_status: bool,

    /// Shortcut: print full state snapshot as JSON (same as `robot snapshot`).
    #[arg(long = "robot-snapshot", conflicts_with = "command")]
    pub robot_snapshot: bool,
}

/// Top-level subcommands for the NZM CLI.
#[derive(Debug, Subcommand)]
pub enum Commands {
    /// Spawn a new named session with agent panes.
    Spawn {
        /// Name for the new session.
        name: String,
        /// Number of Claude Code panes.
        #[arg(long)]
        cc: Option<u8>,
        /// Number of Codex panes.
        #[arg(long)]
        cod: Option<u8>,
        /// Number of Gemini panes.
        #[arg(long)]
        gmi: Option<u8>,
        /// Optional descriptive label for the session.
        #[arg(long)]
        label: Option<String>,
    },

    /// List all NZM-managed sessions.
    List,

    /// Show detailed status for a session.
    Status {
        /// Session name.
        name: String,
    },

    /// Kill a session and deregister it.
    Kill {
        /// Session name.
        name: String,
    },

    /// Attach to an existing session's zellij instance.
    Attach {
        /// Session name.
        name: String,
    },

    /// Send a prompt or message to agent panes.
    Send {
        /// Session name.
        name: String,
        /// Target agent type or specific pane identifier.
        #[arg(short, long)]
        agent: Option<String>,
        /// Message text to send.
        message: String,
    },

    /// Send an interrupt signal (Ctrl+C) to agent panes.
    Interrupt {
        /// Session name.
        name: String,
    },

    /// Manage layout templates.
    Layout {
        #[command(subcommand)]
        command: LayoutCommands,
    },

    /// Robot-mode commands (machine-readable JSON output).
    #[command(subcommand)]
    Robot(RobotCommands),

    /// Launch interactive TUI dashboard.
    Dashboard,

    /// Start the REST API and SSE server.
    Serve {
        /// Port to listen on.
        #[arg(long, default_value = "7337")]
        port: u16,
    },
}

/// Subcommands for layout template management.
#[derive(Debug, Subcommand)]
pub enum LayoutCommands {
    /// List available layout templates.
    List,

    /// Display a specific layout template.
    Show {
        /// Layout template name.
        name: String,
    },

    /// Generate a KDL layout file from agent counts.
    Generate {
        /// Number of Claude Code panes.
        #[arg(long)]
        cc: u8,
        /// Number of Codex panes.
        #[arg(long)]
        cod: u8,
        /// Number of Gemini panes.
        #[arg(long)]
        gmi: u8,
    },
}

/// Robot-mode subcommands for machine-readable JSON output.
#[derive(Debug, Subcommand)]
pub enum RobotCommands {
    /// Machine-readable session status (JSON).
    Status,

    /// Full state snapshot dump (JSON).
    Snapshot,

    /// Robot-mode help text.
    Help,

    /// List available robot capabilities.
    Capabilities,
}

// ---------------------------------------------------------------------------
// Configuration
// ---------------------------------------------------------------------------

/// Application configuration loaded from `~/.config/nzm/config.toml`.
///
/// Every field has a sensible default so that an absent config file is not an
/// error — NZM works out of the box.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    /// Path to the SQLite database.
    #[serde(default = "default_database_path")]
    pub database_path: PathBuf,

    /// Directory containing KDL layout templates.
    #[serde(default = "default_layout_dir")]
    pub layout_dir: PathBuf,

    /// Default agent counts used when CLI flags are omitted.
    #[serde(default)]
    pub defaults: DefaultsConfig,
}

/// Default agent counts for session spawning.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DefaultsConfig {
    /// Default number of Claude Code panes.
    #[serde(default = "default_cc")]
    pub cc: u8,

    /// Default number of Codex panes.
    #[serde(default = "default_cod")]
    pub cod: u8,

    /// Default number of Gemini panes.
    #[serde(default = "default_gmi")]
    pub gmi: u8,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            database_path: default_database_path(),
            layout_dir: default_layout_dir(),
            defaults: DefaultsConfig::default(),
        }
    }
}

impl Default for DefaultsConfig {
    fn default() -> Self {
        Self {
            cc: default_cc(),
            cod: default_cod(),
            gmi: default_gmi(),
        }
    }
}

// -- Default value functions (used by serde and Default impls) ---------------

fn default_database_path() -> PathBuf {
    data_dir().join("nzm.db")
}

fn default_layout_dir() -> PathBuf {
    config_dir().join("layouts")
}

const fn default_cc() -> u8 {
    1
}
const fn default_cod() -> u8 {
    0
}
const fn default_gmi() -> u8 {
    0
}

// -- Directory helpers -------------------------------------------------------

/// Returns the XDG-style config directory: `~/.config/nzm/`.
fn config_dir() -> PathBuf {
    xdg_or_home_config().join("nzm")
}

/// Returns the XDG-style data directory: `~/.local/share/nzm/`.
fn data_dir() -> PathBuf {
    xdg_or_home_data().join("nzm")
}

fn xdg_or_home_config() -> PathBuf {
    std::env::var("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|_| home_dir().join(".config"))
}

fn xdg_or_home_data() -> PathBuf {
    std::env::var("XDG_DATA_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|_| home_dir().join(".local").join("share"))
}

fn home_dir() -> PathBuf {
    std::env::var("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("."))
}

// -- Config methods ----------------------------------------------------------

impl Config {
    /// Load configuration from `~/.config/nzm/config.toml`.
    ///
    /// If the file does not exist, returns the default configuration without
    /// error. Parse failures are reported with context.
    pub fn load() -> color_eyre::Result<Self> {
        let path = Self::config_path();
        Self::load_from(&path)
    }

    /// Load configuration from an explicit path (testable).
    pub fn load_from(path: &Path) -> color_eyre::Result<Self> {
        if !path.exists() {
            info!(
                "Config file not found at {}, using defaults",
                path.display()
            );
            return Ok(Self::default());
        }

        let raw = std::fs::read_to_string(path)
            .with_context(|| format!("Failed to read config from {}", path.display()))?;

        let cfg: Self = toml::from_str(&raw)
            .with_context(|| format!("Failed to parse config at {}", path.display()))?;

        Ok(cfg)
    }

    /// The canonical config file path: `~/.config/nzm/config.toml`.
    pub fn config_path() -> PathBuf {
        config_dir().join("config.toml")
    }

    /// The canonical config directory: `~/.config/nzm/`.
    pub fn config_dir_path() -> PathBuf {
        config_dir()
    }
}

// ---------------------------------------------------------------------------
// Dispatch
// ---------------------------------------------------------------------------

/// Route a parsed [`Commands`] variant to its implementation.
///
/// Phase 1 implemented commands: `spawn`, `list`, `status`, `kill`.
/// All other commands print a clear "not yet implemented" message.
pub fn dispatch(command: Commands) -> color_eyre::Result<()> {
    match command {
        Commands::Spawn {
            name,
            cc,
            cod,
            gmi,
            label,
        } => dispatch_spawn(&name, cc, cod, gmi, label.as_deref()),

        Commands::List => dispatch_list(),

        Commands::Status { name } => dispatch_status(&name),

        Commands::Kill { name } => dispatch_kill(&name),

        Commands::Attach { name } => stub_command("attach", Some(&name)),

        Commands::Send {
            name,
            agent,
            message,
        } => {
            let _ = (name, agent, message);
            stub_command("send", None)
        }

        Commands::Interrupt { name } => stub_command("interrupt", Some(&name)),

        Commands::Layout { command } => dispatch_layout(command),

        Commands::Robot(cmd) => dispatch_robot(cmd),

        Commands::Dashboard => {
            let config = Config::load()?;
            crate::tui::run_dashboard(&config)?;
            Ok(())
        }

        Commands::Serve { port } => {
            let config = Config::load()?;
            let rt = tokio::runtime::Runtime::new()?;
            rt.block_on(crate::api::serve(&config, port))?;
            Ok(())
        }
    }
}

// ---------------------------------------------------------------------------
// Implemented commands (Phase 1)
// ---------------------------------------------------------------------------

/// **spawn** — generate a KDL layout, start a zellij session, register it.
fn dispatch_spawn(
    name: &str,
    cc: Option<u8>,
    cod: Option<u8>,
    gmi: Option<u8>,
    label: Option<&str>,
) -> color_eyre::Result<()> {
    let config = Config::load()?;

    let cc = cc.unwrap_or(config.defaults.cc);
    let cod = cod.unwrap_or(config.defaults.cod);
    let gmi = gmi.unwrap_or(config.defaults.gmi);

    let total = cc + cod + gmi;
    if total == 0 {
        bail!(
            "Cannot spawn session '{name}' with zero agent panes. \
             Specify at least one of --cc, --cod, or --gmi."
        );
    }

    info!("Spawning session '{name}' (cc={cc}, cod={cod}, gmi={gmi})");

    // 1. Generate KDL layout file.
    let layout_path = layout::generate_kdl(name, cc, cod, gmi, &config.layout_dir)
        .with_context(|| format!("Failed to generate layout for session '{name}'"))?;

    info!("Generated layout at {}", layout_path.display());

    // 2. Start zellij with the generated layout.
    let client = ZellijClient::new();
    client
        .create_session(name, Some(&layout_path))
        .with_context(|| format!("Failed to start zellij session '{name}'"))?;

    // 3. Register session + agents in the SQLite registry.
    std::fs::create_dir_all(config.database_path.parent().unwrap_or(Path::new(".")))?;
    let db =
        Registry::open(&config.database_path).with_context(|| "Failed to open session registry")?;

    let session = Session::new(
        name.to_string(),
        Some(layout_path),
        chrono::Utc::now(),
        SessionStatus::Running,
    );
    db.save_session(&session)
        .with_context(|| format!("Failed to save session '{name}'"))?;

    // Persist agent records.
    let now = chrono::Utc::now();
    let layout_config = layout::default_layout(name, cc as usize, cod as usize, gmi as usize);
    for slot in &layout_config.agents {
        let agent = Agent::new(
            uuid::Uuid::new_v4(),
            slot.agent_type,
            slot.label.clone(),
            None, // pane ID assigned after session creation
            name.to_string(),
            AgentStatus::Idle,
            now,
        );
        db.save_agent(&agent).with_context(|| {
            format!("Failed to save agent '{}' for session '{name}'", slot.label)
        })?;
    }

    if let Some(label) = label {
        println!(
            "Spawned session '{name}' [label={label}] with {cc} cc + {cod} cod + {gmi} gmi pane(s)"
        );
    } else {
        println!("Spawned session '{name}' with {cc} cc + {cod} cod + {gmi} gmi pane(s)");
    }

    Ok(())
}

/// **list** — show all NZM-managed sessions with live status.
fn dispatch_list() -> color_eyre::Result<()> {
    let config = Config::load()?;

    let db =
        Registry::open(&config.database_path).with_context(|| "Failed to open session registry")?;

    let registered = db
        .list_sessions()
        .with_context(|| "Failed to query registered sessions")?;

    let client = ZellijClient::new();
    let live = client
        .list_sessions()
        .with_context(|| "Failed to query zellij sessions")?;

    if registered.is_empty() && live.is_empty() {
        println!("No sessions registered and no zellij sessions running.");
        return Ok(());
    }

    // Header
    println!(
        "{:<24} {:<12} {:<6} {:<6} {:<6}",
        "NAME", "STATUS", "CC", "COD", "GMI"
    );

    for s in &registered {
        let running = live.iter().any(|n| n == &s.name);
        let status = if running { "running" } else { "stopped" };
        let cc_count = s
            .agents
            .iter()
            .filter(|a| a.agent_type == AgentType::ClaudeCode)
            .count();
        let cod_count = s
            .agents
            .iter()
            .filter(|a| a.agent_type == AgentType::Codex)
            .count();
        let gmi_count = s
            .agents
            .iter()
            .filter(|a| a.agent_type == AgentType::Gemini)
            .count();
        println!(
            "{:<24} {:<12} {:<6} {:<6} {:<6}",
            s.name, status, cc_count, cod_count, gmi_count
        );
    }

    let n = registered.len();
    let live_count = registered.iter().filter(|s| live.contains(&s.name)).count();
    println!();
    println!("{n} registered session(s), {live_count} running.");

    Ok(())
}

/// **status** — detailed information about a single session.
fn dispatch_status(name: &str) -> color_eyre::Result<()> {
    let config = Config::load()?;

    let db =
        Registry::open(&config.database_path).with_context(|| "Failed to open session registry")?;

    let s = db
        .load_session(name)
        .with_context(|| format!("Failed to query session '{name}'"))?
        .ok_or_else(|| eyre::eyre!("Session '{name}' not found in registry"))?;

    let client = ZellijClient::new();
    let live = client
        .list_sessions()
        .with_context(|| "Failed to query zellij sessions")?;
    let running = live.iter().any(|n| n == &s.name);
    let status = if running { "running" } else { "stopped" };

    println!("Session: {}", s.name);
    println!("Status:  {status}");
    println!("Created: {}", s.created_at.to_rfc3339());

    if !s.agents.is_empty() {
        println!();
        println!("Agents:");
        for a in &s.agents {
            let pane = a
                .zellij_pane_id
                .map(|id| id.to_string())
                .unwrap_or_else(|| "-".to_string());
            println!(
                "  {:<16} {:<12} pane={} status={}",
                a.label, a.agent_type, pane, a.status
            );
        }
    }

    Ok(())
}

/// **kill** — terminate the zellij session and remove it from the registry.
fn dispatch_kill(name: &str) -> color_eyre::Result<()> {
    let config = Config::load()?;

    info!("Killing session '{name}'");

    // 1. Kill the zellij session (tolerate "not found" — it may already be gone).
    let client = ZellijClient::new();
    if let Err(e) = client.kill_session(name) {
        tracing::warn!("zellij kill-session for '{name}' returned: {e:#}");
    }

    // 2. Remove from the registry.
    let db =
        Registry::open(&config.database_path).with_context(|| "Failed to open session registry")?;

    db.delete_session(name)
        .with_context(|| format!("Failed to deregister session '{name}'"))?;

    println!("Killed session '{name}'.");
    Ok(())
}

// ---------------------------------------------------------------------------
// Layout subcommands
// ---------------------------------------------------------------------------

fn dispatch_layout(command: LayoutCommands) -> color_eyre::Result<()> {
    match command {
        LayoutCommands::List => {
            let config = Config::load()?;
            let dir = &config.layout_dir;
            if !dir.exists() {
                println!("No layout directory at {}", dir.display());
                return Ok(());
            }
            let entries: Vec<_> = std::fs::read_dir(dir)
                .with_context(|| format!("Failed to read layout dir {}", dir.display()))?
                .filter_map(|e| e.ok())
                .filter(|e| e.path().extension().is_some_and(|ext| ext == "kdl"))
                .collect();
            if entries.is_empty() {
                println!("No layout templates found in {}", dir.display());
            } else {
                for e in &entries {
                    let name = e
                        .path()
                        .file_stem()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .into_owned();
                    println!("  {name}");
                }
            }
            Ok(())
        }
        LayoutCommands::Show { name } => {
            let config = Config::load()?;
            let path = config.layout_dir.join(format!("{name}.kdl"));
            if !path.exists() {
                bail!("Layout '{name}' not found at {}", path.display());
            }
            let contents = std::fs::read_to_string(&path)
                .with_context(|| format!("Failed to read layout {}", path.display()))?;
            println!("{contents}");
            Ok(())
        }
        LayoutCommands::Generate { cc, cod, gmi } => {
            let config = Config::load()?;
            let path = layout::generate_kdl("generated", cc, cod, gmi, &config.layout_dir)?;
            println!("Generated layout at {}", path.display());
            Ok(())
        }
    }
}

// ---------------------------------------------------------------------------
// Robot subcommands
// ---------------------------------------------------------------------------

fn dispatch_robot(command: RobotCommands) -> color_eyre::Result<()> {
    match command {
        RobotCommands::Status => robot_status(),
        RobotCommands::Snapshot => robot_snapshot(),
        RobotCommands::Help => robot_help(),
        RobotCommands::Capabilities => robot_capabilities(),
    }
}

/// Handle `--robot-status` / `robot status` — machine-readable session list.
pub fn robot_status() -> color_eyre::Result<()> {
    let config = Config::load()?;
    let db =
        Registry::open(&config.database_path).with_context(|| "Failed to open session registry")?;
    let sessions = db
        .list_sessions()
        .with_context(|| "Failed to query registered sessions")?;

    let client = ZellijClient::new();
    let live = client
        .list_sessions()
        .with_context(|| "Failed to query zellij sessions")?;

    let session_entries: Vec<serde_json::Value> = sessions
        .iter()
        .map(|s| {
            let running = live.iter().any(|n| n == &s.name);
            let agents: Vec<serde_json::Value> = s
                .agents
                .iter()
                .map(|a| {
                    json!({
                        "label": a.label,
                        "agent_type": a.agent_type.to_string(),
                        "status": a.status.to_string(),
                    })
                })
                .collect();
            json!({
                "name": s.name,
                "status": if running { "running" } else { "stopped" },
                "agents": agents,
            })
        })
        .collect();

    let output = json!({
        "sessions": session_entries,
        "timestamp": chrono::Utc::now().to_rfc3339(),
    });
    println!("{}", serde_json::to_string(&output)?);
    Ok(())
}

/// Handle `--robot-snapshot` / `robot snapshot` — full state dump.
pub fn robot_snapshot() -> color_eyre::Result<()> {
    let config = Config::load()?;
    let db =
        Registry::open(&config.database_path).with_context(|| "Failed to open session registry")?;
    let sessions = db
        .list_sessions()
        .with_context(|| "Failed to query registered sessions")?;

    let client = ZellijClient::new();
    let live = client
        .list_sessions()
        .with_context(|| "Failed to query zellij sessions")?;

    let session_entries: Vec<serde_json::Value> = sessions
        .iter()
        .map(|s| {
            let running = live.iter().any(|n| n == &s.name);
            let agents: Vec<serde_json::Value> = s
                .agents
                .iter()
                .map(|a| {
                    json!({
                        "id": a.id.to_string(),
                        "label": a.label,
                        "agent_type": a.agent_type.to_string(),
                        "status": a.status.to_string(),
                        "zellij_pane_id": a.zellij_pane_id,
                        "session_name": a.session_name,
                        "created_at": a.created_at.to_rfc3339(),
                    })
                })
                .collect();
            json!({
                "name": s.name,
                "status": if running { "running" } else { "stopped" },
                "layout_path": s.layout_path.as_ref().map(|p| p.to_string_lossy().into_owned()),
                "created_at": s.created_at.to_rfc3339(),
                "agents": agents,
            })
        })
        .collect();

    let output = json!({
        "snapshot": {
            "sessions": session_entries,
            "generated_at": chrono::Utc::now().to_rfc3339(),
        }
    });
    println!("{}", serde_json::to_string(&output)?);
    Ok(())
}

/// Handle `robot help` — describe all robot commands as JSON.
fn robot_help() -> color_eyre::Result<()> {
    let output = json!({
        "commands": [
            {"name": "status", "description": "Machine-readable session status as JSON"},
            {"name": "snapshot", "description": "Full state snapshot with agent details and layout paths as JSON"},
            {"name": "help", "description": "Print JSON describing all robot commands"},
            {"name": "capabilities", "description": "Print JSON with version and supported capabilities"},
        ]
    });
    println!("{}", serde_json::to_string(&output)?);
    Ok(())
}

/// Handle `robot capabilities` — version and capability list.
fn robot_capabilities() -> color_eyre::Result<()> {
    let output = json!({
        "version": env!("CARGO_PKG_VERSION"),
        "capabilities": ["status", "snapshot", "help", "capabilities"],
    });
    println!("{}", serde_json::to_string(&output)?);
    Ok(())
}

// ---------------------------------------------------------------------------
// Stub helper
// ---------------------------------------------------------------------------

/// Print a clear "not yet implemented" message for Phase 1 stubs.
fn stub_command(command: &str, _target: Option<&str>) -> color_eyre::Result<()> {
    println!(
        "'{command}' is not yet implemented in this phase. \
         Check https://github.com/carrion256/nzm for roadmap updates."
    );
    Ok(())
}
