# NZM — Named Zellij Manager

NZM is a local Rust control plane for running coding agents in named Zellij sessions. It generates KDL layouts, tracks sessions and panes in SQLite, exposes machine-readable JSON, serves a REST/SSE API, and includes a Ratatui dashboard.

## Requirements

Install Rust 1.85 or newer, Zellij 0.40 or newer, and whichever agent CLIs you intend to launch. NZM currently recognizes Claude Code, Codex, Gemini, and shell panes.

## Build and test

```bash
cargo build --release
cargo test --workspace
```

The binary is written to `target/release/nzm`.

## Basic usage

```bash
# Create a session with two Claude Code panes and one Codex pane
nzm spawn example --cc 2 --cod 1

# Inspect and manage sessions
nzm list
nzm status example
nzm attach example
nzm read example --agent cc_1
nzm kill example

# Generate a reusable layout
nzm layout generate --cc 2 --cod 1 --gmi 0

# Machine-readable state
nzm --robot-status
nzm --robot-snapshot
nzm robot capabilities

# Reconcile the registry with live zellij state (e.g. after a manual kill)
nzm sync

# Interactive dashboard and HTTP API
nzm dashboard
nzm serve --port 7337
```

Run `nzm --help` or `nzm <command> --help` for the exact interface supported by your build.

## Configuration

NZM reads `~/.config/nzm/config.toml`. Defaults work without a configuration file. State is stored under `~/.local/share/nzm/`, and generated layouts are stored under `~/.config/nzm/layouts/`.

Example:

```toml
database_path = "/home/me/.local/share/nzm/nzm.db"
layout_dir = "/home/me/.config/nzm/layouts"

[defaults]
cc = 1
cod = 0
gmi = 0
```

## HTTP API

Start the server with `nzm serve --port 7337`. The current API provides health, session, agent, checkpoint, and SSE endpoints under `/health`, `/api/v1`, and `/events`.

## Session and agent tracking

While `nzm serve` is running, NZM reconciles SQLite state against live Zellij sessions once per second and broadcasts committed session and agent status transitions over SSE. Pane identity remains available through the session and agent REST responses; there is no pane-level or exit-code event stream. The registry, not the event feed, is the authoritative snapshot.

`nzm sync` remains available as a manual repair command when the server is not running (for example, after a Zellij session is killed directly).

## Development

The public CI runs formatting, Clippy with warnings denied, and workspace tests on GitHub-hosted `ubuntu-latest` runners. See `CONTRIBUTING.md` and `SECURITY.md`.

## License

GNU Affero General Public License v3.0 or later. See `LICENSE`.
