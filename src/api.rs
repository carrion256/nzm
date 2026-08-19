//! REST API and SSE server for NZM.
//!
//! Provides an HTTP server (`nzm serve`) exposing:
//! - REST API under `/api/v1` — CRUD for sessions and agents
//! - SSE at `/events` — real-time session/agent state changes
//! - Health check at `/health`
//!
//! While it serves, `nzm serve` also runs a native reconciliation loop
//! (`tracking_loop`) that keeps persisted session/agent state truthful
//! against live zellij and publishes only committed status transitions.
//!
//! Uses `axum` with `tokio` for async runtime.

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::sse::{Event, Sse};
use axum::routing::{get, post};
use axum::{Json, Router};
use color_eyre::eyre::Context;
use futures_core::Stream;
use serde::{Deserialize, Serialize};
use std::convert::Infallible;
use std::net::{IpAddr, SocketAddr};
use std::time::{Duration, Instant};
use tokio::sync::broadcast;
use tower_http::cors::CorsLayer;
use tower_http::trace::TraceLayer;
use tracing::{debug, info, warn};

use crate::config::{Config, spawn_session};
use crate::registry::Registry;
use crate::sync::{SyncReport, sync_registry};
use crate::zellij::ZellijClient;

// ---------------------------------------------------------------------------
// API types
// ---------------------------------------------------------------------------

/// Shared application state passed to all handlers.
#[derive(Clone)]
pub struct AppState {
    pub config: Config,
    pub event_tx: broadcast::Sender<ApiEvent>,
}

/// Events broadcast over SSE.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ApiEvent {
    SessionCreated {
        name: String,
    },
    SessionDeleted {
        name: String,
    },
    SessionStatusChanged {
        name: String,
        old: String,
        new: String,
    },
    AgentStatusChanged {
        session: String,
        agent_label: String,
        old: String,
        new: String,
    },
    Heartbeat {
        ts: String,
    },
}

/// Query parameters for list endpoints.
#[derive(Debug, Deserialize)]
pub struct ListQuery {
    pub limit: Option<usize>,
}

/// Request body for creating a session.
#[derive(Debug, Deserialize)]
pub struct CreateSessionRequest {
    pub name: String,
    pub cc: Option<u8>,
    pub cod: Option<u8>,
    pub gmi: Option<u8>,
    pub label: Option<String>,
}

/// Request body for sending a message to an agent pane.
#[derive(Debug, Deserialize)]
pub struct SendMessageRequest {
    pub message: String,
}

/// Request body for creating a checkpoint.
#[derive(Debug, Deserialize)]
pub struct CreateCheckpointRequest {
    pub label: Option<String>,
}

/// Generic API error response.
#[derive(Debug, Serialize)]
pub struct ApiError {
    pub error: String,
}

/// Health check response.
#[derive(Debug, Serialize)]
pub struct HealthResponse {
    pub status: String,
    pub version: String,
    pub sessions: usize,
}

// ---------------------------------------------------------------------------
// REST handlers
// ---------------------------------------------------------------------------

/// `GET /health` — service health.
async fn health(State(state): State<AppState>) -> Result<Json<HealthResponse>, StatusCode> {
    let db =
        Registry::open(&state.config.database_path).map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let sessions = db
        .list_sessions()
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    Ok(Json(HealthResponse {
        status: "ok".into(),
        version: env!("CARGO_PKG_VERSION").into(),
        sessions: sessions.len(),
    }))
}

/// `GET /api/v1/sessions` — list all sessions.
async fn list_sessions(
    State(state): State<AppState>,
    Query(query): Query<ListQuery>,
) -> Result<Json<Vec<serde_json::Value>>, StatusCode> {
    let db =
        Registry::open(&state.config.database_path).map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let mut sessions = db
        .list_sessions()
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    if let Some(limit) = query.limit {
        sessions.truncate(limit);
    }
    let values: Vec<serde_json::Value> = sessions
        .iter()
        .map(|s| serde_json::to_value(s).unwrap_or_default())
        .collect();
    Ok(Json(values))
}

/// `GET /api/v1/sessions/:name` — get session detail.
async fn get_session(
    State(state): State<AppState>,
    Path(name): Path<String>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<ApiError>)> {
    let db = Registry::open(&state.config.database_path).map_err(|_| {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(ApiError {
                error: "db unavailable".into(),
            }),
        )
    })?;
    let session = db.load_session(&name).map_err(|_| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ApiError {
                error: "db error".into(),
            }),
        )
    })?;
    match session {
        Some(s) => Ok(Json(serde_json::to_value(s).unwrap_or_default())),
        None => Err((
            StatusCode::NOT_FOUND,
            Json(ApiError {
                error: format!("session '{name}' not found"),
            }),
        )),
    }
}

/// `POST /api/v1/sessions` — create a new session.
async fn create_session(
    State(state): State<AppState>,
    Json(body): Json<CreateSessionRequest>,
) -> Result<(StatusCode, Json<serde_json::Value>), (StatusCode, Json<ApiError>)> {
    let name = body.name.clone();
    let cc = body.cc.unwrap_or(state.config.defaults.cc);
    let cod = body.cod.unwrap_or(state.config.defaults.cod);
    let gmi = body.gmi.unwrap_or(state.config.defaults.gmi);

    if cc as u32 + cod as u32 + gmi as u32 == 0 {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(ApiError {
                error: "session requires at least one agent pane (cc, cod, or gmi)".into(),
            }),
        ));
    }

    // Generate the layout, start zellij, and register session + agents.
    let session = spawn_session(&state.config, &name, cc, cod, gmi).map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ApiError {
                error: e.to_string(),
            }),
        )
    })?;

    // Broadcast event
    let _ = state
        .event_tx
        .send(ApiEvent::SessionCreated { name: name.clone() });

    Ok((
        StatusCode::CREATED,
        Json(serde_json::to_value(&session).unwrap_or_default()),
    ))
}

/// `DELETE /api/v1/sessions/:name` — kill and deregister a session.
async fn delete_session(
    State(state): State<AppState>,
    Path(name): Path<String>,
) -> Result<StatusCode, (StatusCode, Json<ApiError>)> {
    // Kill the zellij session first; tolerate it being already gone.
    let client = ZellijClient::new();
    if let Err(e) = client.kill_session(&name) {
        tracing::warn!("zellij kill-session for '{name}' returned: {e:#}");
    }

    let db = Registry::open(&state.config.database_path).map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ApiError {
                error: e.to_string(),
            }),
        )
    })?;

    db.delete_session(&name).map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ApiError {
                error: e.to_string(),
            }),
        )
    })?;

    let _ = state.event_tx.send(ApiEvent::SessionDeleted { name });
    Ok(StatusCode::NO_CONTENT)
}

/// `POST /api/v1/sessions/:name/message` — send text to an agent pane.
async fn send_message(
    State(state): State<AppState>,
    Path(name): Path<String>,
    Json(body): Json<SendMessageRequest>,
) -> Result<StatusCode, (StatusCode, Json<ApiError>)> {
    let db = Registry::open(&state.config.database_path).map_err(|_| {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(ApiError {
                error: "db unavailable".into(),
            }),
        )
    })?;

    let session = db.load_session(&name).map_err(|_| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ApiError {
                error: "db error".into(),
            }),
        )
    })?;

    let s = session.ok_or_else(|| {
        (
            StatusCode::NOT_FOUND,
            Json(ApiError {
                error: format!("session '{name}' not found"),
            }),
        )
    })?;

    let pane = s
        .agents
        .first()
        .and_then(|a| a.zellij_pane_id)
        .ok_or_else(|| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ApiError {
                    error: format!("no zellij pane recorded for session '{name}'"),
                }),
            )
        })?;

    let client = ZellijClient::new();
    client
        .send_text(&name, &body.message, Some(pane))
        .map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ApiError {
                    error: e.to_string(),
                }),
            )
        })?;

    Ok(StatusCode::OK)
}

/// `POST /api/v1/sessions/:name/checkpoint` — create a checkpoint.
async fn create_checkpoint(
    State(state): State<AppState>,
    Path(name): Path<String>,
    Json(body): Json<CreateCheckpointRequest>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<ApiError>)> {
    let db = Registry::open(&state.config.database_path).map_err(|_| {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(ApiError {
                error: "db unavailable".into(),
            }),
        )
    })?;

    let session = db.load_session(&name).map_err(|_| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ApiError {
                error: "db error".into(),
            }),
        )
    })?;

    match session {
        Some(s) => {
            let checkpoint_dir = state.config.layout_dir.join("../checkpoints");
            std::fs::create_dir_all(&checkpoint_dir).map_err(|e| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(ApiError {
                        error: e.to_string(),
                    }),
                )
            })?;

            let path = crate::checkpoint::CheckpointManager::save(
                &s,
                body.label.as_deref(),
                &checkpoint_dir,
            )
            .map_err(|e| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(ApiError {
                        error: e.to_string(),
                    }),
                )
            })?;

            Ok(Json(serde_json::json!({
                "checkpoint_path": path.to_string_lossy(),
                "session": name,
            })))
        }
        None => Err((
            StatusCode::NOT_FOUND,
            Json(ApiError {
                error: format!("session '{name}' not found"),
            }),
        )),
    }
}

/// `GET /api/v1/sessions/:name/agents` — list agents in a session.
async fn list_agents(
    State(state): State<AppState>,
    Path(name): Path<String>,
) -> Result<Json<Vec<serde_json::Value>>, (StatusCode, Json<ApiError>)> {
    let db = Registry::open(&state.config.database_path).map_err(|_| {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(ApiError {
                error: "db unavailable".into(),
            }),
        )
    })?;

    let agents = db.load_agents(&name).map_err(|_| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ApiError {
                error: "db error".into(),
            }),
        )
    })?;

    let values: Vec<serde_json::Value> = agents
        .iter()
        .map(|a| serde_json::to_value(a).unwrap_or_default())
        .collect();
    Ok(Json(values))
}

// ---------------------------------------------------------------------------
// SSE handler
// ---------------------------------------------------------------------------

/// `GET /events` — server-sent events stream.
async fn sse_events(
    State(state): State<AppState>,
) -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
    let mut rx = state.event_tx.subscribe();

    let stream = async_stream::stream! {
        loop {
            match rx.recv().await {
                Ok(event) => {
                    let data = serde_json::to_string(&event).unwrap_or_default();
                    yield Ok(Event::default().data(data));
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                    let data = serde_json::json!({"type": "lagged", "missed": n}).to_string();
                    yield Ok(Event::default().data(data));
                }
                Err(_) => break,
            }
        }
    };

    Sse::new(stream).keep_alive(
        axum::response::sse::KeepAlive::new()
            .interval(Duration::from_secs(15))
            .text("heartbeat"),
    )
}

// ---------------------------------------------------------------------------
// Native tracking loop
// ---------------------------------------------------------------------------

/// Fixed interval between reconciliation passes. Deliberately not
/// configurable until measured need exists.
const TRACKING_INTERVAL: Duration = Duration::from_secs(1);

/// Failure-streak action the tracking loop takes for a completed tick.
///
/// `Warn` is emitted exactly once when a failure streak starts, `None` for
/// every later failed tick while the streak is active, and `Recover` exactly
/// once when a committed pass ends the streak.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StreakAction {
    None,
    Warn,
    Recover,
}

/// Tracking-loop failure-streak state. The complete transition set is
/// `Healthy` → `Warned` on a failed tick and `Warned` → `Healthy` on a
/// committed pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FailureStreak {
    Healthy,
    Warned,
}

/// State transition for a failed tick (pass `Err` or blocked-task
/// `JoinError`): the first failure of a streak yields exactly one `Warn`, all
/// later failures in the same streak yield `None`. A failed tick never exits
/// the loop; the next tick recomputes from fresh evidence.
fn note_failed_tick(state: FailureStreak) -> (FailureStreak, StreakAction) {
    match state {
        FailureStreak::Healthy => (FailureStreak::Warned, StreakAction::Warn),
        FailureStreak::Warned => (FailureStreak::Warned, StreakAction::None),
    }
}

/// State transition for a committed pass: a healthy pass changes nothing, and
/// the first successful pass after a streak yields exactly one `Recover`
/// before returning to `Healthy`.
fn note_succeeded_tick(state: FailureStreak) -> (FailureStreak, StreakAction) {
    match state {
        FailureStreak::Healthy => (FailureStreak::Healthy, StreakAction::None),
        FailureStreak::Warned => (FailureStreak::Healthy, StreakAction::Recover),
    }
}

/// Publish the immutable, already-committed outcome of one reconciliation
/// pass.
///
/// Emits one `SessionStatusChanged` per session change and one
/// `AgentStatusChanged` per agent whose status changed; pane-only rebinds
/// (unchanged status) and empty reports emit nothing. Status strings are the
/// enums' `Display` forms (PascalCase). Events describe a fully committed
/// pass only: this is called solely after `sync_registry` returned.
fn publish_sync_report(tx: &broadcast::Sender<ApiEvent>, report: &SyncReport) {
    for change in &report.session_changes {
        let _ = tx.send(ApiEvent::SessionStatusChanged {
            name: change.name.clone(),
            old: change.old.to_string(),
            new: change.new.to_string(),
        });
    }
    for change in &report.agent_changes {
        if change.old_status != change.new_status {
            let _ = tx.send(ApiEvent::AgentStatusChanged {
                session: change.session.clone(),
                agent_label: change.agent_label.clone(),
                old: change.old_status.to_string(),
                new: change.new_status.to_string(),
            });
        }
    }
}

/// Outcome classification for one completed reconciliation tick.
///
/// The string forms are the frozen measurement schema: `ok` for a committed
/// pass, `error` for a pass error, and `join_error` for a panicked blocking
/// task.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TickResult {
    Ok,
    Error,
    JoinError,
}

impl TickResult {
    /// Frozen schema value for the `result` debug-record field.
    fn as_str(self) -> &'static str {
        match self {
            TickResult::Ok => "ok",
            TickResult::Error => "error",
            TickResult::JoinError => "join_error",
        }
    }
}

/// Per-tick tracking measurement: elapsed time and committed counts.
///
/// Produced exactly once per completed tick regardless of outcome. Failed
/// ticks carry zero counts because no report was committed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct TickMeasurement {
    /// Elapsed wall time of the tick's pass, in milliseconds.
    duration_ms: u64,
    /// Committed sessions examined (`0` for failed ticks).
    sessions_checked: usize,
    /// Committed session transitions (`0` for failed ticks).
    session_changes: usize,
    /// Committed agent transitions and pane rebindings (`0` for failed ticks).
    agent_changes: usize,
    /// Frozen outcome classification.
    result: TickResult,
}

/// Emit the one per-tick debug measurement and forward it to the observer
/// seam.
///
/// This is the only place a measurement is produced — every completed tick
/// calls this exactly once, so the debug record and the observer event share
/// one source and cannot diverge. Typical production levels (`info` and up)
/// do not print `debug` records, so default output stays quiet. The observer
/// receives the same typed measurement the record is built from; tests assert
/// its fields and `result` classification without wall-clock assertions
/// (`duration_ms` is present, its magnitude is never asserted).
fn record_tick<M>(
    started: Instant,
    sessions_checked: usize,
    session_changes: usize,
    agent_changes: usize,
    result: TickResult,
    on_measurement: &mut M,
) where
    M: FnMut(TickMeasurement),
{
    let measurement = TickMeasurement {
        duration_ms: started.elapsed().as_millis() as u64,
        sessions_checked,
        session_changes,
        agent_changes,
        result,
    };
    debug!(
        duration_ms = measurement.duration_ms,
        sessions_checked = measurement.sessions_checked,
        session_changes = measurement.session_changes,
        agent_changes = measurement.agent_changes,
        result = measurement.result.as_str(),
        "tracking loop: reconciliation tick complete",
    );
    on_measurement(measurement);
}

/// One blocking reconciliation pass: a fresh `Registry` connection and a
/// fresh `ZellijClient`, fully off the async workers.
fn run_tracking_pass(config: &Config) -> color_eyre::Result<SyncReport> {
    let db = Registry::open(&config.database_path)?;
    let client = ZellijClient::new();
    sync_registry(&db, &client)
}

/// Drive the tracking loop against an injectable pass and observer seams
/// (internal test seams; no public API or runtime dependency).
///
/// Each tick is exactly one `spawn_blocking` pass awaited to completion before
/// the next tick starts, so passes never overlap and blocking Zellij/SQLite
/// work never stalls the async runtime. Missed ticks are skipped rather than
/// caught up. A panicked blocking task surfaces as a `JoinError` and is a
/// failed tick like any pass error: neither exits the loop. `on_action`
/// observes every failure-streak action and is used by tests to assert exact
/// `Warn`/`None`/`Recover` sequences. `on_measurement` observes the single
/// per-tick measurement every completed tick produces regardless of outcome;
/// tests assert its fields and `result` classification without wall-clock
/// assertions. Each tick times its pass with `Instant` and emits exactly one
/// `debug` record carrying `duration_ms`, `sessions_checked`,
/// `session_changes`, `agent_changes` and `result` (`ok` | `error` |
/// `join_error`).
async fn tracking_loop_with<F, A, M>(
    tick: Duration,
    event_tx: broadcast::Sender<ApiEvent>,
    pass: F,
    mut on_action: A,
    mut on_measurement: M,
) where
    F: Fn() -> color_eyre::Result<SyncReport> + Clone + Send + 'static,
    A: FnMut(StreakAction) + Send + 'static,
    M: FnMut(TickMeasurement) + Send + 'static,
{
    let mut interval = tokio::time::interval(tick);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut streak = FailureStreak::Healthy;
    loop {
        interval.tick().await;
        let started = Instant::now();
        match tokio::task::spawn_blocking(pass.clone()).await {
            Ok(Ok(report)) => {
                let (new_streak, action) = note_succeeded_tick(streak);
                streak = new_streak;
                if action == StreakAction::Recover {
                    on_action(action);
                    info!("tracking loop: reconciliation recovered after a failed pass");
                }
                publish_sync_report(&event_tx, &report);
                record_tick(
                    started,
                    report.sessions_checked,
                    report.session_changes.len(),
                    report.agent_changes.len(),
                    TickResult::Ok,
                    &mut on_measurement,
                );
            }
            Ok(Err(error)) => {
                let (new_streak, action) = note_failed_tick(streak);
                streak = new_streak;
                on_action(action);
                if action == StreakAction::Warn {
                    warn!(error = %error, "tracking loop: reconciliation pass failed; the next tick will retry");
                }
                record_tick(started, 0, 0, 0, TickResult::Error, &mut on_measurement);
            }
            Err(join) => {
                let (new_streak, action) = note_failed_tick(streak);
                streak = new_streak;
                on_action(action);
                if action == StreakAction::Warn {
                    warn!(error = %join, "tracking loop: reconciliation pass panicked; the next tick will retry");
                }
                record_tick(started, 0, 0, 0, TickResult::JoinError, &mut on_measurement);
            }
        }
    }
}

/// Fixed-interval native reconciliation loop owned by `nzm serve`.
///
/// Runs on the server runtime for its entire lifetime. Each tick opens a
/// fresh `Registry` and `ZellijClient` inside `spawn_blocking`, so a wedged
/// Zellij child or SQLite hiccup delays reconciliation but never HTTP serving.
async fn tracking_loop(config: Config, event_tx: broadcast::Sender<ApiEvent>) {
    tracking_loop_with(
        TRACKING_INTERVAL,
        event_tx,
        move || run_tracking_pass(&config),
        |_| {},
        |_| {},
    )
    .await;
}

// Router construction
// ---------------------------------------------------------------------------

/// Build the axum router with all routes.
pub fn build_router(state: AppState) -> Router {
    let api = Router::new()
        .route("/sessions", get(list_sessions).post(create_session))
        .route("/sessions/{name}", get(get_session).delete(delete_session))
        .route("/sessions/{name}/message", post(send_message))
        .route("/sessions/{name}/checkpoint", post(create_checkpoint))
        .route("/sessions/{name}/agents", get(list_agents));

    Router::new()
        .route("/health", get(health))
        .route("/events", get(sse_events))
        .nest("/api/v1", api)
        .layer(TraceLayer::new_for_http())
        .layer(CorsLayer::permissive())
        .with_state(state)
}

// ---------------------------------------------------------------------------
// Server entry point
// ---------------------------------------------------------------------------

/// Start the NZM HTTP server.
pub async fn serve(config: &Config, host: IpAddr, port: u16) -> color_eyre::Result<()> {
    let (event_tx, _) = broadcast::channel::<ApiEvent>(256);

    let state = AppState {
        config: config.clone(),
        event_tx: event_tx.clone(),
    };

    // Native reconciliation replaces the WASM plugin ingest: the loop must be
    // running before the router is served so committed transitions are
    // persisted and published for as long as the server runs.
    tokio::spawn(tracking_loop(config.clone(), event_tx));

    let app = build_router(state);
    let addr = SocketAddr::new(host, port);

    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .wrap_err_with(|| {
            format!(
                "could not bind the NZM API server to {addr}; the address may already be in use \
                 (for example by an installed `nzm.service`) — check `nzm service status`, stop \
                 the conflicting listener, or pick another --host/--port"
            )
        })?;

    info!("NZM API server listening on {addr}");
    axum::serve(listener, app).await?;

    Ok(())
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::AgentStatus;
    use crate::session::{Session, SessionStatus};
    use crate::sync::{AgentChange, SessionChange, SyncReport};
    use axum::body::Body;
    use axum::http::{Method, Request};
    use chrono::Utc;
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Condvar, Mutex};
    use tower::ServiceExt;
    use uuid::Uuid;

    fn test_state() -> AppState {
        let dir = std::env::temp_dir().join(format!("nzm_test_api_{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();

        let config = Config {
            database_path: dir.join("test.db"),
            layout_dir: dir.join("layouts"),
            ..Config::default()
        };

        let db = Registry::open(&config.database_path).unwrap();
        drop(db);

        let (event_tx, _) = broadcast::channel(256);
        AppState { config, event_tx }
    }

    #[tokio::test]
    async fn health_check() {
        let state = test_state();
        let app = build_router(state);

        let req = Request::builder()
            .uri("/health")
            .body(Body::empty())
            .unwrap();

        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn list_sessions_empty() {
        let state = test_state();
        let app = build_router(state);

        let req = Request::builder()
            .uri("/api/v1/sessions")
            .body(Body::empty())
            .unwrap();

        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn create_and_get_session() {
        let state = test_state();
        let app = build_router(state.clone());

        // Clean any stale zellij session left by a previous run.
        let _ = ZellijClient::new().kill_session("test-sess");

        // Create
        let body = serde_json::json!({"name": "test-sess", "cc": 1});
        let req = Request::builder()
            .method(Method::POST)
            .uri("/api/v1/sessions")
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_vec(&body).unwrap()))
            .unwrap();

        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::CREATED);

        // Get
        let req = Request::builder()
            .uri("/api/v1/sessions/test-sess")
            .body(Body::empty())
            .unwrap();

        let resp = build_router(state.clone()).oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        // Agents are persisted with zellij pane ids bound from list-panes.
        let req = Request::builder()
            .uri("/api/v1/sessions/test-sess/agents")
            .body(Body::empty())
            .unwrap();
        let resp = build_router(state.clone()).oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let agents: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let agents = agents.as_array().expect("agents must be an array");
        assert!(
            agents.len() >= 2,
            "expected at least cc_1 + sh_0 agents, got {agents:?}"
        );
        assert!(
            agents.iter().any(|a| a["zellij_pane_id"].is_number()),
            "expected at least one agent with a bound zellij pane id, got {agents:?}"
        );

        // Cleanup: delete kills the zellij session and deregisters.
        let req = Request::builder()
            .method(Method::DELETE)
            .uri("/api/v1/sessions/test-sess")
            .body(Body::empty())
            .unwrap();
        let resp = build_router(state).oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::NO_CONTENT);
    }
    #[tokio::test]
    async fn get_nonexistent_session_404() {
        let state = test_state();
        let app = build_router(state);

        let req = Request::builder()
            .uri("/api/v1/sessions/ghost")
            .body(Body::empty())
            .unwrap();

        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn delete_session() {
        let state = test_state();

        // Seed a session
        let db = Registry::open(&state.config.database_path).unwrap();
        let session = Session::new("doomed".into(), None, Utc::now(), SessionStatus::Running);
        db.save_session(&session).unwrap();
        drop(db);

        let app = build_router(state);
        let req = Request::builder()
            .method(Method::DELETE)
            .uri("/api/v1/sessions/doomed")
            .body(Body::empty())
            .unwrap();

        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::NO_CONTENT);
    }

    #[tokio::test]
    async fn list_agents_empty() {
        let state = test_state();

        let db = Registry::open(&state.config.database_path).unwrap();
        let session = Session::new(
            "agent-test".into(),
            None,
            Utc::now(),
            SessionStatus::Running,
        );
        db.save_session(&session).unwrap();
        drop(db);

        let app = build_router(state);
        let req = Request::builder()
            .uri("/api/v1/sessions/agent-test/agents")
            .body(Body::empty())
            .unwrap();

        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn sse_endpoint_exists() {
        let state = test_state();
        let app = build_router(state);

        let req = Request::builder()
            .uri("/events")
            .body(Body::empty())
            .unwrap();

        let resp = app.oneshot(req).await.unwrap();
        // SSE should return 200 with text/event-stream
        assert_eq!(resp.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn checkpoint_nonexistent_session_404() {
        let state = test_state();
        let app = build_router(state);

        let body = serde_json::json!({});
        let req = Request::builder()
            .method(Method::POST)
            .uri("/api/v1/sessions/ghost/checkpoint")
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_vec(&body).unwrap()))
            .unwrap();

        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[test]
    fn api_event_serializes_with_tag() {
        let event = ApiEvent::SessionCreated {
            name: "test".into(),
        };
        let json = serde_json::to_string(&event).unwrap();
        assert!(json.contains("\"type\":\"session_created\""));
        assert!(json.contains("\"name\":\"test\""));
    }

    #[test]
    fn health_response_shape() {
        let resp = HealthResponse {
            status: "ok".into(),
            version: "0.1.0".into(),
            sessions: 3,
        };
        let json = serde_json::to_value(&resp).unwrap();
        assert_eq!(json["status"], "ok");
        assert_eq!(json["version"], "0.1.0");
        assert_eq!(json["sessions"], 3);
    }
    /// Scripted outcomes for the tracking-loop pass seam.
    enum ScriptedPass {
        Err(color_eyre::Report),
        Ok(SyncReport),
        Panic,
    }

    fn report_with_one_session_change() -> SyncReport {
        SyncReport {
            sessions_checked: 1,
            session_changes: vec![SessionChange {
                name: "web".into(),
                old: SessionStatus::Running,
                new: SessionStatus::Stopped,
            }],
            agent_changes: Vec::new(),
        }
    }

    /// Run the tracking-loop seam against a scripted pass sequence and stop
    /// once every scripted pass has been consumed.
    ///
    /// Every scripted pass completes exactly one tick and every completed
    /// tick records exactly one measurement, so the measurement count is the
    /// deterministic stop signal: when it reaches the script length, every
    /// scripted outcome has been fully processed (a tick's measurement is
    /// always recorded after its streak action). Extra ticks beyond the
    /// scripted ones only append past the scripted prefix, so tests assert
    /// that prefix rather than an exact total length.
    async fn run_scripted_loop(
        script: Vec<ScriptedPass>,
    ) -> (
        Arc<Mutex<Vec<StreakAction>>>,
        Arc<Mutex<Vec<TickMeasurement>>>,
        broadcast::Receiver<ApiEvent>,
    ) {
        let total_scripted = script.len();
        let script = Arc::new(Mutex::new(VecDeque::from(script)));
        let actions = Arc::new(Mutex::new(Vec::new()));
        let measurements = Arc::new(Mutex::new(Vec::new()));
        let (tx, rx) = broadcast::channel(16);

        let script_task = script.clone();
        let pass = move || -> color_eyre::Result<SyncReport> {
            match script_task
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .pop_front()
            {
                Some(ScriptedPass::Err(error)) => Err(error),
                Some(ScriptedPass::Ok(report)) => Ok(report),
                Some(ScriptedPass::Panic) => panic!("scripted pass panic"),
                None => Ok(SyncReport::default()),
            }
        };
        let actions_task = actions.clone();
        let on_action = move |action: StreakAction| actions_task.lock().unwrap().push(action);
        let measurements_task = measurements.clone();
        let on_measurement =
            move |measurement: TickMeasurement| measurements_task.lock().unwrap().push(measurement);

        let task = tokio::spawn(tracking_loop_with(
            Duration::from_millis(10),
            tx,
            pass,
            on_action,
            on_measurement,
        ));

        // Wait for the scripted ticks to be consumed, then stop the loop.
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if measurements.lock().unwrap().len() >= total_scripted {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("tracking loop did not consume the scripted passes");

        task.abort();
        let _ = task.await;

        (actions, measurements, rx)
    }

    /// Assert one scripted tick's measurement: committed counts and frozen
    /// result classification. `duration_ms` is deliberately not asserted —
    /// its presence is structural (frozen field of the debug record) and its
    /// magnitude is wall-clock dependent.
    fn assert_measurement(
        measurements: &[TickMeasurement],
        tick: usize,
        sessions_checked: usize,
        session_changes: usize,
        agent_changes: usize,
        result: TickResult,
    ) {
        let measurement = &measurements[tick];
        assert_eq!(
            (
                measurement.sessions_checked,
                measurement.session_changes,
                measurement.agent_changes,
                measurement.result,
            ),
            (sessions_checked, session_changes, agent_changes, result),
            "unexpected measurement for scripted tick {tick}: {measurement:?}"
        );
    }

    #[test]
    fn tick_result_frozen_string_forms() {
        assert_eq!(TickResult::Ok.as_str(), "ok");
        assert_eq!(TickResult::Error.as_str(), "error");
        assert_eq!(TickResult::JoinError.as_str(), "join_error");
    }

    #[test]
    fn publish_sync_report_pascal_case_mapping_and_pane_only_ignore() {
        let report = SyncReport {
            sessions_checked: 1,
            session_changes: vec![SessionChange {
                name: "web".into(),
                old: SessionStatus::Running,
                new: SessionStatus::Stopped,
            }],
            agent_changes: vec![
                AgentChange {
                    session: "web".into(),
                    agent_label: "cc_1".into(),
                    old_status: AgentStatus::Idle,
                    new_status: AgentStatus::Stopped,
                    old_pane_id: Some(11),
                    new_pane_id: None,
                },
                // Pane-only rebind: status unchanged, pane id changed — no event.
                AgentChange {
                    session: "web".into(),
                    agent_label: "sh_0".into(),
                    old_status: AgentStatus::Idle,
                    new_status: AgentStatus::Idle,
                    old_pane_id: Some(12),
                    new_pane_id: Some(99),
                },
            ],
        };

        let (tx, mut rx) = broadcast::channel(16);
        publish_sync_report(&tx, &report);

        let session_event = rx.try_recv().unwrap();
        assert_eq!(
            serde_json::to_string(&session_event).unwrap(),
            r#"{"type":"session_status_changed","name":"web","old":"Running","new":"Stopped"}"#
        );

        let agent_event = rx.try_recv().unwrap();
        assert_eq!(
            serde_json::to_string(&agent_event).unwrap(),
            r#"{"type":"agent_status_changed","session":"web","agent_label":"cc_1","old":"Idle","new":"Stopped"}"#
        );

        // The pane-only rebind emitted nothing after the two transitions.
        assert!(matches!(
            rx.try_recv(),
            Err(broadcast::error::TryRecvError::Empty)
        ));
    }

    #[test]
    fn publish_sync_report_empty_report_emits_nothing() {
        let (tx, mut rx) = broadcast::channel(16);
        publish_sync_report(&tx, &SyncReport::default());
        assert!(matches!(
            rx.try_recv(),
            Err(broadcast::error::TryRecvError::Empty)
        ));
    }

    #[tokio::test]
    async fn tracking_loop_err_err_ok_warns_none_recovers() {
        let (actions, measurements, mut rx) = run_scripted_loop(vec![
            ScriptedPass::Err(color_eyre::Report::msg("scripted failure 1")),
            ScriptedPass::Err(color_eyre::Report::msg("scripted failure 2")),
            ScriptedPass::Ok(report_with_one_session_change()),
        ])
        .await;

        // One warning per failure streak, none for the second failure, and
        // exactly one recovery when the committed pass ends the streak.
        assert_eq!(
            *actions.lock().unwrap(),
            vec![
                StreakAction::Warn,
                StreakAction::None,
                StreakAction::Recover
            ]
        );

        // Exactly one measurement per scripted tick: failed passes carry
        // `result=error` and zero committed counts, the committed pass
        // carries its report counts and `result=ok`. No wall-clock
        // assertions — `duration_ms` magnitude is never checked.
        let measured = measurements.lock().unwrap().clone();
        assert!(
            measured.len() >= 3,
            "expected one measurement per scripted tick, got {measured:?}"
        );
        assert_measurement(measured.as_slice(), 0, 0, 0, 0, TickResult::Error);
        assert_measurement(measured.as_slice(), 1, 0, 0, 0, TickResult::Error);
        assert_measurement(measured.as_slice(), 2, 1, 1, 0, TickResult::Ok);
        drop(measured);

        // Failed ticks published nothing; the committed report published
        // exactly once, with PascalCase status strings.
        let event = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("the committed report must publish exactly one event")
            .expect("event channel closed");
        assert!(
            matches!(
                &event,
                ApiEvent::SessionStatusChanged { name, old, new }
                    if name.as_str() == "web" && old.as_str() == "Running" && new.as_str() == "Stopped"
            ),
            "unexpected event: {event:?}"
        );
        assert!(
            rx.try_recv().is_err(),
            "expected no further events after the committed report"
        );
    }

    #[tokio::test]
    async fn tracking_loop_panicking_pass_is_a_failed_tick() {
        let (actions, measurements, mut rx) = run_scripted_loop(vec![
            ScriptedPass::Panic,
            ScriptedPass::Ok(report_with_one_session_change()),
        ])
        .await;

        // The panicked blocking task surfaced as a JoinError, which is a
        // failed tick: one Warn, then one Recover on the next committed pass.
        assert_eq!(
            *actions.lock().unwrap(),
            vec![StreakAction::Warn, StreakAction::Recover]
        );

        // The panicked tick measured `result=join_error` with zero committed
        // counts; the next committed pass measured its report counts with
        // `result=ok`. Exactly one measurement per scripted tick, and no
        // wall-clock assertion.
        let measured = measurements.lock().unwrap().clone();
        assert!(
            measured.len() >= 2,
            "expected one measurement per scripted tick, got {measured:?}"
        );
        assert_measurement(measured.as_slice(), 0, 0, 0, 0, TickResult::JoinError);
        assert_measurement(measured.as_slice(), 1, 1, 1, 0, TickResult::Ok);
        drop(measured);

        // Nothing was published from the panicked tick; the next successful
        // tick published its committed report exactly once.
        let event = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("the committed report must publish exactly one event")
            .expect("event channel closed");
        assert!(
            matches!(&event, ApiEvent::SessionStatusChanged { name, .. } if name.as_str() == "web"),
            "unexpected event: {event:?}"
        );
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn http_serves_while_tracking_pass_blocks_in_spawn_blocking() {
        let state = test_state();
        // Test-only wedge gate for the pass. std::sync is deliberate here:
        // parking_lot is only a transitive dependency and the manifest is
        // owned by the WASM cutover lane, which forbids new declared deps.
        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let blocked = Arc::new(AtomicBool::new(false));

        let pass_flag = blocked.clone();
        let pass_db = state.config.database_path.clone();
        let pass_gate = gate.clone();
        let pass = move || -> color_eyre::Result<SyncReport> {
            // Open a fresh registry like the real pass, then wedge the
            // blocking thread until the test releases the gate.
            let _db = Registry::open(&pass_db).unwrap();
            pass_flag.store(true, Ordering::SeqCst);
            let (lock, cvar) = &*pass_gate;
            let mut release = lock.lock().unwrap();
            while !*release {
                release = cvar.wait(release).unwrap();
            }
            Ok(SyncReport::default())
        };

        let (tx, _rx) = broadcast::channel(16);
        let task = tokio::spawn(tracking_loop_with(
            Duration::from_millis(10),
            tx,
            pass,
            |_| {},
            |_| {},
        ));

        // Wait until the pass is genuinely wedged inside spawn_blocking.
        tokio::time::timeout(Duration::from_secs(5), async {
            while !blocked.load(Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("tracking pass never entered spawn_blocking");

        // HTTP serving stays responsive while reconciliation is blocked.
        let app = build_router(state);
        let req = Request::builder()
            .uri("/health")
            .body(Body::empty())
            .unwrap();
        let resp = tokio::time::timeout(Duration::from_secs(2), app.oneshot(req))
            .await
            .expect("health request must complete while a tracking pass is blocked")
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        // Release the wedged pass; any later clones see the flag and pass too.
        let (lock, cvar) = &*gate;
        *lock.lock().unwrap() = true;
        cvar.notify_all();
        task.abort();
        let _ = task.await;
    }

    #[tokio::test]
    async fn plugin_event_route_is_removed() {
        let state = test_state();
        let app = build_router(state);
        let req = Request::builder()
            .method(Method::POST)
            .uri("/api/v1/events/plugin")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }
}
