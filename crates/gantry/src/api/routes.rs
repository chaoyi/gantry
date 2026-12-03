use std::sync::Arc;
use std::time::Duration;

use axum::extract::rejection::QueryRejection;
use axum::extract::{Path, Query, State};
use axum::response::{Html, IntoResponse, Json, Response};
use axum::routing::{MethodRouter, get, post};
use axum::{Router, middleware};
use serde::{Deserialize, Serialize};

use super::error::{ApiError, json_errors};
use super::origin::same_origin;
use super::view::View;
use crate::api::AppState;
use crate::config::GantryConfig;
use crate::error::GantryError;
use crate::ops::OpResponse;

pub(super) fn default_timeout() -> u64 {
    60
}

pub fn router(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/api", get(api_discovery))
        // Queries
        .route("/api/status", get(get_status))
        .route("/api/service/{name}", get(get_service))
        .route("/api/target/{name}", get(get_target))
        .route("/api/graph", get(get_graph))
        // Operations
        .route("/api/converge/target/{name}", Op::Converge.route())
        .route("/api/start/service/{name}", Op::Start.route())
        .route("/api/stop/service/{name}", Op::Stop.route())
        .route("/api/restart/service/{name}", Op::Restart.route())
        .route("/api/reprobe/service/{name}", Op::ReprobeService.route())
        .route("/api/reprobe/target/{name}", Op::ReprobeTarget.route())
        .route("/api/reprobe/all", Op::ReprobeAll.route())
        .route("/api/message", post(post_message))
        // WebSockets
        .route("/api/ws", get(super::ws::ws_handler))
        .route("/api/watch/target/{name}", get(super::watch::upgrade))
        // UI
        .route("/", get(serve_ui))
        .route("/ui/app.css", get(serve_css))
        .route("/ui/app.js", get(serve_js))
        .route("/ui/elk.bundled.js", get(serve_elk))
        .layer(middleware::from_fn(json_errors))
        .layer(middleware::from_fn(same_origin))
        .with_state(state)
}

#[derive(Serialize)]
struct Endpoint {
    method: &'static str,
    path: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    params: Option<&'static str>,
    description: &'static str,
}

const fn endpoint(
    method: &'static str,
    path: &'static str,
    params: Option<&'static str>,
    description: &'static str,
) -> Endpoint {
    Endpoint {
        method,
        path,
        params,
        description,
    }
}

const TIMEOUT: Option<&str> = Some("?timeout=N");

/// Every API route, as `GET /api` lists it.
const ENDPOINTS: &[Endpoint] = &[
    endpoint("GET", "/api", None, "This interface description."),
    endpoint(
        "GET",
        "/api/status",
        None,
        "Last observed target and service health with reasons.",
    ),
    endpoint(
        "GET",
        "/api/service/:name",
        None,
        "Service detail: probes, errors, log matches, deps.",
    ),
    endpoint(
        "GET",
        "/api/target/:name",
        None,
        "Target detail: root causes, service states.",
    ),
    endpoint(
        "GET",
        "/api/graph",
        None,
        "Full topology with probe-level detail (for UI).",
    ),
    endpoint(
        "POST",
        "/api/converge/target/:name",
        TIMEOUT,
        "Start required stopped services once and wait for fresh target readiness.",
    ),
    endpoint(
        "POST",
        "/api/start/service/:name",
        TIMEOUT,
        "Start a service and wait for probes.",
    ),
    endpoint(
        "POST",
        "/api/stop/service/:name",
        None,
        "Stop a service and propagate state.",
    ),
    endpoint(
        "POST",
        "/api/restart/service/:name",
        TIMEOUT,
        "Stop then start a service.",
    ),
    endpoint(
        "POST",
        "/api/reprobe/service/:name",
        TIMEOUT,
        "Re-check probes on a running service.",
    ),
    endpoint(
        "POST",
        "/api/reprobe/target/:name",
        TIMEOUT,
        "Check the target's required probes and health dependencies without starting services.",
    ),
    endpoint(
        "POST",
        "/api/reprobe/all",
        TIMEOUT,
        "Check all running services and their health dependencies.",
    ),
    endpoint(
        "POST",
        "/api/message",
        None,
        "Post {\"text\": ...}, at most 4096 bytes, to the live event stream.",
    ),
    endpoint(
        "WS",
        "/api/ws",
        None,
        "Live events: a snapshot with recent event history, then each event.",
    ),
    endpoint(
        "WS",
        "/api/watch/target/:name",
        Some("?timeout=N&expect=service.probe&contains=literal"),
        "Watch a ready target during a test. Wait for armed, run the test, then send finish. Optional expect emits matched on fresh evidence.",
    ),
];

#[derive(Serialize)]
struct Discovery<'a> {
    name: &'static str,
    endpoints: &'static [Endpoint],
    services: Vec<&'a str>,
    targets: Vec<&'a str>,
    concurrency: &'static str,
}

async fn api_discovery(State(state): State<Arc<AppState>>) -> Response {
    Json(Discovery {
        name: "gantry",
        endpoints: ENDPOINTS,
        services: state.config.services.keys().map(String::as_str).collect(),
        targets: state.config.targets.keys().map(String::as_str).collect(),
        concurrency: "One write operation at a time. Returns 409 Conflict if busy.",
    })
    .into_response()
}

/// Concise health summary for AI callers. No probe detail — just service/target
/// states with human-readable reasons.
async fn get_status(State(state): State<Arc<AppState>>) -> Response {
    Json(View::read(&state).await.status()).into_response()
}

/// Single endpoint for topology + live state. Includes config details (probe_type,
/// container) and runtime state (service/probe/target states) so AI agents need one call.
async fn get_graph(State(state): State<Arc<AppState>>) -> Response {
    Json(View::read(&state).await.graph()).into_response()
}

/// Per-service detail: state, reason, probes with errors/logs/deps.
async fn get_service(
    State(state): State<Arc<AppState>>,
    Path(name): Path<String>,
) -> Result<Response, ApiError> {
    let view = View::read(&state).await;
    let detail = view
        .service(&name)
        .ok_or_else(|| GantryError::NotFound(format!("service '{name}' not found")))?;
    Ok(Json(detail).into_response())
}

/// Per-target detail: state, root causes, service states.
async fn get_target(
    State(state): State<Arc<AppState>>,
    Path(name): Path<String>,
) -> Result<Response, ApiError> {
    let view = View::read(&state).await;
    let detail = view
        .target(&name)
        .ok_or_else(|| GantryError::NotFound(format!("target '{name}' not found")))?;
    Ok(Json(detail).into_response())
}

/// The control operations. Each holds the operation lock while it runs.
#[derive(Clone, Copy)]
enum Op {
    Converge,
    Start,
    Stop,
    Restart,
    ReprobeService,
    ReprobeTarget,
    ReprobeAll,
}

#[derive(Deserialize)]
struct OpQuery {
    #[serde(default = "default_timeout")]
    timeout: u64,
}

impl Op {
    fn route(self) -> MethodRouter<Arc<AppState>> {
        post(
            move |State(state): State<Arc<AppState>>,
                  name: Option<Path<String>>,
                  query: Result<Query<OpQuery>, QueryRejection>| async move {
                let name = name.map(|Path(name)| name).unwrap_or_default();
                self.run(&state, &name, query).await.map(Json)
            },
        )
    }

    /// Validate the request, then take the lock: a bad request is reported
    /// as such even while another operation runs.
    async fn run(
        self,
        state: &Arc<AppState>,
        name: &str,
        query: Result<Query<OpQuery>, QueryRejection>,
    ) -> crate::error::Result<OpResponse> {
        let Query(query) = query.map_err(|e| GantryError::Validation(e.body_text()))?;
        if query.timeout == 0 {
            return Err(GantryError::Validation("timeout must be positive".into()));
        }
        let timeout = Duration::from_secs(query.timeout);
        self.check_scope(&state.config, name)?;
        let guard = state.op_lock.try_acquire(&self.label(name))?;
        // The operation runs in its own task, bounded by its timeout. A client
        // that disconnects must not cancel it half-way: that would skip its
        // completion event and leave its probes marked as being checked.
        let state = Arc::clone(state);
        let name = name.to_owned();
        tokio::spawn(async move {
            let _guard = guard;
            self.execute(&state, &name, timeout).await
        })
        .await
        .map_err(|e| GantryError::Operation(format!("operation task failed: {e}")))?
    }

    async fn execute(
        self,
        state: &Arc<AppState>,
        name: &str,
        timeout: Duration,
    ) -> crate::error::Result<OpResponse> {
        match self {
            Op::Converge => crate::ops::converge::converge(state, name, timeout).await,
            Op::Start => crate::ops::start::start(state, name, timeout).await,
            Op::Stop => crate::ops::stop::stop(state, name).await,
            Op::Restart => crate::ops::restart::restart(state, name, timeout).await,
            Op::ReprobeService => crate::ops::reprobe::reprobe_service(state, name, timeout).await,
            Op::ReprobeTarget => crate::ops::reprobe::reprobe_target(state, name, timeout).await,
            Op::ReprobeAll => crate::ops::reprobe::reprobe_all(state, timeout).await,
        }
    }

    fn check_scope(self, config: &GantryConfig, name: &str) -> crate::error::Result<()> {
        let (kind, known) = match self {
            Op::ReprobeAll => return Ok(()),
            Op::Converge | Op::ReprobeTarget => ("target", config.targets.contains_key(name)),
            _ => ("service", config.services.contains_key(name)),
        };
        if known {
            Ok(())
        } else {
            Err(GantryError::NotFound(format!("{kind} '{name}' not found")))
        }
    }

    /// The `current_op` reported while this operation holds the lock.
    fn label(self, name: &str) -> String {
        let verb = match self {
            Op::ReprobeAll => return "reprobe all".into(),
            Op::Converge => "converge",
            Op::Start => "start",
            Op::Stop => "stop",
            Op::Restart => "restart",
            Op::ReprobeService | Op::ReprobeTarget => "reprobe",
        };
        format!("{verb} {name}")
    }
}

/// The longest message accepted, in bytes. The event history retains
/// messages, so their size bounds its memory.
const MESSAGE_LIMIT: usize = 4096;

async fn post_message(
    State(state): State<Arc<AppState>>,
    Json(body): Json<serde_json::Value>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let text = body.get("text").and_then(|v| v.as_str()).unwrap_or("");
    if text.len() > MESSAGE_LIMIT {
        return Err(GantryError::Validation(format!(
            "text is {} bytes; the limit is {MESSAGE_LIMIT}",
            text.len()
        ))
        .into());
    }
    state.events.emit(crate::events::Event::message(text));
    Ok(Json(serde_json::json!({"ok": true})))
}

async fn serve_ui() -> Html<&'static str> {
    Html(include_str!("../../ui/index.html"))
}

type Asset = (
    [(axum::http::header::HeaderName, &'static str); 1],
    &'static str,
);

fn asset(content_type: &'static str, body: &'static str) -> Asset {
    ([(axum::http::header::CONTENT_TYPE, content_type)], body)
}

async fn serve_css() -> Asset {
    asset("text/css", include_str!("../../ui/app.css"))
}

async fn serve_js() -> Asset {
    asset("application/javascript", include_str!("../../ui/app.js"))
}

async fn serve_elk() -> Asset {
    asset(
        "application/javascript",
        include_str!("../../ui/elk.bundled.js"),
    )
}
