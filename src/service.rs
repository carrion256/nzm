//! Managed systemd user service lifecycle for `nzm serve`.
//!
//! `nzm service install` generates `~/.config/systemd/user/nzm.service` from
//! the resolved paths of the current `nzm` executable and the `zellij`
//! binary, pins the server to loopback, and enables the unit with user
//! systemd. `uninstall` removes only the unit file; the registry database,
//! layouts, and zellij sessions are never touched. `status`/`logs` delegate
//! to `systemctl --user` / `journalctl --user` and preserve their exit code.
//!
//! Everything that touches a subprocess goes through the [`CommandRunner`]
//! seam so tests can script exact command argv and outcomes without systemd.

use std::io::Write as _;
use std::path::{Path, PathBuf};

use color_eyre::eyre::{self, Context as _, bail};

/// Name of the managed user unit. Everything in this module targets exactly
/// this unit and nothing else.
pub const UNIT_NAME: &str = "nzm.service";

/// Human-readable unit description.
pub const UNIT_DESCRIPTION: &str = "NZM REST API and SSE server (loopback)";

/// Printed when linger is off or cannot be queried. Operators must opt in;
/// NZM never runs `loginctl disable-linger`.
pub const LINGER_OFF_HINT: &str = "User linger is off: nzm.service stops when this login ends. To keep it after logout: loginctl enable-linger";

/// Host the installed unit pins. Loopback-only on purpose: the CLI default
/// stays `0.0.0.0` for compatibility, but an always-on user service must not
/// expose the API to the network.
pub const SERVE_HOST: &str = "127.0.0.1";

/// Port the installed unit pins.
pub const SERVE_PORT: &str = "7337";

// ---------------------------------------------------------------------------
// Command runner seam
// ---------------------------------------------------------------------------

/// Outcome of running one program.
#[derive(Debug, Clone)]
pub struct RunOutcome {
    pub exit_code: i32,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

impl RunOutcome {
    pub fn success(&self) -> bool {
        self.exit_code == 0
    }
}

/// Executes programs for the service lifecycle. The real [`SystemRunner`]
/// spawns subprocesses; tests substitute a scripted fake to assert exact
/// command argv and outcomes without systemd or journald present.
pub trait CommandRunner: Send + Sync {
    /// Run `program args...` to completion and return its output.
    fn run(&self, program: &Path, args: &[&str]) -> std::io::Result<RunOutcome>;
}

/// Real subprocess runner with captured output.
#[derive(Debug, Default)]
pub struct SystemRunner;

impl CommandRunner for SystemRunner {
    fn run(&self, program: &Path, args: &[&str]) -> std::io::Result<RunOutcome> {
        let output = std::process::Command::new(program).args(args).output()?;
        Ok(RunOutcome {
            exit_code: output.status.code().unwrap_or(1),
            stdout: output.stdout,
            stderr: output.stderr,
        })
    }
}

// ---------------------------------------------------------------------------
// Paths and unit content
// ---------------------------------------------------------------------------

/// Every path the generated unit needs, resolved once up front so install
/// fails before writing anything when the environment cannot support it.
#[derive(Debug, Clone)]
pub struct ServicePaths {
    /// Absolute path of the current `nzm` executable (its directory feeds the
    /// unit PATH so a `serve` restart always finds the same binary).
    pub exe: PathBuf,
    /// Absolute path of the `zellij` binary resolved at install time.
    pub zellij: PathBuf,
    /// User unit directory that will receive `{UNIT_NAME}`.
    pub unit_dir: PathBuf,
    /// Standard system directories appended to the unit PATH.
    pub standard_path_dirs: Vec<PathBuf>,
}

impl ServicePaths {
    /// Resolve all paths from the live environment.
    ///
    /// Erroring before any file is written is deliberate: a unit whose
    /// `ExecStart` or PATH cannot be satisfied at runtime is worse than no
    /// unit at all.
    pub fn from_env() -> eyre::Result<Self> {
        let exe = std::env::current_exe()
            .wrap_err("could not resolve the current `nzm` executable path for the service unit")?;
        let zellij = find_on_path("zellij").ok_or_else(|| {
            eyre::eyre!("could not find the `zellij` executable on PATH; install zellij or add its directory to PATH, then retry `nzm service install`")
        })?;
        Ok(Self {
            exe,
            zellij,
            unit_dir: unit_dir_from_env(),
            standard_path_dirs: standard_path_dirs(),
        })
    }

    /// Absolute path of the managed unit file.
    pub fn unit_path(&self) -> PathBuf {
        self.unit_dir.join(UNIT_NAME)
    }

    /// The explicit PATH written into the unit: the directory of the current
    /// executable, the directory of the resolved `zellij` binary, and the
    /// standard system directories, de-duplicated in that order.
    pub fn path_value(&self) -> eyre::Result<String> {
        let mut parts: Vec<PathBuf> = Vec::new();
        for dir in [self.exe.parent(), self.zellij.parent()]
            .into_iter()
            .flatten()
        {
            if !dir.as_os_str().is_empty() {
                push_unique(&mut parts, dir.to_path_buf());
            }
        }
        for dir in &self.standard_path_dirs {
            push_unique(&mut parts, dir.clone());
        }
        if parts.is_empty() {
            bail!("no PATH directories could be resolved for the service unit");
        }
        let joined = std::env::join_paths(&parts).wrap_err(
            "a resolved directory contains non-UTF-8 bytes that cannot be written to the unit PATH",
        )?;
        Ok(joined.to_string_lossy().into_owned())
    }
}

/// The unit file content, as a frozen template. Install refuses any existing
/// file that differs from this byte-for-byte, so compatibility with a running
/// service depends on this staying deterministic.
pub fn unit_content(paths: &ServicePaths) -> eyre::Result<String> {
    let exe_arg = exec_start_escape(&paths.exe.to_string_lossy());
    let path_value = paths.path_value()?;
    // `Environment=` is not specifier-expanded (unlike `ExecStart=`), so `%`
    // needs no escaping; the parser does split on whitespace, hence quoting
    // only when the assembled PATH contains any.
    let path_line = format!("Environment=PATH={}", quote_if_needed(&path_value));
    Ok(format!(
        "# Generated by `nzm service install`; do not edit by hand.\n\
         [Unit]\n\
         Description={UNIT_DESCRIPTION}\n\
         \n\
         [Service]\n\
         Type=simple\n\
         Restart=on-failure\n\
         RestartSec=5\n\
         ExecStart={exe_arg} serve --host {SERVE_HOST} --port {SERVE_PORT}\n\
         {path_line}\n\
         \n\
         [Install]\n\
         WantedBy=default.target\n"
    ))
}

// ---------------------------------------------------------------------------
// Install / uninstall / status / logs
// ---------------------------------------------------------------------------
/// Install and enable the loopback-only user unit.
///
/// Returns without rewriting when an identical unit is already installed
/// (repeated install is a no-op for the file) and refuses to overwrite a
/// divergent existing unit. Before writing, the current executable is probed
/// with `serve --help` and must advertise `--host`; a binary that cannot bind
/// loopback never installs a unit that demands it.
///
/// After the unit is in place (including the identical-file path), linger is
/// queried. `enable_linger` runs `loginctl enable-linger` (current user) and
/// treats polkit/loginctl failure as a warning, not an install failure.
pub fn install(
    runner: &dyn CommandRunner,
    paths: &ServicePaths,
    enable_linger: bool,
) -> eyre::Result<()> {
    let unit_path = paths.unit_path();
    let content = unit_content(paths)?;

    match std::fs::read_to_string(&unit_path) {
        Ok(existing) if existing == content => {
            println!("{UNIT_NAME} already installed and identical; nothing to do");
            linger_followup(runner, enable_linger);
            return Ok(());
        }
        Ok(_) => {
            bail!(
                "refusing to overwrite divergent unit at {}\n\
                 The existing file differs from the unit `nzm service install` would generate. \
                 Inspect it with `systemctl --user cat nzm.service`, fix or remove it, or run \
                 `nzm service uninstall` and then `nzm service install` to replace it.",
                unit_path.display()
            );
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            return Err(e).wrap_err_with(|| {
                format!("could not read existing unit file {}", unit_path.display())
            });
        }
    }

    validate_serve_host(runner, &paths.exe)?;

    write_atomic(&unit_path, &content)?;
    println!("wrote {}", unit_path.display());

    run_checked(
        runner,
        Path::new("systemctl"),
        "systemctl --user daemon-reload",
        &["--user", "daemon-reload"],
    )?;
    run_checked(
        runner,
        Path::new("systemctl"),
        "systemctl --user enable --now nzm.service",
        &["--user", "enable", "--now", UNIT_NAME],
    )?;

    println!("installed and enabled {UNIT_NAME} (loopback-only: {SERVE_HOST}:{SERVE_PORT})");
    linger_followup(runner, enable_linger);
    Ok(())
}

/// Opt-in linger enable (never disable) plus a probe that warns when linger
/// is off. Failures here never fail install.
fn linger_followup(runner: &dyn CommandRunner, enable_linger: bool) {
    if enable_linger {
        match runner.run(Path::new("loginctl"), &["enable-linger"]) {
            Ok(out) if out.success() => {
                println!("linger enabled for this user");
            }
            Ok(out) => {
                forward(&out);
                eprintln!(
                    "could not enable linger (`loginctl enable-linger` exited {}); {LINGER_OFF_HINT}",
                    out.exit_code
                );
            }
            Err(e) => {
                eprintln!("could not run `loginctl enable-linger`: {e}; {LINGER_OFF_HINT}");
            }
        }
    }

    let Some(user) = current_username(runner) else {
        println!("{LINGER_OFF_HINT}");
        return;
    };
    match runner.run(
        Path::new("loginctl"),
        &["show-user", &user, "-p", "Linger", "--value"],
    ) {
        Ok(out) if out.success() => {
            if String::from_utf8_lossy(&out.stdout).trim() == "yes" {
                return;
            }
            println!("{LINGER_OFF_HINT}");
        }
        Ok(_) | Err(_) => println!("{LINGER_OFF_HINT}"),
    }
}

fn current_username(runner: &dyn CommandRunner) -> Option<String> {
    if let Ok(user) = std::env::var("USER") {
        let user = user.trim();
        if !user.is_empty() {
            return Some(user.to_string());
        }
    }
    let out = runner.run(Path::new("id"), &["-un"]).ok()?;
    if !out.success() {
        return None;
    }
    let name = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if name.is_empty() { None } else { Some(name) }
}

/// Stop, disable, and remove the unit file, then reload user systemd.
///
/// Only the unit file is removed: the registry database, layouts, and zellij
/// sessions are never touched. A missing unit file is tolerated. Errors from
/// any step are collected; the unit file removal and daemon-reload still run
/// so the manager is never left pointing at a half-removed unit.
pub fn uninstall(runner: &dyn CommandRunner, unit_dir: &Path) -> eyre::Result<()> {
    let unit_path = unit_dir.join(UNIT_NAME);
    let mut failures: Vec<String> = Vec::new();

    match runner.run(
        Path::new("systemctl"),
        &["--user", "disable", "--now", UNIT_NAME],
    ) {
        Ok(out) => {
            forward(&out);
            if !out.success() {
                failures.push(format!(
                    "`systemctl --user disable --now {UNIT_NAME}` exited with {}",
                    out.exit_code
                ));
            }
        }
        Err(e) => failures.push(format!(
            "could not run `systemctl --user disable --now {UNIT_NAME}`: {e}"
        )),
    }

    match std::fs::remove_file(&unit_path) {
        Ok(()) => println!("removed {}", unit_path.display()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            println!(
                "no unit file at {} (nothing to remove)",
                unit_path.display()
            );
        }
        Err(e) => failures.push(format!("could not remove {}: {e}", unit_path.display())),
    }

    match runner.run(Path::new("systemctl"), &["--user", "daemon-reload"]) {
        Ok(out) => {
            forward(&out);
            if !out.success() {
                failures.push(format!(
                    "`systemctl --user daemon-reload` exited with {}",
                    out.exit_code
                ));
            }
        }
        Err(e) => failures.push(format!(
            "could not run `systemctl --user daemon-reload`: {e}"
        )),
    }

    if failures.is_empty() {
        println!("{UNIT_NAME} uninstalled; sessions, registry, and zellij state are untouched");
        Ok(())
    } else {
        bail!(
            "uninstall completed with errors:\n- {}",
            failures.join("\n- ")
        )
    }
}

/// Show service status by delegating to `systemctl --user status`.
///
/// Output is forwarded verbatim and the delegated exit code is returned so
/// the CLI can exit with it unchanged.
pub fn status(runner: &dyn CommandRunner) -> eyre::Result<i32> {
    run_delegated(
        runner,
        Path::new("systemctl"),
        "systemctl --user status nzm.service",
        &["--user", "status", UNIT_NAME],
    )
}

/// Show service logs by delegating to `journalctl --user`.
///
/// Same verbatim-forwarding and exit-code contract as [`status`].
pub fn logs(runner: &dyn CommandRunner) -> eyre::Result<i32> {
    run_delegated(
        runner,
        Path::new("journalctl"),
        "journalctl --user -u nzm.service",
        &["--user", "-u", UNIT_NAME, "--no-pager"],
    )
}

// ---------------------------------------------------------------------------
// Internals
// ---------------------------------------------------------------------------

/// Run a command that must succeed for the lifecycle step to complete.
/// Output is forwarded verbatim; a nonzero exit becomes an error carrying the
/// exact `command` text so the failure is actionable.
fn run_checked(
    runner: &dyn CommandRunner,
    program: &Path,
    command: &str,
    args: &[&str],
) -> eyre::Result<()> {
    let out = runner
        .run(program, args)
        .wrap_err_with(|| format!("could not run `{command}`"))?;
    forward(&out);
    if !out.success() {
        bail!("`{command}` exited with {}", out.exit_code);
    }
    Ok(())
}

/// Run a delegated command (status/logs): forward output verbatim and return
/// the exit code for the caller to propagate unchanged.
fn run_delegated(
    runner: &dyn CommandRunner,
    program: &Path,
    command: &str,
    args: &[&str],
) -> eyre::Result<i32> {
    let out = runner
        .run(program, args)
        .wrap_err_with(|| format!("could not run `{command}`"))?;
    forward(&out);
    Ok(out.exit_code)
}

/// Write `content` to `path` atomically: a temporary sibling file is renamed
/// over the target, so a crash or concurrent read never observes a partial
/// unit. The unit directory is created on demand. The temporary file is
/// cleaned up best-effort on failure.
fn write_atomic(path: &Path, content: &str) -> eyre::Result<()> {
    let dir = path
        .parent()
        .ok_or_else(|| eyre::eyre!("unit path {} has no parent directory", path.display()))?;
    std::fs::create_dir_all(dir)
        .wrap_err_with(|| format!("could not create unit directory {}", dir.display()))?;
    let tmp = dir.join(format!(".{UNIT_NAME}.tmp"));
    let written = (|| -> std::io::Result<()> {
        std::fs::write(&tmp, content.as_bytes())?;
        std::fs::rename(&tmp, path)?;
        Ok(())
    })();
    if let Err(e) = written {
        let _ = std::fs::remove_file(&tmp);
        return Err(e).wrap_err_with(|| format!("could not write unit file {}", path.display()));
    }
    Ok(())
}

/// Probe `exe serve --help` before any write: the unit's `ExecStart` requires
/// `serve --host`, and a binary that does not advertise it must not be pinned
/// to loopback. The probe output stays quiet; failures are loud.
fn validate_serve_host(runner: &dyn CommandRunner, exe: &Path) -> eyre::Result<()> {
    let command = format!("{} serve --help", exe.display());
    let out = runner
        .run(exe, &["serve", "--help"])
        .wrap_err_with(|| format!("could not run `{command}` while validating the service unit"))?;
    if !out.success() {
        bail!(
            "`{command}` exited with {} while validating the service unit; \
             the installed binary must support `serve --host`",
            out.exit_code
        );
    }
    let help = String::from_utf8_lossy(&out.stdout);
    if !help.contains("--host") {
        bail!(
            "`{command}` does not advertise `--host`; refusing to install a loopback unit for a \
             binary that cannot bind {SERVE_HOST}"
        );
    }
    Ok(())
}

/// Forward delegate output verbatim to this process's stdout/stderr.
fn forward(out: &RunOutcome) {
    if !out.stdout.is_empty() {
        let _ = std::io::stdout().write_all(&out.stdout);
    }
    if !out.stderr.is_empty() {
        let _ = std::io::stderr().write_all(&out.stderr);
    }
}

fn push_unique(parts: &mut Vec<PathBuf>, dir: PathBuf) {
    if !parts.contains(&dir) {
        parts.push(dir);
    }
}

/// Escape a value for use in `ExecStart=`: systemd expands specifiers there,
/// so a literal `%` must be `%%`, and values containing whitespace must be
/// double-quoted (with backslash/quote escaping inside the quotes).
fn exec_start_escape(value: &str) -> String {
    quote_if_needed(&value.replace('%', "%%"))
}

fn quote_if_needed(value: &str) -> String {
    if value.chars().any(|c| c.is_whitespace()) {
        format!("\"{}\"", value.replace('\\', "\\\\").replace('"', "\\\""))
    } else {
        value.to_string()
    }
}

/// Locate `name` as an executable file on the current `PATH`.
fn find_on_path(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path).find_map(|dir| {
        let candidate = dir.join(name);
        is_executable_file(&candidate).then_some(candidate)
    })
}

#[cfg(unix)]
fn is_executable_file(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    path.is_file()
        && path
            .metadata()
            .map(|m| m.permissions().mode() & 0o111 != 0)
            .unwrap_or(false)
}

#[cfg(not(unix))]
fn is_executable_file(path: &Path) -> bool {
    path.is_file()
}

/// `~/.config/systemd/user` following the repo's XDG convention (mirrors
/// `config.rs` directory helpers without reaching into private functions).
pub fn unit_dir_from_env() -> PathBuf {
    match std::env::var("XDG_CONFIG_HOME") {
        Ok(dir) if !dir.is_empty() => PathBuf::from(dir).join("systemd").join("user"),
        _ => home_dir().join(".config").join("systemd").join("user"),
    }
}

fn home_dir() -> PathBuf {
    std::env::var("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("."))
}

#[cfg(unix)]
fn standard_path_dirs() -> Vec<PathBuf> {
    ["/usr/local/bin", "/usr/bin", "/bin"]
        .iter()
        .map(PathBuf::from)
        .collect()
}

#[cfg(not(unix))]
fn standard_path_dirs() -> Vec<PathBuf> {
    Vec::new()
}
