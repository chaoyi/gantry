use std::sync::Arc;
use std::time::Duration;

use futures::StreamExt;
use indexmap::IndexMap;

use crate::api::AppState;
use crate::docker::{ContainerEvent, ContainerInfo, ContainerRun};
use crate::error::{GantryError, Result};
use crate::graph::{DependencyGraph, initial_probe_state};
use crate::model::{PendingReason, ProbeRef, ProbeState, RedReason, ServiceRuntime, ServiceState};
use crate::ops::{
    emit_propagated_changes, emit_svc_display_states, emit_target_states, mark_all_probes_red,
    propagate_all_pending,
};

/// Inspect by configured name so a replacement container is visible. Docker
/// events and gate operations both reconcile through this path.
pub async fn refresh_service(
    state: &AppState,
    svc_name: &str,
) -> Result<(ServiceState, Option<ContainerRun>, u64)> {
    let snapshot = loop {
        let (container, generation) = {
            let runtime = state.runtime.read().await;
            let svc = runtime
                .services
                .get(svc_name)
                .ok_or_else(|| GantryError::NotFound(format!("service '{svc_name}' not found")))?;
            (svc.container.clone(), svc.generation)
        };
        let info = state.docker.inspect_container(&container).await?;
        let unavailable = info.as_ref().and_then(ContainerInfo::unavailable_status);
        let mut runtime = state.runtime.write().await;
        let services = &mut runtime.services;
        let svc = services.get_mut(svc_name).unwrap();
        if svc.generation != generation {
            // Another inspection committed while Docker was answering.
            continue;
        }
        let changed = svc.observe_container(info);
        let snapshot = match unavailable {
            Some(status) => Err(GantryError::Docker(format!(
                "container '{container}' is {status}"
            ))),
            None => Ok((svc.state, svc.run.clone(), svc.generation)),
        };
        if !changed {
            return snapshot;
        }

        let mut changes = match svc.state {
            ServiceState::Running => reset_started_probes(&state.graph, svc_name, services),
            ServiceState::Stopped => mark_all_probes_red(svc_name, svc, || RedReason::Stopped),
            ServiceState::Crashed => {
                mark_all_probes_red(svc_name, svc, || RedReason::ContainerDied)
            }
        };
        let recovered: Vec<_> = changes
            .iter()
            .filter(|(_, now, prev)| now.is_pending() && prev.is_red())
            .map(|(probe, _, _)| probe.to_string())
            .collect();
        changes.extend(propagate_all_pending(&state.graph, svc_name, services));
        for probe in recovered {
            state
                .graph
                .propagate_recovery(&probe, services, &mut changes);
        }
        emit_propagated_changes(state, services, &changes, &mut IndexMap::new());
        break snapshot;
    };

    emit_svc_display_states(state).await;
    emit_target_states(state, &[]).await;
    snapshot
}

/// Reset in health dependency order. A new process discards the earlier
/// process's observations while retaining current blockers from other services.
fn reset_started_probes(
    graph: &DependencyGraph,
    svc_name: &str,
    services: &mut IndexMap<String, ServiceRuntime>,
) -> Vec<(ProbeRef, ProbeState, ProbeState)> {
    let mut changes = Vec::new();
    for key in graph.probe_topo_order() {
        let pr = ProbeRef::parse(key).unwrap();
        if pr.service != svc_name {
            continue;
        }
        let next = initial_probe_state(&pr, services, PendingReason::ContainerStarted);
        let probe = &mut services[svc_name].probes[&pr.probe];
        if next.reason() != probe.state.reason() {
            let prev = std::mem::replace(&mut probe.state, next.clone());
            changes.push((pr, next, prev));
        }
    }
    changes
}

/// Observe lifecycle only. Re-inspection makes replayed or delayed events
/// idempotent, including a die event delivered after the next start.
pub async fn watch_docker_events(state: Arc<AppState>, mut since: i64) {
    loop {
        let mut stream = state.docker.events(since);
        while let Some(result) = stream.next().await {
            let event = match result {
                Ok(event) => event,
                Err(error) => {
                    tracing::warn!("docker event stream: {error}");
                    break;
                }
            };
            let services: Vec<_> = {
                let runtime = state.runtime.read().await;
                runtime
                    .services
                    .iter()
                    .filter(|(_, svc)| concerns(&event, svc))
                    .map(|(name, _)| name.clone())
                    .collect()
            };
            for name in services {
                if let Err(error) = refresh_service(&state, &name).await {
                    tracing::warn!("svc [{name}] inspect after docker event: {error}");
                }
            }
        }

        // Docker keeps a bounded event history. Inspect current state after a
        // disconnect and replay from before that inspection to cover the handoff.
        tokio::time::sleep(Duration::from_secs(1)).await;
        since = chrono::Utc::now().timestamp();
        for name in state.config.services.keys() {
            if let Err(error) = refresh_service(&state, name).await {
                tracing::warn!("svc [{name}] inspect after docker event disconnect: {error}");
            }
        }
    }
}

/// An event names the configured container, or its ID is the configured
/// name or the last observed run.
fn concerns(event: &ContainerEvent, svc: &ServiceRuntime) -> bool {
    let name = svc.container.trim_start_matches('/');
    event
        .names
        .iter()
        .any(|n| n.trim_start_matches('/') == name)
        || event
            .id
            .as_deref()
            .is_some_and(|id| id == name || svc.run.as_ref().is_some_and(|run| run.id == id))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn external_start_respects_existing_health_blockers_and_resets_old_results() {
        let (graph, mut runtime) = crate::testing::runtime(
            r#"
services:
  db:
    container: db
    probes:
      ready: {probe: {type: meta}}
  app:
    container: app
    start_after: [db.ready]
    probes:
      ready: {probe: {type: meta}, depends_on: [app.port]}
      port: {probe: {type: tcp, port: 80}, depends_on: [db.ready]}
      local: {probe: {type: tcp, port: 81}}
targets: {}
"#,
        );
        runtime.services["db"].state = ServiceState::Crashed;
        runtime.set("db.ready", ProbeState::Red(RedReason::ContainerDied));
        let app = &mut runtime.services["app"];
        app.state = ServiceState::Running;
        for probe in app.probes.values_mut() {
            probe.state = ProbeState::Green;
        }
        reset_started_probes(&graph, "app", &mut runtime.services);
        let probes = &runtime.services["app"].probes;
        for (probe, blocked_by) in [("port", "db.ready"), ("ready", "app.port")] {
            assert!(matches!(&probes[probe].state,
                ProbeState::Red(RedReason::DepRed { dep }) if dep.to_string() == blocked_by));
        }
        assert!(matches!(
            probes["local"].state,
            ProbeState::Pending(PendingReason::ContainerStarted)
        ));
    }

    const PAIR: &str = r#"
services:
  db:
    container: db
    probes:
      ready: {probe: {type: log, success: '^ready$', timeout: 2s}}
  app:
    container: app
    probes:
      ready:
        probe: {type: log, success: '^ready$', timeout: 2s}
        depends_on: [db.ready]
targets:
  app: {probes: [app.ready]}
"#;

    #[tokio::test]
    async fn docker_lifecycle_events_invalidate_observations() {
        use crate::docker::fake::Step;
        use crate::testing::Scenario;

        let scenario = Scenario::new(PAIR, |docker| {
            for name in ["db", "app"] {
                docker.on_start(name, [Step::log("ready")]);
                docker.start(name);
            }
        })
        .await;
        let state = &scenario.state;
        let docker = &scenario.docker;
        let converged = crate::ops::converge::converge(state, "app", Duration::from_secs(5))
            .await
            .unwrap();
        assert_eq!(converged.result, "ok", "{converged:?}");

        // A restart outside gantry discards the earlier process's evidence.
        let run = docker.restart("app");
        scenario
            .until("app's new run", |rt| {
                rt.services["app"].run.as_ref() == Some(&run)
            })
            .await;
        {
            let runtime = state.runtime.read().await;
            assert!(matches!(
                runtime.probe("app.ready"),
                ProbeState::Pending(PendingReason::ContainerStarted)
            ));
            assert!(
                runtime.services["app"].probes["ready"]
                    .last_log_match
                    .is_none()
            );
            let target = &runtime.targets["app"];
            assert!(!target.state(&runtime.services, &runtime.targets).is_green());
        }

        // An exit outside gantry is a crash; its health dependents go red.
        docker.stop("db");
        scenario
            .until("db's exit", |rt| {
                rt.services["db"].state == ServiceState::Crashed
            })
            .await;
        {
            let runtime = state.runtime.read().await;
            assert!(matches!(
                runtime.probe("db.ready"),
                ProbeState::Red(RedReason::ContainerDied)
            ));
            assert!(matches!(
                runtime.probe("app.ready"),
                ProbeState::Red(RedReason::DepRed { dep }) if dep.to_string() == "db.ready"
            ));
        }

        // A recreated container is a different container under the same name.
        let id = docker.replace("db");
        scenario
            .until("db's replacement", |rt| {
                rt.services["db"].container_id() == Some(id.as_str())
            })
            .await;
        assert_eq!(
            state.runtime.read().await.services["db"].state,
            ServiceState::Stopped
        );
        let run = docker.start("db");
        assert_eq!(run.id, id);
        scenario
            .until("the replacement's run", |rt| {
                rt.services["db"].run.as_ref() == Some(&run)
            })
            .await;
        let runtime = state.runtime.read().await;
        assert_eq!(runtime.services["db"].state, ServiceState::Running);
        assert!(runtime.probe("db.ready").is_pending());
    }
}
