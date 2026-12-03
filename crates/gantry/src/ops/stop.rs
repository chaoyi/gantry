use std::collections::VecDeque;
use std::time::Instant;

use indexmap::IndexMap;

use crate::api::AppState;
use crate::error::{GantryError, Result};
use crate::model::{ProbeDisplayState, ProbeRef, ServiceState};
use crate::ops::{OpActions, OpResponse, ProbeStatus, emit_target_states};
use crate::watcher::refresh_service;

/// Stop one service, reported as one stop operation.
pub async fn stop(state: &AppState, name: &str) -> Result<OpResponse> {
    if !state.config.services.contains_key(name) {
        return Err(GantryError::NotFound(format!("service '{name}' not found")));
    }
    super::report(state, "stop", name, stop_service(state, name)).await
}

/// Stop without reporting an operation. Red cascades to health dependents.
pub(super) async fn stop_service(state: &AppState, name: &str) -> Result<OpResponse> {
    let start = Instant::now();
    let mut actions = OpActions::default();
    let (status, run, _) = refresh_service(state, name).await?;
    let mut probes = IndexMap::new();
    if status != ServiceState::Stopped {
        let mut before = IndexMap::new();
        {
            let runtime = state.runtime.read().await;
            let services = &runtime.services;
            let mut queue: VecDeque<_> = services[name]
                .probes
                .keys()
                .map(|p| ProbeRef::new(name, p))
                .collect();
            while let Some(pr) = queue.pop_front() {
                if before.contains_key(&pr) {
                    continue;
                }
                let svc = &services[&pr.service];
                let probe = &svc.probes[&pr.probe];
                let display = ProbeDisplayState::from_probe(probe, svc.state).as_str();
                queue.extend(
                    state
                        .graph
                        .reverse_depends_on(&pr.to_string())
                        .iter()
                        .filter_map(|p| ProbeRef::parse(p)),
                );
                before.insert(pr, (display, probe.state.reason()));
            }
        }
        let run = run.ok_or_else(|| GantryError::Operation(format!("no Docker run for {name}")))?;
        // Recorded first: the event watcher may see the exit before Docker
        // answers the stop. A crashed run is acknowledged as stopped.
        state.runtime.write().await.services[name].stopping = Some(run.clone());
        if status == ServiceState::Running {
            state.docker.stop_container(&run.id).await?;
        }
        let (actual, _, _) = refresh_service(state, name).await?;
        if actual != ServiceState::Stopped {
            return Err(GantryError::Operation(format!(
                "service {name} changed during stop and is {actual}"
            )));
        }
        actions.stopped.push(name.into());
        let runtime = state.runtime.read().await;
        let services = &runtime.services;
        for (pr, (prev, old_reason)) in before {
            let svc = &services[&pr.service];
            let probe = &svc.probes[&pr.probe];
            let display = ProbeDisplayState::from_probe(probe, svc.state).as_str();
            let reason = probe.state.reason();
            if pr.service == name || display != prev || reason != old_reason {
                probes.insert(
                    pr.to_string(),
                    ProbeStatus {
                        state: display.into(),
                        prev: prev.into(),
                        reason,
                        probe_ms: None,
                        error: None,
                        logs: None,
                    },
                );
            }
        }
    }
    let targets = emit_target_states(state, &[name]).await;
    Ok(OpResponse::ok(start, actions, probes, targets))
}
