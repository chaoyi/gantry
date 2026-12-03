//! Test support: configs and runtime state built the way gantry builds them,
//! an engine attached to the scripted container runtime and run the way
//! `main` runs it, and helpers for observing it.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::broadcast;

use crate::api::AppState;
use crate::config::GantryConfig;
use crate::docker::DockerClient;
use crate::docker::fake::FakeRuntime;
use crate::events::Event;
use crate::graph::DependencyGraph;
use crate::model::{ProbeFailure, ProbeRef, ProbeState, RedReason, RuntimeState, ServiceState};

/// Parse a test config the way gantry.yaml is loaded.
pub fn config(yaml: &str) -> GantryConfig {
    GantryConfig::parse(yaml).unwrap()
}

/// app starts after db is ready, and app's health depends on db's:
/// db.port → db.ready → app.http → app.ready (generated).
pub const DB_APP: &str = r#"
services:
  db:
    container: db
    probes:
      port: {probe: {type: tcp, port: 5432, timeout: 5s}}
      ready:
        probe: {type: log, success: ready, timeout: 5s}
        depends_on: [db.port]
  app:
    container: app
    start_after: [db.ready]
    probes:
      http:
        probe: {type: tcp, port: 8080, timeout: 5s}
        depends_on: [db.ready]
targets:
  app: {probes: [app.ready]}
"#;

/// A config's dependency graph and initial runtime state, for tests of
/// state transitions that need no engine.
pub fn runtime(yaml: &str) -> (DependencyGraph, RuntimeState) {
    let config = config(yaml);
    let graph = DependencyGraph::build(&config).unwrap();
    let runtime = RuntimeState::from_config(&config, &graph);
    (graph, runtime)
}

/// The same with every service running and every probe green.
pub fn green(yaml: &str) -> (DependencyGraph, RuntimeState) {
    let (graph, mut runtime) = runtime(yaml);
    runtime.all_green();
    (graph, runtime)
}

/// An engine over `yaml` whose container runtime refuses every call, for
/// operations that only change state.
pub fn app_state(yaml: &str) -> Arc<AppState> {
    AppState::new(config(yaml), DockerClient::dummy()).unwrap()
}

/// Probe states by `service.probe` key, for arranging and asserting.
impl RuntimeState {
    pub fn probe(&self, key: &str) -> &ProbeState {
        let pr = ProbeRef::parse(key).unwrap();
        &self.services[&pr.service].probes[&pr.probe].state
    }

    pub fn set(&mut self, key: &str, state: ProbeState) {
        let pr = ProbeRef::parse(key).unwrap();
        self.services[&pr.service].probes[&pr.probe].state = state;
    }

    /// Mark every service running without changing its probes.
    pub fn all_running(&mut self) {
        for svc in self.services.values_mut() {
            svc.state = ServiceState::Running;
        }
    }

    /// Mark every service running and every probe green.
    pub fn all_green(&mut self) {
        self.all_running();
        for svc in self.services.values_mut() {
            for probe in svc.probes.values_mut() {
                probe.state = ProbeState::Green;
            }
        }
    }

    /// Activate every target, as converging each would.
    pub fn activate_targets(&mut self) {
        for target in self.targets.values_mut() {
            target.activated = true;
        }
    }
}

/// A probe whose own check failed.
pub fn failed(error: &str) -> ProbeState {
    ProbeState::Red(RedReason::ProbeFailed(ProbeFailure {
        error: error.into(),
        duration_ms: 1,
    }))
}

/// A probe blocked by its red dependency `key`.
pub fn dep_red(key: &str) -> ProbeState {
    ProbeState::Red(RedReason::DepRed {
        dep: ProbeRef::parse(key).unwrap(),
    })
}

/// How long a scenario waits for something that should happen promptly.
const PATIENCE: Duration = Duration::from_secs(2);

/// An engine over a fake runtime, attached and watching runtime events.
pub struct Scenario {
    pub state: Arc<AppState>,
    pub docker: FakeRuntime,
    events: broadcast::Receiver<Event>,
    watcher: tokio::task::JoinHandle<()>,
}

impl Scenario {
    /// Create every configured container, let `setup` script and start
    /// some of them, then attach and watch events as `main` does.
    pub async fn new(yaml: &str, setup: impl FnOnce(&FakeRuntime)) -> Self {
        let config = config(yaml);
        let docker = FakeRuntime::new();
        for service in config.services.values() {
            docker.create(&service.container);
        }
        setup(&docker);
        let state = AppState::new(config, docker.client()).unwrap();
        let events = state.events.subscribe();
        let since = chrono::Utc::now().timestamp();
        state.attach().await;
        let watcher = tokio::spawn(crate::watcher::watch_docker_events(state.clone(), since));
        Self {
            state,
            docker,
            events,
            watcher,
        }
    }

    /// Events emitted since the previous call.
    pub fn events(&mut self) -> Vec<Event> {
        std::iter::from_fn(|| match self.events.try_recv() {
            Ok(event) => Some(event),
            Err(broadcast::error::TryRecvError::Empty) => None,
            Err(error) => panic!("event stream: {error}"),
        })
        .collect()
    }

    /// Operation events since the previous call, as `start <op> <name>` and
    /// `complete <op> <name> <result>`.
    pub fn ops(&mut self) -> Vec<String> {
        self.events()
            .into_iter()
            .filter_map(|event| match event {
                Event::OpStart {
                    op,
                    target_or_service,
                    ..
                } => Some(format!("start {op} {target_or_service}")),
                Event::OpComplete {
                    op,
                    target_or_service,
                    result,
                    ..
                } => Some(format!("complete {op} {target_or_service} {result}")),
                _ => None,
            })
            .collect()
    }

    /// Wait until the engine's state satisfies `done`.
    pub async fn until(&self, what: &str, done: impl Fn(&RuntimeState) -> bool) {
        let waiting = async {
            while !done(&*self.state.runtime.read().await) {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        };
        tokio::time::timeout(PATIENCE, waiting)
            .await
            .unwrap_or_else(|_| panic!("timed out waiting for {what}"));
    }

    /// Serve the HTTP API on a free local port.
    pub async fn serve(&self) -> SocketAddr {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let router = crate::api::routes::router(self.state.clone());
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        address
    }
}

impl Drop for Scenario {
    fn drop(&mut self) {
        self.watcher.abort();
    }
}

/// Wait until `done` holds, for conditions outside the engine's state.
pub async fn eventually(what: &str, done: impl Fn() -> bool) {
    let waiting = async {
        while !done() {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    };
    tokio::time::timeout(PATIENCE, waiting)
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for {what}"));
}

/// A local port that accepts TCP connections while the listener lives.
pub async fn open_port() -> (tokio::net::TcpListener, u16) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    (listener, port)
}
