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
//!
//! A pass runs in three phases. Evidence is gathered first — the registry
//! snapshot and every required `list-sessions`/`pane_ids` result — with no
//! writes, and every per-session agent read is strict. The complete diff is
//! then computed as full replacement rows (keyed by session name / agent id)
//! plus the public report records. Finally everything is applied inside a
//! single immediate SQLite transaction that re-validates the plan-time
//! snapshot against the live registry, so a concurrent writer is never
//! overwritten by stale evidence. The report is returned only after the
//! transaction commits; any evidence or apply error leaves the database
//! unchanged.

use color_eyre::eyre::{Context, Result};

use crate::agent::{Agent, AgentStatus};
use crate::registry::Registry;
use crate::session::{Session, SessionStatus};
use crate::zellij::ZellijClient;

/// One observed session lifecycle transition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionChange {
    /// Name of the affected session.
    pub name: String,
    /// Status the session had when the plan was computed.
    pub old: SessionStatus,
    /// Status the session will have after the diff is applied.
    pub new: SessionStatus,
}

/// One observed agent change: a status transition, a pane rebinding, or both.
///
/// Pane-only rebindings carry equal `old_status`/`new_status`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentChange {
    /// Name of the parent session.
    pub session: String,
    /// Pane-title label of the affected agent.
    pub agent_label: String,
    /// Status the agent had when the plan was computed.
    pub old_status: AgentStatus,
    /// Status the agent will have after the diff is applied.
    pub new_status: AgentStatus,
    /// Pane binding the agent had when the plan was computed.
    pub old_pane_id: Option<u64>,
    /// Pane binding the agent will have after the diff is applied.
    pub new_pane_id: Option<u64>,
}

/// Outcome of a committed reconciliation pass.
///
/// Every change listed here is already committed: the report is produced
/// only after the single apply transaction commits. An empty report means
/// the pass was idempotent.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct SyncReport {
    /// Registered sessions examined.
    pub sessions_checked: usize,
    /// Committed session status transitions.
    pub session_changes: Vec<SessionChange>,
    /// Committed agent status transitions and pane rebindings.
    pub agent_changes: Vec<AgentChange>,
}

/// Evidence plus the precomputed diff of one reconciliation pass.
///
/// Internal seam: [`sync_registry`] is the only public entry point. The
/// replacement rows are keyed by the unique session name / agent id so the
/// apply transaction never infers write targets from non-unique labels.
pub(crate) struct ReconciliationPlan {
    /// Registry snapshot the diff was computed from (apply-phase validation).
    pub(crate) snapshot: Vec<Session>,
    /// Complete replacement session rows, one per changed session.
    pub(crate) session_replacements: Vec<Session>,
    /// Complete replacement agent rows, one per changed agent.
    pub(crate) agent_replacements: Vec<Agent>,
    /// Public change records, returned only after a successful commit.
    pub(crate) report: SyncReport,
}

/// Reconcile the registry against live zellij state.
///
/// Gathers all evidence first, computes the complete diff, then applies it in
/// one immediate transaction that re-validates the plan-time registry
/// snapshot. Returns `Err` — with the database unchanged — on any evidence
/// error, concurrent modification, or apply failure.
pub fn sync_registry(db: &Registry, client: &ZellijClient) -> Result<SyncReport> {
    let plan = reconciliation_plan(db, client)?;
    db.apply_reconciliation(
        &plan.snapshot,
        &plan.session_replacements,
        &plan.agent_replacements,
    )
    .with_context(|| "Failed to apply reconciliation diff")?;
    Ok(plan.report)
}

/// Evidence and plan phase of a reconciliation pass — no writes.
///
/// Returns the registry snapshot the plan was computed from (used by the
/// apply transaction to detect concurrent modification) plus the planned
/// replacement rows and public change records. Exposed at crate visibility
/// for the deterministic stale-snapshot regression.
pub(crate) fn reconciliation_plan(
    db: &Registry,
    client: &ZellijClient,
) -> Result<ReconciliationPlan> {
    let sessions = db
        .list_sessions()
        .with_context(|| "Failed to query registered sessions")?;
    let live = client
        .list_sessions()
        .with_context(|| "Failed to query zellij sessions")?;

    let mut session_replacements = Vec::new();
    let mut agent_replacements = Vec::new();
    let mut session_changes = Vec::new();
    let mut agent_changes = Vec::new();

    for session in &sessions {
        let running = live.iter().any(|n| n == &session.name);
        if !running {
            // Session is gone. Every agent is stopped and its pane binding is void.
            for agent in &session.agents {
                if agent.status != AgentStatus::Stopped || agent.zellij_pane_id.is_some() {
                    agent_replacements.push(stopped(agent));
                    agent_changes.push(AgentChange {
                        session: session.name.clone(),
                        agent_label: agent.label.clone(),
                        old_status: agent.status,
                        new_status: AgentStatus::Stopped,
                        old_pane_id: agent.zellij_pane_id,
                        new_pane_id: None,
                    });
                }
            }
            if session.status != SessionStatus::Stopped {
                session_replacements.push(Session::new(
                    session.name.clone(),
                    session.layout_path.clone(),
                    session.created_at,
                    SessionStatus::Stopped,
                ));
                session_changes.push(SessionChange {
                    name: session.name.clone(),
                    old: session.status,
                    new: SessionStatus::Stopped,
                });
            }
            continue;
        }

        let panes = client
            .pane_ids(&session.name)
            .with_context(|| format!("Failed to list panes for session '{}'", session.name))?;

        if session.status == SessionStatus::Stopped {
            session_replacements.push(Session::new(
                session.name.clone(),
                session.layout_path.clone(),
                session.created_at,
                SessionStatus::Running,
            ));
            session_changes.push(SessionChange {
                name: session.name.clone(),
                old: SessionStatus::Stopped,
                new: SessionStatus::Running,
            });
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
                        let new_status = if recovered {
                            AgentStatus::Idle
                        } else {
                            agent.status
                        };
                        agent_replacements.push(Agent::new(
                            agent.id,
                            agent.agent_type,
                            agent.label.clone(),
                            Some(id),
                            agent.session_name.clone(),
                            new_status,
                            agent.created_at,
                        ));
                        agent_changes.push(AgentChange {
                            session: session.name.clone(),
                            agent_label: agent.label.clone(),
                            old_status: agent.status,
                            new_status,
                            old_pane_id: agent.zellij_pane_id,
                            new_pane_id: Some(id),
                        });
                    }
                }
                None => {
                    if agent.status != AgentStatus::Stopped || agent.zellij_pane_id.is_some() {
                        agent_replacements.push(stopped(agent));
                        agent_changes.push(AgentChange {
                            session: session.name.clone(),
                            agent_label: agent.label.clone(),
                            old_status: agent.status,
                            new_status: AgentStatus::Stopped,
                            old_pane_id: agent.zellij_pane_id,
                            new_pane_id: None,
                        });
                    }
                }
            }
        }
    }

    let sessions_checked = sessions.len();
    Ok(ReconciliationPlan {
        snapshot: sessions,
        session_replacements,
        agent_replacements,
        report: SyncReport {
            sessions_checked,
            session_changes,
            agent_changes,
        },
    })
}

/// Replacement row with the pane binding voided and status set to `Stopped`.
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
    use rusqlite::Connection;

    use crate::agent::AgentType;
    use crate::registry::RegistryError;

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
            AgentType::Codex,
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
        assert_eq!(
            report.session_changes,
            [SessionChange {
                name: "ghost".into(),
                old: SessionStatus::Running,
                new: SessionStatus::Stopped,
            }]
        );
        assert_eq!(
            report.agent_changes,
            [AgentChange {
                session: "ghost".into(),
                agent_label: "cc_1".into(),
                old_status: AgentStatus::Idle,
                new_status: AgentStatus::Stopped,
                old_pane_id: Some(7),
                new_pane_id: None,
            }]
        );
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

        assert!(report.session_changes.is_empty());
        // Pane-only rebinding: statuses unchanged.
        assert_eq!(
            report.agent_changes,
            [AgentChange {
                session: "live".into(),
                agent_label: "cc_1".into(),
                old_status: AgentStatus::Idle,
                new_status: AgentStatus::Idle,
                old_pane_id: Some(7),
                new_pane_id: Some(9),
            }]
        );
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

        assert!(report.session_changes.is_empty());
        assert_eq!(
            report.agent_changes,
            [AgentChange {
                session: "live".into(),
                agent_label: "cc_1".into(),
                old_status: AgentStatus::Idle,
                new_status: AgentStatus::Stopped,
                old_pane_id: Some(7),
                new_pane_id: None,
            }]
        );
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

        assert_eq!(
            report.session_changes,
            [SessionChange {
                name: "back".into(),
                old: SessionStatus::Stopped,
                new: SessionStatus::Running,
            }]
        );
        assert_eq!(
            report.agent_changes,
            [AgentChange {
                session: "back".into(),
                agent_label: "cc_1".into(),
                old_status: AgentStatus::Stopped,
                new_status: AgentStatus::Idle,
                old_pane_id: Some(7),
                new_pane_id: Some(2),
            }]
        );
        let s = db.load_session("back").unwrap().unwrap();
        assert_eq!(s.status, SessionStatus::Running);
        let agents = db.load_agents("back").unwrap();
        assert_eq!(agents[0].status, AgentStatus::Idle);
        assert_eq!(agents[0].zellij_pane_id, Some(2));
    }

    #[test]
    fn stopped_agent_with_stale_binding_is_cleared_once() {
        let db = setup("ghost", AgentStatus::Stopped);
        let fx = fake_bin("case \"$@\" in *list-sessions*) printf '%b' 'other\\n' ;; esac");

        let first = sync_registry(&db, &client(&fx)).unwrap();
        assert_eq!(first.agent_changes.len(), 1);
        assert_eq!(first.agent_changes[0].old_status, AgentStatus::Stopped);
        assert_eq!(first.agent_changes[0].new_status, AgentStatus::Stopped);
        assert_eq!(first.agent_changes[0].old_pane_id, Some(7));
        assert_eq!(first.agent_changes[0].new_pane_id, None);
        assert_eq!(db.load_agents("ghost").unwrap()[0].zellij_pane_id, None);

        let second = sync_registry(&db, &client(&fx)).unwrap();
        assert!(second.agent_changes.is_empty());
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
        assert!(second.session_changes.is_empty());
        assert!(second.agent_changes.is_empty());
    }

    #[test]
    fn mid_pass_evidence_failure_writes_nothing() {
        // Two sessions: alpha would be recovered and beta is stable. Beta's
        // `list-panes` fails after alpha's evidence was gathered; the pass
        // must fail with no writes at all.
        let db = setup("alpha", AgentStatus::Stopped);
        db.save_session(&Session::new(
            "alpha".into(),
            None,
            Utc::now(),
            SessionStatus::Stopped,
        ))
        .unwrap();
        let beta_now = Utc::now();
        db.save_session(&Session::new(
            "beta".into(),
            None,
            beta_now,
            SessionStatus::Running,
        ))
        .unwrap();
        db.save_agent(&Agent::new(
            uuid::Uuid::new_v4(),
            AgentType::Codex,
            "cod_1".into(),
            Some(4),
            "beta".into(),
            AgentStatus::Idle,
            beta_now,
        ))
        .unwrap();

        let fx = fake_bin(
            "case \"$@\" in\n\
             \x20 *list-sessions*) printf '%b' 'alpha\\nbeta\\n' ;;\n\
             \x20 *beta*) exit 1 ;;\n\
             \x20 *list-panes*) printf '%b' 'PANE_ID  TYPE  TITLE\\nterminal_2  terminal  cc_1\\n' ;;\n\
             esac",
        );

        let err = sync_registry(&db, &client(&fx)).unwrap_err();
        assert!(format!("{err:?}").contains("beta"));

        // Neither the recovered alpha nor the stable beta was mutated.
        let alpha = db.load_session("alpha").unwrap().unwrap();
        assert_eq!(alpha.status, SessionStatus::Stopped);
        let alpha_agents = db.load_agents("alpha").unwrap();
        assert_eq!(alpha_agents[0].status, AgentStatus::Stopped);
        assert_eq!(alpha_agents[0].zellij_pane_id, Some(7));
        let beta = db.load_session("beta").unwrap().unwrap();
        assert_eq!(beta.status, SessionStatus::Running);
        let beta_agents = db.load_agents("beta").unwrap();
        assert_eq!(beta_agents[0].status, AgentStatus::Idle);
        assert_eq!(beta_agents[0].zellij_pane_id, Some(4));
    }

    #[test]
    fn agent_load_failure_aborts_pass_without_writes() {
        // A registered session whose agent rows cannot be parsed must abort
        // the pass — an agentless snapshot must not masquerade as a clean
        // reconciliation that then marks the session stopped.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nzm.db");
        {
            let db = Registry::open(&path).unwrap();
            let now = Utc::now();
            let session = Session::new("ghost".into(), None, now, SessionStatus::Running);
            db.save_session(&session).unwrap();
            db.save_agent(&Agent::new(
                uuid::Uuid::new_v4(),
                AgentType::Codex,
                "cc_1".into(),
                Some(7),
                "ghost".into(),
                AgentStatus::Idle,
                now,
            ))
            .unwrap();
        }
        // Corrupt the persisted agent id so the per-session agent query fails.
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute("UPDATE agents SET id = 'not-a-uuid'", [])
                .unwrap();
        }

        let db = Registry::open(&path).unwrap();
        let fx = fake_bin("case \"$@\" in *list-sessions*) printf '%b' 'other\\n' ;; esac");

        let err = sync_registry(&db, &client(&fx)).unwrap_err();
        assert!(format!("{err:?}").contains("registered sessions"));

        // Nothing was written: the would-be plan (session + agent stopped)
        // never applied.
        let conn = Connection::open(&path).unwrap();
        let status: String = conn
            .query_row(
                "SELECT status FROM sessions WHERE name = 'ghost'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(status, "Running");
        let agent_status: String = conn
            .query_row(
                "SELECT status FROM agents WHERE session_name = 'ghost'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(agent_status, "Idle");
    }

    #[test]
    fn stale_snapshot_conflict_preserves_concurrent_write() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nzm.db");
        let db = Registry::open(&path).unwrap();
        let now = Utc::now();
        let session = Session::new("ghost".into(), None, now, SessionStatus::Running);
        db.save_session(&session).unwrap();
        db.save_agent(&Agent::new(
            uuid::Uuid::new_v4(),
            AgentType::Codex,
            "cc_1".into(),
            Some(7),
            "ghost".into(),
            AgentStatus::Idle,
            now,
        ))
        .unwrap();

        let fx = fake_bin("case \"$@\" in *list-sessions*) printf '%b' 'other\\n' ;; esac");
        let client = client(&fx);

        // Evidence and plan are computed while the session is still live.
        let plan = reconciliation_plan(&db, &client).unwrap();
        assert_eq!(plan.report.session_changes.len(), 1);
        assert_eq!(plan.report.agent_changes.len(), 1);

        // A concurrent writer (second registry connection) deletes the row.
        let other = Registry::open(&path).unwrap();
        other.delete_session("ghost").unwrap();

        // The stale plan must be rejected without applying anything.
        let err = db
            .apply_reconciliation(
                &plan.snapshot,
                &plan.session_replacements,
                &plan.agent_replacements,
            )
            .unwrap_err();
        assert!(matches!(err, RegistryError::ConcurrentModification));

        // The concurrent deletion is preserved and the stale mutations were
        // not applied.
        assert!(db.load_session("ghost").unwrap().is_none());

        // A fresh pass recomputes from the new state and reports nothing.
        let fresh = sync_registry(&db, &client).unwrap();
        assert_eq!(fresh.sessions_checked, 0);
        assert!(fresh.session_changes.is_empty());
        assert!(fresh.agent_changes.is_empty());
    }
}
