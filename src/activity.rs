//! Stateless activity evidence (`nzm activity snapshot`).
//!
//! One-shot, read-only activity evidence for registered agents: for each
//! bound, live pane NZM reports a deterministic FNV-1a hash of the exact
//! bytes zellij's `dump-screen` emits; agents whose pane is missing or whose
//! dump fails are reported `unknown`/`probe_failed`; agents the registry
//! marks Error/Stopped are reported as lifecycle evidence without probing.
//!
//! No screen text is parsed, no quiet/idle is inferred, no `AgentStatus` is
//! mutated, and nothing is stored: this is pure evidence for consumers (the
//! notifier-ng adapter) to interpret. The wire schema is frozen by the V9
//! plan and mirrored byte-for-byte by `tests/fixtures/activity_snapshot_v1.json`.

use chrono::{DateTime, Utc};
use color_eyre::eyre::Context;
use serde::Serialize;

use crate::agent::{Agent, AgentStatus};
use crate::config::Config;
use crate::registry::Registry;
use crate::session::Session;
use crate::zellij::ZellijClient;

// ---------------------------------------------------------------------------
// Frozen V9 wire contract
// ---------------------------------------------------------------------------

/// Stateless activity evidence envelope (schema version 1).
///
/// Field names, order, types, and enum values are frozen; consumers reject
/// unknown fields and anything outside the documented enums.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ActivitySnapshot {
    pub version: u8,
    pub generated_at: DateTime<Utc>,
    pub agents: Vec<ActivityAgent>,
}

/// Evidence for one registered agent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ActivityAgent {
    /// `<session>:<label>` — the stable join key; pane ids never enter subjects.
    pub subject: String,
    pub session: String,
    pub agent_label: String,
    pub agent_type: String,
    pub probe: Probe,
    pub signal: Signal,
    pub observed_at: DateTime<Utc>,
    /// 16-character lowercase FNV-1a 64-bit hex of the raw `dump-screen`
    /// bytes, or null when no screen was observed.
    pub screen_hash: Option<String>,
    pub zellij_pane_id: Option<u64>,
    pub lifecycle: Lifecycle,
    pub detail: Option<String>,
}

/// Whether the agent's screen was actually observed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Probe {
    Observed,
    Unknown,
}

/// How the evidence in this entry was obtained.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Signal {
    ScreenObserved,
    Lifecycle,
    ProbeFailed,
}

/// Registry lifecycle truth at snapshot time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Lifecycle {
    Running,
    Stopped,
    Error,
}

// ---------------------------------------------------------------------------
// Deterministic screen hashing
// ---------------------------------------------------------------------------

const FNV1A_OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
const FNV1A_PRIME: u64 = 0x0000_0100_0000_01b3;

/// Deterministic FNV-1a 64-bit hash over exact dump bytes.
///
/// Standard FNV-1a (offset basis `0xcbf29ce484222325`, prime `0x100000001b3`),
/// serialized as 16 lowercase hex digits. Defined over the raw bytes zellij
/// emitted — no UTF-8 lossy conversion — so an identical screen always yields
/// an identical hash.
pub fn screen_hash(bytes: &[u8]) -> String {
    let mut hash = FNV1A_OFFSET_BASIS;
    for &byte in bytes {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(FNV1A_PRIME);
    }
    format!("{hash:016x}")
}

// ---------------------------------------------------------------------------
// Snapshot construction
// ---------------------------------------------------------------------------

/// Build a complete evidence snapshot for every registered agent.
///
/// Stateless and read-only: consults the registry and probes zellij but
/// stores nothing and never mutates [`AgentStatus`]. `now` is a seam so
/// tests can pin timestamps; probing goes through `client` so tests can
/// substitute a fake zellij binary.
pub fn build_snapshot<F>(sessions: &[Session], client: &ZellijClient, now: F) -> ActivitySnapshot
where
    F: Fn() -> DateTime<Utc>,
{
    let generated_at = now();
    let agents = sessions
        .iter()
        .flat_map(|session| {
            session
                .agents
                .iter()
                .map(|agent| agent_evidence(session, agent, client, generated_at))
        })
        .collect();
    ActivitySnapshot {
        version: 1,
        generated_at,
        agents,
    }
}

/// One agent entry. Lifecycle stopped/error overrides probing entirely;
/// every other status is treated as a running pane and probed.
fn agent_evidence(
    session: &Session,
    agent: &Agent,
    client: &ZellijClient,
    observed_at: DateTime<Utc>,
) -> ActivityAgent {
    let (probe, signal, screen_hash, lifecycle, detail) = match agent.status {
        AgentStatus::Stopped => (
            Probe::Unknown,
            Signal::Lifecycle,
            None,
            Lifecycle::Stopped,
            None,
        ),
        AgentStatus::Error => (
            Probe::Unknown,
            Signal::Lifecycle,
            None,
            Lifecycle::Error,
            None,
        ),
        _ => match agent.zellij_pane_id {
            None => (
                Probe::Unknown,
                Signal::ProbeFailed,
                None,
                Lifecycle::Running,
                Some("agent has no bound zellij pane".to_string()),
            ),
            Some(pane) => match client.dump_screen_bytes(&session.name, pane) {
                Ok(bytes) => (
                    Probe::Observed,
                    Signal::ScreenObserved,
                    Some(screen_hash(&bytes)),
                    Lifecycle::Running,
                    None,
                ),
                Err(error) => (
                    Probe::Unknown,
                    Signal::ProbeFailed,
                    None,
                    Lifecycle::Running,
                    Some(format!("pane {pane}: {error}")),
                ),
            },
        },
    };

    ActivityAgent {
        subject: format!("{}:{}", session.name, agent.label),
        session: session.name.clone(),
        agent_label: agent.label.clone(),
        agent_type: agent.agent_type.to_string(),
        probe,
        signal,
        observed_at,
        screen_hash,
        zellij_pane_id: agent.zellij_pane_id,
        lifecycle,
        detail,
    }
}

// ---------------------------------------------------------------------------
// CLI entry point
// ---------------------------------------------------------------------------

/// Handle `activity snapshot` — one-shot stateless activity evidence.
///
/// Exit 0 with exactly one JSON document on stdout when complete evidence
/// was produced (even for zero agents); hard failures (registry
/// open/query/serialization) exit nonzero with empty stdout — diagnostics
/// go to stderr via the error hook in `src/bin/nzm.rs`.
pub fn snapshot() -> color_eyre::Result<()> {
    let config = Config::load()?;
    let db =
        Registry::open(&config.database_path).with_context(|| "Failed to open session registry")?;
    let sessions = db
        .list_sessions()
        .with_context(|| "Failed to query registered sessions")?;

    let client = ZellijClient::new();
    let snapshot = build_snapshot(&sessions, &client, Utc::now);
    let json = serde_json::to_string(&snapshot)?;
    println!("{json}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use std::os::unix::fs::PermissionsExt;
    use uuid::Uuid;

    use crate::agent::AgentType;
    use crate::session::SessionStatus;

    fn fake_zellij(extra: &str) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let script = format!("#!/bin/sh\n{extra}\nexit 0\n");
        let bin = dir.path().join("zellij");
        std::fs::write(&bin, script).unwrap();
        let mut perms = std::fs::metadata(&bin).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&bin, perms).unwrap();
        dir
    }

    fn client(dir: &tempfile::TempDir) -> ZellijClient {
        ZellijClient::for_bin(dir.path().join("zellij"))
    }

    fn fixed_now() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 8, 19, 9, 30, 0).unwrap()
    }

    fn agent_in(
        session_name: &str,
        agent_type: AgentType,
        label: &str,
        pane: Option<u64>,
        status: AgentStatus,
    ) -> Agent {
        Agent::new(
            Uuid::from_u128(0), // not part of the activity contract
            agent_type,
            label.to_string(),
            pane,
            session_name.to_string(),
            status,
            fixed_now(),
        )
    }

    fn session(name: &str, agents: Vec<Agent>) -> Session {
        Session {
            name: name.to_string(),
            agents,
            layout_path: None,
            created_at: fixed_now(),
            status: SessionStatus::Running,
        }
    }

    #[test]
    fn screen_hash_is_standard_fnv1a64_lowercase_hex() {
        assert_eq!(screen_hash(b""), "cbf29ce484222325");
        assert_eq!(screen_hash(b"a"), "af63dc4c8601ec8c");
        assert_eq!(screen_hash(b"foobar"), "85944171f73967e8");
    }

    #[test]
    fn zero_agents_succeeds() {
        let snap = build_snapshot(
            &[session("empty", vec![])],
            &client(&fake_zellij("exit 99")),
            fixed_now,
        );
        assert_eq!(snap.version, 1);
        assert!(snap.agents.is_empty());
    }

    #[test]
    fn observed_agent_reports_screen_hash() {
        let fx = fake_zellij("printf 'claude output\\n'");
        let sessions = vec![session(
            "sess",
            vec![agent_in(
                "sess",
                AgentType::ClaudeCode,
                "cc_1",
                Some(7),
                AgentStatus::Idle,
            )],
        )];
        let snap = build_snapshot(&sessions, &client(&fx), fixed_now);
        let entry = &snap.agents[0];
        assert_eq!(entry.subject, "sess:cc_1");
        assert_eq!(entry.session, "sess");
        assert_eq!(entry.agent_label, "cc_1");
        assert_eq!(entry.agent_type, "claude-code");
        assert_eq!(entry.probe, Probe::Observed);
        assert_eq!(entry.signal, Signal::ScreenObserved);
        assert_eq!(entry.screen_hash.as_deref(), Some("444021d1f31080fa"));
        assert_eq!(entry.zellij_pane_id, Some(7));
        assert_eq!(entry.lifecycle, Lifecycle::Running);
        assert_eq!(entry.detail, None);
        assert_eq!(entry.observed_at, fixed_now());
    }

    #[test]
    fn observed_hash_covers_invalid_utf8_bytes() {
        // 0xff is not valid UTF-8; the frozen contract hashes raw dump bytes,
        // so the hash must differ from the lossy-converted text's hash.
        let fx = fake_zellij("printf 'caf\\377\\n'");
        let sessions = vec![session(
            "sess",
            vec![agent_in(
                "sess",
                AgentType::Shell,
                "sh_0",
                Some(2),
                AgentStatus::Busy,
            )],
        )];
        let snap = build_snapshot(&sessions, &client(&fx), fixed_now);
        let entry = &snap.agents[0];
        assert_eq!(entry.probe, Probe::Observed);
        assert_eq!(entry.screen_hash.as_deref(), Some("48f5c73acfaf0d24"));
        assert_ne!(
            entry.screen_hash.as_deref(),
            Some(screen_hash("caf\u{fffd}\n".as_bytes()).as_str())
        );
    }

    #[test]
    fn missing_binding_yields_probe_failed() {
        // The fake exits 99 on any invocation: evidence must be produced
        // without probing when no pane is bound.
        let fx = fake_zellij("exit 99");
        let sessions = vec![session(
            "sess",
            vec![agent_in(
                "sess",
                AgentType::Codex,
                "cod_0",
                None,
                AgentStatus::Idle,
            )],
        )];
        let snap = build_snapshot(&sessions, &client(&fx), fixed_now);
        let entry = &snap.agents[0];
        assert_eq!(entry.probe, Probe::Unknown);
        assert_eq!(entry.signal, Signal::ProbeFailed);
        assert_eq!(entry.screen_hash, None);
        assert_eq!(entry.zellij_pane_id, None);
        assert_eq!(entry.lifecycle, Lifecycle::Running);
        assert_eq!(
            entry.detail.as_deref(),
            Some("agent has no bound zellij pane")
        );
    }

    #[test]
    fn dump_failure_yields_probe_failed_with_detail() {
        let fx = fake_zellij("exit 7");
        let sessions = vec![session(
            "sess",
            vec![agent_in(
                "sess",
                AgentType::Gemini,
                "gmi_0",
                Some(4),
                AgentStatus::Waiting,
            )],
        )];
        let snap = build_snapshot(&sessions, &client(&fx), fixed_now);
        let entry = &snap.agents[0];
        assert_eq!(entry.probe, Probe::Unknown);
        assert_eq!(entry.signal, Signal::ProbeFailed);
        assert_eq!(entry.screen_hash, None);
        assert_eq!(entry.zellij_pane_id, Some(4));
        assert_eq!(entry.lifecycle, Lifecycle::Running);
        assert!(entry.detail.as_deref().unwrap().contains("pane 4"));
    }

    #[test]
    fn stopped_agent_yields_lifecycle_evidence_without_probe() {
        let fx = fake_zellij("exit 99"); // lifecycle override: never probed
        let sessions = vec![session(
            "sess",
            vec![agent_in(
                "sess",
                AgentType::ClaudeCode,
                "cc_0",
                Some(99),
                AgentStatus::Stopped,
            )],
        )];
        let snap = build_snapshot(&sessions, &client(&fx), fixed_now);
        let entry = &snap.agents[0];
        assert_eq!(entry.probe, Probe::Unknown);
        assert_eq!(entry.signal, Signal::Lifecycle);
        assert_eq!(entry.screen_hash, None);
        assert_eq!(entry.zellij_pane_id, Some(99));
        assert_eq!(entry.lifecycle, Lifecycle::Stopped);
        assert_eq!(entry.detail, None);
    }

    #[test]
    fn error_agent_yields_lifecycle_evidence_without_probe() {
        let fx = fake_zellij("exit 99"); // lifecycle override: never probed
        let sessions = vec![session(
            "sess",
            vec![agent_in(
                "sess",
                AgentType::Gemini,
                "gmi_1",
                Some(12),
                AgentStatus::Error,
            )],
        )];
        let snap = build_snapshot(&sessions, &client(&fx), fixed_now);
        let entry = &snap.agents[0];
        assert_eq!(entry.signal, Signal::Lifecycle);
        assert_eq!(entry.screen_hash, None);
        assert_eq!(entry.zellij_pane_id, Some(12));
        assert_eq!(entry.lifecycle, Lifecycle::Error);
        assert_eq!(entry.detail, None);
    }

    #[test]
    fn serialization_matches_canonical_fixture() {
        // Byte-identical to tests/fixtures/activity_snapshot_v1.json: this is
        // the cross-repo canonical fixture (notifier-ng copies it verbatim).
        let fx = fake_zellij("printf 'claude output\\n'");
        let sessions = vec![
            session(
                "proj",
                vec![
                    agent_in(
                        "proj",
                        AgentType::ClaudeCode,
                        "cc_1",
                        Some(7),
                        AgentStatus::Idle,
                    ),
                    agent_in("proj", AgentType::Codex, "cod_0", None, AgentStatus::Idle),
                    agent_in(
                        "proj",
                        AgentType::Gemini,
                        "gemini_0",
                        Some(12),
                        AgentStatus::Error,
                    ),
                ],
            ),
            session(
                "demo",
                vec![agent_in(
                    "demo",
                    AgentType::ClaudeCode,
                    "cc_0",
                    None,
                    AgentStatus::Stopped,
                )],
            ),
        ];
        let snap = build_snapshot(&sessions, &client(&fx), fixed_now);
        let json = serde_json::to_string(&snap).unwrap();
        let fixture = include_str!("../tests/fixtures/activity_snapshot_v1.json");
        assert_eq!(format!("{json}\n"), fixture);
    }
}
