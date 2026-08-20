//! Zellij CLI transport.
//!
//! Drives the local `zellij` binary: session creation, listing, killing,
//! attaching, and the `action` IPC for delivering keys to a session's panes.

use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus};

#[derive(Debug, thiserror::Error)]
pub enum ZellijError {
    /// A zellij CLI invocation returned a non-zero exit code.
    #[error("zellij {0} exited with {1}")]
    CommandFailed(String, String),

    /// An I/O error communicating with the zellij binary.
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
}

/// Convenience alias for transport results.
pub type Result<T, E = ZellijError> = std::result::Result<T, E>;

/// Thin wrapper around the local `zellij` CLI.
pub struct ZellijClient {
    bin: PathBuf,
}

impl ZellijClient {
    pub fn new() -> Self {
        Self::for_bin(PathBuf::from("zellij"))
    }

    /// Client for an explicit binary path (tests use a fake).
    pub fn for_bin(bin: PathBuf) -> Self {
        Self { bin }
    }

    fn command(&self) -> Command {
        let mut cmd = Command::new(&self.bin);
        // NZM is normally invoked from inside another Zellij session; without
        // clearing these, `attach -b -c` would target the host session
        // instead of creating a new one.
        cmd.env_remove("ZELLIJ_SESSION_NAME");
        cmd.env_remove("ZELLIJ_PANE_ID");
        cmd
    }

    fn check(desc: &str, status: ExitStatus) -> Result<()> {
        if status.success() {
            Ok(())
        } else {
            Err(ZellijError::CommandFailed(
                desc.to_string(),
                status.to_string(),
            ))
        }
    }

    /// Run to completion, retrying the transient `ETXTBSY` exec failure.
    ///
    /// observed on NixOS when exec'ing a script that was just written; the
    /// kernel can still hold the inode open-for-write. Bounded to two
    /// retries; never masks a real failure.
    fn run(&self, cmd: &mut Command) -> Result<ExitStatus> {
        for _ in 0..3 {
            match cmd.status() {
                Err(e) if e.kind() == std::io::ErrorKind::ExecutableFileBusy => {
                    std::thread::sleep(std::time::Duration::from_millis(100));
                }
                r => return r.map_err(ZellijError::Io),
            }
        }
        Err(ZellijError::Io(std::io::Error::other("exec failed 3x")))
    }

    /// Capture output, with the same `ETXTBSY` tolerance as [`Self::run`].
    fn run_output(&self, cmd: &mut Command) -> Result<std::process::Output> {
        for _ in 0..3 {
            match cmd.output() {
                Err(e) if e.kind() == std::io::ErrorKind::ExecutableFileBusy => {
                    std::thread::sleep(std::time::Duration::from_millis(100));
                }
                r => return r.map_err(ZellijError::Io),
            }
        }
        Err(ZellijError::Io(std::io::Error::other("exec failed 3x")))
    }
    /// Start a detached background session running the given KDL layout.
    ///
    /// Uses `zellij --layout <file> attach -b -c <name>`: the `-b` flag
    /// spawns the session server in the background and exits without
    /// attaching a client.
    pub fn create_session(&self, name: &str, layout: &Path) -> Result<()> {
        let layout = layout.to_string_lossy().into_owned();
        let desc = format!("--layout {layout} attach -b -c {name}");
        let mut cmd = self.command();
        cmd.arg("--layout")
            .arg(&layout)
            .args(["attach", "-b", "-c", name]);
        let status = self.run(&mut cmd)?;
        Self::check(&desc, status)
    }

    /// Kill a session and delete its resurrection metadata.
    ///
    /// `delete-session --force` kills a live server if present, then removes
    /// the session-info folder. `kill-session` alone leaves EXITED leftovers
    /// that still appear in `list-sessions`.
    pub fn kill_session(&self, name: &str) -> Result<()> {
        let mut cmd = self.command();
        cmd.args(["delete-session", "--force", name]);
        let status = self.run(&mut cmd)?;
        // Zellij exits 2 when the session-info folder is already gone
        // (including the race where --force's kill removes it first).
        if status.success() || status.code() == Some(2) {
            return Ok(());
        }
        Self::check(&format!("delete-session --force {name}"), status)
    }

    /// Attach the current terminal to a session (blocks until detach).
    pub fn attach(&self, name: &str) -> Result<()> {
        let mut cmd = self.command();
        cmd.arg("attach").arg(name);
        let status = self.run(&mut cmd)?;
        Self::check(&format!("attach {name}"), status)
    }

    /// Return the names of all active zellij sessions.
    ///
    /// Uses `list-sessions --no-formatting --short`, which prints one bare
    /// session name per line.
    pub fn list_sessions(&self) -> Result<Vec<String>> {
        let mut cmd = self.command();
        cmd.args(["list-sessions", "--no-formatting", "--short"]);
        let out = self.run_output(&mut cmd)?;
        if !out.status.success() {
            return Err(ZellijError::CommandFailed(
                "list-sessions --no-formatting --short".to_string(),
                String::from_utf8_lossy(&out.stderr).into_owned(),
            ));
        }
        Ok(String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(str::to_owned)
            .collect())
    }

    /// Map a session's terminal pane titles to their numeric pane ids.
    ///
    /// Parses `action list-panes`, skipping the header and plugin panes.
    pub fn pane_ids(&self, session: &str) -> Result<Vec<(String, u64)>> {
        let mut cmd = self.command();
        cmd.args(["--session", session, "action", "list-panes"]);
        let out = self.run_output(&mut cmd)?;
        if !out.status.success() {
            return Err(ZellijError::CommandFailed(
                format!("--session {session} action list-panes"),
                String::from_utf8_lossy(&out.stderr).into_owned(),
            ));
        }
        let mut panes = Vec::new();
        for line in String::from_utf8_lossy(&out.stdout).lines().skip(1) {
            let mut parts = line.split_whitespace();
            let id: Option<u64> = parts
                .next()
                .and_then(|raw| raw.strip_prefix("terminal_").or(Some(raw)))
                .and_then(|n| n.parse().ok());
            let kind = parts.next();
            let title: String = parts.collect::<Vec<_>>().join(" ");
            if let (Some(id), Some("terminal"), true) = (id, kind, !title.is_empty()) {
                panes.push((title, id));
            }
        }
        Ok(panes)
    }

    fn action(&self, session: &str, pane: Option<u64>, sub: &str) -> Command {
        let mut cmd = self.command();
        cmd.args(["--session", session, "action", sub]);
        if let Some(pane) = pane {
            cmd.arg("-p").arg(pane.to_string());
        }
        cmd
    }

    /// Type `text` into a pane, then press Enter.
    ///
    /// Pane-targeted `-p <id>` is required: in a detached session there is no
    /// focused client pane, and session-scoped writes are dropped.
    pub fn send_text(&self, session: &str, text: &str, pane: Option<u64>) -> Result<()> {
        let desc = format!(
            "--session {session} action write-chars{} -- {text:?}",
            pane.map(|p| format!(" -p {p}")).unwrap_or_default()
        );
        let mut cmd = self.action(session, pane, "write-chars");
        cmd.arg("--").arg(text);
        let status = self.run(&mut cmd)?;
        Self::check(&desc, status)?;

        let desc = format!(
            "--session {session} action send-keys{} Enter",
            pane.map(|p| format!(" -p {p}")).unwrap_or_default()
        );
        let mut cmd = self.action(session, pane, "send-keys");
        cmd.arg("Enter");
        let status = self.run(&mut cmd)?;
        Self::check(&desc, status)
    }

    /// Send Ctrl-C to a pane.
    pub fn send_interrupt(&self, session: &str, pane: Option<u64>) -> Result<()> {
        let desc = format!(
            "--session {session} action send-keys{} \"Ctrl c\"",
            pane.map(|p| format!(" -p {p}")).unwrap_or_default()
        );
        let mut cmd = self.action(session, pane, "send-keys");
        cmd.arg("Ctrl c");
        let status = self.run(&mut cmd)?;
        Self::check(&desc, status)
    }

    /// Dump a pane's viewport and scrollback as plain text.
    ///
    /// Uses `action dump-screen --full -p <id>` without `--path`, which
    /// routes the dump back over the CLI connection to stdout. This is the
    /// read half of the transport: everything NZM can see of an agent pane.
    pub fn dump_screen(&self, session: &str, pane: u64) -> Result<String> {
        // Lossy conversion is fine for human-facing text; hashing uses the
        // raw bytes via [`Self::dump_screen_bytes`].
        Ok(String::from_utf8_lossy(&self.dump_screen_output(session, pane)?.stdout).into_owned())
    }

    /// Dump a pane's viewport and scrollback as raw bytes.
    ///
    /// Byte-for-byte view used by activity hashing: the frozen FNV-1a hash
    /// is defined over the exact bytes zellij emitted, before any lossy
    /// UTF-8 conversion.
    pub fn dump_screen_bytes(&self, session: &str, pane: u64) -> Result<Vec<u8>> {
        Ok(self.dump_screen_output(session, pane)?.stdout)
    }

    /// Shared `dump-screen` transport: nonzero exit surfaces as an error.
    fn dump_screen_output(&self, session: &str, pane: u64) -> Result<std::process::Output> {
        let desc = format!("--session {session} action dump-screen --full -p {pane}");
        let mut cmd = self.command();
        cmd.args([
            "--session",
            session,
            "action",
            "dump-screen",
            "--full",
            "-p",
        ])
        .arg(pane.to_string());
        let out = self.run_output(&mut cmd)?;
        if !out.status.success() {
            return Err(ZellijError::CommandFailed(
                desc,
                String::from_utf8_lossy(&out.stderr).into_owned(),
            ));
        }
        Ok(out)
    }
}

impl Default for ZellijClient {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    struct Fixture {
        _dir: tempfile::TempDir,
        log: PathBuf,
    }

    fn fake_bin(extra: &str) -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("args.log");
        let script = format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" >> '{}'\n{extra}\nexit 0\n",
            log.display()
        );
        let bin = dir.path().join("zellij");
        std::fs::write(&bin, script).unwrap();
        let mut perms = std::fs::metadata(&bin).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&bin, perms).unwrap();
        Fixture { _dir: dir, log }
    }

    fn read_log(fx: &Fixture) -> Vec<String> {
        std::fs::read_to_string(&fx.log)
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    fn client(fx: &Fixture) -> ZellijClient {
        ZellijClient::for_bin(fx._dir.path().join("zellij"))
    }

    #[test]
    fn create_session_uses_detached_create_with_layout() {
        let fx = fake_bin("");
        client(&fx)
            .create_session("sess", Path::new("/tmp/layout.kdl"))
            .unwrap();
        assert_eq!(
            read_log(&fx),
            ["--layout", "/tmp/layout.kdl", "attach", "-b", "-c", "sess"]
        );
    }

    #[test]
    fn create_session_surfaces_failure() {
        let fx = fake_bin("case \"$1\" in --layout) exit 1 ;; esac");
        assert!(
            client(&fx)
                .create_session("sess", Path::new("/l.kdl"))
                .is_err()
        );
    }

    #[test]
    fn kill_session_force_deletes_resurrection_metadata() {
        let fx = fake_bin("");
        client(&fx).kill_session("sess").unwrap();
        assert_eq!(read_log(&fx), ["delete-session", "--force", "sess"]);
    }

    #[test]
    fn kill_session_surfaces_nonzero_exit() {
        let fx = fake_bin("case \"$1\" in delete-session) exit 1 ;; esac");
        assert!(client(&fx).kill_session("sess").is_err());
    }
    #[test]
    fn kill_session_treats_already_gone_as_success() {
        let fx = fake_bin("case \"$1\" in delete-session) exit 2 ;; esac");
        client(&fx).kill_session("sess").unwrap();
    }

    #[test]
    fn attach_passes_name() {
        let fx = fake_bin("");
        client(&fx).attach("sess").unwrap();
        assert_eq!(read_log(&fx), ["attach", "sess"]);
    }

    #[test]
    fn list_sessions_parses_bare_names() {
        let fx =
            fake_bin("case \"$@\" in\n  *list-sessions*) printf '%b' 'alpha\\nbeta\\n' ;;\nesac");
        assert_eq!(client(&fx).list_sessions().unwrap(), ["alpha", "beta"]);
        assert_eq!(
            read_log(&fx),
            ["list-sessions", "--no-formatting", "--short"]
        );
    }

    #[test]
    fn list_sessions_surfaces_failure() {
        let fx = fake_bin("case \"$1\" in list-sessions) exit 3 ;; esac");
        assert!(client(&fx).list_sessions().is_err());
    }

    #[test]
    fn pane_ids_parses_terminal_panes_only() {
        let out = "PANE_ID  TYPE  TITLE\nplugin_0  plugin  (.) - zellij:link\nterminal_0  terminal  Pane #1\nterminal_3  terminal  cc_1\n";
        let fx = fake_bin(&format!(
            "case \"$@\" in *list-panes*) printf '%s' '{out}' ;; esac"
        ));
        assert_eq!(
            client(&fx).pane_ids("sess").unwrap(),
            [("Pane #1".to_string(), 0), ("cc_1".to_string(), 3)]
        );
    }

    #[test]
    fn send_text_writes_chars_then_enter() {
        let fx = fake_bin("");
        client(&fx)
            .send_text("sess", "hello world", Some(3))
            .unwrap();
        assert_eq!(
            read_log(&fx),
            [
                "--session",
                "sess",
                "action",
                "write-chars",
                "-p",
                "3",
                "--",
                "hello world",
                "--session",
                "sess",
                "action",
                "send-keys",
                "-p",
                "3",
                "Enter",
            ]
        );
    }

    #[test]
    fn send_interrupt_uses_single_key_token() {
        let fx = fake_bin("");
        client(&fx).send_interrupt("sess", None).unwrap();
        assert_eq!(
            read_log(&fx),
            ["--session", "sess", "action", "send-keys", "Ctrl c"]
        );
    }

    #[test]
    fn dump_screen_targets_pane_with_full_flag() {
        let fx = fake_bin("printf '%b' 'claude talking\\nmore output\\n'");
        let out = client(&fx).dump_screen("sess", 2).unwrap();
        assert_eq!(out, "claude talking\nmore output\n");
        assert_eq!(
            read_log(&fx),
            [
                "--session",
                "sess",
                "action",
                "dump-screen",
                "--full",
                "-p",
                "2",
            ]
        );
    }

    #[test]
    fn dump_screen_surfaces_failure() {
        let fx = fake_bin("case \"$@\" in *dump-screen*) exit 7 ;; esac");
        assert!(client(&fx).dump_screen("sess", 4).is_err());
    }

    #[test]
    fn dump_screen_bytes_preserve_invalid_utf8() {
        // 0xff is not valid UTF-8: the byte-faithful probe must not run the
        // dump through a lossy conversion before hashing (frozen contract).
        let fx = fake_bin("printf 'caf\\377\\n'");
        assert_eq!(
            client(&fx).dump_screen_bytes("sess", 2).unwrap(),
            b"caf\xff\n".to_vec()
        );
        assert_eq!(client(&fx).dump_screen("sess", 2).unwrap(), "caf\u{fffd}\n");
    }
}
