//! REST API and SSE server for NZM.
//!
//! Provides an HTTP server (`nzm serve`) exposing:
//! - REST API under `/api/v1` — CRUD for sessions and agents
//! - SSE at `/events` — real-time session/agent state changes
//! - Health check at `/health`
//!
//! Uses `axum` with `tokio` for async runtime.

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::sse::{Event, Sse};
use axum::routing::{get, post};
use axum::{Json, Router};
use futures_core::Stream;
use serde::{Deserialize, Serialize};
use std::convert::Infallible;
use std::net::SocketAddr;
use std::time::Duration;
use tokio::sync::broadcast;
use tower_http::cors::CorsLayer;
use tower_http::trace::TraceLayer;
use tracing::info;

use crate::config::{Config, spawn_session};
use crate::registry::Registry;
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
    PluginPaneEvent {
        event: String,
        pane_id: u32,
        exit_code: Option<i32>,
        timestamp: String,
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
// ---------------------------------------------------------------------------
// WASM plugin event ingest
// ---------------------------------------------------------------------------

/// `POST /api/v1/events/plugin` — receive events from the NZM WASM plugin.
///
/// The plugin posts pane lifecycle events here. We broadcast them on the SSE
/// channel so external consumers get real-time notifications.
#[derive(serde::Deserialize)]
struct PluginEvent {
    event: String,
    pane_id: u32,
    exit_code: Option<i32>,
}

async fn plugin_event(
    State(state): State<AppState>,
    Json(payload): Json<PluginEvent>,
) -> StatusCode {
    let event = ApiEvent::PluginPaneEvent {
        event: payload.event,
        pane_id: payload.pane_id,
        exit_code: payload.exit_code,
        timestamp: chrono::Utc::now().to_rfc3339(),
    };
    let _ = state.event_tx.send(event);
    StatusCode::NO_CONTENT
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
        .route("/sessions/{name}/agents", get(list_agents))
        .route("/events/plugin", post(plugin_event));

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
pub async fn serve(config: &Config, port: u16) -> color_eyre::Result<()> {
    let (event_tx, _) = broadcast::channel::<ApiEvent>(256);

    let state = AppState {
        config: config.clone(),
        event_tx,
    };

    let app = build_router(state);
    let addr = SocketAddr::from(([0, 0, 0, 0], port));

    info!("NZM API server listening on {addr}");
    let listener = tokio::net::TcpListener::bind(addr).await?;
    axum::serve(listener, app).await?;

    Ok(())
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::{Session, SessionStatus};
    use axum::body::Body;
    use axum::http::{Method, Request};
    use chrono::Utc;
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
}
