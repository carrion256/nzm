//! Interactive Ratatui TUI dashboard for NZM.
//!
//! Shows all managed sessions with their agents in a split-pane layout.
//! Keyboard-driven navigation with shortcuts for attach, kill, refresh,
//! checkpoint, and help.

use crossterm::event::{self, Event, KeyCode, KeyEventKind};
use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, List, ListItem, ListState, Paragraph, Wrap};

use crate::agent::{AgentStatus, AgentType};
use crate::checkpoint::CheckpointManager;
use crate::config::Config;
use crate::registry::Registry;
use crate::session::{Session, SessionStatus};
use crate::zellij::ZellijClient;

// ---------------------------------------------------------------------------
// App state
// ---------------------------------------------------------------------------

/// Dashboard interaction mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Normal navigation.
    Normal,
    /// Showing help overlay.
    Help,
    /// Confirming a destructive action.
    ConfirmKill,
}

/// Top-level application state for the TUI dashboard.
pub struct App {
    /// Loaded sessions from the registry.
    pub sessions: Vec<Session>,
    /// Index of the currently selected session.
    pub selected: usize,
    /// Current interaction mode.
    pub mode: Mode,
    /// Status message shown in the bottom bar.
    pub status_msg: String,
    /// Path to the database.
    db_path: std::path::PathBuf,
    /// Layout directory for checkpoints.
    checkpoint_dir: std::path::PathBuf,
}

impl App {
    /// Create a new app, loading sessions from the registry.
    pub fn new(config: &Config) -> color_eyre::Result<Self> {
        let sessions = load_sessions(&config.database_path)?;
        let count = sessions.len();
        Ok(Self {
            sessions,
            selected: 0,
            mode: Mode::Normal,
            status_msg: format!("Loaded {count} session(s)"),
            db_path: config.database_path.clone(),
            checkpoint_dir: config.layout_dir.join("../checkpoints"),
        })
    }

    /// Reload sessions from the registry.
    pub fn refresh(&mut self) -> color_eyre::Result<()> {
        self.sessions = load_sessions(&self.db_path)?;
        if self.selected >= self.sessions.len() && !self.sessions.is_empty() {
            self.selected = self.sessions.len() - 1;
        }
        self.status_msg = format!("Refreshed — {} session(s)", self.sessions.len());
        Ok(())
    }

    /// Select the previous session.
    pub fn select_up(&mut self) {
        if !self.sessions.is_empty() {
            if self.selected > 0 {
                self.selected -= 1;
            } else {
                self.selected = self.sessions.len() - 1;
            }
        }
    }

    /// Select the next session.
    pub fn select_down(&mut self) {
        if !self.sessions.is_empty() {
            if self.selected < self.sessions.len() - 1 {
                self.selected += 1;
            } else {
                self.selected = 0;
            }
        }
    }

    /// Get the currently selected session.
    pub fn selected_session(&self) -> Option<&Session> {
        self.sessions.get(self.selected)
    }

    /// Save a checkpoint of the selected session.
    pub fn checkpoint_selected(&mut self) -> color_eyre::Result<()> {
        if let Some(session) = self.selected_session() {
            std::fs::create_dir_all(&self.checkpoint_dir)?;
            let path = CheckpointManager::save(session, None, &self.checkpoint_dir)?;
            self.status_msg = format!("Checkpoint saved: {}", path.display());
        }
        Ok(())
    }
}

fn load_sessions(db_path: &std::path::Path) -> color_eyre::Result<Vec<Session>> {
    let db = Registry::open(db_path)?;
    let sessions = db.list_sessions()?;
    Ok(sessions)
}

// ---------------------------------------------------------------------------
// Rendering
// ---------------------------------------------------------------------------

/// Render the full dashboard frame.
pub fn render(app: &mut App, frame: &mut Frame) {
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1), // title bar
            Constraint::Min(5),    // main body
            Constraint::Length(1), // status bar
        ])
        .split(frame.area());

    render_title_bar(frame, chunks[0]);
    render_body(app, frame, chunks[1]);
    render_status_bar(app, frame, chunks[2]);

    if app.mode == Mode::Help {
        render_help_overlay(frame);
    }
}

fn render_title_bar(frame: &mut Frame, area: Rect) {
    let title = Line::from(vec![
        Span::styled(
            " NZM ",
            Style::default()
                .fg(Color::Black)
                .bg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(" Named Zellij Manager ", Style::default().fg(Color::Cyan)),
        Span::styled(
            format!(" v{}", env!("CARGO_PKG_VERSION")),
            Style::default().fg(Color::DarkGray),
        ),
    ]);
    frame.render_widget(title, area);
}

fn render_body(app: &mut App, frame: &mut Frame, area: Rect) {
    let columns = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(35), Constraint::Percentage(65)])
        .split(area);

    render_session_list(app, frame, columns[0]);
    render_detail_panel(app, frame, columns[1]);
}

fn render_session_list(app: &mut App, frame: &mut Frame, area: Rect) {
    let items: Vec<ListItem> = app
        .sessions
        .iter()
        .enumerate()
        .map(|(i, s)| {
            let status_icon = match s.status {
                SessionStatus::Running => "●",
                SessionStatus::Stopped => "○",
                SessionStatus::Detached => "◔",
            };
            let agent_count = s.agents.len();
            let line = Line::from(vec![
                Span::styled(
                    format!(" {status_icon} "),
                    Style::default().fg(session_status_color(s.status)),
                ),
                Span::raw(format!("{:<20}", s.name)),
                Span::styled(
                    format!(" {agent_count}"),
                    Style::default().fg(Color::DarkGray),
                ),
            ]);
            let style = if i == app.selected {
                Style::default().bg(Color::DarkGray).fg(Color::White)
            } else {
                Style::default()
            };
            ListItem::new(line).style(style)
        })
        .collect();

    let list = List::new(items).block(Block::default().borders(Borders::RIGHT).title(" Sessions "));

    // We need a ListState for rendering, but it's consumed each frame.
    // Create a local one.
    let mut state = ListState::default();
    state.select(Some(app.selected));
    frame.render_stateful_widget(list, area, &mut state);
}

fn render_detail_panel(app: &mut App, frame: &mut Frame, area: Rect) {
    let inner = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(4), Constraint::Min(3)])
        .split(area);

    // Session metadata
    let meta_block = Block::default()
        .title(" Session Info ")
        .borders(Borders::BOTTOM);
    let meta_inner = meta_block.inner(inner[0]);
    frame.render_widget(meta_block, inner[0]);

    if let Some(session) = app.selected_session() {
        let lines = vec![
            Line::from(vec![
                Span::styled("Name:      ", Style::default().fg(Color::DarkGray)),
                Span::raw(&session.name),
            ]),
            Line::from(vec![
                Span::styled("Status:    ", Style::default().fg(Color::DarkGray)),
                Span::styled(
                    session.status.to_string(),
                    Style::default().fg(session_status_color(session.status)),
                ),
            ]),
            Line::from(vec![
                Span::styled("Created:   ", Style::default().fg(Color::DarkGray)),
                Span::raw(session.created_at.format("%Y-%m-%d %H:%M:%S").to_string()),
            ]),
        ];
        let meta = Paragraph::new(lines);
        frame.render_widget(meta, meta_inner);

        // Agent list
        let agent_lines: Vec<Line> = if session.agents.is_empty() {
            vec![Line::from(Span::styled(
                "  No agents registered",
                Style::default().fg(Color::DarkGray),
            ))]
        } else {
            session
                .agents
                .iter()
                .map(|a| {
                    let type_str = format!("{:<12}", agent_type_short(a.agent_type));
                    let status_icon = agent_status_icon(a.status);
                    let pane_str = a
                        .zellij_pane_id
                        .map(|id| format!("pane:{id}"))
                        .unwrap_or_else(|| "pane:?".to_string());
                    Line::from(vec![
                        Span::styled(
                            format!(" {status_icon} "),
                            Style::default().fg(agent_status_color(a.status)),
                        ),
                        Span::styled(type_str, Style::default().add_modifier(Modifier::BOLD)),
                        Span::raw(format!("{:<16}", a.label)),
                        Span::styled(pane_str, Style::default().fg(Color::DarkGray)),
                    ])
                })
                .collect()
        };

        let agents = Paragraph::new(agent_lines)
            .block(Block::default().title(" Agents ").borders(Borders::NONE));
        frame.render_widget(agents, inner[1]);
    } else {
        let empty = Paragraph::new("No sessions found.\n\nPress 'q' to quit.")
            .style(Style::default().fg(Color::DarkGray));
        frame.render_widget(empty, inner[0]);
    }
}

fn render_status_bar(app: &App, frame: &mut Frame, area: Rect) {
    let shortcuts = match app.mode {
        Mode::Normal => " ↑/↓:nav  Enter:attach  d:kill  r:refresh  s:checkpoint  ?:help  q:quit",
        Mode::Help => " Esc/?:close help",
        Mode::ConfirmKill => " y:confirm  n:cancel",
    };
    let bar = Line::from(vec![
        Span::styled(
            shortcuts,
            Style::default().bg(Color::DarkGray).fg(Color::White),
        ),
        Span::styled(
            format!(" {}", app.status_msg),
            Style::default().bg(Color::DarkGray).fg(Color::Yellow),
        ),
    ]);
    frame.render_widget(bar, area);
}

fn render_help_overlay(frame: &mut Frame) {
    let area = centered_rect(50, 50, frame.area());
    frame.render_widget(Clear, area);

    let help_text = vec![
        Line::from(""),
        Line::from(Span::styled(
            "  NZM Dashboard — Keyboard Shortcuts",
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        )),
        Line::from(""),
        Line::from("  ↑/k         Move up"),
        Line::from("  ↓/j         Move down"),
        Line::from("  Enter       Attach to session"),
        Line::from("  d/Delete    Kill session"),
        Line::from("  r           Refresh session list"),
        Line::from("  s           Save checkpoint"),
        Line::from("  ?           Toggle this help"),
        Line::from("  q/Esc       Quit dashboard"),
        Line::from(""),
        Line::from(Span::styled(
            "  Press ? or Esc to close",
            Style::default().fg(Color::DarkGray),
        )),
    ];

    let help = Paragraph::new(help_text)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::Cyan))
                .title(" Help "),
        )
        .wrap(Wrap { trim: true });
    frame.render_widget(help, area);
}

fn centered_rect(percent_x: u16, percent_y: u16, r: Rect) -> Rect {
    let popup_layout = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Percentage((100 - percent_y) / 2),
            Constraint::Percentage(percent_y),
            Constraint::Percentage((100 - percent_y) / 2),
        ])
        .split(r);

    Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage((100 - percent_x) / 2),
            Constraint::Percentage(percent_x),
            Constraint::Percentage((100 - percent_x) / 2),
        ])
        .split(popup_layout[1])[1]
}

// ---------------------------------------------------------------------------
// Color helpers
// ---------------------------------------------------------------------------

fn session_status_color(status: SessionStatus) -> Color {
    match status {
        SessionStatus::Running => Color::Green,
        SessionStatus::Stopped => Color::Red,
        SessionStatus::Detached => Color::Yellow,
    }
}

fn agent_status_color(status: AgentStatus) -> Color {
    match status {
        AgentStatus::Idle => Color::Green,
        AgentStatus::Busy => Color::Yellow,
        AgentStatus::Waiting => Color::Blue,
        AgentStatus::Error => Color::Red,
        AgentStatus::Unknown => Color::DarkGray,
        AgentStatus::Stopped => Color::Red,
    }
}

fn agent_status_icon(status: AgentStatus) -> &'static str {
    match status {
        AgentStatus::Idle => "○",
        AgentStatus::Busy => "●",
        AgentStatus::Waiting => "◔",
        AgentStatus::Error => "✖",
        AgentStatus::Unknown => "?",
        AgentStatus::Stopped => "×",
    }
}

fn agent_type_short(t: AgentType) -> &'static str {
    match t {
        AgentType::ClaudeCode => "claude-code",
        AgentType::Codex => "codex",
        AgentType::Gemini => "gemini",
        AgentType::Shell => "shell",
    }
}

// ---------------------------------------------------------------------------
// Event loop
// ---------------------------------------------------------------------------

/// Run the interactive TUI dashboard.
pub fn run_dashboard(config: &Config) -> color_eyre::Result<()> {
    let terminal = ratatui::init();
    let result = run(terminal, config);
    ratatui::restore();
    result
}

fn run(mut terminal: ratatui::DefaultTerminal, config: &Config) -> color_eyre::Result<()> {
    let mut app = App::new(config)?;

    loop {
        terminal.draw(|frame| render(&mut app, frame))?;

        // Poll for events with a timeout so we can still refresh periodically.
        if event::poll(std::time::Duration::from_millis(250))? {
            if let Event::Key(key) = event::read()? {
                if key.kind != KeyEventKind::Press {
                    continue;
                }
                match app.mode {
                    Mode::Normal => {
                        handle_normal(&mut app, key.code)?;
                    }
                    Mode::Help => handle_help(&mut app, key.code),
                    Mode::ConfirmKill => {
                        handle_confirm(&mut app, key.code)?;
                    }
                }
            }
        }
    }
}

fn handle_normal(app: &mut App, key: KeyCode) -> color_eyre::Result<bool> {
    match key {
        KeyCode::Char('q') | KeyCode::Esc => {
            return Err(color_eyre::eyre::eyre!("quit"));
        }
        KeyCode::Char('j') | KeyCode::Down => app.select_down(),
        KeyCode::Char('k') | KeyCode::Up => app.select_up(),
        KeyCode::Char('r') => {
            app.refresh()?;
        }
        KeyCode::Char('?') => {
            app.mode = Mode::Help;
        }
        KeyCode::Char('s') => {
            if let Err(e) = app.checkpoint_selected() {
                app.status_msg = format!("Checkpoint failed: {e}");
            }
        }
        KeyCode::Char('d') | KeyCode::Delete => {
            if app.selected_session().is_some() {
                app.mode = Mode::ConfirmKill;
                app.status_msg = "Confirm kill? (y/n)".to_string();
            }
        }
        KeyCode::Enter => {
            if let Some(session) = app.selected_session().cloned() {
                app.status_msg = format!("Attaching to '{}' — detach with Ctrl-o d", session.name);
                let client = ZellijClient::new();
                if let Err(e) = client.attach(&session.name) {
                    app.status_msg = format!("Attach failed: {e}");
                }
            }
        }
        _ => {}
    }
    Ok(true)
}

fn handle_help(app: &mut App, key: KeyCode) {
    match key {
        KeyCode::Char('?') | KeyCode::Char('q') | KeyCode::Esc => {
            app.mode = Mode::Normal;
            app.status_msg.clear();
        }
        _ => {}
    }
}

fn handle_confirm(app: &mut App, key: KeyCode) -> color_eyre::Result<bool> {
    match key {
        KeyCode::Char('y') | KeyCode::Char('Y') => {
            if let Some(session) = app.selected_session().cloned() {
                // Kill the real zellij session (tolerate it already being gone).
                let client = ZellijClient::new();
                if let Err(e) = client.kill_session(&session.name) {
                    tracing::warn!("zellij kill-session for '{}' returned: {e:#}", session.name);
                }
                let db = Registry::open(&app.db_path)?;
                db.delete_session(&session.name)?;
                app.refresh()?;
                app.status_msg = format!("Killed session '{}'", session.name);
            }
            app.mode = Mode::Normal;
        }
        KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => {
            app.mode = Mode::Normal;
            app.status_msg = "Cancelled".to_string();
        }
        _ => {}
    }
    Ok(true)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::Agent;
    use crate::registry::Registry;
    use chrono::Utc;
    use uuid::Uuid;

    fn make_config() -> Config {
        Config::default()
    }

    fn session_with_agents(name: &str) -> Session {
        let now = Utc::now();
        let mut session = Session::new(name.into(), None, now, SessionStatus::Running);
        session.agents = vec![
            Agent::new(
                Uuid::new_v4(),
                AgentType::ClaudeCode,
                "backend".into(),
                Some(42),
                name.into(),
                AgentStatus::Idle,
                now,
            ),
            Agent::new(
                Uuid::new_v4(),
                AgentType::Codex,
                "frontend".into(),
                Some(43),
                name.into(),
                AgentStatus::Busy,
                now,
            ),
        ];
        session
    }

    #[test]
    fn app_new_loads_sessions() {
        let config = make_config();
        // With default config path, the database may not exist yet.
        // App::new should handle that gracefully or we create it.
        let db_dir = std::env::temp_dir().join("nzm_test_tui");
        std::fs::create_dir_all(&db_dir).ok();
        let db_path = db_dir.join("test.db");
        let db = Registry::open(&db_path).unwrap();
        db.save_session(&session_with_agents("test-session"))
            .unwrap();
        drop(db);

        let mut custom_config = config;
        custom_config.database_path = db_path;
        let app = App::new(&custom_config).unwrap();
        assert_eq!(app.sessions.len(), 1);
        assert_eq!(app.sessions[0].name, "test-session");

        // Cleanup
        std::fs::remove_dir_all(&db_dir).ok();
    }

    #[test]
    fn select_up_down_wraps() {
        let mut app = App {
            sessions: vec![
                Session::new("a".into(), None, Utc::now(), SessionStatus::Running),
                Session::new("b".into(), None, Utc::now(), SessionStatus::Running),
                Session::new("c".into(), None, Utc::now(), SessionStatus::Running),
            ],
            selected: 0,
            mode: Mode::Normal,
            status_msg: String::new(),
            db_path: std::path::PathBuf::from("/dev/null"),
            checkpoint_dir: std::path::PathBuf::from("/tmp"),
        };

        assert_eq!(app.selected, 0);
        app.select_up();
        assert_eq!(app.selected, 2); // wraps to last
        app.select_down();
        assert_eq!(app.selected, 0); // wraps to first
        app.select_down();
        assert_eq!(app.selected, 1);
        app.select_down();
        assert_eq!(app.selected, 2);
    }

    #[test]
    fn select_empty_sessions() {
        let mut app = App {
            sessions: vec![],
            selected: 0,
            mode: Mode::Normal,
            status_msg: String::new(),
            db_path: std::path::PathBuf::from("/dev/null"),
            checkpoint_dir: std::path::PathBuf::from("/tmp"),
        };
        app.select_up();
        assert_eq!(app.selected, 0);
        app.select_down();
        assert_eq!(app.selected, 0);
    }

    #[test]
    fn selected_session_returns_correct() {
        let app = App {
            sessions: vec![
                Session::new("alpha".into(), None, Utc::now(), SessionStatus::Running),
                Session::new("beta".into(), None, Utc::now(), SessionStatus::Stopped),
            ],
            selected: 1,
            mode: Mode::Normal,
            status_msg: String::new(),
            db_path: std::path::PathBuf::from("/dev/null"),
            checkpoint_dir: std::path::PathBuf::from("/tmp"),
        };
        assert_eq!(app.selected_session().unwrap().name, "beta");
    }

    #[test]
    fn color_helpers() {
        assert_eq!(session_status_color(SessionStatus::Running), Color::Green);
        assert_eq!(session_status_color(SessionStatus::Stopped), Color::Red);
        assert_eq!(agent_status_color(AgentStatus::Idle), Color::Green);
        assert_eq!(agent_status_color(AgentStatus::Busy), Color::Yellow);
        assert_eq!(agent_status_color(AgentStatus::Error), Color::Red);
    }

    #[test]
    fn status_icons() {
        assert_eq!(agent_status_icon(AgentStatus::Idle), "○");
        assert_eq!(agent_status_icon(AgentStatus::Busy), "●");
        assert_eq!(agent_status_icon(AgentStatus::Error), "✖");
    }

    #[test]
    fn mode_transitions() {
        let mut app = App {
            sessions: vec![Session::new(
                "x".into(),
                None,
                Utc::now(),
                SessionStatus::Running,
            )],
            selected: 0,
            mode: Mode::Normal,
            status_msg: String::new(),
            db_path: std::path::PathBuf::from("/dev/null"),
            checkpoint_dir: std::path::PathBuf::from("/tmp"),
        };
        assert_eq!(app.mode, Mode::Normal);
        app.mode = Mode::Help;
        assert_eq!(app.mode, Mode::Help);
        app.mode = Mode::ConfirmKill;
        assert_eq!(app.mode, Mode::ConfirmKill);
    }
}
