//! One read of the runtime state, projected per endpoint.
//!
//! [`View::read`] resolves display states and reasons for every service,
//! probe and target under a single runtime lock. `/api/status`,
//! `/api/graph`, the detail endpoints and the `/api/ws` snapshot each
//! serialize their own projection of it; none recomputes state.

use indexmap::IndexMap;
use serde::Serialize;

use crate::api::AppState;
use crate::events::Replay;
use crate::model::{
    ProbeDisplayState, ProbeState, RedReason, ServiceState, SvcDisplayState, TargetState,
    active_services,
};
use crate::ops::{compute_svc_reason, compute_target_reasons};

pub struct View {
    pub services: IndexMap<String, ServiceView>,
    pub targets: IndexMap<String, TargetView>,
    /// The operation holding the lock, which a request would conflict with.
    pub current_op: Option<String>,
}

pub struct ServiceView {
    pub state: SvcDisplayState,
    pub runtime: ServiceState,
    pub runtime_detail: Option<String>,
    pub reason: Option<String>,
    pub container: String,
    pub start_after: Vec<String>,
    pub probes: IndexMap<String, ProbeView>,
}

pub struct ProbeView {
    pub state: ProbeDisplayState,
    pub probe_type: String,
    pub readiness: bool,
    pub depends_on: Vec<String>,
    /// Reason with entity and error detail.
    pub reason: Option<String>,
    /// Reason without detail, as the service detail endpoint reports it.
    pub short_reason: Option<&'static str>,
    pub error: Option<String>,
    pub probe_ms: Option<u64>,
    pub log: Option<String>,
    /// The dependency that holds this probe red.
    pub blocked_by: Option<String>,
}

pub struct TargetView {
    pub state: TargetState,
    /// Deduplicated root causes while red.
    pub reasons: Vec<String>,
    /// `reasons` joined into one line.
    pub reason: Option<String>,
    /// Required probes, including those of health dependencies.
    pub probes: Vec<String>,
    pub direct_probes: Vec<String>,
    pub depends_on: Vec<String>,
    /// Services owning `probes`, in first-use order.
    pub services: Vec<String>,
}

impl View {
    pub async fn read(state: &AppState) -> Self {
        let runtime = state.runtime.read().await;
        let (services, targets) = (&runtime.services, &runtime.targets);
        let active = active_services(services, targets);

        let service_views = services
            .iter()
            .map(|(name, svc)| {
                let display = SvcDisplayState::from_service_active(svc, active.contains(name));
                let probes = svc
                    .probes
                    .iter()
                    .map(|(probe_name, probe)| {
                        let view = ProbeView {
                            state: ProbeDisplayState::from_probe(probe, svc.state),
                            probe_type: probe.probe_config.display_type(),
                            readiness: probe.readiness,
                            depends_on: probe.depends_on.iter().map(|d| d.to_string()).collect(),
                            reason: probe.state.reason(),
                            short_reason: probe.state.short_reason(),
                            error: probe.last_error.clone(),
                            probe_ms: probe.last_probe_ms,
                            log: probe.last_log_match.clone(),
                            blocked_by: match &probe.state {
                                ProbeState::Red(RedReason::DepRed { dep }) => Some(dep.to_string()),
                                _ => None,
                            },
                        };
                        (probe_name.clone(), view)
                    })
                    .collect();
                let view = ServiceView {
                    state: display,
                    runtime: svc.state,
                    runtime_detail: svc.runtime_detail.clone(),
                    reason: compute_svc_reason(display, svc),
                    container: svc.container.clone(),
                    start_after: svc.start_after.iter().map(|d| d.to_string()).collect(),
                    probes,
                };
                (name.clone(), view)
            })
            .collect();

        let target_views = targets
            .iter()
            .map(|(name, tgt)| {
                let state = tgt.state(services, targets);
                let reasons = compute_target_reasons(&state, services);
                let mut owners: Vec<String> = Vec::new();
                for probe in &tgt.transitive_probes {
                    if !owners.contains(&probe.service) {
                        owners.push(probe.service.clone());
                    }
                }
                let view = TargetView {
                    state,
                    reason: (!reasons.is_empty()).then(|| reasons.join(", ")),
                    reasons,
                    probes: tgt
                        .transitive_probes
                        .iter()
                        .map(|p| p.to_string())
                        .collect(),
                    direct_probes: tgt.direct_probes.iter().map(|p| p.to_string()).collect(),
                    depends_on: tgt.depends_on_targets.clone(),
                    services: owners,
                };
                (name.clone(), view)
            })
            .collect();
        drop(runtime);

        Self {
            services: service_views,
            targets: target_views,
            current_op: state.op_lock.current_op(),
        }
    }

    /// No service and no target is red. A stopped service that nothing
    /// needs and a target that was never converged are not failures.
    pub fn healthy(&self) -> bool {
        self.services
            .values()
            .all(|svc| svc.state != SvcDisplayState::Red)
            && self
                .targets
                .values()
                .all(|tgt| !matches!(tgt.state, TargetState::Red { .. }))
    }

    /// `GET /api/status`
    pub fn status(&self) -> Status<'_> {
        Status {
            healthy: self.healthy(),
            services: summaries(&self.services, ServiceView::summary),
            targets: summaries(&self.targets, TargetView::summary),
            current_op: self.current_op.as_deref(),
        }
    }

    /// `GET /api/graph`
    pub fn graph(&self) -> Graph<'_> {
        Graph {
            status: if self.healthy() {
                "healthy"
            } else {
                "degraded"
            },
            services: self
                .services
                .iter()
                .map(|(name, svc)| GraphService {
                    name,
                    state: svc.state.as_str(),
                    container: &svc.container,
                    runtime: svc.runtime.as_str(),
                    start_after: &svc.start_after,
                    probes: svc
                        .probes
                        .iter()
                        .map(|(name, probe)| GraphProbe {
                            name,
                            state: probe.state.as_str(),
                            probe_type: &probe.probe_type,
                            readiness: probe.readiness,
                            depends_on: &probe.depends_on,
                            reason: probe.reason.as_deref(),
                        })
                        .collect(),
                    reason: svc.reason.as_deref(),
                    runtime_detail: svc.runtime_detail.as_deref(),
                })
                .collect(),
            targets: self
                .targets
                .iter()
                .map(|(name, tgt)| GraphTarget {
                    name,
                    state: tgt.state.as_str(),
                    probes: &tgt.probes,
                    direct_probes: &tgt.direct_probes,
                    depends_on: &tgt.depends_on,
                    reason: tgt.reason.as_deref(),
                })
                .collect(),
            summary: GraphSummary {
                services_running: self
                    .services
                    .values()
                    .filter(|svc| svc.runtime == ServiceState::Running)
                    .count(),
                services_total: self.services.len(),
                targets_total: self.targets.len(),
            },
            current_op: self.current_op.as_deref(),
        }
    }

    /// `GET /api/service/:name`
    pub fn service<'a>(&'a self, name: &'a str) -> Option<ServiceDetail<'a>> {
        let svc = self.services.get(name)?;
        Some(ServiceDetail {
            name,
            state: svc.state.as_str(),
            runtime: svc.runtime.as_str(),
            container: &svc.container,
            start_after: &svc.start_after,
            probes: svc
                .probes
                .iter()
                .map(|(probe_name, probe)| {
                    let detail = ProbeDetail {
                        state: probe.state.as_str(),
                        probe_type: &probe.probe_type,
                        readiness: probe.readiness,
                        depends_on: &probe.depends_on,
                        reason: probe.short_reason,
                        error: probe.error.as_deref(),
                        probe_ms: probe.probe_ms,
                        log: probe.log.as_deref(),
                        blocked_by: probe.blocked_by.as_deref(),
                    };
                    (probe_name.as_str(), detail)
                })
                .collect(),
            reason: svc.reason.as_deref(),
            runtime_detail: svc.runtime_detail.as_deref(),
        })
    }

    /// `GET /api/target/:name`
    pub fn target<'a>(&'a self, name: &'a str) -> Option<TargetDetail<'a>> {
        let tgt = self.targets.get(name)?;
        Some(TargetDetail {
            name,
            state: tgt.state.as_str(),
            depends_on: &tgt.depends_on,
            services: tgt
                .services
                .iter()
                .filter_map(|svc| Some((svc.as_str(), self.services.get(svc)?.summary())))
                .collect(),
            reasons: &tgt.reasons,
        })
    }

    /// The first `/api/ws` message, and the reset sent to a client that
    /// fell behind. `events` is the retained history preceding the stream.
    /// The snapshot's operation comes from the replay rather than the lock,
    /// so it agrees with the events: its start is among them or before them,
    /// and its completion is not.
    pub fn snapshot(&self, replay: Replay) -> Snapshot<'_> {
        let (current_op, current_op_since) =
            replay.current_op.map(|op| (op.label, op.since)).unzip();
        Snapshot {
            kind: "snapshot",
            services: self
                .services
                .iter()
                .map(|(name, svc)| {
                    let probes = svc
                        .probes
                        .iter()
                        .map(|(name, probe)| {
                            let probe = SnapshotProbe {
                                state: probe.state.as_str(),
                                readiness: probe.readiness,
                                reason: probe.reason.as_deref(),
                            };
                            (name.as_str(), probe)
                        })
                        .collect();
                    let svc = SnapshotService {
                        state: svc.state.as_str(),
                        runtime: svc.runtime.as_str(),
                        runtime_detail: svc.runtime_detail.as_deref(),
                        reason: svc.reason.as_deref(),
                        probes,
                    };
                    (name.as_str(), svc)
                })
                .collect(),
            targets: summaries(&self.targets, TargetView::summary),
            current_op,
            current_op_since,
            events: replay.events,
        }
    }
}

impl ServiceView {
    fn summary(&self) -> Summary<'_> {
        Summary {
            state: self.state.as_str(),
            reason: self.reason.as_deref(),
        }
    }
}

impl TargetView {
    fn summary(&self) -> Summary<'_> {
        Summary {
            state: self.state.as_str(),
            reason: self.reason.as_deref(),
        }
    }
}

fn summaries<'a, T>(
    items: &'a IndexMap<String, T>,
    summary: impl Fn(&'a T) -> Summary<'a>,
) -> IndexMap<&'a str, Summary<'a>> {
    items
        .iter()
        .map(|(name, item)| (name.as_str(), summary(item)))
        .collect()
}

/// A display state and, when not green, why.
#[derive(Serialize)]
pub struct Summary<'a> {
    state: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<&'a str>,
}

#[derive(Serialize)]
pub struct Status<'a> {
    healthy: bool,
    services: IndexMap<&'a str, Summary<'a>>,
    targets: IndexMap<&'a str, Summary<'a>>,
    current_op: Option<&'a str>,
}

#[derive(Serialize)]
pub struct Graph<'a> {
    status: &'static str,
    services: Vec<GraphService<'a>>,
    targets: Vec<GraphTarget<'a>>,
    summary: GraphSummary,
    current_op: Option<&'a str>,
}

#[derive(Serialize)]
struct GraphService<'a> {
    name: &'a str,
    state: &'static str,
    container: &'a str,
    runtime: &'static str,
    start_after: &'a [String],
    probes: Vec<GraphProbe<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    runtime_detail: Option<&'a str>,
}

#[derive(Serialize)]
struct GraphProbe<'a> {
    name: &'a str,
    state: &'static str,
    probe_type: &'a str,
    readiness: bool,
    depends_on: &'a [String],
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<&'a str>,
}

#[derive(Serialize)]
struct GraphTarget<'a> {
    name: &'a str,
    state: &'static str,
    probes: &'a [String],
    direct_probes: &'a [String],
    depends_on: &'a [String],
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<&'a str>,
}

#[derive(Serialize)]
struct GraphSummary {
    services_running: usize,
    services_total: usize,
    targets_total: usize,
}

#[derive(Serialize)]
pub struct ServiceDetail<'a> {
    name: &'a str,
    state: &'static str,
    runtime: &'static str,
    container: &'a str,
    start_after: &'a [String],
    probes: IndexMap<&'a str, ProbeDetail<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    runtime_detail: Option<&'a str>,
}

#[derive(Serialize)]
struct ProbeDetail<'a> {
    state: &'static str,
    probe_type: &'a str,
    readiness: bool,
    depends_on: &'a [String],
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    probe_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    log: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    blocked_by: Option<&'a str>,
}

#[derive(Serialize)]
pub struct TargetDetail<'a> {
    name: &'a str,
    state: &'static str,
    depends_on: &'a [String],
    services: IndexMap<&'a str, Summary<'a>>,
    #[serde(skip_serializing_if = "<[String]>::is_empty")]
    reasons: &'a [String],
}

#[derive(Serialize)]
pub struct Snapshot<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    services: IndexMap<&'a str, SnapshotService<'a>>,
    targets: IndexMap<&'a str, Summary<'a>>,
    current_op: Option<String>,
    current_op_since: Option<i64>,
    events: Vec<crate::events::WsEvent>,
}

#[derive(Serialize)]
struct SnapshotService<'a> {
    state: &'static str,
    runtime: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    runtime_detail: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<&'a str>,
    probes: IndexMap<&'a str, SnapshotProbe<'a>>,
}

#[derive(Serialize)]
struct SnapshotProbe<'a> {
    state: &'static str,
    readiness: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<&'a str>,
}
