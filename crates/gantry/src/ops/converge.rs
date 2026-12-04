//! One request state machine serves converge, start and reprobe. A request
//! inspects its services at entry (`entry`), dispatches starts and checks as
//! their gates pass (`dispatch`), validates Docker runs as events arrive
//! (`run` below), and builds the reply from one health snapshot (`verdict`).

mod dispatch;
mod entry;
#[cfg(test)]
mod tests;
mod verdict;

use std::collections::HashSet;
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures::future::BoxFuture;
use futures::stream::FuturesUnordered;
use futures::{FutureExt, StreamExt};
use indexmap::{IndexMap, IndexSet};
use tokio::task::JoinSet;
use tokio::time::{Instant as Deadline, timeout_at};

use crate::api::AppState;
use crate::docker::ContainerRun;
use crate::error::{GantryError, Result};
use crate::events::Event;
use crate::model::{
    PendingReason, ProbeDisplayState, ProbeRef, ProbeState, RuntimeState, ServiceRuntime,
    ServiceState,
};
use crate::ops::{OpActions, OpResponse, ProbeStatus};
use crate::probe::{ProbeOutcome, ProbeResult};
use crate::watcher::refresh_service;

pub async fn converge(state: &Arc<AppState>, name: &str, timeout: Duration) -> Result<OpResponse> {
    operate(state, Scope::Target(name), Mode::Start, timeout).await
}

#[derive(Clone, Copy)]
pub(super) enum Scope<'a> {
    Target(&'a str),
    Service(&'a str),
    Running,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Mode {
    Start,
    Check,
}

type Observation = (ServiceState, Option<ContainerRun>, u64);

enum Service {
    Inspect,
    WaitingToStart {
        generation: u64,
        container_id: String,
    },
    Starting {
        generation: u64,
        container_id: String,
        acknowledged: bool,
        issued_at: chrono::DateTime<chrono::Utc>,
    },
    Running {
        generation: u64,
        run: ContainerRun,
    },
    NotRunning(ServiceState),
    Unavailable(String),
    Released,
}

#[derive(PartialEq, Eq)]
enum Check {
    Waiting,
    Checking(u64),
    Passed,
    Failed(String),
    Released,
}

enum Completion {
    Started(String, Result<()>),
    InspectedStart(String, Result<Observation>),
    /// A check dispatched for this generation of its service.
    Checked(ProbeRef, u64, Result<ProbeOutcome>),
}

type Tasks = Vec<BoxFuture<'static, Completion>>;

struct Request<'a> {
    state: &'a Arc<AppState>,
    scope: Scope<'a>,
    mode: Mode,
    deadline: Deadline,
    services: IndexMap<String, Service>,
    checks: IndexMap<ProbeRef, Check>,
    health: IndexSet<ProbeRef>,
    verifying: IndexSet<String>,
    actions: OpActions,
    statuses: IndexMap<String, ProbeStatus>,
}

/// Validate a request and run it as one reported operation.
pub(super) async fn operate(
    state: &Arc<AppState>,
    scope: Scope<'_>,
    mode: Mode,
    timeout: Duration,
) -> Result<OpResponse> {
    let deadline = super::deadline_after(timeout)?;
    let name = match scope {
        Scope::Target(name) if !state.config.targets.contains_key(name) => {
            return Err(GantryError::NotFound(format!("target '{name}' not found")));
        }
        Scope::Service(name) if !state.config.services.contains_key(name) => {
            return Err(GantryError::NotFound(format!("service '{name}' not found")));
        }
        Scope::Target(name) | Scope::Service(name) => name,
        Scope::Running => "all",
    };
    let operation = match (mode, scope) {
        (Mode::Start, Scope::Target(_)) => "converge",
        (Mode::Start, _) => "start",
        (Mode::Check, _) => "reprobe",
    };
    let request = async { Ok(run_request(state, scope, mode, deadline).await) };
    super::report(state, operation, name, request).await
}

/// Run a validated request without reporting it as an operation.
pub(super) async fn run_request(
    state: &Arc<AppState>,
    scope: Scope<'_>,
    mode: Mode,
    deadline: Deadline,
) -> OpResponse {
    let start = Instant::now();
    let admitted = chrono::Utc::now();
    let mut request = Request::new(state, scope, mode, deadline);
    match scope {
        Scope::Target(target) => {
            let mut runtime = state.runtime.write().await;
            super::activate_target_transitive(&mut runtime.targets, target);
            request.add_health_checks(runtime.targets[target].transitive_probes.clone());
        }
        Scope::Service(service) => request.select_service(service),
        Scope::Running => {
            request.services.extend(
                state
                    .config
                    .services
                    .keys()
                    .map(|name| (name.clone(), Service::Inspect)),
            );
        }
    }
    let mut running = JoinSet::new();
    let result = timeout_at(deadline, request.run(&mut running, admitted)).await;
    // Await cancellation before the operation lock is released. No job can
    // publish a result or begin another Docker action after the reply.
    running.shutdown().await;
    let expired = result.is_err();
    let error = match result {
        Ok(result) => result.err(),
        Err(_) => Some("request timeout".into()),
    };
    request.finish(start, error, expired).await
}

impl<'a> Request<'a> {
    fn new(state: &'a Arc<AppState>, scope: Scope<'a>, mode: Mode, deadline: Deadline) -> Self {
        Self {
            state,
            scope,
            mode,
            deadline,
            services: IndexMap::new(),
            checks: IndexMap::new(),
            health: IndexSet::new(),
            verifying: IndexSet::new(),
            actions: OpActions::default(),
            statuses: IndexMap::new(),
        }
    }

    fn select_service(&mut self, name: &str) {
        self.services.insert(name.into(), Service::Inspect);
        let roots = self.readiness_probes(name);
        self.health.extend(self.state.graph.health_closure(roots));
        if self.mode == Mode::Check {
            self.activate_service_health();
        }
    }

    /// Explicit start controls this one container. Check its ongoing health
    /// dependencies after it starts; only its start_after gates can veto launch.
    fn activate_service_health(&mut self) {
        for pr in &self.health {
            self.services
                .entry(pr.service.clone())
                .or_insert(Service::Inspect);
            self.checks.entry(pr.clone()).or_insert(Check::Waiting);
        }
    }

    fn add_checks(&mut self, roots: Vec<ProbeRef>) -> Vec<ProbeRef> {
        let closure = self.state.graph.health_closure(roots);
        for pr in &closure {
            self.services
                .entry(pr.service.clone())
                .or_insert(Service::Inspect);
            self.checks.entry(pr.clone()).or_insert(Check::Waiting);
        }
        closure
    }

    fn add_health_checks(&mut self, roots: Vec<ProbeRef>) {
        let closure = self.add_checks(roots);
        self.health.extend(closure);
    }

    fn readiness_probes(&self, name: &str) -> Vec<ProbeRef> {
        self.state.config.services[name]
            .probes
            .iter()
            .filter(|(_, entry)| entry.readiness)
            .map(|(probe, _)| ProbeRef::new(name, probe))
            .collect()
    }

    fn start_gates(&self, name: &str) -> Vec<ProbeRef> {
        let gates = &self.state.config.services[name].start_after;
        gates
            .iter()
            .map(|key| ProbeRef::parse(key).unwrap())
            .collect()
    }

    fn may_start(&self, name: &str) -> bool {
        self.mode == Mode::Start
            && match self.scope {
                Scope::Target(_) => true,
                Scope::Service(requested) => requested == name,
                Scope::Running => false,
            }
    }

    async fn run(
        &mut self,
        running: &mut JoinSet<Completion>,
        admitted: chrono::DateTime<chrono::Utc>,
    ) -> std::result::Result<(), String> {
        let mut events = self.state.events.subscribe();
        let mut tasks = Tasks::new();
        loop {
            if self
                .services
                .values()
                .any(|svc| matches!(svc, Service::Inspect))
            {
                self.prepare(admitted).await;
                if let Some(reason) = self.unavailable_reason() {
                    return Err(reason);
                }
                super::emit_svc_display_states(self.state).await;
            }
            self.validate_runs().await?;
            self.dispatch(&mut tasks).await;
            for task in tasks.drain(..) {
                running.spawn(task);
            }
            if running.is_empty() {
                break;
            }
            // Each I/O job runs independently: it may be reconciling state
            // while the coordinator takes a lock to dispatch another check.
            // The watcher can observe a death while a slow probe is in flight.
            // Waking on runtime events lets us return that failure immediately.
            tokio::select! {
                Some(item) = running.join_next() => self.complete(
                    item.map_err(|e| format!("operation task failed: {e}"))?, &mut tasks
                ).await?,
                _ = async {
                    loop {
                        if matches!(events.recv().await, Ok(Event::ServiceState { .. }) | Err(_)) {
                            break;
                        }
                    }
                } => {}
            }
        }

        if self
            .checks
            .values()
            .any(|check| !matches!(check, Check::Passed | Check::Released))
            || self
                .services
                .values()
                .any(|svc| !matches!(svc, Service::Running { .. } | Service::Released))
        {
            return Err("required checks did not pass".into());
        }

        // Reconcile with Docker before returning a fresh success, even if the
        // event watcher missed a replacement after an earlier successful check.
        self.verifying.extend(
            self.services
                .iter()
                .filter(|(_, svc)| !matches!(svc, Service::Released))
                .map(|(name, _)| name.clone()),
        );
        {
            let state = self.state;
            let mut inspections = FuturesUnordered::new();
            for name in self.verifying.iter().cloned() {
                inspections.push(async move {
                    let result = refresh_service(state, &name).await;
                    (name, result)
                });
            }
            while let Some((name, result)) = inspections.next().await {
                if let Err(e) = result {
                    let reason = format!("failed to verify service {name}: {e}");
                    self.services
                        .insert(name, Service::Unavailable(reason.clone()));
                    return Err(reason);
                }
                self.verifying.shift_remove(&name);
            }
        }
        self.validate_runs().await
    }

    fn unavailable_reason(&self) -> Option<String> {
        self.services.iter().find_map(|(name, svc)| match svc {
            Service::NotRunning(status) => Some(format!("service {name} is {status}")),
            Service::Unavailable(reason) => Some(reason.clone()),
            _ => None,
        })
    }

    async fn validate_runs(&mut self) -> std::result::Result<(), String> {
        let state = self.state;
        let runtime = state.runtime.read().await;
        let current = &runtime.services;
        let mut admitted_start = false;
        for (name, stage) in &mut self.services {
            if let Service::Starting {
                generation,
                container_id,
                acknowledged,
                issued_at,
            } = stage
                && !*acknowledged
            {
                let svc = &current[name];
                if confirms_start(svc, *generation, container_id, *issued_at) {
                    // The event watcher can see the start before Docker's reply.
                    *acknowledged = true;
                    admitted_start = true;
                }
            }
        }
        if admitted_start {
            self.release_start_gates();
        }
        for (name, expected) in &mut self.services {
            let svc = &current[name];
            if expected.run_changed(svc) {
                let reason = changed_run(name, svc);
                *expected = Service::Unavailable(reason.clone());
                return Err(reason);
            }
        }
        Ok(())
    }
}

impl Service {
    /// The service's observed run is no longer the one this stage expects.
    fn run_changed(&self, svc: &ServiceRuntime) -> bool {
        match self {
            Service::WaitingToStart { generation, .. } => *generation != svc.generation,
            Service::Starting {
                generation,
                container_id,
                issued_at,
                ..
            } => {
                svc.generation != *generation
                    && !confirms_start(svc, *generation, container_id, *issued_at)
            }
            Service::Running { run, generation } => {
                svc.state != ServiceState::Running
                    || svc.generation != *generation
                    || svc.run.as_ref() != Some(run)
            }
            _ => false,
        }
    }
}

fn confirms_start(
    svc: &ServiceRuntime,
    previous_generation: u64,
    id: &str,
    issued_at: chrono::DateTime<chrono::Utc>,
) -> bool {
    svc.state == ServiceState::Running && svc.generation == previous_generation.saturating_add(1)
        && svc.container_id() == Some(id)
        // Docker preserves the last FinishedAt when another process starts in
        // the same container, even if its die/start events were coalesced.
        && svc.finished_at.is_none_or(|when| when < issued_at)
}

fn changed_at_entry(
    entry: (ServiceState, u64),
    svc: &ServiceRuntime,
    observed: &Observation,
    admitted: chrono::DateTime<chrono::Utc>,
) -> bool {
    let (state, run, generation) = observed;
    if svc.generation != *generation {
        return true;
    }
    match state {
        ServiceState::Running => run.as_ref().is_none_or(|run| run.started_at >= admitted),
        _ => svc.finished_at.map_or(
            entry.0 == ServiceState::Running && entry.1 != *generation,
            |when| when >= admitted,
        ),
    }
}

fn changed_run(name: &str, svc: &ServiceRuntime) -> String {
    let detail = svc
        .runtime_detail
        .as_deref()
        .map(|msg| format!(" ({msg})"))
        .unwrap_or_default();
    format!("service {name} exited or changed Docker run during the request{detail}")
}

fn set_pending(
    state: &AppState,
    services: &mut IndexMap<String, ServiceRuntime>,
    pr: &ProbeRef,
    reason: PendingReason,
    statuses: &mut IndexMap<String, ProbeStatus>,
) {
    let probe = &mut services[&pr.service].probes[&pr.probe];
    // The last good observation remains public during a fresh check. Only
    // the request's Passed set can open a gate. A real failure or run change
    // invalidates downstream health, including probes outside this request.
    if probe.state.is_green() {
        return;
    }
    let prev = probe.state.clone();
    let next = ProbeState::Pending(reason);
    if prev.reason() == next.reason() {
        return;
    }
    probe.state = next.clone();
    super::emit_propagated_changes(state, services, &[(pr.clone(), next, prev)], statuses);
}
