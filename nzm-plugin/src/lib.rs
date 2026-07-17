//! NZM Zellij WASM Plugin — Push-Based Pane Event Streaming
//!
//! This plugin runs inside zellij and relays pane lifecycle events to the
//! NZM REST API in real-time, replacing the polling loop entirely.
//!
//! Events captured:
//! - PaneUpdate — pane list changes (new/removed panes)
//! - PaneClosed — a pane was closed
//! - CommandPaneOpened — a command pane opened (agent spawn detected)
//! - CommandPaneExited — a command pane exited (agent exit detected)
//!
//! Communication:
//! - Uses `web_request()` to POST events to the NZM REST API
//! - Uses `get_pane_scrollback()` to read pane content on demand
//! - Uses `cli_pipe_output()` for CLI-based status queries

use zellij_tile::prelude::*;
use zellij_tile::shim::{cli_pipe_output, web_request};

use std::collections::BTreeMap;

// ── Configuration ──────────────────────────────────────────────────────

/// NZM API base URL — default. Can be overridden via plugin config.
const DEFAULT_API_URL: &str = "http://127.0.0.1:7337";

// ── Plugin State ───────────────────────────────────────────────────────

struct NzmCapture {
    /// Base URL for the NZM REST API.
    api_url: String,
    /// Track known terminal pane IDs to detect new/closed panes.
    known_panes: Vec<u32>,
    /// Whether we've completed initial pane scan.
    initialized: bool,
}

impl Default for NzmCapture {
    fn default() -> Self {
        Self {
            api_url: DEFAULT_API_URL.to_string(),
            known_panes: Vec::new(),
            initialized: false,
        }
    }
}

register_plugin!(NzmCapture);

// ── ZellijPlugin Implementation ────────────────────────────────────────

impl ZellijPlugin for NzmCapture {
    fn load(&mut self, configuration: BTreeMap<String, String>) {
        // Parse config: look for "api_url" key.
        if let Some(url) = configuration.get("api_url") {
            let trimmed = url.trim().to_string();
            if !trimmed.is_empty() {
                self.api_url = trimmed;
            }
        }

        // Subscribe to the events we care about.
        subscribe(&[
            EventType::PaneUpdate,
            EventType::PaneClosed,
            EventType::CommandPaneOpened,
            EventType::CommandPaneExited,
            EventType::WebRequestResult,
        ]);

        cli_pipe_output(
            "nzm-capture",
            &format!("NZM capture plugin loaded, API: {}", self.api_url),
        );
    }

    fn update(&mut self, event: Event) -> bool {
        match event {
            Event::PaneUpdate(pane_manifest) => {
                self.handle_pane_update(pane_manifest);
            }

            Event::PaneClosed(pane_id) => {
                self.handle_pane_closed(pane_id);
            }

            Event::CommandPaneOpened(pane_id, _context) => {
                self.post_event("command_pane_opened", pane_id, None);
            }

            Event::CommandPaneExited(pane_id, exit_code, _context) => {
                self.post_event("command_pane_exited", pane_id, exit_code);
            }

            Event::WebRequestResult(status, _headers, _body, context) => {
                self.handle_web_request_result(status, &context);
            }

            _ => {}
        }
        false // No UI re-render needed — headless plugin
    }

    fn render(&mut self, _rows: usize, _cols: usize) {
        // Headless plugin — no rendering.
    }
}

// ── Event Handlers ─────────────────────────────────────────────────────

impl NzmCapture {
    fn handle_pane_update(&mut self, manifest: PaneManifest) {
        // Collect all terminal pane IDs from all tabs.
        let mut current_panes: Vec<u32> = Vec::new();
        for pane_info_list in manifest.panes.values() {
            for pane_info in pane_info_list {
                current_panes.push(pane_info.id);
            }
        }
        current_panes.sort();

        // Detect new panes.
        for &pane_id in &current_panes {
            if !self.known_panes.contains(&pane_id) {
                self.post_event("pane_opened", pane_id, None);
            }
        }

        // Detect removed panes.
        for &pane_id in &self.known_panes {
            if !current_panes.contains(&pane_id) {
                self.post_event("pane_closed", pane_id, None);
            }
        }

        self.known_panes = current_panes;
        self.initialized = true;
    }

    fn handle_pane_closed(&mut self, pane_id: PaneId) {
        let id = match pane_id {
            PaneId::Terminal(id) => id,
            PaneId::Plugin(_) => return, // ignore plugin panes
        };
        self.known_panes.retain(|&x| x != id);
        self.post_event("pane_closed", id, None);
    }

    fn handle_web_request_result(&mut self, status: u16, context: &BTreeMap<String, String>) {
        if status >= 400 {
            cli_pipe_output(
                "nzm-capture",
                &format!("WARN: API request failed with status {}", status),
            );
        }
        let _ = context; // context tracking if needed
    }

    /// Post a pane event to the NZM REST API.
    fn post_event(&self, event_type: &str, pane_id: u32, exit_code: Option<i32>) {
        let url = format!("{}/api/v1/events/plugin", self.api_url);

        // Build minimal JSON payload.
        let payload = if let Some(code) = exit_code {
            format!(
                r#"{{"event":"{}","pane_id":{},"exit_code":{}}}"#,
                event_type, pane_id, code
            )
        } else {
            format!(
                r#"{{"event":"{}","pane_id":{}}}"#,
                event_type, pane_id
            )
        };

        let mut headers = BTreeMap::new();
        headers.insert("Content-Type".to_string(), "application/json".to_string());

        let mut ctx = BTreeMap::new();
        ctx.insert("source".to_string(), "nzm-plugin".to_string());
        ctx.insert("event_type".to_string(), event_type.to_string());

        web_request(&url, HttpVerb::Post, headers, payload.into_bytes(), ctx);
    }
}
