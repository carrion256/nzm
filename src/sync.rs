//! Registry ↔ zellij reconciliation (`nzm sync`).
//!
//! `sync` reconciles the persisted session/agent registry against live zellij
//! state. It is the repair path for drift:
//!
//! - sessions killed outside NZM (e.g. raw `zellij kill-session`)
//! - agent panes closed by hand
//! - pane ids invalidated by a zellij/server restart
//!
//! Reconciliation is evidence-driven only: statuses change when the observed
//! zellij state contradicts the registry, and pane bindings are healed from
//! pane titles, which carry the agent label (see `spawn_session`).

use color_eyre::eyre::{Context, Result};

use crate::agent::{Agent, AgentStatus};
use crate::registry::Registry;
use crate::session::{Session, SessionStatus};
use crate::zellij::ZellijClient;

/// Outcome of a reconciliation pass.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct SyncReport {
    /// Registered sessions examined.
    pub sessions_checked: usize,
    /// Sessions observed dead and marked `Stopped`.
    pub sessions_stopped: Vec<String>,
    /// Sessions observed alive again and restored to `Running`.
    pub sessions_recovered: Vec<String>,
    /// Agents whose pane is gone, marked `Stopped`.
    pub agents_stopped: usize,
    /// Agents observed alive again after being stopped, restored to `Idle`.
    pub agents_recovered: usize,
    /// Pane bindings healed from live pane titles.
    pub panes_rebound: usize,
}

/// Reconcile the registry against live zellij state.
pub fn sync_registry(db: &Registry, client: &ZellijClient) -> Result<SyncReport> {
    let sessions = db
        .list_sessions()
        .with_context(|| "Failed to query registered sessions")?;
    let live = client
        .list_sessions()
        .with_context(|| "Failed to query zellij sessions")?;

    let mut report = SyncReport {
        sessions_checked: sessions.len(),
        ..Default::default()
    };

    for session in sessions {
        let running = live.iter().any(|n| n == &session.name);
        if !running {
            // Session is gone. Every agent is stopped and its pane binding is void.
            for agent in &session.agents {
                if agent.status != AgentStatus::Stopped {
                    db.save_agent(&stopped(agent))?;
                    report.agents_stopped += 1;
                }
            }
            if session.status != SessionStatus::Stopped {
                db.save_session(&Session::new(
                    session.name.clone(),
                    session.layout_path.clone(),
                    session.created_at,
                    SessionStatus::Stopped,
                ))?;
                report.sessions_stopped.push(session.name.clone());
            }
            continue;
        }

        let panes = client
            .pane_ids(&session.name)
            .with_context(|| format!("Failed to list panes for session '{}'", session.name))?;

        if session.status == SessionStatus::Stopped {
            db.save_session(&Session::new(
                session.name.clone(),
                session.layout_path.clone(),
                session.created_at,
                SessionStatus::Running,
            ))?;
            report.sessions_recovered.push(session.name.clone());
        }

        for agent in &session.agents {
            // A live title match is authoritative (titles carry agent labels).
            // Fall back to the stored binding only if it still exists.
            let pane = panes
                .iter()
                .find(|(title, _)| title == &agent.label)
                .map(|(_, id)| *id)
                .or_else(|| {
                    agent
                        .zellij_pane_id
                        .filter(|id| panes.iter().any(|(_, pid)| pid == id))
                });

            match pane {
                Some(id) => {
                    let rebound = agent.zellij_pane_id != Some(id);
                    let recovered = agent.status == AgentStatus::Stopped;
                    if rebound || recovered {
                        let status = if recovered {
                            AgentStatus::Idle
                        } else {
                            agent.status
                        };
                        db.save_agent(&Agent::new(
                            agent.id,
                            agent.agent_type,
                            agent.label.clone(),
                            Some(id),
                            agent.session_name.clone(),
                            status,
                            agent.created_at,
                        ))?;
                        if rebound {
                            report.panes_rebound += 1;
                        }
                        if recovered {
                            report.agents_recovered += 1;
                        }
                    }
                }
                None => {
                    if agent.status != AgentStatus::Stopped {
                        db.save_agent(&stopped(agent))?;
                        report.agents_stopped += 1;
                    }
                }
            }
        }
    }

    Ok(report)
}

/// Agent copy with the pane binding voided and status set to `Stopped`.
fn stopped(agent: &Agent) -> Agent {
    Agent::new(
        agent.id,
        agent.agent_type,
        agent.label.clone(),
        None,
        agent.session_name.clone(),
        AgentStatus::Stopped,
        agent.created_at,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    use chrono::Utc;

    struct Fixture {
        _dir: tempfile::TempDir,
    }

    fn fake_bin(extra: &str) -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let script = format!("#!/bin/sh\n{extra}\nexit 0\n");
        let bin = dir.path().join("zellij");
        std::fs::write(&bin, script).unwrap();
        let mut perms = std::fs::metadata(&bin).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&bin, perms).unwrap();
        Fixture { _dir: dir }
    }

    fn client(fx: &Fixture) -> ZellijClient {
        ZellijClient::for_bin(fx._dir.path().join("zellij"))
    }

    fn setup(name: &str, status: AgentStatus) -> Registry {
        let db = Registry::open_in_memory().unwrap();
        let now = Utc::now();
        let session = Session::new(name.into(), None, now, SessionStatus::Running);
        db.save_session(&session).unwrap();
        let agent = Agent::new(
            uuid::Uuid::new_v4(),
            crate::agent::AgentType::Codex,
            "cc_1".into(),
            Some(7),
            name.into(),
            status,
            now,
        );
        db.save_agent(&agent).unwrap();
        db
    }

    #[test]
    fn dead_session_stops_session_and_agents() {
        let db = setup("ghost", AgentStatus::Idle);
        let fx = fake_bin("case \"$@\" in *list-sessions*) printf '%b' 'other\\n' ;; esac");

        let report = sync_registry(&db, &client(&fx)).unwrap();

        assert_eq!(report.sessions_checked, 1);
        assert_eq!(report.sessions_stopped, ["ghost"]);
        assert_eq!(report.agents_stopped, 1);
        assert_eq!(report.sessions_recovered, Vec::<String>::new());
        let s = db.load_session("ghost").unwrap().unwrap();
        assert_eq!(s.status, SessionStatus::Stopped);
        let agents = db.load_agents("ghost").unwrap();
        assert_eq!(agents[0].status, AgentStatus::Stopped);
        assert_eq!(agents[0].zellij_pane_id, None);
    }

    #[test]
    fn alive_session_rebinds_and_keeps_agents() {
        let db = setup("live", AgentStatus::Idle);
        // Pane title carries the label; pane id differs from the stored binding.
        let fx = fake_bin(
            "case \"$@\" in\n\
             \x20 *list-sessions*) printf '%b' 'live\\n' ;;\n\
             \x20 *list-panes*) printf '%b' 'PANE_ID  TYPE  TITLE\\nterminal_9  terminal  cc_1\\n' ;;\n\
             esac",
        );

        let report = sync_registry(&db, &client(&fx)).unwrap();

        assert_eq!(report.panes_rebound, 1);
        assert_eq!(report.agents_stopped, 0);
        let agents = db.load_agents("live").unwrap();
        assert_eq!(agents[0].status, AgentStatus::Idle);
        assert_eq!(agents[0].zellij_pane_id, Some(9));
    }

    #[test]
    fn alive_session_marks_orphaned_agent_stopped() {
        let db = setup("live", AgentStatus::Idle);
        // Session alive but the pane with our label is gone.
        let fx = fake_bin(
            "case \"$@\" in\n\
             \x20 *list-sessions*) printf '%b' 'live\\n' ;;\n\
             \x20 *list-panes*) printf '%b' 'PANE_ID  TYPE  TITLE\\nterminal_0  terminal  other\\n' ;;\n\
             esac",
        );

        let report = sync_registry(&db, &client(&fx)).unwrap();

        assert_eq!(report.agents_stopped, 1);
        let agents = db.load_agents("live").unwrap();
        assert_eq!(agents[0].status, AgentStatus::Stopped);
        assert_eq!(agents[0].zellij_pane_id, None);
    }

    #[test]
    fn recovered_session_heals_session_and_agent() {
        let db = setup("back", AgentStatus::Stopped);
        let now = Utc::now();
        let stopped_session = Session::new("back".into(), None, now, SessionStatus::Stopped);
        db.save_session(&stopped_session).unwrap();
        let fx = fake_bin(
            "case \"$@\" in\n\
             \x20 *list-sessions*) printf '%b' 'back\\n' ;;\n\
             \x20 *list-panes*) printf '%b' 'PANE_ID  TYPE  TITLE\\nterminal_2  terminal  cc_1\\n' ;;\n\
             esac",
        );

        let report = sync_registry(&db, &client(&fx)).unwrap();

        assert_eq!(report.sessions_recovered, ["back"]);
        assert_eq!(report.agents_recovered, 1);
        let s = db.load_session("back").unwrap().unwrap();
        assert_eq!(s.status, SessionStatus::Running);
        let agents = db.load_agents("back").unwrap();
        assert_eq!(agents[0].status, AgentStatus::Idle);
        assert_eq!(agents[0].zellij_pane_id, Some(2));
    }

    #[test]
    fn idempotent_pass_makes_no_changes() {
        let db = setup("live", AgentStatus::Idle);
        let fx = fake_bin(
            "case \"$@\" in\n\
             \x20 *list-sessions*) printf '%b' 'live\\n' ;;\n\
             \x20 *list-panes*) printf '%b' 'PANE_ID  TYPE  TITLE\\nterminal_7  terminal  cc_1\\n' ;;\n\
             esac",
        );

        let first = sync_registry(&db, &client(&fx)).unwrap();
        let second = sync_registry(&db, &client(&fx)).unwrap();

        assert_eq!(first, second);
        assert_eq!(second.panes_rebound, 0);
        assert_eq!(second.agents_stopped, 0);
    }
}
