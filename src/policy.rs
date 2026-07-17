//! Safety policy engine for NZM.
//!
//! Provides guard rails for destructive operations. Destructive actions
//! (kill, delete, interrupt-all) require explicit confirmation unless
//! running in robot mode with `--yes` or when a `--force` flag is set.
//!
//! The policy is loaded from `~/.config/nzm/policy.yaml` if present,
//! otherwise sensible defaults apply.

use serde::{Deserialize, Serialize};
use std::io::{self, BufRead, Write};
use thiserror::Error;

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

/// Errors from the policy engine.
#[derive(Debug, Error)]
pub enum PolicyError {
    /// The user declined the operation.
    #[error("operation cancelled by user")]
    Cancelled,

    /// An I/O error reading confirmation.
    #[error("io error: {0}")]
    Io(#[from] io::Error),

    /// Policy file could not be parsed.
    #[error("invalid policy file: {0}")]
    InvalidPolicy(String),
}

pub type Result<T> = std::result::Result<T, PolicyError>;

// ---------------------------------------------------------------------------
// Policy
// ---------------------------------------------------------------------------

/// Loaded safety policy configuration.
///
/// Controls which operations require confirmation, what patterns are
/// protected, and whether robot mode bypasses prompts.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SafetyPolicy {
    /// Whether `kill` requires confirmation (default: true).
    #[serde(default = "default_true")]
    pub require_kill_confirmation: bool,

    /// Whether `delete` (registry wipe) requires confirmation (default: true).
    #[serde(default = "default_true")]
    pub require_delete_confirmation: bool,

    /// Session name patterns that are protected from killing.
    /// Globs like `prod-*` or `main` prevent accidental destruction.
    #[serde(default)]
    pub protected_patterns: Vec<String>,

    /// Whether robot mode (--robot-*) bypasses all confirmations.
    #[serde(default)]
    pub robot_bypasses_confirmations: bool,

    /// Maximum number of sessions that can be killed in one command.
    /// Prevents `nzm kill --all` from wiping everything by accident.
    #[serde(default = "default_max_kill_count")]
    pub max_kill_count: usize,
}

impl Default for SafetyPolicy {
    fn default() -> Self {
        Self {
            require_kill_confirmation: true,
            require_delete_confirmation: true,
            protected_patterns: Vec::new(),
            robot_bypasses_confirmations: false,
            max_kill_count: default_max_kill_count(),
        }
    }
}

fn default_true() -> bool {
    true
}

fn default_max_kill_count() -> usize {
    10
}

// ---------------------------------------------------------------------------
// Checks
// ---------------------------------------------------------------------------

/// Describes a destructive operation about to be performed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DestructiveAction {
    /// Killing a zellij session.
    KillSession,
    /// Deleting a session from the registry.
    DeleteSession,
    /// Killing all sessions.
    KillAll,
}

impl SafetyPolicy {
    /// Load policy from a YAML file. Returns default if file doesn't exist.
    pub fn load_or_default(_path: &std::path::Path) -> Self {
        // TODO: parse YAML once we add a yaml crate. For now, defaults.
        Self::default()
    }

    /// Check whether a session name is protected by policy patterns.
    pub fn is_protected(&self, session_name: &str) -> bool {
        self.protected_patterns
            .iter()
            .any(|pattern| glob_match(pattern, session_name))
    }

    /// Confirm a destructive action with the user interactively.
    ///
    /// Returns `Ok(())` if the action is allowed, `Err(PolicyError::Cancelled)`
    /// if the user declines.
    pub fn confirm(
        &self,
        action: DestructiveAction,
        target: &str,
        force: bool,
        robot: bool,
    ) -> Result<()> {
        // Force flag always bypasses.
        if force {
            return Ok(());
        }

        // Robot mode may bypass.
        if robot && self.robot_bypasses_confirmations {
            return Ok(());
        }

        // Check if this action type even requires confirmation.
        let requires_confirm = match action {
            DestructiveAction::KillSession => self.require_kill_confirmation,
            DestructiveAction::KillAll => true,
            DestructiveAction::DeleteSession => self.require_delete_confirmation,
        };

        if !requires_confirm {
            return Ok(());
        }

        // Check protected patterns.
        if self.is_protected(target) {
            eprintln!("⚠️  Session '{target}' is protected by policy. Use --force to override.");
            return Err(PolicyError::Cancelled);
        }

        // Interactive prompt.
        let prompt = match action {
            DestructiveAction::KillSession => format!("Kill session '{target}'? [y/N] "),
            DestructiveAction::KillAll => "Kill ALL sessions? [y/N] ".to_string(),
            DestructiveAction::DeleteSession => {
                format!("Delete session '{target}' from registry? [y/N] ")
            }
        };

        eprint!("{prompt}");
        io::stderr().flush()?;

        let mut input = String::new();
        io::stdin().lock().read_line(&mut input)?;
        let answer = input.trim().to_lowercase();

        if answer == "y" || answer == "yes" {
            Ok(())
        } else {
            Err(PolicyError::Cancelled)
        }
    }

    /// Validate that a batch kill count doesn't exceed policy limits.
    pub fn validate_kill_count(&self, count: usize) -> Result<()> {
        if count > self.max_kill_count {
            eprintln!(
                "⚠️  Refusing to kill {count} sessions (max={}). Use --force to override.",
                self.max_kill_count
            );
            Err(PolicyError::Cancelled)
        } else {
            Ok(())
        }
    }
}

// ---------------------------------------------------------------------------
// Glob matching (minimal, no external dep)
// ---------------------------------------------------------------------------

/// Simple glob matching supporting `*` (any chars) and `?` (single char).
fn glob_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    glob_match_inner(&p, &t)
}

fn glob_match_inner(pattern: &[char], text: &[char]) -> bool {
    match (pattern.split_first(), text.split_first()) {
        (None, None) => true,
        (Some(('*', rest)), _) => {
            // Try matching 0 or more chars.
            glob_match_inner(rest, text)
                || (!text.is_empty() && glob_match_inner(pattern, &text[1..]))
        }
        (Some(('?', rest)), Some((_, trest))) => glob_match_inner(rest, trest),
        (Some((p, rest)), Some((t, trest))) if p == t => glob_match_inner(rest, trest),
        _ => false,
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_policy_requires_confirmation() {
        let p = SafetyPolicy::default();
        assert!(p.require_kill_confirmation);
        assert!(p.require_delete_confirmation);
        assert!(!p.robot_bypasses_confirmations);
        assert_eq!(p.max_kill_count, 10);
    }

    #[test]
    fn force_bypasses_confirmation() {
        let p = SafetyPolicy::default();
        assert!(
            p.confirm(DestructiveAction::KillSession, "test", true, false)
                .is_ok()
        );
    }

    #[test]
    fn robot_mode_respects_policy() {
        let p = SafetyPolicy::default();
        // Default policy: robot does NOT bypass.
        assert!(matches!(
            p.confirm(DestructiveAction::KillSession, "test", false, true),
            // Would prompt in real use — but this tests the logic branch.
            // Since stdin isn't a tty in tests, this will error on io or cancel.
            Err(PolicyError::Io(_)) | Err(PolicyError::Cancelled)
        ));
    }

    #[test]
    fn robot_bypass_when_configured() {
        let mut p = SafetyPolicy::default();
        p.robot_bypasses_confirmations = true;
        assert!(
            p.confirm(DestructiveAction::KillSession, "test", false, true)
                .is_ok()
        );
    }

    #[test]
    fn protected_pattern_blocks_kill() {
        let mut p = SafetyPolicy::default();
        p.protected_patterns.push("prod-*".to_string());
        assert!(matches!(
            p.confirm(DestructiveAction::KillSession, "prod-api", false, false),
            Err(PolicyError::Cancelled)
        ));
        // Force overrides.
        assert!(
            p.confirm(DestructiveAction::KillSession, "prod-api", true, false)
                .is_ok()
        );
    }

    #[test]
    fn validate_kill_count_within_limit() {
        let p = SafetyPolicy::default();
        assert!(p.validate_kill_count(5).is_ok());
        assert!(p.validate_kill_count(10).is_ok());
        assert!(matches!(
            p.validate_kill_count(11),
            Err(PolicyError::Cancelled)
        ));
    }

    #[test]
    fn glob_matching() {
        assert!(glob_match("prod-*", "prod-api"));
        assert!(glob_match("prod-*", "prod-"));
        assert!(!glob_match("prod-*", "staging-api"));
        assert!(glob_match("main", "main"));
        assert!(!glob_match("main", "main-copy"));
        assert!(glob_match("test-?", "test-1"));
        assert!(!glob_match("test-?", "test-12"));
        assert!(glob_match("*", "anything"));
    }

    #[test]
    fn no_confirm_when_disabled() {
        let mut p = SafetyPolicy::default();
        p.require_kill_confirmation = false;
        // Should succeed without stdin since confirmation is disabled.
        assert!(
            p.confirm(DestructiveAction::KillSession, "test", false, false)
                .is_ok()
        );
    }
}
