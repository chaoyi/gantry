//! Events for probe, service and target changes. Service and target events
//! are emitted only when what the UI shows changed.

use indexmap::IndexMap;

use super::{
    ProbeStatus, TargetStatus, compute_svc_detail, compute_svc_reason, compute_target_reasons,
};
use crate::api::AppState;
use crate::events::Event;
use crate::model::{
    ProbeDisplayState, ProbeRef, ProbeState, RuntimeState, ServiceRuntime, SvcDisplayState,
    TargetRuntime, TargetState, active_services,
};

/// Emit probe events + probe_statuses for changes returned by graph propagation methods.
pub fn emit_propagated_changes(
    state: &AppState,
    services: &IndexMap<String, ServiceRuntime>,
    changes: &[(ProbeRef, ProbeState, ProbeState)],
    probe_statuses: &mut IndexMap<String, ProbeStatus>,
) {
    for (cr, new_state, prev) in changes {
        let display_str = services
            .get(&cr.service)
            .and_then(|svc| {
                let probe = svc.probes.get(&cr.probe)?;
                Some(ProbeDisplayState::from_probe(probe, svc.state))
            })
            .unwrap_or(ProbeDisplayState::Stopped)
            .as_str();
        // Emit when anything changed, including a probe whose service stopped:
        // the UI keeps the last probe color it was sent. Compare by reason
        // string to catch sub-state changes like Pending(ContainerStarted) →
        // Pending(Reprobing).
        let changed = new_state.as_str() != prev.as_str() || new_state.reason() != prev.reason();
        if changed {
            state.events.emit(Event::probe_state_change(
                cr,
                new_state.clone(),
                prev.clone(),
                display_str,
            ));
        }
        probe_statuses.insert(
            cr.to_string(),
            ProbeStatus::new(display_str, prev.as_str(), new_state.reason()),
        );
    }
}

/// Emit service display state events for all services (only emits on change).
/// Scans all services — cheap because it skips unchanged ones via last_emitted_display.
pub async fn emit_svc_display_states(state: &AppState) {
    let mut runtime = state.runtime.write().await;
    let RuntimeState { services, targets } = &mut *runtime;
    let active = active_services(services, targets);
    for (svc_name, svc) in services.iter_mut() {
        let display = SvcDisplayState::from_service_active(svc, active.contains(svc_name));
        let display_changed = svc.last_emitted_display != Some(display);
        let runtime_changed = svc.last_emitted_runtime != Some(svc.state);
        if display_changed || runtime_changed {
            svc.last_emitted_display = Some(display);
            svc.last_emitted_runtime = Some(svc.state);
            let reason = compute_svc_reason(display, svc);
            let svc_detail = compute_svc_detail(display, svc);
            state.events.emit(Event::service_state(
                svc_name,
                svc.state,
                display.as_str(),
                reason,
                svc_detail,
            ));
        }
    }
}

/// Compute and emit target states for targets affected by the given services.
/// Returns only affected targets in the REST response. Emits WS events only for state changes.
pub async fn emit_target_states(
    state: &AppState,
    affected_services: &[&str],
) -> IndexMap<String, TargetStatus> {
    let mut runtime = state.runtime.write().await;
    let RuntimeState { services, targets } = &mut *runtime;
    target_states_locked(state, services, targets, affected_services)
}

pub(super) fn target_states_locked(
    state: &AppState,
    services: &IndexMap<String, ServiceRuntime>,
    targets: &mut IndexMap<String, TargetRuntime>,
    affected_services: &[&str],
) -> IndexMap<String, TargetStatus> {
    // First pass: compute states (read-only iteration over targets).
    // state() needs &targets for depends_on lookups, which conflicts with
    // iter_mut(), so compute all states first then apply changes.
    let mut computed: Vec<(String, TargetState)> = Vec::new();
    for (name, tgt) in targets.iter() {
        let affected = affected_services.is_empty()
            || tgt
                .transitive_probes
                .iter()
                .any(|c| affected_services.contains(&c.service.as_str()));
        if !affected {
            continue;
        }
        let current = tgt.state(services, targets);
        computed.push((name.clone(), current));
    }

    // Second pass: apply state changes + emit events
    let mut statuses = IndexMap::new();
    for (name, current) in computed {
        let tgt = targets.get_mut(&name).unwrap();
        let prev = &tgt.last_emitted_state;
        let changed = prev.as_ref().map(|p| p.as_str()) != Some(current.as_str());

        statuses.insert(
            name.clone(),
            TargetStatus {
                state: current.as_str().into(),
                prev: prev
                    .as_ref()
                    .map(|p| p.as_str().to_string())
                    .unwrap_or_else(|| current.as_str().into()),
            },
        );

        if changed {
            let reasons = compute_target_reasons(&current, services);
            let (reason_override, extra_reasons) = if reasons.is_empty() {
                (None, vec![])
            } else if reasons.len() == 1 {
                (Some(reasons[0].clone()), vec![])
            } else {
                let summary = format!("{} (+{} more)", reasons[0], reasons.len() - 1);
                (Some(summary), reasons)
            };
            tgt.last_emitted_state = Some(current.clone());
            state.events.emit(Event::target_state(
                &name,
                current,
                None,
                reason_override,
                extra_reasons,
            ));
        }
    }
    statuses
}
