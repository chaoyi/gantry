//! Probe-state transitions: publishing a check result, marking a stopped or
//! crashed service red, and propagating through health dependencies.

use indexmap::IndexMap;

use super::{ProbeStatus, emit_propagated_changes};
use crate::api::AppState;
use crate::events::Event;
use crate::graph::DependencyGraph;
use crate::model::{
    PendingReason, ProbeFailure, ProbeRef, ProbeState, RedReason, ServiceRuntime, ServiceState,
    TargetRuntime,
};
use crate::probe::{ProbeOutcome, ProbeResult};

/// Mark all probes in a service as red with the given reason, collecting state changes.
/// Used by stop (Stopped) and watcher handle_die (ContainerDied).
pub fn mark_all_probes_red(
    svc_name: &str,
    svc: &mut ServiceRuntime,
    red_reason_fn: impl Fn() -> RedReason,
) -> Vec<(ProbeRef, ProbeState, ProbeState)> {
    let mut changes = Vec::new();
    for (probe_name, probe) in svc.probes.iter_mut() {
        let prev = probe.state.clone();
        let new_state = ProbeState::Red(red_reason_fn());
        probe.state = new_state.clone();
        changes.push((ProbeRef::new(svc_name, probe_name), new_state, prev));
    }
    changes
}

/// Activate a target and all its transitive dependency targets.
pub fn activate_target_transitive(
    targets: &mut IndexMap<String, TargetRuntime>,
    target_name: &str,
) {
    let mut queue = vec![target_name.to_string()];
    while let Some(name) = queue.pop() {
        if let Some(tgt) = targets.get_mut(&name)
            && !tgt.activated
        {
            tgt.activated = true;
            queue.extend(tgt.depends_on_targets.clone());
        }
    }
}

/// Propagate pending state downstream for all probes in a service.
/// Returns collected state changes from propagation.
pub fn propagate_all_pending(
    graph: &DependencyGraph,
    svc_name: &str,
    services: &mut IndexMap<String, ServiceRuntime>,
) -> Vec<(ProbeRef, ProbeState, ProbeState)> {
    let probe_names: Vec<String> = services[svc_name].probes.keys().cloned().collect();
    let mut changes = Vec::new();
    for probe_name in &probe_names {
        graph.propagate_pending(&format!("{svc_name}.{probe_name}"), services, &mut changes);
    }
    changes
}

/// Determine the new state for a probe that passed, based on dependency satisfaction.
/// Returns (new_state, dep_error_string). Single pass over deps.
fn resolve_ok_state(
    services: &IndexMap<String, ServiceRuntime>,
    probe_ref: &ProbeRef,
) -> (ProbeState, Option<String>) {
    let deps = &services[&probe_ref.service].probes[&probe_ref.probe].depends_on;
    if deps.is_empty() {
        return (ProbeState::Green, None);
    }

    let mut first_red: Option<ProbeRef> = None;
    let mut first_non_green: Option<ProbeRef> = None;

    for dep in deps {
        let dep_state = services
            .get(&dep.service)
            .and_then(|s| s.probes.get(&dep.probe));
        match dep_state {
            Some(p) if p.state.is_green() => {} // ok
            Some(p) if p.state.is_red() => {
                if first_red.is_none() {
                    first_red = Some(dep.clone());
                }
            }
            None => {
                // Missing dep treated as red
                if first_red.is_none() {
                    first_red = Some(dep.clone());
                }
            }
            _ => {
                // Pending/probing
                if first_non_green.is_none() {
                    first_non_green = Some(dep.clone());
                }
            }
        }
    }

    if let Some(dep) = first_red {
        (
            ProbeState::Red(RedReason::DepRed { dep }),
            Some("dep red".into()),
        )
    } else if let Some(dep) = first_non_green {
        (
            ProbeState::Pending(PendingReason::DepNotReady { dep }),
            Some("deps not all green".into()),
        )
    } else {
        (ProbeState::Green, None)
    }
}

/// Publish one observation while its service still has the dispatched generation.
pub(super) async fn apply_probe_result(
    state: &AppState,
    probe_ref: &ProbeRef,
    outcome: &ProbeOutcome,
    probe_statuses: &mut IndexMap<String, ProbeStatus>,
) -> bool {
    let mut runtime = state.runtime.write().await;
    let services = &mut runtime.services;
    let svc = &services[&probe_ref.service];
    if svc.state != ServiceState::Running || svc.generation != outcome.generation {
        return false;
    }

    // Publish attempts only after confirming the result belongs to this run.
    let last_idx = outcome.attempts.len().saturating_sub(1);
    for (i, att) in outcome.attempts.iter().enumerate() {
        let mut event = if i == last_idx && !outcome.matched_lines.is_empty() {
            let last_line = outcome.matched_lines.last().cloned().into_iter().collect();
            Event::probe_result_with_lines(
                probe_ref,
                att.ok,
                Some(att.elapsed_ms),
                att.attempt,
                att.error.clone(),
                last_line,
                att.ts,
            )
        } else {
            Event::probe_result(
                probe_ref,
                att.ok,
                Some(att.elapsed_ms),
                att.attempt,
                att.error.clone(),
                att.ts,
            )
        };
        // Set probe type detail (e.g. "tcp :8080", "log \"ready\"")
        if let Event::ProbeResult {
            ref mut probe_detail,
            ..
        } = event
        {
            *probe_detail = Some(att.detail.clone());
        }
        state.events.emit(event);
    }

    let (new_state, duration_ms, error) = match &outcome.result {
        ProbeResult::Ok { duration_ms } => {
            let (resolved, dep_error) = resolve_ok_state(services, probe_ref);
            (resolved, *duration_ms, dep_error)
        }
        ProbeResult::Failed { error, duration_ms } => (
            ProbeState::Red(RedReason::ProbeFailed(ProbeFailure {
                error: error.clone(),
                duration_ms: *duration_ms,
            })),
            *duration_ms,
            Some(error.clone()),
        ),
    };
    let probe = &mut services[&probe_ref.service].probes[&probe_ref.probe];
    let prev = probe.state.clone();
    let elapsed = (!probe.is_meta()).then_some(duration_ms);
    probe.state = new_state.clone();
    probe.last_probe_ms = elapsed;
    probe.last_error = error.clone();
    probe.last_log_match = outcome.matched_lines.last().cloned();
    state.events.emit(Event::probe_state_change(
        probe_ref,
        new_state.clone(),
        prev.clone(),
        new_state.as_str(),
    ));
    probe_statuses.insert(
        probe_ref.to_string(),
        ProbeStatus {
            state: new_state.as_str().into(),
            prev: prev.as_str().into(),
            reason: new_state.reason(),
            probe_ms: elapsed,
            error,
            logs: probe.last_log_match.clone().map(|line| vec![line]),
        },
    );

    let mut changes = Vec::new();
    if new_state.is_green() && !prev.is_green() {
        state
            .graph
            .propagate_recovery(&probe_ref.to_string(), services, &mut changes);
    } else if new_state.is_red() {
        state
            .graph
            .propagate_pending(&probe_ref.to_string(), services, &mut changes);
    }
    emit_propagated_changes(state, services, &changes, probe_statuses);
    new_state.is_green()
}
