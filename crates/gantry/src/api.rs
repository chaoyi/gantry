mod error;
mod origin;
pub mod routes;
#[cfg(test)]
mod tests;
pub mod view;
mod watch;
pub mod ws;

use std::sync::Arc;
use tokio::sync::RwLock;

use crate::config::GantryConfig;
use crate::docker::DockerClient;
use crate::error::Result;
use crate::events::EventBus;
use crate::graph::DependencyGraph;
use crate::model::{ProbeState, RedReason, RuntimeState, ServiceState};
use crate::ops::OpLock;

/// `runtime` holds all mutable service and target state behind one lock.
/// Never hold it across a probe or Docker call.
///
/// `graph` and `config` are immutable after startup — no lock needed.
pub struct AppState {
    pub runtime: RwLock<RuntimeState>,
    pub graph: Arc<DependencyGraph>,
    pub config: Arc<GantryConfig>,
    pub docker: DockerClient,
    pub op_lock: Arc<OpLock>,
    pub events: EventBus,
}

impl AppState {
    /// Validate the dependency graph and build the initial runtime state.
    pub fn new(config: GantryConfig, docker: DockerClient) -> Result<Arc<Self>> {
        let graph = DependencyGraph::build(&config)?;
        let runtime = RuntimeState::from_config(&config, &graph);
        Ok(Arc::new(Self {
            runtime: RwLock::new(runtime),
            graph: Arc::new(graph),
            config: Arc::new(config),
            docker,
            op_lock: OpLock::new(),
            events: EventBus::new(1024),
        }))
    }

    /// Inspect every container once, then set initial probe states based on
    /// which containers are actually running. Running services with all deps
    /// running get Pending(Unchecked) probes; others stay Red.
    pub async fn attach(&self) {
        for (svc_name, svc_config) in &self.config.services {
            let inspected = self.docker.inspect_container(&svc_config.container).await;
            let mut runtime = self.runtime.write().await;
            let svc = &mut runtime.services[svc_name];
            match inspected {
                Ok(info) => {
                    svc.observe_container(info);
                    if svc.state == ServiceState::Crashed {
                        for probe in svc.probes.values_mut() {
                            probe.state = ProbeState::Red(RedReason::ContainerDied);
                        }
                    }
                    tracing::info!("svc [{svc_name}] {}", svc.state);
                }
                Err(e) => {
                    tracing::warn!("svc [{svc_name}] inspect error: {e}");
                }
            }
        }
        self.graph
            .initialize_probe_states(&mut self.runtime.write().await.services);
    }
}
