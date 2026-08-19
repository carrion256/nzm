//! Real-binary subprocess and frozen-schema tests for `nzm activity snapshot`.
//!
//! Subprocess tests spawn the actual `nzm` binary with an isolated
//! HOME/XDG environment and a fake `zellij` on PATH, proving machine
//! commands keep stdout protocol-pure: exactly one JSON document (no log
//! prefix) on success, empty stdout on failure. The fixture test pins the
//! canonical V9 activity snapshot to the frozen schema.

use serde_json::Value;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const BIN: &str = env!("CARGO_BIN_EXE_nzm");

struct Env {
    _root: tempfile::TempDir,
    home: PathBuf,
    fake_bin_dir: PathBuf,
}

impl Env {
    /// Isolated XDG environment; `zellij_script` is the fake zellij body.
    /// The data dir is pre-created because `Registry::open` does not create
    /// parent directories (mirrors real usage where the dir already exists).
    fn new(zellij_script: &str) -> Self {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("home");
        fs::create_dir_all(home.join("config")).unwrap();
        fs::create_dir_all(home.join("data").join("nzm")).unwrap();
        let fake_bin_dir = root.path().join("fake-bin");
        fs::create_dir_all(&fake_bin_dir).unwrap();
        let zellij = fake_bin_dir.join("zellij");
        fs::write(&zellij, format!("#!/bin/sh\n{zellij_script}\n")).unwrap();
        let mut perms = fs::metadata(&zellij).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&zellij, perms).unwrap();
        Env {
            _root: root,
            home,
            fake_bin_dir,
        }
    }

    fn run(&self, args: &[&str], xdg_data_home: Option<&Path>) -> Output {
        let mut cmd = Command::new(BIN);
        cmd.args(args)
            .env("HOME", &self.home)
            .env("XDG_CONFIG_HOME", self.home.join("config"))
            .env(
                "XDG_DATA_HOME",
                xdg_data_home.unwrap_or(&self.home.join("data")),
            )
            .env(
                "PATH",
                format!(
                    "{}:{}",
                    self.fake_bin_dir.display(),
                    std::env::var("PATH").unwrap_or_default()
                ),
            )
            .env_remove("RUST_LOG")
            .env_remove("RUST_BACKTRACE");
        cmd.output().unwrap()
    }
}

/// Assert stdout is protocol-pure: exactly one JSON document, no log prefix.
fn one_json_doc(stdout: &[u8]) -> Value {
    let text = String::from_utf8(stdout.to_vec()).unwrap();
    assert!(
        !text.contains("INFO"),
        "log prefix leaked onto machine stdout: {text}"
    );
    assert_eq!(
        text.lines().count(),
        1,
        "expected exactly one output line: {text}"
    );
    serde_json::from_str(text.trim()).expect("stdout must be exactly one JSON document")
}

fn rfc3339_utc(s: &str) -> bool {
    matches!(
        chrono::DateTime::parse_from_rfc3339(s),
        Ok(dt) if dt.offset().local_minus_utc() == 0
    )
}

#[test]
fn robot_snapshot_success_stdout_is_one_json_document() {
    let env =
        Env::new("case \"$@\" in\n  *list-sessions*) ;;  # no live sessions\n  *) exit 9 ;;\nesac");
    let out = env.run(&["robot", "snapshot"], None);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let doc = one_json_doc(&out.stdout);
    let sessions = doc["snapshot"]["sessions"]
        .as_array()
        .expect("snapshot.sessions must be an array");
    assert!(sessions.is_empty(), "isolated registry starts empty");
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert!(
        stderr.contains("nzm 0.1.0"),
        "startup log must go to stderr: {stderr}"
    );
}

#[test]
fn activity_snapshot_success_stdout_is_one_json_document() {
    let env = Env::new("");
    let out = env.run(&["activity", "snapshot"], None);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let doc = one_json_doc(&out.stdout);
    assert_eq!(doc["version"].as_u64(), Some(1));
    assert!(doc["generated_at"].is_string());
    assert!(
        doc["agents"]
            .as_array()
            .expect("agents must be an array")
            .is_empty(),
        "isolated registry has no agents"
    );
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert!(
        stderr.contains("nzm 0.1.0"),
        "startup log must go to stderr: {stderr}"
    );
}

#[test]
fn robot_failure_stdout_is_empty() {
    let env = Env::new("case \"$@\" in\n  *list-sessions*) exit 3 ;;\nesac");
    let out = env.run(&["robot", "snapshot"], None);
    assert!(!out.status.success());
    assert!(
        out.stdout.is_empty(),
        "machine stdout must be empty on failure: {}",
        String::from_utf8_lossy(&out.stdout)
    );
    assert!(!out.stderr.is_empty(), "diagnostics must go to stderr");
}

#[test]
fn activity_failure_stdout_is_empty() {
    let env = Env::new("");
    // XDG_DATA_HOME points at a regular file: `nzm/nzm.db` cannot be created,
    // so registry open fails deterministically.
    let blocker = env.home.join("blocker");
    fs::write(&blocker, "not a directory").unwrap();
    let out = env.run(&["activity", "snapshot"], Some(&blocker));
    assert!(!out.status.success());
    assert!(
        out.stdout.is_empty(),
        "machine stdout must be empty on failure: {}",
        String::from_utf8_lossy(&out.stdout)
    );
    assert!(!out.stderr.is_empty(), "diagnostics must go to stderr");
}

#[test]
fn fixture_conforms_to_frozen_v9_schema() {
    let raw = include_str!("fixtures/activity_snapshot_v1.json");
    let doc: Value = serde_json::from_str(raw).expect("fixture must be valid JSON");

    // Envelope: version, generated_at, agents — and nothing else.
    let mut envelope_keys: Vec<&str> = doc
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    envelope_keys.sort_unstable();
    assert_eq!(envelope_keys, ["agents", "generated_at", "version"]);
    assert_eq!(doc["version"].as_u64(), Some(1));
    assert!(rfc3339_utc(doc["generated_at"].as_str().unwrap()));

    let agents = doc["agents"].as_array().expect("agents must be an array");
    assert!(
        !agents.is_empty(),
        "canonical fixture must exercise the schema"
    );

    for agent in agents {
        let obj = agent.as_object().expect("agent must be an object");
        let mut keys: Vec<&str> = obj.keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            [
                "agent_label",
                "agent_type",
                "detail",
                "lifecycle",
                "observed_at",
                "probe",
                "screen_hash",
                "session",
                "signal",
                "subject",
                "zellij_pane_id",
            ],
            "agent key set must be exactly the frozen V9 field list"
        );

        let session = obj["session"].as_str().unwrap();
        let label = obj["agent_label"].as_str().unwrap();
        assert!(!session.is_empty() && !label.is_empty());
        assert_eq!(
            obj["subject"].as_str().unwrap(),
            format!("{session}:{label}").as_str()
        );
        assert!(!obj["agent_type"].as_str().unwrap().is_empty());

        assert!(matches!(
            obj["probe"].as_str(),
            Some("observed") | Some("unknown")
        ));
        assert!(matches!(
            obj["signal"].as_str(),
            Some("screen_observed") | Some("lifecycle") | Some("probe_failed")
        ));
        assert!(matches!(
            obj["lifecycle"].as_str(),
            Some("running") | Some("stopped") | Some("error")
        ));
        assert!(rfc3339_utc(obj["observed_at"].as_str().unwrap()));

        match obj["screen_hash"].as_str() {
            Some(hash) => {
                assert_eq!(hash.len(), 16, "screen_hash must be 16 hex digits");
                assert!(
                    hash.chars().all(|c| matches!(c, '0'..='9' | 'a'..='f')),
                    "screen_hash must be lowercase hex: {hash}"
                );
            }
            None => assert!(obj["screen_hash"].is_null()),
        }

        assert!(
            obj["zellij_pane_id"].is_null() || obj["zellij_pane_id"].as_u64().is_some(),
            "zellij_pane_id must be null or a non-negative integer"
        );
        assert!(obj["detail"].is_null() || obj["detail"].is_string());

        // Semantic invariants of the evidence model.
        if obj["signal"].as_str() == Some("screen_observed") {
            assert_eq!(obj["probe"].as_str(), Some("observed"));
            assert!(obj["screen_hash"].is_string(), "observed requires a hash");
            assert_eq!(obj["lifecycle"].as_str(), Some("running"));
        }
        if matches!(obj["lifecycle"].as_str(), Some("stopped") | Some("error")) {
            assert_eq!(obj["signal"].as_str(), Some("lifecycle"));
            assert_eq!(obj["probe"].as_str(), Some("unknown"));
            assert!(obj["screen_hash"].is_null());
        }
        if obj["signal"].as_str() == Some("probe_failed") {
            assert_eq!(obj["probe"].as_str(), Some("unknown"));
            assert!(obj["screen_hash"].is_null());
            assert!(obj["detail"].is_string(), "probe failure requires a detail");
        }
    }
}
