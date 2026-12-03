//! Router-level tests. The dummy Docker client panics if called, so every
//! request here stops before an operation reaches Docker.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use serde_json::{Value, json};
use tower::ServiceExt;

use super::AppState;
use super::routes::router;
use crate::config::GantryConfig;
use crate::docker::DockerClient;
use crate::events::Event;
use crate::model::{ProbeFailure, ProbeRef, ProbeState, RedReason, ServiceState};

const CONFIG: &str = r#"
services:
  db:
    container: test-db
    probes:
      port:
        probe: { type: tcp, port: 5432, timeout: 5s }
  app:
    container: test-app
    start_after: [db.port]
    probes:
      http:
        probe: { type: tcp, port: 8080, timeout: 5s }
        depends_on: [db.port]
targets:
  all:
    probes: [app.ready]
"#;

const BUSY: &str = "converge all";

fn app_state() -> Arc<AppState> {
    AppState::new(GantryConfig::parse(CONFIG).unwrap(), DockerClient::dummy()).unwrap()
}

fn get(uri: &str) -> Request<Body> {
    Request::get(uri).body(Body::empty()).unwrap()
}

fn post(uri: &str) -> Request<Body> {
    Request::post(uri).body(Body::empty()).unwrap()
}

fn with_header(mut request: Request<Body>, name: &'static str, value: &str) -> Request<Body> {
    request.headers_mut().insert(name, value.parse().unwrap());
    request
}

/// Status and JSON body; every response under test must be JSON.
async fn send(state: &Arc<AppState>, request: Request<Body>) -> (StatusCode, Value) {
    let response = router(state.clone()).oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let body = serde_json::from_slice(&bytes).unwrap_or_else(|e| {
        panic!(
            "{status} body is not JSON ({e}): {}",
            String::from_utf8_lossy(&bytes)
        )
    });
    (status, body)
}

fn keys(value: &Value) -> Vec<&str> {
    let mut keys: Vec<_> = value
        .as_object()
        .unwrap_or_else(|| panic!("not an object: {value}"))
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    keys
}

fn error_of(body: &Value) -> &str {
    body["error"]
        .as_str()
        .unwrap_or_else(|| panic!("no error in {body}"))
}

async fn activate_targets(state: &AppState) {
    for target in state.runtime.write().await.targets.values_mut() {
        target.activated = true;
    }
}

async fn all_green(state: &AppState) {
    let mut runtime = state.runtime.write().await;
    for svc in runtime.services.values_mut() {
        svc.state = ServiceState::Running;
        for probe in svc.probes.values_mut() {
            probe.state = ProbeState::Green;
        }
    }
    for target in runtime.targets.values_mut() {
        target.activated = true;
    }
}

// ── Discovery ─────────────────────────────────────────────────────────

#[tokio::test]
async fn discovery_lists_every_route() {
    let state = app_state();
    let (status, body) = send(&state, get("/api")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        keys(&body),
        ["concurrency", "endpoints", "name", "services", "targets"]
    );
    assert_eq!(body["services"], json!(["db", "app"]));
    assert_eq!(body["targets"], json!(["all"]));
    let routes: Vec<String> = body["endpoints"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| {
            format!(
                "{} {}",
                e["method"].as_str().unwrap(),
                e["path"].as_str().unwrap()
            )
        })
        .collect();
    assert_eq!(
        routes,
        [
            "GET /api",
            "GET /api/status",
            "GET /api/service/:name",
            "GET /api/target/:name",
            "GET /api/graph",
            "POST /api/converge/target/:name",
            "POST /api/start/service/:name",
            "POST /api/stop/service/:name",
            "POST /api/restart/service/:name",
            "POST /api/reprobe/service/:name",
            "POST /api/reprobe/target/:name",
            "POST /api/reprobe/all",
            "POST /api/message",
            "WS /api/ws",
            "WS /api/watch/target/:name",
        ]
    );
}

#[tokio::test]
async fn every_listed_endpoint_is_routed() {
    let state = app_state();
    // Operations answer 409 without reaching Docker.
    let _busy = state.op_lock.try_acquire(BUSY).unwrap();
    let (_, body) = send(&state, get("/api")).await;
    for endpoint in body["endpoints"].as_array().unwrap() {
        let path = endpoint["path"].as_str().unwrap();
        let name = if path.contains("/target/") {
            "all"
        } else {
            "db"
        };
        let uri = path.replace(":name", name);
        let request = match endpoint["method"].as_str().unwrap() {
            "POST" => with_header(
                Request::post(&uri)
                    .body(Body::from(r#"{"text":"hello"}"#))
                    .unwrap(),
                "content-type",
                "application/json",
            ),
            _ => get(&uri),
        };
        let (status, _) = send(&state, request).await;
        assert!(
            status != StatusCode::NOT_FOUND && status != StatusCode::METHOD_NOT_ALLOWED,
            "{path} answered {status}"
        );
    }
}

// ── Status and graph ──────────────────────────────────────────────────

#[tokio::test]
async fn status_treats_unneeded_services_and_inactive_targets_as_healthy() {
    let state = app_state();
    let (status, body) = send(&state, get("/api/status")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body,
        json!({
            "healthy": true,
            "services": {"db": {"state": "stopped"}, "app": {"state": "stopped"}},
            "targets": {"all": {"state": "inactive"}},
            "current_op": null,
        })
    );
    let (_, graph) = send(&state, get("/api/graph")).await;
    assert_eq!(graph["status"], "healthy");
}

#[tokio::test]
async fn status_is_unhealthy_while_a_needed_service_is_down() {
    let state = app_state();
    activate_targets(&state).await;
    let (_, body) = send(&state, get("/api/status")).await;
    assert_eq!(body["healthy"], false);
    assert_eq!(
        keys(&body),
        ["current_op", "healthy", "services", "targets"]
    );
    assert_eq!(
        body["services"]["db"],
        json!({"state": "red", "reason": "stopped"})
    );
    assert_eq!(body["targets"]["all"]["state"], "red");
    assert!(body["targets"]["all"]["reason"].is_string());
    let (_, graph) = send(&state, get("/api/graph")).await;
    assert_eq!(graph["status"], "degraded");
}

#[tokio::test]
async fn a_crashed_service_is_unhealthy_without_any_target() {
    let state = app_state();
    state.runtime.write().await.services["db"].state = ServiceState::Crashed;
    let (_, body) = send(&state, get("/api/status")).await;
    assert_eq!(body["healthy"], false);
    assert_eq!(
        body["services"]["db"],
        json!({"state": "red", "reason": "crashed"})
    );
    assert_eq!(body["targets"]["all"], json!({"state": "inactive"}));
}

#[tokio::test]
async fn status_is_healthy_when_everything_is_green() {
    let state = app_state();
    all_green(&state).await;
    let (_, body) = send(&state, get("/api/status")).await;
    assert_eq!(
        body,
        json!({
            "healthy": true,
            "services": {"db": {"state": "green"}, "app": {"state": "green"}},
            "targets": {"all": {"state": "green"}},
            "current_op": null,
        })
    );
}

#[tokio::test]
async fn graph_lists_topology_and_state() {
    let state = app_state();
    all_green(&state).await;
    let (status, body) = send(&state, get("/api/graph")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        keys(&body),
        ["current_op", "services", "status", "summary", "targets"]
    );
    assert_eq!(body["status"], "healthy");
    assert_eq!(body["current_op"], Value::Null);
    assert_eq!(
        body["summary"],
        json!({"services_running": 2, "services_total": 2, "targets_total": 1})
    );
    let app = &body["services"][1];
    assert_eq!(
        keys(app),
        [
            "container",
            "name",
            "probes",
            "runtime",
            "start_after",
            "state"
        ]
    );
    assert_eq!(app["name"], "app");
    assert_eq!(app["container"], "test-app");
    assert_eq!(app["runtime"], "running");
    assert_eq!(app["start_after"], json!(["db.port"]));
    assert_eq!(
        app["probes"][0],
        json!({
            "name": "http",
            "state": "green",
            "probe_type": "tcp:8080",
            "readiness": true,
            "depends_on": ["db.port"],
        })
    );
    let all = &body["targets"][0];
    assert_eq!(
        keys(all),
        ["depends_on", "direct_probes", "name", "probes", "state"]
    );
    assert_eq!(all["direct_probes"], json!(["app.ready"]));
    assert!(
        all["probes"]
            .as_array()
            .unwrap()
            .contains(&json!("db.port"))
    );
}

#[tokio::test]
async fn graph_reports_reasons_and_runtime_detail_when_present() {
    let state = app_state();
    activate_targets(&state).await;
    state.runtime.write().await.services["db"].runtime_detail = Some("container not found".into());
    let (_, body) = send(&state, get("/api/graph")).await;
    let db = &body["services"][0];
    assert_eq!(db["reason"], "stopped");
    assert_eq!(db["runtime_detail"], "container not found");
    assert!(db["probes"][0]["reason"].is_string());
    assert!(body["targets"][0]["reason"].is_string());
}

// ── Detail endpoints ──────────────────────────────────────────────────

#[tokio::test]
async fn service_detail_includes_probe_evidence() {
    let state = app_state();
    {
        let mut runtime = state.runtime.write().await;
        let db = &mut runtime.services["db"];
        db.state = ServiceState::Running;
        let port = &mut db.probes["port"];
        port.state = ProbeState::Red(RedReason::ProbeFailed(ProbeFailure {
            error: "connection refused".into(),
            duration_ms: 12,
        }));
        port.last_error = Some("connection refused".into());
        port.last_probe_ms = Some(12);
        let app = &mut runtime.services["app"];
        app.state = ServiceState::Running;
        app.probes["http"].state = ProbeState::Red(RedReason::DepRed {
            dep: ProbeRef::new("db", "port"),
        });
    }
    let (status, db) = send(&state, get("/api/service/db")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        keys(&db),
        [
            "container",
            "name",
            "probes",
            "reason",
            "runtime",
            "start_after",
            "state"
        ]
    );
    assert_eq!(db["name"], "db");
    assert_eq!(db["state"], "red");
    let port = &db["probes"]["port"];
    assert_eq!(
        keys(port),
        [
            "depends_on",
            "error",
            "probe_ms",
            "probe_type",
            "readiness",
            "reason",
            "state"
        ]
    );
    assert_eq!(port["error"], "connection refused");
    assert_eq!(port["probe_ms"], 12);
    assert_eq!(port["reason"], "probe failed");

    let (_, app) = send(&state, get("/api/service/app")).await;
    assert_eq!(app["probes"]["http"]["blocked_by"], "db.port");
}

#[tokio::test]
async fn target_detail_names_root_causes() {
    let state = app_state();
    let (status, body) = send(&state, get("/api/target/all")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(keys(&body), ["depends_on", "name", "services", "state"]);
    assert_eq!(body["state"], "inactive");
    assert_eq!(
        body["services"],
        json!({"app": {"state": "stopped"}, "db": {"state": "stopped"}})
    );

    activate_targets(&state).await;
    let (_, body) = send(&state, get("/api/target/all")).await;
    assert_eq!(body["state"], "red");
    assert!(!body["reasons"].as_array().unwrap().is_empty());
    assert_eq!(
        body["services"]["db"],
        json!({"state": "red", "reason": "stopped"})
    );
}

#[tokio::test]
async fn unknown_detail_is_a_json_404() {
    let state = app_state();
    for uri in ["/api/service/nope", "/api/target/nope", "/api/target/db"] {
        let (status, body) = send(&state, get(uri)).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{uri}");
        assert_eq!(keys(&body), ["error"], "{uri}");
        assert!(error_of(&body).contains("not found"), "{uri}: {body}");
    }
}

// ── Operations ────────────────────────────────────────────────────────

#[tokio::test]
async fn unknown_operation_scope_is_a_json_404() {
    let state = app_state();
    for uri in [
        "/api/converge/target/nope",
        "/api/converge/target/db",
        "/api/start/service/nope",
        "/api/stop/service/nope",
        "/api/restart/service/all",
        "/api/reprobe/service/nope",
        "/api/reprobe/target/nope",
    ] {
        let (status, body) = send(&state, post(uri)).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{uri}");
        assert_eq!(body["result"], "failed", "{uri}");
        assert!(error_of(&body).contains("not found"), "{uri}: {body}");
    }
}

#[tokio::test]
async fn invalid_timeout_is_a_json_400_even_while_busy() {
    let state = app_state();
    let _busy = state.op_lock.try_acquire(BUSY).unwrap();
    for uri in [
        "/api/converge/target/all?timeout=0",
        "/api/reprobe/all?timeout=0",
        "/api/start/service/db?timeout=abc",
        "/api/restart/service/db?timeout=-1",
    ] {
        let (status, body) = send(&state, post(uri)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{uri}");
        assert_eq!(body["result"], "failed", "{uri}");
        assert!(error_of(&body).contains("timeout"), "{uri}: {body}");
    }
}

#[tokio::test]
async fn busy_operation_lock_is_a_409() {
    let state = app_state();
    let _busy = state.op_lock.try_acquire(BUSY).unwrap();
    for uri in [
        "/api/start/service/db?timeout=5",
        "/api/stop/service/db",
        "/api/reprobe/all",
    ] {
        let (status, body) = send(&state, post(uri)).await;
        assert_eq!(status, StatusCode::CONFLICT, "{uri}");
        assert_eq!(body["result"], "failed");
        assert!(error_of(&body).contains(BUSY), "{uri}: {body}");
    }
    let (_, status) = send(&state, get("/api/status")).await;
    assert_eq!(status["current_op"], BUSY);
}

// ── Origin ────────────────────────────────────────────────────────────

#[tokio::test]
async fn cross_origin_post_is_refused() {
    let state = app_state();
    let request = with_header(
        with_header(post("/api/stop/service/db"), "host", "localhost:9090"),
        "origin",
        "http://evil.example",
    );
    let (status, body) = send(&state, request).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(keys(&body), ["error"]);

    let message = with_header(
        with_header(
            Request::post("/api/message")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"text":"hi"}"#))
                .unwrap(),
            "host",
            "localhost:9090",
        ),
        "origin",
        "null",
    );
    let (status, _) = send(&state, message).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(state.events.subscribe_with_history().0.events.is_empty());
}

#[tokio::test]
async fn same_origin_and_originless_posts_pass() {
    let state = app_state();
    let _busy = state.op_lock.try_acquire(BUSY).unwrap();
    let same = with_header(
        with_header(post("/api/stop/service/db"), "host", "localhost:9090"),
        "origin",
        "http://localhost:9090",
    );
    assert_eq!(send(&state, same).await.0, StatusCode::CONFLICT);
    let originless = with_header(post("/api/stop/service/db"), "host", "localhost:9090");
    assert_eq!(send(&state, originless).await.0, StatusCode::CONFLICT);
}

#[tokio::test]
async fn cross_origin_websocket_is_refused_but_reads_are_not() {
    let state = app_state();
    let upgrade = |uri: &str, origin: &str| {
        Request::get(uri)
            .header("host", "localhost:9090")
            .header("origin", origin)
            .header("connection", "upgrade")
            .header("upgrade", "websocket")
            .header("sec-websocket-version", "13")
            .header("sec-websocket-key", "dGhlIHNhbXBsZSBub25jZQ==")
            .body(Body::empty())
            .unwrap()
    };
    for uri in ["/api/ws", "/api/watch/target/all"] {
        let (status, body) = send(&state, upgrade(uri, "http://evil.example")).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{uri}");
        assert_eq!(keys(&body), ["error"]);
        let (status, _) = send(&state, upgrade(uri, "http://localhost:9090")).await;
        assert_ne!(status, StatusCode::FORBIDDEN, "{uri}");
    }
    let read = with_header(
        with_header(get("/api/status"), "host", "localhost:9090"),
        "origin",
        "http://evil.example",
    );
    assert_eq!(send(&state, read).await.0, StatusCode::OK);
}

// ── Error bodies ──────────────────────────────────────────────────────

#[tokio::test]
async fn framework_errors_have_json_bodies() {
    let state = app_state();
    let cases = [
        (get("/api/nope"), StatusCode::NOT_FOUND),
        (get("/api/stop/service/db"), StatusCode::METHOD_NOT_ALLOWED),
        (
            Request::post("/api/message")
                .header("content-type", "application/json")
                .body(Body::from("{"))
                .unwrap(),
            StatusCode::BAD_REQUEST,
        ),
    ];
    for (request, expected) in cases {
        let uri = request.uri().clone();
        let (status, body) = send(&state, request).await;
        assert_eq!(status, expected, "{uri}");
        assert_eq!(keys(&body), ["error"], "{uri}");
    }
    // Not an upgrade, and a bad query: both rejections become JSON.
    for uri in ["/api/ws", "/api/watch/target/all?timeout=abc"] {
        let (status, body) = send(&state, get(uri)).await;
        assert!(status.is_client_error(), "{uri}: {status}");
        assert_eq!(keys(&body), ["error"], "{uri}");
    }
}

// ── Messages and the WebSocket snapshot ───────────────────────────────

#[tokio::test]
async fn message_is_posted_to_the_event_stream() {
    let state = app_state();
    let request = Request::post("/api/message")
        .header("content-type", "application/json")
        .body(Body::from(r#"{"text":"checkpoint"}"#))
        .unwrap();
    let (status, body) = send(&state, request).await;
    assert_eq!((status, body), (StatusCode::OK, json!({"ok": true})));
    let history = state.events.subscribe_with_history().0.events;
    assert_eq!(history.len(), 1);
    assert_eq!(history[0].category, "message");
    assert_eq!(history[0].summary, "checkpoint");
}

#[tokio::test]
async fn an_oversized_message_is_a_400_and_not_retained() {
    let state = app_state();
    let post = |text: String| {
        Request::post("/api/message")
            .header("content-type", "application/json")
            .body(Body::from(json!({ "text": text }).to_string()))
            .unwrap()
    };
    let (status, _) = send(&state, post("x".repeat(4096))).await;
    assert_eq!(status, StatusCode::OK);
    let (status, body) = send(&state, post("x".repeat(4097))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        error_of(&body),
        "validation error: text is 4097 bytes; the limit is 4096"
    );
    assert_eq!(state.events.subscribe_with_history().0.events.len(), 1);
}

#[tokio::test]
async fn snapshot_carries_state_history_and_current_op() {
    let state = app_state();
    activate_targets(&state).await;
    state.events.emit(Event::message("first"));
    let start = Event::op_start("converge", "all");
    let Event::OpStart { ts: started, .. } = start else {
        unreachable!()
    };
    state.events.emit(start);
    state.events.emit(Event::message("second"));

    let (snapshot, mut live) = super::ws::subscribe(&state).await;
    let body: Value = serde_json::from_str(&snapshot).unwrap();
    assert_eq!(
        keys(&body),
        [
            "current_op",
            "current_op_since",
            "events",
            "services",
            "targets",
            "type"
        ]
    );
    assert_eq!(body["type"], "snapshot");
    // The operation started among the replayed events and has not completed.
    assert_eq!(body["current_op"], BUSY);
    assert_eq!(body["current_op_since"], started);

    let db = &body["services"]["db"];
    assert_eq!(keys(db), ["probes", "reason", "runtime", "state"]);
    assert_eq!(
        (&db["state"], &db["runtime"], &db["reason"]),
        (&json!("red"), &json!("stopped"), &json!("stopped"))
    );
    assert_eq!(
        keys(&db["probes"]["port"]),
        ["readiness", "reason", "state"]
    );
    assert_eq!(keys(&body["targets"]["all"]), ["reason", "state"]);

    let events = body["events"].as_array().unwrap();
    let summaries: Vec<_> = events
        .iter()
        .map(|e| e["summary"].as_str().unwrap())
        .collect();
    assert_eq!(summaries, ["first", "converge [all]", "second"]);
    assert_eq!(
        keys(&events[0]),
        ["category", "data", "entity", "level", "summary", "ts"]
    );

    state
        .events
        .emit(Event::op_complete("converge", "all", "ok", 5));
    assert_eq!(live.try_recv().unwrap().to_ws_event().category, "op");
    assert!(live.try_recv().is_err());
    let (snapshot, _) = super::ws::subscribe(&state).await;
    let body: Value = serde_json::from_str(&snapshot).unwrap();
    assert_eq!(body["current_op"], Value::Null);
}

#[tokio::test]
async fn idle_snapshot_has_null_current_op() {
    let state = app_state();
    state.runtime.write().await.services["db"].runtime_detail = Some("container not found".into());
    let (snapshot, _) = super::ws::subscribe(&state).await;
    let body: Value = serde_json::from_str(&snapshot).unwrap();
    assert_eq!(body["current_op"], Value::Null);
    assert_eq!(body["current_op_since"], Value::Null);
    assert_eq!(body["events"], json!([]));
    assert_eq!(
        body["services"]["db"],
        json!({
            "state": "stopped",
            "runtime": "stopped",
            "runtime_detail": "container not found",
            "probes": {
                "port": {"state": "stopped", "readiness": true, "reason": "stopped"},
                "ready": {"state": "stopped", "readiness": true, "reason": "stopped"},
            },
        })
    );
}

/// A real server and handshake: the origin and error layers must leave a
/// same-origin upgrade intact, and the first frame is the snapshot.
#[tokio::test]
async fn websocket_snapshot_arrives_through_a_served_upgrade() {
    use std::future::IntoFuture;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let state = app_state();
    state.events.emit(Event::message("before connect"));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(axum::serve(listener, router(state.clone())).into_future());

    let snapshot = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        let handshake = format!(
            "GET /api/ws HTTP/1.1\r\nHost: {addr}\r\nOrigin: http://{addr}\r\n\
             Connection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\n\
             Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n"
        );
        stream.write_all(handshake.as_bytes()).await.unwrap();
        let mut head = Vec::new();
        while !head.ends_with(b"\r\n\r\n") {
            head.push(stream.read_u8().await.unwrap());
        }
        let head = String::from_utf8(head).unwrap();
        assert!(head.starts_with("HTTP/1.1 101"), "{head}");
        // One unmasked text frame from the server.
        assert_eq!(stream.read_u8().await.unwrap(), 0x81);
        let len = match stream.read_u8().await.unwrap() {
            126 => usize::from(stream.read_u16().await.unwrap()),
            127 => usize::try_from(stream.read_u64().await.unwrap()).unwrap(),
            len => usize::from(len),
        };
        let mut payload = vec![0; len];
        stream.read_exact(&mut payload).await.unwrap();
        serde_json::from_slice::<Value>(&payload).unwrap()
    })
    .await
    .expect("snapshot within 5s");
    server.abort();

    assert_eq!(snapshot["type"], "snapshot");
    assert_eq!(snapshot["events"][0]["summary"], "before connect");
    assert_eq!(snapshot["services"]["db"]["state"], "stopped");
}
