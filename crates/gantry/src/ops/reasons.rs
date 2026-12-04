//! Human-readable reasons for red services and targets.

use indexmap::{IndexMap, IndexSet};

use crate::model::{
    ProbeRef, ProbeState, RedReason, ServiceRuntime, ServiceState, SvcDisplayState, TargetState,
};

/// Compute human-readable reason for a non-green service.
/// Shared by the service events and the API view.
pub fn compute_svc_reason(display: SvcDisplayState, svc: &ServiceRuntime) -> Option<String> {
    match (display, svc.state) {
        (SvcDisplayState::Red, ServiceState::Stopped) => Some("stopped".into()),
        (SvcDisplayState::Red, ServiceState::Crashed) => Some("crashed".into()),
        (SvcDisplayState::Red, _) => {
            let first_red = svc.readiness_probes().find(|p| p.state.is_red());
            match first_red.map(|p| &p.state) {
                Some(ProbeState::Red(RedReason::ProbeFailed(_))) => Some("probe failed".into()),
                Some(ProbeState::Red(RedReason::DepRed { dep })) => {
                    Some(format!("waiting for {}", dep.service))
                }
                _ => svc
                    .readiness_probes()
                    .any(|p| p.state.is_pending())
                    .then(|| "probes pending".into()),
            }
        }
        _ => None,
    }
}

/// Compute the observed Docker or probe failure detail for a service.
pub fn compute_svc_detail(display: SvcDisplayState, svc: &ServiceRuntime) -> Option<String> {
    match (display, svc.state) {
        (_, ServiceState::Stopped | ServiceState::Crashed) => svc.runtime_detail.clone(),
        (SvcDisplayState::Red, ServiceState::Running) => {
            let first_red = svc.readiness_probes().find(|p| p.state.is_red());
            first_red.and_then(|p| {
                p.state
                    .state_detail()
                    .map(|d| format!("{} → {d}", p.probe_ref))
            })
        }
        _ => None,
    }
}

/// Walk a red probe's DepRed chain to find the root cause and produce a
/// human-readable reason for the target display.
fn target_reason(probe: &ProbeRef, services: &IndexMap<String, ServiceRuntime>) -> Option<String> {
    let mut current = probe.clone();
    // Follow DepRed chain (bounded to avoid infinite loops)
    for _ in 0..50 {
        let svc = services.get(&current.service)?;
        let p = svc.probes.get(&current.probe)?;
        match &p.state {
            ProbeState::Red(RedReason::DepRed { dep }) => {
                current = dep.clone();
            }
            ProbeState::Red(RedReason::ProbeFailed(_)) => {
                return Some(format!("probe {} failed", current));
            }
            ProbeState::Red(RedReason::Stopped) => {
                return Some(format!("service {} stopped", current.service));
            }
            ProbeState::Red(RedReason::ContainerDied) => {
                return Some(format!("service {} crashed", current.service));
            }
            ProbeState::Pending(_) => {
                return Some("probes pending".into());
            }
            _ => return None,
        }
    }
    // Chain too long — use the last dep we found
    Some(format!("waiting for {}", current.service))
}

/// Compute deduplicated human-readable reasons for a red target state.
/// Shared by the target events and the API view, so both name the same causes.
pub fn compute_target_reasons(
    target_state: &TargetState,
    services: &IndexMap<String, ServiceRuntime>,
) -> Vec<String> {
    let TargetState::Red {
        probes,
        dep_targets,
    } = target_state
    else {
        return Vec::new();
    };
    let reasons: IndexSet<String> = dep_targets
        .iter()
        .map(|dt| format!("target {dt} red"))
        .chain(
            probes
                .iter()
                .filter_map(|probe| target_reason(probe, services)),
        )
        .collect();
    reasons.into_iter().collect()
}
